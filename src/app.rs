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
        metadata::CoverImage,
    },
    player::{
        self,
        command::{Controls, PlayerCommand as Cmd},
        state::{PlaybackEvent as Event, PlaybackState, SharedState, Status},
    },
    slint_types::*,
};

const SEARCH_DEBOUNCE: Duration = Duration::from_millis(120);
const PROGRESS_TICK_MS: u64 = 250;
const KARAOKE_MIN_TICK_MS: u64 = 16;
const KARAOKE_MAX_TICK_MS: u64 = 200;
const LYRIC_MIN_WAIT_MS: u64 = 8;
const LYRIC_MAX_WAIT_MS: u64 = 1000;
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

fn wait_delay(pos: f32, next_ts: Option<f32>, max_ms: u64) -> Option<Duration> {
    next_ts.map(|ts| {
        let wait_ms = ((f64::from(ts) - f64::from(pos)).max(0.0) * 1000.0).round() as u64;
        Duration::from_millis(wait_ms.clamp(LYRIC_MIN_WAIT_MS, max_ms))
    })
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
        return (INACTIVE_CURSOR, wait_delay(pos, next_ts, LYRIC_MAX_WAIT_MS));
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
            wait_delay(pos, next_ts, LYRIC_MAX_WAIT_MS),
        );
    }

    if pos >= line.sweep_end {
        return (
            LyricCursor {
                line_index: li as i32,
                word_index: line.words.len() as i32,
                word_progress: 1.0,
            },
            wait_delay(pos, next_ts, LYRIC_MAX_WAIT_MS),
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
            wait_delay(pos, next_ts, LYRIC_MAX_WAIT_MS),
        );
    }

    let dur = (w.end - w.start).max(0.001);
    let steps = w.steps.max(1.0);
    let raw = ((pos - w.start) / dur).clamp(0.0, 1.0);
    let k = (raw * steps).round();
    let word_progress = (k / steps).clamp(0.0, 1.0);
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
        wait_delay(pos, Some(next_ts.unwrap_or(w.end)), KARAOKE_MAX_TICK_MS),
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
    playback.set_progress_secs(pos.max(0.0).floor() as i32);
}

fn apply_karaoke_slices(display: &DisplayGlobal<'_>, timeline: &[LineTiming], cursor: LyricCursor) {
    if cursor.line_index >= 0
        && cursor.word_index >= 0
        && let Some(line) = timeline.get(cursor.line_index as usize)
        && let Some(karaoke) = &line.karaoke
        && let Some((prefix, prefix_space, word, word_space, suffix)) =
            karaoke.slices(cursor.word_index as usize)
    {
        display.set_active_karaoke_prefix(prefix.into());
        display.set_active_karaoke_prefix_space(prefix_space);
        display.set_active_karaoke_word(word.into());
        display.set_active_karaoke_word_space(word_space);
        display.set_active_karaoke_suffix(suffix.into());
    } else if !display.get_active_karaoke_word().is_empty() {
        display.set_active_karaoke_prefix(slint::SharedString::default());
        display.set_active_karaoke_prefix_space(false);
        display.set_active_karaoke_word(slint::SharedString::default());
        display.set_active_karaoke_word_space(false);
        display.set_active_karaoke_suffix(slint::SharedString::default());
    }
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
    if (cursor.word_progress - display.get_active_word_progress()).abs() > f32::EPSILON {
        display.set_active_word_progress(cursor.word_progress);
    }
    delay
}

fn arm_lyric_timer(ui: &MainWindow, sync: &Rc<UiSync>, delay: Option<Duration>) {
    let should_run = ui.window().is_visible()
        && !ui.global::<PlaybackGlobal>().get_paused()
        && ui.get_lyrics_visible()
        && !ui.get_now_playing_sliding()
        && !sync.timeline.borrow().is_empty();
    let Some(delay) = delay.filter(|_| should_run) else {
        sync.lyric_timer.stop();
        return;
    };
    let weak = ui.as_weak();
    let sync_ref = Rc::clone(sync);
    sync.lyric_timer.start(slint::TimerMode::SingleShot, delay, move || {
        let Some(ui) = weak.upgrade() else {
            sync_ref.lyric_timer.stop();
            return;
        };
        let next = sync_active_lyric(&ui, &sync_ref, sync_ref.position_secs());
        arm_lyric_timer(&ui, &sync_ref, next);
    });
}

