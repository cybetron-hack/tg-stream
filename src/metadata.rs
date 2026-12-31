use serde::{Deserialize, Serialize};

/// Parsed media identity before IMDb/TMDB lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedMediaMeta {
    pub title: String,
    pub year: Option<String>,
    pub language: Option<String>,
    pub imdb_id: Option<String>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub is_series: bool,
}

/// Extract an IMDb ID (`tt1234567`) from a filename or caption.
pub fn extract_imdb_id(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 9 <= bytes.len() {
        if bytes[i] == b't' && bytes[i + 1] == b't' {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let digits = j - (i + 2);
            if (7..=10).contains(&digits) {
                return Some(text[i..j].to_string());
            }
        }
        i += 1;
    }
    None
}

/// Multi-stage Telegram filename cleaner & parser:
/// 1. Strips @channels, [tags], file extensions, and punctuation noise
/// 2. Detects SxxEyy (series) or year (movie)
/// 3. Trims language/release/quality junk ("Movie in Multiple Language ...", "Dual Audio", "1080p", etc.)
pub fn parse_media_meta(raw_name: &str) -> ParsedMediaMeta {
    let imdb_id = extract_imdb_id(raw_name);

    // Stage 1: remove extension, bracketed tags, and @mentions
    let mut s = raw_name.to_string();
    for ext in [".mkv", ".mp4", ".avi", ".mov", ".webm", ".ts"] {
        if let Some(pos) = s.to_ascii_lowercase().rfind(ext) {
            if pos + ext.len() == s.len() {
                s.truncate(pos);
            }
        }
    }
    let s = strip_delimited(&s, '[', ']');
    let s = strip_delimited(&s, '(', ')');
    let cleaned = s
        .replace(['.', '_', '-', '|', '/', '\\'], " ")
        .trim()
        .to_string();

    let tokens: Vec<&str> = cleaned
        .split_whitespace()
        .filter(|t| !t.starts_with('@'))
        .collect();
    let mut title_tokens: Vec<String> = Vec::new();
    let mut year: Option<String> = None;
    let mut language: Option<String> = None;
    let mut season: Option<u32> = None;
    let mut episode: Option<u32> = None;

    // Pass 1: Scan ALL tokens for season/episode, year, and language (never break early on year/noise)
    let mut scan_idx = 0usize;
    while scan_idx < tokens.len() {
        let lower = tokens[scan_idx]
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_ascii_lowercase();
        if language.is_none() && is_language_token(&lower) {
            language = Some(lower.clone());
        }
        if year.is_none() && lower.len() == 4 && lower.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(y) = lower.parse::<u32>() {
                if (1900..=2099).contains(&y) {
                    year = Some(lower.clone());
                }
            }
        }
        if season.is_none() || episode.is_none() {
            if let Some((sec, ep)) = parse_season_episode(&lower) {
                season = Some(sec);
                episode = Some(ep);
            } else if lower == "season" && scan_idx + 1 < tokens.len() {
                if let Ok(sec) = tokens[scan_idx + 1]
                    .trim_matches(|c: char| !c.is_alphanumeric())
                    .parse::<u32>()
                {
                    season = Some(sec);
                    if scan_idx + 3 < tokens.len() {
                        let next_lbl = tokens[scan_idx + 2]
                            .trim_matches(|c: char| !c.is_alphanumeric())
                            .to_ascii_lowercase();
                        if matches!(next_lbl.as_str(), "ep" | "episode" | "e") {
                            if let Ok(ep) = tokens[scan_idx + 3]
                                .trim_matches(|c: char| !c.is_alphanumeric())
                                .parse::<u32>()
                            {
                                episode = Some(ep);
                            }
                        }
                    }
                }
            } else if matches!(lower.as_str(), "ep" | "episode") && scan_idx + 1 < tokens.len() {
                if let Ok(ep) = tokens[scan_idx + 1]
                    .trim_matches(|c: char| !c.is_alphanumeric())
                    .parse::<u32>()
                {
                    season = Some(season.unwrap_or(1));
                    episode = Some(ep);
                }
            }
        }
        scan_idx += 1;
    }

    // Pass 2: Extract clean title tokens strictly before the first delimiter (SxxExx, year, or noise)
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = tokens[idx];
        let lower = tok
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_ascii_lowercase();
        if parse_season_episode(&lower).is_some()
            || lower == "season"
            || matches!(lower.as_str(), "ep" | "episode")
            || (lower.starts_with('s') && (2..=3).contains(&lower.len()) && lower[1..].chars().all(|c| c.is_ascii_digit()))
        {
            break;
        }
        if lower.len() == 4 && lower.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(y) = lower.parse::<u32>() {
                if (1900..=2099).contains(&y) {
                    break;
                }
            }
        }
        if is_noise_token(&lower) {
            break;
        }
        title_tokens.push(tok.to_string());
        idx += 1;
    }

    // Trim trailing filler words like "in", "the", "full"
    while let Some(last) = title_tokens.last() {
        let l = last.to_ascii_lowercase();
        if matches!(l.as_str(), "in" | "with" | "full" | "hd" | "by" | "from" | "of") {
            title_tokens.pop();
        } else {
            break;
        }
    }

    let title = if title_tokens.is_empty() {
        "Untitled".to_string()
    } else {
        title_tokens.join(" ")
    };

    ParsedMediaMeta {
        title,
        year,
        language,
        imdb_id,
        season,
        episode,
        is_series: season.is_some() && episode.is_some(),
    }
}

