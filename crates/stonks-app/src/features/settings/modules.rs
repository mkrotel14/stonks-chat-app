//! Optional Stonks modules and their repository catalog.
use crate::{preferences::NativePreferences, runtime::spawn_core};
use gpui_kit::*;
use stonks_core::shared_media::{self, Module, Status};
use stonks_ui::{
    components::{settings_row, Button, ButtonVariant, UiAccordion, UiDialog},
    i18n::{t, t_vars},
    Theme,
};

#[path = "modules/arma.rs"]
mod arma;
mod playback_log;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation { Install, Uninstall }

pub(in crate::features) struct Modules {
    status: Status,
    downloads: bool,
    pending: Option<(Module, Operation)>,
    failure: Option<(Module, String)>,
    arma: Option<Entity<arma::Setup>>,
    arma_added: bool,
    failure_arma: Option<String>,
    finder_open: bool,
    youtube_open: bool,
    arma_open: bool,
}

struct SharedModules(Entity<Modules>);
impl Global for SharedModules {}

impl Modules {
    fn shared(cx: &App) -> Option<Entity<Self>> { cx.try_global::<SharedModules>().map(|state| state.0.clone()) }

    pub(in crate::features) fn prepare(cx: &mut App) -> Entity<Self> {
        if let Some(modules) = Self::shared(cx) { return modules; }
        let config_path = cx.global::<NativePreferences>().path.clone();
        let modules = cx.new(|_| Self {
            status: shared_media::status(),
            downloads: shared_media::downloads_configured(),
            pending: None,
            failure: None,
            arma: None,
            arma_added: arma::module_added(&config_path),
            failure_arma: None,
            finder_open: false,
            youtube_open: false,
            arma_open: false,
        });
        cx.set_global(SharedModules(modules.clone()));
        modules
    }

    fn installed(&self, module: Module) -> bool {
        match module { Module::Playback => self.status.playback, Module::Youtube => self.status.youtube }
    }

    fn allows(&self, module: Module, operation: Operation) -> bool {
        if self.pending.is_some() { return false; }
        match operation {
            Operation::Install => self.downloads && !self.installed(module)
                && (module != Module::Youtube || self.status.playback),
            Operation::Uninstall => (self.installed(module) || self.failure.is_some())
                && (module != Module::Playback || !self.status.youtube),
        }
    }

    fn apply(&mut self, module: Module, operation: Operation, cx: &mut Context<Self>) {
        if !self.allows(module, operation) { return; }
        self.pending = Some((module, operation));
        self.failure = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (status, result) = spawn_core(async move {
                let result = match operation {
                    Operation::Install => shared_media::install(module).await,
                    Operation::Uninstall => shared_media::uninstall(module).await,
                };
                (shared_media::status(), result)
            }).await;
            let _ = this.update(cx, |this, cx| {
                this.status = status;
                this.pending = None;
                if let Err(error) = result { this.failure = Some((module, error)); }
                cx.notify();
            });
        }).detach();
    }

    fn set_arma_added(&mut self, added: bool, window: &mut Window, cx: &mut Context<Self>) {
        let path = cx.global::<NativePreferences>().path.clone();
        if added {
            if let Err(error) = arma::set_module_added(&path, true) {
                self.failure_arma = Some(error.to_string());
                cx.notify();
                return;
            }
            self.arma_added = true;
            self.arma_open = true;
        } else {
            if let Some(setup) = self.arma.clone() { setup.update(cx, |setup, cx| setup.remove(window, cx)); }
            let _ = arma::set_module_added(&path, false);
            self.arma_added = false;
            self.arma_open = false;
        }
        self.finder_open = false;
        cx.notify();
    }

}

pub(in crate::features) fn playback_available(cx: &App) -> bool {
    Modules::shared(cx).map_or_else(|| shared_media::status().playback, |state| state.read(cx).status.playback)
}

pub(in crate::features) fn register_arma_pairing(cx: &mut App) {
    let path = cx.global::<NativePreferences>().path.clone();
    let _ = arma::set_module_added(&path, true);
    if let Some(modules) = Modules::shared(cx) {
        modules.update(cx, |modules, cx| {
            modules.arma_added = true;
            modules.arma = None;
            cx.notify();
        });
    }
}

pub(super) fn render(user_id: Option<String>, window: &mut Window, cx: &mut App) -> Div {
    let Some(modules) = Modules::shared(cx) else { return div(); };
    let setup = modules.update(cx, |modules, cx| modules.arma.get_or_insert_with(|| cx.new(|cx| arma::Setup::new(window, cx))).clone());
    setup.update(cx, |setup, cx| { if setup.user_id != user_id { setup.user_id = user_id; cx.notify(); } });
    modules.update(cx, |modules, _| modules.arma = Some(setup));
    div().child(modules)
}

