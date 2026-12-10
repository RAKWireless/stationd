# stationd

A LoRa Basics™ Station daemon for existing radio stacks: ChirpStack Concentratord or the Semtech UDP packet forwarder.

> stationd was called **rak-basicstation** up to version 0.3.x. See [Upgrading from rak-basicstation](#upgrading-from-rak-basicstation).

stationd is a LoRaWAN packet forwarder that implements the [LoRa Basics Station](https://doc.sm.tc/station/) protocol. It supports two backends for receiving uplink frames and sending downlinks:

- **ChirpStack Concentratord** (ZMQ IPC) - communicates with concentratord for SX130x hardware access.
- **Semtech UDP Packet Forwarder** - acts as a UDP server for any standard Semtech UDP packet forwarder (`lora_pkt_fwd` or compatible).

## What It Does

This is a Rust implementation of the [LoRa Basics Station](https://github.com/lorabasics/basicstation) protocol that bridges gateway hardware (via either backend) with LoRaWAN Network Servers using the BasicStation LNS/CUPS protocols.

![Architecture overview](assets/architecture-overview.svg)

## Features

- **LNS Protocol (v2)**: WebSocket-based communication with LoRaWAN Network Servers
  - Router discovery (`/router-info`)
  - Uplink forwarding (`jreq`, `updf`, `propdf`)
  - Downlink handling (`dnmsg`, `dnsched`) for Class A, B, and C
  - Downlink TX confirmation (`dntxed`) when the backend accepts a window (see [Downlink confirmation and LBT](#downlink-confirmation-and-lbt))
  - Sessions that follow backend restarts, and an `xtime` that never goes back across the
    counter wrap (see [Sessions and xtime](#sessions-and-xtime))
  - Dynamic channel plan configuration via `router_config`, validated before use: a plan that is malformed, or that Concentratord could not run, is rejected with one error line, and the connection closes so that the LNS sends its plan again (rules in `docs/PRD.md`, LNS-03)
  - The EU868 duty cycle kept by stationd itself, for both backends, with Basic Station's band table and rule (see [EU868 duty cycle](#eu868-duty-cycle))
- **CUPS Protocol**: HTTPS-based credential and configuration management
  - Periodic update checks with configurable intervals
  - URI and credential updates from the server, validated, then applied in one atomic step with the previous set kept as a backup
  - CRCs reported as Basic Station does, so credential rotations converge
- **Authentication**: TLS server auth, mutual TLS, and token-based auth; certificates and keys in PEM or DER
- **CRC filtering**: Configurable forwarding of ok/invalid/missing CRC frames
- **Dual backend**: ChirpStack Concentratord (ZMQ) or Semtech UDP Packet Forwarder, selectable via config
- **Context caching** (concentratord): optionally caches the full `rx_info.context` blob on uplink and restores it verbatim on the matching downlink

## Compatible With

- [The Things Network](https://www.thethingsnetwork.org/) (TTN/TTI)
- [ChirpStack](https://www.chirpstack.io/) (with BasicStation support)
- [AWS IoT Core for LoRaWAN](https://docs.aws.amazon.com/iot/latest/developerguide/connect-iot-lorawan.html)
- Any LNS implementing the BasicStation protocol

## Requirements

- A gateway backend (one of):
  - [ChirpStack Concentratord](https://github.com/chirpstack/chirpstack-concentratord) running and configured for your gateway hardware
  - A Semtech UDP Packet Forwarder (`lora_pkt_fwd` or compatible) sending to the configured UDP bind address
- A LoRaWAN Network Server with BasicStation/LNS protocol support

## Upgrading from rak-basicstation

Version 0.4.0 renamed the project, its binary, packages, services and paths from `rak-basicstation` to `stationd`. The packages carry existing settings over on their own. Docker users change two mounts.

| Item | Before | After |
|---|---|---|
| Binary | `/usr/bin/rak-basicstation` | `/usr/bin/stationd` |
| Config file (Debian, Docker, RAK mipsel IPK) | `/etc/rak-basicstation/rak-basicstation.toml` | `/etc/stationd/stationd.toml` |
| Default CUPS credentials directory | `/var/lib/rak-basicstation/credentials` | `/var/lib/stationd/credentials` |
| systemd unit | `rak-basicstation.service` | `stationd.service` |
| OpenWrt packages | `rak-basicstation`, `luci-app-rak-basicstation` | `stationd`, `luci-app-stationd` |
| UCI config | `/etc/config/rak-basicstation` | `/etc/config/stationd` (same sections and options) |
| OpenWrt CUPS credentials | `/etc/rak-basicstation/credentials` | `/etc/stationd/credentials` |
| Docker image | `rak-basicstation` | `rakwireless/stationd` |
| Syslog tag, version reported to LNS and CUPS | `rak-basicstation v0.3.x (…)` | `stationd v<version> (…)` |

All three package formats follow two rules when they find an old installation:

- **Settings** are carried over only into a config that is still the packaged default. If you already edited the new config, it is kept, the old file stays where it is, and a notice is logged so you can merge by hand.
- **CUPS credentials** in the old default directory are copied to the new one. The old directory is removed only after the copy succeeded. If it fails, the config keeps pointing at the old directory and a warning is logged. A custom `credentials_dir` is never changed.

**Debian / Ubuntu.** Install the new package with apt, which removes the old one:

```sh
sudo apt install ./stationd_0.5.0-1_amd64.deb
```

The old `/etc/rak-basicstation/rak-basicstation.toml` is copied into `/etc/stationd/stationd.toml` on this first install. Once you have checked the new service (`systemctl status stationd`), remove what is left of the old package with `sudo apt purge rak-basicstation`.

**OpenWrt / ConnectOS.**

- A **sysupgrade** that keeps settings carries them over on its own. On the first boot, `/etc/uci-defaults/90_stationd_migrate` moves `/etc/config/rak-basicstation` to `/etc/config/stationd` before the service starts.
- With **opkg**, install the new packages next to the old ones, then remove the old ones:

  ```sh
  opkg install stationd luci-app-stationd
  opkg remove luci-app-rak-basicstation rak-basicstation
  ```

  The packages are meant to be installed side by side for this step, which is why `stationd` doesn't conflict with `rak-basicstation`. Installing it moves the settings over, then stops and disables the old service. Remove the old packages afterwards, not before: removing `rak-basicstation` first would delete its settings.

**RAK mipsel IPK.** Same approach: `opkg install` the new `.ipk`, then `opkg remove rak-basicstation`. Installing it copies the old TOML, renames the original to `rak-basicstation.toml.migrated`, stops and disables the old service, and enables `stationd` if the old service was enabled.

**Docker.** Use the `rakwireless/stationd` image, and change the mount targets in your compose file. Keep the same named volume, so the credentials stored in it follow:

```yaml
    volumes:
      - ./certs:/etc/stationd/certs:ro                    # was /etc/rak-basicstation/certs
      - cups-credentials:/var/lib/stationd/credentials    # was /var/lib/rak-basicstation/credentials
```

If you mount your own config file, mount it at `/etc/stationd/stationd.toml`.

**CUPS update rules and log filters.** stationd reports itself as `stationd v<version> (<backend> backend)` in the CUPS `package` field and the LNS `firmware` field. Its syslog tag is `stationd`. Update any CUPS release rule that matches `rak-basicstation v*`, and any log filter such as `logread -e rak-basicstation`.

## Building

### Prerequisites

- Rust 1.89+ (automatically managed via `rust-toolchain.toml`)
- protobuf compiler (`protoc`) with well-known types:
  - Fedora/RHEL: `sudo dnf install protobuf-devel`
  - Debian/Ubuntu: `sudo apt install protobuf-compiler libprotobuf-dev`
- ZeroMQ development libraries — only needed for the `concentratord` feature:
  - Fedora/RHEL: `sudo dnf install zeromq-devel`
  - Debian/Ubuntu: `sudo apt install libzmq3-dev`

### Build

```sh
# Both backends (default)
cargo build --release

# Only Semtech UDP backend (no ZMQ dependency)
cargo build --release --no-default-features --features semtech_udp

# Only Concentratord backend
cargo build --release --no-default-features --features concentratord
```

### Cross-compilation

Cross-compilation for embedded targets uses the `cross` tool. A specific pinned revision is
required — use the Makefile target to install it locally:

```sh
# Install the pinned cross version into .cargo/bin/ (once)
make dev-dependencies

# Build for all targets
make build

# Build for a specific target
make build-aarch64-unknown-linux-musl
```

Supported targets:
- `x86_64-unknown-linux-musl` (AMD64)
- `aarch64-unknown-linux-musl` (ARM64, e.g. Raspberry Pi 4)
- `armv7-unknown-linux-musleabihf` (ARM32 hard-float)
- `armv5te-unknown-linux-musleabi` (ARM v5)
- `mipsel-unknown-linux-musl` (MIPS little-endian, RAK OpenWrt gateways)

> **Note:** MIPSEL is a Rust tier-3 target and requires a nightly toolchain.
> Both backends are built by default; `zmq-sys` compiles `libzmq` from its bundled source
> via cmake, so no pre-installed system library is needed. Use the Makefile target
> `build-mipsel-unknown-linux-musl`, which handles the required
> `cross +nightly-2026-01-27 -Z build-std=panic_abort,std` flags automatically.

### Tests

```sh
cargo test
cargo clippy --no-deps
```

## Configuration

Configuration is via TOML file. Generate a template:

```sh
stationd configfile
```

Pass one or more config files at startup:

```sh
stationd -c /etc/stationd/stationd.toml
```

### Example Configuration (Concentratord backend)

```toml
[logging]
  level = "info"
  log_to_syslog = false

[backend]
  enabled = "concentratord"

  [backend.filters]
    forward_crc_ok = true
    forward_crc_invalid = false
    forward_crc_missing = false

  [backend.concentratord]
    event_url = "ipc:///tmp/concentratord_event"
    command_url = "ipc:///tmp/concentratord_command"
    # context_caching = false  # Set to true when using chirpstack-gateway-mesh
    # restart_hold = "5s"      # Send Concentratord nothing this long after a plan

[lns]
  server = "wss://lns.example.com:8887"
  reconnect_interval = "5s"
  ca_cert="..."
  tls_cert="..."
  tls_key="..."

[cups]
  enabled = false
```

### Example Configuration (Semtech UDP backend)

```toml
[logging]
  level = "info"
  log_to_syslog = false

[backend]
  enabled = "semtech_udp"
  # gateway_id = ""  # Optional; auto-discovered from first PULL_DATA if empty

  [backend.filters]
    forward_crc_ok = true
    forward_crc_invalid = false
    forward_crc_missing = false

  [backend.semtech_udp]
    bind = "0.0.0.0:1700"
    time_fallback_enabled = false

[lns]
  server = "wss://lns.example.com:8887"
  reconnect_interval = "5s"
  ca_cert="..."
  tls_cert="..."
  tls_key="..."

[cups]
  enabled = false
```

Environment variables can be substituted in the config file using `${VAR_NAME}` syntax.

### Downlink confirmation and LBT

stationd sends `dntxed` only when the backend accepted one of a downlink's windows, and reports that window's `DR` and `Freq`. For a refused or failed downlink it logs a warning with each window's status, and sends nothing.

- **Accepted means queued, not transmitted.** Concentratord and the packet forwarder accept a frame when they queue it, and only log what happens at transmit time. An LBT/CCA refusal at that point is therefore not seen: in LBT regions, configure LBT in the backend itself. `router_config.nocca` is ignored.
- **Semtech UDP.** The result comes from the forwarder's `TX_ACK`. A forwarder that sends none within 1 s has the downlink assumed accepted, and is reported once in the log; a lost `TX_ACK` looks the same.
- **Concentratord.** A downlink is sent once. A reply slower than 500 ms is reported as a failure that may have been queued.

### Downlink TX power

Every downlink carries the EIRP LoRa Basics Station would transmit at for the region and frequency, so the radio uses the matching entry of its gain table. Up to 0.4.0, stationd asked for power 0, and the radio used its lowest entry.

| Region (other names accepted) | EIRP |
|---|---|
| EU868 (`EU863`) | 16 dBm; 27 dBm on 869.4–869.65 MHz, both ends included, where RX2 is |
| IL915 | 14 dBm; 20 dBm on 916.2–916.4 MHz |
| KR920 | 23 dBm |
| AS923-1 (`AS923JP`) | 13 dBm |
| US915 (`US902`) | 26 dBm |
| AU915 | 30 dBm |
| Any other (`AS923`, `IN865`, `RU864`, `CN470`, …) | 14 dBm, with a warning |

- **`max_eirp`.** A `router_config.max_eirp` lowers these values when it is lower, 0 and below included, as on Basic Station. In a region outside the table it replaces the 14 dBm, so it may raise it. ChirpStack and The Things Stack leave it out.
- **Whole dBm, bounded.** A fractional EIRP is rounded down, and the power stays within −30…50 dBm, with a warning when a `max_eirp` falls outside. The Semtech UDP backend sends `powe` within 0…50, because the protocol defines it unsigned.
- **The antenna gain is the backend's.** The power is EIRP: Concentratord and the packet forwarder subtract their configured `antenna_gain` before choosing a gain-table entry. Concentratord's default is 2 dBi, which ConnectOS ships for every board, outdoor ones included; Semtech's packet forwarders default to 0. Set it to your antenna's gain minus the cable loss. Left at 2 dBi with a 6 dBi antenna, RX2 radiates about 31 dBm EIRP, where EU868 allows 29.15 dBm on 869.4–869.65 MHz. With an antenna above about 4 dBi, a board whose lowest gain entry is 12 dBm is already above 16 dBm EIRP on the 1 % bands, whatever stationd asks for.
- **Gateway Mesh.** A downlink relayed through Gateway Mesh carries the same power, raised to 12 dBm when lower: the border gateway refuses any power below its `mappings.tx_power` table, which starts at 12 dBm in the region files Gateway Mesh ships.
- **Older UDP packet forwarders.** Semtech's SX1301 packet forwarder v4.0.1 and the picoGW packet forwarder accept only a power that, less their antenna gain, is exactly an entry of their gain table, and refuse the window with `TX_POWER` otherwise: AU915's 30 dBm, a `max_eirp` between entries, or a region value shifted by a non-zero `antenna_gain`. stationd then tries the next window. Use a forwarder that takes the nearest lower entry instead, such as Semtech's SX1302 packet forwarder or an SX1301 forwarder patched to do so.
- **The log.** Each `router_config` logs the rule, for example `Downlink TX power (EIRP; the backend subtracts its configured antenna gain), region: EU868, max_eirp: absent, 16 dBm, 27 dBm on 869400000-869650000 Hz`.

### Authentication Modes

| Mode | `ca_cert` | `tls_cert` | `tls_key` | Description |
|------|-----------|------------|-----------|-------------|
| No Auth | - | - | - | Plain WS/HTTP (development only) |
| Server Auth | CA cert | - | - | TLS, server verified |
| Mutual TLS | CA cert | Client cert | Client key | Both sides verified |
| Token Auth | CA cert | - | Auth token file | TLS + Authorization header |

The same modes apply to `[lns]` and `[cups]`.

- **PEM or DER.** Certificates and keys may be either; the format is read from the content, not the file name. Keys may be PKCS#8, SEC1 (EC) or PKCS#1 (RSA). A certificate file may hold several certificates: PEM sections, or DER certificates one after the other.
- **The trust file is the only anchor.** When `ca_cert` is set, the server's certificate must chain to a certificate in it. The system's root certificates (LNS), or the roots built into stationd (CUPS), are used only when no `ca_cert` is set. 0.4.0 added `ca_cert` to the system roots: a deployment whose server chains to a public CA while a different `ca_cert` is configured must remove or fix `ca_cert`.
- **Bad files stop the attempt.** A file that is set but can't be read, or holds no usable certificate or key, stops that connection attempt with an error naming the file. The next attempt follows `reconnect_interval` (LNS) or `resync_interval` (CUPS).
- **Token.** Without `tls_cert`, `tls_key` holds a bare token, sent as `Authorization: Bearer <token>`.

The log shows where each connection's credentials come from and how they are encoded, never the key itself, for example `LNS credentials from config: trust=der (1 cert), cert=der, key=der sec1; URI from config`.

### CUPS-provided credentials

With CUPS enabled, the server can send new credentials and URIs for the LNS ("TC") and for CUPS itself. stationd checks each set before storing it: the certificates and key must parse and fit together, or the token must be an HTTP header line. A set that fails is not stored, and the check counts as failed, so it is retried at `resync_interval`.

**Precedence.** Once CUPS has delivered a set for a category, it is used instead of the config files, which remain the bootstrap set. A URI from CUPS replaces the configured one: the TC URI replaces `lns.server`, and the CUPS URI replaces `cups.server`. An explicit `lns.discovery_endpoint` still sets the discovery URL. Nothing in `credentials_dir` is used while `cups.enabled` is false. After a TC update, the LNS connection is closed and reopened with the new set.

**Layout.** In `cups.credentials_dir`:

| Path | What |
|---|---|
| `tc.current`, `cups.current` | One line: the number of the generation in use. Missing: the config files are used |
| `tc.d/<n>/tc.trust`, `tc.crt`, `tc.key`, `tc.uri` | Generation `n` of the TC set, as the server sent it: DER certificates and key, or the token's header line in `tc.key`. An empty file means the element is absent |
| `cups.d/<n>/cups.trust`, `cups.crt`, `cups.key`, `cups.uri` | The same for CUPS |
| `tc.cred.imported`, `cups.cred.imported`, `tc.uri.imported` | The files of 0.4.0 and earlier, after their import |

Folders are `0700` and files `0600`. Each category keeps the generation in use and the one before it.

**Commits.** A new set is written as a complete generation folder and synced; then `<category>.current` is replaced in one atomic rename. A running stationd therefore uses either the old set or the new one, never a mix. If the gateway loses power around a commit, it comes back with the old or the new set, each complete. That relies on the filesystem honouring sync and rename, and it has not been tested by cutting power on OpenWrt's overlay filesystem.

**When a CUPS-provided set fails.** stationd never switches sets by itself. When 3 connection attempts in a row fail at TLS or authentication with a CUPS-provided set (the set can't be loaded, the handshake fails, or the server answers 401 or 403), it logs one warning naming the generation in use and the commands below. DNS, connection and timeout failures don't count: they say nothing about the set. To recover:

1. Correct the CUPS server, or stop it from offering the bad set. As long as it offers the set, it delivers it again at the next CUPS check, whatever you restore here.
2. Restore the previous generation with `echo <n> > <credentials_dir>/tc.current` (or `cups.current`), or return to the config files with `rm <credentials_dir>/tc.current`.

Both take effect at the next connection attempt, without a restart.

**Upgrading from 0.4.0.** 0.4.0 saved CUPS deliveries as `tc.cred`, `cups.cred` and `tc.uri`, but never used the X.509 credentials in them. At its first start, stationd imports them as a generation and renames them with an `.imported` suffix; from then on they are used. A file that doesn't parse is left in place with a warning, and the config files stay in use. If a `.current` file already exists but is damaged, nothing is imported or renamed, and an error names the file.

**Firmware updates** sent by CUPS are logged and ignored. The CRCs of `sig_keys` are still reported.

## Testing

Example utilities for testing without real hardware are in `examples/`. See [`examples/README.md`](examples/README.md) for details:

- **`fake_concentratord`** — simulates the Concentratord ZMQ API (publishes uplinks, handles commands)
- **`load_test`** — end-to-end load test (fake backend + fake LNS) with throughput and latency reporting

## Docker

A `docker-compose.yml` is provided for running stationd alongside ChirpStack Concentratord. Configuration is done via environment variables, which are substituted into the TOML config template at startup using `${VAR_NAME}` syntax. All variables have sensible defaults set by the entrypoint script, so only the ones you need to change must be specified.

### Environment Variables

| Variable | Description | Default |
|---|---|---|
| `BACKEND_ENABLED` | Backend to use: `concentratord` or `semtech_udp` | `concentratord` |
| `BACKEND_GATEWAY_ID` | Gateway EUI-64 identifier (leave empty for auto-discovery) | _(empty)_ |
| `CONCENTRATORD_EVENT_URL` | ZMQ IPC URL for Concentratord event socket | `ipc:///tmp/concentratord_event` |
| `CONCENTRATORD_COMMAND_URL` | ZMQ IPC URL for Concentratord command socket | `ipc:///tmp/concentratord_command` |
| `CONCENTRATORD_CONTEXT_CACHING` | Cache full `rx_info.context` on uplink and restore it on the matching downlink (concentratord backend only; required for Gateway Mesh) | `false` |
| `SEMTECH_UDP_BIND` | UDP bind address for the Semtech UDP backend | `0.0.0.0:1700` |
| `LNS_SERVER` | LNS WebSocket server URI | `wss://localhost:8887` |
| `LNS_RECONNECT_INTERVAL` | Reconnect interval after LNS disconnection | `5s` |
| `CUPS_ENABLED` | Enable the CUPS update client | `false` |
| `CUPS_SERVER` | CUPS server URL | _(empty)_ |
| `LOG_LEVEL` | Logging level: `TRACE`, `DEBUG`, `INFO`, `WARN`, `ERROR`, `OFF` | `info` |

### TLS Certificates

Mount your TLS certificates and keys to `/etc/stationd/certs/` (read-only):

| File | Purpose |
|---|---|
| `tc.trust` | CA certificate for LNS server verification |
| `tc.cert` | Client certificate for LNS mutual TLS |
| `tc.key` | Client key or auth token for LNS |
| `cups.trust` | CA certificate for CUPS server verification |
| `cups.cert` | Client certificate for CUPS mutual TLS |
| `cups.key` | Client key or auth token for CUPS |

### Quick Start

```sh
# Set your LNS server and start
LNS_SERVER=wss://lns.example.com:8887 docker compose up -d
```

### Publishing Multi-arch Images to Docker Hub

The provided GitHub Actions workflow (`.github/workflows/release.yml`) builds and pushes a
multi-arch manifest covering `linux/amd64`, `linux/arm64`, and `linux/arm/v7` on every
`v*` tag push.

**How it works:**

1. The three target binaries are cross-compiled with `cross` (native cross-compilation — no QEMU):
   - `x86_64-unknown-linux-musl` → `linux/amd64`
   - `aarch64-unknown-linux-musl` → `linux/arm64`
   - `armv7-unknown-linux-musleabihf` → `linux/arm/v7`
2. Binaries are downloaded into artifact subdirectories under `dist/` (`dist/stationd-amd64/stationd`, etc.). `Dockerfile.release` references them as `dist/stationd-${TARGETARCH}${TARGETVARIANT}/stationd`, which resolves to the correct per-arch binary at build time.
3. `docker buildx` assembles the multi-arch manifest using `Dockerfile.release`, which simply copies the right binary — no compilation happens inside Docker.

Because the musl binaries are fully statically linked (ZMQ is bundled by `zmq-sys`), the
runtime image only requires `ca-certificates` and has no `libzmq` dependency.

**Required repository secrets:**

| Secret | Description |
|---|---|
| `DOCKERHUB_USERNAME` | Docker Hub account username, with push rights to `rakwireless/stationd` |
| `DOCKERHUB_TOKEN` | Docker Hub [access token](https://docs.docker.com/security/for-developers/access-tokens/) (not your password) |

**To trigger a release:**

```sh
git tag v1.2.3
git push origin v1.2.3
```

The workflow produces tags `1.2.3`, `1.2`, and `latest` on Docker Hub.

**To build and push manually:**

```sh
# Install the pinned cross version (once)
make dev-dependencies

# Cross-compile and stage the binaries
make build-x86_64-unknown-linux-musl
make build-aarch64-unknown-linux-musl
make build-armv7-unknown-linux-musleabihf
mkdir -p dist/stationd-amd64 dist/stationd-arm64 dist/stationd-armv7
cp target/x86_64-unknown-linux-musl/release/stationd  dist/stationd-amd64/stationd
cp target/aarch64-unknown-linux-musl/release/stationd  dist/stationd-arm64/stationd
cp target/armv7-unknown-linux-musleabihf/release/stationd dist/stationd-armv7/stationd

# Build and push the multi-arch image
docker buildx build -f Dockerfile.release \
  --platform linux/amd64,linux/arm64,linux/arm/v7 \
  --push -t rakwireless/stationd:latest .
```

## EU868 duty cycle

With an EU868 channel plan, stationd keeps the duty cycle itself, before a downlink reaches
the backend, so the limit holds on either backend. The band table, the rule and the airtime
are Basic Station's (LoRa Basics Station's `dutycycle.c`, as kept in
[xoseperez/basicstation](https://github.com/xoseperez/basicstation)). Other regions are not
checked.

| Band | Frequencies | Up to | Duty cycle | Airtime in an hour |
|---|---|---|---|---|
| K | 863–865 MHz | 16 dBm | 0.1 % | 3.6 s |
| L | 865–868 MHz | 16 dBm | 1 % | 36 s |
| M | 868.0–868.6 MHz | 16 dBm | 1 % | 36 s |
| N | 868.7–869.2 MHz | 16 dBm | 0.1 % | 3.6 s |
| P | 869.4–869.65 MHz | 29 dBm | 10 % | 360 s |
| Q | 869.7–870 MHz | 9 dBm | none | no limit |
| Q | 869.7–870 MHz | 16 dBm | 1 % | 36 s |

- **The rule.** A frame belongs to the first row whose range holds its frequency (the upper
  end excluded) and that allows its power. It is sent only if its band's airtime in the
  hour that ends with it, its own included, fits the band's budget. The hour is kept in
  one-minute slots per band, so a band can reopen up to a minute later than an exact count
  would allow, never earlier. A frame no row allows is never sent.
- **Which window goes out.** A Class A or C downlink whose RX1 has no room goes out in RX2,
  and its `dntxed` names RX2. When no window is left, nothing reaches the backend, no
  `dntxed` is sent, and a warning names each window's band and why it was refused; the
  windows read `DUTY_CYCLE_OVERFLOW`. Class B frames and `dnsched` entries are checked the
  same way. A refused `dnsched` entry is logged, and the schedule goes on.
- **The power that chooses the band.** A frame's band comes from the EIRP its power is
  taken from ([Downlink TX power](#downlink-tx-power)): 16 dBm, or 27 dBm on
  869.4–869.65 MHz (both ends included), each lowered to `router_config.max_eirp` when
  that is lower, 0 included. With `max_eirp` 9 or less, frames on 869.7–870 MHz fall in
  the row with no limit. The frame carries that EIRP rounded down to whole dBm, so
  Concentratord, whose band table is the same, puts it in the same band. The one exception
  is a `max_eirp` strictly between 9 and 10 dBm on 869.7–870 MHz: stationd counts the 1 %
  row, and Concentratord the row with no limit.
- **`nodc`.** `router_config.nodc: true` lifts the limit, as on Basic Station. A frame no
  row allows is still refused, and airtime is still counted, so when `nodc` goes off again
  the hour that passed is judged. stationd logs each change.
- **When a frame counts.** From the moment the backend queues it, not once it is on air,
  since stationd doesn't learn when that happens. While a downlink waits for the backend's
  answer, its RX1 and RX2 both count, so that two downlinks handled at the same time can't
  both take a band's last room. Then the window the backend accepted counts; a downlink it
  refused counts nothing. When the answer leaves open whether the frame was queued (no
  reply in time, or the send cut short), every window counts until it leaves the hour.
  When the backend reports that nothing was sent (on Semtech UDP: no `PULL_DATA` from the
  packet forwarder yet, or a `PULL_RESP` that couldn't be sent), the windows count nothing.
- **When a frame can start.** Each frame gets the range of times at which it could go on
  air, and is checked over every hour that can end while it is on air, with every queued
  frame counted wherever in its range it could be:
  - **Timed from an uplink** (Class A, Class C answering an uplink): at the backend's
    counter for the uplink plus the delay, which stationd reckons from its estimate of the
    backend's counter, within 2 s plus 100 ppm of the time since the last uplink. Before
    the first uplink of a session, anywhere in the next 512 s.
  - **At a GPS time** (Class B, `dnsched`): within 2 s of that time. stationd reads GPS time
    from the latest uplink that carried one, if it came in the last 10 minutes, and
    otherwise from the host clock. It warns when the two differ by more than 2 s.
  - **Sent at once** (Class C with no uplink to answer): in the backend's first free slot,
    which is no later than the frames the backend may hold ahead of it, and the beacons it
    may schedule itself, allow.
  - The ranges hold when the backend's queue holds only stationd's frames and its own
    beacons (not so where Gateway Mesh runs, see below), when the host clock is within 2 s
    of GPS time if no recent uplink carried GPS time, and when a downlink reaches the
    backend within 420 ms. A wider range only makes stationd stricter.
- **The hour lives as long as stationd.** It carries over LNS reconnects, new channel plans
  and backend restarts, and starts empty when stationd starts, as on Basic Station and
  Concentratord.
- **No payload CRC on downlinks**, as LoRaWAN specifies and as Basic Station sends them,
  unless the LNS sets `addcrc` in the `dnmsg` or the `dnsched` entry. The airtime follows.
- **A window whose airtime can't be computed** (a spreading factor outside 7–12, or a
  bandwidth other than 125, 250 or 500 kHz) is dropped, with a log line.
- **Gateway Mesh.** Downlinks relayed by [ChirpStack Gateway
  Mesh](#4-gateway-mesh) are neither checked nor counted: Gateway Mesh sends a mesh packet
  of its own in their place, on a frequency, power and data rate stationd doesn't see.
  Gateway Mesh also sends frames that never pass through stationd. On a Gateway Mesh border
  gateway, turn on Concentratord's `ENFORCE_DC`, which is the only limit on those frames.
- **Concentratord's `ENFORCE_DC`.** For the traffic stationd has counted since it started,
  `ENFORCE_DC` refuses nothing stationd let through. It also counts what stationd can't
  see: the hour before stationd restarted, Gateway Mesh's frames, and the backend's
  beacons. It chooses the same band as stationd, apart from the 9–10 dBm case above,
  where it is the laxer. Leave it as you have it, except on a Gateway Mesh border gateway,
  as above.
- **Compared with Basic Station.** Given the same traffic, stationd is at most stricter.
  Counting a frame from when it is queued, it may move a later frame to RX2, or refuse it,
  while an earlier frame waits; Basic Station counts a frame once it is on air and checks
  it again at its start. stationd doesn't claim the same frames on air.
  `tests/fixtures/dutycycle/` holds the cases both are checked against.

## Sessions and xtime

Every uplink carries an `xtime`: a session tag in bits 48-55 and a counter in bits 0-47. The
LNS echoes it in its `dnmsg`, and stationd only transmits a downlink timed from an `xtime`
of the current session; one from an earlier session is dropped with an error, as Basic
Station does.

- **The counter** is the backend's 32-bit microsecond counter, extended within a session so
  that it keeps counting past the wrap every 71.6 minutes. Before the first wrap it is the
  backend's value unchanged.
- **A session starts** on every LNS connection, and whenever the backend's counter resets:
  - Concentratord restarts are seen on its event socket, or as a counter jump on the next
    uplink. The restart Concentratord does to apply stationd's channel plan switches the
    session on the open connection. Any other restart closes the connection; the next one
    starts a new session and receives the channel plan again.
  - A Semtech UDP packet forwarder restart is seen as a jump in `tmst` on the next uplink,
    which is dropped, and the connection is reopened.
- **`gps` in `features`**: the `version` message advertises `gps` once the backend has
  delivered GPS time on an uplink, or a GPS location (Concentratord gateway stats, a UDP
  `stat` with coordinates), from the next connection on. Static coordinates the backend
  labels as GPS count too.
- **Time sync**: stationd sends no `timesync` requests and keeps no GPS time offset; Class
  B timing goes to the backend as GPS time.

## Project Structure

```
src/
├── main.rs                 # Entry point, CLI, signal handling
├── lib.rs                  # Module declarations
├── airtime.rs              # LoRa and FSK airtime, ported from Basic Station (Semtech BSD-3)
├── dutycycle.rs            # EU868 bands, one-minute slots, pending frames and reservations
├── config.rs               # TOML configuration structures
├── logging.rs              # stdout/syslog setup
├── metadata.rs             # Gateway metadata collection
├── tls.rs                  # PEM/DER parsing, rustls client configuration
├── credentials/
│   ├── mod.rs              # Credential set and URI in effect, CRCs, failure warning
│   ├── blob.rs             # CUPS credential blob split, token header, CRC
│   └── store.rs            # Generation folders, atomic commit, recovery, 0.4.0 import
├── backend/
│   ├── mod.rs              # Backend trait, dispatch, and setup
│   ├── concentratord.rs    # ZMQ event/command sockets
│   └── semtech_udp/
│       ├── mod.rs          # UDP server, protocol handling
│       └── structs.rs      # Semtech UDP v2 protocol structs
├── lns/
│   ├── mod.rs              # LNS connection loop
│   ├── discovery.rs        # Router discovery (/router-info)
│   ├── websocket.rs        # WebSocket client
│   ├── messages.rs         # JSON message types (serde)
│   ├── router_config.rs    # Channel plan translation
│   ├── uplink.rs           # Uplink frame conversion
│   ├── downlink.rs         # Downlink frame conversion
│   ├── dutycycle.rs        # Duty cycle at the backend call: start ranges, admit, settle
│   └── session.rs          # Session tag, extended counter, backend reset detection
├── cups/
│   ├── mod.rs              # CUPS update loop, validation and commit of updates
│   └── client.rs           # HTTPS client and response parser
└── cmd/
    ├── mod.rs
    └── configfile.rs        # Config template generator
examples/
├── fake_concentratord.rs   # Fake Concentratord for functional testing
└── load_test.rs            # End-to-end load test (fake backend + fake LNS)
packaging/
├── debian/
│   ├── stationd.toml           # Default config installed by .deb
│   ├── stationd.service        # systemd unit
│   └── postinst                # Carries a rak-basicstation setup over on first install
├── docker/
│   ├── stationd.toml           # Config template for Docker image
│   └── docker-entrypoint.sh    # Entrypoint (env-var substitution)
└── vendor/rak/mipsel_24kc/     # RAK OpenWrt IPK packaging (package.sh, files/)
openwrt/
├── stationd/                   # OpenWrt package (binary + init + UCI config)
│   ├── Makefile
│   └── files/
│       ├── stationd.init           # procd init script
│       ├── stationd.sh             # UCI → TOML config generator
│       ├── stationd.config         # Default UCI config
│       └── stationd.uci-defaults   # Moves a rak-basicstation UCI config over
└── luci-app-stationd/          # LuCI web UI package
    ├── Makefile
    ├── htdocs/luci-static/resources/view/rak/stationd.js
    └── root/usr/share/luci/menu.d/luci-app-stationd.json
```

## OpenWrt Package

Two OpenWrt packages are provided in the `openwrt/` directory for integration into the OpenWrt build system:

| Package | Description |
|---|---|
| `stationd` | Binary, procd init script, UCI→TOML config generator shell library, and default UCI config |
| `luci-app-stationd` | LuCI web UI with tabbed forms for Backend, LNS, and CUPS settings |

To add these packages to an OpenWrt build:

```sh
# Add openwrt/ sub-directories as a local feed in feeds.conf, then:
./scripts/feeds update -a && ./scripts/feeds install stationd luci-app-stationd
make package/stationd/compile
make package/luci-app-stationd/compile
```

**Configuration on the device:**

UCI configuration is stored in `/etc/config/stationd`. On each service start or reload the init script calls `stationd.sh`, which:

1. Writes any certificate/key PEM content from UCI options to files under `/var/etc/stationd/`.
2. Generates a TOML config at `/var/etc/stationd/stationd.toml`.
3. Passes that TOML file to the binary via `-c`.

The LuCI app (`luci-app-stationd`) provides a web UI under **RAK → Basics Station** with tabs for Backend (concentratord slot, context caching), LNS (server URI, certificates), and CUPS settings.

## Security Considerations

- **Credential file permissions**: CUPS-provided credentials (private keys, tokens) are written with mode `0600`, in folders created with mode `0700`. Ensure the configuration and credentials directories are only readable by the service user.
- **Trust anchors**: a configured or CUPS-provided trust file is the only trust anchor for its connection; see [Authentication Modes](#authentication-modes).
- **Semtech UDP trust model**: The UDP backend accepts packets from any local sender. It is designed for co-located processes on the same host. Do not expose the UDP bind port to untrusted networks.
- **OpenWrt UCI input**: UCI values are escaped before TOML interpolation, but operators should avoid setting configuration via untrusted input sources.
- **TLS authentication**: Production deployments should use mutual TLS or token-based auth. Plain WebSocket (`ws://`) should only be used for development.
- **LNS discovery**: The `lns.server` field is used as the initial endpoint for router discovery (`/router-info`). The actual WebSocket connection target (MUXS URI) is returned by the discovery response. If `lns.discovery_endpoint` is set, it overrides the discovery URL.

## Topologies

### 1. ChirpStack BasicStation Gateway

The standard deployment for ChirpStack-based gateways. Concentratord handles the SX130x
radio hardware and exposes uplinks/commands over ZMQ. stationd subscribes to
uplinks, converts them to BasicStation JSON, and forwards them to the LNS over WebSocket.
Downlinks travel the reverse path.

![ChirpStack BasicStation Gateway](assets/topology-1-basicstation.svg)

### 2. Legacy-to-BasicStation Bridge

Converts a legacy Semtech UDP packet forwarder into a BasicStation-compatible gateway.
stationd acts as a UDP server on port 1700, receiving PUSH_DATA/PULL_DATA from
the existing packet forwarder and translating them to the BasicStation WebSocket protocol.
This allows migrating to a BasicStation-based LNS without replacing the gateway firmware.

![Legacy-to-BasicStation Bridge](assets/topology-2-legacy-bridge.svg)

### 3. Multiplexer (Multi-LNS Fan-Out)

Uses [ChirpStack Gateway Mesh Multiplexer](https://github.com/chirpstack/chirpstack-multiplexer)
to fan out uplinks from a single packet forwarder to multiple destinations. Each destination
can be a different LNS using the Semtech UDP protocol, while stationd serves as one
of the targets to reach a BasicStation-only LNS. This is useful for forwarding traffic to
multiple network servers simultaneously (e.g., a private ChirpStack instance and TTN).

![Multiplexer - Multi-LNS Fan-Out](assets/topology-3-multiplexer.svg)

### 4. Gateway Mesh

In a [ChirpStack Gateway Mesh](https://github.com/chirpstack/chirpstack-gateway-mesh)
deployment, remote gateways relay uplinks to a border gateway via LoRa concentrator-to-concentrator
communication. The border gateway runs Gateway Mesh between Concentratord and
stationd, which forwards the aggregated traffic to the LNS. Requires
`context_caching = true` so that the full `rx_info.context` blob (carrying mesh relay
metadata) is preserved through the uplink/downlink round-trip. Mesh-relayed downlinks
carry the region's EIRP, raised to the 12 dBm the border gateway accepts at least (see
[Downlink TX power](#downlink-tx-power)). stationd doesn't check their duty cycle: turn on
Concentratord's `ENFORCE_DC` on the border gateway (see
[EU868 duty cycle](#eu868-duty-cycle)).

![Gateway Mesh](assets/topology-4-gateway-mesh.svg)

## License

MIT. Two files carry code from other projects under their own notices:
`src/airtime.rs` (Semtech, 3-clause BSD) and `src/dutycycle.rs` (ChirpStack Concentratord,
MIT). Their texts are in `THIRD-PARTY-NOTICES`, which the `.deb`, `.ipk` and Docker image
install next to `LICENSE` in `/usr/share/doc/stationd/`.

## Related Projects

- [ChirpStack Concentratord](https://github.com/chirpstack/chirpstack-concentratord) - Hardware abstraction daemon for SX130x chips
- [ChirpStack MQTT Forwarder](https://github.com/chirpstack/chirpstack-mqtt-forwarder) - MQTT-based forwarder (architecture reference)
- [LoRa Basics Station](https://github.com/lorabasics/basicstation) - Original BasicStation implementation (protocol reference)
