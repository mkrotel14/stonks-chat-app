use gpui_kit::{point, px, size, Bounds, DevicePixels, ObjectFit, Pixels, Size};

#[derive(Clone, Copy)]
pub(super) struct Zoom(u8);
impl Default for Zoom {
    fn default() -> Self {
        Self(4)
    }
}
impl Zoom {
    pub fn value(self) -> f32 {
        f32::from(self.0) / 4.
    }
    pub fn can_increase(self) -> bool {
        self.0 < 16
    }
    pub fn can_decrease(self) -> bool {
        self.0 > 1
    }
    pub fn change(&mut self, direction: i8) -> bool {
        let next = (i16::from(self.0) + i16::from(direction)).clamp(1, 16) as u8;
        let changed = next != self.0;
        self.0 = next;
        changed
    }
}
/// Metadata stabilizes a warm thumbnail while the full image loads. Once
/// loaded, decoded pixels are authoritative, as HTML naturalWidth/Height are.
pub(super) fn natural_size(
    metadata: Option<(u32, u32)>,
    decoded: Option<(u32, u32)>,
    ready: bool,
) -> (f32, f32) {
    let valid = |dimensions: &(u32, u32)| dimensions.0 > 0 && dimensions.1 > 0;
    let metadata = metadata.filter(valid);
    let decoded = decoded.filter(valid);
    let natural = if ready {
        decoded.or(metadata)
    } else {
        metadata.or(decoded)
    };
    natural
        .map(|(width, height)| (width as f32, height as f32))
        .unwrap_or_default()
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Insets {
    pub top: f32,
    pub side: f32,
    pub bottom: f32,
    pub chrome: f32,
}
#[derive(Debug, PartialEq)]
pub(super) struct Geometry {
    pub insets: Insets,
    pub image: (f32, f32),
    pub content: (f32, f32),
    pub image_origin: (f32, f32),
}
impl Geometry {
    pub fn new(viewport: (f32, f32), natural: (f32, f32), zoom: f32) -> Self {
        let small = viewport.0 <= 560. || viewport.1 <= 420.;
        let insets = if small {
            Insets {
                top: 64.,
                side: 12.,
                bottom: 12.,
                chrome: 10.,
            }
        } else {
            Insets {
                top: 76.,
                side: 32.,
                bottom: 32.,
                chrome: 20.,
            }
        };
        let available = (
            (viewport.0 - insets.side * 2.).max(0.),
            (viewport.1 - insets.top - insets.bottom).max(0.),
        );
        let valid =
            natural.0.is_finite() && natural.1.is_finite() && natural.0 > 0. && natural.1 > 0.;
        let fit = if valid {
            1_f32
                .min(available.0 / natural.0)
                .min(available.1 / natural.1)
        } else {
            0.
        };
        let image = if valid {
            (
                natural.0 * fit * zoom.clamp(0.25, 4.),
                natural.1 * fit * zoom.clamp(0.25, 4.),
            )
        } else {
            (0., 0.)
        };
        let content = (available.0.max(image.0), available.1.max(image.1));
        let image_origin = (
            (available.0 - image.0).max(0.) / 2.,
            (available.1 - image.1).max(0.) / 2.,
        );
        Self {
            insets,
            image,
            content,
            image_origin,
        }
    }

    /// Fitted image box in the full-window overlay, before scroll offset.
    pub fn image_bounds(&self) -> Bounds<Pixels> {
        Bounds {
            origin: point(
                px(self.insets.side + self.image_origin.0),
                px(self.insets.top + self.image_origin.1),
            ),
            size: size(px(self.image.0), px(self.image.1)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ImageFrame {
    pub image: Bounds<Pixels>,
    pub clip: Bounds<Pixels>,
}

impl ImageFrame {
    pub fn fitted(
        bounds: Bounds<Pixels>,
        mask: Bounds<Pixels>,
        fit: &ObjectFit,
        pixels: Size<DevicePixels>,
    ) -> Option<Self> {
        let usable = |bounds: Bounds<Pixels>| {
            [
                bounds.origin.x,
                bounds.origin.y,
                bounds.size.width,
                bounds.size.height,
            ]
            .into_iter()
            .all(|value| f32::from(value).is_finite())
                && bounds.size.width > px(0.)
                && bounds.size.height > px(0.)
        };
        if !usable(bounds) || !usable(mask) || pixels.width.0 <= 0 || pixels.height.0 <= 0 {
            return None;
        }
        let image = fit.get_bounds(bounds, pixels);
        let clip = image.intersect(&bounds).intersect(&mask);
        (usable(image) && usable(clip)).then_some(Self { image, clip })
    }

    pub fn interpolate(self, end: Self, phase: f32) -> Self {
        let lerp = |a: Pixels, b: Pixels| a + (b - a) * phase;
        let rect = |a: Bounds<Pixels>, b: Bounds<Pixels>| Bounds {
            origin: point(lerp(a.origin.x, b.origin.x), lerp(a.origin.y, b.origin.y)),
            size: size(
                lerp(a.size.width, b.size.width),
                lerp(a.size.height, b.size.height),
            ),
        };
        Self {
            image: rect(self.image, end.image),
            clip: rect(self.clip, end.clip),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{natural_size, Geometry, ImageFrame, Zoom};
    use gpui_kit::{point, px, size, Bounds, DevicePixels, ObjectFit, Pixels};

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        }
    }

    #[test]
    fn contained_thumbnail_grows_from_the_painted_pixels_to_the_wide_stage() {
        let pixels = size(DevicePixels(400), DevicePixels(200));
        let viewport = rect(0., 0., 1000., 800.);
        let from = ImageFrame::fitted(
            rect(220., 320., 200., 140.),
            viewport,
            &ObjectFit::Contain,
            pixels,
        )
        .unwrap();
        assert_eq!(from.image, rect(220., 340., 200., 100.));
        assert_eq!(from.clip, from.image);

        let destination = Geometry::new((1000., 800.), (2000., 1000.), 1.).image_bounds();
        assert_eq!(destination, rect(32., 188., 936., 468.));
        let to = ImageFrame::fitted(destination, viewport, &ObjectFit::Contain, pixels).unwrap();
        assert_eq!(from.interpolate(to, 0.), from);
        assert_eq!(from.interpolate(to, 1.), to);
        assert_eq!(
            from.interpolate(to, 0.5).image,
            rect(126., 264., 568., 284.)
        );
    }

    #[test]
    fn cropped_and_scrolled_thumbnail_reveals_image_without_stretching() {
        let pixels = size(DevicePixels(200), DevicePixels(400));
        let from = ImageFrame::fitted(
            rect(90., 20., 160., 90.),
            rect(0., 50., 500., 300.),
            &ObjectFit::Cover,
            pixels,
        )
        .unwrap();
        assert_eq!(from.image, rect(90., -95., 160., 320.));
        assert_eq!(from.clip, rect(90., 50., 160., 60.));

        let destination = Geometry::new((500., 400.), (200., 400.), 1.).image_bounds();
        assert_eq!(destination, rect(169., 64., 162., 324.));
        let to = ImageFrame::fitted(
            destination,
            rect(0., 0., 500., 400.),
            &ObjectFit::Contain,
            pixels,
        )
        .unwrap();
        let halfway = from.interpolate(to, 0.5);
        assert_eq!(halfway.image, rect(129.5, -15.5, 161., 322.));
        assert_eq!(halfway.clip, rect(129.5, 57., 161., 192.));
        assert_eq!(from.interpolate(to, 1.).clip, to.image);
    }

    #[test]
    fn empty_offscreen_or_invalid_rectangles_do_not_animate() {
        let viewport = rect(0., 0., 500., 400.);
        let pixels = size(DevicePixels(100), DevicePixels(100));
        for bounds in [
            rect(0., 0., 0., 100.),
            rect(0., -100., 100., 100.),
            rect(f32::NAN, 0., 100., 100.),
            Geometry::new((10., 10.), (100., 100.), 1.).image_bounds(),
        ] {
            assert_eq!(
                ImageFrame::fitted(bounds, viewport, &ObjectFit::Contain, pixels),
                None
            );
        }
    }
    #[test]
    fn fits_landscape_and_portrait_without_upscaling_small_images() {
        let landscape = Geometry::new((1000., 800.), (2000., 1000.), 1.);
        assert_eq!(landscape.image, (936., 468.));
        assert_eq!(landscape.image_origin, (0., 112.));
        let portrait = Geometry::new((1000., 800.), (1000., 2000.), 1.);
        assert_eq!(portrait.image, (346., 692.));
        assert_eq!(
            Geometry::new((1000., 800.), (100., 50.), 1.).image,
            (100., 50.)
        );
    }
    #[test]
    fn zoom_is_relative_to_fit_and_scroll_content_covers_large_images() {
        let geometry = Geometry::new((1000., 800.), (2000., 1000.), 4.);
        assert_eq!(geometry.image, (3744., 1872.));
        assert_eq!(geometry.content, geometry.image);
        assert_eq!(geometry.image_origin, (0., 0.));
        let small = Geometry::new((500., 400.), (1000., 1000.), 1.);
        assert_eq!(small.insets.top, 64.);
        assert_eq!(small.image, (324., 324.));
    }
    #[test]
    fn quarter_steps_clamp_at_source_limits_without_float_drift() {
        let mut zoom = Zoom::default();
        for _ in 0..40 {
            zoom.change(-1);
        }
        assert_eq!(zoom.value(), 0.25);
        assert!(!zoom.can_decrease());
        assert!(!zoom.change(-1));
        for _ in 0..40 {
            zoom.change(1);
        }
        assert_eq!(zoom.value(), 4.);
        assert!(!zoom.can_increase());
        assert!(!zoom.change(1));
    }
    #[test]
    fn empty_natural_and_tiny_viewport_never_make_invalid_layout_dimensions() {
        let geometry = Geometry::new((10., 10.), (0., 0.), 1.);
        assert_eq!(geometry.image, (0., 0.));
        assert_eq!(geometry.content, (0., 0.));
        assert_eq!(
            Geometry::new((1000., 800.), (f32::NAN, 10.), 1.).image,
            (0., 0.)
        );
    }
    #[test]
    fn metadata_stabilizes_warm_preview_but_full_decode_supplies_natural_size() {
        assert_eq!(
            natural_size(Some((2000, 1000)), Some((1280, 640)), false),
            (2000., 1000.)
        );
        assert_eq!(
            natural_size(Some((2000, 1000)), Some((1000, 2000)), true),
            (1000., 2000.)
        );
        assert_eq!(
            natural_size(Some((0, 0)), Some((320, 200)), false),
            (320., 200.)
        );
    }
    #[test]
    fn fitted_image_preserves_stage_insets_at_live_window_size() {
        let geometry = Geometry::new((1058., 948.), (1600., 900.), 1.);
        let left = geometry.insets.side + geometry.image_origin.0;
        let right = left + geometry.image.0;
        assert!((left - 32.).abs() < 0.001);
        assert!((right - 1026.).abs() < 0.001);
        assert!((1058. - right - left).abs() < 0.001);
    }
}
