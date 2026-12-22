//! What Linux desktops put on the clipboard, with no system calls: file lists, text encodings and
//! the choice between the formats an owner offers. Compiled and tested on every system.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{marks, ClipboardContent};

/// Selection targets Seam understands, by the names X clients use.
pub mod target {
    pub const TARGETS: &str = "TARGETS";
    pub const TIMESTAMP: &str = "TIMESTAMP";
    pub const UTF8_STRING: &str = "UTF8_STRING";
    pub const TEXT_PLAIN_UTF8: &str = "text/plain;charset=utf-8";
    pub const TEXT_PLAIN: &str = "text/plain";
    pub const STRING: &str = "STRING";
    pub const TEXT: &str = "TEXT";
    pub const TEXT_HTML: &str = "text/html";
    pub const IMAGE_PNG: &str = "image/png";
    pub const URI_LIST: &str = "text/uri-list";
    /// What GNOME Files, Nemo, Caja and Thunar read when pasting files.
    pub const GNOME_COPIED_FILES: &str = "x-special/gnome-copied-files";
    /// What Dolphin adds when files were cut, not copied.
    pub const KDE_CUT_SELECTION: &str = "application/x-kde-cutselection";
    /// What KeePassXC and KDE's own programs offer beside a password. Never content to read.
    pub const KDE_PASSWORD_HINT: &str = "x-kde-passwordManagerHint";
}

/// Every target Seam asks for or answers. The X11 backend has an atom for each.
pub const KNOWN_TARGETS: [&str; 13] = [
    target::TARGETS,
    target::TIMESTAMP,
    target::UTF8_STRING,
    target::TEXT_PLAIN_UTF8,
    target::TEXT_PLAIN,
    target::STRING,
    target::TEXT,
    target::TEXT_HTML,
    target::IMAGE_PNG,
    target::URI_LIST,
    target::GNOME_COPIED_FILES,
    target::KDE_CUT_SELECTION,
    target::KDE_PASSWORD_HINT,
];

/// One target Seam answers while it owns the clipboard: its name, the type of the answer, and
/// the bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteTarget {
    pub target: &'static str,
    pub kind: &'static str,
    pub bytes: Arc<Vec<u8>>,
}

/// Everything Seam offers for `content`, in the order of its `TARGETS` answer. With `private`,
/// the KDE hint that password managers offer beside a password is added: Klipper and the
/// clipboard managers that follow it then do not keep the content. X11 has no mark that every
/// desktop honours.
pub fn write_targets(content: &ClipboardContent, private: bool) -> Vec<WriteTarget> {
    let mut targets = Vec::new();
    let mut add = |target: &'static str, kind: &'static str, bytes: &Arc<Vec<u8>>| {
        targets.push(WriteTarget { target, kind, bytes: Arc::clone(bytes) });
    };
    let mut add_text = |text: &str| {
        let bytes = Arc::new(text.as_bytes().to_vec());
        add(target::UTF8_STRING, target::UTF8_STRING, &bytes);
        add(target::TEXT_PLAIN_UTF8, target::TEXT_PLAIN_UTF8, &bytes);
        add(target::TEXT_PLAIN, target::TEXT_PLAIN, &bytes);
        add(target::TEXT, target::UTF8_STRING, &bytes);
        add(target::STRING, target::STRING, &Arc::new(encode_latin1(text)));
    };
    match content {
        ClipboardContent::Text { plain, html } => {
            add_text(plain);
            if let Some(html) = html {
                add(target::TEXT_HTML, target::TEXT_HTML, &Arc::new(html.as_bytes().to_vec()));
            }
        }
        ClipboardContent::Image { png } => add(target::IMAGE_PNG, target::IMAGE_PNG, &Arc::new(png.clone())),
        ClipboardContent::Files { paths } => {
            add_text(&String::from_utf8_lossy(&format_paths_as_text(paths)));
            add(target::URI_LIST, target::URI_LIST, &Arc::new(format_uri_list(paths)));
            add(target::GNOME_COPIED_FILES, target::GNOME_COPIED_FILES, &Arc::new(format_gnome_copied_files(paths)));
        }
    }
    if private {
        add(target::KDE_PASSWORD_HINT, target::KDE_PASSWORD_HINT, &Arc::new(marks::KDE_HINT_SECRET.to_vec()));
    }
    targets
}

