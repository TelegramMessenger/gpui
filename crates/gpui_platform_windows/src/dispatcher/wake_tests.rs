use super::*;
use windows::Win32::UI::WindowsAndMessaging::HWND_MESSAGE;

#[test]
fn failed_foreground_post_allows_another_wake() {
    let queue = ForegroundQueue::new(HWND_MESSAGE, 0);
    assert!(queue.dispatcher.post_wake().is_err());

    queue.executor().spawn(async {}).detach();

    assert!(!queue.dispatcher.main_sender.is_wake_posted());
}
