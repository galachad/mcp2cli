//! Minimal MCP server used by the integration tests, over stdio (default) or Streamable HTTP
//! (`mock_server --http`: prints `http://127.0.0.1:PORT/mcp` on the first stdout line).
//!
//! Tools: `echo(message)`, `add(a, b)`, `join(items[], sep?)`, `fail()`,
//! `slow(seconds?)` (task support optional), `report(seconds?)` (task support required),
//! `ask()` (form elicitation), `ask_url()` (URL elicitation), `sample(prompt?)` (sampling),
//! `roots()` (roots/list), `media()` (image + audio + blob resources), `mutate()` (sends
//! `notifications/tools/list_changed`). With `MOCK_EXTRA_TOOL=1` a tool `extra` is listed too.
//! It sends a `ping` request before answering `tools/list` to exercise server->client requests.
//!
//! Resources: `mock://a` (text), `mock://counter` (text, subscribable: while subscribed, the
//! counter ticks every `MOCK_TICK_MS` ms, default 300, and `notifications/resources/updated`
//! is sent), `mock://blob` (binary). `MOCK_NO_SUBSCRIBE=1` turns subscriptions off;
//! `MOCK_NO_GET=1` makes the HTTP mode refuse the GET event stream (405).
//!
//! It implements the MCP 2025-11-25 `tasks` utility for `tools/call` (tasks/get, tasks/result,
//! tasks/list, tasks/cancel) unless `MOCK_NO_TASKS=1` is set.
//! With `MOCK_REPORT_ENV=NAME` (and `MOCK_LOG`) it logs `env NAME=<value>` when initialized.
//! With `MOCK_LOG=<file>` every received method name (and details) is appended to that file.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A 1x1 transparent PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

fn env_on(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.is_empty())
}

fn tools() -> Value {
    let mut t = json!([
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
         "execution": {"taskSupport": "required"}},
        {"name": "ask", "description": "Ask the user for details (form elicitation)",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "ask_url", "description": "Ask the user to visit a URL (URL elicitation)",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "sample", "description": "Ask the client's LLM (sampling)",
         "inputSchema": {"type": "object", "properties": {"prompt": {"type": "string"}}}},
        {"name": "roots", "description": "List the client's roots",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "media", "description": "Return an image, audio and binary resources",
         "inputSchema": {"type": "object", "properties": {}}},
        {"name": "mutate", "description": "Change the tool list (sends list_changed)",
         "inputSchema": {"type": "object", "properties": {}}}
    ]);
    if env_on("MOCK_EXTRA_TOOL") {
        t.as_array_mut().unwrap().push(
            json!({"name": "extra", "description": "Only with MOCK_EXTRA_TOOL",
            "inputSchema": {"type": "object", "properties": {}}}),
        );
    }
    t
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

/// State shared by all connections / threads.
#[derive(Default)]
struct Shared {
    tasks: HashMap<String, Task>,
    next_task: u32,
    counter: u64,
    subscriptions: HashSet<String>,
    // HTTP only
    get_streams: Vec<TcpStream>,
    pending_replies: HashMap<String, Sender<Value>>,
    cancelled: HashSet<String>,
    next_srv_id: u32,
}

type Sh = Arc<Mutex<Shared>>;

/// How the dispatcher talks back to the client for the request being handled.
trait Peer {
    /// Send a message (notification / server request) on the current channel.
    fn send(&mut self, v: Value);
    /// Send a server-to-client request and wait for the client's response message.
    fn ask(&mut self, method: &str, params: Value) -> Value;
    /// Sleep, still watching for `notifications/cancelled` of request `id`; false if cancelled.
    fn sleep_listening(&mut self, d: Duration, id: &Value) -> bool;
}

enum Reply {
    Ok(Value),
    Err(i64, String),
    /// Nothing to send (e.g. the request was cancelled).
    Nothing,
}