fn sync_timers(ui: &MainWindow, sync: &Rc<UiSync>, prefetched_delay: Option<Option<Duration>>) {
    let should_run = ui.window().is_visible() && !ui.global::<PlaybackGlobal>().get_paused();
    if !should_run {
        sync.progress_timer.stop();
        sync.lyric_timer.stop();
        return;
    }
    if !sync.progress_timer.running() {
        let weak = ui.as_weak();
        let sync_ref = Rc::clone(sync);
        sync.progress_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(PROGRESS_TICK_MS),
            move || {
                let Some(ui) = weak.upgrade() else {
                    sync_ref.progress_timer.stop();
                    return;
                };
                if !ui.window().is_visible() || ui.global::<PlaybackGlobal>().get_paused() {
                    sync_ref.progress_timer.stop();
                    sync_ref.lyric_timer.stop();
                    return;
                }
                if !ui.get_now_playing_sliding() {
                    set_progress(&ui.global::<PlaybackGlobal>(), sync_ref.position_secs());
                }
            },
        );
    }
    let delay = prefetched_delay.unwrap_or_else(|| {
        if ui.get_lyrics_visible()
            && !ui.get_now_playing_sliding()
            && !sync.timeline.borrow().is_empty()
        {
            sync_active_lyric(ui, sync, sync.position_secs())
        } else {
            None
        }
    });
    arm_lyric_timer(ui, sync, delay);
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
                let steps = ((w.text.chars().count().max(1) * 8) as f32)
                    .clamp(8.0, WORD_PROGRESS_MAX_STEPS);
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
    ui.global::<DisplayGlobal>().set_lyrics(if lyrics.is_empty() {
        slint::ModelRc::default()
    } else {
        slint::ModelRc::new(slint::VecModel::from(lyrics))
    });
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
    display.set_active_karaoke_prefix(slint::SharedString::default());
    display.set_active_karaoke_prefix_space(false);
    display.set_active_karaoke_word(slint::SharedString::default());
    display.set_active_karaoke_word_space(false);
    display.set_active_karaoke_suffix(slint::SharedString::default());
}

fn sync_lyrics_projection(
    ui: &MainWindow,
    sync: &UiSync,
    pos: Option<f32>,
) -> Option<Option<Duration>> {
    if lyrics_should_project(ui) {
        if !sync.lyrics_projected.get() {
            let pos = pos.unwrap_or_else(|| sync.position_secs());
            return Some(project_lyrics(ui, sync, pos));
        }
        None
    } else {
        clear_lyrics_projection(ui, sync);
        Some(None)
    }
}

fn set_playlist_projection(ui: &MainWindow, controls: &Controls, visible: bool) {
    if !visible {
        ui.global::<DisplayGlobal>().set_playlist(Default::default());
    }
    controls.send(Cmd::SetPlaylistVisible(visible));
}

fn clear_hidden_details(ui: &MainWindow, sync: &UiSync) {
    sync.window_hidden.set(true);
    *sync.raw_lyrics.borrow_mut() = Arc::from([]);
    let display = ui.global::<DisplayGlobal>();
    display.set_album_image(slint::Image::default());
    display.set_ambient_dark_image(slint::Image::default());
    display.set_ambient_light_image(slint::Image::default());
    display.set_has_ambient_image(false);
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
    #[cfg(not(target_os = "linux"))]
    sync.theme.set_visible(true);
    let pos = sync.position_secs();
    set_progress(&ui.global::<PlaybackGlobal>(), pos);
    let delay = sync_lyrics_projection(ui, sync, Some(pos))
        .or_else(|| ui.get_lyrics_visible().then(|| sync_active_lyric(ui, sync, pos)));
    if ui.get_lyrics_visible() {
        ui.invoke_follow_lyrics();
    }
    sync_timers(ui, sync, delay);
}

