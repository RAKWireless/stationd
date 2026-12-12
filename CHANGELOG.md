# Changelog

All notable changes to this project are documented here.

## [0.5.1] — 2026-12-12

### Added
- A restart hold (`backend.concentratord.restart_hold`, default 5 s): after each channel plan, and at start, stationd sends Concentratord nothing until it sees it back from the restart that applies the plan, or the hold runs out. A downlink in the hold is not sent and another plan waits. Behind ChirpStack Gateway Mesh the restart is not visible, so the full hold applies; there, a command sent during the restart leaves Gateway Mesh 4.1.3 and 4.1.4 passing no command until it is restarted.
- Each channel plan carries a version (`stationd-` and a CRC of the plan), checked against the version Concentratord reports in its stats. A plan Concentratord has lost, such as after a restart behind ChirpStack Gateway Mesh that stationd can't see, is applied again by reconnecting to the LNS; if Concentratord still runs another plan after that, stationd logs an error and stops trying for that plan.

### Fixed
- stationd started while Concentratord restarts, or before it runs, waits for it: it retries the gateway-ID read, logging each failure, every 1 s and then up to every 5 s. It used to exit and wait for the service manager to start it again.
- Frames the radio hears that aren't uplinks, such as a nearby gateway's downlinks and join accepts, are dropped with a debug line naming their type. They were logged as errors on the Concentratord backend and as warnings on the UDP backend, and with the context cache on, their context was cached.
- "Setting up … backend" is logged once at start, not twice.
- A setup error that stops stationd is logged before it exits. It used to reach only stderr, which the OpenWrt service doesn't keep.
- The RAK mipsel `.ipk` is packed in the tar format OpenWrt's opkg installs, with its files owned by root; opkg refused the previous one as "Malformed package file".

## [0.5.0] — 2026-12-06

### Changed
- A configured `ca_cert` is now the only trust anchor for the LNS and CUPS, as in Basic Station; it used to be added to the system roots.
- A TC URI delivered by CUPS now replaces `lns.server`; it used to apply only when `lns.server` was empty.
- CUPS credentials saved by 0.4.0 (`tc.cred`, `cups.cred`, `tc.uri`) are imported at first start and used.
- CRCs reported to CUPS follow Basic Station's rule and cover the set in use, so a server may resend a token or certificate-less set once after the upgrade.
- `xtime` keeps counting across the 71.6-minute wrap of the concentrator counter within a session.
- A Concentratord or packet forwarder restart starts a new session by reconnecting to the LNS; the restart that applies stationd's channel plan switches the session in place.
- The session tag in `xtime` is never 0.
- `dntxed` is sent only when the backend accepted a window, and reports that window's `DR` and `Freq`; a refused or failed downlink is logged instead.
- Downlinks are handled concurrently, so a backend slow to answer no longer holds up the LNS messages behind them.
- A `router_config` is validated before it is used; an unparseable or invalid plan, or one the backend does not accept, closes the LNS connection, which reconnects.
- A missing LoRa standard bandwidth or spreading factor, or a missing FSK bandwidth, in `router_config` goes to the backend as 0, the radio's default, as in Basic Station.
- Downlinks carry no payload CRC unless the LNS sets `addcrc` in the `dnmsg` or `dnsched` entry, as in Basic Station.
- Downlinks carry Basic Station's EIRP for the region and frequency (EU868: 16 dBm, 27 on 869.4–869.65 MHz), lowered by `max_eirp`, instead of 0; check the backend's `antenna_gain`.
- A `router_config` `max_eirp` the LNS sends lowers every downlink's EIRP whatever its value, 0 included, mesh-relayed ones too, and sets it in a region Basic Station doesn't know.

