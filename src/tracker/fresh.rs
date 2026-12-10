//! On-demand freshness checks and targeted CC handling (spec §7).
//!
//! The Bridge does no background polling: USB MIDI traffic can be heard as
//! noise on the NT's analog outputs. Instead, each read tool checks just what
//! it shows (shared across tools for a short freshness window so one agent
//! turn costs one check), edits verify the target before writing, and CCs
//! from the NT re-read only the slot(s) they map to.

use super::{SyncOutcome, Tracker, program_changed};
use crate::codec::MidiMessage;
use crate::model::{NtInfo, NtModel, Source, has_dynamic_shape};
use crate::protocol::SlotHeader;
use crate::reader::{ReadError, Reader};
use crate::session::{Health, Priority, SessionError};
use crate::view::ParamRef;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::time::{Instant, sleep};
use tracing::warn;

/// Window over which incoming CCs count toward a preset-load burst (matches
/// nt_helper's `_CcNotificationDelegate`).
pub(super) const CC_BURST_WINDOW: Duration = Duration::from_millis(200);
/// More than this many distinct mapped parameters changing within
/// `CC_BURST_WINDOW` is treated as a preset load: full structure read.
pub(super) const CC_BURST_THRESHOLD: usize = 8;

/// How long after an edit the NT's CCs for what it changed are taken as its
/// echo. Measured on fw 1.21.0beta: about 1 ms after a value write, about
/// 80 ms after a preset load (2026-12-09).
pub(super) const ECHO_WINDOW: Duration = Duration::from_millis(300);

/// What a read tool needs fresh before answering.
#[derive(Debug, Clone)]
pub enum Fresh {
    /// Preset overview (`show_preset`): `0x60` + `0x41` + `0x40`×N.
    Preset,
    /// Light header-and-values check across every slot (`changes_since`,
    /// whole-preset `search_parameters`).
    Values,
    /// All slots' headers/values plus `0x59` bus names (`show_routing`).
    Routing,
    /// One slot (`show_slot`, single-slot `search_parameters`): `0x40` +
    /// `0x44` + incremental `0x50`, plus that slot's `0x4B` mappings when
    /// `detail` is set.
    Slot { slot: usize, detail: bool },
    /// One parameter (`show_parameter`): its slot's header/values, then that
    /// single parameter's `0x4B` mapping.
    Parameter { slot: usize, parameter: ParamRef },
    /// All module settings (`show_settings`): `0x65`×N.
    Settings,
}

/// When each part of the model was last checked against the NT.
#[derive(Default)]
pub(super) struct Freshness {
    preset_at: Option<Instant>,
    values_at: Option<Instant>,
    buses_at: Option<Instant>,
    mappings_at: Option<Instant>,
    settings_at: Option<Instant>,
    slots: HashMap<usize, Instant>,
    slot_mappings: HashMap<usize, Instant>,
    param_mappings: HashMap<(usize, u16), Instant>,
}

impl Freshness {
    fn is_fresh(at: Option<Instant>, now: Instant, window: Duration) -> bool {
        !window.is_zero() && at.is_some_and(|t| now.saturating_duration_since(t) < window)
    }

    pub(super) fn preset_fresh(&self, now: Instant, w: Duration) -> bool {
        Self::is_fresh(self.values_at, now, w) || Self::is_fresh(self.preset_at, now, w)
    }

    pub(super) fn values_fresh(&self, now: Instant, w: Duration) -> bool {
        Self::is_fresh(self.values_at, now, w)
    }

    pub(super) fn buses_fresh(&self, now: Instant, w: Duration) -> bool {
        Self::is_fresh(self.buses_at, now, w)
    }

    pub(super) fn slot_fresh(&self, slot: usize, now: Instant, w: Duration) -> bool {
        Self::is_fresh(self.values_at, now, w)
            || Self::is_fresh(self.slots.get(&slot).copied(), now, w)
    }

    pub(super) fn slot_mappings_fresh(&self, slot: usize, now: Instant, w: Duration) -> bool {
        Self::is_fresh(self.mappings_at, now, w)
            || Self::is_fresh(self.slot_mappings.get(&slot).copied(), now, w)
    }

