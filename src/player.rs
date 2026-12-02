//! High-level playback controller.
//!
//! [`Player`] is the main façade that the UI interacts with.  It owns the
//! audio engine, sequencer, synth instances, and exposes simple verbs like
//! [`play`](Player::play), [`pause`](Player::pause), and
//! [`seek`](Player::seek).
//!
//! Internally it delegates to:
//! * [`AudioEngine`](crate::audio_engine::AudioEngine) – CPAL stream management.
//! * [`CustomSequencer`](crate::sequencer::CustomSequencer) – MIDI event scheduling.
//! * [`TrackSynth`](crate::synth::TrackSynth) – per-track audio rendering.

use crate::audio_engine::AudioEngine;
use crate::clap_host::{ClapPluginGuiHandle, ClapPluginWrapper};
use crate::midi::{MidiData, TrackId};
use crate::midi_input::{LiveMidiEvent, LiveNoteKey, RecordedMidiEvent};
use crate::sequencer::CustomSequencer;
use crate::synth::TrackSynth;
use crossbeam_channel::{Receiver, Sender, unbounded};
use oxisynth::{SoundFont, Synth};
use std::collections::HashMap;
use std::fs::File;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// State needed on the GTK main thread after a background offline render finishes
/// so real-time playback settings and CLAP sample rates are restored cleanly.
pub struct OfflineRenderRestore {
    live_rate: f64,
    prev_playhead: f64,
    prev_linear: bool,
}

/// Self-contained, `Send`-safe offline rendering job that can run on a worker
/// thread without blocking the UI.
pub struct OfflineRenderJob {
    synths: Arc<Mutex<Vec<TrackSynth>>>,
    midi: MidiData,
    render_rate: f64,
    total_frames: usize,
    global_gain: Arc<AtomicU32>,
    restore: OfflineRenderRestore,
}

impl OfflineRenderJob {
    pub fn total_frames(&self) -> usize {
        self.total_frames
    }

    pub fn run(
        self,
        progress_frames: Option<&AtomicUsize>,
    ) -> (Vec<f32>, Vec<f32>, u32, OfflineRenderRestore) {
        let mut offline_seq = crate::sequencer::CustomSequencer::new();
        offline_seq.load(&self.midi);
        offline_seq.linear_mode = true;

        let mut full_left = Vec::with_capacity(self.total_frames);
        let mut full_right = Vec::with_capacity(self.total_frames);

        // Keep chunk_size <= 512 so SFZ (`samples_per_block = 512`) and CLAP
        // (`max_likely_buffer_size = 1024`) stay within negotiated limits.
        let chunk_size = 512;
        let mut buf_l = vec![0.0f32; chunk_size];
        let mut buf_r = vec![0.0f32; chunk_size];
        let empty_live_notes = std::collections::HashMap::new();

        let mut synths = self.synths.lock().unwrap();
        let mut frames_done = 0;
        while frames_done < self.total_frames {
            let to_render = chunk_size.min(self.total_frames - frames_done);
            let chunk_l = &mut buf_l[..to_render];
            let chunk_r = &mut buf_r[..to_render];
            chunk_l.fill(0.0);
            chunk_r.fill(0.0);

            offline_seq.render_block(
                &mut synths,
                &empty_live_notes,
                chunk_l,
                chunk_r,
                self.render_rate,
            );

            full_left.extend_from_slice(chunk_l);
            full_right.extend_from_slice(chunk_r);
            frames_done += to_render;
            if let Some(counter) = progress_frames {
                counter.store(frames_done, Ordering::Relaxed);
            }
        }
        drop(synths);

        let global_gain = f32::from_bits(self.global_gain.load(Ordering::Relaxed));
        for (l, r) in full_left.iter_mut().zip(full_right.iter_mut()) {
            *l *= global_gain;
            *r *= global_gain;
        }

        let peak = full_left
            .iter()
            .chain(full_right.iter())
            .fold(0.0f32, |m, &x| m.max(x.abs()));
        if peak > 1.0 {
            let scale = 0.99 / peak;
            for (l, r) in full_left.iter_mut().zip(full_right.iter_mut()) {
                *l *= scale;
                *r *= scale;
            }
        }

        (full_left, full_right, self.render_rate as u32, self.restore)
    }
}

