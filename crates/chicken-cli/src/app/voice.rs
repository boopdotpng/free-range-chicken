//! Voice notes in the composer. Ctrl+R (or `/voice`) starts recording; Ctrl+R or Enter stops
//! and inserts an `[Audio #N 0:12]` chip at the cursor; Esc cancels. While recording, the
//! composer's top rule shows `● REC 0:07` and a level meter, redrawn on a 100 ms tick that is
//! only scheduled while recording. Ctrl+O on a chip plays it back with `afplay` (macOS).
//!
//! Voice chips become `AudioAttachment`s for new messages and steers alike.
use super::App;
use crate::audio::{self, Mic};
use crate::ui::composer::RecordingView;
use anyhow::{Context, Result};
use base64::Engine as _;
use chicken_core::types::{AudioAttachment, HistoryItem};
use chicken_view::Tone;
use chicken_view::draft::AudioChip;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::VecDeque;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Meter refresh while recording.
const TICK: Duration = Duration::from_millis(100);
/// Meter cells: the last this-many ticks of level.
const CELLS: usize = 8;

#[derive(Default)]
pub struct Voice {
    mic: Option<Mic>,
    levels: VecDeque<f32>,
    sampled: Option<Instant>,
    player: Option<Child>,
}

impl Voice {
    pub fn recording(&self) -> bool {
        self.mic.is_some()
    }

    /// The next meter frame, only while recording.
    pub fn deadline(&self, now: Instant) -> Option<Instant> {
        self.mic
            .as_ref()
            .map(|_| self.sampled.map_or(now, |t| (t + TICK).max(now)))
    }

    /// Sample the level for the meter, at most once per tick however often the loop wakes.
    fn sample(&mut self, now: Instant) {
        let Some(mic) = &self.mic else { return };
        if self
            .sampled
            .is_some_and(|t| now < t + TICK - Duration::from_millis(10))
        {
            return;
        }
        self.sampled = Some(now);
        if self.levels.len() == CELLS {
            self.levels.pop_front();
        }
        self.levels.push_back(mic.level());
    }

    /// What the composer's top rule shows.
    pub fn view(&self) -> Option<RecordingView> {
        let mic = self.mic.as_ref()?;
        let pad = CELLS.saturating_sub(self.levels.len());
        let meter = std::iter::repeat_n(' ', pad)
            .chain(self.levels.iter().map(|&l| audio::level_glyph(l)))
            .collect();
        Some(RecordingView {
            elapsed_ms: mic.elapsed().as_millis() as u64,
            meter,
            capped: mic.capped(),
        })
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        if let Some(mut p) = self.player.take() {
            let _ = p.kill();
            let _ = p.wait();
        }
    }
}

impl App {
    pub(super) fn toggle_recording(&mut self) {
        if self.voice.recording() {
            self.stop_recording();
            return;
        }
        if self.pane().agent.is_some() {
            self.show_toast("Voice notes can only be recorded in main chat");
            return;
        }
        match Mic::start() {
            Ok(mic) => {
                self.voice.mic = Some(mic);
                self.voice.levels.clear();
                self.voice.sampled = None;
            }
            Err(e) => self.note(format!("↳ Voice: {e:#}"), Tone::Muted),
        }
        self.dirty = true;
    }

    /// Stop and insert the chip at the main composer's cursor.
    fn stop_recording(&mut self) {
        let Some(mic) = self.voice.mic.take() else {
            return;
        };
        self.dirty = true;
        let dir = self.attachments.clone();
        match mic.stop(&dir) {
            Ok(att) => {
                let composer = &mut self.stack[0].composer.model;
                let i = composer.add_audio(att.path, att.duration_ms, att.bytes);
                composer.draft.insert_chip(i);
                self.warn_modality("audio");
            }
            Err(e) => self.note(format!("↳ Voice: {e:#}"), Tone::Muted),
        }
    }

