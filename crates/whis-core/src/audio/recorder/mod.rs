//! Audio recording with real-time resampling and optional VAD.

mod config;
mod processor;
mod stream;

pub use config::RecorderConfig;

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, SampleFormat, StreamConfig};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(target_os = "linux")]
use std::thread::JoinHandle;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

use super::devices;
use super::vad::{VadConfig, VadProcessor};
use crate::resample::{FrameResampler, WHISPER_SAMPLE_RATE};

use processor::SampleProcessor;
use stream::{StreamHealth, build_stream_for_format};

/// Sender type for streaming audio samples during recording.
///
/// The channel is unbounded on purpose: the audio callback must never block and
/// must never drop a block. A bounded channel with `try_send` silently loses
/// audio whenever the consumer falls behind (denoising, transcription, a busy
/// runtime), which truncates both the transcript and the chunk tail.
pub type AudioStreamSender = tokio::sync::mpsc::UnboundedSender<Vec<f32>>;

/// A capture stream plus the supervisor that keeps it alive.
///
/// cpal can get stuck on `POLLERR` (common with the PipeWire ALSA plugin and
/// USB microphones): the error callback fires forever, no more audio is read,
/// and the stream itself is never dropped. Recording would silently continue
/// with only the audio captured before the error. The supervisor watches the
/// callback counter and opens a fresh stream when it stops advancing.
#[cfg(target_os = "linux")]
struct CaptureSupervisor {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// Everything needed to reopen the capture stream after it dies.
#[cfg(target_os = "linux")]
struct CaptureSpec {
    requested_device: Option<String>,
    actual_device: String,
    config: StreamConfig,
    sample_format: SampleFormat,
    processor: Arc<Mutex<SampleProcessor>>,
    samples: Arc<Mutex<Vec<f32>>>,
    stream_tx: Option<Arc<AudioStreamSender>>,
    slot: Arc<Mutex<Option<cpal::Stream>>>,
    health: Arc<StreamHealth>,
}

/// Audio recorder with real-time resampling to 16kHz mono.
///
/// # Platform Notes
/// - **macOS**: Contains unsafe Send impl due to cpal::Stream limitations
/// - **Linux**: ALSA error suppression is automatically initialized
pub struct AudioRecorder {
    samples: Arc<Mutex<Vec<f32>>>,
    /// Output sample rate (always 16kHz after resampling)
    sample_rate: u32,
    /// Output channels (always 1/mono after resampling)
    channels: u16,
    /// The stream lives in a shared slot so the supervisor can replace it.
    stream: Option<Arc<Mutex<Option<cpal::Stream>>>>,
    /// Real-time resampler (converts device rate to 16kHz mono)
    /// Created when recording starts (needs device sample rate)
    resampler: Option<Arc<Mutex<FrameResampler>>>,
    /// Sample processor (combines resampler and VAD)
    processor: Option<Arc<Mutex<SampleProcessor>>>,
    /// Voice Activity Detection processor (optional, filters silence)
    vad: Option<Arc<Mutex<VadProcessor>>>,
    /// VAD configuration for next recording
    vad_config: VadConfig,
    /// Optional sender for streaming samples during recording
    stream_tx: Option<Arc<AudioStreamSender>>,
    #[cfg(target_os = "linux")]
    supervisor: Option<CaptureSupervisor>,
}

// SAFETY: AudioRecorder is always used behind a Mutex in AppState, ensuring
// single-threaded access. The cpal::Stream on macOS contains non-Send types
// (AudioObjectPropertyListener with FnMut), but we never move the AudioRecorder
// between threads - it's created, used, and dropped on the same thread.
// The Mutex only protects against concurrent access within the Tauri async runtime.
//
// TODO(macos): Refactor to eliminate this unsafe impl. Possible approaches:
// 1. Channel-based: Move Stream to dedicated audio thread, communicate via mpsc channels
// 2. Actor pattern: AudioRecorder sends commands to an actor that owns the Stream
// Requires macOS hardware for testing.
#[cfg(target_os = "macos")]
unsafe impl Send for AudioRecorder {}

impl AudioRecorder {
    /// Create a new audio recorder.
    pub fn new() -> Result<Self> {
        Ok(AudioRecorder {
            samples: Arc::new(Mutex::new(Vec::new())),
            sample_rate: WHISPER_SAMPLE_RATE, // Output is always 16kHz
            channels: 1,                      // Output is always mono
            stream: None,
            resampler: None,
            processor: None,
            vad: None,
            vad_config: VadConfig::default(),
            stream_tx: None,
            #[cfg(target_os = "linux")]
            supervisor: None,
        })
    }

