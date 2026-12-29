use std::{
    ffi::OsStr,
    fs,
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, anyhow};
use parking_lot::Mutex;
use url::Url;

use super::url_scheme;

static FILES: Mutex<()> = Mutex::new(());

const XBEL_HEADER: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<xbel version=\"1.0\"\n\
      xmlns:bookmark=\"http://www.freedesktop.org/standards/desktop-bookmarks\"\n\
      xmlns:mime=\"http://www.freedesktop.org/standards/shared-mime-info\">\n";
const XBEL_CLOSE: &str = "</xbel>";
const FREEDESKTOP_OWNER: &str = "http://freedesktop.org";
const DEFAULT_APP_NAME: &str = "gpui";

/// Records `path` in the user's freedesktop.org `recently-used.xbel` file.
pub(crate) fn record(path: &Path, app_name: Option<&str>, app_path: Option<&Path>) -> Result<()> {
    let xbel_path = url_scheme::xdg_dir("XDG_DATA_HOME", ".local/share")
        .map(|data_home| data_home.join("recently-used.xbel"))?;
    let name = resolve_app_name(app_name, app_path);
    let exec = format_app_exec(app_path, &name);
    let now = format_rfc3339_utc(SystemTime::now());
    record_in(path, &name, &exec, &now, &xbel_path)
}

/// Records `path` in `xbel_path` using the supplied application metadata and RFC 3339 UTC timestamp.
pub(crate) fn record_in(
    path: &Path,
    app_name: &str,
    app_exec: &str,
    now_rfc3339: &str,
    xbel_path: &Path,
) -> Result<()> {
    let absolute = normalize_absolute_path(path)?;
    let uri = encode_file_uri(absolute.as_os_str().as_bytes())?;
    let mime_type = mime_type_for_path(&absolute);
    let clean_name = sanitize_xml_text(app_name);
    let clean_exec = sanitize_xml_text(app_exec);
    let clean_now = sanitize_xml_text(now_rfc3339);

    let _files = FILES.lock();
    let existing = url_scheme::read_optional(xbel_path)?;

    let updated = update_xbel(
        existing.as_deref(),
        &absolute,
        &uri,
        mime_type,
        &clean_name,
        &clean_exec,
        &clean_now,
    )?;

    // GTK also keeps this list from other users.
    url_scheme::write_atomically(xbel_path, &updated, 0o600)
}

fn normalize_absolute_path(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(anyhow!(
            "recent document path is empty or contains a NUL byte"
        ));
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        fs::canonicalize(path).or_else(|_| std::path::absolute(path))?
    };
    if !absolute.is_absolute() {
        return Err(anyhow!(
            "recent document path did not resolve to an absolute path"
        ));
    }
    Ok(absolute)
}

fn resolve_app_name(app_name: Option<&str>, app_path: Option<&Path>) -> String {
    if let Some(name) = app_name {
        let cleaned = sanitize_xml_text(name);
        if !cleaned.trim().is_empty() {
            return cleaned;
        }
    }
    if let Some(stem) = app_path.and_then(Path::file_stem) {
        let cleaned = sanitize_xml_text(&stem.to_string_lossy());
        if !cleaned.trim().is_empty() {
            return cleaned;
        }
    }
    DEFAULT_APP_NAME.to_string()
}

fn format_app_exec(app_path: Option<&Path>, fallback_name: &str) -> String {
    let raw = app_path
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| fallback_name.to_string());
    let cleaned = sanitize_xml_text(&raw);
    let program = if !cleaned.is_empty()
        && cleaned
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+'))
    {
        cleaned
    } else {
        shell_quote(&cleaned)
    };
    // GLib and KDE quote the whole command once more.
    shell_quote(&format!("{program} %u"))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Programs differ in which characters of a path they escape.
fn is_uri_of(uri: &str, path: &Path) -> bool {
    Url::parse(uri)
        .ok()
        .filter(|url| url.scheme() == "file")
        .and_then(|url| url.to_file_path().ok())
        .is_some_and(|file| file == path)
}

/// Escapes what `g_filename_to_uri` escapes, as GTK compares these URIs as text.
fn encode_file_uri(bytes: &[u8]) -> Result<String> {
    if bytes.is_empty() || bytes[0] != b'/' {
        return Err(anyhow!("file URI path must be absolute"));
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut uri = String::with_capacity("file://".len() + bytes.len());
    uri.push_str("file://");
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || b"!$&'()*+,-./:=@_~".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push('%');
            uri.push(HEX[(byte >> 4) as usize] as char);
            uri.push(HEX[(byte & 0x0F) as usize] as char);
        }
    }
    Ok(uri)
}

fn mime_type_for_path(path: &Path) -> &'static str {
    let Some(extension) = path.extension().and_then(OsStr::to_str) else {
        return "application/octet-stream";
    };
    match extension.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/vnd.microsoft.icon",
        "tif" | "tiff" => "image/tiff",
        "avif" => "image/avif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "opus" => "audio/opus",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "pdf" => "application/pdf",
        "txt" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "json" => "application/json",
        "xml" => "application/xml",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "rs" => "text/rust",
        "py" => "text/x-python",
        "c" | "h" => "text/x-csrc",
        "cpp" | "cc" | "cxx" => "text/x-c++src",
        "toml" => "application/toml",
        "yaml" | "yml" => "application/yaml",
        "rtf" => "application/rtf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "odp" => "application/vnd.oasis.opendocument.presentation",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "gz" | "tgz" => "application/gzip",
        "bz2" => "application/x-bzip2",
        "xz" => "application/x-xz",
        "zst" => "application/zstd",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        _ => "application/octet-stream",
    }
}

