# Build stage
FROM rust:1.89-bookworm AS builder

RUN apt-get update && apt-get install -y \
    protobuf-compiler \
    libprotobuf-dev \
    libzmq3-dev \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build
COPY . .

ENV PROTOC_INCLUDE=/usr/include
RUN cargo build --release

# Runtime stage
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y \
    libzmq5 \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

RUN mkdir -p /etc/stationd /var/lib/stationd/credentials

COPY --from=builder /build/target/release/stationd /usr/bin/stationd
COPY packaging/docker/stationd.toml /etc/stationd/stationd.toml
COPY packaging/docker/docker-entrypoint.sh /usr/bin/docker-entrypoint.sh
# The binary carries code under notices that binary distributions must reproduce.
COPY LICENSE THIRD-PARTY-NOTICES /usr/share/doc/stationd/

EXPOSE 1700/udp

ENTRYPOINT ["docker-entrypoint.sh"]
CMD ["stationd", "-c", "/etc/stationd/stationd.toml"]
