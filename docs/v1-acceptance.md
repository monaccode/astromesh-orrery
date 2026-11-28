# Orrery v1 acceptance

> **Needs you.** This checklist runs against a real model: it needs your provider API key (or a
> local model such as Ollama) and your OK to spend on it. It has **not been run yet**.

## Setup

- Windows 11 with Windows Terminal. `uv` on `PATH`; `claude` on `PATH` for check 4.
- Until core 0.76.0 is published, set `[astromesh] core` to a local checkout of the core on the
  `feature/orrery-v1-core` branch, e.g. `core = 'D:\monaccode\astromesh[mcp]'`.
- Export your provider key (e.g. `OPENAI_API_KEY`) and set `model_provider` / `model_name` in
  `[astromesh]` (or use a local model).
- Build with `cargo build --release` and run `target/release/orrery -C <scratch project>` in a
  git repository with a few files and a test command. Open agent panes with `ctrl+space` `n` `4`
  then `1` coder, `2` reviewer, `3` supervisor.

## Acceptance checklist

| # | Check | How | Result |
|---|-------|-----|--------|
| 1 | The coder edits a file only after `y`; `n` leaves it untouched | Ask the coder to add a line to `notes.txt`. At the `confirm ...?  y / n` bar press `n`: the file is unchanged. Ask again and press `y`: the file has the line. | |
| 2 | The reviewer reads and greps, but cannot write | Ask the reviewer to find where a function is used and to add a comment to a file. It reads and greps; it has no write tool and no file changes. | |
| 3 | A path outside the project is refused | Ask the coder to read `../outside.txt` (and an absolute path on another directory). The error is shown to the model and nothing outside the project is read or written. | |
| 4 | Supervisor, end to end: Claude implements X in a CLI pane, the reviewer reviews the diff, answers approved or changes | Ask the supervisor: "have Claude implement X in a CLI pane, then have the reviewer review the diff". Confirm each `spawn_pane` / `send_to_pane` with `y`. A `claude` pane and a reviewer pane open; the reviewer answers `approved` or a list of changes. | |
| 5 | Runtime missing: clear error, CLI panes keep working | Make `uvx` unavailable (remove `uv` from `PATH`) and leave `url` unset. Open an agent pane: it shows an error naming `uvx` and suggesting `[astromesh] url`. A `claude` or shell pane in the same session keeps working. | |
| 6 | Quit: the runtime child is gone | With an agent pane open, quit (`ctrl+space` `q`). Check that no `uvx`/`uvicorn`/`python` process started by Orrery remains (Task Manager or `Get-Process`), and that the port is closed. | |

## Run record

| Field | Value |
|---|---|
| Date | |
| Orrery commit | |
| Core commit / `core` value | |
| Provider and model | |
| Windows version / terminal | |
| Result | |
| Notes | |
