//! Channel sidebar.

use super::super::*;
use super::channel_order::ChannelOrder;
use super::notifications;
use crate::features::home::messages as home_messages;
use crate::features::voice::roster;
use std::collections::HashMap;
use stonks_core::connection::{AppSnapshot, ClientChannel, ClientServer};
use stonks_core::messages::read;

pub(in crate::features::shell) fn channel_icon(channel: &ClientChannel) -> Icon {
    if channel.is_voice() {
        Icon::Headphones
    } else {
        Icon::Hash
    }
}

pub(in crate::features::shell) fn channel_label(
    channel: &ClientChannel,
    snapshot: Option<&stonks_core::connection::AppSnapshot>,
) -> String {
    if let Some(snapshot) = snapshot.filter(|_| channel.server.is_none()) {
        return home_messages::label(channel, snapshot);
    }
    channel
        .name
        .clone()
        .or_else(|| {
            snapshot.and_then(|snapshot| {
                channel
                    .recipients
                    .iter()
                    .filter(|id| *id != &snapshot.current_user.id)
                    .find_map(|id| snapshot.users.iter().find(|user| &user.id == id))
                    .map(|user| {
                        user.display_name
                            .clone()
                            .unwrap_or_else(|| user.username.clone())
                    })
            })
        })
        .unwrap_or_else(|| t("shell.messages"))
}

#[derive(Clone)]
pub(super) struct ChannelRowVisual {
    name: String,
    icon: Icon,
    selected: bool,
    muted: bool,
    unread: Option<usize>,
}

impl ChannelRowVisual {
    pub(super) fn button(&self, id: impl Into<ElementId>, theme: Theme) -> Button {
        let mut label = div()
            .flex()
            .items_center()
            .gap(px(theme.space2))
            .w_full()
            .min_w_0()
            .child(
                div()
                    .flex_shrink_0()
                    .child(self.icon.render(theme.text_muted, 18.)),
            )
            .child(div().flex_1().min_w_0().truncate().child(self.name.clone()));
        if self.muted {
            label = label.child(
                div()
                    .flex_shrink_0()
                    .child(Icon::BellOff.render(theme.text_muted, 18.)),
            );
        }
        if let Some(mentions) = self.unread {
            label = label.font_weight(FontWeight::BOLD);
            label = if self.muted || mentions == 0 {
                label.child(
                    div()
                        .size(px(7.))
                        .flex_shrink_0()
                        .rounded(px(theme.radius_pill))
                        .bg(theme.text),
                )
            } else {
                label.child(
                    div()
                        .min_w(px(18.))
                        .px(px(5.))
                        .py(px(2.))
                        .flex_shrink_0()
                        .rounded(px(theme.radius_sm))
                        .text_size(px(theme.font_size_xs))
                        .bg(theme.danger)
                        .text_color(theme.danger_text)
                        .child(mentions.to_string()),
                )
            };
        }
        Button::new(id, theme)
            .variant(ButtonVariant::Channel)
            .muted(self.muted)
            .selected(self.selected)
            .leading(label)
    }
}

