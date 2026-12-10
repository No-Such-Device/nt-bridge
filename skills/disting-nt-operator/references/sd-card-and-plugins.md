# MicroSD Card, Samples, Wavetables, Plug-ins, and Scripts

The MicroSD card must be formatted **FAT32** or **exFAT**. All SD tool paths are absolute, case-insensitive, printable ASCII starting with `/` (e.g. `list_sd(path: "/")`).

Never power off or eject the card while writing or during startup sample scanning. After swapping cards physically, call `remount_sd` (note: remounting while a preset runs can keep the card busy for up to ~35–40 s).

## Standard Folder Layout

| Folder | Contents & rules |
|---|---|
| `/presets` | Default preset save folder (`.json`); configurable in `Settings` |
| `/samples` | **Subfolders** (nestable) of `.wav` files (mono/stereo, any rate, 8/16/24-bit or 32-bit float). Max 1,000 folders, 10,000 samples total, 1,000 per folder |
| `/wavetables` | Single concatenated `.wav` files OR subfolders of equal-length single-cycle `.wav` files (max 1,000 wavetables) |
| `/FMSYX` | Yamaha DX7 SysEx banks (`.syx`, exactly 4,104 bytes; max 100 banks) |
| `/MIDI` | **Subfolders** of `.mid` files (not directly in `/MIDI`; max 1,000 folders × 1,000 files) |
| `/scl`, `/kbm` | Scala scale (`.scl`) and keyboard map (`.kbm`) files (max 1,000 each) |
| `/MTS` | MIDI Tuning Standard bulk dumps (`.syx`, exactly 408 bytes; max 1,000 files) |
| `/programs/lua` | Lua scripts (`.lua`) for `Lua Script` (one level of subdirectories allowed) |
| `/programs/three_pot` | Programs (`.3pot`) for `Three Pot` |
| `/programs/plug-ins` | Compiled C++ plug-ins (`.o`) |
| `/recordings` | Default folder for `Audio Recorder` (configurable in `Settings`) |
| `/ui_scripts` | Lua custom UI scripts (`.lua`; exit a running UI script by pressing all 4 front buttons at once) |

## Sample Naming & Loop Conventions

Underscore tokens in `.wav` filenames set multisample metadata (same as disting EX):

- `_<note>`: natural recorded pitch using naturals and sharps (`#`) only, never flats (e.g. `piano_A2.wav`, `piano_C#5.wav`). Unpitched folders auto-assign chromatically upward from MIDI note 48 (C3).
- `_SW<midi_note>`: lowest MIDI note (decimal) that uses this sample (e.g. `piano_A2_SW40.wav`). If omitted, gaps ≤3 semitones pitch the higher sample down; larger gaps split the stretch.
- `_V<n>`: velocity layer (lowest number = softest velocity).
- `_RR<n>`: round-robin variant. **Order matters:** velocity comes before round-robin (`snare_V1_RR1.wav`).
- **WAV loops:** Reads `smpl` chunk (first loop) or `cue ` chunk (1 marker = loop start to end; 2 markers = loop start/end; 3+ markers = 1st ignored as start, 2nd & 3rd = loop; regions = first region).
- If WAV files report unexpected errors, run front-panel `Misc > MicroSD card > Regenerate wavcache files`.

## Single-File Wavetable Frame Detection

When using a single concatenated `.wav` in `/wavetables`, frame length per cycle is determined in order:
1. Filename ends in `-<N>.wav` (e.g. `awesome-256.wav`) -> `N` frames/waveform.
2. Total frame count is a multiple of `2048` -> `2048` frames/waveform (Serum compatible).
3. Otherwise -> `600` frames/waveform (AKWF standard).

## C++ Plug-ins (`.o`)

- Stored in `/programs/plug-ins/*.o` and scanned at boot or on `install_plugin` / rescan.
- **Installing & loading via MCP:** Use `install_plugin(filename: "my_plugin.o", base64: ..., overwrite: ...)` to install, and `load_plugin(guid)` to load a plug-in into memory and inspect its specifications/memory before adding (or call `add_algorithm`, which loads it automatically).
- **Rescan constraint:** The NT refuses to rescan plug-ins while the active preset uses *any* plug-in slot. Save the preset, call `new_preset`, call `install_plugin`, then reload the preset.
- **Unloading:** Plug-ins cannot be unloaded individually except via reboot or `Settings > Plug-ins > Unload automatically` (which unloads plug-ins before loading another preset).

## Lua Script & Three Pot Dynamic Slots

- Selecting a `Program` on a `Lua Script` or `Three Pot` slot dynamically replaces the slot's parameters and renames the slot to the script name ~1 s later.
- **Bypass gotcha:** If the slot is bypassed (including via `"Add algorithms bypassed"`), changing `Program` does **not** load the script until `Bypass` is set to `0` (`Off`).
- Always re-read `show_slot(detail: true)` after loading a program before setting script parameters.
