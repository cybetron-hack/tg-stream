// Supabase Edge Function: enrich-catalog
// Re-enriches all items in media_items using strict IMDb/TMDB matching.
// Pass ?force=true to re-parse from original Telegram filename (variants[0].file_name)
// and overwrite stale poster_url, backdrop_url, year, imdb_id, tmdb_id, and overview.
// Skips items with metadata_source === "manual_override".

import { createClient } from "https://esm.sh/@supabase/supabase-js@2";
import { parseMediaMeta, resolveImdbThenTmdb } from "../_shared/metadata.ts";

const SUPABASE_URL = Deno.env.get("SUPABASE_URL")!;
const SUPABASE_SERVICE_ROLE_KEY = Deno.env.get("SUPABASE_SERVICE_ROLE_KEY")!;
const TMDB_API_KEY = Deno.env.get("TMDB_API_KEY") ?? null;
const APEX_OPS_KEY = Deno.env.get("APEX_OPS_KEY") ?? "";

const supabase = createClient(SUPABASE_URL, SUPABASE_SERVICE_ROLE_KEY);

function isAuthorized(req: Request): boolean {
  if (!APEX_OPS_KEY) return false;
  const auth = req.headers.get("authorization") ?? "";
  return auth === `Bearer ${APEX_OPS_KEY}`;
}

Deno.serve(async (req) => {
  if (req.method !== "POST") {
    return new Response("Method Not Allowed", { status: 405 });
  }
  if (!isAuthorized(req)) {
    return new Response(JSON.stringify({ error: "unauthorized" }), { status: 401 });
  }
  if (!TMDB_API_KEY) {
    return new Response(JSON.stringify({ ok: false, error: "TMDB_API_KEY not set" }), { status: 400 });
  }

  const url = new URL(req.url);
  const force = url.searchParams.get("force") === "true";

  const { data: rows, error } = await supabase
    .from("media_items")
    .select("id, chat_id, message_id, payload_json");

  if (error) {
    return new Response(JSON.stringify({ ok: false, error: error.message }), { status: 500 });
  }

  const items = rows ?? [];
  let enriched = 0;

  for (const row of items) {
    let item: any;
    try {
      item = typeof row.payload_json === "string" ? JSON.parse(row.payload_json) : row.payload_json;
    } catch {
      continue;
    }
    if (!item || item.metadata_source === "manual_override") continue;

    const variantName = Array.isArray(item.variants)
      ? item.variants.map((v: any) => String(v?.file_name ?? "").trim()).find((s: string) => s.length > 0)
      : undefined;
    const rawSource = force && variantName ? variantName : String(item.title ?? "");
    const parsed = parseMediaMeta(rawSource);
    if (!force && !parsed.imdb_id && item.imdb_id) parsed.imdb_id = item.imdb_id;
    if (!force && !parsed.year && item.year && item.year !== "—") parsed.year = item.year;
    if (!parsed.language && item.language) parsed.language = item.language;
    if (String(item.genre ?? "").toLowerCase().startsWith("series") || (item.episodes?.length ?? 0) > 1) {
      parsed.is_series = true;
    }

    const resolved = await resolveImdbThenTmdb(parsed, TMDB_API_KEY);
    if (resolved.source === "parsed" && !force) continue;

    if (force || !item.year || item.year === "—") {
      if (resolved.year && resolved.year !== "—") item.year = resolved.year;
    }
    if (resolved.rating && resolved.rating !== "—" && resolved.rating !== "IMDb") {
      item.rating = resolved.rating;
    }
    if (resolved.overview.trim()) item.overview = resolved.overview;
    if ((force && resolved.poster_url) || !item.poster_url) item.poster_url = resolved.poster_url;
    if ((force && resolved.backdrop_url) || !item.backdrop_url) item.backdrop_url = resolved.backdrop_url;
    if ((force && resolved.imdb_id) || !item.imdb_id) item.imdb_id = resolved.imdb_id;
    if ((force && resolved.tmdb_id) || !item.tmdb_id) item.tmdb_id = resolved.tmdb_id;
    item.metadata_source = resolved.source;

    await supabase.from("media_items").upsert({
      id: row.id,
      chat_id: row.chat_id,
      message_id: row.message_id,
      title: item.title,
      payload_json: JSON.stringify(item),
      updated_at: Math.floor(Date.now() / 1000),
    });
    enriched++;
  }

  return new Response(JSON.stringify({ ok: true, checked: items.length, enriched, force }));
});
