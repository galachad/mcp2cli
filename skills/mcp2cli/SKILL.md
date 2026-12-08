---
name: mcp2cli
description: Use MCP (Model Context Protocol) servers from the command line with mcp2cli. Discover tools, call them with typed --arg/--json-args, filter with --jq, render token-efficient TOON output, store write-only API keys/tokens per server and profile, run long tool calls as background jobs (--bg, mcp2cli jobs) or MCP tasks, answer server elicitation non-interactively (--elicit-json), save images/blobs to files (--save-dir), watch resources, and diagnose setups (mcp2cli doctor). Use when connecting to an MCP server, writing ~/.config/mcp2cli/servers.toml, or invoking MCP tools from the shell.
license: MIT
compatibility: Requires the mcp2cli CLI (cargo install mcp2cli-rs --locked; the binary is still named mcp2cli).
---

# mcp2cli

Turn any MCP server into a CLI. Prefer `mcp2cli` over ad-hoc JSON-RPC. The binary must be on `PATH` (`mcp2cli --version`). If it is missing, tell the user to run `cargo install mcp2cli-rs --locked` (the binary is named `mcp2cli`) or re-run the installer with `--with-binary`.

## Connect

Pick **exactly one** server source:

| Flag | Meaning |
|------|---------|
| `--stdio "<command>"` | Spawn a stdio MCP server |
| `--http <url>` | Streamable HTTP (`-H/--header 'Name: value'` for auth) |
| `-s/--server <name>` | Named server from the config file |

```sh
mcp2cli --stdio "npx -y @modelcontextprotocol/server-everything" tools
mcp2cli --http https://example.com/mcp --header "Authorization: Bearer $TOKEN" tools
mcp2cli -s everything call echo --arg message=hi
```

