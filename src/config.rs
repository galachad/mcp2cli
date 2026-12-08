//! Named server definitions loaded from `servers.toml`.

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// How long a `$(...)` substitution in the config may run.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Deserialize, Default)]
pub struct Config {
    /// Default output format (`text`, `json`, or `toon`) when `-o` / `--json` are not given.
    pub output: Option<String>,
    /// Where OAuth tokens and registered clients are stored
    /// (default: `credentials.toml` next to the config file, or `$MCP2CLI_CREDENTIALS`).
    pub credentials: Option<String>,
    /// When `false`, never start an on-demand OAuth login (overridden by
    /// `--non-interactive` / `$MCP2CLI_INTERACTIVE`). Default: follow the terminal.
    pub interactive: Option<bool>,
    /// How long tool/resource/prompt lists are cached (e.g. "10m"; 0 disables). Default: 0.
    pub cache_ttl: Option<Ttl>,
    /// Default sampling command for every server (see `SamplingEntry`).
    pub sampling: Option<SamplingEntry>,
    /// Default roots offered to every server (directories).
    #[serde(default)]
    pub roots: Vec<String>,
    /// Background job settings.
    #[serde(default)]
    pub jobs: JobsEntry,
    /// Extra PEM CA bundle trusted for HTTPS (also `--ca-cert` / `$MCP2CLI_CA_CERT`).
    pub ca_cert: Option<String>,
    #[serde(default)]
    pub servers: BTreeMap<String, ServerEntry>,
}

/// A duration in the config: `"10m"`, `"90s"`, `"0"`, or a number of seconds.
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum Ttl {
    Secs(u64),
    Text(String),
}

impl Ttl {
    pub fn duration(&self) -> Result<Duration> {
        match self {
            Ttl::Secs(n) => Ok(Duration::from_secs(*n)),
            Ttl::Text(t) => crate::jobs::parse_duration(t).context("cache_ttl"),
        }
    }
}

/// `sampling = { command = "...", confirm = true }`: answer `sampling/createMessage` by running
/// `command` with the request JSON on stdin; its stdout is the result.
#[derive(Debug, Deserialize, Clone, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SamplingEntry {
    pub command: Option<String>,
    /// Unset: ask before each run when interactive, run unattended otherwise. `true`: always ask
    /// (reject when not interactive). `false`: never ask.
    pub confirm: Option<bool>,
}

/// `[jobs]` table.
#[derive(Debug, Deserialize, Clone, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct JobsEntry {
    /// Maximum number of background jobs running at once (others wait as `queued`).
    pub max_concurrent: Option<u32>,
}

/// Optional per-server OAuth overrides. Values may use `${VAR}` and `$(command)`;
/// they are expanded only when OAuth is actually needed.
#[derive(Debug, Deserialize, Clone, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OAuthEntry {
    /// Pre-registered client id (skips Dynamic Client Registration).
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    /// Scopes to request (overrides the server's `scope` hint / `scopes_supported`).
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Authorization server issuer URL (overrides Protected Resource Metadata).
    pub auth_server: Option<String>,
    /// Fixed loopback port for the redirect URI (default: random).
    pub redirect_port: Option<u16>,
}

impl OAuthEntry {
    /// Overlay `over` on `self`: set fields in `over` win, empty `scopes` means "keep".
    pub fn merged_with(&self, over: &OAuthEntry) -> OAuthEntry {
        OAuthEntry {
            client_id: over.client_id.clone().or_else(|| self.client_id.clone()),
            client_secret: over
                .client_secret
                .clone()
                .or_else(|| self.client_secret.clone()),
            scopes: if over.scopes.is_empty() {
                self.scopes.clone()
            } else {
                over.scopes.clone()
            },
            auth_server: over
                .auth_server
                .clone()
                .or_else(|| self.auth_server.clone()),
            redirect_port: over.redirect_port.or(self.redirect_port),
        }
    }
}

/// A header or env value in `servers.toml`: a literal string, or a source that
/// reads the internal credentials store first and then falls back to the environment.
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum ValueSpec {
    /// A literal, expanded with `${VAR}` / `$(command)` like other config strings.
    Literal(String),
    /// Store first, then env var(s), then `default`; error or omit if nothing is found.
    Sourced(SourceSpec),
}

fn default_true() -> bool {
    true
}

/// `Authorization = { credential = "Authorization", env = "REMOTE_TOKEN", format = "Bearer {}" }`
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SourceSpec {
    /// Name in the credentials store. Defaults to the header or env var name.
    pub credential: Option<String>,
    /// Fallback environment variable, or a list tried in order.
    #[serde(default, deserialize_with = "string_or_list")]
    pub env: Vec<String>,
    /// Optional template with a `{}` placeholder, e.g. `"Bearer {}"`. Applied to the
    /// raw value from the store, an env var, or `default`.
    pub format: Option<String>,
    /// Last-resort literal (expanded like other config strings) if the store and env are empty.
    pub default: Option<String>,
    /// When nothing is found: error (the default) or omit this header/env (`required = false`).
    #[serde(default = "default_true")]
    pub required: bool,
}

impl Default for SourceSpec {
    fn default() -> Self {
        Self {
            credential: None,
            env: Vec::new(),
            format: None,
            default: None,
            required: true,
        }
    }
}

fn string_or_list<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct V;
    impl<'de> serde::de::Visitor<'de> for V {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a string or a list of strings")
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(if v.is_empty() {
                Vec::new()
            } else {
                vec![v.to_string()]
            })
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(s) = seq.next_element()? {
                out.push(s);
            }
            Ok(out)
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Vec::new())
        }
    }
    deserializer.deserialize_any(V)
}

/// How a sourced header or env var was resolved (never includes the value).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSource {
    /// `"header"` or `"env"`.
    pub kind: &'static str,
    pub name: String,
    /// Store key that was consulted (defaults to `name`).
    pub credential: String,
    /// `"store"`, `"env"`, `"default"`, or `"missing"`.
    pub source: &'static str,
    /// The environment variable that supplied the value, when `source == "env"`.
    pub env: Option<String>,
    pub required: bool,
    /// True when a `format` template was applied.
    pub formatted: bool,
}

impl ResolvedSource {
    pub fn to_value(&self) -> serde_json::Value {
        let mut m = serde_json::Map::new();
        m.insert("type".into(), self.kind.into());
        m.insert("name".into(), self.name.clone().into());
        m.insert("credential".into(), self.credential.clone().into());
        m.insert("source".into(), self.source.into());
        if let Some(e) = &self.env {
            m.insert("env".into(), e.clone().into());
        }
        m.insert("required".into(), self.required.into());
        m.insert("formatted".into(), self.formatted.into());
        serde_json::Value::Object(m)
    }
}

