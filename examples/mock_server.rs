//! Minimal MCP server over stdio, used by the integration tests.
//! Tools: `echo(message)`, `add(a, b)`, `join(items[], sep?)`, `fail()`,
//! `slow(seconds?)` (task support optional) and `report(seconds?)` (task support required).
//! It also sends a `ping` request before answering `tools/list` to exercise server->client requests.
//!
//! It implements the MCP 2025-11-25 `tasks` utility for `tools/call` (tasks/get, tasks/result,
//! tasks/list, tasks/cancel) unless `MOCK_NO_TASKS=1` is set.
//! With `MOCK_REPORT_ENV=NAME` (and `MOCK_LOG`) it logs `env NAME=<value>` when initialized, so tests
//! can check which environment the client passed to the spawned server.
//! With `MOCK_LOG=<file>` every received method name (and cancellation details) is appended to
//! that file so tests can check what the client sent.

use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn tools() -> Value {
    json!([
        {"name": "echo", "description": "Echo the message",
         "inputSchema": {"type": "object", "properties": {"message": {"type": "string"}}, "required": ["message"]}},
        {"name": "add", "description": "Add numbers",
         "inputSchema": {"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "integer"}}, "required": ["a", "b"]}},
        {"name": "join", "description": "Join strings",
         "inputSchema": {"type": "object", "properties": {"items": {"type": "array", "items": {"type": "string"}}, "upper": {"type": "boolean"}}, "required": ["items"]}},
        {"name": "fail", "description": "Always fails",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "slow", "description": "Sleep, then answer (task support optional)",
         "inputSchema": {"type": "object", "properties": {"seconds": {"type": "number"}}},
         "execution": {"taskSupport": "optional"}},
        {"name": "report", "description": "Build a report (must run as a task)",
         "inputSchema": {"type": "object", "properties": {"seconds": {"type": "number"}}},
         "execution": {"taskSupport": "required"}}
    ])
}

struct Task {
    start: Instant,
    duration: Duration,
    created: String,
    cancelled: bool,
    result: Value,
}

impl Task {
    fn status(&self) -> &'static str {
        if self.cancelled {
            "cancelled"
        } else if self.start.elapsed() >= self.duration {
            "completed"
        } else {
            "working"
        }
    }
    fn view(&self, id: &str) -> Value {
        json!({
            "taskId": id,
            "status": self.status(),
            "statusMessage": match self.status() {
                "working" => "still working",
                "completed" => "done",
                _ => "cancelled by request",
            },
            "createdAt": self.created,
            "lastUpdatedAt": now_iso(),
            "ttl": 60000,
            "pollInterval": 100
        })
    }
}

fn now_iso() -> String {
    let s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    format!("@{s}")
}

fn send(out: &mut impl Write, v: Value) {
    writeln!(out, "{v}").unwrap();
    out.flush().unwrap();
}

fn log(line: &str) {
    if let Some(path) = std::env::var_os("MOCK_LOG") {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

fn seconds(args: &Value, default: f64) -> Duration {
    Duration::from_secs_f64(args["seconds"].as_f64().unwrap_or(default).max(0.0))
}

/// Sleep for `d`, still reading stdin. Returns false if the request `id` got cancelled
/// (`notifications/cancelled`). Other messages are queued for later.
fn sleep_listening(
    rx: &Receiver<String>,
    pending: &mut VecDeque<String>,
    d: Duration,
    id: &Value,
) -> bool {
    let end = Instant::now() + d;
    loop {
        let now = Instant::now();
        if now >= end {
            return true;
        }
        match rx.recv_timeout(end - now) {
            Ok(line) => {
                let msg: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                if msg["method"] == "notifications/cancelled" {
                    log(&format!(
                        "notifications/cancelled requestId={} reason={}",
                        msg["params"]["requestId"], msg["params"]["reason"]
                    ));
                    if &msg["params"]["requestId"] == id {
                        return false;
                    }
                } else {
                    pending.push_back(line);
                }
            }
            Err(RecvTimeoutError::Timeout) => return true,
            Err(RecvTimeoutError::Disconnected) => std::process::exit(0),
        }
    }
}

fn main() {
    let tasks_enabled = std::env::var("MOCK_NO_TASKS").map_or(true, |v| v.is_empty());
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut out = std::io::stdout();
    let mut pending: VecDeque<String> = VecDeque::new();
    let mut tasks: HashMap<String, Task> = HashMap::new();
    let mut next_task = 1u32;
    loop {
        let line = match pending.pop_front() {
            Some(l) => l,
            None => match rx.recv() {
                Ok(l) => l,
                Err(_) => break,
            },
        };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            continue;
        };
        log(method);
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = id else { continue }; // notification
        let error = |code: i64, message: String| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}});
        let result = match method {
            "initialize" => {
                if let Ok(name) = std::env::var("MOCK_REPORT_ENV") {
                    log(&format!(
                        "env {name}={}",
                        std::env::var(&name).unwrap_or_default()
                    ));
                }
                let mut caps = json!({"tools": {}, "resources": {}, "prompts": {}});
                if tasks_enabled {
                    caps["tasks"] =
                        json!({"list": {}, "cancel": {}, "requests": {"tools": {"call": {}}}});
                }
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": caps,
                    "serverInfo": {"name": "mock", "version": "0.0.1"}
                })
            }
            "tools/list" => {
                // Server-initiated request: client must answer with an empty result.
                send(
                    &mut out,
                    json!({"jsonrpc": "2.0", "id": "srv-1", "method": "ping"}),
                );
                let reply = rx.recv().unwrap();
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
                let name = params["name"].as_str().unwrap_or("");
                let as_task = tasks_enabled && params.get("task").is_some();
                if as_task {
                    log(&format!(
                        "task-augmented {name} ttl={}",
                        params["task"]["ttl"]
                    ));
                    let (duration, text) = match name {
                        "slow" => {
                            let d = seconds(args, 1.0);
                            (d, format!("slept {}s", d.as_secs_f64()))
                        }
                        "report" => (seconds(args, 0.3), "report ready".to_string()),
                        other => {
                            send(
                                &mut out,
                                error(-32601, format!("tool '{other}' does not support tasks")),
                            );
                            continue;
                        }
                    };
                    let tid = format!("task-{next_task}");
                    next_task += 1;
                    let task = Task {
                        start: Instant::now(),
                        duration,
                        created: now_iso(),
                        cancelled: false,
                        result: json!({
                            "content": [{"type": "text", "text": text}],
                            "_meta": {"io.modelcontextprotocol/related-task": {"taskId": tid}}
                        }),
                    };
                    let view = task.view(&tid);
                    tasks.insert(tid, task);
                    json!({"task": view})
                } else {
                    match name {
                        "echo" => json!({"content": [{"type": "text", "text": args["message"]}]}),
                        "add" => {
                            let sum =
                                args["a"].as_f64().unwrap() + args["b"].as_i64().unwrap() as f64;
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
                        "slow" => {
                            let d = seconds(args, 1.0);
                            if !sleep_listening(&rx, &mut pending, d, &id) {
                                continue; // cancelled: no response
                            }
                            json!({"content": [{"type": "text", "text": format!("slept {}s", d.as_secs_f64())}]})
                        }
                        "report" if tasks_enabled => {
                            send(
                                &mut out,
                                error(-32601, "tool 'report' must be called as a task".into()),
                            );
                            continue;
                        }
                        "report" => {
                            let d = seconds(args, 0.3);
                            std::thread::sleep(d);
                            json!({"content": [{"type": "text", "text": "report ready"}]})
                        }
                        other => {
                            send(&mut out, error(-32602, format!("Unknown tool: {other}")));
                            continue;
                        }
                    }
                }
            }
            "tasks/get" | "tasks/result" | "tasks/cancel" if tasks_enabled => {
                let tid = params["taskId"].as_str().unwrap_or("").to_string();
                let Some(task) = tasks.get_mut(&tid) else {
                    send(&mut out, error(-32602, format!("unknown task '{tid}'")));
                    continue;
                };
                match method {
                    "tasks/get" => task.view(&tid),
                    "tasks/result" => {
                        if task.status() == "working" {
                            let rest = task.duration.saturating_sub(task.start.elapsed());
                            std::thread::sleep(rest);
                        }
                        if task.cancelled {
                            send(&mut out, error(-32800, "task was cancelled".into()));
                            continue;
                        }
                        task.result.clone()
                    }
                    _ => {
                        if task.status() != "working" {
                            send(
                                &mut out,
                                error(-32602, format!("task '{tid}' is already terminal")),
                            );
                            continue;
                        }
                        log(&format!("cancelled {tid}"));
                        task.cancelled = true;
                        task.view(&tid)
                    }
                }
            }
            "tasks/list" if tasks_enabled => {
                let mut list: Vec<Value> = tasks.iter().map(|(k, t)| t.view(k)).collect();
                list.sort_by(|a, b| a["taskId"].as_str().cmp(&b["taskId"].as_str()));
                json!({"tasks": list})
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
                send(&mut out, error(-32601, "Method not found".into()));
                continue;
            }
        };
        send(
            &mut out,
            json!({"jsonrpc": "2.0", "id": id, "result": result}),
        );
    }
}
