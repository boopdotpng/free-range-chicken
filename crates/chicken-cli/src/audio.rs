//! Voice-note recorder: default microphone -> mono 24 kHz 16-bit PCM WAV -> `AudioAttachment`.
//!
//! Capture runs on cpal's callback thread. The callback downmixes and resamples each buffer as it
//! arrives (the resampler keeps its state across buffers) and hands finished `i16` chunks to an
//! unbounded `std::sync::mpsc` channel, whose `send` never blocks. The live level is an atomic.
//! Nothing here blocks the UI thread except `stop`, which drains the channel and writes the file.
//!
//! Only `Recording::start` touches a device; everything else is pure and unit-tested.
//! `Mic` is what the app holds: the real recorder, or with `CHICKEN_FAKE_MIC` set a synthetic
//! one (a warbling tone; `CHICKEN_FAKE_MIC=deny` fails like a denied permission) so the
//! recording UI can be exercised without a microphone.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use chicken_core::types::AudioAttachment;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, Sample, SampleFormat, SizedSample};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Output sample rate sent to the model.
pub const SAMPLE_RATE: u32 = 24_000;
/// Longest voice note; capture silently stops adding samples past this.
pub const MAX_DURATION: Duration = Duration::from_secs(10 * 60);
const MAX_SAMPLES: u64 = SAMPLE_RATE as u64 * MAX_DURATION.as_secs();

const PERMISSION_HINT: &str = "allow microphone access for your terminal app in System Settings > \
     Privacy & Security > Microphone, then restart the terminal";

struct Shared {
    /// f32 bits of the RMS of the most recent buffer, 0..1.
    level: AtomicU32,
    /// Output samples accepted so far (capped at `MAX_SAMPLES`).
    samples: AtomicU64,
    capped: AtomicBool,
    /// First stream error reported by the backend (error callback, not the audio callback).
    error: Mutex<Option<String>>,
}

pub struct Recording {
    stream: cpal::Stream,
    shared: Arc<Shared>,
    rx: Receiver<Vec<i16>>,
    started: Instant,
}

impl Recording {
    /// Start capturing from the default input device. Device-dependent; not exercised by tests.
    pub fn start() -> Result<Recording> {
        let host = cpal::default_host();
        let device = host.default_input_device().ok_or_else(|| {
            anyhow!("no microphone found (no default input device); connect one or pick it in the OS sound settings")
        })?;
        let supported = device
            .default_input_config()
            .map_err(|e| describe(e, "could not read the microphone's input format"))?;
        let format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        let channels = config.channels as usize;
        let rate = config.sample_rate;

        let shared = Arc::new(Shared {
            level: AtomicU32::new(0),
            samples: AtomicU64::new(0),
            capped: AtomicBool::new(false),
            error: Mutex::new(None),
        });
        let (tx, rx) = mpsc::channel();
        let sink = Sink {
            shared: shared.clone(),
            tx,
            channels,
            resampler: Resampler::new(rate, SAMPLE_RATE),
            mono: Vec::new(),
        };
        let stream = match format {
            SampleFormat::I8 => build::<i8>(&device, config, sink, &shared),
            SampleFormat::I16 => build::<i16>(&device, config, sink, &shared),
            SampleFormat::I32 => build::<i32>(&device, config, sink, &shared),
            SampleFormat::U8 => build::<u8>(&device, config, sink, &shared),
            SampleFormat::U16 => build::<u16>(&device, config, sink, &shared),
            SampleFormat::F32 => build::<f32>(&device, config, sink, &shared),
            SampleFormat::F64 => build::<f64>(&device, config, sink, &shared),
            other => bail!("unsupported microphone sample format {other}"),
        }?;
        stream
            .play()
            .map_err(|e| describe(e, "could not start recording"))?;
        Ok(Recording {
            stream,
            shared,
            rx,
            started: Instant::now(),
        })
    }

