//! What happened to an update that was started: the judgement after the restart, the small
//! `update-log.tsv` in the config folder, and where the running copy of Seam sits.
//!
//! Everything here is plain data and file work in a folder given by the caller, so it is tested
//! with temp folders. Nothing here holds a user name, a device name or a path: the log names the
//! kind of place the program runs from, never the place.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use semver::Version;
use serde::{Deserialize, Serialize};

/// The update log in the config folder. Tab-separated, one row per step of an update.
pub const LOG_FILE: &str = "update-log.tsv";
/// The log before it was last put aside for being full.
pub const PREVIOUS_LOG_FILE: &str = "update-log.previous.tsv";
const LOG_HEADER: &str = "unix_ms\tevent\tfrom\tto\trunning\texe\televated\tdetail\n";
/// An update writes two or three short rows, so this is years of updates.
const LOG_LIMIT_BYTES: u64 = 64 * 1024;

/// The page a person is sent to when Seam could not update itself.
const RELEASES_PAGE: &str = "https://github.com/seam-app/Seam/releases";

/// Why an update that was started is not the running version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FailureReason {
    /// The installer was started (or the new files were put in place) and Seam closed, but the
    /// version that runs now is still the old one.
    NotApplied,
    /// The installer could not be started at all. Seam came back by itself to say so.
    LaunchFailed,
}

/// Why Windows did not let the installer run, as a word for the UI and the log.
///
/// Read from the error number of the refused start. 4551 is the number Smart App Control and
/// other application-control policies answer with; the numbers next to it belong to the same
/// family. It becomes `smartAppControl` when this computer has Smart App Control switched on
/// (see [`BlockCode::with_smart_app_control`]). The others say what kind of refusal it was, not
/// which product.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BlockCode {
    /// Windows Smart App Control refused the installer because it has no publisher signature.
    /// Windows offers no per-file way past it, and Seam looks for none. The installed version
    /// keeps working; a signed installer is what ends this.
    SmartAppControl,
    /// An application-control (code integrity) policy refused the file, on a computer where
    /// Smart App Control is not what enforces it (a policy of an organisation, for example).
    AppControl,
    /// Security software reported the file as harmful or removed it.
    Antivirus,
    /// A policy set on this computer forbids starting programs from here.
    Policy,
    /// Access was denied without a more exact reason. Often security software.
    AccessDenied,
    /// Anything else: see the error number in `update-log.tsv`.
    Other,
}

impl BlockCode {
    /// From the error number of a start that Windows refused.
    pub fn from_os_error(code: Option<i32>) -> Self {
        match code {
            // ERROR_SYSTEM_INTEGRITY_*: 4551 is "An Application Control policy has blocked this file".
            Some(4550..=4599) => Self::AppControl,
            // ERROR_VIRUS_INFECTED, ERROR_VIRUS_DELETED.
            Some(225 | 226) => Self::Antivirus,
            // ERROR_ACCESS_DISABLED_BY_POLICY, ERROR_ACCESS_DISABLED_WEBBLADE(_TAMPER).
            Some(1260..=1262) => Self::Policy,
            // ERROR_ACCESS_DENIED.
            Some(5) => Self::AccessDenied,
            // The file was there a moment ago: something took it away.
            Some(2 | 3) => Self::Antivirus,
            _ => Self::Other,
        }
    }

    /// From the word saved in the restart marker and the log (`os-error-N` or a fixed word).
    pub fn from_detail(detail: &str) -> Self {
        Self::from_os_error(detail.strip_prefix("os-error-").and_then(|n| n.parse().ok()))
    }

    /// `SmartAppControl` instead of `AppControl` when Smart App Control enforces on this
    /// computer (`state` as [`parse_smart_app_control_state`] reads it: 1 is on).
    #[cfg_attr(not(all(windows, feature = "real-engine")), allow(dead_code))]
    pub fn with_smart_app_control(self, state: Option<u32>) -> Self {
        match (self, state) {
            (Self::AppControl, Some(1)) => Self::SmartAppControl,
            (other, _) => other,
        }
    }

    /// The sentence under the title of the update popover. It names no setting to switch off and
    /// offers another attempt only where one can help.
    pub fn message(self) -> &'static str {
        match self {
            Self::SmartAppControl => "Smart App Control, a Windows protection, didn't let the installer run because it is not signed yet. Trying again or downloading it by hand will not help on this computer. Seam keeps working on this version.",
            Self::AppControl => "An app control policy on this computer didn't let the installer run. Trying again will not help here. If an organization manages this computer, its administrator can help. Seam keeps working on this version.",
            Self::Antivirus => "Security software on this computer stopped the installer. You can try again later. Seam keeps working on this version.",
            Self::Policy => "A policy on this computer doesn't allow the installer to run. Trying again will not help here. If an organization manages this computer, its administrator can help. Seam keeps working on this version.",
            Self::AccessDenied => "Windows didn't let the installer start. You can try again or install it from the download page. Seam keeps working on this version.",
            Self::Other => "The installer couldn't start. You can try again or install it from the download page. Seam keeps working on this version.",
        }
    }
}

