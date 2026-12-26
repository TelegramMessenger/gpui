use dispatch2::{
    _dispatch_source_type_timer, DispatchObject, DispatchQueue, DispatchQueueGlobalPriority,
    DispatchRetained, DispatchSource, DispatchTime, GlobalQueueIdentifier,
};
use gpui::{ActivityGuard, PlatformDispatcher, Priority, RunnableVariant, ThreadPriority};
use gpui_util::ResultExt;
use mach2::{
    kern_return::KERN_SUCCESS,
    mach_time::mach_timebase_info_data_t,
    thread_policy::{
        THREAD_EXTENDED_POLICY, THREAD_EXTENDED_POLICY_COUNT, THREAD_PRECEDENCE_POLICY,
        THREAD_PRECEDENCE_POLICY_COUNT, THREAD_TIME_CONSTRAINT_POLICY,
        THREAD_TIME_CONSTRAINT_POLICY_COUNT, thread_extended_policy_data_t,
        thread_precedence_policy_data_t, thread_time_constraint_policy_data_t,
    },
};

use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, NSString, NSThread};
use parking_lot::Mutex;
use std::{ffi::c_void, ptr::NonNull, sync::Arc, time::Duration};

type TimerSlot = Mutex<Option<RunnableVariant>>;

struct AppleTimerGuard {
    source: DispatchRetained<DispatchSource>,
    slot: Arc<TimerSlot>,
}

impl Drop for AppleTimerGuard {
    fn drop(&mut self) {
        self.source.cancel();
        let runnable = self.slot.lock().take();
        drop(runnable);
    }
}

fn schedule_apple_timer(
    duration: Duration,
    runnable: RunnableVariant,
) -> (Box<dyn FnOnce() + Send>, Option<std::sync::Weak<TimerSlot>>) {
    // A saturated delay can never elapse; keep the runnable alive only while
    // the timer exists instead of arming a kernel timer source forever.
    let Ok(nanos) = i64::try_from(duration.as_nanos()) else {
        return (Box::new(move || drop(runnable)), None);
    };
    if nanos == i64::MAX {
        return (Box::new(move || drop(runnable)), None);
    }
    let when = DispatchTime::NOW.time(nanos);
    if when == DispatchTime::FOREVER {
        return (Box::new(move || drop(runnable)), None);
    }

    let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::Priority(
        DispatchQueueGlobalPriority::High,
    ));
    // SAFETY: `_dispatch_source_type_timer` is a static libdispatch timer source type;
    // handle and mask are 0 for a standard timer source on the global queue.
    let source = unsafe {
        DispatchSource::new(
            (&raw const _dispatch_source_type_timer).cast_mut(),
            0,
            0,
            Some(&queue),
        )
    };

    let slot = Arc::new(Mutex::new(Some(runnable)));
    let weak = cfg!(test).then(|| Arc::downgrade(&slot));
    let context = Arc::into_raw(Arc::clone(&slot)).cast_mut().cast::<c_void>();
    // SAFETY: `context` owns one strong `Arc<TimerSlot>` reference until `finalize_timer`
    // reclaims it when libdispatch deallocates `source` after all event handlers finish.
    unsafe {
        source.set_context(context);
        source.set_finalizer_f(finalize_timer);
    }
    source.set_event_handler_f(fire_timer);
    source.set_timer(when, DispatchTime::FOREVER.0, 0);
    source.activate();

    let guard = AppleTimerGuard { source, slot };
    (Box::new(move || drop(guard)), weak)
}

pub struct AppleDispatcher;

impl AppleDispatcher {
    pub fn new() -> Self {
        Self
    }
}

impl PlatformDispatcher for AppleDispatcher {
    fn is_main_thread(&self) -> bool {
        NSThread::isMainThread_class()
    }

