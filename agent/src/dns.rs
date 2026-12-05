// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! One address lookup at one resolver. The resolver file of the sandbox
//! container names the sandbox's relay, which is for the workload. So the
//! agent asks Substrate's resolver itself.

use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(2);

/// The IPv4 address of `host`. The resolver gets a name as it is written:
/// no search list applies.
pub fn lookup(resolver: SocketAddrV4, host: &str) -> io::Result<Ipv4Addr> {
    if let Ok(address) = host.parse() {
        return Ok(address);
    }
    let mut id = [0; 2];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut id)?;
    let id = u16::from_be_bytes(id);
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    // Only a packet from the resolver's address comes back.
    socket.connect(resolver)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.send(&question(id, host)?)?;
    let mut packet = [0; 1232];
    let length = socket.recv(&mut packet)?;
    answer(id, &packet[..length]).map_err(io::Error::other)
}

fn question(id: u16, host: &str) -> io::Result<Vec<u8>> {
    let mut packet = Vec::from(id.to_be_bytes());
    // Flags: recursion desired. One question, no other record.
    packet.extend([1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in host.strip_suffix('.').unwrap_or(host).split('.') {
        let length = u8::try_from(label.len())
            .ok()
            .filter(|length| (1..=63).contains(length))
            .ok_or_else(|| io::Error::other("a part of the name is empty or too long"))?;
        packet.push(length);
        packet.extend(label.as_bytes());
    }
    // The end of the name, type A, class IN.
    packet.extend([0, 0, 1, 0, 1]);
    Ok(packet)
}

fn answer(id: u16, packet: &[u8]) -> Result<Ipv4Addr, &'static str> {
    const CUT: &str = "the resolver's answer is cut";
    let word = |at: usize| {
        let bytes = packet.get(at..at + 2).ok_or(CUT)?;
        Ok::<_, &str>(u16::from_be_bytes([bytes[0], bytes[1]]))
    };
    let flags = word(2)?;
    if word(0)? != id || flags & 0x8000 == 0 {
        return Err("the resolver's answer is for another question");
    }
    match flags & 0xf {
        0 => {}
        3 => return Err("no such name, or the egress policy does not have it"),
        _ => return Err("the resolver refused the question"),
    }
    let mut at = 12;
    for _ in 0..word(4)? {
        at = skip_name(packet, at).ok_or(CUT)? + 4;
    }
    for _ in 0..word(6)? {
        at = skip_name(packet, at).ok_or(CUT)?;
        // Type, class, time to live, length, data.
        let data = at + 10;
        let end = data + usize::from(word(at + 8)?);
        if (word(at)?, word(at + 2)?) == (1, 1)
            && let [a, b, c, d] = *packet.get(data..end).ok_or(CUT)?
        {
            return Ok(Ipv4Addr::new(a, b, c, d));
        }
        at = end;
    }
    Err("the resolver's answer has no address")
}

/// The index after the name at `at`. A name ends with a zero or with a
/// pointer to an earlier name.
fn skip_name(packet: &[u8], mut at: usize) -> Option<usize> {
    loop {
        match *packet.get(at)? {
            0 => return Some(at + 1),
            pointer if pointer >= 0xc0 => return Some(at + 2),
            length => at += 1 + usize::from(length),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "openshell-driver.openshell.svc.cluster.local";

    /// The question of `id` with two records: an alias, then an address.
    /// Each record names its owner with a pointer to the question.
    fn reply(id: u16, flags: u16) -> Vec<u8> {
        let mut packet = question(id, NAME).unwrap();
        packet[2..4].copy_from_slice(&flags.to_be_bytes());
        packet[6..8].copy_from_slice(&2u16.to_be_bytes());
        // CNAME, IN, 30 s, 4 bytes: a label "x" and a pointer.
        packet.extend([0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 30, 0, 4, 1, b'x', 0xc0, 12]);
        // A, IN, 30 s, 4 bytes.
        packet.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4, 10, 96, 7, 21]);
        packet
    }

    #[test]
    fn the_question_asks_for_the_address_of_the_name() {
        let packet = question(0x1234, "driver.svc.").unwrap();
        assert_eq!(
            packet,
            [
                &[0x12, 0x34, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 6][..],
                b"driver",
                &[3],
                b"svc",
                &[0, 0, 1, 0, 1],
            ]
            .concat()
        );
        for bad in ["", "driver..svc", ".driver", &"a".repeat(64)] {
            question(1, bad).unwrap_err();
        }
    }

    #[test]
    fn the_answer_is_the_first_address_record() {
        let packet = reply(7, 0x8180);
        assert_eq!(answer(7, &packet), Ok(Ipv4Addr::new(10, 96, 7, 21)));
        assert_eq!(
            answer(8, &packet),
            Err("the resolver's answer is for another question")
        );
        // A question is not an answer.
        assert_eq!(
            answer(7, &reply(7, 0x0100)),
            Err("the resolver's answer is for another question")
        );
        assert_eq!(
            answer(7, &reply(7, 0x8183)),
            Err("no such name, or the egress policy does not have it")
        );
        assert_eq!(
            answer(7, &reply(7, 0x8185)),
            Err("the resolver refused the question")
        );
        let alias_only = &packet[..packet.len() - 16];
        let mut one_record = alias_only.to_vec();
        one_record[7] = 1;
        assert_eq!(
            answer(7, &one_record),
            Err("the resolver's answer has no address")
        );
        for length in 0..packet.len() {
            assert_eq!(
                answer(7, &packet[..length]),
                Err("the resolver's answer is cut"),
                "{length}"
            );
        }
    }

    #[test]
    fn a_lookup_asks_the_resolver_and_an_address_needs_none() {
        let resolver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(address) = resolver.local_addr().unwrap() else {
            panic!("an IPv4 socket has an IPv4 address");
        };
        let served = std::thread::spawn(move || {
            let mut packet = [0; 512];
            let (length, from) = resolver.recv_from(&mut packet).unwrap();
            let id = u16::from_be_bytes([packet[0], packet[1]]);
            assert_eq!(packet[..length], question(id, NAME).unwrap());
            resolver.send_to(&reply(id, 0x8180), from).unwrap();
        });
        assert_eq!(lookup(address, NAME).unwrap(), Ipv4Addr::new(10, 96, 7, 21));
        served.join().unwrap();
        // Nothing listens there now.
        assert_eq!(
            lookup(address, "192.0.2.7").unwrap(),
            Ipv4Addr::new(192, 0, 2, 7)
        );
    }
}
