use std::{
    collections::{HashMap, HashSet},
    panic::AssertUnwindSafe,
    sync::Arc,
    time::Duration,
};

use futures_util::FutureExt;

use livekit::{
    options::TrackPublishOptions,
    participant::ParticipantTrackPermission,
    prelude::*,
    webrtc::{
        audio_source::native::NativeAudioSource,
        prelude::{AudioSourceOptions, RtcAudioSource},
    },
};
use livekit_protocol::{ParticipantPermission, TrackSource as GrantSource};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{AbortHandle, JoinSet},
};

use crate::http::{AuthenticatedContext, ContextError, HttpPolicy};

use super::{
    apply_control, arma,
    audio::{self, Capture},
    away_note::{self, Packet as NotePacket},
    camera, credentials,
    listening::RemoteGain,
    music,
    presence::Presence,
    screen, soundboard, video_view, Command, Operation, VoiceError, VoiceJoinRequest,
    VoiceListeningGains, VoicePhase, VoicePresence, VoiceSnapshot,
};

pub(super) struct SoundboardStartup {
    pub inbox: mpsc::Receiver<soundboard::Play>,
    pub auto: Option<(
        soundboard::JoinSoundOptions,
        tokio::sync::OwnedSemaphorePermit,
    )>,
}

fn remote_participant_ids(room: &Room) -> std::collections::BTreeSet<String> {
    room.remote_participants()
        .into_keys()
        .map(|id| id.to_string())
        .collect()
}

fn refresh_remote_participants(room: &Room, state: &mut VoiceSnapshot) -> bool {
    if state.phase != VoicePhase::Connected {
        return false;
    }
    // Events can be queued while the room map advances. Read the map rather
    // than replaying deltas into a snapshot that may already include them.
    let current = remote_participant_ids(room);
    if current == state.remote_participants {
        return false;
    }
    state.remote_participants = current;
    true
}

