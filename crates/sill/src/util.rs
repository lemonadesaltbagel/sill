//! Shared helpers used across `lib`, `mcp`, and `hooks`.

use std::borrow::Cow;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Reads `SHILL_<suffix>` if set and non-empty, otherwise falls back to `SILL_<suffix>`.
pub(crate) fn env_var_os(suffix: &str) -> Option<OsString> {
    env_var_os_with(suffix, |name| std::env::var_os(name))
}

/// Like [`env_var_os`], returning UTF-8 text.
pub(crate) fn env_var(suffix: &str) -> Option<String> {
    env_var_os(suffix).and_then(|v| v.into_string().ok())
}

/// Boolean environment flag for `SHILL_<suffix>` / `SILL_<suffix>`: any non-empty value
/// other than `"0"` is true.
pub(crate) fn env_flag(suffix: &str) -> bool {
    env_flag_with(suffix, |name| std::env::var_os(name))
}

fn env_var_os_with(suffix: &str, get: impl Fn(&str) -> Option<OsString>) -> Option<OsString> {
    let primary = format!("SHILL_{suffix}");
    if let Some(v) = get(&primary).filter(|v| !v.is_empty()) {
        return Some(v);
    }
    let legacy = format!("SILL_{suffix}");
    get(&legacy).filter(|v| !v.is_empty())
}

fn env_flag_with(suffix: &str, get: impl Fn(&str) -> Option<OsString>) -> bool {
    env_var_os_with(suffix, get).is_some_and(|v| v != "0")
}

/// Acquires a mutex, recovering the inner value if a previous holder panicked.
pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Formats a path with forward slashes for display and shell commands.
pub(crate) fn display_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Strips Windows verbatim prefixes (`\\?\`, `\\?\UNC\`, `//?/`, `//?/UNC/`) while
/// preserving UNC server/share roots (`\\server\share` or `//server/share`).
pub(crate) fn strip_verbatim_prefix(path: &str) -> Cow<'_, str> {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        Cow::Owned(format!(r"\\{unc}"))
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        Cow::Borrowed(rest)
    } else if let Some(unc) = path.strip_prefix("//?/UNC/") {
        Cow::Owned(format!("//{unc}"))
    } else if let Some(rest) = path.strip_prefix("//?/") {
        Cow::Borrowed(rest)
    } else {
        Cow::Borrowed(path)
    }
}

/// Normalizes a path for prefix/equality comparisons: canonicalizes when possible,
/// converts separators to `/`, strips verbatim prefixes (preserving UNC shares and `/`),
/// trims trailing slashes, and lowercases on Windows.
pub(crate) fn normalize_path(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_path_str(&display_path(&resolved))
}

fn normalize_path_str(raw: &str) -> String {
    let slashed = raw.replace('\\', "/");
    let stripped = strip_verbatim_prefix(&slashed);
    let trimmed = stripped.trim_end_matches('/');
    let out = if trimmed.is_empty() && slashed.starts_with('/') {
        "/"
    } else {
        trimmed
    };
    if cfg!(windows) {
        out.to_lowercase()
    } else {
        out.to_owned()
    }
}

/// System temp directory resolved without Windows 8.3 short-name segments.
pub(crate) fn long_temp_dir() -> PathBuf {
    PathBuf::from(brush_core::sys::fs::long_path(
        &std::env::temp_dir().to_string_lossy(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn shill_env_wins_and_empty_falls_back_to_sill() {
        let get = lookup(&[("SHILL_FOO", "new"), ("SILL_FOO", "old")]);
        assert_eq!(env_var_os_with("FOO", &get), Some(OsString::from("new")));

        let get = lookup(&[("SHILL_FOO", ""), ("SILL_FOO", "old")]);
        assert_eq!(env_var_os_with("FOO", &get), Some(OsString::from("old")));

        let get = lookup(&[("SHILL_FOO", ""), ("SILL_FOO", "")]);
        assert_eq!(env_var_os_with("FOO", &get), None);
    }

    #[test]
    fn env_flag_handles_truthiness_and_fallback() {
        assert!(env_flag_with(
            "NO_TOOLS",
            lookup(&[("SHILL_NO_TOOLS", "1")])
        ));
        assert!(!env_flag_with(
            "NO_TOOLS",
            lookup(&[("SHILL_NO_TOOLS", "0"), ("SILL_NO_TOOLS", "1")])
        ));
        assert!(env_flag_with(
            "NO_TOOLS",
            lookup(&[("SHILL_NO_TOOLS", ""), ("SILL_NO_TOOLS", "1")])
        ));
        assert!(!env_flag_with("NO_TOOLS", lookup(&[])));
    }

    #[test]
    fn verbatim_and_root_paths_normalize_consistently() {
        assert_eq!(strip_verbatim_prefix(r"\\?\C:\foo"), r"C:\foo");
        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\srv\share\a"),
            r"\\srv\share\a"
        );
        assert_eq!(strip_verbatim_prefix("//?/C:/foo"), "C:/foo");
        assert_eq!(
            strip_verbatim_prefix("//?/UNC/srv/share/a"),
            "//srv/share/a"
        );

        assert_eq!(normalize_path_str("/"), "/");
        assert_eq!(normalize_path_str("///"), "/");
        assert_eq!(normalize_path_str(""), "");
        if cfg!(windows) {
            assert_eq!(
                normalize_path_str(r"\\?\UNC\Srv\Share\Dir\"),
                "//srv/share/dir"
            );
            assert_eq!(normalize_path_str(r"C:\Work\Repo\"), "c:/work/repo");
        } else {
            assert_eq!(
                normalize_path_str("//?/UNC/Srv/Share/Dir/"),
                "//Srv/Share/Dir"
            );
        }
    }
}
