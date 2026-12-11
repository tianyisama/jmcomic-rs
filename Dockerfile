FROM rust:1.85.1-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends qpdf ca-certificates \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=build /build/target/release/jmapi-rust /app/jmapi-rust
COPY option.example.yml /app/option.yml
ENV JM_PROJECT_ROOT=/app JM_SOURCE_DIR=/data/webp JM_PDF_DIR=/data/pdf JM_CACHE_INDEX=/data/cache.json
EXPOSE 8699
VOLUME ["/data"]
ENTRYPOINT ["/app/jmapi-rust"]
