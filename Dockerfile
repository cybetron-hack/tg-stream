FROM rust:1.83-slim AS builder
WORKDIR /app
COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/apex-tg-rust /usr/local/bin/apex-tg-rust
ENV PORT=8080
EXPOSE 8080
CMD ["/usr/local/bin/apex-tg-rust"]
