//! Keyboard, IME and mouse input for a window. Keys are checked against the bindings first (an
//! action runs through `App::run_for_person` and so `App::run_action`), then encoded for the focused pane's keyboard mode.
//! Mouse buttons report to the program when it asked for mouse tracking (shift overrides), and
//! select text otherwise.

use std::time::{Duration, Instant};

use serde_json::Map;
use termoil_input::{
    Key, KeyEvent, MouseButton, MouseEvent, MouseEventKind, MouseTracking, NamedKey, RawKey, encode_focus, encode_key,
    encode_mouse,
};
use termoil_vt::modes::Mode;
use termoil_vt::selection::{Selection, SelectionMode};
use winit::event::{ElementState, Ime, MouseScrollDelta};

use crate::answer::Asked;
use crate::app::App;
use crate::config::KeyChord;
use crate::gui::tab_bar::TabHit;
use crate::gui::window::WinState;
use crate::inspect;
use crate::keymap::{ActiveTable, Bound, Lookup, event_chords, lookup_active};
use crate::model::PaneId;
use crate::view;

/// Two clicks closer than this are a double click.
const MULTI_CLICK: Duration = Duration::from_millis(400);

/// The focused pane of a window.
pub fn focus_of(ws: &WinState, app: &App) -> Option<PaneId> {
    let wi = app.model.window_index(ws.id)?;
    Some(app.model.windows[wi].tab().focus)
}

/// Handles one raw key: bindings first, then the terminal. The release of a key whose press ran a
/// binding is dropped, so a program reporting key releases never sees half a key.
pub fn raw_key(ws: &mut WinState, app: &mut App, bound: &[Bound], raw: &RawKey) {
    note_panel(ws);
    for ev in ws.normalizer.feed(raw) {
        if ws.overlay.is_some() {
            overlay_key(ws, app, &ev);
            continue;
        }
        let release = ev.kind == termoil_input::KeyEventKind::Release;
        if release && ws.swallowed.remove(&ev.key) {
            continue;
        }
        if !release && binding(ws, app, bound, &ev) {
            ws.swallowed.insert(ev.key);
            continue;
        }
        if let Some(pane) = focus_of(ws, app) {
            send_key(app, pane, &ev);
        }
    }
}

/// Tells telemetry which panel the person is in: the window's overlay, or the terminal when none is open.
/// It is the `last_panel` of a crash breadcrumb.
fn note_panel(ws: &WinState) {
    crate::telemetry::set_panel(ws.overlay.as_ref().map_or("terminal", |o| o.panel_name()));
}

/// Gives a key to the open palette or search bar; releases are ignored.
fn overlay_key(ws: &mut WinState, app: &mut App, ev: &KeyEvent) {
    if ev.kind == termoil_input::KeyEventKind::Release || matches!(ev.key, Key::Named(n) if n.is_modifier_key()) {
        return;
    }
    let Some(ov) = ws.overlay.as_mut() else { return };
    if crate::gui::overlay::key(ov, app, ev) == crate::gui::overlay::After::Close {
        // Closing the search bar ends the highlighting of its matches.
        if let Some(crate::gui::overlay::Overlay::Search(s)) = ws.overlay.take()
            && let Some(p) = app.panes.get_mut(&s.pane)
        {
            p.search = None;
        }
        ws.overlay = ws
            .answer_waiting
            .take()
            .map(|a| crate::gui::overlay::Overlay::Answer(crate::gui::overlay::AnswerUi::new(a)));
    }
    ws.window.request_redraw();
}

/// Checks a press against the bindings. Returns true when the key was taken (it ran an action or
/// is part of a chained binding).
fn binding(ws: &mut WinState, app: &mut App, bound: &[Bound], ev: &KeyEvent) -> bool {
    if matches!(ev.key, Key::Named(n) if n.is_modifier_key()) {
        return false;
    }
    let Some((result, pressed)) = first_match(bound, &app.key_tables, &ws.chords, event_chords(ev)) else {
        return false;
    };
    ws.chords = pressed;
    // A table activated for one key ends once that key (or chained sequence) is decided.
    if result != Lookup::Pending && app.key_tables.last().is_some_and(|t| t.once) {
        app.key_tables.pop();
    }
    match result {
        Lookup::Action(name, args) => {
            ws.chords.clear();
            let _ = app.run_for_person(&termoil_protocol::ActionCall { action: name, args }, Asked::Binding);
            true
        }
        Lookup::Pending => true,
        Lookup::None => {
            ws.chords.clear();
            false
        }
    }
}

