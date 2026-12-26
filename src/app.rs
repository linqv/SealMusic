use std::{
    any::Any,
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use slint::{Model, ToSharedString};

use crate::{
    config::Config,
    library::{
        Track, TrackId,
        lyrics::{LyricLine, group_for_display},
        metadata::{AmbientCovers, CoverImage},
    },
    online::SearchError,
    player::{
        self,
        command::{Controls, PlayerCommand as Cmd},
        state::{PlaybackEvent as Event, PlaybackState, SharedState, Status},
    },
    slint_types::*,
};

const SEARCH_DEBOUNCE: Duration = Duration::from_millis(120);
const PROGRESS_MIN_STEP_SECS: f32 = 0.25;
const PROGRESS_CLOCK_MARGIN_MS: u64 = 12;
const SEEK_BAR_MAX_STEPS: f32 = 432.0;
const NOW_PLAYING_SEEK_BAR_MAX_STEPS: f32 = 324.0;
const KARAOKE_MIN_TICK_MS: u64 = 16;
const LYRIC_MIN_WAIT_MS: u64 = 8;
const WORD_PROGRESS_MAX_STEPS: f32 = 24.0;

#[derive(Clone, Copy, Debug, PartialEq)]
struct WordSpan {
    start: f32,
    end: f32,
    steps: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KaraokeWordRange {
    start: u32,
    end: u32,
    space_after: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct KaraokeText {
    joined: String,
    ranges: Box<[KaraokeWordRange]>,
}

impl KaraokeText {
    fn from_words(words: &[crate::library::lyrics::DisplayWord]) -> Option<Self> {
        if words.is_empty() {
            return None;
        }
        let cap: usize = words.iter().map(|w| w.text.len() + usize::from(w.space_after)).sum();
        let mut joined = String::with_capacity(cap);
        let mut ranges = Vec::with_capacity(words.len());
        for w in words {
            let start = joined.len() as u32;
            joined.push_str(w.text);
            let end = joined.len() as u32;
            if w.space_after {
                joined.push(' ');
            }
            ranges.push(KaraokeWordRange {
                start,
                end,
                space_after: w.space_after,
            });
        }
        Some(Self {
            joined,
            ranges: ranges.into_boxed_slice(),
        })
    }

    fn slices(&self, word_index: usize) -> Option<(&str, bool, &str, bool, &str)> {
        let cur = *self.ranges.get(word_index)?;
        let (prefix, prefix_space) = if word_index == 0 {
            ("", false)
        } else {
            let prev = self.ranges[word_index - 1];
            (&self.joined[..prev.end as usize], prev.space_after)
        };
        let word = &self.joined[cur.start as usize..cur.end as usize];
        let suffix =
            self.ranges.get(word_index + 1).map_or("", |next| &self.joined[next.start as usize..]);
        Some((prefix, prefix_space, word, cur.space_after, suffix))
    }
}

// Only wrapped, active rows request individual words. Project them from the same
// UTF-8 ranges used for single-line karaoke instead of storing a second word list.
impl Model for KaraokeText {
    type Data = LyricWord;

    fn row_count(&self) -> usize {
        self.ranges.len()
    }

    fn row_data(&self, row: usize) -> Option<LyricWord> {
        let range = self.ranges.get(row)?;
        Some(LyricWord {
            text: self.joined[range.start as usize..range.end as usize].into(),
            space_after: range.space_after,
        })
    }

    fn model_tracker(&self) -> &dyn slint::ModelTracker {
        &IMMUTABLE_TRACKER
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
struct LineTiming {
    start: f32,
    end: f32,
    words: Box<[WordSpan]>,
    sweep_end: f32,
    karaoke: Option<Rc<KaraokeText>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct LyricCursor {
    line_index: i32,
    word_index: i32,
    word_progress: f32,
}

const INACTIVE_CURSOR: LyricCursor = LyricCursor {
    line_index: -1,
    word_index: -1,
    word_progress: 0.0,
};

fn wait_delay(pos: f32, next_ts: Option<f32>) -> Option<Duration> {
    next_ts.map(|ts| {
        let wait_ms = ((f64::from(ts) - f64::from(pos)) * 1000.0).round().max(0.0) as u64;
        Duration::from_millis(wait_ms.max(LYRIC_MIN_WAIT_MS))
    })
}

fn next_progress_delay(
    pos: f32,
    duration: f32,
    can_seek: bool,
    now_playing_visible: bool,
) -> Option<Duration> {
    if !pos.is_finite() || (duration > 0.0 && pos >= duration) {
        return None;
    }
    let pos = pos.max(0.0);
    let mut next_ts = pos.floor() + 1.0;
    if duration > 0.0 {
        next_ts = next_ts.min(duration);
    }
    if can_seek && duration > 0.0 {
        let steps = if now_playing_visible {
            NOW_PLAYING_SEEK_BAR_MAX_STEPS
        } else {
            SEEK_BAR_MAX_STEPS
        };
        let bar_step = (duration / steps).max(PROGRESS_MIN_STEP_SECS);
        let next_bar_ts = ((pos / bar_step).floor() + 1.0) * bar_step;
        next_ts = next_ts.min(next_bar_ts.min(duration));
    }
    let wait_ms = ((f64::from(next_ts) - f64::from(pos)).max(0.0) * 1000.0).round() as u64
        + PROGRESS_CLOCK_MARGIN_MS;
    Some(Duration::from_millis(wait_ms))
}

fn resolve_lyric_step(timeline: &[LineTiming], pos: f32) -> (LyricCursor, Option<Duration>) {
    if timeline.is_empty() {
        return (INACTIVE_CURSOR, None);
    }
    let next_line_idx = timeline.partition_point(|line| line.start <= pos);
    let active_line =
        next_line_idx.checked_sub(1).filter(|&i| pos >= timeline[i].start && pos < timeline[i].end);

    let mut next_ts: Option<f32> = None;
    let mut consider = |ts: f32| {
        if ts.is_finite() && ts > pos {
            next_ts = Some(next_ts.map_or(ts, |cur| cur.min(ts)));
        }
    };
    if let Some(next) = timeline.get(next_line_idx) {
        consider(next.start);
    }

    let Some(li) = active_line else {
        return (INACTIVE_CURSOR, wait_delay(pos, next_ts));
    };

    let line = &timeline[li];
    consider(line.end);

    if line.words.is_empty() || pos < line.words[0].start {
        if let Some(first) = line.words.first() {
            consider(first.start);
        }
        return (
            LyricCursor {
                line_index: li as i32,
                word_index: -1,
                word_progress: 0.0,
            },
            wait_delay(pos, next_ts),
        );
    }

    if pos >= line.sweep_end {
        return (
            LyricCursor {
                line_index: li as i32,
                word_index: line.words.len() as i32,
                word_progress: 1.0,
            },
            wait_delay(pos, next_ts),
        );
    }

    let wi = line.words.partition_point(|w| w.start <= pos).saturating_sub(1);
    let w = line.words[wi];
    if let Some(next_word) = line.words.get(wi + 1) {
        consider(next_word.start);
    }

    if pos >= w.end {
        return (
            LyricCursor {
                line_index: li as i32,
                word_index: wi as i32,
                word_progress: 1.0,
            },
            wait_delay(pos, next_ts),
        );
    }

    let dur = (w.end - w.start).max(0.001);
    let steps = w.steps;
    let raw = ((pos - w.start) / dur).clamp(0.0, 1.0);
    let k = (raw * steps).round();
    let word_progress = k / steps;
    let min_step_ts = pos + KARAOKE_MIN_TICK_MS as f32 / 1000.0;
    let step_ts = if k < steps {
        (w.start + dur * ((k + 0.5) / steps)).max(min_step_ts).min(w.end)
    } else {
        w.end
    };
    consider(step_ts);
    (
        LyricCursor {
            line_index: li as i32,
            word_index: wi as i32,
            word_progress,
        },
        wait_delay(pos, Some(next_ts.unwrap_or(w.end))),
    )
}

fn prev_lyric_target(timeline: &[LineTiming], pos: f32) -> f32 {
    let cutoff = pos - 0.5;
    let idx = timeline.partition_point(|l| l.start < cutoff);
    idx.checked_sub(1).map_or(0.0, |i| timeline[i].start)
}

fn next_lyric_target(timeline: &[LineTiming], pos: f32) -> f32 {
    let cutoff = pos + 0.5;
    let idx = timeline.partition_point(|l| l.start <= cutoff);
    timeline.get(idx).map_or(pos, |l| l.start)
}

fn set_progress(playback: &PlaybackGlobal<'_>, pos: f32) {
    playback.set_progress(pos);
    playback.set_progress_secs(pos as i32);
}

fn apply_karaoke_slices(display: &DisplayGlobal<'_>, timeline: &[LineTiming], cursor: LyricCursor) {
    let (prefix, prefix_space, word, word_space, suffix) = usize::try_from(cursor.line_index)
        .ok()
        .and_then(|li| timeline.get(li)?.karaoke.as_deref())
        .zip(usize::try_from(cursor.word_index).ok())
        .and_then(|(karaoke, wi)| karaoke.slices(wi))
        .unwrap_or_default();
    display.set_active_karaoke_prefix(prefix.into());
    display.set_active_karaoke_prefix_space(prefix_space);
    display.set_active_karaoke_word(word.into());
    display.set_active_karaoke_word_space(word_space);
    display.set_active_karaoke_suffix(suffix.into());
}

fn sync_active_lyric(ui: &MainWindow, sync: &UiSync, pos: f32) -> Option<Duration> {
    let display = ui.global::<DisplayGlobal>();
    let timeline = sync.timeline.borrow();
    let (cursor, delay) = resolve_lyric_step(&timeline, pos);
    let line_changed = cursor.line_index != display.get_active_lyric_index();
    let word_changed = cursor.word_index != display.get_active_word_index();
    display.set_active_lyric_index(cursor.line_index);
    display.set_active_word_index(cursor.word_index);
    if line_changed || word_changed {
        apply_karaoke_slices(&display, &timeline, cursor);
    }
    display.set_active_word_progress(cursor.word_progress);
    delay
}

fn tick_playback(ui: &MainWindow, sync: &Rc<UiSync>) {
    let pos = sync.position_secs();
    if !ui.get_now_playing_sliding() && !ui.global::<PlaybackGlobal>().get_seek_dragging() {
        set_progress(&ui.global::<PlaybackGlobal>(), pos);
    }
    let lyric_delay = if ui.get_lyrics_visible()
        && !ui.get_now_playing_sliding()
        && !sync.timeline.borrow().is_empty()
    {
        Some(sync_active_lyric(ui, sync, pos))
    } else {
        Some(None)
    };
    sync_timers(ui, sync, lyric_delay);
}

fn sync_timers(ui: &MainWindow, sync: &Rc<UiSync>, prefetched_delay: Option<Option<Duration>>) {
    let window_visible = ui.window().is_visible();
    let sliding = ui.get_now_playing_sliding();
    let (duration, can_seek, flowing) = {
        let s = sync.state.borrow();
        let active = window_visible
            && !sliding
            && s.status == Status::Playing
            && !s.sink_empty
            && !s.deferred;
        let flowing = active && s.clock.as_ref().is_some_and(|c| c.is_flowing_or_arm_wake());
        (s.duration.as_secs_f32(), s.can_seek(), flowing)
    };
    if !flowing {
        sync.playback_timer.stop();
        return;
    }
    let pos = sync.position_secs();
    let progress_delay = (!ui.global::<PlaybackGlobal>().get_seek_dragging())
        .then(|| next_progress_delay(pos, duration, can_seek, ui.get_now_playing_visible()))
        .flatten();
    let lyric_delay = prefetched_delay.unwrap_or_else(|| {
        if ui.get_lyrics_visible() && !sync.timeline.borrow().is_empty() {
            sync_active_lyric(ui, sync, pos)
        } else {
            None
        }
    });
    let delay = match (progress_delay, lyric_delay) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let Some(delay) = delay else {
        sync.playback_timer.stop();
        return;
    };
    let weak = ui.as_weak();
    let sync_ref = Rc::clone(sync);
    sync.playback_timer.start(slint::TimerMode::SingleShot, delay, move || {
        if let Some(ui) = weak.upgrade() {
            tick_playback(&ui, &sync_ref);
        }
    });
}

struct ImmutableTracker;

impl slint::ModelTracker for ImmutableTracker {
    fn attach_peer(&self, _peer: slint::ModelPeer) {}
    fn track_row_count_changes(&self) {}
    fn track_row_data_changes(&self, _row: usize) {}
}

static IMMUTABLE_TRACKER: ImmutableTracker = ImmutableTracker;

fn format_clock(secs: u64, pad_minutes: bool) -> slint::SharedString {
    let (mins, rem) = (secs / 60, secs % 60);
    if pad_minutes {
        slint::format!("{mins:02}:{rem:02}")
    } else {
        slint::format!("{mins}:{rem:02}")
    }
}

fn song(t: &Track) -> SongInfo {
    SongInfo {
        id: t.id.0.clone(),
        song_name: t.title.clone(),
        singer: t.artist.clone(),
        album: t.album.clone(),
        duration: format_clock(t.duration.as_secs(), true),
        is_local: t.local_path().is_some(),
    }
}

struct TrackListModel<T>(T);

impl<T: AsRef<[Arc<Track>]> + 'static> Model for TrackListModel<T> {
    type Data = SongInfo;

    fn row_count(&self) -> usize {
        self.0.as_ref().len()
    }

    fn row_data(&self, row: usize) -> Option<SongInfo> {
        self.0.as_ref().get(row).map(|track| song(track))
    }

    fn model_tracker(&self) -> &dyn slint::ModelTracker {
        &IMMUTABLE_TRACKER
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn model(tracks: impl AsRef<[Arc<Track>]> + 'static) -> slint::ModelRc<SongInfo> {
    slint::ModelRc::new(TrackListModel(tracks))
}

fn lyrics_should_project(ui: &MainWindow) -> bool {
    ui.window().is_visible()
        && (ui.get_lyrics_visible() || (ui.get_now_playing_visible() && !ui.get_playlist_visible()))
}

fn project_lyrics(ui: &MainWindow, sync: &UiSync, pos: f32) -> Option<Duration> {
    let raw = sync.raw_lyrics.borrow();
    let grouped = group_for_display(&raw, sync.duration_secs());
    let mut times = Vec::with_capacity(grouped.len());
    let mut lyrics = Vec::with_capacity(grouped.len());
    for line in grouped {
        let word_spans: Box<[_]> = line
            .words
            .iter()
            .map(|w| {
                let steps =
                    ((w.text.chars().count() * 8) as f32).clamp(8.0, WORD_PROGRESS_MAX_STEPS);
                WordSpan {
                    start: w.time,
                    end: (w.time + w.duration).max(w.time + 0.001),
                    steps,
                }
            })
            .collect();
        let sweep_end = word_spans.iter().map(|w| w.end).fold(line.time, f32::max);
        let karaoke = KaraokeText::from_words(&line.words).map(Rc::new);
        let words = karaoke.as_ref().map_or_else(slint::ModelRc::default, |k| Rc::clone(k).into());
        times.push(LineTiming {
            start: line.time,
            end: line.end_time,
            words: word_spans,
            sweep_end,
            karaoke,
        });
        lyrics.push(LyricItem {
            time: line.time,
            text: line.text.into(),
            translation: line.translation.into(),
            words,
        });
    }
    drop(raw);
    *sync.timeline.borrow_mut() = Rc::from(times);
    sync.lyrics_projected.set(true);
    let delay = sync_active_lyric(ui, sync, pos);
    ui.global::<DisplayGlobal>().set_lyrics(slint::ModelRc::new(slint::VecModel::from(lyrics)));
    delay
}

fn clear_lyrics_projection(ui: &MainWindow, sync: &UiSync) {
    if !sync.lyrics_projected.replace(false) {
        return;
    }
    *sync.timeline.borrow_mut() = Rc::from([]);
    let display = ui.global::<DisplayGlobal>();
    display.set_lyrics(Default::default());
    display.set_active_lyric_index(-1);
    display.set_active_word_index(-1);
    display.set_active_word_progress(0.0);
    apply_karaoke_slices(&display, &[], INACTIVE_CURSOR);
}

fn sync_lyrics_projection(ui: &MainWindow, sync: &UiSync, pos: f32) -> Option<Option<Duration>> {
    if !lyrics_should_project(ui) {
        clear_lyrics_projection(ui, sync);
        Some(None)
    } else if !sync.lyrics_projected.get() {
        Some(project_lyrics(ui, sync, pos))
    } else {
        None
    }
}

fn refresh_lyrics(ui: &MainWindow, sync: &Rc<UiSync>, pos: f32) {
    let lyrics_visible = ui.get_lyrics_visible();
    let delay = sync_lyrics_projection(ui, sync, pos)
        .or_else(|| lyrics_visible.then(|| sync_active_lyric(ui, sync, pos)));
    if lyrics_visible {
        ui.invoke_follow_lyrics();
    }
    sync_timers(ui, sync, delay);
}

fn set_playlist_projection(ui: &MainWindow, controls: &Controls, visible: bool) {
    if !visible {
        ui.global::<DisplayGlobal>().set_playlist(Default::default());
    }
    controls.send(Cmd::SetPlaylistVisible(visible));
}

fn set_cover_art(
    display: &DisplayGlobal<'_>,
    cover: Option<CoverImage>,
    ambient: Option<AmbientCovers>,
) {
    display.set_album_image(cover.map(CoverImage::into_slint_image).unwrap_or_default());
    display.set_has_ambient_image(ambient.is_some());
    let (dark, light) = ambient
        .map(|a| (slint::Image::from_rgb8(a.dark), slint::Image::from_rgb8(a.light)))
        .unwrap_or_default();
    display.set_ambient_dark_image(dark);
    display.set_ambient_light_image(light);
}

fn show_window(ui: &MainWindow, sync: &Rc<UiSync>) {
    #[cfg(not(target_os = "linux"))]
    ui.window().set_minimized(false);
    let _ = ui.show();
    if sync.window_hidden.replace(false) {
        sync.controls.send(Cmd::ReloadDetails);
    }
    set_playlist_projection(
        ui,
        &sync.controls,
        ui.get_playlist_visible() && ui.window().is_visible(),
    );
    let pos = sync.position_secs();
    set_progress(&ui.global::<PlaybackGlobal>(), pos);
    refresh_lyrics(ui, sync, pos);
}

// Use the worker's monotonic deadlines, not a count of UI ticks. Only refresh the
// status messages while waiting; the track model and scroll position stay intact.
fn catalog_status(
    ui: &MainWindow,
    sync: &Rc<UiSync>,
    retry_at: Option<Instant>,
    failures: Vec<(&'static str, SearchError)>,
) {
    sync.catalog_timer.stop();
    let update = move |ui: &MainWindow| {
        let now = Instant::now();
        let seconds = |at: Option<Instant>| {
            at.map_or(0, |at| at.saturating_duration_since(now).as_secs_f64().ceil() as i32)
        };
        let lx = ui.global::<OnlineGlobal>();
        let messages: Vec<_> = failures
            .iter()
            .map(|&(source, err)| {
                let mut message = SearchFailure {
                    source: source.into(),
                    ..Default::default()
                };
                message.issue = match err {
                    SearchError::Timeout => SearchIssue::Timeout,
                    SearchError::Network => SearchIssue::Network,
                    SearchError::Http(code) => {
                        message.code = code.to_shared_string();
                        SearchIssue::Http
                    }
                    SearchError::Platform(code) => {
                        message.code = code.to_shared_string();
                        SearchIssue::Platform
                    }
                    SearchError::RateLimited(at) => {
                        message.seconds = seconds(at);
                        SearchIssue::RateLimited
                    }
                    SearchError::InvalidResponse => SearchIssue::InvalidResponse,
                    SearchError::BodyTooLarge => SearchIssue::BodyTooLarge,
                };
                message
            })
            .collect();
        let wait = seconds(retry_at);
        let ticking = wait > 0 || messages.iter().any(|m| m.seconds > 0);
        lx.set_catalog_retry_seconds(wait);
        lx.set_catalog_can_retry(messages.iter().any(|m| m.seconds == 0));
        lx.set_catalog_failures(slint::ModelRc::new(slint::VecModel::from(messages)));
        ticking
    };
    if update(ui) {
        let weak = ui.as_weak();
        let state = Rc::downgrade(sync);
        sync.catalog_timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
            if let Some(ui) = weak.upgrade()
                && !update(&ui)
                && let Some(sync) = state.upgrade()
            {
                sync.catalog_timer.stop();
            }
        });
    }
}

fn apply(ui: &MainWindow, event: Event, sync: &Rc<UiSync>) {
    let display = ui.global::<DisplayGlobal>();
    let playback = ui.global::<PlaybackGlobal>();
    match event {
        Event::State(s, seeked) => {
            let prev_duration = sync.duration_secs();
            *sync.state.borrow_mut() = Arc::clone(&s);
            sync.settle_seek(&s);
            let new_duration = s.duration.as_secs_f32();
            display.set_current_song(s.track.as_deref().map(song).unwrap_or_default());
            playback.set_can_seek(s.can_seek());
            playback.set_paused(s.status != Status::Playing);
            playback.set_duration(new_duration);
            let pos = sync
                .pending_seek_target()
                .or(seeked)
                .unwrap_or_else(|| s.position_now())
                .as_secs_f32();
            set_progress(&playback, pos);
            playback.set_volume(s.volume);
            playback.set_loop_mode(s.loop_mode.into());
            playback.set_shuffle(s.shuffle);
            playback
                .set_audio_quality(s.audio_quality.map(|q| q.display_label()).unwrap_or_default());
            let delay = if sync.lyrics_projected.get() {
                if (new_duration - prev_duration).abs() > f32::EPSILON
                    && !sync.raw_lyrics.borrow().is_empty()
                {
                    Some(project_lyrics(ui, sync, pos))
                } else {
                    Some(sync_active_lyric(ui, sync, pos))
                }
            } else {
                Some(None)
            };
            if ui.get_lyrics_visible() && seeked.is_some() {
                ui.invoke_follow_lyrics();
            }
            sync_timers(ui, sync, delay);
        }
        Event::Playlist(tracks) => {
            if ui.get_playlist_visible() && ui.window().is_visible() {
                display.set_playlist(model(tracks));
            }
        }
        Event::Details {
            details,
            lyrics,
            position,
            cover_changed,
        } => {
            if sync.window_hidden.get() {
                return;
            }
            if cover_changed {
                set_cover_art(&display, details.cover, details.ambient);
            }
            let delay = if let Some(lyrics) = lyrics {
                *sync.raw_lyrics.borrow_mut() = lyrics;
                if lyrics_should_project(ui) {
                    Some(project_lyrics(ui, sync, position.as_secs_f32()))
                } else {
                    clear_lyrics_projection(ui, sync);
                    Some(None)
                }
            } else {
                None
            };
            sync_timers(ui, sync, delay);
        }
        Event::Folders(dirs) => {
            display.set_song_dirs(slint::ModelRc::new(slint::VecModel::from(
                dirs.iter().map(|dir| dir.display().to_shared_string()).collect::<Vec<_>>(),
            )));
        }
        Event::Library(key, asc, tracks) => {
            display.set_sort_key(key.into());
            display.set_sort_ascending(asc);
            display.set_library_songs(model(tracks));
            log::info!("Library ready");
        }
        Event::Collections(selected, names, tracks) => {
            let collections = ui.global::<CollectionsGlobal>();
            if collections.get_selected() != selected as i32 {
                display.set_gallery_viewport_y(0.);
            }
            collections.set_names(slint::ModelRc::new(slint::VecModel::from(
                std::iter::once(slint::SharedString::default())
                    .chain(names.into_iter().map(Into::into))
                    .collect::<Vec<_>>(),
            )));
            collections.set_selected(selected as i32);
            collections.set_songs(model(tracks));
        }
        Event::Likes(liked) => {
            *sync.liked.borrow_mut() = liked.into_iter().map(|id| id.0).collect();
            let collections = ui.global::<CollectionsGlobal>();
            collections.set_likes_revision(collections.get_likes_revision().wrapping_add(1));
        }
        Event::CollectionSaveFailed => ui.invoke_show_collection_save_error(),
        Event::Results(v) => display.set_search_results(model(v)),
        Event::Catalog(view) => {
            let lx = ui.global::<OnlineGlobal>();
            lx.set_catalog_source(view.source.into());
            lx.set_catalog_query(view.query.into());
            lx.set_catalog_page(view.page as i32);
            lx.set_catalog_busy(view.busy);
            lx.set_catalog_next(view.has_next);
            catalog_status(ui, sync, view.retry_at, view.failures);
            lx.set_catalog_rows(model(view.rows));
        }
        Event::Script(script, saved, importing) => {
            let lx = ui.global::<OnlineGlobal>();
            lx.set_active_script(script.as_ref().map(|s| s.id.as_str()).unwrap_or_default().into());
            lx.set_active_script_name(script.as_ref().map(|s| s.name()).unwrap_or_default().into());
            lx.set_enabled(script.as_ref().is_some_and(|s| s.enabled));
            lx.set_importing(importing);
            lx.set_local_playback(script.as_ref().is_some_and(|s| s.supports_local("musicUrl")));
            let mut scripts: Vec<_> = script.into_iter().chain(saved).collect();
            scripts.sort_by(|a, b| a.name().cmp(b.name()).then_with(|| a.id.cmp(&b.id)));
            lx.set_scripts(slint::ModelRc::new(slint::VecModel::from(
                scripts
                    .into_iter()
                    .map(|script| SelectOption {
                        label: script.name().into(),
                        details: script.summary().into(),
                        value: script.id.into(),
                    })
                    .collect::<Vec<_>>(),
            )));
        }
        Event::Loading(label, paused) => {
            let lx = ui.global::<OnlineGlobal>();
            lx.set_loading(label.into());
            lx.set_loading_paused(paused);
        }
        Event::UpdateAlert(alert) => {
            let url = alert.url.unwrap_or_default();
            let message = if url.is_empty() {
                alert.log
            } else {
                format!("{}\n\n{url}", alert.log)
            };
            ui.set_update_message(message.into());
            ui.set_update_url(url.into());
            ui.invoke_show_source_update();
        }
        Event::OnlineFailure((issue, detail)) => {
            ui.set_operation_error_message(
                ui.global::<OnlineGlobal>().invoke_issue_text(issue, detail.into()),
            );
            ui.invoke_show_operation_error();
        }
        Event::Error(msg) => {
            ui.set_operation_error_message(msg.into());
            ui.invoke_show_operation_error();
        }
        #[cfg(target_os = "linux")]
        Event::Raise => show_window(ui, sync),
        #[cfg(target_os = "linux")]
        Event::Quit => {
            let _ = slint::quit_event_loop();
        }
    }
}

/// A UI seek already shown on the progress bar but not yet confirmed by the worker.
struct PendingSeek {
    track: TrackId,
    target: Duration,
    /// `SeekTo` commands sent and not yet answered; the worker broadcasts once per command.
    unanswered: u32,
}

struct UiSync {
    controls: Controls,
    state: RefCell<Arc<PlaybackState>>,
    playback_timer: slint::Timer,
    catalog_timer: slint::Timer,
    timeline: RefCell<Rc<[LineTiming]>>,
    raw_lyrics: RefCell<Arc<[LyricLine]>>,
    liked: RefCell<HashSet<slint::SharedString>>,
    pending_seek: RefCell<Option<PendingSeek>>,
    lyrics_projected: Cell<bool>,
    window_hidden: Cell<bool>,
}

impl UiSync {
    fn position_secs(&self) -> f32 {
        self.pending_seek_target()
            .unwrap_or_else(|| self.state.borrow().position_now())
            .as_secs_f32()
    }

    fn duration_secs(&self) -> f32 {
        self.state.borrow().duration.as_secs_f32()
    }

    fn pending_seek_target(&self) -> Option<Duration> {
        self.pending_seek.borrow().as_ref().map(|seek| seek.target)
    }

    /// Holds `target` until the worker answers, so the bar does not fall back to the
    /// stale snapshot position in between. Returns `false` if the snapshot rejects it.
    fn hold_seek(&self, track: &TrackId, target: Duration) -> bool {
        if !self.state.borrow().accepts_position(Some(track), target) {
            return false;
        }
        let mut pending = self.pending_seek.borrow_mut();
        let unanswered = pending.as_ref().map_or(0, |seek| seek.unanswered) + 1;
        *pending = Some(PendingSeek {
            track: track.clone(),
            target,
            unanswered,
        });
        true
    }

    fn settle_seek(&self, state: &PlaybackState) {
        let mut pending = self.pending_seek.borrow_mut();
        if let Some(seek) = pending.as_mut() {
            seek.unanswered = seek.unanswered.saturating_sub(1);
            if seek.unanswered == 0 || !state.accepts_position(Some(&seek.track), seek.target) {
                *pending = None;
            }
        }
    }
}

thread_local! {
    static GUI_SYNC: RefCell<Option<(slint::Weak<MainWindow>, Rc<UiSync>)>> =
        const { RefCell::new(None) };
}

fn wake_ui_timers() {
    let _ = slint::invoke_from_event_loop(|| {
        let entry = GUI_SYNC.with(|cell| cell.borrow().clone());
        if let Some((weak, sync)) = entry
            && let Some(ui) = weak.upgrade()
        {
            tick_playback(&ui, &sync);
        }
    });
}

fn register_callbacks(
    ui: &MainWindow,
    tray: Option<&AppTray>,
    can_run_hidden: Arc<AtomicBool>,
    sync: &Rc<UiSync>,
) {
    let controls = &sync.controls;
    macro_rules! on_cmd {
        ($target:expr, $method:ident, || $cmd:expr) => {{
            let tx = controls.clone();
            $target.$method(move || tx.send($cmd));
        }};
        ($target:expr, $method:ident, |$($arg:ident),+| $cmd:expr) => {{
            let tx = controls.clone();
            $target.$method(move |$($arg),+| tx.send($cmd));
        }};
    }

    let collections = ui.global::<CollectionsGlobal>();
    let sync_ref = Rc::clone(sync);
    collections.on_is_liked_track(move |_rev, id| sync_ref.liked.borrow().contains(&id));
    on_cmd!(collections, on_select_collection, |i| Cmd::SelectCollection(i as usize));
    on_cmd!(collections, on_create_collection, |name| Cmd::CreateCollection(name.into()));
    on_cmd!(collections, on_toggle_like, |id| Cmd::ToggleLike(TrackId(id)));
    on_cmd!(collections, on_add_to_collection, |i, id| Cmd::AddToCollection(
        i as usize,
        TrackId(id)
    ));
    on_cmd!(collections, on_remove_from_collection, |i, id| {
        Cmd::RemoveFromCollection(i as usize, TrackId(id))
    });
    on_cmd!(collections, on_play_collection_track, |i, id, via_lx| {
        Cmd::PlayCollectionTrack(i as usize, TrackId(id), via_lx)
    });

    let playback = ui.global::<PlaybackGlobal>();
    on_cmd!(playback, on_toggle_play, || Cmd::TogglePlayPause);
    on_cmd!(playback, on_play_next, || Cmd::Next);
    on_cmd!(playback, on_play_prev, || Cmd::Previous);
    on_cmd!(playback, on_switch_mode, |m| Cmd::SetLoopMode(m.into()));
    on_cmd!(playback, on_set_shuffle, |s| Cmd::SetShuffle(s));
    on_cmd!(playback, on_change_volume, |v| Cmd::SetVolume(v));
    playback.on_format_duration(|dura| format_clock(dura as u64, false));

    on_cmd!(ui, on_play, |t| Cmd::PlayTrack(TrackId(t.id)));
    on_cmd!(ui, on_play_playlist_track, |id| Cmd::PlayPlaylistTrack(TrackId(id)));
    on_cmd!(ui, on_seek_relative, |secs| Cmd::SeekRelative(i64::from(secs) * 1_000_000));
    on_cmd!(ui, on_sort_song_list, |k, a| Cmd::Sort(k.into(), a));

    let tx = controls.clone();
    let weak = ui.as_weak();
    let sync_ref = Rc::clone(sync);
    ui.on_change_progress(move |seconds| {
        let (Some(ui), Ok(position)) = (weak.upgrade(), Duration::try_from_secs_f32(seconds))
        else {
            return;
        };
        let track = ui.global::<DisplayGlobal>().get_current_song().id;
        if track.is_empty() {
            return;
        }
        let track = TrackId(track);
        // The f32 round trip of the duration can land a few microseconds past the end.
        let position = position.min(sync_ref.state.borrow().duration);
        if sync_ref.hold_seek(&track, position) {
            set_progress(&ui.global::<PlaybackGlobal>(), position.as_secs_f32());
        }
        tx.send(Cmd::SeekTo(Some(track), position));
    });
    let tx = controls.clone();
    let search_timer = Rc::new(slint::Timer::default());
    let pending_query = Rc::new(RefCell::new(String::new()));
    ui.on_search_songs(move |q| {
        let query: String = q.into();
        if query.is_empty() {
            search_timer.stop();
            pending_query.borrow_mut().clear();
            tx.send(Cmd::Search(query));
            return;
        }
        *pending_query.borrow_mut() = query;
        let tx = tx.clone();
        let pending = Rc::clone(&pending_query);
        search_timer.start(slint::TimerMode::SingleShot, SEARCH_DEBOUNCE, move || {
            tx.send(Cmd::Search(pending.borrow().clone()));
        });
    });

    let lx = ui.global::<OnlineGlobal>();
    lx.on_is_blank(|q| q.trim().is_empty());
    on_cmd!(lx, on_search_catalog, |source, q, page| {
        Cmd::SearchCatalog(source.into(), q.into(), page as u32)
    });
    on_cmd!(lx, on_retry_catalog, || Cmd::RetryCatalog);
    on_cmd!(lx, on_cancel_catalog, || Cmd::CancelCatalog);
    on_cmd!(lx, on_play_catalog, |id| Cmd::PlayCatalog(TrackId(id)));
    on_cmd!(lx, on_play_local_source, |id| Cmd::PlayLocalSource(TrackId(id)));
    on_cmd!(lx, on_select_script, |id| Cmd::SelectScript(id.into()));
    on_cmd!(lx, on_remove_script, |id| Cmd::RemoveScript(id.into()));
    on_cmd!(lx, on_enable_script, |enabled| Cmd::EnableScript(enabled));
    on_cmd!(lx, on_set_quality, |quality| Cmd::SetOnlineQuality(quality.into()));
    let tx = controls.clone();
    let weak = ui.as_weak();
    lx.on_import_script(move || {
        let mut dialog = rfd::FileDialog::new().add_filter("JavaScript", &["js"]);
        if let Some(ui) = weak.upgrade() {
            dialog = dialog.set_parent(&ui.window().window_handle());
        }
        if let Some(path) = dialog.pick_file() {
            tx.send(Cmd::ImportScript(path));
        }
    });
    let tx = controls.clone();
    ui.on_page_changed(move |page| {
        if page != 1 {
            tx.send(Cmd::AbortCatalogSearch);
        }
    });

    let tx = controls.clone();
    let weak = ui.as_weak();
    on_cmd!(ui, on_remove_folder, |path| Cmd::RemoveFolder(path.as_str().into()));
    on_cmd!(ui, on_rescan_folders, || Cmd::Refresh);
    ui.on_add_folders(move || {
        let mut dialog = rfd::FileDialog::new();
        if let Some(ui) = weak.upgrade() {
            dialog = dialog.set_parent(&ui.window().window_handle());
        }
        if let Some(dirs) = dialog.pick_folders() {
            tx.send(Cmd::AddFolders(dirs));
        }
    });
    ui.on_set_lang(|lang| {
        if let Err(e) = slint::select_bundled_translation(&lang) {
            log::warn!("Language: {e:?}");
        }
    });
    let weak = ui.as_weak();
    ui.on_set_follow_system_theme(move || {
        if let Some(ui) = weak.upgrade() {
            ui.invoke_follow_system_palette();
        }
    });
    let weak = ui.as_weak();
    let sync_ref = Rc::clone(sync);
    ui.on_lyrics_visibility_changed(move || {
        if let Some(ui) = weak.upgrade() {
            let pos = sync_ref.position_secs();
            if ui.get_lyrics_visible() {
                set_progress(&ui.global::<PlaybackGlobal>(), pos);
            }
            refresh_lyrics(&ui, &sync_ref, pos);
        }
    });
    let weak = ui.as_weak();
    let tx = controls.clone();
    ui.on_playlist_visibility_changed(move || {
        if let Some(ui) = weak.upgrade() {
            set_playlist_projection(
                &ui,
                &tx,
                ui.get_playlist_visible() && ui.window().is_visible(),
            );
        }
    });
    let weak = ui.as_weak();
    let sync_ref = Rc::clone(sync);
    ui.on_now_playing_visibility_changed(move || {
        if let Some(ui) = weak.upgrade() {
            let delay = sync_lyrics_projection(&ui, &sync_ref, sync_ref.position_secs());
            sync_timers(&ui, &sync_ref, delay);
        }
    });
    let weak = ui.as_weak();
    let sync_ref = Rc::clone(sync);
    ui.on_now_playing_sliding_changed(move || {
        if let Some(ui) = weak.upgrade() {
            let delay = if !ui.get_now_playing_sliding() {
                let pos = sync_ref.position_secs();
                set_progress(&ui.global::<PlaybackGlobal>(), pos);
                ui.get_lyrics_visible().then(|| sync_active_lyric(&ui, &sync_ref, pos))
            } else {
                Some(None)
            };
            sync_timers(&ui, &sync_ref, delay);
        }
    });
    let weak = ui.as_weak();
    let sync_ref = Rc::clone(sync);
    ui.on_seek_dragging_changed(move || {
        if let Some(ui) = weak.upgrade() {
            if !ui.global::<PlaybackGlobal>().get_seek_dragging() && !ui.get_now_playing_sliding() {
                set_progress(&ui.global::<PlaybackGlobal>(), sync_ref.position_secs());
            }
            sync_timers(&ui, &sync_ref, None);
        }
    });
    let sync_ref = Rc::clone(sync);
    ui.on_prev_lyric_time(move || {
        prev_lyric_target(&sync_ref.timeline.borrow(), sync_ref.position_secs())
    });
    let sync_ref = Rc::clone(sync);
    ui.on_next_lyric_time(move || {
        next_lyric_target(&sync_ref.timeline.borrow(), sync_ref.position_secs())
    });
    ui.on_quit(|| {
        let _ = slint::quit_event_loop();
    });
    let sync_ref = Rc::clone(sync);
    let weak = ui.as_weak();
    ui.window().on_close_requested(move || {
        sync_ref.playback_timer.stop();
        let run_hidden = can_run_hidden.load(Ordering::Acquire);
        if let Some(ui) = weak.upgrade() {
            set_playlist_projection(&ui, &sync_ref.controls, false);
            clear_lyrics_projection(&ui, &sync_ref);
            if run_hidden {
                sync_ref.window_hidden.set(true);
                *sync_ref.raw_lyrics.borrow_mut() = Arc::from([]);
                set_cover_art(&ui.global::<DisplayGlobal>(), None, None);
            }
        }
        if !run_hidden {
            let _ = slint::quit_event_loop();
        }
        slint::CloseRequestResponse::HideWindow
    });
    ui.on_open_url_in_browser(|url| {
        if let Err(err) = open::that(&url) {
            log::warn!("Could not open browser: {}", err.kind());
        }
    });

    let Some(tray) = tray else {
        return;
    };
    let weak = ui.as_weak();
    let sync_ref = Rc::clone(sync);
    tray.on_show_window(move || {
        if let Some(ui) = weak.upgrade() {
            show_window(&ui, &sync_ref);
        }
    });
    on_cmd!(tray, on_toggle_play, || Cmd::TogglePlayPause);
    on_cmd!(tray, on_stop, || Cmd::Stop);
    on_cmd!(tray, on_next, || Cmd::Next);
    on_cmd!(tray, on_previous, || Cmd::Previous);
    on_cmd!(tray, on_rescan_songs, || Cmd::Refresh);
    tray.on_exit_app(|| {
        let _ = slint::quit_event_loop();
    });
}

#[cfg(target_os = "linux")]
fn select_renderer() -> Result<(), slint::PlatformError> {
    let backend = std::env::var("SLINT_BACKEND").unwrap_or_default();
    let winit = || slint::BackendSelector::new().backend_name("winit".into());
    match backend.to_ascii_lowercase().as_str() {
        "" | "winit" | "femtovg" | "winit-femtovg" => {
            winit().renderer_name("femtovg".into()).require_opengl_es().select()
        }
        _ => Err(format!("Unsupported SLINT_BACKEND value {backend:?}. Use winit-femtovg.").into()),
    }
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let start = Instant::now();
    #[cfg(target_os = "linux")]
    crate::integrations::mpris::sweep_stale_covers();
    let cfg = Config::load();
    #[cfg(target_os = "linux")]
    select_renderer()?;
    let ui = MainWindow::new()?;
    #[cfg(target_os = "linux")]
    slint::set_xdg_app_id(crate::APP_ID)?;
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.set_current_page(cfg.current_page);
    ui.set_sidebar_expanded(cfg.sidebar_expanded);
    let display = ui.global::<DisplayGlobal>();
    display.set_lang(cfg.lang.as_str().into());
    let _ = slint::select_bundled_translation(&cfg.lang);
    display.set_follow_system_theme(cfg.follow_system_theme);
    ui.global::<Theme>().set_cover_recoloring(cfg.cover_recoloring);
    let lx = ui.global::<OnlineGlobal>();
    lx.set_quality(cfg.online_quality.as_str().into());
    lx.set_search_source(cfg.online_search_source.as_str().into());
    if cfg.follow_system_theme {
        ui.invoke_follow_system_palette();
    } else {
        ui.invoke_set_light_theme(cfg.light_ui);
    }
    display.set_app_font_family(
        if cfg!(windows) {
            "Microsoft YaHei UI"
        } else if cfg!(target_os = "macos") {
            "PingFang SC"
        } else {
            "Noto Sans CJK SC"
        }
        .into(),
    );
    ui.global::<PlaybackGlobal>().set_paused(true);
    let tray = AppTray::new().map_err(|e| log::warn!("Tray unavailable: {e}")).ok();
    let (controls, rx) = Controls::channel();
    let shared = SharedState::default();
    let can_run_hidden = Arc::new(AtomicBool::new(tray.is_some()));
    let sync = Rc::new(UiSync {
        controls: controls.clone(),
        state: RefCell::new(Arc::new(PlaybackState::default())),
        playback_timer: slint::Timer::default(),
        catalog_timer: slint::Timer::default(),
        timeline: RefCell::new(Rc::from([])),
        raw_lyrics: RefCell::new(Arc::from([])),
        liked: RefCell::new(HashSet::new()),
        pending_seek: RefCell::new(None),
        lyrics_projected: Cell::new(false),
        window_hidden: Cell::new(false),
    });
    GUI_SYNC.with(|cell| *cell.borrow_mut() = Some((ui.as_weak(), Rc::clone(&sync))));
    player::set_ui_waker(wake_ui_timers);
    register_callbacks(&ui, tray.as_ref(), can_run_hidden.clone(), &sync);
    #[cfg(target_os = "linux")]
    let (desktop, service) =
        crate::integrations::mpris::start(controls.clone(), shared.clone(), can_run_hidden);
    let mut scroll_y = Some(cfg.gallery_viewport_y);
    let worker = player::start(cfg, shared, rx, move |event| {
        #[cfg(target_os = "linux")]
        if let Event::State(_, seeked) = &event {
            let _ = desktop.send(*seeked);
        }
        let restore = if matches!(event, Event::Collections(..)) {
            scroll_y.take()
        } else {
            None
        };
        let _ = slint::invoke_from_event_loop(move || {
            let entry = GUI_SYNC.with(|cell| cell.borrow().clone());
            if let Some((weak, sync)) = entry
                && let Some(ui) = weak.upgrade()
            {
                apply(&ui, event, &sync);
                if let Some(y) = restore {
                    ui.global::<DisplayGlobal>().set_gallery_viewport_y(y);
                }
            }
        });
    });
    ui.show()?;
    log::info!("Window ready in {:?}", start.elapsed());
    let run = slint::run_event_loop_until_quit();
    if let Err(err) = ui.hide() {
        log::warn!("Hiding window on exit: {err}");
    }
    controls.send(Cmd::Shutdown);
    let mut cfg = worker.join().map_err(|_| "Playback worker failed")?;
    #[cfg(target_os = "linux")]
    if service.join().is_err() {
        log::warn!("MPRIS worker failed");
    }
    GUI_SYNC.with(|cell| cell.borrow_mut().take());
    cfg.lang = display.get_lang().into();
    cfg.light_ui = display.get_light_ui();
    cfg.follow_system_theme = display.get_follow_system_theme();
    cfg.cover_recoloring = ui.global::<Theme>().get_cover_recoloring();
    cfg.current_page = ui.get_current_page();
    cfg.sidebar_expanded = ui.get_sidebar_expanded();
    cfg.gallery_viewport_y = display.get_gallery_viewport_y();
    cfg.online_search_source = ui.global::<OnlineGlobal>().get_search_source().into();
    cfg.save()?;
    run?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        KARAOKE_MIN_TICK_MS, KaraokeText, LYRIC_MIN_WAIT_MS, LineTiming, LyricCursor,
        WORD_PROGRESS_MAX_STEPS, WordSpan, next_lyric_target, next_progress_delay,
        prev_lyric_target, resolve_lyric_step,
    };

    fn plain_line(start: f32, end: f32) -> LineTiming {
        LineTiming {
            start,
            end,
            words: Box::new([]),
            sweep_end: start,
            karaoke: None,
        }
    }

    fn timed_line(start: f32, end: f32, words: &[(f32, f32)]) -> LineTiming {
        let words: Box<[_]> = words
            .iter()
            .map(|&(s, e)| WordSpan {
                start: s,
                end: e,
                steps: WORD_PROGRESS_MAX_STEPS,
            })
            .collect();
        let sweep_end = words.iter().map(|w| w.end).fold(start, f32::max);
        LineTiming {
            start,
            end,
            words,
            sweep_end,
            karaoke: None,
        }
    }

    fn cursor(line_index: i32, word_index: i32, word_progress: f32) -> LyricCursor {
        LyricCursor {
            line_index,
            word_index,
            word_progress,
        }
    }

    #[test]
    fn find_active_lyric_handles_boundaries_gaps_and_bilingual_duplicates() {
        let timeline = vec![
            plain_line(1.0, 1.0),
            plain_line(1.0, 3.0),
            plain_line(3.0, 5.0),
            plain_line(8.0, 108.0),
        ];
        let active = |lines: &[LineTiming], pos| resolve_lyric_step(lines, pos).0.line_index;
        assert_eq!(active(&[], 1.0), -1);
        for (pos, expected) in
            [(0.5, -1), (1.0, 1), (2.5, 1), (3.0, 2), (6.0, -1), (8.0, 3), (108.0, -1)]
        {
            assert_eq!(active(&timeline, pos), expected);
        }

        assert_eq!(prev_lyric_target(&timeline, 0.5), 0.0);
        assert_eq!(prev_lyric_target(&timeline, 3.2), 1.0);
        assert_eq!(prev_lyric_target(&timeline, 9.0), 8.0);
        assert_eq!(next_lyric_target(&timeline, 0.2), 1.0);
        assert_eq!(next_lyric_target(&timeline, 2.6), 8.0);
        assert_eq!(next_lyric_target(&timeline, 9.0), 9.0);
    }

    #[test]
    fn resolve_lyric_cursor_and_next_delay_sleep_between_plain_lines_and_sweep_adaptively() {
        let timeline = vec![
            plain_line(1.0, 4.0),
            timed_line(5.0, 12.0, &[(5.2, 5.6), (5.8, 6.2), (6.4, 8.8)]),
        ];
        let step = |pos| resolve_lyric_step(&timeline, pos);

        assert_eq!(step(0.5), (cursor(-1, -1, 0.0), Some(Duration::from_millis(500))));
        assert_eq!(step(1.2), (cursor(0, -1, 0.0), Some(Duration::from_millis(2800))));
        assert_eq!(step(3.7).1, Some(Duration::from_millis(300)));
        assert_eq!(step(5.0), (cursor(1, -1, 0.0), Some(Duration::from_millis(200))));

        // Short 400ms word clamps to KARAOKE_MIN_TICK_MS; near word end wakes at word end.
        let (mid_word, mid_delay) = step(5.4);
        assert_eq!((mid_word.line_index, mid_word.word_index), (1, 0));
        assert!((mid_word.word_progress - 0.5).abs() < 1e-4);
        assert_eq!(mid_delay, Some(Duration::from_millis(KARAOKE_MIN_TICK_MS)));
        assert_eq!(step(5.59).1, Some(Duration::from_millis(10.max(LYRIC_MIN_WAIT_MS))));

        // Sustained 2.4s word wakes directly at the next step boundary; gaps and post-sweep sleep full duration.
        let (_, sustained_delay) = step(6.46);
        assert!(
            (Duration::from_millis(85)..=Duration::from_millis(95))
                .contains(&sustained_delay.unwrap())
        );
        assert_eq!(step(5.65), (cursor(1, 0, 1.0), Some(Duration::from_millis(150))));
        assert_eq!(step(9.5), (cursor(1, 3, 1.0), Some(Duration::from_millis(2500))));
        assert_eq!(step(12.5).1, None);
    }

    #[test]
    fn progress_deadline_sleeps_until_next_second_or_seek_bar_step() {
        // Non-seekable or unknown-duration streams wake only on whole-second boundaries (+ margin).
        assert_eq!(next_progress_delay(0.0, 0.0, false, false), Some(Duration::from_millis(1012)));
        assert_eq!(next_progress_delay(4.3, 180.0, false, true), Some(Duration::from_millis(712)));

        // Long 600s track on NowPlaying (324px -> ~1.85s/px): whole-second boundary (1.0s) wins.
        assert_eq!(next_progress_delay(0.0, 600.0, true, true), Some(Duration::from_millis(1012)));

        // 240s track on NowPlaying (240 / 324 ~= 0.7407s/px): pixel step wakes once before 1.0s.
        let first = next_progress_delay(0.0, 240.0, true, true).unwrap();
        assert!((Duration::from_millis(750)..=Duration::from_millis(756)).contains(&first));

        // Past or at track end schedules no further wakeups.
        assert_eq!(next_progress_delay(240.0, 240.0, true, false), None);
    }

    #[test]
    fn karaoke_text_slices_preserve_word_boundaries() {
        use slint::Model;

        use crate::library::lyrics::DisplayWord;

        let words = vec![
            DisplayWord {
                time: 1.0,
                duration: 0.5,
                text: "was",
                space_after: true,
            },
            DisplayWord {
                time: 1.5,
                duration: 0.5,
                text: "heißt",
                space_after: true,
            },
            DisplayWord {
                time: 2.0,
                duration: 0.5,
                text: "Wirklichkeit?",
                space_after: false,
            },
        ];
        let kt = KaraokeText::from_words(&words).unwrap();
        assert_eq!(kt.slices(0), Some(("", false, "was", true, "heißt Wirklichkeit?")));
        assert_eq!(kt.slices(1), Some(("was", true, "heißt", true, "Wirklichkeit?")));
        assert_eq!(kt.slices(2), Some(("was heißt", true, "Wirklichkeit?", false, "")));
        assert_eq!(kt.slices(3), None);
        assert_eq!(kt.row_count(), words.len());
        for (i, word) in words.iter().enumerate() {
            let row = kt.row_data(i).unwrap();
            assert_eq!((row.text.as_str(), row.space_after), (word.text, word.space_after));
        }
        assert!(kt.row_data(words.len()).is_none());
    }
}
