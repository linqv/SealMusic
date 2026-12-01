use std::{
    io,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Duration,
};

use super::command::{PlayerCommand, WeakControls};
use crate::library::{
    Track, TrackId,
    metadata::{self, CoverSource, TrackDetails},
    scan,
};

const WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(2);
const WORKER_STACK_BYTES: usize = 512 * 1024;

pub struct Scan {
    pub id: u64,
    pub dir: PathBuf,
    pub startup: bool,
}

pub enum Details {
    Read(u64, TrackId, PathBuf),
    Restore(TrackId, Arc<CoverSource>),
}

pub enum Completion {
    Scan(Scan, io::Result<Vec<Arc<Track>>>),
    LocalDetails(u64, TrackId, TrackDetails),
    RestoredCover(TrackId, Arc<CoverSource>, TrackDetails),
}

pub(super) struct OnDemandWorker<T> {
    shared: Arc<(Mutex<WorkerState<T>>, Condvar)>,
    controls: WeakControls,
    run: fn(T) -> Completion,
}

struct WorkerState<T> {
    latest: Option<T>,
    running: bool,
}

impl<T: Send + 'static> OnDemandWorker<T> {
    fn new(controls: WeakControls, run: fn(T) -> Completion) -> Self {
        Self {
            shared: Arc::new((
                Mutex::new(WorkerState {
                    latest: None,
                    running: false,
                }),
                Condvar::new(),
            )),
            controls,
            run,
        }
    }

    pub fn send(&self, task: T) -> bool {
        if !self.controls.is_alive() {
            return false;
        }
        let (lock, cv) = &*self.shared;
        let mut state = lock.lock().unwrap();
        // Coalesce superseded requests so only the most recent task executes.
        state.latest = Some(task);
        if state.running {
            cv.notify_one();
            return true;
        }
        state.running = true;
        drop(state);

        let shared = Arc::clone(&self.shared);
        let controls = self.controls.clone();
        let run = self.run;
        let spawned = thread::Builder::new()
            .name("media-job".into())
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || {
                let (lock, cv) = &*shared;
                loop {
                    let next = {
                        let mut state = lock.lock().unwrap();
                        state.latest.take().or_else(|| {
                            let (mut state, _) =
                                cv.wait_timeout(state, WORKER_IDLE_TIMEOUT).unwrap();
                            state.latest.take()
                        })
                    };
                    let Some(task) = next else {
                        break;
                    };
                    if !controls.send(PlayerCommand::MediaDone(run(task))) {
                        break;
                    }
                }
                lock.lock().unwrap().running = false;
            });
        if let Err(err) = spawned {
            lock.lock().unwrap().running = false;
            log::error!("Could not spawn media worker: {err}");
            return false;
        }
        true
    }
}

pub(super) struct MediaJobs {
    pub scan: OnDemandWorker<Scan>,
    pub details: OnDemandWorker<Details>,
}

impl MediaJobs {
    pub fn new(controls: WeakControls) -> Self {
        Self {
            scan: OnDemandWorker::new(controls.clone(), |scan: Scan| {
                let tracks = scan::scan(&scan.dir);
                Completion::Scan(scan, tracks)
            }),
            details: OnDemandWorker::new(controls, |details| match details {
                Details::Read(id, track, path) => {
                    Completion::LocalDetails(id, track, metadata::read_details(&path))
                }
                Details::Restore(track, source) => {
                    let details = source.render();
                    Completion::RestoredCover(track, source, details)
                }
            }),
        }
    }
}
