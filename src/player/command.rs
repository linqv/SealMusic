use std::{
    path::PathBuf,
    sync::{Arc, Weak, mpsc},
    time::Duration,
};

use super::state::LoopMode;
use crate::library::{SortKey, TrackId};

pub enum PlayerCommand {
    Play,
    Pause,
    TogglePlayPause,
    Stop,
    PlayTrack(TrackId),
    PlayPlaylistTrack(TrackId),
    SetPlaylistVisible(bool),
    PlayCollectionTrack(usize, TrackId, bool),
    SelectCollection(usize),
    CreateCollection(String),
    ToggleLike(TrackId),
    AddToCollection(usize, TrackId),
    RemoveFromCollection(usize, TrackId),
    Next,
    Previous,
    SeekTo(Option<TrackId>, Duration),
    SeekRelative(i64),
    SetVolume(f32),
    SetLoopMode(LoopMode),
    SetShuffle(bool),
    Refresh(PathBuf),
    Sort(SortKey, bool),
    Search(String),
    ReloadDetails,
    MediaDone(super::jobs::Completion),
    TrackEnded {
        generation: u64,
        had_samples: bool,
    },
    OutputError {
        generation: u64,
        error: rodio::CpalError,
    },
    RetryOutput {
        generation: u64,
    },
    #[cfg(target_os = "linux")]
    SearchCatalog(String, String, u32),
    #[cfg(target_os = "linux")]
    CancelCatalog,
    #[cfg(target_os = "linux")]
    AbortCatalogSearch,
    #[cfg(target_os = "linux")]
    PlayCatalog(TrackId),
    #[cfg(target_os = "linux")]
    ImportScript(PathBuf),
    #[cfg(target_os = "linux")]
    SelectScript(String),
    #[cfg(target_os = "linux")]
    RemoveScript(String),
    #[cfg(target_os = "linux")]
    EnableScript(bool),
    #[cfg(target_os = "linux")]
    OnlineDone(super::online::Completion),
    #[cfg(target_os = "linux")]
    PlayLocalSource(TrackId),
    #[cfg(target_os = "linux")]
    SetOnlineQuality(String),
    #[cfg(target_os = "linux")]
    Raise,
    #[cfg(target_os = "linux")]
    Quit,
    Shutdown,
}

pub struct Request {
    pub command: PlayerCommand,
    #[cfg(target_os = "linux")]
    pub reply: Option<futures_channel::oneshot::Sender<Result<(), String>>>,
}

#[derive(Clone)]
pub struct Controls(Arc<mpsc::Sender<Request>>);

#[derive(Clone, Default)]
pub(super) struct WeakControls(Weak<mpsc::Sender<Request>>);

impl WeakControls {
    pub(super) fn send(&self, command: PlayerCommand) -> bool {
        let Some(tx) = self.0.upgrade() else {
            return false;
        };
        tx.send(Request {
            command,
            #[cfg(target_os = "linux")]
            reply: None,
        })
        .is_ok()
    }

    pub(super) fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }
}

pub struct Inbox {
    pub rx: mpsc::Receiver<Request>,
    pub(super) sender: WeakControls,
}

impl Controls {
    pub fn channel() -> (Self, Inbox) {
        let (tx, rx) = mpsc::channel();
        let tx = Arc::new(tx);
        let inbox = Inbox {
            rx,
            sender: WeakControls(Arc::downgrade(&tx)),
        };
        (Self(tx), inbox)
    }

    pub fn send(&self, command: PlayerCommand) {
        if self
            .0
            .send(Request {
                command,
                #[cfg(target_os = "linux")]
                reply: None,
            })
            .is_err()
        {
            log::debug!("Playback worker has closed");
        }
    }
    #[cfg(target_os = "linux")]
    pub async fn execute(&self, command: PlayerCommand) -> Result<(), String> {
        let (tx, rx) = futures_channel::oneshot::channel();
        self.0
            .send(Request {
                command,
                reply: Some(tx),
            })
            .map_err(|_| "Playback worker closed")?;
        rx.await.map_err(|_| "Playback worker closed")?
    }
}
