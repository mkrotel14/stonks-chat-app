//! Optimistic chat outbox and revision-checked media submissions.
use super::state::Attempt;
use super::{
    attachments::route::{AttachmentRoute, SendFailure},
    emoji::tokens,
    media_queue_unavailable, Composer, OutboxEvent, OutgoingMessage, Request,
};
use crate::runtime::spawn_core;
use futures_util::future::{AbortHandle, Abortable};
use gpui_kit::{Context, Window};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use stonks_core::{
    http::AuthenticatedContext,
    messages::{models::SendMessageRequest, service},
};
use stonks_ui::i18n::t;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Queued,
    Running,
    Failed,
}

struct Job {
    attempt: Attempt,
    account: AuthenticatedContext,
    route: Option<AttachmentRoute>,
    phase: Phase,
}

#[derive(Default)]
pub(super) struct Outbox(VecDeque<Job>);

impl Outbox {
    fn start_next(&mut self, channel: &str) -> Option<&Job> {
        if self
            .0
            .iter()
            .any(|job| job.attempt.channel == channel && job.phase == Phase::Running)
        {
            return None;
        }
        let job = self
            .0
            .iter_mut()
            .find(|job| job.attempt.channel == channel && job.phase == Phase::Queued)?;
        job.phase = Phase::Running;
        Some(job)
    }

    fn remove(&mut self, key: &str) -> Option<Job> {
        let index = self.0.iter().position(|job| job.attempt.key == key)?;
        self.0.remove(index)
    }

    fn mark_failed(&mut self, key: &str, failure: &SendFailure) -> bool {
        let Some(job) = self
            .0
            .iter_mut()
            .find(|job| job.attempt.key == key && job.phase == Phase::Running)
        else {
            return false;
        };
        job.phase = Phase::Failed;
        if failure.rekey {
            // A definitive rejection can consume Stoat's nonce without delivering.
            // Keep the existing nonce for transport failures with an unknown outcome.
            job.attempt.nonce = new_key();
        }
        if failure.uploaded.len() <= job.attempt.files.len()
            && failure.uploaded.starts_with(&job.attempt.uploaded)
        {
            job.attempt.uploaded.clone_from(&failure.uploaded);
        }
        true
    }
}

impl Composer {
    pub(super) fn can_send(&self) -> bool {
        self.state.can_send()
            && self
                .attachment_access
                .as_ref()
                .is_some_and(|access| access.can_send)
            && (self.state.files().is_empty()
                || (self.picker.is_none()
                    && self.attachment_route.is_some()
                    && self.upload_allowed()
                    && self
                        .state
                        .files()
                        .iter()
                        .all(|file| file.payload.bytes.len() as u64 <= self.attachment_limit())))
    }

    pub(super) fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Synchronize text in case a widget edit notification is still queued.
        self.state.edit(self.input.read(cx).value().to_string());
        if !self.can_send() {
            return;
        }
        let content =
            super::mentions::serialize(self.state.value(), self.state.draft_mentions(), |text| {
                tokens::serialize(text, &self.emoji.custom)
            });

        if let Some(attempt) = self.state.begin_media(&content) {
            self.mentions.open = false;
            self.stop_typing(cx);
            cx.notify();
            let mode = attempt.mode;
            let unavailable = move || media_queue_unavailable(mode);
            let request = self
                .media_route
                .as_ref()
                .ok_or_else(unavailable)
                .and_then(|route| route(mode, attempt.url.clone(), cx));
            cx.spawn_in(window, async move |this, cx| {
                let (is_current, result) = match request {
                    Ok(submission) => (
                        Some(submission.is_current),
                        submission
                            .result
                            .await
                            .unwrap_or_else(|_| Err(unavailable())),
                    ),
                    Err(error) => (None, Err(error)),
                };
                let _ = this.update_in(cx, |this, window, cx| {
                    this.state.edit(this.input.read(cx).value().to_string());
                    let current = is_current.is_none_or(|check| check(cx));
                    if this
                        .state
                        .complete_media(attempt, current.then_some(result))
                    {
                        this.spellcheck.invalidate();
                        this.input
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        this.refresh_placeholder(window, cx);
                    }
                    cx.notify();
                });
            })
            .detach();
            return;
        }

