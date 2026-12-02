//! Synthesizer abstraction layer.
//!
//! This module provides a unified interface ([`TrackSynth`]) over heterogeneous
//! audio backends.  Currently two backends are supported:
//!
//! * **SoundFont** – rendered by [`oxisynth`].
//! * **CLAP plugin** – hosted via the [`clack`](https://github.com/prokopyl/clack)
//!   framework through [`ClapPluginWrapper`](crate::clap_host::ClapPluginWrapper).
//!
//! The rest of the engine treats every track as a `TrackSynth` and never needs
//! to know which concrete backend is in use.

use crate::clap_host::{ClapPluginGuiHandle, ClapPluginWrapper};
use crate::midi::MidiEventType;
use oxisynth::{InterpolationMethod, MidiEvent, Synth};

/// A single synthesizer track in the mixer.
///
/// Each variant wraps a concrete audio backend.  Helper methods on this enum
/// provide a backend-agnostic interface for the sequencer and preview system.
pub enum TrackSynth {
    /// An [`oxisynth`]-based SoundFont synthesizer.
    SoundFont(Synth),
    /// A CLAP plugin instance loaded through [`ClapPluginWrapper`].
    ClapPlugin(ClapPluginWrapper),
    /// An SFZ synthesizer instance loaded through [`sfizz-rs`].
    Sfz(sfizz_rs::Sfizz),
}

