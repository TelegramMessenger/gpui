//! Deliver file drags through the window's `NSDraggingDestination` methods.
use crate::{desktop::window_options, macos::native_view, test};
use futures::channel::mpsc;
use gpui::{AsyncApp, ExternalPaths, Window, div, prelude::*};
use objc2::{
    AnyThread, DefinedClass, Message, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, Bool, NSObject},
};
use objc2_app_kit::{NSDragOperation, NSWindow};
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSPoint, NSString};
use std::path::{Path, PathBuf};

struct DropTarget {
    drops: mpsc::UnboundedSender<Vec<PathBuf>>,
}

impl Render for DropTarget {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, _| {
                let _ = this.drops.unbounded_send(paths.paths().to_vec());
            }))
    }
}

define_class!(
    /// Stands in for a pasteboard whose filenames are an arbitrary property list.
    ///
    /// AppKit raises an exception in the writing process when malformed filenames are
    /// put on a real pasteboard, but doesn't document that readers can rely on it.
    /// NSPasteboard can't be subclassed, so this only has the method that GPUI calls.
    // SAFETY: NSObject has no subclassing requirements, and the class doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[name = "GPUITestPasteboard"]
    #[ivars = Retained<AnyObject>]
    struct TestPasteboard;

    impl TestPasteboard {
        #[unsafe(method_id(propertyListForType:))]
        fn property_list_for_type(&self, _: &NSString) -> Option<Retained<AnyObject>> {
            Some(self.ivars().clone())
        }
    }
);

impl TestPasteboard {
    fn new(filenames: &AnyObject) -> Retained<Self> {
        let this = Self::alloc().set_ivars(filenames.retain());
        // SAFETY: NSObject's `init` takes no arguments and returns the initialized object.
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    /// The `NSDraggingInfo` methods that GPUI reads.
    // SAFETY: NSObject has no subclassing requirements, and the class doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[name = "GPUITestDraggingInfo"]
    #[ivars = Retained<TestPasteboard>]
    struct DraggingInfo;

    impl DraggingInfo {
        #[unsafe(method(draggingSource))]
        fn dragging_source(&self) -> *mut AnyObject {
            std::ptr::null_mut()
        }

        #[unsafe(method(draggingLocation))]
        fn dragging_location(&self) -> NSPoint {
            NSPoint::new(64., 64.)
        }

        #[unsafe(method_id(draggingPasteboard))]
        fn dragging_pasteboard(&self) -> Retained<TestPasteboard> {
            self.ivars().clone()
        }
    }
);

impl DraggingInfo {
    fn new(filenames: &AnyObject) -> Retained<Self> {
        let this = Self::alloc().set_ivars(TestPasteboard::new(filenames));
        // SAFETY: NSObject's `init` takes no arguments and returns the initialized object.
        unsafe { msg_send![super(this), init] }
    }
}

/// Drags `filenames` into the window, and drops them if the window accepts the drag.
fn drag_and_drop(window: &NSWindow, filenames: &AnyObject) -> NSDragOperation {
    let info = DraggingInfo::new(filenames);
    // SAFETY: GPUI's window implements these NSDraggingDestination methods, and only uses
    // the NSDraggingInfo and NSPasteboard methods defined above during each synchronous message.
    unsafe {
        let operation: NSDragOperation = msg_send![window, draggingEntered: &*info];
        if operation == NSDragOperation::None {
            let _: () = msg_send![window, draggingExited: &*info];
        } else {
            let accepted: Bool = msg_send![window, performDragOperation: &*info];
            assert!(accepted.as_bool());
            let _: () = msg_send![window, concludeDragOperation: &*info];
        }
        operation
    }
}

#[test]
async fn file_drops_ignore_malformed_filenames(cx: &mut AsyncApp) {
    let (drops, mut received) = mpsc::unbounded();
    let handle = cx
        .open_window(window_options(), |_, cx| cx.new(|_| DropTarget { drops }))
        .await
        .unwrap();
    // AppKit calls back into GPUI synchronously. Release the app borrow first.
    let window = handle
        .update(cx, |_, window, _| native_view(window).window().unwrap())
        .unwrap();

    let first = NSString::from_str("/one file.txt");
    let second = NSString::from_str("/資料/two.txt");
    let number = NSNumber::new_i32(7);
    let nested = NSArray::from_slice(&[&*first]);

    let valid: [&AnyObject; 2] = [&first, &second];
    let mixed: [&AnyObject; 4] = [&first, &number, &nested, &second];
    for filenames in [NSArray::from_slice(&valid), NSArray::from_slice(&mixed)] {
        assert_eq!(
            drag_and_drop(&window, &filenames),
            NSDragOperation::Copy,
            "rejected {filenames:?}"
        );
        assert_eq!(
            received.try_recv().expect("the files weren't dropped"),
            [Path::new("/one file.txt"), Path::new("/資料/two.txt")]
        );
    }

    let numbers = NSArray::from_slice(&[&*number]);
    let empty = NSArray::<AnyObject>::new();
    let dictionary = NSDictionary::from_slices(&[&*first], &[&*second]);
    let without_files: [&AnyObject; 5] = [&first, &number, &numbers, &empty, &dictionary];
    for filenames in without_files {
        assert_eq!(
            drag_and_drop(&window, filenames),
            NSDragOperation::None,
            "accepted {filenames:?}"
        );
        assert!(received.try_recv().is_err(), "dropped {filenames:?}");
    }
}
