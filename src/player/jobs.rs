use std::{
    io,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, Weak, mpsc},
    thread,
    time::Duration,
};

use super::command::{PlayerCommand, Request};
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
    controls: Weak<mpsc::Sender<Request>>,
    run: Arc<dyn Fn(T) -> Completion + Send + Sync>,
}

struct WorkerState<T> {
    latest: Option<T>,
    running: bool,
}

impl<T: Send + 'static> OnDemandWorker<T> {
    fn new(
        controls: Weak<mpsc::Sender<Request>>,
        run: impl Fn(T) -> Completion + Send + Sync + 'static,
    ) -> Self {
        Self {
            shared: Arc::new((
                Mutex::new(WorkerState {
                    latest: None,
                    running: false,
                }),
                Condvar::new(),
            )),
            controls,
            run: Arc::new(run),
        }
    }

    pub fn send(&self, task: T) -> Result<(), ()> {
        if self.controls.strong_count() == 0 {
            return Err(());
        }
        let (lock, cv) = &*self.shared;
        let mut state = lock.lock().unwrap();
        // Coalesce superseded requests so only the most recent task executes.
        state.latest = Some(task);
        if state.running {
            cv.notify_one();
            return Ok(());
        }
        state.running = true;
        drop(state);

        let shared = Arc::clone(&self.shared);
        let controls = self.controls.clone();
        let run = Arc::clone(&self.run);
        let spawned = thread::Builder::new()
            .name("media-job".into())
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || {
                let (lock, cv) = &*shared;
                loop {
                    let next = {
                        let mut state = lock.lock().unwrap();
                        if let Some(task) = state.latest.take() {
                            Some(task)
                        } else {
                            let (mut state, _) =
                                cv.wait_timeout(state, WORKER_IDLE_TIMEOUT).unwrap();
                            match state.latest.take() {
                                Some(task) => Some(task),
                                None => {
                                    state.running = false;
                                    None
                                }
                            }
                        }
                    };
                    let Some(task) = next else {
                        crate::trim_allocator();
                        break;
                    };
                    let done = run(task);
                    let Some(tx) = controls.upgrade() else {
                        lock.lock().unwrap().running = false;
                        break;
                    };
                    if tx
                        .send(Request {
                            command: PlayerCommand::MediaDone(done),
                            #[cfg(target_os = "linux")]
                            reply: None,
                        })
                        .is_err()
                    {
                        lock.lock().unwrap().running = false;
                        break;
                    }
                }
            });
        if spawned.is_err() {
            lock.lock().unwrap().running = false;
            return Err(());
        }
        Ok(())
    }
}

pub(super) struct MediaJobs {
    pub scan: OnDemandWorker<Scan>,
    pub details: OnDemandWorker<Details>,
}

impl MediaJobs {
    pub fn new(controls: Weak<mpsc::Sender<Request>>) -> Self {
        Self {
            scan: OnDemandWorker::new(controls.clone(), |scan: Scan| {
                let tracks = scan::scan(&scan.dir);
                crate::trim_allocator();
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
