//! The application core: the model, the panes and their sessions, and `App::run_action`, the one
//! place an action becomes a change (`docs/TDD.md` section 4.9).
//!
//! `App` knows nothing about winit. What the window layer must do after an action (open or close a
//! window, redraw, put text on the clipboard) is queued as an [`Effect`] and drained by the caller,
//! so the same code runs under the GUI and under the headless tests.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value};
use termoil_protocol::{ActionCall, ActionError};
use termoil_vt::TerminalConfig;
use termoil_vt::pagelist::ScrollbackLimit;
use termoil_vt::search::SearchMatch;
use termoil_vt::selection::Selection;

use crate::config::Config;
use crate::model::{Model, PaneId, WinId};
use crate::session::{PromptWaiter, Session, SessionOptions, Waker};

/// How this process was started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InstanceMode {
    /// `--separate`: a window in a process of its own, with its own socket.
    pub separate: bool,
    /// `--headless`: no windows.
    pub headless: bool,
}

/// The mode of this process, set once by `main`.
pub static INSTANCE: std::sync::OnceLock<InstanceMode> = std::sync::OnceLock::new();

/// The mode of this process (the default when `main` did not set one, as in tests).
pub fn instance_mode() -> InstanceMode {
    INSTANCE.get().copied().unwrap_or_default()
}

/// Something the window layer does after an action.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Create the window for a model window.
    OpenWindow(WinId),
    /// Destroy a window.
    CloseWindow(WinId),
    /// Draw a window again.
    Redraw(WinId),
    /// Lay a window out again (panes added, removed or zoomed) and redraw it.
    Relayout(WinId),
    /// Put text on the clipboard.
    SetClipboard(String),
    /// Toggle full screen.
    ToggleFullscreen(WinId),
    /// Change the font size by points, or reset it with None.
    FontSize(WinId, Option<f32>),
    /// Size a window so a pane gets this many columns and rows.
    ResizeWindow(WinId, PaneId, u16, u16),
    /// Open the command palette.
    ShowPalette(WinId),
    /// Open the search bar.
    ShowSearch(WinId),
    /// Open the theme switcher.
    ShowThemes(WinId),
    /// Open the settings view.
    ShowSettings(WinId),
    /// Label the links of a pane for the keyboard.
    ShowHints(WinId, PaneId),
    /// Show or hide the quick terminal.
    ToggleQuickTerminal,
    /// Open a file with the platform opener.
    OpenPath(PathBuf),
    /// The configuration changed; reapply fonts, colours and bindings.
    ConfigChanged,
    /// The last window closed. The window runtime exits; the headless runtime keeps serving IPC.
    LastWindowClosed,
    /// Exit the process.
    Quit,
    /// Show a person what an action they ran from the window answered (`crate::answer`).
    ShowAnswer(crate::answer::Answer),
}

/// Reads and writes the system clipboard.
pub trait Clipboard: Send {
    /// The clipboard's text.
    fn get(&mut self) -> Option<String>;
    /// Replaces the clipboard's text.
    fn set(&mut self, text: &str);
}

/// A clipboard that holds text in memory, for headless use.
#[derive(Default)]
pub struct MemoryClipboard(pub Option<String>);

impl Clipboard for MemoryClipboard {
    /// The stored text.
    fn get(&mut self) -> Option<String> {
        self.0.clone()
    }

    /// Stores the text.
    fn set(&mut self, text: &str) {
        self.0 = Some(text.to_string());
    }
}

/// The size of a window's cells, so new sessions start at the right size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grid {
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
    /// Cell width in pixels.
    pub cell_w: u16,
    /// Cell height in pixels.
    pub cell_h: u16,
}

/// Search state of a pane.
#[derive(Clone, Debug)]
pub struct PaneSearch {
    /// The pattern.
    pub pattern: String,
    /// Match case.
    pub case_sensitive: bool,
    /// The selected match.
    pub current: Option<SearchMatch>,
}

