use super::*;
use gpui_kit::{
    component::input::{InputEvent, InputState},
    prelude::FluentBuilder,
};
use stonks_ui::{
    components::{Button, SettingsInput},
    i18n::t,
    Theme,
};

const NOTE_LIMIT: usize = 20;

pub(super) struct Editor {
    channel: String,
    had_note: bool,
    input: Entity<InputState>,
    position: Point<Pixels>,
    _subscription: Subscription,
}

pub(super) struct Reader {
    channel: String,
    participant: String,
    position: Point<Pixels>,
}

impl Voice {
    pub(super) fn can_edit_away_note(&self, channel: &str) -> bool {
        self.roster_state().is_some_and(|state| {
            state.channel_id == channel
                && state.phase == VoicePhase::Connected
                && state.muted
                && state.can_publish_data
        })
    }

    fn open_away_editor(
        &mut self,
        channel: &str,
        participant: &str,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self
            .roster_state()
            .filter(|_| self.can_edit_away_note(channel))
        else {
            return;
        };
        let note = state.away_notes.get(participant).cloned();
        let input = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            if let Some(note) = &note {
                input.set_value(note.clone(), window, cx);
            }
            input
        });
        window.focus(&input.focus_handle(cx), cx);
        let subscription = cx.subscribe(&input, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        self.away_reader = None;
        self.away_editor = Some(Editor {
            channel: channel.to_owned(),
            had_note: note.is_some(),
            input,
            position,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn save_away_note(&mut self, clear: bool, cx: &mut Context<Self>) {
        let Some(editor) = &self.away_editor else {
            return;
        };
        let Some(call) = self
            .call
            .as_ref()
            .filter(|_| self.can_edit_away_note(&editor.channel))
        else {
            return;
        };
        let note = if clear {
            None
        } else {
            let value = editor.input.read(cx).value();
            let Some(note) = valid_note(&value) else {
                return;
            };
            Some(note.to_owned())
        };
        let (reply, result) = oneshot::channel();
        if call.controls.try_send(Control::Away(note, reply)).is_err() {
            return;
        }
        self.away_editor = None;
        cx.notify();
        let controls = call.controls.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(Err(error)) = result.await {
                let _ = this.update(cx, |this, cx| {
                    if this.call.as_ref().is_some_and(|call| {
                        call.stop.is_some() && call.controls.same_channel(&controls)
                    }) {
                        this.error = Some(error);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub(super) fn render_away_editor(&self, theme: Theme, cx: &mut Context<Self>) -> Option<Div> {
        let editor = self
            .away_editor
            .as_ref()
            .filter(|editor| self.can_edit_away_note(&editor.channel))?;
        let title = t(if editor.had_note {
            "voice.editAwayNote"
        } else {
            "voice.addAwayNote"
        });
        let value = editor.input.read(cx).value();
        let voice = cx.entity();
        let surface = dismissible(surface("away-note-editor", &title, theme), move |cx| {
            voice.update(cx, |this, cx| {
                this.away_editor = None;
                cx.notify();
            });
        })
        .child(SettingsInput::new(&editor.input, theme).label(title))
        .child(
            div()
                .text_color(theme.text_muted)
                .child(t("voice.awayNoteLimit")),
        )
        .child(
            div()
                .flex()
                .justify_end()
                .gap(px(theme.space2))
                .when(editor.had_note, |actions| {
                    actions.child(
                        Button::new("away-note-clear", theme)
                            .label(t("voice.clearAwayNote"))
                            .on_click(cx.listener(|this, _, _, cx| this.save_away_note(true, cx))),
                    )
                })
                .child(
                    Button::new("away-note-cancel", theme)
                        .label(t("common.cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.away_editor = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("away-note-save", theme)
                        .label(t("common.save"))
                        .disabled(valid_note(&value).is_none())
                        .on_click(cx.listener(|this, _, _, cx| this.save_away_note(false, cx))),
                ),
        );
        Some(popup(editor.position, surface))
    }
}

pub(super) fn editor_badge(
    badge: Stateful<Div>,
    voice: &Entity<Voice>,
    channel: &str,
    participant: &str,
) -> Stateful<Div> {
    let (voice, channel, participant) = (voice.clone(), channel.to_owned(), participant.to_owned());
    badge
        .role(Role::Button)
        .tab_index(0)
        .cursor_pointer()
        .on_click(move |event, window, cx| {
            voice.update(cx, |this, cx| {
                this.open_away_editor(&channel, &participant, event.position(), window, cx);
            });
            cx.stop_propagation();
        })
}

pub(super) fn reader_badge(
    badge: Stateful<Div>,
    voice: &Entity<Voice>,
    channel: &str,
    participant: &str,
    note: &str,
    theme: Theme,
    cx: &App,
) -> Stateful<Div> {
    let title = t("voice.readAwayNote");
    let panel = voice
        .read(cx)
        .away_reader
        .as_ref()
        .filter(|p| p.channel == channel && p.participant == participant);
    let open = panel.is_some();
    let reader = panel.map(|panel| {
        let voice = voice.clone();
        popup(
            panel.position,
            dismissible(surface("away-note-reader", &title, theme), move |cx| {
                voice.update(cx, |this, cx| {
                    this.away_reader = None;
                    cx.notify();
                });
            })
            .child(div().child(note.to_owned())),
        )
    });
    let (voice, channel, participant) = (voice.clone(), channel.to_owned(), participant.to_owned());
    badge
        .relative()
        .role(Role::Button)
        .tab_index(0)
        .cursor_pointer()
        .aria_label(title)
        .aria_expanded(open)
        .on_click(move |event, _, cx| {
            voice.update(cx, |this, cx| {
                if this.roster_state().is_some_and(|s| {
                    s.channel_id == channel && s.away_notes.contains_key(&participant)
                }) {
                    this.away_editor = None;
                    this.away_reader = Some(Reader {
                        channel: channel.clone(),
                        participant: participant.clone(),
                        position: event.position(),
                    });
                    cx.notify();
                }
            });
            cx.stop_propagation();
        })
        .children(reader)
}

fn surface(id: &'static str, title: &str, theme: Theme) -> Stateful<Div> {
    div()
        .id(id)
        .role(Role::Dialog)
        .aria_label(title.to_owned())
        .occlude()
        .w(px(240.))
        .flex()
        .flex_col()
        .gap(px(theme.space2))
        .p(px(theme.space3))
        .rounded(px(theme.radius_md))
        .border_1()
        .border_color(theme.outline)
        .bg(theme.surface_raised)
        .text_color(theme.text)
        .text_size(px(theme.font_size_sm))
}

fn dismissible(
    surface: Stateful<Div>,
    close: impl Fn(&mut App) + Clone + 'static,
) -> Stateful<Div> {
    surface
        .on_click(|_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_down_out({
            let close = close.clone();
            move |_, _, cx| close(cx)
        })
        .capture_key_down(move |event, window, cx| {
            if event.keystroke.key == "escape" {
                close(cx);
                window.prevent_default();
                cx.stop_propagation();
            }
        })
}

fn popup(position: Point<Pixels>, surface: Stateful<Div>) -> Div {
    div().absolute().inset_0().child(
        deferred(
            anchored()
                .anchor(Anchor::TopLeft)
                .position_mode(AnchoredPositionMode::Window)
                .position(position)
                .snap_to_window_with_margin(px(8.))
                .child(surface),
        )
        .with_priority(1),
    )
}

fn valid_note(value: &str) -> Option<&str> {
    let note = value.trim();
    (!note.is_empty() && note.chars().count() <= NOTE_LIMIT).then_some(note)
}

#[cfg(test)]
mod tests {
    use super::valid_note;

    #[test]
    fn note_validation_trims_and_counts_unicode_scalars() {
        assert_eq!(valid_note("   "), None);
        assert_eq!(valid_note("  back soon  "), Some("back soon"));
        assert!(valid_note(&"é".repeat(20)).is_some());
        assert!(valid_note(&"é".repeat(21)).is_none());
    }
}
