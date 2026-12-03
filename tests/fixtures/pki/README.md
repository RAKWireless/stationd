# Test PKI

**Every key in this directory is public test material.** The files were generated for
this repository's tests and tools and are committed so that `cargo test` runs offline and
gives the same result on every machine. Never use any of them as real credentials. If a
secret scanner flags one of these files, that is why: it is not a leaked secret.

Regenerate everything with the `openssl` 3 command line tool:

```sh
tests/fixtures/pki/gen.sh
```

Certificates are valid for 100 years. Regenerating replaces every key, so anything that
embeds a fixture's CRC or contents must be regenerated with it.

| File | What |
|---|---|
| `ca.pem`, `ca.der`, `ca.key.pem` | P-256 CA "stationd test CA" |
| `ca-other.pem`, `ca-other.key.pem` | an unrelated second CA |
| `ca-bundle.pem`, `ca-bundle.der` | both CAs: two PEM blocks, and two concatenated DER certificates |
| `server.pem`, `server.der`, `server.key.pem` | P-256 server, CN `localhost`, SAN `DNS:localhost, IP:127.0.0.1`, signed by `ca` |
| `server-other.pem`, `server-other.key.pem` | the same names, signed by `ca-other` |
| `client.pem`, `client.der` | P-256 client, CN `stationd-test-client`, signed by `ca` |
| `client.key.pkcs8.pem`, `client.key.pkcs8.der` | its key as PKCS#8. The DER is 138 bytes and starts `30 81 87`: its length uses the two-byte `0x81` form |
| `client.key.sec1.pem`, `client.key.sec1.der` | the same key as SEC1 |
| `client.key.pkcs8.trailing.der` | `client.key.pkcs8.der` followed by one `0x00` byte |
| `client-rsa.pem`, `client-rsa.der` | RSA-2048 client, CN `stationd-test-client-rsa`, signed by `ca` |
| `client-rsa.key.pkcs1.pem`, `client-rsa.key.pkcs1.der`, `client-rsa.key.pkcs8.pem`, `client-rsa.key.pkcs8.der` | its key as PKCS#1 and as PKCS#8 (PKCS#1 only exists for RSA) |
| `client-other.pem`, `client-other.der`, `client-other.key.pkcs8.pem`, `client-other.key.pkcs8.der` | a second P-256 client, CN `stationd-test-client-2`, signed by `ca-other` |
| `token.txt` | a raw API token, as used in token mode |

Tests find these files through `tests/common/pki.rs`, relative to `CARGO_MANIFEST_DIR`.
The example tools take them as paths relative to the repository root.