/// `"header"` or `"env"`: used in error messages and [`ResolvedSource::kind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairKind {
    Header,
    Env,
}

impl PairKind {
    fn as_str(self) -> &'static str {
        match self {
            PairKind::Header => "header",
            PairKind::Env => "env",
        }
    }
    fn store_label(self) -> &'static str {
        match self {
            PairKind::Header => "stored header",
            PairKind::Env => "stored environment variable",
        }
    }
}

/// When `true`, missing required values become `source = "missing"` instead of an error
/// (for `creds list` / `auth status`, which must not fail a lookup).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolveMode {
    Strict,
    Probe,
}

/// Store and environment lookups used while resolving sourced credentials.
/// Pairs to send, plus a source row for every sourced config entry (never values).
pub type ResolvedPairs = (Vec<(String, String)>, Vec<ResolvedSource>);

pub struct Lookups<'a> {
    pub store_header: &'a dyn Fn(&str) -> Option<String>,
    pub store_env: &'a dyn Fn(&str) -> Option<String>,
    pub env: &'a dyn Fn(&str) -> Option<String>,
}

impl Lookups<'static> {
    /// No stored secrets; process environment only (used by [`ServerEntry::to_target_for`]).
    pub fn env_only() -> Self {
        Lookups {
            store_header: &none_store,
            store_env: &none_store,
            env: &os_env,
        }
    }
}

fn none_store(_: &str) -> Option<String> {
    None
}

fn os_env(k: &str) -> Option<String> {
    std::env::var(k).ok()
}

fn cred_name(spec: &SourceSpec, name: &str) -> String {
    spec.credential
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(name)
        .to_string()
}

fn apply_format(fmt: &str, raw: &str) -> Result<String> {
    if !fmt.contains("{}") {
        bail!("`format` must contain {{}} as the placeholder for the value");
    }
    Ok(fmt.replacen("{}", raw, 1))
}

fn looks_double_bearer(s: &str) -> bool {
    let t = s.trim_start();
    t.get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
        && t.get(7..).map(str::trim_start).is_some_and(|r| {
            r.get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
        })
}

fn env_fallback(
    names: &[String],
    get: &dyn Fn(&str) -> Option<String>,
) -> Option<(String, String)> {
    for n in names {
        let n = n.trim();
        if n.is_empty() {
            continue;
        }
        if let Some(v) = get(n) {
            if !v.is_empty() {
                return Some((n.to_string(), v));
            }
        }
    }
    None
}

fn missing_message(
    kind: PairKind,
    name: &str,
    server: &str,
    profile: &str,
    cred: &str,
    envs: &[String],
) -> String {
    let prof = if crate::creds::is_default_profile(profile) {
        "default profile".to_string()
    } else {
        format!("profile {profile}")
    };
    let env_part = {
        let names: Vec<&str> = envs
            .iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        match names.as_slice() {
            [] => String::new(),
            [one] => format!(", and environment variable '{one}' is not set"),
            many => format!(
                ", and environment variables {} are not set",
                many.iter()
                    .map(|n| format!("'{n}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    };
    format!(
        "no value for {} '{name}' of server '{server}' ({prof}): nothing stored as {label} '{cred}'{env_part}",
        kind.as_str(),
        label = kind.store_label(),
    )
}

/// Resolve a map of header or env specs. Omitted optional entries appear in `sources`
/// with `source = "missing"` but are left out of the returned pairs.
///
/// Values never appear in errors. `store_get` looks up a raw stored secret by credential
/// name; `env_get` looks up a process environment variable.
pub fn resolve_map(
    specs: &BTreeMap<String, ValueSpec>,
    kind: PairKind,
    server: &str,
    profile: &str,
    lookups: &Lookups<'_>,
    mode: ResolveMode,
) -> Result<ResolvedPairs> {
    let mut pairs = Vec::new();
    let mut sources = Vec::new();
    for (name, spec) in specs {
        match spec {
            ValueSpec::Literal(raw) => match expand_env(raw) {
                Ok(value) => pairs.push((name.clone(), value)),
                Err(_) if mode == ResolveMode::Probe => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("{} '{name}'", kind.as_str()));
                }
            },
            ValueSpec::Sourced(src) => {
                let (value, row) =
                    resolve_sourced(name, src, kind, server, profile, lookups, mode)?;
                if row.source != "missing" {
                    let value = if kind == PairKind::Header {
                        value.trim().to_string()
                    } else {
                        value
                    };
                    pairs.push((name.clone(), value));
                }
                sources.push(row);
            }
        }
    }
    Ok((pairs, sources))
}

fn resolve_sourced(
    name: &str,
    src: &SourceSpec,
    kind: PairKind,
    server: &str,
    profile: &str,
    lookups: &Lookups<'_>,
    mode: ResolveMode,
) -> Result<(String, ResolvedSource)> {
    let store_get = match kind {
        PairKind::Header => lookups.store_header,
        PairKind::Env => lookups.store_env,
    };
    let cred = cred_name(src, name);
    let picked = if let Some(v) = store_get(&cred).filter(|v| !v.is_empty()) {
        Some(("store", v, None))
    } else if let Some((e, v)) = env_fallback(&src.env, lookups.env) {
        Some(("env", v, Some(e)))
    } else if let Some(d) = src.default.as_deref() {
        match expand_env(d) {
            Ok(v) if !v.is_empty() => Some(("default", v, None)),
            Ok(_) => None,
            Err(_) if mode == ResolveMode::Probe => None,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "default for {} '{name}' of server '{server}'",
                        kind.as_str()
                    )
                });
            }
        }
    } else {
        None
    };

    let meta = |source: &'static str, env: Option<String>, formatted: bool| ResolvedSource {
        kind: kind.as_str(),
        name: name.to_string(),
        credential: cred.clone(),
        source,
        env,
        required: src.required,
        formatted,
    };

    let Some((source, raw, env_used)) = picked else {
        if mode == ResolveMode::Probe || !src.required {
            return Ok((String::new(), meta("missing", None, false)));
        }
        bail!(
            "{}",
            missing_message(kind, name, server, profile, &cred, &src.env)
        );
    };

    let formatted = src.format.is_some();
    let value = if let Some(fmt) = src.format.as_deref() {
        apply_format(fmt, &raw).with_context(|| {
            format!("format for {} '{name}' of server '{server}'", kind.as_str())
        })?
    } else {
        raw
    };
    if formatted && looks_double_bearer(&value) {
        eprintln!(
            "warning: {} '{name}' of server '{server}' looks like 'Bearer' was applied twice; store the raw token (not `creds set-bearer`) when the config uses format = \"Bearer {{}}\"",
            kind.as_str()
        );
    }
    if kind == PairKind::Header {
        if reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err() {
            bail!("'{name}' is not a valid HTTP header name");
        }
        if reqwest::header::HeaderValue::from_str(&value).is_err() {
            bail!(
                "header '{name}' of server '{server}' is not a valid HTTP header value (visible ASCII only, no newlines)"
            );
        }
    }
    Ok((value, meta(source, env_used, formatted)))
}

