#[cfg(feature = "real-engine")]
use seam_daemon::diagnostics::Saved;

#[cfg(not(feature = "real-engine"))]
#[derive(serde::Serialize)]
pub(crate) struct Saved {
    path: String,
    files: usize,
    bytes: u64,
}

#[tauri::command]
pub(crate) async fn save_diagnostics() -> Result<Saved, &'static str> {
    #[cfg(feature = "real-engine")]
    {
        tauri::async_runtime::spawn_blocking(seam_daemon::diagnostics::save_diagnostics)
            .await
            .map_err(|_| "failed")?
    }
    #[cfg(not(feature = "real-engine"))]
    Ok(Saved {
        path: "Seam-logs/Seam-logs-20261224T120000Z.txt".into(),
        files: 4,
        bytes: 8192,
    })
}

#[tauri::command]
pub(crate) async fn show_diagnostics_folder() -> Result<(), &'static str> {
    #[cfg(feature = "real-engine")]
    {
        tauri::async_runtime::spawn_blocking(|| {
            seam_daemon::diagnostics::show_diagnostics_folder(open)
        })
        .await
        .map_err(|_| "failed")?
    }
    #[cfg(not(feature = "real-engine"))]
    Ok(())
}

// Quote even a path with only a comma so Explorer gets one folder argument.
// Preserve the original Windows string, doubling backslashes before the closing quote.
#[cfg(all(windows, any(feature = "real-engine", test)))]
fn explorer_argument(dir: &std::path::Path) -> Result<std::ffi::OsString, &'static str> {
    let bytes = dir.as_os_str().as_encoded_bytes();
    if bytes.contains(&b'"') {
        return Err("failed");
    }
    let mut arg = std::ffi::OsString::from("\"");
    arg.push(dir);
    for _ in bytes.iter().rev().take_while(|&&b| b == b'\\') {
        arg.push("\\");
    }
    arg.push("\"");
    Ok(arg)
}

#[cfg(all(windows, test))]
#[test]
fn explorer_argument_quotes_the_whole_folder() {
    for path in [r"C:\a,b", r"C:\a b", r"C:\Логи"] {
        assert_eq!(
            explorer_argument(path.as_ref()).unwrap(),
            std::ffi::OsString::from(format!("\"{path}\""))
        );
    }
    assert_eq!(
        explorer_argument(r"C:\a,b c\".as_ref()).unwrap(),
        r#""C:\a,b c\\""#
    );
    assert!(explorer_argument("bad\"path".as_ref()).is_err());
}

#[cfg(feature = "real-engine")]
fn open(dir: &std::path::Path) -> Result<(), &'static str> {
    use std::process::{Command, Stdio};
    #[cfg(windows)]
    let program = std::env::var_os("SystemRoot")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or("failed")?
        .join("explorer.exe");
    #[cfg(target_os = "macos")]
    let program = "/usr/bin/open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let program = "xdg-open";
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.raw_arg(explorer_argument(dir)?);
    }
    #[cfg(not(windows))]
    command.arg(dir);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "failed")?;
    // Explorer can remain alive after opening the window.
    std::thread::Builder::new()
        .spawn(move || {
            let _ = child.wait();
        })
        .map_err(|_| "failed")?;
    Ok(())
}

#[cfg(all(test, not(feature = "real-engine")))]
#[test]
fn mock_commands_return_fixed_relative_reply() {
    tauri::async_runtime::block_on(async {
        let saved = save_diagnostics().await.unwrap();
        assert_eq!(saved.path, "Seam-logs/Seam-logs-20261224T120000Z.txt");
        assert_eq!((saved.files, saved.bytes), (4, 8192));
        assert_eq!(show_diagnostics_folder().await, Ok(()));
    });
}