/// Looks up the keys pressed so far followed by each chord the key can match, in order, and
/// returns the first lookup that is not `Lookup::None` with the keys it matched (the last lookup
/// when none matched). None when the key has no chord at all.
fn first_match(
    bound: &[Bound], tables: &[ActiveTable], pressed: &[KeyChord], candidates: Vec<KeyChord>,
) -> Option<(Lookup, Vec<KeyChord>)> {
    let mut last = None;
    for chord in candidates {
        let mut keys = pressed.to_vec();
        keys.push(chord);
        let result = lookup_active(bound, tables, &keys);
        if result != Lookup::None {
            return Some((result, keys));
        }
        last = Some((result, keys));
    }
    last
}

/// Encodes a key for the pane's keyboard mode and writes it, returning the view to the bottom. A key in
/// a held pane (its program failed, `shell.hold_on_failure`) closes the pane instead.
pub fn send_key(app: &mut App, pane: PaneId, ev: &KeyEvent) {
    crate::gui::window::BLINK_RESET.store(true, std::sync::atomic::Ordering::Relaxed);
    let Some(p) = app.panes.get_mut(&pane) else { return };
    let modes = inspect::keyboard_modes(&p.session.lock());
    let mut out = Vec::new();
    encode_key(ev, &modes, &mut out);
    if out.is_empty() {
        return;
    }
    if p.held {
        app.close_pane(pane);
        return;
    }
    if p.scroll != 0 {
        p.scroll = 0;
    }
    let _ = p.session.write(&out);
    app.redraw_pane(pane);
}

/// Handles IME events: the preedit is drawn at the cursor and never sent; a commit is sent as text.
pub fn ime(ws: &mut WinState, app: &mut App, ev: Ime) {
    match ev {
        Ime::Preedit(text, _) => ws.preedit = (!text.is_empty()).then_some(text),
        Ime::Commit(text) => {
            ws.preedit = None;
            if let Some(pane) = focus_of(ws, app)
                && let Some(p) = app.panes.get_mut(&pane)
            {
                p.scroll = 0;
                let _ = p.session.write(text.as_bytes());
            }
        }
        Ime::Disabled => ws.preedit = None,
        Ime::Enabled => {}
    }
    ws.window.request_redraw();
}

/// Window focus changed: the hollow cursor, and a focus report when the program asked for one.
pub fn focus(ws: &mut WinState, app: &mut App, focused: bool) {
    ws.focused = focused;
    ws.mods = winit::keyboard::ModifiersState::empty();
    if !focused {
        // Windows ends the composition when focus leaves (committing or cancelling it through its
        // own IME events); the preedit drawn here goes with it.
        ws.preedit = None;
        ws.chords.clear();
        ws.swallowed.clear();
    }
    if let Some(pane) = focus_of(ws, app)
        && let Some(p) = app.panes.get(&pane)
        && p.session.lock().mode(Mode::FocusEvents)
    {
        let mut out = Vec::new();
        encode_focus(focused, &mut out);
        let _ = p.session.write(&out);
    }
    ws.window.request_redraw();
}

/// The absolute row of a visible row of a pane.
fn absolute_row(app: &App, pane: PaneId, row: u16) -> usize {
    let p = &app.panes[&pane];
    let t = p.session.lock();
    t.screen().pages.active_y(0).saturating_sub(p.scroll) + row as usize
}

