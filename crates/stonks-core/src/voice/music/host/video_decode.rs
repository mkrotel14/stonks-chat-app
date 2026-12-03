//! A single FFmpeg demux/decode pipeline for shared video and its audio.
use serde::Deserialize;
use std::{collections::VecDeque, io, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::mpsc,
    task::JoinHandle,
    time::{sleep_until, Instant},
};

use super::super::{
    publisher::MUSIC_FRAME_SAMPLES,
    resolver::{
        media_helper::{capture, executable, local_arg, process, read_error_prefix, Helper},
        ResolvedMedia,
    },
};

pub(in crate::voice::music) const WIDTH: u32 = 640;
pub(in crate::voice::music) const HEIGHT: u32 = 360;
pub(in crate::voice::music) const FPS: u32 = 25;
const FRAME_SIZE: usize = (WIDTH * HEIGHT * 3 / 2) as usize;
const SAMPLE_RATE: u64 = 48_000;
const VIDEO_SAMPLES: u64 = SAMPLE_RATE / FPS as u64;
const AUDIO_BYTES: usize = MUSIC_FRAME_SAMPLES * 2;
const MAX_INTERLEAVE_SAMPLES: u64 = SAMPLE_RATE / 2;

pub(super) enum Frame {
    Video(Vec<u8>),
    Audio([u8; AUDIO_BYTES], usize),
}

struct TimedFrame {
    sample: u64,
    frame: Frame,
}

#[derive(Clone, Copy)]
pub(super) enum Timeline {
    Muxed,
    Split {
        origin: f64,
        video_input_start: f64,
        audio_input_start: f64,
    },
}

impl Timeline {
    /// FFmpeg normally rebases each input independently. For two URLs we need
    /// the selected streams' common origin and each demuxer's seek origin.
    pub(super) async fn prepare(
        helper: &Helper,
        media: &ResolvedMedia,
        local: bool,
    ) -> Result<Self, String> {
        let Some(audio_url) = &media.separate_audio_url else {
            return Ok(Self::Muxed);
        };
        let (video, audio) = tokio::try_join!(
            probe_start(helper, &media.stream_url, "V:0", local),
            probe_start(helper, audio_url, "a:0", local),
        )?;
        Ok(Self::Split {
            origin: video.stream.min(audio.stream),
            video_input_start: video.input,
            audio_input_start: audio.input,
        })
    }
}

struct StartTimes {
    input: f64,
    stream: f64,
}

#[derive(Deserialize)]
struct ProbeTimestamps {
    start_time: Option<String>,
}

#[derive(Deserialize)]
struct ProbeOutput {
    streams: Vec<ProbeTimestamps>,
    format: Option<ProbeTimestamps>,
    #[serde(default)]
    packets: Vec<ProbePacket>,
}

#[derive(Deserialize)]
struct ProbePacket {
    pts_time: Option<String>,
    dts_time: Option<String>,
}

fn start_times(output: &[u8]) -> Option<StartTimes> {
    fn parse(value: Option<&str>) -> Option<f64> {
        value?.parse::<f64>().ok().filter(|time| time.is_finite())
    }
    let output: ProbeOutput = serde_json::from_slice(output).ok()?;
    let input = output
        .format
        .as_ref()
        .and_then(|format| parse(format.start_time.as_deref()));
    let stream = parse(output.streams.first()?.start_time.as_deref())
        .or_else(|| {
            // Container/stream start_time can be absent even when the packets
            // carry valid timestamps. Prefer PTS over decode order for video.
            let first = |timestamp: fn(&ProbePacket) -> Option<&str>| {
                output
                    .packets
                    .iter()
                    .filter_map(|packet| parse(timestamp(packet)))
                    .min_by(f64::total_cmp)
            };
            first(|packet| packet.pts_time.as_deref())
                .or_else(|| first(|packet| packet.dts_time.as_deref()))
        })
        .or(input)?;
    Some(StartTimes {
        input: input.unwrap_or(0.0),
        stream,
    })
}