/// Overlay `over` on `base`. Header names match case-insensitively; env names exactly.
pub fn merge_specs(
    mut base: BTreeMap<String, ValueSpec>,
    over: BTreeMap<String, ValueSpec>,
    case_insensitive: bool,
) -> BTreeMap<String, ValueSpec> {
    for (k, v) in over {
        if case_insensitive {
            let drop: Vec<String> = base
                .keys()
                .filter(|b| b.eq_ignore_ascii_case(&k))
                .cloned()
                .collect();
            for d in drop {
                base.remove(&d);
            }
        }
        base.insert(k, v);
    }
    base
}

/// Per-profile overrides of a server's `oauth`, `headers` and `env`.
#[derive(Debug, Deserialize, Clone, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProfileEntry {
    pub oauth: Option<OAuthEntry>,
    #[serde(default)]
    pub headers: BTreeMap<String, ValueSpec>,
    /// Env-var overrides (typically for stdio servers).
    #[serde(default)]
    pub env: BTreeMap<String, ValueSpec>,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub struct ServerEntry {
    /// Full command line for a stdio server, e.g. "npx -y some-server".
    pub stdio: Option<String>,
    /// Alternative to `stdio`: program and argument list.
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, ValueSpec>,
    /// URL of a Streamable HTTP endpoint.
    pub http: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, ValueSpec>,
    /// Optional per-server output format, overriding the top-level `output`.
    pub output: Option<String>,
    /// OAuth overrides (HTTP servers only).
    pub oauth: Option<OAuthEntry>,
    /// Default credential profile when `--profile` / `$MCP2CLI_PROFILE` are unset.
    pub profile: Option<String>,
    /// Per-profile OAuth and header overrides (`[servers.name.profiles.work]`).
    #[serde(default)]
    pub profiles: BTreeMap<String, ProfileEntry>,
    /// When `false`, never start an on-demand OAuth login for this server.
    pub interactive: Option<bool>,
    /// Overrides the top-level `cache_ttl` for this server.
    pub cache_ttl: Option<Ttl>,
    /// Overrides the top-level `sampling` for this server.
    pub sampling: Option<SamplingEntry>,
    /// Roots offered to this server (replaces the top-level `roots`).
    pub roots: Option<Vec<String>>,
    /// Extra PEM CA bundle for this HTTPS server (overrides the top-level `ca_cert`).
    pub ca_cert: Option<String>,
}

/// How to reach a server, fully resolved.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Stdio {
        program: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Http {
        url: String,
        headers: Vec<(String, String)>,
        oauth: OAuthEntry,
        /// Credential profile used to look up / store OAuth tokens.
        profile: String,
        /// Server- or file-level `interactive` setting, if any.
        interactive: Option<bool>,
    },
}

/// True if any header is `Authorization` (case-insensitive): explicit auth beats OAuth.
pub fn has_authorization(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
}

/// Decide whether on-demand OAuth login is allowed.
///
/// Precedence: `--non-interactive` / `--no-login`, then `$MCP2CLI_INTERACTIVE`,
/// then config `interactive`, then whether a terminal is attached (the default
/// is interactive when stdin and stderr are terminals).
pub fn resolve_interactive(
    non_interactive: bool,
    env: Option<&str>,
    config: Option<bool>,
    tty: bool,
) -> bool {
    if non_interactive {
        return false;
    }
    match env.map(str::trim) {
        Some("1" | "true" | "yes") => return true,
        Some("0" | "false" | "no") => return false,
        _ => {}
    }
    if let Some(v) = config {
        return v;
    }
    tty
}

pub fn default_path() -> Option<PathBuf> {
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(x).join("mcp2cli/servers.toml"));
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|h| PathBuf::from(h).join(".config/mcp2cli/servers.toml"))
}

pub fn load(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read config file {}", path.display()))?;
    parse(&text).with_context(|| format!("invalid config file {}", path.display()))
}

pub fn parse(text: &str) -> Result<Config> {
    Ok(toml::from_str(text)?)
}

/// Expand `${VAR}` and `$(command)` in a config value.
///
/// * `${VAR}` is taken from the process environment; an unset variable is an error.
/// * `$(command)` is run with `sh -c` (timeout [`COMMAND_TIMEOUT`]); trailing newlines are stripped.
/// * `\$` produces a literal `$`, so `\$(...)` is not executed.
///
/// Command-line `--header` / `--env` values are not passed through this function.
pub fn expand_env(input: &str) -> Result<String> {
    expand(input, |k| std::env::var(k).ok(), COMMAND_TIMEOUT)
}

fn expand(
    input: &str,
    lookup: impl Fn(&str) -> Option<String>,
    timeout: Duration,
) -> Result<String> {
    let mut out = String::new();
    let mut rest = input;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('\\') {
            if let Some(after_dollar) = after.strip_prefix('$') {
                out.push('$');
                rest = after_dollar;
                continue;
            }
            if let Some(after_bs) = after.strip_prefix('\\') {
                out.push('\\');
                rest = after_bs;
                continue;
            }
            out.push('\\');
            rest = after;
            continue;
        }
        if let Some(after) = rest.strip_prefix("${") {
            let end = after
                .find('}')
                .ok_or_else(|| anyhow!("unterminated ${{ in '{input}'"))?;
            let name = &after[..end];
            let val =
                lookup(name).ok_or_else(|| anyhow!("environment variable '{name}' is not set"))?;
            out.push_str(&val);
            rest = &after[end + 1..];
            continue;
        }
        if let Some(after) = rest.strip_prefix("$(") {
            let (cmd, leftover) = split_command(after, input)?;
            out.push_str(&run_command(cmd, timeout)?);
            rest = leftover;
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    Ok(out)
}

/// Given the text after `$(`, return the command and the remaining input after the matching `)`.
fn split_command<'a>(after_open: &'a str, full: &str) -> Result<(&'a str, &'a str)> {
    let bytes = after_open.as_bytes();
    let mut depth = 1usize;
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut escape = false;
    while i < bytes.len() {
        let c = bytes[i];
        if quote.is_some() {
            if escape {
                escape = false;
            } else if c == b'\\' && quote == Some(b'"') {
                escape = true;
            } else if Some(c) == quote {
                quote = None;
            }
            i += 1;
            continue;
        }
        match c {
            b'\'' | b'"' => quote = Some(c),
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Ok((&after_open[..i], &after_open[i + 1..]));
                }
            }
            _ => {}
        }
        i += 1;
    }
    bail!("unterminated $( in '{full}'")
}

