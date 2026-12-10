---
name: disting-nt-operator
description: Operate an Expert Sleepers disting NT Eurorack module over NT Bridge MCP tools or front panel. Use when building or editing presets, configuring 64-bus audio/CV routing, mapping CV/MIDI/I2C or performance pages, managing CPU/memory/specifications, setting up polysynths or microtuning, organizing MicroSD samples/wavetables/plug-ins/Lua scripts, or diagnosing silent/overloaded/unexpected module behavior.
---

Condensed operator manual for the Expert Sleepers disting NT (firmware 1.21+). Every fact below comes from the official disting NT User Manual and live hardware verification.

## Operating Loop

1. **Inspect first.** Call `show_preset` (slots, names, renamed buses, revision) and `show_routing` (exact bus flow and warnings). Before editing any slot, call `show_slot` with `detail: true` — parameter numbers depend on the algorithm and its specifications and shift when respecified or when a Lua/Three Pot program loads.
2. **Check resources before adding.** Call `list_algorithms` for the 4-character `guid` and specification ranges, then `check_memory` (for loaded algorithms) and `show_cpu` (keep total audio CPU under ~90%).
3. **Edit with guards.** Pass `expect: {guid, specifications}` on every slot edit so concurrent front-panel or tunnel changes fail fast (`stale_expectation`). Use `expect_value` on `set_parameter` when replacing a known value.
4. **Verify routing and side effects.** Read `routing_changed` and `side_effects` in edit replies, or call `show_routing` / `show_screen` for visual verification.
5. **Save explicitly.** Edits and `rename_preset` live only in RAM; the module never auto-saves. Call `save_preset` (with `overwrite: true` if replacing an existing file) to persist to `<Preset save folder>/<name>.json`.

## Core Mental Model

- **64-bus top-to-bottom pipeline:** Slots run in strict order from slot `0` (top) to slot `N-1` (bottom) over 64 DC-coupled audio/CV busses:
  - **1–12:** Physical inputs (`Input 1`–`Input 12`, seeded at the top of the chain).
  - **13–20:** Physical outputs (`Output 1`–`Output 6` on front panel, `Output 7`–`Output 8` on rear header J5, read at the bottom of the chain).
  - **21–64:** Internal aux busses (`Aux 1`–`Aux 44`, start silent at the top). Only Aux 1–8 appear on the module's OLED; `show_routing` shows all 64.
- **Independent parallel chains:** Multiple unrelated signal chains can coexist in one preset on separate busses.
- **Add vs Replace (`Output mode`):** `Add` sums onto the destination bus (instruments, send effects, shared mix busses); `Replace` overwrites the bus (insert EQ/filters/dynamics). Forgetting `Add` when two slots target the same bus silently erases the earlier slot.
- **Bypass is NOT audio thru:** Enabling `Bypass` skips the algorithm completely (0% CPU) and outputs nothing. If a reverb reads Input 1 and writes Output 1, bypassing it produces silence on Output 1 — unless it processes in-place on the same bus.
- **Action parameters:** Parameters like `Randomise`, `Reset`, or `Clear` trigger on a `0 -> 1` transition. Some hold `1` (set `0` first to trigger again); others reset themselves to `0` (`reset: true` in reply).
- **Add algorithms bypassed & dynamic slots:** Check `show_settings` for `"Add algorithms bypassed"`. When enabled, every newly added slot starts bypassed — and a bypassed `Lua Script` or `Three Pot` slot loads no program until `Bypass` is set off. Changing `Program` reshapes the slot's parameters ~1 s later; re-read with `show_slot`.
- **Specifications interrupt audio:** Setting specifications on `add_algorithm` or changing them via `respecify_algorithm` rebuilds the preset (brief audio interruption) and can add/remove/renumber parameters.

## Deep-Dive References

Load only the reference needed for the task at hand (via the file path below, or via `show_guide(topic: "...")` over MCP):

- **Signal flow, bus numbering, Add/Replace, feedback loops (`fbrx`/`fbtx`), End-of-Chain presets:** [`references/signal-flow-and-routing.md`](references/signal-flow-and-routing.md) (`topic: "signal-flow"`)
- **CV, MIDI (14-bit/NRPN/soft takeover/Send CCs), I2C mappings, Performance Page & knob recorders:** [`references/mappings-and-performance.md`](references/mappings-and-performance.md) (`topic: "mappings"`)
- **Presets (JSON, Program Change `#N`, split/combine), specifications, 40-slot limit, 4 memory pools, CPU overload recovery:** [`references/presets-and-memory.md`](references/presets-and-memory.md) (`topic: "presets"`)
- **Polysynths (multi-CV chord gates, 5V velocity, MPE zones, Shape/SATB/Tintinnabuli chords & arp), Scala/MTS microtuning:** [`references/polysynths-and-tuning.md`](references/polysynths-and-tuning.md) (`topic: "polysynths"`)
- **MicroSD folder layout, sample naming (`_A2`, `_SW40`, `_V1_RR1`), wavetable frame detection, C++ plug-ins (`.o`), Lua/Three Pot scripts:** [`references/sd-card-and-plugins.md`](references/sd-card-and-plugins.md) (`topic: "sd-card"`)
- **Front-panel navigation, hardware I/O levels (±12V/±3.5V/±11V), sample rate/block size, NTX-8CV/ES-5 expanders, settings, calibration & fault recovery:** [`references/controls-and-settings.md`](references/controls-and-settings.md) (`topic: "controls"`)
