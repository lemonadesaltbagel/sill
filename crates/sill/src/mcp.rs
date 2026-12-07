//! `bash.exe --mcp`: shill as an MCP server (stdio), for harnesses on Windows.
//!
//! Four tools:
//! - `bash`: runs a command, carrying over working directory, exported env, functions,
//!   aliases and options. Long-running commands auto-background after `wait_ms` (without
//!   killing them!) unless an explicit hard `timeout_ms` is hit.
//! - `bash_wait`: waits on one, several, or all active background jobs (`mode: "any" | "all"`)
//!   with event-driven wakeups and MCP `notifications/progress` heartbeats.
//! - `bash_output`: reads a background job's new output and status.
//! - `bash_kill`: stops a background job and its entire process tree.
//!
//! Each running server also maintains an atomic event spool (`hooks::Spool`) so
//! Antigravity lifecycle hooks (`shill --hook pre-invocation` / `shill --hook stop`)
//! can deliver background job completion notifications with zero polling.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ProgressNotificationParam, ProgressToken,
    ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler, ServiceExt as _, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::hooks::{ActiveJobRecord, CompletedJobInput, Spool, events_dir, unix_ms_now};
use crate::util::{display_path, env_var_os, lock_unpoisoned, long_temp_dir, normalize_path};

/// The argument that makes shill an MCP server.
pub(crate) const ARG: &str = "--mcp";

/// Asks a command's shell to save the session's state under the base path it names
/// (brush-shell `session_state`).
pub(crate) const STATE_VAR: &str = "SHILL_MCP_STATE";
pub(crate) const LEGACY_STATE_VAR: &str = "SILL_MCP_STATE";

const DEFAULT_WAIT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const MAX_OUTPUT_WAIT_MS: u64 = 300_000;
const PROGRESS_INTERVAL_SECS: u64 = 5;
/// Characters of each stream a result shows: the head and, mostly, the tail.
const SHOWN_HEAD: usize = 8_000;
const SHOWN_TAIL: usize = 22_000;
/// Tail characters stored in the event spool for hook notifications.
const SPOOL_TAIL_CHARS: usize = 1_200;
/// Maximum tail bytes read from disk when building a spool completion summary.
const SPOOL_TAIL_MAX_BYTES: u64 = 64 * 1024;

/// The server's instructions; `{tools}` is what [`tools_here`] says.
const INSTRUCTIONS: &str = "\
This Windows machine has shill: native Bash for Windows (no WSL). Run shell commands with \
shill's `bash` tool instead of PowerShell or cmd: Unix commands, scripts and Makefiles work \
there as on Linux ({tools}), and `apply_patch` \
edits files (patch on stdin or as an argument). `C:/x` and `/c/x` paths both work; there is \
no sudo or apt; `msvc-env` loads Visual Studio's C/C++ tools. The working directory and \
exported variables, functions, aliases and options carry over between calls. Commands that \
run past `wait_ms` (default 120000) automatically move to the background instead of being \
killed (pass explicit `timeout_ms` for a hard kill limit). Use `run_in_background` to start \
parallel jobs or servers (set `is_daemon: true` for long-lived servers), `bash_wait` to wait \
for any/all background jobs without polling, `bash_output` to read incremental output, and \
`bash_kill` to stop a job.";

/// The `bash` tool's description; `{tools}` is what [`tools_here`] says.
const BASH_DESCRIPTION: &str = "\
Run a command in Bash on this Windows machine (shill, native Bash with apply_patch, {tools}). \
Use it instead of PowerShell or cmd for shell work. Returns stdout, stderr and the exit code. \
The working directory, exported variables, functions, aliases and options carry over to the \
next call. If still running after `wait_ms` (default 120000, max 600000), the command is \
automatically moved to the background and its job id is returned instead of being killed. \
Pass `timeout_ms` to enforce a hard kill deadline. Set `run_in_background` to return a job \
id immediately (`is_daemon: true` for servers/watchers that should not block `bash_wait`).";

/// Programs agents reach for that may or may not be installed.
const OPTIONAL_TOOLS: &[&str] = &[
    "git", "node", "npm", "python", "uv", "cargo", "go", "java", "dotnet", "docker",
];

fn tools_here(on_path: impl Fn(&str) -> bool) -> String {
    let (have, missing): (Vec<&str>, Vec<&str>) = OPTIONAL_TOOLS.iter().partition(|t| on_path(t));
    let mut text = "grep, sed, awk, find, make, rg, jq".to_owned();
    for t in have {
        text.push_str(", ");
        text.push_str(t);
    }
    if !missing.is_empty() {
        text.push_str("; not installed: ");
        text.push_str(&missing.join(", "));
    }
    text
}

fn detect_tools_here() -> String {
    let dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        vec![String::new()]
    };
    tools_here(|name| {
        dirs.iter().any(|dir| {
            exts.iter().any(|ext| {
                std::fs::metadata(dir.join(format!("{name}{ext}")))
                    .is_ok_and(|m| m.is_file() && m.len() > 0)
            })
        })
    })
}

/// Arguments of `bash`.
#[derive(Deserialize, JsonSchema)]
pub struct BashArgs {
    /// The command, in Bash.
    pub command: String,
    /// Milliseconds to wait before moving a still-running command to the background without
    /// killing it (default 120000 when `timeout_ms` is unset; max 600000).
    #[serde(default)]
    #[schemars(with = "Option<i64>")]
    pub wait_ms: Option<u64>,
    /// Hard kill timeout in milliseconds (max 600000). When set without `wait_ms`, stops the
    /// command and its process tree at `timeout_ms`.
    #[serde(default, alias = "timeout")]
    #[schemars(with = "Option<i64>")]
    pub timeout_ms: Option<u64>,
    /// Start the command as a background job and return its id immediately.
    #[serde(default)]
    pub run_in_background: bool,
    /// Mark a background job as a long-lived daemon (e.g. dev server) so default `bash_wait`
    /// and stop hooks do not wait for it to exit.
    #[serde(default)]
    pub is_daemon: bool,
    /// Anything else the model sent, refused by name (see [`reject_unknown_arguments`]).
    #[serde(flatten)]
    #[schemars(skip)]
    pub other: HashMap<String, serde_json::Value>,
}

