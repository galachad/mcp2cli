//! Local background jobs: `--background` spawns a detached copy of mcp2cli whose state lives in
//! `<state dir>/jobs/<id>/`:
//!
//! - `meta.json`   written once by the launcher (id, redacted argv, server, profile, pid, …)
//! - `state.json`  written by the worker (status, timestamps, exit code, error, remote task)
//! - `output.log`  the worker's stdout + stderr
//! - `result.json` the command's raw JSON result, so `jobs result` can re-render it
//! - `cancel`      created by `jobs cancel` to ask the worker to stop cooperatively
//!
//! Splitting launcher-owned and worker-owned files avoids read-modify-write races.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Exit code of a canceled job (like a process stopped by SIGINT).
pub const EXIT_CANCELED: u8 = 130;
/// Exit code of `jobs wait` / `jobs result --wait` when the timeout expires (like timeout(1)).
pub const EXIT_TIMEOUT: u8 = 124;
/// Env var that turns a mcp2cli process into the worker of the job in that directory.
pub const JOB_DIR_ENV: &str = "MCP2CLI_JOB_DIR";
/// Env var telling a worker how many jobs may run at once (set by the launcher).
pub const JOB_SLOTS_ENV: &str = "MCP2CLI_JOB_SLOTS";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Queued,
    Running,
    Succeeded,
    Failed,
    Canceled,
    /// The worker process disappeared without recording a result.
    Lost,
}

impl Status {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Status::Queued | Status::Running)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Queued => "queued",
            Status::Running => "running",
            Status::Succeeded => "succeeded",
            Status::Failed => "failed",
            Status::Canceled => "canceled",
            Status::Lost => "lost",
        }
    }
}

/// How to reach the server again (for `jobs status --remote` / remote task cancel).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Selector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdio: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Meta {
    pub id: String,
    pub created_at: String,
    pub created_unix: u64,
    /// The command line, with header and env values redacted.
    pub argv: Vec<String>,
    /// Subcommand (`call`, `read`, …) and its main operand (tool name, URI, …).
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Human-readable server label: config name, URL or stdio command.
    pub server: String,
    pub selector: Selector,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Output format and jq filter the job was started with (defaults for `jobs result`).
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jq: Option<String>,
    pub version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct State {
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Last known MCP task object (`taskId`, `status`, `statusMessage`, …) for task-backed calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<Value>,
}

impl State {
    fn new(status: Status) -> Self {
        State {
            status,
            pid: None,
            started_at: None,
            started_unix: None,
            finished_at: None,
            finished_unix: None,
            exit_code: None,
            error: None,
            task: None,
        }
    }
}

/// A job as loaded from disk.
#[derive(Clone, Debug)]
pub struct Job {
    pub dir: PathBuf,
    pub meta: Meta,
    pub state: Option<State>,
}

impl Job {
    pub fn status(&self) -> Status {
        self.state.as_ref().map_or(Status::Queued, |s| s.status)
    }
    pub fn pid(&self) -> Option<u32> {
        self.state.as_ref().and_then(|s| s.pid).or(self.meta.pid)
    }
    pub fn exit_code(&self) -> Option<i32> {
        self.state.as_ref().and_then(|s| s.exit_code)
    }
    pub fn task_id(&self) -> Option<String> {
        self.state
            .as_ref()
            .and_then(|s| s.task.as_ref())
            .and_then(|t| t.get("taskId"))
            .and_then(Value::as_str)
            .map(String::from)
    }
    pub fn task_status(&self) -> Option<String> {
        self.state
            .as_ref()
            .and_then(|s| s.task.as_ref())
            .and_then(|t| t.get("status"))
            .and_then(Value::as_str)
            .map(String::from)
    }
    pub fn log_path(&self) -> PathBuf {
        self.dir.join("output.log")
    }
    pub fn result_path(&self) -> PathBuf {
        self.dir.join("result.json")
    }
    /// Seconds since the job finished (or was created, if it never finished).
    pub fn finished_or_created_unix(&self) -> u64 {
        self.state
            .as_ref()
            .and_then(|s| s.finished_unix)
            .unwrap_or(self.meta.created_unix)
    }

