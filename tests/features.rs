//! End-to-end tests for elicitation, sampling, roots, saving binary results, list caching,
//! `doctor`, `watch`, Ctrl-C handling and the background job concurrency limit.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

fn mock_server_path() -> PathBuf {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_mcp2cli"));
    let p = bin
        .parent()
        .unwrap()
        .join("examples")
        .join(format!("mock_server{}", std::env::consts::EXE_SUFFIX));
    assert!(p.exists(), "mock server not built at {}", p.display());
    p
}

fn quoted_mock() -> String {
    format!("\"{}\"", mock_server_path().display())
}

/// An isolated config/state/cache directory + mock log per test.
struct Env {
    dir: PathBuf,
}

impl Env {
    fn new(name: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("mcp2cli-feat-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Env { dir }
    }
    fn path(&self, p: &str) -> PathBuf {
        self.dir.join(p)
    }
    fn log_text(&self) -> String {
        std::fs::read_to_string(self.path("mock.log")).unwrap_or_default()
    }
    fn clear_log(&self) {
        let _ = std::fs::remove_file(self.path("mock.log"));
    }
    /// Write servers.toml; `{mock}` is replaced with the TOML-quoted mock server path.
    fn config(&self, text: &str) {
        let mock = toml_str(&mock_server_path());
        std::fs::write(self.path("servers.toml"), text.replace("{mock}", &mock)).unwrap();
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mcp2cli"));
        c.args(args)
            .current_dir(&self.dir)
            .env("MCP2CLI_CONFIG", self.path("servers.toml"))
            .env("MCP2CLI_CREDENTIALS", self.path("credentials.toml"))
            .env("MCP2CLI_STATE_DIR", self.path("state"))
            .env("MCP2CLI_CACHE_DIR", self.path("cache"))
            .env("MCP2CLI_NO_UPDATE_CHECK", "1")
            .env("MOCK_LOG", self.path("mock.log"))
            .env_remove("MCP2CLI_PROFILE")
            .env_remove("MCP2CLI_INTERACTIVE")
            .env_remove("MCP2CLI_MAX_JOBS")
            .env_remove("MOCK_NO_SUBSCRIBE")
            .env_remove("MOCK_EXTRA_TOOL")
            .stdin(Stdio::null());
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }
    fn run_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = self.cmd(args);
        for (k, v) in env {
            c.env(k, v);
        }
        c.output().unwrap()
    }
    /// Run with `input` piped to stdin and `MCP2CLI_INTERACTIVE=1` (prompts read stdin lines).
    fn run_interactive(&self, args: &[&str], input: &str) -> Output {
        let mut child = self
            .cmd(args)
            .env("MCP2CLI_INTERACTIVE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        child.wait_with_output().unwrap()
    }
    /// `mcp2cli --stdio <mock> <args>`
    fn mock(&self, args: &[&str]) -> Output {
        self.mock_env(args, &[])
    }
    fn mock_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let m = quoted_mock();
        let mut full = vec!["--stdio", m.as_str()];
        full.extend_from_slice(args);
        self.run_env(&full, env)
    }
}

fn toml_str(p: &Path) -> String {
    format!("{:?}", p.display().to_string())
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}

/// A running `mock_server --http`; killed on drop.
struct HttpMock {
    child: Child,
    url: String,
}

