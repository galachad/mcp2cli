//! A small MCP client: JSON-RPC 2.0 over stdio or Streamable HTTP.

use crate::config::Target;
use anyhow::{Context, Result, anyhow, bail};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub const PROTOCOL_VERSION: &str = "2025-11-25";

/// Task statuses after which a task never changes again (MCP 2025-11-25 tasks utility).
pub const TASK_TERMINAL: [&str; 3] = ["completed", "failed", "cancelled"];

/// The server answered HTTP 401. Carries the `WWW-Authenticate` challenge so callers can start OAuth.
#[derive(Debug, Clone)]
pub struct AuthRequired {
    pub www_authenticate: Option<String>,
    pub message: String,
}

impl std::fmt::Display for AuthRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AuthRequired {}

pub struct Client {
    transport: Transport,
    next_id: u64,
    timeout: Duration,
    pub server_info: Value,
    pub capabilities: Value,
    pub protocol_version: String,
    /// The id of a request that was sent but whose response has not been read yet
    /// (set while a request is in flight, so a dropped request can be cancelled).
    pub inflight_request: Option<u64>,
    /// The remote task id of a task-augmented call that has not finished yet.
    pub current_task: Option<String>,
}

enum Transport {
    Stdio(Stdio),
    Http(Http),
}

struct Stdio {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

struct Http {
    client: reqwest::Client,
    url: String,
    headers: HeaderMap,
    session_id: Option<String>,
    protocol_version: Option<String>,
}

/// Incremental Server-Sent-Events parser; yields the `data` payload of each complete event.
#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
}

impl SseParser {
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buf
            .extend(chunk.iter().copied().filter(|b| *b != b'\r'));
        let mut events = Vec::new();
        while let Some(pos) = self.buf.windows(2).position(|w| w == b"\n\n") {
            let block: Vec<u8> = self.buf.drain(..pos + 2).collect();
            let text = String::from_utf8_lossy(&block);
            let mut data: Vec<&str> = Vec::new();
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("data:") {
                    data.push(rest.strip_prefix(' ').unwrap_or(rest));
                }
            }
            if !data.is_empty() {
                events.push(data.join("\n"));
            }
        }
        events
    }
}

enum Incoming {
    /// The response we are waiting for.
    Response(Value),
    /// Something else (notification, other response); nothing to do.
    Ignore,
    /// A server-to-client request we must answer.
    ServerRequest { id: Value, method: String },
}

fn classify(msg: &Value, want_id: u64) -> Incoming {
    let id = msg.get("id");
    let method = msg.get("method").and_then(Value::as_str);
    match (id, method) {
        (Some(id), Some(m)) => Incoming::ServerRequest {
            id: id.clone(),
            method: m.to_string(),
        },
        (Some(id), None) if id.as_u64() == Some(want_id) => Incoming::Response(msg.clone()),
        _ => Incoming::Ignore,
    }
}

fn reply_to_server_request(id: &Value, method: &str) -> Value {
    if method == "ping" {
        json!({"jsonrpc": "2.0", "id": id, "result": {}})
    } else {
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("mcp2cli does not support '{method}'")}})
    }
}

fn into_result(resp: Value) -> Result<Value> {
    if let Some(err) = resp.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        match err.get("data") {
            Some(d) => bail!("server error {code}: {msg} ({d})"),
            None => bail!("server error {code}: {msg}"),
        }
    }
    resp.get("result")
        .cloned()
        .ok_or_else(|| anyhow!("response has neither result nor error: {resp}"))
}

