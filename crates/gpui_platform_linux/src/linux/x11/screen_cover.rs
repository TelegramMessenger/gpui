//! Whether something covers all of the screen: the screen saver of the X server, which also
//! blanks the screen, or a screen locker. Neither unmaps a window, and under a compositing window
//! manager neither sends a `VisibilityNotify`.

use anyhow::Context as _;
use ashpd::zbus::{Connection, MatchRule, MessageStream, message};
use futures::{StreamExt as _, stream};
use x11rb::{
    connection::RequestConnection as _,
    protocol::{
        screensaver::{self, ConnectionExt as _},
        xproto,
    },
    xcb_ffi::XCBConnection,
};

/// The interfaces that screen lockers announce their lock on.
const LOCKERS: [&str; 5] = [
    "org.freedesktop.ScreenSaver",
    "org.gnome.ScreenSaver",
    "org.cinnamon.ScreenSaver",
    "org.mate.ScreenSaver",
    "org.xfce.ScreenSaver",
];

/// What covers all of the screen.
#[derive(Default)]
pub(super) struct ScreenCover {
    pub(super) saver_on: bool,
    pub(super) locked: bool,
}

impl ScreenCover {
    pub(super) fn is_covered(&self) -> bool {
        self.saver_on || self.locked
    }
}

pub(super) fn saver_is_on(state: screensaver::State) -> bool {
    state == screensaver::State::ON || state == screensaver::State::CYCLE
}

pub(super) fn saver_state_is_on(state: u8) -> bool {
    state == u8::from(screensaver::State::ON) || state == u8::from(screensaver::State::CYCLE)
}

/// Asks the server to say when its screen saver starts and ends. Returns whether it is on now.
pub(super) fn watch_screen_saver(
    connection: &XCBConnection,
    root: xproto::Window,
) -> anyhow::Result<bool> {
    connection
        .extension_information(screensaver::X11_EXTENSION_NAME)?
        .context("the X server has no screen saver extension")?;
    connection.screensaver_query_version(1, 1)?.reply()?;
    connection
        .screensaver_select_input(root, screensaver::Event::NOTIFY_MASK)?
        .check()?;
    let info = connection.screensaver_query_info(root)?.reply()?;
    Ok(saver_state_is_on(info.state))
}

/// Sends `true` when a screen locker covers the desktop, and `false` when it ends.
pub(crate) async fn follow_lockers(
    connection: &Connection,
    mut send: impl FnMut(bool) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut signals = Vec::new();
    for interface in LOCKERS {
        let rule = MatchRule::builder()
            .msg_type(message::Type::Signal)
            .interface(interface)
            .member("ActiveChanged")
            .build()?;
        signals.push(MessageStream::for_match_rule(rule, connection, None).await?);
    }
    let mut signals = stream::select_all(signals);
    while let Some(signal) = signals.next().await {
        if let Ok(locked) = signal?.body().deserialize::<bool>() {
            send(locked)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::{self, Either};
    use gpui_util::ResultExt as _;
    use std::{
        io::{BufRead as _, BufReader},
        pin::pin,
        process::{Child, Stdio},
        time::Duration,
    };

    struct TestBus(Child);

    impl TestBus {
        #[expect(
            clippy::disallowed_methods,
            reason = "this test owns and reaps a real D-Bus daemon"
        )]
        fn start() -> anyhow::Result<(Self, String)> {
            let child = gpui_util::new_std_command("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn()?;
            let mut bus = Self(child);
            let stdout = bus.0.stdout.take().context("missing D-Bus address")?;
            let mut address = String::new();
            BufReader::new(stdout).read_line(&mut address)?;
            Ok((bus, address.trim().to_owned()))
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            self.0.kill().log_err();
            self.0.wait().log_err();
        }
    }

    async fn connect(address: &str) -> anyhow::Result<Connection> {
        Ok(ashpd::zbus::connection::Builder::address(address)
            .build()
            .await?)
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "real D-Bus I/O requires a wall-clock timeout, not a GPUI scheduler timer"
    )]
    fn every_screen_locker_is_heard() -> anyhow::Result<()> {
        async_io::block_on(async {
            let (_bus, address) = TestBus::start()?;
            let listener = connect(&address).await?;
            let locker = connect(&address).await?;
            let (sender, channel) = calloop::channel::channel();
            let follow = pin!(follow_lockers(&listener, |locked| Ok(sender.send(locked)?)));
            let announce = pin!(async {
                let mut heard = Vec::new();
                for (index, interface) in LOCKERS.into_iter().enumerate() {
                    let locked = index % 2 == 0;
                    // The match rules are added while this waits for the first signal.
                    loop {
                        locker
                            .emit_signal(
                                None::<&str>,
                                "/ScreenSaver",
                                interface,
                                "ActiveChanged",
                                &locked,
                            )
                            .await?;
                        async_io::Timer::after(Duration::from_millis(20)).await;
                        let mut last = None;
                        while let Ok(value) = channel.try_recv() {
                            last = Some(value);
                        }
                        if let Some(value) = last {
                            heard.push(value);
                            break;
                        }
                    }
                }
                anyhow::Ok(heard)
            });
            let timeout = pin!(async_io::Timer::after(Duration::from_secs(10)));
            match future::select(announce, future::select(follow, timeout)).await {
                Either::Left((heard, _)) => {
                    assert_eq!(heard?, [true, false, true, false, true]);
                    Ok(())
                }
                Either::Right(_) => anyhow::bail!("a screen locker wasn't heard"),
            }
        })
    }

    #[test]
    fn query_info_state_cycle_is_on() {
        assert!(saver_state_is_on(u8::from(screensaver::State::ON)));
        assert!(saver_state_is_on(u8::from(screensaver::State::CYCLE)));
        assert!(!saver_state_is_on(u8::from(screensaver::State::OFF)));
    }

}
