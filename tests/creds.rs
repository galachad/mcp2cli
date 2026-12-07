//! End-to-end tests for write-only stored credentials (`mcp2cli creds ...`).

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

const SECRET: &str = "S3CRET-default-7f3a9";
const SECRET_WORK: &str = "S3CRET-work-b81c2";

fn mock_server_path() -> PathBuf {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_mcp2cli"));
    bin.parent()
        .unwrap()
        .join("examples")
        .join(format!("mock_server{}", std::env::consts::EXE_SUFFIX))
}

/// Records every request's (lower-cased) header lines; answers MCP over plain JSON.
fn spawn_http_mock() -> (String, Arc<Mutex<Vec<Vec<String>>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let seen2 = seen.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut headers = vec![request_line.trim().to_ascii_lowercase()];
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
                headers.push(l.to_ascii_lowercase());
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).unwrap();
            seen2.lock().unwrap().push(headers);
            if request_line.starts_with("DELETE") {
                let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                continue;
            }
            let msg: Value = serde_json::from_slice(&body).unwrap_or_default();
            let id = msg["id"].clone();
            let resp = if id.is_null() {
                "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            } else {
                let result = match msg["method"].as_str().unwrap_or("") {
                    "initialize" => {
                        serde_json::json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"httpmock","version":"1"}})
                    }
                    _ => {
                        serde_json::json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]})
                    }
                };
                let b = serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}).to_string();
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                    b.len()
                )
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (url, seen)
}

struct Env {
    dir: PathBuf,
}

