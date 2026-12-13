//! Shell panel and disclosure motion.

use super::*;
use gpui_kit::base::motion::{transition, Presence, PresenceSample, Transition};
use std::{f32::consts::FRAC_PI_2, time::Duration};

pub(super) fn settings_presence(
    id: EntityId,
    open: bool,
    window: &mut Window,
    cx: &mut App,
) -> PresenceSample {
    Presence::new(ElementId::from(("settings-visibility", id)), open)
        .transition(Transition::new(Duration::from_millis(180)))
        .sample(window, cx)
}

pub(super) fn settings_surface(
    layer: Div,
    content: impl IntoElement,
    phase: f32,
    closing: bool,
) -> Div {
    layer.child(
        div()
            .relative()
            .size_full()
            .top(px(12. * (1. - phase)))
            .opacity(phase)
            .child(content)
            .when(closing, |surface| {
                surface.child(div().absolute().inset_0().occlude())
            }),
    )
}

pub(super) fn slide(id: &'static str, open: bool, window: &mut Window, cx: &mut App) -> f32 {
    transition(
        id,
        if open { 1. } else { 0. },
        Transition::new(Duration::from_millis(180)),
        window,
        cx,
    )
    .clamp(0., 1.)
}

pub(super) struct Disclosure {
    progress: f32,
}

impl Disclosure {
    pub(super) fn new(id: String, collapsed: bool, window: &mut Window, cx: &mut App) -> Self {
        // The first target is adopted immediately. A later toggle starts from
        // the current progress, and reduced motion goes straight to the target.
        let progress = transition(
            id,
            if collapsed { 0. } else { 1. },
            Transition::new(Duration::from_millis(150)),
            window,
            cx,
        );
        Self { progress }
    }

    pub(super) fn chevron(&self, color: Rgba, size: f32) -> impl IntoElement {
        svg()
            .path("icons/chevron-right.svg")
            .text_color(color)
            .size(px(size))
            .flex_shrink_0()
            .with_transformation(Transformation::rotate(radians(self.progress * FRAC_PI_2)))
    }

    pub(super) fn has_rows(&self) -> bool {
        self.progress > 0.
    }

    pub(super) fn rows(&self, rows: Div, width: Pixels) -> AnyElement {
        if self.progress == 1. {
            return rows.into_any_element();
        }
        ClippedRows {
            rows: rows.w(width).into_any_element(),
            width,
            progress: self.progress,
        }
        .into_any_element()
    }
}

// During motion, lay the rows out at their normal width and full height. Only
// the space reserved for the group changes; rows (including voice rosters) do
// not compress. Measuring in the same frame avoids stale heights or a flash.
struct ClippedRows {
    rows: AnyElement,
    width: Pixels,
    progress: f32,
}

impl Element for ClippedRows {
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
        let measured = self.rows.layout_as_root(
            size(
                AvailableSpace::Definite(self.width),
                AvailableSpace::MaxContent,
            ),
            window,
            cx,
        );
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = (measured.height * self.progress).into();
        style.flex_shrink = 0.;
        (window.request_layout(style, [], cx), ())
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
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            self.rows.prepaint_at(bounds.origin, window, cx);
        });
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            self.rows.paint(window, cx);
        });
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::Disclosure;
    use gpui_kit::prelude::FluentBuilder;
    use gpui_kit::{
        canvas, div, px, AnyWindowHandle, AppContext, Context, IntoElement, ParentElement, Pixels,
        Render, Styled, Window, WindowOptions,
    };
    use std::{cell::Cell, rc::Rc};

    #[derive(Default)]
    struct DisclosureTest {
        collapsed: bool,
        progress_override: Option<f32>,
        layout: Rc<Cell<(Pixels, Pixels)>>,
    }

    impl Render for DisclosureTest {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let mut disclosure =
                Disclosure::new("test-disclosure".into(), self.collapsed, window, cx);
            if let Some(progress) = self.progress_override {
                disclosure.progress = progress;
            }
            let child_height = self.layout.clone();
            let marker_top = self.layout.clone();
            self.layout.set((px(0.), px(0.)));
            div()
                .flex()
                .flex_col()
                .w(px(100.))
                .when(disclosure.has_rows(), |list| {
                    list.child(
                        disclosure.rows(
                            div().flex().flex_col().pt(px(4.)).child(
                                canvas(
                                    move |bounds, _, _| {
                                        child_height.set((bounds.size.height, px(0.)))
                                    },
                                    |_, _, _, _| {},
                                )
                                .h(px(36.)),
                            ),
                            px(100.),
                        ),
                    )
                })
                .child(
                    canvas(
                        move |bounds, _, _| marker_top.set((marker_top.get().0, bounds.top())),
                        |_, _, _, _| {},
                    )
                    .h(px(1.)),
                )
        }
    }

    #[test]
    fn disclosure_starts_closed_and_reserves_only_the_revealed_height() {
        gpui_kit::platform::headless().run(|cx| {
            let layout = Rc::new(Cell::new((px(0.), px(0.))));
            let view_layout = layout.clone();
            let open = cx.open_window(WindowOptions::default(), move |_, cx| {
                cx.new(|_| DisclosureTest {
                    collapsed: true,
                    layout: view_layout,
                    ..DisclosureTest::default()
                })
            });
            cx.spawn(async move |cx| {
                let opened = open.await;
                cx.update(|cx| cx.quit());
                let handle = opened.unwrap();
                assert_eq!(layout.get(), (px(0.), px(0.)));

                let mut render = |collapsed, progress_override, reduced| {
                    cx.update(|cx| cx.set_reduce_motion(reduced));
                    handle
                        .update(cx, |view, _, cx| {
                            view.collapsed = collapsed;
                            view.progress_override = progress_override;
                            cx.notify();
                        })
                        .unwrap();
                    AnyWindowHandle::from(handle)
                        .update(cx, |_, window, cx| window.draw(cx).clear(cx))
                        .unwrap();
                    layout.get()
                };
                assert_eq!(render(false, None, false), (px(0.), px(0.)));
                assert_eq!(render(false, Some(0.5), false), (px(36.), px(20.)));
                assert_eq!(render(false, None, true), (px(36.), px(40.)));
                assert_eq!(render(true, None, true), (px(0.), px(0.)));
            })
            .detach();
        });
    }
}