const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) async fn run(
    policy: Arc<HttpPolicy>,
    context: AuthenticatedContext,
    request: VoiceJoinRequest,
    mut commands: mpsc::Receiver<Command>,
    state_tx: watch::Sender<VoiceSnapshot>,
    presence_tx: mpsc::Sender<VoicePresence>,
    mut ready: oneshot::Sender<Result<(), VoiceError>>,
    sounds: SoundboardStartup,
    mut screen: screen::ScreenRoom,
    mut camera: camera::CameraRoom,
    listening_gains: VoiceListeningGains,
    music_inbox: mpsc::Receiver<music::Command>,
    music_updates: watch::Sender<music::MusicSnapshot>,
    playback_frames: video_view::FrameSender,
    arma: Option<arma::Integration>,
) -> Result<(), VoiceError> {
    let scope_end = policy.authenticated_scope_ended(&context);
    tokio::pin!(scope_end);
    let cancelled = VoiceError::Authentication(ContextError::Cancelled);
    let connection = async {
        let credentials = credentials::fetch_credentials(&policy, &context, &request.channel_id)
            .await
            .map_err(VoiceError::Credentials)?;
        let mut options = RoomOptions::default();
        options.auto_subscribe = false;
        options.join_retries = 0;
        options.connect_timeout = Duration::from_secs(12);
        Room::connect(&credentials.url, &credentials.token, options)
            .await
            .map_err(|_| VoiceError::Connection)
    };
    let (room, mut events) = match tokio::select! {
        biased;
        _ = ready.closed() => return Ok(()),
        _ = &mut scope_end => Err(cancelled.clone()),
        result = connection => result,
    } {
        Ok(result) => result,
        Err(error) => {
            let _ = ready.send(Err(error.clone()));
            return Err(error);
        }
    };

    let room = Arc::new(room);
    let setup = tokio::select! {
        biased;
        _ = ready.closed() => Err(VoiceError::Disconnected),
        _ = &mut scope_end => Err(cancelled.clone()),
        result = setup_microphone(&room, &request) => result,
    };
    let (mut microphone, mut capture) = match setup {
        Ok(audio) => audio,
        Err(error) => {
            let _ = close(&room).await;
            let _ = ready.send(Err(error.clone()));
            return Err(error);
        }
    };
    let mut state = state_tx.borrow().clone();
    state.set_phase(VoicePhase::Connected);
    state.can_publish_data = away_note::can_publish(&room);
    state.can_speak = capture.is_some();
    state.muted = !state.can_speak;
    update_microphone(&state, microphone.as_ref(), capture.as_ref(), false);
    let local_id = room.local_participant().identity().to_string();
    state.remote_participants = remote_participant_ids(&room);
    let mut presence = Presence::default();
    let (arma_routes, mut arma_route) = watch::channel(arma::Route::Normal);
    let mut arma_jobs = JoinSet::new();
    if let Some(arma) = arma {
        arma_jobs.spawn(arma.run(local_id.clone(), request.channel_id.clone(), arma_routes));
    }
    let mut arma_permissions = None;
    let mut module_changes = crate::shared_media::changed();
    let media_installed = crate::shared_media::status().playback;
    let mut playback = Playback {
        media_installed,
        gains: listening_gains.clone(),
        viewed_audio: Some(screen.viewed_audio.clone()),
        ..Playback::default()
    };
    playback.reconcile(&room, &state, &request, screen.viewing.target.as_deref());
    state_tx.send_replace(state.clone());

    let mut music_state = music_updates.subscribe();
    let mut media_view = video_view::Viewing::playback(playback_frames);
    media_view.module_installed = media_installed;
    let music_cancel = tokio_util::sync::CancellationToken::new();
    let mut music_job = JoinSet::new();
    music_job.spawn(music::run(
        room.clone(),
        room.subscribe(),
        state_tx.subscribe(),
        music_inbox,
        music_updates,
        request.audio.output_device.clone(),
        request.audio.output_volume,
        listening_gains.clone(),
        music_cancel.clone(),
    ));
    let mut sound_jobs = JoinSet::new();
    // Preserve room ownership across an event-handler panic so we can close
    // the server session and publish a terminal snapshot instead of vanishing.
    let result = AssertUnwindSafe(async {
    if ready.send(Ok(())).is_err() {
        Ok(())
    } else {
        sound_jobs.spawn(soundboard::run(
            room.clone(),
            state_tx.subscribe(),
            sounds.inbox,
            sounds.auto,
            request.audio.output_device.clone(),
            listening_gains,
        ));
        loop {
            let video_retry_at = [screen.viewing.retry_at(), camera.viewing.retry_at(), media_view.retry_at()]
                .into_iter().flatten().min();
            tokio::select! {
                biased;
                _ = &mut scope_end => break Err(cancelled),
                change = arma_route.changed(), if !arma_jobs.is_empty() => {
                    let next = if change.is_ok() {
                        arma_route.borrow_and_update().clone()
                    } else if playback.arma.is_proximity() {
                        arma::Route::Blocked
                    } else {
                        arma::Route::Normal
                    };
                    playback.gains.set_arma(next.clone());
                    let previous = std::mem::replace(&mut playback.arma, next);
                    if playback.arma.blocks_microphone() {
                        if state.active_speakers.remove(&local_id) {
                            state_tx.send_replace(state.clone());
                        }
                        update_microphone(&state, microphone.as_ref(), capture.as_ref(), true);
                    }
                    if matches!(playback.arma, arma::Route::Blocked) {
                        playback.stop().await;
                    }
                    update_arma_permissions(&room, &playback.arma, &mut arma_permissions, false).await;
                    update_microphone(&state, microphone.as_ref(), capture.as_ref(), playback.arma.blocks_microphone());
                    if previous.is_proximity() && !playback.arma.blocks_microphone() {
                        request_missing_microphones(&room, |id| {
                            arma_receive_reopened(&previous, &playback.arma, id)
                        });
                    }
                    playback.reconcile(&room, &state, &request, screen.viewing.target.as_deref());
                    if change.is_err() { arma_jobs.shutdown().await; }
                }
                command = commands.recv() => {
                    let Some((operation, reply)) = command else { break Ok(()); };
                    if reply.is_closed() { continue; }
                    let control = match operation {
                        Operation::Audio(control) => control,
                        Operation::AwayNote(note) => {
                            let result = away_note::publish(&room, state.phase, NotePacket::Set(note.as_deref()), None).await.map(|()| {
                                if away_note::update(&mut state, &local_id, note.as_deref()) {
                                    state_tx.send_replace(state.clone());
                                }
                                state.clone()
                            });
                            let _ = reply.send(result);
                            continue;
                        }
                    };
                    let result = apply_control(&mut state, control).map(|()| {
                        if state.effectively_muted() || playback.arma.blocks_microphone() {
                            state.active_speakers.remove(&local_id);
                        }
                        update_microphone(&state, microphone.as_ref(), capture.as_ref(), playback.arma.blocks_microphone());
                        state.clone()
                    });
                    if result.is_ok() {
                        // Stop the sink, including previously buffered PCM, before acknowledging deafen.
                        if state.deafened { playback.stop().await; }
                        playback.reconcile(&room, &state, &request, screen.viewing.target.as_deref());
                        state_tx.send_replace(state.clone());
                    }
                    let _ = reply.send(result);
                }
                command = camera.inbox.recv() => {
                    match command {
                        Some(camera::Command::Start(options, reply)) if !reply.is_closed() => {
                            let _ = reply.send(camera.start(room.clone(), state.phase == VoicePhase::Connected, options));
                        }
                        Some(camera::Command::Stop(reply)) => camera.stop(Some(reply)),
                        Some(camera::Command::View(target, reply)) if !reply.is_closed() => {
                            let connected = state.phase == VoicePhase::Connected;
                            if connected || state.phase == VoicePhase::Reconnecting || target.is_none() {
                                camera.viewing.select(target);
                                camera.viewing.reconcile(&room, connected).await;
                                let _ = reply.send(Ok(()));
                            } else {
                                let _ = reply.send(Err(camera::CameraError::Disconnected));
                            }
                        }
                        None => break Ok(()),
                        _ => {}
                    }
                }
                result = camera.jobs.join_next(), if !camera.jobs.is_empty() => {
                    if let Some(result) = result {
                        camera.finished(result.unwrap_or(Err(camera::CameraError::Capture)));
                    }
                }
                command = screen.inbox.recv() => {
                    match command {
                        Some(screen::Command::Start(options, reply)) if !reply.is_closed() => {
                            let _ = reply.send(screen.sharing.start(room.clone(), state.phase == VoicePhase::Connected, options, &request.audio.output_device));
                        }
                        Some(screen::Command::Stop(reply)) => screen.sharing.stop(Some(reply)),
                        Some(screen::Command::View(target, reply)) if !reply.is_closed() => {
                            if matches!(state.phase, VoicePhase::Connected | VoicePhase::Reconnecting) || target.is_none() {
                                screen.viewing.select(target);
                                playback.reconcile(&room, &state, &request, screen.viewing.target.as_deref());
                                screen.viewing.reconcile(&room, state.phase == VoicePhase::Connected).await;
                                let _ = reply.send(Ok(()));
                            } else {
                                let _ = reply.send(Err(screen::ScreenShareError::Disconnected));
                            }
                        }
                        None => break Ok(()),
                        _ => {}
                    }
                }
                result = screen.sharing.jobs.join_next(), if !screen.sharing.jobs.is_empty() => {
                    if let Some(result) = result {
                        screen.sharing.finished(result.unwrap_or(Err(screen::ScreenShareError::Capture)));
                    }
                }
                Ok(()) = module_changes.changed() => {
                    let installed = crate::shared_media::status().playback;
                    if playback.media_installed != installed {
                        playback.media_installed = installed;
                        media_view.module_installed = installed;
                        playback.reconcile(&room, &state, &request, screen.viewing.target.as_deref());
                        media_view.reconcile(&room, state.phase == VoicePhase::Connected).await;
                    }
                }
                Ok(()) = music_state.changed() => {
                    let snapshot = music_state.borrow_and_update().clone();
                    media_view.reconcile_playback(&room, state.phase == VoicePhase::Connected, &snapshot).await;
                }
                event = events.recv() => {
                    match event {
                        None => {
                            super::diagnostics::record(format_args!("livekit.event_stream_closed"));
                            eprintln!("voice room: LiveKit event stream closed");
                            break Err(VoiceError::Disconnected);
                        }
                        Some(RoomEvent::Disconnected { reason }) => {
                            super::diagnostics::record(format_args!("livekit.disconnected reason={reason:?}"));
                            eprintln!("voice room: LiveKit disconnected ({reason:?})");
                            break Err(VoiceError::RoomDisconnected(format!("{reason:?}")));
                        }
                        Some(RoomEvent::Connected { participants_with_tracks }) => {
                            super::diagnostics::record(format_args!("livekit.connected peers={}", participants_with_tracks.len()));
                            // Use the ordered event baseline: the live room map may already
                            // include joins whose events are still in this queue.
                            presence.seed(participants_with_tracks.into_iter().map(|(p, _)| p.identity().to_string()), &local_id);
                        }
                        Some(RoomEvent::Reconnecting) => {
                            super::diagnostics::record(format_args!("livekit.reconnecting"));
                            presence.set_live(false);
                            state.set_phase(VoicePhase::Reconnecting);
                            screen.sharing.stop(None);
                            camera.stop(None);
                            screen.viewing.reconcile(&room, false).await;
                            camera.viewing.reconcile(&room, false).await;
                            media_view.reconcile(&room, false).await;
                            update_microphone(&state, microphone.as_ref(), capture.as_ref(), playback.arma.blocks_microphone());
                            state_tx.send_replace(state.clone());
                            playback.stop().await;
                            playback.reconcile(&room, &state, &request, screen.viewing.target.as_deref());
                        }
                        Some(RoomEvent::Reconnected) => {
                            super::diagnostics::record(format_args!("livekit.reconnected"));
                            presence.set_live(true);
                            state.set_phase(VoicePhase::Connected);
                            update_arma_permissions(&room, &playback.arma, &mut arma_permissions, true).await;
                            if !playback.arma.is_proximity() && arma_permissions.is_some() {
                                request_missing_microphones(&room, |_| true);
                            }
                            state.remote_participants = remote_participant_ids(&room);
                            state.away_notes.retain(|id, _| id == &local_id || state.remote_participants.contains(id));
                            state.can_publish_data = away_note::can_publish(&room);
                            screen.viewing.reconcile(&room, true).await;
                            camera.viewing.reconcile(&room, true).await;
                            media_view.reconcile(&room, true).await;
                            if !grant_allows_microphone(room.local_participant().permission().as_ref()) {
                                revoke(&mut state, &mut microphone, &mut capture);
                            }
                            update_microphone(&state, microphone.as_ref(), capture.as_ref(), playback.arma.blocks_microphone());
                            playback.reconcile(&room, &state, &request, screen.viewing.target.as_deref());
                            state_tx.send_replace(state.clone());
                            away_note::resync(&room, &state, &local_id).await;
                        }
                        Some(RoomEvent::DataReceived {
                            topic, participant: Some(participant),
                            payload, kind: DataPacketKind::Reliable,
                        }) if topic.as_deref() == Some(away_note::TOPIC) => {
                            let identity = participant.identity();
                            // Ignore queued packets from a participant who has left or been replaced.
                            if !room.remote_participants().get(&identity).is_some_and(|current| current.sid() == participant.sid()) {
                                continue;
                            }
                            match NotePacket::decode(&payload) {
                                Some(NotePacket::Set(note)) => {
                                    if away_note::update(&mut state, &identity.to_string(), note) {
                                        state_tx.send_replace(state.clone());
                                    }
                                }
                                Some(NotePacket::Sync) => {
                                    let note = state.away_notes.get(&local_id).map(String::as_str);
                                    let _ = away_note::publish(&room, state.phase, NotePacket::Set(note), Some(identity)).await;
                                }
                                None => {}
                            }
                        }
                        Some(RoomEvent::ActiveSpeakersChanged { speakers }) if state.phase == VoicePhase::Connected => {
                            let locally_muted = state.effectively_muted() || playback.arma.blocks_microphone();
                            let active_speakers = speakers.into_iter()
                                .filter(|speaker| !locally_muted || !matches!(speaker, Participant::Local(_)))
                                .map(|speaker| speaker.identity().to_string())
                                .collect();
                            if state.active_speakers != active_speakers {
                                state.active_speakers = active_speakers;
                                state_tx.send_replace(state.clone());
                            }
                        }
                        Some(RoomEvent::ParticipantConnected(participant)) => {
                            update_arma_permissions(&room, &playback.arma, &mut arma_permissions, false).await;
                            if refresh_remote_participants(&room, &mut state) {
                                state_tx.send_replace(state.clone());
                            }
                            if let Some(event) = presence.update(participant.identity().to_string(), &local_id, true) {
                                let _ = presence_tx.try_send(event);
                            }
                            if let Some(note) = state.away_notes.get(&local_id) {
                                let _ = away_note::publish(&room, state.phase, NotePacket::Set(Some(note)), Some(participant.identity())).await;
                            }
                        }
                        Some(RoomEvent::ParticipantDisconnected(participant)) => {
                            update_arma_permissions(&room, &playback.arma, &mut arma_permissions, false).await;
                            if let Some(event) = presence.update(participant.identity().to_string(), &local_id, false) {
                                let _ = presence_tx.try_send(event);
                            }
                            screen.viewing.reconcile(&room, state.phase == VoicePhase::Connected).await;
                            camera.viewing.reconcile(&room, state.phase == VoicePhase::Connected).await;
                            media_view.reconcile(&room, state.phase == VoicePhase::Connected).await;
                            let membership_changed = refresh_remote_participants(&room, &mut state);
                            let id = participant.identity().to_string();
                            let note_removed = away_note::update(&mut state, &id, None);
                            super::diagnostics::record(format_args!("livekit.peer_left phase={:?} remaining_peers={}", state.phase, state.remote_participants.len()));
                            if state.active_speakers.remove(&id) || membership_changed || note_removed {
                                state_tx.send_replace(state.clone());
                            }
                            playback.reconcile(&room, &state, &request, screen.viewing.target.as_deref());
                        }
                        Some(RoomEvent::ParticipantPermissionChanged { participant: Participant::Local(_), permission }) => {
                            let had_data_grant = state.can_publish_data;
                            state.can_publish_data = state.phase == VoicePhase::Connected && away_note::can_publish(&room);
                            if state.can_publish_data != had_data_grant {
                                state_tx.send_replace(state.clone());
                                if state.can_publish_data {
                                    away_note::resync(&room, &state, &local_id).await;
                                }
                            }
                            let connected = state.phase == VoicePhase::Connected;
                            screen.viewing.reconcile(&room, connected).await;
                            camera.viewing.reconcile(&room, connected).await;
                            media_view.reconcile(&room, connected).await;
                            screen.sharing.check_grant(permission.as_ref());
                            if !camera::allows_camera(permission.as_ref()) { camera.stop(None); }
                            if !grant_allows_microphone(permission.as_ref()) {
                                state.active_speakers.remove(&local_id);
                                revoke(&mut state, &mut microphone, &mut capture);
                                state_tx.send_replace(state.clone());
                            }
                        }
                        Some(RoomEvent::TrackPublished { publication, participant }) => {
                            if publication.kind() == TrackKind::Video {
                                super::diagnostics::record(format_args!("video.track_published source={:?} muted={}", publication.source(), publication.is_muted()));
                            }
                            if publication.kind() == TrackKind::Audio {
                                let selected = screen.viewing.target.as_deref()
                                    .is_some_and(|id| id == participant.identity().to_string());
                                let enabled = !state.deafened && state.phase == VoicePhase::Connected;
                                // LiveKit exposes the publication in the participant map before
                                // wiring its signaling callback. An earlier scan may have set
                                // is_desired without actually sending the subscription request.
                                publication.set_subscribed(playback.wants(
                                    &participant.identity().to_string(), &publication.name(), publication.source(), enabled, selected,
                                ));
                            }
                            playback.reconcile(&room, &state, &request, screen.viewing.target.as_deref());
                            let connected = state.phase == VoicePhase::Connected;
                            let sid = publication.sid();
                            screen.viewing.reconcile_published(&room, connected, Some(&sid)).await;
                            camera.viewing.reconcile_published(&room, connected, Some(&sid)).await;
                            media_view.reconcile_published(&room, connected, Some(&sid)).await;
                        }
                        Some(RoomEvent::TrackSubscriptionFailed { participant, track_sid, .. }) => {
                            if let Some(publication) = participant.get_track_publication(&track_sid) {
                                if publication.kind() == TrackKind::Video {
                                    super::diagnostics::record(format_args!("video.subscription_failed source={:?}", publication.source()));
                                    let connected = state.phase == VoicePhase::Connected;
                                    screen.viewing.reconcile(&room, connected).await;
                                    camera.viewing.reconcile(&room, connected).await;
                                    media_view.reconcile(&room, connected).await;
                                }
                            }
                        }
                        Some(event @ (RoomEvent::TrackSubscribed { .. }
                            | RoomEvent::TrackUnsubscribed { .. }
                            | RoomEvent::TrackUnpublished { .. })) => {
                            let (publication, awaiting_attachment) = match event {
                                RoomEvent::TrackUnsubscribed { publication, .. } => (publication, true),
                                RoomEvent::TrackSubscribed { publication, .. }
                                | RoomEvent::TrackUnpublished { publication, .. } => (publication, false),
                                _ => unreachable!(),
                            };
                            if publication.kind() == TrackKind::Audio {
                                playback.audio_attachment_changed(publication.sid(), awaiting_attachment);
                            } else if publication.kind() == TrackKind::Video {
                                super::diagnostics::record(format_args!("video.track_update source={:?} attached={}", publication.source(), publication.track().is_some()));
                            }
                            playback.reconcile(&room, &state, &request, screen.viewing.target.as_deref());
                            screen.viewing.reconcile(&room, state.phase == VoicePhase::Connected).await;
                            camera.viewing.reconcile(&room, state.phase == VoicePhase::Connected).await;
                            media_view.reconcile(&room, state.phase == VoicePhase::Connected).await;
                        }
                        Some(RoomEvent::LocalTrackPublished { publication, .. }
                            | RoomEvent::LocalTrackUnpublished { publication, .. }
                            | RoomEvent::LocalTrackRepublished { publication, .. }) => {
                            update_arma_permissions(&room, &playback.arma, &mut arma_permissions, false).await;
                            if publication.kind() == TrackKind::Video {
                                media_view.reconcile(&room, state.phase == VoicePhase::Connected).await;
                            }
                        }
                        Some(RoomEvent::TrackMuted { .. } | RoomEvent::TrackUnmuted { .. }) => {
                            playback.reconcile(&room, &state, &request, screen.viewing.target.as_deref());
                            screen.viewing.reconcile(&room, state.phase == VoicePhase::Connected).await;
                            camera.viewing.reconcile(&room, state.phase == VoicePhase::Connected).await;
                            media_view.reconcile(&room, state.phase == VoicePhase::Connected).await;
                        }
                        _ => {}
                    }
                }
                _ = async { tokio::time::sleep_until(video_retry_at.unwrap()).await }, if video_retry_at.is_some() => {
                    let connected = state.phase == VoicePhase::Connected;
                    screen.viewing.recover(&room, connected).await;
                    camera.viewing.recover(&room, connected).await;
                    media_view.recover(&room, connected).await;
                }
                result = read_capture(&mut capture) => {
                    let failure = match (result, capture.as_mut()) {
                        (Err(_), _) => Some("input read failed"),
                        (Ok(()), Some(capture)) => match tokio::time::timeout(
                            Duration::from_millis(250), capture.send_frame(state.effectively_muted() || playback.arma.blocks_microphone()),
                        ).await {
                            Ok(Ok(())) => None,
                            Ok(Err(_)) => Some("frame submission failed"),
                            Err(_) => Some("frame submission timed out"),
                        },
                        (Ok(()), None) => None,
                    };
                    if let Some(reason) = failure {
                        eprintln!("voice room: microphone stopped ({reason}); continuing listen-only");
                        microphone_failed(&mut state, &mut microphone, &mut capture, &local_id);
                        state_tx.send_replace(state.clone());
                    }
                }
                () = playback.reap(), if !playback.jobs.is_empty() => {}
            }
        }
    }
    })
    .catch_unwind()
    .await
    .unwrap_or(Err(VoiceError::RoomWorkerFailed));
    super::diagnostics::record(format_args!(
        "livekit.worker_exited outcome={}",
        result
            .as_ref()
            .err()
            .map_or("ok", super::diagnostics::error_kind)
    ));
    drop(presence_tx);
    state.set_phase(VoicePhase::Disconnected);
    state.error = result.as_ref().err().cloned();
    state_tx.send_replace(state.clone());
    update_microphone(&state, microphone.as_ref(), capture.as_ref(), false);
    drop(capture);
    arma_jobs.shutdown().await;
    drop(commands);
    camera.inbox.close();
    camera.stop(None);
    camera.viewing.stop().await;
    screen.inbox.close();
    screen.sharing.stop(None);
    screen.viewing.stop().await;
    media_view.stop().await;
    music_cancel.cancel();
    sound_jobs.shutdown().await;
    playback.stop().await;
    let _ = music_job.join_next().await;
    playback.gains.set_arma(arma::Route::Normal);
    if let Some(sharing) = screen.sharing.jobs.join_next().await {
        screen
            .sharing
            .finished(sharing.unwrap_or(Err(screen::ScreenShareError::Capture)));
    }
    if let Some(job) = camera.jobs.join_next().await {
        camera.finished(job.unwrap_or(Err(camera::CameraError::Capture)));
    }
    let result = result.and(close(&room).await);
    state.error = result.as_ref().err().cloned();
    state_tx.send_replace(state);
    result
}

