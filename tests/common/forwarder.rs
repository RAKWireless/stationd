//! The in-process harness: stationd's real backends and LNS client, run against the fakes
//! over real sockets, inside the test process.
//!
//! stationd keeps its state in process-wide statics that cannot be reset (the backend,
//! the WebSocket sender, the session counter, the router configuration, the context
//! cache). So each test binary starts exactly one forwarder, on one runtime that lives as
//! long as the process, and its tests run one at a time. Before each test the harness puts
//! the fakes back to the options the binary chose and makes the forwarder open a fresh LNS
//! connection. A test needing other options goes in its own binary.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;
use stationd::config::{BackendType, Configuration};

#[cfg(feature = "concentratord")]
use super::concentratord;
use super::sim::UplinkSpec;
use super::{lns, logs, msgs, pki, tls, udp_forwarder};

pub const GATEWAY_ID: &str = "0016c001f156d7e5";
const START_TIMEOUT: Duration = Duration::from_secs(20);
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
const QUIET: Duration = Duration::from_millis(200);
const IDLE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    #[cfg(feature = "concentratord")]
    Concentratord,
    #[cfg(feature = "semtech_udp")]
    SemtechUdp,
}

/// What one test binary's forwarder and fakes look like. `reset()` returns the fakes to
/// these options before every test.
#[derive(Clone)]
pub struct Setup {
    pub backend: BackendKind,
    /// Serve the LNS over TLS with these server files; the forwarder trusts `ca.pem`.
    pub lns_tls: Option<tls::Tls>,
    /// The forwarder presents `client.pem` to the LNS.
    pub client_cert: bool,
    /// A last change to the forwarder's configuration.
    pub tweak: fn(&mut Configuration),
    #[cfg(feature = "concentratord")]
    pub ack: concentratord::AckPolicy,
    pub response_delay: Duration,
    pub restart_on_configuration: bool,
    pub start_count_us: u32,
    pub restart_start_count_us: u32,
    pub tx_ack: udp_forwarder::TxAckPolicy,
    /// The `router_config` the LNS sends on every connection, made afresh each time for a
    /// current `MuxTime`.
    pub router_config: fn() -> Value,
    /// The fake Concentratord stamps uplinks with GPS time from the system clock.
    pub gps_time: bool,
    /// The fake Concentratord restarts once the forwarder's backend is up and subscribed,
    /// before its LNS client starts: a restart that began before the forwarder did, as
    /// when stationd is restarted just after it sent a plan.
    pub restart_at_start: bool,
}

impl Setup {
    fn new(backend: BackendKind) -> Setup {
        Setup {
            backend,
            lns_tls: None,
            client_cert: false,
            tweak: |_| {},
            #[cfg(feature = "concentratord")]
            ack: concentratord::AckPolicy::default(),
            response_delay: Duration::ZERO,
            restart_on_configuration: false,
            start_count_us: 0,
            restart_start_count_us: 0,
            tx_ack: udp_forwarder::TxAckPolicy::default(),
            router_config: msgs::eu868_router_config,
            gps_time: false,
            restart_at_start: false,
        }
    }

    #[cfg(feature = "concentratord")]
    pub fn concentratord() -> Setup {
        Setup::new(BackendKind::Concentratord)
    }

    #[cfg(feature = "semtech_udp")]
    pub fn semtech_udp() -> Setup {
        Setup::new(BackendKind::SemtechUdp)
    }

    pub fn restart_on_configuration(mut self, on: bool) -> Setup {
        self.restart_on_configuration = on;
        self
    }

    #[cfg(feature = "concentratord")]
    pub fn ack(mut self, p: concentratord::AckPolicy) -> Setup {
        self.ack = p;
        self
    }

    pub fn response_delay(mut self, d: Duration) -> Setup {
        self.response_delay = d;
        self
    }

    pub fn start_count_us(mut self, v: u32) -> Setup {
        self.start_count_us = v;
        self
    }

    pub fn restart_start_count_us(mut self, v: u32) -> Setup {
        self.restart_start_count_us = v;
        self
    }

    pub fn tx_ack(mut self, p: udp_forwarder::TxAckPolicy) -> Setup {
        self.tx_ack = p;
        self
    }