    /// Keys that control an active recording; everything else (typing) passes through.
    pub(super) fn recording_key(&mut self, key: &KeyEvent) -> bool {
        if !self.voice.recording()
            || self.overlay.is_some()
            || !self.questions.is_empty()
            || self.dock.focused
        {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.voice.mic = None; // Dropping the stream discards the take.
                self.note("↳ Recording discarded", Tone::Muted);
            }
            KeyCode::Enter if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                self.stop_recording()
            }
            KeyCode::Char('r') if ctrl => self.stop_recording(),
            _ => return false,
        }
        self.dirty = true;
        true
    }

    /// Called from `App::timer`: refresh the meter; attach automatically at the length cap.
    pub(super) fn voice_tick(&mut self, now: Instant) {
        self.voice.sample(now);
        if self.voice.mic.as_ref().is_some_and(Mic::capped) {
            self.stop_recording();
        }
        if let Some(p) = &mut self.voice.player
            && !matches!(p.try_wait(), Ok(None))
        {
            self.voice.player = None;
        }
    }

    /// Ctrl+O on an audio chip: play it, or stop the clip already playing.
    pub(super) fn play_audio(&mut self, path: &Path) {
        if let Some(mut p) = self.voice.player.take() {
            let still_playing = matches!(p.try_wait(), Ok(None));
            if still_playing {
                let _ = p.kill();
                let _ = p.wait();
                return;
            }
        }
        let players: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
            &[("afplay", &[])]
        } else {
            &[
                ("pw-play", &[]),
                ("aplay", &["-q"]),
                ("ffplay", &["-nodisp", "-autoexit", "-loglevel", "quiet"]),
            ]
        };
        for (bin, args) in players {
            if let Ok(child) = Command::new(bin)
                .args(*args)
                .arg(path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                self.voice.player = Some(child);
                return;
            }
        }
        self.note(format!("↳ Saved at {}", path.display()), Tone::Muted);
    }
}

/// Read a chip's WAV for the request. The path stays set, so the session log reuses the file.
pub fn encode_audio(chip: &AudioChip) -> Result<AudioAttachment> {
    let wav =
        std::fs::read(&chip.path).with_context(|| format!("reading {}", chip.path.display()))?;
    Ok(AudioAttachment {
        format: "wav".into(),
        data_base64: base64::engine::general_purpose::STANDARD.encode(&wav),
        duration_ms: chip.duration_ms,
        path: Some(chip.path.clone()),
    })
}

/// Voice notes in a resumed thread, so new chips continue the numbering.
pub fn restored_audio(history: &[HistoryItem]) -> usize {
    history
        .iter()
        .map(|item| match item {
            HistoryItem::User { audio, .. } => audio.len(),
            _ => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_pads_then_scrolls() {
        let mut v = Voice::default();
        v.mic = Some(Mic::Fake(audio::FakeRecording::new(Instant::now())));
        let t0 = Instant::now();
        v.sample(t0);
        v.sample(t0 + Duration::from_millis(20)); // Too soon: ignored.
        let view = v.view().unwrap();
        assert_eq!(view.meter.chars().count(), CELLS);
        assert_eq!(view.meter.chars().filter(|c| *c == ' ').count(), CELLS - 1);
        for i in 1..20 {
            v.sample(t0 + TICK * i);
        }
        assert_eq!(v.levels.len(), CELLS);
        assert!(!v.view().unwrap().meter.contains(' '));
        assert!(v.deadline(t0).is_some());
        assert!(Voice::default().deadline(t0).is_none());
    }

    #[test]
    fn encodes_chip_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        std::fs::write(&path, b"RIFFxxxx").unwrap();
        let att = encode_audio(&AudioChip {
            n: 1,
            path: path.clone(),
            duration_ms: 1500,
            bytes: 8,
        })
        .unwrap();
        assert_eq!(att.data_base64, "UklGRnh4eHg=");
        assert_eq!(att.path, Some(path));
        assert_eq!(att.duration_label(), "0:01");
    }
}
