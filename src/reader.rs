//! Reading the NT into model parts through its session. Read-only.

use crate::model::{AlgorithmShape, Parameter, Preset, Setting, Slot};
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

/// Algorithms whose parameter list comes from the program they load (Lua
/// Script and Three Pot): two slots of one can differ, and one slot changes
/// shape when its "Program" parameter changes. Never cached.
pub fn has_dynamic_shape(guid: &str) -> bool {
    matches!(guid, "lua " | "spin")
}

/// Whether a shape's parameter names can differ between slots of one
/// algorithm, and change while it runs: a text parameter renames the
/// parameters it heads. Naming a Mixer Stereo channel "Kick" turns "1:Gain"
/// into "Kick:Gain" (checked 2026-12-09, fw 1.21.0beta; its page stays
/// "Channel 1").
pub fn names_follow_text(shape: &AlgorithmShape) -> bool {
    shape
        .parameters
        .iter()
        .any(|p| p.info.unit == unit::TEXT_INPUT)
}

/// The parameter that loads a program into a dynamic-shape algorithm.
pub const PROGRAM_PARAMETER: &str = "Program";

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

    fn slot_param(slot: u8, p: u16) -> Vec<u8> {
        let mut v = vec![slot];
        v.extend(crate::codec::encode16(p as i32));
        v
    }

    /// The buses a slot uses (`0x61`); none if the NT does not answer.
    pub async fn bus_use(&self, slot: u8) -> Result<protocol::BusUse, ReadError> {
        Ok(self
            .maybe(0x61, &[slot])
            .await?
            .and_then(|r| protocol::bus_use(&r))
            .filter(|(s, _)| *s == slot)
            .map(|(_, b)| b)
            .unwrap_or_default())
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
        let mut out = Vec::with_capacity(n as usize);
        for i in 0..n {
            out.push(
                self.decode(
                    0x31,
                    &crate::codec::encode16(i as i32),
                    protocol::algorithm_info,
                )
                .await?,
            );
        }
        Ok(out)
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
        let mut out = Vec::new();
        for i in 0..protocol::PERF_ITEMS {
            let item = self.decode(0x57, &[i], protocol::perf_item).await?;
            if item.used {
                out.push(item);
            }
        }
        Ok(out)
    }

    pub async fn slot_header(&self, slot: u8) -> Result<SlotHeader, ReadError> {
        self.decode(0x40, &[slot], protocol::slot_header).await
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
        let mut out = Vec::with_capacity(count as usize);
        for id in 0..count {
            let p = crate::codec::encode16(id as i32);
            let info = self.decode(0x64, &p, protocol::setting_info).await?;
            let value = self.setting_value(id, info.kind).await?;
            out.push(Setting {
                group: paths.remove(&id).unwrap_or_default(),
                info,
                value,
            });
        }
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

    pub async fn values(&self, slot: u8) -> Result<Vec<Value>, ReadError> {
        Ok(self.decode(0x44, &[slot], protocol::all_values).await?.1)
    }

    /// Display text of every string-valued parameter in the slot.
    pub async fn value_strings(
        &self,
        slot: u8,
        shape: &AlgorithmShape,
    ) -> Result<BTreeMap<u16, String>, ReadError> {
        self.value_strings_changed(slot, shape, &[], None).await
    }

    /// Display text of the slot's string-valued parameters. When `prev` is
    /// given (`(old_values, old_strings)`), `0x50` is sent only when the raw
    /// value changed, the cached string is empty or missing, or the parameter
    /// is `TEXT_INPUT` (whose text does not live in its raw value).
    pub async fn value_strings_changed(
        &self,
        slot: u8,
        shape: &AlgorithmShape,
        values: &[Value],
        prev: Option<(&[Value], &BTreeMap<u16, String>)>,
    ) -> Result<BTreeMap<u16, String>, ReadError> {
        let mut out = BTreeMap::new();
        for p in shape
            .parameters
            .iter()
            .filter(|p| unit::is_string_valued(p.info.unit))
        {
            let n = p.info.number;
            if let Some((old_values, old_strings)) = prev {
                let raw_same = old_values.get(n as usize).map(|v| v.raw)
                    == values.get(n as usize).map(|v| v.raw);
                if p.info.unit != unit::TEXT_INPUT
                    && raw_same
                    && let Some(cached) = old_strings.get(&n)
                    && !cached.is_empty()
                {
                    out.insert(n, cached.clone());
                    continue;
                }
            }
            if let Some(r) = self.maybe(0x50, &Self::slot_param(slot, n)).await?
                && let Some((got, s)) = protocol::value_string(&r)
            {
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
        for p in 0..params {
            if stop() {
                return Ok(None);
            }
            let (n, m) = self
                .decode(0x4B, &Self::slot_param(slot, p), protocol::mapping)
                .await?;
            if m.is_active() {
                out.insert(n, m);
            }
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
        let mut parameters = Vec::with_capacity(n as usize);
        for p in 0..n {
            let info = self
                .decode(0x43, &Self::slot_param(slot, p), protocol::param_info)
                .await?;
            if info.number != p {
                // The model addresses parameters by position.
                return Err(ReadError::Malformed(0x43));
            }
            let enums = if info.unit == unit::ENUM {
                self.decode(0x49, &Self::slot_param(slot, p), protocol::enum_strings)
                    .await?
                    .1
            } else {
                Vec::new()
            };
            parameters.push(Parameter { info, enums });
        }
        let pages = self.decode(0x52, &[slot], protocol::pages).await?;
        let mut output_mode_links = BTreeMap::new();
        for p in parameters
            .iter()
            .filter(|p| p.info.io_flags & io::OUTPUT_MODE != 0)
        {
            if let Some(r) = self
                .maybe(0x55, &Self::slot_param(slot, p.info.number))
                .await?
                && let Some((n, used)) = protocol::output_mode_usage(&r)
            {
                output_mode_links.insert(n, used);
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
        let mut names = Vec::with_capacity(shape.parameters.len());
        for p in &shape.parameters {
            let info = self
                .decode(
                    0x43,
                    &Self::slot_param(slot, p.info.number),
                    protocol::param_info,
                )
                .await?;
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

    /// `shape` once the slot's value strings went from `old` to `new`: with
    /// its names read again if a text parameter changed, as that renames
    /// the parameters it heads. Every path that reads value strings (a sweep,
    /// an edit, a tunnel write's read-back) goes through here.
    pub async fn shape_after_strings(
        &self,
        slot: u8,
        shape: &Arc<AlgorithmShape>,
        old: &BTreeMap<u16, String>,
        new: &BTreeMap<u16, String>,
    ) -> Result<Arc<AlgorithmShape>, ReadError> {
        let renamed = shape.parameters.iter().any(|p| {
            p.info.unit == unit::TEXT_INPUT && old.get(&p.info.number) != new.get(&p.info.number)
        });
        if renamed {
            self.own_names(slot, shape).await
        } else {
            Ok(shape.clone())
        }
    }

    /// `shape` with its enum strings read again (a bus rename changes the
    /// strings of bus parameters).
    pub async fn refresh_enums(
        &self,
        slot: u8,
        shape: &AlgorithmShape,
    ) -> Result<Arc<AlgorithmShape>, ReadError> {
        let mut shape = shape.clone();
        for p in shape
            .parameters
            .iter_mut()
            .filter(|p| p.info.unit == unit::ENUM)
        {
            p.enums = self
                .decode(
                    0x49,
                    &Self::slot_param(slot, p.info.number),
                    protocol::enum_strings,
                )
                .await?
                .1;
        }
        Ok(Arc::new(shape))
    }

    /// Everything about one slot. `mappings: false` keeps the previous ones.
    pub async fn slot(
        &self,
        slot: u8,
        cache: &mut ShapeCache,
        previous: Option<&Slot>,
        mappings: bool,
    ) -> Result<Slot, ReadError> {
        let header = self.slot_header(slot).await?;
        let shape = self.shape(slot, &header, cache).await?;
        let values = self.values(slot).await?;
        let value_strings = self.value_strings(slot, &shape).await?;
        let mappings = match (mappings, previous) {
            (false, Some(prev)) if prev.guid == header.guid => prev.mappings.clone(),
            _ => self.mappings(slot, shape.parameters.len() as u16).await?,
        };
        Ok(Slot {
            guid: header.guid,
            name: header.name,
            specifications: header.specifications.unwrap_or_default(),
            style: header.style,
            shape,
            values,
            value_strings,
            mappings,
            // Filled in before the slot goes into the model.
            buses: Default::default(),
        })
    }

    /// The whole preset.
    pub async fn preset(&self, cache: &mut ShapeCache) -> Result<(Preset, SlotCount), ReadError> {
        let count = self.slot_count().await?;
        let name = self.preset_name().await?;
        let mut slots = Vec::with_capacity(count.slots as usize);
        for s in 0..count.slots {
            slots.push(self.slot(s, cache, None, true).await?);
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
