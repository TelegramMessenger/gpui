use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::Arc,
    thread::{ThreadId, current},
    time::{Duration, Instant},
};

use anyhow::Context;
use gpui_util::ResultExt;
use windows::Win32::{
    Foundation::{FILETIME, HANDLE, HWND, LPARAM, WPARAM},
    Media::{timeBeginPeriod, timeEndPeriod},
    System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CloseThreadpoolTimer, CloseThreadpoolWait,
        CreateThreadpoolTimer, CreateThreadpoolWait, CreateWaitableTimerExW, GetCurrentThread,
        PTP_CALLBACK_INSTANCE, PTP_TIMER, PTP_WAIT, SYNCHRONIZATION_SYNCHRONIZE, SetThreadPriority,
        SetThreadpoolTimer, SetThreadpoolWait, SetWaitableTimer, THREAD_PRIORITY_TIME_CRITICAL,
        TIMER_MODIFY_STATE, TP_CALLBACK_ENVIRON_V3, TP_CALLBACK_PRIORITY,
        TP_CALLBACK_PRIORITY_HIGH, TP_CALLBACK_PRIORITY_LOW, TP_CALLBACK_PRIORITY_NORMAL,
        TrySubmitThreadpoolCallback,
    },
    UI::WindowsAndMessaging::PostMessageW,
};
use windows::core::Owned;

use crate::messages::WM_GPUI_TASK_DISPATCHED_ON_MAIN_THREAD;
use crate::wrapper::SafeHwnd;
use gpui::{
    ForegroundExecutor, PlatformDispatcher, Priority, RunnableVariant, ThreadPriority,
    TimerResolutionGuard, WakeQueueReceiver, WakeQueueSender, run_runnable,
};

/// UI-thread consumer of the dispatcher's foreground tasks.
pub(crate) struct ForegroundQueue {
    receiver: WakeQueueReceiver<RunnableVariant>,
    dispatcher: Arc<WindowsDispatcher>,
    executor: ForegroundExecutor,
}

impl ForegroundQueue {
    pub(crate) fn new(hwnd: HWND, validation_number: usize) -> Self {
        let (main_sender, receiver) = WakeQueueReceiver::new();
        let dispatcher = Arc::new(WindowsDispatcher {
            main_sender,
            main_thread_id: current().id(),
            platform_window_handle: hwnd.into(),
            validation_number,
        });
        Self {
            executor: ForegroundExecutor::new(dispatcher.clone()),
            dispatcher,
            receiver,
        }
    }

    pub(crate) fn executor(&self) -> &ForegroundExecutor {
        &self.executor
    }

    /// Handle one posted wake. Pump native events before reposting so another
    /// wake cannot take priority over the paint and input messages we yielded to.
    pub(crate) fn handle_wake(&self, budget: Duration, pump_events: impl FnOnce()) {
        self.handle_wake_with_idle_hook(budget, pump_events, || {});
    }

    pub(crate) fn handle_wake_with_idle_hook(
        &self,
        budget: Duration,
        pump_events: impl FnOnce(),
        after_empty_pop: impl FnOnce(),
    ) {
        let start = Instant::now();
        let mut after_empty_pop = Some(after_empty_pop);
        let mut receiver = self.receiver.clone();
        while start.elapsed() < budget {
            let Ok(Some(runnable)) = receiver.try_pop_or_disarm(|| {
                if let Some(enqueue) = after_empty_pop.take() {
                    enqueue();
                }
            }) else {
                return;
            };
            run_runnable(runnable);
        }

        log::debug!("foreground task timeout reached");
        pump_events();
        if self.dispatcher.post_wake().is_err() {
            self.dispatcher.main_sender.clear_wake();
        }
    }

    /// The size/move timer does not consume the posted wake or own its flag.
    /// What doesn't fit in `budget` waits for the next timer message or wake.
    pub(crate) fn drain_during_resize(&self, budget: Duration) {
        let start = Instant::now();
        for runnable in self.receiver.try_iter().map_while(Result::ok) {
            run_runnable(runnable);
            if start.elapsed() >= budget {
                break;
            }
        }
    }
}

#[cfg(test)]
mod wake_tests;

struct WindowsDispatcher {
    main_sender: WakeQueueSender<RunnableVariant>,
    main_thread_id: ThreadId,
    platform_window_handle: SafeHwnd,
    validation_number: usize,
}

impl WindowsDispatcher {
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

    fn dispatch_on_main_thread(&self, runnable: RunnableVariant, priority: Priority) {
        self.main_sender
            .send_or_forget(priority, runnable, || self.post_wake().log_err().is_some());
    }

    fn dispatch_after(&self, duration: Duration, runnable: RunnableVariant) {
        self.dispatch_on_threadpool_after(runnable, duration);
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

    fn increase_timer_resolution(&self) -> TimerResolutionGuard {
        unsafe {
            timeBeginPeriod(1);
        }
        gpui_util::defer(Box::new(|| unsafe {
            timeEndPeriod(1);
        }))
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
}
