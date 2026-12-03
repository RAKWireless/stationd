# Examples

Test utilities for exercising stationd without real gateway hardware:

- `fake_concentratord`: the Concentratord ZMQ API, with realistic counters, restarts and configurable acknowledgements.
- `load_test`: a fake backend and a fake LNS at once, for throughput, latency and downlink accounting.
- `fake_cups`: a CUPS server that delivers URIs, credentials and updates.

They share their simulators with the integration tests: each one is an engine under `tests/common/`, included here with `#[path]`. Their own tests run with `cargo test --examples`.

## Fake Concentratord

`fake_concentratord.rs` mimics the Concentratord ZMQ API: it answers commands and publishes uplinks and gateway stats.

**1.** Edit `examples/fake_concentratord.toml`. Every key is documented in the file, and every key but `gateway_id` and the `[api]` binds is optional:

```toml
gateway_id = "0016c001f156d7e5"
stats_interval = 30
restart_after = 0
restart_start_count_us = 0
restart_down_ms = 1000
restart_on_configuration = false

[api]
  event_bind = "ipc:///tmp/test_concentratord_event"
  command_bind = "ipc:///tmp/test_concentratord_command"

[uplink]
  frequency = 868100000
  spreading_factor = 7
  bandwidth = 125000
  interval = 10
  start_count_us = 0
  gps_time = false

[downlink]
  ack_statuses = ["OK"]
  response_delay_ms = 0

[stats]
  # location = [52.0, 4.3, 10.0]
```

| Key | Default | What it does |
|---|---|---|
| `gateway_id` | — | Returned to `GetGatewayId` |
| `stats_interval` | `30` | Seconds between gateway stats |
| `restart_after` | `0` | Seconds after start to simulate a restart; `0` never does. `SIGUSR1` also restarts |
| `restart_start_count_us` | `0` | `count_us` right after a restart |
| `restart_down_ms` | `1000` | How long the sockets stay closed during a restart |
| `restart_on_configuration` | `false` | Restart after answering every `SetGatewayConfiguration`, as the real Concentratord does to apply it |
| `api.event_bind`, `api.command_bind` | — | ZMQ endpoints (`ipc://…` or `tcp://…`) |
| `uplink.frequency`, `spreading_factor`, `bandwidth` | 868.1 MHz, SF7, 125 kHz | The test uplink's radio parameters |
| `uplink.interval` | `10` | Seconds between test uplinks |
| `uplink.start_count_us` | `0` | `count_us` at start. `0xFC180000` wraps 65.536 s after start |
| `uplink.gps_time` | `false` | Stamp uplinks with `time_since_gps_epoch` from the system clock |
| `downlink.ack_statuses` | `["OK"]` | Status of each `SendDownlinkFrame` item, in order; the last one repeats. After the first `OK` the rest are `IGNORED` |
| `downlink.response_delay_ms` | `0` | Delay before each `SendDownlinkFrame` reply |
| `stats.location` | unset | `[latitude, longitude, altitude]` sent with source GPS in every gateway stats message, as Concentratord does with a GPS fix or static coordinates |

**2.** Update `stationd.toml` to match the ZMQ URLs:

```toml
[backend.concentratord]
  event_url = "ipc:///tmp/test_concentratord_event"
  command_url = "ipc:///tmp/test_concentratord_command"
```

**3.** Start the fake concentratord (with optional `-c` for a custom config path):

```sh
cargo run --example fake_concentratord
cargo run --example fake_concentratord -- -c /path/to/config.toml
```

**4.** In another terminal, start the service:

```sh
cargo run -- -c /path/to/stationd.toml
```

The fake concentratord:

