use std::{
    cell::Cell,
    ffi::c_void,
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering, Ordering::SeqCst},
    },
    thread::{ThreadId, current},
    time::{Duration, Instant},
};

use anyhow::Context;
use gpui_util::ResultExt;
use parking_lot::Mutex;
use windows::Win32::{
    Foundation::{FILETIME, HANDLE, HWND, LPARAM, WPARAM},
    Media::{timeBeginPeriod, timeEndPeriod},
    System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CancelWaitableTimer, CloseThreadpoolTimer,
        CloseThreadpoolWait, CreateThreadpoolTimer, CreateThreadpoolWait, CreateWaitableTimerExW,
        GetCurrentThread, PTP_CALLBACK_INSTANCE, PTP_TIMER, PTP_WAIT, SYNCHRONIZATION_SYNCHRONIZE,
        SetThreadPriority, SetThreadpoolTimer, SetThreadpoolWait, SetWaitableTimer,
        THREAD_PRIORITY_TIME_CRITICAL, TIMER_MODIFY_STATE, TP_CALLBACK_ENVIRON_V3,
        TP_CALLBACK_PRIORITY, TP_CALLBACK_PRIORITY_HIGH, TP_CALLBACK_PRIORITY_LOW,
        TP_CALLBACK_PRIORITY_NORMAL, TrySubmitThreadpoolCallback, WaitForThreadpoolTimerCallbacks,
        WaitForThreadpoolWaitCallbacks,
    },
    UI::WindowsAndMessaging::{PostMessageW, PostQuitMessage},
};
use windows::core::Owned;

use crate::messages::WM_GPUI_TASK_DISPATCHED_ON_MAIN_THREAD;
use crate::wrapper::SafeHwnd;
use gpui::{
    Coalesced, ForegroundExecutor, ForegroundSession, PlatformDispatcher, Priority,
    RunnableVariant, ThreadPriority, WakeStatus, run_runnable, scheduler::ParkGuard,
};

/// UI-thread consumer of the dispatcher's foreground tasks.
pub(crate) struct ForegroundQueue {
    session: ForegroundSession<Coalesced>,
    executor: ForegroundExecutor,
    dispatcher: Arc<WindowsDispatcher>,
    /// The exit code, from posting `WM_QUIT` until the message loop has received it.
    quit_posted: Cell<Option<i32>>,
}

impl ForegroundQueue {
    pub(crate) fn new(hwnd: HWND, validation_number: usize) -> Self {
        let dispatcher = Arc::new(WindowsDispatcher {
            main_thread_id: current().id(),
            platform_window_handle: hwnd.into(),
            validation_number,
            wake_lost: AtomicBool::new(false),
        });
        let session = ForegroundSession::with_wake(dispatcher.clone(), {
            let dispatcher = dispatcher.clone();
            move || dispatcher.wake()
        });
        let executor = session.executor();
        Self {
            session,
            executor,
            dispatcher,
            quit_posted: Cell::new(None),
        }
    }

    /// Ends the message loop, even if foreground tasks never pause.
    ///
    /// `GetMessageW` returns `WM_QUIT` only when no posted message is left, so tasks that
    /// outlast their slice wait for [`Self::resume_after_quit`] instead of posting a wake.
    pub(crate) fn post_quit(&self, exit_code: i32) {
        self.quit_posted.set(Some(exit_code));
        // SAFETY: Posts a message without a payload to the calling thread.
        unsafe { PostQuitMessage(exit_code) };
    }

    /// Posts `WM_QUIT` again if the message loop hasn't received it yet, as a native modal
    /// loop could have removed it. Windows keeps at most one `WM_QUIT` per thread.
    pub(crate) fn repeat_quit(&self) {
        if let Some(exit_code) = self.quit_posted.get() {
            self.post_quit(exit_code);
        }
    }

    /// Lets tasks that were held back for `WM_QUIT` continue during shutdown.
    pub(crate) fn resume_after_quit(&self) {
        if self.quit_posted.take().is_some() {
            self.session.rearm_or_wake();
        }
    }

    /// Handles a wake that couldn't be posted, if there is one. The session
    /// stays pending after its wake, so nothing else would give it a turn.
    pub(crate) fn recover_lost_wake(&self, budget: Duration, pump_events: impl FnOnce() -> bool) {
        if self.dispatcher.wake_lost.swap(false, SeqCst) {
            self.handle_wake(budget, pump_events);
        }
    }

    /// Cancels every foreground task and drops its future.
    pub(crate) fn close(&self) {
        self.session.close();
    }