    /// Configure Voice Activity Detection for the next recording.
    /// VAD filters out silence to reduce audio size and improve transcription.
    pub fn set_vad(&mut self, enabled: bool, threshold: f32) {
        self.vad_config = VadConfig {
            enabled,
            threshold: threshold.clamp(0.0, 1.0),
        };
    }

    /// Start recording with the default input device.
    pub fn start_recording(&mut self) -> Result<()> {
        self.start_recording_with_device(None)
    }

    /// Start recording with a specific device name.
    ///
    /// # Parameters
    /// - `device_name`: Name of the device to use (None = system default)
    pub fn start_recording_with_device(&mut self, device_name: Option<&str>) -> Result<()> {
        // A previous supervisor must never keep the new recording's microphone.
        self.shutdown_capture();

        devices::init_platform();
        let device = open_input_device(device_name)?;

        let actual_device_name = device
            .description()
            .map(|d| d.to_string())
            .unwrap_or_else(|_| "<unknown>".to_string());
        crate::verbose!("Audio device: {}", actual_device_name);

        let config = device
            .default_input_config()
            .context("Failed to get default input config")?;

        // Force mono on Android - emulators and some devices don't support stereo input
        #[cfg(target_os = "android")]
        let device_channels = 1u16;
        #[cfg(not(target_os = "android"))]
        let device_channels = config.channels();

        let device_sample_rate = config.sample_rate();
        let sample_format = config.sample_format();

        crate::verbose!(
            "Audio device: {} Hz, {} channel(s) -> resampling to {} Hz mono",
            device_sample_rate,
            device_channels,
            WHISPER_SAMPLE_RATE
        );

        // Create real-time resampler (device rate -> 16kHz mono)
        let resampler = FrameResampler::new(device_sample_rate, device_channels)
            .context("Failed to create resampler")?;
        let resampler = Arc::new(Mutex::new(resampler));
        self.resampler = Some(resampler.clone());

        // Create sample processor
        let processor = self.create_processor(resampler.clone())?;
        let processor = Arc::new(Mutex::new(processor));
        self.processor = Some(processor.clone());

        // Output is always 16kHz mono after resampling
        self.sample_rate = WHISPER_SAMPLE_RATE;
        self.channels = 1;

        let mut stream_config = cpal::StreamConfig {
            channels: device_channels,
            sample_rate: config.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        };
        stream_config.buffer_size = pick_buffer_size(&device, &stream_config);
        if let cpal::BufferSize::Fixed(frames) = stream_config.buffer_size {
            crate::verbose!("Capture buffer: {frames} frames");
        }

        let samples = self.samples.clone();
        samples.lock().unwrap().clear();

        let health = StreamHealth::new();
        let build = |cfg: &cpal::StreamConfig| {
            build_stream_for_format(
                &device,
                cfg,
                sample_format,
                samples.clone(),
                processor.lock().unwrap().clone(),
                self.stream_tx.clone(),
                health.clone(),
            )
        };
        let stream = match build(&stream_config) {
            Ok(stream) => stream,
            Err(err) if matches!(stream_config.buffer_size, cpal::BufferSize::Fixed(_)) => {
                crate::warn!("Fixed capture buffer rejected ({err}), using device default");
                stream_config.buffer_size = cpal::BufferSize::Default;
                build(&stream_config)?
            }
            Err(err) => return Err(err),
        };
        stream.play()?;

        // Store stream to keep it alive; dropping it will release the microphone
        let slot = Arc::new(Mutex::new(Some(stream)));
        self.stream = Some(slot.clone());

        #[cfg(target_os = "linux")]
        {
            let stop = Arc::new(AtomicBool::new(false));
            let spec = CaptureSpec {
                requested_device: device_name.map(str::to_string),
                actual_device: actual_device_name,
                config: stream_config,
                sample_format,
                processor,
                samples,
                stream_tx: self.stream_tx.clone(),
                slot,
                health,
            };
            self.supervisor = Some(CaptureSupervisor {
                handle: spawn_supervisor(spec, stop.clone()),
                stop,
            });
        }

        Ok(())
    }

