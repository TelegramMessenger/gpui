//! URL schemes, such as `myapp` for `myapp://` links.
//!
//! The scheme gets a desktop entry of its own, which menus don't show. It must not have the id of
//! the entry that installed the app: an entry in the user's folder replaces the one of the system,
//! with its name, icon and place in the menu.

use std::{
    env,
    ffi::OsStr,
    fs,
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
};

use anyhow::{Result, anyhow};
use parking_lot::Mutex;

use super::system_notifications::AppIdentity;

/// An app may register several schemes at once, and each reads, changes and writes the same files.
static FILES: Mutex<()> = Mutex::new(());

/// Makes links with `scheme` start `executable` for the current user, with the link as its argument.
pub(super) fn register(
    scheme: &str,
    app_identity: Option<&AppIdentity>,
    executable: &Path,
) -> Result<()> {
    let data_home = xdg_dir("XDG_DATA_HOME", ".local/share")?;
    let config_home = xdg_dir("XDG_CONFIG_HOME", ".config")?;
    register_in(scheme, app_identity, executable, &data_home, &config_home)?;
    Ok(())
}

pub(super) fn xdg_dir(var: &str, fallback_suffix: &str) -> Result<PathBuf> {
    resolve_xdg_dir(
        var,
        env::var_os(var).as_deref(),
        env::var_os("HOME").as_deref(),
        fallback_suffix,
    )
}

pub(super) fn resolve_xdg_dir(
    var: &str,
    var_value: Option<&OsStr>,
    home: Option<&OsStr>,
    fallback_suffix: &str,
) -> Result<PathBuf> {
    if let Some(path) = var_value
        .map(Path::new)
        .filter(|path| !path.as_os_str().is_empty() && path.is_absolute())
    {
        return Ok(path.to_path_buf());
    }
    let home = home
        .map(Path::new)
        .filter(|path| !path.as_os_str().is_empty() && path.is_absolute())
        .ok_or_else(|| anyhow!("neither {var} nor HOME is set to an absolute path"))?;
    Ok(home.join(fallback_suffix))
}

/// Returns whether anything changed: an app that registers its schemes at every launch must not
/// make the desktop read its entries again each time.
fn register_in(
    scheme: &str,
    app_identity: Option<&AppIdentity>,
    executable: &Path,
    data_home: &Path,
    config_home: &Path,
) -> Result<bool> {
    gpui::validate_url_scheme(scheme)?;
    let lower_scheme = scheme.to_ascii_lowercase();
    let mime_type = format!("x-scheme-handler/{lower_scheme}");
    let exec_line = format_exec(executable)?;
    let fallback_stem = executable_stem(executable);

    let raw_id = app_identity
        .map(|identity| identity.identifier.as_str())
        .filter(|id| !id.is_empty());
    let desktop_id = match raw_id {
        Some(id) => desktop_id_from_identity(id)?,
        None => desktop_id_from_stem(&fallback_stem),
    };

    let raw_name = app_identity
        .map(|identity| escape_desktop_string(&identity.name))
        .filter(|name| !name.is_empty());
    let display_name = raw_name.unwrap_or_else(|| {
        let sanitized = escape_desktop_string(&fallback_stem);
        if sanitized.is_empty() {
            "Application".to_owned()
        } else {
            sanitized
        }
    });

    let _files = FILES.lock();
    let desktop_path = data_home.join("applications").join(&desktop_id);
    let existing_desktop = read_optional(&desktop_path)?;
    let desktop_entry = desktop_entry(
        existing_desktop.as_deref(),
        &display_name,
        &exec_line,
        &mime_type,
    );
    let desktop_changed = existing_desktop.as_ref() != Some(&desktop_entry);
    if desktop_changed {
        write_atomically(&desktop_path, &desktop_entry, 0o666)?;
    }

    let mimeapps_path = config_home.join("mimeapps.list");
    let existing_mimeapps = read_optional(&mimeapps_path)?;
    let mimeapps_changed = if let Some(contents) =
        update_mimeapps(existing_mimeapps.as_deref(), &mime_type, &desktop_id)
    {
        write_atomically(&mimeapps_path, &contents, 0o666)?;
        true
    } else {
        false
    };

    Ok(desktop_changed || mimeapps_changed)
}

