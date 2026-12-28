//! Lightweight OS CPU, memory, swap, load average, and untracked heavy process monitor.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use sema_core::{ResourceConfig, ResourceSnapshot, UntrackedHeavyProcess};
use sysinfo::{
    CpuRefreshKind, MemoryRefreshKind, ProcessRefreshKind, RefreshKind, System, UpdateKind,
};

/// Raw system telemetry captured on a single sampling tick.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TelemetrySample {
    pub cpu_percent: f32,
    pub ram_used_mb: u64,
    pub ram_free_mb: u64,
    pub swap_used_mb: u64,
    pub swap_total_mb: u64,
    pub load_avg_1m: f64,
    pub untracked_heavy_processes: Vec<UntrackedHeavyProcess>,
}

impl TelemetrySample {
    /// Converts this sample plus active heavy slot occupancy into a [`ResourceSnapshot`].
    #[must_use]
    pub fn to_snapshot(&self, config: &ResourceConfig, heavy_slots_used: u32) -> ResourceSnapshot {
        let slot_available = heavy_slots_used < config.max_heavy_slots;
        let cpu_ok = self.cpu_percent <= config.max_cpu_percent;
        let ram_ok = self.ram_free_mb == 0 || self.ram_free_mb >= config.min_free_ram_mb;

        ResourceSnapshot {
            cpu_percent: (self.cpu_percent * 10.0).round() / 10.0,
            ram_used_mb: self.ram_used_mb,
            ram_free_mb: self.ram_free_mb,
            swap_used_mb: self.swap_used_mb,
            swap_total_mb: self.swap_total_mb,
            load_avg_1m: (self.load_avg_1m * 100.0).round() / 100.0,
            heavy_slots_used,
            heavy_slots_max: config.max_heavy_slots,
            can_run_heavy_job: slot_available && cpu_ok && ram_ok,
            untracked_heavy_processes: self.untracked_heavy_processes.clone(),
        }
    }
}

/// Persistent `sysinfo` wrapper keeping overhead minimal while sampling system load.
pub struct ResourceMonitor {
    system: System,
    tick_count: u64,
    last_untracked: Vec<UntrackedHeavyProcess>,
}

impl fmt::Debug for ResourceMonitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResourceMonitor").finish_non_exhaustive()
    }
}

