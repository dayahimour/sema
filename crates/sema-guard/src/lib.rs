//! Resource guard, heavy-job semaphore, and localhost port tracker (Phase 2).

use sema_core::{ResourceConfig, ResourceSnapshot};

/// Placeholder resource telemetry snapshot builder until `sysinfo` integration lands in Phase 2.
#[must_use]
pub fn default_snapshot(config: &ResourceConfig, heavy_slots_used: u32) -> ResourceSnapshot {
    ResourceSnapshot {
        cpu_percent: 0.0,
        ram_used_mb: 0,
        ram_free_mb: 0,
        heavy_slots_used,
        heavy_slots_max: config.max_heavy_slots,
        can_run_heavy_job: heavy_slots_used < config.max_heavy_slots,
    }
}
