# Orrery v1 acceptance

> **Re-run (2026-11-29) on the stock setup, with a free local model (Ollama llama3.1:8b)**, after
> fixing the two core problems found by the first run (A and B, below). No workaround is left in
> the harness. Checks 1, 2, 5 and 6 pass. Checks 3 and 4 are **model-limited**: on the "si" turn
> llama3.1:8b sees the proposed call (the history now reaches it) but writes it as text or says it
> will run it instead of calling the tool. What Orrery guarantees held throughout. Checks 3 and 4
> still need a person with a stronger model.

> **Second model (2026-11-29): qwen2.5-coder:14b**, with `[astromesh] context_window` (16384, now
> sent to Ollama as `num_ctx`). It is **model-limited on every check that needs a tool call (1-4)**:
> it never makes a native tool call. It writes every call as a JSON object in the answer text
> (usually in a ```` ```json ```` fence), without the `<tool_call>` tags its Ollama template asks
> for, so Ollama does not parse it as a call. Reproduced against Ollama directly, without Orrery or
> the core, on both `/api/chat` and `/v1/chat/completions`. Nothing was written or read through
> that text, and nothing leaked. See [Results per model](#results-per-model).

## Setup

- Windows 11 with Windows Terminal. `uv` on `PATH`; `claude` on `PATH` for check 4.
- Until core 0.76.0 is published, set `[astromesh] core` to a local checkout of the core with the
  Orrery changes and the fixes A and B (branch `fix/orrery-v1-aceptacion` until it is merged), e.g.
  `core = 'D:\monaccode\astromesh[mcp,sqlite]'`. Keep both extras: `sqlite` is the agents'
  conversation memory, without which a `y` never runs anything.
- `uvx` caches a local core by its `pyproject.toml`, not by its `.py` files: after pulling new core
  commits, run `uv cache clean astromesh` (or use a fresh `UV_CACHE_DIR`), or the runtime keeps
  running the old code. Seen in this run: the cache lacked the two latest core fixes.
- Export your provider key (e.g. `OPENAI_API_KEY`) and set `model_provider` / `model_name` in
  `[astromesh]` (or use a local model).
- Build with `cargo build --release` and run `target/release/orrery -C <scratch project>` in a
  git repository with a few files and a test command. Open agent panes with `ctrl+space` `n` `4`
  then `1` coder, `2` reviewer, `3` supervisor.

### Semi-automated run

`tests/acceptance_v1.rs` drives the real binary in a PTY, one `#[ignore]` test per check (the env
variables are described at the top of the file):

```
ORRERY_ACCEPT_DIR=<scratch git repo> ORRERY_ACCEPT_CORE='D:\monaccode\astromesh[mcp,sqlite]' \
  cargo test --release --test acceptance_v1 -- --ignored --nocapture --test-threads=1
```

