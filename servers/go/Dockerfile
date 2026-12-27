FROM golang:1.25-alpine AS build
WORKDIR /src
COPY go.mod go.sum ./
RUN --mount=type=cache,target=/go/pkg/mod go mod download
COPY *.go ./
COPY internal ./internal
RUN --mount=type=cache,target=/root/.cache/go-build --mount=type=cache,target=/go/pkg/mod \
    CGO_ENABLED=0 go build -trimpath -ldflags="-s -w" -o /slopensearch .

FROM alpine:3.22
RUN apk add --no-cache ca-certificates \
    && mkdir -p /data && chown nobody:nobody /data
COPY --from=build /slopensearch /usr/local/bin/slopensearch
ENV HOST=0.0.0.0 PORT=9200 SLOP_DATA_DIR=/data
EXPOSE 9200 9300
HEALTHCHECK --interval=15s --timeout=3s --start-period=5s --retries=3 \
    CMD wget -q -O /dev/null http://127.0.0.1:${PORT:-9200}/_cluster/health || exit 1
USER nobody
ENTRYPOINT ["slopensearch"]