impl Env {
    fn new(name: &str, servers_toml: &str) -> Env {
        let dir =
            std::env::temp_dir().join(format!("mcp2cli-creds-e2e-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("servers.toml"), servers_toml).unwrap();
        Env { dir }
    }
    fn creds_file(&self) -> PathBuf {
        self.dir.join("credentials.toml")
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mcp2cli"));
        c.args(args)
            .env("MCP2CLI_CONFIG", self.dir.join("servers.toml"))
            .env("MCP2CLI_CREDENTIALS", self.creds_file())
            .env("MCP2CLI_STATE_DIR", self.dir.join("state"))
            .env_remove("MCP2CLI_PROFILE")
            .env_remove("MCP2CLI_INTERACTIVE");
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }
    /// Run with `input` on stdin.
    fn run_in(&self, args: &[&str], input: &str) -> Output {
        let mut child = self
            .cmd(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The command may fail (and exit) before reading stdin: ignore a broken pipe.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        child.wait_with_output().unwrap()
    }
    fn set(&self, args: &[&str], value: &str) -> Output {
        let mut full = vec!["creds"];
        full.extend_from_slice(args);
        full.push("--stdin");
        self.run_in(&full, &format!("{value}\n"))
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}
fn both(o: &Output) -> String {
    format!("{}{}", out(o), err(o))
}

fn http_config(url: &str) -> String {
    format!(
        "[servers.remote]\nhttp = \"{url}\"\nheaders = {{ X-Api-Key = \"from-config\", X-Config-Only = \"cfg\" }}\n\n\
         [servers.plain]\nhttp = \"{url}\"\n"
    )
}

fn count_with(seen: &Arc<Mutex<Vec<Vec<String>>>>, header: &str) -> (usize, usize) {
    let s = seen.lock().unwrap();
    (
        s.iter().filter(|r| r.iter().any(|h| h == header)).count(),
        s.len(),
    )
}

#[test]
fn stored_headers_are_sent_with_precedence_and_profile_isolation() {
    let (url, seen) = spawn_http_mock();
    let env = Env::new("send", &http_config(&url));

    // Stored value overrides the config header (case-insensitively); other config headers stay.
    let o = env.set(&["set-header", "x-api-key", "-s", "remote"], SECRET);
    assert!(o.status.success(), "{}", both(&o));
    assert!(
        err(&o).contains("overrides the 'x-api-key' header defined in the config"),
        "{}",
        err(&o)
    );
    let o = env.set(
        &[
            "set-header",
            "X-Api-Key",
            "-s",
            "remote",
            "--profile",
            "work",
        ],
        SECRET_WORK,
    );
    assert!(o.status.success(), "{}", both(&o));

    let o = env.run(&["-s", "remote", "tools"]);
    assert!(o.status.success(), "{}", both(&o));
    let (n, total) = count_with(
        &seen,
        &format!("x-api-key: {}", SECRET.to_ascii_lowercase()),
    );
    assert!(
        total > 0 && n == total,
        "stored header on every request: {n}/{total}"
    );
    assert_eq!(count_with(&seen, "x-api-key: from-config").0, 0);
    assert_eq!(
        count_with(&seen, "x-config-only: cfg").0,
        total,
        "config-only headers still sent"
    );

    // Another profile sends its own value, never the default one.
    seen.lock().unwrap().clear();
    let o = env.run(&["-s", "remote", "--profile", "work", "tools"]);
    assert!(o.status.success(), "{}", both(&o));
    let (n, total) = count_with(
        &seen,
        &format!("x-api-key: {}", SECRET_WORK.to_ascii_lowercase()),
    );
    assert!(total > 0 && n == total);
    assert_eq!(
        count_with(
            &seen,
            &format!("x-api-key: {}", SECRET.to_ascii_lowercase())
        )
        .0,
        0
    );

    // A profile without stored values falls back to the config header.
    seen.lock().unwrap().clear();
    let o = env.run(&["-s", "remote", "--profile", "nobody", "tools"]);
    assert!(o.status.success(), "{}", both(&o));
    let (n, total) = count_with(&seen, "x-api-key: from-config");
    assert!(total > 0 && n == total);

    // An explicit --header beats the stored value.
    seen.lock().unwrap().clear();
    let o = env.run(&["-s", "remote", "--header", "X-API-KEY: cli-wins", "tools"]);
    assert!(o.status.success(), "{}", both(&o));
    let (n, total) = count_with(&seen, "x-api-key: cli-wins");
    assert!(total > 0 && n == total);
    assert_eq!(
        count_with(
            &seen,
            &format!("x-api-key: {}", SECRET.to_ascii_lowercase())
        )
        .0,
        0
    );

    // Other servers are unaffected.
    seen.lock().unwrap().clear();
    let o = env.run(&["-s", "plain", "tools"]);
    assert!(o.status.success(), "{}", both(&o));
    assert_eq!(count_with(&seen, "x-api-key: from-config").0, 0);
    assert_eq!(
        count_with(
            &seen,
            &format!("x-api-key: {}", SECRET.to_ascii_lowercase())
        )
        .0,
        0
    );

    // `--http URL` has its own store key (the URL).
    let o = env.set(&["set-bearer", "--http", &url], "tok-for-url");
    assert!(o.status.success(), "{}", both(&o));
    seen.lock().unwrap().clear();
    let o = env.run(&["--http", &url, "tools"]);
    assert!(o.status.success(), "{}", both(&o));
    let (n, total) = count_with(&seen, "authorization: bearer tok-for-url");
    assert!(total > 0 && n == total);
}

#[test]
fn force_is_required_to_overwrite() {
    let (url, _seen) = spawn_http_mock();
    let env = Env::new("force", &http_config(&url));
    let o = env.set(&["set-header", "X-Key", "-s", "plain"], "first-value");
    assert!(o.status.success(), "{}", both(&o));
    let fp = |env: &Env| -> String {
        let o = env.run(&["creds", "list", "-o", "json", "--jq", ".[0].fingerprint"]);
        out(&o).trim().to_string()
    };
    let before = fp(&env);
    assert_eq!(before.trim_matches('"').len(), 8, "{before}");

    // Same name (any case), same server/profile: refused, even before asking for the value.
    let o = env.run(&["creds", "set-header", "x-key", "-s", "plain"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("--force"), "{}", err(&o));
    let o = env.set(&["set-header", "x-key", "-s", "plain"], "second-value");
    assert_eq!(o.status.code(), Some(2));
    assert!(!both(&o).contains("second-value") && !both(&o).contains("first-value"));
    assert_eq!(fp(&env), before, "value must be unchanged");

    // A different profile or name is not a conflict.
    assert!(
        env.set(
            &["set-header", "x-key", "-s", "plain", "--profile", "p2"],
            "v"
        )
        .status
        .success()
    );
    assert!(
        env.set(&["set-header", "X-Other", "-s", "plain"], "v")
            .status
            .success()
    );

    // --force replaces it.
    let o = env.set(
        &["set-header", "x-key", "-s", "plain", "--force"],
        "second-value",
    );
    assert!(o.status.success(), "{}", both(&o));
    assert!(out(&o).contains("replaced"), "{}", out(&o));
    assert_ne!(fp(&env), before);
}

#[test]
fn values_never_come_from_argv_and_non_interactive_never_prompts() {
    let (url, _seen) = spawn_http_mock();
    let env = Env::new("input", &http_config(&url));
    let o = env.run(&[
        "creds",
        "set-header",
        "X-Key",
        "-s",
        "plain",
        "--value",
        "argv-secret",
    ]);
    assert_eq!(o.status.code(), Some(2));
    assert!(
        err(&o).contains("refusing") && !both(&o).contains("argv-secret"),
        "{}",
        err(&o)
    );

    // No tty and no --stdio/--from-env: error instead of prompting.
    let o = env.run(&["creds", "set-header", "X-Key", "-s", "plain"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("not interactive"), "{}", err(&o));
    let o = env.run(&[
        "creds",
        "set-header",
        "X-Key",
        "-s",
        "plain",
        "--non-interactive",
    ]);
    assert_eq!(o.status.code(), Some(2));

    // Empty values and unusable env vars are rejected.
    let o = env.run_in(
        &["creds", "set-header", "X-Key", "-s", "plain", "--stdin"],
        "\n",
    );
    assert_eq!(o.status.code(), Some(2));
    let o = env
        .cmd(&[
            "creds",
            "set-header",
            "X-Key",
            "-s",
            "plain",
            "--from-env",
            "NOPE_NOT_SET",
        ])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("NOPE_NOT_SET"));
    let o = env.run_in(
        &["creds", "set-header", "X-Key", "-s", "plain", "--stdin"],
        "line1\nline2\n",
    );
    assert_eq!(
        o.status.code(),
        Some(2),
        "multi-line header values are invalid"
    );
    assert!(!both(&o).contains("line1"));

    // --from-env works, and the variable's value is not echoed.
    let o = env
        .cmd(&[
            "creds",
            "set-header",
            "X-Key",
            "-s",
            "plain",
            "--from-env",
            "MY_TOKEN_VAR",
        ])
        .env("MY_TOKEN_VAR", "env-secret-123")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", both(&o));
    assert!(!both(&o).contains("env-secret-123"));

    // Unknown servers, ad-hoc stdio, wrong kind.
    let o = env.set(&["set-header", "X", "-s", "ghost"], "v");
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("no server 'ghost'"), "{}", err(&o));
    let o = env.set(&["set-header", "X", "--stdio", "foo"], "v");
    assert_eq!(o.status.code(), Some(2));
    let o = env.set(&["set-env", "TOKEN", "-s", "plain"], "v");
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("HTTP server"), "{}", err(&o));
    let o = env.set(&["set-header", "bad name", "-s", "plain"], "v");
    assert_eq!(o.status.code(), Some(2));
}

#[test]
fn nothing_ever_prints_a_stored_value() {
    let (url, _seen) = spawn_http_mock();
    let env = Env::new("leak", &http_config(&url));
    let mut transcript = String::new();
    let mut record = |o: Output| {
        transcript.push_str(&both(&o));
        o
    };
    record(env.set(&["set-header", "X-Api-Key", "-s", "remote"], SECRET));
    record(env.set(
        &["set-bearer", "-s", "remote", "--profile", "work"],
        SECRET_WORK,
    ));
    // Second attempt without --force (error path), and with --force.
    record(env.set(&["set-header", "X-Api-Key", "-s", "remote"], SECRET_WORK));
    record(env.set(
        &["set-header", "X-Api-Key", "-s", "remote", "--force"],
        SECRET,
    ));

    for args in [
        vec!["creds", "list"],
        vec!["creds", "list", "-o", "json"],
        vec!["creds", "list", "-o", "toon"],
        vec!["creds", "ls", "-s", "remote", "--profile", "work"],
        vec!["auth", "status"],
        vec!["auth", "status", "-o", "json"],
        vec!["auth", "status", "-s", "remote"],
        vec![
            "auth",
            "status",
            "-s",
            "remote",
            "--profile",
            "work",
            "--json",
        ],
        vec!["servers"],
        vec!["-s", "remote", "info"],
        vec!["-s", "remote", "tools", "--json"],
        vec!["-s", "remote", "--profile", "work", "describe", "echo"],
        vec!["-s", "remote", "call", "nope"],
        vec!["creds", "unset-header", "does-not-exist", "-s", "remote"],
    ] {
        record(env.run(&args));
    }
    // Background job: argv/meta/state/logs/status/result files never contain the value.
    let o = env.run(&["-s", "remote", "--bg", "tools", "-o", "json"]);
    let id = serde_json::from_str::<Value>(&out(&o)).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    record(env.run(&["jobs", "wait", &id]));
    record(env.run(&["jobs", "status", &id]));
    record(env.run(&["jobs", "status", &id, "--remote", "-o", "json"]));
    record(env.run(&["jobs", "result", &id]));
    record(env.run(&["jobs", "logs", &id]));
    record(env.run(&["jobs", "list", "-o", "json"]));
    let job_dir = env.dir.join("state").join("jobs").join(&id);
    for entry in std::fs::read_dir(&job_dir).unwrap().flatten() {
        let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
        transcript.push_str(&text);
    }

    for secret in [SECRET, SECRET_WORK, &SECRET[..8], &SECRET_WORK[..8]] {
        assert!(
            !transcript.contains(secret),
            "secret fragment {secret:?} leaked:\n{transcript}"
        );
    }
    // The list shows names and fingerprints only.
    let o = env.run(&["creds", "list", "-o", "json"]);
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    let rows = v.as_array().unwrap();
    assert_eq!(rows.len(), 2, "{v}");
    for r in rows {
        let keys: Vec<&str> = r.as_object().unwrap().keys().map(String::as_str).collect();
        assert!(!keys.contains(&"value"), "{r}");
        assert_eq!(r["fingerprint"].as_str().unwrap().len(), 8);
    }
    // `auth status` lists header names.
    let o = env.run(&[
        "auth",
        "status",
        "-s",
        "remote",
        "--profile",
        "work",
        "-o",
        "json",
    ]);
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(
        v["stored_headers"],
        serde_json::json!(["Authorization"]),
        "{v}"
    );
    let o = env.run(&["auth", "status"]);
    assert!(out(&o).contains("stored headers: X-Api-Key"), "{}", out(&o));

    // The file itself is private (the one place the value lives).
    let text = std::fs::read_to_string(env.creds_file()).unwrap();
    assert!(text.contains(SECRET));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(env.creds_file())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn background_jobs_and_unset_use_stored_credentials() {
    let (url, seen) = spawn_http_mock();
    let env = Env::new("bg", &http_config(&url));
    assert!(
        env.set(&["set-bearer", "-s", "plain"], "bg-token-1")
            .status
            .success()
    );

    let o = env.run(&["-s", "plain", "--bg", "tools", "-o", "json"]);
    let id = serde_json::from_str::<Value>(&out(&o)).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let o = env.run(&["jobs", "result", &id, "--wait", "--timeout", "30"]);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let (n, total) = count_with(&seen, "authorization: bearer bg-token-1");
    assert!(
        total > 0 && n == total,
        "background worker used the stored bearer token"
    );

    // set-bearer accepts a token that already has the scheme.
    assert!(
        env.set(
            &["set-bearer", "-s", "plain", "--force"],
            "Bearer already-prefixed"
        )
        .status
        .success()
    );
    seen.lock().unwrap().clear();
    assert!(env.run(&["-s", "plain", "tools"]).status.success());
    assert_eq!(
        count_with(&seen, "authorization: bearer already-prefixed").0,
        seen.lock().unwrap().len()
    );

    // unset / rm
    assert!(
        env.set(&["set-header", "X-A", "-s", "plain"], "a")
            .status
            .success()
    );
    assert!(
        env.set(
            &["set-header", "X-B", "-s", "plain", "--profile", "p2"],
            "b"
        )
        .status
        .success()
    );
    let o = env.run(&["creds", "unset-header", "x-a", "-s", "plain"]);
    assert!(o.status.success(), "{}", both(&o));
    let o = env.run(&["creds", "unset-header", "x-a", "-s", "plain"]);
    assert_eq!(o.status.code(), Some(2));
    let o = env.run(&["creds", "rm", "-s", "plain"]);
    assert!(out(&o).contains("removed 1"), "{}", out(&o));
    let o = env.run(&["creds", "list", "-o", "json", "--jq", "length"]);
    assert_eq!(out(&o).trim(), "1", "only profile p2 remains");
    let o = env.run(&["creds", "rm", "-s", "plain", "--all-profiles"]);
    assert!(o.status.success(), "{}", both(&o));
    let o = env.run(&["creds", "list"]);
    assert!(out(&o).contains("No stored"), "{}", out(&o));
    let o = env.run(&["creds", "rm", "-s", "plain"]);
    assert_eq!(o.status.code(), Some(2));
    // Stored credentials cannot be backgrounded.
    assert_eq!(env.run(&["--bg", "creds", "list"]).status.code(), Some(2));
    // Sending after removal: no stored header any more.
    seen.lock().unwrap().clear();
    assert!(env.run(&["-s", "plain", "tools"]).status.success());
    assert_eq!(
        count_with(&seen, "authorization: bearer already-prefixed").0,
        0
    );
}

#[test]
fn stored_env_reaches_stdio_servers() {
    let mock = mock_server_path();
    let toml = format!(
        "[servers.local]\ncommand = '{}'\nenv = {{ MOCK_REPORT_ENV = \"API_TOKEN\", API_TOKEN = \"from-config\" }}\n",
        mock.display()
    );
    let env = Env::new("stdioenv", &toml);
    let log = env.dir.join("mock.log");
    let run = |args: &[&str]| env.cmd(args).env("MOCK_LOG", &log).output().unwrap();
    let o = run(&["-s", "local", "tools", "--jq", "length"]);
    assert!(o.status.success(), "{}", both(&o));
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("env API_TOKEN=from-config")
    );

    let o = env.set(&["set-env", "API_TOKEN", "-s", "local"], "env-secret-XYZ");
    assert!(o.status.success(), "{}", both(&o));
    assert!(!both(&o).contains("env-secret-XYZ"));
    let _ = std::fs::remove_file(&log);
    let o = run(&["-s", "local", "tools", "--jq", "length"]);
    assert!(o.status.success(), "{}", both(&o));
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(
        logged.contains("env API_TOKEN=env-secret-XYZ"),
        "stored env beats config: {logged}"
    );

    // --env beats stored.
    let _ = std::fs::remove_file(&log);
    assert!(
        run(&["-s", "local", "-e", "API_TOKEN=cli", "tools"])
            .status
            .success()
    );
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("env API_TOKEN=cli")
    );

    // A different profile does not get it.
    let _ = std::fs::remove_file(&log);
    assert!(
        run(&["-s", "local", "--profile", "other", "tools"])
            .status
            .success()
    );
    assert!(
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("env API_TOKEN=from-config")
    );

    // Same rules: no overwrite without --force; headers are refused for stdio servers.
    assert_eq!(
        env.set(&["set-env", "API_TOKEN", "-s", "local"], "x")
            .status
            .code(),
        Some(2)
    );
    assert!(
        env.set(&["set-env", "API_TOKEN", "-s", "local", "--force"], "y")
            .status
            .success()
    );
    let o = env.set(&["set-header", "X", "-s", "local"], "x");
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("stdio server"), "{}", err(&o));

    // Names (not values) show up in `auth status`; nothing leaks.
    let o = env.run(&["auth", "status", "-s", "local", "-o", "json"]);
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["stored_env"], serde_json::json!(["API_TOKEN"]), "{v}");
    assert!(!both(&o).contains("env-secret-XYZ"));
    let o = env.run(&["creds", "unset-env", "API_TOKEN", "-s", "local"]);
    assert!(o.status.success(), "{}", both(&o));
}

