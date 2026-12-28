//! Fair FIFO heavy-job semaphore queue with CPU/RAM backpressure enforcement.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sema_core::{ResourceConfig, ResourceSnapshot};
use tokio::sync::oneshot;

use crate::monitor::TelemetrySample;

/// Machine-readable reason why a heavy job slot was deferred/denied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenialReason {
    HeavySlotBusy,
    CpuThresholdExceeded,
    LowMemory,
}

impl DenialReason {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HeavySlotBusy => "heavy_slot_busy",
            Self::CpuThresholdExceeded => "cpu_threshold_exceeded",
            Self::LowMemory => "low_memory",
        }
    }

    #[must_use]
    pub fn advice(self) -> &'static str {
        match self {
            Self::HeavySlotBusy => {
                "Another heavy build/test is currently running. Wait for it to finish or work on non-heavy tasks first."
            }
            Self::CpuThresholdExceeded => {
                "System CPU usage exceeds the configured ceiling. Defer this heavy command until load drops."
            }
            Self::LowMemory => {
                "Available RAM is below the safety floor. Defer this heavy command to prevent OOM freezes."
            }
        }
    }
}

/// Outcome of attempting to acquire a heavy-job execution slot.
#[derive(Debug, Clone)]
pub enum AcquireOutcome {
    Granted {
        slot_token: String,
        resources: ResourceSnapshot,
    },
    Denied {
        reason: DenialReason,
        resources: ResourceSnapshot,
    },
}

struct Waiter {
    id: u64,
    slot_token: String,
    tx: oneshot::Sender<ResourceSnapshot>,
}

struct QueueState {
    active_slots: HashSet<String>,
    waiters: VecDeque<Waiter>,
    next_waiter_id: u64,
    telemetry: TelemetrySample,
}

/// Thread-safe, fair FIFO semaphore coordinating heavy commands across all agents.
#[derive(Clone)]
pub struct HeavyJobQueue {
    config: ResourceConfig,
    state: Arc<Mutex<QueueState>>,
}

impl std::fmt::Debug for HeavyJobQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeavyJobQueue")
            .field("max_heavy_slots", &self.config.max_heavy_slots)
            .field("max_cpu_percent", &self.config.max_cpu_percent)
            .field("min_free_ram_mb", &self.config.min_free_ram_mb)
            .finish()
    }
}

impl HeavyJobQueue {
    /// Creates a new heavy-job semaphore queue governed by `config`.
    #[must_use]
    pub fn new(config: ResourceConfig) -> Self {
        Self {
            config,
            state: Arc::new(Mutex::new(QueueState {
                active_slots: HashSet::new(),
                waiters: VecDeque::new(),
                next_waiter_id: 1,
                telemetry: TelemetrySample::default(),
            })),
        }
    }

    /// Returns the governing resource configuration.
    #[must_use]
    pub fn config(&self) -> &ResourceConfig {
        &self.config
    }

    /// Updates the cached OS telemetry sample and wakes queued waiters if system pressure eased.
    pub fn update_telemetry(&self, sample: TelemetrySample) {
        if let Ok(mut guard) = self.state.lock() {
            guard.telemetry = sample;
            self.promote_waiters_locked(&mut guard);
        }
    }

    /// Returns a live [`ResourceSnapshot`] combining latest telemetry with active slot occupancy.
    #[must_use]
    pub fn snapshot(&self) -> ResourceSnapshot {
        let Ok(guard) = self.state.lock() else {
            return ResourceSnapshot::default();
        };
        let used = u32::try_from(guard.active_slots.len()).unwrap_or(u32::MAX);
        guard.telemetry.to_snapshot(&self.config, used)
    }

