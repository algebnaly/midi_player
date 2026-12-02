//! Real-time MIDI recording state machine.
//!
//! [`MidiRecorder`] consumes timestamped [`RecordedMidiEvent`]s produced by the
//! audio callback, overdubbing notes and controller events onto their target
//! tracks in [`MidiData`]. While keys or the sustain pedal are held,
//! [`MidiRecorder::advance_playhead`] stretches open items in real time so the
//! piano/drum roll displays live growing bars under the playhead.

use crate::midi::{ControlEvent, MidiData, Note, TrackData, TrackId};
use crate::midi_input::{LiveMidiEvent, RecordedMidiEvent};
use crate::roll::types::{SNAP_SUBDIVISIONS, snap_tick};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
struct OpenRecordedNote {
    track_id: TrackId,
    note_index: usize,
    start_tick: u64,
    pitch: u8,
    channel: u8,
}

#[derive(Debug, Clone)]
struct OpenRecordedPedal {
    track_id: TrackId,
    channel: u8,
    off_event_index: usize,
    start_tick: u64,
    current_end_tick: u64,
}

#[derive(Debug, Default)]
pub struct MidiRecorder {
    active: bool,
    quantize: bool,
    open_notes: HashMap<(TrackId, u8, u8), OpenRecordedNote>,
    open_pedals: HashMap<(TrackId, u8), OpenRecordedPedal>,
    touched_tracks: HashSet<TrackId>,
    recorded_note_count: usize,
}

