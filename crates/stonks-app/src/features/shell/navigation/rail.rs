//! Server rail.

use super::super::*;
use super::notifications;
use crate::features::home::messages::{
    self as home_messages, move_rail_item, Insertion, RailSection,
};
use gpui_kit::base::motion::{transition, Transition};
use std::{
    rc::{Rc, Weak},
    time::Duration,
};
use stonks_core::channel_preferences::ChannelPreferences;
use stonks_core::connection::{AppSnapshot, ClientServer, ClientUser};
use stonks_core::messages::read;
use stonks_core::server::ServerSelection;
use stonks_core::voice::VoicePhase;
use stonks_ui::theme::mix_color;

const TILE_SIZE: f32 = 42.;

fn server_unread_count(
    snapshot: &AppSnapshot,
    server_id: &str,
    preferences: &ChannelPreferences,
    now: i64,
    can_view: impl Fn(&str) -> bool,
) -> usize {
    snapshot
        .channels
        .iter()
        .filter(|channel| {
            channel.server.as_deref() == Some(server_id)
                && channel.last_message_id.as_deref().is_some_and(|last| {
                    read::cursor(snapshot, &channel.id).is_none_or(|seen| last > seen)
                })
                && !preferences.is_muted(&channel.id, now)
                && can_view(&channel.id)
        })
        .count()
}

fn server_has_voice_activity(
    snapshot: &AppSnapshot,
    server: &ClientServer,
    locally_active: impl Fn(&str) -> bool,
) -> bool {
    // A gateway participant matching this account may be connected from another client.
    server.channels.iter().any(|id| locally_active(id))
        || snapshot
            .voice_states
            .iter()
            .any(|state| server.channels.contains(&state.id) && !state.participants.is_empty())
}

fn unread_label(count: usize) -> Option<String> {
    (count > 0).then(|| {
        if count > 9 {
            "9+".into()
        } else {
            count.to_string()
        }
    })
}

fn rail_badge(theme: Theme) -> Div {
    div()
        .absolute()
        .h(px(18.))
        .flex()
        .items_center()
        .justify_center()
        .border_3()
        .border_color(theme.surface_raised)
        .rounded(px(theme.radius_pill))
}

fn rail_unread(icon: Div, unread: Option<usize>, theme: Theme) -> Div {
    match unread {
        Some(0) => icon.child(
            div()
                .absolute()
                .right(px(-1.))
                .bottom(px(2.))
                .size(px(10.))
                .border_2()
                .border_color(theme.surface_raised)
                .rounded_full()
                .bg(theme.text),
        ),
        Some(count) => icon.child(
            rail_badge(theme)
                .top(px(-2.))
                .right(px(-1.))
                .min_w(px(18.))
                .px(px(4.))
                .font_weight(FontWeight(850.))
                .bg(theme.danger)
                .text_color(theme.danger_text)
                .text_size(px(9.))
                .line_height(relative(1.))
                .child(unread_label(count).unwrap_or_default()),
        ),
        None => icon,
    }
}

#[derive(Clone)]
struct RailItem {
    shell: EntityId,
    scope: (String, String),
    section: RailSection,
    id: String,
}

impl RailItem {
    fn accepts(&self, source: &Self) -> bool {
        self.shell == source.shell
            && self.scope == source.scope
            && self.section == source.section
            && self.id != source.id
    }
}

type RailAvatar = Rc<dyn Fn() -> Div>;

struct RailDragPreview {
    _source: Rc<RailItem>,
    avatar: RailAvatar,
    theme: Theme,
}

impl Render for RailDragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let shadow = self.theme.shadow_md;
        // Match the source tile's geometry so GPUI's grab offset still applies.
        div()
            .size(px(TILE_SIZE))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(self.theme.radius_pill))
            .bg(self.theme.surface_interactive)
            .shadow(vec![BoxShadow {
                color: shadow.color.into(),
                offset: point(px(0.), px(shadow.dy)),
                blur_radius: px(shadow.blur),
                spread_radius: px(0.),
                inset: false,
            }])
            .child((self.avatar)())
    }
}

struct RailTile {
    id: String,
    button: Button,
    avatar: RailAvatar,
}

impl RailTile {
    fn new(id: String, button: Button, avatar: impl Fn() -> Div + 'static) -> Self {
        Self {
            id,
            button,
            avatar: Rc::new(avatar),
        }
    }
}

