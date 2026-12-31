// Shared Telegram filename parser and strict IMDb/TMDB metadata resolver
// Mirrors the hardened matching logic in src/metadata.rs (hard +-1 year filter,
// normalized title comparison, minimum score threshold, proper URL encoding).

export interface ParsedMediaMeta {
  title: string;
  year: string | null;
  language: string | null;
  imdb_id: string | null;
  season: number | null;
  episode: number | null;
  is_series: boolean;
}

export interface CastMember {
  name: string;
  role: string;
  profile_url: string | null;
}

export interface ResolvedMetadata {
  title: string;
  year: string;
  rating: string;
  overview: string;
  runtime: string | null;
  cast: CastMember[];
  imdb_id: string | null;
  tmdb_id: number | null;
  poster_url: string | null;
  backdrop_url: string | null;
  source: string;
}

const NOISE_TOKENS = new Set([
  "movie", "film", "multiple", "multi", "language", "languages", "lang",
  "dual", "audio", "dubbed", "dub", "sub", "subs", "esub", "esubs",
  "hindi", "tamil", "telugu", "malayalam", "kannada", "english", "bengali", "marathi", "punjabi",
  "org", "original", "1080p", "2160p", "720p", "480p", "360p", "4k", "uhd", "fhd",
  "hdrip", "webrip", "webdl", "bluray", "brrip", "hdtv", "dvdrip", "hdr", "hdr10",
  "dv", "hevc", "x264", "x265", "h264", "h265", "aac", "ac3", "ddp", "atmos",
  "amzn", "nf", "dsnp", "sunnxt", "hotstar", "jiohotstar", "jiocinema", "sonyliv",
  "zee5", "mxplayer", "voot", "airtel", "manoramamax", "primevideo", "mmax", "mkv", "mp4",
]);

const LANG_TOKENS = new Set([
  "malayalam", "hindi", "tamil", "telugu", "kannada", "english", "bengali", "marathi", "punjabi",
]);

const FILLER_TAIL = new Set(["in", "with", "full", "hd", "by", "from", "of"]);

export function normAlpha(s: string): string {
  return s.trim().toLowerCase().replace(/[^a-z0-9]/g, "");
}

export function extractImdbId(text: string): string | null {
  const m = text.match(/tt\d{7,10}/i);
  return m ? m[0].toLowerCase() : null;
}

function stripDelimited(input: string, open: string, close: string): string {
  let out = "";
  let depth = 0;
  for (const ch of input) {
    if (ch === open) depth++;
    else if (ch === close && depth > 0) depth--;
    else if (depth === 0) out += ch;
  }
  return out;
}

function parseSeasonEpisode(lower: string): [number, number] | null {
  const sxe = lower.match(/s(\d{1,2})e(\d{1,3})/);
  if (sxe) return [parseInt(sxe[1], 10), parseInt(sxe[2], 10)];
  const x = lower.match(/^(\d{1,2})x(\d{1,3})$/);
  if (x) {
    const s = parseInt(x[1], 10);
    const e = parseInt(x[2], 10);
    if (s <= 50 && e <= 999) return [s, e];
  }
  const ep = lower.match(/^(?:ep|e)(\d{1,3})$/);
  if (ep) {
    const e = parseInt(ep[1], 10);
    if (e >= 1 && e <= 999) return [1, e];
  }
  return null;
}

export function parseMediaMeta(rawName: string): ParsedMediaMeta {
  const imdb_id = extractImdbId(rawName);
  let s = rawName.replace(/\.(mkv|mp4|avi|mov|webm|ts)$/i, "");
  s = stripDelimited(s, "[", "]");
  s = stripDelimited(s, "(", ")");
  const cleaned = s.replace(/[._\-|/\\]/g, " ").trim();
  const tokens = cleaned.split(/\s+/).filter((t) => t && !t.startsWith("@"));

  let year: string | null = null;
  let language: string | null = null;
  let season: number | null = null;
  let episode: number | null = null;

  for (let i = 0; i < tokens.length; i++) {
    const lower = tokens[i].replace(/[^a-zA-Z0-9]/g, "").toLowerCase();
    if (!language && LANG_TOKENS.has(lower)) language = lower;
    if (!year && /^\d{4}$/.test(lower)) {
      const y = parseInt(lower, 10);
      if (y >= 1900 && y <= 2099) year = lower;
    }
    if (season === null || episode === null) {
      const se = parseSeasonEpisode(lower);
      if (se) {
        [season, episode] = se;
      } else if (lower === "season" && i + 1 < tokens.length) {
        const sec = parseInt(tokens[i + 1].replace(/\D/g, ""), 10);
        if (!Number.isNaN(sec)) {
          season = sec;
          if (i + 3 < tokens.length) {
            const lbl = tokens[i + 2].replace(/[^a-z]/gi, "").toLowerCase();
            if (lbl === "ep" || lbl === "episode" || lbl === "e") {
              const ep = parseInt(tokens[i + 3].replace(/\D/g, ""), 10);
              if (!Number.isNaN(ep)) episode = ep;
            }
          }
        }
      }
    }
  }

  const titleTokens: string[] = [];
  for (const tok of tokens) {
    const lower = tok.replace(/[^a-zA-Z0-9]/g, "").toLowerCase();
    if (
      parseSeasonEpisode(lower) ||
      lower === "season" ||
      lower === "ep" ||
      lower === "episode" ||
      /^s\d{1,2}$/.test(lower)
    ) {
      break;
    }
    if (/^\d{4}$/.test(lower)) {
      const y = parseInt(lower, 10);
      if (y >= 1900 && y <= 2099) break;
    }
    if (NOISE_TOKENS.has(lower)) break;
    titleTokens.push(tok);
  }

  while (titleTokens.length > 0 && FILLER_TAIL.has(titleTokens[titleTokens.length - 1].toLowerCase())) {
    titleTokens.pop();
  }

  return {
    title: titleTokens.length ? titleTokens.join(" ") : "Untitled",
    year,
    language,
    imdb_id,
    season,
    episode,
    is_series: season !== null && episode !== null,
  };
}

