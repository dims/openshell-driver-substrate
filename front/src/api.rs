// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The two calls on the driver: HTTP/1.1 over mTLS, one connection for each
//! call. The caller bounds each call in time.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

/// The longest response that a call reads.
const MAX_RESPONSE: u64 = 4 * 1024 * 1024;

pub struct Api {
    host: String,
    port: u16,
    name: ServerName<'static>,
    tls: TlsConnector,
}

/// The driver's answer to `POST /v1/admit`.
pub enum Admit {
    Granted(Grant),
    /// 403, with the driver's reason.
    Denied(String),
}

#[derive(Debug, Deserialize)]
pub struct Grant {
    /// The owner member's runtime listener, `ip:port`.
    pub address: String,
    pub epoch: u64,
    pub owner: String,
}

/// The driver's answer to `POST /v1/terms`.
#[derive(Debug, Deserialize)]
pub struct Terms {
    pub boot: String,
    pub revision: u64,
    pub routes: HashMap<String, Term>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Term {
    Live {
        epoch: Option<u64>,
    },
    Gone,
    /// A state that this front does not know closes nothing.
    #[serde(other)]
    Other,
}

#[derive(Serialize)]
struct AdmitRequest<'a> {
    route: &'a str,
    leaf_sha256: &'a str,
}

#[derive(Serialize)]
struct TermsRequest<'a> {
    routes: &'a [String],
}

#[derive(Deserialize)]
struct Refusal {
    reason: String,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

impl Api {
    /// `address` is `host:port`. The host is the name in the driver's certificate.
    pub fn new(address: &str, config: Arc<ClientConfig>) -> io::Result<Self> {
        let (host, port) = address
            .rsplit_once(':')
            .ok_or_else(|| invalid(format!("{address} is not host:port")))?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let port = port
            .parse()
            .map_err(|_| invalid(format!("{address} is not host:port")))?;
        let name = ServerName::try_from(host.to_string()).map_err(io::Error::other)?;
        Ok(Self {
            host: host.to_string(),
            port,
            name,
            tls: TlsConnector::from(config),
        })
    }

    pub async fn admit(&self, route: &str, leaf_sha256: &str) -> io::Result<Admit> {
        let request = AdmitRequest { route, leaf_sha256 };
        let (status, body) = self
            .post("/v1/admit", &serde_json::to_vec(&request)?)
            .await?;
        match status {
            200 => Ok(Admit::Granted(serde_json::from_slice(&body)?)),
            403 => Ok(Admit::Denied(
                serde_json::from_slice::<Refusal>(&body)
                    .map(|refusal| refusal.reason)
                    .unwrap_or_default(),
            )),
            status => Err(io::Error::other(format!("status {status}"))),
        }
    }

    pub async fn terms(&self, routes: &[String]) -> io::Result<Terms> {
        let request = TermsRequest { routes };
        let (status, body) = self
            .post("/v1/terms", &serde_json::to_vec(&request)?)
            .await?;
        match status {
            200 => Ok(serde_json::from_slice(&body)?),
            status => Err(io::Error::other(format!("status {status}"))),
        }
    }

    async fn post(&self, path: &str, body: &[u8]) -> io::Result<(u16, Vec<u8>)> {
        let tcp = TcpStream::connect((self.host.as_str(), self.port)).await?;
        let _ = tcp.set_nodelay(true);
        let mut tls = self.tls.connect(self.name.clone(), tcp).await?;
        let mut request = format!(
            "POST {path} HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.host,
            self.port,
            body.len()
        )
        .into_bytes();
        request.extend_from_slice(body);
        tls.write_all(&request).await?;
        tls.flush().await?;
        response(tls).await
    }
}

/// The status and the body of one HTTP/1.1 response. It reads by the length
/// or the chunks that the response declares, so it does not need the close.
async fn response<S: AsyncRead + Unpin>(stream: S) -> io::Result<(u16, Vec<u8>)> {
    let mut reader = BufReader::new(stream.take(MAX_RESPONSE));
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| invalid("no HTTP status line"))?;
    let mut length = None;
    let mut chunked = false;
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let Some((name, value)) = line.trim_end().split_once(':') else {
            if line.trim_end().is_empty() {
                break;
            }
            return Err(invalid("a header line with no colon"));
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            length = Some(value.parse().map_err(|_| invalid("Content-Length"))?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.eq_ignore_ascii_case("chunked");
        }
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            line.clear();
            reader.read_line(&mut line).await?;
            let size = line.trim_end().split(';').next().unwrap_or_default();
            let size = usize::from_str_radix(size.trim(), 16).map_err(|_| invalid("chunk size"))?;
            if size == 0 {
                break;
            }
            read_into(&mut reader, &mut body, size).await?;
            line.clear();
            reader.read_line(&mut line).await?;
        }
    } else if let Some(length) = length {
        read_into(&mut reader, &mut body, length).await?;
    } else {
        reader.read_to_end(&mut body).await?;
    }
    Ok((status, body))
}

async fn read_into<R: AsyncRead + Unpin>(
    reader: &mut R,
    body: &mut Vec<u8>,
    count: usize,
) -> io::Result<()> {
    let start = body.len();
    let end = start
        .checked_add(count)
        .filter(|end| *end as u64 <= MAX_RESPONSE)
        .ok_or_else(|| invalid("the response is too long"))?;
    body.resize(end, 0);
    reader.read_exact(&mut body[start..]).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_a_body_by_length_and_by_chunks() {
        let by_length = &b"HTTP/1.1 403 Forbidden\r\ncontent-length: 4\r\n\r\nbodyrest"[..];
        assert_eq!(response(by_length).await.unwrap(), (403, b"body".to_vec()));
        let by_chunks =
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nbod\r\n1;x=y\r\ny\r\n0\r\n\r\n"[..];
        assert_eq!(response(by_chunks).await.unwrap(), (200, b"body".to_vec()));
        let cut = &b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nbody"[..];
        assert!(response(cut).await.is_err());
    }

    #[tokio::test]
    async fn a_chunk_size_that_overflows_the_body_length_is_an_error() {
        let late =
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n{\r\nffffffffffffffff\r\n"
                [..];
        assert!(response(late).await.is_err());
    }

    #[test]
    fn reads_each_state_of_a_route() {
        let terms: Terms = serde_json::from_str(
            r#"{"boot":"b","revision":3,"routes":{
                "a":{"state":"live","epoch":4,"owner":"m"},
                "b":{"state":"live","epoch":null,"owner":null},
                "c":{"state":"gone"},
                "d":{"state":"new"}}}"#,
        )
        .unwrap();
        assert!(matches!(terms.routes["a"], Term::Live { epoch: Some(4) }));
        assert!(matches!(terms.routes["b"], Term::Live { epoch: None }));
        assert!(matches!(terms.routes["c"], Term::Gone));
        assert!(matches!(terms.routes["d"], Term::Other));
    }
}
