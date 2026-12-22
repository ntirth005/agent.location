# Stage 1: Build the Rust spatial engine (locationd)
FROM rust:1-slim-bookworm AS rust-builder

WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --bin locationd

# Stage 2: Build the React/Vite frontend & install Node dependencies
FROM node:22-slim AS ui-builder

WORKDIR /app

COPY package.json ./
RUN npm install

COPY tsconfig.json vite.config.ts index.html ./
COPY ui ./ui

RUN npm run build

# Stage 3: Production runtime
FROM node:22-slim AS runtime

WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=ui-builder /app/node_modules ./node_modules
COPY --from=ui-builder /app/dist ./dist
COPY --from=rust-builder /app/target/release/locationd ./target/release/locationd

COPY package.json server.ts tsconfig.json ./
COPY server ./server
COPY ui/lib ./ui/lib

ENV NODE_ENV=production
ENV PORT=3000
ENV LOCATIOND_BIN=/app/target/release/locationd

EXPOSE 3000

CMD ["./node_modules/.bin/tsx", "server.ts"]
