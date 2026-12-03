mod client;
mod coerce;
mod config;
mod creds;
mod format;
mod oauth;
mod output;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use client::Client;
use config::Target;
use format::OutputFormat;
use serde_json::{Value, json};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "mcp2cli",
    version,
    about = "Use any MCP (Model Context Protocol) server from the command line",
    long_about = "Connects to an MCP server over stdio or Streamable HTTP and exposes its tools, \
resources and prompts as ordinary CLI commands.\n\n\
Pick a server with exactly one of --stdio, --http or -s/--server (a name from servers.toml).",
    after_help = "Examples:\n  \
mcp2cli --stdio \"npx -y @modelcontextprotocol/server-everything\" tools\n  \
mcp2cli --stdio \"npx -y @modelcontextprotocol/server-everything\" call echo --arg message=hi\n  \
mcp2cli --http https://example.com/mcp --header 'Authorization: Bearer $TOKEN' tools --json\n  \
mcp2cli -s everything call add --arg a=1 --arg b=2\n  \
mcp2cli -s everything tools --jq '.[].name'\n  \
mcp2cli -s everything call get-sum --arg a=1 --arg b=2 -o toon\n  \
mcp2cli auth login --http https://mcp.example.com/mcp   # OAuth sign-in (browser)\n  \
mcp2cli auth login -s remote --device                   # headless sign-in\n  \
mcp2cli auth status"
)]
struct Cli {
    #[command(flatten)]
    server: ServerOpts,

    #[command(subcommand)]
    command: Cmd,
}

#[derive(Args)]
struct ServerOpts {
    /// Spawn this command and talk MCP over its stdin/stdout
    #[arg(long, global = true, value_name = "COMMAND", conflicts_with_all = ["http", "server"])]
    stdio: Option<String>,

    /// Connect to a Streamable HTTP MCP endpoint
    #[arg(long, global = true, value_name = "URL", conflicts_with_all = ["stdio", "server"])]
    http: Option<String>,

    /// Use a named server from the config file
    #[arg(short = 's', long, global = true, value_name = "NAME", conflicts_with_all = ["stdio", "http"])]
    server: Option<String>,

    /// Extra HTTP header, e.g. 'Authorization: Bearer TOKEN' (repeatable; HTTP only)
    #[arg(long = "header", short = 'H', global = true, value_name = "NAME:VALUE")]
    headers: Vec<String>,

    /// Extra environment variable for a stdio server (repeatable)
    #[arg(long = "env", short = 'e', global = true, value_name = "KEY=VALUE")]
    env: Vec<String>,

    /// Path to the config file [default: ~/.config/mcp2cli/servers.toml]
    #[arg(long, global = true, value_name = "FILE", env = "MCP2CLI_CONFIG")]
    config: Option<PathBuf>,

    /// Output format: text (default), json, or toon
    #[arg(
        short = 'o',
        long = "output",
        global = true,
        value_enum,
        value_name = "FORMAT",
        conflicts_with = "json"
    )]
    output: Option<OutputFormat>,

    /// Shorthand for --output json
    #[arg(long, global = true, conflicts_with = "output")]
    json: bool,

    /// Apply a jq expression to the JSON value before rendering (built-in; no jq binary needed)
    #[arg(long, global = true, value_name = "FILTER")]
    jq: Option<String>,

    /// Never start an OAuth login automatically; fail on HTTP 401 instead
    #[arg(long, global = true)]
    no_login: bool,

    /// Seconds to wait for each server response
    #[arg(long, global = true, default_value_t = 60, value_name = "SECS")]
    timeout: u64,
}

#[derive(Subcommand)]
enum Cmd {
    /// List the server's tools
    Tools,
    /// Show one tool's description and arguments
    Describe { tool: String },
    /// Call a tool
    Call {
        tool: String,
        /// Argument as key=value; coerced using the tool's input schema (repeatable)
        #[arg(short = 'a', long = "arg", value_name = "KEY=VALUE")]
        args: Vec<String>,
        /// Arguments as a JSON object (--arg values take precedence)
        #[arg(long, value_name = "JSON")]
        json_args: Option<String>,
    },
    /// List the server's resources (and resource templates)
    Resources,
    /// Read a resource by URI
    Read { uri: String },
    /// List the server's prompts
    Prompts,
    /// Render a prompt
    Prompt {
        name: String,
        /// Prompt argument as key=value (repeatable; values are strings)
        #[arg(short = 'a', long = "arg", value_name = "KEY=VALUE")]
        args: Vec<String>,
    },
    /// Show the server's name, version and capabilities
    Info,
    /// List servers defined in the config file (does not connect)
    Servers,
    /// Manage OAuth sign-in for HTTP servers
    Auth {
        #[command(subcommand)]
        action: AuthCmd,
    },
}

