gpui_scheduler: Wake the parked test scheduler for short timers instead of
waiting up to 100 ms per timer and timing out early in a sequence of waits.
