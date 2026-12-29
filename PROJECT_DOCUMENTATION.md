# AppleTV Streaming Platform — Complete Technical Documentation

> **Notice:** This document contains **no secrets, tokens, passwords, or private credentials**. All environment variables are referenced by name only.

---

## 1. Repositories & Live Architecture

- **Frontend (Android APK):** `https://github.com/JishnuPG-tech/AppleTV` (`main` @ `5e62097`)
- **Canonical Backend (Rust):** `https://github.com/cybetron-hack/tg-stream` (`main` @ `3a5e380`)
- **Production Endpoint:** `https://tg-stream-ml2y.onrender.com`
- **Database:** PostgreSQL (Supabase) for accounts, auth, catalog, overrides, and per-user watch progress; SQLite fallback for local/dev.
- **Media Delivery:** Telegram MTProto (`grammers-client`) streaming in 512 KiB chunks with HTTP `206` byte-range support and multi-bot failover; secondary `USER_SESSION_STRING` sidecar on `127.0.0.1:9099` for files `> 2 GB`.

```
Android App (Kotlin + Jetpack Compose)
  ├── Home, Originals, Upcoming, Library, Search, DetailSheet, PlayerScreen, RegisterSheet, SettingsScreen
  ├── ViewModel (StateFlow) + CatalogRepository + ParallelDownloader + WatchProgressStore + UpcomingReminderStore
  └── HTTPS (Authorization: Bearer <token> / ?token=<token>)
        │
        ▼
Canonical Rust Backend (Axum + Tokio + grammers-client)
  ├── Auth & Telegram Admin Approval (Argon2id + 32-byte CSPRNG tokens + inline Approve/Reject buttons)
  ├── require_auth middleware protecting catalog, search, progress, subtitles, upcoming, trailer, stream
  ├── Auto-reindex (unbounded 1..N with 5-error backoff) + auto-enrich (TMDB/IMDb)
  ├── Multi-bot MTProto streaming engine (512 KiB chunks, Range/206, 32 MB ChunkCache)
  └── PostgreSQL (users, media_items, metadata_overrides, user_watch_progress)
```

---

## 2. Everything Built (From Scratch to Current State)

### A. Android Frontend (`JishnuPG-tech/AppleTV`)
- **UI & Navigation:** Modularized Jetpack Compose screens (`HomeScreen`, `OriginalsScreen`, `UpcomingScreen`, `LibraryScreen`, `SearchScreen`, `DetailSheet`, `PlayerScreen`, `SettingsScreen`, `RegisterSheet`, `DownloadQualitySheet`, `GlassNavBar`).
- **Dual Video Engines:** Media3 `ExoPlayer` + `LibVLC` (`VlcVideoSurface.kt`) with quality variant selection, audio/subtitle track switching, speed controls, and seeking.
- **Seal-Inspired Download Flow:** `DownloadQualitySheet.kt` displays deduplicated Telegram filenames, resolution, codec, and file sizes; `LibraryScreen.kt` shows live progress, speed, ETA, pause, resume, cancel, and offline playback.
- **Crash-Safe Resumable Downloader (`ParallelDownloader.kt`):**
  - Honors configured storage location (`Downloads`, app-private storage, or SD card app folder) via `SettingsStore.location()`.
  - Uses `dirOf()` to locate and clean up files across previously selected locations.
  - Writes to `.part` with `RandomAccessFile` + `.pos` byte-offset checkpointing.
  - Pre-allocates file size with `raf.setLength(totalSize)`.
  - Verifies **`HTTP 206 Partial Content`** and **`Content-Range: bytes $startOffset-`** on resume; resets `startOffset`, `raf.seek(0L)`, `doneBytes`, `lastSpeedBytes`, and `.pos` if invalid.
  - Requires `totalSize > 0L && doneBytes >= totalSize` and checks `partFile.renameTo(finalFile)` before marking `COMPLETED`.
  - Deletes both `.part` and `.pos` on cancel.
  - Respects `Wi-Fi only` (`SettingsStore.blockedByWifiOnly()`) and `Download Progress Alerts` (`ApiConfig.notifDownloads`).
- **Authentication & Onboarding:**
  - Encrypted credential storage via `EncryptedSharedPreferences` (fail-closed — throws `IllegalStateException` instead of falling back to plaintext).
  - Registration flow with photo picker, name, email, password (eye toggle), and a dedicated **full-page Registration Pending screen** (`RegisterSheet.kt`) until the admin approves in Telegram.
  - Automatic sign-out on HTTP `401` (`authToken` cleared, user returned to sign-in).
- **Offline Catalog & Progress Sync:**
  - Local offline catalog cache persisted to `filesDir/catalog_cache.json`.
  - Honest error handling (no hardcoded `SampleCatalog` fallback; failed 60s sync preserves last good catalog).
  - Per-user watch progress fetched from `GET /tg-stream/progress` on startup and saved via `POST /tg-stream/progress` on player close.
