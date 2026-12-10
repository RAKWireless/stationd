use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, LazyLock, Mutex, RwLock,
};
use std::time::{Duration, Instant};

use anyhow::Result;
use chirpstack_api::{common, gw};
use log::{debug, error, info, warn};
use tokio::sync::futures::Notified;
use tokio::sync::{Notify, mpsc};

use crate::config::Configuration;
use crate::credentials::{self, Category, FailureStreak, LoadFailure, Source};
use crate::tls;

pub mod discovery;
pub mod dutycycle;
pub mod downlink;
pub mod messages;
pub mod router_config;
pub mod session;
pub mod uplink;
pub mod websocket;

/// Sender for outgoing WebSocket text messages.
static WS_SENDER: LazyLock<RwLock<Option<mpsc::UnboundedSender<String>>>> =
    LazyLock::new(|| RwLock::new(None));

/// Current router_config state (data rate table, filters, etc.).
static ROUTER_CONFIG: LazyLock<RwLock<Option<router_config::RouterConfigState>>> =
    LazyLock::new(|| RwLock::new(None));

/// Last MuxTime received from LNS (for RefTime echo).
static LAST_MUX_TIME: LazyLock<RwLock<Option<f64>>> = LazyLock::new(|| RwLock::new(None));

/// Wakes the open LNS connection so that it closes and the connection loop reconnects.
///
/// `notify_waiters` stores no permit: a request made while no connection is waiting is
/// dropped rather than closing the next connection, which reads the current credentials
/// and URI anyway. The connection loop registers its waiter before it reads them, so a
/// request made while a connection is being set up is not lost.
static RECONNECT: LazyLock<Notify> = LazyLock::new(Notify::new);

/// Why the last reconnect was requested, for the log line of the close.
static RECONNECT_REASON: Mutex<Option<String>> = Mutex::new(None);

/// Asks the open LNS connection to close (code 1000) so that the connection loop
/// reconnects at once, with whatever credentials and URI are then in effect.
pub(crate) fn request_reconnect(reason: &str) {
    *RECONNECT_REASON.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason.to_string());
    RECONNECT.notify_waiters();
}

/// Takes the stored reason. Also called when a connection starts waiting, so that a
/// request nobody was waiting for is never reported for a later connection.
pub(crate) fn take_reconnect_reason() -> Option<String> {
    RECONNECT_REASON.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Whether context caching is enabled (concentratord backend only).
pub(crate) static CONTEXT_CACHING_ENABLED: AtomicBool = AtomicBool::new(false);

/// Serializes tests that mutate the shared cache statics.
#[cfg(test)]
pub(crate) static CACHE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Clears the context cache; used by tests to establish a known-empty state.
#[cfg(test)]
pub(crate) fn clear_context_cache() {
    CONTEXT_CACHE.lock().unwrap().clear();
}

/// TTL for cached rx_info contexts.
const CONTEXT_CACHE_TTL: Duration = Duration::from_secs(60);

/// ChirpStack Gateway Mesh replaces `rx_info.context` on a relayed uplink with
/// `[1,2,3] + relay_id(4) + uplink_id(2)`.
const MESH_CTX_PREFIX: [u8; 3] = [1, 2, 3];
const MESH_CTX_LEN: usize = MESH_CTX_PREFIX.len() + 6;

pub(crate) fn is_mesh_context(context: &[u8]) -> bool {
    context.len() == MESH_CTX_LEN && context[..MESH_CTX_PREFIX.len()] == MESH_CTX_PREFIX
}

/// Discriminator bit for synthesized counters. A real counter is extended within its
/// session but kept below bit 47 (`session::COUNTER_LIMIT`), which keeps the two numbering
/// spaces disjoint.
const SYNTHETIC_XTIME_FLAG: i64 = 1 << 47;

/// Monotonic source for synthesized counters, in microseconds since process start.
static XTIME_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);
/// Last synthesized counter, to guarantee strict monotonicity.
///
/// A mutex rather than an `AtomicI64`: 32-bit targets such as MIPS have no 64-bit
/// atomics, and the counter needs more than 32 bits. Only uplinks that need a synthesized
/// counter (mesh-relayed ones) take this lock, so contention is negligible.
static LAST_SYNTHETIC_US: Mutex<i64> = Mutex::new(0);

