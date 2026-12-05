// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Compile Substrate's `ateapi.proto` into a tonic client. The proto is read
//! at the commit in `substrate.rev` from the Substrate clone that
//! `SUBSTRATE_DIR` names.

use std::{env, fs, path::PathBuf, process::Command};

const PROTO: &str = "api/ateapi/v1/ateapi.proto";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=substrate.rev");
    println!("cargo:rerun-if-env-changed=SUBSTRATE_DIR");

    let rev = fs::read_to_string("substrate.rev")?;
    let rev = rev.trim();
    let dir = env::var("SUBSTRATE_DIR").map_err(|_| {
        format!(
            "SUBSTRATE_DIR is not set: name a clone of agent-substrate/substrate that has commit {rev}"
        )
    })?;
    let show = Command::new("git")
        .args(["-C", &dir, "show", &format!("{rev}:{PROTO}")])
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !show.status.success() {
        let stderr = String::from_utf8_lossy(&show.stderr);
        return Err(format!("no {PROTO} at commit {rev} in {dir}: {}", stderr.trim()).into());
    }
    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    let proto_dir = out_dir.join("proto");
    fs::create_dir_all(&proto_dir)?;
    let proto = proto_dir.join("ateapi.proto");
    fs::write(&proto, &show.stdout)?;

    // The same vendored protoc and include tree openshell-core builds with, so
    // the build depends on no system protoc and needs no compile of libprotobuf.
    //
    // SAFETY: build scripts are single-threaded.
    #[allow(unsafe_code)]
    unsafe {
        env::set_var("PROTOC", protoc_bin_vendored::protoc_bin_path()?);
        env::set_var("PROTOC_INCLUDE", protoc_bin_vendored::include_path()?);
    }

    tonic_prost_build::configure()
        .build_server(false) // client-only -- the driver speaks to ate-api-server
        .build_client(true)
        // Deterministic map encoding: template names hash the encoded template.
        .btree_map(".")
        // fragment.rs decodes protojson through this descriptor set.
        .file_descriptor_set_path(out_dir.join("ateapi.bin"))
        .compile_protos(&[proto], &[proto_dir])?;

    Ok(())
}