/// The state of Smart App Control from the output of
/// `reg query HKLM\SYSTEM\CurrentControlSet\Control\CI\Policy /v VerifiedAndReputablePolicyState`:
/// 0 off, 1 on, 2 evaluation. The value is not documented by Microsoft; when it is missing or
/// reads differently the answer is `None` and the refusal stays `appControl`.
#[cfg_attr(not(all(windows, feature = "real-engine")), allow(dead_code))]
pub fn parse_smart_app_control_state(reg_output: &str) -> Option<u32> {
    let line = reg_output
        .lines()
        .find(|line| line.contains("VerifiedAndReputablePolicyState"))?;
    let value = line.split_whitespace().last()?;
    u32::from_str_radix(value.strip_prefix("0x")?, 16).ok()
}

/// An update that did not take, as the UI gets it in `snapshot.update.failed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateFailure {
    /// The version that was being installed.
    pub to: String,
    pub reason: FailureReason,
    /// For `launchFailed`: what kind of refusal it was. `null` for `notApplied`.
    #[serde(default)]
    pub code: Option<BlockCode>,
    /// Where the running copy sits: see [`ExeKind::as_str`]. `"loose"` and `"programFiles"` mean
    /// the installer may have updated another copy than the one that runs.
    pub exe: String,
    /// The page with the installer of `to`, for installing it by hand.
    pub download_url: String,
}

/// The page with the installer of `version`. A version that does not parse gets the list of all
/// releases, so nothing from a damaged marker file ends up in an address.
pub fn download_page(version: &str) -> String {
    match Version::parse(version.trim().trim_start_matches('v')) {
        Ok(v) if v.pre.is_empty() => format!("{RELEASES_PAGE}/latest"),
        Ok(v) => format!("{RELEASES_PAGE}/tag/v{v}"),
        Err(_) => RELEASES_PAGE.to_string(),
    }
}

/// What the start after an update attempt found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// A newer version than the one that started the update runs now.
    Applied,
    /// The version that started the update still runs, and it was installing `to`.
    Failed { to: String, reason: FailureReason },
    /// Nothing to say: an older marker without a target, a version put back by hand, or a
    /// marker that says the running version was the target.
    Quiet,
}

/// Judges an update attempt from its marker and the version that runs now.
///
/// `launch_failed` is the marker's note that the installer could not be started.
pub fn judge_attempt(
    from: &str,
    to: Option<&str>,
    launch_failed: bool,
    current: &str,
) -> AttemptOutcome {
    let clean = |v: &str| v.trim().trim_start_matches('v').to_string();
    let (from, current) = (clean(from), clean(current));
    if from != current {
        // An older version than before was installed by hand: not an update, and not a failure.
        return match (Version::parse(&from), Version::parse(&current)) {
            (Ok(f), Ok(c)) if c < f => AttemptOutcome::Quiet,
            _ => AttemptOutcome::Applied,
        };
    }
    match to.map(clean) {
        Some(to) if !to.is_empty() && to != current => AttemptOutcome::Failed {
            to,
            reason: if launch_failed {
                FailureReason::LaunchFailed
            } else {
                FailureReason::NotApplied
            },
        },
        _ => AttemptOutcome::Quiet,
    }
}

/// The kind of place the running program sits in. This, not the path, goes to the log and the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExeKind {
    /// Windows: the installer's own folder for this user (`%LOCALAPPDATA%\Seam`).
    Default,
    /// Windows: another folder that an installer filled (it holds `uninstall.exe`).
    Custom,
    /// Windows: an installed copy under Program Files, which only an administrator can replace.
    ProgramFiles,
    /// Windows: a temporary folder.
    Temp,
    /// Windows: a program file with no installer next to it, such as a copy moved by hand or a
    /// development build. The installer updates the installed copy, not this one.
    Loose,
    /// macOS: an app in `/Applications`.
    Applications,
    /// Linux: an AppImage.
    AppImage,
    /// Anything else, or unknown.
    Other,
}

impl ExeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Custom => "custom",
            Self::ProgramFiles => "programFiles",
            Self::Temp => "temp",
            Self::Loose => "loose",
            Self::Applications => "applications",
            Self::AppImage => "appImage",
            Self::Other => "other",
        }
    }
}

/// The folders a Windows copy is judged against. Taken from the environment by
/// [`WindowsPlaces::from_env`]; tests give their own.
#[derive(Debug, Clone, Default)]
pub struct WindowsPlaces {
    /// `%LOCALAPPDATA%\Seam`: where the installer puts Seam when nothing says otherwise.
    pub default_dir: Option<PathBuf>,
    pub program_files: Vec<PathBuf>,
    pub temp: Option<PathBuf>,
}

impl WindowsPlaces {
    #[cfg_attr(not(all(windows, feature = "real-engine")), allow(dead_code))]
    pub fn from_env() -> Self {
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
        Self {
            default_dir: var("LOCALAPPDATA").map(|dir| dir.join(INSTALL_FOLDER)),
            program_files: ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
                .into_iter()
                .filter_map(var)
                .collect(),
            temp: Some(std::env::temp_dir()),
        }
    }
}