    fn dispatch(&self, runnable: RunnableVariant, priority: Priority) {
        let context = runnable.into_raw().as_ptr() as *mut c_void;

        let queue_priority = match priority {
            #[allow(deprecated)]
            Priority::RealtimeAudio => unreachable!("realtime work uses a dedicated thread"),
            Priority::High => DispatchQueueGlobalPriority::High,
            Priority::Medium => DispatchQueueGlobalPriority::Default,
            Priority::Low => DispatchQueueGlobalPriority::Low,
        };

        unsafe {
            DispatchQueue::global_queue(GlobalQueueIdentifier::Priority(queue_priority))
                .exec_async_f(context, trampoline);
        }
    }

    fn dispatch_on_main_thread(&self, runnable: RunnableVariant, _priority: Priority) {
        let context = runnable.into_raw().as_ptr() as *mut c_void;
        unsafe {
            DispatchQueue::main().exec_async_f(context, trampoline);
        }
    }

    fn dispatch_after(&self, duration: Duration, runnable: RunnableVariant) {
        let context = runnable.into_raw().as_ptr() as *mut c_void;
        let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::Priority(
            DispatchQueueGlobalPriority::High,
        ));
        // A longer delay saturates to "forever" instead of wrapping into the past.
        let nanos = i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX);
        let when = DispatchTime::NOW.time(nanos);
        unsafe {
            DispatchQueue::exec_after_f(when, &queue, context, trampoline);
        }
    }

    fn dispatch_after_cancellable(
        &self,
        duration: Duration,
        runnable: RunnableVariant,
    ) -> Option<Box<dyn FnOnce() + Send>> {
        Some(schedule_apple_timer(duration, runnable).0)
    }

    fn spawn_dedicated_thread(
        &self,
        name: String,
        priority: ThreadPriority,
        body: Box<dyn FnOnce() + Send>,
    ) -> anyhow::Result<()> {
        std::thread::Builder::new().name(name).spawn(move || {
            match priority {
                ThreadPriority::Normal => {}
                ThreadPriority::High => {
                    set_audio_thread_priority().log_err();
                }
                ThreadPriority::UserInteractive => {
                    set_qos(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE)
                }
                ThreadPriority::Utility => set_qos(libc::qos_class_t::QOS_CLASS_UTILITY),
            }
            body();
        })?;
        Ok(())
    }
}

pub struct AppleActivity {
    activity: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

// The activity token returned by NSProcessInfo is thread-safe
unsafe impl Send for AppleActivity {}

impl AppleActivity {
    /// Begin user-initiated work while allowing the system to sleep when idle.
    pub fn prevent_app_nap(reason: &str) -> ActivityGuard {
        Self::begin(
            reason,
            NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
        )
    }

