//! The native arm (Android, desktop Linux / Windows / macOS): idealyst's `microphone` SDK captures (AudioRecord on Android,
//! cpal elsewhere) and its `audio-engine` plays (AAudio on Android, cpal elsewhere).
//!
//! Both SDKs run their callbacks on the platform's audio thread, while everything above this crate (the pipeline stages, the
//! encoder, the call) lives on the app's main thread and is not `Send`. So a captured block crosses on an unbounded channel and
//! a task on the app's executor hands it to the pipeline and `on_block`: the same order and arguments the web arm gives, one
//! hop later. Output goes the other way through a `media_stream::AudioStream`, which is `Send` on the writer side and which the
//! engine plays with its own cushion.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use futures::channel::mpsc;
use futures::StreamExt;
use media_stream::{AudioStream, AudioWriter};

use crate::{Block, CaptureConfig, Error, Opened, OutputConfig, Pipeline, PREFERRED_RATE};

/// The block a native capture is opened with: 10 ms at 48 kHz. The device may deliver other sizes; `on_block` gets what came.
const BLOCK_FRAMES: u32 = 480;

thread_local! {
    /// The chosen microphone (a `microphone` device id) and speaker. `None` is the system default. The speaker choice is kept
    /// for when the engine can route to a device; today it plays on the default output.
    static PREFERRED_INPUT: RefCell<Option<String>> = const { RefCell::new(None) };
    static PREFERRED_OUTPUT: RefCell<Option<String>> = const { RefCell::new(None) };
    /// One engine for the process, started at the first output.
    static ENGINE: RefCell<Option<Rc<audio_engine::AudioEngine>>> = const { RefCell::new(None) };
}

/// The web's: nothing holds sound back here.
pub fn wake() {}

pub fn blocked() -> bool {
    false
}

pub fn asking() -> bool {
    false
}

pub fn set_preferred_input(id: Option<String>) {
    PREFERRED_INPUT.with(|p| *p.borrow_mut() = id.filter(|s| !s.is_empty()));
}

pub fn set_preferred_output(id: Option<String>) {
    PREFERRED_OUTPUT.with(|p| *p.borrow_mut() = id.filter(|s| !s.is_empty()));
}

/// The microphones the platform lists (speakers are not listed natively yet: the engine plays on the default output).
pub async fn list_devices() -> Vec<crate::Device> {
    match microphone::Microphone::new().devices().await {
        Ok(devices) => devices.into_iter().map(|d| crate::Device { id: d.id, label: d.label, input: true }).collect(),
        Err(_) => Vec::new(),
    }
}