/// The folder name the installer uses (the product name).
const INSTALL_FOLDER: &str = "Seam";
/// The program file the installer writes and starts again after an update.
#[cfg(test)]
const MAIN_BINARY: &str = "seam-app.exe";
/// The file every installer run leaves next to the program.
const UNINSTALLER: &str = "uninstall.exe";

/// Windows paths compare without case. Both sides come from the same machine, so no more
/// normalising than that is tried: a path that differs in another way reads as another place.
fn same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str().to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase()
        == b.as_os_str().to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase()
}

fn is_under(path: &Path, root: &Path) -> bool {
    let path = path.as_os_str().to_string_lossy().to_lowercase();
    let root = root.as_os_str().to_string_lossy().to_lowercase();
    let root = root.trim_end_matches(['\\', '/']);
    !root.is_empty()
        && path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with(['\\', '/']))
}

/// Where a Windows copy of Seam sits.
pub fn classify_windows_exe(exe: &Path, places: &WindowsPlaces) -> ExeKind {
    let Some(dir) = exe.parent() else {
        return ExeKind::Other;
    };
    let installed = dir.join(UNINSTALLER).is_file();
    if places.temp.as_deref().is_some_and(|temp| is_under(exe, temp)) {
        return ExeKind::Temp;
    }
    if !installed {
        return ExeKind::Loose;
    }
    if places.default_dir.as_deref().is_some_and(|d| same_path(dir, d)) {
        return ExeKind::Default;
    }
    if places.program_files.iter().any(|root| is_under(exe, root)) {
        return ExeKind::ProgramFiles;
    }
    ExeKind::Custom
}

/// The installer's arguments for an update, as `tauri-plugin-updater` 2.14.1 builds them for its
/// "passive" mode: `/P` (progress window only), `/UPDATE`, `/R` (start Seam again afterwards) and
/// `/ARGS` with the arguments Seam itself was started with.
#[cfg_attr(not(all(windows, feature = "real-engine")), allow(dead_code))]
pub fn installer_parameters(current_args: &[String]) -> String {
    let mut parts: Vec<String> = ["/P", "/UPDATE", "/R", "/ARGS"].map(String::from).to_vec();
    parts.extend(current_args.iter().map(|arg| escape_installer_arg(arg)));
    parts.join(" ")
}

/// One of Seam's own arguments as it is handed through the installer. The rules of the Windows
/// command line, and quotes also around an argument with `/`, which the installer would
/// otherwise read as one of its own switches (the same as the plugin does).
fn escape_installer_arg(arg: &str) -> String {
    let quote = arg.is_empty() || arg.contains([' ', '\t', '/']);
    let mut out = String::new();
    if quote {
        out.push('"');
    }
    let mut backslashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            backslashes += 1;
        } else {
            if c == '"' {
                // n backslashes before a quote become 2n+1.
                out.extend(std::iter::repeat_n('\\', backslashes + 1));
            }
            backslashes = 0;
        }
        out.push(c);
    }
    if quote {
        // n backslashes before the closing quote become 2n.
        out.extend(std::iter::repeat_n('\\', backslashes));
        out.push('"');
    }
    out
}

/// The installer on disk, held so that nothing can replace it before it runs.
#[cfg_attr(not(all(windows, feature = "real-engine")), allow(dead_code))]
#[derive(Debug)]
pub struct StagedInstaller {
    pub path: PathBuf,
    /// Open for reading without sharing write or delete access: while this lives, no other
    /// program can change, replace or remove the file.
    _hold: fs::File,
}

impl StagedInstaller {
    /// Lets go of the file and removes it with its folder: for an installer that will not run.
    /// Only the folder this module made is touched, and only if nothing else is in it.
    #[cfg_attr(not(all(windows, feature = "real-engine")), allow(dead_code))]
    pub fn discard(self) {
        let Self { path, _hold } = self;
        drop(_hold);
        let _ = fs::remove_file(&path);
        if let Some(dir) = path.parent() {
            let _ = fs::remove_dir(dir);
        }
    }
}

/// Removes the installers of earlier updates from `temp_root`: folders named
/// `Seam-...-updater-...` that hold nothing but `Seam-...-installer.exe` (the names this module
/// and the plugin use). The installer of the last update is still running when the new version
/// starts, so its folder is taken away here, before the next one is written. Anything that does
/// not look exactly like that, or is in use, is left alone.
#[cfg_attr(not(all(windows, feature = "real-engine")), allow(dead_code))]
pub fn remove_old_installers(temp_root: &Path) {
    let Ok(entries) = fs::read_dir(temp_root) else {
        return;
    };
    for dir in entries.flatten().map(|entry| entry.path()) {
        let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if !(name.starts_with("Seam-") && name.contains("-updater-") && dir.is_dir()) {
            continue;
        }
        let Ok(files) = fs::read_dir(&dir) else {
            continue;
        };
        let files: Vec<PathBuf> = files.flatten().map(|entry| entry.path()).collect();
        let only_installers = files.iter().all(|file| {
            let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
            file.is_file() && name.starts_with("Seam-") && name.ends_with("-installer.exe")
        });
        if only_installers {
            for file in &files {
                let _ = fs::remove_file(file);
            }
            let _ = fs::remove_dir(&dir);
        }
    }
}

