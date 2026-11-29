//! Pane tools: an MCP agent lists, reads, types into, spawns and waits on Orrery's panes.
//!
//! The panes belong to the event loop's thread. Tool calls reach it as [`PaneRequest`]s over a
//! [`PaneBridge`]; the loop answers them from [`PaneService::serve`], called once per tick. That
//! call never blocks: a `wait_pane` is parked in a pending list and re-checked on every tick until
//! it matches, its pane exits or closes, or it times out.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use regex::{Regex, RegexBuilder};
use rmcp::model::JsonObject;
use serde_json::{Value, json};

use super::{ToolInfo, opt_str, opt_u64, opt_usize, req_str};
use crate::detect::PaneState;
use crate::pane::PaneId;
use crate::session::PaneKind;

/// Lines `read_pane` returns when `lines` is not given.
pub const DEFAULT_READ_LINES: usize = 60;
/// `wait_pane` timeout when `timeout_ms` is not given.
pub const DEFAULT_WAIT_MS: u64 = 120_000;
/// Longest `wait_pane` timeout; larger requests are lowered to it.
pub const MAX_WAIT_MS: u64 = 600_000;
/// How long a tool call waits for the loop to answer anything but a wait.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long past its own timeout a `wait_pane` call waits for the loop's answer.
pub const WAIT_REPLY_GRACE: Duration = Duration::from_secs(2);
/// Compiled size limit for `wait_pane` regexes.
const REGEX_SIZE_LIMIT: usize = 1 << 20;

/// What a pane tool asks the event loop to do.
#[derive(Debug, Clone, PartialEq)]
pub enum PaneOp {
    List,
    Read {
        id: PaneId,
        lines: usize,
    },
    Send {
        id: PaneId,
        text: String,
    },
    Spawn {
        kind: PaneKind,
        agent: Option<String>,
    },
    Wait {
        id: PaneId,
        until: WaitUntil,
        timeout_ms: u64,
    },
}

/// The condition a `wait_pane` waits for.
#[derive(Debug, Clone, PartialEq)]
pub enum WaitUntil {
    /// The regex matches the pane's visible screen.
    Regex(String),
    /// No output for this many ms, counted from the later of the last output and the wait's start.
    IdleMs(u64),
    /// The pane's process exited.
    Exit,
    /// The pane "needs you" (quiet after answering).
    Waiting,
}

/// One request to the event loop. The reply is the tool's result, or `{"error": message}`.
pub struct PaneRequest {
    pub op: PaneOp,
    pub reply: Sender<Value>,
}

/// The MCP server's handle to the event loop.
#[derive(Clone)]
pub struct PaneBridge(pub Sender<PaneRequest>);

/// A pane as the loop reports it.
#[derive(Debug, Clone)]
pub struct PaneInfo {
    pub id: PaneId,
    pub kind: PaneKind,
    pub label: String,
    pub state: PaneState,
    /// When output was last processed (spawn time if none yet).
    pub last_output: Instant,
}

/// What [`PaneService`] needs from the owner of the panes (the event loop, or a test double).
pub trait PaneHost {
    /// Every pane, in a stable order.
    fn panes(&self) -> Vec<PaneInfo>;
    /// The pane's visible screen as text; `None` for an unknown pane.
    fn screen_text(&self, id: PaneId) -> Option<String>;
    /// Writes bytes to a live pane as typed.
    fn write(&mut self, id: PaneId, bytes: &[u8]) -> Result<(), String>;
    /// Delivers `send_to_pane` text (newlines as `\n`). By default it is typed, each newline as
    /// Enter; a pane that takes text rather than keys (an agent pane) overrides this.
    fn send_text(&mut self, id: PaneId, text: &str) -> Result<(), String> {
        type_text(self, id, text)
    }
    /// Starts a new pane of `kind` (chatting with `agent`, for kind agent) and returns its id.
    fn spawn(&mut self, kind: PaneKind, agent: Option<String>) -> Result<PaneId, String>;

    fn pane(&self, id: PaneId) -> Option<PaneInfo> {
        self.panes().into_iter().find(|p| p.id == id)
    }
}

/// The loop side of the bridge: answers requests and keeps the waits still pending.
#[derive(Default)]
pub struct PaneService {
    waits: Vec<PendingWait>,
}

struct PendingWait {
    id: PaneId,
    cond: Cond,
    started: Instant,
    deadline: Instant,
    reply: Sender<Value>,
}

enum Cond {
    Regex(Regex),
    IdleMs(u64),
    Exit,
    Waiting,
}