/// An `xtime`: the session tag in bits 48-55, the counter in bits 0-47.
pub(crate) fn compose_xtime(tag: u8, counter: i64) -> i64 {
    ((tag as i64) << 48) | (counter & 0x0000_FFFF_FFFF_FFFF)
}

/// A strictly increasing counter for an uplink that carries no concentrator timestamp,
/// flagged with bit 47.
fn synthetic_counter() -> i64 {
    let now_us = XTIME_EPOCH.elapsed().as_micros() as i64 & 0x0000_7FFF_FFFF_FFFF;
    // Strictly increasing even if two uplinks land in the same microsecond.
    let unique = {
        let mut last = LAST_SYNTHETIC_US.lock().unwrap();
        *last = if now_us > *last { now_us } else { *last + 1 };
        *last
    };
    SYNTHETIC_XTIME_FLAG | unique
}

/// The `xtime` for an uplink, or `None` when it must be dropped: a backend counter reset
/// was found, and the session that replaces it starts with the next LNS connection.
///
/// For a plain concentratord or UDP context, the first four bytes are the backend's 32-bit
/// counter. Within a session it is extended past its wrap (`session::observe_uplink`), and
/// before the first wrap the value is the raw counter, as it always was.
///
/// A mesh-relayed context carries no timestamp at all: the mesh proxy overwrote it, and
/// `UplinkRxInfo` has no other counter field. Deriving `count_us` from those bytes yields
/// `[1,2,3,relay_id[0]]`, a constant, so every uplink collapses onto one cache key. Instead
/// synthesize a strictly increasing microsecond counter. This is safe because `xtime` is an
/// opaque correlation token to the LNS and downlinks are scheduled with `Delay` timing
/// relative to the context, never from `xtime`.
pub(crate) fn uplink_xtime(context: &[u8]) -> Option<i64> {
    if is_mesh_context(context) || context.len() < 4 {
        return Some(compose_xtime(session::current(), synthetic_counter()));
    }
    let raw = u32::from_be_bytes([context[0], context[1], context[2], context[3]]);
    match session::observe_uplink(raw) {
        session::UplinkTime::Forward { tag, counter } => Some(compose_xtime(tag, counter)),
        session::UplinkTime::Drop => None,
    }
}

/// Removes cached contexts of every session but `keep_tag`: their counters are on a base
/// that no longer exists.
pub(crate) fn purge_context_cache(keep_tag: u8) {
    let mut cache = CONTEXT_CACHE.lock().unwrap();
    let before = cache.len();
    cache.retain(|xtime, _| ((xtime >> 48) & 0xFF) as u8 == keep_tag);
    if cache.len() < before {
        debug!(
            "Purged {} cached contexts of earlier sessions",
            before - cache.len()
        );
    }
}

/// Set once the backend has delivered GPS time or a GPS location. Never cleared: a GPS
/// that loses its fix still exists.
pub(crate) static BACKEND_GPS_SEEN: AtomicBool = AtomicBool::new(false);

/// Records that the backend reports GPS; `gps` is advertised from the next connection.
pub(crate) fn note_backend_gps(how: &str) {
    if !BACKEND_GPS_SEEN.swap(true, Ordering::Relaxed) {
        info!(
            "Backend reports GPS ({}); `gps` is advertised from the next LNS connection",
            how
        );
    }
}

/// The `features` of the `version` message.
pub(crate) fn version_features() -> String {
    if BACKEND_GPS_SEEN.load(Ordering::Relaxed) {
        "gps".to_string()
    } else {
        String::new()
    }
}

/// A location from a GPS fix. Both backends also label configured static coordinates as
/// GPS; those count too, as there is no way to tell them apart. 0/0 is "no fix".
pub(crate) fn is_gps_location(loc: &common::Location) -> bool {
    loc.source() == common::LocationSource::Gps && (loc.latitude != 0.0 || loc.longitude != 0.0)
}

/// Cache of full rx_info.context blobs, keyed by xtime.
#[allow(clippy::type_complexity)]
static CONTEXT_CACHE: LazyLock<Mutex<HashMap<i64, (Vec<u8>, Instant)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Stores a context blob and returns the resulting number of cached entries.
pub(crate) fn cache_context(xtime: i64, context: Vec<u8>) -> usize {
    let mut cache = CONTEXT_CACHE.lock().unwrap();
    cache.insert(xtime, (context, Instant::now()));
    cache.len()
}

