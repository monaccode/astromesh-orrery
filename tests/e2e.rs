//! End-to-end: the real `orrery` binary inside a PTY, driven by keystrokes.

use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use orrery::pane::{Pane, PaneEvent};
use orrery::session::{Launch, PaneKind, PaneSpec, Session};

/// ConPTY + PowerShell start is slow; give every wait generous room.
const TIMEOUT: Duration = Duration::from_secs(15);
/// Ctrl+G as the PTY delivers it. More reliable than Ctrl+Space (0x00) through ConPTY input.
const LEADER: &str = "\x07";

fn shell() -> PaneSpec {
    PaneSpec {
        kind: PaneKind::Shell,
        command: None,
        args: vec![],
        cwd: None,
        label: None,
        agent: None,
    }
}

fn write_session(project: &Path, shells: usize) {
    let mut s = Session::default_for(project);
    s.leader = "ctrl+g".into();
    s.tabs[0].panes = vec![shell(); shells];
    s.save(project).unwrap();
}

fn start(project: &Path) -> (Pane, Receiver<PaneEvent>) {
    let launch = Launch {
        program: env!("CARGO_BIN_EXE_orrery").into(),
        args: vec!["-C".into(), project.display().to_string()],
        cwd: project.to_path_buf(),
    };
    let (tx, rx) = mpsc::channel();
    let pane = Pane::spawn(1, shell(), &launch, 30, 120, tx).unwrap();
    (pane, rx)
}

fn wait_screen(pane: &Pane, what: &str, pred: impl Fn(&str) -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if pred(&pane.screen_text()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!(
        "timed out waiting for {what}; screen was:\n{}",
        pane.screen_text()
    );
}

/// Each key is its own write, with a pause, as a person would type.
fn keys(pane: &mut Pane, keys: &[&str]) {
    for k in keys {
        pane.write(k.as_bytes()).unwrap();
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn wait_exit(pane: &Pane, rx: &Receiver<PaneEvent>) -> Option<u32> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(PaneEvent::Exited(_, code)) => return code,
            Ok(PaneEvent::Output(_)) => {}
            Err(_) => panic!("orrery did not exit; screen was:\n{}", pane.screen_text()),
        }
    }
}

/// Pane titles of shells that started (a spawn failure would read `shell · exited`).
fn live_shells(screen: &str) -> usize {
    screen.matches("shell · ").count() - screen.matches("shell · exited").count()
}

#[test]
fn e2e_new_pane_then_quit_saves_two_panes() {
    let dir = tempfile::tempdir().unwrap();
    write_session(dir.path(), 1);
    let (mut pane, rx) = start(dir.path());
    wait_screen(&pane, "the status bar", |s| s.contains("quit"));

    keys(&mut pane, &[LEADER, "n", "3"]);
    wait_screen(&pane, "a second pane", |s| live_shells(s) == 2);
    std::thread::sleep(Duration::from_secs(1));
    keys(&mut pane, &[LEADER, "q"]);
    assert_eq!(wait_exit(&pane, &rx), Some(0));

    let (saved, warning) = Session::load(dir.path());
    assert_eq!(warning, None);
    assert_eq!(saved.leader, "ctrl+g");
    assert_eq!(saved.tabs.len(), 1);
    assert_eq!(saved.tabs[0].panes, vec![shell(), shell()]);
}

#[test]
fn e2e_restores_session() {
    let dir = tempfile::tempdir().unwrap();
    write_session(dir.path(), 2);
    let (mut pane, rx) = start(dir.path());
    wait_screen(&pane, "two restored panes", |s| {
        s.contains("quit") && live_shells(s) == 2
    });

    keys(&mut pane, &[LEADER, "q"]);
    assert_eq!(wait_exit(&pane, &rx), Some(0));
    assert_eq!(Session::load(dir.path()).0.tabs[0].panes.len(), 2);
}
