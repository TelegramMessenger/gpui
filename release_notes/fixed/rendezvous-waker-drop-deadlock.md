gpui_scheduler: Drop the previous waker outside the rendezvous mutex when
re-polling, detaching, or dropping a pending dedicated-thread `Task`, avoiding
a self-deadlock if dropping that waker also drops the paired handoff sender.
