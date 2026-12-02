//! Background crash-recovery autosave for long MIDI recording sessions.
//!
//! Snapshots are serialized and atomically written on a dedicated worker thread
//! so periodic backups never block the GTK UI or real-time audio callback.

use crate::midi::MidiData;
use crate::project::{PROJECT_EXTENSION, ProjectFile};
use crossbeam_channel::{Sender, unbounded};
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

const AUTOSAVE_FILENAME: &str = "recording_autosave";
const ACTIVE_MARKER_FILENAME: &str = ".recording_active";

enum AutosaveCmd {
    MarkActive,
    Snapshot(MidiData),
    Finish(Option<MidiData>),
    Shutdown,
}

pub struct RecordingAutosave {
    tx: Option<Sender<AutosaveCmd>>,
    worker: Option<JoinHandle<()>>,
}

impl RecordingAutosave {
    pub fn default_dir() -> PathBuf {
        dirs::data_local_dir()
            .or_else(dirs::cache_dir)
            .unwrap_or_else(std::env::temp_dir)
            .join("midi_player")
            .join("autosave")
    }

    pub fn backup_file_in(dir: &Path) -> PathBuf {
        dir.join(format!("{AUTOSAVE_FILENAME}.{PROJECT_EXTENSION}"))
    }

    pub fn active_marker_in(dir: &Path) -> PathBuf {
        dir.join(ACTIVE_MARKER_FILENAME)
    }

    /// Return the path to an autosaved project if a prior recording session did
    /// not stop cleanly (e.g. crash or power loss).
    pub fn unclean_recovery_file() -> Option<PathBuf> {
        Self::unclean_recovery_file_in(&Self::default_dir())
    }

    pub fn unclean_recovery_file_in(dir: &Path) -> Option<PathBuf> {
        let marker = Self::active_marker_in(dir);
        let backup = Self::backup_file_in(dir);
        if marker.exists() && backup.exists() {
            Some(backup)
        } else {
            None
        }
    }

    pub fn clear_active_marker() {
        Self::clear_active_marker_in(&Self::default_dir());
    }

    pub fn clear_active_marker_in(dir: &Path) {
        let _ = std::fs::remove_file(Self::active_marker_in(dir));
    }

    pub fn new() -> Self {
        Self::with_dir(Self::default_dir())
    }

    pub fn with_dir(dir: PathBuf) -> Self {
        let (tx, rx) = unbounded::<AutosaveCmd>();
        let worker_dir = dir.clone();
        let worker = std::thread::spawn(move || {
            while let Ok(first) = rx.recv() {
                let mut mark_active = false;
                let mut latest_snapshot: Option<MidiData> = None;
                let mut finish_cmd: Option<Option<MidiData>> = None;
                let mut shutdown_after = false;

                let mut process_cmd = |cmd: AutosaveCmd| match cmd {
                    AutosaveCmd::MarkActive => {
                        mark_active = true;
                        finish_cmd = None;
                    }
                    AutosaveCmd::Snapshot(midi) => {
                        if finish_cmd.is_none() {
                            latest_snapshot = Some(midi);
                        }
                    }
                    AutosaveCmd::Finish(final_midi) => {
                        latest_snapshot = None;
                        finish_cmd = Some(final_midi);
                    }
                    AutosaveCmd::Shutdown => shutdown_after = true,
                };

                process_cmd(first);
                while let Ok(next) = rx.try_recv() {
                    process_cmd(next);
                }

                if mark_active {
                    let _ = write_active_marker(&worker_dir);
                }
                if let Some(midi) = latest_snapshot
                    && let Err(err) = write_project_atomic(&worker_dir, &midi)
                {
                    eprintln!("Autosave snapshot failed: {err}");
                }
                if let Some(maybe_midi) = finish_cmd {
                    if let Some(midi) = maybe_midi
                        && let Err(err) = write_project_atomic(&worker_dir, &midi)
                    {
                        eprintln!("Final autosave failed: {err}");
                    }
                    Self::clear_active_marker_in(&worker_dir);
                }
                if shutdown_after {
                    break;
                }
            }
        });

        Self {
            tx: Some(tx),
            worker: Some(worker),
        }
    }

    pub fn mark_active(&self) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(AutosaveCmd::MarkActive);
        }
    }

    pub fn save_snapshot(&self, midi: MidiData) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(AutosaveCmd::Snapshot(midi));
        }
    }

    pub fn finish_recording(&self, final_midi: Option<MidiData>) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(AutosaveCmd::Finish(final_midi));
        }
    }

    pub fn shutdown(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(AutosaveCmd::Shutdown);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Default for RecordingAutosave {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for RecordingAutosave {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn write_active_marker(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(RecordingAutosave::active_marker_in(dir), b"1")
}

fn write_project_atomic(dir: &Path, midi: &MidiData) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    let target = RecordingAutosave::backup_file_in(dir);
    let tmp = dir.join(format!("{AUTOSAVE_FILENAME}.{PROJECT_EXTENSION}.tmp"));
    let project = ProjectFile::new(midi.clone());
    let encoded = toml::to_string(&project)?;
    std::fs::write(&tmp, encoded)?;
    std::fs::rename(&tmp, &target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::midi::Note;

    #[test]
    fn autosave_writes_atomically_and_tracks_active_crash_marker() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "midi_player_autosave_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let mut midi = MidiData::new_empty(&["Piano".into()]);
        midi.tracks[0].notes.push(Note {
            pitch: 60,
            velocity: 96,
            start_tick: 0,
            end_tick: 480,
            channel: 0,
        });

        // Simulate crash before clean stop: active marker remains with snapshot.
        {
            let autosave = RecordingAutosave::with_dir(tmp_dir.clone());
            autosave.mark_active();
            autosave.save_snapshot(midi.clone());
        }

        let recovery = RecordingAutosave::unclean_recovery_file_in(&tmp_dir)
            .expect("expected unclean backup path while marker exists");
        let loaded = ProjectFile::load(&recovery).unwrap();
        assert_eq!(loaded.midi.tracks[0].notes.len(), 1);
        assert_eq!(loaded.midi.tracks[0].notes[0].pitch, 60);

        // Clean stop removes active marker while preserving last backup file.
        {
            let autosave = RecordingAutosave::with_dir(tmp_dir.clone());
            autosave.finish_recording(Some(midi));
        }
        assert!(RecordingAutosave::unclean_recovery_file_in(&tmp_dir).is_none());
        assert!(RecordingAutosave::backup_file_in(&tmp_dir).exists());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
