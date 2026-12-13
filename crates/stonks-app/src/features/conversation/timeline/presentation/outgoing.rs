//! Outgoing rows are rendered separately from interactive server messages.

use std::{collections::HashSet, rc::Rc};

use gpui_kit::*;
use stonks_ui::{
    components::{Button, ButtonVariant},
    i18n::t,
    icons::Icon,
    markdown::{self, MentionContext},
};

use super::super::{outbox::Row, Timeline};
use super::{layout, row::RowRenderer, send_motion::Flight};
use crate::session::Session;

#[derive(Default)]
pub(super) struct Author {
    name: String,
    pub(super) avatar_url: Option<String>,
}

impl Author {
    pub(super) fn current(session: &Session) -> Self {
        let Some(snapshot) = &session.snapshot else {
            return Self::default();
        };
        let user = &snapshot.current_user;
        Self {
            name: user.display_name.as_ref().unwrap_or(&user.username).clone(),
            avatar_url: user.avatar.as_ref().and_then(|file| {
                stonks_core::media::avatar_url(
                    session.server.as_ref()?.endpoints.autumn.as_deref(),
                    &file.tag,
                    &file.id,
                )
            }),
        }
    }
}

impl RowRenderer {
    pub(super) fn render_outgoing(
        &self,
        timeline: &Timeline,
        row: &Row,
        cx: &mut Context<Timeline>,
    ) -> AnyElement {
        let theme = self.theme;
        let message = &row.message;
        let id = format!("outgoing-{}", message.key);

        let name = self.outgoing_author.name.clone();
        let avatar = timeline.images.update(cx, |images, cx| {
            images.get(self.outgoing_author.avatar_url.as_deref(), 80, cx)
        });
        let status = if let Some(error) = &row.error {
            let label = t("messages.sendFailedRetry");
            let detail = if error.is_empty() {
                label
            } else {
                format!("{label}\n{error}")
            };
            let key = message.key.clone();
            Button::new(ElementId::Name(format!("retry-{id}").into()), theme)
                .variant(ButtonVariant::DangerQuiet)
                .icon_button_size(24.)
                .leading(Icon::CircleX.render(theme.danger, 16.))
                .tooltip(detail.clone())
                .accessibility_label(detail)
                .on_click(cx.listener(move |this, _, _, cx| this.retry_outgoing(&key, cx)))
                .into_any_element()
        } else {
            let label = t("messages.sending");
            div()
                .id(ElementId::Name(format!("status-{id}").into()))
                .role(Role::Status)
                .aria_label(label.clone())
                .text_color(theme.text_muted)
                .text_size(px(theme.font_size_xs))
                .child(label)
                .into_any_element()
        };
        let mut content = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .text_size(px(15.5));
        if message.reply_to.is_some() {
            content = content.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(theme.space1))
                    .text_size(px(theme.font_size_xs))
                    .text_color(theme.text_muted)
                    .child(Icon::Reply.render(theme.text_muted, 13.))
                    .child(t("messages.outgoingReply")),
            );
        }
        content = content.child(
            div()
                .flex()
                .items_center()
                .gap(px(theme.space2))
                .text_color(theme.text)
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(name.clone()),
                )
                .child(status),
        );
        let mut body = div()
            .flex()
            .flex_col()
            .min_w_0()
            .text_color(theme.text_muted);
        if !message.content.is_empty() {
            let mut text_theme = theme;
            if row.error.is_none() {
                text_theme.text = theme.text_muted;
            }
            body = body.child(markdown::render_with_options(
                &message.content,
                &id,
                &text_theme,
                &MentionContext {
                    users: &self.users,
                    channels: &self.channels,
                    roles: &self.roles,
                },
                &HashSet::new(),
                Rc::new(|_, _, _| {}),
                markdown::InlineActions::default(),
                self.inline_media.clone(),
                markdown::RenderOptions {
                    compact: self.compact,
                },
            ));
        }
        body = body.children(message.attachments.iter().map(|name| {
            div()
                .min_w_0()
                .truncate()
                .text_size(px(theme.font_size_sm))
                .child(if name.is_empty() {
                    t("messages.attachment")
                } else {
                    name.clone()
                })
        }));
        layout::row(layout::ReadRow {
            id,
            theme,
            name,
            avatar,
            header: true,
            compact: self.compact,
            time: String::new(),
            reply_count: 0,
            content: content
                .child(Flight::wrap(row.flight.as_ref(), body, cx))
                .into_any_element(),
            highlight: None,
        })
        .into_any_element()
    }
}
