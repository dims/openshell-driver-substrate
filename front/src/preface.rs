// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! OpenShell's routing preface and the reply to it, byte for byte as
//! `openshell-sandbox-backend/src/runtime_routed.rs` has them at the pin.
//! Each read is exact, so the bytes after a preface or a reply stay in the
//! stream for the splice.

use std::io;
use std::net::SocketAddr;

use tokio::io::{AsyncRead, AsyncReadExt as _};

const MAGIC: [u8; 4] = *b"OSRP";
/// The version that gets no reply.
pub const V1: u8 = 1;
/// The version that gets a reply before the inner TLS.
pub const V2: u8 = 2;
const HANDLE_LENGTH: std::ops::RangeInclusive<usize> = 16..=64;
pub const ACCEPT: u8 = 0x01;
const REDIRECT: u8 = 0x02;
pub const UNKNOWN: u8 = 0x03;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// The version and the route handle of one preface.
pub async fn read<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<(u8, String)> {
    let mut header = [0_u8; 6];
    stream.read_exact(&mut header).await?;
    if header[..4] != MAGIC {
        return Err(invalid("no routing preface"));
    }
    let version = header[4];
    if version != V1 && version != V2 {
        return Err(invalid("unsupported preface version"));
    }
    let length = usize::from(header[5]);
    if !HANDLE_LENGTH.contains(&length) {
        return Err(invalid("route handle is not 16 to 64 bytes"));
    }
    let mut handle = vec![0_u8; length];
    stream.read_exact(&mut handle).await?;
    let lowercase = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-';
    if !handle.iter().all(lowercase) {
        return Err(invalid("route handle has a byte outside a-z, 0-9 and -"));
    }
    let handle = String::from_utf8(handle).map_err(|_| invalid("route handle is not ASCII"))?;
    Ok((version, handle))
}

/// The preface of `version` for a route handle that [`read`] returned.
pub fn encode(version: u8, route: &str) -> Vec<u8> {
    let length = u8::try_from(route.len()).expect("a route handle has at most 64 bytes");
    let mut preface = Vec::with_capacity(MAGIC.len() + 2 + route.len());
    preface.extend_from_slice(&MAGIC);
    preface.push(version);
    preface.push(length);
    preface.extend_from_slice(route.as_bytes());
    preface
}

/// A member's answer to a version 2 preface.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// The member hosts the route. The address is its own name for itself.
    Accept(Option<SocketAddr>),
    /// Another member hosts the route.
    Redirect(SocketAddr),
    /// No member is known to host the route.
    Unknown,
}

pub async fn read_reply<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<Reply> {
    match stream.read_u8().await? {
        ACCEPT => Ok(Reply::Accept(read_address(stream).await?)),
        REDIRECT => read_address(stream)
            .await?
            .map(Reply::Redirect)
            .ok_or_else(|| invalid("redirect with no address")),
        UNKNOWN => Ok(Reply::Unknown),
        _ => Err(invalid("unknown reply code")),
    }
}

/// A length byte and that many bytes of ASCII `ip:port`. Length 0 is no address.
async fn read_address<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<Option<SocketAddr>> {
    let mut address = vec![0_u8; usize::from(stream.read_u8().await?)];
    if address.is_empty() {
        return Ok(None);
    }
    stream.read_exact(&mut address).await?;
    std::str::from_utf8(&address)
        .ok()
        .and_then(|address| address.parse().ok())
        .map(Some)
        .ok_or_else(|| invalid("reply address is not ip:port"))
}
