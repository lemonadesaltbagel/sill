use std::io::Write;
use std::path::{Component, PathBuf};

use clap::Parser;

use brush_core::{ExecutionResult, builtins, error};

/// Change the current shell working directory.
#[derive(Parser)]
pub(crate) struct CdCommand {
    /// Force following symlinks.
    #[arg(short = 'L', overrides_with = "use_physical_dir")]
    force_follow_symlinks: bool,

    /// Use physical dir structure without following symlinks.
    #[arg(short = 'P', overrides_with = "force_follow_symlinks")]
    use_physical_dir: bool,

    /// Exit with non zero exit status if current working directory resolution fails.
    #[arg(short = 'e')]
    exit_on_failed_cwd_resolution: bool,

    /// Show file with extended attributes as a dir with extended
    /// attributes.
    #[arg(short = '@')]
    file_with_xattr_as_dir: bool,

    /// By default it is the value of the HOME shell variable. If `TARGET_DIR` is "-", it is
    /// converted to $OLDPWD.
    target_dir: Option<PathBuf>,
}

brush_clap_adapter::impl_parse_args!(CdCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for CdCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        // TODO(cd): implement 'cd -@'
        if self.file_with_xattr_as_dir {
            return error::unimp("cd -@");
        }

        let mut should_print = false;
        let mut target_dir = if let Some(target_dir) = &self.target_dir {
            // `cd -', equivalent to `cd $OLDPWD'
            if target_dir.as_os_str() == "-" {
                should_print = true;
                if let Some(oldpwd) = context.shell.env_str("OLDPWD") {
                    PathBuf::from(oldpwd.to_string())
                } else {
                    writeln!(context.stderr(), "{}: OLDPWD not set", context.command_name)?;
                    return Ok(ExecutionResult::general_error());
                }
            } else {
                // TODO(cd): remove clone, and use temporary lifetime extension after rust 1.75
                target_dir.clone()
            }
        // `cd' without arguments is equivalent to `cd $HOME'
        } else {
            if let Some(home_var) = context.shell.env_str("HOME") {
                PathBuf::from(home_var.to_string())
            } else {
                writeln!(context.stderr(), "{}: HOME not set", context.command_name)?;
                return Ok(ExecutionResult::general_error());
            }
        };

        // Bash compatibility
        // https://www.gnu.org/software/bash/manual/bash.html#index-cd
        // A relative target whose first component is neither `.' nor `..' is looked up in
        // the colon-separated `$CDPATH` before the current directory; an empty entry
        // stands for the current directory.
        if !target_dir.has_root()
            && !matches!(
                target_dir.components().next(),
                Some(Component::CurDir | Component::ParentDir)
            )
            && let Some(cdpath) = context.shell.env_str("CDPATH")
        {
            for entry in split_cdpath(&cdpath) {
                // A relative entry is made absolute, like the current directory would be
                // (and, on Windows, `/c/x' reaches the drive it names).
                let candidate = if entry.is_empty() {
                    context.shell.absolute_path(&target_dir)
                } else {
                    context.shell.absolute_path(entry).join(&target_dir)
                };
                if !candidate.is_dir() {
                    continue;
                }
                target_dir = candidate;
                // Only a non-empty entry is reported; an empty one is the current directory.
                should_print |= !entry.is_empty();
                break;
            }
        }

        if self.use_physical_dir
            || context
                .shell
                .options()
                .do_not_resolve_symlinks_when_changing_dir
        {
            // -e is only relevant in physical mode.
            if self.exit_on_failed_cwd_resolution {
                return error::unimp("cd -e");
            }

            match context.shell.absolute_path(&target_dir).canonicalize() {
                Ok(dir) => target_dir = dir,
                Err(e) => {
                    let why = error::io_message(&e);
                    writeln!(
                        context.stderr(),
                        "{}: {}: {why}",
                        context.command_name,
                        target_dir.display()
                    )?;
                    return Ok(ExecutionResult::general_error());
                }
            }
        }

        // sill: bash's message, with the directory as given: `cd: /nope: No such file or
        // directory`.
        if let Err(e) = context.shell.set_working_dir(&target_dir) {
            let why = match e.kind() {
                error::ErrorKind::IoError(io) => error::io_message(io),
                error::ErrorKind::NotADirectory(_) => "Not a directory".to_owned(),
                _ => e.to_string(),
            };
            writeln!(
                context.stderr(),
                "{}: {}: {why}",
                context.command_name,
                target_dir.display()
            )?;
            return Ok(ExecutionResult::general_error());
        }

        // Bash compatibility
        // https://www.gnu.org/software/bash/manual/bash.html#index-cd
        // If a non-empty directory name from CDPATH is used, or if '-' is the first argument, and
        // the directory change is successful, the absolute pathname of the new working
        // directory is written to the standard output.
        if should_print {
            writeln!(context.stdout(), "{}", target_dir.display())?;
        }

        Ok(ExecutionResult::success())
    }
}

/// Splits `$CDPATH` into its entries. Empty entries are kept: they stand for the current
/// directory. A `PATH`-like list is split the way the shell splits `PATH` (`:` on Unix; on
/// Windows also `;`, except for a drive's colon, as in `C:\x`).
fn split_cdpath(cdpath: &str) -> Vec<&str> {
    #[cfg(not(windows))]
    {
        cdpath.split(':').collect()
    }
    #[cfg(windows)]
    {
        let mut entries = vec![];
        for chunk in cdpath.split(';') {
            let bytes = chunk.as_bytes();
            let mut start = 0;
            for (i, b) in bytes.iter().enumerate() {
                if *b != b':' {
                    continue;
                }
                let is_drive_colon = i == start + 1
                    && bytes[start].is_ascii_alphabetic()
                    && matches!(bytes.get(i + 1), None | Some(b'\\' | b'/'));
                if !is_drive_colon {
                    entries.push(&chunk[start..i]);
                    start = i + 1;
                }
            }
            entries.push(&chunk[start..]);
        }
        entries
    }
}