pub fn get_cached_context(xtime: i64) -> Option<Vec<u8>> {
    if !CONTEXT_CACHING_ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    CONTEXT_CACHE
        .lock()
        .unwrap()
        .get(&xtime)
        .map(|(ctx, _)| ctx.clone())
}

fn sweep_context_cache() {
    let now = Instant::now();
    let mut cache = CONTEXT_CACHE.lock().unwrap();
    let before = cache.len();
    cache.retain(|_, (_, inserted)| now.duration_since(*inserted) < CONTEXT_CACHE_TTL);
    let expired = before - cache.len();

    if expired > 0 {
        debug!(
            "Swept context cache, expired: {}, entries: {}",
            expired,
            cache.len()
        );
    }
}

pub async fn setup(conf: &Configuration) -> Result<()> {
    credentials::prepare(conf);
    session::set_backend(conf.backend.enabled.to_string());
    let gateway_id = crate::backend::get_gateway_id().await?;
    let conf = Arc::new(conf.clone());

    if conf.backend.concentratord.context_caching {
        CONTEXT_CACHING_ENABLED.store(true, Ordering::Relaxed);
        info!("Context caching enabled for concentratord backend");
        tokio::spawn(async {
            let mut ticker = tokio::time::interval(Duration::from_secs(30));
            loop {
                ticker.tick().await;
                sweep_context_cache();
            }
        });
    }

    tokio::spawn({
        let conf = conf.clone();
        let gateway_id = gateway_id.clone();
        async move {
            connection_loop(conf, gateway_id).await;
        }
    });

    Ok(())
}

/// The discovery base: an explicit `discovery_endpoint`, otherwise the TC URI in use.
fn discovery_base(conf: &Configuration, tc_uri: &str) -> String {
    if !conf.lns.discovery_endpoint.is_empty() {
        conf.lns.discovery_endpoint.clone()
    } else {
        tc_uri.to_string()
    }
}

/// Records a failed attempt with a CUPS-provided set, and warns once when it looks like the
/// set is the problem.
fn note_failure(streak: &mut FailureStreak, tc: &credentials::CredSet, conf: &Configuration, err: &anyhow::Error) {
    if tc.source != Source::Cups || !credentials::tls_or_auth_failure(err) {
        return;
    }
    if let Some(generation) = tc.generation
        && streak.failed(generation)
    {
        warn!(
            "{}",
            credentials::streak_warning("LNS connection attempts", tc, &conf.cups.credentials_dir)
        );
    }
}

/// Registers a connection attempt's reconnect waiter, after its session has started.
/// From here on a reconnect request closes this attempt's connection. Returns false when
/// a backend reset was found since the session started: its request found no waiter, so
/// the attempt must start over with a new session.
fn watch_reconnects(mut notified: Pin<&mut Notified<'_>>) -> bool {
    notified.as_mut().enable();
    // A reason stored while no connection was waiting must not be reported for this one.
    take_reconnect_reason();
    !session::suspended()
}