fn reject_unknown_arguments(
    tool: &str,
    allowed: &str,
    ignored: &[&str],
    other: &HashMap<String, serde_json::Value>,
) -> Option<CallToolResult> {
    let mut names: Vec<&str> = other
        .keys()
        .map(String::as_str)
        .filter(|k| !ignored.contains(k))
        .collect();
    if names.is_empty() {
        return None;
    }
    names.sort_unstable();
    Some(CallToolResult::error(vec![ContentBlock::text(format!(
        "unknown argument(s) {}; `{tool}` takes {allowed}",
        names
            .iter()
            .map(|n| format!("`{n}`"))
            .collect::<Vec<_>>()
            .join(", ")
    ))]))
}

/// A job id given as an integer or string (`3`, `"3"`, `"%3"`), advertised as `i64` in
/// JSON Schema so schema validators that reject `uint32` accept it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlexibleJobId(u32);

impl<'de> Deserialize<'de> for FlexibleJobId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Number(u32),
            Text(String),
        }
        let id = match Raw::deserialize(d)? {
            Raw::Number(n) => n,
            Raw::Text(s) => s
                .trim()
                .trim_start_matches('%')
                .parse()
                .map_err(serde::de::Error::custom)?,
        };
        Ok(Self(id))
    }
}

impl JsonSchema for FlexibleJobId {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        i64::schema_name()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        i64::json_schema(generator)
    }

    fn inline_schema() -> bool {
        true
    }
}

/// Whether `bash_wait` returns when any job finishes or waits for all watched jobs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WaitMode {
    #[default]
    Any,
    All,
}

fn default_wait_ms() -> u64 {
    DEFAULT_WAIT_MS
}

/// Arguments of `bash_wait`.
#[derive(Deserialize, JsonSchema)]
pub struct WaitArgs {
    /// Background job ids to wait for. Omit or pass empty to wait on all active non-daemon jobs.
    #[serde(default)]
    pub ids: Option<Vec<FlexibleJobId>>,
    /// `"any"` (default) returns as soon as any watched job finishes; `"all"` waits until every
    /// watched job finishes.
    #[serde(default)]
    pub mode: Option<WaitMode>,
    /// Maximum milliseconds to wait (default 120000, max 600000; 0 returns an immediate snapshot).
    #[serde(default = "default_wait_ms")]
    #[schemars(default = "default_wait_ms", with = "i64")]
    pub wait_ms: u64,
    /// Anything else the model sent, refused by name.
    #[serde(flatten)]
    #[schemars(skip)]
    pub other: HashMap<String, serde_json::Value>,
}

/// Arguments of `bash_output`.
#[derive(Deserialize, JsonSchema)]
pub struct OutputArgs {
    /// The job id `bash` returned.
    #[serde(alias = "job_id", alias = "bash_id", alias = "shell_id")]
    pub id: FlexibleJobId,
    /// Wait up to this many milliseconds for new output or for the job to end (default 0,
    /// at most 300000).
    #[serde(default)]
    #[schemars(with = "i64")]
    pub wait_ms: u64,
    /// Anything else the model sent, refused by name.
    #[serde(flatten)]
    #[schemars(skip)]
    pub other: HashMap<String, serde_json::Value>,
}

/// Arguments of `bash_kill`.
#[derive(Deserialize, JsonSchema)]
pub struct KillArgs {
    /// The job id `bash` returned.
    #[serde(alias = "job_id", alias = "bash_id", alias = "shell_id")]
    pub id: FlexibleJobId,
    /// Anything else the model sent, refused by name.
    #[serde(flatten)]
    #[schemars(skip)]
    pub other: HashMap<String, serde_json::Value>,
}

/// What carries over from one command to the next.
struct Session {
    cwd: PathBuf,
    env: Vec<(String, String)>,
    state: String,
    cwd_settled: bool,
    note: Option<String>,
}

#[derive(Clone, Copy)]
struct FinishedInfo {
    exit_code: Option<i32>,
    timed_out: bool,
    duration_ms: u64,
}

struct Job {
    tree: Arc<tree::Tree>,
    command: String,
    is_daemon: bool,
    started: Instant,
    out: PathBuf,
    err: PathBuf,
    out_pos: u64,
    err_pos: u64,
    finished: Option<FinishedInfo>,
    reported_finished: bool,
}

/// The server.
#[derive(Clone)]
pub struct Server {
    shell: PathBuf,
    dir: PathBuf,
    session: Arc<tokio::sync::Mutex<Session>>,
    jobs: Arc<std::sync::Mutex<HashMap<u32, Job>>>,
    job_notify: Arc<tokio::sync::Notify>,
    spool: Arc<Spool>,
    next: Arc<AtomicU32>,
    next_job: Arc<AtomicU32>,
    tool_router: ToolRouter<Self>,
    instructions: String,
}

/// Runs the server on stdin and stdout until the client goes away, then exits.
pub(crate) fn serve() -> ! {
    let code = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(async {
            let server = match Server::new() {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("shill mcp: {e}");
                    return 1;
                }
            };
            let dir = server.dir.clone();
            let spool = Arc::clone(&server.spool);
            let code = match server.serve(rmcp::transport::stdio()).await {
                Ok(running) => i32::from(running.waiting().await.is_err()),
                Err(e) => {
                    eprintln!("shill mcp: {e}");
                    1
                }
            };
            spool.cleanup();
            let _ = std::fs::remove_dir_all(dir);
            code
        }),
        Err(e) => {
            eprintln!("shill mcp: {e}");
            1
        }
    };
    std::process::exit(code)
}

#[tool_router(router = tool_router)]
impl Server {
    fn new() -> std::io::Result<Self> {
        let shell = std::env::current_exe()?;
        let dir = long_temp_dir()
            .join("shill-mcp")
            .join(std::process::id().to_string());
        std::fs::create_dir_all(&dir)?;
        let root = env_var_os("MCP_ROOT")
            .map(PathBuf::from)
            .filter(|d| d.is_dir());
        let cwd_settled = root.is_some();
        let cwd = root.map_or_else(std::env::current_dir, Ok)?;
        let spool = Arc::new(Spool::new(&events_dir(), &cwd));
        let tools = detect_tools_here();
        let mut tool_router = Self::tool_router();
        if let Some(route) = tool_router.map.get_mut("bash") {
            route.attr.description = Some(BASH_DESCRIPTION.replace("{tools}", &tools).into());
        }
        let env = std::env::vars_os()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        Ok(Self {
            shell,
            dir,
            session: Arc::new(tokio::sync::Mutex::new(Session {
                cwd,
                env,
                state: String::new(),
                cwd_settled,
                note: None,
            })),
            jobs: Arc::default(),
            job_notify: Arc::new(tokio::sync::Notify::new()),
            spool,
            next: Arc::new(AtomicU32::new(1)),
            next_job: Arc::new(AtomicU32::new(1)),
            tool_router,
            instructions: INSTRUCTIONS.replace("{tools}", &tools),
        })
    }

