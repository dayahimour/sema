//! Filesystem watcher for detecting external edits to leased files (Phase 2).

/// Marker configuration for workspace filesystem watching.
#[derive(Debug, Clone, Default)]
pub struct WatcherConfig {
    pub debounce_ms: u64,
}