async fn close(room: &Room) -> Result<(), VoiceError> {
    let close = room.close();
    tokio::time::timeout(CLOSE_TIMEOUT, close)
        .await
        .map_err(|_| VoiceError::Close)?
        .map_err(|_| VoiceError::Close)
}

async fn setup_microphone(
    room: &Room,
    request: &VoiceJoinRequest,
) -> Result<(Option<LocalAudioTrack>, Option<Capture>), VoiceError> {
    let participant = room.local_participant();
    if !request.can_speak || !grant_allows_microphone(participant.permission().as_ref()) {
        return Ok((None, None));
    }
    let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100);
    let track =
        LocalAudioTrack::create_audio_track("microphone", RtcAudioSource::Native(source.clone()));
    track.mute();
    tokio::time::timeout(
        Duration::from_secs(8),
        participant.publish_track(
            LocalTrack::Audio(track.clone()),
            TrackPublishOptions {
                source: TrackSource::Microphone,
                ..Default::default()
            },
        ),
    )
    .await
    .map_err(|_| VoiceError::Publish)?
    .map_err(|_| VoiceError::Publish)?;
    if !grant_allows_microphone(participant.permission().as_ref()) {
        return Ok((None, None));
    }
    let capture = Capture::open(&request.audio, source).await?;
    if !grant_allows_microphone(participant.permission().as_ref()) {
        return Ok((None, None));
    }
    Ok((Some(track), Some(capture)))
}