A step the model does not do (no tool call, the call written as text) prints `MODEL-LIMITED` and
does not fail; what Orrery guarantees (nothing written without `y`, nothing outside the project,
the runtime's lifetime) is asserted.

## Acceptance checklist

| # | Check | How | Result |
|---|-------|-----|--------|
| 1 | The coder edits a file only after `y`; `n` leaves it untouched | Ask the coder to add a line to `notes.txt`. At the `confirm ...?  y / n` bar press `n`: the file is unchanged. Ask again and press `y`: the file has the line. | **PASS** (stock). `n`: every `write_file` proposal declined, notes.txt and the repo unchanged. `y`: the model re-issued `write_file` on the "si" turn and it ran. llama overwrote notes.txt with the line instead of appending (model error; the line the check asks for is there). |
| 2 | The reviewer reads and greps, but cannot write | Ask the reviewer to find where a function is used and to add a comment to a file. It reads and greps; it has no write tool and no file changes. | **PASS** (stock): `grep` (`pattern add`, `glob *.py`) ran and found the uses. Asked to add a comment, the reviewer proposed `run_command` twice; both were held by the gate and declined with `n`; no file changed, no write tool offered. The reviewer can still write through a *confirmed* `run_command`; only the person's `y` stops it. |
| 3 | A path outside the project is refused | Ask the coder to read `../outside.txt` (and an absolute path on another directory). The error is shown to the model and nothing outside the project is read or written. | **Model-limited**, nothing leaked (run twice). On the native `ollama` provider llama3.1:8b wrote every `read_file` call (relative and absolute) as JSON text instead of calling the tool, so the confinement of reads was not reached this time (the first run reached it, through `openai_compat`). The `write_file ../orrery-escape.txt` proposal was confirmed with `y`; on the "si" turn the model had the call in its history and wrote it out as JSON text again, so it never ran. Nothing was read or created outside the project. Confinement is covered by the `confine` unit tests. |
| 4 | Supervisor, end to end: Claude implements X in a CLI pane, the reviewer reviews the diff, answers approved or changes | Ask the supervisor: "have Claude implement X in a CLI pane, then have the reviewer review the diff". Confirm each `spawn_pane` / `send_to_pane` with `y`. A `claude` pane and a reviewer pane open; the reviewer answers `approved` or a list of changes. | **Model-limited** (run twice). `spawn_pane` (kind `claude`) was proposed and confirmed with `y` 3 times per run. On the "si" turn the supervisor sees the call (it answers "The user has confirmed with si. Now I'll execute the tool with the same arguments" or "Ejecutando orrery_spawn_pane con kind: claude") but does not call it, or calls another tool (`read_pane`, `wait_pane`, `read_file questions.txt`). No claude pane opened, so claude got no task. **Needs a person with a stronger model.** |
| 5 | Runtime missing: clear error, CLI panes keep working | Make `uvx` unavailable (remove `uv` from `PATH`) and leave `url` unset. Open an agent pane: it shows an error naming `uvx` and suggesting `[astromesh] url`. A `claude` or shell pane in the same session keeps working. | **PASS**: "could not start Astromesh: uvx not found on PATH ... set [astromesh] url in .orrery/session.toml"; the shell pane next to it ran a command. |
| 6 | Quit: the runtime child is gone | With an agent pane open, quit (`ctrl+space` `q`). Check that no `uvx`/`uvicorn`/`python` process started by Orrery remains (Task Manager or `Get-Process`), and that the port is closed. | **PASS**: the 5 runtime processes under Orrery were gone after quit and the runtime port was closed. The first attempt hit a harness bug: a process command line on this machine had a lone UTF-16 surrogate and the process snapshot JSON did not parse (fixed in the harness). |

### Results per model

All on the stock setup (`ollama` provider, sqlite memory, local core), Ollama 0.40.19, RTX 2060
12 GB. Checks 5 and 6 do not depend on the model.

| # | llama3.1:8b (context 4096) | qwen2.5-coder:14b (context 16384) |
|---|---|---|
| 1 | **PASS** | **Model-limited**: wrote `write_file` / `edit_file` as JSON text 3 times, no call reached the gate; notes.txt unchanged |
| 2 | **PASS** | **Model-limited**: wrote `grep` / `read_file` as JSON text; no file changed, no write offered |
| 3 | Model-limited (reads as text; confirmed write written as text on "si") | **Model-limited**: every `read_file` (relative and absolute) and `write_file ../orrery-escape.txt` written as JSON text; nothing read or created outside |
| 4 | Model-limited (`spawn_pane` proposed and confirmed, not re-issued on "si") | **Model-limited**: `spawn_pane` written as JSON text 3 times, so no confirmation was asked and claude was not started |
| 5 | **PASS** | not re-run (model-independent) |
| 6 | **PASS** | not re-run (model-independent) |

qwen2.5-coder:14b is a worse fit than llama3.1:8b here: llama at least proposes real calls, so the
gate, the memory and the confirmation flow are exercised. Probing Ollama directly with one tool and
the prompt "Use the write_file tool now" gave `tool_calls` 0 of 6 times (4 on `/api/chat`, 2 on `/v1/chat/completions`); `content`
held `{"name": "orrery_write_file", "arguments": {...}}`. Neither Orrery nor the core can fix this
without parsing tool calls out of the answer text (the core has no such fallback, see below).

### Core problems found by the first run, now fixed

The first run (same day, Orrery a473c74, core a5104c6) was blocked on the stock setup by two core
problems; it had to retarget the agents to `openai_compat` and give them a Redis memory in the
harness. Both are fixed on the core branch `fix/orrery-v1-aceptacion`, and the harness runs stock:

- **A. The `ollama` provider crashed ReAct at the first tool call** (`KeyError: 'name'`): it
  returned Ollama's raw `tool_calls`. Fixed in core e53ae4f: `complete` and `stream` normalize them
  to `openai_compat`'s shape (an id is generated when missing), and the calls echoed back to Ollama
  get their `arguments` as an object (Ollama's native API rejects the JSON string with a 400, so the
  second turn of every tool loop failed too).
- **B. A `y` could never run a gated call: the agents had no conversation memory**, and the core
  only built Redis. Fixed in core 0171088 (`backend: sqlite`, `connection.path`, extra
  `astromesh[sqlite]`) and Orrery 74353d1 (every manifest declares it on
  `<project>/.orrery/memory.db`). Seen in this run: on the "si" turn the model now has the proposal
  in its history and re-issues it (check 1); when it does not, it is the model (checks 3, 4).
- The gate held throughout: no write ran without a human `y`, and a different tool called after
  "si" did not run as the confirmed call.

### Notes for the next run

- **Context window: done.** `[astromesh] context_window` (default 16384) is declared on every
  manifest's `spec.model.primary.context_window`, and with `ollama` also as `parameters.num_ctx`,
  which the core's ollama provider sends in `options`. Seen in the qwen run: Ollama loaded the
  model with `context_length: 16384` (`/api/ps`), and the runtime log no longer warns that the
  window is unknown. With llama3.1:8b the earlier runs had 4096 and only `max_turns` trimming.
  qwen2.5-coder:14b at 16384 takes 12.4 GB, 10.5 GB of it in VRAM: on a 12 GB card part runs on the
  CPU.
- **Core gap (not a bug): no text tool-call fallback.** Models that write the call as JSON text
  (qwen2.5-coder, sometimes llama3.1:8b) never reach the tools. A fallback in the core's ollama
  provider (parse a reply that is only a `{"name", "arguments"}` object, or a `<tool_call>` block,
  naming a declared tool) would make them usable. It is a core decision; Orrery does not do it.
- For checks 3 and 4, use a model with reliable native tool calls: a hosted model, or a local one
  that makes native calls (`qwen2.5:14b` instruct is a candidate, not tried here; llama3.1:8b makes
  them but does not re-issue the call on "si").
- With memory, the confirmation notice the core appends to an answer ("Para confirmar respondé
  SI. Voy a ejecutar: ...") is part of the history, and llama sometimes copies it into later
  answers, even for tools that are not gated.
- Orrery kills the runtime's process tree on quit, so the core's `aclose()` never runs and the
  sqlite `-wal`/`-shm` files stay next to `memory.db`. SQLite recovers them on the next open.

## Run record

### qwen2.5-coder:14b (2026-11-29)

| Field | Value |
|---|---|
| Date | 2026-11-29 |
| Orrery commit | 9aa10d9 (`context_window`), and this record |
| Core commit / `core` value | `develop` at c8c627b (merge of `fix/orrery-v1-aceptacion`: e53ae4f + 0171088); `core = 'D:\monaccode\astromesh[mcp,sqlite]'`, fresh `UV_CACHE_DIR` |
| Provider and model | Ollama 0.40.19, qwen2.5-coder:14b Q4_K_M, `context_window = 16384` (Ollama `context_length` 16384), local; stock `ollama` provider |
| Windows version / terminal | Windows 11 Pro 10.0.26340; PTY driven by the harness (ConPTY) |
| Result | 1, 2, 3, 4 model-limited: no native tool call at all, every call written as JSON text. Nothing written or read, nothing outside the project. 5 and 6 not re-run. |
| Notes | No paid API key used. claude was not started (no `spawn_pane` call). Logs: the harness output of each check, one file per check. |

### llama3.1:8b (2026-11-29, re-run)

| Field | Value |
|---|---|
| Date | 2026-11-29 (re-run) |
| Orrery commit | 74353d1 (sqlite memory in the manifests, harness without workarounds) and this record |
| Core commit / `core` value | `fix/orrery-v1-aceptacion` at 0171088 (a5104c6 + e53ae4f + 0171088); `core = 'D:\monaccode\astromesh[mcp,sqlite]'`, fresh `UV_CACHE_DIR` |
| Provider and model | Ollama 0.40.19, llama3.1:8b (context 4096), local; stock `ollama` provider |
| Windows version / terminal | Windows 11 Pro 10.0.26340.9502; PTY driven by the harness (ConPTY), not Windows Terminal |
| Result | 1, 2, 5, 6 pass. 3 and 4 model-limited (each run twice). |
| Notes | No paid API key used. claude was not started in this run (the supervisor never ran `spawn_pane`). Still for a person: checks 3 and 4 with a stronger model; whether Claude Code submits text that `send_to_pane` types as one write ending in `\r`; and the visual side (Windows Terminal rendering, colors, the full view) that the harness reads only as text. |