function tmdbAuth(apiKey: string): { isBearer: boolean; headers: Record<string, string>; param: string } {
  const key = apiKey.trim();
  const isBearer = key.startsWith("eyJ");
  return isBearer
    ? { isBearer: true, headers: { Authorization: `Bearer ${key}` }, param: "" }
    : { isBearer: false, headers: {}, param: `api_key=${encodeURIComponent(key)}&` };
}

const LANG_CODE: Record<string, string> = {
  malayalam: "ml",
  tamil: "ta",
  hindi: "hi",
  telugu: "te",
  kannada: "kn",
  english: "en",
};

async function fetchImdbSuggestion(parsed: ParsedMediaMeta): Promise<ResolvedMetadata | null> {
  const base = (parsed.imdb_id ?? parsed.title).trim().toLowerCase();
  if (!base) return null;
  const query = parsed.year && !parsed.imdb_id ? `${base} ${parsed.year}` : base;
  const firstChar = base[0];
  const url = `https://v3.sg.media-imdb.com/suggestion/${encodeURIComponent(firstChar)}/${encodeURIComponent(query.replaceAll(" ", "_"))}.json`;

  const resp = await fetch(url).catch(() => null);
  if (!resp || !resp.ok) return null;
  const json = await resp.json().catch(() => null);
  const arr: any[] = json?.d ?? [];

  const targetTitle = parsed.title.trim().toLowerCase();
  const targetNorm = normAlpha(targetTitle);
  const targetYear = parsed.year ? parseInt(parsed.year, 10) : null;
  if (!parsed.imdb_id && !targetNorm) return null;

  const score = (e: any): number => {
    let sc = 0;
    const candTitle = String(e.l ?? "").toLowerCase();
    const candNorm = normAlpha(candTitle);
    const candYear = typeof e.y === "number" ? e.y : null;
    const qid = String(e.qid ?? "");

    if (candNorm && candNorm === targetNorm) sc += 150;
    else if (targetNorm && candNorm.includes(targetNorm)) sc += 10;

    const extra = candTitle.split(/\s+/).length - targetTitle.split(/\s+/).length;
    if (extra > 0) sc -= extra * 30;

    if (targetYear !== null && candYear !== null) {
      if (targetYear === candYear) sc += 80;
      else if (Math.abs(targetYear - candYear) > 1) sc -= 100;
    }
    if ((!parsed.is_series && qid === "movie") || (parsed.is_series && qid === "tvSeries")) {
      sc += 25;
    }
    return sc;
  };

  const candidates = arr.filter((e) => {
    if (typeof e.id !== "string" || !e.id.startsWith("tt")) return false;
    if (!parsed.imdb_id && targetYear !== null && typeof e.y === "number") {
      if (Math.abs(targetYear - e.y) > 1) return false;
    }
    return true;
  });
  if (candidates.length === 0) return null;

  candidates.sort((a, b) => score(b) - score(a));
  const best = candidates[0];
  if (!parsed.imdb_id && normAlpha(String(best.l ?? "")) !== targetNorm && score(best) < 80) {
    return null;
  }

  const poster = typeof best.i?.imageUrl === "string" ? best.i.imageUrl : null;
  return {
    title: String(best.l ?? parsed.title),
    year: typeof best.y === "number" ? String(best.y) : (parsed.year ?? "2025"),
    rating: "IMDb",
    overview: "",
    runtime: null,
    cast: [],
    imdb_id: String(best.id),
    tmdb_id: null,
    poster_url: poster,
    backdrop_url: poster,
    source: "imdb",
  };
}

