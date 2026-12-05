// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The listener of the wakeup probe. Substrate asks it at each wakeup of the
//! actor, and `ResumeActor` returns only after the answer is 200.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::JoinHandle;
use std::time::Duration;

/// A client that sends nothing holds the listener for this long.
const IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Answer each connection to `listener` on a new thread, one at a time.
/// `answer` gets the path of the request and gives the status code and the
/// body.
pub fn serve(
    listener: TcpListener,
    answer: impl Fn(&str) -> (u16, String) + Send + 'static,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            // The client went away: the next probe request asks again.
            let _ = respond(stream, &answer);
        }
    })
}

fn respond(mut stream: TcpStream, answer: &impl Fn(&str) -> (u16, String)) -> std::io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut head = Vec::new();
    let mut buffer = [0; 1024];
    while !head.windows(4).any(|end| end == b"\r\n\r\n") && head.len() < 8192 {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        head.extend_from_slice(&buffer[..read]);
    }
    // The request line: GET <path> HTTP/1.1.
    let head = String::from_utf8_lossy(&head);
    let path = head.split_whitespace().nth(1).unwrap_or("/");
    let (code, body) = answer(path);
    let reason = if code == 200 { "OK" } else { "Error" };
    write!(
        stream,
        "HTTP/1.1 {code} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(address: std::net::SocketAddr, path: &str) -> String {
        let mut stream = TcpStream::connect(address).unwrap();
        write!(stream, "GET {path} HTTP/1.1\r\nHost: probe\r\n\r\n").unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    #[test]
    fn each_connection_gets_the_answer_for_its_path() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        serve(listener, |path| match path {
            "/healthz" => (200, String::new()),
            other => (503, format!("no {other}")),
        });

        assert!(get(address, "/healthz").starts_with("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n"));
        let refused = get(address, "/x");
        assert!(refused.starts_with("HTTP/1.1 503 Error\r\n"), "{refused}");
        assert!(refused.ends_with("\r\n\r\nno /x"), "{refused}");
    }

    #[test]
    fn a_client_that_sends_nothing_does_not_stop_the_next_one() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        serve(listener, |_| (200, String::new()));

        drop(TcpStream::connect(address).unwrap());
        assert!(get(address, "/healthz").starts_with("HTTP/1.1 200 OK"));
    }
}
