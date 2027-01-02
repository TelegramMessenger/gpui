//! Ways for a task to let others run before it is done.

use crate::LocalExecutor;
use futures::{FutureExt as _, Stream, StreamExt as _, stream::FusedStream};
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

/// Yields once: the task goes to the back of its queue, behind everything that
/// is already waiting for a turn.
///
/// On a session that an event loop drives, the task's next turn also waits until
/// that loop has had a pass, so that input and frames get a chance, or until
/// something else wakes the task. That makes a yield cost more than an `await`
/// that waits for another task. In a loop that
/// runs for long, [`LocalExecutor::yield_if_needed`] does the same but less often.
///
/// ```
/// use gpui_scheduler::{LocalExecutor, yield_now};
///
/// async fn after_queued_tasks(executor: LocalExecutor) {
///     executor.spawn(async { println!("first") }).detach();
///     yield_now().await;
///     println!("second");
/// }
/// ```
pub fn yield_now() -> impl Future<Output = ()> + Send + Sync + use<> {
    Yield::times(1)
}

/// Yields the given number of times.
pub(crate) struct Yield(u32);

impl Yield {
    pub(crate) fn times(count: u32) -> Self {
        Self(count)
    }
}

impl Future for Yield {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        if self.0 == 0 {
            Poll::Ready(())
        } else {
            self.0 -= 1;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

/// Yields if the current poll has gone on for at least `budget`, and at random on
/// a `TestScheduler`.
///
/// It can be polled again after it is ready, to check again.
pub(crate) struct YieldWhenDue {
    executor: LocalExecutor,
    budget: Duration,
    /// What the last check decided, until that is done.
    yielding: Option<Yield>,
}

impl YieldWhenDue {
    pub(crate) fn new(executor: LocalExecutor, budget: Duration) -> Self {
        Self {
            executor,
            budget,
            yielding: None,
        }
    }

    fn check(&self, elapsed: Option<Duration>) -> Yield {
        let Some(elapsed) = elapsed else {
            return Yield::times(0);
        };
        let due = u32::from(elapsed >= self.budget);
        cfg_select! {
            any(test, feature = "test-support") => {
                let scheduler = self.executor.session().scheduler().as_test();
                let random = scheduler.map_or(0, |scheduler| scheduler.unneeded_yields());
                Yield::times(due.max(random))
            }
            _ => Yield::times(due),
        }
    }
}

impl Future for YieldWhenDue {
    type Output = ();

    /// Always ready after yielding, without checking again, so that its user makes
    /// progress even if something else in the same task uses up every poll.
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // Starts the time of a new poll, even if this is ready regardless of it.
        let elapsed = self.executor.session().poll_time();
        let mut yielding = match self.yielding.take() {
            Some(yielding) => yielding,
            None => self.check(elapsed),
        };
        let poll = yielding.poll_unpin(cx);
        if poll.is_pending() {
            self.yielding = Some(yielding);
        }
        poll
    }
}

/// A stream that yields before an item if the current poll has gone on for too
/// long. Returned by [`LocalExecutor::cooperative`].
#[must_use = "streams do nothing unless polled"]
pub struct Cooperative<S> {
    stream: S,
    due: YieldWhenDue,
}

impl<S> Cooperative<S> {
    pub(crate) fn new(stream: S, due: YieldWhenDue) -> Self {
        Self { stream, due }
    }
}

impl<S: Stream + Unpin> Stream for Cooperative<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        ready!(self.due.poll_unpin(cx));
        self.stream.poll_next_unpin(cx)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.stream.size_hint()
    }
}

impl<S: FusedStream + Unpin> FusedStream for Cooperative<S> {
    fn is_terminated(&self) -> bool {
        self.stream.is_terminated()
    }
}