async fn connection_loop(conf: Arc<Configuration>, gateway_id: String) {
    let mut streak = FailureStreak::default();
    loop {
        // Each connection attempt starts a new session: a new tag and a fresh counter base.
        session::start_new_session();

        // Wait for reconnect requests from here on, before the set is read: a CUPS commit
        // or a backend reset while this attempt is being set up then closes the connection
        // instead of leaving it on the old set or the old counter base.
        let notified = RECONNECT.notified();
        tokio::pin!(notified);
        if !watch_reconnects(notified.as_mut()) {
            debug!("Backend reset while the connection attempt started; starting over");
            continue;
        }

        let tc = credentials::effective(&conf, Category::Tc);
        let loaded = tc.token_headers().and_then(|headers| {
            let elements = tc.tls_elements()?;
            let built = tls::client_config(&elements, tls::Fallback::SystemRoots)?;
            Ok((headers, built))
        });
        let (auth_headers, built) = match loaded {
            Ok(loaded) => loaded,
            Err(e) => {
                let e = e.context(LoadFailure(Category::Tc));
                error!("{:#}", e);
                note_failure(&mut streak, &tc, &conf, &e);
                tokio::time::sleep(conf.lns.reconnect_interval).await;
                continue;
            }
        };
        info!("LNS credentials {}", tc.summary(&built.summary));
        let tls_connector = Arc::new(built.config);

        // Resolve the MUXS URI via router discovery.
        // The BasicStation protocol always performs discovery first: the gateway
        // opens a WebSocket to <server>/router-info, sends {"router":"<id6>"},
        // and receives the actual MUXS WebSocket URI in response.
        let discovery_base = discovery_base(&conf, &tc.uri);
        if discovery_base.is_empty() {
            error!("No LNS server URI configured");
            tokio::time::sleep(conf.lns.reconnect_interval).await;
            continue;
        }

        info!("Performing router discovery, endpoint: {}", discovery_base);
        let muxs_uri = match discovery::discover(&discovery_base, &gateway_id, &auth_headers, tls_connector.clone()).await {
            Ok(uri) => {
                info!("Router discovery succeeded, muxs_uri: {}", uri);
                uri
            }
            Err(e) => {
                error!("Router discovery failed: {}", e);
                note_failure(&mut streak, &tc, &conf, &e);
                tokio::time::sleep(conf.lns.reconnect_interval).await;
                continue;
            }
        };

        info!("Connecting to LNS, uri: {}", muxs_uri);

        let mut version_sent = false;
        let result = websocket::run(
            &conf,
            &muxs_uri,
            &gateway_id,
            &auth_headers,
            tls_connector,
            notified.as_mut(),
            &mut version_sent,
        )
        .await;
        if version_sent {
            streak.succeeded();
        }
        match result {
            Ok(()) => {
                info!("WebSocket connection closed");
            }
            Err(e) => {
                error!("WebSocket connection error: {}", e);
                if !version_sent {
                    note_failure(&mut streak, &tc, &conf, &e);
                }
            }
        }

        // Clear WS sender on disconnect.
        {
            let mut sender = WS_SENDER.write().unwrap();
            *sender = None;
        }

        // Clear router config on disconnect.
        {
            let mut rc = ROUTER_CONFIG.write().unwrap();
            *rc = None;
        }

        info!(
            "Reconnecting in {:?}",
            conf.lns.reconnect_interval
        );
        tokio::time::sleep(conf.lns.reconnect_interval).await;
    }
}

/// Send an uplink frame to the LNS via the WebSocket connection.
pub async fn send_uplink(frame: &gw::UplinkFrame) -> Result<()> {
    // Whether the backend has GPS is noted for every uplink, connected or not, so that the
    // next `version` message can say so.
    if let Some(rx_info) = &frame.rx_info {
        if let Some(gps) = &rx_info.time_since_gps_epoch {
            note_backend_gps("time");
            // The backend's GPS time is a better clock than the host's for GPS-timed
            // downlinks, which the duty cycle must place within 2 s.
            dutycycle::note_uplink_gps(gps.seconds * 1_000_000 + gps.nanos as i64 / 1000);
        }
        if rx_info.location.as_ref().is_some_and(is_gps_location) {
            note_backend_gps("location");
        }
    }

    let uplink_id = frame.rx_info.as_ref().map(|v| v.uplink_id).unwrap_or_default();
    // A gateway in range sends downlinks that this radio hears too: normal traffic, so
    // dropped quietly, and before anything is cached or counted for it.
    if let Some((mtype, what)) = uplink::not_forwarded(&frame.phy_payload) {
        debug!("Not forwarding {} (MType {}), uplink_id: {}", what, mtype, uplink_id);
        return Ok(());
    }
    info!("Received uplink frame, uplink_id: {}", uplink_id);

    let sender = {
        let s = WS_SENDER.read().unwrap();
        s.clone()
    };

    let sender = match sender {
        Some(s) => s,
        None => {
            debug!("WebSocket not connected, dropping uplink");
            return Ok(());
        }
    };

    let rc = {
        let rc = ROUTER_CONFIG.read().unwrap();
        rc.clone()
    };

    let rc = match rc {
        Some(rc) => rc,
        None => {
            debug!("No router_config received yet, dropping uplink");
            return Ok(());
        }
    };

    let ref_time = {
        let mt = LAST_MUX_TIME.read().unwrap();
        *mt
    };

    // Single source of truth: the same xtime is cached as the key and reported to the LNS,
    // so the insert key and the value the LNS echoes back can never diverge.
    let context: &[u8] = frame
        .rx_info
        .as_ref()
        .map(|rx| rx.context.as_slice())
        .unwrap_or(&[]);
    let Some(xtime) = uplink_xtime(context) else {
        debug!("Dropping uplink: the backend counter was reset and the LNS connection is reopening");
        return Ok(());
    };

    if CONTEXT_CACHING_ENABLED.load(Ordering::Relaxed)
        && let Some(rx_info) = &frame.rx_info
        && !rx_info.context.is_empty()
    {
        let entries = cache_context(xtime, rx_info.context.clone());

        debug!(
            "Cached uplink context, xtime: {}, synthetic: {}, context: {}, len: {}, entries: {}",
            xtime,
            is_mesh_context(&rx_info.context),
            hex::encode(&rx_info.context),
            rx_info.context.len(),
            entries
        );
    }

    let msg = uplink::frame_to_json(frame, &rc, ref_time, xtime)?;
    debug!(
        "Forwarding uplink, xtime: {:#x}, session: {}, gpstime: {}",
        xtime,
        (xtime >> 48) & 0xFF,
        frame
            .rx_info
            .as_ref()
            .and_then(|rx| rx.time_since_gps_epoch.as_ref())
            .map_or(0, |d| d.seconds * 1_000_000 + d.nanos as i64 / 1_000)
    );

    // Clear MuxTime after using it.
    if ref_time.is_some() {
        let mut mt = LAST_MUX_TIME.write().unwrap();
        *mt = None;
    }

    sender
        .send(msg)
        .map_err(|e| anyhow!("Send WebSocket message error: {}", e))?;

    Ok(())
}

