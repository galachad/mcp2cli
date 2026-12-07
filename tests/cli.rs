//! End-to-end tests: run the real binary against a mock stdio server and a mock HTTP server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;

fn mock_server_path() -> PathBuf {
    // target/<profile>/mcp2cli  ->  target/<profile>/examples/mock_server
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_mcp2cli"));
    let p = bin
        .parent()
        .unwrap()
        .join("examples")
        .join(format!("mock_server{}", std::env::consts::EXE_SUFFIX));
    assert!(
        p.exists(),
        "mock server example not built at {}",
        p.display()
    );
    p
}

fn stdio_arg() -> String {
    format!("\"{}\"", mock_server_path().display())
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_mcp2cli"))
        .args(args)
        .output()
        .unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}

#[test]
fn stdio_lists_tools() {
    let o = run(&["--stdio", &stdio_arg(), "tools"]);
    assert!(o.status.success(), "{}", err(&o));
    let s = out(&o);
    assert!(s.contains("echo(message: string)"), "{s}");
    assert!(s.contains("add(a: number, b: integer)"), "{s}");
    assert!(s.contains("join(items: string[], upper?: boolean)"), "{s}");

    let o = run(&["--stdio", &stdio_arg(), "tools", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 12);
}

#[test]
fn stdio_call_coerces_arguments() {
    let o = run(&[
        "--stdio",
        &stdio_arg(),
        "call",
        "add",
        "--arg",
        "a=1.5",
        "--arg",
        "b=2",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o).trim(), "3.5");

    let o = run(&[
        "--stdio",
        &stdio_arg(),
        "call",
        "join",
        "-a",
        "items=x,y",
        "-a",
        "items=z",
        "-a",
        "upper=true",
    ]);
    assert_eq!(out(&o).trim(), "X+Y+Z");

    let o = run(&[
        "--stdio",
        &stdio_arg(),
        "call",
        "echo",
        "--json-args",
        r#"{"message":"hi there"}"#,
    ]);
    assert_eq!(out(&o).trim(), "hi there");

    let o = run(&[
        "--stdio",
        &stdio_arg(),
        "call",
        "echo",
        "--arg",
        "message=a",
        "--json",
    ]);
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["content"][0]["text"], "a");
}

