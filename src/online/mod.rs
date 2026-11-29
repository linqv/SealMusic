mod details;
mod local;
mod media;
mod search;
mod stream;
use std::{
    collections::BTreeMap,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

pub use details::{fetch_details, inline_details};
pub use local::{enhance, local_action};
pub use media::prepare;
pub use search::{DEFAULT_SEARCH_SOURCE, SearchPage, is_search_source, search};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
pub use stream::{PreparedAudio, Stream};
use url::Url;

use crate::{
    library::{Track, TrackId, TrackOrigin},
    slint_types::OnlineIssue,
};

pub type Failure = (OnlineIssue, String);
pub type Result<T> = std::result::Result<T, Failure>;

const API_BODY_LIMIT: usize = 2 * 1024 * 1024;

async fn read_bounded(mut response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > limit - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}

static API_CLIENT: Mutex<Option<reqwest::Client>> = Mutex::new(None);
static LX_CLIENT: Mutex<Option<reqwest::Client>> = Mutex::new(None);

pub(super) fn api_client() -> Option<reqwest::Client> {
    let mut slot = API_CLIENT.lock().unwrap();
    if let Some(client) = slot.as_ref() {
        return Some(client.clone());
    }
    let built = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(2)
        .pool_idle_timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| log::warn!("Could not build online HTTP client: {e}"))
        .ok()?;
    *slot = Some(built.clone());
    Some(built)
}

fn lx_client() -> Option<reqwest::Client> {
    let mut slot = LX_CLIENT.lock().unwrap();
    if let Some(client) = slot.as_ref() {
        return Some(client.clone());
    }
    let built = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(2)
        .pool_idle_timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| log::warn!("Could not build LX HTTP client: {e}"))
        .ok()?;
    *slot = Some(built.clone());
    Some(built)
}

pub(crate) fn drop_idle_clients() {
    *API_CLIENT.lock().unwrap() = None;
    *LX_CLIENT.lock().unwrap() = None;
}

