//! App state: tabs, focus and the leader-key state machine. Pure: it returns [`Action`]s and the
//! event loop performs them.

use anyhow::{Result, bail};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::detect::PaneState;
use crate::keys::encode_key;
use crate::pane::PaneId;
use crate::runtime::AGENTS;
use crate::session::{PaneKind, Split};

pub struct TabState {
    pub name: String,
    pub split: Split,
    pub panes: Vec<PaneId>,
    pub focus: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Normal,
    Leader,
    PickKind,
    PickAgent,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Send(PaneId, Vec<u8>),
    Spawn {
        tab: usize,
        kind: PaneKind,
    },
    /// Opens a pane chatting with Astromesh agent `agent`.
    SpawnAgent {
        tab: usize,
        agent: String,
    },
    Close(PaneId),
    NewTab,
    Save,
    Quit,
    Redraw,
}

pub struct App {
    pub tabs: Vec<TabState>,
    pub active: usize,
    pub mode: Mode,
    pub leader: KeyEvent,
}

/// The keys a terminal may report for the NUL byte that Ctrl+Space sends. Under ConPTY (Orrery
/// inside another terminal) NUL arrives as Ctrl+Shift+2; others report Ctrl+@ or `Null`.
fn is_nul_key(key: &KeyEvent) -> bool {
    let ctrl =
        key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Null => true,
        KeyCode::Char(' ' | '@' | '2') => ctrl,
        _ => false,
    }
}

/// Parses a leader such as `ctrl+space`, `ctrl+a` or `ctrl+\`. Needs at least Ctrl or Alt, so the
/// leader can never swallow plain typing.
pub fn parse_leader(s: &str) -> Result<KeyEvent> {
    let lower = s.trim().to_lowercase();
    let mut mods = KeyModifiers::NONE;
    let mut code = None;
    for part in lower.split('+') {
        match part {
            "ctrl" | "control" => mods |= KeyModifiers::CONTROL,
            "alt" => mods |= KeyModifiers::ALT,
            "shift" => mods |= KeyModifiers::SHIFT,
            "space" => code = Some(KeyCode::Char(' ')),
            p if p.chars().count() == 1 => code = Some(KeyCode::Char(p.chars().next().unwrap())),
            _ => bail!("unrecognized leader key: {s:?}"),
        }
    }
    let Some(code) = code else {
        bail!("leader key has no key: {s:?}");
    };
    if !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
        bail!("leader key needs ctrl or alt: {s:?}");
    }
    Ok(KeyEvent::new(code, mods))
}

impl App {
    pub fn new(leader: KeyEvent) -> App {
        App {
            tabs: Vec::new(),
            active: 0,
            mode: Mode::Normal,
            leader,
        }
    }

    /// Adds an empty tab and returns its index. Does not change the active tab.
    pub fn add_tab(&mut self, name: String, split: Split) -> usize {
        self.tabs.push(TabState {
            name,
            split,
            panes: Vec::new(),
            focus: 0,
        });
        self.tabs.len() - 1
    }

    pub fn focused(&self) -> Option<PaneId> {
        let tab = self.tabs.get(self.active)?;
        tab.panes.get(tab.focus).copied()
    }

    /// Appends a pane to `tab` and focuses it.
    pub fn add_pane(&mut self, tab: usize, id: PaneId) {
        if let Some(t) = self.tabs.get_mut(tab) {
            t.panes.push(id);
            t.focus = t.panes.len() - 1;
        }
    }

    /// Removes a pane and fixes focus. An emptied tab is dropped unless it is the last one.
    pub fn remove_pane(&mut self, id: PaneId) {
        let Some(ti) = self.tabs.iter().position(|t| t.panes.contains(&id)) else {
            return;
        };
        let tab = &mut self.tabs[ti];
        let pi = tab.panes.iter().position(|p| *p == id).unwrap();
        tab.panes.remove(pi);
        if pi < tab.focus {
            tab.focus -= 1;
        }
        tab.focus = tab.focus.min(tab.panes.len().saturating_sub(1));
        if tab.panes.is_empty() && self.tabs.len() > 1 {
            self.tabs.remove(ti);
            if ti < self.active {
                self.active -= 1;
            }
            self.active = self.active.min(self.tabs.len() - 1);
        }
    }