/// Send a text message to the LNS via the WebSocket connection.
pub fn send_ws_message(msg: String) -> Result<()> {
    let sender = {
        let s = WS_SENDER.read().unwrap();
        s.clone()
    };

    let sender = match sender {
        Some(s) => s,
        None => {
            debug!("WebSocket not connected, dropping message");
            return Ok(());
        }
    };

    sender
        .send(msg)
        .map_err(|e| anyhow!("Send WebSocket message error: {}", e))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesh_context_detected() {
        // [1,2,3] + relay_id(4) + uplink_id(2)
        assert!(is_mesh_context(&[1, 2, 3, 0xf1, 0x0c, 0xab, 0x4e, 0x02, 0xee]));
    }

    #[test]
    fn non_mesh_contexts_rejected() {
        // The 4-byte count_us fallback used by the direct concentratord path.
        assert!(!is_mesh_context(&[0x01, 0x02, 0x03, 0xf1]));
        // Right prefix, wrong length.
        assert!(!is_mesh_context(&[1, 2, 3, 4, 5]));
        // Right length, wrong prefix.
        assert!(!is_mesh_context(&[9, 9, 9, 0, 0, 0, 0, 0, 0]));
        assert!(!is_mesh_context(&[]));
    }

    #[test]
    fn discovery_base_rules() {
        let mut conf = Configuration::default();
        conf.lns.server = "wss://configured:8887".into();
        // The TC URI in use: the configured one, or the one CUPS committed.
        assert_eq!(discovery_base(&conf, "wss://configured:8887"), "wss://configured:8887");
        assert_eq!(discovery_base(&conf, "wss://from-cups:8887"), "wss://from-cups:8887");
        // An explicit discovery endpoint wins over either.
        conf.lns.discovery_endpoint = "wss://discovery:8887".into();
        assert_eq!(discovery_base(&conf, "wss://configured:8887"), "wss://discovery:8887");
        assert_eq!(discovery_base(&conf, "wss://from-cups:8887"), "wss://discovery:8887");
    }

    #[tokio::test]
    async fn refused_lns_connection_does_not_count() {
        // A port that nothing listens on: bind it, note it, release it.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let config = tls::client_config(&tls::Elements::default(), tls::Fallback::BundledRoots)
            .unwrap()
            .config;
        let Err(err) = tokio_tungstenite::connect_async_tls_with_config(
            format!("wss://127.0.0.1:{}/router-info", port),
            None,
            false,
            Some(tokio_tungstenite::Connector::Rustls(Arc::new(config))),
        )
        .await
        else {
            panic!("connected to a port nothing listens on");
        };
        let err = anyhow::Error::new(err).context("Router discovery");
        assert!(!credentials::tls_or_auth_failure(&err), "{:#}", err);
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    /// Reset the shared statics to a defined state before each test. The lock also
    /// serialises the tests that drive the process-wide session state and reconnect
    /// signal: every session change purges the context cache.
    fn setup(caching: bool) -> std::sync::MutexGuard<'static, ()> {
        let guard = CACHE_TEST_LOCK.lock().unwrap();
        clear_context_cache();
        CONTEXT_CACHING_ENABLED.store(caching, Ordering::Relaxed);
        guard
    }

    // -----------------------------------------------------------------------
    // Cache primitive tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_cache_hit() {
        let _g = setup(true);
        let xtime: i64 = 0x0001_AABB_CCDD_EE01;
        let ctx = vec![0x01, 0x02, 0x03, 0x04, 0xAA, 0xBB];
        cache_context(xtime, ctx.clone());
        assert_eq!(get_cached_context(xtime), Some(ctx));
    }

    #[test]
    fn test_cache_miss() {
        let _g = setup(true);
        assert_eq!(get_cached_context(0x0001_DEAD_BEEF_0000), None);
    }

    #[test]
    fn test_caching_disabled_returns_none() {
        let _g = setup(false);
        let xtime: i64 = 0x0001_0000_0000_0042;
        // Insert directly so the entry exists in the map.
        CONTEXT_CACHE
            .lock()
            .unwrap()
            .insert(xtime, (vec![0xAA, 0xBB, 0xCC, 0xDD], Instant::now()));
        // The disabled flag must suppress the lookup.
        assert_eq!(get_cached_context(xtime), None);
    }

    #[test]
    fn test_sweep_removes_expired_entry() {
        let _g = setup(true);
        let xtime: i64 = 0x0001_0000_DEAD_0001;
        // Insert with a timestamp already past the TTL.
        CONTEXT_CACHE.lock().unwrap().insert(
            xtime,
            (
                vec![1, 2, 3, 4],
                Instant::now() - CONTEXT_CACHE_TTL - Duration::from_secs(1),
            ),
        );
        sweep_context_cache();
        assert_eq!(get_cached_context(xtime), None);
    }

    #[test]
    fn test_sweep_retains_fresh_entry() {
        let _g = setup(true);
        let xtime: i64 = 0x0001_0000_CAFE_0001;
        let ctx = vec![5, 6, 7, 8];
        cache_context(xtime, ctx.clone());
        sweep_context_cache();
        assert_eq!(get_cached_context(xtime), Some(ctx));
    }

    // -----------------------------------------------------------------------
    // Distinct xtime per uplink
    // -----------------------------------------------------------------------

    /// A mesh-relayed context: [1,2,3] + relay_id(4) + uplink_id(2).
    fn mesh_ctx(uplink_id: u16) -> Vec<u8> {
        let mut c = vec![1, 2, 3, 0xf1, 0x0c, 0xab, 0x4e];
        c.extend_from_slice(&uplink_id.to_be_bytes());
        c
    }

    /// The pre-fix derivation, kept verbatim so the regression is expressed as a
    /// behavioural difference rather than a compile error.
    fn legacy_xtime(session: u8, context: &[u8]) -> i64 {
        let count_us =
            u32::from_be_bytes([context[0], context[1], context[2], context[3]]) as i64;
        ((session as i64) << 48) | (count_us & 0x0000_FFFF_FFFF_FFFF)
    }

    #[test]
    fn test_legacy_derivation_collapses_mesh_uplinks_onto_one_key() {
        let _g = setup(true);
        // Every relayed uplink from one relay parsed to [1,2,3,relay_id[0]] = 0x010203F1.
        for id in [0x02ee_u16, 0x02ef, 0x02f0, 0x02f1] {
            let ctx = mesh_ctx(id);
            cache_context(legacy_xtime(1, &ctx), ctx);
        }
        assert_eq!(
            CONTEXT_CACHE.lock().unwrap().len(),
            1,
            "pre-fix behaviour: all mesh uplinks collide on a single cache key"
        );
    }

    #[test]
    fn test_mesh_uplinks_get_distinct_keys() {
        let _g = setup(true);
        let ids = [0x02ee_u16, 0x02ef, 0x02f0, 0x02f1];
        for id in ids {
            let ctx = mesh_ctx(id);
            cache_context(compose_xtime(1, synthetic_counter()), ctx);
        }
        assert_eq!(
            CONTEXT_CACHE.lock().unwrap().len(),
            ids.len(),
            "each mesh uplink must occupy its own cache entry"
        );
    }

    #[test]
    fn test_mesh_xtime_is_flagged_and_monotonic() {
        let a = compose_xtime(1, synthetic_counter());
        let b = compose_xtime(1, synthetic_counter());
        assert!(a & SYNTHETIC_XTIME_FLAG != 0, "synthetic values carry bit 47");
        assert!(b > a, "synthesized counters strictly increase");
    }

    #[test]
    fn direct_context_xtime_unchanged_before_first_wrap() {
        // Within the first 32-bit period of a session, a plain 4-byte context gives the
        // xtime it always gave, so direct deployments keep their on-the-wire behaviour.
        let t0 = Instant::now();
        let mut base = session::TimeBase::default();
        let first = 0x0fcd_2e3cu32;
        for raw in [first, 0x0fd7_6d6c, 0x109b_2d6c] {
            let now = t0 + Duration::from_micros((raw - first) as u64);
            let session::Observation::Counter(counter) = base.observe(raw, now) else {
                panic!("not a counter");
            };
            let ctx = raw.to_be_bytes();
            let xtime = compose_xtime(1, counter);
            assert_eq!(xtime, legacy_xtime(1, &ctx));
            assert_eq!(xtime & SYNTHETIC_XTIME_FLAG, 0, "not flagged as synthetic");
        }
    }

    #[test]
    fn test_synthetic_and_real_spaces_cannot_collide() {
        // A real counter is extended within its session but stays below bit 47.
        let real = compose_xtime(1, session::COUNTER_LIMIT - 1);
        let synthetic = compose_xtime(1, synthetic_counter());
        assert_eq!(real & SYNTHETIC_XTIME_FLAG, 0);
        assert!(synthetic & SYNTHETIC_XTIME_FLAG != 0);
        assert_ne!(real, synthetic);
    }

    #[test]
    fn new_session_purges_context_cache() {
        let _g = setup(true);

        // By reconnecting: a new connection's session.
        let old = session::current();
        cache_context(compose_xtime(old, 1_000), vec![1]);
        let new = session::start_new_session();
        cache_context(compose_xtime(new, 2_000), vec![2]);
        assert_eq!(get_cached_context(compose_xtime(old, 1_000)), None);
        assert_eq!(get_cached_context(compose_xtime(new, 2_000)), Some(vec![2]));

        // In place: the restart that applies a channel plan.
        session::expect_backend_restart();
        session::backend_restarted();
        assert_ne!(session::current(), new);
        assert!(!session::suspended());
        assert_eq!(get_cached_context(compose_xtime(new, 2_000)), None, "purged on the switch");
        session::start_new_session();
    }

    #[test]
    fn context_lookup_across_wrap() {
        let _g = setup(true);
        // An uplink just before the 32-bit wrap, in epoch 0 of session 5.
        let uplink = compose_xtime(5, 0xFFFF_FF00);
        let full_ctx = vec![0xFF, 0xFF, 0xFF, 0x00, 0xAA, 0xBB];
        cache_context(uplink, full_ctx.clone());
        // The LNS answers with the uplink xtime plus 1 s, which crosses 2^32.
        let dnmsg_xtime = uplink + 1_000_000;
        assert_eq!((dnmsg_xtime & 0x0000_FFFF_FFFF_FFFF) >> 32, 1);
        // The offset probe finds the uplink one second back.
        assert_eq!(get_cached_context(dnmsg_xtime - 1_000_000), Some(full_ctx));
        assert_eq!(get_cached_context(dnmsg_xtime), None);
    }

    #[test]
    fn version_features_gps_rule() {
        let _g = setup(true);
        BACKEND_GPS_SEEN.store(false, Ordering::Relaxed);
        assert_eq!(version_features(), "");
        note_backend_gps("time");
        assert_eq!(version_features(), "gps");
        BACKEND_GPS_SEEN.store(false, Ordering::Relaxed);
        note_backend_gps("location");
        assert_eq!(version_features(), "gps");
        // Never cleared once seen.
        note_backend_gps("time");
        assert_eq!(version_features(), "gps");
        BACKEND_GPS_SEEN.store(false, Ordering::Relaxed);
    }

    #[test]
    fn stats_location_counts_as_gps() {
        let loc = |source: common::LocationSource, lat: f64, lon: f64| common::Location {
            latitude: lat,
            longitude: lon,
            altitude: 10.0,
            source: source.into(),
            accuracy: 0.0,
        };
        assert!(is_gps_location(&loc(common::LocationSource::Gps, 52.0, 4.3)));
        assert!(is_gps_location(&loc(common::LocationSource::Gps, 0.0, 4.3)));
        assert!(!is_gps_location(&loc(common::LocationSource::Gps, 0.0, 0.0)), "0/0 is no fix");
        assert!(!is_gps_location(&loc(common::LocationSource::Config, 52.0, 4.3)));
        assert!(!is_gps_location(&loc(common::LocationSource::Unknown, 52.0, 4.3)));
    }

    // The reconnect signal: a request reaches the connection whatever it is doing, and a
    // stale one never closes a later connection.

    /// Runs `f` on a runtime of its own, so that a test can hold the session lock around it.
    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn reconnect_watch_request_before_waiter_closes_via_suspended() {
        let _g = setup(true);
        block_on(async {
            session::start_new_session();
            // A reset found after the session started, before the waiter exists: its request
            // reaches no one.
            session::backend_restarted();
            let notified = RECONNECT.notified();
            tokio::pin!(notified);
            assert!(!watch_reconnects(notified.as_mut()), "the attempt starts over");
            assert!(
                tokio::time::timeout(Duration::from_millis(20), notified.as_mut()).await.is_err(),
                "the request itself was not kept"
            );
            session::start_new_session();
            assert!(!session::suspended());
        });
    }

    #[test]
    fn reconnect_watch_request_during_connect_is_kept() {
        let _g = setup(true);
        block_on(async {
            session::start_new_session();
            let notified = RECONNECT.notified();
            tokio::pin!(notified);
            assert!(watch_reconnects(notified.as_mut()));
            // While the connection is being set up, nobody polls the waiter.
            request_reconnect("during connect");
            tokio::time::timeout(Duration::from_millis(20), notified.as_mut())
                .await
                .expect("the request reaches the connection once it waits");
            assert_eq!(take_reconnect_reason().as_deref(), Some("during connect"));
        });
    }

    #[test]
    fn reconnect_watch_request_during_message_is_kept() {
        let _g = setup(true);
        block_on(async {
            session::start_new_session();
            let notified = RECONNECT.notified();
            tokio::pin!(notified);
            assert!(watch_reconnects(notified.as_mut()));
            // The read loop polled the waiter, then went off to handle a message.
            assert!(tokio::time::timeout(Duration::from_millis(5), notified.as_mut()).await.is_err());
            request_reconnect("during a message");
            tokio::time::timeout(Duration::from_millis(20), notified.as_mut())
                .await
                .expect("the request is there when the loop comes back");
            assert_eq!(take_reconnect_reason().as_deref(), Some("during a message"));
        });
    }

    #[test]
    fn reconnect_watch_stale_reason_is_cleared() {
        let _g = setup(true);
        block_on(async {
            // A request while no connection waits: dropped, but its reason was stored.
            request_reconnect("stale");
            session::start_new_session();
            let notified = RECONNECT.notified();
            tokio::pin!(notified);
            assert!(watch_reconnects(notified.as_mut()));
            assert_eq!(take_reconnect_reason(), None, "a later connection never reports it");
            assert!(tokio::time::timeout(Duration::from_millis(20), notified.as_mut()).await.is_err());
        });
    }


    // -----------------------------------------------------------------------
    // xtime encoding round-trip
    // -----------------------------------------------------------------------

    /// The xtime built in send_uplink() must round-trip through the mask used
    /// in build_class_a_downlink() to recover count_us.
    #[test]
    fn test_xtime_encoding_roundtrip() {
        let session: u8 = 0xAB;
        let count_us: u32 = 0x00CA_FE12;
        let xtime = ((session as i64) << 48) | (count_us as i64 & 0x0000_FFFF_FFFF_FFFF);
        let recovered = (xtime & 0x0000_FFFF_FFFF_FFFF) as u32;
        assert_eq!(recovered, count_us);
    }

    /// Session counter in bits [55:48] must not bleed into count_us bits [47:0].
    #[test]
    fn test_xtime_session_bits_are_isolated() {
        for session in [0u8, 1, 127, 255] {
            let count_us: u32 = 0xFFFF_FFFF;
            let xtime = ((session as i64) << 48) | (count_us as i64 & 0x0000_FFFF_FFFF_FFFF);
            let recovered_count = (xtime & 0x0000_FFFF_FFFF_FFFF) as u32;
            let recovered_session = ((xtime >> 48) & 0xFF) as u8;
            assert_eq!(recovered_count, count_us);
            assert_eq!(recovered_session, session);
        }
    }
}
