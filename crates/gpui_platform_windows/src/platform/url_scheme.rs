//! URL schemes, such as `myapp` for `myapp://` links, that open the app.

use std::{ffi::OsString, path::Path};

use anyhow::Result;
use windows::{
    Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify},
    core::HSTRING,
};
use windows_registry::{CURRENT_USER, Key};

/// Makes links with `scheme` start this executable for the current user, with the link as its argument.
pub(super) fn register(scheme: &str) -> Result<()> {
    let classes = CURRENT_USER.create(r"Software\Classes")?;
    if write(&classes, scheme, &std::env::current_exe()?)? {
        // SAFETY: this event takes no items.
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    }
    Ok(())
}

/// Returns whether the registration changed. The shell rebuilds its icons after a change, so an app that registers
/// its schemes at every launch must not report one each time.
fn write(classes: &Key, scheme: &str, executable: &Path) -> Result<bool> {
    // A name like `.txt` or `a\b` would write to a file type or to a nested key.
    gpui::validate_url_scheme(scheme)?;

    let mut command = OsString::from("\"");
    command.push(dunce::simplified(executable));
    command.push("\" \"%1\"");
    let command = HSTRING::from(command);

    let class = classes.create(scheme)?;
    let open = class.create(r"shell\open\command")?;
    if class.get_string("URL Protocol").is_ok()
        && open.get_hstring("").is_ok_and(|current| current == command)
    {
        return Ok(false);
    }
    class.set_string("", format!("URL:{scheme}"))?;
    class.set_string("URL Protocol", "")?;
    open.set_hstring("", &command)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use gpui_util::ResultExt as _;

    use super::*;

    #[test]
    fn a_scheme_opens_the_app_that_registered_it_last() -> Result<()> {
        let path = format!(r"Software\gpui-url-schemes-{}", std::process::id());
        let classes = CURRENT_USER.create(&path)?;
        let _cleanup = gpui_util::defer(|| {
            CURRENT_USER.remove_tree(&path).log_err();
        });
        let register =
            |scheme: &str, executable: &str| write(&classes, scheme, executable.as_ref());
        let command = |scheme: &str| {
            let open = classes.open(format!(r"{scheme}\shell\open\command"))?;
            anyhow::Ok(open.get_string("")?)
        };

        assert!(register("gpui-test", r"C:\Old App\app.exe")?);
        assert!(!register("gpui-test", r"C:\Old App\app.exe")?);
        assert!(register("gpui-test", r"\\?\C:\New App\app.exe")?);
        assert_eq!(command("gpui-test")?, r#""C:\New App\app.exe" "%1""#);
        assert_eq!(classes.open("gpui-test")?.get_string("URL Protocol")?, "");

        for invalid in ["", ".txt", "1st", "a b", r"a\b", "myapp:", "мой"] {
            assert!(register(invalid, r"C:\app.exe").is_err(), "{invalid:?}");
        }
        assert_eq!(classes.keys()?.collect::<Vec<_>>(), ["gpui-test"]);
        Ok(())
    }
}
