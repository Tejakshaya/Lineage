FROM rust:1.80 as builder
WORKDIR /app
COPY . .
RUN cargo build --release -p ingest -p render
FROM debian:bookworm-slim
COPY --from=builder /app/target/release/ingest /usr/local/bin/ingest
COPY --from=builder /app/target/release/render /usr/local/bin/render
CMD ["ingest"]
