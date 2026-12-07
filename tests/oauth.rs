//! End-to-end OAuth tests: the real `mcp2cli` binary against an in-process mock
//! authorization server and mock MCP server (RFC 9728/8414 metadata, RFC 7591 DCR,
//! PKCE code flow with a simulated browser redirect, refresh, and the device grant).

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

// ---------------------------------------------------------------------------
// tiny HTTP server
// ---------------------------------------------------------------------------

struct Req {
    method: String,
    path: String, // including query
    headers: HashMap<String, String>,
    body: String,
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn json(status: u16, v: Value) -> Resp {
        Resp {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: v.to_string(),
        }
    }
    fn status(status: u16) -> Resp {
        Resp {
            status,
            headers: vec![],
            body: String::new(),
        }
    }
    fn redirect(to: &str) -> Resp {
        Resp {
            status: 302,
            headers: vec![("Location".into(), to.into())],
            body: String::new(),
        }
    }
    fn oauth_err(code: &str) -> Resp {
        Resp::json(
            400,
            json!({"error": code, "error_description": format!("mock says {code}")}),
        )
    }
}

fn read_req(stream: &TcpStream) -> Option<Req> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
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
    Some(Req {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn serve(listener: TcpListener, handler: impl Fn(Req) -> Resp + Send + Sync + 'static) {
    let handler = Arc::new(handler);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let handler = handler.clone();
            thread::spawn(move || {
                let Some(req) = read_req(&stream) else { return };
                let resp = handler(req);
                let reason = match resp.status {
                    200 => "OK",
                    201 => "Created",
                    202 => "Accepted",
                    302 => "Found",
                    400 => "Bad Request",
                    401 => "Unauthorized",
                    _ => "Other",
                };
                let mut out = format!("HTTP/1.1 {} {reason}\r\n", resp.status);
                for (k, v) in &resp.headers {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str(&format!(
                    "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp.body.len(),
                    resp.body
                ));
                let _ = stream.write_all(out.as_bytes());
            });
        }
    });
}

fn form(body: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(body.as_bytes())
        .into_owned()
        .collect()
}

