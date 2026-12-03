use super::{
    host::MusicCommand,
    protocol::{MediaMode, MusicQueueItem, MusicSnapshot},
    queue::{AddRejection, BatchInsert, BatchInsertError, ModeConflict},
    resolver::ResolvedMedia,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{atomic::AtomicU8, Arc},
};
use tokio::{
    sync::{mpsc, Mutex},
    task::JoinHandle,
};

const RECENTLY_CLOSED_SESSIONS: usize = 16;

pub(super) struct ClosedSession {
    session_id: String,
    host_id: Option<String>,
    revision: u64,
}

pub(in crate::voice) struct MusicRuntime {
    pub(super) updates: tokio::sync::watch::Sender<MusicSnapshot>,
    pub(super) publisher_gate: Arc<Mutex<()>>,
    pub(super) provisional_host: bool,
    pub(super) reconnect_host: Option<MusicSnapshot>,
    pub(super) closed_sessions: VecDeque<ClosedSession>,
    pub(super) publisher: Option<(livekit::prelude::TrackSid, JoinHandle<()>)>,
    pub(super) output_volume: u8,
    pub(super) voice: Option<tokio::sync::watch::Receiver<super::VoiceSnapshot>>,
    pub(in crate::voice) snapshot: MusicSnapshot,
    pub(in crate::voice) commands: Option<mpsc::UnboundedSender<MusicCommand>>,
    pub(in crate::voice) generation: u64,
    pub(in crate::voice) local_gain: Arc<AtomicU8>,
    pub(super) owned_items: HashMap<String, MusicQueueItem>,
    pub(super) owned_sources: HashMap<String, (String, bool)>,
    pub(super) prepared_media: HashMap<String, ResolvedMedia>,
    pub(super) host_task: Option<JoinHandle<()>>,
    pub(super) resolver_tasks: HashMap<String, JoinHandle<()>>,
    pub(super) resolver_generations: HashMap<String, u64>,
    pub(super) next_resolver_generation: u64,
    pub(super) import_generation: u64,
    pub(super) pending_additions:
        HashMap<String, tokio::sync::oneshot::Sender<Result<(), AddRejection>>>,
    pub(super) pending_imports:
        HashMap<String, tokio::sync::oneshot::Sender<Result<BatchInsert, BatchInsertError>>>,
    pub(super) pending_seeks: HashMap<String, tokio::sync::oneshot::Sender<bool>>,
    pub(super) pcm_sender: Option<mpsc::Sender<super::publisher::MusicPcmCommand>>,
    pub(super) output_device: Option<String>,
}

impl Default for MusicRuntime {
    fn default() -> Self {
        Self {
            updates: tokio::sync::watch::channel(MusicSnapshot::default()).0,
            publisher_gate: Arc::default(),
            provisional_host: false,
            reconnect_host: None,
            closed_sessions: VecDeque::new(),
            publisher: None,
            voice: None,
            output_volume: 100,
            snapshot: MusicSnapshot::default(),
            commands: None,
            generation: 0,
            local_gain: Arc::new(AtomicU8::new(100)),
            owned_items: HashMap::new(),
            owned_sources: HashMap::new(),
            prepared_media: HashMap::new(),
            host_task: None,
            resolver_tasks: HashMap::new(),
            resolver_generations: HashMap::new(),
            next_resolver_generation: 0,
            import_generation: 0,
            pending_additions: HashMap::new(),
            pending_imports: HashMap::new(),
            pending_seeks: HashMap::new(),
            pcm_sender: None,
            output_device: None,
        }
    }
}

impl MusicRuntime {
    pub(super) fn check_mode(&self, requested: MediaMode) -> Result<(), ModeConflict> {
        let state = &self.snapshot;
        if (state.active
            || state.paused
            || state.loading
            || state.current_item_id.is_some()
            || !state.queue.is_empty())
            && state.mode != requested
        {
            return Err(ModeConflict(state.mode));
        }
        Ok(())
    }

    pub(super) fn discard_item(&mut self, item_id: &str) {
        self.owned_items.remove(item_id);
        self.owned_sources.remove(item_id);
        self.prepared_media.remove(item_id);
        self.resolver_generations.remove(item_id);
        self.pending_additions.remove(item_id);
        if let Some(task) = self.resolver_tasks.remove(item_id) {
            task.abort();
        }
    }

