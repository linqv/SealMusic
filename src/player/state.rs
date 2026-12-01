use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use rand::seq::SliceRandom;

use super::clock::AudioClock;
use crate::library::{
    SortKey, Track, TrackId,
    lyrics::LyricLine,
    metadata::{AudioQuality, CoverSource, TrackDetails},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub enum LoopMode {
    None,
    Track,
    Playlist,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    Playing,
    Paused,
    #[default]
    Stopped,
}

#[derive(Clone, Debug)]
pub struct PlaybackState {
    pub track: Option<Arc<Track>>,
    pub duration: Duration,
    pub position: Duration,
    pub sampled_at: Instant,
    pub clock: Option<Arc<AudioClock>>,
    pub status: Status,
    pub volume: f32,
    pub loop_mode: LoopMode,
    pub shuffle: bool,
    pub can_next: bool,
    pub can_previous: bool,
    pub can_play: bool,
    pub deferred: bool,
    pub sink_empty: bool,
    pub input_seekable: bool,
    pub cover_source: Option<Arc<CoverSource>>,
    pub lyrics: Arc<[LyricLine]>,
    pub audio_quality: Option<AudioQuality>,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            track: None,
            duration: Duration::ZERO,
            position: Duration::ZERO,
            sampled_at: Instant::now(),
            clock: None,
            status: Status::Stopped,
            volume: 1.,
            loop_mode: LoopMode::Playlist,
            shuffle: false,
            can_next: false,
            can_previous: false,
            can_play: false,
            deferred: false,
            sink_empty: false,
            input_seekable: true,
            cover_source: None,
            lyrics: Arc::from([]),
            audio_quality: None,
        }
    }
}
#[derive(Clone, Debug)]
pub struct PositionReader {
    status: Status,
    duration: Duration,
    position: Duration,
    sampled_at: Instant,
    clock: Option<Arc<AudioClock>>,
    sink_empty: bool,
    deferred: bool,
    input_seekable: bool,
}

impl Default for PositionReader {
    fn default() -> Self {
        Self {
            status: Status::Stopped,
            duration: Duration::ZERO,
            position: Duration::ZERO,
            sampled_at: Instant::now(),
            clock: None,
            sink_empty: false,
            deferred: false,
            input_seekable: true,
        }
    }
}

impl PositionReader {
    pub fn position_now(&self) -> Duration {
        if self.status != Status::Playing || self.sink_empty || self.deferred {
            return self.position;
        }
        // Audio callbacks can stall even for seekable inputs. Extrapolating past the
        // measured position would make progress jump backwards when samples resume.
        let position = if let Some(clock) = &self.clock {
            clock.position()
        } else if self.input_seekable {
            self.position.saturating_add(self.sampled_at.elapsed())
        } else {
            self.position
        };
        if self.duration.is_zero() {
            position
        } else {
            position.min(self.duration)
        }
    }

    pub fn duration(&self) -> Duration {
        self.duration
    }
}

impl PlaybackState {
    pub fn position_reader(&self) -> PositionReader {
        PositionReader {
            status: self.status,
            duration: self.duration,
            position: self.position,
            sampled_at: self.sampled_at,
            clock: self.clock.clone(),
            sink_empty: self.sink_empty,
            deferred: self.deferred,
            input_seekable: self.input_seekable,
        }
    }

    pub fn position_now(&self) -> Duration {
        self.position_reader().position_now()
    }
    pub fn can_seek(&self) -> bool {
        self.input_seekable
            && !self.deferred
            && !self.sink_empty
            && self.status != Status::Stopped
            && !self.duration.is_zero()
    }
    pub fn accepts_position(&self, id: Option<&TrackId>, position: Duration) -> bool {
        self.can_seek()
            && position <= self.duration
            && id.is_none_or(|id| self.track.as_ref().is_some_and(|t| &t.id == id))
    }
}

pub type SharedState = Arc<RwLock<Arc<PlaybackState>>>;

