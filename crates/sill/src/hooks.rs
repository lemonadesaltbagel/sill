//! Event spool and native Antigravity (`hooks.json`) hook handlers for `shill`.
//!
//! Each `shill --mcp` instance maintains an atomic JSON snapshot under
//! `%TEMP%/shill-mcp/events/server-<pid>.json` (or `$SHILL_EVENTS_DIR`) with:
//! - currently running background jobs (`active`)
//! - completed jobs awaiting notification (`completed`)
//!
//! Native CLI subcommands (`shill --hook pre-invocation`, `shill --hook stop`)
//! run before console/shell initialization in < 2 ms and consume the spool so
//! Antigravity can inject completed background job notifications with zero
//! polling and zero KV-cache churn on idle turns.

use std::collections::HashSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub(crate) const HOOK_ARG: &str = "--hook";
const DEFAULT_STOP_WAIT_SECS: u64 = 240;
const MAX_COMPLETED_KEPT: usize = 64;
const MAX_CURSOR_IDS: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ActiveJobRecord {
    pub id: u32,
    pub command: String,
    pub cwd: String,
    pub is_daemon: bool,
    pub started_unix_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CompletedJobRecord {
    pub event_id: String,
    pub id: u32,
    pub command: String,
    pub cwd: String,
    pub is_daemon: bool,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub output_tail: String,
    pub finished_unix_ms: u64,
    pub acked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ServerSnapshot {
    server_pid: u32,
    cwd: String,
    active: Vec<ActiveJobRecord>,
    completed: Vec<CompletedJobRecord>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CursorFile {
    delivered: Vec<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookInput {
    #[serde(default)]
    conversation_id: String,
    #[serde(default)]
    workspace_paths: Vec<String>,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    termination_reason: String,
}

pub(crate) fn events_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SHILL_EVENTS_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    let temp = PathBuf::from(brush_core::sys::fs::long_path(
        &std::env::temp_dir().to_string_lossy(),
    ));
    temp.join("shill-mcp").join("events")
}

pub(crate) fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn norm_path(raw: &str) -> String {
    let p = Path::new(raw);
    let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = canon.to_string_lossy().replace('\\', "/");
    let s = s.strip_prefix("//?/").unwrap_or(&s).trim_end_matches('/');
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s.to_owned()
    }
}

fn path_matches(job_cwd: &str, targets: &[String]) -> bool {
    if targets.is_empty() {
        return true;
    }
    let jc = norm_path(job_cwd);
    if jc.is_empty() {
        return true;
    }
    targets.iter().any(|t| {
        let tc = norm_path(t);
        !tc.is_empty()
            && (jc == tc
                || jc.starts_with(&format!("{tc}/"))
                || tc.starts_with(&format!("{jc}/")))
    })
}

fn fnv1a_hex(s: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    if pid == 0 {
        return false;
    }
    // SAFETY: plain Win32 query handle opened and closed immediately.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(h, &raw mut code) != 0 && code == STILL_ACTIVE;
        CloseHandle(h);
        ok
    }
}

#[cfg(not(windows))]
fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    Path::new(&format!("/proc/{pid}")).exists()
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) {
    let Ok(bytes) = serde_json::to_vec(value) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, &bytes).is_ok() {
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::write(path, &bytes);
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// Per-server spool writer owned by `mcp::Server`.
pub(crate) struct Spool {
    path: PathBuf,
    state: Mutex<ServerSnapshot>,
}

impl Spool {
    pub(crate) fn new(dir: &Path, cwd: &Path) -> Self {
        let pid = std::process::id();
        let path = dir.join(format!("server-{pid}.json"));
        let snap = ServerSnapshot {
            server_pid: pid,
            cwd: cwd.to_string_lossy().replace('\\', "/"),
            active: Vec::new(),
            completed: Vec::new(),
        };
        let spool = Self {
            path,
            state: Mutex::new(snap),
        };
        spool.flush();
        spool
    }

    pub(crate) fn set_cwd(&self, cwd: &Path) {
        let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.cwd = cwd.to_string_lossy().replace('\\', "/");
        atomic_write_json(&self.path, &*guard);
    }

    pub(crate) fn record_started(&self, record: ActiveJobRecord) {
        let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.active.retain(|j| j.id != record.id);
        guard.active.push(record);
        atomic_write_json(&self.path, &*guard);
    }

    pub(crate) fn record_completed(
        &self,
        id: u32,
        command: String,
        cwd: String,
        is_daemon: bool,
        exit_code: Option<i32>,
        duration_ms: u64,
        output_tail: String,
    ) {
        let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.active.retain(|j| j.id != id);
        let finished_unix_ms = unix_ms_now();
        let event_id = format!("{}-{id}-{finished_unix_ms}", guard.server_pid);
        guard.completed.push(CompletedJobRecord {
            event_id,
            id,
            command,
            cwd,
            is_daemon,
            exit_code,
            duration_ms,
            output_tail,
            finished_unix_ms,
            acked: false,
        });
        if guard.completed.len() > MAX_COMPLETED_KEPT {
            let drain = guard.completed.len() - MAX_COMPLETED_KEPT;
            guard.completed.drain(..drain);
        }
        atomic_write_json(&self.path, &*guard);
    }

    pub(crate) fn record_killed(&self, id: u32) {
        let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.active.retain(|j| j.id != id);
        for item in &mut guard.completed {
            if item.id == id {
                item.acked = true;
            }
        }
        atomic_write_json(&self.path, &*guard);
    }

    pub(crate) fn ack_job(&self, id: u32) {
        let mut guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut changed = false;
        for item in &mut guard.completed {
            if item.id == id && !item.acked {
                item.acked = true;
                changed = true;
            }
        }
        if changed {
            atomic_write_json(&self.path, &*guard);
        }
    }

    pub(crate) fn cleanup(&self) {
        let _ = std::fs::remove_file(&self.path);
    }

    fn flush(&self) {
        let guard = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        atomic_write_json(&self.path, &*guard);
    }
}

fn load_cursor(dir: &Path, conv_id: &str) -> (PathBuf, CursorFile) {
    let key = if conv_id.is_empty() { "default" } else { conv_id };
    let path = dir.join(format!("cursor-{}.json", fnv1a_hex(key)));
    let cursor = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    (path, cursor)
}

fn save_cursor(path: &Path, cursor: &mut CursorFile) {
    if cursor.delivered.len() > MAX_CURSOR_IDS {
        let drain = cursor.delivered.len() - MAX_CURSOR_IDS;
        cursor.delivered.drain(..drain);
    }
    atomic_write_json(path, cursor);
}

fn collect_live_state(
    dir: &Path,
    targets: &[String],
    delivered: &HashSet<String>,
) -> (Vec<ActiveJobRecord>, Vec<CompletedJobRecord>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (Vec::new(), Vec::new());
    };
    let mut active = Vec::new();
    let mut completed = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("server-") || !name.ends_with(".json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(snap) = serde_json::from_slice::<ServerSnapshot>(&bytes) else {
            continue;
        };
        if !pid_alive(snap.server_pid) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        for job in snap.active {
            let cwd = if job.cwd.is_empty() { &snap.cwd } else { &job.cwd };
            if !job.is_daemon && path_matches(cwd, targets) {
                active.push(job);
            }
        }
        for ev in snap.completed {
            let cwd = if ev.cwd.is_empty() { &snap.cwd } else { &ev.cwd };
            if !ev.acked && !delivered.contains(&ev.event_id) && path_matches(cwd, targets) {
                completed.push(ev);
            }
        }
    }
    completed.sort_by_key(|e| e.finished_unix_ms);
    (active, completed)
}

