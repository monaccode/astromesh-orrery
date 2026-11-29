//! The event loop: loads the session, spawns panes, routes keys and draws. Every decision lives in
//! `app`, `detect`, `layout` and `ui`; this module only performs the resulting actions.

use std::collections::HashMap;
use std::io::{self, Stdout, Write};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::MutexGuard;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
use crate::agent_pane::AgentPane;
use crate::app::{Action, App, parse_leader};
use crate::detect::{Activity, PaneState, pane_state};
use crate::layout::{inner, pane_rects};
use crate::mcp::McpServer;
use crate::mcp::panes::{PaneBridge, PaneHost, PaneInfo, PaneRequest, PaneService, typed_bytes};
use crate::pane::{Pane, PaneEvent, PaneId, Term};
use crate::runtime::{AstromeshConfig, KillSwitch, Runtime as Astromesh};
use crate::session::{PaneKind, PaneSpec, Session, Split, Tab, launch_for};
use crate::ui::{Body, PaneView, draw};

/// How long to wait for terminal input before looking at pane events again.
const POLL: Duration = Duration::from_millis(16);
/// Redraw at least this often, so "needs you" appears without any event.
const TICK: Duration = Duration::from_millis(250);
const FALLBACK_LEADER: &str = "ctrl+space";
/// What an agent pane shows until the Astromesh link is up.
const STARTING: &str = "starting Astromesh…";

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

/// A pane slot: a process (running or exited), a spawn failure shown as text, or a chat with an
/// Astromesh agent.
enum Slot {
    Live(Pane),
    Failed {
        spec: PaneSpec,
        screen: Box<vt100::Parser>,
    },
    Agent {
        spec: PaneSpec,
        chat: Chat,
    },
}

/// An agent pane's chat: waiting for the Astromesh link, open, or never opened (and why).
enum Chat {
    Waiting,
    Open(Box<AgentPane>),
    Failed(String),
}

/// What native agents run on, started lazily by the first agent pane.
struct Linked {
    mcp: McpServer,
    runtime: Astromesh,
    /// The agents the runtime accepted.
    agents: Vec<String>,
}

/// The link with Astromesh, plus the receiver of the MCP server's pane requests.
type LinkUp = std::result::Result<(Linked, Receiver<PaneRequest>), String>;

enum Link {
    Off,
    /// Starting on a background thread, so the UI never waits for it.
    /// The switch kills the runtime process if Orrery quits before the start hands it over.
    Starting(Receiver<LinkUp>, KillSwitch),
    Ready(Box<Linked>),
    Failed(String),
}

/// Starts the MCP server (serving the pane tools through the loop) and the runtime, and registers
/// Orrery's agents.
fn link_up(
    project: &std::path::Path,
    cfg: &AstromeshConfig,
    kill: &KillSwitch,
) -> Result<(Linked, Receiver<PaneRequest>)> {
    let (bridge, requests) = mpsc::channel();
    let mcp = McpServer::start(project.to_path_buf(), Some(PaneBridge(bridge)))
        .context("starting Orrery's MCP server")?;
    let runtime = Astromesh::connect_watched(cfg, project, kill)?;
    let agents = runtime.register_agents(&mcp, cfg, project)?;
    Ok((
        Linked {
            mcp,
            runtime,
            agents,
        },
        requests,
    ))
}

/// `orrery-<pane id>-<unix secs>-<8 hex>`: new for every pane opened, restored ones included,
/// even when Orrery restarts within the same second.
fn session_id(id: PaneId) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut bytes = [0u8; 4];
    // Without OS randomness the suffix falls back to the clock's nanoseconds.
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        bytes = nanos.to_le_bytes();
    }
    let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("orrery-{id}-{secs}-{suffix}")
}

/// What one input batch typed: bytes per process pane, keys per agent pane, in order.
#[derive(Default)]
struct Batch {
    sends: Vec<(PaneId, Vec<u8>)>,
    agent_keys: Vec<(PaneId, event::KeyEvent)>,
}

