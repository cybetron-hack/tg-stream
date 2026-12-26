use crate::models::{UpcomingItem, WatchProvider};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

const CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60); // 6 hours

#[derive(Clone, Default)]
pub struct UpcomingCache {
    inner: Arc<RwLock<Option<(Instant, Vec<UpcomingItem>)>>>,
}

fn genre_name(id: u64) -> Option<&'static str> {
    Some(match id {
        28 => "Action",
        12 => "Adventure",
        16 => "Animation",
        35 => "Comedy",
        80 => "Crime",
        99 => "Documentary",
        18 => "Drama",
        10751 => "Family",
        14 => "Fantasy",
        36 => "History",
        27 => "Horror",
        10402 => "Music",
        9648 => "Mystery",
        10749 => "Romance",
        878 | 10765 => "Sci-Fi",
        53 => "Thriller",
        10752 | 10768 => "War",
        37 => "Western",
        10759 => "Action",
        _ => return None,
    })
}

fn tmdb_get(client: &reqwest::Client, url: &str, api_key: &str) -> reqwest::RequestBuilder {
    let key = api_key.trim();
    if key.starts_with("eyJ") {
        client.get(url).bearer_auth(key)
    } else {
        let sep = if url.contains('?') { '&' } else { '?' };
        client.get(format!("{url}{sep}api_key={key}"))
    }
}

/// Today's UTC date formatted as YYYY-MM-DD without pulling in chrono.
fn today_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let days = secs.div_euclid(86_400);
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}")
}

async fn fetch_watch_providers(
    client: &reqwest::Client,
    kind: &str,
    tmdb_id: u64,
    region: &str,
    api_key: &str,
) -> (bool, Vec<WatchProvider>) {
    let url = format!("https://api.themoviedb.org/3/{kind}/{tmdb_id}/watch/providers");
    let Ok(resp) = tmdb_get(client, &url, api_key).send().await else {
        return (false, Vec::new());
    };
    let Ok(json) = resp.json::<serde_json::Value>().await else {
        return (false, Vec::new());
    };
    let Some(reg) = json.get("results").and_then(|r| r.get(region)) else {
        return (false, Vec::new());
    };
    let flatrate = reg.get("flatrate").and_then(|v| v.as_array());
    let has_flatrate = flatrate.map(|a| !a.is_empty()).unwrap_or(false);

    let mut providers = Vec::new();
    let mut seen = HashMap::<String, ()>::new();
    for bucket in ["flatrate", "rent", "buy"] {
        if let Some(arr) = reg.get(bucket).and_then(|v| v.as_array()) {
            for entry in arr {
                let Some(name) = entry.get("provider_name").and_then(|v| v.as_str()) else {
                    continue;
                };
                if name.contains("Channel") || name.contains("with Ads") {
                    continue;
                }
                let Some(logo) = entry.get("logo_path").and_then(|v| v.as_str()) else {
                    continue;
                };
                if seen.insert(name.to_string(), ()).is_none() {
                    providers.push(WatchProvider {
                        name: name.to_string(),
                        logo_url: format!("https://image.tmdb.org/t/p/w92{logo}"),
                    });
                }
                if providers.len() >= 3 {
                    break;
                }
            }
        }
        if !providers.is_empty() {
            break;
        }
    }
    (has_flatrate, providers)
}

async fn fetch_tv_network(
    client: &reqwest::Client,
    tmdb_id: u64,
    api_key: &str,
) -> Vec<WatchProvider> {
    let url = format!("https://api.themoviedb.org/3/tv/{tmdb_id}");
    let Ok(resp) = tmdb_get(client, &url, api_key).send().await else {
        return Vec::new();
    };
    let Ok(json) = resp.json::<serde_json::Value>().await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(arr) = json.get("networks").and_then(|v| v.as_array()) {
        for entry in arr {
            let Some(name) = entry.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(logo) = entry.get("logo_path").and_then(|v| v.as_str()) else {
                continue;
            };
            if !name.is_empty() && !logo.is_empty() {
                out.push(WatchProvider {
                    name: name.to_string(),
                    logo_url: format!("https://image.tmdb.org/t/p/w92{logo}"),
                });
            }
            if out.len() >= 2 {
                break;
            }
        }
    }
    out
}

