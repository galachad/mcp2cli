//! Minimal MCP server over stdio, used by the integration tests.
//! Tools: `echo(message)`, `add(a, b)`, `join(items[], sep?)`, `fail()`.
//! It also sends a `ping` request before answering `tools/list` to exercise server->client requests.

use serde_json::{Value, json};
use std::io::{BufRead, Write};

fn tools() -> Value {
    json!([
        {"name": "echo", "description": "Echo the message",
         "inputSchema": {"type": "object", "properties": {"message": {"type": "string"}}, "required": ["message"]}},
        {"name": "add", "description": "Add numbers",
         "inputSchema": {"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "integer"}}, "required": ["a", "b"]}},
        {"name": "join", "description": "Join strings",
         "inputSchema": {"type": "object", "properties": {"items": {"type": "array", "items": {"type": "string"}}, "upper": {"type": "boolean"}}, "required": ["items"]}},
        {"name": "fail", "description": "Always fails",
         "inputSchema": {"type": "object", "properties": {}}}
    ])
}

fn send(out: &mut impl Write, v: Value) {
    writeln!(out, "{v}").unwrap();
    out.flush().unwrap();
}

fn main() {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    let mut lines = stdin.lock().lines();
    while let Some(Ok(line)) = lines.next() {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            continue;
        };
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = id else { continue }; // notification
        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}, "resources": {}, "prompts": {}},
                "serverInfo": {"name": "mock", "version": "0.0.1"}
            }),
            "tools/list" => {
                // Server-initiated request: client must answer with an empty result.
                send(
                    &mut out,
                    json!({"jsonrpc": "2.0", "id": "srv-1", "method": "ping"}),
                );
                let reply = lines.next().unwrap().unwrap();
                let reply: Value = serde_json::from_str(&reply).unwrap();
                assert_eq!(reply["id"], "srv-1");
                // Also a notification before the real response.
                send(
                    &mut out,
                    json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"data": "hi"}}),
                );
                json!({"tools": tools()})
            }
            "tools/call" => {
                let args = &params["arguments"];
                match params["name"].as_str().unwrap_or("") {
                    "echo" => json!({"content": [{"type": "text", "text": args["message"]}]}),
                    "add" => {
                        let sum = args["a"].as_f64().unwrap() + args["b"].as_i64().unwrap() as f64;
                        json!({
                            "content": [{"type": "text", "text": sum.to_string()}],
                            "structuredContent": {"sum": sum, "a": args["a"], "b": args["b"]}
                        })
                    }
                    "join" => {
                        let items: Vec<&str> = args["items"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(Value::as_str)
                            .collect();
                        let mut s = items.join("+");
                        if args["upper"] == json!(true) {
                            s = s.to_uppercase();
                        }
                        json!({"content": [{"type": "text", "text": s}]})
                    }
                    "fail" => {
                        json!({"isError": true, "content": [{"type": "text", "text": "boom"}]})
                    }
                    other => {
                        send(
                            &mut out,
                            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": format!("Unknown tool: {other}")}}),
                        );
                        continue;
                    }
                }
            }
            "resources/list" => {
                json!({"resources": [{"uri": "mock://a", "name": "a", "mimeType": "text/plain"}]})
            }
            "resources/read" => {
                json!({"contents": [{"uri": params["uri"], "text": "resource body"}]})
            }
            "prompts/list" => {
                json!({"prompts": [{"name": "greet", "arguments": [{"name": "who", "required": true}]}]})
            }
            "prompts/get" => {
                json!({"messages": [{"role": "user", "content": {"type": "text", "text": format!("Hello {}", params["arguments"]["who"].as_str().unwrap_or("?"))}}]})
            }
            _ => {
                send(
                    &mut out,
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}}),
                );
                continue;
            }
        };
        send(
            &mut out,
            json!({"jsonrpc": "2.0", "id": id, "result": result}),
        );
    }
}
