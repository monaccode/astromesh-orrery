# Using Orrery v0

Orrery v0 is a console multiplexer: several coding-agent CLIs (or shells) side by side in one
terminal, with a session saved per project. Windows 11, macOS and Linux are supported; Windows 11
is where the v0 acceptance is run.

## Install

There is no published release yet. Build from source (Rust 1.88 or newer and Git required):

```
cargo install --git https://github.com/monaccode/astromesh-orrery --branch develop
```

## Run

```
orrery              # project = the current directory
orrery -C <dir>     # project = <dir>
orrery --version
```

The project is the directory Orrery was started in. Its session lives in
`<project>/.orrery/session.toml`. With no session file, Orrery opens one tab named `main` with one
shell pane.

Orrery only runs each CLI in a real terminal (a PTY). Each CLI signs in on its own; Orrery never
reads, stores or forwards credentials. Restoring a session relaunches each pane's command in its
working directory; it does not bring back the old processes. A pane that fails to start shows the
error and the rest keeps working.

## Keys

Everything you type goes to the focused pane, except the leader key. Press the leader (default
`ctrl+space`), then one of:

| Key | Action |
|---|---|
| `n` | New pane in the current tab; then `1` claude, `2` codex, `3` shell (any other key cancels) |
| `x` | Close the focused pane |
| `h` `k` or left, up | Focus the previous pane |
| `l` `j` or right, down | Focus the next pane |
| `t` | New tab, in the project directory |
| `1` to `9` | Go to tab N |
| `]` / `[` | Next / previous tab (wraps around) |
| `w` | Jump to the next pane that needs you, across tabs |
| `s` | Save the session |
| `q` | Save the session and quit |
| the leader again | Send the leader key itself to the pane |

Any other key after the leader is ignored. The status bar shows the leader, the current mode and
`N waiting`. The focused pane has an amber border; tabs with a pane that needs you are marked
with `◆`.

## session.toml

```toml
version = 1
leader = "ctrl+space"   # needs ctrl or alt, e.g. "ctrl+a", "alt+space"
idle_ms = 1500          # quiet time before a pane "needs you"

[[tabs]]
name = "main"
split = "vertical"      # vertical = side by side, horizontal = stacked

[[tabs.panes]]
kind = "claude"         # claude | codex | shell | command
label = "impl"          # optional, shown in the pane title

[[tabs.panes]]
kind = "command"        # command requires `command`
command = "cargo"
args = ["watch", "-x", "test"]
cwd = "crates/core"     # optional; relative paths resolve against the project

[[tabs.panes]]
kind = "shell"
```

- `kind`: `claude` and `codex` run the `claude` and `codex` commands found on `PATH`; `shell`
  runs `pwsh` (or `powershell.exe`) on Windows and `$SHELL` elsewhere; `command` runs `command`
  with `args`.
- `leader`, `idle_ms`, `command`, `args`, `cwd` and `label` are optional.
- On Windows, `.cmd` and `.ps1` shims (such as npm-installed CLIs) are resolved and run for you.
- A file that cannot be read, is corrupt or has a newer `version` is copied to
  `session.toml.bak` and replaced by the default, with a warning.

## When a pane "needs you"

A pane needs you when it has printed output, has then been quiet for `idle_ms` milliseconds
(default 1500), and, if you typed into it, it has answered since. A pane you just typed into and
that has not replied yet is still running. A pane whose process ended shows its exit state.

This is a heuristic based on activity, not on reading what the CLI says. If panes flag too early
(slow tools with long pauses), raise `idle_ms`; if you want faster flags, lower it.