#[test]
fn stdio_errors() {
    // Bad argument: client-side validation, exit code 2.
    let o = run(&[
        "--stdio",
        &stdio_arg(),
        "call",
        "add",
        "--arg",
        "a=x",
        "--arg",
        "b=1",
    ]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("argument 'a'"), "{}", err(&o));

    // Unknown tool.
    let o = run(&["--stdio", &stdio_arg(), "call", "nope"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("unknown tool 'nope'"));

    // Tool-level error: exit code 1, content still printed.
    let o = run(&["--stdio", &stdio_arg(), "call", "fail"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(out(&o).trim(), "boom");

    // Missing server.
    let o = run(&["tools"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("no server given"));

    // Server binary that does not exist.
    let o = run(&["--stdio", "definitely-not-a-real-binary-xyz", "tools"]);
    assert_eq!(o.status.code(), Some(2));
}

#[test]
fn stdio_resources_and_prompts() {
    let o = run(&["--stdio", &stdio_arg(), "resources"]);
    assert!(
        out(&o).contains("mock://a  a [text/plain]"),
        "{}{}",
        out(&o),
        err(&o)
    );
    let o = run(&["--stdio", &stdio_arg(), "read", "mock://a"]);
    assert_eq!(out(&o).trim(), "resource body");
    let o = run(&["--stdio", &stdio_arg(), "prompts"]);
    assert!(out(&o).contains("greet(who)"));
    let o = run(&[
        "--stdio",
        &stdio_arg(),
        "prompt",
        "greet",
        "--arg",
        "who=Ann",
    ]);
    assert!(out(&o).contains("[user] Hello Ann"), "{}", out(&o));
    let o = run(&["--stdio", &stdio_arg(), "info"]);
    assert!(out(&o).contains("\"name\": \"mock\""));
}

#[test]
fn config_file_named_server() {
    let dir = std::env::temp_dir().join(format!("mcp2cli-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("servers.toml");
    let cmd = mock_server_path()
        .display()
        .to_string()
        .replace('\\', "\\\\");
    std::fs::write(&cfg, format!("[servers.mock]\ncommand = \"{cmd}\"\n\n[servers.web]\nhttp = \"http://localhost:1/mcp\"\n")).unwrap();
    let c = cfg.to_str().unwrap();

    let o = run(&[
        "--config",
        c,
        "-s",
        "mock",
        "call",
        "echo",
        "--arg",
        "message=from-config",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o).trim(), "from-config");

    let o = run(&["--config", c, "servers"]);
    let s = out(&o);
    assert!(
        s.contains("mock  stdio:") && s.contains("web  http: http://localhost:1/mcp"),
        "{s}"
    );

    let o = run(&["--config", c, "-s", "missing", "tools"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("no server 'missing'"), "{}", err(&o));
    std::fs::remove_dir_all(dir).ok();
}

/// A tiny single-purpose HTTP server speaking Streamable HTTP: JSON for `initialize`
/// (with a session id) and SSE for everything else. Records request headers.
fn spawn_http_mock() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut headers = Vec::new();
            let mut len = 0usize;
            loop {
                let mut l = String::new();
                reader.read_line(&mut l).unwrap();
                let l = l.trim().to_string();
                if l.is_empty() {
                    break;
                }
                if let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                headers.push(l);
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            seen2
                .lock()
                .unwrap()
                .push(format!("{}\n{}", request_line.trim(), headers.join("\n")));
            if request_line.starts_with("DELETE") {
                stream
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .unwrap();
                continue;
            }
            let msg: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let method = msg["method"].as_str().unwrap_or("");
            let id = msg["id"].clone();
            let has_auth = headers
                .iter()
                .any(|h| h.eq_ignore_ascii_case("authorization: bearer secret"));
            let resp = if !has_auth {
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope"
                    .to_string()
            } else if id.is_null() {
                "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else if method == "initialize" {
                let b = serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"httpmock","version":"1"}}}).to_string();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                    b.len()
                )
            } else {
                let result = if method == "tools/list" {
                    serde_json::json!({"tools":[{"name":"echo","inputSchema":{"type":"object","properties":{"message":{"type":"string"}}}}]})
                } else {
                    serde_json::json!({"content":[{"type":"text","text": format!("echo:{}", msg["params"]["arguments"]["message"].as_str().unwrap_or(""))}]})
                };
                let ev = format!(
                    "event: message\r\ndata: {}\r\n\r\ndata: {}\r\n\r\n",
                    serde_json::json!({"jsonrpc":"2.0","method":"notifications/progress"}),
                    serde_json::json!({"jsonrpc":"2.0","id":id,"result":result})
                );
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{ev}"
                )
            };
            stream.write_all(resp.as_bytes()).unwrap();
        }
    });
    (url, seen)
}

#[test]
fn http_transport_with_headers_session_and_sse() {
    let (url, seen) = spawn_http_mock();

    let o = run(&[
        "--http",
        &url,
        "--header",
        "Authorization: Bearer secret",
        "call",
        "echo",
        "--arg",
        "message=yo",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o).trim(), "echo:yo");

    let log = seen.lock().unwrap().join("\n---\n").to_ascii_lowercase();
    assert!(log.contains("mcp-session-id: sess-42"), "{log}");
    assert!(log.contains("mcp-protocol-version: 2025-06-18"), "{log}");
    assert!(
        log.contains("delete /mcp"),
        "session should be closed: {log}"
    );

    // Without credentials the server answers 401 and we explain it.
    let o = run(&["--http", &url, "tools"]);
    assert_eq!(o.status.code(), Some(2), "{}{}", out(&o), err(&o));
    assert!(
        err(&o).contains("401") && err(&o).contains("authentication"),
        "{}",
        err(&o)
    );
}