/// Top-level playback controller.
///
/// Coordinates the sequencer, synth pool, and audio engine.  All public
/// methods are safe to call from the GTK main thread.
pub struct Player {
    /// The MIDI sequencer (shared with the audio callback).
    sequencer: Arc<Mutex<CustomSequencer>>,
    /// Collection of synthesizer tracks (shared with the audio callback).
    synths: Arc<Mutex<Vec<TrackSynth>>>,
    /// The underlying CPAL audio engine.
    _engine: AudioEngine,
    /// Whether playback is currently paused.
    paused: Arc<AtomicBool>,
    /// Whether physical MIDI recording is currently active.
    recording: Arc<AtomicBool>,
    /// Whether the metronome click track is enabled during playback/recording.
    metronome_enabled: Arc<AtomicBool>,
    /// Master output gain, stored as raw `f32` bits for lock-free audio access.
    global_gain: Arc<AtomicU32>,
    /// Set by the audio callback after it outputs a block while paused.
    /// Used by [`shutdown`](Self::shutdown) to confirm silence was flushed.
    silence_flushed: Arc<AtomicBool>,
    /// A snapshot of the currently loaded MIDI data (for hot-swap).
    current_midi: Arc<Mutex<Option<MidiData>>>,
    /// Producer endpoint used by physical MIDI input callbacks.
    live_midi_tx: Sender<LiveMidiEvent>,
    /// Consumer endpoint for audio-timestamped recorded MIDI events.
    recorded_midi_rx: Option<Receiver<RecordedMidiEvent>>,
    /// Live notes currently owned by the physical input, updated by audio.
    live_notes: Arc<Mutex<HashMap<LiveNoteKey, (usize, u8)>>>,
    /// Main-thread GUI handles for CLAP plugins.  Indexed by track.
    /// `None` for SoundFont tracks.
    clap_gui_handles: Vec<Option<ClapPluginGuiHandle>>,
    /// The sample rate negotiated with the audio device (Hz).
    sample_rate: f64,
    /// Preferred sample rate for offline audio export (Hz, default 48000).
    export_sample_rate: u32,
    /// Mapping of synth sources to their indices in the `synths` vector.
    pub loaded_synths: std::collections::HashMap<crate::midi::SynthSource, usize>,
}