    /// JSON view used by `jobs list/status/wait`.
    pub fn to_value(&self) -> Value {
        let mut v = serde_json::json!({
            "id": self.meta.id,
            "status": self.status().as_str(),
            "command": self.meta.command,
            "server": self.meta.server,
            "created_at": self.meta.created_at,
        });
        let m = v.as_object_mut().expect("object");
        if let Some(t) = &self.meta.target {
            m.insert("target".into(), t.clone().into());
        }
        if let Some(p) = &self.meta.profile {
            m.insert("profile".into(), p.clone().into());
        }
        if let Some(p) = self.pid() {
            m.insert("pid".into(), p.into());
        }
        if let Some(s) = &self.state {
            if let Some(x) = &s.started_at {
                m.insert("started_at".into(), x.clone().into());
            }
            if let Some(x) = &s.finished_at {
                m.insert("finished_at".into(), x.clone().into());
            }
            if let Some(x) = s.exit_code {
                m.insert("exit_code".into(), x.into());
            }
            if let Some(x) = &s.error {
                m.insert("error".into(), x.clone().into());
            }
            if let Some(x) = &s.task {
                m.insert("task".into(), x.clone());
            }
        }
        m.insert("argv".into(), self.meta.argv.clone().into());
        m.insert("dir".into(), self.dir.display().to_string().into());
        v
    }
}

// ---------------------------------------------------------------------------
// Paths, ids, time
// ---------------------------------------------------------------------------

/// `$MCP2CLI_STATE_DIR`, else `$XDG_STATE_HOME/mcp2cli`, else `~/.local/state/mcp2cli`
/// (`%LOCALAPPDATA%\mcp2cli\state` on Windows).
pub fn state_dir() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("MCP2CLI_STATE_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    if cfg!(windows) {
        if let Some(p) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(p).join("mcp2cli").join("state"));
        }
    }
    if let Some(p) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(p).join("mcp2cli"));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .context("cannot determine the state directory; set MCP2CLI_STATE_DIR")?;
    Ok(PathBuf::from(home)
        .join(".local")
        .join("state")
        .join("mcp2cli"))
}

pub fn jobs_dir() -> Result<PathBuf> {
    Ok(state_dir()?.join("jobs"))
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Format a Unix timestamp as RFC 3339 UTC (`2026-12-06T14:29:00Z`).
pub fn rfc3339(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    )
}

/// Compact age like `42s`, `5m`, `3h`, `2d`.
pub fn human_age(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// Parse `90`, `30s`, `15m`, `12h`, `7d`, `2w` into a duration.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    let (num, unit) = match s.find(|c: char| !c.is_ascii_digit()) {
        Some(i) => s.split_at(i),
        None => (s, "s"),
    };
    let n: u64 = num
        .parse()
        .with_context(|| format!("invalid duration '{s}' (try 30s, 15m, 12h, 7d)"))?;
    let mult = match unit.trim() {
        "s" | "sec" | "secs" => 1,
        "m" | "min" | "mins" => 60,
        "h" | "hr" | "hrs" => 3600,
        "d" | "day" | "days" => 86_400,
        "w" | "week" | "weeks" => 7 * 86_400,
        other => bail!("invalid duration unit '{other}' in '{s}' (use s, m, h, d or w)"),
    };
    Ok(Duration::from_secs(n.saturating_mul(mult)))
}

/// A short random id: 10 lowercase hex characters (40 bits).
pub fn new_id() -> Result<String> {
    let mut buf = [0u8; 5];
    getrandom::fill(&mut buf).map_err(|e| anyhow!("cannot get random bytes: {e}"))?;
    Ok(buf.iter().fold(String::new(), |mut s, b| {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
        s
    }))
}

// ---------------------------------------------------------------------------
// Redaction
// ---------------------------------------------------------------------------

const REDACTED: &str = "<redacted>";

fn redact_header(h: &str) -> String {
    match h.split_once(':') {
        Some((name, _)) => format!("{}: {REDACTED}", name.trim()),
        None => REDACTED.to_string(),
    }
}

