//! Bridge the call worker's authoritative state and operations to the native card.
use super::super::{
    video::{to_bgra, viewer::FrameFeed},
    window_open::{close_window, PendingWindow},
};
use super::{
    player_window, MusicActions, MusicCard, MusicCommand, MusicQueueItem, MusicSeek, MusicSnapshot,
};
use crate::{
    features::{settings::modules, voice::Voice},
    shared::images::Images,
};
use gpui_kit::*;
use std::{
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use stonks_core::{
    connection::AppSnapshot,
    voice::{MediaMode, MusicSnapshot as Playback, VoicePhase, VoiceSession},
};
use stonks_ui::{i18n::t, Theme};
use tokio::sync::{mpsc, oneshot, watch};

pub(in crate::features::voice) enum Operation {
    Add(MediaMode, String),
    Control(MusicCommand),
    Seek(MusicSeek),
}

pub(in crate::features::voice) struct Job {
    operation: Operation,
    result: oneshot::Sender<Result<(), String>>,
}

type ResultReceiver = oneshot::Receiver<Result<(), String>>;

pub(in crate::features::voice) struct Music {
    pub id: u64,
    pub jobs: mpsc::Sender<Job>,
    pub playback: Playback,
    busy: bool,
    request_error: Option<String>,
    control_error: Option<String>,
    card: Option<(Entity<MusicCard>, Subscription)>,
    frames: watch::Receiver<Option<Arc<RenderImage>>>,
    detached: Option<Detached>,
    pending_detached: Option<(u64, PendingWindow)>,
}

struct Detached {
    id: u64,
    window: AnyWindowHandle,
    card: Entity<MusicCard>,
}

impl Music {
    pub fn new(jobs: mpsc::Sender<Job>, frames: watch::Receiver<Option<Arc<RenderImage>>>) -> Self {
        Self {
            id: next_call(),
            jobs,
            playback: Playback::default(),
            busy: false,
            request_error: None,
            control_error: None,
            card: None,
            frames,
            detached: None,
            pending_detached: None,
        }
    }

    pub fn set_playback(&mut self, playback: Playback, cx: &mut App) {
        self.playback = playback;
        if self.can_detach() {
            self.sync_detached(cx);
        } else {
            self.close_detached(cx);
        }
    }

    fn can_detach(&self) -> bool {
        self.playback.active && self.playback.mode == MediaMode::Video
    }

    fn snapshot(
        &self,
        requester_name: Option<String>,
        artwork: Option<Arc<RenderImage>>,
        queue: Vec<MusicQueueItem>,
    ) -> MusicSnapshot {
        let playback = &self.playback;
        MusicSnapshot {
            mode: playback.mode,
            active: playback.active,
            loading: playback.loading,
            paused: playback.paused,
            seeking: playback.seeking,
            busy: self.busy,
            error: self
                .control_error
                .clone()
                .or_else(|| (!playback.error.is_empty()).then(|| playback.error.clone())),
            request_error: self.request_error.clone(),
            current_id: playback.current_item_id.clone(),
            revision: playback.revision,
            playback_epoch: playback.playback_epoch,
            title: playback.title.clone(),
            artist: playback.artist.clone(),
            requester_name,
            artwork,
            queue,
            elapsed_seconds: seconds(playback.elapsed_seconds),
            duration_seconds: playback.duration_seconds.map(seconds),
        }
    }

    fn sync_detached(&self, cx: &mut App) {
        let Some(detached) = &self.detached else {
            return;
        };
        let next = self.detached_snapshot(&detached.card.read(cx).snapshot);
        let _ = detached.window.update(cx, |_, window, cx| {
            detached
                .card
                .update(cx, |card, cx| card.set_snapshot(next, window, cx));
        });
    }

    fn detached_snapshot(&self, previous: &MusicSnapshot) -> MusicSnapshot {
        let same_item = previous.current_id == self.playback.current_item_id;
        let queue = self
            .playback
            .queue
            .iter()
            .map(|item| {
                let previous = previous
                    .queue
                    .iter()
                    .find(|previous| previous.id == item.id);
                MusicQueueItem {
                    id: item.id.clone(),
                    title: item.title.clone(),
                    source_url: item.source_url.clone(),
                    requester_name: previous.and_then(|item| item.requester_name.clone()),
                    artwork: previous.and_then(|item| item.artwork.clone()),
                }
            })
            .collect();
        self.snapshot(
            same_item.then(|| previous.requester_name.clone()).flatten(),
            same_item.then(|| previous.artwork.clone()).flatten(),
            queue,
        )
    }

    pub(in crate::features::voice) fn close_detached(&mut self, cx: &mut App) {
        if let Some((_, pending)) = self.pending_detached.take() {
            pending.cancel(|handle| close_window(handle, cx));
        }
        if let Some(detached) = self.detached.take() {
            close_window(detached.window, cx);
        }
    }

    pub fn reset_card(&mut self, cx: &mut App) {
        self.close_detached(cx);
        self.id = next_call();
        self.busy = false;
        self.card = None;
        self.request_error = None;
        self.control_error = None;
    }
}

impl Voice {
    pub(crate) fn music_call_is_current(&self, id: u64) -> bool {
        self.call.as_ref().is_some_and(|call| call.music.id == id)
            && self
                .roster_state()
                .is_some_and(|state| state.phase == VoicePhase::Connected)
    }

    fn music_action_is_current(&self, id: u64, detached_id: Option<u64>) -> bool {
        self.music_call_is_current(id)
            && detached_id.is_none_or(|detached_id| {
                self.call.as_ref().is_some_and(|call| {
                    call.music
                        .detached
                        .as_ref()
                        .is_some_and(|view| view.id == detached_id)
                })
            })
    }

    pub(crate) fn request_media(
        &mut self,
        mode: MediaMode,
        url: String,
        cx: &mut Context<Self>,
    ) -> Result<(u64, ResultReceiver), String> {
        if !modules::playback_available(cx) {
            return Err(t("messages.sharedMediaRequiresModule"));
        }
        let id = self
            .call
            .as_ref()
            .map(|call| call.music.id)
            .ok_or_else(unavailable)?;
        self.start_music(id, Operation::Add(mode, url), cx)
            .map(|result| (id, result))
    }

    fn start_music(
        &mut self,
        id: u64,
        operation: Operation,
        cx: &mut Context<Self>,
    ) -> Result<ResultReceiver, String> {
        if self.arma_suppresses_music() {
            return Err(t("voice.arma.musicUnavailable"));
        }
        if !modules::playback_available(cx) {
            return Err(t("messages.sharedMediaRequiresModule"));
        }
        if !self.music_call_is_current(id) {
            return Err(unavailable());
        }
        let music = &mut self.call.as_mut().unwrap().music;
        if music.busy {
            return Err(t("messages.musicQueueBusy"));
        }
        let added = match &operation {
            Operation::Add(_, url) => Some(url.clone()),
            _ => None,
        };
        let (result, done) = oneshot::channel();
        music
            .jobs
            .try_send(Job { operation, result })
            .map_err(|_| unavailable())?;
        music.busy = true;
        music.request_error = None;
        music.control_error = None;
        music.sync_detached(cx);
        cx.notify();
        let (answer, receiver) = oneshot::channel();
        cx.spawn(async move |this, cx| {
            let result = done.await.unwrap_or_else(|_| Err(unavailable()));
            let _ = this.update(cx, |this, cx| {
                let current = this.music_call_is_current(id);
                if let Some(call) = this.call.as_mut().filter(|call| call.music.id == id) {
                    let music = &mut call.music;
                    music.busy = false;
                    if current {
                        match (&added, &result) {
                            (Some(_), Err(error)) => music.request_error = Some(error.clone()),
                            (None, Err(error)) => music.control_error = Some(error.clone()),
                            _ => {}
                        }
                    }
                    music.sync_detached(cx);
                    cx.notify();
                }
            });
            let _ = answer.send(result);
        })
        .detach();
        Ok(receiver)
    }

    pub(in crate::features::voice) fn music_card(
        &mut self,
        users: Option<&AppSnapshot>,
        images: &Entity<Images>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<MusicCard>> {
        const EDGE: u32 = 128;
        if self.arma_suppresses_music() || !modules::playback_available(cx) {
            if let Some(call) = &mut self.call {
                call.music.close_detached(cx);
                call.music.card = None;
            }
            images.update(cx, |images, _| images.set_sources("voice-music", []));
            return None;
        }
        if !self
            .roster_state()
            .is_some_and(|state| state.phase == VoicePhase::Connected)
        {
            images.update(cx, |images, _| images.set_sources("voice-music", []));
            return None;
        }
        let call_id = self.call.as_ref()?.music.id;
        let create_card = self.call.as_ref()?.music.card.is_none();
        if create_card {
            let actions = self.media_actions(call_id, None, cx);
            let gain = self.listening.gains.music_listening_gain();
            let video = self.call.as_ref()?.music.frames.clone();
            let card = cx.new(|cx| MusicCard::new(gain, actions, window, cx));
            let preview = cx.new(|cx| super::preview::Preview::new(video, window, cx));
            card.update(cx, |card, _| card.video_preview = Some(preview));
            let subscription = cx.observe(&card, |_, _, cx| cx.notify());
            self.call.as_mut()?.music.card = Some((card, subscription));
        }
        let call = self.call.as_mut()?;
        let server = users.and_then(|users| {
            users
                .channels
                .iter()
                .find(|channel| channel.id == call.id)?
                .server
                .as_deref()
        });
        let music = &mut call.music;
        let card = music.card.as_ref()?.0.clone();
        let playback = &music.playback;
        let requester = |id: Option<&str>| {
            let (users, id) = (users?, id?);
            server
                .and_then(|server| {
                    users
                        .members
                        .iter()
                        .find(|member| member.id.server == server && member.id.user == id)
                        .and_then(|member| member.nickname.clone())
                })
                .or_else(|| {
                    std::iter::once(&users.current_user)
                        .chain(&users.users)
                        .find(|user| user.id == id)
                        .map(|user| {
                            user.display_name
                                .clone()
                                .unwrap_or_else(|| user.username.clone())
                        })
                })
                .or_else(|| Some(id.to_owned()))
        };
        let (artwork, queue) = images.update(cx, |images, cx| {
            images.set_sources(
                "voice-music",
                playback
                    .artwork_url
                    .iter()
                    .chain(
                        playback
                            .queue
                            .iter()
                            .filter_map(|item| item.artwork_url.as_ref()),
                    )
                    .map(|url| (url.clone(), EDGE)),
            );
            let artwork = images.get(playback.artwork_url.as_deref(), EDGE, cx);
            let queue = playback
                .queue
                .iter()
                .map(|item| MusicQueueItem {
                    id: item.id.clone(),
                    title: item.title.clone(),
                    source_url: item.source_url.clone(),
                    requester_name: requester(item.requested_by.as_deref()),
                    artwork: images.get(item.artwork_url.as_deref(), EDGE, cx),
                })
                .collect();
            (artwork, queue)
        });
        let next = music.snapshot(requester(playback.requested_by.as_deref()), artwork, queue);
        card.update(cx, |card, cx| card.set_snapshot(next.clone(), window, cx));
        if let Some(detached) = &music.detached {
            let detached_card = detached.card.clone();
            let _ = detached.window.update(cx, |_, window, cx| {
                detached_card.update(cx, |card, cx| card.set_snapshot(next, window, cx));
            });
        }
        Some(card)
    }

    fn media_actions(&self, id: u64, detached_id: Option<u64>, cx: &Context<Self>) -> MusicActions {
        let weak = cx.weak_entity();
        let control = action(weak.clone(), id, detached_id, Operation::Control);
        let seek = action(weak.clone(), id, detached_id, Operation::Seek);
        let gain_voice = weak.clone();
        let volume = Rc::new(move |gain, _: &mut Window, cx: &mut App| {
            let _ = gain_voice.update(cx, |voice, cx| {
                if voice.music_action_is_current(id, detached_id) {
                    voice.set_music_gain(gain, cx);
                }
            });
        });
        let request_voice = weak.clone();
        let request = Rc::new(
            move |(mode, url): (MediaMode, String), window: &mut Window, cx: &mut App| {
                window.defer(cx, {
                    let weak = request_voice.clone();
                    move |window, cx| {
                        let _ = weak.update(cx, |voice, cx| {
                            if !voice.music_action_is_current(id, detached_id) {
                                return;
                            }
                            let Ok(result) =
                                voice.start_music(id, Operation::Add(mode, url.clone()), cx)
                            else {
                                return;
                            };
                            cx.spawn_in(window, async move |this, cx| {
                                if !matches!(result.await, Ok(Ok(()))) {
                                    return;
                                }
                                let _ = this.update_in(cx, |this, window, cx| {
                                    if !this.music_action_is_current(id, detached_id) {
                                        return;
                                    }
                                    let Some(music) = this.call.as_ref().map(|call| &call.music)
                                    else {
                                        return;
                                    };
                                    let card = if detached_id.is_none() {
                                        music.card.as_ref().map(|(card, _)| card)
                                    } else {
                                        music
                                            .detached
                                            .as_ref()
                                            .filter(|detached| {
                                                detached.window == window.window_handle()
                                            })
                                            .map(|detached| &detached.card)
                                    };
                                    if let Some(card) = card {
                                        card.update(cx, |card, cx| {
                                            card.request_succeeded(&url, window, cx)
                                        });
                                    }
                                });
                            })
                            .detach();
                        });
                    }
                });
            },
        );
        let detach: Option<super::Handler<()>> = detached_id.is_none().then(|| {
            Rc::new(move |(), window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |voice, cx| voice.detach_media(id, window, cx));
            }) as super::Handler<()>
        });
        MusicActions {
            control: Some(control),
            seek: Some(seek),
            volume: Some(volume),
            request: Some(request),
            detach,
        }
    }

    fn detach_media(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.music_call_is_current(id) || !modules::playback_available(cx) {
            return;
        }
        let music = &mut self.call.as_mut().unwrap().music;
        if !music.can_detach() || music.card.is_none() || music.pending_detached.is_some() {
            return;
        }
        if let Some(detached) = &music.detached {
            if detached
                .window
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
            {
                return;
            }
            music.detached = None;
        }
        let detached_id = next_call();
        let frames = music.frames.clone();
        let actions = self.media_actions(id, Some(detached_id), cx);
        let gain = self.listening.gains.music_listening_gain();
        let weak = cx.weak_entity();
        let closing_voice = weak.clone();
        let display = window.display(cx).map(|display| display.id());
        let pending = player_window::open(
            display,
            frames,
            gain,
            actions,
            move |cx| {
                let _ = closing_voice.update(cx, |voice, cx| {
                    if let Some(call) = voice.call.as_mut().filter(|call| call.music.id == id) {
                        let music = &mut call.music;
                        if music
                            .detached
                            .as_ref()
                            .is_some_and(|view| view.id == detached_id)
                        {
                            music.detached = None;
                            cx.notify();
                        }
                    }
                });
            },
            move |result, cx| {
                weak.update(cx, |voice, cx| {
                    voice.finish_detach(id, detached_id, result, cx)
                })
                .unwrap_or(false)
            },
            cx,
        );
        self.call.as_mut().unwrap().music.pending_detached = Some((detached_id, pending));
    }

    fn finish_detach(
        &mut self,
        id: u64,
        detached_id: u64,
        result: gpui_kit::Result<(AnyWindowHandle, Entity<MusicCard>)>,
        cx: &mut Context<Self>,
    ) -> bool {
        let current = self.music_call_is_current(id) && modules::playback_available(cx);
        let Some(call) = self.call.as_mut().filter(|call| call.music.id == id) else {
            return false;
        };
        let music = &mut call.music;
        if !music
            .pending_detached
            .as_ref()
            .is_some_and(|(pending_id, _)| *pending_id == detached_id)
        {
            return false;
        }
        music.pending_detached = None;
        if !current || !music.can_detach() {
            return false;
        }
        let Some((inline, _)) = &music.card else {
            return false;
        };
        let (handle, card) = match result {
            Ok(opened) => opened,
            Err(error) => {
                eprintln!("voice music player: {error}");
                music.control_error = Some(t("voice.videoWindowFailed"));
                cx.notify();
                return false;
            }
        };
        let initial = music.detached_snapshot(&inline.read(cx).snapshot);
        if handle
            .update(cx, |_, window, cx| {
                card.update(cx, |card, cx| card.set_snapshot(initial, window, cx));
            })
            .is_err()
        {
            return false;
        }
        music.detached = Some(Detached {
            id: detached_id,
            window: handle,
            card,
        });
        cx.notify();
        true
    }

    pub(crate) fn music_playlist(&self, theme: Theme, cx: &App) -> Option<AnyElement> {
        let call = self.call.as_ref()?;
        if !self.music_call_is_current(call.music.id) {
            return None;
        }
        let (card, _) = call.music.card.as_ref()?;
        card.read(cx).render_playlist(card, theme, cx)
    }

    pub(crate) fn dismiss_music_playlist(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((card, _)) = self.call.as_ref().and_then(|call| call.music.card.as_ref()) {
            card.update(cx, |card, cx| card.close_playlist(window, cx));
        }
    }

    pub(crate) fn music_playlist_open(&self, cx: &App) -> bool {
        self.call
            .as_ref()
            .filter(|call| self.music_call_is_current(call.music.id))
            .and_then(|call| call.music.card.as_ref())
            .is_some_and(|(card, _)| card.read(cx).playlist_open)
    }
}