impl Player {
    /// Initialise the player, loading a SoundFont from `sf2_path`.
    ///
    /// If `drum_sf2_path` is non-empty and points to a valid SoundFont it is
    /// loaded as a dedicated drum synth (synth index 1).  Otherwise drum tracks
    /// fall back to the main SoundFont.
    ///
    /// A CLAP plugin is optionally loaded from `clap_path` if the file
    /// exists.  If neither a SoundFont nor a CLAP plugin can be loaded the
    /// player will still start, but no audio will be produced.
    pub fn new(
        sf2_path: &str,
        drum_sf2_path: &str,
        clap_path: &str,
        sfz_path: &str,
        global_gain: f32,
    ) -> anyhow::Result<Self> {
        // Validate and load SoundFonts upfront before opening the audio stream.
        let font = Self::load_soundfont(sf2_path)?;
        let preview_font = Self::load_soundfont(sf2_path)?;

        let synths = Arc::new(Mutex::new(Vec::new()));
        let sequencer = Arc::new(Mutex::new(CustomSequencer::new()));
        let preview_synth = Arc::new(Mutex::new(Synth::default()));

        // No sequence is playing yet. Starting paused makes the first Play
        // follow the same data-sync-and-resume path as later playback, thereby
        // preserving a playhead position chosen before the first run.
        let paused = Arc::new(AtomicBool::new(true));
        let recording = Arc::new(AtomicBool::new(false));
        let metronome_enabled = Arc::new(AtomicBool::new(false));
        let global_gain = Arc::new(AtomicU32::new(global_gain.clamp(0.0, 2.0).to_bits()));
        let silence_flushed = Arc::new(AtomicBool::new(false));
        let (live_midi_tx, live_midi_rx) = unbounded();
        let (recorded_midi_tx, recorded_midi_rx) = unbounded();
        let live_notes = Arc::new(Mutex::new(HashMap::new()));

        let engine = AudioEngine::new(
            sequencer.clone(),
            synths.clone(),
            preview_synth.clone(),
            live_midi_rx,
            recorded_midi_tx,
            live_notes.clone(),
            paused.clone(),
            recording.clone(),
            metronome_enabled.clone(),
            global_gain.clone(),
            silence_flushed.clone(),
        )?;

        let sample_rate = engine.sample_rate;

        if let Ok(mut p_synth) = preview_synth.lock() {
            p_synth.set_gain(1.0);
            p_synth.set_sample_rate(sample_rate as f32);
            p_synth.add_font(preview_font, true);
        }

        let mut main_synth = Synth::default();
        // Use unity gain inside each backend; the post-mix master gain is the
        // single source of truth for application volume.
        main_synth.set_gain(1.0);
        main_synth.set_sample_rate(sample_rate as f32);
        main_synth.add_font(font, true);

        let mut synths_vec = vec![TrackSynth::SoundFont(main_synth)];
        let mut gui_handles: Vec<Option<ClapPluginGuiHandle>> = vec![None];

        // Track which synth index drum tracks should use.
        let drum_synth_index = if !drum_sf2_path.is_empty() {
            match Self::load_soundfont(drum_sf2_path) {
                Ok(drum_font) => {
                    let mut drum_synth = Synth::default();
                    drum_synth.set_gain(1.0);
                    drum_synth.set_sample_rate(sample_rate as f32);
                    drum_synth.add_font(drum_font, true);
                    println!("Loaded drum SoundFont: {}", drum_sf2_path);
                    synths_vec.push(TrackSynth::SoundFont(drum_synth));
                    gui_handles.push(None);
                    synths_vec.len() - 1
                }
                Err(e) => {
                    eprintln!(
                        "Failed to load drum SoundFont {}: {}. Drums will use main SF.",
                        drum_sf2_path, e
                    );
                    0
                }
            }
        } else {
            0
        };

        // Try loading a CLAP plugin at the negotiated device sample rate.
        let mut clap_synth_index = None;
        if let Ok((clap_wrapper, gui_handle)) =
            ClapPluginWrapper::new(clap_path, sample_rate as u32)
        {
            println!("Loaded CLAP plugin successfully from {}", clap_path);
            synths_vec.push(TrackSynth::ClapPlugin(clap_wrapper));
            gui_handles.push(Some(gui_handle));
            clap_synth_index = Some(synths_vec.len() - 1);
        } else {
            println!("No CLAP plugin loaded from {}", clap_path);
        }

        // Try loading an SFZ file at the negotiated device sample rate.
        let mut sfz_synth_index = 0;
        if !sfz_path.is_empty() {
            match sfizz_rs::Sfizz::new() {
                Ok(mut sfizz) => {
                    sfizz.set_sample_rate(sample_rate as f32);
                    sfizz.set_samples_per_block(512);
                    if sfizz.load_file(sfz_path) {
                        println!("Loaded SFZ successfully from {}", sfz_path);
                        synths_vec.push(TrackSynth::Sfz(sfizz));
                        gui_handles.push(None);
                        sfz_synth_index = synths_vec.len() - 1;
                    } else {
                        eprintln!("Failed to load SFZ file {}", sfz_path);
                    }
                }
                Err(e) => eprintln!("Failed to initialize sfizz-rs: {}", e),
            }
        }

        if let Ok(mut s_vec) = synths.lock() {
            *s_vec = synths_vec;
        }

        let mut loaded_synths = std::collections::HashMap::new();
        // Assume default SoundFont is at index 0.
        loaded_synths.insert(
            crate::midi::SynthSource::SoundFont {
                path: sf2_path.to_string(),
                bank: 0,
                preset: 0,
            },
            0,
        );
        if drum_synth_index != 0 {
            loaded_synths.insert(
                crate::midi::SynthSource::SoundFont {
                    path: drum_sf2_path.to_string(),
                    bank: 0,
                    preset: 0,
                },
                drum_synth_index,
            );
        }
        if let Some(clap_idx) = clap_synth_index {
            loaded_synths.insert(
                crate::midi::SynthSource::ClapPlugin {
                    path: clap_path.to_string(),
                },
                clap_idx,
            );
        }
        if sfz_synth_index != 0 {
            loaded_synths.insert(
                crate::midi::SynthSource::Sfz {
                    path: sfz_path.to_string(),
                },
                sfz_synth_index,
            );
        }

        Ok(Self {
            sequencer,
            synths,
            _engine: engine,
            paused,
            recording,
            metronome_enabled,
            global_gain,
            silence_flushed,
            current_midi: Arc::new(Mutex::new(None)),
            live_midi_tx,
            recorded_midi_rx: Some(recorded_midi_rx),
            live_notes,
            clap_gui_handles: gui_handles,
            sample_rate,
            export_sample_rate: 48_000,
            loaded_synths,
        })
    }