### Added
- CUPS-provided credentials and URIs are applied, committed atomically in `credentials_dir` with the previous generation kept as a backup.
- Certificates and keys may be PEM or DER (PKCS#8, SEC1 or PKCS#1 keys); a file that can't be parsed stops the connection attempt with an error naming it.
- A warning with restore commands after 3 consecutive TLS or authentication failures with a CUPS-provided set.
- The log names each connection's credential source and encodings, never key material.
- `configfile` documents the trust rule, PEM/DER support and the credential store.
- CUPS firmware updates are logged at warn level with their size, and still ignored.
- `gps` in the `version` message's `features` once the backend reports GPS time or a GPS location.
- `fake_concentratord` can send a location in its gateway stats (`[stats] location`).
- The EU868 duty cycle, kept by stationd for both backends with Basic Station's band table, rule and airtime: a window without room in its band is dropped, RX1 falling back to RX2, and `nodc` lifts the limit.
- `THIRD-PARTY-NOTICES`, installed with `LICENSE` in `/usr/share/doc/stationd/` by the `.deb`, the `.ipk` and the Docker image.

### Removed
- The unused GPS time offset learned from `timesync` responses.

### Fixed
- A `dnmsg` for an uplink of an earlier session is dropped instead of being sent against a restarted counter.
- `RxDelay` 0 now means 1 s, as in LoRaWAN; a missing `RxDelay` is 1 s with a warning.
- On Semtech UDP, the downlink result comes from the forwarder's `TX_ACK` instead of an immediate made-up success; with no `TX_ACK` within 1 s the downlink is assumed accepted.
- A stale or duplicate `TX_ACK` no longer triggers another `PULL_RESP`, and `dnsched` entries no longer share a `TX_ACK` token.
- A `TX_ACK` from another gateway is ignored.
- A slow Concentratord reply no longer causes the same downlink to be sent again; it is reported as a failure that may have been queued.
- A Concentratord ack for a different `downlink_id` is treated as a failure.
- A `dntxed` for a Class B or immediate Class C downlink no longer carries `xtime` 0, which reset The Things Stack's session for later downlinks.
- A failed or malformed `dnsched` entry no longer stops the rest of the schedule.
- A `router_config` that fails translation or that Concentratord does not answer no longer leaves its DR table in use for uplinks and downlinks.
- Channel plans that made Concentratord exit after accepting them are rejected: two boards, channels it can't place on two radios, radio centres or FSK values the HAL refuses.
- A `router_config` channel on a radio other than 0 or 1 is rejected instead of being put on radio 1, and a frequency that doesn't fit in 32 bits is rejected instead of wrapping.
- A downlink whose LNS connection has closed is no longer sent, and its result never reaches a later connection.
- ZMQ calls on the Concentratord command path no longer block async worker threads.

## [0.4.0] — 2026-12-02

### Changed
- Renamed from `rak-basicstation` to `stationd`: binary, packages, paths, systemd unit, UCI config and Docker image (see README "Upgrading from rak-basicstation").
- The version reported to the LNS and CUPS is `stationd v<version> (<backend> backend)`, and the syslog tag is `stationd`.

### Added
- Upgrades from `rak-basicstation` carry the config and CUPS credentials over on OpenWrt, Debian and the RAK mipsel IPK, never overwriting an edited new config.

### Fixed
- opkg upgrades no longer reset the settings: the OpenWrt and RAK mipsel packages declare their config as a conffile.
- The OpenWrt package Makefile now matches the crate version.
- The mipsel and armv5te builds work again: a mutex replaces the 64-bit atomic used for the mesh counter.

## [0.3.2] — 2026-07-27

### Fixed
- Mesh downlink TX power comes from the `router_config` region instead of 0, which the mesh relay rejects; the direct path still sends 0.
- Mesh-relayed uplinks get a distinct synthesized `xtime` instead of collapsing onto one cache key.
- `xtime` is computed once for both the cache key and the value reported to the LNS.
- The `xtime` offset some LNS add (TTN's `uplink_xtime + 4s`) is resolved, so TTN join-accepts go out at +5 s instead of +1 s.

### Added
- `region_default_dbm()`, mirroring the reference station's region table including the `EU863` alias.

## [0.3.1] — 2026-07-24

### Added
- Debug-level trace logs for context caching: the cached context on uplink, the cache hit on downlink, and each sweep.

## [0.3.0] — 2026-02-25

### Added
- OpenWrt package (`openwrt/rak-basicstation`): procd init script, UCI→TOML config generator and default UCI config.
- LuCI web UI (`openwrt/luci-app-rak-basicstation`) with Backend, LNS and CUPS tabs.
- MIPSEL build target (`mipsel-unknown-linux-musl`) for RAK OpenWrt gateways, with `libzmq` built from bundled source.
- Context caching (`backend.concentratord.context_caching`), which ChirpStack Gateway Mesh requires.
- Load test utility (`examples/load_test.rs`) reporting throughput and latency percentiles.
- Deployment topology diagrams (SVG) in `assets/`.
- GitHub Actions release workflow building tarballs, `.deb` packages and a multi-arch Docker image on `v*` tags.
- Defaults for every `${VAR_NAME}` placeholder in the Docker config template.

### Changed
- Packaging assets moved under `packaging/` (`docker/`, `debian/`).
- `Dockerfile.release` copies binaries straight from the CI artifact directories.

### Fixed
- Error message formatting and minor code quality issues.

## [0.2.0] — 2026-02-24

### Added
- Semtech UDP packet forwarder backend, with the gateway ID taken from the first `PULL_DATA`.
- Developer guide (`docs/DEVELOPERS.md`).

### Fixed
- DevEUI byte order in Join Request frames is little-endian, as LoRaWAN specifies.
- Debug log text for `updf` uplinks.
- Credentials no longer appear in error messages.

### Removed
- The `rustls-pemfile` and `dotenv` dependencies.

## [0.1.0] — 2026-02-20

### Added
- LoRa Basics Station LNS protocol over WebSocket: router discovery, uplinks, downlinks, `dntxed`, time synchronization and `router_config`.
- CUPS HTTPS client with periodic update checks and credential persistence.
- ChirpStack Concentratord backend over ZMQ.
- Server-only TLS, mutual TLS and token authentication.
- Configurable forwarding of frames with an ok, invalid or missing CRC.
- Multi-file TOML configuration with `${VAR_NAME}` substitution.
- `configfile` subcommand printing a commented configuration template.
- Dockerfile and `docker-compose.yml` for running alongside ChirpStack Concentratord.
- Fake Concentratord example for testing without gateway hardware.
- MIT license.