fn spawn_sh(cmd: &str) -> Result<std::process::Child> {
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Own process group so a timeout can kill the command and its children.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .spawn()
        .with_context(|| format!("failed to start `sh -c` for $({cmd})"))
}

fn kill_command(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id();
        let _ = Command::new("kill")
            .arg("-KILL")
            .arg(format!("-{pid}"))
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_command(cmd: &str, timeout: Duration) -> Result<String> {
    let mut child = spawn_sh(cmd)?;

    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let stdout_h = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stdout_pipe.read_to_end(&mut buf).ok();
        buf
    });
    let stderr_h = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stderr_pipe.read_to_end(&mut buf).ok();
        buf
    });

    let status = wait_with_timeout(&mut child, timeout)?;
    // Kill before joining the pipe readers; otherwise a timed-out command
    // would hold those threads (and us) until it finally exits.
    if status.is_none() {
        kill_command(&mut child);
    }
    let stdout = stdout_h.join().unwrap_or_default();
    let stderr = stderr_h.join().unwrap_or_default();
    let stderr_text = String::from_utf8_lossy(&stderr);
    let stderr_text = stderr_text.trim();

    let Some(status) = status else {
        let secs = timeout.as_secs_f64();
        let dur = if secs >= 1.0 && secs.fract() == 0.0 {
            format!("{secs:.0}s")
        } else {
            format!("{secs}s")
        };
        let mut msg = format!("command $({cmd}) timed out after {dur}");
        if !stderr_text.is_empty() {
            msg.push_str(": ");
            msg.push_str(stderr_text);
        }
        bail!("{msg}");
    };

    if !status.success() {
        let code = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".into());
        let mut msg = format!("command $({cmd}) exited with status {code}");
        if !stderr_text.is_empty() {
            msg.push_str(": ");
            msg.push_str(stderr_text);
        }
        bail!("{msg}");
    }

    let mut out =
        String::from_utf8(stdout).context("command substitution produced non-UTF-8 output")?;
    while out.ends_with('\n') || out.ends_with('\r') {
        out.pop();
    }
    Ok(out)
}

fn wait_with_timeout(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Result<Option<std::process::ExitStatus>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(10).min(deadline.saturating_duration_since(now)));
    }
}

impl ServerEntry {
    #[allow(dead_code)]
    pub fn to_target(&self) -> Result<Target> {
        self.to_target_for(crate::creds::DEFAULT_PROFILE, None)
    }

    /// Resolve this server, applying `[profiles.<profile>]` overlays and the given
    /// file-level `interactive` default (server-level `interactive` wins).
    ///
    /// Sourced headers/env consult the process environment only (no credentials store).
    /// Prefer [`ServerEntry::connect`] when a store is available.
    pub fn to_target_for(&self, profile: &str, file_interactive: Option<bool>) -> Result<Target> {
        Ok(self
            .connect(
                "server",
                profile,
                file_interactive,
                Lookups::env_only(),
                ResolveMode::Strict,
            )?
            .0)
    }

    /// Headers after applying `[profiles.<profile>]` (profile keys replace, case-insensitive).
    pub fn header_specs(&self, profile: &str) -> BTreeMap<String, ValueSpec> {
        let over = self
            .profiles
            .get(profile)
            .map(|p| p.headers.clone())
            .unwrap_or_default();
        merge_specs(self.headers.clone(), over, true)
    }

    /// Env vars after applying `[profiles.<profile>]` (profile keys replace exactly).
    pub fn env_specs(&self, profile: &str) -> BTreeMap<String, ValueSpec> {
        let over = self
            .profiles
            .get(profile)
            .map(|p| p.env.clone())
            .unwrap_or_default();
        merge_specs(self.env.clone(), over, false)
    }

    /// Resolve this server, including sourced credentials (store then env).
    ///
    /// `store_header` / `store_env` look up raw secrets by credential name.
    /// `env_get` looks up process environment variables (background workers inherit them).
    pub fn connect(
        &self,
        server: &str,
        profile: &str,
        file_interactive: Option<bool>,
        lookups: Lookups<'_>,
        mode: ResolveMode,
    ) -> Result<(Target, Vec<ResolvedSource>)> {
        if self.http.is_none() {
            if self.oauth.is_some() {
                bail!("`oauth` is only valid for `http` servers");
            }
            if self
                .profiles
                .values()
                .any(|p| p.oauth.is_some() || !p.headers.is_empty())
            {
                bail!(
                    "`profiles.*.oauth` / `profiles.*.headers` are only valid for `http` servers"
                );
            }
        }
        if self.http.is_some() && self.profiles.values().any(|p| !p.env.is_empty()) {
            // Allowed in the file but unused; keep a clear error so a typo is obvious.
            bail!("`profiles.*.env` is only valid for stdio servers");
        }
        match (&self.stdio, &self.command, &self.http) {
            (Some(cmd), None, None) => self.stdio_from_cmd(cmd, server, profile, lookups, mode),
            (None, Some(program), None) => {
                let args = self
                    .args
                    .iter()
                    .map(|a| expand_env(a))
                    .collect::<Result<_>>()?;
                self.stdio_resolved(expand_env(program)?, args, server, profile, lookups, mode)
            }
            (None, None, Some(url)) => {
                let overlay = self.profiles.get(profile);
                let mut oauth = self.oauth.clone().unwrap_or_default();
                if let Some(over) = overlay.and_then(|p| p.oauth.as_ref()) {
                    oauth = oauth.merged_with(over);
                }
                let (headers, sources) = resolve_map(
                    &self.header_specs(profile),
                    PairKind::Header,
                    server,
                    profile,
                    &lookups,
                    mode,
                )?;
                Ok((
                    Target::Http {
                        url: expand_env(url).context("http")?,
                        headers,
                        oauth,
                        profile: profile.to_string(),
                        interactive: self.interactive.or(file_interactive),
                    },
                    sources,
                ))
            }
            _ => bail!("a server needs exactly one of `stdio`, `command` or `http`"),
        }
    }

