//! Pinned Settings headers. Only the page body participates in native scrolling.
use gpui_kit::*;
use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};
use stonks_ui::{
    components::{Button, ButtonVariant},
    i18n::t,
    Theme,
};

const TRANSITION: Duration = Duration::from_millis(150);

pub(crate) fn back_button(id: &'static str, theme: Theme) -> Button {
    let label = t("common.back");
    Button::new(id, theme)
        .variant(ButtonVariant::IconSmall)
        .accessibility_label(label.clone())
        .tooltip(label)
        .leading(
            svg()
                .path("icons/chevron-right.svg")
                .size(px(18.))
                .text_color(theme.text)
                .with_transformation(Transformation::rotate(radians(std::f32::consts::PI))),
        )
}

#[derive(Default)]
pub(crate) struct SettingsScroll {
    handle: ScrollHandle,
    compact: Rc<Cell<bool>>,
    motion: HeaderMotion,
}

impl SettingsScroll {
    pub(crate) fn body(&self, id: &'static str) -> Stateful<Div> {
        let handle = self.handle.clone();
        let compact = self.compact.clone();
        div()
            .on_children_prepainted(move |_, window, _| {
                // Prepaint runs after GPUI clamps the offset to the current body
                // bounds. Native scroll already invalidates this view; only a
                // change of header target needs an extra frame here.
                let next = compact_target(compact.get(), -f32::from(handle.offset().y));
                if next != compact.replace(next) {
                    window.request_animation_frame();
                }
            })
            .id(id)
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .track_scroll(&self.handle)
    }

    pub(crate) fn header(
        &mut self,
        theme: Theme,
        narrow: bool,
        window: &Window,
        cx: &App,
    ) -> HeaderStyle {
        let progress = self.motion.sample(
            self.compact.get(),
            cx.background_executor().now(),
            cx.reduce_motion(),
        );
        if self.motion.transition.is_some() {
            window.request_animation_frame();
        }
        HeaderStyle {
            theme,
            narrow,
            progress,
        }
    }
}

fn compact_target(compact: bool, distance: f32) -> bool {
    // The dead band is wider than the header's height change, so a short
    // scroll range clamped by the growing viewport cannot toggle us back.
    if compact {
        distance > 4.
    } else {
        distance >= 56.
    }
}

#[derive(Default)]
struct HeaderMotion {
    compact: bool,
    transition: Option<(Instant, f32)>,
}

impl HeaderMotion {
    fn sample(&mut self, compact: bool, now: Instant, reduced_motion: bool) -> f32 {
        if reduced_motion {
            self.compact = compact;
            self.transition = None;
            return if compact { 1. } else { 0. };
        }
        let target = if self.compact { 1. } else { 0. };
        let mut progress = target;
        if let Some((start, from)) = self.transition {
            let elapsed = now.saturating_duration_since(start);
            if elapsed >= TRANSITION {
                self.transition = None;
            } else {
                let phase = elapsed.as_secs_f32() / TRANSITION.as_secs_f32();
                let eased = 1. - (1. - phase).powi(3);
                progress = from + (target - from) * eased;
            }
        }
        if compact != self.compact {
            self.compact = compact;
            self.transition = Some((now, progress));
        }
        progress
    }
}

pub(crate) struct HeaderStyle {
    theme: Theme,
    narrow: bool,
    progress: f32,
}

impl HeaderStyle {
    pub(crate) fn row(&self) -> Div {
        let theme = self.theme;
        let expanded_top = if self.narrow { 16. } else { 28. };
        let top = expanded_top + (theme.space2 - expanded_top) * self.progress;
        div()
            .flex()
            .flex_shrink_0()
            .min_w_0()
            .items_center()
            .gap(px(theme.space2))
            .px(px(if self.narrow { 16. } else { 36. }))
            .pt(px(top))
            .pb(px(if self.narrow { top } else { theme.space2 }))
            .text_color(theme.text)
    }

    pub(crate) fn heading(&self) -> Div {
        div().flex().flex_col().flex_1().min_w_0()
    }