#[test]
fn jq_filters_call_and_lists() {
    // structuredContent is preferred for --jq on call
    let o = run(&[
        "--stdio",
        &stdio_arg(),
        "call",
        "add",
        "--arg",
        "a=1.5",
        "--arg",
        "b=2",
        "--jq",
        ".sum",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o).trim(), "3.5");

    // a single JSON text content block is parsed
    let o = run(&[
        "--stdio",
        &stdio_arg(),
        "call",
        "echo",
        "--arg",
        r#"message={"x": 7}"#,
        "--jq",
        ".x",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o).trim(), "7");

    // non-JSON text falls back to the raw result
    let o = run(&[
        "--stdio",
        &stdio_arg(),
        "call",
        "echo",
        "--arg",
        "message=hello",
        "--jq",
        ".content[0].text",
    ]);
    assert_eq!(out(&o).trim(), "hello");

    let o = run(&["--stdio", &stdio_arg(), "tools", "--jq", ".[].name"]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(
        out(&o).trim(),
        "echo\nadd\njoin\nfail\nslow\nreport\nask\nask_url\nsample\nroots\nmedia\nmutate"
    );

    // multiple results, JSON is compact NDJSON
    let o = run(&[
        "--stdio",
        &stdio_arg(),
        "tools",
        "--jq",
        ".[:3][].name",
        "-o",
        "json",
    ]);
    assert_eq!(out(&o).trim(), "\"echo\"\n\"add\"\n\"join\"");
}

#[test]
fn toon_output_and_json_alias() {
    let o = run(&[
        "--stdio",
        &stdio_arg(),
        "call",
        "add",
        "--arg",
        "a=1",
        "--arg",
        "b=2",
        "--json",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["structuredContent"]["sum"], 3.0);

    let o = run(&[
        "--stdio",
        &stdio_arg(),
        "-o",
        "toon",
        "call",
        "add",
        "--arg",
        "a=1",
        "--arg",
        "b=2",
        "--jq",
        "{sum, a, b}",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    let s = out(&o);
    assert!(s.contains("sum: 3") || s.contains("sum:3"), "{s}");
    assert!(s.contains("a: 1") || s.contains("a:1"), "{s}");

    let o = run(&[
        "--stdio",
        &stdio_arg(),
        "tools",
        "-o",
        "toon",
        "--jq",
        "[.[] | {name}]",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    let s = out(&o);
    // tabular array of uniform objects
    assert!(s.contains("[12]{name}:") || s.contains("name:"), "{s}");
    assert!(s.contains("echo") && s.contains("fail"), "{s}");
}

#[test]
fn jq_invalid_filter_exits_2() {
    let o = run(&["--stdio", &stdio_arg(), "tools", "--jq", "[["]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("invalid jq filter"), "{}", err(&o));
}

#[test]
fn config_default_output_toon() {
    let dir = std::env::temp_dir().join(format!("mcp2cli-out-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("servers.toml");
    let cmd = mock_server_path()
        .display()
        .to_string()
        .replace('\\', "\\\\");
    std::fs::write(
        &cfg,
        format!("output = \"toon\"\n\n[servers.mock]\ncommand = \"{cmd}\"\n"),
    )
    .unwrap();
    let c = cfg.to_str().unwrap();
    let o = run(&[
        "--config",
        c,
        "-s",
        "mock",
        "call",
        "echo",
        "--arg",
        r#"message={"ok":true}"#,
        "--jq",
        ".",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    let s = out(&o);
    assert!(s.contains("ok:") && s.contains("true"), "{s}");
    // CLI --json overrides the config default
    let o = run(&[
        "--config",
        c,
        "-s",
        "mock",
        "--json",
        "call",
        "echo",
        "--arg",
        "message=hi",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["content"][0]["text"], "hi");
    std::fs::remove_dir_all(dir).ok();
}