    /// Recent RMS level, 0..1, for a live meter.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.shared.level.load(Ordering::Relaxed))
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed().min(MAX_DURATION)
    }

    /// True once the recording hit `MAX_DURATION`; later audio is dropped.
    pub fn capped(&self) -> bool {
        self.shared.capped.load(Ordering::Relaxed)
    }

    /// Stop capturing, write `audio-<timestamp>.wav` into `save_dir`, and return the attachment
    /// (with both the file path and the base64 bytes filled in).
    pub fn stop(self, save_dir: &Path) -> Result<AudioAttachment> {
        let Recording {
            stream, shared, rx, ..
        } = self;
        let _ = stream.pause();
        drop(stream); // Drops the callback, and with it the sender: the drain below terminates.
        let samples: Vec<i16> = rx.iter().flatten().collect();
        let error = shared.error.lock().unwrap().take();
        finish(&samples, error, save_dir)
    }
}

/// Validate captured samples, write `audio-<timestamp>.wav` into `save_dir`, and build the
/// attachment. Shared by the real and the fake recorder.
fn finish(samples: &[i16], error: Option<String>, save_dir: &Path) -> Result<AudioAttachment> {
    if samples.is_empty() {
        bail!(
            "recording captured no audio{}",
            error.map(|e| format!(": {e}")).unwrap_or_default()
        );
    }
    if samples.len() as u64 >= SAMPLE_RATE as u64 / 2 && samples.iter().all(|&s| s == 0) {
        // macOS hands a denied app a stream of exact zeros instead of an error.
        bail!("the microphone delivered pure silence; {PERMISSION_HINT}");
    }
    let wav = encode_wav(samples, SAMPLE_RATE);
    std::fs::create_dir_all(save_dir)?;
    let path = save_dir.join(format!(
        "audio-{}.wav",
        chrono::Local::now().format("%Y%m%d-%H%M%S%.3f")
    ));
    std::fs::write(&path, &wav).with_context(|| format!("writing {}", path.display()))?;
    Ok(AudioAttachment {
        format: "wav".into(),
        data_base64: base64::engine::general_purpose::STANDARD.encode(&wav),
        duration_ms: samples.len() as u64 * 1000 / SAMPLE_RATE as u64,
        path: Some(path),
    })
}

/// What the app records with: the microphone, or the synthetic stand-in.
pub enum Mic {
    Real(Recording),
    Fake(FakeRecording),
}

impl Mic {
    /// Start recording. Never panics; a missing device or denied permission is an `Err` with
    /// a short, user-facing message.
    pub fn start() -> Result<Mic> {
        match std::env::var("CHICKEN_FAKE_MIC").ok().as_deref() {
            None | Some("") => Recording::start().map(Mic::Real),
            Some("deny") => Err(anyhow!(
                "could not open the microphone: microphone permission denied; {PERMISSION_HINT}"
            )),
            Some(_) => Ok(Mic::Fake(FakeRecording::new(Instant::now()))),
        }
    }

    pub fn level(&self) -> f32 {
        match self {
            Mic::Real(r) => r.level(),
            Mic::Fake(f) => f.level_at(Instant::now()),
        }
    }

    pub fn elapsed(&self) -> Duration {
        match self {
            Mic::Real(r) => r.elapsed(),
            Mic::Fake(f) => f.started.elapsed().min(MAX_DURATION),
        }
    }

    pub fn capped(&self) -> bool {
        self.elapsed() >= MAX_DURATION
            || match self {
                Mic::Real(r) => r.capped(),
                Mic::Fake(_) => false,
            }
    }

    pub fn stop(self, save_dir: &Path) -> Result<AudioAttachment> {
        match self {
            Mic::Real(r) => r.stop(save_dir),
            Mic::Fake(f) => f.stop_at(Instant::now(), save_dir),
        }
    }
}

/// A device-free recorder: the level follows a syllable-like envelope, and `stop` renders that
/// much of a 220 Hz tone shaped by the same envelope.
pub struct FakeRecording {
    started: Instant,
}

impl FakeRecording {
    pub fn new(started: Instant) -> Self {
        Self { started }
    }

