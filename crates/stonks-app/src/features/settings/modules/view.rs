use super::{playback_log, Module, Modules, Operation};
use gpui_kit::*;
use stonks_ui::{
    components::{settings_row, Button, ButtonVariant, UiAccordion, UiDialog},
    i18n::{t, t_vars},
    Theme,
};

#[derive(IntoElement)]
pub(super) struct Trigger(pub(super) Entity<Modules>);

impl RenderOnce for Trigger {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        window.use_keyed_state("desktop-modules-panel", cx, |_, cx| Panel::new(self.0, cx))
    }
}

#[derive(Default)]
struct Disclosure {
    youtube_installed: bool,
    finder_open: bool,
    youtube_open: bool,
}

impl Disclosure {
    fn update_youtube_installed(&mut self, installed: bool) {
        if self.youtube_installed != installed {
            self.youtube_open = installed;
            self.youtube_installed = installed;
        }
    }
}

struct Panel {
    modules: Entity<Modules>,
    disclosure: Disclosure,
    find_focus: FocusHandle,
    dialog_focus: FocusHandle,

    _subscriptions: [Subscription; 2],
}

impl Panel {
    fn new(modules: Entity<Modules>, cx: &mut Context<Self>) -> Self {
        let youtube_installed = modules.read(cx).status.youtube;
        let observe = cx.observe(&modules, |this, modules, cx| {
            this.disclosure
                .update_youtube_installed(modules.read(cx).status.youtube);
            cx.notify();
        });
        let entity = cx.weak_entity();
        // The Settings shell also handles Escape; a focused finder gets it first.
        let escape = cx.intercept_keystrokes(move |event, window, cx| {
            if event.keystroke.key == "escape" {
                let _ = entity.update(cx, |this, cx| {
                    if this.disclosure.finder_open && this.dialog_focus.contains_focused(window, cx)
                    {
                        this.close_finder(window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                });
            }
        });
        Self {
            modules,
            disclosure: Disclosure {
                youtube_installed,
                ..Disclosure::default()
            },
            find_focus: cx.focus_handle(),
            dialog_focus: cx.focus_handle(),

            _subscriptions: [observe, escape],
        }
    }

    fn open_finder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.disclosure.finder_open = true;
        self.dialog_focus.focus(window, cx);
        cx.notify();
    }

    fn close_finder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.disclosure.finder_open = false;
        self.find_focus.focus(window, cx);
        cx.notify();
    }

    fn finder(
        &self,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let dialog = UiDialog::new("modules-finder", theme, t("settings.modules.available"))
            .description(t("settings.modules.findDescription"))
            .width(620.)
            .viewport_inset(16.)
            .focus(&self.dialog_focus)
            .on_close(cx.listener(|this, _, window, cx| this.close_finder(window, cx)))
            .child(self.media_card(Module::Playback, theme, cx))
            .child(self.media_card(Module::Youtube, theme, cx));

        let viewport = window.viewport_size();
        deferred(
            anchored().position(point(px(0.), px(0.))).child(
                div()
                    .relative()
                    .w(viewport.width)
                    .h(viewport.height)
                    .child(dialog),
            ),
        )
        .with_priority(100)
    }

    fn media_card(&self, module: Module, theme: Theme, cx: &Context<Self>) -> Div {
        let modules = self.modules.read(cx);
        let (id, title_key, description_key) = match module {
            Module::Playback => (
                "finder-playback",
                "settings.modules.playback",
                "settings.modules.playbackDescription",
            ),
            Module::Youtube => (
                "finder-youtube",
                "settings.modules.youtube",
                "settings.modules.youtubeDescription",
            ),
        };
        let title = t(title_key);
        let mut description = t(description_key);
        if modules.status.youtube && module == Module::Playback {
            description.push(' ');
            description.push_str(&t("settings.modules.removeYoutubeFirst"));
        }
        let installed = modules.installed(module);
        let pending = modules.pending.filter(|(item, _)| *item == module);
        let status = status_key(pending.map(|(_, operation)| operation), installed);
        let operation = if installed {
            Operation::Uninstall
        } else {
            Operation::Install
        };
        let button = |id, label: String, operation| {
            Button::new(id, theme)
                .variant(ButtonVariant::Secondary)
                .accessibility_label(format!("{label}: {title}"))
                .label(label)
                .disabled(!modules.allows(module, operation))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.modules
                        .update(cx, |modules, cx| modules.apply(module, operation, cx));
                }))
        };
        let failure = modules.failure_for(module);
        catalog_card(
            theme,
            &title,
            &description,
            t(status),
            button((id, 0_u32), t(operation_key(operation)), operation),
            (!installed && failure.is_some()).then(|| {
                button(
                    (id, 1_u32),
                    t("settings.modules.removeFiles"),
                    Operation::Uninstall,
                )
            }),
            failure,
        )
    }
}

