use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::{runtime::Runtime, task::JoinHandle};

use super::{
    Event, LoadOptions, PlayerCore, Status,
    collections::QueueSource,
    command::{PlayerCommand, WeakControls},
};
use crate::{
    library::{Track, TrackId, TrackOrigin, metadata::TrackDetails},
    online::{self, Script},
    slint_types::OnlineIssue,
};

pub(super) const MAX_SESSION_TRACKS: usize = 128;
const RUNTIME_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

pub enum Completion {
    Search(u64, Result<online::SearchPage, ()>),
    Details(u64, TrackId, Option<TrackDetails>),
    Alert(u64, lx_probe::UpdateAlert),
    Imported(u64, online::Result<Script>),
    ImportDrained(u64),
    Prepared(u64, online::Result<online::PreparedAudio>),
    TransferEnded(u64),
    IdleTimeout(u64),
}

struct Job {
    id: u64,
    handle: JoinHandle<()>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

struct LoadContext {
    opts: LoadOptions,
    paused_current: bool,
    remaining_qualities: VecDeque<String>,
}

struct Pending {
    job: Job,
    track: Arc<Track>,
    ctx: LoadContext,
}

fn loading_label(track: &Track) -> String {
    match &track.origin {
        TrackOrigin::Online(reference) => format!("{} · {}", track.title, reference.quality),
        TrackOrigin::Local(_) => track.title.to_string(),
    }
}

#[derive(Default, Clone)]
pub struct CatalogView {
    pub source: String,
    pub query: String,
    pub page: u32,
    pub busy: bool,
    pub failed: bool,
    pub has_next: bool,
    pub partial_failure: bool,
    pub rows: Arc<[Arc<Track>]>,
}

#[derive(Default)]
pub(super) struct Online {
    search: Option<Job>,
    catalog: CatalogView,
    tx: WeakControls,
    seq: u64,
    import: Option<Job>,
    import_drain: Option<Job>,
    import_alert: Option<lx_probe::UpdateAlert>,
    shown_alert: bool,
    details: Option<Job>,
    pending: Option<Pending>,
    pub active_stream: Option<(u64, online::Stream)>,
    pub tracks: VecDeque<Arc<Track>>,
    pub urls: online::UrlCache,
    idle_timer: Option<Job>,
    // Keep last so every Job and Stream drops (setting cancelled and waking
    // Condvars) before Runtime::drop waits on blocking tasks.
    runtime: Option<Runtime>,
}

impl Online {
    pub fn new(tx: WeakControls) -> Self {
        Self {
            tx,
            ..Self::default()
        }
    }

    fn runtime(&mut self) -> &Runtime {
        self.idle_timer.take();
        self.runtime.get_or_insert_with(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .max_blocking_threads(4)
                .thread_keep_alive(Duration::from_secs(3))
                .thread_stack_size(512 * 1024)
                .enable_all()
                .build()
                .expect("LX runtime")
        })
    }