impl PaneService {
    /// Answers every request already queued on `rx` and re-checks the pending waits, without
    /// blocking. Returns whether any request arrived (the panes may have changed).
    pub fn serve(&mut self, host: &mut dyn PaneHost, rx: &Receiver<PaneRequest>) -> bool {
        let mut any = false;
        while let Ok(request) = rx.try_recv() {
            any = true;
            self.handle(host, request);
        }
        let now = Instant::now();
        self.waits.retain(|w| match w.check(host, now) {
            Some(answer) => {
                // The caller may have given up; nothing to do then.
                let _ = w.reply.send(answer);
                false
            }
            None => true,
        });
        any
    }

    /// Waits not answered yet.
    pub fn pending(&self) -> usize {
        self.waits.len()
    }

    fn handle(&mut self, host: &mut dyn PaneHost, request: PaneRequest) {
        let PaneRequest { op, reply } = request;
        let answer = match op {
            PaneOp::Wait {
                id,
                until,
                timeout_ms,
            } => match wait_condition(host, id, until) {
                // `serve` checks it on this same tick, so a wait already met answers at once.
                Ok(cond) => {
                    let started = Instant::now();
                    self.waits.push(PendingWait {
                        id,
                        cond,
                        started,
                        deadline: started + Duration::from_millis(timeout_ms.min(MAX_WAIT_MS)),
                        reply,
                    });
                    return;
                }
                Err(e) => Err(e),
            },
            op => answer(host, op),
        };
        let _ = reply.send(answer.unwrap_or_else(|e| json!({ "error": e })));
    }
}

/// Answers every op but `Wait`.
fn answer(host: &mut dyn PaneHost, op: PaneOp) -> Result<Value, String> {
    match op {
        PaneOp::List => Ok(host
            .panes()
            .iter()
            .map(|p| {
                json!({
                    "id": p.id,
                    "kind": kind_name(&p.kind),
                    "label": p.label,
                    "state": state_name(p.state),
                })
            })
            .collect()),
        PaneOp::Read { id, lines } => {
            let text = host.screen_text(id).ok_or_else(|| no_pane(id))?;
            let all: Vec<&str> = text.lines().collect();
            Ok(Value::String(
                all[all.len().saturating_sub(lines)..].join("\n"),
            ))
        }
        PaneOp::Send { id, text } => {
            let pane = host.pane(id).ok_or_else(|| no_pane(id))?;
            if let PaneState::Exited(_) = pane.state {
                return Err(format!("pane {id} has exited"));
            }
            host.send_text(id, &text)?;
            Ok(json!({ "sent": typed_bytes(&text).len() }))
        }
        PaneOp::Spawn { kind, agent } => Ok(json!({ "id": host.spawn(kind, agent)? })),
        PaneOp::Wait { .. } => Err("internal: waits are parked, not answered".into()),
    }
}

/// Validates a wait against the pane it names and compiles its condition.
fn wait_condition(host: &dyn PaneHost, id: PaneId, until: WaitUntil) -> Result<Cond, String> {
    host.pane(id).ok_or_else(|| no_pane(id))?;
    Ok(match until {
        WaitUntil::Regex(pattern) => Cond::Regex(compile(&pattern)?),
        WaitUntil::IdleMs(ms) => Cond::IdleMs(ms),
        WaitUntil::Exit => Cond::Exit,
        WaitUntil::Waiting => Cond::Waiting,
    })
}

fn compile(pattern: &str) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| format!("invalid regex: {e}"))
}

impl PendingWait {
    /// The answer once the wait is over: matched, pane exited, pane closed or timed out.
    fn check(&self, host: &dyn PaneHost, now: Instant) -> Option<Value> {
        let Some(pane) = host.pane(self.id) else {
            return Some(json!({ "error": format!("pane {} was closed", self.id) }));
        };
        let exited = matches!(pane.state, PaneState::Exited(_));
        let matched = match &self.cond {
            Cond::Regex(re) => host
                .screen_text(self.id)
                .is_some_and(|text| re.is_match(&text)),
            Cond::IdleMs(ms) => {
                let since = pane.last_output.max(self.started);
                now.saturating_duration_since(since) >= Duration::from_millis(*ms)
            }
            Cond::Exit => exited,
            Cond::Waiting => pane.state == PaneState::NeedsYou,
        };
        // An exited pane will not change any more, so the wait ends either way.
        let timed_out = !matched && !exited && now >= self.deadline;
        (matched || exited || timed_out).then(
            || json!({"matched": matched, "timed_out": timed_out, "state": state_name(pane.state)}),
        )
    }
}

