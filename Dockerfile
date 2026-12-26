FROM rust:1.97.0-bookworm@sha256:8fa55b2f3ddf97471ab6a767bfa3f37e6bad0986ba823e75fea57e2a2a5c3073 AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p miser-gateway --features pdf-worker

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c
RUN useradd --system --user-group --uid 10001 --home-dir /var/lib/miser --create-home miser
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /app/target/release/miser-gateway /usr/local/bin/miser-gateway
COPY --from=builder /app/target/release/miser-pdf-worker /usr/local/bin/miser-pdf-worker
COPY config/miser.toml /etc/miser/miser.toml
WORKDIR /var/lib/miser
ENV MISER_KEYS_FILE=/var/lib/miser/keys.json
USER miser
EXPOSE 8787
ENTRYPOINT ["miser-gateway"]
CMD ["--config", "/etc/miser/miser.toml"]
