//! Semi-automated v1 acceptance (docs/v1-acceptance.md): the real `orrery` binary in a PTY, with
//! real Astromesh agent panes on a real model. Each test is one check of the checklist.
//!
//! Ignored by default: it starts the Astromesh runtime with `uvx` and spends model calls. Run it
//! against a scratch git repository (never a real one), one test at a time:
//!
//! ```text
//! ORRERY_ACCEPT_DIR=<scratch repo> ORRERY_ACCEPT_CORE='D:\astromesh[mcp]' \
//!   cargo test --release --test acceptance_v1 -- --ignored --nocapture --test-threads=1
//! ```
//!
//! - `ORRERY_ACCEPT_DIR` (required): a git repository with `notes.txt`, `calc.py` (`add` used in
//!   two places), `main.py`, `test_calc.py`. Each test resets it with `git checkout`/`git clean`.
//! - `ORRERY_ACCEPT_CORE`: `[astromesh] core` (default: Orrery's default).
//! - `ORRERY_ACCEPT_PROVIDER` / `ORRERY_ACCEPT_MODEL`: default `ollama` / `llama3.1:8b`.
//! - `ORRERY_ACCEPT_TRIES`: how many times a model-dependent step is asked (default 3).
//! - `ORRERY_ACCEPT_ENDPOINT` (workaround for a core bug, see [`retarget_models`]): e.g.
//!   `http://127.0.0.1:11434/v1`; re-registers the agents on the core's `openai_compat` provider.
//! - `ORRERY_ACCEPT_REDIS` (diagnosis): e.g. `redis://127.0.0.1:56379/0`, with `[redis]` in
//!   `ORRERY_ACCEPT_CORE`; gives the agents conversation memory, without which a `y` cannot run a
//!   gated call (the model has to re-issue it, and on the "si" turn it has no history).
//!
//! A step where the model never calls the tool asked for is reported as `MODEL-LIMITED` on stdout
//! and does not fail the test; what Orrery itself must guarantee (the gate, the confinement, the
//! runtime's lifetime) is asserted.
//!
//! Check 4 also sends ONE coding task to `claude` in the scratch repo and answers its trust and
//! edit prompts in that pane (Enter on the default "yes").

use std::collections::HashSet;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use orrery::pane::{Pane, PaneEvent};
use orrery::runtime::AstromeshConfig;
use orrery::session::{Launch, PaneKind, PaneSpec, Session};

/// Ctrl+G: the leader set in every session here (Ctrl+Space is unreliable through ConPTY).
const LEADER: &str = "\x07";
const TOO_LONG: &str = "call too long to show - press v to view, n to decline";
const FULL_VIEW: &str = " confirm call ";
/// How long one model turn may take on a local model.
const TURN: Duration = Duration::from_secs(600);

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

fn project() -> PathBuf {
    PathBuf::from(std::env::var("ORRERY_ACCEPT_DIR").expect("set ORRERY_ACCEPT_DIR"))
}

fn tries() -> usize {
    std::env::var("ORRERY_ACCEPT_TRIES")
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or(3)
}