    /// Returns the number of currently active heavy slots.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.state.lock().map_or(0, |g| g.active_slots.len())
    }

    /// Attempts to acquire a heavy-job slot identified by `slot_token`.
    ///
    /// - If a slot is free, CPU/RAM are within thresholds, and no earlier waiters are queued,
    ///   grants immediately.
    /// - If `wait` is `false`, returns [`AcquireOutcome::Denied`] immediately with exact reason.
    /// - If `wait` is `true`, joins the strict FIFO queue up to `wait_timeout`.
    pub async fn acquire(
        &self,
        slot_token: String,
        wait: bool,
        wait_timeout: Duration,
    ) -> AcquireOutcome {
        let rx_or_outcome = {
            let Ok(mut guard) = self.state.lock() else {
                return AcquireOutcome::Denied {
                    reason: DenialReason::HeavySlotBusy,
                    resources: ResourceSnapshot::default(),
                };
            };

            // Fair FIFO: only grant immediately if there are no earlier waiters waiting.
            if guard.waiters.is_empty() {
                match self.check_admission_locked(&guard) {
                    Ok(()) => {
                        guard.active_slots.insert(slot_token.clone());
                        let used = u32::try_from(guard.active_slots.len()).unwrap_or(u32::MAX);
                        let resources = guard.telemetry.to_snapshot(&self.config, used);
                        return AcquireOutcome::Granted {
                            slot_token,
                            resources,
                        };
                    }
                    Err(reason) if !wait => {
                        let used = u32::try_from(guard.active_slots.len()).unwrap_or(u32::MAX);
                        let resources = guard.telemetry.to_snapshot(&self.config, used);
                        return AcquireOutcome::Denied { reason, resources };
                    }
                    Err(_) => {}
                }
            } else if !wait {
                let used = u32::try_from(guard.active_slots.len()).unwrap_or(u32::MAX);
                let resources = guard.telemetry.to_snapshot(&self.config, used);
                return AcquireOutcome::Denied {
                    reason: DenialReason::HeavySlotBusy,
                    resources,
                };
            }

            let waiter_id = guard.next_waiter_id;
            guard.next_waiter_id = guard.next_waiter_id.saturating_add(1);
            let (tx, rx) = oneshot::channel();
            guard.waiters.push_back(Waiter {
                id: waiter_id,
                slot_token: slot_token.clone(),
                tx,
            });
            (waiter_id, rx)
        };

        let (waiter_id, rx) = rx_or_outcome;

        match tokio::time::timeout(wait_timeout, rx).await {
            Ok(Ok(resources)) => AcquireOutcome::Granted {
                slot_token,
                resources,
            },
            Ok(Err(_)) | Err(_) => {
                // Timed out or channel closed: remove our waiter cleanly and check if we were
                // granted right on the timeout boundary.
                let Ok(mut guard) = self.state.lock() else {
                    return AcquireOutcome::Denied {
                        reason: DenialReason::HeavySlotBusy,
                        resources: ResourceSnapshot::default(),
                    };
                };

                if guard.active_slots.contains(&slot_token) {
                    // Granted just as the timer elapsed; release so the slot never leaks!
                    guard.active_slots.remove(&slot_token);
                    self.promote_waiters_locked(&mut guard);
                } else {
                    guard.waiters.retain(|w| w.id != waiter_id);
                    self.promote_waiters_locked(&mut guard);
                }

                let reason = self
                    .check_admission_locked(&guard)
                    .err()
                    .unwrap_or(DenialReason::HeavySlotBusy);
                let used = u32::try_from(guard.active_slots.len()).unwrap_or(u32::MAX);
                let resources = guard.telemetry.to_snapshot(&self.config, used);
                AcquireOutcome::Denied { reason, resources }
            }
        }
    }

    /// Releases a previously granted heavy-job slot and promotes the next FIFO waiter if admissible.
    pub fn release(&self, slot_token: &str) -> bool {
        let Ok(mut guard) = self.state.lock() else {
            return false;
        };
        let removed = guard.active_slots.remove(slot_token);
        if removed {
            self.promote_waiters_locked(&mut guard);
        }
        removed
    }

    /// Releases multiple slots (e.g. when the daemon reaper cleans up dead processes).
    pub fn release_many(&self, slot_tokens: &[String]) {
        if slot_tokens.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.state.lock() {
            let mut changed = false;
            for token in slot_tokens {
                if guard.active_slots.remove(token) {
                    changed = true;
                }
            }
            if changed {
                self.promote_waiters_locked(&mut guard);
            }
        }
    }

    /// Renames a provisional slot token (e.g. from pre-grant ID to persisted SQLite `job_id`).
    pub fn rebind_token(&self, old_token: &str, new_token: String) {
        if let Ok(mut guard) = self.state.lock()
            && guard.active_slots.remove(old_token)
        {
            guard.active_slots.insert(new_token);
        }
    }

    fn check_admission_locked(&self, guard: &QueueState) -> Result<(), DenialReason> {
        let used = u32::try_from(guard.active_slots.len()).unwrap_or(u32::MAX);
        if used >= self.config.max_heavy_slots {
            return Err(DenialReason::HeavySlotBusy);
        }
        if guard.telemetry.cpu_percent > self.config.max_cpu_percent {
            return Err(DenialReason::CpuThresholdExceeded);
        }
        if guard.telemetry.ram_free_mb > 0
            && guard.telemetry.ram_free_mb < self.config.min_free_ram_mb
        {
            return Err(DenialReason::LowMemory);
        }
        Ok(())
    }

    fn promote_waiters_locked(&self, guard: &mut QueueState) {
        while let Some(front) = guard.waiters.front() {
            if front.tx.is_closed() {
                guard.waiters.pop_front();
                continue;
            }
            if self.check_admission_locked(guard).is_err() {
                break;
            }
            if let Some(waiter) = guard.waiters.pop_front() {
                guard.active_slots.insert(waiter.slot_token.clone());
                let used = u32::try_from(guard.active_slots.len()).unwrap_or(u32::MAX);
                let snap = guard.telemetry.to_snapshot(&self.config, used);
                if waiter.tx.send(snap).is_err() {
                    // Receiver dropped right before send; undo slot immediately!
                    guard.active_slots.remove(&waiter.slot_token);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn healthy_telemetry() -> TelemetrySample {
        TelemetrySample {
            cpu_percent: 25.0,
            ram_used_mb: 6000,
            ram_free_mb: 8000,
            ..TelemetrySample::default()
        }
    }

    #[tokio::test]
    async fn stress_three_concurrent_jobs_strictly_serialized_in_fifo_order() {
        let queue = HeavyJobQueue::new(ResourceConfig {
            max_heavy_slots: 1,
            max_cpu_percent: 80.0,
            min_free_ram_mb: 1536,
            ..ResourceConfig::default()
        });
        queue.update_telemetry(healthy_telemetry());

        let current_running = Arc::new(AtomicUsize::new(0));
        let max_observed = Arc::new(AtomicUsize::new(0));
        let completion_order = Arc::new(Mutex::new(Vec::new()));

        let mut handles = Vec::new();
        for job_num in 1usize..=3 {
            let q = queue.clone();
            let cur = Arc::clone(&current_running);
            let max = Arc::clone(&max_observed);
            let order = Arc::clone(&completion_order);

            // Stagger spawns slightly by 15ms so FIFO enqueue order is deterministic [1, 2, 3].
            if job_num > 1 {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }

            handles.push(tokio::spawn(async move {
                let token = format!("job-{job_num}");
                let outcome = q.acquire(token.clone(), true, Duration::from_secs(5)).await;
                assert!(matches!(outcome, AcquireOutcome::Granted { .. }));

                let now_running = cur.fetch_add(1, Ordering::SeqCst) + 1;
                max.fetch_max(now_running, Ordering::SeqCst);

                tokio::time::sleep(Duration::from_millis(40)).await;

                cur.fetch_sub(1, Ordering::SeqCst);
                if let Ok(mut list) = order.lock() {
                    list.push(job_num);
                }
                assert!(q.release(&token));
            }));
        }

        for h in handles {
            assert!(h.await.is_ok());
        }

        assert_eq!(max_observed.load(Ordering::SeqCst), 1);
        assert_eq!(queue.active_count(), 0);
        let finished = completion_order
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        assert_eq!(finished, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn cpu_and_ram_backpressure_defer_then_resume_when_pressure_drops() {
        let queue = HeavyJobQueue::new(ResourceConfig {
            max_heavy_slots: 1,
            max_cpu_percent: 80.0,
            min_free_ram_mb: 1536,
            ..ResourceConfig::default()
        });

        // 1. CPU overloaded -> immediate denial with exact reason.
        queue.update_telemetry(TelemetrySample {
            cpu_percent: 93.5,
            ram_free_mb: 6000,
            ..TelemetrySample::default()
        });
        let denied_cpu = queue
            .acquire("j-cpu".to_string(), false, Duration::from_secs(1))
            .await;
        assert!(matches!(
            denied_cpu,
            AcquireOutcome::Denied {
                reason: DenialReason::CpuThresholdExceeded,
                ..
            }
        ));

        // 2. Low RAM -> immediate denial with exact reason.
        queue.update_telemetry(TelemetrySample {
            cpu_percent: 20.0,
            ram_free_mb: 700,
            ..TelemetrySample::default()
        });
        let denied_ram = queue
            .acquire("j-ram".to_string(), false, Duration::from_secs(1))
            .await;
        assert!(matches!(
            denied_ram,
            AcquireOutcome::Denied {
                reason: DenialReason::LowMemory,
                ..
            }
        ));

        // 3. Waiting job unblocks automatically once telemetry recovers!
        let q_wait = queue.clone();
        let waiter = tokio::spawn(async move {
            q_wait
                .acquire("j-wait".to_string(), true, Duration::from_secs(3))
                .await
        });

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(queue.active_count(), 0);
        queue.update_telemetry(healthy_telemetry());

        let outcome = waiter.await;
        assert!(matches!(outcome, Ok(AcquireOutcome::Granted { .. })));
        assert!(queue.release("j-wait"));
    }

    #[tokio::test]
    async fn timeout_cleans_up_waiter_without_blocking_later_jobs() {
        let queue = HeavyJobQueue::new(ResourceConfig::default());
        queue.update_telemetry(healthy_telemetry());

        let first = queue
            .acquire("j1".to_string(), false, Duration::from_secs(1))
            .await;
        assert!(matches!(first, AcquireOutcome::Granted { .. }));

        // Second job waits briefly and times out.
        let second = queue
            .acquire("j2".to_string(), true, Duration::from_millis(40))
            .await;
        assert!(matches!(
            second,
            AcquireOutcome::Denied {
                reason: DenialReason::HeavySlotBusy,
                ..
            }
        ));

        // Releasing j1 allows j3 immediately without being stuck behind timed-out j2.
        assert!(queue.release("j1"));
        let third = queue
            .acquire("j3".to_string(), false, Duration::from_secs(1))
            .await;
        assert!(matches!(third, AcquireOutcome::Granted { .. }));
        assert!(queue.release("j3"));
    }
}