- **Reminders & Boot Receiver:** `UpcomingReminderStore.kt` + `ReminderBootReceiver` with `POST_NOTIFICATIONS` support.
- **Security Hardening:** TLS-only `network_security_config.xml`, R8 minification & `proguard-rules.pro`.

### B. Rust Backend (`cybetron-hack/tg-stream`)
- **Authentication & Access Control:**
  - `Argon2id` password hashing with transparent legacy upgrade.
  - 32-byte `OsRng` CSPRNG session tokens.
  - Insert-only `register_user()` returning **`409 Conflict`** on duplicate emails.
  - Admin-only `GET /tg-stream/engine/config` (`401` unauthenticated, `403` non-admin).
  - `require_auth` Axum middleware validating `Authorization: Bearer <token>` or `?token=<token>` on:
    - `/tg-stream/catalog`
    - `/tg-stream/search`
    - `/tg-stream/progress`
    - `/tg-stream/subtitles/:imdb_id`
    - `/tg-stream/upcoming`
    - `/tg-stream/trailer/:kind/:tmdb_id`
    - `/tg-stream/stream/:chat_id/:message_id/video.mp4`
- **Telegram Admin Approval Workflow:**
  - New users insert as `is_active = FALSE, approval_status = 'pending'`.
  - `POST /tg-stream/auth/register` returns **`202 Accepted`** (`pending: true`, no `auth_token`) and sends a formatted Telegram message to `ADMIN_TELEGRAM_USER_ID` with **`✅ Approve`** / **`❌ Reject`** inline buttons.
  - `POST /tg-stream/telegram-webhook` handles `callback_query` strictly from `ADMIN_TELEGRAM_USER_ID`, updates `approval_status` & `is_active`, calls `answerCallbackQuery`, and edits the message to **`✅ Account Approved`** / **`❌ Account Rejected`** with buttons removed.
  - `POST /tg-stream/auth/login` returns **`403 Forbidden`** with clear messages for `pending` and `rejected` accounts.
  - Cleanly formatted `/users`, approval request, and approval result messages.
- **Per-User Watch Progress (`user_watch_progress`):**
  - Composite primary key `(user_email, item_id, episode_number)`.
  - Uses authenticated `AuthedUser` injected by `require_auth` so users only read/write their own history.
- **Catalog, Variants & Indexing:**
  - `StreamVariant` merging in webhook & reindex (`quality`, `codec`, `file_size`, `file_size_label`, `file_name`, `chat_id`, `message_id`, `stream_url`).
  - Unbounded reindex (`1..N`, no 2000-message cap) stopping after 3 consecutive empty batches of 100 IDs, with 5-error backoff/abort.
  - Webhook returns `500 Internal Server Error` and logs warnings on DB write failures.
  - Auto-prunes deleted Telegram messages (`404`) from Postgres & SQLite during stream lookup.
  - Multi-bot failover with `tried` set and 15s FloodWait cooldown.
  - GitHub Actions CI (`.github/workflows/ci.yml`) running `cargo check` and `cargo test`.

---

## 3. All Fixed Issues (Commit Log)

### Backend (`cybetron-hack/tg-stream`)
| Commit | Fix |
|---|---|
| `5228a4f` | Made `/auth/register` insert-only (`ON CONFLICT(email) DO NOTHING`), returning `409 Conflict` |
| `683a003` | Restricted `GET /tg-stream/engine/config` to `role == "admin"` (`401`/`403`) |
| `5260c0c` | Added `require_auth` middleware on catalog, search, progress, subtitles, upcoming, trailer, and stream routes |
| `5aa72cd` | Added GitHub Actions CI workflow (`cargo check` & `cargo test`) |
| `6c43684` | Removed hardcoded 2000-message cap in reindex and 24h auto-reindex |
| `0a0d94f` | Added 5-error backoff + abort to prevent infinite reindex loops on Telegram errors |
| `9487478` | Added per-user `user_watch_progress` table scoped via `AuthedUser` |
| `335ca0c` | Webhook returns `500` and logs warnings when DB persistence fails |
| `013d5f0` | Implemented Telegram admin approval workflow with Approve/Reject inline buttons |
| `ee43a72` | Switched approval notification & webhook to `state.config.telegram_bot_token` with logging |
| `3a5e380` | Formatted Telegram bot request, approval/rejection, and `/users` messages cleanly |

