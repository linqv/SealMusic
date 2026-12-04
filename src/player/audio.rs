#[cfg(test)]
use std::sync::Condvar;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::Duration,
};

use rodio::{
    ChannelCount, SampleRate, Source,
    source::{SeekError, UniformSourceIterator},
};
use rtrb::{Consumer, Producer, RingBuffer};

use super::{
    clock::AudioClock,
    command::{PlayerCommand as Cmd, WeakControls},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Format {
    pub(super) channels: ChannelCount,
    pub(super) rate: SampleRate,
}

impl Format {
    fn block_samples(self) -> usize {
        let channels = usize::from(self.channels.get());
        (self.rate.get() as usize / 100).clamp(1, (8192 / channels).max(1)) * channels
    }
}

#[derive(Default)]
pub(super) struct Playback {
    current: Option<TrackAudio>,
}

struct TrackAudio {
    source: Arc<Mutex<Box<dyn Source + Send>>>,
    pcm: Arc<Pcm>,
    worker: Option<thread::Thread>,
}

struct Pcm {
    format: Format,
    block: usize,
    clock: Arc<AudioClock>,
    volume: AtomicU32,
    buffer: Mutex<Buffer>,
    active: AtomicBool,
    cancelled: AtomicBool,
    eof: AtomicBool,
    ended: AtomicBool,
    #[cfg(test)]
    ready: Condvar,
}

struct Buffer {
    samples: Option<Consumer<f32>>,
    had_samples: bool,
    attachment: u64,
    start: Duration,
    frames: u64,
}

const DECODER_STACK_BYTES: usize = 512 * 1024;

impl Pcm {
    fn position(&self, buffer: &Buffer) -> Duration {
        buffer.start
            + Duration::from_secs_f64(buffer.frames as f64 / f64::from(self.format.rate.get()))
    }

    fn decode(&self, source: &Mutex<Box<dyn Source + Send>>, mut ring: Producer<f32>) {
        let channels = usize::from(self.format.channels.get());
        let cap = self.block * 20;
        let mut samples = Vec::with_capacity(self.block);
        while !self.cancelled.load(Ordering::Acquire) {
            let mut guard = source.lock().unwrap();
            if !self.active.load(Ordering::Acquire)
                || self.eof.load(Ordering::Acquire)
                || ring.slots() < self.block
            {
                drop(guard);
                // A wake arriving before park is kept as a token, so a cancel is never missed.
                thread::park();
                continue;
            }

            // Only the decoder and seek share this lock. The audio callback reads the ring directly.
            samples.clear();
            samples.extend(guard.by_ref().take(self.block));
            // Preserve complete interleaved frames, including at the end of a malformed input.
            let len = samples.len() / channels * channels;
            ring.push_entire_slice(&samples[..len]).unwrap();
            let eof = samples.len() < self.block;
            if eof {
                self.eof.store(true, Ordering::Release);
            }
            if self.active.load(Ordering::Acquire) && (eof || cap - ring.slots() >= self.block * 3)
            {
                self.clock.set_flowing(true);
            }
            #[cfg(test)]
            self.ready.notify_all();
        }
    }
}

impl Playback {
    pub(super) fn prepare(
        &mut self,
        source: impl Source + Send + 'static,
        clock: Arc<AudioClock>,
        volume: f32,
    ) {
        self.clear();
        let format = Format {
            channels: source.channels(),
            rate: source.sample_rate(),
        };
        let block = format.block_samples();
        // Defer PCM ring buffer allocation and decoder thread until playback actually attaches.
        let source: Arc<Mutex<Box<dyn Source + Send>>> = Arc::new(Mutex::new(Box::new(
            UniformSourceIterator::new(source, format.channels, format.rate),
        )));
        let pcm = Arc::new(Pcm {
            format,
            block,
            clock,
            volume: AtomicU32::new(volume.to_bits()),
            buffer: Mutex::new(Buffer {
                samples: None,
                had_samples: false,
                attachment: 0,
                start: Duration::ZERO,
                frames: 0,
            }),
            active: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            eof: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            #[cfg(test)]
            ready: Condvar::new(),
        });
        self.current = Some(TrackAudio {
            source,
            pcm,
            worker: None,
        });
    }

    pub(super) fn format(&self) -> Option<Format> {
        self.current.as_ref().map(|audio| audio.pcm.format)
    }

    pub(super) fn empty(&self) -> bool {
        self.current.as_ref().is_none_or(|audio| audio.pcm.ended.load(Ordering::Acquire))
    }

    pub(super) fn attach(
        &mut self,
        generation: u64,
        tx: WeakControls,
        drain: Duration,
    ) -> impl Source + Send + 'static {
        let audio = self.current.as_mut().unwrap();
        let worker = audio
            .worker
            .get_or_insert_with(|| {
                let (producer, consumer) = RingBuffer::new(audio.pcm.block * 20);
                audio.pcm.buffer.lock().unwrap().samples = Some(consumer);
                let source = Arc::clone(&audio.source);
                let pcm = Arc::clone(&audio.pcm);
                thread::Builder::new()
                    .name("audio-dec".into())
                    .stack_size(DECODER_STACK_BYTES)
                    .spawn(move || pcm.decode(&source, producer))
                    .expect("audio decoder thread")
                    .thread()
                    .clone()
            })
            .clone();
        let pcm = audio.pcm.clone();
        let attachment = {
            let mut buffer = pcm.buffer.lock().unwrap();
            buffer.attachment = buffer.attachment.wrapping_add(1);
            pcm.active.store(true, Ordering::Release);
            let ready = pcm.eof.load(Ordering::Acquire)
                || buffer.samples.as_ref().map_or(0, Consumer::slots) >= pcm.block * 3;
            if ready {
                pcm.clock.set_flowing(true);
            }
            buffer.attachment
        };
        let drain_frames = (drain.as_secs_f64() * f64::from(pcm.format.rate.get())).ceil() as u64;
        worker.unpark();
        PcmSource {
            frame: vec![0.0; usize::from(pcm.format.channels.get())],
            channel: usize::from(pcm.format.channels.get()),
            pcm,
            worker,
            attachment,
            generation,
            tx,
            drain_frames,
            finished: false,
            primed: false,
        }
    }

    pub(super) fn pause(&self) {
        if let Some(audio) = &self.current {
            let buffer = audio.pcm.buffer.lock().unwrap();
            audio.pcm.active.store(false, Ordering::Release);
            audio.pcm.clock.set_flowing(false);
            audio.pcm.clock.store(audio.pcm.position(&buffer));
        }
    }

    pub(super) fn clear(&mut self) {
        if let Some(audio) = self.current.take() {
            audio.pcm.cancelled.store(true, Ordering::Release);
            audio.pcm.clock.set_flowing(false);
            if let Some(worker) = audio.worker {
                worker.unpark();
            }
        }
    }

    pub(super) fn try_seek(&self, position: Duration) -> Result<(), SeekError> {
        if let Some(audio) = &self.current {
            let mut source = audio.source.lock().unwrap();
            source.try_seek(position)?;
            let mut buffer = audio.pcm.buffer.lock().unwrap();
            buffer.attachment = buffer.attachment.wrapping_add(1);
            if let Some(samples) = buffer.samples.as_mut() {
                let available = samples.slots();
                samples.read_chunk(available).unwrap().commit_all();
            }
            buffer.start = position;
            buffer.frames = 0;
            audio.pcm.eof.store(false, Ordering::Release);
            audio.pcm.ended.store(false, Ordering::Release);
            audio.pcm.clock.set_flowing(false);
            buffer.had_samples |= !position.is_zero();
            audio.pcm.clock.store(position);
            if let Some(worker) = &audio.worker {
                worker.unpark();
            }
        }
        Ok(())
    }

    pub(super) fn set_volume(&self, volume: f32) {
        if let Some(audio) = &self.current {
            audio.pcm.volume.store(volume.to_bits(), Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    pub(super) fn wait_for_samples(&self, min_slots: usize, timeout: Duration) {
        let Some(audio) = &self.current else {
            return;
        };
        let deadline = std::time::Instant::now() + timeout;
        let mut buffer = audio.pcm.buffer.lock().unwrap();
        while !audio.pcm.eof.load(Ordering::Acquire)
            && buffer.samples.as_ref().map_or(0, Consumer::slots) < min_slots
        {
            let rem = deadline
                .checked_duration_since(std::time::Instant::now())
                .expect("timed out waiting for decoded samples");
            let (next, _) = audio.pcm.ready.wait_timeout(buffer, rem).unwrap();
            buffer = next;
        }
    }

    #[cfg(test)]
    pub(super) fn wait_primed(&self, timeout: Duration) {
        if let Some(audio) = &self.current {
            self.wait_for_samples(audio.pcm.block * 3, timeout);
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.clear();
    }
}

struct PcmSource {
    pcm: Arc<Pcm>,
    worker: thread::Thread,
    frame: Vec<f32>,
    channel: usize,
    attachment: u64,
    generation: u64,
    tx: WeakControls,
    drain_frames: u64,
    finished: bool,
    primed: bool,
}

impl Iterator for PcmSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.finished {
            return None;
        }
        if self.channel == self.frame.len() {
            self.frame.fill(0.0);
            if let Ok(mut buffer) = self.pcm.buffer.try_lock() {
                if self.pcm.cancelled.load(Ordering::Acquire)
                    || !self.pcm.active.load(Ordering::Acquire)
                    || buffer.attachment != self.attachment
                {
                    self.finished = true;
                    return None;
                }
                // EOF is published after the last block. Read it before checking for samples.
                let eof = self.pcm.eof.load(Ordering::Acquire);
                let slots = buffer.samples.as_ref().map_or(0, Consumer::slots);
                self.primed = self.primed || eof || slots >= self.pcm.block * 3;
                if self.primed
                    && buffer
                        .samples
                        .as_mut()
                        .is_some_and(|ring| ring.pop_entire_slice(&mut self.frame).is_ok())
                {
                    buffer.frames += 1;
                    buffer.had_samples = true;
                    let block_frames = (self.pcm.block / self.frame.len()).max(1) as u64;
                    if buffer.frames == 1 || buffer.frames.is_multiple_of(block_frames) {
                        self.pcm.clock.store(self.pcm.position(&buffer));
                        if buffer.frames.is_multiple_of(block_frames) {
                            self.worker.unpark();
                        }
                    }
                } else if eof {
                    self.pcm.clock.set_flowing(false);
                    // Let the device play queued samples before the worker closes the stream.
                    if !buffer.had_samples || self.drain_frames == 0 {
                        if !self.pcm.ended.load(Ordering::Relaxed) {
                            self.pcm.clock.store(self.pcm.position(&buffer));
                            self.pcm.ended.store(true, Ordering::Release);
                            self.tx.send(Cmd::TrackEnded {
                                generation: self.generation,
                                had_samples: buffer.had_samples,
                            });
                        }
                        self.finished = true;
                        return None;
                    }
                    self.drain_frames -= 1;
                } else {
                    self.primed = false;
                    self.pcm.clock.set_flowing(false);
                }
            }
            self.channel = 0;
        }
        let sample = self.frame[self.channel];
        self.channel += 1;
        Some(sample * f32::from_bits(self.pcm.volume.load(Ordering::Relaxed)))
    }
}

impl Source for PcmSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.pcm.format.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.pcm.format.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    struct SlowSource {
        started: Option<mpsc::Sender<()>>,
        release: mpsc::Receiver<()>,
    }

    impl Iterator for SlowSource {
        type Item = f32;

        fn next(&mut self) -> Option<Self::Item> {
            if let Some(started) = self.started.take() {
                started.send(()).unwrap();
                self.release.recv().ok()?;
            }
            Some(0.25)
        }
    }

    impl Source for SlowSource {
        fn current_span_len(&self) -> Option<usize> {
            None
        }
        fn channels(&self) -> ChannelCount {
            ChannelCount::MIN
        }
        fn sample_rate(&self) -> SampleRate {
            SampleRate::new(8000).unwrap()
        }
        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    #[test]
    fn buffered_samples_are_continuous_while_producer_holds_its_lock() {
        use rodio::buffer::SamplesBuffer;

        let mut playback = Playback::default();
        let rate = SampleRate::new(48_000).unwrap();
        let signal =
            (0..4_800).map(|index| 0.25 + (index % 100) as f32 / 800.0).collect::<Vec<_>>();
        playback.prepare(
            SamplesBuffer::new(ChannelCount::MIN, rate, signal.clone()),
            Arc::new(AudioClock::new(Duration::ZERO)),
            1.0,
        );
        let mut output = playback.attach(1, WeakControls::default(), Duration::ZERO);
        playback.wait_for_samples(2_000, Duration::from_secs(2));
        let audio = playback.current.as_ref().unwrap();
        let guard = audio.source.lock().unwrap();
        let continuous = signal[..2_000].iter().copied().eq(output.by_ref().take(2_000));
        drop(guard);
        assert!(continuous);
    }

    #[test]
    fn stalled_decoder_allows_output_to_pause_and_reattach_without_seeking() {
        let (entered, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let clock = Arc::new(AudioClock::new(Duration::ZERO));
        let mut playback = Playback::default();
        playback.prepare(
            SlowSource {
                started: Some(entered),
                release: wait,
            },
            clock.clone(),
            1.0,
        );
        let mut first = playback.attach(1, WeakControls::default(), Duration::ZERO);
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first.next(), Some(0.0));
        assert_eq!(clock.position(), Duration::ZERO);

        playback.pause();
        let mut resumed = playback.attach(1, WeakControls::default(), Duration::ZERO);
        assert_eq!(first.next(), None);
        assert_eq!(first.next(), None);
        assert_eq!(resumed.next(), Some(0.0));
        release.send(()).unwrap();

        playback.wait_primed(Duration::from_secs(2));
        assert_eq!(resumed.next(), Some(0.25));
        assert_eq!(clock.position(), Duration::from_micros(125));
    }
}
