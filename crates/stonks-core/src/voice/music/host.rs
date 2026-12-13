mod video_decode;
mod video_monitor;

use super::{
    protocol::{queue_is_bounded, MusicPacket, MusicQueueItem, MusicSnapshot},
    publisher::{
        allows_video_playback, MusicPcmCommand, VideoPublication, MUSIC_FRAME_SAMPLES,
        VIDEO_PUBLISH_DENIED,
    },
    queue::{
        insert_batch, insert_item, item_owner, remove_owner_items, update_item_metadata,
        BatchInsert, BatchInsertError, QueueFull, QueueInsert,
    },
    resolver::{
        media_helper::{
            executable, local_arg, process, read_error_prefix, Helper, ToolFailure,
            PLAYBACK_UNAVAILABLE,
        },
        resolve_for_mode, ResolvedMedia,
    },
    runtime::MusicRuntime,
    transport::publish_packet,
    *,
};
use crate::shared_media::diagnostics;
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::atomic::Ordering,
};
use std::{io, path::Path, process::Stdio, time::Duration};
use tokio::io::AsyncReadExt;
#[cfg(target_os = "linux")]
use tokio::io::AsyncWriteExt;
#[cfg(target_os = "linux")]
use tokio::process::Command;
use tokio::process::{Child, ChildStdout};

const QUEUE_FULL_ERROR: &str = "The shared music queue is full (100 tracks).";

#[derive(Debug, Clone)]
pub(in crate::voice) struct MusicSeekRequest {
    pub(super) session_id: String,
    pub(super) item_id: String,
    pub(super) requester_id: String,
    pub(super) observed_revision: u64,
    pub(super) observed_playback_epoch: u64,
    pub(super) request_id: String,
    pub(super) target_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::voice) struct MusicSeekOutcome {
    pub(super) revision: u64,
    pub(super) playback_epoch: u64,
    pub(super) elapsed_seconds: u64,
}

const MAX_PROCESSED_SEEKS: usize = 128;
type SeekRequestKey = (String, String);

#[derive(Default)]
pub(super) struct ProcessedSeeks {
    outcomes: HashMap<SeekRequestKey, MusicSeekOutcome>,
    order: VecDeque<SeekRequestKey>,
}

impl ProcessedSeeks {
    pub(super) fn outcome(&self, request: &MusicSeekRequest) -> Option<MusicSeekOutcome> {
        self.outcomes
            .get(&(request.requester_id.clone(), request.request_id.clone()))
            .copied()
    }

    pub(super) fn record(&mut self, request: &MusicSeekRequest, outcome: MusicSeekOutcome) {
        let key = (request.requester_id.clone(), request.request_id.clone());
        if self.outcomes.contains_key(&key) {
            return;
        }
        self.outcomes.insert(key.clone(), outcome);
        self.order.push_back(key);
        if self.order.len() > MAX_PROCESSED_SEEKS {
            if let Some(expired) = self.order.pop_front() {
                self.outcomes.remove(&expired);
            }
        }
    }
}

#[derive(Debug)]
pub(in crate::voice) enum MusicCommand {
    Add {
        item: MusicQueueItem,
        result: Option<tokio::sync::oneshot::Sender<Result<QueueInsert, QueueFull>>>,
    },
    AddBatch {
        observed_revision: u64,
        items: Vec<MusicQueueItem>,
        result: tokio::sync::oneshot::Sender<Result<BatchInsert, BatchInsertError>>,
    },
    UpdateMetadata {
        id: String,
        requester: String,
        title: String,
        source_url: String,
        artwork_url: Option<String>,
    },
    Remove(String),
    ParticipantLeft(String),
    Skip,
    Pause,
    Resume,
    Seek {
        request: MusicSeekRequest,
        result: tokio::sync::oneshot::Sender<Result<MusicSeekOutcome, ()>>,
    },
    Stop,
    Supersede,
}

pub(super) fn seek_target(
    request: &MusicSeekRequest,
    session_id: &str,
    item_id: &str,
    revision: u64,
    playback_epoch: u64,
    duration_seconds: Option<u64>,
) -> Option<u64> {
    let duration = duration_seconds?;
    (request.session_id == session_id
        && request.item_id == item_id
        && request.observed_revision <= revision
        && request.observed_playback_epoch == playback_epoch
        && duration > 1
        && request.target_seconds < duration)
        .then_some(request.target_seconds)
}

pub(super) fn participant_is_present(room: &Room, participant_id: &str) -> bool {
    room.local_participant().identity().to_string() == participant_id
        || room
            .remote_participants()
            .keys()
            .any(|identity| identity.to_string() == participant_id)
}

pub(super) fn commit_host_state(
    runtime: &mut MusicRuntime,
    generation: u64,
    state: MusicSnapshot,
) -> Option<MusicSnapshot> {
    if runtime.generation != generation || !state.has_bounded_queue() {
        return None;
    }
    runtime.set_snapshot(state.clone());
    Some(state)
}

async fn broadcast_host_state(
    room: &Room,
    runtime: &Arc<Mutex<MusicRuntime>>,
    generation: u64,
    identity: (&str, &str),
    revision: &mut u64,
    mut state: MusicSnapshot,
) -> bool {
    let (session_id, coordinator_id) = identity;
    *revision = revision.saturating_add(1);
    state.session_id = session_id.to_owned();
    state.revision = *revision;
    state.coordinator_id = Some(coordinator_id.to_owned());
    state.host_id = Some(room.local_participant().identity().to_string());
    let state = {
        let mut locked = runtime.lock().await;
        let Some(state) = commit_host_state(&mut locked, generation, state) else {
            return false;
        };
        if locked.reconnect_host.is_some() {
            // Keep the worker alive, but don't advertise its timeline until
            // peers have had a chance to report a successor.
            return false;
        }
        state
    };
    if runtime.lock().await.generation != generation {
        return false;
    }
    publish_packet(room, &MusicPacket::State { state })
        .await
        .is_ok()
}

