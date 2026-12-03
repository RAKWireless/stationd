//! A fake LNS: router discovery and the MUXS WebSocket, over `ws://` or `wss://` with an
//! optional client certificate requirement.
//!
//! Every message the forwarder sends lands in an inbox. `recv` takes the first message of
//! the requested type and leaves the rest, so a test can wait for a `dntxed` without
//! caring how many `updf`s arrived first.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Where to listen; `127.0.0.1:0` when unset.
    pub bind: Option<SocketAddr>,
    pub tls: Option<super::tls::Tls>,
    /// Sent after every `version`. `None` sends nothing.
    pub router_config: Option<Value>,
}

enum Out {
    Text(String),
    Close,
}

struct Shared {
    router_config: Option<Value>,
    inbox: VecDeque<Value>,
    live: Option<(u32, mpsc::UnboundedSender<Out>)>,
    discoveries: u32,
    connections: u32,
    handshake_failures: u32,
    /// Fingerprint of the client certificate on each MUXS connection, `None` without one.
    client_certs: Vec<Option<String>>,
}

pub struct FakeLns {
    addr: SocketAddr,
    tls: bool,
    shared: Arc<Mutex<Shared>>,
    changed: Arc<Notify>,
    _accept: JoinHandle<()>,
}

impl FakeLns {
    pub async fn start(opts: Options) -> Result<FakeLns> {
        let bind = opts
            .bind
            .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 0)));
        let listener = TcpListener::bind(bind)
            .await
            .with_context(|| format!("bind fake LNS on {}", bind))?;
        let mut addr = listener.local_addr()?;
        if addr.ip().is_unspecified() {
            addr.set_ip([127, 0, 0, 1].into());
        }
        let acceptor = opts.tls.as_ref().map(super::tls::acceptor).transpose()?;
        let shared = Arc::new(Mutex::new(Shared {
            router_config: opts.router_config,
            inbox: VecDeque::new(),
            live: None,
            discoveries: 0,
            connections: 0,
            handshake_failures: 0,
            client_certs: Vec::new(),
        }));
        let changed = Arc::new(Notify::new());
        let scheme = if acceptor.is_some() { "wss" } else { "ws" };
        let uri = format!("{}://{}", scheme, addr);

        let accept = tokio::spawn({
            let shared = shared.clone();
            let changed = changed.clone();
            async move {
                loop {
                    let Ok((stream, peer)) = listener.accept().await else {
                        continue;
                    };
                    let shared = shared.clone();
                    let changed = changed.clone();
                    let acceptor = acceptor.clone();
                    let uri = uri.clone();
                    tokio::spawn(async move {
                        let result = match acceptor {
                            Some(acceptor) => match acceptor.accept(stream).await {
                                Ok(tls) => {
                                    let client_cert = super::tls::peer_fingerprint(tls.get_ref().1);
                                    serve(tls, peer, client_cert, &uri, &shared, &changed).await
                                }
                                Err(e) => {
                                    shared.lock().unwrap().handshake_failures += 1;
                                    println!("[LNS] TLS handshake with {} failed: {}", peer, e);
                                    changed.notify_waiters();
                                    return;
                                }
                            },
                            None => serve(stream, peer, None, &uri, &shared, &changed).await,
                        };
                        if let Err(e) = result {
                            println!("[LNS] connection from {} ended: {}", peer, e);
                        }
                    });
                }
            }
        });

        Ok(FakeLns {
            addr,
            tls: opts.tls.is_some(),
            shared,
            changed,
            _accept: accept,
        })
    }

    fn state(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    /// `ws://127.0.0.1:P` or `wss://127.0.0.1:P`.
    pub fn server_uri(&self) -> String {
        format!("{}://{}", if self.tls { "wss" } else { "ws" }, self.addr)
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub async fn wait_version(&self, timeout: Duration) -> Result<Value> {
        self.recv("version", timeout).await
    }

    /// Takes the first message of type `msgtype`, waiting up to `timeout` for one.
    pub async fn recv(&self, msgtype: &str, timeout: Duration) -> Result<Value> {
        self.take_first(timeout, |m| msgtype_of(m) == Some(msgtype))
            .await
            .with_context(|| format!("no {} from the forwarder within {:?}", msgtype, timeout))
    }

    /// Takes the first message of type `msgtype` whose `diid` is `diid`.
    pub async fn recv_diid(&self, msgtype: &str, diid: i64, timeout: Duration) -> Result<Value> {
        self.take_first(timeout, |m| {
            msgtype_of(m) == Some(msgtype) && m.get("diid").and_then(|v| v.as_i64()) == Some(diid)
        })
        .await
        .with_context(|| format!("no {} for diid {} within {:?}", msgtype, diid, timeout))
    }

    /// Takes the oldest message of any type.
    pub async fn next(&self, timeout: Duration) -> Option<Value> {
        self.take_first(timeout, |_| true).await.ok()
    }

    async fn take_first(&self, timeout: Duration, matches: impl Fn(&Value) -> bool) -> Result<Value> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut s = self.state();
                if let Some(i) = s.inbox.iter().position(&matches) {
                    return Ok(s.inbox.remove(i).unwrap());
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                anyhow::bail!("timed out");
            }
        }
    }

    /// Fails if a message of type `msgtype` arrives within `within`. Other messages are
    /// left in the inbox.
    pub async fn assert_none(&self, msgtype: &str, within: Duration) -> Result<()> {
        self.assert_none_where(within, |m| msgtype_of(m) == Some(msgtype))
            .await
    }

    /// Fails if a message of type `msgtype` for `diid` arrives within `within`.
    pub async fn assert_none_diid(&self, msgtype: &str, diid: i64, within: Duration) -> Result<()> {
        self.assert_none_where(within, |m| {
            msgtype_of(m) == Some(msgtype) && m.get("diid").and_then(|v| v.as_i64()) == Some(diid)
        })
        .await
    }

    async fn assert_none_where(&self, within: Duration, matches: impl Fn(&Value) -> bool) -> Result<()> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(m) = self.state().inbox.iter().find(|m| matches(m)) {
                anyhow::bail!("unexpected message from the forwarder: {}", m);
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Ok(());
            }
        }
    }

    /// Sends to the live MUXS connection.
    pub async fn send(&self, msg: &Value) -> Result<()> {
        let s = self.state();
        let (_, tx) = s.live.as_ref().context("no live MUXS connection")?;
        tx.send(Out::Text(msg.to_string()))
            .map_err(|_| anyhow::anyhow!("MUXS connection is closing"))
    }

    /// Closes the live connection from the server side. The forwarder reconnects.
    pub async fn close(&self) -> Result<()> {
        let s = self.state();
        if let Some((_, tx)) = s.live.as_ref() {
            let _ = tx.send(Out::Close);
        }
        Ok(())
    }

    pub fn set_router_config(&self, rc: Option<Value>) {
        self.state().router_config = rc;
    }

    pub fn discoveries(&self) -> u32 {
        self.state().discoveries
    }

    pub fn connections(&self) -> u32 {
        self.state().connections
    }

    /// TLS handshakes that failed, such as a client refused for its certificate.
    pub fn handshake_failures(&self) -> u32 {
        self.state().handshake_failures
    }

    /// The client certificate fingerprint of each MUXS connection so far, in order;
    /// `None` for a connection without one.
    pub fn client_certs(&self) -> Vec<Option<String>> {
        self.state().client_certs.clone()
    }

    /// Empties the inbox.
    pub fn clear(&self) {
        self.state().inbox.clear();
    }
}

