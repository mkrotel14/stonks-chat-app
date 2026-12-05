//! Context actions for the active server's channel sidebar.

use super::super::{interactions::MenuAction, *};
use crate::features::server_settings::CreationKind;
use stonks_core::{
    channel_actions::MANAGE_CHANNEL, connection::ClientServer, http::AuthenticatedContext,
    server_settings::ChannelKind,
};

impl ShellView {
    fn creation_target<'a>(&self, server: &str, cx: &'a App) -> Option<&'a ClientServer> {
        if self.home || self.selected_server.as_deref() != Some(server) || self.settings.is_some() {
            return None;
        }
        let session = self.session.read(cx);
        if !session.can_server_permission(server, MANAGE_CHANNEL) {
            return None;
        }
        session
            .snapshot
            .as_ref()?
            .servers
            .iter()
            .find(|s| s.id == server)
    }

    pub(in crate::features::shell) fn open_server_sidebar_menu(
        &mut self,
        server: &str,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.creation_target(server, cx).is_none() {
            return;
        }
        let Some((_, account)) = self.session.read(cx).account_context() else {
            return;
        };
        self.menu_actions.clear();
        let entries = [
            CreationKind::Channel(ChannelKind::Text),
            CreationKind::Category,
        ]
        .into_iter()
        .map(|kind| {
            self.item(
                MenuAction::CreateServerEntry {
                    server: server.to_owned(),
                    account: account.clone(),
                    kind,
                },
                t(kind.title_key()),
            )
        })
        .collect();
        self.context_menu
            .update(cx, |menu, cx| menu.open(position, entries, window, cx));
        cx.notify();
    }

    pub(in crate::features::shell) fn open_sidebar_creation(
        &mut self,
        server: String,
        account: AuthenticatedContext,
        kind: CreationKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.creation_target(&server, cx).cloned() else {
            return;
        };
        if !self.policy.is_authenticated_context_current(&account)
            || self.session.read(cx).account_context().is_none()
        {
            return;
        }
        if self.overlay_focus.is_none() {
            self.overlay_focus = window.focused(cx);
        }
        self.message_panel
            .update(cx, |panel, cx| panel.reset(window, cx));
        self.drawer = None;
        let authorization = self.session.read(cx).authorization();
        let can_manage = self.session.read(cx).can_manage_server(&server);
        let settings = cx.new(|cx| {
            ServerSettings::new(
                target,
                Vec::new(),
                can_manage,
                self.policy.clone(),
                self.images.clone(),
                window,
                cx,
            )
        });
        settings.update(cx, |settings, cx| {
            settings.set_authorization(authorization, cx);
            settings.set_frame_visible(false, cx);
            settings.open_creation(kind, account, window, cx);
        });
        self.settings_sub = Some(cx.subscribe_in(
            &settings,
            window,
            |this, _, event: &ServerSettingsEvent, window, cx| {
                if matches!(event, ServerSettingsEvent::Close) {
                    this.settings = None;
                    this.settings_sub = None;
                    this.restore_overlay_focus(window, cx);
                    cx.notify();
                }
            },
        ));
        self.settings = Some(settings);
        cx.notify();
    }
}