/// What to fetch from a clipboard owner, decided from the list of targets it offers. The order is
/// the one the Windows and macOS backends use: files, then an image, then text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadPlan {
    Files { target: &'static str },
    Image,
    /// `html` says whether to fetch `text/html` as well.
    Text { target: &'static str, html: bool },
}

pub fn plan_read(offered: &[&str]) -> Option<ReadPlan> {
    let has = |name: &str| offered.contains(&name);
    // A file manager offers both; a browser offering only `text/uri-list` for a link is text.
    if has(target::GNOME_COPIED_FILES) {
        return Some(ReadPlan::Files { target: target::GNOME_COPIED_FILES });
    }
    if has(target::URI_LIST) {
        return Some(ReadPlan::Files { target: target::URI_LIST });
    }
    if has(target::IMAGE_PNG) {
        return Some(ReadPlan::Image);
    }
    let text = [target::UTF8_STRING, target::TEXT_PLAIN_UTF8, target::STRING, target::TEXT_PLAIN, target::TEXT]
        .into_iter()
        .find(|name| has(name))?;
    Some(ReadPlan::Text { target: text, html: has(target::TEXT_HTML) })
}

/// If a file list turned out to hold no local files (a web link), what to read instead.
pub fn plan_read_without_files(offered: &[&str]) -> Option<ReadPlan> {
    let rest: Vec<&str> = offered
        .iter()
        .copied()
        .filter(|name| *name != target::GNOME_COPIED_FILES && *name != target::URI_LIST)
        .collect();
    plan_read(&rest)
}

fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(high * 16 + low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// A `file://` URI to a local path. `None` for other schemes and for other hosts.
fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.trim().strip_prefix("file://")?;
    // `file:///path`, or `file://localhost/path`; any other host is not this computer.
    let path = match rest.find('/') {
        Some(0) => rest,
        Some(slash) if rest[..slash].eq_ignore_ascii_case("localhost") => &rest[slash..],
        _ => return None,
    };
    let bytes = percent_decode(path);
    if bytes.contains(&0) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        Some(PathBuf::from(String::from_utf8(bytes).ok()?))
    }
}

fn path_to_file_uri(path: &Path) -> String {
    #[cfg(unix)]
    let bytes: Vec<u8> = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes: Vec<u8> = path.to_string_lossy().replace('\\', "/").into_bytes();
    let mut uri = String::from("file://");
    if bytes.first() != Some(&b'/') {
        uri.push('/');
    }
    for byte in bytes {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => uri.push(byte as char),
            other => uri.push_str(&format!("%{other:02X}")),
        }
    }
    uri
}

/// `text/uri-list` (RFC 2483): one URI per line, `#` lines are comments. Only local files count.
pub fn parse_uri_list(bytes: &[u8]) -> Vec<PathBuf> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(|line| line.trim_matches(|c: char| c == '\r' || c == '\0' || c.is_whitespace()))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(file_uri_to_path)
        .collect()
}

pub fn format_uri_list(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::new();
    for path in paths {
        out.push_str(&path_to_file_uri(path));
        out.push_str("\r\n");
    }
    out.into_bytes()
}

/// `x-special/gnome-copied-files`: the word `copy` or `cut`, then one URI per line.
pub fn parse_gnome_copied_files(bytes: &[u8]) -> Vec<PathBuf> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.lines().map(|line| line.trim_matches(|c: char| c == '\r' || c == '\0'));
    match lines.next() {
        Some("copy" | "cut") => lines.filter_map(file_uri_to_path).collect(),
        _ => Vec::new(),
    }
}

/// Always `copy`: pasting files that came from another computer must never delete anything.
pub fn format_gnome_copied_files(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::from("copy");
    for path in paths {
        out.push('\n');
        out.push_str(&path_to_file_uri(path));
    }
    out.into_bytes()
}

/// The plain-text form of a file list: one path per line, what a terminal or an editor pastes.
pub fn format_paths_as_text(paths: &[PathBuf]) -> Vec<u8> {
    paths.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>().join("\n").into_bytes()
}

fn strip_trailing_nul(text: &str) -> &str {
    text.trim_end_matches('\0')
}

/// Text of a selection. `STRING` is Latin-1 by definition; everything else Seam asks for is UTF-8.
pub fn decode_text(target_name: &str, bytes: &[u8]) -> String {
    let text = if target_name == target::STRING {
        bytes.iter().map(|&b| b as char).collect()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    strip_trailing_nul(&text).to_owned()
}

/// `text/html` of a selection. Chromium writes UTF-8; Firefox writes UTF-16 with a byte order
/// mark. Anything else is read as UTF-8.
pub fn decode_html(bytes: &[u8]) -> String {
    let utf16 = |little: bool| {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| if little { u16::from_le_bytes(pair) } else { u16::from_be_bytes(pair) })
            .collect();
        String::from_utf16_lossy(&units)
    };
    let text = match bytes {
        [0xFF, 0xFE, ..] => utf16(true),
        [0xFE, 0xFF, ..] => utf16(false),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    };
    strip_trailing_nul(&text).to_owned()
}