/// True when the program wants mouse reports and shift is not held.
fn tracking(ws: &WinState, app: &App, pane: PaneId) -> Option<termoil_input::MouseModes> {
    if ws.mods.shift_key() {
        return None;
    }
    let m = inspect::mouse_modes(&app.panes.get(&pane)?.session.lock());
    (m.tracking != MouseTracking::Off).then_some(m)
}

/// Sends a mouse report for a pane; returns whether the program took it.
fn report(
    ws: &mut WinState, app: &App, pane: PaneId, kind: MouseEventKind, button: MouseButton, col: u16, row: u16,
    px: (u32, u32),
) -> bool {
    let Some(modes) = tracking(ws, app, pane) else { return false };
    let ev = MouseEvent {
        kind,
        button,
        col: col.into(),
        row: row.into(),
        pixel_x: px.0,
        pixel_y: px.1,
        mods: crate::gui::input::modifiers(ws.mods),
    };
    let mut out = Vec::new();
    if encode_mouse(&ev, &modes, ws.mouse.last_report, &mut out) {
        ws.mouse.last_report = Some((col.into(), row.into()));
        let _ = app.panes[&pane].session.write(&out);
    }
    true
}

/// A file dropped on the window: its path is pasted into the focused pane, quoted for the shell
/// when it has spaces, followed by a space.
pub fn dropped_file(ws: &mut WinState, app: &mut App, path: &std::path::Path) {
    let Some(pane) = focus_of(ws, app) else { return };
    let text = quote_path(&path.to_string_lossy());
    let _ = view::paste_text(app, pane, &format!("{text} "));
}

/// Quotes a path for the shell when it needs it: double quotes on Windows, single quotes elsewhere.
pub fn quote_path(p: &str) -> String {
    if !p.contains([' ', '\'', '"', '&', '(', ')', ';', '$']) {
        return p.to_string();
    }
    if cfg!(windows) { format!("\"{p}\"") } else { format!("'{}'", p.replace('\'', "'\\''")) }
}

/// Moves the split being dragged by the pointer's movement since the last move, as a share of the
/// window. Returns true while a divider is being dragged.
fn drag_divider(ws: &mut WinState, app: &mut App, x: f64, y: f64) -> bool {
    let Some((pane, axis, (lx, ly))) = ws.mouse.divider else { return false };
    let size = ws.window.inner_size();
    let delta = match axis {
        crate::model::Axis::Horizontal => (x - lx) / size.width.max(1) as f64,
        crate::model::Axis::Vertical => (y - ly) / size.height.max(1) as f64,
    };
    if delta.abs() < 0.002 {
        return true;
    }
    if let Some(at) = app.model.locate(pane) {
        app.model.windows[at.win].tabs[at.tab].root.resize(pane, axis, delta as f32);
        app.effects.push(crate::app::Effect::Relayout(ws.id));
    }
    ws.mouse.divider = Some((pane, axis, (x, y)));
    true
}

/// Underlines the link under the pointer: an OSC 8 hyperlink always, a URL or path in the text
/// while Ctrl is held (Ctrl+click opens it).
fn update_hover(ws: &mut WinState, app: &App, pane: PaneId, row: u16, col: u16) {
    let Some(p) = app.panes.get(&pane) else { return };
    let span = {
        let t = p.session.lock();
        let y = t.screen().pages.active_y(0).saturating_sub(p.scroll) + row as usize;
        crate::links::span_at(&t, y, col, ws.mods.control_key()).map(|(rows, _)| (pane, rows))
    };
    set_hover(ws, span);
}

/// Sets the hovered link, redrawing when it changed.
fn set_hover(ws: &mut WinState, hover: Option<crate::links::Hover>) {
    if ws.hover != hover {
        ws.hover = hover;
        ws.window.request_redraw();
    }
}

