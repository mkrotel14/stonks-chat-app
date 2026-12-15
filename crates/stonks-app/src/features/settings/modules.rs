//! Optional desktop modules. State outlives the settings overlay so it can be closed while work runs.
use crate::runtime::spawn_core;
use gpui_kit::*;
use stonks_core::shared_media::{self, Module, Status};
use stonks_ui::{
    components::{settings_row, settings_section, Button, ButtonVariant},
    i18n::{t, t_vars},
    Theme,
};

#[path = "modules/arma.rs"]
mod arma;
mod playback_log;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Install,
    Uninstall,
}

pub(in crate::features) struct Modules {
    status: Status,
    downloads: bool,
    pending: Option<(Module, Operation)>,
    failure: Option<(Module, String)>,
    arma: Option<Entity<arma::Setup>>,
}

struct SharedModules(Entity<Modules>);
impl Global for SharedModules {}

impl Modules {
    fn shared(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<SharedModules>()
            .map(|state| state.0.clone())
    }

    pub(in crate::features) fn prepare(cx: &mut App) -> Entity<Self> {
        if let Some(modules) = Self::shared(cx) {
            return modules;
        }
        let modules = cx.new(|_| Self {
            status: shared_media::status(),
            downloads: shared_media::downloads_configured(),
            pending: None,
            failure: None,
            arma: None,
        });
        cx.set_global(SharedModules(modules.clone()));
        modules
    }

    fn installed(&self, module: Module) -> bool {
        match module {
            Module::Playback => self.status.playback,
            Module::Youtube => self.status.youtube,
        }
    }

    fn allows(&self, module: Module, operation: Operation) -> bool {
        if self.pending.is_some() {
            return false;
        }
        match operation {
            Operation::Install => {
                self.downloads
                    && !self.installed(module)
                    && (module != Module::Youtube || self.status.playback)
            }
            // Status reports usable modules, not stale files. If an operation fails,
            // let the user clean up either module, even if it is no longer usable.
            Operation::Uninstall => {
                (self.installed(module) || self.failure.is_some())
                    && (module != Module::Playback || !self.status.youtube)
            }
        }
    }

    fn apply(&mut self, module: Module, operation: Operation, cx: &mut Context<Self>) {
        if !self.allows(module, operation) {
            return;
        }
        self.pending = Some((module, operation));
        if self
            .failure
            .as_ref()
            .is_some_and(|(failed, _)| *failed == module)
        {
            self.failure = None;
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (status, result) = spawn_core(async move {
                let result = match operation {
                    Operation::Install => shared_media::install(module).await,
                    Operation::Uninstall => shared_media::uninstall(module).await,
                };
                (shared_media::status(), result)
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                this.status = status;
                this.pending = None;
                if let Err(error) = result {
                    this.failure = Some((module, error));
                }
                cx.notify();
            });
        })
        .detach();
    }
}

pub(in crate::features) fn playback_available(cx: &App) -> bool {
    Modules::shared(cx).map_or_else(
        || shared_media::status().playback,
        |state| state.read(cx).status.playback,
    )
}

pub(super) fn render(user_id: Option<String>, window: &mut Window, cx: &mut App) -> Div {
    let Some(modules) = Modules::shared(cx) else {
        return div();
    };
    let setup = modules.update(cx, |modules, cx| {
        modules
            .arma
            .get_or_insert_with(|| cx.new(|cx| arma::Setup::new(window, cx)))
            .clone()
    });
    setup.update(cx, |setup, cx| {
        if setup.user_id != user_id {
            setup.user_id = user_id;
            cx.notify();
        }
    });
    div().child(modules).child(setup)
}

