use super::{
    ensure_publisher,
    host::{start_local_host, HostAssignment, MusicCommand, MusicSeekRequest},
    orchestration::sync_before_start,
    preparation::spawn_media_preparation,
    protocol::{queue_is_bounded, MusicPacket, MusicQueueItem},
    queue::{insert_item, queue_item, AddRejection, BatchInsertError, ModeConflict},
    resolver::{
        is_collection_url, is_youtube_url,
        media_helper::{PLAYBACK_UNAVAILABLE, YOUTUBE_UNAVAILABLE},
        resolve_collection,
    },
    runtime::{discard_requested_item, import_observation_is_current, MusicRuntime},
    transport::publish_packet,
    *,
};
use std::{
    collections::{hash_map::DefaultHasher, VecDeque},
    hash::{Hash, Hasher},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub(super) const QUEUE_FULL_ERROR: &str = "The shared music queue is full (100 tracks).";
const PLAYLIST_STALE_ERROR: &str = "The shared music session changed while importing. Try again.";
const PLAYLIST_DUPLICATE_ERROR: &str = "This playlist already has tracks in the shared queue.";

fn queue_full_error(mode: MediaMode) -> &'static str {
    match mode {
        MediaMode::Music => QUEUE_FULL_ERROR,
        MediaMode::Video => "The shared video queue is full (100 videos).",
    }
}

async fn start_new_host(
    room: Arc<Room>,
    runtime: Arc<Mutex<MusicRuntime>>,
    local_id: &str,
    item: MusicQueueItem,
    queue: Vec<MusicQueueItem>,
) -> Result<(), String> {
    let session_id = format!(
        "{local_id}:{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let previous = {
        let mut locked = runtime.lock().await;
        locked
            .check_mode(item.mode)
            .map_err(ModeConflict::message)?;
        if room.connection_state() != ConnectionState::Connected {
            return Err("The voice room is disconnected.".into());
        }
        if locked.snapshot.active || locked.commands.is_some() {
            return Err("The shared queue changed while starting playback. Try again.".into());
        }
        let previous = locked.snapshot.clone();
        // Reserve the mode before the worker publishes its first loading state.
        locked.set_snapshot(MusicSnapshot {
            mode: item.mode,
            session_id: session_id.clone(),
            coordinator_id: Some(local_id.to_owned()),
            host_id: Some(local_id.to_owned()),
            current_item_id: Some(item.id.clone()),
            title: item.title.clone(),
            source_url: item.source_url.clone(),
            artwork_url: item.artwork_url.clone(),
            requested_by: item.requested_by.clone(),
            active: true,
            loading: true,
            queue: queue.clone(),
            ..Default::default()
        });
        previous
    };
    let mode = item.mode;
    let item_id = item.id.clone();
    let result = start_local_host(
        room,
        runtime.clone(),
        HostAssignment {
            session_id: session_id.clone(),
            coordinator_id: local_id.to_owned(),
            revision: 0,
            item,
            queue,
            validate_snapshot: true,
        },
    )
    .await;
    let mut locked = runtime.lock().await;
    if locked.snapshot.session_id != session_id {
        locked.check_mode(mode).map_err(ModeConflict::message)?;
        if locked.snapshot.active && locked.owned_items.contains_key(&item_id) {
            // Same-mode startup conflicts replay our owned items to the winning host.
            return Ok(());
        }
        return Err("The shared queue changed while starting playback. Try again.".into());
    }
    if result.is_err() && locked.snapshot.revision == 0 {
        locked.set_snapshot(previous);
    }
    result
}

