# Product Requirements Document — stationd

**Version**: 0.5.0
**Date**: 2026-12-06
**Status**: Active Development

## 1. Overview

stationd (called rak-basicstation up to 0.3.x) is a Rust implementation of the [LoRa Basics Station](https://doc.sm.tc/station/) protocol. It acts as a packet forwarder that bridges LoRaWAN gateway hardware to network servers over WebSocket (LNS) and HTTPS (CUPS), replacing or supplementing the original C-based BasicStation implementation with a modern, safe, and portable codebase.

### 1.1 Problem Statement

Deploying LoRaWAN gateways with BasicStation connectivity today requires either the original C implementation (complex build, limited maintainability) or vendor-specific forks. Operators need a lightweight, cross-platform forwarder that:

- Works with multiple hardware backends without recompilation.
- Connects to any standards-compliant LNS (TTN, ChirpStack, AWS IoT Core, etc.).
- Supports remote credential and configuration management via CUPS.
- Runs on constrained ARM targets (Raspberry Pi, RAK gateways) and x86 servers alike.

### 1.2 Solution

A single statically-linkable Rust binary (~3,000 lines) that implements BasicStation LNS Protocol v2 and the CUPS update protocol. It abstracts gateway hardware behind a pluggable backend trait, with two implementations shipped today: ChirpStack Concentratord (ZMQ IPC) and Semtech UDP Packet Forwarder.

## 2. Goals and Non-Goals

### 2.1 Goals

- **Protocol fidelity**: Implement the BasicStation LNS v2 and CUPS protocols accurately enough to interoperate with TTN, ChirpStack, and AWS IoT Core.
- **Backend flexibility**: Support multiple gateway hardware interfaces through a runtime-selectable backend, with no code changes required to switch.
- **Small footprint**: Produce a stripped, LTO-optimized release binary suitable for embedded Linux gateways.
- **Operational simplicity**: Single binary, single TOML config file, no runtime dependencies beyond the chosen backend.
- **Security**: TLS everywhere (server auth, mutual TLS, token auth), no plaintext in production.
- **Cross-platform builds**: First-class support for x86_64, aarch64, armv7, and armv5te via `cross`.

### 2.2 Non-Goals

- **SX130x hardware driver**: The forwarder does not interact with concentrator chips directly; that responsibility belongs to the backend (Concentratord or `lora_pkt_fwd`).
- **Network server functionality**: No uplink deduplication, device session management, or MAC-layer logic.
- **GUI or web interface**: Configuration is file-based; no built-in management UI.
- **Firmware OTA**: While CUPS can deliver update payloads, applying firmware updates is out of scope — the binary handles credential rotation, not self-update.

## 3. Target Users

| User | Description |
|---|---|
| **Gateway operators** | Deploy and maintain LoRaWAN gateways running Linux, connecting to one or more LNS providers. |
| **Network administrators** | Manage fleets of gateways via CUPS, rotating credentials and updating TC URIs remotely. |
| **Platform integrators** | Embed the forwarder in gateway images (Docker, Yocto, Buildroot) as part of a larger LoRaWAN deployment. |
| **Developers** | Extend the forwarder with new backends or adapt it for custom gateway hardware. |

## 4. Architecture

```text
┌──────────────────────────────────────────────────────────┐
│                         stationd                         │
│                                                          │
│  ┌──────────────┐  ┌──────────────┐  ┌─────┐  ┌───────┐ │
│  │Concentratord │  │  Semtech UDP │  │ LNS │  │ CUPS  │ │
│  │Backend (ZMQ) │  │Backend (UDP) │  │(WSS)│  │(HTTPS)│ │
│  └──────┬───────┘  └──────┬───────┘  └──┬──┘  └──┬────┘ │
│         │                 │             │        │      │
│         └────────┬────────┘    ┌────────┴───┐    │      │
│                  │             │  Protocol  │    │      │
│                  └─────────────┤  Bridge    ├────┘      │
│                                │(proto↔JSON)│           │
│                                └────────────┘           │
└──────────┬──────────┬──────────────┬─────────────┬──────┘
           ▼          ▼              ▼             ▼
    Concentratord  Semtech UDP   LoRaWAN LNS   CUPS Server
     (ZMQ IPC)    Pkt Forwarder  (WebSocket)    (HTTPS)
```

### 4.1 Module Map

| Module | Responsibility |
|---|---|
| `main.rs` | CLI parsing, config loading, signal handling, task orchestration. |
| `config.rs` | TOML config structs with serde, environment variable substitution. |
| `backend/` | `Backend` trait (`get_gateway_id`, `send_downlink_frame`, `send_configuration_command`) with Concentratord and Semtech UDP implementations. |
| `lns/` | WebSocket lifecycle, router discovery, message routing, uplink/downlink conversion, channel plan management, time sync; the duty cycle at the one backend call (`lns/dutycycle.rs`: start ranges, admission, settling). |
| `cups/` | CUPS update loop and HTTPS client: reports the sets and URIs in use, validates and commits what the server sends. |
| `credentials/` | The credential set and URI in effect for the LNS and for CUPS, the CUPS credential store (generation folders and a pointer file), CRCs, and the failure warning. |
| `tls.rs` | PEM or DER parsing and the rustls client configuration shared by the LNS, router discovery and CUPS. |
| `metadata.rs` | Static and command-sourced gateway metadata attached to uplinks. |
| `airtime.rs` | LoRa and FSK airtime, an integer port of Basic Station's `_calcAirTime` under Semtech's BSD-3 notice. |
| `dutycycle.rs` | The EU868 duty cycle's core, with no I/O: the band table, the one-minute slots per band, the frames pending in the backend's queue with their start ranges, and the reservations of downlinks in flight. |
| `logging.rs` | stdout and syslog logger initialization. |
| `cmd/configfile.rs` | Config template generator (`stationd configfile`). |

### 4.2 Concurrency Model

The binary runs on the Tokio multi-thread async runtime. Key concurrent tasks:

| Task | Scheduling | Purpose |
|---|---|---|
| LNS connection loop | `tokio::spawn` | Reconnects WebSocket on failure with configurable interval. |
| WebSocket reader | Inline in connection | Demultiplexes incoming JSON by `msgtype`. |
| WebSocket writer | `tokio::spawn` | Drains outgoing mpsc queue, decoupling producers from the socket. |
| Backend event loop | `spawn_blocking` (ZMQ) or `tokio::spawn` (UDP) | Receives uplinks from hardware. |
| CUPS update loop | `tokio::spawn` | Periodic HTTPS update checks. |
| Context cache sweep | `tokio::spawn` (optional) | Evicts expired entries from the `rx_info.context` cache every 30 s (only when `context_caching` is enabled). |

Global state uses `LazyLock<RwLock<T>>` for read-heavy data (router config, gateway ID), `mpsc::UnboundedSender` for the WebSocket write queue, and `LazyLock<Mutex<HashMap>>` for the optional context cache. Every access to the CUPS credential store goes through one `std::sync::Mutex<()>`, so a reader never mixes two generations. A `tokio::sync::Notify` with a stored reason asks the open LNS connection to close and reconnect, for example after a TC update from CUPS or a backend counter reset. The session tag and the counter base it extends live together behind one `Mutex` in `lns::session`, so a tag is never paired with a counter of another base.

## 5. Functional Requirements

### 5.1 LNS Protocol (v2)

| ID | Requirement | Status |
|---|---|---|
| LNS-01 | Connect to LNS MUXS endpoint over WebSocket with TLS. | Done |
| LNS-02 | Send `version` message on connect with station, firmware, model, and protocol fields. | Done |
| LNS-03 | Receive and apply `router_config` (channel plan, DR table, frequency ranges). The plan is validated first (see [router_config validation](#router_config-validation)). An unparseable or invalid plan is not sent to the backend, and neither it nor a plan the backend does not accept is used: the connection closes (code 1000) and stationd reconnects after `reconnect_interval`. | Done |
| LNS-04 | Forward uplinks as `jreq` (Join Request), `updf` (data), or `propdf` (proprietary) based on MHDR. | Done |
| LNS-05 | Handle `dnmsg` (unicast downlink) for Class A, B, and C with RX1/RX2 windows. In EU868 each window is checked against the duty cycle first (LNS-12). Downlinks carry no payload CRC unless the `dnmsg` sets `addcrc` (`true`, `false`, 1 or 0), as on Basic Station. | Done |
| LNS-06 | Handle `dnsched` (scheduled/multicast downlink). Entries are checked against the EU868 duty cycle (LNS-12); a refused entry is logged and the schedule goes on. An entry's `addcrc` works as in a `dnmsg`. | Done |
| LNS-07 | Send `dntxed` only when the backend accepted a window: a Concentratord item acked `OK`, a UDP `TX_ACK` without error, or no `TX_ACK` within 1 s, which is assumed accepted. It reports that window's `DR` and `Freq`, and an `xtime` in the current session, never 0. It reflects enqueue, not air time. Downlinks are handled concurrently; one whose LNS connection has closed is not sent, and its result sends no `dntxed`. | Done |
| LNS-08 | `timesync` request/response for GPS time offset tracking. stationd sends no `timesync` request and ignores a response apart from its `MuxTime`; no GPS offset is kept. Class B timing goes to the backend as GPS time. | Not implemented |
| LNS-09 | Perform router discovery via `GET /router-info` with EUI-64 in ID6 format. | Done |
| LNS-10 | Reconnect automatically on WebSocket disconnect with configurable interval. | Done |
| LNS-11 | Attach gateway metadata (static and command-sourced) to uplink frames. | Done |
| LNS-12 | Keep the EU868 duty cycle for both backends, with Basic Station's band table, rule and airtime (README, "EU868 duty cycle"). A window over its band's budget, or in no band, is dropped before the backend call; RX1 falls back to RX2, and a downlink with no window left reaches no backend, sends no `dntxed`, and is logged with `DUTY_CYCLE_OVERFLOW`. A frame's band comes from the EIRP its TX power is taken from (LNS-13), so Concentratord, given that power, picks the same band, except with a `max_eirp` strictly between 9 and 10 dBm on 869.7–870 MHz, where stationd is the stricter. `nodc` lifts the limit but not the band check, and airtime is still counted. Airtime counts from when the backend queues a frame, for every window while the outcome is unknown, and for none when the backend reports nothing was sent. The hour lives as long as the process. Mesh-relayed downlinks are not checked. | Done |
| LNS-13 | Send every downlink at the EIRP LoRa Basics Station plans for the region and frequency (README, "Downlink TX power"): EU868 16 dBm, and 27 dBm on 869.4–869.65 MHz; IL915 14, and 20 on 916.2–916.4 MHz; KR920 23; AS923-1 13; US915 26; AU915 30; any other region 14. `max_eirp` lowers it, 0 and below included, and sets it in a region outside the table. The power is rounded down to whole dBm and kept within −30…50 dBm, and `powe` within 0…50 on Semtech UDP. The backend subtracts its antenna gain. Downlinks relayed through Gateway Mesh are raised to 12 dBm. | Done |

#### router_config validation

Concentratord acknowledges a channel plan before it applies it, then restarts with it and exits on any error. stationd's validation is therefore what keeps out a plan that would take the backend down. The rules come from the reference station's parser and from what Concentratord v4.6.0 and the SX1302 HAL it links do with a plan, and they apply on every backend:

- `sx1301_conf` holds exactly one board, and `hwspec`, when present, is `sx1301/1`.
- Every radio present has a `freq` that is absent, 0, or within 1–1000 MHz.
- Each enabled channel (`enable: true`; a missing `enable` disables it) uses `radio` 0 or 1 (missing means 0). That radio must be present, not `enable: false` (a missing `enable` counts as enabled), and have a `freq` above 0.
- The channel frequency, radio `freq` plus `if` (missing means 0), is positive, fits in 32 bits, and lies within `freq_range`, bounds included, when one is given.
- The channel lies inside its radio's receive window: `|if| + BW/2` is at most half of 925, 1000 or 1100 kHz for a 125, 250 or 500 kHz channel, and of 925 kHz when no bandwidth is given. Concentratord places radios with these windows and ignores the plan's radio frequencies; a plan inside them always fits its two radios.
- Every radio centre Concentratord will pick lies strictly inside a band the SX1250 radio calibrates for: 430–440, 470–510, 779–787, 863–870 or 902–928 MHz. Concentratord takes the channels in order of the highest centre that receives each (`freq - BW/2 + W/2`), and opens a radio at that centre for a channel no open radio receives; stationd works the centres out the same way. The SX1302 HAL calibrates every radio when Concentratord restarts with the plan and fails outside these bands, and every board Concentratord supports uses the SX1250. Every LoRaWAN region lies inside them, so only a channel near a band edge can be rejected.
- A LoRa standard `bandwidth` that is given is 125, 250 or 500 kHz, and a given `spread_factor` is 7–12. A given FSK `bandwidth` is 125, 250 or 500 kHz, and a given `datarate` is 500–250000. A missing LoRa standard bandwidth or spreading factor, or a missing FSK bandwidth, goes to the backend as 0, and the radio HAL applies its default, as in the reference station. A missing FSK `datarate` is 50000, LoRaWAN's FSK rate.

A rejected plan is logged as one error line naming the board, the radio or channel, and the value, for example `router_config rejected: board 0, chan_multiSF_3: radio 2 is not 0 or 1`. A plan Concentratord does not answer adds one `router_config not applied` line to the backend's own lines.

### 5.2 CUPS Protocol

| ID | Requirement | Status |
|---|---|---|
| CUPS-01 | POST `/update-info` with router ID, current URIs, credential CRCs, and signature key CRCs. | Done |
| CUPS-02 | Parse binary CUPS response (URI updates, credential blobs, signature, update payload). | Done |
| CUPS-03 | Validate each credential set before storing it, and commit it in `credentials_dir` as a complete generation folder (`<cat>.d/<n>/`, Basic Station's file names) made current by one atomic rename of the pointer `<cat>.current`. A running process uses the old set or the new one, never a mix; across a power loss, the old or the new one survives, each complete, as far as the filesystem honours sync and rename. The previous generation is kept as a backup. Folders are `0700`, files `0600`. The `tc.cred`, `cups.cred` and `tc.uri` of 0.4.0 and earlier are imported once. | Done |
| CUPS-04 | CUPS-provided credentials and URIs win over the config files once committed, which stay as the bootstrap set. The TC URI replaces `lns.server`; an explicit `lns.discovery_endpoint` still sets the discovery base. A TC update closes the LNS connection (code 1000) so that it reconnects with the new set. Nothing in `credentials_dir` is used while CUPS is disabled. | Done |
| CUPS-05 | Report `cupsCredCrc` and `tcCredCrc` as Basic Station does: CRC32 chained over trust, certificate and key of the set in use, 4 zero bytes for a missing element. A delivered set is then reported with the CRC of the blob the server sent, so the server stops resending it. | Done |
| CUPS-06 | Configurable sync intervals: `oksync_interval` (success, default 24h), `resync_interval` (failure, default 60s). | Done |

### 5.3 Backend: ChirpStack Concentratord

| ID | Requirement | Status |
|---|---|---|
| BE-C01 | Connect to Concentratord via ZMQ IPC (SUB for events, REQ for commands). | Done |
| BE-C02 | Fetch gateway ID via `GetGatewayId` command at startup, retried until Concentratord answers (1 s, doubling to at most 5 s), with each failure logged. | Done |
| BE-C03 | Receive uplink frames, apply CRC filter, forward to LNS. | Done |
| BE-C04 | `SendDownlinkFrame` is sent once, with a 500 ms reply timeout and no resend; a timeout is reported as a failure that may have been queued. The ack's `downlink_id` must match the request's. ZMQ calls run on the blocking pool. | Done |
| BE-C05 | Push channel configuration via `SetGatewayConfiguration` command. | Done |
| BE-C06 | Replace the ZMQ command socket after a timeout or error, before any other command can use it. Commands that are safe to repeat (`GetGatewayId`, `SetGatewayConfiguration`) are tried up to 3 times, 100 ms each. | Done |
| BE-C07 | Optionally cache the full `rx_info.context` blob on uplink (keyed by `xtime`) and restore it verbatim on the matching downlink; falls back to the 4-byte `count_us` encoding on a miss or when disabled. Enabled via `context_caching = true`. | Done |
| BE-C08 | Detect Concentratord restarts from event-socket connection events (a disconnect, then a connect) and from counter jumps. The restart that applies stationd's own channel plan switches the session in place; any other restart reconnects to the LNS, which re-applies the plan. | Done |
| BE-C09 | Send Concentratord no command while it restarts to apply a channel plan: from each plan, and from start, until the event socket shows it back or `restart_hold` (default 5 s) runs out. A downlink in the hold is refused as not sent; a plan waits. Behind ChirpStack Gateway Mesh the restart is not visible, so the full hold applies. | Done |
| BE-C10 | Give each channel plan a version (`stationd-` and a CRC of the plan) and compare it with the `config_version` Concentratord reports in its stats, once the 12 s restart window after the acknowledgement is over. On a mismatch (Concentratord restarted on its own plan, which behind Gateway Mesh stationd can't see) log a warning and reconnect to the LNS, which sends the plan again; if the same other plan is still running after that, log an error and don't reconnect again for it. A backend that reports no version is not checked. | Done |

### 5.4 Backend: Semtech UDP Packet Forwarder

| ID | Requirement | Status |
|---|---|---|
| BE-S01 | Bind UDP socket and handle Semtech v2 protocol (PUSH_DATA, PULL_DATA, TX_ACK). | Done |
| BE-S02 | Auto-discover gateway ID from first PULL_DATA packet. | Done |
| BE-S03 | Parse uplink frames with per-antenna RSSI/SNR, apply CRC filter, forward to LNS. | Done |
| BE-S04 | Each `PULL_RESP` attempt has its own token, allocated in sequence. A `TX_ACK` resolves only that attempt, and an error moves on to the next item. A stale, duplicate or foreign `TX_ACK` is ignored and never causes another `PULL_RESP` (a token is reused only after 65,535 later attempts). With no `TX_ACK` within 1 s, the item is assumed accepted, and the forwarder is reported once as not sending `TX_ACK`. | Done |
| BE-S05 | Support fine timestamp and GPS time fields when available. | Done |
| BE-S06 | Detect a packet forwarder restart from a jump in `tmst` and reconnect to the LNS to start a new session. | Done |

### 5.5 Authentication

| ID | Requirement | Status |
|---|---|---|
| AUTH-01 | Server-only TLS. A configured or CUPS-provided trust file is the only trust anchor; the system roots (LNS) or the roots built into stationd (CUPS) are used only when no trust file exists. | Done |
| AUTH-02 | Mutual TLS. Certificates and keys in PEM or DER, told apart by content; PKCS#8, SEC1 or PKCS#1 keys; a DER key must end where its structure ends. A file that can't be read or parsed is an error naming it. | Done |
| AUTH-03 | Token auth: a config key file holds a bare token sent as `Authorization: Bearer <token>`; a CUPS-provided token is the header line the server sent. | Done |
| AUTH-04 | One loader and one rustls configuration builder for the LNS WebSocket, router discovery and CUPS HTTPS. | Done |

### 5.6 Configuration

| ID | Requirement | Status |
|---|---|---|
| CFG-01 | TOML-based configuration with serde deserialization. | Done |
| CFG-02 | Environment variable substitution (`$VAR_NAME`) in config values. | Done |
| CFG-03 | Multiple config files merged in order (`-c file1.toml -c file2.toml`). | Done |
| CFG-04 | Config template generation via `configfile` subcommand. | Done |
| CFG-05 | CRC filtering per-frame status (ok, invalid, missing). | Done |
| CFG-06 | `context_caching` flag under `[backend.concentratord]` enables full-context preservation (default `false`). | Done |
| CFG-07 | `restart_hold` under `[backend.concentratord]` sets the hold of BE-C09 (default `5s`, `0s` turns it off). | Done |

### 5.7 OpenWrt Integration

| ID | Requirement | Status |
|---|---|---|
| OW-01 | Provide an OpenWrt package (`stationd`) that installs the binary, a procd init script, and a default UCI config to `/etc/config/stationd`. | Done |
| OW-02 | Translate the flat UCI config to a TOML file at `/var/etc/stationd/stationd.toml` on every service start/reload via a shell library (`stationd.sh`). | Done |
| OW-03 | Write PEM certificate/key content stored as UCI option strings to discrete files under `/var/etc/stationd/` (mode 0644 for certs, 0600 for keys); omit the corresponding TOML path when the option is empty. | Done |
| OW-04 | Provide a LuCI web UI package (`luci-app-stationd`) with tabbed forms for Backend (concentratord slot, context caching), LNS (server URI, certificates), and CUPS settings. | Done |
| OW-05 | Register the service with procd for automatic respawn and config-file-triggered reloads. | Done |
| OW-06 | Declare `/etc/config/stationd` as a conffile, and carry a configuration from the package's pre-0.4.0 name (`/etc/config/rak-basicstation`) over on sysupgrade or opkg install, before the service first starts, without overwriting an edited config. | Done |

## 6. Non-Functional Requirements

| ID | Requirement | Target | Status |
|---|---|---|---|
| NFR-01 | Release binary size (stripped, LTO, `opt-level=z`). | < 10 MB | Done |
| NFR-02 | Cross-compilation for x86_64, aarch64, armv7, armv5te, mipsel. | All five targets build | Done |
| NFR-03 | Docker image with multi-stage build. | Debian bookworm-slim base | Done |
| NFR-04 | Logging to stdout or syslog, configurable log level. | Done | Done |
| NFR-05 | No unsafe code in the crate (ZMQ is in a dependency). | Zero `unsafe` blocks | Done |
| NFR-06 | Debian packaging metadata (`cargo-deb`). | .deb with systemd unit | Done |
| NFR-07 | OpenWrt packaging for MIPSEL gateways: `stationd` (.ipk) and `luci-app-stationd` (.ipk). | Built via OpenWrt build system from `openwrt/` | Done |

## 7. Supported Platforms

### 7.1 Build Targets

| Target | Architecture | Notes |
|---|---|---|
| `x86_64-unknown-linux-musl` | AMD64 | Servers, VMs |
| `aarch64-unknown-linux-musl` | ARM64 | Raspberry Pi 4/5, RAK gateways |
| `armv7-unknown-linux-musleabihf` | ARM32 hard-float | Raspberry Pi 2/3, older gateways |
| `armv5te-unknown-linux-musleabi` | ARM v5 | Legacy embedded |
| `mipsel-unknown-linux-musl` | MIPS little-endian | RAK OpenWrt gateways; packaged as `.ipk` via OpenWrt build system (`openwrt/`); requires nightly toolchain |

### 7.2 Compatible Network Servers

| Server | Protocol | Tested |
|---|---|---|
| The Things Network (TTN/TTI) | LNS v2 + CUPS | Yes |
| ChirpStack | LNS v2 | Yes |
| AWS IoT Core for LoRaWAN | LNS v2 + CUPS | Yes |
| Any BasicStation-compliant LNS | LNS v2 | Expected |

## 8. Dependencies

### 8.1 Runtime

| Dependency | Purpose | Required |
|---|---|---|
| ChirpStack Concentratord | ZMQ-based hardware backend | If using `concentratord` backend |
| Semtech UDP Packet Forwarder | UDP-based hardware backend | If using `semtech_udp` backend |
| `libzmq5` | ZMQ shared library | Only with `concentratord` feature |
| System CA certificates | TLS root trust | Yes |

### 8.2 Build-Time

| Dependency | Purpose |
|---|---|
| Rust 1.89+ | Compiler (edition 2024) |
| `protoc` + protobuf headers | Protobuf code generation (`chirpstack_api`) |
| `libzmq3-dev` | ZMQ headers (only with `concentratord` feature) |

### 8.3 Key Crate Dependencies

| Concern | Crate(s) |
|---|---|
| Async runtime | `tokio` (multi-thread) |
| WebSocket | `tokio-tungstenite` |
| TLS | `rustls` (ring), `rustls-pki-types`, `rustls-native-certs`, `webpki-roots` |
| HTTP client | `reqwest` (rustls backend) |
| Protobuf / LoRaWAN types | `chirpstack_api`, `lrwn_filters` |
| ZMQ (optional) | `zmq` |
| Serialization | `serde`, `serde_json`, `toml` |
| CLI | `clap` (derive) |

## 9. Testing Strategy

### 9.1 Unit Tests

298 unit tests sit next to the code they cover:

- **Airtime** (`airtime.rs`, 3): reference values, the modulations Basic Station can't send, and every value of the C station's airtime table (`tests/fixtures/dutycycle/airtime.tsv`).
- **Duty-cycle core** (`dutycycle.rs`, 38): the band table at every range and power edge, Concentratord's test cases, the slots against an exact frame list (fixed and random histories), pending and uncertain frames, reservations, `nodc`, the memory bounds, and the parity case list run against Basic Station's decisions (`tests/fixtures/dutycycle/parity.tsv`).
- **Duty cycle at the backend call** (`lns/dutycycle.rs`, 29): admission (bands, planned EIRP, mesh pass-through, other regions, airtime from each item's modulation), the start range of each timing kind, settling for every outcome, a cancelled or poisoned path, the pending list under steady and flooding streams, and an on-air replay: randomised downlinks sent by a model of the backends, each real start inside its range and every sent frame passing Basic Station's rule at its real start.
- **Semtech UDP** (`backend/semtech_udp/`, 29): LoRa and FSK uplink parsing, GPS timing, fine timestamps and downlink frame formatting, `powe` kept within 0…50; a `stat` with coordinates counting as GPS; `TX_ACK` handling (tokens, retries, duplicates, stale and foreign acks, the timeout); the "nothing sent" error.
- **Concentratord** (`backend/concentratord.rs`, 2): an ack for another downlink is a failure.
- **TLS** (`tls.rs`, 15): PEM and DER certificates and keys in every encoding, trailing bytes after a DER key, malformed PEM, the trust-anchor rule, errors that carry no key material.
- **Credentials** (`credentials/`, 37): splitting CUPS blobs and their CRCs; the store's commit with a failure injected at every step, crash recovery, legacy import (including damaged stores), file modes; which set is in effect; the failure classification and warning.
- **LNS state** (`lns/mod.rs`, 24): mesh context detection, the context cache (hits, misses, expiry, the purge on a new session, the lookup across the counter wrap), `xtime` assembly including synthesized counters for mesh-relayed uplinks, the GPS rule for `features`, the reconnect waiter, the discovery base, and a refused connection not counting as a credential failure.
- **Sessions** (`lns/session.rs`, 27): the counter extended across wraps and long gaps, out-of-order uplinks, reset detection at its tolerance and under 100 ppm drift, how sessions change (in place, by reconnecting, the same restart seen twice), and the counter estimate's tolerance.
- **Downlinks** (`lns/downlink.rs`, 33): context restoration for Class A and C, the TX power of every window (per frequency, with `max_eirp`, in another region, raised for Gateway Mesh) and the planned EIRP it is taken from, the `xtime` offset probe, the session check and `RxDelay`, the windows and `dntxed`, `addcrc` in every builder, and the start range of a Class A downlink behind a verbatim or advanced `xtime`.
- **Router configuration** (`lns/router_config.rs`, 46): the validation rules, translation, Basic Station's region EIRP table and `max_eirp` rule, rounding and bounds, the TX power log line and warnings, and the band of the power sent against the band charged.
- **Messages** (`lns/messages.rs`, 2): `addcrc` as a boolean or a number, and whether `max_eirp` was given.
- **Uplinks** (`lns/uplink.rs`, 3): EUI formatting and `gpstime`. **WebSocket** (`lns/websocket.rs`, 2): a `timesync` response is ignored, and a plan that can't be used closes the connection.
- **Router discovery** (`lns/discovery.rs`, 2): EUI-64 to ID6 conversion.
- **CUPS client** (`cups/client.rs`, 4): parsing of the binary `update-info` response, the URIs reported, the client built from DER and token sets.
- **Firmware string** (`lib.rs`, 1) and the **config template** (`cmd/configfile.rs`, 1).

The store tests show the commit protocol's states under injected failures; what a power cut does depends on the filesystem.

### 9.2 Integration Testing

The simulators live once, as engines under `tests/common/`, and are shared by the integration tests and by the example tools, which include them with `#[path]`:

| Engine | Simulates |
|---|---|
| `concentratord.rs` | the Concentratord ZMQ API: time-based `count_us`, configurable per-item acks and reply delays, restarts (including the restart that follows a configuration), gateway stats with a location |
| `udp_forwarder.rs` | a Semtech UDP packet forwarder: time-based `tmst`, `TX_ACK` error, warning, delay, drop and duplicate, `stat` with or without a location |
| `lns.rs` | an LNS: router discovery and the MUXS WebSocket, over `ws://` or `wss://` with an optional client certificate requirement |
| `cups.rs` | a CUPS server: the binary `update-info` response, credential sets in PEM or DER, over HTTP or HTTPS |

The harness (`tests/common/forwarder.rs`) runs stationd's real backends and LNS client inside the test process, against these fakes over real sockets; nothing in `src/` exists for the harness. Because stationd keeps its state in process-wide statics, each test binary starts exactly one forwarder and runs its tests one at a time; before each test the harness restores the fakes and makes the forwarder reconnect. A test that needs different options goes in its own `tests/*.rs` file.

- `tests/harness_smoke*.rs`: a round trip of `version`, `router_config` and an uplink over Concentratord, over `wss://` with a client certificate, and over Semtech UDP.
- `tests/harness_contract*.rs`: the harness's own guarantees: recovery after a failed test, late replies discarded, restarts.
- `tests/lns_der_credentials.rs`: the LNS over mutual TLS with every credential file in DER, and the certificate the fake LNS saw.
- `tests/xtime_session*.rs`, `tests/xtime_wrap.rs`: sessions against a Concentratord that restarts to apply each configuration (the in-place switch, unexpected restarts with and without uplinks, the channel plan applied again, `dnmsg` of an earlier session dropped), a UDP forwarder restart, and `xtime` across the counter wrap.
- `tests/gps_feature*.rs`: `gps` in `features` after a Concentratord stats location or a UDP `stat` location.
- `tests/duty_cycle_concentratord.rs`, `tests/duty_cycle_udp.rs`, `tests/duty_cycle_timing.rs`: the EU868 duty cycle with `nodc` off (`Setup::router_config`), on each backend: RX1 falling back to RX2, no window left, an out-of-band window, refused and timed-out downlinks, `nodc` on and off, two downlinks in flight sharing a band's last room, Class C frames sent at once, `dnsched` and Class B frames at GPS times (from the host clock, and from an uplink stamped by the fake, `Setup::gps_time`), and `addcrc`. Each shows what was counted by what the next downlink may use.
- `tests/downlink_tx_power.rs`, `tests/downlink_tx_power_udp.rs`: the power each window carries to the backend, with a plan without `max_eirp` (16 dBm on 867.1 MHz, 27 dBm on 869.525 MHz, Class A and Class C), and the `router_config` log line.
- `tests/cups_update.rs`: CUPS cycles run in-process (`cups::run_update`) against `FakeCups`: credential rotation checked by the client certificate each server saw, URI redirection, CRC convergence, token sets, failure classification on real errors, and a scan of the logs for credential material. The fakes record the SHA-256 of each client certificate presented.
- `tests/fake_engines.rs` and `tests/fake_servers.rs`: the fakes themselves, including the CUPS response checked against stationd's own parser and TLS handshakes refused for a missing or foreign client certificate.
- `tests/pki_fixtures.rs`: the committed test PKI in `tests/fixtures/pki/` (regenerated by its `gen.sh`; public test material only).

The example tools `fake_concentratord`, `load_test` and `fake_cups` (`examples/`, documented in `examples/README.md`) run the same engines by hand, for simulations against a separately started stationd. Their own tests run with `cargo test --examples`.

### 9.3 Linting

`make test` runs `cargo clippy --no-deps --all-targets` with the default features and with each backend feature alone (`--no-default-features --features concentratord`, and `semtech_udp`), then `cargo test` and `cargo test --examples`.

## 10. Deployment

### 10.1 Standalone Binary

```sh
cargo build --release
./target/release/stationd -c /etc/stationd/stationd.toml
```

### 10.2 Docker

A multi-stage Dockerfile and docker-compose.yml are provided. The compose file pairs the forwarder with ChirpStack Concentratord via shared `/tmp` volume for ZMQ IPC.

```sh
docker compose up -d
```

### 10.3 Debian Package

`cargo-deb` metadata is defined in `Cargo.toml`. The package installs:

- Binary to `/usr/bin/stationd`
- Config to `/etc/stationd/stationd.toml`, plus a pristine copy in `/usr/share/stationd/`
- Systemd service unit (enabled on install)
- `LICENSE` and `THIRD-PARTY-NOTICES` to `/usr/share/doc/stationd/`

It conflicts with, replaces and provides `rak-basicstation`, the package's name up to 0.3.x. On first install the `postinst` carries an old configuration and CUPS credentials over.

### 10.4 OpenWrt Package

Two packages in `openwrt/` are built with the OpenWrt build system and produce `.ipk` files installable via `opkg`:

| Package | Installs |
|---|---|
| `stationd` | Binary (`/usr/bin/stationd`), init script (`/etc/init.d/stationd`), config helper (`/lib/functions/stationd.sh`), default UCI config (`/etc/config/stationd`, a conffile) and its pristine copy (`/usr/share/stationd/`), migration script (`/etc/uci-defaults/90_stationd_migrate`), `LICENSE` and `THIRD-PARTY-NOTICES` (`/usr/share/doc/stationd/`) |
| `luci-app-stationd` | LuCI view and menu entry under **RAK → Basics Station** |

On each start or reload, `stationd.sh` generates `/var/etc/stationd/stationd.toml` from the UCI config and writes any certificate/key content to files in the same directory.

```sh
# Inside an OpenWrt build tree with openwrt/ added as a local feed:
./scripts/feeds update -a && ./scripts/feeds install stationd luci-app-stationd
make package/stationd/compile
make package/luci-app-stationd/compile
```

## 11. Known Limitations

| Area | Limitation |
|---|---|
| Graceful shutdown | The process blocks on SIGINT/SIGTERM and exits; in-flight downlinks are not drained. |
| GPS detection | `features` is `gps` from the first connection after the backend delivered GPS time on an uplink, or a location labelled GPS (Concentratord stats, uplink location, a UDP `stat` with coordinates). Static coordinates the backend labels as GPS count too, as they can't be told apart. The flag is never cleared. |
| UDP forwarder restart | A restart with no uplinks after it goes unseen until the next uplink, whose `tmst` jump reveals it; that uplink is dropped. |
| Reset detection | A counter reset is found on the counter path when the counter moves by more than 2 s plus 100 ppm from the time that passed. A reset that happens to land within that (about 1 in 1,000) is missed there; Concentratord restarts are also seen on the event socket. |
| In-place session switch | A restart within 12 s of applying a channel plan is taken as the one the plan caused and switches the session without reconnecting. With a Concentratord build that doesn't restart to apply a plan, an unrelated restart inside that window is taken for the plan's: the session switches in place, and no reconnect applies the plan again. |
| Remote event endpoint | With a `tcp://` event endpoint on another host, a network drop looks like a restart and causes an unnecessary reconnect. |
| TX confirmation | `dntxed` means the backend queued the frame, not that it went on air. Neither backend reports air time or a refusal at transmit time. A UDP forwarder that never sends `TX_ACK` has every downlink assumed accepted; a lost `TX_ACK` looks the same. |
| LBT/CCA | An LBT refusal at transmit time is only logged by Concentratord and by the packet forwarder, so LBT regions rely on the backend's own LBT configuration. `router_config.nocca` is parsed and ignored. |
| Self-update | CUPS update payloads are logged and ignored; the binary does not replace itself. The `sig_keys` CRCs are still reported. |
| CUPS credentials | A CUPS-provided set that parses but can't connect is not rolled back. After 3 attempts in a row fail at TLS or authentication, the log names the restore commands; a server that still offers the set delivers it again. What a power cut during a commit leaves has not been tested on OpenWrt's overlay filesystem. |
| Single gateway | Each instance serves one gateway; fleet management requires one process per gateway. |
| Class B beaconing | Beacon downlinks are forwarded via `dnsched` but no local beacon scheduling is performed. |
| Backend hot-swap | Changing `backend.enabled` requires a restart. |
| Channel plan applied | Concentratord acknowledges `SetGatewayConfiguration` before it restarts with the plan, and stationd uses the plan from that acknowledgement on. The validation keeps out every plan known to make that restart fail, for Concentratord v4.6.0 and the SX1302 HAL it links. A plan lost afterwards, when Concentratord comes back on its own on-disk plan, is caught by the version in its stats (BE-C10), up to one stats interval (30 s by default) and the 12 s restart window late. If Concentratord still runs another plan after stationd applied its own again, stationd logs an error and leaves it until the next plan. |
| Duty-cycle timing | stationd doesn't learn when a frame goes on air, so it judges each frame over the range of times it could start: within 2 s plus 100 ppm of the time since the last uplink for a frame timed from an uplink (the next 512 s before the session's first uplink), within 2 s of a GPS time read from the latest uplink with GPS time in the last 10 minutes or else from the host clock, and, for a frame sent at once, up to the frames and beacons the backend may hold ahead of it. These hold when the backend's queue holds only stationd's frames and its own beacons (not on a Gateway Mesh border gateway, where `ENFORCE_DC` is recommended), when the host clock is within 2 s of GPS time without a recent GPS uplink, and when a downlink reaches the backend within 420 ms. Wider ranges only make it stricter. |
| Queued frames | A frame counts against its band from when the backend queues it, and RX1 and RX2 both count until the backend answers. stationd may therefore move a later frame to RX2, or refuse it, where Basic Station, which counts a frame once it is on air, would send it. A downlink whose outcome is unknown counts every window until it leaves the hour. Mesh-relayed downlinks are not counted. |
| Invalid channel plan | An LNS that keeps sending a plan stationd rejects keeps the gateway reconnecting every `reconnect_interval`, with one error line per attempt. This also happens on the Semtech UDP backend, which does not apply the plan but uses its data rates and frequency range. |

## 12. Future Considerations

- **Metrics / observability**: Expose Prometheus metrics (uplink/downlink counts, latency, reconnects).
- **Additional backends**: SPI-based direct hardware access, MQTT bridge.
- **Integration test suite**: Automated end-to-end tests against a mock LNS WebSocket server.
- **Configuration reload**: Watch config file for changes and apply without restart.