/// One pane: a session and what the view of it adds (scroll position, selection, search).
pub struct Pane {
    /// Its id.
    pub id: PaneId,
    /// The session.
    pub session: Session,
    /// Rows the view is scrolled above the bottom.
    pub scroll: usize,
    /// The selection.
    pub selection: Option<Selection>,
    /// The selection was started by a single click and has not been dragged yet.
    pub selection_empty: bool,
    /// The search.
    pub search: Option<PaneSearch>,
    /// The title from the program.
    pub title: String,
    /// The working directory from OSC 7.
    pub cwd: Option<String>,
    /// The progress from OSC 9;4, until the program removes it.
    pub progress: Option<Progress>,
    /// The command the pane was started with, None for the configured shell. Session restore saves it.
    pub command: Option<String>,
    /// The program exited with a failure and the pane is kept open to show it (`shell.hold_on_failure`).
    /// The next key closes it.
    pub held: bool,
}

/// A program's progress (OSC 9;4): state 1 normal, 2 error, 3 indeterminate, 4 paused, and the
/// percentage done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    /// The state.
    pub state: u8,
    /// Percent done, 0 to 100.
    pub value: u8,
}

/// What `run_action` produced.
pub enum Outcome {
    /// Finished.
    Done(Result<Value, ActionError>),
    /// Wait on another thread for the shell to settle, then answer with the exit code.
    Wait(PromptWaiter, Duration),
    /// Work that waits on the network, run off the app's thread. The flag says a person asked from the
    /// window (the palette or a keybinding), so the job tells them the answer itself.
    Later(Job),
}

/// The work of an [`Outcome::Later`].
pub type Job = Box<dyn FnOnce(bool) -> Result<Value, ActionError> + Send>;

/// Runs a job on a thread of its own, for an action started from the window, and gives its result to
/// `done`, which sends it to the window as an answer.
pub fn spawn_job(job: Job, done: impl FnOnce(Result<Value, ActionError>) + Send + 'static) {
    let _ = std::thread::Builder::new().name("termoil action".into()).spawn(move || done(job(true)));
}

/// Waits on a thread of its own for the shell in a pane to settle, and gives the exit code to `done`.
fn spawn_wait(waiter: PromptWaiter, timeout: Duration, done: impl FnOnce(Result<Value, ActionError>) + Send + 'static) {
    let _ = std::thread::Builder::new().name("termoil wait".into()).spawn(move || done(wait_result(&waiter, timeout)));
}

/// Waits for a pane's shell to settle and answers its exit code, the way `wait-prompt` answers over IPC.
pub fn wait_result(waiter: &PromptWaiter, timeout: Duration) -> Result<Value, ActionError> {
    waiter
        .wait(timeout)
        .map(|code| serde_json::json!({ "exit_code": code }))
        .map_err(|e| if e == "timed out" { ActionError::Timeout } else { ActionError::Failed(e) })
}

impl Outcome {
    /// A successful result.
    pub fn ok(v: Value) -> Outcome {
        Outcome::Done(Ok(v))
    }

    /// A failed result.
    pub fn err(e: ActionError) -> Outcome {
        Outcome::Done(Err(e))
    }
}

/// Makes a waker for a new pane.
pub type WakerFactory = Box<dyn Fn(PaneId) -> Waker + Send>;

