use super::*;
use crate::voice::{
    room::grant_allows_microphone, screen::grant_allows_screen, video_view::playback_track_name,
};
use livekit::{
    options::VideoEncoding,
    webrtc::{
        prelude::{I420Buffer, RtcVideoSource, VideoFrame, VideoResolution, VideoRotation},
        video_source::native::NativeVideoSource,
    },
};
use livekit_protocol::ParticipantPermission;
use std::{borrow::Cow, collections::VecDeque, time::Duration};
use tokio::task::JoinHandle;

pub(super) const MUSIC_FRAME_SAMPLES: usize = 480;

pub(in crate::voice) enum MusicPcmCommand {
    Samples(Vec<i16>),
    VideoSamples(Vec<i16>),
    FinishVideo(oneshot::Sender<()>),
    Flush,
}

const VIDEO_PREBUFFER_TICKS: u8 = 3; // 30 ms on the 10 ms capture clock.
const MAX_QUEUED_SAMPLES: usize = 10 * MUSIC_FRAME_SAMPLES;

#[derive(Default)]
struct PcmPlayout {
    queued: VecDeque<i16>,
    video_prebuffer: Option<u8>,
    finishing: Option<oneshot::Sender<()>>,
}

impl PcmPlayout {
    fn push(&mut self, frame: Vec<i16>, video: bool) {
        if video {
            // The decoder paces PCM on the picture clock. Start a few ticks
            // behind it so a late picture doesn't leave a hole in the audio.
            self.video_prebuffer.get_or_insert(VIDEO_PREBUFFER_TICKS);
        } else {
            self.video_prebuffer = None;
        }
        let frame = &frame[frame.len().saturating_sub(MAX_QUEUED_SAMPLES)..];
        let excess = (self.queued.len() + frame.len()).saturating_sub(MAX_QUEUED_SAMPLES);
        self.queued.drain(..excess);
        self.queued.extend(frame);
    }

    fn next_frame(&mut self) -> [i16; MUSIC_FRAME_SAMPLES] {
        let mut pcm = [0; MUSIC_FRAME_SAMPLES];
        if self.finishing.is_none() {
            if self.queued.is_empty() {
                // After an actual underrun, buffer again when PCM returns.
                self.video_prebuffer = None;
                return pcm;
            }
            if let Some(ticks) = self.video_prebuffer.as_mut().filter(|ticks| **ticks > 0) {
                *ticks -= 1;
                return pcm;
            }
        }
        let len = pcm.len().min(self.queued.len());
        for (sample, queued) in pcm[..len].iter_mut().zip(self.queued.drain(..len)) {
            *sample = queued;
        }
        pcm
    }

    fn take_drained(&mut self) -> Option<oneshot::Sender<()>> {
        if self.queued.is_empty() && self.finishing.is_some() {
            self.video_prebuffer = None;
            self.finishing.take()
        } else {
            None
        }
    }

    fn flush(&mut self) {
        self.queued.clear();
        self.video_prebuffer = None;
        self.finishing = None;
    }
}

pub(in crate::voice) fn native_music_track() -> (
    LocalAudioTrack,
    NativeAudioSource,
    mpsc::Sender<MusicPcmCommand>,
    mpsc::Receiver<MusicPcmCommand>,
) {
    let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100);
    let track =
        LocalAudioTrack::create_audio_track("music", RtcAudioSource::Native(source.clone()));
    let (sender, incoming) = mpsc::channel::<MusicPcmCommand>(10);
    (track, source, sender, incoming)
}

pub(super) const VIDEO_PUBLISH_DENIED: &str =
    "You need video and microphone publishing permission to play video in this call.";

pub(super) fn allows_video_playback(permission: Option<&ParticipantPermission>) -> bool {
    grant_allows_microphone(permission) && grant_allows_screen(permission)
}

#[derive(Default)]
struct SeekVisibility {
    hidden: bool,
}

impl SeekVisibility {
    fn hide(&mut self, track: &LocalVideoTrack) {
        if !track.is_muted() {
            self.hidden = true;
            track.mute();
        }
    }

    fn reveal(&mut self, track: &LocalVideoTrack) {
        // Do not undo a mute that was already present when seeking.
        if std::mem::take(&mut self.hidden) {
            track.unmute();
        }
    }
}

pub(super) struct VideoPublication {
    source: NativeVideoSource,
    participant: LocalParticipant,
    track: Option<LocalVideoTrack>,
    visibility: SeekVisibility,
    width: u32,
    height: u32,
}

