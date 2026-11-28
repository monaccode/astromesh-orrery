//! The event loop: loads the session, spawns panes, routes keys and draws. Every decision lives in
//! `app`, `detect`, `layout` and `ui`; this module only performs the resulting actions.

use std::collections::HashMap;
use std::io::{self, Stdout, Write};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::MutexGuard;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, Event, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::terminal::{
    self, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::crossterm::{cursor, execute};
use ratatui::layout::Rect;

use crate::RunOptions;
use crate::app::{Action, App, parse_leader};
use crate::detect::{Activity, PaneState, pane_state};
use crate::layout::{inner, pane_rects};
use crate::mcp::panes::{PaneHost, PaneInfo, PaneRequest, PaneService};
use crate::pane::{Pane, PaneEvent, PaneId, Term};
use crate::session::{PaneKind, PaneSpec, Session, Split, Tab, launch_for};
use crate::ui::{PaneView, draw};

/// How long to wait for terminal input before looking at pane events again.
const POLL: Duration = Duration::from_millis(16);
/// Redraw at least this often, so "needs you" appears without any event.
const TICK: Duration = Duration::from_millis(250);
const FALLBACK_LEADER: &str = "ctrl+space";

/// The session to save: `base` settings with the app's tabs, in order, holding each pane's spec.
fn session_from(app: &App, specs: &HashMap<PaneId, PaneSpec>, base: &Session) -> Session {
    Session {
        tabs: app
            .tabs
            .iter()
            .map(|t| Tab {
                name: t.name.clone(),
                split: t.split.clone(),
                panes: t
                    .panes
                    .iter()
                    .filter_map(|id| specs.get(id).cloned())
                    .collect(),
            })
            .collect(),
        ..base.clone()
    }
}

/// Bytes typed for one pane within one input batch, and how many keys produced them.
#[derive(Debug, PartialEq)]
struct Typed {
    id: PaneId,
    bytes: Vec<u8>,
    keys: usize,
}

/// Joins the sends of one input batch into one write per pane, in the order panes first appear.
fn coalesce(sends: Vec<(PaneId, Vec<u8>)>) -> Vec<Typed> {
    let mut out: Vec<Typed> = Vec::new();
    for (id, bytes) in sends {
        match out.iter_mut().find(|t| t.id == id) {
            Some(t) => {
                t.bytes.extend_from_slice(&bytes);
                t.keys += 1;
            }
            None => out.push(Typed { id, bytes, keys: 1 }),
        }
    }
    out
}

/// A terminal hands a paste to Orrery as a burst of key events. When the pane asked for
/// bracketed paste, a burst of several keys holding a newline is framed as a paste, so the CLI
/// takes it as text instead of submitting at the first Enter.
fn frame_input(bytes: Vec<u8>, keys: usize, bracketed_paste: bool) -> Vec<u8> {
    if !(bracketed_paste && keys > 1 && bytes.contains(&b'\r')) {
        return bytes;
    }
    [b"\x1b[200~".as_slice(), &bytes, b"\x1b[201~"].concat()
}

/// A pane slot: a process (running or exited), or a spawn failure shown as text.
enum Slot {
    Live(Pane),
    Failed {
        spec: PaneSpec,
        screen: Box<vt100::Parser>,
    },
}

struct Entry {
    slot: Slot,
    last_input: Option<Instant>,
    had_output_since_input: bool,
}

impl Entry {
    fn spec(&self) -> &PaneSpec {
        match &self.slot {
            Slot::Live(p) => &p.spec,
            Slot::Failed { spec, .. } => spec,
        }
    }

    fn state(&self, now: Instant, idle_ms: u64) -> PaneState {
        match &self.slot {
            Slot::Failed { .. } => PaneState::Exited(None),
            Slot::Live(p) => pane_state(
                &Activity {
                    last_output: p.last_output(),
                    last_input: self.last_input,
                    had_output_since_input: self.had_output_since_input,
                    exit_code: p.exit_code(),
                },
                now,
                idle_ms,
            ),
        }
    }

    /// Writes `bytes` to a live pane as typed input.
    fn type_in(&mut self, bytes: &[u8]) -> Result<()> {
        let Slot::Live(p) = &mut self.slot else {
            anyhow::bail!("the pane never started");
        };
        p.write(bytes)?;
        self.last_input = Some(Instant::now());
        self.had_output_since_input = false;
        Ok(())
    }

    fn screen_text(&self) -> String {
        match &self.slot {
            Slot::Live(p) => p.screen_text(),
            Slot::Failed { screen, .. } => screen.screen().contents(),
        }
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        match &mut self.slot {
            // A failed resize keeps the old size; the pane still works.
            Slot::Live(p) => {
                let _ = p.resize(rows.max(1), cols.max(1));
            }
            Slot::Failed { screen, .. } => screen.set_size(nz(rows), nz(cols)),
        }
    }
}

fn nz(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

/// The pane's title: its label, else what it runs.
fn title(spec: &PaneSpec) -> String {
    if let Some(label) = &spec.label {
        return label.clone();
    }
    match spec.kind {
        PaneKind::Claude => "claude".into(),
        PaneKind::Codex => "codex".into(),
        PaneKind::Shell => "shell".into(),
        PaneKind::Command => spec.command.clone().unwrap_or_else(|| "command".into()),
    }
}

fn new_spec(kind: PaneKind) -> PaneSpec {
    PaneSpec {
        kind,
        command: None,
        args: vec![],
        cwd: None,
        label: None,
    }
}

/// The area the panes share: the terminal minus the tab bar and the status bar, as `ui::draw`.
fn body(size: Rect) -> Rect {
    Rect::new(
        size.x,
        size.y.saturating_add(1),
        size.width,
        size.height.saturating_sub(2),
    )
}

fn restore_terminal(keyboard_flags: bool) {
    let mut out = io::stdout();
    if keyboard_flags {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(out, LeaveAlternateScreen, cursor::Show);
    let _ = disable_raw_mode();
    let _ = out.flush();
}

/// Owns raw mode and the alternate screen: restores the terminal when dropped, and from the
/// panic hook before the panic message prints.
struct TerminalGuard {
    keyboard_flags: bool,
}

impl TerminalGuard {
    fn enter() -> Result<TerminalGuard> {
        enable_raw_mode().context("enabling raw mode")?;
        let keyboard_flags = matches!(terminal::supports_keyboard_enhancement(), Ok(true));
        // From here on every exit path, `?` included, restores through `Drop`.
        let guard = TerminalGuard { keyboard_flags };
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal(keyboard_flags);
            previous(info);
        }));
        execute!(io::stdout(), EnterAlternateScreen).context("entering the alternate screen")?;
        if keyboard_flags {
            execute!(
                io::stdout(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .context("enabling keyboard enhancement")?;
        }
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal(self.keyboard_flags);
    }
}

/// A pane's screen for one draw: locked while a process may still write to it.
enum Screen<'a> {
    Locked(MutexGuard<'a, Term>),
    Owned(&'a vt100::Parser),
}

impl Screen<'_> {
    fn get(&self) -> &vt100::Screen {
        match self {
            Screen::Locked(g) => g.screen(),
            Screen::Owned(p) => p.screen(),
        }
    }
}

struct Runtime {
    project: PathBuf,
    session: Session,
    app: App,
    entries: HashMap<PaneId, Entry>,
    next_id: PaneId,
    events: Sender<PaneEvent>,
    size: Rect,
    save_error: Option<String>,
    /// Pane-tool waits still pending, re-checked every tick.
    pane_service: PaneService,
}

impl Runtime {
    /// Inner `(rows, cols)` of each pane of `tab`, in order.
    fn sizes(&self, tab: usize) -> Vec<(u16, u16)> {
        let Some(t) = self.app.tabs.get(tab) else {
            return vec![];
        };
        pane_rects(body(self.size), t.panes.len(), t.split.clone())
            .into_iter()
            .map(|r| {
                let r = inner(r);
                (r.height.max(1), r.width.max(1))
            })
            .collect()
    }

    /// Starts `spec` as a new, focused pane at the end of `tab`, then resizes the tab's panes.
    /// A spawn failure becomes a pane whose screen shows the error.
    fn spawn(&mut self, tab: usize, spec: PaneSpec) {
        if tab >= self.app.tabs.len() {
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.app.add_pane(tab, id);
        let (rows, cols) = self.sizes(tab).last().copied().unwrap_or((1, 1));
        let spawned = launch_for(&spec, &self.project)
            .and_then(|l| Pane::spawn(id, spec.clone(), &l, rows, cols, self.events.clone()));
        let slot = match spawned {
            Ok(pane) => Slot::Live(pane),
            Err(e) => {
                let mut screen = Box::new(vt100::Parser::new(nz(rows), nz(cols), 0));
                let text = format!("could not start the pane: {e:#}").replace('\n', "\r\n");
                screen.process(text.as_bytes());
                Slot::Failed { spec, screen }
            }
        };
        self.entries.insert(
            id,
            Entry {
                slot,
                last_input: None,
                had_output_since_input: false,
            },
        );
        self.relayout(tab);
    }

    /// Resizes every pane of `tab` to its current rect.
    fn relayout(&mut self, tab: usize) {
        let sizes = self.sizes(tab);
        let Some(t) = self.app.tabs.get(tab) else {
            return;
        };
        for (id, (rows, cols)) in t.panes.iter().zip(sizes) {
            if let Some(e) = self.entries.get_mut(id) {
                e.resize(rows, cols);
            }
        }
    }

    fn relayout_all(&mut self) {
        for tab in 0..self.app.tabs.len() {
            self.relayout(tab);
        }
    }

    fn pane_event(&mut self, ev: PaneEvent) {
        if let PaneEvent::Output(id) = ev
            && let Some(e) = self.entries.get_mut(&id)
        {
            e.had_output_since_input = true;
        }
    }

    fn states(&self) -> HashMap<PaneId, PaneState> {
        let now = Instant::now();
        let idle = self.session.idle_ms;
        self.entries
            .iter()
            .map(|(id, e)| (*id, e.state(now, idle)))
            .collect()
    }

    fn save(&mut self) {
        let specs = self
            .entries
            .iter()
            .map(|(id, e)| (*id, e.spec().clone()))
            .collect();
        self.session = session_from(&self.app, &specs, &self.session);
        self.save_error = self
            .session
            .save(&self.project)
            .err()
            .map(|e| format!("could not save the session: {e:#}"));
    }

    /// Writes what was typed into a pane, framed as a paste when it is one.
    fn send(&mut self, typed: Typed) {
        if let Some(e) = self.entries.get_mut(&typed.id)
            && let Slot::Live(p) = &e.slot
        {
            let bracketed = p.screen().screen().bracketed_paste();
            let bytes = frame_input(typed.bytes, typed.keys, bracketed);
            // Writing to an exited pane fails, and there is nothing to do about it.
            let _ = e.type_in(&bytes);
        }
    }

    /// Answers the pane-tool requests queued on `rx` and re-checks pending waits, without
    /// blocking. Returns whether any request arrived (the screen may need a redraw).
    fn serve_pane_requests(&mut self, rx: &Receiver<PaneRequest>) -> bool {
        let mut service = std::mem::take(&mut self.pane_service);
        let changed = service.serve(self, rx);
        self.pane_service = service;
        changed
    }

    /// Writes the batch's pending sends, one write per pane.
    fn flush(&mut self, pending: &mut Vec<(PaneId, Vec<u8>)>) {
        for typed in coalesce(std::mem::take(pending)) {
            self.send(typed);
        }
    }

    /// Performs `action`; returns `false` to quit.
    fn apply(&mut self, action: Action) -> bool {
        match action {
            Action::Send(id, bytes) => self.send(Typed { id, bytes, keys: 1 }),
            Action::Spawn { tab, kind } => self.spawn(tab, new_spec(kind)),
            Action::Close(id) => {
                let tab = self.app.tabs.iter().position(|t| t.panes.contains(&id));
                let tabs_before = self.app.tabs.len();
                self.app.remove_pane(id);
                // Dropping the pane kills its process.
                self.entries.remove(&id);
                // An emptied tab may have been dropped; then nothing is left to lay out.
                if let Some(tab) = tab
                    && self.app.tabs.len() == tabs_before
                {
                    self.relayout(tab);
                }
            }
            Action::NewTab => {
                let name = format!("tab{}", self.app.tabs.len() + 1);
                let tab = self.app.add_tab(name, Split::Vertical);
                self.app.active = tab;
                self.spawn(tab, new_spec(PaneKind::Shell));
            }
            Action::Save => self.save(),
            Action::Quit => return false,
            Action::Redraw => {}
        }
        true
    }

    fn draw(&self, terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
        let states = self.states();
        let screens: Vec<(PaneId, String, PaneState, Screen)> = self
            .entries
            .iter()
            .map(|(id, e)| {
                let screen = match &e.slot {
                    Slot::Live(p) => Screen::Locked(p.screen()),
                    Slot::Failed { screen, .. } => Screen::Owned(screen),
                };
                (*id, title(e.spec()), states[id], screen)
            })
            .collect();
        let views: Vec<PaneView> = screens
            .iter()
            .map(|(id, title, state, screen)| PaneView {
                id: *id,
                title: title.clone(),
                state: *state,
                screen: screen.get(),
            })
            .collect();
        terminal
            .draw(|f| draw(f, &self.app, &views))
            .context("drawing")?;
        Ok(())
    }
}

/// The panes as the pane tools see them.
impl PaneHost for Runtime {
    fn panes(&self) -> Vec<PaneInfo> {
        let now = Instant::now();
        let mut panes: Vec<PaneInfo> = self
            .entries
            .iter()
            .map(|(id, e)| PaneInfo {
                id: *id,
                kind: e.spec().kind.clone(),
                label: title(e.spec()),
                state: e.state(now, self.session.idle_ms),
                last_output: match &e.slot {
                    Slot::Live(p) => p.last_output(),
                    Slot::Failed { .. } => now,
                },
            })
            .collect();
        panes.sort_by_key(|p| p.id);
        panes
    }

    fn screen_text(&self, id: PaneId) -> Option<String> {
        self.entries.get(&id).map(Entry::screen_text)
    }

    fn write(&mut self, id: PaneId, bytes: &[u8]) -> std::result::Result<(), String> {
        let e = self.entries.get_mut(&id).ok_or("no such pane")?;
        e.type_in(bytes).map_err(|err| format!("{err:#}"))
    }

    /// Opens the pane at the end of the active tab, keeping the user's focus where it was.
    fn spawn(&mut self, kind: PaneKind) -> std::result::Result<PaneId, String> {
        if self.app.tabs.is_empty() {
            self.app.add_tab("main".into(), Split::Vertical);
            self.app.active = 0;
        }
        let tab = self.app.active.min(self.app.tabs.len() - 1);
        let focus = self.app.tabs[tab].focus;
        let had_panes = !self.app.tabs[tab].panes.is_empty();
        let id = self.next_id;
        Runtime::spawn(self, tab, new_spec(kind));
        if had_panes {
            self.app.tabs[tab].focus = focus;
        }
        match self.entries.get(&id).map(|e| &e.slot) {
            Some(Slot::Live(_)) => Ok(id),
            Some(Slot::Failed { screen, .. }) => Err(format!(
                "pane {id} did not start: {}",
                screen.screen().contents().trim()
            )),
            None => Err("the pane was not created".into()),
        }
    }
}

/// Runs the multiplexer until the user quits.
pub fn run(opts: RunOptions) -> Result<()> {
    let project = opts.project_dir;
    let (session, warning) = Session::load(&project);
    if let Some(w) = warning {
        eprintln!("orrery: {w}");
    }
    let leader = parse_leader(&session.leader).unwrap_or_else(|e| {
        eprintln!("orrery: {e:#}; using {FALLBACK_LEADER}");
        parse_leader(FALLBACK_LEADER).expect("the fallback leader parses")
    });

    let guard = TerminalGuard::enter()?;
    let mut terminal =
        Terminal::new(CrosstermBackend::new(io::stdout())).context("creating the terminal")?;
    let (cols, rows) = terminal::size().context("reading the terminal size")?;
    let (tx, rx) = mpsc::channel();
    let mut rt = Runtime {
        project,
        session,
        app: App::new(leader),
        entries: HashMap::new(),
        next_id: 1,
        events: tx,
        size: Rect::new(0, 0, cols, rows),
        save_error: None,
        pane_service: PaneService::default(),
    };
    for tab in rt.session.tabs.clone() {
        let ti = rt.app.add_tab(tab.name, tab.split);
        for spec in tab.panes {
            rt.spawn(ti, spec);
        }
    }
    // A restored tab starts focused on its first pane.
    for t in &mut rt.app.tabs {
        t.focus = 0;
    }

    // No pane bridge until an MCP server is started for this session.
    let result = event_loop(&mut rt, &mut terminal, &rx, None);
    // Dropping the panes kills their processes.
    rt.entries.clear();
    drop(terminal);
    drop(guard);
    if let Some(e) = &rt.save_error {
        eprintln!("orrery: {e}");
    }
    result
}

fn event_loop(
    rt: &mut Runtime,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    rx: &Receiver<PaneEvent>,
    pane_requests: Option<&Receiver<PaneRequest>>,
) -> Result<()> {
    let mut dirty = true;
    let mut last_draw = Instant::now();
    loop {
        while let Ok(ev) = rx.try_recv() {
            rt.pane_event(ev);
            dirty = true;
        }
        if let Some(requests) = pane_requests {
            dirty |= rt.serve_pane_requests(requests);
        }
        // Wait briefly for input, then take everything already queued without waiting. What is
        // typed in the batch is written per pane at the end of it, or before any other action.
        let mut timeout = POLL;
        let mut pending: Vec<(PaneId, Vec<u8>)> = Vec::new();
        while event::poll(timeout).context("polling terminal input")? {
            timeout = Duration::ZERO;
            match event::read().context("reading terminal input")? {
                Event::Key(key) => {
                    let states = rt.states();
                    let lookup = |id| states.get(&id).copied().unwrap_or(PaneState::Running);
                    for action in rt.app.handle_key(key, &lookup) {
                        if let Action::Send(id, bytes) = action {
                            pending.push((id, bytes));
                            continue;
                        }
                        rt.flush(&mut pending);
                        if !rt.apply(action) {
                            return Ok(());
                        }
                    }
                }
                Event::Resize(cols, rows) => {
                    rt.flush(&mut pending);
                    rt.size = Rect::new(0, 0, cols, rows);
                    terminal.autoresize().context("resizing the terminal")?;
                    rt.relayout_all();
                }
                _ => continue,
            }
            dirty = true;
        }
        rt.flush(&mut pending);
        if dirty || last_draw.elapsed() >= TICK {
            rt.draw(terminal)?;
            last_draw = Instant::now();
            dirty = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::parse_leader;
    use crate::session::{PaneKind, Split};

    fn spec(kind: PaneKind) -> PaneSpec {
        PaneSpec {
            kind,
            command: None,
            args: vec![],
            cwd: None,
            label: None,
        }
    }

    /// A runtime with no terminal: enough to own panes and serve pane tools.
    fn headless(project: &std::path::Path) -> (Runtime, Receiver<PaneEvent>) {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new(parse_leader("ctrl+g").unwrap());
        app.add_tab("main".into(), Split::Vertical);
        let rt = Runtime {
            project: project.to_path_buf(),
            session: Session::default_for(project),
            app,
            entries: HashMap::new(),
            next_id: 1,
            events: tx,
            size: Rect::new(0, 0, 120, 40),
            save_error: None,
            pane_service: PaneService::default(),
        };
        (rt, rx)
    }

    #[test]
    fn pane_tools_spawn_list_and_type_without_moving_focus() {
        use crate::mcp::panes::{PaneBridge, call};
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _events) = headless(dir.path());
        rt.spawn(0, spec(PaneKind::Shell));
        let (tx, requests) = mpsc::channel();
        let bridge = PaneBridge(tx);
        let tool = |name: &'static str, args: serde_json::Value| {
            let bridge = bridge.clone();
            std::thread::spawn(move || call(&bridge, name, args.as_object().unwrap()))
        };
        // Drives the loop side until the tool call answers.
        let serve = |rt: &mut Runtime, t: std::thread::JoinHandle<_>| {
            while !t.is_finished() {
                rt.serve_pane_requests(&requests);
                std::thread::sleep(POLL);
            }
            t.join().unwrap()
        };

        let spawned = serve(
            &mut rt,
            tool("spawn_pane", serde_json::json!({"kind": "shell"})),
        );
        assert_eq!(spawned.unwrap(), r#"{"id":2}"#);
        assert_eq!(rt.app.tabs[0].panes, vec![1, 2]);
        assert_eq!(rt.app.focused(), Some(1), "the user's focus stays put");

        let listed = serve(&mut rt, tool("list_panes", serde_json::json!({}))).unwrap();
        let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
        assert_eq!(listed[1]["id"], 2);
        assert_eq!(listed[1]["kind"], "shell");
        assert_eq!(listed[1]["label"], "shell");

        let sent = serve(
            &mut rt,
            tool(
                "send_to_pane",
                serde_json::json!({"id": 2, "text": "echo hi\n"}),
            ),
        );
        assert!(sent.is_ok(), "{sent:?}");
        assert!(rt.entries[&2].last_input.is_some());
        let unknown = serve(
            &mut rt,
            tool("send_to_pane", serde_json::json!({"id": 9, "text": "x"})),
        );
        assert!(unknown.unwrap_err().contains("no pane 9"));
    }

    #[test]
    fn sends_coalesce_per_pane_in_order() {
        let sends = vec![(1, b"a".to_vec()), (2, b"x".to_vec()), (1, b"\r".to_vec())];
        assert_eq!(
            coalesce(sends),
            vec![
                Typed {
                    id: 1,
                    bytes: b"a\r".to_vec(),
                    keys: 2
                },
                Typed {
                    id: 2,
                    bytes: b"x".to_vec(),
                    keys: 1
                },
            ]
        );
    }

    #[test]
    fn multi_key_burst_with_enter_is_a_paste_when_bracketed() {
        assert_eq!(
            frame_input(b"one\rtwo".to_vec(), 7, true),
            b"\x1b[200~one\rtwo\x1b[201~".to_vec()
        );
    }

    #[test]
    fn single_enter_is_not_a_paste() {
        assert_eq!(frame_input(b"\r".to_vec(), 1, true), b"\r".to_vec());
        // Alt+Enter is one key even though it is two bytes.
        assert_eq!(frame_input(b"\x1b\r".to_vec(), 1, true), b"\x1b\r".to_vec());
    }

    #[test]
    fn no_paste_framing_without_bracketed_paste_or_newline() {
        assert_eq!(frame_input(b"a\rb".to_vec(), 3, false), b"a\rb".to_vec());
        assert_eq!(frame_input(b"abc".to_vec(), 3, true), b"abc".to_vec());
    }

    #[test]
    fn session_from_app_roundtrip() {
        let mut app = App::new(parse_leader("ctrl+g").unwrap());
        let t0 = app.add_tab("main".into(), Split::Vertical);
        let t1 = app.add_tab("agents".into(), Split::Horizontal);
        app.add_pane(t0, 1);
        app.add_pane(t1, 2);
        app.add_pane(t1, 3);
        app.add_pane(t0, 4);
        let mut specs = HashMap::new();
        specs.insert(1, spec(PaneKind::Shell));
        specs.insert(2, spec(PaneKind::Claude));
        let mut cmd = spec(PaneKind::Command);
        cmd.command = Some("npm".into());
        cmd.args = vec!["test".into()];
        specs.insert(3, cmd.clone());
        specs.insert(4, spec(PaneKind::Codex));
        let mut base = Session::default_for(std::path::Path::new("."));
        base.leader = "ctrl+g".into();
        base.idle_ms = 900;

        let s = session_from(&app, &specs, &base);

        assert_eq!(
            (s.version, s.leader.as_str(), s.idle_ms),
            (1, "ctrl+g", 900)
        );
        let names: Vec<&str> = s.tabs.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["main", "agents"]);
        assert_eq!(s.tabs[0].split, Split::Vertical);
        assert_eq!(s.tabs[1].split, Split::Horizontal);
        assert_eq!(
            s.tabs[0].panes,
            vec![spec(PaneKind::Shell), spec(PaneKind::Codex)]
        );
        assert_eq!(s.tabs[1].panes, vec![spec(PaneKind::Claude), cmd]);
    }
}