    pub(crate) fn executor(&self) -> &ForegroundExecutor {
        &self.executor
    }

    /// Handle one posted wake. Pump native events before reposting so another
    /// wake cannot take priority over the paint and input messages we yielded to.
    pub(crate) fn handle_wake(&self, budget: Duration, pump_events: impl FnOnce() -> bool) {
        self.handle_wake_with_idle_hook(budget, pump_events, || {});
    }

    pub(crate) fn handle_wake_with_idle_hook(
        &self,
        budget: Duration,
        pump_events: impl FnOnce() -> bool,
        after_empty_pop: impl FnOnce(),
    ) {
        let start = Instant::now();
        let mut after_empty_pop = Some(after_empty_pop);
        loop {
            if start.elapsed() >= budget {
                log::debug!("foreground task timeout reached");
                break;
            }
            match self.run_next_turn(&mut after_empty_pop) {
                NextTurn::Ran => {}
                NextTurn::Yielded => break,
                NextTurn::Empty => return,
            }
        }

        if pump_events() && self.quit_posted.get().is_none() {
            self.session.rearm_or_wake();
        }
    }

    fn run_next_turn(&self, after_empty_pop: &mut Option<impl FnOnce()>) -> NextTurn {
        if self.session.turn() {
            return NextTurn::Ran;
        }

        if let Some(enqueue) = after_empty_pop.take() {
            enqueue();
        }

        match self.session.rearm_wake() {
            WakeStatus::Rearmed => NextTurn::Empty,
            WakeStatus::MoreWork if self.session.turn() => NextTurn::Ran,
            WakeStatus::MoreWork => NextTurn::Empty,
            WakeStatus::Yielded => NextTurn::Yielded,
        }
    }

    /// The size/move timer does not consume the posted wake or own its flag.
    /// Turns left over after `budget` wait for that wake or the next timer message.
    pub(crate) fn drain_during_resize(&self, budget: Duration) {
        let start = Instant::now();
        // The size/move loop has had a pass since the previous timer message.
        self.session.resume_yielded();
        while start.elapsed() < budget && self.session.turn() {}
    }
}

enum NextTurn {
    Ran,
    /// Only tasks that yielded to the message loop are left.
    Yielded,
    /// The next wake is armed.
    Empty,
}

#[cfg(test)]
mod wake_tests;

struct WindowsDispatcher {
    main_thread_id: ThreadId,
    platform_window_handle: SafeHwnd,
    validation_number: usize,
    /// Set when a wake couldn't be posted, for the UI thread to find before
    /// it next waits for a message.
    wake_lost: AtomicBool,
}

impl WindowsDispatcher {
    fn wake(&self) {
        if self.post_wake().is_ok() {
            return;
        }
        // The UI thread's message queue is most likely full. Post again after
        // setting the flag: if the queue is still full then, the UI thread has
        // messages left to take and sees the flag before it waits.
        self.wake_lost.store(true, SeqCst);
        self.post_wake().log_err();
    }

    fn post_wake(&self) -> windows::core::Result<()> {
        // SAFETY: The wake carries only scalar values, with no borrowed payload.
        unsafe {
            PostMessageW(
                Some(self.platform_window_handle.as_raw()),
                WM_GPUI_TASK_DISPATCHED_ON_MAIN_THREAD,
                WPARAM(self.validation_number),
                LPARAM(0),
            )
        }
    }

    fn dispatch_on_threadpool(&self, priority: TP_CALLBACK_PRIORITY, runnable: RunnableVariant) {
        let environ = TP_CALLBACK_ENVIRON_V3 {
            Version: 3,
            CallbackPriority: priority,
            Size: size_of::<TP_CALLBACK_ENVIRON_V3>() as u32,
            ..Default::default()
        };

        // If the thread pool never runs our callback, the matching `from_raw` is never called, which leaks the runnable.
        // Dropping the scheduled runnable would cancel its task and make the next poll of any awaiter panic. Since we expect
        // the scenario to usually happen during shutdown, this leak is acceptable.
        let context = runnable.into_raw().as_ptr() as *mut c_void;

        unsafe {
            TrySubmitThreadpoolCallback(Some(run_work_callback), Some(context), Some(&environ))
                .log_err();
        }
    }