    /// Create a sample processor with the appropriate VAD configuration.
    fn create_processor(
        &mut self,
        resampler: Arc<Mutex<FrameResampler>>,
    ) -> Result<SampleProcessor> {
        if self.vad_config.enabled {
            crate::verbose!("VAD enabled (threshold: {:.2})", self.vad_config.threshold);
            let vad_processor = VadProcessor::new(true, self.vad_config.threshold)
                .context("Failed to create VAD processor")?;
            let vad = Arc::new(Mutex::new(vad_processor));
            self.vad = Some(vad.clone());
            Ok(SampleProcessor::with_vad(resampler, vad))
        } else {
            self.vad = None;
            Ok(SampleProcessor::new(resampler))
        }
    }

    /// Start recording and stream samples to a channel for real-time processing.
    ///
    /// Returns a receiver that receives chunks of resampled 16kHz mono f32 samples
    /// as they are recorded. The receiver should be consumed in a separate async task.
    ///
    /// Used by streaming transcription providers like OpenAI Realtime API.
    pub fn start_recording_streaming(
        &mut self,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<Vec<f32>>> {
        self.start_recording_streaming_with_device(None)
    }

    /// Start recording with streaming and a specific device name.
    pub fn start_recording_streaming_with_device(
        &mut self,
        device_name: Option<&str>,
    ) -> Result<tokio::sync::mpsc::UnboundedReceiver<Vec<f32>>> {
        // Create channel for streaming samples
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.stream_tx = Some(Arc::new(tx));

        // Start recording normally
        self.start_recording_with_device(device_name)?;

        Ok(rx)
    }

    /// Stop recording and return the recording data.
    /// The stream is dropped here, making the returned RecordingData Send-safe.
    pub fn stop_recording(&mut self) -> Result<RecordingData> {
        // Stop the supervisor first: it must not reopen the stream while stopping.
        self.shutdown_capture();

        // Drop the streaming sender to signal end of audio to receivers
        self.stream_tx = None;

        // Flush the processor to get any remaining buffered samples
        let flushed_samples = if let Some(processor) = &self.processor {
            processor.lock().unwrap().flush()
        } else {
            Vec::new()
        };
        self.processor = None;
        self.resampler = None;

        {
            self.vad = None;
        }

        // Take ownership of samples and append flushed samples
        let mut samples: Vec<f32> = {
            let mut guard = self.samples.lock().unwrap();
            std::mem::take(&mut *guard)
        };
        samples.extend_from_slice(&flushed_samples);

        if samples.is_empty() {
            crate::verbose!("No audio samples captured");
            anyhow::bail!("No audio data recorded");
        }

        // Output is always 16kHz mono
        let duration_secs = samples.len() as f32 / self.sample_rate as f32;
        crate::verbose!(
            "Recorded {} samples ({:.1}s at {} Hz mono)",
            samples.len(),
            duration_secs,
            self.sample_rate
        );

        Ok(RecordingData { samples })
    }

    /// Drop the capture stream and stop the supervisor.
    fn shutdown_capture(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(supervisor) = self.supervisor.take() {
            supervisor.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = supervisor.handle {
                let _ = handle.join();
            }
        }

        if let Some(slot) = self.stream.take() {
            let stream = slot.lock().unwrap().take();
            drop(stream);
        }
    }
}

impl Drop for AudioRecorder {
    fn drop(&mut self) {
        self.shutdown_capture();
    }
}

impl Default for AudioRecorder {
    fn default() -> Self {
        Self::new().expect("Failed to create AudioRecorder")
    }
}

/// Open an input device by name, falling back to fuzzy matching and the default.
fn open_input_device(device_name: Option<&str>) -> Result<cpal::Device> {
    let host = cpal::default_host();

    let Some(name) = device_name else {
        return host
            .default_input_device()
            .context("No input device available");
    };

    // Try exact match first
    if let Some(device) = host.input_devices()?.find(|d| {
        d.description()
            .map(|n| n.to_string() == name)
            .unwrap_or(false)
    }) {
        return Ok(device);
    }

    // Fallback: fuzzy match using word containment. This handles PulseAudio
    // technical names vs CPAL human-readable names.
    host.input_devices()?
        .find(|d| {
            d.description()
                .map(|desc| devices::fuzzy_device_match(name, &desc.to_string()))
                .unwrap_or(false)
        })
        .with_context(|| format!("Audio device '{name}' not found"))
}

/// Pick a capture buffer large enough that a briefly busy system does not
/// overrun the device.
///
/// cpal's default buffer is short. A CPU spike - for example while a chunk is
/// being denoised and transcribed - can delay the capture thread long enough
/// to overrun ALSA, and cpal then gets stuck on `POLLERR` and silently stops
/// delivering audio. A quarter second of buffer absorbs such spikes.
fn pick_buffer_size(device: &Device, config: &StreamConfig) -> cpal::BufferSize {
    const TARGET_MS: u32 = 250;
    let target = (config.sample_rate / (1000 / TARGET_MS)).max(1024);

    let Ok(ranges) = device.supported_input_configs() else {
        return cpal::BufferSize::Default;
    };
    for range in ranges {
        if range.channels() != config.channels
            || config.sample_rate < range.min_sample_rate()
            || config.sample_rate > range.max_sample_rate()
        {
            continue;
        }
        if let cpal::SupportedBufferSize::Range { min, max } = range.buffer_size() {
            return cpal::BufferSize::Fixed(target.clamp(*min, *max));
        }
    }

    cpal::BufferSize::Default
}

/// Watch the capture stream and reopen it when it stops delivering audio.
///
/// The returned thread owns the stream slot for the lifetime of the recording
/// and is stopped by [`AudioRecorder::shutdown_capture`].
fn spawn_supervisor(spec: CaptureSpec, stop: Arc<AtomicBool>) -> Option<JoinHandle<()>> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (spec, stop);
        None
    }

