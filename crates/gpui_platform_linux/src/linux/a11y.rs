use gpui::{A11yCallbacks, Bounds, Pixels};

pub(crate) trait UnixA11yBackend {
    fn update_if_active(&mut self, update_factory: impl FnOnce() -> accesskit::TreeUpdate);
    fn update_window_focus_state(&mut self, is_focused: bool);
    fn set_root_window_bounds(&mut self, outer: accesskit::Rect, inner: accesskit::Rect);
}

impl UnixA11yBackend for accesskit_unix::Adapter {
    fn update_if_active(&mut self, update_factory: impl FnOnce() -> accesskit::TreeUpdate) {
        accesskit_unix::Adapter::update_if_active(self, update_factory);
    }

    fn update_window_focus_state(&mut self, is_focused: bool) {
        accesskit_unix::Adapter::update_window_focus_state(self, is_focused);
    }

    fn set_root_window_bounds(&mut self, outer: accesskit::Rect, inner: accesskit::Rect) {
        accesskit_unix::Adapter::set_root_window_bounds(self, outer, inner);
    }
}

/// Manages a Linux window's AccessKit AT-SPI adapter across X11 and Wayland.
pub(crate) struct LinuxA11yAdapter<A = accesskit_unix::Adapter> {
    adapter: Option<A>,
    #[cfg(test)]
    last_focus: Option<bool>,
    #[cfg(test)]
    last_bounds: Option<accesskit::Rect>,
}

impl<A> Default for LinuxA11yAdapter<A> {
    fn default() -> Self {
        Self {
            adapter: None,
            #[cfg(test)]
            last_focus: None,
            #[cfg(test)]
            last_bounds: None,
        }
    }
}

impl LinuxA11yAdapter<accesskit_unix::Adapter> {
    pub(crate) fn init(&mut self, callbacks: A11yCallbacks, focused: bool) {
        let (activation_handler, action_handler, deactivation_handler) = callbacks.into_handlers();
        let adapter =
            accesskit_unix::Adapter::new(activation_handler, action_handler, deactivation_handler);
        self.attach(adapter, focused);
    }
}

