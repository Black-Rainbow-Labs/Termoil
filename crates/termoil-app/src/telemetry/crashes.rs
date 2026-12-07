//! What the start after a crash knows about it (task-3270): whether the last process panicked or ended
//! without a clean exit, and where in the code a panic happened.
//!
//! - A Rust panic writes a report under `crashes/` (`crate::crash`) and its `file:line` to
//!   `telemetry/crash-location.txt`. The next start sends `app_crash` with `kind` `panic` and
//!   `crash_location`.
//! - Every process that may send telemetry writes `telemetry/running-<pid>.lock` when it starts and removes
//!   it when it exits cleanly. A lock whose process is gone, with no new crash report, means the process
//!   ended some other way: a segfault, an abort, a Metal driver fault or a forced quit. The next start sends
//!   `app_crash` with `kind` `native`.
//!
//! The location holds a source path inside the Termoil repository or a crate, never a folder on the machine
//! that built or ran it, and no panic message text.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::breadcrumb::{self, Breadcrumb};

/// The file the panic hook writes the location to, in the telemetry folder.
pub const LOCATION_FILE: &str = "crash-location.txt";
/// The start of a running process's lock file name, followed by its process id and `.lock`.
pub const LOCK_PREFIX: &str = "running-";
/// The longest location sent, GA4's limit for a parameter value.
const LOCATION_MAX: usize = 100;

/// How the last process ended, when it did not exit cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crash {
    /// `panic` or `native`, sent as `kind`.
    pub kind: &'static str,
    /// The panic's `file:line`, sent as `crash_location`. None for a native crash.
    pub location: Option<String>,
    /// The breadcrumb the crashed process left.
    pub last: Option<Breadcrumb>,
}

/// This process's lock file, once written, so a clean exit can remove it.
static LOCK: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The location to send for a panic at `file` and `line`: the path from the crate's folder on, with `/`
/// between parts, and `other` when the path holds a character outside the plain set. A path inside the
/// Cargo registry starts at the crate's `name-version` folder, a path in the Rust standard library at
/// `library`, a workspace path at `crates`, and anything else is its file name alone.
///
/// @param file - `Location::file()` of the panic
/// @param line - `Location::line()` of the panic
pub fn location_name(file: &str, line: u32) -> String {
    let parts: Vec<&str> = file.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    let start = parts
        .iter()
        .rposition(|p| is_crate_folder(p))
        .or_else(|| parts.iter().position(|p| *p == "library" || *p == "crates"))
        .unwrap_or(parts.len().saturating_sub(1));
    let path = parts[start.min(parts.len())..].join("/");
    let plain = path.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '+'));
    if path.is_empty() || !plain {
        return "other".into();
    }
    let tail = format!(":{line}");
    let room = LOCATION_MAX - tail.len();
    let cut = if path.len() > room { &path[path.len() - room..] } else { &path[..] };
    format!("{cut}{tail}")
}

/// True for a Cargo registry crate folder such as `wgpu-30.0.2`: a name, a hyphen and a version that
/// starts with a digit.
///
/// @param part - one component of a path
fn is_crate_folder(part: &str) -> bool {
    part.rsplit_once('-').is_some_and(|(name, version)| {
        !name.is_empty() && version.starts_with(|c: char| c.is_ascii_digit()) && version.contains('.')
    })
}

/// Writes a panic's location for the next start. Called from the panic hook, so it does as little as it can
/// and ignores every failure.
///
/// @param folder - the telemetry folder
/// @param file - `Location::file()` of the panic
/// @param line - `Location::line()` of the panic
pub fn write_location(folder: &Path, file: &str, line: u32) {
    let _ = std::fs::create_dir_all(folder);
    let _ = std::fs::write(folder.join(LOCATION_FILE), location_name(file, line));
}

/// Reads and removes the location the last panic wrote. Each value passes the same plain set as
/// [`location_name`], so a file edited by hand cannot put a folder or a message into an event.
///
/// @param folder - the telemetry folder
pub fn take_location(folder: &Path) -> Option<String> {
    let file = folder.join(LOCATION_FILE);
    let text = std::fs::read_to_string(&file).ok()?;
    let _ = std::fs::remove_file(&file);
    let text = text.trim();
    let plain = text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '+' | ':'));
    (plain && !text.is_empty() && text.len() <= LOCATION_MAX).then(|| text.to_owned())
}

/// Writes this process's lock file and remembers it for [`clean_exit`].
///
/// @param folder - the telemetry folder
/// @param pid - this process's id
pub fn mark_running(folder: &Path, pid: u32) {
    let path = folder.join(format!("{LOCK_PREFIX}{pid}.lock"));
    let _ = std::fs::create_dir_all(folder);
    if std::fs::write(&path, b"").is_ok()
        && let Ok(mut slot) = LOCK.lock()
    {
        *slot = Some(path);
    }
}

/// Removes this process's lock file: the process is ending normally. Safe to call more than once.
pub fn clean_exit() {
    if let Some(path) = LOCK.lock().ok().and_then(|mut slot| slot.take()) {
        let _ = std::fs::remove_file(path);
    }
}

/// Removes the lock files left by processes that are no longer running and says whether there were any.
/// The lock of this process and of any process still running stay.
///
/// @param folder - the telemetry folder
/// @param pid - this process's id
/// @param running - whether a process id is still running
pub fn take_abandoned_locks(folder: &Path, pid: u32, running: impl Fn(u32) -> bool) -> bool {
    let Ok(entries) = std::fs::read_dir(folder) else { return false };
    let mut found = false;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let owner = name.strip_prefix(LOCK_PREFIX).and_then(|n| n.strip_suffix(".lock")).and_then(|n| n.parse().ok());
        if let Some(owner) = owner
            && owner != pid
            && !running(owner)
        {
            let _ = std::fs::remove_file(entry.path());
            found = true;
        }
    }
    found
}

/// How the last process ended, when it crashed: a new crash report is a panic; otherwise a lock left by a
/// process that is gone is a native crash. Reads and clears what the crashed process left.
///
/// @param panicked - whether a new crash report appeared since the last start (`crashed_since_last_start`)
/// @param folder - the telemetry folder
/// @param pid - this process's id
/// @param running - whether a process id is still running
pub fn previous_crash(panicked: bool, folder: &Path, pid: u32, running: impl Fn(u32) -> bool) -> Option<Crash> {
    let abandoned = take_abandoned_locks(folder, pid, running);
    let location = take_location(folder);
    let kind = match (panicked, abandoned) {
        (true, _) => "panic",
        (false, true) => "native",
        (false, false) => return None,
    };
    let location = if panicked { location } else { None };
    Some(Crash { kind, location, last: breadcrumb::read(folder) })
}
