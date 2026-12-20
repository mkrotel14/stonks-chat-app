//! Drag sources and drop targets for the channel Explorer.
use super::super::{interactions::MenuAction, *};
use super::view::ChannelRowVisual;
use gpui_kit::base::motion::{transition, Transition};
use gpui_kit::{PromptButton, PromptLevel};
use std::{cell::Cell, future::Future, rc::Rc, time::Duration};
use stonks_core::{
    channel_actions::MANAGE_CHANNEL,
    connection::{ClientChannel, ClientServer},
    http::AuthenticatedContext,
    server_settings::{delete_category, move_channel, ChannelDropTarget, ChannelMove},
};
use stonks_ui::components::UiCloseButton;

#[derive(Default)]
struct SaveState {
    pending: bool,
    error: Option<String>,
    preview: Option<WeakEntity<ChannelPreview>>,
}

pub(super) struct ChannelOrder {
    server: String,
    account: Arc<AuthenticatedContext>,
    save: Entity<SaveState>,
    pending: bool,
    presentation: Option<DragPresentation>,
}

#[derive(Clone)]
pub(in crate::features::shell) struct CategoryDeletion {
    server: String,
    id: String,
    title: String,
    account: Arc<AuthenticatedContext>,
    save: Entity<SaveState>,
}

impl CategoryDeletion {
    pub(in crate::features::shell) fn confirm(
        self,
        window: &mut Window,
        cx: &mut Context<ShellView>,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Delete category ‘{}’?", self.title),
            Some("Its channels and messages will stay intact. The channels will appear at the top level."),
            &[PromptButton::cancel(t("common.cancel")), PromptButton::new("Delete category")],
            cx,
        );
        cx.spawn(async move |shell, cx| {
            if matches!(answer.await, Ok(1)) {
                let _ = shell.update(cx, |shell, cx| self.perform(shell, cx));
            }
        })
        .detach();
    }

    fn perform(self, shell: &ShellView, cx: &mut Context<ShellView>) {
        if self.save.read(cx).pending
            || !shell.can_order_channels(&self.server, cx)
            || !shell.policy.is_authenticated_context_current(&self.account)
        {
            return;
        }
        let policy = shell.policy.clone();
        let request_policy = policy.clone();
        let account = self.account;
        let request_account = account.clone();
        let manager = shell.session.read(cx).authorization();
        let (server, id) = (self.server, self.id);
        save_layout(
            self.save,
            policy,
            account,
            "Could not delete category",
            async move {
                delete_category(&request_policy, &request_account, &manager, &server, &id).await
            },
            cx,
        );
    }
}

struct ChannelDrag {
    scope: EntityId,
    server: String,
    account: Arc<AuthenticatedContext>,
    channel: String,
    category: Option<String>,
}

impl ChannelDrag {
    fn accepts(&self, scope: EntityId, target: &ChannelDropTarget) -> bool {
        self.scope == scope && accepts_target(&self.channel, self.category.is_some(), target)
    }
}

fn accepts_target(channel: &str, categorized: bool, target: &ChannelDropTarget) -> bool {
    match target {
        ChannelDropTarget::Uncategorized => categorized,
        ChannelDropTarget::CategoryEnd(_) => true,
        ChannelDropTarget::Relative { anchor, .. } => anchor != channel,
    }
}

#[derive(Clone)]
struct DragSource {
    channel: String,
    categorized: bool,
    size: Size<Pixels>,
}

type MeasuredArea = Rc<Cell<Option<Bounds<Pixels>>>>;

struct DragPresentation {
    source: DragSource,
    source_opacity: f32,
    destination: MeasuredArea,
}

struct ChannelPreview {
    account: Arc<AuthenticatedContext>,
    source: DragSource,
    visual: ChannelRowVisual,
    theme: Theme,
}

impl Render for ChannelPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .w(self.source.size.width)
            .h(self.source.size.height)
            .rounded(px(self.theme.radius_sm))
            .bg(self.theme.surface_interactive)
            .shadow(vec![BoxShadow {
                color: self.theme.shadow_md.color.into(),
                offset: point(px(0.), px(self.theme.shadow_md.dy)),
                blur_radius: px(self.theme.shadow_md.blur),
                spread_radius: px(0.),
                inset: false,
            }])
            .child(self.visual.button("channel-drag-preview", self.theme))
    }
}