async fn probe_start(
    helper: &Helper,
    url: &str,
    select: &str,
    local: bool,
) -> Result<StartTimes, String> {
    let stream = if select == "V:0" { "video" } else { "audio" };
    let ffprobe = executable("ffprobe")
        .map_err(|_| "FFprobe is required to synchronize split video and audio streams.")?;
    let args = helper
        .plan(&["plan-probe", local_arg(local), select, url])
        .await
        .map_err(|_| {
            format!("Could not prepare the separate {stream} stream for synchronization.")
        })?;
    let mut command = process(&ffprobe);
    command.args(args).stderr(Stdio::piped());
    let result = tokio::time::timeout(Duration::from_secs(12), capture(command, None, 64 * 1024))
        .await
        .map_err(|_| {
            format!("Timed out reading the separate {stream} stream for synchronization.")
        })?
        .map_err(|_| format!("Could not read the separate {stream} stream for synchronization."))?;
    if !result.status.success() {
        return Err(ffmpeg_error(&result.stderr).map_or_else(
            || format!("FFprobe could not open the separate {stream} stream."),
            str::to_owned,
        ));
    }
    start_times(&result.stdout)
        .ok_or_else(|| format!("The separate {stream} stream did not provide usable timestamps."))
}

pub(super) struct Decoder {
    incoming: mpsc::Receiver<io::Result<TimedFrame>>,
    task: JoinHandle<()>,
    pending: Option<TimedFrame>,
    origin: Option<Instant>,
    end_sample: u64,
}

impl Decoder {
    pub(super) async fn spawn(
        helper: &Helper,
        ffmpeg: &Path,
        media: &ResolvedMedia,
        local_file: bool,
        elapsed_samples: u64,
        timeline: &Timeline,
    ) -> io::Result<Self> {
        let mut child = command(helper, ffmpeg, media, local_file, elapsed_samples, timeline)
            .await?
            .spawn()?;
        let stdout = child.stdout.take().expect("FFmpeg stdout is piped");
        let stderr = child.stderr.take().expect("FFmpeg stderr is piped");
        // Backpressure reaches FFmpeg via the OS pipe. Decoding never queues
        // more than two packets plus the frames held by the producer/consumer.
        let (outgoing, incoming) = mpsc::channel(2);
        let task = tokio::spawn(async move {
            let frames = &outgoing;
            // Own the child here so an invalid stream drops it before waiting
            // for stderr EOF. Drain stderr concurrently to avoid a full pipe.
            let decode = async move {
                let mut avi = Avi::open(stdout).await?;
                let mut ordered = Interleave::default();
                while let Some(frame) = avi.read().await? {
                    ordered.push(frame);
                    while let Some(frame) = ordered.pop(false) {
                        if frames.send(Ok(frame)).await.is_err() {
                            return Ok(());
                        }
                    }
                }
                while let Some(frame) = ordered.pop(true) {
                    if frames.send(Ok(frame)).await.is_err() {
                        return Ok(());
                    }
                }
                child
                    .wait()
                    .await?
                    .success()
                    .then_some(())
                    .ok_or_else(invalid_stream)
            };
            let (result, stderr) = tokio::join!(decode, read_error_prefix(stderr));
            if let Err(error) = result {
                let fallback = match error.kind() {
                    io::ErrorKind::UnexpectedEof => {
                        "FFmpeg stopped before it produced a complete video stream."
                    }
                    _ => "FFmpeg did not produce valid video frames from this source.",
                };
                let message = ffmpeg_error(&stderr).unwrap_or(fallback);
                crate::voice::diagnostics::record(format_args!(
                    "playback.video_decode_failed reason={message}"
                ));
                let _ = outgoing.send(Err(io::Error::other(message))).await;
            }
        });
        Ok(Self {
            incoming,
            task,
            pending: None,
            origin: None,
            end_sample: 0,
        })
    }

