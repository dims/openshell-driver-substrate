// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! One request of a wakeup probe, as a test asks it. The tests of the
//! library and the tests of the binary have this file.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

/// The time for one request, from the connect to the status.
pub const LIMIT: Duration = Duration::from_secs(5);

/// The status that the probe on `port` of this host gets. Nothing when no
/// status comes in `LIMIT`: nothing listens there, or the peer sends no
/// status line of 64 bytes at most.
pub fn status(port: u16) -> Option<u16> {
    let deadline = Instant::now() + LIMIT;
    let left =
        || Some(deadline.saturating_duration_since(Instant::now())).filter(|left| !left.is_zero());
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, left()?).ok()?;
    stream.set_write_timeout(Some(left()?)).ok()?;
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: probe\r\n\r\n")
        .ok()?;
    // The status line only: a peer can send without an end.
    let mut head = [0; 64];
    let mut read = 0;
    while !head[..read].contains(&b'\n') {
        stream.set_read_timeout(Some(left()?)).ok()?;
        match stream.read(&mut head[read..]).ok()? {
            0 => return None,
            count => read += count,
        }
    }
    let head = std::str::from_utf8(&head[..read]).ok()?;
    head.split(' ').nth(1)?.parse().ok()
}
