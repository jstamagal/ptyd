# AGENTS.md

ptyd is a Rust MCP server that drives terminal programs. Owner: John
Stamagal. One machine (Linux), no other users.

## Build

- `just build`, `just test`, `just lint`, `just install`. Use `just`: it puts
  Zig 0.15.2 on `PATH`, which Ghostty's build requires; the system Zig is
  newer and refuses.
- `.cargo/config.toml` forces Ghostty's Zig build to ReleaseFast; a Debug
  Ghostty parses output about 100x slower.
- Run tests in their own session (`setsid -w cargo test`) when touching
  anything that signals process groups: a bad `killpg` takes the caller's
  shell with it.

## Layout

- `src/pty.rs` spawns on a PTY (setsid + TIOCSCTTY).
- `src/session.rs` is the per-session thread: Ghostty terminal (`!Send`, so
  it never leaves that thread), PTY I/O, query answers, input encoding,
  asciicast, snapshots.
- `src/procstate.rs` reads the foreground group's state from `/proc`.
- `src/wait.rs` is settle and the other waits.
- `src/view.rs` is the text a model reads; `src/render.rs` the PNG.
- `src/tool.rs` is what the tools do (arguments, steps, views,
  screenshots), whatever carries them.
- `src/server.rs` is the MCP tools; their descriptions and the server
  instructions are what a model sees. It and the `ptyd` binary are the
  `mcp` feature (default).
- `src/stdio.rs` is one session over JSON lines (`ptyd session`). js builds
  this crate without `mcp` as its terminal engine (`js-term`, js's
  `rust/term`, pinned by js's Cargo.lock): a change to the protocol is a
  change to js's `js/toolkit/terminal.py` too.
- `tests/terminal.rs` runs real programs; it needs bash, vim, dialog, python3.
  `tests/stdio.rs` drives the JSON-lines mode.

## Rules

- Never signal group 0 or ptyd's own group. `procstate::foreground_pgrp`
  filters those; go through it.
- Tests pin behaviour, not wording.
