//! Attachment fullscreen owns a presentation window, not another media load.
//! Its frame, clock, seek, volume and controls all address the existing player.
use super::*;
use gpui_kit::base::FocusTrapElement;
use gpui_kit::prelude::FluentBuilder;
use std::{cell::Cell, rc::Rc};

pub(super) struct FullscreenWindow {
    request: Rc<WindowRequest>,
    opening: Option<Task<()>>,
}

#[derive(Clone, Copy)]
enum OpenState<H> {
    Pending,
    Built(H),
    Cancelled,
}

struct WindowRequest<H = AnyWindowHandle>(Cell<OpenState<H>>);

impl<H: Copy> WindowRequest<H> {
    fn new() -> Self {
        Self(Cell::new(OpenState::Pending))
    }

    fn record_window(&self, handle: H) -> bool {
        if !matches!(self.0.get(), OpenState::Pending) {
            return false;
        }
        self.0.set(OpenState::Built(handle));
        true
    }

    fn handle(&self) -> Option<H> {
        match self.0.get() {
            OpenState::Built(handle) => Some(handle),
            _ => None,
        }
    }

    fn cancel(&self) -> Option<H> {
        match self.0.replace(OpenState::Cancelled) {
            OpenState::Built(handle) => Some(handle),
            _ => None,
        }
    }
}

pub(super) struct VideoFullscreen {
    player: WeakEntity<MediaPlayer>,
    request: Rc<WindowRequest>,
    focus: FocusHandle,
    _player: Option<Subscription>,
}

fn remove_window(handle: AnyWindowHandle, cx: &mut App) {
    cx.defer(move |cx| {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
    });
}

pub(super) fn release_window(player: &mut MediaPlayer, cx: &mut App) {
    if let Some(owner) = player.fullscreen.take() {
        // The builder can run before the open task yields its result. Close
        // that window too, rather than just dropping the still-pending task.
        if let Some(handle) = owner.request.cancel() {
            remove_window(handle, cx);
        }
    }
}

