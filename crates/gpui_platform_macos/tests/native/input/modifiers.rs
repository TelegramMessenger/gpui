use super::{input_window, test};
use crate::macos::native_view;
use futures::channel::mpsc;
use gpui::{AsyncApp, FocusHandle, Modifiers, ModifiersChangedEvent, Window, div, prelude::*};
use objc2::{
    ClassType,
    runtime::{AnyClass, Imp, Sel},
    sel,
};
use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
use objc2_foundation::{NSPoint, NSString};

struct ModifierLog {
    focus: FocusHandle,
    modifiers: mpsc::UnboundedSender<Modifiers>,
}

impl Render for ModifierLog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .track_focus(&self.focus)
            .on_modifiers_changed(cx.listener(|this, event: &ModifiersChangedEvent, _, _| {
                let _ = this.modifiers.unbounded_send(event.modifiers);
            }))
    }
}

/// Lets `+[NSEvent modifierFlags]` say that Command is held, until it is dropped.
struct HeldCommand(Imp);

impl HeldCommand {
    fn new() -> Self {
        extern "C-unwind" fn modifier_flags(_: &AnyClass, _: Sel) -> NSEventModifierFlags {
            NSEventModifierFlags::Command
        }
        type ModifierFlags = extern "C-unwind" fn(&AnyClass, Sel) -> NSEventModifierFlags;
        // SAFETY: `Imp` stands for a function of any signature, and this one has that of the method.
        unsafe {
            Self(Self::replace(std::mem::transmute::<ModifierFlags, Imp>(
                modifier_flags,
            )))
        }
    }

    unsafe fn replace(implementation: Imp) -> Imp {
        let method = NSEvent::class().class_method(sel!(modifierFlags)).unwrap();
        // SAFETY: The caller passes a function with the signature of the method.
        unsafe { method.set_implementation(implementation) }
    }
}

impl Drop for HeldCommand {
    fn drop(&mut self) {
        // SAFETY: This is the original function of the method.
        unsafe { Self::replace(self.0) };
    }
}

#[test]
async fn a_window_that_loses_the_keyboard_reports_held_modifiers_as_released(cx: &mut AsyncApp) {
    let (sender, mut modifiers) = mpsc::unbounded();
    let handle = input_window(cx, move |focus| ModifierLog {
        focus,
        modifiers: sender,
    })
    .await;
    let view = handle
        .update(cx, |_, window, _| native_view(window))
        .unwrap();
    let native_window = view.window().unwrap();
    let key = NSString::from_str("");
    let command_down = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        NSEventType::FlagsChanged, NSPoint::default(), NSEventModifierFlags::Command, 0., native_window.windowNumber(), None, &key, &key, false, 55,
    ).unwrap();

    // The user can still hold the key in the other window.
    let _held = HeldCommand::new();
    // The second round shows that the next press is still a change.
    for _ in 0..2 {
        view.flagsChanged(&command_down);
        assert_eq!(modifiers.try_recv(), Ok(Modifiers::command()));

        // The release goes to the window that has the keyboard now.
        native_window.resignKeyWindow();
        cx.foreground_executor().spawn(async {}).await;
        assert_eq!(modifiers.try_recv(), Ok(Modifiers::none()));
    }

    native_window.resignKeyWindow();
    cx.foreground_executor().spawn(async {}).await;
    assert!(modifiers.try_recv().is_err(), "nothing changed");
    let modifiers = handle.update(cx, |_, window, _| window.modifiers());
    assert_eq!(modifiers.unwrap(), Modifiers::none());
}
