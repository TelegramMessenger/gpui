use gpui::{
    AnyWindowHandle, App, AppContext, AsyncWindowContext, Global, TestAppContext, VisualContext,
    VisualTestContext, Window,
};

#[gpui::test]
fn test_derive_context(cx: &mut TestAppContext) {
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
        let entity = AppContext::new(&mut cx, |_| 42);
        assert_eq!(cx.read_entity(&entity, |value, _| *value), 42);
        assert_eq!(VisualContext::window_handle(&cx), handle);
    }

    cx.add_empty_window().update(|window, app| {
        let handle = window.window_handle();
        check(Named { app, window }, handle);
        check(Tuple(window, app), handle);
    });
}

#[gpui::test]
fn test_derive_app_context_disambiguates_methods(cx: &mut TestAppContext) {
    struct Answer(u32);
    impl Global for Answer {}

    #[allow(dead_code)]
    trait Conflicting {
        fn new(&mut self) {}
        fn read_global(&self) {}
    }
    impl<T: ?Sized> Conflicting for T {}

    #[derive(AppContext)]
    struct BorrowedApp<'a> {
        #[app]
        app: &'a mut App,
    }

    #[derive(AppContext)]
    struct BorrowedAsyncWindow<'a> {
        #[app]
        app: &'a mut AsyncWindowContext,
    }

    #[derive(AppContext)]
    struct OwnedAsyncWindow {
        #[app]
        app: AsyncWindowContext,
    }

    #[derive(AppContext)]
    struct OwnedVisualTest {
        #[app]
        app: VisualTestContext,
    }

    cx.set_global(Answer(42));
    let window = cx.add_empty_window();
    let expected_handle = window.window_handle();

    let mut async_cx = window.update(|window, app| {
        let mut derived = BorrowedApp { app };
        let entity = AppContext::new(&mut derived, |_| 10u32);
        assert_eq!(derived.read_entity(&entity, |v, _| *v), 10);
        assert_eq!(
            AppContext::read_global::<Answer, _>(&derived, |a, _| a.0),
            42
        );
        window.to_async(app)
    });

    let borrowed_async = BorrowedAsyncWindow { app: &mut async_cx };
    assert_eq!(
        AppContext::read_global::<Answer, _>(&borrowed_async, |a, _| a.0),
        42
    );

    let mut owned_async = OwnedAsyncWindow { app: async_cx };
    assert_eq!(
        AppContext::read_global::<Answer, _>(&owned_async, |a, _| a.0),
        42
    );
    let entity = AppContext::new(&mut owned_async, |_| 7u32);
    assert_eq!(owned_async.read_entity(&entity, |v, _| *v), 7);

    let mut visual = OwnedVisualTest {
        app: window.clone(),
    };
    let window_entity = AppContext::new(&mut visual, |_| 99u32);
    assert_eq!(
        visual.with_window(window_entity.entity_id(), |w, _| w.window_handle()),
        Some(expected_handle),
    );
}