fn sourced_config(url: &str) -> String {
    format!(
        r#"
[servers.remote]
http = "{url}"
headers = {{ Authorization = {{ credential = "token", env = ["REMOTE_TOKEN", "ALT_TOKEN"], format = "Bearer {{}}" }}, "X-Optional" = {{ env = "OPTIONAL_KEY", required = false }}, "X-Extra-Store" = "from-config" }}

[servers.remote.profiles.work]
headers = {{ Authorization = {{ credential = "token", env = "WORK_TOKEN", format = "Bearer {{}}" }} }}

[servers.local]
command = "{mock}"
env = {{ MOCK_REPORT_ENV = "API_TOKEN", API_TOKEN = {{ credential = "API_TOKEN", env = "LOCAL_TOKEN" }} }}
"#,
        url = url,
        mock = mock_server_path().display()
    )
}

#[test]
fn sourced_store_wins_then_env_fallback_and_optional() {
    let (url, seen) = spawn_http_mock();
    let env = Env::new("sourced", &sourced_config(&url));
    const STORE: &str = "s3cret-store-aa11";
    const ENVV: &str = "s3cret-env-bb22";
    const WORK: &str = "s3cret-work-cc33";

    // Nothing stored, no env: required header fails, names only.
    let o = env.run(&["-s", "remote", "tools"]);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(
        err(&o).contains("REMOTE_TOKEN") && err(&o).contains("token"),
        "{}",
        err(&o)
    );
    assert!(!both(&o).contains(STORE) && !both(&o).contains(ENVV));

    // Env fallback (second var), formatted as Bearer.
    seen.lock().unwrap().clear();
    let o = env
        .cmd(&["-s", "remote", "tools"])
        .env("ALT_TOKEN", ENVV)
        .env_remove("REMOTE_TOKEN")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", both(&o));
    let (n, total) = count_with(
        &seen,
        &format!("authorization: bearer {}", ENVV.to_ascii_lowercase()),
    );
    assert!(
        total > 0 && n == total,
        "env fallback with format: {n}/{total}"
    );
    assert_eq!(count_with(&seen, "x-optional:").0, 0, "optional omitted");

    // Store wins over env, and set-header hint mentions the config entry.
    let o = env.set(&["set-header", "token", "-s", "remote"], STORE);
    assert!(o.status.success(), "{}", both(&o));
    assert!(
        err(&o).contains("store 'token' first") && err(&o).contains("REMOTE_TOKEN"),
        "{}",
        err(&o)
    );
    seen.lock().unwrap().clear();
    let o = env
        .cmd(&["-s", "remote", "tools"])
        .env("REMOTE_TOKEN", ENVV)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", both(&o));
    let (n, total) = count_with(
        &seen,
        &format!("authorization: bearer {}", STORE.to_ascii_lowercase()),
    );
    assert!(total > 0 && n == total, "store wins: {n}/{total}");
    assert_eq!(
        count_with(
            &seen,
            &format!("authorization: bearer {}", ENVV.to_ascii_lowercase())
        )
        .0,
        0
    );
    // Auto-applied stored headers that are not sourced still work; the sourced
    // Authorization is not also sent raw (would be missing the Bearer prefix).
    assert_eq!(
        count_with(
            &seen,
            &format!("authorization: {}", STORE.to_ascii_lowercase())
        )
        .0,
        0
    );

    // Profile overlay uses WORK_TOKEN, not REMOTE_TOKEN, and its own store slot.
    seen.lock().unwrap().clear();
    let o = env
        .cmd(&["-s", "remote", "--profile", "work", "tools"])
        .env("WORK_TOKEN", WORK)
        .env("REMOTE_TOKEN", ENVV)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", both(&o));
    let (n, total) = count_with(
        &seen,
        &format!("authorization: bearer {}", WORK.to_ascii_lowercase()),
    );
    assert!(total > 0 && n == total, "work profile env: {n}/{total}");

    // CLI --header still wins.
    seen.lock().unwrap().clear();
    let o = env.run(&[
        "-s",
        "remote",
        "--header",
        "Authorization: Bearer cli-wins",
        "tools",
    ]);
    assert!(o.status.success(), "{}", both(&o));
    assert_eq!(
        count_with(&seen, "authorization: bearer cli-wins").0,
        seen.lock().unwrap().len()
    );

    // Optional present when the env is set.
    seen.lock().unwrap().clear();
    let o = env
        .cmd(&["-s", "remote", "tools"])
        .env("OPTIONAL_KEY", "opt-1")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", both(&o));
    assert!(count_with(&seen, "x-optional: opt-1").0 > 0);

    // info / auth status / creds list show source, never values.
    let o = env
        .cmd(&["-s", "remote", "info", "-o", "json"])
        .env_remove("REMOTE_TOKEN")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", both(&o));
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    let sources = v["credentialSources"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        sources
            .iter()
            .any(|s| s["name"] == "Authorization" && s["source"] == "store"),
        "{v}"
    );
    assert!(
        sources
            .iter()
            .any(|s| s["name"] == "X-Optional" && s["source"] == "missing"),
        "{v}"
    );
    let dump = format!("{v}");
    assert!(
        !dump.contains(STORE) && !dump.contains(ENVV) && !dump.contains(WORK),
        "{dump}"
    );

    let o = env.run(&["auth", "status", "-s", "remote", "-o", "json"]);
    let text = both(&o);
    assert!(o.status.success(), "{text}");
    assert!(
        text.contains("credential_sources") || text.contains("store"),
        "{text}"
    );
    assert!(!text.contains(STORE));

    let o = env.run(&["creds", "list", "-s", "remote"]);
    assert!(
        out(&o).contains("store") && !both(&o).contains(STORE),
        "{}",
        both(&o)
    );
}