const LOOP_GONE: &str = "Orrery is not running; pane tools are unavailable";

fn no_pane(id: PaneId) -> String {
    format!("no pane {id}; list_panes shows the open ones")
}

fn state_name(state: PaneState) -> &'static str {
    match state {
        PaneState::Running => "running",
        PaneState::NeedsYou => "waiting",
        PaneState::Exited(_) => "exited",
    }
}

fn kind_name(kind: &PaneKind) -> &'static str {
    match kind {
        PaneKind::Claude => "claude",
        PaneKind::Codex => "codex",
        PaneKind::Shell => "shell",
        PaneKind::Command => "command",
        PaneKind::Agent => "agent",
    }
}

/// `text` as typed keys: each newline (`\n` or `\r\n`) becomes Enter (`\r`).
pub fn typed_bytes(text: &str) -> Vec<u8> {
    text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
}

/// How long an Enter waits after the write before it. A CLI that reads a burst of input as a
/// paste (Claude Code) takes an Enter inside it as a newline and submits nothing; in the v1
/// acceptance on Windows a gap of 30 to 300 ms submitted every time but once, a single write
/// never.
pub const ENTER_GAP: Duration = Duration::from_millis(100);

/// [`typed_bytes`] split into the writes that type it: each run of text one write, each Enter
/// a write of its own.
pub fn typed_writes(text: &str) -> Vec<Vec<u8>> {
    let mut writes = vec![];
    for (i, line) in typed_bytes(text).split(|&b| b == b'\r').enumerate() {
        if i > 0 {
            writes.push(b"\r".to_vec());
        }
        if !line.is_empty() {
            writes.push(line.to_vec());
        }
    }
    writes
}

/// Types `text` into pane `id`: the text, and each Enter on its own write [`ENTER_GAP`] later.
/// Blocks the caller for the gaps (one per newline).
pub fn type_text<H: PaneHost + ?Sized>(host: &mut H, id: PaneId, text: &str) -> Result<(), String> {
    for write in typed_writes(text) {
        if write == b"\r" {
            std::thread::sleep(ENTER_GAP);
        }
        host.write(id, &write)?;
    }
    Ok(())
}

/// The pane tools, for [`super::tool_catalog`].
pub fn catalog() -> Vec<ToolInfo> {
    vec![
        ToolInfo {
            name: "list_panes",
            description: "List Orrery's panes as [{id, kind, label, state}]; state is running, \
                          waiting (quiet after answering, needs input) or exited.",
            input_schema: json!({"type": "object", "properties": {}}),
            writes: false,
        },
        ToolInfo {
            name: "read_pane",
            description: "Read the last `lines` lines (default 60; 0 also means 60) of a pane's \
                          visible screen.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "minimum": 0},
                    "lines": {"type": "integer", "minimum": 0}
                },
                "required": ["id"]
            }),
            writes: false,
        },
        ToolInfo {
            name: "send_to_pane",
            description: "Type `text` into a running pane as keystrokes; each newline is Enter \
                          (end the text with a newline to submit it).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "minimum": 0},
                    "text": {"type": "string"}
                },
                "required": ["id", "text"]
            }),
            writes: true,
        },
        ToolInfo {
            name: "spawn_pane",
            description: "Open a new pane at the end of the active tab and return {id}. `kind` \
                          is claude, codex, shell or agent; kind agent needs `agent`, the name \
                          of an Astromesh agent registered by Orrery (e.g. orrery-reviewer).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["claude", "codex", "shell", "agent"]},
                    "agent": {"type": "string", "description": "Agent name, for kind agent"}
                },
                "required": ["kind"]
            }),
            writes: true,
        },
        ToolInfo {
            name: "wait_pane",
            description: "Wait until a pane meets `until`, then return {matched, timed_out, \
                          state}. `until` holds exactly one of: regex (matches the visible \
                          screen), idle_ms (no output for that long, counted from the wait's \
                          start at the earliest), exit: true (the process ended) or waiting: \
                          true (the pane needs input). A pane that exits ends any wait. Default \
                          timeout 120000 ms, at most 600000.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "minimum": 0},
                    "until": {
                        "type": "object",
                        "properties": {
                            "regex": {"type": "string"},
                            "idle_ms": {"type": "integer", "minimum": 0},
                            "exit": {"type": "boolean", "const": true},
                            "waiting": {"type": "boolean", "const": true}
                        },
                        "minProperties": 1,
                        "maxProperties": 1
                    },
                    "timeout_ms": {"type": "integer", "minimum": 1}
                },
                "required": ["id", "until"]
            }),
            writes: false,
        },
    ]
}

