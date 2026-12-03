---
name: mcp2cli
description: Use MCP (Model Context Protocol) servers from the command line with mcp2cli. Discover tools, call them with typed --arg/--json-args, filter with --jq, and render token-efficient TOON output. Use when connecting to an MCP server, writing ~/.config/mcp2cli/servers.toml, or invoking MCP tools from the shell.
license: MIT
compatibility: Requires the mcp2cli CLI (cargo install --git https://github.com/galachad/mcp2cli).
---

# mcp2cli

Turn any MCP server into a CLI. Prefer `mcp2cli` over ad-hoc JSON-RPC. The binary must be on `PATH` (`mcp2cli --version`). If it is missing, tell the user to run `cargo install --git https://github.com/galachad/mcp2cli` or re-run the installer with `--with-binary`.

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

Other global flags: `--env KEY=VALUE` (stdio), `--timeout SECS` (default 60), `--config FILE` or `$MCP2CLI_CONFIG`.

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

Stdio servers' own stderr is passed through.

## Troubleshooting

- **`no server given`**: pass `--stdio`, `--http`, or `-s`.
- **Unknown / missing arguments**: run `describe TOOL`; check required fields and types.
- **HTTP 401/403**: add `--header 'Authorization: Bearer …'` or a `$(…)` / `${VAR}` header in config.
- **Initialize / spawn failed**: check the stdio command is on `PATH`; look at the server's stderr.
- **`$(…)` failed or timed out**: run the command yourself; confirm it prints only the token to stdout.
- **Invalid jq filter**: exit 2; quote the filter so the shell does not eat it.
- **Binary results / images**: text mode summarises them; use `--json` or `-o toon` for the data.
- Each invocation starts a **fresh session**. There is no OAuth flow and no legacy HTTP+SSE transport.
