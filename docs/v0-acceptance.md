# Orrery v0 acceptance

## Introduction

Orrery v0 is a console multiplexer for coding agents. This test runs on **Windows 11 with Windows Terminal**. Each user runs `claude` and `codex` with their own credentials; Orrery never touches credentials.

> **Note:** the focused pane may show `◆ needs you` while you pause typing. This is expected in v0: "needs you" is inferred from the pane going quiet after it answered your input, and the echo of your last keystroke followed by a pause looks the same.

**Build:**

```bash
cargo build --release
```

**Run:**

```bash
target/release/orrery
```

Run it in an empty scratch project directory.

## Acceptance checklist

| # | Check | How | Result |
|---|-------|-----|--------|
| 1 | `claude` pane starts, UI renders with colors, typing and Enter work, `Esc` and `Ctrl+C` reach it | `ctrl+space` `n` `1`; type text, press Enter, Esc, Ctrl+C | pass (auto, 2026-11-27): renders, typing reaches it, Ctrl+C clears input, Esc reaches it; colors: manual |
| 2 | `codex` pane (npm `.cmd` shim) starts and the same keys work | `ctrl+space` `n` `2`; type text, press Enter, Esc, Ctrl+C | partial (auto): `.cmd` shim starts and renders; it was on its trust dialog, so typing not shown; keys: manual |
| 3 | Resize the window: both redraw at the new size, no garbage lines | Manually resize terminal; verify both panes redraw without garbage | pass (auto): 40×180 → 30×120 → 45×200 reflow; closing a neighbour widens `codex` and it redraws cleanly (`codex_redraws_after_neighbour_closes`) |
| 4 | Leader twice sends the leader to `claude`; leader + unknown key sends nothing | `ctrl+space` `ctrl+space`; then `ctrl+space` `Z` (or any unknown key) | pass (auto, after fix 2026-11-27): one leader shows LEADER, the second goes to the pane; leader + `Z` sends nothing |
| 5 | Ask `claude` something; while it works the pane shows `running`; when it waits it shows `◆ needs you` within ~2 s and status bar counts it; leader `w` jumps to it | Type prompt in claude, press Enter; verify "running"; wait for "◆ needs you"; `ctrl+space` `w` | pass (auto, one prompt): `running` after Enter, `◆ needs you` when done, `2 waiting` in the status bar, leader `w` from codex lands on claude |
| 6 | `/exit` in `claude`: pane shows `exited (0)`; leader `x` closes it | Type `/exit`, press Enter; verify "exited (0)"; `ctrl+space` `x` | pass (auto): `/exit` gives `exited (0)`, leader `x` closes the pane |
| 7 | Quit and restart: tabs, panes, labels and cwd come back | `ctrl+space` `q`; relaunch `target/release/orrery` | partial (auto): `q` exits 0 and saves both panes; restore: covered by `tests/e2e.rs` |
| 8 | Corrupt `session.toml` by hand: Orrery starts with the default, warns once, keeps `.bak` | Edit `.orrery/session.toml` to invalid TOML; relaunch; verify default config, warning, and `.bak` file | covered by unit test `corrupt_file_gives_default_warning_and_backup`; manual check optional |

## Run Record

Automated part: `ORRERY_ACCEPT_DIR=<scratch dir> cargo test --test acceptance -- --ignored --nocapture` (never sends a prompt to a model). `keys_needs_you_and_exit_with_real_clis` sends one tiny prompt to `claude`; run it in a folder both CLIs trust. Still for a person: colors (1), typing into codex past its trust dialog (2), and a visual look at resize (3).


| Field | Value |
|-------|-------|
| Date | 2026-11-27 (automated part) |
| Windows build | 10.0.26340.9502 |
| `claude --version` | 2.1.292 |
| `codex --version` | 0.166.0 |
| orrery commit | 0602225 |
| Tester | automated (Claude) on the maintainer's machine; colors left to a visual check |
