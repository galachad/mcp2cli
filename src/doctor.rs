//! `mcp2cli doctor`: check the config, credentials, connectivity, auth state and cache of
//! servers, with a fix hint for every problem. Never prints secret values.

use crate::config::{self, Target};
use crate::format::OutputFormat;
use crate::{ServerOpts, cache, client, creds, jobs, oauth, serverreq};
use anyhow::Result;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Pass => "pass",
            Level::Warn => "warn",
            Level::Fail => "fail",
            Level::Skip => "skip",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Level::Pass => "PASS",
            Level::Warn => "WARN",
            Level::Fail => "FAIL",
            Level::Skip => "SKIP",
        }
    }
}

pub struct Check {
    pub scope: String,
    pub name: &'static str,
    pub level: Level,
    pub detail: String,
    pub hint: Option<String>,
}

impl Check {
    fn to_value(&self) -> Value {
        json!({
            "scope": self.scope,
            "check": self.name,
            "status": self.level.as_str(),
            "detail": self.detail,
            "hint": self.hint,
        })
    }
}

struct Report {
    checks: Vec<Check>,
}

impl Report {
    fn add(
        &mut self,
        scope: &str,
        name: &'static str,
        level: Level,
        detail: impl Into<String>,
        hint: Option<String>,
    ) {
        self.checks.push(Check {
            scope: scope.to_string(),
            name,
            level,
            detail: detail.into(),
            hint,
        });
    }
}

/// Compare dotted versions numerically (`0.10.0` > `0.9.1`).
pub fn newer(latest: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.trim_start_matches('v')
            .split(['.', '-'])
            .map_while(|p| p.parse().ok())
            .collect()
    };
    parse(latest) > parse(current)
}