#[derive(Clone, Copy)]
enum InsertSide {
    Before,
    After,
}

fn insertion_slot(area: Bounds<Pixels>, height: Pixels, side: InsertSide) -> Bounds<Pixels> {
    // Paint at the insertion edge without moving the row hitboxes under the pointer.
    let y = match side {
        InsertSide::Before => area.top() - px(1.5) - height,
        InsertSide::After => area.bottom() + px(1.5),
    };
    bounds(point(area.left(), y), size(area.size.width, height))
}

fn measure_area(area: MeasuredArea) -> impl IntoElement {
    canvas(move |bounds, _, _| area.set(Some(bounds)), |_, _, _, _| {})
        .absolute()
        .inset_0()
}

impl ChannelOrder {
    pub(super) fn new(
        shell: &ShellView,
        server: &ClientServer,
        window: &mut Window,
        cx: &mut Context<ShellView>,
    ) -> Option<Self> {
        if server.categories.is_empty() || !shell.can_order_channels(&server.id, cx) {
            return None;
        }
        let (_, account) = shell.session.read(cx).account_context()?;
        let save = window.use_keyed_state(
            ElementId::Name(format!("channel-order-{}", server.id).into()),
            cx,
            |_, _| SaveState::default(),
        );
        let state = save.read(cx);
        let pending = state.pending;
        // GPUI owns the strong preview handle for the life of this drag. A rail
        // or file drag must not open a slot, even if the sidebar stayed mounted.
        let source = state
            .preview
            .as_ref()
            .filter(|_| !pending && cx.has_active_drag())
            .and_then(WeakEntity::upgrade)
            .map(|preview| preview.read(cx))
            .filter(|preview| {
                shell
                    .policy
                    .is_authenticated_context_current(&preview.account)
            })
            .map(|preview| preview.source.clone());
        let dim = transition(
            ElementId::from(("channel-order-dim", save.entity_id())),
            if source.is_some() { 1.0_f32 } else { 0.0 },
            Transition::new(Duration::from_millis(110)),
            window,
            cx,
        );
        Some(Self {
            server: server.id.clone(),
            account: Arc::new(account),
            save,
            pending,
            presentation: source.map(|source| DragPresentation {
                source,
                source_opacity: 1. - 0.75 * dim.clamp(0., 1.),
                destination: MeasuredArea::default(),
            }),
        })
    }

    pub(super) fn row(
        &self,
        button: Button,
        visual: ChannelRowVisual,
        channel: &ClientChannel,
        category: Option<&str>,
        participants: Option<AnyElement>,
        theme: Theme,
        cx: &mut Context<ShellView>,
    ) -> Div {
        if self.pending || !can_drag_channel(channel, &self.server) {
            return div().child(button).children(participants);
        }
        let drag = ChannelDrag {
            scope: self.save.entity_id(),
            server: self.server.clone(),
            account: self.account.clone(),
            channel: channel.id.clone(),
            category: category.map(str::to_owned),
        };
        let dimensions = Rc::<Cell<Size<Pixels>>>::default();
        let button_size = dimensions.clone();
        let save = self.save.clone();
        let mut row = div()
            .on_children_prepainted(move |children, _, _| {
                if let Some(button) = children.first() {
                    button_size.set(button.size);
                }
            })
            .id(ElementId::Name(
                format!("channel-drag-{}", channel.id).into(),
            ))
            .relative()
            .cursor_grab()
            .on_drag(drag, move |drag, _, _, cx| {
                let preview = cx.new(|_| ChannelPreview {
                    account: drag.account.clone(),
                    source: DragSource {
                        channel: drag.channel.clone(),
                        categorized: drag.category.is_some(),
                        size: dimensions.get(),
                    },
                    visual: visual.clone(),
                    theme,
                });
                save.update(cx, |state, cx| {
                    state.preview = Some(preview.downgrade());
                    cx.notify();
                });
                preview
            })
            .child(button);
        let area = MeasuredArea::default();
        if let Some(category) = category {
            // The non-occluding targets stay at the button's two halves. The
            // placeholder uses the full row, including any voice participants.
            for (after, side) in [(false, InsertSide::Before), (true, InsertSide::After)] {
                let half = div().absolute().left_0().right_0().h(relative(0.5));
                let half = if after { half.bottom_0() } else { half.top_0() };
                let mark = self.mark_destination(side, &area);
                row = row.child(self.drop_target(
                    half,
                    ChannelDropTarget::Relative {
                        category: category.to_owned(),
                        anchor: channel.id.clone(),
                        after,
                    },
                    move |style| mark(style).bg(theme.accent.alpha(0.13)),
                    cx,
                ));
            }
        }
        let opacity = self
            .presentation
            .as_ref()
            .filter(|drag| drag.source.channel == channel.id)
            .map_or(1., |drag| drag.source_opacity);
        div()
            .relative()
            .opacity(opacity)
            .child(row)
            .children(participants)
            .when(category.is_some() && self.presentation.is_some(), |row| {
                row.child(measure_area(area))
            })
    }

