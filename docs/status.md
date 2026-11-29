# Where Orrery stands (2026-11-29)

A handoff note: read this first to pick the work up again.

## Released

- **v0.0.1** (tag `v0.0.1`, `main`): the multiplexer. PTY panes for `claude`, `codex` and shells, tabs,
  leader key, per-project sessions, "needs you" detection. Accepted on Windows 11
  ([v0-acceptance.md](v0-acceptance.md)).

## Done, not released: v1 (Astromesh inside)

- **Orrery:** `develop` at `3286655`. Native Astromesh agent panes (`ctrl+space n 4`, then 1 coder,
  2 reviewer, 3 supervisor). Also a localhost MCP server with workspace and pane tools (`src/mcp/`),
  the runtime link and bundled agents (`src/runtime.rs`, `src/agents/`), and a human confirmation for
  every write (`src/agent_pane.rs`).
- **Core** (`monaccode/astromesh` `develop`, PRs #66 and #67) has the parts v1 needs:
  - `confirm` on `type: mcp` tools;
  - `connections` and `pendiente` on the agent WebSocket;
  - opt-in loopback for MCP (`ASTROMESH_MCP_ALLOW_LOOPBACK=1`);
  - sqlite conversational memory;
  - Ollama tool calls.
- **Reviews:** every task was reviewed, plus a whole-branch review. The confirmation bar took four
  rounds: it shows the call in ASCII only, and `y` confirms only after every row was drawn.
- **Acceptance** ([v1-acceptance.md](v1-acceptance.md)) ran with local models through Ollama, at no cost:

  | # | Check | Result |
  |---|---|---|
  | 1 | Coder edits only after `y` | pass |
  | 2 | Reviewer cannot write | pass |
  | 3 | Paths outside the project | model-limited, nothing leaked |
  | 4 | Supervisor: Claude implements, reviewer reviews | partial: Claude implements, but the supervisor model never hands the diff to the reviewer |
  | 5 | Runtime missing | pass |
  | 6 | Quit leaves no runtime process | pass |

  `qwen2.5:14b` is the best local model for tool calls. `llama3.1:8b` is weaker, and
  `qwen2.5-coder:14b` is unusable because it writes calls as text.

## Blocked: GitHub Actions

The monaccode Actions budget ($70, `prevent_further_usage: true`) has been exhausted since
2026-11-26. Every run ends in `startup_failure` / "account locked due to a billing issue", public
repos included. Because of that:

- PyPI publishing (`astromesh` is published by a tag-triggered workflow) cannot run.
- CI for this repo has never run on Linux or macOS. The unix-only code (process-group kill,
  KillSwitch tests) was only built once in a Linux Docker container during Task 7.
- The docs site (`docs.yml`) is not deployed.

## Ready to publish once Actions runs

1. **Core 0.76.0:** PR monaccode/astromesh#68 (`release/0.76.0`). Merge it into `develop`, open a PR
   from `develop` to `main` and merge it, then create the annotated tag `v0.76.0` on `main` and push
   it. Pushing the tag publishes to PyPI.
2. **Orrery 0.1.0:** branch `release/0.1.0` (`b4cc6a4`). Merge it into `develop` and `main`, then tag
   `v0.1.0`. Do this only after step 1, because `[astromesh] core` defaults to
   `astromesh[mcp,sqlite]==0.76.0`.
3. **Docs site:** open a PR from `develop` to `main` in `monaccode/astromesh` (the Orrery page
   already says v1 is on develop, PR #69). Update the ecosystem entry to 0.1.0 after step 2.
4. Re-run CI on Windows, Linux and macOS and fix whatever the unix runners show.

## Still open

- **Check 4 with a hosted model.** It needs an API key the user sets in their own shell, plus their
  OK to spend; `gpt-4o-mini` is estimated at under US$1. Run `tests/acceptance_v1.rs` with
  `model_provider`/`model_name` set to that model.
- **Flaky e2e test:** `e2e_agent_pane_chats_and_confirms_through_orrery` sometimes misses the leader
  key under ConPTY. It also fails on older commits, so it predates v1.
- **Deferred minors** from the reviews, none blocking:
  - TOCTOU between path confinement and file open;
  - a symlink or junction to a UNC share planted inside the repo;
  - the reviewer can write through a confirmed `run_command`;
  - the input line counts chars instead of columns;
  - per-tick O(waits × panes) work.
- **v2** (headless mode for CI and pods) is not planned yet.

## How to resume locally

- Until 0.76.0 is on PyPI, set this in the project's `.orrery/session.toml`:
  ```toml
  [astromesh]
  core = 'D:\monaccode\astromesh[mcp,sqlite]'
  model_provider = "ollama"
  model_name = "qwen2.5:14b"
  ```
- After pulling core changes, run `uv cache clean astromesh` so `uvx` rebuilds it.
- Ollama runs on `127.0.0.1:11434` with `llama3.1:8b`, `qwen2.5:14b` and `qwen2.5-coder:14b`
  pulled. The GPU is an RTX 2060 with 12 GB.
- To run the acceptance:
  `ORRERY_ACCEPT_DIR=<scratch git repo> cargo test --test acceptance_v1 -- --ignored --nocapture`.
  Read the env vars at the top of `tests/acceptance_v1.rs` first.
- Plans and design: `monaccode/astromesh`
  `docs/superpowers/specs/2026-11-27-orrery-design.md`, `docs/superpowers/plans/2026-11-27-orrery-v0-multiplexer.md`
  and `docs/superpowers/plans/2026-11-27-orrery-v1-astromesh.md`.