fn redact_env(e: &str) -> String {
    match e.split_once('=') {
        Some((k, _)) => format!("{k}={REDACTED}"),
        None => REDACTED.to_string(),
    }
}

/// Inline `--elicit-json` answers may hold secrets; file names and `-` are kept.
fn redact_inline_json(v: &str) -> String {
    let t = v.trim_start();
    if t.starts_with('{') || t.starts_with('[') {
        REDACTED.to_string()
    } else {
        v.to_string()
    }
}

/// Copy of a command line safe to store: `--header`/`-H` and `--env`/`-e` values are redacted.
pub fn redact_argv(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-H" | "--header" => {
                out.push(a.clone());
                if let Some(v) = it.next() {
                    out.push(redact_header(v));
                }
            }
            "-e" | "--env" => {
                out.push(a.clone());
                if let Some(v) = it.next() {
                    out.push(redact_env(v));
                }
            }
            "--elicit-json" => {
                out.push(a.clone());
                if let Some(v) = it.next() {
                    out.push(redact_inline_json(v));
                }
            }
            _ if a.starts_with("--elicit-json=") => out.push(format!(
                "--elicit-json={}",
                redact_inline_json(&a["--elicit-json=".len()..])
            )),
            _ if a.starts_with("--header=") => out.push(format!(
                "--header={}",
                redact_header(&a["--header=".len()..])
            )),
            _ if a.starts_with("--env=") => {
                out.push(format!("--env={}", redact_env(&a["--env=".len()..])))
            }
            _ if a.starts_with("-H") && a.len() > 2 => {
                out.push(format!("-H{}", redact_header(&a[2..])))
            }
            _ if a.starts_with("-e") && a.len() > 2 => {
                out.push(format!("-e{}", redact_env(&a[2..])))
            }
            _ => out.push(a.clone()),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Loading, resolving, liveness
// ---------------------------------------------------------------------------

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut data = serde_json::to_vec_pretty(value)?;
    data.push(b'\n');
    crate::creds::write_atomic_private(path, &data)
        .with_context(|| format!("cannot write {}", path.display()))
}

pub fn load(dir: &Path) -> Result<Job> {
    let meta_path = dir.join("meta.json");
    let meta: Meta = serde_json::from_slice(
        &std::fs::read(&meta_path)
            .with_context(|| format!("cannot read {}", meta_path.display()))?,
    )
    .with_context(|| format!("invalid {}", meta_path.display()))?;
    let state = match std::fs::read(dir.join("state.json")) {
        Ok(b) => serde_json::from_slice(&b).ok(),
        Err(_) => None,
    };
    Ok(Job {
        dir: dir.to_path_buf(),
        meta,
        state,
    })
}

/// All jobs, oldest first. Unreadable entries are skipped.
pub fn list_all() -> Result<Vec<Job>> {
    let dir = jobs_dir()?;
    let mut jobs = Vec::new();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Ok(jobs);
    };
    for entry in rd.flatten() {
        if entry.path().join("meta.json").exists() {
            if let Ok(j) = load(&entry.path()) {
                jobs.push(j);
            }
        }
    }
    jobs.sort_by(|a, b| (a.meta.created_unix, &a.meta.id).cmp(&(b.meta.created_unix, &b.meta.id)));
    Ok(jobs)
}