#[derive(Subcommand)]
enum AuthCmd {
    /// Sign in via OAuth (opens a browser; use --device on headless machines)
    Login {
        /// Use the device authorization grant (RFC 8628) instead of a browser redirect
        #[arg(long)]
        device: bool,
    },
    /// Show stored sign-in state (all servers unless one is selected); never prints tokens
    Status,
    /// Forget stored tokens and the registered client
    Logout {
        /// Forget every server in the credentials file
        #[arg(long, conflicts_with_all = ["stdio", "http", "server"])]
        all: bool,
    },
}

fn config_path(opts: &ServerOpts) -> Result<PathBuf> {
    opts.config
        .clone()
        .or_else(config::default_path)
        .context("cannot determine config path; pass --config")
}

fn resolve_format(opts: &ServerOpts) -> Result<(OutputFormat, Option<String>)> {
    if let Some(fmt) = opts.output {
        return Ok((fmt, opts.jq.clone()));
    }
    if opts.json {
        return Ok((OutputFormat::Json, opts.jq.clone()));
    }
    let mut fmt = OutputFormat::Text;
    if let Some(path) = opts.config.clone().or_else(config::default_path) {
        if path.exists() {
            let cfg = config::load(&path)?;
            let raw = opts
                .server
                .as_ref()
                .and_then(|n| cfg.servers.get(n).and_then(|e| e.output.as_deref()))
                .or(cfg.output.as_deref());
            if let Some(s) = raw {
                fmt = OutputFormat::parse_name(s)
                    .with_context(|| format!("invalid output format in {}", path.display()))?;
            }
        }
    }
    Ok((fmt, opts.jq.clone()))
}

fn resolve_target(opts: &ServerOpts) -> Result<Target> {
    let env = opts
        .env
        .iter()
        .map(|e| config::parse_env(e))
        .collect::<Result<Vec<_>>>()?;
    let headers = opts
        .headers
        .iter()
        .map(|h| config::parse_header(h))
        .collect::<Result<Vec<_>>>()?;
    let target = if let Some(cmd) = &opts.stdio {
        config::stdio_target(cmd, env)?
    } else if let Some(url) = &opts.http {
        Target::Http {
            url: url.clone(),
            headers,
            oauth: Default::default(),
        }
    } else if let Some(name) = &opts.server {
        let path = config_path(opts)?;
        let cfg = config::load(&path)?;
        let entry = cfg.servers.get(name).with_context(|| {
            let names: Vec<&str> = cfg.servers.keys().map(String::as_str).collect();
            format!(
                "no server '{name}' in {} (defined: {})",
                path.display(),
                names.join(", ")
            )
        })?;
        match entry
            .to_target()
            .with_context(|| format!("server '{name}'"))?
        {
            Target::Stdio {
                program,
                args,
                env: mut base,
            } => {
                base.extend(env);
                Target::Stdio {
                    program,
                    args,
                    env: base,
                }
            }
            Target::Http {
                url,
                headers: mut base,
                oauth,
            } => {
                base.extend(headers);
                Target::Http {
                    url,
                    headers: base,
                    oauth,
                }
            }
        }
    } else {
        bail!("no server given: use --stdio <command>, --http <url> or -s <name> (see --help)");
    };
    if matches!(target, Target::Stdio { .. }) && !opts.headers.is_empty() {
        eprintln!("warning: --header is ignored for stdio servers");
    }
    if matches!(target, Target::Http { .. }) && !opts.env.is_empty() {
        eprintln!("warning: --env is ignored for HTTP servers");
    }
    Ok(target)
}