fn sanitize_xml_text(value: &str) -> String {
    value
        .chars()
        .filter(|&ch| ch >= ' ' && ch != '\x7F')
        .collect()
}

fn escape_xml_attr(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            ch if ch >= ' ' && ch != '\x7F' => escaped.push(ch),
            _ => {}
        }
    }
    escaped
}

fn unescape_xml_attr(value: &str) -> String {
    let mut unescaped = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(amp) = rest.find('&') {
        unescaped.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        let Some(semi) = after_amp.find(';') else {
            unescaped.push('&');
            rest = after_amp;
            continue;
        };
        let entity = &after_amp[..semi];
        match entity {
            "amp" => unescaped.push('&'),
            "lt" => unescaped.push('<'),
            "gt" => unescaped.push('>'),
            "quot" => unescaped.push('"'),
            "apos" => unescaped.push('\''),
            _ => {
                let decoded = entity
                    .strip_prefix("#x")
                    .filter(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                    .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                    .or_else(|| {
                        entity
                            .strip_prefix('#')
                            .filter(|dec| !dec.is_empty() && dec.bytes().all(|b| b.is_ascii_digit()))
                            .and_then(|dec| dec.parse::<u32>().ok())
                    })
                    .and_then(char::from_u32);
                if let Some(ch) = decoded {
                    unescaped.push(ch);
                } else {
                    unescaped.push('&');
                    unescaped.push_str(entity);
                    unescaped.push(';');
                }
            }
        }
        rest = &after_amp[semi + 1..];
    }
    unescaped.push_str(rest);
    unescaped
}

fn format_rfc3339_utc(time: SystemTime) -> String {
    let total_seconds = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format_unix_seconds_rfc3339(total_seconds)
}

fn format_unix_seconds_rfc3339(total_seconds: u64) -> String {
    let days = (total_seconds / 86_400) as i64;
    let time_of_day = total_seconds % 86_400;
    let hour = time_of_day / 3_600;
    let minute = (time_of_day % 3_600) / 60;
    let second = time_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn update_xbel(
    existing: Option<&str>,
    path: &Path,
    uri: &str,
    mime_type: &str,
    app_name: &str,
    app_exec: &str,
    now_rfc3339: &str,
) -> Result<String> {
    let Some(xml) = existing.filter(|contents| !contents.is_empty()) else {
        let mut out = String::from(XBEL_HEADER);
        out.push_str(&format_bookmark_element(
            uri,
            mime_type,
            app_name,
            app_exec,
            now_rfc3339,
        ));
        out.push_str(XBEL_CLOSE);
        out.push('\n');
        return Ok(out);
    };

    let (xbel_start, xbel_open_end) = find_opening_tag(xml, 0, "xbel")
        .ok_or_else(|| invalid_xbel("missing <xbel> root element"))?;
    let (xbel_close_start, _) = find_closing_tag(xml, xbel_open_end, "xbel")
        .ok_or_else(|| invalid_xbel("missing </xbel> closing tag"))?;

    let mut out = String::with_capacity(xml.len() + 512);
    let open_tag = &xml[xbel_start..xbel_open_end];
    out.push_str(&xml[..xbel_open_end - 1]);
    if get_attr(open_tag, "xmlns:bookmark").is_none() {
        out.push_str(r#" xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks""#);
    }
    if get_attr(open_tag, "xmlns:mime").is_none() {
        out.push_str(r#" xmlns:mime="http://www.freedesktop.org/standards/shared-mime-info""#);
    }
    out.push('>');

    let mut cursor = xbel_open_end;
    while let Some((bm_start, bm_open_end)) = find_opening_tag(xml, cursor, "bookmark") {
        if bm_start >= xbel_close_start {
            break;
        }
        let open_tag = &xml[bm_start..bm_open_end];
        let self_closing = is_self_closing_tag(open_tag);
        let (bm_end, body_range) = if self_closing {
            (bm_open_end, None)
        } else {
            let (close_start, close_end) = find_closing_tag(xml, bm_open_end, "bookmark")
                .ok_or_else(|| invalid_xbel("unclosed <bookmark> element"))?;
            if close_end > xbel_close_start {
                return Err(invalid_xbel("<bookmark> element extends past </xbel>"));
            }
            (close_end, Some(bm_open_end..close_start))
        };

        let is_same_file = get_attr(open_tag, "href")
            .is_some_and(|href| is_uri_of(&unescape_xml_attr(href), path));
        if is_same_file {
            let updated_bookmark = match body_range {
                Some(range) => update_bookmark_element(
                    open_tag,
                    &xml[range],
                    mime_type,
                    app_name,
                    app_exec,
                    now_rfc3339,
                )?,
                None => {
                    let added = get_attr(open_tag, "added")
                        .map(unescape_xml_attr)
                        .unwrap_or_else(|| now_rfc3339.to_string());
                    let mut out = String::new();
                    out.push_str(&format!(
                        "<bookmark href=\"{}\" added=\"{}\" modified=\"{}\" visited=\"{}\">\n",
                        escape_xml_attr(uri),
                        escape_xml_attr(&added),
                        escape_xml_attr(now_rfc3339),
                        escape_xml_attr(now_rfc3339),
                    ));
                    out.push_str(&format_info_block(
                        mime_type,
                        app_name,
                        app_exec,
                        now_rfc3339,
                    ));
                    out.push_str("  </bookmark>");
                    out
                }
            };

            out.push_str(&xml[xbel_open_end..bm_start]);
            out.push_str(&updated_bookmark);
            out.push_str(&xml[bm_end..]);
            return Ok(out);
        }

        cursor = bm_end;
    }

    let insertion_point = line_start_for_closing_tag(xml, xbel_close_start);
    out.push_str(&xml[xbel_open_end..insertion_point]);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format_bookmark_element(
        uri,
        mime_type,
        app_name,
        app_exec,
        now_rfc3339,
    ));
    out.push_str(&xml[insertion_point..]);
    Ok(out)
}

fn format_bookmark_element(
    uri: &str,
    mime_type: &str,
    app_name: &str,
    app_exec: &str,
    now_rfc3339: &str,
) -> String {
    let escaped_uri = escape_xml_attr(uri);
    let escaped_now = escape_xml_attr(now_rfc3339);
    format!(
        "  <bookmark href=\"{escaped_uri}\" added=\"{escaped_now}\" modified=\"{escaped_now}\" visited=\"{escaped_now}\">\n{}\
  </bookmark>\n",
        format_info_block(mime_type, app_name, app_exec, now_rfc3339),
    )
}

fn format_info_block(mime_type: &str, app_name: &str, app_exec: &str, now_rfc3339: &str) -> String {
    format!(
        "    <info>\n{}\
    </info>\n",
        format_metadata_block(mime_type, app_name, app_exec, now_rfc3339),
    )
}

fn format_metadata_block(
    mime_type: &str,
    app_name: &str,
    app_exec: &str,
    now_rfc3339: &str,
) -> String {
    format!(
        "      <metadata owner=\"{FREEDESKTOP_OWNER}\">\n\
        <mime:mime-type type=\"{}\"/>\n\
        <bookmark:applications>\n\
          {}\n\
        </bookmark:applications>\n\
      </metadata>\n",
        escape_xml_attr(mime_type),
        format_app_element(app_name, app_exec, now_rfc3339, 1),
    )
}

fn format_app_element(app_name: &str, app_exec: &str, now_rfc3339: &str, count: u64) -> String {
    format!(
        "<bookmark:application name=\"{}\" exec=\"{}\" modified=\"{}\" count=\"{count}\"/>",
        escape_xml_attr(app_name),
        escape_xml_attr(app_exec),
        escape_xml_attr(now_rfc3339),
    )
}

fn update_bookmark_element(
    open_tag: &str,
    body: &str,
    mime_type: &str,
    app_name: &str,
    app_exec: &str,
    now_rfc3339: &str,
) -> Result<String> {
    let escaped_now = escape_xml_attr(now_rfc3339);
    let mut updated_open = set_attr(open_tag, "modified", &escaped_now);
    updated_open = set_attr(&updated_open, "visited", &escaped_now);
    if get_attr(&updated_open, "added").is_none() {
        updated_open = set_attr(&updated_open, "added", &escaped_now);
    }

    let updated_body = update_bookmark_body(body, mime_type, app_name, app_exec, now_rfc3339)?;

    let mut out = String::with_capacity(updated_open.len() + updated_body.len() + 16);
    out.push_str(&updated_open);
    out.push_str(&updated_body);
    out.push_str("</bookmark>");
    Ok(out)
}

fn update_bookmark_body(
    body: &str,
    mime_type: &str,
    app_name: &str,
    app_exec: &str,
    now_rfc3339: &str,
) -> Result<String> {
    if let Some((meta_start, meta_open_end)) = find_freedesktop_metadata(body) {
        let meta_open = &body[meta_start..meta_open_end];
        if is_self_closing_tag(meta_open) {
            let mut out = String::with_capacity(body.len() + 256);
            out.push_str(&body[..meta_start]);
            out.push_str(
                format_metadata_block(mime_type, app_name, app_exec, now_rfc3339).trim_end(),
            );
            out.push_str(&body[meta_open_end..]);
            return Ok(out);
        }
        let (meta_close_start, _) = find_closing_tag(body, meta_open_end, "metadata")
            .ok_or_else(|| invalid_xbel("unclosed <metadata> element"))?;
        let meta_body = &body[meta_open_end..meta_close_start];
        let updated_meta_body =
            update_applications_in_metadata(meta_body, app_name, app_exec, now_rfc3339)?;
        let mut out = String::with_capacity(body.len() + 256);
        out.push_str(&body[..meta_open_end]);
        out.push_str(&updated_meta_body);
        out.push_str(&body[meta_close_start..]);
        return Ok(out);
    }

    if let Some((info_start, info_open_end)) = find_opening_tag(body, 0, "info") {
        let info_open = &body[info_start..info_open_end];
        if is_self_closing_tag(info_open) {
            let mut out = String::with_capacity(body.len() + 320);
            out.push_str(&body[..info_start]);
            out.push_str(format_info_block(mime_type, app_name, app_exec, now_rfc3339).trim_end());
            out.push_str(&body[info_open_end..]);
            return Ok(out);
        }
        let (info_close_start, _) = find_closing_tag(body, info_open_end, "info")
            .ok_or_else(|| invalid_xbel("unclosed <info> element"))?;
        let insertion_point = line_start_for_closing_tag(body, info_close_start);
        let mut out = String::with_capacity(body.len() + 320);
        out.push_str(&body[..insertion_point]);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format_metadata_block(
            mime_type,
            app_name,
            app_exec,
            now_rfc3339,
        ));
        out.push_str(&body[insertion_point..]);
        return Ok(out);
    }

    let mut out = String::with_capacity(body.len() + 384);
    out.push_str(body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format_info_block(
        mime_type,
        app_name,
        app_exec,
        now_rfc3339,
    ));
    out.push_str("  ");
    Ok(out)
}

fn update_applications_in_metadata(
    meta_body: &str,
    app_name: &str,
    app_exec: &str,
    now_rfc3339: &str,
) -> Result<String> {
    let Some((apps_start, apps_open_end)) = find_opening_tag(meta_body, 0, "bookmark:applications")
    else {
        let trimmed = meta_body.trim_end_matches([' ', '\t']);
        let trailing_indent = &meta_body[trimmed.len()..];
        let mut out = String::with_capacity(meta_body.len() + 256);
        out.push_str(trimmed);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("        <bookmark:applications>\n          ");
        out.push_str(&format_app_element(app_name, app_exec, now_rfc3339, 1));
        out.push_str("\n        </bookmark:applications>\n");
        out.push_str(trailing_indent);
        return Ok(out);
    };

    let apps_open = &meta_body[apps_start..apps_open_end];
    if is_self_closing_tag(apps_open) {
        let mut out = String::with_capacity(meta_body.len() + 160);
        out.push_str(&meta_body[..apps_start]);
        out.push_str("<bookmark:applications>\n          ");
        out.push_str(&format_app_element(app_name, app_exec, now_rfc3339, 1));
        out.push_str("\n        </bookmark:applications>");
        out.push_str(&meta_body[apps_open_end..]);
        return Ok(out);
    }

    let (apps_close_start, _) = find_closing_tag(meta_body, apps_open_end, "bookmark:applications")
        .ok_or_else(|| invalid_xbel("unclosed <bookmark:applications> element"))?;

    let mut cursor = apps_open_end;
    while let Some((app_start, app_open_end)) =
        find_opening_tag(meta_body, cursor, "bookmark:application")
    {
        if app_start >= apps_close_start {
            break;
        }
        let app_open = &meta_body[app_start..app_open_end];
        let self_closing = is_self_closing_tag(app_open);
        let app_end = if self_closing {
            app_open_end
        } else {
            let (_, close_end) = find_closing_tag(meta_body, app_open_end, "bookmark:application")
                .ok_or_else(|| invalid_xbel("unclosed <bookmark:application> element"))?;
            if close_end > apps_close_start {
                return Err(invalid_xbel(
                    "<bookmark:application> extends past </bookmark:applications>",
                ));
            }
            close_end
        };

        let matches_app = get_attr(app_open, "name")
            .is_some_and(|raw_name| unescape_xml_attr(raw_name) == app_name);
        if matches_app {
            let count = get_attr(app_open, "count")
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(0)
                .saturating_add(1);
            let mut updated_app = set_attr(app_open, "exec", &escape_xml_attr(app_exec));
            updated_app = set_attr(&updated_app, "modified", &escape_xml_attr(now_rfc3339));
            updated_app = set_attr(&updated_app, "count", &count.to_string());

            let mut out = String::with_capacity(meta_body.len() + 64);
            out.push_str(&meta_body[..app_start]);
            out.push_str(&updated_app);
            out.push_str(&meta_body[app_open_end..app_end]);
            out.push_str(&meta_body[app_end..]);
            return Ok(out);
        }

        cursor = app_end;
    }

    let insertion_point = line_start_for_closing_tag(meta_body, apps_close_start);
    let mut out = String::with_capacity(meta_body.len() + 160);
    out.push_str(&meta_body[..insertion_point]);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("          ");
    out.push_str(&format_app_element(app_name, app_exec, now_rfc3339, 1));
    out.push('\n');
    out.push_str(&meta_body[insertion_point..]);
    Ok(out)
}

fn find_freedesktop_metadata(xml: &str) -> Option<(usize, usize)> {
    let mut cursor = 0;
    while let Some((start, end)) = find_opening_tag(xml, cursor, "metadata") {
        let tag = &xml[start..end];
        if get_attr(tag, "owner").is_some_and(|owner| unescape_xml_attr(owner) == FREEDESKTOP_OWNER)
        {
            return Some((start, end));
        }
        cursor = end;
    }
    None
}

fn line_start_for_closing_tag(xml: &str, close_start: usize) -> usize {
    let line_start = xml[..close_start].rfind('\n').map_or(0, |idx| idx + 1);
    if xml[line_start..close_start]
        .bytes()
        .all(|byte| matches!(byte, b' ' | b'\t'))
    {
        line_start
    } else {
        close_start
    }
}

fn invalid_xbel(message: &str) -> anyhow::Error {
    anyhow!("recently-used.xbel: {message}")
}

fn is_tag_name_boundary(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
}

fn is_self_closing_tag(open_tag: &str) -> bool {
    open_tag
        .strip_suffix('>')
        .is_some_and(|inner| inner.trim_end().ends_with('/'))
}

fn find_tag_end(xml: &str, start: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut pos = start;
    let mut quote: Option<u8> = None;
    while pos < bytes.len() {
        let byte = bytes[pos];
        match quote {
            Some(q) if byte == q => quote = None,
            Some(_) => {}
            None if matches!(byte, b'"' | b'\'') => quote = Some(byte),
            None if byte == b'>' => return Some(pos + 1),
            None => {}
        }
        pos += 1;
    }
    None
}

fn find_opening_tag(xml: &str, start: usize, tag_name: &str) -> Option<(usize, usize)> {
    let bytes = xml.as_bytes();
    let mut pos = start;
    while let Some(offset) = xml[pos..].find('<') {
        let tag_start = pos + offset;
        let rest = &xml[tag_start..];
        if let Some(after_comment) = rest.strip_prefix("<!--") {
            let end = after_comment.find("-->")?;
            pos = tag_start + 4 + end + 3;
            continue;
        }
        if let Some(after_pi) = rest.strip_prefix("<?") {
            let end = after_pi.find("?>")?;
            pos = tag_start + 2 + end + 2;
            continue;
        }
        let after_lt = &rest[1..];
        if let Some(after_name) = after_lt.strip_prefix(tag_name)
            && after_name
                .as_bytes()
                .first()
                .copied()
                .is_some_and(is_tag_name_boundary)
        {
            let tag_end = find_tag_end(xml, tag_start)?;
            return Some((tag_start, tag_end));
        }
        pos = find_tag_end(xml, tag_start).unwrap_or(bytes.len());
    }
    None
}

fn find_closing_tag(xml: &str, start: usize, tag_name: &str) -> Option<(usize, usize)> {
    let bytes = xml.as_bytes();
    let mut pos = start;
    let mut depth = 0usize;
    while let Some(offset) = xml[pos..].find('<') {
        let tag_start = pos + offset;
        let rest = &xml[tag_start..];
        if let Some(after_comment) = rest.strip_prefix("<!--") {
            let end = after_comment.find("-->")?;
            pos = tag_start + 4 + end + 3;
            continue;
        }
        if let Some(after_pi) = rest.strip_prefix("<?") {
            let end = after_pi.find("?>")?;
            pos = tag_start + 2 + end + 2;
            continue;
        }
        if let Some(after_slash) = rest.strip_prefix("</") {
            if let Some(after_name) = after_slash.strip_prefix(tag_name)
                && after_name
                    .as_bytes()
                    .first()
                    .copied()
                    .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b'>'))
            {
                let tag_end = find_tag_end(xml, tag_start)?;
                if depth == 0 {
                    return Some((tag_start, tag_end));
                }
                depth -= 1;
                pos = tag_end;
                continue;
            }
        } else if let Some(after_name) = rest[1..].strip_prefix(tag_name)
            && after_name
                .as_bytes()
                .first()
                .copied()
                .is_some_and(is_tag_name_boundary)
        {
            let tag_end = find_tag_end(xml, tag_start)?;
            if !is_self_closing_tag(&xml[tag_start..tag_end]) {
                depth += 1;
            }
            pos = tag_end;
            continue;
        }
        pos = find_tag_end(xml, tag_start).unwrap_or(bytes.len());
    }
    None
}