/// Whether `name` is a pane tool.
pub fn is_pane_tool(name: &str) -> bool {
    matches!(
        name,
        "list_panes" | "read_pane" | "send_to_pane" | "spawn_pane" | "wait_pane"
    )
}

/// Runs pane tool `name`: parses its arguments, asks the loop and waits for the answer. Blocks
/// the calling thread (the MCP server calls it from `spawn_blocking`).
pub fn call(bridge: &PaneBridge, name: &str, args: &JsonObject) -> Result<String, String> {
    call_within(bridge, name, args, REPLY_TIMEOUT)
}

/// [`call`] with `reply_timeout` for every op but a wait, which gets its own timeout plus
/// [`WAIT_REPLY_GRACE`].
fn call_within(
    bridge: &PaneBridge,
    name: &str,
    args: &JsonObject,
    reply_timeout: Duration,
) -> Result<String, String> {
    let op = parse_op(name, args)?;
    let deadline = match &op {
        PaneOp::Wait { timeout_ms, .. } => Duration::from_millis(*timeout_ms) + WAIT_REPLY_GRACE,
        _ => reply_timeout,
    };
    let (reply, answer) = channel();
    bridge
        .0
        .send(PaneRequest { op, reply })
        .map_err(|_| LOOP_GONE.to_string())?;
    // The loop drops a request's sender only by answering it or by ending.
    let value = answer.recv_timeout(deadline).map_err(|e| match e {
        RecvTimeoutError::Timeout => "Orrery did not answer in time".to_string(),
        RecvTimeoutError::Disconnected => LOOP_GONE.to_string(),
    })?;
    match value {
        Value::Object(o) if o.len() == 1 && o.contains_key("error") => Err(o["error"]
            .as_str()
            .unwrap_or("pane tool failed")
            .to_string()),
        Value::String(text) => Ok(text),
        other => Ok(other.to_string()),
    }
}

fn parse_op(name: &str, args: &JsonObject) -> Result<PaneOp, String> {
    Ok(match name {
        "list_panes" => PaneOp::List,
        "read_pane" => PaneOp::Read {
            id: req_id(args)?,
            lines: opt_usize(args, "lines")?
                .filter(|&n| n > 0)
                .unwrap_or(DEFAULT_READ_LINES),
        },
        "send_to_pane" => PaneOp::Send {
            id: req_id(args)?,
            text: req_str(args, "text")?.to_string(),
        },
        "spawn_pane" => {
            let kind = match req_str(args, "kind")? {
                "claude" => PaneKind::Claude,
                "codex" => PaneKind::Codex,
                "shell" => PaneKind::Shell,
                "agent" => PaneKind::Agent,
                other => {
                    return Err(format!(
                        "unknown kind {other:?}; use claude, codex, shell or agent"
                    ));
                }
            };
            let agent = opt_str(args, "agent")?.map(str::to_string);
            match (&kind, &agent) {
                (PaneKind::Agent, None) => return Err("kind agent needs `agent`".into()),
                (PaneKind::Agent, Some(_)) | (_, None) => {}
                (_, Some(_)) => return Err("`agent` goes with kind agent only".into()),
            }
            PaneOp::Spawn { kind, agent }
        }
        "wait_pane" => PaneOp::Wait {
            id: req_id(args)?,
            until: parse_until(args.get("until"))?,
            timeout_ms: opt_u64(args, "timeout_ms")?
                .unwrap_or(DEFAULT_WAIT_MS)
                .min(MAX_WAIT_MS),
        },
        other => return Err(format!("unknown tool {other}")),
    })
}

fn req_id(args: &JsonObject) -> Result<PaneId, String> {
    opt_u64(args, "id")?.ok_or_else(|| "missing required argument `id`".to_string())
}