    fn spawn<Fut>(&mut self, build: impl FnOnce(u64, WeakControls) -> Fut) -> Job
    where
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        self.seq += 1;
        let id = self.seq;
        let tx = self.tx.clone();
        let handle = self.runtime().spawn(build(id, tx));
        Job {
            id,
            handle,
        }
    }

    pub fn is_idle(&self) -> bool {
        self.search.is_none()
            && self.import.is_none()
            && self.import_drain.is_none()
            && self.details.is_none()
            && self.pending.is_none()
            && self.active_stream.is_none()
    }

    pub fn schedule_idle_reclaim(&mut self) {
        if !self.is_idle() || self.idle_timer.is_some() || !self.tx.is_alive() {
            return;
        }
        let Some(rt) = self.runtime.as_ref() else {
            return;
        };
        self.seq += 1;
        let id = self.seq;
        let tx = self.tx.clone();
        let handle = rt.spawn(async move {
            tokio::time::sleep(RUNTIME_IDLE_TIMEOUT).await;
            tx.send(PlayerCommand::OnlineDone(Completion::IdleTimeout(id)));
        });
        self.idle_timer = Some(Job {
            id,
            handle,
        });
    }

    pub fn drop_active_stream(&mut self) {
        if self.active_stream.take().is_some() {
            self.schedule_idle_reclaim();
        }
    }

    fn alert_handler(tx: WeakControls, id: u64) -> lx_probe::AlertHandler {
        Box::new(move |alert| {
            tx.send(PlayerCommand::OnlineDone(Completion::Alert(id, alert)));
        })
    }

    pub fn cancel_details(&mut self) {
        if self.details.take().is_some() {
            self.schedule_idle_reclaim();
        }
    }
    #[cfg(test)]
    pub fn details_id(&self) -> Option<u64> {
        self.details.as_ref().map(|j| j.id)
    }

    pub fn loading(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn find_track(&self, id: &TrackId) -> Option<Arc<Track>> {
        self.catalog.rows.iter().chain(&self.tracks).find(|track| &track.id == id).cloned()
    }

    pub(super) fn find_catalog_track(&self, id: &TrackId) -> Option<Arc<Track>> {
        self.catalog.rows.iter().find(|track| &track.id == id).cloned()
    }

    #[cfg(test)]
    pub(super) fn pending_id(&self) -> Option<u64> {
        self.pending.as_ref().map(|p| p.job.id)
    }
    #[cfg(test)]
    pub(super) fn pending_track(&self) -> Option<&Arc<Track>> {
        self.pending.as_ref().map(|p| &p.track)
    }
    #[cfg(test)]
    pub(super) fn import_id(&self) -> Option<u64> {
        self.import.as_ref().map(|j| j.id)
    }
    #[cfg(test)]
    pub(super) fn search_id(&self) -> Option<u64> {
        self.search.as_ref().map(|j| j.id)
    }
    #[cfg(test)]
    pub(super) fn set_catalog_rows(&mut self, tracks: Vec<Arc<Track>>) {
        self.catalog.rows = tracks.into();
    }
    pub fn nav_context(&self, next: bool) -> (Option<&Arc<Track>>, usize) {
        let Some(p) = &self.pending else {
            return (None, 0);
        };
        let skip = match p.ctx.opts.nav {
            Some(step) if step.next == next => step.history_skip + usize::from(step.from_history),
            _ => 0,
        };
        (Some(&p.track), skip)
    }
    pub fn target_status(&self) -> Option<Status> {
        self.pending.as_ref().map(|p| p.ctx.opts.status)
    }
    pub fn pause_pending(&mut self, paused_current: bool) -> Option<String> {
        let p = self.pending.as_mut()?;
        p.ctx.opts.status = Status::Paused;
        if paused_current {
            p.ctx.paused_current = true;
        }
        Some(loading_label(&p.track))
    }
    pub fn resume_pending(&mut self) -> Option<(String, bool)> {
        let p = self.pending.as_mut()?;
        p.ctx.opts.status = Status::Playing;
        let resume_current = std::mem::take(&mut p.ctx.paused_current);
        Some((loading_label(&p.track), resume_current))
    }

    fn upsert(&mut self, track: Arc<Track>) -> Option<TrackId> {
        if let Some(index) = self.tracks.iter().position(|old| old.id == track.id) {
            self.tracks[index] = track;
            return None;
        }
        self.tracks.push_back(track);
        (self.tracks.len() > MAX_SESSION_TRACKS)
            .then(|| self.tracks.pop_front().map(|removed| removed.id.clone()))
            .flatten()
    }
}

impl<F: FnMut(Event)> PlayerCore<F> {
    pub(super) fn online_failure(&mut self, err: online::Failure) {
        log::warn!("Online playback failure ({:?}): {}", err.0, online::sanitize_log(&err.1));
        (self.publish)(Event::OnlineFailure(err));
    }

    pub(super) fn cancel_load(&mut self) {
        if self.online.pending.take().is_some() {
            self.online.schedule_idle_reclaim();
            (self.publish)(Event::Loading(String::new(), false));
        }
    }

    pub(super) fn script_event(&mut self) {
        (self.publish)(Event::Script(
            self.cfg.lx_script.clone(),
            self.cfg.lx_saved_scripts.clone(),
            self.online.import.is_some(),
        ));
    }

    pub(super) fn load_script(&mut self, path: PathBuf, saved: Option<Script>) {
        self.online.import_alert = None;
        self.online.import = Some(self.online.spawn(|id, tx| async move {
            let alert = Online::alert_handler(tx.clone(), id);
            match Script::load(path, saved, alert).await {
                Ok((script, drain)) => {
                    tx.send(PlayerCommand::OnlineDone(Completion::Imported(id, Ok(script))));
                    if let Some(mut session) = drain
                        && let Err(err) = session.finish_import().await
                    {
                        log::debug!(
                            "LX initialization callbacks: {}",
                            online::sanitize_log(&err.to_string())
                        );
                    }
                    tx.send(PlayerCommand::OnlineDone(Completion::ImportDrained(id)));
                }
                Err(err) => {
                    tx.send(PlayerCommand::OnlineDone(Completion::Imported(id, Err(err))));
                }
            }
        }));
        self.script_event();
    }