pub(crate) fn sanitize_log(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(pos) = find_http_scheme(rest) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ','))
            .unwrap_or(after.len());
        let token = &after[..end];
        if let Ok(url) = Url::parse(token) {
            out.push_str(&url.origin().ascii_serialization());
        } else {
            out.push_str("<redacted-url>");
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn sha256_hex(input: &[u8]) -> String {
    use std::fmt::Write as _;

    let digest = Sha256::digest(input);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn find_http_scheme(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    bytes.windows(7).enumerate().find_map(|(i, w)| {
        if !s.is_char_boundary(i) {
            return None;
        }
        if w.eq_ignore_ascii_case(b"http://")
            || bytes.get(i..i + 8).is_some_and(|w8| w8.eq_ignore_ascii_case(b"https://"))
        {
            Some(i)
        } else {
            None
        }
    })
}

const QUALITIES: [&str; 4] = ["128k", "320k", "flac", "flac24bit"];
pub const DEFAULT_QUALITY: &str = "320k";

pub fn is_quality(quality: &str) -> bool {
    QUALITIES.contains(&quality)
}

fn quality_order(available: &[&str], preferred: &str) -> Vec<String> {
    let mut order = Vec::with_capacity(available.len());
    let mut push_unique = |q: &str| {
        if !q.is_empty() && available.contains(&q) && !order.iter().any(|existing| existing == q) {
            order.push(q.to_owned());
        }
    };

    push_unique(preferred);

    let target = QUALITIES
        .iter()
        .position(|&q| q == preferred)
        .unwrap_or_else(|| QUALITIES.iter().position(|&q| q == DEFAULT_QUALITY).unwrap_or(1));

    for &q in QUALITIES[..=target].iter().rev() {
        push_unique(q);
    }
    for &q in &QUALITIES[target + 1..] {
        push_unique(q);
    }
    for q in available {
        push_unique(q);
    }
    order
}

fn field_error(platform: &str, field: &str) -> Failure {
    (OnlineIssue::InvalidTrack, format!("{platform} · {field}"))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(from = "SavedOnlineTrack")]
pub struct OnlineTrack {
    // Shared by quality variants; still serialized as the original JSON string in TOML.
    music_info: Arc<str>,
    pub quality: String,
    #[serde(skip)]
    fields: Option<Arc<OnlineTrackFields>>,
}

#[derive(Deserialize)]
struct SavedOnlineTrack {
    music_info: String,
    quality: String,
}

#[derive(Debug, PartialEq)]
struct OnlineTrackFields {
    source: slint::SharedString,
    id: TrackId,
    qualities: Box<[slint::SharedString]>,
    title: slint::SharedString,
    artist: slint::SharedString,
    album: slint::SharedString,
    duration: Duration,
}

impl OnlineTrackFields {
    fn parse(info: &Value) -> Option<Self> {
        let source = info["source"].as_str()?;
        let key = match source {
            "kg" => "hash",
            "mg" => "copyrightId",
            _ => "songmid",
        };
        let mut id = id_string(&info[key])?;
        if source == "kg" {
            id.make_ascii_lowercase();
        }
        let hash = sha256_hex(format!("{source}\0{id}").as_bytes());
        let duration = info["interval"]
            .as_str()
            .and_then(|s| s.split_once(':'))
            .and_then(|(m, s)| m.parse::<u64>().ok()?.checked_mul(60)?.checked_add(s.parse().ok()?))
            .unwrap_or_default();
        let qualities: Vec<slint::SharedString> = if let Some(arr) = info["types"].as_array() {
            let mut out = Vec::with_capacity(arr.len());
            for entry in arr {
                if let Some(ty) = entry["type"].as_str()
                    && !out.iter().any(|existing: &slint::SharedString| existing == ty)
                {
                    out.push(ty.into());
                }
            }
            out
        } else {
            info["_types"]
                .as_object()
                .into_iter()
                .flat_map(|types| types.keys().map(|k| slint::SharedString::from(k.as_str())))
                .collect()
        };
        Some(Self {
            source: source.into(),
            id: TrackId(format!("/dev/sealmusic/track/online_{hash}").into()),
            qualities: qualities.into_boxed_slice(),
            title: info["name"].as_str().unwrap_or_default().into(),
            artist: info["singer"].as_str().unwrap_or_default().into(),
            album: info["albumName"].as_str().unwrap_or_default().into(),
            duration: Duration::from_secs(duration),
        })
    }

    fn allocated_bytes(&self) -> usize {
        let str_heap = |s: &slint::SharedString| {
            if s.len() > 23 {
                s.len()
            } else {
                0
            }
        };
        std::mem::size_of::<Self>()
            + str_heap(&self.source)
            + self.id.0.len()
            + str_heap(&self.title)
            + str_heap(&self.artist)
            + str_heap(&self.album)
            + std::mem::size_of_val(&*self.qualities)
            + self.qualities.iter().map(str_heap).sum::<usize>()
    }
}

impl From<SavedOnlineTrack> for OnlineTrack {
    fn from(saved: SavedOnlineTrack) -> Self {
        let mut parsed = serde_json::from_str::<Value>(&saved.music_info).ok();
        let fields = parsed.as_ref().and_then(OnlineTrackFields::parse).map(Arc::new);
        let music_info: Arc<str> = if let Some(Value::Object(map)) = parsed.as_mut()
            && map.remove("_types").is_some()
        {
            parsed.unwrap().to_string().into()
        } else {
            saved.music_info.into()
        };
        Self {
            music_info,
            quality: saved.quality,
            fields,
        }
    }
}

impl OnlineTrack {
    pub(crate) fn metadata_bytes(&self) -> usize {
        self.music_info.len()
            + self.quality.capacity()
            + self.fields.as_deref().map_or(0, OnlineTrackFields::allocated_bytes)
    }

    pub(crate) fn from_info(mut info: Value) -> Result<Self> {
        let source = info["source"].as_str().unwrap_or("");
        if !matches!(source, "kw" | "kg" | "tx" | "wy" | "mg") {
            return Err(field_error("LX", "source"));
        }
        let err = |key: &str| field_error(source, key);
        for key in ["name", "singer"] {
            if !info[key].is_string() || (key == "name" && info[key] == "") {
                return Err(err(key));
            }
        }
        if id_string(&info["songmid"]).is_none() {
            return Err(err("songmid"));
        }
        let required = match source {
            "kg" => Some("hash"),
            "tx" => Some("strMediaMid"),
            "mg" => Some("copyrightId"),
            _ => None,
        };
        if let Some(key) = required
            && info[key].as_str().is_none_or(str::is_empty)
        {
            return Err(err(key));
        }
        for entry in info["types"].as_array().ok_or_else(|| err("types"))? {
            entry["type"].as_str().ok_or_else(|| err("types[].type"))?;
            if source == "kg" && entry["hash"].as_str().is_none_or(str::is_empty) {
                return Err(err("types[].hash"));
            }
        }
        if let Some(map) = info.as_object_mut() {
            map.remove("_types");
        }
        let fields = OnlineTrackFields::parse(&info).ok_or_else(|| field_error("LX", "data"))?;
        Ok(Self {
            music_info: info.to_string().into(),
            quality: String::new(),
            fields: Some(Arc::new(fields)),
        })
    }

    pub fn track(&self) -> Result<Arc<Track>> {
        let fields = self.fields.as_ref().ok_or_else(|| field_error("LX", "data"))?;
        let mut track = Track::new(
            fields.id.clone(),
            TrackOrigin::Online(self.clone()),
            fields.title.clone(),
            fields.artist.clone(),
            fields.duration,
        );
        track.album = fields.album.clone();
        Ok(Arc::new(track))
    }

    pub(super) fn info(&self) -> Value {
        let mut info: Value = serde_json::from_str(&self.music_info).unwrap_or(Value::Null);
        if info.is_object() && info.get("_types").is_none() {
            let mut by_quality = serde_json::Map::new();
            if let Some(arr) = info["types"].as_array() {
                for entry in arr {
                    if let Some(ty) = entry["type"].as_str() {
                        by_quality.insert(ty.into(), entry.clone());
                    }
                }
            }
            info["_types"] = Value::Object(by_quality);
        }
        info
    }

    pub fn available_qualities<'a>(
        &'a self,
        script: Option<&'a Script>,
    ) -> impl Iterator<Item = &'a str> {
        self.fields.iter().flat_map(move |fields| {
            script
                .filter(|s| s.enabled)
                .and_then(|s| s.platforms.get(fields.source.as_str()))
                .into_iter()
                .flatten()
                .filter(|quality| fields.qualities.iter().any(|q| q == quality.as_str()))
                .map(String::as_str)
        })
    }

    pub fn ordered_qualities(&self, script: Option<&Script>, preferred: &str) -> Vec<String> {
        quality_order(&self.available_qualities(script).collect::<Vec<_>>(), preferred)
    }

    pub fn action(&self) -> Value {
        let info = self.info();
        json!({"source":info["source"],"action":"musicUrl","info":{"type":&self.quality,"musicInfo":info}})
    }
}

