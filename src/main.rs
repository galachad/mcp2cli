mod client;
mod coerce;
mod config;
mod credcmd;
mod creds;
mod format;
mod jobs;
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
mcp2cli auth login -s remote --profile work             # second account on the same server\n  \
mcp2cli auth login -s remote --device                   # headless sign-in\n  \
mcp2cli auth status\n  \
mcp2cli -s everything --bg call slow --arg seconds=30  # background job; prints its id\n  \
mcp2cli jobs list\n  \
mcp2cli jobs result <ID> --wait"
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

    /// Credential profile / account: separate OAuth tokens for the same server URL
    #[arg(
        long,
        visible_alias = "account",
        global = true,
        value_name = "NAME",
        env = "MCP2CLI_PROFILE"
    )]
    profile: Option<String>,

    /// Never start an OAuth login automatically; fail on HTTP 401 instead
    #[arg(long, global = true, visible_alias = "no-login")]
    non_interactive: bool,

    /// Seconds to wait for each server response [default: 60; background tool calls: no limit].
    /// For `jobs wait` / `jobs result --wait`: how long to wait for the job.
    #[arg(long, global = true, value_name = "SECS")]
    timeout: Option<u64>,

    /// Run the command as a detached background job and print its id (see `mcp2cli jobs`)
    #[arg(long, visible_alias = "bg", global = true)]
    background: bool,
}

impl ServerOpts {
    fn timeout_secs(&self) -> u64 {
        self.timeout.unwrap_or(60)
    }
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
        /// Run as an MCP task (poll tasks/get, then tasks/result) when the server and tool
        /// support it; falls back to a normal call otherwise. Background jobs do this by default.
        #[arg(long, conflicts_with = "no_task")]
        task: bool,
        /// Never use MCP task augmentation (unless the tool requires it)
        #[arg(long)]
        no_task: bool,
        /// Requested task lifetime in seconds (servers may shorten it)
        #[arg(long, value_name = "SECS", default_value_t = 86_400)]
        task_ttl: u64,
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
    /// Store headers / environment variables per server and profile (write-only; never printed)
    Creds {
        #[command(subcommand)]
        action: credcmd::CredsCmd,
    },
    /// Inspect and control background jobs started with --background
    Jobs {
        #[command(subcommand)]
        action: JobsCmd,
    },
}

#[derive(Subcommand)]
enum JobsCmd {
    /// List jobs (newest last); filter with --status and -s/--http
    #[command(visible_alias = "ls")]
    List {
        /// Only jobs with this status (repeatable or comma-separated)
        #[arg(long, value_enum, value_delimiter = ',')]
        status: Vec<jobs::Status>,
    },
    /// Show one job's details; --remote also asks the server about its MCP task
    Status {
        id: String,
        /// Query the server with tasks/get (HTTP servers; needs a task-backed job)
        #[arg(long)]
        remote: bool,
    },
    /// Wait until a job finishes (use the global --timeout SECS to bound it); exits with its code
    Wait { id: String },
    /// Print a finished job's result (honours -o/--json/--jq); exits with the job's exit code
    Result {
        id: String,
        /// Wait for the job first if it is still running
        #[arg(long)]
        wait: bool,
    },
    /// Print a job's output log (stdout + stderr of the worker)
    Logs {
        id: String,
        /// Keep printing new output until the job finishes
        #[arg(long, short = 'f')]
        follow: bool,
    },
    /// Cancel a job: ask it to stop (tasks/cancel or notifications/cancelled), then kill it
    Cancel {
        id: String,
        /// Seconds to wait for a cooperative stop before killing the process
        #[arg(long, value_name = "SECS", default_value_t = 5)]
        grace: u64,
    },
    /// Delete jobs and their files
    Rm {
        #[arg(required = true)]
        ids: Vec<String>,
        /// Also remove running jobs (they are killed first)
        #[arg(long)]
        force: bool,
    },
    /// Delete finished jobs older than --older-than (default 7d), or all with --all-finished
    Prune {
        /// Age like 30m, 12h, 7d, 2w (measured from when the job finished)
        #[arg(long, value_name = "AGE", conflicts_with = "all_finished")]
        older_than: Option<String>,
        /// Remove every finished job regardless of age
        #[arg(long)]
        all_finished: bool,
        /// Only show what would be removed
        #[arg(long)]
        dry_run: bool,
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
        /// Forget every stored entry (or, with `--profile`, that profile on every server)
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
    Ok(resolve_connection(opts, config::ResolveMode::Strict)?.0)
}

/// Resolve how to reach the server, plus the source of each sourced credential (never values).
fn resolve_connection(
    opts: &ServerOpts,
    mode: config::ResolveMode,
) -> Result<(Target, Vec<config::ResolvedSource>)> {
    let cli_env = opts
        .env
        .iter()
        .map(|e| config::parse_env(e))
        .collect::<Result<Vec<_>>>()?;
    let cli_headers = opts
        .headers
        .iter()
        .map(|h| config::parse_header(h))
        .collect::<Result<Vec<_>>>()?;
    let cfg = load_config_if_any(opts)?;
    let env_get = |k: &str| std::env::var(k).ok();
    let (target, sources) = if let Some(cmd) = &opts.stdio {
        (config::stdio_target(cmd, cli_env.clone())?, Vec::new())
    } else if let Some(url) = &opts.http {
        let (profile, interactive) = resolve_profile(opts, None, cfg.as_ref())?;
        let stored = stored_creds(opts, url, &profile)?;
        (
            Target::Http {
                url: url.clone(),
                headers: config::merge_pairs(stored.header_pairs(), cli_headers.clone(), true),
                oauth: Default::default(),
                profile,
                interactive,
            },
            Vec::new(),
        )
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
        let (profile, interactive) = resolve_profile(opts, Some(entry), Some(&cfg))?;
        let stored = stored_creds(opts, name, &profile)?;
        let store_h = config::store_header_lookup(&stored);
        let store_e = config::store_env_lookup(&stored);
        let lookups = config::Lookups {
            store_header: &store_h,
            store_env: &store_e,
            env: &env_get,
        };
        let (target, sources) = entry
            .connect(name, &profile, cfg.interactive, lookups, mode)
            .with_context(|| format!("server '{name}'"))?;
        let target = match target {
            Target::Stdio {
                program,
                args,
                env: base,
            } => {
                // Precedence: --env > unsourced stored env > config `env` (store-then-env already applied).
                let stored_env =
                    config::without_sourced(stored.env_pairs(), &sources, config::PairKind::Env);
                let env = config::merge_pairs(
                    config::merge_pairs(base, stored_env, false),
                    cli_env,
                    false,
                );
                Target::Stdio { program, args, env }
            }
            Target::Http {
                url,
                headers: base,
                oauth,
                profile,
                interactive: entry_interactive,
            } => {
                // Precedence: --header > unsourced stored headers > config (store-then-env already applied).
                let stored_headers = config::without_sourced(
                    stored.header_pairs(),
                    &sources,
                    config::PairKind::Header,
                );
                let headers = config::merge_pairs(
                    config::merge_pairs(base, stored_headers, true),
                    cli_headers,
                    true,
                );
                Target::Http {
                    url,
                    headers,
                    oauth,
                    profile,
                    interactive: entry_interactive.or(interactive),
                }
            }
        };
        (target, sources)
    } else {
        bail!("no server given: use --stdio <command>, --http <url> or -s <name> (see --help)");
    };
    if matches!(target, Target::Stdio { .. }) && !opts.headers.is_empty() {
        eprintln!("warning: --header is ignored for stdio servers");
    }
    if matches!(target, Target::Http { .. }) && !opts.env.is_empty() {
        eprintln!("warning: --env is ignored for HTTP servers");
    }
    Ok((target, sources))
}

/// Probe sourced credentials for display (`creds list` / `auth status` / `info`): never errors
/// on a missing required value, and never returns values.
pub(crate) fn probe_sources(opts: &ServerOpts) -> Vec<config::ResolvedSource> {
    resolve_connection(opts, config::ResolveMode::Probe)
        .map(|(_, s)| s)
        .unwrap_or_default()
}

/// Stored static credentials for a server (config name, or URL for `--http`) and profile.
fn stored_creds(opts: &ServerOpts, server: &str, profile: &str) -> Result<creds::StaticCreds> {
    let store = creds::Store::load(&credentials_path(opts)?)?;
    Ok(store
        .static_for(server, profile)
        .cloned()
        .unwrap_or_default())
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

/// The worker of a background job stopped because `jobs cancel` asked it to.
#[derive(Debug)]
struct Canceled;

impl std::fmt::Display for Canceled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("canceled by `mcp2cli jobs cancel`")
    }
}

