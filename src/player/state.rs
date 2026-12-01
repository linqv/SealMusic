use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavStep {
    pub next: bool,
    pub history_skip: usize,
    pub from_history: bool,
}

#[derive(Clone, Debug)]
pub struct PlaybackState {
    pub track: Option<Arc<Track>>,
    pub duration: Duration,
    pub position: Duration,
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

impl PlaybackState {
    pub fn position_now(&self) -> Duration {
        if self.status != Status::Playing || self.sink_empty || self.deferred {
            return self.position;
        }
        // Audio callbacks can stall even for seekable inputs. Extrapolating past the
        // measured position would make progress jump backwards when samples resume.
        let position = self.clock.as_ref().map_or(self.position, |clock| clock.position());
        if self.duration.is_zero() {
            position
        } else {
            position.min(self.duration)
        }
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
        self.index_by_id.reserve(self.order.len());
        for (idx, track) in self.order.iter().enumerate() {
            self.index_by_id.insert(track.id.clone(), idx);
        }
        self.back.retain(|id| self.index_by_id.contains_key(id));
        self.forward.retain(|id| self.index_by_id.contains_key(id));
        self.empty_tracks.retain(|id| self.index_by_id.contains_key(id));
    }
    #[cfg(target_os = "linux")]
    pub fn remove_track(&mut self, id: &TrackId) {
        if !self.index_by_id.contains_key(id) {
            return;
        }
        let filtered: Vec<_> = self.order.iter().filter(|track| &track.id != id).cloned().collect();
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
    pub fn record_navigation(
        &mut self,
        old: Option<Arc<Track>>,
        new: &TrackId,
        nav: Option<NavStep>,
    ) {
        let same_track = old.as_ref().is_some_and(|t| t.id == *new);
        if same_track && !nav.is_some_and(|step| step.from_history) {
            return;
        }
        let (source, dest) = if nav.is_some_and(|step| !step.next) {
            (&mut self.back, &mut self.forward)
        } else {
            (&mut self.forward, &mut self.back)
        };
        match nav {
            None => source.clear(),
            Some(step) if step.from_history => {
                if let Some(idx) = source.len().checked_sub(step.history_skip + 1)
                    && source.get(idx) == Some(new)
                {
                    source.truncate(idx);
                }
            }
            Some(step) if step.history_skip > 0 => {
                source.truncate(source.len().saturating_sub(step.history_skip));
            }
            Some(_) => {}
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

    fn record(queue: &mut Queue, old: Option<Arc<Track>>, new: &TrackId, next: Option<bool>) {
        queue.record_navigation(
            old,
            new,
            next.map(|next| NavStep {
                next,
                history_skip: 0,
                from_history: true,
            }),
        );
    }

    #[test]
    fn forward_history_consumes_the_current_track_after_pruning() {
        let (a, b, c) = (track("a"), track("b"), track("c"));
        let mut queue = Queue::default();
        queue.rebuild(vec![a.clone(), b.clone(), c.clone()], false, None);
        record(&mut queue, Some(a.clone()), &b.id, Some(false));
        record(&mut queue, Some(b), &a.id, Some(false));
        queue.rebuild(vec![a.clone(), c.clone()], false, Some(&a.id));

        let (next, from_history) = queue.step_skip(Some(&a.id), true, LoopMode::Playlist, 0);
        assert_eq!(next.unwrap().id, a.id);
        assert!(from_history);
        queue.record_navigation(
            Some(a.clone()),
            &a.id,
            Some(NavStep {
                next: true,
                history_skip: 0,
                from_history,
            }),
        );

        assert_eq!(queue.step(Some(&a.id), true, LoopMode::Playlist).unwrap().id, c.id);
    }

    #[test]
    fn history_survives_reorder_shuffle_and_drops_removed_tracks() {
        let (a, b, c) = (track("a"), track("b"), track("c"));
        let mut q = Queue::default();
        q.rebuild(vec![a.clone(), b.clone(), c.clone()], true, Some(&b.id));
        assert_eq!(q.order[0].id, b.id);

        q.rebuild(vec![a.clone(), b.clone(), c.clone()], false, None);
        record(&mut q, Some(a.clone()), &c.id, None);
        q.rebuild(vec![c.clone(), b.clone(), a.clone()], false, Some(&c.id));
        assert_eq!(q.step(Some(&c.id), false, LoopMode::None), Some(a.clone()));
        record(&mut q, Some(c.clone()), &a.id, Some(false));
        assert_eq!(q.step(Some(&a.id), true, LoopMode::None), Some(c));
        q.rebuild(vec![a.clone()], false, Some(&a.id));
        assert!(q.step(Some(&a.id), true, LoopMode::None).is_none());
        assert_eq!(q.step(Some(&a.id), true, LoopMode::Playlist), Some(a));
    }

    #[test]
    fn step_skip_and_record_navigation_advance_past_pending_history_entries() {
        let (a, b, c, d) = (track("a"), track("b"), track("c"), track("d"));
        let mut q = Queue::default();
        q.rebuild(vec![a.clone(), b.clone(), c.clone(), d.clone()], false, None);
        // Play a -> b -> d, so back = [a, b], current = d.
        record(&mut q, Some(a.clone()), &b.id, None);
        record(&mut q, Some(b.clone()), &d.id, None);

        // First Previous picks top of back (b); second skips b and picks a; third falls into order.
        assert_eq!(q.step_skip(Some(&d.id), false, LoopMode::Playlist, 0), (Some(b.clone()), true));
        assert_eq!(q.step_skip(Some(&b.id), false, LoopMode::Playlist, 1), (Some(a.clone()), true));
        assert_eq!(
            q.step_skip(Some(&a.id), false, LoopMode::Playlist, 2),
            (Some(d.clone()), false)
        );

        // Committing the second step (a) drops both b and a from back and pushes d to forward.
        q.record_navigation(
            Some(d.clone()),
            &a.id,
            Some(NavStep {
                next: false,
                history_skip: 1,
                from_history: true,
            }),
        );
        assert_eq!(q.step(Some(&a.id), true, LoopMode::None), Some(d.clone()));
        assert_eq!(q.step(Some(&a.id), false, LoopMode::None), None);
    }

    #[test]
    fn record_navigation_updates_source_when_old_is_missing_or_removed() {
        let (a, b, c, gone) = (track("a"), track("b"), track("c"), track("gone"));
        let mut q = Queue::default();
        q.rebuild(vec![a.clone(), b.clone(), c.clone()], false, None);
        record(&mut q, Some(a.clone()), &b.id, None);
        record(&mut q, Some(b.clone()), &c.id, None);

        // With old == None (e.g. current track disappeared during refresh), back still truncates.
        q.record_navigation(
            None,
            &a.id,
            Some(NavStep {
                next: false,
                history_skip: 1,
                from_history: true,
            }),
        );
        assert_eq!(q.step(Some(&a.id), false, LoopMode::None), None);
        assert_eq!(q.step(Some(&a.id), true, LoopMode::None), Some(b.clone()));

        // Establish forward = [a], then jump manually from a removed track `gone` to `c`.
        record(&mut q, Some(a.clone()), &b.id, Some(false));
        assert_eq!(q.step(Some(&b.id), true, LoopMode::None), Some(a));
        q.record_navigation(Some(gone), &c.id, None);
        assert_eq!(q.step(Some(&c.id), true, LoopMode::None), None);
        assert_eq!(q.step(Some(&c.id), false, LoopMode::None), Some(b));
    }

    #[test]
    fn playback_state_position_and_seek_guards() {
        let t = track("a");
        let mut state = PlaybackState {
            track: Some(t.clone()),
            duration: t.duration,
            ..Default::default()
        };
        assert!(!state.accepts_position(Some(&t.id), Duration::ZERO));
        state.status = Status::Paused;
        assert!(!state.accepts_position(Some(&track("b").id), Duration::ZERO));
        assert!(!state.accepts_position(None, Duration::from_secs(3)));
        assert!(state.accepts_position(Some(&t.id), Duration::from_millis(500)));

        // AudioClock tracks measured samples without extrapolating stalls; non-seekable/drained/paused guard properly.
        let clock = Arc::new(AudioClock::new(Duration::from_millis(1200)));
        let unknown = PlaybackState {
            status: Status::Playing,
            position: Duration::from_secs(4),
            clock: Some(clock.clone()),
            ..Default::default()
        };
        assert_eq!(unknown.position_now(), Duration::from_millis(1200));
        assert!(!unknown.can_seek());

        let drained = PlaybackState {
            track: Some(t.clone()),
            duration: Duration::from_secs(8),
            sink_empty: true,
            ..unknown.clone()
        };
        assert!(!drained.can_seek());
        assert_eq!(drained.position_now(), Duration::from_secs(4));

        let non_seekable = PlaybackState {
            duration: Duration::from_secs(8),
            input_seekable: false,
            ..unknown
        };
        assert!(!non_seekable.can_seek());

        let playing = PlaybackState {
            status: Status::Playing,
            duration: Duration::from_secs(30),
            clock: Some(clock.clone()),
            ..Default::default()
        };
        assert_eq!(playing.position_now(), Duration::from_millis(1200));
        clock.store(Duration::from_millis(1220));
        assert_eq!(playing.position_now(), Duration::from_millis(1220));
        let paused = PlaybackState {
            status: Status::Paused,
            position: playing.position_now(),
            ..playing.clone()
        };
        clock.store(Duration::from_secs(1));
        assert_eq!(paused.position_now(), Duration::from_millis(1220));
        assert_eq!(playing.position_now(), Duration::from_secs(1));
    }
}