        let route = if self.state.files().is_empty() {
            None
        } else {
            let Some(route) = self.attachment_route.clone() else {
                return;
            };
            Some(route)
        };
        let Some(account) = self
            .send_account
            .clone()
            .filter(|account| self.policy.is_authenticated_context_current(account))
        else {
            return;
        };
        let Some(attempt) = self.state.begin_with_content(content, new_key) else {
            return;
        };
        let channel = attempt.channel.clone();
        cx.emit(OutboxEvent::Queued(OutgoingMessage {
            key: attempt.key.clone(),
            channel: channel.clone(),
            content: attempt.content.clone(),
            attachments: attempt
                .files
                .iter()
                .map(|file| {
                    if file.spoiler || file.filename.starts_with("SPOILER_") {
                        t("messages.spoilerAttachment")
                    } else {
                        file.filename.clone()
                    }
                })
                .collect(),
            reply_to: attempt.reply_to.clone(),
            origin: self.input_origin.get(),
        }));
        self.outbox.0.push_back(Job {
            attempt,
            account,
            route,
            phase: Phase::Queued,
        });
        self.mentions.open = false;
        self.stop_typing(cx);
        self.spellcheck.invalidate();
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.refresh_placeholder(window, cx);
        self.focus(window, cx);
        self.dispatch_next(&channel, window, cx);
        cx.notify();
    }

    pub fn set_send_account(&mut self, account: Option<AuthenticatedContext>) {
        self.send_account = account;
    }

    pub fn retry_send(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self
            .outbox
            .0
            .iter()
            .position(|job| job.attempt.key == key && job.phase == Phase::Failed)
        else {
            return;
        };
        let job = &self.outbox.0[index];
        let channel = job.attempt.channel.clone();
        // The row may have remained on screen while server permissions changed.
        let allowed = self.state.active_channel() == Some(channel.as_str())
            && self.policy.is_authenticated_context_current(&job.account)
            && self.attachment_access.as_ref().is_some_and(|access| {
                access.channel == channel
                    && access.can_send
                    && (job.attempt.files.is_empty()
                        || (access.can_upload
                            && job
                                .attempt
                                .files
                                .iter()
                                .all(|file| file.bytes.len() as u64 <= access.size_limit)))
            });
        if !allowed {
            cx.emit(OutboxEvent::Failed {
                key: key.to_owned(),
                error: t("messages.retrySendUnavailable"),
            });
            return;
        }
        // Already queued messages keep their send order; retry goes at the end.
        let mut job = self.outbox.0.remove(index).unwrap();
        job.phase = Phase::Queued;
        cx.emit(OutboxEvent::Retrying {
            key: key.to_owned(),
            nonce: job.attempt.nonce.clone(),
        });
        self.outbox.0.push_back(job);
        self.dispatch_next(&channel, window, cx);
    }

    pub fn acknowledge_send(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(job) = self.outbox.remove(key) {
            self.requests.remove(key);
            self.dispatch_next(&job.attempt.channel, window, cx);
        }
    }

    fn dispatch_next(&mut self, channel: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(job) = self.outbox.start_next(channel) else {
            return;
        };
        let policy = self.policy.clone();
        let attempt = job.attempt.clone();
        let route = job.route.clone();
        let account = job.account.clone();
        let key = attempt.key.clone();
        let request_key = key.clone();
        let channel = channel.to_owned();
        let (abort, registration) = AbortHandle::new_pair();
        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(result) = spawn_core(Abortable::new(
                async move {
                    if let Some(route) = route {
                        return route(attempt, account).await;
                    }
                    service::send_message_with_context(
                        &policy,
                        &account,
                        SendMessageRequest {
                            channel_id: attempt.channel,
                            content: Some(attempt.content),
                            attachments: Vec::new(),
                            reply_to: attempt.reply_to,
                            idempotency_key: attempt.nonce,
                        },
                    )
                    .await
                    .map_err(|error| SendFailure::message_request(error, Vec::new()))
                },
                registration,
            ))
            .await
            else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.requests.remove(&key).is_none() {
                    return;
                }
                match result {
                    Ok(message) if message.channel_id == channel => {
                        if this.outbox.remove(&key).is_some() {
                            cx.emit(OutboxEvent::Confirmed {
                                key,
                                message: Box::new(message),
                            });
                        }
                    }
                    result => {
                        let failure = result.err().unwrap_or_else(|| SendFailure {
                            message: t("messages.retrySendUnavailable"),
                            uploaded: Vec::new(),
                            rekey: false,
                        });
                        if this.outbox.mark_failed(&key, &failure) {
                            cx.emit(OutboxEvent::Failed {
                                key,
                                error: failure.message,
                            });
                        }
                    }
                }
                this.dispatch_next(&channel, window, cx);
            });
        });
        self.requests
            .insert(request_key, Request { abort, _task: task });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use stonks_core::{
        http::{ContextError, HttpPolicy, SessionAccess},
        server::ServerSelection,
    };

    struct Session(ServerSelection);
    impl SessionAccess for Session {
        fn server_selection(&self) -> Result<Option<ServerSelection>, ContextError> {
            Ok(Some(self.0.clone()))
        }
        fn token(&self, _: &ServerSelection) -> Result<Option<String>, ContextError> {
            Ok(Some("fixture".into()))
        }
    }

    #[test]
    fn sends_are_ordered_per_channel_and_only_rejected_requests_get_a_new_nonce() {
        let server = serde_json::from_value(serde_json::json!({
            "deploymentUrl": "https://example.test", "displayName": "Test", "official": false,
            "apiVersion": "test", "endpoints": { "api": "https://example.test/api", "websocket": "wss://example.test/ws", "livekitEnabled": false }
        })).unwrap();
        let policy = HttpPolicy::new(Arc::new(Session(server))).unwrap();
        let account = policy.authenticated_context().unwrap();
        let mut outbox = Outbox::default();
        for (channel, key) in [("a", "first"), ("a", "second"), ("b", "other")] {
            outbox.0.push_back(Job {
                attempt: Attempt {
                    channel: channel.into(),
                    key: key.into(),
                    nonce: key.into(),
                    content: key.into(),
                    reply_to: None,
                    files: Vec::new(),
                    uploaded: Vec::new(),
                },
                account: account.clone(),
                route: None,
                phase: Phase::Queued,
            });
        }
        assert_eq!(outbox.start_next("a").unwrap().attempt.key, "first");
        assert!(outbox.start_next("a").is_none());
        assert_eq!(outbox.start_next("b").unwrap().attempt.key, "other");
        let mut failure = SendFailure {
            message: "test".into(),
            uploaded: Vec::new(),
            rekey: false,
        };
        assert!(outbox.mark_failed("first", &failure));
        assert_eq!(outbox.0[0].attempt.nonce, "first");
        assert_eq!(outbox.start_next("a").unwrap().attempt.key, "second");
        failure.rekey = true;
        assert!(outbox.mark_failed("second", &failure));
        let second = outbox.remove("second").unwrap().attempt;
        assert_eq!(second.key, "second");
        assert_ne!(second.nonce, "second");
        assert!(!outbox.mark_failed("second", &failure));
    }
}

fn new_key() -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:x}-{:x}-{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}