fn executable_stem(executable: &Path) -> String {
    executable
        .file_stem()
        .and_then(OsStr::to_str)
        .filter(|stem| !stem.is_empty())
        .unwrap_or("gpui-app")
        .to_owned()
}

const ENTRY_SUFFIX: &str = "-url-handler.desktop";

fn desktop_id_from_identity(id: &str) -> Result<String> {
    if id.is_empty()
        || id == "."
        || id.contains("..")
        || id.contains(['/', '\\', '\0'])
        || id.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        anyhow::bail!("{id:?} is not a valid desktop entry identifier");
    }
    Ok(format!("{id}{ENTRY_SUFFIX}"))
}

fn desktop_id_from_stem(stem: &str) -> String {
    let mut sanitized = String::with_capacity(stem.len());
    let mut prev_dash = false;
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            sanitized.push(ch);
            prev_dash = false;
        } else if !prev_dash && !sanitized.is_empty() {
            sanitized.push('-');
            prev_dash = true;
        }
    }
    let trimmed = sanitized.trim_matches(['.', '-']);
    let base = if trimmed.is_empty() {
        "gpui-app"
    } else {
        trimmed
    };
    format!("{base}{ENTRY_SUFFIX}")
}

fn escape_desktop_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_control() {
            continue;
        }
        if ch == '\\' {
            escaped.push_str("\\\\");
        } else {
            escaped.push(ch);
        }
    }
    let trimmed = escaped.trim();
    if trimmed.len() == escaped.len() {
        escaped
    } else {
        trimmed.to_owned()
    }
}

fn format_exec(executable: &Path) -> Result<String> {
    let executable = executable
        .to_str()
        .ok_or_else(|| anyhow!("executable path {executable:?} is not valid UTF-8"))?;
    if executable
        .chars()
        .any(|ch| matches!(ch, '\0' | '\r' | '\n'))
    {
        anyhow::bail!("executable path {executable:?} contains a control character");
    }

    let exec_arg = format_exec_arg(executable);
    let mut desktop_value = String::with_capacity(exec_arg.len() + 3);
    for ch in exec_arg.chars() {
        match ch {
            '\\' => desktop_value.push_str("\\\\"),
            '\t' => desktop_value.push_str("\\t"),
            _ => desktop_value.push(ch),
        }
    }
    desktop_value.push_str(" %u");
    Ok(desktop_value)
}

