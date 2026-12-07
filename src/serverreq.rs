//! Answers to server-initiated requests: elicitation (form and URL mode), sampling via an
//! external command, and roots.
//!
//! Capabilities are only advertised when mcp2cli can actually answer them:
//! * `elicitation` when the session is interactive or answers were supplied (`--elicit-json`);
//! * `sampling` when a sampling command is configured (`--sampling-cmd` / `sampling.command`);
//! * `roots` when roots are configured (`--root` / `roots = [...]`).
//!
//! If a server sends a request anyway, it gets a clean refusal (elicitation: `decline`).

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::io::{BufRead, IsTerminal, Write};
use std::time::Duration;

/// JSON-RPC error code for "the user rejected the request" (used by the sampling spec).
pub const USER_REJECTED: i64 = -1;
const METHOD_NOT_FOUND: i64 = -32601;
const INTERNAL_ERROR: i64 = -32603;
/// How long an external sampling command may run.
pub const SAMPLING_TIMEOUT: Duration = Duration::from_secs(300);

/// Pre-supplied elicitation answers (`--elicit-json`).
#[derive(Clone, Debug, Default)]
pub struct Answers {
    /// Responses consumed in order (from a JSON array).
    queue: VecDeque<Value>,
    /// Response used for every request (from a JSON object), after the queue is empty.
    every: Option<Value>,
}

impl Answers {
    /// Parse the `--elicit-json` document: an object (used for every request) or an array of
    /// objects (one per request, in order). Each object is either a full response
    /// (`{"action": "accept", "content": {...}}`, `{"action": "decline"}`) or just the content.
    pub fn parse(text: &str) -> Result<Self> {
        let v: Value = serde_json::from_str(text).context("--elicit-json is not valid JSON")?;
        match v {
            Value::Object(_) => Ok(Answers {
                queue: VecDeque::new(),
                every: Some(v),
            }),
            Value::Array(a) => {
                if let Some(bad) = a.iter().find(|x| !x.is_object()) {
                    bail!("--elicit-json array items must be objects, got {bad}");
                }
                Ok(Answers {
                    queue: a.into(),
                    every: None,
                })
            }
            _ => bail!("--elicit-json must be a JSON object or an array of objects"),
        }
    }

    /// Load from inline JSON (starts with `{` or `[`), `-` (stdin) or a file path.
    pub fn load(src: &str) -> Result<Self> {
        let t = src.trim_start();
        if t.starts_with('{') || t.starts_with('[') {
            return Self::parse(src);
        }
        let text = if src == "-" {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)
                .context("reading --elicit-json from stdin")?;
            s
        } else {
            std::fs::read_to_string(src)
                .with_context(|| format!("cannot read --elicit-json file {src}"))?
        };
        Self::parse(&text)
    }

    fn next(&mut self) -> Option<Value> {
        self.queue.pop_front().or_else(|| self.every.clone())
    }
}

/// External command that answers `sampling/createMessage`.
#[derive(Clone, Debug)]
pub struct Sampler {
    pub command: String,
    /// `None`: ask before running the command when interactive, run it unattended otherwise.
    /// `Some(true)`: always ask; reject the request when not interactive.
    /// `Some(false)`: never ask.
    pub confirm: Option<bool>,
}

/// Client-side features for one connection.
#[derive(Clone, Debug, Default)]
pub struct Hooks {
    /// May we prompt the user on the terminal?
    pub interactive: bool,
    pub answers: Option<Answers>,
    pub sampler: Option<Sampler>,
    /// `file://` URIs offered via `roots/list`.
    pub roots: Vec<String>,
    /// Shown in prompts ("<server> asks …"); set after initialize.
    pub server_name: String,
}

impl Hooks {
    /// The `capabilities` object sent in `initialize`.
    pub fn capabilities(&self) -> Value {
        let mut caps = Map::new();
        // Elicitation can always be answered: by prompting, from --elicit-json, or by declining
        // with a note that says how to answer in scripts. Advertising it keeps tools that servers
        // only list for elicitation-capable clients visible to agents too.
        caps.insert("elicitation".into(), json!({"form": {}, "url": {}}));
        if self.sampler.is_some() {
            caps.insert("sampling".into(), json!({}));
        }
        if !self.roots.is_empty() {
            caps.insert("roots".into(), json!({"listChanged": false}));
        }
        Value::Object(caps)
    }

    /// Capabilities that may change what a server lists (sampling, roots), for the list cache key.
    pub fn cache_variant(&self) -> String {
        let mut v = Vec::new();
        if !self.roots.is_empty() {
            v.push("roots");
        }
        if self.sampler.is_some() {
            v.push("sampling");
        }
        v.join(",")
    }