fn validate_request(requested: &str, mode: MediaMode) -> Result<bool, &'static str> {
    let invalid_source = match mode {
        MediaMode::Music => "Enter a valid music URL or absolute local audio path.",
        MediaMode::Video => "Enter a valid video URL or absolute local video path.",
    };
    if requested.is_empty() || requested.len() > 4096 {
        return Err(invalid_source);
    }
    let path = std::path::Path::new(requested);
    if !path.is_absolute() {
        return if url::Url::parse(requested)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
        {
            Ok(false)
        } else {
            Err(invalid_source)
        };
    }
    if !path.is_file() {
        return Err(match mode {
            MediaMode::Music => "The local audio file does not exist or cannot be read.",
            MediaMode::Video => "The local video file does not exist or cannot be read.",
        });
    }
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match mode {
        MediaMode::Music
            if !matches!(
                extension.as_str(),
                "mp3" | "wav" | "flac" | "ogg" | "oga" | "m4a" | "aac"
            ) =>
        {
            Err("Choose an MP3, WAV, FLAC, OGG, M4A, or AAC audio file.")
        }
        MediaMode::Video
            if !matches!(
                extension.as_str(),
                "mp4" | "m4v" | "mkv" | "webm" | "mov" | "avi" | "mpg" | "mpeg" | "ogv"
            ) =>
        {
            Err("Choose an MP4, M4V, MKV, WebM, MOV, AVI, MPEG, or OGV video file.")
        }
        _ => Ok(true),
    }
}

pub(super) async fn append(
    room: Arc<Room>,
    music_runtime: Arc<Mutex<MusicRuntime>>,
    mode: MediaMode,
    url: String,
) -> Result<(), String> {
    music_runtime
        .lock()
        .await
        .check_mode(mode)
        .map_err(ModeConflict::message)?;
    let requested = url.trim();
    let local_file = validate_request(requested, mode)?;
    let collection = !local_file && is_collection_url(requested);
    let tools = crate::shared_media::status();
    if !tools.playback {
        return Err(PLAYBACK_UNAVAILABLE.into());
    }
    if !local_file && (collection || is_youtube_url(requested)) && !tools.youtube {
        return Err(YOUTUBE_UNAVAILABLE.into());
    }
    if collection {
        return append_collection(room, music_runtime, mode, requested.to_owned()).await;
    }
    sync_before_start(&room, &music_runtime).await?;
    music_runtime
        .lock()
        .await
        .check_mode(mode)
        .map_err(ModeConflict::message)?;
    let local_id = room.local_participant().identity().to_string();
    ensure_publisher(&room, &music_runtime).await?;
    let item = queue_item(requested.into(), local_id.clone(), local_file, mode);
    let snapshot;
    let local_commands;
    {
        let mut runtime = music_runtime.lock().await;
        runtime.check_mode(mode).map_err(ModeConflict::message)?;
        snapshot = runtime.snapshot.clone();
        if snapshot.active && snapshot.host_id.as_deref() != Some(&local_id) {
            let mut visible_queue = VecDeque::from(snapshot.queue.clone());
            insert_item(
                &mut visible_queue,
                snapshot.current_item_id.as_deref(),
                item.clone(),
            )
            .map_err(|_| queue_full_error(mode))?;
        }
        runtime
            .owned_sources
            .insert(item.id.clone(), (requested.into(), local_file));
        runtime.owned_items.insert(item.id.clone(), item.clone());
        local_commands = runtime.commands.clone();
    }
    if snapshot.active {
        if snapshot.host_id.as_deref() == Some(&local_id) {
            let (result, accepted) = tokio::sync::oneshot::channel();
            let Some(local_commands) = local_commands else {
                discard_requested_item(&music_runtime, &item.id).await;
                return Err("The shared music host is not ready.".into());
            };
            if local_commands
                .send(MusicCommand::Add {
                    item: item.clone(),
                    result: Some(result),
                })
                .is_err()
            {
                discard_requested_item(&music_runtime, &item.id).await;
                return Err("The shared music host stopped.".into());
            }
            match accepted.await {
                Ok(Ok(_)) => {}
                Ok(Err(_)) => {
                    discard_requested_item(&music_runtime, &item.id).await;
                    return Err(queue_full_error(mode).into());
                }
                Err(_) => {
                    discard_requested_item(&music_runtime, &item.id).await;
                    return Err("The shared music host stopped.".into());
                }
            }
        } else {
            let (result, accepted) = tokio::sync::oneshot::channel();
            music_runtime
                .lock()
                .await
                .pending_additions
                .insert(item.id.clone(), result);
            if let Err(error) = publish_packet(
                &room,
                &MusicPacket::Add {
                    session_id: snapshot.session_id.clone(),
                    item: item.clone(),
                },
            )
            .await
            {
                discard_requested_item(&music_runtime, &item.id).await;
                return Err(error);
            }
            match tokio::time::timeout(Duration::from_secs(60), accepted).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(error))) => {
                    discard_requested_item(&music_runtime, &item.id).await;
                    return Err(match error {
                        AddRejection::Full => queue_full_error(mode),
                        AddRejection::ModeConflict(conflict) => conflict.message(),
                    }
                    .into());
                }
                Ok(Err(_)) | Err(_) => {
                    discard_requested_item(&music_runtime, &item.id).await;
                    return Err("The shared music host stopped.".into());
                }
            }
        }
    } else if let Err(error) = start_new_host(
        room.clone(),
        music_runtime.clone(),
        &local_id,
        item.clone(),
        Vec::new(),
    )
    .await
    {
        discard_requested_item(&music_runtime, &item.id).await;
        return Err(error);
    }
    // The prefetch cache holds audio resolution results; video is resolved by its host.
    if !local_file && snapshot.active && mode == MediaMode::Music {
        spawn_media_preparation(room, music_runtime, item.id, requested.to_owned(), local_id).await;
    }
    Ok(())
}

