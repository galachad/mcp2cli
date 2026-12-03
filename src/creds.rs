//! Persistent OAuth state (tokens and dynamically registered clients), keyed by server URL.
//!
//! Stored in `credentials.toml`, separate from `servers.toml`, with 0600 permissions on Unix
//! and atomic (write-temp-then-rename) updates.

use anyhow::{Context, Result};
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

    pub fn get(&self, key: &str) -> Option<&ServerCreds> {
        self.data.servers.get(key)
    }

    pub fn entry(&mut self, key: &str) -> &mut ServerCreds {
        self.data.servers.entry(key.to_string()).or_default()
    }

    pub fn remove(&mut self, key: &str) -> Option<ServerCreds> {
        self.data.servers.remove(key)
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.data.servers.keys()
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
        assert!(s.get("https://x/mcp").is_none());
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
        let e = s2.get("https://x/mcp").unwrap();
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
}