/// The pointer moved: extend a selection being dragged, or report motion.
pub fn cursor_moved(ws: &mut WinState, app: &mut App, x: f64, y: f64) {
    ws.mouse.pos = (x, y);
    hover_tab_bar(ws, x, y);
    if drag_divider(ws, app, x, y) {
        return;
    }
    let Some((pane, col, row, px)) = ws.pane_at(x, y) else {
        set_hover(ws, None);
        return;
    };
    update_hover(ws, app, pane, row, col);
    if app.config.mouse.focus_follows_mouse && ws.mouse.selecting.is_none() && focus_of(ws, app) != Some(pane) {
        let _ = crate::actions::focus_pane(app, pane);
    }
    if let Some(sel_pane) = ws.mouse.selecting {
        if sel_pane == pane {
            let ay = absolute_row(app, pane, row);
            let p = app.panes.get_mut(&pane).expect("pane under pointer");
            if let Some(sel) = &p.selection {
                sel.update(&mut p.session.lock().screen_mut().pages, ay, col);
            }
            ws.window.request_redraw();
        }
        return;
    }
    let button = if ws.mouse.buttons & 1 != 0 {
        MouseButton::Left
    } else if ws.mouse.buttons & 2 != 0 {
        MouseButton::Middle
    } else if ws.mouse.buttons & 4 != 0 {
        MouseButton::Right
    } else {
        MouseButton::None
    };
    report(ws, app, pane, MouseEventKind::Motion, button, col, row, px);
}

/// A mouse button went down or up.
pub fn button(ws: &mut WinState, app: &mut App, state: ElementState, b: winit::event::MouseButton) {
    note_panel(ws);
    let (x, y) = ws.mouse.pos;
    // The title strip Termoil draws on macOS moves the window, as the title bar it stands in for does.
    if state == ElementState::Pressed && y < ws.title_h as f64 {
        let _ = ws.window.drag_window();
        return;
    }
    let bar_y = y - ws.title_h as f64;
    if state == ElementState::Pressed && bar_y >= 0.0 && bar_y < ws.tab_bar_h as f64 {
        press_tab_bar(ws, app, x, b);
        return;
    }
    if state == ElementState::Released
        && let Some(from) = ws.mouse.tab_drag.take()
    {
        drop_tab(ws, app, from, x);
        return;
    }
    if b == winit::event::MouseButton::Left {
        if state == ElementState::Released && ws.mouse.divider.take().is_some() {
            return;
        }
        if state == ElementState::Pressed
            && let Some((pane, axis)) = ws.divider_at(x, y)
        {
            ws.mouse.divider = Some((pane, axis, (x, y)));
            return;
        }
    }
    let Some((pane, col, row, px)) = ws.pane_at(x, y) else { return };
    let (mb, bit) = match b {
        winit::event::MouseButton::Left => (MouseButton::Left, 1),
        winit::event::MouseButton::Middle => (MouseButton::Middle, 2),
        winit::event::MouseButton::Right => (MouseButton::Right, 4),
        winit::event::MouseButton::Back => (MouseButton::Back, 8),
        winit::event::MouseButton::Forward => (MouseButton::Forward, 16),
        winit::event::MouseButton::Other(_) => return,
    };
    let pressed = state == ElementState::Pressed;
    if pressed && mb == MouseButton::Left && ws.mods.control_key() && open_link(app, pane, row, col) {
        return;
    }
    if pressed {
        ws.mouse.buttons |= bit;
        if focus_of(ws, app) != Some(pane) {
            let _ = crate::actions::focus_pane(app, pane);
        }
    } else {
        ws.mouse.buttons &= !bit;
    }
    let kind = if pressed { MouseEventKind::Press } else { MouseEventKind::Release };
    if report(ws, app, pane, kind, mb, col, row, px) {
        return;
    }
    match (mb, pressed) {
        (MouseButton::Left, true) => start_selection(ws, app, pane, col, row),
        (MouseButton::Left, false) => finish_selection(ws, app),
        (MouseButton::Right, true) => right_click(app, pane),
        (MouseButton::Middle, true) if !cfg!(windows) => middle_click_paste(app, pane),
        _ => {}
    }
}