#[test]
fn sourced_env_stdio_and_background_job_fallback() {
    let (url, seen) = spawn_http_mock();
    let env = Env::new("srcbg", &sourced_config(&url));
    const ENVV: &str = "s3cret-bg-env-dd44";
    const LOCAL: &str = "s3cret-local-ee55";

    // Background job: no store, env is set on the launcher and inherited by the worker.
    let o = env
        .cmd(&["-s", "remote", "--bg", "tools", "-o", "json"])
        .env("REMOTE_TOKEN", ENVV)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", both(&o));
    let id = serde_json::from_str::<Value>(&out(&o)).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let o = env.run(&["jobs", "result", &id, "--wait", "--timeout", "30"]);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let (n, total) = count_with(
        &seen,
        &format!("authorization: bearer {}", ENVV.to_ascii_lowercase()),
    );
    assert!(
        total > 0 && n == total,
        "worker used env fallback: {n}/{total}"
    );

    let mut transcript = both(&o);
    transcript.push_str(&out(&env.run(&["jobs", "status", &id, "-o", "json"])));
    transcript.push_str(&out(&env.run(&["jobs", "logs", &id])));
    let job_dir = env.dir.join("state").join("jobs").join(&id);
    for entry in std::fs::read_dir(&job_dir).unwrap().flatten() {
        transcript.push_str(&std::fs::read_to_string(entry.path()).unwrap_or_default());
    }
    assert!(!transcript.contains(ENVV), "secret leaked:\n{transcript}");

    // Stdio: store-then-env for API_TOKEN.
    let log = env.dir.join("mock.log");
    let o = env
        .cmd(&["-s", "local", "tools", "--jq", "length"])
        .env("MOCK_LOG", &log)
        .env_remove("LOCAL_TOKEN")
        .output()
        .unwrap();
    assert_eq!(
        o.status.code(),
        Some(2),
        "required env missing: {}",
        both(&o)
    );
    assert!(
        err(&o).contains("LOCAL_TOKEN") && err(&o).contains("API_TOKEN"),
        "{}",
        err(&o)
    );
    assert!(!both(&o).contains(LOCAL));

    let _ = std::fs::remove_file(&log);
    let o = env
        .cmd(&["-s", "local", "tools", "--jq", "length"])
        .env("MOCK_LOG", &log)
        .env("LOCAL_TOKEN", LOCAL)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", both(&o));
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(
        logged.contains(&format!("env API_TOKEN={LOCAL}")),
        "{logged}"
    );
    assert!(!out(&o).contains(LOCAL));
}
