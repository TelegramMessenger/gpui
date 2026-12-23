gpui_scheduler: Skip dropped timers when advancing the test clock or checking
for pending work. A cancelled timeout could move the clock past the last
active timer.
