use serde_json::{Value, json};

use super::{Script, details, search::format_interval};
use crate::library::{Track, lyrics::parse_lyrics, metadata::TrackDetails};

pub fn local_action(track: &Track, name: &str) -> Value {
    let path = track.local_path().expect("local source action");
    let info = json!({
        "name": track.title.as_str(), "singer": track.artist.as_str(), "source": "local",
        "songmid": path.to_string_lossy(), "filePath": path.to_string_lossy(),
        "ext": path.extension().unwrap_or_default().to_string_lossy(),
        "interval": format_interval(track.duration.as_secs()),
        "albumName": track.album.as_str(), "albumId": "", "img": "", "types": [], "_types": {}, "typeUrl": {}
    });
    json!({"source": "local", "action": name, "info": {"type": (name != "musicUrl").then_some("music"), "musicInfo": info}})
}

/// Callers pass only the parts the script supports (`Script::supports_local`).
pub async fn enhance(
    script: Script,
    track: &Track,
    need_cover: bool,
    need_lyrics: bool,
    alert: lx_probe::AlertHandler,
) -> Option<TrackDetails> {
    let mut session = script.session(alert).await.ok()?;
    let mut details = TrackDetails::default();
    if need_lyrics && let Ok(result) = session.action(&local_action(track, "lyric")).await {
        // The existing timeline accepts multiple lines at the same timestamp.
        let lrc = ["lyric", "tlyric", "rlyric"]
            .iter()
            .filter_map(|key| result[key].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        details.lyrics = parse_lyrics(&lrc);
    }
    if need_cover
        && let Ok(url) = session.resolve(&local_action(track, "pic")).await
        && let Some(client) = super::api_client()
        && let Some(decoded) = details::fetch_cover(&client, &url, None).await
    {
        details = TrackDetails {
            lyrics: details.lyrics,
            ..decoded
        };
    }
    (details.cover.is_some() || !details.lyrics.is_empty()).then_some(details)
}
