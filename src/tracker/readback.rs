//! Read-back after tunnel writes (spec §10): what a tunnel client's write
//! can have changed is read again once its burst ends, and the differences
//! are recorded as the tunnel's.

use super::Tracker;
use crate::codec::{self, ReplyClass};
use crate::model::Source;
use crate::reader::{ReadError, Reader, has_dynamic_shape};
use crate::session::{Health, Priority};
use std::collections::BTreeSet;
use std::time::Duration;
use tracing::{debug, warn};

/// Quiet time after a tunnel write before reading back.
pub(super) const QUIET: Duration = Duration::from_millis(50);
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
    /// The NT's settings: one written (`0x66`), or reverted or reset
    /// (`0x67`).
    Settings,
    /// A write the Bridge cannot classify: a full value sweep.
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
        0x32..=0x35 | 0x37 | 0x38 | 0x3A => Some(Scope::Structure),
        0x66 | 0x67 => Some(Scope::Settings),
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
        let settings = scopes.contains(&Scope::Settings);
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
        if scopes.contains(&Scope::Settings) {
            self.sweep_settings(source.clone(), Priority::Background, false)
                .await?;
        }
        if scopes.contains(&Scope::Structure) {
            self.sweep_as(true, source, Priority::Background, false)
                .await?;
            return Ok(());
        }
        let swept = scopes.contains(&Scope::Unknown);
        if swept {
            // Values, value strings, names and styles of every slot.
            self.sweep_as(false, source.clone(), Priority::Background, false)
                .await?;
        }
        let session = self.session.clone();
        let reader = Reader::new(&session, Priority::Background);
        let Some(model) = self.model.as_ref() else {
            return Ok(());
        };
        let mut new = model.preset.clone();
        // Set when what was written can have changed a slot's parameters.
        let mut reshaped = false;
        for s in &scopes {
            match *s {
                Scope::Values(slot) if !swept => {
                    let Some(sl) = new.slots.get_mut(slot as usize) else {
                        continue;
                    };
                    let values = reader.values(slot).await?;
                    // A new program (Lua Script, Three Pot) brings new
                    // parameters, perhaps as many as before.
                    if values.len() != sl.shape.parameters.len() || has_dynamic_shape(&sl.guid) {
                        reshaped = true;
                        continue;
                    }
                    let strings = reader
                        .value_strings_changed(
                            slot,
                            &sl.shape,
                            &values,
                            Some((&sl.values, &sl.value_strings)),
                        )
                        .await?;
                    sl.shape = reader
                        .shape_after_strings(slot, &sl.shape, &sl.value_strings, &strings)
                        .await?;
                    sl.value_strings = strings;
                    sl.values = values;
                }
                Scope::Header(slot) if !swept => {
                    let Some(sl) = new.slots.get_mut(slot as usize) else {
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
                        continue;
                    };
                    if p as usize >= sl.shape.parameters.len() {
                        continue;
                    }
                    let m = reader.mapping(slot, p).await?;
                    if m.is_active() {
                        sl.mappings.insert(p, m);
                    } else {
                        sl.mappings.remove(&p);
                    }
                }
                Scope::Perf(item) => {
                    if item >= crate::protocol::PERF_ITEMS {
                        continue;
                    }
                    let back = reader.perf_item(item).await?;
                    new.perf_items.retain(|i| i.index != item);
                    if let Some(b) = back {
                        new.perf_items.push(b);
                        new.perf_items.sort_by_key(|i| i.index);
                    }
                }
                Scope::PresetName => new.name = reader.preset_name().await?,
                Scope::Buses => {
                    let names = reader.bus_names().await?;
                    if names != new.bus_names {
                        self.refresh_bus_enums(&reader, &mut new.slots).await?;
                        new.bus_names = names;
                    }
                }
                _ => {}
            }
        }
        self.commit(new, &source).await;
        let now = tokio::time::Instant::now();
        for s in &scopes {
            match *s {
                Scope::Values(slot) if !swept => self.fresh.mark_slot(slot as usize, now),
                Scope::Mapping(slot, p) => self.fresh.mark_param_mapping(slot as usize, p, now),
                Scope::Buses => self.fresh.mark_buses(now),
                _ => {}
            }
        }
        if reshaped {
            self.sweep_as(true, source, Priority::Background, false)
                .await?;
        }
        Ok(())
    }
}
