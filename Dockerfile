# Single-container deployment (Render): Rust `locationd` backend + prebuilt TypeScript frontend.

# Stage 1: build the TypeScript/React frontend (Node is used ONLY at build time).
FROM node:22-slim AS ui-builder
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci
COPY tsconfig.json vite.config.ts index.html ./
COPY ui ./ui
# Web3Forms key for the feedback form. Public by design: it can only email its owner. Empty hides
# the button.
ARG VITE_WEB3FORMS_KEY=4bf3f6be-b944-4dd4-8bce-0e079da15f82
RUN npm run build

# Stage 2: build the Rust backend.
FROM rust:1-slim-bookworm AS rust-builder
WORKDIR /app
RUN apt-get update && apt-get install -y --no-install-recommends build-essential pkg-config \
    && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --bin locationd --bin osm_ingest

# Optional local cache of the extract: empty here (so it is downloaded, e.g. on Render);
# scripts/docker-build.sh overrides it with `--build-context mapdata=<folder>`.
FROM scratch AS mapdata

# Stage 3: bake a regional OSM extract into a ready-to-route SQLite database.
FROM debian:bookworm-slim AS map-builder
ARG OSM_PBF_URL=https://download.openstreetmap.fr/extracts/asia/india/jharkhand-latest.osm.pbf
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
COPY --from=rust-builder /app/target/release/osm_ingest /usr/local/bin/osm_ingest
RUN --mount=type=bind,from=mapdata,target=/maps \
    pbf=/maps/region.osm.pbf; \
    if [ ! -s "$pbf" ]; then \
      pbf=/tmp/region.osm.pbf; \
      curl -fsSL --retry 5 --retry-all-errors -A locationd-build -o "$pbf" "$OSM_PBF_URL" || exit 1; \
    fi; \
    osm_ingest --pbf "$pbf" --db /seed/location.db
RUN mkdir /empty

# Stage 4: runtime — only the C library and CA certificates; no shell, no package manager.
FROM gcr.io/distroless/cc-debian12 AS runtime
COPY --from=map-builder --chown=10001:10001 /empty /data
COPY --from=rust-builder /app/target/release/locationd /usr/local/bin/locationd
COPY --from=ui-builder /app/dist /app/dist
COPY config.production.toml /etc/locationd/config.toml
COPY --from=map-builder /seed /app/seed

USER 10001:10001
WORKDIR /app
ENV RUST_LOG=info \
    LOCATION_STATIC_DIR=/app/dist \
    LOCATION_DB_PATH=/data/location.db \
    LOCATION_SEED_DB=/app/seed/location.db \
    MALLOC_ARENA_MAX=2 \
    LOCATION_PUBLIC_WEB=true \
    LOCATION_CLIENT_IP_HEADER=cf-connecting-ip
# Render injects PORT; locationd binds 0.0.0.0:$PORT. Required at runtime:
#   LOCATION_BEARER_TOKEN (required; protects /v1/*), GEMINI_API_KEY (chat agent),
#   LOCATION_PUBLIC_WEB (true above: the page works without the token; false = it asks for it),
#   LOCATION_CLIENT_IP_HEADER (above: set by Cloudflare, which Render uses; change it elsewhere),
#   TRAFFIC_API_KEY (optional; TomTom live traffic),
#   LOCATION_ALLOWED_ORIGINS (optional; sites allowed to call this server, if the page is elsewhere).
EXPOSE 10000
HEALTHCHECK --interval=15s --timeout=3s --start-period=20s --retries=5 \
  CMD ["locationd", "--healthcheck"]
CMD ["locationd", "--config", "/etc/locationd/config.toml"]
