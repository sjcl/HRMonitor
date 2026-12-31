# One image for every backend role. The role is picked by the command:
#
#   hrmonitor all | api | ws | ingest | history-writer | migrate
#
# Every workspace member is a real crate here, so there are no stub sources to
# fake the workspace graph, and one `cargo build` produces the only binary.
FROM rust:1.101.0-slim AS builder

WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY common/Cargo.toml common/Cargo.toml
COPY common/src common/src
COPY api-backend/Cargo.toml api-backend/Cargo.toml
COPY api-backend/src api-backend/src
COPY ws-gateway/Cargo.toml ws-gateway/Cargo.toml
COPY ws-gateway/src ws-gateway/src
COPY pulsoid-ingest/Cargo.toml pulsoid-ingest/Cargo.toml
COPY pulsoid-ingest/src pulsoid-ingest/src
COPY history-writer/Cargo.toml history-writer/Cargo.toml
COPY history-writer/src history-writer/src
COPY migration/Cargo.toml migration/Cargo.toml
COPY migration/src migration/src
# Embedded at compile time by `sqlx::migrate!`.
COPY migration/migrations migration/migrations
COPY hrmonitor/Cargo.toml hrmonitor/Cargo.toml
COPY hrmonitor/src hrmonitor/src

RUN cargo build --release --locked -p hrmonitor

FROM debian:trixie-slim

# ca-certificates: outbound TLS (Discord, Pulsoid OAuth and WebSocket).
# curl: the Compose healthcheck.
RUN apt-get update \
 && apt-get install -y ca-certificates curl \
 && rm -rf /var/lib/apt/lists/* \
 && groupadd --system --gid 10001 app \
 && useradd --system --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin app

COPY --from=builder /app/target/release/hrmonitor /usr/local/bin/hrmonitor

USER app:app

# 3001: HTTP API (api / all). 3002: WebSocket (ws / all).
EXPOSE 3001 3002
# Internal admin listener (/metrics, /healthz). Never published.
EXPOSE 9090

CMD ["hrmonitor", "all"]