    pub(super) fn select_script(&mut self, id: &str) {
        if self.online.import.is_none()
            && let Some(script) = self.cfg.lx_saved_scripts.iter().find(|script| script.id == id)
        {
            self.load_saved_script(script.clone());
        }
    }

    pub(super) fn remove_script(&mut self, id: &str) {
        if self.online.import.is_some() {
            return;
        }
        let active = self.cfg.lx_script.as_ref().filter(|script| script.id == id);
        let Some(script) =
            active.or_else(|| self.cfg.lx_saved_scripts.iter().find(|script| script.id == id))
        else {
            return;
        };
        let path = script.path().ok();
        let removed_active = active.is_some();
        let mut cfg = self.cfg.clone();
        if removed_active {
            cfg.lx_script = None;
        }
        cfg.lx_saved_scripts.retain(|script| script.id != id);

        if let Err(err) = cfg.save() {
            log::warn!("Could not save LX source removal: {err}");
            self.online_failure((OnlineIssue::ScriptRemoval, String::new()));
            return;
        }
        self.cfg = cfg;

        if removed_active {
            self.cancel_load();
            self.stop_if_drained();
            self.script_changed();
        } else {
            self.script_event();
        }
        if let Some(path) = path
            && let Err(err) = std::fs::remove_file(path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("Could not remove the cached LX script: {err}");
        }
    }

    fn load_saved_script(&mut self, script: Script) {
        match script.path() {
            Ok(path) => self.load_script(path, Some(script)),
            Err(err) => {
                self.script_event();
                self.online_failure(err);
            }
        }
    }

    pub(super) fn enable_script(&mut self, enabled: bool) {
        self.online.import.take();
        if enabled {
            if let Some(script) = self.cfg.lx_script.clone() {
                self.load_saved_script(script);
            } else {
                self.script_event();
            }
        } else {
            self.cancel_load();
            self.stop_if_drained();
            if let Some(script) = &mut self.cfg.lx_script {
                script.enabled = false;
            }
            self.script_changed();
        }
        self.online.schedule_idle_reclaim();
    }

    fn script_changed(&mut self) {
        self.online.urls.clear();
        self.online.import_drain.take();
        self.online.shown_alert = false;
        if let Some(track) = self.state.track.clone().filter(|t| t.local_path().is_some()) {
            self.details(&track, false);
        }
        self.rebuild_order();
        self.script_event();
        self.results();
        self.online.schedule_idle_reclaim();
    }

    pub(super) fn enhance_details(
        &mut self,
        track: &Arc<Track>,
        need_cover: bool,
        need_lyrics: bool,
    ) {
        self.online.details = match &track.origin {
            TrackOrigin::Local(_) => {
                let script = self.cfg.lx_script.as_ref();
                let want_lyrics = need_lyrics && script.is_some_and(|s| s.supports_local("lyric"));
                let want_cover = need_cover && script.is_some_and(|s| s.supports_local("pic"));
                script.filter(|_| want_lyrics || want_cover).cloned().map(|script| {
                    let track = track.clone();
                    self.online.spawn(|id, tx| async move {
                        let alert = Online::alert_handler(tx.clone(), id);
                        let result =
                            online::enhance(script, &track, want_cover, want_lyrics, alert).await;
                        tx.send(PlayerCommand::OnlineDone(Completion::Details(
                            id,
                            track.id.clone(),
                            result,
                        )));
                    })
                })
            }
            TrackOrigin::Online(reference) => (!self.state.deferred && (need_lyrics || need_cover))
                .then(|| {
                    let (track_id, reference) = (track.id.clone(), reference.clone());
                    self.online.spawn(|id, tx| async move {
                        let result =
                            online::fetch_details(&reference, need_cover, need_lyrics).await;
                        tx.send(PlayerCommand::OnlineDone(Completion::Details(
                            id, track_id, result,
                        )));
                    })
                }),
        };
        self.online.schedule_idle_reclaim();
    }