impl MidiRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_recording(&self) -> bool {
        self.active
    }

    pub fn quantize(&self) -> bool {
        self.quantize
    }

    pub fn set_quantize(&mut self, quantize: bool) {
        self.quantize = quantize;
    }

    /// Begin a new overdub recording session.
    pub fn start(&mut self) {
        self.active = true;
        self.open_notes.clear();
        self.open_pedals.clear();
        self.touched_tracks.clear();
        self.recorded_note_count = 0;
    }

    /// Process a single timestamped physical MIDI event.
    /// Returns `true` if `midi` was modified.
    pub fn process_event(&mut self, midi: &mut MidiData, rec_event: RecordedMidiEvent) -> bool {
        if !self.active {
            return false;
        }

        let raw_tick = midi
            .seconds_to_tick(rec_event.time_seconds)
            .round()
            .max(0.0) as u64;
        let tpb = midi.ticks_per_beat;

        match rec_event.event {
            LiveMidiEvent::NoteOn {
                track_id,
                channel,
                pitch,
                velocity,
                ..
            } => {
                // Close any still-open note on the same voice first.
                if self.open_notes.contains_key(&(track_id, channel, pitch)) {
                    self.close_note(midi, track_id, channel, pitch, raw_tick);
                }

                let Some(track_idx) = midi.track_index(track_id) else {
                    return false;
                };
                let start_tick = if self.quantize {
                    snap_tick(raw_tick, tpb)
                } else {
                    raw_tick
                };
                let min_len = self.min_note_ticks(tpb);
                let end_tick = start_tick + min_len;

                let track = &mut midi.tracks[track_idx];
                track.notes.push(Note {
                    pitch,
                    velocity,
                    start_tick,
                    end_tick,
                    channel,
                });
                let note_index = track.notes.len() - 1;
                track.touch();

                self.open_notes.insert(
                    (track_id, channel, pitch),
                    OpenRecordedNote {
                        track_id,
                        note_index,
                        start_tick,
                        pitch,
                        channel,
                    },
                );
                self.touched_tracks.insert(track_id);
                self.recorded_note_count += 1;
                true
            }
            LiveMidiEvent::NoteOff {
                track_id,
                channel,
                pitch,
                ..
            } => self.close_note(midi, track_id, channel, pitch, raw_tick),
            LiveMidiEvent::ControlChange {
                track_id,
                channel,
                controller,
                value,
                ..
            } => {
                let Some(track_idx) = midi.track_index(track_id) else {
                    return false;
                };
                if controller == 64 {
                    if value >= 64 {
                        if self.open_pedals.contains_key(&(track_id, channel)) {
                            return false;
                        }
                        let start_tick = if self.quantize {
                            snap_tick(raw_tick, tpb)
                        } else {
                            raw_tick
                        };
                        let initial_end = start_tick + 1;
                        let track = &mut midi.tracks[track_idx];
                        track.control_events.push(ControlEvent {
                            tick: start_tick,
                            channel,
                            controller: 64,
                            value: 127,
                        });
                        track.control_events.push(ControlEvent {
                            tick: initial_end,
                            channel,
                            controller: 64,
                            value: 0,
                        });
                        let off_event_index = track.control_events.len() - 1;
                        track.touch();
                        self.open_pedals.insert(
                            (track_id, channel),
                            OpenRecordedPedal {
                                track_id,
                                channel,
                                off_event_index,
                                start_tick,
                                current_end_tick: initial_end,
                            },
                        );
                        self.touched_tracks.insert(track_id);
                        true
                    } else if let Some(mut pedal) = self.open_pedals.remove(&(track_id, channel)) {
                        let end_tick = self.compute_end_tick(pedal.start_tick, raw_tick, tpb);
                        let track = &mut midi.tracks[track_idx];
                        if let Some(off_ev) = find_open_pedal_off_mut(track, &mut pedal) {
                            off_ev.tick = end_tick;
                            track.touch();
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    let track = &mut midi.tracks[track_idx];
                    track.control_events.push(ControlEvent {
                        tick: raw_tick,
                        channel,
                        controller,
                        value,
                    });
                    track.touch();
                    self.touched_tracks.insert(track_id);
                    true
                }
            }
        }
    }

    /// Stretch any currently held notes and sustain pedal intervals up to
    /// `playhead_seconds` for smooth live visual feedback in the roll view.
    pub fn advance_playhead(&mut self, midi: &mut MidiData, playhead_seconds: f64) -> bool {
        if !self.active || (self.open_notes.is_empty() && self.open_pedals.is_empty()) {
            return false;
        }

        let current_tick = midi.seconds_to_tick(playhead_seconds).round().max(0.0) as u64;
        let min_len = self.min_note_ticks(midi.ticks_per_beat);
        let mut changed = false;

        for open in self.open_notes.values_mut() {
            if let Some(track_idx) = midi.track_index(open.track_id) {
                let track = &mut midi.tracks[track_idx];
                if let Some(note) = find_open_note_mut(track, open) {
                    let live_end = current_tick.max(open.start_tick + min_len);
                    if note.end_tick != live_end {
                        note.end_tick = live_end;
                        track.touch();
                        changed = true;
                    }
                }
            }
        }

        for pedal in self.open_pedals.values_mut() {
            if let Some(track_idx) = midi.track_index(pedal.track_id) {
                let live_end = current_tick.max(pedal.start_tick + 1);
                if pedal.current_end_tick != live_end {
                    let track = &mut midi.tracks[track_idx];
                    if let Some(off_ev) = find_open_pedal_off_mut(track, pedal) {
                        off_ev.tick = live_end;
                        pedal.current_end_tick = live_end;
                        track.touch();
                        changed = true;
                    }
                }
            }
        }

        changed
    }

    /// Close all currently held notes and pedals at `time_seconds` without
    /// ending the recording session (e.g. when seeking mid-recording).
    pub fn flush_open_at(&mut self, midi: &mut MidiData, time_seconds: f64) -> bool {
        if self.open_notes.is_empty() && self.open_pedals.is_empty() {
            return false;
        }

        let raw_tick = midi.seconds_to_tick(time_seconds).round().max(0.0) as u64;
        let tpb = midi.ticks_per_beat;
        let mut changed = false;

        let open_keys: Vec<(TrackId, u8, u8)> = self.open_notes.keys().copied().collect();
        for (track_id, channel, pitch) in open_keys {
            if self.close_note(midi, track_id, channel, pitch, raw_tick) {
                changed = true;
            }
        }

        let pedal_keys: Vec<(TrackId, u8)> = self.open_pedals.keys().copied().collect();
        for key in pedal_keys {
            if let Some(mut pedal) = self.open_pedals.remove(&key)
                && let Some(track_idx) = midi.track_index(pedal.track_id)
            {
                let end_tick = self.compute_end_tick(pedal.start_tick, raw_tick, tpb);
                let track = &mut midi.tracks[track_idx];
                if let Some(off_ev) = find_open_pedal_off_mut(track, &mut pedal) {
                    off_ev.tick = end_tick;
                    track.touch();
                    changed = true;
                }
            }
        }

        changed
    }

    /// Finish the recording session, finalizing any held notes/pedals at
    /// `stop_time_seconds`, sorting events, and resolving same-pitch overlaps.
    /// Returns the number of notes recorded during the session.
    pub fn stop(&mut self, midi: &mut MidiData, stop_time_seconds: f64) -> usize {
        if !self.active {
            return 0;
        }
        self.flush_open_at(midi, stop_time_seconds);
        self.active = false;

        for track_id in self.touched_tracks.drain() {
            if let Some(track_idx) = midi.track_index(track_id) {
                let track = &mut midi.tracks[track_idx];
                resolve_same_pitch_overlaps(&mut track.notes);
                normalize_track_control_events(&mut track.control_events);
                track.touch();
            }
        }

        let count = self.recorded_note_count;
        self.recorded_note_count = 0;
        count
    }

    fn close_note(
        &mut self,
        midi: &mut MidiData,
        track_id: TrackId,
        channel: u8,
        pitch: u8,
        raw_end_tick: u64,
    ) -> bool {
        let Some(mut open) = self.open_notes.remove(&(track_id, channel, pitch)) else {
            return false;
        };
        let end_tick = self.compute_end_tick(open.start_tick, raw_end_tick, midi.ticks_per_beat);
        let Some(track_idx) = midi.track_index(track_id) else {
            return false;
        };
        let track = &mut midi.tracks[track_idx];
        if let Some(note) = find_open_note_mut(track, &mut open) {
            note.end_tick = end_tick;
            track.touch();
            true
        } else {
            false
        }
    }

    fn min_note_ticks(&self, ticks_per_beat: u16) -> u64 {
        if self.quantize {
            (u64::from(ticks_per_beat) / SNAP_SUBDIVISIONS).max(1)
        } else {
            1
        }
    }

    fn compute_end_tick(&self, start_tick: u64, raw_end_tick: u64, ticks_per_beat: u16) -> u64 {
        let min_len = self.min_note_ticks(ticks_per_beat);
        if self.quantize {
            snap_tick(raw_end_tick, ticks_per_beat).max(start_tick + min_len)
        } else {
            raw_end_tick.max(start_tick + 1)
        }
    }
}

fn find_open_note_mut<'a>(
    track: &'a mut TrackData,
    open: &mut OpenRecordedNote,
) -> Option<&'a mut Note> {
    if open.note_index < track.notes.len() {
        let n = &track.notes[open.note_index];
        if n.pitch == open.pitch && n.channel == open.channel && n.start_tick == open.start_tick {
            return Some(&mut track.notes[open.note_index]);
        }
    }
    if let Some(pos) = track.notes.iter().rposition(|n| {
        n.pitch == open.pitch && n.channel == open.channel && n.start_tick == open.start_tick
    }) {
        open.note_index = pos;
        return Some(&mut track.notes[pos]);
    }
    None
}