    #[tool(
        description = BASH_DESCRIPTION,
        annotations(
            title = "Bash (shill)",
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = true
        )
    )]
    async fn bash(
        &self,
        params: Parameters<BashArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let args = params.0;
        if let Some(refused) = reject_unknown_arguments(
            "bash",
            "command, wait_ms, timeout_ms, run_in_background and is_daemon",
            &["description"],
            &args.other,
        ) {
            return Ok(refused);
        }
        self.settle_cwd(&ctx).await;
        let hard_timeout = args
            .timeout_ms
            .map(|ms| Duration::from_millis(ms.clamp(1, MAX_TIMEOUT_MS)));
        if args.run_in_background {
            return self
                .start_job(&args.command, args.is_daemon, hard_timeout)
                .await
                .map_err(|e| io_error(&e));
        }

        // One foreground command at a time: each starts where the last one left off.
        let mut session = self.session.lock().await;
        let files = self
            .prepare_command_files(&args.command, &session.state)
            .map_err(|e| io_error(&e))?;

        let started = Instant::now();
        let cwd_str = display_path(&session.cwd);
        let (mut child, tree) = self
            .spawn(
                &session,
                &files.wrapper,
                &files.out,
                &files.err,
                Some(&files.base),
            )
            .map_err(|e| io_error(&e))?;
        let tree = Arc::new(tree);

        // Determine whether wait expiry promotes to background or hard-kills.
        // - Explicit `wait_ms`: auto-background on wait_ms; optional `timeout_ms` kills in background.
        // - Explicit `timeout_ms` without `wait_ms`: classic hard-kill at `timeout_ms`.
        // - Neither set: auto-background after DEFAULT_WAIT_MS instead of killing long builds.
        let wait_deadline = match (args.wait_ms, hard_timeout) {
            (Some(w), _) => Some(started + Duration::from_millis(w.clamp(1, MAX_TIMEOUT_MS))),
            (None, Some(_)) => None,
            (None, None) => Some(started + Duration::from_millis(DEFAULT_WAIT_MS)),
        };
        let hard_deadline = hard_timeout.map(|d| started + d);
        let progress_token = ctx.meta.get_progress_token();
        let mut progress_tick = progress_interval().await;

        let ended = loop {
            let next_deadline = match (wait_deadline, hard_deadline) {
                (Some(w), Some(h)) => {
                    if h <= w {
                        Some((h, true))
                    } else {
                        Some((w, false))
                    }
                }
                (Some(w), None) => Some((w, false)),
                (None, Some(h)) => Some((h, true)),
                (None, None) => None,
            };
            let sleep_fut = async {
                match next_deadline {
                    Some((d, is_hard)) => {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await;
                        is_hard
                    }
                    None => std::future::pending::<bool>().await,
                }
            };
            tokio::select! {
                status = child.wait() => break Ended::Exited(status.map_err(|e| io_error(&e))?.code()),
                is_hard = sleep_fut => {
                    break if is_hard { Ended::TimedOut } else { Ended::Backgrounded };
                }
                () = ctx.ct.cancelled() => break Ended::Cancelled,
                _ = progress_tick.tick(), if progress_token.is_some() => {
                    if let Some(ref token) = progress_token {
                        let secs = started.elapsed().as_secs_f64();
                        send_progress(&ctx, token, secs, format!("running ({secs:.0}s)")).await;
                    }
                }
            }
        };

        if matches!(ended, Ended::Backgrounded) {
            let note = session.note.take().unwrap_or_default();
            drop(session);
            let secs = started.elapsed().as_secs_f64();
            let out_bytes = std::fs::read(&files.out).unwrap_or_default();
            let err_bytes = std::fs::read(&files.err).unwrap_or_default();
            let out_pos = out_bytes.len() as u64;
            let err_pos = err_bytes.len() as u64;
            let (out, _) = shape(&out_bytes, &files.out);
            let (err, _) = shape(&err_bytes, &files.err);
            let id = self.register_background_job(BackgroundJobSpec {
                child: Some(child),
                tree,
                command: args.command.clone(),
                cwd: cwd_str,
                is_daemon: args.is_daemon,
                started,
                files,
                out_pos,
                err_pos,
                hard_deadline,
            });
            let footer = format!(
                "still running as background job {id} (after {secs:.1} s); wait with bash_wait, \
                 read with bash_output (id {id}), or stop with bash_kill"
            );
            let mut text = note;
            text.push_str(&report(&out, &err, &footer));
            return Ok(CallToolResult::success(vec![ContentBlock::text(text)]));
        }

        if !matches!(ended, Ended::Exited(_)) {
            tree.kill();
            let _ = child.wait().await;
        }
        let secs = started.elapsed().as_secs_f64();

        // Carry the state over, if the command got as far as recording it.
        if let Ok(cwd) = std::fs::read_to_string(&files.cwd) {
            let cwd = PathBuf::from(cwd.trim_end_matches(['\r', '\n']));
            if cwd.is_dir() {
                session.cwd = cwd;
                self.spool.set_cwd(&session.cwd);
            }
        }
        if let Ok(env) = std::fs::read(&files.env) {
            let env = parse_env(&env);
            if !env.is_empty() {
                session.env = env;
            }
        }
        if let Ok(state) = std::fs::read_to_string(&files.state) {
            session.state = state;
        }

        let out = std::fs::read(&files.out).unwrap_or_default();
        let err = std::fs::read(&files.err).unwrap_or_default();
        let (out, out_cut) = shape(&out, &files.out);
        let (err, err_cut) = shape(&err, &files.err);
        let err = err.replace(&format!("{}: ", display_path(&files.cmd)), "");
        let footer = match ended {
            Ended::Exited(code) => format!(
                "exit {} · cwd {} · {secs:.1} s",
                code.map_or_else(|| "?".into(), |c| c.to_string()),
                display_path(&session.cwd)
            ),
            Ended::TimedOut => {
                let effective_ms = hard_timeout.map_or(DEFAULT_WAIT_MS, |d| {
                    u64::try_from(d.as_millis()).unwrap_or(MAX_TIMEOUT_MS)
                });
                format!(
                    "stopped after {secs:.1} s (timeout_ms {effective_ms}), with the programs it \
                     started; for something long-running use run_in_background or wait_ms"
                )
            }
            Ended::Cancelled => "cancelled; the command was stopped".into(),
            Ended::Backgrounded => unreachable!(),
        };
        let mut text = session.note.take().unwrap_or_default();
        text.push_str(&report(&out, &err, &footer));

        let left = if matches!(ended, Ended::Exited(_)) {
            tree.remaining()
        } else {
            0
        };
        if left > 0 {
            let out_pos = file_len(&files.out);
            let err_pos = file_len(&files.err);
            let id = self.register_background_job(BackgroundJobSpec {
                child: None,
                tree,
                command: args.command.clone(),
                cwd: display_path(&session.cwd),
                is_daemon: args.is_daemon,
                started,
                files,
                out_pos,
                err_pos,
                hard_deadline: None,
            });
            let _ = write!(
                text,
                "\n{left} program(s) it started are still running: background job {id} \
                 (bash_wait/bash_output to track them, bash_kill to stop them; they end with \
                 this session). Use run_in_background for servers."
            );
        } else {
            files.remove(out_cut, err_cut);
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }

    #[tool(
        description = "Wait for one, several, or all active background jobs to finish (`mode`: 'any' or 'all') without polling, returning their output and exit codes.",
        annotations(
            title = "Wait for Bash jobs (shill)",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn bash_wait(
        &self,
        params: Parameters<WaitArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let args = params.0;
        if let Some(refused) =
            reject_unknown_arguments("bash_wait", "ids, mode and wait_ms", &[], &args.other)
        {
            return Ok(refused);
        }
        let mode_all = matches!(args.mode.unwrap_or_default(), WaitMode::All);

        let target_ids: Vec<u32> = {
            let jobs = lock_unpoisoned(&self.jobs);
            match args.ids {
                Some(ref ids) if !ids.is_empty() => {
                    for &FlexibleJobId(id) in ids {
                        if !jobs.contains_key(&id) {
                            return Ok(unknown_job(id, &jobs));
                        }
                    }
                    let mut uniq = Vec::with_capacity(ids.len());
                    for &FlexibleJobId(id) in ids {
                        if !uniq.contains(&id) {
                            uniq.push(id);
                        }
                    }
                    uniq
                }
                _ => {
                    let mut selected: Vec<u32> = jobs
                        .iter()
                        .filter(|(_, j)| {
                            !j.is_daemon && (j.finished.is_none() || !j.reported_finished)
                        })
                        .map(|(&id, _)| id)
                        .collect();
                    selected.sort_unstable();
                    selected
                }
            }
        };

        if target_ids.is_empty() {
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                "no active background jobs",
            )]));
        }

        let wait_started = Instant::now();
        let deadline = wait_started + Duration::from_millis(args.wait_ms.min(MAX_TIMEOUT_MS));
        let progress_token = ctx.meta.get_progress_token();
        let mut progress_tick = progress_interval().await;

        loop {
            // Register the waiter BEFORE locking and inspecting `self.jobs` so a
            // concurrent `notify_waiters()` cannot be lost between unlock and select.
            let notified = self.job_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let (ready, running_count) = {
                let jobs = lock_unpoisoned(&self.jobs);
                let mut done_count = 0usize;
                let mut alive_count = 0usize;
                for &id in &target_ids {
                    match jobs.get(&id) {
                        Some(j) if j.finished.is_some() => done_count += 1,
                        Some(_) => alive_count += 1,
                        None => done_count += 1,
                    }
                }
                let satisfied = if mode_all {
                    alive_count == 0
                } else {
                    done_count > 0 || alive_count == 0
                };
                (satisfied, alive_count)
            };

            if ready || Instant::now() >= deadline {
                break;
            }

            let sleep_until = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
            tokio::select! {
                () = &mut notified => {}
                () = sleep_until => break,
                () = ctx.ct.cancelled() => {
                    return Ok(CallToolResult::success(vec![ContentBlock::text(
                        "wait cancelled; background jobs are still running",
                    )]));
                }
                _ = progress_tick.tick(), if progress_token.is_some() => {
                    if let Some(ref token) = progress_token {
                        let secs = wait_started.elapsed().as_secs_f64();
                        send_progress(
                            &ctx,
                            token,
                            secs,
                            format!("waiting for {running_count} job(s) ({secs:.0}s)"),
                        ).await;
                    }
                }
            }
        }

        let mut sections = Vec::new();
        let mut ack_ids = Vec::new();
        {
            let mut jobs = lock_unpoisoned(&self.jobs);
            for &id in &target_ids {
                if let Some(job) = jobs.get_mut(&id) {
                    if job.finished.is_some() {
                        sections.push(format!("[job {id}]\n{}", job.read_new()));
                        job.reported_finished = true;
                        ack_ids.push(id);
                    } else {
                        let secs = job.started.elapsed().as_secs();
                        let cmd: String = job.command.chars().take(80).collect();
                        sections.push(format!("[job {id}] running for {secs} s: {cmd}"));
                    }
                }
            }
        }
        for id in ack_ids {
            self.spool.ack_job(id);
        }
        Ok(CallToolResult::success(vec![ContentBlock::text(
            sections.join("\n\n"),
        )]))
    }

    #[tool(
        description = "Read a background job's output since the last read, and whether it is still running.",
        annotations(
            title = "Bash job output (shill)",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    async fn bash_output(
        &self,
        params: Parameters<OutputArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let args = params.0;
        if let Some(refused) =
            reject_unknown_arguments("bash_output", "id and wait_ms", &[], &args.other)
        {
            return Ok(refused);
        }
        let id = args.id.0;
        let deadline = Instant::now() + Duration::from_millis(args.wait_ms.min(MAX_OUTPUT_WAIT_MS));
        loop {
            // Register BEFORE locking `self.jobs` so exit notifications aren't lost.
            let notified = self.job_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let ready = {
                let mut jobs = lock_unpoisoned(&self.jobs);
                let Some(job) = jobs.get_mut(&id) else {
                    return Ok(unknown_job(id, &jobs));
                };
                let running = job.is_running();
                let fresh = job.has_new_output();
                if !running || fresh || Instant::now() >= deadline {
                    let text = job.read_new();
                    if !running {
                        job.reported_finished = true;
                    }
                    Some((text, !running))
                } else {
                    None
                }
            };
            if let Some((text, finished)) = ready {
                if finished {
                    self.spool.ack_job(id);
                }
                return Ok(CallToolResult::success(vec![ContentBlock::text(text)]));
            }
            let wait_slice =
                Duration::from_millis(200).min(deadline.saturating_duration_since(Instant::now()));
            tokio::select! {
                () = &mut notified => {}
                () = tokio::time::sleep(wait_slice) => {}
            }
        }
    }

    #[tool(
        description = "Stop a background job and every program it started.",
        annotations(
            title = "Stop a Bash job (shill)",
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    async fn bash_kill(&self, params: Parameters<KillArgs>) -> Result<CallToolResult, ErrorData> {
        let args = params.0;
        if let Some(refused) = reject_unknown_arguments("bash_kill", "id", &[], &args.other) {
            return Ok(refused);
        }
        let id = args.id.0;
        let mut job = {
            let mut jobs = lock_unpoisoned(&self.jobs);
            match jobs.remove(&id) {
                Some(job) => job,
                None => return Ok(unknown_job(id, &jobs)),
            }
        };
        let was_running = job.is_running();
        job.tree.kill();
        self.spool.record_killed(id);
        self.job_notify.notify_waiters();
        // Give the terminated process tree a brief moment to flush exit before reading.
        tokio::time::sleep(Duration::from_millis(25)).await;
        let mut text = job.read_new();
        text.push_str(if was_running {
            "\n(stopped)"
        } else {
            "\n(it had already ended)"
        });
        let _ = std::fs::remove_file(&job.out);
        let _ = std::fs::remove_file(&job.err);
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }
}

impl Server {
    #[allow(deprecated, reason = "roots are what clients offer today")]
    async fn settle_cwd(&self, ctx: &RequestContext<RoleServer>) {
        let mut session = self.session.lock().await;
        if session.cwd_settled {
            return;
        }
        session.cwd_settled = true;
        let offers_roots = ctx
            .peer
            .peer_info()
            .is_some_and(|info| info.capabilities.roots.is_some());
        if offers_roots {
            let roots = tokio::time::timeout(Duration::from_secs(3), ctx.peer.list_roots()).await;
            if let Ok(Ok(result)) = roots
                && let Some(dir) = result.roots.iter().find_map(|r| file_uri_path(&r.uri))
                && dir.is_dir()
            {
                session.cwd = dir;
                self.spool.set_cwd(&session.cwd);
                return;
            }
        }
        if is_no_projects_dir(&session.cwd)
            && let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
        {
            let home = PathBuf::from(home);
            session.note = Some(format!(
                "(shill: the client started this server in {}, which is no project's folder, so \
                 commands start in {}; cd to the project, or set SHILL_MCP_ROOT)\n",
                display_path(&session.cwd),
                display_path(&home)
            ));
            session.cwd = home;
            self.spool.set_cwd(&session.cwd);
        }
    }

    fn prepare_command_files(&self, command: &str, state: &str) -> std::io::Result<Files> {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let files = Files::new(&self.dir, n);
        std::fs::write(&files.cmd, command)?;
        std::fs::write(&files.restore, state)?;
        std::fs::write(&files.wrapper, wrapper(&files))?;
        Ok(files)
    }

    async fn start_job(
        &self,
        command: &str,
        is_daemon: bool,
        hard_timeout: Option<Duration>,
    ) -> std::io::Result<CallToolResult> {
        let mut session = self.session.lock().await;
        let note = session.note.take().unwrap_or_default();
        let files = self.prepare_command_files(command, &session.state)?;
        let started = Instant::now();
        let (child, tree) = self.spawn(&session, &files.wrapper, &files.out, &files.err, None)?;
        let pid = child.id().unwrap_or(0);
        let cwd_str = display_path(&session.cwd);
        drop(session);

        let hard_deadline = hard_timeout.map(|d| started + d);
        let id = self.register_background_job(BackgroundJobSpec {
            child: Some(child),
            tree: Arc::new(tree),
            command: command.to_owned(),
            cwd: cwd_str.clone(),
            is_daemon,
            started,
            files,
            out_pos: 0,
            err_pos: 0,
            hard_deadline,
        });
        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
            "{note}started background job {id} (pid {pid}) in {cwd_str}; wait with bash_wait, \
             read output with bash_output (id {id}), stop with bash_kill"
        ))]))
    }

    fn register_background_job(&self, spec: BackgroundJobSpec) -> u32 {
        let id = self.next_job.fetch_add(1, Ordering::Relaxed);
        let job = Job {
            tree: Arc::clone(&spec.tree),
            command: spec.command.clone(),
            is_daemon: spec.is_daemon,
            started: spec.started,
            out: spec.files.out.clone(),
            err: spec.files.err.clone(),
            out_pos: spec.out_pos,
            err_pos: spec.err_pos,
            finished: None,
            reported_finished: false,
        };
        lock_unpoisoned(&self.jobs).insert(id, job);
        self.spool.record_started(ActiveJobRecord {
            id,
            command: spec.command.clone(),
            cwd: spec.cwd.clone(),
            is_daemon: spec.is_daemon,
            started_unix_ms: unix_ms_now(),
        });

        let jobs_ref = Arc::clone(&self.jobs);
        let notify_ref = Arc::clone(&self.job_notify);
        let spool_ref = Arc::clone(&self.spool);
        tokio::spawn(monitor_background_job(
            id, spec, jobs_ref, notify_ref, spool_ref,
        ));
        id
    }

    fn spawn(
        &self,
        session: &Session,
        script: &Path,
        out: &Path,
        err: &Path,
        state: Option<&Path>,
    ) -> std::io::Result<(tokio::process::Child, tree::Tree)> {
        let mut cmd = tokio::process::Command::new(&self.shell);
        cmd.arg("--noprofile")
            .arg("--norc")
            .arg("-c")
            .arg(std::fs::read_to_string(script)?)
            .arg("bash");
        cmd.current_dir(&session.cwd);
        cmd.env_clear();
        for (k, v) in &session.env {
            if !matches!(k.as_str(), "PWD" | "SHLVL" | "_") {
                cmd.env(k, v);
            }
        }
        if cfg!(windows)
            && !session
                .env
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("JAVA_TOOL_OPTIONS"))
        {
            cmd.env("JAVA_TOOL_OPTIONS", JAVA_UTF8);
        }
        if let Some(base) = state {
            cmd.env(STATE_VAR, base);
        }
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::fs::File::create(out)?);
        cmd.stderr(std::fs::File::create(err)?);
        cmd.kill_on_drop(false);
        tree::spawn(&mut cmd)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("shill", env!("CARGO_PKG_VERSION")))
            .with_instructions(self.instructions.clone())
    }
}

