#[cfg(debug_assertions)]
use crate::BorderStyle;
use crate::{
    App, Bounds, Display, Edges, Fill, Hsla, Pixels, Style, Window, color::BackgroundTag, quad,
};

/// Use this struct for interfacing with the 'debug_below' styling from your own elements.
/// If a parent element has this style set on it, then this struct will be set as a global in
/// GPUI.
#[cfg(debug_assertions)]
pub struct DebugBelow;

#[cfg(debug_assertions)]
impl crate::Global for DebugBelow {}

impl Style {
    /// Paints the background of an element styled with this style.
    pub fn paint(
        &self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut App,
        continuation: impl FnOnce(&mut Window, &mut App),
    ) {
        // A hidden element has no size, but the spread of its shadow would still show.
        if self.display == Display::None {
            continuation(window, cx);
            return;
        }

        // A nested `debug_below` must leave the global to the outermost one.
        #[cfg(debug_assertions)]
        let sets_debug_below = self.debug_below && !cx.has_global::<DebugBelow>();
        #[cfg(debug_assertions)]
        if sets_debug_below {
            cx.set_global(DebugBelow)
        }

        #[cfg(debug_assertions)]
        if self.debug || cx.has_global::<DebugBelow>() {
            window.paint_quad(crate::outline(bounds, crate::red(), BorderStyle::default()));
        }

        let rem_size = window.rem_size();
        let corner_radii = self
            .corner_radii
            .to_pixels(rem_size)
            .clamp_radii_for_quad_size(bounds.size);

        window.paint_drop_shadows(bounds, corner_radii, &self.box_shadow);

        let background_color = self.background.as_ref().and_then(Fill::color);
        if background_color.is_some_and(|color| !color.is_transparent()) {
            let mut border_color = match background_color {
                Some(color) => match color.tag {
                    BackgroundTag::Solid
                    | BackgroundTag::PatternSlash
                    | BackgroundTag::Checkerboard => color.solid,

                    BackgroundTag::LinearGradient => color
                        .colors
                        .first()
                        .map(|stop| stop.color)
                        .unwrap_or_default(),
                },
                None => Hsla::default(),
            };
            border_color.a = 0.;
            window.paint_quad(quad(
                bounds,
                corner_radii,
                background_color.unwrap_or_default(),
                Edges::default(),
                border_color,
                self.border_style,
            ));
        }

        window.paint_inset_shadows(bounds, corner_radii, &self.box_shadow);

        continuation(window, cx);

        if self.is_border_visible() {
            let border_widths = self.border_widths.to_pixels(rem_size);
            let mut background = self.border_color.unwrap_or_default();
            background.a = 0.;
            window.paint_quad(quad(
                bounds,
                corner_radii,
                background,
                border_widths,
                self.border_color.unwrap_or_default(),
                self.border_style,
            ));
        }

        #[cfg(debug_assertions)]
        if sets_debug_below {
            cx.remove_global::<DebugBelow>();
        }
    }

    fn is_border_visible(&self) -> bool {
        self.border_color
            .is_some_and(|color| !color.is_transparent())
            && self.border_widths.any(|length| !length.is_zero())
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use crate::{BoxShadow, TestAppContext, div, point, prelude::*, px, red, size};

    #[gpui::test]
    fn hidden_element_paints_no_shadow(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for (hidden, shadows) in [(false, 1), (true, 0)] {
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
                let ring = BoxShadow::new(px(0.), px(0.), red()).spread_radius(px(2.));
                div().size_full().child(
                    div()
                        .size(px(50.))
                        .shadow(vec![ring])
                        .when(hidden, |element| element.hidden()),
                )
            });
            let painted = cx.update(|window, _| window.rendered_frame.scene.shadows.len());
            assert_eq!(painted, shadows, "hidden: {hidden}");
        }
    }

    #[gpui::test]
    fn nested_debug_below_keeps_outlining_later_siblings(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();

        let [single, nested] = [false, true].map(|nested| {
            cx.draw(point(px(0.), px(0.)), size(px(100.), px(100.)), |_, _| {
                div()
                    .size(px(50.))
                    .debug_below()
                    .child(
                        div()
                            .size(px(10.))
                            .when(nested, |inner| inner.debug_below()),
                    )
                    .child(div().size(px(10.)))
            });
            cx.update(|window, _| window.rendered_frame.scene.quads.len())
        });

        assert_ne!(single, 0);
        assert_eq!(nested, single);
    }
}
