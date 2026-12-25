use super::{WindowsWindowInner, events::client_modifiers};
use crate::{keyboard::current_modifiers, util::logical_point};
use gpui::{
    DevicePixels, Modifiers, MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent,
    MousePressureEvent, MouseUpEvent, NavigationDirection, Pixels, PlatformInput, Point,
    PressureStage, point,
};
use smallvec::SmallVec;
use std::rc::Rc;
use windows::Win32::{
    Foundation::HWND,
    Graphics::Gdi::ScreenToClient,
    UI::{
        Input::{KeyboardAndMouse::IsWindowEnabled, Pointer::*},
        WindowsAndMessaging::{
            PEN_FLAG_BARREL, PEN_MASK_PRESSURE, PT_PEN, WM_POINTERDOWN, WM_POINTERENTER,
            WM_POINTERLEAVE, WM_POINTERUP,
        },
    },
};

/// Maximum pressure value reported in `POINTER_PEN_INFO::pressure` per Win32 docs.
const MAX_PEN_PRESSURE: u32 = 1024;

/// Normalized pressure at or above which pen contact enters `PressureStage::Force`.
const FORCE_PRESSURE_THRESHOLD: f32 = 0.85;

type PenActions = SmallVec<[PenAction; 4]>;

#[derive(Clone, Debug)]
enum PenAction {
    Move(MouseMoveEvent),
    Down(MouseDownEvent),
    Up(MouseUpEvent),
    Pressure(MousePressureEvent),
    Exit(MouseExitEvent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ButtonSlot {
    First,
    Second,
    Third,
    Fourth,
    Fifth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ButtonTransition {
    Down(ButtonSlot, MouseButton),
    Up(ButtonSlot),
    UpLast,
}

#[derive(Default)]
pub(super) struct PenState {
    pointer_id: Option<u32>,
    position: Option<Point<Pixels>>,
    pressed: SmallVec<[(ButtonSlot, MouseButton); 2]>,
    pressure: Option<(f32, PressureStage)>,
}

impl PenState {
    #[cfg(test)]
    fn is_active(&self) -> bool {
        self.pointer_id.is_some()
    }

    fn pressed_button(&self) -> Option<MouseButton> {
        self.pressed.last().map(|(_, button)| *button)
    }

    fn process_sample(
        &mut self,
        msg: u32,
        sample: &POINTER_PEN_INFO,
        scale_factor: f32,
        modifiers: Modifiers,
        mut click_count_down: impl FnMut(MouseButton, Point<DevicePixels>, u32) -> usize,
        mut click_count_up: impl FnMut(MouseButton) -> usize,
    ) -> (PenActions, bool) {
        let mut actions = PenActions::new();
        let info = &sample.pointerInfo;
        let id = info.pointerId;
        let flags = info.pointerFlags;
        let physical_position = point(
            DevicePixels(info.ptPixelLocation.x),
            DevicePixels(info.ptPixelLocation.y),
        );
        let position = logical_point(
            info.ptPixelLocation.x as f32,
            info.ptPixelLocation.y as f32,
            scale_factor,
        );

        let is_leave = msg == WM_POINTERLEAVE;
        let is_cancel = flags.contains(POINTER_FLAG_CANCELED);
        let is_down_msg = msg == WM_POINTERDOWN || flags.contains(POINTER_FLAG_DOWN);

        match self.pointer_id {
            Some(active_id) if active_id != id => {
                // Ignore leave/cancel for another pen and don't let a stray hover steal an active drag.
                if is_leave || is_cancel || (!self.pressed.is_empty() && !is_down_msg) {
                    return (actions, false);
                }
                self.cancel_into(&mut actions, modifiers, &mut click_count_up);
                self.pointer_id = Some(id);
            }
            None => {
                if is_leave || is_cancel {
                    return (actions, false);
                }
                self.pointer_id = Some(id);
            }
            Some(_) => {}
        }

        if is_cancel || is_leave {
            if !is_cancel {
                // Leave retains the last known position if the driver omits one.
                if self.position.is_none() {
                    self.position = Some(position);
                }
            }
            self.cancel_into(&mut actions, modifiers, &mut click_count_up);
            return (actions, false);
        }

        let in_contact = flags.contains(POINTER_FLAG_INCONTACT);
        let transition = button_transition(msg, sample);
        let moved = self.position != Some(position);
        let entering = msg == WM_POINTERENTER;
        let was_hovered = self.position.is_some();

        let needs_move = entering || moved || (!was_hovered && transition.is_some());
        if needs_move {
            actions.push(PenAction::Move(MouseMoveEvent {
                position,
                pressed_button: self.pressed_button(),
                modifiers,
            }));
        }
        self.position = Some(position);

        let mut end_composition = false;
        if let Some(transition) = transition {
            match transition {
                ButtonTransition::Down(slot, button) => {
                    if !self.pressed.iter().any(|(held, _)| *held == slot) {
                        self.pressed.push((slot, button));
                        let click_count = click_count_down(button, physical_position, info.dwTime);
                        actions.push(PenAction::Down(MouseDownEvent {
                            button,
                            position,
                            modifiers,
                            click_count,
                            first_mouse: false,
                        }));
                        end_composition = true;
                    }
                }
                ButtonTransition::Up(slot) => {
                    if let Some(index) = self.pressed.iter().position(|(held, _)| *held == slot) {
                        let (_, button) = self.pressed.remove(index);
                        let click_count = click_count_up(button);
                        actions.push(PenAction::Up(MouseUpEvent {
                            button,
                            position,
                            modifiers,
                            click_count,
                        }));
                    }
                }
                ButtonTransition::UpLast => {
                    if let Some((_, button)) = self.pressed.pop() {
                        let click_count = click_count_up(button);
                        actions.push(PenAction::Up(MouseUpEvent {
                            button,
                            position,
                            modifiers,
                            click_count,
                        }));
                    }
                }
            }
        }

        let active_contact = in_contact || !self.pressed.is_empty();
        if active_contact {
            if (sample.penMask & PEN_MASK_PRESSURE) != 0 {
                let pressure = normalize_pressure(sample.pressure);
                let stage = pressure_stage(pressure);
                let next = (pressure, stage);
                if self.pressure != Some(next) {
                    if stage == PressureStage::Zero {
                        if self.pressure.is_some() {
                            self.pressure = None;
                            actions.push(PenAction::Pressure(MousePressureEvent {
                                pressure: 0.0,
                                stage: PressureStage::Zero,
                                position,
                                modifiers,
                            }));
                        }
                    } else {
                        self.pressure = Some(next);
                        actions.push(PenAction::Pressure(MousePressureEvent {
                            pressure,
                            stage,
                            position,
                            modifiers,
                        }));
                    }
                }
            }
        } else if self.pressure.take().is_some() {
            actions.push(PenAction::Pressure(MousePressureEvent {
                pressure: 0.0,
                stage: PressureStage::Zero,
                position,
                modifiers,
            }));
        }

        (actions, end_composition)
    }

    fn cancel(
        &mut self,
        filter_id: Option<u32>,
        modifiers: Modifiers,
        mut click_count_up: impl FnMut(MouseButton) -> usize,
    ) -> PenActions {
        let mut actions = PenActions::new();
        let matches = match (self.pointer_id, filter_id) {
            (Some(_), None) => true,
            (Some(active), Some(id)) => active == id,
            (None, _) => false,
        };
        if matches {
            self.cancel_into(&mut actions, modifiers, &mut click_count_up);
        }
        actions
    }

    fn cancel_into(
        &mut self,
        actions: &mut PenActions,
        modifiers: Modifiers,
        click_count_up: &mut impl FnMut(MouseButton) -> usize,
    ) {
        let position = self.position.unwrap_or_default();
        while let Some((_, button)) = self.pressed.pop() {
            let click_count = click_count_up(button);
            actions.push(PenAction::Up(MouseUpEvent {
                button,
                position,
                modifiers,
                click_count,
            }));
        }
        if self.pressure.take().is_some() {
            actions.push(PenAction::Pressure(MousePressureEvent {
                pressure: 0.0,
                stage: PressureStage::Zero,
                position,
                modifiers,
            }));
        }
        actions.push(PenAction::Exit(MouseExitEvent {
            position,
            pressed_button: None,
            modifiers,
        }));
        self.pointer_id = None;
        self.position = None;
    }
}

fn normalize_pressure(raw: u32) -> f32 {
    (raw.min(MAX_PEN_PRESSURE) as f32) / MAX_PEN_PRESSURE as f32
}

fn pressure_stage(pressure: f32) -> PressureStage {
    if pressure <= 0.0 {
        PressureStage::Zero
    } else if pressure >= FORCE_PRESSURE_THRESHOLD {
        PressureStage::Force
    } else {
        PressureStage::Normal
    }
}

fn button_transition(msg: u32, sample: &POINTER_PEN_INFO) -> Option<ButtonTransition> {
    let info = &sample.pointerInfo;
    let flags = info.pointerFlags;
    let barrel = (sample.penFlags & PEN_FLAG_BARREL) != 0;

    match info.ButtonChangeType {
        POINTER_CHANGE_FIRSTBUTTON_DOWN => {
            let button = if barrel {
                MouseButton::Right
            } else {
                MouseButton::Left
            };
            Some(ButtonTransition::Down(ButtonSlot::First, button))
        }
        POINTER_CHANGE_FIRSTBUTTON_UP => Some(ButtonTransition::Up(ButtonSlot::First)),
        POINTER_CHANGE_SECONDBUTTON_DOWN => Some(ButtonTransition::Down(
            ButtonSlot::Second,
            MouseButton::Right,
        )),
        POINTER_CHANGE_SECONDBUTTON_UP => Some(ButtonTransition::Up(ButtonSlot::Second)),
        POINTER_CHANGE_THIRDBUTTON_DOWN => Some(ButtonTransition::Down(
            ButtonSlot::Third,
            MouseButton::Middle,
        )),
        POINTER_CHANGE_THIRDBUTTON_UP => Some(ButtonTransition::Up(ButtonSlot::Third)),
        POINTER_CHANGE_FOURTHBUTTON_DOWN => Some(ButtonTransition::Down(
            ButtonSlot::Fourth,
            MouseButton::Navigate(NavigationDirection::Back),
        )),
        POINTER_CHANGE_FOURTHBUTTON_UP => Some(ButtonTransition::Up(ButtonSlot::Fourth)),
        POINTER_CHANGE_FIFTHBUTTON_DOWN => Some(ButtonTransition::Down(
            ButtonSlot::Fifth,
            MouseButton::Navigate(NavigationDirection::Forward),
        )),
        POINTER_CHANGE_FIFTHBUTTON_UP => Some(ButtonTransition::Up(ButtonSlot::Fifth)),
        _ => {
            if msg == WM_POINTERDOWN || flags.contains(POINTER_FLAG_DOWN) {
                let (slot, button) = if flags.contains(POINTER_FLAG_SECONDBUTTON) {
                    (ButtonSlot::Second, MouseButton::Right)
                } else if barrel {
                    (ButtonSlot::First, MouseButton::Right)
                } else if flags.contains(POINTER_FLAG_THIRDBUTTON) {
                    (ButtonSlot::Third, MouseButton::Middle)
                } else if flags.contains(POINTER_FLAG_FOURTHBUTTON) {
                    (
                        ButtonSlot::Fourth,
                        MouseButton::Navigate(NavigationDirection::Back),
                    )
                } else if flags.contains(POINTER_FLAG_FIFTHBUTTON) {
                    (
                        ButtonSlot::Fifth,
                        MouseButton::Navigate(NavigationDirection::Forward),
                    )
                } else {
                    (ButtonSlot::First, MouseButton::Left)
                };
                Some(ButtonTransition::Down(slot, button))
            } else if msg == WM_POINTERUP || flags.contains(POINTER_FLAG_UP) {
                Some(ButtonTransition::UpLast)
            } else {
                None
            }
        }
    }
}

impl WindowsWindowInner {
    pub(super) fn handle_pen(self: &Rc<Self>, handle: HWND, msg: u32, id: u32) -> Option<isize> {
        let mut sample = POINTER_PEN_INFO::default();
        // SAFETY: The current pointer message supplies the ID and the output lives through the call.
        if unsafe { GetPointerPenInfo(id, &mut sample) }.is_err() {
            return self.cancel_pen_if_active(id);
        }
        // SAFETY: The message belongs to the live HWND and the point is writable.
        if !unsafe { IsWindowEnabled(handle) }.as_bool()
            || !unsafe { ScreenToClient(handle, &mut sample.pointerInfo.ptPixelLocation) }.as_bool()
        {
            sample.pointerInfo.pointerFlags |= POINTER_FLAG_CANCELED;
        }
        self.follow_pen(handle, msg, sample)
    }

    /// Follows a pen sample in client coordinates. Non-pen pointers return `None` so callers
    /// can route them to touch or `DefWindowProcW`.
    fn follow_pen(
        self: &Rc<Self>,
        handle: HWND,
        msg: u32,
        sample: POINTER_PEN_INFO,
    ) -> Option<isize> {
        if sample.pointerInfo.pointerType != PT_PEN {
            return None;
        }
        let modifiers = client_modifiers(sample.pointerInfo.dwKeyStates as u16);
        let scale_factor = self.state.scale_factor.get();
        let (actions, end_composition) = self.state.pen.borrow_mut().process_sample(
            msg,
            &sample,
            scale_factor,
            modifiers,
            |button, position, time| self.state.click_state.update(button, position, time),
            |button| self.state.click_state.clicks.borrow().release_count(button),
        );
        if end_composition {
            self.end_composition_on_press(handle);
        }
        if !actions.is_empty() {
            self.dispatch_pen(actions);
        }
        Some(0)
    }

    /// Cancels the active pen if its ID matches `id`, returning `Some(0)` if anything was emitted.
    pub(super) fn cancel_pen_if_active(self: &Rc<Self>, id: u32) -> Option<isize> {
        let actions = self.cancel_pen_state(Some(id));
        if actions.is_empty() {
            return None;
        }
        self.dispatch_pen(actions);
        Some(0)
    }

    /// Windows sends these messages while handling calls of the app, which can be in the middle
    /// of an update, so the app hears of them later.
    pub(super) fn cancel_pen_id(self: &Rc<Self>, id: u32) {
        let actions = self.cancel_pen_state(Some(id));
        if !actions.is_empty() {
            self.dispatch_pen_later(actions);
        }
    }

    pub(super) fn cancel_pen(self: &Rc<Self>) {
        let actions = self.cancel_pen_state(None);
        if !actions.is_empty() {
            self.dispatch_pen_later(actions);
        }
    }

    fn cancel_pen_state(&self, filter_id: Option<u32>) -> PenActions {
        let modifiers = current_modifiers();
        self.state
            .pen
            .borrow_mut()
            .cancel(filter_id, modifiers, |button| {
                self.state.click_state.clicks.borrow().release_count(button)
            })
    }

    fn dispatch_pen(self: &Rc<Self>, actions: PenActions) {
        if let Some(remaining) = self.try_dispatch_pen(actions) {
            self.dispatch_pen_later(remaining);
        }
    }

    fn dispatch_pen_later(self: &Rc<Self>, actions: PenActions) {
        let window = Rc::downgrade(self);
        self.resources
            .executor
            .spawn(async move {
                if let Some(window) = window.upgrade()
                    && window.try_dispatch_pen(actions).is_some()
                {
                    log::error!("Lost pen events while the window handled other input");
                }
            })
            .detach();
    }

    /// Dispatches each action while the input callback is free, returning any remaining actions
    /// that must be deferred.
    fn try_dispatch_pen(&self, actions: PenActions) -> Option<PenActions> {
        let input = &self.state.callbacks.input;
        let mut iter = actions.into_iter();
        while let Some(action) = iter.next() {
            if !self.is_registered() {
                return None;
            }
            if !input.is_some() {
                let mut remaining = PenActions::new();
                remaining.push(action);
                remaining.extend(iter);
                return Some(remaining);
            }
            match action {
                PenAction::Move(event) => {
                    self.restore_cursor_after_hide();
                    self.state.mouse_position.set(event.position);
                    self.state.mouse_exit_sent.set(false);
                    if !self.state.hovered.replace(true) {
                        self.state
                            .callbacks
                            .hover_status_change
                            .with(|callback| callback(true));
                    }
                    input.with(|dispatch| dispatch(PlatformInput::MouseMove(event)));
                }
                PenAction::Down(event) => {
                    self.state.mouse_position.set(event.position);
                    input.with(|dispatch| dispatch(PlatformInput::MouseDown(event)));
                }
                PenAction::Up(event) => {
                    self.state.mouse_position.set(event.position);
                    input.with(|dispatch| dispatch(PlatformInput::MouseUp(event)));
                }
                PenAction::Pressure(event) => {
                    input.with(|dispatch| dispatch(PlatformInput::MousePressure(event)));
                }
                PenAction::Exit(event) => {
                    self.state.mouse_exit_sent.set(true);
                    if self.state.hovered.replace(false) {
                        self.state
                            .callbacks
                            .hover_status_change
                            .with(|callback| callback(false));
                    }
                    input.with(|dispatch| dispatch(PlatformInput::MouseExited(event)));
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WindowsPlatform, window::tests::inspect_window_on};
    use gpui::{AsyncWindowContext, WindowBounds, px};
    use std::cell::RefCell;
    use windows::Win32::{
        Foundation::{LPARAM, POINT, WPARAM},
        UI::WindowsAndMessaging::{
            PEN_MASK_NONE, PT_MOUSE, PT_TOUCH, PT_TOUCHPAD, WA_INACTIVE, WM_ACTIVATE, WM_ENABLE,
            WM_POINTERCAPTURECHANGED, WM_POINTERUPDATE,
        },
    };

    /// An input event delivered from pen handling, plus whether the app was free to handle it.
    type Heard = Rc<RefCell<Vec<(PlatformInput, bool)>>>;

    fn pen_sample(
        id: u32,
        x: i32,
        y: i32,
        flags: POINTER_FLAGS,
        change: POINTER_BUTTON_CHANGE_TYPE,
        pressure: Option<u32>,
        time: u32,
    ) -> POINTER_PEN_INFO {
        POINTER_PEN_INFO {
            pointerInfo: POINTER_INFO {
                pointerId: id,
                pointerType: PT_PEN,
                pointerFlags: flags,
                ptPixelLocation: POINT { x, y },
                dwTime: time,
                ButtonChangeType: change,
                ..Default::default()
            },
            penMask: if pressure.is_some() {
                PEN_MASK_PRESSURE
            } else {
                PEN_MASK_NONE
            },
            pressure: pressure.unwrap_or(0),
            ..Default::default()
        }
    }

    fn with_window(
        test: impl AsyncFnOnce(&mut AsyncWindowContext, HWND, Rc<WindowsWindowInner>, Heard) + 'static,
    ) -> anyhow::Result<()> {
        let platform = Rc::new(WindowsPlatform::for_window_tests()?);
        inspect_window_on(
            platform.clone(),
            WindowBounds::Windowed,
            None,
            async move |cx, hwnd, _| {
                let inner = platform.window_for_test(hwnd).unwrap();
                let heard = Heard::default();
                let hears = heard.clone();
                let mut app = cx.clone();
                inner.state.callbacks.input.set(Box::new(move |event| {
                    let free = app.update(|_, _| ()).is_ok();
                    hears.borrow_mut().push((event, free));
                    Default::default()
                }));
                test(cx, hwnd, inner, heard).await;
            },
        )
    }

    fn take_events(heard: &Heard) -> Vec<PlatformInput> {
        heard.take().into_iter().map(|(event, _)| event).collect()
    }

    #[test]
    fn windows_pen_hover_moves_without_pressure_and_leaves() -> anyhow::Result<()> {
        with_window(async |_, hwnd, inner, heard| {
            let hover_changes = Rc::new(RefCell::new(Vec::new()));
            let recorded = hover_changes.clone();
            inner
                .state
                .callbacks
                .hover_status_change
                .set(Box::new(move |hovered| {
                    recorded.borrow_mut().push(hovered);
                }));
            inner.state.scale_factor.set(2.0);
            let enter = pen_sample(
                7,
                40,
                60,
                POINTER_FLAG_INRANGE,
                POINTER_CHANGE_NONE,
                Some(512),
                10,
            );
            let hover = pen_sample(
                7,
                80,
                100,
                POINTER_FLAG_INRANGE | POINTER_FLAG_UPDATE,
                POINTER_CHANGE_NONE,
                Some(768),
                20,
            );
            let same = pen_sample(
                7,
                80,
                100,
                POINTER_FLAG_INRANGE | POINTER_FLAG_UPDATE,
                POINTER_CHANGE_NONE,
                Some(900),
                25,
            );
            let leave = pen_sample(7, 80, 100, POINTER_FLAG_NONE, POINTER_CHANGE_NONE, None, 30);

            assert_eq!(inner.follow_pen(hwnd, WM_POINTERENTER, enter), Some(0));
            assert_eq!(inner.follow_pen(hwnd, WM_POINTERUPDATE, hover), Some(0));
            assert_eq!(inner.follow_pen(hwnd, WM_POINTERUPDATE, same), Some(0));
            assert_eq!(inner.follow_pen(hwnd, WM_POINTERLEAVE, leave), Some(0));

            let events = take_events(&heard);
            assert_eq!(events.len(), 3, "got {events:?}");
            match &events[0] {
                PlatformInput::MouseMove(move_event) => {
                    assert_eq!(move_event.position, point(px(20.), px(30.)));
                    assert_eq!(move_event.pressed_button, None);
                }
                other => panic!("expected MouseMove, got {other:?}"),
            }
            match &events[1] {
                PlatformInput::MouseMove(move_event) => {
                    assert_eq!(move_event.position, point(px(40.), px(50.)));
                    assert_eq!(move_event.pressed_button, None);
                }
                other => panic!("expected MouseMove, got {other:?}"),
            }
            match &events[2] {
                PlatformInput::MouseExited(exit_event) => {
                    assert_eq!(exit_event.position, point(px(40.), px(50.)));
                    assert_eq!(exit_event.pressed_button, None);
                }
                other => panic!("expected MouseExited, got {other:?}"),
            }
            assert_eq!(*hover_changes.borrow(), [true, false]);
            assert!(!inner.state.pen.borrow().is_active());
            assert!(!inner.state.hovered.get());
        })
    }

    #[test]
    fn windows_pen_tip_press_drag_pressure_and_release() -> anyhow::Result<()> {
        with_window(async |_, hwnd, inner, heard| {
            inner.state.scale_factor.set(1.5);
            let down = pen_sample(
                5,
                30,
                45,
                POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
                POINTER_CHANGE_FIRSTBUTTON_DOWN,
                Some(512),
                100,
            );
            let same_pressure = pen_sample(
                5,
                60,
                90,
                POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_UPDATE,
                POINTER_CHANGE_NONE,
                Some(512),
                110,
            );
            let force_pressure = pen_sample(
                5,
                60,
                90,
                POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_UPDATE,
                POINTER_CHANGE_NONE,
                Some(1200),
                120,
            );
            let up = pen_sample(
                5,
                60,
                90,
                POINTER_FLAG_INRANGE | POINTER_FLAG_UP,
                POINTER_CHANGE_FIRSTBUTTON_UP,
                Some(0),
                130,
            );

            assert_eq!(inner.follow_pen(hwnd, WM_POINTERDOWN, down), Some(0));
            assert_eq!(
                inner.follow_pen(hwnd, WM_POINTERUPDATE, same_pressure),
                Some(0)
            );
            assert_eq!(
                inner.follow_pen(hwnd, WM_POINTERUPDATE, force_pressure),
                Some(0)
            );
            assert_eq!(inner.follow_pen(hwnd, WM_POINTERUP, up), Some(0));

            let events = take_events(&heard);
            assert_eq!(events.len(), 7, "got {events:?}");

            assert!(matches!(
                &events[0],
                PlatformInput::MouseMove(e) if e.position == point(px(20.), px(30.)) && e.pressed_button.is_none()
            ));
            assert!(matches!(
                &events[1],
                PlatformInput::MouseDown(e) if e.button == MouseButton::Left && e.click_count == 1 && !e.first_mouse
            ));
            assert!(matches!(
                &events[2],
                PlatformInput::MousePressure(e) if (e.pressure - 0.5).abs() < 1e-4 && e.stage == PressureStage::Normal
            ));
            assert!(matches!(
                &events[3],
                PlatformInput::MouseMove(e) if e.position == point(px(40.), px(60.)) && e.pressed_button == Some(MouseButton::Left)
            ));
            assert!(matches!(
                &events[4],
                PlatformInput::MousePressure(e) if (e.pressure - 1.0).abs() < 1e-4 && e.stage == PressureStage::Force
            ));
            assert!(matches!(
                &events[5],
                PlatformInput::MouseUp(e) if e.button == MouseButton::Left && e.click_count == 1
            ));
            assert!(matches!(
                &events[6],
                PlatformInput::MousePressure(e) if e.pressure == 0.0 && e.stage == PressureStage::Zero
            ));
        })
    }

    #[test]
    fn windows_pen_double_tap_increments_click_count() -> anyhow::Result<()> {
        with_window(async |_, hwnd, inner, heard| {
            for (down_time, up_time) in [(100, 120), (150, 170), (5000, 5020)] {
                let down = pen_sample(
                    1,
                    20,
                    20,
                    POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
                    POINTER_CHANGE_FIRSTBUTTON_DOWN,
                    None,
                    down_time,
                );
                let up = pen_sample(
                    1,
                    20,
                    20,
                    POINTER_FLAG_INRANGE | POINTER_FLAG_UP,
                    POINTER_CHANGE_FIRSTBUTTON_UP,
                    None,
                    up_time,
                );
                inner.follow_pen(hwnd, WM_POINTERDOWN, down);
                inner.follow_pen(hwnd, WM_POINTERUP, up);
            }

            let clicks: Vec<_> = take_events(&heard)
                .into_iter()
                .filter_map(|event| match event {
                    PlatformInput::MouseDown(e) => Some((e.button, e.click_count)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                clicks,
                [
                    (MouseButton::Left, 1),
                    (MouseButton::Left, 2),
                    (MouseButton::Left, 1),
                ]
            );
        })
    }

    #[test]
    fn windows_pen_maps_secondary_middle_nav_and_barrel_buttons() -> anyhow::Result<()> {
        with_window(async |_, hwnd, inner, heard| {
            let pairs = [
                (
                    POINTER_CHANGE_SECONDBUTTON_DOWN,
                    POINTER_CHANGE_SECONDBUTTON_UP,
                    0,
                    MouseButton::Right,
                ),
                (
                    POINTER_CHANGE_THIRDBUTTON_DOWN,
                    POINTER_CHANGE_THIRDBUTTON_UP,
                    0,
                    MouseButton::Middle,
                ),
                (
                    POINTER_CHANGE_FOURTHBUTTON_DOWN,
                    POINTER_CHANGE_FOURTHBUTTON_UP,
                    0,
                    MouseButton::Navigate(NavigationDirection::Back),
                ),
                (
                    POINTER_CHANGE_FIFTHBUTTON_DOWN,
                    POINTER_CHANGE_FIFTHBUTTON_UP,
                    0,
                    MouseButton::Navigate(NavigationDirection::Forward),
                ),
                // Barrel held on tip down, released before tip up: press and release must stay paired as Right.
                (
                    POINTER_CHANGE_FIRSTBUTTON_DOWN,
                    POINTER_CHANGE_FIRSTBUTTON_UP,
                    PEN_FLAG_BARREL,
                    MouseButton::Right,
                ),
            ];

            for (down_change, up_change, down_pen_flags, expected) in pairs {
                let mut down = pen_sample(
                    3,
                    10,
                    10,
                    POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
                    down_change,
                    None,
                    10,
                );
                down.penFlags = down_pen_flags;
                let up = pen_sample(
                    3,
                    10,
                    10,
                    POINTER_FLAG_INRANGE | POINTER_FLAG_UP,
                    up_change,
                    None,
                    20,
                );
                inner.follow_pen(hwnd, WM_POINTERDOWN, down);
                inner.follow_pen(hwnd, WM_POINTERUP, up);

                let buttons: Vec<_> = take_events(&heard)
                    .into_iter()
                    .filter_map(|event| match event {
                        PlatformInput::MouseDown(e) => Some(("down", e.button)),
                        PlatformInput::MouseUp(e) => Some(("up", e.button)),
                        _ => None,
                    })
                    .collect();
                assert_eq!(buttons, [("down", expected), ("up", expected)]);
            }
        })
    }

    #[test]
    fn windows_pen_leaves_other_pointers_alone() -> anyhow::Result<()> {
        with_window(async |_, hwnd, inner, heard| {
            for kind in [PT_MOUSE, PT_TOUCH, PT_TOUCHPAD] {
                let mut sample = pen_sample(
                    1,
                    10,
                    10,
                    POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
                    POINTER_CHANGE_FIRSTBUTTON_DOWN,
                    Some(512),
                    0,
                );
                sample.pointerInfo.pointerType = kind;
                assert_eq!(inner.follow_pen(hwnd, WM_POINTERDOWN, sample), None);
            }
            assert!(heard.borrow().is_empty());
        })
    }

    #[test]
    fn windows_pen_cancellation_wins_over_release_and_leave_releases_button() -> anyhow::Result<()>
    {
        with_window(async |_, hwnd, inner, heard| {
            let down = pen_sample(
                9,
                10,
                10,
                POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
                POINTER_CHANGE_FIRSTBUTTON_DOWN,
                Some(512),
                1,
            );
            let canceled_up = pen_sample(
                9,
                10,
                10,
                POINTER_FLAG_CANCELED | POINTER_FLAG_UP,
                POINTER_CHANGE_FIRSTBUTTON_UP,
                Some(512),
                2,
            );
            inner.follow_pen(hwnd, WM_POINTERDOWN, down);
            inner.follow_pen(hwnd, WM_POINTERUP, canceled_up);

            let events = take_events(&heard);
            assert!(
                matches!(&events[2], PlatformInput::MousePressure(e) if e.stage == PressureStage::Normal)
            );
            assert!(
                matches!(&events[3], PlatformInput::MouseUp(e) if e.button == MouseButton::Left)
            );
            assert!(
                matches!(&events[4], PlatformInput::MousePressure(e) if e.stage == PressureStage::Zero)
            );
            assert!(matches!(&events[5], PlatformInput::MouseExited(_)));

            // A leave without a prior up releases any held button and exits cleanly.
            let down2 = pen_sample(
                10,
                12,
                12,
                POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
                POINTER_CHANGE_FIRSTBUTTON_DOWN,
                Some(256),
                10,
            );
            let leave = pen_sample(10, 12, 12, POINTER_FLAG_NONE, POINTER_CHANGE_NONE, None, 11);
            inner.follow_pen(hwnd, WM_POINTERDOWN, down2);
            inner.follow_pen(hwnd, WM_POINTERLEAVE, leave);
            let events = take_events(&heard);
            assert!(matches!(
                events.as_slice(),
                [
                    PlatformInput::MouseMove(_),
                    PlatformInput::MouseDown(_),
                    PlatformInput::MousePressure(_),
                    PlatformInput::MouseUp(_),
                    PlatformInput::MousePressure(p),
                    PlatformInput::MouseExited(_),
                ] if p.stage == PressureStage::Zero
            ));
        })
    }

    #[test]
    fn windows_pen_cancel_messages_defer_until_app_is_free() -> anyhow::Result<()> {
        with_window(async |cx, hwnd, inner, heard| {
            for (msg, wparam, expected_cancel) in [
                (WM_POINTERCAPTURECHANGED, 4usize, true),
                (WM_POINTERCAPTURECHANGED, 4usize, false),
                (WM_ENABLE, 1usize, false),
                (WM_ENABLE, 0usize, true),
                (WM_ENABLE, 0usize, false),
                (WM_ACTIVATE, WA_INACTIVE as usize, true),
            ] {
                if expected_cancel {
                    let down = pen_sample(
                        4,
                        20,
                        30,
                        POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
                        POINTER_CHANGE_FIRSTBUTTON_DOWN,
                        Some(512),
                        10,
                    );
                    inner.follow_pen(hwnd, WM_POINTERDOWN, down);
                    heard.borrow_mut().clear();
                }

                cx.update(|_, _| {
                    inner.handle_msg(hwnd, msg, WPARAM(wparam), LPARAM(0));
                })
                .unwrap();
                cx.foreground_executor().spawn(async {}).await;

                let delivered = heard.take();
                if expected_cancel {
                    assert!(
                        delivered.iter().all(|(_, free)| *free),
                        "msg {msg:#x} {wparam} ran while app was busy"
                    );
                    let events: Vec<_> = delivered.into_iter().map(|(e, _)| e).collect();
                    assert!(
                        matches!(
                            events.as_slice(),
                            [
                                PlatformInput::MouseUp(up),
                                PlatformInput::MousePressure(p),
                                PlatformInput::MouseExited(_),
                            ] if up.button == MouseButton::Left && p.stage == PressureStage::Zero
                        ),
                        "unexpected events for msg {msg:#x} {wparam}: {events:?}"
                    );
                } else {
                    assert!(
                        delivered.is_empty(),
                        "unexpected cancel for msg {msg:#x} {wparam}: {delivered:?}"
                    );
                }
            }
        })
    }

    #[test]
    fn windows_pen_press_ends_ime_composition() -> anyhow::Result<()> {
        with_window(async |_, hwnd, inner, _| {
            inner.state.ime_composing.set(true);
            let hover = pen_sample(
                2,
                10,
                10,
                POINTER_FLAG_INRANGE | POINTER_FLAG_UPDATE,
                POINTER_CHANGE_NONE,
                None,
                1,
            );
            inner.follow_pen(hwnd, WM_POINTERUPDATE, hover);
            assert!(inner.state.ime_composing.get());

            let down = pen_sample(
                2,
                10,
                10,
                POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
                POINTER_CHANGE_FIRSTBUTTON_DOWN,
                Some(512),
                2,
            );
            inner.follow_pen(hwnd, WM_POINTERDOWN, down);
            assert!(!inner.state.ime_composing.get());
        })
    }

    #[test]
    fn windows_pen_ignores_secondary_pen_during_drag_and_switches_on_down() -> anyhow::Result<()> {
        with_window(async |_, hwnd, inner, heard| {
            let down1 = pen_sample(
                1,
                10,
                10,
                POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
                POINTER_CHANGE_FIRSTBUTTON_DOWN,
                None,
                1,
            );
            let hover2 = pen_sample(
                2,
                80,
                80,
                POINTER_FLAG_INRANGE | POINTER_FLAG_UPDATE,
                POINTER_CHANGE_NONE,
                None,
                2,
            );
            inner.follow_pen(hwnd, WM_POINTERDOWN, down1);
            heard.borrow_mut().clear();

            // Stray hovering second pen cannot hijack the active drag.
            inner.follow_pen(hwnd, WM_POINTERUPDATE, hover2);
            assert!(heard.borrow().is_empty());

            // A second pen touching down cancels the first pen cleanly and starts its own press.
            let down2 = pen_sample(
                2,
                80,
                80,
                POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
                POINTER_CHANGE_FIRSTBUTTON_DOWN,
                None,
                3,
            );
            inner.follow_pen(hwnd, WM_POINTERDOWN, down2);
            let events = take_events(&heard);
            assert!(
                matches!(
                    events.as_slice(),
                    [
                        PlatformInput::MouseUp(up),
                        PlatformInput::MouseExited(_),
                        PlatformInput::MouseMove(mv),
                        PlatformInput::MouseDown(dn),
                    ] if up.button == MouseButton::Left
                        && mv.position == point(px(80.), px(80.))
                        && dn.button == MouseButton::Left
                ),
                "got {events:?}"
            );
        })
    }

    #[test]
    fn windows_pen_reentrant_capture_loss_and_unknown_leave_are_safe() -> anyhow::Result<()> {
        with_window(async |cx, hwnd, inner, heard| {
            // Trigger WM_POINTERCAPTURECHANGED synchronously from inside callbacks.input.
            let nested_inner = inner.clone();
            let nested_heard = heard.clone();
            let mut fired = false;
            inner.state.callbacks.input.set(Box::new(move |event| {
                let is_down = matches!(event, PlatformInput::MouseDown(_));
                nested_heard.borrow_mut().push((event, true));
                if is_down && !fired {
                    fired = true;
                    nested_inner.handle_msg(hwnd, WM_POINTERCAPTURECHANGED, WPARAM(12), LPARAM(0));
                }
                Default::default()
            }));

            let down = pen_sample(
                12,
                10,
                10,
                POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
                POINTER_CHANGE_FIRSTBUTTON_DOWN,
                Some(512),
                1,
            );
            inner.follow_pen(hwnd, WM_POINTERDOWN, down);
            cx.foreground_executor().spawn(async {}).await;

            let events = take_events(&heard);
            assert!(
                matches!(
                    events.as_slice(),
                    [
                        PlatformInput::MouseMove(_),
                        PlatformInput::MouseDown(_),
                        PlatformInput::MousePressure(p_down),
                        PlatformInput::MouseUp(up),
                        PlatformInput::MousePressure(p_zero),
                        PlatformInput::MouseExited(_),
                    ] if p_down.stage == PressureStage::Normal
                        && up.button == MouseButton::Left
                        && p_zero.stage == PressureStage::Zero
                ),
                "got {events:?}"
            );

            // Unknown pointer ID on WM_POINTERLEAVE leaves an unrelated active pen intact,
            // and cancels the matching active pen cleanly.
            let down2 = pen_sample(
                15,
                20,
                20,
                POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT | POINTER_FLAG_DOWN,
                POINTER_CHANGE_FIRSTBUTTON_DOWN,
                None,
                2,
            );
            inner.follow_pen(hwnd, WM_POINTERDOWN, down2);
            heard.borrow_mut().clear();

            assert_eq!(
                inner.handle_msg(hwnd, WM_POINTERLEAVE, WPARAM(99), LPARAM(0)),
                None
            );
            assert!(inner.state.pen.borrow().is_active());
            assert!(heard.borrow().is_empty());

            assert_eq!(
                inner.handle_msg(hwnd, WM_POINTERLEAVE, WPARAM(15), LPARAM(0)),
                Some(0)
            );
            assert!(!inner.state.pen.borrow().is_active());
            let events = take_events(&heard);
            assert!(
                matches!(
                    events.as_slice(),
                    [PlatformInput::MouseUp(_), PlatformInput::MouseExited(_)]
                ),
                "got {events:?}"
            );
        })
    }
}
