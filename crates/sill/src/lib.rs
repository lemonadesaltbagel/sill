//! `shill`: the brush-based Bash interpreter with native Windows adapter and enhanced MCP server.

/// Runs the shell with the process's command line. Never returns normally.
pub fn run() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let rest_args = args.get(1..).unwrap_or(&[]);

    if rest_args.first().is_some_and(|a| a == hooks::HOOK_ARG) {
        let rest: Vec<String> = rest_args[1..]
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        hooks::run_cli(&rest);
    }
    if rest_args
        .first()
        .is_some_and(|a| a == NO_EDITOR_ARG || a == LEGACY_NO_EDITOR_ARG)
    {
        eprintln!(
            "shill: git asked for an editor, and no one is at a terminal to use one: give the \
             message with -m (or --no-edit to keep the one it has)"
        );
        std::process::exit(0);
    }
    #[cfg(windows)]
    if rest_args
        .first()
        .is_some_and(|a| a == console::HELPER_ARG || a == console::LEGACY_HELPER_ARG)
    {
        console::run_helper();
    }
    // A command of shill's MCP server: save the session's state as the shell ends. The
    // variable is the server's to this process only, so it isn't passed on.
    if let Some(base) = util::env_var_os("MCP_STATE") {
        // SAFETY: the process is single-threaded here (before the shell's runtime starts).
        unsafe {
            std::env::remove_var(mcp::STATE_VAR);
            std::env::remove_var(mcp::LEGACY_STATE_VAR);
        }
        brush_shell::session_state::save_on_exit(base.into());
    }
    trace_invocation(&args);
    if rest_args.len() == 1 && rest_args[0] == "--help" {
        // What shill is, before brush's option list: `--help` is where an agent that meets an
        // unknown shell looks first.
        print!("{}", help_header());
    }
    if rest_args.len() == 1 && rest_args[0] == "--version" {
        println!(
            "shill {} (brush {}, {})",
            env!("CARGO_PKG_VERSION"),
            brush_shell::productinfo::PRODUCT_VERSION,
            brush_shell::productinfo::PRODUCT_GIT_VERSION
        );
        std::process::exit(0);
    }
    #[cfg(windows)]
    {
        console::own_std_handles();
        console::ensure_invisible();
        tools::put_tools_dir_on_path();
        tools::ensure_drive_tmp();
        env_defaults::apply();
        let rest_str: Vec<String> = rest_args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        if let Some(note) = script_hint::hint(&rest_str, |name| std::env::var(name).ok()) {
            eprintln!("{note}");
        }
    }
    if rest_args.len() == 1 && rest_args[0] == mcp::ARG {
        mcp::serve();
    }

    brush_shell::entry::run();
}

/// The start of `--help`: shill, its MCP server and its settings.
fn help_header() -> String {
    format!(
        "\
shill {}: native Bash for Windows, for coding agents (https://github.com/Locietta/shill)

  bash.exe -c 'COMMAND'    run a command          bash.exe SCRIPT [ARGS]   run a script
  bash.exe --mcp           an MCP server on stdin/stdout (tools: bash, bash_wait, bash_output, bash_kill)
  bash.exe --hook <event>  Antigravity lifecycle hook handler (pre-invocation, stop)

Settings (environment): SHILL_CONSOLE_CP (code page, default 65001), SHILL_MCP_ROOT (where
MCP commands start), SHILL_EVENTS_DIR (background job spool dir), SHILL_NO_ENV_DEFAULTS=1,
SHILL_TRACE=FILE. Bundled tools are in SHILL_TOOLS_DIR (also mirrored to SILL_TOOLS_DIR).

Shell options (shill is a fork of sill/brush):

",
        env!("CARGO_PKG_VERSION")
    )
}

/// The argument that makes shill the editor git gets when no one is at a terminal (see
/// `env_defaults::no_editor_for_git`).
const NO_EDITOR_ARG: &str = "--shill-no-editor";
const LEGACY_NO_EDITOR_ARG: &str = "--sill-no-editor";

