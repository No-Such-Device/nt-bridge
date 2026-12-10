//! Read-back after tunnel writes (spec §10): what a tunnel client's write
//! can have changed is read again once its burst ends, and the differences
//! are recorded as the tunnel's.

use super::Tracker;
use crate::codec::{self, ReplyClass};
use crate::model::{Source, has_dynamic_shape};
use crate::reader::{ReadError, Reader};
use crate::session::{Health, Priority};
use std::collections::BTreeSet;
use std::time::Duration;
use tracing::{debug, warn};

/// Quiet time after a tunnel write before reading back.
pub(super) const QUIET: Duration = Duration::from_millis(50);
/// The same after a settings revert/reset (`0x67`): hardware takes ~55 ms+
/// while restarting audio before the reverted settings settle.
pub(super) const QUIET_REVERT: Duration = Duration::from_millis(300);
/// The same after a structural write, which the NT applies late (a preset
/// load takes about 250 ms, spec §6).
pub(super) const QUIET_STRUCTURAL: Duration = Duration::from_millis(500);
/// The same after a value write to a Lua Script or Three Pot slot: a new
/// program loads ~1 s after the write (measured on fw 1.21), and its
/// parameters must be put down to the tunnel, not found later as outside.
pub(super) const QUIET_PROGRAM: Duration = Duration::from_millis(1500);

/// What a write can have changed (the scope table of spec §6).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    /// One slot's values and value strings.
    Values(u8),
    Mapping(u8, u16),
    Perf(u8),
    /// One slot's name and visual style.
    Header(u8),
    PresetName,
    Buses,
    /// Algorithms added, removed, moved or re-specified; a preset loaded.
    Structure,
    /// The algorithm library changed (plug-in loaded via `0x38` or SD rescan `7A 08`).
    Library,
    /// A single NT setting written (`0x66`).
    Settings,
    /// Settings reverted or reset (`0x67`), needing a longer settle window.
    SettingsRevert,
    /// A write the Bridge cannot classify: a full values read.
    Unknown,
}

/// The scope of a request sent through the tunnel; `None` for a read, or a
/// write that changes nothing the model holds (save, display mode).
pub fn scope(cmd: u8, payload: &[u8]) -> Option<Scope> {
    let slot = payload.first().copied().unwrap_or(0);
    let param = || payload.get(1..4).and_then(codec::decode_u21).unwrap_or(0) as u16;
    match cmd {
        0x46 | 0x53 => Some(Scope::Values(slot)),
        0x4D..=0x4F => Some(Scope::Mapping(slot, param())),
        0x58 => Some(Scope::Perf(payload.get(1).copied().unwrap_or(0))),
        0x51 | 0x54 => Some(Scope::Header(slot)),
        0x47 => Some(Scope::PresetName),
        0x5A => Some(Scope::Buses),
        0x32..=0x35 | 0x37 | 0x3A => Some(Scope::Structure),
        0x38 => Some(Scope::Library),
        0x7A if payload.first() == Some(&crate::sd::op::RESCAN) => Some(Scope::Library),
        0x66 => Some(Scope::Settings),
        0x67 => Some(Scope::SettingsRevert),
        // Saves, and requests that change only what the NT shows (display
        // mode, focus, wake), its clock or its tuning: nothing the model holds.
        0x36 | 0x20 | 0x4A | 0x07 | 0x04 | 0x11 | 0x12 | 0x7F => None,
        _ => match codec::reply_class(cmd, payload) {
            ReplyClass::None | ReplyClass::Unknown { .. } | ReplyClass::Optional { .. } => {
                Some(Scope::Unknown)
            }
            ReplyClass::Single(_) | ReplyClass::Maybe { .. } => None,
        },
    }
}

impl Tracker {
    /// Note a tunnel write; the read-back waits until the burst is over.
    pub(super) fn tunnel_wrote(&mut self, s: Scope) {
        self.schedule_readback(s, Source::Tunnel);
    }

    /// Schedule a debounced read-back attributed to `source` (used by tunnel
    /// writes and `remote_control`).
    pub(super) fn schedule_readback(&mut self, s: Scope, source: Source) {
        self.readback_source = source;
        self.fresh.invalidate();
        self.tunnel.insert(s);
        let program = |s: &Scope| match s {
            Scope::Values(slot) => self
                .model
                .as_ref()
                .and_then(|m| m.preset.slots.get(*slot as usize))
                .is_some_and(|sl| has_dynamic_shape(&sl.guid)),
            _ => false,
        };
        // After a structural write the slot a value write lands on may be a
        // new Lua Script slot the model does not hold yet.
        let structure = self.tunnel.contains(&Scope::Structure);
        let values = self.tunnel.iter().any(|s| matches!(s, Scope::Values(_)));
        let quiet = if self.tunnel.iter().any(program) || (structure && values) {
            QUIET_PROGRAM
        } else if structure {
            QUIET_STRUCTURAL
        } else if self.tunnel.contains(&Scope::SettingsRevert) {
            QUIET_REVERT
        } else {
            QUIET
        };
        self.tunnel_due = Some(tokio::time::Instant::now() + quiet);
    }

