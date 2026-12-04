//! Manual presence is account-wide. Automatic Away reports inactivity for
//! this socket only, after five minutes without input in Stonks Chat.

use super::{interactions::MenuAction, *};
use crate::runtime::spawn_core;
use std::time::{Duration, Instant};
use stonks_core::account_settings::AccountSettingsService;
use stonks_ui::components::MenuEntry;

const IDLE_AFTER: Duration = Duration::from_secs(5 * 60);
const MENU_CHOICES: [(&str, &str); 4] = [
    ("Online", "accountPresence.menu.online"),
    ("Busy", "accountPresence.menu.busy"),
    ("Idle", "accountPresence.menu.away"),
    ("Invisible", "accountPresence.menu.invisible"),
];

pub(super) struct AccountPresence {
    last_activity: Instant,
    idle: bool,
    idle_timer: Option<Task<()>>,
    request: Option<Task<()>>,
    failed: bool,
}

impl Default for AccountPresence {
    fn default() -> Self {
        Self {
            last_activity: Instant::now(),
            idle: false,
            idle_timer: None,
            request: None,
            failed: false,
        }
    }
}

impl AccountPresence {
    fn activity(&mut self, now: Instant) -> bool {
        self.last_activity = now;
        std::mem::take(&mut self.idle)
    }

    fn tick(&mut self, now: Instant) -> Option<Duration> {
        let remaining = IDLE_AFTER.saturating_sub(now.duration_since(self.last_activity));
        self.idle = remaining.is_zero();
        (!self.idle).then_some(remaining)
    }

    pub(super) fn tooltip(&self, automatically_away: bool) -> String {
        t(if self.request.is_some() {
            "accountPresence.menu.saving"
        } else if self.failed {
            "accountPresence.menu.failed"
        } else if automatically_away {
            "accountPresence.idle.automatic"
        } else {
            "accountPresence.menu.account"
        })
    }
}

impl ShellView {
    pub(super) fn record_account_activity(&mut self, cx: &mut Context<Self>) {
        if self.account_presence.activity(Instant::now()) {
            self.session.read(cx).authorization().set_idle(false);
        }
        if self.account_presence.idle_timer.is_some() {
            return;
        }
        self.account_presence.idle_timer = Some(cx.spawn(async move |this, cx| {
            let mut delay = IDLE_AFTER;
            loop {
                cx.background_executor().timer(delay).await;
                let Ok(Some(remaining)) = this.update(cx, |this, cx| {
                    let remaining = this.account_presence.tick(Instant::now());
                    if remaining.is_none() {
                        this.account_presence.idle_timer = None;
                        this.session.read(cx).authorization().set_idle(true);
                    }
                    remaining
                }) else {
                    break;
                };
                delay = remaining;
            }
        }));
    }

    pub(super) fn account_pointer_activity(&self, cx: &Context<Self>) -> impl IntoElement {
        let shell = cx.weak_entity();
        // Observe at window capture, before scroll views, menus or modals consume input.
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                watch_pointer::<MouseDownEvent>(window, shell.clone());
                watch_pointer::<MouseMoveEvent>(window, shell.clone());
                watch_pointer::<ScrollEvent>(window, shell);
            },
        )
        .absolute()
        .size(px(0.))
    }

    pub(super) fn open_account_presence_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = self.session.read(cx);
        let Some(snapshot) = session.snapshot.as_ref() else {
            return;
        };
        let canonical = snapshot
            .current_user
            .status
            .as_ref()
            .and_then(|status| status.presence.clone());
        let disabled =
            self.account_presence.request.is_some() || session.account_context().is_none();
        self.menu_actions.clear();
        let mut entries: Vec<_> = MENU_CHOICES
            .into_iter()
            .map(|(value, label)| {
                self.item(MenuAction::AccountPresence(value), t(label))
                    .checked(canonical.as_deref().unwrap_or("Online") == value)
                    .disabled(disabled)
            })
            .collect();
        if self.account_presence.failed {
            entries.push(MenuEntry::Separator);
            entries.push(
                MenuEntry::action("account-presence-error", t("accountPresence.menu.failed"))
                    .disabled(true),
            );
        }
        self.context_menu
            .update(cx, |menu, cx| menu.open(position, entries, window, cx));
        cx.notify();
    }

    pub(super) fn set_account_presence(&mut self, presence: &'static str, cx: &mut Context<Self>) {
        if self.account_presence.request.is_some() {
            return;
        }
        let Some((policy, context)) = self.session.read(cx).account_context() else {
            return;
        };
        self.account_presence.failed = false;
        self.account_presence.request = Some(cx.spawn(async move |this, cx| {
            let (service, result) = spawn_core(async move {
                let service = AccountSettingsService::for_context(policy, context);
                let result = service.set_presence(presence).await;
                (service, result)
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                this.account_presence.request = None;
                this.account_presence.failed = service.is_current() && result.is_err();
                // UserUpdate (or a fresh Ready) owns the canonical snapshot; a PATCH
                // response must not overwrite fresher gateway data or device flags.
                cx.notify();
            });
        }));
        cx.notify();
    }
}

fn watch_pointer<E: MouseEvent>(window: &mut Window, shell: WeakEntity<ShellView>) {
    window.on_mouse_event(move |_: &E, phase, window, cx| {
        if phase == DispatchPhase::Capture && window.is_window_active() {
            let _ = shell.update(cx, |shell, cx| shell.record_account_activity(cx));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{AccountPresence, IDLE_AFTER, MENU_CHOICES};
    use std::time::Duration;

    #[test]
    fn menu_has_four_explicit_choices_in_wire_order() {
        assert_eq!(
            MENU_CHOICES.map(|(presence, _)| presence),
            ["Online", "Busy", "Idle", "Invisible"]
        );
    }

    #[test]
    fn inactivity_is_measured_since_latest_app_input() {
        let mut presence = AccountPresence::default();
        let start = presence.last_activity;
        let last_input = start + IDLE_AFTER - Duration::from_secs(1);
        assert!(!presence.activity(last_input));
        assert_eq!(
            presence.tick(start + IDLE_AFTER),
            Some(IDLE_AFTER - Duration::from_secs(1))
        );
        assert!(!presence.idle);
        assert_eq!(presence.tick(last_input + IDLE_AFTER), None);
        assert!(presence.idle);
        assert!(presence.activity(last_input + IDLE_AFTER));
        assert!(!presence.idle);
    }
}
