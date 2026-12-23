//! Test support for GPUI.
//!
//! GPUI provides first-class support for testing, which includes a macro to run test that rely on having a context,
//! and a test implementation of the `ForegroundExecutor` and `BackgroundExecutor` which ensure that your tests run
//! deterministically even in the face of arbitrary parallelism.
//!
//! The output of the `gpui::test` macro is understood by other rust test runners, so you can use it with `cargo test`
//! or `cargo-nextest`, or another runner of your choice.
//!
//! To test collaborative interfaces, request a separate context for each participant.
//!
//! ## Example
//!
//! ```
//! use gpui;
//!
//! #[gpui::test]
//! async fn test_example(cx: &TestAppContext) {
//!   assert!(true)
//! }
//!
//! #[gpui::test]
//! async fn test_collaboration_example(cx_a: &TestAppContext, cx_b: &TestAppContext) {
//!   assert!(true)
//! }
//! ```
use crate::{Entity, Subscription, TestAppContext, TestDispatcher, calculate_seeds};
use futures::StreamExt as _;
use proptest::prelude::{Just, Strategy, any};
use std::{
    env, mem,
    panic::{self, RefUnwindSafe, UnwindSafe},
    pin::Pin,
    thread,
};

/// Strategy injected into `#[gpui::property_test]` tests to control the seed
/// given to the scheduler. Doesn't shrink, since all scheduler seeds are
/// equivalent in complexity. If `$SEED` is set, it always uses that value.
///
/// Note: this function is not intended to be used directly. Rather, it is
/// public so that it can be used from the `property_test` macro.
pub fn seed_strategy() -> impl Strategy<Value = u64> {
    match std::env::var("SEED") {
        Ok(val) => Just(val.parse().unwrap()).boxed(),
        Err(_) => any::<u64>().no_shrink().boxed(),
    }
}

/// Applies a fixed RNG seed to a proptest config so that case generation
/// is deterministic. Uses `$SEED` if set, otherwise defaults to `0`.
/// This bridges the GPUI `SEED` env var to proptest's RNG seed, so that
/// a single variable controls both the scheduler seed and case generation.
///
/// Note: this function is not intended to be used directly. Rather, it is
/// public so that it can be used from the `property_test` macro.
pub fn apply_seed_to_proptest_config(
    mut config: proptest::test_runner::Config,
) -> proptest::test_runner::Config {
    let seed = env::var("SEED")
        .ok()
        .and_then(|val| val.parse::<u64>().ok())
        .unwrap_or(0);
    config.rng_seed = proptest::test_runner::RngSeed::Fixed(seed);
    config
}

/// Installs `env_logger` so that a failing test's output includes what it
/// logged. `RUST_LOG` sets the filter; without it only errors are logged. Does
/// nothing if the test process already has a logger.
fn init_logger() {
    env_logger::builder().is_test(true).try_init().ok();
}

fn run_attempt<R>(
    seed: u64,
    test_fn: impl UnwindSafe + FnOnce(TestDispatcher) -> R,
) -> thread::Result<R> {
    panic::catch_unwind(|| {
        let dispatcher = TestDispatcher::new(seed);
        let scheduler = dispatcher.scheduler().clone();
        // Break `TestScheduler <-> Runnable/Timer` cycles when `test_fn` or
        // `end_test` unwinds, without re-draining on normal completion.
        let drain = mem::DropGuard::new(&scheduler, |scheduler| {
            scheduler.drain_tasks();
        });
        let res = test_fn(dispatcher);
        scheduler.end_test();
        mem::DropGuard::dismiss(drain);
        res
    })
}

/// Similar to [`run_test`], but only runs the callback once, allowing
/// [`FnOnce`] callbacks. This is intended for use with the
/// `gpui::property_test` macro and generally should not be used directly.
///
/// Doesn't support many features of [`run_test`], since these are provided by
/// proptest.
pub fn run_test_once<R>(
    seed: u64,
    test_fn: Box<dyn UnwindSafe + FnOnce(TestDispatcher) -> R>,
) -> R {
    init_logger();
    match run_attempt(seed, test_fn) {
        Ok(r) => r,
        Err(e) => panic::resume_unwind(e),
    }
}

/// Run the given test function with the configured parameters.
/// This is intended for use with the `gpui::test` macro
/// and generally should not be used directly.
pub fn run_test(
    num_iterations: usize,
    explicit_seeds: &[u64],
    max_retries: usize,
    test_fn: &mut (dyn RefUnwindSafe + Fn(TestDispatcher, u64)),
    on_fail_fn: Option<fn()>,
) {
    init_logger();
    let (seeds, is_multiple_runs) = calculate_seeds(num_iterations as u64, explicit_seeds);

    for seed in seeds {
        let mut attempt = 0;
        loop {
            if is_multiple_runs {
                eprintln!("seed = {seed}");
            }
            let result = run_attempt(seed, |dispatcher| test_fn(dispatcher, seed));

            match result {
                Ok(_) => break,
                Err(error) => {
                    if attempt < max_retries {
                        println!("attempt {} failed, retrying", attempt);
                        attempt += 1;
                        // The panic payload might itself trigger an unwind on drop:
                        // https://doc.rust-lang.org/std/panic/fn.catch_unwind.html#notes
                        std::mem::forget(error);
                    } else {
                        if is_multiple_runs {
                            eprintln!("failing seed: {seed}");
                            eprintln!(
                                "You can rerun from this seed by setting the environmental variable SEED to {seed}"
                            );
                        }
                        if let Some(on_fail_fn) = on_fail_fn {
                            on_fail_fn()
                        }
                        panic::resume_unwind(error);
                    }
                }
            }
        }
    }
}