/// The keys of one batch grouped per pane, in the order panes first appear.
fn group_keys(keys: Vec<(PaneId, event::KeyEvent)>) -> Vec<(PaneId, Vec<event::KeyEvent>)> {
    let mut out: Vec<(PaneId, Vec<event::KeyEvent>)> = Vec::new();
    for (id, key) in keys {
        match out.iter_mut().find(|(i, _)| *i == id) {
            Some((_, keys)) => keys.push(key),
            None => out.push((id, vec![key])),
        }
    }
    out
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
            Slot::Failed { spec, .. } | Slot::Agent { spec, .. } => spec,
        }
    }

    fn state(&self, now: Instant, idle_ms: u64) -> PaneState {
        match &self.slot {
            Slot::Failed { .. }
            | Slot::Agent {
                chat: Chat::Failed(_),
                ..
            } => PaneState::Exited(None),
            Slot::Agent {
                chat: Chat::Waiting,
                ..
            } => PaneState::Running,
            Slot::Agent {
                chat: Chat::Open(p),
                ..
            } => p.state(),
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
        let p = match &mut self.slot {
            Slot::Live(p) => p,
            Slot::Agent { .. } => anyhow::bail!("an agent pane takes text, not keystrokes"),
            Slot::Failed { .. } => anyhow::bail!("the pane never started"),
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
            Slot::Agent { chat, .. } => match chat {
                Chat::Waiting => STARTING.into(),
                Chat::Open(p) => p.screen_text(),
                Chat::Failed(e) => e.clone(),
            },
        }
    }

    /// When the pane last showed something new.
    fn last_output(&self, now: Instant) -> Instant {
        match &self.slot {
            Slot::Live(p) => p.last_output(),
            Slot::Agent {
                chat: Chat::Open(p),
                ..
            } => p.last_activity(),
            _ => now,
        }
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        match &mut self.slot {
            // A failed resize keeps the old size; the pane still works.
            Slot::Live(p) => {
                let _ = p.resize(rows.max(1), cols.max(1));
            }
            Slot::Failed { screen, .. } => screen.set_size(nz(rows), nz(cols)),
            // An agent pane lays its chat out at every draw.
            Slot::Agent { .. } => {}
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
        PaneKind::Agent => spec.agent.clone().unwrap_or_else(|| "agent".into()),
    }
}

fn new_spec(kind: PaneKind) -> PaneSpec {
    PaneSpec {
        kind,
        command: None,
        args: vec![],
        cwd: None,
        label: None,
        agent: None,
    }
}

fn agent_spec(agent: String) -> PaneSpec {
    PaneSpec {
        agent: Some(agent),
        ..new_spec(PaneKind::Agent)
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

/// A pane's content for one draw: a screen locked while a process may still write to it.
enum Screen<'a> {
    Locked(MutexGuard<'a, Term>),
    Owned(&'a vt100::Parser),
    Agent(&'a AgentPane),
    Text(&'a str),
}

impl Screen<'_> {
    fn view(&self) -> Body<'_> {
        match self {
            Screen::Locked(g) => Body::Screen(g.screen()),
            Screen::Owned(p) => Body::Screen(p.screen()),
            Screen::Agent(p) => Body::Agent(p),
            Screen::Text(t) => Body::Text(t),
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
    /// Astromesh for agent panes; off until the first one opens.
    link: Link,
    /// The MCP server's pane requests; present exactly while the link is up.
    pane_requests: Option<Receiver<PaneRequest>>,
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
        if spec.kind == PaneKind::Agent {
            self.ensure_link();
            let chat = self.open_chat(id, &spec);
            self.entries.insert(
                id,
                Entry {
                    slot: Slot::Agent { spec, chat },
                    last_input: None,
                    had_output_since_input: false,
                },
            );
            self.relayout(tab);
            return;
        }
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

    /// Starts the Astromesh link on a background thread unless it is up or starting. A failed
    /// link is retried by the next agent pane.
    fn ensure_link(&mut self) {
        if matches!(self.link, Link::Starting(..) | Link::Ready(_)) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let project = self.project.clone();
        let cfg = self.session.astromesh.clone();
        let kill = KillSwitch::default();
        let armed = kill.clone();
        let started = std::thread::Builder::new()
            .name("orrery-astromesh".into())
            .spawn(move || {
                let up = link_up(&project, &cfg, &armed)
                    .map_err(|e| format!("could not start Astromesh: {e:#}"));
                // If Orrery quit meanwhile, dropping the link here stops what it started.
                let _ = tx.send(up);
            });
        self.link = match started {
            Ok(_) => Link::Starting(rx, kill),
            Err(e) => Link::Failed(format!("could not start Astromesh: {e}")),
        };
    }

    /// The chat of agent pane `id` as far as the link allows.
    fn open_chat(&self, id: PaneId, spec: &PaneSpec) -> Chat {
        let Some(agent) = &spec.agent else {
            return Chat::Failed("this agent pane names no agent (`agent` in session.toml)".into());
        };
        match &self.link {
            Link::Off | Link::Starting(..) => Chat::Waiting,
            Link::Failed(e) => Chat::Failed(e.clone()),
            Link::Ready(l) if !l.agents.contains(agent) => Chat::Failed(format!(
                "agent {agent} is not registered with Astromesh; available: {}",
                l.agents.join(", ")
            )),
            Link::Ready(l) => match AgentPane::open(
                id,
                agent,
                &l.runtime,
                &l.mcp,
                session_id(id),
                self.events.clone(),
            ) {
                Ok(p) => Chat::Open(Box::new(p)),
                Err(e) => Chat::Failed(format!("could not open the agent pane: {e:#}")),
            },
        }
    }

    /// Takes the link once its start finished and opens the agent panes waiting for it.
    /// Returns whether anything changed.
    fn poll_link(&mut self) -> bool {
        let Link::Starting(rx, _) = &self.link else {
            return false;
        };
        let up = match rx.try_recv() {
            Ok(up) => up,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("could not start Astromesh: the start thread ended unexpectedly".into())
            }
        };
        self.link = match up {
            Ok((linked, requests)) => {
                self.pane_requests = Some(requests);
                Link::Ready(Box::new(linked))
            }
            Err(e) => Link::Failed(e),
        };
        let waiting: Vec<(PaneId, PaneSpec)> = self
            .entries
            .iter()
            .filter_map(|(id, e)| match &e.slot {
                Slot::Agent {
                    spec,
                    chat: Chat::Waiting,
                } => Some((*id, spec.clone())),
                _ => None,
            })
            .collect();
        for (id, spec) in waiting {
            let chat = self.open_chat(id, &spec);
            if let Some(Entry {
                slot: Slot::Agent { chat: c, .. },
                ..
            }) = self.entries.get_mut(&id)
            {
                *c = chat;
            }
        }
        true
    }

    /// Takes what every agent pane's socket delivered. Returns whether anything changed.
    fn poll_agents(&mut self) -> bool {
        let mut changed = false;
        for e in self.entries.values_mut() {
            if let Slot::Agent {
                chat: Chat::Open(p),
                ..
            } = &mut e.slot
            {
                changed |= p.poll();
            }
        }
        changed
    }

    fn is_agent(&self, id: PaneId) -> bool {
        matches!(
            self.entries.get(&id).map(|e| &e.slot),
            Some(Slot::Agent { .. })
        )
    }

    /// Hands one batch's keys to agent pane `id` (dropped while its chat is not open).
    fn agent_keys(&mut self, id: PaneId, keys: &[event::KeyEvent]) {
        if let Some(Entry {
            slot:
                Slot::Agent {
                    chat: Chat::Open(p),
                    ..
                },
            ..
        }) = self.entries.get_mut(&id)
        {
            p.keys(keys);
        }
    }

    /// Stops what the link started: the pane requests go with the MCP server and the runtime.
    /// A runtime still starting is killed now: its thread may never get to drop it.
    fn unlink(&mut self) {
        self.pane_requests = None;
        if let Link::Starting(_, kill) = &self.link {
            kill.kill();
        }
        self.link = Link::Off;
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
    fn flush(&mut self, pending: &mut Batch) {
        for typed in coalesce(std::mem::take(&mut pending.sends)) {
            self.send(typed);
        }
        for (id, keys) in group_keys(std::mem::take(&mut pending.agent_keys)) {
            self.agent_keys(id, &keys);
        }
    }

    /// Performs `action`; returns `false` to quit.
    fn apply(&mut self, action: Action) -> bool {
        match action {
            Action::Send(id, bytes) => self.send(Typed { id, bytes, keys: 1 }),
            Action::Spawn { tab, kind } => self.spawn(tab, new_spec(kind)),
            Action::SpawnAgent { tab, agent } => self.spawn(tab, agent_spec(agent)),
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
                    Slot::Agent { chat, .. } => match chat {
                        Chat::Waiting => Screen::Text(STARTING),
                        Chat::Open(p) => Screen::Agent(p),
                        Chat::Failed(e) => Screen::Text(e),
                    },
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
                body: screen.view(),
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
                last_output: e.last_output(now),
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

    /// An agent pane gets the text as one message from an agent; other panes have it typed.
    fn send_text(&mut self, id: PaneId, text: &str) -> std::result::Result<(), String> {
        let e = self.entries.get_mut(&id).ok_or("no such pane")?;
        match &mut e.slot {
            Slot::Agent {
                chat: Chat::Open(p),
                ..
            } => p.type_from_agent(text),
            Slot::Agent { .. } => Err(format!("agent pane {id} is not connected")),
            _ => PaneHost::write(self, id, &typed_bytes(text)),
        }
    }

    /// Opens the pane at the end of the active tab, keeping the user's focus where it was. An
    /// agent pane must name an agent the runtime accepted.
    fn spawn(
        &mut self,
        kind: PaneKind,
        agent: Option<String>,
    ) -> std::result::Result<PaneId, String> {
        if kind == PaneKind::Agent {
            let name = agent.as_deref().ok_or("kind agent needs `agent`")?;
            let Link::Ready(l) = &self.link else {
                return Err("Astromesh is not running in this Orrery".into());
            };
            if !l.agents.iter().any(|a| a == name) {
                return Err(format!(
                    "unknown agent {name}; available: {}",
                    l.agents.join(", ")
                ));
            }
        }
        if self.app.tabs.is_empty() {
            self.app.add_tab("main".into(), Split::Vertical);
            self.app.active = 0;
        }
        let tab = self.app.active.min(self.app.tabs.len() - 1);
        let focus = self.app.tabs[tab].focus;
        let had_panes = !self.app.tabs[tab].panes.is_empty();
        let id = self.next_id;
        Runtime::spawn(
            self,
            tab,
            PaneSpec {
                agent,
                ..new_spec(kind)
            },
        );
        if had_panes {
            self.app.tabs[tab].focus = focus;
        }
        match self.entries.get(&id).map(|e| &e.slot) {
            Some(Slot::Live(_)) => Ok(id),
            Some(Slot::Agent {
                chat: Chat::Failed(e),
                ..
            }) => Err(format!("pane {id} did not start: {e}")),
            Some(Slot::Agent { .. }) => Ok(id),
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
        link: Link::Off,
        pane_requests: None,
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
    // Dropping the panes kills their processes and closes their chats.
    rt.entries.clear();
    drop(terminal);
    drop(guard);
    // With the terminal back, stop the MCP server and the runtime Orrery started.
    rt.unlink();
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
        dirty |= rt.poll_link();
        dirty |= rt.poll_agents();
        if let Some(requests) = rt.pane_requests.take() {
            dirty |= rt.serve_pane_requests(&requests);
            rt.pane_requests = Some(requests);
        }
        // Wait briefly for input, then take everything already queued without waiting. What is
        // typed in the batch is written per pane at the end of it, or before any other action.
        let mut timeout = POLL;
        let mut pending = Batch::default();
        while event::poll(timeout).context("polling terminal input")? {
            timeout = Duration::ZERO;
            match event::read().context("reading terminal input")? {
                Event::Key(key) => {
                    let states = rt.states();
                    let lookup = |id| states.get(&id).copied().unwrap_or(PaneState::Running);
                    for action in rt.app.handle_key(key, &lookup) {
                        if let Action::Send(id, bytes) = action {
                            // An agent pane takes the key itself, not its bytes.
                            if rt.is_agent(id) {
                                pending.agent_keys.push((id, key));
                            } else {
                                pending.sends.push((id, bytes));
                            }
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
            agent: None,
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
            link: Link::Off,
            pane_requests: None,
        };
        (rt, rx)
    }

    #[test]
    fn agent_pane_waits_for_astromesh_then_shows_why_it_failed() {
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _events) = headless(dir.path());
        rt.spawn(0, spec(PaneKind::Shell));
        // A start the test controls, instead of a real runtime.
        let (up, starting) = mpsc::channel();
        rt.link = Link::Starting(starting, KillSwitch::default());
        rt.apply(Action::SpawnAgent {
            tab: 0,
            agent: "orrery-coder".into(),
        });
        assert_eq!(rt.app.tabs[0].panes, vec![1, 2]);
        assert_eq!(rt.screen_text(2).as_deref(), Some(STARTING));
        assert_eq!(rt.states()[&2], PaneState::Running);
        assert!(!rt.poll_link(), "still starting");
        // Keys reach the agent pane, never the shell next to it.
        assert!(rt.is_agent(2));
        assert!(!rt.is_agent(1));

        up.send(Err("could not start Astromesh: uvx not found".into()))
            .unwrap();
        assert!(rt.poll_link());
        assert!(matches!(rt.link, Link::Failed(_)));
        assert!(rt.pane_requests.is_none());
        assert_eq!(
            rt.screen_text(2).as_deref(),
            Some("could not start Astromesh: uvx not found")
        );
        assert_eq!(rt.states()[&2], PaneState::Exited(None));
        // The rest of Orrery keeps working.
        assert!(matches!(rt.entries[&1].slot, Slot::Live(_)));
        // The spec is saved as an agent pane, and the tools refuse agents without a link.
        assert_eq!(rt.entries[&2].spec(), &agent_spec("orrery-coder".into()));
        let err = PaneHost::spawn(&mut rt, PaneKind::Agent, Some("orrery-coder".into()));
        assert!(err.unwrap_err().contains("not running"));
        let listed = rt.panes();
        assert_eq!(listed[1].kind, PaneKind::Agent);
        assert_eq!(listed[1].label, "orrery-coder");
        let err = PaneHost::send_text(&mut rt, 2, "hi\n").unwrap_err();
        assert!(err.contains("not connected"), "{err}");
    }

    #[test]
    fn session_ids_differ_even_in_the_same_second() {
        let (a, b) = (session_id(2), session_id(2));
        assert!(a.starts_with("orrery-2-"), "{a}");
        assert_ne!(a, b);
    }

    #[test]
    fn agent_keys_group_per_pane_in_order() {
        let k = |c| event::KeyEvent::from(event::KeyCode::Char(c));
        let keys = vec![(2, k('y')), (3, k('a')), (2, k('e'))];
        assert_eq!(
            group_keys(keys),
            vec![(2, vec![k('y'), k('e')]), (3, vec![k('a')])]
        );
    }

    /// Quitting while the runtime is still starting kills its whole process group, although the
    /// starting thread never hands the runtime over to be dropped.
    #[cfg(unix)]
    #[test]
    fn unlink_while_starting_kills_the_runtime_group() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};
        let alive = |pgid: u32| {
            Command::new("kill")
                .args(["-0", "--", &format!("-{pgid}")])
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        let dir = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        // A runtime that never answers, with a child of its own.
        let uvx = bin.path().join("uvx");
        std::fs::write(&uvx, "#!/bin/sh\nsleep 300 &\nsleep 300\n").unwrap();
        std::fs::set_permissions(&uvx, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (mut rt, _events) = headless(dir.path());
        let kill = KillSwitch::default();
        let (tx, rx) = mpsc::channel();
        let armed = kill.clone();
        let project = dir.path().to_path_buf();
        let path = bin.path().as_os_str().to_owned();
        std::thread::spawn(move || {
            let cfg = AstromeshConfig::default();
            let up = crate::runtime::connect_watched_in(&cfg, &project, None, &path, &armed);
            let _ = tx.send(Err(match up {
                Ok(_) => "the fake runtime answered".to_string(),
                Err(e) => format!("{e:#}"),
            }));
        });
        rt.link = Link::Starting(rx, kill.clone());

        let deadline = Instant::now() + Duration::from_secs(10);
        let pgid = loop {
            if let Some(pgid) = kill.armed() {
                break pgid;
            }
            assert!(Instant::now() < deadline, "the fake runtime never started");
            std::thread::sleep(Duration::from_millis(20));
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(alive(pgid), "the fake runtime is running");

        rt.unlink();
        assert!(matches!(rt.link, Link::Off));
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(pgid) {
            assert!(
                Instant::now() < deadline,
                "process group {pgid} survived unlink"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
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
