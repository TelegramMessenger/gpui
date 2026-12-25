use super::platform::*;
use anyhow::Result;
use gpui::{Platform as _, WindowingModes};
use gpui_util::new_std_command;
use std::{
    env, fs,
    io::Read as _,
    os::unix::fs::{PermissionsExt as _, symlink},
    path::{Path, PathBuf},
    process::{Child, Stdio},
};

const RESTARTED_ENV: &str = "GPUI_TEST_RESTARTED";

/// Runs `test` again in a child process that has no bash. The app that it restarts is in
/// `RESTARTED_ENV`. The error output of the child stays open until nothing waits to restart it.
/// With `appimage_folder`, the child runs as if from an AppImage, and the app is its image.
#[expect(
    clippy::disallowed_methods,
    reason = "`async_process` would reap the child, which one of the tests must not do"
)]
fn restart_in_child(
    test: &str,
    sleep: &str,
    appimage_folder: Option<&Path>,
) -> Result<(Child, PathBuf)> {
    let directory = env::temp_dir().join(format!("gpui-{test}-{}", std::process::id()));
    fs::create_dir_all(&directory)?;
    for name in ["sh", "grep"] {
        symlink(Path::new("/bin").join(name), directory.join(name))?;
    }
    let app = directory.join("app");
    for (program, script) in [
        (app.clone(), "echo \"restarted with $#: $1\" >&2"),
        (directory.join("sleep"), sleep),
    ] {
        fs::write(&program, format!("#!/bin/sh\n{script}\n"))?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
    }
    let module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, module)| module);
    let mut command = new_std_command(env::current_exe()?);
    if let Some(folder) = appimage_folder {
        command.env("APPIMAGE", &app).env("APPDIR", folder);
    }
    let child = command
        .args(["--exact", &format!("{module}::{test}")])
        .env(RESTARTED_ENV, app)
        .env("PATH", &directory)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    Ok((child, directory))
}

fn restart(app: PathBuf) {
    LinuxPlatform::new(WindowingModes::HEADLESS).restart(Some(app), vec!["two words".into()]);
}

/// Reads what the restarted app and the programs before it wrote.
fn assert_restarted(child: &mut Child) -> Result<()> {
    let mut errors = String::new();
    let mut output = child.stderr.take().expect("the output is piped");
    output.read_to_string(&mut errors)?;
    assert!(errors.contains("restarted with 1: two words"), "{errors}");
    Ok(())
}

#[test]
fn the_app_restarts_on_a_system_without_bash() -> Result<()> {
    if let Some(app) = env::var_os(RESTARTED_ENV) {
        restart(app.into());
        return Ok(());
    }
    let test = "the_app_restarts_on_a_system_without_bash";
    let (mut child, directory) = restart_in_child(test, "exec /bin/sleep \"$@\"", None)?;
    assert!(child.wait()?.success());
    assert_restarted(&mut child)?;
    fs::remove_dir_all(directory)?;
    Ok(())
}

#[test]
fn an_app_in_an_appimage_restarts_the_image() -> Result<()> {
    if env::var_os(RESTARTED_ENV).is_some() {
        let platform = LinuxPlatform::new(WindowingModes::HEADLESS);
        platform.restart(None, vec!["two words".into()]);
        return Ok(());
    }
    // The test binary stands for the program inside the image, and the script for the image.
    let test = "an_app_in_an_appimage_restarts_the_image";
    let program = env::current_exe()?;
    let folder = program.parent();
    let (mut child, directory) = restart_in_child(test, "exec /bin/sleep \"$@\"", folder)?;
    assert!(child.wait()?.success());
    assert_restarted(&mut child)?;
    fs::remove_dir_all(directory)?;
    Ok(())
}

/// A process that has quit stays in the process table until its parent waits for it.
#[cfg(target_os = "linux")]
#[test]
fn the_app_restarts_before_its_parent_waits_for_it() -> Result<()> {
    if let Some(app) = env::var_os(RESTARTED_ENV) {
        restart(app.into());
        return Ok(());
    }
    // The first call after the app has quit can be from before. A second one waits in vain.
    let sleep = "/bin/mv \"$GPUI_TEST_RESTARTED.quit\" \"$GPUI_TEST_RESTARTED.late\" 2>&- && exit
[ -e \"$GPUI_TEST_RESTARTED.late\" ] && echo 'still waiting for the app' >&2 && kill $PPID
exec /bin/sleep \"$@\"";
    let test = "the_app_restarts_before_its_parent_waits_for_it";
    let (mut child, directory) = restart_in_child(test, sleep, None)?;
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    let options = libc::WEXITED | libc::WNOWAIT;
    // SAFETY: `info` is large enough for what `waitid` writes.
    let result = unsafe { libc::waitid(libc::P_PID, child.id(), info.as_mut_ptr(), options) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    fs::write(directory.join("app.quit"), "")?;
    assert_restarted(&mut child)?;
    assert!(child.wait()?.success());
    fs::remove_dir_all(directory)?;
    Ok(())
}
