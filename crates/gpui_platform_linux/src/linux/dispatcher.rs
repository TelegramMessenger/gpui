use calloop::{EventLoop, PostAction};
use gpui_util::ResultExt;
use parking_lot::Mutex;

use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    mem::MaybeUninit,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use gpui::{
    PlatformDispatcher, Priority, PriorityQueueReceiver, PriorityQueueSender, RunnableVariant,
    ThreadPriority, profiler,
};

#[derive(Default)]
struct TimerQueue {
    pending: BinaryHeap<TimerAfter>,
    sequence: u64,
    closed: bool,
}

struct TimerAfter {
    // Overflowed deadlines stay pending behind every finite deadline.
    deadline: Option<Reverse<Instant>>,
    sequence: u64,
    runnable: RunnableVariant,
}

impl PartialEq for TimerAfter {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for TimerAfter {}

impl PartialOrd for TimerAfter {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TimerAfter {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.deadline
            .cmp(&other.deadline)
            .then_with(|| other.sequence.cmp(&self.sequence))
    }
}

fn run_timers(timers: &Mutex<TimerQueue>, source: calloop::ping::PingSource) {
    // Disconnect senders even if a runnable unwinds the timer thread.
    let _disconnect = gpui_util::defer(|| {
        let mut queue = timers.lock();
        queue.closed = true;
        let pending = std::mem::take(&mut queue.pending);
        drop(queue);
        drop(pending);
    });
    let mut event_loop = EventLoop::try_new().expect("Failed to initialize timer loop!");
    event_loop
        .handle()
        .insert_source(source, |(), _, _| {})
        .expect("Failed to register timer wakeup");

    loop {
        let mut queue = timers.lock();
        if queue.closed {
            break;
        }
        let timeout = queue
            .pending
            .peek()
            .and_then(|first| first.deadline)
            .map(|Reverse(deadline)| deadline.saturating_duration_since(Instant::now()));
        if timeout == Some(Duration::ZERO) {
            let runnable = queue.pending.pop().unwrap().runnable;
            drop(queue);
            let location = runnable.metadata().location;
            let spawned = runnable.metadata().spawned;
            profiler::update_running_task(spawned, location);
            runnable.run();
            profiler::save_task_timing();
            continue;
        }
        drop(queue);
        // A ping between unlocking and dispatch stays readable until dispatch consumes it.
        if event_loop.dispatch(timeout, &mut ()).log_err().is_none() {
            break;
        }
    }
}

pub(crate) struct LinuxDispatcher {
    main_sender: PriorityQueueCalloopSender<RunnableVariant>,
    timers: Arc<Mutex<TimerQueue>>,
    timer_ping: calloop::ping::Ping,
    background_sender: PriorityQueueSender<RunnableVariant>,
    _background_threads: Vec<thread::JoinHandle<()>>,
    main_thread_id: thread::ThreadId,
}

const MIN_THREADS: usize = 2;

impl LinuxDispatcher {
    pub(crate) fn new(main_sender: PriorityQueueCalloopSender<RunnableVariant>) -> Self {
        let (background_sender, background_receiver) = PriorityQueueReceiver::new();
        let thread_count =
            std::thread::available_parallelism().map_or(MIN_THREADS, |i| i.get().max(MIN_THREADS));

        let mut background_threads = (0..thread_count)
            .map(|i| {
                let receiver: PriorityQueueReceiver<RunnableVariant> = background_receiver.clone();
                std::thread::Builder::new()
                    .name(format!("Worker-{i}"))
                    .spawn(move || {
                        for runnable in receiver.iter() {
                            let location = runnable.metadata().location;
                            let spawned = runnable.metadata().spawned;
                            profiler::update_running_task(spawned, location);
                            runnable.run();
                            profiler::save_task_timing();
                        }
                    })
                    .unwrap()
            })
            .collect::<Vec<_>>();

        let timers = Arc::new(Mutex::new(TimerQueue::default()));
        let thread_timers = timers.clone();
        let (timer_ping, source) = calloop::ping::make_ping().expect("Failed to create timer ping");
        let timer_thread = thread::Builder::new()
            .name("Timer".to_owned())
            .spawn(move || run_timers(&thread_timers, source))
            .unwrap();

        background_threads.push(timer_thread);

        Self {
            main_sender,
            timers,
            timer_ping,
            background_sender,
            _background_threads: background_threads,
            main_thread_id: thread::current().id(),
        }
    }