pub enum PlaybackEvent {
    State(Arc<PlaybackState>, Option<Duration>),
    Playlist(Arc<[Arc<Track>]>),
    Details {
        details: TrackDetails,
        lyrics: Option<Arc<[crate::library::lyrics::LyricLine]>>,
        position: Duration,
        cover_changed: bool,
    },
    Library(PathBuf, SortKey, bool, Arc<[Arc<Track>]>),
    Collections(usize, Vec<String>, Arc<[Arc<Track>]>),
    Likes(Vec<TrackId>),
    CollectionSaveFailed,
    Results(Arc<[Arc<Track>]>),
    Error(String),
    #[cfg(target_os = "linux")]
    Catalog(super::online::CatalogView),
    #[cfg(target_os = "linux")]
    Script(Option<crate::online::Script>, Vec<crate::online::Script>, bool),
    #[cfg(target_os = "linux")]
    UpdateAlert(lx_probe::UpdateAlert),
    #[cfg(target_os = "linux")]
    OnlineFailure(crate::online::Failure),
    #[cfg(target_os = "linux")]
    Loading(String, bool),
    #[cfg(target_os = "linux")]
    Raise,
    #[cfg(target_os = "linux")]
    Quit,
}

pub struct Queue {
    order: Arc<[Arc<Track>]>,
    index_by_id: HashMap<TrackId, usize>,
    empty_tracks: HashSet<TrackId>,
    back: VecDeque<TrackId>,
    forward: VecDeque<TrackId>,
    playlist_projected: bool,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            order: Arc::from([]),
            index_by_id: HashMap::new(),
            empty_tracks: HashSet::new(),
            back: VecDeque::new(),
            forward: VecDeque::new(),
            playlist_projected: false,
        }
    }
}

impl Queue {
    pub fn rebuild_shared(&mut self, tracks: Arc<[Arc<Track>]>) {
        self.invalidate_playlist();
        self.order = tracks;
        self.reindex();
    }

    pub fn rebuild(
        &mut self,
        mut tracks: Vec<Arc<Track>>,
        shuffle: bool,
        current: Option<&TrackId>,
    ) {
        self.invalidate_playlist();
        if shuffle {
            tracks.shuffle(&mut rand::rng());
            if let Some(index) = tracks.iter().position(|t| Some(&t.id) == current) {
                tracks.swap(0, index);
            }
        }
        self.order = tracks.into();
        self.reindex();
    }
    fn reindex(&mut self) {
        self.index_by_id.clear();
        if self.index_by_id.capacity() > self.order.len().saturating_mul(4).max(64) {
            self.index_by_id.shrink_to(self.order.len());
        } else {
            self.index_by_id.reserve(self.order.len());
        }
        for (idx, track) in self.order.iter().enumerate() {
            self.index_by_id.insert(track.id.clone(), idx);
        }
        self.back.retain(|id| self.index_by_id.contains_key(id));
        self.forward.retain(|id| self.index_by_id.contains_key(id));
        self.empty_tracks.retain(|id| self.index_by_id.contains_key(id));
    }
    #[cfg(target_os = "linux")]
    pub fn remove_tracks(&mut self, ids: &[TrackId]) {
        if ids.is_empty() {
            return;
        }
        if !self.order.iter().any(|track| ids.contains(&track.id)) {
            return;
        }
        let filtered: Vec<_> =
            self.order.iter().filter(|track| !ids.contains(&track.id)).cloned().collect();
        self.order = filtered.into();
        self.invalidate_playlist();
        self.reindex();
    }
    #[cfg(target_os = "linux")]
    pub fn upsert(&mut self, track: Arc<Track>) {
        self.invalidate_playlist();
        if let Some(&i) = self.index_by_id.get(&track.id) {
            Arc::make_mut(&mut self.order)[i] = track;
        } else {
            let mut next = self.order.to_vec();
            self.index_by_id.insert(track.id.clone(), next.len());
            next.push(track);
            self.order = next.into();
        }
    }
    pub fn get(&self, id: &TrackId) -> Option<Arc<Track>> {
        self.index_by_id.get(id).map(|&idx| Arc::clone(&self.order[idx]))
    }