    /// Configure the preferred sample rate (Hz) used by [`render_offline`](Self::render_offline).
    pub fn set_export_sample_rate(&mut self, sample_rate: u32) {
        self.export_sample_rate = sample_rate.clamp(8_000, 96_000);
    }

    pub fn add_or_get_synth(&mut self, source: &crate::midi::SynthSource) -> anyhow::Result<usize> {
        if let Some(&index) = self.loaded_synths.get(source) {
            return Ok(index);
        }

        let (new_synth, gui_handle) = match source {
            crate::midi::SynthSource::SoundFont { path, bank, preset } => {
                let font = Self::load_soundfont(path)?;
                let mut synth = oxisynth::Synth::default();
                synth.set_gain(1.0);
                synth.set_sample_rate(self.sample_rate as f32);
                let font_id = synth.add_font(font, true);
                if *bank != 0 || *preset != 0 {
                    for ch in 0..16 {
                        let _ = synth.select_program(ch, font_id, *bank, *preset);
                    }
                }
                (crate::synth::TrackSynth::SoundFont(synth), None)
            }
            crate::midi::SynthSource::Sfz { path } => {
                let mut sfizz = sfizz_rs::Sfizz::new().map_err(|e| anyhow::anyhow!("{}", e))?;
                sfizz.set_sample_rate(self.sample_rate as f32);
                sfizz.set_samples_per_block(512);
                if sfizz.load_file(path) {
                    (crate::synth::TrackSynth::Sfz(sfizz), None)
                } else {
                    return Err(anyhow::anyhow!("Failed to load SFZ: {}", path));
                }
            }
            crate::midi::SynthSource::ClapPlugin { path } => {
                let (wrapper, handle) =
                    crate::clap_host::ClapPluginWrapper::new(path, self.sample_rate as u32)
                        .map_err(|e| anyhow::anyhow!("{}", e))?;
                (crate::synth::TrackSynth::ClapPlugin(wrapper), Some(handle))
            }
        };

        let mut synths = self.synths.lock().unwrap();
        let index = synths.len();
        synths.push(new_synth);
        self.clap_gui_handles.push(gui_handle);
        self.loaded_synths.insert(source.clone(), index);

        Ok(index)
    }

