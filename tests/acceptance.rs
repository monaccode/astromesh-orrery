//! Semi-automated acceptance helper: runs the real `orrery` with real `claude` and `codex` panes and
//! dumps what each screen looks like, so a person can check them. Never sends a prompt to a model.
//!
//! Ignored by default (needs both CLIs installed and signed in):
//! `ORRERY_ACCEPT_DIR=<scratch dir> cargo test --test acceptance -- --ignored --nocapture`

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use orrery::pane::{Pane, PaneEvent};
use orrery::session::{Launch, PaneKind, PaneSpec, Session};

const LEADER: &str = "\x07";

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

fn dump(pane: &Pane, title: &str) {
    println!("===== {title} =====\n{}\n", pane.screen_text());
}

fn settle(pane: &Pane, rx: &Receiver<PaneEvent>, secs: u64) {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        let _ = rx.recv_timeout(Duration::from_millis(200));
    }
    let _ = pane;
}

#[test]
#[ignore]
fn claude_and_codex_panes_render_resize_and_quit() {
    let project = PathBuf::from(std::env::var("ORRERY_ACCEPT_DIR").expect("set ORRERY_ACCEPT_DIR"));
    std::fs::create_dir_all(&project).unwrap();
    let mut s = Session::default_for(&project);
    s.leader = "ctrl+g".into();
    s.tabs[0].panes = vec![spec(PaneKind::Claude), spec(PaneKind::Codex)];
    s.save(&project).unwrap();

    let launch = Launch {
        program: env!("CARGO_BIN_EXE_orrery").into(),
        args: vec!["-C".into(), project.display().to_string()],
        cwd: project.clone(),
    };
    let (tx, rx) = mpsc::channel();
    let mut pane = Pane::spawn(1, spec(PaneKind::Shell), &launch, 40, 180, tx).unwrap();

    settle(&pane, &rx, 25);
    dump(&pane, "1-2: both panes after start (40x180)");

    pane.resize(30, 120).unwrap();
    settle(&pane, &rx, 5);
    dump(&pane, "3: after resize to 30x120");

    pane.resize(45, 200).unwrap();
    settle(&pane, &rx, 5);
    dump(&pane, "3: after resize to 45x200");

    // Focus is on the last pane (codex); Esc must reach it without crashing anything.
    pane.write(b"\x1b").unwrap();
    settle(&pane, &rx, 2);
    // Leader + unknown key sends nothing; status bar must leave LEADER mode.
    pane.write(LEADER.as_bytes()).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    pane.write(b"Z").unwrap();
    settle(&pane, &rx, 2);
    dump(&pane, "4: after Esc, then leader + Z");

    pane.write(LEADER.as_bytes()).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    pane.write(b"q").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut code = None;
    while Instant::now() < deadline {
        if let Ok(PaneEvent::Exited(_, c)) = rx.recv_timeout(Duration::from_millis(200)) {
            code = Some(c);
            break;
        }
    }
    println!("===== 7: exit code {code:?} =====");
    let saved = std::fs::read_to_string(project.join(".orrery/session.toml")).unwrap();
    println!("===== 7: saved session =====\n{saved}");
    assert_eq!(code, Some(Some(0)), "orrery did not quit cleanly");
}

fn wait_until(
    pane: &Pane,
    rx: &Receiver<PaneEvent>,
    secs: u64,
    pred: impl Fn(&str) -> bool,
) -> bool {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        if pred(&pane.screen_text()) {
            return true;
        }
        let _ = rx.recv_timeout(Duration::from_millis(200));
    }
    false
}

