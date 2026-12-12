# Developing NT Bridge

Internal architecture, testing, tracing, and hardware-probe reference for contributors.

## Design Documents

- [docs/spec/v1.md](spec/v1.md) — full protocol, model, MCP, tunnel, and CLI specification
- [GLOSSARY.md](../GLOSSARY.md) — domain terminology used across code and docs
- [docs/sysex-coverage.md](sysex-coverage.md) — SysEx command coverage table against disting NT firmware

## Source Layout

- `src/codec.rs`, `src/protocol.rs`, `src/sd.rs` — MIDI/SysEx framing, reply decoders, and `0x7A` SD-card sub-protocol
- `src/session.rs`, `src/discovery.rs`, `src/platform/`, `src/hotplug.rs` — USB MIDI I/O, request/reply serialization, hotplug (CoreMIDI on macOS, ALSA sequencer and sysfs on Linux, WinMM and the Configuration Manager on Windows)
- `src/model.rs`, `src/reader.rs`, `src/tracker.rs`, `src/tracker/` — in-memory NT model, on-demand freshness, confirmed edits, tunnel read-back, and revision event log
- `src/routing.rs`, `src/view.rs`, `src/ops.rs`, `src/edit.rs` — 64-bus routing derivation, JSON views, SD/screen/CPU/memory ops, edit encoders
- `src/mcp.rs`, `src/server.rs`, `src/tunnel.rs`, `src/openapi.rs` — Axum HTTP server, Streamable HTTP MCP tools, WebSocket SysEx tunnel, and code-driven OpenAPI 3.1 generator
- `src/guide.rs`, `skills/disting-nt-operator/` — embedded disting NT operator skill and condensed user manual (`include_str!`)

## Building, Linting, and Testing

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test            # unit tests with simulated NTs; no hardware needed
cargo build --release
```

Note: `tunnel::tests` bind ephemeral loopback TCP sockets to exercise WebSocket upgrades end to end.

## Desktop packaging

Start with `cargo build --release --locked`. Each host launches the sibling
`nt-bridge serve --menu-bar` executable. The CLI reserves the configured
address before MIDI discovery and sends changes in cached module status as
newline-delimited JSON on stdout. Closing stdin on disconnect, quit or app
exit cancels the server. No HTTP polling or external process control is needed.

### macOS

After a release build, run `scripts/build-macos-app.sh` on macOS with Swift 6.
It signs the app and exercises the AppKit menu and bundled CLI on an ephemeral
loopback port with an NT filter that excludes hardware. Use
`open "target/release/NT Bridge.app"` to try it. On a fresh launch,
`--args --connect` starts the bridge and `--args --open-at-login` registers
the app as a login item. Move the app to Applications before registering.

Run `scripts/build-dmg.sh` to create, mount and verify the disk image.

### Windows x64

Run `./scripts/build-windows-installer.ps1` in PowerShell with .NET Framework
4.8 and Inno Setup 6. The tray app uses Windows Forms and the current user's
Run key. The workflow uses `-TestInstall` only on a clean Windows runner. This
installs the app, exercises the tray controls twice and uninstalls it.

### Linux x86-64

On Ubuntu 24.04 install the packages in the Linux dependency step of
`.github/workflows/release.yml` and run `scripts/build-linux-installers.sh`.
The GTK app uses Ayatana AppIndicator, XDG autostart and a fallback window.
The script builds a Debian package and an AppImage with a checksum-pinned
runtime, then exercises both using Xvfb and a private session bus.
All desktop tests exclude real modules and use ephemeral loopback ports.
The Windows and Linux icons come from `macos/Icon.swift`.

## Logging and Wire Tracing

Logs go to `stderr` (`info` default for `serve`, `warn` for other subcommands). Control verbosity with `RUST_LOG`:

```sh
RUST_LOG=nt_bridge=debug nt-bridge serve
RUST_LOG=info,nt_bridge::session=trace nt-bridge serve  # logs every SysEx sent to the NT
```

## Runtime Architecture Notes

- **Idle silence & on-demand freshness:** No background polling runs while idle (USB traffic can couple into the NT's analog outputs). MCP reads refresh the needed slice within a short shared freshness window; edits and tunnel writes read back what they change; CC notifications re-read only their mapped slots (a burst >8 triggers a full re-read).
- **Confirmed changes & optimistic concurrency:** Slot edits accept `expect: {guid, specifications}` and `set_parameter` accepts `expect_value`. After writing, the Bridge settles and reads back from the module, returning what the NT now holds (or `not_confirmed`). Every reply carries `revision` for `changes_since`.
- **Hotplug:** `serve` watches CoreMIDI setup notifications on macOS, the ALSA sequencer's announce port on Linux, and device-interface notifications on Windows. An unplugged or rebooting NT keeps its name and model with status `absent` (closing active tunnel sockets with close code `4001`) and performs a full re-read on return.
- **WebSocket tunnel (`/nts/{name}/midi`):** One complete MIDI message per binary frame. Frames starting `F0 00 21 27 6D` have their SysEx ID rewritten to the NT's ID on send and back to the client's ID on reply; replies go only to the requester, while unsolicited output fans out to every client. Tunnel writes trigger debounced read-backs so the MCP model stays current.
- **OpenAPI & built-in skill:** Both `openapi.yaml` (`src/openapi.rs`) and `show_guide` / `nt-bridge skill` (`src/guide.rs`) are generated/embedded directly from code and `skills/disting-nt-operator/` so documentation never drifts from the implementation.

## Hardware Probes (`examples/`)

The `examples/` directory contains hardware checks that talk to a real disting NT over USB. Run them on a scratch preset — several write to the module or SD card:

| Example | What it checks |
|---|---|
| `reply_check` | the protocol's reply table |
| `edit_check` | confirmed edits of every kind |
| `settle_probe` | how long structural writes take to show |
| `model_watch` | the live model and its change events |
| `tunnel_check` | the WebSocket tunnel against a running `serve` |
| `hotplug_probe` | how CoreMIDI reports devices coming and going; `reboot` reboots the NT (macOS only) |
| `program_probe` | how long a Lua Script slot takes to load a program |
| `silence_probe` | repeats unpaced writes that once preceded the NT going silent |
| `tunnel_replies` | SD errors and unanswered reads through a running `serve`'s tunnel |
| `sd_ops_probe` | SD make directory, rename, and remount (scratch directory only) |
| `tunnel_send` | sends raw SysEx requests through a running `serve`'s tunnel and prints replies |