    pub fn record_empty_track(&mut self, id: &TrackId) -> bool {
        if self.index_by_id.contains_key(id) {
            self.empty_tracks.insert(id.clone());
        }
        self.empty_tracks.len() == self.index_by_id.len()
    }

    pub fn reset_empty_tracks(&mut self) {
        self.empty_tracks.clear();
        if self.empty_tracks.capacity() > 64 {
            self.empty_tracks.shrink_to_fit();
        }
    }

    pub fn invalidate_playlist(&mut self) {
        self.playlist_projected = false;
    }

    pub fn playlist_if_changed(&mut self) -> Option<Arc<[Arc<Track>]>> {
        (!std::mem::replace(&mut self.playlist_projected, true)).then(|| Arc::clone(&self.order))
    }

    pub fn step(
        &self,
        current: Option<&TrackId>,
        next: bool,
        looping: LoopMode,
    ) -> Option<Arc<Track>> {
        self.step_skip(current, next, looping, 0).0
    }
    pub fn step_skip(
        &self,
        current: Option<&TrackId>,
        next: bool,
        looping: LoopMode,
        skip: usize,
    ) -> (Option<Arc<Track>>, bool) {
        let history = if next {
            &self.forward
        } else {
            &self.back
        };
        if let Some(track) = history
            .len()
            .checked_sub(skip + 1)
            .and_then(|idx| history.get(idx))
            .and_then(|id| self.get(id))
        {
            return (Some(track), true);
        }
        let Some(i) = current.and_then(|id| self.index_by_id.get(id).copied()) else {
            return (self.order.first().cloned(), false);
        };
        let neighbor = if next {
            self.order.get(i + 1)
        } else {
            i.checked_sub(1).and_then(|p| self.order.get(p))
        };
        let track = neighbor
            .or_else(|| {
                if looping == LoopMode::None {
                    None
                } else if next {
                    self.order.first()
                } else {
                    self.order.last()
                }
            })
            .cloned();
        (track, false)
    }
    /// Commit navigation only after the destination has successfully loaded.
    #[cfg(test)]
    fn record(&mut self, old: Option<Arc<Track>>, new: &TrackId, next: Option<bool>) {
        self.record_navigation(old, new, next, 0, next.is_some());
    }
    pub fn record_navigation(
        &mut self,
        old: Option<Arc<Track>>,
        new: &TrackId,
        next: Option<bool>,
        history_skip: usize,
        from_history: bool,
    ) {
        let same_track = old.as_ref().is_some_and(|t| t.id == *new);
        if same_track && !from_history {
            return;
        }
        let (source, dest) = if next == Some(false) {
            (&mut self.back, &mut self.forward)
        } else {
            (&mut self.forward, &mut self.back)
        };
        if next.is_none() {
            source.clear();
        } else if from_history {
            if let Some(idx) = source.len().checked_sub(history_skip + 1)
                && source.get(idx) == Some(new)
            {
                source.truncate(idx);
            }
        } else if history_skip > 0 {
            source.truncate(source.len().saturating_sub(history_skip));
        }
        if let Some(old) = old.filter(|t| !same_track && self.index_by_id.contains_key(&t.id)) {
            if dest.len() >= 256 {
                dest.pop_front();
            }
            dest.push_back(old.id.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::TrackOrigin;
    fn track(s: &str) -> Arc<Track> {
        Arc::new(Track::new(
            TrackId(s.into()),
            TrackOrigin::Local(s.into()),
            s.into(),
            slint::SharedString::new(),
            Duration::from_secs(2),
        ))
    }
    #[test]
    fn forward_history_consumes_the_current_track_after_pruning() {
        let (a, b, c) = (track("a"), track("b"), track("c"));
        let mut queue = Queue::default();
        queue.rebuild(vec![a.clone(), b.clone(), c.clone()], false, None);
        queue.record(Some(a.clone()), &b.id, Some(false));
        queue.record(Some(b), &a.id, Some(false));
        queue.rebuild(vec![a.clone(), c.clone()], false, Some(&a.id));

        let (next, from_history) = queue.step_skip(Some(&a.id), true, LoopMode::Playlist, 0);
        assert_eq!(next.unwrap().id, a.id);
        assert!(from_history);
        queue.record_navigation(Some(a.clone()), &a.id, Some(true), 0, from_history);

        assert_eq!(queue.step(Some(&a.id), true, LoopMode::Playlist).unwrap().id, c.id);
    }

    #[test]
    fn history_survives_reorder_and_drops_removed_tracks() {
        let (a, b, c) = (track("a"), track("b"), track("c"));
        let mut q = Queue::default();
        q.rebuild(vec![a.clone(), b.clone(), c.clone()], false, None);
        q.record(Some(a.clone()), &c.id, None);
        q.rebuild(vec![c.clone(), b.clone(), a.clone()], false, Some(&c.id));
        assert_eq!(q.step(Some(&c.id), false, LoopMode::None), Some(a.clone()));
        q.record(Some(c.clone()), &a.id, Some(false));
        assert_eq!(q.step(Some(&a.id), true, LoopMode::None), Some(c));
        q.rebuild(vec![a.clone()], false, Some(&a.id));
        assert!(q.step(Some(&a.id), true, LoopMode::None).is_none());
        assert_eq!(q.step(Some(&a.id), true, LoopMode::Playlist), Some(a));
    }
    #[test]
    fn playlist_projects_full_order_independently_of_navigation() {
        let (a, b, c) = (track("a"), track("b"), track("c"));
        let mut q = Queue::default();
        q.rebuild(vec![a.clone(), b.clone(), c.clone()], false, Some(&b.id));
        assert_eq!(
            q.playlist_if_changed().as_deref(),
            Some(&[a.clone(), b.clone(), c.clone()][..])
        );

        q.record(Some(a.clone()), &c.id, None);
        q.record(Some(c.clone()), &a.id, Some(false));
        assert_eq!(q.playlist_if_changed(), None);

        q.rebuild(vec![c.clone(), a.clone()], false, Some(&a.id));
        assert_eq!(q.playlist_if_changed().as_deref(), Some(&[c, a][..]));
    }
    #[test]
    fn seek_rejects_stale_track_and_stopped_state() {
        let t = track("a");
        let mut s = PlaybackState {
            track: Some(t.clone()),
            duration: t.duration,
            ..Default::default()
        };
        assert!(!s.accepts_position(Some(&t.id), Duration::ZERO));
        s.status = Status::Paused;
        assert!(!s.accepts_position(Some(&track("b").id), Duration::ZERO));
        assert!(!s.accepts_position(None, Duration::from_secs(3)));
        assert!(s.accepts_position(Some(&t.id), Duration::from_micros(12345)));
    }
    #[test]
    fn shuffle_rebuild_keeps_current_track_at_front() {
        let tracks: Vec<_> = ["a", "b", "c", "d", "e"].into_iter().map(track).collect();
        let mut q = Queue::default();
        let current = tracks[3].clone();
        q.rebuild(tracks, true, Some(&current.id));
        assert_eq!(q.order.len(), 5);
        assert_eq!(q.order[0].id, current.id);
    }
    #[test]
    fn step_skip_and_record_navigation_advance_past_pending_history_entries() {
        let (a, b, c, d) = (track("a"), track("b"), track("c"), track("d"));
        let mut q = Queue::default();
        q.rebuild(vec![a.clone(), b.clone(), c.clone(), d.clone()], false, None);
        // Play a -> b -> d, so back = [a, b], current = d.
        q.record(Some(a.clone()), &b.id, None);
        q.record(Some(b.clone()), &d.id, None);

        // First Previous picks top of back (b); second skips b and picks a; third falls into order.
        assert_eq!(q.step_skip(Some(&d.id), false, LoopMode::Playlist, 0), (Some(b.clone()), true));
        assert_eq!(q.step_skip(Some(&b.id), false, LoopMode::Playlist, 1), (Some(a.clone()), true));
        assert_eq!(
            q.step_skip(Some(&a.id), false, LoopMode::Playlist, 2),
            (Some(d.clone()), false)
        );

        // Committing the second step (a) drops both b and a from back and pushes d to forward.
        q.record_navigation(Some(d.clone()), &a.id, Some(false), 1, true);
        assert_eq!(q.step(Some(&a.id), true, LoopMode::None), Some(d.clone()));
        assert_eq!(q.step(Some(&a.id), false, LoopMode::None), None);
    }
    #[test]
    fn record_navigation_updates_source_when_old_is_missing_or_removed() {
        let (a, b, c, gone) = (track("a"), track("b"), track("c"), track("gone"));
        let mut q = Queue::default();
        q.rebuild(vec![a.clone(), b.clone(), c.clone()], false, None);
        q.record(Some(a.clone()), &b.id, None);
        q.record(Some(b.clone()), &c.id, None);

        // With old == None (e.g. current track disappeared during refresh), back still truncates.
        q.record_navigation(None, &a.id, Some(false), 1, true);
        assert_eq!(q.step(Some(&a.id), false, LoopMode::None), None);
        assert_eq!(q.step(Some(&a.id), true, LoopMode::None), Some(b.clone()));

        // Establish forward = [a], then jump manually from a removed track `gone` to `c`.
        q.record(Some(a.clone()), &b.id, Some(false));
        assert_eq!(q.step(Some(&b.id), true, LoopMode::None), Some(a));
        q.record_navigation(Some(gone), &c.id, None, 0, false);
        assert_eq!(q.step(Some(&c.id), true, LoopMode::None), None);
        assert_eq!(q.step(Some(&c.id), false, LoopMode::None), Some(b));
    }
    #[test]
    fn unknown_duration_advances_without_exposing_seek() {
        let state = PlaybackState {
            status: Status::Playing,
            position: Duration::from_secs(4),
            sampled_at: Instant::now() - Duration::from_secs(1),
            ..Default::default()
        };
        assert!(state.position_now() >= Duration::from_secs(5));
        assert!(!state.can_seek());
        let buffering = PlaybackState {
            duration: Duration::from_secs(8),
            input_seekable: false,
            ..state
        };
        assert!(!buffering.can_seek());
        assert_eq!(buffering.position_now(), buffering.position);
    }

    #[test]
    fn sink_empty_disables_seek_and_freezes_position() {
        let t = track("a");
        let s = PlaybackState {
            track: Some(t.clone()),
            duration: Duration::from_secs(10),
            position: Duration::from_secs(10),
            sampled_at: Instant::now() - Duration::from_secs(3),
            status: Status::Playing,
            sink_empty: true,
            ..Default::default()
        };
        assert!(!s.can_seek());
        assert!(!s.accepts_position(Some(&t.id), Duration::from_secs(2)));
        assert_eq!(s.position_now(), Duration::from_secs(10));
    }

    #[test]
    fn audio_clock_tracks_samples_without_advancing_during_a_stall() {
        let clock = Arc::new(AudioClock::new(Duration::from_millis(1200)));
        let seekable = PlaybackState {
            status: Status::Playing,
            duration: Duration::from_secs(30),
            sampled_at: Instant::now() - Duration::from_secs(1),
            clock: Some(clock.clone()),
            ..Default::default()
        };
        let streaming = PlaybackState {
            input_seekable: false,
            ..seekable.clone()
        };
        for state in [&seekable, &streaming] {
            assert_eq!(state.position_now(), Duration::from_millis(1200));
        }
        clock.store(Duration::from_millis(1220));
        for state in [&seekable, &streaming] {
            assert_eq!(state.position_now(), Duration::from_millis(1220));
        }

        let paused = PlaybackState {
            status: Status::Paused,
            position: seekable.position_now(),
            ..seekable.clone()
        };
        clock.store(Duration::from_millis(1240));
        assert_eq!(paused.position_now(), Duration::from_millis(1220));
        // A successful seek can explicitly move the audio position backwards.
        clock.store(Duration::from_secs(1));
        assert_eq!(seekable.position_now(), Duration::from_secs(1));
    }
}
