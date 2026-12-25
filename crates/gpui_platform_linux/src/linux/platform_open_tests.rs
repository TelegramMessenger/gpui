use super::platform::*;
use anyhow::Result;
use gpui::{GraphicalEnvironment, Platform as _, WindowingModes};
use gpui_util::new_std_command;
use std::{
    env, fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

/// The named pipe that the launchers write to.
const OPENED_ENV: &str = "GPUI_TEST_OPENED";

/// Makes a folder that has the program `launcher` and the pipe it writes its last argument to.
fn folder_with_launcher(test: &str, launcher: &str) -> Result<PathBuf> {
    let directory = env::temp_dir().join(format!("gpui-{test}-{}", std::process::id()));
    let launcher = directory.join(launcher);
    fs::create_dir_all(&directory)?;
    fs::write(
        &launcher,
        "#!/bin/sh\nfor target; do :; done\nprintf %s \"$target\" >\"$GPUI_TEST_OPENED\"\n",
    )?;
    fs::set_permissions(launcher, fs::Permissions::from_mode(0o755))?;
    make_pipe(&directory.join("opened"))?;
    Ok(directory)
}

#[expect(
    clippy::disallowed_methods,
    reason = "the test thread has nothing else to do while mkfifo runs"
)]
fn make_pipe(path: &Path) -> Result<()> {
    assert!(new_std_command("mkfifo").arg(path).status()?.success());
    Ok(())
}

/// Runs `test` again in a child process that only has the launcher in `directory`.
#[expect(
    clippy::disallowed_methods,
    reason = "the test thread has nothing else to do while the child runs"
)]
fn run_with_launcher(test: &str, directory: &Path) -> Result<()> {
    let module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, module)| module);
    let output = new_std_command(env::current_exe()?)
        .args(["--exact", &format!("{module}::{test}"), "--nocapture"])
        .env(OPENED_ENV, directory.join("opened"))
        .env("PATH", directory)
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .output()?;
    fs::remove_dir_all(directory)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "stdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(())
}

/// Waits for a launcher and returns what it had to open.
fn wait_for_launcher(pipe: &Path) -> Result<String> {
    let (sender, opened) = mpsc::channel();
    let pipe = pipe.to_owned();
    std::thread::spawn(move || sender.send(fs::read_to_string(pipe)));
    let opened = opened.recv_timeout(Duration::from_secs(15));
    Ok(opened.expect("no launcher was started")?)
}

#[test]
fn a_file_opens_with_another_launcher_without_xdg_open() -> Result<()> {
    let Some(pipe) = env::var_os(OPENED_ENV).map(PathBuf::from) else {
        let test = "a_file_opens_with_another_launcher_without_xdg_open";
        return run_with_launcher(test, &folder_with_launcher(test, "gio")?);
    };
    LinuxPlatform::new(WindowingModes::HEADLESS).open_with_system(Path::new("/tmp/report.pdf"));
    assert_eq!(wait_for_launcher(&pipe)?, "/tmp/report.pdf");
    Ok(())
}

#[test]
fn a_file_opens_with_another_launcher_when_xdg_open_is_not_executable() -> Result<()> {
    let test = "a_file_opens_with_another_launcher_when_xdg_open_is_not_executable";
    let Some(pipe) = env::var_os(OPENED_ENV).map(PathBuf::from) else {
        let directory = folder_with_launcher(test, "gio")?;
        let xdg_open = directory.join("xdg-open");
        fs::write(&xdg_open, "#!/bin/sh\n")?;
        fs::set_permissions(xdg_open, fs::Permissions::from_mode(0o644))?;
        return run_with_launcher(test, &directory);
    };
    LinuxPlatform::new(WindowingModes::HEADLESS).open_with_system(Path::new("/tmp/report.pdf"));
    assert_eq!(wait_for_launcher(&pipe)?, "/tmp/report.pdf");
    Ok(())
}

#[test]
fn revealing_a_file_that_the_portal_cannot_show_opens_its_folder() -> Result<()> {
    let Some(pipe) = env::var_os(OPENED_ENV).map(PathBuf::from) else {
        let test = "revealing_a_file_that_the_portal_cannot_show_opens_its_folder";
        let directory = folder_with_launcher(test, "xdg-open")?;
        for name in ["pipe", "locked"] {
            fs::create_dir(directory.join(name))?;
        }
        make_pipe(&directory.join("pipe/file"))?;
        let locked = directory.join("locked/file");
        fs::write(&locked, "")?;
        fs::set_permissions(locked, fs::Permissions::from_mode(0o000))?;
        return run_with_launcher(test, &directory);
    };
    let platform = LinuxPlatform::new(WindowingModes::HEADLESS);
    for name in ["pipe", "locked"] {
        let folder = pipe.with_file_name(name);
        reveal_path_internal(
            platform.foreground_executor().background_executor(),
            folder.join("file"),
            None,
            GraphicalEnvironment::detect(),
        );
        assert_eq!(Path::new(&wait_for_launcher(&pipe)?), folder);
    }
    Ok(())
}

fn add_launcher(directory: &Path, name: &str, script: &str) -> Result<()> {
    let path = directory.join(name);
    fs::write(&path, format!("#!/bin/sh\n{script}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[test]
fn a_link_opens_with_another_launcher_if_xdg_open_is_missing_or_fails() -> Result<()> {
    let test = "a_link_opens_with_another_launcher_if_xdg_open_is_missing_or_fails";
    let link = "https://example.com/";
    if let Some(pipe) = env::var_os(OPENED_ENV).map(PathBuf::from) {
        let platform = LinuxPlatform::new(WindowingModes::HEADLESS);
        let executor = platform.foreground_executor().background_executor();
        open_uri_internal(executor, link, None, GraphicalEnvironment::detect());
        assert_eq!(wait_for_launcher(&pipe)?, link);
        return Ok(());
    }
    run_with_launcher(test, &folder_with_launcher(test, "gio")?)?;
    let directory = folder_with_launcher(test, "gio")?;
    add_launcher(&directory, "xdg-open", "exit 3")?;
    run_with_launcher(test, &directory)
}

/// Without a desktop environment, `xdg-open` waits for the browser, and returns 4 if it crashed.
#[test]
fn a_link_is_not_opened_again_when_its_browser_crashes_later() -> Result<()> {
    let test = "a_link_is_not_opened_again_when_its_browser_crashes_later";
    let Some(opened_again) = env::var_os(OPENED_ENV).map(PathBuf::from) else {
        let directory = env::temp_dir().join(format!("gpui-{test}-{}", std::process::id()));
        fs::create_dir_all(&directory)?;
        add_launcher(&directory, "xdg-open", "exit 4")?;
        add_launcher(&directory, "gio", "printf x >\"$GPUI_TEST_OPENED\"")?;
        return run_with_launcher(test, &directory);
    };
    let open = |fails_within| {
        async_io::block_on(run_open_commands(
            "https://example.com/".as_ref(),
            None,
            &GraphicalEnvironment::detect(),
            fails_within,
        ))
    };
    // Every failure is later than the first limit, and none is later than the second one.
    assert!(open(Duration::ZERO));
    assert!(!opened_again.exists());
    assert!(open(Duration::MAX));
    assert!(opened_again.exists());
    Ok(())
}