    pub fn lns_tls(mut self, tls: tls::Tls, client_cert: bool) -> Setup {
        self.lns_tls = Some(tls);
        self.client_cert = client_cert;
        self
    }

    pub fn tweak(mut self, f: fn(&mut Configuration)) -> Setup {
        self.tweak = f;
        self
    }

    pub fn router_config(mut self, f: fn() -> Value) -> Setup {
        self.router_config = f;
        self
    }

    pub fn gps_time(mut self, on: bool) -> Setup {
        self.gps_time = on;
        self
    }

    pub fn restart_at_start(mut self, on: bool) -> Setup {
        self.restart_at_start = on;
        self
    }
}

pub struct Harness {
    pub lns: lns::FakeLns,
    #[cfg(feature = "concentratord")]
    pub concentratord: Option<concentratord::Handle>,
    pub udp: Option<udp_forwarder::Handle>,
    pub conf: Configuration,
    pub logs: &'static logs::Capture,
    setup: Setup,
    rt: tokio::runtime::Runtime,
    serial: Mutex<()>,
    next_diid: AtomicU32,
    _tmp: tempfile::TempDir,
}

struct Fakes {
    #[cfg(feature = "concentratord")]
    concentratord: Option<concentratord::Handle>,
    udp: Option<udp_forwarder::Handle>,
}

struct Booted {
    lns: lns::FakeLns,
    #[cfg(feature = "concentratord")]
    concentratord: Option<concentratord::Handle>,
    udp: Option<udp_forwarder::Handle>,
    conf: Configuration,
}

impl Harness {
    /// Starts the fakes and the forwarder, and waits until the forwarder is connected and
    /// configured. Panics with the forwarder's last log lines if that takes over 20 s.
    pub fn start(setup: Setup) -> Harness {
        let logs = logs::install();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("build the harness runtime");
        let tmp = tempfile::tempdir().expect("create a temporary directory");

        let booted = rt.block_on(async {
            tokio::time::timeout(START_TIMEOUT, boot(&setup, tmp.path(), logs))
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("not up within {:?}", START_TIMEOUT)))
        });
        let booted = match booted {
            Ok(b) => b,
            Err(e) => panic!(
                "the harness did not start: {:#}\n--- last forwarder log lines ---\n{}",
                e,
                logs.tail(60).join("\n")
            ),
        };

        Harness {
            lns: booted.lns,
            #[cfg(feature = "concentratord")]
            concentratord: booted.concentratord,
            udp: booted.udp,
            conf: booted.conf,
            logs,
            setup,
            rt,
            serial: Mutex::new(()),
            next_diid: AtomicU32::new(0),
            _tmp: tmp,
        }
    }

    /// Runs one test: takes the binary's lock (even if an earlier test panicked holding
    /// it), resets, then runs `body`. An error fails the test with the forwarder's last
    /// log lines.
    pub fn run(&'static self, body: impl AsyncFnOnce(&'static Harness) -> Result<()>) {
        let _serial = self.serial.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let result = self.rt.block_on(async {
            self.reset().await.context("reset before the test")?;
            body(self).await
        });
        if let Err(e) = result {
            panic!(
                "{:#}\n--- last forwarder log lines ---\n{}",
                e,
                self.logs.tail(60).join("\n")
            );
        }
    }

    /// Returns the fakes to this binary's `Setup` and makes the forwarder reconnect, then
    /// clears every recording.
    pub async fn reset(&self) -> Result<()> {
        // A reply still owed from the previous test, such as a delayed one, must not land
        // in the next test's recordings.
        #[cfg(feature = "concentratord")]
        if let Some(c) = &self.concentratord {
            tokio::task::block_in_place(|| c.wait_idle(QUIET, IDLE_TIMEOUT))?;
        }
        if let Some(u) = &self.udp {
            u.wait_idle(QUIET, IDLE_TIMEOUT).await?;
        }

        // Restore before closing, so that a configuration reply left at `Drop` cannot
        // block the reconnection below.
        #[cfg(feature = "concentratord")]
        let before = self.concentratord.as_ref().map(|c| {
            c.restore_defaults();
            (c.applied(), c.restarts())
        });
        if let Some(u) = &self.udp {
            u.set_tx_ack(self.setup.tx_ack.clone());
        }
        self.lns.set_router_config(Some((self.setup.router_config)()));

        self.lns.clear();
        self.logs.clear();
        self.lns.close().await?;
        self.lns
            .wait_version(STEP_TIMEOUT)
            .await
            .context("the forwarder did not reconnect")?;
        self.wait_configured(
            #[cfg(feature = "concentratord")]
            before,
        )
        .await?;

        #[cfg(feature = "concentratord")]
        if let Some(c) = &self.concentratord {
            c.clear();
        }
        if let Some(u) = &self.udp {
            u.clear();
        }
        self.lns.clear();
        self.logs.clear();
        Ok(())
    }

    async fn wait_configured(&self, #[cfg(feature = "concentratord")] before: Option<(u32, u32)>) -> Result<()> {
        wait_configured(
            self.logs,
            #[cfg(feature = "concentratord")]
            self.concentratord.as_ref().zip(before),
            self.setup.restart_on_configuration,
        )
        .await
    }

    /// Publishes an uplink through the fake backend and returns its counter value.
    pub async fn publish(&self, up: UplinkSpec) -> Result<u32> {
        #[cfg(feature = "concentratord")]
        if let Some(c) = &self.concentratord {
            return Ok(c.publish_uplink(up));
        }
        if let Some(u) = &self.udp {
            return u.push_uplink(up).await;
        }
        anyhow::bail!("no fake backend")
    }

    /// Publishes an uplink and returns the `updf` the forwarder sent for it.
    pub async fn uplink(&self, up: UplinkSpec) -> Result<Value> {
        self.publish(up).await?;
        self.lns.recv("updf", Duration::from_secs(5)).await
    }

    /// A `diid` no earlier test in this binary has used, so a late message from one can
    /// never be mistaken for this test's.
    pub fn next_diid(&self) -> i64 {
        self.next_diid.fetch_add(1, Ordering::Relaxed) as i64 + 1
    }
}

