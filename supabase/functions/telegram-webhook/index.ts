// Supabase Edge Function: telegram-webhook
// Handles:
// 1. New Telegram channel posts / messages containing video or document media
//    -> parses filename -> strict IMDb/TMDB enrich -> upserts media_items in Postgres
// 2. Admin inline button callbacks (approve:<email> / reject:<email>)

import { createClient } from "https://esm.sh/@supabase/supabase-js@2";
import { normAlpha, parseMediaMeta, resolveImdbThenTmdb } from "../_shared/metadata.ts";

const SUPABASE_URL = Deno.env.get("SUPABASE_URL")!;
const SUPABASE_SERVICE_ROLE_KEY = Deno.env.get("SUPABASE_SERVICE_ROLE_KEY")!;
const TMDB_API_KEY = Deno.env.get("TMDB_API_KEY") ?? null;
const TELEGRAM_BOT_TOKEN = Deno.env.get("TELEGRAM_BOT_TOKEN") ?? "";
const ADMIN_TELEGRAM_USER_ID = Deno.env.get("ADMIN_TELEGRAM_USER_ID") ?? "";
const TELEGRAM_WEBHOOK_SECRET = Deno.env.get("TELEGRAM_WEBHOOK_SECRET") ?? "";

const supabase = createClient(SUPABASE_URL, SUPABASE_SERVICE_ROLE_KEY);

async function tgCall(method: string, body: Record<string, unknown>) {
  if (!TELEGRAM_BOT_TOKEN) return;
  await fetch(`https://api.telegram.org/bot${TELEGRAM_BOT_TOKEN}/${method}`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  }).catch(() => {});
}