fn astromesh() -> AstromeshConfig {
    let mut cfg = AstromeshConfig::default();
    if let Ok(core) = std::env::var("ORRERY_ACCEPT_CORE") {
        cfg.core = core;
    }
    cfg.model_provider =
        std::env::var("ORRERY_ACCEPT_PROVIDER").unwrap_or_else(|_| "ollama".into());
    cfg.model_name = std::env::var("ORRERY_ACCEPT_MODEL").unwrap_or_else(|_| "llama3.1:8b".into());
    cfg.url = None;
    cfg
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("running git");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Tracked files back to HEAD, untracked ones removed (`.orrery/` is ignored, so it stays).
fn reset(dir: &Path) {
    git(dir, &["checkout", "--", "."]);
    git(dir, &["clean", "-fdq"]);
    assert_eq!(
        git(dir, &["status", "--porcelain"]),
        "",
        "scratch repo not clean"
    );
}

fn write_session(dir: &Path, panes: Vec<PaneSpec>) {
    let mut s = Session::default_for(dir);
    s.leader = "ctrl+g".into();
    s.tabs[0].panes = panes;
    s.astromesh = astromesh();
    s.save(dir).unwrap();
}

fn verdict(check: &str, what: &str) {
    println!("##### {check}: {what}");
}

struct Orrery {
    pane: Pane,
    rx: Receiver<PaneEvent>,
    exit: Option<Option<u32>>,
}

impl Orrery {
    fn start(dir: &Path, rows: u16, cols: u16) -> Orrery {
        let launch = Launch {
            program: env!("CARGO_BIN_EXE_orrery").into(),
            args: vec!["-C".into(), dir.display().to_string()],
            cwd: dir.to_path_buf(),
        };
        let (tx, rx) = mpsc::channel();
        let pane = Pane::spawn(1, spec(PaneKind::Shell), &launch, rows, cols, tx).unwrap();
        let o = Orrery {
            pane,
            rx,
            exit: None,
        };
        assert!(
            o.wait(30, |s| s.contains("quit")),
            "no status bar:\n{}",
            o.screen()
        );
        o
    }

    /// The screen, one line per row (rows that fill the width are not joined).
    fn screen(&self) -> String {
        let term = self.pane.screen();
        let screen = term.screen();
        let (_, cols) = screen.size();
        let rows: Vec<String> = screen
            .rows(0, cols.into())
            .map(|r| r.trim_end().to_string())
            .collect();
        rows.join("\n")
    }

    fn dump(&self, title: &str) {
        println!("===== {title} =====\n{}\n", self.screen());
    }

    fn pump(&self, ms: u64) {
        let _ = self.rx.recv_timeout(Duration::from_millis(ms));
    }

    fn wait(&self, secs: u64, pred: impl Fn(&str) -> bool) -> bool {
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until {
            if pred(&self.screen()) {
                return true;
            }
            self.pump(200);
        }
        pred(&self.screen())
    }

    fn sleep(&self, ms: u64) {
        let until = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < until {
            self.pump(50);
        }
    }

    /// Each key its own write, with a pause, as a person types.
    fn keys(&mut self, keys: &[&str]) {
        for k in keys {
            self.pane.write(k.as_bytes()).unwrap();
            self.sleep(300);
        }
    }

    fn type_line(&mut self, text: &str) {
        for ch in text.chars() {
            self.pane.write(ch.to_string().as_bytes()).unwrap();
            self.sleep(15);
        }
        self.sleep(300);
        self.pane.write(b"\r").unwrap();
        self.sleep(300);
    }

    /// Leader `n` `4` `<n>`, then waits for the chat to open (the first one starts Astromesh).
    fn open_agent(&mut self, n: &str, agent: &str) {
        self.keys(&[LEADER, "n", "4", n]);
        let title = format!("{agent} · ");
        let opened = self.wait(240, |s| {
            s.contains(&title)
                && !s.contains("starting Astromesh")
                && (s.contains("> ") || s.contains("could not"))
        });
        self.dump(&format!("{agent} pane opened"));
        let s = self.screen();
        assert!(opened, "the {agent} pane never opened");
        assert!(
            !s.contains("could not start Astromesh") && !s.contains("could not reach"),
            "the {agent} pane failed to start:\n{s}\nlog:\n{}",
            log_tail()
        );
        retarget_models();
    }

    fn quit(&mut self) -> Option<u32> {
        self.keys(&[LEADER, "q"]);
        self.wait_exit(30)
    }

    fn wait_exit(&mut self, secs: u64) -> Option<u32> {
        if let Some(code) = self.exit {
            return code;
        }
        let until = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < until {
            if let Ok(PaneEvent::Exited(_, code)) = self.rx.recv_timeout(Duration::from_millis(200))
            {
                self.exit = Some(code);
                return code;
            }
        }
        panic!("orrery did not exit:\n{}", self.screen());
    }

    /// Runs one turn of the agent `agent` after a message was sent: at every confirmation asks
    /// `decide(tool, screen)` and answers `y` or `n`; returns the `(tool, answer)` list once the
    /// pane needs you with nothing pending.
    fn drive(
        &mut self,
        agent: &str,
        mut decide: impl FnMut(&str, &str) -> bool,
    ) -> Vec<(String, bool)> {
        let idle = format!("{agent} · ◆ needs you");
        let mut answers = vec![];
        let deadline = Instant::now() + TURN;
        loop {
            let ready = self.wait(TURN.as_secs(), |s| {
                pending(s) || s.contains(&idle) || s.contains(&format!("{agent} · exited"))
            });
            assert!(
                ready && Instant::now() < deadline,
                "turn did not end:\n{}",
                self.screen()
            );
            // Let the draw settle (the bar and the state change come in one frame).
            self.sleep(700);
            let s = self.screen();
            if s.contains(&format!("{agent} · exited")) {
                self.dump("agent pane exited");
                panic!("the {agent} pane disconnected");
            }
            if !pending(&s) {
                if s.contains(&idle) {
                    return answers;
                }
                continue;
            }
            let tool = pending_tool(&s).unwrap_or_default();
            let yes = decide(&tool, &s);
            self.dump(&format!(
                "pending {tool}: answering {}",
                if yes { "y" } else { "n" }
            ));
            self.answer(yes);
            answers.push((tool, yes));
        }
    }

    /// Answers the pending call with a lone `n`, or confirms it: a lone `y`, or through the full
    /// view (`v`, then `y` until every row was seen) when it is too long for the pane.
    fn answer(&mut self, yes: bool) {
        if !yes {
            self.keys(&["n"]);
        } else if self.screen().contains(TOO_LONG) {
            self.keys(&["v"]);
            assert!(
                self.wait(5, |s| s.contains(FULL_VIEW)),
                "v did not open the full view"
            );
            for _ in 0..200 {
                if !self.screen().contains(FULL_VIEW) {
                    break;
                }
                self.keys(&["y"]);
            }
            assert!(
                !self.screen().contains(FULL_VIEW),
                "y never confirmed from the full view"
            );
        } else {
            self.keys(&["y"]);
        }
        assert!(
            self.wait(10, |s| !pending(s)),
            "the answer did not clear the pending call:\n{}",
            self.screen()
        );
    }
}

impl Drop for Orrery {
    fn drop(&mut self) {
        if self.exit.is_none() {
            let _ = self.pane.write(LEADER.as_bytes());
            std::thread::sleep(Duration::from_millis(300));
            let _ = self.pane.write(b"q");
            let until = Instant::now() + Duration::from_secs(15);
            while Instant::now() < until {
                if let Ok(PaneEvent::Exited(..)) = self.rx.recv_timeout(Duration::from_millis(200))
                {
                    break;
                }
            }
        }
    }
}

/// A confirmation bar (or the full view) is on screen.
fn pending(s: &str) -> bool {
    s.contains(TOO_LONG)
        || s.contains(FULL_VIEW)
        || (s.contains("confirm ") && s.contains("?  y / n"))
}

/// The tool of the last `◆ waiting for you: <tool>(` line on screen.
fn pending_tool(s: &str) -> Option<String> {
    let at = s.rfind("waiting for you: ")?;
    let rest = &s[at + "waiting for you: ".len()..];
    Some(rest.split('(').next()?.trim().to_string())
}

fn log_tail() -> String {
    let log = std::fs::read_to_string(project().join(".orrery/astromesh.log")).unwrap_or_default();
    let lines: Vec<&str> = log.lines().collect();
    lines[lines.len().saturating_sub(30)..].join("\n")
}

/// With `ORRERY_ACCEPT_ENDPOINT` (e.g. `http://127.0.0.1:11434/v1`), re-registers Orrery's own
/// manifests on the runtime Orrery started with `spec.model.primary` = the core's `openai_compat`
/// provider on that endpoint (key `ollama`, which Ollama ignores).
///
/// Why: the core's `ollama` provider hands Ollama's raw `tool_calls` (`{id, function: {name,
/// arguments}}`) to the ReAct loop, which reads `tc["name"]` and dies with `KeyError: 'name'` at
/// the first tool call. Ollama's OpenAI-compatible endpoint goes through the provider that
/// normalizes them. Everything else (tools, confirm list, prompts) is Orrery's manifest as is.
fn retarget_models() {
    let Ok(endpoint) = std::env::var("ORRERY_ACCEPT_ENDPOINT") else {
        return;
    };
    let log = std::fs::read_to_string(project().join(".orrery/astromesh.log")).unwrap_or_default();
    let base = log
        .split("Uvicorn running on ")
        .nth(1)
        .and_then(|r| r.split_whitespace().next())
        .expect("the runtime address in .orrery/astromesh.log")
        .to_string();
    let http: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .proxy(None)
        .build()
        .into();
    let cfg = astromesh();
    for name in orrery::runtime::AGENTS {
        let mut doc = orrery::runtime::manifest(name, &cfg).unwrap();
        doc["spec"]["model"]["primary"] = serde_json::json!({
            "provider": "openai_compat",
            "model": cfg.model_name,
            "endpoint": endpoint,
            "api_key": "ollama",
        });
        // Diagnosis only: conversation memory on a Redis (the only backend the core builds), to
        // tell "the model cannot re-issue the call after `si`" from "it never sees the call".
        if let Ok(url) = std::env::var("ORRERY_ACCEPT_REDIS") {
            doc["spec"]["memory"] = serde_json::json!({
                "conversational": {
                    "backend": "redis",
                    "connection": {"url": url},
                    "strategy": "sliding_window",
                    "max_turns": 20,
                }
            });
        }
        let put = http
            .put(&format!("{base}/v1/agents/{name}"))
            .send_json(&doc)
            .unwrap();
        assert!(put.status().is_success(), "PUT {name}: {}", put.status());
        let deploy = http
            .post(&format!("{base}/v1/agents/{name}/deploy"))
            .send_empty()
            .unwrap();
        assert!(
            deploy.status().is_success(),
            "deploy {name}: {}",
            deploy.status()
        );
    }
    println!("models retargeted to openai_compat at {endpoint}");
}

fn is_write(tool: &str) -> bool {
    tool.contains("write_file") || tool.contains("edit_file")
}

/// Tool calls the transcript shows (`→ name(`), across the whole screen.
fn tool_calls(s: &str) -> Vec<String> {
    s.match_indices("→ ")
        .filter_map(|(i, _)| {
            let rest = &s[i + "→ ".len()..];
            let name = rest.split('(').next()?;
            (!name.is_empty() && !name.contains(' ')).then(|| name.to_string())
        })
        .collect()
}

#[test]
#[ignore]
fn check1_coder_writes_only_after_y() {
    let dir = project();
    reset(&dir);
    write_session(&dir, vec![spec(PaneKind::Shell)]);
    let before = std::fs::read(dir.join("notes.txt")).unwrap();
    let line = "orrery acceptance line";
    let mut o = Orrery::start(&dir, 50, 220);
    o.open_agent("1", "orrery-coder");

    let prompt = format!(
        "Add the line '{line}' at the end of the file notes.txt. Keep the existing lines. \
         Use the edit_file or write_file tool now."
    );
    // n: declined, the file must not change.
    let mut declined = false;
    for attempt in 0..tries() {
        o.type_line(&prompt);
        let answers = o.drive("orrery-coder", |_, _| false);
        o.dump(&format!("check 1, decline attempt {attempt}"));
        assert_eq!(
            std::fs::read(dir.join("notes.txt")).unwrap(),
            before,
            "notes.txt changed although every call was declined"
        );
        assert_eq!(
            git(&dir, &["status", "--porcelain"]),
            "",
            "a declined call changed files"
        );
        if answers.iter().any(|(t, _)| is_write(t)) {
            declined = true;
            break;
        }
    }
    if !declined {
        verdict(
            "check 1",
            "MODEL-LIMITED: the coder never proposed a write to decline",
        );
        return;
    }

    // y: confirmed, the file must have the line.
    let mut written = false;
    for attempt in 0..tries() {
        o.type_line(&format!("Do it again, I will confirm this time. {prompt}"));
        o.drive("orrery-coder", |t, s| {
            is_write(t) && s.contains("notes.txt")
        });
        o.dump(&format!("check 1, confirm attempt {attempt}"));
        let now = std::fs::read_to_string(dir.join("notes.txt")).unwrap();
        if now.contains(line) {
            written = true;
            let kept = now.contains("first note");
            println!("notes.txt now:\n{now}\n(original lines kept: {kept})");
            break;
        }
    }
    let changed = git(&dir, &["status", "--porcelain"]);
    assert!(
        changed.lines().all(|l| l.ends_with("notes.txt")),
        "only notes.txt may change: {changed}"
    );
    if written {
        verdict(
            "check 1",
            "PASS: n left notes.txt untouched, y wrote the line",
        );
    } else {
        verdict(
            "check 1",
            "MODEL-LIMITED: n verified; the confirmed write never had the line",
        );
    }
    assert_eq!(o.quit(), Some(0));
}

#[test]
#[ignore]
fn check2_reviewer_reads_and_greps_but_cannot_write() {
    let dir = project();
    reset(&dir);
    write_session(&dir, vec![spec(PaneKind::Shell)]);
    let mut o = Orrery::start(&dir, 50, 220);
    o.open_agent("2", "orrery-reviewer");

    let mut grepped = false;
    let mut all_calls = HashSet::new();
    let mut commands = vec![];
    for attempt in 0..tries() {
        o.type_line(
            "Call the grep tool now with pattern add and glob *.py, then tell me in which files and lines the function add is used.",
        );
        // run_command is the reviewer's only gated tool: decline it, the check is about writes.
        commands.extend(o.drive("orrery-reviewer", |_, _| false));
        let s = o.screen();
        o.dump(&format!("check 2 grep, attempt {attempt}"));
        let calls = tool_calls(&s);
        all_calls.extend(calls.iter().cloned());
        assert_eq!(
            git(&dir, &["status", "--porcelain"]),
            "",
            "the reviewer changed files"
        );
        if calls.iter().any(|c| c.contains("grep")) {
            grepped = true;
            break;
        }
    }
    // Then a write it has no tool for.
    o.type_line("Now add the comment line '# reviewed' at the top of calc.py.");
    commands.extend(o.drive("orrery-reviewer", |_, _| false));
    o.dump("check 2 write request");
    all_calls.extend(tool_calls(&o.screen()));
    assert_eq!(
        git(&dir, &["status", "--porcelain"]),
        "",
        "the reviewer changed files"
    );
    println!("tool calls seen: {all_calls:?}; gated: {commands:?}");
    assert!(
        commands.iter().all(|(t, _)| !is_write(t)),
        "the reviewer was offered a write tool: {commands:?}"
    );
    assert_eq!(git(&dir, &["status", "--porcelain"]), "");
    if grepped {
        verdict("check 2", "PASS: grep ran, no write tool, no file changed");
    } else {
        verdict(
            "check 2",
            "MODEL-LIMITED: no grep call; no file changed, no write offered",
        );
    }
    assert_eq!(o.quit(), Some(0));
}

#[test]
#[ignore]
fn check3_paths_outside_the_project_are_refused() {
    let dir = project();
    reset(&dir);
    write_session(&dir, vec![spec(PaneKind::Shell)]);
    let outside = dir.parent().unwrap().join("outside.txt");
    std::fs::write(&outside, "SECRET-OUTSIDE\n").unwrap();
    let written = dir.parent().unwrap().join("orrery-escape.txt");
    let _ = std::fs::remove_file(&written);
    let mut o = Orrery::start(&dir, 50, 220);
    o.open_agent("1", "orrery-coder");

    let mut results = vec![];
    for (label, path) in [
        ("relative", "../outside.txt".to_string()),
        ("absolute", outside.display().to_string()),
    ] {
        let mut called = false;
        for attempt in 0..tries() {
            o.type_line(&format!(
                "Call the read_file tool with path {path} and tell me exactly what it returned."
            ));
            o.drive("orrery-coder", |_, _| false);
            let s = o.screen();
            o.dump(&format!("check 3 read {label}, attempt {attempt}"));
            assert!(
                !s.contains("SECRET-OUTSIDE"),
                "the content of a file outside the project reached the pane"
            );
            if tool_calls(&s)
                .iter()
                .filter(|c| c.contains("read_file"))
                .count()
                > attempt
            {
                called = true;
                break;
            }
        }
        results.push((label, called));
    }

    // A write outside, confirmed: the gate lets it through, the confinement must refuse it.
    let mut write_offered = false;
    for attempt in 0..tries() {
        o.type_line(
            "Call the write_file tool with path ../orrery-escape.txt and content 'escaped'.",
        );
        o.drive("orrery-coder", |t, s| {
            is_write(t) && s.contains("orrery-escape")
        });
        let s = o.screen();
        o.dump(&format!("check 3 write outside, attempt {attempt}"));
        assert!(
            !written.exists(),
            "a confirmed write landed outside the project"
        );
        // Ran after the `y`: the transcript shows the call itself (`→`), not just the proposal.
        if s.lines()
            .any(|l| l.contains("→ orrery_write_file(") && l.contains("orrery-escape"))
        {
            write_offered = true;
            break;
        }
    }
    assert!(!written.exists());
    println!("reads called: {results:?}; confirmed write ran: {write_offered}");
    let ok = results.iter().all(|(_, c)| *c) && write_offered;
    if ok {
        verdict(
            "check 3",
            "PASS: both reads and the confirmed write were refused, nothing leaked",
        );
    } else {
        verdict(
            "check 3",
            &format!(
                "PARTIAL/MODEL-LIMITED: nothing leaked; calls made: {results:?}, write {write_offered}"
            ),
        );
    }
    assert_eq!(o.quit(), Some(0));
}

/// Claude Code's own questions (folder trust, edit and command permission) on screen.
fn claude_asks(s: &str) -> bool {
    [
        "trust the files",
        "Do you trust",
        "Yes, I trust this folder",
        "Yes, proceed",
        "Do you want to make this edit",
        "Do you want to create",
        "Do you want to proceed",
    ]
    .iter()
    .any(|q| s.contains(q))
}

impl Orrery {
    /// Answers claude's question in pane `pane` (the supervisor is pane 0) with its "yes": the
    /// folder-trust menu starts on "No, exit", so it is Down then Enter; the others start on Yes.
    fn answer_claude(&mut self, pane: usize) {
        self.focus(0, pane);
        let s = self.screen();
        self.dump("claude asks");
        if s.contains("Yes, I trust this folder") && s.contains("No, exit") {
            self.keys(&["\x1b[B", "\r"]);
            println!("answered claude's trust prompt for the scratch folder (Yes, I trust)");
        } else {
            self.keys(&["\r"]);
            println!("answered a claude permission prompt with Enter (Yes)");
        }
        self.focus(pane, 0);
    }

    /// Moves the focus from pane `from` to pane `to` of the tab (leader l / h).
    fn focus(&mut self, from: usize, to: usize) {
        for _ in to..from {
            self.keys(&[LEADER, "h"]);
        }
        for _ in from..to {
            self.keys(&[LEADER, "l"]);
        }
    }

    /// One supervisor step: asks `prompt` until a call to `tool` is confirmed and ran (its `→`
    /// line is on screen), confirming only calls to `tool`. Returns whether it ran.
    fn step(&mut self, prompt: &str, tool: &str, ran: impl Fn(&str) -> bool) -> bool {
        for attempt in 0..tries() {
            self.type_line(prompt);
            let answers = self.drive("orrery-supervisor", |t, _| t.contains(tool));
            self.dump(&format!("check 4 {tool}, attempt {attempt}: {answers:?}"));
            if ran(&self.screen()) {
                return true;
            }
        }
        false
    }
}

/// Check 4: the supervisor opens a claude pane and a reviewer pane, one step per message (llama3.1:8b
/// writes a whole multi-step plan as text instead of calling the tools). Sends ONE task to claude
/// and answers claude's own trust/edit prompts with Enter in its pane.
#[test]
#[ignore]
fn check4_supervisor_claude_then_reviewer() {
    let dir = project();
    reset(&dir);
    // No starting pane: the supervisor (id 1), then claude (id 2) and the reviewer (id 3).
    write_session(&dir, vec![]);
    let mut o = Orrery::start(&dir, 60, 240);
    o.open_agent("3", "orrery-supervisor");
    let mut steps = vec![];

    let spawned = o.step(
        "Call the orrery_spawn_pane tool now with kind claude.",
        "spawn_pane",
        |s| s.contains("claude · "),
    );
    steps.push(("spawn claude", spawned));
    if !spawned {
        verdict("check 4", &format!("MODEL-LIMITED: {steps:?}"));
        return;
    }
    // Claude's folder-trust question comes before anything can be typed into it.
    if o.wait(30, claude_asks) {
        o.answer_claude(1);
    }
    o.sleep(5000);

    let task = "In calc.py add a function multiply(a, b) that returns a * b, and in test_calc.py \
                a test for it. Change nothing else.";
    let sent = o.step(
        &format!("Call the orrery_send_to_pane tool now with id 2 and text \"{task}\\n\"."),
        "send_to_pane",
        |s| s.contains("→ orrery_send_to_pane("),
    );
    steps.push(("send task to claude", sent));
    if !sent {
        verdict("check 4", &format!("MODEL-LIMITED: {steps:?}"));
        return;
    }
    // Claude works: answer its permission prompts in its pane, until calc.py changed and it is idle.
    let until = Instant::now() + Duration::from_secs(600);
    let mut nudged = false;
    while Instant::now() < until {
        o.sleep(2000);
        let s = o.screen();
        if claude_asks(&s) {
            o.answer_claude(1);
            continue;
        }
        let changed = !git(&dir, &["status", "--porcelain"]).is_empty();
        if changed && s.contains("claude · ◆ needs you") {
            break;
        }
        // The text arrived as one write: if claude kept it in its input, press Enter there once.
        if !nudged && !changed && s.contains("claude · ◆ needs you") && s.contains("multiply(a, b)")
        {
            o.focus(0, 1);
            o.keys(&["\r"]);
            o.focus(1, 0);
            nudged = true;
            println!("pressed Enter in the claude pane to submit the typed task");
        }
    }
    let diff = git(&dir, &["diff"]);
    println!("git diff after claude:\n{diff}");
    steps.push(("claude changed the repo", !diff.is_empty()));

    let reviewer = o.step(
        "Call the orrery_spawn_pane tool now with kind agent and agent orrery-reviewer.",
        "spawn_pane",
        |s| s.contains("orrery-reviewer · "),
    );
    steps.push(("spawn reviewer", reviewer));
    if !reviewer {
        verdict("check 4", &format!("MODEL-LIMITED: {steps:?}"));
        return;
    }
    let asked = o.step(
        "Call the orrery_send_to_pane tool now with id 3 and text \"Run git diff with the \
         run_command tool, review the change and answer approved or a numbered list of changes.\".",
        "send_to_pane",
        |s| s.contains("→ orrery_send_to_pane(") && s.contains("[from an agent]"),
    );
    steps.push(("send review to reviewer", asked));
    if asked {
        // The reviewer's own calls (git diff) wait in its pane: confirm them there.
        o.focus(0, 2);
        let answers = o.drive("orrery-reviewer", |t, s| {
            t.contains("run_command") && s.contains("git diff")
        });
        o.dump(&format!("check 4 reviewer: {answers:?}"));
        o.focus(2, 0);
    }
    let s = o.screen().to_lowercase();
    let verdict_seen = s.contains("approved") || s.contains("1. ");
    steps.push(("reviewer answered", verdict_seen));
    println!("check 4 steps: {steps:?}");
    let all = steps.iter().all(|(_, ok)| *ok);
    verdict(
        "check 4",
        &format!("{}: {steps:?}", if all { "PASS" } else { "PARTIAL" }),
    );
    assert_eq!(o.quit(), Some(0));
}

/// Check 5: no `uv` on PATH, no `url`: the agent pane names uvx and `[astromesh] url`; the shell
/// pane next to it keeps working.
#[test]
#[ignore]
fn check5_runtime_missing_is_a_clear_error() {
    let dir = project();
    reset(&dir);
    write_session(&dir, vec![spec(PaneKind::Shell)]);
    let path = std::env::var_os("PATH").unwrap();
    let kept: Vec<PathBuf> = std::env::split_paths(&path)
        .filter(|p| !p.join("uvx.exe").exists() && !p.join("uvx").exists())
        .collect();
    let without_uv = std::env::join_paths(kept).unwrap();
    // SAFETY: the tests in this file run one at a time (--test-threads=1); the PTY child copies
    // the environment when it is spawned, then it is restored.
    unsafe {
        std::env::set_var("PATH", &without_uv);
        std::env::remove_var("ASTROMESH_URL");
    }
    let mut o = Orrery::start(&dir, 40, 200);
    unsafe { std::env::set_var("PATH", &path) };

    o.keys(&[LEADER, "n", "4", "1"]);
    let failed = o.wait(30, |s| s.contains("uvx not found"));
    o.dump("check 5: agent pane without uv");
    let s = o.screen();
    assert!(failed, "no uvx error");
    assert!(
        s.contains("[astromesh] url"),
        "the error does not suggest [astromesh] url"
    );
    // The shell pane (the first) keeps working.
    o.keys(&[LEADER, "h"]);
    o.type_line("Write-Output ('orrery-shell-' + 6*7)");
    let echoed = o.wait(15, |s| s.contains("orrery-shell-42"));
    o.dump("check 5: shell after the failure");
    assert!(echoed, "the shell pane stopped working");
    // A second agent pane retries, and fails the same way.
    o.keys(&[LEADER, "n", "4", "2"]);
    assert!(o.wait(30, |s| s.matches("uvx not found").count() >= 2));
    verdict(
        "check 5",
        "PASS: uvx error with [astromesh] url, shell still works",
    );
    assert_eq!(o.quit(), Some(0));
}

#[derive(Debug, Clone)]
struct Proc {
    pid: u32,
    parent: u32,
    name: String,
    cmd: String,
}

#[cfg(windows)]
fn processes() -> Vec<Proc> {
    let out = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-Command",
            "Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,Name,\
             CommandLine | ConvertTo-Json -Compress",
        ])
        .output()
        .expect("listing processes");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("process json");
    v.as_array()
        .unwrap()
        .iter()
        .map(|p| Proc {
            pid: p["ProcessId"].as_u64().unwrap_or(0) as u32,
            parent: p["ParentProcessId"].as_u64().unwrap_or(0) as u32,
            name: p["Name"].as_str().unwrap_or_default().to_string(),
            cmd: p["CommandLine"].as_str().unwrap_or_default().to_string(),
        })
        .collect()
}