fn msgtype_of(m: &Value) -> Option<&str> {
    m.get("msgtype").and_then(|v| v.as_str())
}

async fn serve<S>(
    stream: S,
    peer: SocketAddr,
    client_cert: Option<String>,
    uri: &str,
    shared: &Arc<Mutex<Shared>>,
    changed: &Arc<Notify>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let ws = tokio_tungstenite::accept_async(stream).await?;
    let (mut write, mut read) = ws.split();

    let first = loop {
        match read.next().await {
            Some(Ok(Message::Text(t))) => break serde_json::from_str::<Value>(&t)?,
            Some(Ok(_)) => continue,
            Some(Err(e)) => return Err(e.into()),
            None => return Ok(()),
        }
    };

    // Discovery: a `router` field and no `msgtype`.
    if first.get("router").is_some() && first.get("msgtype").is_none() {
        let n = {
            let mut s = shared.lock().unwrap();
            s.discoveries += 1;
            s.discoveries
        };
        let reply = json!({ "router": first["router"], "muxs": first["router"], "uri": uri });
        write.send(Message::Text(reply.to_string().into())).await?;
        println!("[LNS] discovery #{} from {} -> {}", n, peer, uri);
        return Ok(());
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    let (id, router_config) = {
        let mut s = shared.lock().unwrap();
        s.connections += 1;
        let id = s.connections;
        s.live = Some((id, tx));
        s.client_certs.push(client_cert.clone());
        s.inbox.push_back(first.clone());
        (id, s.router_config.clone())
    };
    changed.notify_waiters();
    println!(
        "[LNS] connection #{} from {}, client_cert={}, {}: {}",
        id,
        peer,
        super::tls::short(client_cert.as_deref()),
        msgtype_of(&first).unwrap_or("?"),
        first.get("firmware").and_then(|v| v.as_str()).unwrap_or("")
    );
    if let Some(rc) = router_config {
        write.send(Message::Text(rc.to_string().into())).await?;
        println!("[LNS] sent router_config to connection #{}", id);
    }

    let result: Result<()> = async {
        loop {
            tokio::select! {
                incoming = read.next() => match incoming {
                    Some(Ok(Message::Text(t))) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&t) {
                            shared.lock().unwrap().inbox.push_back(v);
                            changed.notify_waiters();
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        println!(
                            "[LNS] connection #{} closed by the forwarder, code {}",
                            id,
                            frame.map_or("none".to_string(), |f| u16::from(f.code).to_string())
                        );
                        return Ok(());
                    }
                    None => return Ok(()),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(e.into()),
                },
                outgoing = rx.recv() => match outgoing {
                    Some(Out::Text(t)) => write.send(Message::Text(t.into())).await?,
                    Some(Out::Close) | None => {
                        println!("[LNS] closing connection #{}", id);
                        let _ = write.send(Message::Close(None)).await;
                        // Read on until the forwarder answers the close.
                        while let Some(Ok(m)) = read.next().await {
                            if m.is_close() {
                                break;
                            }
                        }
                        return Ok(());
                    }
                },
            }
        }
    }
    .await;

    let mut s = shared.lock().unwrap();
    if s.live.as_ref().map(|(i, _)| *i) == Some(id) {
        s.live = None;
    }
    result
}
