//! `bash --mcp`: the MCP server, driven over stdio as a client drives it.

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("shill-mcp-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
    /// The root the client offers (`roots/list`), if any.
    root: Option<PathBuf>,
}

impl Client {
    fn start(cwd: &Path) -> Self {
        Self::start_with_options(cwd, None, &[])
    }

    fn start_with_root(cwd: &Path, root: Option<&Path>) -> Self {
        Self::start_with_options(cwd, root, &[])
    }

    fn start_with_options(
        cwd: &Path,
        root: Option<&Path>,
        env: &[(&str, &std::ffi::OsStr)],
    ) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_bash"));
        cmd.arg("--mcp")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("start bash --mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut c = Self {
            child,
            stdin,
            stdout,
            next: 0,
            root: root.map(Path::to_path_buf),
        };
        let caps = if root.is_some() {
            json!({"roots": {}})
        } else {
            json!({})
        };
        let info = c.request(
            "initialize",
            &json!({"protocolVersion": "2025-06-18", "capabilities": caps, "clientInfo": {"name": "test", "version": "1"}}),
        );
        assert_eq!(info["serverInfo"]["name"], "shill");
        c.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}}));
        c
    }

    fn send(&mut self, msg: &Value) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: &Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "server closed"
            );
            let msg: Value = serde_json::from_str(&line).unwrap();
            // The server asking for the client's roots.
            if msg["method"] == "roots/list" {
                let uri = self.root.as_ref().map(|r| {
                    let p = r.to_string_lossy().replace('\\', "/");
                    if p.starts_with('/') {
                        format!("file://{p}")
                    } else {
                        format!("file:///{p}")
                    }
                });
                let roots: Vec<Value> = uri.into_iter().map(|u| json!({"uri": u})).collect();
                self.send(&json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"roots": roots}}));
                continue;
            }
            if msg["id"] == id {
                assert!(msg.get("error").is_none(), "{msg}");
                return msg["result"].clone();
            }
        }
    }

    /// Calls a tool; returns its text and whether it reported an error.
    fn call(&mut self, tool: &str, args: &Value) -> (String, bool) {
        let r = self.request("tools/call", &json!({"name": tool, "arguments": args}));
        let text = r["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["text"].as_str())
            .collect();
        (text, r["isError"].as_bool().unwrap_or(false))
    }

    fn bash(&mut self, command: &str) -> String {
        self.call("bash", &json!({"command": command})).0
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn parse_job_id(text: &str, marker: &str) -> u64 {
    let at = text
        .find(marker)
        .unwrap_or_else(|| panic!("missing marker {marker:?} in: {text}"))
        + marker.len();
    text[at..]
        .split(|c: char| !c.is_ascii_digit())
        .next()
        .unwrap()
        .parse()
        .unwrap_or_else(|e| panic!("failed to parse job id from {text:?}: {e}"))
}

#[test]
fn lists_four_tools_with_plain_schemas() {
    let dir = TempDir::new("list");
    let mut c = Client::start(dir.path());
    let tools = c.request("tools/list", &json!({}));
    let list = tools["tools"].as_array().unwrap();
    let mut names: Vec<_> = list
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["bash", "bash_kill", "bash_output", "bash_wait"]);
    // Integer formats clients' schema checkers know (Gemini's rejects "uint32").
    assert!(!tools.to_string().contains("uint"), "{tools}");
    // WaitMode is a typed enum in the JSON Schema so agents see exact allowed values.
    let wait_tool = list.iter().find(|t| t["name"] == "bash_wait").unwrap();
    let wait_schema = wait_tool["inputSchema"].to_string();
    assert!(
        wait_schema.contains("\"any\"") && wait_schema.contains("\"all\""),
        "{wait_schema}"
    );
}

#[test]
fn directory_and_exports_carry_over() {
    let dir = TempDir::new("state");
    let mut c = Client::start(dir.path());
    let r = c.bash("mkdir -p sub && cd sub && export SILL_T=kept && LOCAL_T=1");
    assert!(
        r.contains("--- exit 0 · cwd ") && r.contains("/sub · "),
        "{r}"
    );
    let r = c.bash("echo \"[$(basename \"$PWD\")] [$SILL_T] [${LOCAL_T-unset}]\"");
    assert!(r.starts_with("[sub] [kept] [unset]\n"), "{r}");
    // However the command ends.
    let r = c.bash("cd .. && exit 3");
    assert!(
        r.contains("--- exit 3 · cwd ") && !r.contains("/sub · "),
        "{r}"
    );
    let r = c.bash("unset SILL_T; echo out; echo err >&2");
    assert!(r.starts_with("out\n--- stderr ---\nerr\n--- exit 0"), "{r}");
    assert!(c.bash("echo \"[${SILL_T-gone}]\"").starts_with("[gone]"));
}

#[test]
fn a_commands_own_exit_trap_doesnt_lose_the_state() {
    let dir = TempDir::new("trap");
    let mut c = Client::start(dir.path());
    let r = c.bash("mkdir -p build && cd build && export SILL_T=kept; tmp=$(mktemp -d); trap 'rm -rf \"$tmp\"' EXIT");
    assert!(r.contains("/build · "), "{r}");
    let r = c.bash("echo \"[$(basename \"$PWD\")] [$SILL_T]\"");
    assert!(r.starts_with("[build] [kept]\n"), "{r}");
}

#[test]
fn functions_aliases_and_options_carry_over() {
    let dir = TempDir::new("funcs");
    let mut c = Client::start(dir.path());
    c.bash("greet() { echo \"hi $1\"; }; alias say='echo said'; set -o pipefail; set -e");
    let r = c.bash(
        "greet there; say it; false | true; echo \"pipefail=$?\"; false; echo \"after false\"",
    );
    assert!(
        r.starts_with("hi there\nsaid it\npipefail=1\nafter false\n"),
        "{r}"
    );
}

#[test]
fn arguments_models_get_wrong() {
    let dir = TempDir::new("args");
    let mut c = Client::start(dir.path());
    // Claude Code's own name for the timeout.
    let (r, _) = c.call("bash", &json!({"command": "sleep 20", "timeout": 1500}));
    assert!(r.contains("stopped after 1."), "{r}");
    let (r, err) = c.call("bash", &json!({"command": "echo hi", "timout_ms": 10}));
    assert!(
        err && r.contains("`timout_ms`") && r.contains("timeout_ms"),
        "{r}"
    );
    let (r, err) = c.call(
        "bash",
        &json!({"command": "echo hi", "description": "say hi"}),
    );
    assert!(!err && r.starts_with("hi\n"), "{r}");

    // Unknown arguments on bash_wait, bash_output, and bash_kill fail loudly too.
    let (r, err) = c.call("bash_wait", &json!({"timeout_ms": 1000}));
    assert!(
        err && r.contains("`timeout_ms`") && r.contains("wait_ms"),
        "{r}"
    );
    let (r, err) = c.call("bash_wait", &json!({"job_ids": [1]}));
    assert!(err && r.contains("`job_ids`") && r.contains("ids"), "{r}");
    let (r, err) = c.call("bash_output", &json!({"id": 1, "timeout_ms": 100}));
    assert!(
        err && r.contains("`timeout_ms`") && r.contains("wait_ms"),
        "{r}"
    );
    let (r, err) = c.call("bash_kill", &json!({"id": 1, "force": true}));
    assert!(err && r.contains("`force`"), "{r}");

    // Job ids start at 1 and may come as strings.
    let (r, _) = c.call(
        "bash",
        &json!({"command": "sleep 60", "run_in_background": true}),
    );
    assert!(r.starts_with("started background job 1 "), "{r}");
    let (r, err) = c.call("bash_kill", &json!({"id": "1"}));
    assert!(!err && r.contains("(stopped)"), "{r}");
}

#[test]
fn errors_read_as_in_a_terminal() {
    let dir = TempDir::new("errors");
    let mut c = Client::start(dir.path());
    let r = c.bash("echo \"[$0]\"; nosuchcommand_xyz");
    assert!(r.starts_with("[bash]\n"), "{r}");
    assert!(
        r.contains("bash: line 1: nosuchcommand_xyz: command not found"),
        "{r}"
    );
    assert!(!r.contains("cmd.sh"), "{r}");
    let r = c.bash("f() {");
    assert!(
        r.contains("bash: line ") && r.contains("syntax error") && !r.contains("cmd.sh"),
        "{r}"
    );
}

#[test]
fn the_tools_listed_are_the_ones_here() {
    let dir = TempDir::new("tools");
    let mut c = Client::start(dir.path());
    let tools = c.request("tools/list", &json!({}));
    let bash = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "bash")
        .unwrap();
    let text = bash["description"].as_str().unwrap();
    assert!(
        text.contains("grep, sed, awk") && !text.contains("{tools}"),
        "{text}"
    );
}

