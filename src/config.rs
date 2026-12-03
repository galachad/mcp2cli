//! Named server definitions loaded from `servers.toml`.

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub servers: BTreeMap<String, ServerEntry>,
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
    },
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

/// Expand `${VAR}` references using the process environment. Unknown variables are an error.
pub fn expand_env(input: &str) -> Result<String> {
    expand_with(input, |k| std::env::var(k).ok())
}

fn expand_with(input: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<String> {
    let mut out = String::new();
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find('}')
            .ok_or_else(|| anyhow!("unterminated ${{ in '{input}'"))?;
        let name = &after[..end];
        let val =
            lookup(name).ok_or_else(|| anyhow!("environment variable '{name}' is not set"))?;
        out.push_str(&val);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

impl ServerEntry {
    pub fn to_target(&self) -> Result<Target> {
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
            (None, None, Some(url)) => Ok(Target::Http {
                url: expand_env(url)?,
                headers: self
                    .headers
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), expand_env(v)?)))
                    .collect::<Result<_>>()?,
            }),
            _ => bail!("a server needs exactly one of `stdio`, `command` or `http`"),
        }
    }

    fn env_pairs(&self) -> Result<Vec<(String, String)>> {
        self.env
            .iter()
            .map(|(k, v)| Ok((k.clone(), expand_env(v)?)))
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

/// Parse `K:V` / `K=V` header and env pairs.
pub fn parse_header(s: &str) -> Result<(String, String)> {
    let (k, v) = s
        .split_once(':')
        .ok_or_else(|| anyhow!("header '{s}' must look like 'Name: value'"))?;
    Ok((k.trim().to_string(), v.trim().to_string()))
}

pub fn parse_env(s: &str) -> Result<(String, String)> {
    let (k, v) = s
        .split_once('=')
        .ok_or_else(|| anyhow!("env '{s}' must look like KEY=VALUE"))?;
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
        assert_eq!(expand_with("a-${X}-b", look).unwrap(), "a-val-b");
        assert_eq!(expand_with("plain", look).unwrap(), "plain");
        assert!(expand_with("${NOPE}", look).is_err());
        assert!(expand_with("${open", look).is_err());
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
}
