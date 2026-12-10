//! Reading the NT into model parts through its session. Read-only.

use crate::model::{AlgorithmShape, Parameter, Preset, Setting, Slot, has_dynamic_shape};
use crate::protocol::{
    self, LibraryEntry, PerfItem, SettingChild, SettingGroup, SettingValue, SlotCount, SlotHeader,
    Value, io, unit,
};
use crate::session::{Priority, Request, Session, SessionError};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("could not read the NT's reply to command {0:#04x}")]
    Malformed(u8),
}

/// Shapes already read, by algorithm guid and specifications.
pub type ShapeCache = HashMap<(String, Vec<i32>), Arc<AlgorithmShape>>;

/// Whether a shape's parameter names can differ between slots of one
/// algorithm, and change while it runs: a text parameter renames the
/// parameters it heads (e.g. naming a Mixer Stereo channel "Kick" turns
/// "1:Gain" into "Kick:Gain").
fn names_follow_text(shape: &AlgorithmShape) -> bool {
    shape
        .parameters
        .iter()
        .any(|p| p.info.unit == unit::TEXT_INPUT)
}

pub struct Reader<'a> {
    session: &'a Session,
    prio: Priority,
}

impl<'a> Reader<'a> {
    pub fn new(session: &'a Session, prio: Priority) -> Reader<'a> {
        Reader { session, prio }
    }

    async fn ask(&self, cmd: u8, payload: &[u8]) -> Result<Vec<u8>, ReadError> {
        let reply = self
            .session
            .request(Request::new(cmd, payload), self.prio)
            .await?;
        reply
            .payload()
            .map(<[u8]>::to_vec)
            .ok_or(ReadError::Malformed(cmd))
    }

    /// A reply that may be absent (`0x50`, `0x55`).
    async fn maybe(&self, cmd: u8, payload: &[u8]) -> Result<Option<Vec<u8>>, ReadError> {
        let reply = self
            .session
            .request(Request::new(cmd, payload), self.prio)
            .await?;
        Ok(reply.payload().map(<[u8]>::to_vec))
    }

    async fn decode<T>(
        &self,
        cmd: u8,
        payload: &[u8],
        f: impl Fn(&[u8]) -> Option<T>,
    ) -> Result<T, ReadError> {
        f(&self.ask(cmd, payload).await?).ok_or(ReadError::Malformed(cmd))
    }

    /// Execute a list of `Single` read requests pipelined in bounded chunks so
    /// client requests can preempt between chunks.
    async fn ask_batch(&self, reqs: Vec<(u8, Vec<u8>)>) -> Result<Vec<Vec<u8>>, ReadError> {
        if reqs.is_empty() {
            return Ok(Vec::new());
        }
        let chunk_size = self.session.pipeline_window();
        let mut out = Vec::with_capacity(reqs.len());
        for chunk in reqs.chunks(chunk_size) {
            let replies = self.session.read_batch(chunk.to_vec(), self.prio).await?;
            for ((cmd, _), reply) in chunk.iter().zip(replies) {
                let p = reply
                    .payload()
                    .map(<[u8]>::to_vec)
                    .ok_or(ReadError::Malformed(*cmd))?;
                out.push(p);
            }
        }
        Ok(out)
    }

    /// Execute a list of `Maybe` read requests (`0x50`, `0x55`) pipelined in
    /// sentinel-framed chunks so silent replies finish immediately.
    async fn maybe_batch(
        &self,
        reqs: Vec<(u8, Vec<u8>)>,
    ) -> Result<Vec<Option<Vec<u8>>>, ReadError> {
        if reqs.is_empty() {
            return Ok(Vec::new());
        }
        let chunk_size = self.session.pipeline_window().saturating_sub(1).max(1);
        let mut out = Vec::with_capacity(reqs.len());
        for chunk in reqs.chunks(chunk_size) {
            let replies = self.session.read_batch(chunk.to_vec(), self.prio).await?;
            for reply in replies {
                out.push(reply.payload().map(<[u8]>::to_vec));
            }
        }
        Ok(out)
    }

    fn slot_param(slot: u8, p: u16) -> Vec<u8> {
        let mut v = vec![slot];
        v.extend(crate::codec::encode16(p as i32));
        v
    }

    /// The buses a slot uses (`0x61`); empty if the NT does not answer.
    pub async fn bus_use(&self, slot: u8) -> Result<protocol::BusUse, ReadError> {
        let Some(r) = self.maybe(0x61, &[slot]).await? else {
            return Ok(protocol::BusUse::default());
        };
        let (s, b) = protocol::bus_use(&r).ok_or(ReadError::Malformed(0x61))?;
        if s != slot {
            return Err(ReadError::Malformed(0x61));
        }
        Ok(b)
    }

    /// Bus use (`0x61`) for several slots, pipelined.
    pub async fn bus_uses(&self, slots: &[u8]) -> Result<Vec<protocol::BusUse>, ReadError> {
        let reqs: Vec<(u8, Vec<u8>)> = slots.iter().map(|&s| (0x61, vec![s])).collect();
        let raw = self.ask_batch(reqs).await?;
        slots
            .iter()
            .zip(raw)
            .map(|(&slot, r)| {
                let (s, b) = protocol::bus_use(&r).ok_or(ReadError::Malformed(0x61))?;
                if s != slot {
                    return Err(ReadError::Malformed(0x61));
                }
                Ok(b)
            })
            .collect()
    }

    pub async fn slot_count(&self) -> Result<SlotCount, ReadError> {
        self.decode(0x60, &[], protocol::slot_count).await
    }

    pub async fn preset_name(&self) -> Result<String, ReadError> {
        self.decode(0x41, &[], protocol::preset_name).await
    }

    pub async fn unit_strings(&self) -> Result<Vec<String>, ReadError> {
        self.decode(0x48, &[], protocol::unit_strings).await
    }

    pub async fn library(&self) -> Result<Vec<LibraryEntry>, ReadError> {
        let n = self.decode(0x30, &[], protocol::algorithm_count).await?;
        let reqs: Vec<(u8, Vec<u8>)> = (0..n)
            .map(|i| (0x31, crate::codec::encode16(i as i32).to_vec()))
            .collect();
        self.ask_batch(reqs)
            .await?
            .into_iter()
            .map(|r| protocol::algorithm_info(&r).ok_or(ReadError::Malformed(0x31)))
            .collect()
    }

    /// One library entry (`0x31`).
    pub async fn algorithm(&self, index: u32) -> Result<LibraryEntry, ReadError> {
        self.decode(
            0x31,
            &crate::codec::encode16(index as i32),
            protocol::algorithm_info,
        )
        .await
    }

    /// One performance page item; `None` if unused.
    pub async fn perf_item(&self, index: u8) -> Result<Option<PerfItem>, ReadError> {
        let item = self.decode(0x57, &[index], protocol::perf_item).await?;
        if item.index != index {
            return Err(ReadError::Malformed(0x57));
        }
        Ok(item.used.then_some(item))
    }

    /// One parameter's mappings, active or not.
    pub async fn mapping(&self, slot: u8, parameter: u16) -> Result<protocol::Mapping, ReadError> {
        let (n, m) = self
            .decode(0x4B, &Self::slot_param(slot, parameter), protocol::mapping)
            .await?;
        if n != parameter {
            return Err(ReadError::Malformed(0x4B));
        }
        Ok(m)
    }

    pub async fn bus_names(&self) -> Result<Vec<String>, ReadError> {
        self.decode(0x59, &[1], protocol::bus_names).await
    }

    pub async fn perf_items(&self) -> Result<Vec<PerfItem>, ReadError> {
        let reqs: Vec<(u8, Vec<u8>)> = (0..protocol::PERF_ITEMS).map(|i| (0x57, vec![i])).collect();
        let raw = self.ask_batch(reqs).await?;
        let mut out = Vec::new();
        for (i, r) in (0..protocol::PERF_ITEMS).zip(raw) {
            let item = protocol::perf_item(&r).ok_or(ReadError::Malformed(0x57))?;
            if item.index != i {
                return Err(ReadError::Malformed(0x57));
            }
            if item.used {
                out.push(item);
            }
        }
        Ok(out)
    }

    pub async fn slot_header(&self, slot: u8) -> Result<SlotHeader, ReadError> {
        self.decode(0x40, &[slot], protocol::slot_header).await
    }

    /// Slot headers `0..count`, pipelined.
    pub async fn slot_headers(&self, count: u8) -> Result<Vec<SlotHeader>, ReadError> {
        let reqs: Vec<(u8, Vec<u8>)> = (0..count).map(|s| (0x40, vec![s])).collect();
        self.ask_batch(reqs)
            .await?
            .into_iter()
            .map(|r| protocol::slot_header(&r).ok_or(ReadError::Malformed(0x40)))
            .collect()
    }

    /// The NT's settings, by ID: the menu tree (`0x63`), then each one's
    /// description (`0x64`) and value (`0x65`). Empty for a settings
    /// protocol other than version 1.
    pub async fn settings(&self) -> Result<Vec<Setting>, ReadError> {
        // Firmware without the settings protocol may not answer at all.
        let tree = match self.ask(0x63, &[]).await {
            Err(ReadError::Session(SessionError::NoReply)) => return Ok(vec![]),
            r => r?,
        };
        let Some((count, groups)) = protocol::setting_groups(&tree) else {
            return Ok(vec![]);
        };
        let mut paths = HashMap::new();
        setting_paths(&groups, 0, &mut vec![], &mut vec![], &mut paths);
        let info_reqs: Vec<(u8, Vec<u8>)> = (0..count)
            .map(|id| (0x64, crate::codec::encode16(id as i32).to_vec()))
            .collect();
        let infos: Vec<protocol::SettingInfo> = self
            .ask_batch(info_reqs)
            .await?
            .into_iter()
            .map(|r| protocol::setting_info(&r).ok_or(ReadError::Malformed(0x64)))
            .collect::<Result<_, _>>()?;
        let id_kinds: Vec<(u16, u8)> = infos.iter().map(|i| (i.id, i.kind)).collect();
        let values = self.setting_values(&id_kinds).await?;
        let out = infos
            .into_iter()
            .zip(values)
            .map(|(info, value)| Setting {
                group: paths.remove(&info.id).unwrap_or_default(),
                info,
                value,
            })
            .collect();
        Ok(out)
    }

    /// One setting's value (`0x65`); `kind` is its type.
    pub async fn setting_value(&self, id: u16, kind: u8) -> Result<SettingValue, ReadError> {
        let p = crate::codec::encode16(id as i32);
        let (got, v) = self
            .decode(0x65, &p, |r| protocol::setting_value(r, kind))
            .await?;
        if got != id {
            return Err(ReadError::Malformed(0x65));
        }
        Ok(v)
    }

    /// Values (`0x65`) for a batch of `(id, kind)` settings, pipelined.
    pub async fn setting_values(
        &self,
        items: &[(u16, u8)],
    ) -> Result<Vec<SettingValue>, ReadError> {
        let reqs: Vec<(u8, Vec<u8>)> = items
            .iter()
            .map(|&(id, _)| (0x65, crate::codec::encode16(id as i32).to_vec()))
            .collect();
        let raw = self.ask_batch(reqs).await?;
        items
            .iter()
            .zip(raw)
            .map(|(&(id, kind), r)| {
                let (got, v) =
                    protocol::setting_value(&r, kind).ok_or(ReadError::Malformed(0x65))?;
                if got != id {
                    return Err(ReadError::Malformed(0x65));
                }
                Ok(v)
            })
            .collect()
    }

    pub async fn values(&self, slot: u8) -> Result<Vec<Value>, ReadError> {
        Ok(self.decode(0x44, &[slot], protocol::all_values).await?.1)
    }

    /// Display text of every string-valued parameter in the slot.
    pub async fn value_strings(
        &self,
        slot: u8,
        shape: &AlgorithmShape,
    ) -> Result<BTreeMap<u16, String>, ReadError> {
        self.value_strings_raw(slot, shape, &[], None).await
    }

    /// Display text of the slot's string-valued parameters, plus an updated
    /// shape if any `TEXT_INPUT` parameter's text changed (which renames the
    /// parameters it heads). When `prev` is given (`(old_values, old_strings)`),
    /// `0x50` is sent only when the raw value changed, the cached string is
    /// empty or missing, or the parameter is `TEXT_INPUT`.
    pub async fn read_value_strings(
        &self,
        slot: u8,
        shape: &Arc<AlgorithmShape>,
        values: &[Value],
        prev: Option<(&[Value], &BTreeMap<u16, String>)>,
    ) -> Result<(BTreeMap<u16, String>, Arc<AlgorithmShape>), ReadError> {
        let strings = self.value_strings_raw(slot, shape, values, prev).await?;
        let updated_shape = match prev {
            Some((_, old_strings)) => {
                let renamed = shape.parameters.iter().any(|p| {
                    p.info.unit == unit::TEXT_INPUT
                        && old_strings.get(&p.info.number) != strings.get(&p.info.number)
                });
                if renamed {
                    self.own_names(slot, shape).await?
                } else {
                    shape.clone()
                }
            }
            None => shape.clone(),
        };
        Ok((strings, updated_shape))
    }

    async fn value_strings_raw(
        &self,
        slot: u8,
        shape: &AlgorithmShape,
        values: &[Value],
        prev: Option<(&[Value], &BTreeMap<u16, String>)>,
    ) -> Result<BTreeMap<u16, String>, ReadError> {
        let mut out = BTreeMap::new();
        let mut to_fetch = Vec::new();
        for p in shape
            .parameters
            .iter()
            .filter(|p| unit::is_string_valued(p.info.unit))
        {
            let n = p.info.number;
            if let Some((old_values, old_strings)) = prev {
                let value_same = old_values
                    .get(n as usize)
                    .is_some_and(|ov| Some(ov) == values.get(n as usize));
                if p.info.unit != unit::TEXT_INPUT
                    && value_same
                    && let Some(cached) = old_strings.get(&n)
                    && !cached.is_empty()
                {
                    out.insert(n, cached.clone());
                    continue;
                }
            }
            to_fetch.push(n);
        }
        let reqs: Vec<(u8, Vec<u8>)> = to_fetch
            .iter()
            .map(|&n| (0x50, Self::slot_param(slot, n)))
            .collect();
        for (n, reply) in to_fetch.into_iter().zip(self.maybe_batch(reqs).await?) {
            if let Some(r) = reply {
                let (got, s) = protocol::value_string(&r).ok_or(ReadError::Malformed(0x50))?;
                if got != n {
                    return Err(ReadError::Malformed(0x50));
                }
                out.insert(got, s);
            }
        }
        Ok(out)
    }

    /// Active mappings of every parameter in the slot.
    pub async fn mappings(
        &self,
        slot: u8,
        params: u16,
    ) -> Result<BTreeMap<u16, protocol::Mapping>, ReadError> {
        Ok(self
            .mappings_until(slot, params, &|| false)
            .await?
            .unwrap_or_default())
    }

    /// Like `mappings`, but gives up (`None`) as soon as `stop` says so.
    pub async fn mappings_until(
        &self,
        slot: u8,
        params: u16,
        stop: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<Option<BTreeMap<u16, protocol::Mapping>>, ReadError> {
        let mut out = BTreeMap::new();
        let chunk_size = self.session.pipeline_window();
        let mut p = 0u16;
        while p < params {
            if stop() {
                return Ok(None);
            }
            let end = p.saturating_add(chunk_size as u16).min(params);
            let reqs: Vec<(u8, Vec<u8>)> = (p..end)
                .map(|idx| (0x4B, Self::slot_param(slot, idx)))
                .collect();
            let raw = self.ask_batch(reqs).await?;
            for (idx, r) in (p..end).zip(raw) {
                let (n, m) = protocol::mapping(&r).ok_or(ReadError::Malformed(0x4B))?;
                if n != idx {
                    return Err(ReadError::Malformed(0x4B));
                }
                if m.is_active() {
                    out.insert(idx, m);
                }
            }
            p = end;
        }
        Ok(Some(out))
    }

    /// The slot's algorithm shape, from the cache when its algorithm and
    /// specifications have been read before.
    pub async fn shape(
        &self,
        slot: u8,
        header: &SlotHeader,
        cache: &mut ShapeCache,
    ) -> Result<Arc<AlgorithmShape>, ReadError> {
        let key = (
            header.guid.clone(),
            header.specifications.clone().unwrap_or_default(),
        );
        let cacheable = !has_dynamic_shape(&header.guid);
        if cacheable && let Some(s) = cache.get(&key).cloned() {
            return self.own_names(slot, &s).await;
        }
        let n = self
            .decode(0x42, &[slot], protocol::parameter_count)
            .await?;
        let info_reqs: Vec<(u8, Vec<u8>)> =
            (0..n).map(|p| (0x43, Self::slot_param(slot, p))).collect();
        let raw_infos = self.ask_batch(info_reqs).await?;
        let mut parameters = Vec::with_capacity(n as usize);
        let mut enum_indices = Vec::new();
        for (p, r) in (0..n).zip(raw_infos) {
            let info = protocol::param_info(&r).ok_or(ReadError::Malformed(0x43))?;
            if info.number != p {
                // The model addresses parameters by position.
                return Err(ReadError::Malformed(0x43));
            }
            if info.unit == unit::ENUM {
                enum_indices.push(p);
            }
            parameters.push(Parameter {
                info,
                enums: Vec::new(),
            });
        }
        if !enum_indices.is_empty() {
            let enum_reqs: Vec<(u8, Vec<u8>)> = enum_indices
                .iter()
                .map(|&p| (0x49, Self::slot_param(slot, p)))
                .collect();
            for (p, r) in enum_indices
                .into_iter()
                .zip(self.ask_batch(enum_reqs).await?)
            {
                parameters[p as usize].enums = protocol::enum_strings(&r)
                    .ok_or(ReadError::Malformed(0x49))?
                    .1;
            }
        }
        let pages = self.decode(0x52, &[slot], protocol::pages).await?;
        let mut output_mode_links = BTreeMap::new();
        let mode_params: Vec<u16> = parameters
            .iter()
            .filter(|p| p.info.io_flags & io::OUTPUT_MODE != 0)
            .map(|p| p.info.number)
            .collect();
        if !mode_params.is_empty() {
            let mode_reqs: Vec<(u8, Vec<u8>)> = mode_params
                .iter()
                .map(|&p| (0x55, Self::slot_param(slot, p)))
                .collect();
            for r in self.maybe_batch(mode_reqs).await?.into_iter().flatten() {
                let (num, used) =
                    protocol::output_mode_usage(&r).ok_or(ReadError::Malformed(0x55))?;
                output_mode_links.insert(num, used);
            }
        }
        let shape = Arc::new(AlgorithmShape {
            parameters,
            pages,
            output_mode_links,
        });
        if cacheable {
            cache.insert(key, shape.clone());
        }
        Ok(shape)
    }

    /// `shape` with this slot's own parameter names, read again (`0x43`)
    /// where text parameters can rename them (`names_follow_text`). The same
    /// shape if they are unchanged.
    pub async fn own_names(
        &self,
        slot: u8,
        shape: &Arc<AlgorithmShape>,
    ) -> Result<Arc<AlgorithmShape>, ReadError> {
        if !names_follow_text(shape) {
            return Ok(shape.clone());
        }
        let reqs: Vec<(u8, Vec<u8>)> = shape
            .parameters
            .iter()
            .map(|p| (0x43, Self::slot_param(slot, p.info.number)))
            .collect();
        let raw = self.ask_batch(reqs).await?;
        let mut names = Vec::with_capacity(shape.parameters.len());
        for (p, r) in shape.parameters.iter().zip(raw) {
            let info = protocol::param_info(&r).ok_or(ReadError::Malformed(0x43))?;
            if info.number != p.info.number {
                return Err(ReadError::Malformed(0x43));
            }
            names.push(info.name);
        }
        if names
            .iter()
            .zip(&shape.parameters)
            .all(|(n, p)| *n == p.info.name)
        {
            return Ok(shape.clone());
        }
        let mut new = (**shape).clone();
        for (p, n) in new.parameters.iter_mut().zip(names) {
            p.info.name = n;
        }
        Ok(Arc::new(new))
    }

    /// `shape` with its enum strings read again (a bus rename changes the
    /// strings of bus parameters).
    pub async fn refresh_enums(
        &self,
        slot: u8,
        shape: &AlgorithmShape,
    ) -> Result<Arc<AlgorithmShape>, ReadError> {
        let mut shape = shape.clone();
        let enum_indices: Vec<usize> = shape
            .parameters
            .iter()
            .enumerate()
            .filter(|(_, p)| p.info.unit == unit::ENUM)
            .map(|(i, _)| i)
            .collect();
        let reqs: Vec<(u8, Vec<u8>)> = enum_indices
            .iter()
            .map(|&i| {
                (
                    0x49,
                    Self::slot_param(slot, shape.parameters[i].info.number),
                )
            })
            .collect();
        for (i, r) in enum_indices.into_iter().zip(self.ask_batch(reqs).await?) {
            shape.parameters[i].enums = protocol::enum_strings(&r)
                .ok_or(ReadError::Malformed(0x49))?
                .1;
        }
        Ok(Arc::new(shape))
    }

    /// Everything about one slot, given its header (mappings and bus use included).
    pub async fn slot_from_header(
        &self,
        slot: u8,
        header: SlotHeader,
        cache: &mut ShapeCache,
    ) -> Result<Slot, ReadError> {
        let shape = self.shape(slot, &header, cache).await?;
        let values = self.values(slot).await?;
        let value_strings = self.value_strings(slot, &shape).await?;
        let mappings = self.mappings(slot, shape.parameters.len() as u16).await?;
        let buses = self.bus_use(slot).await?;
        Ok(Slot {
            guid: header.guid,
            name: header.name,
            specifications: header.specifications.unwrap_or_default(),
            style: header.style,
            shape,
            values,
            value_strings,
            mappings,
            buses,
        })
    }

    /// The whole preset.
    pub async fn preset(&self, cache: &mut ShapeCache) -> Result<(Preset, SlotCount), ReadError> {
        let count = self.slot_count().await?;
        let name = self.preset_name().await?;
        let headers = self.slot_headers(count.slots).await?;
        let mut slots = Vec::with_capacity(headers.len());
        for (s, header) in headers.into_iter().enumerate() {
            slots.push(self.slot_from_header(s as u8, header, cache).await?);
        }
        let bus_names = self.bus_names().await?;
        let perf_items = self.perf_items().await?;
        Ok((
            Preset {
                name,
                bus_names,
                slots,
                perf_items,
            },
            count,
        ))
    }
}

/// Each setting's menu path, the root left out; the first place a setting
/// appears wins. `path` is the groups above `group`; `seen` the groups
/// visited, so a malformed tree cannot loop.
fn setting_paths(
    groups: &[SettingGroup],
    group: u8,
    path: &mut Vec<String>,
    seen: &mut Vec<u8>,
    out: &mut HashMap<u16, Vec<String>>,
) {
    if seen.contains(&group) {
        return;
    }
    seen.push(group);
    let Some(g) = groups.iter().find(|g| g.id == group) else {
        return;
    };
    if group != 0 {
        path.push(g.name.clone());
    }
    for c in &g.children {
        match *c {
            SettingChild::Setting(id) => {
                out.entry(id).or_insert_with(|| path.clone());
            }
            SettingChild::Group(sub) => setting_paths(groups, sub, path, seen, out),
        }
    }
    if group != 0 {
        path.pop();
    }
}

#[cfg(test)]
mod setting_path_tests {
    use super::setting_paths;
    use crate::protocol::{SettingChild, SettingGroup};
    use std::collections::HashMap;

    #[test]
    fn a_looping_settings_tree_ends() {
        let g = |id, name: &str, children| SettingGroup {
            id,
            name: name.into(),
            children,
        };
        let groups = vec![
            g(
                0,
                "Menu",
                vec![SettingChild::Group(0), SettingChild::Group(1)],
            ),
            g(
                1,
                "UI",
                vec![SettingChild::Setting(3), SettingChild::Group(0)],
            ),
        ];
        let mut out = HashMap::new();
        setting_paths(&groups, 0, &mut vec![], &mut vec![], &mut out);
        assert_eq!(out[&3], vec!["UI".to_string()]);
    }
}