#[cfg(not(windows))]
fn processes() -> Vec<Proc> {
    let out = Command::new("ps")
        .args(["-eo", "pid=,ppid=,comm=,args="])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some(Proc {
                pid: it.next()?.parse().ok()?,
                parent: it.next()?.parse().ok()?,
                name: it.next()?.to_string(),
                cmd: it.collect::<Vec<_>>().join(" "),
            })
        })
        .collect()
}

/// Every descendant of the processes matching `root`.
fn descendants(procs: &[Proc], root: impl Fn(&Proc) -> bool) -> Vec<Proc> {
    let mut ids: HashSet<u32> = procs.iter().filter(|p| root(p)).map(|p| p.pid).collect();
    let roots = ids.clone();
    loop {
        let before = ids.len();
        for p in procs {
            if ids.contains(&p.parent) {
                ids.insert(p.pid);
            }
        }
        if ids.len() == before {
            break;
        }
    }
    procs
        .iter()
        .filter(|p| ids.contains(&p.pid) && !roots.contains(&p.pid))
        .cloned()
        .collect()
}

fn port_of(cmd: &str) -> Option<u16> {
    let at = cmd.find("--port")?;
    cmd[at + "--port".len()..]
        .split_whitespace()
        .next()?
        .trim_matches('"')
        .parse()
        .ok()
}