    pub(super) fn param_mapping_fresh(
        &self,
        slot: usize,
        p: u16,
        now: Instant,
        w: Duration,
    ) -> bool {
        self.slot_mappings_fresh(slot, now, w)
            || Self::is_fresh(self.param_mappings.get(&(slot, p)).copied(), now, w)
    }

    pub(super) fn settings_fresh(&self, now: Instant, w: Duration) -> bool {
        Self::is_fresh(self.settings_at, now, w)
    }

    pub(super) fn mark_full(&mut self, now: Instant) {
        self.preset_at = Some(now);
        self.values_at = Some(now);
        self.buses_at = Some(now);
        self.mappings_at = Some(now);
        self.slots.clear();
        self.slot_mappings.clear();
        self.param_mappings.clear();
    }

    pub(super) fn mark_values(&mut self, now: Instant) {
        self.preset_at = Some(now);
        self.values_at = Some(now);
        self.slots.clear();
    }

    pub(super) fn mark_preset(&mut self, now: Instant) {
        self.preset_at = Some(now);
    }

    pub(super) fn mark_buses(&mut self, now: Instant) {
        self.buses_at = Some(now);
    }

    pub(super) fn mark_slot(&mut self, slot: usize, now: Instant) {
        self.slots.insert(slot, now);
    }

    pub(super) fn mark_slot_mappings(&mut self, slot: usize, now: Instant) {
        self.slot_mappings.insert(slot, now);
    }

    pub(super) fn mark_param_mapping(&mut self, slot: usize, p: u16, now: Instant) {
        self.param_mappings.insert((slot, p), now);
    }

    pub(super) fn mark_settings(&mut self, now: Instant) {
        self.settings_at = Some(now);
    }

    pub(super) fn invalidate(&mut self) {
        *self = Freshness::default();
    }
}

/// Result of checking one slot's `0x40` header against the cached model.
enum HeaderCheck {
    /// Slot matches our cached algorithm/specs (and dynamic slot name).
    Matched(SlotHeader),
    /// Out-of-bounds slot absent on the NT too (nothing to escalate).
    Missing,
    /// Mismatch or vanished slot triggered a full structure read.
    Escalated,
}

/// Which `(slot, parameter)` pairs a MIDI CC on `(channel, cc)` maps to in
/// the cached model. Matches 7-bit CC (kind 0) and 14-bit CC MSB/LSB
/// (kinds 3 and 4, where LSB is `cc + 32` for `cc < 32`).
fn cc_targets(model: &NtModel, channel: u8, cc: u8) -> Vec<(usize, u16)> {
    let mut out = Vec::new();
    for (slot_idx, slot) in model.preset.slots.iter().enumerate() {
        for (&param, mapping) in &slot.mappings {
            let Some(midi) = mapping.midi else { continue };
            if !midi.enabled || midi.channel != channel {
                continue;
            }
            let matches = match midi.kind {
                0 => midi.cc == cc,
                3 | 4 => midi.cc == cc || (midi.cc < 32 && midi.cc + 32 == cc),
                _ => false,
            };
            if matches {
                out.push((slot_idx, param));
            }
        }
    }
    out
}

impl Tracker {
    /// Make `want` fresh against the NT, respecting the freshness window.
    /// Read tools degrade gracefully to the cached model (carrying status /
    /// `stale_since`) when the NT is absent, unresponsive, or busy with a
    /// download.
    pub(super) async fn ensure_fresh(&mut self, want: Fresh) {
        if self.session.health() != Health::Responsive
            || self.session.busy_since().is_some()
            || self.model.is_none()
        {
            return;
        }
        if let Err(e) = self.ensure_fresh_inner(want).await {
            if matches!(e, ReadError::Session(SessionError::NoReply)) {
                self.structure_due = true;
            }
            warn!(error = %e, "on-demand read failed");
        }
    }

