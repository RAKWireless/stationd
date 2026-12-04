use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use chirpstack_api::gw;
use log::{debug, info, warn};
use tokio::net::UdpSocket;
use tokio::sync::{oneshot, Mutex, RwLock};

use super::{Backend as BackendTrait, NotSent};
use crate::config::Configuration;

mod structs;

/// How long to wait for the forwarder's `TX_ACK` before taking the item as accepted.
/// Forwarders answer when they queue the packet, normally within milliseconds. Some, on
/// older protocol versions, never answer, and reporting their downlinks as failed would
/// hide every one of them from the LNS. A lost `TX_ACK` looks the same, so this is an
/// assumption, logged as one, not a confirmation.
const TX_ACK_TIMEOUT: Duration = Duration::from_secs(1);

struct State {
    socket: UdpSocket,
    gateway_id: Mutex<String>,
    pull_addr: RwLock<Option<SocketAddr>>,
    time_fallback_enabled: bool,
    forward_crc_ok: bool,
    forward_crc_invalid: bool,
    forward_crc_missing: bool,
    /// The `PULL_RESP`s waiting for their `TX_ACK`. Never held across an `.await`.
    pending: std::sync::Mutex<PendingTable>,
    /// Forwarders already reported as not sending `TX_ACK`.
    no_tx_ack_warned: std::sync::Mutex<HashSet<SocketAddr>>,
    tx_ack_timeout: Duration,
}

/// What a `TX_ACK` said about one attempt.
#[derive(Debug)]
struct TxAckOutcome {
    status: gw::TxAckStatus,
}

/// One `PULL_RESP` waiting for its `TX_ACK`.
struct Pending {
    downlink_id: u32,
    item: usize,
    reply: oneshot::Sender<TxAckOutcome>,
}

/// The pending attempts, by token. Every `PULL_RESP` has a token of its own, so a
/// `TX_ACK` can only resolve the attempt that holds that token.
#[derive(Default)]
struct PendingTable {
    next_token: u16,
    by_token: HashMap<u16, Pending>,
}

impl PendingTable {
    /// Takes the next token in sequence that isn't pending, wrapping after `u16::MAX`, so
    /// a finished token comes back only after 65,535 later attempts. The protocol carries
    /// 16 bits, so a `TX_ACK` delayed beyond that can't be told from a later attempt's.
    fn begin(
        &mut self,
        downlink_id: u32,
        item: usize,
    ) -> Result<(u16, oneshot::Receiver<TxAckOutcome>)> {
        if self.by_token.len() > u16::MAX as usize {
            return Err(anyhow!("every TX_ACK token is pending"));
        }
        loop {
            let token = self.next_token;
            self.next_token = self.next_token.wrapping_add(1);
            if let std::collections::hash_map::Entry::Vacant(slot) = self.by_token.entry(token) {
                let (reply, rx) = oneshot::channel();
                slot.insert(Pending {
                    downlink_id,
                    item,
                    reply,
                });
                return Ok((token, rx));
            }
        }
    }

    fn finish(&mut self, token: u16) -> Option<Pending> {
        self.by_token.remove(&token)
    }

    fn forget(&mut self, token: u16) {
        self.by_token.remove(&token);
    }
}

/// Forgets its token when dropped: after the result, a timeout, a send error, or the
/// caller's task being cancelled while it waits.
struct PendingGuard<'a> {
    state: &'a State,
    token: u16,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.state
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .forget(self.token);
    }
}

impl State {
    async fn set_gateway_id(&self, gateway_id: &[u8]) {
        let mut gw_id = self.gateway_id.lock().await;
        *gw_id = hex::encode(gateway_id);
    }

    async fn get_gateway_id(&self) -> String {
        self.gateway_id.lock().await.clone()
    }

    async fn set_pull_addr(&self, addr: &SocketAddr) {
        let mut pull_addr = self.pull_addr.write().await;
        *pull_addr = Some(*addr);
    }

    async fn get_pull_addr(&self) -> Result<SocketAddr> {
        self.pull_addr.read().await.ok_or(anyhow!("No pull_addr"))
    }