    /// Answer a server request: `Ok(result)` or `Err((code, message))`.
    pub async fn handle(&mut self, method: &str, params: &Value) -> Result<Value, (i64, String)> {
        match method {
            "ping" => Ok(json!({})),
            "elicitation/create" => Ok(self.elicit(params).await),
            "sampling/createMessage" => self.sample(params).await,
            "roots/list" if !self.roots.is_empty() => Ok(json!({
                "roots": self.roots.iter().map(|u| {
                    let name = u.trim_end_matches('/').rsplit('/').next().unwrap_or(u);
                    json!({"uri": u, "name": name})
                }).collect::<Vec<_>>()
            })),
            "roots/list" => Err((
                METHOD_NOT_FOUND,
                "mcp2cli has no roots configured (use --root DIR or `roots = [...]`)".into(),
            )),
            other => Err((
                METHOD_NOT_FOUND,
                format!("mcp2cli does not support '{other}'"),
            )),
        }
    }

    async fn elicit(&mut self, params: &Value) -> Value {
        let mode = params.get("mode").and_then(Value::as_str).unwrap_or("form");
        let message = params
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let server = self.server_name.clone();
        if mode != "form" && mode != "url" {
            eprintln!("note: {server} sent an elicitation in unknown mode '{mode}'; declined");
            return json!({"action": "decline"});
        }
        // Scripted answers first.
        if let Some(ans) = self.answers.as_mut().and_then(Answers::next) {
            return match scripted_response(mode, params, &ans) {
                Ok(v) => v,
                Err(e) if self.interactive && mode == "form" => {
                    eprintln!("note: --elicit-json answer not usable ({e:#}); asking instead");
                    self.prompt(mode, params).await
                }
                Err(e) => {
                    eprintln!(
                        "note: {server} asked: {message:?}; the --elicit-json answer is not usable ({e:#}), so it was declined"
                    );
                    json!({"action": "decline"})
                }
            };
        }
        if !self.interactive {
            let extra = match (mode, params.get("url").and_then(Value::as_str)) {
                ("url", Some(u)) => format!(" (URL: {u})"),
                _ => String::new(),
            };
            eprintln!(
                "note: {server} asked for input: {message:?}{extra}; declined because mcp2cli is not interactive (answer in scripts with --elicit-json)"
            );
            return json!({"action": "decline"});
        }
        self.prompt(mode, params).await
    }

    async fn prompt(&self, mode: &str, params: &Value) -> Value {
        let params = params.clone();
        let mode = mode.to_string();
        let server = self.server_name.clone();
        let res = tokio::task::spawn_blocking(move || {
            let mut io = TermIo::new();
            if mode == "url" {
                prompt_url(&server, &params, &mut io)
            } else {
                prompt_form(&server, &params, &mut io)
            }
        })
        .await;
        match res {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                eprintln!("note: elicitation cancelled: {e:#}");
                json!({"action": "cancel"})
            }
            Err(_) => json!({"action": "cancel"}),
        }
    }

    async fn sample(&self, params: &Value) -> Result<Value, (i64, String)> {
        let Some(s) = &self.sampler else {
            return Err((
                METHOD_NOT_FOUND,
                "sampling is not available: mcp2cli has no LLM; configure `sampling = { command = \"...\" }` or pass --sampling-cmd".into(),
            ));
        };
        if s.confirm == Some(true) && !self.interactive {
            eprintln!(
                "note: {} asked for an LLM completion (sampling); rejected because `confirm = true` needs an interactive terminal",
                self.server_name
            );
            return Err((USER_REJECTED, "User rejected sampling request".into()));
        }
        if self.interactive && s.confirm != Some(false) {
            let summary = sampling_summary(params);
            let server = self.server_name.clone();
            let cmd = s.command.clone();
            let ok = tokio::task::spawn_blocking(move || {
                let mut io = TermIo::new();
                io.say(&format!(
                    "{server} requests an LLM completion (sampling):\n{summary}"
                ));
                matches!(
                    io.line(&format!("Run `{cmd}` to answer it? [y/N] ")),
                    Some(a) if a.trim().eq_ignore_ascii_case("y") || a.trim().eq_ignore_ascii_case("yes")
                )
            })
            .await
            .unwrap_or(false);
            if !ok {
                return Err((USER_REJECTED, "User rejected sampling request".into()));
            }
        }
        run_sampler(&s.command, params, &self.server_name)
            .await
            .map_err(|e| (INTERNAL_ERROR, format!("sampling command failed: {e:#}")))
    }
}