    pub(super) fn search_catalog(&mut self, source: String, query: String, page: u32) {
        if page == 0 || !online::is_search_source(&source) || query.trim().is_empty() {
            self.cancel_catalog(false);
            return;
        }
        self.online.search.take();
        self.online.catalog = CatalogView {
            source: source.clone(),
            query: query.clone(),
            page,
            busy: true,
            ..Default::default()
        };
        (self.publish)(Event::Catalog(self.online.catalog.clone()));
        self.online.search = Some(self.online.spawn(|id, tx| async move {
            let result = online::search(&source, query.trim(), page).await;
            tx.send(PlayerCommand::OnlineDone(Completion::Search(id, result)));
        }));
    }

    pub(super) fn cancel_catalog(&mut self, only_if_searching: bool) {
        let had_search = self.online.search.take().is_some();
        if (!only_if_searching || had_search) && self.online.catalog.page != 0 {
            self.online.catalog = CatalogView::default();
            (self.publish)(Event::Catalog(self.online.catalog.clone()));
        }
        self.online.schedule_idle_reclaim();
    }

    fn spawn_prepare(
        &mut self,
        script: Script,
        action: serde_json::Value,
        track: Arc<Track>,
        ctx: LoadContext,
    ) {
        (self.publish)(Event::Loading(loading_label(&track), ctx.opts.status != Status::Playing));
        let resume = !ctx.opts.position.is_zero();
        let cached_url = self.online.urls.get(&track, Instant::now());
        let job = self.online.spawn(|id, tx| async move {
            let alert = Online::alert_handler(tx.clone(), id);
            let transfer_tx = tx.clone();
            let result = online::prepare(script, action, cached_url, alert, resume, move || {
                transfer_tx.send(PlayerCommand::OnlineDone(Completion::TransferEnded(id)));
            })
            .await;
            tx.send(PlayerCommand::OnlineDone(Completion::Prepared(id, result)));
        });
        self.online.pending = Some(Pending {
            job,
            track,
            ctx,
        });
    }

    pub(super) fn begin_online(&mut self, track: Arc<Track>, opts: LoadOptions) {
        let prepared = (|| -> online::Result<_> {
            let script = self
                .cfg
                .lx_script
                .as_ref()
                .filter(|s| s.enabled)
                .ok_or((OnlineIssue::NoScript, track.title.to_string()))?;
            let (track, action, remaining_qualities) = match &track.origin {
                TrackOrigin::Local(_) if script.supports_local("musicUrl") => {
                    (track.clone(), online::local_action(&track, "musicUrl"), VecDeque::new())
                }
                TrackOrigin::Online(reference) => {
                    let mut candidates = VecDeque::from(
                        reference.ordered_qualities(Some(script), &self.cfg.online_quality),
                    );
                    let Some(quality) = candidates.pop_front() else {
                        return Err((OnlineIssue::NoQuality, track.title.to_string()));
                    };
                    let mut chosen = reference.clone();
                    chosen.quality = quality;
                    (chosen.track()?, chosen.action(), candidates)
                }
                _ => return Err((OnlineIssue::NoQuality, track.title.to_string())),
            };
            Ok((script.clone(), action, track, remaining_qualities))
        })();
        match prepared {
            Ok((script, action, track, remaining_qualities)) => {
                self.spawn_prepare(
                    script,
                    action,
                    track,
                    LoadContext {
                        opts,
                        paused_current: false,
                        remaining_qualities,
                    },
                );
            }
            Err(err) => {
                if opts.finished {
                    self.stop();
                } else {
                    self.stop_if_drained();
                }
                self.online_failure(err);
            }
        }
    }

    fn show_update(&mut self, alert: lx_probe::UpdateAlert) {
        if !self.online.shown_alert {
            self.online.shown_alert = true;
            (self.publish)(Event::UpdateAlert(alert));
        }
    }

    // The transfer can finish before the decoder is committed. Check the shared
    // outcome both at commit and when the completion message reaches the core.
    pub(super) fn sync_stream(&mut self) -> bool {
        let Some((_, stream)) = &self.online.active_stream else {
            return true;
        };
        let status = stream.status();
        let stream_quality = status.is_ok().then(|| stream.audio_quality()).flatten();
        let embedded = (status.is_ok() && self.pending_local_details.is_none())
            .then(|| stream.take_details())
            .flatten();
        match status {
            Ok((seekable, duration)) => {
                self.state.input_seekable = seekable;
                if let Some(duration) = duration {
                    self.state.duration = duration;
                }
                if let Some(quality) = stream_quality {
                    self.set_audio_quality(Some(quality));
                }
                if let Some(details) = embedded
                    && let Some(track_id) = self.state.track.as_ref().map(|t| t.id.clone())
                {
                    self.merge_details(&track_id, details, false);
                }
                true
            }
            Err(err) => {
                if let Some(track) = &self.state.track {
                    self.online.urls.remove(track);
                }
                self.online.drop_active_stream();
                self.clear_sink();
                self.state.input_seekable = false;
                self.state.audio_quality = None;
                self.online_failure(err);
                false
            }
        }
    }