fn find_open_pedal_off_mut<'a>(
    track: &'a mut TrackData,
    pedal: &mut OpenRecordedPedal,
) -> Option<&'a mut ControlEvent> {
    if pedal.off_event_index < track.control_events.len() {
        let ev = &track.control_events[pedal.off_event_index];
        if ev.controller == 64
            && ev.value == 0
            && ev.channel == pedal.channel
            && ev.tick == pedal.current_end_tick
        {
            return Some(&mut track.control_events[pedal.off_event_index]);
        }
    }
    if let Some(pos) = track.control_events.iter().rposition(|ev| {
        ev.controller == 64
            && ev.value == 0
            && ev.channel == pedal.channel
            && ev.tick == pedal.current_end_tick
    }) {
        pedal.off_event_index = pos;
        return Some(&mut track.control_events[pos]);
    }
    None
}

/// Sort notes by `start_tick` (preserving insertion order for ties) and prevent
/// overlapping notes on the same `(channel, pitch)`.
fn resolve_same_pitch_overlaps(notes: &mut Vec<Note>) {
    notes.sort_by_key(|n| n.start_tick);
    let mut cleaned: Vec<Note> = Vec::with_capacity(notes.len());
    let mut last_idx: HashMap<(u8, u8), usize> = HashMap::new();

    for note in notes.drain(..) {
        let key = (note.channel, note.pitch);
        if let Some(&prev_i) = last_idx.get(&key) {
            let prev = &mut cleaned[prev_i];
            if prev.start_tick == note.start_tick {
                // Newer note at identical start_tick replaces the older one.
                *prev = note;
                continue;
            } else if prev.end_tick > note.start_tick {
                prev.end_tick = note.start_tick;
            }
        }
        let idx = cleaned.len();
        cleaned.push(note);
        last_idx.insert(key, idx);
    }

    *notes = cleaned;
}