fn tool_call(
    params: &Value,
    id: &Value,
    peer: &mut dyn Peer,
    sh: &Sh,
    tasks_enabled: bool,
) -> Reply {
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
            other => return Reply::Err(-32601, format!("tool '{other}' does not support tasks")),
        };
        let mut s = sh.lock().unwrap();
        s.next_task += 1;
        let tid = format!("task-{}", s.next_task);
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
        s.tasks.insert(tid, task);
        return Reply::Ok(json!({"task": view}));
    }
    let text = |t: String| Reply::Ok(json!({"content": [{"type": "text", "text": t}]}));
    match name {
        "echo" => Reply::Ok(json!({"content": [{"type": "text", "text": args["message"]}]})),
        "add" => {
            let sum = args["a"].as_f64().unwrap() + args["b"].as_i64().unwrap() as f64;
            Reply::Ok(json!({
                "content": [{"type": "text", "text": sum.to_string()}],
                "structuredContent": {"sum": sum, "a": args["a"], "b": args["b"]}
            }))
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
            text(s)
        }
        "fail" => {
            Reply::Ok(json!({"isError": true, "content": [{"type": "text", "text": "boom"}]}))
        }
        "slow" => {
            let d = seconds(args, 1.0);
            if !peer.sleep_listening(d, id) {
                return Reply::Nothing;
            }
            text(format!("slept {}s", d.as_secs_f64()))
        }
        "report" if tasks_enabled => {
            Reply::Err(-32601, "tool 'report' must be called as a task".into())
        }
        "report" => {
            std::thread::sleep(seconds(args, 0.3));
            text("report ready".into())
        }
        "ask" => {
            let reply = peer.ask(
                "elicitation/create",
                json!({
                    "mode": "form",
                    "message": "Please tell us about yourself",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string", "title": "Name", "minLength": 1},
                            "age": {"type": "integer", "minimum": 0, "maximum": 150},
                            "color": {"type": "string", "enum": ["red", "green", "blue"]},
                            "subscribe": {"type": "boolean", "default": false},
                            "api_token": {"type": "string", "description": "A secret token"}
                        },
                        "required": ["name", "color"]
                    }
                }),
            );
            let result = &reply["result"];
            log(&format!("elicitation action={}", result["action"]));
            let mut content = result.get("content").cloned().unwrap_or(Value::Null);
            // Never echo the secret back; report only whether it arrived.
            if let Some(m) = content.as_object_mut() {
                if let Some(t) = m.remove("api_token") {
                    log(&format!(
                        "elicitation token-len={}",
                        t.as_str().map(str::len).unwrap_or(0)
                    ));
                    m.insert("api_token_received".into(), json!(true));
                }
            }
            text(format!(
                "action={} content={}",
                result["action"].as_str().unwrap_or("?"),
                content
            ))
        }
        "ask_url" => {
            let reply = peer.ask(
                "elicitation/create",
                json!({
                    "mode": "url",
                    "message": "Connect your account",
                    "url": "https://auth.example.com/connect?session=abc",
                    "elicitationId": "el-1"
                }),
            );
            let action = reply["result"]["action"]
                .as_str()
                .unwrap_or("?")
                .to_string();
            log(&format!("url-elicitation action={action}"));
            if action == "accept" {
                peer.send(json!({"jsonrpc": "2.0", "method": "notifications/elicitation/complete", "params": {"elicitationId": "el-1"}}));
            }
            text(format!("action={action}"))
        }
        "sample" => {
            let prompt = args["prompt"].as_str().unwrap_or("Say hi").to_string();
            let reply = peer.ask(
                "sampling/createMessage",
                json!({
                    "messages": [{"role": "user", "content": {"type": "text", "text": prompt}}],
                    "maxTokens": 50,
                    "systemPrompt": "You are terse."
                }),
            );
            if let Some(e) = reply.get("error") {
                log(&format!("sampling error={}", e["code"]));
                return Reply::Ok(
                    json!({"isError": true, "content": [{"type": "text", "text": format!("sampling failed: {}", e["message"].as_str().unwrap_or("?"))}]}),
                );
            }
            let r = &reply["result"];
            text(format!(
                "model={} text={}",
                r["model"].as_str().unwrap_or("?"),
                r["content"]["text"].as_str().unwrap_or("?")
            ))
        }
        "roots" => {
            let reply = peer.ask("roots/list", json!({}));
            if let Some(e) = reply.get("error") {
                return text(format!("roots error {}", e["code"]));
            }
            let uris: Vec<&str> = reply["result"]["roots"]
                .as_array()
                .map(|a| a.iter().filter_map(|r| r["uri"].as_str()).collect())
                .unwrap_or_default();
            text(format!("roots={}", uris.join(",")))
        }
        "media" => Reply::Ok(json!({"content": [
            {"type": "text", "text": "here are files"},
            {"type": "image", "mimeType": "image/png", "data": STANDARD.encode(PNG)},
            {"type": "audio", "mimeType": "audio/wav", "data": STANDARD.encode(b"RIFF\x24\x00\x00\x00WAVEfmt ")},
            {"type": "resource", "resource": {"uri": "mock://files/report.pdf", "mimeType": "application/pdf", "blob": STANDARD.encode(b"%PDF-1.4 mock")}},
            {"type": "resource", "resource": {"uri": "mock://files/../../../evil.sh", "mimeType": "text/x-shellscript", "blob": STANDARD.encode(b"echo pwned")}}
        ]})),
        "mutate" => {
            peer.send(json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}));
            text("tools changed".into())
        }
        "extra" => text("extra tool".into()),
        other => Reply::Err(-32602, format!("Unknown tool: {other}")),
    }
}