    fn is_leader(&self, key: &KeyEvent) -> bool {
        if is_nul_key(&self.leader) && is_nul_key(key) {
            return true;
        }
        key.code == self.leader.code && key.modifiers == self.leader.modifiers
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        states: &dyn Fn(PaneId) -> PaneState,
    ) -> Vec<Action> {
        if key.kind == KeyEventKind::Release {
            return vec![];
        }
        match self.mode {
            Mode::Normal => {
                if key.kind == KeyEventKind::Press && self.is_leader(&key) {
                    self.mode = Mode::Leader;
                    return vec![Action::Redraw];
                }
                self.send_to_focused(&key)
            }
            Mode::PickKind => {
                self.mode = Mode::Normal;
                if key.code == KeyCode::Char('4') {
                    self.mode = Mode::PickAgent;
                    return vec![Action::Redraw];
                }
                let kind = match key.code {
                    KeyCode::Char('1') => Some(PaneKind::Claude),
                    KeyCode::Char('2') => Some(PaneKind::Codex),
                    KeyCode::Char('3') => Some(PaneKind::Shell),
                    _ => None,
                };
                let mut out = Vec::new();
                if let Some(kind) = kind {
                    out.push(Action::Spawn {
                        tab: self.active,
                        kind,
                    });
                }
                out.push(Action::Redraw);
                out
            }
            Mode::PickAgent => {
                self.mode = Mode::Normal;
                let mut out = Vec::new();
                if let KeyCode::Char(c @ '1'..='9') = key.code
                    && let Some(agent) = AGENTS.get(c as usize - '1' as usize)
                {
                    out.push(Action::SpawnAgent {
                        tab: self.active,
                        agent: (*agent).to_string(),
                    });
                }
                out.push(Action::Redraw);
                out
            }
            Mode::Leader => self.leader_command(&key, states),
        }
    }

    fn send_to_focused(&self, key: &KeyEvent) -> Vec<Action> {
        match (self.focused(), encode_key(*key)) {
            (Some(id), Some(bytes)) => vec![Action::Send(id, bytes)],
            _ => vec![],
        }
    }

    fn leader_command(
        &mut self,
        key: &KeyEvent,
        states: &dyn Fn(PaneId) -> PaneState,
    ) -> Vec<Action> {
        self.mode = Mode::Normal;
        if self.is_leader(key) {
            return self.send_to_focused(&self.leader);
        }
        let mut out = Vec::new();
        match key.code {
            KeyCode::Char('n') => self.mode = Mode::PickKind,
            KeyCode::Char('x') => {
                if let Some(id) = self.focused() {
                    out.push(Action::Close(id));
                }
            }
            KeyCode::Left | KeyCode::Up | KeyCode::Char('h' | 'k') => self.move_focus(-1),
            KeyCode::Right | KeyCode::Down | KeyCode::Char('l' | 'j') => self.move_focus(1),
            KeyCode::Char('t') => out.push(Action::NewTab),
            KeyCode::Char(c @ '1'..='9') => {
                let idx = c as usize - '1' as usize;
                if idx < self.tabs.len() {
                    self.active = idx;
                }
            }
            KeyCode::Char(']') => self.step_tab(1),
            KeyCode::Char('[') => self.step_tab(-1),
            KeyCode::Char('w') => self.focus_next_waiting(states),
            KeyCode::Char('s') => return vec![Action::Save],
            KeyCode::Char('q') => return vec![Action::Save, Action::Quit],
            _ => {}
        }
        out.push(Action::Redraw);
        out
    }