    pub(super) async fn preview(
        helper: &Helper,
        ffmpeg: &Path,
        media: &ResolvedMedia,
        local_file: bool,
        elapsed_samples: u64,
        timeline: &Timeline,
    ) -> Option<Vec<u8>> {
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut decoder =
                Self::spawn(helper, ffmpeg, media, local_file, elapsed_samples, timeline)
                    .await
                    .ok()?;
            while let Some((_, frame)) = decoder.next().await.ok()? {
                if let Frame::Video(pixels) = frame {
                    return Some(pixels);
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
    }

    /// Cancel-safe: a room command may win the select while the frame is waiting for its clock.
    pub(super) async fn next(&mut self) -> io::Result<Option<(u64, Frame)>> {
        if self.pending.is_none() {
            self.pending = match self.incoming.recv().await.transpose()? {
                Some(frame) => Some(frame),
                None => {
                    if let Some(origin) = self.origin {
                        sleep_until(origin + sample_offset(self.end_sample)).await;
                    }
                    return Ok(None);
                }
            };
        }
        let pending = self.pending.as_ref().unwrap();
        let offset = sample_offset(pending.sample);
        let now = Instant::now();
        let origin = self.origin.get_or_insert(now);
        let at = *origin + offset;
        // If startup, network or decoding stalls, don't burst the recovered
        // audio through the WebRTC queue. Rebase both streams, not just video.
        if now.saturating_duration_since(at) > Duration::from_millis(150) {
            *origin += now - at;
        } else {
            sleep_until(at).await;
        }
        Ok(self.pending.take().map(|pending| {
            let len = match &pending.frame {
                Frame::Video(_) => VIDEO_SAMPLES,
                Frame::Audio(_, len) => (*len / 2) as u64,
            };
            let end_sample = pending.sample + len;
            self.end_sample = self.end_sample.max(end_sample);
            (end_sample, pending.frame)
        }))
    }
}

fn sample_offset(sample: u64) -> Duration {
    Duration::from_micros(sample.saturating_mul(1_000_000) / SAMPLE_RATE)
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // Aborting the reader drops its kill-on-drop child, including on seek,
        // pause, supersession or room shutdown while FFmpeg isn't producing.
        self.task.abort();
    }
}

async fn command(
    helper: &Helper,
    ffmpeg: &Path,
    media: &ResolvedMedia,
    local: bool,
    elapsed_samples: u64,
    timeline: &Timeline,
) -> io::Result<Command> {
    let elapsed_samples = elapsed_samples.to_string();
    let mut args = vec![
        "plan-video",
        local_arg(local),
        &elapsed_samples,
        &media.stream_url,
    ];
    let (origin, video_input_start, audio_input_start);
    if let Timeline::Split {
        origin: start,
        video_input_start: video,
        audio_input_start: audio,
    } = timeline
    {
        origin = start.to_string();
        video_input_start = video.to_string();
        audio_input_start = audio.to_string();
        let audio_url = media
            .separate_audio_url
            .as_deref()
            .ok_or_else(|| io::Error::other("Missing split audio input"))?;
        args.extend([audio_url, &origin, &video_input_start, &audio_input_start]);
    }
    let mut command = process(ffmpeg);
    command
        .args(helper.plan(&args).await?)
        .stderr(Stdio::piped());
    Ok(command)
}

// FFmpeg can print signed URLs and credentials. Only surface fixed messages,
// never its raw output (even in the local export).
fn ffmpeg_error(stderr: &[u8]) -> Option<&'static str> {
    let error = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if error.contains("403 forbidden")
        || error.contains("server returned 403")
        || error.contains("401 unauthorized")
        || error.contains("server returned 401")
    {
        Some("The video server refused access to the stream.")
    } else if error.contains("404 not found") || error.contains("server returned 404") {
        Some("The video stream is no longer available on the source server.")
    } else if error.contains("timed out") {
        Some("The video stream timed out while loading.")
    } else if error.contains("matches no streams") {
        Some("This source does not contain the video or audio track required for playback.")
    } else if error.contains("decoder") && error.contains("not found") {
        Some("This FFmpeg build does not have the decoder needed for the video.")
    } else {
        None
    }
}

