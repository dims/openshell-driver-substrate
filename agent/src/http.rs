// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! One POST to the driver, over TLS. The egress of the actor answers with a
//! certificate of its own CA for the driver's name, and puts the actor's
//! token in place of the one here.

use std::io::{self, Read, Write};
use std::net::{SocketAddrV4, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const IO_TIMEOUT: Duration = Duration::from_secs(10);
/// More than any answer of the driver.
const LIMIT: usize = 4 << 20;

#[derive(Debug, PartialEq)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    /// The first 200 bytes of the body on one line, for the log: the sender
    /// of a refusal is not always the driver.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body[..self.body.len().min(200)])
            .trim()
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect()
    }
}

/// POST `body` to `path` at `address`, over TLS to a server whose
/// certificate names `host` and comes from a CA of `roots`, which is PEM.
pub fn post(
    address: SocketAddrV4,
    host: &str,
    roots: &[u8],
    path: &str,
    body: &[u8],
) -> io::Result<Response> {
    let mut store = RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(roots) {
        let certificate = certificate.map_err(io::Error::other)?;
        store.add(certificate).map_err(io::Error::other)?;
    }
    if store.is_empty() {
        return Err(io::Error::other("the CA file has no certificate"));
    }
    let config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_root_certificates(store)
        .with_no_client_auth();
    let name = ServerName::try_from(host.to_string()).map_err(io::Error::other)?;
    let connection = ClientConnection::new(Arc::new(config), name).map_err(io::Error::other)?;
    let stream = TcpStream::connect_timeout(&address.into(), CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let host = format!("{host}:{}", address.port());
    exchange(&mut StreamOwned::new(connection, stream), &host, path, body)
}

pub(crate) fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// One POST on `stream`, and its answer.
fn exchange(
    stream: &mut (impl Read + Write),
    host: &str,
    path: &str,
    body: &[u8],
) -> io::Result<Response> {
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer x\r\n\
         Content-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(&[head.as_bytes(), body].concat())?;
    stream.flush()?;
    // The answer ends with its body: a proxy can keep the connection.
    let mut answer = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let read = stream.read(&mut buffer)?;
        answer.extend(&buffer[..read]);
        let ended = read == 0 || answer.len() > LIMIT;
        match parse(&answer, ended) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && !ended => {}
            result => return result,
        }
    }
}

/// The answer in `answer`. `ended` says that no more bytes come.
fn parse(answer: &[u8], ended: bool) -> io::Result<Response> {
    let cut = || io::Error::new(io::ErrorKind::UnexpectedEof, "the answer is cut");
    let end = answer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(cut)?;
    let head = std::str::from_utf8(&answer[..end]).map_err(io::Error::other)?;
    let rest = &answer[end + 4..];
    let mut lines = head.split("\r\n");
    // HTTP/1.1 200 OK
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| io::Error::other("the answer has no status"))?;
    let header = |name: &str| {
        lines
            .clone()
            .filter_map(|line| line.split_once(':'))
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    };
    let body = if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        unchunk(rest).ok_or_else(cut)?
    } else if let Some(length) = header("content-length") {
        let length: usize = length.parse().map_err(io::Error::other)?;
        rest.get(..length).ok_or_else(cut)?.to_vec()
    } else if ended {
        rest.to_vec()
    } else {
        return Err(cut());
    };
    Ok(Response { status, body })
}

