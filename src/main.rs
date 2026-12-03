mod client;
mod coerce;
mod config;
mod format;
mod output;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use client::Client;
use config::Target;
use format::OutputFormat;
use serde_json::{Value, json};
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
mcp2cli -s everything call get-sum --arg a=1 --arg b=2 -o toon"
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
            } => {
                base.extend(headers);
                Target::Http { url, headers: base }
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
    let target = resolve_target(&cli.server)?;
    let mut client = Client::connect(&target, Duration::from_secs(cli.server.timeout)).await?;
    let result = dispatch(&mut client, cli.command, format, jq.as_deref()).await;
    client.close().await;
    result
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
        Cmd::Servers => unreachable!(),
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
