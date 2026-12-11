# NT Bridge

Connect your Expert Sleepers disting NT once over USB MIDI and share it with AI
assistants, scripts, and remote tools on your network.

- **AI-assisted patching (MCP):** Let an AI assistant inspect your preset,
  trace 64-bus audio/CV routing, tweak parameters, wire up CV/MIDI/I2C mappings
  and performance pages, manage MicroSD files, capture screenshots, and install
  plug-ins — with every change verified against the hardware.
- **Instant NT expertise:** Includes a condensed disting NT operator manual
  built straight into the MCP server (`show_guide`) and packaged as an
  installable Agent Skill so your assistant knows the module from the first turn.
- **Remote MIDI & discovery (REST + WebSocket):** Query connected modules at
  `/nts` and `/nts/{name}`, inspect the machine-readable API spec at
  `/openapi.yaml`, or stream MIDI/SysEx over WebSocket at `/nts/{name}/midi`
  (for remote clients such as `nt_helper`).
- **Quiet on USB:** Stays silent on the USB bus when idle so MIDI traffic does
  not bleed into the NT's analog outputs, and follows unplugs/reboots
  automatically.

## Requirements

- **Hardware:** Expert Sleepers disting NT running firmware **1.21 or later**
  (older firmware appears as `unsupported` and supports raw MIDI tunnel
  pass-through only).
- **OS:** macOS, Linux or Windows.
- **Linux:** the ALSA development files to build (`sudo apt install
  libasound2-dev pkg-config` on Debian and Ubuntu), and membership of the
  `audio` group to open the MIDI sequencer (`sudo usermod -aG audio $USER`,
  then log in again).
- **Windows:** Rust's MSVC toolchain (Visual Studio or its Build Tools, with
  C++). If no program sees the NT and Device Manager shows its "disting NT"
  audio device with code 10, unplug and replug it.
- **Build toolchain:** Rust (edition 2024).

## Quick Start

Build from source:

```sh
cargo build --release
```

Check that your disting NT is detected:

```sh
./target/release/nt-bridge list
```

Start the Bridge (runs in the foreground on `http://127.0.0.1:3848` until Ctrl-C
or SIGTERM):

```sh
./target/release/nt-bridge serve
```

## Using with an AI Assistant

Add NT Bridge as an HTTP MCP server. For Claude Code:

```sh
# Local machine
claude mcp add --transport http nt-bridge http://127.0.0.1:3848/mcp

# Another machine on your LAN (with a bearer token)
claude mcp add --transport http nt-bridge http://bridge-host:3848/mcp \
  --header "Authorization: Bearer $(cat ~/.config/nt-bridge/token)"
```

### Install the Built-in Operator Skill (Optional)

Connected MCP assistants can read the condensed disting NT manual anytime via
`show_guide`. If your assistant also supports local Agent Skills, install the
bundled skill in one command:

```sh
nt-bridge skill --install ~/.agents/skills/disting-nt-operator
```

(The source skill also lives in
[skills/disting-nt-operator/SKILL.md](skills/disting-nt-operator/SKILL.md).)

### What Your Assistant Can Do

Every hardware tool accepts an optional `nt` parameter when multiple NTs are
connected (omit it when you have one):

| Area | Tools |
|---|---|
| Guide & status | `show_guide`, `list_nts`, `changes_since`, `refresh` |
| Inspecting | `show_preset`, `show_slot`, `show_parameter`, `search_parameters`, `list_algorithms`, `show_routing`, `show_settings` |
| Parameters & mappings | `set_parameter`, `set_mapping`, `rename_slot`, `set_visual_style` |
| Slot layout | `add_algorithm`, `remove_algorithm`, `move_algorithm`, `respecify_algorithm` |
| Presets & busses | `new_preset`, `load_preset`, `save_preset`, `rename_preset`, `rename_bus`, `reset_bus_name`, `set_display_mode` |
| Module controls | `show_screen`, `show_cpu`, `check_memory`, `remote_control`, `focus_parameter`, `wake`, `set_setting`, `revert_settings`, `send_tuning` |
| MicroSD & plug-ins | `list_sd`, `read_sd_file`, `write_sd_file`, `delete_sd_file`, `make_sd_directory`, `rename_sd`, `remount_sd`, `load_plugin`, `install_plugin` |

Edits modify RAM on the module and are confirmed by reading back from the
hardware; call `save_preset` when you want to write the preset to the MicroSD
card.

## CLI Commands & Options

```sh
nt-bridge list                       # list connected NTs (name, serial, SysEx ID, firmware)
nt-bridge serve                      # run the HTTP/MCP/WebSocket server
nt-bridge skill                      # print SKILL.md (or --topic NAME, or --install DIR)
nt-bridge openapi                    # emit OpenAPI 3.1 YAML (add --json for JSON)
nt-bridge version                    # print version
```

Common flags:

| Flag | Purpose |
|---|---|
| `--nt NAME` | Limit to a specific NT name (e.g. `nt-0077`) or serial number |
| `--port TEXT` | Match a specific MIDI port by name (useful behind a MIDI interface) |
| `--sysex-id N` | Address the NT at SysEx ID `0–126` instead of scanning |
| `--scan-all-ids` | Scan every SysEx ID on each port to find multiple NTs on one port |
| `--config FILE` | Path to config file (default `~/.config/nt-bridge/config.toml`) |
| `serve --listen ADDR` | Listen address (default `127.0.0.1:3848`) |
| `serve --token-file FILE` | Bearer token file (also `NT_BRIDGE_TOKEN`; required off-loopback) |

## Configuration & Network Security

Create `~/.config/nt-bridge/config.toml` to give modules friendly names or
expose the Bridge on your LAN (CLI flags override file settings):

```toml
listen = "0.0.0.0:3848"
token_file = "~/.config/nt-bridge/token"
scan_all_ids = false
max_file_mib = 8            # largest SD file accepted by tools (1–50)

[nts."11112-0077"]          # keyed by USB serial (or 8-hex-digit device ID)
name = "left"
sysex_id = 0
```

Without a custom name, modules are named `nt-` plus the last four characters of
their serial number (for example, `nt-0077`).

**Security:**
- On loopback (`127.0.0.1` / `::1`), no token is required, and browser origins
  and non-loopback `Host` headers are blocked automatically.
- Listening on any non-loopback address requires a bearer token, sent as
  `Authorization: Bearer <token>` on every endpoint.
- NT Bridge does not terminate TLS; for access outside your LAN, use Tailscale
  or another VPN.

## HTTP API & MIDI Tunnel

| Endpoint | Description |
|---|---|
| `GET /nts` | List connected NTs (`name`, `identity`, `firmware`, `status`) |
| `GET /nts/{name}` | Detailed status for one NT (port, SysEx ID, active preset, revision) |
| `GET /nts/{name}/midi` | WebSocket MIDI/SysEx tunnel (one complete MIDI message per binary frame) |
| `/mcp` | Streamable HTTP MCP endpoint for AI assistants |
| `GET /openapi.yaml` | OpenAPI 3.1 specification in YAML (also `/openapi.json`) |

Remote `nt_helper` integration over `/nts/{name}/midi` is planned on the
`nt_helper` side.

## Contributing & Internals

For architecture notes, design specs, running tests, wire-level SysEx tracing,
and hardware probes, see [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## License

Licensed under the [MIT License](LICENSE).
