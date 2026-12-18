//! Behaviour a terminal driver must get right, checked against real programs
//! (bash, vim, dialog, python3). Each case is one that broke an earlier
//! driver.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ptyd::keys;
use ptyd::pty::Spec;
use ptyd::session::{Op, Session};
use ptyd::wait::{self, Until};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ptyd-test-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn start(name: &str, command: &str) -> Arc<Session> {
    let dir = scratch(name);
    Session::start(name, Spec::shell(command, dir.clone(), vec![], 80, 24), dir.join("rec")).unwrap()
}

fn settle(s: &Session) -> wait::Outcome {
    wait::wait(s, &Until::Settle, Duration::from_secs(10)).unwrap()
}

fn until_text(s: &Session, text: &str) -> wait::Outcome {
    let out = wait::wait(s, &Until::Text { needle: text.into(), gone: false }, Duration::from_secs(10)).unwrap();
    assert!(out.met, "never saw {text:?}:\n{}", out.snapshot.text());
    out
}

fn key(spec: &str) -> Op {
    Op::Key(keys::parse(spec).unwrap())
}

fn text(t: &str) -> Op {
    Op::Text(t.into())
}

#[test]
fn ctrl_c_interrupts_the_foreground_job() {
    let s = start("ctrlc", "bash --norc -i");
    settle(&s);
    s.input(vec![text("sleep 30; echo FINISHED\n")]).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    s.input(vec![key("ctrl-c"), text("echo rc=$?\n")]).unwrap();
    let out = until_text(&s, "rc=");
    assert!(out.snapshot.text().contains("rc=130"), "{}", out.snapshot.text());
}

#[test]
fn programs_can_open_dev_tty() {
    let s = start("devtty", "exec 3</dev/tty && echo TTY-OK || echo TTY-FAIL; sleep 2");
    let out = wait::wait(&s, &Until::Regex { re: regex::Regex::new("TTY-(OK|FAIL)").unwrap(), gone: false }, Duration::from_secs(5)).unwrap();
    assert!(out.snapshot.text().contains("TTY-OK"), "{}", out.snapshot.text());
}

#[test]
fn arrows_follow_application_cursor_mode() {
    let dir = scratch("dialog");
    let pick = dir.join("pick");
    let command = format!("dialog --menu Pick 12 40 3 1 apple 2 banana 3 cherry 2>{}", pick.display());
    let s = Session::start("dialog", Spec::shell(&command, dir.clone(), vec![], 80, 24), dir.join("rec")).unwrap();
    let first = settle(&s);
    assert!(first.snapshot.modes.contains(&"app-cursor"));
    s.input(vec![key("down"), key("enter")]).unwrap();
    let out = wait::wait(&s, &Until::Exit, Duration::from_secs(5)).unwrap();
    assert_eq!(out.reason, "exit 0");
    assert_eq!(std::fs::read_to_string(pick).unwrap().trim(), "2");
}

#[test]
fn terminal_queries_get_answers() {
    let dir = scratch("queries");
    let script = dir.join("probe.py");
    std::fs::write(
        &script,
        r#"
import os, select, sys, termios, tty
fd = sys.stdin.fileno(); old = termios.tcgetattr(fd); tty.setraw(fd); got = []
for name, q in [("DA1", "\x1b[c"), ("CPR", "\x1b[6n"), ("DSR", "\x1b[5n"), ("XTVERSION", "\x1b[>0q"),
                ("OSC11", "\x1b]11;?\x1b\\"), ("DECRQM", "\x1b[?2026$p"), ("KITTY", "\x1b[?u")]:
    os.write(1, q.encode())
    r, _, _ = select.select([fd], [], [], 1.0)
    if r:
        os.read(fd, 1024); got.append(name)
termios.tcsetattr(fd, termios.TCSADRAIN, old)
print("\nANSWERED " + " ".join(got))
"#,
    )
    .unwrap();
    let command = format!("python3 {}", script.display());
    let s = Session::start("queries", Spec::shell(&command, dir.clone(), vec![], 80, 24), dir.join("rec")).unwrap();
    let out = until_text(&s, "ANSWERED");
    let line = out.snapshot.lines.iter().find(|l| l.starts_with("ANSWERED")).unwrap().clone();
    assert_eq!(line, "ANSWERED DA1 CPR DSR XTVERSION OSC11 DECRQM KITTY");
}