impl Default for ResourceMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceMonitor {
    /// Initializes a lightweight `sysinfo` monitor (CPU + RAM only on startup).
    #[must_use]
    pub fn new() -> Self {
        let refresh = RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::nothing().with_cpu_usage())
            .with_memory(MemoryRefreshKind::everything());
        Self {
            system: System::new_with_specifics(refresh),
            tick_count: 0,
            last_untracked: Vec::new(),
        }
    }

    /// Samples current CPU %, RAM/swap MiB, 1-minute load average, and (periodically or under
    /// load) untracked heavy processes running inside any watched workspace directory.
    ///
    /// Keeping `/proc` process table scans gated keeps idle daemon CPU near 0% and RSS < 12 MiB.
    pub fn sample(
        &mut self,
        config: &ResourceConfig,
        watched_workspaces: &[String],
        tracked_pids: &HashSet<u32>,
    ) -> TelemetrySample {
        self.tick_count = self.tick_count.saturating_add(1);
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();

        let cpu_percent = self.system.global_cpu_usage();
        let total_mem = self.system.total_memory();
        let avail_mem = self.system.available_memory();
        let used_mem = total_mem.saturating_sub(avail_mem);
        let load = System::load_average();

        // Only scan the full OS process table when CPU load is elevated (>25%) or every 8th tick (~16s).
        if watched_workspaces.is_empty() {
            self.last_untracked.clear();
        } else if cpu_percent >= 25.0 || self.tick_count.is_multiple_of(8) {
            self.last_untracked =
                self.scan_untracked_heavy_processes(config, watched_workspaces, tracked_pids);
        }

        TelemetrySample {
            cpu_percent,
            ram_used_mb: bytes_to_mib(used_mem),
            ram_free_mb: bytes_to_mib(avail_mem),
            swap_used_mb: bytes_to_mib(self.system.used_swap()),
            swap_total_mb: bytes_to_mib(self.system.total_swap()),
            load_avg_1m: load.one,
            untracked_heavy_processes: self.last_untracked.clone(),
        }
    }

    fn scan_untracked_heavy_processes(
        &mut self,
        config: &ResourceConfig,
        watched_workspaces: &[String],
        tracked_pids: &HashSet<u32>,
    ) -> Vec<UntrackedHeavyProcess> {
        let proc_refresh = ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::OnlyIfNotSet)
            .with_cwd(UpdateKind::OnlyIfNotSet)
            .with_cpu()
            .with_memory();
        self.system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            true,
            proc_refresh,
        );

        let self_pid = std::process::id();
        let patterns_lower: Vec<String> = config
            .heavy_command_patterns
            .iter()
            .map(|p| p.to_lowercase())
            .collect();

        let mut found = Vec::new();
        for (pid, process) in self.system.processes() {
            let pid_u32 = pid.as_u32();
            if pid_u32 == self_pid || tracked_pids.contains(&pid_u32) {
                continue;
            }

            let Some(cwd) = process.cwd() else {
                continue;
            };
            let Some(matched_workspace) = watched_workspaces
                .iter()
                .find(|ws| cwd.starts_with(Path::new(ws.as_str())))
            else {
                continue;
            };

            let cmd_joined = process
                .cmd()
                .iter()
                .map(|part| part.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ");
            if cmd_joined.is_empty() {
                continue;
            }
            let cmd_lower = cmd_joined.to_lowercase();

            if patterns_lower.iter().any(|pat| cmd_lower.contains(pat)) {
                found.push(UntrackedHeavyProcess {
                    pid: pid_u32,
                    name: process.name().to_string_lossy().to_string(),
                    command: truncate_cmd(&cmd_joined, 160),
                    workspace_root: matched_workspace.clone(),
                    cpu_percent: (process.cpu_usage() * 10.0).round() / 10.0,
                    memory_mb: bytes_to_mib(process.memory()),
                });
            }
        }
        found
    }
}

fn bytes_to_mib(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

fn truncate_cmd(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}

/// Returns `true` if `command` matches any configured heavy command pattern.
#[must_use]
pub fn is_heavy_command(command: &str, config: &ResourceConfig) -> bool {
    let lower = command.to_lowercase();
    config
        .heavy_command_patterns
        .iter()
        .any(|pat| lower.contains(&pat.to_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_heavy_command_patterns_case_insensitively() {
        let cfg = ResourceConfig::default();
        assert!(is_heavy_command("cargo test --workspace", &cfg));
        assert!(is_heavy_command("NPM RUN BUILD", &cfg));
        assert!(is_heavy_command("docker build -t app .", &cfg));
        assert!(!is_heavy_command("git status", &cfg));
        assert!(!is_heavy_command("ls -la", &cfg));
    }

    #[test]
    fn snapshot_respects_slot_cpu_and_ram_bounds() {
        let cfg = ResourceConfig {
            max_heavy_slots: 1,
            max_cpu_percent: 80.0,
            min_free_ram_mb: 1536,
            ..ResourceConfig::default()
        };

        let healthy = TelemetrySample {
            cpu_percent: 35.0,
            ram_used_mb: 8000,
            ram_free_mb: 4000,
            ..TelemetrySample::default()
        };
        assert!(healthy.to_snapshot(&cfg, 0).can_run_heavy_job);
        assert!(!healthy.to_snapshot(&cfg, 1).can_run_heavy_job);

        let hot_cpu = TelemetrySample {
            cpu_percent: 92.0,
            ram_free_mb: 4000,
            ..TelemetrySample::default()
        };
        assert!(!hot_cpu.to_snapshot(&cfg, 0).can_run_heavy_job);

        let low_ram = TelemetrySample {
            cpu_percent: 20.0,
            ram_free_mb: 512,
            ..TelemetrySample::default()
        };
        assert!(!low_ram.to_snapshot(&cfg, 0).can_run_heavy_job);
    }
}
