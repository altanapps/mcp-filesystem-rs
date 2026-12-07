# Multi-stage build producing a minimal (~15 MB) non-root distroless container
FROM rust:1-slim-bookworm AS builder

WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release --locked --bin mcp-filesystem-rs

FROM gcr.io/distroless/cc-debian12:nonroot

COPY --from=builder /app/target/release/mcp-filesystem-rs /usr/local/bin/mcp-filesystem-rs

ENTRYPOINT ["/usr/local/bin/mcp-filesystem-rs"]