fn invalid_stream() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid FFmpeg video output")
}

#[derive(Default)]
struct Interleave {
    video: VecDeque<TimedFrame>,
    audio: VecDeque<TimedFrame>,
    furthest: u64,
    emitted: u64,
}

impl Interleave {
    fn push(&mut self, frame: TimedFrame) {
        // Beyond the reorder window a late packet would only rewind one stream.
        if frame.sample < self.emitted {
            return;
        }
        self.furthest = self.furthest.max(frame.sample);
        match frame.frame {
            Frame::Video(_) => self.video.push_back(frame),
            Frame::Audio(_, _) => self.audio.push_back(frame),
        }
    }

    fn pop(&mut self, eof: bool) -> Option<TimedFrame> {
        // FFmpeg can emit one stream ahead of the other when its muxer hits
        // the interleave limit. Reorder before scheduling, but don't wait
        // forever (or buffer indefinitely) when a clip has absent/short audio.
        let both = !self.video.is_empty() && !self.audio.is_empty();
        let queue = match (self.video.front(), self.audio.front()) {
            (Some(v), Some(a)) if v.sample <= a.sample => &mut self.video,
            (Some(_), Some(_)) => &mut self.audio,
            (Some(_), None) => &mut self.video,
            (None, Some(_)) => &mut self.audio,
            _ => return None,
        };
        let front = queue.front()?;
        if eof || both || self.furthest.saturating_sub(front.sample) >= MAX_INTERLEAVE_SAMPLES {
            self.emitted = front.sample;
            queue.pop_front()
        } else {
            None
        }
    }
}

struct Avi<R> {
    input: R,
    video_sample: u64,
    audio_sample: u64,
}

impl<R: AsyncRead + Unpin> Avi<R> {
    async fn open(mut input: R) -> io::Result<Self> {
        let mut riff = [0; 12];
        input.read_exact(&mut riff).await?;
        if !riff.starts_with(b"RIFF") || !riff.ends_with(b"AVI ") {
            return Err(invalid_stream());
        }
        // Parse only the layout produced by our non-seekable FFmpeg AVI muxer.
        // Skip the format headers without allocating from a declared size.
        loop {
            let mut head = [0; 8];
            input.read_exact(&mut head).await?;
            let mut len = chunk_size(&head);
            if head.starts_with(b"LIST") {
                let mut tag = [0; 4];
                len = len.checked_sub(4).ok_or_else(invalid_stream)?;
                input.read_exact(&mut tag).await?;
                if &tag == b"movi" {
                    break;
                }
            }
            if len > 1024 * 1024 {
                return Err(invalid_stream());
            }
            if tokio::io::copy(
                &mut (&mut input).take((len + len % 2) as u64),
                &mut tokio::io::sink(),
            )
            .await?
                != (len + len % 2) as u64
            {
                return Err(invalid_stream());
            }
        }
        Ok(Self {
            input,
            video_sample: 0,
            audio_sample: 0,
        })
    }

    async fn read(&mut self) -> io::Result<Option<TimedFrame>> {
        let mut head = [0; 8];
        if self.input.read(&mut head[..1]).await? == 0 {
            return Ok(None);
        }
        self.input.read_exact(&mut head[1..]).await?;
        let len = chunk_size(&head);
        let (sample, frame) = match &head[..4] {
            b"00dc" | b"00db" if len == FRAME_SIZE => {
                let mut pixels = vec![0; FRAME_SIZE];
                self.input.read_exact(&mut pixels).await?;
                let sample = self.video_sample;
                self.video_sample += VIDEO_SAMPLES;
                (sample, Frame::Video(pixels))
            }
            b"01wb" if len > 0 && len <= AUDIO_BYTES && len % 2 == 0 => {
                let mut pcm = [0; AUDIO_BYTES];
                self.input.read_exact(&mut pcm[..len]).await?;
                let sample = self.audio_sample;
                self.audio_sample += (len / 2) as u64;
                (sample, Frame::Audio(pcm, len))
            }
            _ => return Err(invalid_stream()),
        };
        Ok(Some(TimedFrame { sample, frame }))
    }
}

