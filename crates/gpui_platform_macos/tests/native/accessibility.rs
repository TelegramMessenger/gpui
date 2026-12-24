//! What a window answers when VoiceOver or another tool asks AppKit about its content.
use crate::{desktop::window_options, driver, macos::native_view, test};
use gpui::{
    AsyncApp, FocusHandle, Focusable, NativeView, Role, Window, WindowHandle, div, prelude::*,
};
use objc2::{
    ClassType, class, msg_send,
    rc::Retained,
    runtime::{AnyObject, Bool, Imp, Sel},
    sel,
};
use objc2_app_kit::{NSView, NSWindow};
use objc2_foundation::{NSArray, NSPoint, NSString};
use std::ptr::NonNull;

struct Form(FocusHandle);

impl Render for Form {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("save")
            .size_full()
            .role(Role::Button)
            .aria_label("Save")
            .track_focus(&self.0)
    }
}

/// Opens a window that a button covers.
async fn form_window(cx: &mut AsyncApp) -> Retained<NSWindow> {
    let handle = cx
        .open_window(window_options(), |window, cx| {
            let focus = cx.focus_handle();
            focus.focus(window, cx);
            cx.new(|_| Form(focus))
        })
        .await
        .unwrap();
    turn_accessibility_on(handle, cx)
}

/// Asks the first question, and draws the frame that describes the content.
fn turn_accessibility_on<V: Render>(
    handle: WindowHandle<V>,
    cx: &mut AsyncApp,
) -> Retained<NSWindow> {
    let window = handle
        .update(cx, |_, window, _| native_view(window).window())
        .unwrap()
        .unwrap();
    let content = window.contentView().unwrap();
    // SAFETY: `NSView` implements `NSAccessibility`.
    let _: Option<Retained<NSArray>> = unsafe { msg_send![&*content, accessibilityChildren] };
    cx.update_window(handle.into(), |_, window, cx| window.draw(cx).clear(cx))
        .unwrap();
    window
}

fn role(element: Option<Retained<AnyObject>>) -> Option<String> {
    let element = element?;
    // SAFETY: Windows, views and the elements of AccessKit all implement `NSAccessibility`.
    let role: Option<Retained<NSString>> = unsafe { msg_send![&*element, accessibilityRole] };
    role.map(|role| role.to_string())
}

#[test]
async fn a_window_finds_the_element_at_a_point(cx: &mut AsyncApp) {
    let window = form_window(cx).await;
    let frame = window.frame();
    let middle = NSPoint::new(
        frame.origin.x + frame.size.width / 2.,
        frame.origin.y + frame.size.height / 2.,
    );
    // SAFETY: `NSWindow` implements `NSAccessibility`.
    let element = unsafe { msg_send![&*window, accessibilityHitTest: middle] };
    assert_eq!(role(element).as_deref(), Some("AXButton"));
}

/// Lets every window say that it has the keyboard, until it is dropped.
struct KeyWindows(Imp);

impl KeyWindows {
    fn new() -> Self {
        extern "C-unwind" fn is_key_window(_: &NSWindow, _: Sel) -> Bool {
            Bool::YES
        }
        type IsKeyWindow = extern "C-unwind" fn(&NSWindow, Sel) -> Bool;
        // SAFETY: `Imp` stands for a function of any signature, and this one has that of the method.
        unsafe {
            Self(Self::replace(std::mem::transmute::<IsKeyWindow, Imp>(
                is_key_window,
            )))
        }
    }

    unsafe fn replace(implementation: Imp) -> Imp {
        let method = NSWindow::class()
            .instance_method(sel!(isKeyWindow))
            .unwrap();
        // SAFETY: The caller passes a function with the signature of the method.
        unsafe { method.set_implementation(implementation) }
    }
}

impl Drop for KeyWindows {
    fn drop(&mut self) {
        // SAFETY: This is the original function of the method.
        unsafe { Self::replace(self.0) };
    }
}

#[test]
async fn a_window_that_opens_with_the_keyboard_names_its_focused_element(cx: &mut AsyncApp) {
    // AppKit gives a window the keyboard while it opens, if the app is active.
    let _key = KeyWindows::new();
    let window = form_window(cx).await;
    // SAFETY: `NSWindow` implements `NSAccessibility`.
    let element = unsafe { msg_send![&*window, accessibilityFocusedUIElement] };
    assert_eq!(role(element).as_deref(), Some("AXButton"));
}

/// A button next to an AppKit text view, until that is removed.
struct FormWithText {
    button: FocusHandle,
    text: Option<NativeView>,
}

impl Render for FormWithText {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .child(
                div()
                    .id("save")
                    .size_10()
                    .role(Role::Button)
                    .aria_label("Save")
                    .track_focus(&self.button),
            )
            .children(self.text.clone())
    }
}

#[test]
async fn a_window_names_its_focused_element_after_an_embedded_view_is_gone(cx: &mut AsyncApp) {
    let _key = KeyWindows::new();
    // SAFETY: Native tests run on the main thread.
    let text: Retained<NSView> = unsafe { msg_send![class!(NSTextView), new] };
    let embedded = text.clone();
    let handle = cx
        .open_window(window_options(), move |window, cx| {
            // SAFETY: The text view is alive, and in no other view.
            let text =
                unsafe { NativeView::new(NonNull::from(&*embedded).cast(), window, cx) }.unwrap();
            text.focus_handle(cx).focus(window, cx);
            let button = cx.focus_handle();
            cx.new(|_| FormWithText {
                button,
                text: Some(text),
            })
        })
        .await
        .unwrap();
    driver::wait_for_keyboard(handle, &text, cx).await;

    handle.update(cx, |form, _, _| form.text = None).unwrap();
    handle
        .update(cx, |form, window, cx| form.button.focus(window, cx))
        .unwrap();
    let window = turn_accessibility_on(handle, cx);
    // SAFETY: `NSWindow` implements `NSAccessibility`.
    let element = unsafe { msg_send![&*window, accessibilityFocusedUIElement] };
    assert_eq!(role(element).as_deref(), Some("AXButton"));
}