    pub(super) fn category(
        &self,
        header: Div,
        rows: Option<AnyElement>,
        category: &stonks_core::connection::ClientCategory,
        theme: Theme,
        cx: &mut Context<ShellView>,
    ) -> Div {
        let deletion = CategoryDeletion {
            server: self.server.clone(),
            id: category.id.clone(),
            title: category.title.replace(['\r', '\n'], " "),
            account: self.account.clone(),
            save: self.save.clone(),
        };
        let header = header.on_mouse_down(
            MouseButton::Right,
            cx.listener(move |shell, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                if deletion.save.read(cx).pending || !shell.can_order_channels(&deletion.server, cx)
                {
                    return;
                }
                shell.menu_actions.clear();
                let entry = shell
                    .item(
                        MenuAction::DeleteCategory(deletion.clone()),
                        "Delete category",
                    )
                    .danger();
                shell.context_menu.update(cx, |menu, cx| {
                    menu.open(event.position, vec![entry], window, cx)
                });
                cx.notify();
            }),
        );
        let area = MeasuredArea::default();
        let header = if self.pending {
            header
        } else {
            let mark = self.mark_destination(InsertSide::After, &area);
            header.relative().child(self.drop_target(
                div().absolute().inset_0().rounded(px(theme.radius_sm)),
                ChannelDropTarget::CategoryEnd(category.id.clone()),
                move |style| mark(style).bg(theme.accent.alpha(0.20)),
                cx,
            ))
        };
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .child(header)
            .children(rows)
            .when(self.presentation.is_some(), |section| {
                section.child(measure_area(area))
            })
    }

    pub(super) fn loose_slot(&self, theme: Theme, cx: &mut Context<ShellView>) -> Option<Div> {
        let drag = self
            .presentation
            .as_ref()
            .filter(|drag| drag.source.categorized)?;
        Some(
            self.drop_target(
                div()
                    .flex_shrink_0()
                    .h(drag.source.size.height)
                    .mx(px(theme.space2))
                    .rounded(px(theme.radius_sm))
                    .border_1()
                    .border_color(theme.outline)
                    .bg(theme.surface_interactive),
                ChannelDropTarget::Uncategorized,
                move |style| style.bg(theme.surface_selected).border_color(theme.accent),
                cx,
            ),
        )
    }

    fn mark_destination(
        &self,
        side: InsertSide,
        area: &MeasuredArea,
    ) -> impl Fn(StyleRefinement) -> StyleRefinement + 'static {
        let marker = self.presentation.as_ref().map(|drag| {
            (
                drag.destination.clone(),
                area.clone(),
                drag.source.size.height,
            )
        });
        move |style| {
            if let Some((destination, area, height)) = &marker {
                if let Some(area) = area.get() {
                    destination.set(Some(insertion_slot(area, *height, side)));
                }
            }
            style
        }
    }

    pub(super) fn destination_preview(&self, theme: Theme) -> Option<impl IntoElement> {
        let destination = self.presentation.as_ref()?.destination.clone();
        // Paint after the rows, inside the scroll clip but without a hitbox of
        // its own. This can overlap a neighbor without stealing its target.
        Some(
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    if let Some(slot) = destination.take() {
                        window.paint_quad(quad(
                            slot,
                            px(theme.radius_sm),
                            theme.surface_selected.alpha(0.6),
                            px(1.5),
                            theme.accent,
                            Default::default(),
                        ));
                    }
                },
            )
            .absolute()
            .inset_0(),
        )
    }

    fn drop_target(
        &self,
        element: Div,
        target: ChannelDropTarget,
        highlight: impl Fn(StyleRefinement) -> StyleRefinement + 'static,
        cx: &mut Context<ShellView>,
    ) -> Div {
        let scope = self.save.entity_id();
        let hover_target = target.clone();
        let save = self.save.clone();
        element
            .drag_over::<ChannelDrag>(move |style, drag, _, _| {
                if drag.accepts(scope, &hover_target) {
                    highlight(style)
                } else {
                    style
                }
            })
            .on_drop(cx.listener(move |shell, drag: &ChannelDrag, _, cx| {
                if drag.accepts(scope, &target) {
                    shell.drop_channel(drag, &target, &save, cx);
                }
            }))
    }

    pub(super) fn feedback(&self, theme: Theme, cx: &App) -> Option<Div> {
        let feedback = div()
            .flex()
            .items_center()
            .gap(px(theme.space2))
            .px(px(theme.space2))
            .text_size(px(theme.font_size_xs))
            .text_color(theme.text_muted);
        if self.pending {
            return Some(feedback.child(t("serverSettings.saving")));
        }
        let error = self.save.read(cx).error.clone()?;
        let save = self.save.clone();
        Some(feedback.child(div().flex_1().min_w_0().child(error)).child(
            UiCloseButton::new("channel-order-dismiss", theme).on_click(move |_, _, cx| {
                save.update(cx, |save, cx| {
                    save.error = None;
                    cx.notify();
                });
            }),
        ))
    }
}