impl Client {
    /// Connect and perform the MCP `initialize` handshake.
    pub async fn connect(target: &Target, timeout: Duration) -> Result<Self> {
        let transport = match target {
            Target::Stdio { program, args, env } => {
                let mut cmd = Command::new(program);
                cmd.args(args)
                    .envs(env.iter().map(|(k, v)| (k, v)))
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::inherit())
                    .env_remove("MCP2CLI_JOB_DIR")
                    .kill_on_drop(true);
                let mut child = cmd
                    .spawn()
                    .with_context(|| format!("failed to start '{program}'"))?;
                let stdin = child.stdin.take().context("no stdin")?;
                let stdout = BufReader::new(child.stdout.take().context("no stdout")?);
                Transport::Stdio(Stdio {
                    child,
                    stdin,
                    stdout,
                })
            }
            Target::Http { url, headers, .. } => {
                let mut map = HeaderMap::new();
                for (k, v) in headers {
                    map.insert(
                        HeaderName::from_bytes(k.as_bytes())
                            .with_context(|| format!("bad header name '{k}'"))?,
                        HeaderValue::from_str(v)
                            .with_context(|| format!("bad value for header '{k}'"))?,
                    );
                }
                let client = reqwest::Client::builder()
                    .user_agent(concat!("mcp2cli/", env!("CARGO_PKG_VERSION")))
                    .build()?;
                Transport::Http(Http {
                    client,
                    url: url.clone(),
                    headers: map,
                    session_id: None,
                    protocol_version: None,
                })
            }
        };
        let mut c = Client {
            transport,
            next_id: 1,
            timeout,
            server_info: Value::Null,
            capabilities: Value::Null,
            protocol_version: String::new(),
            inflight_request: None,
            current_task: None,
        };
        c.initialize().await?;
        Ok(c)
    }

    async fn initialize(&mut self) -> Result<()> {
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "mcp2cli", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await
            .context("initialize failed")?;
        self.protocol_version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL_VERSION)
            .to_string();
        self.server_info = result.get("serverInfo").cloned().unwrap_or(Value::Null);
        self.capabilities = result.get("capabilities").cloned().unwrap_or(Value::Null);
        if let Transport::Http(h) = &mut self.transport {
            h.protocol_version = Some(self.protocol_version.clone());
        }
        self.notify("notifications/initialized", None).await
    }

    /// Send a request and wait for its response `result` (bounded by the client timeout).
    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let timeout = Some(self.timeout);
        self.request_with_timeout(method, params, timeout).await
    }

    /// Send a request and wait for its response `result`; `None` waits forever.
    pub async fn request_with_timeout(
        &mut self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.inflight_request = Some(id);
        let fut = async {
            match &mut self.transport {
                Transport::Stdio(s) => s.request(&msg, id).await,
                Transport::Http(h) => h.request(&msg, id).await,
            }
        };
        let resp = match timeout {
            Some(t) => tokio::time::timeout(t, fut).await.map_err(|_| {
                anyhow!("timed out after {}s waiting for '{method}'", t.as_secs())
            })??,
            None => fut.await?,
        };
        self.inflight_request = None;
        into_result(resp)
    }

    /// Whether the server accepts task-augmented `tools/call` requests.
    pub fn supports_tool_tasks(&self) -> bool {
        self.capabilities
            .pointer("/tasks/requests/tools/call")
            .is_some_and(|v| !v.is_null())
    }

    /// Whether the server implements `tasks/cancel`.
    pub fn supports_task_cancel(&self) -> bool {
        self.capabilities
            .pointer("/tasks/cancel")
            .is_some_and(|v| !v.is_null())
    }

    /// Call a tool as an MCP task: create it, poll `tasks/get` until it is terminal (or needs
    /// input), then fetch `tasks/result`. `on_update` sees every task object received.
    /// If the server answers with a plain result (it ignored the task field), that is returned.
    pub async fn call_tool_as_task(
        &mut self,
        mut params: Value,
        ttl_ms: Option<u64>,
        result_timeout: Option<Duration>,
        on_update: &mut dyn FnMut(&Value),
    ) -> Result<Value> {
        params["task"] = match ttl_ms {
            Some(t) => json!({"ttl": t}),
            None => json!({}),
        };
        let created = self.request("tools/call", params).await?;
        let Some(task) = created.get("task").filter(|t| t.is_object()).cloned() else {
            return Ok(created);
        };
        let task_id = task
            .get("taskId")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("server created a task without a taskId: {created}"))?
            .to_string();
        self.current_task = Some(task_id.clone());
        on_update(&task);
        let mut current = task;
        loop {
            let status = current
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("working");
            if TASK_TERMINAL.contains(&status) || status == "input_required" {
                break;
            }
            tokio::time::sleep(poll_interval(&current)).await;
            current = self
                .request("tasks/get", json!({"taskId": task_id}))
                .await
                .with_context(|| format!("polling task {task_id}"))?;
            on_update(&current);
        }
        let status = current
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let res = self
            .request_with_timeout("tasks/result", json!({"taskId": task_id}), result_timeout)
            .await;
        self.current_task = None;
        match res {
            Err(e) if status == "cancelled" => {
                Err(e.context(format!("task {task_id} was cancelled")))
            }
            Err(e) => Err(e.context(format!("fetching the result of task {task_id}"))),
            Ok(v) => Ok(v),
        }
    }
    pub async fn notify(&mut self, method: &str, params: Option<Value>) -> Result<()> {
        let mut msg = json!({"jsonrpc": "2.0", "method": method});
        if let Some(p) = params {
            msg["params"] = p;
        }
        match &mut self.transport {
            Transport::Stdio(s) => s.send(&msg).await,
            Transport::Http(h) => h.notify(&msg).await,
        }
    }

    /// Fetch every page of a `*/list` method and return the items under `key`.
    pub async fn list_all(&mut self, method: &str, key: &str) -> Result<Vec<Value>> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let res = self.request(method, params).await?;
            if let Some(Value::Array(page)) = res.get(key) {
                items.extend(page.iter().cloned());
            }
            match res.get("nextCursor").and_then(Value::as_str) {
                Some(c) if !c.is_empty() => cursor = Some(c.to_string()),
                _ => break,
            }
        }
        Ok(items)
    }

    pub async fn close(self) {
        match self.transport {
            Transport::Stdio(mut s) => {
                drop(s.stdin);
                // Give the server a moment to exit by itself, then kill it.
                if tokio::time::timeout(Duration::from_millis(500), s.child.wait())
                    .await
                    .is_err()
                {
                    let _ = s.child.kill().await;
                }
            }
            Transport::Http(h) => {
                if let Some(sid) = &h.session_id {
                    let mut req = h
                        .client
                        .delete(&h.url)
                        .headers(h.headers.clone())
                        .header("Mcp-Session-Id", sid);
                    if let Some(v) = &h.protocol_version {
                        req = req.header("MCP-Protocol-Version", v);
                    }
                    let _ = tokio::time::timeout(Duration::from_secs(3), req.send()).await;
                }
            }
        }
    }
}