fn cmd_servers(opts: &ServerOpts) -> Result<()> {
    let path = config_path(opts)?;
    if !path.exists() {
        println!(
            "No config file at {} (create it to define named servers).",
            path.display()
        );
        return Ok(());
    }
    let cfg = config::load(&path)?;
    if cfg.servers.is_empty() {
        println!("No servers defined in {}.", path.display());
    }
    for (name, e) in &cfg.servers {
        let desc = match (&e.stdio, &e.command, &e.http) {
            (Some(c), _, _) => format!("stdio: {c}"),
            (_, Some(c), _) => format!("stdio: {c} {}", e.args.join(" ")),
            (_, _, Some(u)) => format!("http: {u}"),
            _ => "(invalid: needs stdio, command or http)".to_string(),
        };
        println!("{name}  {desc}");
    }
    Ok(())
}

async fn run(cli: Cli) -> Result<ExitCode> {
    let (format, jq) = resolve_format(&cli.server)?;
    if let Cmd::Servers = cli.command {
        cmd_servers(&cli.server)?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Cmd::Auth { action } = &cli.command {
        return cmd_auth(&cli.server, action, format, jq.as_deref()).await;
    }
    let target = resolve_target(&cli.server)?;
    let mut client = connect_with_auth(&target, &cli.server).await?;
    let result = dispatch(&mut client, cli.command, format, jq.as_deref()).await;
    client.close().await;
    result
}

// ---------------------------------------------------------------------------
// OAuth plumbing
// ---------------------------------------------------------------------------

fn expand_path(s: &str) -> Result<PathBuf> {
    let s = config::expand_env(s)?;
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return Ok(PathBuf::from(home).join(rest));
        }
    }
    Ok(PathBuf::from(s))
}

/// `$MCP2CLI_CREDENTIALS`, else `credentials = "..."` from the config file, else
/// `credentials.toml` next to the default config file.
fn credentials_path(opts: &ServerOpts) -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("MCP2CLI_CREDENTIALS").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    if let Some(cfg_path) = opts.config.clone().or_else(config::default_path) {
        if cfg_path.exists() {
            if let Some(c) = config::load(&cfg_path)?.credentials {
                return expand_path(&c).context("`credentials` in the config file");
            }
        }
    }
    creds::default_path().context("cannot determine credentials path; set MCP2CLI_CREDENTIALS")
}

fn is_interactive() -> bool {
    match std::env::var("MCP2CLI_INTERACTIVE").ok().as_deref() {
        Some("1" | "true" | "yes") => true,
        Some("0" | "false" | "no") => false,
        _ => std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
    }
}

fn with_bearer(target: &Target, token: &str) -> Target {
    match target {
        Target::Http {
            url,
            headers,
            oauth,
        } => {
            let mut headers = headers.clone();
            headers.push(("Authorization".to_string(), format!("Bearer {token}")));
            Target::Http {
                url: url.clone(),
                headers,
                oauth: oauth.clone(),
            }
        }
        other => other.clone(),
    }
}

fn login_hint(opts: &ServerOpts) -> String {
    match (&opts.server, &opts.http) {
        (Some(n), _) => format!("mcp2cli auth login -s {n}"),
        (_, Some(u)) => format!("mcp2cli auth login --http {u}"),
        _ => "mcp2cli auth login".to_string(),
    }
}

