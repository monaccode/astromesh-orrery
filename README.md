<p align="center">
  <img src="https://raw.githubusercontent.com/monaccode/astromesh-orrery/main/assets/logo.png" alt="Astromesh Orrery" width="640">
</p>

# astromesh-orrery

**One console for every coding agent, with Astromesh at the center.**

[![astromesh-runtime](https://img.shields.io/badge/astromesh-runtime-f472b6)](https://monaccode.github.io/astromesh/#ecosystem)
[![Rust](https://img.shields.io/badge/rust-stable-b7410e)](https://www.rust-lang.org/)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](https://github.com/monaccode/astromesh-orrery/blob/main/LICENSE)

*[Leer en español](https://github.com/monaccode/astromesh-orrery/blob/main/README.es.md)*

> **Status: v1 in progress: multiplexer plus Astromesh agent panes, build from source.** The
> design is in [docs/design.es.md](docs/design.es.md); there is no published release yet. The v1
> acceptance checklist is in [docs/v1-acceptance.md](docs/v1-acceptance.md).

An orrery is the mechanical model of the solar system: many bodies moving at once, all geared to
one center. Orrery is a terminal multiplexer for coding agents, in the spirit of
[herdr](https://dev.to/pvgomes/herdr-is-tmux-for-coding-agents-3h2a), written in Rust, where the
center is the [Astromesh](https://github.com/monaccode/astromesh) agent runtime.

## Two kinds of panes

- **CLI panes.** `claude`, `codex`, `pi`, a shell, or any command, in a real terminal. Each CLI
  signs in on its own, so it uses the subscription you already pay for. Orrery only reads the
  screen and types keys; it never touches the CLI's credentials.
- **Astromesh panes.** A native agent (an `astromesh/v1` YAML) running in `astromeshd`. Its models
  come from the core's providers: API keys for frontier models, or local models.

A **supervisor** agent (an Astromesh agent) can open panes, send them work, read what they print
and wait for them, so one task can be split as "Claude implements, a native agent reviews".

## How it fits together

```
orrery (Rust)
 ├─ TUI ............ ratatui: panes, tabs, leader key, status bar
 ├─ PaneHost ....... one PTY per pane (ConPTY on Windows)
 ├─ Session ........ layout, commands and cwd per project (.orrery/)
 ├─ MCP server ..... workspace tools + pane control, localhost-only, per-run token
 └─ Runtime link ... starts or finds astromeshd, talks REST/WebSocket
astromeshd (Python, the Astromesh core)
 └─ agents ......... coder, supervisor, ... with Orrery's MCP tools
```

Writes and input sent to another pane go through Astromesh's confirmation gate: an agent cannot
confirm its own request.

## Usage

```
cargo install --git https://github.com/monaccode/astromesh-orrery --branch develop
orrery            # or: orrery -C <project dir>
```

Keys, `session.toml`, agent panes and the "needs you" rule are in [docs/usage.md](docs/usage.md).
Native agents need a provider API key or a local model; until core 0.76.0 is published, point
`[astromesh] core` at a local checkout of the core.

## Roadmap

| Phase | What ships |
|---|---|
| **v0: multiplexer** | PTY panes (claude, codex, shell), layout, sessions per project, "needs you" detection. Windows 11, macOS and Linux. |
| **v1: Astromesh inside** | astromeshd link, native agent panes, MCP workspace and pane tools, confirmation gate for MCP tools (a small core change), supervisor. |
| **v2: headless** | `orrery run --headless` for CI and small pods (Agents as a Service), container image. In pods only API keys or local models are used. |

## What Orrery will not do

- Use a Claude or ChatGPT subscription token from its own code. Subscriptions are only used by
  running the official CLI.
- Rewrite the agent loop in Rust: routing, memory, guardrails and traces stay in the core.
- Be an editor or an IDE.

## License

Apache-2.0. Part of the [Astromesh ecosystem](https://monaccode.github.io/astromesh/#ecosystem).
