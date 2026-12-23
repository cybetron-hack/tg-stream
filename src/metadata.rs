use serde::{Deserialize, Serialize};

/// Parsed media identity before IMDb/TMDB lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedMediaMeta {
    pub title: String,
    pub year: Option<String>,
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

/// Simple, deterministic filename parser preserving title, year, SxxEyy, and IMDb ID.
pub fn parse_media_meta(raw_name: &str) -> ParsedMediaMeta {
    let imdb_id = extract_imdb_id(raw_name);
    let cleaned = raw_name
        .replace(['.', '_', '-'], " ")
        .trim()
        .to_string();

    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    let mut title_tokens = Vec::new();
    let mut year: Option<String> = None;
    let mut season: Option<u32> = None;
    let mut episode: Option<u32> = None;

    for tok in tokens {
        let lower = tok.to_ascii_lowercase();
        if let Some((s, e)) = parse_season_episode(&lower) {
            season = Some(s);
            episode = Some(e);
            break;
        }
        if tok.len() == 4 && tok.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(y) = tok.parse::<u32>() {
                if (1900..=2099).contains(&y) {
                    year = Some(tok.to_string());
                    break;
                }
            }
        }
        if matches!(
            lower.as_str(),
            "1080p" | "2160p" | "720p" | "480p" | "4k" | "hdr" | "webrip" | "bluray" | "x264" | "x265" | "hevc" | "mkv" | "mp4"
        ) {
            break;
        }
        title_tokens.push(tok);
    }

    let title = if title_tokens.is_empty() {
        "Untitled".to_string()
    } else {
        title_tokens.join(" ")
    };

    ParsedMediaMeta {
        title,
        year,
        imdb_id,
        season,
        episode,
        is_series: season.is_some() && episode.is_some(),
    }
}

fn parse_season_episode(lower: &str) -> Option<(u32, u32)> {
    let s_idx = lower.find('s')?;
    let rest = &lower[s_idx + 1..];
    let e_idx = rest.find('e')?;
    let s_part = &rest[..e_idx];
    let e_part = &rest[e_idx + 1..];
    if s_part.is_empty() || e_part.is_empty() {
        return None;
    }
    let s = s_part.parse::<u32>().ok()?;
    let e_digits: String = e_part.chars().take_while(|c| c.is_ascii_digit()).collect();
    let e = e_digits.parse::<u32>().ok()?;
    Some((s, e))
}

#[derive(Debug, Clone)]
pub struct ResolvedMetadata {
    pub title: String,
    pub year: String,
    pub rating: String,
    pub overview: String,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub source: String,
}

/// IMDb-first -> TMDB fallback metadata resolver.
pub async fn resolve_imdb_then_tmdb(
    client: &reqwest::Client,
    parsed: &ParsedMediaMeta,
    tmdb_api_key: Option<&str>,
) -> ResolvedMetadata {
    // 1. Primary: IMDb public suggestion endpoint (fast, zero API key required)
    if let Some(found) = fetch_imdb_suggestion(client, &parsed.title, parsed.imdb_id.as_deref()).await {
        return found;
    }

    // 2. Fallback: TMDB v3 API if key is configured
    if let Some(key) = tmdb_api_key {
        if let Some(found) = fetch_tmdb_fallback(client, &parsed.title, parsed.year.as_deref(), key).await {
            return found;
        }
    }

    ResolvedMetadata {
        title: parsed.title.clone(),
        year: parsed.year.clone().unwrap_or_else(|| "2025".to_string()),
        rating: "NR".to_string(),
        overview: String::new(),
        imdb_id: parsed.imdb_id.clone(),
        tmdb_id: None,
        poster_url: None,
        backdrop_url: None,
        source: "parsed".to_string(),
    }
}

async fn fetch_imdb_suggestion(
    client: &reqwest::Client,
    title: &str,
    imdb_id: Option<&str>,
) -> Option<ResolvedMetadata> {
    let query = imdb_id.unwrap_or(title).trim().to_ascii_lowercase();
    if query.is_empty() {
        return None;
    }
    let first_char = query.chars().next()?;
    let url = format!(
        "https://v3.sg.media-imdb.com/suggestion/{}/{}.json",
        first_char,
        query.replace(' ', "_")
    );
    let resp = client.get(&url).send().await.ok()?;
    let json: serde_json::Value = resp.json().await.ok()?;
    let first = json.get("d")?.as_array()?.first()?;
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
        imdb_id: Some(id),
        tmdb_id: None,
        poster_url: poster.clone(),
        backdrop_url: poster,
        source: "imdb".to_string(),
    })
}

async fn fetch_tmdb_fallback(
    client: &reqwest::Client,
    title: &str,
    year: Option<&str>,
    api_key: &str,
) -> Option<ResolvedMetadata> {
    let mut url = format!(
        "https://api.themoviedb.org/3/search/multi?api_key={}&query={}",
        api_key,
        title.replace(' ', "%20")
    );
    if let Some(y) = year {
        url.push_str(&format!("&year={y}"));
    }
    let resp = client.get(&url).send().await.ok()?;
    let json: serde_json::Value = resp.json().await.ok()?;
    let first = json.get("results")?.as_array()?.first()?;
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
        imdb_id: None,
        tmdb_id,
        poster_url: poster,
        backdrop_url: backdrop,
        source: "tmdb".to_string(),
    })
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
}