fn apply(ui: &MainWindow, event: Event, sync: &Rc<UiSync>) {
    let display = ui.global::<DisplayGlobal>();
    let playback = ui.global::<PlaybackGlobal>();
    match event {
        Event::State(s, seeked) => {
            let prev_duration = sync.duration_secs();
            *sync.state.borrow_mut() = Arc::clone(&s);
            let new_duration = s.duration.as_secs_f32();
            display.set_current_song(s.track.as_deref().map(song).unwrap_or_default());
            playback.set_can_seek(s.can_seek());
            playback.set_paused(s.status != Status::Playing);
            playback.set_duration(new_duration);
            let pos = seeked.unwrap_or_else(|| s.position_now()).as_secs_f32();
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
                display.set_album_image(
                    details.cover.map(CoverImage::into_slint_image).unwrap_or_default(),
                );
                if let Some(ambient) = details.ambient {
                    display.set_ambient_dark_image(slint::Image::from_rgb8(ambient.dark));
                    display.set_ambient_light_image(slint::Image::from_rgb8(ambient.light));
                    display.set_has_ambient_image(true);
                } else {
                    display.set_ambient_dark_image(slint::Image::default());
                    display.set_ambient_light_image(slint::Image::default());
                    display.set_has_ambient_image(false);
                }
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
        Event::Library(dir, key, asc, tracks) => {
            display.set_song_dir(dir.display().to_shared_string());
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
        #[cfg(target_os = "linux")]
        Event::Catalog(view) => {
            let lx = ui.global::<OnlineGlobal>();
            lx.set_catalog_source(view.source.into());
            lx.set_catalog_query(view.query.into());
            lx.set_catalog_page(view.page as i32);
            lx.set_catalog_busy(view.busy);
            lx.set_catalog_failed(view.failed);
            lx.set_catalog_next(view.has_next);
            lx.set_catalog_partial_failure(view.partial_failure);
            lx.set_catalog_rows(model(view.rows));
        }
        #[cfg(target_os = "linux")]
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
        #[cfg(target_os = "linux")]
        Event::Loading(label, paused) => {
            let lx = ui.global::<OnlineGlobal>();
            lx.set_loading(label.into());
            lx.set_loading_paused(paused);
        }
        #[cfg(target_os = "linux")]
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
        #[cfg(target_os = "linux")]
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

#[cfg(not(target_os = "linux"))]
mod theme_watcher {
    use std::{
        sync::{Arc, Condvar, Mutex},
        thread,
        time::Duration,
    };

    use slint::ComponentHandle;

    use crate::slint_types::{DisplayGlobal, MainWindow};

    struct State {
        visible: bool,
        check_now: bool,
        shutdown: bool,
    }

    pub struct ThemeWatcher {
        state: Arc<(Mutex<State>, Condvar)>,
        handle: Mutex<Option<thread::JoinHandle<()>>>,
    }

    impl ThemeWatcher {
        pub fn start(ui_weak: slint::Weak<MainWindow>, check_immediately: bool) -> Self {
            let state = Arc::new((
                Mutex::new(State {
                    visible: true,
                    check_now: check_immediately,
                    shutdown: false,
                }),
                Condvar::new(),
            ));
            let shared = state.clone();
            let handle = thread::spawn(move || {
                let (lock, cv) = &*shared;
                loop {
                    {
                        let mut guard = lock.lock().unwrap();
                        while !guard.shutdown && !guard.visible && !guard.check_now {
                            guard = cv.wait(guard).unwrap();
                        }
                        if guard.shutdown {
                            break;
                        }
                        if guard.check_now {
                            guard.check_now = false;
                        } else {
                            let (g, _) = cv.wait_timeout(guard, Duration::from_secs(2)).unwrap();
                            if g.shutdown {
                                break;
                            }
                            if !g.visible && !g.check_now {
                                continue;
                            }
                        }
                    }
                    let is_light = matches!(dark_light::detect(), Ok(dark_light::Mode::Light));
                    let weak = ui_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            let display = ui.global::<DisplayGlobal>();
                            if display.get_follow_system_theme()
                                && display.get_light_ui() != is_light
                            {
                                ui.invoke_set_light_theme(is_light);
                            }
                        }
                    });
                }
            });
            Self {
                state,
                handle: Mutex::new(Some(handle)),
            }
        }

        pub fn check_now(&self) {
            let (lock, cv) = &*self.state;
            lock.lock().unwrap().check_now = true;
            cv.notify_one();
        }

        pub fn set_visible(&self, visible: bool) {
            let (lock, cv) = &*self.state;
            lock.lock().unwrap().visible = visible;
            cv.notify_one();
        }

        pub fn stop(&self) {
            let (lock, cv) = &*self.state;
            lock.lock().unwrap().shutdown = true;
            cv.notify_one();
            if let Some(handle) = self.handle.lock().unwrap().take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
use theme_watcher::ThemeWatcher;

struct UiSync {
    controls: Controls,
    state: RefCell<Arc<PlaybackState>>,
    progress_timer: slint::Timer,
    lyric_timer: slint::Timer,
    timeline: RefCell<Rc<[LineTiming]>>,
    raw_lyrics: RefCell<Arc<[LyricLine]>>,
    liked: RefCell<HashSet<slint::SharedString>>,
    lyrics_projected: Cell<bool>,
    window_hidden: Cell<bool>,
    #[cfg(not(target_os = "linux"))]
    theme: ThemeWatcher,
}

impl UiSync {
    fn position_secs(&self) -> f32 {
        self.state.borrow().position_now().as_secs_f32()
    }

    fn duration_secs(&self) -> f32 {
        self.state.borrow().duration.as_secs_f32()
    }
}

thread_local! {
    static GUI_SYNC: RefCell<Option<Rc<UiSync>>> = const { RefCell::new(None) };
}

fn register_callbacks(ui: &MainWindow, can_run_hidden: Arc<AtomicBool>, sync: &Rc<UiSync>) {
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

    on_cmd!(ui, on_play, |t| Cmd::PlayTrack(TrackId(t.id)));
    on_cmd!(ui, on_play_playlist_track, |id| Cmd::PlayPlaylistTrack(TrackId(id)));
    on_cmd!(ui, on_toggle_play, || Cmd::TogglePlayPause);
    on_cmd!(ui, on_play_next, || Cmd::Next);
    on_cmd!(ui, on_play_prev, || Cmd::Previous);
    on_cmd!(ui, on_seek_relative, |secs| Cmd::SeekRelative(i64::from(secs) * 1_000_000));
    on_cmd!(ui, on_switch_mode, |m| Cmd::SetLoopMode(m.into()));
    on_cmd!(ui, on_set_shuffle, |s| Cmd::SetShuffle(s));
    on_cmd!(ui, on_change_volume, |v| Cmd::SetVolume(v));
    on_cmd!(ui, on_sort_song_list, |k, a| Cmd::Sort(k.into(), a));

    let tx = controls.clone();
    let weak = ui.as_weak();
    ui.on_change_progress(move |seconds| {
        if let (Some(ui), Ok(position)) = (weak.upgrade(), Duration::try_from_secs_f32(seconds)) {
            let track = ui.global::<DisplayGlobal>().get_current_song().id;
            if !track.is_empty() {
                tx.send(Cmd::SeekTo(Some(TrackId(track)), position));
            }
        }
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

    #[cfg(target_os = "linux")]
    {
        let lx = ui.global::<OnlineGlobal>();
        lx.set_available(true);
        lx.on_is_blank(|q| q.trim().is_empty());
        let tx = controls.clone();
        lx.on_search_catalog(move |source, q, page| {
            if page > 0 {
                tx.send(Cmd::SearchCatalog(source.into(), q.into(), page as u32));
            }
        });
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
    }

    let tx = controls.clone();
    let weak = ui.as_weak();
    ui.on_select_song_dir(move || {
        let mut dialog = rfd::FileDialog::new();
        if let Some(ui) = weak.upgrade() {
            dialog = dialog.set_parent(&ui.window().window_handle());
        }
        if let Some(dir) = dialog.pick_folder() {
            tx.send(Cmd::Refresh(dir));
        }
    });
    ui.on_set_lang(|lang| {
        if let Err(e) = slint::select_bundled_translation(&lang) {
            log::warn!("Language: {e:?}");
        }
    });
    #[cfg(target_os = "linux")]
    {
        let weak = ui.as_weak();
        ui.on_set_follow_system_theme(move |follow| {
            if let Some(ui) = weak.upgrade() {
                if follow {
                    ui.invoke_follow_system_palette();
                } else {
                    ui.invoke_set_light_theme(ui.global::<DisplayGlobal>().get_light_ui());
                }
            }
        });
    }
    #[cfg(not(target_os = "linux"))]
    {
        let sync_ref = Rc::clone(sync);
        ui.on_set_follow_system_theme(move |follow| {
            if follow {
                sync_ref.theme.check_now();
            }
        });
    }
    #[cfg(target_os = "linux")]
    let catalog_controls = controls.clone();
    ui.on_page_changed(move |_page| {
        #[cfg(target_os = "linux")]
        if _page != 1 {
            catalog_controls.send(Cmd::AbortCatalogSearch);
        }
    });
    let weak = ui.as_weak();
    let sync_ref = Rc::clone(sync);
    ui.on_lyrics_visibility_changed(move || {
        if let Some(ui) = weak.upgrade() {
            let pos = sync_ref.position_secs();
            let mut delay = sync_lyrics_projection(&ui, &sync_ref, Some(pos));
            if ui.get_lyrics_visible() {
                set_progress(&ui.global::<PlaybackGlobal>(), pos);
                if delay.is_none() {
                    delay = Some(sync_active_lyric(&ui, &sync_ref, pos));
                }
                ui.invoke_follow_lyrics();
            }
            sync_timers(&ui, &sync_ref, delay);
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
            let delay = sync_lyrics_projection(&ui, &sync_ref, None);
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
        sync_ref.progress_timer.stop();
        sync_ref.lyric_timer.stop();
        #[cfg(not(target_os = "linux"))]
        sync_ref.theme.set_visible(false);
        let ui = weak.upgrade();
        if let Some(ui) = &ui {
            set_playlist_projection(ui, &sync_ref.controls, false);
            clear_lyrics_projection(ui, &sync_ref);
        }
        if !can_run_hidden.load(Ordering::Acquire) {
            let _ = slint::quit_event_loop();
        } else if let Some(ui) = &ui {
            clear_hidden_details(ui, &sync_ref);
        }
        slint::CloseRequestResponse::HideWindow
    });

    ui.on_format_duration(|dura| format_clock(dura.max(0.0) as u64, false));
    ui.on_open_url_in_browser(|url| {
        if let Err(err) = open::that(&url) {
            log::warn!("Could not open browser: {}", err.kind());
        }
    });
}

fn register_tray(ui: &MainWindow, tray: &AppTray, sync: &Rc<UiSync>) {
    let controls = &sync.controls;
    macro_rules! on_cmd {
        ($method:ident, $cmd:expr) => {{
            let tx = controls.clone();
            tray.$method(move || tx.send($cmd));
        }};
    }

    let weak = ui.as_weak();
    let sync_ref = Rc::clone(sync);
    tray.on_show_window(move || {
        if let Some(ui) = weak.upgrade() {
            show_window(&ui, &sync_ref);
        }
    });
    on_cmd!(on_toggle_play, Cmd::TogglePlayPause);
    on_cmd!(on_stop, Cmd::Stop);
    on_cmd!(on_next, Cmd::Next);
    on_cmd!(on_previous, Cmd::Previous);
    let tx = controls.clone();
    let weak = ui.as_weak();
    tray.on_rescan_songs(move || {
        if let Some(ui) = weak.upgrade() {
            tx.send(Cmd::Refresh(ui.global::<DisplayGlobal>().get_song_dir().as_str().into()));
        }
    });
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
        "sw" | "software" | "winit-sw" | "winit-software" => {
            winit().renderer_name("software".into()).select()
        }
        _ => Err(format!(
            "Unsupported SLINT_BACKEND value {backend:?}. Use winit-femtovg or winit-software."
        )
        .into()),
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
    display.set_song_dir(cfg.song_dir.display().to_shared_string());
    display.set_follow_system_theme(cfg.follow_system_theme);
    ui.global::<Theme>().set_cover_recoloring(cfg.cover_recoloring);
    #[cfg(target_os = "linux")]
    {
        let lx = ui.global::<OnlineGlobal>();
        lx.set_quality(cfg.online_quality.as_str().into());
        lx.set_search_source(cfg.online_search_source.as_str().into());
    }
    #[cfg(target_os = "linux")]
    if cfg.follow_system_theme {
        ui.invoke_follow_system_palette();
    } else {
        ui.invoke_set_light_theme(cfg.light_ui);
    }
    #[cfg(not(target_os = "linux"))]
    ui.invoke_set_light_theme(cfg.light_ui);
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
        progress_timer: slint::Timer::default(),
        lyric_timer: slint::Timer::default(),
        timeline: RefCell::new(Rc::from([])),
        raw_lyrics: RefCell::new(Arc::from([])),
        liked: RefCell::new(HashSet::new()),
        lyrics_projected: Cell::new(false),
        window_hidden: Cell::new(false),
        #[cfg(not(target_os = "linux"))]
        theme: ThemeWatcher::start(ui.as_weak(), cfg.follow_system_theme),
    });
    GUI_SYNC.with(|cell| *cell.borrow_mut() = Some(Rc::clone(&sync)));
    register_callbacks(&ui, can_run_hidden.clone(), &sync);
    if let Some(tray) = &tray {
        register_tray(&ui, tray, &sync);
    }
    #[cfg(target_os = "linux")]
    let (desktop, service) =
        crate::integrations::mpris::start(controls.clone(), shared.clone(), can_run_hidden);
    let weak = ui.as_weak();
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
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let sync = GUI_SYNC.with(|cell| cell.borrow().clone());
            if let Some(sync) = sync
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
    sync.progress_timer.stop();
    sync.lyric_timer.stop();
    #[cfg(not(target_os = "linux"))]
    sync.theme.stop();
    GUI_SYNC.with(|cell| cell.borrow_mut().take());
    cfg.lang = display.get_lang().into();
    cfg.light_ui = display.get_light_ui();
    cfg.follow_system_theme = display.get_follow_system_theme();
    cfg.cover_recoloring = ui.global::<Theme>().get_cover_recoloring();
    cfg.current_page = ui.get_current_page();
    cfg.sidebar_expanded = ui.get_sidebar_expanded();
    cfg.gallery_viewport_y = display.get_gallery_viewport_y();
    #[cfg(target_os = "linux")]
    {
        let source: String = ui.global::<OnlineGlobal>().get_search_source().into();
        if crate::online::is_search_source(&source) {
            cfg.online_search_source = source;
        }
    }
    cfg.save()?;
    run?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        KARAOKE_MAX_TICK_MS, KARAOKE_MIN_TICK_MS, KaraokeText, LYRIC_MAX_WAIT_MS,
        LYRIC_MIN_WAIT_MS, LineTiming, LyricCursor, WORD_PROGRESS_MAX_STEPS, WordSpan,
        next_lyric_target, prev_lyric_target, resolve_lyric_step,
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
        assert_eq!(step(1.2), (cursor(0, -1, 0.0), Some(Duration::from_millis(LYRIC_MAX_WAIT_MS))));
        assert_eq!(step(3.7).1, Some(Duration::from_millis(300)));
        assert_eq!(step(5.0), (cursor(1, -1, 0.0), Some(Duration::from_millis(200))));

        // Short 400ms word clamps to KARAOKE_MIN_TICK_MS; near word end wakes at word end.
        let (mid_word, mid_delay) = step(5.4);
        assert_eq!((mid_word.line_index, mid_word.word_index), (1, 0));
        assert!((mid_word.word_progress - 0.5).abs() < 1e-4);
        assert_eq!(mid_delay, Some(Duration::from_millis(KARAOKE_MIN_TICK_MS)));
        assert_eq!(step(5.59).1, Some(Duration::from_millis(10.max(LYRIC_MIN_WAIT_MS))));

        // Sustained 2.4s word adapts delay between min and max tick; gaps and post-sweep sleep.
        let (_, sustained_delay) = step(6.46);
        assert!(
            (Duration::from_millis(85)..=Duration::from_millis(KARAOKE_MAX_TICK_MS))
                .contains(&sustained_delay.unwrap())
        );
        assert_eq!(step(5.65), (cursor(1, 0, 1.0), Some(Duration::from_millis(150))));
        assert_eq!(step(9.5), (cursor(1, 3, 1.0), Some(Duration::from_millis(LYRIC_MAX_WAIT_MS))));
        assert_eq!(step(12.5).1, None);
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