    fn schedule_timer(&self, deadline: Option<Instant>, runnable: RunnableVariant) {
        let mut queue = self.timers.lock();
        if queue.closed {
            // Canceling the runnable would panic an awaiter during shutdown.
            std::mem::forget(runnable);
            return;
        }

        let deadline = deadline.map(Reverse);
        let wake = deadline > queue.pending.peek().and_then(|first| first.deadline);
        let sequence = queue.sequence;
        queue.sequence += 1;
        queue.pending.push(TimerAfter {
            deadline,
            sequence,
            runnable,
        });
        drop(queue);
        if wake {
            self.timer_ping.ping();
        }
    }
}

impl Drop for LinuxDispatcher {
    fn drop(&mut self) {
        // Dropping the sole timer_ping after this wakes the loop on close.
        self.timers.lock().closed = true;
    }
}

impl PlatformDispatcher for LinuxDispatcher {
    fn is_main_thread(&self) -> bool {
        thread::current().id() == self.main_thread_id
    }

    fn dispatch(&self, runnable: RunnableVariant, priority: Priority) {
        self.background_sender
            .send(priority, runnable)
            .unwrap_or_else(|_| panic!("blocking sender returned without value"));
    }

    fn dispatch_on_main_thread(&self, runnable: RunnableVariant, priority: Priority) {
        self.main_sender
            .send(priority, runnable)
            .unwrap_or_else(|runnable| {
                // NOTE: Runnable may wrap a Future that is !Send.
                //
                // This is usually safe because we only poll it on the main thread.
                // However if the send fails, we know that:
                // 1. main_receiver has been dropped (which implies the app is shutting down)
                // 2. we are on a background thread.
                // It is not safe to drop something !Send on the wrong thread, and
                // the app will exit soon anyway, so we must forget the runnable.
                std::mem::forget(runnable);
            });
    }

    fn dispatch_after(&self, duration: Duration, runnable: RunnableVariant) {
        self.schedule_timer(Instant::now().checked_add(duration), runnable);
    }

    fn spawn_dedicated_thread(
        &self,
        name: String,
        priority: ThreadPriority,
        body: Box<dyn FnOnce() + Send>,
    ) -> anyhow::Result<()> {
        thread::Builder::new().name(name).spawn(move || {
            match priority {
                ThreadPriority::Normal
                | ThreadPriority::UserInteractive
                | ThreadPriority::Utility => {}
                ThreadPriority::High => set_high_thread_priority(),
            }
            body();
        })?;
        Ok(())
    }
}

fn set_high_thread_priority() {
    // SAFETY: All sched_param members are valid when initialized to zero.
    let mut param = unsafe { MaybeUninit::<libc::sched_param>::zeroed().assume_init() };
    param.sched_priority = 65;
    // SAFETY: The current thread is live and param is initialized for SCHED_FIFO.
    let result =
        unsafe { libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param) };
    if result != 0 {
        log::warn!(
            "failed to set realtime thread priority: {}",
            std::io::Error::from_raw_os_error(result)
        );
    }
}

struct PingOnDrop(calloop::ping::Ping);

impl Drop for PingOnDrop {
    fn drop(&mut self) {
        self.0.ping();
    }
}

pub(crate) struct PriorityQueueCalloopSender<T> {
    sender: PriorityQueueSender<T>,
    wake_posted: Arc<AtomicBool>,
    // Dropped after `sender` so the receiver observes disconnection after the final ping.
    ping: PingOnDrop,
}

impl<T> PriorityQueueCalloopSender<T> {
    fn new(
        tx: PriorityQueueSender<T>,
        wake_posted: Arc<AtomicBool>,
        ping: calloop::ping::Ping,
    ) -> Self {
        Self {
            sender: tx,
            wake_posted,
            ping: PingOnDrop(ping),
        }
    }

