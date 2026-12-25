struct Element(gpui::StyleRefinement);

impl Element {
    fn style(&mut self) -> &mut gpui::StyleRefinement {
        &mut self.0
    }

    gpui::cursor_style_methods!();
}

#[test]
fn cursor_without_importing_cursor_style() {
    let element = Element(Default::default()).cursor(gpui::CursorStyle::Crosshair);
    assert_eq!(element.0.mouse_cursor, Some(gpui::CursorStyle::Crosshair));
}