    fn stdio_from_cmd(
        &self,
        cmd: &str,
        server: &str,
        profile: &str,
        lookups: Lookups<'_>,
        mode: ResolveMode,
    ) -> Result<(Target, Vec<ResolvedSource>)> {
        let mut parts =
            shell_words::split(&expand_env(cmd)?).map_err(|e| anyhow!("bad stdio command: {e}"))?;
        if parts.is_empty() {
            bail!("empty stdio command");
        }
        let program = parts.remove(0);
        self.stdio_resolved(program, parts, server, profile, lookups, mode)
    }

    fn stdio_resolved(
        &self,
        program: String,
        args: Vec<String>,
        server: &str,
        profile: &str,
        lookups: Lookups<'_>,
        mode: ResolveMode,
    ) -> Result<(Target, Vec<ResolvedSource>)> {
        let (env, sources) = resolve_map(
            &self.env_specs(profile),
            PairKind::Env,
            server,
            profile,
            &lookups,
            mode,
        )?;
        Ok((Target::Stdio { program, args, env }, sources))
    }
}

/// Look up a stored HTTP header (case-insensitive) or env var (exact name).
pub fn store_header_lookup(
    store: &crate::creds::StaticCreds,
) -> impl Fn(&str) -> Option<String> + '_ {
    |name| {
        store
            .headers
            .get(&name.to_ascii_lowercase())
            .map(|v| v.value.clone())
    }
}

pub fn store_env_lookup(store: &crate::creds::StaticCreds) -> impl Fn(&str) -> Option<String> + '_ {
    |name| store.env.get(name).map(|v| v.value.clone())
}

/// Filter auto-applied stored credentials so names already declared as sourced
/// in the config are not sent twice (and so a `format` is not overwritten).
pub fn without_sourced(
    stored: Vec<(String, String)>,
    sources: &[ResolvedSource],
    kind: PairKind,
) -> Vec<(String, String)> {
    let ci = kind == PairKind::Header;
    stored
        .into_iter()
        .filter(|(n, _)| {
            !sources.iter().any(|s| {
                s.kind == kind.as_str()
                    && if ci {
                        s.name.eq_ignore_ascii_case(n)
                    } else {
                        s.name == *n
                    }
            })
        })
        .collect()
}

/// Parse `--stdio "cmd args"`.
pub fn stdio_target(cmd: &str, env: Vec<(String, String)>) -> Result<Target> {
    let mut parts = shell_words::split(cmd).map_err(|e| anyhow!("bad --stdio command: {e}"))?;
    if parts.is_empty() {
        bail!("--stdio command is empty");
    }
    let program = parts.remove(0);
    Ok(Target::Stdio {
        program,
        args: parts,
        env,
    })
}

