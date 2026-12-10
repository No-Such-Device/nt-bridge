# Mappings (CV, MIDI, I2C) and Performance Page

Every algorithm parameter can be mapped simultaneously to CV, MIDI, I2C, and a Performance Page slot. One control source can drive any number of parameters. Mappings are saved inside the preset JSON.

Control-rate mapping evaluation runs once per audio block (e.g. 2 kHz at 48 kHz / 24-frame block size).

## CV Mappings (`kind: "cv"`)

- **One CV mapping per parameter:** Each parameter holds a single CV mapping (a second `set_mapping` with `kind: "cv"` replaces/updates it).
- **Additive by default:** Unless `gate: true`, CV modulation *adds* to the parameter's base value (so 0V or an unpatched jack leaves the parameter at its base value).
- **Scaling formula:**
  ```
  added_value = (CV_voltage * delta) / volts
  ```
  Equivalently, a CV of `volts` shifts the parameter by `delta` raw units. `delta` is signed (`-32768–32767`); negative values invert modulation.
- **Sources (`source`):**
  - `0` (`Own inputs`, default): reads the bus state arriving at the mapped slot's own position in the chain.
  - `Module inputs`: reads physical module inputs before slot 0.
  - Another slot's outputs: reads directly from a specific slot's output (stays linked even if slots are reordered).
- **Flags:**
  - `unipolar: true` clamps negative CV voltages to `0V`.
  - `gate: true` toggles the parameter strictly between its minimum and maximum values (replaces instead of adds).
- **Input bus (`input`):** `0` disables CV mapping; `1–64` selects the bus.

## MIDI Mappings (`kind: "midi"`)

- **Direct overwrite:** Unlike CV, MIDI mappings set the parameter directly to a value scaled across `[min, max]` (not additive).
- **Channel (`channel`):** 0-based `0–15` in `set_mapping` (MIDI channels 1–16).
- **Types (`midi_type`):**
  - `CC` (7-bit `0–127`)
  - `Note – momentary` (Note On -> `max`, Note Off -> `min`)
  - `Note – toggle` (Note On toggles `min`/`max`; Note Off ignored)
  - `14 bit CC - low first` / `14 bit CC - high first` (use CC `0–31`; pairs automatically with CC `32–63`)
  - `Pitch bend`
  - `Channel pressure` (aftertouch)
- **NRPNs:** Enable `Settings > MIDI > Support NRPNs`. Uses CC `99`/`98` for NRPN number (matched against `cc`, so NRPNs `0–127`) and CC `6`/`38` for value, with the mapping set to the matching 14-bit CC byte order.
- **Flags:**
  - `symmetric: true`: maps MIDI value `64` to the exact midpoint of `[min, max]` (use for bipolar parameters like Pan).
  - `relative: true`: treats CC as relative inc/dec steps (bypasses soft takeover).
  - `view_change: true`: switches the NT's screen to this parameter when global `MIDI > CC changes view` is enabled.
  - `ignore_when_bypassed: true`: ignores MIDI control while the slot is bypassed. Note: bypassed slots still respond when this is `false`, so you can MIDI-map `Bypass` itself.
- **Soft takeover (`Settings > MIDI > Soft takeover`):** `Sudden` (waits until CC crosses current value), `Gradual` (ramps smoothly until caught, then direct), or `Always on` (always gradual).
- **CC feedback (`Settings > MIDI > Send CCs`):** `Off`, `On preset load`, `On parameter change`, or `Both`. Enable `On parameter change` or `Both` so NT Bridge receives immediate front-panel notifications for MIDI-mapped parameters. Set `Send CCs if changed by MIDI map` off to prevent controller feedback loops.

## I2C Mappings (`kind: "i2c"`)

- Direct overwrite across `[min, max]`, same semantics as MIDI.
- Controller values are 14-bit (`0–16383`); `symmetric: true` maps `8192` to the exact midpoint.
- `cc` selects the I2C controller (`0–255`).
- In raw I2C commands (follower mode, address set in `Settings > I2C`), preset/slot/parameter numbers are 1-based, voltages scale `16384 = 10V`, and parameter `255` selects the "current algorithm".

## Performance Page (`kind: "perf_page"`)

- Up to **30 items** (`item: 0–29`), giving one-place access to key parameters across all slots without navigating between algorithms.
- Each item maps `(slot, parameter)` with optional custom `[min, max]` range restriction and custom `upper_label` / `lower_label` (up to 14 printable ASCII characters each).
- Set `enabled: false` on `set_mapping` (`kind: "perf_page"`) to clear a performance page slot.
- **Custom UI (Button 2):** Groups items into pages of 3 mapped directly to the 3 physical pots (left encoder switches pages; pushing a pot resets to default).
- **Knob Recorders:** Add a `Knob Recorders` algorithm to the preset to enable looping gestural recording per performance-page pot (hold pot + turn to record, release to loop, turn to stop; can sync start/stop to a clock or MIDI clock; quick tap below `Knob record min playback` resets to default).
