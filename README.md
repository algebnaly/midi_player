# Rust MIDI Player & Editor

A GTK4-based MIDI piano-roll editor with multi-track playback support for both
SoundFont (`.sf2`) and CLAP plugin (`.clap`) synthesizers.

## Architecture

```
src/
├── main.rs              # Application entry point
├── config.rs            # User configuration (~/.config/midi_player/)
├── window.rs            # GTK4 window construction & event wiring
├── piano_roll.rs        # Custom piano-roll widget (GObject subclass)
├── player.rs            # High-level playback controller (facade)
├── audio_engine.rs      # CPAL device discovery & audio stream
├── sequencer.rs         # Sample-accurate MIDI event scheduler (auto-loop)
├── synth/               # Synthesizer abstraction layer
│   └── mod.rs           #   TrackSynth enum (SoundFont | ClapPlugin)
├── midi.rs              # MIDI data model, file I/O, event compilation
├── clap_host/           # CLAP plugin hosting (clack-based)
│   ├── mod.rs           #   Module root & re-exports
│   ├── host.rs          #   Host handler types & extension impls
│   └── wrapper.rs       #   ClapPluginWrapper lifecycle management
└── clap_audio/          # Low-level CLAP audio infrastructure
    ├── mod.rs
    ├── buffers.rs       #   Host audio buffer management & muxing
    └── config.rs        #   Audio configuration types & negotiation
```

## Features

- **Piano Roll Editor** – place, move, and resize MIDI notes on a grid with
  snap-to-grid quantization.
- **Multi-Track Playback** – simultaneous SoundFont + CLAP plugin rendering
  with additive mixing.
- **CLAP Plugin Hosting** – load any CLAP instrument plugin from a `.clap`
  bundle; auto-selects the first instrument descriptor.
- **Live Note Preview** – click on the piano roll to audition notes through
  the selected track's synth engine.
- **Physical MIDI Keyboard** – select an ALSA, CoreMIDI, or WinMM input device
  and play the currently selected SoundFont or CLAP track with velocity and
  MIDI-channel preservation.
- **Real-Time MIDI Recording** – overdub live notes and sustain-pedal (CC 64)
  events from a physical MIDI input device onto the armed (`R`) or active track
  with linear playhead progression, optional sample-accurate metronome
  (`⏱ Click`), and optional 32nd-note grid auto-quantization (`⊞ Quantize`).
- **Put Mode** – press `P`, drag the playhead freely, then use a physical MIDI
  keyboard to place notes on the current track. Inserted starts align to the
  quarter-note grid; physical key-hold durations are quantized to binary note
  values such as 32nd, 16th, 8th, quarter, half, and whole notes. Right-click
  removes notes in this mode as well. All Normal-mode mouse editing remains
  available while Put mode is active. Press `Esc` to return to Normal before
  entering Select or Typing Keyboard mode. Length quantization is off by
  default, producing fixed quarter notes; press `L` in Put mode to toggle
  held-time binary length quantization.
- **Hot-Swap Editing** – change BPM or edit notes while playing without
  interrupting the audio stream.
- **MIDI File I/O** – open and export Standard MIDI Files (`.mid`).

## Dependencies

| Crate              | Purpose                             |
|--------------------|-------------------------------------|
| `gtk4`             | UI framework (piano roll, window)   |
| `cpal`             | Cross-platform audio output         |
| `oxisynth`         | SoundFont (`.sf2`) synthesis        |
| `clack-host`       | CLAP plugin hosting                 |
| `clack-extensions` | CLAP extension implementations      |
| `midly`            | MIDI file parsing / writing         |
| `midir`            | Physical MIDI input                 |
| `serde` + `toml`   | Configuration file parsing          |
| `anyhow`           | Error handling                      |

## Building

```bash
# Build the DAW
cargo build --release
```

On Windows, set `GtkRoot` to your GTK4 release directory, then make
`pkg-config`, the GTK DLLs, and the MSVC import libraries visible before
building:

```powershell
$GtkRoot = "C:\gtk-build\gtk\x64\release"
$env:Path = "$GtkRoot\bin;" + $env:Path
$env:PKG_CONFIG_PATH = "$GtkRoot\lib\pkgconfig"
$env:RUSTFLAGS = "-L native=$GtkRoot\lib"
cargo build --release
```

If GTK is installed somewhere else, change only `$GtkRoot`.


## Configuration

On first run a default config file is created at
`~/.config/midi_player/config.toml`:

```toml
default_bpm = 120.0          # BPM for new projects
default_note_beats = 1.0     # Note duration in beats (1.0 = quarter, 0.125 = 32nd)
soundfont_path = "default.sf2"
clap_plugin_path = "./plugin.clap"
```

## Running

1. Place a SoundFont file at the path specified by `soundfont_path` in the
   config (default: `default.sf2` in the project root).
2. Optionally place a `.clap` plugin at the `clap_plugin_path` location.
3. Run:

```bash
cargo run
```

4. Choose a device from the MIDI input dropdown in the header. Incoming notes
   are routed to the currently selected track. Use **↻ MIDI** after connecting
   or disconnecting a USB keyboard to refresh the device list.

On Linux, MIDI input uses ALSA and requires the ALSA development package when
building from source (for example `libasound2-dev` on Debian/Ubuntu).

## Key Bindings

| Key     | Action            |
|---------|-------------------|
| `Space` | Play / Pause (or stop active recording) |
| `R`     | Start / Stop MIDI recording |
| `P`     | Enter Put mode    |
| `L`     | Toggle Put length quantization |
| `Esc`   | Return to Normal  |
| `Ctrl` + left click | Place playhead at the exact clicked position |

## License

See repository for license details.
