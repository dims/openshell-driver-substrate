// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Does an address listen? The answer comes from the kernel's table, so the
//! listener gets no connection from the agent.

use std::net::SocketAddrV4;

pub const TABLE: &str = "/proc/net/tcp";

/// True when `table`, the text of [`TABLE`], has a listener on `address`.
pub fn listens(table: &str, address: SocketAddrV4) -> bool {
    // The kernel prints the four bytes of the address as one integer of the host.
    let local = format!(
        "{:08X}:{:04X}",
        u32::from_ne_bytes(address.ip().octets()),
        address.port()
    );
    // sl, local_address, rem_address, st: 0A is TCP_LISTEN.
    table.lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.nth(1) == Some(&local) && fields.nth(1) == Some("0A")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_endian = "little")]
    #[test]
    fn a_listener_is_a_line_with_the_address_and_the_listen_state() {
        let address: SocketAddrV4 = "169.254.17.2:17777".parse().unwrap();
        let head = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        let line = |local: &str, remote: &str, state: &str| {
            format!(
                "   0: {local} {remote} {state} 00000000:00000000 00:00000000 00000000 65534        0 2377 1 0000000000000000 100 0 0 10 0\n"
            )
        };
        let listener = line("0211FEA9:4571", "00000000:0000", "0A");
        assert!(listens(&format!("{head}{listener}"), address));
        assert!(!listens(head, address));
        // A connection of the listener, another port, another address, and
        // the address as the remote end.
        for other in [
            line("0211FEA9:4571", "0111FEA9:8D2E", "01"),
            line("0211FEA9:4572", "00000000:0000", "0A"),
            line("00000000:4571", "00000000:0000", "0A"),
            line("0111FEA9:8D2E", "0211FEA9:4571", "0A"),
        ] {
            assert!(!listens(&format!("{head}{other}"), address), "{other}");
            assert!(listens(&format!("{head}{other}{listener}"), address));
        }
    }
}