/// Text for a `STRING` requestor: Latin-1, with `?` for what it cannot hold.
pub fn encode_latin1(text: &str) -> Vec<u8> {
    text.chars().map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?')).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_win_over_an_image_and_an_image_over_text() {
        assert_eq!(
            plan_read(&["TARGETS", "text/uri-list", "x-special/gnome-copied-files", "UTF8_STRING"]),
            Some(ReadPlan::Files { target: target::GNOME_COPIED_FILES })
        );
        assert_eq!(plan_read(&["text/uri-list", "UTF8_STRING"]), Some(ReadPlan::Files { target: target::URI_LIST }));
        assert_eq!(plan_read(&["image/png", "text/html", "UTF8_STRING"]), Some(ReadPlan::Image));
        assert_eq!(
            plan_read(&["STRING", "UTF8_STRING", "text/html"]),
            Some(ReadPlan::Text { target: target::UTF8_STRING, html: true })
        );
        assert_eq!(plan_read(&["STRING"]), Some(ReadPlan::Text { target: target::STRING, html: false }));
        assert_eq!(plan_read(&["TARGETS", "TIMESTAMP", "image/bmp"]), None);
        assert_eq!(plan_read(&[]), None);
    }

    #[test]
    fn a_link_that_is_not_a_file_is_read_as_text() {
        let offered = ["text/uri-list", "UTF8_STRING", "text/html"];
        assert_eq!(parse_uri_list(b"https://example.org/a%20b\r\n"), Vec::<PathBuf>::new());
        assert_eq!(
            plan_read_without_files(&offered),
            Some(ReadPlan::Text { target: target::UTF8_STRING, html: true })
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_lists_round_trip_with_spaces_and_other_alphabets() {
        let paths = vec![
            PathBuf::from("/home/u/Documents/report final.pdf"),
            PathBuf::from("/tmp/звіт №1 (копія).txt"),
            PathBuf::from("/tmp/100%/a#b?c"),
        ];
        let uri_list = format_uri_list(&paths);
        let text = String::from_utf8(uri_list.clone()).unwrap();
        assert!(text.starts_with("file:///home/u/Documents/report%20final.pdf\r\n"), "{text}");
        assert!(text.contains("%D0%B7"), "non-ASCII is percent-encoded: {text}");
        assert!(text.contains("file:///tmp/100%25/a%23b%3Fc\r\n"), "{text}");
        assert_eq!(parse_uri_list(&uri_list), paths);

        let gnome = format_gnome_copied_files(&paths);
        assert!(gnome.starts_with(b"copy\nfile:///home/u/Documents/report%20final.pdf\nfile:///tmp/"));
        assert!(!gnome.ends_with(b"\n"));
        assert_eq!(parse_gnome_copied_files(&gnome), paths);
        assert_eq!(parse_gnome_copied_files(b"cut\nfile:///a\n"), vec![PathBuf::from("/a")]);
        assert_eq!(parse_gnome_copied_files(b"file:///a\n"), Vec::<PathBuf>::new(), "the first line is the verb");
    }

    #[cfg(unix)]
    #[test]
    fn uri_lists_skip_comments_other_hosts_and_broken_lines() {
        let list = b"# copied by a file manager\r\nfile:///a/b\r\n\r\nfile://localhost/c%20d\nfile://server/share/x\nhttp://x/y\nfile:///e%zz\n";
        assert_eq!(
            parse_uri_list(list),
            vec![PathBuf::from("/a/b"), PathBuf::from("/c d"), PathBuf::from("/e%zz")]
        );
        // A NUL can never be part of a path.
        assert_eq!(parse_uri_list(b"file:///a%00b\n"), Vec::<PathBuf>::new());
    }

    #[test]
    fn percent_decoding_leaves_a_stray_percent_alone() {
        assert_eq!(percent_decode("a%20b"), b"a b");
        assert_eq!(percent_decode("100%"), b"100%");
        assert_eq!(percent_decode("%4"), b"%4");
        assert_eq!(percent_decode("%zz%41"), b"%zzA");
    }

    #[test]
    fn text_is_decoded_by_what_the_target_promises() {
        assert_eq!(decode_text(target::UTF8_STRING, "привіт\0".as_bytes()), "привіт");
        assert_eq!(decode_text(target::STRING, &[b'c', b'a', b'f', 0xE9]), "café");
        assert_eq!(decode_text(target::TEXT_PLAIN_UTF8, &[b'a', 0xFF]), "a\u{FFFD}");
        assert_eq!(encode_latin1("café €"), vec![b'c', b'a', b'f', 0xE9, b' ', b'?']);
    }

    #[test]
    fn html_is_read_from_both_browsers() {
        let chromium = b"<meta http-equiv=\"content-type\" content=\"text/html; charset=utf-8\"><b>hi</b>";
        assert!(decode_html(chromium).ends_with("<b>hi</b>"));
        let mut firefox = vec![0xFF, 0xFE];
        firefox.extend("<b>привіт</b>".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode_html(&firefox), "<b>привіт</b>");
        let mut big_endian = vec![0xFE, 0xFF];
        big_endian.extend("<i>x</i>".encode_utf16().flat_map(u16::to_be_bytes));
        assert_eq!(decode_html(&big_endian), "<i>x</i>");
        assert_eq!(decode_html(&[0xEF, 0xBB, 0xBF, b'a', 0]), "a");
        assert_eq!(decode_html(b""), "");
    }

    fn offered(content: &ClipboardContent, private: bool) -> Vec<(&'static str, &'static str)> {
        write_targets(content, private).into_iter().map(|t| (t.target, t.kind)).collect()
    }

    /// The lists the X11 backend answers with. No X server is involved.
    #[test]
    fn ordinary_content_is_offered_as_before_and_private_content_adds_only_the_kde_hint() {
        let text = ClipboardContent::Text { plain: "caf\u{e9}".into(), html: Some("<b>x</b>".into()) };
        let plain = ClipboardContent::Text { plain: "a".into(), html: None };
        let image = ClipboardContent::Image { png: vec![1, 2, 3] };
        let files = ClipboardContent::Files { paths: vec![PathBuf::from("/a/b c")] };
        let text_targets = [
            ("UTF8_STRING", "UTF8_STRING"),
            ("text/plain;charset=utf-8", "text/plain;charset=utf-8"),
            ("text/plain", "text/plain"),
            ("TEXT", "UTF8_STRING"),
            ("STRING", "STRING"),
        ];
        let mut with_html = text_targets.to_vec();
        with_html.push(("text/html", "text/html"));
        assert_eq!(offered(&text, false), with_html);
        assert_eq!(offered(&plain, false), text_targets);
        assert_eq!(offered(&image, false), [("image/png", "image/png")]);
        let mut file_targets = text_targets.to_vec();
        file_targets.extend([("text/uri-list", "text/uri-list"), ("x-special/gnome-copied-files", "x-special/gnome-copied-files")]);
        assert_eq!(offered(&files, false), file_targets);

        let hint = ("x-kde-passwordManagerHint", "x-kde-passwordManagerHint");
        for content in [&text, &plain, &image, &files] {
            let ordinary = write_targets(content, false);
            let private = write_targets(content, true);
            assert!(!ordinary.iter().any(|t| t.target == hint.0), "no mark on ordinary content");
            assert_eq!(private[..ordinary.len()], ordinary[..], "the content is offered the same");
            assert_eq!(private.len(), ordinary.len() + 1);
            let mark = private.last().unwrap();
            assert_eq!((mark.target, mark.kind), hint);
            assert_eq!(mark.bytes.as_slice(), b"secret");
            assert!(marks::kde_hint_is_secret(Some(mark.bytes.as_slice())), "Seam reads its own mark as private");
            // The hint is never content to read.
            let names: Vec<&str> = private.iter().map(|t| t.target).collect();
            assert_eq!(plan_read(&names), plan_read(&names[..ordinary.len()]));
        }

        let utf8 = write_targets(&text, true);
        assert_eq!(utf8[0].bytes.as_slice(), "caf\u{e9}".as_bytes());
        assert_eq!(utf8[4].bytes.as_slice(), [b'c', b'a', b'f', 0xE9]);
        assert!(Arc::ptr_eq(&utf8[0].bytes, &utf8[3].bytes), "one copy of the text for its four names");
    }

    #[test]
    fn every_offered_target_has_a_known_name() {
        let contents = [
            ClipboardContent::Text { plain: "a".into(), html: Some("b".into()) },
            ClipboardContent::Image { png: vec![0] },
            ClipboardContent::Files { paths: vec![PathBuf::from("/a")] },
        ];
        for content in &contents {
            for offer in write_targets(content, true) {
                assert!(KNOWN_TARGETS.contains(&offer.target), "{}", offer.target);
                assert!(KNOWN_TARGETS.contains(&offer.kind), "{}", offer.kind);
            }
        }
    }

    #[test]
    fn files_as_text_are_one_path_per_line() {
        let paths = vec![PathBuf::from("/a/b c"), PathBuf::from("/d")];
        assert_eq!(format_paths_as_text(&paths), b"/a/b c\n/d");
    }
}
