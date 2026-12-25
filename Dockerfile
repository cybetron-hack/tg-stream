FROM rust:1.88-slim AS builder
WORKDIR /app
COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y ca-certificates python3 python3-pip curl && pip3 install --no-cache-dir --break-system-packages pyrogram aiohttp && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/apex-tg-rust /usr/local/bin/apex-tg-rust
COPY user_streamer.py /usr/local/bin/user_streamer.py
COPY start.sh /usr/local/bin/start.sh
RUN chmod +x /usr/local/bin/start.sh
ENV PORT=8080
EXPOSE 8080
CMD ["/usr/local/bin/start.sh"]