#[cfg(target_os = "linux")]
fn open_local_output(device: &str, latency: &str) -> Option<Child> {
    let mut command = Command::new("pw-cat");
    command
        .args([
            "--playback",
            "--properties",
            "application.name=Stonks application.id=com.rdxlabs.stonks",
            "--raw",
            "--rate",
            "48000",
            "--channels",
            "1",
            "--format",
            "s16",
            "--latency",
            latency,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    if device != "default" {
        command.args([
            "--target",
            device.strip_prefix("pipewire:").unwrap_or(device),
        ]);
    }
    command.arg("-").spawn().ok()
}

#[cfg(target_os = "linux")]
fn local_pcm(pcm: &[i16], gain: f32) -> Vec<u8> {
    pcm.iter()
        .flat_map(|sample| {
            ((*sample as f32 * gain).clamp(i16::MIN as f32, i16::MAX as f32) as i16).to_le_bytes()
        })
        .collect()
}

#[cfg(target_os = "windows")]
async fn open_windows_output(
    output_device: String,
) -> Option<(rodio::MixerDeviceSink, rodio::Player)> {
    tokio::task::spawn_blocking(move || {
        let device = crate::voice::devices::select(&output_device, false)?;
        let mut sink = rodio::DeviceSinkBuilder::from_device(device)
            .ok()?
            .open_stream()
            .ok()?;
        sink.log_on_drop(false);
        let player = rodio::Player::connect_new(sink.mixer());
        Some((sink, player))
    })
    .await
    .ok()
    .flatten()
}

async fn finish_video_audio(pcm: &mpsc::Sender<MusicPcmCommand>) {
    let (drained, done) = oneshot::channel();
    let _ = tokio::time::timeout(Duration::from_millis(250), async {
        if pcm
            .send(MusicPcmCommand::FinishVideo(drained))
            .await
            .is_ok()
        {
            let _ = done.await;
        }
    })
    .await;
}

pub(super) fn apply_batch_command(
    queue: &mut VecDeque<MusicQueueItem>,
    current_item_id: Option<&str>,
    revision: u64,
    observed_revision: u64,
    items: Vec<MusicQueueItem>,
    result: tokio::sync::oneshot::Sender<Result<BatchInsert, BatchInsertError>>,
) {
    let insertion = if revision == observed_revision {
        insert_batch(queue, current_item_id, items)
    } else {
        Err(BatchInsertError::Stale)
    };
    let _ = result.send(insertion);
}

pub(super) fn apply_add_command(
    queue: &mut VecDeque<MusicQueueItem>,
    current_item_id: Option<&str>,
    item: MusicQueueItem,
    result: Option<tokio::sync::oneshot::Sender<Result<QueueInsert, QueueFull>>>,
) {
    let insertion = insert_item(queue, current_item_id, item);
    if let Some(result) = result {
        let _ = result.send(insertion);
    }
}

async fn decoder_command(
    helper: &Helper,
    ffmpeg: &Path,
    input: &str,
    local_file: bool,
    elapsed_samples: u64,
) -> io::Result<tokio::process::Command> {
    let args = helper
        .plan(&[
            "plan-music",
            local_arg(local_file),
            &elapsed_samples.to_string(),
            input,
        ])
        .await?;
    let mut command = process(ffmpeg);
    command.args(args).stderr(Stdio::piped());
    Ok(command)
}

enum PlaybackDecoder {
    Audio {
        child: Child,
        stdout: ChildStdout,
        stderr: tokio::task::JoinHandle<Vec<u8>>,
    },
    Video(video_decode::Decoder),
}

enum Decoded {
    Pcm(usize),
    Video(u64, video_decode::Frame),
    End {
        failed: bool,
        message: Option<String>,
    },
}

impl PlaybackDecoder {
    async fn spawn(
        helper: &Helper,
        ffmpeg: &Path,
        media: ResolvedMedia,
        local_file: bool,
        elapsed_samples: u64,
        video_timeline: Option<video_decode::Timeline>,
    ) -> io::Result<Self> {
        if let Some(timeline) = video_timeline {
            return video_decode::Decoder::spawn(
                helper,
                ffmpeg,
                &media,
                local_file,
                elapsed_samples,
                &timeline,
            )
            .await
            .map(Self::Video);
        }
        let mut child = decoder_command(
            helper,
            ffmpeg,
            &media.stream_url,
            local_file,
            elapsed_samples,
        )
        .await?
        .spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("FFmpeg output pipe is missing"))?;
        let stderr = tokio::spawn(read_error_prefix(
            child.stderr.take().expect("stderr is piped"),
        ));
        Ok(Self::Audio {
            child,
            stdout,
            stderr,
        })
    }

    async fn read(&mut self, bytes: &mut [u8]) -> Decoded {
        match self {
            Self::Audio {
                child,
                stdout,
                stderr,
            } => {
                let read = stdout.read(bytes).await;
                if let Ok(n @ 1..) = read {
                    return Decoded::Pcm(n);
                }
                if read.is_err() {
                    let _ = child.start_kill();
                }
                let status = child.wait().await;
                let failed =
                    read.is_err() || status.as_ref().map_or(true, |status| !status.success());
                let stderr = stderr.await.unwrap_or_default();
                let message = failed.then(|| {
                    let reason = ToolFailure::classify(&stderr);
                    let exit = status.ok().and_then(|status| status.code());
                    diagnostics::record(format_args!(
                        "ffmpeg.audio_failed exit={exit:?} reason={reason:?}"
                    ));
                    reason.audio_message().to_owned()
                });
                Decoded::End { failed, message }
            }
            Self::Video(decoder) => match decoder.next().await {
                Ok(Some((position, frame))) => Decoded::Video(position, frame),
                result => Decoded::End {
                    failed: result.is_err(),
                    message: result.err().map(|error| error.to_string()),
                },
            },
        }
    }
}

fn may_play_video(room: &Room) -> bool {
    allows_video_playback(room.local_participant().permission().as_ref())
}

async fn video_grant_lost(room: &Room, interval: &mut tokio::time::Interval) {
    loop {
        interval.tick().await;
        if !may_play_video(room) {
            return;
        }
    }
}

async fn start_video<T>(
    startup: impl std::future::Future<Output = Result<T, String>>,
    commands: &mut mpsc::UnboundedReceiver<MusicCommand>,
    deferred: &mut VecDeque<MusicCommand>,
) -> Option<Result<T, String>> {
    tokio::pin!(startup);
    loop {
        tokio::select! {
            biased;
            command = commands.recv() => {
                let command = command.unwrap_or(MusicCommand::Stop);
                let interrupt = matches!(&command, MusicCommand::Stop | MusicCommand::Supersede | MusicCommand::Skip);
                deferred.push_back(command);
                if interrupt { return None; }
            }
            result = &mut startup => return Some(result),
        }
    }
}

struct HostWorker {
    room: Arc<Room>,
    runtime: Arc<Mutex<MusicRuntime>>,
    pcm_sender: mpsc::Sender<MusicPcmCommand>,
    commands: mpsc::UnboundedReceiver<MusicCommand>,
    generation: u64,
    session_id: String,
    coordinator_id: String,
    revision: u64,
    first_item: MusicQueueItem,
    remaining_queue: Vec<MusicQueueItem>,
    helper: Helper,
    ffmpeg: PathBuf,
    output_device: String,
}

async fn run_host(worker: HostWorker) {
    let HostWorker {
        room,
        runtime,
        pcm_sender,
        mut commands,
        generation,
        session_id,
        coordinator_id,
        mut revision,
        first_item,
        remaining_queue,
        helper,
        ffmpeg,
        output_device,
    } = worker;
    let host_id = room.local_participant().identity().to_string();
    let (local_gain, voice, output_volume) = {
        let locked = runtime.lock().await;
        (
            locked.local_gain.clone(),
            locked.voice.clone(),
            locked.output_volume,
        )
    };
    let mode = first_item.mode;
    let mut queue = VecDeque::from([first_item]);
    queue.extend(remaining_queue);
    let mut stopped = false;
    let mut superseded = false;
    let mut final_error = String::new();
    // This output belongs to the playback session, not an individual song.
    // Recreating it at each queue boundary makes PipeWire renegotiate the
    // route, which is the audible pause between otherwise continuous tracks.
    #[cfg(target_os = "linux")]
    let mut local_output = (mode == MediaMode::Music)
        .then(|| open_local_output(&output_device, "20ms"))
        .flatten();
    #[cfg(target_os = "windows")]
    let mut local_output = if mode == MediaMode::Music {
        open_windows_output(output_device.clone()).await
    } else {
        None
    };
    if mode == MediaMode::Music {
        diagnostics::record(format_args!(
            "playback.audio_monitor available={}",
            local_output.is_some()
        ));
    }
    loop {
        // A track can finish (or fail during URL resolution) at the same moment
        // another participant adds to the queue. Drain those reliable commands
        // before deciding that the playlist is over.
        while let Ok(command) = commands.try_recv() {
            match command {
                MusicCommand::Add { item, result } => {
                    apply_add_command(&mut queue, None, item, result);
                }
                MusicCommand::AddBatch {
                    observed_revision,
                    items,
                    result,
                } => apply_batch_command(
                    &mut queue,
                    None,
                    revision,
                    observed_revision,
                    items,
                    result,
                ),
                MusicCommand::UpdateMetadata {
                    id,
                    requester,
                    title,
                    source_url,
                    artwork_url,
                } => update_item_metadata(
                    &mut queue,
                    None,
                    &id,
                    &requester,
                    title,
                    source_url,
                    artwork_url,
                ),
                MusicCommand::Remove(id) => queue.retain(|item| item.id != id),
                MusicCommand::ParticipantLeft(participant_id) => {
                    remove_owner_items(&mut queue, &participant_id)
                }
                MusicCommand::Stop => stopped = true,
                MusicCommand::Supersede => superseded = true,
                MusicCommand::Seek { result, .. } => {
                    let _ = result.send(Err(()));
                }
                MusicCommand::Pause | MusicCommand::Resume | MusicCommand::Skip => {}
            }
        }
        if stopped || superseded {
            break;
        }
        while queue.front().is_some_and(|item| {
            item_owner(item).is_none_or(|owner| !participant_is_present(&room, owner))
        }) {
            queue.pop_front();
        }
        let Some(mut current_item) = queue.pop_front() else {
            break;
        };
        let Some(owner_id) = item_owner(&current_item).map(str::to_owned) else {
            continue;
        };
        if owner_id != host_id {
            revision = revision.saturating_add(1);
            let state = MusicSnapshot {
                mode: current_item.mode,
                session_id: session_id.clone(),
                revision,
                coordinator_id: Some(coordinator_id.clone()),
                active: true,
                host_id: Some(owner_id.clone()),
                current_item_id: Some(current_item.id.clone()),
                title: current_item.title.clone(),
                source_url: current_item.source_url.clone(),
                artwork_url: current_item.artwork_url.clone(),
                requested_by: current_item.requested_by.clone(),
                loading: true,
                queue: queue.iter().cloned().collect(),
                ..Default::default()
            };
            {
                let mut locked = runtime.lock().await;
                if locked.generation != generation {
                    return;
                }
                locked.commands = None;
                locked.set_snapshot(state.clone());
            }

            if runtime.lock().await.generation != generation {
                return;
            }
            if publish_packet(
                &room,
                &MusicPacket::Handoff {
                    state,
                    item: current_item,
                },
            )
            .await
            .is_ok()
            {
                return;
            }
            final_error = "Could not hand off shared music.".into();
            break;
        }
        let source = runtime
            .lock()
            .await
            .owned_sources
            .get(&current_item.id)
            .cloned();
        let inherited_url = source
            .is_none()
            .then(|| super::protocol::transferable_url(&current_item.playback_source))
            .flatten();
        let Some((requested, local_file)) =
            source.or_else(|| inherited_url.clone().map(|url| (url, false)))
        else {
            final_error = "The song owner no longer has its playback source; skipped it.".into();
            continue;
        };
        current_item.playback_source = requested.clone();
        current_item.local_file = local_file;
        let mode = current_item.mode;
        let is_video = mode == MediaMode::Video;
        let loading = MusicSnapshot {
            mode,
            active: true,
            current_item_id: Some(current_item.id.clone()),
            title: current_item.title.clone(),
            source_url: current_item.source_url.clone(),
            transfer_url: inherited_url,
            artwork_url: current_item.artwork_url.clone(),
            requested_by: current_item.requested_by.clone(),
            loading: true,
            queue: queue.iter().cloned().collect(),
            ..Default::default()
        };
        broadcast_host_state(
            &room,
            &runtime,
            generation,
            (&session_id, &coordinator_id),
            &mut revision,
            loading,
        )
        .await;
        // Resolution starts as soon as the song is queued. Consume that
        // prepared source here so a queued next track doesn't wait for yt-dlp
        // only after the previous FFmpeg process has ended.
        let prepared = {
            let mut locked = runtime.lock().await;
            if locked.generation != generation {
                return;
            }
            locked.prepared_media.remove(&current_item.id)
        };
        let startup = async {
            if is_video && !may_play_video(&room) {
                return Err(VIDEO_PUBLISH_DENIED.into());
            }
            let media = match prepared {
                Some(media) => media,
                None => resolve_for_mode(&requested, local_file, mode).await?,
            };
            let (publication, video_timeline) = if is_video {
                let timeline = video_decode::Timeline::prepare(&helper, &media, local_file).await?;
                let publication = VideoPublication::publish(
                    &room,
                    &current_item.id,
                    video_decode::WIDTH,
                    video_decode::HEIGHT,
                    video_decode::FPS,
                )
                .await?;
                (Some(publication), Some(timeline))
            } else {
                (None, None)
            };
            Ok((media, publication, video_timeline))
        };
        let mut deferred = VecDeque::new();
        let started = if is_video {
            start_video(startup, &mut commands, &mut deferred).await
        } else {
            Some(startup.await)
        };
        let mut paused = false;
        let mut skipped = false;
        // Keep queue edits in order even when stop or skip interrupted startup.
        while let Some(command) = deferred.pop_front().or_else(|| commands.try_recv().ok()) {
            match command {
                MusicCommand::Add { item, result } => {
                    apply_add_command(&mut queue, Some(&current_item.id), item, result);
                }
                MusicCommand::AddBatch {
                    observed_revision,
                    items,
                    result,
                } => apply_batch_command(
                    &mut queue,
                    Some(&current_item.id),
                    revision,
                    observed_revision,
                    items,
                    result,
                ),
                MusicCommand::UpdateMetadata {
                    id,
                    requester,
                    title,
                    source_url,
                    artwork_url,
                } => update_item_metadata(
                    &mut queue,
                    Some(&current_item.id),
                    &id,
                    &requester,
                    title,
                    source_url,
                    artwork_url,
                ),
                MusicCommand::Remove(id) => queue.retain(|item| item.id != id),
                MusicCommand::ParticipantLeft(participant_id) => {
                    remove_owner_items(&mut queue, &participant_id)
                }
                MusicCommand::Stop => stopped = true,
                MusicCommand::Supersede => superseded = true,
                MusicCommand::Seek { result, .. } => {
                    let _ = result.send(Err(()));
                }
                MusicCommand::Pause if is_video => paused = true,
                MusicCommand::Resume if is_video => paused = false,
                MusicCommand::Skip if is_video => skipped = true,
                MusicCommand::Pause | MusicCommand::Resume | MusicCommand::Skip => {}
            }
        }
        if stopped || superseded {
            break;
        }
        let Some(started) = started.filter(|_| !skipped) else {
            runtime.lock().await.discard_item(&current_item.id);
            continue;
        };
        let (mut media, mut publication, video_timeline) = match started {
            Ok(playback) => playback,
            Err(error) => {
                runtime.lock().await.discard_item(&current_item.id);
                final_error = error.clone();
                broadcast_host_state(
                    &room,
                    &runtime,
                    generation,
                    (&session_id, &coordinator_id),
                    &mut revision,
                    MusicSnapshot {
                        mode,
                        active: !queue.is_empty(),
                        error,
                        queue: queue.iter().cloned().collect(),
                        ..Default::default()
                    },
                )
                .await;
                continue;
            }
        };
        let mut elapsed_samples = 0_u64;
        let mut retries = 0_u8;
        let mut base = MusicSnapshot {
            mode,
            active: true,
            loading: is_video,
            current_item_id: Some(current_item.id.clone()),
            title: media.title.clone(),
            artist: media.artist.clone(),
            source_url: media.source_url.clone(),
            transfer_url: media.transfer_url.clone(),
            artwork_url: media.artwork_url.clone(),
            requested_by: current_item.requested_by.clone(),
            duration_seconds: media.duration_seconds,
            queue: queue.iter().cloned().collect(),
            ..Default::default()
        };
        let mut initial = base.clone();
        initial.paused = paused;
        broadcast_host_state(
            &room,
            &runtime,
            generation,
            (&session_id, &coordinator_id),
            &mut revision,
            initial,
        )
        .await;
        let mut produced_media = false;
        let mut ended_normally = false;
        let mut grant_interval = tokio::time::interval(Duration::from_millis(200));
        let mut preview_jobs = JoinSet::new();
        let mut preview: Option<(Vec<u8>, u8)> = None;
        let mut preview_tick = tokio::time::interval(Duration::from_millis(40));
        preview_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut processed_seeks = ProcessedSeeks::default();
        let mut pending_seek_result: Option<(
            MusicSeekRequest,
            tokio::sync::oneshot::Sender<Result<MusicSeekOutcome, ()>>,
        )> = None;
        'track: loop {
            if paused {
                let command = tokio::select! {
                    biased;
                    _ = video_grant_lost(&room, &mut grant_interval), if is_video => {
                        final_error = VIDEO_PUBLISH_DENIED.into();
                        break 'track;
                    }
                    command = commands.recv() => command,
                    result = preview_jobs.join_next(), if !preview_jobs.is_empty() => {
                        if let Some(Ok(Some(pixels))) = result {
                            // Give the room time to reattach its sinks on unmute.
                            // This is one still image; audio stays paused.
                            preview = Some((pixels, 6));
                            preview_tick.reset_immediately();
                        }
                        continue;
                    }
                    _ = preview_tick.tick(), if preview.is_some() => {
                        if !may_play_video(&room) {
                            final_error = VIDEO_PUBLISH_DENIED.into();
                            break 'track;
                        }
                        if let Some((pixels, mut remaining)) = preview.take() {
                            if let Some(track) = &mut publication {
                                track.frame(&pixels);
                            }
                            remaining -= 1;
                            if remaining > 0 {
                                preview = Some((pixels, remaining));
                            }
                        }
                        continue;
                    }
                };
                match command {
                    Some(MusicCommand::Resume) => {
                        preview_jobs.shutdown().await;
                        preview = None;
                        paused = false;
                        let mut state = base.clone();
                        state.elapsed_seconds = elapsed_samples / 48_000;
                        broadcast_host_state(
                            &room,
                            &runtime,
                            generation,
                            (&session_id, &coordinator_id),
                            &mut revision,
                            state,
                        )
                        .await;
                    }
                    Some(MusicCommand::Add { item, result }) => {
                        apply_add_command(&mut queue, Some(&current_item.id), item, result);
                        base.queue = queue.iter().cloned().collect();
                        let mut state = base.clone();
                        state.paused = true;
                        state.elapsed_seconds = elapsed_samples / 48_000;
                        broadcast_host_state(
                            &room,
                            &runtime,
                            generation,
                            (&session_id, &coordinator_id),
                            &mut revision,
                            state,
                        )
                        .await;
                    }
                    Some(MusicCommand::AddBatch {
                        observed_revision,
                        items,
                        result,
                    }) => {
                        apply_batch_command(
                            &mut queue,
                            Some(&current_item.id),
                            revision,
                            observed_revision,
                            items,
                            result,
                        );
                        base.queue = queue.iter().cloned().collect();
                        let mut state = base.clone();
                        state.paused = true;
                        state.elapsed_seconds = elapsed_samples / 48_000;
                        broadcast_host_state(
                            &room,
                            &runtime,
                            generation,
                            (&session_id, &coordinator_id),
                            &mut revision,
                            state,
                        )
                        .await;
                    }
                    Some(MusicCommand::UpdateMetadata {
                        id,
                        requester,
                        title,
                        source_url,
                        artwork_url,
                    }) => {
                        update_item_metadata(
                            &mut queue,
                            Some(&current_item.id),
                            &id,
                            &requester,
                            title,
                            source_url,
                            artwork_url,
                        );
                        base.queue = queue.iter().cloned().collect();
                        let mut state = base.clone();
                        state.paused = true;
                        state.elapsed_seconds = elapsed_samples / 48_000;
                        broadcast_host_state(
                            &room,
                            &runtime,
                            generation,
                            (&session_id, &coordinator_id),
                            &mut revision,
                            state,
                        )
                        .await;
                    }
                    Some(MusicCommand::Remove(id)) => {
                        queue.retain(|item| item.id != id);
                        base.queue = queue.iter().cloned().collect();
                        let mut state = base.clone();
                        state.paused = true;
                        state.elapsed_seconds = elapsed_samples / 48_000;
                        broadcast_host_state(
                            &room,
                            &runtime,
                            generation,
                            (&session_id, &coordinator_id),
                            &mut revision,
                            state,
                        )
                        .await;
                    }
                    Some(MusicCommand::ParticipantLeft(participant_id)) => {
                        remove_owner_items(&mut queue, &participant_id);
                        base.queue = queue.iter().cloned().collect();
                        let mut state = base.clone();
                        state.paused = true;
                        state.elapsed_seconds = elapsed_samples / 48_000;
                        broadcast_host_state(
                            &room,
                            &runtime,
                            generation,
                            (&session_id, &coordinator_id),
                            &mut revision,
                            state,
                        )
                        .await;
                    }
                    Some(MusicCommand::Seek { request, result }) => {
                        if let Some(outcome) = processed_seeks.outcome(&request) {
                            let _ = result.send(Ok(outcome));
                            continue;
                        }
                        let Some(target_seconds) = seek_target(
                            &request,
                            &session_id,
                            &current_item.id,
                            revision,
                            base.playback_epoch,
                            base.duration_seconds,
                        ) else {
                            let _ = result.send(Err(()));
                            continue;
                        };
                        elapsed_samples = target_seconds.saturating_mul(48_000);
                        retries = 0;
                        base.playback_epoch = base.playback_epoch.saturating_add(1);
                        // Clear the pre-seek picture immediately. A new still is
                        // best effort, and never republishes audio or other views.
                        if let Some(track) = &mut publication {
                            track.hide_stale_frame();
                            preview_jobs.shutdown().await;
                            preview = None;
                        }
                        let _ = pcm_sender.send(MusicPcmCommand::Flush).await;
                        #[cfg(target_os = "linux")]
                        if !is_video {
                            if let Some(mut output) = local_output.take() {
                                let _ = output.kill().await;
                            }
                            local_output = open_local_output(&output_device, "20ms");
                        }
                        let mut state = base.clone();
                        state.paused = true;
                        state.elapsed_seconds = target_seconds;
                        let published = broadcast_host_state(
                            &room,
                            &runtime,
                            generation,
                            (&session_id, &coordinator_id),
                            &mut revision,
                            state,
                        )
                        .await;
                        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                        if published {
                            if let Some(timeline) = video_timeline {
                                let helper = helper.clone();
                                let ffmpeg = ffmpeg.clone();
                                let media = media.clone();
                                let position = elapsed_samples;
                                preview_jobs.spawn(async move {
                                    video_decode::Decoder::preview(
                                        &helper, &ffmpeg, &media, local_file, position, &timeline,
                                    )
                                    .await
                                });
                            }
                            let outcome = MusicSeekOutcome {
                                revision,
                                playback_epoch: base.playback_epoch,
                                elapsed_seconds: target_seconds,
                            };
                            processed_seeks.record(&request, outcome);
                            let _ = result.send(Ok(outcome));
                        } else {
                            let _ = result.send(Err(()));
                        }
                    }
                    Some(MusicCommand::Skip) => break 'track,
                    Some(MusicCommand::Stop) | None => {
                        stopped = true;
                        break 'track;
                    }
                    Some(MusicCommand::Supersede) => {
                        superseded = true;
                        break 'track;
                    }
                    Some(MusicCommand::Pause) => {}
                }
                continue;
            }

            let decoder_start = elapsed_samples;
            // Planning is local IPC, but still interruptible by playback commands.
            let mut decoder_startup = Box::pin(PlaybackDecoder::spawn(
                &helper,
                &ffmpeg,
                media.clone(),
                local_file,
                decoder_start,
                video_timeline,
            ));
            let mut decoder: Option<PlaybackDecoder> = None;
            let mut video_output = None;
            let mut last_state_second = elapsed_samples / 48_000;
            let mut retrying = false;
            let mut seek_restart = false;
            let mut bytes = [0_u8; MUSIC_FRAME_SAMPLES * 2];
            let mut filled = 0;
            loop {
                tokio::select! {
                    biased;
                    _ = video_grant_lost(&room, &mut grant_interval), if is_video => {
                        final_error = VIDEO_PUBLISH_DENIED.into();
                        break 'track;
                    }
                    command = commands.recv() => {
                        // Queue changes only affect state; they must not restart
                        // playback or tear down the local output. In particular,
                        // pw-cat is intentionally kept alive across a pause or a
                        // refreshed FFmpeg process so PipeWire does not drop the
                        // music route.
                        let mut stop_decoder = false;
                        match command {
                            Some(MusicCommand::Add { item, result }) => {
                                apply_add_command(&mut queue, Some(&current_item.id), item, result);
                                base.queue = queue.iter().cloned().collect();
                                let mut state = base.clone(); state.elapsed_seconds = elapsed_samples / 48_000;
                                broadcast_host_state(&room, &runtime, generation, (&session_id, &coordinator_id), &mut revision, state).await;
                                continue;
                            }
                            Some(MusicCommand::AddBatch { observed_revision, items, result }) => {
                                apply_batch_command(
                                    &mut queue,
                                    Some(&current_item.id),
                                    revision,
                                    observed_revision,
                                    items,
                                    result,
                                );
                                base.queue = queue.iter().cloned().collect();
                                let mut state = base.clone(); state.elapsed_seconds = elapsed_samples / 48_000;
                                broadcast_host_state(&room, &runtime, generation, (&session_id, &coordinator_id), &mut revision, state).await;
                                continue;
                            }
                            Some(MusicCommand::UpdateMetadata { id, requester, title, source_url, artwork_url }) => {
                                update_item_metadata(
                                    &mut queue,
                                    Some(&current_item.id),
                                    &id,
                                    &requester,
                                    title,
                                    source_url,
                                    artwork_url,
                                );
                                base.queue = queue.iter().cloned().collect();
                                let mut state = base.clone(); state.elapsed_seconds = elapsed_samples / 48_000;
                                broadcast_host_state(&room, &runtime, generation, (&session_id, &coordinator_id), &mut revision, state).await;
                                continue;
                            }
                            Some(MusicCommand::Remove(id)) => {
                                queue.retain(|item| item.id != id);
                                base.queue = queue.iter().cloned().collect();
                                let mut state = base.clone(); state.elapsed_seconds = elapsed_samples / 48_000;
                                broadcast_host_state(&room, &runtime, generation, (&session_id, &coordinator_id), &mut revision, state).await;
                                continue;
                            }
                            Some(MusicCommand::ParticipantLeft(participant_id)) => {
                                remove_owner_items(&mut queue, &participant_id);
                                base.queue = queue.iter().cloned().collect();
                                let mut state = base.clone(); state.elapsed_seconds = elapsed_samples / 48_000;
                                broadcast_host_state(&room, &runtime, generation, (&session_id, &coordinator_id), &mut revision, state).await;
                                continue;
                            }
                            Some(MusicCommand::Seek { request, result }) => {
                                if let Some(outcome) = processed_seeks.outcome(&request) {
                                    let _ = result.send(Ok(outcome));
                                    continue;
                                }
                                let Some(target_seconds) = seek_target(
                                    &request,
                                    &session_id,
                                    &current_item.id,
                                    revision,
                                    base.playback_epoch,
                                    base.duration_seconds,
                                ) else {
                                    let _ = result.send(Err(()));
                                    continue;
                                };
                                elapsed_samples = target_seconds.saturating_mul(48_000);
                                retries = 0;
                                base.playback_epoch = base.playback_epoch.saturating_add(1);
                                let _ = pcm_sender.send(MusicPcmCommand::Flush).await;
                                drop(video_output.take());
                                #[cfg(target_os = "linux")]
                                if !is_video {
                                    if let Some(mut output) = local_output.take() {
                                        let _ = output.kill().await;
                                    }
                                    local_output = open_local_output(&output_device, "20ms");
                                }
                                let mut state = base.clone();
                                state.seeking = true;
                                state.elapsed_seconds = target_seconds;
                                broadcast_host_state(
                                    &room,
                                    &runtime,
                                    generation,
                                    (&session_id, &coordinator_id),
                                    &mut revision,
                                    state,
                                )
                                .await;
                                if let Some((_, previous_result)) = pending_seek_result.replace((request, result)) {
                                    let _ = previous_result.send(Err(()));
                                }
                                seek_restart = true;
                                stop_decoder = true;
                            }
                            Some(MusicCommand::Pause) => {
                                paused = true;
                                if is_video {
                                    drop(video_output.take());
                                    let _ = pcm_sender.send(MusicPcmCommand::Flush).await;
                                }
                                let mut state = base.clone(); state.paused = true; state.elapsed_seconds = elapsed_samples / 48_000;
                                broadcast_host_state(&room, &runtime, generation, (&session_id, &coordinator_id), &mut revision, state).await;
                                stop_decoder = true;
                            }
                            Some(MusicCommand::Skip) => { stop_decoder = true; }
                            Some(MusicCommand::Resume) => {}
                            Some(MusicCommand::Stop) | None => { stopped = true; stop_decoder = true; }
                            Some(MusicCommand::Supersede) => { superseded = true; stop_decoder = true; }
                        }
                        if stop_decoder {
                            if is_video && !paused && !seek_restart {
                                drop(video_output.take());
                                let _ = pcm_sender.send(MusicPcmCommand::Flush).await;
                            }
                            break;
                        }
                    }
                    started = &mut decoder_startup, if decoder.is_none() => {
                        let started = match started {
                            Ok(started) => started,
                            Err(error) => {
                            diagnostics::record(format_args!("ffmpeg.start_failed mode={mode:?} outcome={:?}", error.kind()));
                            if let Some((_, result)) = pending_seek_result.take() {
                                let _ = result.send(Err(()));
                            }
                            final_error = "Could not start playback with the installed Stonks media tools.".into();
                            broadcast_host_state(
                                &room,
                                &runtime,
                                generation,
                                (&session_id, &coordinator_id),
                                &mut revision,
                                MusicSnapshot {
                                    mode,
                                    active: !queue.is_empty(),
                                    host_id: Some(host_id.clone()),
                                    error: final_error.clone(),
                                    queue: queue.iter().cloned().collect(),
                                    ..Default::default()
                                },
                            )
                            .await;
                            break 'track;
                            }
                        };
                        decoder = Some(started);
                        if is_video {
                            video_output = Some(video_monitor::Monitor::start(
                                output_device.clone(), output_volume, local_gain.clone(), voice.clone(),
                            ));
                        }
                    }
                    decoded = async { decoder.as_mut().unwrap().read(&mut bytes[filled..]).await }, if decoder.is_some() => {
                        let (pcm_len, ready) = match decoded {
                            Decoded::Pcm(n) => {
                                filled += n;
                                if filled < bytes.len() { continue; }
                                filled = 0;
                                (bytes.len(), true)
                            }
                            Decoded::Video(position, frame) => {
                                if !may_play_video(&room) {
                                    final_error = VIDEO_PUBLISH_DENIED.into();
                                    break 'track;
                                }
                                elapsed_samples = elapsed_samples.max(decoder_start.saturating_add(position));
                                match frame {
                                    video_decode::Frame::Video(pixels) => {
                                        if let Some(track) = &mut publication {
                                            track.frame(&pixels);
                                        }
                                        (0, true)
                                    }
                                    video_decode::Frame::Audio(pcm, len) => {
                                        bytes = pcm;
                                        (len, false)
                                    }
                                }
                            }
                            Decoded::End { failed, message } => {
                            if let Some((_, result)) = pending_seek_result.take() {
                                let _ = result.send(Err(()));
                            }
                            let elapsed_seconds = elapsed_samples / 48_000;
                            let ended_early = media.duration_seconds
                                .is_some_and(|duration| elapsed_seconds.saturating_add(3) < duration);
                            ended_normally = !failed && !ended_early;
                            if failed || ended_early || !produced_media {
                                diagnostics::record(format_args!("playback.decoder_ended mode={mode:?} failed={failed} early={ended_early} produced_media={produced_media} elapsed_seconds={elapsed_seconds} retries={retries}"));
                            }
                            if !is_video && (failed || ended_early) && retries < 3 {
                                retries += 1;
                                match resolve_for_mode(&requested, local_file, mode).await {
                                    Ok(refreshed) => {
                                        media.stream_url = refreshed.stream_url;
                                        media.separate_audio_url = refreshed.separate_audio_url;
                                        retrying = true;
                                    }
                                    Err(error) => final_error = error,
                                }
                            }
                            if !retrying && (failed || ended_early || !produced_media) && final_error.is_empty() {
                                final_error = message.unwrap_or_else(|| match (is_video, produced_media) {
                                    (true, true) => "The video stream ended before playback was complete.",
                                    (true, false) => "The video stream ended without producing any frames.",
                                    (false, true) => "The audio stream ended before playback was complete.",
                                    (false, false) => "The audio stream ended without producing any audio.",
                                }.into());
                            }
                            break;
                            }
                        };
                        if ready {
                            if !produced_media {
                                diagnostics::record(format_args!("playback.first_frame mode={mode:?}"));
                            }
                            produced_media = true;
                            final_error.clear();
                        }
                        let was_loading = ready && std::mem::take(&mut base.loading);
                        if ready && (was_loading || pending_seek_result.is_some()) {
                            let seek = pending_seek_result.take();
                            let mut state = base.clone();
                            state.elapsed_seconds = last_state_second;
                            let published = broadcast_host_state(
                                &room,
                                &runtime,
                                generation,
                                (&session_id, &coordinator_id),
                                &mut revision,
                                state,
                            )
                            .await;
                            if let Some((request, result)) = seek {
                                if published {
                                    let outcome = MusicSeekOutcome {
                                        revision,
                                        playback_epoch: base.playback_epoch,
                                        elapsed_seconds: last_state_second,
                                    };
                                    processed_seeks.record(&request, outcome);
                                    let _ = result.send(Ok(outcome));
                                } else {
                                    let _ = result.send(Err(()));
                                }
                            }
                        }
                        if pcm_len > 0 {
                            let pcm = bytes[..pcm_len].as_chunks::<2>().0.iter().map(|pair| i16::from_le_bytes(*pair)).collect::<Vec<_>>();
                            let command = if is_video { MusicPcmCommand::VideoSamples(pcm.clone()) } else { MusicPcmCommand::Samples(pcm.clone()) };
                            if pcm_sender.send(command).await.is_err() {
                                diagnostics::record(format_args!("playback.audio_publisher_closed mode={mode:?}"));
                                break;
                            }
                            if let Some(output) = &mut video_output {
                                output.push(pcm);
                            } else if !is_video {
                                elapsed_samples = elapsed_samples.saturating_add(pcm.len() as u64);
                                let gain = if voice.as_ref().is_some_and(|voice| { let state = voice.borrow(); state.deafened || state.phase != VoicePhase::Connected }) {
                                    0.0
                                } else {
                                    f32::from(local_gain.load(Ordering::Relaxed)) * f32::from(output_volume) / 10_000.0
                                };
                                #[cfg(target_os = "linux")]
                                if let Some(stdin) = local_output.as_mut().and_then(|output| output.stdin.as_mut()) {
                                    let _ = tokio::time::timeout(Duration::from_millis(100), stdin.write_all(&local_pcm(&pcm, gain))).await;
                                }
                                #[cfg(target_os = "windows")]
                                if let Some((_, player)) = &local_output {
                                    player.set_volume(gain);
                                    if player.len() < 8 {
                                        player.append(rodio::buffer::SamplesBuffer::new(
                                            std::num::NonZeroU16::MIN,
                                            std::num::NonZeroU32::new(48_000).unwrap(),
                                            pcm.into_iter().map(|sample| f32::from(sample) / 32768.0).collect::<Vec<_>>(),
                                        ));
                                    }
                                }
                            }
                        }
                        let current = elapsed_samples / 48_000;
                        if current != last_state_second {
                            last_state_second = current;
                            let mut state = base.clone(); state.elapsed_seconds = current; broadcast_host_state(&room, &runtime, generation, (&session_id, &coordinator_id), &mut revision, state).await;
                        }
                    }
                }
                if paused || stopped || superseded {
                    break;
                }
            }
            drop(decoder_startup);
            drop(decoder);
            if is_video && ended_normally {
                let drain = finish_video_audio(&pcm_sender);
                if let Some(output) = video_output.take() {
                    tokio::join!(drain, output.finish());
                } else {
                    drain.await;
                }
            }
            #[cfg(target_os = "windows")]
            if paused || seek_restart || retrying || stopped || superseded {
                if let Some((sink, player)) = &mut local_output {
                    *player = rodio::Player::connect_new(sink.mixer());
                }
            }
            if paused {
                if let Some((_, result)) = pending_seek_result.take() {
                    let _ = result.send(Err(()));
                }
                continue;
            }
            if seek_restart {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                continue;
            }
            if retrying {
                continue;
            }
            break 'track;
        }
        if let Some((_, result)) = pending_seek_result.take() {
            let _ = result.send(Err(()));
        }
        if let Some(track) = publication {
            if !ended_normally {
                let _ = pcm_sender.send(MusicPcmCommand::Flush).await;
                #[cfg(target_os = "windows")]
                if let Some((sink, player)) = &mut local_output {
                    *player = rodio::Player::connect_new(sink.mixer());
                }
            }
            track.close().await;
        }
        {
            let mut locked = runtime.lock().await;
            if locked.generation != generation {
                return;
            }
            locked.owned_items.remove(&current_item.id);
            locked.owned_sources.remove(&current_item.id);
        }
        if stopped || superseded {
            break;
        }
        if !produced_media && final_error.is_empty() {
            final_error = "That track could not be played; skipped to the next song.".into();
        }
    }
    if !superseded {
        let mut finished = MusicSnapshot {
            mode,
            active: false,
            error: String::new(),
            ..Default::default()
        };
        if !stopped {
            finished.error = final_error;
        }
        broadcast_host_state(
            &room,
            &runtime,
            generation,
            (&session_id, &coordinator_id),
            &mut revision,
            finished,
        )
        .await;
    }
    let mut locked = runtime.lock().await;
    if locked.generation == generation {
        locked.commands = None;
        locked.host_task = None;
        if !superseded {
            locked.owned_items.clear();
            locked.owned_sources.clear();
            for (_, task) in locked.resolver_tasks.drain() {
                task.abort();
            }
            locked.resolver_generations.clear();
            locked.prepared_media.clear();
        }
    }
}

