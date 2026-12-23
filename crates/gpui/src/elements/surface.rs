use crate::{
    App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId, ObjectFit,
    Pixels, Style, StyleRefinement, Styled, Window,
};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use objc2_core_foundation::CFRetained;
#[cfg(any(target_os = "macos", target_os = "ios"))]
use objc2_core_video::{CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth};
use refineable::Refineable;

/// A source of a surface's content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurfaceSource {
    /// A CoreVideo image buffer
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    Surface(CFRetained<CVPixelBuffer>),
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
impl From<CFRetained<CVPixelBuffer>> for SurfaceSource {
    fn from(value: CFRetained<CVPixelBuffer>) -> Self {
        SurfaceSource::Surface(value)
    }
}

/// A surface element.
pub struct Surface {
    source: SurfaceSource,
    object_fit: ObjectFit,
    style: StyleRefinement,
}

/// Create a new surface element.
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub fn surface(source: impl Into<SurfaceSource>) -> Surface {
    Surface {
        source: source.into(),
        object_fit: ObjectFit::Contain,
        style: Default::default(),
    }
}

impl Surface {
    /// Set the object fit for the image.
    pub fn object_fit(mut self, object_fit: ObjectFit) -> Self {
        self.object_fit = object_fit;
        self
    }
}

impl Element for Surface {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let layout_id = window.request_layout(style, [], cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        #[cfg_attr(
            not(any(target_os = "macos", target_os = "ios")),
            allow(unused_variables)
        )]
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        #[cfg_attr(
            not(any(target_os = "macos", target_os = "ios")),
            allow(unused_variables)
        )]
        window: &mut Window,
        #[cfg_attr(
            not(any(target_os = "macos", target_os = "ios")),
            allow(unused_variables)
        )]
        cx: &mut App,
    ) {
        match &self.source {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            SurfaceSource::Surface(surface) => {
                let mut style = Style::default();
                style.refine(&self.style);
                if style.display == crate::Display::None
                    || style.visibility == crate::Visibility::Hidden
                {
                    return;
                }
                let size = crate::size(
                    CVPixelBufferGetWidth(surface).into(),
                    CVPixelBufferGetHeight(surface).into(),
                );
                let new_bounds = self.object_fit.get_bounds(bounds, size);
                // TODO: Add support for corner_radii
                window.with_element_opacity(style.opacity, |window| {
                    style.paint(bounds, window, cx, |window, _| {
                        let clip = window
                            .overflow_clip(bounds, &style)
                            .unwrap_or_else(|| bounds.into());
                        window.with_content_clip(Some(clip), |window| {
                            window.paint_surface(new_bounds, surface.clone())
                        });
                    });
                });
            }
            #[allow(unreachable_patterns)]
            _ => {}
        }
    }
}

impl Styled for Surface {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use crate::{
        Bounds, BoxShadow, ObjectFit, PrimitiveBatch, ScaledPixels, Styled as _, Surface,
        TestAppContext, black, point, px, red, size, surface,
    };
    use objc2_core_foundation::CFRetained;
    use objc2_core_video::{
        CVPixelBuffer, CVPixelBufferCreate, kCVPixelFormatType_32BGRA, kCVReturnSuccess,
    };
    use std::ptr::{self, NonNull};

    fn wide_buffer() -> CFRetained<CVPixelBuffer> {
        let mut buffer = ptr::null_mut();
        // SAFETY: The output pointer is writable and there are no attributes.
        let status = unsafe {
            CVPixelBufferCreate(
                None,
                40,
                10,
                kCVPixelFormatType_32BGRA,
                None,
                NonNull::from(&mut buffer),
            )
        };
        assert_eq!(status, kCVReturnSuccess);
        let buffer = NonNull::new(buffer).expect("pixel buffer should be created");
        // SAFETY: The successful create call transfers ownership of the buffer.
        unsafe { CFRetained::from_raw(buffer) }
    }

    #[gpui::test]
    fn surface_is_clipped_to_its_element(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            surface(wide_buffer())
                .size(px(20.))
                .object_fit(ObjectFit::Cover)
        });
        cx.update(|window, _| {
            let [painted] = window.rendered_frame.scene.surfaces.as_slice() else {
                panic!("expected one surface");
            };
            let element = Bounds::new(point(px(0.), px(0.)), size(px(20.), px(20.)));
            assert_eq!(
                painted.content_mask.bounds,
                element.scale(window.scale_factor())
            );
        });
    }

    #[gpui::test]
    fn surface_paints_background_shadow_and_border_with_opacity(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            surface(wide_buffer())
                .size(px(20.))
                .bg(black())
                .border_1()
                .border_color(red())
                .shadow(vec![
                    BoxShadow::new(px(0.), px(2.), black()).blur_radius(px(4.)),
                ])
                .opacity(0.5)
                .object_fit(ObjectFit::Fill)
        });
        cx.update(|window, _| {
            let scene = &window.rendered_frame.scene;
            let [shadow] = scene.shadows.as_slice() else {
                panic!("expected one shadow, got {}", scene.shadows.len());
            };
            assert_eq!(scene.surfaces.len(), 1);
            let (background, borders) = scene
                .quads
                .split_first()
                .expect("expected background and border quads");
            assert_eq!(shadow.color, black().opacity(0.5));
            assert_eq!(background.background, black().opacity(0.5).into());
            assert!(!borders.is_empty());
            assert!(
                borders
                    .iter()
                    .all(|quad| quad.border_color == red().opacity(0.5))
            );
            let batches = scene
                .batches()
                .map(|batch| match batch {
                    PrimitiveBatch::Shadows(range) => ("shadow", range.len()),
                    PrimitiveBatch::Quads(range) => ("quad", range.len()),
                    PrimitiveBatch::Surfaces(range) => ("surface", range.len()),
                    _ => ("other", 0),
                })
                .collect::<Vec<_>>();
            assert_eq!(
                batches,
                [
                    ("shadow", 1),
                    ("quad", 1),
                    ("surface", 1),
                    ("quad", borders.len()),
                ]
            );
        });
    }

    #[gpui::test]
    fn surface_overflow_is_clipped_inside_a_border_rounded_to_device_pixels(
        cx: &mut TestAppContext,
    ) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| window.set_scale_factor(1.75));
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            surface(wide_buffer())
                .size(px(100.))
                .border_1()
                .border_color(red())
                .overflow_hidden()
                .object_fit(ObjectFit::Cover)
        });
        cx.update(|window, _| {
            let [painted] = window.rendered_frame.scene.surfaces.as_slice() else {
                panic!("expected one surface");
            };
            // The border is 1.75 device pixels wide, painted as 2.
            assert_eq!(
                painted.content_mask.bounds,
                Bounds::new(point(2., 2.), size(171., 171.)).map(ScaledPixels)
            );
        });
    }

    #[gpui::test]
    fn hidden_and_invisible_surfaces_paint_nothing(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for restyle in [
            crate::Styled::invisible as fn(Surface) -> Surface,
            crate::Styled::hidden,
        ] {
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
                restyle(
                    surface(wide_buffer())
                        .size(px(20.))
                        .bg(black())
                        .border_1()
                        .border_color(red())
                        .shadow(vec![
                            BoxShadow::new(px(0.), px(2.), black()).blur_radius(px(4.)),
                        ])
                        .object_fit(ObjectFit::None),
                )
            });
            cx.update(|window, _| {
                let scene = &window.rendered_frame.scene;
                assert!(scene.surfaces.is_empty());
                assert!(scene.quads.is_empty());
                assert!(scene.shadows.is_empty());
            });
        }
    }
}