#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "used on Windows; tested everywhere")
)]
mod script_hint;

mod hooks;
mod mcp;
mod util;

fn format_trace_line(pid: u32, cwd: &str, argv: &[String]) -> String {
    let mut line = serde_json::json!({
        "pid": pid,
        "cwd": cwd,
        "argv": argv,
    })
    .to_string();
    line.push('\n');
    line
}

/// `SHILL_TRACE=<file>` (or `SILL_TRACE`) appends each invocation's arguments and working
/// directory to the file, one JSON line each.
fn trace_invocation(args: &[std::ffi::OsString]) {
    use std::io::Write as _;

    let Some(path) = util::env_var_os("TRACE") else {
        return;
    };
    let argv: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let cwd = std::env::current_dir()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    let line = format_trace_line(std::process::id(), &cwd, &argv);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Started without a console (Claude Code starts the shell detached), sill would give every
/// console program it runs a new console of its own, each with a window: one flashing up
/// per command on the user's screen, and no console state shared between them (a `chcp`
/// didn't carry from one program to the next). Git Bash (Cygwin) creates an
/// invisible console for its programs in that case, and so does sill. Windows 11 24H2 and
/// later have `AllocConsoleWithOptions` for it; on older versions sill attaches to the
/// windowless console of a short-lived helper process (`attach_helper_console`). If both
/// fail, the launcher starts each program with `CREATE_NO_WINDOW` (brush-core
/// `compose_std_command`).
///
/// That console's code pages are UTF-8 (65001). The harness reads output as UTF-8, and
/// console programs (cmd, PowerShell 5.1, MSVC, ipconfig, ...) write in the console's code
/// page: with the OEM default, their text in any non-ASCII language reached the model as
/// mojibake, and characters outside the code page were lost as `?`. Under 65001 Windows'
/// own messages also come out in English. Only a console sill created, or a windowless one
/// it was started with alone (`CREATE_NO_WINDOW`), is changed, never a terminal. Batch files are then read as UTF-8 too: ones saved in the old local
/// code page with non-ASCII text misread, so `SILL_CONSOLE_CP=<code page>` (e.g. 936)
/// sets another one.
#[cfg(windows)]
mod console {
    use windows_sys::Win32::Foundation::{HANDLE, S_OK};
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetConsoleCP, GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetConsoleCP, SetConsoleOutputCP, SetStdHandle,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

    /// The argument that makes shill a console helper (see `attach_helper_console`).
    pub(crate) const HELPER_ARG: &str = "--shill-console-helper";
    pub(crate) const LEGACY_HELPER_ARG: &str = "--sill-console-helper";

    /// `ALLOC_CONSOLE_OPTIONS`, declared here: the function is looked up at run time, so
    /// sill still starts on Windows versions without it.
    #[repr(C)]
    struct AllocConsoleOptions {
        mode: i32,
        use_show_window: i32,
        show_window: u16,
    }
    const ALLOC_CONSOLE_MODE_NO_WINDOW: i32 = 2;
    type AllocConsoleWithOptions =
        unsafe extern "system" fn(*const AllocConsoleOptions, *mut i32) -> i32;

    /// Makes sill's own standard handles non-inheritable. Windows gives a child every
    /// inheritable handle of its parent, so a background job (`server > log 2>&1 &`) kept a
    /// copy of the harness's stdout pipe and the harness never saw it close: opencode (and
    /// any `communicate()`-style runner) waited until its timeout. Children still get their
    /// standard streams: the launcher passes them as duplicates made for each child.
    pub(crate) fn own_std_handles() {
        use windows_sys::Win32::Foundation::{
            HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
        };
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: plain Win32 calls; a failure (no handle, a console) is harmless.
            unsafe {
                let h = GetStdHandle(id);
                if !h.is_null() && h != INVALID_HANDLE_VALUE {
                    SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
                }
            }
        }
    }

    /// Creates an invisible console if sill has none. Returns whether it did.
    pub(crate) fn ensure_invisible() -> bool {
        // SAFETY: plain Win32 call; GetConsoleCP returns 0 when there's no console.
        if unsafe { GetConsoleCP() } != 0 {
            if own_hidden_console() {
                set_code_page();
            }
            return false;
        }
        // A new or attached console becomes the standard handles that weren't redirected;
        // sill's own (the harness's pipes) must stay as they are.
        let ids: [STD_HANDLE; 3] = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
        // SAFETY: plain Win32 calls.
        let saved: Vec<HANDLE> = ids.iter().map(|&id| unsafe { GetStdHandle(id) }).collect();
        let forced_fallback = super::util::env_flag("CONSOLE_FALLBACK");
        let ok = match alloc_console_with_options() {
            Some(alloc) if !forced_fallback => alloc(),
            _ => attach_helper_console(),
        };
        for (&id, &handle) in ids.iter().zip(&saved) {
            // SAFETY: restoring the handles read above.
            unsafe { SetStdHandle(id, handle) };
        }
        if ok {
            set_code_page();
        }
        ok
    }

    /// Whether sill was started with a console of its own that has no window: what a
    /// harness's `CREATE_NO_WINDOW` gives it (Node's `windowsHide`, Python's
    /// `CREATE_NO_WINDOW`). That console is as much sill's as one it creates; it got the
    /// system's OEM code page (936 on a Chinese system), so console programs' text reached
    /// the harness in GBK. A console with a window, or a pseudoconsole (Windows Terminal,
    /// VS Code), or one shared with the process that started sill, is someone's terminal.
    fn own_hidden_console() -> bool {
        use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
        // SAFETY: plain Win32 calls; the list holds as many entries as it's given room for.
        unsafe {
            if !GetConsoleWindow().is_null() {
                return false;
            }
            let mut pids = [0u32; 4];
            GetConsoleProcessList(pids.as_mut_ptr(), 4) == 1 && pids[0] == std::process::id()
        }
    }

    /// Sets the console's code pages: UTF-8, or `SHILL_CONSOLE_CP` / `SILL_CONSOLE_CP`.
    fn set_code_page() {
        let cp = super::util::env_var("CONSOLE_CP")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(65001);
        // SAFETY: plain Win32 calls on sill's own console.
        unsafe {
            SetConsoleOutputCP(cp);
            SetConsoleCP(cp);
        }
    }

    /// Windows 11 24H2 and later: `AllocConsoleWithOptions(NO_WINDOW)`.
    fn alloc_console_with_options() -> Option<impl Fn() -> bool> {
        // SAFETY: plain Win32 calls; the function pointer is checked for presence.
        unsafe {
            let kernel32: Vec<u16> = "kernel32.dll".encode_utf16().chain(Some(0)).collect();
            let module = GetModuleHandleW(kernel32.as_ptr());
            if module.is_null() {
                return None;
            }
            let proc = GetProcAddress(module, c"AllocConsoleWithOptions".as_ptr().cast())?;
            // SAFETY: the documented signature of AllocConsoleWithOptions.
            let alloc: AllocConsoleWithOptions = std::mem::transmute(proc);
            Some(move || {
                let options = AllocConsoleOptions {
                    mode: ALLOC_CONSOLE_MODE_NO_WINDOW,
                    use_show_window: 0,
                    show_window: 0,
                };
                let mut result = 0;
                alloc(&raw const options, &raw mut result) == S_OK
            })
        }
    }

    /// Earlier Windows (Cygwin's workaround, in short): start a helper (sill itself) with
    /// `CREATE_NO_WINDOW`, which gives it a console with no window, attach to that console,
    /// and let the helper go. The console lives on while sill is attached.
    fn attach_helper_console() -> bool {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let Ok(mut helper) = std::process::Command::new(exe)
            .arg(HELPER_ARG)
            .env_remove("SHILL_TRACE")
            .env_remove("SILL_TRACE")
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return false;
        };
        // The console exists from process creation; a retry covers a slow start.
        let mut attached = false;
        for _ in 0..50 {
            // SAFETY: plain Win32 call with the helper's process id.
            if unsafe { AttachConsole(helper.id()) } != 0 {
                attached = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        // Closing its stdin ends the helper.
        drop(helper.stdin.take());
        let _ = helper.wait();
        attached
    }

    /// The helper: waits for its stdin to close, then exits.
    pub(crate) fn run_helper() -> ! {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        std::process::exit(0)
    }
}

/// Bundled native tools that aren't coreutils (grep, sed, awk, find, xargs, diff, ...)
/// live in `tools\` beside the executable. The coreutils are built in.
#[cfg(windows)]
mod tools {
    use std::ffi::OsString;
    use std::path::PathBuf;

    /// Puts `<exe dir>\tools` first on `PATH`, so the bundled tools are the ones every
    /// command finds: deterministic GNU-style behaviour whatever else is installed
    /// (e.g. Git's MSYS tools, which re-parse their command lines). It's visible in
    /// `$PATH`, and `SILL_NO_TOOLS=1` turns it off.
    pub(crate) fn put_tools_dir_on_path() {
        let mut dirs = vec![];
        // sill's own directory first, so `bash script.sh` and `#!/bin/bash` run sill, not
        // whatever other bash.exe is on PATH (Git's, or WSL's launcher).
        if let Some(exe_dir) = real_exe().and_then(|e| e.parent().map(PathBuf::from)) {
            dirs.push(exe_dir);
        }
        let no_tools = super::util::env_flag("NO_TOOLS");
        if !no_tools && let Some(dir) = tools_dir() {
            // SAFETY: called first thing in `main`, before the shell starts any threads.
            // Mirror both SHILL_TOOLS_DIR and SILL_TOOLS_DIR so brush-core's bundled-tool
            // detection and external scripts both find the tools directory.
            unsafe {
                std::env::set_var("SHILL_TOOLS_DIR", &dir);
                std::env::set_var("SILL_TOOLS_DIR", &dir);
            }
            dirs.push(dir);
        }

        let current = std::env::var_os("PATH").unwrap_or_default();
        let present: Vec<PathBuf> = std::env::split_paths(&current).collect();
        let mut path = OsString::new();
        for dir in dirs {
            if present
                .iter()
                .any(|p| p.as_os_str().eq_ignore_ascii_case(dir.as_os_str()))
            {
                continue;
            }
            path.push(dir.as_os_str());
            path.push(";");
        }
        if path.is_empty() {
            return;
        }
        path.push(&current);
        // SAFETY: called first thing in `main`, before the shell starts any threads.
        unsafe { std::env::set_var("PATH", path) };
    }

    /// `/tmp` in sill is what Windows makes of it: `\tmp` on the current drive, the same
    /// directory every program given a `/tmp/...` path opens (and Claude Code's file tools
    /// use). Create it if it's missing so `> /tmp/x` works; failures are ignored.
    pub(crate) fn ensure_drive_tmp() {
        let Ok(cwd) = std::env::current_dir() else {
            return;
        };
        let Some(std::path::Component::Prefix(prefix)) = cwd.components().next() else {
            return;
        };
        let mut tmp = OsString::from(prefix.as_os_str());
        tmp.push("\\tmp");
        let tmp = PathBuf::from(tmp);
        if !tmp.is_dir() {
            let _ = std::fs::create_dir(&tmp);
        }
    }

    /// The executable's real path. Started through a link (winget puts one for a portable
    /// package in its Links folder), `current_exe` is the link's path, whose directory has
    /// no `tools`.
    fn real_exe() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let Ok(real) = std::fs::canonicalize(&exe) else {
            return Some(exe);
        };
        let real = real.to_string_lossy();
        Some(PathBuf::from(
            super::util::strip_verbatim_prefix(&real).into_owned(),
        ))
    }

    fn tools_dir() -> Option<PathBuf> {
        let exe = real_exe()?;
        let dir = exe.parent()?.join("tools");
        dir.is_dir().then_some(dir)
    }
}