    pub(super) fn complete_online(&mut self, done: Completion) {
        match done {
            Completion::IdleTimeout(id)
                if self.online.idle_timer.as_ref().is_some_and(|j| j.id == id) =>
            {
                self.online.idle_timer.take();
                if self.online.is_idle() {
                    self.online.runtime.take();
                    online::drop_idle_clients();
                }
                return;
            }
            Completion::TransferEnded(id)
                if self.online.active_stream.as_ref().is_some_and(|(active, _)| *active == id) =>
            {
                self.sync_stream();
            }
            Completion::Search(id, result)
                if self.online.search.as_ref().is_some_and(|j| j.id == id) =>
            {
                self.online.search.take();
                let view = &mut self.online.catalog;
                view.busy = false;
                match result {
                    Ok(page) => {
                        view.has_next = page.has_next;
                        view.partial_failure = page.partial_failure;
                        view.rows = page.tracks.into();
                    }
                    Err(()) => view.failed = true,
                }
                (self.publish)(Event::Catalog(self.online.catalog.clone()));
                self.online.schedule_idle_reclaim();
                return;
            }
            Completion::Alert(id, alert)
                if self.online.import.as_ref().is_some_and(|j| j.id == id) =>
            {
                self.online.import_alert = Some(alert);
                return;
            }
            Completion::Alert(id, alert)
                if self.online.details.as_ref().is_some_and(|j| j.id == id)
                    || self.online.pending.as_ref().is_some_and(|p| p.job.id == id)
                    || self.online.import_drain.as_ref().is_some_and(|j| j.id == id) =>
            {
                self.show_update(alert);
                return;
            }
            Completion::ImportDrained(id)
                if self.online.import_drain.as_ref().is_some_and(|j| j.id == id) =>
            {
                self.online.import_drain.take();
                self.online.schedule_idle_reclaim();
                return;
            }
            Completion::Details(id, track_id, result)
                if self.online.details.as_ref().is_some_and(|j| j.id == id) =>
            {
                self.online.details.take();
                self.online.schedule_idle_reclaim();
                if result.is_none_or(|details| !self.merge_details(&track_id, details, true)) {
                    return;
                }
            }
            Completion::Imported(id, result)
                if self.online.import.as_ref().is_some_and(|j| j.id == id) =>
            {
                let job = self.online.import.take().unwrap();
                match result {
                    Ok(script) => {
                        self.cancel_load();
                        self.stop_if_drained();
                        self.cfg.lx_saved_scripts.retain(|saved| saved.id != script.id);
                        let changed_source = self
                            .cfg
                            .lx_script
                            .as_ref()
                            .is_some_and(|active| active.id != script.id);
                        if let Some(previous) = self.cfg.lx_script.replace(script)
                            && changed_source
                        {
                            self.cfg.lx_saved_scripts.push(previous);
                        }
                        self.script_changed();
                        if let Some(alert) = self.online.import_alert.take() {
                            self.show_update(alert);
                        } else {
                            self.online.import_drain = Some(job);
                        }
                    }
                    Err(err) => {
                        self.online.import_alert = None;
                        self.script_event();
                        self.online_failure(err);
                    }
                }
            }
            Completion::Prepared(id, result)
                if self.online.pending.as_ref().is_some_and(|p| p.job.id == id) =>
            {
                let mut p = self.online.pending.take().unwrap();
                if p.track.local_path().is_some()
                    && match p.ctx.opts.queue_source {
                        Some(QueueSource::Library) => {
                            self.find_library_track(&p.track.id).is_none()
                        }
                        Some(QueueSource::Collection(index)) => {
                            self.find_collection_track(index, &p.track.id).is_none()
                        }
                        None => self.queue.get(&p.track.id).is_none(),
                    }
                {
                    (self.publish)(Event::Loading(String::new(), false));
                    self.stop_if_drained();
                    self.online.schedule_idle_reclaim();
                    self.broadcast();
                    return;
                }
                let result = result.and_then(|prepared| {
                    if let Some(stream) = &prepared.stream {
                        stream.status()?;
                    }
                    Ok(prepared)
                });
                match result {
                    Ok(mut prepared) => {
                        if let Some(url) = prepared.resolved_url.take() {
                            self.online.urls.insert(&p.track, url, Instant::now());
                        }
                        (self.publish)(Event::Loading(String::new(), false));
                        let old = self.state.track.clone();
                        if !p.ctx.opts.finished {
                            self.queue.reset_empty_tracks();
                        }
                        if let Err(error) = self.commit(
                            p.track.clone(),
                            p.ctx.opts.status,
                            prepared.source,
                            p.ctx.opts.position,
                        ) {
                            self.error(error);
                        }
                        if let Some(quality) = prepared.audio_quality {
                            self.set_audio_quality(Some(quality));
                        }
                        self.online.active_stream = prepared.stream.map(|stream| (id, stream));
                        self.sync_stream();
                        let is_online = p.track.local_path().is_none();
                        let evicted =
                            is_online.then(|| self.online.upsert(p.track.clone())).flatten();
                        let changed_queue =
                            p.ctx.opts.queue_source.is_some_and(|source| self.switch_queue(source));
                        let temporary_queue = self.cfg.playing_collection.is_none();
                        if is_online && (temporary_queue || self.queue.get(&p.track.id).is_some()) {
                            self.queue.upsert(p.track.clone());
                        }
                        self.queue.record_navigation(
                            old.filter(|_| !changed_queue),
                            &p.track.id,
                            p.ctx.opts.nav,
                        );
                        if temporary_queue && let Some(evicted_id) = evicted {
                            self.queue.remove_track(&evicted_id);
                        }
                    }
                    Err(err) => {
                        self.online.urls.remove(&p.track);
                        if matches!(
                            err.0,
                            OnlineIssue::Resolve | OnlineIssue::Transfer | OnlineIssue::Decode
                        ) && let Some(next_quality) = p.ctx.remaining_qualities.pop_front()
                            && let Some(script) =
                                self.cfg.lx_script.as_ref().filter(|s| s.enabled).cloned()
                            && let TrackOrigin::Online(reference) = &p.track.origin
                        {
                            let mut next_ref = reference.clone();
                            next_ref.quality = next_quality;
                            if let Ok(next_track) = next_ref.track() {
                                log::info!(
                                    "Online quality '{}' failed for '{}' ({:?}); falling back to '{}'",
                                    reference.quality,
                                    p.track.title,
                                    err.0,
                                    next_ref.quality
                                );
                                let action = next_ref.action();
                                self.spawn_prepare(script, action, next_track, p.ctx);
                                return;
                            }
                        }
                        (self.publish)(Event::Loading(String::new(), false));
                        if p.ctx.opts.finished {
                            self.stop();
                        } else {
                            self.stop_if_drained();
                        }
                        self.online_failure(err);
                    }
                }
            }
            _ => return,
        }
        self.online.schedule_idle_reclaim();
        self.broadcast();
    }