#[test]
fn text_is_utf8_and_plain() {
    let dir = TempDir::new("text");
    let mut c = Client::start(dir.path());
    let r = c.bash("printf '\\033[1;31m中文 ✓\\033[0m\\r\\n'");
    assert!(r.starts_with("中文 ✓\n--- exit 0"), "{r:?}");
}

#[test]
fn a_timeout_ends_the_command_and_what_it_started() {
    let dir = TempDir::new("timeout");
    let mut c = Client::start(dir.path());
    let started = Instant::now();
    let r = c
        .call(
            "bash",
            &json!({"command": "bash -c 'sleep 3; echo late > late.txt' & sleep 30", "timeout_ms": 1000}),
        )
        .0;
    assert!(started.elapsed() < Duration::from_secs(10), "{r}");
    assert!(r.contains("stopped after"), "{r}");
    std::thread::sleep(Duration::from_secs(4));
    assert!(
        !dir.path().join("late.txt").exists(),
        "the background program survived the timeout"
    );
}

#[test]
fn a_program_left_running_doesnt_hold_the_call() {
    let dir = TempDir::new("leftover");
    let mut c = Client::start(dir.path());
    let started = Instant::now();
    let r = c.bash("bash -c 'sleep 5' & echo started");
    assert!(r.starts_with("started\n"), "{r}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn background_jobs() {
    let dir = TempDir::new("jobs");
    let mut c = Client::start(dir.path());
    let (r, _) = c.call(
        "bash",
        &json!({"command": "echo one; sleep 1; echo two", "run_in_background": true}),
    );
    let id = parse_job_id(&r, "started background job ");
    let mut seen = String::new();
    for _ in 0..20 {
        let (r, err) = c.call("bash_output", &json!({"id": id, "wait_ms": 1000}));
        assert!(!err, "{r}");
        seen.push_str(&r);
        if r.contains("ended, exit 0") {
            break;
        }
    }
    assert!(
        seen.contains("one\n") && seen.contains("two\n") && seen.contains("ended, exit 0"),
        "{seen}"
    );

    let (r, _) = c.call(
        "bash",
        &json!({"command": "sleep 60", "run_in_background": true}),
    );
    let id = parse_job_id(&r, "started background job ");
    let (r, _) = c.call("bash_kill", &json!({"id": id}));
    assert!(r.contains("(stopped)"), "{r}");
    let (r, err) = c.call("bash_output", &json!({"id": id}));
    assert!(err && r.contains("no background job"), "{r}");
}

#[cfg(windows)]
#[test]
fn programs_a_command_leaves_running_become_a_job() {
    let dir = TempDir::new("adopt");
    let mut c = Client::start(dir.path());
    // cmd starts ping and exits: the command is done, ping isn't.
    let r = c.bash("cmd //c 'start /b ping -n 30 127.0.0.1 >nul'; echo started");
    assert!(r.starts_with("started\n"), "{r}");
    let id = parse_job_id(&r, "still running: background job ");
    let (r, _) = c.call("bash_kill", &json!({"id": id}));
    assert!(r.contains("(stopped)"), "{r}");
}

#[test]
fn starts_in_the_root_the_client_offers() {
    let root = TempDir::new("root-project");
    let elsewhere = TempDir::new("root-elsewhere");
    let mut c = Client::start_with_root(elsewhere.path(), Some(root.path()));
    let r = c.bash("basename \"$PWD\"");
    assert!(
        r.starts_with(&format!(
            "{}\n",
            root.path().file_name().unwrap().to_string_lossy()
        )),
        "{r}"
    );
}

#[test]
fn auto_backgrounds_on_wait_ms_without_killing() {
    let dir = TempDir::new("autobg");
    let mut c = Client::start(dir.path());
    let (r, err) = c.call(
        "bash",
        &json!({"command": "echo early; sleep 1; echo finished_ok", "wait_ms": 300}),
    );
    assert!(!err, "{r}");
    let id = parse_job_id(&r, "still running as background job ");

    let (w, err) = c.call(
        "bash_wait",
        &json!({"ids": [id], "mode": "all", "wait_ms": 10000}),
    );
    assert!(!err, "{w}");
    assert!(
        w.contains("finished_ok") && w.contains("ended, exit 0"),
        "{w}"
    );
}

#[test]
fn bash_wait_supports_any_all_and_ignores_daemons() {
    let dir = TempDir::new("wait-multi");
    let mut c = Client::start(dir.path());
    let (r1, _) = c.call(
        "bash",
        &json!({"command": "sleep 0.2; echo fast_done", "run_in_background": true}),
    );
    let (r2, _) = c.call(
        "bash",
        &json!({"command": "sleep 1.2; echo slow_done", "run_in_background": true}),
    );
    let (rd, _) = c.call(
        "bash",
        &json!({"command": "sleep 60", "run_in_background": true, "is_daemon": true}),
    );
    let id1 = parse_job_id(&r1, "started background job ");
    let id2 = parse_job_id(&r2, "started background job ");
    let id_daemon = parse_job_id(&rd, "started background job ");

    // Wait-any returns fast job quickly while slow job still runs.
    let (w_any, err) = c.call(
        "bash_wait",
        &json!({"ids": [id1, id2], "mode": "any", "wait_ms": 10000}),
    );
    assert!(!err, "{w_any}");
    assert!(
        w_any.contains("fast_done") && w_any.contains("ended, exit 0"),
        "{w_any}"
    );

    // Default wait-all (omitting ids) waits for slow job and ignores the daemon.
    let (w_all, err) = c.call("bash_wait", &json!({"mode": "all", "wait_ms": 10000}));
    assert!(!err, "{w_all}");
    assert!(
        w_all.contains("slow_done") && w_all.contains("ended, exit 0"),
        "{w_all}"
    );
    assert!(!w_all.contains(&format!("[job {id_daemon}]")), "{w_all}");

    let (k, err) = c.call("bash_kill", &json!({"id": id_daemon}));
    assert!(!err && k.contains("(stopped)"), "{k}");
}

#[test]
fn bash_wait_does_not_miss_rapid_job_completion() {
    let dir = TempDir::new("wait-race");
    let mut c = Client::start(dir.path());
    let started = Instant::now();
    for i in 0..8 {
        let (r, err) = c.call(
            "bash",
            &json!({"command": format!("echo fast-{i}"), "run_in_background": true}),
        );
        assert!(!err, "{r}");
        let id = parse_job_id(&r, "started background job ");
        // A lost Notify wakeup here would stall until wait_ms (30 s).
        let (w, err) = c.call(
            "bash_wait",
            &json!({"ids": [id], "mode": "all", "wait_ms": 30000}),
        );
        assert!(!err, "{w}");
        assert!(
            w.contains(&format!("fast-{i}")) && w.contains("ended, exit 0"),
            "{w}"
        );
    }
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "rapid bash_wait took {:?} (possible lost wakeup)",
        started.elapsed()
    );
}