impl Render for Panel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let modules = self.modules.read(cx);
        let mut section = div()
            .flex()
            .flex_col()
            .min_w_0()
            .gap(px(theme.space2))
            .mt(px(theme.space6))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_weight(FontWeight::BOLD)
                            .text_size(px(theme.font_size_sm))
                            .text_color(theme.text_muted)
                            .child(t("settings.modules.title").to_uppercase()),
                    )
                    .child(
                        Button::new("modules-find", theme)
                            .variant(ButtonVariant::Secondary)
                            .label(t("settings.modules.find"))
                            .track_focus(&self.find_focus)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_finder(window, cx)),
                            ),
                    ),
            );
        if modules.status.playback {
            section = section.child(settings_row(
                &theme,
                &t("settings.modules.playback"),
                &t("settings.modules.playbackDescription"),
                hint(theme, t("settings.modules.installed")),
            ));
        }
        if modules.status.youtube {
            let mut accordion = UiAccordion::new(
                "desktop-module-youtube",
                theme,
                t("settings.modules.youtube"),
            )
            .subtitle(t("settings.modules.installed"))
            .open(self.disclosure.youtube_open)
            .on_toggle(cx.listener(|this, _, _, cx| {
                this.disclosure.youtube_open = !this.disclosure.youtube_open;
                cx.notify();
            }));
            if self.disclosure.youtube_open {
                accordion = accordion.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(theme.space3))
                        .child(
                            div()
                                .text_size(px(theme.font_size_sm))
                                .text_color(theme.text_muted)
                                .child(t("settings.modules.youtubeDescription")),
                        )
                        .child(playback_log::view(theme)),
                );
            }
            section = section.child(accordion);
        }

        if modules.status.youtube && !modules.status.playback {
            section = section.child(
                div()
                    .text_size(px(theme.font_size_sm))
                    .text_color(theme.danger)
                    .child(t("settings.modules.removeYoutubeFirst")),
            );
        }
        if !modules.downloads {
            section = section.child(
                div()
                    .text_size(px(theme.font_size_sm))
                    .text_color(theme.text_muted)
                    .child(t("settings.modules.downloadsUnavailable")),
            );
        }
        if self.disclosure.finder_open {
            section = section.child(self.finder(theme, window, cx));
        }
        section
    }
}

fn operation_key(operation: Operation) -> &'static str {
    match operation {
        Operation::Install => "settings.modules.install",
        Operation::Uninstall => "settings.modules.uninstall",
    }
}

fn status_key(pending: Option<Operation>, installed: bool) -> &'static str {
    match pending {
        Some(Operation::Install) => "settings.modules.installing",
        Some(Operation::Uninstall) => "settings.modules.uninstalling",
        None if installed => "settings.modules.installed",
        None => "settings.modules.notInstalled",
    }
}

fn hint(theme: Theme, text: String) -> Div {
    div()
        .text_color(theme.text_muted)
        .text_size(px(theme.font_size_xs))
        .child(text)
}

fn catalog_card(
    theme: Theme,
    title: &str,
    description: &str,
    status: String,
    action: Button,
    cleanup: Option<Button>,
    failure: Option<&str>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(theme.space1))
        .child(settings_row(
            &theme,
            title,
            description,
            div()
                .flex()
                .flex_col()
                .items_end()
                .gap(px(theme.space1))
                .child(hint(theme, status))
                .child(action)
                .children(cleanup),
        ))
        .children(failure.map(|error| {
            div()
                .text_color(theme.danger)
                .text_size(px(theme.font_size_sm))
                .child(t_vars("settings.modules.failed", &[("error", error)]))
        }))
}

#[cfg(test)]
mod tests {
    use super::Disclosure;

    #[test]
    fn modules_youtube_accordion_updates_without_closing_the_finder() {
        let mut state = Disclosure {
            finder_open: true,
            ..Disclosure::default()
        };
        state.update_youtube_installed(true);
        assert!(state.finder_open && state.youtube_open);

        state.youtube_open = false;
        state.update_youtube_installed(true);
        assert!(state.finder_open && !state.youtube_open);

        state.youtube_open = true;
        state.update_youtube_installed(false);
        assert!(state.finder_open && !state.youtube_open);
    }
}