- Sets each uplink's `count_us` (context bytes 0–3, big-endian) from a monotonic clock: `start_count_us` plus the microseconds since start, modulo 2^32. It advances and wraps like a real concentrator's counter.
- Answers `GetGatewayId`, `SetGatewayConfiguration` and `SendDownlinkFrame`. It handles commands one at a time, as Concentratord does, so a slow reply holds up the commands behind it.
- Simulates a restart after `restart_after` seconds or on `SIGUSR1` (`kill -USR1 <pid>`): it closes and rebinds both sockets, resets `count_us` to `restart_start_count_us`, and forgets the configuration stationd pushed. A restart on configuration keeps the configuration it applies.
- Logs every command:
  - `SendDownlinkFrame downlink_id=<id> seen=<n> items=<k> statuses=[TOO_LATE,OK] delay_ms=<d>`: `seen` counts how often that `downlink_id` arrived, so resends show up;
  - `SetGatewayConfiguration channels=<n>`, then one `ch<i> board=… freq=… LORA bw=… sf=[…]` or `FSK bw=… bitrate=…` line per channel;
  - `uplink #<n> count_us=0x… freq=… gps=on|off`;
  - `RESTART #<n> (timer|signal|test|configuration): sockets rebound, count_us reset to 0x…, gateway configuration forgotten|applied`.

## Load Test

`load_test.rs` exercises stationd end-to-end by simulating both sides simultaneously: a fake backend (Concentratord ZMQ or Semtech UDP) injecting uplinks, and a fake LNS (WebSocket server) receiving them and optionally sending downlinks back. It measures throughput, latency (p50/p95/p99) and message loss, and reconciles every `dntxed` against what the fake backend acknowledged.

```text
[Load Tester]                    [stationd]                  [Load Tester]
 Fake Backend  ──uplinks──►  Backend ──► LNS client  ──►   Fake LNS Server
 (ZMQ or UDP)  ◄──downlinks──         ◄── WebSocket ◄──   (WebSocket server)
```

### Quick start (Concentratord backend)

```sh
# Terminal 1: generate config and start load tester
cargo run --example load_test -- --generate-config > /tmp/lt.toml
cargo run --example load_test -- --rate 10 --duration 30

# Terminal 2: start stationd with the generated config
cargo run -- -c /tmp/lt.toml
```

### Quick start (Semtech UDP backend)

```sh
cargo run --example load_test -- --backend semtech_udp --generate-config > /tmp/lt_udp.toml
cargo run --example load_test -- --backend semtech_udp --rate 50 --duration 30 &
cargo run -- -c /tmp/lt_udp.toml
```

### CLI flags

| Flag | Default | Description |
|------|---------|-------------|
| `--rate` | `10` | Uplinks per second |
| `--duration` | `60` | Test duration in seconds |
| `--backend` | `concentratord` | `concentratord`, `semtech_udp`, or `none` (fake LNS only, for use with `fake_concentratord` or a real backend) |
| `--lns-bind` | `0.0.0.0:8887` | Fake LNS WebSocket listen address |
| `--gateway-id` | `0016c001f156d7e5` | 16-char hex gateway EUI |
| `--downlink-ratio` | `0.1` | Fraction of uplinks triggering a downlink |
| `--zmq-event-bind` | `ipc:///tmp/lt_event` | ZMQ event socket bind |
| `--zmq-command-bind` | `ipc:///tmp/lt_command` | ZMQ command socket bind |
| `--udp-target` | `127.0.0.1:1700` | Semtech UDP target address |
| `--generate-config` | _(flag)_ | Print a matching stationd TOML config and exit |
| `--start-count-us` | `0` | Start of the time-based counter, `count_us` or `tmst` (decimal or `0x` hex) |
| `--restart-after` | `0` (off) | Restart the fake backend once, this many seconds into the test. ZMQ rebinds and resets the counter; UDP opens a new socket (so a new source port) and resets the counter |
| `--lns-tls-cert`, `--lns-tls-key` | — | Serve `wss://` with this PEM certificate and key |
| `--lns-client-ca` | — | Require a client certificate verified against this PEM CA |
| `--ack-pattern` | `OK` | Per-downlink acknowledgements, round robin. `;` separates downlinks and `,` separates items, e.g. `OK;TOO_LATE,OK;TOO_LATE,TOO_LATE`. ZMQ maps each to an item status (after the first `OK` the rest are `IGNORED`). UDP maps each to one attempt's `TX_ACK`: `OK` gives `error: NONE`, any other name that `error` string |
| `--tx-ack-warn` | — | UDP: a successful `TX_ACK` carries `warn` with this string instead of `error: NONE` |
| `--tx-ack-delay-ms` | `0` | UDP: delay before each `TX_ACK` |
| `--tx-ack-drop-ratio` | `0` | UDP: share of `TX_ACK`s never sent, within `0..=1` (other values are refused). `0` and `1` are exact |
| `--tx-ack-duplicate-after-ms` | — | UDP: send each `TX_ACK` again after this delay |
| `--response-delay-ms` | `0` | ZMQ: delay before each `SendDownlinkFrame` reply |