fn id_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().into()),
        Value::Number(n) if n.is_u64() || n.is_i64() => Some(n.to_string()),
        _ => None,
    }
}

pub(super) fn decode_html(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let mut decoded = None;
        if let Some(semi) = after.find(';')
            && semi > 0
            && semi <= 12
        {
            let entity = &after[..semi];
            let replacement = match entity {
                "quot" => Some('"'),
                "apos" => Some('\''),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "nbsp" => Some(' '),
                "amp" => Some('&'),
                _ if let Some(num) = entity.strip_prefix('#') => {
                    let code = if let Some(hex) =
                        num.strip_prefix('x').or_else(|| num.strip_prefix('X'))
                    {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        num.parse::<u32>().ok()
                    };
                    code.and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = replacement {
                out.push(ch);
                rest = &after[semi + 1..];
                decoded = Some(());
            }
        }
        if decoded.is_none() {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Script {
    pub id: String,
    pub enabled: bool,
    pub metadata: BTreeMap<String, String>,
    #[serde(default)]
    pub local_actions: Vec<String>,
    pub platforms: BTreeMap<String, Vec<String>>,
}

fn scripts_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home::home_dir().unwrap_or_default().join(".local/share"))
        .join("sealmusic/sources")
}

impl Script {
    pub fn supports_local(&self, action: &str) -> bool {
        self.enabled && self.local_actions.iter().any(|a| a == action)
    }

    pub async fn session(&self, alert: lx_probe::AlertHandler) -> Result<lx_probe::Session> {
        let path = self.path()?;
        let raw = tokio::task::spawn_blocking(move || read_script(&path))
            .await
            .map_err(|_| (OnlineIssue::ScriptFile, String::new()))??;
        Self::initialize(raw, alert).await
    }

    async fn initialize(raw: String, alert: lx_probe::AlertHandler) -> Result<lx_probe::Session> {
        let client = lx_client().ok_or((OnlineIssue::Initialization, String::new()))?;
        lx_probe::Session::initialize_with_client(raw, "--lx-worker", client, alert).await.map_err(
            |e| {
                log::warn!("LX source initialization failed: {}", sanitize_log(&format!("{e:#}")));
                (OnlineIssue::Initialization, String::new())
            },
        )
    }

    pub fn path(&self) -> Result<PathBuf> {
        if self.id.len() != 64 || !self.id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err((OnlineIssue::ScriptFile, String::new()));
        }
        Ok(scripts_dir().join(format!("{}.js", self.id)))
    }

    pub fn name(&self) -> &str {
        self.metadata.get("name").map(|name| name.trim()).unwrap_or_default()
    }

    pub fn summary(&self) -> String {
        let version_and_author = ["version", "author"]
            .iter()
            .filter_map(|k| self.metadata.get(*k))
            .filter(|v| !v.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" · ");
        let mut lines = Vec::new();
        if !version_and_author.is_empty() {
            lines.push(version_and_author);
        }
        lines.extend(
            ["description", "homepage"]
                .iter()
                .filter_map(|k| self.metadata.get(*k))
                .filter(|v| !v.is_empty())
                .cloned(),
        );
        lines.extend(
            self.platforms.iter().map(|(platform, qs)| format!("{platform} · {}", qs.join(", "))),
        );
        if !self.local_actions.is_empty() {
            lines.push(format!("local · {}", self.local_actions.join(", ")));
        }
        lines.join("\n")
    }

    pub async fn load(
        path: PathBuf,
        saved: Option<Self>,
        alert: lx_probe::AlertHandler,
    ) -> Result<(Self, Option<lx_probe::Session>)> {
        let fallback_name = match &saved {
            Some(script) => script.name().to_owned(),
            None => path.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default().to_owned(),
        };
        let raw =
            tokio::task::spawn_blocking(move || read_script(&path)).await.map_err(|e| {
                log::warn!("LX source read task failed: {e}");
                (OnlineIssue::ScriptFile, String::new())
            })??;
        let id = sha256_hex(raw.as_bytes());
        if saved.as_ref().is_some_and(|script| script.id != id) {
            log::warn!("Stored LX source content does not match its ID");
            return Err((OnlineIssue::ScriptFile, String::new()));
        }
        let session = Self::initialize(raw.clone(), alert).await?;
        let local_actions: Vec<String> =
            serde_json::from_value(session.sources["local"]["actions"].clone()).unwrap_or_default();
        let mut metadata: BTreeMap<String, String> =
            serde_json::from_value(session.metadata.clone()).unwrap_or_default();
        if metadata.get("name").is_none_or(|name| name.trim().is_empty()) {
            metadata.insert("name".into(), fallback_name);
        }
        let mut platforms = BTreeMap::new();
        if let Some(sources) = session.sources.as_object() {
            for (key, value) in sources {
                if value["actions"].as_array().is_some_and(|v| v.iter().any(|a| a == "musicUrl"))
                    && let Ok(qs) = serde_json::from_value::<Vec<String>>(value["qualitys"].clone())
                    && !qs.is_empty()
                {
                    platforms.insert(key.clone(), qs);
                }
            }
        }
        if platforms.is_empty() && local_actions.is_empty() {
            log::warn!("LX source declared no supported musicUrl platforms/qualities");
            return Err((OnlineIssue::NoQuality, String::new()));
        }
        let script = Self {
            id,
            enabled: true,
            metadata,
            platforms,
            local_actions,
        };
        if saved.is_none() {
            let target = script.path()?;
            tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                let dir = scripts_dir();
                std::fs::create_dir_all(&dir)?;
                let mut file = tempfile::NamedTempFile::new_in(dir)?;
                file.write_all(raw.as_bytes())?;
                file.persist(target).map_err(|e| e.error)?;
                Ok(())
            })
            .await
            .map_err(|e| {
                log::warn!("LX source save task failed: {e}");
                (OnlineIssue::ScriptFile, String::new())
            })?
            .map_err(|e| {
                log::warn!("Could not save LX source: {e}");
                (OnlineIssue::ScriptFile, String::new())
            })?;
        }
        let drain = session.has_pending().then_some(session);
        Ok((script, drain))
    }
}