/// Sort all control events chronologically and merge overlapping CC 64
/// sustain-pedal intervals per channel cleanly.
fn normalize_track_control_events(control_events: &mut Vec<ControlEvent>) {
    if control_events.is_empty() {
        return;
    }

    let mut pedal_by_channel: HashMap<u8, Vec<ControlEvent>> = HashMap::new();
    let mut merged: Vec<ControlEvent> = Vec::with_capacity(control_events.len());

    for ev in control_events.drain(..) {
        if ev.controller == 64 {
            pedal_by_channel.entry(ev.channel).or_default().push(ev);
        } else {
            merged.push(ev);
        }
    }

    for (channel, mut cc64) in pedal_by_channel {
        cc64.sort_by(|a, b| a.tick.cmp(&b.tick).then_with(|| a.value.cmp(&b.value)));
        let mut depth: usize = 0;
        let mut open_start: u64 = 0;
        for ev in cc64 {
            if ev.value >= 64 {
                if depth == 0 {
                    open_start = ev.tick;
                    merged.push(ControlEvent {
                        tick: ev.tick,
                        channel,
                        controller: 64,
                        value: 127,
                    });
                }
                depth += 1;
            } else if depth > 0 {
                depth -= 1;
                if depth == 0 {
                    merged.push(ControlEvent {
                        tick: ev.tick.max(open_start + 1),
                        channel,
                        controller: 64,
                        value: 0,
                    });
                }
            }
        }
    }

    merged.sort_by(|a, b| a.tick.cmp(&b.tick).then_with(|| a.value.cmp(&b.value)));
    *control_events = merged;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_midi() -> MidiData {
        // 120 BPM, 480 ticks/beat => 960 ticks/second (0.5s = 480 ticks)
        let mut midi = MidiData::new_empty(&["Piano".into()]);
        midi.set_bpm(120.0);
        midi
    }

    #[test]
    fn records_unquantized_notes_with_exact_ticks() {
        let mut midi = test_midi();
        let track_id = midi.tracks[0].id;
        let mut rec = MidiRecorder::new();
        rec.start();

        assert!(rec.process_event(
            &mut midi,
            RecordedMidiEvent {
                time_seconds: 0.25, // 240 ticks
                event: LiveMidiEvent::NoteOn {
                    track_id,
                    synth_index: 0,
                    channel: 0,
                    pitch: 60,
                    velocity: 95,
                },
            }
        ));
        assert!(rec.process_event(
            &mut midi,
            RecordedMidiEvent {
                time_seconds: 0.625, // 600 ticks
                event: LiveMidiEvent::NoteOff {
                    track_id,
                    synth_index: 0,
                    channel: 0,
                    pitch: 60,
                },
            }
        ));

        let count = rec.stop(&mut midi, 1.0);
        assert_eq!(count, 1);
        assert_eq!(midi.tracks[0].notes.len(), 1);
        let n = &midi.tracks[0].notes[0];
        assert_eq!(
            (n.pitch, n.velocity, n.start_tick, n.end_tick),
            (60, 95, 240, 600)
        );
    }

    #[test]
    fn quantizes_recorded_notes_and_enforces_minimum_grid_length() {
        let mut midi = test_midi();
        let track_id = midi.tracks[0].id;
        let mut rec = MidiRecorder::new();
        rec.set_quantize(true);
        rec.start();

        // Slightly off-beat tap around 0.5s (480 ticks): 490..505 ticks -> snaps to 480..540
        rec.process_event(
            &mut midi,
            RecordedMidiEvent {
                time_seconds: 490.0 / 960.0,
                event: LiveMidiEvent::NoteOn {
                    track_id,
                    synth_index: 0,
                    channel: 0,
                    pitch: 64,
                    velocity: 100,
                },
            },
        );
        rec.process_event(
            &mut midi,
            RecordedMidiEvent {
                time_seconds: 505.0 / 960.0,
                event: LiveMidiEvent::NoteOff {
                    track_id,
                    synth_index: 0,
                    channel: 0,
                    pitch: 64,
                },
            },
        );
        rec.stop(&mut midi, 1.0);

        let n = &midi.tracks[0].notes[0];
        assert_eq!((n.start_tick, n.end_tick), (480, 540));
    }

    #[test]
    fn stretches_open_notes_and_pedal_as_playhead_advances_and_closes_on_stop() {
        let mut midi = test_midi();
        let track_id = midi.tracks[0].id;
        let mut rec = MidiRecorder::new();
        rec.start();

        // Press note and sustain pedal at 0.5s (480 ticks)
        rec.process_event(
            &mut midi,
            RecordedMidiEvent {
                time_seconds: 0.5,
                event: LiveMidiEvent::NoteOn {
                    track_id,
                    synth_index: 0,
                    channel: 0,
                    pitch: 67,
                    velocity: 88,
                },
            },
        );
        rec.process_event(
            &mut midi,
            RecordedMidiEvent {
                time_seconds: 0.5,
                event: LiveMidiEvent::ControlChange {
                    track_id,
                    synth_index: 0,
                    channel: 0,
                    controller: 64,
                    value: 127,
                },
            },
        );

        // Advance playhead to 1.0s (960 ticks) while both are still held
        assert!(rec.advance_playhead(&mut midi, 1.0));
        assert_eq!(midi.tracks[0].notes[0].end_tick, 960);
        let pedals = midi.tracks[0].pedal_intervals();
        assert_eq!(pedals.len(), 1);
        assert_eq!((pedals[0].start_tick, pedals[0].end_tick), (480, 960));

        // Stop recording at 1.5s (1440 ticks) while still held
        rec.stop(&mut midi, 1.5);
        assert_eq!(midi.tracks[0].notes[0].end_tick, 1440);
        let pedals = midi.tracks[0].pedal_intervals();
        assert_eq!((pedals[0].start_tick, pedals[0].end_tick), (480, 1440));
    }

    #[test]
    fn overdub_preserves_other_pitches_and_trims_same_pitch_overlap() {
        let mut midi = test_midi();
        let track_id = midi.tracks[0].id;
        // Existing notes: C4 [0..960] and E4 [0..960]
        midi.tracks[0].notes.push(Note {
            pitch: 60,
            velocity: 80,
            start_tick: 0,
            end_tick: 960,
            channel: 0,
        });
        midi.tracks[0].notes.push(Note {
            pitch: 64,
            velocity: 80,
            start_tick: 0,
            end_tick: 960,
            channel: 0,
        });

        let mut rec = MidiRecorder::new();
        rec.start();
        // Overdub C4 [480..1440] and G4 [480..1440]
        for pitch in [60u8, 67] {
            rec.process_event(
                &mut midi,
                RecordedMidiEvent {
                    time_seconds: 0.5,
                    event: LiveMidiEvent::NoteOn {
                        track_id,
                        synth_index: 0,
                        channel: 0,
                        pitch,
                        velocity: 110,
                    },
                },
            );
            rec.process_event(
                &mut midi,
                RecordedMidiEvent {
                    time_seconds: 1.5,
                    event: LiveMidiEvent::NoteOff {
                        track_id,
                        synth_index: 0,
                        channel: 0,
                        pitch,
                    },
                },
            );
        }
        rec.stop(&mut midi, 2.0);

        let notes = &midi.tracks[0].notes;
        assert_eq!(notes.len(), 4);
        // Existing C4 trimmed to [0..480]
        assert_eq!(
            (notes[0].pitch, notes[0].start_tick, notes[0].end_tick),
            (60, 0, 480)
        );
        // Existing E4 untouched [0..960]
        assert_eq!(
            (notes[1].pitch, notes[1].start_tick, notes[1].end_tick),
            (64, 0, 960)
        );
        // Overdubbed C4 [480..1440]
        assert_eq!(
            (notes[2].pitch, notes[2].start_tick, notes[2].end_tick),
            (60, 480, 1440)
        );
        // Overdubbed G4 [480..1440]
        assert_eq!(
            (notes[3].pitch, notes[3].start_tick, notes[3].end_tick),
            (67, 480, 1440)
        );
    }

    #[test]
    fn overdub_overlapping_pedals_merge_and_interleaved_cc_preserves_open_pedal() {
        let mut midi = test_midi();
        let track_id = midi.tracks[0].id;
        // Pre-existing pedal [0..960]
        midi.tracks[0].set_pedal_interval(0, 960, 0);

        let mut rec = MidiRecorder::new();
        rec.start();
        // Press pedal at 0.5s (480 ticks)
        assert!(rec.process_event(
            &mut midi,
            RecordedMidiEvent {
                time_seconds: 0.5,
                event: LiveMidiEvent::ControlChange {
                    track_id,
                    synth_index: 0,
                    channel: 0,
                    controller: 64,
                    value: 127,
                },
            }
        ));
        // Interleaved Mod Wheel CC at 0.75s (720 ticks)
        assert!(rec.process_event(
            &mut midi,
            RecordedMidiEvent {
                time_seconds: 0.75,
                event: LiveMidiEvent::ControlChange {
                    track_id,
                    synth_index: 0,
                    channel: 0,
                    controller: 1,
                    value: 64,
                },
            }
        ));
        // Stretch held pedal to 1.5s (1440 ticks) in-place
        assert!(rec.advance_playhead(&mut midi, 1.5));
        rec.stop(&mut midi, 1.5);

        let intervals = midi.tracks[0].pedal_intervals();
        assert_eq!(intervals.len(), 1);
        assert_eq!((intervals[0].start_tick, intervals[0].end_tick), (0, 1440));
        assert!(
            midi.tracks[0]
                .control_events
                .iter()
                .any(|e| e.controller == 1 && e.tick == 720 && e.value == 64)
        );
    }
}