Without any of the new flags, `load_test` behaves as before, except that the counters follow a monotonic clock instead of `seq * 1000`, each downlink frame carries its `diid`, and the report has the extra downlink lines below.

### Config generation

The `--generate-config` flag prints a complete stationd TOML config to stdout (no test is run). The config uses the same endpoint addresses, backend type, and gateway ID as the current CLI flags, so you can pipe it directly to a file:

```sh
# Generate with custom settings
cargo run --example load_test -- \
    --backend semtech_udp --udp-target 127.0.0.1:1700 --lns-bind 0.0.0.0:9999 \
    --generate-config > /tmp/lt.toml
```

The generated config sets `logging.level = "warn"` to reduce noise, `lns.reconnect_interval = "1s"` for fast reconnect, and disables CUPS. With `--lns-tls-cert` it uses `wss://` and `ca_cert = "tests/fixtures/pki/ca.pem"`; with `--lns-client-ca` it also sets `tls_cert` and `tls_key` to the test client's certificate and key. Those paths are relative to the repository root, where `cargo run` starts.

### Report

The report ends with the downlink accounting:

```text
--- Downlinks ---
  dnmsg sent:                     N
  Received by fake backend:       R
  Acked OK by fake backend:       M
  dntxed received:                K
  dntxed without an OK ack:       X      diids: [...]
  OK acks without dntxed:         Y      diids: [...]
```

Each downlink frame carries its `diid` (FCnt and FRMPayload), so the fake backend can match every frame it receives to its `dnmsg`, whatever downlink ID or UDP token stationd gives it. "Acked OK" counts a downlink once: for ZMQ, an item acknowledged `OK`; for UDP, a `TX_ACK` without an error that was actually sent (not dropped).

## Fake CUPS

`fake_cups.rs` serves `POST /update-info` over HTTPS (or plain HTTP with `--plain`) and answers with the binary response a LoRa Basics Station expects. Every element is optional; with none, the answer is the 14-byte "nothing to do" response.

```sh
cargo run --example fake_cups -- --bind 127.0.0.1:8443 \
    --tls-cert tests/fixtures/pki/server.pem --tls-key tests/fixtures/pki/server.key.pem \
    --client-ca tests/fixtures/pki/ca.pem \
    --tc-uri wss://127.0.0.1:8887 \
    --tc-trust tests/fixtures/pki/ca.der --tc-cert tests/fixtures/pki/client.der \
    --tc-key tests/fixtures/pki/client.key.pkcs8.der
```

| Flag | Description |
|---|---|
| `--bind` | Listen address (default `127.0.0.1:8443`) |
| `--tls-cert`, `--tls-key` | Server certificate and key (PEM) |
| `--client-ca` | Require a client certificate verified against this CA |
| `--plain` | Serve plain HTTP instead |
| `--cups-uri`, `--tc-uri` | New CUPS and TC (LNS) URIs to deliver |
| `--cups-trust` with `--cups-cert` and `--cups-key`, or `--cups-trust` with `--cups-token` | The CUPS credential set |
| `--tc-trust` with `--tc-cert` and `--tc-key`, or `--tc-trust` with `--tc-token` | The TC credential set |
| `--update`, `--sig`, `--sig-key-crc` | An update payload, its signature and the signing key's CRC |
| `--deliver` | `when-different` (default): send a URI or credential set only while the station reports a different one, as a real CUPS server does. `always`: send everything every time |

