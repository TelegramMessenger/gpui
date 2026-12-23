//! Opens a native window, which UIKit only allows on the main thread.

#[cfg(target_os = "ios")]
mod ios {
    use gpui::{
        DispatchEventResult, Empty, OperatingSystem, Platform, PlatformInput, PlatformWindow,
        WindowBounds, WindowHandle, WindowId, WindowKind, WindowParams,
    };
    use gpui_platform_ios::IosPlatform;
    use objc2::{
        DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
        rc::Retained,
        runtime::{AnyObject, NSObject, NSObjectProtocol},
    };
    use objc2_foundation::{NSSet, NSString};
    use objc2_ui_kit::{UIEvent, UIKeyModifierFlags, UIPressesEvent, UIView};
    use raw_window_handle::RawWindowHandle;
    use std::{cell::RefCell, rc::Rc};

    define_class!(
        #[unsafe(super(UIPressesEvent, UIEvent, NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "GPUIShiftedPressTestEvent"]
        #[ivars = UIKeyModifierFlags]
        struct PressEvent;

        impl PressEvent {
            #[unsafe(method(modifierFlags))]
            fn modifier_flags(&self) -> UIKeyModifierFlags {
                *self.ivars()
            }
        }
    );

    fn open_window(platform: &IosPlatform) -> Box<dyn PlatformWindow> {
        let handle = WindowHandle::<Empty>::new(WindowId::from(1));
        let params = WindowParams {
            window_bounds: WindowBounds::default(),
            titlebar: None,
            kind: WindowKind::Normal,
            is_movable: false,
            app_owns_titlebar_drag: false,
            is_resizable: false,
            is_minimizable: false,
            focus: true,
            show: true,
            icon: None,
            display_id: None,
            app_id: None,
            window_min_size: None,
        };
        platform
            .open_window(handle.into(), params)
            .expect("the simulator can open a window")
    }

    pub(super) fn return_and_tab_reach_the_key_bindings() {
        let main_thread = MainThreadMarker::new().expect("the test runs on the main thread");
        let platform = IosPlatform::new();
        let window = open_window(&platform);
        let pressed = Rc::new(RefCell::new(Vec::new()));
        window.on_input(Box::new({
            let pressed = pressed.clone();
            move |input| {
                if let PlatformInput::KeyDown(event) = input {
                    pressed
                        .borrow_mut()
                        .push(event.keystroke.unparse(OperatingSystem::Ios));
                }
                DispatchEventResult::default()
            }
        }));
        let RawWindowHandle::UiKit(handle) = window
            .window_handle()
            .expect("the window has a view")
            .as_raw()
        else {
            panic!("iOS windows have UIKit handles");
        };
        // SAFETY: The window owns its view and outlives this reference.
        let view = unsafe { handle.ui_view.cast::<UIView>().as_ref() };
        let input: Retained<UIView> = view
            .subviews()
            .iter()
            .find(|view| view.class().name() == c"GPUITextInputView")
            .expect("the window has a text input view");
        assert!(input.respondsToSelector(objc2::sel!(insertText:)));
        let insert = |text: &str| {
            // SAFETY: The view adopts `UIKeyInput`.
            let _: () = unsafe { msg_send![&*input, insertText: &*NSString::from_str(text)] };
        };

        for text in ["a", "\n", "\t"] {
            insert(text);
        }
        let shift = PressEvent::alloc(main_thread).set_ivars(UIKeyModifierFlags::Shift);
        // SAFETY: `UIEvent` is initialized with `init`.
        let shift: Retained<PressEvent> = unsafe { msg_send![super(shift), init] };
        let presses = NSSet::<AnyObject>::new();
        // SAFETY: A responder accepts an empty set of presses.
        let _: () = unsafe { msg_send![&*input, pressesBegan: &*presses, withEvent: &*shift] };
        insert("\n");
        // SAFETY: As above.
        let _: () = unsafe { msg_send![&*input, pressesEnded: &*presses, withEvent: &*shift] };
        insert("\n");

        assert_eq!(*pressed.borrow(), ["enter", "tab", "shift-enter", "enter"]);
    }
}

fn main() {
    #[cfg(target_os = "ios")]
    ios::return_and_tab_reach_the_key_bindings();
}