async fn append_collection(
    room: Arc<Room>,
    music_runtime: Arc<Mutex<MusicRuntime>>,
    mode: MediaMode,
    requested: String,
) -> Result<(), String> {
    let local_id = room.local_participant().identity().to_string();
    let (
        mut observed_session,
        mut observed_revision,
        mut host_generation,
        import_generation,
        observed_active,
    ) = {
        let mut locked = music_runtime.lock().await;
        locked.check_mode(mode).map_err(ModeConflict::message)?;
        locked.import_generation = locked.import_generation.saturating_add(1);
        (
            locked.snapshot.session_id.clone(),
            locked.snapshot.revision,
            locked.generation,
            locked.import_generation,
            locked.snapshot.active,
        )
    };
    let resolved = resolve_collection(&requested).await?;
    let mut items = Vec::with_capacity(resolved.len());
    let mut sources = Vec::with_capacity(resolved.len());
    for (index, entry) in resolved.into_iter().enumerate() {
        let mut hasher = DefaultHasher::new();
        local_id.hash(&mut hasher);
        if mode == MediaMode::Video {
            "video".hash(&mut hasher);
        }
        requested.hash(&mut hasher);
        index.hash(&mut hasher);
        entry.playback_source.hash(&mut hasher);
        let id = format!("{local_id}:import:{:016x}", hasher.finish());
        sources.push((id.clone(), entry.playback_source));
        items.push(MusicQueueItem {
            mode,
            id,
            title: entry.title,
            source_url: entry.source_url,
            artwork_url: entry.artwork_url,
            requested_by: Some(local_id.clone()),
            playback_source: String::new(),
            local_file: false,
        });
    }
    if !queue_is_bounded(&items, None) {
        return Err(queue_full_error(mode).into());
    }

    if !observed_active {
        sync_before_start(&room, &music_runtime).await?;
    }
    {
        let locked = music_runtime.lock().await;
        locked.check_mode(mode).map_err(ModeConflict::message)?;
        if !observed_active && locked.snapshot.active {
            // We were not importing into a specific session. Use the host
            // discovered by sync instead of competing with it.
            observed_session = locked.snapshot.session_id.clone();
            observed_revision = locked.snapshot.revision;
            host_generation = locked.generation;
        }
        if !import_observation_is_current(
            &locked,
            import_generation,
            host_generation,
            &observed_session,
            observed_revision,
        ) {
            return Err(PLAYLIST_STALE_ERROR.into());
        }
        let duplicate_count = items
            .iter()
            .filter(|item| locked.owned_sources.contains_key(&item.id))
            .count();
        if duplicate_count == items.len() {
            return Ok(());
        }
        if duplicate_count != 0 {
            return Err(PLAYLIST_DUPLICATE_ERROR.into());
        }
    }

    ensure_publisher(&room, &music_runtime).await?;

    let (snapshot, local_commands) = {
        let mut locked = music_runtime.lock().await;
        locked.check_mode(mode).map_err(ModeConflict::message)?;
        if !import_observation_is_current(
            &locked,
            import_generation,
            host_generation,
            &observed_session,
            observed_revision,
        ) {
            return Err(PLAYLIST_STALE_ERROR.into());
        }
        for (item, (_, source)) in items.iter().zip(&sources) {
            locked
                .owned_sources
                .insert(item.id.clone(), (source.clone(), false));
            locked.owned_items.insert(item.id.clone(), item.clone());
        }
        (locked.snapshot.clone(), locked.commands.clone())
    };

    let result = if snapshot.active {
        let insertion = if snapshot.host_id.as_deref() == Some(&local_id) {
            if let Some(commands) = local_commands {
                let (result, accepted) = tokio::sync::oneshot::channel();
                if commands
                    .send(MusicCommand::AddBatch {
                        observed_revision,
                        items: items.clone(),
                        result,
                    })
                    .is_err()
                {
                    Err(BatchInsertError::Stale)
                } else {
                    accepted.await.unwrap_or(Err(BatchInsertError::Stale))
                }
            } else {
                Err(BatchInsertError::Stale)
            }
        } else {
            let request_id = format!("{local_id}:import:{import_generation}");
            let (result, accepted) = tokio::sync::oneshot::channel();
            music_runtime
                .lock()
                .await
                .pending_imports
                .insert(request_id.clone(), result);
            if publish_packet(
                &room,
                &MusicPacket::AddBatch {
                    session_id: observed_session.clone(),
                    request_id: request_id.clone(),
                    observed_revision,
                    items: items.clone(),
                },
            )
            .await
            .is_err()
            {
                music_runtime
                    .lock()
                    .await
                    .pending_imports
                    .remove(&request_id);
                Err(BatchInsertError::Stale)
            } else {
                let outcome = tokio::time::timeout(Duration::from_secs(90), accepted)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or(Err(BatchInsertError::Stale));
                music_runtime
                    .lock()
                    .await
                    .pending_imports
                    .remove(&request_id);
                outcome
            }
        };
        insertion.map(drop).map_err(|error| match error {
            BatchInsertError::Full => queue_full_error(mode).into(),
            BatchInsertError::Stale => PLAYLIST_STALE_ERROR.into(),
            BatchInsertError::ModeConflict(existing) => ModeConflict(existing).message().into(),
        })
    } else {
        let mut remaining = items.clone();
        let first = remaining.remove(0);
        start_new_host(room, music_runtime.clone(), &local_id, first, remaining).await
    };

    if result.is_err() {
        let mut locked = music_runtime.lock().await;
        for item in &items {
            locked.discard_item(&item.id);
        }
    }
    result
}

