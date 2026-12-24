use super::{Event, XDPEventSource};
use ashpd::zbus::{Connection, OwnedVariant, Variant, connection::Builder, fdo};
use gpui::WindowAppearance;
use std::time::Duration;

const PRIVATE_BUS_ENV: &str = "GPUI_TEST_PORTAL_START_BUS";
const DARK: u32 = 1;
const LIGHT: u32 = 2;

/// The portal is found on the session bus, so this runs in a child process with a private one.
#[test]
fn reads_the_settings_of_a_portal_that_starts_after_the_app() {
    if std::env::var_os(PRIVATE_BUS_ENV).is_some() {
        check_portal_starts();
        return;
    }
    let module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, module)| module);
    let test_name = format!("{module}::reads_the_settings_of_a_portal_that_starts_after_the_app");
    #[allow(
        clippy::disallowed_methods,
        reason = "the test thread has nothing else to do while the child runs"
    )]
    let output = gpui_util::new_std_command("dbus-run-session")
        .arg("--")
        .arg(std::env::current_exe().expect("current test executable"))
        .args(["--exact", &test_name, "--nocapture"])
        .env(PRIVATE_BUS_ENV, "1")
        .output()
        .expect("run the test on a private bus");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "stdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr),
    );
}

struct Portal {
    color_scheme: u32,
}

#[ashpd::zbus::interface(name = "org.freedesktop.portal.Settings", crate = "ashpd::zbus")]
impl Portal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }

    fn read(&self, _namespace: String, key: String) -> fdo::Result<OwnedVariant> {
        if key != "color-scheme" {
            return Err(fdo::Error::Failed("no such setting".into()));
        }
        Variant::from(self.color_scheme)
            .try_to_owned()
            .map_err(|error| fdo::Error::Failed(error.to_string()))
    }
}

fn start_portal(color_scheme: u32) -> Connection {
    async_io::block_on(
        Builder::session()
            .serve_at("/org/freedesktop/portal/desktop", Portal { color_scheme })
            .name("org.freedesktop.portal.Desktop")
            .build(),
    )
    .expect("serve the portal")
}

fn check_portal_starts() {
    let mut event_loop = calloop::EventLoop::<Option<WindowAppearance>>::try_new().unwrap();
    let (common, _main, _power) = crate::linux::LinuxCommon::new(event_loop.get_signal());
    let source = XDPEventSource::new(&common.foreground_executor.background_executor());
    event_loop
        .handle()
        .insert_source(source, |event, _, appearance| {
            if let Event::WindowAppearance(new) = event {
                *appearance = Some(new);
            }
        })
        .unwrap();
    let mut dispatch_until = |expected: Option<WindowAppearance>, dispatches| {
        let mut appearance = None;
        for _ in 0..dispatches {
            event_loop
                .dispatch(Some(Duration::from_millis(10)), &mut appearance)
                .unwrap();
            if appearance.is_some() && appearance == expected {
                break;
            }
        }
        assert_eq!(appearance, expected);
    };

    // The app finds no portal.
    dispatch_until(None, 50);

    let portal = start_portal(DARK);
    dispatch_until(Some(WindowAppearance::Dark), 1000);

    // The setting changes while the portal restarts.
    async_io::block_on(portal.close()).expect("stop the portal");
    let _portal = start_portal(LIGHT);
    dispatch_until(Some(WindowAppearance::Light), 1000);
}