Deno.serve(async (req) => {
  if (req.method !== "POST") {
    return new Response("Method Not Allowed", { status: 405 });
  }
  if (TELEGRAM_WEBHOOK_SECRET) {
    const hdr = req.headers.get("x-telegram-bot-api-secret-token") ?? "";
    if (hdr !== TELEGRAM_WEBHOOK_SECRET) {
      return new Response(JSON.stringify({ error: "invalid secret" }), { status: 401 });
    }
  }

  const update = await req.json().catch(() => null);
  if (!update) {
    return new Response(JSON.stringify({ ok: false }), { status: 400 });
  }

  // 1. Handle admin Approve / Reject inline button callbacks
  if (update.callback_query) {
    const cb = update.callback_query;
    const fromId = String(cb.from?.id ?? "");
    const data = String(cb.data ?? "");
    if (!ADMIN_TELEGRAM_USER_ID || fromId !== ADMIN_TELEGRAM_USER_ID) {
      await tgCall("answerCallbackQuery", { callback_query_id: cb.id, text: "Unauthorized", show_alert: true });
      return new Response(JSON.stringify({ ok: true }));
    }

    const [action, emailRaw] = data.split(":");
    const email = (emailRaw ?? "").trim().toLowerCase();
    if ((action === "approve" || action === "reject") && email) {
      const approved = action === "approve";
      const status = approved ? "approved" : "rejected";
      await supabase
        .from("users")
        .update({ is_active: approved, approval_status: status, updated_at: Math.floor(Date.now() / 1000) })
        .eq("email", email);

      await tgCall("answerCallbackQuery", {
        callback_query_id: cb.id,
        text: approved ? `Approved ${email}` : `Rejected ${email}`,
      });
      if (cb.message?.chat?.id && cb.message?.message_id) {
        await tgCall("editMessageText", {
          chat_id: cb.message.chat.id,
          message_id: cb.message.message_id,
          text: approved
            ? `✅ Account Approved\nEmail: ${email}`
            : `❌ Account Rejected\nEmail: ${email}`,
        });
      }
    }
    return new Response(JSON.stringify({ ok: true }));
  }

  // 2. Handle channel_post / edited_channel_post / message media uploads
  const msg = update.channel_post ?? update.edited_channel_post ?? update.message;
  if (!msg) {
    return new Response(JSON.stringify({ ok: true, ignored: true }));
  }
  const media = msg.video ?? msg.document;
  if (!media) {
    return new Response(JSON.stringify({ ok: true, ignored: "no_media" }));
  }

  const chatId = Number(msg.chat?.id ?? 0);
  const messageId = Number(msg.message_id ?? 0);
  const fileName = String(media.file_name ?? msg.caption ?? `media_${messageId}.mkv`);
  const fileSize = Number(media.file_size ?? 0);
  const sizeLabel = fileSize >= 1e9
    ? `${(fileSize / (1024 ** 3)).toFixed(2)} GB`
    : fileSize >= 1e6
    ? `${(fileSize / (1024 ** 2)).toFixed(0)} MB`
    : "";

  const parsed = parseMediaMeta(fileName);
  const resolved = await resolveImdbThenTmdb(parsed, TMDB_API_KEY);
  const slug = normAlpha(resolved.title || parsed.title) || `${chatId}_${messageId}`;
  const itemId = parsed.is_series ? `series_${slug}` : `movie_${slug}_${resolved.year}`;

  const quality = /2160p|4k/i.test(fileName) ? "4K"
    : /1080p/i.test(fileName) ? "1080p"
    : /720p/i.test(fileName) ? "720p"
    : /480p/i.test(fileName) ? "480p"
    : "HD";

  const streamUrl = `/tg-stream/stream/${chatId}/${messageId}/video.mp4`;
  const variant = {
    quality,
    codec: /hevc|x265|h265/i.test(fileName) ? "HEVC" : /x264|h264/i.test(fileName) ? "x264" : "",
    file_size: fileSize,
    file_size_label: sizeLabel,
    file_name: fileName,
    chat_id: chatId,
    message_id: messageId,
    stream_url: streamUrl,
  };

  // Merge with existing item if present (never overwrite manual_override)
  const { data: existingRow } = await supabase
    .from("media_items")
    .select("payload_json")
    .eq("id", itemId)
    .maybeSingle();

  let payload: any;
  if (existingRow?.payload_json) {
    payload = typeof existingRow.payload_json === "string"
      ? JSON.parse(existingRow.payload_json)
      : existingRow.payload_json;
    const variants: any[] = Array.isArray(payload.variants) ? payload.variants : [];
    if (!variants.some((v) => v.chat_id === chatId && v.message_id === messageId)) {
      variants.push(variant);
    }
    payload.variants = variants;
  } else {
    payload = {
      id: itemId,
      title: resolved.title,
      eyebrow: `TELEGRAM · ${resolved.source.toUpperCase()} · ${parsed.is_series ? "SERIES" : "MOVIE"}`,
      genre: parsed.is_series ? "Series" : "Movie",
      year: resolved.year,
      rating: resolved.rating,
      overview: resolved.overview,
      runtime: resolved.runtime,
      cast: resolved.cast,
      language: parsed.language,
      imdb_id: resolved.imdb_id,
      tmdb_id: resolved.tmdb_id,
      poster_url: resolved.poster_url,
      backdrop_url: resolved.backdrop_url,
      provider_name: null,
      provider_logo_url: null,
      chat_id: chatId,
      message_id: messageId,
      stream_url: streamUrl,
      metadata_source: resolved.source,
      episodes: parsed.is_series
        ? [{
          season: parsed.season ?? 1,
          number: parsed.episode ?? 1,
          title: `Episode ${parsed.episode ?? 1}`,
          duration: "",
          overview: null,
          thumbnail_url: null,
          air_date: null,
          chat_id: chatId,
          message_id: messageId,
          stream_url: streamUrl,
          variants: [variant],
        }]
        : [],
      variants: [variant],
    };
  }

  const { error } = await supabase.from("media_items").upsert({
    id: itemId,
    chat_id: chatId,
    message_id: messageId,
    title: payload.title,
    payload_json: JSON.stringify(payload),
    updated_at: Math.floor(Date.now() / 1000),
  });

  if (error) {
    return new Response(JSON.stringify({ ok: false, error: error.message }), { status: 500 });
  }

  return new Response(JSON.stringify({ ok: true, id: itemId, title: payload.title }));
});