Certificate and key files may be PEM or DER. A credential set is assembled as a station stores it: trust, then the client certificate (or 4 zero bytes in token mode), then the key. A token file holding a bare token becomes an `Authorization: Bearer <token>` header line; one already holding a header line is kept as it is. At start the tool prints each set's size and CRC, and each request is logged with its router, the client certificate presented (`client_cert=`, the first 16 hex digits of its SHA-256, or `none`), URIs, CRCs and key CRCs, what was delivered, and the raw request body.

## Test PKI

`tests/fixtures/pki/` holds a test CA, a second unrelated CA, server certificates for `localhost` and `127.0.0.1`, and client certificates with their keys in every encoding (PKCS#8, SEC1, PKCS#1; PEM and DER), plus a raw token. Its `README.md` lists every file; `gen.sh` regenerates them with the `openssl` command line tool. **They are public test material: never use them as real credentials.**

## Simulation recipes

Each recipe runs in three terminals from the repository root. Generate the forwarder's config with `load_test --generate-config` (same flags as the run), then adjust the endpoints as noted.

**Counter wrap.** Set `start_count_us = 0xFC180000` and `interval = 5` in a copy of `fake_concentratord.toml`, and run for 90 s. The `uplink` lines show `count_us` passing `0xFFFF…` to a small value after 65.5 s.

```sh
cargo run --example fake_concentratord -- -c wrap.toml          # terminal 1
cargo run -- -c lt.toml                                          # terminal 2: event/command URLs of wrap.toml
cargo run --example load_test -- --backend none --duration 90    # terminal 3
```

**Restart.** As above with `restart_after = 30`, and `kill -USR1 <pid>` at about 60 s. Two `RESTART` lines appear, `(timer)` then `(signal)`.

**Acknowledgements, slow replies, channel plan.** As above with `[downlink] ack_statuses = ["TOO_LATE","TOO_LATE"]` (or `["TOO_LATE","OK"]`, or `response_delay_ms = 150`), and `load_test --backend none --downlink-ratio 1`. The `SendDownlinkFrame` lines show the statuses and `seen` counts; the `SetGatewayConfiguration` lines show the plan the fake LNS sent.

**TLS and mTLS.**

```sh
cargo run --example load_test -- --lns-tls-cert tests/fixtures/pki/server.pem \
    --lns-tls-key tests/fixtures/pki/server.key.pem \
    [--lns-client-ca tests/fixtures/pki/ca.pem] --generate-config > lt.toml
cargo run --example load_test -- --lns-tls-cert tests/fixtures/pki/server.pem \
    --lns-tls-key tests/fixtures/pki/server.key.pem [--lns-client-ca tests/fixtures/pki/ca.pem]
cargo run -- -c lt.toml
```

Remove `tls_cert` and `tls_key` from `lt.toml` to see a client without a certificate refused. Each `[LNS] connection` line shows the client certificate presented (`client_cert=`, the first 16 hex digits of its SHA-256, or `none`).

**Acknowledgement patterns and the report.** `load_test --backend concentratord --downlink-ratio 1 --ack-pattern "OK;TOO_LATE,TOO_LATE"`, or `--backend semtech_udp` with any of the `--tx-ack-*` flags, or `--backend concentratord --response-delay-ms 150` for replies that arrive after stationd has given up.

**CUPS.** Run `fake_cups` as in its section above, `load_test` with the TLS flags as the LNS, and stationd with `[cups]` enabled: `server = "https://127.0.0.1:8443"`, `ca_cert`, `tls_cert` and `tls_key` from the test PKI, A TC URI delivered by CUPS replaces `lns.server` once it is committed.
