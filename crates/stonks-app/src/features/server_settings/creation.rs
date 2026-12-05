//! Server-sidebar creation, hosted by the existing settings dialog overlay.

use super::{extra::Dialog, *};
use stonks_core::{
    channel_actions::MANAGE_CHANNEL, error::ErrorCode, http::AuthenticatedContext,
    server_settings::ChannelKind,
};
use stonks_ui::i18n::t_vars;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CreationKind {
    Channel(ChannelKind),
    Category,
}

impl CreationKind {
    pub(crate) fn title_key(self) -> &'static str {
        match self {
            Self::Channel(_) => "shell.createChannel",
            Self::Category => "shell.createCategory",
        }
    }
}

pub(super) struct CreateEntry {
    account: AuthenticatedContext,
    name: Entity<InputState>,
    kind: CreationKind,
    _name_sub: Subscription,
}

impl CreateEntry {
    pub(super) fn focus(&self, window: &mut Window, cx: &mut Context<ServerSettings>) {
        self.name.update(cx, |input, cx| input.focus(window, cx));
    }

    pub(super) fn heading(&self, server: &str) -> (String, String) {
        let hint = match self.kind {
            CreationKind::Channel(_) => "shell.createChannelHint",
            CreationKind::Category => "shell.createCategoryHint",
        };
        (
            t(self.kind.title_key()),
            t_vars(hint, &[("server", server)]),
        )
    }
}

impl ServerSettings {
    pub(crate) fn open_creation(
        &mut self,
        kind: CreationKind,
        account: AuthenticatedContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = cx
            .new(|cx| InputState::new(window, cx).validate(|value, _| value.chars().count() <= 32));
        let name_sub = cx.subscribe_in(&name, window, |this, _, event, window, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } => this.submit_creation(window, cx),
            _ => {}
        });
        self.open_dialog(
            Dialog::CreateEntry(CreateEntry {
                account,
                name,
                kind,
                _name_sub: name_sub,
            }),
            window,
            cx,
        );
    }

    pub(crate) fn creation_account(&self) -> Option<&AuthenticatedContext> {
        match &self.extra.dialog {
            Some(Dialog::CreateEntry(form)) => Some(&form.account),
            _ => None,
        }
    }

    fn can_create_entry(&self, form: &CreateEntry) -> bool {
        self.policy.is_authenticated_context_current(&form.account) && self.allowed(MANAGE_CHANNEL)
    }

    fn submit_creation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::CreateEntry(form)) = &self.extra.dialog else {
            return;
        };
        let name = form.name.read(cx).value().trim().to_owned();
        if self.busy || name.is_empty() || name.chars().count() > 32 || !self.can_create_entry(form)
        {
            return;
        }
        let Some(authorization) = self.extra.authorization.clone() else {
            return;
        };
        let policy = self.policy.clone();
        let account = form.account.clone();
        let server = self.server.id.clone();
        let kind = form.kind;
        let (abort, registration) = AbortHandle::new_pair();
        self.busy = true;
        self.error = None;
        let task = cx.spawn_in(window, async move |this, cx| {
            let delivery_policy = policy.clone();
            let delivery_account = account.clone();
            let operation = async move {
                match kind {
                    CreationKind::Channel(kind) => service::create_channel(
                        &policy,
                        &account,
                        &authorization,
                        &server,
                        &name,
                        kind,
                    )
                    .await
                    .map(|_| ()),
                    CreationKind::Category => {
                        service::create_category(&policy, &account, &authorization, &server, &name)
                            .await
                            .map(|_| ())
                    }
                }
            };
            let Ok(result) = spawn_core(Abortable::new(operation, registration)).await else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                this.save_request = None;
                this.busy = false;
                if !delivery_policy.is_authenticated_context_current(&delivery_account) {
                    this.close_dialog(window, cx);
                    return;
                }
                match result {
                    // ChannelCreate and ServerUpdate are authoritative; the REST response
                    // may arrive after newer gateway updates.
                    Ok(()) => this.close_dialog(window, cx),
                    Err(error) => {
                        this.error = Some(
                            if kind == CreationKind::Category && error.code() == ErrorCode::NotFound
                            {
                                t("shell.createCategoryUnsupported")
                            } else {
                                error.to_string()
                            },
                        );
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.save_request = Some(Request { abort, _task: task });
        cx.notify();
    }

    pub(super) fn creation_form(
        &self,
        form: &CreateEntry,
        theme: Theme,
        cx: &mut Context<Self>,
        content: Div,
        footer: Div,
    ) -> (Div, Div) {
        let allowed = self.can_create_entry(form);
        let name = form.name.read(cx).value();
        let label = t(match form.kind {
            CreationKind::Channel(_) => "shell.createChannelName",
            CreationKind::Category => "shell.createCategoryName",
        });
        let mut content = content.child(input_field(
            &theme,
            &label,
            &format!("{}/32", name.chars().count()),
            SettingsInput::new(&form.name, theme)
                .label(label.clone())
                .disabled(self.busy || !allowed),
        ));
        if let CreationKind::Channel(selected) = form.kind {
            let mut types = div().flex().flex_wrap().gap(px(theme.space2));
            for (kind, id, label) in [
                (
                    ChannelKind::Text,
                    "create-channel-text",
                    "shell.createTextChannel",
                ),
                (
                    ChannelKind::Voice,
                    "create-channel-voice",
                    "shell.createVoiceChannel",
                ),
            ] {
                types = types.child(
                    Button::new(id, theme)
                        .variant(ButtonVariant::Choice)
                        .label(t(label))
                        .selected(selected == kind)
                        .disabled(self.busy || !allowed)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.busy {
                                if let Some(Dialog::CreateEntry(form)) = &mut this.extra.dialog {
                                    if matches!(form.kind, CreationKind::Channel(_)) {
                                        form.kind = CreationKind::Channel(kind);
                                        cx.notify();
                                    }
                                }
                            }
                        })),
                );
            }
            content = content.child(input_field(
                &theme,
                &t("shell.createChannelType"),
                "",
                types,
            ));
        }
        let content = content.when(!allowed, |content| {
            content.child(Feedback::new(
                theme,
                FeedbackTone::Error,
                t("shell.createEntryNoPermission"),
            ))
        });
        let footer = footer.child(self.dialog_cancel(theme, cx)).child(
            Button::new("create-server-entry-confirm", theme)
                .label(t(if self.busy {
                    "serverSettings.creating"
                } else {
                    form.kind.title_key()
                }))
                .disabled(self.busy || !allowed || name.trim().is_empty())
                .on_click(cx.listener(|this, _, window, cx| this.submit_creation(window, cx))),
        );
        (content, footer)
    }
}