struct BackgroundJobSpec {
    child: Option<tokio::process::Child>,
    tree: Arc<tree::Tree>,
    command: String,
    cwd: String,
    is_daemon: bool,
    started: Instant,
    files: Files,
    out_pos: u64,
    err_pos: u64,
    hard_deadline: Option<Instant>,
}

async fn monitor_background_job(
    id: u32,
    spec: BackgroundJobSpec,
    jobs_ref: Arc<std::sync::Mutex<HashMap<u32, Job>>>,
    notify_ref: Arc<tokio::sync::Notify>,
    spool_ref: Arc<Spool>,
) {
    let BackgroundJobSpec {
        child,
        tree,
        command,
        cwd,
        is_daemon,
        started,
        files,
        hard_deadline,
        ..
    } = spec;
    let out_path = files.out.clone();
    let err_path = files.err.clone();
    let mut timed_out = false;
    let mut exit_code: Option<i32> = None;

    if let Some(mut child) = child {
        let wait_res = match hard_deadline {
            Some(d) => {
                tokio::select! {
                    s = child.wait() => Some(s),
                    () = tokio::time::sleep_until(tokio::time::Instant::from_std(d)) => None,
                }
            }
            None => Some(child.wait().await),
        };
        match wait_res {
            Some(Ok(status)) => exit_code = status.code(),
            Some(Err(_)) => {}
            None => {
                timed_out = true;
                tree.kill();
                let _ = child.wait().await;
            }
        }
    }

    // For adopted leftover processes (or children that spawned detached helpers inside
    // the Job Object), wait until the Job Object drains or the hard deadline fires.
    while tree.remaining() > 0 {
        if let Some(d) = hard_deadline
            && Instant::now() >= d
        {
            timed_out = true;
            tree.kill();
            break;
        }
        // Stop polling if the job was removed by bash_kill.
        if !lock_unpoisoned(&jobs_ref).contains_key(&id) {
            files.remove(false, false);
            return;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    files.remove(true, true);

    let output_tail = read_spool_tail(&out_path, &err_path);
    let mut still_present = false;
    {
        let mut jobs = lock_unpoisoned(&jobs_ref);
        if let Some(job) = jobs.get_mut(&id) {
            job.finished = Some(FinishedInfo {
                exit_code,
                timed_out,
                duration_ms,
            });
            still_present = true;
        }
    }
    if still_present {
        spool_ref.record_completed(CompletedJobInput {
            id,
            command,
            cwd,
            is_daemon,
            exit_code,
            duration_ms,
            output_tail,
        });
    }
    notify_ref.notify_waiters();
}

async fn progress_interval() -> tokio::time::Interval {
    let mut tick = tokio::time::interval(Duration::from_secs(PROGRESS_INTERVAL_SECS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate first tick so notifications start at +5s.
    tick.tick().await;
    tick
}

async fn send_progress(
    ctx: &RequestContext<RoleServer>,
    token: &ProgressToken,
    secs: f64,
    message: String,
) {
    let _ = ctx
        .peer
        .notify_progress(ProgressNotificationParam::new(token.clone(), secs).with_message(message))
        .await;
}

enum Ended {
    Exited(Option<i32>),
    Backgrounded,
    TimedOut,
    Cancelled,
}

struct Files {
    base: PathBuf,
    cmd: PathBuf,
    wrapper: PathBuf,
    restore: PathBuf,
    out: PathBuf,
    err: PathBuf,
    cwd: PathBuf,
    env: PathBuf,
    state: PathBuf,
}

impl Files {
    fn new(dir: &Path, n: u32) -> Self {
        let f = |ext: &str| dir.join(format!("{n}.{ext}"));
        Self {
            base: dir.join(n.to_string()),
            cmd: f("cmd.sh"),
            wrapper: f("run.sh"),
            restore: f("restore.sh"),
            out: f("out"),
            err: f("err"),
            cwd: f("cwd"),
            env: f("env"),
            state: f("state.sh"),
        }
    }

    fn remove(&self, keep_out: bool, keep_err: bool) {
        for (path, keep) in [
            (&self.cmd, false),
            (&self.wrapper, false),
            (&self.restore, false),
            (&self.cwd, false),
            (&self.env, false),
            (&self.state, false),
            (&self.out, keep_out),
            (&self.err, keep_err),
        ] {
            if !keep {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn wrapper(files: &Files) -> String {
    format!(
        ". {restore} 2>/dev/null; set +o errexit; shopt -s expand_aliases; eval \"$(< {cmd})\"",
        restore = single_quote(&display_path(&files.restore)),
        cmd = single_quote(&display_path(&files.cmd)),
    )
}

fn single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn file_uri_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let mut bytes = Vec::with_capacity(rest.len());
    let mut it = rest.bytes();
    while let Some(b) = it.next() {
        if b == b'%' {
            let hex: String = [it.next()?, it.next()?]
                .iter()
                .map(|&c| c as char)
                .collect();
            bytes.push(u8::from_str_radix(&hex, 16).ok()?);
        } else {
            bytes.push(b);
        }
    }
    let decoded = String::from_utf8(bytes).ok()?;
    let b = decoded.as_bytes();
    let path = if b.len() > 2 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        &decoded[1..]
    } else {
        &decoded
    };
    Some(PathBuf::from(path))
}

fn is_no_projects_dir(dir: &Path) -> bool {
    is_no_projects_dir_with(dir, &client_dirs())
}

fn is_no_projects_dir_with(dir: &Path, client_dirs: &[PathBuf]) -> bool {
    let var = |v: &str| std::env::var_os(v).map(|p| normalize_path(Path::new(&p)));
    let under =
        |dir: &str, p: &str| !p.is_empty() && (dir == p || dir.starts_with(&format!("{p}/")));
    let dir = normalize_path(dir);
    let system = ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(|v| var(v))
        .any(|p| under(&dir, &p));
    let client = client_dirs
        .iter()
        .map(|p| normalize_path(p))
        .any(|p| under(&dir, &p));
    let temp = ["TEMP", "TMP"]
        .iter()
        .filter_map(|v| var(v))
        .any(|p| under(&dir, &p));
    let root = dir == "/" || (dir.len() == 2 && dir.ends_with(':'));
    ((system || client) && !temp) || root
}

fn client_dirs() -> Vec<PathBuf> {
    client_dirs_of(ancestor_exes())
}

fn client_dirs_of(exes: Vec<PathBuf>) -> Vec<PathBuf> {
    exes.into_iter()
        .filter_map(|exe| {
            let dir = exe.parent()?;
            let versioned = dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("app-"));
            Some(
                if versioned {
                    dir.parent().unwrap_or(dir)
                } else {
                    dir
                }
                .to_path_buf(),
            )
        })
        .collect()
}

#[cfg(windows)]
fn ancestor_exes() -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt as _;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    let mut parents = HashMap::new();
    // SAFETY: a snapshot walked with a correctly sized entry, then closed.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return vec![];
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).unwrap_or(0);
        let mut ok = Process32FirstW(snap, &raw mut e);
        while ok != 0 {
            parents.insert(e.th32ProcessID, e.th32ParentProcessID);
            ok = Process32NextW(snap, &raw mut e);
        }
        CloseHandle(snap);
    }
    let mut out = vec![];
    let mut pid = std::process::id();
    for _ in 0..4 {
        let Some(&parent) = parents.get(&pid) else {
            break;
        };
        if parent == 0 || parent == pid {
            break;
        }
        // SAFETY: the handle is checked and closed; the buffer's size is passed in.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, parent);
            if !h.is_null() {
                let mut buf = vec![0u16; 32768];
                let mut len = u32::try_from(buf.len()).unwrap_or(0);
                if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &raw mut len)
                    != 0
                {
                    buf.truncate(len as usize);
                    out.push(PathBuf::from(std::ffi::OsString::from_wide(&buf)));
                }
                CloseHandle(h);
            }
        }
        pid = parent;
    }
    out
}

