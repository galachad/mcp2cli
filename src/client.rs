//! A small MCP client: JSON-RPC 2.0 over stdio or Streamable HTTP.

use crate::config::Target;
use crate::serverreq::Hooks;
use anyhow::{Context, Result, anyhow, bail};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use std::collections::{BTreeSet, VecDeque};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::mpsc;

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

/// The server answered HTTP 403 with `error="insufficient_scope"` (step-up authorization).
#[derive(Debug, Clone)]
pub struct InsufficientScope {
    /// Scopes the server says are needed (`scope` parameter of the challenge), if any.
    pub scope: Option<String>,
    pub www_authenticate: String,
    pub message: String,
}

impl std::fmt::Display for InsufficientScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for InsufficientScope {}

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
    /// Client-side features (elicitation, sampling, roots) and what the server told us.
    pub session: Session,
}

/// Everything that happens "around" requests: answering server-initiated requests and
/// remembering notifications.
pub struct Session {
    pub hooks: Hooks,
    /// `tools`, `resources`, `prompts` for each `notifications/*/list_changed` seen.
    pub list_changed: BTreeSet<String>,
    /// `params` of `notifications/resources/updated` not consumed yet.
    pub updates: VecDeque<Value>,
}

impl Session {
    fn new(hooks: Hooks) -> Self {
        Session {
            hooks,
            list_changed: BTreeSet::new(),
            updates: VecDeque::new(),
        }
    }

    fn on_notification(&mut self, msg: &Value) {
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        match method {
            "notifications/tools/list_changed" => {
                self.list_changed.insert("tools".into());
            }
            "notifications/resources/list_changed" => {
                self.list_changed.insert("resources".into());
            }
            "notifications/prompts/list_changed" => {
                self.list_changed.insert("prompts".into());
            }
            "notifications/resources/updated" => {
                self.updates
                    .push_back(msg.get("params").cloned().unwrap_or(Value::Null));
            }
            "notifications/elicitation/complete" => {
                let id = msg
                    .pointer("/params/elicitationId")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                eprintln!("note: the server reports that elicitation {id} is complete");
            }
            _ => {}
        }
    }

    /// Answer one server-to-client request; returns the JSON-RPC response to send back and
    /// how long answering took (time spent waiting for the user does not count as a timeout).
    async fn answer(&mut self, id: &Value, method: &str, params: &Value) -> (Value, Duration) {
        let started = Instant::now();
        let reply = match self.hooks.handle(method, params).await {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, message)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            }
        };
        (reply, started.elapsed())
    }
}

enum Transport {
    Stdio(Stdio),
    Http(Http),
}

struct Stdio {
    child: Child,
    stdin: ChildStdin,
    /// Lines read from the server's stdout by a background task (closed on EOF).
    rx: mpsc::UnboundedReceiver<String>,
}

struct Http {
    client: reqwest::Client,
    url: String,
    headers: HeaderMap,
    session_id: Option<String>,
    protocol_version: Option<String>,
    /// Messages from the standalone GET event stream, once opened.
    stream_rx: Option<mpsc::UnboundedReceiver<Value>>,
}

/// A request deadline that can be pushed back while the user answers a server request.
struct Deadline {
    end: Option<Instant>,
    method: String,
    limit: Option<Duration>,
}

impl Deadline {
    fn new(method: &str, limit: Option<Duration>) -> Self {
        Deadline {
            end: limit.map(|l| Instant::now() + l),
            method: method.to_string(),
            limit,
        }
    }

    fn extend(&mut self, by: Duration) {
        if let Some(e) = &mut self.end {
            *e += by;
        }
    }

    async fn run<F: std::future::Future>(&self, fut: F) -> Result<F::Output> {
        match self.end {
            None => Ok(fut.await),
            Some(end) => {
                let left = end.saturating_duration_since(Instant::now());
                tokio::time::timeout(left, fut).await.map_err(|_| {
                    anyhow!(
                        "timed out after {}s waiting for '{}'",
                        self.limit.map(|l| l.as_secs()).unwrap_or(0),
                        self.method
                    )
                })
            }
        }
    }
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
    /// A notification (or a response to something else).
    Notification(Value),
    /// A server-to-client request we must answer.
    ServerRequest {
        id: Value,
        method: String,
        params: Value,
    },
}