impl std::error::Error for Canceled {}

fn touches_server(cmd: &Cmd) -> bool {
    !matches!(
        cmd,
        Cmd::Servers | Cmd::Auth { .. } | Cmd::Jobs { .. } | Cmd::Creds { .. }
    )
}

async fn run(cli: Cli, worker: Option<&jobs::Worker>) -> Result<u8> {
    let (format, jq) = resolve_format(&cli.server)?;
    if let Cmd::Jobs { action } = &cli.command {
        return cmd_jobs(&cli.server, action, format, jq.as_deref()).await;
    }
    if let Cmd::Creds { action } = &cli.command {
        if cli.server.background {
            bail!("--background only applies to commands that talk to a server");
        }
        return credcmd::run(&cli.server, action, format, jq.as_deref());
    }
    if cli.server.background {
        if !touches_server(&cli.command) {
            bail!(
                "--background only applies to commands that talk to a server (tools, describe, call, resources, read, prompts, prompt, info)"
            );
        }
        return start_background(&cli, format, jq);
    }
    if let Cmd::Servers = cli.command {
        cmd_servers(&cli.server)?;
        return Ok(0);
    }
    if let Cmd::Auth { action } = &cli.command {
        return cmd_auth(&cli.server, action, format, jq.as_deref()).await;
    }
    let (target, sources) = resolve_connection(&cli.server, config::ResolveMode::Strict)?;
    let mut client = connect_with_auth(&target, &cli.server).await?;
    // Background tool calls may take long: no per-call limit unless --timeout was given.
    let call_timeout = match (cli.server.timeout, worker) {
        (Some(t), _) => Some(Duration::from_secs(t)),
        (None, Some(_)) => None,
        (None, None) => Some(Duration::from_secs(60)),
    };
    let ctx = ExecCtx {
        worker,
        call_timeout,
        sources,
    };
    let outcome = match worker {
        None => execute(&mut client, cli.command, &ctx).await,
        Some(w) => {
            let raced = {
                let fut = execute(&mut client, cli.command, &ctx);
                tokio::pin!(fut);
                tokio::select! {
                    r = &mut fut => Some(r),
                    _ = w.cancelled() => None,
                }
            };
            match raced {
                Some(r) => r,
                None => {
                    cancel_inflight(&mut client, w).await;
                    client.close().await;
                    return Err(Canceled.into());
                }
            }
        }
    };
    client.close().await;
    let outcome = outcome?;
    if let Some(w) = worker {
        w.write_result(outcome.kind, &outcome.value, i32::from(outcome.exit));
    }
    output::present(outcome.kind, &outcome.value, format, jq.as_deref())?;
    if let Some(m) = &outcome.message {
        eprintln!("error: {m}");
    }
    Ok(outcome.exit)
}

