#!/usr/bin/env bash
# Regenerates the test PKI in this directory. Needs only the openssl 3 command line tool.
#
# Every key written here is public test material: it is committed to the repository so
# that `cargo test` runs offline and gives the same results everywhere. Never use any of
# these files as real credentials.
#
# Usage: tests/fixtures/pki/gen.sh   (from anywhere; it writes next to itself)
set -euo pipefail

cd "$(dirname "$0")"

DAYS=36500
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

p256_key() { openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$1"; }

# `openssl pkey -outform DER` writes the traditional encoding (SEC1, PKCS#1), not PKCS#8.
pkcs8_der() { openssl pkcs8 -topk8 -nocrypt -in "$1" -outform DER -out "$2"; }

ca() { # name, common name
  p256_key "$1.key.pem"
  openssl req -new -x509 -key "$1.key.pem" -out "$1.pem" -days "$DAYS" -subj "/CN=$2" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" \
    -addext "subjectKeyIdentifier=hash"
}

leaf() { # name, key file, common name, signing ca, extension lines
  local name=$1 key=$2 cn=$3 issuer=$4 ext=$5
  openssl req -new -key "$key" -subj "/CN=$cn" -out "$TMP/$name.csr"
  printf '%b\n' "basicConstraints=critical,CA:FALSE" "subjectKeyIdentifier=hash" \
    "authorityKeyIdentifier=keyid" "$ext" > "$TMP/$name.ext"
  openssl x509 -req -in "$TMP/$name.csr" -CA "$issuer.pem" -CAkey "$issuer.key.pem" \
    -CAcreateserial -CAserial "$TMP/$issuer.srl" -days "$DAYS" -extfile "$TMP/$name.ext" \
    -out "$name.pem"
  openssl x509 -in "$name.pem" -outform DER -out "$name.der"
}

# Certificate authorities.
ca ca "stationd test CA"
ca ca-other "stationd test CA (other)"
openssl x509 -in ca.pem -outform DER -out ca.der
openssl x509 -in ca-other.pem -outform DER -out "$TMP/ca-other.der"
cat ca.pem ca-other.pem > ca-bundle.pem
cat ca.der "$TMP/ca-other.der" > ca-bundle.der

# Servers: the same names, signed by each CA.
SERVER_EXT='keyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1'
p256_key server.key.pem
leaf server server.key.pem localhost ca "$SERVER_EXT"
p256_key server-other.key.pem
leaf server-other server-other.key.pem localhost ca-other "$SERVER_EXT"
rm -f server-other.der

# P-256 client, its key in every encoding.
CLIENT_EXT='keyUsage=critical,digitalSignature\nextendedKeyUsage=clientAuth'
p256_key "$TMP/client.key"
openssl pkey -in "$TMP/client.key" -out client.key.pkcs8.pem
pkcs8_der "$TMP/client.key" client.key.pkcs8.der
openssl ec -in "$TMP/client.key" -out client.key.sec1.pem 2>/dev/null
openssl ec -in "$TMP/client.key" -outform DER -out client.key.sec1.der 2>/dev/null
cp client.key.pkcs8.der client.key.pkcs8.trailing.der
printf '\000' >> client.key.pkcs8.trailing.der
leaf client client.key.pkcs8.pem stationd-test-client ca "$CLIENT_EXT"

# RSA client (PKCS#1 only exists for RSA keys).
openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$TMP/client-rsa.key"
openssl pkey -in "$TMP/client-rsa.key" -out client-rsa.key.pkcs8.pem
pkcs8_der "$TMP/client-rsa.key" client-rsa.key.pkcs8.der
openssl rsa -in "$TMP/client-rsa.key" -traditional -out client-rsa.key.pkcs1.pem 2>/dev/null
openssl rsa -in "$TMP/client-rsa.key" -traditional -outform DER -out client-rsa.key.pkcs1.der 2>/dev/null
leaf client-rsa client-rsa.key.pkcs8.pem stationd-test-client-rsa ca "$CLIENT_EXT"

# A second P-256 client, signed by the other CA.
p256_key "$TMP/client-other.key"
openssl pkey -in "$TMP/client-other.key" -out client-other.key.pkcs8.pem
pkcs8_der "$TMP/client-other.key" client-other.key.pkcs8.der
leaf client-other client-other.key.pkcs8.pem stationd-test-client-2 ca-other "$CLIENT_EXT"

# A raw API token, as used in token mode.
printf 'stationd-test-token-0123456789abcdef\n' > token.txt

echo "Test PKI written to $(pwd)"