#[derive(Clone)]
struct RailDrop {
    source: RailItem,
    target: RailItem,
    insertion: Insertion,
}

#[derive(Default)]
struct RailFeedback {
    scroll: ScrollHandle,
    // GPUI doesn't expose the active payload here. Only the drag preview owns this token.
    drag: Weak<RailItem>,
    pending: Option<RailDrop>,
}

fn target_at(y: f32, count: usize, gap: f32) -> Option<(usize, Insertion)> {
    let pitch = TILE_SIZE + gap;
    if !(0. ..count as f32 * pitch - gap).contains(&y) {
        return None;
    }
    let row = (y / pitch) as usize;
    let insertion = if y - row as f32 * pitch < TILE_SIZE / 2. {
        Insertion::Before
    } else {
        Insertion::After
    };
    Some((row, insertion))
}

fn hovered_target(
    scroll: &ScrollHandle,
    mouse: Point<Pixels>,
    count: usize,
    gap: f32,
) -> Option<(usize, Insertion)> {
    let bounds = scroll.bounds();
    if !bounds.contains(&mouse) {
        return None;
    }
    target_at(
        f32::from(mouse.y - bounds.top() - scroll.offset().y),
        count,
        gap,
    )
}

fn destination(source: usize, target: usize, insertion: Insertion) -> usize {
    if source == target {
        return source;
    }
    target + usize::from(insertion == Insertion::After) - usize::from(source < target)
}

fn projected_index(index: usize, source: usize, to: usize) -> usize {
    if index == source {
        to
    } else if source < index && index <= to {
        index - 1
    } else if to <= index && index < source {
        index + 1
    } else {
        index
    }
}

#[derive(IntoElement)]
struct RailList {
    section: RailSection,
    items: Vec<RailTile>,
    shell: WeakEntity<ShellView>,
    scope: Option<(String, String)>,
    ready: bool,
    theme: Theme,
}

