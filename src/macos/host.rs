//! Headless sync host for the macOS menubar / daemon (file sync engine).

use crate::app::{
    AppCommand, AppController, AppHandle, AppSnapshot, ConnectionState, PairingState, WorkState,
};
use crate::config::{self, Config};
use crate::logs;
use crate::pairing::{self, PairStatusResponse};
use crate::sync::SyncEngine;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct SyncHost {
    pub config: Config,
    engine: Option<SyncEngine>,
    reconnect_required: Arc<AtomicBool>,
    app: AppHandle,
}

impl SyncHost {
    pub fn load() -> Self {
        let config = config::load();
        #[cfg(target_os = "macos")]
        crate::secret::purge_stale_keychain_handles(&[&config.device_token_enc]);
        let configured = is_sync_configured(&config);
        let initial = AppSnapshot {
            connection: if configured {
                ConnectionState::Connected
            } else {
                ConnectionState::Disconnected
            },
            pairing: PairingState::Idle,
            work: WorkState::Idle,
            watch_folder: (!config.watch_folder.trim().is_empty())
                .then(|| PathBuf::from(&config.watch_folder)),
            pair_api_base: config.pair_api_base.clone(),
            start_at_login: config.start_with_windows,
            auto_update: config.auto_update,
            folder_label: config.customer.clone(),
            ..AppSnapshot::default()
        };
        let (app, events) = AppController::start(initial);
        std::thread::spawn(move || while events.recv().is_ok() {});
        Self {
            config,
            engine: None,
            reconnect_required: Arc::new(AtomicBool::new(false)),
            app,
        }
    }

    pub fn app_snapshot(&self) -> AppSnapshot {
        self.app.snapshot()
    }

    pub fn cancel_pairing(&self) {
        let _ = self.app.send(AppCommand::CancelPairing);
    }

    pub fn pairing_failed(&self, message: String, retryable: bool) {
        let _ = self.app.send(AppCommand::PairFailed { message, retryable });
    }

    pub fn is_paired(&self) -> bool {
        config::is_paired(&self.config)
    }

    pub fn is_configured(&self) -> bool {
        is_sync_configured(&self.config)
    }

    pub fn auth_failed(&self) -> bool {
        self.reconnect_required.load(Ordering::Relaxed)
    }

    pub fn engine_running(&self) -> bool {
        self.engine.is_some()
    }

    pub fn set_watch_folder(&mut self, path: PathBuf) -> Result<(), String> {
        if !path.is_absolute() {
            return Err("watch folder must be an absolute path".into());
        }
        if !path.is_dir() {
            return Err(format!("not an existing directory: {}", path.display()));
        }
        self.config.watch_folder = path.display().to_string();
        config::save(&self.config).map_err(|error| format!("save config: {error}"))?;
        let _ = self.app.send(AppCommand::SetWatchFolder(path.clone()));
        logs::append(&format!("Watch folder set: {}", path.display()));
        if self.is_configured() {
            self.restart_sync()?;
        }
        Ok(())
    }

    pub fn set_pair_api_base(&mut self, raw: &str) -> Result<(), String> {
        let normalized = config::normalize_pair_api_base(raw)?;
        self.config.pair_api_base = normalized.clone();
        config::save(&self.config).map_err(|error| format!("save config: {error}"))?;
        let _ = self
            .app
            .send(AppCommand::SetPairApiBase(normalized.clone()));
        logs::append(&format!("Control plane URL set: {normalized}"));
        Ok(())
    }

    pub fn stop_sync(&mut self) {
        if let Some(engine) = self.engine.take() {
            engine.stop();
        }
    }

    /// Stop syncing and forget this device's pairing credentials. Local and
    /// server files are left untouched.
    pub fn disconnect(&mut self) -> Result<String, String> {
        self.stop_sync();
        let previous = self.config.customer.clone();
        config::clear_pairing(&mut self.config)?;
        self.reconnect_required.store(false, Ordering::Relaxed);
        let _ = self.app.send(AppCommand::Disconnected);
        let msg = if previous.trim().is_empty() {
            "Disconnected from server.".to_string()
        } else {
            format!("Disconnected from {previous}.")
        };
        logs::append(&msg);
        let _ = self.app.send(AppCommand::Activity(format!("! {msg}")));
        Ok(previous)
    }

    pub fn is_paused(&self) -> bool {
        self.config.sync_paused
    }

    /// Pause stops the engine at once; resume starts it again. Saved to config.
    pub fn set_paused(&mut self, paused: bool) -> Result<(), String> {
        self.config.sync_paused = paused;
        config::save(&self.config).map_err(|error| format!("save config: {error}"))?;
        logs::append(if paused {
            "Sync paused by user"
        } else {
            "Sync resumed by user"
        });
        if paused {
            self.stop_sync();
            let _ = self.app.send(AppCommand::Work(crate::app::WorkState::Idle));
            Ok(())
        } else {
            self.restart_sync()
        }
    }