pub(super) fn grant_allows_microphone(permission: Option<&ParticipantPermission>) -> bool {
    permission.is_none_or(|permission| {
        permission.can_publish
            && (permission.can_publish_sources.is_empty()
                || permission
                    .can_publish_sources
                    .contains(&(GrantSource::Microphone as i32)))
    })
}

fn revoke(
    state: &mut VoiceSnapshot,
    microphone: &mut Option<LocalAudioTrack>,
    capture: &mut Option<Capture>,
) {
    state.can_speak = false;
    state.muted = true;
    update_microphone(state, microphone.as_ref(), capture.as_ref(), false);
    *capture = None;
    *microphone = None;
}

fn update_microphone(
    state: &VoiceSnapshot,
    microphone: Option<&LocalAudioTrack>,
    capture: Option<&Capture>,
    proximity_blocked: bool,
) {
    if let Some(track) = microphone {
        if proximity_blocked || state.effectively_muted() {
            track.mute();
            if let Some(capture) = capture {
                capture.clear();
            }
        } else {
            track.unmute();
        }
    }
}

// Match the lifetime boundary in Tauri: a failed microphone is not a failed room.
fn microphone_failed(
    state: &mut VoiceSnapshot,
    microphone: &mut Option<LocalAudioTrack>,
    capture: &mut Option<Capture>,
    local_id: &str,
) {
    revoke(state, microphone, capture);
    state.active_speakers.remove(local_id);
    state.error = Some(VoiceError::Capture);
}

