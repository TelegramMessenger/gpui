#[cfg(target_os = "ios")]
#[allow(unused_imports)]
#[path = "../src/ios/bidi.rs"]
mod bidi;
#[cfg(target_os = "ios")]
#[path = "../src/ios/text_input.rs"]
mod text_input;

// Native protocol construction does not need a GPUI window, renderer, or a
// second text model. This fixture deliberately has no registered input handler.
#[cfg(target_os = "ios")]
mod window {
    use gpui::PlatformInputHandler;
    use std::{
        cell::{Cell, RefCell},
        rc::Weak,
    };

    thread_local! {
        static HANDLER_QUERIES: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn handler_queries() -> usize {
        HANDLER_QUERIES.with(Cell::get)
    }

    #[derive(Default)]
    pub(crate) struct IosWindowState {
        pub(crate) takes_typed_keys: Cell<bool>,
    }

    impl IosWindowState {
        pub(crate) fn dispatch_typed_key(
            &self,
            _key: &str,
            _text: &str,
            _flags: objc2_ui_kit::UIKeyModifierFlags,
        ) -> bool {
            self.takes_typed_keys.get()
        }

        pub(crate) fn with_input_handler<R>(
            &self,
            _callback: impl FnOnce(&mut PlatformInputHandler) -> R,
        ) -> Option<R> {
            None
        }
    }

    #[derive(Default)]
    pub(crate) struct WindowReference(pub(crate) RefCell<Weak<IosWindowState>>);

    impl WindowReference {
        pub(crate) fn with_window<R>(
            &self,
            callback: impl FnOnce(&IosWindowState) -> R,
        ) -> Option<R> {
            HANDLER_QUERIES.with(|queries| queries.set(queries.get() + 1));
            self.0.borrow().upgrade().map(|window| callback(&window))
        }
    }
}

#[cfg(target_os = "ios")]
fn only_unhandled_keys_are_inserted(main_thread: objc2::MainThreadMarker) {
    use objc2_ui_kit::UIKeyInput;

    let window = std::rc::Rc::new(window::IosWindowState::default());
    let view = text_input::TextInputView::new(Default::default(), main_thread);
    view.set_window(std::rc::Rc::downgrade(&window));
    let queries = |text| {
        let before = window::handler_queries();
        view.insertText(&objc2_foundation::NSString::from_str(text));
        window::handler_queries() - before
    };

    // Composition check, key press, insertion.
    assert_eq!(queries("\n"), 3);
    window.takes_typed_keys.set(true);
    assert_eq!(queries("\n"), 2, "a handled key must not be inserted");
    assert_eq!(queries("a"), 1);
}

fn main() {
    #[cfg(target_os = "ios")]
    {
        let main_thread = objc2::MainThreadMarker::new().expect("native test runs on main thread");
        text_input::tests::native_protocol_smoke_test(main_thread);
        text_input::tests::stale_objects_do_not_route_to_handler(
            main_thread,
            window::handler_queries,
        );
        only_unhandled_keys_are_inserted(main_thread);
        println!("UIKit text input native protocol smoke test passed");
    }
}