### Android (`JishnuPG-tech/AppleTV`)
| Commit | Fix |
|---|---|
| `fe1ab13` | Wired `authToken` on catalog/stream URLs and auto sign-out on `401` |
| `02926b1` | Removed `SampleCatalog` fallback; preserved last good catalog on sync failure |
| `8508b3d` | Added ordered `BackHandler` (player → profile sheet → detail sheet → Home tab) |
| `31f6a71` | Wired `saveProgressToServer` on player close |
| `9bcf0e7` | Removed fake `"English"` / `"English CC"` subtitle options |
| `947c076` | Hidden Cast & Crew section when `item.cast` is empty |
| `357d7fe` | Removed hardcoded owner name fallback (`"Jishnu PG"`) |
| `42fab3e` | Added local offline catalog caching (`filesDir/catalog_cache.json`) |
| `90d946e` | Sent `Authorization: Bearer` header in `fetchUpcoming()` |
| `cab9285` | Fail-closed `EncryptedSharedPreferences` + HTTP `206`/`Content-Range` check on resume |
| `bc4fc70` | Fixed `var startOffset` compile error and full reset on invalid resume response |
| `f149648` | Stopped `ExoPlayer` from preparing/playing when `LibVLC` is initially selected |
| `681a0f9` | Null-safe `episodes.firstOrNull()` and blank `streamUrl` guard in `openPlayer`/`enqueueDownload` |
| `944cdef` | Wired `notifDownloads` and `Wi-Fi only` toggles in `ParallelDownloader.kt` |
| `c669493` | Handled `202` / `pending: true` response without saving an `authToken` |
| `a8b87e4` | Added `fetchProgressFromServer()` on app startup |
| `be620d8` | Kept `RegisterSheet` open with pending message instead of dismissing to Home |
| `3655f9a` | Prevented `AppleTvApp.kt` from setting `onboardingStep = 7` when `authToken` is blank |
| `89fb295` / `68c5a76` / `892b87e` | Added dedicated full-page **Registration Pending** screen in `RegisterSheet.kt` |
| `65a5a6e` / `5e62097` | Used `dirOf()` across download locations, deleted `.pos` on cancel, verified `totalSize > 0` and `renameTo()` |

---

## 4. Remaining Critical & High-Priority Upgrades (And How to Fix Them)

| Priority | Area | Issue | How to Fix |
|---|---|---|---|
| **Critical** | Ops / Supabase | Owner account may still have `role = 'user'` | Run `UPDATE users SET role = 'admin' WHERE LOWER(email) = LOWER('<your_email>');` in Supabase SQL Editor |
| **High** | Backend (`main.rs`) | Webhook & reindex generate different canonical IDs for some items | Extract one shared `canonical_item_id()` function used by both paths |
| **High** | Backend (`stream.rs`) | Always sends `Content-Type: video/x-matroska` | Return `(media, size, mime_type)` from `resolve_media()` and set the real MIME header |
| **High** | Backend (`main.rs`) | `TELEGRAM_WEBHOOK_SECRET` is optional | Reject webhook requests when the secret env var is missing in production |
| **High** | Android (`MediaPlaybackService.kt`) | Creates its own unused `ExoPlayer` instead of sharing the active screen player | Attach the active player/session controller to `MediaPlaybackService` for lock-screen & background controls |
| **High** | Android (`ParallelDownloader.kt`) | Task list `_downloads` is in-memory only; filenames always end in `.mkv` | Persist task metadata in Room/SQLite, use WorkManager for background resilience, and preserve source container extension |
| **Medium** | Repo Structure | Duplicate backend copies (`Backend/`, `android-app/Backend/`, `AppleTV-Local/`) | Keep `cybetron-hack/tg-stream` as the single backend source and remove stale copies |
| **Medium** | Embedded JNI (`FlashFile/`) | `local_N` vs `primary`/`multi_N` bot ID fix and `/ping` `503` degraded check are local only | Push the updated `lib.rs` and rebuilt `libapex_stream.so` once ready to ship the local engine |
| **Medium** | Android Testing & Releases | `versionCode = 1` and no Android unit/UI test suite | Bump `versionCode` per release and add unit tests for catalog parsing, resume logic, and auth state |

---

## 5. Environment Variables Reference (Names Only — No Values)

- **Required on Render:** `DATABASE_URL`, `TELEGRAM_API_ID`, `TELEGRAM_API_HASH`, `TELEGRAM_BOT_TOKEN` (or `TG_BOT_TOKEN` / `BOT_TOKEN`), `ADMIN_TELEGRAM_USER_ID`, `TELEGRAM_CHANNEL_USERNAME`, `APEX_OPS_KEY`.
- **Optional on Render:** `TELEGRAM_WEBHOOK_SECRET`, `TMDB_API_KEY`, `USER_SESSION_STRING`, `JELLYFIN_MULTI_TOKEN1..32`, `PUBLIC_BASE_URL`.
- **Telegram Webhook Setup:** Ensure `allowed_updates` includes `callback_query`:
  `https://api.telegram.org/bot<BOT_TOKEN>/setWebhook?url=https://tg-stream-ml2y.onrender.com/tg-stream/telegram-webhook&allowed_updates=["message","channel_post","edited_channel_post","callback_query"]`

---

## 6. Build & Verification Commands

- **Android Debug APK:**
  ```powershell
  cd android-app
  .\gradlew.bat assembleDebug
  adb -s <DEVICE_ID> install -r app\build\outputs\apk\debug\app-arm64-v8a-debug.apk
  ```
- **Rust Backend Check & Test:**
  ```bash
  cargo check && cargo test
  ```
