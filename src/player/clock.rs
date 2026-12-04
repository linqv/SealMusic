use std::{
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

static UI_WAKER: OnceLock<fn()> = OnceLock::new();

pub fn set_ui_waker(waker: fn()) {
    let _ = UI_WAKER.set(waker);
}

fn duration_to_micros(duration: Duration) -> u64 {
    duration.as_micros().min(u64::MAX as u128) as u64
}

/// Playback position projected to UI and MPRIS without locking the PCM buffer.
#[derive(Debug)]
pub struct AudioClock {
    pos_us: AtomicU64,
    flowing: AtomicBool,
    wake_on_flow: AtomicBool,
}

impl AudioClock {
    pub fn new(initial: Duration) -> Self {
        Self {
            pos_us: AtomicU64::new(duration_to_micros(initial)),
            flowing: AtomicBool::new(false),
            wake_on_flow: AtomicBool::new(false),
        }
    }

    pub fn store(&self, pos: Duration) {
        self.pos_us.store(duration_to_micros(pos), Ordering::Relaxed);
    }

    pub fn position(&self) -> Duration {
        Duration::from_micros(self.pos_us.load(Ordering::Relaxed))
    }

    pub fn set_flowing(&self, flowing: bool) {
        if flowing {
            self.flowing.store(true, Ordering::SeqCst);
            if self.wake_on_flow.swap(false, Ordering::SeqCst)
                && let Some(&wake) = UI_WAKER.get()
            {
                wake();
            }
        } else {
            self.flowing.store(false, Ordering::SeqCst);
        }
    }

    pub fn is_flowing_or_arm_wake(&self) -> bool {
        if self.flowing.load(Ordering::SeqCst) {
            return true;
        }
        self.wake_on_flow.store(true, Ordering::SeqCst);
        if self.flowing.load(Ordering::SeqCst) {
            self.wake_on_flow.store(false, Ordering::SeqCst);
            return true;
        }
        false
    }
}
