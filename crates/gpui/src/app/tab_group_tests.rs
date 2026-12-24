#![cfg_attr(not(target_os = "macos"), expect(deprecated))]

use crate::{
    AnyWindowHandle, App, Empty, SystemWindowTab, SystemWindowTabController, TestAppContext,
};

fn open_tab_groups(cx: &mut TestAppContext) -> Vec<AnyWindowHandle> {
    let windows: Vec<AnyWindowHandle> =
        (0..6).map(|_| cx.add_window(|_, _| Empty).into()).collect();
    cx.update(|cx: &mut App| {
        for window in &windows {
            let tab = SystemWindowTab::new("tab".into(), *window);
            SystemWindowTabController::add_tab(cx, window.window_id(), vec![tab]);
        }
    });
    windows
}

#[gpui::test]
fn tab_groups_cycle_in_creation_order(cx: &mut TestAppContext) {
    let windows = open_tab_groups(cx);
    cx.update(|cx| {
        for (ix, window) in windows.iter().enumerate() {
            let next = windows[(ix + 1) % windows.len()];
            assert_eq!(
                SystemWindowTabController::get_next_tab_group_window(cx, window.window_id()),
                Some(&next)
            );
            assert_eq!(
                SystemWindowTabController::get_prev_tab_group_window(cx, next.window_id()),
                Some(window)
            );
        }
    });
}

#[gpui::test]
fn merged_tab_groups_keep_their_creation_order(cx: &mut TestAppContext) {
    let windows = open_tab_groups(cx);
    cx.update(|cx| {
        let first = windows[0].window_id();
        SystemWindowTabController::merge_all_windows(cx, first);

        let controller = cx.global::<SystemWindowTabController>();
        let merged: Vec<_> = controller
            .tabs(first)
            .expect("the windows should share a tab group")
            .iter()
            .map(|tab| tab.handle)
            .collect();
        assert_eq!(merged, windows);
    });
}