fn classify(msg: &Value, want_id: Option<u64>) -> Incoming {
    let id = msg.get("id");
    let method = msg.get("method").and_then(Value::as_str);
    match (id, method) {
        (Some(id), Some(m)) if !id.is_null() => Incoming::ServerRequest {
            id: id.clone(),
            method: m.to_string(),
            params: msg.get("params").cloned().unwrap_or(Value::Null),
        },
        (Some(id), None) if want_id.is_some() && id.as_u64() == want_id => {
            Incoming::Response(msg.clone())
        }
        _ => Incoming::Notification(msg.clone()),
    }
}

/// Split a decoded JSON-RPC payload (single message or batch) into messages.
fn messages(value: Value) -> Vec<Value> {
    match value {
        Value::Array(a) => a,
        v => vec![v],
    }
}

/// MCP 2025-11-25 `URLElicitationRequiredError`.
const URL_ELICITATION_REQUIRED: i64 = -32042;

/// Readable text for a `-32042` error: the URLs to open before retrying.
fn url_elicitation_required(msg: &str, data: Option<&Value>) -> Option<String> {
    let items = data?.get("elicitations")?.as_array()?;
    let mut out = format!("the server needs you to open a web page first: {msg}");
    for e in items {
        let url = e.get("url").and_then(Value::as_str)?;
        out.push_str(&format!("\n  open: {url}"));
        if let Some(m) = e.get("message").and_then(Value::as_str) {
            out.push_str(&format!("\n        ({m})"));
        }
    }
    out.push_str("\n  hint: complete it in a browser, then run the same command again");
    Some(out)
}