#[cfg(not(windows))]
const fn ancestor_exes() -> Vec<PathBuf> {
    Vec::new()
}

fn parse_env(bytes: &[u8]) -> Vec<(String, String)> {
    String::from_utf8_lossy(bytes)
        .split('\0')
        .filter_map(|entry| {
            let i = entry.get(1..)?.find('=')? + 1;
            Some((entry[..i].to_owned(), entry[i + 1..].to_owned()))
        })
        .collect()
}

fn clean_output(bytes: &[u8]) -> String {
    let decoded = brush_core::text::decode_output(bytes);
    let plain = strip_ansi(&decoded).replace("\r\n", "\n");
    without_java_note(&plain)
}

fn shape(bytes: &[u8], file: &Path) -> (String, bool) {
    let text = clean_output(bytes);
    let count = text.chars().count();
    if count <= SHOWN_HEAD + SHOWN_TAIL {
        return (text, false);
    }
    let head: String = text.chars().take(SHOWN_HEAD).collect();
    let tail: String = text.chars().skip(count - SHOWN_TAIL).collect();
    let cut = count - SHOWN_HEAD - SHOWN_TAIL;
    (
        format!(
            "{head}\n[... {cut} characters left out; the whole output is in {} ...]\n{tail}",
            display_path(file)
        ),
        true,
    )
}

