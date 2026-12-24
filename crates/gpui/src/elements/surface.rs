use crate::{
    App, Bounds, Display, Element, ElementId, GlobalElementId, Hitbox, HitboxBehavior,
    InspectorElementId, LayoutId, ObjectFit, Pixels, Style, StyleRefinement, Styled, Visibility,
    Window,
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
    /// The hitbox if the style has a mouse cursor.
    type PrepaintState = Option<Hitbox>;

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
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let mut style = Style::default();
        style.refine(&self.style);
        if style.display == Display::None || style.visibility == Visibility::Hidden {
            return None;
        }
        style
            .mouse_cursor
            .map(|_| window.insert_hitbox(bounds, HitboxBehavior::Normal))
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
        #[cfg_attr(
            not(any(target_os = "macos", target_os = "ios")),
            allow(unused_variables)
        )]
        hitbox: &mut Self::PrepaintState,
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
                if style.display == Display::None || style.visibility == Visibility::Hidden {
                    return;
                }
                let size = crate::size(
                    CVPixelBufferGetWidth(surface).into(),
                    CVPixelBufferGetHeight(surface).into(),
                );
                let new_bounds = self.object_fit.get_bounds(bounds, size);
                window.with_element_opacity(style.opacity, |window| {
                    style.paint(bounds, window, cx, |window, cx| {
                        window.set_element_cursor(style.mouse_cursor, hitbox.as_ref(), cx);
                        // TODO: Add support for corner_radii
                        window.with_content_mask(Some(crate::ContentMask { bounds }), |window| {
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
pub(super) mod tests {
    use crate::{ObjectFit, Styled as _, Surface, TestAppContext, point, px, size, surface};
    use objc2_core_foundation::CFRetained;
    use objc2_core_video::{
        CVPixelBuffer, CVPixelBufferCreate, kCVPixelFormatType_32BGRA, kCVReturnSuccess,
    };
    use std::ptr::{self, NonNull};

    pub(in crate::elements) fn wide_buffer() -> CFRetained<CVPixelBuffer> {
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
        let cx = &mut cx.add_empty_window();
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            surface(wide_buffer())
                .size(px(20.))
                .object_fit(ObjectFit::Cover)
        });
        cx.update(|window, _| {
            let [painted] = window.rendered_frame.scene.surfaces.as_slice() else {
                panic!("expected one surface");
            };
            let element = crate::Bounds::new(point(px(0.), px(0.)), size(px(20.), px(20.)));
            assert_eq!(
                painted.content_mask.bounds,
                element.scale(window.scale_factor())
            );
        });
    }

    #[gpui::test]
    fn surface_paints_its_background_and_border(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let side = px(40.);
        // The picture is 40 by 10 pixels, so bars stay above and below it.
        cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
            surface(wide_buffer())
                .size(side)
                .bg(crate::black())
                .border_1()
                .border_color(crate::red())
        });
        cx.update(|window, _| {
            let scene = &window.rendered_frame.scene;
            assert_eq!(scene.surfaces.len(), 1);
            let element = crate::Bounds::new(point(px(0.), px(0.)), size(side, side));
            let element = element.scale(window.scale_factor());
            assert!(scene.quads.iter().all(|quad| quad.bounds == element));
            let paints = |color: fn(&crate::Quad) -> crate::Hsla, expected| {
                scene.quads.iter().any(|quad| color(quad) == expected)
            };
            assert!(paints(|quad| quad.background.solid, crate::black()));
            assert!(paints(|quad| quad.border_color, crate::red()));
        });
    }

    #[gpui::test]
    fn hidden_and_invisible_surfaces_paint_nothing(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        for restyle in [
            crate::Styled::invisible as fn(Surface) -> Surface,
            crate::Styled::hidden,
        ] {
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
                restyle(
                    surface(wide_buffer())
                        .size(px(20.))
                        .object_fit(ObjectFit::None),
                )
            });
            cx.update(|window, _| assert!(window.rendered_frame.scene.surfaces.is_empty()));
        }
    }
}
