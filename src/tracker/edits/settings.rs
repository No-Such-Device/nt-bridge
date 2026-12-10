//! Global settings (`set_setting`, `revert_settings`) and plug-in installation.

use super::{PROGRAM_POLL, SETTLE, Tracker, changes_json, invalid, not_confirmed, read_err, soft};
use crate::edit::setting::{self, SYSEX_ID_SETTING, SettingInput, SettingRef, Want};
use crate::model::Source;
use crate::protocol::{SettingInfo, SettingValue, setting_flag};
use crate::reader::Reader;
use crate::session::{Priority, SessionError};
use crate::view::{ToolError, code};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{Instant, sleep};

/// Where plug-ins live on the SD card.
const PLUGIN_DIR: &str = "/programs/plug-ins";
/// How long one SysEx ID probe waits for an answer: longer than discovery's
/// scan, which expects most IDs to be empty.
const PROBE: Duration = Duration::from_millis(200);
/// How long the NT takes to put its settings back as saved: within 55 ms
/// on hardware (four tries); until then it still answers at the old SysEx ID.
const REVERT_SETTLE: Duration = Duration::from_millis(300);

impl Tracker {
    pub(super) async fn install_plugin(
        &mut self,
        filename: &str,
        bytes: &[u8],
        overwrite: bool,
    ) -> Result<Value, ToolError> {
        let base = filename.rsplit('/').next().unwrap_or(filename);
        if !base.ends_with(".o") || base.len() < 3 || filename.starts_with('/') {
            return Err(invalid(
                "a plug-in `filename` ends in .o and must be relative to /programs/plug-ins (e.g. \"my_plugin.o\", without a leading /)",
            ));
        }
        let path = format!("{PLUGIN_DIR}/{filename}");
        crate::ops::check_path(&path)?;
        // The card ignores case, and so does this.
        let same_file = |a: &crate::protocol::LibraryEntry| {
            a.is_plugin
                && a.filename
                    .as_deref()
                    .is_some_and(|f| f.eq_ignore_ascii_case(filename))
        };
        // Replacing a plug-in a slot uses would pull it from under the
        // preset; the agent decides what to do with that preset.
        let model = self.model_ref()?;
        let guids: Vec<&str> = model
            .library
            .iter()
            .filter(|a| same_file(a))
            .map(|a| a.guid.as_str())
            .collect();
        let using: Vec<usize> = (0..model.preset.slots.len())
            .filter(|i| guids.contains(&model.preset.slots[*i].guid.as_str()))
            .collect();
        if !using.is_empty() {
            return Err(invalid(format!(
                "{filename} is in use by slot(s) {using:?}; remove them or start a new preset first"
            )));
        }
        // The NT refuses to rescan while the preset uses any plug-in.
        let plugins: Vec<usize> = (0..model.preset.slots.len())
            .filter(|i| {
                let g = &model.preset.slots[*i].guid;
                model.library.iter().any(|a| a.is_plugin && a.guid == *g)
            })
            .collect();
        if !plugins.is_empty() {
            return Err(invalid(format!(
                "the NT will not rescan its plug-ins while the preset uses one (slot(s) {plugins:?}); save the preset, start a new one, install, then load it again"
            )));
        }
        let before: std::collections::BTreeSet<String> =
            model.library.iter().map(|a| a.guid.clone()).collect();
        crate::ops::write(&self.session, &path, bytes, overwrite, usize::MAX).await?;
        // From here on the file is on the card: every error says so.
        let written = |e: ToolError| ToolError {
            current: Some(json!({ "path": path, "size": bytes.len(), "written": true })),
            message: format!("{path} was written, but {}", e.message),
            ..e
        };
        crate::ops::rescan(&self.session).await.map_err(written)?;
        // The rescan's answer does not mean the library is ready: read it
        // until two readings agree.
        let reader = Reader::new(&self.session, Priority::Client);
        let read = || async { reader.library().await.map_err(read_err).map_err(written) };
        let mut library = read().await?;
        let mut settled = false;
        for _ in 0..3 {
            let again = read().await?;
            settled = again == library;
            library = again;
            if settled {
                break;
            }
        }
        if !settled {
            return Err(written(ToolError::new(
                code::NOT_CONFIRMED,
                "the library kept changing after the rescan; read it later with list_algorithms",
            )));
        }
        let found: Vec<Value> = library
            .iter()
            .filter(|a| same_file(a))
            .map(|a| {
                json!({
                    "guid": a.guid, "name": a.name, "loaded": a.is_loaded,
                    "new": !before.contains(&a.guid),
                })
            })
            .collect();
        if let Some(m) = self.model.as_mut() {
            m.library = library;
        }
        self.publish();
        if found.is_empty() {
            return Err(written(ToolError::new(
                code::NOT_CONFIRMED,
                "after a rescan the library has no plug-in from it",
            )));
        }
        Ok(json!({ "path": path, "size": bytes.len(), "plugins": found }))
    }

