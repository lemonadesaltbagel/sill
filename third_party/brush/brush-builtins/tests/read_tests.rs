//! Tests for `read` outcomes that must leave the target variables alone:
//! `read -t 0` only polls for input, and an interrupted read consumes nothing,
//! so bash assigns nothing in either case (sill issue #17). EOF and timeout
//! still assign, empty when nothing came in.

#![cfg(test)]
#![allow(clippy::panic_in_result_fn)]

use std::io::{Read as _, Write as _};

use anyhow::Result;
use brush_builtins::{BuiltinSet, ShellBuilderExt as _};
use brush_core::{SourceInfo, openfiles::OpenFiles};

async fn new_shell() -> Result<brush_core::Shell> {
    Ok(brush_core::Shell::builder()
        .default_builtins(BuiltinSet::BashMode)
        .build()
        .await?)
}

/// Runs `script` with `stdin` as its standard input, returning what it wrote to stdout.
async fn run_with_stdin(script: &str, stdin: std::io::PipeReader) -> Result<String> {
    let mut shell = new_shell().await?;
    let (mut reader, writer) = std::io::pipe()?;

    let mut params = shell.default_exec_params();
    params.set_fd(OpenFiles::STDIN_FD, stdin.into());
    params.set_fd(OpenFiles::STDOUT_FD, writer.into());

    let result = shell
        .run_string(script, &SourceInfo::default(), &params)
        .await?;
    assert!(result.is_success());

    // Dropping the params closes the write end, so this reads to the end of the output.
    drop(params);
    let mut output = String::new();
    reader.read_to_string(&mut output)?;
    Ok(output)
}

// `-t` needs `poll_for_input`, which only the unix backend implements; elsewhere it
// reports `Unsupported`, so `-t 0` always takes the not-ready path there.

#[cfg(unix)]
#[tokio::test]
async fn read_t0_without_input_keeps_named_variables() -> Result<()> {
    // The write end stays open with nothing in the pipe: input is not ready.
    let (rx, tx) = std::io::pipe()?;
    let out = run_with_stdin(
        "x=keep; y=also; read -t 0 x y; echo \"rc=$? x=[$x] y=[$y]\"",
        rx,
    )
    .await?;
    assert_eq!(out, "rc=1 x=[keep] y=[also]\n");
    drop(tx);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn read_t0_without_input_keeps_reply() -> Result<()> {
    let (rx, tx) = std::io::pipe()?;
    let out = run_with_stdin("REPLY=keep; read -t 0; echo \"rc=$? REPLY=[$REPLY]\"", rx).await?;
    assert_eq!(out, "rc=1 REPLY=[keep]\n");
    drop(tx);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn read_t0_without_input_keeps_array() -> Result<()> {
    let (rx, tx) = std::io::pipe()?;
    let out = run_with_stdin(
        "arr=(a b); read -t 0 -a arr; echo \"rc=$? arr=[${arr[*]}]\"",
        rx,
    )
    .await?;
    assert_eq!(out, "rc=1 arr=[a b]\n");
    drop(tx);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn read_t0_with_input_keeps_variables_and_leaves_input() -> Result<()> {
    let (rx, mut tx) = std::io::pipe()?;
    tx.write_all(b"line\n")?;
    let out = run_with_stdin(
        "x=keep; read -t 0 x; echo \"rc=$? x=[$x]\"; read -r; echo \"REPLY=[$REPLY]\"",
        rx,
    )
    .await?;
    // Input is ready (rc=0), the variable is untouched, and the line is still
    // there for the next read.
    assert_eq!(out, "rc=0 x=[keep]\nREPLY=[line]\n");
    drop(tx);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn read_t0_at_eof_keeps_variables() -> Result<()> {
    let (rx, tx) = std::io::pipe()?;
    drop(tx); // EOF polls as ready, as /dev/null does in bash.
    let out = run_with_stdin("x=keep; read -t 0 x; echo \"rc=$? x=[$x]\"", rx).await?;
    assert_eq!(out, "rc=0 x=[keep]\n");
    Ok(())
}

#[tokio::test]
async fn interrupted_read_keeps_variables() -> Result<()> {
    // A Ctrl+C byte interrupts the read; bash assigns nothing on interruption.
    let (rx, mut tx) = std::io::pipe()?;
    tx.write_all(b"\x03")?;
    drop(tx);
    let out = run_with_stdin("x=keep; read x; echo \"rc=$? x=[$x]\"", rx).await?;
    assert_eq!(out, "rc=1 x=[keep]\n");
    Ok(())
}

#[tokio::test]
async fn read_still_assigns_empty_on_eof() -> Result<()> {
    let (rx, tx) = std::io::pipe()?;
    drop(tx);
    let out = run_with_stdin("x=keep; read x; echo \"rc=$? x=[$x]\"", rx).await?;
    assert_eq!(out, "rc=1 x=[]\n");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn read_still_assigns_empty_on_timeout() -> Result<()> {
    // The write end stays open with nothing in the pipe, so the timeout elapses.
    let (rx, tx) = std::io::pipe()?;
    let out = run_with_stdin("x=keep; read -t 0.1 x; echo \"rc=$? x=[$x]\"", rx).await?;
    assert_eq!(out, "rc=142 x=[]\n");
    drop(tx);
    Ok(())
}