impl Stdio {
    async fn send(&mut self, msg: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(msg)?;
        line.push(b'\n');
        self.stdin
            .write_all(&line)
            .await
            .context("server closed its stdin (did it crash?)")?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn request(&mut self, msg: &Value, id: u64) -> Result<Value> {
        self.send(msg).await?;
        let mut line = String::new();
        loop {
            line.clear();
            if self.stdout.read_line(&mut line).await? == 0 {
                bail!("server closed the connection before responding");
            }
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            // Servers must not write non-protocol data to stdout, but some do; skip it.
            let Ok(value) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            let items = match value {
                Value::Array(a) => a,
                v => vec![v],
            };
            let mut found = None;
            for m in items {
                match classify(&m, id) {
                    Incoming::Response(r) => found = Some(r),
                    Incoming::ServerRequest { id, method } => {
                        self.send(&reply_to_server_request(&id, &method)).await?;
                    }
                    Incoming::Ignore => {}
                }
            }
            if let Some(r) = found {
                return Ok(r);
            }
        }
    }
}

impl Http {
    fn builder(&self) -> reqwest::RequestBuilder {
        let mut req = self
            .client
            .post(&self.url)
            .headers(self.headers.clone())
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json");
        if let Some(sid) = &self.session_id {
            req = req.header("Mcp-Session-Id", sid);
        }
        if let Some(v) = &self.protocol_version {
            req = req.header("MCP-Protocol-Version", v);
        }
        req
    }

    async fn check(resp: reqwest::Response) -> Result<reqwest::Response> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let www_authenticate = resp
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .map(String::from);
        let body = resp.text().await.unwrap_or_default();
        let body: String = body.chars().take(500).collect();
        match status.as_u16() {
            401 => Err(AuthRequired {
                www_authenticate,
                message: format!(
                    "HTTP {status}: authentication required (run `mcp2cli auth login`, or pass --header 'Authorization: Bearer …'). {body}"
                ),
            }
            .into()),
            403 => bail!(
                "HTTP {status}: access denied (check your credentials and scopes). {body}"
            ),
            _ => bail!("HTTP {status}: {body}"),
        }
    }

    async fn notify(&mut self, msg: &Value) -> Result<()> {
        let resp = self
            .builder()
            .json(msg)
            .send()
            .await
            .context("HTTP request failed")?;
        Self::check(resp).await?;
        Ok(())
    }