    fn envelope(t: f32) -> f32 {
        // Bursts of ~4 "syllables" a second with a slower phrase swell; never quite silent.
        let syllable = (t * 4.0 * std::f32::consts::PI).sin().abs();
        let phrase = 0.55 + 0.45 * (t * 0.9).sin();
        0.02 + 0.3 * syllable * phrase
    }

    fn level_at(&self, now: Instant) -> f32 {
        Self::envelope(now.duration_since(self.started).as_secs_f32())
    }

    fn stop_at(self, now: Instant, save_dir: &Path) -> Result<AudioAttachment> {
        let secs = now.duration_since(self.started).min(MAX_DURATION).as_secs_f32();
        let n = (secs * SAMPLE_RATE as f32) as usize;
        let samples: Vec<i16> = (0..n)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                let tone = (t * 220.0 * std::f32::consts::TAU).sin();
                to_i16(tone * Self::envelope(t) * std::f32::consts::SQRT_2)
            })
            .collect();
        finish(&samples, None, save_dir)
    }
}

/// One meter cell for an RMS level: `▁` near silence up to `█` for loud speech, on a dB scale
/// (-54 dBFS .. -6 dBFS) so quiet voices still move it.
pub fn level_glyph(rms: f32) -> char {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if rms <= 0.0 {
        return BARS[0];
    }
    let db = 20.0 * rms.log10();
    let k = ((db + 54.0) / 48.0).clamp(0.0, 1.0);
    BARS[(k * 7.0).round() as usize]
}

fn describe(e: cpal::Error, what: &str) -> anyhow::Error {
    match e.kind() {
        ErrorKind::PermissionDenied => {
            anyhow!("{what}: microphone permission denied; {PERMISSION_HINT}")
        }
        ErrorKind::DeviceNotAvailable => anyhow!("{what}: the microphone is not available ({e})"),
        ErrorKind::DeviceBusy => anyhow!("{what}: the microphone is busy in another app ({e})"),
        _ => anyhow!("{what}: {e}"),
    }
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mut sink: Sink,
    shared: &Arc<Shared>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let errors = shared.clone();
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| sink.push(data),
            move |e: cpal::Error| {
                if matches!(
                    e.kind(),
                    ErrorKind::Xrun | ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied
                ) {
                    return;
                }
                let mut slot = errors.error.lock().unwrap();
                if slot.is_none() {
                    *slot = Some(describe(e, "recording failed").to_string());
                }
            },
            None,
        )
        .map_err(|e| describe(e, "could not open the microphone"))
}

/// Lives inside the audio callback.
struct Sink {
    shared: Arc<Shared>,
    tx: Sender<Vec<i16>>,
    channels: usize,
    resampler: Resampler,
    mono: Vec<f32>,
}

impl Sink {
    fn push<T>(&mut self, data: &[T])
    where
        T: Sample,
        f32: FromSample<T>,
    {
        if self.shared.capped.load(Ordering::Relaxed) {
            self.shared.level.store(0f32.to_bits(), Ordering::Relaxed);
            return;
        }
        self.mono.clear();
        downmix_into(data, self.channels, &mut self.mono);
        self.shared
            .level
            .store(rms(&self.mono).to_bits(), Ordering::Relaxed);
        let mut out = Vec::with_capacity(self.mono.len() * SAMPLE_RATE as usize / 8000 + 2);
        self.resampler.process(&self.mono, &mut out);
        let have = self.shared.samples.load(Ordering::Relaxed);
        let room = MAX_SAMPLES.saturating_sub(have) as usize;
        if out.len() >= room {
            out.truncate(room);
            self.shared.capped.store(true, Ordering::Relaxed);
        }
        self.shared
            .samples
            .fetch_add(out.len() as u64, Ordering::Relaxed);
        if !out.is_empty() {
            let pcm = out.iter().map(|&s| to_i16(s)).collect();
            let _ = self.tx.send(pcm);
        }
    }
}

