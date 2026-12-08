# mcp2cli

[![Crates.io](https://img.shields.io/crates/v/mcp2cli-rs.svg)](https://crates.io/crates/mcp2cli-rs)

Turn any [MCP](https://modelcontextprotocol.io) (Model Context Protocol) server into a command-line tool.

`mcp2cli` connects to an MCP server over **stdio** or **Streamable HTTP**, performs the MCP
`initialize` handshake, and exposes the server's tools, resources and prompts as ordinary
subcommands. Arguments are converted to the right JSON types using each tool's `inputSchema`,
so `--arg count=3` becomes the number `3` and `--arg tags=a,b` becomes `["a","b"]` when the schema says so.

```console
$ mcp2cli --stdio "npx -y @modelcontextprotocol/server-everything" tools
echo(message: string)
    Echoes back the input string
get-sum(a: number, b: number)
    Returns the sum of two numbers
...

$ mcp2cli --stdio "npx -y @modelcontextprotocol/server-everything" call get-sum --arg a=2 --arg b=40.5
The sum of 2 and 40.5 is 42.5.
```

## Install

### Download prebuilt binaries

Each [GitHub Release](https://github.com/galachad/mcp2cli/releases) attaches archives for Linux (gnu and static musl, x86_64 and ARM64), macOS (Intel, Apple Silicon, and a universal binary), and Windows (x86_64 and ARM64). Every archive contains the `mcp2cli` binary, `README.md` and `LICENSE`. Checksums are in `SHA256SUMS` and in each archive's `.sha256` sidecar.

**Linux (x86_64, statically linked musl):**

```sh
VER=0.5.2
curl -fsSL "https://github.com/galachad/mcp2cli/releases/download/v${VER}/mcp2cli-${VER}-x86_64-unknown-linux-musl.tar.gz" \
  | tar -xz
sudo install -m 755 "mcp2cli-${VER}-x86_64-unknown-linux-musl/mcp2cli" /usr/local/bin/
mcp2cli --version
```

For ARM64 Linux, replace `x86_64` with `aarch64` in the filename. The `*-unknown-linux-gnu` archives are dynamically linked against glibc if you prefer those.

**macOS (universal, Intel + Apple Silicon):**

```sh
VER=0.5.2
curl -fsSL "https://github.com/galachad/mcp2cli/releases/download/v${VER}/mcp2cli-${VER}-universal-apple-darwin.tar.gz" \
  | tar -xz
sudo install -m 755 "mcp2cli-${VER}-universal-apple-darwin/mcp2cli" /usr/local/bin/
```

Per-architecture macOS builds (`x86_64-apple-darwin`, `aarch64-apple-darwin`) are also attached.

**Windows (x86_64, PowerShell):**

```powershell
$ver = "0.5.2"
$zip = "mcp2cli-$ver-x86_64-pc-windows-msvc.zip"
Invoke-WebRequest -Uri "https://github.com/galachad/mcp2cli/releases/download/v$ver/$zip" -OutFile $zip
Expand-Archive $zip -DestinationPath .
# Then copy mcp2cli-$ver-x86_64-pc-windows-msvc\mcp2cli.exe onto your PATH
```

ARM64 Windows uses `aarch64-pc-windows-msvc` in the filename.

`install.sh --with-binary` downloads the matching prebuilt asset (Linux musl, macOS universal, or Windows) into `~/.local/bin`, and falls back to `cargo install` if no asset matches. Pin a version with `MCP2CLI_VERSION` and the install directory with `MCP2CLI_BIN_DIR`.

### Build from source

Requires Rust 1.85 or newer. The crates.io package is [`mcp2cli-rs`](https://crates.io/crates/mcp2cli-rs)
(`mcp2cli` was already taken); it still installs the `mcp2cli` binary.

```sh
cargo install mcp2cli-rs --locked
```

From git, or from a local checkout:

```sh
cargo install --git https://github.com/galachad/mcp2cli --locked
```

Or:

```sh
git clone https://github.com/galachad/mcp2cli
cd mcp2cli
cargo build --release      # binary: target/release/mcp2cli
```

## Agent skill

Teach coding agents (Claude Code, Codex, Cursor, Gemini CLI, OpenCode, GitHub Copilot, and others) how to use mcp2cli with one command:

```sh
curl -fsSL https://raw.githubusercontent.com/galachad/mcp2cli/main/install.sh | sh
```

The script auto-detects installed harnesses and, by default, installs a **user-level** skill (`--global`). It never overwrites unrelated files.

```sh
# Explicit targets (repeatable). --agent all hits every known harness.
curl -fsSL https://raw.githubusercontent.com/galachad/mcp2cli/main/install.sh | sh -s -- --agent claude --agent cursor

# Project-level (git root, or --dir). Commit the result so the team gets the skill.
./install.sh --project --agent all

# Also install the mcp2cli binary (skipped if it is already on PATH)
curl -fsSL https://raw.githubusercontent.com/galachad/mcp2cli/main/install.sh | sh -s -- --with-binary

# Preview or remove
./install.sh --dry-run --agent all
./install.sh --uninstall --agent claude
```

You can also install with the [skills](https://github.com/vercel-labs/skills) CLI, which discovers `skills/mcp2cli/SKILL.md` in this repo:

```sh
npx skills add galachad/mcp2cli --skill mcp2cli -g -a claude-code -y
```

### Harness paths

The installer writes `<parent>/mcp2cli/SKILL.md` to each harness's official skill directory:

| `--agent` | Global (default) | Project (`--project`) | Source |
|-----------|------------------|-----------------------|--------|
| `claude` | `~/.claude/skills/` | `.claude/skills/` | [Claude Code skills](https://code.claude.com/docs/en/skills) |
| `codex` | `~/.agents/skills/` | `.agents/skills/` | [Codex / ChatGPT skills](https://learn.chatgpt.com/docs/build-skills) (`~/.codex/skills` is [legacy](https://github.com/openai/codex/issues/14337)) |
| `cursor` | `~/.cursor/skills/` | `.cursor/skills/` | [Cursor skills](https://cursor.com/docs/skills) (also reads `.agents/skills` and `~/.agents/skills`) |
| `gemini` | `~/.gemini/skills/` | `.gemini/skills/` | [Gemini CLI skills](https://geminicli.com/docs/cli/creating-skills/) (alias `.agents/skills`) |
| `opencode` | `~/.config/opencode/skills/` | `.opencode/skills/` | [OpenCode skills](https://opencode.ai/docs/skills) |
| `copilot` | `~/.copilot/skills/` | `.github/skills/` | [GitHub Copilot agent skills](https://docs.github.com/en/copilot/concepts/customizations/agent-skills) |
| `agents` | `~/.agents/skills/` | `.agents/skills/` | Shared [Agent Skills](https://agentskills.io) path used by Codex, Cursor, Gemini, Copilot, and OpenCode |

If no harness is detected, the script installs to the shared `agents` path and tells you how to target a harness explicitly. From a git clone the install is a symlink (so `git pull` updates the skill); `curl | sh` copies files. Use `--copy` to force a copy.

## Usage

Pick a server with exactly one of:

| Flag | Meaning |
|------|---------|
| `--stdio "<command>"` | Spawn the command and speak MCP over its stdin/stdout |
| `--http <url>` | Connect to a Streamable HTTP endpoint (e.g. `https://host/mcp`) |
| `-s, --server <name>` | Use a named server from the [config file](#config-file) |

Other global options (valid before or after the subcommand):

| Flag | Meaning |
|------|---------|
| `-H, --header 'Name: value'` | Extra HTTP header, repeatable (e.g. for `Authorization`) |
| `-e, --env KEY=VALUE` | Extra environment variable for a stdio server, repeatable |
| `--config <file>` | Config file path (default `~/.config/mcp2cli/servers.toml`, or `$MCP2CLI_CONFIG`) |
| `-o, --output text|json|toon` | Output format (default `text`; can also be set in the config file) |
| `--json` | Shorthand for `--output json` |
| `--jq '<filter>'` | Apply a [jq](https://jqlang.github.io/jq/) expression to the JSON value before rendering (built-in; no `jq` binary needed) |
| `--profile, --account <name>` | Credential profile (separate OAuth tokens for the same server URL). Also `$MCP2CLI_PROFILE` |
| `--non-interactive, --no-login` | Never start an OAuth login automatically; fail on HTTP 401 instead |
| `--timeout <secs>` | Per-request timeout (default 60; background tool calls have no limit unless set). For `jobs wait`/`jobs result --wait`: how long to wait |
| `--background, --bg` | Run the command as a detached [background job](#background-jobs) and print its id |
| `--elicit-json <JSON\|FILE\|->` | Pre-supplied answers for server [elicitation](#elicitation-sampling-and-roots) requests |
| `--sampling-cmd "<command>"` | Answer server [sampling](#sampling) requests with an external command |
| `--root <DIR>` | Directory offered to the server as a [root](#roots) (repeatable) |
| `--refresh` / `--no-cache` | Bypass the [list cache](#list-cache) (`--refresh` re-fetches and updates it) |
| `--ca-cert <PEM>` | Extra PEM CA bundle to trust for HTTPS (internal/corporate CAs). Also `$MCP2CLI_CA_CERT`, or `ca_cert` in the config |

### Subcommands

| Command | What it does |
|---------|--------------|
| `tools` | List tools as `name(arg: type, optional?: type)` plus a description |
| `describe <tool>` | Full description and argument list of one tool |
| `call <tool> [--arg k=v]... [--json-args '{...}'] [--task \| --no-task] [--task-ttl SECS] [--save-dir DIR]` | Call a tool and print its content (`--task`: run it as an [MCP task](#mcp-tasks); `--save-dir`: [write binary content to files](#saving-binary-results)) |
| `resources` | List resources and resource templates |
| `read <uri> [--save-dir DIR]` | Read a resource |
| `watch <uri> [--once \| --count N] [--interval SECS] [--no-initial]` | [Watch a resource](#watching-resources) for changes (`resources/subscribe`, or polling) |
| `prompts` | List prompts |
| `prompt <name> [--arg k=v]...` | Render a prompt |
| `info` | Server name, version, negotiated protocol version and capabilities |
| `servers` | List servers from the config file (doesn't connect) |
| `doctor [-s NAME \| --all] [--no-update-check]` | [Check](#doctor) config, credentials, connectivity, protocol, auth and cache; exit 1 on failure |
| `cache status` / `cache clear [-s NAME]` | Show or delete [cached lists](#list-cache) |
| `auth login [--device] [--scope S]... [--profile NAME]` | Sign in to an OAuth-protected HTTP server (see [OAuth](#oauth)) |
| `auth status [--profile NAME]` | Show stored sign-in state, including profiles (never prints tokens) |
| `auth logout [--profile NAME] [--all]` | Revoke the tokens at the server (RFC 7009, when supported) and forget them and the registered client |
| `creds set-header NAME` / `set-bearer` / `set-env NAME` | Store a header / bearer token / stdio env var per server and profile (write-only; see [Stored credentials](#stored-credentials-headers-and-env)) |
| `creds list` / `unset-header NAME` / `unset-env NAME` / `rm [--all-profiles]` | List what is stored (names + fingerprints, never values) and delete it |
| `jobs list [--status S,...] [-s NAME]` | List [background jobs](#background-jobs) (alias `jobs ls`) |
| `jobs status <id> [--remote]` | Job details; `--remote` also queries the server's MCP task |
| `jobs wait <id> [--timeout SECS]` | Wait for a job; exits with its exit code |
| `jobs result <id> [--wait] [--save-dir DIR]` | Print a finished job's result (honours `-o`/`--json`/`--jq`) |
| `jobs logs <id> [--follow]` | The job's stdout + stderr |
| `jobs cancel <id> [--grace SECS]` | Cancel cooperatively (MCP cancel), then kill after the grace period |
| `jobs rm <id>... [--force]` / `jobs prune [--older-than AGE \| --all-finished] [--dry-run]` | Delete jobs |

### Calling tools

```sh
# stdio server
mcp2cli --stdio "npx -y @modelcontextprotocol/server-everything" call echo --arg message="hello world"

# Streamable HTTP with auth
mcp2cli --http https://example.com/mcp --header "Authorization: Bearer $TOKEN" tools

# Whole argument object as JSON (--arg values override it)
mcp2cli -s everything call get-sum --json-args '{"a": 1, "b": 2}'

# Raw JSON result
mcp2cli -s everything call get-structured-content --arg location=Chicago --json

# Built-in jq filter (no jq binary needed)
mcp2cli -s everything tools --jq '.[].name'
mcp2cli -s everything call get-structured-content --arg location=Chicago --jq .temperature

# TOON output (compact, tabular arrays — useful for LLM prompts)
mcp2cli -s everything tools -o toon
mcp2cli -s everything call get-sum --arg a=1 --arg b=2 --jq '{a, b, sum: .}' -o toon
```

#### How `--arg key=value` is converted

The value is converted according to the property's JSON Schema in the tool's `inputSchema`:

| Schema | `--arg` | Sent as |
|--------|---------|---------|
| `string` | `name=007` | `"007"` (never guessed into a number) |
| `integer` / `number` | `n=42`, `x=2.5` | `42`, `2.5` (error if not numeric) |
| `boolean` | `flag=true` (also `yes/no/on/off/1/0`) | `true` |
| `array` | `tags=a,b,c` or `tags=a --arg tags=b` or `tags='["a","b"]'` | `["a","b","c"]`, items converted per `items` schema |
| `object` | `opts='{"k":1}'` | the JSON object |
| `enum` | `mode=fast` | the matching enum value (error listing allowed values otherwise) |
| `["integer","null"]`, `anyOf`/`oneOf` | `x=null`, `x=7` | the first matching type |
| no schema info | `k=5`, `k=true`, `k=hello` | best guess: number, boolean, JSON, else string |

`call` checks that all `required` arguments are present before contacting the tool and tells you
what's missing. Use `mcp2cli describe <tool>` to see the expected arguments.

### Output formats and `--jq`

`-o/--output` selects how results are printed (`--json` is a shorthand for `-o json`):

| Format | Without `--jq` | With `--jq` |
|--------|----------------|-------------|
| `text` (default) | Human-readable tool signatures, text content, etc. | Strings printed raw (like `jq -r`), other values as compact JSON; one result per line |
| `json` | Pretty-printed JSON (the same payload `--json` has always produced) | Compact JSON, one result per line (NDJSON) |
| `toon` | [TOON](https://github.com/toon-format/toon) (Token-Oriented Object Notation), including tabular arrays of uniform objects | Each filtered value as TOON; multiple results are separated by a newline (or a blank line if a document is multi-line) |

`--jq` runs a jq expression with a built-in engine ([jaq](https://github.com/01mf02/jaq)); you do not need a `jq` binary. An invalid filter or a runtime error exits with code 2.

The filter is applied to the JSON value of the command:

* `tools` / `prompts`: the array of definitions
* `describe`: the tool object
* `resources` / `read` / `prompt` / `info`: the same JSON `--json` would print
* `call`: `structuredContent` if the tool returned it; otherwise a single text content block parsed as JSON when possible; otherwise the raw `tools/call` result

```sh
mcp2cli -s everything tools --jq '.[].name'
# echo
# get-sum
# ...

mcp2cli -s everything call get-structured-content --arg location=Chicago --jq .temperature
# 36
```

You can set a default format in the config file (CLI `-o` / `--json` still win):

```toml
output = "toon"
```

A per-server `output = "json"` in `servers.toml` overrides the top-level default.

### Exit codes

* Text content is printed as is. Images/audio/blobs are summarised (use `--save-dir DIR` to write them to files, or
  `--json` / `-o toon` to get the structured data); embedded resources print their text.
* If a tool has only `structuredContent`, that is printed as JSON in text mode.
* Exit code `0` on success, `1` if the tool reported `isError`, `2` for CLI, connection, protocol or jq-filter errors.
  `jobs wait` / `jobs result` exit with the job's code, `130` for a canceled job and `124` when `--timeout` expires.
  Ctrl-C on a foreground call cancels it at the server (`tasks/cancel` or `notifications/cancelled`) and exits `130`.
  `watch` exits `124` when `--timeout` ends it before `--count` updates; `doctor` exits `1` when a check fails.
* The stdio server's own stderr is passed through to your terminal.

## Stored credentials (headers and env)

Not every server uses OAuth. `mcp2cli creds` stores static credentials, such as an API key header, a bearer token or a
stdio server's `GITHUB_TOKEN`, **per server and per profile**. They are added automatically to every request or spawned
server afterwards (including [background jobs](#background-jobs) and `jobs status --remote`). They are **write-only**:
no command can print them back.

```sh
# HTTP servers (headers). The value is asked for with a hidden prompt:
mcp2cli creds set-header X-Api-Key -s remote
mcp2cli creds set-bearer -s remote --profile work         # Authorization: Bearer <token>
# Scripts / CI: from stdin or an environment variable, never from argv
op read op://vault/remote/token | mcp2cli creds set-bearer -s remote --stdin
mcp2cli creds set-header X-Api-Key -s remote --from-env REMOTE_API_KEY
# stdio servers (environment variables)
mcp2cli creds set-env GITHUB_TOKEN -s github --from-env GITHUB_TOKEN
# Ad-hoc HTTP URL (stored under the URL instead of a config name)
mcp2cli creds set-bearer --http https://mcp.example.com/mcp

# Overwriting needs --force (also when only the capitalisation of the name differs)
mcp2cli creds set-bearer -s remote --force

mcp2cli creds list                      # server, profile, type, name, fingerprint, updated: no values
mcp2cli creds unset-header X-Api-Key -s remote
mcp2cli creds rm -s remote [--profile work | --all-profiles]
mcp2cli auth status -s remote           # also names the stored headers
```

* **Key:** the server name from `servers.toml` (`-s NAME`) or the URL (`--http URL`), plus the [profile](#multiple-accounts-profiles)
  (`--profile`, `$MCP2CLI_PROFILE`, the server's default, else `default`). Different profiles of the same server never
  share values. An ad-hoc `--stdio "cmd"` has no stable name, so it cannot hold stored credentials (define it in `servers.toml`).
  `set-*` checks that the name exists in the config (typo guard) and that the kind fits (headers for `http` servers, env for stdio).
* **Where the value comes from:** a hidden terminal prompt by default, `--stdin` (one value; the trailing newline is
  dropped) or `--from-env VAR`. There is deliberately **no `--value`**: arguments end up in shell history and in `ps`
  (`--value` is rejected with an explanation). Without a terminal and without `--stdin`/`--from-env` the command fails
  (exit 2) instead of prompting; this also applies with `--non-interactive` / `MCP2CLI_INTERACTIVE=0`.
* **Overwriting:** `set-*` fails (exit 2, before asking for the value) when that name is already stored for the same
  server and profile, unless `--force` is given. Header names match case-insensitively.
* **Write-only:** `creds list` and `auth status` show names, profile, timestamps and a *fingerprint* (the first 8 hex
  characters of `sha256(random salt ‖ value)`; the salt stays in the file, so it reveals nothing about the value but
  tells you whether it changed). Values are never printed by any command, in text, JSON or TOON, nor put in error
  messages (parse errors of the credentials file are reduced to a line number), the stored command line of background
  jobs, or `info` / `servers` output. The only place a value exists is `credentials.toml` (mode `0600`, atomic writes).
  *This protects against the CLI, not against someone who can read your files or your process environment.*
* **Precedence when sending** (highest first), header names compared case-insensitively:
  1. `--header` / `-H` on the command line
  2. For a name **not** declared as [sourced](#store-then-env) in the config: auto-applied stored credentials
     (`creds set-header` / `set-bearer`)
  3. The config value. A plain string is used as-is (after `${VAR}` / `$(command)` expansion). A *sourced*
     entry resolves as: store (current server + profile, `credential` key) → env var(s) in order → `default` →
     error if `required` (the default) or omit if `required = false`. A `format` is applied to the raw value.
     Auto-applied stored credentials of the same name are **not** added on top, so a `format` is not overwritten.

  For stdio servers the same rules apply with `--env`, `creds set-env` and `[servers.NAME].env` (and
  `[servers.NAME.profiles.P].env`).
* **Stored `Authorization` vs OAuth:** like any explicit `Authorization` header, a stored one **wins over OAuth**: the
  stored token is sent and OAuth (stored tokens, on-demand login) is not used for that server and profile. Remove it
  with `creds unset-header Authorization -s NAME` to use OAuth again. `set-header Authorization` prints a note.
* `auth logout` only touches OAuth state; stored headers and env are removed with `creds unset-*` / `creds rm`.
* Stored `$(...)` or `${VAR}` in a value is kept literally (no expansion), unlike values in `servers.toml`.
* `creds list` (with `-s`), `auth status` and `info` may show the *source* used for a sourced entry (`store`,
  `env $VAR`, `default`, or `missing`) but never the value. `creds set-*` mentions the matching config entry when
  there is one.

### Store then env

In `servers.toml`, a header (HTTP) or env var (stdio) can be a table instead of a string: mcp2cli then reads the
[internal credentials store](#stored-credentials-headers-and-env) first, and if nothing is stored falls back to the
environment. This is resolved when the command runs, including inside a [background job](#background-jobs) worker
(which inherits the environment of the process that started it).

```toml
[servers.remote]
http = "https://example.com/mcp"
# credential defaults to the header name; env may be a string or a list; format is optional
headers = { Authorization = { credential = "token", env = ["REMOTE_TOKEN", "ALT_TOKEN"], format = "Bearer {}" } }

# Long form, equivalent:
# [servers.remote.headers.X-Api-Key]
# credential = "X-Api-Key"
# env = "REMOTE_KEY"
# required = false          # omit the header if neither store nor env has a value (default: true)

[servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_TOKEN = { credential = "GITHUB_TOKEN", env = "GH_TOKEN" } }

[servers.github.profiles.work]
env = { GITHUB_TOKEN = { env = "WORK_GH_TOKEN" } }
```

| Key | Meaning |
|-----|---------|
| `credential` | Name in the store (`creds set-header` / `set-env`). Defaults to the header or env var name. Looked up for the current profile. |
| `env` | Fallback variable, or a list tried in order. An unset or empty variable is skipped. |
| `format` | Optional template with a `{}` placeholder, applied to the raw value (e.g. `"Bearer {}"`). Store the *raw* token (not `creds set-bearer`) when you use this, or you will get `Bearer Bearer …`. |
| `default` | Last-resort literal (expanded like other config strings) if the store and env are empty. |
| `required` | `true` (default): exit 2 naming the store key and env vars (never the value). `false`: omit the header/env. |

Plain string headers and env vars keep working, including `${VAR}` and `$(command)`.

## Background jobs

Long tool calls don't have to block your shell (or your agent). Add `--background` / `--bg` to any command
that talks to a server (`call`, `read`, `prompt`, `tools`, `describe`, `resources`, `prompts`, `info`):

```sh
$ id=$(mcp2cli -s everything --bg call trigger-long-running-operation --arg duration=30)
started background job 3fa9c21b07 (pid 41822); follow it with `mcp2cli jobs status 3fa9c21b07` …
$ mcp2cli jobs list
ID          STATUS       AGE  SERVER                   COMMAND
3fa9c21b07  running       4s  everything               call trigger-long-running-operation
$ mcp2cli jobs result 3fa --wait          # any unique id prefix works
Long running operation completed. Duration: 30 seconds, Steps: 5.
$ mcp2cli jobs result 3fa -o json --jq '.content[0].text'   # re-render later in any format
```

* `--bg` spawns a detached copy of mcp2cli (own process group on Unix, `DETACHED_PROCESS` on Windows) that runs the
  same command and survives the terminal closing. It prints the job id (or, with `-o json`, the job object).
* The worker always runs **non-interactive**: it never opens a browser or prompts. If OAuth login is needed the job
  fails with the `mcp2cli auth login …` hint. Sign in first, then start the job. Elicitation requests are declined
  unless answered with `--elicit-json` (inline or a file).
* Background tool calls have no request timeout unless you pass `--timeout`.
* **Concurrency limit:** `[jobs] max_concurrent = 4` in `servers.toml` (or `$MCP2CLI_MAX_JOBS`) caps how many
  background jobs run at once; extra jobs wait with status `queued` and start when a slot frees (slots are OS file
  locks under the state directory, so they are shared by every mcp2cli process and released if a worker crashes).
  Unset or 0 means no limit. A queued job can be canceled.
* State is kept in `$MCP2CLI_STATE_DIR`, else `$XDG_STATE_HOME/mcp2cli`, else `~/.local/state/mcp2cli`
  (`%LOCALAPPDATA%\mcp2cli\state` on Windows), one directory per job under `jobs/<id>/`:
  `meta.json` (id, argv, server, profile, pid, timestamps), `state.json` (status `queued|running|succeeded|failed|canceled|lost`,
  exit code, error, MCP task), `output.log` (worker stdout+stderr) and `result.json` (the raw JSON result, so
  `jobs result` can render it as text, JSON or TOON and apply `--jq`). Files are created `0600` in a `0700` directory.
* **Secrets:** `--header`/`-H` and `--env`/`-e` values are redacted in the stored argv (`Authorization: <redacted>`),
  and expanded config headers / OAuth tokens are never written to job files. Tool *results* are stored as returned.
* `jobs cancel` asks the worker to stop: it sends `tasks/cancel` for a task-backed call, or
  `notifications/cancelled` for a plain in-flight request, then exits with status `canceled` (exit code 130). If the
  worker does not stop within `--grace` seconds (default 5) its process group / tree is killed.
* A job whose worker died without recording a result (crash, `kill -9`, reboot) is detected via its pid and marked `lost`.
* `jobs prune` removes finished jobs older than 7 days (`--older-than 12h`, or `--all-finished`); running jobs are never pruned.

### MCP tasks

mcp2cli implements the requestor side of the MCP 2025-11-25 [tasks](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/tasks)
utility for `tools/call`. When the server declares `capabilities.tasks.requests.tools.call` and the tool's
`execution.taskSupport` is `optional` or `required`:

* background calls are sent as task-augmented requests (`params.task.ttl`, default 24h, `--task-ttl SECS`), then
  `tasks/get` is polled (honouring `pollInterval`) and `tasks/result` fetched; the remote task id and last status are
  stored in the job (`jobs status`), `jobs status <id> --remote` asks an HTTP server with `tasks/get`, and
  `jobs cancel` sends `tasks/cancel`;
* in the foreground, `call TOOL --task` does the same and waits (status changes go to stderr); tools with
  `taskSupport: "required"` always use a task, `--no-task` opts out for `optional` ones;
* if the server or tool does not support tasks, mcp2cli falls back to a normal call (with a note when `--task` was given).

## Elicitation, sampling and roots

Servers can ask the client for things mid-request. mcp2cli advertises `elicitation` (form and URL) on every
connection, since it can always answer: by prompting, from `--elicit-json`, or by declining. `sampling` and
`roots` are advertised only when configured.

### Elicitation

`elicitation/create` (form and URL mode, MCP 2025-11-25):

* **Interactive** (a terminal is attached, or `MCP2CLI_INTERACTIVE=1`): the message is shown and you answer
  `[Y]es / [d]ecline / [c]ancel`, then one prompt per field of the requested schema (string, number, integer,
  boolean, enum with numbered choices; required fields first, defaults in `[brackets]`, values validated and
  coerced). Sensitive fields (`format: password`, `writeOnly`, or names like `password`/`secret`/`token`/`api_key`)
  are read without echo and shown as `****` in the summary before you confirm. URL mode prints (and offers to open)
  the URL; the server's `notifications/elicitation/complete` is reported. A `-32042` "URL elicitation required" error
  is shown as the URL(s) to open before running the command again.
* **Non-interactive** (agents, CI, `--non-interactive`, background jobs): the request is **declined**, with a note on
  stderr: `declined because mcp2cli is not interactive (answer in scripts with --elicit-json)`.
* **Scripted**: `--elicit-json` gives answers up front, as inline JSON, a file, or `-` for stdin (not in background
  jobs). An object answers every request; an array is consumed one request at a time. Values are coerced to the
  schema (`"36"` → `36`, enum matched case-insensitively); a missing required field declines with a message.
  `{"action": "decline"}` / `{"action": "cancel"}` answer explicitly; `{"action": "accept"}` accepts a URL request.

```sh
mcp2cli -s api --elicit-json '{"name": "Ada", "color": "blue"}' call ask
mcp2cli -s api --elicit-json answers.json call deploy          # [{"confirm": true}, {"region": "eu"}]
```

Inline `--elicit-json` values are redacted from stored job metadata, but like any argument they are visible to
other local processes while mcp2cli runs: put secret answers in a `0600` file, or pipe them with `--elicit-json -`.

### Sampling

mcp2cli has no built-in LLM. `sampling/createMessage` is answered by an external command of your choice, which
gets the request `params` as JSON on stdin and prints either a result object
(`{"role":"assistant","content":{"type":"text","text":"…"},"model":"…"}`) or plain text (wrapped as an assistant
text message, model `external`). `$MCP2CLI_SAMPLING_SERVER` names the requesting server; the command may run for
up to 300 seconds.

```toml
sampling = { command = "llm -m gpt-4o-mini" }                # top level, or per server
[servers.api]
http = "https://mcp.example.com/mcp"
sampling = { command = "./my-sampler.sh", confirm = true }
```

`--sampling-cmd "<command>"` overrides the config. When interactive, mcp2cli shows a summary and asks before each
run (`confirm = false` never asks; `confirm = true` always asks and rejects the request when not interactive).
Without a command, sampling is not advertised and requests are rejected with a clear error.

### Roots

`--root DIR` (repeatable) or `roots = ["~/src/project"]` (top level or per server) answers `roots/list` with
`file://` URIs of those directories. Without roots the capability is not advertised.

## Saving binary results

`--save-dir DIR` (or `--save` for the current directory) on `call`, `read`, `prompt` and `jobs result` writes
images, audio and blob resources to files. The output shows the path instead of the base64 data (`savedTo` and
`size` replace `data`/`blob` in JSON output), and each saved path is printed on stderr.

```sh
$ mcp2cli -s everything call get-tiny-image --save-dir out/
saved out/get-tiny-image-image.png
This is a tiny image:
[image saved to out/get-tiny-image-image.png (image/png, 2938 bytes)]
$ mcp2cli -s files read file:///report.pdf --save
```

* Names come from the resource URI (last path segment) or `<tool>-<kind>`, with the extension from the MIME type.
  They are sanitised: no path separators, `..`, leading dots or control characters, at most 80 characters, so a
  server cannot write outside DIR.
* Existing files are never overwritten: `-2`, `-3`, … are appended. `--force` reuses (overwrites) the name.

## List cache

Tool, resource and prompt lists can be cached so `tools`, `describe`, `resources`, `prompts` and argument coercion
in `call` do not re-list every time (a fresh cached `tools`/`describe` does not even start the server).

```toml
cache_ttl = "10m"          # top level: seconds or "30s" / "10m" / "2h"; 0 (the default) disables caching
[servers.slow]
cache_ttl = "1h"           # per server
```

* Entries are keyed by server name, profile and URL (or stdio command line), in `$MCP2CLI_CACHE_DIR`, else
  `$XDG_CACHE_HOME/mcp2cli`, else `~/.cache/mcp2cli` (`%LOCALAPPDATA%\mcp2cli\cache` on Windows), one `0600` file
  per server under `lists/`. Only list results are stored, never headers, tokens or environment values.
  Lists fetched with `--sampling-cmd` / `--root` (or their config) are cached separately, because servers may list
  extra tools for clients that support sampling or roots.
* `--refresh` fetches again and updates the cache; `--no-cache` neither reads nor writes it.
* A `notifications/{tools,resources,prompts}/list_changed` from the server drops that list.
* `call` re-lists when the tool is not in the cached list.
* `mcp2cli cache status [-s NAME] [-o json]` shows age and freshness; `mcp2cli cache clear [-s NAME [--profile P]]` deletes.

## Watching resources

```sh
mcp2cli -s app watch app://status                        # Ctrl-C to stop
mcp2cli -s app watch app://status --count 3 -o json --jq '.contents[0].text'
mcp2cli -s app --timeout 60 watch file:///log.txt --interval 5   # poll every 5s
```

`watch` sends `resources/subscribe`, prints the current contents, then re-reads and prints the resource on every
`notifications/resources/updated` (text mode: a `--- <UTC time> <uri> (update N) ---` header; JSON/TOON/`--jq`:
one `{time, uri, update, contents}` object per event). `--once` / `--count N` stop after N updates (the initial
read is update 0), `--no-initial` skips it, `--timeout SECS` limits the whole watch (exit 124 if it ends before
`--count`). On Ctrl-C (or when done) it sends `resources/unsubscribe` and exits 0. Over HTTP the notifications come
on the GET event stream (or within POST responses when the server refuses it). If the server does not support
subscriptions, `watch` fails with a hint, or polls with `--interval SECS` and prints only when the contents change.
Not available with `--bg`.

## Doctor

```sh
$ mcp2cli doctor -s api
mcp2cli
  PASS  version          mcp2cli 0.5.2 (latest: 0.5.2)
  PASS  config           /home/me/.config/mcp2cli/servers.toml (3 server(s))
  PASS  credentials file /home/me/.config/mcp2cli/credentials.toml
  PASS  cache            /home/me/.cache/mcp2cli (1 server list file(s))
  PASS  tls              bundled Mozilla roots; OS trust store (148 cert(s)); no extra CA

server api
  PASS  tls              bundled Mozilla roots; OS trust store (148 cert(s)); no extra CA
  PASS  config           http: https://mcp.example.com/mcp
  PASS  credentials      Authorization <- store 'token'
  PASS  auth             access token expired; a refresh token is stored and will be used
  PASS  connect          initialize ok in 212 ms: example 1.4.2
  PASS  protocol         2025-11-25
  PASS  capabilities     tools, resources, prompts
  PASS  tools            14 tool(s)
  PASS  cache            off (set cache_ttl to enable)
```

`doctor` checks the config, the credentials file (permissions), the cache directory, TLS trust (bundled Mozilla roots, the OS store, and any extra CA), and per server: where each
sourced credential comes from (the source only, never the value), the OAuth state (expiry, refresh token), spawn or
reachability, `initialize` and the negotiated protocol, capabilities, tool count and cache state. It never starts a
login or prompts. Failures and warnings come with a `hint:`. `-s NAME`, `--stdio`/`--http`, or `--all` (default:
every configured server); `-o json` gives `{ok, checks, summary}`; exit code 1 when anything failed. The version
check asks GitHub for the latest release with a short timeout and is skipped offline, with `--no-update-check` or
`MCP2CLI_NO_UPDATE_CHECK=1`.

## Config file

Define named servers in `~/.config/mcp2cli/servers.toml` (or pass `--config`):

```toml
[servers.everything]
stdio = "npx -y @modelcontextprotocol/server-everything"
env = { SOME_VAR = "value" }

[servers.files]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/docs"]

[servers.remote]
http = "https://example.com/mcp"
headers = { Authorization = "Bearer $(gcloud auth print-access-token)" }

# Store first, then an environment variable (see [Store then env](#store-then-env)):
[servers.api]
http = "https://mcp.example.com/mcp"
headers = { Authorization = { credential = "token", env = "API_TOKEN", format = "Bearer {}" } }
```

* Each server needs exactly one of `stdio` (a command line), `command` (+ `args`), or `http`.
* `${VAR}` references in commands, args, env values, URLs and headers are expanded from your environment
  (an unset variable is an error, so secrets stay out of the file).
* `$(command)` in those same fields is run with `sh -c` when you connect (not when you run `mcp2cli servers`).
  Trailing newlines are stripped from the output, the same way a shell would. The command may run for up to 30
  seconds; if it fails or times out, mcp2cli exits with code 2 and prints the command's stderr.
  Write `\$(` for a literal `$(`.
* `--header` / `--env` on the command line are not substituted this way (your shell already did that) and are
  added on top of the config. A table value (`{ credential = "…", env = "…" }`) is resolved from the
  [credentials store then the environment](#store-then-env) instead of being expanded as a string.
* Optional `output = "text"|"json"|"toon"` at the top of the file (or on a single server) sets the default
  format when `-o` / `--json` are not given.

```sh
mcp2cli servers
mcp2cli -s remote tools
mcp2cli -s everything call echo --arg message=hi
```

## Internal CAs and TLS

Every HTTPS client (Streamable HTTP, OAuth discovery, registration, token, device and revocation requests,
background jobs, `watch`, and `doctor`) trusts both the bundled Mozilla root certificates and the operating
system trust store:

* Linux: the system CA bundle, or `SSL_CERT_FILE` / `SSL_CERT_DIR` when either is set (those variables replace
  the system store, not the bundled Mozilla roots).
* macOS: the keychain (and `SSL_CERT_FILE` / `SSL_CERT_DIR` when set).
* Windows: the system certificate store (and `SSL_CERT_FILE` / `SSL_CERT_DIR` when set).

If the OS store cannot be loaded, mcp2cli warns and continues with the bundled Mozilla roots.

For a certificate signed by an internal CA that is not in either store, add a PEM bundle:

```sh
mcp2cli --ca-cert /etc/corp/ca.pem --http https://mcp.internal.example/mcp tools
export MCP2CLI_CA_CERT=/etc/corp/ca.pem
```

```toml
# Default for every server
ca_cert = "/etc/corp/ca.pem"

[servers.internal]
http = "https://mcp.internal.example/mcp"
ca_cert = "corp-ca.pem"   # relative paths: current directory, then the config file's directory
```

Precedence: `--ca-cert`, then `$MCP2CLI_CA_CERT`, then the server's `ca_cert`, then the top-level `ca_cert`.
A missing or invalid bundle is an error that names the path and where it was configured.
`doctor` reports the TLS trust sources (bundled roots, OS store, `SSL_CERT_FILE` / `SSL_CERT_DIR`, extra CA).

## OAuth

`mcp2cli` implements the [MCP authorization spec](https://modelcontextprotocol.io/specification/2025-06-18/basic/authorization)
for HTTP servers, so remote servers such as Linear or Notion work without hand-made tokens. It always identifies as
itself (`client_name` = `mcp2cli`) and never borrows another application's client id.

```sh
mcp2cli auth login --http https://mcp.example.com/mcp   # opens your browser
mcp2cli --http https://mcp.example.com/mcp tools        # uses the stored token, refreshes it when needed
mcp2cli auth login -s remote --profile work             # second account on the same server
mcp2cli -s remote --profile work tools
mcp2cli auth status                                     # who am I signed in to? (no secrets shown)
mcp2cli auth logout --http https://mcp.example.com/mcp
mcp2cli auth logout --profile work                      # just that profile, on every server
mcp2cli auth login -s remote --device                   # headless machine: enter a code on another device
```

### Interactive and non-interactive login

On-demand login is **interactive by default** when stdin and stderr are a terminal: if a command gets HTTP 401,
mcp2cli starts the login itself and then retries. You usually do not need to run `auth login` first.

In **non-interactive** mode mcp2cli never opens a browser or prompts. It exits with code 2 and prints the exact
`auth login` command to run (including `--profile` when one is in use). A mode is non-interactive when any of these apply:

* `--non-interactive` or its alias `--no-login`
* `$MCP2CLI_INTERACTIVE=0` (use `=1` to force interactive, for example in a script that can open a browser)
* `interactive = false` in `servers.toml` (or on a single server)
* no terminal is attached (typical for agent / CI invocations)

`mcp2cli auth login` is always an explicit sign-in: it still opens a browser (or prints a device code) even when
the config says `interactive = false`.

How it works:

1. **Discovery.** The `WWW-Authenticate: Bearer resource_metadata="…"` header of the 401 points at the server's
   Protected Resource Metadata ([RFC 9728](https://www.rfc-editor.org/rfc/rfc9728)); without it we try
   `/.well-known/oauth-protected-resource[/path]`. That names the authorization server, whose metadata is read from
   `/.well-known/oauth-authorization-server` ([RFC 8414](https://www.rfc-editor.org/rfc/rfc8414)) or OpenID Connect
   discovery. Servers with no metadata at all get the legacy defaults (`/authorize`, `/token`, `/register`).
2. **Client registration.** If you did not configure a `client_id`, mcp2cli registers itself with Dynamic Client
   Registration ([RFC 7591](https://www.rfc-editor.org/rfc/rfc7591)) as a public client named `mcp2cli`, with a
   `http://127.0.0.1:<port>/callback` redirect URI. The registration is cached and reused on later logins.
3. **Authorization Code + PKCE (S256)** with a loopback redirect on `127.0.0.1` (random port). The browser is opened
   with `xdg-open` / `open` / `start`, or the command in `$MCP2CLI_BROWSER` / `$BROWSER`; the URL is always printed so
   you can open it yourself. mcp2cli refuses authorization servers that do not advertise S256.
4. **Device Authorization Grant** ([RFC 8628](https://www.rfc-editor.org/rfc/rfc8628)) with `auth login --device`:
   prints a URL and a code, then polls. Needs a server that advertises `device_authorization_endpoint`.
5. Every authorization and token request carries the `resource` parameter ([RFC 8707](https://www.rfc-editor.org/rfc/rfc8707))
   set to the MCP server URL. Scopes: `oauth.scopes` from the config, else the `scope` of the 401 challenge, else the
   resource metadata's `scopes_supported`, else none. `auth login --scope S` (repeatable) adds scopes to these and
   to the ones already granted.
   When the resource metadata lists several `authorization_servers`, the first one whose metadata can be fetched is
   used (with a note when it is not the first); `oauth.auth_server` pins one.
6. **Refresh.** Expired access tokens are renewed with the refresh token (rotated refresh tokens are saved). If the
   server rejects a token, or the refresh token is dead, mcp2cli logs in again (interactive) or tells you to.
7. **Step-up.** An HTTP 403 with `WWW-Authenticate: Bearer error="insufficient_scope", scope="…"` starts a new
   sign-in for the union of the granted and the required scopes, then retries once (interactive). Non-interactive,
   mcp2cli exits 2 with the exact `mcp2cli auth login … --scope "…"` command to run.
8. **Revocation.** `auth logout` revokes the refresh and access tokens at the authorization server's
   `revocation_endpoint` ([RFC 7009](https://www.rfc-editor.org/rfc/rfc7009)) when it has one, then deletes them
   locally. If revocation fails the tokens are still forgotten locally (with a warning).

An explicit `Authorization` header (`--header`, or `headers` in the config) always wins: OAuth is then not used at all.
OAuth endpoints must be HTTPS (plain HTTP is only accepted for localhost, for development).

### OAuth per-server config

Everything is optional; the defaults need no configuration at all.

```toml
[servers.remote]
http = "https://example.com/mcp"
# Only for servers without Dynamic Client Registration, or to use a client you registered yourself:
oauth = { client_id = "abc123", client_secret = "${EXAMPLE_CLIENT_SECRET}", scopes = ["read", "write"], auth_server = "https://auth.example.com" }
```

| Key | Meaning |
|-----|---------|
| `client_id` | Pre-registered client id (skips Dynamic Client Registration) |
| `client_secret` | Secret for a confidential client; supports `${VAR}` and `$(command)`, expanded only when needed and never copied into the credentials file |
| `scopes` | Scopes to request (overrides what the server suggests) |
| `auth_server` | Authorization server issuer URL (overrides the resource metadata) |
| `redirect_port` | Fixed loopback port for the redirect URI (default: random). Use it when your pre-registered client needs an exact redirect URI such as `http://127.0.0.1:8123/callback` |

A top-level `credentials = "/path/to/credentials.toml"` in `servers.toml` moves the credentials file.
A top-level `interactive = false` turns off on-demand login for every server (see [above](#interactive-and-non-interactive-login)).

### Multiple accounts (profiles)

The same server URL can hold several OAuth sessions, one per **profile** (an account prefix). Tokens and registered
clients for the `default` profile are stored under the bare URL, so existing `credentials.toml` files keep working;
other profiles use the key `profile::URL`.

The profile is chosen in this order: `--profile` / `--account`, then `$MCP2CLI_PROFILE`, then a per-server
`profile = "..."` default in the config, then `default`.

```toml
[servers.remote]
http = "https://example.com/mcp"
profile = "work"                              # default for this server when --profile is omitted

[servers.remote.profiles.work]
oauth = { client_id = "work-app", client_secret = "${WORK_SECRET}" }

[servers.remote.profiles.home]
oauth = { scopes = ["read"] }
headers = { X-Account = "home" }
```

`[servers.name.profiles.<profile>]` may override `oauth` (field by field) and `headers`. You can also use
`--profile` / `$MCP2CLI_PROFILE` with no config entry at all: mcp2cli just stores a separate credential slot.

### Where tokens are stored

Tokens, registered clients and [stored headers/env](#stored-credentials-headers-and-env) live in `~/.config/mcp2cli/credentials.toml` (next to `servers.toml`; the `credentials`
config key or `$MCP2CLI_CREDENTIALS` override the path, the environment variable winning). The file is keyed by server
URL (or `profile::URL` for a named profile), written atomically with mode `0600`, and kept separate from `servers.toml` so you can share the latter.
Stored headers/env are kept under `[static."<server>"."<profile>"]` in the same file. `mcp2cli auth status` never prints tokens. `auth logout` revokes the tokens (when the server supports RFC 7009) and deletes the entry (tokens and registered client) locally.

Environment variables: `MCP2CLI_CREDENTIALS` (credentials path), `MCP2CLI_PROFILE` (default profile), `MCP2CLI_BROWSER` / `BROWSER` (browser command; the
URL is appended), `MCP2CLI_INTERACTIVE=1|0` (force or forbid on-demand login and prompts; overrides config `interactive`),
`MCP2CLI_CACHE_DIR` (list cache), `MCP2CLI_STATE_DIR` (background jobs), `MCP2CLI_MAX_JOBS` (job concurrency),
`MCP2CLI_NO_UPDATE_CHECK=1` (doctor).

## Protocol notes

* JSON-RPC 2.0, MCP protocol version `2025-11-25` (the server may negotiate an older one).
* Tasks (`tasks/get`, `tasks/result`, `tasks/cancel`) for `tools/call`; cancellation via `notifications/cancelled`.
* stdio: newline-delimited JSON. Server-to-client requests are answered while waiting for a response: `ping`,
  `elicitation/create`, `sampling/createMessage` and `roots/list` (see [above](#elicitation-sampling-and-roots));
  anything else gets "method not found". Time spent answering does not count against `--timeout`.
* Notifications handled: `notifications/{tools,resources,prompts}/list_changed` (cache invalidation),
  `notifications/resources/updated` (`watch`), `notifications/elicitation/complete`.
* Streamable HTTP: `POST` with `Accept: application/json, text/event-stream`; both JSON and SSE responses are handled,
  `Mcp-Session-Id` and `MCP-Protocol-Version` headers are sent after initialization, and the session is closed with `DELETE`.
  Server requests inside an SSE response are answered with a separate `POST`; `watch` opens the `GET` event stream.
* Paginated `*/list` calls follow `nextCursor` automatically.

## Limitations

* OAuth: no `private_key_jwt` / mTLS client authentication; the loopback redirect and the device grant need a server
  that allows them (some require a pre-registered `client_id`, see [OAuth](#oauth)). Step-up is retried once per
  command and only for OAuth tokens mcp2cli manages (not for an explicit `Authorization` header).
* Each invocation starts a fresh session (spawns the stdio server / initializes HTTP again).
* The legacy HTTP+SSE transport (pre-2025-03) is not supported.
* Progress and log notifications are not displayed. Sampling needs an external command (no built-in LLM; tool use in
  sampling requests is passed through to that command as is). Roots are static (no `roots/list_changed`). Elicitation
  prompts read one line per field (no multi-line values, no nested objects).
* `watch` follows one URI per command; polling compares the full contents each time.
* List cache: keyed by server, profile and URL, not by credentials, so two accounts on one profile share it; resource
  templates are cached with resources.
* Stored credentials: write-only by design (to change one, set it again with `--force`); no OS keychain integration (the
  file is plain text with mode `0600`); keyed by server name or exact URL (a trailing slash makes a different key); the
  hidden prompt reads one line (use `--stdin` for anything else); orphaned entries of servers removed from the config
  are still listed by `creds list` and removable with `creds rm -s NAME`. Sourced config entries (`store` then `env`)
  have no server-level shortcut (declare each header/env); `format` is a single `{}` replacement, not a general template
  language; a background job sees only the environment it inherited when it was started.
* Background jobs: liveness is checked by pid, so a reused pid can briefly make a dead job look alive; queued jobs
  start in no particular order (whichever worker grabs a free slot first); a stdio server lives inside its job, so
  `jobs status --remote` only works for HTTP servers, and reconnecting uses config headers / stored OAuth tokens
  (CLI `--header` values are not stored). Tasks: `input_required` is handled by calling `tasks/result` (server
  requests arriving there are answered like any other); no `tasks/list` command.

## Development

```sh
cargo build --release
cargo clippy --all-targets -- -D warnings
cargo build --examples && cargo test   # unit + e2e tests (mock stdio / HTTP / OAuth servers, jobs, tasks, elicitation, watch, …)
./scripts/smoke.sh         # needs node/npx: runs against @modelcontextprotocol/server-everything
shellcheck -s sh install.sh
./scripts/test-install.sh  # installs into a throwaway HOME for each harness
```

A recorded smoke-test run is in [`docs/smoke-test.txt`](docs/smoke-test.txt).

## License

MIT