async fn boot(setup: &Setup, tmp: &std::path::Path, logs: &'static logs::Capture) -> Result<Booted> {
    let lns = lns::FakeLns::start(lns::Options {
        bind: None,
        tls: setup.lns_tls.clone(),
        router_config: Some((setup.router_config)()),
    })
    .await?;

    let mut conf = Configuration::default();
    conf.backend.gateway_id = GATEWAY_ID.into();
    conf.lns.server = lns.server_uri();
    conf.lns.reconnect_interval = Duration::from_millis(100);
    if setup.lns_tls.is_some() {
        conf.lns.ca_cert = pki::path_str("ca.pem");
        if setup.client_cert {
            conf.lns.tls_cert = pki::path_str("client.pem");
            conf.lns.tls_key = pki::path_str("client.key.pkcs8.pem");
        }
    }
    conf.cups.credentials_dir = tmp.to_string_lossy().into_owned();

    stationd::metadata::setup(&conf)?;

    let fakes = match setup.backend {
        #[cfg(feature = "concentratord")]
        BackendKind::Concentratord => {
            let handle = concentratord::Handle::spawn(concentratord::Options {
                gateway_id: GATEWAY_ID.into(),
                start_count_us: setup.start_count_us,
                ack: setup.ack.clone(),
                response_delay: setup.response_delay,
                restart_start_count_us: setup.restart_start_count_us,
                restart_on_configuration: setup.restart_on_configuration,
                gps_time: setup.gps_time,
                ..Default::default()
            })?;
            conf.backend.enabled = BackendType::Concentratord;
            conf.backend.concentratord.event_url = handle.event_endpoint();
            conf.backend.concentratord.command_url = handle.command_endpoint();
            // The fake takes commands at once after a plan, and most binaries have it not
            // restart at all, so a hold would only refuse their downlinks. Binaries that
            // test the hold set one in their tweak.
            conf.backend.concentratord.restart_hold = Duration::ZERO;
            (setup.tweak)(&mut conf);
            stationd::backend::setup(&conf).await?;
            if setup.restart_at_start {
                tokio::task::block_in_place(|| handle.wait_subscriber(STEP_TIMEOUT))?;
                handle.restart();
            }
            Fakes {
                concentratord: Some(handle),
                udp: None,
            }
        }
        #[cfg(feature = "semtech_udp")]
        BackendKind::SemtechUdp => {
            conf.backend.enabled = BackendType::SemtechUdp;
            (setup.tweak)(&mut conf);
            // The free port is found by binding and releasing it, so another process can
            // take it before stationd binds. stationd fails before it stores its backend,
            // so a retry with a fresh port is safe.
            let mut last_error = None;
            for _ in 0..3 {
                let port = std::net::UdpSocket::bind("127.0.0.1:0")?.local_addr()?.port();
                conf.backend.semtech_udp.bind = format!("127.0.0.1:{}", port);
                match stationd::backend::setup(&conf).await {
                    Ok(()) => {
                        last_error = None;
                        break;
                    }
                    Err(e) => last_error = Some(e),
                }
            }
            if let Some(e) = last_error {
                return Err(e.context("bind the Semtech UDP backend"));
            }
            let handle = udp_forwarder::Handle::spawn(udp_forwarder::Options {
                gateway_id: GATEWAY_ID.into(),
                target: conf.backend.semtech_udp.bind.parse()?,
                start_count_us: setup.start_count_us,
                pull_interval: Duration::from_secs(2),
                tx_ack: setup.tx_ack.clone(),
            })
            .await?;
            handle.wait_pull_ack(STEP_TIMEOUT).await?;
            Fakes {
                #[cfg(feature = "concentratord")]
                concentratord: None,
                udp: Some(handle),
            }
        }
    };
    #[cfg(feature = "concentratord")]
    let concentratord_handle = fakes.concentratord;
    let udp_handle = fakes.udp;

    stationd::lns::setup(&conf).await?;
    if conf.cups.enabled {
        stationd::cups::setup(&conf).await?;
    }

    lns.wait_version(START_TIMEOUT).await?;
    wait_configured(
        logs,
        #[cfg(feature = "concentratord")]
        concentratord_handle.as_ref().map(|c| (c, (0, 0))),
        setup.restart_on_configuration,
    )
    .await?;

    #[cfg(feature = "concentratord")]
    if let Some(c) = &concentratord_handle {
        c.clear();
    }
    if let Some(u) = &udp_handle {
        u.clear();
    }
    lns.clear();
    logs.clear();

    Ok(Booted {
        lns,
        #[cfg(feature = "concentratord")]
        concentratord: concentratord_handle,
        udp: udp_handle,
        conf,
    })
}