fn dispatch(
    method: &str,
    params: &Value,
    id: &Value,
    peer: &mut dyn Peer,
    sh: &Sh,
    tasks_enabled: bool,
) -> Reply {
    let subscribe = !env_on("MOCK_NO_SUBSCRIBE");
    match method {
        "initialize" => {
            log(&format!("caps {}", params["capabilities"]));
            if let Ok(name) = std::env::var("MOCK_REPORT_ENV") {
                log(&format!(
                    "env {name}={}",
                    std::env::var(&name).unwrap_or_default()
                ));
            }
            let mut caps = json!({"tools": {"listChanged": true}, "resources": {"subscribe": subscribe}, "prompts": {}});
            if tasks_enabled {
                caps["tasks"] =
                    json!({"list": {}, "cancel": {}, "requests": {"tools": {"call": {}}}});
            }
            Reply::Ok(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": caps,
                "serverInfo": {"name": "mock", "version": "0.0.1"}
            }))
        }
        "tools/list" => {
            // Server-initiated request: client must answer with an empty result.
            let reply = peer.ask("ping", json!({}));
            assert!(reply.get("result").is_some(), "ping not answered: {reply}");
            // Also a notification before the real response.
            peer.send(json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"data": "hi"}}));
            Reply::Ok(json!({"tools": tools()}))
        }
        "tools/call" => tool_call(params, id, peer, sh, tasks_enabled),
        "tasks/get" | "tasks/result" | "tasks/cancel" if tasks_enabled => {
            let tid = params["taskId"].as_str().unwrap_or("").to_string();
            let wait = {
                let s = sh.lock().unwrap();
                let Some(task) = s.tasks.get(&tid) else {
                    return Reply::Err(-32602, format!("unknown task '{tid}'"));
                };
                if method == "tasks/result" && task.status() == "working" {
                    task.duration.saturating_sub(task.start.elapsed())
                } else {
                    Duration::ZERO
                }
            };
            std::thread::sleep(wait);
            let mut s = sh.lock().unwrap();
            let task = s.tasks.get_mut(&tid).unwrap();
            match method {
                "tasks/get" => Reply::Ok(task.view(&tid)),
                "tasks/result" => {
                    if task.cancelled {
                        return Reply::Err(-32800, "task was cancelled".into());
                    }
                    Reply::Ok(task.result.clone())
                }
                _ => {
                    if task.status() != "working" {
                        return Reply::Err(-32602, format!("task '{tid}' is already terminal"));
                    }
                    log(&format!("cancelled {tid}"));
                    task.cancelled = true;
                    Reply::Ok(task.view(&tid))
                }
            }
        }
        "tasks/list" if tasks_enabled => {
            let s = sh.lock().unwrap();
            let mut list: Vec<Value> = s.tasks.iter().map(|(k, t)| t.view(k)).collect();
            list.sort_by(|a, b| a["taskId"].as_str().cmp(&b["taskId"].as_str()));
            Reply::Ok(json!({"tasks": list}))
        }
        "resources/list" => Reply::Ok(json!({"resources": [
            {"uri": "mock://a", "name": "a", "mimeType": "text/plain"},
            {"uri": "mock://counter", "name": "counter", "mimeType": "text/plain"},
            {"uri": "mock://blob", "name": "blob", "mimeType": "image/png"}
        ]})),
        "resources/read" => {
            let uri = params["uri"].as_str().unwrap_or("");
            match uri {
                "mock://counter" => {
                    let n = sh.lock().unwrap().counter;
                    Reply::Ok(
                        json!({"contents": [{"uri": uri, "mimeType": "text/plain", "text": format!("count={n}")}]}),
                    )
                }
                "mock://blob" => Reply::Ok(
                    json!({"contents": [{"uri": uri, "mimeType": "image/png", "blob": STANDARD.encode(PNG)}]}),
                ),
                _ => Reply::Ok(
                    json!({"contents": [{"uri": params["uri"], "text": "resource body"}]}),
                ),
            }
        }
        "resources/subscribe" if subscribe => {
            let uri = params["uri"].as_str().unwrap_or("").to_string();
            log(&format!("subscribe {uri}"));
            sh.lock().unwrap().subscriptions.insert(uri);
            Reply::Ok(json!({}))
        }
        "resources/unsubscribe" if subscribe => {
            let uri = params["uri"].as_str().unwrap_or("").to_string();
            log(&format!("unsubscribe {uri}"));
            sh.lock().unwrap().subscriptions.remove(&uri);
            Reply::Ok(json!({}))
        }
        "prompts/list" => Reply::Ok(
            json!({"prompts": [{"name": "greet", "arguments": [{"name": "who", "required": true}]}]}),
        ),
        "prompts/get" => Reply::Ok(
            json!({"messages": [{"role": "user", "content": {"type": "text", "text": format!("Hello {}", params["arguments"]["who"].as_str().unwrap_or("?"))}}]}),
        ),
        _ => Reply::Err(-32601, "Method not found".into()),
    }
}

