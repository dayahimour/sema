//! Resource guard: live OS telemetry (`sysinfo`), fair FIFO heavy-job semaphore
//! with CPU/RAM backpressure, and process-group managed command execution.

pub mod monitor;
pub mod queue;
pub mod runner;

pub use monitor::{ResourceMonitor, TelemetrySample};
pub use queue::{AcquireOutcome, DenialReason, HeavyJobQueue};
pub use runner::run_in_process_group;