/// The application core.
pub struct App {
    /// Windows, tabs and splits.
    pub model: Model,
    /// Panes by id.
    pub panes: HashMap<PaneId, Pane>,
    /// The configuration in effect.
    pub config: Config,
    /// The configuration file's path.
    pub config_path: PathBuf,
    /// The last configuration error, shown as a banner.
    pub config_error: Option<String>,
    /// Effects for the window layer.
    pub effects: Vec<Effect>,
    /// Cell geometry of each window.
    pub grids: HashMap<WinId, Grid>,
    /// The clipboard.
    pub clipboard: Box<dyn Clipboard>,
    /// Record the input of new sessions (the E6 tests read it).
    pub record_input: bool,
    /// The active key tables, oldest first (`activate-key-table`).
    pub key_tables: Vec<crate::keymap::ActiveTable>,
    /// Where each window is on screen, kept current by the window layer and read by session restore.
    pub geometry: HashMap<WinId, crate::restore::WindowGeometry>,
    /// The update check's sink and what it last found (`update::actions`).
    pub updates: crate::update::actions::Updates,
    /// Where the answer of a job started from the window goes; set by the window runtime.
    pub answers: Option<crate::answer::Sink>,
    wakers: WakerFactory,
}

impl App {
    /// An app with no windows.
    pub fn new(config: Config, config_path: PathBuf, clipboard: Box<dyn Clipboard>, wakers: WakerFactory) -> App {
        App {
            model: Model::default(),
            panes: HashMap::new(),
            config,
            config_path,
            config_error: None,
            effects: Vec::new(),
            grids: HashMap::new(),
            clipboard,
            record_input: false,
            key_tables: Vec::new(),
            geometry: HashMap::new(),
            updates: Default::default(),
            answers: None,
            wakers,
        }
    }