    async fn ensure_fresh_inner(&mut self, want: Fresh) -> Result<(), ReadError> {
        if self.needs_full_read || self.structure_due {
            self.sync_preset(true, Source::Outside, Priority::Client, false)
                .await?;
            if self.settings_due {
                self.sync_settings(Source::Outside, Priority::Client, false)
                    .await?;
                self.settings_due = false;
            }
        }
        let w = self.cfg.fresh_for;
        match want {
            Fresh::Preset => {
                if self.fresh.preset_fresh(Instant::now(), w) {
                    return Ok(());
                }
                self.fresh_preset().await
            }
            Fresh::Values => {
                if self.fresh.values_fresh(Instant::now(), w) {
                    return Ok(());
                }
                self.sync_values_or_escalate(Source::Outside, Priority::Client)
                    .await
            }
            Fresh::Routing => {
                if !self.fresh.values_fresh(Instant::now(), w) {
                    self.sync_values_or_escalate(Source::Outside, Priority::Client)
                        .await?;
                }
                if !self.fresh.buses_fresh(Instant::now(), w) {
                    self.fresh_buses().await?;
                }
                Ok(())
            }
            Fresh::Slot { slot, detail } => {
                self.fresh_slot(slot, detail, Priority::Client, false)
                    .await?;
                Ok(())
            }
            Fresh::Parameter { slot, parameter } => {
                self.fresh_slot(slot, false, Priority::Client, false)
                    .await?;
                let target = self
                    .model
                    .as_ref()
                    .and_then(|m| m.preset.slots.get(slot))
                    .and_then(|s| crate::view::parameter(s, &parameter).ok());
                if let Some(n) = target
                    && !self.fresh.param_mapping_fresh(slot, n, Instant::now(), w)
                {
                    self.fresh_param_mapping(slot, n).await?;
                }
                Ok(())
            }
            Fresh::Settings => {
                if !self.fresh.settings_fresh(Instant::now(), w) {
                    self.sync_settings(Source::Outside, Priority::Client, false)
                        .await?;
                }
                Ok(())
            }
        }
    }

