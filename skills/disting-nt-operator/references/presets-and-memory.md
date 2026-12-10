# Presets, Specifications, Memory, and CPU

## Preset Lifecycle & Saving

- A preset is a human-readable JSON file storing all slots, specifications, parameter values, bus names, performance page items, and mappings.
- **No auto-save:** All edits (`set_parameter`, `add_algorithm`, `rename_preset`, etc.) modify RAM only. Powering off discards unsaved edits.
- **Save path:** `save_preset` writes `<Preset save folder>/<preset name>.json` (default folder `/presets`, configurable in `Settings`). Preset names are max 20 printable ASCII characters and may not contain `/` or `\`.
- **Overwrite safety:** `save_preset` refuses to overwrite an existing file unless `overwrite: true`.
- **Load anywhere:** `load_preset` accepts any path on the MicroSD card; pass `append: true` to append another preset's slots to the end of the current preset instead of replacing it.
- **Startup recall:** `Settings > Startup > Load last preset` reloads the most recently loaded/saved preset on boot. `new_preset` clears all slots, resets the name to `Init`, and clears the last-used preset marker.
- **MIDI Program Change:** When `Settings > MIDI > Program Change channel` is enabled, a Program Change `N` first looks for any preset filename containing `#N` (e.g. `LiveSet #42.json`); otherwise it indexes alphabetically into the preset list.

## Specifications & Slot Limits

- **Maximum 40 slots** per preset.
- **Specifications** (0 to 3 integers per algorithm) control memory allocation (e.g. max delay time) and/or parameter count (e.g. mixer channel count).
- Always inspect an algorithm's specifications with `list_algorithms` before calling `add_algorithm` or `respecify_algorithm`.
- **Audio interruption & parameter shifts:** Calling `respecify_algorithm` rebuilds the preset (briefly interrupting audio) and may add, remove, or renumber parameters; added parameters start at their defaults. Always re-read `show_slot` after respecifying.

## Memory Pools (`check_memory`)

The disting NT allocates algorithm memory across **4 independent pools**:

- **SRAM**
- **DRAM**
- **DTC** (Data Tightly-Coupled memory)
- **ITC** (Instruction Tightly-Coupled memory)

An algorithm fits only if **all four pools** have enough free memory (`fits: true`).
- Call `check_memory(guid, specifications)` before adding or respecifying large algorithms (delays, loopers, granulators, convolvers, multisamples).
- Note: the NT can only size **loaded** algorithms. Call `load_plugin(guid)` first to load an unloaded C++ plug-in and inspect its specifications before calling `check_memory` (or call `add_algorithm`, which loads it automatically).

## CPU Usage & Overload Recovery (`show_cpu`)

- `show_cpu` returns `cores: [audio_thread_pct, total_module_pct]` and `slots: [per_slot_pct...]`.
- **Target ceiling:** Keep audio thread CPU (`cores[0]`) below **~90%** for clean, glitch-free operation. `cores[1]` includes SD card access and background work and can spike higher than `cores[0]`.
- Higher sample rates (`88.2`/`96 kHz`) and smaller block sizes increase CPU load substantially.
- **CPU overload protection:** If the CPU falls behind, the NT suspends all DSP, mutes all outputs, and displays **`CPU OVERLOAD !MUTED!`** (visible via `show_screen`).
- **How to recover from mute:** The module stays muted until an action likely to lower CPU occurs:
  1. Bypass a heavy slot (`set_parameter` `Bypass` -> `1`), or
  2. Remove a slot (`remove_algorithm`), or
  3. Respecify a slot (`respecify_algorithm`) to fewer channels/voices, or
  4. Load a lighter preset (`load_preset`) or clear (`new_preset`).
- **Clearing stuck delay/reverb tails:** Front-panel `Misc > Reset state` instantly zeroes all audio delay buffers without reloading the preset.
