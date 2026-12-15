use gpui_kit::*;
use stonks_core::voice::{VoicePhase, arma::Status};
use stonks_ui::{
    Theme,
    components::{Button, ButtonVariant},
    i18n::{t, t_vars},
};

use super::Voice;

impl Voice {
    pub(super) fn arma_suppresses_music(&self) -> bool {
        self.call
            .as_ref()
            .and_then(|call| call.arma.as_ref())
            .is_some_and(|arma| {
                matches!(
                    *arma.status.borrow(),
                    Status::Active { .. } | Status::Starting | Status::Paused | Status::Lost
                )
            })
    }

    pub(super) fn arma_card(&self, cx: &mut Context<Self>) -> Option<Div> {
        let call = self.call.as_ref()?;
        let phase = call.snapshot.as_ref()?.phase;
        if call.hidden || !matches!(phase, VoicePhase::Connected | VoicePhase::Reconnecting) {
            return None;
        }
        let arma = call.arma.as_ref()?;
        let status = arma.status.borrow().clone();
        let (summary, label, enable) = match status {
            Status::Hidden => return None,
            Status::Waiting => (t("voice.arma.waiting"), t("voice.arma.enable"), true),
            Status::Starting => (t("voice.arma.starting"), t("voice.arma.disable"), false),
            Status::Paused => (
                t("voice.arma.waitingForCharacter"),
                t("voice.arma.disable"),
                false,
            ),
            Status::Ready { direct_m, radio_m }
            | Status::Active {
                direct_m, radio_m, ..
            } => {
                let enable = !matches!(status, Status::Active { .. });
                let summary = t_vars(
                    "voice.arma.range",
                    &[
                        ("direct", &direct_m.to_string()),
                        ("radio", &radio_m.to_string()),
                    ],
                );
                let label = t(if enable {
                    "voice.arma.enable"
                } else {
                    "voice.arma.disable"
                });
                (summary, label, enable)
            }
            Status::Lost => (t("voice.arma.lost"), t("voice.arma.return"), false),
        };
        let intent = arma.intent.clone();
        let theme = Theme::current(cx);
        Some(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(theme.space2))
                .p(px(theme.space2))
                .border_1()
                .border_color(theme.outline)
                .rounded(px(theme.radius_md))
                .bg(theme.surface_raised)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(theme.space2))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(px(28.))
                                .rounded(px(theme.radius_sm))
                                .bg(theme.canvas)
                                .text_size(px(theme.font_size_xs))
                                .font_weight(FontWeight::BLACK)
                                .text_color(theme.text)
                                .child("A3"),
                        )
                        .child(
                            div()
                                .text_size(px(theme.font_size_xs))
                                .child(
                                    div()
                                        .font_weight(FontWeight::BOLD)
                                        .child(t("voice.arma.title")),
                                )
                                .child(div().text_color(theme.text_muted).child(summary)),
                        ),
                )
                .child(
                    Button::new("voice-arma-toggle", theme)
                        .variant(ButtonVariant::Secondary)
                        .label(label)
                        .disabled(
                            matches!(status, Status::Waiting | Status::Starting)
                                || (enable && phase != VoicePhase::Connected),
                        )
                        .on_click(move |_, _, _| {
                            intent.send_replace(enable);
                        }),
                ),
        )
    }
}