async function fetchTmdbFallback(
  title: string,
  year: string | null,
  apiKey: string,
  isSeries: boolean,
  language: string | null,
): Promise<ResolvedMetadata | null> {
  const targetNorm = normAlpha(title);
  if (!targetNorm) return null;

  const auth = tmdbAuth(apiKey);
  let url = `https://api.themoviedb.org/3/search/multi?${auth.param}query=${encodeURIComponent(title.trim())}`;
  if (year) url += `&year=${encodeURIComponent(year)}`;

  const resp = await fetch(url, { headers: auth.headers }).catch(() => null);
  if (!resp || !resp.ok) return null;
  const json = await resp.json().catch(() => null);
  const results: any[] = json?.results ?? [];

  const expectedType = isSeries ? "tv" : "movie";
  const targetYear = year ? parseInt(year, 10) : null;
  const langCode = language ? LANG_CODE[language.toLowerCase()] : undefined;

  const scoreItem = (item: any): number => {
    let sc = 0;
    if (item.media_type === expectedType) sc += 40;
    const candNorm = normAlpha(String(item.title ?? item.name ?? ""));
    if (candNorm === targetNorm) sc += 100;
    else if (candNorm.includes(targetNorm) || targetNorm.includes(candNorm)) sc += 15;
    const ry = String(item.release_date ?? item.first_air_date ?? "").slice(0, 4);
    if (year && ry === year) sc += 35;
    if (langCode && item.original_language === langCode) sc += 80;
    return sc;
  };

  const filtered = results.filter((item) => {
    if (item.media_type !== "movie" && item.media_type !== "tv") return false;
    if (targetYear !== null) {
      const ry = parseInt(String(item.release_date ?? item.first_air_date ?? "").slice(0, 4), 10);
      if (!Number.isNaN(ry) && Math.abs(ry - targetYear) > 1) return false;
    }
    return true;
  });
  if (filtered.length === 0) return null;

  filtered.sort((a, b) => scoreItem(b) - scoreItem(a));
  const best = filtered[0];
  const bestNorm = normAlpha(String(best.title ?? best.name ?? ""));
  if (bestNorm !== targetNorm && scoreItem(best) < 90) return null;

  const ratingNum = typeof best.vote_average === "number" && best.vote_average > 0
    ? best.vote_average.toFixed(1)
    : "TMDB";
  return {
    title: String(best.title ?? best.name ?? title),
    year: String(best.release_date ?? best.first_air_date ?? "").slice(0, 4) || (year ?? "2025"),
    rating: ratingNum,
    overview: String(best.overview ?? ""),
    runtime: null,
    cast: [],
    imdb_id: null,
    tmdb_id: typeof best.id === "number" ? best.id : null,
    poster_url: best.poster_path ? `https://image.tmdb.org/t/p/w500${best.poster_path}` : null,
    backdrop_url: best.backdrop_path ? `https://image.tmdb.org/t/p/w1280${best.backdrop_path}` : null,
    source: "tmdb",
  };
}

async function findTmdbByImdbId(imdbId: string, apiKey: string) {
  const auth = tmdbAuth(apiKey);
  const url = `https://api.themoviedb.org/3/find/${encodeURIComponent(imdbId)}?${auth.param}external_source=imdb_id`;
  const resp = await fetch(url, { headers: auth.headers }).catch(() => null);
  if (!resp || !resp.ok) return null;
  const json = await resp.json().catch(() => null);
  const entry = json?.movie_results?.[0] ?? json?.tv_results?.[0];
  if (!entry || typeof entry.id !== "number") return null;
  return {
    tmdb_id: entry.id as number,
    overview: String(entry.overview ?? ""),
    rating: typeof entry.vote_average === "number" && entry.vote_average > 0
      ? entry.vote_average.toFixed(1)
      : "",
    backdrop_url: entry.backdrop_path ? `https://image.tmdb.org/t/p/w1280${entry.backdrop_path}` : null,
    poster_url: entry.poster_path ? `https://image.tmdb.org/t/p/w500${entry.poster_path}` : null,
  };
}

export async function resolveImdbThenTmdb(
  parsed: ParsedMediaMeta,
  tmdbApiKey: string | null,
): Promise<ResolvedMetadata> {
  // Regional / non-English language: TMDB first to avoid English IMDb collisions
  if (tmdbApiKey && parsed.language && !parsed.language.toLowerCase().includes("english")) {
    const tmdb = await fetchTmdbFallback(parsed.title, parsed.year, tmdbApiKey, parsed.is_series, parsed.language);
    if (tmdb) return tmdb;
  }

  const imdb = await fetchImdbSuggestion(parsed);
  if (imdb) {
    if (tmdbApiKey && imdb.imdb_id) {
      const found = await findTmdbByImdbId(imdb.imdb_id, tmdbApiKey);
      if (found) {
        imdb.tmdb_id = found.tmdb_id;
        if (found.overview.trim()) imdb.overview = found.overview;
        if (found.rating) imdb.rating = found.rating;
        if (found.backdrop_url) imdb.backdrop_url = found.backdrop_url;
        if (found.poster_url) imdb.poster_url = found.poster_url;
      }
    }
    return imdb;
  }

  if (tmdbApiKey) {
    const tmdb = await fetchTmdbFallback(parsed.title, parsed.year, tmdbApiKey, parsed.is_series, parsed.language);
    if (tmdb) return tmdb;
  }

  return {
    title: parsed.title,
    year: parsed.year ?? "2025",
    rating: "NR",
    overview: "",
    runtime: null,
    cast: [],
    imdb_id: parsed.imdb_id,
    tmdb_id: null,
    poster_url: null,
    backdrop_url: null,
    source: "parsed",
  };
}
