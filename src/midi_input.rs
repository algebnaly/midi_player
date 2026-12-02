//! Physical MIDI input device discovery and connection management.
//!
//! [`MidiInputManager`] owns the selected `midir` connection. Incoming
//! messages are parsed on the backend's MIDI callback thread and forwarded to
//! the audio callback through a channel. A second channel carries lightweight
//! note-state updates to the GTK main thread for keyboard highlighting.

use crate::midi::TrackId;
use crate::velocity_curve::VelocityCurve;
use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, Sender, unbounded};
use midir::{Ignore, MidiInput, MidiInputConnection};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI8, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

/// A sounding note routed to a concrete synth instance.
pub type LiveNoteKey = (TrackId, u8, u8); // track, channel, pitch
pub type OutputNoteKey = (usize, u8, u8); // synth, channel, pitch

/// Note/controller event consumed by the real-time audio callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveMidiEvent {
    NoteOn {
        track_id: TrackId,
        synth_index: usize,
        channel: u8,
        pitch: u8,
        velocity: u8,
    },
    NoteOff {
        track_id: TrackId,
        synth_index: usize,
        channel: u8,
        pitch: u8,
    },
    ControlChange {
        track_id: TrackId,
        synth_index: usize,
        channel: u8,
        controller: u8,
        value: u8,
    },
}

impl LiveMidiEvent {
    #[allow(dead_code)]
    pub fn key(self) -> Option<LiveNoteKey> {
        match self {
            Self::NoteOn {
                track_id,
                channel,
                pitch,
                ..
            }
            | Self::NoteOff {
                track_id,
                channel,
                pitch,
                ..
            } => Some((track_id, channel, pitch)),
            Self::ControlChange { .. } => None,
        }
    }

    #[allow(dead_code)]
    pub fn output_key(self) -> Option<OutputNoteKey> {
        match self {
            Self::NoteOn {
                synth_index,
                channel,
                pitch,
                ..
            }
            | Self::NoteOff {
                synth_index,
                channel,
                pitch,
                ..
            } => Some((synth_index, channel, pitch)),
            Self::ControlChange { .. } => None,
        }
    }
}

/// Timestamped MIDI event emitted by the audio engine while recording is active.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecordedMidiEvent {
    pub time_seconds: f64,
    pub event: LiveMidiEvent,
}

/// Visual note-state update consumed on the GTK main thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MidiUiEvent {
    pub track_id: TrackId,
    pub channel: u8,
    pub pitch: u8,
    pub velocity: u8,
    pub active: bool,
    pub is_control_change: bool,
    pub controller: u8,
    pub occurred_at: Instant,
}

/// Notes held by the connected device and the route chosen at Note-On time:
/// `(raw_channel, raw_pitch) -> (track_id, synth_index, routed_channel, routed_pitch)`.
type HeldNotes = HashMap<(u8, u8), (TrackId, usize, u8, u8)>;

const NO_CHANNEL_OVERRIDE: u8 = u8::MAX;

/// Stable identity and user-facing name of an available MIDI input port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidiInputPortInfo {
    pub id: String,
    pub name: String,
}

pub struct MidiInputManager {
    connection: Option<MidiInputConnection<HeldNotes>>,
    target_track: Arc<AtomicU64>,
    target_synth: Arc<AtomicUsize>,
    target_channel_override: Arc<AtomicU8>,
    target_transpose: Arc<AtomicI8>,
    audio_tx: Sender<LiveMidiEvent>,
    ui_tx: Sender<MidiUiEvent>,
    velocity_curve: VelocityCurve,
}

impl MidiInputManager {
    pub fn new(
        audio_tx: Sender<LiveMidiEvent>,
        velocity_curve: VelocityCurve,
    ) -> (Self, Receiver<MidiUiEvent>) {
        let (ui_tx, ui_rx) = unbounded();
        (
            Self {
                connection: None,
                target_track: Arc::new(AtomicU64::new(0)),
                target_synth: Arc::new(AtomicUsize::new(0)),
                target_channel_override: Arc::new(AtomicU8::new(NO_CHANNEL_OVERRIDE)),
                target_transpose: Arc::new(AtomicI8::new(0)),
                audio_tx,
                ui_tx,
                velocity_curve,
            },
            ui_rx,
        )
    }

    /// Return stable IDs and display names for the current input ports.
    pub fn port_infos() -> Result<Vec<MidiInputPortInfo>> {
        let input =
            MidiInput::new("midi-player-port-list").context("failed to initialise MIDI input")?;
        input
            .ports()
            .iter()
            .map(|port| {
                let name = input
                    .port_name(port)
                    .context("failed to read MIDI port name")?;
                Ok(MidiInputPortInfo {
                    id: port.id(),
                    name,
                })
            })
            .collect()
    }