    fn move_focus(&mut self, delta: isize) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            let last = tab.panes.len().saturating_sub(1) as isize;
            tab.focus = (tab.focus as isize + delta).clamp(0, last) as usize;
        }
    }

    fn step_tab(&mut self, delta: isize) {
        let n = self.tabs.len() as isize;
        if n > 0 {
            self.active = (self.active as isize + delta).rem_euclid(n) as usize;
        }
    }

    fn focus_next_waiting(&mut self, states: &dyn Fn(PaneId) -> PaneState) {
        let flat: Vec<(usize, usize, PaneId)> = self
            .tabs
            .iter()
            .enumerate()
            .flat_map(|(ti, t)| {
                t.panes
                    .iter()
                    .enumerate()
                    .map(move |(pi, id)| (ti, pi, *id))
            })
            .collect();
        let n = flat.len();
        if n == 0 {
            return;
        }
        let cur = self.tabs.get(self.active).and_then(|t| {
            flat.iter()
                .position(|(ti, pi, _)| *ti == self.active && *pi == t.focus)
        });
        // With a focused pane, search the others after it; with none, scan every pane from 0.
        let (start, count) = cur.map_or((0, n), |c| (c + 1, n - 1));
        for off in 0..count {
            let (ti, pi, id) = flat[(start + off) % n];
            if states(id) == PaneState::NeedsYou {
                self.active = ti;
                self.tabs[ti].focus = pi;
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyEventState;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }
    fn leader() -> KeyEvent {
        parse_leader("ctrl+space").unwrap()
    }
    fn running(_: PaneId) -> PaneState {
        PaneState::Running
    }
    fn app_with(n: u64) -> App {
        let mut app = App::new(leader());
        let t = app.add_tab("main".into(), Split::Vertical);
        for id in 1..=n {
            app.add_pane(t, id);
        }
        app
    }
    fn lead(app: &mut App, c: char) -> Vec<Action> {
        app.handle_key(leader(), &running);
        app.handle_key(key(c), &running)
    }

    #[test]
    fn normal_keys_go_to_focused_pane() {
        let mut app = app_with(2);
        assert_eq!(
            app.handle_key(key('a'), &running),
            vec![Action::Send(2, b"a".to_vec())]
        );
        let mut empty = App::new(leader());
        assert!(empty.handle_key(key('a'), &running).is_empty());
    }

    #[test]
    fn leader_then_unknown_key_is_swallowed() {
        let mut app = app_with(1);
        assert!(app.handle_key(leader(), &running).contains(&Action::Redraw));
        assert_eq!(app.mode, Mode::Leader);
        let out = app.handle_key(key('z'), &running);
        assert!(!out.iter().any(|a| matches!(a, Action::Send(..))));
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn double_leader_sends_leader_once() {
        let mut app = app_with(1);
        app.handle_key(leader(), &running);
        let out = app.handle_key(leader(), &running);
        assert_eq!(out, vec![Action::Send(1, vec![0x00])]);
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn leader_matches_ignoring_state_but_only_on_press() {
        let mut app = app_with(1);
        let mut k = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL);
        k.state = KeyEventState::NUM_LOCK;
        app.handle_key(k, &running);
        assert_eq!(app.mode, Mode::Leader);
        let mut app = app_with(1);
        let mut rel = leader();
        rel.kind = KeyEventKind::Release;
        assert!(app.handle_key(rel, &running).is_empty());
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn ctrl_space_leader_accepts_every_nul_report() {
        let reports = [
            KeyEvent::new(
                KeyCode::Char('2'),
                KeyModifiers::SHIFT | KeyModifiers::CONTROL,
            ),
            KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Null, KeyModifiers::NONE),
        ];
        for k in reports {
            let mut app = app_with(1);
            app.handle_key(k, &running);
            assert_eq!(app.mode, Mode::Leader, "{k:?}");
        }
        // Another leader does not pick these up.
        let mut app = App::new(parse_leader("ctrl+g").unwrap());
        app.add_tab("main".into(), Split::Vertical);
        app.add_pane(0, 1);
        app.handle_key(KeyEvent::new(KeyCode::Null, KeyModifiers::NONE), &running);
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn release_does_not_change_mode() {
        let mut app = app_with(1);
        app.handle_key(leader(), &running);
        let mut rel = key('n');
        rel.kind = KeyEventKind::Release;
        assert!(app.handle_key(rel, &running).is_empty());
        assert_eq!(app.mode, Mode::Leader);
    }

    #[test]
    fn leader_n_2_spawns_codex_in_active_tab() {
        let mut app = app_with(1);
        lead(&mut app, 'n');
        assert_eq!(app.mode, Mode::PickKind);
        let out = app.handle_key(key('2'), &running);
        assert!(out.contains(&Action::Spawn {
            tab: 0,
            kind: PaneKind::Codex
        }));
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn leader_n_4_2_spawns_reviewer_agent() {
        let mut app = app_with(1);
        lead(&mut app, 'n');
        assert_eq!(app.handle_key(key('4'), &running), vec![Action::Redraw]);
        assert_eq!(app.mode, Mode::PickAgent);
        let out = app.handle_key(key('2'), &running);
        assert!(out.contains(&Action::SpawnAgent {
            tab: 0,
            agent: "orrery-reviewer".into()
        }));
        assert_eq!(app.mode, Mode::Normal);
        // Anything else cancels the pick.
        lead(&mut app, 'n');
        app.handle_key(key('4'), &running);
        let out = app.handle_key(key('7'), &running);
        assert!(!out.iter().any(|a| matches!(a, Action::SpawnAgent { .. })));
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn pick_kind_esc_cancels() {
        let mut app = app_with(1);
        lead(&mut app, 'n');
        let out = app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &running);
        assert!(!out.iter().any(|a| matches!(a, Action::Spawn { .. })));
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn focus_moves_and_clamps() {
        let mut app = app_with(3);
        lead(&mut app, 'h');
        assert_eq!(app.focused(), Some(2));
        lead(&mut app, 'h');
        lead(&mut app, 'h');
        assert_eq!(app.focused(), Some(1));
        for _ in 0..3 {
            lead(&mut app, 'l');
        }
        assert_eq!(app.focused(), Some(3));
    }

    #[test]
    fn close_new_tab_save_and_tab_switching() {
        let mut app = app_with(2);
        assert_eq!(lead(&mut app, 'x')[0], Action::Close(2));
        assert_eq!(lead(&mut app, 't')[0], Action::NewTab);
        assert_eq!(lead(&mut app, 's')[0], Action::Save);
        let t1 = app.add_tab("two".into(), Split::Horizontal);
        assert_eq!(t1, 1);
        assert_eq!(app.active, 0);
        lead(&mut app, ']');
        assert_eq!(app.active, 1);
        lead(&mut app, ']');
        assert_eq!(app.active, 0);
        lead(&mut app, '[');
        assert_eq!(app.active, 1);
        lead(&mut app, '1');
        assert_eq!(app.active, 0);
        lead(&mut app, '9');
        assert_eq!(app.active, 0);
    }

    #[test]
    fn w_jumps_to_needs_you_across_tabs() {
        let mut app = app_with(2);
        let t = app.add_tab("two".into(), Split::Vertical);
        app.add_pane(t, 3);
        let states = |id| {
            if id == 3 {
                PaneState::NeedsYou
            } else {
                PaneState::Running
            }
        };
        app.handle_key(leader(), &states);
        let out = app.handle_key(key('w'), &states);
        assert!(out.contains(&Action::Redraw));
        assert_eq!((app.active, app.focused()), (1, Some(3)));
    }

    #[test]
    fn w_with_none_waiting_does_nothing() {
        let mut app = app_with(2);
        lead(&mut app, 'w');
        assert_eq!((app.active, app.focused()), (0, Some(2)));
    }

    #[test]
    fn w_from_empty_tab_reaches_first_waiting_pane() {
        let mut app = App::new(leader());
        let t0 = app.add_tab("one".into(), Split::Vertical);
        app.add_pane(t0, 1);
        app.add_tab("empty".into(), Split::Vertical);
        app.active = 1;
        let states = |id| {
            if id == 1 {
                PaneState::NeedsYou
            } else {
                PaneState::Running
            }
        };
        app.handle_key(leader(), &states);
        app.handle_key(key('w'), &states);
        assert_eq!((app.active, app.focused()), (0, Some(1)));
    }

    #[test]
    fn q_saves_then_quits() {
        let mut app = app_with(1);
        assert_eq!(lead(&mut app, 'q'), vec![Action::Save, Action::Quit]);
    }

    #[test]
    fn remove_last_pane_keeps_empty_tab_and_focus_none() {
        let mut app = app_with(1);
        app.remove_pane(1);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.focused(), None);
    }

    #[test]
    fn remove_pane_fixes_focus_and_drops_empty_tab() {
        let mut app = app_with(3);
        app.remove_pane(1);
        assert_eq!(app.focused(), Some(3));
        let t = app.add_tab("two".into(), Split::Vertical);
        app.add_pane(t, 9);
        app.active = 1;
        app.remove_pane(9);
        assert_eq!((app.tabs.len(), app.active), (1, 0));
    }

    #[test]
    fn add_tab_does_not_change_active() {
        let mut app = App::new(leader());
        assert_eq!(app.add_tab("a".into(), Split::Vertical), 0);
        assert_eq!(app.add_tab("b".into(), Split::Vertical), 1);
        assert_eq!(app.active, 0);
        assert!(app.tabs[1].panes.is_empty());
    }

    #[test]
    fn parse_leader_accepts_ctrl_space_and_rejects_garbage() {
        let k = parse_leader("ctrl+space").unwrap();
        assert_eq!(
            (k.code, k.modifiers),
            (KeyCode::Char(' '), KeyModifiers::CONTROL)
        );
        assert_eq!(parse_leader("ctrl+a").unwrap().code, KeyCode::Char('a'));
        assert_eq!(parse_leader("ctrl+\\").unwrap().code, KeyCode::Char('\\'));
        assert_eq!(parse_leader("ctrl+g").unwrap().code, KeyCode::Char('g'));
        for bad in ["", "garbage", "ctrl+", "ctrl+foo", "a", "space"] {
            assert!(parse_leader(bad).is_err(), "{bad}");
        }
    }
}
