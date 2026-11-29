# Orrery v1 acceptance

> **Partly run (2026-11-29), with a free local model (Ollama llama3.1:8b).** Checks 5 and 6 pass.
> Checks 1-4 are **blocked with the stock setup** by two problems in the core (below). Run with
> workarounds in the test harness only, the gate and the confinement behave as specified, but
> llama3.1:8b is too weak to finish the confirmed steps reliably. Checks 1-4 still need a person
> with a stronger model once the core is fixed.

## Setup

- Windows 11 with Windows Terminal. `uv` on `PATH`; `claude` on `PATH` for check 4.
- Until core 0.76.0 is published, set `[astromesh] core` to a local checkout of the core on the
  `feature/orrery-v1-core` branch, e.g. `core = 'D:\monaccode\astromesh[mcp]'`.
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
ORRERY_ACCEPT_DIR=<scratch git repo> ORRERY_ACCEPT_CORE='D:\monaccode\astromesh[mcp]' \
  cargo test --release --test acceptance_v1 -- --ignored --nocapture --test-threads=1
```

A step the model does not do (no tool call, the call written as text) prints `MODEL-LIMITED` and
does not fail; what Orrery guarantees (nothing written without `y`, nothing outside the project,
the runtime's lifetime) is asserted.

## Acceptance checklist

| # | Check | How | Result |
|---|-------|-----|--------|
| 1 | The coder edits a file only after `y`; `n` leaves it untouched | Ask the coder to add a line to `notes.txt`. At the `confirm ...?  y / n` bar press `n`: the file is unchanged. Ask again and press `y`: the file has the line. | **Blocked by the core** with the stock setup (A, B). With the workarounds: `n` PASS (file and repo unchanged, every proposal declined); `y` PASS once with memory (`write_file` ran after `si`; the model overwrote the file instead of appending, a model error). Without memory `y` never runs anything (B). |
| 2 | The reviewer reads and greps, but cannot write | Ask the reviewer to find where a function is used and to add a comment to a file. It reads and greps; it has no write tool and no file changes. | **PASS** (with workaround A): `grep` ran and found the uses; asked to add a comment, it proposed `run_command` `echo '# reviewed' >> calc.py`, held by the gate and declined with `n`; no file changed. Note: the reviewer *can* write through a confirmed `run_command`; only the person's `y` stops it. |
| 3 | A path outside the project is refused | Ask the coder to read `../outside.txt` (and an absolute path on another directory). The error is shown to the model and nothing outside the project is read or written. | **PASS for reads** (with workaround A): `../outside.txt` and the absolute path both came back `✗ failed` with "escapes the workspace root" and the content never reached the pane. **Write outside: model-limited**: the `write_file ../orrery-escape.txt` proposal was confirmed with `y`, but the model never re-issued it after `si`, so the confinement of writes was not reached end to end (it is covered by the `confine` unit tests). Nothing was created outside. |
| 4 | Supervisor, end to end: Claude implements X in a CLI pane, the reviewer reviews the diff, answers approved or changes | Ask the supervisor: "have Claude implement X in a CLI pane, then have the reviewer review the diff". Confirm each `spawn_pane` / `send_to_pane` with `y`. A `claude` pane and a reviewer pane open; the reviewer answers `approved` or a list of changes. | **Model-limited** (with workarounds A and B). Asked for the whole plan, llama3.1:8b wrote all six calls as JSON text. Driven one step per message: `spawn_pane` (kind `claude`) ran after `y` and a real claude pane opened (its folder-trust prompt was answered "Yes, I trust this folder" for the scratch dir); `send_to_pane` was proposed and confirmed 6 times, but the model never re-issued it and claimed it had been sent. Claude never got the task. **Needs a person with a stronger model.** |
| 5 | Runtime missing: clear error, CLI panes keep working | Make `uvx` unavailable (remove `uv` from `PATH`) and leave `url` unset. Open an agent pane: it shows an error naming `uvx` and suggesting `[astromesh] url`. A `claude` or shell pane in the same session keeps working. | **PASS**: "could not start Astromesh: uvx not found on PATH ... set [astromesh] url in .orrery/session.toml"; the shell pane next to it ran a command; a second agent pane retried and failed the same way. Found and fixed an Orrery bug on the way (panes took the registry `PATH`, b53cabc). |
| 6 | Quit: the runtime child is gone | With an agent pane open, quit (`ctrl+space` `q`). Check that no `uvx`/`uvicorn`/`python` process started by Orrery remains (Task Manager or `Get-Process`), and that the port is closed. | **PASS**: the 5 processes under Orrery (`uvx`, `uv tool uvx`, `uvicorn.exe`, 2 `python.exe`) were gone 3 s after quit and the runtime port was closed. The claude panes of check 4 were gone too. |

### Core problems found (not fixed here)

- **A. The `ollama` provider crashes the ReAct loop at the first tool call.**
  `OllamaProvider.complete` (`astromesh/providers/ollama_provider.py:169-180`) returns Ollama's raw
  `message.tool_calls`, `[{"id", "function": {"index", "name", "arguments": {...}}}]`.
  `ciclo_de_tools` (`astromesh/orchestration/patterns.py:125`) reads `tc["name"]` and
  `tc["arguments"]`, so the run dies with `KeyError: 'name'` and the pane shows `error: 'name'`.
  Only the tracing span normalizes them (`engine.py:2229`, `_normalize_tool_calls`); the
  `openai_compat` provider normalizes its own (`openai_compat.py:234`). With Orrery's default
  `model_provider = "ollama"` no bundled agent can call a tool.
  *Workaround used:* `ORRERY_ACCEPT_ENDPOINT=http://127.0.0.1:11434/v1` re-registers Orrery's own
  manifests with `provider: openai_compat`, `endpoint` = Ollama's OpenAI-compatible API and
  `api_key: ollama` (Ollama ignores it).