    fn dispatch_on_threadpool_after(&self, runnable: RunnableVariant, duration: Duration) {
        // A negative due time is a relative delay in units of 100 ns. Round it up, so that the
        // timer doesn't fire early.
        let due = -(duration.as_nanos().div_ceil(100).min(i64::MAX as u128) as i64);

        // Windows 10 before version 1803 has no high-resolution timers. A thread pool timer waits
        // for the next clock tick, up to 15.6 ms, and can also fire a millisecond early.
        let Err(runnable) = HighResolutionTimer::start(runnable, due) else {
            return;
        };

        let context = runnable.into_raw().as_ptr() as *mut c_void;

        // SAFETY: `run_timer_callback` takes over the runnable in `context`, once, because the
        // timer has no period. `due_time` is only read during the call.
        unsafe {
            if let Ok(timer) = CreateThreadpoolTimer(Some(run_timer_callback), Some(context), None)
            {
                let due = due as u64;
                let due_time = FILETIME {
                    dwLowDateTime: due as u32,
                    dwHighDateTime: (due >> 32) as u32,
                };
                SetThreadpoolTimer(timer, Some(&due_time), 0, None);
            }
        }
    }

    fn dispatch_on_threadpool_after_cancellable(
        &self,
        runnable: RunnableVariant,
        duration: Duration,
    ) -> Box<dyn FnOnce() + Send> {
        // A saturated delay (>= 29,247 years) can never elapse; keep the runnable alive only
        // while the timer exists instead of arming kernel handles forever.
        let ticks = duration.as_nanos().div_ceil(100);
        if ticks >= i64::MAX as u128 {
            return Box::new(move || drop(runnable));
        }
        let due = -(ticks as i64);

        let runnable = match CancellableHighResTimer::start(runnable, due) {
            Ok(guard) => return Box::new(move || drop(guard)),
            Err(runnable) => runnable,
        };

        match CancellableThreadpoolTimer::start(runnable, due) {
            Ok(guard) => Box::new(move || drop(guard)),
            Err(runnable) => Box::new(move || drop(runnable)),
        }
    }
}

const TIMER_STATE_ARMED: u8 = 0;
const TIMER_STATE_FIRED: u8 = 1;
const TIMER_STATE_CANCELLED: u8 = 2;

/// Wraps an owned Win32 kernel handle so it can be cancelled and closed from any thread.
struct SendHandle(Owned<HANDLE>);

// SAFETY: Win32 waitable timer handles are process-wide kernel objects that may be cancelled and
// closed from any thread.
unsafe impl Send for SendHandle {}

struct HighResTimerSlot {
    runnable: Mutex<Option<RunnableVariant>>,
    timer: Mutex<Option<SendHandle>>,
    wait: AtomicIsize,
    state: AtomicU8,
    callback_entered: AtomicBool,
}

struct CancellableHighResTimer {
    slot: Arc<HighResTimerSlot>,
}

impl CancellableHighResTimer {
    fn start(runnable: RunnableVariant, due: i64) -> Result<Self, RunnableVariant> {
        // SAFETY: The new handle has no other owner. `due` is only read during the call.
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                (TIMER_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE).0,
            )
            .map(|timer| Owned::new(timer))
            .and_then(|timer| SetWaitableTimer(*timer, &due, 0, None, None, false).map(|_| timer))
        };
        let Ok(timer) = timer else {
            return Err(runnable);
        };

        let handle = *timer;
        let slot = Arc::new(HighResTimerSlot {
            runnable: Mutex::new(Some(runnable)),
            timer: Mutex::new(Some(SendHandle(timer))),
            wait: AtomicIsize::new(0),
            state: AtomicU8::new(TIMER_STATE_ARMED),
            callback_entered: AtomicBool::new(false),
        });
        let context = Arc::into_raw(Arc::clone(&slot)).cast_mut().cast::<c_void>();

        // SAFETY: `context` owns one strong `Arc<HighResTimerSlot>` reference that is reclaimed
        // either by `run_cancellable_wait_callback` (which sets `callback_entered = true`) or by
        // `CancellableHighResTimer::drop` after `WaitForThreadpoolWaitCallbacks` confirms no
        // callback ran.
        unsafe {
            match CreateThreadpoolWait(Some(run_cancellable_wait_callback), Some(context), None) {
                Ok(wait) => {
                    slot.wait.store(wait.0, Ordering::Release);
                    SetThreadpoolWait(wait, Some(handle), None);
                    Ok(Self { slot })
                }
                Err(_) => {
                    drop(Arc::from_raw(context.cast::<HighResTimerSlot>()));
                    let runnable = slot
                        .runnable
                        .lock()
                        .take()
                        .expect("runnable missing after failed CreateThreadpoolWait");
                    Err(runnable)
                }
            }
        }
    }
}

