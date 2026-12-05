use super::geometry::{Geometry, ImageFrame};
use gpui_kit::*;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const DURATION: Duration = Duration::from_millis(220);

pub(super) struct Opening {
    source: ImageFrame,
    viewport: Size<Pixels>,
    start: Option<Instant>,
}

impl Opening {
    pub fn new(source: ImageFrame, viewport: Size<Pixels>) -> Self {
        Self {
            source,
            viewport,
            start: None,
        }
    }

    pub fn sample(
        &mut self,
        window: &Window,
        cx: &App,
        geometry: &Geometry,
        image: &RenderImage,
    ) -> Option<(ImageFrame, f32)> {
        // The source was measured in window coordinates before opening. Do not
        // reuse it across a resize or continue moving if the preference changes.
        if cx.reduce_motion() || window.viewport_size() != self.viewport {
            return None;
        }
        let now = cx.background_executor().now();
        let elapsed = now.duration_since(*self.start.get_or_insert(now));
        if elapsed >= DURATION {
            return None;
        }
        let destination = ImageFrame::fitted(
            geometry.image_bounds(),
            Bounds {
                origin: Point::default(),
                size: self.viewport,
            },
            &ObjectFit::Contain,
            image.size(0),
        )?;
        let fraction = elapsed.as_secs_f32() / DURATION.as_secs_f32();
        let phase = 1. - (1. - fraction).powi(3);
        window.request_animation_frame();
        Some((self.source.interpolate(destination, phase), phase))
    }
}

pub(super) fn element(
    frame: ImageFrame,
    image: Arc<RenderImage>,
    label: String,
) -> impl IntoElement {
    // Animate outside the inset scroll stage so the thumbnail can start anywhere
    // in the window. Only the visible rectangle participates in hit testing.
    div()
        .id("image-viewer-opening")
        .absolute()
        .left(frame.clip.origin.x)
        .top(frame.clip.origin.y)
        .w(frame.clip.size.width)
        .h(frame.clip.size.height)
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(
            img(image)
                .id("image-viewer-opening-image")
                .aria_label(label)
                .absolute()
                .left(frame.image.origin.x - frame.clip.origin.x)
                .top(frame.image.origin.y - frame.clip.origin.y)
                .w(frame.image.size.width)
                .h(frame.image.size.height)
                .object_fit(ObjectFit::Fill),
        )
}
