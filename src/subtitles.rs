use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleTrack {
    pub id: String,
    pub lang: String,
    pub url: String,
    pub source: String,
}

/// Fetches free subtitles using the OpenSubtitles v3 public API (zero API key required),
/// widely used in open-source Jellyfin / Stremio subtitle ecosystems.
pub async fn fetch_free_subtitles(
    client: &reqwest::Client,
    imdb_id: &str,
    season: Option<u32>,
    episode: Option<u32>,
) -> Vec<SubtitleTrack> {
    let url = match (season, episode) {
        (Some(s), Some(e)) => format!(
            "https://opensubtitles-v3.strem.io/subtitles/series/{imdb_id}:{s}:{e}.json"
        ),
        _ => format!("https://opensubtitles-v3.strem.io/subtitles/movie/{imdb_id}.json"),
    };

    let Ok(resp) = client.get(&url).send().await else {
        return Vec::new();
    };
    let Ok(json) = resp.json::<serde_json::Value>().await else {
        return Vec::new();
    };
    let Some(arr) = json.get("subtitles").and_then(|v| v.as_array()) else {
        return Vec::new();
    };

    arr.iter()
        .filter_map(|item| {
            let sub_url = item.get("url")?.as_str()?.to_string();
            let lang = item
                .get("lang")
                .and_then(|v| v.as_str())
                .unwrap_or("en")
                .to_string();
            let id = item
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or(&lang)
                .to_string();
            Some(SubtitleTrack {
                id,
                lang,
                url: sub_url,
                source: "opensubtitles-v3".to_string(),
            })
        })
        .take(25)
        .collect()
}