    pub fn restart_sync(&mut self) -> Result<(), String> {
        self.stop_sync();
        if self.config.sync_paused {
            logs::append("Sync not started: paused.");
            return Ok(());
        }
        let _ = self.app.send(AppCommand::EngineStarting);
        if !watch_folder_is_valid(&self.config.watch_folder) {
            let error = "Sync not started: choose a valid watch folder.".to_string();
            let _ = self.app.send(AppCommand::EngineFailed(error.clone()));
            return Err(error);
        }
        if !config::is_paired(&self.config) {
            let error = "Sync not started: pair this computer again.".to_string();
            let _ = self.app.send(AppCommand::EngineFailed(error.clone()));
            return Err(error);
        }

        let engine = SyncEngine::start(self.config.clone(), self.app.commands.clone())
            .inspect_err(|error| {
                let _ = self.app.send(AppCommand::EngineFailed(error.clone()));
            })?;
        self.reconnect_required.store(false, Ordering::Relaxed);
        self.engine = Some(engine);
        logs::append(&format!(
            "File sync started: customer={}",
            self.config.customer
        ));
        Ok(())
    }

    /// POST `/pair/start`.
    pub fn pair_start_request(&self) -> Result<pairing::PairStartResponse, String> {
        if !watch_folder_is_valid(&self.config.watch_folder) {
            return Err("Set a valid watch folder before pairing.".into());
        }
        let api_base = self.config.pair_api_base.clone();
        let machine_name = host_machine_name();
        let user_name = host_user_name();
        let backup_path = self.config.watch_folder.clone();
        let suggested_customer = pairing::build_host_folder_hint(&machine_name, &backup_path);
        logs::append(&format!(
            "Pair start: machine={machine_name} user={user_name} backup={backup_path} suggested={}",
            suggested_customer.as_deref().unwrap_or("none")
        ));
        let _ = self.app.send(AppCommand::Connect);
        let result = pairing::start_pairing_result(
            &api_base,
            &machine_name,
            &user_name,
            env!("CARGO_PKG_VERSION"),
            None,
            Some(backup_path),
            None,
            None,
            suggested_customer,
        )
        .map_err(|error| error.to_string());
        match &result {
            Ok(start) => {
                let _ = self.app.send(AppCommand::PairStarted {
                    code: start.code.clone(),
                    approve_url: start.approve_url.clone(),
                    api_base,
                });
            }
            Err(message) => {
                logs::append(&format!("Pair start failed: {message}"));
                let _ = self.app.send(AppCommand::PairFailed {
                    message: message.clone(),
                    retryable: true,
                });
            }
        }
        result
    }

    /// Persist the approval and start the in-process sync engine.
    pub fn pair_apply_and_sync(&mut self, status: PairStatusResponse) -> Result<(), String> {
        let _ = self.app.send(AppCommand::PairApproved);
        self.stop_sync();
        self.apply_pair_approval(status)?;
        self.restart_sync()?;
        logs::append("Pairing complete; file sync started.");
        Ok(())
    }

    fn apply_pair_approval(&mut self, status: PairStatusResponse) -> Result<(), String> {
        let device_token = required_field(status.device_token, "device token")?;
        let device_uuid = required_field(status.device_uuid, "device UUID")?;
        let customer = required_field(status.customer, "customer")?;

        let mut candidate = self.config.clone();
        candidate.device_uuid = device_uuid;
        candidate.customer = customer;
        candidate.server_approved_at = Some(approval_timestamp_now());
        candidate = config::save_pairing_candidate(candidate, &device_token)?;
        self.config = candidate;
        self.engine = None;
        self.reconnect_required.store(false, Ordering::Relaxed);
        Ok(())
    }
}

fn is_sync_configured(config: &Config) -> bool {
    watch_folder_is_valid(&config.watch_folder) && config::is_paired(config)
}

fn watch_folder_is_valid(path: &str) -> bool {
    let path = path.trim();
    !path.is_empty() && Path::new(path).is_dir()
}

fn required_field(value: Option<String>, label: &str) -> Result<String, String> {
    let value = value.unwrap_or_default();
    if value.trim().is_empty() {
        Err(format!("Pairing approved without {label}."))
    } else {
        Ok(value)
    }
}

fn approval_timestamp_now() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    seconds.to_string()
}

fn host_machine_name() -> String {
    if let Ok(host) = std::env::var("HOSTNAME") {
        if !host.trim().is_empty() {
            return host;
        }
    }
    if let Ok(output) = std::process::Command::new("hostname").output() {
        let host = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !host.is_empty() {
            return host;
        }
    }
    "macOS".to_string()
}

fn host_user_name() -> String {
    std::env::var("USER").unwrap_or_else(|_| "macuser".to_string())
}
