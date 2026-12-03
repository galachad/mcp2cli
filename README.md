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

Requires Rust 1.85 or newer.

```sh
cargo install --git https://github.com/galachad/mcp2cli
```

Or build from source:

```sh
git clone https://github.com/galachad/mcp2cli
cd mcp2cli
cargo build --release      # binary: target/release/mcp2cli
```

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
| `--timeout <secs>` | Per-request timeout (default 60) |

### Subcommands

| Command | What it does |
|---------|--------------|
| `tools [--json]` | List tools as `name(arg: type, optional?: type)` plus a description; `--json` prints the raw definitions |
| `describe <tool> [--json]` | Full description and argument list of one tool |
| `call <tool> [--arg k=v]... [--json-args '{...}'] [--json]` | Call a tool and print its content; `--json` prints the raw result |
| `resources [--json]` | List resources and resource templates |
| `read <uri> [--json]` | Read a resource |
| `prompts [--json]` | List prompts |
| `prompt <name> [--arg k=v]... [--json]` | Render a prompt |
| `info` | Server name, version, negotiated protocol version and capabilities (JSON) |
| `servers` | List servers from the config file (doesn't connect) |

### Calling tools

```sh
# stdio server
mcp2cli --stdio "npx -y @modelcontextprotocol/server-everything" call echo --arg message="hello world"

# Streamable HTTP with auth
mcp2cli --http https://example.com/mcp --header "Authorization: Bearer $TOKEN" tools

# Whole argument object as JSON (--arg values override it)
mcp2cli -s everything call get-sum --json-args '{"a": 1, "b": 2}'

# Raw JSON result (e.g. to pipe into jq)
mcp2cli -s everything call get-structured-content --arg location=Chicago --json | jq .structuredContent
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

### Output and exit codes

* Text content is printed as is. Images/audio are summarised (use `--json` to get the base64 data);
  embedded resources print their text.
* If a tool has only `structuredContent`, that is printed as JSON.
* Exit code `0` on success, `1` if the tool reported `isError`, `2` for CLI, connection or protocol errors.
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

```sh
mcp2cli servers
mcp2cli -s remote tools
mcp2cli -s everything call echo --arg message=hi
```

## Protocol notes

* JSON-RPC 2.0, MCP protocol version `2025-06-18` (the server may negotiate a different one).
* stdio: newline-delimited JSON. Server-to-client `ping` is answered; other server requests
  (sampling, roots, elicitation) get a "method not found" error.
* Streamable HTTP: `POST` with `Accept: application/json, text/event-stream`; both JSON and SSE responses are handled,
  `Mcp-Session-Id` and `MCP-Protocol-Version` headers are sent after initialization, and the session is closed with `DELETE`.
* Paginated `*/list` calls follow `nextCursor` automatically.

## Limitations

* No OAuth flow: for protected HTTP servers pass a token with `--header`.
* Each invocation starts a fresh session (spawns the stdio server / initializes HTTP again).
* The legacy HTTP+SSE transport (pre-2025-03) is not supported.
* Server-initiated features (sampling, roots, elicitation, subscriptions, progress/log notifications) are not handled.
* Image/audio/binary results are not written to files; use `--json` and decode the base64 yourself.

## Development

```sh
cargo build --release
cargo clippy --all-targets -- -D warnings
cargo test                 # unit tests + end-to-end tests against a mock stdio server and a mock HTTP server
./scripts/smoke.sh         # needs node/npx: runs against @modelcontextprotocol/server-everything
```

A recorded smoke-test run is in [`docs/smoke-test.txt`](docs/smoke-test.txt).

## License

MIT