fn find_attr_value_range(open_tag: &str, target: &str) -> Option<(usize, usize)> {
    let bytes = open_tag.as_bytes();
    let mut pos = 1;
    while pos < bytes.len() && !is_tag_name_boundary(bytes[pos]) {
        pos += 1;
    }
    while pos < bytes.len() {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= bytes.len() || matches!(bytes[pos], b'/' | b'>') {
            return None;
        }
        let name_start = pos;
        while pos < bytes.len()
            && !bytes[pos].is_ascii_whitespace()
            && !matches!(bytes[pos], b'=' | b'/' | b'>')
        {
            pos += 1;
        }
        let name = &open_tag[name_start..pos];
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if bytes.get(pos) != Some(&b'=') {
            return None;
        }
        pos += 1;
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let quote = match bytes.get(pos).copied() {
            Some(q @ (b'"' | b'\'')) => q,
            _ => return None,
        };
        let value_start = pos + 1;
        let value_end = open_tag[value_start..].find(quote as char)? + value_start;
        if name == target {
            return Some((value_start, value_end));
        }
        pos = value_end + 1;
    }
    None
}

fn get_attr<'a>(open_tag: &'a str, target: &str) -> Option<&'a str> {
    let (start, end) = find_attr_value_range(open_tag, target)?;
    Some(&open_tag[start..end])
}