#[test]
fn output_drains_while_nobody_is_looking() {
    let dir = scratch("flood");
    let done = dir.join("done");
    let command = format!("seq 1 200000; touch {}; sleep 30", done.display());
    let s = Session::start("flood", Spec::shell(&command, dir.clone(), vec![], 80, 24), dir.join("rec")).unwrap();
    let start = Instant::now();
    while !done.exists() && start.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(done.exists(), "a 1.3 MB write did not finish in 10 s without a reader call");
    drop(s);
}

#[test]
fn leaving_vim_restores_the_shell_screen() {
    let s = start("vim", "bash --norc -i");
    settle(&s);
    s.input(vec![text("echo BEFORE-VIM\n")]).unwrap();
    until_text(&s, "BEFORE-VIM\n");
    s.input(vec![text("vim -u NONE\n")]).unwrap();
    let inside = settle(&s);
    assert!(inside.snapshot.modes.contains(&"alt-screen"), "{:?}", inside.snapshot.modes);
    s.input(vec![key("esc"), text(":q\n")]).unwrap();
    let out = wait::wait(&s, &Until::Foreground("bash".into()), Duration::from_secs(5)).unwrap();
    assert!(!out.snapshot.modes.contains(&"alt-screen"));
    assert!(out.snapshot.text().contains("BEFORE-VIM"), "{}", out.snapshot.text());
}

#[test]
fn settle_comes_back_fast_at_a_prompt() {
    let s = start("fast", "bash --norc -i");
    settle(&s);
    let t = Instant::now();
    s.input(vec![text("echo hi\n")]).unwrap();
    let out = settle(&s);
    assert!(out.met, "{}", out.reason);
    assert!(t.elapsed() < Duration::from_millis(600), "settle took {:?}", t.elapsed());
    assert!(out.reason.contains("waiting for input"), "{}", out.reason);
}

#[test]
fn settle_does_not_count_a_sleeping_job_as_idle() {
    let s = start("sleeping", "sleep 5");
    let out = wait::wait(&s, &Until::Settle, Duration::from_millis(700)).unwrap();
    assert!(!out.met);
    assert!(out.reason.contains("sleeping"), "{}", out.reason);
}

#[test]
fn an_argv_spec_runs_in_exactly_its_environment() {
    let dir = scratch("argv");
    let spec = Spec {
        argv: vec!["/bin/sh".into(), "-c".into(), "echo \"A=$A B=${B-unset} TERM=$TERM TMUX=${TMUX-unset}\"; sleep 5".into()],
        command: "env probe".into(),
        cwd: dir.clone(),
        base_env: Some(vec![("A".into(), "from-base".into()), ("PATH".into(), "/usr/bin:/bin".into()), ("TMUX".into(), "x".into())]),
        env: vec![],
        cols: 80,
        rows: 24,
    };
    // SAFETY: the test sets a variable the spawned program must not see.
    unsafe { std::env::set_var("B", "from-ptyd") };
    let s = Session::start("argv", spec, dir.join("rec")).unwrap();
    let out = until_text(&s, "A=");
    assert!(out.snapshot.text().contains("A=from-base B=unset TERM=xterm-256color TMUX=unset"), "{}", out.snapshot.text());
}

#[test]
fn quiet_counts_from_the_input_not_from_older_output() {
    let s = start("quiet", "bash --norc -i");
    settle(&s);
    std::thread::sleep(Duration::from_millis(300));
    s.input(vec![text("sleep 0.05; echo DONE-$((1+1))\n")]).unwrap();
    let out = wait::wait(&s, &Until::Quiet(Duration::from_millis(150)), Duration::from_secs(5)).unwrap();
    assert!(out.snapshot.text().contains("DONE-2"), "{}", out.snapshot.text());
}

#[test]
fn a_final_escape_has_landed_when_input_returns() {
    let s = start("esc", "vim -u DEFAULTS");
    settle(&s);
    s.input(vec![key("i"), text("typed"), key("esc")]).unwrap();
    let out = settle(&s);
    let shown = out.snapshot.text();
    assert!(!shown.contains("INSERT") && !shown.contains("^["), "{shown}");
    assert!(out.snapshot.cursor_visible, "{shown}");
}
