//! One audio call per authenticated shell, independent of text navigation.
mod arma;
mod away_note;
mod camera;
mod cues;
mod dock;
mod listening;
mod music;
pub(super) mod roster;
mod screens;
mod soundboard;
mod video;
mod window_open;

use crate::{runtime::spawn_core, session::Session};
use futures_util::{stream::FuturesUnordered, StreamExt};
use gpui_kit::*;
use std::{sync::Arc, time::Duration};
use stonks_core::{
    connection::ConnectionManager,
    http::HttpPolicy,
    voice::{
        arma as arma_core, screen::ScreenShareState, JoinSoundOptions, VoiceError,
        VoiceJoinRequest, VoiceListeningGains, VoicePhase, VoiceSession, VoiceSnapshot,
        SOUNDBOARD_CAPACITY,
    },
};
use tokio::sync::{mpsc, oneshot, watch};

const JOIN: u64 = (1 << 20) | (1 << 30) | (1 << 36); // ViewChannel, Connect, Listen
const SPEAK: u64 = 1 << 31;

#[derive(Default)]
pub struct Voice {
    call: Option<Call>,
    away_editor: Option<away_note::Editor>,
    away_reader: Option<away_note::Reader>,
    last_dock_diagnostic: Option<(bool, Option<VoicePhase>, Option<bool>)>,
    listening: listening::Listening,
    participant_volume: Option<roster::VolumePopover>,
    dock_overflow: Option<roster::Overflow>,
    error: Option<VoiceError>,
    suspended: bool,
    soundboard: Option<soundboard::Panel>,
    dock_position: Option<Point<Pixels>>,
    drag_offset: Point<Pixels>,
    viewer: Option<video::OpenViewer>,
    pending_viewer: Option<video::PendingViewer>,
    viewer_generation: u64,
    camera_setup_generation: u64,
}

struct Call {
    id: String,
    name: String,
    stop: Option<oneshot::Sender<()>>,
    controls: mpsc::Sender<Control>,
    sounds: mpsc::Sender<soundboard::Play>,
    snapshot: Option<VoiceSnapshot>,
    hidden: bool,
    screen: screens::ScreenUi,
    camera: camera::CameraUi,
    video: mpsc::UnboundedSender<video::View>,
    music: music::session::Music,
    arma: Option<arma_core::Controls>,
}

enum Control {
    Mute(bool),
    Deafen(bool),
    Away(Option<String>, oneshot::Sender<Result<(), VoiceError>>),
}

impl Voice {
    pub fn new(cx: &mut Context<Self>) -> Self {
        cx.on_release(|voice, cx| {
            voice.close_viewer(cx);
            if let Some(call) = &mut voice.call {
                call.music.close_detached(cx);
            }
        })
        .detach();
        Self {
            listening: listening::Listening::load(cx),
            ..Self::default()
        }
    }

