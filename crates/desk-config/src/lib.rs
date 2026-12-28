//! Centralized configuration management with schema validation and atomic persistence.

pub mod model;

use desk_error::{DeskError, DeskResult};
use serde::{de::DeserializeOwned, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

pub use model::{
    clamp_idle_minutes, clamp_upload_mb, clean_device_name, clean_pc_alias, clean_pc_note,
    clean_tags, HelperConfig, PairedPc, PanelConfig, RelayConfig, ServiceConfig, WindowState,
    Workspace, DEFAULT_IDLE_MINUTES, DEFAULT_MAX_UPLOAD_MB, IDLE_MINUTES_CHOICES,
    MAX_DEVICE_NAME_CHARS, MAX_PC_ALIAS_CHARS, MAX_UPLOAD_MB_CEILING,
};

/// Writes string content to a file atomically via a temporary swap file.
pub fn write_atomic(path: &Path, content: &str) -> DeskResult<()> {
    if let Some(parent) = path.parent() {
        desk_paths::DeskPaths::ensure_dir(parent)?;
    }

    let tmp_path = path.with_extension("tmp");

    {
        let mut file = File::create(&tmp_path).map_err(|e| {
            DeskError::Config(format!(
                "Failed to create temp config {}: {}",
                tmp_path.display(),
                e
            ))
        })?;

        file.write_all(content.as_bytes()).map_err(|e| {
            DeskError::Config(format!(
                "Failed to write temp config {}: {}",
                tmp_path.display(),
                e
            ))
        })?;

        file.sync_all().map_err(|e| {
            DeskError::Config(format!(
                "Failed to flush temp config {}: {}",
                tmp_path.display(),
                e
            ))
        })?;
    }

    // On Windows, rename fails if destination exists in some scenarios, so we remove dest if present.
    if path.exists() {
        let _ = fs::remove_file(path);
    }

    fs::rename(&tmp_path, path).map_err(|e| {
        DeskError::Config(format!(
            "Failed to rename temp config {} to {}: {}",
            tmp_path.display(),
            path.display(),
            e
        ))
    })?;

    Ok(())
}

/// Generic configuration manager supporting atomic persistence and schema validation.
pub struct ConfigManager;

impl ConfigManager {
    /// Loads configuration from path or writes defaults if file does not exist.
    pub fn load_or_default<T>(path: &Path) -> DeskResult<T>
    where
        T: Serialize + DeserializeOwned + Default,
    {
        if !path.exists() {
            let default_cfg = T::default();
            Self::save(path, &default_cfg)?;
            return Ok(default_cfg);
        }

        let content = fs::read_to_string(path).map_err(|e| {
            DeskError::Config(format!(
                "Failed to read config file {}: {}",
                path.display(),
                e
            ))
        })?;

        let parsed: T = serde_json::from_str(&content).map_err(|e| {
            DeskError::Config(format!("Invalid JSON schema in {}: {}", path.display(), e))
        })?;

        Ok(parsed)
    }

    /// Atomically persists configuration to disk in formatted JSON.
    pub fn save<T>(path: &Path, config: &T) -> DeskResult<()>
    where
        T: Serialize,
    {
        let json_str = serde_json::to_string_pretty(config)
            .map_err(|e| DeskError::Serialization(format!("Config serialization failed: {}", e)))?;

        write_atomic(path, &json_str)
    }

    /// Loads, mutates via closure, and persists configuration atomically.
    pub fn update<T, F>(path: &Path, mut f: F) -> DeskResult<T>
    where
        T: Serialize + DeserializeOwned + Default,
        F: FnMut(&mut T),
    {
        let mut cfg = Self::load_or_default::<T>(path)?;
        f(&mut cfg);
        Self::save(path, &cfg)?;
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_panel_config_defaults_and_sanitize() {
        let mut cfg = PanelConfig::default();
        assert_eq!(cfg.palette, "ink");
        assert_eq!(cfg.mode, "system");

        cfg.palette = "invalid_palette".to_string();
        cfg.mode = "invalid_mode".to_string();
        cfg.sanitize();

        assert_eq!(cfg.palette, "ink");
        assert_eq!(cfg.mode, "system");

        cfg.palette = "petrol".to_string();
        cfg.mode = "dark".to_string();
        cfg.sanitize();

        assert_eq!(cfg.palette, "petrol");
        assert_eq!(cfg.mode, "dark");
    }

    #[test]
    fn old_service_config_keeps_todays_behavior_for_the_new_keys() -> Result<(), serde_json::Error>
    {
        let old: ServiceConfig = serde_json::from_str(r#"{"allow_unattended":true}"#)?;
        assert!(old.auto_update, "auto-update stays on without the key");
        assert!(old.device_name.is_empty(), "no key = computer name");
        let helper: HelperConfig = serde_json::from_str("{}")?;
        assert!(helper.logon_start);
        Ok(())
    }

    #[test]
    fn device_name_is_trimmed_cut_and_never_blank() {
        assert_eq!(clean_device_name("  Farm-01 ").as_deref(), Some("Farm-01"));
        assert_eq!(clean_device_name("   "), None);
        let long = "x".repeat(100);
        assert_eq!(
            clean_device_name(&long).map(|n| n.chars().count()),
            Some(MAX_DEVICE_NAME_CHARS)
        );
    }

    #[test]
    fn upload_limit_defaults_to_100_mb_and_is_clamped() {
        assert_eq!(PanelConfig::default().max_upload_mb, 100);
        assert_eq!(ServiceConfig::default().max_upload_mb, 100);
        assert_eq!(clamp_upload_mb(0), 100);
        assert_eq!(clamp_upload_mb(1), 1);
        assert_eq!(clamp_upload_mb(1024), 1024);
        assert_eq!(clamp_upload_mb(5000), 1024);
        // An older file without the key keeps working and gets the default.
        let old: PanelConfig = serde_json::from_str(r#"{"palette":"ink"}"#).unwrap_or_default();
        assert_eq!(old.max_upload_mb, 100);
        let mut cfg = PanelConfig {
            max_upload_mb: 9999,
            ..PanelConfig::default()
        };
        cfg.sanitize();
        assert_eq!(cfg.max_upload_mb, 1024);
    }

    #[test]
    fn idle_limit_defaults_to_30_minutes_and_only_known_choices_survive() {
        assert_eq!(PanelConfig::default().idle_minutes, 30);
        for choice in [0, 15, 30, 60, 120] {
            assert_eq!(clamp_idle_minutes(choice), choice);
        }
        assert_eq!(clamp_idle_minutes(7), 30);
        assert_eq!(clamp_idle_minutes(100_000), 30);
        // An older file without the key keeps working and gets the default.
        let old: PanelConfig = serde_json::from_str(r#"{"palette":"ink"}"#).unwrap_or_default();
        assert_eq!(old.idle_minutes, 30);
        // "Off" is stored as 0 and must stay off.
        let mut off = PanelConfig {
            idle_minutes: 0,
            ..PanelConfig::default()
        };
        off.sanitize();
        assert_eq!(off.idle_minutes, 0);
    }

    #[test]
    fn pc_alias_is_cleaned_and_blank_means_the_real_name() {
        assert_eq!(clean_pc_alias("  Ofis PC  ").as_deref(), Some("Ofis PC"));
        assert_eq!(clean_pc_alias("   "), None);
        assert_eq!(clean_pc_alias("a\u{0}b\n").as_deref(), Some("ab"));
        assert_eq!(
            clean_pc_alias(&"x".repeat(100)).map_or(0, |a| a.chars().count()),
            MAX_PC_ALIAS_CHARS
        );
        let mut pc = PairedPc {
            id: "1".into(),
            name: "MINIPC".into(),
            address: None,
            alias: None,
            monitor: None,
            ..PairedPc::default()
        };
        assert_eq!(pc.display_name(), "MINIPC");
        pc.alias = Some("Salon".into());
        assert_eq!(pc.display_name(), "Salon");
        // An old panel.json without `alias` still loads, and an unset alias is not written back.
        let old: PairedPc =
            serde_json::from_str(r#"{"id":"1","name":"MINIPC"}"#).unwrap_or_else(|_| pc.clone());
        assert_eq!(old.alias, None);
        assert!(!serde_json::to_string(&old)
            .unwrap_or_default()
            .contains("alias"));
    }

    #[test]
    fn test_atomic_write_and_load() {
        let temp_dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(e) => panic!("failed to create temp dir: {}", e),
        };

        let config_file = temp_dir.path().join("panel.json");

        // Load or default (should create with defaults)
        let loaded: PanelConfig = match ConfigManager::load_or_default(&config_file) {
            Ok(cfg) => cfg,
            Err(e) => panic!("failed to load config: {}", e),
        };
        assert_eq!(loaded, PanelConfig::default());
        assert!(config_file.exists());

        // Update config
        let updated = ConfigManager::update(&config_file, |cfg: &mut PanelConfig| {
            cfg.palette = "petrol".to_string();
            cfg.mode = "dark".to_string();
        });
        assert!(updated.is_ok());

        // Verify saved content
        let reloaded: PanelConfig = match ConfigManager::load_or_default(&config_file) {
            Ok(cfg) => cfg,
            Err(e) => panic!("failed to reload config: {}", e),
        };
        assert_eq!(reloaded.palette, "petrol");
        assert_eq!(reloaded.mode, "dark");
    }
}
