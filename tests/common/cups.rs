//! A fake CUPS server: answers `POST /update-info` with the binary response a LoRa Basics
//! Station expects, built from configured URIs, credential sets and an update payload.
//!
//! The HTTP side is a minimal HTTP/1.1 handler (request line, headers, `Content-Length`
//! body, one response, close), which is all a station's CUPS client needs.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// Reads a certificate or key as DER: PEM input (starting with `-`) is decoded, anything
/// else is taken as DER already.
pub fn load_der(path: &Path) -> Result<Vec<u8>> {
    let data = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    if data.first() != Some(&b'-') {
        return Ok(data);
    }
    if let Ok(cert) = CertificateDer::from_pem_slice(&data) {
        return Ok(cert.to_vec());
    }
    let key = PrivateKeyDer::from_pem_slice(&data)
        .with_context(|| format!("no certificate or key in {}", path.display()))?;
    Ok(key.secret_der().to_vec())
}

/// A credential set as a station stores it: trust, then the client certificate (or 4 zero
/// bytes in token mode), then the key (or the token's HTTP header line).
pub fn cred_set(trust: &[u8], cert: Option<&[u8]>, key: &[u8]) -> Vec<u8> {
    let mut blob = Vec::with_capacity(trust.len() + 4 + key.len());
    blob.extend_from_slice(trust);
    blob.extend_from_slice(cert.unwrap_or(&[0, 0, 0, 0]));
    blob.extend_from_slice(key);
    blob
}

/// The CRC a station reports for a credential set: CRC32 chained over trust, certificate
/// and key, with 4 zero bytes standing in for a missing or empty part.
pub fn cred_crc(trust: &[u8], cert: Option<&[u8]>, key: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    for part in [Some(trust), cert, Some(key)] {
        match part {
            Some(p) if !p.is_empty() => hasher.update(p),
            _ => hasher.update(&[0, 0, 0, 0]),
        }
    }
    hasher.finalize()
}

/// A token as the key of a token-mode credential set: a raw token becomes an
/// `Authorization: Bearer` header line; text that already has a `:` is kept as it is.
pub fn token_header(token: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(token).trim().to_string();
    if text.contains(':') {
        format!("{}\r\n", text).into_bytes()
    } else {
        format!("Authorization: Bearer {}\r\n", text).into_bytes()
    }
}

/// What the fake offers. Every element is optional.
#[derive(Debug, Clone, Default)]
pub struct Response {
    pub cups_uri: Option<String>,
    pub tc_uri: Option<String>,
    pub cups_cred: Option<Vec<u8>>,
    pub tc_cred: Option<Vec<u8>>,
    /// The signing key's CRC and the signature over the update.
    pub sig: Option<(u32, Vec<u8>)>,
    pub update: Option<Vec<u8>>,
}

/// The binary `update-info` response: length-prefixed sections, little-endian lengths of
/// 1, 1, 2, 2, 4 and 4 bytes. With nothing to send it is 14 zero bytes.
pub fn encode(r: &Response) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for uri in [&r.cups_uri, &r.tc_uri] {
        let uri = uri.as_deref().unwrap_or("").as_bytes();
        let len = u8::try_from(uri.len()).context("URI longer than 255 bytes")?;
        out.push(len);
        out.extend_from_slice(uri);
    }
    for cred in [&r.cups_cred, &r.tc_cred] {
        let cred = cred.as_deref().unwrap_or(&[]);
        let len = u16::try_from(cred.len()).context("credential set longer than 65535 bytes")?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(cred);
    }
    match &r.sig {
        Some((key_crc, sig)) => {
            out.extend_from_slice(&((4 + sig.len()) as u32).to_le_bytes());
            out.extend_from_slice(&key_crc.to_le_bytes());
            out.extend_from_slice(sig);
        }
        None => out.extend_from_slice(&0u32.to_le_bytes()),
    }
    let update = r.update.as_deref().unwrap_or(&[]);
    out.extend_from_slice(&(update.len() as u32).to_le_bytes());
    out.extend_from_slice(update);
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deliver {
    /// Send every configured element on every request.
    Always,
    /// Send a URI or credential set only while the station reports a different one, as a
    /// real CUPS server does. The update and signature are sent whenever configured.
    WhenDifferent,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub bind: SocketAddr,
    pub tls: Option<super::tls::Tls>,
    pub offer: Response,
    pub deliver: Deliver,
}

/// One `update-info` request as the fake saw it.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub body: Value,
    /// Fingerprint of the client certificate the connection presented, if any.
    pub client_cert: Option<String>,
    /// The sections sent back, as in the `delivered=[…]` log field.
    pub delivered: Vec<&'static str>,
}

struct Shared {
    offer: Response,
    deliver: Deliver,
    requests: Vec<Recorded>,
}

pub struct FakeCups {
    addr: SocketAddr,
    shared: Arc<Mutex<Shared>>,
    _accept: JoinHandle<()>,
}