fn format_completed_notice(events: &[CompletedJobRecord]) -> String {
    let mut out = String::from("[shill] Background job(s) finished:\n");
    for ev in events {
        let cmd: String = ev.command.chars().take(100).collect();
        let exit_str = ev
            .exit_code
            .map_or_else(|| "?".into(), |c| c.to_string());
        let secs = ev.duration_ms as f64 / 1000.0;
        out.push_str(&format!(
            "- job {} (exit {}, {:.1}s): `{}`\n",
            ev.id, exit_str, secs, cmd
        ));
        if !ev.output_tail.trim().is_empty() {
            out.push_str("  output tail:\n");
            for line in ev.output_tail.lines().take(20) {
                out.push_str("    ");
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out.trim_end().to_owned()
}

fn target_paths(input: &HookInput) -> Vec<String> {
    let mut paths: Vec<String> = input
        .workspace_paths
        .iter()
        .filter(|p| !p.trim().is_empty())
        .cloned()
        .collect();
    if paths.is_empty() && !input.cwd.trim().is_empty() {
        paths.push(input.cwd.clone());
    }
    paths
}

fn handle_pre_invocation(dir: &Path, input: &HookInput) -> serde_json::Value {
    let targets = target_paths(input);
    let (cursor_path, mut cursor) = load_cursor(dir, &input.conversation_id);
    let delivered: HashSet<String> = cursor.delivered.iter().cloned().collect();
    let (_active, completed) = collect_live_state(dir, &targets, &delivered);
    if completed.is_empty() {
        return serde_json::json!({});
    }
    for ev in &completed {
        cursor.delivered.push(ev.event_id.clone());
    }
    save_cursor(&cursor_path, &mut cursor);
    let msg = format_completed_notice(&completed);
    serde_json::json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": msg
                }
            }
        ]
    })
}

