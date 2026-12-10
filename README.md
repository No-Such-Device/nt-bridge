# NT Bridge

A command-line program that holds the USB MIDI connection to one or more
Expert Sleepers disting NT modules and makes them usable from elsewhere:

- **LLM agents** over MCP (Streamable HTTP at `/mcp`): read the preset, slots,
  parameters, mappings and routing; make edits that are confirmed by reading
  them back; manage SD files, take screenshots, install plug-ins.
- **nt_helper on another machine** over a SysEx tunnel: a WebSocket per NT at
  `/nts/{name}/midi`, carrying MIDI as if over USB.
- **Discovery & OpenAPI** at `/nts`, `/nts/{name}`, and `/openapi.yaml`
  (`/openapi.json`): the NTs served, their status, and the machine-readable
  OpenAPI 3.1 specification emitted directly from the code.

Several clients can use one NT at once. The Bridge stays silent on USB when
idle (so USB traffic does not bleed into the NT's analog outputs) and keeps
its model fresh on demand when tools read it, on edits and tunnel writes, and
when the NT sends CC notifications.

The design is in [docs/spec/v1.md](docs/spec/v1.md), and the terms it uses
are in [GLOSSARY.md](GLOSSARY.md).

## Requirements

- macOS. Linux and Windows are planned. On other platforms NTs can be named
  with `--port`, but no serial numbers or hotplug are available.
- disting NT firmware 1.21 or later. Older NTs are listed as `unsupported`
  and pass through the tunnel, but have no model and no MCP tools.
- Rust (edition 2024) to build.

## Build

```sh
cargo build --release
```

The binary is `target/release/nt-bridge`.

## Use

```sh
nt-bridge list     # the NTs on USB: name, serial, SysEx ID, firmware
nt-bridge serve    # serve them on 127.0.0.1:3848 until Ctrl-C or SIGTERM
nt-bridge openapi  # emit openapi.yaml from the code (add --json for JSON)
nt-bridge skill    # print the built-in disting NT operator skill (or --install DIR)
```

`serve` follows NTs that are unplugged, rebooted or plugged in while it runs.
An NT that goes away keeps its name and model, shows as `absent`, and is read
in full when it returns, with the differences reported as changes.

Options, before or after the command:

| Option | Meaning |
|---|---|
| `--port TEXT` | only the MIDI port whose name contains TEXT; works for any port, e.g. an NT behind a MIDI interface |
| `--nt NAME` | only the NT with this name (e.g. `nt-0077`) or serial |
| `--sysex-id N` | address the NT at this SysEx ID instead of scanning |
| `--scan-all-ids` | try every SysEx ID, to find several NTs on one port |
| `--config FILE` | configuration file (default `~/.config/nt-bridge/config.toml`) |
| `serve --listen ADDR` | address to listen on (default `127.0.0.1:3848`) |
| `serve --token-file FILE` | bearer token file; also `NT_BRIDGE_TOKEN`. Required for any address other than loopback |

Logging goes to stderr, at `info` for `serve`. Set `RUST_LOG` to change it,
e.g. `RUST_LOG=nt_bridge=debug`. `RUST_LOG=info,nt_bridge::session=trace`
logs every SysEx message sent to the NT.

### Configuration

```toml
# ~/.config/nt-bridge/config.toml; flags override it
listen = "0.0.0.0:3848"
token_file = "~/.config/nt-bridge/token"
scan_all_ids = false
max_file_mib = 8           # largest SD file the tools accept, 1–50

[nts."11112-0077"]         # by serial (or 8-hex-digit device ID)
name = "left"
sysex_id = 0
```

NTs are named `nt-` plus the last four characters of their serial (e.g.
`nt-0077`) unless the configuration names them.

### Security

On loopback the Bridge needs no token, but it checks the `Host` and `Origin`
headers, so a web page cannot reach it. Any other address needs a token,
which clients send as `Authorization: Bearer …` on every endpoint. There is
no TLS: to reach the Bridge from off the LAN, use Tailscale or another VPN.

## Connecting an agent

Add the Bridge as an HTTP MCP server. For Claude Code:

```sh
claude mcp add --transport http nt-bridge http://127.0.0.1:3848/mcp
# with a token:
claude mcp add --transport http nt-bridge http://bridge-host:3848/mcp \
  --header "Authorization: Bearer $(cat ~/.config/nt-bridge/token)"
```

The tools (every one takes an optional `nt` when several NTs are served):

| Area | Tools |
|---|---|
| Guide & NTs | `show_guide`, `list_nts`, `changes_since`, `refresh` |
| Reading | `show_preset`, `show_slot`, `show_parameter`, `search_parameters`, `list_algorithms`, `show_routing`, `show_settings` |
| Values and mappings | `set_parameter`, `set_mapping`, `rename_slot`, `set_visual_style` |
| Slots | `add_algorithm`, `remove_algorithm`, `move_algorithm`, `respecify_algorithm` |
| Presets and buses | `new_preset`, `load_preset`, `save_preset`, `rename_preset`, `rename_bus`, `reset_bus_name`, `set_display_mode` |
| The module | `show_screen`, `show_cpu`, `check_memory`, `remote_control`, `focus_parameter`, `wake`, `set_setting`, `revert_settings`, `send_tuning` |
| SD card | `list_sd`, `read_sd_file`, `write_sd_file`, `delete_sd_file`, `make_sd_directory`, `rename_sd`, `remount_sd`, `install_plugin` |

Every edit is a **confirmed change**: the Bridge writes, reads the result back
and replies with what the NT now holds, or with `not_confirmed` if it did not
take. Slot edits take `expect: {guid, specifications}`, so an edit to a slot
that changed under the agent is refused, and `set_parameter` can take the
value it expects to replace. Replies carry the model's `revision`;
`changes_since` returns what changed after one, and whether an agent, the
tunnel or the front panel changed it.

The repo also bundles the condensed official manual as a ready-to-use Agent Skill in [`skills/disting-nt-operator/SKILL.md`](skills/disting-nt-operator/SKILL.md). Agents connected over MCP can read the exact same guide via `show_guide`, or you can install the skill into your agent's skill directory with:

```sh
nt-bridge skill --install ~/.agents/skills/disting-nt-operator
```

## Connecting nt_helper

The tunnel is `ws://bridge-host:3848/nts/{name}/midi`; nt_helper does not
connect to it yet. Each WebSocket binary frame carries
one MIDI message. The Bridge rewrites the SysEx ID so the client can use any,
sends each reply only to the client that asked, and reads back what tunnel
writes changed so agents see them too. `GET /nts` lists the names.

## Development

```sh
cargo test            # unit tests, with simulated NTs; no hardware needed
cargo clippy --all-targets
```

The `examples/` directory holds checks that need a real NT on USB. Run them on
a scratch preset; some write to it:

| Example | What it checks |
|---|---|
| `reply_check` | the protocol's reply table |
| `edit_check` | confirmed edits of every kind |
| `settle_probe` | how long structural writes take to show |
| `model_watch` | the live model and its events |
| `tunnel_check` | the tunnel against a running `serve` |
| `hotplug_probe` | how CoreMIDI shows devices coming and going; `reboot` reboots the NT |
| `program_probe` | how long a Lua Script slot takes to load a program |
| `silence_probe` | repeats the unpaced writes that once preceded the NT going silent |
| `tunnel_replies` | SD errors and unanswered reads through a running `serve`'s tunnel |
| `sd_ops_probe` | SD make directory, rename and remount, and the card after a remount (scratch directory only) |
| `tunnel_send` | sends raw requests through a running `serve`'s tunnel and prints the replies, or polls one |
