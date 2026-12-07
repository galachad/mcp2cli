//! `mcp2cli creds ...`: write-only storage of static credentials (HTTP headers, stdio
//! environment variables) per server and profile.
//!
//! Nothing in here prints a stored value. Values are read from a hidden prompt, stdin or an
//! environment variable, never from the command line (which would leak into shell history and
//! the process list).

use crate::format::{OutputFormat, emit};
use crate::{ServerOpts, creds, jobs};
use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::io::Read;

#[derive(Args, Debug, Clone)]
pub struct ValueArgs {
    /// Read the value from stdin (trailing newline stripped) instead of prompting
    #[arg(long, conflicts_with = "from_env")]
    stdin: bool,
    /// Read the value from this environment variable
    #[arg(long, value_name = "VAR")]
    from_env: Option<String>,
    /// Overwrite the value if one is already stored for this server/profile
    #[arg(long)]
    force: bool,
    /// Refused: values on the command line leak into shell history and `ps`
    #[arg(long, hide = true, value_name = "VALUE")]
    value: Option<String>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum CredsCmd {
    /// Store an HTTP header sent with every request to a server (write-only)
    SetHeader {
        /// Header name, e.g. Authorization or X-Api-Key (matched case-insensitively)
        name: String,
        #[command(flatten)]
        value: ValueArgs,
    },
    /// Store `Authorization: Bearer <token>` (shorthand for set-header Authorization)
    SetBearer {
        #[command(flatten)]
        value: ValueArgs,
    },
    /// Store an environment variable passed to a stdio server when it is spawned (write-only)
    SetEnv {
        /// Variable name, e.g. GITHUB_TOKEN
        name: String,
        #[command(flatten)]
        value: ValueArgs,
    },
    /// List what is stored: names, profile, timestamps and a fingerprint, never values
    #[command(visible_alias = "ls")]
    List,
    /// Delete one stored header
    UnsetHeader { name: String },
    /// Delete one stored environment variable
    UnsetEnv { name: String },
    /// Delete every stored header and variable of a server/profile
    Rm {
        /// All profiles of the server instead of just the selected one
        #[arg(long)]
        all_profiles: bool,
    },
}

/// Which stored entries a command addresses.
struct Scope {
    /// Config name (`-s`) or URL (`--http`).
    server: String,
    profile: String,
    /// `Some(true)` HTTP, `Some(false)` stdio, `None` unknown (server not in the config).
    http: Option<bool>,
    known: bool,
}

fn explicit_profile(opts: &ServerOpts) -> Result<Option<String>> {
    opts.profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(creds::normalize_profile)
        .transpose()
}

/// `strict`: the server must exist in the config (used when writing, to catch typos).
fn scope(opts: &ServerOpts, strict: bool) -> Result<Scope> {
    if opts.stdio.is_some() {
        bail!(
            "stored credentials need a named server (-s NAME) or --http URL; an ad-hoc --stdio command has no stable name"
        );
    }
    let cfg = crate::load_config_if_any(opts)?;
    if let Some(url) = &opts.http {
        let (profile, _) = crate::resolve_profile(opts, None, cfg.as_ref())?;
        return Ok(Scope {
            server: url.clone(),
            profile,
            http: Some(true),
            known: true,
        });
    }
    let Some(name) = &opts.server else {
        bail!("no server given: use -s <name> or --http <url>");
    };
    match cfg.as_ref().and_then(|c| c.servers.get(name)) {
        Some(entry) => {
            let (profile, _) = crate::resolve_profile(opts, Some(entry), cfg.as_ref())?;
            Ok(Scope {
                server: name.clone(),
                profile,
                http: Some(entry.http.is_some()),
                known: true,
            })
        }
        None if strict => {
            let defined: Vec<&str> = cfg
                .iter()
                .flat_map(|c| c.servers.keys().map(String::as_str))
                .collect();
            bail!(
                "no server '{name}' in the config file (defined: {})",
                defined.join(", ")
            )
        }
        None => Ok(Scope {
            server: name.clone(),
            profile: explicit_profile(opts)?.unwrap_or_else(|| creds::DEFAULT_PROFILE.into()),
            http: None,
            known: false,
        }),
    }
}

fn clean(mut s: String) -> String {
    while s.ends_with('\n') || s.ends_with('\r') {
        s.pop();
    }
    s
}

fn refuse_value() -> Result<()> {
    bail!(
        "refusing to take a secret from the command line: it would end up in your shell history and in `ps`. \
         Omit it to be prompted (hidden), or use --stdin or --from-env VAR"
    )
}

/// Get a secret from the hidden prompt, stdin, or an environment variable.
fn read_value(opts: &ServerOpts, label: &str, v: &ValueArgs) -> Result<String> {
    if v.value.is_some() {
        refuse_value()?;
    }
    let raw = if let Some(var) = &v.from_env {
        match std::env::var(var) {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => bail!("environment variable {var} is empty"),
            Err(_) => bail!("environment variable {var} is not set (or not valid UTF-8)"),
        }
    } else if v.stdin {
        let mut s = String::new();
        std::io::stdin()
            .read_to_string(&mut s)
            .context("cannot read the value from stdin")?;
        clean(s)
    } else {
        let cfg_interactive = crate::load_config_if_any(opts)?.and_then(|c| c.interactive);
        if !crate::want_interactive(opts, cfg_interactive) {
            bail!(
                "not interactive, so not prompting for {label}: pipe the value with --stdin or use --from-env VAR"
            );
        }
        eprint!("Value for {label} (input hidden): ");
        let s = rpassword::read_password().context("cannot read the value from the terminal")?;
        clean(s)
    };
    if raw.is_empty() {
        bail!("the value is empty; nothing stored");
    }
    Ok(raw)
}

fn check_header(name: &str, value: &str) -> Result<()> {
    reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .with_context(|| format!("'{name}' is not a valid HTTP header name"))?;
    if reqwest::header::HeaderValue::from_str(value).is_err() {
        bail!("the value is not a valid HTTP header value (visible ASCII only, no newlines)");
    }
    Ok(())
}

fn check_env_name(name: &str) -> Result<()> {
    if name.is_empty() || name.contains(['=', '\0']) || name.chars().any(char::is_whitespace) {
        bail!("'{name}' is not a valid environment variable name");
    }
    Ok(())
}

fn profile_label(p: &str) -> String {
    if creds::is_default_profile(p) {
        "default profile".into()
    } else {
        format!("profile {p}")
    }
}

pub fn run(
    opts: &ServerOpts,
    action: &CredsCmd,
    format: OutputFormat,
    jq: Option<&str>,
) -> Result<u8> {
    let path = crate::credentials_path(opts)?;
    match action {
        CredsCmd::SetHeader { name, value } => {
            set(opts, &path, Kind::Header, name.trim(), value, format, jq)
        }
        CredsCmd::SetBearer { value } => set(
            opts,
            &path,
            Kind::Bearer,
            "Authorization",
            value,
            format,
            jq,
        ),
        CredsCmd::SetEnv { name, value } => {
            set(opts, &path, Kind::Env, name.trim(), value, format, jq)
        }
        CredsCmd::List => list(opts, &path, format, jq),
        CredsCmd::UnsetHeader { name } => unset(opts, &path, Kind::Header, name.trim(), format, jq),
        CredsCmd::UnsetEnv { name } => unset(opts, &path, Kind::Env, name.trim(), format, jq),
        CredsCmd::Rm { all_profiles } => rm(opts, &path, *all_profiles, format, jq),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Header,
    Bearer,
    Env,
}

fn set(
    opts: &ServerOpts,
    path: &std::path::Path,
    kind: Kind,
    name: &str,
    v: &ValueArgs,
    format: OutputFormat,
    jq: Option<&str>,
) -> Result<u8> {
    if v.value.is_some() {
        refuse_value()?;
    }
    let sc = scope(opts, true)?;
    match (kind, sc.http) {
        (Kind::Env, Some(true)) => bail!(
            "'{}' is an HTTP server: environment variables only apply to stdio servers (use set-header / set-bearer)",
            sc.server
        ),
        (Kind::Header | Kind::Bearer, Some(false)) => bail!(
            "'{}' is a stdio server: headers only apply to HTTP servers (use set-env)",
            sc.server
        ),
        _ => {}
    }
    match kind {
        Kind::Env => check_env_name(name)?,
        _ => {
            reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("'{name}' is not a valid HTTP header name"))?;
        }
    }
    let label = match kind {
        Kind::Bearer => format!("the bearer token of {}", sc.server),
        Kind::Header => format!("header {name} of {}", sc.server),
        Kind::Env => format!("{name} of {}", sc.server),
    };
    // Fail on an existing value *before* prompting, so the user does not type a secret in vain.
    let mut store = creds::Store::load(path)?;
    if !v.force {
        let exists = store
            .static_for(&sc.server, &sc.profile)
            .is_some_and(|c| match kind {
                Kind::Env => c.env.contains_key(name),
                _ => c.headers.contains_key(&name.to_ascii_lowercase()),
            });
        if exists {
            bail!(
                "{} '{name}' is already stored for '{}' ({}); pass --force to overwrite it",
                if kind == Kind::Env {
                    "environment variable"
                } else {
                    "header"
                },
                sc.server,
                profile_label(&sc.profile)
            );
        }
    }
    let mut value = read_value(opts, &label, v)?;
    let now = jobs::now_unix();
    let outcome = match kind {
        Kind::Env => {
            if value.contains('\0') {
                bail!("the value contains a NUL byte");
            }
            store.set_env(&sc.server, &sc.profile, name, &value, v.force, now)?
        }
        _ => {
            value = value.trim().to_string();
            if kind == Kind::Bearer
                && !value
                    .get(..7)
                    .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
            {
                value = format!("Bearer {value}");
            }
            check_header(name, &value)?;
            store.set_header(&sc.server, &sc.profile, name, &value, v.force, now)?
        }
    };
    store.save()?;

    let sv = store
        .static_for(&sc.server, &sc.profile)
        .and_then(|c| match kind {
            Kind::Env => c.env.get(name),
            _ => c.headers.get(&name.to_ascii_lowercase()),
        })
        .map(|s| s.fingerprint())
        .unwrap_or_default();
    let kind_name = if kind == Kind::Env { "env" } else { "header" };
    let action = if outcome == creds::SetOutcome::Created {
        "created"
    } else {
        "replaced"
    };
    let out = json!({
        "server": sc.server, "profile": sc.profile, "type": kind_name,
        "name": name, "action": action, "fingerprint": sv,
    });
    emit(format, jq, &out, || {
        format!(
            "{} {kind_name} {name} for {} ({}); fingerprint {sv}\n",
            if outcome == creds::SetOutcome::Created {
                "stored"
            } else {
                "replaced"
            },
            sc.server,
            profile_label(&sc.profile)
        )
    })?;
    if kind != Kind::Env && name.eq_ignore_ascii_case("authorization") {
        eprintln!(
            "note: a stored Authorization header takes precedence over OAuth, so OAuth sign-in is not used for this server/profile"
        );
    }
    if let Some(hint) = config_source_hint(opts, &sc, kind, name) {
        eprintln!("{hint}");
    }
    if sc.known && kind != Kind::Env {
        if let Some(entry) =
            crate::load_config_if_any(opts)?.and_then(|c| c.servers.get(&sc.server).cloned())
        {
            let in_config = entry.headers.keys().any(|k| k.eq_ignore_ascii_case(name))
                || entry
                    .profiles
                    .get(&sc.profile)
                    .is_some_and(|p| p.headers.keys().any(|k| k.eq_ignore_ascii_case(name)));
            if in_config {
                eprintln!(
                    "note: this overrides the '{name}' header defined in the config file (an explicit --header still wins over both)"
                );
            }
        }
    }
    Ok(0)
}

fn rows(store: &creds::Store, server: Option<&str>, profile: Option<&str>) -> Vec<Value> {
    let mut out = Vec::new();
    for (s, p, c) in store.static_entries() {
        if server.is_some_and(|w| w != s) || profile.is_some_and(|w| w != p) {
            continue;
        }
        let mut add = |kind: &str, map: &std::collections::BTreeMap<String, creds::StoredValue>| {
            for v in map.values() {
                out.push(json!({
                    "server": s, "profile": p, "type": kind, "name": v.name,
                    "fingerprint": v.fingerprint(),
                    "created_at": jobs::rfc3339(v.created_at),
                    "updated_at": jobs::rfc3339(v.updated_at),
                }));
            }
        };
        add("header", &c.headers);
        add("env", &c.env);
    }
    out
}

fn config_source_hint(opts: &ServerOpts, sc: &Scope, kind: Kind, name: &str) -> Option<String> {
    let cfg = crate::load_config_if_any(opts).ok().flatten()?;
    let entry = cfg.servers.get(&sc.server)?;
    let specs = if kind == Kind::Env {
        entry.env_specs(&sc.profile)
    } else {
        entry.header_specs(&sc.profile)
    };
    let spec = specs.iter().find(|(k, v)| {
        let same = |a: &str, b: &str| {
            if kind == Kind::Env {
                a == b
            } else {
                a.eq_ignore_ascii_case(b)
            }
        };
        same(k, name)
            || matches!(
                v,
                crate::config::ValueSpec::Sourced(src)
                    if src.credential.as_deref().is_some_and(|c| same(c, name))
            )
    })?;
    let crate::config::ValueSpec::Sourced(src) = spec.1 else {
        return None;
    };
    let cred = src
        .credential
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(spec.0);
    let mut parts = vec![format!(
        "note: [servers.{}] uses this as {} '{}' (store '{cred}' first",
        sc.server,
        if kind == Kind::Env { "env" } else { "header" },
        spec.0
    )];
    if !src.env.is_empty() {
        parts.push(format!(
            ", then env {}",
            src.env
                .iter()
                .map(|e| format!("${e}"))
                .collect::<Vec<_>>()
                .join(" / ")
        ));
    }
    parts.push(")".into());
    if let Some(fmt) = src.format.as_deref() {
        parts.push(format!("; the value is then formatted as '{fmt}'"));
        if kind == Kind::Bearer && fmt.to_ascii_lowercase().contains("bearer") {
            parts.push(
                "; store the raw token here (or use set-header) to avoid 'Bearer Bearer …'".into(),
            );
        }
    }
    Some(parts.concat())
}

fn list(
    opts: &ServerOpts,
    path: &std::path::Path,
    format: OutputFormat,
    jq: Option<&str>,
) -> Result<u8> {
    if opts.stdio.is_some() {
        bail!(
            "an ad-hoc --stdio command has no stored credentials; select a server with -s or --http"
        );
    }
    let store = creds::Store::load(path)?;
    let server = opts.server.as_deref().or(opts.http.as_deref());
    let profile = explicit_profile(opts)?;
    let mut list = rows(&store, server, profile.as_deref());
    // When a server is selected, also show how config-sourced entries resolve (never values).
    if opts.server.is_some() || opts.http.is_some() {
        for src in crate::probe_sources(opts) {
            let already = list.iter().any(|r| {
                r["type"] == src.kind
                    && r["name"].as_str().is_some_and(|n| {
                        if src.kind == "header" {
                            n.eq_ignore_ascii_case(&src.name)
                        } else {
                            n == src.name
                        }
                    })
                    && r["profile"].as_str()
                        == Some(if profile.is_some() {
                            // rows already filtered
                            r["profile"].as_str().unwrap_or_default()
                        } else {
                            r["profile"].as_str().unwrap_or_default()
                        })
            });
            // Match profile + name + type against existing store rows; annotate or append.
            let mut found = false;
            for r in list.iter_mut() {
                let same_name = r["name"].as_str().is_some_and(|n| {
                    if src.kind == "header" {
                        n.eq_ignore_ascii_case(&src.name)
                    } else {
                        n == src.name
                    }
                });
                let same_ty = r["type"].as_str() == Some(src.kind);
                if same_name && same_ty {
                    r["source"] = src.source.into();
                    r["credential"] = src.credential.clone().into();
                    if let Some(e) = &src.env {
                        r["env"] = e.clone().into();
                    }
                    found = true;
                }
            }
            if !found {
                let mut v = src.to_value();
                v["server"] = server.unwrap_or("").into();
                v["profile"] = explicit_profile(opts)?
                    .unwrap_or_else(|| {
                        // resolve_profile default when a named server is selected
                        crate::creds::DEFAULT_PROFILE.to_string()
                    })
                    .into();
                // Don't invent a fingerprint for env/default/missing values.
                list.push(v);
            }
            let _ = already;
        }
    } else {
        for r in list.iter_mut() {
            if r.get("source").is_none() {
                r["source"] = "store".into();
            }
        }
    }
    let value = Value::Array(list.clone());
    emit(format, jq, &value, || {
        if list.is_empty() {
            return "No stored headers or environment variables, and no sourced entries in the config.\n".to_string();
        }
        let g = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let mut out = format!(
            "{:<20} {:<10} {:<7} {:<24} {:<11} {:<16} {}\n",
            "SERVER", "PROFILE", "TYPE", "NAME", "FINGERPRINT", "SOURCE", "UPDATED"
        );
        for r in &list {
            let source = match (g(r, "source").as_str(), g(r, "env").as_str()) {
                ("env", e) if !e.is_empty() => format!("env ${e}"),
                ("", _) => "store".into(),
                (s, _) => s.to_string(),
            };
            out.push_str(&format!(
                "{:<20} {:<10} {:<7} {:<24} {:<11} {:<16} {}\n",
                g(r, "server"),
                g(r, "profile"),
                g(r, "type"),
                g(r, "name"),
                g(r, "fingerprint"),
                source,
                g(r, "updated_at")
            ));
        }
        out
    })?;
    Ok(0)
}

fn unset(
    opts: &ServerOpts,
    path: &std::path::Path,
    kind: Kind,
    name: &str,
    format: OutputFormat,
    jq: Option<&str>,
) -> Result<u8> {
    let sc = scope(opts, false)?;
    let mut store = creds::Store::load(path)?;
    let removed = match kind {
        Kind::Env => store.unset_env(&sc.server, &sc.profile, name),
        _ => store.unset_header(&sc.server, &sc.profile, name),
    };
    if !removed {
        bail!(
            "no stored {} '{name}' for '{}' ({})",
            if kind == Kind::Env {
                "environment variable"
            } else {
                "header"
            },
            sc.server,
            profile_label(&sc.profile)
        );
    }
    store.save()?;
    let out = json!({"server": sc.server, "profile": sc.profile, "removed": [name]});
    emit(format, jq, &out, || {
        format!(
            "removed {name} for {} ({})\n",
            sc.server,
            profile_label(&sc.profile)
        )
    })?;
    Ok(0)
}

fn rm(
    opts: &ServerOpts,
    path: &std::path::Path,
    all_profiles: bool,
    format: OutputFormat,
    jq: Option<&str>,
) -> Result<u8> {
    let sc = scope(opts, false)?;
    if all_profiles && explicit_profile(opts)?.is_some() {
        bail!("--all-profiles cannot be combined with --profile");
    }
    let mut store = creds::Store::load(path)?;
    let n = store.remove_static(&sc.server, (!all_profiles).then_some(sc.profile.as_str()));
    if n == 0 {
        bail!(
            "nothing stored for '{}' ({})",
            sc.server,
            if all_profiles {
                "any profile".into()
            } else {
                profile_label(&sc.profile)
            }
        );
    }
    store.save()?;
    let out = json!({"server": sc.server, "removed": n});
    emit(format, jq, &out, || {
        format!("removed {n} stored value(s) for {}\n", sc.server)
    })?;
    Ok(0)
}

/// Names (never values) of what is stored for `(server, profile)`, for `auth status`.
pub fn stored_names(
    store: &creds::Store,
    server: &str,
    profile: &str,
) -> (Vec<String>, Vec<String>) {
    match store.static_for(server, profile) {
        Some(c) => (
            c.headers.values().map(|v| v.name.clone()).collect(),
            c.env.values().map(|v| v.name.clone()).collect(),
        ),
        None => (Vec::new(), Vec::new()),
    }
}

/// `auth status` rows for stored credentials of servers that have no OAuth row.
pub fn status_rows(
    store: &creds::Store,
    server: Option<&str>,
    skip_profiles: &[String],
) -> Vec<Value> {
    store
        .static_entries()
        .filter(|(s, p, _)| {
            server.is_none_or(|w| w == *s)
                && (server.is_none() || !skip_profiles.iter().any(|x| x == p))
        })
        .map(|(s, p, c)| {
            json!({
                "server": s, "profile": p, "kind": "stored-credentials",
                "stored_headers": c.headers.values().map(|v| v.name.clone()).collect::<Vec<_>>(),
                "stored_env": c.env.values().map(|v| v.name.clone()).collect::<Vec<_>>(),
            })
        })
        .collect()
}

pub fn render_stored_line(v: &Value) -> String {
    let join = |k: &str| {
        v.get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    };
    let mut out = String::new();
    let h = join("stored_headers");
    if !h.is_empty() {
        out.push_str(&format!("  stored headers: {h}\n"));
    }
    let e = join("stored_env");
    if !e.is_empty() {
        out.push_str(&format!("  stored env:     {e}\n"));
    }
    out
}

/// Text for a row built by [`status_rows`].
pub fn render_sources(v: &Value) -> String {
    let Some(arr) = v.get("credential_sources").and_then(Value::as_array) else {
        return String::new();
    };
    if arr.is_empty() {
        return String::new();
    }
    let mut out = String::from("  sourced:\n");
    for s in arr {
        let typ = s.get("type").and_then(Value::as_str).unwrap_or("?");
        let name = s.get("name").and_then(Value::as_str).unwrap_or("?");
        let source = s.get("source").and_then(Value::as_str).unwrap_or("?");
        let extra = match (source, s.get("env").and_then(Value::as_str)) {
            ("env", Some(e)) => format!(" (${e})"),
            ("store", _) => s
                .get("credential")
                .and_then(Value::as_str)
                .map(|c| format!(" ({c})"))
                .unwrap_or_default(),
            _ => String::new(),
        };
        out.push_str(&format!("    {typ} {name}: {source}{extra}\n"));
    }
    out
}

pub fn render_status_row(v: &Value) -> String {
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("?");
    format!(
        "{}\n  profile: {}\n  (stored credentials, no OAuth sign-in)\n{}",
        s("server"),
        s("profile"),
        render_stored_line(v)
    )
}
