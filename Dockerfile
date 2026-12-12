FROM rust:1.95-slim-bookworm AS backend
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
COPY editorial/ editorial/
COPY scenario-examples/ scenario-examples/
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --locked --release --bin progulki \
    && install -Dm755 target/release/progulki /out/progulki

FROM node:22-bookworm-slim AS frontend-deps
WORKDIR /build/web
COPY web/package.json web/package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci --include=dev --no-audit --no-fund

FROM frontend-deps AS frontend
COPY web/ ./
RUN npm run build

FROM node:22-bookworm-slim AS acp
WORKDIR /opt/progulki/acp
COPY deployment/package.json deployment/package-lock.json ./
RUN --mount=type=cache,target=/root/.npm npm ci --omit=dev --no-audit --no-fund
# Версии адаптеров закреплены одним package-lock.json, поэтому в образе остаются
# только codex и gemini: пакеты Claude и OpenCode вырезаются после npm ci.
RUN set -eu; \
    rm -rf node_modules/@anthropic-ai node_modules/@agentclientprotocol/claude-agent-acp \
           node_modules/opencode-ai node_modules/opencode-linux-arm64; \
    for link in node_modules/.bin/*; do [ -e "$link" ] || rm -f "$link"; done

FROM node:22-bookworm-slim AS runtime-base
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates git poppler-utils antiword \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -o node -g node -m 0700 \
        /var/lib/progulki /var/lib/progulki/agents \
        /var/lib/progulki/agents/codex /var/lib/progulki/agents/gemini \
        /var/lib/progulki/agents/sessions /var/lib/progulki/images

FROM runtime-base AS runtime
WORKDIR /opt/progulki
COPY --from=acp /opt/progulki/acp/node_modules ./acp/node_modules
COPY --chmod=755 deployment/agent-login /usr/local/bin/progulki-agent-login
COPY --chmod=755 deployment/codex-host-client /usr/local/bin/progulki-codex-host
COPY --from=backend /out/progulki /usr/local/bin/progulki
COPY --from=frontend /build/web/dist ./web/dist

ENV PROGULKI_BIND=0.0.0.0:4310 \
    PROGULKI_DATA=/var/lib/progulki \
    PROGULKI_WEB=/opt/progulki/web/dist \
    HOME=/var/lib/progulki \
    PATH=/opt/progulki/acp/node_modules/.bin:$PATH

USER node
EXPOSE 4310
ENTRYPOINT ["/usr/local/bin/progulki"]
