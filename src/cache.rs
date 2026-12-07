//! Cache of `tools/list`, `resources/list` (+ templates) and `prompts/list` per server,
//! profile and endpoint, with a TTL. Lives in `$MCP2CLI_CACHE_DIR`, else
//! `$XDG_CACHE_HOME/mcp2cli`, else `~/.cache/mcp2cli` (`%LOCALAPPDATA%\mcp2cli\cache` on Windows).
//!
//! Only lists are cached, never headers, tokens or environment values. The file name is a hash
//! of the endpoint (URL or stdio command line), the config name and the profile; the file
//! stores a readable label (config name, URL without query, or the stdio program name).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::Target;

pub fn cache_dir() -> Result<PathBuf> {
    if let Some(d) = std::env::var_os("MCP2CLI_CACHE_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(d));
    }
    if cfg!(windows) {
        if let Some(d) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(d).join("mcp2cli").join("cache"));
        }
    }
    if let Some(d) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(d).join("mcp2cli"));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .context("cannot determine the cache directory; set MCP2CLI_CACHE_DIR")?;
    Ok(PathBuf::from(home).join(".cache").join("mcp2cli"))
}

fn lists_dir() -> Result<PathBuf> {
    Ok(cache_dir()?.join("lists"))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Item {
    pub fetched_unix: u64,
    pub value: Value,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Entry {
    /// Config name, URL (without query/fragment) or `stdio:<program>`.
    pub server: String,
    pub profile: String,
    /// `http` or `stdio`.
    pub transport: String,
    /// Optional client capabilities this list was fetched with (e.g. `roots,sampling`): servers
    /// may list different tools for clients that can answer sampling or roots requests.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub variant: String,
    #[serde(default)]
    pub lists: BTreeMap<String, Item>,
}

/// One server's cache file.
pub struct Cache {
    pub path: PathBuf,
    pub entry: Entry,
    /// `None` disables reads (`--refresh`) but still writes.
    pub ttl: Option<Duration>,
}

fn now() -> u64 {
    crate::jobs::now_unix()
}

/// Readable label for the cache entry (no secrets: no query strings, no stdio arguments).
pub fn label(target: &Target, name: Option<&str>) -> (String, String) {
    match (name, target) {
        (Some(n), Target::Http { .. }) => (n.to_string(), "http".into()),
        (Some(n), Target::Stdio { .. }) => (n.to_string(), "stdio".into()),
        (None, Target::Http { url, .. }) => {
            let clean = url.split(['?', '#']).next().unwrap_or(url).to_string();
            (clean, "http".into())
        }
        (None, Target::Stdio { program, .. }) => {
            let prog = Path::new(program)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| program.clone());
            (format!("stdio:{prog}"), "stdio".into())
        }
    }
}

/// Hash identifying a server endpoint + config name + profile.
pub fn key(target: &Target, name: Option<&str>, profile: &str, variant: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"mcp2cli-cache-v1\0");
    h.update(name.unwrap_or("").as_bytes());
    h.update(b"\0");
    h.update(profile.as_bytes());
    h.update(b"\0");
    if !variant.is_empty() {
        h.update(b"variant\0");
        h.update(variant.as_bytes());
        h.update(b"\0");
    }
    match target {
        Target::Http { url, .. } => {
            h.update(b"http\0");
            h.update(url.as_bytes());
        }
        Target::Stdio { program, args, .. } => {
            h.update(b"stdio\0");
            h.update(program.as_bytes());
            for a in args {
                h.update(b"\0");
                h.update(a.as_bytes());
            }
        }
    }
    h.finalize()[..12].iter().fold(String::new(), |mut s, b| {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The profile a target uses (stdio targets have none of their own: use what was resolved).
pub fn target_profile(target: &Target, fallback: &str) -> String {
    match target {
        Target::Http { profile, .. } if !profile.is_empty() => profile.clone(),
        _ => fallback.to_string(),
    }
}

impl Cache {
    pub fn open(
        target: &Target,
        name: Option<&str>,
        profile: &str,
        variant: &str,
        ttl: Option<Duration>,
    ) -> Result<Self> {
        let path = lists_dir()?.join(format!("{}.json", key(target, name, profile, variant)));
        let (server, transport) = label(target, name);
        let entry = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Entry>(&b).ok())
            .unwrap_or(Entry {
                server: server.clone(),
                profile: profile.to_string(),
                transport: transport.clone(),
                variant: variant.to_string(),
                lists: BTreeMap::new(),
            });
        Ok(Cache { path, entry, ttl })
    }

    /// A cached list if it is younger than the TTL.
    pub fn get(&self, kind: &str) -> Option<Value> {
        let ttl = self.ttl?;
        if ttl.is_zero() {
            return None;
        }
        let item = self.entry.lists.get(kind)?;
        (now().saturating_sub(item.fetched_unix) < ttl.as_secs()).then(|| item.value.clone())
    }

    pub fn put(&mut self, kind: &str, value: &Value) {
        self.entry.lists.insert(
            kind.to_string(),
            Item {
                fetched_unix: now(),
                value: value.clone(),
            },
        );
        if let Err(e) = self.save() {
            eprintln!("warning: cannot write the list cache: {e:#}");
        }
    }

    /// Forget lists (e.g. after `notifications/tools/list_changed`).
    pub fn invalidate(&mut self, kinds: &[&str]) {
        let before = self.entry.lists.len();
        for k in kinds {
            self.entry.lists.remove(*k);
        }
        if self.entry.lists.len() != before {
            let r = if self.entry.lists.is_empty() {
                std::fs::remove_file(&self.path)
                    .or_else(|e| {
                        if e.kind() == std::io::ErrorKind::NotFound {
                            Ok(())
                        } else {
                            Err(e)
                        }
                    })
                    .map_err(anyhow::Error::from)
            } else {
                self.save()
            };
            if let Err(e) = r {
                eprintln!("warning: cannot update the list cache: {e:#}");
            }
        }
    }

    fn save(&self) -> Result<()> {
        let dir = self.path.parent().context("cache path has no parent")?;
        create_private_dir(dir)?;
        let data = serde_json::to_vec(&self.entry)?;
        crate::creds::write_atomic_private(&self.path, &data)
    }
}

fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        if let Some(p) = dir.parent() {
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

/// Every cache file with its entry.
pub fn list_entries() -> Result<Vec<(PathBuf, Entry)>> {
    let dir = lists_dir()?;
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Ok(out);
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Some(entry) = std::fs::read(&p)
            .ok()
            .and_then(|b| serde_json::from_slice::<Entry>(&b).ok())
        {
            out.push((p, entry));
        }
    }
    out.sort_by(|a, b| (&a.1.server, &a.1.profile).cmp(&(&b.1.server, &b.1.profile)));
    Ok(out)
}

pub fn item_count(v: &Value) -> usize {
    v.as_array().map(Vec::len).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stdio(args: &[&str]) -> Target {
        Target::Stdio {
            program: "/usr/bin/server".into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: vec![("SECRET".into(), "value".into())],
        }
    }

    #[test]
    fn keys_and_labels() {
        let a = key(&stdio(&["--x"]), None, "default", "");
        assert_ne!(a, key(&stdio(&["--y"]), None, "default", ""));
        assert_ne!(a, key(&stdio(&["--x"]), None, "work", ""));
        assert_ne!(a, key(&stdio(&["--x"]), Some("srv"), "default", ""));
        assert_ne!(a, key(&stdio(&["--x"]), None, "default", "sampling"));
        assert_eq!(a.len(), 24);
        assert_eq!(label(&stdio(&["--token", "abc"]), None).0, "stdio:server");
        let h = Target::Http {
            url: "https://x.example/mcp?key=secret".into(),
            headers: vec![],
            oauth: Default::default(),
            profile: "default".into(),
            interactive: None,
        };
        assert_eq!(label(&h, None).0, "https://x.example/mcp");
        assert_eq!(label(&h, Some("remote")).0, "remote");
    }

    #[test]
    fn ttl_get_put_invalidate() {
        let dir = std::env::temp_dir().join(format!("mcp2cli-cache-unit-{}", std::process::id()));
        let path = dir.join("lists").join("x.json");
        let mut c = Cache {
            path: path.clone(),
            entry: Entry::default(),
            ttl: Some(Duration::from_secs(60)),
        };
        assert!(c.get("tools").is_none());
        c.put("tools", &json!([{"name": "a"}]));
        assert_eq!(c.get("tools").unwrap()[0]["name"], "a");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("value\":\"value"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        c.entry.lists.get_mut("tools").unwrap().fetched_unix = 1;
        assert!(c.get("tools").is_none(), "expired");
        c.ttl = Some(Duration::ZERO);
        assert!(c.get("tools").is_none());
        c.invalidate(&["tools"]);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
