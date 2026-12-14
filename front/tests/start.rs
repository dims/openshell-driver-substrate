// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The start of the binary, for a build with the cargo feature
//! `test-control` and for a build with no feature: what the `listening`
//! line of the log says about the control `keep_older_pairs`, and what a
//! build with no control does with the setting of one.

use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::LazyLock;

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};

/// A directory with a CA, a leaf of that CA and the key of the leaf, PEM.
static PKI: LazyLock<PathBuf> = LazyLock::new(|| {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("start");
    std::fs::create_dir_all(&dir).unwrap();
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new([]).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_pem = ca.self_signed(&ca_key).unwrap().pem();
    let issuer = Issuer::new(ca, ca_key);
    let key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(["front.test".to_string()]).unwrap();
    let leaf = leaf.signed_by(&key, &issuer).unwrap();
    std::fs::write(dir.join("ca.pem"), ca_pem).unwrap();
    std::fs::write(dir.join("leaf.pem"), leaf.pem()).unwrap();
    std::fs::write(dir.join("leaf.key"), key.serialize_pem()).unwrap();
    dir
});

/// Runs a front that has each file and each address that it needs, with
/// `more` arguments and with `variable` as the value of
/// `FRONT_KEEP_OLDER_PAIRS`. The front runs until it ends. The test stops a
/// front whose log has the line `listening`. The result is the lines of the
/// log, with no time, and the end of the front.
fn run(more: &[&str], variable: Option<&str>) -> (Vec<String>, Output) {
    let file = |name: &str| PKI.join(name);
    let mut command = Command::new(env!("CARGO_BIN_EXE_openshell-front"));
    command
        .args(["--listen", "127.0.0.1:0", "--driver-api", "127.0.0.1:1"])
        .arg("--tls-cert")
        .arg(file("leaf.pem"))
        .arg("--tls-key")
        .arg(file("leaf.key"))
        .arg("--client-ca")
        .arg(file("ca.pem"))
        .arg("--driver-ca")
        .arg(file("ca.pem"))
        .arg("--driver-cert")
        .arg(file("leaf.pem"))
        .arg("--driver-key")
        .arg(file("leaf.key"))
        .args(more)
        .env_remove("FRONT_KEEP_OLDER_PAIRS")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(value) = variable {
        command.env("FRONT_KEEP_OLDER_PAIRS", value);
    }
    let mut child = command.spawn().unwrap();
    let mut lines = Vec::new();
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        let (_time, fields) = line.split_once(' ').unwrap();
        lines.push(fields.to_string());
        if fields.starts_with("event=listening ") {
            child.kill().unwrap();
            break;
        }
    }
    (lines, child.wait_with_output().unwrap())
}

#[cfg(not(feature = "test-control"))]
mod no_control {
    use super::run;

    #[test]
    fn the_listening_line_says_that_the_build_has_no_control() {
        let (lines, _) = run(&[], None);
        let line = &lines[0];
        assert!(line.starts_with("event=listening "), "{line}");
        assert!(
            line.ends_with(" open_deadline_ms=1500 test_control=off"),
            "{line}"
        );
    }

    #[test]
    fn a_front_with_the_variable_of_the_control_does_not_start() {
        for value in ["true", "false", ""] {
            let (lines, output) = run(&[], Some(value));
            let cause = "FRONT_KEEP_OLDER_PAIRS is set, and this build has no test control";
            assert_eq!(lines, [format!("event=fatal cause=\"{cause}\"")]);
            assert_eq!(output.status.code(), Some(1));
        }
    }

    #[test]
    fn a_front_with_the_flag_of_the_control_does_not_start() {
        let (lines, output) = run(&["--keep-older-pairs"], None);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(lines.is_empty(), "{lines:?}");
        assert_eq!(output.status.code(), Some(2));
        assert!(stderr.contains("--keep-older-pairs"), "{stderr}");
    }
}

#[cfg(feature = "test-control")]
#[test]
fn the_listening_line_names_the_control_from_the_flag_and_from_the_variable() {
    let flag = &["--keep-older-pairs"][..];
    for (more, variable, value) in [
        (&[][..], None, false),
        (flag, None, true),
        (&[][..], Some("true"), true),
        (&[][..], Some("false"), false),
    ] {
        let (lines, _) = run(more, variable);
        let line = &lines[0];
        assert!(line.starts_with("event=listening "), "{line}");
        let end = format!(" open_deadline_ms=1500 keep_older_pairs={value}");
        assert!(line.ends_with(&end), "{line}");
    }
}