impl RenderOnce for RailList {
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let (key, gap) = match self.section {
            RailSection::Pins => ("rail-pins", 9.),
            RailSection::Servers => ("rail-servers", 10.),
        };
        let pitch = TILE_SIZE + gap;
        let feedback = window.use_keyed_state(format!("{key}-feedback"), cx, |_, _| {
            RailFeedback::default()
        });
        let scroll = feedback.read(cx).scroll.clone();
        let in_section = |item: &RailItem| {
            item.shell == self.shell.entity_id()
                && item.section == self.section
                && Some(&item.scope) == self.scope.as_ref()
        };
        if self.ready {
            if feedback.read(cx).pending.is_some() {
                feedback.update(cx, |feedback, _| feedback.pending = None);
            }
        } else if let Some(drop) = feedback
            .read(cx)
            .pending
            .as_ref()
            .filter(|drop| in_section(&drop.source))
        {
            // Keep the previewed order on release until the on-disk write completes.
            let index = |id: &str| self.items.iter().position(|item| item.id == id);
            if let (Some(from), Some(target)) = (index(&drop.source.id), index(&drop.target.id)) {
                let to = destination(from, target, drop.insertion);
                let tile = self.items.remove(from);
                self.items.insert(to, tile);
            }
        }
        let drag = (self.ready && cx.has_active_drag())
            .then(|| feedback.read(cx).drag.upgrade())
            .flatten()
            .filter(|item| in_section(item));
        let hovered = hovered_target(&scroll, window.mouse_position(), self.items.len(), gap);
        let projection = drag.and_then(|drag| {
            let from = self.items.iter().position(|item| item.id == drag.id)?;
            let to = hovered.map_or(from, |(target, side)| destination(from, target, side));
            Some((from, to))
        });
        let ids = self
            .items
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        let theme = self.theme;
        let mut list = div()
            .id(key)
            .relative()
            .flex()
            .flex_col()
            .items_center()
            .w_full()
            .min_h_0()
            .gap(px(gap))
            .overflow_y_scroll()
            .track_scroll(&scroll);
        list = match self.section {
            // Leave room for the servers and fixed Account control even with many pins.
            RailSection::Pins => list.max_h(relative(0.4)),
            RailSection::Servers => list.flex_1(),
        };
        let motion = Transition::new(Duration::from_millis(140));
        let slot_delta = projection.map_or(0., |(from, to)| (to as f32 - from as f32) * pitch);
        let slot_offset = transition(
            format!("{key}-slot"),
            slot_delta,
            motion.clone(),
            window,
            cx,
        );
        if let Some((from, to)) = projection {
            let color = if from == to {
                theme.outline
            } else {
                theme.accent
            };
            list = list.child(
                div()
                    .absolute()
                    .left(relative(0.5))
                    .ml(px(-TILE_SIZE / 2.))
                    .top(px(from as f32 * pitch + slot_offset))
                    .size(px(TILE_SIZE))
                    .rounded(px(theme.radius_pill))
                    .border_2()
                    .border_color(color)
                    .bg(mix_color(theme.surface_raised, color, 0.16)),
            );
        }
        for (index, tile) in self.items.into_iter().enumerate() {
            let projected = projection.map_or(index, |(from, to)| projected_index(index, from, to));
            let delta = (projected as f32 - index as f32) * pitch;
            let offset = transition(
                format!("{key}-offset-{}", tile.id),
                delta,
                motion.clone(),
                window,
                cx,
            );
            let source = projection.is_some_and(|(from, _)| index == from);
            // The list's drop geometry stays in the saved order. Only its artwork moves.
            let row = div()
                .id(format!("{key}-row-{}", tile.id))
                .relative()
                .size(px(TILE_SIZE))
                .flex_shrink_0()
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top(px(if projection.is_some() { offset } else { 0. }))
                        .opacity(if source { 0. } else { 1. })
                        .child(tile.button.leading((tile.avatar)())),
                );
            list = list.child(
                if let Some(scope) = self.scope.as_ref().filter(|_| self.ready) {
                    let item = RailItem {
                        shell: self.shell.entity_id(),
                        scope: scope.clone(),
                        section: self.section,
                        id: tile.id,
                    };
                    let feedback = feedback.clone();
                    let avatar = tile.avatar;
                    row.cursor_move().on_drag(item, move |source, _, _, cx| {
                        let source = Rc::new(source.clone());
                        feedback.update(cx, |feedback, _| feedback.drag = Rc::downgrade(&source));
                        cx.new(|_| RailDragPreview {
                            _source: source,
                            avatar: avatar.clone(),
                            theme,
                        })
                    })
                } else {
                    row
                },
            );
        }
        let (shell, section, scope) = (self.shell, self.section, self.scope);
        list.on_drop(move |source: &RailItem, window, cx| {
            if !self.ready
                || source.shell != shell.entity_id()
                || source.section != section
                || Some(&source.scope) != scope.as_ref()
            {
                return;
            }
            let Some((target, insertion)) =
                hovered_target(&scroll, window.mouse_position(), ids.len(), gap)
            else {
                return;
            };
            let target = RailItem {
                id: ids[target].clone(),
                ..source.clone()
            };
            if target.accepts(source)
                && shell
                    .update(cx, |shell, cx| {
                        shell.drop_rail_item(source, &target, insertion, cx)
                    })
                    .unwrap_or(false)
            {
                feedback.update(cx, |feedback, _| {
                    feedback.pending = Some(RailDrop {
                        source: source.clone(),
                        target,
                        insertion,
                    })
                });
            }
        })
    }
}

impl ShellView {
    fn drop_rail_item(
        &mut self,
        source: &RailItem,
        target: &RailItem,
        insertion: Insertion,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.home_messages.rail_reorder_scope() != Some(&source.scope) {
            return false;
        }
        let session = self.session.read(cx);
        let Some(snapshot) = &session.snapshot else {
            return false;
        };
        // Revalidate the IDs against the live rail: a server or pin can disappear mid-drag.
        let mut ids: Vec<_> = match source.section {
            RailSection::Pins => home_messages::direct_channels(snapshot)
                .filter(|channel| {
                    self.home_messages.pinned(&channel.id) && session.can_view_channel(&channel.id)
                })
                .map(|channel| channel.id.clone())
                .collect(),
            RailSection::Servers => snapshot
                .servers
                .iter()
                .map(|server| server.id.clone())
                .collect(),
        };
        self.home_messages
            .arrange_rail(source.section, &mut ids, String::as_str);
        if !move_rail_item(&mut ids, &source.id, &target.id, insertion) {
            return false;
        }
        self.update_rail_order(Some((source.section, ids)), cx);
        true
    }

