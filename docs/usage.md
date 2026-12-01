# Using Orrery

Orrery is a console multiplexer: several coding-agent CLIs (or shells) side by side in one
terminal, with a session saved per project. v1 adds Astromesh agent panes (see below). Windows 11,
macOS and Linux are supported; Windows 11 is where the acceptance is run
([v0](v0-acceptance.md), [v1](v1-acceptance.md)).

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
| `n` | New pane in the current tab; then `1` claude, `2` codex, `3` shell, `4` Astromesh agent (any other key cancels) |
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

## Astromesh agent panes (v1)

An agent pane is a chat with a native Astromesh agent. Its model comes from the Astromesh core's
providers, not from a CLI subscription: **native agents need a provider API key or a local model**
(for example Ollama). Orrery never uses a CLI's credentials.

Open one with the leader, then `n`, `4`, and `1` coder, `2` reviewer or `3` supervisor. Type your
message and press Enter. The first agent pane starts Orrery's local MCP server and the runtime; the
pane shows "starting Astromesh..." meanwhile (the first `uvx` run installs the core, so it can take
a while), and the rest of Orrery keeps working. If it fails, the pane shows the error with the tail
of `.orrery/astromesh.log`, and the next agent pane tries again.

### The `[astromesh]` section

```toml
[astromesh]
url = "http://127.0.0.1:8000"          # optional: use a running runtime instead of starting one
core = "astromesh[mcp,sqlite]==0.76.0" # what `uvx --from` installs: a package spec or a local path
model_provider = "ollama"              # provider of every bundled agent
model_name = "llama3.1:8b"             # model of every bundled agent
context_window = 16384                 # the model's context window, in tokens
```

- With `url` (or the `ASTROMESH_URL` environment variable) Orrery uses that runtime. Without it,
  Orrery runs `uvx --from <core> uvicorn astromesh.api.main:app` on a free port of `127.0.0.1`,
  writes its output to `.orrery/astromesh.log` and stops it when you quit. `uv` must be on `PATH`.
  That runtime reads its config from `.orrery/runtime-config/`, an empty tree Orrery recreates on
  every start, so the only agents it runs are Orrery's.
- `url` must be `http://` on `127.0.0.1`, `[::1]` or `localhost`; any other host is refused with
  an error naming it. Every run hands the runtime the MCP server's token, and with it the project's
  files and shell, so Orrery only talks to a runtime on the same machine.
- **Until 0.76.0 is published**, the default `core` cannot be installed. Set `core` to a local
  checkout of the Astromesh core that has the Orrery changes (for example `core = 'D:\monaccode\astromesh[mcp,sqlite]'`),
  or set `url` to a runtime you already run, started with `ASTROMESH_MCP_ALLOW_LOOPBACK=1`.
- The `sqlite` extra is the agents' conversation memory. Orrery declares it in every manifest it
  registers, in one file, `.orrery/memory.db` (each pane is its own session). Without it the
  runtime runs the agents with no history: on your `y` the model no longer sees the call it
  proposed, so nothing runs. A custom `core` must keep both extras.
- `context_window` is declared on every agent's model (`spec.model.primary.context_window`): the
  core cannot tell a local model's window, and with it trims the conversation history to fit
  instead of only by turn count. With `model_provider = "ollama"` Orrery also sends it as
  `parameters.num_ctx`, the context Ollama loads the model with: Ollama's own default is 4096
  tokens and it cuts a longer prompt without a word, so an agent would lose the start of its
  instructions or of the conversation. A bigger window uses more memory on the GPU (Ollama
  offloads to the CPU, slower, when it does not fit); lower it on a small GPU, raise it for a model
  and a machine that take it. For a hosted model set it to the model's real window.
- Provider keys are read by the runtime from its environment (for example `OPENAI_API_KEY`), so
  export them before starting Orrery. Nothing is written to `session.toml`.
- `ASTROMESH_MCP_ALLOW_LOOPBACK=1` lets the runtime call MCP servers on `127.0.0.1`/`::1`, which
  Orrery's own MCP server needs. Orrery sets it on the runtime it starts. Set it by hand **only on a
  single-user local runtime**, never on a shared or multi-tenant one.

> **Trust.** A `.orrery/session.toml` can name a `core` package that `uvx` installs and runs, a
> loopback `url` the agents talk to, and command panes. Treat a checked-in `session.toml` like any script in
> the repository: read it before you open the project in Orrery.

### Confirmations

Every tool that writes waits for you. When the agent asks for one, the pane shows the whole call
above the input line: a bar, then one row per argument (`path`, `cwd`, `command` and `id` first, the
others alphabetically):

```
confirm write_file?  y / n
  "path": src/main.rs
  "content": fn main() {}\n
```

Press a lone `y` to confirm or a lone `n` to decline. Keys that arrive in one burst (a paste, fast
typing) or a repeated key are text, not an answer. Text another agent injects into the pane
(`send_to_pane`) is sent as `origen: agente` and can never confirm: an agent cannot approve its own
request. Without a pending call, `y` and `n` are typed normally.

The call is shown in ASCII: every character outside printable ASCII (accents, emoji, CJK,
control characters, combining marks, bidi and zero-width characters) appears as `\u{XXXX}`, so
what you read is exactly what runs and nothing can overflow or hide in a row. A value too long for
its row is cut to `head...[N chars hidden]...tail`. Then, or when the rows do not fit in the pane,
the bar says `call too long to show - press v to view, n to decline` and a lone `y` does nothing:
you cannot confirm what you could not see. `v` opens the call, pretty-printed and whole, over the
tab; scroll it with the arrows, PgUp/PgDn, Home and End. `n`/Esc decline at any time; `y` confirms
only once every row of the call has been on screen at the current size (until then the footer
says `scroll through the whole call to confirm (y)` and `y` jumps to the first row not seen yet).
Resizing the terminal starts the count again.

### Bundled agents

| Agent | Can do without asking | Waits for your `y` |
|---|---|---|
| `orrery-coder` | `read_file`, `list_files`, `grep` | `write_file`, `edit_file`, `run_command` |
| `orrery-reviewer` | `read_file`, `list_files`, `grep`; never edits files | `run_command` (read-only commands such as `git diff` or tests) |
| `orrery-supervisor` | `list_panes`, `read_pane`, `wait_pane`, `read_file`, `grep` | `send_to_pane`, `spawn_pane` |

The workspace tools are confined to the project directory: a path that resolves outside it (after
`..` and symlinks) is refused, and `run_command` runs only inside it. The pane tools let the
supervisor open panes (`claude`, `codex`, `shell` or an agent), send them text, read their screen
and wait for them, so one task can be split as "Claude implements, the reviewer reviews". The MCP
server binds `127.0.0.1` on a random port and requires a random per-run token.
