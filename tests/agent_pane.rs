//! An agent pane against a fake Astromesh runtime: one port answering `GET /v1/agents` (so
//! `Runtime::connect` accepts it) and the agent WebSocket, scripted like the core's `ws.py`.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use orrery::agent_pane::{AgentPane, Line};
use orrery::detect::PaneState;
use orrery::mcp::McpServer;
use orrery::pane::{Pane, PaneEvent};
use orrery::runtime::{AstromeshConfig, Runtime};
use orrery::session::{Launch, PaneKind, Session};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::{Value, json};
use tungstenite::Message;

const TIMEOUT: Duration = Duration::from_secs(10);

/// What the fake runtime saw: the WebSocket request URI, then each message, parsed.
enum Seen {
    Uri(String),
    Message(Value),
}

/// Reads the request head without consuming it, so a WebSocket upgrade can still be accepted.
fn head(stream: &TcpStream) -> String {
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let n = stream.peek(&mut buf).unwrap();
        let text = String::from_utf8_lossy(&buf[..n]).to_string();
        if text.contains("\r\n\r\n") || Instant::now() > deadline {
            return text;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Reads the whole request: its head and a `Content-Length` body.
fn drain_request(stream: &mut TcpStream, head: &str) {
    let Some(end) = head.find("\r\n\r\n") else {
        return;
    };
    let length: usize = head[..end]
        .lines()
        .find_map(|l| {
            let (name, value) = l.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())?
        })
        .unwrap_or(0);
    let mut request = vec![0u8; end + 4 + length];
    let _ = stream.read_exact(&mut request);
}

fn serve(listener: TcpListener, seen: Sender<Seen>) {
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        let head = head(&stream);
        if !head.to_lowercase().contains("upgrade: websocket") {
            // Every plain request (probe, register, deploy) succeeds.
            drain_request(&mut stream, &head);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]",
            );
            continue;
        }
        // `GET <uri> HTTP/1.1`
        let uri = head.split_whitespace().nth(1).unwrap_or_default();
        let _ = seen.send(Seen::Uri(uri.to_string()));
        let seen = seen.clone();
        thread::spawn(move || chat(stream, &seen));
    }
}

/// The scripted agent: asks to confirm a write, then answers once confirmed.
fn chat(stream: TcpStream, seen: &Sender<Seen>) {
    let mut ws = tungstenite::accept(stream).unwrap();
    let scripts = [
        vec![
            json!({"type": "status", "status": "processing", "agent": "orrery-coder"}),
            json!({"type": "token", "content": "Ho"}),
            json!({"type": "token", "content": "la"}),
            json!({"type": "done", "answer": "Hola", "session_id": "s", "usage": null,
                   "propuestas": [], "blocked": false, "guardrail": null,
                   "pendiente": {"tool": "write_file", "argumentos": {"path": "a.txt"}}}),
        ],
        vec![
            json!({"type": "status", "status": "processing", "agent": "orrery-coder"}),
            json!({"type": "tool_call", "id": "c1", "name": "write_file",
                   "arguments": {"path": "a.txt"}}),
            json!({"type": "tool_result", "id": "c1", "ok": true}),
            json!({"type": "done", "answer": "written", "session_id": "s", "usage": null,
                   "propuestas": [], "blocked": false, "guardrail": null, "pendiente": null}),
        ],
    ];
    for script in scripts {
        let text = match ws.read() {
            Ok(Message::Text(t)) => t.to_string(),
            other => panic!("expected a text message, got {other:?}"),
        };
        let _ = seen.send(Seen::Message(serde_json::from_str(&text).unwrap()));
        for event in script {
            ws.send(Message::text(event.to_string())).unwrap();
        }
    }
    // Until the pane goes away.
    while ws.read().is_ok() {}
}

