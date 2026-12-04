# mcp2cli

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
VER=0.1.0
curl -fsSL "https://github.com/galachad/mcp2cli/releases/download/v${VER}/mcp2cli-${VER}-x86_64-unknown-linux-musl.tar.gz" \
  | tar -xz
sudo install -m 755 "mcp2cli-${VER}-x86_64-unknown-linux-musl/mcp2cli" /usr/local/bin/
mcp2cli --version
```

For ARM64 Linux, replace `x86_64` with `aarch64` in the filename. The `*-unknown-linux-gnu` archives are dynamically linked against glibc if you prefer those.

**macOS (universal, Intel + Apple Silicon):**

```sh
VER=0.1.0
curl -fsSL "https://github.com/galachad/mcp2cli/releases/download/v${VER}/mcp2cli-${VER}-universal-apple-darwin.tar.gz" \
  | tar -xz
sudo install -m 755 "mcp2cli-${VER}-universal-apple-darwin/mcp2cli" /usr/local/bin/
```

Per-architecture macOS builds (`x86_64-apple-darwin`, `aarch64-apple-darwin`) are also attached.

**Windows (x86_64, PowerShell):**

```powershell
$ver = "0.1.0"
$zip = "mcp2cli-$ver-x86_64-pc-windows-msvc.zip"
Invoke-WebRequest -Uri "https://github.com/galachad/mcp2cli/releases/download/v$ver/$zip" -OutFile $zip
Expand-Archive $zip -DestinationPath .
# Then copy mcp2cli-$ver-x86_64-pc-windows-msvc\mcp2cli.exe onto your PATH
```

ARM64 Windows uses `aarch64-pc-windows-msvc` in the filename.

`install.sh --with-binary` downloads the matching prebuilt asset (Linux musl, macOS universal, or Windows) into `~/.local/bin`, and falls back to `cargo install` if no asset matches. Pin a version with `MCP2CLI_VERSION` and the install directory with `MCP2CLI_BIN_DIR`.

### Build from source

Requires Rust 1.85 or newer.

```sh
cargo install --git https://github.com/galachad/mcp2cli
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
| `--timeout <secs>` | Per-request timeout (default 60) |

### Subcommands

| Command | What it does |
|---------|--------------|
| `tools` | List tools as `name(arg: type, optional?: type)` plus a description |
| `describe <tool>` | Full description and argument list of one tool |
| `call <tool> [--arg k=v]... [--json-args '{...}']` | Call a tool and print its content |
| `resources` | List resources and resource templates |
| `read <uri>` | Read a resource |
| `prompts` | List prompts |
| `prompt <name> [--arg k=v]...` | Render a prompt |
| `info` | Server name, version, negotiated protocol version and capabilities |
| `servers` | List servers from the config file (doesn't connect) |
| `auth login [--device] [--profile NAME]` | Sign in to an OAuth-protected HTTP server (see [OAuth](#oauth)) |
| `auth status [--profile NAME]` | Show stored sign-in state, including profiles (never prints tokens) |
| `auth logout [--profile NAME] [--all]` | Forget stored tokens and the registered client |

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

* Text content is printed as is. Images/audio are summarised (use `--json` or `-o toon` to get the structured data);
  embedded resources print their text.
* If a tool has only `structuredContent`, that is printed as JSON in text mode.
* Exit code `0` on success, `1` if the tool reported `isError`, `2` for CLI, connection, protocol or jq-filter errors.
* The stdio server's own stderr is passed through to your terminal.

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
```

* Each server needs exactly one of `stdio` (a command line), `command` (+ `args`), or `http`.
* `${VAR}` references in commands, args, env values, URLs and headers are expanded from your environment
  (an unset variable is an error, so secrets stay out of the file).
* `$(command)` in those same fields is run with `sh -c` when you connect (not when you run `mcp2cli servers`).
  Trailing newlines are stripped from the output, the same way a shell would. The command may run for up to 30
  seconds; if it fails or times out, mcp2cli exits with code 2 and prints the command's stderr.
  Write `\$(` for a literal `$(`.
* `--header` / `--env` on the command line are not substituted this way (your shell already did that) and are
  added on top of the config.
* Optional `output = "text"|"json"|"toon"` at the top of the file (or on a single server) sets the default
  format when `-o` / `--json` are not given.

```sh
mcp2cli servers
mcp2cli -s remote tools
mcp2cli -s everything call echo --arg message=hi
```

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
   resource metadata's `scopes_supported`, else none.
6. **Refresh.** Expired access tokens are renewed with the refresh token (rotated refresh tokens are saved). If the
   server rejects a token, or the refresh token is dead, mcp2cli logs in again (interactive) or tells you to.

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

Tokens and registered clients live in `~/.config/mcp2cli/credentials.toml` (next to `servers.toml`; the `credentials`
config key or `$MCP2CLI_CREDENTIALS` override the path, the environment variable winning). The file is keyed by server
URL (or `profile::URL` for a named profile), written atomically with mode `0600`, and kept separate from `servers.toml` so you can share the latter.
`mcp2cli auth status` never prints tokens. `auth logout` deletes the entry (tokens and registered client) locally.

Environment variables: `MCP2CLI_CREDENTIALS` (credentials path), `MCP2CLI_PROFILE` (default profile), `MCP2CLI_BROWSER` / `BROWSER` (browser command; the
URL is appended), `MCP2CLI_INTERACTIVE=1|0` (force or forbid on-demand login; overrides config `interactive`).

## Protocol notes

* JSON-RPC 2.0, MCP protocol version `2025-06-18` (the server may negotiate a different one).
* stdio: newline-delimited JSON. Server-to-client `ping` is answered; other server requests
  (sampling, roots, elicitation) get a "method not found" error.
* Streamable HTTP: `POST` with `Accept: application/json, text/event-stream`; both JSON and SSE responses are handled,
  `Mcp-Session-Id` and `MCP-Protocol-Version` headers are sent after initialization, and the session is closed with `DELETE`.
* Paginated `*/list` calls follow `nextCursor` automatically.

## Limitations

* OAuth: no token revocation on `auth logout` (tokens are only forgotten locally); no `private_key_jwt` /
  mTLS client authentication; only the first listed authorization server is used; the loopback redirect and
  the device grant need a server that allows them (some require a pre-registered `client_id`, see [OAuth](#oauth)).
  Step-up authorization (`insufficient_scope`, HTTP 403) is not automated: run `auth login` again with `scopes` set.
* Each invocation starts a fresh session (spawns the stdio server / initializes HTTP again).
* The legacy HTTP+SSE transport (pre-2025-03) is not supported.
* Server-initiated features (sampling, roots, elicitation, subscriptions, progress/log notifications) are not handled.
* Image/audio/binary results are not written to files; use `--json` and decode the base64 yourself.

## Development

```sh
cargo build --release
cargo clippy --all-targets -- -D warnings
cargo test                 # unit tests + end-to-end tests against mock stdio / HTTP / OAuth (auth + MCP) servers
./scripts/smoke.sh         # needs node/npx: runs against @modelcontextprotocol/server-everything
shellcheck -s sh install.sh
./scripts/test-install.sh  # installs into a throwaway HOME for each harness
```

A recorded smoke-test run is in [`docs/smoke-test.txt`](docs/smoke-test.txt).

## License

MIT
