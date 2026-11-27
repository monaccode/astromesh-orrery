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