    pub fn join(
        &mut self,
        id: &str,
        session: &Entity<Session>,
        policy: Arc<HttpPolicy>,
        cx: &mut Context<Self>,
    ) {
        if self.suspended || self.call.is_some() {
            return;
        }
        let session = session.read(cx);
        let Some(channel) = session.snapshot.as_ref().and_then(|snapshot| {
            snapshot
                .channels
                .iter()
                .find(|channel| channel.id == id && channel.is_voice())
        }) else {
            return;
        };
        let manager = session.authorization();
        if !session
            .server
            .as_ref()
            .is_some_and(|server| server.endpoints.livekit_enabled)
            || manager.require_channel_permission(id, JOIN).is_err()
        {
            self.error = Some(VoiceError::ConnectDenied);
            cx.notify();
            return;
        }
        stonks_core::voice::diagnostics::record(format_args!("call.join_requested"));
        let (music_jobs, music_inbox) = mpsc::channel(1);
        let (music_state, mut music_updates) =
            watch::channel(stonks_core::voice::MusicSnapshot::default());
        let (media_preview, media_frames) = video::viewer::FrameFeed::channel();
        let (stop, stopped) = oneshot::channel();
        let (controls, inbox) = mpsc::channel(1);
        let (sounds, plays) = mpsc::channel(SOUNDBOARD_CAPACITY);
        let (updates, mut snapshots) = watch::channel(None);
        let (share, sharing) = mpsc::channel(1);
        let (view, viewing) = mpsc::unbounded_channel();
        let (screen_state, mut screen_updates) = watch::channel(ScreenShareState::Idle);
        let (camera, camera_worker, mut camera_updates) = camera::channel();
        let preferences = cx.global::<crate::preferences::NativePreferences>().clone();
        let (arma_controls, arma_integration) = arma_core::Config::load(&preferences.path)
            .map(|config| {
                let (controls, integration) = arma_core::integration(config);
                (Some(controls), Some(integration))
            })
            .unwrap_or_default();
        let mut arma_updates = arma_controls
            .as_ref()
            .map(|controls| controls.status.clone());
        self.error = None;
        self.call = Some(Call {
            id: id.to_owned(),
            name: channel.name.clone().unwrap_or_else(|| id.to_owned()),
            stop: Some(stop),
            controls,
            sounds,
            snapshot: None,
            hidden: false,
            screen: screens::ScreenUi {
                state: ScreenShareState::Idle,
                sharing: share,
                setup: None,
            },
            camera,
            video: view,
            music: music::session::Music::new(music_jobs, media_frames),
            arma: arma_controls,
        });
        let id = id.to_owned();
        let worker = spawn_core(run(
            policy,
            manager,
            id,
            stopped,
            (
                inbox,
                plays,
                screens::ScreenWorker {
                    state: screen_state,
                    sharing,
                },
                camera_worker,
                viewing,
            ),
            updates,
            (music_inbox, music_state, media_preview),
            preferences,
            self.listening.gains.clone(),
            arma_integration,
        ));
        cx.spawn(async move |this, cx| {
            loop {
                tokio::select! {
                    biased;
                    changed = snapshots.changed() => if changed.is_err() { break },
                    changed = async {
                        match &mut arma_updates {
                            Some(updates) => updates.changed().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        if changed.is_err() {
                            arma_updates = None;
                        }
                        if this.update(cx, |_, cx| cx.notify()).is_err() { return; }
                        continue;
                    }
                    Ok(()) = music_updates.changed() => {
                        let playback = music_updates.borrow_and_update().clone();
                        if this.update(cx, |this, cx| {
                            if let Some(call) = &mut this.call { call.music.set_playback(playback, cx); }
                            cx.notify();
                        }).is_err() { return; }
                        continue;
                    }
                    Ok(()) = camera_updates.changed() => {
                        let state = *camera_updates.borrow_and_update();
                        if this.update(cx, |this, cx| {
                            if let Some(call) = &mut this.call { call.camera.state = state; }
                            cx.notify();
                        }).is_err() { return; }
                        continue;
                    }
                    Ok(()) = screen_updates.changed() => {
                        let screen = *screen_updates.borrow_and_update();
                        if this.update(cx, |this, cx| {
                            if let Some(call) = &mut this.call { call.screen.state = screen; }
                            cx.notify();
                        }).is_err() { return; }
                        continue;
                    }
                }
                let snapshot = snapshots.borrow_and_update().clone();
                if this
                    .update(cx, |this, cx| {
                        let connected = snapshot
                            .as_ref()
                            .is_some_and(|state| state.phase == VoicePhase::Connected);
                        if !connected {
                            this.cancel_pending_viewer(cx);
                            this.away_reader = None;
                            this.participant_volume = None;
                            this.dock_overflow = None;
                        }
                        if !snapshot
                            .as_ref()
                            .is_some_and(|s| s.muted && s.can_publish_data)
                        {
                            this.away_editor = None;
                        }
                        if snapshot.is_none() {
                            this.close_viewer(cx);
                        }
                        if let Some(call) = &mut this.call {
                            if !connected {
                                call.music.reset_card(cx);
                                call.screen.setup = None;
                                call.camera.clear_setup(cx);
                            }
                            if !call.hidden
                                && snapshot.as_ref().and_then(|s| s.error.as_ref())
                                    == Some(&VoiceError::Capture)
                                && call.snapshot.as_ref().and_then(|s| s.error.as_ref())
                                    != Some(&VoiceError::Capture)
                            {
                                this.error = Some(VoiceError::Capture);
                            }
                            call.snapshot = snapshot;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    return;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.close_viewer(cx);
                if let Some(call) = &mut this.call {
                    call.snapshot = None;
                    call.music.close_detached(cx);
                }
                cx.notify();
            });
            let result = worker.await;
            use stonks_core::voice::diagnostics;
            diagnostics::record(format_args!(
                "call.controller_exited outcome={}",
                result.as_ref().err().map_or("ok", diagnostics::error_kind)
            ));
            if let Err(error) = &result {
                eprintln!("voice call: controller ended ({error})");
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(mut call) = this.call.take() {
                    call.music.reset_card(cx);
                    call.camera.clear_setup(cx);
                    if !call.hidden {
                        this.error = result.err();
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn active(&self, id: &str) -> bool {
        self.call
            .as_ref()
            .is_some_and(|call| !call.hidden && call.id == id)
    }

    pub(super) fn roster_state(&self) -> Option<&VoiceSnapshot> {
        self.call
            .as_ref()
            .filter(|call| !call.hidden && call.stop.is_some())?
            .snapshot
            .as_ref()
    }

    pub fn can_join(&self, session: &Session, id: &str) -> bool {
        !self.suspended
            && self.call.is_none()
            && session
                .server
                .as_ref()
                .is_some_and(|server| server.endpoints.livekit_enabled)
            && session.can_channel_permission(id, JOIN)
    }

    pub fn set_suspended(&mut self, suspended: bool, cx: &mut Context<Self>) {
        self.suspended = suspended;
        if suspended {
            self.reset(cx);
        }
        cx.notify();
    }

    pub fn reset(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.soundboard = None;
        self.away_editor = None;
        self.away_reader = None;
        self.participant_volume = None;
        self.dock_overflow = None;
        self.close_viewer(cx);
        if let Some(call) = &mut self.call {
            stonks_core::voice::diagnostics::record(format_args!("call.reset_requested"));
            call.hidden = true;
            call.music.reset_card(cx);
            call.camera.clear_setup(cx);
            call.stop.take();
        }
        cx.notify();
    }

    fn leave(&mut self, cx: &mut Context<Self>) {
        self.away_editor = None;
        self.away_reader = None;
        self.participant_volume = None;
        self.dock_overflow = None;
        self.close_viewer(cx);
        if let Some(call) = &mut self.call {
            call.camera.clear_setup(cx);
            call.music.reset_card(cx);
            if let Some(stop) = call.stop.take() {
                stonks_core::voice::diagnostics::record(format_args!("call.leave_requested"));
                let _ = stop.send(());
            }
        }
        cx.notify();
    }
}

fn require_live(
    manager: &ConnectionManager,
    id: &str,
    speaking_grant: bool,
) -> Result<(), VoiceError> {
    manager
        .require_channel_permission(id, JOIN)
        .map_err(|_| VoiceError::ConnectDenied)?;
    if speaking_grant {
        manager
            .require_channel_permission(id, SPEAK)
            .map_err(|_| VoiceError::SpeakDenied)?;
    }
    Ok(())
}

async fn run(
    policy: Arc<HttpPolicy>,
    manager: Arc<ConnectionManager>,
    id: String,
    mut stop: oneshot::Receiver<()>,
    (mut controls, mut plays, screen, camera, video): (
        mpsc::Receiver<Control>,
        mpsc::Receiver<soundboard::Play>,
        screens::ScreenWorker,
        camera::Worker,
        mpsc::UnboundedReceiver<video::View>,
    ),
    updates: watch::Sender<Option<VoiceSnapshot>>,
    (music_jobs, music_updates, media_preview): (
        mpsc::Receiver<music::session::Job>,
        watch::Sender<stonks_core::voice::MusicSnapshot>,
        video::viewer::FrameFeed,
    ),
    preferences: crate::preferences::NativePreferences,
    listening_gains: VoiceListeningGains,
    arma: Option<arma_core::Integration>,
) -> Result<(), VoiceError> {
    require_live(&manager, &id, false)?;
    let can_speak = manager.require_channel_permission(&id, SPEAK).is_ok();
    let request = VoiceJoinRequest {
        channel_id: id.clone(),
        can_connect: true,
        can_speak,
        audio: preferences.saved.voice_audio(),
    };
    // Check the manager directly: gateway permission state can change before GPUI renders.
    let mut permission_tick = tokio::time::interval(Duration::from_millis(200));
    permission_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let store = soundboard::store(&preferences.path);
    let mut room = {
        let join_sound = store.clone().map(|store| JoinSoundOptions {
            store,
            // This controller only initiates fresh joins, not Tauri-style rejoins.
            suppress_join_sound: false,
        });
        let join = VoiceSession::join_with_arma(policy, request, join_sound, listening_gains, arma);
        tokio::pin!(join);
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => return Ok(()),
                _ = permission_tick.tick() => require_live(&manager, &id, can_speak)?,
                result = &mut join => break result?,
            }
        }
    };
    let mut presence = room.take_presence();
    let mut state = room.subscribe();
    let control_cues = cues::control_player(preferences.path.clone());
    let cues = cues::player(preferences.path);
    let mut established = false;
    let mut explicit_leave = false;
    let mut has_away_note = false;
    let result = async {
        let mut playing = FuturesUnordered::new();
        let screens = screens::run(&room, screen, &cues);
        let camera = camera::run(&room, camera);
        let video = video::run(&room, video);
        let music = music::session::run(&room, music_jobs, music_updates, media_preview);
        // Feature workers borrow the room but do not own its lifetime. In particular,
        // a side stream may close before the core publishes the terminal snapshot.
        let auxiliaries = async {
            tokio::join!(screens, camera, video, music);
            std::future::pending::<()>().await;
        };
        tokio::pin!(auxiliaries);
        loop {
            let current = state.borrow_and_update().clone();
            if current.phase == VoicePhase::Disconnected {
                return Err(current.error.unwrap_or(VoiceError::Disconnected));
            }
            require_live(&manager, &id, can_speak)?;
            if has_away_note && !current.muted && current.can_publish_data
                && room.set_away_note(None).await.is_ok()
            {
                has_away_note = false;
                continue;
            }
            let connected = matches!(current.phase, VoicePhase::Connected | VoicePhase::Reconnecting);
            if updates.send(Some(current)).is_err() {
                return Ok(());
            }
            if connected && !established {
                established = true;
                let _ = cues.try_send(cues::Cue::Join);
            }
            loop {
                tokio::select! {
                    biased;
                    stopped = &mut stop => {
                        explicit_leave = stopped.is_ok();
                        return Ok(());
                    }
                    changed = state.changed() => {
                        changed.map_err(|_| VoiceError::Disconnected)?;
                        break;
                    }
                    _ = permission_tick.tick() => require_live(&manager, &id, can_speak)?,
                    _ = &mut auxiliaries => unreachable!("auxiliary workers cannot end the call"),
                    event = async {
                        match &mut presence {
                            Some(events) => events.recv().await,
                            None => std::future::pending().await,
                        }
                    } => match event {
                        Some(event) if room.snapshot().phase == VoicePhase::Connected => {
                            let _ = cues.try_send(event.into());
                        }
                        Some(_) => {},
                        None => presence = None,
                    },
                    _ = playing.next(), if !playing.is_empty() => {},
                    Some(play) = plays.recv() => {
                        require_live(&manager, &id, can_speak)?;
                        if playing.len() < SOUNDBOARD_CAPACITY {
                            playing.push(play.run(&room, store.as_ref()));
                        } else {
                            play.reject_busy();
                        }
                    }
                    command = controls.recv() => {
                        require_live(&manager, &id, can_speak)?;
                        let Some(command) = command else { return Ok(()) };
                        let before = room.snapshot();
                        let result = tokio::select! {
                            biased;
                            stopped = &mut stop => {
                                explicit_leave = stopped.is_ok();
                                return Ok(());
                            }
                            result = async {
                                match &command {
                                    Control::Mute(muted) => room.set_muted(*muted).await,
                                    Control::Deafen(deafened) => room.set_deafened(*deafened).await,
                                    Control::Away(note, _) => {
                                        if !before.can_publish_data || !before.muted || before.phase != VoicePhase::Connected {
                                            return Err(VoiceError::AwayNotePublish);
                                        }
                                        room.set_away_note(note.clone()).await
                                    }
                                }
                            } => result,
                        };
                        if let Control::Away(note, reply) = command {
                            if result.is_ok() {
                                has_away_note = note.is_some();
                            }
                            let _ = reply.send(result.map(|_| ()));
                            continue;
                        }
                        // LiveKit can revoke publish independently of Stoat. Its snapshot
                        // disables unmute; a click racing that update is harmless.
                        match result {
                            Ok(after) => {
                                if let Some(cue) = cues::Cue::acknowledged(command, &before, &after) {
                                    let _ = control_cues.send(Some(cue));
                                }
                            }
                            // A command can lose its reply during core shutdown. Let
                            // the room's state stream report the terminal cause.
                            Err(VoiceError::SpeakDenied | VoiceError::Disconnected) => {},
                            Err(error) => return Err(error),
                        }
                    }
                }
            }
        }
    }
    .await;
    stonks_core::voice::diagnostics::record(format_args!(
        "call.snapshot_cleared explicit_leave={explicit_leave} established={established} outcome={}",
        result.as_ref().err().map_or("ok", stonks_core::voice::diagnostics::error_kind),
    ));
    // Clear the visible state before awaiting room and audio teardown.
    let _ = updates.send(None);
    drop(control_cues);
    if explicit_leave && established {
        let _ = cues.try_send(cues::Cue::Leave);
    }
    // Core has no setter for a changed Speak grant. Close instead of retaining
    // a stale publishing grant; the user can rejoin in listen-only mode.
    if has_away_note && room.snapshot().can_publish_data {
        let _ = room.set_away_note(None).await;
    }
    result.and(room.leave().await)
}

#[cfg(test)]
mod tests {
    use super::{require_live, ConnectionManager, VoiceError};

    #[test]
    fn voice_access_fails_closed_without_gateway_permissions() {
        let manager = ConnectionManager::default();
        assert_eq!(
            require_live(&manager, "channel", false),
            Err(VoiceError::ConnectDenied)
        );
        assert_eq!(
            require_live(&manager, "channel", true),
            Err(VoiceError::ConnectDenied)
        );
    }
}
