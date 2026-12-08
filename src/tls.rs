//! TLS trust for HTTP clients.
//!
//! Every HTTP client trusts both the bundled Mozilla (webpki) roots and the OS
//! certificate store. On Linux the OS store honours `SSL_CERT_FILE` and
//! `SSL_CERT_DIR`; on macOS it is the keychain and on Windows the system store.
//! An extra PEM bundle can be added with `--ca-cert`, `$MCP2CLI_CA_CERT`, or
//! `ca_cert` in `servers.toml`.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// An extra CA bundle and where it was configured.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtraCa {
    pub path: PathBuf,
    /// Human label: `--ca-cert`, `MCP2CLI_CA_CERT`, or `ca_cert in servers.toml`.
    pub source: String,
}

static EXTRA: Mutex<Option<ExtraCa>> = Mutex::new(None);
static NATIVE_WARNED: AtomicBool = AtomicBool::new(false);

pub fn set_extra_ca(extra: Option<ExtraCa>) {
    *EXTRA.lock().unwrap_or_else(|e| e.into_inner()) = extra;
}

pub fn extra_ca() -> Option<ExtraCa> {
    EXTRA.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Result of probing the OS trust store (and `SSL_CERT_FILE` / `SSL_CERT_DIR`).
#[derive(Clone, Debug)]
pub struct NativeStatus {
    pub certs: usize,
    pub errors: Vec<String>,
}

pub fn native_status() -> NativeStatus {
    let loaded = rustls_native_certs::load_native_certs();
    NativeStatus {
        certs: loaded.certs.len(),
        errors: loaded.errors.iter().map(|e| e.to_string()).collect(),
    }
}

fn warn_native_once() {
    if NATIVE_WARNED.swap(true, Ordering::SeqCst) {
        return;
    }
    let st = native_status();
    if st.certs == 0 && !st.errors.is_empty() {
        eprintln!(
            "warning: could not load the OS certificate store ({}); using bundled Mozilla roots only",
            st.errors.join("; ")
        );
    } else if !st.errors.is_empty() {
        eprintln!(
            "warning: some OS certificates could not be loaded ({}); continuing with the ones that loaded and the bundled Mozilla roots",
            st.errors.join("; ")
        );
    }
}

fn load_extra_certs(extra: &ExtraCa) -> Result<Vec<reqwest::Certificate>> {
    let bytes = std::fs::read(&extra.path).with_context(|| {
        format!(
            "cannot read CA certificate {} (from {})",
            extra.path.display(),
            extra.source
        )
    })?;
    let certs = reqwest::Certificate::from_pem_bundle(&bytes).with_context(|| {
        format!(
            "invalid PEM CA bundle {} (from {}); expected one or more PEM certificates",
            extra.path.display(),
            extra.source
        )
    })?;
    if certs.is_empty() {
        bail!(
            "no certificates found in CA bundle {} (from {})",
            extra.path.display(),
            extra.source
        );
    }
    Ok(certs)
}

fn apply_extra(mut builder: reqwest::ClientBuilder) -> Result<reqwest::ClientBuilder> {
    if let Some(extra) = extra_ca() {
        for cert in load_extra_certs(&extra)? {
            builder = builder.add_root_certificate(cert);
        }
    }
    Ok(builder)
}

/// Build an HTTP client that trusts webpki roots, the OS store, and any extra CA.
///
/// If the OS store makes client construction fail, warn and retry with bundled
/// roots (plus the extra CA) only.
pub fn build_client(
    customize: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> Result<reqwest::Client> {
    warn_native_once();
    let builder = customize(apply_extra(reqwest::Client::builder())?);
    match builder.build() {
        Ok(c) => Ok(c),
        Err(first) => {
            let builder = customize(apply_extra(reqwest::Client::builder())?)
                .tls_built_in_native_certs(false);
            match builder.build() {
                Ok(c) => {
                    eprintln!(
                        "warning: could not load the OS certificate store ({first}); using bundled Mozilla roots only"
                    );
                    Ok(c)
                }
                Err(_) => Err(first).context("cannot build the HTTP client"),
            }
        }
    }
}

/// Add a hint when an error looks like a TLS trust failure.
pub fn annotate_tls_error(err: impl Into<anyhow::Error>) -> anyhow::Error {
    let err = err.into();
    let text = format!("{err:#}").to_ascii_lowercase();
    let tls = text.contains("certificate")
        || text.contains("unknownissuer")
        || text.contains("unknown issuer")
        || text.contains("invalid peer")
        || text.contains("certused")
        || (text.contains("tls") && text.contains("handshake"));
    if !tls {
        return err;
    }
    let extra = extra_ca()
        .map(|c| format!(" (extra CA: {} from {})", c.path.display(), c.source))
        .unwrap_or_default();
    err.context(format!(
        "TLS certificate verification failed{extra}; if the server uses an internal CA, pass --ca-cert <pem>, set MCP2CLI_CA_CERT, or set ca_cert in servers.toml (the OS trust store and SSL_CERT_FILE are also trusted)"
    ))
}

/// Expand `~/` and resolve a relative CA path against the config file's directory
/// when it is not found relative to the current directory.
pub fn resolve_ca_path(path: &Path, config_file: Option<&Path>) -> PathBuf {
    let expanded = expand_tilde(path);
    if expanded.is_absolute() || expanded.exists() {
        return expanded;
    }
    if let Some(dir) = config_file.and_then(Path::parent) {
        let alt = dir.join(&expanded);
        if alt.exists() {
            return alt;
        }
    }
    expanded
}

fn expand_tilde(path: &Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    let Some(rest) = s.strip_prefix("~/") else {
        return path.to_path_buf();
    };
    match std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        Some(home) => PathBuf::from(home).join(rest),
        None => path.to_path_buf(),
    }
}

/// Choose the extra CA.
///
/// Precedence: `--ca-cert`, then `$MCP2CLI_CA_CERT` (clap merges these into
/// `cli_ca`), then per-server `ca_cert`, then top-level `ca_cert`.
pub fn choose_extra_ca(
    cli_ca: Option<&Path>,
    cli_flag_present: bool,
    server_ca: Option<&str>,
    global_ca: Option<&str>,
    config_file: Option<&Path>,
) -> Option<ExtraCa> {
    if let Some(p) = cli_ca {
        let source = if cli_flag_present {
            "--ca-cert".to_string()
        } else {
            "MCP2CLI_CA_CERT".to_string()
        };
        return Some(ExtraCa {
            path: resolve_ca_path(p, config_file),
            source,
        });
    }
    if let Some(p) = server_ca.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(ExtraCa {
            path: resolve_ca_path(Path::new(p), config_file),
            source: "per-server ca_cert".to_string(),
        });
    }
    if let Some(p) = global_ca.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(ExtraCa {
            path: resolve_ca_path(Path::new(p), config_file),
            source: "ca_cert in servers.toml".to_string(),
        });
    }
    None
}