fn typed(pane: &mut Pane, text: &str) {
    for ch in text.chars() {
        pane.write(ch.to_string().as_bytes()).unwrap();
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Lines 1, 2, 4, 5 and 6 with real CLIs. Sends ONE tiny prompt to `claude` (line 5).
/// Use a folder both CLIs already trust: `ORRERY_ACCEPT_DIR=<trusted dir>`.
#[test]
#[ignore]
fn keys_needs_you_and_exit_with_real_clis() {
    let project = PathBuf::from(std::env::var("ORRERY_ACCEPT_DIR").expect("set ORRERY_ACCEPT_DIR"));
    let mut s = Session::default_for(&project);
    s.leader = "ctrl+space".into();
    s.tabs[0].panes = vec![spec(PaneKind::Claude), spec(PaneKind::Codex)];
    s.save(&project).unwrap();
    let launch = Launch {
        program: env!("CARGO_BIN_EXE_orrery").into(),
        args: vec!["-C".into(), project.display().to_string()],
        cwd: project.clone(),
    };
    let (tx, rx) = mpsc::channel();
    let mut p = Pane::spawn(1, spec(PaneKind::Shell), &launch, 45, 200, tx).unwrap();
    settle(&p, &rx, 25);
    dump(&p, "start (focus = claude)");

    // Line 4: one ctrl+space (0x00) enters leader mode; a second one goes to the pane.
    p.write(b"\x00").unwrap();
    let leader_shown = wait_until(&p, &rx, 3, |s| s.contains("LEADER"));
    println!("===== 4: single leader shows LEADER: {leader_shown} =====");
    p.write(b"\x00").unwrap();
    settle(&p, &rx, 2);
    println!(
        "===== 4: after double leader, LEADER gone: {} =====",
        !p.screen_text().contains("LEADER")
    );

    // Line 1: typing reaches claude, Ctrl+C clears its input.
    typed(&mut p, "orrery-typing-check");
    let seen = wait_until(&p, &rx, 5, |s| s.contains("orrery-typing-check"));
    println!("===== 1: typed text visible: {seen} =====");
    p.write(b"\x03").unwrap();
    let cleared = wait_until(&p, &rx, 5, |s| !s.contains("orrery-typing-check"));
    println!("===== 1: Ctrl+C cleared input: {cleared} =====");
    dump(&p, "1: after typing + Ctrl+C");

    // Line 5: one tiny prompt; running while it answers, needs you when it is done.
    typed(&mut p, "Responde solo con la palabra: listo");
    p.write(b"\r").unwrap();
    settle(&p, &rx, 1);
    let running = p.screen_text().contains("claude · running");
    println!("===== 5: running right after Enter: {running} =====");
    let needs = wait_until(&p, &rx, 90, |s| s.contains("claude · ◆ needs you"));
    println!("===== 5: claude reached needs you: {needs} =====");
    dump(&p, "5: after the answer");

    // Line 2: focus codex (leader l), type, Ctrl+C.
    p.write(b"\x00").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    p.write(b"l").unwrap();
    settle(&p, &rx, 1);
    typed(&mut p, "orrery-codex-check");
    let cseen = wait_until(&p, &rx, 5, |s| s.contains("orrery-codex-check"));
    println!("===== 2: typed text visible in codex: {cseen} =====");
    p.write(b"\x03").unwrap();
    let ccleared = wait_until(&p, &rx, 5, |s| !s.contains("orrery-codex-check"));
    println!("===== 2: Ctrl+C cleared codex input: {ccleared} =====");

    // Line 5 (w): from codex, leader w jumps to the waiting claude pane; prove it by typing there.
    p.write(b"\x00").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    p.write(b"w").unwrap();
    settle(&p, &rx, 1);

    // Line 6: /exit in claude, then leader x closes the pane.
    typed(&mut p, "/exit");
    settle(&p, &rx, 1);
    p.write(b"\r").unwrap();
    let exited = wait_until(&p, &rx, 20, |s| s.contains("claude · exited (0)"));
    println!("===== 5+6: w landed on claude and /exit gave exited (0): {exited} =====");
    p.write(b"\x00").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    p.write(b"x").unwrap();
    let closed = wait_until(&p, &rx, 5, |s| !s.contains("claude · "));
    println!("===== 6: leader x closed the claude pane: {closed} =====");
    dump(&p, "6: after close");

    p.write(b"\x00").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    p.write(b"q").unwrap();
    settle(&p, &rx, 5);
}

/// Line 3 detail: closing a neighbour widens `codex`; dump its screen before and after.
#[test]
#[ignore]
fn codex_redraws_after_neighbour_closes() {
    let project = PathBuf::from(std::env::var("ORRERY_ACCEPT_DIR").expect("set ORRERY_ACCEPT_DIR"));
    std::fs::create_dir_all(&project).unwrap();
    let mut s = Session::default_for(&project);
    s.leader = "ctrl+g".into();
    s.tabs[0].panes = vec![spec(PaneKind::Shell), spec(PaneKind::Codex)];
    s.save(&project).unwrap();
    let launch = Launch {
        program: env!("CARGO_BIN_EXE_orrery").into(),
        args: vec!["-C".into(), project.display().to_string()],
        cwd: project.clone(),
    };
    let (tx, rx) = mpsc::channel();
    let mut p = Pane::spawn(1, spec(PaneKind::Shell), &launch, 30, 160, tx).unwrap();
    settle(&p, &rx, 20);
    dump(&p, "before close");
    // Focus starts on the first pane (the shell); close it.
    p.write(LEADER.as_bytes()).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    p.write(b"x").unwrap();
    settle(&p, &rx, 6);
    dump(&p, "after close");
    p.write(LEADER.as_bytes()).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    p.write(b"q").unwrap();
    settle(&p, &rx, 4);
}