/// After a cancel request: stop the remote work the dropped command left behind.
async fn cancel_inflight(client: &mut Client, worker: &jobs::Worker) {
    if let Some(task_id) = client.current_task.clone() {
        if client.supports_task_cancel() {
            match client
                .request_with_timeout(
                    "tasks/cancel",
                    json!({"taskId": task_id}),
                    Some(Duration::from_secs(15)),
                )
                .await
            {
                Ok(t) => {
                    worker.set_task(&t);
                    eprintln!("canceled remote task {task_id}");
                }
                Err(e) => eprintln!("warning: tasks/cancel for {task_id} failed: {e:#}"),
            }
        } else {
            eprintln!(
                "warning: the server does not support tasks/cancel; task {task_id} may keep running"
            );
        }
    } else if let Some(id) = client.inflight_request {
        let params = json!({"requestId": id, "reason": "canceled via mcp2cli jobs cancel"});
        if let Err(e) = client.notify("notifications/cancelled", Some(params)).await {
            eprintln!("warning: could not send notifications/cancelled: {e:#}");
        } else {
            eprintln!("sent notifications/cancelled for request {id}");
        }
    }
}

/// `--background`: validate cheaply, then hand the command to a detached worker.
fn start_background(cli: &Cli, format: OutputFormat, jq: Option<String>) -> Result<u8> {
    let opts = &cli.server;
    let (server, selector) = if let Some(cmd) = &opts.stdio {
        (
            cmd.clone(),
            jobs::Selector {
                stdio: Some(cmd.clone()),
                ..Default::default()
            },
        )
    } else if let Some(url) = &opts.http {
        (
            url.clone(),
            jobs::Selector {
                http: Some(url.clone()),
                ..Default::default()
            },
        )
    } else if let Some(name) = &opts.server {
        let path = config_path(opts)?;
        let cfg = config::load(&path)?;
        if !cfg.servers.contains_key(name) {
            let names: Vec<&str> = cfg.servers.keys().map(String::as_str).collect();
            bail!(
                "no server '{name}' in {} (defined: {})",
                path.display(),
                names.join(", ")
            );
        }
        (
            name.clone(),
            jobs::Selector {
                server: Some(name.clone()),
                ..Default::default()
            },
        )
    } else {
        bail!("no server given: use --stdio <command>, --http <url> or -s <name> (see --help)");
    };
    let mut selector = selector;
    selector.config = opts
        .config
        .as_ref()
        .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()));
    let (command, target) = match &cli.command {
        Cmd::Tools => ("tools", None),
        Cmd::Describe { tool } => ("describe", Some(tool.clone())),
        Cmd::Call { tool, .. } => ("call", Some(tool.clone())),
        Cmd::Resources => ("resources", None),
        Cmd::Read { uri } => ("read", Some(uri.clone())),
        Cmd::Prompts => ("prompts", None),
        Cmd::Prompt { name, .. } => ("prompt", Some(name.clone())),
        Cmd::Info => ("info", None),
        _ => unreachable!("checked by touches_server"),
    };
    let fmt_name = match format {
        OutputFormat::Text => "text",
        OutputFormat::Json => "json",
        OutputFormat::Toon => "toon",
    };
    let job = jobs::spawn(jobs::Launch {
        command: command.to_string(),
        target,
        server,
        selector,
        profile: opts.profile.clone(),
        output: fmt_name.to_string(),
        jq,
    })?;
    let id = &job.meta.id;
    if format == OutputFormat::Text {
        println!("{id}");
        eprintln!(
            "started background job {id} (pid {}); follow it with `mcp2cli jobs status {id}` and get the result with `mcp2cli jobs result {id} --wait`",
            job.meta.pid.unwrap_or(0)
        );
    } else {
        format::emit(format, None, &job.to_value(), String::new)?;
    }
    Ok(0)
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

fn load_config_if_any(opts: &ServerOpts) -> Result<Option<config::Config>> {
    let path = opts.config.clone().or_else(config::default_path);
    match path {
        Some(p) if p.exists() => Ok(Some(config::load(&p)?)),
        _ => Ok(None),
    }
}

/// Profile from `--profile` / `$MCP2CLI_PROFILE`, else the server's default, else `default`.
fn resolve_profile(
    opts: &ServerOpts,
    entry: Option<&config::ServerEntry>,
    cfg: Option<&config::Config>,
) -> Result<(String, Option<bool>)> {
    let profile = match opts
        .profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(p) => creds::normalize_profile(p)?,
        None => match entry
            .and_then(|e| e.profile.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(p) => creds::normalize_profile(p)?,
            None => creds::DEFAULT_PROFILE.to_string(),
        },
    };
    let interactive = entry
        .and_then(|e| e.interactive)
        .or_else(|| cfg.and_then(|c| c.interactive));
    Ok((profile, interactive))
}

fn want_interactive(opts: &ServerOpts, config: Option<bool>) -> bool {
    config::resolve_interactive(
        opts.non_interactive,
        std::env::var("MCP2CLI_INTERACTIVE").ok().as_deref(),
        config,
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
    )
}

fn with_bearer(target: &Target, token: &str) -> Target {
    match target {
        Target::Http {
            url,
            headers,
            oauth,
            profile,
            interactive,
        } => {
            let mut headers = headers.clone();
            headers.push(("Authorization".to_string(), format!("Bearer {token}")));
            Target::Http {
                url: url.clone(),
                headers,
                oauth: oauth.clone(),
                profile: profile.clone(),
                interactive: *interactive,
            }
        }
        other => other.clone(),
    }
}

