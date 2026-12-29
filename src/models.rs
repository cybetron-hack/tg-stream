use serde::{Deserialize, Serialize};

fn default_season() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamVariant {
    pub quality: String,         // e.g. "4K", "1080p", "720p", "480p", "SD"
    #[serde(default)]
    pub codec: String,           // e.g. "DV · HDR · HEVC", "x265", "x264"
    #[serde(default)]
    pub file_size: u64,          // bytes
    #[serde(default)]
    pub file_size_label: String, // e.g. "1.8 GB", "950 MB"
    #[serde(default)]
    pub file_name: String,       // exact Telegram filename e.g. "Cosmic.Samson.2026.1080p.WEB-DL.mkv"
    pub chat_id: i64,
    pub message_id: i64,
    pub stream_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpisodeItem {
    #[serde(default = "default_season")]
    pub season: u32,
    pub number: u32,
    pub title: String,
    pub duration: String,
    #[serde(default)]
    pub overview: Option<String>,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    #[serde(default)]
    pub air_date: Option<String>,
    pub chat_id: i64,
    pub message_id: i64,
    pub stream_url: String,
    #[serde(default)]
    pub variants: Vec<StreamVariant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CastMember {
    pub name: String,
    pub role: String,
    #[serde(default)]
    pub profile_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogItem {
    pub id: String,
    pub title: String,
    pub eyebrow: String,
    pub genre: String,
    pub year: String,
    pub rating: String,
    pub overview: String,
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default)]
    pub cast: Vec<CastMember>,
    #[serde(default)]
    pub language: Option<String>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    #[serde(default)]
    pub provider_name: Option<String>,
    #[serde(default)]
    pub provider_logo_url: Option<String>,
    pub chat_id: i64,
    pub message_id: i64,
    pub stream_url: String,
    pub metadata_source: String,
    pub episodes: Vec<EpisodeItem>,
    #[serde(default)]
    pub variants: Vec<StreamVariant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchProvider {
    pub name: String,
    pub logo_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpcomingItem {
    pub id: String,
    pub tmdb_id: u64,
    pub kind: String,
    pub title: String,
    pub overview: String,
    pub release_date: String,
    pub region: String,
    pub language: String,
    pub genres: Vec<String>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub popularity: f64,
    pub providers: Vec<WatchProvider>,
}

#[derive(Debug, Serialize)]
pub struct CatalogResponse {
    pub count: usize,
    pub items: Vec<CatalogItem>,
}

#[derive(Debug, Deserialize)]
pub struct TelegramWebhookUpdate {
    pub update_id: Option<i64>,
    pub channel_post: Option<TelegramMessage>,
    pub message: Option<TelegramMessage>,
    pub callback_query: Option<TelegramCallbackQuery>,
}

#[derive(Debug, Deserialize)]
pub struct TelegramCallbackQuery {
    pub id: String,
    pub from: TelegramUser,
    pub message: Option<TelegramMessage>,
    pub data: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TelegramUser {
    pub id: i64,
}

#[derive(Debug, Deserialize)]
pub struct TelegramMessage {
    pub message_id: i64,
    pub chat: TelegramChat,
    #[serde(default)]
    pub from: Option<TelegramUser>,
    #[serde(default)]
    pub text: Option<String>,
    pub caption: Option<String>,
    pub video: Option<TelegramMediaFile>,
    pub document: Option<TelegramMediaFile>,
}

#[derive(Debug, Deserialize)]
pub struct TelegramChat {
    pub id: i64,
}

#[derive(Debug, Deserialize)]
pub struct TelegramMediaFile {
    pub file_id: String,
    pub file_name: Option<String>,
    pub file_size: Option<u64>,
    pub duration: Option<u32>,
}
