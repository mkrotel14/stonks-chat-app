//! Paint send content from its composer origin without moving the list's layout.

use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui_kit::*;

const DURATION: Duration = Duration::from_millis(200);

#[derive(Clone)]
pub(in super::super) struct Flight {
    origin: Point<Pixels>,
    queued: Instant,
    started: Rc<Cell<Option<Instant>>>,
}

impl Flight {
    pub(in super::super) fn new(origin: Point<Pixels>, queued: Instant) -> Self {
        Self {
            origin,
            queued,
            started: Default::default(),
        }
    }

    pub(in super::super) fn active(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started.get().unwrap_or(self.queued)) < DURATION
    }

    pub(super) fn wrap(flight: Option<&Self>, element: impl IntoElement, cx: &App) -> AnyElement {
        let child = element.into_any_element();
        if let Some(flight) = flight
            .filter(|flight| !cx.reduce_motion() && flight.active(cx.background_executor().now()))
        {
            MovingContent {
                flight: flight.clone(),
                child: Some(child),
            }
            .into_any_element()
        } else {
            child
        }
    }

    fn offset(&self, target: Point<Pixels>, now: Instant) -> Option<Point<Pixels>> {
        if !self.active(now) {
            return None;
        }
        let start = self.started.get().unwrap_or_else(|| {
            self.started.set(Some(now));
            now
        });
        let phase = now.saturating_duration_since(start).as_secs_f32() / DURATION.as_secs_f32();
        let remaining = (1. - phase).powi(3);
        Some((self.origin - target) * remaining)
    }
}

struct MovingContent {
    flight: Flight,
    child: Option<AnyElement>,
}

impl Element for MovingContent {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.as_mut().unwrap().request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let mask = window.content_mask();
        if !cx.reduce_motion()
            && mask.bounds.contains(&self.flight.origin)
            && !mask.bounds.intersect(&bounds).is_empty()
        {
            if let Some(offset) = self
                .flight
                .offset(bounds.origin, cx.background_executor().now())
            {
                // The composer is painted over the timeline. Draw the moving content
                // above it, but clip it to the conversation pane. Keep the normal
                // measured footprint and leave the row's controls at rest.
                window.defer_draw(
                    self.child.take().unwrap(),
                    window.element_offset() + offset,
                    0,
                    Some(mask),
                );
                window.request_animation_frame();
                return;
            }
        }
        self.child.as_mut().unwrap().prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(child) = &mut self.child {
            child.paint(window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Flight, DURATION};
    use gpui_kit::{point, px, Point};
    use std::time::{Duration, Instant};

    #[test]
    fn flight_starts_at_the_composer_and_eases_into_the_measured_destination() {
        let origin = point(px(25.), px(400.));
        let target = point(px(65.), px(320.));
        let now = Instant::now();
        let flight = Flight::new(origin, now);
        let first_paint = now + Duration::from_millis(16);
        assert_eq!(target + flight.offset(target, first_paint).unwrap(), origin);
        assert_eq!(
            flight.clone().offset(target, first_paint + DURATION / 2),
            Some(point(px(-5.), px(10.)))
        );
        assert_eq!(flight.offset(target, first_paint + DURATION), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn measured_list_keeps_its_layout_when_content_moves_or_motion_is_reduced() {
        use gpui_kit::{
            canvas, list, AnyWindowHandle, AppContext, Context, IntoElement, ListAlignment,
            ListState, Pixels, Render, Styled, Window, WindowOptions,
        };
        use std::{cell::Cell, rc::Rc};

        struct Measured {
            list: ListState,
            flight: Flight,
            content: Rc<Cell<Point<Pixels>>>,
            next: Rc<Cell<Point<Pixels>>>,
        }
        impl Render for Measured {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let flight = self.flight.clone();
                let content = self.content.clone();
                let next = self.next.clone();
                list(self.list.clone(), move |index, _, cx| {
                    let origin = if index == 0 {
                        content.clone()
                    } else {
                        next.clone()
                    };
                    let probe = canvas(
                        move |bounds, _, _| origin.set(bounds.origin),
                        |_, _, _, _| {},
                    )
                    .h(px(24.));
                    Flight::wrap((index == 0).then_some(&flight), probe, cx)
                })
                .w(px(180.))
                .h(px(140.))
            }
        }

        gpui_kit::platform::headless().run(|cx| {
            let content = Rc::new(Cell::new(Point::default()));
            let next = Rc::new(Cell::new(Point::default()));
            let origin = point(px(12.), px(80.));
            let (view_content, view_next) = (content.clone(), next.clone());
            let open = cx.open_window(WindowOptions::default(), move |_, cx| {
                cx.new(|cx| Measured {
                    list: ListState::new(2, ListAlignment::Top, px(0.)),
                    flight: Flight::new(origin, cx.background_executor().now()),
                    content: view_content,
                    next: view_next,
                })
            });
            cx.spawn(async move |cx| {
                let opened = open.await;
                cx.update(|cx| cx.quit());
                let window = opened.unwrap();
                assert_eq!(content.get(), origin);
                let normal = next.get();
                cx.update(|cx| cx.set_reduce_motion(true));
                window.update(cx, |_, _, cx| cx.notify()).unwrap();
                AnyWindowHandle::from(window)
                    .update(cx, |_, window, cx| window.draw(cx).clear(cx))
                    .unwrap();
                assert_ne!(content.get(), origin);
                assert_eq!(next.get(), normal);
                assert_eq!(next.get() - content.get(), point(px(0.), px(24.)));
            })
            .detach();
        });
    }

    #[test]
    fn an_unpainted_flight_expires() {
        let now = Instant::now();
        let flight = Flight::new(point(px(25.), px(400.)), now);
        assert_eq!(flight.offset(Point::default(), now + DURATION), None);
    }
}