    fn begin(&self, downlink_id: u32, item: usize) -> Result<(u16, oneshot::Receiver<TxAckOutcome>)> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .begin(downlink_id, item)
    }

    /// No `TX_ACK` came for `token`: warns once per forwarder, then at debug.
    fn note_no_tx_ack(&self, to: SocketAddr, token: u16) {
        let first = self
            .no_tx_ack_warned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(to);
        if first {
            warn!(
                "No TX_ACK from {} within {:?}; this packet forwarder seems not to send TX_ACK, so its downlinks are assumed accepted",
                to, self.tx_ack_timeout
            );
        } else {
            debug!("No TX_ACK for token {}, assumed accepted", token);
        }
    }
}

pub struct Backend {
    state: Arc<State>,
}

impl Backend {
    pub async fn setup(conf: &Configuration) -> Result<Self> {
        Self::setup_with(conf, TX_ACK_TIMEOUT).await
    }

    async fn setup_with(conf: &Configuration, tx_ack_timeout: Duration) -> Result<Self> {
        info!("Setting up Semtech UDP packet-forwarder backend");

        info!(
            "Binding UDP socket, bind: {}",
            conf.backend.semtech_udp.bind
        );
        let socket = UdpSocket::bind(&conf.backend.semtech_udp.bind).await?;

        // setup state
        let state = State {
            socket,
            gateway_id: Mutex::new(conf.backend.gateway_id.clone()),
            pull_addr: RwLock::new(None),
            time_fallback_enabled: conf.backend.semtech_udp.time_fallback_enabled,
            forward_crc_invalid: conf.backend.filters.forward_crc_invalid,
            forward_crc_missing: conf.backend.filters.forward_crc_missing,
            forward_crc_ok: conf.backend.filters.forward_crc_ok,
            pending: std::sync::Mutex::new(PendingTable::default()),
            no_tx_ack_warned: std::sync::Mutex::new(HashSet::new()),
            tx_ack_timeout,
        };
        let state = Arc::new(state);

        tokio::spawn({
            let state = state.clone();
            async move {
                udp_receive_loop(state).await;
            }
        });

        Ok(Backend { state })
    }
}

#[async_trait]
impl BackendTrait for Backend {
    async fn get_gateway_id(&self) -> Result<String> {
        let gw_id = self.state.get_gateway_id().await;
        if gw_id.is_empty() {
            return Err(anyhow!("Gateway ID not yet set"));
        }
        Ok(gw_id)
    }

    /// Tries the items in order, each in a `PULL_RESP` with a token of its own, until the
    /// forwarder accepts one. The result has one status per item; items not tried stay
    /// `IGNORED`.
    async fn send_downlink_frame(&self, pl: gw::DownlinkFrame) -> Result<gw::DownlinkTxAck> {
        let state = &*self.state;
        let gateway_id = state.get_gateway_id().await;
        let downlink_id = pl.downlink_id;
        let mut items = vec![
            gw::DownlinkTxAckItem {
                status: gw::TxAckStatus::Ignored.into(),
            };
            pl.items.len()
        ];
        // Up to the first `PULL_RESP` that goes out, and after any item the forwarder
        // refused, nothing is on its way to the radio: a failure there is `NotSent`.
        let not_sent = |e: anyhow::Error| anyhow::Error::new(NotSent { reason: format!("{:#}", e) });
        let to = state.get_pull_addr().await.map_err(not_sent)?;

        for index in 0..pl.items.len() {
            let (token, rx) = state.begin(downlink_id, index).map_err(not_sent)?;
            let _guard = PendingGuard { state, token };
            send_pull_resp(state, &pl, index, token, to).await.map_err(not_sent)?;

            match tokio::time::timeout(state.tx_ack_timeout, rx).await {
                Ok(Ok(outcome)) => {
                    items[index].status = outcome.status.into();
                    if outcome.status == gw::TxAckStatus::Ok {
                        break;
                    }
                    debug!(
                        "Downlink TX failed ({}), downlink_id: {}, item: {}",
                        outcome.status.as_str_name(),
                        downlink_id,
                        index
                    );
                }
                Ok(Err(_)) => return Err(anyhow!("TX_ACK waiter for token {} closed", token)),
                Err(_) => {
                    items[index].status = gw::TxAckStatus::Ok.into();
                    state.note_no_tx_ack(to, token);
                    break;
                }
            }
        }

        Ok(gw::DownlinkTxAck {
            gateway_id,
            downlink_id,
            items,
            ..Default::default()
        })
    }

