mod elements {
    #[derive(Default)]
    pub(super) struct Panel(gpui::StyleRefinement);

    impl Panel {
        fn style(&mut self) -> &mut gpui::StyleRefinement {
            &mut self.0
        }

        gpui_macros::style_helpers!({ visibility: pub });
    }
}

#[test]
fn public_style_helpers_are_callable_outside_the_module() {
    elements::Panel::default().w_4().rounded_md();
}