    #[cfg(target_os = "linux")]
    {
        Some(std::thread::spawn(move || supervise(spec, stop)))
    }
}

/// Reopen the input stream with the settings of the recording.
#[cfg(target_os = "linux")]
fn reopen_capture(spec: &CaptureSpec) -> Result<()> {
    devices::init_platform();
    let device = open_input_device(Some(&spec.actual_device))
        .or_else(|_| open_input_device(spec.requested_device.as_deref()))
        .or_else(|_| open_input_device(None))?;

    let processor = spec.processor.lock().unwrap().clone();
    let stream = build_stream_for_format(
        &device,
        &spec.config,
        spec.sample_format,
        spec.samples.clone(),
        processor,
        spec.stream_tx.clone(),
        spec.health.clone(),
    )?;
    stream.play()?;
    *spec.slot.lock().unwrap() = Some(stream);

    Ok(())
}

/// Detect a stream that stopped delivering audio and replace it.
///
/// The callback counter is the signal, not the number of stored samples, so
/// silence and VAD filtering are never mistaken for a dead stream.
#[cfg(target_os = "linux")]
fn supervise(spec: CaptureSpec, stop: Arc<AtomicBool>) {
    const CHECK_INTERVAL: Duration = Duration::from_millis(100);
    const STALL_AFTER: Duration = Duration::from_millis(800);

    let mut last_blocks = spec.health.blocks();
    let mut last_progress = Instant::now();
    let mut last_reopen_log = Instant::now() - Duration::from_secs(60);

    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(CHECK_INTERVAL);
        if stop.load(Ordering::Relaxed) {
            break;
        }

        let blocks = spec.health.blocks();
        if blocks != last_blocks {
            last_blocks = blocks;
            last_progress = Instant::now();
            continue;
        }

        if last_progress.elapsed() < STALL_AFTER {
            continue;
        }

        // Dropping the old stream stops its worker thread so it no longer
        // spins on the error callback.
        drop(spec.slot.lock().unwrap().take());

        match reopen_capture(&spec) {
            Ok(()) => {
                crate::warn!("Microphone stopped delivering audio, input stream reopened");
                last_blocks = spec.health.blocks();
                last_progress = Instant::now();
            }
            Err(e) => {
                last_progress = Instant::now();
                if last_reopen_log.elapsed() >= Duration::from_secs(10) {
                    crate::warn!("Could not reopen the microphone: {e}");
                    last_reopen_log = Instant::now();
                }
            }
        }
    }
}

/// Recording data extracted from AudioRecorder after stopping.
/// This struct is Send-safe (unlike AudioRecorder on macOS where cpal::Stream isn't Send).
/// Contains f32 samples at 16kHz mono, ready for progressive transcription.
pub struct RecordingData {
    samples: Vec<f32>,
}

impl RecordingData {
    /// Finalize the recording and return raw f32 samples (16kHz mono).
    ///
    /// The samples are already resampled to 16kHz mono during recording.
    /// Use this with ProgressiveChunker for transcription.
    pub fn finalize_raw(self) -> Vec<f32> {
        self.samples
    }
}