/// Writes the installer whose signature was just checked into a new folder under `temp_root`,
/// then opens it so that it cannot be changed and makes sure the bytes on disk are still the
/// checked ones. What Windows is asked to run is therefore exactly what was verified.
#[cfg(windows)]
#[cfg_attr(not(feature = "real-engine"), allow(dead_code))]
pub fn stage_installer(temp_root: &Path, version: &str, bytes: &[u8]) -> std::io::Result<StagedInstaller> {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;

    let version: String = version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        .take(40)
        .collect();
    let dir = temp_root.join(format!("Seam-{version}-updater-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("Seam-{version}-installer.exe"));
    fs::write(&path, bytes)?;
    let mut hold = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(&path)?;
    let mut on_disk = Vec::with_capacity(bytes.len());
    hold.read_to_end(&mut on_disk)?;
    if on_disk != bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the installer changed on disk after it was written",
        ));
    }
    Ok(StagedInstaller { path, _hold: hold })
}

/// The installer as a process that Windows has accepted and that has not run yet.
///
/// Created suspended, with its real arguments. Application control, antivirus and policy checks
/// are made when a process is created, so a refusal (Smart App Control answers with error 4551)
/// arrives from [`SuspendedProcess::create`], while Seam is still whole. Nothing is bypassed: a
/// refusal is obeyed and reported. After Seam has shut down, [`SuspendedProcess::resume`] lets
/// this same process run; there is no second start that could be judged differently.
///
/// Dropping it without resuming ends the process, so no step in between (a failed shutdown, a
/// panic) can leave a frozen installer behind.
#[cfg(windows)]
#[cfg_attr(not(feature = "real-engine"), allow(dead_code))]
#[derive(Debug)]
pub struct SuspendedProcess {
    child: Option<std::process::Child>,
}

#[cfg(windows)]
#[cfg_attr(not(feature = "real-engine"), allow(dead_code))]
impl SuspendedProcess {
    /// Creates `program` with the command line `parameters` (taken as they are), suspended.
    ///
    /// This is `CreateProcessW` through the standard library. The plugin used `ShellExecuteW`
    /// with `SW_SHOW`; for a program file without a mark of the web that ends in the same
    /// `CreateProcessW`. No show-window request is passed here, so the installer's first window
    /// opens in its normal state, which is what `SW_SHOW` asked for.
    pub fn create(program: &Path, parameters: &str) -> std::io::Result<Self> {
        use std::os::windows::process::CommandExt;
        const CREATE_SUSPENDED: u32 = 0x0000_0004;

        let child = std::process::Command::new(program)
            .raw_arg(parameters)
            .creation_flags(CREATE_SUSPENDED)
            .spawn()?;
        Ok(Self { child: Some(child) })
    }

    /// The process id, for tests.
    #[cfg(test)]
    fn id(&self) -> u32 {
        self.child.as_ref().map_or(0, std::process::Child::id)
    }

    /// Lets the process run. On failure the process is ended and the error returned.
    pub fn resume(mut self) -> std::io::Result<std::process::Child> {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::ChildExt;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            /// Lowers the suspend count of a thread. Returns the count it had before, or
            /// `u32::MAX` on failure (see `GetLastError`).
            fn ResumeThread(thread: *mut std::ffi::c_void) -> u32;
        }

        let child = self.child.as_ref().expect("present until resumed or dropped");
        let thread = child.main_thread_handle().as_raw_handle();
        // SAFETY: `thread` is the handle of the child's first thread, owned by `child`, which
        // is alive for the whole call. `ResumeThread` reads nothing else.
        let previous = unsafe { ResumeThread(thread.cast()) };
        if previous == u32::MAX {
            // `self` is dropped here, which ends the process.
            return Err(std::io::Error::last_os_error());
        }
        Ok(self.child.take().expect("checked above"))
    }
}

#[cfg(windows)]
impl Drop for SuspendedProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// `os-error-N` for an error with a Windows error number, else its kind.
#[cfg_attr(not(all(windows, feature = "real-engine")), allow(dead_code))]
pub fn os_error_detail(err: &std::io::Error) -> String {
    match err.raw_os_error() {
        Some(code) => format!("os-error-{code}"),
        None => format!("io-{:?}", err.kind()),
    }
}

/// The arguments for starting Seam again after an update that could not be handed over: the
/// ones it has, without `--background`, so that the window with the message is shown.
#[cfg_attr(not(all(windows, feature = "real-engine")), allow(dead_code))]
pub fn restart_args(own_args: impl IntoIterator<Item = std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    own_args.into_iter().filter(|arg| arg != BACKGROUND_ARG).collect()
}