pub(super) struct HostAssignment {
    pub(super) session_id: String,
    pub(super) coordinator_id: String,
    pub(super) revision: u64,
    pub(super) item: MusicQueueItem,
    pub(super) queue: Vec<MusicQueueItem>,
    pub(super) validate_snapshot: bool,
}

pub(super) async fn start_local_host(
    room: Arc<Room>,
    runtime: Arc<Mutex<MusicRuntime>>,
    assignment: HostAssignment,
) -> Result<(), String> {
    let HostAssignment {
        session_id,
        coordinator_id,
        revision,
        mut item,
        queue,
        validate_snapshot,
    } = assignment;
    if !queue_is_bounded(&queue, Some(&item.id)) {
        return Err(QUEUE_FULL_ERROR.into());
    }
    if validate_snapshot {
        super::ensure_publisher(&room, &runtime).await?;
    }
    let ffmpeg = executable("ffmpeg").map_err(|_| PLAYBACK_UNAVAILABLE)?;
    let helper = Helper::connect().await.map_err(|_| PLAYBACK_UNAVAILABLE)?;
    let mut locked = runtime.lock().await;
    let local_id = room.local_participant().identity().to_string();
    if locked.commands.is_some()
        || (validate_snapshot
            && (!locked.snapshot.active
                || locked.snapshot.session_id != session_id
                || locked.snapshot.revision != revision
                || locked.snapshot.host_id.as_deref() != Some(&local_id)
                || locked.snapshot.current_item_id.as_deref() != Some(&item.id)))
    {
        return Ok(());
    }
    if let Some((source, local_file)) = locked.owned_sources.get(&item.id).cloned() {
        item.playback_source = source;
        item.local_file = local_file;
    }
    let pcm_sender = locked
        .pcm_sender
        .clone()
        .ok_or("The music publisher is not ready on the song owner's device.")?;
    let output_device = locked
        .output_device
        .clone()
        .unwrap_or_else(|| "default".into());

    let (sender, receiver) = mpsc::unbounded_channel();
    locked.commands = Some(sender);
    locked.generation = locked.generation.saturating_add(1);
    let generation = locked.generation;
    let task_runtime = runtime.clone();
    let task = tokio::spawn(run_host(HostWorker {
        room,
        runtime: task_runtime,
        pcm_sender,
        commands: receiver,
        generation,
        session_id,
        coordinator_id,
        revision,
        first_item: item,
        remaining_queue: queue,
        helper,
        ffmpeg,
        output_device,
    }));
    if let Some(previous) = locked.host_task.replace(task) {
        previous.abort();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[tokio::test]
    async fn video_startup_is_interruptible_without_losing_queue_commands() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut deferred = VecDeque::new();
        tx.send(MusicCommand::Remove("queued".into())).unwrap();
        tx.send(MusicCommand::Skip).unwrap();
        assert!(start_video(
            std::future::pending::<Result<(), String>>(),
            &mut rx,
            &mut deferred
        )
        .await
        .is_none());
        assert!(matches!(deferred.pop_front(), Some(MusicCommand::Remove(id)) if id == "queued"));
        assert!(matches!(deferred.pop_front(), Some(MusicCommand::Skip)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn audio_decoder_reports_safe_error_when_process_fails_before_first_sample() {
        let mut child = process(Path::new("/bin/sh"))
            .args(["-c", "echo 'Server returned 403 Forbidden: https://example.test/?token=secret' >&2; exit 1"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = tokio::spawn(read_error_prefix(child.stderr.take().unwrap()));
        let mut decoder = PlaybackDecoder::Audio {
            child,
            stdout,
            stderr,
        };
        let mut pcm = [0; 960];
        let result = tokio::time::timeout(Duration::from_secs(2), decoder.read(&mut pcm))
            .await
            .unwrap();
        assert!(
            matches!(result, Decoded::End { failed: true, message: Some(message) }
            if message == "The source server refused access to the audio stream.")
        );
    }

    #[tokio::test]
    #[ignore = "requires the installed media helper and FFmpeg; decodes a generated local fixture only"]
    async fn local_wav_decodes_to_native_music_pcm() {
        let mut wav = tempfile::NamedTempFile::new().unwrap();
        let sample_count = 4_800_u32;
        let byte_count = sample_count * 2;
        wav.write_all(b"RIFF").unwrap();
        wav.write_all(&(36 + byte_count).to_le_bytes()).unwrap();
        wav.write_all(b"WAVEfmt \x10\0\0\0\x01\0\x01\0").unwrap();
        wav.write_all(&48_000_u32.to_le_bytes()).unwrap();
        wav.write_all(&96_000_u32.to_le_bytes()).unwrap();
        wav.write_all(b"\x02\0\x10\0data").unwrap();
        wav.write_all(&byte_count.to_le_bytes()).unwrap();
        for _ in 0..sample_count {
            wav.write_all(&1234_i16.to_le_bytes()).unwrap();
        }
        let ffmpeg = executable("ffmpeg").unwrap();
        let helper = Helper::connect().await.unwrap();
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            decoder_command(&helper, &ffmpeg, wav.path().to_str().unwrap(), true, 0)
                .await
                .unwrap()
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), byte_count as usize);
        assert!(output
            .stdout
            .chunks_exact(2)
            .all(|sample| sample == 1234_i16.to_le_bytes()));
    }
}