fn set_attr(open_tag: &str, target: &str, escaped_value: &str) -> String {
    if let Some((start, end)) = find_attr_value_range(open_tag, target) {
        let mut out = String::with_capacity(open_tag.len() + escaped_value.len());
        out.push_str(&open_tag[..start]);
        out.push_str(escaped_value);
        out.push_str(&open_tag[end..]);
        return out;
    }
    let insert_pos = if let Some(inner) = open_tag.strip_suffix('>') {
        let trimmed = inner.trim_end();
        trimmed.strip_suffix('/').map_or(inner.len(), str::len)
    } else {
        open_tag.len()
    };
    let mut out = String::with_capacity(open_tag.len() + target.len() + escaped_value.len() + 4);
    out.push_str(&open_tag[..insert_pos]);
    out.push(' ');
    out.push_str(target);
    out.push_str("=\"");
    out.push_str(escaped_value);
    out.push('"');
    out.push_str(&open_tag[insert_pos..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = env::temp_dir().join(format!(
                "gpui-recent-{name}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn creates_fresh_xbel_entry() {
        let dir = TestDir::new("fresh");
        let xbel = dir.path().join("share/recently-used.xbel");
        let doc = Path::new("/home/alice/report.pdf");

        record_in(
            doc,
            "Telegram",
            "telegram %u",
            "2026-12-25T16:37:00Z",
            &xbel,
        )
        .unwrap();

        let contents = fs::read_to_string(&xbel).unwrap();
        assert!(contents.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"));
        assert!(
            contents.contains(
                "xmlns:bookmark=\"http://www.freedesktop.org/standards/desktop-bookmarks\""
            )
        );
        assert!(
            contents
                .contains("xmlns:mime=\"http://www.freedesktop.org/standards/shared-mime-info\"")
        );
        assert!(contents.contains(
            "<bookmark href=\"file:///home/alice/report.pdf\" added=\"2026-12-25T16:37:00Z\" modified=\"2026-12-25T16:37:00Z\" visited=\"2026-12-25T16:37:00Z\">"
        ));
        assert!(contents.contains("<mime:mime-type type=\"application/pdf\"/>"));
        assert!(contents.contains(
            "<bookmark:application name=\"Telegram\" exec=\"telegram %u\" modified=\"2026-12-25T16:37:00Z\" count=\"1\"/>"
        ));
        assert!(contents.trim_end().ends_with("</xbel>"));

        let mode = fs::metadata(&xbel).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn updates_existing_bookmark_and_increments_count() {
        let dir = TestDir::new("update");
        let xbel = dir.path().join("recently-used.xbel");
        let doc = Path::new("/home/alice/notes.md");

        record_in(
            doc,
            "Telegram",
            "telegram %u",
            "2026-12-25T10:00:00Z",
            &xbel,
        )
        .unwrap();
        record_in(
            doc,
            "Telegram",
            "telegram %u",
            "2026-12-25T12:34:56Z",
            &xbel,
        )
        .unwrap();

        let contents = fs::read_to_string(&xbel).unwrap();
        assert_eq!(contents.matches("<bookmark ").count(), 1);
        assert_eq!(contents.matches("<bookmark:application ").count(), 1);
        assert!(contents.contains("added=\"2026-12-25T10:00:00Z\""));
        assert!(contents.contains("modified=\"2026-12-25T12:34:56Z\""));
        assert!(contents.contains("visited=\"2026-12-25T12:34:56Z\""));
        assert!(contents.contains("count=\"2\""));
        assert!(contents.contains("<mime:mime-type type=\"text/markdown\"/>"));
    }

    #[test]
    fn preserves_unrelated_bookmarks_applications_and_groups() {
        let dir = TestDir::new("preserve");
        let xbel = dir.path().join("recently-used.xbel");
        let existing = r#"<?xml version="1.0" encoding="UTF-8"?>
<xbel version="1.0"
      xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks"
      xmlns:mime="http://www.freedesktop.org/standards/shared-mime-info">
  <!-- comment mentioning </xbel> and <bookmark href="file:///fake"> -->
  <bookmark href="file:///home/alice/other.png" added="2025-01-01T00:00:00Z" modified="2025-01-02T00:00:00Z" visited="2025-01-03T00:00:00Z">
    <info>
      <metadata owner="http://freedesktop.org">
        <mime:mime-type type="image/png"/>
        <bookmark:groups>
          <bookmark:group>Graphics</bookmark:group>
        </bookmark:groups>
        <bookmark:applications>
          <bookmark:application name="GIMP" exec="gimp %u" modified="2025-01-02T00:00:00Z" count="5"/>
        </bookmark:applications>
      </metadata>
    </info>
  </bookmark>
  <bookmark href="file:///home/alice/shared.txt" added="2025-02-01T00:00:00Z" modified="2025-02-01T00:00:00Z" visited="2025-02-01T00:00:00Z">
    <info>
      <metadata owner="http://freedesktop.org">
        <mime:mime-type type="text/plain"/>
        <bookmark:groups>
          <bookmark:group>Work</bookmark:group>
        </bookmark:groups>
        <bookmark:applications>
          <bookmark:application name="Nautilus" exec="nautilus %u" modified="2025-02-01T00:00:00Z" count="3"/>
        </bookmark:applications>
      </metadata>
    </info>
  </bookmark>
</xbel>
"#;
        fs::write(&xbel, existing).unwrap();

        record_in(
            Path::new("/home/alice/shared.txt"),
            "Telegram",
            "telegram %u",
            "2026-12-25T16:37:00Z",
            &xbel,
        )
        .unwrap();

        let contents = fs::read_to_string(&xbel).unwrap();
        assert!(
            contents.contains(
                "<!-- comment mentioning </xbel> and <bookmark href=\"file:///fake\"> -->"
            )
        );
        assert!(contents.contains("href=\"file:///home/alice/other.png\""));
        assert!(contents.contains("<bookmark:group>Graphics</bookmark:group>"));
        assert!(contents.contains("<bookmark:application name=\"GIMP\" exec=\"gimp %u\" modified=\"2025-01-02T00:00:00Z\" count=\"5\"/>"));
        assert!(contents.contains("<bookmark:group>Work</bookmark:group>"));
        assert!(contents.contains("<bookmark:application name=\"Nautilus\" exec=\"nautilus %u\" modified=\"2025-02-01T00:00:00Z\" count=\"3\"/>"));
        assert!(contents.contains("<bookmark:application name=\"Telegram\" exec=\"telegram %u\" modified=\"2026-12-25T16:37:00Z\" count=\"1\"/>"));
        assert_eq!(contents.matches("</bookmark>").count(), 2);
    }

    #[test]
    fn encodes_uris_and_escapes_xml_attributes() {
        let dir = TestDir::new("escape");
        let xbel = dir.path().join("recently-used.xbel");
        let doc = Path::new("/tmp/a b/café#1?2%3&4'5\"6<7>8.txt");

        record_in(
            doc,
            "My & 'Cool' \"App\" <1>",
            "'my app' %u",
            "2026-12-25T16:37:00Z",
            &xbel,
        )
        .unwrap();

        let contents = fs::read_to_string(&xbel).unwrap();
        assert!(contents.contains(
            "href=\"file:///tmp/a%20b/caf%C3%A9%231%3F2%253&amp;4&apos;5%226%3C7%3E8.txt\""
        ));
        assert!(contents.contains("name=\"My &amp; &apos;Cool&apos; &quot;App&quot; &lt;1&gt;\""));
        assert!(contents.contains("exec=\"&apos;my app&apos; %u\""));

        record_in(
            doc,
            "My & 'Cool' \"App\" <1>",
            "'my app' %u",
            "2026-12-25T17:00:00Z",
            &xbel,
        )
        .unwrap();

        let updated = fs::read_to_string(&xbel).unwrap();
        assert_eq!(updated.matches("<bookmark ").count(), 1);
        assert!(updated.contains("count=\"2\""));
    }

    #[test]
    fn rejects_invalid_paths_and_malformed_xbel_without_clobbering() {
        let dir = TestDir::new("invalid");
        let xbel = dir.path().join("recently-used.xbel");

        assert!(
            record_in(
                Path::new(""),
                "App",
                "app %u",
                "2026-12-25T00:00:00Z",
                &xbel
            )
            .is_err()
        );
        assert!(
            record_in(
                OsStr::from_bytes(b"/tmp/bad\0file.txt").as_ref(),
                "App",
                "app %u",
                "2026-12-25T00:00:00Z",
                &xbel,
            )
            .is_err()
        );
        assert!(!xbel.exists());

        let broken = "<xbel version=\"1.0\"><bookmark href=\"file:///tmp/a.txt\">";
        fs::write(&xbel, broken).unwrap();
        assert!(
            record_in(
                Path::new("/tmp/b.txt"),
                "App",
                "app %u",
                "2026-12-25T00:00:00Z",
                &xbel,
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(&xbel).unwrap(), broken);
    }

    #[test]
    fn formats_rfc3339_timestamps_across_calendar_boundaries() {
        assert_eq!(format_unix_seconds_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_unix_seconds_rfc3339(951_782_400),
            "2000-02-29T00:00:00Z"
        );
        assert_eq!(
            format_unix_seconds_rfc3339(1_709_164_799),
            "2024-02-28T23:59:59Z"
        );
        assert_eq!(
            format_unix_seconds_rfc3339(1_709_164_800),
            "2024-02-29T00:00:00Z"
        );
        assert_eq!(
            format_unix_seconds_rfc3339(1_798_216_620),
            "2026-12-25T16:37:00Z"
        );
        assert_eq!(
            format_unix_seconds_rfc3339(4_107_542_400),
            "2100-03-01T00:00:00Z"
        );
    }

    #[test]
    fn formats_app_exec_safely() {
        assert_eq!(
            format_app_exec(Some(Path::new("/usr/bin/telegram-desktop")), "Telegram"),
            "'telegram-desktop %u'"
        );
        assert_eq!(
            format_app_exec(Some(Path::new("/opt/My App/app's bin")), "Fallback"),
            r"''\''app'\''\'\'''\''s bin'\'' %u'"
        );
        assert_eq!(format_app_exec(None, "Telegram"), "'Telegram %u'");
    }

    #[test]
    fn handles_existing_bookmark_without_applications_block() {
        let dir = TestDir::new("no-apps");
        let xbel = dir.path().join("recently-used.xbel");
        let existing = r#"<?xml version="1.0" encoding="UTF-8"?>
<xbel version="1.0"
      xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks"
      xmlns:mime="http://www.freedesktop.org/standards/shared-mime-info">
  <bookmark href="file:///tmp/plain.txt" added="2026-01-01T00:00:00Z" modified="2026-01-01T00:00:00Z" visited="2026-01-01T00:00:00Z">
    <info>
      <metadata owner="http://example.com/other">
        <custom/>
      </metadata>
    </info>
  </bookmark>
</xbel>
"#;
        fs::write(&xbel, existing).unwrap();

        record_in(
            Path::new("/tmp/plain.txt"),
            "Telegram",
            "telegram %u",
            "2026-12-25T16:37:00Z",
            &xbel,
        )
        .unwrap();

        let contents = fs::read_to_string(&xbel).unwrap();
        assert!(contents.contains("<metadata owner=\"http://example.com/other\">"));
        assert!(contents.contains("<custom/>"));
        assert!(contents.contains("<metadata owner=\"http://freedesktop.org\">"));
        assert!(contents.contains("count=\"1\""));
    }

    #[test]
    fn preserves_symlink_to_xbel() {
        let dir = TestDir::new("symlink");
        let real_path = dir.path().join("dotfiles/recently-used.xbel");
        let link_path = dir.path().join("share/recently-used.xbel");
        fs::create_dir_all(real_path.parent().unwrap()).unwrap();
        fs::create_dir_all(link_path.parent().unwrap()).unwrap();
        fs::write(&real_path, "").unwrap();
        symlink(&real_path, &link_path).unwrap();

        record_in(
            Path::new("/home/alice/linked.pdf"),
            "Telegram",
            "telegram %u",
            "2026-12-25T16:37:00Z",
            &link_path,
        )
        .unwrap();

        assert!(
            fs::symlink_metadata(&link_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let contents = fs::read_to_string(&real_path).unwrap();
        assert!(contents.contains("href=\"file:///home/alice/linked.pdf\""));
        let mode = fs::metadata(&real_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn finds_a_file_whose_uri_is_escaped_in_another_way() {
        for name in ["report%20(1).pdf", "report%20%281%29.pdf"] {
            let dir = TestDir::new("escaped");
            let xbel = dir.path().join("recently-used.xbel");
            let record = |document: &str| {
                let now = "2026-12-25T16:37:00Z";
                record_in(Path::new(document), "Telegram", "'telegram %u'", now, &xbel).unwrap();
                fs::read_to_string(&xbel).unwrap()
            };
            let contents = record("/home/alice/report (1).pdf");
            assert!(contents.contains("file:///home/alice/report%20(1).pdf"));
            fs::write(&xbel, contents.replace("report%20(1).pdf", name)).unwrap();
            let contents = record("/home/alice/report (1).pdf");
            assert_eq!(contents.matches("<bookmark ").count(), 1);
            assert!(contents.contains(name) && contents.contains("count=\"2\""));
            let contents = record("/home/alice/report 1.pdf");
            assert_eq!(contents.matches("<bookmark ").count(), 2);
        }
    }

    #[test]
    fn serializes_concurrent_records() {
        let dir = TestDir::new("concurrent");
        let xbel = dir.path().join("recently-used.xbel");
        thread::scope(|scope| {
            for index in 0..6 {
                let xbel_ref = &xbel;
                scope.spawn(move || {
                    let doc = PathBuf::from(format!("/home/alice/file-{index}.txt"));
                    record_in(
                        &doc,
                        "Telegram",
                        "telegram %u",
                        "2026-12-25T16:37:00Z",
                        xbel_ref,
                    )
                    .unwrap();
                });
            }
        });

        let contents = fs::read_to_string(&xbel).unwrap();
        for index in 0..6 {
            assert!(contents.contains(&format!("href=\"file:///home/alice/file-{index}.txt\"")));
        }
        assert_eq!(contents.matches("<bookmark ").count(), 6);
    }

    #[test]
    fn ignores_non_file_uri_schemes_when_matching_paths() {
        assert!(!is_uri_of("trash:///tmp/a.txt", Path::new("/tmp/a.txt")));
        assert!(is_uri_of("file:///tmp/a.txt", Path::new("/tmp/a.txt")));
    }

    #[test]
    fn update_xbel_adds_missing_namespaces_without_duplicating_existing() {
        let bare = r#"<xbel version="1.0"></xbel>"#;
        let updated = update_xbel(
            Some(bare),
            Path::new("/tmp/a.txt"),
            "file:///tmp/a.txt",
            "text/plain",
            "Telegram",
            "telegram",
            "2026-12-29T00:00:00Z",
        )
        .unwrap();
        let (_, end) = find_opening_tag(&updated, 0, "xbel").unwrap();
        let root = &updated[..end];
        assert_eq!(
            get_attr(root, "xmlns:bookmark"),
            Some("http://www.freedesktop.org/standards/desktop-bookmarks")
        );
        assert_eq!(
            get_attr(root, "xmlns:mime"),
            Some("http://www.freedesktop.org/standards/shared-mime-info")
        );
        assert_eq!(updated.matches("xmlns:bookmark=").count(), 1);
        assert_eq!(updated.matches("xmlns:mime=").count(), 1);

        for partial in [
            r#"<xbel version="1.0" xmlns:bookmark="http://example.invalid/custom"></xbel>"#,
            r#"<xbel version="1.0" xmlns:bookmark="http://example.invalid/custom"><bookmark href="file:///tmp/a.txt"/></xbel>"#,
        ] {
            let updated_partial = update_xbel(
                Some(partial),
                Path::new("/tmp/a.txt"),
                "file:///tmp/a.txt",
                "text/plain",
                "Telegram",
                "telegram",
                "2026-12-29T00:00:00Z",
            )
            .unwrap();
            assert_eq!(updated_partial.matches("xmlns:bookmark=").count(), 1);
            assert!(updated_partial.contains("http://example.invalid/custom"));
            assert_eq!(updated_partial.matches("xmlns:mime=").count(), 1);
            assert_eq!(updated_partial.matches("<bookmark ").count(), 1);
            assert!(updated_partial.contains("<bookmark:application "));
        }
        let updated_twice = update_xbel(
            Some(&updated),
            Path::new("/tmp/b.txt"),
            "file:///tmp/b.txt",
            "text/plain",
            "Telegram",
            "telegram",
            "2026-12-29T00:00:01Z",
        )
        .unwrap();
        assert_eq!(updated_twice.matches("xmlns:bookmark=").count(), 1);
        assert_eq!(updated_twice.matches("xmlns:mime=").count(), 1);
    }

    #[test]
    fn unescape_xml_rejects_invalid_numeric_char_refs() {
        assert_eq!(unescape_xml_attr("&#65;"), "A");
        assert_eq!(unescape_xml_attr("&#x41;"), "A");
        assert_eq!(unescape_xml_attr("&#+65;"), "&#+65;");
        assert_eq!(unescape_xml_attr("&#x+41;"), "&#x+41;");
        assert_eq!(unescape_xml_attr("&#X41;"), "&#X41;");
    }

}