/// Overlay `over` on `base`: entries in `over` replace same-named ones (headers match
/// case-insensitively, env vars exactly); the rest keep their order.
pub fn merge_pairs(
    base: Vec<(String, String)>,
    over: Vec<(String, String)>,
    case_insensitive: bool,
) -> Vec<(String, String)> {
    let same = |a: &str, b: &str| {
        if case_insensitive {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    let mut out: Vec<(String, String)> = base
        .into_iter()
        .filter(|(k, _)| !over.iter().any(|(o, _)| same(o, k)))
        .collect();
    out.extend(over);
    out
}

/// Parse `K:V` / `K=V` header and env pairs from the command line (no `$(...)` substitution).
/// Errors never echo the argument: it may be a secret that was typed without its name.
pub fn parse_header(s: &str) -> Result<(String, String)> {
    let (k, v) = s
        .split_once(':')
        .ok_or_else(|| anyhow!("--header must look like 'Name: value' (value not shown)"))?;
    Ok((k.trim().to_string(), v.trim().to_string()))
}

pub fn parse_env(s: &str) -> Result<(String, String)> {
    let (k, v) = s
        .split_once('=')
        .ok_or_else(|| anyhow!("--env must look like KEY=VALUE (value not shown)"))?;
    Ok((k.trim().to_string(), v.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[servers.everything]
stdio = "npx -y @modelcontextprotocol/server-everything"
env = { DEBUG = "1" }

[servers.fs]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]

[servers.remote]
http = "https://example.com/mcp"
headers = { Authorization = "Bearer ${MCP2CLI_TEST_TOKEN}" }

[servers.bad]
http = "https://x"
stdio = "foo"
"#;

    fn no_vars(_: &str) -> Option<String> {
        None
    }

    fn expand_env_only(input: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<String> {
        expand(input, lookup, COMMAND_TIMEOUT)
    }

    #[test]
    fn parses_servers() {
        let cfg = parse(SAMPLE).unwrap();
        assert_eq!(cfg.servers.len(), 4);
        match cfg.servers["everything"].to_target().unwrap() {
            Target::Stdio { program, args, env } => {
                assert_eq!(program, "npx");
                assert_eq!(args, ["-y", "@modelcontextprotocol/server-everything"]);
                assert_eq!(env, [("DEBUG".to_string(), "1".to_string())]);
            }
            t => panic!("unexpected {t:?}"),
        }
        match cfg.servers["fs"].to_target().unwrap() {
            Target::Stdio { program, args, .. } => {
                assert_eq!(program, "npx");
                assert_eq!(args.len(), 3);
            }
            t => panic!("unexpected {t:?}"),
        }
        assert!(cfg.servers["bad"].to_target().is_err());
    }

    #[test]
    fn expands_env_vars() {
        let look = |k: &str| (k == "X").then(|| "val".to_string());
        assert_eq!(expand_env_only("a-${X}-b", look).unwrap(), "a-val-b");
        assert_eq!(expand_env_only("plain", look).unwrap(), "plain");
        assert!(expand_env_only("${NOPE}", look).is_err());
        assert!(expand_env_only("${open", look).is_err());
    }

    #[test]
    fn missing_env_in_http_header_is_error() {
        let cfg = parse(SAMPLE).unwrap();
        // SAFETY-free: variable is deliberately never set by the test suite.
        assert!(cfg.servers["remote"].to_target().is_err());
    }

    #[test]
    fn header_and_env_parsing() {
        assert_eq!(
            parse_header("Authorization: Bearer a:b").unwrap(),
            ("Authorization".into(), "Bearer a:b".into())
        );
        assert!(parse_header("nocolon").is_err());
        assert_eq!(parse_env("A=b=c").unwrap(), ("A".into(), "b=c".into()));
        assert!(parse_env("nope").is_err());
        // CLI --header values are not expanded (the user's shell already did that).
        assert_eq!(
            parse_header("Authorization: Bearer $(gcloud auth print-access-token)").unwrap(),
            (
                "Authorization".into(),
                "Bearer $(gcloud auth print-access-token)".into()
            )
        );
    }

    #[test]
    fn stdio_command_splits_quotes() {
        match stdio_target(r#"python "my server.py" --flag"#, vec![]).unwrap() {
            Target::Stdio { program, args, .. } => {
                assert_eq!(program, "python");
                assert_eq!(args, ["my server.py", "--flag"]);
            }
            t => panic!("unexpected {t:?}"),
        }
        assert!(stdio_target("  ", vec![]).is_err());
    }

    #[test]
    fn substitutes_commands_and_trims_newlines() {
        assert_eq!(
            expand("Bearer $(printf tok)", no_vars, COMMAND_TIMEOUT).unwrap(),
            "Bearer tok"
        );
        assert_eq!(
            expand("$(printf 'hello\n\n')", no_vars, COMMAND_TIMEOUT).unwrap(),
            "hello"
        );
        // Trailing spaces are kept (only newlines are stripped), like POSIX $(...).
        assert_eq!(
            expand("$(printf 'hello ')", no_vars, COMMAND_TIMEOUT).unwrap(),
            "hello "
        );
        // Nested $(...) is handed to the shell as a whole.
        assert_eq!(
            expand("$(printf 'x%s' $(printf y))", no_vars, COMMAND_TIMEOUT).unwrap(),
            "xy"
        );
    }

    #[test]
    fn mixes_env_and_command_substitution() {
        let look = |k: &str| (k == "WHO").then(|| "ada".to_string());
        assert_eq!(
            expand("hi ${WHO} $(printf there)", look, COMMAND_TIMEOUT).unwrap(),
            "hi ada there"
        );
        // ${VAR} values are not re-scanned, so a value containing $(...) is left literal.
        let look = |k: &str| (k == "X").then(|| "$(printf nope)".to_string());
        assert_eq!(
            expand("pre-${X}-post", look, COMMAND_TIMEOUT).unwrap(),
            "pre-$(printf nope)-post"
        );
    }

    #[test]
    fn dollar_escape_is_literal() {
        assert_eq!(
            expand(r"token=\$(printf hi)", no_vars, COMMAND_TIMEOUT).unwrap(),
            "token=$(printf hi)"
        );
        assert_eq!(
            expand(r"\${HOME} and $(printf ok)", no_vars, COMMAND_TIMEOUT).unwrap(),
            "${HOME} and ok"
        );
        assert_eq!(expand(r"a\\b", no_vars, COMMAND_TIMEOUT).unwrap(), r"a\b");
    }

    #[test]
    fn command_failure_includes_stderr() {
        let err = expand("$(printf 'boom-msg' >&2; exit 7)", no_vars, COMMAND_TIMEOUT).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("exited with status 7"), "{msg}");
        assert!(msg.contains("boom-msg"), "{msg}");
    }

    #[test]
    fn command_timeout_is_an_error() {
        let err = expand("$(sleep 10)", no_vars, Duration::from_millis(200)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("timed out"), "{msg}");
        assert!(msg.contains("sleep 10"), "{msg}");
    }

    #[test]
    fn unterminated_command_is_an_error() {
        let err = expand("Bearer $(printf hi", no_vars, COMMAND_TIMEOUT).unwrap_err();
        assert!(err.to_string().contains("unterminated $("));
    }

    #[test]
    fn config_headers_env_and_url_run_substitution() {
        let cfg = parse(
            r#"
[servers.remote]
http = "https://example.com/$(printf mcp)"
headers = { Authorization = "Bearer $(printf tok)" }
env = { UNUSED = "1" }

[servers.local]
command = "printf"
args = ["ok"]
env = { TOKEN = "$(printf secret)" }
"#,
        )
        .unwrap();
        match cfg.servers["remote"].to_target().unwrap() {
            Target::Http { url, headers, .. } => {
                assert_eq!(url, "https://example.com/mcp");
                assert_eq!(headers, [("Authorization".into(), "Bearer tok".into())]);
            }
            t => panic!("unexpected {t:?}"),
        }
        match cfg.servers["local"].to_target().unwrap() {
            Target::Stdio { env, .. } => {
                assert_eq!(env, [("TOKEN".into(), "secret".into())]);
            }
            t => panic!("unexpected {t:?}"),
        }
    }

    #[test]
    fn config_header_command_failure_is_contextual() {
        let cfg = parse(
            r#"
[servers.remote]
http = "https://example.com/mcp"
headers = { Authorization = "Bearer $(printf 'nope' >&2; exit 1)" }
"#,
        )
        .unwrap();
        let err = cfg.servers["remote"].to_target().unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("header 'Authorization'"), "{msg}");
        assert!(msg.contains("nope"), "{msg}");
        assert!(msg.contains("exited with status 1"), "{msg}");
    }

    #[test]
    fn oauth_table_parses_and_is_http_only() {
        let cfg = parse(
            r#"
credentials = "/tmp/creds.toml"

[servers.remote]
http = "https://example.com/mcp"
oauth = { client_id = "abc", client_secret = "${SECRET}", scopes = ["a", "b"], auth_server = "https://auth.example.com", redirect_port = 8123 }

[servers.plain]
http = "https://example.com/mcp"

[servers.bad]
stdio = "foo"
oauth = { client_id = "x" }
"#,
        )
        .unwrap();
        assert_eq!(cfg.credentials.as_deref(), Some("/tmp/creds.toml"));
        match cfg.servers["remote"].to_target().unwrap() {
            Target::Http { oauth, .. } => {
                assert_eq!(oauth.client_id.as_deref(), Some("abc"));
                // not expanded at parse time
                assert_eq!(oauth.client_secret.as_deref(), Some("${SECRET}"));
                assert_eq!(oauth.scopes, ["a", "b"]);
                assert_eq!(oauth.redirect_port, Some(8123));
            }
            t => panic!("unexpected {t:?}"),
        }
        match cfg.servers["plain"].to_target().unwrap() {
            Target::Http { oauth, .. } => assert_eq!(oauth, OAuthEntry::default()),
            t => panic!("unexpected {t:?}"),
        }
        assert!(cfg.servers["bad"].to_target().is_err());
        assert!(parse("[servers.x]\nhttp = \"u\"\noauth = { nope = 1 }").is_err());
    }

    #[test]
    fn detects_explicit_authorization_header() {
        let h = |k: &str| vec![(k.to_string(), "v".to_string())];
        assert!(has_authorization(&h("Authorization")));
        assert!(has_authorization(&h("authorization")));
        assert!(!has_authorization(&h("X-Authorization")));
        assert!(!has_authorization(&[]));
    }

    #[test]
    fn profile_overlays_and_interactive_parse() {
        let cfg = parse(
            r#"
interactive = false

[servers.remote]
http = "https://example.com/mcp"
profile = "work"
headers = { X-Base = "1", X-Over = "base" }
oauth = { scopes = ["read"], client_id = "base" }

[servers.remote.profiles.work]
oauth = { client_id = "work-app", client_secret = "${SECRET}" }
headers = { X-Over = "work", X-Work = "yes" }

[servers.remote.profiles.home]
oauth = { scopes = ["home-scope"] }

[servers.plain]
http = "https://example.com/mcp"
interactive = true
"#,
        )
        .unwrap();
        assert_eq!(cfg.interactive, Some(false));
        assert_eq!(cfg.servers["remote"].profile.as_deref(), Some("work"));
        match cfg.servers["remote"]
            .to_target_for("work", cfg.interactive)
            .unwrap()
        {
            Target::Http {
                oauth,
                headers,
                profile,
                interactive,
                ..
            } => {
                assert_eq!(profile, "work");
                assert_eq!(interactive, Some(false));
                assert_eq!(oauth.client_id.as_deref(), Some("work-app"));
                assert_eq!(oauth.client_secret.as_deref(), Some("${SECRET}"));
                assert_eq!(oauth.scopes, ["read"]); // kept from the base when unset
                let h: std::collections::BTreeMap<_, _> = headers.into_iter().collect();
                assert_eq!(h["X-Base"], "1");
                assert_eq!(h["X-Over"], "work");
                assert_eq!(h["X-Work"], "yes");
            }
            t => panic!("unexpected {t:?}"),
        }
        match cfg.servers["remote"]
            .to_target_for("home", cfg.interactive)
            .unwrap()
        {
            Target::Http { oauth, .. } => {
                assert_eq!(oauth.client_id.as_deref(), Some("base"));
                assert_eq!(oauth.scopes, ["home-scope"]);
            }
            t => panic!("unexpected {t:?}"),
        }
        match cfg.servers["plain"]
            .to_target_for("default", cfg.interactive)
            .unwrap()
        {
            Target::Http { interactive, .. } => assert_eq!(interactive, Some(true)),
            t => panic!("unexpected {t:?}"),
        }
        assert!(
            parse("[servers.x]\nstdio = \"foo\"\n[servers.x.profiles.work]\noauth = { client_id = \"x\" }")
                .unwrap()
                .servers["x"]
                .to_target()
                .is_err()
        );
    }

    #[test]
    fn interactive_resolution_precedence() {
        // flag wins
        assert!(!resolve_interactive(true, Some("1"), Some(true), true));
        // env wins over config and tty
        assert!(resolve_interactive(false, Some("yes"), Some(false), false));
        assert!(!resolve_interactive(false, Some("0"), Some(true), true));
        // config wins over tty
        assert!(!resolve_interactive(false, None, Some(false), true));
        assert!(resolve_interactive(false, None, Some(true), false));
        // default: follow the terminal
        assert!(resolve_interactive(false, None, None, true));
        assert!(!resolve_interactive(false, None, None, false));
        assert!(resolve_interactive(false, Some(""), None, true));
        assert!(resolve_interactive(false, Some("TRUE"), None, true)); // unknown: fall through
    }

    fn store<'a>(pairs: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
        |k| {
            pairs
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(k))
                .map(|(_, v)| (*v).to_string())
        }
    }
    fn envl<'a>(pairs: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'a {
        |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_string())
        }
    }
    fn lu<'a>(
        st: &'a impl Fn(&str) -> Option<String>,
        ev: &'a impl Fn(&str) -> Option<String>,
    ) -> Lookups<'a> {
        Lookups {
            store_header: st,
            store_env: st,
            env: ev,
        }
    }

    #[test]
    fn parses_sourced_headers_and_env() {
        let cfg = parse(
            r#"
[servers.remote]
http = "https://example.com/mcp"
headers = { Authorization = { credential = "token", env = "REMOTE_TOKEN", format = "Bearer {}" }, "X-Api-Key" = { env = ["REMOTE_KEY", "ALT_KEY"], required = false } }

[servers.github]
command = "gh-mcp"
env = { GITHUB_TOKEN = { credential = "GITHUB_TOKEN", env = "GH_TOKEN" } }

[servers.github.profiles.work]
env = { GITHUB_TOKEN = { env = "WORK_GH_TOKEN", required = true } }
"#,
        )
        .unwrap();
        let auth = &cfg.servers["remote"].headers["Authorization"];
        match auth {
            ValueSpec::Sourced(s) => {
                assert_eq!(s.credential.as_deref(), Some("token"));
                assert_eq!(s.env, ["REMOTE_TOKEN"]);
                assert_eq!(s.format.as_deref(), Some("Bearer {}"));
                assert!(s.required);
            }
            v => panic!("unexpected {v:?}"),
        }
        match &cfg.servers["remote"].headers["X-Api-Key"] {
            ValueSpec::Sourced(s) => {
                assert_eq!(s.env, ["REMOTE_KEY", "ALT_KEY"]);
                assert!(!s.required);
                assert!(s.credential.is_none());
            }
            v => panic!("unexpected {v:?}"),
        }
        assert!(matches!(
            cfg.servers["github"].env["GITHUB_TOKEN"],
            ValueSpec::Sourced(_)
        ));
        assert_eq!(
            cfg.servers["github"].env_specs("work")["GITHUB_TOKEN"],
            ValueSpec::Sourced(SourceSpec {
                env: vec!["WORK_GH_TOKEN".into()],
                required: true,
                ..Default::default()
            })
        );
        // typo in a sourced table is rejected
        assert!(parse("[servers.x]\nhttp = \"u\"\nheaders = { A = { envs = \"X\" } }").is_err());
    }

    #[test]
    fn sourced_resolution_store_then_env_then_default() {
        let none = envl(&[]);
        let specs: BTreeMap<String, ValueSpec> = toml::from_str(
            r#"
Authorization = { credential = "token", env = ["REMOTE_TOKEN", "ALT"], format = "Bearer {}" }
"#,
        )
        .unwrap();
        let st = store(&[("token", "s3cret")]);
        let (pairs, src) = resolve_map(
            &specs,
            PairKind::Header,
            "remote",
            "default",
            &lu(&st, &none),
            ResolveMode::Strict,
        )
        .unwrap();
        assert_eq!(pairs, [("Authorization".into(), "Bearer s3cret".into())]);
        assert_eq!(src[0].source, "store");
        assert!(src[0].formatted);
        // store wins over env
        let ev = envl(&[("REMOTE_TOKEN", "from-env")]);
        let (pairs, src) = resolve_map(
            &specs,
            PairKind::Header,
            "remote",
            "default",
            &lu(&st, &ev),
            ResolveMode::Strict,
        )
        .unwrap();
        assert_eq!(pairs[0].1, "Bearer s3cret");
        assert_eq!(src[0].source, "store");
        // env fallback, second var, and the value is not in the error of a later miss
        let ev = envl(&[("ALT", "alt-token")]);
        let (pairs, src) = resolve_map(
            &specs,
            PairKind::Header,
            "remote",
            "work",
            &lu(&none, &ev),
            ResolveMode::Strict,
        )
        .unwrap();
        assert_eq!(pairs[0].1, "Bearer alt-token");
        assert_eq!(src[0].source, "env");
        assert_eq!(src[0].env.as_deref(), Some("ALT"));
        assert_eq!(src[0].credential, "token");

        let err = resolve_map(
            &specs,
            PairKind::Header,
            "remote",
            "work",
            &lu(&none, &none),
            ResolveMode::Strict,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("REMOTE_TOKEN") && msg.contains("ALT") && msg.contains("work"),
            "{msg}"
        );
        assert!(
            msg.contains("token") && !msg.contains("s3cret") && !msg.contains("alt-token"),
            "{msg}"
        );
        // Probe does not fail
        let (pairs, src) = resolve_map(
            &specs,
            PairKind::Header,
            "remote",
            "default",
            &lu(&none, &none),
            ResolveMode::Probe,
        )
        .unwrap();
        assert!(pairs.is_empty());
        assert_eq!(src[0].source, "missing");
        assert!(src[0].required);
    }

    #[test]
    fn sourced_optional_and_default() {
        let specs: BTreeMap<String, ValueSpec> = toml::from_str(
            r#"
Optional = { env = "MAYBE", required = false }
WithDefault = { env = "NOPE", default = "public" }
"#,
        )
        .unwrap();
        let none = envl(&[]);
        let (pairs, src) = resolve_map(
            &specs,
            PairKind::Header,
            "r",
            "default",
            &lu(&none, &none),
            ResolveMode::Strict,
        )
        .unwrap();
        let map: BTreeMap<_, _> = pairs.into_iter().collect();
        assert!(!map.contains_key("Optional"));
        assert_eq!(map["WithDefault"], "public");
        assert_eq!(
            src.iter().find(|s| s.name == "Optional").unwrap().source,
            "missing"
        );
        assert_eq!(
            src.iter().find(|s| s.name == "WithDefault").unwrap().source,
            "default"
        );
        // empty env is treated as unset, next candidate / default applies
        let ev = envl(&[("MAYBE", "")]);
        let (pairs, _) = resolve_map(
            &specs,
            PairKind::Header,
            "r",
            "default",
            &lu(&none, &ev),
            ResolveMode::Strict,
        )
        .unwrap();
        assert!(!pairs.iter().any(|(n, _)| n == "Optional"));
    }

    #[test]
    fn connect_applies_sourced_env_with_profile_overlay() {
        let cfg = parse(
            r#"
[servers.local]
command = "prog"
env = { TOKEN = { env = "BASE_TOK" }, DEBUG = "1" }
[servers.local.profiles.work]
env = { TOKEN = { env = "WORK_TOK" } }
"#,
        )
        .unwrap();
        let ev = envl(&[("BASE_TOK", "base"), ("WORK_TOK", "work")]);
        let (t, src) = cfg.servers["local"]
            .connect(
                "local",
                "default",
                None,
                lu(&none_store, &ev),
                ResolveMode::Strict,
            )
            .unwrap();
        match t {
            Target::Stdio { env, .. } => {
                let m: BTreeMap<_, _> = env.into_iter().collect();
                assert_eq!(m["TOKEN"], "base");
                assert_eq!(m["DEBUG"], "1");
            }
            t => panic!("{t:?}"),
        }
        assert_eq!(src[0].source, "env");
        let (t, src) = cfg.servers["local"]
            .connect(
                "local",
                "work",
                None,
                lu(&none_store, &ev),
                ResolveMode::Strict,
            )
            .unwrap();
        match t {
            Target::Stdio { env, .. } => {
                let m: BTreeMap<_, _> = env.into_iter().collect();
                assert_eq!(m["TOKEN"], "work");
            }
            t => panic!("{t:?}"),
        }
        assert_eq!(
            src.iter()
                .find(|s| s.name == "TOKEN")
                .unwrap()
                .env
                .as_deref(),
            Some("WORK_TOK")
        );
        // profile oauth on a stdio server is still rejected
        assert!(
            parse("[servers.x]\nstdio = \"foo\"\n[servers.x.profiles.work]\noauth = { client_id = \"x\" }")
                .unwrap()
                .servers["x"]
                .to_target()
                .is_err()
        );
    }

    #[test]
    fn without_sourced_skips_declared_names() {
        let stored = vec![
            ("Authorization".into(), "Bearer stored".into()),
            ("X-Extra".into(), "e".into()),
        ];
        let sources = vec![ResolvedSource {
            kind: "header",
            name: "authorization".into(),
            credential: "token".into(),
            source: "env",
            env: Some("T".into()),
            required: true,
            formatted: true,
        }];
        let kept = without_sourced(stored, &sources, PairKind::Header);
        assert_eq!(kept, [("X-Extra".into(), "e".into())]);
    }

    #[test]
    fn format_and_errors_never_include_the_value() {
        assert_eq!(apply_format("Bearer {}", "abc").unwrap(), "Bearer abc");
        let err = apply_format("Bearer", "abc").unwrap_err().to_string();
        assert!(err.contains("{}") && !err.contains("abc"), "{err}");
        assert!(looks_double_bearer("Bearer Bearer x"));
        assert!(!looks_double_bearer("Bearer x"));
        let specs: BTreeMap<String, ValueSpec> =
            toml::from_str(r#"Bad = { env = "T", format = "line\n{}" }"#).unwrap();
        let ev = envl(&[("T", "secret-value")]);
        let err = resolve_map(
            &specs,
            PairKind::Header,
            "r",
            "default",
            &lu(&envl(&[]), &ev),
            ResolveMode::Strict,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not a valid HTTP header value"), "{msg}");
        assert!(!msg.contains("secret-value"), "{msg}");
    }

    #[test]
    fn merge_specs_headers_are_case_insensitive() {
        let mut base = BTreeMap::new();
        base.insert("Authorization".into(), ValueSpec::Literal("a".into()));
        let mut over = BTreeMap::new();
        over.insert(
            "authorization".into(),
            ValueSpec::Sourced(SourceSpec {
                env: vec!["T".into()],
                ..Default::default()
            }),
        );
        let m = merge_specs(base, over, true);
        assert_eq!(m.len(), 1);
        assert!(matches!(m["authorization"], ValueSpec::Sourced(_)));
    }
}
