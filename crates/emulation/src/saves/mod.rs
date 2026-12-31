//! The save backup engine as integrated into Heronite: the engine itself
//! lives in `heronite_saves`; this module adapts Heronite's data folder,
//! settings, metadata and UI strings to it.

pub mod backup;
pub mod ludusavi;
pub mod manage;
#[cfg(windows)]
pub mod registry;
pub mod restore;
pub mod roots;

pub use heronite_saves::engine::{features, legacy, list, manifest, periodic, precise, scan, snapshot, vdf, watch, wine, yaml};

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use heronite_data::models::{LocalMetaFile, SideloadLibraryFile};
use heronite_data::settings::SavesEngine;
use heronite_data::{json_store, settings, DataPaths};
use heronite_launch::probe::Probe;
use heronite_launch::settings::{load_game_settings, GlobalSettings};
use heronite_launch::steam::SteamLocator;
use heronite_saves::config::SavesSettings;
use heronite_saves::engine::registry::RegistryBackend;
use heronite_saves::host::{BackupRecord, LearnedObservation, LocalMetaInfo, SavesHost, SideloadInfo, SteamData};
use heronite_saves::model::Manifest;
use heronite_saves::resolver::manifest::{HttpManifestFetcher, ManifestStore, RefreshPolicy, DEFAULT_TTL};

/// What the engine reads from the machine: Heronite's data folder and the
/// host probe.
#[derive(Clone, Copy)]
pub struct SavesEnv<'a> {
    pub paths: &'a DataPaths,
    pub probe: &'a dyn Probe,
}

impl<'a> SavesEnv<'a> {
    pub fn new(paths: &'a DataPaths, probe: &'a dyn Probe) -> Self {
        Self { paths, probe }
    }
}