fn type_line(pane: &mut AgentPane, text: &str) {
    for c in text.chars() {
        pane.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    pane.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
}

/// Takes the pane's events until `done` holds.
fn until(pane: &mut AgentPane, events: &Receiver<PaneEvent>, done: impl Fn(&AgentPane) -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !done(pane) {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            !left.is_zero(),
            "timed out; pane shows:\n{}",
            pane.screen_text()
        );
        let _ = events.recv_timeout(left.min(Duration::from_millis(100)));
        pane.poll();
    }
}

fn message(seen: &Receiver<Seen>) -> Value {
    match seen.recv_timeout(TIMEOUT).unwrap() {
        Seen::Message(v) => v,
        Seen::Uri(u) => panic!("expected a message, got the uri {u}"),
    }
}

#[test]
fn agent_pane_against_fake_ws() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (seen_tx, seen) = mpsc::channel();
    thread::spawn(move || serve(listener, seen_tx));

    let project = tempfile::tempdir().unwrap();
    let cfg = AstromeshConfig {
        url: Some(base),
        ..AstromeshConfig::default()
    };
    let runtime = Runtime::connect(&cfg, project.path()).unwrap();
    let mcp = McpServer::start(project.path().to_path_buf(), None).unwrap();
    let (events_tx, events) = mpsc::channel();
    let mut pane = AgentPane::open(
        3,
        "orrery-coder",
        &runtime,
        &mcp,
        "orrery-3-1700000000".into(),
        events_tx,
    )
    .unwrap();

    match seen.recv_timeout(TIMEOUT).unwrap() {
        Seen::Uri(uri) => assert_eq!(
            uri,
            "/v1/ws/agent/orrery-coder?session_id=orrery-3-1700000000"
        ),
        Seen::Message(m) => panic!("expected the handshake first, got {m}"),
    }

    type_line(&mut pane, "hola");
    let first = message(&seen);
    assert_eq!(first["query"], "hola");
    assert_eq!(first["origen"], "humano");
    assert_eq!(first["connections"], runtime.connections(&mcp));
    assert_eq!(
        first["connections"]["orrery"]["credential"],
        mcp.token.as_str()
    );

    until(&mut pane, &events, |p| p.transcript().pending.is_some());
    assert_eq!(pane.state(), PaneState::NeedsYou);
    assert_eq!(pane.transcript().lines[1], Line::Assistant("Hola".into()));
    assert!(
        pane.screen_text()
            .ends_with(r#"confirm write_file({"path":"a.txt"})?  y / n"#),
        "{}",
        pane.screen_text()
    );

    // What a draw does: a lone `y` confirms only a call the pane showed whole.
    assert!(pane.lay_out_pending(80, 24).unwrap().fits);
    pane.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    let second = message(&seen);
    assert_eq!(
        (second["query"].as_str(), second["origen"].as_str()),
        (Some("si"), Some("humano"))
    );
    assert_eq!(pane.state(), PaneState::Running);

    until(&mut pane, &events, |p| !p.transcript().busy);
    assert_eq!(pane.state(), PaneState::NeedsYou);
    assert_eq!(pane.transcript().pending, None);
    assert_eq!(
        pane.transcript().lines.last(),
        Some(&Line::Assistant("written".into()))
    );
    assert!(
        !pane.screen_text().contains(&mcp.token),
        "the token never shows"
    );
}

/// The session id of a coder handshake, checked to be `orrery-2-<secs>-<8 hex>`.
fn session_of(uri: &str) -> String {
    let id = uri
        .strip_prefix("/v1/ws/agent/orrery-coder?session_id=orrery-2-")
        .unwrap_or_else(|| panic!("unexpected handshake {uri}"));
    let (secs, suffix) = id.split_once('-').unwrap();
    assert!(secs.parse::<u64>().is_ok(), "{uri}");
    assert!(
        suffix.len() == 8 && suffix.chars().all(|c| c.is_ascii_hexdigit()),
        "{uri}"
    );
    id.to_string()
}