    async fn send_configuration_command(&self, _pl: gw::GatewayConfiguration) -> Result<()> {
        // The Semtech UDP protocol has no mechanism for the server to reconfigure
        // the gateway's channel plan.
        Ok(())
    }
}

async fn udp_receive_loop(state: Arc<State>) {
    let mut buffer: [u8; 65535] = [0; 65535];

    loop {
        let (size, remote) = match state.socket.recv_from(&mut buffer).await {
            Ok((size, remote)) => (size, remote),
            Err(e) => {
                warn!("UDP socket receive error: {}", e);
                continue;
            }
        };

        if size < 4 {
            warn!(
                "At least 4 bytes are expected, received: {}, remote: {}",
                size, remote
            );
            continue;
        }

        match buffer[3] {
            0x00 => {
                // PUSH_DATA
                if let Err(e) = handle_push_data(&state, &buffer[..size], &remote).await {
                    warn!("Handle PUSH_DATA error: {}, remote: {}", e, remote);
                }
            }
            0x02 => {
                // PULL_DATA
                if let Err(e) = handle_pull_data(&state, &buffer[..size], &remote).await {
                    warn!("Handle PULL_DATA error: {}, remote: {}", e, remote);
                }
            }
            0x05 => {
                // TX_ACK
                if let Err(e) = handle_tx_ack(&state, &buffer[..size], &remote).await {
                    warn!("Handle TX_ACK error: {}, remote: {}", e, remote);
                }
            }
            _ => {
                warn!(
                    "Unexpected command received, cid: {}, remote: {}",
                    buffer[3], remote
                );
                continue;
            }
        }
    }
}

async fn handle_push_data(state: &Arc<State>, data: &[u8], remote: &SocketAddr) -> Result<()> {
    let pl = structs::PushData::from_slice(data)?;

    info!(
        "PUSH_DATA received, random_token: {}, remote: {}",
        pl.random_token, remote
    );

    info!(
        "Sending PUSH_ACK, random_token: {}, remote: {}",
        pl.random_token, remote
    );
    let ack = structs::PushAck {
        random_token: pl.random_token,
    };
    state.socket.send_to(&ack.to_vec(), remote).await?;

    let uplink_frames = pl.to_proto_uplink_frames(state.time_fallback_enabled)?;

    for uf in &uplink_frames {
        if let Some(rx_info) = &uf.rx_info
            && !((rx_info.crc_status() == gw::CrcStatus::CrcOk && state.forward_crc_ok)
                || (rx_info.crc_status() == gw::CrcStatus::BadCrc && state.forward_crc_invalid)
                || (rx_info.crc_status() == gw::CrcStatus::NoCrc && state.forward_crc_missing))
        {
            debug!(
                "Ignoring uplink frame because of forward_crc_ flags, uplink_id: {}",
                uf.rx_info.as_ref().map(|v| v.uplink_id).unwrap_or_default(),
            );
            continue;
        }

        info!(
            "Received uplink frame, uplink_id: {}",
            uf.rx_info.as_ref().map(|v| v.uplink_id).unwrap_or_default(),
        );
        if let Err(e) = crate::lns::send_uplink(uf).await {
            warn!("Send uplink to LNS error: {}", e);
        }
    }

    if let Some(stat) = &pl.payload.stat {
        debug!(
            "Received gateway stats, rxnb: {}, rxok: {}, txnb: {}",
            stat.rxnb, stat.rxok, stat.txnb
        );
        if stat_has_location(stat) {
            crate::lns::note_backend_gps("location");
        }
    }

    Ok(())
}

/// A `stat` with coordinates. The packet forwarder sends its GPS position here, and also
/// its configured `fake_gps` coordinates; both count, as they can't be told apart. 0/0 is
/// what it sends without either.
fn stat_has_location(stat: &structs::Stat) -> bool {
    stat.lati != 0.0 || stat.long != 0.0
}

