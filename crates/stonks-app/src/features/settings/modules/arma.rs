use crate::preferences::NativePreferences;
use gpui_kit::{component::input::InputState, *};
use stonks_core::voice::arma::Config;
use stonks_ui::{
    components::{
        input_field, settings_row, settings_section, Button, ButtonVariant, SettingsInput, Switch,
    },
    i18n::t,
    Theme,
};

pub(super) struct Setup {
    pub(super) user_id: Option<String>,
    url: Entity<InputState>,
    token: Entity<InputState>,
    radio_effect: bool,
    paired: bool,
    editing: bool,
    message: Option<(&'static str, bool)>,
}

impl Setup {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let config = Config::load(&cx.global::<NativePreferences>().path);
        let url = cx.new(|cx| InputState::new(window, cx).placeholder("https://arma.example.com"));
        let token = cx.new(|cx| InputState::new(window, cx));
        if let Some(config) = &config {
            url.update(cx, |input, cx| {
                input.set_value(config.url().to_owned(), window, cx)
            });
            token.update(cx, |input, cx| {
                input.set_value(config.token().to_owned(), window, cx)
            });
        }
        Self {
            user_id: None,
            url,
            token,
            radio_effect: config.as_ref().is_none_or(Config::radio_effect),
            paired: config.is_some(),
            editing: false,
            message: None,
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let url = self.url.read(cx).value();
        let token = self.token.read(cx).value();
        let result = Config::new(&url, &token, self.radio_effect)
            .ok_or("settings.modules.arma.invalid")
            .and_then(|config| {
                config
                    .save(&cx.global::<NativePreferences>().path)
                    .map_err(|_| "settings.modules.arma.writeFailed")
            });
        self.message = Some(match result {
            Ok(()) => {
                self.editing = false;
                self.paired = true;
                ("settings.modules.arma.rejoin", false)
            }
            Err(error) => (error, true),
        });
        cx.notify();
    }

    fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.message = Some(
            if Config::remove(&cx.global::<NativePreferences>().path).is_ok() {
                self.paired = false;
                self.editing = false;
                self.radio_effect = true;
                self.url
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.token
                    .update(cx, |input, cx| input.set_value("", window, cx));
                ("settings.modules.arma.rejoin", false)
            } else {
                ("settings.modules.arma.writeFailed", true)
            },
        );
        cx.notify();
    }
}

impl Render for Setup {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let title = t("voice.arma.title");
        let description = t(if self.paired {
            "settings.modules.arma.paired"
        } else {
            "settings.modules.arma.description"
        });
        let mut section = settings_section(&theme, &title).child(settings_row(
            &theme,
            &t("settings.modules.arma.bridge"),
            &description,
            Button::new("arma-configure", theme)
                .label(t(if self.editing {
                    "common.close"
                } else {
                    "settings.modules.arma.configure"
                }))
                .variant(ButtonVariant::Secondary)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.editing = !this.editing;
                    this.message = None;
                    cx.notify();
                })),
        ));
        if self.editing {
            if let Some(user_id) = self.user_id.clone() {
                section = section.child(settings_row(
                    &theme,
                    &t("settings.modules.arma.userId"),
                    &t("settings.modules.arma.userIdDescription"),
                    Button::new("arma-copy-user-id", theme)
                        .label(t("settings.modules.arma.copyUserId"))
                        .variant(ButtonVariant::Secondary)
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(user_id.clone()));
                        }),
                ));
            }
            let url = t("settings.modules.arma.url");
            let token = t("settings.modules.arma.token");
            let effect = t("settings.modules.arma.effect");
            let entity = cx.weak_entity();
            section = section
                .child(input_field(
                    &theme,
                    &url,
                    "",
                    SettingsInput::new(&self.url, theme).label(url.clone()),
                ))
                .child(input_field(
                    &theme,
                    &token,
                    "",
                    SettingsInput::new(&self.token, theme)
                        .label(token.clone())
                        .password(true),
                ))
                .child(settings_row(
                    &theme,
                    &effect,
                    "",
                    Switch::new("arma-effect", theme)
                        .label(effect.clone())
                        .checked(self.radio_effect)
                        .on_change(move |enabled, _, cx| {
                            let _ = entity.update(cx, |this, cx| {
                                this.radio_effect = *enabled;
                                cx.notify();
                            });
                        }),
                ))
                .child(
                    div()
                        .flex()
                        .gap(px(theme.space2))
                        .child(
                            Button::new("arma-save", theme)
                                .label(t("common.save"))
                                .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                        )
                        .children(self.paired.then(|| {
                            Button::new("arma-remove", theme)
                                .label(t("settings.modules.arma.disconnect"))
                                .variant(ButtonVariant::Secondary)
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.remove(window, cx)),
                                )
                        })),
                );
        }
        section.children(self.message.map(|(message, error)| {
            div()
                .text_size(px(theme.font_size_xs))
                .text_color(if error {
                    theme.danger
                } else {
                    theme.text_muted
                })
                .child(t(message))
        }))
    }
}
