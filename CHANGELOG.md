# Changelog

All notable changes to this project are documented here.

## [Unreleased]

### Changed
- **A configured `ca_cert` is now the only trust anchor**, for the LNS and for CUPS, as in
  Basic Station. Before, it was added to the system's root certificates, so any public CA
  could vouch for the server. The system roots (LNS) or the roots built into stationd
  (CUPS) are used only when no `ca_cert` is set. A deployment whose server chains to a
  public CA while a different `ca_cert` is configured must remove or fix `ca_cert`.
- **A TC URI delivered by CUPS now replaces `lns.server`.** Before, it was used only when
  `lns.server` was empty. A CUPS server can therefore redirect a gateway whose `lns.server`
  is set. An explicit `lns.discovery_endpoint` still sets the discovery URL.
- **CUPS credentials saved by 0.4.0 are imported and used.** 0.4.0 saved the TC and CUPS
  credentials CUPS sent (`tc.cred`, `cups.cred`, `tc.uri`) but never used X.509
  credentials from them. At the first start they are imported into the new store and
  renamed with an `.imported` suffix, and from then on they are used. A file that doesn't
  parse is left in place with a warning.
- **The CRCs reported to CUPS follow Basic Station's rule** (CRC32 chained over trust,
  certificate and key, 4 zero bytes for a missing element), and cover the set actually in
  use. `update-info` reports the CUPS and TC URIs in use rather than the configured ones.
  The CRC of a set with a missing element (token mode, or no client certificate) changes
  once, so a CUPS server may send that set again at the first check after the upgrade.
- **`xtime` no longer goes back when the concentrator counter wraps.** The 32-bit
  microsecond counter wraps every 71.6 minutes; within a session it is now extended past
  the wrap. Until the first wrap of a session the value is the same as before.
- **A backend restart starts a new session.** A Concentratord restart (seen on its event
  socket, even with no uplink) or a packet forwarder restart (seen as a jump in `tmst`)
  closes the LNS connection, and the next one starts a new session and receives the
  channel plan again. The restart Concentratord does to apply stationd's channel plan
  switches the session on the open connection instead. Before, the session stayed the
  same over a restart, so the LNS could time downlinks against a counter that had started
  over.
- The session tag in `xtime` is never 0.

### Fixed
- **A `dnmsg` answering an uplink of an earlier session is dropped**, with an error naming
  both sessions, as Basic Station does. Before, it was sent with a timestamp from a counter
  that had since restarted, so it went out at the wrong time or not at all.
- **`RxDelay` 0 means 1 s**, as in LoRaWAN. Before, Class A and Class C downlinks with
  `RxDelay` 0 were scheduled for RX1 at the uplink's own time. A missing `RxDelay` still
  means 1 s, now with a warning.

### Removed
- The GPS time offset learned from `timesync` responses, which nothing used. stationd
  sends no `timesync` requests; a response is ignored apart from its `MuxTime`.

### Added
- **`gps` in the `version` message's `features`** from the first LNS connection after the
  backend delivered GPS time on an uplink, or a GPS location: Concentratord gateway
  stats, an uplink location, or a UDP `stat` with coordinates. Static coordinates the
  backend labels as GPS count too.
- `fake_concentratord` can send a location in its gateway stats (`[stats] location`).
- **Credentials and URIs sent by CUPS are applied.** X.509 TC credentials, CUPS
  credentials and the CUPS URI were saved but never used; now each set is validated,
  committed in one atomic step as a numbered generation in `credentials_dir`, and used
  for the next connection. After a TC update the LNS connection is reopened at once. The
  previous generation is kept as a backup; README "CUPS-provided credentials" describes
  the layout and how to restore it.
- **Certificates and keys may be PEM or DER**, detected from the content. Keys may be
  PKCS#8, SEC1 or PKCS#1. A file that can't be read or parsed now stops the connection
  attempt with an error naming it, instead of being skipped silently.
- **A warning after repeated failures with a CUPS-provided set.** When 3 connection
  attempts in a row fail at TLS or authentication with a set from CUPS, the log says the
  set may be the cause and gives the commands to restore the previous generation or return
  to the config files. stationd never switches sets by itself.
- The log names each connection's credential source and encodings, never key material.
- `configfile` documents the trust rule, PEM/DER support and the credential store.
- CUPS firmware updates are logged at warn level, with their size, and ignored as before.

## [0.4.0] — 2026-12-02

