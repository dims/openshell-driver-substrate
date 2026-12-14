// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `child`, in a test executable of its own: `wait` and `collect` take each
//! child of their process, and so the status that another test waits for.

use std::collections::BTreeMap;
use std::os::unix::process::ExitStatusExt;
use std::time::{Duration, Instant};

use agent::child::{Pid, collect, start, wait};

const POLL: Duration = Duration::from_millis(20);

fn shell(script: &str) -> Pid {
    let argv = ["/bin/sh", "-c", script].map(str::to_string);
    start(&argv, &BTreeMap::new()).unwrap()
}

fn signal(pid: Pid, signal: libc::c_int) {
    // SAFETY: kill takes two integers. The process can be gone already.
    unsafe { libc::kill(pid, signal) };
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