/// Find a job by id or unique id prefix.
pub fn resolve(prefix: &str) -> Result<Job> {
    let prefix = prefix.trim().to_ascii_lowercase();
    if prefix.is_empty() {
        bail!("empty job id");
    }
    let all = list_all()?;
    if let Some(j) = all.iter().find(|j| j.meta.id == prefix) {
        return Ok(j.clone());
    }
    let matches: Vec<&Job> = all
        .iter()
        .filter(|j| j.meta.id.starts_with(&prefix))
        .collect();
    match matches.as_slice() {
        [] => bail!("no job matches '{prefix}' (see `mcp2cli jobs list`)"),
        [one] => Ok((*one).clone()),
        many => bail!(
            "job id '{prefix}' is ambiguous: {}",
            many.iter()
                .map(|j| j.meta.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Is a process with this pid still running? (Zombies count as dead.)
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            // Format: "pid (comm) S ..."; comm may contain spaces/parens, so use the last ')'.
            if let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) {
                if matches!(rest.trim_start().chars().next(), Some('Z') | Some('X')) {
                    return false;
                }
            }
        }
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(windows)]
    {
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

/// Terminate a job's worker and its children (process group on Unix, tree on Windows).
pub fn kill_tree(pid: u32) {
    #[cfg(unix)]
    {
        let quiet = |args: &[&str]| {
            std::process::Command::new("kill")
                .args(args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        let group = format!("-{pid}");
        if !quiet(&["-TERM", "--", &group]) {
            quiet(&["-TERM", &pid.to_string()]);
        }
        for _ in 0..20 {
            if !pid_alive(pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if !quiet(&["-KILL", "--", &group]) {
            quiet(&["-KILL", &pid.to_string()]);
        }
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
    }
}

/// Write a terminal state on behalf of a worker that can no longer do it itself.
pub fn force_state(job: &mut Job, status: Status, exit_code: i32, error: String) -> Result<()> {
    let mut st = job.state.clone().unwrap_or_else(|| State::new(status));
    st.status = status;
    st.exit_code = Some(exit_code);
    st.error = Some(error);
    let now = now_unix();
    st.finished_unix = Some(now);
    st.finished_at = Some(rfc3339(now));
    write_json(&job.dir.join("state.json"), &st)?;
    job.state = Some(st);
    Ok(())
}

/// A queued job whose launcher never recorded a pid is considered lost after this long.
const QUEUED_GRACE_SECS: u64 = 30;

/// If the job claims to be queued/running but its process is gone, mark it `lost`.
pub fn refresh(job: &mut Job) -> Result<()> {
    if job.status().is_terminal() {
        return Ok(());
    }
    let dead = match job.pid() {
        Some(pid) => !pid_alive(pid),
        None => now_unix().saturating_sub(job.meta.created_unix) > QUEUED_GRACE_SECS,
    };
    if !dead {
        return Ok(());
    }
    // The worker may have finished between our read and the liveness check.
    if let Ok(fresh) = load(&job.dir) {
        if fresh.status().is_terminal() {
            *job = fresh;
            return Ok(());
        }
    }
    let msg = match job.pid() {
        Some(pid) => format!(
            "worker process {pid} exited without recording a result (see `mcp2cli jobs logs {}`)",
            job.meta.id
        ),
        None => "the job never started".to_string(),
    };
    force_state(job, Status::Lost, 2, msg)
}

pub fn cancel_requested(dir: &Path) -> bool {
    dir.join("cancel").exists()
}

pub fn request_cancel(job: &Job) -> Result<()> {
    std::fs::write(job.dir.join("cancel"), b"cancel\n")
        .with_context(|| format!("cannot write {}", job.dir.join("cancel").display()))
}

// ---------------------------------------------------------------------------
// Launching
// ---------------------------------------------------------------------------

/// What the launcher knows about the command being backgrounded.
pub struct Launch {
    pub command: String,
    pub target: Option<String>,
    pub server: String,
    pub selector: Selector,
    pub profile: Option<String>,
    pub output: String,
    pub jq: Option<String>,
    /// `jobs.max_concurrent`: the worker waits (status `queued`) until a slot is free.
    pub max_concurrent: Option<u32>,
}

/// Arguments for the worker: our own argv minus `--background`/`--bg`, plus `--non-interactive`.
pub fn worker_args(args: &[String]) -> Vec<String> {
    let mut out: Vec<String> = args
        .iter()
        .filter(|a| !matches!(a.as_str(), "--background" | "--bg"))
        .cloned()
        .collect();
    out.push("--non-interactive".to_string());
    out
}

/// Create the job directory and spawn a detached worker. Returns the job as written.
pub fn spawn(launch: Launch) -> Result<Job> {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let root = jobs_dir()?;
    create_private_dir(&root)?;
    let id = loop {
        let id = new_id()?;
        if !root.join(&id).exists() {
            break id;
        }
    };
    let dir = root.join(&id);
    create_private_dir(&dir)?;
    let now = now_unix();
    let mut argv = vec!["mcp2cli".to_string()];
    argv.extend(redact_argv(&args));
    let mut meta = Meta {
        id: id.clone(),
        created_at: rfc3339(now),
        created_unix: now,
        argv,
        command: launch.command,
        target: launch.target,
        server: launch.server,
        selector: launch.selector,
        profile: launch.profile,
        pid: None,
        cwd: std::env::current_dir()
            .ok()
            .map(|p| p.display().to_string()),
        output: launch.output,
        jq: launch.jq,
        version: env!("CARGO_PKG_VERSION").to_string(),
    };
    write_json(&dir.join("meta.json"), &meta)?;

    let log_path = dir.join("output.log");
    let log = open_private_append(&log_path)?;
    let log2 = log.try_clone()?;
    let exe = std::env::current_exe().context("cannot locate the mcp2cli executable")?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(worker_args(&args))
        .env(JOB_DIR_ENV, &dir)
        .env("MCP2CLI_INTERACTIVE", "0")
        .env(
            JOB_SLOTS_ENV,
            launch
                .max_concurrent
                .map(|n| n.to_string())
                .unwrap_or_default(),
        )
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(log2);
    detach(&mut cmd);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let mut job = Job {
                dir: dir.clone(),
                meta: meta.clone(),
                state: None,
            };
            let _ = force_state(
                &mut job,
                Status::Failed,
                2,
                format!("cannot start worker: {e}"),
            );
            return Err(anyhow!(e).context("cannot start the background worker"));
        }
    };
    meta.pid = Some(child.id());
    write_json(&dir.join("meta.json"), &meta)?;
    // Do not wait: the worker outlives us. (Dropping a std Child neither kills nor reaps it.)
    drop(child);
    Ok(Job {
        dir,
        meta,
        state: None,
    })
}

#[cfg(unix)]
fn detach(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // Own process group: terminal Ctrl-C / hangup of the launching shell does not reach it,
    // and `jobs cancel` can signal the worker together with its stdio server.
    cmd.process_group(0);
}

#[cfg(windows)]
fn detach(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    // Windows children inherit every inheritable handle. If our stdout is a pipe (e.g. inside
    // `id=$(mcp2cli --bg …)`), the worker would hold it open and the caller would block until
    // the job ends. The launcher exits right after spawning, so drop inheritance on our own
    // std handles; the worker gets the log file handles that `Command` passes explicitly.
    #[allow(clippy::upper_case_acronyms)]
    type HANDLE = *mut std::ffi::c_void;
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> HANDLE;
        fn SetHandleInformation(h_object: HANDLE, dw_mask: u32, dw_flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    // STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE are (DWORD)-10, -11, -12.
    for n in [-10i32, -11, -12] {
        // SAFETY: plain Win32 calls on this process's standard handles; failures are ignored.
        unsafe {
            let h = GetStdHandle(n as u32);
            if !h.is_null() && h as isize != -1 {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn detach(_cmd: &mut std::process::Command) {}

fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn open_private_append(path: &Path) -> Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
        .with_context(|| format!("cannot open {}", path.display()))
}

// ---------------------------------------------------------------------------
// Worker side
// ---------------------------------------------------------------------------

/// The background worker's handle on its job directory.
pub struct Worker {
    pub dir: PathBuf,
    state: RefCell<State>,
}

impl Worker {
    /// `Some` when this process was started by `spawn` (env var points at a job directory).
    pub fn from_env() -> Option<Worker> {
        let dir = PathBuf::from(std::env::var_os(JOB_DIR_ENV).filter(|v| !v.is_empty())?);
        if !dir.join("meta.json").exists() {
            return None;
        }
        Some(Worker {
            dir,
            state: RefCell::new(State::new(Status::Running)),
        })
    }

    fn save(&self) {
        let st = self.state.borrow().clone();
        if let Err(e) = write_json(&self.dir.join("state.json"), &st) {
            eprintln!("warning: {e:#}");
        }
    }

    pub fn mark_running(&self) {
        {
            let mut st = self.state.borrow_mut();
            let now = now_unix();
            st.status = Status::Running;
            st.pid = Some(std::process::id());
            st.started_unix = Some(now);
            st.started_at = Some(rfc3339(now));
        }
        self.save();
    }

    /// Record the latest MCP task object (only rewrites the file when something changed).
    pub fn set_task(&self, task: &Value) {
        let changed = {
            let mut st = self.state.borrow_mut();
            let mut t = task.clone();
            if let Some(m) = t.as_object_mut() {
                m.remove("_meta");
                m.remove("lastUpdatedAt");
            }
            if st.task.as_ref() == Some(&t) {
                false
            } else {
                st.task = Some(t);
                true
            }
        };
        if changed {
            self.save();
        }
    }

    pub fn write_result(&self, kind: &str, value: &Value, exit_code: i32) {
        let doc = serde_json::json!({"kind": kind, "exit_code": exit_code, "value": value});
        if let Err(e) = write_json(&self.dir.join("result.json"), &doc) {
            eprintln!("warning: {e:#}");
        }
    }

    pub fn finish(&self, status: Status, exit_code: i32, error: Option<String>) {
        {
            let mut st = self.state.borrow_mut();
            let now = now_unix();
            st.status = status;
            st.exit_code = Some(exit_code);
            st.error = error.map(|e| e.chars().take(2000).collect());
            st.finished_unix = Some(now);
            st.finished_at = Some(rfc3339(now));
        }
        self.save();
    }

    /// Record that the worker is waiting for a free slot (`queued`, with its pid).
    pub fn mark_queued(&self) {
        {
            let mut st = self.state.borrow_mut();
            st.status = Status::Queued;
            st.pid = Some(std::process::id());
        }
        self.save();
    }

    /// With `jobs.max_concurrent = N`, wait until one of N slot locks is free and hold it
    /// for the rest of the process. Returns false if the job was canceled while waiting.
    pub async fn wait_for_slot(&self) -> bool {
        let max: u32 = std::env::var(JOB_SLOTS_ENV)
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        if max == 0 {
            return true;
        }
        let Ok(dir) = state_dir().map(|d| d.join("slots")) else {
            return true;
        };
        if create_private_dir(&dir).is_err() {
            return true;
        }
        let mut announced = false;
        loop {
            match try_slot(&dir, max) {
                Slot::Held(f) => {
                    // Keep the lock until the process exits (the OS releases it even on a crash).
                    std::mem::forget(f);
                    return true;
                }
                Slot::Unsupported(e) => {
                    // Never queue forever because locking does not work on this filesystem.
                    eprintln!(
                        "warning: cannot lock job slots in {} ({e}); running without jobs.max_concurrent",
                        dir.display()
                    );
                    return true;
                }
                Slot::Busy => {}
            }
            if !announced {
                self.mark_queued();
                eprintln!("queued: {max} background job(s) already running (jobs.max_concurrent)");
                announced = true;
            }
            if cancel_requested(&self.dir) {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Resolves once `jobs cancel` asked this job to stop.
    pub async fn cancelled(&self) {
        loop {
            if cancel_requested(&self.dir) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

/// Outcome of [`try_slot`].
pub enum Slot {
    /// This file holds the lock.
    Held(std::fs::File),
    /// Every slot is locked by another job.
    Busy,
    /// Slot files cannot be opened or locked at all (the error of the last attempt).
    Unsupported(String),
}

/// Try to lock one of the `max` slot files.
pub fn try_slot(dir: &Path, max: u32) -> Slot {
    let mut busy = false;
    let mut last_err = String::new();
    for i in 0..max {
        let path = dir.join(format!("slot-{i}.lock"));
        // Read + write access: Windows LockFileEx refuses append-only handles.
        let mut o = std::fs::OpenOptions::new();
        o.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let f = match o.open(&path) {
            Ok(f) => f,
            Err(e) => {
                last_err = e.to_string();
                continue;
            }
        };
        match fs4::FileExt::try_lock(&f) {
            Ok(()) => return Slot::Held(f),
            Err(fs4::TryLockError::WouldBlock) => busy = true,
            Err(fs4::TryLockError::Error(e)) => last_err = e.to_string(),
        }
    }
    if busy {
        Slot::Busy
    } else {
        Slot::Unsupported(last_err)
    }
}

/// `result.json` of a finished job: `(kind, value, exit_code)`.
pub fn read_result(job: &Job) -> Result<Option<(String, Value, i32)>> {
    let path = job.result_path();
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let v: Value =
        serde_json::from_slice(&bytes).with_context(|| format!("invalid {}", path.display()))?;
    let kind = v
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("raw")
        .to_string();
    let code = v.get("exit_code").and_then(Value::as_i64).unwrap_or(0) as i32;
    Ok(Some((
        kind,
        v.get("value").cloned().unwrap_or(Value::Null),
        code,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_slots_lock_and_release() {
        let dir = std::env::temp_dir().join(format!("mcp2cli-slots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let Slot::Held(a) = try_slot(&dir, 1) else {
            panic!("first slot should be free")
        };
        assert!(matches!(try_slot(&dir, 1), Slot::Busy));
        let Slot::Held(_b) = try_slot(&dir, 2) else {
            panic!("second slot should be free")
        };
        drop(a);
        // A child forked by a parallel test may briefly share the descriptor (until its exec),
        // so allow the release a moment.
        let start = std::time::Instant::now();
        while !matches!(try_slot(&dir, 1), Slot::Held(_)) {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "slot was not released"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rfc3339_formats_utc() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_796_563_740), "2026-12-06T13:29:00Z");
    }

    #[test]
    fn durations_parse() {
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("15m").unwrap(), Duration::from_secs(900));
        assert_eq!(parse_duration("7d").unwrap(), Duration::from_secs(604_800));
        assert_eq!(
            parse_duration("2w").unwrap(),
            Duration::from_secs(1_209_600)
        );
        assert!(parse_duration("5y").is_err());
        assert!(parse_duration("abc").is_err());
    }

    #[test]
    fn ages_are_compact() {
        assert_eq!(human_age(5), "5s");
        assert_eq!(human_age(125), "2m");
        assert_eq!(human_age(7200), "2h");
        assert_eq!(human_age(200_000), "2d");
    }

    #[test]
    fn ids_are_short_hex() {
        let a = new_id().unwrap();
        assert_eq!(a.len(), 10);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, new_id().unwrap());
    }

    #[test]
    fn argv_secrets_are_redacted() {
        let args: Vec<String> = [
            "--http",
            "https://x/mcp",
            "-H",
            "Authorization: Bearer s3cret",
            "--header=X-Key: abc",
            "-HX-Other:zzz",
            "-e",
            "TOKEN=hunter2",
            "--env=A=b",
            "call",
            "echo",
            "--arg",
            "message=hi",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let r = redact_argv(&args).join(" ");
        for secret in ["s3cret", "abc", "zzz", "hunter2", "A=b"] {
            assert!(!r.contains(secret), "{secret} leaked: {r}");
        }
        assert!(r.contains("Authorization: <redacted>"), "{r}");
        assert!(r.contains("TOKEN=<redacted>"), "{r}");
        assert!(r.contains("message=hi"), "{r}");
    }

    #[test]
    fn worker_args_strip_background() {
        let args: Vec<String> = ["--bg", "-s", "x", "call", "slow", "--background"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            worker_args(&args),
            vec!["-s", "x", "call", "slow", "--non-interactive"]
        );
    }

    #[test]
    fn status_terminality() {
        assert!(!Status::Queued.is_terminal());
        assert!(!Status::Running.is_terminal());
        for s in [
            Status::Succeeded,
            Status::Failed,
            Status::Canceled,
            Status::Lost,
        ] {
            assert!(s.is_terminal());
        }
    }
}
