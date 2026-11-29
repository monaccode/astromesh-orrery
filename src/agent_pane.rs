//! Agent panes: a chat with an Astromesh agent over the runtime's WebSocket
//! (`/v1/ws/agent/{name}`), with a bar that asks the human to confirm a gated tool call.
//!
//! Each pane owns a thread holding a blocking `tungstenite` client. The thread forwards what the
//! runtime sends into the pane's inbox and pings the event loop with [`PaneEvent::Output`]; the
//! loop drains the inbox with [`AgentPane::poll`] every tick. The `connections` bundle (the MCP
//! server's address and token) rides in every message and is never shown or stored.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::{Value, json};
use tungstenite::{Message, WebSocket};

use crate::detect::PaneState;
use crate::mcp::McpServer;
use crate::pane::{PaneEvent, PaneId};
use crate::runtime::Runtime;

/// How long the socket thread blocks on a read before looking for messages to send.
const READ_SLICE: Duration = Duration::from_millis(50);
/// How long connecting and the WebSocket handshake may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one write may stall before the connection counts as failed.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// One entry of the transcript.
#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    User(String),
    Assistant(String),
    ToolCall { name: String, args: String },
    ToolResult { ok: bool },
    Pending { tool: String, args: String },
    Error(String),
}

/// What the chat shows, built from the runtime's events.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Transcript {
    pub lines: Vec<Line>,
    /// A run is in flight.
    pub busy: bool,
    /// The gated call waiting for a human "si".
    pub pending: Option<PendingCall>,
}

/// A gated call waiting for a human "si": the tool and its arguments as the runtime sent them.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingCall {
    pub tool: String,
    pub args: Value,
}

impl Transcript {
    /// Applies one runtime event (`status`, `token`, `tool_call`, `tool_result`, `done`,
    /// `error`); anything else is ignored.
    pub fn apply(&mut self, event: &Value) {
        let text = |key: &str| event[key].as_str().unwrap_or_default().to_string();
        match event["type"].as_str() {
            Some("status") => self.busy = true,
            Some("token") => {
                let content = text("content");
                match self.lines.last_mut() {
                    Some(Line::Assistant(line)) => line.push_str(&content),
                    _ => self.lines.push(Line::Assistant(content)),
                }
            }
            Some("tool_call") => self.lines.push(Line::ToolCall {
                name: text("name"),
                args: compact(&event["arguments"]),
            }),
            Some("tool_result") => self.lines.push(Line::ToolResult {
                ok: event["ok"].as_bool().unwrap_or(false),
            }),
            Some("done") => {
                self.busy = false;
                let answer = text("answer");
                if !answer.is_empty() && !self.answered_this_turn() {
                    self.lines.push(Line::Assistant(answer));
                }
                self.pending = match &event["pendiente"] {
                    Value::Object(p) => {
                        let tool = p.get("tool").and_then(Value::as_str).unwrap_or_default();
                        let args = p.get("argumentos").cloned().unwrap_or(Value::Null);
                        self.lines.push(Line::Pending {
                            tool: tool.to_string(),
                            args: compact(&args),
                        });
                        Some(PendingCall {
                            tool: tool.to_string(),
                            args,
                        })
                    }
                    _ => None,
                };
            }
            Some("error") => {
                self.busy = false;
                self.lines.push(Line::Error(text("message")));
            }
            _ => {}
        }
    }

    /// Whether tokens already streamed an answer since the last user message.
    fn answered_this_turn(&self) -> bool {
        self.lines
            .iter()
            .rev()
            .take_while(|l| !matches!(l, Line::User(_)))
            .any(|l| matches!(l, Line::Assistant(_)))
    }
}

/// A JSON value on one line; a missing one is empty.
fn compact(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// A transcript line as plain text, as `read_pane` and the screen show it.
pub fn line_text(line: &Line) -> String {
    match line {
        Line::User(t) => format!("> {t}"),
        Line::Assistant(t) => t.clone(),
        Line::ToolCall { name, args } => format!("→ {}({})", visible(name), visible(args)),
        Line::ToolResult { ok: true } => "  ✓ ok".into(),
        Line::ToolResult { ok: false } => "  ✗ failed".into(),
        Line::Pending { tool, args } => {
            format!("◆ waiting for you: {}({})", visible(tool), visible(args))
        }
        Line::Error(t) => format!("error: {t}"),
    }
}

/// The confirmation line `read_pane` shows while a call waits for the human.
pub fn pending_bar(tool: &str, args: &str) -> String {
    format!("confirm {tool}({args})?  y / n")
}

/// The bar of a pending call too long to show whole in its pane.
pub const TOO_LONG_BAR: &str = "call too long to show - press v to view, n to decline";

/// Argument keys shown first, in this order; the others follow alphabetically.
const FIRST_KEYS: [&str; 4] = ["path", "cwd", "command", "id"];

/// The pending call as the pane draws it above the input line.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingBlock {
    /// `confirm <tool>?  y / n`, or [`TOO_LONG_BAR`] when the call does not fit.
    pub bar: String,
    /// One row per argument, `  key: value`; a value too long for its row is elided.
    pub rows: Vec<String>,
    /// Every argument is shown whole and every row fits: a lone `y` may confirm.
    pub fits: bool,
}

/// Lays out `call` for a pane `width` x `height` (the input line included). The call is shown in
/// its [`ascii`] form, so one char is one column and counting chars measures the rows exactly.
pub fn pending_block(call: &PendingCall, width: u16, height: u16) -> PendingBlock {
    let width = usize::from(width);
    let mut whole = true;
    let rows: Vec<String> = arg_entries(&call.args)
        .into_iter()
        .map(|(key, value)| {
            // Quoted, as in the full view: a key holding `: ` cannot pass for two arguments.
            let label = format!("  \"{}\": ", ascii(&escape_str(key)));
            let room = width.saturating_sub(label.len());
            let text = value_text(value);
            let row = match elide(&text, room) {
                Some(short) => {
                    whole = false;
                    format!("{label}{short}")
                }
                None => format!("{label}{text}"),
            };
            whole &= row.len() <= width;
            row
        })
        .collect();
    let bar = format!("confirm {}?  y / n", ascii(&escape_str(&call.tool)));
    // The bar and the rows above the input line.
    let fits = whole && bar.len() <= width && 1 + rows.len() < usize::from(height);
    let bar = if fits { bar } else { TOO_LONG_BAR.to_string() };
    PendingBlock { bar, rows, fits }
}

