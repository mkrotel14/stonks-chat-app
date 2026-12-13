//! Composer attempts are a measured list suffix, never timeline history.

use gpui_kit::{Context, FollowMode, ListOffset};
use serde_json::Value;

use super::super::composer::{OutboxEvent, OutgoingMessage};
use super::{presentation::send_motion::Flight, Timeline, TimelineEvent};

#[cfg(all(test, target_os = "linux"))]
#[path = "outbox_tests.rs"]
mod tests;

pub(super) struct Row {
    pub message: OutgoingMessage,
    nonce: String,
    pub error: Option<String>,
    pub flight: Option<Flight>,
}

#[derive(Default)]
pub(super) struct Outbox(Vec<Row>);

impl Outbox {
    fn position(&self, key: &str) -> Option<usize> {
        self.0.iter().position(|row| row.message.key == key)
    }

    fn push(&mut self, message: &OutgoingMessage, flight: Option<Flight>) -> bool {
        if self.position(&message.key).is_some() {
            return false;
        }
        self.0.push(Row {
            message: message.clone(),
            nonce: message.key.clone(),
            error: None,
            flight,
        });
        true
    }

    fn shown<'a>(&'a self, channel: Option<&'a str>) -> impl Iterator<Item = &'a Row> {
        self.0
            .iter()
            .filter(move |row| channel == Some(row.message.channel.as_str()))
    }

    fn matching_gateway_key(&self, data: &Value, local_user: &str) -> Option<String> {
        let key = data.get("nonce")?.as_str()?;
        let channel = data.get("channel")?.as_str()?;
        if data.get("author")?.as_str()? != local_user || data.get("_id")?.as_str()?.is_empty() {
            return None;
        }
        self.0
            .iter()
            .find(|row| row.nonce == key && row.message.channel == channel)
            .map(|row| row.message.key.clone())
    }
}

impl Timeline {
    pub fn apply_outbox(&mut self, event: &OutboxEvent, cx: &mut Context<Self>) {
        match event {
            OutboxEvent::Queued(message) => {
                if self.session.read(cx).snapshot.is_none() {
                    return;
                }
                if self.channel_id.as_deref() == Some(message.channel.as_str())
                    && self.jump_target.is_some()
                {
                    self.jump_to_latest(cx);
                }
                let visible = self.outgoing_channel() == Some(message.channel.as_str());
                let index = self.list.item_count();
                let flight = message
                    .origin
                    .filter(|_| visible && !cx.reduce_motion())
                    .map(|origin| Flight::new(origin, cx.background_executor().now()));
                if self.outbox.push(message, flight) && visible {
                    self.list.splice(index..index, 1);
                    self.navigation.stop_scroll();
                    self.navigation.center_pending = None;
                    self.list.set_follow_mode(FollowMode::Tail);
                    self.pinned_to_bottom = true;
                    cx.notify();
                }
            }
            OutboxEvent::Retrying { key, nonce } => {
                if let Some(index) = self.outbox.position(key) {
                    self.outbox.0[index].nonce.clone_from(nonce);
                }
                self.set_outgoing_error(key, None, cx);
            }
            OutboxEvent::Failed { key, error } => {
                self.set_outgoing_error(key, Some(error.clone()), cx)
            }
            OutboxEvent::Confirmed { key, message } => {
                // A gateway echo or account reset may already have settled this key.
                if let Some(row) = self.remove_outgoing(key, &message.channel_id, cx) {
                    self.cache.invalidate(&message.channel_id);
                    self.receive_sent_with_flight((**message).clone(), row.flight, cx);
                }
            }
            OutboxEvent::Cleared => self.clear_outbox(cx),
        }
    }

    fn outgoing_channel(&self) -> Option<&str> {
        // The last nearby result isn't the latest message. Keep the tail hidden
        // until returning to contiguous latest history, but keep settling sends.
        if self.jump_target.is_some() {
            return None;
        }
        self.channel_id.as_deref()
    }

    pub(super) fn outgoing_rows(&self) -> impl Iterator<Item = &Row> {
        self.outbox.shown(self.outgoing_channel())
    }

    pub(super) fn outgoing_count(&self) -> usize {
        self.outgoing_rows().count()
    }

    pub(super) fn outgoing_row(&self, item: usize) -> Option<&Row> {
        let index = item.checked_sub(self.messages.len() + 1)?;
        self.outgoing_rows().nth(index)
    }

    fn outgoing_item(&self, key: &str) -> Option<usize> {
        let index = self
            .outgoing_rows()
            .position(|row| row.message.key == key)?;
        Some(self.messages.len() + 1 + index)
    }

    pub(super) fn history_offset(&self) -> ListOffset {
        let offset = self.list.logical_scroll_top();
        if self.outgoing_count() != 0 && offset.item_ix > self.messages.len() {
            // A provisional row can disappear while this view is cached.
            ListOffset {
                item_ix: self.messages.len(),
                offset_in_item: Default::default(),
            }
        } else {
            offset
        }
    }

    fn set_outgoing_error(&mut self, key: &str, error: Option<String>, cx: &mut Context<Self>) {
        let Some(index) = self.outbox.position(key) else {
            return;
        };
        if self.outbox.0[index].error == error {
            return;
        }
        self.outbox.0[index].error = error;
        self.outbox.0[index].flight = None;
        if let Some(item) = self.outgoing_item(key) {
            self.list.remeasure_items(item..item + 1);
            cx.notify();
        }
    }

    fn remove_outgoing(&mut self, key: &str, channel: &str, cx: &mut Context<Self>) -> Option<Row> {
        let index = self.outbox.position(key)?;
        if self.outbox.0[index].message.channel != channel {
            return None;
        }
        if let Some(item) = self.outgoing_item(key) {
            self.list.splice(item..item + 1, 0);
            cx.notify();
        }
        Some(self.outbox.0.remove(index))
    }

    pub(super) fn acknowledge_gateway_send(
        &mut self,
        data: &Value,
        cx: &mut Context<Self>,
    ) -> Option<Row> {
        let local_user = &self.session.read(cx).snapshot.as_ref()?.current_user.id;
        let key = self.outbox.matching_gateway_key(data, local_user)?;
        let row = self.remove_outgoing(&key, data.get("channel")?.as_str()?, cx)?;
        cx.emit(TimelineEvent::SendAcknowledged(key));
        Some(row)
    }

    pub(super) fn retry_outgoing(&self, key: &str, cx: &mut Context<Self>) {
        if self
            .outgoing_item(key)
            .and_then(|item| self.outgoing_row(item))
            .is_some_and(|row| row.error.is_some())
        {
            cx.emit(TimelineEvent::RetrySend(key.to_owned()));
        }
    }

    pub(super) fn clear_outbox(&mut self, cx: &mut Context<Self>) {
        if self.outbox.0.is_empty() && self.send_flights.is_empty() {
            return;
        }
        let first = self.messages.len() + 1;
        let end = self.list.item_count();
        self.outbox.0.clear();
        self.send_flights.clear();
        if first < end {
            self.list.splice(first..end, 0);
        }
        cx.notify();
    }

    pub(super) fn cancel_send_motion(&mut self) {
        for row in &mut self.outbox.0 {
            row.flight = None;
        }
        self.send_flights.clear();
    }
}
