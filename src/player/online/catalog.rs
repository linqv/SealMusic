//! The player owns each platform job, including the delay before a QQ retry.
//! Dropping the current page aborts its jobs but keeps recent results and cooldowns.
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use super::{Completion, Event, Job, Online, PlayerCommand, PlayerCore};
use crate::{
    library::Track,
    online::{self, SEARCH_PLATFORMS, SearchError, SearchPage},
};

const CACHE_TTL: Duration = Duration::from_secs(180);
const CACHE_CAPACITY: usize = 32;

#[derive(Default, Clone)]
pub struct CatalogView {
    pub source: String,
    pub query: String,
    pub page: u32,
    pub busy: bool,
    pub has_next: bool,
    pub retry_at: Option<Instant>,
    pub failures: Vec<(&'static str, SearchError)>,
    pub rows: Arc<[Arc<Track>]>,
}

struct CachedPage {
    source: &'static str,
    query: String,
    page: u32,
    saved: Instant,
    result: Arc<SearchPage>,
}

enum Platform {
    Pending(Job, Option<Instant>),
    Ready(Arc<SearchPage>),
    Failed(SearchError),
}

#[derive(Default)]
pub(super) struct Catalog {
    pub(super) view: CatalogView,
    platforms: HashMap<&'static str, Platform>,
    cache: VecDeque<CachedPage>,
    cooldowns: HashMap<&'static str, Instant>,
}

impl Catalog {
    fn reset(&mut self, view: CatalogView) {
        self.platforms.clear();
        self.view = view;
    }

    fn cached(&mut self, source: &str, now: Instant) -> Option<Arc<SearchPage>> {
        while self.cache.front().is_some_and(|e| now.duration_since(e.saved) >= CACHE_TTL) {
            self.cache.pop_front();
        }
        self.cache
            .iter()
            .find(|e| {
                e.source == source && e.page == self.view.page && e.query == self.view.query.trim()
            })
            .map(|e| e.result.clone())
    }

    fn save(&mut self, source: &'static str, result: SearchPage, now: Instant) {
        let result = Arc::new(result);
        if self.cache.len() == CACHE_CAPACITY {
            self.cache.pop_front();
        }
        self.cache.push_back(CachedPage {
            source,
            query: self.view.query.trim().to_owned(),
            page: self.view.page,
            saved: now,
            result: result.clone(),
        });
        self.platforms.insert(source, Platform::Ready(result));
    }

    fn pending(&self, id: u64) -> Option<(&'static str, bool)> {
        self.platforms.iter().find_map(|(&source, state)| match state {
            Platform::Pending(job, retry_at) if job.id == id => Some((source, retry_at.is_some())),
            _ => None,
        })
    }

    fn project(&mut self) -> CatalogView {
        let view = &mut self.view;
        view.busy = false;
        view.retry_at = None;
        view.has_next = false;
        view.failures.clear();
        let mut pages = Vec::new();
        // Keep rank order independent of completion order, even on cache hits and retries.
        for source in SEARCH_PLATFORMS {
            match self.platforms.get(source) {
                Some(Platform::Pending(_, retry_at)) => {
                    view.busy = true;
                    view.retry_at = *retry_at;
                }
                Some(Platform::Ready(page)) => {
                    view.has_next |= page.has_next;
                    pages.push(page.tracks.iter());
                }
                Some(Platform::Failed(err)) => view.failures.push((source, *err)),
                None => (),
            }
        }
        let mut rows = Vec::new();
        loop {
            let count = rows.len();
            rows.extend(pages.iter_mut().filter_map(Iterator::next).cloned());
            if rows.len() == count {
                break;
            }
        }
        view.rows = rows.into();
        view.clone()
    }
}

impl Online {
    #[cfg(test)]
    pub(in crate::player) fn search_id(&self, source: &str) -> Option<u64> {
        match self.catalog.platforms.get(source)? {
            Platform::Pending(job, _) => Some(job.id),
            _ => None,
        }
    }

    fn start_platform(&mut self, source: &'static str) {
        let now = Instant::now();
        if let Some(hit) = self.catalog.cached(source, now) {
            self.catalog.platforms.insert(source, Platform::Ready(hit));
            return;
        }
        let until = self.catalog.cooldowns.get(source).copied().filter(|&t| t > now);
        if let Some(deadline) = until
            && (source != "tx"
                || self.catalog.view.source == "all"
                || deadline - now > Duration::from_secs(61))
        {
            self.catalog
                .platforms
                .insert(source, Platform::Failed(SearchError::RateLimited(until)));
            return;
        }
        self.spawn_search(source, until);
    }