fn format_exec_arg(arg: &str) -> String {
    const RESERVED: &[char] = &[
        ' ', '\t', '"', '\'', '\\', '>', '<', '~', '|', '&', ';', '$', '*', '?', '#', '(', ')',
        '`', '=',
    ];
    let needs_quotes = arg.is_empty() || arg.contains(RESERVED);
    let mut out = String::with_capacity(arg.len() + 4);
    if needs_quotes {
        out.push('"');
    }
    for ch in arg.chars() {
        match ch {
            '%' => out.push_str("%%"),
            '"' | '`' | '$' | '\\' if needs_quotes => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    if needs_quotes {
        out.push('"');
    }
    out
}

/// The whole entry, which also names the schemes that the existing one has.
fn desktop_entry(existing: Option<&str>, name: &str, exec_line: &str, mime_type: &str) -> String {
    let mut mime_types: Vec<&str> = existing
        .into_iter()
        .flat_map(str::lines)
        .find_map(|line| line.strip_prefix("MimeType="))
        .into_iter()
        .flat_map(|types| types.split(';'))
        .filter(|entry| !entry.is_empty())
        .collect();
    if !mime_types.contains(&mime_type) {
        mime_types.push(mime_type);
    }
    let mime_types = mime_types.join(";");
    format!(
        "[Desktop Entry]\nType=Application\nName={name}\nExec={exec_line}\nMimeType={mime_types};\nNoDisplay=true\n"
    )
}

fn update_mimeapps(existing: Option<&str>, mime_type: &str, desktop_id: &str) -> Option<String> {
    let entry_line = format!("{mime_type}={desktop_id}");
    let Some(existing) = existing else {
        return Some(format!("[Default Applications]\n{entry_line}\n"));
    };

    let mut lines: Vec<String> = existing.lines().map(str::to_owned).collect();
    let mut changed = false;
    let mut saw_entry = false;

    if let Some((start, end)) = section_bounds(&lines, "[Default Applications]") {
        for line in &mut lines[(start + 1)..end] {
            let Some((key, value)) = split_entry(line) else {
                continue;
            };
            if key == mime_type {
                saw_entry = true;
                if value.trim() != desktop_id {
                    *line = entry_line.clone();
                    changed = true;
                }
            }
        }
        if !saw_entry {
            let insert_at = section_insert_index(&lines, start, end);
            lines.insert(insert_at, entry_line);
            changed = true;
        }
    } else {
        append_blank_separator(&mut lines);
        lines.push("[Default Applications]".to_owned());
        lines.push(entry_line);
        changed = true;
    }

    changed.then(|| join_lines(&lines))
}

fn section_bounds(lines: &[String], header: &str) -> Option<(usize, usize)> {
    let start = lines.iter().position(|line| line.trim() == header)?;
    let end = lines[(start + 1)..]
        .iter()
        .position(|line| is_section_header(line))
        .map_or(lines.len(), |offset| start + 1 + offset);
    Some((start, end))
}

fn section_insert_index(lines: &[String], start: usize, end: usize) -> usize {
    let mut insert_at = end;
    while insert_at > start + 1 && lines[insert_at - 1].trim().is_empty() {
        insert_at -= 1;
    }
    insert_at
}

fn append_blank_separator(lines: &mut Vec<String>) {
    if !lines.is_empty() && !lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.push(String::new());
    }
}

fn join_lines(lines: &[String]) -> String {
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn is_section_header(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with('[') && trimmed.ends_with(']')
}

fn split_entry(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
        return None;
    }
    let (key, value) = trimmed.split_once('=')?;
    Some((key.trim_end(), value))
}

pub(super) fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn resolve_write_target(path: &Path) -> Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..40 {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&current)?;
                current = if target.is_absolute() {
                    target
                } else {
                    match current.parent() {
                        Some(parent) => parent.join(target),
                        None => target,
                    }
                };
            }
            Ok(_) => return Ok(fs::canonicalize(&current).unwrap_or(current)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(current),
            Err(error) => return Err(error.into()),
        }
    }
    Err(anyhow!("too many levels of symbolic links resolving {path:?}"))
}