fn can_drag_channel(channel: &ClientChannel, server: &str) -> bool {
    channel.server.as_deref() == Some(server)
        && matches!(
            channel.channel_type.as_str(),
            "TextChannel" | "VoiceChannel"
        )
}

impl ShellView {
    fn can_order_channels(&self, server: &str, cx: &App) -> bool {
        !self.home
            && self.settings.is_none()
            && self.selected_server.as_deref() == Some(server)
            && self
                .session
                .read(cx)
                .can_server_permission(server, MANAGE_CHANNEL)
    }

    fn drop_channel(
        &mut self,
        drag: &ChannelDrag,
        target: &ChannelDropTarget,
        save: &Entity<SaveState>,
        cx: &mut Context<Self>,
    ) {
        if save.read(cx).pending
            || !self.can_order_channels(&drag.server, cx)
            || !self.policy.is_authenticated_context_current(&drag.account)
        {
            return;
        }
        let session = self.session.read(cx);
        if !session.can_view_channel(&drag.channel)
            || !session.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.channels.iter().any(|channel| {
                    channel.id == drag.channel && can_drag_channel(channel, &drag.server)
                })
            })
        {
            return;
        }
        let manager = session.authorization();
        let policy = self.policy.clone();
        let account = drag.account.clone();
        let server = drag.server.clone();
        let movement = ChannelMove {
            channel: drag.channel.clone(),
            from_category: drag.category.clone(),
            target: target.clone(),
        };
        let request_policy = policy.clone();
        let request_account = account.clone();
        save_layout(
            save.clone(),
            policy,
            account,
            "Could not move channel",
            async move {
                move_channel(
                    &request_policy,
                    &request_account,
                    &manager,
                    &server,
                    &movement,
                )
                .await
            },
            cx,
        );
    }
}

fn save_layout(
    save: Entity<SaveState>,
    policy: Arc<stonks_core::http::HttpPolicy>,
    account: Arc<AuthenticatedContext>,
    failure: &'static str,
    request: impl Future<Output = Result<(), stonks_core::error::CommandError>> + Send + 'static,
    cx: &mut Context<ShellView>,
) {
    save.update(cx, |state, cx| {
        state.pending = true;
        state.error = None;
        cx.notify();
    });
    cx.spawn(async move |_, cx| {
        let result = crate::runtime::spawn_core(request).await;
        save.update(cx, |state, cx| {
            state.pending = false;
            // ServerUpdate, not the REST response, drives the visible order.
            if policy.is_authenticated_context_current(&account) {
                state.error = result.err().map(|error| format!("{failure}: {error}"));
            }
            cx.notify();
        })
    })
    .detach();
}