/// The argument Seam is started with at login: stay in the tray, show no window.
pub const BACKGROUND_ARG: &str = "--background";

/// Whether Seam starts without showing its window.
///
/// `was_hidden` is the marker's note that the window was hidden when the update was started;
/// `background` is `--background` on the command line; `failure` is an update that did not take.
///
/// A failed update never starts hidden because the window was hidden before: there is something
/// to read. `--background` still wins. After this change it comes from the login item only (the
/// restart after a failed hand-over drops it), and a window that opens by itself at every
/// sign-in until someone deals with it is worse than a message that waits: the failure stays in
/// `snapshot.update.failed` until it is dismissed, and the tray icon says so meanwhile.
pub fn starts_hidden(was_hidden: bool, background: bool, failure: bool) -> bool {
    background || (was_hidden && !failure)
}

/// Where the running copy sits, on the system this was built for.
pub fn current_exe_kind() -> ExeKind {
    let Ok(exe) = std::env::current_exe() else {
        return ExeKind::Other;
    };
    if cfg!(windows) {
        classify_windows_exe(&exe, &WindowsPlaces::from_env())
    } else if cfg!(target_os = "macos") {
        if exe.starts_with("/Applications") {
            ExeKind::Applications
        } else {
            ExeKind::Other
        }
    } else if std::env::var_os("APPIMAGE").is_some() {
        ExeKind::AppImage
    } else {
        ExeKind::Other
    }
}

/// One row of the update log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRow<'a> {
    /// `start`, `launch-failed`, `install-failed`, `applied` or `not-applied`.
    pub event: &'a str,
    /// The version that started the update.
    pub from: &'a str,
    /// The version being installed, or empty when the marker did not say.
    pub to: &'a str,
    /// The version of the program writing the row.
    pub running: &'a str,
    pub exe: ExeKind,
    /// Whether the program runs as administrator; `None` when it is not known at this point.
    pub elevated: Option<bool>,
    /// A fixed word or an error number. Never a path or a name.
    pub detail: &'a str,
}

/// A value as it may stand in a tab-separated row: one line, no tabs, nothing longer than a
/// version or an error word needs.
fn field(value: &str) -> String {
    let clean: String = value
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    if clean.is_empty() { "-".into() } else { clean }
}

/// Appends a row to `update-log.tsv` in `dir`. A full log is put aside once as
/// `update-log.previous.tsv`. Failures are ignored: the log must never stop an update.
pub fn append_log(dir: &Path, row: &LogRow<'_>) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let _ = append_log_at(dir, row, now, LOG_LIMIT_BYTES);
}