    #[allow(dead_code)]
    pub fn set_target_track(&self, track_id: TrackId, synth_index: usize) {
        self.set_target_route(track_id, synth_index, None, 0);
    }

    pub fn set_target_route(
        &self,
        track_id: TrackId,
        synth_index: usize,
        channel_override: Option<u8>,
        transpose: i8,
    ) {
        self.target_track.store(track_id.0, Ordering::Relaxed);
        self.target_synth.store(synth_index, Ordering::Relaxed);
        self.target_channel_override.store(
            channel_override.map_or(NO_CHANNEL_OVERRIDE, |ch| ch & 0x0f),
            Ordering::Relaxed,
        );
        self.target_transpose.store(transpose, Ordering::Relaxed);
    }

    /// Connect to the current port with `port_id`, returning its display name.
    pub fn connect(&mut self, port_id: &str) -> Result<String> {
        self.disconnect();

        let mut input =
            MidiInput::new("midi-player-input").context("failed to initialise MIDI input")?;
        input.ignore(Ignore::All);
        let ports = input.ports();
        let port = ports
            .iter()
            .find(|port| port.id() == port_id)
            .cloned()
            .ok_or_else(|| anyhow!("MIDI input port '{port_id}' no longer exists"))?;
        let port_name = input
            .port_name(&port)
            .context("failed to read MIDI port name")?;

        let target_track = self.target_track.clone();
        let target_synth = self.target_synth.clone();
        let target_channel_override = self.target_channel_override.clone();
        let target_transpose = self.target_transpose.clone();
        let audio_tx = self.audio_tx.clone();
        let ui_tx = self.ui_tx.clone();
        let velocity_curve = self.velocity_curve.clone();
        let connection = input
            .connect(
                &port,
                "midi-player-read",
                move |_timestamp, bytes, held_notes| {
                    let current_track = TrackId(target_track.load(Ordering::Relaxed));
                    let current_target = target_synth.load(Ordering::Relaxed);
                    let raw_override = target_channel_override.load(Ordering::Relaxed);
                    let channel_override =
                        (raw_override != NO_CHANNEL_OVERRIDE).then_some(raw_override);
                    let transpose = target_transpose.load(Ordering::Relaxed);
                    handle_message_routed(
                        bytes,
                        current_track,
                        current_target,
                        channel_override,
                        transpose,
                        held_notes,
                        &audio_tx,
                        &ui_tx,
                        &velocity_curve,
                    );
                },
                HeldNotes::new(),
            )
            .map_err(|err| anyhow!("failed to connect to '{port_name}': {err}"))?;

        self.connection = Some(connection);
        Ok(port_name)
    }

    /// Close the current port and release every note still held by that device.
    pub fn disconnect(&mut self) {
        let Some(connection) = self.connection.take() else {
            return;
        };
        let (_input, held_notes) = connection.close();
        for (_raw_key, (track_id, synth_index, channel, pitch)) in held_notes {
            send_event(
                LiveMidiEvent::NoteOff {
                    track_id,
                    synth_index,
                    channel,
                    pitch,
                },
                &self.audio_tx,
                &self.ui_tx,
            );
        }
    }
}

impl Drop for MidiInputManager {
    fn drop(&mut self) {
        self.disconnect();
    }
}

#[cfg(test)]
fn handle_message(
    bytes: &[u8],
    target_track: TrackId,
    target_synth: usize,
    held_notes: &mut HeldNotes,
    audio_tx: &Sender<LiveMidiEvent>,
    ui_tx: &Sender<MidiUiEvent>,
    velocity_curve: &VelocityCurve,
) {
    handle_message_routed(
        bytes,
        target_track,
        target_synth,
        None,
        0,
        held_notes,
        audio_tx,
        ui_tx,
        velocity_curve,
    );
}

