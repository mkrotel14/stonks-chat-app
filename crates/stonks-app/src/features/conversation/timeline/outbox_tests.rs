use super::{OutboxEvent, OutgoingMessage, Timeline, TimelineEvent};
use gpui_kit::{div, AppContext, Context, Entity, IntoElement, Render, Window, WindowOptions};
use serde_json::json;
use std::{cell::RefCell, collections::HashMap, rc::Rc, sync::Arc};
use stonks_core::{
    connection::{AppSnapshot, GatewayEvent},
    http::HttpPolicy,
    messages::normalize::normalize_message,
};

use crate::{session::Session, shared::images::Images};

struct Harness(Entity<Timeline>);

impl Render for Harness {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

fn queue(timeline: &mut Timeline, key: &str, channel: &str, cx: &mut Context<Timeline>) {
    timeline.apply_outbox(
        &OutboxEvent::Queued(OutgoingMessage {
            key: key.into(),
            channel: channel.into(),
            content: "Hello".into(),
            attachments: Vec::new(),
            reply_to: None,
            origin: None,
        }),
        cx,
    );
}

fn gateway(key: &str, channel: &str, author: &str, n: usize) -> GatewayEvent {
    GatewayEvent {
        event_type: "Message".into(),
        data: json!({"_id": format!("{n:026}"), "channel": channel, "author": author, "nonce": key, "content": "Hello"}),
    }
}

fn confirm(echo: &GatewayEvent, key: &str) -> OutboxEvent {
    OutboxEvent::Confirmed {
        key: key.into(),
        message: Box::new(
            normalize_message(&echo.data, &HashMap::new(), &HashMap::new(), None).unwrap(),
        ),
    }
}

#[test]
fn outbox_reconciles_both_transport_orders_and_settles_hidden_channels() {
    gpui_kit::platform::headless().run(|cx| {
        gpui_kit::init(cx);
        let acknowledged = Rc::new(RefCell::new(Vec::new()));
        let retries = Rc::new(RefCell::new(Vec::new()));
        let (observed_acknowledgments, observed_retries) = (acknowledged.clone(), retries.clone());
        let open = cx.open_window(WindowOptions::default(), move |window, cx| {
            let policy = Arc::new(HttpPolicy::default());
            let session = cx.new(|_| {
                let mut session = Session::new(policy.clone());
                session.snapshot = Some(AppSnapshot {
                    current_user: serde_json::from_value(json!({"_id": "me", "username": "Me"}))
                        .unwrap(),
                    users: vec![],
                    servers: vec![],
                    channels: vec![],
                    members: vec![],
                    unreads: vec![],
                    voice_states: vec![],
                });
                session
            });
            let images = cx.new(|cx| Images::new(policy.clone(), &session, cx));
            let timeline = cx.new(|cx| Timeline::new(session, policy, images, window, cx));
            cx.new(|cx| {
                cx.subscribe(&timeline, move |_: &mut Harness, _, event, _| match event {
                    TimelineEvent::SendAcknowledged(key) => {
                        observed_acknowledgments.borrow_mut().push(key.clone())
                    }
                    TimelineEvent::RetrySend(key) => {
                        observed_retries.borrow_mut().push(key.clone())
                    }
                    _ => {}
                })
                .detach();
                Harness(timeline)
            })
        });
        cx.spawn(async move |cx| {
            let opened = open.await;
            cx.update(|cx| cx.quit());
            let handle = opened.unwrap();
            handle
                .update(cx, |harness, _, cx| {
                    harness.0.update(cx, |timeline, cx| {
                        timeline.activate_channel("room".into(), cx);
                        for (key, channel) in
                            [("first", "room"), ("second", "room"), ("away", "other")]
                        {
                            queue(timeline, key, channel, cx);
                        }
                        queue(timeline, "first", "room", cx);
                        assert_eq!(timeline.list.item_count(), 3);
                        assert!(timeline.messages.is_empty());
                        assert_eq!(timeline.outgoing_row(1).unwrap().message.key, "first");
                        assert_eq!(timeline.outgoing_row(2).unwrap().message.key, "second");

                        timeline.apply_outbox(
                            &OutboxEvent::Failed {
                                key: "first".into(),
                                error: "timeout".into(),
                            },
                            cx,
                        );
                        assert_eq!(
                            timeline.outgoing_row(1).unwrap().error.as_deref(),
                            Some("timeout")
                        );
                        timeline.retry_outgoing("first", cx);
                        timeline.apply_outbox(
                            &OutboxEvent::Retrying {
                                key: "first".into(),
                                nonce: "first-retry".into(),
                            },
                            cx,
                        );
                        timeline.retry_outgoing("first", cx);
                        assert!(timeline.outgoing_row(1).unwrap().error.is_none());

                        let first = gateway("first-retry", "room", "me", 1);
                        timeline.apply_gateway_event(first.clone(), cx);
                        timeline.apply_outbox(&confirm(&first, "first"), cx);
                        assert_eq!(timeline.messages.len(), 1);
                        assert_eq!(timeline.outgoing_row(2).unwrap().message.key, "second");
                        let second = gateway("second", "room", "me", 2);
                        timeline.apply_outbox(&confirm(&second, "second"), cx);
                        timeline.apply_gateway_event(second, cx);
                        assert_eq!(timeline.messages.len(), 2);
                        assert_eq!(timeline.list.item_count(), 3);

                        // A matching nonce from another author or channel can't settle an attempt.
                        timeline
                            .apply_gateway_event(gateway("away", "other", "someone-else", 3), cx);
                        timeline.apply_gateway_event(gateway("away", "wrong-channel", "me", 4), cx);
                        timeline.reset(cx);
                        timeline.activate_channel("other".into(), cx);
                        assert_eq!(timeline.outgoing_row(1).unwrap().message.key, "away");
                        timeline.reset(cx);
                        timeline.apply_gateway_event(gateway("away", "other", "me", 5), cx);
                        assert_eq!(timeline.list.item_count(), 1);

                        queue(timeline, "nearby", "room", cx);
                        timeline.jump_target = Some("search-target".into());
                        timeline.activate_channel("room".into(), cx);
                        assert_eq!(timeline.list.item_count(), 1);
                        timeline.apply_gateway_event(gateway("nearby", "room", "me", 6), cx);
                        assert!(timeline.messages.is_empty());
                        assert_eq!(timeline.list.item_count(), 1);

                        timeline.reset(cx);
                        timeline.activate_channel("room".into(), cx);
                        queue(timeline, "reset", "room", cx);
                        timeline.apply_outbox(&OutboxEvent::Cleared, cx);
                        timeline.apply_outbox(
                            &confirm(&gateway("reset", "room", "me", 7), "reset"),
                            cx,
                        );
                        assert!(timeline.messages.is_empty());
                        assert_eq!(timeline.list.item_count(), 1);
                    })
                })
                .unwrap();
            assert_eq!(&*acknowledged.borrow(), &["first", "away", "nearby"]);
            assert_eq!(&*retries.borrow(), &["first"]);
        })
        .detach();
    });
}
