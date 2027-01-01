//! Persistent desktop configuration.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// Held while the file is read or replaced: Windows refuses to replace a file
/// that another thread has open.
static CONFIG_FILE_LOCK: Mutex<()> = Mutex::new(());

fn lock_file() -> MutexGuard<'static, ()> {
    CONFIG_FILE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub watch_folder: String,
    #[serde(default = "default_pair_api_base")]
    pub pair_api_base: String,
    /// Protected control-plane bearer token (DPAPI on Windows, Keychain on macOS).
    #[serde(default)]
    pub device_token_enc: String,
    #[serde(default)]
    pub device_uuid: String,
    #[serde(default)]
    pub customer: String,
    #[serde(default)]
    pub server_approved_at: Option<String>,
    #[serde(default = "default_true")]
    pub start_with_windows: bool,
    #[serde(default = "default_true")]
    pub auto_update: bool,
    /// The user paused sync. Kept across restarts until they resume.
    #[serde(default)]
    pub sync_paused: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            watch_folder: String::new(),
            pair_api_base: default_pair_api_base(),
            device_token_enc: String::new(),
            device_uuid: String::new(),
            customer: String::new(),
            server_approved_at: None,
            start_with_windows: true,
            auto_update: true,
            sync_paused: false,
        }
    }
}

pub fn is_paired(cfg: &Config) -> bool {
    !cfg.device_token_enc.trim().is_empty()
        && !cfg.device_uuid.trim().is_empty()
        && !cfg.customer.trim().is_empty()
}

pub fn watch_folder_is_valid(path: &str) -> bool {
    let path = path.trim();
    !path.is_empty() && Path::new(path).is_dir()
}

pub fn is_sync_configured(cfg: &Config) -> bool {
    watch_folder_is_valid(&cfg.watch_folder) && is_paired(cfg)
}

pub fn approval_timestamp_now() -> String {
    crate::app::unix_now().to_string()
}

pub fn disconnect_confirm_prompt(customer: &str) -> String {
    let target = customer.trim();
    if target.is_empty() {
        "Stop syncing and disconnect this computer from the server?\n\nYour local files and server files will not be deleted. You will need to pair again to resume syncing.".to_string()
    } else {
        format!(
            "Stop syncing and disconnect from \"{target}\"?\n\nYour local files and server files will not be deleted. You will need to pair again to resume syncing."
        )
    }
}

pub fn disconnect_status_message(customer: &str) -> String {
    let target = customer.trim();
    if target.is_empty() {
        "Disconnected from server.".to_string()
    } else {
        format!("Disconnected from {target}.")
    }
}

/// Old pairing (token present, but no device or customer): user must pair again.
pub fn needs_repair(cfg: &Config) -> bool {
    !cfg.device_token_enc.trim().is_empty() && !is_paired(cfg)
}

pub const REPAIR_MESSAGE: &str =
    "This computer has an old pairing. Pair this computer again to start sync.";

/// The config lives in the app data folder on every system. An older build
/// kept it beside the executable: move that file over once, so nothing is
/// left next to the app (for example on the Windows desktop).
fn config_path() -> PathBuf {
    let support = crate::paths::app_support_dir().join("backupsynctool.json");
    if support.is_file() {
        return support;
    }
    let mut beside = std::env::current_exe().unwrap_or_default();
    beside.set_file_name("backupsynctool.json");
    if beside.is_file() {
        if let Some(parent) = support.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::copy(&beside, &support).is_ok() {
            let _ = std::fs::remove_file(&beside);
            return support;
        }
        return beside;
    }
    support
}

fn default_true() -> bool {
    true
}

pub fn default_pair_api_base() -> String {
    "https://box.rui.cam".to_string()
}

/// Normalize Laravel control-plane base URL (no `/api` suffix).
pub fn normalize_pair_api_base(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Control plane URL is required.".into());
    }
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return Err("Control plane URL must start with http:// or https://.".into());
    }
    let without_trail = trimmed.trim_end_matches('/');
    let path_start = without_trail.find("://").and_then(|index| {
        without_trail[index + 3..]
            .find('/')
            .map(|next| index + 3 + next)
    });
    if let Some(index) = path_start {
        let path = &without_trail[index..];
        if path.eq_ignore_ascii_case("/api") || path.to_ascii_lowercase().starts_with("/api/") {
            return Err("Use the site root (e.g. https://backup.example.com), not /api.".into());
        }
    }
    Ok(without_trail.to_string())
}

pub fn load() -> Config {
    let _guard = lock_file();
    std::fs::read_to_string(config_path())
        .ok()
        .map(|data| from_json(&data))
        .unwrap_or_default()
}

fn from_json(data: &str) -> Config {
    let Ok(mut cfg) = serde_json::from_str::<Config>(data) else {
        return Config::default();
    };
    cfg.pair_api_base =
        normalize_pair_api_base(&cfg.pair_api_base).unwrap_or_else(|_| default_pair_api_base());
    cfg
}