fn build_view(
    player: WeakEntity<MediaPlayer>,
    request: Rc<WindowRequest>,
    opener: AnyWindowHandle,
    previous: Option<WeakFocusHandle>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<VideoFullscreen> {
    let live = request.record_window(window.window_handle());
    if !live {
        remove_window(window.window_handle(), cx);
    }
    cx.new(|cx| {
        let focus = cx.focus_handle();
        let mut observation = None;
        if live {
            focus.focus(window, cx);
            observation = player
                .upgrade()
                .map(|player| cx.observe(&player, |_, _, cx| cx.notify()));
            let player = player.clone();
            let request = request.clone();
            cx.on_release(move |_, cx| {
                cx.defer(move |cx| {
                    let restore = player
                        .update(cx, |player, cx| {
                            if !player.owns_fullscreen(&request) {
                                return false;
                            }
                            player.fullscreen = None;
                            cx.notify();
                            true
                        })
                        .unwrap_or(false);
                    if restore {
                        let _ = opener.update(cx, |_, window, cx| {
                            window.activate_window();
                            if let Some(focus) = previous.and_then(|focus| focus.upgrade()) {
                                focus.focus(window, cx);
                            }
                        });
                    }
                });
            })
            .detach();
        }
        VideoFullscreen {
            player,
            request,
            focus,
            _player: observation,
        }
    })
}

impl MediaPlayer {
    fn can_open_fullscreen(&self) -> bool {
        self.enabled && self.spec.kind == MediaKind::Video && self.current.frame.is_some()
    }

    fn owns_fullscreen(&self, request: &Rc<WindowRequest>) -> bool {
        self.fullscreen
            .as_ref()
            .is_some_and(|owner| Rc::ptr_eq(&owner.request, request))
    }

    pub(super) fn open_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_fullscreen() {
            return;
        }
        if let Some(owner) = &self.fullscreen {
            if owner.opening.is_none() {
                let request = owner.request.clone();
                cx.defer(move |cx| {
                    if let Some(handle) = request.handle() {
                        let _ = handle.update(cx, |_, window, _| window.activate_window());
                    }
                });
            }
            return;
        }
        let opener = window.window_handle();
        let previous = window.focused(cx).map(|focus| focus.downgrade());
        let display = window.display(cx);
        let bounds = display
            .as_ref()
            .map(|display| display.bounds())
            .unwrap_or_else(|| window.bounds());
        let options = WindowOptions {
            app_id: Some("stonks-chat-gpui".into()),
            window_bounds: Some(WindowBounds::Fullscreen(bounds)),
            display_id: display.map(|display| display.id()),
            window_decorations: Some(WindowDecorations::Client),
            titlebar: None,
            // A cancelled request can reach the builder before task cancellation propagates.
            focus: false,
            is_movable: false,
            is_minimizable: false,
            ..Default::default()
        };
        let request = Rc::new(WindowRequest::new());
        let completion = request.clone();
        let opening = cx.spawn(async move |player, cx| {
            let view_player = player.clone();
            let view_request = completion.clone();
            let opened = cx.update(|cx| {
                gpui_kit::open_window(options, cx, move |window, cx| {
                    build_view(view_player, view_request, opener, previous, window, cx)
                })
            });
            let opened = opened.await;
            cx.update(|cx| {
                let current = player
                    .update(cx, |player, cx| {
                        if !player.owns_fullscreen(&completion) {
                            return false;
                        }
                        let before = player.geometry();
                        if !player.can_open_fullscreen() {
                            player.close_fullscreen(cx);
                        } else if opened.is_ok() {
                            if let Some(owner) = &mut player.fullscreen {
                                owner.opening = None;
                            }
                            player.clear_fullscreen_error();
                        } else {
                            release_window(player, cx);
                            player.local_error =
                                Some(LocalError::Fullscreen(t("media.fullscreenFailed")));
                        }
                        if before != player.geometry() {
                            cx.emit(PlayerEvent::LayoutChanged);
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !current {
                    completion.cancel();
                }
                if let Ok((handle, _)) = opened {
                    if !current {
                        remove_window(handle, cx);
                    } else if completion.handle().is_some() {
                        let _ = handle.update(cx, |_, window, _| window.activate_window());
                    }
                }
            });
        });
        self.fullscreen = Some(FullscreenWindow {
            request,
            opening: Some(opening),
        });
    }

    fn clear_fullscreen_error(&mut self) {
        if matches!(self.local_error, Some(LocalError::Fullscreen(_))) {
            self.local_error = None;
        }
    }

    pub(super) fn close_fullscreen(&mut self, cx: &mut Context<Self>) {
        release_window(self, cx);
        self.clear_fullscreen_error();
        cx.notify();
    }

    pub(super) fn exit_fullscreen(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self
            .fullscreen
            .as_ref()
            .and_then(|owner| owner.request.handle())
        {
            // Keep ownership until the view is released, so a reset in the
            // meantime can still suppress returning focus to the opener.
            remove_window(handle, cx);
        }
    }
    pub(super) fn fullscreen_controls(
        &self,
        theme: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.controls(
            theme,
            true,
            true,
            f32::from(window.viewport_size().width),
            window,
            cx,
        )
    }
}
impl Render for VideoFullscreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.request.handle().is_none() {
            return div().into_any_element();
        }
        let Some(player) = self.player.upgrade() else {
            window.remove_window();
            return div().into_any_element();
        };
        let current = Theme::current(cx);
        let mut theme = Theme::dark();
        theme.accent = current.accent;
        theme.accent_text = current.accent_text;
        theme.focus = current.focus;
        theme.focus_ring = current.focus_ring;
        let frame = player.read(cx).current.frame.clone();
        let weak = player.downgrade();
        let controls = player.update(cx, |player, cx| {
            player.sync_sliders(window, cx);
            player.fullscreen_controls(theme, window, cx)
        });
        div()
            .id("video-fullscreen")
            .relative()
            .size_full()
            .bg(theme.media_surface)
            .text_color(theme.text)
            .font_family(stonks_ui::fonts::FAMILY)
            .role(Role::Dialog)
            .aria_label(t("media.fullscreenVideo"))
            .occlude()
            .capture_key_down(cx.listener(|_, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    window.remove_window();
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .when_some(frame, |stage, frame| {
                stage.child(
                    img(frame)
                        .id("fullscreen-video-frame")
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
            })
            .on_click(move |event, _, cx| {
                if event.click_count() == 2 {
                    weak.update(cx, |player, cx| player.exit_fullscreen(cx))
                        .ok();
                }
            })
            .child(
                div()
                    .id("fullscreen-controls")
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .px(px(theme.space4))
                    .py(px(theme.space2))
                    .bg(theme.media_chrome)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(controls),
            )
            .focus_trap("fullscreen-video-focus", &self.focus)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::WindowRequest;

    #[test]
    fn cancelled_request_rejects_a_late_builder() {
        let request = WindowRequest::new();
        assert_eq!(request.cancel(), None);
        assert!(!request.record_window(1));
        assert_eq!(request.handle(), None);
    }

    #[test]
    fn cancellation_takes_the_window_before_the_open_task_resolves() {
        let request = WindowRequest::new();
        assert!(request.record_window(1));
        assert!(!request.record_window(2));
        assert_eq!(request.cancel(), Some(1));
        assert_eq!(request.cancel(), None);
    }

    #[test]
    fn a_stale_request_cannot_replace_or_cancel_its_successor() {
        let old = WindowRequest::new();
        old.cancel();
        let current = WindowRequest::new();
        assert!(current.record_window(2));
        assert!(!old.record_window(1));
        assert_eq!(old.cancel(), None);
        assert_eq!(current.handle(), Some(2));
    }
}