impl<A> LinuxA11yAdapter<A> {
    pub(crate) fn clear(&mut self) {
        self.adapter.take();
        #[cfg(test)]
        {
            self.last_focus = None;
            self.last_bounds = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn is_initialized(&self) -> bool {
        self.adapter.is_some()
    }

    #[cfg(test)]
    pub(crate) fn last_focus(&self) -> Option<bool> {
        self.last_focus
    }

    #[cfg(test)]
    pub(crate) fn last_bounds(&self) -> Option<accesskit::Rect> {
        self.last_bounds
    }
}

impl<A: UnixA11yBackend> LinuxA11yAdapter<A> {
    fn attach(&mut self, mut adapter: A, focused: bool) {
        // The window can already be focused before the adapter is created, while
        // `accesskit_unix::Adapter::new` starts unfocused.
        adapter.update_window_focus_state(focused);
        self.adapter = Some(adapter);
        #[cfg(test)]
        {
            self.last_focus = Some(focused);
            self.last_bounds = None;
        }
    }

    pub(crate) fn update_tree(&mut self, tree_update: accesskit::TreeUpdate) {
        if let Some(adapter) = self.adapter.as_mut() {
            adapter.update_if_active(|| tree_update);
        }
    }

    pub(crate) fn update_focus(&mut self, focused: bool) {
        if let Some(adapter) = self.adapter.as_mut() {
            adapter.update_window_focus_state(focused);
            #[cfg(test)]
            {
                self.last_focus = Some(focused);
            }
        }
    }

    pub(crate) fn update_bounds(&mut self, bounds: Bounds<Pixels>, scale: f32) {
        if let Some(adapter) = self.adapter.as_mut() {
            let rect = root_window_rect(bounds, scale);
            // Node bounds start at the window's origin, so client-side insets
            // are already part of them and must not move the inner rect.
            adapter.set_root_window_bounds(rect, rect);
            #[cfg(test)]
            {
                self.last_bounds = Some(rect);
            }
        }
    }
}

fn root_window_rect(bounds: Bounds<Pixels>, scale: f32) -> accesskit::Rect {
    let x = f32::from(bounds.origin.x);
    let y = f32::from(bounds.origin.y);
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);

    accesskit::Rect {
        x0: (x * scale) as f64,
        y0: (y * scale) as f64,
        x1: ((x + width) * scale) as f64,
        y1: ((y + height) * scale) as f64,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    use gpui::{Point, point, px, size};

    use super::*;

    #[derive(Default)]
    struct RecordedCalls {
        focus_updates: Vec<bool>,
        bounds_updates: Vec<(accesskit::Rect, accesskit::Rect)>,
        tree_updates: usize,
    }

    struct RecordingAdapter {
        calls: Rc<RefCell<RecordedCalls>>,
        dropped: Rc<Cell<bool>>,
    }

    impl RecordingAdapter {
        fn new() -> (Self, Rc<RefCell<RecordedCalls>>, Rc<Cell<bool>>) {
            let calls = Rc::new(RefCell::new(RecordedCalls::default()));
            let dropped = Rc::new(Cell::new(false));
            (
                Self {
                    calls: calls.clone(),
                    dropped: dropped.clone(),
                },
                calls,
                dropped,
            )
        }
    }

    impl UnixA11yBackend for RecordingAdapter {
        fn update_if_active(&mut self, update_factory: impl FnOnce() -> accesskit::TreeUpdate) {
            let _ = update_factory();
            self.calls.borrow_mut().tree_updates += 1;
        }

        fn update_window_focus_state(&mut self, is_focused: bool) {
            self.calls.borrow_mut().focus_updates.push(is_focused);
        }

        fn set_root_window_bounds(&mut self, outer: accesskit::Rect, inner: accesskit::Rect) {
            self.calls.borrow_mut().bounds_updates.push((outer, inner));
        }
    }

    impl Drop for RecordingAdapter {
        fn drop(&mut self) {
            self.dropped.set(true);
        }
    }

    fn empty_tree_update() -> accesskit::TreeUpdate {
        accesskit::TreeUpdate {
            nodes: Vec::new(),
            tree: None,
            tree_id: accesskit::TreeId::ROOT,
            focus: accesskit::NodeId(0),
        }
    }

    #[test]
    fn attach_syncs_initial_focus_and_clear_drops_adapter() {
        for initial_focus in [false, true] {
            let mut adapter = LinuxA11yAdapter::default();
            assert!(!adapter.is_initialized());
            assert_eq!(adapter.last_focus(), None);
            assert_eq!(adapter.last_bounds(), None);

            // Calls before initialization are ignored.
            adapter.update_focus(true);
            adapter.update_tree(empty_tree_update());
            adapter.update_bounds(Bounds::new(Point::default(), size(px(800.), px(600.))), 1.0);

            let (recording, calls, dropped) = RecordingAdapter::new();
            adapter.attach(recording, initial_focus);
            assert!(adapter.is_initialized());
            assert_eq!(adapter.last_focus(), Some(initial_focus));
            assert_eq!(calls.borrow().focus_updates, vec![initial_focus]);
            assert!(!dropped.get());

            adapter.update_focus(!initial_focus);
            adapter.update_tree(empty_tree_update());
            assert_eq!(adapter.last_focus(), Some(!initial_focus));
            assert_eq!(
                calls.borrow().focus_updates,
                vec![initial_focus, !initial_focus]
            );
            assert_eq!(calls.borrow().tree_updates, 1);

            adapter.clear();
            assert!(dropped.get());
            assert!(!adapter.is_initialized());
            assert_eq!(adapter.last_focus(), None);
            assert_eq!(adapter.last_bounds(), None);

            // Calls after clear are ignored.
            adapter.update_focus(true);
            adapter.update_tree(empty_tree_update());
            adapter.update_bounds(Bounds::new(Point::default(), size(px(800.), px(600.))), 2.0);
            assert_eq!(
                calls.borrow().focus_updates,
                vec![initial_focus, !initial_focus]
            );
            assert_eq!(calls.borrow().tree_updates, 1);
            assert!(calls.borrow().bounds_updates.is_empty());
        }
    }

    #[test]
    fn update_bounds_scales_wayland_size_and_x11_origin() {
        let mut adapter = LinuxA11yAdapter::default();
        let (recording, calls, _dropped) = RecordingAdapter::new();
        adapter.attach(recording, false);

        for (scale, expected) in [
            (1.0_f32, accesskit::Rect::new(0.0, 0.0, 800.0, 600.0)),
            (1.5_f32, accesskit::Rect::new(0.0, 0.0, 1200.0, 900.0)),
            (2.0_f32, accesskit::Rect::new(0.0, 0.0, 1600.0, 1200.0)),
        ] {
            adapter.update_bounds(
                Bounds::new(Point::default(), size(px(800.), px(600.))),
                scale,
            );
            assert_eq!(adapter.last_bounds(), Some(expected));
            assert_eq!(
                calls.borrow().bounds_updates.last(),
                Some(&(expected, expected))
            );
        }

        let x11_bounds = Bounds::new(point(px(100.), px(50.)), size(px(800.), px(600.)));
        let expected_x11 = accesskit::Rect::new(150.0, 75.0, 1350.0, 975.0);
        adapter.update_bounds(x11_bounds, 1.5);
        assert_eq!(adapter.last_bounds(), Some(expected_x11));
        assert_eq!(
            calls.borrow().bounds_updates.last(),
            Some(&(expected_x11, expected_x11))
        );
    }
}