/// The body of a chunked answer: each chunk is its size in hexadecimal, a
/// line end, the bytes and a line end. A chunk of no bytes ends the body.
fn unchunk(mut rest: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line = rest.windows(2).position(|window| window == b"\r\n")?;
        let size = std::str::from_utf8(&rest[..line]).ok()?;
        let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
        rest = &rest[line + 2..];
        if size == 0 {
            return Some(body);
        }
        body.extend(rest.get(..size)?);
        rest = rest.get(size + 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
    use rustls::pki_types::PrivateKeyDer;
    use rustls::{ServerConfig, ServerConnection};

    use super::*;

    #[test]
    fn the_log_gets_the_start_of_a_refusal_on_one_line() {
        let text = |body: &[u8]| {
            let (status, body) = (404, body.to_vec());
            Response { status, body }.text()
        };
        assert_eq!(text(b"no start of the actor\n"), "no start of the actor");
        assert_eq!(
            text(b"refused\r\nagent[supervisor] generation 7\x1b[2J"),
            "refused  agent[supervisor] generation 7 [2J"
        );
        assert_eq!(text(&[b'x'; 5000]).len(), 200);
    }

    #[test]
    fn the_body_has_the_length_that_the_answer_names() {
        let response = |answer: &str| parse(answer.as_bytes(), true).unwrap();
        assert_eq!(
            response("HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nbody"),
            Response {
                status: 200,
                body: b"body".to_vec()
            }
        );
        assert_eq!(
            response("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"),
            Response {
                status: 404,
                body: Vec::new()
            }
        );
        assert_eq!(
            response("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nto the end").body,
            b"to the end"
        );
        assert_eq!(
            response(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                 4\r\nbody\r\nA;x=y\r\n in chunks\r\n0\r\n\r\n"
            )
            .body,
            b"body in chunks"
        );
        for cut in [
            "",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nbody",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nbody\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nbody\r\n0\r\n\r\n",
        ] {
            let error = parse(cut.as_bytes(), true).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof, "{cut:?}");
        }
        // A body with no length ends with the connection.
        let error = parse(b"HTTP/1.1 200 OK\r\n\r\nto the", false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        parse(b"HTTP/1.1\r\n\r\n", true).unwrap_err();
        parse(b"HTTP/1.1 OK\r\n\r\n", true).unwrap_err();
        parse(b"HTTP/1.1 200 OK\r\nContent-Length: four\r\n\r\nbody", true).unwrap_err();
    }

    #[test]
    fn a_post_carries_the_host_a_token_and_the_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            panic!("an IPv4 listener has an IPv4 address");
        };
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let expected = "POST /v1/agent HTTP/1.1\r\nHost: driver.svc:17790\r\n\
                 Authorization: Bearer x\r\nContent-Type: application/octet-stream\r\n\
                 Content-Length: 2\r\nConnection: close\r\n\r\n{}";
            while request.len() < expected.len() {
                let mut buffer = [0; 512];
                let read = stream.read(&mut buffer).unwrap();
                assert_ne!(read, 0, "the request is cut");
                request.extend(&buffer[..read]);
            }
            assert_eq!(String::from_utf8(request).unwrap(), expected);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody")
                .unwrap();
            // The connection stays until the client has its answer.
            wait.recv().unwrap();
        });
        let mut stream = TcpStream::connect(address).unwrap();
        let response = exchange(&mut stream, "driver.svc:17790", "/v1/agent", b"{}").unwrap();
        assert_eq!(
            response,
            Response {
                status: 200,
                body: b"body".to_vec()
            }
        );
        done.send(()).unwrap();
        served.join().unwrap();
    }

    /// A CA, in PEM, and the TLS of a server with a certificate of that CA
    /// for `name`.
    fn pki(name: &str) -> (String, Arc<ServerConfig>) {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new([]).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_pem = ca.self_signed(&ca_key).unwrap().pem();
        let ca = Issuer::new(ca, ca_key);
        let key = KeyPair::generate().unwrap();
        let certificate = CertificateParams::new([name.to_string()])
            .unwrap()
            .signed_by(&key, &ca)
            .unwrap();
        let key = PrivateKeyDer::try_from(key.serialize_der()).unwrap();
        let tls = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate.der().clone()], key)
            .unwrap();
        (ca_pem, Arc::new(tls))
    }

    const ANSWER: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody";

    /// A server that answers the first bytes of each connection: over TLS,
    /// or in the clear with no `tls`.
    fn serve(tls: Option<Arc<ServerConfig>>) -> SocketAddrV4 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            panic!("an IPv4 listener has an IPv4 address");
        };
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                // A client that refuses the server ends the connection.
                let _ = match &tls {
                    Some(tls) => {
                        let connection = ServerConnection::new(tls.clone()).unwrap();
                        answer(StreamOwned::new(connection, stream))
                    }
                    None => answer(stream),
                };
            }
        });
        address
    }

    fn answer(mut stream: impl Read + Write) -> io::Result<()> {
        let _request = stream.read(&mut [0; 4096])?;
        stream.write_all(ANSWER)?;
        stream.flush()
    }

    #[test]
    fn a_post_takes_only_a_server_with_a_certificate_of_the_ca_for_the_host() {
        let (ca, tls) = pki("driver.test");
        let address = serve(Some(tls));
        let post =
            |address, host, roots: &str| post(address, host, roots.as_bytes(), "/v1/agent", b"{}");
        assert_eq!(
            post(address, "driver.test", &ca).unwrap(),
            Response {
                status: 200,
                body: b"body".to_vec()
            }
        );

        let refused = |address, host, roots| post(address, host, roots).unwrap_err().to_string();
        let (other_ca, _) = pki("driver.test");
        for (host, roots) in [("driver.test", &other_ca), ("other.test", &ca)] {
            let refusal = refused(address, host, roots);
            assert!(
                refusal.starts_with("invalid peer certificate"),
                "{host}: {refusal}"
            );
        }
        assert_eq!(
            refused(address, "driver.test", ""),
            "the CA file has no certificate"
        );
        // A server with no TLS.
        refused(serve(None), "driver.test", &ca);
    }
}