async fn read_capture(capture: &mut Option<Capture>) -> Result<(), VoiceError> {
    match capture {
        Some(capture) => capture.read().await,
        None => std::future::pending().await,
    }
}

// Publish explicit microphone permissions so clients outside proximity mode
// cannot receive the restricted microphone even if they subscribe to everything.
#[derive(PartialEq, Eq)]
enum ArmaPermissions {
    Open,
    Restricted(Vec<(ParticipantIdentity, Vec<TrackSid>)>),
}

impl ArmaPermissions {
    fn needs_update(&self, previous: Option<&Self>, reconnected: bool) -> bool {
        // None means Arma has never touched this call's outbound permissions.
        previous.map_or(self != &Self::Open, |previous| {
            reconnected || self != previous
        })
    }
}

async fn update_arma_permissions(
    room: &Room,
    route: &arma::Route,
    previous: &mut Option<ArmaPermissions>,
    reconnected: bool,
) {
    let local = room.local_participant();
    let next = if route.is_proximity() {
        let mut tracks: Vec<_> = local.track_publications().into_iter().collect();
        tracks.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
        let mut allowed: Vec<_> = room
            .remote_participants()
            .into_keys()
            .map(|id| {
                let voice_allowed = route.allows_transmit(id.as_str());
                let subscriptions = tracks
                    .iter()
                    .filter(|(_, publication)| {
                        publication.source() != TrackSource::Microphone
                            || publication.name() != "microphone"
                            || voice_allowed
                    })
                    .map(|(sid, _)| sid.clone())
                    .collect();
                (id, subscriptions)
            })
            .collect();
        allowed.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
        ArmaPermissions::Restricted(allowed)
    } else {
        ArmaPermissions::Open
    };
    if !next.needs_update(previous.as_ref(), reconnected) {
        return;
    }
    let (open, permissions) = match &next {
        ArmaPermissions::Open => (true, Vec::new()),
        ArmaPermissions::Restricted(allowed) => (
            false,
            allowed
                .iter()
                .map(|(identity, tracks)| ParticipantTrackPermission {
                    participant_identity: identity.clone(),
                    allow_all: false,
                    allowed_track_sids: tracks.clone(),
                })
                .collect(),
        ),
    };
    // Keep the requested state for replay on reconnect; the SDK doesn't expose an SFU ack.
    let _ = local
        .set_track_subscription_permissions(open, permissions)
        .await;
    *previous = Some(next);
}