fn handle_message_routed(
    bytes: &[u8],
    target_track: TrackId,
    target_synth: usize,
    channel_override: Option<u8>,
    transpose: i8,
    held_notes: &mut HeldNotes,
    audio_tx: &Sender<LiveMidiEvent>,
    ui_tx: &Sender<MidiUiEvent>,
    velocity_curve: &VelocityCurve,
) {
    let Some(mut message) = parse_note_message(bytes, target_track, target_synth) else {
        return;
    };
    let raw_channel = bytes[0] & 0x0f;
    let raw_pitch = bytes[1] & 0x7f;

    if let LiveMidiEvent::NoteOn {
        channel,
        pitch,
        velocity,
        ..
    } = &mut message
    {
        if let Some(ch) = channel_override {
            *channel = ch & 0x0f;
        }
        *pitch = (i16::from(*pitch) + i16::from(transpose)).clamp(0, 127) as u8;
        *velocity = velocity_curve.map(*velocity).max(1);
    } else if let LiveMidiEvent::ControlChange { channel, .. } = &mut message
        && let Some(ch) = channel_override
    {
        *channel = ch & 0x0f;
    }

    match message {
        LiveMidiEvent::NoteOn {
            track_id,
            synth_index,
            channel,
            pitch,
            ..
        } => {
            // A repeated Note-On without a matching Note-Off must release the
            // old route first, especially if the user changed the target track.
            if let Some((previous_track, previous_synth, previous_channel, previous_pitch)) =
                held_notes.insert(
                    (raw_channel, raw_pitch),
                    (track_id, synth_index, channel, pitch),
                )
            {
                send_event(
                    LiveMidiEvent::NoteOff {
                        track_id: previous_track,
                        synth_index: previous_synth,
                        channel: previous_channel,
                        pitch: previous_pitch,
                    },
                    audio_tx,
                    ui_tx,
                );
            }
            send_event(message, audio_tx, ui_tx);
        }
        LiveMidiEvent::NoteOff { .. } => {
            // Route Note-Off to the synth/channel/pitch that received Note-On,
            // even if the selected track or transpose changed while held.
            let fallback_channel = channel_override.map_or(raw_channel, |ch| ch & 0x0f);
            let fallback_pitch = (i16::from(raw_pitch) + i16::from(transpose)).clamp(0, 127) as u8;
            let (track_id, synth_index, channel, pitch) = held_notes
                .remove(&(raw_channel, raw_pitch))
                .unwrap_or((target_track, target_synth, fallback_channel, fallback_pitch));
            send_event(
                LiveMidiEvent::NoteOff {
                    track_id,
                    synth_index,
                    channel,
                    pitch,
                },
                audio_tx,
                ui_tx,
            );
        }
        LiveMidiEvent::ControlChange { .. } => {
            send_event(message, audio_tx, ui_tx);
        }
    }
}

fn send_event(event: LiveMidiEvent, audio_tx: &Sender<LiveMidiEvent>, ui_tx: &Sender<MidiUiEvent>) {
    let (track_id, channel, pitch, velocity, active, is_control_change, controller) = match event {
        LiveMidiEvent::NoteOn {
            track_id,
            channel,
            pitch,
            velocity,
            ..
        } => (track_id, channel, pitch, velocity, true, false, 0),
        LiveMidiEvent::NoteOff {
            track_id,
            channel,
            pitch,
            ..
        } => (track_id, channel, pitch, 0, false, false, 0),
        LiveMidiEvent::ControlChange {
            track_id,
            channel,
            controller,
            value,
            ..
        } => (track_id, channel, 0, value, value >= 64, true, controller),
    };
    let _ = audio_tx.send(event);
    let _ = ui_tx.send(MidiUiEvent {
        track_id,
        channel,
        pitch,
        velocity,
        active,
        is_control_change,
        controller,
        occurred_at: Instant::now(),
    });
}