/// Opens the link under a Ctrl+click: an OSC 8 hyperlink, a URL or a path. Returns false when the
/// cell has no link, so the click goes on to the program or the selection.
fn open_link(app: &App, pane: PaneId, row: u16, col: u16) -> bool {
    let Some(p) = app.panes.get(&pane) else { return false };
    let link = {
        let t = p.session.lock();
        let y = t.screen().pages.active_y(0).saturating_sub(p.scroll) + row as usize;
        crate::links::link_at(&t, y, col)
    };
    let Some(link) = link else { return false };
    let cwd = p.cwd.as_deref().and_then(crate::app::cwd_path).or_else(|| p.session.start_cwd().cloned());
    let opener = app.config.openers.path_command(crate::platform::on_path("unluminous"));
    let opener = if matches!(link, crate::links::Link::Url(_)) { String::new() } else { opener };
    crate::links::open(&link, &opener, cwd.as_deref()).is_some()
}

/// What a click selects: one click by cell, two by word, three by line, four the output of the
/// command under the pointer (between its OSC 133 marks), and alt with any count a rectangle.
pub fn click_selection_mode(count: u8, alt: bool) -> SelectionMode {
    match count {
        _ if alt => SelectionMode::Block,
        2 => SelectionMode::Word,
        3 => SelectionMode::Line,
        4 => SelectionMode::Semantic,
        _ => SelectionMode::Char,
    }
}

/// Starts a selection by the number of clicks in a row on the same cell (`click_selection_mode`).
fn start_selection(ws: &mut WinState, app: &mut App, pane: PaneId, col: u16, row: u16) {
    let ay = absolute_row(app, pane, row);
    let count = match ws.mouse.last_click {
        Some((at, cell, n)) if at.elapsed() < MULTI_CLICK && cell == (ay, col) => n % 4 + 1,
        _ => 1,
    };
    ws.mouse.last_click = Some((Instant::now(), (ay, col), count));
    let mode = click_selection_mode(count, ws.mods.alt_key());
    let p = app.panes.get_mut(&pane).expect("pane under pointer");
    view::clear_selection(p);
    let sel = Selection::new(&mut p.session.lock().screen_mut().pages, mode, ay, col);
    p.selection = Some(sel);
    p.selection_empty = count == 1 && mode == SelectionMode::Char;
    ws.mouse.selecting = Some(pane);
    ws.window.request_redraw();
}

/// Ends a drag: a click without movement leaves no selection; otherwise copy when the
/// configuration asks for copy on select.
fn finish_selection(ws: &mut WinState, app: &mut App) {
    let Some(pane) = ws.mouse.selecting.take() else { return };
    let moved = {
        let Some(p) = app.panes.get(&pane) else { return };
        let t = p.session.lock();
        p.selection.as_ref().and_then(|s| s.range(&t.screen().pages, "")).is_some_and(|r| r.start != r.end)
    };
    let p = app.panes.get_mut(&pane).expect("pane checked");
    if p.selection_empty && !moved {
        view::clear_selection(p);
    }
    p.selection_empty = false;
    if app.config.clipboard.copy_on_select
        && let Some(text) = view::selected_text(app, pane)
    {
        app.clipboard.set(&text);
    }
    if cfg!(target_os = "linux")
        && let Some(text) = view::selected_text(app, pane)
    {
        crate::platform::set_primary_selection(&text);
    }
    ws.window.request_redraw();
}

/// Middle click pastes the primary selection on Linux, which holds the text most recently
/// selected in any program, and the clipboard on other platforms.
fn middle_click_paste(app: &mut App, pane: PaneId) {
    let primary = if cfg!(target_os = "linux") { crate::platform::primary_selection() } else { None };
    match primary.filter(|t| !t.is_empty()) {
        Some(text) => {
            let _ = view::paste_text(app, pane, &text);
        }
        None => {
            let _ = app.run_for_person(
                &termoil_protocol::ActionCall { action: "paste".into(), args: Map::new() },
                Asked::Binding,
            );
        }
    }
}

