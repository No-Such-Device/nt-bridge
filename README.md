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

## Download and run

Connect the disting NT to your computer with a USB data cable. Firmware **1.21 or
later** enables the assistant tools. Older firmware works with the raw MIDI
tunnel only.

Choose a download from [GitHub Releases](https://github.com/No-Such-Device/nt-bridge/releases/latest).
The desktop app includes the bridge and its operator guide. No terminal or Rust installation is needed.

| Computer | Download ending | How to start |
|---|---|---|
| Mac, Apple silicon or Intel, macOS 13+ | `macos-universal.dmg` | Open the disk image, drag **NT Bridge** to Applications, then open it. Click **NT** in the menu bar. |
| Windows x64 | `windows-x86_64-setup.exe` | Run the installer and start **NT Bridge**. Click its icon in the system tray, including the hidden icons area. |
| Ubuntu 24.04 x86-64 or compatible | `linux-x86_64.deb` | Open the package with your software installer and launch **NT Bridge** from Applications. |
| Other compatible Linux x86-64 desktops | `linux-x86_64.AppImage` | Save the file where you want to keep it, enable execution in its file properties and open it. |

Choose **Connect**. The menu shows each NT and the listening address. **Waiting for NT**
means the bridge is running and waiting for a module. On Linux, a small control
window opens if the desktop has no compatible tray.

- **Disconnect** releases MIDI and stops the server for all clients. Choose **Connect** to start again.
- **Open at Login** launches the app when you sign in. The app remembers whether you left the bridge on or off.
- **Quit NT Bridge** stops the server and removes the icon. On Linux without a tray, close the window to quit.
- To find the controls again, reopen the app from Spotlight, Start or your desktop launcher.

Stop any separate `nt-bridge serve` process first. If the address is in use,
stop the other server and choose **Retry Connection**. The app uses the same
[configuration file](#configuration--network-security) as the CLI. On Windows the
app uses your profile directory for `HOME` when it is unset.

The Windows installer and binaries are unsigned. The Mac app is ad hoc signed
without Apple notarization. Your system may warn you on first launch. Check
your download against `SHA256SUMS` on the release page using `Get-FileHash <file>`
in PowerShell, `shasum -a 256 <file>` on macOS, or `sha256sum <file>` on Linux.

The AppImage targets Ubuntu 24.04 or compatible systems with GTK 3, GLib and
ALSA. It needs FUSE for normal launch. If FUSE is unavailable, use the
`.deb` on compatible systems or run the AppImage with `--appimage-extract-and-run`.
Turn off **Open at Login** before moving or deleting an AppImage.

### Command line

For scripts or headless use, download the Windows `.zip`, Mac `.tar.gz` or
Linux `.tar.gz` archive. Extract it and open a terminal in the extracted folder.

**Windows PowerShell**

```powershell
.\nt-bridge.exe list
.\nt-bridge.exe serve
```

**macOS and Linux**

```sh
./nt-bridge list
./nt-bridge serve
```

`list` should show your module's name, serial, SysEx ID, firmware and support
status. Leave `serve` running while using the Bridge. Press Ctrl-C to stop it.
The examples below use `nt-bridge` on your PATH. You can keep using the local
path shown above instead.

In a second terminal, check what the running Bridge sees.

```sh
curl http://127.0.0.1:3848/nts
```

In PowerShell, use `Invoke-RestMethod http://127.0.0.1:3848/nts`.
A module with status `connected` is ready once its initial preset read finishes.
An empty list means the Bridge is running and has yet to find a module.

### Troubleshooting

- **No module listed** — Check the cable, close other applications using the
  MIDI port and try again. If the NT is behind a MIDI interface, try
  `nt-bridge list --port "part of the port name" --sysex-id 0` with the NT's
  actual ID. Use the same flags with `serve`.
- **Windows** — If Device Manager shows code 10 on the disting NT audio device,
  unplug and reconnect the USB cable.
- **Linux** — You need the ALSA runtime and access to `/dev/snd/seq`. If your
  distribution grants access via the `audio` group, add your user with
  `sudo usermod -aG audio "$USER"` and log out and back in.
- **Absent or unresponsive** — `absent` means the MIDI connection went away.
  `unresponsive` means the port is present but the NT stopped answering.
  The Bridge retries automatically. Allow time for a reboot before retrying an edit.

## Using with an AI Assistant

Choose **Streamable HTTP** in your MCP client and enter
`http://127.0.0.1:3848/mcp`. For example, in Claude Code run one of these
commands on the computer running the assistant.

```sh
# Local machine
claude mcp add --transport http nt-bridge http://127.0.0.1:3848/mcp

# Another machine on your LAN (with a bearer token)
claude mcp add --transport http nt-bridge http://bridge-host:3848/mcp \
  --header "Authorization: Bearer $(cat ~/.config/nt-bridge/token)"
```

Try a first request that leaves the preset unchanged.

> List my connected NTs. Show the current preset and trace the signal path to
> Outputs 1 and 2. Tell me which slots can overwrite those buses. Make no edits.

Preset edits take effect immediately in RAM. Ask the assistant to save under
a new name when you want to keep a patch. File operations such as deleting an
SD file take effect immediately on the card.

### Install the Built-in Operator Skill (Optional)

Connected MCP assistants can read the condensed disting NT manual anytime via
`show_guide`. If your assistant also supports local Agent Skills, install the
bundled skill in one command:

```sh
nt-bridge skill --install ~/.agents/skills/disting-nt-operator
```

(The source skill also lives in
[skills/disting-nt-operator/SKILL.md](https://github.com/No-Such-Device/nt-bridge/blob/main/skills/disting-nt-operator/SKILL.md).)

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

Use `save_preset` to write a preset to the MicroSD card.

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
| `--scan-all-ids` | List every responding ID on a port. `serve` uses the first reply, so select a particular NT with `--sysex-id` |
| `--config FILE` | Path to config file (default `~/.config/nt-bridge/config.toml`) |
| `serve --listen ADDR` | Listen address (default `127.0.0.1:3848`) |
| `serve --token-file FILE` | Bearer token file (also `NT_BRIDGE_TOKEN`; required off-loopback) |

## Configuration & Network Security

Create `~/.config/nt-bridge/config.toml` to give modules friendly names or
expose the Bridge on your LAN. CLI flags override file settings. On Windows,
pass `--config` with an explicit file path if `HOME` is unset. In that case,
use a full path for `token_file` too.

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

If you enable LAN access, put a private token in the specified file and give
it only to trusted clients. A client can modify presets and SD files.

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

## Build from source

Install stable Rust with Cargo. Linux builds need ALSA headers and pkg-config
(`sudo apt install libasound2-dev pkg-config` on Ubuntu). On Windows, install the
MSVC Rust toolchain and Visual Studio Build Tools with C++ support. On macOS,
install Xcode Command Line Tools.

```sh
cargo build --locked --release
```

The executable is in `target/release/`. Follow the startup instructions above
from that directory.

On macOS 13 or later with Swift 6, run `scripts/build-macos-app.sh` after the
Cargo build to package and test `target/release/NT Bridge.app`. The app matches
the architectures of the release executable.

## Contributing & Internals

For architecture notes, design specs, running tests, wire-level SysEx tracing,
and hardware probes, see the [developer guide](https://github.com/No-Such-Device/nt-bridge/blob/main/docs/DEVELOPMENT.md).

## License

Licensed under the [MIT License](LICENSE).
