#[cfg(test)]
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rodio::{
    DeviceSinkBuilder, MixerDeviceSink,
    cpal::{
        self, Error, ErrorKind, SampleFormat,
        traits::{DeviceTrait, HostTrait},
    },
    mixer::Mixer,
};

use super::{
    audio::Format,
    command::{PlayerCommand as Cmd, WeakControls},
};

#[derive(Default)]
pub(super) struct Output {
    generation: u64,
    active: Option<Active>,
    retry_attempt: usize,
    retry: Option<(u64, Instant)>,
    default_config_for: Option<Format>,
    #[cfg(test)]
    test_mixer: Option<Mixer>,
    #[cfg(test)]
    test_gate: Option<Arc<(Mutex<bool>, Condvar)>>,
    #[cfg(test)]
    pub(super) fail_open: bool,
}

struct Active {
    requested: Format,
    #[cfg(test)]
    used_default_fallback: bool,
    mixer: Mixer,
    drain: Duration,
    _sink: Option<MixerDeviceSink>,
}

impl Output {
    #[cfg(test)]
    pub(super) fn simulated(mixer: Mixer) -> Self {
        Self {
            test_mixer: Some(mixer),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn simulated_with_gate(mixer: Mixer, gate: Arc<(Mutex<bool>, Condvar)>) -> Self {
        Self {
            test_mixer: Some(mixer),
            test_gate: Some(gate),
            ..Self::default()
        }
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn is_open(&self) -> bool {
        self.active.is_some()
    }

    #[cfg(test)]
    pub(super) fn used_default_fallback(&self) -> bool {
        self.active.as_ref().is_some_and(|active| active.used_default_fallback)
    }

    pub(super) fn reset_retries(&mut self) {
        self.retry_attempt = 0;
        self.retry = None;
    }

    pub(super) fn schedule_retry(&mut self) -> bool {
        const DELAYS_MS: [u64; 3] = [150, 350, 700];
        let Some(&delay) = DELAYS_MS.get(self.retry_attempt) else {
            self.retry = None;
            return false;
        };
        self.retry_attempt += 1;
        self.retry = Some((self.generation, Instant::now() + Duration::from_millis(delay)));
        true
    }

    pub(super) fn pending_retry(&self) -> Option<(u64, Instant)> {
        self.retry
    }

    pub(super) fn take_retry(&mut self) -> Option<u64> {
        self.retry.take().map(|(generation, _)| generation)
    }

    pub(super) fn stream_failed(&mut self, kind: ErrorKind) {
        if let Some(active) = &self.active
            && (kind == ErrorKind::UnsupportedConfig || self.retry_attempt >= 1)
        {
            self.default_config_for = Some(active.requested);
        }
        self.close();
    }

    pub(super) fn close(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.active = None;
        self.retry = None;
        #[cfg(test)]
        if let Some(gate) = &self.test_gate {
            *gate.0.lock().unwrap() = false;
            gate.1.notify_all();
        }
    }

    pub(super) fn mixer(
        &mut self,
        format: Format,
        tx: &WeakControls,
    ) -> Result<(&Mixer, Duration), String> {
        if self.active.as_ref().is_none_or(|active| active.requested != format) {
            self.close();
            let use_default = self.default_config_for == Some(format);
            if !use_default {
                self.default_config_for = None;
            }
            #[cfg(test)]
            if self.fail_open {
                return Err("Audio output: no simulated device".into());
            }
            #[cfg(test)]
            if let Some(mixer) = self.test_mixer.as_ref() {
                self.active = Some(Active {
                    requested: format,
                    used_default_fallback: use_default,
                    mixer: mixer.clone(),
                    drain: Duration::ZERO,
                    _sink: None,
                });
                if let Some(gate) = &self.test_gate {
                    *gate.0.lock().unwrap() = true;
                    gate.1.notify_all();
                }
            }
            if self.active.is_none() {
                let sink = open(format, !use_default, &mut self.generation, tx)?;
                let config = sink.config();
                let drain = match config.buffer_size() {
                    cpal::BufferSize::Fixed(frames) => {
                        Duration::from_secs_f64(
                            f64::from(*frames) / f64::from(config.sample_rate().get()),
                        ) * 2
                    }
                    cpal::BufferSize::Default => Duration::from_millis(100),
                };
                self.active = Some(Active {
                    requested: format,
                    #[cfg(test)]
                    used_default_fallback: use_default,
                    mixer: sink.mixer().clone(),
                    drain,
                    _sink: Some(sink),
                });
            }
        }
        let active = self.active.as_ref().unwrap();
        Ok((&active.mixer, active.drain))
    }
}

fn open(
    format: Format,
    prefer_native: bool,
    generation: &mut u64,
    tx: &WeakControls,
) -> Result<MixerDeviceSink, String> {
    let host = cpal::default_host();
    let primary = host.id();
    let first_error = match open_on_host(&host, format, prefer_native, generation, tx) {
        Ok(sink) => return Ok(sink),
        Err(err) => err,
    };
    #[cfg(target_os = "linux")]
    for id in [
        #[cfg(feature = "pipewire")]
        cpal::HostId::PipeWire,
        cpal::HostId::PulseAudio,
        cpal::HostId::Alsa,
    ] {
        if id != primary
            && let Ok(host) = cpal::host_from_id(id)
            && let Ok(sink) = open_on_host(&host, format, prefer_native, generation, tx)
        {
            return Ok(sink);
        }
    }
    Err(format!("Audio output: {primary:?}: {first_error}"))
}

fn open_on_host(
    host: &cpal::Host,
    format: Format,
    prefer_native: bool,
    generation: &mut u64,
    tx: &WeakControls,
) -> Result<MixerDeviceSink, String> {
    let device = host.default_output_device().ok_or("No default device")?;
    let default = device.default_output_config().map_err(|err| err.to_string())?;
    let channels = format.channels.get();
    let rate = format.rate.get();
    let mut try_open = |config: DeviceSinkBuilder| {
        *generation = generation.wrapping_add(1);
        let generation = *generation;
        let tx = tx.clone();
        let mut sink = config
            .with_error_callback(move |error| {
                tx.send(Cmd::OutputError {
                    generation,
                    error,
                });
            })
            .open_stream()?;
        sink.log_on_drop(false);
        Ok::<_, rodio::DeviceSinkError>(sink)
    };

    let sink = if prefer_native {
        let preferred = DeviceSinkBuilder::default()
            .with_device(device.clone())
            .with_channels(format.channels)
            .with_sample_rate(format.rate)
            .with_sample_format(SampleFormat::F32);
        let default_matches_preferred = default.channels() == channels
            && default.sample_rate() == rate
            && default.sample_format() == SampleFormat::F32;
        match try_open(preferred) {
            Ok(sink) => sink,
            Err(err) if default_matches_preferred => return Err(format!("{err:?}")),
            Err(_) => try_open(
                DeviceSinkBuilder::default().with_device(device).with_supported_config(&default),
            )
            .map_err(|err| format!("{err:?}"))?,
        }
    } else {
        try_open(DeviceSinkBuilder::default().with_device(device).with_supported_config(&default))
            .map_err(|err| format!("{err:?}"))?
    };
    let config = sink.config();
    log::info!(
        "Audio output {:?}: source {} Hz/{} ch, stream {} Hz/{} ch {}",
        host.id(),
        rate,
        channels,
        config.sample_rate(),
        config.channel_count(),
        config.sample_format(),
    );
    Ok(sink)
}

pub(super) fn needs_recovery(error: &Error) -> bool {
    !matches!(error.kind(), ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied | ErrorKind::Xrun)
}

#[cfg(test)]
mod tests {
    use rodio::{ChannelCount, SampleRate};

    use super::*;

    #[test]
    fn output_falls_back_to_default_config_on_async_unsupported_config_and_resets_on_new_format() {
        let (mixer, _source) =
            rodio::mixer::mixer(ChannelCount::new(2).unwrap(), SampleRate::new(48_000).unwrap());
        let mut output = Output::simulated(mixer);
        let tx = WeakControls::default();
        let format_a = Format {
            channels: ChannelCount::new(6).unwrap(),
            rate: SampleRate::new(44_100).unwrap(),
        };
        let format_b = Format {
            channels: ChannelCount::new(2).unwrap(),
            rate: SampleRate::new(48_000).unwrap(),
        };

        output.mixer(format_a, &tx).unwrap();
        assert!(!output.used_default_fallback());

        output.stream_failed(ErrorKind::UnsupportedConfig);
        output.mixer(format_a, &tx).unwrap();
        assert!(output.used_default_fallback());

        output.mixer(format_b, &tx).unwrap();
        assert!(!output.used_default_fallback());

        // First failure retries native configuration; second failure falls back to default.
        output.stream_failed(ErrorKind::StreamInvalidated);
        assert!(output.schedule_retry());
        output.mixer(format_b, &tx).unwrap();
        assert!(!output.used_default_fallback());

        output.stream_failed(ErrorKind::StreamInvalidated);
        assert!(output.schedule_retry());
        output.mixer(format_b, &tx).unwrap();
        assert!(output.used_default_fallback());
    }
}
