//! Media URLs that already produced decodable audio, reused for the same track and
//! quality until they fail, age out, or the LX source changes. Like LX Music's
//! `music_url` table, invalidation is failure-driven; unlike it, entries live only in
//! memory, are bounded by age and count, and are stored only after playback started.
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use url::Url;

use super::media::url_has_expired_param;
use crate::library::{Track, TrackId, TrackOrigin};

/// Signed URLs expire on schedules that differ per platform and script, so an entry
/// is resolved again after this age even if it never failed.
const MAX_AGE: Duration = Duration::from_secs(60 * 60);
/// Same bound as the player's online session tracks.
const CAPACITY: usize = 128;

struct Entry {
    url: String,
    resolved_at: Instant,
}

#[derive(Default)]
pub struct UrlCache {
    entries: HashMap<(TrackId, String), Entry>,
}

/// Local tracks resolved through the LX `local` source have no quality.
fn key(track: &Track) -> (TrackId, String) {
    let quality = match &track.origin {
        TrackOrigin::Online(reference) => reference.quality.clone(),
        TrackOrigin::Local(_) => String::new(),
    };
    (track.id.clone(), quality)
}

impl UrlCache {
    pub fn get(&mut self, track: &Track, now: Instant) -> Option<String> {
        let key = key(track);
        let entry = self.entries.get(&key)?;
        let stale = now.saturating_duration_since(entry.resolved_at) >= MAX_AGE
            || Url::parse(&entry.url).is_ok_and(|url| url_has_expired_param(&url));
        if stale {
            self.entries.remove(&key);
            return None;
        }
        Some(entry.url.clone())
    }

    /// Replaces any previous URL for the track and quality. When full, the entry
    /// resolved earliest goes first because it is the closest to expiring.
    pub fn insert(&mut self, track: &Track, url: String, now: Instant) {
        let key = key(track);
        if !self.entries.contains_key(&key)
            && self.entries.len() >= CAPACITY
            && let Some(oldest) =
                self.entries.iter().min_by_key(|(_, e)| e.resolved_at).map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(
            key,
            Entry {
                url,
                resolved_at: now,
            },
        );
    }

    pub fn remove(&mut self, track: &Track) {
        self.entries.remove(&key(track));
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::json;

    use super::*;
    use crate::online::OnlineTrack;

    fn online(songmid: u64, quality: &str) -> Track {
        let mut reference = OnlineTrack::from_info(json!({
            "source": "wy",
            "name": "Song",
            "singer": "Artist",
            "songmid": songmid,
            "types": [{"type": "128k"}, {"type": "320k"}],
        }))
        .unwrap();
        reference.quality = quality.into();
        (*reference.track().unwrap()).clone()
    }

    #[test]
    fn keys_by_track_and_quality_and_replaces_on_insert() {
        let now = Instant::now();
        let mut cache = UrlCache::default();
        let t128 = online(1, "128k");
        let t320 = online(1, "320k");
        let path = PathBuf::from("/music/a.flac");
        let local = Track::new(
            TrackId::local(&path),
            TrackOrigin::Local(path),
            "A".into(),
            "B".into(),
            Duration::ZERO,
        );

        cache.insert(&t128, "https://cdn.test/a-128".into(), now);
        cache.insert(&local, "https://cdn.test/local".into(), now);
        assert_eq!(cache.get(&t128, now).as_deref(), Some("https://cdn.test/a-128"));
        assert_eq!(cache.get(&t320, now), None);
        assert_eq!(cache.get(&local, now).as_deref(), Some("https://cdn.test/local"));

        cache.insert(&t128, "https://cdn.test/a-128-new".into(), now);
        assert_eq!(cache.get(&t128, now).as_deref(), Some("https://cdn.test/a-128-new"));
        assert_eq!(cache.len(), 2);

        cache.remove(&t128);
        assert_eq!(cache.get(&t128, now), None);
        cache.clear();
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn drops_entries_past_max_age_or_signed_expiry() {
        let now = Instant::now();
        let mut cache = UrlCache::default();
        let aged = online(2, "128k");
        let signed = online(3, "128k");
        let valid = online(4, "128k");

        cache.insert(&aged, "https://cdn.test/aged".into(), now);
        cache.insert(&signed, "https://cdn.test/s?Expires=1".into(), now);
        cache.insert(&valid, "https://cdn.test/v?expires=4102444800".into(), now);

        let almost = now + MAX_AGE - Duration::from_secs(1);
        assert!(cache.get(&aged, almost).is_some());
        assert_eq!(cache.get(&signed, now), None);
        assert!(cache.get(&valid, almost).is_some());

        assert_eq!(cache.get(&aged, now + MAX_AGE), None);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn evicts_the_earliest_resolved_entry_when_full() {
        let start = Instant::now();
        let mut cache = UrlCache::default();
        let tracks: Vec<_> = (0..=CAPACITY as u64).map(|n| online(100 + n, "128k")).collect();
        for (n, track) in tracks.iter().enumerate() {
            cache.insert(
                track,
                format!("https://cdn.test/{n}"),
                start + Duration::from_secs(n as u64),
            );
        }
        let now = start + Duration::from_secs(CAPACITY as u64);
        assert_eq!(cache.len(), CAPACITY);
        assert_eq!(cache.get(&tracks[0], now), None);
        assert!(cache.get(&tracks[1], now).is_some());
        assert!(cache.get(&tracks[CAPACITY], now).is_some());

        // Replacing an existing key never evicts another one.
        cache.insert(&tracks[1], "https://cdn.test/again".into(), now);
        assert_eq!(cache.len(), CAPACITY);
        assert!(cache.get(&tracks[2], now).is_some());
    }
}