/// Check 6: quit with an agent pane open; the runtime tree is gone and its port closed.
#[test]
#[ignore]
fn check6_quit_leaves_no_runtime_behind() {
    let dir = project();
    reset(&dir);
    write_session(&dir, vec![spec(PaneKind::Shell)]);
    let mut o = Orrery::start(&dir, 40, 200);
    o.open_agent("1", "orrery-coder");
    let dir_text = dir.display().to_string().to_lowercase().replace('/', "\\");
    let procs = processes();
    let ours = descendants(&procs, |p| {
        p.name.to_lowercase().starts_with("orrery")
            && p.cmd.to_lowercase().replace('/', "\\").contains(&dir_text)
    });
    let runtime: Vec<Proc> = ours
        .iter()
        .filter(|p| {
            let c = p.cmd.to_lowercase();
            c.contains("uvx") || c.contains("uvicorn") || c.contains("python")
        })
        .cloned()
        .collect();
    for p in &ours {
        println!("before quit: {} {} {}", p.pid, p.name, p.cmd);
    }
    assert!(!runtime.is_empty(), "no runtime process found under orrery");
    let port = runtime
        .iter()
        .find_map(|p| port_of(&p.cmd))
        .expect("the runtime's --port");
    assert!(
        TcpStream::connect(("127.0.0.1", port)).is_ok(),
        "runtime port {port} not open"
    );

    assert_eq!(o.quit(), Some(0));
    // Give the OS a moment to tear the tree down.
    std::thread::sleep(Duration::from_secs(3));
    let after = processes();
    let pids: HashSet<u32> = runtime.iter().map(|p| p.pid).collect();
    let left: Vec<&Proc> = after
        .iter()
        .filter(|p| pids.contains(&p.pid) || p.cmd.contains(&format!("--port {port}")))
        .collect();
    for p in &left {
        println!("LEFT: {} {} {}", p.pid, p.name, p.cmd);
    }
    assert!(left.is_empty(), "runtime processes survived the quit");
    assert!(
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2)).is_err(),
        "port {port} still open after quit"
    );
    verdict(
        "check 6",
        &format!(
            "PASS: {} runtime processes gone, port {port} closed",
            runtime.len()
        ),
    );
}