fn login_hint(opts: &ServerOpts, profile: &str) -> String {
    let mut cmd = match (&opts.server, &opts.http) {
        (Some(n), _) => format!("mcp2cli auth login -s {n}"),
        (_, Some(u)) => format!("mcp2cli auth login --http {u}"),
        _ => "mcp2cli auth login".to_string(),
    };
    if !creds::is_default_profile(profile) {
        cmd.push_str(&format!(" --profile {profile}"));
    }
    cmd
}

/// Connect, using stored OAuth tokens for HTTP servers.
///
/// An explicit `Authorization` header disables OAuth entirely. On HTTP 401 we try a refresh,
/// then (if interactive and not `--no-login`) a full login, and retry once.
async fn connect_with_auth(target: &Target, opts: &ServerOpts) -> Result<Client> {
    let timeout = Duration::from_secs(opts.timeout_secs());
    let Target::Http {
        url,
        headers,
        oauth: oauth_cfg,
        profile,
        interactive,
    } = target
    else {
        return Client::connect(target, timeout).await;
    };
    if config::has_authorization(headers) {
        return Client::connect(target, timeout).await;
    }
    let ctx = oauth::Ctx {
        server_url: url.clone(),
        profile: profile.clone(),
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
    if !want_interactive(opts, *interactive) {
        bail!(
            "{auth}\n  hint: not interactive, so no login was started; run `{}` (add --device on a headless machine)",
            login_hint(opts, profile)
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
) -> Result<u8> {
    let store_path = credentials_path(opts)?;
    let selected = opts.stdio.is_some() || opts.http.is_some() || opts.server.is_some();
    match action {
        AuthCmd::Login { device } => {
            let (url, headers, oauth_cfg, profile, _) = http_target(opts)?;
            if config::has_authorization(&headers) {
                eprintln!(
                    "warning: an Authorization header is set for this server (--header, config, or `creds set-bearer`) and will override the OAuth token"
                );
            }
            let ctx = oauth::Ctx {
                server_url: url,
                profile,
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
            let explicit_profile = opts
                .profile
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(creds::normalize_profile)
                .transpose()?;
            let stdio_server =
                opts.server.is_some() && matches!(resolve_target(opts)?, Target::Stdio { .. });
            let values: Vec<Value> = if selected && stdio_server {
                Vec::new()
            } else if selected {
                let (url, _, _, resolved_profile, _) = http_target(opts)?;
                if explicit_profile.is_some() {
                    vec![oauth::status_value(&store, &resolved_profile, &url, now)]
                } else {
                    let mut rows: Vec<Value> = store
                        .iter_entries()
                        .filter(|(_, u, _)| *u == url)
                        .map(|(p, u, _)| oauth::status_value(&store, p, u, now))
                        .collect();
                    if rows.is_empty() {
                        rows.push(oauth::status_value(&store, &resolved_profile, &url, now));
                    }
                    rows
                }
            } else if let Some(profile) = &explicit_profile {
                let rows: Vec<Value> = store
                    .iter_entries()
                    .filter(|(p, _, _)| p == profile)
                    .map(|(p, u, _)| oauth::status_value(&store, p, u, now))
                    .collect();
                if rows.is_empty() {
                    vec![json!({
                        "profile": profile,
                        "authenticated": false,
                        "credentials_file": store_path.display().to_string(),
                    })]
                } else {
                    rows
                }
            } else {
                store
                    .iter_entries()
                    .map(|(p, u, _)| oauth::status_value(&store, p, u, now))
                    .collect()
            };
            // Stored static credentials: names only, never values.
            let mut values = values;
            let sel_key = opts.server.clone().or_else(|| opts.http.clone());
            if let Some(key) = sel_key.as_deref().filter(|_| selected) {
                for v in values.iter_mut() {
                    let p = v["profile"].as_str().unwrap_or("").to_string();
                    let (h, e) = credcmd::stored_names(&store, key, &p);
                    if !h.is_empty() || !e.is_empty() {
                        v["stored_headers"] = json!(h);
                        v["stored_env"] = json!(e);
                    }
                }
                let covered: Vec<String> = values
                    .iter()
                    .filter_map(|v| v["profile"].as_str().map(String::from))
                    .collect();
                values.extend(credcmd::status_rows(&store, Some(key), &covered));
                if let Some(p) = &explicit_profile {
                    values.retain(|v| v["profile"].as_str() == Some(p.as_str()));
                }
            } else {
                values.extend(
                    credcmd::status_rows(&store, None, &[])
                        .into_iter()
                        .filter(|v| {
                            explicit_profile
                                .as_deref()
                                .is_none_or(|p| v["profile"].as_str() == Some(p))
                        }),
                );
            }
            if opts.server.is_some() {
                let srcs: Vec<Value> = probe_sources(opts).iter().map(|s| s.to_value()).collect();
                if !srcs.is_empty() {
                    let attached = !values.is_empty();
                    for v in values.iter_mut() {
                        v["credential_sources"] = json!(srcs.clone());
                    }
                    if !attached {
                        values.push(json!({
                            "server": opts.server,
                            "kind": "stored-credentials",
                            "credential_sources": srcs,
                        }));
                    }
                }
            }
            // A single selected server with one profile stays an object (backward compatible).
            let payload = if selected && values.len() == 1 {
                values[0].clone()
            } else {
                Value::Array(values.clone())
            };
            emit(format, jq, &payload, || {
                if values.is_empty() {
                    format!("No stored credentials ({}).\n", store_path.display())
                } else {
                    values
                        .iter()
                        .map(|v| {
                            if v["kind"] == "stored-credentials" {
                                credcmd::render_status_row(v) + &credcmd::render_sources(v)
                            } else {
                                oauth::render_status(v)
                                    + &credcmd::render_stored_line(v)
                                    + &credcmd::render_sources(v)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            })?;
        }
        AuthCmd::Logout { all } => {
            let mut store = creds::Store::load(&store_path)?;
            let explicit_profile = opts
                .profile
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(creds::normalize_profile)
                .transpose()?;
            let keys: Vec<(String, String)> = if *all {
                store
                    .iter_entries()
                    .filter(|(p, _, _)| explicit_profile.as_deref().is_none_or(|want| *p == want))
                    .map(|(p, u, _)| (p.to_string(), u.to_string()))
                    .collect()
            } else if selected {
                let (url, _, _, profile, _) = http_target(opts)?;
                vec![(profile, url)]
            } else if let Some(profile) = explicit_profile.clone() {
                store
                    .iter_entries()
                    .filter(|(p, _, _)| *p == profile)
                    .map(|(p, u, _)| (p.to_string(), u.to_string()))
                    .collect()
            } else {
                bail!("choose a server with -s/--http, a --profile, or use `auth logout --all`");
            };
            let mut removed = 0;
            for (profile, url) in &keys {
                if store.remove_for(profile, url).is_some() {
                    removed += 1;
                    if creds::is_default_profile(profile) {
                        eprintln!("Logged out of {url}.");
                    } else {
                        eprintln!("Logged out of {url} (profile {profile}).");
                    }
                }
            }
            if removed > 0 {
                store.save()?;
            } else {
                eprintln!("Nothing stored for the selected server.");
            }
        }
    }
    Ok(0)
}

/// Resolve the selected server and require it to be an HTTP one.
type HttpTarget = (
    String,
    Vec<(String, String)>,
    config::OAuthEntry,
    String,
    Option<bool>,
);

fn http_target(opts: &ServerOpts) -> Result<HttpTarget> {
    if opts.stdio.is_none() && opts.http.is_none() && opts.server.is_none() {
        bail!("no server given: use --http <url> or -s <name>");
    }
    match resolve_target(opts)? {
        Target::Http {
            url,
            headers,
            oauth,
            profile,
            interactive,
        } => Ok((url, headers, oauth, profile, interactive)),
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

// ---------------------------------------------------------------------------
// Background jobs
// ---------------------------------------------------------------------------

fn job_exit_code(job: &jobs::Job) -> u8 {
    match job.status() {
        jobs::Status::Succeeded => 0,
        jobs::Status::Canceled => jobs::EXIT_CANCELED,
        _ => job
            .exit_code()
            .and_then(|c| u8::try_from(c).ok())
            .filter(|c| *c != 0)
            .unwrap_or(2),
    }
}

fn job_summary(job: &jobs::Job) -> String {
    let mut s = format!("{} {}", job.meta.id, job.status().as_str());
    if let Some(c) = job.exit_code() {
        s.push_str(&format!(" (exit {c})"));
    }
    s
}

fn job_command_label(job: &jobs::Job) -> String {
    match &job.meta.target {
        Some(t) => format!("{} {t}", job.meta.command),
        None => job.meta.command.clone(),
    }
}

/// Reload a job from disk until it is terminal or `timeout` passes. Returns false on timeout.
async fn wait_job(job: &mut jobs::Job, timeout: Option<Duration>) -> Result<bool> {
    let start = std::time::Instant::now();
    let mut tick = 0u32;
    loop {
        *job = jobs::load(&job.dir)?;
        if tick % 5 == 0 {
            jobs::refresh(job)?;
        }
        if job.status().is_terminal() {
            return Ok(true);
        }
        if timeout.is_some_and(|t| start.elapsed() >= t) {
            return Ok(false);
        }
        tick += 1;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Connect to a job's server again (non-interactively) and send a task request about its task.
async fn remote_task_request(job: &jobs::Job, method: &str) -> Result<Value> {
    let task_id = job
        .task_id()
        .context("this job has no MCP task (the server or tool did not support tasks)")?;
    let sel = &job.meta.selector;
    let stdio_err = "the job's server is a stdio process owned by the job itself, so its task cannot be reached from outside; the status shown is the last one the job recorded";
    if sel.stdio.is_some() {
        bail!(stdio_err);
    }
    let opts = ServerOpts {
        stdio: None,
        http: sel.http.clone(),
        server: sel.server.clone(),
        headers: Vec::new(),
        env: Vec::new(),
        config: sel.config.clone(),
        output: None,
        json: false,
        jq: None,
        profile: job.meta.profile.clone(),
        non_interactive: true,
        timeout: Some(30),
        background: false,
    };
    let target = resolve_target(&opts)?;
    if matches!(target, Target::Stdio { .. }) {
        bail!(stdio_err);
    }
    let mut client = connect_with_auth(&target, &opts).await?;
    let res = client.request(method, json!({"taskId": task_id})).await;
    client.close().await;
    res
}

fn render_job_detail(v: &Value) -> String {
    let mut out = String::new();
    let field = |out: &mut String, label: &str, val: Option<String>| {
        if let Some(val) = val {
            out.push_str(&format!("{label:<11}{val}\n"));
        }
    };
    let get = |k: &str| {
        v.get(k).map(|x| match x {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
    };
    let now = jobs::now_unix();
    field(&mut out, "id:", get("id"));
    field(&mut out, "status:", get("status"));
    let cmd = match (get("command"), get("target")) {
        (Some(c), Some(t)) => Some(format!("{c} {t}")),
        (c, _) => c,
    };
    field(&mut out, "command:", cmd);
    field(&mut out, "server:", get("server"));
    field(&mut out, "profile:", get("profile"));
    field(&mut out, "pid:", get("pid"));
    field(
        &mut out,
        "created:",
        get("created_at").map(|c| match v.get("created_unix").and_then(Value::as_u64) {
            Some(u) => format!("{c} ({} ago)", jobs::human_age(now.saturating_sub(u))),
            None => c,
        }),
    );
    field(&mut out, "started:", get("started_at"));
    field(&mut out, "finished:", get("finished_at"));
    field(&mut out, "exit code:", get("exit_code"));
    field(&mut out, "error:", get("error"));
    let task_line = |t: &Value| {
        let id = t.get("taskId").and_then(Value::as_str).unwrap_or("?");
        let st = t.get("status").and_then(Value::as_str).unwrap_or("?");
        match t.get("statusMessage").and_then(Value::as_str) {
            Some(m) => format!("{id} ({st}: {m})"),
            None => format!("{id} ({st})"),
        }
    };
    field(&mut out, "task:", v.get("task").map(task_line));
    field(&mut out, "remote:", v.get("remote_task").map(task_line));
    field(&mut out, "remote err:", get("remote_error"));
    field(
        &mut out,
        "argv:",
        v.get("argv").and_then(Value::as_array).map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        }),
    );
    field(&mut out, "dir:", get("dir"));
    out
}

async fn cmd_jobs(
    opts: &ServerOpts,
    action: &JobsCmd,
    format: OutputFormat,
    jq: Option<&str>,
) -> Result<u8> {
    match action {
        JobsCmd::List { status } => {
            let mut all = jobs::list_all()?;
            for j in &mut all {
                jobs::refresh(j)?;
            }
            let rows: Vec<&jobs::Job> = all
                .iter()
                .filter(|j| status.is_empty() || status.contains(&j.status()))
                .filter(|j| {
                    opts.server
                        .as_ref()
                        .is_none_or(|s| j.meta.selector.server.as_ref() == Some(s))
                })
                .filter(|j| {
                    opts.http
                        .as_ref()
                        .is_none_or(|u| j.meta.selector.http.as_ref() == Some(u))
                })
                .filter(|j| {
                    opts.stdio
                        .as_ref()
                        .is_none_or(|c| j.meta.selector.stdio.as_ref() == Some(c))
                })
                .collect();
            let value = Value::Array(rows.iter().map(|j| j.to_value()).collect());
            emit(format, jq, &value, || {
                if rows.is_empty() {
                    return "No background jobs.\n".to_string();
                }
                let now = jobs::now_unix();
                let mut out = format!(
                    "{:<11} {:<10} {:>5}  {:<24} {}\n",
                    "ID", "STATUS", "AGE", "SERVER", "COMMAND"
                );
                for j in &rows {
                    let mut server = j.meta.server.clone();
                    if server.chars().count() > 24 {
                        server = server.chars().take(23).collect::<String>() + "…";
                    }
                    out.push_str(&format!(
                        "{:<11} {:<10} {:>5}  {:<24} {}\n",
                        j.meta.id,
                        j.status().as_str(),
                        jobs::human_age(now.saturating_sub(j.meta.created_unix)),
                        server,
                        job_command_label(j)
                    ));
                }
                out
            })?;
            Ok(0)
        }
        JobsCmd::Status { id, remote } => {
            let mut job = jobs::resolve(id)?;
            jobs::refresh(&mut job)?;
            let mut v = job.to_value();
            v["created_unix"] = job.meta.created_unix.into();
            if *remote {
                match remote_task_request(&job, "tasks/get").await {
                    Ok(t) => v["remote_task"] = t,
                    Err(e) => v["remote_error"] = format!("{e:#}").into(),
                }
            }
            emit(format, jq, &v, || render_job_detail(&v))?;
            Ok(0)
        }
        JobsCmd::Wait { id } => {
            let mut job = jobs::resolve(id)?;
            let done = wait_job(&mut job, opts.timeout.map(Duration::from_secs)).await?;
            emit(format, jq, &job.to_value(), || {
                format!("{}\n", job_summary(&job))
            })?;
            if !done {
                eprintln!(
                    "error: timed out after {}s; job {} is still {}",
                    opts.timeout.unwrap_or(0),
                    job.meta.id,
                    job.status().as_str()
                );
                return Ok(jobs::EXIT_TIMEOUT);
            }
            if let Some(e) = job.state.as_ref().and_then(|s| s.error.as_ref()) {
                eprintln!("job {} {}: {e}", job.meta.id, job.status().as_str());
            }
            Ok(job_exit_code(&job))
        }
        JobsCmd::Result { id, wait } => {
            let mut job = jobs::resolve(id)?;
            jobs::refresh(&mut job)?;
            if !job.status().is_terminal() {
                if !*wait {
                    bail!(
                        "job {} is still {}; use `mcp2cli jobs result {} --wait` or `mcp2cli jobs wait {}`",
                        job.meta.id,
                        job.status().as_str(),
                        job.meta.id,
                        job.meta.id
                    );
                }
                if !wait_job(&mut job, opts.timeout.map(Duration::from_secs)).await? {
                    eprintln!(
                        "error: timed out after {}s; job {} is still {}",
                        opts.timeout.unwrap_or(0),
                        job.meta.id,
                        job.status().as_str()
                    );
                    return Ok(jobs::EXIT_TIMEOUT);
                }
            }
            let explicit = opts.output.is_some() || opts.json || opts.jq.is_some();
            let (format, jq) = if explicit {
                (format, jq.map(String::from))
            } else {
                (
                    OutputFormat::parse_name(&job.meta.output).unwrap_or(format),
                    job.meta.jq.clone(),
                )
            };
            match jobs::read_result(&job)? {
                Some((kind, value, _)) => {
                    output::present(&kind, &value, format, jq.as_deref())?;
                    if job.status() == jobs::Status::Failed {
                        if let Some(t) = job.meta.target.as_ref().filter(|_| kind == "call") {
                            eprintln!("error: tool '{t}' reported an error");
                        }
                    }
                }
                None => {
                    let msg = job
                        .state
                        .as_ref()
                        .and_then(|s| s.error.clone())
                        .unwrap_or_else(|| "no result was recorded".into());
                    eprintln!(
                        "error: job {} {}: {msg}",
                        job.meta.id,
                        job.status().as_str()
                    );
                }
            }
            Ok(job_exit_code(&job))
        }
        JobsCmd::Logs { id, follow } => {
            use std::io::{Read, Seek, SeekFrom, Write};
            let mut job = jobs::resolve(id)?;
            let path = job.log_path();
            let mut pos = 0u64;
            let mut stdout = std::io::stdout();
            let mut tick = 0u32;
            loop {
                if let Ok(mut f) = std::fs::File::open(&path) {
                    f.seek(SeekFrom::Start(pos))?;
                    let mut buf = Vec::new();
                    f.read_to_end(&mut buf)?;
                    pos += buf.len() as u64;
                    stdout.write_all(&buf)?;
                    stdout.flush()?;
                }
                if !*follow {
                    break;
                }
                // Read once more after the job turns terminal so the tail is not lost.
                let was_terminal = job.status().is_terminal();
                if was_terminal {
                    break;
                }
                job = jobs::load(&job.dir)?;
                if tick % 5 == 0 {
                    jobs::refresh(&mut job)?;
                }
                tick += 1;
                if !job.status().is_terminal() {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
            Ok(0)
        }
        JobsCmd::Cancel { id, grace } => {
            let mut job = jobs::resolve(id)?;
            jobs::refresh(&mut job)?;
            if job.status().is_terminal() {
                emit(format, jq, &job.to_value(), || {
                    format!("job {} already {}\n", job.meta.id, job.status().as_str())
                })?;
                return Ok(0);
            }
            jobs::request_cancel(&job)?;
            let stopped = wait_job(&mut job, Some(Duration::from_secs(*grace))).await?;
            if !stopped {
                if let Some(pid) = job.pid() {
                    jobs::kill_tree(pid);
                }
                // The worker may have finished while we were killing it.
                job = jobs::load(&job.dir)?;
                if !job.status().is_terminal() {
                    let remote_open = job.task_id().is_some()
                        && !job
                            .task_status()
                            .is_some_and(|s| client::TASK_TERMINAL.contains(&s.as_str()));
                    jobs::force_state(
                        &mut job,
                        jobs::Status::Canceled,
                        i32::from(jobs::EXIT_CANCELED),
                        format!("killed by `mcp2cli jobs cancel` after a {grace}s grace period"),
                    )?;
                    if remote_open {
                        match remote_task_request(&job, "tasks/cancel").await {
                            Ok(_) => eprintln!("sent tasks/cancel to the server"),
                            Err(e) => eprintln!("warning: remote task not canceled: {e:#}"),
                        }
                    }
                }
            }
            emit(format, jq, &job.to_value(), || {
                format!("{}\n", job_summary(&job))
            })?;
            Ok(0)
        }
        JobsCmd::Rm { ids, force } => {
            let mut removed = Vec::new();
            for id in ids {
                let mut job = jobs::resolve(id)?;
                jobs::refresh(&mut job)?;
                if !job.status().is_terminal() {
                    if !*force {
                        bail!(
                            "job {} is still {}; cancel it first or pass --force",
                            job.meta.id,
                            job.status().as_str()
                        );
                    }
                    let _ = jobs::request_cancel(&job);
                    if let Some(pid) = job.pid() {
                        jobs::kill_tree(pid);
                    }
                }
                std::fs::remove_dir_all(&job.dir)
                    .with_context(|| format!("cannot remove {}", job.dir.display()))?;
                removed.push(job.meta.id.clone());
            }
            let v = json!({"removed": removed});
            emit(format, jq, &v, || {
                removed
                    .iter()
                    .fold(String::new(), |s, id| s + "removed " + id + "\n")
            })?;
            Ok(0)
        }
        JobsCmd::Prune {
            older_than,
            all_finished,
            dry_run,
        } => {
            let age = if *all_finished {
                Duration::ZERO
            } else {
                jobs::parse_duration(older_than.as_deref().unwrap_or("7d"))?
            };
            let now = jobs::now_unix();
            let mut removed = Vec::new();
            for mut job in jobs::list_all()? {
                jobs::refresh(&mut job)?;
                if !job.status().is_terminal()
                    || now.saturating_sub(job.finished_or_created_unix()) < age.as_secs()
                {
                    continue;
                }
                if !*dry_run {
                    std::fs::remove_dir_all(&job.dir)
                        .with_context(|| format!("cannot remove {}", job.dir.display()))?;
                }
                removed.push(job.meta.id.clone());
            }
            let v = json!({"removed": removed, "dry_run": dry_run});
            emit(format, jq, &v, || {
                let verb = if *dry_run { "would remove" } else { "removed" };
                let mut s = removed.iter().fold(String::new(), |s, id| {
                    s + verb
                        + " "
                        + id
                        + "
"
                });
                s.push_str(&format!("{verb} {} job(s)\n", removed.len()));
                s
            })?;
            Ok(0)
        }
    }
}

/// What a server command produced, before rendering.
struct Outcome {
    /// Which renderer to use (see `output::present`).
    kind: &'static str,
    value: Value,
    exit: u8,
    /// Printed on stderr after the output (e.g. a tool reported an error).
    message: Option<String>,
}

impl Outcome {
    fn ok(kind: &'static str, value: Value) -> Self {
        Outcome {
            kind,
            value,
            exit: 0,
            message: None,
        }
    }
}

struct ExecCtx<'a> {
    worker: Option<&'a jobs::Worker>,
    /// Limit for the long-running request (`tools/call` / `tasks/result`); `None` = no limit.
    call_timeout: Option<Duration>,
    /// How sourced credentials were resolved (names and origins, never values).
    sources: Vec<config::ResolvedSource>,
}

async fn execute(client: &mut Client, cmd: Cmd, ctx: &ExecCtx<'_>) -> Result<Outcome> {
    Ok(match cmd {
        Cmd::Tools => {
            let tools = client.list_all("tools/list", "tools").await?;
            Outcome::ok("tools", Value::Array(tools))
        }
        Cmd::Describe { tool } => Outcome::ok("describe", find_tool(client, &tool).await?),
        Cmd::Call {
            tool,
            args,
            json_args,
            task,
            no_task,
            task_ttl,
        } => {
            let t = find_tool(client, &tool).await?;
            let schema = t.get("inputSchema").cloned().unwrap_or(Value::Null);
            let arguments = coerce::build_arguments(&schema, json_args.as_deref(), &args)
                .with_context(|| {
                    format!("invalid arguments for '{tool}' (see `mcp2cli describe {tool}`)")
                })?;
            let params = json!({"name": tool, "arguments": arguments});
            let support = client::tool_task_support(&t);
            let use_task = if !client.supports_tool_tasks() {
                if task {
                    eprintln!("note: the server does not support MCP tasks; making a normal call");
                }
                false
            } else {
                match support {
                    "required" => true,
                    "optional" => !no_task && (task || ctx.worker.is_some()),
                    _ => {
                        if task {
                            eprintln!(
                                "note: tool '{tool}' does not support task execution; making a normal call"
                            );
                        }
                        false
                    }
                }
            };
            let res = if use_task {
                let worker = ctx.worker;
                let mut last = String::new();
                let mut on_update = |t: &Value| {
                    if let Some(w) = worker {
                        w.set_task(t);
                    }
                    let id = t.get("taskId").and_then(Value::as_str).unwrap_or("?");
                    let status = t.get("status").and_then(Value::as_str).unwrap_or("?");
                    let line = match t.get("statusMessage").and_then(Value::as_str) {
                        Some(m) => format!("task {id}: {status} ({m})"),
                        None => format!("task {id}: {status}"),
                    };
                    if line != last {
                        eprintln!("{line}");
                        last = line;
                    }
                };
                client
                    .call_tool_as_task(
                        params,
                        Some(task_ttl.saturating_mul(1000)),
                        ctx.call_timeout,
                        &mut on_update,
                    )
                    .await?
            } else {
                client
                    .request_with_timeout("tools/call", params, ctx.call_timeout)
                    .await?
            };
            let is_error = res.get("isError") == Some(&Value::Bool(true));
            Outcome {
                kind: "call",
                value: res,
                exit: u8::from(is_error),
                message: is_error.then(|| format!("tool '{tool}' reported an error")),
            }
        }
        Cmd::Resources => {
            let resources = client.list_all("resources/list", "resources").await?;
            // Templates are optional; ignore servers that do not implement them.
            let templates = client
                .list_all("resources/templates/list", "resourceTemplates")
                .await
                .unwrap_or_default();
            Outcome::ok(
                "resources",
                json!({"resources": resources, "resourceTemplates": templates}),
            )
        }
        Cmd::Read { uri } => Outcome::ok(
            "read",
            client
                .request("resources/read", json!({"uri": uri}))
                .await?,
        ),
        Cmd::Prompts => Outcome::ok(
            "prompts",
            Value::Array(client.list_all("prompts/list", "prompts").await?),
        ),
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
            Outcome::ok("prompt", res)
        }
        Cmd::Info => {
            let mut info = json!({
                "serverInfo": client.server_info,
                "protocolVersion": client.protocol_version,
                "capabilities": client.capabilities,
            });
            if !ctx.sources.is_empty() {
                info["credentialSources"] =
                    json!(ctx.sources.iter().map(|s| s.to_value()).collect::<Vec<_>>());
            }
            Outcome::ok("info", info)
        }
        Cmd::Servers | Cmd::Auth { .. } | Cmd::Jobs { .. } | Cmd::Creds { .. } => unreachable!(),
    })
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
    let cli = Cli::parse();
    let worker = jobs::Worker::from_env();
    if let Some(w) = &worker {
        w.mark_running();
    }
    let (code, error, canceled) = match run(cli, worker.as_ref()).await {
        Ok(code) => (code, None, false),
        Err(e) => {
            eprintln!("error: {e:#}");
            if e.is::<Canceled>() {
                (jobs::EXIT_CANCELED, Some(e.to_string()), true)
            } else {
                (2, Some(format!("{e:#}")), false)
            }
        }
    };
    if let Some(w) = &worker {
        let status = if canceled {
            jobs::Status::Canceled
        } else if code == 0 {
            jobs::Status::Succeeded
        } else {
            jobs::Status::Failed
        };
        w.finish(status, i32::from(code), error);
    }
    ExitCode::from(code)
}