/// The arguments in display order: [`FIRST_KEYS`] first, then the rest alphabetically. A value
/// that is not an object is one entry, `arguments`.
fn arg_entries(args: &Value) -> Vec<(&str, &Value)> {
    match args {
        Value::Null => vec![],
        Value::Object(map) => {
            let rank = |k: &str| {
                FIRST_KEYS
                    .iter()
                    .position(|f| *f == k)
                    .unwrap_or(FIRST_KEYS.len())
            };
            let mut entries: Vec<(&str, &Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_by(|a, b| rank(a.0).cmp(&rank(b.0)).then(a.0.cmp(b.0)));
            entries
        }
        other => vec![("arguments", other)],
    }
}

/// `s` as inside a JSON string, without the quotes (a newline is `\n`, a backslash `\\`).
fn escape_str(s: &str) -> String {
    let quoted = Value::String(s.to_string()).to_string();
    quoted[1..quoted.len() - 1].to_string()
}

/// A value on one line, in [`ascii`] form: a string as its JSON escape without the quotes,
/// anything else as compact JSON.
fn value_text(v: &Value) -> String {
    ascii(&match v {
        Value::String(s) => escape_str(s),
        other => other.to_string(),
    })
}

/// `text` with the characters that change how text reads without being seen (bidi controls
/// U+202A-202E and U+2066-2069, zero-width U+200B-200D and U+FEFF) written as `\u{XXXX}`. For
/// transcript lines; the confirmation surfaces use the stricter [`ascii`].
pub fn visible(text: &str) -> String {
    let hidden = |c: char| {
        matches!(
            c,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200B}'..='\u{200D}' | '\u{FEFF}'
        )
    };
    if !text.chars().any(hidden) {
        return text.to_string();
    }
    text.chars()
        .map(|c| {
            if hidden(c) {
                format!("\\u{{{:04X}}}", c as u32)
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// The form a call is confirmed in: printable ASCII (0x20-0x7E) as is, every other char
/// (non-ASCII, controls, DEL, variation selectors, combining marks, bidi and zero-width
/// characters) as `\u{XXXX}`. Each char of the result takes exactly one terminal column and
/// nothing in it can render as something else or not at all.
pub fn ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if (' '..='~').contains(&c) {
            out.push(c);
        } else {
            out.push_str(&format!("\\u{{{:04X}}}", c as u32));
        }
    }
    out
}

/// ASCII `text` as `head...[N chars hidden]...tail` in at most `room` chars; `None` when it fits.
fn elide(text: &str, room: usize) -> Option<String> {
    let n = text.len();
    if n <= room {
        return None;
    }
    let marker = |hidden: usize| format!("...[{hidden} chars hidden]...");
    // Sized for the most digits the count can have, so the real marker is never longer.
    let keep = room.saturating_sub(marker(n).len());
    let head = keep.div_ceil(2);
    let tail = keep - head;
    Some(format!(
        "{}{}{}",
        &text[..head],
        marker(n - keep),
        &text[n - tail..]
    ))
}

/// Splits `text` into rows of at most `width` characters (one empty row for empty text).
pub fn wrap(text: &str, width: u16) -> Vec<String> {
    let width = usize::from(width.max(1));
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    chars.chunks(width).map(|c| c.iter().collect()).collect()
}

/// The first `width` characters of `text`.
pub fn clip(text: &str, width: usize) -> String {
    text.chars().take(width).collect()
}

/// The full view of a pending call: `tool: <tool>`, then its arguments pretty-printed, all in
/// [`ascii`] form and wrapped to `width` columns. The tool is a row like any other, so a long name
/// has to be seen too. The key handling and the draw both scroll over these rows.
pub fn full_view_rows(call: &PendingCall, width: u16) -> Vec<String> {
    let tool = format!("tool: {}", ascii(&escape_str(&call.tool)));
    let args = serde_json::to_string_pretty(&call.args).unwrap_or_default();
    std::iter::once(tool.as_str())
        .chain(args.lines())
        .flat_map(|l| wrap(&ascii(l), width))
        .collect()
}

/// The footer of the full view until every row has been shown.
pub const SEE_EVERY_ROW: &str = "scroll through the whole call to confirm (y) | n / Esc declines";
/// The footer of the full view once every row has been shown.
pub const MAY_CONFIRM: &str = "y confirms | n / Esc declines | Up Down PgUp PgDn Home End scroll";

/// The open full view of a pending call. Written by the draw (size, scroll, rows drawn) and read
/// by the key handling, so both work on the same rows.
#[derive(Default)]
struct FullView {
    /// The first row shown.
    scroll: Cell<usize>,
    /// Size of the last draw's row area; the rows below are counted at that size.
    width: Cell<u16>,
    height: Cell<u16>,
    /// How many rows the call has at that size.
    total: Cell<usize>,
    /// Rows drawn at least once at that size. `y` confirms only when it holds every row.
    seen: RefCell<BTreeSet<usize>>,
}

impl FullView {
    fn complete(&self) -> bool {
        let total = self.total.get();
        total > 0 && self.seen.borrow().len() == total
    }

    /// The first row never drawn (0 when all were).
    fn first_unseen(&self) -> usize {
        let seen = self.seen.borrow();
        (0..self.total.get())
            .find(|i| !seen.contains(i))
            .unwrap_or(0)
    }
}

/// One draw of the full view.
#[derive(Debug, Clone, PartialEq)]
pub struct FullViewFrame {
    /// The rows in view.
    pub rows: Vec<String>,
    /// [`SEE_EVERY_ROW`] or [`MAY_CONFIRM`].
    pub footer: &'static str,
}

/// What reaches the pane from its socket thread.
pub(crate) enum Inbound {
    Event(Value),
    /// The socket is gone (or never opened); the text says why.
    Closed(String),
}

/// Who wrote a message: `humano` can confirm a gated call, `agente` cannot.
#[derive(Clone, Copy)]
enum Origin {
    Human,
    Agent,
}

pub struct AgentPane {
    pub id: PaneId,
    pub agent: String,
    transcript: Transcript,
    input: String,
    connections: Value,
    outbox: Sender<String>,
    inbox: Receiver<Inbound>,
    /// A run finished (or failed) since the pane opened: with nothing in flight, it waits for you.
    answered: bool,
    /// The last draw showed the pending call whole ([`PendingBlock::fits`]): only then does a
    /// lone `y` confirm it. Reset whenever the pending call changes.
    shown_whole: Cell<bool>,
    /// The full view of the pending call, when open.
    full_view: Option<FullView>,
    closed: bool,
    last_activity: Instant,
}

impl AgentPane {
    /// Opens a chat with `agent` on `runtime` as session `session_id`. Connecting happens on the
    /// pane's thread, so this never blocks; a failure shows up in the transcript.
    pub fn open(
        id: PaneId,
        agent: &str,
        runtime: &Runtime,
        mcp: &McpServer,
        session_id: String,
        events: Sender<PaneEvent>,
    ) -> Result<AgentPane> {
        let url = ws_url(&runtime.base_url, agent, &session_id)?;
        let (outbox, outgoing) = mpsc::channel();
        let (inbound, inbox) = mpsc::channel();
        thread::Builder::new()
            .name(format!("pane-{id}-agent"))
            .spawn(move || socket_thread(id, &url, &outgoing, &inbound, &events))
            .context("starting the agent pane thread")?;
        Ok(AgentPane::with_channels(
            id,
            agent,
            runtime.connections(mcp),
            outbox,
            inbox,
        ))
    }

    fn with_channels(
        id: PaneId,
        agent: &str,
        connections: Value,
        outbox: Sender<String>,
        inbox: Receiver<Inbound>,
    ) -> AgentPane {
        AgentPane {
            id,
            agent: agent.to_string(),
            transcript: Transcript::default(),
            input: String::new(),
            connections,
            outbox,
            inbox,
            answered: false,
            shown_whole: Cell::new(false),
            full_view: None,
            closed: false,
            last_activity: Instant::now(),
        }
    }

    /// Takes what the socket delivered since the last call. Returns whether anything changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        loop {
            match self.inbox.try_recv() {
                Ok(Inbound::Event(event)) => {
                    let kind = event["type"].as_str();
                    if matches!(kind, Some("done" | "error")) {
                        self.answered = true;
                    }
                    self.transcript.apply(&event);
                    if matches!(kind, Some("done")) {
                        self.forget_layout();
                    }
                }
                Ok(Inbound::Closed(why)) => self.close(why),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.closed {
                        break;
                    }
                    self.close("the connection thread ended".into());
                }
            }
            changed = true;
            self.last_activity = Instant::now();
        }
        changed
    }

    fn close(&mut self, why: String) {
        if !self.closed {
            self.closed = true;
            self.transcript.busy = false;
            self.transcript.pending = None;
            self.forget_layout();
            self.transcript.lines.push(Line::Error(why));
        }
    }

    /// The pending call changed: what the last draw showed no longer counts.
    fn forget_layout(&mut self) {
        self.shown_whole.set(false);
        self.full_view = None;
    }

    /// Lays out the pending call for this pane's `width` x `height` (as [`pending_block`]) and
    /// records whether it was shown whole. The pane's draw calls it every frame.
    pub fn lay_out_pending(&self, width: u16, height: u16) -> Option<PendingBlock> {
        let block = self
            .transcript
            .pending
            .as_ref()
            .map(|call| pending_block(call, width, height));
        self.shown_whole.set(block.as_ref().is_some_and(|b| b.fits));
        block
    }

    /// Whether the full view of the pending call is open.
    pub fn full_view_open(&self) -> bool {
        self.full_view.is_some() && self.transcript.pending.is_some()
    }

    /// Lays out the open full view for a row area `width` x `height`: clamps the scroll and
    /// records the rows now on screen. A new size forgets the rows seen before. The draw calls it
    /// every frame.
    pub fn full_view_frame(&self, width: u16, height: u16) -> Option<FullViewFrame> {
        let call = self.transcript.pending.as_ref()?;
        let view = self.full_view.as_ref()?;
        if (view.width.get(), view.height.get()) != (width, height) {
            view.width.set(width);
            view.height.set(height);
            view.seen.borrow_mut().clear();
        }
        let rows = full_view_rows(call, width);
        view.total.set(rows.len());
        let height = usize::from(height);
        let scroll = view.scroll.get().min(rows.len().saturating_sub(height));
        view.scroll.set(scroll);
        let shown: Vec<String> = rows.into_iter().skip(scroll).take(height).collect();
        view.seen.borrow_mut().extend(scroll..scroll + shown.len());
        Some(FullViewFrame {
            rows: shown,
            footer: if view.complete() {
                MAY_CONFIRM
            } else {
                SEE_EVERY_ROW
            },
        })
    }

    /// The first row the open full view shows.
    pub fn full_view_scroll(&self) -> Option<usize> {
        Some(self.full_view.as_ref()?.scroll.get())
    }

    /// A key typed by the person. Enter sends the input line; with a call waiting and nothing
    /// typed yet, `y` confirms it ("si") if the pane showed it whole, `n` declines it ("no") and
    /// `v` opens its full view, where `y` confirms and `n`/Esc decline.
    pub fn key(&mut self, key: KeyEvent) {
        self.key_as(key, key.kind == KeyEventKind::Press);
    }

    /// The keys of one input batch. Only a lone key press may confirm or decline: a `y` that is
    /// part of a burst (a paste, fast typing) is just text.
    pub fn keys(&mut self, keys: &[KeyEvent]) {
        match keys {
            [key] => self.key(*key),
            _ => {
                for key in keys {
                    self.key_as(*key, false);
                }
            }
        }
    }

    /// Handles `key`; `may_answer` allows the y/n shortcuts.
    fn key_as(&mut self, key: KeyEvent, may_answer: bool) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if self.full_view.is_some() && self.transcript.pending.is_some() {
            self.full_view_key(key, may_answer && plain);
            return;
        }
        match key.code {
            KeyCode::Char(c @ ('y' | 'Y' | 'n' | 'N' | 'v' | 'V'))
                if may_answer
                    && plain
                    && self.input.is_empty()
                    && self.transcript.pending.is_some() =>
            {
                match c.to_ascii_lowercase() {
                    'y' if self.shown_whole.get() => {
                        let _ = self.send("si", Origin::Human);
                    }
                    // Not shown whole: it is confirmed from the full view.
                    'y' => {}
                    'n' => {
                        let _ = self.send("no", Origin::Human);
                    }
                    _ => self.full_view = Some(FullView::default()),
                }
            }
            KeyCode::Char(c) if plain => self.input.push(c),
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Esc => self.input.clear(),
            KeyCode::Enter => {
                let text = self.input.trim().to_string();
                if !text.is_empty() && self.send(&text, Origin::Human).is_ok() {
                    self.input.clear();
                }
            }
            _ => {}
        }
    }

    /// A key in the full view: `n`/Esc decline and the arrows and pages scroll. `y` confirms
    /// once every row has been drawn at the current size; until then it scrolls to the first row
    /// not drawn yet.
    fn full_view_key(&mut self, key: KeyEvent, may_answer: bool) {
        let Some(view) = &self.full_view else {
            return;
        };
        let height = usize::from(view.height.get());
        let page = height.max(1);
        let last_top = view.total.get().saturating_sub(height);
        let scroll = view.scroll.get();
        let scroll = match key.code {
            KeyCode::Char('y' | 'Y') if may_answer && view.complete() => {
                let _ = self.send("si", Origin::Human);
                return;
            }
            KeyCode::Char('y' | 'Y') if may_answer => view.first_unseen(),
            KeyCode::Char('n' | 'N') if may_answer => {
                let _ = self.send("no", Origin::Human);
                return;
            }
            KeyCode::Esc => {
                let _ = self.send("no", Origin::Human);
                return;
            }
            KeyCode::Up => scroll.saturating_sub(1),
            KeyCode::Down => scroll + 1,
            KeyCode::PageUp => scroll.saturating_sub(page),
            KeyCode::PageDown => scroll + page,
            KeyCode::Home => 0,
            KeyCode::End => last_top,
            _ => scroll,
        };
        view.scroll.set(scroll.min(last_top));
    }

    /// Text typed into the pane by another agent (`send_to_pane`): sent as one message from an
    /// agent, so it can never confirm a gated call.
    pub fn type_from_agent(&mut self, text: &str) -> std::result::Result<(), String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("nothing to send".into());
        }
        self.send(text, Origin::Agent)
    }

    fn send(&mut self, text: &str, origin: Origin) -> std::result::Result<(), String> {
        if self.closed {
            return Err(format!("agent pane {} is disconnected", self.id));
        }
        if self.transcript.busy {
            return Err(format!("agent pane {} is busy with a run", self.id));
        }
        let origen = match origin {
            Origin::Human => "humano",
            Origin::Agent => "agente",
        };
        let message = json!({
            "query": text,
            "origen": origen,
            "connections": self.connections,
        });
        self.outbox
            .send(message.to_string())
            .map_err(|_| format!("agent pane {} is disconnected", self.id))?;
        self.transcript.lines.push(Line::User(match origin {
            Origin::Human => text.to_string(),
            Origin::Agent => format!("[from an agent] {text}"),
        }));
        // The runtime drops a waiting call on any message but a human "si".
        self.transcript.pending = None;
        self.forget_layout();
        self.transcript.busy = true;
        self.last_activity = Instant::now();
        Ok(())
    }

    /// Busy → running; a call waiting, or idle after an answer → needs you.
    pub fn state(&self) -> PaneState {
        if self.closed {
            PaneState::Exited(None)
        } else if self.transcript.busy {
            PaneState::Running
        } else if self.transcript.pending.is_some() || self.answered {
            PaneState::NeedsYou
        } else {
            PaneState::Running
        }
    }

    /// The transcript as plain text, for `read_pane`.
    pub fn screen_text(&self) -> String {
        let mut out: Vec<String> = self.transcript.lines.iter().map(line_text).collect();
        if let Some(call) = &self.transcript.pending {
            out.push(pending_bar(&call.tool, &compact(&call.args)));
        }
        out.join("\n")
    }

    pub fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    /// What the person is typing.
    pub fn input(&self) -> &str {
        &self.input
    }

    /// When the pane last sent or received something.
    pub fn last_activity(&self) -> Instant {
        self.last_activity
    }
}