/// The umask removes bits of `mode`.
pub(super) fn write_atomically(path: &Path, contents: &str, mode: u32) -> Result<()> {
    // A link, as tools for dotfiles make, stays one.
    let target = resolve_write_target(path)?;
    let path = target.as_path();
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| anyhow!("path {path:?} has no parent directory"))?;
    fs::create_dir_all(parent)?;

    let temp_path = parent.join(format!(".gpui-{}.tmp", std::process::id()));
    fs::File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&temp_path)
        .and_then(|mut file| {
            file.write_all(contents.as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&temp_path, path))
        .inspect_err(|_| {
            let _ = fs::remove_file(&temp_path);
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    fn identity(identifier: &str, name: &str) -> AppIdentity {
        AppIdentity {
            identifier: identifier.to_owned(),
            name: name.to_owned(),
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let pid = std::process::id();
            let seq = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!("gpui-url-scheme-{label}-{pid}-{seq}"));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn data_home(&self) -> PathBuf {
            self.0.join("data")
        }

        fn config_home(&self) -> PathBuf {
            self.0.join("config")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn parse_desktop_exec(raw: &str) -> Vec<String> {
        let mut unescaped = String::new();
        let mut chars = raw.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next().unwrap() {
                    '\\' => unescaped.push('\\'),
                    's' => unescaped.push(' '),
                    't' => unescaped.push('\t'),
                    'n' => unescaped.push('\n'),
                    'r' => unescaped.push('\r'),
                    other => panic!("unexpected desktop escape: \\{other}"),
                }
            } else {
                unescaped.push(ch);
            }
        }

        let mut args = Vec::new();
        let mut current = String::new();
        let mut in_quotes = false;
        let mut has_token = false;
        let mut chars = unescaped.chars();
        while let Some(ch) = chars.next() {
            if in_quotes {
                match ch {
                    '"' => in_quotes = false,
                    '\\' => {
                        let escaped = chars.next().unwrap();
                        assert!(matches!(escaped, '"' | '`' | '$' | '\\'));
                        current.push(escaped);
                    }
                    _ => current.push(ch),
                }
            } else {
                match ch {
                    '"' => {
                        in_quotes = true;
                        has_token = true;
                    }
                    ' ' | '\t' => {
                        if has_token {
                            args.push(std::mem::take(&mut current));
                            has_token = false;
                        }
                    }
                    _ => {
                        has_token = true;
                        current.push(ch);
                    }
                }
            }
        }
        assert!(!in_quotes);
        if has_token {
            args.push(current);
        }
        args.into_iter().map(|arg| arg.replace("%%", "%")).collect()
    }

    #[test]
    fn registers_scheme_is_idempotent_and_updates_moved_executable() -> Result<()> {
        let dir = TempDir::new("basic");
        let data = dir.data_home();
        let config = dir.config_home();
        let identity = identity("org.telegram.desktop", "Telegram");

        let old_exe = Path::new("/opt/old/telegram");
        let new_exe = Path::new("/opt/new/telegram");

        assert!(register_in("TG", Some(&identity), old_exe, &data, &config)?);
        assert!(!register_in(
            "tg",
            Some(&identity),
            old_exe,
            &data,
            &config
        )?);

        let desktop_path = data.join("applications/org.telegram.desktop-url-handler.desktop");
        let mimeapps_path = config.join("mimeapps.list");
        assert_eq!(
            fs::read_to_string(&desktop_path)?,
            "[Desktop Entry]\nType=Application\nName=Telegram\nExec=/opt/old/telegram %u\nMimeType=x-scheme-handler/tg;\nNoDisplay=true\n"
        );
        assert_eq!(
            fs::read_to_string(&mimeapps_path)?,
            "[Default Applications]\nx-scheme-handler/tg=org.telegram.desktop-url-handler.desktop\n"
        );

        assert!(register_in("tg", Some(&identity), new_exe, &data, &config)?);
        assert_eq!(
            fs::read_to_string(&desktop_path)?,
            "[Desktop Entry]\nType=Application\nName=Telegram\nExec=/opt/new/telegram %u\nMimeType=x-scheme-handler/tg;\nNoDisplay=true\n"
        );
        assert!(!register_in(
            "tg",
            Some(&identity),
            new_exe,
            &data,
            &config
        )?);
        Ok(())
    }

    #[test]
    fn schemes_share_one_entry_and_other_files_stay() -> Result<()> {
        let dir = TempDir::new("preserve");
        let data = dir.data_home();
        let config = dir.config_home();
        let identity = identity("com.example.App", "Example");

        let installed_path = data.join("applications/com.example.App.desktop");
        let installed = "[Desktop Entry]\nName=Example\nIcon=example\nExec=wrapper app %U\n";
        fs::create_dir_all(installed_path.parent().unwrap())?;
        fs::write(&installed_path, installed)?;

        // Some keep this file elsewhere and link to it.
        let mimeapps_path = config.join("mimeapps.list");
        let linked_path = dir.0.join("dotfiles-mimeapps.list");
        fs::create_dir_all(&config)?;
        fs::write(
            &linked_path,
            "[Default Applications]\ntext/plain=editor.desktop\nx-scheme-handler/second=other.desktop\n\n[Added Associations]\ntext/plain=editor.desktop;\n\n[Removed Associations]\nimage/png=viewer.desktop;\n",
        )?;
        std::os::unix::fs::symlink(&linked_path, &mimeapps_path)?;

        let exe = Path::new("/opt/example/app");
        assert!(register_in("second", Some(&identity), exe, &data, &config)?);
        assert!(register_in("FIRST", Some(&identity), exe, &data, &config)?);
        for scheme in ["first", "second"] {
            assert!(!register_in(scheme, Some(&identity), exe, &data, &config)?);
        }

        assert_eq!(fs::read_to_string(&installed_path)?, installed);
        assert_eq!(
            fs::read_to_string(data.join("applications/com.example.App-url-handler.desktop"))?,
            "[Desktop Entry]\nType=Application\nName=Example\nExec=/opt/example/app %u\nMimeType=x-scheme-handler/second;x-scheme-handler/first;\nNoDisplay=true\n"
        );
        assert!(mimeapps_path.is_symlink());
        assert_eq!(
            fs::read_to_string(&linked_path)?,
            "[Default Applications]\ntext/plain=editor.desktop\nx-scheme-handler/second=com.example.App-url-handler.desktop\nx-scheme-handler/first=com.example.App-url-handler.desktop\n\n[Added Associations]\ntext/plain=editor.desktop;\n\n[Removed Associations]\nimage/png=viewer.desktop;\n"
        );
        Ok(())
    }

    #[test]
    fn escapes_special_characters_in_executable_path() -> Result<()> {
        let dir = TempDir::new("escape");
        let data = dir.data_home();
        let config = dir.config_home();
        let exe = Path::new("/opt/My $App \"1\"\\`bin%2/run");

        assert!(register_in("myapp", None, exe, &data, &config)?);
        let desktop = fs::read_to_string(data.join("applications/run-url-handler.desktop"))?;
        let raw_exec = desktop
            .lines()
            .find_map(|line| line.strip_prefix("Exec="))
            .unwrap();
        assert!(raw_exec.contains("bin%%2"), "{raw_exec}");
        assert_eq!(
            parse_desktop_exec(raw_exec),
            vec!["/opt/My $App \"1\"\\`bin%2/run", "%u"]
        );

        let spaced = Path::new("/opt/My App");
        assert!(register_in("spaced", None, spaced, &data, &config)?);
        let spaced_desktop =
            fs::read_to_string(data.join("applications/My-App-url-handler.desktop"))?;
        let spaced_exec = spaced_desktop
            .lines()
            .find_map(|line| line.strip_prefix("Exec="))
            .unwrap();
        assert_eq!(parse_desktop_exec(spaced_exec), vec!["/opt/My App", "%u"]);
        Ok(())
    }

    #[test]
    fn rejects_invalid_inputs_without_creating_files() {
        let dir = TempDir::new("invalid");
        let data = dir.data_home();
        let config = dir.config_home();
        let exe = Path::new("/opt/app");

        for invalid in ["", ".txt", "1st", "a b", "a/b", r"a\b", "myapp:", "мой"] {
            assert!(
                register_in(invalid, None, exe, &data, &config).is_err(),
                "{invalid:?}"
            );
        }
        for bad_id in ["..", ".", "../evil", "a/b", r"a\b", "a\0b", "a b", "a\nb"] {
            let identity = identity(bad_id, "App");
            assert!(
                register_in("tg", Some(&identity), exe, &data, &config).is_err(),
                "{bad_id:?}"
            );
        }
        for bad_exe in ["/opt/a\nb", "/opt/a\rb", "/opt/a\0b"] {
            assert!(
                register_in("tg", None, Path::new(bad_exe), &data, &config).is_err(),
                "{bad_exe:?}"
            );
        }
        assert!(!data.exists());
        assert!(!config.exists());
    }

    #[test]
    fn schemes_registered_at_once_all_stay() {
        let dir = TempDir::new("at-once");
        let data = dir.data_home();
        let config = dir.config_home();
        let schemes: Vec<String> = (0..16).map(|index| format!("scheme{index}")).collect();
        std::thread::scope(|threads| {
            for scheme in &schemes {
                threads.spawn(|| register_in(scheme, None, Path::new("/opt/app"), &data, &config));
            }
        });
        for scheme in &schemes {
            let changed = register_in(scheme, None, Path::new("/opt/app"), &data, &config);
            assert!(!changed.unwrap(), "{scheme} is lost");
        }
    }

    #[test]
    fn adds_the_section_of_default_apps() -> Result<()> {
        let dir = TempDir::new("missing-section");
        let data = dir.data_home();
        let config = dir.config_home();
        let identity = identity("dev.zed.Zed", "Zed");

        let mimeapps_path = config.join("mimeapps.list");
        fs::create_dir_all(&config)?;
        fs::write(
            &mimeapps_path,
            "[Added Associations]\ntext/plain=a.desktop;",
        )?;

        let exe = Path::new("/usr/bin/zed");
        assert!(register_in("zed", Some(&identity), exe, &data, &config)?);
        assert_eq!(
            fs::read_to_string(&mimeapps_path)?,
            "[Added Associations]\ntext/plain=a.desktop;\n\n[Default Applications]\nx-scheme-handler/zed=dev.zed.Zed-url-handler.desktop\n"
        );
        Ok(())
    }

    #[test]
    fn resolves_xdg_dirs_per_spec() -> Result<()> {
        assert_eq!(
            resolve_xdg_dir(
                "XDG_DATA_HOME",
                Some(OsStr::new("/custom/data")),
                Some(OsStr::new("/home/user")),
                ".local/share",
            )?,
            Path::new("/custom/data")
        );
        for ignored in [
            None,
            Some(OsStr::new("")),
            Some(OsStr::new("relative/data")),
        ] {
            assert_eq!(
                resolve_xdg_dir(
                    "XDG_DATA_HOME",
                    ignored,
                    Some(OsStr::new("/home/user")),
                    ".local/share",
                )?,
                Path::new("/home/user/.local/share")
            );
        }
        assert!(resolve_xdg_dir("XDG_CONFIG_HOME", None, None, ".config").is_err());
        assert!(
            resolve_xdg_dir(
                "XDG_CONFIG_HOME",
                Some(OsStr::new("rel")),
                Some(OsStr::new("rel-home")),
                ".config",
            )
            .is_err()
        );
        Ok(())
    }
    #[test]
    fn write_atomically_preserves_dangling_relative_symlink() {
        let dir = TempDir::new("dangling-symlink");
        let dotfiles = dir.0.join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        let linked = dotfiles.join("mimeapps.list");
        let link = dir.0.join("mimeapps.list");
        std::os::unix::fs::symlink(Path::new("dotfiles/mimeapps.list"), &link).unwrap();

        write_atomically(&link, "hello", 0o600).unwrap();

        assert!(link.is_symlink());
        assert_eq!(fs::read_to_string(&linked).unwrap(), "hello");
    }

    #[test]
    fn write_atomically_rejects_symlink_loop() {
        let dir = TempDir::new("symlink-loop");
        let a = dir.0.join("a");
        let b = dir.0.join("b");
        std::os::unix::fs::symlink(&b, &a).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();

        let err = write_atomically(&a, "hello", 0o600).unwrap_err();
        assert!(err.to_string().contains("symbolic links"));
        assert!(a.is_symlink());
    }

}
