//! Playback transport, MIDI recording, metronome, BPM hot-swap, preview notes, and plugin GUI.

use gtk::prelude::*;
use gtk4 as gtk;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::autosave::RecordingAutosave;
use crate::midi::MidiData;
use crate::midi_input::{MidiInputManager, RecordedMidiEvent};
use crate::piano_roll::types::EditMode;
use crate::player::Player;
use crate::recorder::MidiRecorder;
use crate::roll_stack::RollStack;

use super::helpers::{TrackUi, apply_midi_input_route, midi_input_target_name};

fn format_recording_banner(midi: &MidiData, active_index: usize, quantize: bool) -> String {
    let target = midi_input_target_name(midi, active_index);
    if quantize {
        format!("● REC → {target} | Quantize")
    } else {
        format!("● REC → {target}")
    }
}

fn is_text_input_focused(window: &gtk::ApplicationWindow) -> bool {
    gtk::prelude::GtkWindowExt::focus(window)
        .is_some_and(|w| w.is::<gtk::Text>() || w.is::<gtk::Editable>())
}

#[allow(clippy::too_many_arguments)]
pub fn wire_playback(
    window: &gtk::ApplicationWindow,
    play_btn: &gtk::Button,
    record_btn: &gtk::ToggleButton,
    pause_btn: &gtk::Button,
    rewind_btn: &gtk::Button,
    metronome_btn: &gtk::ToggleButton,
    quantize_rec_btn: &gtk::ToggleButton,
    plugin_gui_btn: &gtk::Button,
    bpm_spin: &gtk::SpinButton,
    tracks: &TrackUi,
    piano_roll: &RollStack,
    status_bar: &gtk::Label,
    player: Rc<RefCell<Option<Player>>>,
    recorder: Rc<RefCell<MidiRecorder>>,
    autosave: Rc<RefCell<Option<RecordingAutosave>>>,
    recorded_rx: Option<crossbeam_channel::Receiver<RecordedMidiEvent>>,
    is_playing: Rc<RefCell<bool>>,
    midi_manager: Rc<RefCell<Option<MidiInputManager>>>,
    track_dropdown: &gtk::DropDown,
) {
    let recorded_rx = Rc::new(recorded_rx);
    let syncing_record_btn = Rc::new(Cell::new(false));
    let last_autosave = Rc::new(Cell::new(Instant::now()));
    let autosave_dirty = Rc::new(Cell::new(false));

    let finalize_recording: Rc<dyn Fn(bool)> = {
        let pr = piano_roll.clone();
        let tracks = tracks.clone();
        let status_bar = status_bar.clone();
        let player = player.clone();
        let recorder = recorder.clone();
        let autosave = autosave.clone();
        let autosave_dirty = autosave_dirty.clone();
        let recorded_rx = recorded_rx.clone();
        let is_playing = is_playing.clone();

        Rc::new(move |pause_transport: bool| {
            let stop_time = player
                .borrow()
                .as_ref()
                .map(|p| p.get_time())
                .unwrap_or_else(|| pr.get_playhead_time());

            let recorded_count = pr.with_midi_mut(|midi| {
                let mut rec = recorder.borrow_mut();
                if let Some(rx) = recorded_rx.as_ref() {
                    for ev in rx.try_iter() {
                        rec.process_event(midi, ev);
                    }
                }
                rec.stop(midi, stop_time)
            });

            let Some(recorded_count) = recorded_count else {
                recorder
                    .borrow_mut()
                    .stop(&mut MidiData::new_empty(&[]), 0.0);
                if let Some(save) = &*autosave.borrow() {
                    save.finish_recording(None);
                }
                autosave_dirty.set(false);
                if let Some(p) = &*player.borrow() {
                    p.set_recording(false);
                    if pause_transport {
                        p.pause();
                        *is_playing.borrow_mut() = false;
                    }
                }
                pr.set_recording_status(None);
                return;
            };

            let final_snapshot = pr.get_data_clone();
            if let Some(save) = &*autosave.borrow() {
                save.finish_recording(final_snapshot.clone());
            }
            autosave_dirty.set(false);

            pr.redraw_active();
            tracks.refresh_previews();
            pr.set_recording_status(None);

            if let Some(p) = &*player.borrow() {
                p.set_recording(false);
                if let Some(midi) = final_snapshot
                    && let Err(e) = p.hot_swap(midi, stop_time)
                {
                    eprintln!("Failed to sync recorded MIDI data: {e}");
                }
                if pause_transport {
                    p.pause();
                    *is_playing.borrow_mut() = false;
                }
            }

            status_bar.set_text(&format!(
                "[REC] Stopped — recorded {recorded_count} note(s)"
            ));
        })
    };

    // --- Metronome toggle ---
    let player_metro = player.clone();
    let pr_metro = piano_roll.clone();
    metronome_btn.connect_toggled(move |btn| {
        if let Some(p) = &*player_metro.borrow() {
            p.set_metronome_enabled(btn.is_active());
        }
        pr_metro.grab_focus();
    });

    // --- Record Quantize toggle ---
    let recorder_quant = recorder.clone();
    let pr_quant = piano_roll.clone();
    quantize_rec_btn.connect_toggled(move |btn| {
        let enabled = btn.is_active();
        let is_rec = {
            let mut rec = recorder_quant.borrow_mut();
            rec.set_quantize(enabled);
            rec.is_recording()
        };
        if is_rec
            && let Some(banner) = pr_quant
                .with_midi(|midi| format_recording_banner(midi, pr_quant.active_track_index(), enabled))
        {
            pr_quant.set_recording_status(Some(banner));
        }
        pr_quant.grab_focus();
    });

    // --- Record toggle ---
    let pr_rec = piano_roll.clone();
    let player_rec = player.clone();
    let recorder_rec = recorder.clone();
    let autosave_rec = autosave.clone();
    let last_autosave_rec = last_autosave.clone();
    let autosave_dirty_rec = autosave_dirty.clone();
    let recorded_rx_rec = recorded_rx.clone();
    let is_playing_rec = is_playing.clone();
    let midi_manager_rec = midi_manager.clone();
    let quant_btn_rec = quantize_rec_btn.clone();
    let sync_rec_guard = syncing_record_btn.clone();
    let finalize_from_btn = finalize_recording.clone();
    record_btn.connect_toggled(move |btn| {
        if sync_rec_guard.get() {
            return;
        }
        if btn.is_active() {
            // Avoid double-inserting notes via step-entry Put mode.
            if pr_rec.get_edit_mode() == EditMode::Put {
                pr_rec.enter_normal_mode();
            }
            if let Some(rx) = recorded_rx_rec.as_ref() {
                while rx.try_recv().is_ok() {}
            }

            let quantize = quant_btn_rec.is_active();
            {
                let mut rec = recorder_rec.borrow_mut();
                rec.set_quantize(quantize);
                rec.start();
            }
            if let Some(save) = &*autosave_rec.borrow() {
                save.mark_active();
            }
            last_autosave_rec.set(Instant::now());
            autosave_dirty_rec.set(false);

            if let Some(midi) = pr_rec.get_data_clone() {
                let active_idx = pr_rec.active_track_index();
                if let Some(manager) = midi_manager_rec.borrow().as_ref() {
                    apply_midi_input_route(manager, &midi, active_idx);
                }
                let banner = format_recording_banner(&midi, active_idx, quantize);
                pr_rec.set_recording_status(Some(banner));

                if let Some(p) = &*player_rec.borrow() {
                    p.set_recording(true);
                    let target_time = pr_rec.get_playhead_time();
                    if p.is_paused() {
                        if let Err(e) = p.hot_swap(midi, target_time) {
                            eprintln!("Failed to hot-swap on record start: {e}");
                        }
                        p.resume();
                    } else if !p.is_playing()
                        && let Err(e) = p.play_from(midi, target_time)
                    {
                        eprintln!("Failed to start playback for recording: {e}");
                    }
                    // Ensure linear_mode remains active after play_from/hot_swap.
                    p.set_recording(true);
                    *is_playing_rec.borrow_mut() = true;
                }
            }
            pr_rec.grab_focus();
        } else {
            if recorder_rec.borrow().is_recording() {
                finalize_from_btn(true);
            }
            pr_rec.grab_focus();
        }
    });

    // --- BPM change ---
    let pr_bpm = piano_roll.clone();
    let player_bpm = player.clone();
    let is_playing_bpm = is_playing.clone();
    bpm_spin.connect_value_changed(move |spin| {
        let new_bpm = spin.value();
        if let Some(mut midi) = pr_bpm.get_data_clone() {
            if (midi.get_bpm() - new_bpm).abs() < 0.1 {
                return;
            }
            let current_tick = pr_bpm.get_playhead_tick();
            midi.set_bpm(new_bpm);
            pr_bpm.sync_midi_data(midi.clone());
            pr_bpm.set_playhead_tick(current_tick);

            if *is_playing_bpm.borrow()
                && let Some(p) = &*player_bpm.borrow()
            {
                let new_time = midi.tick_to_seconds(current_tick.max(0.0) as u64);
                if let Err(e) = p.hot_swap(midi, new_time) {
                    eprintln!("Failed to hot-swap on BPM change: {}", e);
                }
            }
        }
    });

    // --- Play button ---
    let player_clone = player.clone();
    let is_playing_clone = is_playing.clone();
    let pr_play = piano_roll.clone();
    let rec_btn_play = record_btn.clone();
    let sync_rec_play = syncing_record_btn.clone();
    let finalize_punch_out = finalize_recording.clone();
    play_btn.connect_clicked(move |_| {
        // Clicking Play while recording punches out cleanly and keeps playing.
        if rec_btn_play.is_active() {
            sync_rec_play.set(true);
            rec_btn_play.set_active(false);
            sync_rec_play.set(false);
            finalize_punch_out(false);
            pr_play.grab_focus();
            return;
        }
        if let Some(midi) = pr_play.get_data_clone()
            && let Some(p) = &*player_clone.borrow()
        {
            let target_time = pr_play.get_playhead_time();
            if p.is_paused() {
                if let Err(e) = p.hot_swap(midi, target_time) {
                    eprintln!("Failed to hot-swap on resume: {}", e);
                }
                p.resume();
            } else if !p.is_playing() {
                if let Err(e) = p.play_from(midi, target_time) {
                    eprintln!("Failed to play: {}", e);
                }
            }
            *is_playing_clone.borrow_mut() = true;
        }
        pr_play.grab_focus();
    });

    // --- Pause button ---
    let player_clone_stop = player.clone();
    let is_playing_stop = is_playing.clone();
    let rec_btn_pause = record_btn.clone();
    let pr_pause = piano_roll.clone();
    pause_btn.connect_clicked(move |_| {
        if rec_btn_pause.is_active() {
            rec_btn_pause.set_active(false);
            return;
        }
        if let Some(p) = &*player_clone_stop.borrow() {
            p.pause();
            *is_playing_stop.borrow_mut() = false;
        }
        pr_pause.grab_focus();
    });

    // --- Rewind / Start Over button ---
    let player_clone_rewind = player.clone();
    let is_playing_rewind = is_playing.clone();
    let pr_rewind = piano_roll.clone();
    let rec_btn_rewind = record_btn.clone();
    let sync_rec_rewind = syncing_record_btn.clone();
    let finalize_rewind = finalize_recording.clone();
    rewind_btn.connect_clicked(move |_| {
        if rec_btn_rewind.is_active() {
            sync_rec_rewind.set(true);
            rec_btn_rewind.set_active(false);
            sync_rec_rewind.set(false);
            finalize_rewind(true);
        }
        if let Some(midi) = pr_rewind.get_data_clone()
            && let Some(p) = &*player_clone_rewind.borrow()
        {
            pr_rewind.set_playhead(0.0);
            if let Err(e) = p.play_from(midi, 0.0) {
                eprintln!("Failed to play: {}", e);
            } else {
                *is_playing_rewind.borrow_mut() = true;
            }
        }
        pr_rewind.grab_focus();
    });

    // --- Window-level keyboard shortcuts ---
    let key_ctrl = gtk::EventControllerKey::new();
    let window_key = window.clone();
    let player_key = player.clone();
    let is_playing_key = is_playing.clone();
    let pr_key = piano_roll.clone();
    let rec_btn_key = record_btn.clone();
    key_ctrl.connect_key_pressed(move |_, keyval, _, state| {
        if is_text_input_focused(&window_key) {
            return glib::Propagation::Proceed;
        }
        let has_ctrl_or_alt = state
            .intersects(gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::ALT_MASK);
        if !has_ctrl_or_alt {
            if (keyval == gtk::gdk::Key::r || keyval == gtk::gdk::Key::R)
                && (pr_key.is_normal_mode() || rec_btn_key.is_active())
                && !pr_key.is_typing_keyboard_enabled()
            {
                rec_btn_key.set_active(!rec_btn_key.is_active());
                return glib::Propagation::Stop;
            }
            if (keyval == gtk::gdk::Key::l || keyval == gtk::gdk::Key::L)
                && pr_key.toggle_put_length_quantization()
            {
                pr_key.grab_focus();
                return glib::Propagation::Stop;
            }
            if (keyval == gtk::gdk::Key::p || keyval == gtk::gdk::Key::P)
                && pr_key.is_normal_mode()
                && !rec_btn_key.is_active()
            {
                pr_key.enter_put_mode();
                pr_key.grab_focus();
                return glib::Propagation::Stop;
            }
        }
        if keyval == gtk::gdk::Key::space {
            if rec_btn_key.is_active() {
                rec_btn_key.set_active(false);
                return glib::Propagation::Stop;
            }
            let mut playing = is_playing_key.borrow_mut();
            if let Some(p) = &*player_key.borrow() {
                if p.is_playing() && !p.is_paused() {
                    p.pause();
                    *playing = false;
                } else {
                    let target_time = pr_key.get_playhead_time();
                    if p.is_paused() {
                        if let Some(midi) = pr_key.get_data_clone()
                            && let Err(e) = p.hot_swap(midi, target_time)
                        {
                            eprintln!("Failed to hot-swap on resume: {}", e);
                        }
                        p.resume();
                    } else if let Some(midi) = pr_key.get_data_clone()
                        && let Err(e) = p.play_from(midi, target_time)
                    {
                        eprintln!("Failed to play: {}", e);
                    }
                    *playing = true;
                }
            }
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(key_ctrl);

    // --- 16ms UI & live-recording poll timer ---
    const AUTOSAVE_INTERVAL: Duration = Duration::from_secs(15);
    let pr_timer = piano_roll.clone();
    let player_timer = player.clone();
    let recorder_timer = recorder.clone();
    let autosave_timer = autosave.clone();
    let last_autosave_timer = last_autosave;
    let autosave_dirty_timer = autosave_dirty;
    let recorded_rx_timer = recorded_rx.clone();
    let is_playing_timer = is_playing.clone();
    glib::timeout_add_local(Duration::from_millis(16), move || {
        let is_rec = recorder_timer.borrow().is_recording();
        if is_rec {
            let playhead_time = player_timer
                .borrow()
                .as_ref()
                .map(|p| p.get_time())
                .unwrap_or_else(|| pr_timer.get_playhead_time());

            let modified = pr_timer
                .with_midi_mut(|midi| {
                    let mut changed = false;
                    let mut rec = recorder_timer.borrow_mut();
                    if let Some(rx) = recorded_rx_timer.as_ref() {
                        for ev in rx.try_iter() {
                            if rec.process_event(midi, ev) {
                                changed = true;
                            }
                        }
                    }
                    if rec.advance_playhead(midi, playhead_time) {
                        changed = true;
                    }
                    changed
                })
                .unwrap_or(false);
            if modified {
                autosave_dirty_timer.set(true);
                pr_timer.redraw_active();
            }

            if autosave_dirty_timer.get()
                && last_autosave_timer.get().elapsed() >= AUTOSAVE_INTERVAL
                && let Some(snapshot) = pr_timer.get_data_clone()
                && let Some(save) = &*autosave_timer.borrow()
            {
                save.save_snapshot(snapshot);
                autosave_dirty_timer.set(false);
                last_autosave_timer.set(Instant::now());
            }
        }

        if *is_playing_timer.borrow() {
            if let Some(p) = &*player_timer.borrow() {
                if p.is_playing() {
                    let Some(track_id) = pr_timer.active_track_id() else {
                        return glib::ControlFlow::Continue;
                    };
                    let (time, active_pitches) = p.playback_snapshot(track_id);
                    pr_timer.set_playhead(time);
                    pr_timer.set_playback_active_pitches(active_pitches);
                } else {
                    *is_playing_timer.borrow_mut() = false;
                    pr_timer.set_playback_active_pitches([]);
                }
            }
        } else {
            pr_timer.set_playback_active_pitches([]);
        }
        glib::ControlFlow::Continue
    });

    // --- Seek handler ---
    let player_seek = player.clone();
    let recorder_seek = recorder.clone();
    let recorded_rx_seek = recorded_rx;
    let pr_seek = piano_roll.clone();
    piano_roll.connect_seek(move |time| {
        if recorder_seek.borrow().is_recording() {
            let pre_seek_time = player_seek
                .borrow()
                .as_ref()
                .map(|p| p.get_time())
                .unwrap_or(time);
            let changed = pr_seek
                .with_midi_mut(|midi| {
                    let mut changed = false;
                    let mut rec = recorder_seek.borrow_mut();
                    if let Some(rx) = recorded_rx_seek.as_ref() {
                        for ev in rx.try_iter() {
                            if rec.process_event(midi, ev) {
                                changed = true;
                            }
                        }
                    }
                    if rec.flush_open_at(midi, pre_seek_time) {
                        changed = true;
                    }
                    changed
                })
                .unwrap_or(false);
            if changed {
                pr_seek.redraw_active();
            }
        }
        if let Some(p) = &*player_seek.borrow() {
            p.seek(time);
        }
    });

    // --- Data changed handler ---
    let player_data_changed = player.clone();
    let pr_data_changed = piano_roll.clone();
    let is_playing_changed = is_playing;
    let recorder_data_changed = recorder;
    let midi_manager_data_changed = midi_manager.clone();
    piano_roll.connect_data_changed(move || {
        pr_data_changed.with_midi(|midi| {
            let active_idx = pr_data_changed.active_track_index();
            if let Some(manager) = midi_manager_data_changed.borrow().as_ref() {
                apply_midi_input_route(manager, midi, active_idx);
            }
            let (is_rec, quant) = {
                let rec = recorder_data_changed.borrow();
                (rec.is_recording(), rec.quantize())
            };
            if is_rec {
                let banner = format_recording_banner(midi, active_idx, quant);
                pr_data_changed.set_recording_status(Some(banner));
            }
        });
        if *is_playing_changed.borrow()
            && let Some(p) = &*player_data_changed.borrow()
            && let Some(midi) = pr_data_changed.get_data_clone()
        {
            let current_time = p.get_time();
            if let Err(e) = p.hot_swap(midi, current_time) {
                eprintln!("Failed to hot-swap: {}", e);
            }
        }
    });

    // --- Preview handlers ---
    let player_preview_on = player.clone();
    piano_roll.connect_preview_note_on(move |synth_index, pitch, vel, channel| {
        if let Some(p) = &*player_preview_on.borrow() {
            p.preview_note_on(synth_index, channel, pitch, vel);
        }
    });

    let player_preview_off = player.clone();
    piano_roll.connect_preview_note_off(move |synth_index, pitch, channel| {
        if let Some(p) = &*player_preview_off.borrow() {
            p.preview_note_off(synth_index, channel, pitch);
        }
    });

    let player_preview_cc = player.clone();
    piano_roll.connect_preview_control_change(move |synth_index, channel, controller, value| {
        if let Some(p) = &*player_preview_cc.borrow() {
            p.preview_control_change(synth_index, channel, controller, value);
        }
    });

    // --- Plugin GUI ---
    let player_gui = player.clone();
    let track_dropdown_gui = track_dropdown.clone();
    let piano_roll_gui = piano_roll.clone();
    plugin_gui_btn.connect_clicked(move |_btn| {
        let track = track_dropdown_gui.selected() as usize;
        let synth_index = piano_roll_gui.track_synth_index(track);
        if let Some(p) = &mut *player_gui.borrow_mut() {
            if p.is_plugin_gui_open(synth_index) {
                p.close_plugin_gui(synth_index);
            } else {
                p.open_plugin_gui(synth_index);
            }
        }
    });

    // --- Window shutdown ---
    let player_shutdown = player.clone();
    let midi_manager_shutdown = midi_manager;
    let rec_btn_shutdown = record_btn.clone();
    let autosave_shutdown = autosave;
    window.connect_close_request(move |_| {
        if rec_btn_shutdown.is_active() {
            rec_btn_shutdown.set_active(false);
        }
        *autosave_shutdown.borrow_mut() = None;
        if let Some(manager) = midi_manager_shutdown.borrow_mut().as_mut() {
            manager.disconnect();
        }
        if let Some(p) = &mut *player_shutdown.borrow_mut() {
            for i in 0..p.gui_handle_count() {
                p.close_plugin_gui(i);
            }
            p.shutdown();
        }
        *player_shutdown.borrow_mut() = None;
        glib::Propagation::Proceed
    });

    let player_poll = player;
    glib::timeout_add_local(Duration::from_millis(16), move || {
        if let Some(p) = &mut *player_poll.borrow_mut() {
            p.poll_plugin_callbacks();
        }
        glib::ControlFlow::Continue
    });
}
