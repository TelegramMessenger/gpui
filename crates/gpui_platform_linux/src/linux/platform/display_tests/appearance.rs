use super::open_window;
use futures::{StreamExt, channel::mpsc};
use gpui::{AsyncApp, Empty, WindowAppearance, WindowHandle, point, px};

pub(super) async fn check(cx: &mut AsyncApp) {
    let handle = open_window(cx, point(px(40.), px(40.)), |_| Empty).await;
    let system = cx.update(|cx| cx.window_appearance());
    let forced = match system {
        WindowAppearance::Light | WindowAppearance::VibrantLight => WindowAppearance::Dark,
        WindowAppearance::Dark | WindowAppearance::VibrantDark => WindowAppearance::Light,
    };
    let (send, mut changes) = mpsc::unbounded();
    let _subscription = handle
        .update(cx, |_, window, _| {
            window.observe_window_appearance(move |window, _| {
                let _ = send.unbounded_send(window.appearance());
            })
        })
        .unwrap();

    cx.update(|cx| cx.set_window_appearance(Some(forced)));
    assert_eq!(cx.update(|cx| cx.window_appearance()), forced);
    assert_eq!(changes.next().await, Some(forced));
    let opened_later = open_window(cx, point(px(440.), px(40.)), |_| Empty).await;
    assert_eq!(appearance(opened_later, cx), forced);
    let expected = match forced {
        WindowAppearance::Light | WindowAppearance::VibrantLight => "light",
        WindowAppearance::Dark | WindowAppearance::VibrantDark => "dark",
    };
    assert_eq!(theme_variant(handle, cx), expected);
    assert_eq!(theme_variant(opened_later, cx), expected);

    cx.update(|cx| cx.set_window_appearance(None));
    assert_eq!(cx.update(|cx| cx.window_appearance()), system);
    assert_eq!(changes.next().await, Some(system));
    assert_eq!(appearance(opened_later, cx), system);
    assert_eq!(theme_variant(handle, cx), "");
    assert_eq!(theme_variant(opened_later, cx), "");

    for window in [handle, opened_later] {
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
    }
}

fn appearance(handle: WindowHandle<Empty>, cx: &mut AsyncApp) -> WindowAppearance {
    handle
        .update(cx, |_, window, _| window.appearance())
        .unwrap()
}

fn theme_variant(handle: WindowHandle<Empty>, cx: &mut AsyncApp) -> String {
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};

    let (connection, _) = x11rb::connect(None).unwrap();
    let id = super::x11_window(handle, cx).parse().unwrap();
    let property = connection
        .intern_atom(false, b"_GTK_THEME_VARIANT")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let value = connection
        .get_property(false, id, property, AtomEnum::ANY, 0, 16)
        .unwrap()
        .reply()
        .unwrap()
        .value;
    String::from_utf8(value).unwrap()
}
