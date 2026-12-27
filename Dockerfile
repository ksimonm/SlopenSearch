# Multi-stage Dockerfile for SlopenSearch (default: Go, ~26 MB image).
#
# Build Go (default):
#   docker build -t slopensearch .
#
# Build Rust:
#   docker build --target rust -t slopensearch:rust .

FROM golang:1.25-alpine AS go-build
WORKDIR /src
COPY servers/go/go.mod servers/go/go.sum ./
RUN --mount=type=cache,target=/go/pkg/mod go mod download
COPY servers/go/*.go ./
COPY servers/go/internal ./internal
RUN --mount=type=cache,target=/root/.cache/go-build --mount=type=cache,target=/go/pkg/mod \
    CGO_ENABLED=0 go build -trimpath -ldflags="-s -w" -o /slopensearch .

FROM rust:1-bookworm AS rust-build
WORKDIR /src
COPY servers/rust/Cargo.toml servers/rust/Cargo.lock ./
COPY servers/rust/src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/slopensearch /slopensearch

FROM debian:bookworm-slim AS rust
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /data && chown nobody:nogroup /data
COPY --from=rust-build /slopensearch /usr/local/bin/slopensearch
ENV HOST=0.0.0.0 PORT=9200 SLOP_DATA_DIR=/data
EXPOSE 9200 9300
HEALTHCHECK --interval=15s --timeout=3s --start-period=5s --retries=3 \
    CMD bash -c 'exec 3<>/dev/tcp/127.0.0.1/${PORT:-9200} && printf "GET /_cluster/health HTTP/1.0\r\nHost: localhost\r\n\r\n" >&3 && head -n1 <&3 | grep -q 200'
USER nobody
ENTRYPOINT ["slopensearch"]

FROM alpine:3.22 AS go
RUN apk add --no-cache ca-certificates \
    && mkdir -p /data && chown nobody:nobody /data
COPY --from=go-build /slopensearch /usr/local/bin/slopensearch
ENV HOST=0.0.0.0 PORT=9200 SLOP_DATA_DIR=/data
EXPOSE 9200 9300
HEALTHCHECK --interval=15s --timeout=3s --start-period=5s --retries=3 \
    CMD wget -q -O /dev/null http://127.0.0.1:${PORT:-9200}/_cluster/health || exit 1
USER nobody
ENTRYPOINT ["slopensearch"]