pub fn save(cfg: &Config) -> std::io::Result<()> {
    let _guard = lock_file();
    let data = serde_json::to_string_pretty(cfg).expect("serialise config");
    let path = config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, data)?;
    if let Err(error) = replace_file(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(temporary: &std::path::Path, destination: &std::path::Path) -> std::io::Result<()> {
    std::fs::rename(temporary, destination)
}

#[cfg(windows)]
fn replace_file(temporary: &std::path::Path, destination: &std::path::Path) -> std::io::Result<()> {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let from = HSTRING::from(temporary.as_os_str());
    let to = HSTRING::from(destination.as_os_str());
    unsafe {
        MoveFileExW(
            &from,
            &to,
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
        .map_err(|_| std::io::Error::last_os_error())
    }
}

/// Protect and install a complete pairing assignment in one config write.
pub fn save_pairing_candidate(mut candidate: Config, device_token: &str) -> Result<Config, String> {
    let staged =
        crate::secret::CandidateDeviceToken::stage(device_token, &candidate.device_token_enc)?;
    let replaced_token = crate::secret::decrypt(&candidate.device_token_enc);
    candidate.device_token_enc = staged.protected().to_string();
    save(&candidate).map_err(|error| format!("Pairing succeeded but save failed: {error}"))?;
    let _ = staged.commit();
    if let Ok(token) = replaced_token {
        crate::sync::revoke_pairing(&candidate.pair_api_base, token);
    }
    Ok(candidate)
}

fn cleared_pairing_config(cfg: &Config) -> Config {
    let mut cleared = cfg.clone();
    cleared.device_token_enc.clear();
    cleared.device_uuid.clear();
    cleared.customer.clear();
    cleared.server_approved_at = None;
    cleared.sync_paused = false;
    cleared
}

/// Clear pairing credentials, persist the config atomically, and remove the old
/// secret handle and per-device sync state. Local files and watch folder remain.
pub fn clear_pairing(cfg: &mut Config) -> Result<(), String> {
    let old_token = cfg.device_token_enc.clone();
    let old_uuid = cfg.device_uuid.clone();
    let cleared = cleared_pairing_config(cfg);
    save(&cleared).map_err(|error| format!("Could not save disconnected config: {error}"))?;
    *cfg = cleared;
    if let Ok(token) = crate::secret::decrypt(&old_token) {
        crate::sync::revoke_pairing(&cfg.pair_api_base, token);
    }
    crate::secret::remove_device_token(&old_token);
    crate::sync::remove_state(&old_uuid);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_assignment_is_paired() {
        let cfg = Config {
            device_token_enc: "protected".into(),
            device_uuid: "desktop-1".into(),
            customer: "shop-1".into(),
            ..Config::default()
        };
        assert!(is_paired(&cfg));
        assert!(!needs_repair(&cfg));
    }

    #[test]
    fn old_token_without_customer_needs_repair() {
        let cfg = from_json(r#"{"device_token_enc": "old", "schema_version": 2}"#);
        assert!(!is_paired(&cfg));
        assert!(needs_repair(&cfg));
    }

    #[test]
    fn config_without_token_is_not_paired() {
        let cfg = from_json(
            r#"{"watch_folder": "/backups", "pair_api_base": "https://control.example/"}"#,
        );
        assert!(!is_paired(&cfg));
        assert_eq!(cfg.pair_api_base, "https://control.example");
        assert_eq!(cfg.watch_folder, "/backups");
    }

    #[test]
    fn normalize_pair_api_base_strips_slash_and_rejects_api_path() {
        assert_eq!(
            normalize_pair_api_base(" https://backup.example.com/ ").unwrap(),
            "https://backup.example.com"
        );
        assert!(normalize_pair_api_base("").is_err());
        assert!(normalize_pair_api_base("backup.example.com").is_err());
        assert!(normalize_pair_api_base("https://backup.example.com/api").is_err());
    }

    #[test]
    fn clear_pairing_resets_credentials_and_keeps_local_settings() {
        let cfg = Config {
            watch_folder: "/Users/test/Backups".into(),
            pair_api_base: "https://box.rui.cam".into(),
            device_token_enc: "kc1:token".into(),
            device_uuid: "desktop-1".into(),
            customer: "shop-1".into(),
            server_approved_at: Some("1784050000".into()),
            start_with_windows: false,
            auto_update: false,
            sync_paused: true,
        };
        let cleared = cleared_pairing_config(&cfg);
        assert!(!is_paired(&cleared));
        assert!(!needs_repair(&cleared));
        assert!(cleared.device_token_enc.is_empty());
        assert!(cleared.device_uuid.is_empty());
        assert!(cleared.customer.is_empty());
        assert!(cleared.server_approved_at.is_none());
        assert!(!cleared.sync_paused);
        assert_eq!(cleared.watch_folder, "/Users/test/Backups");
        assert_eq!(cleared.pair_api_base, "https://box.rui.cam");
        assert!(!cleared.start_with_windows);
        assert!(!cleared.auto_update);
    }
}
