use crate::preferences::NativePreferences;
use gpui_kit::*;
use stonks_core::shared_media::diagnostics;
use stonks_ui::{
    components::{Button, ButtonVariant, UiDialog},
    i18n::t,
    Theme,
};

pub(super) fn enabled(cx: &App) -> bool {
    cx.try_global::<NativePreferences>()
        .is_some_and(|prefs| prefs.saved.developer_mode)
}

#[derive(IntoElement)]
pub(super) struct Trigger;

impl RenderOnce for Trigger {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // Unlike module operations, the snapshot belongs to this Settings page instance.
        window.use_keyed_state("desktop-module-playback-log", cx, |_, cx| {
            PlaybackLog::new(cx)
        })
    }
}

struct PlaybackLog {
    snapshot: Option<SharedString>,
    trigger_focus: FocusHandle,
    dialog_focus: FocusHandle,
    _escape: Subscription,
}

impl PlaybackLog {
    fn new(cx: &mut Context<Self>) -> Self {
        let entity = cx.weak_entity();
        // Consume Escape before the shell's capture handler can dismiss Settings.
        let escape = cx.intercept_keystrokes(move |event, window, cx| {
            if event.keystroke.key == "escape" {
                let _ = entity.update(cx, |this, cx| {
                    if this.snapshot.is_some() && this.dialog_focus.contains_focused(window, cx) {
                        this.close(window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                });
            }
        });
        Self {
            snapshot: None,
            trigger_focus: cx.focus_handle(),
            dialog_focus: cx.focus_handle(),
            _escape: escape,
        }
    }

    fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if enabled(cx) {
            self.snapshot = Some(diagnostics::export().into());
            self.dialog_focus.focus(window, cx);
            cx.notify();
        }
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.snapshot = None;
        self.trigger_focus.focus(window, cx);
        cx.notify();
    }
}

impl Render for PlaybackLog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let mut view = div().child(
            Button::new("desktop-module-view-playback-log", theme)
                .variant(ButtonVariant::Secondary)
                .label(t("settings.modules.viewPlaybackLog"))
                .track_focus(&self.trigger_focus)
                .on_click(cx.listener(|this, _, window, cx| this.open(window, cx))),
        );
        if let Some(snapshot) = &self.snapshot {
            let viewport = window.viewport_size();
            let empty = snapshot.trim().is_empty();
            let dialog = UiDialog::new(
                "playback-log-dialog",
                theme,
                t("settings.modules.playbackLog"),
            )
            .width(680.)
            .viewport_inset(16.)
            .focus(&self.dialog_focus)
            .on_close(cx.listener(|this, _, window, cx| this.close(window, cx)))
            .child(
                div()
                    .id("playback-log-text")
                    .w_full()
                    .min_w_0()
                    .max_h(px(360.).min(viewport.height * 0.55))
                    .overflow_y_scroll()
                    .rounded(px(theme.radius_sm))
                    .bg(theme.canvas)
                    .p(px(theme.space3))
                    .font_family("monospace")
                    .text_size(px(theme.font_size_sm))
                    .line_height(relative(theme.line_height_normal))
                    .text_color(if empty { theme.text_muted } else { theme.text })
                    .child(if empty {
                        t("settings.modules.playbackLogEmpty").into()
                    } else {
                        snapshot.clone()
                    }),
            )
            .child(
                div().flex().justify_end().child(
                    Button::new("playback-log-copy", theme)
                        .variant(ButtonVariant::Secondary)
                        .label(t("messages.copy"))
                        .disabled(empty)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if enabled(cx) {
                                if let Some(snapshot) = &this.snapshot {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        snapshot.to_string(),
                                    ));
                                }
                            }
                        })),
                ),
            );
            view = view.child(
                deferred(
                    anchored().position(point(px(0.), px(0.))).child(
                        div()
                            .relative()
                            .w(viewport.width)
                            .h(viewport.height)
                            .child(dialog),
                    ),
                )
                .with_priority(100),
            );
        }
        view
    }
}