fn parse_note_message(
    bytes: &[u8],
    track_id: TrackId,
    synth_index: usize,
) -> Option<LiveMidiEvent> {
    if bytes.len() < 3 {
        return None;
    }
    let channel = bytes[0] & 0x0f;
    let pitch = bytes[1] & 0x7f;
    let velocity = bytes[2] & 0x7f;
    match bytes[0] & 0xf0 {
        0x90 if velocity > 0 => Some(LiveMidiEvent::NoteOn {
            track_id,
            synth_index,
            channel,
            pitch,
            velocity,
        }),
        0x80 | 0x90 => Some(LiveMidiEvent::NoteOff {
            track_id,
            synth_index,
            channel,
            pitch,
        }),
        0xb0 => Some(LiveMidiEvent::ControlChange {
            track_id,
            synth_index,
            channel,
            controller: pitch,
            value: velocity,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_note_on_with_channel_and_velocity() {
        assert_eq!(
            parse_note_message(&[0x92, 64, 91], TrackId(7), 3),
            Some(LiveMidiEvent::NoteOn {
                track_id: TrackId(7),
                synth_index: 3,
                channel: 2,
                pitch: 64,
                velocity: 91,
            })
        );
    }

    #[test]
    fn treats_zero_velocity_note_on_as_note_off() {
        assert_eq!(
            parse_note_message(&[0x9f, 60, 0], TrackId(7), 1),
            Some(LiveMidiEvent::NoteOff {
                track_id: TrackId(7),
                synth_index: 1,
                channel: 15,
                pitch: 60,
            })
        );
    }

    #[test]
    fn parses_control_change_message() {
        assert_eq!(
            parse_note_message(&[0xb0, 64, 127], TrackId(7), 0),
            Some(LiveMidiEvent::ControlChange {
                track_id: TrackId(7),
                synth_index: 0,
                channel: 0,
                controller: 64,
                value: 127,
            })
        );
    }

    #[test]
    fn ignores_unsupported_and_truncated_messages() {
        assert_eq!(parse_note_message(&[0xc0, 1], TrackId(7), 0), None);
        assert_eq!(parse_note_message(&[0x90, 60], TrackId(7), 0), None);
    }

    #[test]
    fn note_off_returns_to_note_on_synth_after_target_changes() {
        let (audio_tx, audio_rx) = unbounded();
        let (ui_tx, ui_rx) = unbounded();
        let mut held = HeldNotes::new();
        let curve = VelocityCurve::default();
        curve.set_points(&crate::velocity_curve::linear_velocity_points());

        handle_message(
            &[0x91, 67, 88],
            TrackId(7),
            1,
            &mut held,
            &audio_tx,
            &ui_tx,
            &curve,
        );
        handle_message(
            &[0x81, 67, 0],
            TrackId(9),
            2,
            &mut held,
            &audio_tx,
            &ui_tx,
            &curve,
        );

        assert_eq!(
            audio_rx.try_iter().collect::<Vec<_>>(),
            vec![
                LiveMidiEvent::NoteOn {
                    track_id: TrackId(7),
                    synth_index: 1,
                    channel: 1,
                    pitch: 67,
                    velocity: 88,
                },
                LiveMidiEvent::NoteOff {
                    track_id: TrackId(7),
                    synth_index: 1,
                    channel: 1,
                    pitch: 67,
                },
            ]
        );
        let ui_events = ui_rx.try_iter().collect::<Vec<_>>();
        assert_eq!(ui_events.len(), 2);
        assert_eq!((ui_events[0].channel, ui_events[0].pitch), (1, 67));
        assert_eq!((ui_events[0].velocity, ui_events[0].active), (88, true));
        assert_eq!((ui_events[1].channel, ui_events[1].pitch), (1, 67));
        assert_eq!((ui_events[1].velocity, ui_events[1].active), (0, false));
        assert!(ui_events[1].occurred_at >= ui_events[0].occurred_at);
        assert!(held.is_empty());
    }

    #[test]
    fn applies_velocity_curve_before_audio_and_ui_delivery() {
        let (audio_tx, audio_rx) = unbounded();
        let (ui_tx, ui_rx) = unbounded();
        let mut held = HeldNotes::new();
        let curve = VelocityCurve::default();
        curve.set_points(&[
            crate::velocity_curve::VelocityPoint::new(0.0, 0.0),
            crate::velocity_curve::VelocityPoint::new(0.5, 1.0),
            crate::velocity_curve::VelocityPoint::new(1.0, 1.0),
        ]);

        handle_message(
            &[0x90, 60, 64],
            TrackId(3),
            2,
            &mut held,
            &audio_tx,
            &ui_tx,
            &curve,
        );

        assert!(matches!(
            audio_rx.recv().unwrap(),
            LiveMidiEvent::NoteOn { velocity: 127, .. }
        ));
        assert_eq!(ui_rx.recv().unwrap().velocity, 127);
    }

    #[test]
    fn channel_override_and_transpose_persist_until_note_off() {
        let (audio_tx, audio_rx) = unbounded();
        let (ui_tx, _ui_rx) = unbounded();
        let mut held = HeldNotes::new();
        let curve = VelocityCurve::default();
        curve.set_points(&crate::velocity_curve::linear_velocity_points());

        // Physical keyboard sends channel 0, pitch 36, routed to drum channel 9 with +2 transpose
        handle_message_routed(
            &[0x90, 36, 100],
            TrackId(4),
            1,
            Some(9),
            2,
            &mut held,
            &audio_tx,
            &ui_tx,
            &curve,
        );
        // Target changes to melodic track before Note-Off arrives
        handle_message_routed(
            &[0x80, 36, 0],
            TrackId(1),
            0,
            None,
            0,
            &mut held,
            &audio_tx,
            &ui_tx,
            &curve,
        );

        assert_eq!(
            audio_rx.try_iter().collect::<Vec<_>>(),
            vec![
                LiveMidiEvent::NoteOn {
                    track_id: TrackId(4),
                    synth_index: 1,
                    channel: 9,
                    pitch: 38,
                    velocity: 100,
                },
                LiveMidiEvent::NoteOff {
                    track_id: TrackId(4),
                    synth_index: 1,
                    channel: 9,
                    pitch: 38,
                },
            ]
        );
    }
}
