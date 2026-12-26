//! Windows behind a locked screen and a screen saver, with a real X server and session bus.
use super::{LinuxPlatform, open_window, run_app, x11_window};
use ashpd::zbus::{Connection, connection};
use async_process::Command;
use futures::{
    FutureExt as _, StreamExt as _, channel::mpsc, channel::oneshot, future::LocalBoxFuture,
};
use gpui::{
    AsyncApp, Subscription, WindowHandle, WindowVisibility, WindowingModes, point, px, size,
};
use std::{
    io::{BufRead as _, BufReader},
    process::{Child, Stdio},
    rc::Rc,
    time::Duration,
};
use x11rb::{
    connection::Connection as _,
    protocol::xproto::{ConnectionExt as _, InputFocus, ScreenSaver},
    rust_connection::RustConnection,
};

const SCENARIO: &str = "GPUI_SCREEN_COVER_SCENARIO";

struct TestBus(Child);

impl TestBus {
    #[expect(
        clippy::disallowed_methods,
        reason = "this test owns and reaps a real D-Bus daemon"
    )]
    fn start() -> (Self, String) {
        let child = gpui_util::new_std_command("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut bus = Self(child);
        let stdout = bus.0.stdout.take().unwrap();
        let mut address = String::new();
        BufReader::new(stdout).read_line(&mut address).unwrap();
        (bus, address.trim().to_owned())
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

#[test]
#[ignore = "requires a private X11 display"]
fn isolated_display_x11_rests_behind_a_covered_screen() {
    if std::env::var("GPUI_TEST_COMPOSITOR").as_deref() != Ok("X11") {
        return;
    }
    match std::env::var(SCENARIO).as_deref() {
        Ok("bus") => return run_scenario(|cx| Box::pin(check_locks(cx))),
        Ok("no-bus") => return run_scenario(|cx| Box::pin(check_screen_saver(cx))),
        _ => {}
    }
    let (_bus, address) = TestBus::start();
    let test = "linux::platform::display_tests::screen_cover::\
        isolated_display_x11_rests_behind_a_covered_screen";
    for (scenario, address) in [
        ("bus", address.as_str()),
        ("no-bus", "unix:path=/nonexistent-bus"),
    ] {
        #[expect(
            clippy::disallowed_methods,
            reason = "the test thread has nothing else to do while the child runs"
        )]
        let output = gpui_util::new_std_command(std::env::current_exe().unwrap())
            .args(["--exact", test, "--ignored", "--nocapture"])
            .env(SCENARIO, scenario)
            .env("DBUS_SESSION_BUS_ADDRESS", address)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{scenario}: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
    }
}

fn run_scenario(scenario: fn(&mut AsyncApp) -> LocalBoxFuture<'_, ()>) {
    run_app(Rc::new(LinuxPlatform::new(WindowingModes::X11)), scenario);
}

struct Watched {
    handle: WindowHandle<gpui::EmptyView>,
    changes: mpsc::UnboundedReceiver<WindowVisibility>,
    _subscription: Subscription,
}

impl Watched {
    async fn open(cx: &mut AsyncApp, origin: f32) -> Self {
        let timeout = cx.background_executor().timer(Duration::from_secs(10));
        let handle = futures::select_biased! {
            handle = open_window(cx, point(px(origin), px(origin)), |_| gpui::EmptyView).fuse() => handle,
            _ = timeout.fuse() => panic!("no frame: a new window"),
        };
        let (send, changes) = mpsc::unbounded();
        let subscription = handle
            .update(cx, |_, window, _| {
                window.observe_window_visibility(move |state, _, _| {
                    let _ = send.unbounded_send(state);
                })
            })
            .unwrap();
        Self {
            handle,
            changes,
            _subscription: subscription,
        }
    }

    fn id(&self, cx: &mut AsyncApp) -> u32 {
        x11_window(self.handle, cx).parse().unwrap()
    }

    async fn becomes(&mut self, visibility: WindowVisibility, cx: &AsyncApp, why: &str) {
        let timeout = cx.background_executor().timer(Duration::from_secs(10));
        futures::select_biased! {
            change = self.changes.next() => assert_eq!(change, Some(visibility), "{why}"),
            _ = timeout.fuse() => panic!("no change: {why}"),
        }
    }

    async fn draws(&self, cx: &mut AsyncApp, why: &str) {
        let (send, drawn) = oneshot::channel();
        self.handle
            .update(cx, |_, window, _| {
                window.on_next_frame(move |_, _| {
                    let _ = send.send(());
                });
                window.refresh();
            })
            .unwrap();
        let timeout = cx.background_executor().timer(Duration::from_secs(10));
        futures::select_biased! {
            _ = drawn.fuse() => {}
            _ = timeout.fuse() => panic!("no frame: {why}"),
        }
    }
}

struct Locker(Connection);

impl Locker {
    async fn connect() -> Self {
        let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap();
        let builder = connection::Builder::address(address.as_str());
        Self(builder.build().await.unwrap())
    }