    /// Takes the queued effects.
    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.effects)
    }

    /// The grid of a window, or the configured default size.
    pub fn grid(&self, win: Option<WinId>) -> Grid {
        win.and_then(|w| self.grids.get(&w).copied()).unwrap_or(Grid {
            cols: self.config.window.columns.clamp(2, 1000) as u16,
            rows: self.config.window.rows.clamp(1, 500) as u16,
            cell_w: 8,
            cell_h: 16,
        })
    }

    /// Starts a session for a new pane and returns its id. `cwd` and `command` override the
    /// configured shell.
    pub fn spawn_pane(
        &mut self, grid: Grid, cwd: Option<PathBuf>, command: Option<&str>,
    ) -> Result<PaneId, ActionError> {
        self.spawn_pane_with_history(grid, cwd, command, Vec::new())
    }

    /// Like `spawn_pane`, and feeds `history` (text with escape sequences) into the pane's terminal
    /// before the program's first output, so saved output shows above the new prompt.
    pub fn spawn_pane_with_history(
        &mut self, grid: Grid, cwd: Option<PathBuf>, command: Option<&str>, history: Vec<u8>,
    ) -> Result<PaneId, ActionError> {
        let id = self.model.next_id();
        let mut opts = self.session_options(grid, cwd, command);
        opts.history = history;
        let title = crate::view::program_name(&opts.spawn.program);
        crate::telemetry::note_shell(&opts.spawn.program);
        let waker = (self.wakers)(id);
        let session =
            Session::spawn(opts, waker).map_err(|e| ActionError::Failed(format!("could not start the shell: {e}")))?;
        session.resize(grid.cols, grid.rows, grid.cell_w, grid.cell_h);
        let cwd = session.start_cwd().map(|p| p.to_string_lossy().into_owned());
        self.panes.insert(
            id,
            Pane {
                id,
                session,
                scroll: 0,
                selection: None,
                selection_empty: false,
                search: None,
                title,
                cwd,
                progress: None,
                command: command.map(String::from),
                held: false,
            },
        );
        Ok(id)
    }

    /// The session options from the configuration.
    fn session_options(&self, grid: Grid, cwd: Option<PathBuf>, command: Option<&str>) -> SessionOptions {
        let mut opts = SessionOptions::shell(grid.cols, grid.rows);
        let shell = &self.config.shell;
        if let Some(cmd) = command {
            let mut words = split_command(cmd).into_iter();
            opts.spawn.program = words.next().unwrap_or_default();
            opts.spawn.args = words.collect();
            // A command is not a login shell. On macOS the login form runs it under /usr/bin/login,
            // which exits with 0 whatever the command returned, so its exit code was lost.
            opts.spawn.login = false;
        } else if let Some(p) = &shell.program {
            opts.spawn.program = p.clone();
            opts.spawn.args = shell.args.clone();
        }
        opts.spawn.cwd = cwd.or_else(|| shell.cwd.as_ref().map(PathBuf::from)).filter(|p| p.is_dir()).or_else(home_dir);
        if cfg!(unix) {
            // xterm-termoil only when its terminfo entry can be found (crate::terminfo).
            opts.spawn.env.retain(|(k, _)| k != "TERM");
            let existing = std::env::var("TERMINFO_DIRS").ok();
            opts.spawn.env.extend(crate::terminfo::child_env(crate::terminfo::choice(), existing.as_deref()));
        }
        opts.spawn.env.extend(shell.env.iter().map(|(k, v)| (k.clone(), v.clone())));
        // Sessions of a separate instance are told its socket, so `termoil +...` inside them
        // reaches the instance that owns them; the primary's sessions find it by default.
        if instance_mode().separate {
            opts.spawn.env.push(("TERMOIL_SOCKET".into(), termoil_protocol::socket_name()));
        }
        if shell.integration && command.is_none() {
            inject_shell_integration(&mut opts.spawn);
        }
        opts.terminal = self.terminal_config();
        opts.record_input = self.record_input;
        opts
    }

    /// The terminal settings from the configuration.
    pub fn terminal_config(&self) -> TerminalConfig {
        let mut t = TerminalConfig::default();
        let sb = &self.config.scrollback;
        t.scrollback = ScrollbackLimit { bytes: sb.limit_bytes as usize, lines: sb.limit_lines.map(|l| l as usize) };
        t.allow_osc52_read = self.config.clipboard.allow_osc52_read;
        t.shared_memory = Some(read_shared_memory);
        t
    }

    /// A pane by id, or the focused pane when `id` is None.
    pub fn pane_id(&self, id: Option<PaneId>) -> Result<PaneId, ActionError> {
        let id = match id {
            Some(id) => id,
            None => self.model.focused_pane().ok_or_else(|| ActionError::NotFound("no pane is open".into()))?,
        };
        if self.panes.contains_key(&id) { Ok(id) } else { Err(ActionError::NotFound(format!("pane {id}"))) }
    }

    /// The pane named by the `pane` argument, or the focused pane.
    pub fn arg_pane(&self, args: &Map<String, Value>) -> Result<PaneId, ActionError> {
        let id = match args.get("pane") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                    .ok_or_else(|| ActionError::BadArgs("pane must be a pane id".into()))?,
            ),
        };
        self.pane_id(id)
    }

    /// The window holding a pane.
    pub fn window_of(&self, pane: PaneId) -> Option<WinId> {
        self.model.locate(pane).map(|at| self.model.windows[at.win].id)
    }

    /// Queues a redraw of the window holding a pane.
    pub fn redraw_pane(&mut self, pane: PaneId) {
        if let Some(w) = self.window_of(pane) {
            self.effects.push(Effect::Redraw(w));
        }
    }

    /// Ends a pane's session and removes it, closing its tab and window when they empty.
    pub fn close_pane(&mut self, pane: PaneId) {
        let win = self.window_of(pane);
        if let Some(mut p) = self.panes.remove(&pane) {
            if let Some(sel) = p.selection.take() {
                sel.release(&mut p.session.lock().screen_mut().pages);
            }
            p.session.kill();
        }
        match self.model.remove_pane(pane) {
            Some(closed) => {
                self.grids.remove(&closed);
                self.effects.push(Effect::CloseWindow(closed));
                if self.model.windows.is_empty() {
                    self.effects.push(Effect::LastWindowClosed);
                }
            }
            None => {
                if let Some(w) = win {
                    self.effects.push(Effect::Relayout(w));
                }
            }
        }
    }

    /// Runs an action from a keybinding, the palette, the CLI or IPC.
    pub fn run_action(&mut self, call: &ActionCall) -> Outcome {
        if termoil_protocol::action(&call.action).is_none() {
            return Outcome::err(ActionError::Unknown(call.action.clone()));
        }
        crate::telemetry::note_action(crate::telemetry::Category::Action, &call.action);
        let outcome = crate::actions::dispatch(self, &call.action, &call.args);
        self.note_layout();
        outcome
    }

    /// Tells telemetry how many windows, tabs and panes are open, so it keeps the largest.
    fn note_layout(&self) {
        let tabs = self.model.windows.iter().map(|w| w.tabs.len()).sum();
        crate::telemetry::note_layout(self.model.windows.len(), tabs, self.panes.len());
    }

    /// Runs an action by name with no arguments for a person, the way a keybinding does, and returns its
    /// result; Null when the result comes later from a job.
    pub fn run_named(&mut self, name: &str) -> Result<Value, ActionError> {
        self.run_for_person(&ActionCall { action: name.into(), args: Map::new() }, crate::answer::Asked::Binding)
    }

    /// Runs an action a person started from the window (the palette, a key, a click) and makes sure they
    /// are told what it answered: a result that is information or a failure is queued as
    /// `Effect::ShowAnswer`, and a job that waits on the network or the shell runs on a thread and sends
    /// its answer through `answers` (`docs/decisions/window-actions.md`). Returns the result when there is
    /// one now, Null while a job runs.
    /// @param call - the action and its arguments
    /// @param asked - where the person ran it from, which decides whether a quiet failure is shown
    pub fn run_for_person(&mut self, call: &ActionCall, asked: crate::answer::Asked) -> Result<Value, ActionError> {
        let window = self.model.focused_index().map(|wi| self.model.windows[wi].id);
        match self.run_action(call) {
            Outcome::Done(result) => {
                let result = crate::view::for_a_person(&call.action, result);
                self.answer_now(window, &call.action, &result, asked);
                result
            }
            Outcome::Wait(waiter, timeout) => {
                let done = self.answer_later(window, &call.action);
                spawn_wait(waiter, timeout, done);
                Ok(Value::Null)
            }
            Outcome::Later(job) => {
                let done = self.answer_later(window, &call.action);
                spawn_job(job, done);
                Ok(Value::Null)
            }
        }
    }

    /// Queues the answer to a finished action when the person should see it: always for an action whose
    /// result is information, and for a failure from the palette.
    fn answer_now(
        &mut self, window: Option<WinId>, action: &str, result: &Result<Value, ActionError>,
        asked: crate::answer::Asked,
    ) {
        let show = crate::answer::shows_result(action) || (result.is_err() && asked == crate::answer::Asked::Palette);
        if show && let Err(e) = result {
            crate::telemetry::note_failure(action, e);
        }
        if show {
            self.effects.push(Effect::ShowAnswer(crate::answer::describe(window, action, result)));
        }
    }

    /// Queues the waiting answer for a job and returns what the job calls with its result: it describes
    /// the result and sends it through `answers`, and counts a failure for telemetry, since the person is
    /// shown it.
    fn answer_later(
        &mut self, window: Option<WinId>, action: &str,
    ) -> impl FnOnce(Result<Value, ActionError>) + Send + 'static {
        self.effects.push(Effect::ShowAnswer(crate::answer::waiting(window, action)));
        let (sink, action) = (self.answers.clone(), action.to_string());
        move |result| {
            if let Err(e) = &result {
                crate::telemetry::note_failure(&action, e);
            }
            if let Some(sink) = sink {
                sink(crate::answer::describe(window, &action, &result));
            }
        }
    }
}

