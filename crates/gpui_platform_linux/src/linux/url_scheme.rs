use std::{env, ffi::OsString, io, path::PathBuf};

use anyhow::{Context as _, ensure};
use gpui_util::new_std_command;

pub(super) async fn register(scheme: &str, identifier: Option<&str>) -> anyhow::Result<()> {
    let mut characters = scheme.chars();
    ensure!(
        characters
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic())
            && characters.all(|next| next.is_ascii_alphanumeric() || "+-.".contains(next)),
        "{scheme:?} is not a URL scheme"
    );
    let identifier = identifier.context("Set the app identity before registering a URL scheme")?;
    let desktop_file = format!("{identifier}.desktop");
    ensure!(
        !identifier.contains('/')
            && data_directories()
                .any(|directory| directory.join("applications").join(&desktop_file).is_file()),
        "Cannot register a URL scheme until {desktop_file} is installed"
    );

    let mime_type = format!("x-scheme-handler/{}", scheme.to_ascii_lowercase());
    let output = match run("xdg-mime", &["default", &desktop_file, &mime_type]).await {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            run("gio", &["mime", &mime_type, &desktop_file]).await
        }
        output => output,
    }
    .context("Failed to run xdg-mime or gio")?;
    ensure!(
        output.status.success(),
        "Failed to register {scheme}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

async fn run(program: &str, args: &[&str]) -> io::Result<std::process::Output> {
    let mut command = new_std_command(program);
    command.args(args);
    async_process::Command::from(command).output().await
}

fn data_directories() -> impl Iterator<Item = PathBuf> {
    let absolute =
        |value: Option<OsString>| value.map(PathBuf::from).filter(|path| path.is_absolute());
    let user = absolute(env::var_os("XDG_DATA_HOME"))
        .or_else(|| absolute(env::var_os("HOME")).map(|home| home.join(".local/share")));
    let system = env::var_os("XDG_DATA_DIRS")
        .filter(|directories| !directories.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    let system = env::split_paths(&system)
        .filter(|path| path.is_absolute())
        .collect::<Vec<_>>();
    user.into_iter().chain(system)
}

#[cfg(test)]
mod tests {
    use std::{env, fs, os::unix::fs::PermissionsExt as _, path::Path};

    use gpui::{Platform as _, WindowingModes};
    use gpui_util::new_std_command;

    use crate::linux::LinuxPlatform;

    const ROOT_ENV: &str = "GPUI_TEST_URL_SCHEME_ROOT";

    #[test]
    fn a_url_scheme_is_registered_for_the_installed_app() -> anyhow::Result<()> {
        if let Some(root) = env::var_os(ROOT_ENV) {
            check_registration(Path::new(&root));
            return Ok(());
        }

        let root = env::temp_dir().join(format!("gpui-url-scheme-{}", std::process::id()));
        fs::create_dir_all(root.join("bin"))?;
        fs::create_dir_all(root.join("system/applications"))?;
        let module = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, module)| module);
        let test_name = format!("{module}::a_url_scheme_is_registered_for_the_installed_app");
        #[allow(
            clippy::disallowed_methods,
            reason = "the test thread has nothing else to do while the child runs"
        )]
        let output = new_std_command(env::current_exe()?)
            .args(["--exact", &test_name, "--nocapture"])
            .env(ROOT_ENV, &root)
            .env("PATH", root.join("bin"))
            .env("XDG_DATA_HOME", root.join("user"))
            .env("XDG_DATA_DIRS", root.join("system"))
            .output()?;
        fs::remove_dir_all(&root)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "stdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        Ok(())
    }

    fn check_registration(root: &Path) {
        let platform = LinuxPlatform::new(WindowingModes::HEADLESS);
        let register = |scheme| async_io::block_on(platform.register_url_scheme(scheme));
        let error = |scheme| register(scheme).unwrap_err().to_string();
        let log = root.join("log");
        let install = |program: &str, script: &str| {
            let path = root.join("bin").join(program);
            let script = format!("#!/bin/sh\necho {program} \"$@\" >> {log:?}\n{script}\n");
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let ran = || fs::read_to_string(&log).unwrap_or_default();
        install("xdg-mime", "");

        assert!(error("gpui-test").contains("app identity"));
        platform.set_app_identity("dev.gpui.Test", "Test");
        assert!(error("gpui-test").contains("dev.gpui.Test.desktop is installed"));
        fs::write(
            root.join("system/applications/dev.gpui.Test.desktop"),
            "[Desktop Entry]\n",
        )
        .unwrap();
        for scheme in ["", "1st", "gpui test", "gpui/test", "gpui:"] {
            assert!(error(scheme).contains("is not a URL scheme"), "{scheme}");
        }
        assert_eq!(ran(), "");

        register("GPUI-test+v1.0").unwrap();
        assert_eq!(
            ran(),
            "xdg-mime default dev.gpui.Test.desktop x-scheme-handler/gpui-test+v1.0\n"
        );

        install("xdg-mime", "echo 'no permission' >&2\nexit 3");
        assert!(error("gpui-test").contains("no permission"));

        fs::remove_file(root.join("bin/xdg-mime")).unwrap();
        assert!(error("gpui-test").contains("xdg-mime or gio"));
        fs::remove_file(&log).unwrap();
        install("gio", "");
        register("gpui-test").unwrap();
        assert_eq!(
            ran(),
            "gio mime x-scheme-handler/gpui-test dev.gpui.Test.desktop\n"
        );
    }
}