    pub(super) async fn tunnel_readback(&mut self) {
        let scopes = std::mem::take(&mut self.tunnel);
        self.tunnel_due = None;
        let source = std::mem::replace(&mut self.readback_source, Source::Tunnel);
        if self.session.health() != Health::Responsive || self.model.is_none() {
            return;
        }
        let settings = scopes.contains(&Scope::Settings) || scopes.contains(&Scope::SettingsRevert);
        if let Err(e) = self.read_scopes(scopes, source).await {
            self.settings_due |= settings;
            // Most often a slot went meanwhile; the structure check reads
            // the preset as it now is.
            warn!(error = %e, "read-back after a write failed");
            self.structure_due = true;
        }
    }

    async fn read_scopes(
        &mut self,
        scopes: BTreeSet<Scope>,
        source: Source,
    ) -> Result<(), ReadError> {
        debug!(?scopes, ?source, "read-back after writes");
        if scopes.contains(&Scope::Settings) || scopes.contains(&Scope::SettingsRevert) {
            self.sync_settings(source.clone(), Priority::Background, false)
                .await?;
        }
        if scopes.contains(&Scope::Library) {
            let session = self.session.clone();
            let library = Reader::new(&session, Priority::Background)
                .library()
                .await?;
            let changed = self.model.as_ref().is_some_and(|m| m.library != library);
            if changed {
                if let Some(m) = self.model.as_mut() {
                    m.library = library;
                }
                self.publish();
            }
        }
        if scopes.contains(&Scope::Structure) {
            self.sync_preset(true, source, Priority::Background, false)
                .await?;
            return Ok(());
        }
        let swept = scopes.contains(&Scope::Unknown);
        if swept {
            // Values, value strings, names and styles of every slot; escalates
            // to a full structure read if a slot vanished mid-read.
            self.sync_values_or_escalate(source.clone(), Priority::Background)
                .await?;
        }
        let session = self.session.clone();
        let reader = Reader::new(&session, Priority::Background);
        let Some(model) = self.model.as_ref() else {
            return Ok(());
        };
        let mut new = model.preset.clone();
        // Set when what was written can have changed a slot's parameters or
        // targeted a slot/parameter outside the cached model.
        let mut reshaped = false;
        let mut read_slots = Vec::new();
        let mut read_mappings = Vec::new();
        let mut read_buses = false;
        for s in &scopes {
            match *s {
                Scope::Values(slot) if !swept => {
                    let Some(sl) = new.slots.get_mut(slot as usize) else {
                        reshaped = true;
                        continue;
                    };
                    let values = reader.values(slot).await?;
                    // A new program (Lua Script, Three Pot) brings new
                    // parameters, perhaps as many as before.
                    if values.len() != sl.shape.parameters.len() || has_dynamic_shape(&sl.guid) {
                        reshaped = true;
                        continue;
                    }
                    let (strings, shape) = reader
                        .read_value_strings(
                            slot,
                            &sl.shape,
                            &values,
                            Some((&sl.values, &sl.value_strings)),
                        )
                        .await?;
                    sl.shape = shape;
                    sl.value_strings = strings;
                    sl.values = values;
                    read_slots.push(slot as usize);
                }
                Scope::Header(slot) if !swept => {
                    let Some(sl) = new.slots.get_mut(slot as usize) else {
                        reshaped = true;
                        continue;
                    };
                    let h = reader.slot_header(slot).await?;
                    if h.guid != sl.guid
                        || h.specifications.as_deref().unwrap_or(&[]) != sl.specifications
                    {
                        reshaped = true;
                        continue;
                    }
                    sl.name = h.name;
                    sl.style = h.style;
                }
                Scope::Mapping(slot, p) => {
                    let Some(sl) = new.slots.get_mut(slot as usize) else {
                        reshaped = true;
                        continue;
                    };
                    if p as usize >= sl.shape.parameters.len() {
                        reshaped = true;
                        continue;
                    }
                    let m = reader.mapping(slot, p).await?;
                    sl.set_mapping(p, m);
                    read_mappings.push((slot as usize, p));
                }
                Scope::Perf(item) => {
                    if item >= crate::protocol::PERF_ITEMS {
                        continue;
                    }
                    let back = reader.perf_item(item).await?;
                    new.set_perf_item(item, back);
                }
                Scope::PresetName => new.name = reader.preset_name().await?,
                Scope::Buses => {
                    let names = reader.bus_names().await?;
                    if names != new.bus_names {
                        self.refresh_bus_enums(&reader, &mut new.slots).await?;
                        new.bus_names = names;
                    }
                    read_buses = true;
                }
                _ => {}
            }
        }
        self.commit(new, &source).await;
        let now = tokio::time::Instant::now();
        for slot in read_slots {
            self.fresh.mark_slot(slot, now);
        }
        for (slot, p) in read_mappings {
            self.fresh.mark_param_mapping(slot, p, now);
        }
        if read_buses {
            self.fresh.mark_buses(now);
        }
        if reshaped {
            self.sync_preset(true, source, Priority::Background, false)
                .await?;
        }
        Ok(())
    }
}
