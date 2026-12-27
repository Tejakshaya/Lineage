FROM rust:1.80 as builder
WORKDIR /app
COPY . .
RUN cargo build --release -p ingest -p render

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y ca-certificates curl && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 1000 lineage \
    && mkdir -p /data && chown -R lineage:lineage /data
COPY --from=builder /app/target/release/ingest /usr/local/bin/ingest
COPY --from=builder /app/target/release/render /usr/local/bin/render
RUN mkdir -p /data && chown -R lineage:lineage /data
USER lineage
EXPOSE 3000 3001
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -sf http://localhost:3000/health && curl -sf http://localhost:3001/health || exit 1
CMD ["sh", "-c", "ingest & ingest_pid=$!; render & render_pid=$!; wait $ingest_pid $render_pid"]
