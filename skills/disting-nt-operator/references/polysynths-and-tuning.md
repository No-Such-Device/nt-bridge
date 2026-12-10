# Polysynths, Chords/Arpeggiator, and Microtuning

Polysynth algorithms (`Poly Wavetable`, `Poly Multisample`, `Poly FM`, `Poly Macro Oscillator 2`, `Poly Resonator`, `Poly CV`, `Arpeggiator`, etc.) share a common voice, control, chord, and tuning architecture.

## Note Range, Velocity, and CV/Gate Chords

- **Keyboard splits:** `Min note` / `Max note` (`0–127`, default full range) filter out notes outside the range—applies to **MIDI, I2C, and CV/gate**.
- **Velocity / Pressure curves:** `-100` to `+100` (`0` = linear; negative/positive = log/exp). Applies to **MIDI only**, not I2C or CV/gate.
- **CV/gate bus layout:** Up to **6 gate input busses**; each gate can use up to **11 consecutive pitch CV busses** immediately following the gate bus (e.g. Gate = Input 1 with 2 CVs reads pitch from Inputs 2 and 3). Multiple CVs per gate trigger a chord on one gate.
- **Velocity-sensitive gates:** Gate voltage scales note velocity; **5V = maximum velocity**.
- **Sustain mode:** `Synth` (sustained notes cannot be retriggered) vs `Piano` (sustained notes can be retriggered).

## MPE (MIDI Polyphonic Expression)

- Supports per-note pitch bend, channel pressure (aftertouch), and Y-dimension (CC #74).
- `MIDI channel` sets the MPE global channel; `MPE channels` sets the member channel span:
  - **Lower zone:** Global channel `1` -> member note channels run upward from `2`.
  - **Upper zone:** Global channel `16` -> member note channels run downward from `15`.

## Chord Generator & Arpeggiator

- **Enable:** `Off`, `Shape`, or `SATB`.
  - **Shape:** Builds chords from the played note as root within `Key`, `Scale`, `Mode` (Ionian..Locrian for Major), `Shape` (Octave, Two Octaves, Root/Fifth, Triad, Sus4, Sixth, Seventh, Ninth, +8ve variants), and `Inversion` (`0–3`).
  - **SATB:** Four-part harmony (Soprano/Alto/Tenor/Bass). Assigns the played note to `Cantus firmus`, harmonizes against `Root degree` (`I–VII` or `From CV` via `Root CV`), with `Position` (`Close`, `Open`, or Arvo Pärt `T-vce +1/-1..+2/-2` Tintinnabuli voicings).
- **Arpeggio:** Advances on each gate or MIDI/I2C Note On (`Up`, `Down`, `Alt`, `Alt2`, `-8ve` variants that avoid repeating the octave note when `Range > 1` with `+8ve` shapes, `Step Up`, `Step Down`, `Random`, `Random2` no immediate repeats, `Random3` shuffled permutations, `As Played`).
- **Broken chords (strumming):** `Break time` (`0–1000 ms`) + `Break dir` (`Up`, `Down`, `Alternating`) staggers chord notes instead of firing them simultaneously. `Arp reset` trigger input resets both arp step and alternating strum direction.

## Microtuning (Scala & MTS)

Set `Microtuning` to `None`, `Scala`, or `MTS`:

- **Scala:**
  - Uses `.scl` files in `/scl` and optional `.kbm` files in `/kbm` (up to 1000 each).
  - `Scala .kbm = Automatic` synthesizes a chromatic keyboard map from `Auto kbm root` and `Auto kbm Hz` without needing a `.kbm` file.
  - **Live tuning via NT Bridge:** Set `Scala .scl` and/or `Scala .kbm` to `From SysEx`, then call `send_tuning(scl: "...", kbm: "...")` (printable ASCII, up to 64 KiB each).
- **MTS (MIDI Tuning Standard):**
  - Loads 408-byte bulk SysEx dumps from `/MTS` (up to 1000 files), or set `MTS .syx = From SysEx` to receive live bulk dumps and single-note tuning updates over MIDI.
- **Global reference pitch:** `Settings > Globals > Tuning A=` sets A4 (MIDI note 69, default `440 Hz`).