impl TrackSynth {
    /// Returns a human-readable label for this synth backend.
    pub fn backend_label(&self) -> &'static str {
        match self {
            TrackSynth::SoundFont(_) => "SoundFont",
            TrackSynth::ClapPlugin(_) => "CLAP",
            TrackSynth::Sfz(_) => "SFZ",
        }
    }

    /// Send a MIDI event (NoteOn / NoteOff / ControlChange) to this synth, dispatching to the
    /// correct backend automatically.
    pub fn send_midi_event(&mut self, channel: u8, event: &MidiEventType) {
        match self {
            TrackSynth::SoundFont(s) => match event {
                MidiEventType::NoteOn { pitch, velocity } => {
                    let _ = s.send_event(MidiEvent::NoteOn {
                        channel,
                        key: *pitch,
                        vel: *velocity,
                    });
                }
                MidiEventType::NoteOff { pitch } => {
                    let _ = s.send_event(MidiEvent::NoteOff {
                        channel,
                        key: *pitch,
                    });
                }
                MidiEventType::ControlChange { controller, value } => {
                    let _ = s.send_event(MidiEvent::ControlChange {
                        channel,
                        ctrl: *controller,
                        value: *value,
                    });
                }
            },
            TrackSynth::ClapPlugin(c) => match event {
                MidiEventType::NoteOn { pitch, velocity } => {
                    c.send_note_on(channel, *pitch, *velocity);
                }
                MidiEventType::NoteOff { pitch } => {
                    c.send_note_off(channel, *pitch);
                }
                MidiEventType::ControlChange { controller, value } => {
                    c.send_control_change(channel, *controller, *value);
                }
            },
            TrackSynth::Sfz(s) => match event {
                MidiEventType::NoteOn { pitch, velocity } => {
                    s.send_note_on(0, *pitch, *velocity);
                }
                MidiEventType::NoteOff { pitch } => {
                    // sfizz note off velocity is typically 0
                    s.send_note_off(0, *pitch, 0);
                }
                MidiEventType::ControlChange { controller, value } => {
                    s.send_cc(0, *controller as i32, *value as i32);
                }
            },
        }
    }

    /// Silence all currently-sounding notes on every channel and release sustain pedal.
    ///
    /// For SoundFont this sends `AllNotesOff` and CC 64 = 0 on channels 0–15.
    /// For CLAP plugins this sends individual NoteOff only for notes that are
    /// currently tracked as active, avoiding the overhead of 2048 events.
    pub fn all_notes_off(&mut self) {
        match self {
            TrackSynth::SoundFont(s) => {
                for ch in 0..16 {
                    let _ = s.send_event(MidiEvent::ControlChange {
                        channel: ch,
                        ctrl: 64,
                        value: 0,
                    });
                    let _ = s.send_event(MidiEvent::AllNotesOff { channel: ch });
                }
            }
            TrackSynth::ClapPlugin(c) => {
                for ch in 0..16 {
                    c.send_control_change(ch, 64, 0);
                }
                c.send_all_notes_off();
            }
            TrackSynth::Sfz(s) => {
                s.send_cc(0, 64, 0);
                for note in 0..128 {
                    s.send_note_off(0, note as u8, 0);
                }
            }
        }
    }

    /// Hard-reset voices, controllers, and internal reverb/chorus/plugin tails so
    /// offline rendering starts from complete silence while preserving loaded
    /// bank/preset assignments.
    pub fn reset_for_offline_render(&mut self) {
        const DRAIN_BLOCK: usize = 512;
        const SILENCE_EPSILON: f32 = 1e-6;

        match self {
            TrackSynth::SoundFont(s) => {
                let programs: Vec<(u8, Option<(Option<oxisynth::SoundFontId>, u32, u32)>)> =
                    (0..16).map(|ch| (ch, s.program(ch).ok())).collect();
                let rev_params = s.reverb_params();
                let cho_params = s.chorus_params();

                let _ = s.send_event(MidiEvent::SystemReset);

                // oxisynth_reverb::Reverb::reset() re-creates comb filters with zeroed
                // feedback/damping until set_params() triggers update().
                s.set_reverb_params(&rev_params);
                s.set_chorus_params(&cho_params);

                for (ch, prog_info) in programs {
                    if let Some((sfont_id, bank, prog)) = prog_info {
                        let _ = s.select_bank(ch, bank);
                        let restored = sfont_id
                            .and_then(|sf_id| s.select_program(ch, sf_id, bank, prog as u8).ok());
                        if restored.is_none() {
                            let _ = s.send_event(MidiEvent::ProgramChange {
                                channel: ch,
                                program_id: prog as u8,
                            });
                        }
                    }
                }
            }
            TrackSynth::ClapPlugin(c) => {
                c.reset_audio();
                let mut left = [0.0f32; DRAIN_BLOCK];
                let mut right = [0.0f32; DRAIN_BLOCK];
                for _ in 0..256 {
                    left.fill(0.0);
                    right.fill(0.0);
                    c.render_block(&mut left, &mut right);
                    let peak = left
                        .iter()
                        .chain(right.iter())
                        .fold(0.0f32, |m, &x| m.max(x.abs()));
                    if peak < SILENCE_EPSILON {
                        break;
                    }
                }
            }
            TrackSynth::Sfz(s) => {
                s.send_cc(0, 64, 0);
                s.send_cc(0, 120, 0);
                s.send_cc(0, 123, 0);
                for note in 0..128 {
                    s.send_note_off(0, note as u8, 0);
                }
                let mut left = [0.0f32; DRAIN_BLOCK];
                let mut right = [0.0f32; DRAIN_BLOCK];
                for _ in 0..1024 {
                    left.fill(0.0);
                    right.fill(0.0);
                    s.render_block(&mut [&mut left[..], &mut right[..]], DRAIN_BLOCK as i32);
                    let peak = left
                        .iter()
                        .chain(right.iter())
                        .fold(0.0f32, |m, &x| m.max(x.abs()));
                    if s.get_num_active_voices() == 0 && peak < SILENCE_EPSILON {
                        break;
                    }
                }
            }
        }
    }

    /// Configure target sample rate and quality settings for offline export
    /// (`high_quality = true`: 7th-order sinc interpolation & 512-voice polyphony)
    /// or restore real-time settings (`high_quality = false`).
    pub fn configure_render_quality(
        &mut self,
        gui_handle: Option<&mut ClapPluginGuiHandle>,
        sample_rate: f64,
        high_quality: bool,
    ) {
        let clamped_rate = sample_rate.clamp(8_000.0, 96_000.0);
        match self {
            TrackSynth::SoundFont(s) => {
                let cho_params = s.chorus_params();
                s.set_sample_rate(clamped_rate as f32);
                s.set_chorus_params(&cho_params);
                let interp = if high_quality {
                    InterpolationMethod::SeventhOrder
                } else {
                    InterpolationMethod::FourthOrder
                };
                s.set_interpolation_method(None, interp);
                let _ = s.set_polyphony(if high_quality { 512 } else { 256 });
            }
            TrackSynth::ClapPlugin(c) => {
                if let Some(handle) = gui_handle {
                    if let Err(e) = c.set_sample_rate(handle, clamped_rate as u32) {
                        eprintln!("Failed to switch CLAP plugin sample rate: {e}");
                    }
                }
            }
            TrackSynth::Sfz(s) => {
                s.set_sample_rate(clamped_rate as f32);
                s.set_samples_per_block(512);
            }
        }
    }

    /// Render audio into separate left/right buffers.
    ///
    /// The caller is responsible for clearing the buffers before calling this if
    /// additive mixing is not desired.
    pub fn render(&mut self, left: &mut [f32], right: &mut [f32]) {
        match self {
            TrackSynth::SoundFont(s) => {
                s.write((&mut left[..], &mut right[..]));
            }
            TrackSynth::ClapPlugin(c) => {
                c.render_block(left, right);
            }
            TrackSynth::Sfz(s) => {
                let num_frames = left.len() as i32;
                s.render_block(&mut [left, right], num_frames);
            }
        }
    }

    /// Update the transport tempo (BPM).  Only relevant for CLAP plugins.
    pub fn set_tempo(&mut self, bpm: f64) {
        if let TrackSynth::ClapPlugin(c) = self {
            c.set_tempo(bpm);
        }
    }

    /// Update the transport playing state.  Only relevant for CLAP plugins.
    #[allow(dead_code)]
    pub fn set_playing(&mut self, playing: bool) {
        if let TrackSynth::ClapPlugin(c) = self {
            c.set_playing(playing);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxisynth::{SoundFont, Synth};
    use std::fs::File;
    use std::path::Path;

    #[test]
    fn soundfont_reset_for_offline_render_clears_release_and_reverb_tails_and_preserves_presets() {
        let sf2_path = Path::new("references/GeneralUser-GS/GeneralUser-GS.sf2");
        if !sf2_path.exists() {
            return;
        }

        let mut file = File::open(sf2_path).unwrap();
        let font = SoundFont::load(&mut file).unwrap();
        let mut raw_synth = Synth::default();
        raw_synth.set_gain(1.0);
        raw_synth.set_sample_rate(44100.0);
        let font_id = raw_synth.add_font(font, true);
        // Select Violin (bank 0, preset 40) on channel 0 and keep drums (bank 128) on channel 9.
        raw_synth.select_program(0, font_id, 0, 40).unwrap();

        let mut synth = TrackSynth::SoundFont(raw_synth);

        // Hold sustain pedal + reverb send + loud chord, then release notes into tail.
        synth.send_midi_event(
            0,
            &MidiEventType::ControlChange {
                controller: 64,
                value: 127,
            },
        );
        synth.send_midi_event(
            0,
            &MidiEventType::ControlChange {
                controller: 91,
                value: 127,
            },
        );
        for pitch in [60, 64, 67, 72] {
            synth.send_midi_event(
                0,
                &MidiEventType::NoteOn {
                    pitch,
                    velocity: 127,
                },
            );
        }

        let mut left = vec![0.0f32; 4096];
        let mut right = vec![0.0f32; 4096];
        synth.render(&mut left, &mut right);
        let active_peak = left
            .iter()
            .chain(right.iter())
            .fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(active_peak > 0.01, "expected audible playback before reset");

        // Note how plain `all_notes_off` leaves release/reverb tail audible, whereas
        // `reset_for_offline_render` must produce dead silence from sample 0.
        synth.reset_for_offline_render();

        left.fill(0.0);
        right.fill(0.0);
        synth.render(&mut left, &mut right);
        let post_reset_peak = left
            .iter()
            .chain(right.iter())
            .fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(
            post_reset_peak < 1e-6,
            "expected complete silence after reset_for_offline_render, got peak {post_reset_peak}"
        );

        // Verify channel 0 custom preset (40) and channel 9 drum bank (128) were preserved
        // and still render audio normally.
        if let TrackSynth::SoundFont(s) = &synth {
            assert_eq!(s.program(0).unwrap(), (Some(font_id), 0, 40));
            assert_eq!(s.program(9).unwrap(), (Some(font_id), 128, 0));
        }

        synth.send_midi_event(
            0,
            &MidiEventType::NoteOn {
                pitch: 69,
                velocity: 100,
            },
        );
        synth.send_midi_event(
            9,
            &MidiEventType::NoteOn {
                pitch: 36,
                velocity: 100,
            },
        );
        left.fill(0.0);
        right.fill(0.0);
        synth.render(&mut left, &mut right);
        let resumed_peak = left
            .iter()
            .chain(right.iter())
            .fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(
            resumed_peak > 0.01,
            "expected synth to render normally after reset"
        );
    }

    #[test]
    fn sfz_reset_for_offline_render_clears_sounding_tails() {
        let sfz_path = Path::new("references/test.sfz");
        if !sfz_path.exists() {
            return;
        }
        let Ok(mut sfizz) = sfizz_rs::Sfizz::new() else {
            return;
        };
        sfizz.set_sample_rate(44100.0);
        sfizz.set_samples_per_block(512);
        if !sfizz.load_file(sfz_path) {
            return;
        }

        let mut synth = TrackSynth::Sfz(sfizz);
        synth.send_midi_event(
            0,
            &MidiEventType::ControlChange {
                controller: 64,
                value: 127,
            },
        );
        synth.send_midi_event(
            0,
            &MidiEventType::NoteOn {
                pitch: 60,
                velocity: 120,
            },
        );

        let mut left = vec![0.0f32; 512];
        let mut right = vec![0.0f32; 512];
        synth.render(&mut left, &mut right);

        synth.reset_for_offline_render();

        left.fill(0.0);
        right.fill(0.0);
        synth.render(&mut left, &mut right);
        let post_reset_peak = left
            .iter()
            .chain(right.iter())
            .fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(
            post_reset_peak < 1e-6,
            "expected SFZ silence after reset_for_offline_render, got peak {post_reset_peak}"
        );
    }
}