/// Right click copies the selection when there is one, and pastes otherwise.
fn right_click(app: &mut App, pane: PaneId) {
    let name = if view::selected_text(app, pane).is_some() { "copy" } else { "paste" };
    let mut args = Map::new();
    args.insert("pane".into(), pane.into());
    let _ =
        app.run_for_person(&termoil_protocol::ActionCall { action: name.into(), args: args.clone() }, Asked::Binding);
    if name == "copy" {
        let _ = app
            .run_for_person(&termoil_protocol::ActionCall { action: "clear-selection".into(), args }, Asked::Binding);
    }
}

/// A click in the tab bar switches to the tab under it.
/// A button went down in the tab bar. A left click on a tab shows it and may start dragging it, on its
/// cross closes it, on the plus opens a new tab, and on empty space moves the window; a middle click on
/// a tab closes it. Closing and
/// opening go through `run_action` (`close-tab`, `new-tab`), the same as a keybinding or the CLI.
fn press_tab_bar(ws: &mut WinState, app: &mut App, x: f64, b: winit::event::MouseButton) {
    use winit::event::MouseButton as B;
    let hit = crate::gui::tab_bar::hit(&ws.tab_layout, x, ws.cell().0);
    let tab_pane = |app: &App, i: usize| {
        let wi = app.model.window_index(ws.id)?;
        app.model.windows[wi].tabs.get(i).map(|t| t.focus)
    };
    match (b, hit) {
        (B::Left, Some(TabHit::Tab(i))) => {
            ws.mouse.tab_drag = Some(i);
            if let Some(pane) = tab_pane(app, i) {
                let _ = crate::actions::focus_pane(app, pane);
            }
        }
        (B::Left, Some(TabHit::Close(i))) | (B::Middle, Some(TabHit::Tab(i) | TabHit::Close(i))) => {
            if let Some(pane) = tab_pane(app, i) {
                let args = Map::from_iter([("pane".to_string(), serde_json::json!(pane))]);
                let _ = app
                    .run_for_person(&termoil_protocol::ActionCall { action: "close-tab".into(), args }, Asked::Binding);
            }
        }
        (B::Left, Some(TabHit::NewTab)) => {
            let _ = app.run_for_person(
                &termoil_protocol::ActionCall { action: "new-tab".into(), args: Map::new() },
                Asked::Binding,
            );
        }
        // The empty part of the bar moves the window, as a title bar does. With two or more tabs the
        // bar is where the person reaches to drag the window, and a press there did nothing.
        (B::Left, None) => {
            let _ = ws.window.drag_window();
        }
        _ => {}
    }
    ws.tab_hover = None;
    ws.window.request_redraw();
}

/// The tab under a window x in the tab bar.
fn tab_index_at(ws: &WinState, x: f64) -> Option<usize> {
    match crate::gui::tab_bar::hit(&ws.tab_layout, x, ws.cell().0)? {
        TabHit::Tab(i) | TabHit::Close(i) => Some(i),
        TabHit::NewTab => None,
    }
}

/// Tracks what in the tab bar is under the pointer, redrawing when it changed.
fn hover_tab_bar(ws: &mut WinState, x: f64, y: f64) {
    let y = y - ws.title_h as f64;
    let hover = if y >= 0.0 && y < ws.tab_bar_h as f64 {
        crate::gui::tab_bar::hit(&ws.tab_layout, x, ws.cell().0)
    } else {
        None
    };
    if hover != ws.tab_hover {
        ws.tab_hover = hover;
        ws.window.request_redraw();
    }
}

/// The pointer left the window: nothing in the tab bar is under it any more.
pub fn cursor_left(ws: &mut WinState) {
    hover_tab_bar(ws, -1.0, -1.0);
}

/// Ends a tab drag: the tab moves to the place under the pointer (the end when past the last tab).
fn drop_tab(ws: &mut WinState, app: &mut App, from: usize, x: f64) {
    let Some(wi) = app.model.window_index(ws.id) else { return };
    let n = app.model.windows[wi].tabs.len();
    let to = tab_index_at(ws, x).unwrap_or(n - 1);
    if crate::model::move_tab(&mut app.model.windows[wi], from, to) {
        app.effects.push(crate::app::Effect::Relayout(ws.id));
    }
}

