//! End-to-end tests for background jobs and MCP tasks, against the stdio mock server.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

fn mock_server_path() -> PathBuf {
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

/// An isolated state directory + mock log per test.
struct Env {
    dir: PathBuf,
}

impl Env {
    fn new(name: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("mcp2cli-jobs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Env { dir }
    }
    fn log(&self) -> PathBuf {
        self.dir.join("mock.log")
    }
    fn log_text(&self) -> String {
        std::fs::read_to_string(self.log()).unwrap_or_default()
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mcp2cli"));
        c.args(args)
            .env("MCP2CLI_STATE_DIR", self.dir.join("state"))
            .env("MCP2CLI_CONFIG", self.dir.join("none.toml"))
            .env("MOCK_LOG", self.log())
            .env_remove("MCP2CLI_PROFILE")
            .env_remove("MOCK_NO_TASKS");
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }
    /// `mcp2cli --stdio <mock> --bg <args>`; returns the job id.
    fn start(&self, args: &[&str]) -> String {
        self.start_with(args, &[])
    }
    fn start_with(&self, args: &[&str], env: &[(&str, &str)]) -> String {
        let stdio = format!("\"{}\"", mock_server_path().display());
        let mut full = vec!["--stdio", stdio.as_str(), "--bg"];
        full.extend_from_slice(args);
        let mut c = self.cmd(&full);
        for (k, v) in env {
            c.env(k, v);
        }
        let o = c.output().unwrap();
        assert!(o.status.success(), "{}", err(&o));
        let text = out(&o);
        // With -o json the launcher prints the job object instead of the bare id.
        let id = match serde_json::from_str::<Value>(&text) {
            Ok(v) if v.is_object() => v["id"].as_str().unwrap().to_string(),
            _ => text.trim().to_string(),
        };
        assert_eq!(id.len(), 10, "unexpected id output: {id:?} / {}", err(&o));
        id
    }
    fn status_json(&self, id: &str) -> Value {
        let o = self.run(&["jobs", "status", id, "-o", "json"]);
        assert!(o.status.success(), "{}", err(&o));
        serde_json::from_str(&out(&o)).unwrap()
    }
    fn wait_until(&self, what: &str, mut f: impl FnMut() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "timed out waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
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

#[test]
fn background_call_uses_task_and_result_rerenders() {
    let env = Env::new("task");
    let id = env.start(&["call", "slow", "--arg", "seconds=0.5"]);

    let o = env.run(&["jobs", "list"]);
    assert!(out(&o).contains(&id), "{}", out(&o));
    assert!(out(&o).contains("call slow"), "{}", out(&o));

    let o = env.run(&["jobs", "wait", &id[..4]]);
    assert_eq!(o.status.code(), Some(0), "{}{}", out(&o), err(&o));
    assert!(out(&o).contains("succeeded"), "{}", out(&o));

    let o = env.run(&["jobs", "result", &id]);
    assert_eq!(o.status.code(), Some(0), "{}", err(&o));
    assert_eq!(out(&o).trim(), "slept 0.5s");

    let o = env.run(&[
        "jobs",
        "result",
        &id,
        "-o",
        "json",
        "--jq",
        ".content[0].text",
    ]);
    assert_eq!(out(&o).trim(), "\"slept 0.5s\"");

    let v = env.status_json(&id);
    assert_eq!(v["status"], "succeeded");
    assert_eq!(v["exit_code"], 0);
    assert_eq!(v["task"]["taskId"], "task-1");
    assert_eq!(v["task"]["status"], "completed");
    let log = env.log_text();
    assert!(log.contains("task-augmented slow ttl=86400000"), "{log}");
    assert!(
        log.contains("tasks/get") && log.contains("tasks/result"),
        "{log}"
    );

    let o = env.run(&["jobs", "logs", &id]);
    assert!(out(&o).contains("task task-1: completed"), "{}", out(&o));
    assert!(out(&o).contains("slept 0.5s"), "{}", out(&o));
}

#[test]
fn background_falls_back_without_task_support() {
    let env = Env::new("notask");
    let id = env.start_with(
        &["-o", "json", "call", "slow", "--arg", "seconds=0.2"],
        &[("MOCK_NO_TASKS", "1")],
    );
    let o = env.run(&["jobs", "result", &id, "--wait"]);
    assert_eq!(o.status.code(), Some(0), "{}", err(&o));
    // The job was started with -o json, which is the default for `jobs result`.
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["content"][0]["text"], "slept 0.2s");
    let s = env.status_json(&id);
    assert!(s.get("task").is_none(), "{s}");
    assert!(!env.log_text().contains("task-augmented"));
}

#[test]
fn cancel_task_backed_job_sends_tasks_cancel() {
    let env = Env::new("cancel-task");
    let id = env.start(&["call", "slow", "--arg", "seconds=30"]);
    env.wait_until("task to be created", || {
        env.status_json(&id)["task"]["taskId"].is_string()
    });
    let o = env.run(&["jobs", "cancel", &id]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains("canceled"), "{}", out(&o));
    let v = env.status_json(&id);
    assert_eq!(v["status"], "canceled");
    assert_eq!(v["exit_code"], 130);
    assert_eq!(v["task"]["status"], "cancelled");
    assert!(
        env.log_text().contains("cancelled task-1"),
        "{}",
        env.log_text()
    );

    let o = env.run(&["jobs", "result", &id]);
    assert_eq!(o.status.code(), Some(130));
    assert!(err(&o).contains("canceled"), "{}", err(&o));

    // Cancelling again is a no-op.
    let o = env.run(&["jobs", "cancel", &id]);
    assert!(o.status.success());
    assert!(out(&o).contains("already canceled"), "{}", out(&o));
}

#[test]
fn cancel_plain_call_sends_notifications_cancelled() {
    let env = Env::new("cancel-plain");
    let id = env.start(&["call", "slow", "--arg", "seconds=30", "--no-task"]);
    env.wait_until("tools/call to reach the server", || {
        env.log_text().contains("tools/call")
    });
    let o = env.run(&["jobs", "cancel", &id]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(env.status_json(&id)["status"], "canceled");
    env.wait_until("the mock to log the cancellation", || {
        env.log_text()
            .contains("notifications/cancelled requestId=")
    });
    assert!(!env.log_text().contains("task-augmented"));
}

#[test]
fn result_of_running_job_and_wait_timeout() {
    let env = Env::new("running");
    let id = env.start(&["call", "slow", "--arg", "seconds=30", "--no-task"]);
    let o = env.run(&["jobs", "result", &id]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("still"), "{}", err(&o));

    let o = env.run(&["jobs", "wait", &id, "--timeout", "1"]);
    assert_eq!(o.status.code(), Some(124), "{}", err(&o));
    assert!(err(&o).contains("timed out"), "{}", err(&o));

    let o = env.run(&["jobs", "rm", &id]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("--force"), "{}", err(&o));
    let o = env.run(&["jobs", "rm", "--force", &id]);
    assert!(o.status.success(), "{}", err(&o));
    let o = env.run(&["jobs", "status", &id]);
    assert_eq!(o.status.code(), Some(2));
}

#[cfg(unix)]
#[test]
fn dead_worker_is_marked_lost() {
    let env = Env::new("lost");
    let id = env.start(&["call", "slow", "--arg", "seconds=30", "--no-task"]);
    let mut pid = 0u64;
    env.wait_until("worker to record its pid", || {
        let v = env.status_json(&id);
        pid = v["pid"].as_u64().unwrap_or(0);
        v["status"] == "running" && v.get("started_at").is_some()
    });
    let ok = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap()
        .success();
    assert!(ok);
    env.wait_until("job to be marked lost", || {
        env.status_json(&id)["status"] == "lost"
    });
    let v = env.status_json(&id);
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("exited without recording"),
        "{v}"
    );
    let o = env.run(&["jobs", "result", &id]);
    assert_eq!(o.status.code(), Some(2));
    let o = env.run(&["jobs", "list", "--status", "lost", "-o", "json"]);
    let list: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
}

#[test]
fn failures_prefixes_prune_and_redaction() {
    let env = Env::new("misc");
    // A tool error: exit 1, result still rendered.
    let failing = env.start(&["call", "fail"]);
    let o = env.run(&["jobs", "wait", &failing]);
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    let o = env.run(&["jobs", "result", &failing]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(out(&o).trim(), "boom");

    // A protocol error: exit 2, message recorded.
    let bad = env.start(&["call", "nope"]);
    let o = env.run(&["jobs", "wait", &bad]);
    assert_eq!(o.status.code(), Some(2));
    assert!(
        env.status_json(&bad)["error"]
            .as_str()
            .unwrap()
            .contains("unknown tool 'nope'")
    );

    // Secrets passed with -e/--env/-H are not stored.
    let secret = env.start(&[
        "-e",
        "API_TOKEN=hunter2",
        "-H",
        "Authorization: Bearer s3cr3t",
        "call",
        "echo",
        "--arg",
        "message=hi",
    ]);
    env.run(&["jobs", "wait", &secret]);
    let state_dir = env.dir.join("state").join("jobs").join(&secret);
    for f in ["meta.json", "state.json"] {
        let text = std::fs::read_to_string(state_dir.join(f)).unwrap();
        assert!(
            !text.contains("hunter2") && !text.contains("s3cr3t"),
            "{f}: {text}"
        );
    }
    let argv = env.status_json(&secret)["argv"].to_string();
    assert!(argv.contains("API_TOKEN=<redacted>"), "{argv}");
    assert_eq!(env.run(&["jobs", "result", &secret]).stdout, b"hi\n");

    // Unknown id; an empty-ish ambiguous prefix (all ids are hex, so "" is rejected).
    let o = env.run(&["jobs", "status", "zzzz"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("no job matches"), "{}", err(&o));

    // Non-server commands cannot be backgrounded.
    let o = env.run(&["--bg", "servers"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("--background only applies"), "{}", err(&o));

    // Prune: nothing is older than 7d; --all-finished removes all three.
    let o = env.run(&["jobs", "prune"]);
    assert!(out(&o).contains("removed 0 job(s)"), "{}", out(&o));
    let o = env.run(&["jobs", "prune", "--all-finished", "-o", "json"]);
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["removed"].as_array().unwrap().len(), 3, "{v}");
    let o = env.run(&["jobs", "list"]);
    assert_eq!(out(&o).trim(), "No background jobs.");
    assert!(!Path::new(&state_dir).exists());
}

#[test]
fn background_read_and_prompt() {
    let env = Env::new("read");
    let read = env.start(&["read", "mock://a"]);
    let prompt = env.start(&["prompt", "greet", "--arg", "who=Ada"]);
    let o = env.run(&["jobs", "result", &read, "--wait"]);
    assert_eq!(out(&o).trim(), "resource body", "{}", err(&o));
    let o = env.run(&["jobs", "result", &prompt, "--wait", "-o", "json"]);
    let v: Value = serde_json::from_str(&out(&o)).unwrap();
    assert_eq!(v["messages"][0]["content"]["text"], "Hello Ada");
}

#[test]
fn synchronous_task_calls() {
    let env = Env::new("sync");
    let stdio = format!("\"{}\"", mock_server_path().display());
    // `report` requires task execution: used automatically.
    let o = env.run(&["--stdio", &stdio, "call", "report"]);
    assert!(o.status.success(), "{}", err(&o));
    assert_eq!(out(&o).trim(), "report ready");
    assert!(err(&o).contains("task task-1: completed"), "{}", err(&o));
    // `slow` is optional: plain call unless --task.
    let o = env.run(&["--stdio", &stdio, "call", "slow", "--arg", "seconds=0.1"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(!err(&o).contains("task "), "{}", err(&o));
    let o = env.run(&[
        "--stdio",
        &stdio,
        "call",
        "slow",
        "--arg",
        "seconds=0.1",
        "--task",
        "--task-ttl",
        "60",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(err(&o).contains("task task-"), "{}", err(&o));
    assert!(env.log_text().contains("ttl=60000"), "{}", env.log_text());
    // --task against a server without tasks: note + normal call.
    let o = env
        .cmd(&[
            "--stdio",
            &stdio,
            "call",
            "slow",
            "--arg",
            "seconds=0.1",
            "--task",
        ])
        .env("MOCK_NO_TASKS", "1")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        err(&o).contains("does not support MCP tasks"),
        "{}",
        err(&o)
    );
    assert_eq!(out(&o).trim(), "slept 0.1s");
}