impl Render for Modules {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let developer_mode = playback_log::enabled(cx);
        let mut section = settings_section(&theme, &t("settings.modules.title"));
        let specs = [
            (
                Module::Playback,
                "desktop-module-playback",
                "settings.modules.playback",
                "settings.modules.playbackDescription",
            ),
            (
                Module::Youtube,
                "desktop-module-youtube",
                "settings.modules.youtube",
                "settings.modules.youtubeDescription",
            ),
        ];
        for (module, id, title, description) in specs {
            let installed = self.installed(module);
            let operation = if installed {
                Operation::Uninstall
            } else {
                Operation::Install
            };
            let status = match self.pending.filter(|(pending, _)| *pending == module) {
                Some((_, Operation::Install)) => "settings.modules.installing",
                Some((_, Operation::Uninstall)) => "settings.modules.uninstalling",
                None if installed => "settings.modules.installed",
                None => "settings.modules.notInstalled",
            };
            let label = t(match operation {
                Operation::Install => "settings.modules.install",
                Operation::Uninstall => "settings.modules.uninstall",
            });
            let title = t(title);
            let mut description = t(description);
            if self.status.youtube && module == Module::Playback {
                description.push(' ');
                description.push_str(&t("settings.modules.removeYoutubeFirst"));
            }
            let cleanup = !installed && self.failure.is_some();
            section =
                section.child(settings_row(
                    &theme,
                    &title,
                    &description,
                    div()
                        .flex()
                        .flex_col()
                        .items_end()
                        .gap(px(theme.space1))
                        .child(
                            div()
                                .text_size(px(theme.font_size_xs))
                                .text_color(theme.text_muted)
                                .child(t(status)),
                        )
                        .child(
                            Button::new(id, theme)
                                .variant(ButtonVariant::Secondary)
                                .accessibility_label(format!("{label}: {title}"))
                                .label(label)
                                .disabled(!self.allows(module, operation))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.apply(module, operation, cx)
                                })),
                        )
                        .children(cleanup.then(|| {
                            let label = t("settings.modules.removeFiles");
                            Button::new((id, 1_u32), theme)
                                .variant(ButtonVariant::Secondary)
                                .accessibility_label(format!("{label}: {title}"))
                                .label(label)
                                .disabled(!self.allows(module, Operation::Uninstall))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.apply(module, Operation::Uninstall, cx)
                                }))
                        }))
                        .children(
                            (developer_mode && module == Module::Youtube)
                                .then_some(playback_log::Trigger),
                        ),
                ));
            if let Some((_, error)) = self
                .failure
                .as_ref()
                .filter(|(failed, _)| *failed == module)
            {
                section = section.child(
                    div()
                        .text_color(theme.danger)
                        .text_size(px(theme.font_size_sm))
                        .child(t_vars("settings.modules.failed", &[("error", error)])),
                );
            }
        }
        if !self.downloads {
            section = section.child(
                div()
                    .text_color(theme.text_muted)
                    .text_size(px(theme.font_size_sm))
                    .child(t("settings.modules.downloadsUnavailable")),
            );
        }
        section
    }
}

#[cfg(test)]
mod tests {
    use super::{Module, Modules, Operation, Status};

    #[test]
    fn operations_respect_download_configuration_dependencies_and_pending_work() {
        use Module::{Playback, Youtube};
        use Operation::{Install, Uninstall};
        let mut modules = Modules {
            status: Status {
                playback: false,
                youtube: false,
            },
            downloads: false,
            pending: None,
            failure: None,
            arma: None,
        };
        assert!(!modules.allows(Playback, Install));
        assert!(!modules.allows(Playback, Uninstall));
        modules.downloads = true;
        assert!(modules.allows(Playback, Install));
        assert!(!modules.allows(Youtube, Install));
        modules.status.playback = true;
        assert!(modules.allows(Youtube, Install));
        modules.pending = Some((Youtube, Install));
        assert!(!modules.allows(Playback, Uninstall));
        assert!(!modules.allows(Youtube, Install));
        modules.pending = None;
        modules.status.youtube = true;
        modules.downloads = false;
        assert!(!modules.allows(Playback, Uninstall));
        assert!(modules.allows(Youtube, Uninstall));
        modules.status.youtube = false;
        assert!(modules.allows(Playback, Uninstall));
        assert!(!modules.allows(Youtube, Uninstall));
        modules.failure = Some((Playback, "unusable YouTube files".into()));
        assert!(modules.allows(Youtube, Uninstall));
    }
}
