// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The one child of the agent, and the processes that the child leaves. The
//! agent is process 1 of its container, so it is the parent of each process
//! that lost its own.

use std::collections::BTreeMap;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus};

pub type Pid = libc::pid_t;

/// Start `argv` with `env` added to the environment of this process. The
/// key of the container stays with the agent.
pub fn start(argv: &[String], env: &BTreeMap<String, String>) -> io::Result<Pid> {
    let (program, arguments) = argv
        .split_first()
        .ok_or_else(|| io::Error::other("the command is empty"))?;
    let child = Command::new(program)
        .args(arguments)
        .env_remove(wire::KEY_ENV)
        .envs(env)
        .spawn()?;
    let pid = Pid::try_from(child.id()).map_err(io::Error::other)?;
    // `wait` collects it, as each other process.
    drop(child);
    Ok(pid)
}

/// Collect each process that ended.
pub fn collect() {
    // SAFETY: waitpid with no status. 0: no process ended. -1: this process
    // has no child.
    while unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } > 0 {}
}

/// Collect each process at its end, until `child` is the one. Its status.
pub fn wait(child: Pid) -> io::Result<ExitStatus> {
    loop {
        let mut status = 0;
        // SAFETY: waitpid writes one integer.
        let pid = unsafe { libc::waitpid(-1, &raw mut status, 0) };
        if pid == child {
            return Ok(ExitStatus::from_raw(status));
        }
        if pid < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

fn signal(pid: Pid, signal: libc::c_int) {
    // SAFETY: kill takes two integers. The process can be gone already.
    unsafe { libc::kill(pid, signal) };
}

/// Process 1 ends each other process of its container, so nothing of a
/// child that is gone stays.
pub fn sweep() {
    if std::process::id() == 1 {
        signal(-1, libc::SIGKILL);
        // SAFETY: waitpid with no status. It blocks until a child ends and
        // fails when no child is left.
        while unsafe { libc::waitpid(-1, std::ptr::null_mut(), 0) } > 0 {}
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    const POLL: Duration = Duration::from_millis(20);

    fn shell(script: &str) -> Pid {
        let argv = ["/bin/sh", "-c", script].map(str::to_string);
        start(&argv, &BTreeMap::new()).unwrap()
    }

    fn gone(pid: Pid) -> bool {
        // SAFETY: kill with signal 0 only asks if the process is there.
        unsafe { libc::kill(pid, 0) == -1 }
    }

    fn until_gone(pid: Pid) {
        let begin = Instant::now();
        while !gone(pid) && begin.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(POLL);
        }
    }

    // One test: `wait` and `collect` take each child of the test process.
    #[test]
    fn a_child_starts_and_ends() {
        start(&[], &BTreeMap::new()).unwrap_err();
        start(&["/no/such/program".to_string()], &BTreeMap::new()).unwrap_err();

        let env = BTreeMap::from([("CODE".to_string(), "7".to_string())]);
        let argv = ["/bin/sh", "-c", "exit $CODE"].map(str::to_string);
        let child = start(&argv, &env).unwrap();
        assert_eq!(wait(child).unwrap().code(), Some(7));

        // Another process that ends is collected and is not the child: the
        // child ends only after it.
        let (other, child) = (shell("exit 3"), shell("exec sleep 600"));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                until_gone(other);
                signal(child, libc::SIGKILL);
            });
            assert_eq!(wait(child).unwrap().signal(), Some(libc::SIGKILL));
        });
        assert!(gone(other), "collected");
        // No child is left to wait for.
        assert_eq!(wait(child).unwrap_err().raw_os_error(), Some(libc::ECHILD));

        let ended = shell("exit 3");
        let begin = Instant::now();
        while !gone(ended) && begin.elapsed() < Duration::from_secs(30) {
            collect();
            std::thread::sleep(POLL);
        }
        assert!(gone(ended), "collected");
    }
}