fn read_tail_bytes(path: &Path, max_bytes: u64) -> Vec<u8> {
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = f.metadata().map_or(0, |m| m.len());
    if len > max_bytes {
        let _ = f.seek(SeekFrom::Start(len - max_bytes));
    }
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    buf
}

fn read_spool_tail(out: &Path, err: &Path) -> String {
    let read_tail_file = |p: &Path| -> String {
        let bytes = read_tail_bytes(p, SPOOL_TAIL_MAX_BYTES);
        if bytes.is_empty() {
            return String::new();
        }
        let text = clean_output(&bytes);
        let count = text.chars().count();
        if count <= SPOOL_TAIL_CHARS {
            text
        } else {
            text.chars().skip(count - SPOOL_TAIL_CHARS).collect()
        }
    };
    let o = read_tail_file(out);
    let e = read_tail_file(err);
    match (o.trim().is_empty(), e.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => o,
        (true, false) => e,
        (false, false) => format!("{o}\n--- stderr ---\n{e}"),
    }
}

const JAVA_UTF8: &str = "-Dstdout.encoding=UTF-8 -Dstderr.encoding=UTF-8";

fn without_java_note(text: &str) -> String {
    let note = format!("Picked up JAVA_TOOL_OPTIONS: {JAVA_UTF8}");
    if !text.contains(&note) {
        return text.to_owned();
    }
    text.split_inclusive('\n')
        .filter(|line| line.trim_end_matches('\n') != note)
        .collect()
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn report(out: &str, err: &str, footer: &str) -> String {
    let mut text = String::new();
    text.push_str(out);
    if !err.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("--- stderr ---\n");
        text.push_str(err);
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("--- ");
    text.push_str(footer);
    text.push_str(" ---");
    text
}

fn unknown_job(id: u32, jobs: &HashMap<u32, Job>) -> CallToolResult {
    let mut ids: Vec<u32> = jobs.keys().copied().collect();
    ids.sort_unstable();
    let known = if ids.is_empty() {
        "none".into()
    } else {
        ids.iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    CallToolResult::error(vec![ContentBlock::text(format!(
        "no background job {id} (running or unread jobs: {known})"
    ))])
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

impl Job {
    fn is_running(&self) -> bool {
        self.finished.is_none()
    }

    fn has_new_output(&self) -> bool {
        file_len(&self.out) > self.out_pos || file_len(&self.err) > self.err_pos
    }

    fn read_new(&mut self) -> String {
        let out = read_from(&self.out, &mut self.out_pos);
        let err = read_from(&self.err, &mut self.err_pos);
        let (out, _) = shape(&out, &self.out);
        let (err, _) = shape(&err, &self.err);
        let state = match self.finished {
            None => format!("running for {} s", self.started.elapsed().as_secs()),
            Some(info) if info.timed_out => {
                format!("timed out after {:.1} s", info.duration_ms as f64 / 1000.0)
            }
            Some(info) => match info.exit_code {
                Some(code) => format!(
                    "ended, exit {code} ({:.1} s)",
                    info.duration_ms as f64 / 1000.0
                ),
                None => format!("ended ({:.1} s)", info.duration_ms as f64 / 1000.0),
            },
        };
        let command: String = self.command.chars().take(80).collect();
        report(&out, &err, &format!("job: {command} · {state}"))
    }
}

fn read_from(path: &Path, pos: &mut u64) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Ok(mut f) = std::fs::File::open(path)
        && f.seek(SeekFrom::Start(*pos)).is_ok()
        && f.read_to_end(&mut buf).is_ok()
    {
        *pos += buf.len() as u64;
    }
    buf
}

fn io_error(e: &std::io::Error) -> ErrorData {
    ErrorData::internal_error(format!("shill: {e}"), None)
}

mod tree {
    #[cfg(windows)]
    pub(super) struct Tree(std::sync::Arc<brush_core::sys::job::Job>);

    #[cfg(windows)]
    pub(super) fn spawn(
        cmd: &mut tokio::process::Command,
    ) -> std::io::Result<(tokio::process::Child, Tree)> {
        use brush_core::sys::job;
        cmd.creation_flags(job::SPAWN_FLAGS);
        let tree = std::sync::Arc::new(job::Job::new(true)?);
        let (child, _) = job::start(cmd, Some(&tree))?;
        Ok((child, Tree(tree)))
    }

    #[cfg(windows)]
    impl Tree {
        pub(super) fn kill(&self) {
            self.0.terminate(1);
        }

        pub(super) fn remaining(&self) -> u32 {
            self.0.active_processes()
        }
    }

    #[cfg(not(windows))]
    pub(super) struct Tree(Option<u32>);

    #[cfg(not(windows))]
    pub(super) fn spawn(
        cmd: &mut tokio::process::Command,
    ) -> std::io::Result<(tokio::process::Child, Tree)> {
        cmd.process_group(0);
        let child = cmd.spawn()?;
        let tree = Tree(child.id());
        Ok((child, tree))
    }

    #[cfg(not(windows))]
    impl Tree {
        pub(super) fn kill(&self) {
            if let Some(pgid) = self.0 {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", "--", &format!("-{pgid}")])
                    .status();
            }
        }

        pub(super) const fn remaining(&self) -> u32 {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_entries() {
        let env = parse_env(b"A=1\0=C:=C:\\x\0B=x=y\0\0");
        assert_eq!(
            env,
            [
                ("A".into(), "1".into()),
                ("=C:".into(), "C:\\x".into()),
                ("B".into(), "x=y".into())
            ]
        );
    }

    #[test]
    fn output_is_shaped() {
        assert_eq!(
            strip_ansi("\x1b[31mred\x1b[0m \x1b]0;title\x07ok"),
            "red ok"
        );
        let (text, cut) = shape(b"a\r\nb\r\n", Path::new("f"));
        assert_eq!((text.as_str(), cut), ("a\nb\n", false));
        let long = "x".repeat(SHOWN_HEAD + SHOWN_TAIL + 5);
        let (text, cut) = shape(long.as_bytes(), Path::new("C:\\t\\out"));
        assert!(cut);
        assert!(
            text.contains("5 characters left out; the whole output is in C:/t/out"),
            "{text}"
        );
    }

    #[test]
    fn the_java_note_is_left_out() {
        let note = format!("Picked up JAVA_TOOL_OPTIONS: {JAVA_UTF8}\n");
        let (text, _) = shape(format!("{note}err: x\n{note}").as_bytes(), Path::new("f"));
        assert_eq!(text, "err: x\n");
        let theirs = "Picked up JAVA_TOOL_OPTIONS: -Xmx1g\n";
        assert_eq!(shape(theirs.as_bytes(), Path::new("f")).0, theirs);
    }

    #[test]
    fn the_temporary_folder_is_a_place_for_work() {
        assert!(!is_no_projects_dir(&std::env::temp_dir()));
        assert!(!is_no_projects_dir(&std::env::temp_dir().join("project")));
        assert!(is_no_projects_dir(Path::new("/")));
        #[cfg(windows)]
        {
            let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
            assert!(is_no_projects_dir(&windows));
            assert!(is_no_projects_dir(&windows.join("System32")));
        }
    }

    #[test]
    fn the_client_folder_is_no_project() {
        let clients = client_dirs_of(vec![
            PathBuf::from("/fake/AppData/Local/AnthropicClaude/app-1.2.3/claude.exe"),
            PathBuf::from("/fake/tools/editor/editor.exe"),
        ]);
        let no_project = |d: &str| is_no_projects_dir_with(Path::new(d), &clients);
        assert!(no_project("/fake/AppData/Local/AnthropicClaude"));
        assert!(no_project("/fake/AppData/Local/AnthropicClaude/app-1.2.3"));
        assert!(no_project("/fake/tools/editor"));
        assert!(!no_project("/fake/AppData/Local/Claude-Data/workspace"));
        assert!(!no_project("/fake/tools"));
    }

    #[test]
    fn the_tools_named_are_the_ones_here() {
        let text = tools_here(|t| t == "git" || t == "node");
        assert_eq!(
            text,
            "grep, sed, awk, find, make, rg, jq, git, node; not installed: npm, python, uv, cargo, go, java, dotnet, docker"
        );
        let described = BASH_DESCRIPTION.replace("{tools}", &text);
        assert!(!described.contains("{tools}"));
        let missing = described.split("not installed:").nth(1).unwrap_or("");
        assert!(
            !missing
                .split(')')
                .next()
                .unwrap_or("")
                .contains("apply_patch")
        );
        assert!(INSTRUCTIONS.contains("{tools}"));
    }

    #[test]
    fn file_uris() {
        assert_eq!(
            file_uri_path("file:///C:/My%20Project"),
            Some(PathBuf::from("C:/My Project"))
        );
        assert_eq!(
            file_uri_path("file:///c%3A/My%20Project"),
            Some(PathBuf::from("c:/My Project"))
        );
        assert_eq!(
            file_uri_path("file:///home/me/x"),
            Some(PathBuf::from("/home/me/x"))
        );
        assert_eq!(file_uri_path("https://x"), None);
    }

    #[test]
    fn flexible_job_id_and_wait_mode_deserialization() {
        assert_eq!(
            serde_json::from_str::<FlexibleJobId>("7").unwrap(),
            FlexibleJobId(7)
        );
        assert_eq!(
            serde_json::from_str::<FlexibleJobId>("\"%7\"").unwrap(),
            FlexibleJobId(7)
        );
        assert_eq!(
            serde_json::from_str::<FlexibleJobId>("\" 12 \"").unwrap(),
            FlexibleJobId(12)
        );
        assert_eq!(
            serde_json::from_str::<WaitArgs>(r#"{"ids":["%2", 10], "mode":"all"}"#)
                .unwrap()
                .mode,
            Some(WaitMode::All)
        );
        assert!(serde_json::from_str::<WaitArgs>(r#"{"mode":"first"}"#).is_err());
    }

    #[test]
    fn report_layout() {
        assert_eq!(report("hi\n", "", "exit 0"), "hi\n--- exit 0 ---");
        assert_eq!(
            report("hi", "oops\n", "exit 1"),
            "hi\n--- stderr ---\noops\n--- exit 1 ---"
        );
        assert_eq!(report("", "", "exit 0"), "--- exit 0 ---");
    }

    #[test]
    fn quoting() {
        assert_eq!(single_quote("C:/it's"), r"'C:/it'\''s'");
    }
}