fn next_call() -> u64 {
    static NEXT_CALL: AtomicU64 = AtomicU64::new(0);
    NEXT_CALL.fetch_add(1, Ordering::Relaxed)
}

fn unavailable() -> String {
    t("messages.musicQueueUnavailable")
}
fn seconds(value: u64) -> u32 {
    value.min(u64::from(u32::MAX)) as u32
}

fn action<T: 'static>(
    weak: WeakEntity<Voice>,
    id: u64,
    detached_id: Option<u64>,
    operation: fn(T) -> Operation,
) -> Rc<dyn Fn(T, &mut Window, &mut App)> {
    Rc::new(move |value, _, cx| {
        let weak = weak.clone();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |voice, cx| {
                if voice.music_action_is_current(id, detached_id) {
                    let _ = voice.start_music(id, operation(value), cx);
                }
            });
        });
    })
}

pub(in crate::features::voice) async fn run(
    room: &VoiceSession,
    mut jobs: mpsc::Receiver<Job>,
    updates: watch::Sender<Playback>,
    preview: FrameFeed,
) {
    let mut playback = room.subscribe_music();
    let publish = async {
        loop {
            updates.send_replace(playback.borrow_and_update().clone());
            if playback.changed().await.is_err() {
                break;
            }
        }
    };
    let operate = async {
        while let Some(job) = jobs.recv().await {
            let result = if room.snapshot().phase == VoicePhase::Connected {
                execute(room, job.operation).await
            } else {
                Err(unavailable())
            };
            let _ = job.result.send(result);
        }
    };
    let video = async {
        let mut frames = room.subscribe_playback_frames();
        loop {
            let frame = frames.borrow_and_update().clone();
            if let Some((width, height, bgra)) = frame.as_deref().and_then(to_bgra) {
                let _ = preview.push_bgra(width, height, bgra);
            } else {
                preview.clear();
            }
            if frames.changed().await.is_err() {
                break;
            }
        }
    };
    tokio::select! { _ = publish => {}, _ = operate => {}, _ = video => {} }
    preview.clear();
}

