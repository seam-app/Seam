//! The origin mark: what tells the system that a program came from another computer, so that
//! it asks before running it. Seam sets it on programs that a *drag* brings (a paste does not
//! mark, as before).
//!
//! **Windows** writes the alternate data stream `Zone.Identifier` with `ZoneId=3`, the
//! Internet zone, which is the mark browsers leave on a download. With it the system asks
//! before it runs the file ("Open File - Security Warning"), SmartScreen checks it, PowerShell
//! under the `RemoteSigned` policy refuses an unsigned script, and Office opens a document in
//! Protected View. Zone 3 and not 1 (intranet): only zones 3 and 4 make the system ask.
//! The stream: <https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fscc/6e3f7352-d11c-4d76-8c39-2516a9df36e8>;
//! the zones: <https://learn.microsoft.com/en-us/previous-versions/windows/internet-explorer/ie-developer/platform-apis/ms537175(v=vs.85)>.
//!
//! **macOS** sets the extended attribute `com.apple.quarantine` to `0081;<time>;Seam;`, the
//! form browsers write for a download that the user has not opened yet. Gatekeeper then checks
//! the program at its first opening and asks. Apple documents the attribute's meaning through
//! `quarantinePropertiesKey`
//! (<https://developer.apple.com/documentation/foundation/urlresourcekey/quarantinepropertieskey>)
//! but not this text form. Type-checked only: never run on a Mac.
//!
//! **Elsewhere**, and on a file system that keeps no such marks (FAT32, exFAT, many network
//! shares), there is no mark. That never fails a copy.

use std::io;
use std::path::Path;

/// File names the system runs, installs or mounts when they are opened. Lower case.
const PROGRAM_EXTENSIONS: &[&str] = &[
    // Windows executables and what loads as one.
    "exe", "com", "scr", "pif", "cpl", "dll", "ocx", "sys", "drv", "msc", "gadget",
    // Installers and packages.
    "msi", "msp", "mst", "msix", "msixbundle", "appx", "appxbundle", "appinstaller", "pkg", "mpkg",
    "deb", "rpm", "apk", "appimage", "flatpakref", "snap", "run",
    // Scripts that a double click or a shell runs.
    "bat", "cmd", "ps1", "psm1", "psd1", "ps1xml", "vbs", "vbe", "js", "jse", "wsf", "wsh", "hta",
    "reg", "jar", "py", "pyw", "pyz", "sh", "bash", "zsh", "csh", "ksh", "fish", "command", "tool",
    "pl", "rb", "php", "scpt", "applescript", "terminal",
    // Files that start something else when opened.
    "lnk", "url", "scf", "inf", "desktop", "application", "appref-ms", "settingcontent-ms", "chm",
    "library-ms", "search-ms", "xll", "wll", "xlam", "docm", "xlsm", "pptm", "dotm",
    // Disk images: the system mounts them and shows what is inside.
    "dmg", "iso", "img", "vhd", "vhdx", "sparseimage", "sparsebundle",
];

/// Folders that macOS shows and opens as one program. The folder itself and all it holds count.
const BUNDLE_EXTENSIONS: &[&str] = &[
    "app", "prefpane", "saver", "kext", "qlgenerator", "workflow", "action", "appex", "plugin",
    "bundle", "framework", "xpc", "scptd", "osax", "mdimporter", "component",
];

/// Characters that Windows drops from the end of a name, or that are not shown: a name is
/// judged as the system will read it, not as it is spelt.
fn ignored_at_end(c: char) -> bool {
    c == '.'
        || c.is_whitespace()
        || c.is_control()
        || matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
}

/// The extension the system goes by, in lower case: of the part before any `:` (the rest names
/// an alternate stream of the same file), without trailing dots and spaces.
fn effective_extension(name: &str) -> Option<String> {
    let file = name.split(':').next().unwrap_or(name);
    let file = file.trim_end_matches(ignored_at_end);
    let (_, ext) = file.rsplit_once('.')?;
    let ext: String = ext.chars().filter(|c| !ignored_at_end(*c)).flat_map(char::to_lowercase).collect();
    // A name that is nothing but an extension (`.exe`, `.bat`, a folder `.app`) is run or
    // opened by it all the same.
    (!ext.is_empty()).then_some(ext)
}

fn has_extension_of(name: &str, list: &[&str]) -> bool {
    effective_extension(name).is_some_and(|ext| list.contains(&ext.as_str()))
}