async fn latest_release() -> Result<String> {
    let url = std::env::var("MCP2CLI_RELEASES_URL").unwrap_or_else(|_| {
        "https://api.github.com/repos/galachad/mcp2cli/releases/latest".to_string()
    });
    let http = crate::tls::build_client(|b| {
        b.user_agent(concat!("mcp2cli/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(4))
    })?;
    let v: Value = http
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(crate::tls::annotate_tls_error)?
        .error_for_status()?
        .json()
        .await?;
    v.get("tag_name")
        .and_then(Value::as_str)
        .map(|s| s.trim_start_matches('v').to_string())
        .ok_or_else(|| anyhow::anyhow!("no tag_name in the release data"))
}

fn short(e: &anyhow::Error) -> String {
    let s = format!("{e:#}");
    let one: String = s.lines().next().unwrap_or("").to_string();
    if one.chars().count() > 300 {
        one.chars().take(299).collect::<String>() + "…"
    } else {
        one
    }
}

async fn global_checks(opts: &ServerOpts, no_update_check: bool, r: &mut Report) {
    let me = env!("CARGO_PKG_VERSION");
    if no_update_check || std::env::var_os("MCP2CLI_NO_UPDATE_CHECK").is_some_and(|v| !v.is_empty())
    {
        r.add(
            "mcp2cli",
            "version",
            Level::Pass,
            format!("mcp2cli {me} (update check skipped)"),
            None,
        );
    } else {
        match latest_release().await {
            Ok(latest) if newer(&latest, me) => r.add(
                "mcp2cli",
                "version",
                Level::Warn,
                format!("mcp2cli {me}; {latest} is available"),
                Some("update: curl -fsSL https://raw.githubusercontent.com/galachad/mcp2cli/main/install.sh | sh".into()),
            ),
            Ok(latest) => r.add("mcp2cli", "version", Level::Pass, format!("mcp2cli {me} (latest: {latest})"), None),
            Err(e) => r.add(
                "mcp2cli",
                "version",
                Level::Skip,
                format!("mcp2cli {me}; could not check for updates ({})", short(&e)),
                None,
            ),
        }
    }
    match crate::config_path(opts) {
        Ok(path) if path.exists() => match config::load(&path) {
            Ok(c) => r.add(
                "mcp2cli",
                "config",
                Level::Pass,
                format!("{} ({} server(s))", path.display(), c.servers.len()),
                None,
            ),
            Err(e) => r.add(
                "mcp2cli",
                "config",
                Level::Fail,
                short(&e),
                Some(format!("fix the TOML in {}", path.display())),
            ),
        },
        Ok(path) => r.add(
            "mcp2cli",
            "config",
            Level::Warn,
            format!("no config file at {}", path.display()),
            Some("create it to define named servers (see README: Config file)".into()),
        ),
        Err(e) => r.add("mcp2cli", "config", Level::Fail, short(&e), None),
    }
    match crate::credentials_path(opts) {
        Ok(p) if p.exists() => match creds::Store::load(&p) {
            Ok(_) => {
                let (level, hint) = perms_check(&p);
                r.add(
                    "mcp2cli",
                    "credentials file",
                    level,
                    p.display().to_string(),
                    hint,
                );
            }
            Err(e) => r.add("mcp2cli", "credentials file", Level::Fail, short(&e), None),
        },
        Ok(p) => r.add(
            "mcp2cli",
            "credentials file",
            Level::Pass,
            format!("{} (not created yet)", p.display()),
            None,
        ),
        Err(e) => r.add("mcp2cli", "credentials file", Level::Warn, short(&e), None),
    }
    match cache::list_entries() {
        Ok(entries) => r.add(
            "mcp2cli",
            "cache",
            Level::Pass,
            format!(
                "{} ({} server list file(s))",
                cache::cache_dir()
                    .map(|d| d.display().to_string())
                    .unwrap_or_default(),
                entries.len()
            ),
            None,
        ),
        Err(e) => r.add("mcp2cli", "cache", Level::Warn, short(&e), None),
    }
    if let Err(e) = crate::configure_tls(opts) {
        r.add(
            "mcp2cli",
            "tls",
            Level::Fail,
            short(&e),
            Some("check --ca-cert, MCP2CLI_CA_CERT, and ca_cert in servers.toml".into()),
        );
    } else {
        let extra = crate::tls::extra_ca();
        let (msg, hint) = crate::tls::doctor_summary(extra.as_ref());
        let level = if hint
            .as_ref()
            .is_some_and(|h| h.starts_with("extra CA file not found"))
        {
            Level::Fail
        } else if hint.is_some() {
            Level::Warn
        } else {
            Level::Pass
        };
        r.add("mcp2cli", "tls", level, msg, hint);
    }
}

async fn server_checks(opts: &ServerOpts, scope: &str, r: &mut Report) {
    match crate::configure_tls(opts) {
        Ok(()) => {
            let extra = crate::tls::extra_ca();
            let (msg, hint) = crate::tls::doctor_summary(extra.as_ref());
            let level = if hint
                .as_ref()
                .is_some_and(|h| h.starts_with("extra CA file not found"))
            {
                Level::Fail
            } else if hint.is_some() {
                Level::Warn
            } else {
                Level::Pass
            };
            r.add(scope, "tls", level, msg, hint);
        }
        Err(e) => r.add(
            scope,
            "tls",
            Level::Fail,
            short(&e),
            Some("check --ca-cert, MCP2CLI_CA_CERT, and ca_cert in servers.toml".into()),
        ),
    }
    // 1. Configuration and credential sources.
    let sources = crate::probe_sources(opts);
    let (target, _) = match crate::resolve_connection(opts, config::ResolveMode::Probe) {
        Ok(t) => t,
        Err(e) => {
            r.add(
                scope,
                "config",
                Level::Fail,
                short(&e),
                Some("check this server's entry in servers.toml".into()),
            );
            return;
        }
    };
    let transport = match &target {
        Target::Stdio { program, .. } => format!("stdio: {program}"),
        Target::Http { url, .. } => {
            format!("http: {}", url.split(['?', '#']).next().unwrap_or(url))
        }
    };
    r.add(scope, "config", Level::Pass, transport, None);
    if !sources.is_empty() {
        let missing: Vec<&config::ResolvedSource> = sources
            .iter()
            .filter(|s| s.source == "missing" && s.required)
            .collect();
        let summary: Vec<String> = sources
            .iter()
            .map(|s| match (s.source, &s.env) {
                ("env", Some(var)) => format!("{} <- env {var}", s.name),
                ("store", _) => format!("{} <- store '{}'", s.name, s.credential),
                (src, _) => format!("{} <- {src}", s.name),
            })
            .collect();
        if missing.is_empty() {
            r.add(scope, "credentials", Level::Pass, summary.join(", "), None);
        } else {
            let names: Vec<String> = missing
                .iter()
                .map(|m| format!("{} {} (store key '{}')", m.kind, m.name, m.credential))
                .collect();
            r.add(
                scope,
                "credentials",
                Level::Fail,
                format!("missing: {}", names.join("; ")),
                Some("store it with `mcp2cli creds set-header|set-env …` or export one of the env variables named in servers.toml (`mcp2cli info` shows the full error)".into()),
            );
        }
    }
    // 2. Auth state (HTTP).
    if let Target::Http {
        url,
        headers,
        profile,
        ..
    } = &target
    {
        if config::has_authorization(headers) {
            r.add(
                scope,
                "auth",
                Level::Pass,
                "static Authorization header (OAuth not used)",
                None,
            );
        } else if let Some(store) = crate::credentials_path(opts)
            .ok()
            .and_then(|p| creds::Store::load(&p).ok())
        {
            let v = oauth::status_value(&store, profile, url, jobs::now_unix());
            let has_at = v["has_access_token"].as_bool().unwrap_or(false);
            let has_rt = v["has_refresh_token"].as_bool().unwrap_or(false);
            let expired = v["expired"].as_bool().unwrap_or(false);
            let login = login_cmd(opts, profile);
            if !has_at {
                r.add(
                    scope,
                    "auth",
                    Level::Pass,
                    format!(
                        "no OAuth token (profile {profile}); fine if the server needs no sign-in"
                    ),
                    None,
                );
            } else if expired && has_rt {
                r.add(
                    scope,
                    "auth",
                    Level::Warn,
                    "access token expired; a refresh token is stored and will be used",
                    None,
                );
            } else if expired {
                r.add(
                    scope,
                    "auth",
                    Level::Fail,
                    "access token expired and no refresh token",
                    Some(format!("run `{login}`")),
                );
            } else {
                let left = v["expires_in_secs"]
                    .as_i64()
                    .map(|s| format!(", expires in {}", jobs::human_age(s.max(0) as u64)))
                    .unwrap_or_default();
                let refresh = if has_rt {
                    ", refresh possible"
                } else {
                    ", no refresh token"
                };
                r.add(
                    scope,
                    "auth",
                    Level::Pass,
                    format!("signed in (profile {profile}{left}{refresh})"),
                    None,
                );
            }
        }
    }
    // 3. Connect + initialize (never interactive).
    let mut quiet = opts.clone();
    quiet.non_interactive = true;
    if quiet.timeout.is_none() {
        quiet.timeout = Some(15);
    }
    let target = match crate::resolve_connection(&quiet, config::ResolveMode::Strict) {
        Ok((t, _)) => t,
        Err(e) => {
            r.add(
                scope,
                "connect",
                Level::Skip,
                format!("not attempted: {}", short(&e)),
                None,
            );
            return;
        }
    };
    let started = Instant::now();
    let mut c = match crate::connect_with_auth(&target, &quiet, serverreq::Hooks::default()).await {
        Ok(c) => c,
        Err(e) => {
            let hint = if e
                .chain()
                .any(|c| c.downcast_ref::<client::AuthRequired>().is_some())
            {
                Some(format!(
                    "sign in: `{}`",
                    login_cmd(opts, &crate::cache::target_profile(&target, "default"))
                ))
            } else if matches!(target, Target::Stdio { .. }) {
                Some("check that the command is installed and starts an MCP server on stdio".into())
            } else {
                Some("check the URL, network access and credentials".into())
            };
            r.add(scope, "connect", Level::Fail, short(&e), hint);
            return;
        }
    };
    let ms = started.elapsed().as_millis();
    let name = c
        .server_info
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    let ver = c
        .server_info
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string();
    r.add(
        scope,
        "connect",
        Level::Pass,
        format!("initialize ok in {ms} ms: {name} {ver}"),
        None,
    );
    if c.protocol_version == client::PROTOCOL_VERSION {
        r.add(
            scope,
            "protocol",
            Level::Pass,
            c.protocol_version.clone(),
            None,
        );
    } else {
        r.add(
            scope,
            "protocol",
            Level::Warn,
            format!(
                "server negotiated {} (mcp2cli speaks {})",
                c.protocol_version,
                client::PROTOCOL_VERSION
            ),
            Some("newer features (tasks, URL elicitation) may be unavailable".into()),
        );
    }
    let caps: Vec<String> = c
        .capabilities
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    r.add(
        scope,
        "capabilities",
        Level::Pass,
        if caps.is_empty() {
            "(none)".to_string()
        } else {
            caps.join(", ")
        },
        None,
    );
    if c.capabilities.get("tools").is_some() {
        match c.list_all("tools/list", "tools").await {
            Ok(t) => r.add(
                scope,
                "tools",
                Level::Pass,
                format!("{} tool(s)", t.len()),
                None,
            ),
            Err(e) => r.add(scope, "tools", Level::Fail, short(&e), None),
        }
    }
    c.close().await;
    // 4. Cache state for this server.
    let hooks = crate::build_hooks(opts, false).unwrap_or_default();
    match crate::open_cache(opts, &target, &hooks) {
        Ok(Some(cc)) => {
            let ttl = cc.ttl.map(|t| t.as_secs()).unwrap_or(0);
            let now = jobs::now_unix();
            let lists: Vec<String> = cc
                .entry
                .lists
                .iter()
                .map(|(k, i)| {
                    let age = now.saturating_sub(i.fetched_unix);
                    format!(
                        "{k} {}{}",
                        jobs::human_age(age),
                        if age < ttl { "" } else { " (stale)" }
                    )
                })
                .collect();
            r.add(
                scope,
                "cache",
                Level::Pass,
                format!(
                    "ttl {}; {}",
                    jobs::human_age(ttl),
                    if lists.is_empty() {
                        "nothing cached yet".into()
                    } else {
                        lists.join(", ")
                    }
                ),
                None,
            );
        }
        Ok(None) => r.add(
            scope,
            "cache",
            Level::Pass,
            "off (set cache_ttl to enable)",
            None,
        ),
        Err(e) => r.add(scope, "cache", Level::Warn, short(&e), None),
    }
}

fn login_cmd(opts: &ServerOpts, profile: &str) -> String {
    crate::login_hint(opts, profile)
}

fn render(r: &Report) -> String {
    let mut out = String::new();
    let mut scope = String::new();
    for c in &r.checks {
        if c.scope != scope {
            scope = c.scope.clone();
            if c.scope == "mcp2cli" {
                out.push_str("mcp2cli\n");
            } else {
                out.push_str(&format!("\nserver {}\n", c.scope));
            }
        }
        out.push_str(&format!(
            "  {}  {:<16} {}\n",
            c.level.label(),
            c.name,
            c.detail
        ));
        if let Some(h) = &c.hint {
            if c.level != Level::Pass {
                out.push_str(&format!("        hint: {h}\n"));
            }
        }
    }
    let count = |l: Level| r.checks.iter().filter(|c| c.level == l).count();
    out.push_str(&format!(
        "\n{} passed, {} warning(s), {} failed, {} skipped\n",
        count(Level::Pass),
        count(Level::Warn),
        count(Level::Fail),
        count(Level::Skip)
    ));
    out
}

pub async fn run(
    opts: &ServerOpts,
    all: bool,
    no_update_check: bool,
    format: OutputFormat,
    jq: Option<&str>,
) -> Result<u8> {
    let mut r = Report { checks: Vec::new() };
    global_checks(opts, no_update_check, &mut r).await;
    let selected = opts.server.is_some() || opts.http.is_some() || opts.stdio.is_some();
    if selected && !all {
        let scope = opts
            .server
            .clone()
            .or_else(|| opts.http.clone())
            .or_else(|| opts.stdio.as_ref().map(|s| format!("stdio: {s}")))
            .unwrap_or_default();
        server_checks(opts, &scope, &mut r).await;
    } else if let Ok(Some(cfg)) = crate::load_config_if_any(opts) {
        for name in cfg.servers.keys() {
            let mut o = opts.clone();
            o.server = Some(name.clone());
            o.http = None;
            o.stdio = None;
            server_checks(&o, name, &mut r).await;
        }
    }
    let failed = r.checks.iter().any(|c| c.level == Level::Fail);
    let value = json!({
        "ok": !failed,
        "checks": r.checks.iter().map(Check::to_value).collect::<Vec<_>>(),
        "summary": {
            "pass": r.checks.iter().filter(|c| c.level == Level::Pass).count(),
            "warn": r.checks.iter().filter(|c| c.level == Level::Warn).count(),
            "fail": r.checks.iter().filter(|c| c.level == Level::Fail).count(),
            "skip": r.checks.iter().filter(|c| c.level == Level::Skip).count(),
        }
    });
    crate::format::emit(format, jq, &value, || render(&r))?;
    Ok(u8::from(failed))
}

/// Warn when the credentials file is readable by group or others (unix only).
fn perms_check(p: &std::path::Path) -> (Level, Option<String>) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(m) = std::fs::metadata(p) {
            if m.permissions().mode() & 0o077 != 0 {
                return (Level::Warn, Some(format!("chmod 600 {}", p.display())));
            }
        }
    }
    let _ = p;
    (Level::Pass, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison() {
        assert!(newer("0.10.0", "0.9.1"));
        assert!(newer("v1.0.0", "0.5.0"));
        assert!(!newer("0.5.0", "0.5.0"));
        assert!(!newer("0.4.9", "0.5.0"));
    }

    #[test]
    fn rendering_has_hints_and_summary() {
        let mut r = Report { checks: Vec::new() };
        r.add("mcp2cli", "version", Level::Pass, "mcp2cli 1", None);
        r.add("srv", "connect", Level::Fail, "boom", Some("fix it".into()));
        let t = render(&r);
        assert!(t.contains("FAIL  connect"));
        assert!(t.contains("hint: fix it"));
        assert!(t.contains("1 passed, 0 warning(s), 1 failed"));
    }
}