fn is_language_token(lower: &str) -> bool {
    matches!(
        lower,
        "malayalam" | "hindi" | "tamil" | "telugu" | "kannada" | "english" | "bengali" | "marathi" | "punjabi"
    )
}

fn strip_delimited(input: &str, open: char, close: char) -> String {
    let mut out = String::with_capacity(input.len());
    let mut depth = 0usize;
    for ch in input.chars() {
        if ch == open {
            depth += 1;
        } else if ch == close && depth > 0 {
            depth -= 1;
        } else if depth == 0 {
            out.push(ch);
        }
    }
    out
}

fn is_noise_token(lower: &str) -> bool {
    matches!(
        lower,
        "movie"
            | "film"
            | "multiple"
            | "multi"
            | "language"
            | "languages"
            | "lang"
            | "dual"
            | "audio"
            | "dubbed"
            | "dub"
            | "sub"
            | "subs"
            | "esub"
            | "esubs"
            | "hindi"
            | "tamil"
            | "telugu"
            | "malayalam"
            | "kannada"
            | "english"
            | "bengali"
            | "marathi"
            | "punjabi"
            | "org"
            | "original"
            | "1080p"
            | "2160p"
            | "720p"
            | "480p"
            | "360p"
            | "4k"
            | "uhd"
            | "fhd"
            | "hdrip"
            | "webrip"
            | "webdl"
            | "bluray"
            | "brrip"
            | "hdtv"
            | "dvdrip"
            | "hdr"
            | "hdr10"
            | "dv"
            | "hevc"
            | "x264"
            | "x265"
            | "h264"
            | "h265"
            | "aac"
            | "ac3"
            | "ddp"
            | "atmos"
            | "amzn"
            | "nf"
            | "dsnp"
            | "sunnxt"
            | "hotstar"
            | "jiohotstar"
            | "jiocinema"
            | "sonyliv"
            | "zee5"
            | "mxplayer"
            | "voot"
            | "airtel"
            | "manoramamax"
            | "primevideo"
            | "mmax"
            | "mkv"
            | "mp4"
    )
}

