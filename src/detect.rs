//! Decides whether a pane "needs you" from its output/input activity.

use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PaneState {
    Running,
    NeedsYou,
    Exited(Option<u32>),
}

pub struct Activity {
    pub last_output: Instant,
    pub last_input: Option<Instant>,
    pub had_output_since_input: bool,
    pub exit_code: Option<Option<u32>>,
}

pub fn pane_state(a: &Activity, now: Instant, idle_ms: u64) -> PaneState {
    if let Some(code) = a.exit_code {
        return PaneState::Exited(code);
    }
    let quiet = now.saturating_duration_since(a.last_output).as_millis() >= u128::from(idle_ms);
    let answered = a.last_input.is_none_or(|input| a.last_output > input);
    if a.had_output_since_input && quiet && answered {
        PaneState::NeedsYou
    } else {
        PaneState::Running
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn act(now: Instant, quiet_ms: u64) -> Activity {
        Activity {
            last_output: now - Duration::from_millis(quiet_ms),
            last_input: None,
            had_output_since_input: true,
            exit_code: None,
        }
    }

    #[test]
    fn exited_wins() {
        let now = Instant::now();
        let mut a = act(now, 5000);
        a.exit_code = Some(Some(2));
        assert_eq!(pane_state(&a, now, 1500), PaneState::Exited(Some(2)));
    }

    #[test]
    fn quiet_after_output_needs_you() {
        let now = Instant::now();
        assert_eq!(pane_state(&act(now, 2000), now, 1500), PaneState::NeedsYou);
    }

    #[test]
    fn recent_output_is_running() {
        let now = Instant::now();
        assert_eq!(pane_state(&act(now, 500), now, 1500), PaneState::Running);
    }

    #[test]
    fn just_typed_no_answer_is_running() {
        let now = Instant::now();
        let mut a = act(now, 3000);
        // typed after the last output, and nothing came back yet
        a.last_input = Some(now - Duration::from_millis(1000));
        a.had_output_since_input = false;
        assert_eq!(pane_state(&a, now, 1500), PaneState::Running);
    }

    #[test]
    fn answered_then_quiet_after_input_needs_you() {
        let now = Instant::now();
        let mut a = act(now, 2000);
        a.last_input = Some(now - Duration::from_millis(4000));
        assert_eq!(pane_state(&a, now, 1500), PaneState::NeedsYou);
    }

    #[test]
    fn output_not_after_input_is_running_even_if_quiet() {
        let now = Instant::now();
        let mut a = act(now, 3000);
        // input came after the last output: the pane has not answered yet
        a.last_input = Some(now - Duration::from_millis(1000));
        a.had_output_since_input = true;
        assert!(a.last_output <= a.last_input.unwrap());
        assert_eq!(pane_state(&a, now, 1500), PaneState::Running);
    }

    #[test]
    fn no_output_ever_is_running() {
        let now = Instant::now();
        let mut a = act(now, 10_000);
        a.had_output_since_input = false;
        assert_eq!(pane_state(&a, now, 1500), PaneState::Running);
    }
}
