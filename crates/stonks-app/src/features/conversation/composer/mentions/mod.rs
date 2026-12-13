//! Mention completion and the shared composer suggestion popup.
use super::{emoji::suggestions::Choice as EmojiChoice, Composer};
use gpui_kit::*;
use model::{Candidate, Kind};
use std::ops::Range;
use stonks_core::{
    connection::{AppSnapshot, ClientChannel},
    voice::MediaMode,
};
use stonks_ui::{
    components::{avatar, Button, ButtonVariant},
    Theme,
};

mod model;
pub(super) use model::{reconcile, replace_ranges, serialize, DraftMention};

#[derive(Default)]
pub(super) struct Mentions {
    candidates: Vec<Candidate>,
    // These fields track the one active popup, whether it shows mentions or emoji.
    pub open: bool,
    pub selected: usize,
    scroll: ScrollHandle,
}

impl Mentions {
    pub(super) fn selected(&self, count: usize) -> usize {
        if self.selected < count {
            self.selected
        } else {
            0
        }
    }

    fn navigate(&mut self, count: usize, forward: bool) {
        let step = if forward { 1 } else { count - 1 };
        self.selected = (self.selected(count) + step) % count;
        self.scroll.scroll_to_item(self.selected);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SuggestionKey {
    Previous,
    Next,
    Accept,
    AcceptMention,
    Dismiss,
}

impl SuggestionKey {
    fn from_keystroke(key: &Keystroke) -> Option<Self> {
        if key.modifiers.control || key.modifiers.platform || key.modifiers.alt {
            return None;
        }
        match (key.key.as_str(), key.modifiers.shift) {
            ("up", false) => Some(Self::Previous),
            ("down", false) => Some(Self::Next),
            ("tab", false) => Some(Self::Accept),
            // Preserve mention completion on Enter and Shift+Tab. For emoji,
            // these keep their normal editor behavior (send and focus traversal).
            ("enter", false) | ("tab", true) => Some(Self::AcceptMention),
            ("escape", _) => Some(Self::Dismiss),
            _ => None,
        }
    }
}

#[derive(Clone)]
pub(super) enum SuggestionChoice {
    Mention(String),
    Emoji(EmojiChoice),
}

pub(super) struct SuggestionRow {
    pub label: String,
    pub detail: Option<String>,
    pub icon: AnyElement,
    pub choice: SuggestionChoice,
}

impl Composer {
    pub(crate) fn sync_mentions(
        &mut self,
        channel: &ClientChannel,
        snapshot: &AppSnapshot,
        autumn: Option<&str>,
        everyone: bool,
        roles: bool,
        playback_available: bool,
        cx: &mut Context<Self>,
    ) {
        let candidates = model::candidates(
            channel,
            snapshot,
            autumn,
            everyone,
            roles,
            playback_available,
        );
        if candidates != self.mentions.candidates {
            self.mentions.candidates = candidates;
            self.mentions.selected = 0;
            cx.notify();
        }
    }

    fn mention_completion(&self, cx: &App) -> Option<(Range<usize>, Vec<&Candidate>)> {
        let caret = self.suggestion_caret(cx)?;
        model::complete(
            self.input.read(cx).value().as_ref(),
            caret,
            &self.mentions.candidates,
        )
    }

    pub(super) fn suggestion_key(
        &mut self,
        key: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = SuggestionKey::from_keystroke(key) else {
            return;
        };
        if !self.editor_focused(window, cx) {
            return;
        }
        let (count, choice) = if let Some((_, matches)) = self.mention_completion(cx) {
            let count = matches.len();
            (
                count,
                SuggestionChoice::Mention(matches[self.mentions.selected(count)].token.clone()),
            )
        } else if key != SuggestionKey::AcceptMention {
            let Some((_, matches)) = self.emoji_completion(cx) else {
                return;
            };
            let count = matches.len();
            (
                count,
                SuggestionChoice::Emoji(matches[self.mentions.selected(count)].choice()),
            )
        } else {
            return;
        };
        match key {
            SuggestionKey::Previous => self.mentions.navigate(count, false),
            SuggestionKey::Next => self.mentions.navigate(count, true),
            SuggestionKey::Dismiss => self.mentions.open = false,
            SuggestionKey::Accept | SuggestionKey::AcceptMention => {
                self.choose_suggestion(&choice, window, cx)
            }
        }
        window.prevent_default();
        cx.stop_propagation();
        cx.notify();
    }

    fn choose_suggestion(
        &mut self,
        choice: &SuggestionChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match choice {
            SuggestionChoice::Mention(token) => self.choose_mention(token, window, cx),
            SuggestionChoice::Emoji(choice) => self.choose_emoji_suggestion(choice, window, cx),
        }
    }

    fn choose_mention(&mut self, token: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.state.edit(self.input.read(cx).value().to_string());
        let Some((range, matches)) = self.mention_completion(cx) else {
            return;
        };
        let Some(candidate) = matches
            .into_iter()
            .find(|candidate| candidate.token == token)
            .cloned()
        else {
            return;
        };
        let label = candidate.display();
        let inserted = format!("{label} ");
        self.input.update(cx, |input, cx| {
            input.set_selected_range(range.clone(), cx);
            input.replace(inserted.clone(), window, cx);
            input.focus(window, cx);
        });
        let text = self.input.read(cx).value().to_string();
        let mention = candidate.into_draft_mention(range.start, label);
        self.spellcheck.invalidate();
        self.state
            .insert_mention(text, range, inserted.len(), mention);
        self.mentions.open = false;
        self.mentions.selected = 0;
        self.changed(cx);
        cx.notify();
    }

    pub(super) fn suggestion_popup(
        &self,
        window: &Window,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.editor_focused(window, cx) {
            return None;
        }
        self.mention_popup(theme, cx)
            .or_else(|| self.emoji_suggestion_popup(theme, cx))
    }

    fn mention_popup(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (_, matches) = self.mention_completion(cx)?;
        let matches: Vec<_> = matches.into_iter().cloned().collect();
        let selected = self.mentions.selected(matches.len());
        let rows = matches
            .into_iter()
            .enumerate()
            .map(|(index, candidate)| {
                let label = candidate.display();
                let glyph = match candidate.kind {
                    Kind::Role => "●",
                    Kind::Media(MediaMode::Music) => "♫",
                    Kind::Media(MediaMode::Video) => "▶",
                    _ => "@",
                };
                let tint = candidate
                    .colour
                    .as_deref()
                    .and_then(|value| {
                        let hex = value.strip_prefix('#')?;
                        (hex.len() == 6)
                            .then(|| u32::from_str_radix(hex, 16).ok().map(rgb))
                            .flatten()
                    })
                    .unwrap_or(theme.text);
                let image = self.mention_image(candidate.image.as_deref(), cx);
                let icon = if image.is_some() {
                    avatar(theme, &label, 30., image)
                } else {
                    div()
                        .size(px(30.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(theme.radius_pill))
                        .bg(theme.surface_interactive)
                        .text_color(tint)
                        .text_size(px(theme.font_size_md))
                        .child(glyph)
                };
                self.suggestion_row(
                    index,
                    index == selected,
                    SuggestionRow {
                        label,
                        detail: candidate.detail,
                        icon: icon.into_any_element(),
                        choice: SuggestionChoice::Mention(candidate.token),
                    },
                    theme,
                    cx,
                )
            })
            .collect::<Vec<_>>();
        Some(self.suggestion_panel(
            "composer-mention-completions",
            "Mention suggestions",
            rows,
            theme,
        ))
    }

    pub(super) fn suggestion_row(
        &self,
        index: usize,
        selected: bool,
        row: SuggestionRow,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pointer_choice = row.choice.clone();
        div()
            .id(("suggestion-option", index))
            .flex_shrink_0()
            .role(Role::ListBoxOption)
            .aria_selected(selected)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    // Commit before the button can move focus away from the editor.
                    window.prevent_default();
                    cx.stop_propagation();
                    this.choose_suggestion(&pointer_choice, window, cx);
                }),
            )
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered && this.mentions.selected != index {
                    this.mentions.selected = index;
                    cx.notify();
                }
            }))
            .child(
                Button::new(("composer-suggestion", index), *theme)
                    .variant(ButtonVariant::Nav)
                    .selected(selected)
                    .accessibility_label(row.label.clone())
                    .leading(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(theme.space2))
                            .min_w_0()
                            .child(row.icon)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .truncate()
                                            .font_weight(FontWeight::BOLD)
                                            .child(row.label),
                                    )
                                    .children(row.detail.map(|detail| {
                                        div()
                                            .truncate()
                                            .text_size(px(theme.font_size_xs))
                                            .text_color(theme.text_muted)
                                            .child(detail)
                                    })),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose_suggestion(&row.choice, window, cx)
                    })),
            )
            .into_any_element()
    }

    pub(super) fn suggestion_panel(
        &self,
        id: &'static str,
        label: &'static str,
        rows: Vec<AnyElement>,
        theme: &Theme,
    ) -> AnyElement {
        div()
            .absolute()
            .left(px(44.))
            .right(px(44.))
            .bottom(relative(1.))
            .pb(px(8.))
            .child(
                deferred(
                    div()
                        .id(id)
                        .role(Role::ListBox)
                        .aria_label(label)
                        .occlude()
                        .flex()
                        .flex_col()
                        .max_h(px(310.))
                        .overflow_y_scroll()
                        .track_scroll(&self.mentions.scroll)
                        .p(px(6.))
                        .rounded(px(theme.radius_md))
                        .border_1()
                        .border_color(theme.outline)
                        .bg(theme.surface_raised)
                        .shadow(vec![BoxShadow {
                            color: theme.shadow_md.color.into(),
                            offset: point(px(0.), px(theme.shadow_md.dy)),
                            blur_radius: px(theme.shadow_md.blur),
                            spread_radius: px(0.),
                            inset: false,
                        }])
                        .children(rows),
                )
                .with_priority(1),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{Mentions, SuggestionKey};
    use gpui_kit::Keystroke;

    #[test]
    fn suggestion_keys_preserve_editor_selection_and_mention_only_acceptance() {
        for (key, expected) in [
            ("up", Some(SuggestionKey::Previous)),
            ("down", Some(SuggestionKey::Next)),
            ("tab", Some(SuggestionKey::Accept)),
            ("enter", Some(SuggestionKey::AcceptMention)),
            ("shift-tab", Some(SuggestionKey::AcceptMention)),
            ("escape", Some(SuggestionKey::Dismiss)),
            ("shift-up", None),
            ("shift-down", None),
            ("shift-enter", None),
            ("ctrl-tab", None),
            ("alt-down", None),
        ] {
            let keystroke = Keystroke::parse(key).unwrap();
            assert_eq!(SuggestionKey::from_keystroke(&keystroke), expected, "{key}");
        }
    }

    #[test]
    fn suggestion_navigation_wraps_in_both_directions() {
        let mut mentions = Mentions::default();
        mentions.navigate(3, false);
        assert_eq!(mentions.selected, 2);
        mentions.navigate(3, true);
        assert_eq!(mentions.selected, 0);
        mentions.navigate(3, true);
        assert_eq!(mentions.selected, 1);
        assert_eq!(mentions.selected(1), 0);
    }
}