/// Agent-friendly defaults for the tools agents run (vetted against each
/// tool's docs): UTF-8 Python output through pipes, English and quiet .NET/MSBuild, no
/// prompts or pagers from git/npm/pip, telemetry off. Set only where the user hasn't set
/// the variable; `SILL_NO_ENV_DEFAULTS=1` turns this off. All visible with `env`.
#[cfg(windows)]
mod env_defaults {
    const DEFAULTS: &[(&str, &str)] = &[
        // Python on Windows writes cp1252 to a pipe and fails on non-ASCII text.
        ("PYTHONUTF8", "1"),
        ("PYTHONIOENCODING", "utf-8"),
        ("PYTHONUNBUFFERED", "1"),
        ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
        ("PIP_NO_INPUT", "1"),
        ("DOTNET_CLI_TELEMETRY_OPTOUT", "1"),
        ("DOTNET_NOLOGO", "1"),
        ("DOTNET_CLI_UI_LANGUAGE", "en-US"),
        ("VSLANG", "1033"),
        // Lingering MSBuild nodes hold file locks.
        ("MSBUILDDISABLENODEREUSE", "1"),
        ("MSBUILDTERMINALLOGGER", "off"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GCM_INTERACTIVE", "never"),
        ("GIT_PAGER", "cat"),
        ("PAGER", "cat"),
        ("NO_UPDATE_NOTIFIER", "1"),
        ("npm_config_update_notifier", "false"),
        ("npm_config_fund", "false"),
        ("POWERSHELL_TELEMETRY_OPTOUT", "1"),
        ("POWERSHELL_UPDATECHECK", "Off"),
    ];

    /// Forced color in captured output is noise; Python 3.13+ even reads FORCE_COLOR=0 as
    /// "on". (`CI` is deliberately never touched: it changes pnpm/yarn installs.)
    const REMOVE: &[&str] = &["FORCE_COLOR", "CLICOLOR_FORCE"];

    /// git prints non-ASCII paths as octal escapes (`"\344\270\255.txt"`) unless
    /// `core.quotepath` is off. Set through `GIT_CONFIG_COUNT` (which outranks config files),
    /// so only when the user passes no config that way and their global config doesn't
    /// mention quotepath.
    fn git_quotepath_off() {
        let set = |name: &str| std::env::var_os(name).is_some();
        if set("GIT_CONFIG_COUNT") || set("GIT_CONFIG_PARAMETERS") {
            return;
        }
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
        let globals = [
            std::env::var_os("GIT_CONFIG_GLOBAL").map(std::path::PathBuf::from),
            home.as_ref()
                .map(|h| std::path::Path::new(h).join(".gitconfig")),
            std::env::var_os("XDG_CONFIG_HOME")
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    home.as_ref()
                        .map(|h| std::path::Path::new(h).join(".config"))
                })
                .map(|d| d.join("git").join("config")),
        ];
        let mentioned = globals.iter().flatten().any(|f| {
            std::fs::read_to_string(f).is_ok_and(|t| t.to_ascii_lowercase().contains("quotepath"))
        });
        if mentioned {
            return;
        }
        for (name, value) in [
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "core.quotepath"),
            ("GIT_CONFIG_VALUE_0", "false"),
        ] {
            // SAFETY: called first thing in `main`, before the shell starts any threads.
            unsafe { std::env::set_var(name, value) };
        }
    }

    /// Windows' messages (behind every "No such file" or "Access denied" that sill and its
    /// built-in tools print) come in the user's UI language, while the programs agents run
    /// (git, the GNU tools, Python, .NET with the defaults above) speak English, and a mix
    /// of the two in one transcript is harder to read. So sill's own process prefers
    /// English, unless LC_ALL, LC_MESSAGES or LANG names another language. (Not inherited:
    /// programs sill starts keep the user's language.)
    pub(crate) fn english_messages() {
        let wanted = ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()));
        if let Some(locale) = wanted
            && !(locale == "C"
                || locale == "POSIX"
                || locale.starts_with("C.")
                || locale.starts_with("en"))
        {
            return;
        }
        use windows_sys::Win32::Globalization::{
            MUI_LANGUAGE_NAME, SetProcessPreferredUILanguages, SetThreadUILanguage,
        };
        let languages: Vec<u16> = "en-US\0\0".encode_utf16().collect();
        let mut count = 0u32;
        // SAFETY: a double-NUL-terminated list of one language name.
        unsafe {
            SetProcessPreferredUILanguages(MUI_LANGUAGE_NAME, languages.as_ptr(), &raw mut count)
        };
        // SAFETY: plain Win32 call; 0x0409 is en-US.
        unsafe { SetThreadUILanguage(0x0409) };
    }

    /// git starts an editor when it wants a message (`git commit` without `-m`, `git merge`
    /// with a conflict resolved), and an editor with no one at a terminal waits until the
    /// harness's timeout. When sill has no terminal and nothing names an editor for git,
    /// git's editor is sill's [`NO_EDITOR_ARG`] helper: it says why and leaves the message
    /// as it is, so `git commit` stops with git's own "empty commit message" and
    /// `git commit --amend` or `git rebase --continue` keep theirs.
    fn no_editor_for_git() {
        use std::io::IsTerminal as _;
        if std::env::var_os("GIT_EDITOR").is_some() || std::io::stdin().is_terminal() {
            return;
        }
        if let Ok(exe) = std::env::current_exe() {
            let exe = exe
                .to_string_lossy()
                .replace('\\', "/")
                .replace('\'', "'\\''");
            // SAFETY: as in `apply`.
            unsafe { std::env::set_var("GIT_EDITOR", format!("'{exe}' {}", super::NO_EDITOR_ARG)) };
        }
    }

    pub(crate) fn apply() {
        if super::util::env_flag("NO_ENV_DEFAULTS") {
            return;
        }
        english_messages();
        for (name, value) in DEFAULTS {
            if std::env::var_os(name).is_none() {
                // SAFETY: called first thing in `main`, before the shell starts any threads.
                unsafe { std::env::set_var(name, value) };
            }
        }
        no_editor_for_git();
        for name in REMOVE {
            // SAFETY: as above.
            unsafe { std::env::remove_var(name) };
        }
        git_quotepath_off();
        // ripgrep's config shipped beside it (scripts/package-windows.ps1): `/` separators.
        if std::env::var_os("RIPGREP_CONFIG_PATH").is_none()
            && let Some(dir) = super::util::env_var_os("TOOLS_DIR")
        {
            let rc = std::path::Path::new(&dir).join("ripgreprc");
            if rc.is_file() {
                // SAFETY: called first thing in `main`, before the shell starts any threads.
                unsafe { std::env::set_var("RIPGREP_CONFIG_PATH", rc) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_line_is_valid_json() {
        let line = format_trace_line(
            42,
            r#"C:\work\dir "quoted""#,
            &["bash".into(), "-c".into(), "echo 'a\nb'\t".into()],
        );
        assert!(line.ends_with('\n'));
        let parsed: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
        assert_eq!(parsed["pid"], 42);
        assert_eq!(parsed["cwd"], r#"C:\work\dir "quoted""#);
        assert_eq!(parsed["argv"][2], "echo 'a\nb'\t");
    }
}