fn sampling_summary(params: &Value) -> String {
    let msgs = params
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = format!("  messages: {}", msgs.len());
    if let Some(m) = params.get("maxTokens") {
        out.push_str(&format!(", maxTokens: {m}"));
    }
    if let Some(sp) = params.get("systemPrompt").and_then(Value::as_str) {
        out.push_str(&format!("\n  system: {}", preview(sp)));
    }
    if let Some(last) = msgs.last() {
        let text = last
            .pointer("/content/text")
            .and_then(Value::as_str)
            .unwrap_or("[non-text content]");
        out.push_str(&format!("\n  last message: {}", preview(text)));
    }
    out
}

fn preview(s: &str) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > 200 {
        one.chars().take(199).collect::<String>() + "…"
    } else {
        one
    }
}

/// Run the sampling command: request params as JSON on stdin, result on stdout.
/// A JSON object is used as the `CreateMessageResult` (missing `role`/`model` filled in);
/// anything else is treated as plain text.
pub async fn run_sampler(command: &str, params: &Value, server: &str) -> Result<Value> {
    let words = shell_words::split(command).context("cannot parse the sampling command")?;
    let (prog, args) = words
        .split_first()
        .ok_or_else(|| anyhow!("the sampling command is empty"))?;
    let mut child = tokio::process::Command::new(prog)
        .args(args)
        .env("MCP2CLI_SAMPLING_SERVER", server)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("cannot start '{prog}'"))?;
    let input = serde_json::to_vec(params)?;
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        stdin.write_all(&input).await.ok();
        drop(stdin);
    }
    let out = tokio::time::timeout(SAMPLING_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("timed out after {}s", SAMPLING_TIMEOUT.as_secs()))??;
    if !out.status.success() {
        bail!("'{prog}' exited with {}", out.status);
    }
    Ok(sampling_result(&String::from_utf8_lossy(&out.stdout)))
}

pub fn sampling_result(stdout: &str) -> Value {
    match serde_json::from_str::<Value>(stdout.trim()) {
        Ok(Value::Object(mut m)) if m.contains_key("content") => {
            m.entry("role").or_insert_with(|| json!("assistant"));
            m.entry("model").or_insert_with(|| json!("external"));
            Value::Object(m)
        }
        _ => json!({
            "role": "assistant",
            "content": {"type": "text", "text": stdout.trim_end()},
            "model": "external",
            "stopReason": "endTurn"
        }),
    }
}

// ---------------------------------------------------------------------------
// elicitation: schema handling
// ---------------------------------------------------------------------------

/// Field order: required fields first (in their listed order), then the rest in schema order.
pub fn field_order(schema: &Value) -> Vec<String> {
    let props = schema
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut out: Vec<String> = required(schema)
        .into_iter()
        .filter(|r| props.contains_key(r))
        .collect();
    for k in props.keys() {
        if !out.contains(k) {
            out.push(k.clone());
        }
    }
    out
}

fn required(schema: &Value) -> Vec<String> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a field looks like a secret: never echoed, read without echo.
pub fn is_sensitive(name: &str, prop: &Value) -> bool {
    let fmt = prop.get("format").and_then(Value::as_str).unwrap_or("");
    let hay = format!(
        "{} {} {}",
        name,
        prop.get("title").and_then(Value::as_str).unwrap_or(""),
        fmt
    )
    .to_ascii_lowercase();
    fmt.eq_ignore_ascii_case("password")
        || prop.get("writeOnly") == Some(&Value::Bool(true))
        || [
            "password", "passwd", "secret", "token", "api_key", "apikey", "api key",
        ]
        .iter()
        .any(|w| hay.contains(w))
}

/// Allowed values of an enum field (`enum` or `oneOf`/`anyOf` with `const`), with labels.
pub fn enum_options(prop: &Value) -> Option<Vec<(String, String)>> {
    if let Some(vals) = prop.get("enum").and_then(Value::as_array) {
        let names = prop.get("enumNames").and_then(Value::as_array);
        return Some(
            vals.iter()
                .enumerate()
                .filter_map(|(i, v)| {
                    let v = v.as_str()?.to_string();
                    let label = names
                        .and_then(|n| n.get(i))
                        .and_then(Value::as_str)
                        .unwrap_or(&v)
                        .to_string();
                    Some((v, label))
                })
                .collect(),
        );
    }
    let list = prop
        .get("oneOf")
        .or_else(|| prop.get("anyOf"))
        .and_then(Value::as_array)?;
    let opts: Vec<(String, String)> = list
        .iter()
        .filter_map(|o| {
            let c = o.get("const")?.as_str()?.to_string();
            let t = o
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or(&c)
                .to_string();
            Some((c, t))
        })
        .collect();
    (!opts.is_empty()).then_some(opts)
}