### Changed
- **The project is renamed from `rak-basicstation` to `stationd`.** It is not tied to RAK
  hardware, and it is not a port of Semtech's C Basics Station. It implements the LNS and
  CUPS protocols on top of an existing radio stack. The repository moves to
  `github.com/RAKWireless/stationd`, and the old URL redirects. Every name and path changes:

  | Item | Before | After |
  |---|---|---|
  | Crate and binary | `rak-basicstation` | `stationd` |
  | Config file (Debian, Docker, RAK mipsel IPK) | `/etc/rak-basicstation/rak-basicstation.toml` | `/etc/stationd/stationd.toml` |
  | Default CUPS credentials directory | `/var/lib/rak-basicstation/credentials` | `/var/lib/stationd/credentials` |
  | systemd unit | `rak-basicstation.service` | `stationd.service` |
  | OpenWrt packages | `rak-basicstation`, `luci-app-rak-basicstation` | `stationd`, `luci-app-stationd` |
  | UCI config | `/etc/config/rak-basicstation` | `/etc/config/stationd` |
  | OpenWrt CUPS credentials | `/etc/rak-basicstation/credentials` | `/etc/stationd/credentials` |
  | OpenWrt generated config | `/var/etc/rak-basicstation/` | `/var/etc/stationd/` |
  | LuCI menu | "BasicStation Forwarder" | "Basics Station" |
  | Docker image | `rak-basicstation` | `rakwireless/stationd` |
  | Release tarballs | `rak-basicstation_<version>_<arch>.tar.gz` | `stationd_<version>_<arch>.tar.gz` |

- **The version reported to the LNS (`firmware`) and to CUPS (`package`) is now
  `stationd v<version> (<backend> backend)`, and the syslog tag is `stationd`.** CUPS
  release rules and log filters that match `rak-basicstation` need updating.

### Added
- **Upgrades from `rak-basicstation` carry the settings over** on all package formats. See
  "Upgrading from rak-basicstation" in the README.
  - The OpenWrt package ships `/etc/uci-defaults/90_stationd_migrate`, which moves the UCI
    config on sysupgrade or opkg install before the service starts. The OpenWrt and mipsel
    packages don't conflict with `rak-basicstation`, so they can be installed next to it
    while this runs.
  - The Debian package conflicts with, replaces and provides `rak-basicstation`. Its
    `postinst` copies the old config on first install.
  - The mipsel IPK `postinst` copies the old config and carries over whether the service
    was enabled.
  - In every case, an already-edited new config is never overwritten, and CUPS credentials
    are removed from the old directory only after they were copied.

### Fixed
- **opkg upgrades no longer reset the settings.** The OpenWrt package now declares
  `/etc/config/stationd` as a conffile, and the RAK mipsel IPK declares
  `/etc/stationd/stationd.toml`.
- The OpenWrt package Makefile in this repository named version 0.3.1 while the crate was
  at 0.3.2. It now matches the crate.
- **The mipsel and armv5te builds work again.** 0.3.2's mesh fix used a 64-bit atomic for
  the synthesized uplink counter, and neither target has one. A mutex replaces it.

## [0.3.2] — 2026-07-27

### Fixed
- **Mesh downlinks now work end to end.** Four independent defects prevented a downlink
  from ever reaching a device behind a ChirpStack Gateway Mesh relay:
  - **Downlink TX power was hardcoded to `0`**, which the mesh relay rejects outright
    (`No TX Power equal or lower than: 0`), so the frame was never transmitted. Power is
    now derived from the `router_config` region — capped by `max_eirp` when the LNS sends
    it, and clamped to the relay's minimum with a warning when that would be exceeded.
    The direct concentratord path is unchanged and still emits `0`.
  - **The relayed-uplink context was misparsed as a 4-byte `count_us`.** The mesh proxy
    replaces `rx_info.context` with `[1,2,3] + relay_id + uplink_id`, so the derived
    counter was the constant `0x010203F1` and every uplink collapsed onto a single cache
    key. A distinct per-uplink `xtime` is now synthesized for mesh contexts; plain
    concentratord contexts keep their real `count_us` unchanged.
  - **`xtime` was computed twice**, independently, for the cache key and for the value
    reported to the LNS. They are now one value, so they cannot diverge.
  - **The `xtime` offset some LNS apply was ignored.** ChirpStack echoes `xtime` verbatim
    and puts the whole window in `RxDelay`; TTN returns `uplink_xtime + 4s` alongside
    `RxDelay: 1`, whose sum is the real RX1 delay. The lookup now probes whole-second
    offsets and reuses the matched offset for scheduling, so a TTN join-accept is
    transmitted at +5s instead of +1s. An ambiguous match (two uplinks inside the probe
    window) is refused rather than guessed.

### Added
- `region_default_dbm()` mirroring the reference station's region table, including the
  obsolete `EU863` alias that both ChirpStack and TTN still send for `EU868`.

---

## [0.3.1] — 2026-07-24