/// Waits until the forwarder has taken the `router_config` of its new connection: for
/// Concentratord, until the fake has applied one more configuration (and, with restart on
/// configuration, restarted, seen the forwarder subscribe again, and the forwarder has
/// switched its session for that restart, so that a test's own restart is never mistaken
/// for the expected one).
async fn wait_configured(
    logs: &'static logs::Capture,
    #[cfg(feature = "concentratord")] concentratord: Option<(&concentratord::Handle, (u32, u32))>,
    restart_on_configuration: bool,
) -> Result<()> {
    logs.wait_for("Received router_config", STEP_TIMEOUT).await?;

    #[cfg(feature = "concentratord")]
    if let Some((c, (applied, restarts))) = concentratord {
        tokio::task::block_in_place(|| -> Result<()> {
            c.wait_applied(applied + 1, STEP_TIMEOUT)?;
            if restart_on_configuration {
                c.wait_restarts(restarts + 1, STEP_TIMEOUT)?;
            }
            c.wait_subscriber(STEP_TIMEOUT)
        })?;
        if restart_on_configuration {
            logs.wait_for("restarted to apply the channel plan", STEP_TIMEOUT).await?;
        }
        return Ok(());
    }

    // The forwarder logs the router_config just before it stores it, and the Semtech UDP
    // backend has nothing to apply, so give it a moment before the first uplink.
    let _ = restart_on_configuration;
    tokio::time::sleep(Duration::from_millis(50)).await;
    Ok(())
}
