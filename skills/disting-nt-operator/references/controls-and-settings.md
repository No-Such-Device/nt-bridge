# Hardware I/O, Front-Panel Controls, Settings, and Recovery

## Hardware I/O & Expanders

- **Jacks:** All front-panel sockets are **3.5mm TS only** (never TRS) and **DC coupled** (audio or CV). LEDs glow red (+V), blue (-V), or purple (audio rate).
- **12 Inputs (left):** Jumper-selectable per channel on rear header J13:
  - **Modular (default):** `±12V` max before clipping, `101 kΩ` impedance.
  - **Line (jumper fitted):** `±3.5V` (`+10 dBu`), `29 kΩ` impedance.
- **8 Outputs:** `±11V` max (`Output 1–6` on front panel, `Output 7–8` on rear header J5).
- **USB-C:** High-Speed USB 2.0 device (not host, not bus-powered). Advertises MIDI, Audio 2.0, and optionally Video (`Settings > USB > Class support`: default `MIDI and audio`).
- **MIDI:** Available simultaneously via USB, 4-pin rear breakout (DIN / Type A TRS via Tiny MIDI Breakout), and Eurorack Select Bus (if J12 jumper fitted). Forwarding between ports is configured under `Settings > MIDI > Forwarding`.
- **NTX-8CV / ES-5 Expanders (rear header J11):**
  - Up to 8 daisy-chained NTX-8CVs in `CV (8x8)` mode (64 CV outs; can share with ES-5 + 2 ESX expanders if `Also use ES-5` is enabled on both, halving NTX bandwidth), `Audio 32 bit (1x8)` (1 unit, 8ch), or `Audio 16 bit (2x8)` (2 units, 16ch).
  - NTX-8CV channels map from busses: `1–44` = Aux 1–44, `45–56` = Input 1–12, `57–64` = Output 1–8.

## Front-Panel Controls & Remote Control

- **Controls:** 4 pushbuttons (Buttons 1–4), 2 push-encoders (Left, Right), 3 push-pots (Left, Centre, Right). Hold Button 3 for pop-up help.
- **Menus (dotted screen border):** Button 1 toggles menus; Left encoder scrolls/enters; Button 2 goes back; Right encoder adjusts values.
- **Algorithms overview:** Left encoder/pot scrolls; Left press enters Single Algorithm View; Right press shows I/O signals; `Button 4 + Left turn` reorders slot; `Button 4 + Right press` toggles Bypass.
- **Single algorithm view:** Left pot = page; Centre pot / Left encoder = parameter; Right pot / Right encoder = value (pot uses soft takeover; press Right pot to jump directly to knob position; press Right encoder for default / dB toggle / 0↔100% toggle / confirm / text edit); Button 2 toggles parameter list vs algorithm custom UI; Button 4 opens Mappings (or configured shortcut).
- **MCP remote control (`remote_control`):** Drives `button` (`0–8`, `press`/`release`), `encoder` (`0–1`, `turn` with `amount`), and `pot` (`0–2`, `set` with `amount` `0–4095`). Pair with `show_screen` and `set_display_mode` (`parameters`, `algorithm`, `overview`, `overview_vus`, `meters`) to verify UI state, and `focus_parameter` to jump the screen to a parameter.

## Global Settings (`show_settings`, `set_setting`, `revert_settings`)

- Settings live in **internal flash** (not on the SD card).
- `set_setting` applies a change in RAM; pass `save: true` to commit to flash. Call `revert_settings` to discard all unsaved setting edits (including an unsaved `SysEx Device ID` change—NT Bridge automatically relocates the NT at its saved ID).
- **Engine (`Sample rate` & `Block size`):** Default `48 kHz` / `24 frames` (2 kHz control rate). Available rates: `32`, `44.1`, `48`, `88.2`, `96 kHz`. Changing `Allow USB rate change` requires a reboot.
- **SysEx Device ID (`0–126`):** NT Bridge follows ID changes automatically when modified through `set_setting`.
- **Real-Time Clock:** No battery; lost on power-off. NT Bridge syncs the RTC automatically on connect and reconnect so SD file timestamps stay accurate.
- **Calibration:** Factory-calibrated; never save calibration without a verified `+3V` reference (Input 1 calibrates outputs). `Zero input offsets` requires all cables unplugged. `Factory reset` resets settings without erasing calibration.

## Diagnostics & Recovery

- **Stuck MIDI notes:** Front-panel `Misc > MIDI > All notes off` (CC 123) or `All sound off` (CC 120).
- **Monitors:** Front-panel `Misc` includes live `MIDI monitor`, `I2C monitor`, and `Mappings monitor`.
- **USB disk mode:** Suspends all DSP and exposes the MicroSD card as a USB drive. Always eject from the host OS, then press **both encoders together** to reboot into normal mode.
- **Fault handler screen:** Photograph for bug reports, then press **both encoders together** to reboot.
- **Bootloader mode:** Only exitable via physical power cycle (ensure rear switch `SW1 BOOT` is in `Normal` position).