fn arma_receive_reopened(previous: &arma::Route, next: &arma::Route, identity: &str) -> bool {
    match next {
        arma::Route::Normal => previous.is_proximity(),
        arma::Route::Active { .. } => previous.sound(identity).0 == 0 && next.sound(identity).0 > 0,
        arma::Route::Blocked => false,
    }
}

fn request_missing_microphones(room: &Room, should_request: impl Fn(&str) -> bool) {
    for (identity, participant) in room.remote_participants() {
        if !should_request(identity.as_str()) {
            continue;
        }
        for publication in participant.track_publications().into_values() {
            // A denied mic can still be desired. Reassert interest without granting permissions.
            if publication.name() == "microphone"
                && publication.source() == TrackSource::Microphone
                && publication.is_desired()
                && !publication.is_subscribed()
            {
                publication.set_subscribed(true);
            }
        }
    }
}

#[derive(Default)]
struct Playback {
    media_installed: bool,
    arma: arma::Route,
    gains: VoiceListeningGains,
    viewed_audio: Option<watch::Sender<Option<String>>>,
    jobs: JoinSet<Result<(), VoiceError>>,
    tracks: HashMap<TrackSid, AbortHandle>,
    awaiting_attachment: HashSet<TrackSid>,
}

fn wants_remote_audio(
    name: &str,
    source: TrackSource,
    enabled: bool,
    selected: bool,
    media_installed: bool,
) -> bool {
    if source == TrackSource::ScreenshareAudio {
        enabled && selected
    } else {
        name != "music" || media_installed
    }
}

impl Playback {
    fn wants(
        &self,
        identity: &str,
        name: &str,
        source: TrackSource,
        enabled: bool,
        selected: bool,
    ) -> bool {
        wants_remote_audio(name, source, enabled, selected, self.media_installed)
            && (!self.arma.is_proximity()
                || !matches!(
                    RemoteGain::for_track(name, source, identity),
                    RemoteGain::Music
                ))
    }