fn kind(prop: &Value) -> &str {
    match prop.get("type").and_then(Value::as_str) {
        Some(t) => t,
        None if enum_options(prop).is_some() => "string",
        None => "string",
    }
}

/// Pick one option by number (1-based), value or label.
fn pick(opts: &[(String, String)], input: &str) -> Option<String> {
    let t = input.trim();
    if let Ok(n) = t.parse::<usize>() {
        if n >= 1 && n <= opts.len() {
            return Some(opts[n - 1].0.clone());
        }
    }
    opts.iter()
        .find(|(v, l)| v == t || l.eq_ignore_ascii_case(t) || v.eq_ignore_ascii_case(t))
        .map(|(v, _)| v.clone())
}

/// Convert and validate one value (typed text or a JSON value) for a schema property.
pub fn coerce_field(prop: &Value, input: &Value) -> Result<Value> {
    let as_text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    match kind(prop) {
        "boolean" => match input {
            Value::Bool(b) => Ok(Value::Bool(*b)),
            other => match as_text(other).trim().to_ascii_lowercase().as_str() {
                "y" | "yes" | "true" | "1" | "on" => Ok(Value::Bool(true)),
                "n" | "no" | "false" | "0" | "off" => Ok(Value::Bool(false)),
                t => bail!("'{t}' is not yes/no"),
            },
        },
        k @ ("number" | "integer") => {
            let n: f64 = match input {
                Value::Number(n) => n.as_f64().unwrap_or(0.0),
                other => as_text(other)
                    .trim()
                    .parse()
                    .map_err(|_| anyhow!("'{}' is not a number", as_text(other)))?,
            };
            if k == "integer" && n.fract() != 0.0 {
                bail!("{n} is not a whole number");
            }
            if let Some(min) = prop.get("minimum").and_then(Value::as_f64) {
                if n < min {
                    bail!("must be at least {min}");
                }
            }
            if let Some(max) = prop.get("maximum").and_then(Value::as_f64) {
                if n > max {
                    bail!("must be at most {max}");
                }
            }
            Ok(if k == "integer" {
                json!(n as i64)
            } else {
                json!(n)
            })
        }
        "array" => {
            let items = prop.get("items").cloned().unwrap_or(Value::Null);
            let opts = enum_options(&items);
            let raw: Vec<String> = match input {
                Value::Array(a) => a.iter().map(as_text).collect(),
                other => as_text(other)
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
            };
            let mut out = Vec::new();
            for r in raw {
                match &opts {
                    Some(o) => out.push(Value::String(
                        pick(o, &r).ok_or_else(|| anyhow!("'{r}' is not one of the choices"))?,
                    )),
                    None => out.push(Value::String(r)),
                }
            }
            if let Some(min) = prop.get("minItems").and_then(Value::as_u64) {
                if (out.len() as u64) < min {
                    bail!("choose at least {min}");
                }
            }
            if let Some(max) = prop.get("maxItems").and_then(Value::as_u64) {
                if (out.len() as u64) > max {
                    bail!("choose at most {max}");
                }
            }
            Ok(Value::Array(out))
        }
        _ => {
            let s = as_text(input);
            if let Some(o) = enum_options(prop) {
                return pick(&o, &s)
                    .map(Value::String)
                    .ok_or_else(|| anyhow!("'{s}' is not one of the choices"));
            }
            let len = s.chars().count() as u64;
            if let Some(min) = prop.get("minLength").and_then(Value::as_u64) {
                if len < min {
                    bail!("must be at least {min} characters");
                }
            }
            if let Some(max) = prop.get("maxLength").and_then(Value::as_u64) {
                if len > max {
                    bail!("must be at most {max} characters");
                }
            }
            match prop.get("format").and_then(Value::as_str) {
                Some("email") if !(s.contains('@') && !s.starts_with('@') && !s.ends_with('@')) => {
                    bail!("not an email address")
                }
                Some("uri") if url::Url::parse(&s).is_err() => bail!("not a URI"),
                Some("date") if !looks_like_date(&s) => bail!("not a date (YYYY-MM-DD)"),
                Some("date-time") if !(s.len() >= 16 && looks_like_date(&s[..10])) => {
                    bail!("not a date-time (YYYY-MM-DDTHH:MM:SSZ)")
                }
                _ => Ok(Value::String(s)),
            }
        }
    }
}

