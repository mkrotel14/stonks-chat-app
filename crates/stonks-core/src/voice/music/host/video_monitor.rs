//! Host-only audio for shared video. The local device consumes decoded PCM
//! independently of picture submission and the room's LiveKit publisher.
use crate::voice::{VoicePhase, VoiceSnapshot};
use std::{
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
};

use super::MUSIC_FRAME_SAMPLES;

// Hold actual PCM before opening the sink. A late decoder frame can then be
// covered by queued audio, instead of starting the device on each 10 ms burst.
const PREFILL_SAMPLES: usize = 10 * MUSIC_FRAME_SAMPLES;
const MAILBOX_FRAMES: usize = 24;
const DRAIN_TIMEOUT: Duration = Duration::from_millis(600);

pub(super) struct Monitor {
    sender: mpsc::Sender<Vec<i16>>,
    worker: JoinSet<()>,
    reported_full: bool,
}

impl Monitor {
    pub(super) fn start(
        device: String,
        volume: u8,
        gain: Arc<AtomicU8>,
        voice: Option<watch::Receiver<VoiceSnapshot>>,
    ) -> Self {
        let (sender, mut incoming) = mpsc::channel(MAILBOX_FRAMES);
        let mut worker = JoinSet::new();
        worker.spawn(async move {
            let first = prefill(&mut incoming).await;
            if first.is_empty() {
                return;
            }
            let gain = || {
                if voice.as_ref().is_some_and(|voice| {
                    let state = voice.borrow();
                    state.deafened || state.phase != VoicePhase::Connected
                }) {
                    0.0
                } else {
                    f32::from(volume) * f32::from(gain.load(Ordering::Relaxed)) / 10_000.0
                }
            };
            if play(&device, first, incoming, gain).await.is_err() {
                crate::voice::diagnostics::record(format_args!(
                    "playback.video_local_output_failed"
                ));
            }
        });
        Self {
            sender,
            worker,
            reported_full: false,
        }
    }

    pub(super) fn push(&mut self, pcm: Vec<i16>) {
        if let Err(mpsc::error::TrySendError::Full(_)) = self.sender.try_send(pcm) {
            if !self.reported_full {
                self.reported_full = true;
                crate::voice::diagnostics::record(format_args!("playback.video_local_output_full"));
            }
        }
    }

    pub(super) async fn finish(self) {
        let Self {
            sender, mut worker, ..
        } = self;
        drop(sender);
        let _ = tokio::time::timeout(DRAIN_TIMEOUT, worker.join_next()).await;
    }
}

async fn prefill(incoming: &mut mpsc::Receiver<Vec<i16>>) -> Vec<i16> {
    let mut first = Vec::with_capacity(PREFILL_SAMPLES);
    while first.len() < PREFILL_SAMPLES {
        let Some(samples) = incoming.recv().await else {
            break;
        };
        first.extend(samples);
    }
    first
}

#[cfg(target_os = "linux")]
async fn play(
    device: &str,
    first: Vec<i16>,
    incoming: mpsc::Receiver<Vec<i16>>,
    gain: impl Fn() -> f32,
) -> Result<(), ()> {
    // Use the same PipeWire latency as remote voice playback. Opening the
    // pipe only after priming allows its first device read to get real audio.
    let mut child = super::open_local_output(device, "60ms").ok_or(())?;
    let stdin = child.stdin.take().ok_or(())?;
    write_pcm(stdin, first, incoming, gain)
        .await
        .map_err(|_| ())?;
    child
        .wait()
        .await
        .ok()
        .filter(|status| status.success())
        .ok_or(())?;
    Ok(())
}