fn query(path: &str) -> HashMap<String, String> {
    url::Url::parse(&format!("http://x{path}"))
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

// ---------------------------------------------------------------------------
// mock authorization server + MCP server
// ---------------------------------------------------------------------------

struct CodeInfo {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    resource: String,
    scope: String,
}

struct State {
    // behaviour switches
    dcr: bool,
    s256: bool,
    device_endpoint: bool,
    prm_header: bool,
    deny: bool,
    revocation: bool,
    revoke_fail: bool,
    /// Listed before the real authorization server in the resource metadata.
    extra_as: Option<String>,
    // server state
    counter: u32,
    codes: HashMap<String, CodeInfo>,
    access: HashMap<String, String>,  // access token -> resource
    refresh: HashMap<String, String>, // refresh token -> client id
    clients: HashMap<String, Value>,
    scopes: HashMap<String, String>, // access or refresh token -> granted scope
    device_polls: HashMap<String, u32>,
    // observations
    registrations: Vec<Value>,
    authorizes: Vec<HashMap<String, String>>,
    token_requests: Vec<HashMap<String, String>>,
    token_basic_auth: Vec<Option<String>>,
    mcp_auth_seen: Vec<Option<String>>,
    revocations: Vec<HashMap<String, String>>,
}

type Shared = Arc<Mutex<State>>;

struct Mock {
    mcp_url: String,
    as_url: String,
    state: Shared,
    dir: PathBuf,
}

static DIR_ID: AtomicU32 = AtomicU32::new(0);

fn start() -> Mock {
    let mcp_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let as_l = TcpListener::bind("127.0.0.1:0").unwrap();
    let mcp_base = format!("http://{}", mcp_l.local_addr().unwrap());
    let as_url = format!("http://{}", as_l.local_addr().unwrap());
    let mcp_url = format!("{mcp_base}/mcp");
    let state: Shared = Arc::new(Mutex::new(State {
        dcr: true,
        s256: true,
        device_endpoint: true,
        prm_header: true,
        deny: false,
        revocation: true,
        revoke_fail: false,
        extra_as: None,
        counter: 0,
        codes: HashMap::new(),
        access: HashMap::new(),
        refresh: HashMap::new(),
        clients: HashMap::new(),
        scopes: HashMap::new(),
        device_polls: HashMap::new(),
        registrations: vec![],
        authorizes: vec![],
        token_requests: vec![],
        token_basic_auth: vec![],
        mcp_auth_seen: vec![],
        revocations: vec![],
    }));

    {
        let (st, mcp_url, as_url) = (state.clone(), mcp_url.clone(), as_url.clone());
        let mcp_base = mcp_base.clone();
        serve(mcp_l, move |req| {
            mcp_handler(&st, &mcp_base, &mcp_url, &as_url, req)
        });
    }
    {
        let (st, mcp_url, as_url) = (state.clone(), mcp_url.clone(), as_url.clone());
        serve(as_l, move |req| as_handler(&st, &mcp_url, &as_url, req));
    }

    let dir = std::env::temp_dir().join(format!(
        "mcp2cli-oauth-e2e-{}-{}",
        std::process::id(),
        DIR_ID.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Mock {
        mcp_url,
        as_url,
        state,
        dir,
    }
}

fn mcp_handler(st: &Shared, mcp_base: &str, mcp_url: &str, as_url: &str, req: Req) -> Resp {
    if req.method == "GET" && req.path == "/.well-known/oauth-protected-resource/mcp" {
        let mut servers = vec![json!(as_url)];
        if let Some(extra) = st.lock().unwrap().extra_as.clone() {
            servers.insert(0, json!(extra));
        }
        return Resp::json(
            200,
            json!({
                "resource": mcp_url,
                "authorization_servers": servers,
                "scopes_supported": ["mcp:read", "mcp:write"],
            }),
        );
    }
    if req.method != "POST" || req.path != "/mcp" {
        return Resp::status(404);
    }
    let auth = req.headers.get("authorization").cloned();
    let granted;
    {
        let mut s = st.lock().unwrap();
        s.mcp_auth_seen.push(auth.clone());
        let valid = auth
            .as_deref()
            .and_then(|a| a.strip_prefix("Bearer "))
            .and_then(|t| s.access.get(t))
            .is_some_and(|res| res == mcp_url);
        if !valid {
            let mut r = Resp {
                status: 401,
                headers: vec![],
                body: "unauthorized".into(),
            };
            if s.prm_header {
                r.headers.push((
                    "WWW-Authenticate".into(),
                    format!("Bearer resource_metadata=\"{mcp_base}/.well-known/oauth-protected-resource/mcp\""),
                ));
            }
            return r;
        }
        let token = auth.as_deref().unwrap_or("").trim_start_matches("Bearer ");
        granted = s.scopes.get(token).cloned().unwrap_or_default();
    }
    let msg: Value = serde_json::from_str(&req.body).unwrap_or_default();
    let id = msg["id"].clone();
    if id.is_null() {
        return Resp::status(202);
    }
    let result = match msg["method"].as_str().unwrap_or("") {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "oauth-mock", "version": "1"}
        }),
        "tools/list" => json!({"tools": [{
            "name": "whoami",
            "description": "Returns a greeting",
            "inputSchema": {"type": "object", "properties": {}}
        }, {
            "name": "admin",
            "description": "Needs the mcp:admin scope",
            "inputSchema": {"type": "object", "properties": {}}
        }]}),
        "tools/call" if msg["params"]["name"] == "admin" => {
            if !granted.split(' ').any(|s| s == "mcp:admin") {
                return Resp {
                    status: 403,
                    headers: vec![(
                        "WWW-Authenticate".into(),
                        format!(
                            "Bearer error=\"insufficient_scope\", scope=\"mcp:read mcp:write mcp:admin\", resource_metadata=\"{mcp_base}/.well-known/oauth-protected-resource/mcp\", error_description=\"admin needs mcp:admin\""
                        ),
                    )],
                    body: "forbidden".into(),
                };
            }
            json!({"content": [{"type": "text", "text": format!("admin ok ({granted})")}]})
        }
        "tools/call" => json!({"content": [{"type": "text", "text": "hello"}]}),
        _ => json!({}),
    };
    Resp::json(200, json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn next_id(s: &mut State) -> u32 {
    s.counter += 1;
    s.counter
}

fn issue_tokens(s: &mut State, client_id: &str, resource: &str) -> Value {
    issue_scoped(s, client_id, resource, "mcp:read mcp:write")
}

fn issue_scoped(s: &mut State, client_id: &str, resource: &str, scope: &str) -> Value {
    let scope = if scope.is_empty() {
        "mcp:read mcp:write"
    } else {
        scope
    };
    let n = next_id(s);
    let (at, rt) = (format!("at-{n}"), format!("rt-{n}"));
    s.access.insert(at.clone(), resource.to_string());
    s.refresh.insert(rt.clone(), client_id.to_string());
    s.scopes.insert(at.clone(), scope.to_string());
    s.scopes.insert(rt.clone(), scope.to_string());
    json!({"access_token": at, "token_type": "Bearer", "expires_in": 3600, "refresh_token": rt, "scope": scope})
}

fn as_handler(st: &Shared, mcp_url: &str, as_url: &str, req: Req) -> Resp {
    let path_only = req.path.split('?').next().unwrap_or("").to_string();
    let mut s = st.lock().unwrap();
    match (req.method.as_str(), path_only.as_str()) {
        ("GET", "/.well-known/oauth-authorization-server") => {
            let mut m = json!({
                "issuer": as_url,
                "authorization_endpoint": format!("{as_url}/authorize"),
                "token_endpoint": format!("{as_url}/token"),
                "token_endpoint_auth_methods_supported": ["none", "client_secret_basic"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
            });
            if s.s256 {
                m["code_challenge_methods_supported"] = json!(["S256"]);
            }
            if s.dcr {
                m["registration_endpoint"] = json!(format!("{as_url}/register"));
            }
            if s.device_endpoint {
                m["device_authorization_endpoint"] = json!(format!("{as_url}/device"));
            }
            if s.revocation {
                m["revocation_endpoint"] = json!(format!("{as_url}/revoke"));
            }
            Resp::json(200, m)
        }
        ("POST", "/register") => {
            let body: Value = serde_json::from_str(&req.body).unwrap_or_default();
            let n = next_id(&mut s);
            let client_id = format!("client-{n}");
            s.registrations.push(body.clone());
            s.clients.insert(client_id.clone(), body.clone());
            let mut out = body;
            out["client_id"] = json!(client_id);
            Resp::json(201, out)
        }
        ("GET", "/authorize") => {
            let q = query(&req.path);
            s.authorizes.push(q.clone());
            let client_id = q.get("client_id").cloned().unwrap_or_default();
            let redirect = q.get("redirect_uri").cloned().unwrap_or_default();
            let known = match s.clients.get(&client_id) {
                Some(reg) => reg["redirect_uris"][0] == json!(redirect),
                None => client_id == "conf-client",
            };
            if !known
                || q.get("response_type").map(String::as_str) != Some("code")
                || q.get("code_challenge_method").map(String::as_str) != Some("S256")
            {
                return Resp::oauth_err("invalid_request");
            }
            let state = q.get("state").cloned().unwrap_or_default();
            if s.deny {
                return Resp::redirect(&format!(
                    "{redirect}?error=access_denied&error_description=user+said+no&state={state}"
                ));
            }
            let n = next_id(&mut s);
            let code = format!("code-{n}");
            s.codes.insert(
                code.clone(),
                CodeInfo {
                    client_id,
                    redirect_uri: redirect.clone(),
                    challenge: q.get("code_challenge").cloned().unwrap_or_default(),
                    resource: q.get("resource").cloned().unwrap_or_default(),
                    scope: q.get("scope").cloned().unwrap_or_default(),
                },
            );
            Resp::redirect(&format!("{redirect}?code={code}&state={state}"))
        }
        ("POST", "/device") => {
            let f = form(&req.body);
            if !s
                .clients
                .contains_key(f.get("client_id").map(String::as_str).unwrap_or(""))
            {
                return Resp::oauth_err("invalid_client");
            }
            let n = next_id(&mut s);
            let device_code = format!("dev-{n}");
            s.device_polls.insert(device_code.clone(), 0);
            s.token_requests.push(f); // keep the request for assertions
            s.token_basic_auth.push(None);
            Resp::json(
                200,
                json!({
                    "device_code": device_code,
                    "user_code": "WDJB-MJHT",
                    "verification_uri": format!("{as_url}/activate"),
                    "expires_in": 60,
                    "interval": 1
                }),
            )
        }
        ("POST", "/token") => {
            let f = form(&req.body);
            let basic = req
                .headers
                .get("authorization")
                .and_then(|a| a.strip_prefix("Basic "))
                .and_then(|b| STANDARD.decode(b).ok())
                .map(|b| String::from_utf8_lossy(&b).into_owned());
            s.token_requests.push(f.clone());
            s.token_basic_auth.push(basic.clone());
            let client_id = f
                .get("client_id")
                .cloned()
                .or_else(|| {
                    basic
                        .as_ref()
                        .and_then(|b| b.split(':').next().map(String::from))
                })
                .unwrap_or_default();
            if client_id == "conf-client" && basic.as_deref() != Some("conf-client:s3cret") {
                return Resp::json(401, json!({"error": "invalid_client"}));
            }
            match f.get("grant_type").map(String::as_str) {
                Some("authorization_code") => {
                    let Some(info) = s
                        .codes
                        .remove(f.get("code").map(String::as_str).unwrap_or(""))
                    else {
                        return Resp::oauth_err("invalid_grant");
                    };
                    let verifier = f.get("code_verifier").cloned().unwrap_or_default();
                    let pkce_ok = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
                        == info.challenge;
                    if info.client_id != client_id
                        || f.get("redirect_uri") != Some(&info.redirect_uri)
                        || !pkce_ok
                        || f.get("resource") != Some(&info.resource)
                    {
                        return Resp::oauth_err("invalid_grant");
                    }
                    let (resource, scope) = (info.resource.clone(), info.scope.clone());
                    Resp::json(200, issue_scoped(&mut s, &client_id, &resource, &scope))
                }
                Some("refresh_token") => {
                    let rt = f.get("refresh_token").cloned().unwrap_or_default();
                    if s.refresh.remove(&rt).as_deref() != Some(client_id.as_str()) {
                        return Resp::oauth_err("invalid_grant");
                    }
                    let scope = s.scopes.get(&rt).cloned().unwrap_or_default();
                    Resp::json(200, issue_scoped(&mut s, &client_id, mcp_url, &scope))
                }
                Some("urn:ietf:params:oauth:grant-type:device_code") => {
                    let dc = f.get("device_code").cloned().unwrap_or_default();
                    let Some(polls) = s.device_polls.get_mut(&dc) else {
                        return Resp::oauth_err("invalid_grant");
                    };
                    *polls += 1;
                    if *polls < 2 {
                        return Resp::oauth_err("authorization_pending");
                    }
                    Resp::json(200, issue_tokens(&mut s, &client_id, mcp_url))
                }
                _ => Resp::oauth_err("unsupported_grant_type"),
            }
        }
        ("POST", "/revoke") => {
            let f = form(&req.body);
            s.revocations.push(f.clone());
            if s.revoke_fail {
                return Resp::status(503);
            }
            let t = f.get("token").cloned().unwrap_or_default();
            s.access.remove(&t);
            s.refresh.remove(&t);
            Resp::status(200)
        }
        _ => Resp::status(404),
    }
}

// ---------------------------------------------------------------------------
// harness
// ---------------------------------------------------------------------------

impl Mock {
    fn creds(&self) -> PathBuf {
        self.dir.join("credentials.toml")
    }
    fn cfg(&self) -> PathBuf {
        self.dir.join("servers.toml")
    }
    fn write_cfg(&self, text: &str) {
        std::fs::write(self.cfg(), text).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mcp2cli"));
        c.arg("--config")
            .arg(self.cfg())
            .args(args)
            .env("MCP2CLI_CREDENTIALS", self.creds())
            .env("MCP2CLI_BROWSER", fake_browser())
            .env("MCP2CLI_INTERACTIVE", "1")
            .env("HOME", &self.dir)
            .env("XDG_CONFIG_HOME", self.dir.join("xdg"))
            .env_remove("BROWSER");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn run_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = self.command(args);
        for (k, v) in env {
            c.env(k, v);
        }
        c.output().unwrap()
    }

    fn st<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.state.lock().unwrap())
    }

    fn creds_toml(&self) -> toml::Value {
        toml::from_str(&std::fs::read_to_string(self.creds()).unwrap()).unwrap()
    }

    fn rec(&self, key: &str) -> toml::Value {
        self.creds_toml()["servers"][key].clone()
    }

    /// Make the stored access token look expired.
    fn expire_stored_token(&self) {
        let mut v = self.creds_toml();
        v["servers"][self.mcp_url.as_str()]["expires_at"] = toml::Value::Integer(1);
        std::fs::write(self.creds(), toml::to_string(&v).unwrap()).unwrap();
    }
}

fn fake_browser() -> String {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_mcp2cli"));
    let p = bin
        .parent()
        .unwrap()
        .join("examples")
        .join(format!("fake_browser{}", std::env::consts::EXE_SUFFIX));
    assert!(
        p.exists(),
        "fake browser example not built at {}",
        p.display()
    );
    format!("\"{}\"", p.display())
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}
fn ok(o: &Output) {
    assert!(
        o.status.success(),
        "exit {:?}\nstdout: {}\nstderr: {}",
        o.status.code(),
        out(o),
        err(o)
    );
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[test]
fn login_with_discovery_dcr_and_pkce_then_use_token() {
    let m = start();
    let o = m.run(&["auth", "login", "--http", &m.mcp_url]);
    ok(&o);
    assert!(err(&o).contains("Logged in"), "{}", err(&o));
    // the URL is always printed too
    assert!(
        err(&o).contains(&format!("{}/authorize?", m.as_url)),
        "{}",
        err(&o)
    );

    m.st(|s| {
        // registered as ourselves, with a loopback redirect
        assert_eq!(s.registrations.len(), 1);
        let reg = &s.registrations[0];
        assert_eq!(reg["client_name"], "mcp2cli");
        let redirect = reg["redirect_uris"][0].as_str().unwrap();
        assert!(
            redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"),
            "{redirect}"
        );
        assert_eq!(reg["token_endpoint_auth_method"], "none");
        // authorization request: PKCE S256, RFC 8707 resource, scopes from the resource metadata
        assert_eq!(s.authorizes.len(), 1);
        let a = &s.authorizes[0];
        assert_eq!(a["client_id"], "client-1");
        assert_eq!(a["code_challenge_method"], "S256");
        assert_eq!(a["resource"], m.mcp_url);
        assert_eq!(a["scope"], "mcp:read mcp:write");
        assert_eq!(a["redirect_uri"], redirect);
        // token request: verifier present (the mock checks it against the challenge), resource sent
        let t = &s.token_requests[0];
        assert_eq!(t["grant_type"], "authorization_code");
        assert!(t["code_verifier"].len() >= 43);
        assert_eq!(t["resource"], m.mcp_url);
        assert_eq!(t["client_id"], "client-1");
    });

    // credentials file: keyed by server URL, 0600
    let rec = m.rec(&m.mcp_url);
    assert_eq!(rec["client_id"].as_str(), Some("client-1"));
    assert_eq!(rec["client_registered"].as_bool(), Some(true));
    assert_eq!(rec["issuer"].as_str(), Some(m.as_url.as_str()));
    assert!(rec["access_token"].as_str().is_some() && rec["refresh_token"].as_str().is_some());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(m.creds()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // status never prints tokens
    let o = m.run(&["auth", "status", "--http", &m.mcp_url, "--json"]);
    ok(&o);
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["authenticated"], true);
    assert_eq!(v["issuer"], m.as_url);
    assert!(
        !out(&o).contains("at-") && !out(&o).contains("rt-"),
        "{}",
        out(&o)
    );
    let text = out(&m.run(&["auth", "status", "--http", &m.mcp_url]));
    assert!(text.contains("logged in"), "{text}");

    // normal commands now use the stored token without logging in again
    let o = m.run_env(
        &["--http", &m.mcp_url, "tools"],
        &[("MCP2CLI_INTERACTIVE", "0")],
    );
    ok(&o);
    assert!(out(&o).contains("whoami"), "{}", out(&o));
    m.st(|s| {
        assert_eq!(s.authorizes.len(), 1);
        assert!(
            s.mcp_auth_seen
                .last()
                .unwrap()
                .as_deref()
                .unwrap()
                .starts_with("Bearer at-")
        );
    });
}

#[test]
fn on_demand_login_when_interactive_and_no_prompt_when_not() {
    let m = start();
    // non-interactive: fail with a hint, do not start a login
    let o = m.run_env(
        &["--http", &m.mcp_url, "tools"],
        &[("MCP2CLI_INTERACTIVE", "0")],
    );
    assert!(!o.status.success());
    let e = err(&o);
    assert!(e.contains("401") && e.contains("authentication"), "{e}");
    assert!(e.contains("auth login --http"), "{e}");
    m.st(|s| assert!(s.authorizes.is_empty() && s.registrations.is_empty()));

    // --no-login fails even when interactive
    let o = m.run(&["--no-login", "--http", &m.mcp_url, "tools"]);
    assert!(!o.status.success());
    assert!(err(&o).contains("401"), "{}", err(&o));
    m.st(|s| assert!(s.authorizes.is_empty()));

    // interactive: logs in on demand, then lists the tools
    let o = m.run(&["--http", &m.mcp_url, "tools"]);
    ok(&o);
    assert!(out(&o).contains("whoami"), "{}", out(&o));
    assert!(err(&o).contains("requires authentication"), "{}", err(&o));
    m.st(|s| assert_eq!(s.authorizes.len(), 1));

    // second run reuses the stored token
    let o = m.run(&["--http", &m.mcp_url, "tools"]);
    ok(&o);
    assert!(!err(&o).contains("requires authentication"));
    m.st(|s| {
        assert_eq!(s.authorizes.len(), 1);
        assert_eq!(s.registrations.len(), 1);
    });
}

#[test]
fn discovery_falls_back_to_well_known_without_challenge_header() {
    let m = start();
    m.st(|s| s.prm_header = false);
    let o = m.run(&["--http", &m.mcp_url, "tools"]);
    ok(&o);
    assert!(out(&o).contains("whoami"));
}

#[test]
fn expired_token_is_refreshed_and_rotated() {
    let m = start();
    ok(&m.run(&["auth", "login", "--http", &m.mcp_url]));
    let old_rt = m.rec(&m.mcp_url)["refresh_token"]
        .as_str()
        .unwrap()
        .to_string();
    m.expire_stored_token();

    let o = m.run_env(
        &["--http", &m.mcp_url, "tools"],
        &[("MCP2CLI_INTERACTIVE", "0")],
    );
    ok(&o);
    m.st(|s| {
        let t = s.token_requests.last().unwrap();
        assert_eq!(t["grant_type"], "refresh_token");
        assert_eq!(t["refresh_token"], old_rt);
        assert_eq!(t["resource"], m.mcp_url);
        assert_eq!(s.authorizes.len(), 1, "must not log in again");
    });
    let rec = m.rec(&m.mcp_url);
    assert_ne!(rec["refresh_token"].as_str().unwrap(), old_rt);
    assert!(rec["expires_at"].as_integer().unwrap() > 1_000_000);
}

#[test]
fn token_rejected_by_server_triggers_refresh() {
    let m = start();
    ok(&m.run(&["auth", "login", "--http", &m.mcp_url]));
    // the server forgets the access token (e.g. revoked) but the refresh token still works
    m.st(|s| s.access.clear());
    let o = m.run_env(
        &["--http", &m.mcp_url, "tools"],
        &[("MCP2CLI_INTERACTIVE", "0")],
    );
    ok(&o);
    m.st(|s| {
        assert_eq!(
            s.token_requests.last().unwrap()["grant_type"],
            "refresh_token"
        );
        assert_eq!(s.authorizes.len(), 1);
    });
}

#[test]
fn relogin_when_refresh_token_is_no_longer_valid() {
    let m = start();
    ok(&m.run(&["auth", "login", "--http", &m.mcp_url]));
    m.st(|s| {
        s.access.clear();
        s.refresh.clear();
    });
    m.expire_stored_token();

    // non-interactive: cannot recover, says how to sign in again
    let o = m.run_env(
        &["--http", &m.mcp_url, "tools"],
        &[("MCP2CLI_INTERACTIVE", "0")],
    );
    assert!(!o.status.success());
    assert!(err(&o).contains("auth login"), "{}", err(&o));
    assert!(
        m.rec(&m.mcp_url).get("refresh_token").is_none(),
        "dead tokens are forgotten"
    );
    assert_eq!(
        m.rec(&m.mcp_url)["client_id"].as_str(),
        Some("client-1"),
        "client is kept"
    );

    // interactive: signs in again, reusing the registered client
    let o = m.run(&["--http", &m.mcp_url, "tools"]);
    ok(&o);
    assert!(out(&o).contains("whoami"));
    m.st(|s| {
        assert_eq!(s.authorizes.len(), 2);
        assert_eq!(
            s.registrations.len(),
            1,
            "registered client is cached and reused"
        );
        assert_eq!(s.authorizes[1]["client_id"], "client-1");
    });
}

#[test]
fn device_authorization_grant() {
    let m = start();
    let o = m.run_env(
        &["auth", "login", "--http", &m.mcp_url, "--device"],
        &[("MCP2CLI_BROWSER", "/nonexistent/should-not-be-used")],
    );
    ok(&o);
    let e = err(&o);
    assert!(
        e.contains("Enter the code: WDJB-MJHT") && e.contains("/activate"),
        "{e}"
    );
    m.st(|s| {
        assert_eq!(s.registrations.len(), 1);
        let reg = &s.registrations[0];
        assert!(reg.get("redirect_uris").is_none());
        assert_eq!(reg["client_name"], "mcp2cli");
        assert!(reg["grant_types"].to_string().contains("device_code"));
        assert!(s.authorizes.is_empty(), "no browser flow");
        let dev = s
            .token_requests
            .iter()
            .find(|t| t.contains_key("scope"))
            .unwrap();
        assert_eq!(dev["resource"], m.mcp_url);
        let poll = s.token_requests.last().unwrap();
        assert_eq!(
            poll["grant_type"],
            "urn:ietf:params:oauth:grant-type:device_code"
        );
    });
    assert_eq!(m.rec(&m.mcp_url)["client_flow"].as_str(), Some("device"));
    let o = m.run_env(
        &["--http", &m.mcp_url, "tools"],
        &[("MCP2CLI_INTERACTIVE", "0")],
    );
    ok(&o);
    assert!(out(&o).contains("whoami"));
}

#[test]
fn device_flow_requires_server_support() {
    let m = start();
    m.st(|s| s.device_endpoint = false);
    let o = m.run(&["auth", "login", "--http", &m.mcp_url, "--device"]);
    assert!(!o.status.success());
    assert!(
        err(&o).contains("device_authorization_endpoint"),
        "{}",
        err(&o)
    );
}

#[test]
fn config_overrides_preregistered_client_secret_command_scopes_and_auth_server() {
    let m = start();
    m.write_cfg(&format!(
        r#"
[servers.remote]
http = "{mcp}"
oauth = {{ client_id = "conf-client", client_secret = "$(echo s3cret)", scopes = ["custom:scope", "other"], auth_server = "{auth}" }}
"#,
        mcp = m.mcp_url,
        auth = m.as_url
    ));
    let o = m.run(&["auth", "login", "-s", "remote"]);
    ok(&o);
    m.st(|s| {
        assert!(
            s.registrations.is_empty(),
            "no DCR with a configured client_id"
        );
        assert_eq!(s.authorizes[0]["client_id"], "conf-client");
        assert_eq!(s.authorizes[0]["scope"], "custom:scope other");
        assert_eq!(
            s.token_basic_auth.last().unwrap().as_deref(),
            Some("conf-client:s3cret")
        );
    });
    let raw = std::fs::read_to_string(m.creds()).unwrap();
    assert!(
        !raw.contains("s3cret"),
        "configured secrets must not be copied into the credentials file"
    );

    ok(&m.run_env(&["-s", "remote", "tools"], &[("MCP2CLI_INTERACTIVE", "0")]));

    // refresh also authenticates with the secret from the config
    m.expire_stored_token();
    ok(&m.run_env(&["-s", "remote", "tools"], &[("MCP2CLI_INTERACTIVE", "0")]));
    m.st(|s| {
        assert_eq!(
            s.token_requests.last().unwrap()["grant_type"],
            "refresh_token"
        );
        assert_eq!(
            s.token_basic_auth.last().unwrap().as_deref(),
            Some("conf-client:s3cret")
        );
    });
}

#[test]
fn explicit_authorization_header_overrides_oauth() {
    let m = start();
    ok(&m.run(&["auth", "login", "--http", &m.mcp_url]));
    let o = m.run(&[
        "--http",
        &m.mcp_url,
        "-H",
        "Authorization: Bearer manual",
        "tools",
    ]);
    assert!(!o.status.success());
    assert!(err(&o).contains("401"), "{}", err(&o));
    m.st(|s| {
        assert_eq!(
            s.mcp_auth_seen.last().unwrap().as_deref(),
            Some("Bearer manual")
        );
        assert_eq!(s.authorizes.len(), 1, "no login attempted");
    });
}

#[test]
fn refuses_authorization_server_without_pkce_s256() {
    let m = start();
    m.st(|s| s.s256 = false);
    let o = m.run(&["auth", "login", "--http", &m.mcp_url]);
    assert!(!o.status.success());
    assert!(err(&o).contains("PKCE"), "{}", err(&o));
    m.st(|s| assert!(s.authorizes.is_empty() && s.registrations.is_empty()));
}

#[test]
fn explains_missing_dynamic_client_registration() {
    let m = start();
    m.st(|s| s.dcr = false);
    let o = m.run(&["auth", "login", "--http", &m.mcp_url]);
    assert!(!o.status.success());
    let e = err(&o);
    assert!(
        e.contains("Dynamic Client Registration") && e.contains("client_id"),
        "{e}"
    );
}

#[test]
fn user_denying_access_is_reported() {
    let m = start();
    m.st(|s| s.deny = true);
    let o = m.run(&["auth", "login", "--http", &m.mcp_url]);
    assert!(!o.status.success());
    assert!(err(&o).contains("access_denied"), "{}", err(&o));
    assert!(!m.creds().exists() || m.creds_toml()["servers"].get(m.mcp_url.as_str()).is_none());
}

#[test]
fn server_that_does_not_need_auth_says_so() {
    let m = start();
    // a plain (non-OAuth) endpoint: login has nothing to do
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", l.local_addr().unwrap());
    serve(l, |_| {
        Resp::json(200, json!({"jsonrpc": "2.0", "id": 0, "result": {}}))
    });
    let o = m.run(&["auth", "login", "--http", &url]);
    assert!(!o.status.success());
    assert!(err(&o).contains("nothing to log in to"), "{}", err(&o));
}

#[test]
fn status_all_and_logout() {
    let m = start();
    ok(&m.run(&["auth", "login", "--http", &m.mcp_url]));

    let o = m.run(&["auth", "status", "--json"]);
    ok(&o);
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!(v[0]["server"], m.mcp_url);

    let o = m.run(&["auth", "logout", "--http", &m.mcp_url]);
    ok(&o);
    assert!(err(&o).contains("Logged out"), "{}", err(&o));
    assert!(m.creds_toml()["servers"].get(m.mcp_url.as_str()).is_none());
    let v: Value = serde_json::from_str(&out(
        &m.run(&["auth", "status", "--http", &m.mcp_url, "--json"])
    ))
    .unwrap();
    assert_eq!(v["authenticated"], false);

    // logout needs a target, or --all
    assert!(!m.run(&["auth", "logout"]).status.success());
    ok(&m.run(&["auth", "login", "--http", &m.mcp_url]));
    ok(&m.run(&["auth", "logout", "--all"]));
    assert_eq!(out(&m.run(&["auth", "status", "--json"])).trim(), "[]");
}

#[test]
fn login_prints_url_when_the_browser_cannot_be_launched() {
    let m = start();
    let mut child = m
        .command(&["auth", "login", "--http", &m.mcp_url])
        .env("MCP2CLI_BROWSER", "/nonexistent/browser")
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut seen = String::new();
    let mut url = None;
    for line in lines.by_ref() {
        let line = line.unwrap();
        seen.push_str(&line);
        seen.push('\n');
        if line.trim_start().starts_with("http://") {
            url = Some(line.trim().to_string());
            break;
        }
    }
    let url = url.unwrap_or_else(|| panic!("no URL printed:\n{seen}"));
    // act as the user's browser, by hand
    let status = Command::new(fake_browser().trim_matches('"'))
        .arg(&url)
        .status()
        .unwrap();
    assert!(status.success());
    let rest: Vec<String> = lines.map(|l| l.unwrap()).collect();
    let rest = rest.join("\n");
    assert!(child.wait().unwrap().success(), "{seen}\n{rest}");
    assert!(
        seen.contains("could not launch a browser") || rest.contains("could not launch a browser"),
        "{seen}\n{rest}"
    );
    assert!(rest.contains("Logged in"), "{rest}");
}

#[test]
fn credentials_path_can_come_from_the_config_file() {
    let m = start();
    let custom = m.dir.join("elsewhere/creds.toml");
    m.write_cfg(&format!("credentials = \"{}\"\n", custom.display()));
    let o = m
        .command(&["auth", "login", "--http", &m.mcp_url])
        .env_remove("MCP2CLI_CREDENTIALS")
        .output()
        .unwrap();
    ok(&o);
    assert!(custom.exists());
    assert!(!m.creds().exists());
}

#[test]
fn two_profiles_hold_independent_tokens() {
    let m = start();
    ok(&m.run(&["auth", "login", "--http", &m.mcp_url]));
    ok(&m.run(&["auth", "login", "--http", &m.mcp_url, "--profile", "work"]));
    let def_at = m.rec(&m.mcp_url)["access_token"]
        .as_str()
        .unwrap()
        .to_string();
    let work_key = format!("work::{}", m.mcp_url);
    let work_at = m.rec(&work_key)["access_token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(def_at, work_at);

    let o = m.run(&["auth", "status", "--json"]);
    ok(&o);
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    let rows = v.as_array().unwrap_or_else(|| panic!("{}", out(&o)));
    assert_eq!(rows.len(), 2);
    let profiles: Vec<&str> = rows
        .iter()
        .map(|x| x["profile"].as_str().unwrap())
        .collect();
    assert!(
        profiles.contains(&"default") && profiles.contains(&"work"),
        "{profiles:?}"
    );
    assert!(!out(&o).contains(&def_at) && !out(&o).contains(&work_at));

    let o = m.run(&["auth", "status", "--http", &m.mcp_url, "--json"]);
    ok(&o);
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 2, "{}", out(&o));

    let o = m.run(&[
        "auth",
        "status",
        "--http",
        &m.mcp_url,
        "--profile",
        "work",
        "--json",
    ]);
    ok(&o);
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["profile"], "work");
    assert_eq!(v["authenticated"], true);
    let text = out(&m.run(&["auth", "status", "--http", &m.mcp_url, "--profile", "work"]));
    assert!(
        text.contains("profile: work") && text.contains("logged in"),
        "{text}"
    );

    // each profile presents its own token
    ok(&m.run_env(
        &["--http", &m.mcp_url, "tools"],
        &[("MCP2CLI_INTERACTIVE", "0")],
    ));
    m.st(|s| {
        assert_eq!(
            s.mcp_auth_seen.last().unwrap().as_deref(),
            Some(format!("Bearer {def_at}").as_str())
        );
    });
    ok(&m.run_env(
        &["--http", &m.mcp_url, "--profile", "work", "tools"],
        &[("MCP2CLI_INTERACTIVE", "0")],
    ));
    m.st(|s| {
        assert_eq!(
            s.mcp_auth_seen.last().unwrap().as_deref(),
            Some(format!("Bearer {work_at}").as_str())
        );
    });
    // --account and $MCP2CLI_PROFILE are the same switch
    ok(&m.run_env(
        &["--http", &m.mcp_url, "--account", "work", "tools"],
        &[("MCP2CLI_INTERACTIVE", "0")],
    ));
    ok(&m.run_env(
        &["--http", &m.mcp_url, "tools"],
        &[("MCP2CLI_INTERACTIVE", "0"), ("MCP2CLI_PROFILE", "work")],
    ));
    m.st(|s| {
        assert_eq!(
            s.mcp_auth_seen.last().unwrap().as_deref(),
            Some(format!("Bearer {work_at}").as_str())
        );
    });

    let o = m.run(&["auth", "logout", "--http", &m.mcp_url, "--profile", "work"]);
    ok(&o);
    assert!(err(&o).contains("profile work"), "{}", err(&o));
    assert!(m.creds_toml()["servers"].get(&work_key).is_none());
    assert!(m.rec(&m.mcp_url).get("access_token").is_some());

    // leftover default profile still works
    ok(&m.run_env(
        &["--http", &m.mcp_url, "tools"],
        &[("MCP2CLI_INTERACTIVE", "0")],
    ));
}

#[test]
fn per_server_default_profile_and_overrides() {
    let m = start();
    m.write_cfg(&format!(
        r#"
[servers.remote]
http = "{mcp}"
profile = "work"
oauth = {{ scopes = ["mcp:read"] }}

[servers.remote.profiles.work]
headers = {{ X-Account = "work" }}

[servers.remote.profiles.home]
oauth = {{ scopes = ["mcp:write"] }}
"#,
        mcp = m.mcp_url
    ));
    ok(&m.run(&["auth", "login", "-s", "remote"]));
    let work_key = format!("work::{}", m.mcp_url);
    assert!(m.rec(&work_key).get("access_token").is_some());
    assert!(
        m.creds_toml()["servers"].get(&m.mcp_url).is_none(),
        "default profile must not be written when the server defaults to work"
    );

    ok(&m.run(&["auth", "login", "-s", "remote", "--profile", "home"]));
    assert!(
        m.rec(&format!("home::{}", m.mcp_url))
            .get("access_token")
            .is_some()
    );

    m.st(|s| {
        assert_eq!(s.authorizes[0]["scope"], "mcp:read");
        assert_eq!(s.authorizes[1]["scope"], "mcp:write");
        assert_eq!(s.authorizes.len(), 2);
    });

    // -s remote without --profile uses the work token
    let work_at = m.rec(&work_key)["access_token"]
        .as_str()
        .unwrap()
        .to_string();
    ok(&m.run_env(&["-s", "remote", "tools"], &[("MCP2CLI_INTERACTIVE", "0")]));
    m.st(|s| {
        assert_eq!(
            s.mcp_auth_seen.last().unwrap().as_deref(),
            Some(format!("Bearer {work_at}").as_str())
        );
    });
}

#[test]
fn non_interactive_flag_aliases_no_login_and_hint_includes_profile() {
    let m = start();
    let o = m.run(&[
        "--non-interactive",
        "--http",
        &m.mcp_url,
        "--profile",
        "work",
        "tools",
    ]);
    assert!(!o.status.success());
    assert_eq!(o.status.code(), Some(2));
    let e = err(&o);
    assert!(e.contains("401") && e.contains("authentication"), "{e}");
    assert!(
        e.contains("auth login --http") && e.contains("--profile work"),
        "{e}"
    );
    m.st(|s| assert!(s.authorizes.is_empty() && s.registrations.is_empty()));

    let o = m.run(&["--no-login", "--http", &m.mcp_url, "tools"]);
    assert!(!o.status.success());
    assert_eq!(o.status.code(), Some(2));
    let e = err(&o);
    assert!(e.contains("auth login --http"), "{e}");
    assert!(!e.contains("--profile"), "{e}");
}

#[test]
fn config_interactive_false_blocks_on_demand_login() {
    let m = start();
    m.write_cfg(&format!(
        "interactive = false\n[servers.remote]\nhttp = \"{}\"\n",
        m.mcp_url
    ));
    // $MCP2CLI_INTERACTIVE would override the config; leave it unset so config + no TTY apply.
    let o = m
        .command(&["-s", "remote", "tools"])
        .env_remove("MCP2CLI_INTERACTIVE")
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert_eq!(o.status.code(), Some(2));
    let e = err(&o);
    assert!(
        e.contains("401") && e.contains("auth login -s remote"),
        "{e}"
    );
    m.st(|s| assert!(s.authorizes.is_empty()));

    // explicit auth login still works (it is always an interactive command)
    ok(&m
        .command(&["auth", "login", "-s", "remote"])
        .env_remove("MCP2CLI_INTERACTIVE")
        .output()
        .unwrap());
    ok(&m
        .command(&["-s", "remote", "tools"])
        .env_remove("MCP2CLI_INTERACTIVE")
        .output()
        .unwrap());
}

// ---------------------------------------------------------------------------
// revocation, step-up, multiple authorization servers
// ---------------------------------------------------------------------------

#[test]
fn logout_revokes_tokens() {
    let m = start();
    ok(&m.run(&["auth", "login", "--http", &m.mcp_url]));
    let rec = m.rec(&m.mcp_url);
    let (at, rt) = (
        rec["access_token"].as_str().unwrap().to_string(),
        rec["refresh_token"].as_str().unwrap().to_string(),
    );
    let o = m.run(&["auth", "logout", "--http", &m.mcp_url]);
    ok(&o);
    assert!(err(&o).contains("Revoked"), "{}", err(&o));
    assert!(!err(&o).contains(&at) && !err(&o).contains(&rt));
    m.st(|s| {
        assert_eq!(s.revocations.len(), 2, "{:?}", s.revocations);
        assert_eq!(s.revocations[0]["token"], rt);
        assert_eq!(s.revocations[0]["token_type_hint"], "refresh_token");
        assert_eq!(s.revocations[1]["token"], at);
        assert_eq!(s.revocations[1]["token_type_hint"], "access_token");
        assert!(!s.access.contains_key(&at));
    });
    let v = m.creds_toml();
    assert!(
        v.get("servers")
            .and_then(|s| s.get(m.mcp_url.as_str()))
            .is_none()
    );
}

#[test]
fn logout_forgets_locally_when_revocation_fails() {
    let m = start();
    ok(&m.run(&["auth", "login", "--http", &m.mcp_url]));
    m.st(|s| s.revoke_fail = true);
    let o = m.run(&["auth", "logout", "--http", &m.mcp_url]);
    ok(&o);
    assert!(err(&o).contains("forgotten locally anyway"), "{}", err(&o));
    let v = m.creds_toml();
    assert!(
        v.get("servers")
            .and_then(|s| s.get(m.mcp_url.as_str()))
            .is_none()
    );

    // no revocation endpoint at all: nothing to call, still logged out
    let m = start();
    m.st(|s| s.revocation = false);
    ok(&m.run(&["auth", "login", "--http", &m.mcp_url]));
    let o = m.run(&["auth", "logout", "--http", &m.mcp_url]);
    ok(&o);
    m.st(|s| assert!(s.revocations.is_empty()));
}

#[test]
fn insufficient_scope_steps_up_interactively() {
    let m = start();
    ok(&m.run(&["auth", "login", "--http", &m.mcp_url]));
    let o = m.run(&["--http", &m.mcp_url, "call", "admin"]);
    ok(&o);
    assert!(out(&o).contains("admin ok"), "{}", out(&o));
    assert!(out(&o).contains("mcp:admin"), "{}", out(&o));
    assert!(err(&o).contains("more permissions"), "{}", err(&o));
    m.st(|s| {
        assert_eq!(s.authorizes.len(), 2);
        let scope = &s.authorizes[1]["scope"];
        assert!(scope.split(' ').any(|x| x == "mcp:admin"), "{scope}");
        assert!(scope.split(' ').any(|x| x == "mcp:read"), "{scope}");
    });
    // the new token is stored and reused
    let o = m.run_env(
        &["--http", &m.mcp_url, "call", "admin"],
        &[("MCP2CLI_INTERACTIVE", "0")],
    );
    ok(&o);
    m.st(|s| assert_eq!(s.authorizes.len(), 2));
}

#[test]
fn insufficient_scope_non_interactive_hint_and_login_scope() {
    let m = start();
    ok(&m.run(&["auth", "login", "--http", &m.mcp_url]));
    let o = m.run_env(
        &["--http", &m.mcp_url, "call", "admin"],
        &[("MCP2CLI_INTERACTIVE", "0")],
    );
    assert!(!o.status.success());
    let e = err(&o);
    assert!(e.contains("insufficient_scope") || e.contains("403"), "{e}");
    assert!(
        e.contains("--scope \"mcp:read mcp:write mcp:admin\""),
        "{e}"
    );
    m.st(|s| assert_eq!(s.authorizes.len(), 1));

    // follow the hint
    ok(&m.run(&[
        "auth",
        "login",
        "--http",
        &m.mcp_url,
        "--scope",
        "mcp:admin",
    ]));
    m.st(|s| {
        let scope = &s.authorizes[1]["scope"];
        assert!(
            scope.contains("mcp:admin") && scope.contains("mcp:read"),
            "{scope}"
        );
    });
    let o = m.run_env(
        &["--http", &m.mcp_url, "call", "admin"],
        &[("MCP2CLI_INTERACTIVE", "0")],
    );
    ok(&o);
}

#[test]
fn multiple_authorization_servers_first_that_works() {
    let m = start();
    // a dead authorization server listed first
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = format!("http://{}", l.local_addr().unwrap());
        drop(l);
        a
    };
    m.st(|s| s.extra_as = Some(dead.clone()));
    let o = m.run(&["auth", "login", "--http", &m.mcp_url]);
    ok(&o);
    assert!(
        err(&o).contains(&format!("using authorization server {}", m.as_url)),
        "{}",
        err(&o)
    );
    assert_eq!(
        m.rec(&m.mcp_url)["issuer"].as_str(),
        Some(m.as_url.as_str())
    );

    // pinned to the dead one in the config: clear error naming the setting
    m.write_cfg(&format!(
        "[servers.web]\nhttp = \"{}\"\noauth = {{ auth_server = \"{dead}\" }}\n",
        m.mcp_url
    ));
    let o = m.run(&["auth", "login", "-s", "web"]);
    assert!(!o.status.success());
    assert!(err(&o).contains(&dead), "{}", err(&o));
}
