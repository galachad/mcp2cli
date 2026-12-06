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
    #[serde(default)]
    pub servers: BTreeMap<String, ServerEntry>,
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

/// Per-profile overrides of a server's `oauth` and `headers`.
#[derive(Debug, Deserialize, Clone, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProfileEntry {
    pub oauth: Option<OAuthEntry>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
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
    pub env: BTreeMap<String, String>,
    /// URL of a Streamable HTTP endpoint.
    pub http: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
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
    pub fn to_target_for(&self, profile: &str, file_interactive: Option<bool>) -> Result<Target> {
        if self.http.is_none() {
            if self.oauth.is_some() {
                bail!("`oauth` is only valid for `http` servers");
            }
            if self.profile.is_some() || !self.profiles.is_empty() {
                bail!("`profile` / `profiles` are only valid for `http` servers");
            }
        }
        match (&self.stdio, &self.command, &self.http) {
            (Some(cmd), None, None) => {
                let mut parts = shell_words::split(&expand_env(cmd)?)
                    .map_err(|e| anyhow!("bad stdio command: {e}"))?;
                if parts.is_empty() {
                    bail!("empty stdio command");
                }
                let program = parts.remove(0);
                Ok(Target::Stdio {
                    program,
                    args: parts,
                    env: self.env_pairs()?,
                })
            }
            (None, Some(program), None) => Ok(Target::Stdio {
                program: expand_env(program)?,
                args: self
                    .args
                    .iter()
                    .map(|a| expand_env(a))
                    .collect::<Result<_>>()?,
                env: self.env_pairs()?,
            }),
            (None, None, Some(url)) => {
                let overlay = self.profiles.get(profile);
                let mut header_map = self.headers.clone();
                if let Some(p) = overlay {
                    header_map.extend(p.headers.clone());
                }
                let mut oauth = self.oauth.clone().unwrap_or_default();
                if let Some(over) = overlay.and_then(|p| p.oauth.as_ref()) {
                    oauth = oauth.merged_with(over);
                }
                Ok(Target::Http {
                    url: expand_env(url).context("http")?,
                    headers: header_map
                        .iter()
                        .map(|(k, v)| {
                            Ok((
                                k.clone(),
                                expand_env(v).with_context(|| format!("header '{k}'"))?,
                            ))
                        })
                        .collect::<Result<_>>()?,
                    oauth,
                    profile: profile.to_string(),
                    interactive: self.interactive.or(file_interactive),
                })
            }
            _ => bail!("a server needs exactly one of `stdio`, `command` or `http`"),
        }
    }

    fn env_pairs(&self) -> Result<Vec<(String, String)>> {
        self.env
            .iter()
            .map(|(k, v)| {
                Ok((
                    k.clone(),
                    expand_env(v).with_context(|| format!("env '{k}'"))?,
                ))
            })
            .collect()
    }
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
}