fn reply_message(id: &Value, r: Reply) -> Option<Value> {
    match r {
        Reply::Ok(v) => Some(json!({"jsonrpc": "2.0", "id": id, "result": v})),
        Reply::Err(code, message) => {
            Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
        }
        Reply::Nothing => None,
    }
}

/// While anything is subscribed, bump the counter and notify.
fn start_ticker(sh: Sh, notify: impl Fn(&Sh, Value) + Send + 'static) {
    let ms: u64 = std::env::var("MOCK_TICK_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(ms));
            let subs: Vec<String> = {
                let mut s = sh.lock().unwrap();
                if s.subscriptions.is_empty() {
                    continue;
                }
                s.counter += 1;
                s.subscriptions.iter().cloned().collect()
            };
            for uri in subs {
                notify(
                    &sh,
                    json!({"jsonrpc": "2.0", "method": "notifications/resources/updated", "params": {"uri": uri}}),
                );
            }
        }
    });
}

// ---------------------------------------------------------------------------
// stdio
// ---------------------------------------------------------------------------

fn write_stdout(v: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

struct StdioPeer<'a> {
    rx: &'a Receiver<String>,
    pending: &'a mut VecDeque<String>,
    next: u32,
}

impl Peer for StdioPeer<'_> {
    fn send(&mut self, v: Value) {
        write_stdout(&v);
    }
    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = format!("srv-{}", self.next);
        write_stdout(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let line = match self.rx.recv_timeout(Duration::from_secs(120)) {
                Ok(l) => l,
                Err(_) => std::process::exit(0),
            };
            let msg: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            if msg["id"] == json!(id) && msg.get("method").is_none() {
                return msg;
            }
            self.pending.push_back(line);
        }
    }
    fn sleep_listening(&mut self, d: Duration, id: &Value) -> bool {
        let end = Instant::now() + d;
        loop {
            let now = Instant::now();
            if now >= end {
                return true;
            }
            match self.rx.recv_timeout(end - now) {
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
                        self.pending.push_back(line);
                    }
                }
                Err(RecvTimeoutError::Timeout) => return true,
                Err(RecvTimeoutError::Disconnected) => std::process::exit(0),
            }
        }
    }
}

fn run_stdio(tasks_enabled: bool) {
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let sh: Sh = Arc::new(Mutex::new(Shared::default()));
    start_ticker(sh.clone(), |_, v| write_stdout(&v));
    let mut pending: VecDeque<String> = VecDeque::new();
    let mut next = 0u32;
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
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = msg.get("id").cloned() else {
            continue;
        }; // notification
        let mut peer = StdioPeer {
            rx: &rx,
            pending: &mut pending,
            next,
        };
        let r = dispatch(method, &params, &id, &mut peer, &sh, tasks_enabled);
        next = peer.next;
        if let Some(m) = reply_message(&id, r) {
            write_stdout(&m);
        }
    }
}

// ---------------------------------------------------------------------------
// Streamable HTTP
// ---------------------------------------------------------------------------

struct HttpReq {
    method: String,
    headers: HashMap<String, String>,
    body: String,
}

