//! Pane integration tests: real PTYs (ConPTY on Windows).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use orrery::pane::{Pane, PaneEvent};
use orrery::session::{Launch, PaneKind, PaneSpec, launch_for};

/// ConPTY + PowerShell start is slow; give every wait generous room.
const TIMEOUT: Duration = Duration::from_secs(15);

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

fn echo_launch(text: &str) -> Launch {
    let cwd = std::env::current_dir().unwrap();
    if cfg!(windows) {
        Launch {
            program: PathBuf::from("cmd.exe"),
            args: vec!["/c".into(), "echo".into(), text.into()],
            cwd,
        }
    } else {
        Launch {
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".into(), format!("echo {text}")],
            cwd,
        }
    }
}

fn spawn_echo(id: u64, text: &str) -> (Pane, Receiver<PaneEvent>) {
    let (tx, rx) = mpsc::channel();
    let pane = Pane::spawn(id, spec(PaneKind::Command), &echo_launch(text), 24, 80, tx).unwrap();
    (pane, rx)
}

fn spawn_shell(id: u64) -> (Pane, Receiver<PaneEvent>) {
    let shell = spec(PaneKind::Shell);
    let launch = launch_for(&shell, Path::new(".")).unwrap();
    let (tx, rx) = mpsc::channel();
    let pane = Pane::spawn(id, shell, &launch, 24, 80, tx).unwrap();
    (pane, rx)
}

/// Polls `pred` until it holds or `timeout` elapses; returns whether it held.
fn wait_for(pane: &Pane, pred: impl Fn(&Pane) -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred(pane) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    pred(pane)
}

#[test]
fn spawned_command_output_reaches_screen() {
    let (pane, _rx) = spawn_echo(1, "orrery-ok");
    let ok = wait_for(&pane, |p| p.screen_text().contains("orrery-ok"), TIMEOUT);
    assert!(ok, "screen was: {:?}", pane.screen_text());
}

#[test]
fn exit_is_reported() {
    let (pane, rx) = spawn_echo(7, "bye");
    let deadline = Instant::now() + TIMEOUT;
    let exited = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(PaneEvent::Exited(id, code)) => break Some((id, code)),
            Ok(PaneEvent::Output(_)) => continue,
            Err(_) => break None,
        }
    };
    assert_eq!(exited, Some((7, Some(0))));
    assert_eq!(pane.exit_code(), Some(Some(0)));
    // Exited is sent exactly once.
    std::thread::sleep(Duration::from_millis(300));
    assert!(rx.try_iter().all(|e| !matches!(e, PaneEvent::Exited(..))));
}

#[test]
fn write_reaches_interactive_shell() {
    let (mut pane, _rx) = spawn_shell(2);
    // Wait for the prompt so the shell is reading input.
    let ready = wait_for(&pane, |p| !p.screen_text().trim().is_empty(), TIMEOUT);
    assert!(ready, "shell never drew anything");
    pane.write(b"echo typed-ok\r").unwrap();
    // The typed command line echoes `echo typed-ok`; require the output line itself.
    let ok = wait_for(
        &pane,
        |p| p.screen_text().lines().any(|l| l.trim() == "typed-ok"),
        TIMEOUT,
    );
    assert!(ok, "screen was: {:?}", pane.screen_text());
    pane.kill();
}

#[test]
fn resize_changes_screen_size() {
    let (mut pane, _rx) = spawn_shell(3);
    pane.resize(30, 100).unwrap();
    let (rows, cols) = pane.screen().screen().size();
    assert_eq!((rows.get(), cols.get()), (30, 100));
    pane.kill();
}

#[test]
fn kill_reports_exit() {
    let (mut pane, rx) = spawn_shell(4);
    pane.kill();
    let deadline = Instant::now() + TIMEOUT;
    let exited = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(PaneEvent::Exited(id, _)) => break Some(id),
            Ok(PaneEvent::Output(_)) => continue,
            Err(_) => break None,
        }
    };
    assert_eq!(exited, Some(4));
    assert!(pane.exit_code().is_some());
}

/// A pane gets Orrery's own environment. On Windows `portable-pty` rebuilds it from the registry,
/// which drops what the launching shell changed (an activated venv, a PATH without `uv`).
#[test]
fn pane_inherits_orrerys_path() {
    let dir = tempfile::tempdir().unwrap();
    let expected = dir.path().join("path.txt");
    std::fs::write(
        &expected,
        std::env::var_os("PATH")
            .unwrap()
            .to_string_lossy()
            .as_bytes(),
    )
    .unwrap();
    let file = expected.display().to_string();
    let launch = if cfg!(windows) {
        Launch {
            program: PathBuf::from("powershell.exe"),
            args: vec![
                "-NoProfile".into(),
                "-Command".into(),
                format!(
                    "if ($env:PATH -ceq [IO.File]::ReadAllText('{file}')) {{ 'path-same' }} \
                     else {{ 'path-differs' }}"
                ),
            ],
            cwd: dir.path().to_path_buf(),
        }
    } else {
        Launch {
            program: PathBuf::from("/bin/sh"),
            args: vec![
                "-c".into(),
                format!(
                    "[ \"$PATH\" = \"$(cat '{file}')\" ] && echo path-same || echo path-differs"
                ),
            ],
            cwd: dir.path().to_path_buf(),
        }
    };
    let (tx, _rx) = mpsc::channel();
    let pane = Pane::spawn(1, spec(PaneKind::Command), &launch, 24, 80, tx).unwrap();
    let done = |p: &Pane| {
        let s = p.screen_text();
        s.contains("path-same") || s.contains("path-differs")
    };
    assert!(wait_for(&pane, done, TIMEOUT), "{}", pane.screen_text());
    assert!(
        pane.screen_text().contains("path-same"),
        "{}",
        pane.screen_text()
    );
}