    pub(super) fn restore_online(&mut self) -> bool {
        let Some(reference) = self.cfg.current_online.as_ref() else {
            return false;
        };
        let Ok(track) = reference.track() else {
            return false;
        };
        self.online.upsert(track.clone());
        self.state.position = Duration::try_from_secs_f32(self.cfg.progress).unwrap_or_default();
        self.state.duration = if track.duration.is_zero() {
            Duration::ZERO
        } else {
            track.duration.max(self.state.position)
        };
        self.state.track = Some(track.clone());
        self.state.status = Status::Paused;
        self.state.deferred = true;
        self.state.audio_quality = None;
        self.rebuild_order();
        self.details(&track, true);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_tracks_evict_oldest_beyond_limit_without_spawning_runtime() {
        let reference = online::OnlineTrack::from_info(serde_json::json!({
            "source": "wy", "songmid": 1, "name": "Title", "singer": "Artist", "types": [],
        }))
        .unwrap();
        let mut online = Online::new(WeakControls::default());
        assert!(online.runtime.is_none());

        for index in 0..=MAX_SESSION_TRACKS {
            let mut track = reference.track().unwrap();
            Arc::get_mut(&mut track).unwrap().id = TrackId(index.to_string().into());
            let evicted = online.upsert(track);
            if index == MAX_SESSION_TRACKS {
                assert_eq!(evicted, Some(TrackId("0".into())));
            } else {
                assert!(evicted.is_none());
            }
        }
        assert_eq!(online.tracks.len(), MAX_SESSION_TRACKS);
    }
}
