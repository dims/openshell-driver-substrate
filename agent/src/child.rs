// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The one child of the agent, and the processes that the child leaves. The
//! agent is process 1 of its container, so it is the parent of each process
//! that lost its own. One thread starts, signals and collects: a process
//! that it signals is one that it has not collected.

use std::collections::BTreeMap;
use std::io;
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

pub type Pid = libc::pid_t;

const POLL: Duration = Duration::from_millis(20);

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
    // `collect` waits for it, as for each other process.
    drop(child);
    Ok(pid)
}

/// Collect each process that ended. The result is the status of `child`,
/// when it is one of them.
pub fn collect(child: Option<Pid>) -> Option<ExitStatus> {
    let mut ended = None;
    loop {
        let mut status = 0;
        // SAFETY: waitpid writes one integer.
        let pid = unsafe { libc::waitpid(-1, &raw mut status, libc::WNOHANG) };
        // 0: no process ended. -1: this process has no child.
        if pid <= 0 {
            return ended;
        }
        if Some(pid) == child {
            ended = Some(ExitStatus::from_raw(status));
        }
    }
}

fn signal(pid: Pid, signal: libc::c_int) {
    // SAFETY: kill takes two integers. The process can be gone already.
    unsafe { libc::kill(pid, signal) };
}

/// End `child`: SIGTERM, and SIGKILL after `grace`.
pub fn stop(child: Pid, grace: Duration) {
    signal(child, libc::SIGTERM);
    let limit = Instant::now() + grace;
    let mut killed = false;
    // SAFETY: waitpid with no status. 0 says that the child runs.
    while unsafe { libc::waitpid(child, std::ptr::null_mut(), libc::WNOHANG) } == 0 {
        if !killed && Instant::now() >= limit {
            signal(child, libc::SIGKILL);
            killed = true;
        }
        std::thread::sleep(POLL);
    }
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
    use super::*;

    fn shell(script: &str) -> Pid {
        let argv = ["/bin/sh", "-c", script].map(str::to_string);
        start(&argv, &BTreeMap::new()).unwrap()
    }

    fn wait(child: Pid) -> ExitStatus {
        loop {
            if let Some(status) = collect(Some(child)) {
                return status;
            }
            std::thread::sleep(POLL);
        }
    }

    // One test: `collect` takes each child of the test process.
    #[test]
    fn a_child_starts_ends_and_stops() {
        assert_eq!(collect(None), None);
        start(&[], &BTreeMap::new()).unwrap_err();
        start(&["/no/such/program".to_string()], &BTreeMap::new()).unwrap_err();

        let env = BTreeMap::from([("CODE".to_string(), "7".to_string())]);
        let argv = ["/bin/sh", "-c", "exit $CODE"].map(str::to_string);
        let child = start(&argv, &env).unwrap();
        assert_eq!(wait(child).code(), Some(7));

        // Another process that ended is collected and is not the child.
        let (other, child) = (shell("exit 3"), shell("exec sleep 600"));
        let begin = Instant::now();
        while begin.elapsed() < Duration::from_millis(200) {
            assert_eq!(collect(Some(child)), None);
            std::thread::sleep(POLL);
        }
        // SAFETY: kill with signal 0 only asks if the process is there.
        assert_eq!(unsafe { libc::kill(other, 0) }, -1, "collected");

        let begin = Instant::now();
        stop(child, Duration::from_secs(600));
        assert!(begin.elapsed() < Duration::from_secs(60), "SIGTERM ends it");
        assert_eq!(unsafe { libc::kill(child, 0) }, -1);

        // A child that does not end on SIGTERM gets SIGKILL after the grace.
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("ready");
        let child = shell(&format!(
            "trap '' TERM; touch {}; while :; do sleep 1; done",
            ready.display()
        ));
        while !ready.exists() {
            std::thread::sleep(POLL);
        }
        let begin = Instant::now();
        stop(child, Duration::from_millis(300));
        assert!(begin.elapsed() >= Duration::from_millis(300));
        assert_eq!(unsafe { libc::kill(child, 0) }, -1);
        assert_eq!(collect(None), None);
    }
}