fn chunk_size(header: &[u8; 8]) -> usize {
    u32::from_le_bytes(header[4..].try_into().unwrap()) as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn ffmpeg_errors_are_bounded_and_do_not_contain_source_details() {
        let mut stderr =
            b"https://example.org/private?token=secret: Server returned 403 Forbidden\n".to_vec();
        const MAX_ERROR_BYTES: usize = 8 * 1024;
        stderr.resize(MAX_ERROR_BYTES * 2, b' ');
        let prefix = read_error_prefix(stderr.as_slice()).await;
        assert_eq!(prefix.len(), MAX_ERROR_BYTES);
        assert_eq!(
            ffmpeg_error(&prefix),
            Some("The video server refused access to the stream.")
        );
        assert_eq!(
            ffmpeg_error(b"Stream map '0:V:0' matches no streams."),
            Some("This source does not contain the video or audio track required for playback.")
        );
        assert_eq!(
            ffmpeg_error(b"unrecognized detail https://example.org/private"),
            None
        );
    }

    #[test]
    fn probe_distinguishes_stream_timestamps_from_demuxer_seek_origins() {
        let times = start_times(
            br#"{"streams":[{"start_time":"6.000000"}],"format":{"start_time":"5.500000"}}"#,
        )
        .unwrap();
        assert_eq!(times.stream, 6.0);
        assert_eq!(times.input, 5.5);
        let times = start_times(br#"{"streams":[{}],"format":{"start_time":"5.000000"}}"#).unwrap();
        assert_eq!(times.stream, 5.0);
        assert_eq!(times.input, 5.0);
        assert!(start_times(br#"{"streams":[{}],"format":{"start_time":"NaN"}}"#).is_none());
    }

    #[test]
    fn falls_back_to_packet_timestamps_without_inventing_a_stream_origin() {
        let times = start_times(
            br#"{
            "streams":[{}], "format":{},
            "packets":[{"pts_time":"2.5","dts_time":"0.0"},{"pts_time":"1.5","dts_time":"0.5"}]
        }"#,
        )
        .unwrap();
        assert_eq!(times.input, 0.0);
        assert_eq!(times.stream, 1.5);
        let times = start_times(
            br#"{
            "streams":[{"start_time":"N/A"}], "packets":[{"dts_time":"-0.02"}]
        }"#,
        )
        .unwrap();
        assert_eq!(times.stream, -0.02);
        assert!(start_times(
            br#"{"streams":[],"format":{"start_time":"0.0"},"packets":[{"pts_time":"0.0"}]}"#
        )
        .is_none());
    }

    #[test]
    fn reorders_streams_but_keeps_the_wait_bounded() {
        let audio = |sample| TimedFrame {
            sample,
            frame: Frame::Audio([0; AUDIO_BYTES], AUDIO_BYTES),
        };
        let video = |sample| TimedFrame {
            sample,
            frame: Frame::Video(Vec::new()),
        };
        let mut ordered = Interleave::default();
        ordered.push(audio(0));
        ordered.push(audio(480));
        assert!(ordered.pop(false).is_none());
        ordered.push(video(0));
        assert!(matches!(ordered.pop(false).unwrap().frame, Frame::Video(_)));
        assert!(ordered.pop(false).is_none());
        ordered.push(video(VIDEO_SAMPLES));
        assert_eq!(ordered.pop(false).unwrap().sample, 0);
        assert_eq!(ordered.pop(false).unwrap().sample, 480);
        ordered.push(video(VIDEO_SAMPLES + MAX_INTERLEAVE_SAMPLES));
        assert_eq!(ordered.pop(false).unwrap().sample, VIDEO_SAMPLES);
        ordered.push(audio(960));
        assert_eq!(
            ordered.pop(true).unwrap().sample,
            VIDEO_SAMPLES + MAX_INTERLEAVE_SAMPLES
        );
        assert!(ordered.pop(true).is_none());
    }

    #[tokio::test]
    async fn rejects_short_or_oversized_raw_chunks_without_allocating_from_header() {
        let mut avi =
            Avi::open(&b"RIFF\xff\xff\xff\xffAVI LIST\xff\xff\xff\xffmovi00dc\xff\xff\xff\xff"[..])
                .await
                .unwrap();
        assert_eq!(
            avi.read().await.err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
        let mut avi =
            Avi::open(&b"RIFF\xff\xff\xff\xffAVI LIST\xff\xff\xff\xffmovi01wb\x02\x00"[..])
                .await
                .unwrap();
        assert_eq!(
            avi.read().await.err().unwrap().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    #[ignore = "requires the installed media helper, FFmpeg and FFprobe; decodes generated local fixtures only"]
    async fn ffmpeg_split_inputs_preserve_audio_delay_and_seek_on_the_common_timeline() {
        let ffmpeg = executable("ffmpeg").unwrap();
        let helper = Helper::connect().await.unwrap();
        let video = tempfile::NamedTempFile::new().unwrap();
        let audio = tempfile::NamedTempFile::new().unwrap();
        for (file, input, codec, start) in [
            (
                &video,
                "color=red:size=64x64:rate=25:d=3,drawbox=color=blue:t=fill:enable='gte(t,1)'",
                "mpeg4",
                "5",
            ),
            (&audio, "aevalsrc=0.1+0.1*t:s=48000:d=3", "pcm_s16le", "6"),
        ] {
            let status = tokio::time::timeout(
                Duration::from_secs(5),
                process(&ffmpeg)
                    .stdout(Stdio::null())
                    .args([
                        "-y",
                        "-v",
                        "error",
                        "-f",
                        "lavfi",
                        "-i",
                        input,
                        "-c",
                        codec,
                        "-output_ts_offset",
                        start,
                        "-f",
                        "matroska",
                    ])
                    .arg(file.path())
                    .status(),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(status.success());
        }
        let mut media = crate::voice::music::resolver::resolve_for_mode(
            video.path().to_str().unwrap(),
            true,
            super::super::MediaMode::Video,
        )
        .await
        .unwrap();
        media.separate_audio_url = Some(audio.path().to_str().unwrap().into());
        let timeline = Timeline::prepare(&helper, &media, true).await.unwrap();
        let initial = Decoder::preview(&helper, &ffmpeg, &media, true, 0, &timeline)
            .await
            .unwrap();
        let preview = Decoder::preview(&helper, &ffmpeg, &media, true, 72_000, &timeline)
            .await
            .unwrap();
        assert_eq!(preview.len(), FRAME_SIZE);
        let center = (HEIGHT / 2 * WIDTH + WIDTH / 2) as usize;
        assert_ne!(
            preview[center], initial[center],
            "seek preview reused the old picture"
        );
        for (seek, delay, signal) in [(0, 48_000, 3277), (24_000, 24_000, 3277), (72_000, 0, 4915)]
        {
            let output = tokio::time::timeout(
                Duration::from_secs(5),
                command(&helper, &ffmpeg, &media, true, seek, &timeline)
                    .await
                    .unwrap()
                    .output(),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(output.status.success());
            let mut avi = Avi::open(output.stdout.as_slice()).await.unwrap();
            let mut first_signal = None;
            let mut video_count = 0;
            while let Some(packet) = avi.read().await.unwrap() {
                match packet.frame {
                    Frame::Video(_) => video_count += 1,
                    Frame::Audio(pcm, len) if first_signal.is_none() => {
                        first_signal = pcm[..len].as_chunks::<2>().0.iter().enumerate().find_map(
                            |(i, bytes)| {
                                let sample = i16::from_le_bytes(*bytes);
                                (sample != 0).then_some((packet.sample + i as u64, sample))
                            },
                        );
                    }
                    _ => {}
                }
            }
            let (at, amplitude) = first_signal.unwrap();
            assert_eq!(
                at, delay,
                "wrong audio delay after seeking to sample {seek}"
            );
            assert!(
                (amplitude - signal).abs() <= 4,
                "wrong point in the source audio after seeking to sample {seek}"
            );
            assert_eq!(
                video_count,
                (3 * SAMPLE_RATE - seek).div_ceil(VIDEO_SAMPLES)
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires the installed media helper, FFmpeg and FFprobe; decodes generated local fixtures only"]
    async fn ffmpeg_interleaves_video_and_audio_and_supports_silent_clips() {
        use tokio::time::timeout;
        let ffmpeg = executable("ffmpeg").unwrap();
        let helper = Helper::connect().await.unwrap();
        for with_audio in [true, false] {
            let file = tempfile::NamedTempFile::new().unwrap();
            let mut fixture = process(&ffmpeg);
            fixture.stdout(Stdio::null()).args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:duration=0.4:rate=25",
            ]);
            if with_audio {
                fixture.args(["-f", "lavfi", "-i", "sine=sample_rate=48000:duration=0.4"]);
            }
            let status = timeout(
                Duration::from_secs(5),
                fixture
                    .args(["-c:v", "mpeg4", "-c:a", "pcm_s16le", "-f", "matroska"])
                    .arg(file.path())
                    .status(),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(status.success());
            let local = file.path().to_str().unwrap();
            let media = crate::voice::music::resolver::resolve_for_mode(
                local,
                true,
                super::super::MediaMode::Video,
            )
            .await
            .unwrap();
            let mut decoder = Decoder::spawn(&helper, &ffmpeg, &media, true, 0, &Timeline::Muxed)
                .await
                .unwrap();
            let start = Instant::now();
            let mut video_count = 0;
            let mut audio_samples = 0;
            while let Some((_, frame)) = timeout(Duration::from_secs(5), decoder.next())
                .await
                .unwrap()
                .unwrap()
            {
                match frame {
                    Frame::Video(bytes) => {
                        assert_eq!(bytes.len(), FRAME_SIZE);
                        video_count += 1;
                    }
                    Frame::Audio(_, len) => audio_samples += len / 2,
                }
                if with_audio {
                    assert!(
                        audio_samples.abs_diff(video_count * VIDEO_SAMPLES as usize)
                            <= 2 * VIDEO_SAMPLES as usize
                    );
                }
            }
            assert_eq!(video_count, 10);
            assert_eq!(audio_samples, if with_audio { 19_200 } else { 0 });
            assert!(start.elapsed() >= Duration::from_millis(350));

            if with_audio {
                // Map audio from a second input as for yt-dlp's split formats,
                // and verify that restarting at a seek applies to both inputs.
                let media = ResolvedMedia {
                    separate_audio_url: Some(local.into()),
                    ..media
                };
                let timeline = Timeline::prepare(&helper, &media, true).await.unwrap();
                let mut decoder = Decoder::spawn(&helper, &ffmpeg, &media, true, 9_600, &timeline)
                    .await
                    .unwrap();
                let mut video_count = 0;
                let mut audio_samples = 0;
                while let Some((_, frame)) = timeout(Duration::from_secs(5), decoder.next())
                    .await
                    .unwrap()
                    .unwrap()
                {
                    match frame {
                        Frame::Video(_) => video_count += 1,
                        Frame::Audio(_, len) => audio_samples += len / 2,
                    }
                }
                assert_eq!(video_count, 5);
                assert_eq!(audio_samples, 9_600);
            }
        }
    }
}