impl Render for Modules {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let mut section = div().flex().flex_col().min_w_0().gap(px(theme.space2)).mt(px(theme.space6))
            .child(div().flex().items_center().justify_between().child(
                div().text_size(px(theme.font_size_sm)).font_weight(FontWeight::BOLD)
                    .text_color(theme.text_muted).child(t("settings.modules.title").to_uppercase())
            ).child(Button::new("modules-find", theme).variant(ButtonVariant::Secondary)
                .label(t("settings.modules.find"))
                .on_click(cx.listener(|this, _, _, cx| { this.finder_open = true; cx.notify(); }))));

        if self.status.playback {
            section = section.child(settings_row(&theme, &t("settings.modules.playback"),
                &t("settings.modules.playbackDescription"),
                div().text_size(px(theme.font_size_xs)).text_color(theme.text_muted).child(t("settings.modules.installed"))));
        }
        if self.status.youtube {
            let mut body = div().flex().flex_col().gap(px(theme.space3))
                .child(div().text_size(px(theme.font_size_sm)).text_color(theme.text_muted).child(t("settings.modules.youtubeDescription")));
            body = body.child(playback_log::view(theme));
            section = section.child(UiAccordion::new("desktop-module-youtube", theme, t("settings.modules.youtube"))
                .subtitle(t("settings.modules.installed")).open(self.youtube_open)
                .on_toggle(cx.listener(|this, _, _, cx| { this.youtube_open = !this.youtube_open; cx.notify(); }))
                .child(body));
        }
        if self.arma_added {
            if let Some(arma) = self.arma.clone() {
                section = section.child(UiAccordion::new("desktop-module-arma", theme, t("voice.arma.title"))
                    .subtitle(t("settings.modules.arma.description")).open(self.arma_open)
                    .on_toggle(cx.listener(|this, _, _, cx| { this.arma_open = !this.arma_open; cx.notify(); }))
                    .child(arma));
            }
        }
        if self.status.youtube && !self.status.playback {
            section = section.child(div().text_color(theme.danger).text_size(px(theme.font_size_sm))
                .child(t("settings.modules.removeYoutubeFirst")));
        }
        if !self.downloads {
            section = section.child(div().text_color(theme.text_muted).text_size(px(theme.font_size_sm))
                .child(t("settings.modules.downloadsUnavailable")));
        }
        if let Some(error) = &self.failure_arma {
            section = section.child(div().text_color(theme.danger).text_size(px(theme.font_size_sm)).child(error.clone()));
        }

        if self.finder_open {
            let mut dialog = UiDialog::new("modules-finder", theme, t("settings.modules.available"))
                .description(t("settings.modules.findDescription"))
                .width(620.)
                .on_close(cx.listener(|this, _, _, cx| { this.finder_open = false; cx.notify(); }));
            for module in [Module::Playback, Module::Youtube] {
                let (title_key, desc_key, id) = match module {
                    Module::Playback => ("settings.modules.playback", "settings.modules.playbackDescription", "finder-playback"),
                    Module::Youtube => ("settings.modules.youtube", "settings.modules.youtubeDescription", "finder-youtube"),
                };
                let installed = self.installed(module);
                let operation = if installed { Operation::Uninstall } else { Operation::Install };
                let action = if installed { "settings.modules.uninstall" } else { "settings.modules.install" };
                let button = Button::new(id, theme).variant(ButtonVariant::Secondary).label(t(action))
                    .disabled(!self.allows(module, operation))
                    .on_click(cx.listener(move |this, _, _, cx| this.apply(module, operation, cx)));
                let mut row = settings_row(&theme, &t(title_key), &t(desc_key),
                    div().flex().flex_col().items_end().gap(px(theme.space1))
                        .child(div().text_size(px(theme.font_size_xs)).text_color(theme.text_muted)
                            .child(t(if installed { "settings.modules.installed" } else { "settings.modules.notInstalled" })))
                        .child(button));
                if let Some((_, error)) = self.failure.as_ref().filter(|(failed, _)| *failed == module) {
                    row = row.child(div().text_color(theme.danger).text_size(px(theme.font_size_xs))
                        .child(t_vars("settings.modules.failed", &[("error", error)])));
                }
                dialog = dialog.child(row);
            }
            let arma_status = self.arma_added;
            let arma_action = if arma_status { "settings.modules.uninstall" } else { "settings.modules.install" };
            let arma_button = Button::new("finder-arma", theme).variant(ButtonVariant::Secondary)
                .label(t(arma_action)).on_click(cx.listener(move |this, _, window, cx| this.set_arma_added(!arma_status, window, cx)));
            dialog = dialog.child(settings_row(&theme, &t("voice.arma.title"), &t("settings.modules.arma.description"),
                div().flex().flex_col().items_end().gap(px(theme.space1))
                    .child(div().text_size(px(theme.font_size_xs)).text_color(theme.text_muted)
                        .child(t(if arma_status { "settings.modules.installed" } else { "settings.modules.notInstalled" })))
                    .child(arma_button)));
            let viewport = window.viewport_size();
            section = section.child(deferred(
                anchored().position(point(px(0.), px(0.))).child(
                    div().relative().w(viewport.width).h(viewport.height).child(dialog),
                ),
            ).with_priority(100));
        }
        section
    }
}