    pub fn begin(reason: &str, options: NSActivityOptions) -> ActivityGuard {
        let activity = Self {
            activity: NSProcessInfo::processInfo()
                .beginActivityWithOptions_reason(options, &NSString::from_str(reason)),
        };
        ActivityGuard::new(move || drop(activity))
    }
}

impl Drop for AppleActivity {
    fn drop(&mut self) {
        unsafe { NSProcessInfo::processInfo().endActivity(&self.activity) };
    }
}

fn set_qos(qos: libc::qos_class_t) {
    // SAFETY: This changes only the calling thread's QoS with a valid relative priority.
    unsafe { libc::pthread_set_qos_class_self_np(qos, 0) };
}

fn set_audio_thread_priority() -> anyhow::Result<()> {
    // https://chromium.googlesource.com/chromium/chromium/+/master/base/threading/platform_thread_mac.mm#93

    // SAFETY: always safe to call
    let thread_id = unsafe { libc::pthread_self() };

    // SAFETY: thread_id is a valid thread id
    let thread_id = unsafe { libc::pthread_mach_thread_np(thread_id) };

    // Fixed priority thread
    let mut policy = thread_extended_policy_data_t { timeshare: 0 };

    // SAFETY: thread_id is a valid thread id
    // SAFETY: thread_extended_policy_data_t is passed as THREAD_EXTENDED_POLICY
    let result = unsafe {
        mach2::thread_policy::thread_policy_set(
            thread_id,
            THREAD_EXTENDED_POLICY,
            &mut policy as *mut _ as *mut _,
            THREAD_EXTENDED_POLICY_COUNT,
        )
    };

    if result != KERN_SUCCESS {
        anyhow::bail!("failed to set thread extended policy");
    }

    // relatively high priority
    let mut precedence = thread_precedence_policy_data_t { importance: 63 };

    // SAFETY: thread_id is a valid thread id
    // SAFETY: thread_precedence_policy_data_t is passed as THREAD_PRECEDENCE_POLICY
    let result = unsafe {
        mach2::thread_policy::thread_policy_set(
            thread_id,
            THREAD_PRECEDENCE_POLICY,
            &mut precedence as *mut _ as *mut _,
            THREAD_PRECEDENCE_POLICY_COUNT,
        )
    };

    if result != KERN_SUCCESS {
        anyhow::bail!("failed to set thread precedence policy");
    }

    const GUARANTEED_AUDIO_DUTY_CYCLE: f32 = 0.75;
    const MAX_AUDIO_DUTY_CYCLE: f32 = 0.85;

    // ~128 frames @ 44.1KHz
    const TIME_QUANTUM: f32 = 2.9;

    const AUDIO_TIME_NEEDED: f32 = GUARANTEED_AUDIO_DUTY_CYCLE * TIME_QUANTUM;
    const MAX_TIME_ALLOWED: f32 = MAX_AUDIO_DUTY_CYCLE * TIME_QUANTUM;

    let mut timebase_info = mach_timebase_info_data_t { numer: 0, denom: 0 };
    // SAFETY: timebase_info is a valid pointer to a mach_timebase_info_data_t struct
    unsafe { mach2::mach_time::mach_timebase_info(&mut timebase_info) };

    let ms_to_abs_time = ((timebase_info.denom as f32) / (timebase_info.numer as f32)) * 1000000f32;

    let mut time_constraints = thread_time_constraint_policy_data_t {
        period: (TIME_QUANTUM * ms_to_abs_time) as u32,
        computation: (AUDIO_TIME_NEEDED * ms_to_abs_time) as u32,
        constraint: (MAX_TIME_ALLOWED * ms_to_abs_time) as u32,
        preemptible: 0,
    };

    // SAFETY: thread_id is a valid thread id
    // SAFETY: thread_precedence_pthread_time_constraint_policy_data_t is passed as THREAD_TIME_CONSTRAINT_POLICY
    let result = unsafe {
        mach2::thread_policy::thread_policy_set(
            thread_id,
            THREAD_TIME_CONSTRAINT_POLICY,
            &mut time_constraints as *mut _ as *mut _,
            THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        )
    };

    if result != KERN_SUCCESS {
        anyhow::bail!("failed to set thread time constraint policy");
    }

    Ok(())
}

extern "C" fn trampoline(context: *mut c_void) {
    let runnable = unsafe { RunnableVariant::from_raw(NonNull::new_unchecked(context as *mut ())) };
    gpui::run_runnable(runnable);
}

extern "C" fn fire_timer(context: *mut c_void) {
    // SAFETY: `context` was installed by `schedule_apple_timer` via `Arc::into_raw`
    // and remains valid until `finalize_timer` runs after the source is deallocated.
    let slot = unsafe { &*(context as *const TimerSlot) };
    let runnable = slot.lock().take();
    if let Some(runnable) = runnable {
        gpui::run_runnable(runnable);
    }
}

extern "C" fn finalize_timer(context: *mut c_void) {
    // SAFETY: libdispatch invokes the finalizer once when deallocating the source after
    // all event handlers have finished, transferring ownership of the `Arc<TimerSlot>`.
    unsafe {
        drop(Arc::from_raw(context as *const TimerSlot));
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn longest_timer_does_not_fire_at_once() {
        let foreground = gpui::ForegroundExecutor::new(Arc::new(AppleDispatcher::new()));
        let timer = foreground.background_executor().timer(Duration::MAX);
        std::thread::sleep(Duration::from_millis(100));
        assert!(futures::FutureExt::now_or_never(timer).is_none());
    }

    #[test]
    fn dedicated_thread_sets_user_interactive_qos() {
        let foreground = gpui::ForegroundExecutor::new(Arc::new(AppleDispatcher::new()));
        let task = foreground
            .background_executor()
            .spawn_dedicated_with_priority(ThreadPriority::UserInteractive, |_| async {
                let mut qos = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
                let mut relative = 0;
                // SAFETY: Queries the current thread's own QoS class into valid locals.
                let status = unsafe {
                    libc::pthread_get_qos_class_np(libc::pthread_self(), &mut qos, &mut relative)
                };
                assert_eq!(status, 0);
                qos
            });
        let qos = futures::executor::block_on(task);
        assert!(matches!(qos, libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE));
    }

    #[test]
    fn cancellable_apple_timer_fires_once_cancels_without_firing_and_survives_races() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct OnDrop(Option<Box<dyn FnOnce() + Send>>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                if let Some(callback) = self.0.take() {
                    callback();
                }
            }
        }

        let make_runnable = |on_run: Box<dyn FnOnce() + Send>,
                             on_drop: Box<dyn FnOnce() + Send>| {
            let guard = OnDrop(Some(on_drop));
            let (runnable, task) = gpui::scheduler::RunnableBuilder::new()
                .metadata(gpui::RunnableMeta::new_with_callers_location())
                .spawn(
                    move |_| async move {
                        on_run();
                        drop(guard);
                    },
                    |_| {},
                );
            task.detach();
            runnable
        };

        let dispatcher = AppleDispatcher::new();

        // 1. Live timer fires cleanly and completes.
        let (fired_tx, fired_rx) = std::sync::mpsc::channel();
        let cancel_live = dispatcher
            .dispatch_after_cancellable(
                Duration::from_millis(15),
                make_runnable(
                    Box::new(move || {
                        let _ = fired_tx.send(());
                    }),
                    Box::new(|| {}),
                ),
            )
            .expect("AppleDispatcher supports cancellable timers");
        fired_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("live GCD timer must fire");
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
                        make_runnable(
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
            "canceled GCD timers must never fire after cancellation"
        );

        // 3. Saturated delays (Duration::MAX and i64::MAX ns) avoid arming a
        // kernel DispatchSource and drop their runnables immediately when canceled.
        let max_dropped = Arc::new(AtomicUsize::new(0));
        for saturated in [Duration::MAX, Duration::from_nanos(i64::MAX as u64)] {
            let (cancel_max, weak) = schedule_apple_timer(
                saturated,
                make_runnable(
                    Box::new(|| panic!("saturated timer must never fire")),
                    Box::new({
                        let max_dropped = Arc::clone(&max_dropped);
                        move || {
                            max_dropped.fetch_add(1, Ordering::SeqCst);
                        }
                    }),
                ),
            );
            assert!(
                weak.is_none(),
                "saturated timers must not allocate a DispatchSource"
            );
            cancel_max();
        }
        assert_eq!(max_dropped.load(Ordering::SeqCst), 2);

        // 4. Finalizer frees the TimerSlot Arc after cancellation (no leaked context).
        let (cancel_leak_check, weak_slot) = schedule_apple_timer(
            Duration::from_secs(60),
            make_runnable(Box::new(|| {}), Box::new(|| {})),
        );
        let weak_slot = weak_slot.expect("finite timer allocates a DispatchSource");
        assert!(weak_slot.upgrade().is_some());
        cancel_leak_check();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while weak_slot.upgrade().is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            weak_slot.upgrade().is_none(),
            "libdispatch finalizer must release the TimerSlot Arc after cancel"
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
                    make_runnable(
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
}