    pub(super) async fn set_setting(
        &mut self,
        r: &SettingRef,
        value: &SettingInput,
        save: bool,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let (info, msg, want) = {
            let m = self.model_ref()?;
            if m.settings.is_empty() {
                return Err(invalid("this NT does not offer its settings over MIDI"));
            }
            let s = setting::find(&m.settings, r)?;
            let (msg, want) = setting::write(&s.info, value)?;
            (s.info.clone(), msg, want)
        };
        self.send(msg).await?;
        // The NT answers to a new SysEx ID at once; follow it.
        let old_id = self.session.sysex_id();
        let new_id = want
            .number()
            .filter(|_| info.name == SYSEX_ID_SETTING)
            .and_then(|n| u8::try_from(n).ok())
            .filter(|&id| id != old_id);
        let moved = match new_id {
            Some(id) => self.follow_sysex_id(id).await?,
            None => false,
        };
        if moved {
            self.publish_sysex_id();
        }
        let held = self.await_setting(&info, &want).await?;
        let changes = self.reread_settings(source).await?;
        let now = self
            .model_ref()?
            .settings
            .iter()
            .find(|s| s.info.id == info.id)
            .map(|s| s.value.clone())
            .or(held);
        let mut out = json!({ "id": info.id, "name": info.name });
        if let Some(v) = &now {
            out["display"] = json!(v.display);
            if let Some(raw) = v.raw {
                out["value"] = json!(raw);
            }
        }
        if !now.as_ref().is_some_and(|v| want.held_by(v)) {
            return Err(not_confirmed("the NT shows a different value", out));
        }
        if save {
            self.send(setting::save()).await?;
        }
        out["saved"] = json!(save);
        out["changes"] = json!(changes_json(&changes));
        let mut notes = vec![];
        if save {
            notes.push("the NT does not answer a save; it cannot be confirmed");
        }
        if info.flags & setting_flag::RESTART != 0 {
            notes.push("the NT restarts its audio for this setting");
        }
        if info.flags & setting_flag::REBOOT != 0 {
            notes.push("this setting takes effect when the NT restarts");
        }
        if moved {
            notes.push("the Bridge now addresses the NT by its new SysEx ID");
        }
        if !notes.is_empty() {
            out["note"] = json!(notes.join("; "));
        }
        Ok(out)
    }

    /// `revert_settings`: every setting back as last saved. The NT does not
    /// answer, and the Bridge cannot read the saved values, so what changed
    /// is reported but nothing is confirmed. An unsaved SysEx ID is undone
    /// too: the NT is then found at the ID it answers to.
    pub(super) async fn revert_settings(&mut self, source: &Source) -> Result<Value, ToolError> {
        if self.model_ref()?.settings.is_empty() {
            return Err(invalid("this NT does not offer its settings over MIDI"));
        }
        self.send(setting::revert()).await?;
        sleep(REVERT_SETTLE).await;
        let moved = self.find_sysex_id().await?;
        if moved {
            self.publish_sysex_id();
        }
        let changes = self.reread_settings(source).await?;
        let mut notes = vec![
            "the NT does not answer a revert, and the saved values cannot be read; changes lists what it altered",
        ];
        if moved {
            notes.push(
                "the SysEx ID went back to its saved value; the Bridge now addresses the NT by it",
            );
        }
        Ok(json!({
            "reverted": true,
            "confirmed": false,
            "sysex_id": self.session.sysex_id(),
            "changes": changes_json(&changes),
            "note": notes.join("; "),
        }))
    }

    /// Find the SysEx ID the NT answers to, for up to `SETTLE` (it may not
    /// answer while it restarts its audio): its current one first, then
    /// every other. Whether it moved.
    async fn find_sysex_id(&self) -> Result<bool, ToolError> {
        crate::discovery::find_sysex_id(&self.session, SETTLE, PROBE, PROGRAM_POLL)
            .await
            .map_err(|e| match e {
                SessionError::Unresponsive => ToolError::new(
                    code::NT_UNRESPONSIVE,
                    "the NT answers at no SysEx ID after the revert",
                ),
                other => ToolError::from_session(&other),
            })
    }

    /// Address the NT by SysEx ID `id` once it answers there (within
    /// `SETTLE`). A probe does not count as the NT not answering, so an NT
    /// that keeps its old ID is still reached there. Whether it moved.
    async fn follow_sysex_id(&self, id: u8) -> Result<bool, ToolError> {
        crate::discovery::follow_sysex_id(&self.session, id, SETTLE, PROBE, PROGRAM_POLL)
            .await
            .map_err(|e| ToolError::from_session(&e))
    }

    /// Read a setting until it holds `want`, for up to `SETTLE`: the NT may
    /// not answer while it restarts its audio. `None` if it never answered.
    async fn await_setting(
        &self,
        info: &SettingInfo,
        want: &Want,
    ) -> Result<Option<SettingValue>, ToolError> {
        let reader = Reader::new(&self.session, Priority::Client);
        let deadline = Instant::now() + SETTLE;
        let mut last = None;
        loop {
            if let Some(v) = soft(reader.setting_value(info.id, info.kind).await)? {
                if want.held_by(&v) {
                    return Ok(Some(v));
                }
                last = Some(v);
            }
            if Instant::now() >= deadline {
                return Ok(last);
            }
            sleep(PROGRAM_POLL).await;
        }
    }
}