    fn audio_attachment_changed(&mut self, sid: TrackSid, awaiting_attachment: bool) {
        if let Some(worker) = self.tracks.remove(&sid) {
            worker.abort();
        }
        // LiveKit emits TrackUnsubscribed before changing publication.track().
        // Don't let a scan reattach the old sink while waiting for TrackSubscribed.
        // TrackSubscribed itself denotes a fresh attachment even if the SID is unchanged.
        if awaiting_attachment {
            self.awaiting_attachment.insert(sid);
        } else {
            self.awaiting_attachment.remove(&sid);
        }
    }

    async fn reap(&mut self) {
        // Keep failed sinks recorded until the attachment changes or is no longer wanted,
        // so unrelated events don't respawn a failing sink.
        match self.jobs.join_next().await {
            Some(Ok(Err(error))) => eprintln!("voice room: remote audio stopped: {error}"),
            Some(Err(error)) if !error.is_cancelled() => {
                eprintln!("voice room: remote audio task failed");
            }
            _ => {}
        }
    }

    async fn stop(&mut self) {
        self.tracks.clear();
        self.jobs.shutdown().await;
    }

    fn reconcile(
        &mut self,
        room: &Room,
        state: &VoiceSnapshot,
        request: &VoiceJoinRequest,
        target: Option<&str>,
    ) {
        let enabled = !state.deafened && state.phase == VoicePhase::Connected;
        let mut active = HashMap::new();
        let mut viewed_audio = None;
        for participant in room.remote_participants().into_values() {
            let identity = participant.identity().to_string();
            let selected = target.is_some_and(|id| identity == id);
            for publication in participant.track_publications().into_values() {
                if publication.kind() != TrackKind::Audio {
                    continue;
                }
                let stereo = publication.source() == TrackSource::ScreenshareAudio;
                if stereo && selected && state.phase == VoicePhase::Connected {
                    viewed_audio = Some(identity.clone());
                }
                let wanted = self.wants(
                    &identity,
                    &publication.name(),
                    publication.source(),
                    enabled,
                    selected,
                );
                if publication.is_desired() != wanted {
                    publication.set_subscribed(wanted);
                }
                publication.set_enabled(enabled && wanted);
                if enabled && wanted && (!stereo || !publication.is_muted()) {
                    if let Some(RemoteTrack::Audio(track)) = publication.track() {
                        let gain = RemoteGain::for_track(
                            &publication.name(),
                            publication.source(),
                            &identity,
                        );
                        active.insert(publication.sid(), (track, stereo, gain));
                    }
                }
            }
        }
        if let Some(tx) = &self.viewed_audio {
            tx.send_if_modified(|current| {
                if *current == viewed_audio {
                    return false;
                }
                *current = viewed_audio;
                true
            });
        }
        let gains = self.gains.clone();
        self.reconcile_workers(active, |jobs, (track, stereo, gain)| {
            jobs.spawn(audio::play(
                track,
                request.audio.output_device.clone(),
                request.audio.output_volume,
                stereo,
                gain,
                gains.clone(),
            ))
        });
    }