impl UpcomingCache {
    pub async fn get_or_fetch(
        &self,
        client: &reqwest::Client,
        api_key: &str,
        region: &str,
    ) -> Vec<UpcomingItem> {
        if let Some((fetched_at, cached)) = self.inner.read().await.as_ref() {
            if fetched_at.elapsed() < CACHE_TTL && !cached.is_empty() {
                return cached.clone();
            }
        }

        let today = today_iso();
        let queries = vec![
            ("movie", 10usize, format!("https://api.themoviedb.org/3/discover/movie?primary_release_date.gte={today}&sort_by=popularity.desc&with_original_language=en&page=1")),
            ("tv",    6usize,  format!("https://api.themoviedb.org/3/discover/tv?first_air_date.gte={today}&sort_by=popularity.desc&with_original_language=en&page=1")),
            ("movie", 8usize,  format!("https://api.themoviedb.org/3/discover/movie?primary_release_date.gte={today}&sort_by=popularity.desc&with_original_language=ml&page=1")),
            ("tv",    4usize,  format!("https://api.themoviedb.org/3/discover/tv?first_air_date.gte={today}&sort_by=popularity.desc&with_original_language=ml&page=1")),
            ("movie", 6usize,  format!("https://api.themoviedb.org/3/discover/movie?primary_release_date.gte={today}&sort_by=popularity.desc&with_original_language=hi&page=1")),
            ("movie", 6usize,  format!("https://api.themoviedb.org/3/discover/movie?primary_release_date.gte={today}&sort_by=popularity.desc&with_original_language=ta&page=1")),
            ("movie", 6usize,  format!("https://api.themoviedb.org/3/discover/movie?primary_release_date.gte={today}&sort_by=popularity.desc&with_original_language=te&page=1")),
        ];

        let mut seen_ids = HashMap::<String, ()>::new();
        let mut candidates = Vec::<UpcomingItem>::new();
        for (kind, limit, url) in queries {
            let Ok(resp) = tmdb_get(client, &url, api_key).send().await else {
                continue;
            };
            let Ok(json) = resp.json::<serde_json::Value>().await else {
                continue;
            };
            let Some(results) = json.get("results").and_then(|v| v.as_array()) else {
                continue;
            };
            let mut added = 0usize;
            for item in results {
                if added >= limit {
                    break;
                }
                let Some(tmdb_id) = item.get("id").and_then(|v| v.as_u64()) else {
                    continue;
                };
                let uid = format!("upcoming_{kind}_{tmdb_id}");
                if seen_ids.insert(uid.clone(), ()).is_some() {
                    continue;
                }
                let title = item
                    .get("title")
                    .or_else(|| item.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if title.is_empty() {
                    continue;
                }
                let poster_url = item
                    .get("poster_path")
                    .and_then(|v| v.as_str())
                    .map(|p| format!("https://image.tmdb.org/t/p/w500{p}"));
                if poster_url.is_none() {
                    continue;
                }
                let backdrop_url = item
                    .get("backdrop_path")
                    .and_then(|v| v.as_str())
                    .map(|p| format!("https://image.tmdb.org/t/p/w1280{p}"));
                let overview = item
                    .get("overview")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let release_date = item
                    .get("release_date")
                    .or_else(|| item.get("first_air_date"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let language = item
                    .get("original_language")
                    .and_then(|v| v.as_str())
                    .unwrap_or("en")
                    .to_string();
                let popularity = item
                    .get("popularity")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                let genres = item
                    .get("genre_ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|g| g.as_u64().and_then(genre_name))
                            .map(|s| s.to_string())
                            .take(2)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();

                candidates.push(UpcomingItem {
                    id: uid,
                    tmdb_id,
                    kind: kind.to_string(),
                    title,
                    overview,
                    release_date,
                    region: region.to_string(),
                    language,
                    genres,
                    poster_url,
                    backdrop_url,
                    popularity,
                    providers: Vec::new(),
                });
                added += 1;
            }
        }

        // Strict OTT exclusion: drop anything already streaming on flatrate OTT in `region`
        let mut final_items = Vec::new();
        for mut item in candidates {
            let (already_streaming, mut providers) =
                fetch_watch_providers(client, &item.kind, item.tmdb_id, region, api_key).await;
            if already_streaming {
                continue;
            }
            // For unreleased TV series, TMDB stores the streaming network (JioHotstar, Netflix, Apple TV+, Max, etc.) in `networks[]`
            if providers.is_empty() && item.kind == "tv" {
                providers = fetch_tv_network(client, item.tmdb_id, api_key).await;
            }
            item.providers = providers;
            final_items.push(item);
        }

        final_items.sort_by(|a, b| {
            b.popularity
                .partial_cmp(&a.popularity)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        final_items.truncate(45);

        if !final_items.is_empty() {
            *self.inner.write().await = Some((Instant::now(), final_items.clone()));
        }
        final_items
    }
}
