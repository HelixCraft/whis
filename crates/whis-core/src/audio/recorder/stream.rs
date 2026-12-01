//! Unified audio stream building with platform-specific handling.

use anyhow::Result;
use cpal::traits::DeviceTrait;
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::AudioStreamSender;
use super::processor::SampleProcessor;

/// Shared health counters for one capture stream.
///
/// The audio callback increments `blocks` for every delivered buffer. A
/// supervisor thread watches it to detect a capture stream that silently died
/// (cpal can get stuck on `POLLERR` and stop reading audio without dropping the
/// stream).
pub struct StreamHealth {
    blocks: AtomicU64,
    errors: AtomicU64,
    last_error_log: Mutex<Option<Instant>>,
}

impl StreamHealth {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            blocks: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            last_error_log: Mutex::new(None),
        })
    }

    fn record_block(&self) {
        self.blocks.fetch_add(1, Ordering::Relaxed);
    }

    /// Number of buffers delivered so far. Used to detect a stalled stream.
    pub fn blocks(&self) -> u64 {
        self.blocks.load(Ordering::Relaxed)
    }

    fn record_error(&self, err: cpal::StreamError) {
        let count = self.errors.fetch_add(1, Ordering::Relaxed);

        // A broken stream can report millions of errors per second. Log the
        // first few, then at most one every ten seconds.
        let log = {
            let mut last = self.last_error_log.lock().unwrap();
            match *last {
                Some(at) if at.elapsed() < Duration::from_secs(10) => count < 3,
                _ => {
                    *last = Some(Instant::now());
                    true
                }
            }
        };

        if log {
            crate::warn!("Audio stream error ({count} total): {err}");
        }
    }
}

/// Build a typed audio input stream.
fn build_stream<T>(
    device: &Device,
    config: &StreamConfig,
    samples: Arc<Mutex<Vec<f32>>>,
    processor: SampleProcessor,
    stream_tx: Option<Arc<AudioStreamSender>>,
    health: Arc<StreamHealth>,
) -> Result<Stream>
where
    T: cpal::Sample + cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    // Wrap processor in Arc<Mutex> for sharing with audio callback
    let processor = Arc::new(Mutex::new(processor));

    let error_health = Arc::clone(&health);
    let err_fn = move |err| error_health.record_error(err);

    let stream = device.build_input_stream(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            health.record_block();

            // Convert to f32
            let f32_samples: Vec<f32> =
                data.iter().map(|&s| cpal::Sample::from_sample(s)).collect();

            // Process through resampler and VAD (if enabled)
            let processed_samples = processor.lock().unwrap().process(&f32_samples);

            // Store processed samples (speech only if VAD enabled)
            if !processed_samples.is_empty() {
                samples
                    .lock()
                    .unwrap()
                    .extend_from_slice(&processed_samples);

                // Stream samples if channel is configured (for real-time transcription).
                // Unbounded, so this never blocks the audio callback and never drops audio.
                if let Some(ref tx) = stream_tx {
                    let _ = tx.send(processed_samples);
                }
            }
        },
        err_fn,
        None,
    )?;

    Ok(stream)
}

/// Build an input stream for a concrete sample format.
pub(super) fn build_stream_for_format(
    device: &Device,
    config: &StreamConfig,
    format: SampleFormat,
    samples: Arc<Mutex<Vec<f32>>>,
    processor: SampleProcessor,
    stream_tx: Option<Arc<AudioStreamSender>>,
    health: Arc<StreamHealth>,
) -> Result<Stream> {
    match format {
        SampleFormat::F32 => {
            build_stream::<f32>(device, config, samples, processor, stream_tx, health)
        }
        SampleFormat::I16 => {
            build_stream::<i16>(device, config, samples, processor, stream_tx, health)
        }
        SampleFormat::U16 => {
            build_stream::<u16>(device, config, samples, processor, stream_tx, health)
        }
        other => anyhow::bail!("Unsupported sample format: {other:?}"),
    }
}