    fn reconcile_workers<T>(
        &mut self,
        active: HashMap<TrackSid, T>,
        mut start: impl FnMut(&mut JoinSet<Result<(), VoiceError>>, T) -> AbortHandle,
    ) {
        self.tracks.retain(|sid, task| {
            let keep = active.contains_key(sid);
            if !keep {
                task.abort();
            }
            keep
        });
        for (sid, track) in active {
            if !self.awaiting_attachment.contains(&sid) {
                self.tracks
                    .entry(sid)
                    .or_insert_with(|| start(&mut self.jobs, track));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arma_bypass_reopens_transmit_permissions_and_replays_them_on_reconnect() {
        let open = ArmaPermissions::Open;
        let restricted = ArmaPermissions::Restricted(Vec::new());
        assert!(!open.needs_update(None, false));
        assert!(!open.needs_update(None, true));
        assert!(restricted.needs_update(None, false));
        assert!(open.needs_update(Some(&restricted), false));
        assert!(!open.needs_update(Some(&open), false));
        assert!(open.needs_update(Some(&open), true));
        assert!(restricted.needs_update(Some(&restricted), true));
    }

    #[test]
    fn arma_receive_retries_missing_mics_only_at_reopen_edges() {
        let active = |gain, radio_filter| arma::Route::Active {
            peers: [("peer".into(), arma::Peer { gain, radio_filter })].into(),
            tx_peers: Default::default(),
            radio_effect: true,
        };
        let inaudible = active(0, None);
        let direct = active(30, None);
        let radio = active(65, Some(20));
        assert!(arma_receive_reopened(&inaudible, &direct, "peer"));
        assert!(arma_receive_reopened(&inaudible, &radio, "peer"));
        assert!(arma_receive_reopened(
            &arma::Route::Blocked,
            &direct,
            "peer"
        ));
        assert!(arma_receive_reopened(
            &direct,
            &arma::Route::Normal,
            "unlisted"
        ));
        assert!(!arma_receive_reopened(&direct, &radio, "peer"));
        assert!(!arma_receive_reopened(&radio, &radio, "peer"));
        assert!(!arma_receive_reopened(&radio, &inaudible, "peer"));
        assert!(!arma_receive_reopened(&inaudible, &direct, "unlisted"));
    }

    #[test]
    fn room_audio_stays_subscribed_while_deafened_but_screen_audio_requires_a_view() {
        for enabled in [false, true] {
            for selected in [false, true] {
                for installed in [false, true] {
                    // Soundboard, music, and voice publish with the microphone source.
                    for name in ["microphone", "soundboard"] {
                        assert!(wants_remote_audio(
                            name,
                            TrackSource::Microphone,
                            enabled,
                            selected,
                            installed,
                        ));
                    }
                    assert_eq!(
                        wants_remote_audio(
                            "music",
                            TrackSource::Microphone,
                            enabled,
                            selected,
                            installed
                        ),
                        installed,
                    );
                    assert_eq!(
                        wants_remote_audio(
                            "music",
                            TrackSource::ScreenshareAudio,
                            enabled,
                            selected,
                            installed
                        ),
                        enabled && selected,
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn remote_audio_worker_follows_reattachment_under_the_same_sid() {
        let mut playback = Playback::default();
        let sid = TrackSid::try_from("TR_reused".to_owned()).unwrap();
        let other_sid = TrackSid::try_from("TR_other".to_owned()).unwrap();
        let reconcile = |playback: &mut Playback| {
            playback.reconcile_workers(
                HashMap::from([(sid.clone(), ()), (other_sid.clone(), ())]),
                |jobs, ()| jobs.spawn(std::future::pending()),
            );
        };
        reconcile(&mut playback);
        let old = playback.tracks[&sid].id();
        let other = playback.tracks[&other_sid].id();

        // The unsubscribe callback can run while the old track is still in the room snapshot.
        playback.audio_attachment_changed(sid.clone(), true);
        reconcile(&mut playback);
        assert!(!playback.tracks.contains_key(&sid));
        let cancelled = tokio::time::timeout(Duration::from_secs(2), playback.jobs.join_next())
            .await
            .expect("old worker was not cancelled")
            .unwrap()
            .unwrap_err();
        assert!(cancelled.is_cancelled());
        assert_eq!(cancelled.id(), old);

        playback.audio_attachment_changed(sid.clone(), false);
        reconcile(&mut playback);
        let replacement = playback.tracks[&sid].id();
        assert_ne!(replacement, old);
        reconcile(&mut playback);
        assert_eq!(playback.tracks[&sid].id(), replacement);

        // Both notifications can be queued without a scan ever seeing the SID absent.
        playback.audio_attachment_changed(sid.clone(), true);
        playback.audio_attachment_changed(sid.clone(), false);
        reconcile(&mut playback);
        let latest = playback.tracks[&sid].id();
        assert_ne!(latest, replacement);

        // A subscribed event alone also invalidates a worker started by an earlier scan.
        playback.audio_attachment_changed(sid.clone(), false);
        reconcile(&mut playback);
        assert_ne!(playback.tracks[&sid].id(), latest);
        assert_eq!(playback.tracks[&other_sid].id(), other);
        playback.stop().await;
    }

    #[tokio::test]
    async fn failed_remote_sink_does_not_stop_other_publications() {
        let mut playback = Playback::default();
        let departed = TrackSid::try_from("TR_departed".to_owned()).unwrap();
        playback.tracks.insert(
            departed.clone(),
            playback.jobs.spawn(async { Err(VoiceError::Playback) }),
        );
        let (finish, running) = oneshot::channel();
        let other = playback.jobs.spawn(async move {
            let _ = running.await;
            Ok(())
        });

        playback.reap().await;
        assert!(playback.tracks[&departed].is_finished());
        assert!(!other.is_finished());

        // Reconciliation drops the old publication and starts a fresh one.
        playback.tracks.remove(&departed);
        let returned = TrackSid::try_from("TR_returned".to_owned()).unwrap();
        playback
            .tracks
            .insert(returned.clone(), playback.jobs.spawn(async { Ok(()) }));
        playback.reap().await;
        assert!(playback.tracks[&returned].is_finished());
        assert!(!other.is_finished());
        finish.send(()).unwrap();
        playback.stop().await;
        assert!(playback.jobs.is_empty());
    }

    #[test]
    fn microphone_failure_keeps_room_listening_and_preserves_remote_speakers() {
        let mut state = VoiceSnapshot {
            channel_id: "room".into(),
            phase: VoicePhase::Connected,
            can_speak: true,
            muted: false,
            deafened: false,
            error: None,
            remote_participants: Default::default(),
            active_speakers: ["local".into(), "peer".into()].into(),
            can_publish_data: false,
            away_notes: Default::default(),
        };
        microphone_failed(&mut state, &mut None, &mut None, "local");
        assert_eq!(state.phase, VoicePhase::Connected);
        assert_eq!(state.error, Some(VoiceError::Capture));
        assert!(!state.can_speak);
        assert!(!state.deafened);
        assert!(state.effectively_muted());
        assert!(!state.is_speaking("local"));
        assert!(state.is_speaking("peer"));
        assert_eq!(
            apply_control(&mut state, super::super::Control::Mute(false)),
            Err(VoiceError::SpeakDenied)
        );
    }

    #[test]
    fn livekit_grant_must_allow_microphone_source() {
        let mut grant = ParticipantPermission::default();
        assert!(!grant_allows_microphone(Some(&grant)));
        grant.can_publish = true;
        assert!(grant_allows_microphone(Some(&grant)));
        grant.can_publish_sources.push(GrantSource::Camera as i32);
        assert!(!grant_allows_microphone(Some(&grant)));
        grant
            .can_publish_sources
            .push(GrantSource::Microphone as i32);
        assert!(grant_allows_microphone(Some(&grant)));
    }
}
