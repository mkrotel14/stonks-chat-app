use crate::{preferences::NativePreferences, runtime::spawn_core};
use gpui_kit::{component::input::InputState, *};
use stonks_core::voice::arma::Config;
use stonks_ui::{components::{input_field, Button, ButtonVariant, SettingsInput, Switch}, i18n::t, Theme};
use std::path::{Path, PathBuf};

pub(super) struct Setup {
    pub(super) user_id: Option<String>,
    url: Entity<InputState>,
    token: Entity<InputState>,
    pairing_code: Entity<InputState>,
    radio_effect: bool,
    paired: bool,
    pairing: bool,
    message: Option<(&'static str, bool)>,
}

fn marker(path: &Path) -> PathBuf { path.with_file_name("arma-proximity-module") }

pub(super) fn module_added(path: &Path) -> bool {
    Config::load(path).is_some() || marker(path).is_file()
}

pub(super) fn set_module_added(path: &Path, added: bool) -> std::io::Result<()> {
    let marker = marker(path);
    if added {
        if let Some(parent) = marker.parent() { std::fs::create_dir_all(parent)?; }
        std::fs::write(marker, b"enabled")
    } else {
        match std::fs::remove_file(marker) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

impl Setup {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let config = Config::load(&cx.global::<NativePreferences>().path);
        let url = cx.new(|cx| InputState::new(window, cx).placeholder("https://chat.rdxlabs.com.br/arma"));
        let token = cx.new(|cx| InputState::new(window, cx));
        let pairing_code = cx.new(|cx| InputState::new(window, cx).placeholder("1234-5678-90AB-CDEF"));
        if let Some(config) = &config {
            url.update(cx, |input, cx| input.set_value(config.url().to_owned(), window, cx));
            token.update(cx, |input, cx| input.set_value(config.token().to_owned(), window, cx));
        } else {
            url.update(cx, |input, cx| input.set_value("https://chat.rdxlabs.com.br/arma", window, cx));
        }
        Self {
            user_id: None,
            url,
            token,
            pairing_code,
            radio_effect: config.as_ref().is_none_or(Config::radio_effect),
            paired: config.is_some(),
            pairing: false,
            message: None,
        }
    }

    pub(super) fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = &cx.global::<NativePreferences>().path;
        let removed = Config::remove(path).and_then(|()| set_module_added(path, false));
        if removed.is_ok() {
            self.paired = false;
            self.url.update(cx, |input, cx| input.set_value("", window, cx));
            self.token.update(cx, |input, cx| input.set_value("", window, cx));
            self.pairing_code.update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.message = Some(if removed.is_ok() { ("settings.modules.arma.rejoin", false) } else { ("settings.modules.arma.writeFailed", true) });
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let path = cx.global::<NativePreferences>().path.clone();
        let result = Config::new(&self.url.read(cx).value(), &self.token.read(cx).value(), self.radio_effect)
            .ok_or("settings.modules.arma.invalid")
            .and_then(|config| config.save(&path).map_err(|_| "settings.modules.arma.writeFailed"));
        self.message = Some(match result {
            Ok(()) => { self.paired = true; ("settings.modules.arma.rejoin", false) }
            Err(error) => (error, true),
        });
        cx.notify();
    }

    fn pair(&mut self, cx: &mut Context<Self>) {
        let Some(identity) = self.user_id.clone() else {
            self.message = Some(("settings.modules.arma.signIn", true));
            cx.notify();
            return;
        };
        let bridge_url = self.url.read(cx).value().trim().to_owned();
        let code = self.pairing_code.read(cx).value().trim().to_owned();
        if code.is_empty() {
            self.message = Some(("settings.modules.arma.enterCode", true));
            cx.notify();
            return;
        }
        let path = cx.global::<NativePreferences>().path.clone();
        let radio_effect = self.radio_effect;
        self.pairing = true;
        self.message = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = spawn_core(async move {
                let token = stonks_core::voice::arma::claim_token(&bridge_url, &code, &identity).await?;
                let config = Config::new(&bridge_url, &token, radio_effect)
                    .ok_or_else(|| "Invalid bridge settings".to_owned())?;
                config.save(&path).map_err(|_| "Could not save Arma pairing details".to_owned())
            }).await;
            let _ = this.update(cx, |this, cx| {
                this.pairing = false;
                match result {
                    Ok(()) => {
                        this.paired = true;
                        this.message = Some(("settings.modules.arma.pairSuccess", false));
                    }
                    Err(error) => {
                        eprintln!("Arma pairing code failed: {error}");
                        this.message = Some(("settings.modules.arma.pairFailed", true));
                    }
                }
                cx.notify();
            });
        }).detach();
    }
}

impl Render for Setup {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let mut body = div().flex().flex_col().gap(px(theme.space3))
            .child(div().text_size(px(theme.font_size_sm)).text_color(theme.text_muted).child(t("settings.modules.arma.instructions")));
        if let Some(user_id) = self.user_id.clone() {
            body = body.child(div().flex().items_center().justify_between()
                .child(div().text_size(px(theme.font_size_sm)).child(t("settings.modules.arma.userId")))
                .child(Button::new("arma-copy-user-id", theme).variant(ButtonVariant::Secondary)
                    .label(t("settings.modules.arma.copyUserId"))
                    .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(user_id.clone())))));
        }
        let url_label = t("settings.modules.arma.url");
        let token_label = t("settings.modules.arma.token");
        let code_label = t("settings.modules.arma.pairingCode");
        let effect_label = t("settings.modules.arma.effect");
        let entity = cx.weak_entity();
        body = body
            .child(input_field(&theme, &url_label, "", SettingsInput::new(&self.url, theme).label(url_label.clone())))
            .child(input_field(&theme, &code_label, "", SettingsInput::new(&self.pairing_code, theme).label(code_label.clone())))
            .child(Button::new("arma-pair-code", theme).label(if self.pairing { t("settings.modules.arma.pairing") } else { t("settings.modules.arma.pair") })
                .disabled(self.pairing || self.user_id.is_none())
                .on_click(cx.listener(|this, _, _, cx| this.pair(cx))))
            .child(div().text_size(px(theme.font_size_xs)).text_color(theme.text_muted)
                .child(t("settings.modules.arma.manualTokenHint")))
            .child(input_field(&theme, &token_label, "", SettingsInput::new(&self.token, theme).label(token_label.clone()).password(true)))
            .child(div().flex().items_center().justify_between()
                .child(div().text_size(px(theme.font_size_sm)).child(effect_label.clone()))
                .child(Switch::new("arma-effect", theme).label(effect_label).checked(self.radio_effect)
                    .on_change(move |enabled, _, cx| { let _ = entity.update(cx, |this, cx| { this.radio_effect = *enabled; cx.notify(); }); })))
            .child(Button::new("arma-save", theme).label(t("common.save"))
                .on_click(cx.listener(|this, _, _, cx| this.save(cx))));
        if let Some((message, error)) = self.message {
            body = body.child(div().text_size(px(theme.font_size_xs))
                .text_color(if error { theme.danger } else { theme.text_muted }).child(t(message)));
        } else if self.paired {
            body = body.child(div().text_size(px(theme.font_size_xs)).text_color(theme.text_muted)
                .child(t("settings.modules.arma.paired")));
        }
        body
    }
}
