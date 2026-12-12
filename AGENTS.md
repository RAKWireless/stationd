# AGENTS.md — Developer Notes for AI Assistants

<!-- sdd:base=.sdd -->

## Project overview

`stationd` is a Rust LoRaWAN packet forwarder implementing the
[LoRa Basics Station](https://doc.sm.tc/station/) (LNS + CUPS) protocol. It bridges
gateway hardware to a LoRaWAN Network Server over WebSocket/TLS, with optional remote
configuration via CUPS (HTTPS).

Two hardware backends are supported, selected at runtime via config:
- **`concentratord`** — ChirpStack Concentratord over ZMQ IPC (default)
- **`semtech_udp`** — Semtech UDP Packet Forwarder protocol (port 1700)

Current version: **0.5.1**. Targets: x86_64, aarch64, armv7, armv5te, mipsel (RAK OpenWrt).

Deployment packaging lives in `packaging/`:
- `packaging/docker/` — Docker config template + entrypoint script
- `packaging/debian/` — systemd unit + default TOML config for `.deb` packages
- `packaging/vendor/rak/mipsel_24kc/` — RAK OpenWrt IPK packaging script

OpenWrt-specific packages (init script, UCI config, LuCI web UI) are in `openwrt/`.

## Build & test

```sh
cargo build
cargo test
cargo clippy --no-deps
```

Requires Rust 1.89+ (edition 2024). Cross-compilation uses `cross` (see `Makefile` and
`Cross.toml`). Do not run `make` or `cross` unless the user explicitly asks.

Full architecture, functional requirements, and supported targets are documented in
`docs/PRD.md`.

## Configuration changes — mandatory rule

**Every field added to or removed from any struct in `src/config.rs` must also be reflected
in the Handlebars template inside `src/cmd/configfile.rs`.**

That template is what the `configfile` subcommand prints as an example config. New fields
are invisible to users unless the template is updated. Always update both files in the same
change.

## Key files

| File | Purpose |
|---|---|
| `src/config.rs` | TOML config structs (`Configuration`, `Backend`, `Concentratord`, …) |
| `src/cmd/configfile.rs` | Handlebars template for the `configfile` subcommand output |
| `src/lns/mod.rs` | LNS connection loop, global state, `send_uplink()`, context cache |
| `src/lns/uplink.rs` | Converts `gw::UplinkFrame` → BasicStation JSON; assembles `xtime` |
| `src/lns/downlink.rs` | Converts BasicStation `dnmsg`/`dnsched` → `gw::DownlinkFrame`; `transmit` is the only path to the backend; `dntxed` only for an accepted window |
| `src/lns/websocket.rs` | WebSocket lifecycle, writer task, reconnect loop |
| `src/lns/router_config.rs` | Applies `router_config` (channel plan, DR table) from LNS |
| `src/lns/discovery.rs` | Router discovery (`GET /router-info`), EUI-64 → ID6 |
| `src/lns/session.rs` | Session tag, the extended counter, backend reset detection (in place or by reconnecting) |
| `src/backend/concentratord.rs` | ZMQ event/command sockets; `SendDownlinkFrame` sent once (500 ms), other commands retried; the restart hold after each plan and at start; the check of the plan version Concentratord reports in its stats |
| `src/backend/semtech_udp/mod.rs` | Semtech UDP packet forwarder backend; one token per `PULL_RESP` attempt, result from `TX_ACK` |
| `src/cups/mod.rs` | CUPS update loop: reports the sets in use, validates and commits updates |
| `src/tls.rs` | PEM/DER credential parsing and the rustls client config shared by LNS, discovery and CUPS |
| `src/credentials/` | The credential set and URI in effect (`effective()`), the CUPS credential store (generation folders + atomic pointer), CRCs |
| `src/metadata.rs` | Static and command-sourced gateway metadata attached to uplinks |
| `openwrt/stationd/files/stationd.sh` | UCI → TOML config generator; called by the init script on every start/reload |
| `openwrt/stationd/files/stationd.config` | Default UCI config template installed to `/etc/config/stationd` |
| `openwrt/luci-app-stationd/htdocs/luci-static/resources/view/rak/stationd.js` | LuCI view (tabbed form for Backend, LNS, CUPS) |
| `openwrt/stationd/files/stationd.uci-defaults` | Moves a `rak-basicstation` UCI config (pre-0.4.0 name) over on install or sysupgrade |
| `packaging/debian/postinst`, `packaging/vendor/rak/mipsel_24kc/files/postinst` | Carry a `rak-basicstation` config and CUPS credentials over on first install |

## xtime encoding

```
xtime bits: [62:56] radio_unit=0 | [55:48] session tag | [47:0] counter
```

- **Session tag**: 8 bits, never 0 (255 is followed by 1). A new session starts on each LNS
  connection; on an unexpected backend counter reset, by reconnecting; and on the restart
  Concentratord does to apply stationd's channel plan, in place on the open connection.
- **Counter**: `epoch * 2^32 + count_us`, the backend's 32-bit counter extended within the
  session, so `xtime` never goes back across a wrap. Before the first wrap it equals
  `count_us`. It stays below 2^47; bit 47 marks counters synthesized for mesh-relayed
  uplinks, which carry no timestamp.
- A `dnmsg` timed from an xtime (Class A, Class C with xtime) whose tag is not the current
  session is dropped, as Basic Station does.

Composed in `lns::uplink_xtime()`; the tag, the counter base and reset detection live in
`src/lns/session.rs`. Echoed back unchanged by the LNS in `dnmsg`.

## Integration testing

`examples/fake_concentratord.rs` simulates the Concentratord ZMQ API without hardware.
Run with `cargo run --example fake_concentratord`. It responds to `GetGatewayId`,
`SetGatewayConfiguration`, and `SendDownlinkFrame` commands, and publishes synthetic uplink
frames and gateway stats at a configurable interval.

## MIPSEL builds

MIPSEL (`mipsel-unknown-linux-musl`) is a tier-3 Rust target requiring nightly
(`nightly-2026-01-27`) and `-Z build-std=panic_abort,std`. Both backends
(`concentratord` and `semtech_udp`) are built by default. The `zmq` crate compiles
`libzmq` from its bundled source via cmake — no pre-installed system library is needed
(same approach used by chirpstack-concentratord for its own MIPSEL builds).

The Makefile target `build-mipsel-unknown-linux-musl` handles this automatically,
including the required `rustup toolchain add` step.

## Context caching (`context_caching`)

- Controlled by `backend.concentratord.context_caching` (default `false`).
- When enabled: `send_uplink()` stores the full `rx_info.context` blob in `CONTEXT_CACHE`
  keyed by the reconstructed `xtime`. `get_cached_context(xtime)` is called in
  `downlink.rs` to restore it, falling back to the legacy 4-byte `count_us` encoding on a
  miss.
- Sweep task runs every 30 s; entries expire after 60 s (`CONTEXT_CACHE_TTL`).