fn handle_stop(dir: &Path, input: &HookInput, wait_secs: u64) -> serde_json::Value {
    if !input.termination_reason.is_empty() && input.termination_reason != "NO_TOOL_CALL" {
        return serde_json::json!({});
    }
    let targets = target_paths(input);
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    loop {
        let (cursor_path, mut cursor) = load_cursor(dir, &input.conversation_id);
        let delivered: HashSet<String> = cursor.delivered.iter().cloned().collect();
        let (active, completed) = collect_live_state(dir, &targets, &delivered);
        if !completed.is_empty() {
            for ev in &completed {
                cursor.delivered.push(ev.event_id.clone());
            }
            save_cursor(&cursor_path, &mut cursor);
            let reason = format_completed_notice(&completed);
            return serde_json::json!({
                "decision": "continue",
                "reason": reason
            });
        }
        if active.is_empty() || Instant::now() >= deadline {
            return serde_json::json!({});
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// Entry point for `shill --hook <pre-invocation|stop> [--wait-secs N]`.
pub(crate) fn run_cli(args: &[String]) -> ! {
    let mut mode = String::new();
    let mut wait_secs = DEFAULT_STOP_WAIT_SECS;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--wait-secs" if i + 1 < args.len() => {
                if let Ok(v) = args[i + 1].parse::<u64>() {
                    wait_secs = v;
                }
                i += 2;
            }
            arg if mode.is_empty() && !arg.starts_with('-') => {
                mode = arg.to_owned();
                i += 1;
            }
            _ => i += 1,
        }
    }

    let mut stdin_buf = String::new();
    let _ = std::io::stdin().read_to_string(&mut stdin_buf);
    let input: HookInput = serde_json::from_str(&stdin_buf).unwrap_or_default();
    let dir = events_dir();
    let out = match mode.as_str() {
        "pre-invocation" => handle_pre_invocation(&dir, &input),
        "stop" => handle_stop(&dir, &input, wait_secs),
        _ => serde_json::json!({}),
    };
    println!("{out}");
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_events_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("shill-hooks-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn pre_invocation_is_noop_when_idle_and_delivers_once() {
        let dir = temp_events_dir("pre");
        let work = PathBuf::from("E:/OSS/engrave-mcp");
        let spool = Spool::new(&dir, &work);
        let input = HookInput {
            conversation_id: "conv-1".into(),
            workspace_paths: vec![work.to_string_lossy().into_owned()],
            cwd: work.to_string_lossy().into_owned(),
            termination_reason: String::new(),
        };

        // Idle: returns empty object (preserves KV cache).
        assert_eq!(handle_pre_invocation(&dir, &input), serde_json::json!({}));

        spool.record_started(ActiveJobRecord {
            id: 1,
            command: "echo done".into(),
            cwd: work.to_string_lossy().into_owned(),
            is_daemon: false,
            started_unix_ms: unix_ms_now(),
        });
        assert_eq!(handle_pre_invocation(&dir, &input), serde_json::json!({}));

        spool.record_completed(
            1,
            "echo done".into(),
            work.to_string_lossy().into_owned(),
            false,
            Some(0),
            1250,
            "done\n".into(),
        );
        let first = handle_pre_invocation(&dir, &input);
        let injected = first["injectSteps"][0]["systemMessage"]["systemMessage"]
            .as_str()
            .unwrap();
        assert!(injected.contains("job 1 (exit 0, 1.2s)") || injected.contains("job 1 (exit 0, 1.3s)"), "{injected}");
        assert!(injected.contains("done"), "{injected}");

        // Second invocation delivers nothing (deduped by cursor).
        assert_eq!(handle_pre_invocation(&dir, &input), serde_json::json!({}));
        spool.cleanup();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acked_job_is_not_renotified() {
        let dir = temp_events_dir("acked");
        let work = PathBuf::from("E:/OSS/engrave-mcp");
        let spool = Spool::new(&dir, &work);
        spool.record_completed(2, "ls".into(), work.to_string_lossy().into_owned(), false, Some(0), 100, "ok".into());
        spool.ack_job(2);
        let input = HookInput {
            conversation_id: "conv-2".into(),
            workspace_paths: vec![work.to_string_lossy().into_owned()],
            ..Default::default()
        };
        assert_eq!(handle_pre_invocation(&dir, &input), serde_json::json!({}));
        spool.cleanup();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_hook_respects_cancel_and_daemons_and_wakes_on_completion() {
        let dir = temp_events_dir("stop");
        let work = PathBuf::from("E:/OSS/engrave-mcp");
        let spool = std::sync::Arc::new(Spool::new(&dir, &work));

        // Daemon job does not block stop.
        spool.record_started(ActiveJobRecord {
            id: 1,
            command: "dev-server".into(),
            cwd: work.to_string_lossy().into_owned(),
            is_daemon: true,
            started_unix_ms: unix_ms_now(),
        });
        let input = HookInput {
            conversation_id: "conv-3".into(),
            workspace_paths: vec![work.to_string_lossy().into_owned()],
            termination_reason: "NO_TOOL_CALL".into(),
            ..Default::default()
        };
        assert_eq!(handle_stop(&dir, &input, 1), serde_json::json!({}));

        // Non-daemon job does not block USER_CANCELED.
        spool.record_started(ActiveJobRecord {
            id: 2,
            command: "build".into(),
            cwd: work.to_string_lossy().into_owned(),
            is_daemon: false,
            started_unix_ms: unix_ms_now(),
        });
        let cancelled = HookInput {
            termination_reason: "USER_CANCELED".into(),
            ..input.clone()
        };
        assert_eq!(handle_stop(&dir, &cancelled, 5), serde_json::json!({}));

        // Completes asynchronously while stop hook waits -> returns continue.
        let spool_bg = std::sync::Arc::clone(&spool);
        let work_str = work.to_string_lossy().into_owned();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            spool_bg.record_completed(2, "build".into(), work_str, false, Some(0), 200, "built ok".into());
        });
        let res = handle_stop(&dir, &input, 5);
        handle.join().unwrap();
        assert_eq!(res["decision"], "continue", "{res}");
        assert!(res["reason"].as_str().unwrap().contains("built ok"), "{res}");

        spool.cleanup();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
