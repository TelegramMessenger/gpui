gpui: Drain pending scheduler tasks when `HeadlessAppContext` drops so they release entity handles before leak detection and do not leak the test scheduler.