fn read_http(stream: &TcpStream) -> Option<HttpReq> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let method = line.split_whitespace().next()?.to_string();
    let mut headers = HashMap::new();
    loop {
        let mut l = String::new();
        reader.read_line(&mut l).ok()?;
        let l = l.trim_end().to_string();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).ok()?;
    Some(HttpReq {
        method,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn plain(stream: &mut TcpStream, status: &str) {
    let _ = stream.write_all(
        format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes(),
    );
}

fn sse_event(stream: &mut TcpStream, v: &Value) -> bool {
    stream
        .write_all(format!("event: message\ndata: {v}\n\n").as_bytes())
        .and_then(|_| stream.flush())
        .is_ok()
}

struct HttpPeer {
    stream: TcpStream,
    sh: Sh,
}

impl Peer for HttpPeer {
    fn send(&mut self, v: Value) {
        sse_event(&mut self.stream, &v);
    }
    fn ask(&mut self, method: &str, params: Value) -> Value {
        let (tx, rx) = std::sync::mpsc::channel();
        let id = {
            let mut s = self.sh.lock().unwrap();
            s.next_srv_id += 1;
            let id = format!("srv-{}", s.next_srv_id);
            s.pending_replies.insert(id.clone(), tx);
            id
        };
        sse_event(
            &mut self.stream,
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        );
        rx.recv_timeout(Duration::from_secs(120))
            .unwrap_or_else(|_| json!({"error": {"code": -1, "message": "no reply"}}))
    }
    fn sleep_listening(&mut self, d: Duration, id: &Value) -> bool {
        let end = Instant::now() + d;
        let key = id.to_string();
        while Instant::now() < end {
            if self.sh.lock().unwrap().cancelled.contains(&key) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }
}

fn handle_http(mut stream: TcpStream, sh: Sh, tasks_enabled: bool) {
    let Some(req) = read_http(&stream) else {
        return;
    };
    match req.method.as_str() {
        "GET" => {
            log("GET stream");
            if env_on("MOCK_NO_GET") {
                plain(&mut stream, "405 Method Not Allowed");
                return;
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.flush();
            sh.lock().unwrap().get_streams.push(stream);
        }
        "DELETE" => plain(&mut stream, "200 OK"),
        "POST" => {
            let msg: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let method = msg.get("method").and_then(Value::as_str).map(String::from);
            let id = msg.get("id").cloned().filter(|v| !v.is_null());
            match (method, id) {
                (None, Some(id)) => {
                    // A response to one of our requests.
                    let key = id
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| id.to_string());
                    if let Some(tx) = sh.lock().unwrap().pending_replies.remove(&key) {
                        let _ = tx.send(msg.clone());
                    }
                    plain(&mut stream, "202 Accepted");
                }
                (Some(m), None) => {
                    log(&m);
                    if m == "notifications/cancelled" {
                        log(&format!(
                            "notifications/cancelled requestId={} reason={}",
                            msg["params"]["requestId"], msg["params"]["reason"]
                        ));
                        sh.lock()
                            .unwrap()
                            .cancelled
                            .insert(msg["params"]["requestId"].to_string());
                    }
                    plain(&mut stream, "202 Accepted");
                }
                (Some(m), Some(id)) => {
                    log(&m);
                    if let Some(tok) = std::env::var("MOCK_HTTP_TOKEN")
                        .ok()
                        .filter(|t| !t.is_empty())
                    {
                        let ok = req.headers.get("authorization").map(String::as_str)
                            == Some(&format!("Bearer {tok}"));
                        if !ok {
                            plain(&mut stream, "401 Unauthorized");
                            return;
                        }
                    }
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nMcp-Session-Id: mock-session\r\nConnection: close\r\n\r\n",
                    );
                    let mut peer = HttpPeer {
                        stream: stream.try_clone().unwrap(),
                        sh: sh.clone(),
                    };
                    let params = msg.get("params").cloned().unwrap_or(Value::Null);
                    let r = dispatch(&m, &params, &id, &mut peer, &sh, tasks_enabled);
                    if let Some(out) = reply_message(&id, r) {
                        sse_event(&mut stream, &out);
                    }
                }
                (None, None) => plain(&mut stream, "400 Bad Request"),
            }
        }
        _ => plain(&mut stream, "405 Method Not Allowed"),
    }
}

fn run_http(tasks_enabled: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    println!("http://{}/mcp", listener.local_addr().unwrap());
    std::io::stdout().flush().unwrap();
    let sh: Sh = Arc::new(Mutex::new(Shared::default()));
    start_ticker(sh.clone(), |sh, v| {
        let mut s = sh.lock().unwrap();
        s.get_streams.retain_mut(|st| sse_event(st, &v));
    });
    // Exit when the parent closes our stdin (tests drop the handle).
    std::thread::spawn(|| {
        let mut buf = [0u8; 64];
        while let Ok(n) = std::io::stdin().read(&mut buf) {
            if n == 0 {
                std::process::exit(0);
            }
        }
        std::process::exit(0);
    });
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let sh = sh.clone();
        std::thread::spawn(move || handle_http(stream, sh, tasks_enabled));
    }
}

fn main() {
    let tasks_enabled = std::env::var("MOCK_NO_TASKS").map_or(true, |v| v.is_empty());
    if std::env::args().any(|a| a == "--http") {
        run_http(tasks_enabled);
    } else {
        run_stdio(tasks_enabled);
    }
}