pub(super) async fn control(
    room: Arc<Room>,
    music_runtime: Arc<Mutex<MusicRuntime>>,
    action: String,
    item_id: Option<String>,
    target_seconds: Option<u64>,
    observed_revision: Option<u64>,
    observed_playback_epoch: Option<u64>,
    request_id: Option<String>,
) -> Result<(), String> {
    if !matches!(
        action.as_str(),
        "pause" | "resume" | "stop" | "skip" | "remove" | "seek"
    ) {
        return Err("Unknown music control.".into());
    }
    if action == "remove" && item_id.as_deref().is_none_or(str::is_empty) {
        return Err("Choose a queued song to remove.".into());
    }
    let seek_request = if action == "seek" {
        let item_id = item_id
            .clone()
            .filter(|value| !value.is_empty() && value.len() <= 256)
            .ok_or("The music seek request is invalid.")?;
        let request_id = request_id
            .filter(|value| {
                !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
            })
            .ok_or("The music seek request is invalid.")?;
        Some(MusicSeekRequest {
            session_id: String::new(),
            item_id,
            requester_id: String::new(),
            observed_revision: observed_revision.ok_or("The music seek request is invalid.")?,
            observed_playback_epoch: observed_playback_epoch
                .ok_or("The music seek request is invalid.")?,
            request_id,
            target_seconds: target_seconds.ok_or("The music seek request is invalid.")?,
        })
    } else {
        if target_seconds.is_some()
            || observed_revision.is_some()
            || observed_playback_epoch.is_some()
            || request_id.is_some()
        {
            return Err("The music seek request is invalid.".into());
        }
        None
    };
    let local_id = room.local_participant().identity().to_string();
    let runtime = music_runtime.lock().await;
    if !runtime.snapshot.active {
        return Ok(());
    }
    if let Some(mut request) = seek_request {
        request.session_id = runtime.snapshot.session_id.clone();
        request.requester_id = local_id.clone();
        if runtime.snapshot.current_item_id.as_deref() != Some(&request.item_id)
            || runtime
                .snapshot
                .duration_seconds
                .is_none_or(|duration| duration <= 1 || request.target_seconds >= duration)
        {
            return Err("This track cannot be seeked.".into());
        }
        let session_id = request.session_id.clone();
        let item_id = request.item_id.clone();
        let request_id = request.request_id.clone();
        if runtime.snapshot.host_id.as_deref() == Some(&local_id) {
            let sender = runtime
                .commands
                .clone()
                .ok_or("The music player stopped.")?;
            drop(runtime);
            let (result, accepted) = tokio::sync::oneshot::channel();
            sender
                .send(MusicCommand::Seek { request, result })
                .map_err(|_| "The music player stopped.".to_owned())?;
            return match tokio::time::timeout(Duration::from_secs(10), accepted).await {
                Ok(Ok(Ok(_))) => Ok(()),
                _ => Err("This track cannot be seeked.".into()),
            };
        }
        let (result, accepted) = tokio::sync::oneshot::channel();
        drop(runtime);
        music_runtime
            .lock()
            .await
            .pending_seeks
            .insert(request_id.clone(), result);
        if let Err(error) = publish_packet(
            &room,
            &MusicPacket::Seek {
                session_id,
                item_id,
                observed_revision: request.observed_revision,
                observed_playback_epoch: request.observed_playback_epoch,
                request_id: request_id.clone(),
                target_seconds: request.target_seconds,
            },
        )
        .await
        {
            music_runtime.lock().await.pending_seeks.remove(&request_id);
            return Err(error);
        }
        return match tokio::time::timeout(Duration::from_secs(10), accepted).await {
            Ok(Ok(true)) => Ok(()),
            _ => {
                music_runtime.lock().await.pending_seeks.remove(&request_id);
                Err("This track cannot be seeked.".into())
            }
        };
    }
    if runtime.snapshot.host_id.as_deref() == Some(&local_id) {
        let sender = runtime
            .commands
            .clone()
            .ok_or("The music player stopped.")?;
        drop(runtime);
        let command = match action.as_str() {
            "pause" => MusicCommand::Pause,
            "resume" => MusicCommand::Resume,
            "skip" => MusicCommand::Skip,
            "remove" => MusicCommand::Remove(item_id.expect("validated queue item id")),
            _ => MusicCommand::Stop,
        };
        sender
            .send(command)
            .map_err(|_| "The music player stopped.".into())
    } else {
        let session_id = runtime.snapshot.session_id.clone();
        drop(runtime);
        publish_packet(
            &room,
            &MusicPacket::Control {
                session_id,
                action,
                item_id,
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_requests_allow_web_urls_and_validate_local_extensions_by_mode() {
        for mode in [MediaMode::Music, MediaMode::Video] {
            assert_eq!(
                validate_request("https://example.com/media", mode),
                Ok(false)
            );
            assert!(validate_request("file:///tmp/media.mp4", mode).is_err());
        }
        let dir = tempfile::tempdir().unwrap();
        for (name, mode) in [
            ("clip.MP4", MediaMode::Video),
            ("song.wav", MediaMode::Music),
        ] {
            let path = dir.path().join(name);
            std::fs::File::create(&path).unwrap();
            let path = path.to_str().unwrap();
            assert_eq!(validate_request(path, mode), Ok(true));
            let other = if mode == MediaMode::Music {
                MediaMode::Video
            } else {
                MediaMode::Music
            };
            assert!(validate_request(path, other).is_err());
        }
    }
}
