//! Process-group managed command execution for `sema run -- <cmd>` (zero `unsafe`).

use std::path::Path;
use std::process::Stdio;

use sema_core::{Result, SemaError};
use tokio::process::Command;

/// Executes `command` inside its own OS process group (`PGID = child PID` on Unix) so that
/// interrupting `sema run` cleanly terminates the entire subprocess tree (e.g., `cargo` + `rustc`).
///
/// Returns `(exit_code, was_cancelled)`.
pub async fn run_in_process_group(command: &[String], workdir: &Path) -> Result<(i32, bool)> {
    let Some((program, args)) = command.split_first() else {
        return Err(SemaError::Protocol(
            "sema run requires a command after '--'".to_string(),
        ));
    };

    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(workdir)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    #[cfg(unix)]
    {
        // Safe std method: puts child in its own process group (pgid == child.id()).
        cmd.process_group(0);
    }

    let mut child = cmd.spawn()?;
    let child_pid = child.id();

    let result = tokio::select! {
        status = child.wait() => {
            let exit_status = status?;
            (exit_status.code().unwrap_or(1), false)
        }
        _ = wait_for_interrupt() => {
            terminate_process_group(child_pid).await;
            let _ = child.kill().await;
            let _ = child.wait().await;
            (130, true)
        }
    };

    Ok(result)
}

async fn wait_for_interrupt() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        match &mut sigterm {
            Some(term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            None => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn terminate_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pgid) = pid {
        // Send SIGTERM to the entire process group (-pgid) safely without `unsafe` FFI.
        let target = format!("-{pgid}");
        let _ = Command::new("kill")
            .args(["-TERM", "--", &target])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}
