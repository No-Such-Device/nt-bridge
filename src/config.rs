//! `~/.config/nt-bridge/config.toml`. Flags override it.
//!
//! ```toml
//! listen = "0.0.0.0:3848"
//! token_file = "~/.config/nt-bridge/token"
//! scan_all_ids = false
//! max_file_mib = 8
//!
//! [nts."11112-0077"]   # by serial (or 8-hex-digit device ID)
//! name = "left"
//! sysex_id = 0
//! ```

use serde::Deserialize;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// Default and maximum SD file size limit, in MiB.
pub const DEFAULT_MAX_FILE_MIB: u64 = 8;
const MAX_FILE_MIB: u64 = 50;

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub listen: Option<SocketAddr>,
    pub token_file: Option<PathBuf>,
    pub scan_all_ids: Option<bool>,
    pub max_file_mib: Option<u64>,
    /// By NT identity (serial).
    #[serde(default)]
    pub nts: BTreeMap<String, NtConfig>,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NtConfig {
    pub name: Option<String>,
    pub sysex_id: Option<u8>,
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// `~/` at the start of a path means the home directory.
fn expand(p: &Path) -> PathBuf {
    match (p.strip_prefix("~"), home()) {
        (Ok(rest), Some(h)) => h.join(rest),
        _ => p.to_path_buf(),
    }
}

fn default_path() -> Option<PathBuf> {
    home().map(|h| h.join(".config/nt-bridge/config.toml"))
}

fn valid_nt_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl Config {
    fn parse(text: &str) -> anyhow::Result<Config> {
        let c: Config = toml::from_str(text)?;
        if let Some(m) = c.max_file_mib
            && !(1..=MAX_FILE_MIB).contains(&m)
        {
            anyhow::bail!("max_file_mib must be 1–{MAX_FILE_MIB}");
        }
        let mut names = std::collections::BTreeSet::new();
        for (id, nt) in &c.nts {
            if let Some(n) = &nt.name {
                if !valid_nt_name(n) {
                    anyhow::bail!(
                        "nts.\"{id}\".name \"{n}\" must use only ASCII letters, digits, '.', '_', or '-' (and not '.' or '..')"
                    );
                }
                if !names.insert(n.as_str()) {
                    anyhow::bail!("NT name \"{n}\" is given twice");
                }
            }
            if nt.sysex_id.is_some_and(|s| s > 126) {
                anyhow::bail!("nts.\"{id}\".sysex_id must be 0–126");
            }
        }
        Ok(c)
    }

    /// `path`, or the default path if it exists, or an empty config.
    pub fn load(path: Option<&Path>) -> anyhow::Result<Config> {
        let (path, required) = match path {
            Some(p) => (expand(p), true),
            None => match default_path() {
                Some(p) => (p, false),
                None => return Ok(Config::default()),
            },
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                Config::parse(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
            }
            Err(e) if !required && e.kind() == std::io::ErrorKind::NotFound => {
                Ok(Config::default())
            }
            Err(e) => Err(anyhow::anyhow!("{}: {e}", path.display())),
        }
    }

    pub fn max_file_bytes(&self) -> usize {
        self.max_file_mib.unwrap_or(DEFAULT_MAX_FILE_MIB) as usize * (1 << 20)
    }

    pub fn scan_all(&self, flag: bool) -> bool {
        flag || self.scan_all_ids.unwrap_or(false)
    }

    pub fn nt_name(&self, identity: &str, default: impl FnOnce() -> String) -> String {
        self.nts
            .get(identity)
            .and_then(|c| c.name.clone())
            .unwrap_or_else(default)
    }

    pub fn sysex_id(&self, identity: &str, flag: Option<u8>) -> Option<u8> {
        flag.or_else(|| self.nts.get(identity).and_then(|c| c.sysex_id))
    }
}

/// The token: `--token-file`, else `NT_BRIDGE_TOKEN`, else the config's
/// token file.
pub fn token(
    flag: Option<&Path>,
    env: Option<String>,
    cfg: &Config,
) -> anyhow::Result<Option<String>> {
    let file = match (flag, env) {
        (Some(f), _) => Some(f.to_path_buf()),
        (None, Some(t)) => return Ok(Some(t.trim().to_string())),
        (None, None) => cfg.token_file.clone(),
    };
    let Some(file) = file else { return Ok(None) };
    let path = expand(&file);
    let t = std::fs::read_to_string(&path)
        .map_err(|e| anyhow::anyhow!("token file {}: {e}", path.display()))?;
    Ok(Some(t.trim().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_documented_example() {
        let c = Config::parse(
            r#"
            listen = "0.0.0.0:3848"
            token_file = "~/t"
            max_file_mib = 8
            [nts."11112-0077"]
            name = "left"
            sysex_id = 3
            "#,
        )
        .unwrap();
        assert_eq!(c.listen, Some("0.0.0.0:3848".parse().unwrap()));
        assert_eq!(c.nt_name("11112-0077", || "fallback".into()), "left");
        assert_eq!(c.sysex_id("11112-0077", None), Some(3));
        assert_eq!(c.sysex_id("11112-0077", Some(7)), Some(7));
    }

    #[test]
    fn rejects_bad_values_and_unknown_keys() {
        assert!(Config::parse("max_file_mib = 51").is_err());
        assert!(Config::parse("[nts.x]\nsysex_id = 127").is_err());
        assert!(Config::parse("lisen = \"x\"").is_err());
        assert!(Config::parse("[nts.a]\nname = \"x\"\n[nts.b]\nname = \"x\"").is_err());
        assert!(Config::parse("[nts.a]\nname = \"\"").is_err());
        assert!(Config::parse("[nts.a]\nname = \"a/b\"").is_err());
        assert!(Config::parse("[nts.a]\nname = \"a b\"").is_err());
        for bad in [".", "..", "nt?1", "nt#1", "nt%2f1", "a\\\\b"] {
            assert!(
                Config::parse(&format!("[nts.a]\nname = \"{bad}\"")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn token_sources_in_order() {
        let dir = std::env::temp_dir().join(format!("ntb-token-{}", std::process::id()));
        std::fs::write(&dir, "  from-file\n").unwrap();
        let cfg = Config {
            token_file: Some(dir.clone()),
            ..Config::default()
        };
        assert_eq!(token(None, None, &Config::default()).unwrap(), None);
        assert_eq!(
            token(None, None, &cfg).unwrap().as_deref(),
            Some("from-file")
        );
        assert_eq!(
            token(None, Some("env".into()), &cfg).unwrap().as_deref(),
            Some("env")
        );
        assert_eq!(
            token(Some(&dir), Some("env".into()), &cfg)
                .unwrap()
                .as_deref(),
            Some("from-file")
        );
        std::fs::remove_file(&dir).unwrap();
        assert!(token(Some(&dir), None, &cfg).is_err());
    }
}