    fn send(&self, priority: Priority, item: T) -> Result<(), gpui::queue::SendError<T>> {
        let res = self.sender.send(priority, item);
        if res.is_ok()
            && !self.wake_posted.load(Ordering::Acquire)
            && !self.wake_posted.swap(true, Ordering::AcqRel)
        {
            self.ping.0.ping();
        }
        res
    }
}

pub(crate) struct PriorityQueueCalloopReceiver<T> {
    receiver: PriorityQueueReceiver<T>,
    wake_posted: Arc<AtomicBool>,
    ping: calloop::ping::Ping,
    source: calloop::ping::PingSource,
}

impl<T> PriorityQueueCalloopReceiver<T> {
    pub(crate) fn new() -> (PriorityQueueCalloopSender<T>, Self) {
        let (ping, source) = calloop::ping::make_ping().expect("Failed to create a Ping.");
        let (tx, rx) = PriorityQueueReceiver::new();
        let wake_posted = Arc::new(AtomicBool::new(false));

        (
            PriorityQueueCalloopSender::new(tx, Arc::clone(&wake_posted), ping.clone()),
            Self {
                receiver: rx,
                wake_posted,
                ping,
                source,
            },
        )
    }
}

use calloop::channel::Event;

#[derive(Debug)]
pub(crate) struct ChannelError(calloop::ping::PingError);

impl std::fmt::Display for ChannelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for ChannelError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl<T> calloop::EventSource for PriorityQueueCalloopReceiver<T> {
    type Event = Event<T>;
    type Metadata = ();
    type Ret = ();
    type Error = ChannelError;

    fn process_events<F>(
        &mut self,
        readiness: calloop::Readiness,
        token: calloop::Token,
        mut callback: F,
    ) -> Result<calloop::PostAction, Self::Error>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        let mut disconnected = false;

        let action = self
            .source
            .process_events(readiness, token, |(), &mut ()| {
                // `self.source` drains the underlying ping fd before invoking this closure.
                // If `callback` unwinds before the loop clears `wake_posted`, re-arm the ping
                // so the next dispatch delivers any remaining items or `Event::Closed` and
                // clears `wake_posted` once the queue is empty.
                let rearm_on_unwind = gpui_util::defer(|| {
                    self.wake_posted.store(true, Ordering::Release);
                    self.ping.ping();
                });

                loop {
                    loop {
                        match self.receiver.try_pop() {
                            Ok(Some(runnable)) => callback(Event::Msg(runnable), &mut ()),
                            Ok(None) => break,
                            Err(_) => {
                                disconnected = true;
                                break;
                            }
                        }
                    }

                    if disconnected {
                        break;
                    }

                    self.wake_posted.store(false, Ordering::Release);

                    match self.receiver.try_pop() {
                        Ok(Some(runnable)) => {
                            self.wake_posted.store(true, Ordering::Release);
                            callback(Event::Msg(runnable), &mut ());
                        }
                        Ok(None) => break,
                        Err(_) => {
                            disconnected = true;
                            break;
                        }
                    }
                }

                rearm_on_unwind.abort();
                if disconnected {
                    callback(Event::Closed, &mut ());
                }
            })
            .map_err(ChannelError)?;