#[test]
fn hook_cli_delivers_completion_from_live_mcp_server() {
    let dir = TempDir::new("hook-e2e");
    let events = dir.path().join("events");
    std::fs::create_dir_all(&events).unwrap();

    let mut c = Client::start_with_options(
        dir.path(),
        None,
        &[("SHILL_EVENTS_DIR", events.as_os_str())],
    );

    let (r, err) = c.call(
        "bash",
        &json!({"command": "echo hook_payload_ok", "run_in_background": true}),
    );
    assert!(!err && r.starts_with("started background job "), "{r}");

    // Invoke `shill --hook stop --wait-secs 5` while the job finishes.
    let payload = json!({
        "conversationId": "conv-e2e",
        "workspacePaths": [dir.path().to_string_lossy()],
        "cwd": dir.path().to_string_lossy(),
        "terminationReason": "NO_TOOL_CALL"
    })
    .to_string();
    let mut hook = Command::new(env!("CARGO_BIN_EXE_shill"))
        .args(["--hook", "stop", "--wait-secs", "5"])
        .env("SHILL_EVENTS_DIR", &events)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("run shill --hook stop");
    hook.stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let out = hook.wait_with_output().unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["decision"], "continue", "{v}");
    assert!(
        v["reason"].as_str().unwrap().contains("hook_payload_ok"),
        "{v}"
    );

    // Follow-up pre-invocation sees nothing new (deduped) -> `{}` (KV-cache safe).
    let mut pre = Command::new(env!("CARGO_BIN_EXE_shill"))
        .args(["--hook", "pre-invocation"])
        .env("SHILL_EVENTS_DIR", &events)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("run shill --hook pre-invocation");
    pre.stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let pre_out = pre.wait_with_output().unwrap();
    let pv: Value = serde_json::from_slice(&pre_out.stdout).unwrap();
    assert_eq!(pv, json!({}), "{pv}");
}