impl SavesHost for SavesEnv<'_> {
    fn home(&self) -> String {
        self.probe.home()
    }

    fn exists(&self, path: &str) -> bool {
        self.probe.exists(path)
    }

    fn data_root(&self) -> PathBuf {
        self.paths.root.clone()
    }

    fn load_saves_settings(&self) -> Result<SavesSettings> {
        settings::load(self.paths).map(|s| s.saves)
    }

    fn local_meta(&self, app_name: &str) -> LocalMetaInfo {
        let metas: LocalMetaFile = json_store::read(&self.paths.local_meta()).unwrap_or_default();
        let Some(m) = metas.games.get(app_name) else { return LocalMetaInfo::default() };
        LocalMetaInfo {
            steam_app_id: m.steam_app_id.clone(),
            windows_executable: m.windows_executable.clone(),
            windows_install_directory: m.windows_install_directory.clone(),
        }
    }

    fn sideload(&self, game: &heronite_saves::engine::backup::SavesGame) -> Option<SideloadInfo> {
        let file: SideloadLibraryFile = json_store::read(&self.paths.sideload_library()).ok()?;
        let g = file.games.into_iter().find(|g| g.app_name == game.app_name && (g.runner == game.runner || g.runner.is_empty()))?;
        Some(SideloadInfo {
            install_path: g.install.install_path.clone(),
            folder_name: g.folder_name.clone(),
            executable: g.install.executable.clone(),
            platform: g.install.platform.clone(),
        })
    }

    fn legendary_install_path(&self, game: &heronite_saves::engine::backup::SavesGame) -> Option<String> {
        if game.runner != "legendary" {
            return None;
        }
        let doc = json_store::read_value(&self.paths.legendary_config_dir().join("installed.json")).ok()?;
        let path = doc.get(game.app_name.as_str())?.get("install_path")?.as_str()?;
        Some(path.to_string())
    }

    fn steam_data(&self, steam_app_id: &str) -> SteamData {
        let global = GlobalSettings::load(self.paths);
        let locator = SteamLocator::detect(&global, self.probe);
        SteamData {
            install: locator.install_dir(steam_app_id).map(|p| p.to_string_lossy().into_owned()),
            userdata: locator.userdata_dir(steam_app_id).map(|p| p.to_string_lossy().into_owned()),
            library_roots: locator.library_roots().iter().map(|p| p.to_string_lossy().into_owned()).collect(),
        }
    }

    fn configured_wine_prefix(&self, app_name: &str) -> Option<String> {
        let global = GlobalSettings::load(self.paths);
        let settings = load_game_settings(self.paths, app_name, &global, self.probe);
        (!settings.wine_prefix.trim().is_empty()).then_some(settings.wine_prefix)
    }

    fn shared_wine_prefixes(&self, home: &str) -> Vec<String> {
        let mut shared = vec![
            format!("{}/default", heronite_data::game_config::default_wine_prefix_dir(home)),
            heronite_data::game_config::shared_wine_prefix(home),
            format!("{}/.wine", home.trim_end_matches(['/', '\\'])),
        ];
        let global = heronite_data::game_config::load_global(self.paths, home);
        if let Some(prefix) = global.get("winePrefix").and_then(serde_json::Value::as_str).map(str::trim).filter(|p| !p.is_empty()) {
            shared.push(prefix.to_string());
        }
        // A prefix explicitly configured for more than one game is shared.
        let mut users: BTreeMap<String, (String, usize)> = BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir(self.paths.games_config_dir()) {
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Some(app_name) = path.file_stem().and_then(|s| s.to_str()) else { continue };
                let doc = heronite_data::json_store::read_value(&path).unwrap_or(serde_json::Value::Null);
                let Some(raw) = doc.get(app_name).and_then(|s| s.get("winePrefix")).and_then(serde_json::Value::as_str) else {
                    continue;
                };
                let raw = raw.trim();
                if raw.is_empty() {
                    continue;
                }
                let prefix = heronite_data::game_config::expand_tilde(raw, home);
                let normalized = {
                    let p = prefix.trim_end_matches(['/', '\\']);
                    if cfg!(windows) {
                        p.to_ascii_lowercase()
                    } else {
                        p.to_string()
                    }
                };
                users.entry(normalized).or_insert_with(|| (prefix.clone(), 0)).1 += 1;
            }
        }
        shared.extend(users.into_values().filter(|(_, count)| *count > 1).map(|(prefix, _)| prefix));
        shared
    }

    fn epic_save_path(&self, app_name: &str) -> Option<String> {
        let doc = json_store::read_value(&self.paths.legendary_config_dir().join("installed.json")).ok()?;
        let path = doc.get(app_name)?.get("save_path")?.as_str()?;
        Some(path.to_string())
    }

    fn game_config_save_locations(&self, app_name: &str, home: &str) -> Vec<String> {
        let settings = heronite_data::game_config::load_game(self.paths, app_name, home);
        let mut out = Vec::new();
        if let Some(serde_json::Value::String(path)) = settings.get("savesPath") {
            if !path.trim().is_empty() {
                out.push(path.clone());
            }
        }
        if let Some(serde_json::Value::Array(list)) = settings.get("gogSaves") {
            for entry in list {
                if let Some(path) = entry.get("location").and_then(serde_json::Value::as_str).filter(|s| !s.trim().is_empty()) {
                    out.push(path.to_string());
                }
            }
        }
        out
    }

    fn record_saves_backup(&self, record: &BackupRecord) -> Result<()> {
        let rec = crate::settings_ext::SavesRecord {
            key: record.key.clone(),
            at: record.at.clone(),
            game: record.game.clone(),
            path: record.path.clone(),
            error: record.error.clone(),
        };
        crate::settings_ext::record_saves_backup(self.paths, &rec)
    }

    fn cleanup_learned_noise(&self) -> Result<usize> {
        crate::settings_ext::cleanup_learned_noise(self.paths)
    }

    fn record_learned_saves(&self, runner: &str, app_name: &str, observations: &[LearnedObservation]) -> Result<()> {
        crate::settings_ext::record_learned_saves(self.paths, runner, app_name, observations)
    }

    fn import_learned_saves(&self, runner: &str, app_name: &str, observations: &[LearnedObservation]) -> Result<usize> {
        crate::settings_ext::import_learned_saves(self.paths, runner, app_name, observations)
    }

    fn registry_backend(&self, game: &heronite_saves::engine::backup::SavesGame) -> Option<Arc<dyn RegistryBackend>> {
        #[cfg(windows)]
        {
            let _ = game;
            Some(Arc::new(crate::saves::registry::WindowsRegistry::new()))
        }
        #[cfg(not(windows))]
        {
            let prefix = heronite_saves::engine::roots::game_roots(self, game).prefix?;
            Some(Arc::new(heronite_saves::engine::registry::WineRegistry::new(prefix)))
        }
    }

    fn save_manifest(&self) -> Option<Arc<Manifest>> {
        // The manifest belongs to the built-in save engine; the Ludusavi
        // engine keeps its own installation and manifest handling.
        if settings::load(self.paths).ok()?.saves_engine != SavesEngine::Native {
            return None;
        }
        let store = ManifestStore::new(self.paths.saves_manifest_dir());
        let dir = store.dir().to_path_buf();
        let disk = manifest_disk_signature(&store);
        let cache = SAVE_MANIFESTS.get_or_init(|| Mutex::new(HashMap::new()));
        let (manifest, refresh) = {
            let mut map = cache.lock().ok()?;
            let entry = map.entry(dir.clone()).or_insert_with(|| ManifestCacheEntry {
                disk: ManifestDisk::default(),
                checked: false,
                manifest: None,
                refreshing: false,
                last_attempt: None,
            });
            if !entry.checked || entry.disk != disk {
                entry.checked = true;
                entry.disk = disk;
                entry.manifest = store.load_cached().map(Arc::new);
            }
            let manifest = entry.manifest.clone();
            let stale = manifest.is_none() || !manifest_cache_is_fresh(&store);
            let retry_due = entry.last_attempt.is_none_or(|at| at.elapsed() >= MANIFEST_CACHE_RETRY);
            let refresh = self.paths.is_default() && stale && !entry.refreshing && retry_due;
            if refresh {
                entry.refreshing = true;
                entry.last_attempt = Some(Instant::now());
            }
            (manifest, refresh)
        };
        if refresh {
            spawn_manifest_refresh(dir);
        }
        manifest
    }
}

