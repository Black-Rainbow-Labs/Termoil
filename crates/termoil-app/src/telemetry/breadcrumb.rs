//! `telemetry/breadcrumb.txt`: the last feature, category and panel, written when a feature starts and read
//! by the start after a crash (telemetry contract v2, task-3117).
//!
//! The file is three `name=value` lines. Every value comes from a list compiled into Termoil (a catalogue
//! action name, a category name, a panel name), so it never holds a path, a command or anything typed. It is
//! written at most once every [`EVERY`], so a burst of actions costs one small write.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The file's name in the telemetry folder.
pub const FILE: &str = "breadcrumb.txt";
/// The shortest time between two writes.
pub const EVERY: Duration = Duration::from_secs(1);

/// What a process was doing last: the `last_feature`, `last_category` and `last_panel` of `app_crash`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Breadcrumb {
    pub feature: String,
    pub category: String,
    pub panel: String,
}

/// The telemetry folder, set when telemetry starts; nothing is written before that.
static FOLDER: Mutex<Option<PathBuf>> = Mutex::new(None);
/// When the file was last written.
static LAST_WRITE: Mutex<Option<Instant>> = Mutex::new(None);
/// What the file holds, or would hold if the last note had not come too soon after a write.
static CURRENT: Mutex<Breadcrumb> =
    Mutex::new(Breadcrumb { feature: String::new(), category: String::new(), panel: String::new() });

/// Sets the folder the breadcrumb is written to.
///
/// @param folder - the telemetry folder
pub(crate) fn set_folder(folder: PathBuf) {
    if let Ok(mut slot) = FOLDER.lock() {
        *slot = Some(folder);
    }
}

/// Records that a feature started, writing the file unless it was written less than [`EVERY`] ago.
///
/// @param category - the feature's category name
/// @param feature - the feature's name, from a list in code
/// @param panel - the panel the person is in
pub fn note(category: &str, feature: &str, panel: &str) {
    let Some(folder) = FOLDER.lock().ok().and_then(|f| f.clone()) else { return };
    let now = Instant::now();
    let Ok(mut last) = LAST_WRITE.lock() else { return };
    let crumb = Breadcrumb { feature: feature.into(), category: category.into(), panel: panel.into() };
    if let Ok(mut current) = CURRENT.lock() {
        *current = crumb.clone();
    }
    if last.is_some_and(|at| now.duration_since(at) < EVERY) {
        return;
    }
    *last = Some(now);
    write(&folder, &crumb);
}

/// Records that the person moved to another panel, keeping the last feature, and writes the file. The
/// keys and clicks that call `note` come before the panel they open, so without this the file named the
/// panel the person had left (task-3270). Panels change at the pace of a person, so this is not throttled.
///
/// @param panel - the panel the person is in now
pub fn note_panel(panel: &str) {
    let Some(folder) = FOLDER.lock().ok().and_then(|f| f.clone()) else { return };
    let Ok(mut current) = CURRENT.lock() else { return };
    if current.panel == panel {
        return;
    }
    current.panel = panel.into();
    if !current.feature.is_empty() {
        write(&folder, &current);
    }
}

/// Writes the breadcrumb file.
///
/// @param folder - the telemetry folder
/// @param crumb - what to write
pub fn write(folder: &Path, crumb: &Breadcrumb) {
    let text = format!("feature={}\ncategory={}\npanel={}\n", crumb.feature, crumb.category, crumb.panel);
    let _ = std::fs::create_dir_all(folder);
    let _ = std::fs::write(folder.join(FILE), text);
}

/// Reads the breadcrumb file, when there is one with a feature in it. Each value passes
/// `telemetry::clean_name`, so a file edited by hand cannot put a path into an event.
///
/// @param folder - the telemetry folder
pub fn read(folder: &Path) -> Option<Breadcrumb> {
    let text = std::fs::read_to_string(folder.join(FILE)).ok()?;
    let mut crumb = Breadcrumb::default();
    for line in text.lines() {
        let Some((name, value)) = line.split_once('=') else { continue };
        let value = super::clean_name(value.trim());
        match name.trim() {
            "feature" => crumb.feature = value,
            "category" => crumb.category = value,
            "panel" => crumb.panel = value,
            _ => {}
        }
    }
    (!crumb.feature.is_empty()).then_some(crumb)
}
