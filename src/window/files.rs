//! Open / save / export and command-line project loading.

use gtk::prelude::*;
use gtk4 as gtk;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::audio_export::{
    WavBitDepth, export_mp3, export_wav_with_depth, normalize_mp3_sample_rate,
};
use crate::midi::{MidiData, TrackMode};
use crate::player::{OfflineRenderRestore, Player};
use crate::project::{PROJECT_EXTENSION, ProjectFile};

use super::helpers::TrackUi;

#[derive(Clone, Copy)]
enum AudioExportFormat {
    Wav(WavBitDepth),
    Mp3,
}

impl AudioExportFormat {
    fn tag(self) -> &'static str {
        match self {
            Self::Wav(_) => "WAV",
            Self::Mp3 => "MP3",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Wav(_) => "wav",
            Self::Mp3 => "mp3",
        }
    }

    fn detail_label(self) -> &'static str {
        match self {
            Self::Wav(depth) => depth.label(),
            Self::Mp3 => "320 kbps",
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn start_background_audio_export(
    path: PathBuf,
    midi: MidiData,
    format: AudioExportFormat,
    sample_rate: u32,
    player_cell: Rc<RefCell<Option<Player>>>,
    export_busy: Rc<Cell<bool>>,
    export_wav_btn: gtk::Button,
    export_mp3_btn: gtk::Button,
    open_btn: gtk::Button,
    status_bar: gtk::Label,
) {
    if export_busy.get() {
        status_bar.set_text("[Export] Another export is already running");
        return;
    }

    let prepared = {
        let mut p_ref = player_cell.borrow_mut();
        let Some(player) = p_ref.as_mut() else {
            status_bar.set_text("[Export] Audio backend unavailable");
            return;
        };
        player.prepare_offline_render(&midi, sample_rate)
    };

    let job = match prepared {
        Ok(job) => job,
        Err(err) => {
            eprintln!("Failed to prepare offline render: {err}");
            status_bar.set_text(&format!("[Export] Failed: {err}"));
            return;
        }
    };

    let total_frames = job.total_frames().max(1);
    let progress = Arc::new(AtomicUsize::new(0));
    let worker_progress = Arc::clone(&progress);
    let (done_tx, done_rx) =
        crossbeam_channel::bounded::<(OfflineRenderRestore, Result<(), String>, u32)>(1);

    export_busy.set(true);
    export_wav_btn.set_sensitive(false);
    export_mp3_btn.set_sensitive(false);
    open_btn.set_sensitive(false);
    status_bar.set_text(&format!("[Export] Rendering {} (0%)...", format.tag()));
    println!(
        "Rendering {} audio offline ({} Hz, {})...",
        format.tag(),
        sample_rate,
        format.detail_label()
    );

    let export_path = path.clone();
    std::thread::spawn(move || {
        let (left, right, rendered_rate, restore) = job.run(Some(&worker_progress));
        let write_result = match format {
            AudioExportFormat::Wav(depth) => {
                export_wav_with_depth(&export_path, &left, &right, rendered_rate, depth)
                    .map_err(|e| e.to_string())
            }
            AudioExportFormat::Mp3 => {
                export_mp3(&export_path, &left, &right, rendered_rate).map_err(|e| e.to_string())
            }
        };
        let _ = done_tx.send((restore, write_result, rendered_rate));
    });

    glib::timeout_add_local(Duration::from_millis(100), move || {
        match done_rx.try_recv() {
            Ok((restore, result, rendered_rate)) => {
                if let Some(player) = player_cell.borrow_mut().as_mut() {
                    player.finish_offline_render(restore);
                }
                export_busy.set(false);
                export_wav_btn.set_sensitive(true);
                export_mp3_btn.set_sensitive(true);
                open_btn.set_sensitive(true);

                match result {
                    Ok(()) => {
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("output");
                        println!(
                            "✅ Successfully exported {} ({} Hz, {}): {}",
                            format.tag(),
                            rendered_rate,
                            format.detail_label(),
                            path.display()
                        );
                        status_bar.set_text(&format!(
                            "[Export] Saved {} ({} Hz, {})",
                            name,
                            rendered_rate,
                            format.detail_label()
                        ));
                    }
                    Err(err) => {
                        eprintln!("Failed to export {}: {err}", format.tag());
                        status_bar.set_text(&format!("[Export] {} failed: {err}", format.tag()));
                    }
                }
                glib::ControlFlow::Break
            }
            Err(crossbeam_channel::TryRecvError::Empty) => {
                let done = progress.load(Ordering::Relaxed);
                let pct = ((done.saturating_mul(100)) / total_frames).min(99);
                status_bar.set_text(&format!("[Export] Rendering {} ({pct}%)...", format.tag()));
                glib::ControlFlow::Continue
            }
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                export_busy.set(false);
                export_wav_btn.set_sensitive(true);
                export_mp3_btn.set_sensitive(true);
                open_btn.set_sensitive(true);
                status_bar.set_text("[Export] Background worker disconnected unexpectedly");
                glib::ControlFlow::Break
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub fn wire_file_actions(
    window: &gtk::ApplicationWindow,
    open_btn: &gtk::Button,
    save_btn: &gtk::Button,
    save_project_btn: &gtk::Button,
    export_wav_btn: &gtk::Button,
    export_mp3_btn: &gtk::Button,
    record_btn: &gtk::ToggleButton,
    tracks: &TrackUi,
    bpm_spin: &gtk::SpinButton,
    status_bar: &gtk::Label,
    current_midi_path: Rc<RefCell<Option<String>>>,
    player: Rc<RefCell<Option<Player>>>,
    def_sf2: String,
    def_drum_sf2: String,
    export_sample_rate: u32,
    export_wav_bits: u16,
) {
    let window_clone = window.clone();
    let current_midi_clone = current_midi_path;
    let tracks_open = tracks.clone();
    let bpm_spin_open = bpm_spin.clone();
    let player_open = player.clone();
    let rec_btn_open = record_btn.clone();
    open_btn.connect_clicked(move |_| {
        if rec_btn_open.is_active() {
            rec_btn_open.set_active(false);
        }
        let dialog = gtk::FileDialog::new();
        let window = window_clone.clone();
        let midi_path = current_midi_clone.clone();
        let tracks = tracks_open.clone();
        let bpm_spin_inner = bpm_spin_open.clone();
        let def_sf2 = def_sf2.clone();
        let def_drum_sf2 = def_drum_sf2.clone();
        let p_open = player_open.clone();

        dialog.open(Some(&window), None::<&gtk::gio::Cancellable>, move |res| {
            if let Ok(file) = res {
                let path = file.path().unwrap();
                let path_str = path.to_string_lossy().to_string();
                *midi_path.borrow_mut() = Some(path_str.clone());

                let is_project = path
                    .extension()
                    .is_some_and(|extension| extension == PROJECT_EXTENSION);
                let loaded = if is_project {
                    ProjectFile::load(&path).map(|project| project.midi)
                } else {
                    MidiData::load(&path_str)
                };
                match loaded {
                    Ok(mut data) => {
                        if let Some(p) = &mut *p_open.borrow_mut() {
                            for track in &mut data.tracks {
                                let is_drum = matches!(&track.mode, TrackMode::Drum(_));
                                if !is_project {
                                    let initial_preset = match &track.synth_source {
                                        crate::midi::SynthSource::SoundFont { preset, .. } => {
                                            *preset
                                        }
                                        _ => 0,
                                    };
                                    track.synth_source = if is_drum && !def_drum_sf2.is_empty() {
                                        crate::midi::SynthSource::SoundFont {
                                            path: def_drum_sf2.clone(),
                                            bank: 0,
                                            preset: 0,
                                        }
                                    } else {
                                        crate::midi::SynthSource::SoundFont {
                                            path: def_sf2.clone(),
                                            bank: 0,
                                            preset: initial_preset,
                                        }
                                    };
                                }

                                match p.add_or_get_synth(&track.synth_source) {
                                    Ok(idx) => track.synth_index = idx,
                                    Err(e) => eprintln!("Failed to load synth for track: {}", e),
                                }
                            }
                        }
                        let bpm = data.get_bpm();
                        let first_track = data.tracks[0].id;
                        bpm_spin_inner.set_value(bpm);
                        tracks.install(data, first_track, true);
                        tracks.roll.set_playhead(0.0);
                    }
                    Err(e) => eprintln!("Failed to load midi: {}", e),
                }
            }
        });
    });

    let tracks_save = tracks.clone();
    let window_save = window.clone();
    save_btn.connect_clicked(move |_| {
        if let Some(midi) = tracks_save.roll.get_data_clone() {
            let dialog = gtk::FileDialog::new();
            let window = window_save.clone();
            dialog.save(Some(&window), None::<&gtk::gio::Cancellable>, move |res| {
                if let Ok(file) = res
                    && let Some(path) = file.path()
                {
                    let path_str = path.to_string_lossy().to_string();
                    if let Err(e) = midi.export_to_file(&path_str) {
                        eprintln!("Failed to export: {}", e);
                    }
                }
            });
        }
    });

    let tracks_save_project = tracks.clone();
    let window_save_project = window.clone();
    save_project_btn.connect_clicked(move |_| {
        let Some(midi) = tracks_save_project.roll.get_data_clone() else {
            return;
        };
        let dialog = gtk::FileDialog::new();
        let window = window_save_project.clone();
        dialog.save(Some(&window), None::<&gtk::gio::Cancellable>, move |res| {
            if let Ok(file) = res
                && let Some(mut path) = file.path()
            {
                if path
                    .extension()
                    .is_none_or(|extension| extension != PROJECT_EXTENSION)
                {
                    path.set_extension(PROJECT_EXTENSION);
                }
                if let Err(err) = ProjectFile::new(midi).save(&path) {
                    eprintln!("Failed to save project: {err}");
                }
            }
        });
    });

    let export_busy = Rc::new(Cell::new(false));
    let wav_bit_depth = WavBitDepth::from_bits(export_wav_bits);
    let mp3_sample_rate = normalize_mp3_sample_rate(export_sample_rate);

    let export_targets = [
        (
            export_wav_btn,
            "Export Audio (WAV)",
            "output.wav",
            AudioExportFormat::Wav(wav_bit_depth),
            export_sample_rate,
        ),
        (
            export_mp3_btn,
            "Export Audio (MP3)",
            "output.mp3",
            AudioExportFormat::Mp3,
            mp3_sample_rate,
        ),
    ];

    for (btn, dialog_title, default_name, format, rate) in export_targets {
        let tracks_exp = tracks.clone();
        let window_exp = window.clone();
        let player_exp = player.clone();
        let rec_btn_exp = record_btn.clone();
        let export_busy_exp = export_busy.clone();
        let wav_btn_exp = export_wav_btn.clone();
        let mp3_btn_exp = export_mp3_btn.clone();
        let open_btn_exp = open_btn.clone();
        let status_exp = status_bar.clone();
        btn.connect_clicked(move |_| {
            if export_busy_exp.get() {
                status_exp.set_text("[Export] Export already in progress");
                return;
            }
            if rec_btn_exp.is_active() {
                rec_btn_exp.set_active(false);
            }
            let Some(midi) = tracks_exp.roll.get_data_clone() else {
                return;
            };
            let dialog = gtk::FileDialog::new();
            dialog.set_title(dialog_title);
            dialog.set_initial_name(Some(default_name));
            let window = window_exp.clone();
            let p_cell = player_exp.clone();
            let busy = export_busy_exp.clone();
            let wav_b = wav_btn_exp.clone();
            let mp3_b = mp3_btn_exp.clone();
            let open_b = open_btn_exp.clone();
            let status = status_exp.clone();
            dialog.save(Some(&window), None::<&gtk::gio::Cancellable>, move |res| {
                if let Ok(file) = res
                    && let Some(mut path) = file.path()
                {
                    let ext = format.extension();
                    if path.extension().is_none_or(|e| e != ext) {
                        path.set_extension(ext);
                    }
                    start_background_audio_export(
                        path, midi, format, rate, p_cell, busy, wav_b, mp3_b, open_b, status,
                    );
                }
            });
        });
    }
}

pub fn load_initial_project(
    path_str: String,
    current_midi_path: &Rc<RefCell<Option<String>>>,
    player: &Rc<RefCell<Option<Player>>>,
    bpm_spin: &gtk::SpinButton,
    tracks: &TrackUi,
) {
    let path = std::path::Path::new(&path_str);
    if !path.extension().is_some_and(|ext| ext == PROJECT_EXTENSION) {
        eprintln!("Command line loading only supports project files (.midiproj)");
        return;
    }

    *current_midi_path.borrow_mut() = Some(path_str.clone());
    match ProjectFile::load(path) {
        Ok(project) => {
            let mut data = project.midi;
            if let Some(p) = &mut *player.borrow_mut() {
                for track in &mut data.tracks {
                    match p.add_or_get_synth(&track.synth_source) {
                        Ok(idx) => track.synth_index = idx,
                        Err(e) => eprintln!("Failed to load synth for track: {}", e),
                    }
                }
            }
            let bpm = data.get_bpm();
            let first_track = data
                .tracks
                .first()
                .map(|t| t.id)
                .unwrap_or_else(|| crate::midi::TrackId(1));
            bpm_spin.set_value(bpm);
            tracks.install(data, first_track, true);
            tracks.roll.set_playhead(0.0);
        }
        Err(e) => eprintln!("Failed to load initial file {}: {}", path_str, e),
    }
}