fn append_log_at(dir: &Path, row: &LogRow<'_>, unix_ms: u128, limit: u64) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = dir.join(LOG_FILE);
    if fs::metadata(&path).is_ok_and(|m| m.len() >= limit) {
        let previous = dir.join(PREVIOUS_LOG_FILE);
        let _ = fs::remove_file(&previous);
        fs::rename(&path, previous)?;
    }
    let mut file = fs::OpenOptions::new().create(true).append(true).open(&path)?;
    if file.metadata()?.len() == 0 {
        file.write_all(LOG_HEADER.as_bytes())?;
    }
    let elevated = match row.elevated {
        Some(true) => "1",
        Some(false) => "0",
        None => "-",
    };
    let line = format!(
        "{unix_ms}\t{}\t{}\t{}\t{}\t{}\t{elevated}\t{}\n",
        field(row.event),
        field(row.from),
        field(row.to),
        field(row.running),
        row.exe.as_str(),
        field(row.detail),
    );
    file.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("seam-update-{label}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A folder as an installer leaves it: the program and `uninstall.exe`.
    fn installed_copy(root: &Path, folder: &str) -> PathBuf {
        let dir = root.join(folder);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(MAIN_BINARY), b"program").unwrap();
        fs::write(dir.join(UNINSTALLER), b"uninstaller").unwrap();
        dir.join(MAIN_BINARY)
    }

    fn places(root: &Path) -> WindowsPlaces {
        WindowsPlaces {
            default_dir: Some(root.join("Local").join(INSTALL_FOLDER)),
            program_files: vec![root.join("Program Files")],
            temp: Some(root.join("Temp")),
        }
    }

    #[test]
    fn an_update_that_left_the_old_version_running_is_a_failure_and_nothing_else_is() {
        use AttemptOutcome::*;
        let failed = |reason| Failed { to: "0.8.6-beta.3".into(), reason };

        // The reported fault: beta.2 started the update to beta.3, closed, and beta.2 runs again.
        assert_eq!(
            judge_attempt("0.8.6-beta.2", Some("0.8.6-beta.3"), false, "0.8.6-beta.2"),
            failed(FailureReason::NotApplied)
        );
        // The installer could not be started and Seam came back by itself.
        assert_eq!(
            judge_attempt("0.8.6-beta.2", Some("0.8.6-beta.3"), true, "0.8.6-beta.2"),
            failed(FailureReason::LaunchFailed)
        );

        // An update that worked.
        assert_eq!(judge_attempt("0.8.6-beta.2", Some("0.8.6-beta.3"), false, "0.8.6-beta.3"), Applied);
        // A newer version than the target, installed by hand after a failed attempt.
        assert_eq!(judge_attempt("0.8.6-beta.2", Some("0.8.6-beta.3"), false, "0.8.6"), Applied);
        // An older version put back by hand: neither "updated" nor a failure.
        assert_eq!(judge_attempt("0.8.6-beta.2", Some("0.8.6-beta.3"), false, "0.8.5"), Quiet);
        assert_eq!(judge_attempt("0.8.6-beta.2", None, false, "0.8.5"), Quiet);

        // A marker of 0.8.6-beta.3 and older has no target: it says nothing about a failure.
        assert_eq!(judge_attempt("0.8.5", None, false, "0.8.5"), Quiet);
        assert_eq!(judge_attempt("0.8.5", None, false, "0.8.6"), Applied);
        // A damaged target is not a failure either.
        assert_eq!(judge_attempt("0.8.5", Some(""), false, "0.8.5"), Quiet);
        assert_eq!(judge_attempt("0.8.5", Some("0.8.5"), false, "0.8.5"), Quiet);
        // Versions that do not parse still compare as text.
        assert_eq!(judge_attempt("old", Some("new"), false, "new"), Applied);
        assert_eq!(judge_attempt("v0.8.5", Some("0.8.6"), false, "0.8.5 "), Failed {
            to: "0.8.6".into(),
            reason: FailureReason::NotApplied,
        });
    }

    #[test]
    fn the_download_page_is_built_from_a_checked_version_only() {
        assert_eq!(download_page("0.8.6"), "https://github.com/seam-app/Seam/releases/latest");
        assert_eq!(
            download_page("0.8.6-beta.3"),
            "https://github.com/seam-app/Seam/releases/tag/v0.8.6-beta.3"
        );
        assert_eq!(download_page("v0.8.6-beta.3"), download_page("0.8.6-beta.3"));
        // Nothing from a damaged marker reaches the address.
        for bad in ["", "../../evil", "0.8.6/../../x", "0.8.6?x=1", "latest"] {
            assert_eq!(download_page(bad), "https://github.com/seam-app/Seam/releases", "{bad:?}");
        }
    }

    #[test]
    fn the_running_copy_is_named_by_the_kind_of_place_it_sits_in() {
        let root = temp_dir("kind");
        let places = places(&root);

        let default = installed_copy(&root.join("Local"), INSTALL_FOLDER);
        assert_eq!(classify_windows_exe(&default, &places), ExeKind::Default);

        let custom = installed_copy(&root, "Tools With Space");
        assert_eq!(classify_windows_exe(&custom, &places), ExeKind::Custom);

        let machine = installed_copy(&root.join("Program Files"), INSTALL_FOLDER);
        assert_eq!(classify_windows_exe(&machine, &places), ExeKind::ProgramFiles);

        // A program file with no installer next to it.
        let loose_dir = root.join("Downloads");
        fs::create_dir_all(&loose_dir).unwrap();
        fs::write(loose_dir.join(MAIN_BINARY), b"program").unwrap();
        assert_eq!(classify_windows_exe(&loose_dir.join(MAIN_BINARY), &places), ExeKind::Loose);

        let temp = installed_copy(&root.join("Temp"), "x");
        assert_eq!(classify_windows_exe(&temp, &places), ExeKind::Temp);

        // A folder whose name only starts like Program Files is not under it.
        let near = installed_copy(&root, "Program Files Old");
        assert_eq!(classify_windows_exe(&near, &places), ExeKind::Custom);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_installer_gets_the_arguments_the_plugin_gave_it() {
        // What `tauri-plugin-updater` 2.14.1 passes in passive mode: with no arguments of Seam's
        // own, and with the one Seam is started with at login.
        assert_eq!(installer_parameters(&[]), "/P /UPDATE /R /ARGS");
        assert_eq!(
            installer_parameters(&["--background".into()]),
            "/P /UPDATE /R /ARGS --background"
        );
        // An argument the installer could take for its own switch, or with a space, is quoted.
        assert_eq!(
            installer_parameters(&["/S".into(), "a b".into(), "".into()]),
            r#"/P /UPDATE /R /ARGS "/S" "a b" """#
        );
        assert_eq!(escape_installer_arg(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(escape_installer_arg(r"C:\dir with space\"), r#""C:\dir with space\\""#);
    }

    #[test]
    fn a_refusal_is_named_by_its_kind() {
        use BlockCode::*;
        // 4551: "An Application Control policy has blocked this file" (Smart App Control).
        assert_eq!(BlockCode::from_os_error(Some(4551)), AppControl);
        assert_eq!(BlockCode::from_detail("os-error-4551"), AppControl);
        assert_eq!(BlockCode::from_os_error(Some(225)), Antivirus);
        assert_eq!(BlockCode::from_os_error(Some(2)), Antivirus);
        assert_eq!(BlockCode::from_os_error(Some(1260)), Policy);
        assert_eq!(BlockCode::from_os_error(Some(5)), AccessDenied);
        assert_eq!(BlockCode::from_os_error(Some(193)), Other);
        assert_eq!(BlockCode::from_os_error(None), Other);
        // A word no code is known for, old ones included.
        assert_eq!(BlockCode::from_detail("exited-2"), Other);
        assert_eq!(BlockCode::from_detail("task-failed"), Other);
        assert_eq!(serde_json::to_value(AppControl).unwrap(), "appControl");
        assert_eq!(serde_json::to_value(SmartAppControl).unwrap(), "smartAppControl");

        // Smart App Control gets its own word only where it is the one enforcing.
        let reg = "\r\nHKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\CI\\Policy\r\n    VerifiedAndReputablePolicyState    REG_DWORD    0x1\r\n\r\n";
        assert_eq!(parse_smart_app_control_state(reg), Some(1));
        assert_eq!(parse_smart_app_control_state(&reg.replace("0x1", "0x2")), Some(2));
        assert_eq!(parse_smart_app_control_state("ERROR: The system was unable to find the specified registry key or value."), None);
        assert_eq!(AppControl.with_smart_app_control(Some(1)), SmartAppControl);
        assert_eq!(AppControl.with_smart_app_control(Some(0)), AppControl);
        assert_eq!(AppControl.with_smart_app_control(Some(2)), AppControl);
        assert_eq!(AppControl.with_smart_app_control(None), AppControl);
        // Another kind of refusal is never renamed.
        assert_eq!(Antivirus.with_smart_app_control(Some(1)), Antivirus);

        // No message tells anyone to switch a protection off.
        for code in [SmartAppControl, AppControl, Antivirus, Policy, AccessDenied, Other] {
            let text = code.message().to_lowercase();
            assert!(!text.contains("turn off") && !text.contains("disable"), "{text}");
        }
    }

    #[cfg(windows)]
    fn system_program(name: &str) -> PathBuf {
        PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot")).join("System32").join(name)
    }

    #[cfg(windows)]
    #[test]
    fn the_staged_installer_is_the_checked_bytes_and_cannot_be_replaced() {
        let root = temp_dir("stage");
        let staged = stage_installer(&root, "0.8.6-beta.3/../x", b"MZ checked bytes").unwrap();
        assert_eq!(fs::read(&staged.path).unwrap(), b"MZ checked bytes");
        // The version cannot lead the file out of its folder.
        assert!(staged.path.starts_with(&root));
        assert_eq!(staged.path.file_name().unwrap(), "Seam-0.8.6-beta.3..x-installer.exe");
        // Before the hold, another program of the same user could swap the file between the
        // signature check and the start. Now it cannot write, replace or remove it.
        assert!(fs::write(&staged.path, b"MZ something else").is_err());
        assert!(fs::remove_file(&staged.path).is_err());
        assert!(fs::rename(&staged.path, root.join("moved.exe")).is_err());
        assert_eq!(fs::read(&staged.path).unwrap(), b"MZ checked bytes");
        drop(staged);
        let _ = fs::remove_dir_all(&root);
    }

    /// Whether a process with this id is still there, asked of the system's own task list.
    #[cfg(windows)]
    fn process_exists(pid: u32) -> bool {
        let output = std::process::Command::new(system_program("tasklist.exe"))
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .expect("tasklist");
        String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\""))
    }

    #[cfg(windows)]
    #[test]
    fn a_program_windows_refuses_is_known_before_anything_is_closed() {
        let root = temp_dir("ask");
        // A file Windows will not run stands in for a blocked installer: the refusal comes back
        // from the creation, as an error with its number, and no process exists.
        let staged = stage_installer(&root, "1.0.0", b"this is not a program").unwrap();
        let err = SuspendedProcess::create(&staged.path, "/P /UPDATE /R /ARGS")
            .expect_err("Windows refuses this file");
        assert!(err.raw_os_error().is_some());
        assert!(os_error_detail(&err).starts_with("os-error-"));

        // An installer that will not run is taken away again, folder included.
        let (path, dir) = (staged.path.clone(), staged.path.parent().unwrap().to_path_buf());
        staged.discard();
        assert!(!path.exists() && !dir.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn a_suspended_program_runs_nothing_until_resumed_and_is_ended_when_dropped() {
        let root = temp_dir("suspend");
        let cmd = system_program("cmd.exe");
        let trace = root.join("ran.txt");
        // The stand-in for the installer writes a file as soon as it runs.
        let parameters = format!("/c echo ran> \"{}\"", trace.display());

        // Created: Windows accepted it, and nothing of it has run.
        let held = SuspendedProcess::create(&cmd, &parameters).expect("Windows accepts cmd.exe");
        let pid = held.id();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!trace.exists(), "a suspended process must not run");
        assert!(process_exists(pid));

        // Dropped without resuming (a failed step in between, a panic): no process is left,
        // and it never ran.
        drop(held);
        assert!(!process_exists(pid), "the guard must end the suspended process");
        assert!(!trace.exists());

        // The same when the stack unwinds.
        let mut pid = 0;
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let held = SuspendedProcess::create(&cmd, &parameters).unwrap();
            pid = held.id();
            panic!("a step between creating and resuming failed");
        }));
        assert!(unwound.is_err());
        assert!(!process_exists(pid));
        assert!(!trace.exists());

        // Resumed: this very process runs, with the arguments it was created with.
        let mut child = SuspendedProcess::create(&cmd, &parameters).unwrap().resume().unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(fs::read_to_string(&trace).unwrap().trim(), "ran");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn installers_of_earlier_updates_are_removed_and_nothing_else() {
        let root = temp_dir("old");
        let make = |folder: &str, files: &[&str]| {
            let dir = root.join(folder);
            fs::create_dir_all(&dir).unwrap();
            for file in files {
                fs::write(dir.join(file), b"x").unwrap();
            }
            dir
        };
        let old = make("Seam-0.8.6-beta.3-updater-AbC123", &["Seam-0.8.6-beta.3-installer.exe"]);
        let empty = make("Seam-0.8.5-updater-zzz", &[]);
        // Left alone: something else inside, another program's folder, a file with such a name.
        let mixed = make("Seam-0.8.4-updater-q", &["Seam-0.8.4-installer.exe", "notes.txt"]);
        let nested = make("Seam-0.8.3-updater-n", &[]);
        fs::create_dir_all(nested.join("sub")).unwrap();
        let other = make("Other-1.0-updater-x", &["Other-1.0-installer.exe"]);
        let plain = make("Seam-notes", &["Seam-0.8.6-installer.exe"]);
        fs::write(root.join("Seam-1-updater-file"), b"x").unwrap();

        remove_old_installers(&root);
        assert!(!old.exists() && !empty.exists());
        assert!(mixed.join("notes.txt").exists() && mixed.join("Seam-0.8.4-installer.exe").exists());
        assert!(nested.join("sub").exists());
        assert!(other.join("Other-1.0-installer.exe").exists());
        assert!(plain.join("Seam-0.8.6-installer.exe").exists());
        assert!(root.join("Seam-1-updater-file").exists());
        // A folder that is not there is no error.
        remove_old_installers(&root.join("missing"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failed_update_never_starts_hidden_because_the_window_was_hidden_before() {
        // (was hidden, --background, failure) -> hidden
        // An update started from the tray that worked comes back in the tray, as before.
        assert!(starts_hidden(true, false, false));
        assert!(!starts_hidden(false, false, false));
        // The fault: the same marker with a failed update used to start hidden as well, with
        // the message behind a closed window.
        assert!(!starts_hidden(true, false, true));
        assert!(!starts_hidden(false, false, true));
        // At login Seam stays in the tray; the failure waits in the state and on the tray icon.
        assert!(starts_hidden(false, true, false));
        assert!(starts_hidden(false, true, true));

        // The restart after a hand-over that failed drops `--background` and keeps the rest.
        let args = ["--background", "--other", "--background"].map(std::ffi::OsString::from);
        assert_eq!(restart_args(args), ["--other"].map(std::ffi::OsString::from));
        assert!(restart_args([]).is_empty());
    }

    #[test]
    fn the_update_log_has_a_header_one_row_per_step_and_no_paths() {
        let dir = temp_dir("log");
        let row = LogRow {
            event: "start",
            from: "0.8.6-beta.2",
            to: "0.8.6-beta.3",
            running: "0.8.6-beta.2",
            exe: ExeKind::Default,
            elevated: Some(false),
            detail: "",
        };
        append_log_at(&dir, &row, 1000, LOG_LIMIT_BYTES).unwrap();
        append_log_at(
            &dir,
            &LogRow {
                event: "not-applied",
                elevated: None,
                // A value that tries to break the row is flattened.
                detail: "bad\tvalue\nnext",
                ..row.clone()
            },
            2000,
            LOG_LIMIT_BYTES,
        )
        .unwrap();

        let text = fs::read_to_string(dir.join(LOG_FILE)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], LOG_HEADER.trim_end());
        assert_eq!(lines[1], "1000\tstart\t0.8.6-beta.2\t0.8.6-beta.3\t0.8.6-beta.2\tdefault\t0\t-");
        assert_eq!(
            lines[2],
            "2000\tnot-applied\t0.8.6-beta.2\t0.8.6-beta.3\t0.8.6-beta.2\tdefault\t-\tbadvaluenext"
        );
        let columns = LOG_HEADER.split('\t').count();
        assert!(lines.iter().all(|line| line.split('\t').count() == columns));
        assert!(!text.contains('\\') && !text.contains('/'), "no paths: {text}");

        // A full log is put aside once and a new one starts with the header.
        append_log_at(&dir, &row, 3000, 10).unwrap();
        let previous = fs::read_to_string(dir.join(PREVIOUS_LOG_FILE)).unwrap();
        assert_eq!(previous, text);
        let text = fs::read_to_string(dir.join(LOG_FILE)).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.starts_with(LOG_HEADER));

        let _ = fs::remove_dir_all(&dir);
    }
}