/// Whether a file of this name is a program: see [`PROGRAM_EXTENSIONS`]. Only the last
/// extension counts, as for the system (`photo.jpg.exe` is one, `notes.exe.txt` is not), in
/// any letter case, with trailing dots and spaces ignored (`a.exe.` and `a.exe ` run as
/// `a.exe` on Windows) and without a stream name (`a.exe::$DATA`).
pub fn is_program_name(name: &str) -> bool {
    has_extension_of(name, PROGRAM_EXTENSIONS) || has_extension_of(name, BUNDLE_EXTENSIONS)
}

/// Whether the entry at this relative path gets the origin mark: a program file, a bundle
/// folder, or anything inside a bundle folder.
pub fn is_program_path(rel: &Path, is_dir: bool) -> bool {
    let names: Vec<String> =
        rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let Some((last, parents)) = names.split_last() else {
        return false;
    };
    if parents.iter().any(|name| has_extension_of(name, BUNDLE_EXTENSIONS)) {
        return true;
    }
    if is_dir {
        has_extension_of(last, BUNDLE_EXTENSIONS)
    } else {
        is_program_name(last)
    }
}

/// What Windows keeps in `Zone.Identifier` for a file from the Internet zone.
pub const ZONE_IDENTIFIER_TEXT: &str = "[ZoneTransfer]\r\nZoneId=3\r\n";

/// Mark the file or folder at `path` as come from another computer. `Ok(false)` when this
/// system or this file system keeps no such mark; that is not an error and the copy goes on.
pub fn mark_received(path: &Path) -> io::Result<bool> {
    mark(path)
}

#[cfg(windows)]
fn mark(path: &Path) -> io::Result<bool> {
    // Opening a stream of a file that is not there would create that file, empty.
    std::fs::symlink_metadata(path)?;
    let mut stream = path.as_os_str().to_os_string();
    stream.push(":Zone.Identifier");
    match std::fs::write(&stream, ZONE_IDENTIFIER_TEXT) {
        Ok(()) => Ok(true),
        // No alternate streams here (FAT32, exFAT, some shares): the name is refused.
        Err(err) if is_unsupported(&err) => Ok(false),
        Err(err) => Err(err),
    }
}

#[cfg(windows)]
fn is_unsupported(err: &io::Error) -> bool {
    // ERROR_INVALID_NAME, ERROR_NOT_SUPPORTED, ERROR_INVALID_PARAMETER, ERROR_INVALID_FUNCTION.
    matches!(err.raw_os_error(), Some(123 | 50 | 87 | 1))
        || matches!(err.kind(), io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput)
}