async fn handle_pull_data(state: &Arc<State>, data: &[u8], remote: &SocketAddr) -> Result<()> {
    let pl = structs::PullData::from_slice(data)?;

    info!(
        "PULL_DATA received, random_token: {}, remote: {}",
        pl.random_token, remote
    );

    info!(
        "Sending PULL_ACK, random_token: {}, remote: {}",
        pl.random_token, remote
    );
    let ack = structs::PullAck {
        random_token: pl.random_token,
    };
    state.socket.send_to(&ack.to_vec(), remote).await?;

    // Set the Gateway ID.
    state.set_gateway_id(&pl.gateway_id).await;
    // Store the address from which the PULL_DATA is coming, and to which we need
    // to respond with PULL_RESP in case we have any data to send.
    state.set_pull_addr(remote).await;

    Ok(())
}

/// Resolves the attempt a `TX_ACK` answers. It can't send anything: a stale, duplicate
/// or foreign `TX_ACK` therefore never causes another transmission.
async fn handle_tx_ack(state: &Arc<State>, data: &[u8], remote: &SocketAddr) -> Result<()> {
    let pl = structs::TxAck::from_slice(data)?;
    let token = pl.random_token;
    let status = pl.to_proto_tx_ack_status();

    info!(
        "TX_ACK received, random_token: {}, remote: {}, status: {}",
        token,
        remote,
        status.as_str_name()
    );

    let from = hex::encode(pl.gateway_id);
    let ours = state.get_gateway_id().await;
    if !from.eq_ignore_ascii_case(&ours) {
        warn!(
            "TX_ACK from gateway {} ignored, this backend serves {}, random_token: {}, remote: {}",
            from, ours, token, remote
        );
        return Ok(());
    }
    if let Some(w) = pl.warning() {
        info!("TX_ACK warning: {}, random_token: {}", w, token);
    }

    let pending = state
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .finish(token);
    match pending {
        Some(p) => {
            debug!(
                "TX_ACK for downlink_id: {}, item: {}, status: {}",
                p.downlink_id,
                p.item,
                status.as_str_name()
            );
            // The waiter may have given up just now; its guard then forgot the token.
            let _ = p.reply.send(TxAckOutcome { status });
        }
        None => debug!("TX_ACK for unknown or finished token {}, ignored", token),
    }

    Ok(())
}

