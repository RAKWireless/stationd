#!/usr/bin/env bash

set -e

PACKAGE_NAME=$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[0].name')
PACKAGE_VERSION=$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[0].version')
PACKAGE_DESCRIPTION=$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[0].description')

PACKAGE_DIR=$(mktemp -d)

# Create directory structure
mkdir -p "${PACKAGE_DIR}/CONTROL"
mkdir -p "${PACKAGE_DIR}/usr/bin"
mkdir -p "${PACKAGE_DIR}/usr/share/${PACKAGE_NAME}"
mkdir -p "${PACKAGE_DIR}/etc/${PACKAGE_NAME}"
mkdir -p "${PACKAGE_DIR}/etc/init.d"

# Binary
cp ../../../../target/mipsel-unknown-linux-musl/release/stationd "${PACKAGE_DIR}/usr/bin/"

# Config
cp files/stationd.toml "${PACKAGE_DIR}/etc/${PACKAGE_NAME}/"

# Pristine copy of the default config. The postinst compares the live config against it,
# so it only migrates old settings into a config nobody has edited yet.
cp files/stationd.toml "${PACKAGE_DIR}/usr/share/${PACKAGE_NAME}/"

# Licence and the notices of the code the binary carries from other projects, which
# binary distributions must reproduce.
mkdir -p "${PACKAGE_DIR}/usr/share/doc/${PACKAGE_NAME}"
cp ../../../../LICENSE ../../../../THIRD-PARTY-NOTICES "${PACKAGE_DIR}/usr/share/doc/${PACKAGE_NAME}/"

# Init script
cp files/stationd.init "${PACKAGE_DIR}/etc/init.d/stationd"
chmod +x "${PACKAGE_DIR}/etc/init.d/stationd"

# Maintainer script
cp files/postinst "${PACKAGE_DIR}/CONTROL/postinst"
chmod +x "${PACKAGE_DIR}/CONTROL/postinst"

# Without this, every opkg upgrade would overwrite the operator's settings.
echo "/etc/${PACKAGE_NAME}/${PACKAGE_NAME}.toml" > "${PACKAGE_DIR}/CONTROL/conffiles"

# Control file
cat > "${PACKAGE_DIR}/CONTROL/control" << EOF
Package: ${PACKAGE_NAME}
Version: ${PACKAGE_VERSION}
Architecture: mipsel_24kc
Maintainer: RAK Wireless
Description: ${PACKAGE_DESCRIPTION}
EOF

# Build the .ipk. -c packs the outer archive as a gzipped tar: OpenWrt's opkg (ConnectOS's
# included) reads only that, and refuses opkg-build's default Debian-style ar archive as
# "Malformed package file". -o/-g record the files as root's: opkg installs them with the
# owner recorded in the package, so without them the binary and init script that run as
# root would belong to whatever uid built the package.
opkg-build -c -o 0 -g 0 "${PACKAGE_DIR}" .

# Cleanup
rm -rf "${PACKAGE_DIR}"
