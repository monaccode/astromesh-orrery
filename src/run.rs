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
use crate::pane::{Pane, PaneEvent, PaneId};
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
    Locked(MutexGuard<'a, vt100::Parser>),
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

    /// Performs `action`; returns `false` to quit.
    fn apply(&mut self, action: Action) -> bool {
        match action {
            Action::Send(id, bytes) => {
                if let Some(e) = self.entries.get_mut(&id)
                    && let Slot::Live(p) = &mut e.slot
                {
                    // Writing to an exited pane fails, and there is nothing to do about it.
                    let _ = p.write(&bytes);
                    e.last_input = Some(Instant::now());
                    e.had_output_since_input = false;
                }
            }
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

    let result = event_loop(&mut rt, &mut terminal, &rx);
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
) -> Result<()> {
    let mut dirty = true;
    let mut last_draw = Instant::now();
    loop {
        while let Ok(ev) = rx.try_recv() {
            rt.pane_event(ev);
            dirty = true;
        }
        // Wait briefly for input, then take everything already queued without waiting.
        let mut timeout = POLL;
        while event::poll(timeout).context("polling terminal input")? {
            timeout = Duration::ZERO;
            match event::read().context("reading terminal input")? {
                Event::Key(key) => {
                    let states = rt.states();
                    let lookup = |id| states.get(&id).copied().unwrap_or(PaneState::Running);
                    for action in rt.app.handle_key(key, &lookup) {
                        if !rt.apply(action) {
                            return Ok(());
                        }
                    }
                }
                Event::Resize(cols, rows) => {
                    rt.size = Rect::new(0, 0, cols, rows);
                    terminal.autoresize().context("resizing the terminal")?;
                    rt.relayout_all();
                }
                _ => continue,
            }
            dirty = true;
        }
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