    pub(super) fn is_stale_closed_session(&self, state: &MusicSnapshot) -> bool {
        // The current session has its own revision and reconnect rules. Retain
        // recent stop fences after it changes, so an older ID can't win again.
        state.active
            && state.session_id != self.snapshot.session_id
            && self.closed_sessions.iter().any(|closed| {
                closed.session_id == state.session_id
                    && (closed.host_id == state.host_id || closed.revision >= state.revision)
            })
    }

    pub(super) fn set_snapshot(&mut self, state: MusicSnapshot) {
        if !state.active && !state.session_id.is_empty() {
            self.closed_sessions
                .retain(|closed| closed.session_id != state.session_id);
            self.closed_sessions.push_back(ClosedSession {
                session_id: state.session_id.clone(),
                host_id: state.host_id.clone(),
                revision: state.revision,
            });
            if self.closed_sessions.len() > RECENTLY_CLOSED_SESSIONS {
                self.closed_sessions.pop_front();
            }
        }
        self.provisional_host = false;
        if !state.active
            || self.reconnect_host.as_ref().is_some_and(|before| {
                before.session_id != state.session_id || before.host_id != state.host_id
            })
        {
            self.reconnect_host = None;
        }
        self.snapshot = state;
        self.notify();
    }

    pub(super) fn notify(&self) {
        self.updates.send_replace(self.snapshot.clone());
    }

    pub(in crate::voice) fn stop_tasks(&mut self) {
        self.generation = self.generation.saturating_add(1);
        if let Some(task) = self.host_task.take() {
            task.abort();
        }
        for (_, task) in self.resolver_tasks.drain() {
            task.abort();
        }
        self.resolver_generations.clear();
        self.pending_additions.clear();
        self.pending_imports.clear();
        self.pending_seeks.clear();
        self.commands = None;
    }
}

pub(super) async fn discard_requested_item(runtime: &Arc<Mutex<MusicRuntime>>, item_id: &str) {
    runtime.lock().await.discard_item(item_id);
}

pub(super) fn import_observation_is_current(
    runtime: &MusicRuntime,
    import_generation: u64,
    host_generation: u64,
    session_id: &str,
    revision: u64,
) -> bool {
    runtime.import_generation == import_generation
        && runtime.generation == host_generation
        && runtime.snapshot.session_id == session_id
        && runtime.snapshot.revision == revision
}

pub(super) fn resolver_generation_is_current(
    runtime: &MusicRuntime,
    item_id: &str,
    resolver_generation: u64,
    host_generation: u64,
) -> bool {
    runtime.generation == host_generation
        && runtime.resolver_generations.get(item_id) == Some(&resolver_generation)
        && runtime.owned_sources.contains_key(item_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::music::queue::queue_item;

    #[test]
    fn shared_queue_keeps_its_mode_while_loading_playing_paused_or_pending() {
        for (mode, other) in [
            (MediaMode::Music, MediaMode::Video),
            (MediaMode::Video, MediaMode::Music),
        ] {
            let queued = queue_item(
                "https://example.com/next".into(),
                "alice".into(),
                false,
                mode,
            );
            let mut runtime = MusicRuntime::default();
            for state in [
                MusicSnapshot {
                    active: true,
                    loading: true,
                    mode,
                    ..Default::default()
                },
                MusicSnapshot {
                    active: true,
                    mode,
                    ..Default::default()
                },
                MusicSnapshot {
                    active: true,
                    paused: true,
                    mode,
                    ..Default::default()
                },
                MusicSnapshot {
                    queue: vec![queued],
                    mode,
                    ..Default::default()
                },
            ] {
                runtime.set_snapshot(state);
                assert_eq!(runtime.check_mode(mode), Ok(()));
                assert_eq!(runtime.check_mode(other), Err(ModeConflict(mode)));
            }
            runtime.set_snapshot(MusicSnapshot {
                mode,
                ..Default::default()
            });
            assert_eq!(runtime.check_mode(other), Ok(()));
        }
    }
}