/// Average interleaved frames down to one channel, as f32 in -1..1.
fn downmix_into<T>(data: &[T], channels: usize, out: &mut Vec<f32>)
where
    T: Sample,
    f32: FromSample<T>,
{
    let channels = channels.max(1);
    out.extend(
        data.chunks_exact(channels)
            .map(|frame| frame.iter().map(|&s| f32::from_sample(s)).sum::<f32>() / channels as f32),
    );
}

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mean_sq = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
    mean_sq.sqrt().min(1.0)
}

fn to_i16(s: f32) -> i16 {
    (s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16
}

/// Streaming mono resampler. Downsampling averages the input over each output sample's span
/// (a box filter, enough anti-aliasing for speech); upsampling interpolates linearly. State
/// carries across `process` calls so buffer boundaries are seamless.
struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// Downsampling: position within the current output span, and its running sum/count.
    acc: f64,
    sum: f64,
    count: u32,
    /// Upsampling: fractional read position relative to `prev`, and the previous input sample.
    pos: f64,
    prev: Option<f32>,
}

impl Resampler {
    fn new(from_hz: u32, to_hz: u32) -> Self {
        Self {
            step: from_hz as f64 / to_hz as f64,
            acc: 0.0,
            sum: 0.0,
            count: 0,
            pos: 0.0,
            prev: None,
        }
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if (self.step - 1.0).abs() < 1e-9 {
            out.extend_from_slice(input);
        } else if self.step > 1.0 {
            for &s in input {
                self.sum += s as f64;
                self.count += 1;
                self.acc += 1.0;
                if self.acc >= self.step {
                    out.push((self.sum / self.count as f64) as f32);
                    self.acc -= self.step;
                    self.sum = 0.0;
                    self.count = 0;
                }
            }
        } else {
            for &s in input {
                let Some(prev) = self.prev else {
                    self.prev = Some(s);
                    out.push(s);
                    self.pos = self.step;
                    continue;
                };
                // Emit every output point that falls in (prev, s].
                while self.pos <= 1.0 {
                    out.push(prev + (s - prev) * self.pos as f32);
                    self.pos += self.step;
                }
                self.pos -= 1.0;
                self.prev = Some(s);
            }
        }
    }
}