impl FakeCups {
    pub async fn start(o: Options) -> Result<FakeCups> {
        let listener = TcpListener::bind(o.bind)
            .await
            .with_context(|| format!("bind fake CUPS on {}", o.bind))?;
        let addr = listener.local_addr()?;
        let acceptor = o.tls.as_ref().map(super::tls::acceptor).transpose()?;
        let shared = Arc::new(Mutex::new(Shared {
            offer: o.offer,
            deliver: o.deliver,
            requests: Vec::new(),
        }));
        let accept = tokio::spawn({
            let shared = shared.clone();
            async move {
                loop {
                    let Ok((stream, peer)) = listener.accept().await else {
                        continue;
                    };
                    let shared = shared.clone();
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        let result = match acceptor {
                            Some(acceptor) => match acceptor.accept(stream).await {
                                Ok(tls) => {
                                    let client_cert = super::tls::peer_fingerprint(tls.get_ref().1);
                                    serve(tls, client_cert, &shared).await
                                }
                                Err(e) => {
                                    println!("[CUPS] TLS handshake with {} failed: {}", peer, e);
                                    return;
                                }
                            },
                            None => serve(stream, None, &shared).await,
                        };
                        if let Err(e) = result {
                            println!("[CUPS] request from {} failed: {:#}", peer, e);
                        }
                    });
                }
            }
        });
        Ok(FakeCups {
            addr,
            shared,
            _accept: accept,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The JSON bodies of the `update-info` requests received so far.
    pub fn requests(&self) -> Vec<Value> {
        self.shared
            .lock()
            .unwrap()
            .requests
            .iter()
            .map(|r| r.body.clone())
            .collect()
    }

    /// Every `update-info` request received so far, with the client certificate presented
    /// and the sections delivered.
    pub fn recorded(&self) -> Vec<Recorded> {
        self.shared.lock().unwrap().requests.clone()
    }

    pub fn set_offer(&self, r: Response) {
        self.shared.lock().unwrap().offer = r;
    }
}

/// What to send for one request, and the names of the sections included.
fn select(offer: &Response, deliver: Deliver, request: &Value) -> (Response, Vec<&'static str>) {
    let reported_str = |k: &str| request.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let reported_crc = |k: &str| request.get(k).and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let wanted = |differs: bool| deliver == Deliver::Always || differs;

    let mut out = Response::default();
    let mut names = Vec::new();
    if let Some(uri) = &offer.cups_uri
        && wanted(*uri != reported_str("cupsUri"))
    {
        out.cups_uri = Some(uri.clone());
        names.push("cups_uri");
    }
    if let Some(uri) = &offer.tc_uri
        && wanted(*uri != reported_str("tcUri"))
    {
        out.tc_uri = Some(uri.clone());
        names.push("tc_uri");
    }
    if let Some(cred) = &offer.cups_cred
        && wanted(crc32fast::hash(cred) != reported_crc("cupsCredCrc"))
    {
        out.cups_cred = Some(cred.clone());
        names.push("cups_cred");
    }
    if let Some(cred) = &offer.tc_cred
        && wanted(crc32fast::hash(cred) != reported_crc("tcCredCrc"))
    {
        out.tc_cred = Some(cred.clone());
        names.push("tc_cred");
    }
    if offer.sig.is_some() {
        out.sig = offer.sig.clone();
        names.push("sig");
    }
    if offer.update.is_some() {
        out.update = offer.update.clone();
        names.push("update");
    }
    (out, names)
}

async fn serve<S>(mut stream: S, client_cert: Option<String>, shared: &Arc<Mutex<Shared>>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Headers end at the first blank line; the body is exactly Content-Length bytes,
    // however many reads it takes to arrive.
    let mut buf = Vec::new();
    let header_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            anyhow::bail!("connection closed before the request headers ended");
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 64 * 1024 {
            anyhow::bail!("request headers too large");
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_string();
    let content_length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            anyhow::bail!("connection closed before the request body ended");
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);

    let mut parts = request_line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let (status, payload) = if method == "POST" && path == "/update-info" {
        let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let (response, names) = {
            let mut s = shared.lock().unwrap();
            let (response, names) = select(&s.offer, s.deliver, &request);
            s.requests.push(Recorded {
                body: request.clone(),
                client_cert: client_cert.clone(),
                delivered: names.clone(),
            });
            (response, names)
        };
        let payload = encode(&response)?;
        println!(
            "[CUPS] update-info router={} client_cert={} cupsUri={} tcUri={} cupsCredCrc=0x{:08x} tcCredCrc=0x{:08x} keys={} -> delivered=[{}] bytes={}",
            request.get("router").and_then(|v| v.as_str()).unwrap_or(""),
            super::tls::short(client_cert.as_deref()),
            request.get("cupsUri").and_then(|v| v.as_str()).unwrap_or(""),
            request.get("tcUri").and_then(|v| v.as_str()).unwrap_or(""),
            request.get("cupsCredCrc").and_then(|v| v.as_u64()).unwrap_or(0),
            request.get("tcCredCrc").and_then(|v| v.as_u64()).unwrap_or(0),
            request.get("keys").cloned().unwrap_or(Value::Null),
            names.join(","),
            payload.len()
        );
        println!("[CUPS]   body: {}", String::from_utf8_lossy(&body));
        ("200 OK", payload)
    } else {
        println!("[CUPS] {} {} -> 404", method, path);
        ("404 Not Found", Vec::new())
    };

    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        payload.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await?;
    stream.shutdown().await?;
    Ok(())
}