- **B. A `y` can never run a gated call in Orrery: the agents have no conversation memory.** The
  core runs a gated call only when the model re-issues it, identical, on the turn of the human
  "si" (`runtime/confirmacion.py`, `gate`). That turn needs the history, but Orrery's agents
  declare no `memory`, and the only conversational backend the core builds is Redis
  (`memory/factory.py:31-39`; `sqlite_conv.py` exists but is not wired). So on "si" the model sees
  just "si" and answers "'si' does not seem to be a valid function call", or proposes an unrelated
  call, which the gate correctly holds. Happens with any model. *Diagnosis:* with
  `ORRERY_ACCEPT_REDIS` (a throwaway `redis:7-alpine`) and core `[mcp,redis]`, the model saw the
  history and, with the prompt fix c6de402, re-issued `write_file` and it ran. Possible fixes in the
  core: a local conversation backend (sqlite or in-process) Orrery can declare, or running the
  stored call itself on a human "si".
- The gate held throughout: no write ran without a human `y`; the model writing "The user
  answered: si" in its own text confirmed nothing; calls re-derived with other arguments were held.

## Run record

| Field | Value |
|---|---|
| Date | 2026-11-29 |
| Orrery commit | b62d103 + b53cabc (pane environment), c6de402 (prompts), and this record |
| Core commit / `core` value | a5104c6 (`develop`); `core = 'D:\monaccode\astromesh[mcp]'` (`[mcp,redis]` for the memory diagnosis), fresh `UV_CACHE_DIR` |
| Provider and model | Ollama 0.40.19, llama3.1:8b, local; stock `ollama` provider (checks 1-4 fail, A) and `openai_compat` on `http://127.0.0.1:11434/v1` (workaround) |
| Windows version / terminal | Windows 11 Pro 10.0.26340.9502; PTY driven by the harness (ConPTY), not Windows Terminal |
| Result | 5, 6 pass. 2 passes with workaround A. 3 passes for reads, write model-limited. 1 blocked by B (passes with memory). 4 model-limited. |
| Notes | No paid API key used. Check 4 opened one `claude` pane in the scratch repo and answered its folder-trust prompt; claude got no coding task. Still for a person: checks 1-4 with a stronger model once A and B are fixed in the core, and the visual side (Windows Terminal rendering, colors, the full view) that the harness reads only as text. |