impl HttpMock {
    fn start(env: &Env, extra: &[(&str, &str)]) -> HttpMock {
        let mut c = Command::new(mock_server_path());
        c.arg("--http")
            .env("MOCK_LOG", env.path("mock.log"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in extra {
            c.env(k, v);
        }
        let mut child = c.spawn().unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        HttpMock {
            child,
            url: line.trim().to_string(),
        }
    }
}

impl Drop for HttpMock {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------- elicitation

#[test]
fn elicitation_declined_when_not_interactive() {
    let e = Env::new("elicit-decline");
    let o = e.mock(&["call", "ask"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains("action=decline"), "{}", out(&o));
    assert!(err(&o).contains("not interactive"), "{}", err(&o));
    assert!(err(&o).contains("--elicit-json"), "{}", err(&o));
    assert!(e.log_text().contains("elicitation action=\"decline\""));
    // elicitation is advertised (and declined) so elicitation-only tools stay visible
    assert!(e.log_text().contains("\"elicitation\""), "{}", e.log_text());
}

#[test]
fn elicitation_scripted_answers() {
    let e = Env::new("elicit-json");
    let o = e.mock(&[
        "--elicit-json",
        r#"{"name":"Ada","color":"Blue","age":"36","api_token":"s3cr3t-value"}"#,
        "call",
        "ask",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    let s = out(&o);
    assert!(s.contains("action=accept"), "{s}");
    assert!(
        s.contains(r#""color":"blue""#),
        "enum matched case-insensitively: {s}"
    );
    assert!(s.contains(r#""age":36"#), "coerced to integer: {s}");
    assert!(!s.contains("s3cr3t-value") && !err(&o).contains("s3cr3t-value"));
    let log = e.log_text();
    assert!(log.contains("elicitation token-len=12"), "{log}");
    assert!(log.contains("\"elicitation\""), "advertised: {log}");

    // explicit decline, and from a file
    std::fs::write(e.path("answers.json"), r#"{"action":"decline"}"#).unwrap();
    let o = e.mock(&["--elicit-json", "answers.json", "call", "ask"]);
    assert!(out(&o).contains("action=decline"), "{}", out(&o));

    // a required field missing from the answers is an error answer, not a hang
    let o = e.mock(&["--elicit-json", r#"{"color":"red"}"#, "call", "ask"]);
    assert!(
        out(&o).contains("action=decline") || !o.status.success(),
        "{}",
        out(&o)
    );
    assert!(err(&o).contains("name"), "{}", err(&o));
}

#[test]
fn elicitation_interactive_masks_secrets() {
    let e = Env::new("elicit-tty");
    // y = answer now; name; color option 2; age; subscribe default; token; confirm
    let o = e.run_interactive(
        &["--stdio", &quoted_mock(), "call", "ask"],
        "y\nBob\n2\n40\n\nhunter22\ny\n",
    );
    assert!(o.status.success(), "{}", err(&o));
    let s = out(&o);
    assert!(s.contains("action=accept"), "{s}");
    assert!(
        s.contains(r#""name":"Bob""#) && s.contains(r#""color":"green""#),
        "{s}"
    );
    let se = err(&o);
    assert!(se.contains("api_token = ****"), "{se}");
    assert!(!se.contains("hunter22") && !s.contains("hunter22"));
    assert!(e.log_text().contains("elicitation token-len=8"));

    // cancel at the first question
    let o = e.run_interactive(&["--stdio", &quoted_mock(), "call", "ask"], "c\n");
    assert!(out(&o).contains("action=cancel"), "{}", out(&o));
}

#[test]
fn url_elicitation() {
    let e = Env::new("elicit-url");
    let o = e.mock(&["call", "ask_url"]);
    assert!(out(&o).contains("action=decline"), "{}", out(&o));
    assert!(
        err(&o).contains("https://auth.example.com/connect"),
        "{}",
        err(&o)
    );
    let o = e.mock(&["--elicit-json", r#"{"action":"accept"}"#, "call", "ask_url"]);
    assert!(out(&o).contains("action=accept"), "{}", out(&o));
    assert!(
        e.log_text().contains("url-elicitation action=accept"),
        "{}",
        e.log_text()
    );
}

#[test]
fn elicitation_over_http_sse() {
    let e = Env::new("elicit-http");
    let m = HttpMock::start(&e, &[]);
    let o = e.run(&[
        "--http",
        &m.url,
        "--elicit-json",
        r#"{"name":"Ada","color":"red"}"#,
        "call",
        "ask",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains(r#""name":"Ada""#), "{}", out(&o));
    let o = e.run(&["--http", &m.url, "call", "ask"]);
    assert!(out(&o).contains("action=decline"), "{}", out(&o));
}

// ---------------------------------------------------------------- sampling + roots

#[cfg(unix)]
#[test]
fn sampling_external_command() {
    let e = Env::new("sampling");
    // not configured: rejected with a clear message
    let o = e.mock(&["call", "sample"]);
    assert!(!o.status.success());
    assert!(
        out(&o).contains("no LLM") || err(&o).contains("no LLM"),
        "{}{}",
        out(&o),
        err(&o)
    );
    assert!(
        !e.log_text().contains("\"sampling\""),
        "not advertised: {}",
        e.log_text()
    );

    // a command: request JSON on stdin, plain text out
    let req = e.path("req.json");
    let cmd = format!("sh -c 'cat > {}; echo hello from llm'", req.display());
    let o = e.mock(&[
        "--sampling-cmd",
        &cmd,
        "call",
        "sample",
        "--arg",
        "prompt=hi",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        out(&o).contains("model=external text=hello from llm"),
        "{}",
        out(&o)
    );
    let sent: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&req).unwrap()).unwrap();
    assert_eq!(sent["messages"][0]["content"]["text"], "hi");
    assert!(e.log_text().contains("\"sampling\""));

    // configured in servers.toml with a JSON result
    e.config(
        r#"
[servers.m]
command = {mock}
sampling = { command = "echo '{\"content\":{\"type\":\"text\",\"text\":\"json\"},\"model\":\"m1\"}'" }
"#,
    );
    let o = e.run(&["-s", "m", "call", "sample"]);
    assert!(
        out(&o).contains("model=m1 text=json"),
        "{}{}",
        out(&o),
        err(&o)
    );

    // confirm = true but not interactive: rejected
    e.config(
        r#"
[servers.m]
command = {mock}
sampling = { command = "echo nope", confirm = true }
"#,
    );
    let o = e.run(&["-s", "m", "call", "sample"]);
    assert!(!o.status.success(), "{}", out(&o));
    assert!(
        e.log_text().contains("sampling error=-1"),
        "{}",
        e.log_text()
    );
    assert!(err(&o).contains("confirm = true"), "{}", err(&o));

    // confirm interactively
    let o = e.run_interactive(&["-s", "m", "call", "sample"], "y\n");
    assert!(out(&o).contains("text=nope"), "{}{}", out(&o), err(&o));
}

#[test]
fn roots_are_offered() {
    let e = Env::new("roots");
    // nothing configured: not advertised, the request fails with method-not-found
    let o = e.mock(&["call", "roots"]);
    assert!(out(&o).contains("roots error -32601"), "{}", out(&o));
    let o = e.mock(&["--root", ".", "call", "roots"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains("roots=file://"), "{}", out(&o));
    assert!(e.log_text().contains("\"roots\""));
}

// ---------------------------------------------------------------- saving binary results

#[test]
fn save_binary_content() {
    let e = Env::new("save");
    let o = e.mock(&["call", "media", "--save-dir", "out"]);
    assert!(o.status.success(), "{}", err(&o));
    let s = out(&o);
    assert!(s.contains("image saved to"), "{s}");
    for f in [
        "media-image.png",
        "media-audio.wav",
        "report.pdf",
        "evil.sh",
    ] {
        assert!(e.path("out").join(f).exists(), "{f} missing: {s}");
    }
    // the traversal name stayed inside the directory
    assert!(!e.dir.parent().unwrap().join("evil.sh").exists());
    let png = std::fs::read(e.path("out/media-image.png")).unwrap();
    assert_eq!(&png[1..4], b"PNG");

    // no overwrite: suffixes; --force reuses names
    let o = e.mock(&["call", "media", "--save-dir", "out", "-o", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    let p = v["content"][1]["savedTo"].as_str().unwrap();
    assert!(p.ends_with("media-image-2.png"), "{p}");
    assert!(v["content"][1].get("data").is_none());
    let o = e.mock(&[
        "call",
        "media",
        "--save-dir",
        "out",
        "--force",
        "-o",
        "json",
    ]);
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert!(
        v["content"][1]["savedTo"]
            .as_str()
            .unwrap()
            .ends_with("media-image.png")
    );

    // --force alone is an error
    let o = e.mock(&["call", "media", "--force"]);
    assert!(!o.status.success());

    // read a blob into the cwd
    let o = e.mock(&["read", "mock://blob", "--save"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(e.path("blob.png").exists(), "{}", err(&o));

    // without saving, the text output hints at --save-dir
    let o = e.mock(&["call", "media"]);
    assert!(out(&o).contains("--save-dir"), "{}", out(&o));
}

#[test]
fn save_background_job_result() {
    let e = Env::new("save-job");
    let m = quoted_mock();
    let o = e.run(&["--stdio", &m, "--bg", "call", "media"]);
    assert!(o.status.success(), "{}", err(&o));
    let id = out(&o).trim().to_string();
    let o = e.run(&["jobs", "result", &id, "--wait", "--save-dir", "jobout"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(e.path("jobout/report.pdf").exists(), "{}", err(&o));
}

// ---------------------------------------------------------------- cache

fn initializes(log: &str) -> usize {
    log.lines().filter(|l| l.trim() == "initialize").count()
}

#[test]
fn list_cache_with_ttl() {
    let e = Env::new("cache");
    e.config(
        r#"
cache_ttl = "10m"
[servers.m]
command = {mock}
"#,
    );
    let o = e.run(&["-s", "m", "tools", "--jq", "length"]);
    assert_eq!(out(&o).trim(), "12", "{}", err(&o));
    assert_eq!(initializes(&e.log_text()), 1);

    // served from the cache, without starting the server
    let o = e.run_env(
        &["-s", "m", "tools", "--jq", "length"],
        &[("MOCK_EXTRA_TOOL", "1")],
    );
    assert_eq!(out(&o).trim(), "12");
    let o = e.run(&["-s", "m", "describe", "add"]);
    assert!(out(&o).contains("add"), "{}", out(&o));
    assert_eq!(initializes(&e.log_text()), 1, "{}", e.log_text());

    // --refresh and --no-cache go to the server
    let o = e.run_env(
        &["-s", "m", "tools", "--refresh", "--jq", "length"],
        &[("MOCK_EXTRA_TOOL", "1")],
    );
    assert_eq!(out(&o).trim(), "13");
    let o = e.run(&["-s", "m", "tools", "--no-cache", "--jq", "length"]);
    assert_eq!(out(&o).trim(), "12");
    assert_eq!(initializes(&e.log_text()), 3);
    // --no-cache did not write: the cache still has 13
    let o = e.run(&["-s", "m", "tools", "--jq", "length"]);
    assert_eq!(out(&o).trim(), "13");

    // a call that finds a tool missing from the cached list refetches
    let o = e.run(&["-s", "m", "call", "add", "--arg", "a=1", "--arg", "b=2"]);
    assert!(o.status.success(), "{}", err(&o));

    // status / list_changed invalidation / clear
    let o = e.run(&["cache", "status", "-o", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v[0]["server"], "m");
    assert!(v[0]["lists"]["tools"]["fresh"].as_bool().unwrap());
    let cache_files: Vec<_> = std::fs::read_dir(e.path("cache/lists")).unwrap().collect();
    assert_eq!(cache_files.len(), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let f = cache_files[0].as_ref().unwrap().path();
        assert_eq!(
            std::fs::metadata(f).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    let o = e.run(&["-s", "m", "call", "mutate"]);
    assert!(o.status.success(), "{}", err(&o));
    let o = e.run(&["cache", "status", "-o", "json"]);
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert!(
        v.as_array().unwrap().is_empty() || v[0]["lists"].get("tools").is_none(),
        "{v}"
    );

    e.run(&["-s", "m", "tools"]);
    let o = e.run(&["cache", "clear", "-s", "m"]);
    assert!(o.status.success(), "{}", err(&o));
    let o = e.run(&["cache", "status"]);
    assert!(out(&o).contains("No cached lists"), "{}", out(&o));

    // ttl 0 for a server disables it
    e.config(
        r#"
cache_ttl = "10m"
[servers.m]
command = {mock}
cache_ttl = 0
"#,
    );
    e.clear_log();
    e.run(&["-s", "m", "tools"]);
    e.run(&["-s", "m", "tools"]);
    assert_eq!(initializes(&e.log_text()), 2);
}

// ---------------------------------------------------------------- doctor

#[test]
fn doctor_reports() {
    let e = Env::new("doctor");
    e.config(
        r#"
[servers.good]
command = {mock}
[servers.broken]
command = "/nonexistent/mcp-server"
[servers.needs]
command = {mock}
env = { API_KEY = { env = "MCP2CLI_TEST_SURELY_UNSET" } }
"#,
    );
    let o = e.run(&["doctor", "-s", "good"]);
    assert!(o.status.success(), "{}{}", out(&o), err(&o));
    let s = out(&o);
    assert!(s.contains("PASS") && s.contains("initialize ok"), "{s}");
    assert!(s.contains("2025-11-25"), "{s}");

    let o = e.run(&["doctor", "--all"]);
    assert_eq!(o.status.code(), Some(1), "{}", out(&o));
    let s = out(&o);
    assert!(s.contains("FAIL") && s.contains("hint:"), "{s}");
    assert!(s.contains("API_KEY"), "{s}");

    let o = e.run(&["doctor", "-s", "broken", "-o", "json"]);
    assert_eq!(o.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["ok"], false);
    assert!(v["summary"]["fail"].as_u64().unwrap() >= 1);
}

// ---------------------------------------------------------------- watch

#[test]
fn watch_subscribes_and_unsubscribes() {
    let e = Env::new("watch");
    let o = e.mock_env(
        &["watch", "mock://counter", "--count", "2"],
        &[("MOCK_TICK_MS", "100")],
    );
    assert!(o.status.success(), "{}", err(&o));
    let s = out(&o);
    assert!(s.contains("count=0") && s.contains("(update 2)"), "{s}");
    let log = e.log_text();
    assert!(log.contains("subscribe mock://counter"), "{log}");
    assert!(log.contains("unsubscribe mock://counter"), "{log}");

    let o = e.mock_env(
        &[
            "watch",
            "mock://counter",
            "--once",
            "-o",
            "json",
            "--jq",
            ".update",
        ],
        &[("MOCK_TICK_MS", "100")],
    );
    assert_eq!(out(&o).trim(), "0\n1", "{}", err(&o));

    // no subscriptions: clear error, or polling with --interval
    let o = e.mock_env(
        &["watch", "mock://counter", "--once"],
        &[("MOCK_NO_SUBSCRIBE", "1")],
    );
    assert!(!o.status.success());
    assert!(err(&o).contains("--interval"), "{}", err(&o));
    let o = e.mock_env(
        &[
            "--timeout",
            "1",
            "watch",
            "mock://a",
            "--interval",
            "0.2",
            "--count",
            "1",
        ],
        &[("MOCK_NO_SUBSCRIBE", "1")],
    );
    assert_eq!(o.status.code(), Some(124), "{}", err(&o));
    assert!(out(&o).contains("resource body"));
}

#[test]
fn watch_over_http_stream() {
    let e = Env::new("watch-http");
    let m = HttpMock::start(&e, &[("MOCK_TICK_MS", "100")]);
    let o = e.run(&[
        "--http",
        &m.url,
        "watch",
        "mock://counter",
        "--count",
        "2",
        "-o",
        "json",
        "--jq",
        ".contents[0].text",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o).trim(), "\"count=0\"\n\"count=1\"\n\"count=2\"");
    drop(m);

    // without the GET stream, updates still arrive or a clear error is printed
    let m = HttpMock::start(&e, &[("MOCK_TICK_MS", "100"), ("MOCK_NO_GET", "1")]);
    let o = e.run(&[
        "--http",
        &m.url,
        "--timeout",
        "3",
        "watch",
        "mock://counter",
        "--once",
    ]);
    assert!(
        o.status.success() || err(&o).contains("--interval"),
        "{}{}",
        out(&o),
        err(&o)
    );
}

#[test]
fn watch_cannot_run_in_background() {
    let e = Env::new("watch-bg");
    let o = e.mock(&["--bg", "watch", "mock://counter"]);
    assert!(!o.status.success());
}

// ---------------------------------------------------------------- Ctrl-C

/// Start `c`, wait until the mock log shows `needle` (the request reached the server, so
/// mcp2cli's Ctrl-C handler is installed), then send SIGINT.
#[cfg(unix)]
fn interrupt_when(e: &Env, mut c: Command, needle: &str) -> Output {
    let before = e.log_text().matches(needle).count();
    let child = c
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while e.log_text().matches(needle).count() <= before {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "never saw {needle}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_millis(200));
    let st = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(st.success());
    child.wait_with_output().unwrap()
}

#[cfg(unix)]
fn wait_for_log(e: &Env, needle: &str) -> String {
    let start = Instant::now();
    loop {
        let log = e.log_text();
        if log.contains(needle) || start.elapsed() > Duration::from_secs(5) {
            return log;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
#[test]
fn ctrl_c_cancels_request() {
    let e = Env::new("ctrlc");
    let m = HttpMock::start(&e, &[]);
    let c = e.cmd(&["--http", &m.url, "call", "slow", "--arg", "seconds=10"]);
    let o = interrupt_when(&e, c, "tools/call");
    assert_eq!(o.status.code(), Some(130), "{}", err(&o));
    let log = wait_for_log(&e, "requestId");
    assert!(log.contains("notifications/cancelled requestId="), "{log}");

    // as a task: tasks/cancel
    let c = e.cmd(&[
        "--http",
        &m.url,
        "call",
        "slow",
        "--task",
        "--arg",
        "seconds=10",
    ]);
    let o = interrupt_when(&e, c, "tools/call");
    assert_eq!(o.status.code(), Some(130), "{}", err(&o));
    let log = wait_for_log(&e, "tasks/cancel");
    assert!(log.contains("tasks/cancel"), "{log}");

    // stdio
    let c = e.cmd(&[
        "--stdio",
        &quoted_mock(),
        "call",
        "slow",
        "--arg",
        "seconds=10",
    ]);
    let o = interrupt_when(&e, c, "tools/call");
    assert_eq!(o.status.code(), Some(130), "{}", err(&o));
}

#[cfg(unix)]
#[test]
fn ctrl_c_stops_watch_cleanly() {
    let e = Env::new("ctrlc-watch");
    let c = e.cmd(&["--stdio", &quoted_mock(), "watch", "mock://counter"]);
    let o = interrupt_when(&e, c, "subscribe mock://counter");
    assert_eq!(o.status.code(), Some(0), "{}", err(&o));
    assert!(out(&o).contains("count=0"));
    let log = wait_for_log(&e, "unsubscribe mock://counter");
    assert!(log.contains("unsubscribe mock://counter"), "{log}");
}

// ---------------------------------------------------------------- job concurrency

#[test]
fn job_concurrency_limit_queues() {
    let e = Env::new("jobs-limit");
    e.config("[jobs]\nmax_concurrent = 1\n");
    let m = quoted_mock();
    let start = |secs: &str| {
        let o = e.run(&[
            "--stdio",
            &m,
            "--bg",
            "call",
            "slow",
            "--arg",
            &format!("seconds={secs}"),
        ]);
        assert!(o.status.success(), "{}", err(&o));
        out(&o).trim().to_string()
    };
    let status = |id: &str| {
        let o = e.run(&["jobs", "status", id, "-o", "json", "--jq", ".status"]);
        out(&o).trim().trim_matches('"').to_string()
    };
    let wait_for = |id: &str, want: &str| {
        let t = std::time::Instant::now();
        while status(id) != want {
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "{id} never became {want}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let a = start("3");
    wait_for(&a, "running");
    let b = start("1");
    wait_for(&b, "queued");
    assert_eq!(status(&a), "running");
    let o = e.run(&["jobs", "result", &b, "--wait"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains("slept 1s"));
    assert_eq!(status(&a), "succeeded");
}
