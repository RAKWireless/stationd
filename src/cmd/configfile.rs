use anyhow::Result;
use handlebars::Handlebars;

use crate::config::Configuration;

/// The example configuration, with the values of `config` filled in.
pub fn render(config: &Configuration) -> Result<String> {
    let template = r#"
# Logging settings.
[logging]

  # Log level.
  #
  # Valid options are:
  #   * TRACE
  #   * DEBUG
  #   * INFO
  #   * WARN
  #   * ERROR
  #   * OFF
  level="{{ logging.level }}"

  # Log to syslog.
  #
  # If set to true, log messages are being written to syslog instead of stdout.
  log_to_syslog={{ logging.log_to_syslog }}


# Backend configuration.
[backend]

  # Backend to use.
  #
  # Valid options are:
  #   * concentratord  - ChirpStack Concentratord (ZMQ IPC)
  #   * semtech_udp    - Semtech UDP Packet Forwarder
  enabled="{{ backend.enabled }}"

  # Gateway ID (optional).
  #
  # For concentratord: if empty, retrieved via GetGatewayId ZMQ command.
  # For semtech_udp: if empty, auto-discovered from first PULL_DATA packet.
  gateway_id="{{ backend.gateway_id }}"

  # Uplink CRC filters.
  [backend.filters]

    # Forward CRC ok.
    forward_crc_ok={{ backend.filters.forward_crc_ok }}

    # Forward CRC invalid.
    forward_crc_invalid={{ backend.filters.forward_crc_invalid }}

    # Forward CRC missing.
    forward_crc_missing={{ backend.filters.forward_crc_missing }}

  # ChirpStack Concentratord backend configuration.
  [backend.concentratord]

    # Event API URL.
    event_url="{{ backend.concentratord.event_url }}"

    # Command API URL.
    command_url="{{ backend.concentratord.command_url }}"

    # Cache full rx_info.context on uplink and restore it verbatim on the
    # matching downlink. 
    # Enable this when using chirpstack-gateway-mesh as backend.
    context_caching={{ backend.concentratord.context_caching }}

    # Restart hold.
    #
    # Concentratord restarts to apply each channel plan and answers no command
    # until it is back, about 3 s later. Until stationd sees it back, or for
    # this long, it sends Concentratord nothing: a downlink is not sent and
    # another plan waits. The hold also applies from start. Behind
    # chirpstack-gateway-mesh the restart can't be seen, so the full hold
    # applies; a command sent there during the restart can leave the mesh
    # passing no command until it is restarted. 0s turns the hold off.
    restart_hold="{{ backend.concentratord.restart_hold }}"

  # Semtech UDP Packet Forwarder backend configuration.
  [backend.semtech_udp]

    # UDP bind address.
    #
    # The address on which the backend will listen for packets from the
    # Semtech UDP Packet Forwarder.
    bind="{{ backend.semtech_udp.bind }}"

    # Time fallback.
    #
    # Use system time as fallback when no time field is present in rxpk.
    time_fallback_enabled={{ backend.semtech_udp.time_fallback_enabled }}


# LNS (LoRa Network Server) protocol configuration.
[lns]

  # LNS server URI.
  #
  # Used as the initial endpoint for router discovery (/router-info).
  # The actual WebSocket connection target (MUXS URI) is returned by the
  # discovery response. Example: wss://lns.example.com:8887
  #
  # With CUPS enabled, a TC URI delivered by CUPS replaces it once committed.
  server="{{ lns.server }}"

  # Discovery endpoint (optional).
  #
  # If set, overrides 'server' as the discovery URL. The gateway queries
  # this endpoint for /router-info to obtain the MUXS WebSocket URI.
  # Example: https://lns.example.com:8887
  discovery_endpoint="{{ lns.discovery_endpoint }}"

  # Reconnection interval after disconnect.
  reconnect_interval="{{ lns.reconnect_interval }}"

  # CA certificate file (optional), PEM or DER.
  #
  # When set, it is the only trust anchor: the server's certificate must
  # chain to one of its certificates. Without it, the system's root
  # certificates are used.
  ca_cert="{{ lns.ca_cert }}"

  # TLS client certificate file (optional), PEM or DER.
  #
  # For mutual TLS authentication.
  tls_cert="{{ lns.tls_cert }}"

  # TLS client key file (optional), PEM or DER: PKCS#8, SEC1 or PKCS#1.
  #
  # For mutual TLS authentication. Without tls_cert, it holds a token
  # instead, sent as "Authorization: Bearer <token>".
  tls_key="{{ lns.tls_key }}"


# CUPS (Configuration and Update Server) protocol configuration.
[cups]

  # Enable CUPS.
  enabled={{ cups.enabled }}

  # CUPS server URI.
  #
  # Example: https://cups.example.com:443
  server="{{ cups.server }}"

  # Update check interval when last check succeeded.
  oksync_interval="{{ cups.oksync_interval }}"

  # Update check interval when last check failed.
  resync_interval="{{ cups.resync_interval }}"

  # CA certificate file (optional), PEM or DER.
  #
  # When set, it is the only trust anchor. Without it, the root
  # certificates built into stationd are used.
  ca_cert="{{ cups.ca_cert }}"

  # TLS client certificate file (optional), PEM or DER.
  tls_cert="{{ cups.tls_cert }}"

  # TLS client key file (optional), PEM or DER. Without tls_cert, a token
  # sent as "Authorization: Bearer <token>".
  tls_key="{{ cups.tls_key }}"

  # Directory for the credentials and URIs CUPS provides.
  #
  # They are kept as numbered generations, with the previous one as a
  # backup. Once committed, they replace the files above, the [lns] files
  # and lns.server. Write a generation's number into tc.current or
  # cups.current to restore it; delete the file to use this config again.
  credentials_dir="{{ cups.credentials_dir }}"

  # Signature key files. Their CRCs are reported to CUPS; firmware
  # updates are not applied.
  sig_keys=[
    {{#each cups.sig_keys}}
    "{{this}}",
    {{/each}}
  ]


# Gateway metadata configuration.
[metadata]

  # Static key / value metadata.
  [metadata.static]

    # Example:
    # serial_number="1234"
    {{#each metadata.static}}
    {{ @key }}="{{ this }}"
    {{/each}}

  # Split delimiter for command output key=value parsing.
  split_delimiter="{{metadata.split_delimiter}}"

  # Commands returning metadata.
  [metadata.commands]

    # Example:
    # datetime=["date", "-R"]
    {{#each metadata.commands}}
    {{ @key }}=[
      {{#each this}}
      "{{ this }}",
      {{/each}}
    ]
    {{/each}}
"#;

    let mut reg = Handlebars::new();
    reg.register_escape_fn(|s| s.to_string().replace('"', r#"\""#));
    Ok(reg.render_template(template, config)?)
}

pub fn run(config: &Configuration) {
    println!("{}", render(config).expect("Render configfile error"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configfile_template_renders() {
        let mut config = Configuration::default();
        config.lns.ca_cert = "/etc/stationd/lns/ca.der".into();
        config.lns.tls_cert = "/etc/stationd/lns/client.pem".into();
        config.lns.tls_key = "/etc/stationd/lns/client.key".into();
        config.cups.ca_cert = "/etc/stationd/cups/ca.pem".into();
        config.cups.tls_cert = "/etc/stationd/cups/client.der".into();
        config.cups.tls_key = "/etc/stationd/cups/token".into();
        config.cups.sig_keys = vec!["/etc/stationd/sig-0.key".into()];

        let parsed: Configuration = toml::from_str(&render(&config).unwrap()).unwrap();
        assert_eq!(parsed.lns.ca_cert, config.lns.ca_cert);
        assert_eq!(parsed.lns.tls_cert, config.lns.tls_cert);
        assert_eq!(parsed.lns.tls_key, config.lns.tls_key);
        assert_eq!(parsed.cups.ca_cert, config.cups.ca_cert);
        assert_eq!(parsed.cups.tls_cert, config.cups.tls_cert);
        assert_eq!(parsed.cups.tls_key, config.cups.tls_key);
        assert_eq!(parsed.cups.credentials_dir, config.cups.credentials_dir);
        assert_eq!(parsed.cups.sig_keys, config.cups.sig_keys);
    }
}
