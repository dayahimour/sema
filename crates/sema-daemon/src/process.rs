//! Safe OS process liveness inspection (zero `unsafe` code).

/// Returns `true` if the OS process with `pid` is currently alive and not a zombie.
///
/// On Linux this inspects `/proc/<pid>/stat` directly in microseconds without spawning
/// subprocesses or using `unsafe` FFI, and treats zombie (`Z`) or dead (`X`) processes as dead.
#[must_use]
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }

    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/{pid}/stat");
        let Ok(content) = std::fs::read_to_string(&stat_path) else {
            return false;
        };
        // Format: "<pid> (<comm>) <state> ..."
        // Find the LAST ')' because <comm> may contain spaces or parentheses.
        let Some(after_comm) = content.rfind(')').and_then(|idx| content.get(idx + 1..)) else {
            return true;
        };
        let state = after_comm.trim_start().chars().next();
        !matches!(state, Some('Z' | 'X' | 'x'))
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_is_alive_and_pid_zero_is_dead() {
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(0));
        assert!(!is_pid_alive(u32::MAX));
    }
}