/// The wheel: reports to a tracking program, arrow keys on the alternate screen (mode 1007), and
/// scrollback otherwise.
pub fn wheel(ws: &mut WinState, app: &mut App, delta: MouseScrollDelta) {
    let (x, y) = ws.mouse.pos;
    let Some((pane, col, row, px)) = ws.pane_at(x, y) else { return };
    let (_, ch) = ws.cell();
    let lines = match delta {
        MouseScrollDelta::LineDelta(_, dy) => (dy * app.config.mouse.scroll_multiplier as f32).round() as i32,
        MouseScrollDelta::PixelDelta(p) => whole_rows(&mut ws.mouse.wheel_rest, p.y, ch),
    };
    if lines == 0 {
        return;
    }
    let b = if lines > 0 { MouseButton::WheelUp } else { MouseButton::WheelDown };
    if tracking(ws, app, pane).is_some() {
        for _ in 0..lines.unsigned_abs().min(10) {
            ws.mouse.last_report = None;
            report(ws, app, pane, MouseEventKind::Press, b, col, row, px);
        }
        return;
    }
    let alt_arrows = app.panes.get(&pane).is_some_and(|p| {
        let t = p.session.lock();
        t.is_alt_screen() && t.mode(Mode::AlternateScroll)
    });
    if alt_arrows {
        let key = if lines > 0 { NamedKey::Up } else { NamedKey::Down };
        for _ in 0..lines.unsigned_abs() {
            send_key(app, pane, &KeyEvent::press(Key::Named(key), termoil_input::Modifiers::NONE));
        }
        return;
    }
    view::scroll_by(app, pane, lines as isize);
}

/// The whole rows a trackpad delta of `dy` pixels scrolls with rows `ch` pixels high, adding what
/// earlier deltas left over in `rest` and keeping the new remainder there. A change of direction
/// starts from zero, so a reversed scroll moves at once.
fn whole_rows(rest: &mut f64, dy: f64, ch: u32) -> i32 {
    let step = dy / f64::from(ch.max(1));
    let carried = if *rest * step < 0.0 { 0.0 } else { *rest };
    let total = carried + step;
    let rows = total.trunc();
    *rest = total - rows;
    rows as i32
}

#[cfg(test)]
mod tests {
    use super::{click_selection_mode, quote_path, whole_rows};

    /// Small trackpad deltas add up to rows instead of each rounding to nothing (task-2630).
    #[test]
    fn small_trackpad_deltas_add_up_to_rows() {
        let mut rest = 0.0;
        let moved: i32 = (0..10).map(|_| whole_rows(&mut rest, 8.0, 40)).sum();
        assert_eq!(moved, 2, "ten deltas of a fifth of a row scroll two rows");
        assert_eq!(whole_rows(&mut rest, 100.0, 40), 2);
        assert!((rest - 0.5).abs() < 1e-9);
        assert_eq!(whole_rows(&mut rest, -20.0, 40), 0, "a reversed scroll drops the old remainder");
        assert!((rest + 0.5).abs() < 1e-9);
    }
    use termoil_vt::selection::SelectionMode;

    /// Clicks in a row select a cell, a word, a line, then a command's output; alt a rectangle.
    #[test]
    fn clicks_choose_the_selection() {
        assert_eq!(click_selection_mode(1, false), SelectionMode::Char);
        assert_eq!(click_selection_mode(2, false), SelectionMode::Word);
        assert_eq!(click_selection_mode(3, false), SelectionMode::Line);
        assert_eq!(click_selection_mode(4, false), SelectionMode::Semantic);
        assert_eq!(click_selection_mode(2, true), SelectionMode::Block);
    }

    /// Paths with spaces are quoted for the shell; plain paths are left alone.
    #[test]
    fn dropped_paths_are_quoted_when_needed() {
        assert_eq!(quote_path("notes.txt"), "notes.txt");
        let quoted = quote_path("my notes.txt");
        if cfg!(windows) {
            assert_eq!(quoted, "\"my notes.txt\"");
        } else {
            assert_eq!(quoted, "'my notes.txt'");
        }
    }
}