impl ShellView {
    pub(in crate::features::shell) fn render_channel_sidebar(
        &self,
        channels: &[&ClientChannel],
        active_server: Option<&ClientServer>,
        snapshot: Option<&AppSnapshot>,
        width: f32,
        dock: Option<Div>,
        bottom_inset: Pixels,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let order = active_server.and_then(|server| ChannelOrder::new(self, server, window, cx));
        // Channel grouping: uncategorized first (server order), then each
        // category with its uppercase title.
        let categorized: Vec<&str> = active_server
            .map(|server| {
                server
                    .categories
                    .iter()
                    .flat_map(|category| category.channels.iter().map(String::as_str))
                    .collect()
            })
            .unwrap_or_default();
        let uncategorized: Vec<&&ClientChannel> = channels
            .iter()
            .filter(|channel| !categorized.contains(&channel.id.as_str()))
            .collect();

        let autumn = self
            .session
            .read(cx)
            .server
            .as_ref()
            .and_then(|server| server.endpoints.autumn.as_deref());
        let local_voice = self.voice.read(cx).roster_state();
        let rosters: HashMap<_, _> = snapshot
            .into_iter()
            .flat_map(|snapshot| {
                channels
                    .iter()
                    .copied()
                    .filter(|channel| channel.is_voice())
                    .map(move |channel| {
                        (
                            channel.id.as_str(),
                            roster::participants(channel, snapshot, autumn, local_voice),
                        )
                    })
            })
            .collect();
        self.images.update(cx, |images, _| {
            images.set_sources(
                "voice-roster",
                rosters
                    .values()
                    .flatten()
                    .filter_map(|entry| entry.avatar_url.clone())
                    .map(|url| (url, roster::AVATAR_EDGE)),
            )
        });

        let channel_row = |channel: &&ClientChannel,
                           category: Option<&str>,
                           cx: &mut Context<Self>| {
            let is_voice = channel.is_voice();
            let voice = self.voice.read(cx);
            let selected = if is_voice {
                voice.active(&channel.id)
            } else {
                self.selected_channel.as_ref() == Some(&channel.id)
            };
            let joinable = is_voice && voice.can_join(self.session.read(cx), &channel.id);
            let muted = self
                .notifications
                .read(cx)
                .saved
                .is_muted(&channel.id, notifications::now());
            let context_channel = channel.id.clone();
            let channel_id = channel.id.clone();
            let visual = ChannelRowVisual {
                name: channel_label(channel, snapshot).replace(['\r', '\n'], " "),
                icon: channel_icon(channel),
                selected,
                muted,
                unread: snapshot.and_then(|snapshot| read::unread_badge(snapshot, channel)),
            };
            let row = visual
                .button(
                    ElementId::Name(format!("channel-{channel_id}").into()),
                    theme,
                )
                .on_right_click(
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        this.open_channel_menu(context_channel.clone(), event.position, window, cx)
                    }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    // The drag source wraps the button, so the button can still
                    // see a release over itself when there was no valid drop.
                    if cx.has_active_drag() {
                        return;
                    }
                    if joinable {
                        this.drawer = None;
                        this.join_voice(&channel_id, cx);
                    } else if !is_voice {
                        this.select_text_view(channel_id.clone(), cx);
                    }
                }));
            let participants = rosters
                .get(channel.id.as_str())
                .filter(|entries| !entries.is_empty())
                .map(|participants| {
                    roster::render(
                        &channel.id,
                        participants,
                        &self.images,
                        &self.voice,
                        theme,
                        cx,
                    )
                    .into_any_element()
                });
            if let Some(order) = &order {
                order.row(row, visual, channel, category, participants, theme, cx)
            } else {
                div().child(row).children(participants)
            }
        };

        let row_gap = px(3.);
        let mut channel_list = div()
            .id("channel-list")
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .relative()
            .gap(row_gap)
            .py(px(theme.space3))
            .pb(px(theme.space3) + bottom_inset)
            .px(px(theme.space2))
            .overflow_y_scroll();
        for channel in &uncategorized {
            channel_list = channel_list.child(channel_row(channel, None, cx));
        }
        if let Some(server) = active_server {
            for category in &server.categories {
                let category_channels: Vec<&&ClientChannel> = category
                    .channels
                    .iter()
                    .filter_map(|id| channels.iter().find(|channel| &channel.id == id))
                    .collect();
                if category_channels.is_empty() && !category.channels.is_empty() {
                    continue;
                }
                let group_id = category.id.clone();
                let collapsed = self.collapsed_channels.contains(&group_id);
                let disclosure = motion::Disclosure::new(
                    format!("channel-disclosure-{}-{group_id}", server.id),
                    collapsed,
                    window,
                    cx,
                );
                let header = div().child(
                    Button::new(
                        ElementId::Name(format!("channel-group-{group_id}").into()),
                        theme,
                    )
                    .variant(ButtonVariant::Heading)
                    .expanded(!collapsed)
                    .accessibility_label(category.title.clone())
                    .leading(disclosure.chevron(theme.text_muted, 12.))
                    .trailing(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(category.title.replace(['\r', '\n'], " ")),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.collapsed_channels.remove(&group_id) {
                            this.collapsed_channels.insert(group_id.clone());
                        }
                        cx.notify();
                    })),
                );
                let rows = (disclosure.has_rows() && !category_channels.is_empty()).then(|| {
                    let rows = div().flex().flex_col().pt(row_gap).gap(row_gap).children(
                        category_channels
                            .iter()
                            .map(|channel| channel_row(channel, Some(&category.id), cx)),
                    );
                    disclosure.rows(rows, px(width - 2. * theme.space2))
                });
                channel_list = channel_list.child(if let Some(order) = &order {
                    order.category(header, rows, category, theme, cx)
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .flex_shrink_0()
                        .child(header)
                        .children(rows)
                });
            }
        }

        if let Some(order) = &order {
            channel_list = channel_list.children(order.destination_preview(theme));
        }

        div()
            .flex()
            .flex_col()
            .w(px(width))
            .flex_shrink_0()
            .h_full()
            .bg(theme.sidebar)
            .when_some(
                active_server.map(|server| server.id.clone()),
                |sidebar, server| {
                    sidebar.on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            this.open_server_sidebar_menu(&server, event.position, window, cx);
                        }),
                    )
                },
            )
            .when(!self.focused, |sidebar| {
                sidebar.child(
                    div()
                        .h(px(HEADER_HEIGHT))
                        .flex_shrink_0()
                        .px(px(theme.space4))
                        .flex()
                        .flex_col()
                        .justify_center()
                        .child(
                            div()
                                .text_size(px(theme.font_size_xs))
                                .text_color(theme.text_muted)
                                .font_weight(FontWeight::BOLD)
                                .child(t("shell.server").to_uppercase()),
                        )
                        .child(
                            div()
                                .text_size(px(theme.font_size_md))
                                .font_weight(FontWeight::BOLD)
                                .truncate()
                                .child(
                                    active_server
                                        .map(|server| server.name.replace(['\r', '\n'], " "))
                                        .unwrap_or_else(|| t("shell.messages")),
                                ),
                        ),
                )
            })
            .children(order.as_ref().and_then(|order| order.feedback(theme, cx)))
            .children(order.as_ref().and_then(|order| order.loose_slot(theme, cx)))
            .child(channel_list)
            .children(dock)
    }
}
