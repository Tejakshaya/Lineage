FROM rust:1.80 as builder
WORKDIR /app
COPY . .
RUN cargo build --release -p ingest -p render

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 1000 lineage \
    && mkdir -p /data && chown -R lineage:lineage /data
COPY --from=builder /app/target/release/ingest /usr/local/bin/ingest
COPY --from=builder /app/target/release/render /usr/local/bin/render
RUN mkdir -p /data && chown -R lineage:lineage /data
USER lineage
CMD ["sh", "-c", "ingest & render & wait"]