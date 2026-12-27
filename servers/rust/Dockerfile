FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/slopensearch /slopensearch

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /data && chown nobody:nogroup /data
COPY --from=build /slopensearch /usr/local/bin/slopensearch
ENV HOST=0.0.0.0 PORT=9200 SLOP_DATA_DIR=/data
EXPOSE 9200 9300
HEALTHCHECK --interval=15s --timeout=3s --start-period=5s --retries=3 \
    CMD bash -c 'exec 3<>/dev/tcp/127.0.0.1/${PORT:-9200} && printf "GET /_cluster/health HTTP/1.0\r\nHost: localhost\r\n\r\n" >&3 && head -n1 <&3 | grep -q 200'
USER nobody
ENTRYPOINT ["slopensearch"]