    fn spawn_search(&mut self, source: &'static str, retry_at: Option<Instant>) {
        let query = self.catalog.view.query.trim().to_owned();
        let page = self.catalog.view.page;
        let job = self.spawn(|id, tx| async move {
            if !tx.is_alive() {
                return;
            }
            if let Some(at) = retry_at {
                tokio::time::sleep_until(at.into()).await;
            }
            let result = online::search(source, &query, page).await;
            tx.send(PlayerCommand::OnlineDone(Completion::Search(id, result)));
        });
        self.catalog.platforms.insert(source, Platform::Pending(job, retry_at));
    }
}

impl<F: FnMut(Event)> PlayerCore<F> {
    fn publish_catalog(&mut self) {
        (self.publish)(Event::Catalog(self.online.catalog.project()));
        self.online.schedule_idle_reclaim();
    }

    pub(in crate::player) fn search_catalog(&mut self, source: String, query: String, page: u32) {
        if page == 0 || !online::is_search_source(&source) || query.trim().is_empty() {
            self.cancel_catalog(false);
            return;
        }
        self.online.catalog.reset(CatalogView {
            source,
            query,
            page,
            ..Default::default()
        });
        for platform in SEARCH_PLATFORMS {
            let selected = &self.online.catalog.view.source;
            if selected == "all" || selected == platform {
                self.online.start_platform(platform);
            }
        }
        self.publish_catalog();
    }

    pub(in crate::player) fn retry_catalog(&mut self) {
        let view = &self.online.catalog.view;
        if view.busy || view.failures.is_empty() {
            return;
        }
        for (source, _) in std::mem::take(&mut self.online.catalog.view.failures) {
            self.online.start_platform(source);
        }
        self.publish_catalog();
    }

    pub(in crate::player) fn cancel_catalog(&mut self, only_if_searching: bool) {
        let view = &self.online.catalog.view;
        if (!only_if_searching || view.busy) && view.page != 0 {
            self.online.catalog.reset(CatalogView::default());
            self.publish_catalog();
        }
    }

    pub(super) fn complete_search(&mut self, id: u64, result: Result<SearchPage, SearchError>) {
        let Some((source, waited)) = self.online.catalog.pending(id) else {
            return; // Cancelled or superseded, including a late result for the same query.
        };
        let now = Instant::now();
        let catalog = &mut self.online.catalog;
        match result {
            Ok(page) => catalog.save(source, page, now),
            Err(SearchError::RateLimited(Some(at))) if at > now => {
                catalog.cooldowns.insert(source, at);
                if waited {
                    catalog
                        .platforms
                        .insert(source, Platform::Failed(SearchError::RateLimited(Some(at))));
                } else {
                    // A single QQ search may wait once. Aggregate searches never wait.
                    self.online.start_platform(source);
                }
            }
            Err(err) => {
                catalog.platforms.insert(source, Platform::Failed(err));
            }
        }
        self.publish_catalog();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_is_bounded_expires_and_is_keyed_by_platform_query_and_page() {
        let mut catalog = Catalog::default();
        let now = Instant::now();
        let empty = || SearchPage {
            tracks: vec![],
            has_next: false,
        };
        catalog.view.query = "  Fade ".into();
        catalog.view.page = 1;
        catalog.save("kw", empty(), now);
        catalog.view.query = "Fade".into();
        assert!(catalog.cached("kw", now).is_some());
        assert!(catalog.cached("tx", now).is_none());
        catalog.view.query = "Faded".into();
        assert!(catalog.cached("kw", now).is_none());
        catalog.view.query = "Fade".into();
        for page in 2..=CACHE_CAPACITY as u32 + 1 {
            catalog.view.page = page;
            assert!(catalog.cached("kw", now).is_none());
            catalog.save("kw", empty(), now);
        }
        assert_eq!(catalog.cache.len(), CACHE_CAPACITY);
        catalog.view.page = 1;
        assert!(catalog.cached("kw", now).is_none());
        catalog.view.page = 2;
        assert!(catalog.cached("kw", now).is_some());
        assert!(catalog.cached("kw", now + CACHE_TTL).is_none());
    }
}