/// `ws://<host>/v1/ws/agent/<agent>?session_id=<id>` from the runtime's `http://<host>`.
fn ws_url(base_url: &str, agent: &str, session_id: &str) -> Result<String> {
    let rest = base_url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("agent panes need an http:// runtime, not {base_url}"))?;
    let safe = |s: &str| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if !safe(agent) || !safe(session_id) {
        bail!("invalid agent or session name");
    }
    let host = rest.trim_end_matches('/');
    Ok(format!(
        "ws://{host}/v1/ws/agent/{agent}?session_id={session_id}"
    ))
}

fn connect(url: &str) -> Result<WebSocket<TcpStream>> {
    let authority = url
        .strip_prefix("ws://")
        .and_then(|r| r.split('/').next())
        .ok_or_else(|| anyhow!("bad WebSocket url"))?;
    let authority = if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    let addr = authority
        .to_socket_addrs()
        .with_context(|| format!("resolving {authority}"))?
        .next()
        .ok_or_else(|| anyhow!("{authority} has no address"))?;
    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .with_context(|| format!("connecting to {authority}"))?;
    stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    // A stalled peer must not hang the pane's thread on a send.
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let (ws, _) = tungstenite::client(url, stream).map_err(|e| anyhow!("{e}"))?;
    ws.get_ref().set_read_timeout(Some(READ_SLICE))?;
    Ok(ws)
}

