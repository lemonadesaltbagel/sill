# AGENTS.md

Repository invariants for coding agents working in `shill` (fork of `sill` / `brush`).

## Architecture & Naming

- The Rust package in `crates/sill` is named `shill` (binaries: `shill.exe`, `bash.exe`). Sub-crates remain `sill-errno` and `sill-winargs`.
- `third_party/brush`, `third_party/findutils`, `third_party/uucore`, and `third_party/uu_ls` are vendored forks. Mark any shill/sill-specific change there with a `// sill:` or `// shill:` comment so upstream diffs stay auditable.
- Whenever packaging layout or naming changes in `scripts/package-windows.ps1`, update `scripts/install-windows.ps1` and `.github/workflows/build.yml` in the same commit.

## Environment Variables (`SHILL_*` / `SILL_*`)

- Never open-code `std::env::var_os("SHILL_X").or_else(|| std::env::var_os("SILL_X"))`. Always use `crate::util::env_var_os`, `env_var`, or `env_flag` so an empty `SHILL_*` falls back cleanly to legacy `SILL_*` and boolean flags share one truthiness rule.
- If a setting is also read inside `third_party/brush` (such as `SHILL_NO_ENV_DEFAULTS` in `brush-core/src/sys/script_shell.rs`), update both sides and add a unit test.

## MCP Server & Hooks Invariants

- **No lost wakeups with `tokio::sync::Notify`**: Whenever waiting on `self.job_notify` (`notify_waiters()`), always create, `tokio::pin!`, and call `.as_mut().enable()` *before* acquiring `self.jobs` and checking job state.
- **MCP tool argument structs**:
  - Use `FlexibleJobId` (never `u32` directly in schemas — clients such as Gemini reject `uint32`).
  - Use typed enums (e.g. `WaitMode`) rather than `Option<String>` for fixed options.
  - Attach `#[serde(flatten)] #[schemars(skip)] pub other: HashMap<String, serde_json::Value>` and call `reject_unknown_arguments` on every MCP tool so agent typos fail loudly instead of falling back to defaults.
- **Atomic file writes**: Never use a shared temp filename (`foo.json.tmp`) across processes. Always include PID + sequence counter in the temp name.
- **Paths & serialization**: Use `crate::util::{display_path, normalize_path, strip_verbatim_prefix, long_temp_dir}` instead of writing new path normalizers, and use `serde_json` instead of hand-rolling JSON escaping.

## Required Checks Before Opening a PR

```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p shill -p sill-winargs -p sill-errno
```

When touching `third_party/brush`, also run:

```bash
cargo test --manifest-path third_party/brush/Cargo.toml -p brush-core -p brush-builtins --lib -- "sys::" "ulimit_windows" "apply_patch" "text::" "procs::"
```