/// Connect, using stored OAuth tokens for HTTP servers.
///
/// An explicit `Authorization` header disables OAuth entirely. On HTTP 401 we try a refresh,
/// then (if interactive and not `--no-login`) a full login, and retry once.
async fn connect_with_auth(target: &Target, opts: &ServerOpts) -> Result<Client> {
    let timeout = Duration::from_secs(opts.timeout);
    let Target::Http {
        url,
        headers,
        oauth: oauth_cfg,
    } = target
    else {
        return Client::connect(target, timeout).await;
    };
    if config::has_authorization(headers) {
        return Client::connect(target, timeout).await;
    }
    let ctx = oauth::Ctx {
        server_url: url.clone(),
        oauth: oauth_cfg.clone(),
        store_path: credentials_path(opts)?,
        device: false,
    };
    let stored = oauth::token_for(&ctx, false).await?;
    let first = match &stored {
        Some(tok) => with_bearer(target, tok),
        None => target.clone(),
    };
    let err = match Client::connect(&first, timeout).await {
        Ok(c) => return Ok(c),
        Err(e) => e,
    };
    let Some(auth) = err.downcast_ref::<client::AuthRequired>().cloned() else {
        return Err(err);
    };
    // A stored token the server rejected: try a forced refresh before bothering the user.
    if stored.is_some() {
        if let Some(tok) = oauth::token_for(&ctx, true).await? {
            match Client::connect(&with_bearer(target, &tok), timeout).await {
                Ok(c) => return Ok(c),
                Err(e) if e.downcast_ref::<client::AuthRequired>().is_some() => {}
                Err(e) => return Err(e),
            }
        }
    }
    if opts.no_login {
        bail!("{auth}\n  hint: sign in with `{}`", login_hint(opts));
    }
    if !is_interactive() {
        bail!(
            "{auth}\n  hint: not an interactive terminal, so no login was started; run `{}` (add --device on a headless machine)",
            login_hint(opts)
        );
    }
    eprintln!("The server requires authentication.");
    let challenge = oauth::Challenge::parse(auth.www_authenticate.as_deref().unwrap_or(""));
    let tok = oauth::login(&ctx, Some(challenge)).await?;
    Client::connect(&with_bearer(target, &tok), timeout).await
}