        if disconnected {
            Ok(PostAction::Remove)
        } else {
            Ok(action)
        }
    }

    fn register(
        &mut self,
        poll: &mut calloop::Poll,
        token_factory: &mut calloop::TokenFactory,
    ) -> calloop::Result<()> {
        self.source.register(poll, token_factory)
    }

    fn reregister(
        &mut self,
        poll: &mut calloop::Poll,
        token_factory: &mut calloop::TokenFactory,
    ) -> calloop::Result<()> {
        self.source.reregister(poll, token_factory)
    }

    fn unregister(&mut self, poll: &mut calloop::Poll) -> calloop::Result<()> {
        self.source.unregister(poll)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicUsize, mpsc};

    #[test]
    fn timers_wake_in_deadline_order_and_stop_on_drop() {
        struct Capture(mpsc::Sender<RunnableVariant>);

        impl PlatformDispatcher for Capture {
            fn is_main_thread(&self) -> bool {
                true
            }
            fn dispatch(&self, runnable: RunnableVariant, _: Priority) {
                self.0.send(runnable).unwrap();
            }
            fn dispatch_on_main_thread(&self, _: RunnableVariant, _: Priority) {
                unreachable!()
            }
            fn dispatch_after(&self, _: Duration, _: RunnableVariant) {
                unreachable!()
            }
            fn spawn_dedicated_thread(
                &self,
                _: String,
                _: ThreadPriority,
                _: Box<dyn FnOnce() + Send>,
            ) -> anyhow::Result<()> {
                unreachable!()
            }
        }

        let (capture, tasks) = mpsc::channel();
        let executor =
            gpui::ForegroundExecutor::new(Arc::new(Capture(capture))).background_executor();
        let (tx, rx) = mpsc::channel();
        let task = |id| {
            let tx = tx.clone();
            executor.spawn(async move { tx.send(id).unwrap() }).detach();
            tasks.recv().unwrap()
        };
        let (sender, _receiver) = PriorityQueueCalloopReceiver::new();
        let mut dispatcher = LinuxDispatcher::new(sender);
        dispatcher.dispatch_after(Duration::from_secs(60), task(4));
        dispatcher.dispatch_after(Duration::MAX, task(5));
        dispatcher.dispatch_after(Duration::ZERO, task(0));
        let timeout = Duration::from_secs(5);
        assert_eq!(rx.recv_timeout(timeout).unwrap(), 0);
        thread::sleep(Duration::from_millis(10));

        let due = Instant::now() + Duration::from_millis(50);
        dispatcher.schedule_timer(Some(due), task(2));
        dispatcher.schedule_timer(Some(due), task(3));
        dispatcher.dispatch_after(Duration::ZERO, task(1));
        for id in 1..=3 {
            assert_eq!(rx.recv_timeout(timeout).unwrap(), id);
        }

        let timer = dispatcher._background_threads.pop().unwrap();
        drop(dispatcher);
        drop(tx);
        assert_eq!(
            rx.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        timer.join().unwrap();
    }

    struct CountingSource<S> {
        inner: S,
        process_calls: Arc<AtomicUsize>,
    }

    impl<S: calloop::EventSource> calloop::EventSource for CountingSource<S> {
        type Event = S::Event;
        type Metadata = S::Metadata;
        type Ret = S::Ret;
        type Error = S::Error;

        fn process_events<F>(
            &mut self,
            readiness: calloop::Readiness,
            token: calloop::Token,
            callback: F,
        ) -> Result<PostAction, Self::Error>
        where
            F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
        {
            self.process_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.process_events(readiness, token, callback)
        }

        fn register(
            &mut self,
            poll: &mut calloop::Poll,
            token_factory: &mut calloop::TokenFactory,
        ) -> calloop::Result<()> {
            self.inner.register(poll, token_factory)
        }

        fn reregister(
            &mut self,
            poll: &mut calloop::Poll,
            token_factory: &mut calloop::TokenFactory,
        ) -> calloop::Result<()> {
            self.inner.reregister(poll, token_factory)
        }

        fn unregister(&mut self, poll: &mut calloop::Poll) -> calloop::Result<()> {
            self.inner.unregister(poll)
        }
    }

    #[test]
    fn calloop_works() {
        let mut event_loop = calloop::EventLoop::try_new().unwrap();
        let handle = event_loop.handle();

        let (tx, rx) = PriorityQueueCalloopReceiver::new();

        struct Data {
            got_msg: bool,
            got_closed: bool,
        }

        let mut data = Data {
            got_msg: false,
            got_closed: false,
        };

        let _channel_token = handle
            .insert_source(rx, move |evt, &mut (), data: &mut Data| match evt {
                Event::Msg(()) => {
                    data.got_msg = true;
                }

                Event::Closed => {
                    data.got_closed = true;
                }
            })
            .unwrap();

        // nothing is sent, nothing is received
        event_loop
            .dispatch(Some(::std::time::Duration::ZERO), &mut data)
            .unwrap();

        assert!(!data.got_msg);
        assert!(!data.got_closed);
        // a message is send

        tx.send(Priority::Medium, ()).unwrap();
        event_loop
            .dispatch(Some(::std::time::Duration::ZERO), &mut data)
            .unwrap();

        assert!(data.got_msg);
        assert!(!data.got_closed);

        // the sender is dropped
        drop(tx);
        event_loop
            .dispatch(Some(::std::time::Duration::ZERO), &mut data)
            .unwrap();

        assert!(data.got_msg);
        assert!(data.got_closed);
    }

    #[test]
    fn calloop_drains_burst_with_per_priority_fifo_and_no_spurious_rewake() {
        let mut event_loop = calloop::EventLoop::try_new().unwrap();
        let (tx, rx) = PriorityQueueCalloopReceiver::<(usize, usize)>::new();
        let process_calls = Arc::new(AtomicUsize::new(0));
        let source = CountingSource {
            inner: rx,
            process_calls: Arc::clone(&process_calls),
        };

        struct State {
            per_priority: [Vec<usize>; 3],
            total: usize,
            closed: bool,
        }

        event_loop
            .handle()
            .insert_source(source, |evt, &mut (), state: &mut State| match evt {
                Event::Msg((bucket, seq)) => {
                    state.per_priority[bucket].push(seq);
                    state.total += 1;
                }
                Event::Closed => state.closed = true,
            })
            .unwrap();

        let mut state = State {
            per_priority: [Vec::new(), Vec::new(), Vec::new()],
            total: 0,
            closed: false,
        };
        let mut next_seq = [0usize; 3];
        for i in 0..64 {
            let (bucket, priority) = match i % 3 {
                0 => (0, Priority::High),
                1 => (1, Priority::Medium),
                _ => (2, Priority::Low),
            };
            let seq = next_seq[bucket];
            next_seq[bucket] += 1;
            tx.send(priority, (bucket, seq)).unwrap();
        }

        event_loop
            .dispatch(Some(Duration::ZERO), &mut state)
            .unwrap();
        assert_eq!(state.total, 64);
        assert!(!state.closed);
        assert_eq!(process_calls.load(Ordering::Relaxed), 1);

        // A follow-up dispatch with no new sends must not wake the source again.
        event_loop
            .dispatch(Some(Duration::ZERO), &mut state)
            .unwrap();
        assert_eq!(process_calls.load(Ordering::Relaxed), 1);

        // Sending again after idle arms a fresh wake and preserves per-priority FIFO.
        for (bucket, priority) in [
            (0, Priority::High),
            (1, Priority::Medium),
            (2, Priority::Low),
        ] {
            let seq = next_seq[bucket];
            next_seq[bucket] += 1;
            tx.send(priority, (bucket, seq)).unwrap();
        }
        event_loop
            .dispatch(Some(Duration::ZERO), &mut state)
            .unwrap();
        assert_eq!(state.total, 67);
        assert_eq!(process_calls.load(Ordering::Relaxed), 2);

        event_loop
            .dispatch(Some(Duration::ZERO), &mut state)
            .unwrap();
        assert_eq!(process_calls.load(Ordering::Relaxed), 2);

        for bucket in 0..3 {
            let expected: Vec<usize> = (0..next_seq[bucket]).collect();
            assert_eq!(state.per_priority[bucket], expected);
        }

        drop(tx);
        event_loop
            .dispatch(Some(Duration::ZERO), &mut state)
            .unwrap();
        assert!(state.closed);
    }

    #[test]
    fn calloop_delivers_concurrent_sends_without_lost_wakeups() {
        const THREADS: usize = 4;
        const PER_THREAD: usize = 500;
        const TOTAL: usize = THREADS * PER_THREAD;

        let mut event_loop = calloop::EventLoop::try_new().unwrap();
        let (tx, rx) = PriorityQueueCalloopReceiver::<(usize, usize, usize, usize)>::new();
        let tx = Arc::new(tx);

        struct State {
            count: usize,
            sum: usize,
            next_seq: [[usize; 3]; THREADS],
            closed: bool,
        }

        let mut state = State {
            count: 0,
            sum: 0,
            next_seq: [[0; 3]; THREADS],
            closed: false,
        };
        event_loop
            .handle()
            .insert_source(rx, |evt, &mut (), state: &mut State| match evt {
                Event::Msg((tid, bucket, seq, val)) => {
                    assert_eq!(seq, state.next_seq[tid][bucket]);
                    state.next_seq[tid][bucket] += 1;
                    state.count += 1;
                    state.sum += val;
                }
                Event::Closed => state.closed = true,
            })
            .unwrap();

        let workers = (0..THREADS)
            .map(|tid| {
                let tx = Arc::clone(&tx);
                thread::spawn(move || {
                    let mut next_seq = [0usize; 3];
                    for i in 0..PER_THREAD {
                        let val = tid * PER_THREAD + i;
                        let (bucket, priority) = match i % 3 {
                            0 => (0, Priority::High),
                            1 => (1, Priority::Medium),
                            _ => (2, Priority::Low),
                        };
                        let seq = next_seq[bucket];
                        next_seq[bucket] += 1;
                        tx.send(priority, (tid, bucket, seq, val)).unwrap();
                    }
                })
            })
            .collect::<Vec<_>>();

        // Keep `tx` alive until all messages arrive so `Drop::drop` cannot mask a lost wakeup.
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.count < TOTAL && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            event_loop
                .dispatch(Some(remaining.min(Duration::from_secs(2))), &mut state)
                .unwrap();
        }
        for worker in workers {
            worker.join().unwrap();
        }

        assert_eq!(
            state.count, TOTAL,
            "all messages must be delivered before sender drop"
        );
        assert_eq!(state.sum, TOTAL * (TOTAL - 1) / 2);
        assert!(!state.closed);

        drop(tx);
        event_loop
            .dispatch(Some(Duration::from_millis(100)), &mut state)
            .unwrap();
        assert!(
            state.closed,
            "receiver must observe closure after all senders drop"
        );
    }

    #[test]
    fn calloop_recovers_remaining_and_new_messages_after_callback_unwind() {
        let mut event_loop = calloop::EventLoop::try_new().unwrap();
        let (tx, rx) = PriorityQueueCalloopReceiver::<usize>::new();
        let process_calls = Arc::new(AtomicUsize::new(0));
        let source = CountingSource {
            inner: rx,
            process_calls: Arc::clone(&process_calls),
        };

        struct State {
            received: Vec<usize>,
            closed: bool,
        }

        let mut state = State {
            received: Vec::new(),
            closed: false,
        };

        event_loop
            .handle()
            .insert_source(source, |evt, &mut (), state: &mut State| match evt {
                Event::Msg(1) => panic!("simulated callback unwind"),
                Event::Msg(id) => state.received.push(id),
                Event::Closed => state.closed = true,
            })
            .unwrap();

        tx.send(Priority::Medium, 1).unwrap();
        tx.send(Priority::Medium, 2).unwrap();

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            event_loop.dispatch(Some(Duration::from_millis(50)), &mut state)
        }));
        assert!(result.is_err());
        assert!(state.received.is_empty());

        tx.send(Priority::Medium, 3).unwrap();
        event_loop
            .dispatch(Some(Duration::from_millis(50)), &mut state)
            .unwrap();
        assert_eq!(state.received, [2, 3]);
        assert!(!state.closed);

        let calls_after_drain = process_calls.load(Ordering::Relaxed);
        event_loop
            .dispatch(Some(Duration::ZERO), &mut state)
            .unwrap();
        assert_eq!(process_calls.load(Ordering::Relaxed), calls_after_drain);

        drop(tx);
        event_loop
            .dispatch(Some(Duration::from_millis(50)), &mut state)
            .unwrap();
        assert!(state.closed);
    }

    #[test]
    fn calloop_recovers_after_unwind_on_last_message_and_disconnect() {
        let mut event_loop = calloop::EventLoop::try_new().unwrap();
        let (tx, rx) = PriorityQueueCalloopReceiver::<usize>::new();
        let process_calls = Arc::new(AtomicUsize::new(0));
        let source = CountingSource {
            inner: rx,
            process_calls: Arc::clone(&process_calls),
        };

        struct State {
            received: Vec<usize>,
            closed: bool,
        }

        let mut state = State {
            received: Vec::new(),
            closed: false,
        };

        event_loop
            .handle()
            .insert_source(source, |evt, &mut (), state: &mut State| match evt {
                Event::Msg(0) => panic!("simulated callback unwind on last message"),
                Event::Msg(id) => state.received.push(id),
                Event::Closed => state.closed = true,
            })
            .unwrap();

        // Unwind on the sole queued message, then send a new message immediately.
        tx.send(Priority::Medium, 0).unwrap();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                event_loop.dispatch(Some(Duration::from_millis(50)), &mut state)
            }))
            .is_err()
        );
        tx.send(Priority::Medium, 1).unwrap();
        event_loop
            .dispatch(Some(Duration::from_millis(50)), &mut state)
            .unwrap();
        assert_eq!(state.received, [1]);

        let calls_after_first = process_calls.load(Ordering::Relaxed);
        event_loop
            .dispatch(Some(Duration::ZERO), &mut state)
            .unwrap();
        assert_eq!(process_calls.load(Ordering::Relaxed), calls_after_first);

        // Unwind on the sole queued message, let an idle dispatch clear wake_posted,
        // confirm no further spurious wakes, then send another message.
        tx.send(Priority::Medium, 0).unwrap();
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                event_loop.dispatch(Some(Duration::from_millis(50)), &mut state)
            }))
            .is_err()
        );
        event_loop
            .dispatch(Some(Duration::ZERO), &mut state)
            .unwrap();
        let calls_after_cleanup = process_calls.load(Ordering::Relaxed);
        event_loop
            .dispatch(Some(Duration::ZERO), &mut state)
            .unwrap();
        assert_eq!(process_calls.load(Ordering::Relaxed), calls_after_cleanup);

        tx.send(Priority::Medium, 2).unwrap();
        event_loop
            .dispatch(Some(Duration::from_millis(50)), &mut state)
            .unwrap();
        assert_eq!(state.received, [1, 2]);

        // Unwind on the sole queued message when the sender has already been dropped.
        tx.send(Priority::Medium, 0).unwrap();
        drop(tx);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                event_loop.dispatch(Some(Duration::from_millis(50)), &mut state)
            }))
            .is_err()
        );
        assert!(!state.closed);
        event_loop
            .dispatch(Some(Duration::from_millis(50)), &mut state)
            .unwrap();
        assert!(state.closed);

        let calls_after_close = process_calls.load(Ordering::Relaxed);
        event_loop
            .dispatch(Some(Duration::ZERO), &mut state)
            .unwrap();
        assert_eq!(process_calls.load(Ordering::Relaxed), calls_after_close);

        // Unwind in Event::Closed itself must not re-arm or fire Event::Closed again.
        let mut close_loop = calloop::EventLoop::try_new().unwrap();
        let (close_tx, close_rx) = PriorityQueueCalloopReceiver::<usize>::new();
        let mut closed_calls = 0usize;
        close_loop
            .handle()
            .insert_source(close_rx, |evt, &mut (), closed_calls: &mut usize| {
                if matches!(evt, Event::Closed) {
                    *closed_calls += 1;
                    panic!("simulated unwind on Event::Closed");
                }
            })
            .unwrap();
        drop(close_tx);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                close_loop.dispatch(Some(Duration::from_millis(50)), &mut closed_calls)
            }))
            .is_err()
        );
        assert_eq!(closed_calls, 1);
        close_loop
            .dispatch(Some(Duration::ZERO), &mut closed_calls)
            .unwrap();
        assert_eq!(closed_calls, 1);
    }
}