/// How long a failed or missing manifest refresh waits before trying again.
const MANIFEST_CACHE_RETRY: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ManifestDisk {
    manifest: Option<(u64, Option<SystemTime>)>,
    meta: Option<(u64, Option<SystemTime>)>,
}

struct ManifestCacheEntry {
    /// The cached files' size and modified time when they were last read.
    disk: ManifestDisk,
    checked: bool,
    manifest: Option<Arc<Manifest>>,
    refreshing: bool,
    last_attempt: Option<Instant>,
}

static SAVE_MANIFESTS: OnceLock<Mutex<HashMap<PathBuf, ManifestCacheEntry>>> = OnceLock::new();

fn file_disk_signature(path: &Path) -> Option<(u64, Option<SystemTime>)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

fn manifest_disk_signature(store: &ManifestStore) -> ManifestDisk {
    ManifestDisk { manifest: file_disk_signature(&store.manifest_path()), meta: file_disk_signature(&store.meta_path()) }
}

fn manifest_cache_is_fresh(store: &ManifestStore) -> bool {
    let Ok(meta) = std::fs::metadata(store.meta_path()) else { return false };
    let Ok(modified) = meta.modified() else { return false };
    modified.elapsed().is_ok_and(|age| age < DEFAULT_TTL)
}

/// Refreshes the cached manifest off the scan thread; a failed refresh keeps
/// the cached copy and is retried after [`MANIFEST_CACHE_RETRY`].
fn spawn_manifest_refresh(dir: PathBuf) {
    let key = dir.clone();
    let worker_key = key.clone();
    let spawned = std::thread::Builder::new().name("heronite-save-manifest".into()).spawn(move || {
        let store = ManifestStore::new(dir);
        match store.sync(&HttpManifestFetcher, chrono::Utc::now(), &RefreshPolicy::default()) {
            Ok(synced) => log::info!("save manifest ready ({:?})", synced.source),
            Err(error) => log::warn!("could not refresh the save manifest: {error:#}"),
        }
        mark_manifest_refresh_done(&worker_key);
    });
    if spawned.is_err() {
        log::warn!("could not start the save manifest refresh");
        mark_manifest_refresh_done(&key);
    }
}

fn mark_manifest_refresh_done(dir: &Path) {
    let Some(cache) = SAVE_MANIFESTS.get() else { return };
    let Ok(mut map) = cache.lock() else { return };
    if let Some(entry) = map.get_mut(dir) {
        entry.refreshing = false;
    }
}

/// Serializes tests that take the process-wide backup in-flight flag.
#[cfg(test)]
pub(crate) static BACKUP_IN_FLIGHT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub use backup::{
    backup_after_play, backup_for_game, notification, AfterPlay, BackupReason, SavesBackupResult, SavesGame, AFTER_PLAY_WAIT,
    SKIP_SESSION_SECONDS,
};
pub use list::{list_backups, BackupEntry, BackupFormat};
pub use manage::{delete_backup, set_locked, set_name};
pub use periodic::{periodic_backup, PeriodicBackups, PeriodicTick};
pub use restore::{
    apply_restore, plan_restore, steam_game_running, target_for_game, wine_user, PlannedFile, RestoreOutcome, RestorePlan, RestoreStatus,
    RestoreTarget,
};
pub use scan::{scan_game, SaveSource, ScannedFile};
pub use snapshot::{capture as capture_snapshot, finish_session, finish_session_after, Snapshot, AFTER_SESSION_GRACE};
pub use watch::SessionWatcher;

#[cfg(test)]
mod tests;