async fn send_pull_resp(
    state: &State,
    pl: &gw::DownlinkFrame,
    index: usize,
    token: u16,
    to: SocketAddr,
) -> Result<()> {
    let pull_resp = structs::PullResp::from_proto(pl, index, token)?;

    info!(
        "Sending PULL_RESP, random_token: {}, downlink_id: {}, item: {}, remote: {}",
        token, pl.downlink_id, index, to
    );

    state.socket.send_to(&pull_resp.to_vec()?, to).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GATEWAY: [u8; 8] = [0x00, 0x16, 0xc0, 0x01, 0xf1, 0x56, 0xd7, 0xe5];

    /// A packet forwarder on loopback: it pulls, then receives `PULL_RESP`s and answers
    /// them with whatever `TX_ACK` a test sends.
    struct TestPeer {
        socket: tokio::net::UdpSocket,
        backend: SocketAddr,
    }

    impl TestPeer {
        async fn connect(backend: &Backend) -> TestPeer {
            let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let backend = backend.state.socket.local_addr().unwrap();
            let peer = TestPeer { socket, backend };
            let mut pull = vec![2, 0x01, 0x00, 0x02];
            pull.extend_from_slice(&GATEWAY);
            peer.socket.send_to(&pull, peer.backend).await.unwrap();
            let mut buf = [0u8; 64];
            let (n, _) = peer.socket.recv_from(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], &[2, 0x01, 0x00, 0x04], "PULL_ACK");
            peer
        }

        /// The token of the next `PULL_RESP`, if one comes within `within`.
        async fn pull_resp(&self, within: Duration) -> Option<u16> {
            let mut buf = [0u8; 2048];
            let deadline = tokio::time::Instant::now() + within;
            loop {
                let (n, _) = tokio::time::timeout_at(deadline, self.socket.recv_from(&mut buf))
                    .await
                    .ok()?
                    .unwrap();
                if n >= 4 && buf[3] == 0x03 {
                    return Some(u16::from_le_bytes([buf[1], buf[2]]));
                }
            }
        }

        async fn tx_ack_from(&self, gateway: [u8; 8], token: u16, error: &str) {
            let mut b = vec![2];
            b.extend_from_slice(&token.to_le_bytes());
            b.push(5);
            b.extend_from_slice(&gateway);
            b.extend_from_slice(format!(r#"{{"txpk_ack":{{"error":"{}"}}}}"#, error).as_bytes());
            self.socket.send_to(&b, self.backend).await.unwrap();
        }

        async fn tx_ack(&self, token: u16, error: &str) {
            self.tx_ack_from(GATEWAY, token, error).await
        }
    }

    async fn backend(tx_ack_timeout: Duration) -> Arc<Backend> {
        let mut conf = Configuration::default();
        conf.backend.semtech_udp.bind = "127.0.0.1:0".into();
        Arc::new(Backend::setup_with(&conf, tx_ack_timeout).await.unwrap())
    }

    fn frame(downlink_id: u32, items: usize) -> gw::DownlinkFrame {
        let item = gw::DownlinkFrameItem {
            phy_payload: vec![0x60, 1, 2, 3],
            tx_info: Some(gw::DownlinkTxInfo {
                frequency: 869_525_000,
                power: 14,
                modulation: Some(gw::Modulation {
                    parameters: Some(gw::modulation::Parameters::Lora(gw::LoraModulationInfo {
                        bandwidth: 125_000,
                        spreading_factor: 12,
                        code_rate: gw::CodeRate::Cr45.into(),
                        polarization_inversion: true,
                        ..Default::default()
                    })),
                }),
                timing: Some(gw::Timing {
                    parameters: Some(gw::timing::Parameters::Immediately(gw::ImmediatelyTimingInfo {})),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        gw::DownlinkFrame {
            downlink_id,
            items: vec![item; items],
            ..Default::default()
        }
    }

    fn statuses(ack: &gw::DownlinkTxAck) -> Vec<gw::TxAckStatus> {
        ack.items.iter().map(|i| i.status()).collect()
    }

    fn pending_len(b: &Backend) -> usize {
        b.state.pending.lock().unwrap().by_token.len()
    }

    fn send(b: &Arc<Backend>, pl: gw::DownlinkFrame) -> tokio::task::JoinHandle<Result<gw::DownlinkTxAck>> {
        let b = b.clone();
        tokio::spawn(async move { b.send_downlink_frame(pl).await })
    }

    const SHORT: Duration = Duration::from_millis(200);
    const WAIT: Duration = Duration::from_secs(2);

    #[tokio::test]
    async fn udp_result_reflects_tx_ack_error() {
        let b = backend(SHORT).await;
        let peer = TestPeer::connect(&b).await;
        let call = send(&b, frame(1, 2));
        let first = peer.pull_resp(WAIT).await.unwrap();
        peer.tx_ack(first, "TOO_LATE").await;
        let second = peer.pull_resp(WAIT).await.unwrap();
        assert_ne!(first, second, "each attempt has its own token");
        peer.tx_ack(second, "NONE").await;
        let ack = call.await.unwrap().unwrap();
        use gw::TxAckStatus::*;
        assert_eq!(statuses(&ack), vec![TooLate, Ok]);
        assert_eq!(ack.downlink_id, 1);
    }

    #[tokio::test]
    async fn udp_tx_ack_timeout_behaviour() {
        let b = backend(SHORT).await;
        let peer = TestPeer::connect(&b).await;
        let started = tokio::time::Instant::now();
        let ack = b.send_downlink_frame(frame(2, 2)).await.unwrap();
        use gw::TxAckStatus::*;
        assert_eq!(statuses(&ack), vec![Ok, Ignored], "assumed accepted; the second item untried");
        assert!(started.elapsed() >= SHORT);
        assert_eq!(pending_len(&b), 0);
        let addr = peer.socket.local_addr().unwrap();
        assert!(b.state.no_tx_ack_warned.lock().unwrap().contains(&addr));
        // A second silent downlink: still assumed accepted, warned about once in all.
        let ack = b.send_downlink_frame(frame(3, 1)).await.unwrap();
        assert_eq!(statuses(&ack), vec![Ok]);
        assert_eq!(b.state.no_tx_ack_warned.lock().unwrap().len(), 1);
        // One PULL_RESP per downlink: the second item of the first was never tried.
        let mut pull_resps = 0;
        while peer.pull_resp(Duration::from_millis(50)).await.is_some() {
            pull_resps += 1;
        }
        assert_eq!(pull_resps, 2);
    }

    #[tokio::test]
    async fn stale_tx_ack_does_not_retry() {
        let b = backend(WAIT).await;
        let peer = TestPeer::connect(&b).await;
        let call = send(&b, frame(4, 2));
        let first = peer.pull_resp(WAIT).await.unwrap();
        peer.tx_ack(first, "TOO_LATE").await;
        let second = peer.pull_resp(WAIT).await.unwrap();
        // The first attempt's TX_ACK again: it resolves nothing and sends nothing.
        peer.tx_ack(first, "TOO_LATE").await;
        peer.tx_ack(second, "NONE").await;
        let ack = call.await.unwrap().unwrap();
        use gw::TxAckStatus::*;
        assert_eq!(statuses(&ack), vec![TooLate, Ok]);
        assert_eq!(peer.pull_resp(Duration::from_millis(500)).await, None, "no third PULL_RESP");
    }

    #[tokio::test]
    async fn duplicate_tx_ack_is_ignored() {
        let b = backend(WAIT).await;
        let peer = TestPeer::connect(&b).await;
        let call = send(&b, frame(5, 2));
        let token = peer.pull_resp(WAIT).await.unwrap();
        peer.tx_ack(token, "NONE").await;
        peer.tx_ack(token, "NONE").await;
        let ack = call.await.unwrap().unwrap();
        use gw::TxAckStatus::*;
        assert_eq!(statuses(&ack), vec![Ok, Ignored]);
        assert_eq!(peer.pull_resp(Duration::from_millis(300)).await, None, "exactly one PULL_RESP");
    }

    #[tokio::test]
    async fn pending_entry_removed_after_final_result() {
        let b = backend(SHORT).await;
        let peer = TestPeer::connect(&b).await;

        let call = send(&b, frame(6, 1));
        let t = peer.pull_resp(WAIT).await.unwrap();
        peer.tx_ack(t, "NONE").await;
        call.await.unwrap().unwrap();
        assert_eq!(pending_len(&b), 0, "after OK");

        let call = send(&b, frame(7, 2));
        for _ in 0..2 {
            let t = peer.pull_resp(WAIT).await.unwrap();
            peer.tx_ack(t, "COLLISION_PACKET").await;
        }
        call.await.unwrap().unwrap();
        assert_eq!(pending_len(&b), 0, "after every item failed");

        b.send_downlink_frame(frame(8, 1)).await.unwrap();
        assert_eq!(pending_len(&b), 0, "after a timeout");
    }

    #[tokio::test]
    async fn pending_entry_removed_on_send_error() {
        let b = backend(SHORT).await;
        // Without SO_BROADCAST the socket refuses to send to the broadcast address.
        b.state.set_pull_addr(&"255.255.255.255:1700".parse().unwrap()).await;
        assert!(b.send_downlink_frame(frame(9, 1)).await.is_err());
        assert_eq!(pending_len(&b), 0);
    }

    /// Before the forwarder's first `PULL_DATA` there is nowhere to send to: the duty
    /// cycle may release the downlink's airtime.
    #[tokio::test]
    async fn no_pull_address_is_not_sent() {
        let b = backend(SHORT).await;
        let err = b.send_downlink_frame(frame(11, 1)).await.unwrap_err();
        assert!(err.downcast_ref::<NotSent>().is_some(), "{:#}", err);
    }

    #[tokio::test]
    async fn failed_first_pull_resp_is_not_sent() {
        let b = backend(SHORT).await;
        b.state.set_pull_addr(&"255.255.255.255:1700".parse().unwrap()).await;
        let err = b.send_downlink_frame(frame(12, 1)).await.unwrap_err();
        assert!(err.downcast_ref::<NotSent>().is_some(), "{:#}", err);
    }

    #[tokio::test]
    async fn pending_entry_removed_when_cancelled() {
        let b = backend(Duration::from_secs(1)).await;
        let _peer = TestPeer::connect(&b).await;
        let cancelled = tokio::time::timeout(Duration::from_millis(50), b.send_downlink_frame(frame(10, 1))).await;
        assert!(cancelled.is_err(), "the call was meant to be cancelled while waiting");
        assert_eq!(pending_len(&b), 0);
    }

    #[test]
    fn token_allocator_wraps_and_skips_pending() {
        let mut t = PendingTable {
            next_token: u16::MAX,
            ..Default::default()
        };
        // Tokens 0 and 1 are pending.
        let (r0, _a) = oneshot::channel();
        let (r1, _b) = oneshot::channel();
        t.by_token.insert(0, Pending { downlink_id: 1, item: 0, reply: r0 });
        t.by_token.insert(1, Pending { downlink_id: 1, item: 1, reply: r1 });
        let (first, _c) = t.begin(2, 0).unwrap();
        let (second, _d) = t.begin(2, 1).unwrap();
        assert_eq!((first, second), (u16::MAX, 2));
    }

    #[tokio::test]
    async fn late_ack_for_freed_token_is_ignored() {
        let b = backend(SHORT).await;
        let peer = TestPeer::connect(&b).await;
        // The first downlink's attempt times out, and its token is freed.
        let call = send(&b, frame(11, 1));
        let freed = peer.pull_resp(WAIT).await.unwrap();
        assert_eq!(statuses(&call.await.unwrap().unwrap()), vec![gw::TxAckStatus::Ok]);
        // The next attempt has the next token. The late TX_ACK for the freed one
        // changes nothing; the attempt takes its own.
        let call = send(&b, frame(12, 1));
        let next = peer.pull_resp(WAIT).await.unwrap();
        assert_eq!(next, freed.wrapping_add(1));
        peer.tx_ack(freed, "NONE").await;
        peer.tx_ack(next, "TOO_LATE").await;
        assert_eq!(statuses(&call.await.unwrap().unwrap()), vec![gw::TxAckStatus::TooLate]);
    }

    #[tokio::test]
    async fn dnsched_entries_get_distinct_tokens() {
        let b = backend(WAIT).await;
        let peer = TestPeer::connect(&b).await;
        // Two downlinks with the same downlink_id, as dnsched entries have.
        let first_call = send(&b, frame(0, 1));
        let first = peer.pull_resp(WAIT).await.unwrap();
        let second_call = send(&b, frame(0, 1));
        let second = peer.pull_resp(WAIT).await.unwrap();
        assert_ne!(first, second);
        // Answered in reverse order; each call gets its own result.
        peer.tx_ack(second, "NONE").await;
        peer.tx_ack(first, "TOO_LATE").await;
        assert_eq!(statuses(&second_call.await.unwrap().unwrap()), vec![gw::TxAckStatus::Ok]);
        assert_eq!(statuses(&first_call.await.unwrap().unwrap()), vec![gw::TxAckStatus::TooLate]);
    }

    #[tokio::test]
    async fn tx_ack_from_other_gateway_is_ignored() {
        let b = backend(SHORT).await;
        let peer = TestPeer::connect(&b).await;
        let call = send(&b, frame(13, 1));
        let token = peer.pull_resp(WAIT).await.unwrap();
        peer.tx_ack_from([0xff; 8], token, "TOO_LATE").await;
        // Ignored, so the attempt times out and is assumed accepted.
        assert_eq!(statuses(&call.await.unwrap().unwrap()), vec![gw::TxAckStatus::Ok]);
    }

    fn stat(extra: &str) -> structs::Stat {
        serde_json::from_str(&format!(
            r#"{{"time":"2026-12-03 10:00:00 UTC","rxnb":1,"rxok":1,"rxfw":1,"ackr":100.0,"dwnb":0,"txnb":0{}}}"#,
            extra
        ))
        .unwrap()
    }

    #[test]
    fn udp_stat_location_counts_as_gps() {
        assert!(stat_has_location(&stat(r#","lati":52.0,"long":4.3,"alti":10"#)));
        assert!(stat_has_location(&stat(r#","lati":0.0,"long":4.3"#)));
        assert!(!stat_has_location(&stat(r#","lati":0.0,"long":0.0,"alti":0"#)), "0/0 is no position");
        assert!(!stat_has_location(&stat("")), "no coordinates at all");
    }
}
