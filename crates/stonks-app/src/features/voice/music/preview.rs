use std::sync::Arc;

use gpui_kit::*;
use stonks_ui::{i18n::t, Theme};
use tokio::sync::watch;

/// Owns the thumbnail's redraws so new frames don't refresh the entire call UI.
pub(super) struct Preview {
    frame: Option<Arc<RenderImage>>,
    _frames: Task<()>,
}

impl Preview {
    pub(super) fn new(
        mut frames: watch::Receiver<Option<Arc<RenderImage>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let frame = frames.borrow_and_update().clone();
        let task = cx.spawn_in(window, async move |this, cx| loop {
            let closed = frames.changed().await.is_err();
            let next = (!closed)
                .then(|| frames.borrow_and_update().clone())
                .flatten();
            let update = cx.update(|window, cx| {
                this.update(cx, |view, cx| {
                    if view.frame == next {
                        return;
                    }
                    if let Some(old) = std::mem::replace(&mut view.frame, next) {
                        let _ = window.drop_image(old);
                    }
                    cx.notify();
                })
            });
            if closed || !matches!(update, Ok(Ok(()))) {
                break;
            }
        });
        Self {
            frame,
            _frames: task,
        }
    }
}

impl Render for Preview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        div()
            .w_full()
            .h(px(96.))
            .rounded(px(theme.radius_sm))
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
                    .text_size(px(theme.font_size_xs))
                    .child(t("voice.waitingSharedVideo"))
                    .into_any_element()
            })
    }
}