/// A stream that unsubscribes from its entity when dropped.
pub struct Observation<T> {
    rx: Pin<Box<async_channel::Receiver<T>>>,
    _subscription: Subscription,
}

impl<T> Observation<T> {
    pub(crate) fn new(rx: async_channel::Receiver<T>, subscription: Subscription) -> Self {
        Self {
            rx: Box::pin(rx),
            _subscription: subscription,
        }
    }
}

impl<T: 'static> futures::Stream for Observation<T> {
    type Item = T;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx.poll_next_unpin(cx)
    }
}

impl<T: 'static> futures::stream::FusedStream for Observation<T> {
    fn is_terminated(&self) -> bool {
        self.rx.is_terminated()
    }
}

/// Observes entity notifications until the entity is released or the stream is dropped.
pub fn observe<T: 'static>(entity: &Entity<T>, cx: &mut TestAppContext) -> Observation<()> {
    let (tx, rx) = async_channel::unbounded();
    let subscription = cx.update(|cx| {
        cx.observe(entity, move |_, _| {
            let _ = tx.try_send(());
        })
    });
    Observation::new(rx, subscription)
}

#[cfg(test)]
mod tests {
    use super::{run_test, run_test_once};
    use crate::{AppContext as _, TestAppContext, TestDispatcher};
    use gpui_scheduler::TestScheduler;
    use std::{
        mem::DropGuard,
        panic::{self, AssertUnwindSafe},
        sync::{
            Arc, Mutex, Weak,
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        },
        time::Duration,
    };

    #[test]
    fn run_test_drains_tasks_before_retry() {
        let attempts = AtomicUsize::new(0);
        let failed_seed = AtomicU64::new(0);
        let dropped = Arc::new(AtomicBool::new(false));
        let prev = AssertUnwindSafe(Mutex::new(None::<Weak<TestScheduler>>));

        let mut test_fn = |dispatcher: TestDispatcher, seed| {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                failed_seed.store(seed, Ordering::SeqCst);
                let cx = TestAppContext::build(dispatcher.clone(), Some("retry_drain"));
                *prev.0.lock().unwrap() = Some(Arc::downgrade(dispatcher.scheduler()));
                let guard = DropGuard::new(dropped.clone(), |f| f.store(true, Ordering::SeqCst));
                cx.spawn(async move |cx| {
                    let _guard = guard;
                    cx.background_executor()
                        .timer(Duration::from_secs(60))
                        .await;
                })
                .detach();
                cx.run_until_parked();
                panic!("attempt 0 failed");
            }
            if attempt == 1 {
                assert_eq!(seed, failed_seed.load(Ordering::SeqCst));
                assert!(dropped.load(Ordering::SeqCst));
                assert!(prev.0.lock().unwrap().as_ref().unwrap().upgrade().is_none());
            }
        };

        run_test(1, &[], 1, &mut test_fn, None);
        assert!(attempts.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn run_test_once_drains_only_on_panic_and_preserves_failure() {
        let scheduler = run_test_once(
            0,
            Box::new(|dispatcher| {
                dispatcher.foreground_executor().spawn(async {}).detach();
                dispatcher.scheduler().clone()
            }),
        );
        assert!(scheduler.has_pending_tasks());
        scheduler.drain_tasks();

        let dropped = Arc::new(AtomicBool::new(false));
        let prev = Arc::new(AssertUnwindSafe(Mutex::new(None)));
        let (dropped_clone, prev_clone) = (dropped.clone(), prev.clone());
        let err = panic::catch_unwind(AssertUnwindSafe(move || {
            run_test_once(
                0,
                Box::new(move |dispatcher| {
                    let mut cx = TestAppContext::build(dispatcher.clone(), Some("panic_drain"));
                    *prev_clone.0.lock().unwrap() = Some(Arc::downgrade(dispatcher.scheduler()));
                    let held = (cx.clone(), cx.new(|_| ()));
                    let guard = DropGuard::new(dropped_clone, |f| f.store(true, Ordering::SeqCst));
                    cx.spawn(async move |_cx| {
                        let _guard = guard;
                        futures::future::pending::<()>().await;
                        drop(held);
                    })
                    .detach();
                    panic!("original failure");
                }),
            );
        }))
        .expect_err("panic should propagate");

        assert_eq!(
            err.downcast_ref::<&str>().copied(),
            Some("original failure")
        );
        assert!(dropped.load(Ordering::SeqCst));
        assert!(prev.0.lock().unwrap().as_ref().unwrap().upgrade().is_none());
    }
}