/// Waits for `pred` on the screen of the `orrery` binary running in `pane`.
fn wait_screen(pane: &Pane, what: &str, pred: impl Fn(&str) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if pred(&pane.screen_text()) {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!(
        "timed out waiting for {what}; screen was:\n{}",
        pane.screen_text()
    );
}

fn keys(pane: &mut Pane, keys: &[&str]) {
    for k in keys {
        pane.write(k.as_bytes()).unwrap();
        thread::sleep(Duration::from_millis(200));
    }
}

/// The real binary: `n 4 1` opens a coder pane, which starts the link lazily (MCP server, the
/// fake runtime at `[astromesh] url`, registration), chats, confirms with `y`, and is saved.
#[test]
fn e2e_agent_pane_chats_and_confirms_through_orrery() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (seen_tx, seen) = mpsc::channel();
    thread::spawn(move || serve(listener, seen_tx));

    let project = tempfile::tempdir().unwrap();
    let mut s = Session::default_for(project.path());
    s.leader = "ctrl+g".into();
    s.astromesh.url = Some(base);
    s.save(project.path()).unwrap();
    let shell = s.tabs[0].panes[0].clone();
    let launch = Launch {
        program: env!("CARGO_BIN_EXE_orrery").into(),
        args: vec!["-C".into(), project.path().display().to_string()],
        cwd: project.path().to_path_buf(),
    };
    let (tx, exits) = mpsc::channel();
    let mut pane = Pane::spawn(1, shell.clone(), &launch, 30, 120, tx).unwrap();
    wait_screen(&pane, "the status bar", |s| s.contains("quit"));

    keys(&mut pane, &["\x07", "n", "4", "1"]);
    wait_screen(&pane, "the coder pane", |s| s.contains("orrery-coder"));
    let first_session = match seen.recv_timeout(Duration::from_secs(20)).unwrap() {
        Seen::Uri(uri) => session_of(&uri),
        Seen::Message(m) => panic!("expected the handshake first, got {m}"),
    };
    keys(&mut pane, &["h", "o", "l", "a", "\r"]);
    let first = message(&seen);
    assert_eq!(
        (first["query"].as_str(), first["origen"].as_str()),
        (Some("hola"), Some("humano"))
    );
    let token = first["connections"]["orrery"]["credential"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(token.len(), 64);
    wait_screen(&pane, "the confirmation bar", |s| {
        s.contains("confirm write_file?  y / n") && s.contains(r#"  "path": a.txt"#)
    });

    keys(&mut pane, &["y"]);
    assert_eq!(message(&seen)["query"], "si");
    wait_screen(&pane, "the answer", |s| s.contains("written"));
    assert!(!pane.screen_text().contains(&token));

    keys(&mut pane, &["\x07", "q"]);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match exits.recv_timeout(left) {
            Ok(PaneEvent::Exited(_, code)) => {
                assert_eq!(code, Some(0));
                break;
            }
            Ok(PaneEvent::Output(_)) => {}
            Err(_) => panic!("orrery did not exit; screen was:\n{}", pane.screen_text()),
        }
    }
    let (saved, warning) = Session::load(project.path());
    assert_eq!(warning, None);
    assert_eq!(saved.tabs[0].panes.len(), 2);
    assert_eq!(saved.tabs[0].panes[1].kind, PaneKind::Agent);
    assert_eq!(
        saved.tabs[0].panes[1].agent.as_deref(),
        Some("orrery-coder")
    );
    let text = std::fs::read_to_string(project.path().join(".orrery/session.toml")).unwrap();
    assert!(!text.contains(&token), "the token is never saved");

    // Restoring the session reopens the chat, which starts the link again on its own.
    let (tx, _exits) = mpsc::channel();
    let pane = Pane::spawn(1, shell, &launch, 30, 120, tx).unwrap();
    match seen.recv_timeout(Duration::from_secs(20)).unwrap() {
        Seen::Uri(uri) => assert_ne!(session_of(&uri), first_session, "a new session"),
        Seen::Message(m) => panic!("expected a new handshake, got {m}"),
    }
    wait_screen(&pane, "the restored coder pane", |s| {
        s.contains("orrery-coder")
    });
}