    pub(crate) fn body_with_fade(&self, body: impl IntoElement) -> Div {
        let surface = self.theme.surface;
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(body)
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(px(12.))
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(surface, 0.),
                        linear_color_stop(Rgba { a: 0., ..surface }, 1.),
                    )),
            )
    }

    pub(crate) fn title<E: Styled>(&self, title: E) -> E {
        let size = 27. + (self.theme.font_size_xl - 27.) * self.progress;
        title
            .max_w_full()
            .text_ellipsis()
            .text_size(px(size))
            .line_height(px(size * self.theme.line_height_compact))
            .font_weight(FontWeight::BOLD)
    }

    pub(crate) fn eyebrow(&self, text: String, size: f32, line_height: f32) -> Option<Div> {
        let expanded = 1. - self.progress;
        (expanded > 0.).then(|| {
            div()
                .h(px((line_height + self.theme.space1) * expanded))
                .overflow_hidden()
                .opacity(expanded)
                .child(
                    div()
                        .text_ellipsis()
                        .text_size(px(size))
                        .line_height(px(line_height))
                        .font_weight(FontWeight(750.))
                        .text_color(self.theme.text_muted)
                        .child(text),
                )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{compact_target, HeaderMotion, TRANSITION};
    use std::time::Instant;

    #[test]
    fn clamping_the_offset_after_compaction_does_not_expand_the_header() {
        assert!(!compact_target(false, 55.));
        assert!(compact_target(false, 56.));
        assert!(compact_target(true, 56. - 42.));
        assert!(!compact_target(true, 4.));
        assert!(!compact_target(true, 0.));
    }

    #[test]
    fn transition_reverses_from_its_current_position_and_settles() {
        let mut motion = HeaderMotion::default();
        let now = Instant::now();
        assert_eq!(motion.sample(true, now, false), 0.);
        let midpoint = now + TRANSITION / 2;
        let progress = motion.sample(true, midpoint, false);
        assert!(progress > 0. && progress < 1.);
        assert_eq!(motion.sample(false, midpoint, false), progress);
        assert_eq!(motion.sample(false, midpoint + TRANSITION, false), 0.);
        assert!(motion.transition.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn compact_header_centers_title_between_controls_of_different_heights() {
        use super::HeaderStyle;
        use gpui_kit::*;
        use std::{cell::RefCell, rc::Rc};

        struct HeaderLayout(Rc<RefCell<Vec<Pixels>>>);

        impl Render for HeaderLayout {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let header = HeaderStyle {
                    theme: stonks_ui::Theme::dark(),
                    narrow: true,
                    progress: 1.,
                };
                self.0.borrow_mut().clear();
                let measure = |height: f32| {
                    let centers = self.0.clone();
                    canvas(
                        move |bounds, _, _| {
                            centers
                                .borrow_mut()
                                .push(bounds.top() + bounds.size.height / 2.);
                        },
                        |_, _, _, _| {},
                    )
                    .w(px(32.))
                    .h(px(height))
                };
                header
                    .row()
                    .child(measure(29.))
                    .child(header.heading().child(measure(21.)))
                    .child(measure(36.))
            }
        }

        platform::headless().run(|cx| {
            let open = cx.open_window(WindowOptions::default(), |_, cx| {
                cx.new(|_| HeaderLayout(Rc::default()))
            });
            cx.spawn(async move |cx| {
                let opened = open.await;
                cx.update(|cx| cx.quit());
                opened
                    .unwrap()
                    .update(cx, |layout, _, _| {
                        let centers = layout.0.borrow();
                        assert_eq!(centers.len(), 3);
                        assert!(centers
                            .iter()
                            .all(|center| (*center - centers[1]).abs() <= px(0.5)));
                    })
                    .unwrap();
            })
            .detach();
        });
    }

    #[test]
    fn reduced_motion_snaps_and_cancels_animation() {
        let mut motion = HeaderMotion::default();
        let now = Instant::now();
        motion.sample(true, now, false);
        assert_eq!(motion.sample(true, now, true), 1.);
        assert_eq!(motion.sample(false, now, true), 0.);
        assert!(motion.transition.is_none());
    }
}