fn mic_error(e: microphone::MicError) -> Error {
    match e {
        microphone::MicError::PermissionDenied => Error::PermissionDenied,
        microphone::MicError::NoInputDevice => Error::NoDevice,
        other => Error::Backend(other.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

/// A live microphone. Dropping it stops capture and releases the device.
pub struct Capture {
    _subscription: media_stream::AudioSubscription,
    _stream: AudioStream,
    /// Tells the main-thread task to stop handing blocks on.
    alive: Rc<Cell<bool>>,
    opened: Opened,
}

impl Capture {
    /// Open the microphone and start delivering blocks to `pipeline` and then `on_block`, on the app's main thread.
    pub async fn open(
        config: CaptureConfig,
        pipeline: Pipeline,
        on_block: impl FnMut(&[f32], u32, u16, u64) + 'static,
    ) -> Result<Capture, Error> {
        let mic = microphone::Microphone::new();
        mic.request_permission().await.map_err(mic_error)?;
        let rate = config.sample_rate.unwrap_or(PREFERRED_RATE);
        let channels = config.channels.max(1);
        let device = PREFERRED_INPUT.with(|p| p.borrow().clone());
        let wanted = microphone::AudioStreamConfig {
            sample_rate: Some(rate),
            channels: Some(channels),
            noise_suppression: Some(config.noise_suppression),
            echo_cancellation: Some(config.echo_cancellation),
            auto_gain_control: Some(config.auto_gain_control),
            device,
            ..Default::default()
        };
        let stream = match mic.open_stream(wanted.clone()).await {
            Ok(stream) => stream,
            // A stored device that went away (Android renumbers reconnected inputs): fall back to the default.
            Err(microphone::MicError::NoInputDevice) if wanted.device.is_some() => {
                mic.open_stream(microphone::AudioStreamConfig { device: None, ..wanted }).await.map_err(mic_error)?
            }
            Err(e) => return Err(mic_error(e)),
        };
        Ok(Self::from_stream(stream, rate, channels, pipeline, on_block))
    }

    /// Deliver the blocks of an already open `AudioStream` (a screen recorder's sound, say) the same way.
    pub fn from_stream(
        stream: AudioStream,
        rate: u32,
        channels: u16,
        mut pipeline: Pipeline,
        mut on_block: impl FnMut(&[f32], u32, u16, u64) + 'static,
    ) -> Capture {
        let (tx, mut rx) = mpsc::unbounded::<(Vec<f32>, u32, u16)>();
        let subscription = stream.subscribe(move |frame: &media_stream::AudioFrame| {
            // The audio thread: copy out and go. A closed channel means the capture was dropped.
            let _ = tx.unbounded_send((frame.samples.to_vec(), frame.sample_rate, frame.channels));
        });
        let alive = Rc::new(Cell::new(true));
        let running = alive.clone();
        runtime_core::driver::spawn_detached(async move {
            let mut frames_elapsed: u64 = 0;
            while let Some((mut samples, rate, channels)) = rx.next().await {
                if !running.get() {
                    break;
                }
                let elapsed = frames_elapsed;
                frames_elapsed += (samples.len() / channels.max(1) as usize) as u64;
                {
                    let mut block = Block { samples: &mut samples, sample_rate: rate, channels, frames_elapsed: elapsed };
                    pipeline.process(&mut block);
                }
                on_block(&samples, rate, channels, elapsed);
            }
        });
        Capture {
            _subscription: subscription,
            _stream: stream,
            alive,
            opened: Opened { sample_rate: rate, channels, block_frames: BLOCK_FRAMES, off_main_thread: true },
        }
    }

    pub fn opened(&self) -> Opened {
        self.opened
    }

    /// Not reported by the native SDKs; the block in flight is the floor.
    pub fn input_latency_ms(&self) -> f64 {
        self.opened.block_ms() as f64
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.alive.set(false);
    }
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

async fn engine() -> Result<Rc<audio_engine::AudioEngine>, Error> {
    if let Some(engine) = ENGINE.with(|e| e.borrow().clone()) {
        return Ok(engine);
    }
    let engine = Rc::new(audio_engine::AudioEngine::start().await.map_err(|e| Error::Backend(e.to_string()))?);
    ENGINE.with(|e| *e.borrow_mut() = Some(engine.clone()));
    Ok(engine)
}

/// A live speaker: an `AudioStream` the engine plays. Dropping it stops the sound.
pub struct Output {
    writer: AudioWriter,
    _stream: AudioStream,
    voice: audio_engine::Voice,
    /// Resampler state, for a sender whose rate is not the device's.
    tail: RefCell<Vec<f32>>,
    position: Cell<f64>,
    converted: RefCell<Vec<f32>>,
    /// For the queue estimate: frames written, and when the first was.
    written: Cell<u64>,
    started: Cell<Option<Instant>>,
    cushion: u32,
    opened: Opened,
}

impl Output {
    /// Open the default output device.
    pub async fn open(config: OutputConfig) -> Result<Output, Error> {
        let engine = engine().await?;
        let rate = config.sample_rate.unwrap_or(PREFERRED_RATE);
        let channels = config.channels.max(1);
        let cushion = config.cushion_frames.unwrap_or(BLOCK_FRAMES).max(BLOCK_FRAMES);
        let (stream, writer) = AudioStream::new();
        let voice = engine.play_stream(&stream, audio_engine::VoiceParams::new());
        Ok(Output {
            writer,
            _stream: stream,
            voice,
            tail: RefCell::new(Vec::new()),
            position: Cell::new(0.0),
            converted: RefCell::new(Vec::new()),
            written: Cell::new(0),
            started: Cell::new(None),
            cushion,
            opened: Opened { sample_rate: rate, channels, block_frames: BLOCK_FRAMES, off_main_thread: true },
        })
    }

    pub fn opened(&self) -> Opened {
        self.opened
    }

    pub fn cushion_frames(&self) -> u32 {
        self.cushion
    }

    /// Queue interleaved PCM that is already at this output's rate.
    pub fn write(&self, pcm: &[f32]) {
        if pcm.is_empty() {
            return;
        }
        if self.started.get().is_none() {
            self.started.set(Some(Instant::now()));
        }
        self.written.set(self.written.get() + (pcm.len() / self.opened.channels.max(1) as usize) as u64);
        self.writer.write_pcm_f32(self.opened.sample_rate, self.opened.channels, pcm);
    }

    /// Queue interleaved PCM at `rate`, resampling to this output's rate first.
    pub fn write_at(&self, pcm: &[f32], rate: u32) {
        if rate == self.opened.sample_rate {
            self.write(pcm);
            return;
        }
        let mut converted = self.converted.borrow_mut();
        converted.clear();
        let mut tail = self.tail.borrow_mut();
        let mut position = self.position.get();
        crate::resample::linear(pcm, self.opened.channels, rate, self.opened.sample_rate, &mut tail, &mut position, &mut converted);
        self.position.set(position);
        self.write(&converted);
    }

    /// An estimate: what was written less what the clock says has played since the first write. The engine does not report
    /// its queue, and the figure is only read for statistics and the lip-sync listening position.
    pub fn queued_frames(&self) -> u32 {
        let Some(started) = self.started.get() else { return 0 };
        let played = (started.elapsed().as_secs_f64() * self.opened.sample_rate as f64) as u64;
        self.written.get().saturating_sub(played).min(u32::MAX as u64) as u32
    }

    /// Not reported by the engine.
    pub fn underruns(&self) -> u32 {
        0
    }

    /// Not reported by the engine.
    pub fn device_latency_ms(&self) -> f64 {
        0.0
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.voice.stop(0.0);
    }
}