Other global flags: `--env KEY=VALUE` (stdio), `--timeout SECS` (default 60; no limit for background tool calls), `--background`/`--bg` (see [Background jobs](#background-jobs-long-calls)), `--config FILE` or `$MCP2CLI_CONFIG`, `--profile/--account NAME` or `$MCP2CLI_PROFILE` (OAuth account), `--non-interactive` (alias `--no-login`), `--elicit-json` / `--sampling-cmd` / `--root DIR` (server requests, see below), `--refresh` / `--no-cache` (list cache).

## OAuth (HTTP servers)

For servers that answer HTTP 401 with an OAuth challenge, mcp2cli handles the whole MCP authorization flow itself (discovery, dynamic client registration as client `mcp2cli`, PKCE, `resource` parameter, refresh). **No token or client id is needed.**

```sh
mcp2cli auth login --http https://mcp.example.com/mcp   # or: auth login -s NAME   (opens a browser)
mcp2cli auth login -s NAME --profile work                # second account on the same server
mcp2cli auth login -s NAME --device                      # headless: prints a URL + code, then polls
mcp2cli auth status                                      # all servers and profiles; never prints tokens
mcp2cli auth logout -s NAME [--profile work]             # or: auth logout --all
```

- Tokens and registered clients are stored in `~/.config/mcp2cli/credentials.toml` (0600; override with `$MCP2CLI_CREDENTIALS` or `credentials = "…"` in the config), keyed by URL (`default` profile) or `profile::URL`. Normal commands use them automatically and refresh them when expired.
- **Profiles / multi-account:** `--profile` / `--account` / `$MCP2CLI_PROFILE` select which stored tokens to use. A server may set `profile = "work"` as its default, and `[servers.NAME.profiles.work]` may override `oauth` and `headers`.
- **Interactive vs non-interactive:** on-demand login is interactive by default when a terminal is attached. In non-interactive mode mcp2cli never opens a browser or prompts; it exits 2 and prints the exact `mcp2cli auth login …` command (including `--profile`). Non-interactive applies when any of these is set: `--non-interactive` / `--no-login`, `$MCP2CLI_INTERACTIVE=0`, `interactive = false` in the config, or no terminal (typical for agents). `$MCP2CLI_INTERACTIVE=1` forces interactive. `auth login` itself always runs the sign-in flow.
- **Agent use:** assume non-interactive. On a 401, ask the user to run the printed `mcp2cli auth login …` command (on a headless box add `--device` and relay the printed URL and code), then retry.
- An explicit `Authorization` header (`--header` or in config) overrides OAuth entirely.
- Optional per-server overrides in `servers.toml`: `oauth = { client_id = "…", client_secret = "${VAR}", scopes = ["read"], auth_server = "https://auth.example.com", redirect_port = 8123 }`. Use `client_id` only when the server has no dynamic registration.

## Stored credentials (set, never read)

For servers that need a static API key / token (not OAuth), store it once per server and profile; mcp2cli then sends it automatically on every command, background job and spawned stdio server:

```sh
mcp2cli creds set-header X-Api-Key -s NAME [--profile work]   # hidden prompt (humans, needs a terminal)
printf '%s' "$TOKEN" | mcp2cli creds set-bearer -s NAME --stdin # Authorization: Bearer … (agents/scripts)
mcp2cli creds set-header X-Api-Key -s NAME --from-env MY_KEY_VAR
mcp2cli creds set-env GITHUB_TOKEN -s NAME --from-env GITHUB_TOKEN   # stdio servers
mcp2cli creds list                                            # names, profile, fingerprint, timestamps
mcp2cli creds unset-header X-Api-Key -s NAME ; mcp2cli creds rm -s NAME [--all-profiles]
```

- **You can set credentials but never read them.** No command prints a stored value; do not try to extract one (`creds list` shows only names and an 8-hex fingerprint to tell whether a value changed). To change a value, set it again with `--force`.
- Without `--force`, setting an already-stored name for the same server+profile fails (exit 2). Header names are case-insensitive.
- **Never pass secrets as arguments** (there is no `--value`; it would leak into history and `ps`). Use `--stdin` or `--from-env VAR`. Without a terminal and without those, `set-*` fails instead of prompting: ask the user to run the prompting command themselves (or provide the value via an env var you must not echo).
- Key = server name from `servers.toml` (`-s NAME`) or the URL (`--http URL`) + profile (`--profile`, `$MCP2CLI_PROFILE`, else `default`). Ad-hoc `--stdio "cmd"` cannot hold stored credentials.
- Precedence when sending: `--header` / `--env` always win. For a name declared as *sourced* in the config (see below), the config itself already consults the store then the env (do not also expect a second auto-applied stored header of the same name). For any other name: stored credentials beat a plain config string.
- A stored `Authorization` header (or a sourced one that resolves) wins over OAuth. `creds unset-header Authorization` restores OAuth for that server/profile.
- `mcp2cli auth status -s NAME` also lists stored header/env **names** and, for sourced entries, the source used (`store` / `env` / `missing`). `info` has `credentialSources`. `auth logout` only affects OAuth state.

### Store then env in `servers.toml`

A header or env var can be a table so mcp2cli reads the internal store first and falls back to the environment (resolved in the process that talks to the server, including a `--bg` worker, which inherits the starter's env):

```toml
[servers.remote]
http = "https://mcp.example.com/mcp"
headers = { Authorization = { credential = "token", env = "REMOTE_TOKEN", format = "Bearer {}" } }

[servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_TOKEN = { env = "GH_TOKEN" } }   # credential defaults to GITHUB_TOKEN
```

- `credential` is the store name (`creds set-header token -s remote` in the example). Defaults to the header/env name.
- `env` is a string or a list (tried in order; empty is skipped). `format` is an optional `"…{}…"` template. `required = false` omits the header if nothing is found (default is to exit 2, naming the store key and env vars, never the value). `default` is a last-resort literal.
- When `format = "Bearer {}"`, store the raw token (`creds set-header`), not `creds set-bearer`, or the header becomes `Bearer Bearer …`.
- `[servers.NAME.profiles.P]` can override these tables (env overlays work on stdio servers too).
- Plain strings still work, including `${VAR}` and `$(command)`.

## Diagnose first: `mcp2cli doctor`

When a server misbehaves (or before first use), run `mcp2cli doctor -s NAME` (or `--all`, or with `--stdio`/`--http`). It checks config, credentials file permissions, where each sourced credential comes from (source only, never the value), OAuth state, spawn/reachability, `initialize` + protocol version, capabilities, tool count and cache, plus whether a newer mcp2cli exists. PASS/WARN/FAIL lines carry `hint:`s; `-o json` gives `{ok, checks, summary}`; exit 1 if anything failed. It never prompts or logs in.

## Discover

1. `mcp2cli servers` — list named servers (does not connect).
2. `mcp2cli -s NAME tools` — list tools as `name(arg: type, optional?: type)`.
3. `mcp2cli -s NAME describe TOOL` — required/optional arguments and types.
4. `mcp2cli -s NAME resources` / `read URI` and `prompts` / `prompt NAME --arg k=v` as needed.
5. `mcp2cli -s NAME info` — server name, protocol version, capabilities.

## Call tools

Coerce `--arg key=value` using the tool's `inputSchema` (`describe` first if unsure):

- `string` stays a string (`name=007` → `"007"`)
- `integer`/`number` must be numeric
- `boolean`: `true`/`false`/`yes`/`no`/`on`/`off`/`1`/`0`
- `array`: `tags=a,b` or repeat `--arg tags=a --arg tags=b`, or JSON `tags='["a","b"]'`
- `object`: `--arg opts='{"k":1}'`
- `enum`: must match a listed value

`--json-args '{"a":1}'` sets the whole object; `--arg` overrides keys.

```sh
mcp2cli -s everything call get-sum --arg a=2 --arg b=40.5
mcp2cli -s everything call get-sum --json-args '{"a": 1, "b": 2}'
```

## Server requests: elicitation, sampling, roots

Servers may ask the client for input mid-call. **As an agent you are non-interactive:** an `elicitation/create` request is then *declined* and stderr says `declined because mcp2cli is not interactive (answer in scripts with --elicit-json)`. If the tool needs that input, re-run with answers:

```sh
mcp2cli -s NAME --elicit-json '{"name": "Ada", "color": "blue"}' call TOOL   # object: used for every request
mcp2cli -s NAME --elicit-json answers.json call TOOL                         # file; an array answers requests in order
mcp2cli -s NAME --elicit-json '{"action": "decline"}' call TOOL              # or "cancel"; {"action":"accept"} for URL requests
```

- Field values are coerced to the requested schema (`"36"` → 36, enum case-insensitive); a missing required field declines. Ask the user for values you do not know; never invent secrets. Never echo secret answers back.
- URL-mode requests (open a web page) are declined non-interactively; relay the URL from stderr to the user if needed.
- `--elicit-json -` (stdin) does not work with `--bg`; inline JSON or a file does (inline values are redacted in job metadata).
- **Sampling** (server asks for an LLM completion): only answered when the user configured `sampling = { command = "…" }` or you pass `--sampling-cmd "…"` (request JSON on stdin, result JSON or plain text out). Otherwise it is rejected with a clear error; do not set one up without the user's consent.
- **Roots**: `--root DIR` (repeatable) or `roots = [...]` in config answers `roots/list`.
- Elicitation is always advertised (so elicitation-only tools are listed); sampling and roots only when configured, so some tools only appear in `tools` with `--sampling-cmd` / `--root`.

## Binary results (images, audio, blobs)

`--save-dir DIR` (or `--save` for the cwd) on `call`, `read`, `prompt`, `jobs result` writes binary content to files and prints `saved PATH` on stderr; the output then shows the path (`savedTo`, `size` in JSON) instead of base64. Names come from the URI or `<tool>-image.png` etc., are sanitised (no traversal), and never overwrite (`-2` suffix) unless `--force`. Prefer this over `--json` + manual base64 decoding.

## Watch a resource

```sh
mcp2cli -s NAME watch URI --count 3 -o json --jq '.contents[0].text'   # initial read + 3 updates
mcp2cli -s NAME --timeout 30 watch URI --once                          # wait for one change (exit 124 on timeout)
mcp2cli -s NAME watch URI --interval 5 --count 1                       # poll when the server has no subscriptions
```

Always bound a watch (`--once`, `--count`, `--timeout`) when running it as an agent; otherwise it runs until Ctrl-C (then it unsubscribes and exits 0). Not available with `--bg`.

## List cache

If the user set `cache_ttl = "10m"` (top level or per server; default 0 = off), `tools`/`describe`/`resources`/`prompts` may be served from `~/.cache/mcp2cli` without contacting the server. Use `--refresh` after the server changed, `--no-cache` to bypass; `mcp2cli cache status` / `cache clear [-s NAME]`. `list_changed` notifications invalidate it automatically.

## Background jobs (long calls)

Use a background job whenever a tool call may take longer than ~30s, or when you want to keep working while it runs. `--bg` works with any server command (`call`, `read`, `prompt`, `tools`, …):

```sh
id=$(mcp2cli -s NAME --bg call TOOL --arg k=v)   # prints only the job id on stdout
mcp2cli jobs status "$id"                        # status, pid, MCP task status, error
mcp2cli jobs result "$id" --wait --timeout 600   # block until done, print the result, exit with its code
mcp2cli jobs result "$id" -o toon --jq '.items'  # re-render a finished result in any format
mcp2cli jobs logs "$id" [--follow]               # the job's stdout+stderr
mcp2cli jobs cancel "$id"                        # stop it (also cancels the server-side work)
mcp2cli jobs list [--status running,failed] [-s NAME]
mcp2cli jobs rm "$id" ; mcp2cli jobs prune [--older-than 7d | --all-finished]
```

- Ids are 10 hex chars; any unique prefix works (`jobs result 3fa`).
- With `-o json`, `--bg` prints the job object (`.id`, `.pid`, `.dir`) instead of the bare id.
- Background jobs always run **non-interactive**: if OAuth login is needed the job fails with the `mcp2cli auth login …` hint (see `jobs result`/`jobs logs`). Log in first, then start the job. Elicitation is declined unless you pass `--elicit-json` (inline or file).
- `[jobs] max_concurrent = N` (or `$MCP2CLI_MAX_JOBS`) limits running jobs; extra ones show status `queued` and start automatically.
- Exit codes of `jobs wait` / `jobs result`: the job's own code (0 / 1 tool error / 2 failure), `130` canceled, `124` your `--timeout` expired (job keeps running), `2` lost (worker died) or still running without `--wait`.
- Job state lives in `~/.local/state/mcp2cli/jobs/<id>/` (`$MCP2CLI_STATE_DIR` to override). Header/env values are redacted in stored argv; results may contain sensitive tool output, so `jobs rm` them when done.
- **MCP tasks:** if the server supports the 2025-11-25 `tasks` utility for a tool (`execution.taskSupport`), a background call runs as a task (`tasks/get` polling, `tasks/result`, `tasks/cancel` on cancel) and `jobs status` shows the remote task id/status. `jobs status ID --remote` asks an HTTP server directly. In the foreground, `call TOOL --task` uses a task and waits for it; tools with `taskSupport: required` always use one. Servers without tasks get a normal call.

## Output and jq

`-o/--output text|json|toon` (default `text`). `--json` is shorthand for `-o json`.

Use **`-o toon`** when the result will be fed to a model: TOON is more token-efficient than JSON and encodes uniform object arrays as tables.

`--jq '<filter>'` runs jq **in-process** (no `jq` binary). Multiple results print one per line. Text mode prints strings raw (like `jq -r`). Combine with `-o toon`.

For `call`, the filter input is: `structuredContent` if present; else a single text content block parsed as JSON when possible; else the raw `tools/call` result.

```sh
mcp2cli -s everything tools --jq '.[].name'
mcp2cli -s everything call get-structured-content --arg location=Chicago --jq .temperature
mcp2cli -s everything tools -o toon --jq '[.[] | {name}]'
```

## Config (`~/.config/mcp2cli/servers.toml`)

```toml
output = "toon"   # optional default format; CLI -o / --json still win

[servers.everything]
stdio = "npx -y @modelcontextprotocol/server-everything"

[servers.files]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/docs"]

[servers.remote]
http = "https://example.com/mcp"
headers = { Authorization = "Bearer $(gcloud auth print-access-token)" }
# or: Authorization = "Bearer ${EXAMPLE_TOKEN}"
```

- Each server needs exactly one of `stdio`, `command` (+ `args`), or `http`.
- `${VAR}` expands from the environment (unset = error). `$(command)` runs with `sh -c` at connect time (30s timeout; trailing newlines stripped; failure exits 2 with stderr). Write `\$(` for a literal `$(`.
- Do **not** put `$(...)` in CLI `--header` values (the user's shell already expands them).
- CLI `--header` / `--env` are added on top of the config.

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | Success |
| 1 | The tool returned `isError` (content may still be printed) |
| 2 | CLI, connection, protocol, config, or jq-filter error |
| 1 | (`doctor`) at least one check failed |
| 124 | `jobs wait` / `jobs result --wait` / `watch --timeout` timed out |
| 130 | The background job was canceled, or a foreground call was interrupted with Ctrl-C (the server is told to cancel) |

Stdio servers' own stderr is passed through.


## Internal CAs (HTTPS)

HTTPS clients trust the bundled Mozilla roots and the OS trust store (`SSL_CERT_FILE` / `SSL_CERT_DIR` on Linux, the macOS keychain, the Windows store). If a server's certificate is signed by an internal CA, pass a PEM bundle:

```sh
mcp2cli --ca-cert /etc/corp/ca.pem -s internal tools
# or: export MCP2CLI_CA_CERT=/etc/corp/ca.pem
```

```toml
ca_cert = "/etc/corp/ca.pem"          # default for every server

[servers.internal]
http = "https://mcp.internal.example/mcp"
ca_cert = "corp-ca.pem"               # overrides the top-level value
```

Precedence: `--ca-cert` > `$MCP2CLI_CA_CERT` > per-server `ca_cert` > top-level `ca_cert`. This applies to MCP HTTP, OAuth, background jobs, `watch`, and `doctor`. `mcp2cli doctor` prints a `tls` line with the trust sources.

## Troubleshooting

- **`no server given`**: pass `--stdio`, `--http`, or `-s`.
- **Unknown / missing arguments**: run `describe TOOL`; check required fields and types.
- **HTTP 401 with stored credentials**: the stored value is wrong or expired; ask the user to set it again (`creds set-bearer -s NAME --force`), you cannot read it back.
- **HTTP 401**: run the printed `mcp2cli auth login …` command (it includes `--profile` when needed), or add `--header 'Authorization: Bearer …'` / a `$(…)` / `${VAR}` header in config for static tokens. **Other 403**: the token lacks access; check the account.
- **403 `insufficient_scope`**: interactive runs sign in again for the missing scope automatically; non-interactive ones exit 2 with `mcp2cli auth login … --scope "…"` — ask the user to run it.
- **`auth logout`** revokes tokens at the server when supported (RFC 7009) and always forgets them locally.
- **Tool needs input / "declined because mcp2cli is not interactive"**: re-run with `--elicit-json` (see above).
- **Stale tool list**: `--refresh` (only matters when `cache_ttl` is set).
- **`does not support Dynamic Client Registration`**: register a client with the provider and set `oauth = { client_id = "…" }` for that server.
- **Initialize / spawn failed**: check the stdio command is on `PATH`; look at the server's stderr.
- **`$(…)` failed or timed out**: run the command yourself; confirm it prints only the token to stdout.
- **Invalid jq filter**: exit 2; quote the filter so the shell does not eat it.
- **Binary results / images**: text mode summarises them; use `--save-dir DIR` to get files.
- **TLS certificate verification failed / unknown issuer**: the server uses an internal CA. Pass `--ca-cert PEM`, set `MCP2CLI_CA_CERT`, or set `ca_cert` in `servers.toml`. `SSL_CERT_FILE` is also honoured.
- **Anything else**: `mcp2cli doctor -s NAME`.
- **Job `lost`**: the worker process died without recording a result; read `mcp2cli jobs logs ID`.
- **Job failed with a 401 hint**: background jobs never log in interactively; run the printed `auth login` command, then start the job again.
- Each invocation starts a **fresh session**. There is no legacy HTTP+SSE transport.