impl Drop for CancellableHighResTimer {
    fn drop(&mut self) {
        if self
            .slot
            .state
            .compare_exchange(
                TIMER_STATE_ARMED,
                TIMER_STATE_CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }

        // Release the runnable immediately before tearing down OS objects.
        let runnable = self.slot.runnable.lock().take();
        drop(runnable);

        if let Some(timer) = self.slot.timer.lock().as_ref() {
            // SAFETY: The handle is still open until after `WaitForThreadpoolWaitCallbacks`.
            let _ = unsafe { CancelWaitableTimer(*timer.0) };
        }

        let wait = PTP_WAIT(self.slot.wait.load(Ordering::Acquire));
        // SAFETY: Winning `TIMER_STATE_CANCELLED` guarantees `run_cancellable_wait_callback` will
        // never close `wait` or invoke user code. Disassociating the handle and waiting with
        // `fCancelPendingCallbacks = true` ensures any in-flight callback returns before `wait`
        // and the waitable timer handle are closed (and cannot deadlock because the callback only
        // invokes `run_runnable` when it wins `TIMER_STATE_FIRED`).
        unsafe {
            SetThreadpoolWait(wait, None, None);
            WaitForThreadpoolWaitCallbacks(wait, true);
            CloseThreadpoolWait(wait);
        }

        let timer = self.slot.timer.lock().take();
        drop(timer);

        if !self.slot.callback_entered.load(Ordering::Acquire) {
            // SAFETY: No callback ran or will ever run, so the raw `Arc` reference created in
            // `start` has not been reclaimed yet.
            unsafe {
                drop(Arc::from_raw(Arc::as_ptr(&self.slot)));
            }
        }
    }
}

struct ThreadpoolTimerSlot {
    runnable: Mutex<Option<RunnableVariant>>,
    timer: AtomicIsize,
    state: AtomicU8,
    callback_entered: AtomicBool,
}

struct CancellableThreadpoolTimer {
    slot: Arc<ThreadpoolTimerSlot>,
}

impl CancellableThreadpoolTimer {
    fn start(runnable: RunnableVariant, due: i64) -> Result<Self, RunnableVariant> {
        let slot = Arc::new(ThreadpoolTimerSlot {
            runnable: Mutex::new(Some(runnable)),
            timer: AtomicIsize::new(0),
            state: AtomicU8::new(TIMER_STATE_ARMED),
            callback_entered: AtomicBool::new(false),
        });
        let context = Arc::into_raw(Arc::clone(&slot)).cast_mut().cast::<c_void>();

        // SAFETY: `context` owns one strong `Arc<ThreadpoolTimerSlot>` reference that is
        // reclaimed either by `run_cancellable_timer_callback` or by
        // `CancellableThreadpoolTimer::drop` after `WaitForThreadpoolTimerCallbacks`.
        unsafe {
            match CreateThreadpoolTimer(Some(run_cancellable_timer_callback), Some(context), None) {
                Ok(timer) => {
                    slot.timer.store(timer.0, Ordering::Release);
                    let due = due as u64;
                    let due_time = FILETIME {
                        dwLowDateTime: due as u32,
                        dwHighDateTime: (due >> 32) as u32,
                    };
                    SetThreadpoolTimer(timer, Some(&due_time), 0, None);
                    Ok(Self { slot })
                }
                Err(_) => {
                    drop(Arc::from_raw(context.cast::<ThreadpoolTimerSlot>()));
                    let runnable = slot
                        .runnable
                        .lock()
                        .take()
                        .expect("runnable missing after failed CreateThreadpoolTimer");
                    Err(runnable)
                }
            }
        }
    }
}

impl Drop for CancellableThreadpoolTimer {
    fn drop(&mut self) {
        if self
            .slot
            .state
            .compare_exchange(
                TIMER_STATE_ARMED,
                TIMER_STATE_CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }

        let runnable = self.slot.runnable.lock().take();
        drop(runnable);

        let timer = PTP_TIMER(self.slot.timer.load(Ordering::Acquire));
        // SAFETY: Winning `TIMER_STATE_CANCELLED` guarantees `run_cancellable_timer_callback`
        // will never close `timer` or invoke user code. Disarming the timer and waiting with
        // `fCancelPendingCallbacks = true` guarantees no callback is running or pending before
        // `CloseThreadpoolTimer` frees it.
        unsafe {
            SetThreadpoolTimer(timer, None, 0, None);
            WaitForThreadpoolTimerCallbacks(timer, true);
            CloseThreadpoolTimer(timer);
        }

        if !self.slot.callback_entered.load(Ordering::Acquire) {
            // SAFETY: No callback ran or will ever run, so the raw `Arc` reference created in
            // `start` has not been reclaimed yet.
            unsafe {
                drop(Arc::from_raw(Arc::as_ptr(&self.slot)));
            }
        }
    }
}

