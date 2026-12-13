//! Detached presentation only; the voice session owns playback and the preview feed.

use std::sync::Arc;

use gpui_kit::*;
use stonks_ui::{fonts, i18n::t, theme::CurrentTheme, Theme};
use tokio::sync::watch;

use super::{super::window_open::PendingWindow, MusicActions, MusicCard, MusicLayout};

type OpenedPlayer = (AnyWindowHandle, Entity<MusicCard>);

/// Opens a native player centered on the supplied display. Apply snapshots to
/// the card using the window handle delivered to `on_open`.
/// `on_close` runs once on the GPUI thread after the view is released.
pub(super) fn open(
    display_id: Option<DisplayId>,
    frames: watch::Receiver<Option<Arc<RenderImage>>>,
    volume: u8,
    actions: MusicActions,
    on_close: impl FnOnce(&mut App) + 'static,
    on_open: impl FnOnce(gpui_kit::Result<OpenedPlayer>, &mut App) -> bool + 'static,
    cx: &mut App,
) -> PendingWindow {
    let bounds = Bounds::centered(display_id, size(px(720.), px(480.)), cx);
    PendingWindow::open(
        WindowOptions {
            app_id: Some("stonks-chat-gpui".into()),
            display_id,
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(360.), px(280.))),
            window_decorations: Some(WindowDecorations::Server),
            titlebar: Some(TitlebarOptions {
                title: Some(t("voice.sharedVideoPlayer").into()),
                ..Default::default()
            }),
            is_movable: true,
            is_resizable: true,
            ..Default::default()
        },
        cx,
        move |window, cx| {
            let card = cx.new(|cx| MusicCard::new(volume, actions, window, cx));
            cx.new(|cx| PlayerWindow::new(card, frames, on_close, window, cx))
        },
        move |result, cx| {
            let opened = result.map(|(handle, view)| (handle, view.read(cx).card.clone()));
            on_open(opened, cx)
        },
    )
}

struct PlayerWindow {
    card: Entity<MusicCard>,
    frame: Option<Arc<RenderImage>>,
    _card: Subscription,
    _theme: Subscription,
    _frames: Task<()>,
}

impl PlayerWindow {
    fn new(
        card: Entity<MusicCard>,
        mut frames: watch::Receiver<Option<Arc<RenderImage>>>,
        on_close: impl FnOnce(&mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_release(move |_, cx| cx.defer(on_close)).detach();
        let frame = frames.borrow_and_update().clone();
        let frame_updates = cx.spawn_in(window, async move |this, cx| loop {
            let closed = frames.changed().await.is_err();
            let frame = if closed {
                None
            } else {
                frames.borrow_and_update().clone()
            };
            let update = cx.update(|window, cx| {
                this.update(cx, |view, cx| {
                    if view.frame == frame {
                        return;
                    }
                    if let Some(old) = std::mem::replace(&mut view.frame, frame) {
                        let _ = window.drop_image(old);
                    }
                    cx.notify();
                })
            });
            // Losing the preview sender clears the stage but leaves controls available.
            if closed || !matches!(update, Ok(Ok(()))) {
                break;
            }
        });
        Self {
            _card: cx.observe(&card, |_, _, cx| cx.notify()),
            _theme: cx.observe_global::<CurrentTheme>(|_, cx| cx.notify()),
            _frames: frame_updates,
            card,
            frame,
        }
    }
}

impl Render for PlayerWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let card = self.card.read(cx);
        let padding = px(theme.space3);
        let width = (window.viewport_size().width - padding * 2.).max(px(0.));
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.canvas)
            .text_color(theme.text)
            .font_family(fonts::FAMILY)
            .child(
                div()
                    .id("music-player-preview")
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .bg(theme.media_surface)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(if let Some(frame) = &self.frame {
                        img(frame.clone())
                            .size_full()
                            .object_fit(ObjectFit::Contain)
                            .into_any_element()
                    } else {
                        div()
                            .text_color(theme.text_muted)
                            .child(t("voice.waitingSharedVideo"))
                            .into_any_element()
                    }),
            )
            .children(card.visible().then(|| {
                div().flex_shrink_0().p(padding).child(card.render_card(
                    &self.card,
                    MusicLayout::Horizontal,
                    width,
                    theme,
                    cx,
                ))
            }))
            .children(card.render_playlist(&self.card, theme, cx))
    }
}