/// Starts the shell with the integration scripts loaded, when the shell has them and they are
/// installed beside the executable or in the data folder.
fn inject_shell_integration(spawn: &mut termoil_pty::SpawnOptions) {
    use crate::shell_integration::{apply_injection, detect, source_dir};
    let Some(dir) = source_dir() else { return };
    apply_injection(spawn, detect(&spawn.program), &dir);
}

/// Splits a command line into words, honouring double quotes.
pub fn split_command(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    for c in cmd.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// The user's home directory.
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

/// Turns an OSC 7 value (`file://host/path` or a plain path) into a local path.
pub fn cwd_path(value: &str) -> Option<PathBuf> {
    let path = match value.strip_prefix("file://") {
        Some(rest) => {
            let p = &rest[rest.find('/')?..];
            let decoded = percent_decode(p);
            if cfg!(windows) && decoded.len() > 2 && decoded.as_bytes()[2] == b':' {
                decoded[1..].to_string()
            } else {
                decoded
            }
        }
        None => value.to_string(),
    };
    let p = PathBuf::from(path);
    p.is_dir().then_some(p)
}

/// Decodes `%xx` escapes.
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Reads a shared memory object for the kitty graphics protocol through `termoil_pty::shm`.
pub fn read_shared_memory(
    name: &str, offset: u64, size: u64, max_bytes: usize,
) -> Result<Vec<u8>, termoil_vt::graphics::ShmError> {
    use termoil_pty::shm::ShmError as Pty;
    use termoil_vt::graphics::ShmError as Vt;
    termoil_pty::shm::read_shared_memory(name, offset, size, max_bytes).map_err(|e| match e {
        Pty::Unreadable => Vt::Unreadable,
        Pty::TooLarge => Vt::TooLarge,
        Pty::Unsupported => Vt::Unsupported,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_commands() {
        assert_eq!(split_command(r#"cmd /c "echo hi" x"#), vec!["cmd", "/c", "echo hi", "x"]);
        assert_eq!(split_command("  "), Vec::<String>::new());
        assert_eq!(split_command(r#""""#), vec![""]);
    }

    /// An App with one window and one pane running a quiet shell, and the pane's id.
    fn app_with_a_pane() -> (App, u64) {
        let wakers: WakerFactory = Box::new(|_| std::sync::Arc::new(|| {}));
        let clipboard = Box::new(crate::app::MemoryClipboard::default());
        let mut app = App::new(Config::default(), PathBuf::from("termoil-test.toml"), clipboard, wakers);
        let command = if cfg!(windows) { "cmd /c pause" } else { "sleep 30" };
        let opened = crate::actions::new_window(&mut app, None, Some(command)).expect("a window");
        (app, opened["pane"].as_u64().expect("a pane"))
    }

    /// task-3270: `search-next` with no search running.
    fn search_next(pane: u64) -> ActionCall {
        let mut args = Map::new();
        args.insert("pane".into(), pane.into());
        ActionCall { action: "search-next".into(), args }
    }

    #[test]
    fn search_next_with_no_search_does_nothing_for_a_person() {
        let (mut app, pane) = app_with_a_pane();
        for asked in [crate::answer::Asked::Binding, crate::answer::Asked::Palette] {
            app.effects.clear();
            let r = app.run_for_person(&search_next(pane), asked);
            assert_eq!(r, Ok(serde_json::json!({ "found": false, "active": false })), "{asked:?}");
            assert!(!app.effects.iter().any(|e| matches!(e, Effect::ShowAnswer(_))), "nothing is shown: {asked:?}");
        }
        app.close_pane(pane);
    }

    #[test]
    fn search_next_with_no_search_is_an_error_over_the_cli_and_ipc() {
        let (mut app, pane) = app_with_a_pane();
        match app.run_action(&search_next(pane)) {
            Outcome::Done(Err(ActionError::Failed(m))) => assert_eq!(m, crate::view::NO_SEARCH),
            _ => panic!("the CLI and IPC get the error"),
        }
        app.close_pane(pane);
    }

    #[test]
    fn decodes_percent() {
        assert_eq!(percent_decode("/C:/a%20b"), "/C:/a b");
        assert_eq!(percent_decode("%2"), "%2");
    }
}