/// A runnable waiting for a timer that doesn't depend on the system clock tick.
struct HighResolutionTimer {
    runnable: RunnableVariant,
    timer: Owned<HANDLE>,
}

impl HighResolutionTimer {
    /// Runs `runnable` on the thread pool at `due`, see `SetWaitableTimer`. Hands it back if
    /// Windows can't create the timer.
    fn start(runnable: RunnableVariant, due: i64) -> Result<(), RunnableVariant> {
        // SAFETY: The new handle has no other owner. `due` is only read during the call.
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                (TIMER_MODIFY_STATE | SYNCHRONIZATION_SYNCHRONIZE).0,
            )
            .map(|timer| Owned::new(timer))
            .and_then(|timer| SetWaitableTimer(*timer, &due, 0, None, None, false).map(|_| timer))
        };
        let Ok(timer) = timer else {
            return Err(runnable);
        };

        let handle = *timer;
        let context = Box::into_raw(Box::new(Self { runnable, timer }));
        // SAFETY: On success `run_wait_callback` takes over `context`, once, because a wait ends
        // with its first callback. The handle stays open until then. On failure no callback
        // knows `context`, so it is still ours.
        unsafe {
            match CreateThreadpoolWait(Some(run_wait_callback), Some(context.cast()), None) {
                Ok(wait) => {
                    SetThreadpoolWait(wait, Some(handle), None);
                    Ok(())
                }
                Err(_) => Err(Box::from_raw(context).runnable),
            }
        }
    }
}

impl PlatformDispatcher for WindowsDispatcher {
    fn is_main_thread(&self) -> bool {
        current().id() == self.main_thread_id
    }

    fn dispatch(&self, runnable: RunnableVariant, priority: Priority) {
        let priority = match priority {
            #[allow(deprecated)]
            Priority::RealtimeAudio => unreachable!("realtime work uses a dedicated thread"),
            Priority::High => TP_CALLBACK_PRIORITY_HIGH,
            Priority::Medium => TP_CALLBACK_PRIORITY_NORMAL,
            Priority::Low => TP_CALLBACK_PRIORITY_LOW,
        };
        self.dispatch_on_threadpool(priority, runnable);
    }

    fn dispatch_after(&self, duration: Duration, runnable: RunnableVariant) {
        self.dispatch_on_threadpool_after(runnable, duration);
    }

    fn dispatch_after_cancellable(
        &self,
        duration: Duration,
        runnable: RunnableVariant,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        Some(self.dispatch_on_threadpool_after_cancellable(runnable, duration))
    }

    fn spawn_dedicated_thread(
        &self,
        name: String,
        priority: ThreadPriority,
        body: Box<dyn FnOnce() + Send>,
    ) -> anyhow::Result<()> {
        std::thread::Builder::new().name(name).spawn(move || {
            match priority {
                ThreadPriority::Normal
                | ThreadPriority::UserInteractive
                | ThreadPriority::Utility => {}
                ThreadPriority::High => {
                    // SAFETY: The pseudo-handle refers to the calling thread.
                    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) }
                        .context("thread priority")
                        .log_err();
                }
            }
            body();
        })?;
        Ok(())
    }

    fn increase_timer_resolution(&self) -> Option<ParkGuard> {
        struct WindowsTimerResolution;

        impl Drop for WindowsTimerResolution {
            fn drop(&mut self) {
                // SAFETY: Paired with the `timeBeginPeriod(1)` call that created `Self`.
                unsafe {
                    timeEndPeriod(1);
                }
            }
        }

        // SAFETY: `timeBeginPeriod(1)` is paired with `timeEndPeriod(1)` in
        // `WindowsTimerResolution::drop`.
        unsafe {
            timeBeginPeriod(1);
        }
        Some(ParkGuard::new(WindowsTimerResolution))
    }
}

unsafe extern "system" fn run_work_callback(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
) {
    let runnable = unsafe { RunnableVariant::from_raw(NonNull::new_unchecked(context as *mut ())) };
    run_runnable(runnable);
}

unsafe extern "system" fn run_timer_callback(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    timer: PTP_TIMER,
) {
    let runnable = unsafe { RunnableVariant::from_raw(NonNull::new_unchecked(context as *mut ())) };
    run_runnable(runnable);
    unsafe { CloseThreadpoolTimer(timer) };
}