    pub(in crate::features::shell) fn render_server_rail(
        &self,
        servers: &[ClientServer],
        active_server: Option<&ClientServer>,
        snapshot: Option<&AppSnapshot>,
        deployment: Option<&ServerSelection>,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let autumn = deployment.and_then(|server| server.endpoints.autumn.as_deref());
        let user = snapshot.map(|snapshot| &snapshot.current_user);
        let scope = deployment
            .zip(user)
            .map(|(server, user)| (server.deployment_url.clone(), user.id.clone()));
        let ready = self
            .home_messages
            .rail_reorder_scope()
            .is_some_and(|ready| Some(ready) == scope.as_ref());
        let own_url = user
            .and_then(|user| user.avatar.as_ref())
            .and_then(|file| stonks_core::media::avatar_url(autumn, &file.tag, &file.id));
        let now = notifications::now();
        let (direct_unread, mut pins) = snapshot.map_or((0, Vec::new()), |snapshot| {
            let mut unread_count = 0;
            let mut pins = Vec::new();
            for channel in home_messages::direct_channels(snapshot) {
                if !self.session.read(cx).can_view_channel(&channel.id) {
                    continue;
                }
                let unread = (!self.notifications.read(cx).saved.is_muted(&channel.id, now))
                    .then(|| read::unread_badge(snapshot, channel))
                    .flatten();
                unread_count += usize::from(unread.is_some());
                if self.home_messages.pinned(&channel.id) {
                    pins.push((
                        channel,
                        home_messages::peer(channel, snapshot),
                        unread,
                        snapshot,
                    ));
                }
            }
            (unread_count, pins)
        });
        self.home_messages
            .arrange_rail(RailSection::Pins, &mut pins, |(channel, _, _, _)| {
                &channel.id
            });
        let mut servers: Vec<_> = servers.iter().collect();
        self.home_messages
            .arrange_rail(RailSection::Servers, &mut servers, |server| &server.id);
        let rail_sources: Vec<_> = servers
            .iter()
            .filter_map(|server| server.icon.as_ref())
            .filter_map(|file| stonks_core::media::file_url(autumn, &file.tag, &file.id))
            .chain(own_url.iter().cloned())
            .chain(pins.iter().filter_map(|(_, peer, _, _)| {
                peer.and_then(|user| home_messages::avatar_url(user, autumn))
            }))
            .map(|url| (url, 80))
            .collect();
        self.images
            .update(cx, |images, _| images.set_sources("rail", rail_sources));
        let own_image = self
            .images
            .update(cx, |images, cx| images.get(own_url.as_deref(), 80, cx));
        let rail = div()
            .id("server-rail")
            .flex()
            .flex_col()
            .items_center()
            .gap(px(9.))
            .w(px(RAIL_WIDTH))
            .h_full()
            .flex_shrink_0()
            .py(px(10.))
            .px(px(7.))
            .bg(theme.surface_raised)
            .child(
                Button::new("rail-home", theme)
                    .variant(ButtonVariant::Rail)
                    .selected(self.home)
                    .tooltip(t("navigation.home"))
                    .leading(rail_unread(
                        div()
                            .relative()
                            .size(px(TILE_SIZE))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::MessageCircle.render(theme.text, 24.)),
                        Some(direct_unread).filter(|n| *n > 0),
                        theme,
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_home(false, cx);
                    })),
            );
        let mut pinned_buttons = Vec::with_capacity(pins.len());
        for (channel, peer, unread, snapshot) in pins {
            let id = channel.id.clone();
            let name = home_messages::label(channel, snapshot);
            let url = peer.and_then(|user| home_messages::avatar_url(user, autumn));
            let image = self
                .images
                .update(cx, |images, cx| images.get(url.as_deref(), 80, cx));
            let avatar_name = peer
                .map_or(name.as_str(), home_messages::user_name)
                .to_owned();
            let online = peer.is_some_and(|user| user.online);
            let presence = peer
                .and_then(ClientUser::displayed_presence)
                .map(str::to_owned);
            let mobile = peer.is_some_and(|user| user.mobile_online);
            let avatar = move || {
                let avatar = stonks_ui::components::presence_avatar_with_device(
                    &theme,
                    &avatar_name,
                    online,
                    presence.as_deref(),
                    mobile,
                    image.clone(),
                );
                rail_unread(div().relative().child(avatar), unread, theme)
            };
            let click_id = id.clone();
            let button = Button::new(
                ElementId::Name(format!("rail-conversation-{id}").into()),
                theme,
            )
            .variant(ButtonVariant::Rail)
            .tooltip(name.clone())
            .accessibility_label(name)
            .selected(self.home && self.selected_channel.as_ref() == Some(&id))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !cx.has_active_drag() {
                    this.open_home_conversation(click_id.clone(), cx);
                }
            }));
            pinned_buttons.push(RailTile::new(id, button, avatar));
        }
        let rail = rail
            .when(!pinned_buttons.is_empty(), |rail| {
                rail.child(RailList {
                    section: RailSection::Pins,
                    items: pinned_buttons,
                    shell: cx.weak_entity(),
                    scope: scope.clone(),
                    ready,
                    theme,
                })
            })
            .child(div().w(px(30.)).h(px(1.)).flex_shrink_0().bg(theme.outline));
        let mut server_buttons = Vec::with_capacity(servers.len());
        for server in servers {
            let (unread, voice_activity) = snapshot.map_or((0, false), |snapshot| {
                let preferences = &self.notifications.read(cx).saved;
                let session = self.session.read(cx);
                let voice = self.voice.read(cx);
                (
                    server_unread_count(snapshot, &server.id, preferences, now, |id| {
                        session.can_view_channel(id)
                    }),
                    server_has_voice_activity(snapshot, server, |id| {
                        voice.active(id)
                            && voice.roster_state().is_none_or(|state| {
                                state.phase != VoicePhase::Disconnected && state.error.is_none()
                            })
                    }),
                )
            });
            let id = server.id.clone();
            let url = server
                .icon
                .as_ref()
                .and_then(|file| stonks_core::media::file_url(autumn, &file.tag, &file.id));
            let image = self
                .images
                .update(cx, |images, cx| images.get(url.as_deref(), 80, cx));
            let name = server.name.clone();
            let icon = move || {
                rail_unread(
                    div().relative().child(stonks_ui::components::avatar(
                        &theme,
                        &name,
                        TILE_SIZE,
                        image.clone(),
                    )),
                    Some(unread).filter(|&unread| unread > 0),
                    theme,
                )
                .when(voice_activity, |icon| {
                    icon.child(
                        rail_badge(theme)
                            .right(px(-3.))
                            .bottom(px(-3.))
                            .w(px(18.))
                            .bg(theme.surface_selected)
                            .child(Icon::RailVoice.render_stroke(theme.text, 11., 1.8)),
                    )
                })
            };
            let click_id = id.clone();
            let button = Button::new(ElementId::Name(format!("server-{id}").into()), theme)
                .variant(ButtonVariant::Rail)
                .selected(active_server.is_some_and(|active| active.id == id))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !cx.has_active_drag() {
                        this.select_server(click_id.clone(), cx);
                    }
                }));
            server_buttons.push(RailTile::new(id, button, icon));
        }
        let displayed_presence = user.and_then(ClientUser::displayed_presence);
        let automatically_away = user.is_some_and(ClientUser::is_automatically_away);
        rail.child(RailList {
            section: RailSection::Servers,
            items: server_buttons,
            shell: cx.weak_entity(),
            scope,
            ready,
            theme,
        })
        .child(
            Button::new("rail-account", theme)
                .variant(ButtonVariant::Rail)
                .accessibility_label(t("accountPresence.menu.account"))
                .tooltip(self.account_presence.tooltip(automatically_away))
                .leading(stonks_ui::components::presence_avatar_with_device(
                    &theme,
                    user.map(|u| u.username.as_str()).unwrap_or("?"),
                    user.is_some(),
                    displayed_presence,
                    false, // This account avatar is rendered by the connected desktop client.
                    own_image,
                ))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_account_settings(window, cx);
                }))
                .on_right_click(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.open_account_presence_menu(event.position, window, cx);
                })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        destination, projected_index, server_has_voice_activity, server_unread_count, target_at,
        unread_label, Insertion, RailItem, RailSection,
    };
    use serde_json::json;
    use stonks_core::channel_preferences::{Change, ChannelPreferences, NotificationMode};
    use stonks_core::connection::{AppSnapshot, ClientServer};

    fn snapshot() -> AppSnapshot {
        AppSnapshot {
            current_user: serde_json::from_value(json!({"_id":"me","username":"me"})).unwrap(),
            users: vec![],
            servers: vec![],
            channels: vec![],
            members: vec![],
            unreads: vec![],
            voice_states: vec![],
        }
    }

    #[test]
    fn rail_drop_targets_accept_only_other_items_in_the_same_section_and_scope() {
        let source = RailItem {
            shell: 1.into(),
            scope: ("deployment".into(), "account".into()),
            section: RailSection::Pins,
            id: "source".into(),
        };
        let mut target = RailItem {
            id: "target".into(),
            ..source.clone()
        };
        assert!(!source.accepts(&source));
        assert!(target.accepts(&source));
        target.section = RailSection::Servers;
        assert!(!target.accepts(&source));
        target.section = RailSection::Pins;
        target.scope.1 = "other-account".into();
        assert!(!target.accepts(&source));
        target.scope = source.scope.clone();
        target.scope.0 = "other-deployment".into();
        assert!(!target.accepts(&source));
        target.scope = source.scope.clone();
        target.shell = 2.into();
        assert!(!target.accepts(&source));
    }

    #[test]
    fn rail_projection_shifts_only_tiles_between_source_and_destination() {
        let down = destination(0, 2, Insertion::After);
        assert_eq!(down, 2);
        assert_eq!(
            [0, 1, 2, 3].map(|i| projected_index(i, 0, down)),
            [2, 0, 1, 3]
        );
        let up = destination(3, 1, Insertion::Before);
        assert_eq!(up, 1);
        assert_eq!(
            [0, 1, 2, 3].map(|i| projected_index(i, 3, up)),
            [0, 2, 3, 1]
        );
    }

    #[test]
    fn rail_target_geometry_uses_unshifted_tiles() {
        assert!(target_at(9., 2, 10.) == Some((0, Insertion::Before)));
        assert!(target_at(36., 2, 10.) == Some((0, Insertion::After)));
        assert!(target_at(53., 2, 10.) == Some((1, Insertion::Before)));
        assert!(target_at(94., 2, 10.).is_none());
        assert!(target_at(0., 0, 10.).is_none());
    }

    #[test]
    fn rail_counts_unread_viewable_unmuted_channels_not_mentions() {
        let mut snapshot = snapshot();
        snapshot.channels = serde_json::from_value(json!([
            {"_id":"unread","channel_type":"TextChannel","server":"s","last_message_id":"b"},
            {"_id":"muted","channel_type":"TextChannel","server":"s","last_message_id":"b"},
            {"_id":"hidden","channel_type":"TextChannel","server":"s","last_message_id":"b"},
            {"_id":"read","channel_type":"TextChannel","server":"s","last_message_id":"b"},
            {"_id":"elsewhere","channel_type":"TextChannel","server":"other","last_message_id":"b"}
        ]))
        .unwrap();
        snapshot.unreads = serde_json::from_value(json!([
            {"_id":{"channel":"unread","user":"me"},"last_id":"a","mentions":["b","c"]},
            {"_id":{"channel":"read","user":"me"},"last_id":"b","mentions":["c"]}
        ]))
        .unwrap();
        let mut prefs = ChannelPreferences::default();
        prefs.apply("muted", Change::Mute(Some(Some(100))));
        prefs.apply(
            "unread",
            Change::Notifications(Some(NotificationMode::None)),
        );
        let count = |now| server_unread_count(&snapshot, "s", &prefs, now, |id| id != "hidden");
        assert_eq!(count(99), 1);
        assert_eq!(count(100), 2);
        assert_eq!(unread_label(0), None);
        assert_eq!(unread_label(9).as_deref(), Some("9"));
        assert_eq!(unread_label(10).as_deref(), Some("9+"));
    }

    #[test]
    fn rail_shows_gateway_voice_even_when_only_the_same_account_is_connected() {
        let mut snapshot = snapshot();
        let server: ClientServer = serde_json::from_value(json!({
            "_id":"s","name":"Server","owner":"me","channels":["room"]
        }))
        .unwrap();
        snapshot.voice_states = serde_json::from_value(json!([
            {"id":"room","participants":[{"id":"me"}]},
            {"id":"other-room","participants":[{"id":"other"}]}
        ]))
        .unwrap();
        assert!(server_has_voice_activity(&snapshot, &server, |_| false));
        assert!(server_has_voice_activity(&snapshot, &server, |id| id == "room"));
        snapshot.voice_states[0].participants[0].id = "other".into();
        assert!(server_has_voice_activity(&snapshot, &server, |_| false));
        snapshot.voice_states.clear();
        assert!(!server_has_voice_activity(&snapshot, &server, |_| false));
        assert!(server_has_voice_activity(&snapshot, &server, |id| id == "room"));
    }
}