fn read_script(path: &std::path::Path) -> Result<String> {
    if !path.is_file() {
        log::warn!("LX source path is not a regular file");
        return Err((OnlineIssue::ScriptFile, String::new()));
    }
    lx_probe::read_input(path).map_err(|e| {
        log::warn!("Could not read LX source: {e}");
        (OnlineIssue::ScriptFile, String::new())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_log_redacts_credentials_and_signed_queries() {
        let raw = "错误: https://user:secret@cdn.example.com/a/b.flac?token=xyz&expires=123, ok http://127.0.0.1:8080/song.mp3?sig=abc";
        let clean = sanitize_log(raw);
        assert!(!clean.contains("secret"));
        assert!(!clean.contains("token=xyz"));
        assert!(!clean.contains("sig=abc"));
        assert!(clean.contains("https://cdn.example.com"));
        assert!(clean.contains("http://127.0.0.1:8080"));
        assert!(clean.starts_with("错误: "));
    }

    #[test]
    fn parse_validates_platforms_and_normalizes_stable_ids() {
        let kg_upper = OnlineTrack::from_info(json!({
            "source": "kg",
            "name": "Song",
            "singer": "Artist",
            "songmid": 1002,
            "hash": "AABBCC",
            "platformExtension": null,
            "types": [{"type": "128k", "hash": "112233"}],
        }))
        .unwrap();
        let kg_lower = OnlineTrack::from_info(json!({
            "source": "kg",
            "name": "Song Renamed",
            "singer": "Artist",
            "songmid": 9999,
            "hash": "aabbcc",
            "types": [{"type": "320k", "hash": "445566"}],
        }))
        .unwrap();
        assert_eq!(kg_upper.track().unwrap().id, kg_lower.track().unwrap().id);
        let mut chosen = kg_upper.clone();
        chosen.quality = "128k".into();
        let track = chosen.track().unwrap();
        let TrackOrigin::Online(origin) = &track.origin else {
            panic!("expected online track")
        };
        assert!(Arc::ptr_eq(&origin.music_info, &kg_upper.music_info));
        assert_eq!(origin.quality, "128k");
        assert!(kg_upper.quality.is_empty());
        let toml = toml::to_string(&kg_upper).unwrap();
        let saved: toml::Table = toml.parse().unwrap();
        assert_eq!(saved.len(), 2);
        let restored: OnlineTrack = toml::from_str(&toml).unwrap();
        assert_eq!(restored.info()["source"], "kg");
        assert_eq!(restored.track().unwrap().id, kg_upper.track().unwrap().id);
        assert_eq!(restored.info()["songmid"], 1002);
        assert_eq!(restored.info()["platformExtension"], Value::Null);
        assert_eq!(restored.info(), kg_upper.info());
        assert!(kg_upper.track().unwrap().id.0.starts_with("/dev/sealmusic/track/online_"));

        // Missing platform-specific required fields report platform · field.
        let missing_tx = OnlineTrack::from_info(json!({
            "source": "tx",
            "name": "Song",
            "singer": "Artist",
            "songmid": "mid",
            "types": [{"type": "128k"}],
        }))
        .unwrap_err();
        assert_eq!(missing_tx, (OnlineIssue::InvalidTrack, "tx · strMediaMid".into()));

        let missing_mg = OnlineTrack::from_info(json!({
            "source": "mg",
            "name": "Song",
            "singer": "Artist",
            "songmid": "mid",
            "types": [{"type": "128k"}],
        }))
        .unwrap_err();
        assert_eq!(missing_mg, (OnlineIssue::InvalidTrack, "mg · copyrightId".into()));
    }

    #[test]
    fn quality_order_prioritizes_preferred_then_downgrades_then_upgrades() {
        fn qs<'a>(items: &[&'a str]) -> Vec<&'a str> {
            items.to_vec()
        }

        let all = qs(&["128k", "320k", "flac", "flac24bit"]);
        assert_eq!(quality_order(&all, "128k"), qs(&["128k", "320k", "flac", "flac24bit"]));
        assert_eq!(quality_order(&all, "320k"), qs(&["320k", "128k", "flac", "flac24bit"]));
        assert_eq!(quality_order(&all, "flac"), qs(&["flac", "320k", "128k", "flac24bit"]));
        assert_eq!(quality_order(&all, "flac24bit"), qs(&["flac24bit", "flac", "320k", "128k"]));

        // Downgrade-first before upgrade when preferred is missing.
        assert_eq!(quality_order(&qs(&["128k", "flac"]), "320k"), qs(&["128k", "flac"]));
        assert_eq!(
            quality_order(&qs(&["128k", "320k", "flac24bit"]), "flac"),
            qs(&["320k", "128k", "flac24bit"])
        );

        // Upgrade only when no lower canonical quality exists.
        assert_eq!(quality_order(&qs(&["320k", "flac"]), "128k"), qs(&["320k", "flac"]));
        assert_eq!(quality_order(&qs(&["flac24bit"]), "flac"), qs(&["flac24bit"]));

        // Empty, duplicates, unknown/empty preferred, and non-canonical extras.
        assert!(quality_order(&[], "320k").is_empty());
        assert_eq!(
            quality_order(&qs(&["flac", "128k", "flac", "ape"]), "unknown"),
            qs(&["128k", "flac", "ape"])
        );
        assert_eq!(
            quality_order(&qs(&["128k", "ape", "flac"]), "ape"),
            qs(&["ape", "128k", "flac"])
        );
        assert_eq!(quality_order(&qs(&["flac", "128k"]), ""), qs(&["128k", "flac"]));
    }
}