unsafe extern "system" fn run_wait_callback(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    wait: PTP_WAIT,
    _wait_result: u32,
) {
    // SAFETY: `HighResolutionTimer::start` leaked this box for the only callback of the wait.
    let HighResolutionTimer { runnable, timer } =
        *unsafe { Box::from_raw(context.cast::<HighResolutionTimer>()) };
    // SAFETY: The wait is over, so nothing uses `timer` anymore. Windows frees the wait object
    // when this callback returns.
    unsafe { CloseThreadpoolWait(wait) };
    drop(timer);
    run_runnable(runnable);
}

unsafe extern "system" fn run_cancellable_wait_callback(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    wait: PTP_WAIT,
    _wait_result: u32,
) {
    // SAFETY: `CancellableHighResTimer::start` handed one strong `Arc` reference to this callback.
    let slot = unsafe { Arc::from_raw(context.cast::<HighResTimerSlot>()) };
    slot.callback_entered.store(true, Ordering::Release);
    if slot
        .state
        .compare_exchange(
            TIMER_STATE_ARMED,
            TIMER_STATE_FIRED,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
    {
        let runnable = slot.runnable.lock().take();
        let timer = slot.timer.lock().take();
        // SAFETY: Winning `TIMER_STATE_FIRED` guarantees `CancellableHighResTimer::drop` will not
        // touch `wait` or `timer`. Windows frees `wait` when this callback returns.
        unsafe { CloseThreadpoolWait(wait) };
        drop(timer);
        drop(slot);
        if let Some(runnable) = runnable {
            run_runnable(runnable);
        }
    }
}

unsafe extern "system" fn run_cancellable_timer_callback(
    _instance: PTP_CALLBACK_INSTANCE,
    context: *mut c_void,
    timer: PTP_TIMER,
) {
    // SAFETY: `CancellableThreadpoolTimer::start` handed one strong `Arc` reference to this
    // callback.
    let slot = unsafe { Arc::from_raw(context.cast::<ThreadpoolTimerSlot>()) };
    slot.callback_entered.store(true, Ordering::Release);
    if slot
        .state
        .compare_exchange(
            TIMER_STATE_ARMED,
            TIMER_STATE_FIRED,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
    {
        let runnable = slot.runnable.lock().take();
        // SAFETY: Winning `TIMER_STATE_FIRED` guarantees `CancellableThreadpoolTimer::drop` will
        // not touch `timer`. Windows frees `timer` when this callback returns.
        unsafe { CloseThreadpoolTimer(timer) };
        drop(slot);
        if let Some(runnable) = runnable {
            run_runnable(runnable);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{executor::block_on, future::join_all};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    #[test]
    fn finished_timers_close_their_handles() {
        let open_handles = || {
            let mut count = 0;
            // SAFETY: The pseudo-handle is always valid and `count` outlives the call.
            unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) }.unwrap();
            count
        };
        let queue = ForegroundQueue::new(HWND::default(), 0);
        let executor = queue.executor().background_executor();
        let before = open_handles();
        block_on(join_all(
            (0..4000).map(|_| executor.timer(Duration::from_millis(1))),
        ));
        // Tests running next to this one open handles too.
        assert!(open_handles() < before + 2000);
    }

    fn make_test_runnable(
        on_run: Box<dyn FnOnce() + Send>,
        on_drop: Box<dyn FnOnce() + Send>,
    ) -> RunnableVariant {
        struct OnDrop(Option<Box<dyn FnOnce() + Send>>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                if let Some(callback) = self.0.take() {
                    callback();
                }
            }
        }
        let guard = OnDrop(Some(on_drop));
        let (runnable, task) = gpui::scheduler::RunnableBuilder::new()
            .metadata(gpui::RunnableMeta::here())
            .spawn(
                move |_| async move {
                    on_run();
                    drop(guard);
                },
                |_| {},
            );
        task.detach();
        runnable
    }

    #[test]
    fn cancellable_timers_drop_runnables_close_handles_and_never_fire() {
        use std::sync::atomic::AtomicUsize;

        let open_handles = || {
            let mut count = 0u32;
            // SAFETY: The pseudo-handle is always valid and `count` outlives the call.
            unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) }.unwrap();
            count
        };

        let queue = ForegroundQueue::new(HWND::default(), 0);
        let dispatcher = &queue.dispatcher;

        // 1. Live timer fires cleanly and completes.
        let (fired_tx, fired_rx) = std::sync::mpsc::channel();
        let cancel_live = dispatcher
            .dispatch_after_cancellable(
                Duration::from_millis(15),
                make_test_runnable(
                    Box::new(move || {
                        let _ = fired_tx.send(());
                    }),
                    Box::new(|| {}),
                ),
            )
            .expect("WindowsDispatcher supports cancellable timers");
        fired_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("live Windows timer must fire");
        cancel_live();

        // 2. Canceled finite timers drop their runnables immediately and never fire.
        let canceled_runs = Arc::new(AtomicUsize::new(0));
        let canceled_drops = Arc::new(AtomicUsize::new(0));
        let mut cancels = Vec::new();
        for _ in 0..50 {
            let runs = Arc::clone(&canceled_runs);
            let drops = Arc::clone(&canceled_drops);
            cancels.push(
                dispatcher
                    .dispatch_after_cancellable(
                        Duration::from_millis(35),
                        make_test_runnable(
                            Box::new(move || {
                                runs.fetch_add(1, Ordering::SeqCst);
                            }),
                            Box::new(move || {
                                drops.fetch_add(1, Ordering::SeqCst);
                            }),
                        ),
                    )
                    .expect("cancel handle"),
            );
        }
        for cancel in cancels {
            cancel();
        }
        assert_eq!(
            canceled_drops.load(Ordering::SeqCst),
            50,
            "canceled timers must drop their runnables immediately"
        );
        std::thread::sleep(Duration::from_millis(90));
        assert_eq!(
            canceled_runs.load(Ordering::SeqCst),
            0,
            "canceled Windows timers must never fire after cancellation"
        );

        // 3. Saturated delays avoid arming kernel timer handles and drop immediately on cancel.
        let max_dropped = Arc::new(AtomicUsize::new(0));
        let handles_before_saturated = open_handles();
        let mut saturated_cancels = Vec::new();
        for _ in 0..200 {
            for saturated in [Duration::MAX, Duration::from_secs(1_000_000_000_000)] {
                let drops = Arc::clone(&max_dropped);
                saturated_cancels.push(
                    dispatcher
                        .dispatch_after_cancellable(
                            saturated,
                            make_test_runnable(
                                Box::new(|| panic!("saturated timer must never fire")),
                                Box::new(move || {
                                    drops.fetch_add(1, Ordering::SeqCst);
                                }),
                            ),
                        )
                        .expect("cancel handle"),
                );
            }
        }
        assert!(
            open_handles() < handles_before_saturated + 100,
            "saturated timers must not allocate kernel waitable timer handles"
        );
        for cancel in saturated_cancels {
            cancel();
        }
        assert_eq!(max_dropped.load(Ordering::SeqCst), 400);

        // 4. High-res timer releases its slot Arc and kernel handles immediately on drop.
        let guard = CancellableHighResTimer::start(
            make_test_runnable(Box::new(|| {}), Box::new(|| {})),
            -(60_i64 * 10_000_000),
        )
        .expect("high-resolution timer should start");
        let weak_slot = Arc::downgrade(&guard.slot);
        assert!(weak_slot.upgrade().is_some());
        drop(guard);
        assert!(
            weak_slot.upgrade().is_none(),
            "canceling high-resolution timer must release HighResTimerSlot immediately"
        );

        let executor = queue.executor().background_executor();
        let handles_before_bulk = open_handles();
        let bulk: Vec<_> = (0..1000)
            .map(|_| executor.timer(Duration::from_secs(60)))
            .collect();
        drop(bulk);
        assert!(
            open_handles() < handles_before_bulk + 200,
            "dropping armed timers must close their kernel handles immediately"
        );

        // 5. Stress race between timer expiration and cancellation: every runnable runs at most
        // once and always drops cleanly.
        let race_drops = Arc::new(AtomicUsize::new(0));
        let mut race_runs = Vec::with_capacity(64);
        for _ in 0..64 {
            let runs = Arc::new(AtomicUsize::new(0));
            race_runs.push(Arc::clone(&runs));
            let drops = Arc::clone(&race_drops);
            let cancel = dispatcher
                .dispatch_after_cancellable(
                    Duration::from_millis(1),
                    make_test_runnable(
                        Box::new(move || {
                            runs.fetch_add(1, Ordering::SeqCst);
                        }),
                        Box::new(move || {
                            drops.fetch_add(1, Ordering::SeqCst);
                        }),
                    ),
                )
                .expect("cancel handle");
            std::thread::sleep(Duration::from_micros(900));
            cancel();
        }
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(race_drops.load(Ordering::SeqCst), 64);
        assert!(
            race_runs
                .iter()
                .all(|count| count.load(Ordering::SeqCst) <= 1),
            "no timer runnable may run more than once"
        );
    }

    #[test]
    fn cancellable_threadpool_timer_fallback_drops_and_cancels_cleanly() {
        use std::sync::atomic::AtomicUsize;

        // 1. Live fallback timer fires.
        let (tx, rx) = std::sync::mpsc::channel();
        let guard = CancellableThreadpoolTimer::start(
            make_test_runnable(
                Box::new(move || {
                    let _ = tx.send(());
                }),
                Box::new(|| {}),
            ),
            -(15_i64 * 10_000),
        )
        .expect("threadpool timer should start");
        rx.recv_timeout(Duration::from_secs(5))
            .expect("live fallback timer must fire");
        drop(guard);

        // 2. Canceled fallback timers drop runnables immediately, free their slot, and never fire.
        let runs = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let mut guards = Vec::new();
        let mut weaks = Vec::new();
        for _ in 0..50 {
            let r = Arc::clone(&runs);
            let d = Arc::clone(&drops);
            let guard = CancellableThreadpoolTimer::start(
                make_test_runnable(
                    Box::new(move || {
                        r.fetch_add(1, Ordering::SeqCst);
                    }),
                    Box::new(move || {
                        d.fetch_add(1, Ordering::SeqCst);
                    }),
                ),
                -(35_i64 * 10_000),
            )
            .expect("threadpool timer should start");
            weaks.push(Arc::downgrade(&guard.slot));
            guards.push(guard);
        }
        drop(guards);
        assert_eq!(drops.load(Ordering::SeqCst), 50);
        assert!(weaks.iter().all(|w| w.upgrade().is_none()));
        std::thread::sleep(Duration::from_millis(90));
        assert_eq!(runs.load(Ordering::SeqCst), 0);

        // 3. Race stress on fallback timer.
        let race_drops = Arc::new(AtomicUsize::new(0));
        let mut race_runs = Vec::with_capacity(64);
        for _ in 0..64 {
            let r = Arc::new(AtomicUsize::new(0));
            race_runs.push(Arc::clone(&r));
            let d = Arc::clone(&race_drops);
            let guard = CancellableThreadpoolTimer::start(
                make_test_runnable(
                    Box::new(move || {
                        r.fetch_add(1, Ordering::SeqCst);
                    }),
                    Box::new(move || {
                        d.fetch_add(1, Ordering::SeqCst);
                    }),
                ),
                -10_000,
            )
            .expect("threadpool timer should start");
            std::thread::sleep(Duration::from_micros(900));
            drop(guard);
        }
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(race_drops.load(Ordering::SeqCst), 64);
        assert!(race_runs.iter().all(|c| c.load(Ordering::SeqCst) <= 1));
    }

    #[test]
    fn self_canceling_from_inside_timer_callback_does_not_deadlock() {
        // High-resolution timer: drop the guard synchronously inside its own firing runnable.
        let holder: Arc<Mutex<Option<CancellableHighResTimer>>> = Arc::new(Mutex::new(None));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let holder_cb = Arc::clone(&holder);
        let guard = CancellableHighResTimer::start(
            make_test_runnable(
                Box::new(move || {
                    let g = holder_cb.lock().take();
                    drop(g);
                    let _ = done_tx.send(());
                }),
                Box::new(|| {}),
            ),
            -(10_i64 * 10_000),
        )
        .expect("high-res timer should start");
        *holder.lock() = Some(guard);
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("self-canceling high-res timer must not deadlock");

        // Threadpool fallback timer: drop the guard synchronously inside its own firing runnable.
        let tp_holder: Arc<Mutex<Option<CancellableThreadpoolTimer>>> = Arc::new(Mutex::new(None));
        let (tp_done_tx, tp_done_rx) = std::sync::mpsc::channel();
        let tp_holder_cb = Arc::clone(&tp_holder);
        let tp_guard = CancellableThreadpoolTimer::start(
            make_test_runnable(
                Box::new(move || {
                    let g = tp_holder_cb.lock().take();
                    drop(g);
                    let _ = tp_done_tx.send(());
                }),
                Box::new(|| {}),
            ),
            -(10_i64 * 10_000),
        )
        .expect("threadpool timer should start");
        *tp_holder.lock() = Some(tp_guard);
        tp_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("self-canceling threadpool timer must not deadlock");
    }
}