    /// Light values read across all slots; if a slot vanishes mid-read
    /// (`NoReply`), immediately re-read the structure so the caller gets a
    /// consistent model without marking the NT unresponsive.
    pub(super) async fn sync_values_or_escalate(
        &mut self,
        source: Source,
        prio: Priority,
    ) -> Result<(), ReadError> {
        match self.sync_preset(false, source.clone(), prio, false).await {
            Ok(_) => Ok(()),
            Err(ReadError::Session(SessionError::NoReply)) => {
                self.sync_preset(true, source, prio, false).await?;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Light preset-overview check: `0x60` + `0x41` + `0x40`×N. Escalates to
    /// a full read if the slot count, preset name, any slot's GUID or
    /// specifications, or a dynamic slot's name changed.
    async fn fresh_preset(&mut self) -> Result<(), ReadError> {
        let Some(old) = self.model.as_ref().map(|m| m.preset.clone()) else {
            return Ok(());
        };
        let session = self.session.clone();
        let reader = Reader::new(&session, Priority::Client);
        let count = reader.slot_count().await?;
        let name = reader.preset_name().await?;
        if name != old.name || count.slots as usize != old.slots.len() {
            self.sync_preset(true, Source::Outside, Priority::Client, false)
                .await?;
            return Ok(());
        }
        let mut headers = Vec::with_capacity(count.slots as usize);
        for s in 0..count.slots {
            match reader.slot_header(s).await {
                Ok(h) => headers.push(h),
                Err(ReadError::Session(SessionError::NoReply)) => {
                    self.sync_preset(true, Source::Outside, Priority::Client, false)
                        .await?;
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        let changed_structure = headers.iter().zip(&old.slots).any(|(h, p)| {
            h.guid != p.guid
                || h.specifications.as_deref().unwrap_or_default() != p.specifications
                || (has_dynamic_shape(&h.guid) && h.name != p.name)
        });
        if changed_structure {
            self.sync_preset(true, Source::Outside, Priority::Client, false)
                .await?;
            return Ok(());
        }
        let mut new = old;
        for (slot, h) in new.slots.iter_mut().zip(headers) {
            slot.name = h.name;
            slot.style = h.style;
        }
        let mut info_changed = false;
        if let Some(m) = self.model.as_mut() {
            let info = NtInfo {
                sysex_id: session.sysex_id(),
                io: count.io.or(m.info.io),
                ..m.info.clone()
            };
            info_changed = info != m.info;
            m.info = info;
        }
        self.commit(new, &Source::Outside).await;
        if info_changed {
            self.publish();
        }
        self.fresh.mark_preset(Instant::now());
        Ok(())
    }

    async fn fresh_buses(&mut self) -> Result<(), ReadError> {
        let Some(old) = self.model.as_ref().map(|m| m.preset.clone()) else {
            return Ok(());
        };
        let session = self.session.clone();
        let reader = Reader::new(&session, Priority::Client);
        let names = reader.bus_names().await?;
        if names != old.bus_names {
            let mut new = old;
            if !new.bus_names.is_empty() {
                match self.refresh_bus_enums(&reader, &mut new.slots).await {
                    Ok(()) => {}
                    Err(ReadError::Session(SessionError::NoReply)) => {
                        self.sync_preset(true, Source::Outside, Priority::Client, false)
                            .await?;
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                }
            }
            new.bus_names = names;
            self.commit(new, &Source::Outside).await;
        }
        self.fresh.mark_buses(Instant::now());
        Ok(())
    }

    /// Read one slot's `0x40` header and verify it still matches the cached
    /// slot's algorithm, specifications, and (for dynamic slots) name.
    /// Escalates to a full structure read on any mismatch or vanished slot.
    async fn read_matching_header(
        &mut self,
        slot: usize,
        prio: Priority,
    ) -> Result<HeaderCheck, ReadError> {
        if slot >= 127 {
            return Ok(HeaderCheck::Missing);
        }
        let session = self.session.clone();
        let reader = Reader::new(&session, prio);
        let cached_len = self.model.as_ref().map_or(0, |m| m.preset.slots.len());
        let header = match reader.slot_header(slot as u8).await {
            Ok(h) => h,
            Err(ReadError::Session(SessionError::NoReply)) => {
                if slot < cached_len {
                    self.sync_preset(true, Source::Outside, prio, false).await?;
                    return Ok(HeaderCheck::Escalated);
                }
                return Ok(HeaderCheck::Missing);
            }
            Err(e) => return Err(e),
        };
        if slot >= cached_len {
            self.sync_preset(true, Source::Outside, prio, false).await?;
            return Ok(HeaderCheck::Escalated);
        }
        let prev = &self.model.as_ref().unwrap().preset.slots[slot];
        let specs = header.specifications.as_deref().unwrap_or_default();
        if header.guid != prev.guid
            || specs != prev.specifications
            || (has_dynamic_shape(&header.guid) && header.name != prev.name)
        {
            self.sync_preset(true, Source::Outside, prio, false).await?;
            return Ok(HeaderCheck::Escalated);
        }
        Ok(HeaderCheck::Matched(header))
    }

    /// Check one slot's header (`0x40`), values (`0x44`), and incremental
    /// value strings (`0x50`), plus its `0x4B` mappings when `detail` is set.
    /// Escalates to a full structure read if the slot vanished, appeared,
    /// changed algorithm/specifications/parameter count, or (for Lua Script /
    /// Three Pot) changed name or program. Returns `true` if it escalated to
    /// a full read.
    pub(super) async fn fresh_slot(
        &mut self,
        slot: usize,
        detail: bool,
        prio: Priority,
        force: bool,
    ) -> Result<bool, ReadError> {
        if slot >= 127 {
            return Ok(false);
        }
        let w = self.cfg.fresh_for;
        let now = Instant::now();
        let session = self.session.clone();
        let reader = Reader::new(&session, prio);
        if force || !self.fresh.slot_fresh(slot, now, w) {
            let header = match self.read_matching_header(slot, prio).await? {
                HeaderCheck::Matched(h) => h,
                HeaderCheck::Missing => return Ok(false),
                HeaderCheck::Escalated => return Ok(true),
            };
            let prev = self.model.as_ref().unwrap().preset.slots[slot].clone();
            let values = match reader.values(slot as u8).await {
                Ok(v) => v,
                Err(ReadError::Session(SessionError::NoReply)) => {
                    self.sync_preset(true, Source::Outside, prio, false).await?;
                    return Ok(true);
                }
                Err(e) => return Err(e),
            };
            if values.len() != prev.shape.parameters.len() {
                self.sync_preset(true, Source::Outside, prio, false).await?;
                return Ok(true);
            }
            let (value_strings, shape) = match reader
                .read_value_strings(
                    slot as u8,
                    &prev.shape,
                    &values,
                    Some((&prev.values, &prev.value_strings)),
                )
                .await
            {
                Ok(v) => v,
                Err(ReadError::Session(SessionError::NoReply)) => {
                    self.sync_preset(true, Source::Outside, prio, false).await?;
                    return Ok(true);
                }
                Err(e) => return Err(e),
            };
            if has_dynamic_shape(&header.guid) && program_changed(&prev, &values, &value_strings) {
                self.sync_preset(true, Source::Outside, prio, false).await?;
                return Ok(true);
            }
            let mut new = self.model.as_ref().unwrap().preset.clone();
            let sl = &mut new.slots[slot];
            sl.name = header.name;
            sl.style = header.style;
            sl.shape = shape;
            sl.values = values;
            sl.value_strings = value_strings;
            self.commit(new, &Source::Outside).await;
            self.fresh.mark_slot(slot, Instant::now());
        }
        if detail
            && let Some(param_count) = self
                .model
                .as_ref()
                .and_then(|m| m.preset.slots.get(slot))
                .map(|s| s.shape.parameters.len() as u16)
            && (force || !self.fresh.slot_mappings_fresh(slot, Instant::now(), w))
        {
            let mappings = match reader.mappings(slot as u8, param_count).await {
                Ok(m) => m,
                Err(ReadError::Session(SessionError::NoReply)) => {
                    self.sync_preset(true, Source::Outside, prio, false).await?;
                    return Ok(true);
                }
                Err(e) => return Err(e),
            };
            let mut new = self.model.as_ref().unwrap().preset.clone();
            new.slots[slot].mappings = mappings;
            self.commit(new, &Source::Outside).await;
            self.fresh.mark_slot_mappings(slot, Instant::now());
        }
        Ok(false)
    }

    async fn fresh_param_mapping(&mut self, slot: usize, n: u16) -> Result<(), ReadError> {
        let session = self.session.clone();
        let reader = Reader::new(&session, Priority::Client);
        let m = match reader.mapping(slot as u8, n).await {
            Ok(m) => m,
            Err(ReadError::Session(SessionError::NoReply)) => {
                self.sync_preset(true, Source::Outside, Priority::Client, false)
                    .await?;
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let Some(mut new) = self.model.as_ref().map(|m| m.preset.clone()) else {
            return Ok(());
        };
        if let Some(sl) = new.slots.get_mut(slot) {
            sl.set_mapping(n, m);
            self.commit(new, &Source::Outside).await;
            self.fresh.mark_param_mapping(slot, n, Instant::now());
        }
        Ok(())
    }

    /// Handle incoming CCs from the NT: coalesce over `hint_delay`, then
    /// re-read only the slot(s) whose MIDI mappings they match, and treat
    /// more than 8 distinct mapped parameters within 200 ms as a preset load
    /// (full read).
    ///
    /// Unmatched CCs are ignored (algorithms such as MIDI CC Generator and
    /// sequencers emit their own CCs on the same stream), as are echo CCs
    /// emitted within `ECHO_WINDOW` after the Bridge's own edits.
    pub(super) async fn handle_ccs(
        &mut self,
        first: (u8, u8),
        other: &mut broadcast::Receiver<MidiMessage>,
    ) {
        let mut ccs = BTreeSet::new();
        ccs.insert(first);
        sleep(self.cfg.hint_delay).await;
        loop {
            match other.try_recv() {
                Ok(MidiMessage::Short(m)) if m.len() >= 2 && m[0] & 0xF0 == 0xB0 => {
                    ccs.insert((m[0] & 0x0F, m[1] & 0x7F));
                }
                Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => {
                    break;
                }
            }
        }
        if self.session.health() != Health::Responsive
            || self.session.busy_since().is_some()
            || self.tunnel_due.is_some()
            || self.edits_waiting.load(Ordering::SeqCst) > 0
        {
            return;
        }
        let Some(model) = self.model.as_ref() else {
            return;
        };
        let now = Instant::now();
        self.echoes
            .retain(|_, at| now.saturating_duration_since(*at) <= ECHO_WINDOW);
        let echoed =
            |slot: usize| self.echoes.contains_key(&None) || self.echoes.contains_key(&Some(slot));
        self.cc_burst
            .retain(|_, at| now.saturating_duration_since(*at) <= CC_BURST_WINDOW);
        let mut slots = BTreeSet::new();
        for (ch, cc) in ccs {
            for (slot, param) in cc_targets(model, ch, cc) {
                if echoed(slot) {
                    continue;
                }
                slots.insert(slot);
                self.cc_burst.insert((slot, param), now);
            }
        }
        if self.cc_burst.len() > CC_BURST_THRESHOLD {
            self.cc_burst.clear();
            self.sync_background(true).await;
            return;
        }
        for slot in slots {
            match self
                .fresh_slot(slot, false, Priority::Background, true)
                .await
            {
                Ok(true) => break, // escalated to a full read
                Ok(false) => {}
                Err(e) => {
                    warn!(error = %e, slot, "CC-triggered slot read failed");
                    self.structure_due = true;
                    break;
                }
            }
        }
    }

    /// Verify the NT still matches our cached structure before applying an
    /// edit, so `expect` and `expect_value` are checked against live state.
    pub(super) async fn precheck_edit(
        &mut self,
        req: &crate::edit::EditRequest,
    ) -> Result<(), ReadError> {
        use crate::edit::Edit;
        if matches!(
            req.edit,
            Edit::AddAlgorithm { .. } | Edit::RemoveAlgorithm { .. } | Edit::MoveAlgorithm { .. }
        ) {
            // Confirm every slot's header so settle(Until::Slots) compares
            // against live hardware even if another slot changed on the panel.
            self.fresh_preset().await?;
            return Ok(());
        }
        if matches!(req.edit, Edit::RespecifyAlgorithm { .. }) {
            let session = self.session.clone();
            let reader = Reader::new(&session, Priority::Client);
            let count = reader.slot_count().await?;
            let cached = self.model.as_ref().map_or(0, |m| m.preset.slots.len());
            if count.slots as usize != cached {
                self.sync_preset(true, Source::Outside, Priority::Client, false)
                    .await?;
                return Ok(());
            }
        }
        let need_values = match &req.edit {
            Edit::SetParameter {
                slot, expect_value, ..
            } => {
                expect_value.is_some()
                    || !self
                        .fresh
                        .slot_fresh(*slot, Instant::now(), self.cfg.fresh_for)
            }
            _ => false,
        };
        if let Some(slot) = req.edit.slot() {
            if need_values {
                if self.fresh_slot(slot, false, Priority::Client, true).await? {
                    return Ok(());
                }
            } else if self.check_slot_header(slot, Priority::Client).await? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Check one slot's `0x40` header only (1 message) and escalate to a full
    /// structure read on mismatch. Returns `true` if it escalated.
    async fn check_slot_header(&mut self, slot: usize, prio: Priority) -> Result<bool, ReadError> {
        let header = match self.read_matching_header(slot, prio).await? {
            HeaderCheck::Matched(h) => h,
            HeaderCheck::Missing => return Ok(false),
            HeaderCheck::Escalated => return Ok(true),
        };
        let prev = &self.model.as_ref().unwrap().preset.slots[slot];
        if header.name != prev.name || header.style != prev.style {
            let mut new = self.model.as_ref().unwrap().preset.clone();
            new.slots[slot].name = header.name;
            new.slots[slot].style = header.style;
            self.commit(new, &Source::Outside).await;
        }
        Ok(false)
    }
}

/// Record freshness timestamps when a preset sync completed.
pub(super) fn mark_synced(fresh: &mut Freshness, structure: bool, r: &SyncOutcome) {
    if matches!(r, SyncOutcome::Done(_)) {
        let now = Instant::now();
        if structure {
            fresh.mark_full(now);
        } else {
            fresh.mark_values(now);
        }
    }
}
