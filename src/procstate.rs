//! What the foreground process group of a PTY is doing, read from /proc.
//!
//! `tcgetpgrp` on the master gives the foreground group. Every thread of every
//! process in that group is classified by its scheduler state and wchan:
//! running or in disk wait is busy; asleep in a select/poll/epoll/tty-read
//! wait is waiting for input (unless the syscall is a write, which means it is
//! blocked on output); asleep anywhere else is sleeping. Threads parked
//! on a futex count as neither, since language runtimes park idle workers.

use std::collections::HashSet;
use std::fs;
use std::os::fd::{AsFd, OwnedFd};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    Input,
    Busy,
    Sleeping,
}

impl Activity {
    pub fn as_str(self) -> &'static str {
        match self {
            Activity::Input => "waiting for input",
            Activity::Busy => "busy",
            Activity::Sleeping => "sleeping",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Foreground {
    pub pgrp: i32,
    /// The newest process in the group: `bash -c 'dialog ...'` reports dialog.
    pub pid: i32,
    pub comm: String,
    pub activity: Activity,
    /// The wchan that decided `activity` (empty for busy).
    pub wchan: String,
    /// utime + stime of every process in the group, in clock ticks.
    pub cpu_ticks: u64,
}

const INPUT_WCHANS: &[&str] = &[
    "poll_schedule_timeout",
    "do_select",
    "core_sys_select",
    "do_pselect",
    "do_sys_poll",
    "do_poll",
    "do_epoll_wait",
    "ep_poll",
    "wait_woken",
    "n_tty_read",
    "tty_read",
];

/// x86_64 syscall numbers that mean the thread is blocked writing (output a
/// full PTY is not draining), not waiting for input: write, pwrite64, writev,
/// pwritev, sendto, sendmsg.
const WRITE_SYSCALLS: &[u32] = &[1, 18, 20, 296, 44, 46];

fn syscall_number(task: &std::path::Path) -> Option<u32> {
    fs::read_to_string(task.join("syscall")).ok()?.split_whitespace().next()?.parse().ok()
}

struct Stat {
    state: char,
    pgrp: i32,
    cpu: u64,
    start: u64,
}

fn read_stat(path: &str) -> Option<Stat> {
    let text = fs::read_to_string(path).ok()?;
    let after = text.rsplit_once(')')?.1;
    let fields: Vec<&str> = after.split_whitespace().collect();
    Some(Stat {
        state: fields.first()?.chars().next()?,
        pgrp: fields.get(2)?.parse().ok()?,
        cpu: fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?,
        start: fields.get(19)?.parse().ok()?,
    })
}

/// The leader and every descendant, found through /proc/<pid>/task/*/children.
fn tree(leader: i32) -> Vec<i32> {
    let mut seen = HashSet::new();
    let mut stack = vec![leader];
    let mut out = Vec::new();
    while let Some(pid) = stack.pop() {
        if !seen.insert(pid) {
            continue;
        }
        out.push(pid);
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else { continue };
        for task in tasks.flatten() {
            if let Ok(children) = fs::read_to_string(task.path().join("children")) {
                stack.extend(children.split_whitespace().filter_map(|c| c.parse::<i32>().ok()));
            }
        }
    }
    out
}

/// The PTY's foreground process group. `None` once the session has no
/// foreground group: the kernel then reports 0, and signalling group 0 would
/// hit ptyd's own group.
pub fn foreground_pgrp(master: &OwnedFd) -> Option<i32> {
    let pgrp = nix::unistd::tcgetpgrp(master.as_fd()).ok()?.as_raw();
    (pgrp > 1 && pgrp != nix::unistd::getpgrp().as_raw()).then_some(pgrp)
}

pub fn foreground(master: &OwnedFd, leader: i32) -> Option<Foreground> {
    let pgrp = foreground_pgrp(master)?;
    let mut members: Vec<(u64, i32)> = tree(leader)
        .into_iter()
        .filter_map(|pid| {
            let stat = read_stat(&format!("/proc/{pid}/stat"))?;
            (stat.pgrp == pgrp && stat.state != 'Z').then_some((stat.start, pid))
        })
        .collect();
    members.sort_unstable();
    let pid = members.last()?.1;
    let members: Vec<i32> = members.into_iter().map(|(_, pid)| pid).collect();
    let comm = fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|c| c.trim().to_string())
        .unwrap_or_default();

    let mut busy = false;
    let mut input_wchan = None;
    let mut other_wchan = None;
    let mut cpu_ticks = 0;
    for member in &members {
        if let Some(stat) = read_stat(&format!("/proc/{member}/stat")) {
            cpu_ticks += stat.cpu;
        }
        let Ok(tasks) = fs::read_dir(format!("/proc/{member}/task")) else { continue };
        for task in tasks.flatten() {
            let path = task.path();
            let Some(stat) = read_stat(&path.join("stat").to_string_lossy()) else { continue };
            match stat.state {
                'R' | 'D' => busy = true,
                'Z' | 'X' | 'x' => {}
                _ => {
                    let wchan = fs::read_to_string(path.join("wchan")).unwrap_or_default();
                    let wchan = wchan.trim();
                    // Compilers rename symbols per kernel build: foo.constprop.0, foo.isra.0.
                    let symbol = wchan.split('.').next().unwrap_or(wchan);
                    if INPUT_WCHANS.contains(&symbol) {
                        if syscall_number(&path).is_some_and(|n| WRITE_SYSCALLS.contains(&n)) {
                            busy = true;
                            continue;
                        }
                        input_wchan.get_or_insert_with(|| wchan.to_string());
                    } else if !wchan.starts_with("futex") && !wchan.is_empty() && wchan != "0" {
                        other_wchan.get_or_insert_with(|| wchan.to_string());
                    }
                }
            }
        }
    }
    let (activity, wchan) = if busy {
        (Activity::Busy, String::new())
    } else if let Some(w) = input_wchan {
        (Activity::Input, w)
    } else {
        (Activity::Sleeping, other_wchan.unwrap_or_default())
    };
    Some(Foreground { pgrp, pid, comm, activity, wchan, cpu_ticks })
}
