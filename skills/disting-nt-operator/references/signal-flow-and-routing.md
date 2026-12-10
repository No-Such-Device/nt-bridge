# Signal Flow, Busses, and Routing

## The 64-Bus Architecture

All algorithms process audio and CV on the same 64 DC-coupled busses, executing sequentially from slot `0` (top) to the last slot (bottom):

| Bus numbers (1-based) | Default names | Role |
|---|---|---|
| `1–12` | `Input 1`–`Input 12` | Seeded from the 12 physical input jacks at the top of the chain |
| `13–20` | `Output 1`–`Output 8` | Start silent; sent to physical outputs at the end of the chain (`1–6` front jacks, `7–8` rear J5 header) |
| `21–64` | `Aux 1`–`Aux 44` | Start silent; internal routing busses between algorithms |

- **Bus `0` (`None`):** Disables an optional input or output bus parameter.
- **Bus renaming:** Use `rename_bus` (1-based bus number, up to 11 printable ASCII characters) to label busses semantically (e.g. `"Kick"`, `"Reverb Send"`); pass `reset_bus_name` to restore defaults. Renamed busses appear in parameter enum strings across slots.
- **OLED visibility:** The hardware overview screen only draws Aux 1–8; use `show_routing` to inspect all 64 busses and detect routing warnings.

## Execution Order & Common Pitfalls

- **Strict top-to-bottom flow:** A slot reading bus `B` sees only what slots *above* it wrote to `B` (plus physical inputs for busses `1–12`). If slot 3 writes Aux 1 and slot 1 reads Aux 1, slot 1 reads silence (`read_before_write` warning in `show_routing`). Fix by moving slots with `move_algorithm`.
- **Add vs Replace (`Output mode`):**
  - `Add`: sums the algorithm's output onto whatever is already on the bus. Use for instruments, parallel voices, and send effects feeding a shared mix bus.
  - `Replace`: overwrites the bus with the algorithm's output. Use for insert effects (EQ, filters, compressors) or dedicated per-slot busses.
  - A slot writing in `Replace` mode to a bus an earlier slot wrote—without reading that bus—overwrites and discards the earlier signal (`overwritten_bus` warning in `show_routing`).
- **In-place processing:** An effect can read and write the exact same bus (e.g. `Input = Output 1`, `Output = Output 1`, `Output mode = Replace`) to act as an inline insert.
- **Bypass is NOT thru:** Bypassing a slot stops it completely (0% CPU) and leaves its output bus untouched. If it was bridging `Input 1 -> Output 1`, bypassing it silences `Output 1`. To get a dry bypass, process in-place on the same bus or use a wet/dry mix parameter.
- **Internal MIDI is never consumed:** MIDI-generating algorithms (like `Arpeggiator`) send MIDI internally alongside the original input MIDI. Put the downstream synth on a *different* MIDI channel than the arpeggiator's input channel so it doesn't hear both raw and arpeggiated notes.
- **Jack normalization does not exist:** Unlike standalone Eurorack modules (e.g. Plaits), the NT cannot detect whether a physical cable is plugged in. Algorithms like `Macro Oscillator 2` use whether an input bus is set to `None` (`0`) vs a bus (`1–64`) to decide normalization behavior.

## Feedback Loops (`Feedback Receive` / `Feedback Send`)

Because slots run top-to-bottom, normal busses cannot feed a later slot back to an earlier slot. Use the paired algorithms:

- **`Feedback Receive` (`fbrx`)** and **`Feedback Send` (`fbtx`)**: specification `Channels` (`1–8`).
- Match pairs by setting the same `Identifier` (`1–32`). If channel counts differ, the smaller count is processed.
- Place `fbrx` *above* `fbtx` for a feedback loop (1-block delay), or *below* `fbtx` to teleport signals past intervening slots.
- **Safety:** `fbrx` channel `Gain` defaults to `-40.0 dB` (silent). Raise it gradually when building feedback loops.

## End-of-Chain (EoC) Presets

An EoC marker splits the slot list so everything below the marker persists across preset loads (ideal for venue EQ, master limiter, or USB audio output). Any normal preset file can be loaded as an EoC preset from the front-panel `Presets > End of chain` menu.
