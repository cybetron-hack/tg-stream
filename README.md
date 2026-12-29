# tg-stream — Rust MTProto Streaming Backend

High-performance Axum + Tokio + `grammers-client` backend that indexes Telegram channel media, enriches metadata via IMDb/TMDB, manages accounts with Telegram admin approval, and streams video in 512 KiB chunks with HTTP `206` byte-range support and multi-bot failover.

> Full technical documentation, commit log, and roadmap: [PROJECT_DOCUMENTATION.md](PROJECT_DOCUMENTATION.md)

## Features
- **Authenticated API:** `require_auth` middleware protecting catalog, search, progress, subtitles, upcoming, trailer, and stream routes (`Authorization: Bearer <token>` or `?token=<token>`).
- **Telegram Admin Approval:** Open registration inserts pending users (`409` on duplicate email, `202` pending response) and sends **`✅ Approve` / `❌ Reject`** inline buttons to `ADMIN_TELEGRAM_USER_ID`.
- **Admin-Only Engine Config:** `GET /tg-stream/engine/config` returns `401` unauthenticated and `403` for non-admin roles.
- **Per-User Watch Progress:** `user_watch_progress` table keyed by `(user_email, item_id, episode_number)`.
- **Unbounded Reindex & Auto-Enrich:** Scans `1..N` with no 2000-message cap, stops after 3 consecutive empty batches, and backs off/aborts after 5 consecutive Telegram errors.
- **Multi-Bot Failover & Sidecar:** 512 KiB chunk streaming with 32 MB `ChunkCache`, FloodWait cooldowns, and `USER_SESSION_STRING` sidecar for `> 2 GB` files.

## Environment Variables (Names Only)
- **Required:** `DATABASE_URL`, `TELEGRAM_API_ID`, `TELEGRAM_API_HASH`, `TELEGRAM_BOT_TOKEN` (or `TG_BOT_TOKEN` / `BOT_TOKEN`), `ADMIN_TELEGRAM_USER_ID`, `TELEGRAM_CHANNEL_USERNAME`, `APEX_OPS_KEY`.
- **Optional:** `TELEGRAM_WEBHOOK_SECRET`, `TMDB_API_KEY`, `USER_SESSION_STRING`, `JELLYFIN_MULTI_TOKEN1..32`, `PUBLIC_BASE_URL`.

## Development

```bash
cargo check && cargo test
```

## Related Repository
- **Android Frontend:** [JishnuPG-tech/AppleTV](https://github.com/JishnuPG-tech/AppleTV)

## License
Released under the [MIT License](LICENSE).