async fn cmd_auth(
    opts: &ServerOpts,
    action: &AuthCmd,
    format: OutputFormat,
    jq: Option<&str>,
) -> Result<ExitCode> {
    let store_path = credentials_path(opts)?;
    let selected = opts.stdio.is_some() || opts.http.is_some() || opts.server.is_some();
    match action {
        AuthCmd::Login { device } => {
            let (url, headers, oauth_cfg) = http_target(opts)?;
            if config::has_authorization(&headers) {
                eprintln!(
                    "warning: an explicit Authorization header is set for this server and will override the OAuth token"
                );
            }
            let ctx = oauth::Ctx {
                server_url: url,
                oauth: oauth_cfg,
                store_path,
                device: *device,
            };
            oauth::login(&ctx, None).await?;
        }
        AuthCmd::Status => {
            let store = creds::Store::load(&store_path)?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if selected {
                let (url, _, _) = http_target(opts)?;
                let v = oauth::status_value(&store, &url, now);
                emit(format, jq, &v, || oauth::render_status(&v))?;
            } else {
                let all: Vec<Value> = store
                    .keys()
                    .map(|k| oauth::status_value(&store, k, now))
                    .collect();
                emit(format, jq, &Value::Array(all.clone()), || {
                    if all.is_empty() {
                        format!("No stored credentials ({}).\n", store_path.display())
                    } else {
                        all.iter()
                            .map(oauth::render_status)
                            .collect::<Vec<_>>()
                            .join("\n")
                    }
                })?;
            }
        }
        AuthCmd::Logout { all } => {
            let mut store = creds::Store::load(&store_path)?;
            let keys: Vec<String> = if *all {
                store.keys().cloned().collect()
            } else {
                let (url, _, _) = http_target(opts)
                    .context("choose a server with -s/--http, or use `auth logout --all`")?;
                vec![url]
            };
            let mut removed = 0;
            for k in &keys {
                if store.remove(k).is_some() {
                    removed += 1;
                    eprintln!("Logged out of {k}.");
                }
            }
            if removed > 0 {
                store.save()?;
            } else {
                eprintln!("Nothing stored for the selected server.");
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Resolve the selected server and require it to be an HTTP one.
type HttpTarget = (String, Vec<(String, String)>, config::OAuthEntry);

fn http_target(opts: &ServerOpts) -> Result<HttpTarget> {
    if opts.stdio.is_none() && opts.http.is_none() && opts.server.is_none() {
        bail!("no server given: use --http <url> or -s <name>");
    }
    match resolve_target(opts)? {
        Target::Http {
            url,
            headers,
            oauth,
        } => Ok((url, headers, oauth)),
        Target::Stdio { .. } => bail!("OAuth only applies to HTTP servers"),
    }
}

fn emit(
    format: OutputFormat,
    jq: Option<&str>,
    value: &Value,
    text: impl FnOnce() -> String,
) -> Result<()> {
    format::emit(format, jq, value, text)
}

async fn dispatch(
    client: &mut Client,
    cmd: Cmd,
    format: OutputFormat,
    jq: Option<&str>,
) -> Result<ExitCode> {
    match cmd {
        Cmd::Tools => {
            let tools = client.list_all("tools/list", "tools").await?;
            emit(format, jq, &Value::Array(tools.clone()), || {
                output::render_tools(&tools)
            })?;
        }
        Cmd::Describe { tool } => {
            let t = find_tool(client, &tool).await?;
            emit(format, jq, &t, || output::render_tool_detail(&t))?;
        }
        Cmd::Call {
            tool,
            args,
            json_args,
        } => {
            let t = find_tool(client, &tool).await?;
            let schema = t.get("inputSchema").cloned().unwrap_or(Value::Null);
            let arguments = coerce::build_arguments(&schema, json_args.as_deref(), &args)
                .with_context(|| {
                    format!("invalid arguments for '{tool}' (see `mcp2cli describe {tool}`)")
                })?;
            let res = client
                .request("tools/call", json!({"name": tool, "arguments": arguments}))
                .await?;
            let is_error = res.get("isError") == Some(&Value::Bool(true));
            let filter_input = if jq.is_some() {
                format::call_filter_input(&res)
            } else {
                res.clone()
            };
            emit(format, jq, &filter_input, || {
                let text = output::render_call_result(&res);
                if text.is_empty() {
                    String::new()
                } else if text.ends_with('\n') {
                    text
                } else {
                    format!("{text}\n")
                }
            })?;
            if is_error {
                eprintln!("error: tool '{tool}' reported an error");
                return Ok(ExitCode::from(1));
            }
        }
        Cmd::Resources => {
            let resources = client.list_all("resources/list", "resources").await?;
            // Templates are optional; ignore servers that do not implement them.
            let templates = client
                .list_all("resources/templates/list", "resourceTemplates")
                .await
                .unwrap_or_default();
            let value = json!({"resources": resources, "resourceTemplates": templates});
            emit(format, jq, &value, || {
                let mut s = output::render_resources(&resources, "resources");
                if !templates.is_empty() {
                    s.push_str("\nTemplates:\n");
                    s.push_str(&output::render_resources(&templates, "templates"));
                }
                s
            })?;
        }
        Cmd::Read { uri } => {
            let res = client
                .request("resources/read", json!({"uri": uri}))
                .await?;
            emit(format, jq, &res, || {
                res.get("contents")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .map(output::render_resource_contents)
                            .collect::<Vec<_>>()
                            .join("\n")
                            + "\n"
                    })
                    .unwrap_or_default()
            })?;
        }
        Cmd::Prompts => {
            let prompts = client.list_all("prompts/list", "prompts").await?;
            emit(format, jq, &Value::Array(prompts.clone()), || {
                output::render_prompts(&prompts)
            })?;
        }
        Cmd::Prompt { name, args } => {
            let mut map = serde_json::Map::new();
            for a in &args {
                let (k, v) = a
                    .split_once('=')
                    .with_context(|| format!("--arg '{a}' must look like key=value"))?;
                map.insert(k.trim().to_string(), Value::String(v.to_string()));
            }
            let res = client
                .request("prompts/get", json!({"name": name, "arguments": map}))
                .await?;
            emit(format, jq, &res, || output::render_prompt_result(&res))?;
        }
        Cmd::Info => {
            let info = json!({
                "serverInfo": client.server_info,
                "protocolVersion": client.protocol_version,
                "capabilities": client.capabilities,
            });
            emit(format, jq, &info, || {
                format!(
                    "{}\n",
                    serde_json::to_string_pretty(&info).unwrap_or_default()
                )
            })?;
        }
        Cmd::Servers | Cmd::Auth { .. } => unreachable!(),
    }
    Ok(ExitCode::SUCCESS)
}

async fn find_tool(client: &mut Client, name: &str) -> Result<Value> {
    let tools = client.list_all("tools/list", "tools").await?;
    if let Some(t) = tools
        .iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some(name))
    {
        return Ok(t.clone());
    }
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    bail!("unknown tool '{name}'. Available: {}", names.join(", "))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}