impl VideoPublication {
    pub(super) async fn publish(
        room: &Room,
        item: &str,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self, &'static str> {
        let participant = room.local_participant();
        if !allows_video_playback(participant.permission().as_ref()) {
            return Err(VIDEO_PUBLISH_DENIED);
        }
        let name = playback_track_name(item);
        // Once publish starts, collect its result even if the host is aborted.
        // An unclaimed guard will immediately mute and retire the track.
        tokio::spawn(async move {
            let source = NativeVideoSource::new(VideoResolution { width, height }, false);
            let track =
                LocalVideoTrack::create_video_track(&name, RtcVideoSource::Native(source.clone()));
            tokio::time::timeout(
                Duration::from_secs(8),
                participant.publish_track(
                    LocalTrack::Video(track.clone()),
                    TrackPublishOptions {
                        simulcast: false,
                        video_encoding: Some(VideoEncoding {
                            max_bitrate: 1_200_000,
                            max_framerate: f64::from(fps),
                        }),
                        ..playback_publish_options(TrackSource::Screenshare)
                    },
                ),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or("Could not publish shared video in this call.")?;
            Ok(Self {
                source,
                participant,
                track: Some(track),
                visibility: SeekVisibility::default(),
                width,
                height,
            })
        })
        .await
        .map_err(|_| "Could not start the shared video publisher.")?
    }

    pub(super) fn hide_stale_frame(&mut self) {
        if let Some(track) = &self.track {
            self.visibility.hide(track);
        }
    }

    pub(super) fn frame(&mut self, raw: &[u8]) {
        let (w, h) = (self.width as usize, self.height as usize);
        let (raw_y, chroma) = raw.split_at(w * h);
        let (raw_u, raw_v) = chroma.split_at(w * h / 4);
        let mut buffer = I420Buffer::new(self.width, self.height);
        let (sy, su, sv) = buffer.strides();
        let (y, u, v) = buffer.data_mut();
        copy_plane(raw_y, y, w, sy as usize);
        copy_plane(raw_u, u, w / 2, su as usize);
        copy_plane(raw_v, v, w / 2, sv as usize);
        // Resume visibility only once a frame from the new position is ready.
        if let Some(track) = &self.track {
            self.visibility.reveal(track);
        }
        let _ = self
            .source
            .capture_frame(&VideoFrame::new(VideoRotation::VideoRotation0, buffer));
    }

    pub(super) async fn close(mut self) {
        if let Some(cleanup) = self.retire() {
            let _ = cleanup.await;
        }
    }

    fn retire(&mut self) -> Option<JoinHandle<()>> {
        let track = self.track.take()?;
        track.mute();
        let participant = self.participant.clone();
        Some(tokio::spawn(async move {
            // The SDK can assign a new SID to the same track on full reconnect.
            let _ = tokio::time::timeout(
                Duration::from_secs(3),
                participant.unpublish_track(&track.sid()),
            )
            .await;
        }))
    }
}

impl Drop for VideoPublication {
    fn drop(&mut self) {
        self.retire();
    }
}

fn copy_plane(src: &[u8], dst: &mut [u8], width: usize, stride: usize) {
    for (row, out) in src.chunks_exact(width).zip(dst.chunks_mut(stride)) {
        out[..width].copy_from_slice(row);
    }
}

pub(super) async fn capture(
    source: NativeAudioSource,
    mut incoming: mpsc::Receiver<MusicPcmCommand>,
) {
    let mut playout = PcmPlayout::default();
    let mut interval = tokio::time::interval(Duration::from_millis(10));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        while let Ok(command) = incoming.try_recv() {
            match command {
                MusicPcmCommand::Samples(frame) => playout.push(frame, false),
                MusicPcmCommand::VideoSamples(frame) => playout.push(frame, true),
                MusicPcmCommand::FinishVideo(drained) => playout.finishing = Some(drained),
                MusicPcmCommand::Flush => {
                    playout.flush();
                    source.clear_buffer();
                }
            }
        }
        let pcm = playout.next_frame();
        let frame = AudioFrame {
            data: Cow::Borrowed(&pcm),
            sample_rate: 48_000,
            num_channels: 1,
            samples_per_channel: MUSIC_FRAME_SAMPLES as u32,
        };
        if source.capture_frame(&frame).await.is_err() {
            break;
        }
        if let Some(drained) = playout.take_drained() {
            let _ = drained.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use livekit::webrtc::video_stream::native::NativeVideoStream;
    use livekit_protocol::TrackSource as GrantSource;

    #[test]
    fn video_audio_stays_contiguous_when_picture_submission_misses_a_tick() {
        let mut playout = PcmPlayout::default();
        let mut next = 1;
        let mut played = Vec::new();
        for tick in 0..16 {
            // Picture submission delays audio at the 40 ms boundary. That
            // frame and the next audio frame arrive before the following tick.
            let count = match tick {
                4 | 8 | 12 => 0,
                5 | 9 | 13 => 2,
                _ => 1,
            };
            for _ in 0..count {
                playout.push(vec![next; MUSIC_FRAME_SAMPLES], true);
                next += 1;
            }
            let frame = playout.next_frame();
            assert_eq!(frame, [frame[0]; MUSIC_FRAME_SAMPLES]);
            if tick < VIDEO_PREBUFFER_TICKS {
                assert_eq!(frame[0], 0);
            } else {
                played.push(frame[0]);
            }
        }
        assert_eq!(played, (1..=13).collect::<Vec<_>>());
    }

    #[test]
    fn video_audio_drains_a_clip_shorter_than_the_prebuffer() {
        let mut playout = PcmPlayout::default();
        playout.push(vec![1; MUSIC_FRAME_SAMPLES], true);
        assert_eq!(playout.next_frame(), [0; MUSIC_FRAME_SAMPLES]);
        playout.push(vec![2; 100], true);
        let (drained, mut done) = oneshot::channel();
        playout.finishing = Some(drained);
        assert_eq!(playout.next_frame(), [1; MUSIC_FRAME_SAMPLES]);
        assert!(playout.take_drained().is_none());
        let frame = playout.next_frame();
        assert_eq!(frame[..100], [2; 100]);
        assert_eq!(frame[100..], [0; MUSIC_FRAME_SAMPLES - 100]);
        playout.take_drained().unwrap().send(()).unwrap();
        assert_eq!(done.try_recv(), Ok(()));
    }

    #[test]
    fn flushing_video_cancels_the_tail_and_restarts_priming() {
        let mut playout = PcmPlayout::default();
        playout.push(vec![1; MUSIC_FRAME_SAMPLES], true);
        let (drained, mut done) = oneshot::channel();
        playout.finishing = Some(drained);
        playout.flush();
        assert_eq!(done.try_recv(), Err(oneshot::error::TryRecvError::Closed));
        assert_eq!(playout.next_frame(), [0; MUSIC_FRAME_SAMPLES]);

        playout.push(vec![2; MUSIC_FRAME_SAMPLES], true);
        for _ in 0..VIDEO_PREBUFFER_TICKS {
            assert_eq!(playout.next_frame(), [0; MUSIC_FRAME_SAMPLES]);
        }
        assert_eq!(playout.next_frame(), [2; MUSIC_FRAME_SAMPLES]);
        playout.push(vec![3; MUSIC_FRAME_SAMPLES], false);
        assert_eq!(playout.next_frame(), [3; MUSIC_FRAME_SAMPLES]);
    }

    #[test]
    fn playback_audio_and_video_share_one_dedicated_stream() {
        let audio = playback_publish_options(TrackSource::Microphone);
        let video = playback_publish_options(TrackSource::Screenshare);
        assert_eq!(audio.stream, video.stream);
        assert!(!audio.stream.is_empty());
        assert_eq!(audio.source, TrackSource::Microphone);
        assert_eq!(video.source, TrackSource::Screenshare);
    }

    #[test]
    fn video_playback_needs_both_source_grants() {
        assert!(!allows_video_playback(None));
        let mut grants = ParticipantPermission {
            can_publish: true,
            ..Default::default()
        };
        assert!(allows_video_playback(Some(&grants)));
        for only in [
            GrantSource::Microphone,
            GrantSource::ScreenShare,
            GrantSource::Camera,
        ] {
            grants.can_publish_sources = vec![only as i32];
            assert!(!allows_video_playback(Some(&grants)));
        }
        grants.can_publish_sources = vec![
            GrantSource::Microphone as i32,
            GrantSource::ScreenShare as i32,
        ];
        assert!(allows_video_playback(Some(&grants)));
        grants.can_publish = false;
        assert!(!allows_video_playback(Some(&grants)));
    }

    #[tokio::test]
    async fn paused_seek_hides_only_playback_video_until_replacement() {
        let make_track = |name| {
            let source = NativeVideoSource::new(
                VideoResolution {
                    width: 16,
                    height: 16,
                },
                false,
            );
            LocalVideoTrack::create_video_track(name, RtcVideoSource::Native(source))
        };
        let playback = make_track("playback");
        let other = make_track("screen");
        let mut visibility = SeekVisibility::default();
        visibility.hide(&playback);
        visibility.hide(&playback); // Repeated paused seeks keep the original hide in effect.
        assert!(playback.is_muted());
        assert!(!other.is_muted());
        visibility.reveal(&playback);
        assert!(!playback.is_muted());

        playback.mute();
        visibility.hide(&playback);
        visibility.reveal(&playback);
        assert!(playback.is_muted());
    }

    #[tokio::test]
    async fn native_video_track_supports_local_preview_without_a_subscriber() {
        let (width, height) = (640, 360);
        let source = NativeVideoSource::new(VideoResolution { width, height }, false);
        let track = LocalVideoTrack::create_video_track(
            "preview-test",
            RtcVideoSource::Native(source.clone()),
        );
        let mut stream = NativeVideoStream::new(track.rtc_track());
        let mut buffer = I420Buffer::new_black(width, height);
        buffer.data_mut().0.fill(83);
        let _ = source.capture_frame(&VideoFrame::new(VideoRotation::VideoRotation0, buffer));
        let frame = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (frame.buffer.width(), frame.buffer.height()),
            (width, height)
        );
        assert_eq!(frame.buffer.to_i420().data().0[0], 83);
    }
}
