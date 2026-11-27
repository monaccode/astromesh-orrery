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
| 1 | `claude` pane starts, UI renders with colors, typing and Enter work, `Esc` and `Ctrl+C` reach it | `ctrl+space` `n` `1`; type text, press Enter, Esc, Ctrl+C |  |
| 2 | `codex` pane (npm `.cmd` shim) starts and the same keys work | `ctrl+space` `n` `2`; type text, press Enter, Esc, Ctrl+C |  |
| 3 | Resize the window: both redraw at the new size, no garbage lines | Manually resize terminal; verify both panes redraw without garbage |  |
| 4 | Leader twice sends the leader to `claude`; leader + unknown key sends nothing | `ctrl+space` `ctrl+space`; then `ctrl+space` `Z` (or any unknown key) |  |
| 5 | Ask `claude` something; while it works the pane shows `running`; when it waits it shows `◆ needs you` within ~2 s and status bar counts it; leader `w` jumps to it | Type prompt in claude, press Enter; verify "running"; wait for "◆ needs you"; `ctrl+space` `w` |  |
| 6 | `/exit` in `claude`: pane shows `exited (0)`; leader `x` closes it | Type `/exit`, press Enter; verify "exited (0)"; `ctrl+space` `x` |  |
| 7 | Quit and restart: tabs, panes, labels and cwd come back | `ctrl+space` `q`; relaunch `target/release/orrery` |  |
| 8 | Corrupt `session.toml` by hand: Orrery starts with the default, warns once, keeps `.bak` | Edit `.orrery/session.toml` to invalid TOML; relaunch; verify default config, warning, and `.bak` file |  |

## Run Record

| Field | Value |
|-------|-------|
| Date | |
| Windows build | |
| `claude --version` | |
| `codex --version` | |
| orrery commit | |
| Tester | |