fn parse_season_episode(lower: &str) -> Option<(u32, u32)> {
    // 1. Standard S01E02 / s1e2
    if let Some(s_idx) = lower.find('s') {
        let rest = &lower[s_idx + 1..];
        if let Some(e_idx) = rest.find('e') {
            let s_part = &rest[..e_idx];
            let e_part = &rest[e_idx + 1..];
            if !s_part.is_empty() && !e_part.is_empty() {
                if let Ok(s) = s_part.parse::<u32>() {
                    let e_digits: String = e_part.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if let Ok(e) = e_digits.parse::<u32>() {
                        return Some((s, e));
                    }
                }
            }
        }
    }
    // 2. Alternate 1x02 format
    if let Some((s_part, e_part)) = lower.split_once('x') {
        if !s_part.is_empty() && !e_part.is_empty() && s_part.chars().all(|c| c.is_ascii_digit()) {
            let e_digits: String = e_part.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let (Ok(s), Ok(e)) = (s_part.parse::<u32>(), e_digits.parse::<u32>()) {
                if s <= 50 && e <= 999 {
                    return Some((s, e));
                }
            }
        }
    }
    // 3. Standalone E01 / Ep05
    if let Some(rest) = lower.strip_prefix("ep").or_else(|| lower.strip_prefix('e')) {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(e) = rest.parse::<u32>() {
                if (1..=999).contains(&e) {
                    return Some((1, e));
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct ResolvedMetadata {
    pub title: String,
    pub year: String,
    pub rating: String,
    pub overview: String,
    pub runtime: Option<String>,
    pub cast: Vec<crate::models::CastMember>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub source: String,
}

/// Title + Year + Language resolver:
/// - When a non-English/regional language is known, query TMDB FIRST (prevents English IMDb collisions).
/// - Otherwise IMDb-first -> TMDB enrich/fallback with hard +-1 year filtering.
pub async fn resolve_imdb_then_tmdb(
    client: &reqwest::Client,
    parsed: &ParsedMediaMeta,
    tmdb_api_key: Option<&str>,
) -> ResolvedMetadata {
    // 0. Regional / explicit language: TMDB-first using Title + Year + Language
    if let Some(key) = tmdb_api_key {
        if let Some(ref lang) = parsed.language {
            if !lang.to_ascii_lowercase().contains("english") {
                if let Some(mut tmdb) = fetch_tmdb_fallback(
                    client,
                    &parsed.title,
                    parsed.year.as_deref(),
                    key,
                    parsed.is_series,
                    Some(lang),
                )
                .await
                {
                    if let Some(tid) = tmdb.tmdb_id {
                        let kind = if parsed.is_series { "tv" } else { "movie" };
                        let (rt, cast_list) = fetch_tmdb_details_and_cast(client, kind, tid, key).await;
                        tmdb.runtime = rt;
                        tmdb.cast = cast_list;
                    }
                    return tmdb;
                }
            }
        }
    }

    // 1. Primary: IMDb public suggestion endpoint (scored by title + year + type)
    if let Some(mut found) = fetch_imdb_suggestion(client, parsed).await {
        // Enrich IMDb's match with TMDB using exact /find/{imdb_id} FIRST (prevents wrong-movie matches like "Hail Mary" -> "Project Hail Mary")
        if let Some(key) = tmdb_api_key {
            let mut matched_by_imdb = false;
            if let Some(ref imdb_id) = found.imdb_id {
                if let Some((tid, kind, tmdb_overview, tmdb_rating, tmdb_backdrop)) =
                    find_tmdb_by_imdb_id(client, imdb_id, key).await
                {
                    matched_by_imdb = true;
                    found.tmdb_id = Some(tid);
                    if !tmdb_overview.trim().is_empty() {
                        found.overview = tmdb_overview;
                    }
                    if !tmdb_rating.is_empty() && tmdb_rating != "NR" {
                        found.rating = tmdb_rating;
                    }
                    if tmdb_backdrop.is_some() {
                        found.backdrop_url = tmdb_backdrop;
                    }
                    let (rt, cast_list) = fetch_tmdb_details_and_cast(client, &kind, tid, key).await;
                    found.runtime = rt;
                    found.cast = cast_list;
                }
            }

            if !matched_by_imdb {
                let needs_overview = found.overview.trim().is_empty()
                    || found.overview.contains("Add TMDB_API_KEY")
                    || found.overview.contains("Streamed directly from your Telegram channel");
                if needs_overview || found.cast.is_empty() || found.runtime.is_none() {
                    if let Some(tmdb) = fetch_tmdb_fallback(client, &found.title, Some(&found.year), key, parsed.is_series, parsed.language.as_deref()).await {
                        if needs_overview && !tmdb.overview.trim().is_empty() {
                            found.overview = tmdb.overview;
                        }
                        if found.rating == "IMDb" || found.rating == "NR" || found.rating.is_empty() {
                            found.rating = tmdb.rating;
                        }
                        found.tmdb_id = tmdb.tmdb_id;
                        if found.backdrop_url.is_none() {
                            found.backdrop_url = tmdb.backdrop_url;
                        }
                    }
                }
                if let Some(tid) = found.tmdb_id {
                    let kind = if parsed.is_series { "tv" } else { "movie" };
                    let (rt, cast_list) = fetch_tmdb_details_and_cast(client, kind, tid, key).await;
                    if found.runtime.is_none() {
                        found.runtime = rt;
                    }
                    if found.cast.is_empty() && !cast_list.is_empty() {
                        found.cast = cast_list;
                    }
                }
            }
        }
        return found;
    }

    // 2. Fallback: TMDB v3 API if key is configured
    if let Some(key) = tmdb_api_key {
        if let Some(found) = fetch_tmdb_fallback(client, &parsed.title, parsed.year.as_deref(), key, parsed.is_series, parsed.language.as_deref()).await {
            return found;
        }
    }

    ResolvedMetadata {
        title: parsed.title.clone(),
        year: parsed.year.clone().unwrap_or_else(|| "2025".to_string()),
        rating: "NR".to_string(),
        overview: String::new(),
        runtime: None,
        cast: Vec::new(),
        imdb_id: parsed.imdb_id.clone(),
        tmdb_id: None,
        poster_url: None,
        backdrop_url: None,
        source: "parsed".to_string(),
    }
}

fn norm_alpha(s: &str) -> String {
    s.trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn fetch_imdb_suggestion(
    client: &reqwest::Client,
    parsed: &ParsedMediaMeta,
) -> Option<ResolvedMetadata> {
    let base = parsed.imdb_id.as_deref().unwrap_or(&parsed.title).trim().to_ascii_lowercase();
    if base.is_empty() {
        return None;
    }
    let query = match &parsed.year {
        Some(y) if parsed.imdb_id.is_none() => format!("{base} {y}"),
        _ => base.clone(),
    };
    let first_char = base.chars().next()?;
    let url = format!(
        "https://v3.sg.media-imdb.com/suggestion/{}/{}.json",
        first_char,
        url_encode(&query.replace(' ', "_"))
    );
    let resp = client.get(&url).send().await.ok()?;
    let json: serde_json::Value = resp.json().await.ok()?;
    let arr = json.get("d")?.as_array()?;

    // Strictly select real titles (IMDb ID starts with "tt") and pick the highest-scoring match
    let target_title = parsed.title.trim().to_ascii_lowercase();
    let target_norm = norm_alpha(&target_title);
    let target_year = parsed.year.as_deref().and_then(|y| y.parse::<i64>().ok());

    let scored = |entry: &&serde_json::Value| -> i64 {
        let mut score: i64 = 0;
        let cand_title = entry.get("l").and_then(|v| v.as_str()).unwrap_or("").to_ascii_lowercase();
        let cand_norm = norm_alpha(&cand_title);
        let cand_year = entry.get("y").and_then(|v| v.as_i64());
        let qid = entry.get("qid").and_then(|v| v.as_str()).unwrap_or("");

        if !cand_norm.is_empty() && cand_norm == target_norm {
            score += 150;
        } else if !target_norm.is_empty() && cand_norm.contains(&target_norm) {
            score += 10;
        }
        let extra_words = cand_title.split_whitespace().count() as i64
            - target_title.split_whitespace().count() as i64;
        if extra_words > 0 {
            score -= extra_words * 30;
        }
        if let (Some(ty), Some(cy)) = (target_year, cand_year) {
            if ty == cy {
                score += 80;
            } else if (ty - cy).abs() > 1 {
                score -= 100;
            }
        }
        if (!parsed.is_series && qid == "movie") || (parsed.is_series && qid == "tvSeries") {
            score += 25;
        }
        score
    };

    let first = arr
        .iter()
        .filter(|entry| {
            let valid_id = entry
                .get("id")
                .and_then(|v| v.as_str())
                .map(|id| id.starts_with("tt"))
                .unwrap_or(false);
            if !valid_id {
                return false;
            }
            // Hard +-1 year filter when year is known and no explicit IMDb ID was supplied
            if parsed.imdb_id.is_none() {
                if let (Some(ty), Some(cy)) = (target_year, entry.get("y").and_then(|v| v.as_i64())) {
                    if (ty - cy).abs() > 1 {
                        return false;
                    }
                }
            }
            true
        })
        .max_by_key(scored)?;

    // Reject loose partial matches (e.g. "Chinatown Connection" for "China Town")
    if parsed.imdb_id.is_none() {
        let cand_norm = norm_alpha(first.get("l").and_then(|v| v.as_str()).unwrap_or(""));
        if target_norm.is_empty() || (cand_norm != target_norm && scored(&first) < 80) {
            return None;
        }
    }
    let id = first.get("id")?.as_str()?.to_string();
    let l = first.get("l")?.as_str()?.to_string();
    let y = first
        .get("y")
        .and_then(|v| v.as_u64())
        .map(|v| v.to_string())
        .unwrap_or_else(|| "2025".to_string());
    let poster = first
        .get("i")
        .and_then(|i| i.get("imageUrl"))
        .and_then(|u| u.as_str())
        .map(|s| s.to_string());

    Some(ResolvedMetadata {
        title: l,
        year: y,
        rating: "IMDb".to_string(),
        overview: String::new(),
        runtime: None,
        cast: Vec::new(),
        imdb_id: Some(id),
        tmdb_id: None,
        poster_url: poster.clone(),
        backdrop_url: poster,
        source: "imdb".to_string(),
    })
}

async fn find_tmdb_by_imdb_id(
    client: &reqwest::Client,
    imdb_id: &str,
    api_key: &str,
) -> Option<(u64, String, String, String, Option<String>)> {
    let is_bearer = api_key.trim().starts_with("eyJ");
    let url = if is_bearer {
        format!("https://api.themoviedb.org/3/find/{imdb_id}?external_source=imdb_id")
    } else {
        format!(
            "https://api.themoviedb.org/3/find/{imdb_id}?api_key={}&external_source=imdb_id",
            api_key.trim()
        )
    };
    let req = if is_bearer {
        client.get(&url).bearer_auth(api_key.trim())
    } else {
        client.get(&url)
    };
    let resp = req.send().await.ok()?;
    let json: serde_json::Value = resp.json().await.ok()?;

    let (entry, kind) = if let Some(m) = json.get("movie_results").and_then(|v| v.as_array()).and_then(|a| a.first()) {
        (m, "movie".to_string())
    } else if let Some(t) = json.get("tv_results").and_then(|v| v.as_array()).and_then(|a| a.first()) {
        (t, "tv".to_string())
    } else {
        return None;
    };

    let tmdb_id = entry.get("id").and_then(|v| v.as_u64())?;
    let overview = entry.get("overview").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let rating = entry
        .get("vote_average")
        .and_then(|v| v.as_f64())
        .filter(|r| *r > 0.0)
        .map(|r| format!("{r:.1}"))
        .unwrap_or_default();
    let backdrop = entry
        .get("backdrop_path")
        .and_then(|v| v.as_str())
        .map(|p| format!("https://image.tmdb.org/t/p/w1280{p}"));
    Some((tmdb_id, kind, overview, rating, backdrop))
}

async fn fetch_tmdb_fallback(
    client: &reqwest::Client,
    title: &str,
    year: Option<&str>,
    api_key: &str,
    is_series: bool,
    language: Option<&str>,
) -> Option<ResolvedMetadata> {
    let is_bearer = api_key.trim().starts_with("eyJ");
    let encoded_title = url_encode(title.trim());
    let mut url = if is_bearer {
        format!("https://api.themoviedb.org/3/search/multi?query={encoded_title}")
    } else {
        format!(
            "https://api.themoviedb.org/3/search/multi?api_key={}&query={encoded_title}",
            api_key.trim()
        )
    };
    if let Some(y) = year {
        url.push_str(&format!("&year={y}"));
    }
    let req = if is_bearer {
        client.get(&url).bearer_auth(api_key.trim())
    } else {
        client.get(&url)
    };
    let resp = req.send().await.ok()?;
    let json: serde_json::Value = resp.json().await.ok()?;
    let results = json.get("results")?.as_array()?;
    let target_norm = norm_alpha(title);
    if target_norm.is_empty() {
        return None;
    }
    let expected_type = if is_series { "tv" } else { "movie" };
    let target_lang = language.map(|l| l.to_ascii_lowercase());

    // Hard +-1 year filter when year is known so a 2026 movie never matches a 2004 release
    let parsed_year_num = year.and_then(|y| y.parse::<i32>().ok());
    let score_item = |item: &&serde_json::Value| -> i32 {
        let mut score: i32 = 0;
        let mt = item.get("media_type").and_then(|v| v.as_str()).unwrap_or("");
        if mt == expected_type {
            score += 40;
        }
        let cand_title = item
            .get("title")
            .or_else(|| item.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let cand_norm = norm_alpha(cand_title);
        if cand_norm == target_norm {
            score += 100;
        } else if cand_norm.contains(&target_norm) || target_norm.contains(&cand_norm) {
            score += 15;
        }
        if let Some(y) = year {
            let ry = item
                .get("release_date")
                .or_else(|| item.get("first_air_date"))
                .and_then(|v| v.as_str())
                .and_then(|s| s.get(..4))
                .unwrap_or("");
            if ry == y {
                score += 35;
            }
        }
        if let Some(ref lang) = target_lang {
            let ol = item.get("original_language").and_then(|v| v.as_str()).unwrap_or("");
            if (lang.contains("malayalam") && ol == "ml")
                || (lang.contains("tamil") && ol == "ta")
                || (lang.contains("hindi") && ol == "hi")
                || (lang.contains("telugu") && ol == "te")
                || (lang.contains("kannada") && ol == "kn")
                || (lang.contains("english") && ol == "en")
            {
                score += 80;
            }
        }
        score
    };

    let first = results
        .iter()
        .filter(|item| {
            let mt = item.get("media_type").and_then(|v| v.as_str()).unwrap_or("");
            if mt != "movie" && mt != "tv" {
                return false;
            }
            if let Some(py) = parsed_year_num {
                let ry = item
                    .get("release_date")
                    .or_else(|| item.get("first_air_date"))
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.get(..4))
                    .and_then(|s| s.parse::<i32>().ok());
                if let Some(ry_num) = ry {
                    if (ry_num - py).abs() > 1 {
                        return false;
                    }
                }
            }
            true
        })
        .max_by_key(score_item)?;

    // Reject weak/unrelated fallback matches that merely share a release year or type
    let best_title_norm = norm_alpha(
        first
            .get("title")
            .or_else(|| first.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or(""),
    );
    if best_title_norm != target_norm && score_item(&first) < 90 {
        return None;
    }
    let tmdb_id = first.get("id").and_then(|v| v.as_u64());
    let resolved_title = first
        .get("title")
        .or_else(|| first.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or(title)
        .to_string();
    let release = first
        .get("release_date")
        .or_else(|| first.get("first_air_date"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.get(..4))
        .unwrap_or("2025")
        .to_string();
    let overview = first
        .get("overview")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let poster = first
        .get("poster_path")
        .and_then(|v| v.as_str())
        .map(|p| format!("https://image.tmdb.org/t/p/w500{p}"));
    let backdrop = first
        .get("backdrop_path")
        .and_then(|v| v.as_str())
        .map(|p| format!("https://image.tmdb.org/t/p/w1280{p}"));

    Some(ResolvedMetadata {
        title: resolved_title,
        year: release,
        rating: first
            .get("vote_average")
            .and_then(|v| v.as_f64())
            .map(|r| format!("{r:.1}"))
            .unwrap_or_else(|| "TMDB".to_string()),
        overview,
        runtime: None,
        cast: Vec::new(),
        imdb_id: None,
        tmdb_id,
        poster_url: poster,
        backdrop_url: backdrop,
        source: "tmdb".to_string(),
    })
}

#[derive(Debug, Clone)]
pub struct TmdbEpisodeMeta {
    pub title: String,
    pub overview: Option<String>,
    pub thumbnail_url: Option<String>,
    pub air_date: Option<String>,
}

/// Fetches full episode metadata (title, overview, still thumbnail, air date) for a TV season from TMDB.
pub async fn fetch_tmdb_season_details(
    client: &reqwest::Client,
    tmdb_id: u64,
    season: u32,
    api_key: &str,
) -> std::collections::HashMap<u32, TmdbEpisodeMeta> {
    let mut map = std::collections::HashMap::new();
    let is_bearer = api_key.trim().starts_with("eyJ");
    let url = if is_bearer {
        format!("https://api.themoviedb.org/3/tv/{tmdb_id}/season/{season}")
    } else {
        format!(
            "https://api.themoviedb.org/3/tv/{tmdb_id}/season/{season}?api_key={}",
            api_key.trim()
        )
    };
    let req = if is_bearer {
        client.get(&url).bearer_auth(api_key.trim())
    } else {
        client.get(&url)
    };
    let Ok(resp) = req.send().await else {
        return map;
    };
    let Ok(json) = resp.json::<serde_json::Value>().await else {
        return map;
    };
    if let Some(arr) = json.get("episodes").and_then(|v| v.as_array()) {
        for ep in arr {
            if let Some(num) = ep.get("episode_number").and_then(|v| v.as_u64()) {
                let title = ep
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("Episode {num}"));
                let overview = ep
                    .get("overview")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let thumbnail_url = ep
                    .get("still_path")
                    .and_then(|v| v.as_str())
                    .map(|p| format!("https://image.tmdb.org/t/p/w500{p}"));
                let air_date = ep
                    .get("air_date")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                map.insert(
                    num as u32,
                    TmdbEpisodeMeta {
                        title,
                        overview,
                        thumbnail_url,
                        air_date,
                    },
                );
            }
        }
    }
    map
}

/// Fetches all real episode titles for a TV season from TMDB (`GET /3/tv/{id}/season/{season}`).
pub async fn fetch_tmdb_season_titles(
    client: &reqwest::Client,
    tmdb_id: u64,
    season: u32,
    api_key: &str,
) -> std::collections::HashMap<u32, String> {
    let mut map = std::collections::HashMap::new();
    let is_bearer = api_key.trim().starts_with("eyJ");
    let url = if is_bearer {
        format!("https://api.themoviedb.org/3/tv/{tmdb_id}/season/{season}")
    } else {
        format!(
            "https://api.themoviedb.org/3/tv/{tmdb_id}/season/{season}?api_key={}",
            api_key.trim()
        )
    };
    let req = if is_bearer {
        client.get(&url).bearer_auth(api_key.trim())
    } else {
        client.get(&url)
    };
    let Ok(resp) = req.send().await else {
        return map;
    };
    let Ok(json) = resp.json::<serde_json::Value>().await else {
        return map;
    };
    if let Some(arr) = json.get("episodes").and_then(|v| v.as_array()) {
        for ep in arr {
            if let (Some(num), Some(name)) = (
                ep.get("episode_number").and_then(|v| v.as_u64()),
                ep.get("name").and_then(|v| v.as_str()),
            ) {
                if !name.trim().is_empty() {
                    map.insert(num as u32, name.trim().to_string());
                }
            }
        }
    }
    map
}

/// Directly fetches an exact TMDB movie or TV series by its numeric TMDB ID.
pub async fn fetch_tmdb_by_id(
    client: &reqwest::Client,
    kind: &str,
    tmdb_id: u64,
    api_key: &str,
) -> Option<ResolvedMetadata> {
    let is_bearer = api_key.trim().starts_with("eyJ");
    let url = if is_bearer {
        format!("https://api.themoviedb.org/3/{kind}/{tmdb_id}?append_to_response=credits")
    } else {
        format!(
            "https://api.themoviedb.org/3/{kind}/{tmdb_id}?api_key={}&append_to_response=credits",
            api_key.trim()
        )
    };
    let req = if is_bearer {
        client.get(&url).bearer_auth(api_key.trim())
    } else {
        client.get(&url)
    };
    let resp = req.send().await.ok()?;
    let json: serde_json::Value = resp.json().await.ok()?;
    if json.get("id").is_none() {
        return None;
    }

    let title = json
        .get("title")
        .or_else(|| json.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let year = json
        .get("release_date")
        .or_else(|| json.get("first_air_date"))
        .and_then(|v| v.as_str())
        .and_then(|s| s.get(..4))
        .unwrap_or("2025")
        .to_string();
    let rating = json
        .get("vote_average")
        .and_then(|v| v.as_f64())
        .filter(|r| *r > 0.0)
        .map(|r| format!("{r:.1}"))
        .unwrap_or_else(|| "NR".to_string());
    let overview = json
        .get("overview")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let poster_url = json
        .get("poster_path")
        .and_then(|v| v.as_str())
        .map(|p| format!("https://image.tmdb.org/t/p/w780{p}"));
    let backdrop_url = json
        .get("backdrop_path")
        .and_then(|v| v.as_str())
        .map(|p| format!("https://image.tmdb.org/t/p/w1280{p}"));
    let (runtime, cast) = fetch_tmdb_details_and_cast(client, kind, tmdb_id, api_key).await;

    Some(ResolvedMetadata {
        title,
        year,
        rating,
        overview,
        runtime,
        cast,
        imdb_id: json.get("imdb_id").and_then(|v| v.as_str()).map(|s| s.to_string()),
        tmdb_id: Some(tmdb_id),
        poster_url,
        backdrop_url,
        source: "tmdb_override".to_string(),
    })
}

/// Fetches the primary streaming/watch provider (name + w92 logo URL) for a region (e.g. "US" or "IN") from TMDB.
/// Set `flatrate_only = true` to avoid rent/buy store icons like Google Play Movies.
pub async fn fetch_tmdb_watch_provider(
    client: &reqwest::Client,
    kind: &str,
    tmdb_id: u64,
    region: &str,
    api_key: &str,
    flatrate_only: bool,
) -> Option<(String, String)> {
    let is_bearer = api_key.trim().starts_with("eyJ");
    let url = if is_bearer {
        format!("https://api.themoviedb.org/3/{kind}/{tmdb_id}/watch/providers")
    } else {
        format!(
            "https://api.themoviedb.org/3/{kind}/{tmdb_id}/watch/providers?api_key={}",
            api_key.trim()
        )
    };
    let req = if is_bearer {
        client.get(&url).bearer_auth(api_key.trim())
    } else {
        client.get(&url)
    };
    let json: serde_json::Value = req.send().await.ok()?.json().await.ok()?;
    let reg = json.get("results")?.get(region)?;
    let buckets: &[&str] = if flatrate_only {
        &["flatrate"]
    } else {
        &["flatrate", "rent", "buy"]
    };
    for bucket in buckets {
        if let Some(arr) = reg.get(*bucket).and_then(|v| v.as_array()) {
            // Prefer standalone primary network logos (e.g. "Max", "Apple TV+", "Netflix") over combined "... Channel" badges
            let pick = arr
                .iter()
                .find(|entry| {
                    let n = entry.get("provider_name").and_then(|v| v.as_str()).unwrap_or("");
                    !n.contains("Channel") && !n.contains("with Ads")
                })
                .or_else(|| arr.first());
            if let Some(first) = pick {
                let name = first.get("provider_name").and_then(|v| v.as_str())?;
                let logo = first.get("logo_path").and_then(|v| v.as_str())?;
                if !name.is_empty() && !logo.is_empty() {
                    return Some((name.to_string(), format!("https://image.tmdb.org/t/p/w92{logo}")));
                }
            }
        }
    }
    None
}

/// Fetches up to 2 real TMDB genre names (e.g. ["Comedy", "Action"]) for a movie or TV series.
pub async fn fetch_tmdb_genres(
    client: &reqwest::Client,
    kind: &str,
    tmdb_id: u64,
    api_key: &str,
) -> Vec<String> {
    let is_bearer = api_key.trim().starts_with("eyJ");
    let url = if is_bearer {
        format!("https://api.themoviedb.org/3/{kind}/{tmdb_id}")
    } else {
        format!(
            "https://api.themoviedb.org/3/{kind}/{tmdb_id}?api_key={}",
            api_key.trim()
        )
    };
    let req = if is_bearer {
        client.get(&url).bearer_auth(api_key.trim())
    } else {
        client.get(&url)
    };
    let Ok(resp) = req.send().await else {
        return Vec::new();
    };
    let Ok(json) = resp.json::<serde_json::Value>().await else {
        return Vec::new();
    };
    json.get("genres")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|g| g.get("name").and_then(|n| n.as_str()))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .take(2)
                .collect()
        })
        .unwrap_or_default()
}

async fn fetch_tmdb_details_and_cast(
    client: &reqwest::Client,
    kind: &str,
    tmdb_id: u64,
    api_key: &str,
) -> (Option<String>, Vec<crate::models::CastMember>) {
    let is_bearer = api_key.trim().starts_with("eyJ");
    let url = if is_bearer {
        format!("https://api.themoviedb.org/3/{kind}/{tmdb_id}?append_to_response=credits")
    } else {
        format!(
            "https://api.themoviedb.org/3/{kind}/{tmdb_id}?api_key={}&append_to_response=credits",
            api_key.trim()
        )
    };
    let req = if is_bearer {
        client.get(&url).bearer_auth(api_key.trim())
    } else {
        client.get(&url)
    };
    let Ok(resp) = req.send().await else {
        return (None, Vec::new());
    };
    let Ok(json) = resp.json::<serde_json::Value>().await else {
        return (None, Vec::new());
    };

    let runtime = if kind == "movie" {
        json.get("runtime").and_then(|v| v.as_u64()).map(|m| {
            if m >= 60 {
                format!("{} hr {} min", m / 60, m % 60)
            } else {
                format!("{m} min")
            }
        })
    } else {
        json.get("episode_run_time")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_u64())
            .or_else(|| json.get("last_episode_to_air").and_then(|e| e.get("runtime")).and_then(|v| v.as_u64()))
            .or_else(|| json.get("next_episode_to_air").and_then(|e| e.get("runtime")).and_then(|v| v.as_u64()))
            .map(|m| format!("{m} min"))
    };

    let mut cast = Vec::new();
    if let Some(arr) = json.get("credits").and_then(|c| c.get("cast")).and_then(|v| v.as_array()) {
        for member in arr.iter().take(10) {
            let Some(name) = member.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let role = member
                .get("character")
                .and_then(|v| v.as_str())
                .unwrap_or("Cast")
                .to_string();
            let profile_url = member
                .get("profile_path")
                .and_then(|v| v.as_str())
                .map(|p| format!("https://image.tmdb.org/t/p/w185{p}"));
            cast.push(crate::models::CastMember {
                name: name.to_string(),
                role,
                profile_url,
            });
        }
    }
    (runtime, cast)
}

/// Formats bytes as a crisp human-readable label (e.g. "1.8 GB", "950 MB").
pub fn format_file_size(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else {
        format!("{:.0} MB", (b / MB).max(1.0))
    }
}

/// Higher rank sorts first (4K -> 1080p -> 720p -> 480p -> SD).
pub fn quality_rank(quality: &str) -> u8 {
    match quality.to_ascii_lowercase().as_str() {
        "4k" | "2160p" | "uhd" => 5,
        "1080p" | "fhd" => 4,
        "720p" | "hd" => 3,
        "480p" => 2,
        "360p" => 1,
        _ => 0,
    }
}

/// Parses resolution, codec/HDR tags, and size from a Telegram filename/caption.
pub fn parse_stream_variant(
    raw_name: &str,
    file_size: u64,
    chat_id: i64,
    message_id: i64,
    stream_url: String,
) -> crate::models::StreamVariant {
    let lower = raw_name.to_ascii_lowercase();
    let quality = if lower.contains("2160p") || lower.contains("4k") || lower.contains("uhd") {
        "4K"
    } else if lower.contains("1080p") || lower.contains("fhd") {
        "1080p"
    } else if lower.contains("720p") {
        "720p"
    } else if lower.contains("480p") {
        "480p"
    } else if lower.contains("360p") {
        "360p"
    } else {
        "HD"
    }
    .to_string();

    let mut tags: Vec<&str> = Vec::new();
    if lower.contains("bluray") || lower.contains("blu-ray") || lower.contains("bdrip") || lower.contains("remux") {
        tags.push("BluRay");
    } else if lower.contains("web-dl") || lower.contains("webdl") || lower.contains("web.dl") {
        tags.push("WEB-DL");
    } else if lower.contains("webrip") || lower.contains("hdrip") {
        tags.push("WEBRip");
    }
    if lower.contains("dovi") || lower.contains("dolby.vision") || lower.contains("dolby vision") || lower.contains(".dv.") || lower.contains(" dv ") {
        tags.push("DV");
    }
    if lower.contains("hdr10+") {
        tags.push("HDR10+");
    } else if lower.contains("hdr10") || lower.contains("hdr") {
        tags.push("HDR");
    }
    if lower.contains("hevc") || lower.contains("x265") || lower.contains("h265") || lower.contains("h.265") {
        tags.push("HEVC");
    } else if lower.contains("x264") || lower.contains("h264") || lower.contains("h.264") || lower.contains("avc") {
        tags.push("x264");
    } else if lower.contains("av1") {
        tags.push("AV1");
    }
    if lower.contains("atmos") {
        tags.push("Atmos");
    } else if lower.contains("truehd") {
        tags.push("TrueHD");
    } else if lower.contains("ddp") || lower.contains("dd+") || lower.contains("eac3") || lower.contains("e-ac3") {
        tags.push("DD+");
    } else if lower.contains("dts") {
        tags.push("DTS");
    } else if lower.contains("ac3") || lower.contains("dd5") {
        tags.push("AC3");
    } else if lower.contains("aac") {
        tags.push("AAC");
    }
    if lower.contains("7.1") {
        tags.push("7.1");
    } else if lower.contains("5.1") {
        tags.push("5.1");
    }
    if lower.contains("esub") || lower.contains("msub") || lower.contains("sub") {
        tags.push("ESub");
    }
    if lower.contains("mkv") || lower.ends_with(".mkv") {
        tags.push("MKV");
    } else if lower.contains("mp4") || lower.ends_with(".mp4") {
        tags.push("MP4");
    }

    crate::models::StreamVariant {
        quality,
        codec: tags.join(" · "),
        file_size,
        file_size_label: format_file_size(file_size),
        file_name: raw_name.trim().to_string(),
        chat_id,
        message_id,
        stream_url,
    }
}

/// Inserts or updates a variant deduplicated by message_id, sorted highest quality then largest size.
pub fn merge_variant(variants: &mut Vec<crate::models::StreamVariant>, incoming: crate::models::StreamVariant) {
    if let Some(existing) = variants.iter_mut().find(|v| v.message_id == incoming.message_id) {
        *existing = incoming;
    } else {
        variants.push(incoming);
    }
    variants.sort_by(|a, b| {
        quality_rank(&b.quality)
            .cmp(&quality_rank(&a.quality))
            .then_with(|| b.file_size.cmp(&a.file_size))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_movie_and_imdb_id() {
        let m = parse_media_meta("Severance.2025.tt11280740.1080p.WEB-DL.mkv");
        assert_eq!(m.title, "Severance");
        assert_eq!(m.year.as_deref(), Some("2025"));
        assert_eq!(m.imdb_id.as_deref(), Some("tt11280740"));
        assert!(!m.is_series);
    }

    #[test]
    fn parses_series_episode() {
        let m = parse_media_meta("Silo.S02E03.1080p.mkv");
        assert_eq!(m.title, "Silo");
        assert_eq!(m.season, Some(2));
        assert_eq!(m.episode, Some(3));
        assert!(m.is_series);
    }

    #[test]
    fn strips_telegram_language_and_release_noise() {
        let m = parse_media_meta("Madagascar 3: Europe's Most Wanted Movie in Multiple Language T");
        assert_eq!(m.title, "Madagascar 3: Europe's Most Wanted");
        assert!(!m.is_series);
    }

    #[test]
    fn extracts_title_year_and_language() {
        let m = parse_media_meta("Hail.Marry.2026.Malayalam.1080p.WEB-DL.mkv");
        assert_eq!(m.title, "Hail Marry");
        assert_eq!(m.year.as_deref(), Some("2026"));
        assert_eq!(m.language.as_deref(), Some("malayalam"));
        assert!(!m.is_series);
    }

    #[test]
    fn parses_season_episode_word_and_alternate_formats() {
        let m1 = parse_media_meta("Pluribus Season 1 Episode 2 1080p WEB-DL.mkv");
        assert_eq!(m1.title, "Pluribus");
        assert_eq!(m1.season, Some(1));
        assert_eq!(m1.episode, Some(2));
        assert!(m1.is_series);

        let m2 = parse_media_meta("Dark.1x04.720p.mkv");
        assert_eq!(m2.title, "Dark");
        assert_eq!(m2.season, Some(1));
        assert_eq!(m2.episode, Some(4));
        assert!(m2.is_series);

        let m3 = parse_media_meta("Severance Ep 05 1080p.mkv");
        assert_eq!(m3.title, "Severance");
        assert_eq!(m3.season, Some(1));
        assert_eq!(m3.episode, Some(5));
        assert!(m3.is_series);
    }
}

/// Generates a canonical, collision-resistant catalog ID shared by webhook and reindex paths.
pub fn canonical_item_id(
    is_series: bool,
    title: &str,
    year: Option<&str>,
    imdb_id: Option<&str>,
    chat_id: i64,
    message_id: i64,
) -> String {
    if let Some(imdb) = imdb_id.map(str::trim).filter(|s| !s.is_empty()) {
        return imdb.to_ascii_lowercase();
    }
    let slug: String = title
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .split('_')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("_");
    if slug.is_empty() {
        return format!("tg_{chat_id}_{message_id}");
    }
    let prefix = if is_series { "series" } else { "movie" };
    match year.map(str::trim).filter(|s| !s.is_empty()) {
        Some(y) if !is_series => format!("{prefix}_{slug}_{y}"),
        _ => format!("{prefix}_{slug}"),
    }
}