#[cfg(target_os = "linux")]
async fn write_pcm(
    mut sink: impl tokio::io::AsyncWrite + Unpin,
    mut frame: Vec<i16>,
    mut incoming: mpsc::Receiver<Vec<i16>>,
    gain: impl Fn() -> f32,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut bytes = Vec::with_capacity(frame.len() * 2);
    loop {
        bytes.clear();
        let gain = gain();
        bytes.extend(
            frame
                .iter()
                .flat_map(|&sample| scale(sample, gain).to_le_bytes()),
        );
        sink.write_all(&bytes).await?;
        let Some(next) = incoming.recv().await else {
            return Ok(());
        };
        frame = next;
    }
}

#[cfg(target_os = "windows")]
async fn play(
    device: &str,
    mut frame: Vec<i16>,
    mut incoming: mpsc::Receiver<Vec<i16>>,
    gain: impl Fn() -> f32,
) -> Result<(), ()> {
    // Keep the device sink alive until the player has drained. This worker may
    // wait on a full local device queue; the decoder and viewers never do.
    let (_sink, player) = super::open_windows_output(device.to_owned())
        .await
        .ok_or(())?;
    loop {
        let gain = gain();
        player.append(rodio::buffer::SamplesBuffer::new(
            std::num::NonZeroU16::MIN,
            std::num::NonZeroU32::new(48_000).unwrap(),
            frame
                .into_iter()
                .map(|sample| f32::from(scale(sample, gain)) / 32768.0)
                .collect::<Vec<_>>(),
        ));
        while player.len() >= 12 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let Some(next) = incoming.recv().await else {
            break;
        };
        frame = next;
    }
    while !player.empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

fn scale(sample: i16, gain: f32) -> i16 {
    (f32::from(sample) * gain) as i16
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Poll;

    #[tokio::test]
    async fn prefill_waits_for_pcm_and_preserves_frames_across_a_decoder_gap() {
        let (send, mut receive) = mpsc::channel(MAILBOX_FRAMES);
        let mut first = Box::pin(prefill(&mut receive));
        for number in 1..=5 {
            send.send(vec![number; MUSIC_FRAME_SAMPLES]).await.unwrap();
        }
        assert!(matches!(futures_util::poll!(first.as_mut()), Poll::Pending));
        // One picture delays the following audio. The sink hasn't been opened
        // yet, so it cannot underflow or substitute silence for that PCM.
        for number in 6..=10 {
            send.send(vec![number; MUSIC_FRAME_SAMPLES]).await.unwrap();
        }
        let first = first.await;
        assert_eq!(first.len(), PREFILL_SAMPLES);
        for (index, samples) in first.chunks_exact(MUSIC_FRAME_SAMPLES).enumerate() {
            assert!(samples.iter().all(|&sample| sample == index as i16 + 1));
        }
    }

    #[tokio::test]
    async fn short_eof_returns_unpadded_audio() {
        let (send, mut receive) = mpsc::channel(MAILBOX_FRAMES);
        assert!(send.send(vec![1, 2, 3]).await.is_ok());
        drop(send);
        assert_eq!(prefill(&mut receive).await, [1, 2, 3]);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn pipe_writes_primed_frames_and_tail_in_order_without_dropping_when_full() {
        use tokio::io::AsyncReadExt;
        let (send, mut receive) = mpsc::channel(MAILBOX_FRAMES);
        for number in 1..=11_i16 {
            send.send(vec![number * 2; MUSIC_FRAME_SAMPLES])
                .await
                .unwrap();
        }
        drop(send);
        let first = prefill(&mut receive).await;
        let (output, mut device) = tokio::io::duplex(256);
        let (result, bytes) = tokio::join!(write_pcm(output, first, receive, || 0.5), async {
            let mut bytes = Vec::new();
            device.read_to_end(&mut bytes).await.unwrap();
            bytes
        });
        result.unwrap();
        assert_eq!(bytes.len(), 11 * MUSIC_FRAME_SAMPLES * 2);
        for (index, frame) in bytes.chunks_exact(MUSIC_FRAME_SAMPLES * 2).enumerate() {
            assert!(frame
                .as_chunks::<2>()
                .0
                .iter()
                .all(|pair| i16::from_le_bytes(*pair) == index as i16 + 1));
        }
    }
}