fn looks_like_date(s: &str) -> bool {
    let b = s.as_bytes();
    s.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && s.chars()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

/// Build a response from a pre-supplied answer.
pub fn scripted_response(mode: &str, params: &Value, ans: &Value) -> Result<Value> {
    if let Some(action) = ans.get("action").and_then(Value::as_str) {
        match action {
            "decline" | "cancel" => return Ok(json!({"action": action})),
            "accept" if mode == "url" => return Ok(json!({"action": "accept"})),
            "accept" => {
                let content = ans.get("content").cloned().unwrap_or(json!({}));
                return Ok(json!({"action": "accept", "content": fill_content(params, &content)?}));
            }
            other => bail!("unknown action '{other}' (use accept, decline or cancel)"),
        }
    }
    if mode == "url" {
        return Ok(json!({"action": "accept"}));
    }
    Ok(json!({"action": "accept", "content": fill_content(params, ans)?}))
}

/// Validate supplied values against `requestedSchema`; unknown keys are dropped.
pub fn fill_content(params: &Value, supplied: &Value) -> Result<Value> {
    let schema = params.get("requestedSchema").cloned().unwrap_or(json!({}));
    let props = schema
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut out = Map::new();
    let mut missing = Vec::new();
    for name in field_order(&schema) {
        let prop = &props[&name];
        match supplied.get(&name) {
            Some(v) if !v.is_null() => {
                let val = coerce_field(prop, v).with_context(|| format!("field '{name}'"))?;
                out.insert(name, val);
            }
            _ => {
                if let Some(d) = prop.get("default") {
                    out.insert(name, d.clone());
                } else if required(&schema).contains(&name) {
                    missing.push(name);
                }
            }
        }
    }
    if !missing.is_empty() {
        bail!("missing required field(s): {}", missing.join(", "));
    }
    Ok(Value::Object(out))
}

// ---------------------------------------------------------------------------
// elicitation: terminal prompts
// ---------------------------------------------------------------------------

/// Line-oriented prompt I/O (a trait so the form logic can be unit-tested).
pub trait PromptIo {
    /// Print a prompt and read one line; `None` on end of input.
    fn line(&mut self, prompt: &str) -> Option<String>;
    /// Like `line`, without echo.
    fn secret(&mut self, prompt: &str) -> Option<String>;
    fn say(&mut self, text: &str);
}

/// Prompts on stderr, answers from the terminal (or stdin lines when not a terminal).
pub struct TermIo {
    tty: bool,
}

impl TermIo {
    pub fn new() -> Self {
        TermIo {
            tty: std::io::stdin().is_terminal(),
        }
    }
}

impl Default for TermIo {
    fn default() -> Self {
        Self::new()
    }
}

impl PromptIo for TermIo {
    fn line(&mut self, prompt: &str) -> Option<String> {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        let mut s = String::new();
        match std::io::stdin().lock().read_line(&mut s) {
            Ok(0) | Err(_) => None,
            Ok(_) => {
                if !self.tty {
                    eprintln!();
                }
                Some(s.trim_end_matches(['\r', '\n']).to_string())
            }
        }
    }
    fn secret(&mut self, prompt: &str) -> Option<String> {
        if self.tty {
            rpassword::prompt_password(prompt).ok()
        } else {
            eprint!("{prompt}");
            let _ = std::io::stderr().flush();
            let mut s = String::new();
            match std::io::stdin().lock().read_line(&mut s) {
                Ok(0) | Err(_) => None,
                Ok(_) => {
                    eprintln!();
                    Some(s.trim_end_matches(['\r', '\n']).to_string())
                }
            }
        }
    }
    fn say(&mut self, text: &str) {
        eprintln!("{text}");
    }
}

fn describe_field(name: &str, prop: &Value, req: bool) -> String {
    let title = prop.get("title").and_then(Value::as_str).unwrap_or(name);
    let mut hints: Vec<String> = Vec::new();
    match kind(prop) {
        "boolean" => hints.push("y/n".into()),
        "integer" => hints.push("whole number".into()),
        "number" => hints.push("number".into()),
        "array" => hints.push("comma-separated".into()),
        _ => {
            if let Some(f) = prop.get("format").and_then(Value::as_str) {
                hints.push(f.to_string());
            }
        }
    }
    if let (Some(a), Some(b)) = (prop.get("minimum"), prop.get("maximum")) {
        hints.push(format!("{a}..{b}"));
    }
    hints.push(if req { "required" } else { "optional" }.into());
    format!("{title} ({})", hints.join(", "))
}

/// Ask for every field of a form-mode elicitation.
pub fn prompt_form(server: &str, params: &Value, io: &mut dyn PromptIo) -> Result<Value> {
    let message = params.get("message").and_then(Value::as_str).unwrap_or("");
    let schema = params.get("requestedSchema").cloned().unwrap_or(json!({}));
    let props = schema
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let req = required(&schema);
    io.say(&format!("\n{server} asks: {message}"));
    loop {
        let a = io
            .line("Answer now? [Y]es / [d]ecline / [c]ancel: ")
            .ok_or_else(|| anyhow!("end of input"))?;
        match a.trim().to_ascii_lowercase().as_str() {
            "" | "y" | "yes" | "a" | "accept" => break,
            "d" | "decline" | "n" | "no" => return Ok(json!({"action": "decline"})),
            "c" | "cancel" => return Ok(json!({"action": "cancel"})),
            _ => io.say("Please answer y, d or c."),
        }
    }
    let mut content = Map::new();
    let mut shown: Vec<String> = Vec::new();
    for name in field_order(&schema) {
        let prop = &props[&name];
        let is_req = req.contains(&name);
        let sensitive = is_sensitive(&name, prop);
        if let Some(d) = prop.get("description").and_then(Value::as_str) {
            io.say(&format!("  {d}"));
        }
        let opts = if kind(prop) == "array" {
            prop.get("items").and_then(enum_options)
        } else {
            enum_options(prop)
        };
        if let Some(o) = &opts {
            for (i, (v, l)) in o.iter().enumerate() {
                if v == l {
                    io.say(&format!("    {}) {v}", i + 1));
                } else {
                    io.say(&format!("    {}) {l} [{v}]", i + 1));
                }
            }
        }
        let default = prop.get("default");
        let default_label = match (default, sensitive) {
            (Some(_), true) => " [default: ****]".to_string(),
            (Some(Value::String(s)), _) => format!(" [{s}]"),
            (Some(Value::Array(a)), _) => format!(
                " [{}]",
                a.iter()
                    .map(|v| v
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| v.to_string()))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            (Some(v), _) => format!(" [{v}]"),
            _ => String::new(),
        };
        let label = format!("  {}{default_label}: ", describe_field(&name, prop, is_req));
        loop {
            let input = if sensitive {
                io.secret(&label)
            } else {
                io.line(&label)
            }
            .ok_or_else(|| anyhow!("end of input"))?;
            if input.trim().is_empty() {
                if let Some(d) = default {
                    content.insert(name.clone(), d.clone());
                    break;
                }
                if is_req {
                    io.say("  (required)");
                    continue;
                }
                break;
            }
            match coerce_field(prop, &Value::String(input)) {
                Ok(v) => {
                    content.insert(name.clone(), v);
                    break;
                }
                Err(e) => io.say(&format!("  {e}")),
            }
        }
        if let Some(v) = content.get(&name) {
            let shown_v = if sensitive {
                "****".to_string()
            } else {
                match v {
                    Value::String(s) => s.clone(),
                    o => o.to_string(),
                }
            };
            shown.push(format!("  {name} = {shown_v}"));
        }
    }
    if !shown.is_empty() {
        io.say(&format!("Sending:\n{}", shown.join("\n")));
    }
    loop {
        let a = io
            .line("Send? [Y]es / [d]ecline / [c]ancel: ")
            .ok_or_else(|| anyhow!("end of input"))?;
        match a.trim().to_ascii_lowercase().as_str() {
            "" | "y" | "yes" => return Ok(json!({"action": "accept", "content": content})),
            "d" | "decline" | "n" | "no" => return Ok(json!({"action": "decline"})),
            "c" | "cancel" => return Ok(json!({"action": "cancel"})),
            _ => io.say("Please answer y, d or c."),
        }
    }
}

/// URL-mode elicitation: show the URL and ask for consent before opening it.
pub fn prompt_url(server: &str, params: &Value, io: &mut dyn PromptIo) -> Result<Value> {
    let message = params.get("message").and_then(Value::as_str).unwrap_or("");
    let url = params.get("url").and_then(Value::as_str).unwrap_or("");
    let host = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(String::from))
        .unwrap_or_else(|| "?".into());
    io.say(&format!(
        "\n{server} asks you to open a web page: {message}\n  URL:  {url}\n  host: {host}"
    ));
    loop {
        let a = io
            .line("Open it in your browser? [y]es / [N]o (decline) / [c]ancel: ")
            .ok_or_else(|| anyhow!("end of input"))?;
        match a.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => {
                if !crate::oauth::open_browser(url) {
                    io.say(&format!(
                        "Could not start a browser; open this URL yourself:\n  {url}"
                    ));
                }
                return Ok(json!({"action": "accept"}));
            }
            "" | "n" | "no" | "d" | "decline" => return Ok(json!({"action": "decline"})),
            "c" | "cancel" => return Ok(json!({"action": "cancel"})),
            _ => io.say("Please answer y, n or c."),
        }
    }
}

