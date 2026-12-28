use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Result, SemaError};

/// Root configuration loaded from `.sema/config.toml` (with safe defaults).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SemaConfig {
    pub leases: LeaseConfig,
    pub resources: ResourceConfig,
}

/// Lease TTL and background reaper policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LeaseConfig {
    /// Default lease lifetime in seconds when an agent omits `ttl_secs`.
    pub default_ttl_secs: u64,
    /// Upper bound for any single lease TTL to guarantee no unbounded locks.
    pub max_ttl_secs: u64,
    /// Background daemon reaper interval in seconds.
    pub reaper_interval_secs: u64,
    /// Seconds without a heartbeat before an agent without a live PID is marked disconnected.
    pub agent_stale_secs: u64,
}

impl Default for LeaseConfig {
    fn default() -> Self {
        Self {
            default_ttl_secs: 300,
            max_ttl_secs: 3600,
            reaper_interval_secs: 5,
            agent_stale_secs: 600,
        }
    }
}

/// Resource guard thresholds and heavy command patterns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResourceConfig {
    /// Maximum concurrent heavy build/test jobs across the workspace/machine.
    pub max_heavy_slots: u32,
    /// Defer new heavy jobs if total CPU usage exceeds this percentage.
    pub max_cpu_percent: f32,
    /// Defer new heavy jobs if available RAM drops below this threshold (MiB).
    pub min_free_ram_mb: u64,
    /// Command substrings classified as heavy jobs.
    pub heavy_command_patterns: Vec<String>,
}

impl Default for ResourceConfig {
    fn default() -> Self {
        Self {
            max_heavy_slots: 1,
            max_cpu_percent: 80.0,
            min_free_ram_mb: 1536,
            heavy_command_patterns: vec![
                "cargo build".to_string(),
                "cargo test".to_string(),
                "cargo check".to_string(),
                "cargo clippy".to_string(),
                "npm run build".to_string(),
                "pnpm build".to_string(),
                "yarn build".to_string(),
                "next build".to_string(),
                "vite build".to_string(),
                "tsc".to_string(),
                "flutter build".to_string(),
                "gradle".to_string(),
                "./gradlew".to_string(),
                "mvn ".to_string(),
                "pytest".to_string(),
                "playwright".to_string(),
                "docker build".to_string(),
                "make".to_string(),
            ],
        }
    }
}

impl SemaConfig {
    /// Loads `<workspace_root>/.sema/config.toml` if present, otherwise returns defaults.
    pub fn load_for_workspace(workspace_root: &Path) -> Result<Self> {
        let config_path = workspace_root.join(".sema").join("config.toml");
        if !config_path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(&config_path)?;
        Self::from_toml(&raw)
    }

    /// Parses and validates a TOML configuration document.
    pub fn from_toml(raw: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(raw).map_err(|err| SemaError::Config(err.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Ensures all configured bounds are safe and finite.
    pub fn validate(&self) -> Result<()> {
        if self.leases.default_ttl_secs == 0 {
            return Err(SemaError::Config(
                "leases.default_ttl_secs must be greater than 0".to_string(),
            ));
        }
        if self.leases.max_ttl_secs < self.leases.default_ttl_secs {
            return Err(SemaError::Config(
                "leases.max_ttl_secs must be >= leases.default_ttl_secs".to_string(),
            ));
        }
        if self.leases.reaper_interval_secs == 0 {
            return Err(SemaError::Config(
                "leases.reaper_interval_secs must be greater than 0".to_string(),
            ));
        }
        if self.resources.max_heavy_slots == 0 {
            return Err(SemaError::Config(
                "resources.max_heavy_slots must be at least 1".to_string(),
            ));
        }
        if !(1.0..=100.0).contains(&self.resources.max_cpu_percent) {
            return Err(SemaError::Config(
                "resources.max_cpu_percent must be between 1.0 and 100.0".to_string(),
            ));
        }
        Ok(())
    }

    /// Clamps a requested TTL into `[1, max_ttl_secs]`, using `default_ttl_secs` when omitted.
    #[must_use]
    pub fn effective_ttl_secs(&self, requested: Option<u64>) -> u64 {
        let ttl = requested.unwrap_or(self.leases.default_ttl_secs);
        ttl.clamp(1, self.leases.max_ttl_secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_partial_config_with_defaults() -> Result<()> {
        let toml_str = r#"
[resources]
max_heavy_slots = 2
min_free_ram_mb = 2048
"#;
        let cfg = SemaConfig::from_toml(toml_str)?;
        assert_eq!(cfg.resources.max_heavy_slots, 2);
        assert_eq!(cfg.resources.min_free_ram_mb, 2048);
        assert_eq!(cfg.leases.default_ttl_secs, 300);
        assert!(!cfg.resources.heavy_command_patterns.is_empty());
        Ok(())
    }

    #[test]
    fn rejects_invalid_zero_ttl() {
        let toml_str = r#"
[leases]
default_ttl_secs = 0
"#;
        let err = SemaConfig::from_toml(toml_str);
        assert!(err.is_err());
    }

    #[test]
    fn loads_defaults_when_file_missing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = SemaConfig::load_for_workspace(dir.path())?;
        assert_eq!(cfg, SemaConfig::default());
        Ok(())
    }
}
