use gpui::{AnyWindowHandle, App, AppContext, TestAppContext, VisualContext, Window};

#[gpui::test]
fn test_derive_context(cx: &mut TestAppContext) {
    #[allow(non_upper_case_globals)]
    const build_view: i32 = 42;

    #[derive(AppContext, VisualContext)]
    struct Named<'a, 'b> {
        #[app]
        app: &'a mut App,
        #[window]
        window: &'b mut Window,
    }

    #[derive(AppContext, VisualContext)]
    struct Tuple<'a, 'b>(#[window] &'a mut Window, #[app] &'b mut App);

    fn check(mut cx: impl VisualContext, handle: AnyWindowHandle) {
        let entity = AppContext::new(&mut cx, |_| build_view);
        assert_eq!(cx.read_entity(&entity, |value, _| *value), 42);
        assert_eq!(VisualContext::window_handle(&cx), handle);
    }

    cx.add_empty_window().update(|window, app| {
        let handle = window.window_handle();
        check(Named { app, window }, handle);
        check(Tuple(window, app), handle);
    });
}