fn parse_until(until: Option<&Value>) -> Result<WaitUntil, String> {
    const SHAPE: &str =
        "`until` must hold exactly one of regex, idle_ms, exit: true or waiting: true";
    let Some(Value::Object(o)) = until else {
        return Err(SHAPE.into());
    };
    let mut entries = o.iter();
    let (Some((key, value)), None) = (entries.next(), entries.next()) else {
        return Err(SHAPE.into());
    };
    match (key.as_str(), value) {
        // Compiled here too, so a bad pattern fails before reaching the loop.
        ("regex", Value::String(pattern)) => {
            compile(pattern)?;
            Ok(WaitUntil::Regex(pattern.clone()))
        }
        ("idle_ms", Value::Number(n)) if n.is_u64() => {
            Ok(WaitUntil::IdleMs(n.as_u64().unwrap_or_default()))
        }
        ("exit", Value::Bool(true)) => Ok(WaitUntil::Exit),
        ("waiting", Value::Bool(true)) => Ok(WaitUntil::Waiting),
        _ => Err(SHAPE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    /// A pane of the fake loop.
    struct FakePane {
        kind: PaneKind,
        screen: String,
        state: PaneState,
        last_output: Instant,
        typed: Vec<u8>,
        /// Each write on its own, with when it arrived.
        writes: Vec<(Instant, Vec<u8>)>,
    }

    /// The panes a fake loop owns; the test reaches in to change them between ticks.
    #[derive(Default)]
    struct FakeHost {
        panes: HashMap<PaneId, FakePane>,
        next_id: PaneId,
    }

    impl FakeHost {
        fn add(&mut self, screen: &str, state: PaneState) -> PaneId {
            self.next_id += 1;
            self.panes.insert(
                self.next_id,
                FakePane {
                    kind: PaneKind::Shell,
                    screen: screen.into(),
                    state,
                    last_output: Instant::now(),
                    typed: vec![],
                    writes: vec![],
                },
            );
            self.next_id
        }
    }

    impl PaneHost for FakeHost {
        fn panes(&self) -> Vec<PaneInfo> {
            let mut out: Vec<PaneInfo> = self
                .panes
                .iter()
                .map(|(id, p)| PaneInfo {
                    id: *id,
                    kind: p.kind.clone(),
                    label: format!("fake{id}"),
                    state: p.state,
                    last_output: p.last_output,
                })
                .collect();
            out.sort_by_key(|p| p.id);
            out
        }

        fn screen_text(&self, id: PaneId) -> Option<String> {
            self.panes.get(&id).map(|p| p.screen.clone())
        }

        fn write(&mut self, id: PaneId, bytes: &[u8]) -> Result<(), String> {
            let p = self.panes.get_mut(&id).ok_or("no such pane")?;
            p.typed.extend_from_slice(bytes);
            p.writes.push((Instant::now(), bytes.to_vec()));
            Ok(())
        }

        fn spawn(&mut self, kind: PaneKind, agent: Option<String>) -> Result<PaneId, String> {
            if let Some(agent) = agent
                && agent != "orrery-reviewer"
            {
                return Err(format!("unknown agent {agent}"));
            }
            let id = self.add("", PaneState::Running);
            self.panes.get_mut(&id).unwrap().kind = kind;
            Ok(id)
        }
    }

    /// A fake event loop on its own thread: serves the bridge every 5 ms, like the real tick.
    struct FakeLoop {
        host: Arc<Mutex<FakeHost>>,
        bridge: PaneBridge,
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl FakeLoop {
        fn start(host: FakeHost) -> FakeLoop {
            let host = Arc::new(Mutex::new(host));
            let (tx, rx) = channel::<PaneRequest>();
            let stop = Arc::new(AtomicBool::new(false));
            let thread = thread::spawn({
                let host = Arc::clone(&host);
                let stop = Arc::clone(&stop);
                move || {
                    let mut service = PaneService::default();
                    // Only `serve` takes from `rx`, so no request is ever dropped unanswered.
                    while !stop.load(Ordering::SeqCst) {
                        {
                            let mut h = host.lock().unwrap();
                            service.serve(&mut *h, &rx);
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                }
            });
            FakeLoop {
                host,
                bridge: PaneBridge(tx),
                stop,
                thread: Some(thread),
            }
        }

        fn bridge(&self) -> PaneBridge {
            self.bridge.clone()
        }

        fn with<R>(&self, f: impl FnOnce(&mut FakeHost) -> R) -> R {
            f(&mut self.host.lock().unwrap())
        }
    }

    impl Drop for FakeLoop {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    fn args(v: Value) -> JsonObject {
        serde_json::from_value(v).unwrap()
    }

    fn call_json(bridge: &PaneBridge, name: &str, a: Value) -> Value {
        let text = call(bridge, name, &args(a)).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn send_to_unknown_pane_is_error() {
        let fake = FakeLoop::start(FakeHost::default());
        let err = call(
            &fake.bridge(),
            "send_to_pane",
            &args(json!({"id": 42, "text": "ls\n"})),
        )
        .unwrap_err();
        assert!(err.contains("no pane 42"), "{err}");
    }

    #[test]
    fn send_to_exited_pane_is_error() {
        let mut host = FakeHost::default();
        let id = host.add("bye", PaneState::Exited(Some(0)));
        let fake = FakeLoop::start(host);
        let err = call(
            &fake.bridge(),
            "send_to_pane",
            &args(json!({"id": id, "text": "ls\n"})),
        )
        .unwrap_err();
        assert!(err.contains("exited"), "{err}");
        assert!(fake.with(|h| h.panes[&id].typed.is_empty()));
    }

    #[test]
    fn send_types_text_with_enter_for_newlines() {
        let mut host = FakeHost::default();
        let id = host.add("$ ", PaneState::Running);
        let fake = FakeLoop::start(host);
        call(
            &fake.bridge(),
            "send_to_pane",
            &args(json!({"id": id, "text": "echo a\necho b\r\n"})),
        )
        .unwrap();
        assert_eq!(
            fake.with(|h| h.panes[&id].typed.clone()),
            b"echo a\recho b\r"
        );
    }

    /// Claude Code takes a burst of input as a paste, and an Enter inside it as a newline: the
    /// task `send_to_pane` typed stayed in its input box (v1 acceptance). Every Enter is its own
    /// write, `ENTER_GAP` after the text before it.
    #[test]
    fn send_types_each_enter_as_its_own_write_after_a_gap() {
        let mut host = FakeHost::default();
        let id = host.add("$ ", PaneState::Running);
        let fake = FakeLoop::start(host);
        call(
            &fake.bridge(),
            "send_to_pane",
            &args(json!({"id": id, "text": "echo a\n\necho b\n"})),
        )
        .unwrap();
        let writes = fake.with(|h| h.panes[&id].writes.clone());
        let bytes: Vec<&[u8]> = writes.iter().map(|(_, b)| b.as_slice()).collect();
        assert_eq!(bytes, [&b"echo a"[..], b"\r", b"\r", b"echo b", b"\r"]);
        for pair in writes.windows(2) {
            if pair[1].1 == b"\r" {
                assert!(pair[1].0 - pair[0].0 >= ENTER_GAP, "{bytes:?}");
            }
        }
        assert_eq!(typed_writes("no newline"), [b"no newline".to_vec()]);
        assert!(typed_writes("").is_empty());
    }

    #[test]
    fn wait_times_out_with_flag() {
        let mut host = FakeHost::default();
        let id = host.add("working...", PaneState::Running);
        let fake = FakeLoop::start(host);
        let started = Instant::now();
        let v = call_json(
            &fake.bridge(),
            "wait_pane",
            json!({"id": id, "until": {"regex": "done"}, "timeout_ms": 150}),
        );
        assert_eq!(
            v,
            json!({"matched": false, "timed_out": true, "state": "running"})
        );
        assert!(started.elapsed() >= Duration::from_millis(150));
    }

    #[test]
    fn wait_regex_matches() {
        let mut host = FakeHost::default();
        let id = host.add("building", PaneState::Running);
        let fake = FakeLoop::start(host);
        let bridge = fake.bridge();
        let waiter = thread::spawn(move || {
            call_json(
                &bridge,
                "wait_pane",
                json!({"id": id, "until": {"regex": r"tests? passed: \d+"}, "timeout_ms": 5000}),
            )
        });
        thread::sleep(Duration::from_millis(60));
        fake.with(|h| h.panes.get_mut(&id).unwrap().screen = "ok\ntests passed: 12\n".into());
        assert_eq!(
            waiter.join().unwrap(),
            json!({"matched": true, "timed_out": false, "state": "running"})
        );
    }

    #[test]
    fn wait_on_exit_and_on_waiting() {
        let mut host = FakeHost::default();
        let a = host.add("", PaneState::Exited(Some(1)));
        let b = host.add("", PaneState::NeedsYou);
        let fake = FakeLoop::start(host);
        let v = call_json(
            &fake.bridge(),
            "wait_pane",
            json!({"id": a, "until": {"exit": true}}),
        );
        assert_eq!(
            v,
            json!({"matched": true, "timed_out": false, "state": "exited"})
        );
        let v = call_json(
            &fake.bridge(),
            "wait_pane",
            json!({"id": b, "until": {"waiting": true}}),
        );
        assert_eq!(
            v,
            json!({"matched": true, "timed_out": false, "state": "waiting"})
        );
        // A pane that exits can no longer match a regex: the wait ends without timing out.
        let v = call_json(
            &fake.bridge(),
            "wait_pane",
            json!({"id": a, "until": {"regex": "never"}, "timeout_ms": 5000}),
        );
        assert_eq!(
            v,
            json!({"matched": false, "timed_out": false, "state": "exited"})
        );
    }

    #[test]
    fn wait_idle_counts_from_the_wait_start() {
        let mut host = FakeHost::default();
        let id = host.add("", PaneState::Running);
        // Quiet for a long time already: the wait must still last its own idle window.
        host.panes.get_mut(&id).unwrap().last_output = Instant::now() - Duration::from_secs(60);
        let fake = FakeLoop::start(host);
        let started = Instant::now();
        let v = call_json(
            &fake.bridge(),
            "wait_pane",
            json!({"id": id, "until": {"idle_ms": 100}, "timeout_ms": 5000}),
        );
        assert_eq!(v["matched"], true, "{v}");
        assert!(started.elapsed() >= Duration::from_millis(100));
    }

    #[test]
    fn wait_on_closed_pane_is_error() {
        let mut host = FakeHost::default();
        let id = host.add("", PaneState::Running);
        let fake = FakeLoop::start(host);
        let bridge = fake.bridge();
        let waiter = thread::spawn(move || {
            call(
                &bridge,
                "wait_pane",
                &args(json!({"id": id, "until": {"exit": true}, "timeout_ms": 5000})),
            )
        });
        thread::sleep(Duration::from_millis(60));
        fake.with(|h| h.panes.remove(&id));
        let err = waiter.join().unwrap().unwrap_err();
        assert!(err.contains("closed"), "{err}");
    }

    #[test]
    fn read_pane_last_lines() {
        let mut host = FakeHost::default();
        let screen: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        let id = host.add(&screen, PaneState::Running);
        let fake = FakeLoop::start(host);
        let text = call(
            &fake.bridge(),
            "read_pane",
            &args(json!({"id": id, "lines": 3})),
        )
        .unwrap();
        assert_eq!(text, "line 98\nline 99\nline 100");
        let text = call(&fake.bridge(), "read_pane", &args(json!({"id": id}))).unwrap();
        assert_eq!(text.lines().count(), DEFAULT_READ_LINES);
        assert!(text.starts_with("line 41\n"), "{text}");
        // `lines: 0` (a model filling every argument) is the default, not an empty read.
        let text = call(
            &fake.bridge(),
            "read_pane",
            &args(json!({"id": id, "lines": 0})),
        )
        .unwrap();
        assert_eq!(text.lines().count(), DEFAULT_READ_LINES);
        let err = call(&fake.bridge(), "read_pane", &args(json!({"id": 9}))).unwrap_err();
        assert!(err.contains("no pane 9"), "{err}");
    }

    #[test]
    fn list_and_spawn() {
        let mut host = FakeHost::default();
        host.add("", PaneState::NeedsYou);
        let fake = FakeLoop::start(host);
        let v = call_json(&fake.bridge(), "spawn_pane", json!({"kind": "codex"}));
        assert_eq!(v, json!({"id": 2}));
        let v = call_json(&fake.bridge(), "list_panes", json!({}));
        assert_eq!(
            v,
            json!([
                {"id": 1, "kind": "shell", "label": "fake1", "state": "waiting"},
                {"id": 2, "kind": "codex", "label": "fake2", "state": "running"},
            ])
        );
    }

    #[test]
    fn spawn_checks_agent_and_rejects_unknown_kinds() {
        let fake = FakeLoop::start(FakeHost::default());
        let spawn = |a: Value| call(&fake.bridge(), "spawn_pane", &args(a));
        // The host decides which agent names exist.
        let err = spawn(json!({"kind": "agent", "agent": "reviewer"})).unwrap_err();
        assert_eq!(err, "unknown agent reviewer");
        let err = spawn(json!({"kind": "agent"})).unwrap_err();
        assert_eq!(err, "kind agent needs `agent`");
        let err = spawn(json!({"kind": "shell", "agent": "orrery-reviewer"})).unwrap_err();
        assert_eq!(err, "`agent` goes with kind agent only");
        for kind in ["command", "vim"] {
            let err = spawn(json!({"kind": kind})).unwrap_err();
            assert!(err.contains("claude, codex, shell or agent"), "{err}");
        }
        assert!(fake.with(|h| h.panes.is_empty()));
        let v = spawn(json!({"kind": "agent", "agent": "orrery-reviewer"})).unwrap();
        assert_eq!(v, r#"{"id":1}"#);
        assert!(fake.with(|h| h.panes[&1].kind == PaneKind::Agent));
    }

    #[test]
    fn bad_until_is_error() {
        let fake = FakeLoop::start(FakeHost::default());
        for until in [
            json!({}),
            json!({"regex": "a", "exit": true}),
            json!({"regex": "("}),
            json!("exit"),
        ] {
            let mut host_id = 0;
            fake.with(|h| host_id = h.add("", PaneState::Running));
            let r = call(
                &fake.bridge(),
                "wait_pane",
                &args(json!({"id": host_id, "until": until, "timeout_ms": 50})),
            );
            assert!(r.is_err(), "{until} gave {r:?}");
        }
    }

    #[test]
    fn loop_never_blocks_on_wait() {
        let mut host = FakeHost::default();
        let a = host.add("", PaneState::Running);
        let b = host.add("", PaneState::Running);
        let fake = FakeLoop::start(host);
        let waiters: Vec<_> = [a, b]
            .into_iter()
            .map(|id| {
                let bridge = fake.bridge();
                thread::spawn(move || {
                    call_json(
                        &bridge,
                        "wait_pane",
                        json!({"id": id, "until": {"exit": true}, "timeout_ms": 10_000}),
                    )
                })
            })
            .collect();
        thread::sleep(Duration::from_millis(60));
        let started = Instant::now();
        let v = call_json(&fake.bridge(), "list_panes", json!({}));
        assert_eq!(v.as_array().unwrap().len(), 2);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "list took {:?} with two waits pending",
            started.elapsed()
        );
        // Both waits are still parked, and each is answered as soon as its pane exits.
        assert!(waiters.iter().all(|w| !w.is_finished()));
        fake.with(|h| {
            for id in [a, b] {
                h.panes.get_mut(&id).unwrap().state = PaneState::Exited(Some(0));
            }
        });
        for w in waiters {
            assert_eq!(w.join().unwrap()["matched"], true);
        }
    }

    #[test]
    fn loop_gone_is_error() {
        let (tx, rx) = channel::<PaneRequest>();
        drop(rx);
        let err = call(&PaneBridge(tx), "list_panes", &JsonObject::new()).unwrap_err();
        assert!(err.contains("not running"), "{err}");
        // A loop that takes a request and drops it without answering.
        let (tx, rx) = channel::<PaneRequest>();
        let t = thread::spawn(move || drop(rx.recv()));
        let err = call(&PaneBridge(tx), "list_panes", &JsonObject::new()).unwrap_err();
        assert!(err.contains("not running"), "{err}");
        t.join().unwrap();
    }

    #[test]
    fn call_times_out_when_loop_never_serves() {
        // The receiver stays alive but nobody serves it.
        let (tx, _rx) = channel::<PaneRequest>();
        let bridge = PaneBridge(tx);
        let started = Instant::now();
        let err = call_within(
            &bridge,
            "list_panes",
            &JsonObject::new(),
            Duration::from_millis(150),
        )
        .unwrap_err();
        assert_eq!(err, "Orrery did not answer in time");
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(150) && took < Duration::from_secs(2),
            "{took:?}"
        );
        // A wait gets its own timeout plus the grace, not the short reply bound.
        let started = Instant::now();
        let err = call_within(
            &bridge,
            "wait_pane",
            &args(json!({"id": 1, "until": {"exit": true}, "timeout_ms": 1})),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err, "Orrery did not answer in time");
        assert!(started.elapsed() >= WAIT_REPLY_GRACE);
    }

    #[test]
    fn regex_size_is_limited() {
        let err = compile(r"\w{1000}\w{1000}\w{1000}").unwrap_err();
        assert!(err.contains("invalid regex"), "{err}");
        assert!(compile(r"tests? passed: \d+").is_ok());
    }

    #[test]
    fn catalog_marks_send_and_spawn_as_writes() {
        let tools = catalog();
        let names: Vec<&str> = tools.iter().map(|t| t.name).collect();
        assert_eq!(
            names,
            [
                "list_panes",
                "read_pane",
                "send_to_pane",
                "spawn_pane",
                "wait_pane"
            ]
        );
        let writes: Vec<&str> = tools.iter().filter(|t| t.writes).map(|t| t.name).collect();
        assert_eq!(writes, ["send_to_pane", "spawn_pane"]);
        assert!(names.iter().all(|n| is_pane_tool(n)));
        assert!(!is_pane_tool("read_file"));
    }
}
