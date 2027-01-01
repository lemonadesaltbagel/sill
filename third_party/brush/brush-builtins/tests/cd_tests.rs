//! Tests for `cd`, mainly its `$CDPATH` lookup.

#![cfg(test)]
#![allow(clippy::panic_in_result_fn)]

use std::io::Read as _;
use std::path::Path;

use anyhow::Result;
use brush_builtins::{BuiltinSet, ShellBuilderExt as _};

/// Runs `command` in a fresh shell whose working directory is `dir` and whose `$CDPATH` is
/// `cdpath`, appending `echo status=$?` so the exit status shows in the output.
/// `output` is what the command group wrote to stdout; `pwd` is `$PWD` afterwards.
async fn cd_in(dir: &Path, cdpath: &str, command: &str) -> Result<(String, bool, String)> {
    let mut shell = brush_core::Shell::builder()
        .default_builtins(BuiltinSet::BashMode)
        .build()
        .await?;
    shell.set_working_dir(dir)?;
    let mut params = shell.default_exec_params();
    let (mut reader, writer) = std::io::pipe()?;
    params.set_fd(brush_core::openfiles::OpenFiles::STDOUT_FD, writer.into());
    let script = format!("CDPATH={cdpath:?}; {command}; echo status=$?");
    let result = shell
        .run_string(&script, &brush_core::SourceInfo::default(), &params)
        .await?;
    drop(params);
    let mut output = String::new();
    reader.read_to_string(&mut output)?;
    let pwd = shell.env_str("PWD").map(|s| s.into_owned());
    Ok((output, result.is_success(), pwd.unwrap_or_default()))
}

fn layout() -> Result<tempfile::TempDir> {
    let root = tempfile::tempdir()?;
    std::fs::create_dir_all(root.path().join("cwd/sub"))?;
    std::fs::create_dir_all(root.path().join("cwd/other"))?;
    std::fs::create_dir_all(root.path().join("shared/other"))?;
    std::fs::create_dir_all(root.path().join("shared/deep/nested"))?;
    Ok(root)
}

fn path_of(root: &Path, relative: &str) -> String {
    root.join(relative)
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_owned()
}

#[tokio::test]
async fn relative_target_is_found_through_cdpath() -> Result<()> {
    let root = layout()?;
    let cwd = root.path().join("cwd");
    let shared = path_of(root.path(), "shared");

    // Not under the working directory; only `CDPATH` knows it.
    let (output, ok, pwd) = cd_in(&cwd, &shared, "cd other").await?;
    assert!(ok, "{output}");
    assert_eq!(pwd, format!("{shared}/other"));
    assert_eq!(
        output,
        format!("{}\nstatus=0\n", path_of(root.path(), "shared/other"))
    );
    Ok(())
}

#[tokio::test]
async fn first_cdpath_entry_wins_and_later_entries_are_skipped() -> Result<()> {
    let root = layout()?;
    let cwd = root.path().join("cwd");
    let shared = path_of(root.path(), "shared");
    let (output, ok, pwd) = cd_in(&cwd, &format!("{shared}:{}", cwd.display()), "cd other").await?;
    assert!(ok, "{output}");
    assert_eq!(pwd, format!("{shared}/other"));
    assert_eq!(
        output,
        format!("{}\nstatus=0\n", path_of(root.path(), "shared/other"))
    );
    Ok(())
}

#[tokio::test]
async fn empty_entry_means_the_working_directory_and_is_not_printed() -> Result<()> {
    let root = layout()?;
    let cwd = root.path().join("cwd");
    let shared = path_of(root.path(), "shared");
    let (output, ok, pwd) = cd_in(&cwd, &format!(":{shared}"), "cd sub").await?;
    assert!(ok, "{output}");
    assert_eq!(pwd, path_of(root.path(), "cwd/sub"));
    assert_eq!(output, "status=0\n");
    Ok(())
}

#[tokio::test]
async fn target_starting_with_dot_skips_cdpath() -> Result<()> {
    let root = layout()?;
    let cwd = root.path().join("cwd");
    let shared = path_of(root.path(), "shared");
    for command in ["cd ./other", "cd ../cwd/other", "cd .", "cd .."] {
        let (output, ok, _) = cd_in(&cwd, &shared, command).await?;
        assert!(ok, "{command}: {output}");
        assert_eq!(output, "status=0\n", "{command}");
    }
    // `./sub` names the working directory's `sub`, not one from `CDPATH`.
    let (output, ok, pwd) = cd_in(&cwd, &shared, "cd ./sub").await?;
    assert!(ok, "{output}");
    assert_eq!(pwd, path_of(root.path(), "cwd/sub"));
    Ok(())
}

#[tokio::test]
async fn target_not_in_cdpath_falls_back_to_the_working_directory() -> Result<()> {
    let root = layout()?;
    let cwd = root.path().join("cwd");
    let shared = path_of(root.path(), "shared");
    let (output, ok, pwd) = cd_in(&cwd, &shared, "cd sub").await?;
    assert!(ok, "{output}");
    assert_eq!(pwd, path_of(root.path(), "cwd/sub"));
    assert_eq!(output, "status=0\n");
    Ok(())
}

#[tokio::test]
async fn missing_target_reports_the_name_as_given() -> Result<()> {
    let root = layout()?;
    let cwd = root.path().join("cwd");
    let shared = path_of(root.path(), "shared");
    let (output, _, pwd) = cd_in(&cwd, &shared, "cd nope").await?;
    assert_eq!(pwd, path_of(root.path(), "cwd"));
    assert_eq!(output, "status=1\n");
    Ok(())
}

#[tokio::test]
async fn cdpath_lookup_follows_a_chain_of_relative_cds() -> Result<()> {
    let root = layout()?;
    let cwd = root.path().join("cwd");
    let shared = path_of(root.path(), "shared");
    // The issue's case: after `cd other` the shell is inside `shared`, where `sub` does
    // not exist; the next `cd` must still find `deep/nested` through `CDPATH`.
    let (output, ok, pwd) = cd_in(&cwd, &shared, "cd other && cd deep/nested").await?;
    assert!(ok, "{output}");
    assert_eq!(pwd, format!("{shared}/deep/nested"));
    assert_eq!(
        output,
        format!(
            "{}\n{}\nstatus=0\n",
            path_of(root.path(), "shared/other"),
            path_of(root.path(), "shared/deep/nested")
        )
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn physical_mode_still_works_through_cdpath() -> Result<()> {
    let root = layout()?;
    std::os::unix::fs::symlink(root.path().join("shared"), root.path().join("link"))?;
    let cwd = root.path().join("cwd");
    let link = path_of(root.path(), "link");

    // The default follows the logical name...
    let (output, ok, pwd) = cd_in(&cwd, &link, "cd other").await?;
    assert!(ok, "{output}");
    assert_eq!(pwd, format!("{link}/other"));

    // ...and `-P` resolves it, as without `CDPATH`.
    let (output, ok, pwd) = cd_in(&cwd, &link, "cd -P other").await?;
    assert!(ok, "{output}");
    assert_eq!(
        pwd,
        path_of(&root.path().join("shared/other").canonicalize()?, "")
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn empty_cdpath_string_still_reaches_the_working_directory() -> Result<()> {
    let root = layout()?;
    let cwd = root.path().join("cwd");
    let (output, ok, pwd) = cd_in(&cwd, "", "cd sub").await?;
    assert!(ok, "{output}");
    assert_eq!(pwd, path_of(root.path(), "cwd/sub"));
    assert_eq!(output, "status=0\n");
    Ok(())
}