#[cfg(target_os = "macos")]
fn mark(path: &Path) -> io::Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let value = format!("0081;{seconds:08x};Seam;");
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let rc = unsafe {
        libc::setxattr(
            c_path.as_ptr(),
            c"com.apple.quarantine".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        // No extended attributes on this file system.
        Some(libc::ENOTSUP | libc::EPERM | libc::EINVAL) => Ok(false),
        _ => Err(err),
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn mark(_path: &Path) -> io::Result<bool> {
    Ok(false)
}

/// The mark on `path`, as text, if it has one. For tests and diagnostics.
pub fn origin_mark(path: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        let mut stream = path.as_os_str().to_os_string();
        stream.push(":Zone.Identifier");
        std::fs::read_to_string(stream).ok()
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut buf = [0u8; 256];
        let n = unsafe {
            libc::getxattr(
                c_path.as_ptr(),
                c"com.apple.quarantine".as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate_and_sanitize_rel_path;
    use std::path::PathBuf;

    #[test]
    fn programs_scripts_installers_images_and_bundles_count_and_documents_do_not() {
        for name in [
            "setup.exe", "tool.com", "saver.scr", "old.pif", "panel.cpl", "lib.dll", "pack.msi",
            "app.msix", "run.bat", "run.cmd", "do.ps1", "do.vbs", "do.js", "do.wsf", "page.hta",
            "keys.reg", "tool.jar", "tool.py", "tool.sh", "tool.command", "link.lnk", "site.url",
            "disk.dmg", "disk.iso", "disk.vhdx", "inst.pkg", "inst.deb", "inst.rpm", "x.AppImage",
            "macro.docm", "macro.xlsm", "Thing.app", "Pane.prefPane", "launcher.desktop",
        ] {
            assert!(is_program_name(name), "{name}");
        }
        for name in [
            "photo.jpg", "notes.txt", "paper.pdf", "song.mp3", "film.mp4", "sheet.xlsx", "doc.docx",
            "archive.zip", "data.json", "README", ".bashrc", "exe", "page.html", ".txt", ".",
        ] {
            assert!(!is_program_name(name), "{name}");
        }
    }

    /// A sender cannot dodge the mark by the way it spells a name. Each name is judged as it
    /// arrives and as it is written to disk.
    #[test]
    fn name_tricks_do_not_dodge_the_mark() {
        for name in [
            "SETUP.EXE", "Setup.ExE", "photo.jpg.exe", "photo.jpg .exe", "report.pdf.scr",
            "a.exe.", "a.exe..", "a.exe ", "a.exe . .", "a.exe\t", "a.exe\u{200B}", "a.exe\u{202E}",
            "a.exe::$DATA", "a.exe:Zone.Identifier", "a.exe:hidden.txt", "a.e\u{200B}xe",
            "photo\u{202E}gpj.exe", "a.txt.EXE", "Thing.APP", "Thing.app ", "Thing.app.",
            // Nothing but an extension: the system runs these by it all the same.
            ".exe", ".EXE", ".bat", ".cmd", ".lnk", ".scr", ".exe.", " .exe", ".app", ".command",
        ] {
            assert!(is_program_name(name), "as sent: {name:?}");
            // What reaches the disk is the sanitised name. Where that is still a program for
            // the system, it is one for us; and it never names a stream or ends in a dot or
            // space, so the mark's own stream name cannot be confused.
            if let Ok(safe) = validate_and_sanitize_rel_path(name) {
                let on_disk = safe.to_string_lossy().into_owned();
                assert!(!on_disk.contains(':'), "{name:?} keeps a stream name: {on_disk:?}");
                assert!(!on_disk.ends_with(['.', ' ']), "{name:?} ends in a dot or space: {on_disk:?}");
                let runs = on_disk
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("scr") || ext.eq_ignore_ascii_case("app"));
                if runs {
                    assert!(is_program_path(&safe, false), "on disk: {on_disk:?}");
                }
            }
        }
        // The other way round: an earlier extension does not make a document a program.
        for name in ["notes.exe.txt", "a.exe_x", "exe.txt", "a.app.zip"] {
            assert!(!is_program_name(name), "{name}");
        }
    }

    #[test]
    fn a_bundle_is_marked_as_a_folder_with_everything_inside() {
        let p = |s: &str| PathBuf::from(s);
        assert!(is_program_path(&p("Thing.app"), true));
        assert!(is_program_path(&p("Thing.app/Contents"), true));
        assert!(is_program_path(&p("Thing.app/Contents/Info.plist"), false));
        assert!(is_program_path(&p("Folder/Thing.APP/Contents/MacOS/Thing"), false));
        assert!(is_program_path(&p("Folder/setup.exe"), false));
        // A plain folder is not a program, whatever it is called; nor is a document in one.
        assert!(!is_program_path(&p("Folder"), true));
        assert!(!is_program_path(&p("setup.exe"), true));
        assert!(!is_program_path(&p("Folder/notes.txt"), false));
        assert!(!is_program_path(&p(""), false));
    }

    #[test]
    fn the_mark_is_written_survives_the_move_to_the_final_name_and_never_fails_a_copy() {
        let dir = std::env::temp_dir().join(format!("seam-origin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let staged = dir.join("staged.exe");
        std::fs::write(&staged, b"not really a program").unwrap();

        let marked = mark_received(&staged).expect("a file system without marks is not an error");
        if marked {
            let text = origin_mark(&staged).expect("the mark can be read back");
            #[cfg(windows)]
            assert_eq!(text, ZONE_IDENTIFIER_TEXT);
            assert!(!text.is_empty());
            // The commit links the staged file under its final name and removes the staged one.
            let fin = dir.join("final.exe");
            std::fs::hard_link(&staged, &fin).unwrap();
            std::fs::remove_file(&staged).unwrap();
            assert_eq!(origin_mark(&fin), Some(text));
            assert_eq!(std::fs::read(&fin).unwrap(), b"not really a program");
        } else {
            assert_eq!(origin_mark(&staged), None);
        }
        // A file that is not there is an error for the caller to ignore, and marking does not
        // bring it into being.
        let missing = dir.join("missing.exe");
        assert!(mark_received(&missing).is_err() || !marked);
        assert!(!missing.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