/// A canonical 44-byte-header PCM WAV: mono, 16-bit, little-endian.
fn encode_wav(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resample_all(from: u32, to: u32, input: &[f32], chunk: usize) -> Vec<f32> {
        let mut r = Resampler::new(from, to);
        let mut out = Vec::new();
        for c in input.chunks(chunk) {
            r.process(c, &mut out);
        }
        out
    }

    #[test]
    fn downmix_averages_channels() {
        let mut out = Vec::new();
        downmix_into(&[1.0f32, 0.0, -0.5, -0.5], 2, &mut out);
        assert_eq!(out, vec![0.5, -0.5]);
        out.clear();
        downmix_into(&[i16::MAX, i16::MAX, 0, 0], 2, &mut out);
        assert!((out[0] - 1.0).abs() < 1e-3 && out[1] == 0.0);
    }

    #[test]
    fn resample_lengths_match_rates() {
        let one_sec = |hz: u32| vec![0.25f32; hz as usize];
        for (from, chunk) in [(48_000, 512), (44_100, 441), (16_000, 160), (24_000, 100)] {
            let out = resample_all(from, SAMPLE_RATE, &one_sec(from), chunk);
            assert!(
                (out.len() as i64 - SAMPLE_RATE as i64).abs() <= 2,
                "{from} Hz -> {} samples",
                out.len()
            );
            assert!(
                out.iter().all(|s| (s - 0.25).abs() < 1e-6),
                "{from} Hz changed a DC level"
            );
        }
    }

    #[test]
    fn resample_is_chunking_invariant() {
        let input: Vec<f32> = (0..4800).map(|i| ((i as f32) * 0.01).sin()).collect();
        for from in [48_000, 16_000, 44_100] {
            let whole = resample_all(from, SAMPLE_RATE, &input, input.len());
            let pieces = resample_all(from, SAMPLE_RATE, &input, 37);
            assert_eq!(whole.len(), pieces.len());
            assert!(whole.iter().zip(&pieces).all(|(a, b)| (a - b).abs() < 1e-5));
        }
    }

    #[test]
    fn upsample_interpolates() {
        let out = resample_all(12_000, 24_000, &[0.0, 1.0, 0.0], 1);
        assert_eq!(out, vec![0.0, 0.5, 1.0, 0.5, 0.0]);
    }

    #[test]
    fn wav_header_is_canonical() {
        let wav = encode_wav(&[0, 1, -1, i16::MAX], SAMPLE_RATE);
        assert_eq!(wav.len(), 44 + 8);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36 + 8);
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(u16::from_le_bytes([wav[20], wav[21]]), 1); // PCM
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 1); // mono
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 24_000);
        assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 48_000);
        assert_eq!(u16::from_le_bytes([wav[34], wav[35]]), 16);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 8);
        assert_eq!(&wav[44..46], &[0, 0]);
        assert_eq!(&wav[48..50], &(-1i16).to_le_bytes());
    }

    #[test]
    fn samples_clamp_and_level() {
        assert_eq!(to_i16(2.0), i16::MAX);
        assert_eq!(to_i16(-2.0), -i16::MAX);
        assert!((rms(&[0.5, -0.5]) - 0.5).abs() < 1e-6);
        assert_eq!(rms(&[]), 0.0);
    }

    #[test]
    fn finish_rejects_empty_and_silent_and_writes_wav() {
        let dir = tempfile::tempdir().unwrap();
        let err = finish(&[], Some("boom".into()), dir.path()).unwrap_err();
        assert!(err.to_string().contains("no audio: boom"));
        let silent = vec![0i16; SAMPLE_RATE as usize];
        assert!(finish(&silent, None, dir.path()).unwrap_err().to_string().contains("silence"));
        let att = finish(&[1, -1, 2, -2], None, dir.path()).unwrap();
        let path = att.path.unwrap();
        assert_eq!(std::fs::read(&path).unwrap().len(), 44 + 8);
        assert!(path.starts_with(dir.path()));
        assert_eq!(att.format, "wav");
    }

    #[test]
    fn fake_recorder_renders_its_duration() {
        let dir = tempfile::tempdir().unwrap();
        let t0 = Instant::now();
        let fake = FakeRecording::new(t0);
        let level = fake.level_at(t0 + Duration::from_millis(125));
        assert!(level > 0.1 && level <= 1.0, "{level}");
        let att = fake
            .stop_at(t0 + Duration::from_millis(2_500), dir.path())
            .unwrap();
        assert_eq!(att.duration_ms, 2_500);
        assert_eq!(att.duration_label(), "0:02");
        let wav = std::fs::read(att.path.unwrap()).unwrap();
        assert_eq!(wav.len(), 44 + 2 * 60_000);
    }

    #[test]
    fn meter_glyphs_span_the_range() {
        assert_eq!(level_glyph(0.0), '▁');
        assert_eq!(level_glyph(0.001), '▁');
        assert_eq!(level_glyph(0.5), '█');
        assert_eq!(level_glyph(1.0), '█');
        let mid = level_glyph(0.03);
        assert!(mid != '▁' && mid != '█', "{mid}");
    }

    #[test]
    fn sink_caps_and_reports_level() {
        let shared = Arc::new(Shared {
            level: AtomicU32::new(0),
            samples: AtomicU64::new(MAX_SAMPLES - 10),
            capped: AtomicBool::new(false),
            error: Mutex::new(None),
        });
        let (tx, rx) = mpsc::channel();
        let mut sink = Sink {
            shared: shared.clone(),
            tx,
            channels: 1,
            resampler: Resampler::new(SAMPLE_RATE, SAMPLE_RATE),
            mono: Vec::new(),
        };
        sink.push(&[0.5f32; 100]);
        assert!((f32::from_bits(shared.level.load(Ordering::Relaxed)) - 0.5).abs() < 1e-6);
        assert!(shared.capped.load(Ordering::Relaxed));
        sink.push(&[0.5f32; 100]);
        drop(sink);
        assert_eq!(rx.iter().flatten().count(), 10);
    }
}