fn into_result(resp: Value) -> Result<Value> {
    if let Some(err) = resp.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        if code == URL_ELICITATION_REQUIRED {
            if let Some(text) = url_elicitation_required(msg, err.get("data")) {
                bail!("{text}");
            }
        }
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
    pub async fn connect(target: &Target, timeout: Duration, hooks: Hooks) -> Result<Self> {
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
                let (tx, rx) = mpsc::unbounded_channel();
                tokio::spawn(async move {
                    let mut lines = stdout.lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                });
                Transport::Stdio(Stdio { child, stdin, rx })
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
                let client = crate::tls::build_client(|b| {
                    b.user_agent(concat!("mcp2cli/", env!("CARGO_PKG_VERSION")))
                })?;
                Transport::Http(Http {
                    client,
                    url: url.clone(),
                    headers: map,
                    session_id: None,
                    protocol_version: None,
                    stream_rx: None,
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
            session: Session::new(hooks),
        };
        c.initialize().await?;
        Ok(c)
    }

    async fn initialize(&mut self) -> Result<()> {
        let caps = self.session.hooks.capabilities();
        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": caps,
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
        let name = self
            .server_info
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("the server")
            .to_string();
        self.session.hooks.server_name = name;
        self.notify("notifications/initialized", None).await
    }

    /// Send a request and wait for its response `result` (bounded by the client timeout).
    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let timeout = Some(self.timeout);
        self.request_with_timeout(method, params, timeout).await
    }

    /// Send a request and wait for its response `result`; `None` waits forever.
    /// Time spent answering server requests (e.g. the user filling in an elicitation form)
    /// does not count against the timeout.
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
        let mut deadline = Deadline::new(method, timeout);
        let resp = match &mut self.transport {
            Transport::Stdio(s) => {
                s.request(&msg, id, &mut self.session, &mut deadline)
                    .await?
            }
            Transport::Http(h) => {
                h.request(&msg, id, &mut self.session, &mut deadline)
                    .await?
            }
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

    /// Whether the server supports `resources/subscribe`.
    pub fn supports_subscribe(&self) -> bool {
        self.capabilities.pointer("/resources/subscribe") == Some(&Value::Bool(true))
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

    /// Open the channel for server-initiated messages outside of requests. Stdio servers
    /// always have one; for HTTP this opens the optional GET event stream. Returns false if
    /// the server does not offer one (HTTP 405).
    pub async fn open_server_stream(&mut self) -> Result<bool> {
        match &mut self.transport {
            Transport::Stdio(_) => Ok(true),
            Transport::Http(h) => h.open_stream().await,
        }
    }

    /// Wait up to `wait` for the next notification from the server, answering any server
    /// requests that arrive meanwhile. `Ok(None)` on timeout.
    pub async fn next_notification(&mut self, wait: Duration) -> Result<Option<Value>> {
        let end = Instant::now() + wait;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let msg = match &mut self.transport {
                Transport::Stdio(s) => match tokio::time::timeout(left, s.rx.recv()).await {
                    Err(_) => return Ok(None),
                    Ok(None) => bail!("the server closed the connection"),
                    Ok(Some(line)) => match serde_json::from_str::<Value>(line.trim()) {
                        Ok(v) => v,
                        Err(_) => continue,
                    },
                },
                Transport::Http(h) => {
                    let Some(rx) = h.stream_rx.as_mut() else {
                        tokio::time::sleep(left).await;
                        return Ok(None);
                    };
                    match tokio::time::timeout(left, rx.recv()).await {
                        Err(_) => return Ok(None),
                        Ok(None) => bail!("the server closed its event stream"),
                        Ok(Some(v)) => v,
                    }
                }
            };
            for m in messages(msg) {
                match classify(&m, None) {
                    Incoming::ServerRequest { id, method, params } => {
                        let (reply, _) = self.session.answer(&id, &method, &params).await;
                        match &mut self.transport {
                            Transport::Stdio(s) => s.send(&reply).await?,
                            Transport::Http(h) => {
                                let _ = h.builder().json(&reply).send().await;
                            }
                        }
                    }
                    Incoming::Notification(n) | Incoming::Response(n) => {
                        if n.get("method").is_some() {
                            self.session.on_notification(&n);
                            return Ok(Some(n));
                        }
                    }
                }
            }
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

    async fn request(
        &mut self,
        msg: &Value,
        id: u64,
        session: &mut Session,
        deadline: &mut Deadline,
    ) -> Result<Value> {
        self.send(msg).await?;
        loop {
            let Some(line) = deadline.run(self.rx.recv()).await? else {
                bail!("server closed the connection before responding");
            };
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            // Servers must not write non-protocol data to stdout, but some do; skip it.
            let Ok(value) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            let mut found = None;
            for m in messages(value) {
                match classify(&m, Some(id)) {
                    Incoming::Response(r) => found = Some(r),
                    Incoming::ServerRequest { id, method, params } => {
                        let (reply, took) = session.answer(&id, &method, &params).await;
                        deadline.extend(took);
                        self.send(&reply).await?;
                    }
                    Incoming::Notification(n) => session.on_notification(&n),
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
            403 => {
                let params = www_authenticate
                    .as_deref()
                    .map(crate::oauth::parse_www_authenticate)
                    .unwrap_or_default();
                if params.get("error").map(String::as_str) == Some("insufficient_scope") {
                    let scope = params.get("scope").cloned();
                    return Err(InsufficientScope {
                        message: format!(
                            "HTTP {status}: the token lacks a required scope{}",
                            scope
                                .as_deref()
                                .map(|s| format!(" (the server asks for: {s})"))
                                .unwrap_or_default()
                        ),
                        scope,
                        www_authenticate: www_authenticate.unwrap_or_default(),
                    }
                    .into());
                }
                bail!("HTTP {status}: access denied (check your credentials and scopes). {body}")
            }
            _ => bail!("HTTP {status}: {body}"),
        }
    }

    async fn notify(&mut self, msg: &Value) -> Result<()> {
        let resp = self
            .builder()
            .json(msg)
            .send()
            .await
            .map_err(crate::tls::annotate_tls_error)
            .context("HTTP request failed")?;
        Self::check(resp).await?;
        Ok(())
    }

    async fn request(
        &mut self,
        msg: &Value,
        id: u64,
        session: &mut Session,
        deadline: &mut Deadline,
    ) -> Result<Value> {
        let resp = deadline
            .run(self.builder().json(msg).send())
            .await?
            .map_err(crate::tls::annotate_tls_error)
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
            let body = deadline.run(resp.text()).await??;
            let value: Value = serde_json::from_str(&body).with_context(|| {
                format!(
                    "server returned invalid JSON: {}",
                    body.chars().take(200).collect::<String>()
                )
            })?;
            let mut found = None;
            for m in messages(value) {
                match classify(&m, Some(id)) {
                    Incoming::Response(r) => found = Some(r),
                    Incoming::Notification(n) => session.on_notification(&n),
                    Incoming::ServerRequest { .. } => {}
                }
            }
            return found
                .ok_or_else(|| anyhow!("server response did not contain a reply to request {id}"));
        }

        let mut resp = resp;
        let mut parser = SseParser::default();
        while let Some(chunk) = deadline
            .run(resp.chunk())
            .await?
            .context("error reading event stream")?
        {
            for data in parser.feed(&chunk) {
                let Ok(v) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                for m in messages(v) {
                    match classify(&m, Some(id)) {
                        Incoming::Response(r) => return Ok(r),
                        Incoming::ServerRequest { id, method, params } => {
                            let (reply, took) = session.answer(&id, &method, &params).await;
                            deadline.extend(took);
                            // The answer goes back on a separate POST.
                            match self.builder().json(&reply).send().await {
                                Ok(r) => {
                                    if let Err(e) = Self::check(r).await {
                                        eprintln!("warning: could not answer '{method}': {e:#}");
                                    }
                                }
                                Err(e) => eprintln!("warning: could not answer '{method}': {e}"),
                            }
                        }
                        Incoming::Notification(n) => session.on_notification(&n),
                    }
                }
            }
        }
        bail!("event stream ended without a response to request {id}")
    }

    /// Open the standalone GET event stream (server-initiated messages).
    async fn open_stream(&mut self) -> Result<bool> {
        if self.stream_rx.is_some() {
            return Ok(true);
        }
        let mut req = self
            .client
            .get(&self.url)
            .headers(self.headers.clone())
            .header("Accept", "text/event-stream");
        if let Some(sid) = &self.session_id {
            req = req.header("Mcp-Session-Id", sid);
        }
        if let Some(v) = &self.protocol_version {
            req = req.header("MCP-Protocol-Version", v);
        }
        let resp = tokio::time::timeout(Duration::from_secs(30), req.send())
            .await
            .map_err(|_| anyhow!("timed out opening the server's event stream"))?
            .map_err(crate::tls::annotate_tls_error)
            .context("HTTP request failed")?;
        if resp.status().as_u16() == 405 {
            return Ok(false);
        }
        let mut resp = Self::check(resp).await?;
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut parser = SseParser::default();
            while let Ok(Some(chunk)) = resp.chunk().await {
                for data in parser.feed(&chunk) {
                    if let Ok(v) = serde_json::from_str::<Value>(&data) {
                        if tx.send(v).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        self.stream_rx = Some(rx);
        Ok(true)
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
    #[test]
    fn url_elicitation_required_is_readable() {
        let resp = serde_json::json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32042, "message": "Needs auth",
            "data": {"elicitations": [{"mode": "url", "url": "https://x.example/a", "message": "Open it", "elicitationId": "e1"}]}}});
        let e = into_result(resp).unwrap_err().to_string();
        assert!(e.contains("open: https://x.example/a"), "{e}");
        assert!(e.contains("run the same command again"), "{e}");
    }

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
        assert!(matches!(classify(&resp, Some(3)), Incoming::Response(_)));
        assert!(matches!(
            classify(&resp, Some(4)),
            Incoming::Notification(_)
        ));
        let note = json!({"jsonrpc":"2.0","method":"notifications/progress"});
        assert!(matches!(
            classify(&note, Some(1)),
            Incoming::Notification(_)
        ));
        let req = json!({"jsonrpc":"2.0","id":0,"method":"ping"});
        assert!(matches!(
            classify(&req, Some(0)),
            Incoming::ServerRequest { .. }
        ));
        assert!(matches!(
            classify(&req, None),
            Incoming::ServerRequest { .. }
        ));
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
}
