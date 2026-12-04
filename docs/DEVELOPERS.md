# Developer Guide

This document is aimed at developers who want to understand, maintain, or extend `stationd`. It covers the solution architecture, key design patterns, and a file-by-file walkthrough of the codebase.

---

## Table of Contents

1. [Overview](#overview)
2. [Technology Stack](#technology-stack)
3. [Architecture](#architecture)
   - [Layered Design](#layered-design)
   - [Concurrency Model](#concurrency-model)
   - [Data Flow](#data-flow)
4. [Feature Flags](#feature-flags)
5. [File-by-File Walkthrough](#file-by-file-walkthrough)
   - [src/main.rs](#srcmainrs)
   - [src/lib.rs](#srclibrs)
   - [src/config.rs](#srcconfigrs)
   - [src/logging.rs](#srcloggingrs)
   - [src/metadata.rs](#srcmetadatars)
   - [src/airtime.rs](#srcairtimers)
   - [src/dutycycle.rs](#srcdutycyclers)
   - [src/backend/mod.rs](#srcbackendmodrs)
   - [src/backend/concentratord.rs](#srcbackendconcentratordrs)
   - [src/backend/semtech\_udp/mod.rs](#srcbackendsemtech_udpmodrs)
   - [src/backend/semtech\_udp/structs.rs](#srcbackendsemtech_udpstructsrs)
   - [src/lns/mod.rs](#srclnsmodrs)
   - [src/lns/websocket.rs](#srclnswebsocketrs)
   - [src/lns/discovery.rs](#srclnsdiscoveryrs)
   - [src/lns/messages.rs](#srclnsmessagesrs)
   - [src/lns/uplink.rs](#srclnsuplinkrs)
   - [src/lns/downlink.rs](#srclnsdownlinkrs)
   - [src/lns/dutycycle.rs](#srclnsdutycyclers)
   - [src/lns/router\_config.rs](#srclnsrouter_configrs)
   - [src/lns/session.rs](#srclnssessionrs)
   - [src/cups/mod.rs](#srccupsmodrs)
   - [src/cups/client.rs](#srccupsclientrs)
   - [src/tls.rs](#srctlsrs)
   - [src/credentials/](#srccredentials)
   - [src/cmd/configfile.rs](#srccmdconfigfilers)
   - [examples/fake\_concentratord.rs](#examplesfake_concentratordrs)
   - [examples/load\_test.rs](#examplesload_testrs)
6. [Key Patterns](#key-patterns)
7. [Testing](#testing)
8. [Adding a New Backend](#adding-a-new-backend)

---

## Overview

`stationd` is a LoRaWAN packet forwarder written in Rust. It bridges gateway hardware to a LoRaWAN Network Server (LNS) using the [LoRa Basics Station](https://doc.sm.tc/station/) protocol over WebSocket, while optionally receiving remote configuration updates from a CUPS (Configuration and Update Server) over HTTPS.

The service supports two hardware backends:

- **ChirpStack Concentratord**: communicates with `concentratord` via ZMQ IPC sockets using the ChirpStack protobuf API.
- **Semtech UDP Packet Forwarder**: implements the standard Semtech UDP protocol, accepting connections from `lora_pkt_fwd` or compatible software.

Both backends are compiled in by default but either can be excluded at compile time via feature flags.

---

## Technology Stack

| Concern | Crate |
|---|---|
| Async runtime | `tokio` (multi-thread) |
| CLI parsing | `clap` (derive) |
| Serialization | `serde`, `serde_json`, `toml` |
| Protobuf | `prost` via `chirpstack_api` |
| WebSocket | `tokio-tungstenite` |
| TLS | `rustls` + `rustls-native-certs` + `rustls-pki-types` |
| HTTP client | `reqwest` |
| ZMQ | `zmq` (optional) |
| Error handling | `anyhow` |
| Logging | `log` + `simple_logger` / `syslog` |
| Config templates | `handlebars` |
| CRC checksums | `crc32fast` |
| Time | `chrono` |
| Async traits | `async-trait` |

---

## Architecture

### Layered Design

![Layered architecture](assets/architecture-layered.svg)

Vertical dependencies:
- `main.rs` owns startup and wires the layers together.
- `backend` handles hardware I/O and speaks the internal `gw::*` protobuf types from `chirpstack_api`.
- `lns` translates those protobuf types to/from BasicStation JSON and manages the WebSocket connection.
- `cups` handles remote credential and URI updates: it validates what the server sends and commits it to the credential store in `credentials/`, which the LNS connection loop reads on every attempt.
- `credentials` and `tls` are shared by `lns` and `cups`: which set and URI are in effect, and how they become a rustls configuration.
- `metadata` and `config` are shared utilities used across layers.

### Concurrency Model

The program runs a single Tokio multi-thread runtime. After startup, it spawns several independent long-running tasks:

| Task | Location | Description |
|---|---|---|
| LNS connection loop | `lns::setup` | Reconnects WebSocket, drives reconnection logic |
| WebSocket writer | `lns::websocket::run` | Drains outgoing message queue to socket |
| WebSocket reader | `lns::websocket::run` | Demultiplexes incoming BasicStation messages |
| Backend event loop | `backend::concentratord` | Receives ZMQ uplink events (blocking task) |
| Backend receive loop | `backend::semtech_udp` | Receives UDP packets |
| CUPS update loop | `cups::setup` | Periodically polls CUPS server |

Shared state between tasks is coordinated with:

- **`std::sync::LazyLock`** — zero-cost lazy initialization of global state.
- **`tokio::sync::RwLock`** — shared data read frequently, written rarely (router config, gateway ID).
- **`std::sync::Mutex`** in `lns::session` — the session tag and the counter base it extends, behind one lock so that a tag is never paired with a counter of another base.
- **`std::sync::Mutex`** — wraps the ZMQ command socket, which must be accessed from a single thread at a time. Another, `credentials::store::STORE_LOCK`, serialises every access to the CUPS credential store.
- **`tokio::sync::Notify`** — `lns::request_reconnect(reason)` asks the open LNS connection to close (code 1000) so that the loop reconnects, for example after a TC update from CUPS or a backend counter reset.
- **`tokio::sync::mpsc::unbounded_channel`** — decouples uplink/downlink producers from the WebSocket writer.

Blocking operations (ZMQ receive, which is not async-native) are offloaded via `tokio::task::spawn_blocking` so they don't starve the async runtime.

### Data Flow

**Uplink (gateway → LNS):**

![Uplink data flow](assets/data-flow-uplink.svg)

**Downlink (LNS → gateway):**

![Downlink data flow](assets/data-flow-downlink.svg)

---

## Feature Flags

Defined in `Cargo.toml`:

```toml
[features]
default = ["concentratord", "semtech_udp"]
concentratord = ["dep:zmq"]
semtech_udp = []
```

- `concentratord` pulls in the `zmq` crate and compiles `src/backend/concentratord.rs`. Remove it if you want a ZMQ-free binary (e.g. for embedded targets that do not have `libzmq`).
- `semtech_udp` has no extra dependencies and is essentially always enabled unless you explicitly exclude it.
- Both can be compiled in simultaneously; the active backend is chosen at runtime via `conf.backend.enabled`.

Conditional compilation is handled with `#[cfg(feature = "concentratord")]` guards in `src/backend/mod.rs`.

---

## File-by-File Walkthrough

### src/main.rs

The entry point. Responsibilities:

1. **CLI parsing** via `clap` derive macros. `--config` accepts a `Vec<String>` so multiple TOML files can be merged. The only subcommand is `configfile`, which prints a configuration template and exits.
2. **Initialization sequence**: `metadata::setup` → `backend::setup` → `lns::setup` → `cups::setup`. The backend must be ready before LNS. `lns::setup` and `cups::setup` both start with `credentials::prepare()`, which recovers the credential store after a crash and imports 0.4.0's files, once per process; whichever runs first does it.
3. **Syslog retry loop**: `logging::setup` can fail transiently when the system logger hasn't started yet (common on embedded systems). The code retries every second rather than crashing.
4. **Signal handling**: After all tasks are spawned, the main thread blocks on `SIGINT`/`SIGTERM`. There is no cleanup; all tasks simply stop when the process exits.

```rust
// The signal wait is deliberately simple — no graceful drain.
let mut signals = Signals::new([SIGINT, SIGTERM]).unwrap();
signals.forever().next();
```

### src/lib.rs

Declares the public module tree and imports the `anyhow` macro crate-wide:

```rust
#[macro_use]
extern crate anyhow;
```

This makes `anyhow!()` and `bail!()` available in every module without individual imports.

### src/config.rs

Defines all configuration structures as plain Rust structs with `serde::Deserialize`. Notable points:

- **Multi-file merge**: `Configuration::get(filenames)` reads files in order; each is deserialized independently and merged with a recursive TOML merge so later files override earlier ones.
- **Environment variable substitution**: Before parsing, the raw TOML text is scanned for `${VAR_NAME}` patterns and replaced with `std::env::var`. This lets sensitive values (tokens, paths) stay out of config files.
- **`humantime-serde`** is used for duration fields like `reconnect_interval` and `oksync_interval`, accepting human-readable strings like `"5s"` or `"1h"`.
- Default values are provided via `#[serde(default = "...")]` attributes on fields, pointing to small `fn` that return the default.

```rust
fn default_lns_server() -> String { "wss://localhost:8887".to_string() }

pub struct Lns {
    #[serde(default = "default_lns_server")]
    pub server: String,
    ...
}
```

### src/logging.rs

Thin wrapper that configures either `simple_logger` (stdout/stderr, with timestamps) or the system syslog daemon, depending on `conf.logging.log_to_syslog`. Both write to the standard `log` facade, so all `log::info!`, `log::debug!`, etc. calls in the codebase are backend-agnostic.

### src/metadata.rs

Collects key/value metadata that is attached to version messages sent to the LNS. There are two sources:

- **Static**: key/value pairs in `conf.metadata.static` — written once at startup.
- **Commands**: external programs defined in `conf.metadata.commands` — executed on demand via `tokio::process::Command` every time metadata is requested.

Command output is parsed line-by-line using the configured `split_delimiter` (default `=`). A command producing a single line uses the command name as the key; multi-line output generates keys prefixed with the command name.

The `METADATA`, `COMMANDS`, and `SPLIT_DELIMITER` globals are `LazyLock<RwLock<...>>` so they can be safely read from multiple async tasks.

### src/airtime.rs

`airtime_us(modulation, len, crc, preamble)`: the time on air of a LoRa or FSK frame in µs, an integer port of Basic Station's `_calcAirTime` that gives its values to the microsecond. It returns `None` where Basic Station can't send: a spreading factor outside 7–12, a bandwidth other than 125, 250 or 500 kHz, or more than 255 bytes. The file carries Semtech's BSD-3 notice, reproduced in `THIRD-PARTY-NOTICES`. `airtime_matches_the_c_station` compares every value of `tests/fixtures/dutycycle/airtime.tsv`, which the C code printed.

### src/dutycycle.rs

The EU868 duty cycle's core: plain data and arithmetic, no I/O, no clock, no globals. Its header names its sources: Concentratord's `regulation` module (MIT, the band table and its test cases) and Basic Station's `dutycycle.c` (the slot rule).

- **`band(freq_hz, eirp_ddbm)`**: the first row of the band table whose range holds the frequency and whose maximum EIRP allows the power. The ≤ 9 dBm row of band Q (`Band::QLow`) has no budget.
- **`Window`**: 61 one-minute slots of µs per tracked band, 1468 bytes. `record` splits a frame exactly across the minutes it spans; `can_tx` sums the slots of the minutes the hour touches, which is never below the exact airtime and reopens a band at most a minute late, and refuses a window that ends before the newest recorded minute.
- **`Tracker`**: the `Window`, plus the frames the backend may still hold (`Pending`), each with its latest start and how much earlier it can start. `check_and_reserve(now, candidates, nodc)` judges every item of one downlink in one call: each must fit every hour that can end while it is on air, counting every pending frame wherever in its range it could be, and may not push a frame queued after it over budget. The kept items are reserved together, so a second downlink sees them; siblings don't count against each other. `commit` keeps the item the backend took, `release` drops them all, `keep` keeps them all. A committed frame moves into the slots at its latest start once it can have ended. `pending_load` gives the longest pending frames, for the range of a frame sent at once. `MAX_PENDING` bounds the list.

Unit tests compare the slots with an exact frame list, and run `tests/fixtures/dutycycle/parity.tsv`, decided by Basic Station's own code (see `tests/fixtures/dutycycle/fork/README.md`).

### src/backend/mod.rs

Defines the `Backend` trait and acts as the runtime dispatcher:

```rust
#[async_trait]
pub trait Backend {
    async fn get_gateway_id(&self) -> Result<String>;
    async fn send_downlink_frame(&self, pl: gw::DownlinkFrame) -> Result<gw::DownlinkTxAck>;
    async fn send_configuration_command(&self, pl: gw::GatewayConfiguration) -> Result<()>;
}
```

The active backend is stored as a `OnceCell<Box<dyn Backend + Sync + Send>>`, initialized once by `setup()`. The `OnceCell` guarantees the value is set exactly once.

`setup()` contains a polling loop for `get_gateway_id()` because in the Semtech UDP backend the gateway ID is not known until the first `PULL_DATA` packet arrives from the packet forwarder:

```rust
loop {
    match backend.get_gateway_id().await {
        Ok(id) if !id.is_empty() => break,
        _ => sleep(Duration::from_secs(1)).await,
    }
}
```

The three public free functions (`get_gateway_id`, `send_downlink_frame`, `send_configuration_command`) delegate to the `OnceCell` value, providing a clean API for the rest of the codebase without exposing the `dyn Backend` type.

Two error types say what a failed `send_downlink_frame` means. `ReplyTimeout`: no reply in time, so the frame may have been queued. `NotSent`: the backend failed before anything reached the radio (on Semtech UDP: no pull address yet, or a `PULL_RESP` that couldn't go out after every earlier item was refused). The duty cycle keeps a downlink's airtime on any failure except `NotSent`.

### src/backend/concentratord.rs

Implements the `Backend` trait over ChirpStack Concentratord's ZMQ IPC API.

**Initialization**: on the blocking pool, connects a `SUB` socket to the event URL (uplinks, stats) and a `REQ` socket to the command URL (gateway ID, downlinks, configuration), and reads the gateway ID.

**Event loop**: runs in a `spawn_blocking` task because `zmq::Socket::recv_bytes` is a blocking call. It receives raw bytes, decodes them as a `gw::Event` protobuf, applies the CRC filter from configuration, and calls `lns::send_uplink()` for accepted frames.

**Command socket** (`CommandSocket`): a `REQ` socket behind a `std::sync::Mutex`, used only from `spawn_blocking` closures (`Backend::request`). `exchange` sends one command and polls for its reply. On a timeout or error it replaces the socket before releasing the lock, since a `REQ` socket that missed its reply can't send again; linger is 0, so a request left unsent is dropped, never delivered late. `SendDownlinkFrame` gets one exchange with a 500 ms timeout and is never resent, because Concentratord may already have queued the frame; a timeout returns `backend::ReplyTimeout` ("may have been queued"). Other commands get up to 3 exchanges of 100 ms. An ack must answer the requested `downlink_id` (`check_ack_matches`).

**Pattern — async/blocking bridge**:
```rust
// ZMQ receive is blocking; wrap in spawn_blocking to avoid blocking the runtime
let bytes = tokio::task::spawn_blocking(move || sock.recv_bytes(0)).await??;
```

### src/backend/semtech\_udp/mod.rs

Implements the `Backend` trait over the Semtech UDP v2 packet forwarder protocol.

**State** is wrapped in an `Arc<State>` cloned into every handler. Key fields:

- `gateway_id`: populated on first `PULL_DATA` (packet type `0x02`), which carries the 8-byte hardware EUI.
- `pull_addr`: the `SocketAddr` of the last `PULL_DATA` sender — downlinks are sent back to this address.
- `pending`: the `PULL_RESP`s waiting for a `TX_ACK`, by token (`PendingTable`), behind a `std::sync::Mutex` that is never held across an `.await`.

**Downlinks**: `send_downlink_frame` tries the frame's items in order. Each attempt takes the next free token (`PendingTable::begin`, sequential, skipping pending ones), registers a one-shot waiter, sends the `PULL_RESP` and waits up to 1 s (`TX_ACK_TIMEOUT`). A `TX_ACK` error moves on to the next item; success, or no `TX_ACK` at all (assumed accepted, warned once per forwarder), stops. A `PendingGuard` forgets the token on every way out, cancellation included. The result has one status per item, untried ones `IGNORED`.

**`TX_ACK`** (type `0x05`): `handle_tx_ack` checks the gateway ID, logs a `warn` (success with a caveat), and resolves the waiter holding that token, if any. It has no way to send a `PULL_RESP`, so a stale, duplicate or foreign `TX_ACK` can't cause a transmission.

**CRC filtering**: applied per-packet based on the `stat` field of each `RxPk`. Frames with unwanted CRC status are silently dropped before conversion.

### src/backend/semtech\_udp/structs.rs

Defines the Semtech UDP v2 wire format as Rust structs. This is the most serialization-heavy file in the project.

Key serialization patterns:

- **Custom `Deserialize`** for `DataRate`: the wire format is a single string like `"SF7BW125"` (LoRa) or `"50000"` (FSK). The deserializer parses the string inline.
- **Custom time deserializers** (`deserialize_compact_time`, `deserialize_expanded_time`): the gateway sends time in two different ISO 8601 variants depending on firmware version.
- **`#[serde(rename_all = "lowercase")]`** and field renames bring the snake_case Rust names in line with the lowercase/abbreviated JSON field names in the Semtech spec.
- **`PushDataPayload`** wraps `rxpk` and `stat` because the spec puts them in a nested JSON object inside the UDP packet body.

The `to_proto_uplink_frames()` method on `RxPk` handles the conversion to `gw::UplinkFrame`. When multiple antennas are present (`rsig` array), it emits one `UplinkFrame` per antenna to give the LNS per-antenna RSSI/SNR.

The file includes 15 unit tests covering LoRa, FSK, GPS timing, fine timestamps, and downlink packet formats. These tests serve as the authoritative documentation for protocol edge cases.

### src/lns/mod.rs

The connection manager for the BasicStation LNS protocol. It holds the most global state in the application:

| Global | Type | Purpose |
|---|---|---|
| `WS_SENDER` | `UnboundedSender<String>` | Queue outgoing WebSocket messages |
| `ROUTER_CONFIG` | `RwLock<Option<RouterConfigState>>` | DR table from the LNS |
| `LAST_MUX_TIME` | `RwLock<Option<f64>>` | Last `MuxTime` echo value |
| `RECONNECT` | `Notify` | Wakes the open connection so that it closes and reconnects |
| `RECONNECT_REASON` | `Mutex<Option<String>>` | Why, for the close's log line |
| `BACKEND_GPS_SEEN` | `AtomicBool` | Set once the backend delivered GPS time or a GPS location; `version_features()` then returns `gps` |

**Connection loop logic**:
1. Start a new session: `session::start_new_session()` takes the next tag, clears the counter base and purges cached contexts of other sessions.
2. Register a reconnect waiter (`RECONNECT.notified()`, enabled) and drop any stale reason (`watch_reconnects`). This happens before the credentials are read, so a CUPS commit or a backend reset that lands while the connection is being set up still closes it. A reset found between steps 1 and 2 found no waiter; `session::suspended()` shows it, and the attempt starts over.
3. Read the TC set in effect with `credentials::effective(&conf, Category::Tc)`: the CUPS-provided generation if one is committed, otherwise the config files. Build the token headers and one rustls configuration with `tls::client_config`, and log their source and encodings.
4. Run router discovery against `discovery_endpoint`, or else the TC URI in effect (`discovery_base`), to resolve the MUXS WebSocket URI.
5. Connect and run the WebSocket session. On disconnect, wait `reconnect_interval` and loop.

**Failure streak**: while the set comes from CUPS, a `FailureStreak` counts attempts that fail at TLS or authentication (`credentials::tls_or_auth_failure`: the set can't be loaded, a rustls error, or HTTP 401/403). Other failures leave the count alone; sending the `version` message resets it. At 3 it logs one warning with the restore commands.

### src/lns/websocket.rs

Manages a single WebSocket session lifetime.

**On connect**: sends a `version` message with station identity, firmware version, hardware model, and supported features (`gps` once the backend has reported GPS, from `lns::version_features()`). This is required by the BasicStation protocol before any other exchange.

**Message demultiplexer**: reads `msgtype` from every incoming JSON frame using the `GenericMessage` wrapper, then dispatches to the appropriate handler:

| `msgtype` | Handler |
|---|---|
| `router_config` | `router_config::accept()`: validate, send the `GatewayConfiguration` to the backend, and only then install the DR table in `ROUTER_CONFIG`. An unparseable, invalid or unapplied plan is logged once and returns `Flow::Reconnect` |
| `dnmsg` | `downlink::handle_dnmsg()`, in a task of its own, with this connection's `Conn` |
| `dnsched` | `downlink::handle_dnsched()`, likewise |
| `timesync` | Keep its `MuxTime`, log at debug; nothing else (no GPS offset is kept) |
| `error` | Log at WARN level |

**Write task**: a separate Tokio task drains the `WS_SENDER` channel and writes messages to the socket. Decoupling reads from writes prevents a slow write from blocking uplink handling.

**TLS**: `run()` takes the rustls configuration the connection loop built, the same one discovery used.

**Downlink tasks**: each `dnmsg` and `dnsched` is handled in its own task, so a backend slow to answer (a UDP forwarder that never sends `TX_ACK`) can't hold up the messages behind it. The task carries the connection it came in on (`downlink::Conn`: this connection's writer channel and an `open` flag). `run` closes it on every way out, so a task never sends a frame, or a `dntxed`, for a connection that has gone.

**Reconnect requests**: the read loop selects on the next message and on the reconnect waiter. When the waiter fires, `close_connection()` closes the `Conn`, the writer task sends a Close frame with code 1000, `run()` returns `Ok`, and the connection loop reconnects with the credentials then in effect. A message handler that returns `Flow::Reconnect`, as the `router_config` arm does for a plan it can't use, takes the same path; the connection loop then clears `ROUTER_CONFIG` and reconnects after `reconnect_interval`, and the LNS sends its plan again.

### src/lns/discovery.rs

Implements the BasicStation router discovery step. The gateway connects to `{endpoint}/router-info`, sends `{"router": "<id6>"}`, and receives a `RouterInfoResponse` containing the actual MUXS WebSocket URI.

**ID6 format**: the BasicStation spec uses a colon-separated groups-of-four-hex format for gateway identifiers:
```
EUI-64:  0016c001ff10a235
ID6:     0016:c001:ff10:a235
```

The conversion is implemented in `to_id6()` and tested with a unit test.

### src/lns/messages.rs

Defines all BasicStation JSON message types as Rust structs. These are pure data types with `serde` derive macros; no logic lives here.

Notable patterns:

- **`GenericMessage`**: contains only `msgtype: String`. Used for initial deserialization to route messages without deserializing the full payload first.
- **`#[serde(rename = "...")]`** extensively: BasicStation uses `PascalCase` names (`DevEui`, `MuxTime`, `JoinEui`) which are mapped to idiomatic Rust snake_case fields.
- **`null_as_empty_vec`**: a custom deserializer helper that treats a JSON `null` array field as an empty `Vec` rather than failing. Used for `RouterConfig::sx1301_conf` and similar optional lists.
- `RouterConfig` carries the full channel plan: `DRs` is a `Vec<Vec<i32>>` of `[SF, BW_kHz, downlink_only]` triples. The `RouterConfigState` in `router_config.rs` parses this into a more ergonomic form.
- The numeric fields of radios and channels (`freq`, `radio`, `if`, `bandwidth`, `spread_factor`, `datarate`) are `i64`, wider than any legal value, so that an out-of-range one reaches `router_config`'s validation, which names it, instead of failing inside serde.

### src/lns/uplink.rs

Converts a `gw::UplinkFrame` (protobuf) to a BasicStation JSON uplink message (`jreq`, `updf`, or `propdf`).

**MHDR parsing**: the LoRaWAN MHDR byte determines message type via bits `[7:5]`:

| Bits 7–5 | LoRaWAN type | BasicStation message |
|---|---|---|
| `000` | Join Request | `jreq` |
| `010` | Unconfirmed Data Up | `updf` |
| `100` | Confirmed Data Up | `updf` |
| `111` | Proprietary | `propdf` |

**EUI byte order**: LoRaWAN EUIs are transmitted over-the-air in little-endian order. The `eui_from_le_bytes()` helper reverses them to the big-endian string format expected by BasicStation (`"XX-XX-XX-XX-XX-XX-XX-XX"`).

**xtime encoding**: the `xtime` field used throughout BasicStation carries both a session identifier and a microsecond timestamp. `lns::uplink_xtime()` composes it before `frame_to_json()` is called:
```
bits [55:48] = session tag (never 0; see src/lns/session.rs)
bits [47:0]  = epoch * 2^32 + count_us, extended within the session (count_us from
               rx_info.context, big-endian u32); bit 47 marks synthesized mesh counters
```

This encoding allows the LNS to detect when the counter base changed (session byte changed) and correlate downlink timing back to the original uplink. `gpstime` comes from the backend's `time_since_gps_epoch`, or 0 without it.

**DR mapping**: `modulation_to_dr()` looks up the `(SF, BW_kHz)` pair in the `ROUTER_CONFIG` DR table. If not found it returns `-1`, which signals an unknown data rate to the LNS.

### src/lns/downlink.rs

Converts BasicStation `dnmsg`/`dnsched` JSON to `gw::DownlinkFrame` protobuf and dispatches it to the backend.

**Class dispatch**: `dC` field in `DownlinkMessage`:

| `dC` | Class | Timing |
|---|---|---|
| `0` | A | Delay relative to uplink (`rx_delay` seconds after `xtime`) |
| `1` | B | GPS epoch (`gpstime` field) |
| `2` | C | If `xtime` present: RX1+RX2 delay; if absent: immediate on RX2 |

**Session check**: a `dnmsg` timed from an `xtime` (Class A, or Class C with an `xtime`) whose tag isn't the current session is dropped first, with an error naming both sessions: its counter belongs to a base that no longer exists. No backend command and no `dntxed` follow.

**Class A** generates two `DownlinkFrameItem` entries (RX1 and RX2). The `context` field is extracted from the low 32 bits of `xtime` and passed to the backend so the hardware can compute the precise transmit timestamp. `RxDelay` 0 or absent means 1 s (`rx_delay_secs`); absent is warned about.

**One path to the backend**: each builder returns a `PlannedDownlink`: the frame, one `Window` (kind, DR, frequency) per item, and the session of the xtime it is timed from, if any. `transmit` is the only call to `backend::send_downlink_frame`. It first returns `Skipped` if the connection has closed, or if the session changed while the downlink waited. Then the duty cycle admits the downlink (`dutycycle::admit`): items without room are dropped, and with none left `transmit` returns `Refused` with every window `DUTY_CYCLE_OVERFLOW` and no backend call. Otherwise it sends the kept items once, classifies the result as `Sent { index }`, `Refused`, `Failed` or `Empty`, settles the reservation, and maps the result back to the caller's windows. `transmit_with` takes the tracker and the backend call, for unit tests.

**Modulation**: every builder gets its LoRa modulation from `downlink_lora(sf, bw, addcrc)`: CR 4/5, inverted polarity, and no payload CRC unless the LNS set `addcrc`.

**`dntxed`**: only on `Sent`, for `windows[index]`, with that window's `DR` and `Freq`, `seqno` = `diid`, and `dntxed_xtime`: the dnmsg's xtime when it is in the current session, otherwise the current tag with `session::now()`'s counter estimate (or 0). Every other outcome logs one warning naming the `diid`, the DevEUI and each window's status, plus a hint on `GPS_UNLOCKED`.

**`handle_dnsched()`** sends each entry as a one-item downlink through the same `transmit`, in order. An entry that can't be built, or isn't accepted, is logged and the rest are still sent. Scheduled downlinks never get a `dntxed`.

### src/lns/dutycycle.rs

The duty cycle where downlinks meet the backend, over the core in `src/dutycycle.rs`. It holds the process-wide `Tracker` (`tracker()`, locked through a helper that tolerates poisoning), the GPS time of the latest uplink that carried one (`note_uplink_gps`, from `send_uplink`), and the last `nodc` (`note_nodc`, from the `router_config` arm of the WebSocket loop).

- **`admit(tracker, planned, rc)`**: outside EU868 it keeps everything. Otherwise, in one lock, mesh-relayed items pass through unchecked, and every other item gets its band from `rc.planned_eirp_ddbm(freq)`, its airtime from its own modulation, and its start range (`start_range`): from the context counter and `session::counter_estimate()` for `Delay` timing, within 2 s of the GPS time for GPS timing, and from the backend's longest pending frames and its beacons for a frame sent at once. The tracker judges them all together. The result, `Admitted`, holds the kept items and windows in lockstep.
- **`Admitted::settle(outcome)`**: `Sent` commits the item sent; `Refused`, `Empty`, `Skipped` and `Failed(NotSent)` release; any other `Failed` keeps every item. Dropped unsettled (a cancelled task), it keeps them. `to_caller` maps the index and the ack back to the caller's windows.
- **Log lines**: a `debug!` per dropped item, a warning when no window is left, an error for the verdicts that should never happen (`Stale`, `Full`), and a `debug!` for each commit, release and keep.

`admit_at(tracker, clocks, …)` takes the clocks as values, so unit tests run whole hours of traffic in microseconds. The on-air replay there drives it with a model of the backends.

### src/lns/router\_config.rs

Manages the DR (Data Rate) table received from the LNS and translates it to hardware configuration.

**`RouterConfigState`** holds:
- `drs: Vec<(u32, u32)>` — DR index → `(SF, BW_kHz)` mapping.
- `net_ids`, `join_eui_ranges` — for future filtering use.
- `freq_range`, `region` — informational.

**DR lookup helpers**:
- `sf_bw_to_dr()` — for uplink encoding.
- `dr_to_sf_bw()` — for downlink decoding.
- `fsk_to_dr()` — finds FSK entry in the DR table (identified by `SF == 0`).

**`to_gateway_configuration()`** validates the `RouterConfig` and translates its one board to the `gw::GatewayConfiguration` sent to the backend, so the hardware reconfigures its radio channels to match the LNS's channel plan. Validation is the translation, not a pass in front of it, so the two can't disagree. Every value comes from the message, from the zero defaults the reference station also implies, or, for a missing FSK datarate, from LoRaWAN's 50 kbps. The first fault found is returned as a `RouterConfigError` that names the board, the radio or channel by its JSON key (`Place`, `ChannelKey`), and the value (`Invalid`). The rules are listed in `docs/PRD.md` (router_config validation); several come from what Concentratord does after it acknowledged a plan. `check_window()` keeps each channel inside its radio's window, which guarantees that Concentratord's radio allocation (`config/helpers.rs`) fits the plan on two radios. `concentratord_radio_centres()` works out the centres that allocation picks, and `check_radio_centres()` requires each inside a band the SX1250 calibrates for, as the HAL does when Concentratord starts the radios.

**`accept()`** validates, has the backend apply the plan, and only then builds the `RouterConfigState`, so a plan that is invalid or not applied is never installed. It returns a `Rejection` (`Parse`, `Invalid`, `ApplyFailed`) whose `Display` is the one log line for it.

The unit tests keep a verbatim copy of Concentratord v4.6.0's radio allocation and run it on the fixtures and on 10,000 generated plans: every plan the validation accepts must be placed on two radios, at centres inside the calibration bands, and the same centres as `concentratord_radio_centres()` found. If Concentratord changes its allocation, that copy and `concentratord_radio_centres()`, and maybe the window rule, have to follow.

### src/lns/session.rs

The session tag and the counter base of the `xtime` values stationd reports, in one `SessionState` behind one lock.

- **`TimeBase::observe(raw, now)`** extends the backend's 32-bit counter. Wraps are counted from the time that passed since the last in-order uplink (the anchor), so a gap longer than one wrap period still gives the right counter. A counter that moved by more than 2 s plus 100 ppm from the time that passed is a reset. The anchor only moves forward, so a duplicate or out-of-order uplink keeps its own counter.
- **New sessions**: `start_new_session()` on each LNS connection. `base_changed()` on a reset (a counter jump, the Concentratord event socket reconnecting, or the 2^47 limit): inside `EXPECTED_RESTART_WINDOW` after stationd applied a channel plan (`expect_backend_restart()`, called by the Concentratord backend before `SetGatewayConfiguration`), the session switches in place; otherwise it is suspended, uplinks are dropped, and `lns::request_reconnect()` reopens the connection. A socket reconnect within 5 s of a counter jump is the same restart, seen twice.
- **`now()`** returns the tag and an estimate of the counter now, from one lock, for messages that need an `xtime` of the current session without an uplink to echo. The estimate is a label, never a schedule.
- **`counter_estimate(at)`** returns that estimate with how far it may be off (2 s plus 100 ppm of the time since the anchor). The duty cycle bounds a `Delay` frame's start with it.

The Concentratord backend watches its event socket with a ZMQ socket monitor (`inproc://stationd-event-monitor`, a PAIR socket): a disconnect followed by a connect is a restart, even with no uplink to show it.

### src/cups/mod.rs

The CUPS (Configuration and Update Server) client loop. CUPS allows a central server to push new LNS URIs and TLS credentials to gateways without manual intervention.

**Startup**: if `conf.cups.enabled`, `credentials::prepare()` runs (if the LNS setup hasn't already), then `update_loop` is spawned. Nothing is restored into memory: every attempt reads the store.

**Update loop**: calls `run_update()` periodically. On success, uses `conf.cups.oksync_interval` (default 24 hours) as the next wait. On failure, uses `conf.cups.resync_interval` (default 60 seconds) for faster retry. It keeps a `FailureStreak` for a CUPS-provided CUPS set, as the LNS loop does for TC.

**`run_update()`** (public, so that `tests/cups_update.rs` can drive single cycles):
1. Reads the CUPS and TC sets in effect with `credentials::effective()`.
2. POSTs to `{cups uri in effect}/update-info` with the URIs in effect, the CRCs of the sets in effect (`CredSet::crc`), and the `sig_keys` CRCs.
3. For each category the server sent something for: splits the blob (`credentials::blob::split`), validates it (`credentials::validate`: the certificates and key parse and rustls accepts them, or the token is a header line), then commits it with `store::commit`. A category that fails is not written at all, URI included, and the exchange returns an error so that it is retried at `resync_interval`.
4. After a TC commit, calls `lns::request_reconnect()`.
5. Logs and ignores an update payload and its signature.

Because the reported CRC is computed over the committed bytes, a delivered set is reported with the CRC of the blob the server sent, and the server stops resending it.

### src/cups/client.rs

Implements the CUPS HTTP protocol.

**Request format** (`post_update_info`): a JSON body sent to `/update-info` containing the gateway's current credential CRCs, station version, and hardware model. The server compares these against its records and returns only what has changed.

**Response format** (`parse_response`): a compact binary format parsed manually byte-by-byte:

```
[ 1-byte cups_uri_len ][ cups_uri ]
[ 1-byte tc_uri_len   ][ tc_uri   ]
[ 2-byte cups_cred_len ][ cups_cred ]
[ 2-byte tc_cred_len   ][ tc_cred   ]
[ 4-byte sig_len       ][ 4-byte key_crc ][ sig_bytes ]
[ 4-byte upd_data_len  ][ upd_data ]
```

All lengths are little-endian. A length of zero means the field is absent (no update for that item). The binary parser uses a cursor-style index into a `Vec<u8>`, advancing manually after each field.

**TLS client**: `build_client()` builds the rustls configuration with `tls::client_config` (bundled roots as the fallback) and hands it to reqwest with `use_preconfigured_tls`. reqwest accepts only a `rustls::ClientConfig` by value, of the rustls version it links; anything else fails every request at runtime. In token mode the header goes in `default_headers`.

### src/tls.rs

Turns credential bytes into rustls objects, and those into a `rustls::ClientConfig`. Nothing in it knows about the LNS or CUPS.

- **Format detection** is by content: PEM if the data holds a `-----BEGIN ` marker (a text header before it is fine), DER otherwise.
- **Certificates**: every `CERTIFICATE` section of a PEM file, or concatenated DER certificates, each measured with `der_element_len` (short, `0x81` and `0x82` length forms). Zero certificates is an error.
- **Keys**: PKCS#8, SEC1 or PKCS#1, in PEM or DER. A DER key must end where its outer SEQUENCE ends.
- **Root store**: exactly the trust file's certificates when there is one; otherwise the system roots (LNS) or `webpki-roots` (CUPS).
- **Errors** name the element and never carry its bytes: library errors are reduced to their kind first.

### src/credentials/

Which credentials and URIs are in effect, and the store of CUPS-provided ones.

- **`mod.rs`**: `effective(conf, cat)` returns a `CredSet` with the bytes of trust, certificate and key, their source (config or CUPS, with the generation) and the URI. A committed CUPS set wins over the config files; the URI is decided on its own. `CredSet::crc()` chains CRC32 over the three elements with 4 zero bytes for a missing one, as Basic Station does. Also `validate`, `prepare`, `FailureStreak`, `tls_or_auth_failure` and the warning text.
- **`blob.rs`**: `split()` reads a CUPS credential blob (trust; certificate or 4 zero bytes; key or token header line) and refuses any length it can't follow before anything is stored.
- **`store.rs`**: per category, numbered generation folders `<cat>.d/<n>/` with Basic Station's file names, and the pointer `<cat>.current`.

**Commit protocol** (`store::commit`, under `STORE_LOCK`):

1. Write the new folder's four files (`0600`) and sync each, then the folder (`0700`) and `<cat>.d`.
2. Write and sync `<cat>.current.tmp`, then rename it over `<cat>.current`. This rename is the only commit point: no file of a set in use is ever rewritten.
3. Sync `credentials_dir`. Only if that succeeds, prune to the new generation and the one below it. If it fails, nothing is removed, because a power cut could still bring the old pointer back.

| Failure at | Set in use | Left behind |
|---|---|---|
| any step before the rename | previous | nothing: the new folder and `.tmp` are removed |
| the directory sync after the rename | new | every folder, until a later sync succeeds |
| pruning | new | old folders, pruned at the next commit or start |
| a crash at any point | one complete generation | `recover` at startup removes `.tmp` and the folders a finished commit would have removed, after syncing the directory |

The unit tests inject a failure at each step (`store::fail_at`, test builds only) and build each crash state on disk. They show the protocol's states. Which pointer survives a power cut depends on the filesystem honouring `fsync` and an atomic `rename`, which has not been tested on OpenWrt's overlay.

A damaged pointer (not a number, or naming a missing or incomplete folder) makes `effective()` fall back to the config files with an error, and makes `recover` and `import_legacy` leave every folder and legacy file untouched for the operator. `import_legacy` renames 0.4.0's `tc.cred`, `cups.cred` and `tc.uri` to `*.imported` only after committing them, or after validating an existing current generation.

### src/cmd/configfile.rs

Generates a commented configuration template using the `handlebars` template engine. The template iterates over the live configuration structs (with defaults populated) and renders them as TOML. This ensures the generated template always reflects the current default values rather than a manually maintained static file.

### examples/fake\_concentratord.rs

A self-contained mock of the ChirpStack Concentratord ZMQ API, used for integration testing without real gateway hardware.

It binds:
- A `PUB` socket (events: uplinks, stats) on `event_bind`.
- A `REP` socket (commands: gateway ID, downlink ACKs) on `command_bind`.

It publishes:
- `GatewayStats` at `stats_interval` seconds.
- A synthetic LoRaWAN unconfirmed data uplink (`MHDR=0x40`, `DevAddr=0x26011234`, incrementing `FCnt`) at `uplink.interval` seconds.

Commands handled:
- `GetGatewayIdRequest` → responds with the configured `gateway_id`.
- `SetGatewayConfiguration` → logs the channel plan, responds with success.
- `SendDownlinkFrame` → logs the downlink, responds with a `DownlinkTxAck` whose statuses follow `[downlink] ack_statuses`, after `response_delay_ms`.

Run it alongside `stationd` for end-to-end testing:
```sh
cargo run --example fake_concentratord -- -c examples/fake_concentratord.toml
```

### examples/load\_test.rs

An end-to-end load test that combines a fake Concentratord backend with a fake LNS
WebSocket server in a single process. It generates a configurable burst of synthetic
uplink frames, receives them on the fake LNS side, and reports throughput and
round-trip latency statistics.

Key design points:
- The fake LNS listens on a local port; `stationd` connects to it as if it
  were a real network server.
- Each uplink is tagged with a sequence number so the receiver can detect drops or
  reordering.
- Results are printed as a summary table: total frames sent/received, elapsed time,
  frames/second, and p50/p95/p99 latency.

Run with:
```sh
cargo run --example load_test -- -c examples/load_test.toml
```

---

## Key Patterns

### Global state with LazyLock + RwLock

The project uses this pattern extensively for shared async state:

```rust
static SOME_STATE: LazyLock<RwLock<Option<String>>> =
    LazyLock::new(|| RwLock::new(None));

// Writer
*SOME_STATE.write().await = Some("value".to_string());

// Reader
let val = SOME_STATE.read().await.clone();
```

`LazyLock` provides one-time initialization without `unsafe`. `RwLock` allows concurrent reads (cheap) with exclusive writes (rare). The alternative of passing state through function parameters was avoided to keep function signatures simple across the call tree.

### Error handling with anyhow

All fallible functions return `anyhow::Result<T>`. The `?` operator propagates errors upward. At the top level (task spawns, setup functions), errors are handled with `.expect()` for unrecoverable failures or logged and retried for transient ones.

The `bail!()` macro (from `anyhow`, imported globally in `lib.rs`) is used for early returns with a formatted error:
```rust
bail!("No private key found in TLS key file");
```

### Retry loops for transient failures

Rather than complex error classification, the code uses simple sleep-and-retry loops for known transient conditions (backend not ready, syslog not started, LNS connection dropped):

```rust
loop {
    match try_something().await {
        Ok(result) => break result,
        Err(e) => {
            warn!("Transient error: {}, retrying...", e);
            sleep(Duration::from_secs(1)).await;
        }
    }
}
```

### Feature-gated compilation

The `concentratord` feature gates both the dependency and the code:

```toml
# Cargo.toml
zmq = { version = "0.10", optional = true }
```

```rust
// backend/mod.rs
#[cfg(feature = "concentratord")]
use crate::backend::concentratord::Backend as ConcentratordBackend;

#[cfg(feature = "concentratord")]
if conf.backend.enabled == "concentratord" {
    ...
}
```

This ensures the binary has no ZMQ symbols at all when compiled without the feature.

### MPSC channel as message queue

WebSocket writes are decoupled from the rest of the application via an unbounded MPSC channel. Senders (`lns::send_uplink`, `lns::send_ws_message`) just push strings without blocking. The write task drains the channel:

```rust
while let Some(msg) = receiver.recv().await {
    ws_sender.send(Message::Text(msg.into())).await?;
}
```

This prevents uplink handling from stalling while waiting for the WebSocket send buffer.

---

## Testing

Unit tests live inline in the files they test (`#[cfg(test)]` modules). Run them with:

```sh
cargo test
```

Lint checks:
```sh
cargo clippy --no-deps
```

Both are wrapped in `make test`.

Current test coverage by file:

| File | What is tested |
|---|---|
| `lns/discovery.rs` | ID6 conversion for valid and invalid gateway IDs |
| `lns/uplink.rs` | EUI little-endian to string conversion |
| `backend/semtech_udp/structs.rs` | 15 cases: LoRa/FSK packet parsing, GPS time, fine timestamp, downlink timing modes |
| `cups/client.rs` | Binary response parsing; the URIs reported in `update-info`; the client built from DER and token sets |
| `tls.rs` | PEM and DER certificates and keys, trailing bytes, malformed PEM, the trust-anchor rule, errors without key material |
| `credentials/` | Blob splitting and CRCs; the store's commit under injected failures, crash recovery, legacy import, file modes; the set in effect; failure classification and the warning |
| `tests/cups_update.rs` | In-process CUPS cycles against `FakeCups`: rotation by client certificate fingerprint, URI redirect, CRC convergence, token sets, real-error classification, no credential material in the logs |
| `airtime.rs`, `dutycycle.rs` | Airtime against the C station's table; bands, slots, pending frames and reservations; the parity case list |
| `lns/dutycycle.rs` | Admission, start ranges, settling, the pending list's bound, and the on-air replay against a model of the backends |
| `tests/duty_cycle_*.rs` | The duty cycle through the harness on both backends, with the binaries' own plan (`Setup::router_config(msgs::eu868_with_duty_cycle)`, since the harness's plan sends `nodc: true`) and, for GPS-timed frames, a fake Concentratord that stamps uplinks with GPS time (`Setup::gps_time(true)`) |

**Integration testing** uses `examples/fake_concentratord.rs` as a hardware mock. Point a running `stationd` instance at it to test the full uplink/downlink flow without physical hardware.

---

## Adding a New Backend

To add a third backend (e.g. a different IPC mechanism):

1. **Add a feature flag** in `Cargo.toml`:
   ```toml
   my_backend = ["dep:some-crate"]
   ```

2. **Create `src/backend/my_backend.rs`** and implement the `Backend` trait:
   ```rust
   use async_trait::async_trait;
   use anyhow::Result;
   use chirpstack_api::gw;
   use crate::backend::Backend;

   pub struct MyBackend { ... }

   #[async_trait]
   impl Backend for MyBackend {
       async fn get_gateway_id(&self) -> Result<String> { ... }
       async fn send_downlink_frame(&self, pl: gw::DownlinkFrame) -> Result<gw::DownlinkTxAck> { ... }
       async fn send_configuration_command(&self, pl: gw::GatewayConfiguration) -> Result<()> { ... }
   }
   ```

3. **Register it in `src/backend/mod.rs`** under a `#[cfg(feature = "my_backend")]` guard, handling `conf.backend.enabled == "my_backend"` in `setup()`.

4. **Add a `SemtechUdp`-equivalent config struct** in `src/config.rs` with a matching `[backend.my_backend]` TOML section.

5. **Update `src/cmd/configfile.rs`** template to include the new config section.

6. **Update the README** prerequisites and build instructions if the new backend introduces system dependencies.