    async fn request(&mut self, msg: &Value, id: u64) -> Result<Value> {
        let resp = self
            .builder()
            .json(msg)
            .send()
            .await
            .context("HTTP request failed")?;
        let resp = Self::check(resp).await?;
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            self.session_id = Some(sid.to_string());
        }
        let is_sse = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));

        if !is_sse {
            let body = resp.text().await?;
            let value: Value = serde_json::from_str(&body).with_context(|| {
                format!(
                    "server returned invalid JSON: {}",
                    body.chars().take(200).collect::<String>()
                )
            })?;
            let items = match value {
                Value::Array(a) => a,
                v => vec![v],
            };
            for m in items {
                if let Incoming::Response(r) = classify(&m, id) {
                    return Ok(r);
                }
            }
            bail!("server response did not contain a reply to request {id}");
        }

        let mut resp = resp;
        let mut parser = SseParser::default();
        while let Some(chunk) = resp.chunk().await.context("error reading event stream")? {
            for data in parser.feed(&chunk) {
                let Ok(m) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                match classify(&m, id) {
                    Incoming::Response(r) => return Ok(r),
                    Incoming::ServerRequest { id, method } => {
                        let reply = reply_to_server_request(&id, &method);
                        // Best effort: answer on a separate POST.
                        let _ = self.builder().json(&reply).send().await;
                    }
                    Incoming::Ignore => {}
                }
            }
        }
        bail!("event stream ended without a response to request {id}")
    }
}

/// How long to wait before the next `tasks/get`: the server's `pollInterval`, clamped.
pub fn poll_interval(task: &Value) -> Duration {
    let ms = task
        .get("pollInterval")
        .and_then(Value::as_u64)
        .unwrap_or(1000);
    Duration::from_millis(ms.clamp(50, 30_000))
}

/// A tool's `execution.taskSupport`: `required`, `optional` or `forbidden` (the default).
pub fn tool_task_support(tool: &Value) -> &str {
    tool.pointer("/execution/taskSupport")
        .and_then(Value::as_str)
        .unwrap_or("forbidden")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_helpers() {
        assert_eq!(poll_interval(&json!({})), Duration::from_millis(1000));
        assert_eq!(
            poll_interval(&json!({"pollInterval": 5})),
            Duration::from_millis(50)
        );
        assert_eq!(
            poll_interval(&json!({"pollInterval": 2500})),
            Duration::from_millis(2500)
        );
        assert_eq!(tool_task_support(&json!({"name": "x"})), "forbidden");
        assert_eq!(
            tool_task_support(&json!({"execution": {"taskSupport": "required"}})),
            "required"
        );
    }

    #[test]
    fn sse_parser_handles_split_chunks_and_crlf() {
        let mut p = SseParser::default();
        assert!(p.feed(b"event: message\r\ndata: {\"a\"").is_empty());
        let ev = p.feed(b":1}\r\n\r\ndata: x\ndata: y\n\n: comment\n\n");
        assert_eq!(ev, vec![r#"{"a":1}"#.to_string(), "x\ny".to_string()]);
    }

    #[test]
    fn classify_messages() {
        let resp = json!({"jsonrpc":"2.0","id":3,"result":{}});
        assert!(matches!(classify(&resp, 3), Incoming::Response(_)));
        assert!(matches!(classify(&resp, 4), Incoming::Ignore));
        let note = json!({"jsonrpc":"2.0","method":"notifications/progress"});
        assert!(matches!(classify(&note, 1), Incoming::Ignore));
        let req = json!({"jsonrpc":"2.0","id":0,"method":"ping"});
        assert!(matches!(classify(&req, 0), Incoming::ServerRequest { .. }));
    }

    #[test]
    fn rpc_errors_are_surfaced() {
        let err = into_result(json!({"id":1,"error":{"code":-32602,"message":"bad params"}}))
            .unwrap_err();
        assert!(err.to_string().contains("-32602"));
        assert!(err.to_string().contains("bad params"));
        assert_eq!(
            into_result(json!({"id":1,"result":{"ok":true}})).unwrap(),
            json!({"ok":true})
        );
    }

    #[test]
    fn server_request_replies() {
        assert_eq!(
            reply_to_server_request(&json!(7), "ping")["result"],
            json!({})
        );
        assert_eq!(
            reply_to_server_request(&json!(7), "sampling/createMessage")["error"]["code"],
            json!(-32601)
        );
    }
}
