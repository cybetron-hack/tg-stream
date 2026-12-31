# Serverless Supabase Backend (No Render Required)

This replaces the suspended Render server using **Supabase Edge Functions + pg_cron**, while your Android APK's embedded `apex-android` (`libapex_stream.so`) handles **direct Telegram MTProto streaming & downloads**.

## 1. Deploy Edge Functions

```bash
supabase login
supabase link --project-ref <PROJECT_REF>

supabase secrets set \
  TMDB_API_KEY=<your_tmdb_key> \
  TELEGRAM_BOT_TOKEN=<your_bot_token> \
  ADMIN_TELEGRAM_USER_ID=<your_tg_user_id> \
  TELEGRAM_WEBHOOK_SECRET=<random_secret> \
  APEX_OPS_KEY=<your_ops_key>

supabase functions deploy telegram-webhook --no-verify-jwt
supabase functions deploy enrich-catalog --no-verify-jwt
```

## 2. Point Telegram Webhook to Supabase

```text
https://api.telegram.org/bot<TELEGRAM_BOT_TOKEN>/setWebhook?url=https://<PROJECT_REF>.supabase.co/functions/v1/telegram-webhook&secret_token=<TELEGRAM_WEBHOOK_SECRET>&allowed_updates=["message","channel_post","edited_channel_post","callback_query"]
```

## 3. Enable 24x7 Auto-Enrich (`pg_cron`)

Open **Supabase Dashboard → SQL Editor**, replace `<PROJECT_REF>` and `<APEX_OPS_KEY>` in [`cron_setup.sql`](cron_setup.sql), and run it.

To trigger an immediate full refresh:

```bash
curl -X POST "https://<PROJECT_REF>.supabase.co/functions/v1/enrich-catalog?force=true" \
  -H "Authorization: Bearer <APEX_OPS_KEY>"
```