    async fn says(&self, locked: bool) {
        self.0
            .emit_signal(
                None::<&str>,
                "/org/gnome/ScreenSaver",
                "org.gnome.ScreenSaver",
                "ActiveChanged",
                &locked,
            )
            .await
            .unwrap();
    }

    async fn locks(&self, window: &mut Watched, cx: &AsyncApp) {
        self.says(true).await;
        window
            .becomes(WindowVisibility::Hidden, cx, "the screen is locked")
            .await;
    }
}

struct Server {
    connection: RustConnection,
}

impl Server {
    fn connect() -> Self {
        Self {
            connection: x11rb::connect(None).unwrap().0,
        }
    }

    fn screen_saver(&self, saver: ScreenSaver) {
        let cookie = self.connection.force_screen_saver(saver).unwrap();
        cookie.check().unwrap();
    }

    fn focus(&self, window: u32) {
        let cookie = self
            .connection
            .set_input_focus(InputFocus::POINTER_ROOT, window, x11rb::CURRENT_TIME)
            .unwrap();
        cookie.check().unwrap();
    }

    fn map(&self, window: u32, mapped: bool) {
        let cookie = if mapped {
            self.connection.map_window(window)
        } else {
            self.connection.unmap_window(window)
        };
        cookie.unwrap().check().unwrap();
        self.connection.flush().unwrap();
    }
}

async fn xdotool(args: &[&str]) {
    let status = Command::new("xdotool").args(args).status().await.unwrap();
    assert!(status.success(), "xdotool {args:?}");
}

async fn check_screen_saver(cx: &mut AsyncApp) {
    use WindowVisibility::{Hidden, Visible};
    let mut window = Watched::open(cx, 40.).await;
    let server = Server::connect();
    server.screen_saver(ScreenSaver::ACTIVE);
    window.becomes(Hidden, cx, "the screen saver is on").await;
    server.screen_saver(ScreenSaver::RESET);
    window.becomes(Visible, cx, "the screen saver ended").await;
    window.draws(cx, "after the screen saver").await;
}

async fn check_locks(cx: &mut AsyncApp) {
    use WindowVisibility::{Hidden, Visible};
    check_screen_saver(cx).await;

    let mut window = Watched::open(cx, 40.).await;
    let server = Server::connect();
    let locker = Locker::connect().await;
    // The app listens a moment after it starts.
    for attempt in 0.. {
        assert!(attempt < 200, "no change: the lock isn't heard");
        locker.says(true).await;
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
        if let Some(Some(change)) = window.changes.next().now_or_never() {
            assert_eq!(change, Hidden);
            break;
        }
    }
    let resized = size(px(300.), px(200.));
    window
        .handle
        .update(cx, |_, window, _| window.resize(resized))
        .unwrap();
    locker.says(false).await;
    window.becomes(Visible, cx, "the screen is unlocked").await;
    window.draws(cx, "after the lock").await;
    window
        .handle
        .update(cx, |_, window, _| {
            assert_eq!(window.viewport_size(), resized, "the size set while locked");
        })
        .unwrap();

    locker.locks(&mut window, cx).await;
    server.screen_saver(ScreenSaver::ACTIVE);
    server.screen_saver(ScreenSaver::RESET);
    cx.background_executor()
        .timer(Duration::from_millis(200))
        .await;
    assert_eq!(
        window.changes.next().now_or_never(),
        None,
        "still locked after the screen saver"
    );
    locker.says(false).await;
    window.becomes(Visible, cx, "the screen is unlocked").await;

    // A locker can end without saying so.
    let id = window.id(cx);
    server.focus(id);
    locker.locks(&mut window, cx).await;
    xdotool(&["key", "shift"]).await;
    window.becomes(Visible, cx, "a key was pressed").await;

    locker.locks(&mut window, cx).await;
    let id_text = id.to_string();
    xdotool(&["mousemove", "--window", &id_text, "20", "20", "click", "1"]).await;
    window.becomes(Visible, cx, "a button was pressed").await;

    server.focus(u32::from(InputFocus::POINTER_ROOT));
    locker.locks(&mut window, cx).await;
    server.focus(id);
    window
        .becomes(Visible, cx, "the window got the focus")
        .await;

    // A call can open its window while the screen is locked.
    server.focus(u32::from(InputFocus::POINTER_ROOT));
    locker.locks(&mut window, cx).await;
    let call = Watched::open(cx, 440.).await;
    call.draws(cx, "a window opened while locked").await;
    locker.says(false).await;
    window.becomes(Visible, cx, "the screen is unlocked").await;

    server.map(id, false);
    window.becomes(Hidden, cx, "the window was minimized").await;
    locker.says(true).await;
    locker.says(false).await;
    cx.background_executor()
        .timer(Duration::from_millis(200))
        .await;
    assert_eq!(
        window.changes.next().now_or_never(),
        None,
        "still minimized"
    );
    server.map(id, true);
    window.becomes(Visible, cx, "the window was restored").await;
    window.draws(cx, "after it was minimized").await;
}