async fn execute(room: &VoiceSession, operation: Operation) -> Result<(), String> {
    match operation {
        Operation::Add(MediaMode::Music, url) => room.request_music(url).await,
        Operation::Add(MediaMode::Video, url) => room.request_video(url).await,
        Operation::Control(command) => {
            let (action, id) = match command {
                MusicCommand::Pause => ("pause", None),
                MusicCommand::Resume => ("resume", None),
                MusicCommand::Skip => ("skip", None),
                MusicCommand::Stop => ("stop", None),
                MusicCommand::Remove(id) => ("remove", Some(id)),
            };
            room.control_music(action, id, None, None, None, None).await
        }
        Operation::Seek(seek) => {
            static NEXT_SEEK: AtomicU64 = AtomicU64::new(0);
            let nonce = format!(
                "gpui-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos(),
                NEXT_SEEK.fetch_add(1, Ordering::Relaxed)
            );
            room.control_music(
                "seek",
                Some(seek.item_id),
                Some(seek.seconds.into()),
                Some(seek.revision),
                Some(seek.playback_epoch),
                Some(nonce),
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Music, MusicSnapshot};
    use stonks_core::voice::MediaMode;
    use tokio::sync::{mpsc, watch};

    #[test]
    fn detach_uses_current_playback_even_if_inline_snapshot_is_older() {
        let mut music = Music::new(mpsc::channel(1).0, watch::channel(None).1);
        let inline = MusicSnapshot {
            current_id: Some("previous".into()),
            requester_name: Some("previous requester".into()),
            ..MusicSnapshot::default()
        };
        music.playback.active = true;
        music.playback.mode = MediaMode::Video;
        music.playback.current_item_id = Some("now playing".into());
        music.playback.title = "New video".into();
        music.playback.elapsed_seconds = 17;
        let initial = music.detached_snapshot(&inline);
        assert!(initial.active);
        assert_eq!(initial.current_id.as_deref(), Some("now playing"));
        assert_eq!(initial.title, "New video");
        assert_eq!(initial.elapsed_seconds, 17);
        assert_eq!(initial.requester_name, None);
    }
}