### Added
- **Context caching trace logs** (`debug` level): the uplink path logs each cached
  `rx_info.context` blob (`xtime`, `count_us`, hex context, cache size), and the downlink
  path logs the matching cache hit for Class A and Class C. Both lines carry the same
  `xtime`, so a single exchange can be followed end to end. Cache sweeps log the number
  of expired entries.

---

## [0.3.0] — 2026-02-25

### Added
- **OpenWrt package** (`openwrt/rak-basicstation`): procd init script, UCI→TOML config
  generator shell library, and default UCI config installed to `/etc/config/rak-basicstation`.
- **LuCI web UI** (`openwrt/luci-app-rak-basicstation`): tabbed form covering Backend,
  LNS, and CUPS settings; available under *RAK → BasicStation Forwarder*.
- **MIPSEL build target** (`mipsel-unknown-linux-musl`) for RAK OpenWrt gateways.
  Tier-3 Rust target built with nightly and `-Z build-std`; `zmq-sys` compiles `libzmq`
  from bundled source via cmake — no pre-installed system library required.
- **Context caching** (`backend.concentratord.context_caching`): caches the full
  `rx_info.context` blob on uplink, keyed by the reconstructed `xtime`, and restores it
  verbatim on the matching downlink. Required for ChirpStack Gateway Mesh deployments.
  Entries expire after 60 s; cache is swept every 30 s.
- **Load test utility** (`examples/load_test.rs`): end-to-end load test with a fake
  backend and fake LNS, reporting throughput and p50/p95/p99 latency.
- **Example topology diagrams** (SVG) in `assets/`: four deployment topologies
  (BasicStation gateway, legacy bridge, multiplexer, gateway mesh).
- **GitHub Actions release workflow** (`.github/workflows/release.yml`): cross-compiles
  for amd64, arm64, and armv7; builds `.tar.gz` and `.deb` packages; pushes a multi-arch
  Docker image to Docker Hub on `v*` tag push.
- **Docker environment variable defaults**: all `${VAR_NAME}` placeholders in the config
  template have sensible defaults set by the entrypoint script.

### Changed
- Packaging assets moved to `packaging/` hierarchy:
  - `packaging/docker/` — Docker config template and entrypoint script.
  - `packaging/debian/` — systemd unit and default TOML config for `.deb` builds.
- `Dockerfile.release` copies binaries directly from artifact subdirectories
  (`dist/rak-basicstation-${TARGETARCH}${TARGETVARIANT}/rak-basicstation`), removing
  the need for a separate staging step in CI.

### Fixed
- Peer-review improvements: error message formatting, minor code quality fixes.

---

## [0.2.0] — 2026-02-24

### Added
- **Semtech UDP backend**: implements the Semtech UDP v2 packet forwarder protocol.
  Acts as a UDP server on port 1700, accepting `PUSH_DATA`/`PULL_DATA` from
  `lora_pkt_fwd` or compatible software. Gateway ID is auto-discovered from the first
  `PULL_DATA` packet.
- **Developer guide** (`docs/DEVELOPERS.md`): architecture overview, concurrency model,
  data-flow diagrams, file-by-file walkthrough, key patterns, and a guide to adding new
  backends.

### Fixed
- Device EUI byte order in Join Request frames (was big-endian, must be little-endian
  per LoRaWAN spec).
- Corrected debug log copy for `updf` uplinks.
- Removed credentials from error messages to prevent accidental secret leakage in logs.

### Removed
- `rustls-pemfile` and `dotenv` dependencies (replaced by `rustls-pki-types` PEM
  iterators and inline `${VAR_NAME}` substitution respectively).

---

## [0.1.0] — 2026-02-20

### Added
- Initial implementation of the LoRa Basics Station LNS protocol (WebSocket, v2):
  router discovery, uplink forwarding (`jreq`, `updf`, `propdf`), downlink handling
  (`dnmsg`, `dnsched`), TX confirmation (`dntxed`), time synchronization, and dynamic
  channel-plan configuration via `router_config`.
- CUPS (Configuration and Update Server) HTTPS client: periodic update checks,
  credential persistence, CRC32-based diff to avoid unnecessary credential rotation.
- ChirpStack Concentratord backend (ZMQ IPC).
- TLS authentication modes: server-only, mutual TLS, and token-based (Authorization header).
- CRC filtering: configurable forwarding of ok/invalid/missing CRC frames.
- Multi-file TOML configuration with `${VAR_NAME}` environment-variable substitution.
- `configfile` subcommand to print a commented configuration template.
- Dockerfile and `docker-compose.yml` for running alongside ChirpStack Concentratord.
- Fake Concentratord example (`examples/fake_concentratord.rs`) for integration testing
  without real gateway hardware.
- MIT license.
