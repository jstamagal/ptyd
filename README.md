# ptyd

Drive any terminal program from an agent, over MCP. Built for agents that
spend hours poking at a CLI or TUI to find the bugs a test suite never sees.

- **A real terminal.** Each session is a PTY whose program leads its own
  session with the PTY as controlling terminal, so ^C, ^Z, job control,
  `/dev/tty` and password prompts behave as they do for a person. A thread
  drains output all the time, so a program never stalls waiting for the agent.
- **Ghostty's emulator.** [libghostty-vt](https://github.com/ghostty-org/ghostty)
  parses the output and answers terminal queries (DA, CPR, DSR, XTVERSION,
  OSC 10/11, DECRQM, kitty keyboard, size reports). The alternate screen,
  synchronized output, wide characters and scrollback work.
- **Input by meaning.** Text is typed literally. Keys are chords (`ctrl-r`,
  `shift-tab`, `alt-enter`, `f5`) encoded for whatever mode the program has
  on: application cursor keys, modifyOtherKeys, kitty flags. Paste is
  bracketed when the program asks for it. Clicks and wheel go by cell or by
  text on screen.
- **No guessed sleeps.** "Settled" means no output for a quiet window, no open
  synchronized-output frame, and every thread in the foreground group asleep
  in an input wait (wchan `do_select`, `do_sys_poll`, `do_epoll_wait`,
  `wait_woken`, and a read syscall, not a write) with CPU time flat. Every
  result says why the wait ended. Other waits: text, regex, gone, exit,
  foreground program, quiet.
- **Screens a model can read.** Numbered rows, a status line (foreground
  program, size, cursor, modes, title, why the wait ended), *highlights* (text
  whose background stands out from all around it: the selected item, the
  focused button), *styles* (coloured and bold text grouped by style), and
  diffs after each action.
- **Screenshots.** A PNG of the emulator grid with a real font: colours, bold,
  underline, wide characters, the cursor.
- **Recordings.** Every session writes an asciicast v2
  (`asciinema play ~/.local/state/ptyd/sessions/<session>/session.cast`) and
  keeps its screenshots next to it.

## Tools

| Tool | Does |
|---|---|
| `term_start` | Run a command in a new session; return the screen once it waits for input. |
| `term_do` | Text, keys, paste, click, scroll, resize, signal, pause, in order; then wait and return what changed. |
| `term_wait` | Wait for settle, text, regex, exit, a foreground program, or quiet. |
| `term_view` | The screen now, a diff, or scrollback with a regex filter. |
| `term_screenshot` | PNG of the screen. |
| `term_list` | Sessions, their foreground program and recording directory. |
| `term_stop` | Signal and forget a session; the recording stays. |

## Without MCP

`ptyd session` drives one session over JSON lines on stdin/stdout: the first
line starts it (`{"start": {"argv": [...], "cwd", "dir", ...}}`), then `do`,
`wait`, `view`, `screenshot`, `status` and `stop` take the same arguments as
the tools; each request gets one reply line `{"ok", "text", "exit"}`. End of
input stops the session. The protocol is documented in `src/stdio.rs`.

The crate without its default `mcp` feature is the engine alone. js builds it
that way as its terminal engine (`js-term`, behind js's `terminal_session`
and `terminal_snapshot` tools).

## Install

```sh
just install          # builds release, installs ~/.local/bin/ptyd
claude mcp add --scope user ptyd -- ~/.local/bin/ptyd mcp
```

Building needs Zig 0.15.2 (Ghostty pins it); the justfile puts
`~/.local/share/zig/zig-x86_64-linux-0.15.2` first on `PATH`. Linux only: the
settle check reads `/proc`.

## Tests

`just test` runs the key parser tests, `tests/stdio.rs` (the JSON-lines
mode end to end) and `tests/terminal.rs`, which drives
bash, vim, dialog and python3 through the cases that broke earlier drivers:
^C reaching the foreground job, `/dev/tty`, arrows in application cursor mode,
terminal query answers, output draining with nobody reading, leaving vim
restoring the shell screen, settle speed, and a sleeping job not counting as
idle.
