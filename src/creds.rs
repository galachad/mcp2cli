//! Persistent OAuth state (tokens and dynamically registered clients).
//!
//! Entries are keyed by server URL. A named profile (`--profile` / `--account`)
//! uses the key `profile::URL`; the default profile is stored under the bare URL
//! so existing `credentials.toml` files keep working.
//!
//! Stored in `credentials.toml`, separate from `servers.toml`, with 0600 permissions on Unix
//! and atomic (write-temp-then-rename) updates.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Everything we remember about one MCP server URL.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerCreds {
    // --- authorization server ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,
    /// `none`, `client_secret_basic` or `client_secret_post`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_auth_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    // --- client (only dynamically registered clients are stored as such) ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    /// True when `client_id` came from Dynamic Client Registration (reusable on next login).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub client_registered: bool,
    /// `code` or `device`: which grant the registered client was created for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_flow: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
    // --- tokens ---
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

impl ServerCreds {
    pub fn clear_tokens(&mut self) {
        self.access_token = None;
        self.refresh_token = None;
        self.expires_at = None;
        self.scope = None;
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct FileData {
    #[serde(default)]
    servers: BTreeMap<String, ServerCreds>,
}

#[derive(Debug)]
pub struct Store {
    path: PathBuf,
    data: FileData,
}

/// Default location: `$MCP2CLI_CREDENTIALS`, else `credentials.toml` next to the default config file.
pub fn default_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("MCP2CLI_CREDENTIALS").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    crate::config::default_path().map(|p| p.with_file_name("credentials.toml"))
}

/// The profile used when `--profile` / `$MCP2CLI_PROFILE` / a server default are unset.
pub const DEFAULT_PROFILE: &str = "default";

pub fn is_default_profile(profile: &str) -> bool {
    profile.is_empty() || profile == DEFAULT_PROFILE
}

/// Validate a profile name (`letter/digit` then `letter/digit/_-/.`, at most 64 characters).
pub fn normalize_profile(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        bail!("profile name is empty");
    }
    if name.len() > 64 {
        bail!("profile name is longer than 64 characters");
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_alphanumeric() {
        bail!("profile name '{name}' must start with a letter or digit");
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.') {
        bail!("profile name '{name}' may only contain letters, digits, '_', '-' and '.'");
    }
    Ok(name.to_string())
}

/// Storage key for `(profile, server URL)`. The default profile uses the bare URL.
pub fn creds_key(profile: &str, url: &str) -> String {
    if is_default_profile(profile) {
        url.to_string()
    } else {
        format!("{profile}::{url}")
    }
}

/// Inverse of [`creds_key`]. Bare URL keys (existing files) are the default profile.
pub fn parse_creds_key(key: &str) -> (&str, &str) {
    if let Some((profile, url)) = key.split_once("::") {
        if !profile.is_empty()
            && !profile.contains("://")
            && (url.contains("://") || url.is_empty())
        {
            return (profile, url);
        }
    }
    (DEFAULT_PROFILE, key)
}

impl Store {
    pub fn load(path: &Path) -> Result<Self> {
        let data = match std::fs::read_to_string(path) {
            Ok(text) => {
                warn_if_open(path);
                toml::from_str(&text)
                    .with_context(|| format!("invalid credentials file {}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => FileData::default(),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("cannot read credentials file {}", path.display()));
            }
        };
        Ok(Store {
            path: path.to_path_buf(),
            data,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get_for(&self, profile: &str, url: &str) -> Option<&ServerCreds> {
        self.data.servers.get(&creds_key(profile, url))
    }

    pub fn entry(&mut self, key: &str) -> &mut ServerCreds {
        self.data.servers.entry(key.to_string()).or_default()
    }

    pub fn entry_for(&mut self, profile: &str, url: &str) -> &mut ServerCreds {
        self.entry(&creds_key(profile, url))
    }

    pub fn remove_for(&mut self, profile: &str, url: &str) -> Option<ServerCreds> {
        self.data.servers.remove(&creds_key(profile, url))
    }

    /// `(profile, url, creds)` for every stored entry, in key order.
    pub fn iter_entries(&self) -> impl Iterator<Item = (&str, &str, &ServerCreds)> {
        self.data.servers.iter().map(|(k, v)| {
            let (p, u) = parse_creds_key(k);
            (p, u, v)
        })
    }

    pub fn save(&self) -> Result<()> {
        let text = toml::to_string_pretty(&self.data).context("cannot serialize credentials")?;
        let body = format!(
            "# mcp2cli OAuth credentials. Contains secrets: keep private (mode 0600).\n{text}"
        );
        write_atomic_private(&self.path, body.as_bytes())
            .with_context(|| format!("cannot write credentials file {}", self.path.display()))
    }
}

#[cfg(unix)]
fn warn_if_open(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.permissions().mode() & 0o077 != 0 {
            eprintln!(
                "warning: {} is readable by other users; run `chmod 600 {}`",
                path.display(),
                path.display()
            );
        }
    }
}

#[cfg(not(unix))]
fn warn_if_open(_path: &Path) {}

/// Write `data` to `path` atomically, creating the file with mode 0600 (Unix).
pub fn write_atomic_private(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "credentials.toml".into());
    let tmp = dir.join(format!(".{name}.tmp{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let result = (|| -> Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mcp2cli-creds-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn roundtrip_and_missing_file() {
        let dir = tmpdir("rt");
        let path = dir.join("sub/credentials.toml");
        let mut s = Store::load(&path).unwrap();
        assert!(s.get_for("default", "https://x/mcp").is_none());
        {
            let e = s.entry("https://x/mcp");
            e.issuer = Some("https://auth".into());
            e.client_id = Some("cid".into());
            e.client_registered = true;
            e.access_token = Some("at".into());
            e.expires_at = Some(1234);
        }
        s.save().unwrap();
        let s2 = Store::load(&path).unwrap();
        let e = s2.get_for("default", "https://x/mcp").unwrap();
        assert_eq!(e.client_id.as_deref(), Some("cid"));
        assert_eq!(e.expires_at, Some(1234));
        assert!(e.client_registered);
        assert!(e.refresh_token.is_none());
        std::fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn file_is_private_and_replaced_atomically() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmpdir("perm");
        let path = dir.join("credentials.toml");
        write_atomic_private(&path, b"first").unwrap();
        write_atomic_private(&path, b"second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // no temp files left behind
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn clear_tokens_keeps_client() {
        let mut c = ServerCreds {
            client_id: Some("c".into()),
            client_registered: true,
            access_token: Some("a".into()),
            refresh_token: Some("r".into()),
            expires_at: Some(1),
            scope: Some("s".into()),
            ..Default::default()
        };
        c.clear_tokens();
        assert!(c.access_token.is_none() && c.refresh_token.is_none() && c.expires_at.is_none());
        assert_eq!(c.client_id.as_deref(), Some("c"));
    }

    #[test]
    fn invalid_file_is_an_error() {
        let dir = tmpdir("bad");
        let path = dir.join("credentials.toml");
        std::fs::write(&path, "servers = 5").unwrap();
        assert!(Store::load(&path).is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn creds_keys_are_backward_compatible() {
        assert_eq!(creds_key("default", "https://x/mcp"), "https://x/mcp");
        assert_eq!(creds_key("", "https://x/mcp"), "https://x/mcp");
        assert_eq!(creds_key("work", "https://x/mcp"), "work::https://x/mcp");
        assert_eq!(
            parse_creds_key("https://x/mcp"),
            (DEFAULT_PROFILE, "https://x/mcp")
        );
        assert_eq!(
            parse_creds_key("work::https://x/mcp"),
            ("work", "https://x/mcp")
        );
        // IPv6 URLs contain '::' but must stay in the default profile.
        let v6 = "https://[::1]:8080/mcp";
        assert_eq!(parse_creds_key(v6), (DEFAULT_PROFILE, v6));
        assert_eq!(
            parse_creds_key("home::https://[::1]/mcp"),
            ("home", "https://[::1]/mcp")
        );
        assert_eq!(normalize_profile("  Work-1.ok_  ").unwrap(), "Work-1.ok_");
        assert!(normalize_profile("").is_err());
        assert!(normalize_profile("-lead").is_err());
        assert!(normalize_profile("has space").is_err());
        assert!(normalize_profile("bad:name").is_err());
        assert!(normalize_profile(&"a".repeat(65)).is_err());
    }

    #[test]
    fn profiles_share_a_file_and_keep_legacy_keys() {
        let dir = tmpdir("profiles");
        let path = dir.join("credentials.toml");
        std::fs::write(
            &path,
            "[servers.\"https://x/mcp\"]\naccess_token = \"legacy\"\n",
        )
        .unwrap();
        let mut s = Store::load(&path).unwrap();
        assert_eq!(
            s.get_for("default", "https://x/mcp")
                .unwrap()
                .access_token
                .as_deref(),
            Some("legacy")
        );
        s.entry_for("work", "https://x/mcp").access_token = Some("work-tok".into());
        s.save().unwrap();
        let mut s2 = Store::load(&path).unwrap();
        let entries: Vec<_> = s2
            .iter_entries()
            .map(|(p, u, c)| (p.to_string(), u.to_string(), c.access_token.clone()))
            .collect();
        assert_eq!(
            entries,
            vec![
                (
                    "default".into(),
                    "https://x/mcp".into(),
                    Some("legacy".into())
                ),
                (
                    "work".into(),
                    "https://x/mcp".into(),
                    Some("work-tok".into())
                ),
            ]
        );
        assert!(s2.remove_for("work", "https://x/mcp").is_some());
        assert!(s2.get_for("default", "https://x/mcp").is_some());
        std::fs::remove_dir_all(dir).ok();
    }
}