/// Turn `--root` / `roots` entries into `file://` URIs.
pub fn root_uris(paths: &[String]) -> Result<Vec<String>> {
    paths
        .iter()
        .map(|p| {
            if p.starts_with("file://") {
                return Ok(p.clone());
            }
            let expanded = if let Some(rest) = p.strip_prefix("~/") {
                std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .map(|h| std::path::PathBuf::from(h).join(rest))
                    .unwrap_or_else(|| p.into())
            } else {
                std::path::PathBuf::from(p)
            };
            let abs = std::path::absolute(&expanded).with_context(|| format!("root '{p}'"))?;
            url::Url::from_directory_path(&abs)
                .map(|u| u.to_string())
                .map_err(|_| anyhow!("root '{p}' is not a usable directory path"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Script {
        input: VecDeque<String>,
        out: Vec<String>,
    }

    impl Script {
        fn new(lines: &[&str]) -> Self {
            Script {
                input: lines.iter().map(|s| s.to_string()).collect(),
                out: Vec::new(),
            }
        }
    }

    impl PromptIo for Script {
        fn line(&mut self, p: &str) -> Option<String> {
            self.out.push(p.to_string());
            self.input.pop_front()
        }
        fn secret(&mut self, p: &str) -> Option<String> {
            self.out.push(format!("(secret){p}"));
            self.input.pop_front()
        }
        fn say(&mut self, t: &str) {
            self.out.push(t.to_string());
        }
    }

    fn form() -> Value {
        json!({
            "message": "Tell me about you",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "title": "Your name", "minLength": 2},
                    "age": {"type": "integer", "minimum": 0, "maximum": 150},
                    "color": {"type": "string", "enum": ["red", "green"], "enumNames": ["Red", "Green"]},
                    "size": {"type": "string", "oneOf": [{"const": "s", "title": "Small"}, {"const": "l", "title": "Large"}]},
                    "news": {"type": "boolean", "default": false},
                    "tags": {"type": "array", "items": {"enum": ["a", "b", "c"]}, "maxItems": 2},
                    "api_token": {"type": "string", "description": "Your token"}
                },
                "required": ["name", "color"]
            }
        })
    }

    #[test]
    fn field_order_puts_required_first() {
        let f = field_order(&form()["requestedSchema"]);
        assert_eq!(&f[..2], &["name".to_string(), "color".to_string()]);
        assert_eq!(f.len(), 7);
    }

    #[test]
    fn coercion_and_validation() {
        let p = json!({"type": "integer", "minimum": 1});
        assert_eq!(coerce_field(&p, &json!("5")).unwrap(), json!(5));
        assert!(coerce_field(&p, &json!("0")).is_err());
        assert!(coerce_field(&p, &json!("1.5")).is_err());
        let b = json!({"type": "boolean"});
        assert_eq!(coerce_field(&b, &json!("yes")).unwrap(), json!(true));
        let e = json!({"type": "string", "oneOf": [{"const": "s", "title": "Small"}]});
        assert_eq!(coerce_field(&e, &json!("1")).unwrap(), json!("s"));
        assert_eq!(coerce_field(&e, &json!("small")).unwrap(), json!("s"));
        assert!(coerce_field(&e, &json!("x")).is_err());
        let m = json!({"type": "array", "items": {"anyOf": [{"const": "a"}, {"const": "b"}]}});
        assert_eq!(coerce_field(&m, &json!("1, b")).unwrap(), json!(["a", "b"]));
        let em = json!({"type": "string", "format": "email"});
        assert!(coerce_field(&em, &json!("nope")).is_err());
        let d = json!({"type": "string", "format": "date"});
        assert!(coerce_field(&d, &json!("2026-12-07")).is_ok());
        assert!(coerce_field(&d, &json!("07.12.2026")).is_err());
    }

    #[test]
    fn sensitive_detection() {
        assert!(is_sensitive("api_token", &json!({})));
        assert!(is_sensitive("x", &json!({"format": "password"})));
        assert!(is_sensitive("x", &json!({"title": "Your Password"})));
        assert!(!is_sensitive("name", &json!({"type": "string"})));
    }

    #[test]
    fn prompt_form_accepts_with_retries_defaults_and_hides_secrets() {
        let mut io = Script::new(&[
            "",      // answer now
            "x",     // name too short
            "Ada",   // name
            "3",     // color: invalid number
            "2",     // color green
            "200",   // age too big
            "",      // age optional: skip
            "Large", // size
            "",      // news default false
            "a,b",   // tags
            "",      // api_token: skip
            "y",     // send
        ]);
        let v = prompt_form("mock", &form(), &mut io).unwrap();
        assert_eq!(v["action"], "accept");
        assert_eq!(v["content"]["name"], "Ada");
        assert_eq!(v["content"]["color"], "green");
        assert_eq!(v["content"]["news"], false);
        assert_eq!(v["content"]["size"], "l");
        assert_eq!(v["content"]["tags"], json!(["a", "b"]));
        assert!(v["content"].get("age").is_none());
        assert!(
            io.out.iter().any(|l| l.starts_with("(secret)")),
            "{:?}",
            io.out
        );
    }

    #[test]
    fn prompt_form_secret_is_masked_in_summary() {
        let mut io = Script::new(&["y", "Bob", "red", "", "", "", "", "hunter2", "y"]);
        let v = prompt_form("mock", &form(), &mut io).unwrap();
        assert_eq!(v["content"]["api_token"], "hunter2");
        assert!(
            !io.out.iter().any(|l| l.contains("hunter2")),
            "{:?}",
            io.out
        );
        assert!(io.out.iter().any(|l| l.contains("api_token = ****")));
    }

    #[test]
    fn prompt_form_decline_cancel_and_eof() {
        let mut io = Script::new(&["d"]);
        assert_eq!(
            prompt_form("m", &form(), &mut io).unwrap()["action"],
            "decline"
        );
        let mut io = Script::new(&["c"]);
        assert_eq!(
            prompt_form("m", &form(), &mut io).unwrap()["action"],
            "cancel"
        );
        let mut io = Script::new(&["y", "Ada"]);
        assert!(prompt_form("m", &form(), &mut io).is_err());
    }

    #[test]
    fn scripted_answers() {
        let f = form();
        let v = scripted_response(
            "form",
            &f,
            &json!({"name": "Ada", "color": "Red", "age": "7"}),
        )
        .unwrap();
        assert_eq!(v["content"]["color"], "red");
        assert_eq!(v["content"]["age"], 7);
        assert_eq!(v["content"]["news"], false);
        assert!(
            scripted_response("form", &f, &json!({"name": "Ada"}))
                .unwrap_err()
                .to_string()
                .contains("color")
        );
        assert_eq!(
            scripted_response("form", &f, &json!({"action": "decline"})).unwrap()["action"],
            "decline"
        );
        assert_eq!(
            scripted_response("url", &json!({}), &json!({})).unwrap(),
            json!({"action": "accept"})
        );
        let mut a = Answers::parse(r#"[{"action":"cancel"},{"name":"x"}]"#).unwrap();
        assert_eq!(a.next().unwrap()["action"], "cancel");
        assert_eq!(a.next().unwrap()["name"], "x");
        assert!(a.next().is_none());
        assert!(Answers::parse("3").is_err());
    }

    #[test]
    fn capabilities_only_when_answerable() {
        let mut h = Hooks::default();
        assert_eq!(
            h.capabilities(),
            json!({"elicitation": {"form": {}, "url": {}}})
        );
        h.interactive = true;
        h.sampler = Some(Sampler {
            command: "x".into(),
            confirm: None,
        });
        h.roots = vec!["file:///tmp/".into()];
        let c = h.capabilities();
        assert!(c["elicitation"]["form"].is_object());
        assert!(c["sampling"].is_object());
        assert_eq!(c["roots"]["listChanged"], false);
    }

    #[test]
    fn sampling_output_parsing() {
        let v = sampling_result("hello\n");
        assert_eq!(v["content"]["text"], "hello");
        assert_eq!(v["role"], "assistant");
        let v = sampling_result(r#"{"content":{"type":"text","text":"x"},"model":"m"}"#);
        assert_eq!(v["model"], "m");
        assert_eq!(v["role"], "assistant");
    }

    #[tokio::test]
    async fn non_interactive_declines_and_unconfigured_sampling_errors() {
        let mut h = Hooks::default();
        let v = h.handle("elicitation/create", &form()).await.unwrap();
        assert_eq!(v, json!({"action": "decline"}));
        let e = h
            .handle("sampling/createMessage", &json!({}))
            .await
            .unwrap_err();
        assert_eq!(e.0, METHOD_NOT_FOUND);
        assert_eq!(h.handle("ping", &json!({})).await.unwrap(), json!({}));
        assert!(h.handle("roots/list", &json!({})).await.is_err());
        h.roots = vec!["file:///tmp/x/".into()];
        let r = h.handle("roots/list", &json!({})).await.unwrap();
        assert_eq!(r["roots"][0]["name"], "x");
    }
}
