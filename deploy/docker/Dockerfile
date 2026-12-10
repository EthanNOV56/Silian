# Self-contained multi-stage persona-neutral image for Silian.
# Builds the Vue 3 Admin WebUI and Rust release binary inside builder stages
# (no host target/release dependency) and packages only the minimal runtime,
# Python Extended MCP SDK, reference example sidecar, and shared neutral worlds.
# Personas are NEVER baked into this image; each instance mounts its own runtime data
# or configures persona/providers via Admin WebUI.
#
# Build from repository root:
#   docker build -f deploy/docker/Dockerfile -t silian:latest .

ARG NODE_IMAGE=node:22-slim
ARG RUST_IMAGE=rust:1-slim-trixie

FROM ${NODE_IMAGE} AS webui-builder

WORKDIR /webui

RUN npm install -g pnpm@12

COPY crates/admin/web/package.json crates/admin/web/pnpm-lock.yaml crates/admin/web/pnpm-workspace.yaml ./
RUN pnpm install --frozen-lockfile

COPY crates/admin/web ./
RUN pnpm run typecheck && pnpm run build

FROM ${RUST_IMAGE} AS builder

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential \
      pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY crates ./crates
COPY plugins/builtin ./plugins/builtin
COPY --from=webui-builder /webui/dist ./crates/admin/web/dist

RUN cargo build --release --locked \
    && ! ldd /build/target/release/silian | grep -qiE 'libssl|libcrypto'

FROM debian:trixie-slim AS runtime

ENV DEBIAN_FRONTEND=noninteractive \
    TZ=Asia/Shanghai \
    PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    PYTHONPATH=/app/sdk/python \
    SILIAN_DATA_DIR=/data/silian-db \
    SILIAN_ADMIN_BIND=0.0.0.0:8174 \
    SILIAN_ADMIN_ALLOW_NON_LOOPBACK=true

RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates \
      curl \
      ffmpeg \
      fonts-wqy-zenhei \
      python3 \
      python3-cryptography \
      python3-pil \
      tzdata \
    && rm -rf /var/lib/apt/lists/*

ARG SILIAN_UID=1000
ARG SILIAN_GID=1000
RUN groupadd -g "${SILIAN_GID}" silian 2>/dev/null || true \
    && useradd -m -u "${SILIAN_UID}" -g "${SILIAN_GID}" -s /bin/sh silian 2>/dev/null || true

WORKDIR /app

COPY --from=builder /build/target/release/silian /usr/local/bin/silian
COPY sdk/python /app/sdk/python
COPY plugins/examples /app/plugins/examples
COPY worlds /app/worlds

RUN chmod 0755 /usr/local/bin/silian \
    && mkdir -p /data/silian-db /data/logs /data/config /data/assets /data/plugins/bin \
    && chown -R "${SILIAN_UID}:${SILIAN_GID}" /app /data

USER ${SILIAN_UID}:${SILIAN_GID}

EXPOSE 6199 8174

HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
  CMD curl -fsS http://127.0.0.1:8174/healthz >/dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/silian"]
CMD ["serve"]
