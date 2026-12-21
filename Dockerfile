# syntax=docker/dockerfile:1
FROM rust:alpine AS builder
USER root
WORKDIR /app
# reqwest is on rustls and the lock carries no openssl-sys, so no OpenSSL headers are needed.
RUN apk add --no-cache musl-dev trunk \
 && rustup target add wasm32-unknown-unknown

COPY . .
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,id=cargo-target,target=/app/target,sharing=locked \
    --mount=type=cache,id=trunk-cache,target=/root/.cache/trunk,sharing=locked \
    cargo build --locked --bin web --release --features trunk_assets \
 && mkdir -p /out \
 && cp /app/target/release/web /out/web \
 && cp -r /app/target/release/static /out/static

FROM alpine AS runtime
WORKDIR /app
COPY --from=builder /out/web web
COPY --from=builder /out/static static
CMD ["./web"]
