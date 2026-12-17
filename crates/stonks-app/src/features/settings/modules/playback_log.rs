use gpui_kit::*;
use stonks_core::shared_media::diagnostics;
use stonks_ui::{i18n::t, Theme};

/// Render the current playback diagnostics directly inside the YouTube module.
pub(super) fn view(theme: Theme) -> Div {
    let snapshot = diagnostics::export();
    let empty = snapshot.trim().is_empty();
    div()
        .flex()
        .flex_col()
        .gap(px(theme.space1))
        .child(
            div()
                .text_size(px(theme.font_size_sm))
                .font_weight(FontWeight::BOLD)
                .child(t("settings.modules.playbackLog")),
        )
        .child(
            div()
                .id("playback-log-text")
                .w_full()
                .max_h(px(240.))
                .overflow_y_scroll()
                .rounded(px(theme.radius_sm))
                .bg(theme.canvas)
                .p(px(theme.space3))
                .text_size(px(theme.font_size_sm))
                .text_color(if empty { theme.text_muted } else { theme.text })
                .child(if empty {
                    t("settings.modules.playbackLogEmpty")
                } else {
                    snapshot
                }),
        )
}