    // ------------------------------------------------------------------
    // Playback controls
    // ------------------------------------------------------------------

    /// Start playing the given MIDI data from a specified timestamp.
    pub fn play_from(&self, data: MidiData, start_time: f64) -> anyhow::Result<()> {
        let bpm = data.get_bpm();
        *self.current_midi.lock().unwrap() = Some(data.clone());
        let mut seq = self.sequencer.lock().unwrap();
        let mut s_vec = self.synths.lock().unwrap();
        let live_notes = self.live_notes.lock().unwrap();
        seq.silence_sequence_notes(&mut s_vec, &live_notes);
        seq.load(&data);
        if start_time > 0.0 {
            seq.seek(start_time, &mut s_vec, &live_notes);
        }
        // Propagate BPM to CLAP plugins so their transport matches.
        for synth in s_vec.iter_mut() {
            synth.set_tempo(bpm);
        }
        self.paused.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Start playing the given MIDI data from the beginning.
    #[allow(dead_code)]
    pub fn play(&self, data: MidiData) -> anyhow::Result<()> {
        self.play_from(data, 0.0)
    }

    /// Pause playback and silence all notes.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        if let (Ok(mut seq), Ok(mut s_vec), Ok(live_notes)) = (
            self.sequencer.lock(),
            self.synths.lock(),
            self.live_notes.lock(),
        ) {
            seq.silence_sequence_notes(&mut s_vec, &live_notes);
        }
    }

    /// Resume playback after a pause.
    pub fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    /// Returns `true` if the player is currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Set the post-mix master gain used by every audio source.
    pub fn set_global_gain(&self, gain: f32) {
        self.global_gain
            .store(gain.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
    }

    /// Stop playback, reset the sequencer, and silence all notes.
    #[allow(dead_code)]
    pub fn stop(&self) {
        let mut seq = self.sequencer.lock().unwrap();
        let mut s_vec = self.synths.lock().unwrap();
        let live_notes = self.live_notes.lock().unwrap();
        seq.silence_sequence_notes(&mut s_vec, &live_notes);
        seq.reset();
        self.paused.store(true, Ordering::SeqCst);
    }

    /// Gracefully shut down audio before the player is dropped.
    ///
    /// Silences all synths, pauses the sequencer, then waits for the audio
    /// callback to confirm it has output at least one block of silence —
    /// preventing the pop/click that occurs when CPAL drops a stream with
    /// non-zero samples in flight.
    pub fn shutdown(&self) {
        // Reset the ack flag before changing state.
        self.silence_flushed.store(false, Ordering::SeqCst);
        // Silence everything.
        if let Ok(mut s_vec) = self.synths.lock() {
            for synth in s_vec.iter_mut() {
                synth.all_notes_off();
            }
        }
        // Pause the sequencer so the callback only outputs silence.
        self.paused.store(true, Ordering::SeqCst);
        // Wait for the audio callback to confirm a silence block was output.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        while !self.silence_flushed.load(Ordering::SeqCst) {
            if std::time::Instant::now() >= deadline {
                break; // Timeout safeguard — don't hang forever.
            }
            std::hint::spin_loop();
        }
    }

    /// Seek to an arbitrary time (in seconds).
    pub fn seek(&self, time: f64) {
        let mut seq = self.sequencer.lock().unwrap();
        let mut s_vec = self.synths.lock().unwrap();
        let live_notes = self.live_notes.lock().unwrap();
        seq.seek(time, &mut s_vec, &live_notes);
    }

    /// Replace the current MIDI data and seek to `time` without interrupting
    /// playback.  Used for live editing (hot-swap on BPM change or note edit).
    ///
    /// Uses [`load_for_hot_swap`](CustomSequencer::load_for_hot_swap) so that
    /// the subsequent [`seek`](CustomSequencer::seek) can diff active notes
    /// instead of re-triggering everything.
    pub fn hot_swap(&self, data: MidiData, time: f64) -> anyhow::Result<()> {
        let bpm = data.get_bpm();
        let mut seq = self.sequencer.lock().unwrap();
        let mut s_vec = self.synths.lock().unwrap();
        let live_notes = self.live_notes.lock().unwrap();
        seq.load_for_hot_swap(&data);
        seq.seek(time, &mut s_vec, &live_notes);
        // Propagate BPM to CLAP plugins.
        for synth in s_vec.iter_mut() {
            synth.set_tempo(bpm);
        }
        *self.current_midi.lock().unwrap() = Some(data);
        Ok(())
    }

    // ------------------------------------------------------------------
    // Queries
    // ------------------------------------------------------------------

    /// Returns the current playhead position in seconds.
    pub fn get_time(&self) -> f64 {
        let seq = self.sequencer.lock().unwrap();
        seq.playhead_time
    }

    /// Snapshot the playhead and sounding pitches for the visible MIDI track.
    pub fn playback_snapshot(&self, track_id: TrackId) -> (f64, Vec<u8>) {
        let seq = self.sequencer.lock().unwrap();
        (seq.playhead_time, seq.active_pitches_for_track(track_id))
    }

    /// Returns `true` if the player is actively producing audio.
    ///
    /// With looping enabled (the default), this only checks whether playback
    /// is paused — the sequencer will automatically loop back so "end of
    /// sequence" doesn't mean "stopped".
    pub fn is_playing(&self) -> bool {
        let seq = self.sequencer.lock().unwrap();
        let has_content = !seq.events.is_empty()
            || seq.loop_end_time > 0.0
            || seq.linear_mode
            || self.is_metronome_enabled();
        has_content && !self.is_paused()
    }

    /// Enable or disable MIDI recording mode (disables loop wrap while active).
    pub fn set_recording(&self, active: bool) {
        if let Ok(mut seq) = self.sequencer.lock() {
            seq.linear_mode = active;
        }
        self.recording.store(active, Ordering::SeqCst);
    }

    /// Returns `true` if MIDI recording is currently active.
    #[allow(dead_code)]
    pub fn is_recording(&self) -> bool {
        self.recording.load(Ordering::SeqCst)
    }

    /// Enable or disable the metronome click track.
    pub fn set_metronome_enabled(&self, enabled: bool) {
        self.metronome_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Returns `true` if the metronome click track is enabled.
    pub fn is_metronome_enabled(&self) -> bool {
        self.metronome_enabled.load(Ordering::Relaxed)
    }

    /// Take the receiver for audio-timestamped recorded MIDI events.
    pub fn take_recorded_midi_receiver(&mut self) -> Option<Receiver<RecordedMidiEvent>> {
        self.recorded_midi_rx.take()
    }

    /// Returns a list of human-readable names for each synth track.
    pub fn get_synth_names(&self) -> Vec<String> {
        let synths = self.synths.lock().unwrap();
        synths
            .iter()
            .enumerate()
            .map(|(i, s)| format!("Track {} ({})", i, s.backend_label()))
            .collect()
    }

    /// Clone the producer endpoint used by a physical MIDI input connection.
    pub fn live_midi_sender(&self) -> Sender<LiveMidiEvent> {
        self.live_midi_tx.clone()
    }

    // ------------------------------------------------------------------
    // Note preview (live auditioning from piano roll)
    // ------------------------------------------------------------------

    /// Send a preview Note-On to the synth at `synth_index`.
    pub fn preview_note_on(&self, synth_index: usize, channel: u8, pitch: u8, velocity: u8) {
        if let Ok(mut synths) = self.synths.lock() {
            let idx = synth_index % synths.len();
            if let Some(synth) = synths.get_mut(idx) {
                synth.send_midi_event(
                    channel,
                    &crate::midi::MidiEventType::NoteOn { pitch, velocity },
                );
            }
        }
    }

    /// Send a preview Note-Off to the synth at `synth_index`.
    pub fn preview_note_off(&self, synth_index: usize, channel: u8, pitch: u8) {
        if let Ok(mut synths) = self.synths.lock() {
            let idx = synth_index % synths.len();
            if let Some(synth) = synths.get_mut(idx) {
                synth.send_midi_event(channel, &crate::midi::MidiEventType::NoteOff { pitch });
            }
        }
    }

    /// Send a preview Control Change to the synth at `synth_index`.
    pub fn preview_control_change(
        &self,
        synth_index: usize,
        channel: u8,
        controller: u8,
        value: u8,
    ) {
        if let Ok(mut synths) = self.synths.lock() {
            let idx = synth_index % synths.len();
            if let Some(synth) = synths.get_mut(idx) {
                synth.send_midi_event(
                    channel,
                    &crate::midi::MidiEventType::ControlChange { controller, value },
                );
            }
        }
    }

    // ------------------------------------------------------------------
    // Plugin GUI
    // ------------------------------------------------------------------

    /// Whether the given track has a CLAP plugin that supports GUI.
    #[allow(dead_code)]
    pub fn track_supports_gui(&self, track_index: usize) -> bool {
        self.clap_gui_handles
            .get(track_index)
            .is_some_and(|h| h.as_ref().is_some_and(|g| g.supports_gui()))
    }

    /// Open the CLAP plugin GUI for the given track.
    pub fn open_plugin_gui(&mut self, track_index: usize) {
        if let Some(Some(gui)) = self.clap_gui_handles.get_mut(track_index) {
            if let Err(e) = gui.open_gui() {
                eprintln!("Failed to open plugin GUI: {}", e);
            }
        }
    }

    /// Close the CLAP plugin GUI for the given track.
    pub fn close_plugin_gui(&mut self, track_index: usize) {
        if let Some(Some(gui)) = self.clap_gui_handles.get_mut(track_index) {
            gui.close_gui();
        }
    }

    /// Whether the CLAP plugin GUI for the given track is currently open.
    pub fn is_plugin_gui_open(&self, track_index: usize) -> bool {
        self.clap_gui_handles
            .get(track_index)
            .is_some_and(|h| h.as_ref().is_some_and(|g| g.is_gui_open()))
    }

    /// The number of GUI handle slots (one per track).
    pub fn gui_handle_count(&self) -> usize {
        self.clap_gui_handles.len()
    }

    /// Poll all CLAP plugin instances for pending main-thread callbacks.
    ///
    /// Must be called periodically from the GTK main loop (e.g. every 16 ms)
    /// to keep plugin state synchronised.
    pub fn poll_plugin_callbacks(&mut self) {
        for handle in &mut self.clap_gui_handles {
            if let Some(gui) = handle {
                gui.poll_callbacks();
            }
        }
    }

    /// Render the given MIDI data offline at the configured `export_sample_rate`.
    /// Returns `(left_samples, right_samples, sample_rate)`.
    pub fn render_offline(
        &mut self,
        data: &crate::midi::MidiData,
    ) -> anyhow::Result<(Vec<f32>, Vec<f32>, u32)> {
        let rate = self.export_sample_rate;
        self.render_offline_at_rate(data, rate)
    }

    /// Render the given MIDI data offline (faster than real-time) at `target_sample_rate`
    /// with maximum interpolation precision, restoring real-time synth settings afterward.
    pub fn render_offline_at_rate(
        &mut self,
        data: &crate::midi::MidiData,
        target_sample_rate: u32,
    ) -> anyhow::Result<(Vec<f32>, Vec<f32>, u32)> {
        let job = self.prepare_offline_render(data, target_sample_rate)?;
        let (left, right, rate, restore) = job.run(None);
        self.finish_offline_render(restore);
        Ok((left, right, rate))
    }

    /// Prepare a `Send`-safe [`OfflineRenderJob`] on the main thread (configuring
    /// sample rates and clearing live voices/tails) so heavy synthesis can execute
    /// on a background worker thread.
    pub fn prepare_offline_render(
        &mut self,
        data: &crate::midi::MidiData,
        target_sample_rate: u32,
    ) -> anyhow::Result<OfflineRenderJob> {
        self.pause();

        let mut midi = data.clone();
        for track in &mut midi.tracks {
            let has_explicit_source = match &track.synth_source {
                crate::midi::SynthSource::SoundFont { path, .. }
                | crate::midi::SynthSource::ClapPlugin { path }
                | crate::midi::SynthSource::Sfz { path } => !path.is_empty(),
            };
            if has_explicit_source {
                let idx = self.add_or_get_synth(&track.synth_source)?;
                track.synth_index = idx;
            }
        }

        let render_rate = target_sample_rate.clamp(8_000, 96_000) as f64;
        let live_rate = self.sample_rate;
        let bpm = midi.get_bpm();

        let mut seq = self.sequencer.lock().unwrap();
        let mut synths = self.synths.lock().unwrap();
        let live_notes = self.live_notes.lock().unwrap();

        let prev_playhead = seq.playhead_time;
        let prev_linear = seq.linear_mode;

        seq.silence_sequence_notes(&mut synths, &live_notes);
        for (idx, synth) in synths.iter_mut().enumerate() {
            synth.reset_for_offline_render();
            let gui_handle = self.clap_gui_handles.get_mut(idx).and_then(|h| h.as_mut());
            synth.configure_render_quality(gui_handle, render_rate, true);
            synth.set_tempo(bpm);
        }

        let song_duration = crate::sequencer::CustomSequencer::compute_loop_end(&midi);
        let tail_seconds = 1.5;
        let total_frames = ((song_duration + tail_seconds) * render_rate).ceil() as usize;

        Ok(OfflineRenderJob {
            synths: Arc::clone(&self.synths),
            midi,
            render_rate,
            total_frames,
            global_gain: Arc::clone(&self.global_gain),
            restore: OfflineRenderRestore {
                live_rate,
                prev_playhead,
                prev_linear,
            },
        })
    }

    /// Restore real-time DSP settings, sample rates, and sequencer state on the
    /// main thread after [`OfflineRenderJob::run`] completes.
    pub fn finish_offline_render(&mut self, restore: OfflineRenderRestore) {
        let mut seq = self.sequencer.lock().unwrap();
        let mut synths = self.synths.lock().unwrap();

        for (idx, synth) in synths.iter_mut().enumerate() {
            let gui_handle = self.clap_gui_handles.get_mut(idx).and_then(|h| h.as_mut());
            synth.configure_render_quality(gui_handle, restore.live_rate, false);
            synth.reset_for_offline_render();
        }
        if let Some(current) = self.current_midi.lock().unwrap().as_ref() {
            seq.load(current);
            seq.linear_mode = restore.prev_linear;
            seq.playhead_time = restore.prev_playhead;
        }
    }

    // ------------------------------------------------------------------
    // Private helpers
    // ------------------------------------------------------------------

    /// Try loading a SoundFont from a list of candidate paths.
    fn load_soundfont(preferred_path: &str) -> anyhow::Result<SoundFont> {
        let candidates = [
            preferred_path.to_string(),
            "default1.sf2".to_string(),
            "default2.sf2".to_string(),
            "GeneralUser GS.sf2".to_string(),
        ];

        let mut last_error = None;
        for path in &candidates {
            if let Ok(mut file) = File::open(path) {
                match SoundFont::load(&mut file) {
                    Ok(sf) => return Ok(sf),
                    Err(e) => {
                        last_error = Some(anyhow::anyhow!("SoundFont '{}' failed: {:?}", path, e));
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            anyhow::anyhow!("No valid SoundFont found. Tried: {:?}", candidates)
        }))
    }
}