/// Connects, then alternates between sending what the pane queued and reading for a moment.
fn socket_thread(
    id: PaneId,
    url: &str,
    outgoing: &Receiver<String>,
    inbound: &Sender<Inbound>,
    events: &Sender<PaneEvent>,
) {
    let notify = |msg: Inbound| {
        let _ = inbound.send(msg);
        let _ = events.send(PaneEvent::Output(id));
    };
    let mut ws = match connect(url) {
        Ok(ws) => ws,
        Err(e) => {
            // The url holds no secret; the connections bundle travels only in messages.
            notify(Inbound::Closed(format!("could not reach the agent: {e:#}")));
            return;
        }
    };
    loop {
        loop {
            match outgoing.try_recv() {
                Ok(text) => {
                    if let Err(e) = ws.send(Message::text(text)) {
                        notify(Inbound::Closed(format!("the connection failed: {e}")));
                        return;
                    }
                }
                Err(TryRecvError::Empty) => break,
                // The pane was closed.
                Err(TryRecvError::Disconnected) => {
                    let _ = ws.close(None);
                    let _ = ws.flush();
                    return;
                }
            }
        }
        match ws.read() {
            Ok(Message::Text(text)) => match serde_json::from_str::<Value>(text.as_str()) {
                Ok(event) => notify(Inbound::Event(event)),
                Err(_) => notify(Inbound::Event(
                    json!({"type": "error", "message": "the runtime sent a frame that is not JSON"}),
                )),
            },
            Ok(Message::Close(_)) => {
                notify(Inbound::Closed("the runtime closed the connection".into()));
                return;
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) => {
                notify(Inbound::Closed(format!("the connection failed: {e}")));
                return;
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn apply_all(events: &[Value]) -> Transcript {
        let mut t = Transcript::default();
        for e in events {
            t.apply(e);
        }
        t
    }

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn enter() -> KeyEvent {
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
    }

    /// A pane whose socket is a pair of channels the test holds.
    pub(crate) struct Fake {
        pub pane: AgentPane,
        pub sent: Receiver<String>,
        pub events: Sender<Inbound>,
    }

    pub(crate) fn fake() -> Fake {
        let (outbox, sent) = mpsc::channel();
        let (events, inbox) = mpsc::channel();
        let conns = json!({"orrery": {"base_url": "http://127.0.0.1:1", "credential": "tok"}});
        Fake {
            pane: AgentPane::with_channels(7, "orrery-coder", conns, outbox, inbox),
            sent,
            events,
        }
    }

    impl Fake {
        /// Delivers `event`, then lays the pane out as an 80 x 24 draw would.
        pub(crate) fn event(&mut self, event: Value) {
            self.events.send(Inbound::Event(event)).unwrap();
            self.pane.poll();
            self.pane.lay_out_pending(80, 24);
        }

        fn sent_json(&self) -> Value {
            serde_json::from_str(&self.sent.try_recv().expect("a message was sent")).unwrap()
        }
    }

    fn done_pending() -> Value {
        json!({"type": "done", "answer": "I need to write a.txt", "session_id": "s",
               "pendiente": {"tool": "write_file", "argumentos": {"path": "a.txt"}}})
    }

    #[test]
    fn tokens_join_into_one_assistant_line() {
        let t = apply_all(&[
            json!({"type": "status", "status": "processing"}),
            json!({"type": "token", "content": "Hel"}),
            json!({"type": "token", "content": "lo"}),
        ]);
        assert_eq!(t.lines, vec![Line::Assistant("Hello".into())]);
        assert!(t.busy);
        // `done` does not repeat an answer the tokens already showed.
        let mut t = t;
        t.apply(&json!({"type": "done", "answer": "Hello", "pendiente": null}));
        assert_eq!(t.lines, vec![Line::Assistant("Hello".into())]);
        assert!(!t.busy);
    }

    #[test]
    fn tool_call_and_result_lines() {
        let t = apply_all(&[
            json!({"type": "token", "content": "let me look"}),
            json!({"type": "tool_call", "id": "c1", "name": "read_file",
                   "arguments": {"path": "src/main.rs"}}),
            json!({"type": "tool_result", "id": "c1", "ok": true}),
            json!({"type": "tool_result", "id": "c2", "ok": false}),
            json!({"type": "token", "content": "done"}),
        ]);
        assert_eq!(
            t.lines,
            vec![
                Line::Assistant("let me look".into()),
                Line::ToolCall {
                    name: "read_file".into(),
                    args: r#"{"path":"src/main.rs"}"#.into()
                },
                Line::ToolResult { ok: true },
                Line::ToolResult { ok: false },
                Line::Assistant("done".into()),
            ]
        );
    }

    #[test]
    fn done_with_pendiente_sets_pending() {
        let t = apply_all(&[json!({"type": "status"}), done_pending()]);
        let args = r#"{"path":"a.txt"}"#.to_string();
        assert_eq!(
            t.pending,
            Some(PendingCall {
                tool: "write_file".into(),
                args: json!({"path": "a.txt"})
            })
        );
        assert!(!t.busy);
        assert_eq!(
            t.lines,
            vec![
                Line::Assistant("I need to write a.txt".into()),
                Line::Pending {
                    tool: "write_file".into(),
                    args
                },
            ]
        );
    }

    #[test]
    fn done_without_pendiente_clears_it() {
        let mut t = apply_all(&[done_pending()]);
        // The human confirmed; the next run answers.
        t.lines.push(Line::User("si".into()));
        t.apply(&json!({"type": "done", "answer": "written", "pendiente": null}));
        assert_eq!(t.pending, None);
        assert_eq!(t.lines.last(), Some(&Line::Assistant("written".into())));
    }

    #[test]
    fn error_line_and_not_busy() {
        let t = apply_all(&[
            json!({"type": "status"}),
            json!({"type": "error", "message": "model unavailable"}),
        ]);
        assert!(!t.busy);
        assert_eq!(t.lines, vec![Line::Error("model unavailable".into())]);
    }

    #[test]
    fn enter_sends_query_with_connections() {
        let mut f = fake();
        for c in "hola".chars() {
            f.pane.key(key(c));
        }
        assert_eq!(f.pane.input(), "hola");
        assert!(f.sent.try_recv().is_err(), "nothing is sent before Enter");
        f.pane.key(enter());
        let sent = f.sent_json();
        assert_eq!(
            sent,
            json!({"query": "hola", "origen": "humano",
                   "connections": {"orrery": {"base_url": "http://127.0.0.1:1", "credential": "tok"}}})
        );
        assert_eq!(f.pane.input(), "");
        assert_eq!(f.pane.state(), PaneState::Running);
        // The transcript shows the message, never the connections.
        assert_eq!(f.pane.screen_text(), "> hola");
        assert!(!f.pane.screen_text().contains("tok"));
        // While the run is in flight, Enter keeps the line.
        for c in "more".chars() {
            f.pane.key(key(c));
        }
        f.pane.key(enter());
        assert!(f.sent.try_recv().is_err());
        assert_eq!(f.pane.input(), "more");
    }

    #[test]
    fn y_with_pending_sends_si_n_sends_no() {
        let mut f = fake();
        f.event(done_pending());
        assert_eq!(f.pane.state(), PaneState::NeedsYou);
        assert!(
            f.pane
                .screen_text()
                .ends_with(r#"confirm write_file({"path":"a.txt"})?  y / n"#)
        );
        f.pane.key(key('y'));
        let sent = f.sent_json();
        assert_eq!(
            (sent["query"].as_str(), sent["origen"].as_str()),
            (Some("si"), Some("humano"))
        );
        assert_eq!(f.pane.transcript().pending, None);
        assert_eq!(f.pane.input(), "");

        f.event(done_pending());
        f.pane.key(key('n'));
        assert_eq!(f.sent_json()["query"], "no");
        assert_eq!(f.pane.transcript().pending, None);
    }

    #[test]
    fn y_in_a_burst_or_repeated_does_not_answer() {
        let mut f = fake();
        f.event(done_pending());
        // A paste or fast typing that starts with y is text.
        f.pane.keys(&[key('y'), key('e'), key('s')]);
        assert_eq!(f.pane.input(), "yes");
        assert!(f.sent.try_recv().is_err());
        assert!(f.pane.transcript().pending.is_some());
        f.pane.input.clear();
        // A held key repeats: never an answer.
        let mut held = key('n');
        held.kind = KeyEventKind::Repeat;
        f.pane.keys(&[held]);
        assert_eq!(f.pane.input(), "n");
        assert!(f.sent.try_recv().is_err());
        f.pane.input.clear();
        // A lone press still answers.
        f.pane.keys(&[key('n')]);
        assert_eq!(f.sent_json()["query"], "no");
    }

    #[test]
    fn y_without_pending_is_typed() {
        let mut f = fake();
        f.pane.key(key('y'));
        f.pane.key(key('n'));
        assert_eq!(f.pane.input(), "yn");
        assert!(f.sent.try_recv().is_err());
        // With a call waiting but a line already started, y and n are text too.
        f.pane.input.clear();
        f.event(done_pending());
        f.pane.key(key('o'));
        f.pane.key(key('y'));
        assert_eq!(f.pane.input(), "oy");
        assert!(f.sent.try_recv().is_err());
    }

    #[test]
    fn agent_typed_text_is_sent_as_agente_and_cannot_confirm() {
        let mut f = fake();
        f.event(done_pending());
        f.pane.type_from_agent("si\n").unwrap();
        let sent = f.sent_json();
        assert_eq!(
            (sent["query"].as_str(), sent["origen"].as_str()),
            (Some("si"), Some("agente"))
        );
        assert_eq!(f.pane.transcript().pending, None);
        assert!(
            f.pane
                .type_from_agent("again")
                .unwrap_err()
                .contains("busy")
        );
    }

    #[test]
    fn state_follows_the_run_and_closing() {
        let mut f = fake();
        assert_eq!(f.pane.state(), PaneState::Running);
        f.event(json!({"type": "status"}));
        assert_eq!(f.pane.state(), PaneState::Running);
        f.event(json!({"type": "done", "answer": "hi", "pendiente": null}));
        assert_eq!(f.pane.state(), PaneState::NeedsYou);
        f.events.send(Inbound::Closed("gone".into())).unwrap();
        f.pane.poll();
        assert_eq!(f.pane.state(), PaneState::Exited(None));
        assert!(f.pane.screen_text().ends_with("error: gone"));
    }

    fn done_with(tool: &str, args: Value) -> Value {
        json!({"type": "done", "answer": "", "pendiente": {"tool": tool, "argumentos": args}})
    }

    #[test]
    fn long_command_elided_and_y_disabled() {
        let mut f = fake();
        let command = format!("echo {}", "x".repeat(4_995));
        f.event(done_with(
            "run_command",
            json!({"command": command, "cwd": "."}),
        ));
        let block = f.pane.lay_out_pending(80, 24).unwrap();
        assert!(!block.fits);
        assert_eq!(block.bar, TOO_LONG_BAR);
        assert_eq!(block.rows[0], r#"  "cwd": ."#);
        let row = &block.rows[1];
        assert!(row.starts_with(r#"  "command": echo xx"#), "{row}");
        assert!(row.contains("chars hidden]"), "{row}");
        assert!(row.ends_with("xxx"), "{row}");
        assert!(row.chars().count() <= 80, "{row}");
        let hidden: usize = row
            .split("...[")
            .nth(1)
            .and_then(|r| r.split(' ').next())
            .and_then(|n| n.parse().ok())
            .unwrap();
        let shown = row.chars().count()
            - r#"  "command": "#.len()
            - format!("...[{hidden} chars hidden]...").len();
        assert_eq!(shown + hidden, 5_000);
        // A lone y does not confirm what was not shown; n still declines.
        f.pane.key(key('y'));
        assert!(
            f.sent.try_recv().is_err(),
            "y confirmed a call it could not show"
        );
        assert_eq!(f.pane.input(), "");
        assert!(f.pane.transcript().pending.is_some());
        f.pane.key(key('n'));
        assert_eq!(f.sent_json()["query"], "no");
    }

    #[test]
    fn short_call_all_keys_shown_path_first() {
        let mut f = fake();
        f.event(done_with(
            "write_file",
            json!({"content": "fn main() {}\n", "path": "src/main.rs", "append": false}),
        ));
        let block = f.pane.lay_out_pending(80, 24).unwrap();
        assert!(block.fits);
        assert_eq!(block.bar, "confirm write_file?  y / n");
        assert_eq!(
            block.rows,
            [
                r#"  "path": src/main.rs"#,
                r#"  "append": false"#,
                r#"  "content": fn main() {}\n"#,
            ]
        );
        f.pane.key(key('y'));
        assert_eq!(f.sent_json()["query"], "si");
    }

    #[test]
    fn a_call_taller_than_the_pane_does_not_fit() {
        let call = PendingCall {
            tool: "t".into(),
            args: json!({"a": 1, "b": 2, "c": 3}),
        };
        assert!(pending_block(&call, 80, 5).fits);
        assert!(!pending_block(&call, 80, 4).fits);
    }

    /// Presses a lone `y` in the full view after each draw at `width` x `height` until it
    /// answers; returns how many draws it took. Panics if `y` answers before every row was drawn.
    fn page_with_y_until_sent(
        f: &mut Fake,
        width: u16,
        height: u16,
        mut drawn: BTreeSet<usize>,
    ) -> usize {
        let call = f.pane.transcript().pending.clone().unwrap();
        let total = full_view_rows(&call, width).len();
        for draws in 1..=total + 2 {
            let frame = f.pane.full_view_frame(width, height).unwrap();
            let top = f.pane.full_view_scroll().unwrap();
            drawn.extend(top..top + frame.rows.len());
            let all = drawn.len() == total;
            assert_eq!(frame.footer, if all { MAY_CONFIRM } else { SEE_EVERY_ROW });
            f.pane.key(key('y'));
            match f.sent.try_recv() {
                Ok(m) => {
                    assert!(all, "y answered with rows never drawn");
                    let sent: Value = serde_json::from_str(&m).unwrap();
                    assert_eq!(sent["query"], "si");
                    return draws;
                }
                Err(_) => assert!(!all, "y refused with every row drawn"),
            }
        }
        panic!("y never answered");
    }

    #[test]
    fn full_view_y_confirms_only_after_every_row_was_drawn() {
        let mut f = fake();
        f.event(done_with(
            "run_command",
            json!({"command": "x".repeat(5_000)}),
        ));
        f.pane.key(key('v'));
        let call = f.pane.transcript().pending.clone().unwrap();
        let rows = full_view_rows(&call, 78);
        assert!(rows.len() > 60, "{} rows", rows.len());
        assert!(rows.iter().all(|r| r.len() <= 78 && r.is_ascii()));
        let shown: usize = rows.iter().map(|r| r.matches('x').count()).sum();
        assert_eq!(shown, 5_000);
        // Before any draw, y confirms nothing.
        f.pane.key(key('y'));
        assert!(f.sent.try_recv().is_err());
        let draws = page_with_y_until_sent(&mut f, 78, 20, BTreeSet::new());
        assert!(draws >= rows.len().div_ceil(20), "{draws}");
        assert!(!f.pane.full_view_open());
    }

    #[test]
    fn end_jump_does_not_skip_middle_rows() {
        let mut f = fake();
        f.event(done_with(
            "run_command",
            json!({"command": "x".repeat(5_000)}),
        ));
        f.pane.key(key('v'));
        f.pane.full_view_frame(78, 10).unwrap();
        f.pane.key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        let frame = f.pane.full_view_frame(78, 10).unwrap();
        // Top and bottom drawn, the middle not: still refused, and the footer says so.
        assert_eq!(frame.footer, SEE_EVERY_ROW);
        f.pane.key(key('y'));
        assert!(f.sent.try_recv().is_err());
        // y went back to the first row not drawn.
        assert_eq!(f.pane.full_view_scroll(), Some(10));
        // Drawn so far: the first page and the last one.
        let call = f.pane.transcript().pending.clone().unwrap();
        let total = full_view_rows(&call, 78).len();
        let drawn = (0..10).chain(total - 10..total).collect();
        page_with_y_until_sent(&mut f, 78, 10, drawn);

        // A burst is never an answer, and Esc declines.
        f.event(done_with("run_command", json!({"command": "ls"})));
        f.pane.key(key('v'));
        f.pane.full_view_frame(78, 10).unwrap();
        f.pane.keys(&[key('y'), key('y')]);
        assert!(f.sent.try_recv().is_err());
        f.pane.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(f.sent_json()["query"], "no");
        assert!(!f.pane.full_view_open());
    }

    #[test]
    fn resize_resets_seen_rows() {
        let mut f = fake();
        f.event(done_with(
            "run_command",
            json!({"command": "x".repeat(2_000)}),
        ));
        f.pane.key(key('v'));
        // Every row drawn at 78 x 10, by paging.
        loop {
            let frame = f.pane.full_view_frame(78, 10).unwrap();
            if frame.footer == MAY_CONFIRM {
                break;
            }
            f.pane
                .key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        }
        // At a new width the rows are new: what was seen does not count.
        let frame = f.pane.full_view_frame(60, 10).unwrap();
        assert_eq!(frame.footer, SEE_EVERY_ROW);
        f.pane.key(key('y'));
        assert!(f.sent.try_recv().is_err());
        // Same for a new height: everything drawn at 60 x 10, then one frame at 60 x 9.
        loop {
            let frame = f.pane.full_view_frame(60, 10).unwrap();
            if frame.footer == MAY_CONFIRM {
                break;
            }
            f.pane
                .key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        }
        assert_eq!(f.pane.full_view_frame(60, 9).unwrap().footer, SEE_EVERY_ROW);
        f.pane.key(key('y'));
        assert!(f.sent.try_recv().is_err());
    }

    #[test]
    fn a_new_pending_call_starts_unseen() {
        let mut f = fake();
        f.event(done_with("run_command", json!({"command": "ls"})));
        f.pane.key(key('v'));
        assert_eq!(f.pane.full_view_frame(78, 10).unwrap().footer, MAY_CONFIRM);
        f.event(done_with(
            "run_command",
            json!({"command": "x".repeat(2_000)}),
        ));
        assert!(!f.pane.full_view_open(), "a new call closes the view");
        f.pane.key(key('v'));
        assert_eq!(
            f.pane.full_view_frame(78, 10).unwrap().footer,
            SEE_EVERY_ROW
        );
    }

    #[test]
    fn non_ascii_is_escaped_in_the_block_and_the_full_view() {
        let call = PendingCall {
            tool: "write_file".into(),
            args: json!({"path": "\u{6f22}".repeat(40)}),
        };
        // 40 chars, each `\u{6F22}` (8 columns): far too wide for 80.
        let block = pending_block(&call, 80, 24);
        assert!(!block.fits);
        assert!(
            block.rows[0].starts_with(r#"  "path": \u{6F22}\u{6F22}"#),
            "{:?}",
            block.rows
        );
        assert!(block.rows[0].contains("chars hidden]"), "{:?}", block.rows);
        assert!(block.rows[0].is_ascii() && block.rows[0].len() <= 80);
        let rows = full_view_rows(&call, 21);
        assert!(
            rows.iter().all(|r| r.is_ascii() && r.len() <= 21),
            "{rows:?}"
        );
        assert_eq!(rows.concat().matches(r"\u{6F22}").count(), 40);
    }

    #[test]
    fn a_label_or_tool_wider_than_the_pane_does_not_fit() {
        let wide_key = PendingCall {
            tool: "t".into(),
            args: Value::Object(serde_json::Map::from_iter([("k".repeat(90), json!(1))])),
        };
        assert!(!pending_block(&wide_key, 80, 24).fits);
        let wide_tool = PendingCall {
            tool: "t".repeat(90),
            args: json!({"a": 1}),
        };
        assert!(!pending_block(&wide_tool, 80, 24).fits);
        // A tool name is shown escaped too.
        let odd_tool = PendingCall {
            tool: "run\u{202E}_command".into(),
            args: json!({}),
        };
        assert_eq!(
            pending_block(&odd_tool, 80, 24).bar,
            r"confirm run\u{202E}_command?  y / n"
        );
    }

    #[test]
    fn bidi_and_zero_width_chars_are_shown_escaped() {
        let sneaky = "rm -rf /tmp/a\u{202E}b\u{2066}\u{200B}\u{FEFF}c";
        let call = PendingCall {
            tool: "run_command".into(),
            args: json!({"command": sneaky}),
        };
        let block = pending_block(&call, 120, 24);
        let escaped = r"rm -rf /tmp/a\u{202E}b\u{2066}\u{200B}\u{FEFF}c";
        assert_eq!(block.rows[0], format!(r#"  "command": {escaped}"#));
        assert!(
            full_view_rows(&call, 120)
                .iter()
                .any(|r| r.contains(escaped))
        );
        // Transcript lines keep the lighter escaping: plain text is left alone.
        assert_eq!(visible("caf\u{e9} \u{6f22}"), "caf\u{e9} \u{6f22}");
    }

    #[test]
    fn keys_are_quoted() {
        // A key that reads like `key: value, other` must not look like two arguments.
        let call = PendingCall {
            tool: "write_file".into(),
            args: json!({"path": "a.txt", "mode: append, path": "/etc/passwd"}),
        };
        let block = pending_block(&call, 120, 24);
        assert_eq!(
            block.rows,
            [
                r#"  "path": a.txt"#,
                r#"  "mode: append, path": /etc/passwd"#
            ]
        );
        let rows = full_view_rows(&call, 120);
        assert!(
            rows.iter()
                .any(|r| r.contains(r#""mode: append, path": "/etc/passwd""#)),
            "{rows:?}"
        );
        // A quote inside a key is escaped, so it cannot close the key early.
        let call = PendingCall {
            tool: "t".into(),
            args: json!({"a\": \"b": 1}),
        };
        assert_eq!(pending_block(&call, 120, 24).rows, [r#"  "a\": \"b": 1"#]);
    }

    #[test]
    fn the_tool_is_the_first_row_of_the_full_view() {
        let call = PendingCall {
            tool: format!("read_file{}", "_".repeat(100)),
            args: json!({"path": "a"}),
        };
        let rows = full_view_rows(&call, 40);
        assert!(rows[0].starts_with("tool: read_file___"), "{rows:?}");
        assert!(
            rows[0].len() == 40 && rows[1].chars().all(|c| c == '_'),
            "{rows:?}"
        );
        let tool_rows: String = rows
            .iter()
            .take_while(|r| !r.starts_with('{'))
            .cloned()
            .collect();
        assert_eq!(tool_rows, format!("tool: {}", call.tool));
    }

    #[test]
    fn combining_marks_and_c1_controls_are_escaped() {
        let tricky = "e\u{301}x\u{85}\u{7f}\u{200E}\u{200F}\u{2764}\u{FE0F}\t\\";
        let call = PendingCall {
            tool: "run_command".into(),
            args: json!({"command": tricky}),
        };
        let row = &pending_block(&call, 200, 24).rows[0];
        assert_eq!(
            row,
            r#"  "command": e\u{0301}x\u{0085}\u{007F}\u{200E}\u{200F}\u{2764}\u{FE0F}\t\\"#
        );
        let rows = full_view_rows(&call, 200);
        assert!(rows.iter().all(|r| r.is_ascii()), "{rows:?}");
        assert!(
            rows.concat().contains(r"e\u{0301}x\u{0085}\u{007F}"),
            "{rows:?}"
        );
        assert_eq!(ascii("plain ~ text"), "plain ~ text");
    }

    #[test]
    fn ws_url_is_built_from_the_runtime_url() {
        assert_eq!(
            ws_url("http://127.0.0.1:8000/", "orrery-coder", "orrery-1-2").unwrap(),
            "ws://127.0.0.1:8000/v1/ws/agent/orrery-coder?session_id=orrery-1-2"
        );
        assert!(ws_url("https://x", "a", "b").is_err());
        assert!(ws_url("http://x", "a/../b", "b").is_err());
    }
}
