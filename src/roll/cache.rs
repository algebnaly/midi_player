//! Per-track render acceleration cache for large (multi-decade/hour-long) rolls.
//!
//! Caches a block-indexed view of notes and precomputed sustain pedal intervals
//! keyed by `(track.revision, notes.len(), control_events.len())`, allowing the
//! 60 FPS GTK draw pass to visit only elements overlapping the current viewport.

use crate::midi::{MidiData, Note, PedalInterval, TrackData};

const NOTE_BLOCK_SIZE: usize = 64;

#[derive(Debug, Default, Clone)]
pub struct NoteBlockIndex {
    /// Sorted by `start_tick`: `(start_tick, end_tick, original_note_index)`.
    entries: Vec<(u64, u64, usize)>,
    /// Maximum `end_tick` within each 64-entry slice.
    block_max_end: Vec<u64>,
}

impl NoteBlockIndex {
    pub fn build(notes: &[Note]) -> Self {
        let mut entries: Vec<(u64, u64, usize)> = notes
            .iter()
            .enumerate()
            .map(|(idx, n)| (n.start_tick, n.end_tick, idx))
            .collect();

        let is_sorted = entries.windows(2).all(|w| w[0].0 <= w[1].0);
        if !is_sorted {
            entries.sort_unstable_by_key(|&(start, _, _)| start);
        }

        let mut block_max_end = Vec::with_capacity(entries.len().div_ceil(NOTE_BLOCK_SIZE));
        for chunk in entries.chunks(NOTE_BLOCK_SIZE) {
            let max_end = chunk.iter().map(|&(_, end, _)| end).max().unwrap_or(0);
            block_max_end.push(max_end);
        }

        Self {
            entries,
            block_max_end,
        }
    }

    pub fn for_each_visible(&self, vis_start: u64, vis_end: u64, mut f: impl FnMut(usize)) {
        if self.entries.is_empty() || vis_end < vis_start {
            return;
        }
        let limit = self.entries.partition_point(|&(start, _, _)| start <= vis_end);
        let mut offset = 0;
        let mut block_idx = 0;
        while offset < limit {
            let block_end = (offset + NOTE_BLOCK_SIZE).min(limit);
            if self.block_max_end[block_idx] >= vis_start {
                for &(_, end_tick, note_idx) in &self.entries[offset..block_end] {
                    if end_tick >= vis_start {
                        f(note_idx);
                    }
                }
            }
            offset = block_end;
            block_idx += 1;
        }
    }
}

#[derive(Debug, Clone)]
struct TrackCacheEntry {
    initialized: bool,
    revision: u64,
    note_len: usize,
    ctrl_len: usize,
    notes: NoteBlockIndex,
    pedals: Vec<PedalInterval>,
}

impl Default for TrackCacheEntry {
    fn default() -> Self {
        Self {
            initialized: false,
            revision: 0,
            note_len: 0,
            ctrl_len: 0,
            notes: NoteBlockIndex::default(),
            pedals: Vec::new(),
        }
    }
}

impl TrackCacheEntry {
    fn sync_if_stale(&mut self, track: &TrackData) {
        if self.initialized
            && self.revision == track.revision
            && self.note_len == track.notes.len()
            && self.ctrl_len == track.control_events.len()
        {
            return;
        }
        self.notes = NoteBlockIndex::build(&track.notes);
        self.pedals = track.pedal_intervals();
        self.revision = track.revision;
        self.note_len = track.notes.len();
        self.ctrl_len = track.control_events.len();
        self.initialized = true;
    }
}

#[derive(Debug, Default, Clone)]
pub struct RollRenderCache {
    tracks: Vec<TrackCacheEntry>,
}

impl RollRenderCache {
    fn ensure_track(&mut self, midi: &MidiData, track_idx: usize) -> Option<&TrackCacheEntry> {
        if self.tracks.len() != midi.tracks.len() {
            self.tracks.resize_with(midi.tracks.len(), Default::default);
        }
        let track = midi.tracks.get(track_idx)?;
        let entry = &mut self.tracks[track_idx];
        entry.sync_if_stale(track);
        Some(entry)
    }

    pub fn for_each_visible_note(
        &mut self,
        midi: &MidiData,
        track_idx: usize,
        vis_start: u64,
        vis_end: u64,
        f: impl FnMut(usize),
    ) {
        if let Some(entry) = self.ensure_track(midi, track_idx) {
            entry.notes.for_each_visible(vis_start, vis_end, f);
        }
    }

    pub fn for_each_visible_pedal(
        &mut self,
        midi: &MidiData,
        track_idx: usize,
        vis_start: u64,
        vis_end: u64,
        mut f: impl FnMut(&PedalInterval),
    ) {
        if let Some(entry) = self.ensure_track(midi, track_idx) {
            let first = entry.pedals.partition_point(|i| i.end_tick < vis_start);
            for interval in &entry.pedals[first..] {
                if interval.start_tick > vis_end {
                    break;
                }
                f(interval);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::midi::{MidiData, Note};

    fn make_note(pitch: u8, start: u64, end: u64) -> Note {
        Note {
            pitch,
            velocity: 100,
            start_tick: start,
            end_tick: end,
            channel: 0,
        }
    }

    #[test]
    fn block_index_handles_unsorted_and_long_spanning_notes() {
        let mut notes = Vec::new();
        // 200 sequential short notes covering [0..20000]
        for i in 0..200u64 {
            notes.push(make_note(60, i * 100, i * 100 + 50));
        }
        // Long spanning note pushed out-of-order at the end [500..15000]
        notes.push(make_note(72, 500, 15_000));
        let long_idx = notes.len() - 1;

        let idx = NoteBlockIndex::build(&notes);
        let mut visible = Vec::new();
        idx.for_each_visible(10_000, 10_250, |i| visible.push(i));

        assert!(visible.contains(&long_idx));
        assert!(visible.contains(&100)); // [10000..10050]
        assert!(visible.contains(&101)); // [10100..10150]
        assert!(visible.contains(&102)); // [10200..10250]
        assert!(!visible.contains(&99)); // [9900..9950]
        assert!(!visible.contains(&103)); // [10300..10350]
    }

    #[test]
    fn render_cache_binary_searches_visible_pedals_and_invalidates_on_touch() {
        let mut midi = MidiData::new_empty(&["Piano".into()]);
        midi.tracks[0].set_pedal_interval(100, 400, 0);
        midi.tracks[0].set_pedal_interval(1000, 1500, 0);
        midi.tracks[0].set_pedal_interval(5000, 5500, 0);

        let mut cache = RollRenderCache::default();
        let mut hit = Vec::new();
        cache.for_each_visible_pedal(&midi, 0, 900, 1200, |p| {
            hit.push((p.start_tick, p.end_tick));
        });
        assert_eq!(hit, vec![(1000, 1500)]);

        // Mutate and touch -> cache invalidates and returns updated pedal
        midi.tracks[0].set_pedal_interval(1100, 1600, 0);
        hit.clear();
        cache.for_each_visible_pedal(&midi, 0, 900, 1700, |p| {
            hit.push((p.start_tick, p.end_tick));
        });
        assert_eq!(hit, vec![(1000, 1600)]);
    }
}
