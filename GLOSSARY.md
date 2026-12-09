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
The computer physically connected to the **NT** that runs the **Bridge**: a desktop machine or a small single-board computer in or near the rack.
_Avoid_: box, Pi, server

**Remote client**:
Anything that reaches the **NT** through the **Bridge** rather than over its own USB cable: an LLM agent, or nt_helper running elsewhere.
_Avoid_: user, consumer

**NT name**:
The stable name the **Bridge** gives an **NT**, which **Remote clients** use to address it. Behind it, an **NT** is identified by its MIDI port together with its SysEx ID, because two **NTs** on separate cables can share a SysEx ID.
_Avoid_: SysEx ID, device ID (as the client-facing identity)

**NT model**:
The **Bridge**'s own representation of one **NT**'s state: its identity and settings, its algorithm library and its current preset. It changes only from what the **Bridge** observes of the **NT**, and every **Remote client** of that **NT** shares it.
_Avoid_: mirror, cache, snapshot

**Slot**:
One position in an **NT**'s preset, holding one running algorithm with its specifications, custom name, values and mappings. Slots are in processing order, and a slot is addressed by its position.
_Avoid_: algorithm index, instance

**Algorithm shape**:
The parameter layout of a **Slot**: its parameters with their ranges, units, scaling and enum strings, its pages, and its output-mode links. It is fixed when the algorithm is added (by algorithm, specifications and firmware) and stays the same while the algorithm runs, unless the algorithm is re-specified.
_Avoid_: metadata, schema, parameter list

**Confirmed change**:
A change the **Bridge** sent to an **NT** and then read back, reported with what the **NT** actually holds afterwards, including side effects on other parameters.
_Avoid_: ack, write (when the read-back is meant)
