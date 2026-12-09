# NT Bridge

A small program that sits beside a disting NT and makes it reachable from elsewhere, so a person or an agent can inspect and change the NT without being in the same room.

## Language

**NT**:
An Expert Sleepers disting NT module connected to the **Bridge**. One **Bridge** may serve several.
_Avoid_: disting, device, module (when the NT specifically is meant)

**Bridge**:
The program, running on a **Bridge host**, that holds the connection to one or more **NTs** and offers them to **Remote clients**.
_Avoid_: connector, server, proxy, daemon

**Bridge host**:
The machine physically connected to the **NT** that runs the **Bridge**, typically a small single-board computer in or near the rack.
_Avoid_: box, Pi (unless the hardware is meant)

**Remote client**:
Anything that reaches the **NT** through the **Bridge** rather than over its own USB cable: an LLM agent, or nt_helper running elsewhere.
_Avoid_: user, consumer

**NT name**:
The stable name the **Bridge** gives an **NT**, which **Remote clients** use to address it. Behind it, an **NT** is identified by its MIDI port together with its SysEx ID, because two **NTs** on separate cables can share a SysEx ID.
_Avoid_: SysEx ID, device ID (as the client-facing identity)

**NT mirror**:
The **Bridge**'s live representation of one **NT**'s state (preset, slots, parameters), kept in step with the **NT** and shared by every **Remote client** of that **NT**.
_Avoid_: cache, model, snapshot