pub fn cli_flag_present() -> bool {
    std::env::args_os().any(|a| {
        let s = a.to_string_lossy();
        s == "--ca-cert" || s.starts_with("--ca-cert=")
    })
}

/// One-line doctor summary of TLS trust.
pub fn doctor_summary(extra: Option<&ExtraCa>) -> (String, Option<String>) {
    let native = native_status();
    let mut parts = vec!["bundled Mozilla roots".to_string()];
    if native.certs > 0 {
        parts.push(format!("OS trust store ({} cert(s))", native.certs));
    } else if native.errors.is_empty() {
        parts.push("OS trust store (no certificates)".to_string());
    } else {
        parts.push("OS trust store failed to load".to_string());
    }
    if let Some(f) = std::env::var_os("SSL_CERT_FILE").filter(|v| !v.is_empty()) {
        parts.push(format!("SSL_CERT_FILE={}", PathBuf::from(f).display()));
    }
    if let Some(d) = std::env::var_os("SSL_CERT_DIR").filter(|v| !v.is_empty()) {
        parts.push(format!("SSL_CERT_DIR={}", PathBuf::from(d).display()));
    }
    match extra {
        Some(c) => parts.push(format!("extra CA {} ({})", c.path.display(), c.source)),
        None => parts.push("no extra CA".to_string()),
    }
    let hint = if native.certs == 0 && !native.errors.is_empty() {
        Some(format!(
            "OS certificate store: {}",
            native.errors.join("; ")
        ))
    } else if let Some(c) = extra {
        if !c.path.exists() {
            Some(format!("extra CA file not found: {}", c.path.display()))
        } else {
            None
        }
    } else {
        None
    };
    (parts.join("; "), hint)
}
