//! Backing up one game: scan its saves, copy them into a dated backup
//! folder with a `manifest.json`, record the last backup.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::manifest::{self, Manifest, ManifestFile};
use super::retention;
use super::roots::{self, GameRoots};
use super::scan;
use crate::config::SavesMode;
use crate::host::{BackupRecord, SavesHost};

pub const SKIP_SESSION_SECONDS: u64 = 5;

/// How long the after-play backup waits for one already running.
pub const AFTER_PLAY_WAIT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupReason {
    /// After a play session: waits up to [`AFTER_PLAY_WAIT`] for a backup
    /// already running.
    Auto,
    /// While the game runs (`intervalMinutes`): skipped when another backup
    /// is running; the next one comes an interval later.
    Periodic,
    Manual,
}

impl BackupReason {
    fn automatic(self) -> bool {
        self != BackupReason::Manual
    }

    fn mode_str(self) -> &'static str {
        match self {
            BackupReason::Auto => "auto",
            BackupReason::Periodic => "periodic",
            BackupReason::Manual => "manual",
        }
    }
}

/// The game to back up / restore.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavesGame {
    pub app_name: String,
    pub title: String,
    pub runner: String,
    #[serde(default)]
    pub steam_app_id: Option<String>,
}

impl SavesGame {
    /// A launched game, with the Steam id kept in its overlay meta.
    pub fn of_session(host: &dyn SavesHost, app_name: &str, title: &str, runner: &str) -> Self {
        SavesGame {
            app_name: app_name.to_owned(),
            title: title.to_owned(),
            runner: runner.to_owned(),
            steam_app_id: host.local_meta(app_name).steam_app_id,
        }
    }
}

/// `SavesBackupResult`: what one backup attempt did.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SavesBackupResult {
    pub ran: bool,
    /// 'disabled' | 'off-for-game' | 'already-running' | 'no-saves' | 'unchanged'
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Save files that could not be copied while the rest of the backup
    /// succeeded (`path: error` lines); empty when every file was saved.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

static IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Process-wide backup/restore guard.
pub struct InFlight;

impl InFlight {
    pub fn acquire() -> Option<Self> {
        IN_FLIGHT.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).ok().map(|_| InFlight)
    }

    pub fn acquire_within(wait: Duration) -> Option<Self> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(g) = Self::acquire() {
                return Some(g);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

fn record_error(host: &dyn SavesHost, error: &str) {
    if let Err(e) = host.record_saves_backup(&BackupRecord { error: Some(error.to_string()), ..Default::default() }) {
        log::error!("could not record saves backup error: {e:#}");
    }
}

pub(crate) fn used_roots(roots: &GameRoots) -> indexmap::IndexMap<String, String> {
    let mut map = indexmap::IndexMap::new();
    if let Some(p) = &roots.prefix {
        map.insert("prefix".into(), p.clone());
    }
    if let Some(p) = &roots.install {
        map.insert("install".into(), p.clone());
    }
    if let Some(p) = &roots.userdata {
        map.insert("userdata".into(), p.clone());
    }
    if !roots.home.is_empty() {
        map.insert("home".into(), roots.home.clone());
    }
    map
}

/// `backupForGame`.
pub fn backup_for_game(host: &dyn SavesHost, game: &SavesGame, reason: BackupReason) -> SavesBackupResult {
    backup_for_game_within(host, game, reason, AFTER_PLAY_WAIT)
}

pub fn backup_for_game_within(host: &dyn SavesHost, game: &SavesGame, reason: BackupReason, wait: Duration) -> SavesBackupResult {
    log::info!("Saves {reason:?} backup requested for {}", game.title);
    let guard = match reason {
        BackupReason::Auto => InFlight::acquire_within(wait),
        BackupReason::Periodic | BackupReason::Manual => InFlight::acquire(),
    };
    let Some(_guard) = guard else {
        log::info!("Saves {reason:?} backup of {} skipped: another backup is running", game.title);
        return SavesBackupResult { skipped_reason: Some("already-running".into()), ..Default::default() };
    };
    match backup_inner(host, game, reason) {
        Ok(r) => r,
        Err(e) => {
            let message = format!("{e:#}");
            record_error(host, &message);
            log::error!("Saves backup failed: {message}");
            SavesBackupResult { error: Some(message), ..Default::default() }
        }
    }
}

fn backup_inner(host: &dyn SavesHost, game: &SavesGame, reason: BackupReason) -> Result<SavesBackupResult> {
    let cfg = host.load_saves_settings()?;
    if !reason.automatic() && !cfg.manual_backup_allowed() {
        return Ok(SavesBackupResult { skipped_reason: Some("disabled".into()), ..Default::default() });
    }
    if reason.automatic() && !cfg.auto_backup_for(&game.runner, &game.app_name) {
        let skipped = if cfg.mode() == SavesMode::Off { "disabled" } else { "off-for-game" };
        log::info!("Saves auto backup is off for {} ({skipped})", game.title);
        return Ok(SavesBackupResult { skipped_reason: Some(skipped.into()), ..Default::default() });
    }

    let home = host.home();
    let roots = roots::game_roots(host, game);
    let files = scan::scan_game(host, game, &roots, &cfg);
    if files.is_empty() {
        log::info!("Saves backup of {} skipped: no save files found", game.title);
        return Ok(SavesBackupResult { skipped_reason: Some("no-saves".into()), ..Default::default() });
    }

    let backup_root = roots::backup_root(&host.data_root(), &cfg, &home);
    let game_dir = backup_root.join(manifest::game_folder(&game.title, &game.app_name));
    retention::remove_incomplete_backups(&game_dir);
    let mode = reason.mode_str();
    // A file with the same path, size and mtime as in the newest earlier
    // backup is taken as unchanged: its sha256 is reused instead of hashing it.
    let previous = newest_own_backup(&game_dir, None);
    if reason.automatic() && unchanged_from_previous(previous.as_ref(), &files) {
        log::info!("Saves backup of {} skipped: no save files changed since the newest backup", game.title);
        return Ok(SavesBackupResult { skipped_reason: Some("unchanged".into()), ..Default::default() });
    }
    let stamp = manifest::backup_stamp();
    let dir = manifest::unique_backup_dir(&game_dir, mode, &stamp);
    fs::create_dir_all(&dir)?;

    let written = write_backup(&dir, game, &roots, &files, mode, previous.as_ref());
    let WrittenBackup { manifest, failed } = match written {
        Ok(w) => w,
        Err(e) => {
            let _ = manifest::remove_dir_all_if_exists(&dir);
            let _ = fs::remove_dir(&game_dir);
            return Err(e);
        }
    };
    if manifest.files.is_empty() {
        let _ = manifest::remove_dir_all_if_exists(&dir);
        let _ = fs::remove_dir(&game_dir);
        return Ok(SavesBackupResult { skipped_reason: Some("no-saves".into()), ..Default::default() });
    }

    let path_string = dir.to_string_lossy().into_owned();
    if let Err(e) = host.record_saves_backup(&BackupRecord {
        at: Some(manifest.created.clone()),
        game: Some(game.title.clone()),
        path: Some(path_string.clone()),
        error: None,
    }) {
        log::error!("saved backup of {} at {path_string}, but recording it failed: {e:#}", game.title);
    }
    if failed.is_empty() {
        log::info!("Saved {} files of {} to {path_string}", manifest.files.len(), game.title);
    } else {
        log::warn!(
            "Saved {} files of {} to {path_string}, but {} file(s) could not be copied: {}",
            manifest.files.len(),
            game.title,
            failed.len(),
            failed.join("; ")
        );
    }
    let pruned = retention::prune_game_backups(&game_dir, cfg.keep_backups, Some(&dir));
    if !pruned.removed.is_empty() {
        log::info!("Removed {} old backup(s) of {} ({} bytes)", pruned.removed.len(), game.title, pruned.freed_bytes);
    }
    Ok(SavesBackupResult {
        ran: true,
        backup_path: Some(path_string),
        files: Some(manifest.files.len() as u64),
        bytes: Some(manifest.total_bytes()),
        warnings: failed,
        ..Default::default()
    })
}

type Fingerprint = (u64, u64);

pub fn newest_own_backup(game_dir: &Path, exclude: Option<&Path>) -> Option<(PathBuf, Manifest)> {
    let entries = fs::read_dir(game_dir).ok()?;
    let mut best: Option<(PathBuf, Manifest)> = None;
    for entry in entries.filter_map(Result::ok) {
        let dir = entry.path();
        if exclude == Some(dir.as_path()) || !dir.is_dir() {
            continue;
        }
        let Some(m) = manifest::read_manifest(&dir) else { continue };
        if !m.is_own() {
            continue;
        }
        if best.as_ref().is_none_or(|(_, b)| m.created > b.created) {
            best = Some((dir, m));
        }
    }
    best
}

/// Whether the current scan has exactly the files of `previous`, so an
/// automatic backup would only duplicate it. Same path/size/mtime counts as
/// unchanged; a touched file with a new mtime is hashed and counts as
/// unchanged when its bytes still match. Entries the current noise rules no
/// longer keep (for example Unreal's `Saved/Config`) are ignored in `previous`.
pub fn unchanged_from_previous(previous: Option<&(PathBuf, Manifest)>, files: &[scan::ScannedFile]) -> bool {
    let Some((prev_dir, manifest)) = previous else { return false };
    let mut old: BTreeMap<(String, String), (u64, u64, &str)> = BTreeMap::new();
    for f in &manifest.files {
        if scan::is_ignored_manifest_rel(&f.rel) {
            continue;
        }
        let Some(rel) = manifest::stored_rel(&f.root, &f.rel) else { continue };
        if !prev_dir.join(rel).is_file() {
            return false;
        }
        old.insert((f.root.clone(), f.rel.clone()), (f.size, f.mtime_ns, f.sha256.as_str()));
    }
    let mut seen = 0usize;
    for f in files {
        if manifest::stored_rel(&f.root, &f.rel).is_none() {
            return false;
        }
        seen += 1;
        let Some((old_size, old_mtime, old_sha)) = old.get(&(f.root.clone(), f.rel.clone())) else {
            return false;
        };
        let Ok(meta) = fs::metadata(&f.path) else { return false };
        if meta.len() != *old_size {
            return false;
        }
        if manifest::mtime_ns(&meta) != *old_mtime {
            if old_sha.is_empty() {
                return false;
            }
            let Ok(sha) = manifest::sha256_file(&f.path) else { return false };
            if sha != *old_sha {
                return false;
            }
        }
    }
    seen > 0 && seen == old.len()
}

fn previous_fingerprints(prev: &(PathBuf, Manifest)) -> std::collections::HashMap<(String, String), (&str, Fingerprint)> {
    let mut map = std::collections::HashMap::new();
    for f in &prev.1.files {
        if f.sha256.is_empty() {
            continue;
        }
        let Some(rel) = manifest::stored_rel(&f.root, &f.rel) else { continue };
        if prev.0.join(rel).is_file() {
            map.insert((f.root.clone(), f.rel.clone()), (f.sha256.as_str(), (f.size, f.mtime_ns)));
        }
    }
    map
}

/// One written backup folder: the manifest and the files that could not be
/// copied while the rest succeeded. A backup where every file failed returns
/// an error instead and writes no manifest.
#[derive(Debug, Clone)]
pub struct WrittenBackup {
    pub manifest: Manifest,
    /// `path: error` lines of the files that could not be copied.
    pub failed: Vec<String>,
}

pub fn write_backup(
    dir: &Path,
    game: &SavesGame,
    roots: &GameRoots,
    files: &[scan::ScannedFile],
    mode: &str,
    previous: Option<&(PathBuf, Manifest)>,
) -> Result<WrittenBackup> {
    let mut manifest = Manifest {
        format: manifest::FORMAT,
        app: game.app_name.clone(),
        title: game.title.clone(),
        created: manifest::now_iso(),
        mode: mode.to_owned(),
        roots: used_roots(roots),
        files: Vec::new(),
        writer: manifest::WRITER.to_owned(),
        comment: String::new(),
        locked: false,
    };
    let fingerprints = previous.map(previous_fingerprints);
    let mut failed: Vec<String> = Vec::new();
    for f in files {
        let Some(rel) = manifest::stored_rel(&f.root, &f.rel) else {
            log::warn!("refusing unsafe save path {}:{}", f.root, f.rel);
            failed.push(format!("{}:{} (unsafe path)", f.root, f.rel));
            continue;
        };
        let dst = dir.join(&rel);
        let reused: Option<(u64, String, u64)> = (|| {
            let (prev_dir, _) = previous?;
            let (sha, (size, mtime_ns)) = fingerprints.as_ref()?.get(&(f.root.clone(), f.rel.clone()))?;
            let src_meta = fs::metadata(&f.path).ok()?;
            let now = (src_meta.len(), manifest::mtime_ns(&src_meta));
            if now != (*size, *mtime_ns) {
                return None;
            }
            let prev_rel = manifest::stored_rel(&f.root, &f.rel)?;
            let (copied, copied_sha, _) = manifest::copy_file_hashing(&prev_dir.join(prev_rel), &dst).ok()?;
            if copied == *size && copied_sha == *sha {
                return Some((now.0, copied_sha, now.1));
            }
            log::warn!("previous backup copy of {} does not match its manifest; copying the save again", f.path.display());
            let _ = fs::remove_file(&dst);
            None
        })();
        let copied = match reused {
            Some(v) => Ok(v),
            None => manifest::copy_file_hashing(&f.path, &dst),
        };
        match copied {
            Ok((size, sha256, mtime_ns)) => {
                manifest.files.push(ManifestFile { root: f.root.clone(), rel: f.rel.clone(), size, mtime_ns, sha256 })
            }
            Err(e) => {
                log::warn!("saving {}: could not copy {}: {e}", game.title, f.path.display());
                let _ = fs::remove_file(&dst);
                failed.push(format!("{}: {e}", f.path.display()));
            }
        }
    }
    if manifest.files.is_empty() {
        if !failed.is_empty() {
            anyhow::bail!("{} of {} save file(s) could not be backed up: {}", failed.len(), files.len(), failed.join("; "));
        }
        return Ok(WrittenBackup { manifest, failed });
    }
    manifest::write_manifest(dir, &manifest)?;
    Ok(WrittenBackup { manifest, failed })
}

/// Arguments of `backupAfterPlay`.
#[derive(Debug, Clone)]
pub struct AfterPlay {
    pub app_name: String,
    pub title: String,
    pub runner: String,
    pub elapsed_seconds: u64,
}

/// `backupAfterPlay`: skips sessions shorter than [`SKIP_SESSION_SECONDS`]
/// (returns `None`), otherwise runs an automatic backup.
pub fn backup_after_play(host: &dyn SavesHost, play: &AfterPlay) -> Option<SavesBackupResult> {
    if play.elapsed_seconds < SKIP_SESSION_SECONDS {
        log::info!("Skipping saves auto backup; session was only {}s", play.elapsed_seconds);
        return None;
    }
    let game = SavesGame::of_session(host, &play.app_name, &play.title, &play.runner);
    let result = backup_for_game(host, &game, BackupReason::Auto);
    if !result.ran {
        if let Some(e) = &result.error {
            log::error!("Saves backup after play failed: {e}");
        }
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::config::{SavesGamePaths, SavesPath, SavesSettings};
    use crate::engine::IN_FLIGHT_TEST_LOCK;
    use crate::host::{LearnedObservation, LocalMetaInfo, SideloadInfo, SteamData};

    struct StubHost {
        home: String,
        data: PathBuf,
        cfg: SavesSettings,
        fail_record: bool,
        recorded: std::cell::Cell<usize>,
    }

    impl SavesHost for StubHost {
        fn home(&self) -> String {
            self.home.clone()
        }

        fn exists(&self, path: &str) -> bool {
            Path::new(path).exists()
        }

        fn data_root(&self) -> PathBuf {
            self.data.clone()
        }

        fn load_saves_settings(&self) -> anyhow::Result<SavesSettings> {
            Ok(self.cfg.clone())
        }

        fn local_meta(&self, _app_name: &str) -> LocalMetaInfo {
            LocalMetaInfo::default()
        }

        fn sideload(&self, _game: &SavesGame) -> Option<SideloadInfo> {
            None
        }

        fn legendary_install_path(&self, _game: &SavesGame) -> Option<String> {
            None
        }

        fn steam_data(&self, _steam_app_id: &str) -> SteamData {
            SteamData::default()
        }

        fn configured_wine_prefix(&self, _app_name: &str) -> Option<String> {
            None
        }

        fn shared_wine_prefixes(&self, _home: &str) -> Vec<String> {
            Vec::new()
        }

        fn epic_save_path(&self, _app_name: &str) -> Option<String> {
            None
        }

        fn game_config_save_locations(&self, _app_name: &str, _home: &str) -> Vec<String> {
            Vec::new()
        }

        fn record_saves_backup(&self, _record: &BackupRecord) -> anyhow::Result<()> {
            self.recorded.set(self.recorded.get() + 1);
            if self.fail_record {
                anyhow::bail!("settings are read-only");
            }
            Ok(())
        }

        fn cleanup_learned_noise(&self) -> anyhow::Result<usize> {
            Ok(0)
        }

        fn record_learned_saves(&self, _runner: &str, _app_name: &str, _observations: &[LearnedObservation]) -> anyhow::Result<()> {
            Ok(())
        }

        fn import_learned_saves(&self, _runner: &str, _app_name: &str, _observations: &[LearnedObservation]) -> anyhow::Result<usize> {
            Ok(0)
        }
    }

    fn roots(home: &Path) -> GameRoots {
        GameRoots {
            prefix: None,
            install: None,
            userdata: None,
            home: home.to_string_lossy().into_owned(),
            steam_app_id: None,
            dedicated_prefix: false,
            windows_game: false,
        }
    }

    fn scanned(path: &Path) -> scan::ScannedFile {
        scan::ScannedFile { root: "home".into(), rel: "save.sav".into(), path: path.to_path_buf(), source: scan::SaveSource::UserConfig }
    }

    #[test]
    fn unchanged_file_reuses_verified_previous_copy_and_change_rehashes() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("save.sav");
        fs::write(&src, b"hello").unwrap();
        let roots = roots(dir.path());
        let game = SavesGame { app_name: "g".into(), title: "Game".into(), runner: "sideload".into(), steam_app_id: None };

        let b1 = dir.path().join("b1");
        fs::create_dir_all(&b1).unwrap();
        let m1 = write_backup(&b1, &game, &roots, &[scanned(&src)], "manual", None).unwrap().manifest;

        let b2 = dir.path().join("b2");
        fs::create_dir_all(&b2).unwrap();
        let prev1 = (b1.clone(), m1.clone());
        let m2 = write_backup(&b2, &game, &roots, &[scanned(&src)], "manual", Some(&prev1)).unwrap().manifest;
        assert_eq!(m1.files.len(), 1);
        assert_eq!(m2.files.len(), 1);
        assert_eq!(m1.files[0].sha256, m2.files[0].sha256);
        assert!(b2.join("home/save.sav").is_file());

        // Same path, different content: the mtime changes and it hashes anew.
        std::thread::sleep(Duration::from_millis(10));
        fs::write(&src, b"world").unwrap();
        let b3 = dir.path().join("b3");
        fs::create_dir_all(&b3).unwrap();
        let prev2 = (b2.clone(), m2.clone());
        let m3 = write_backup(&b3, &game, &roots, &[scanned(&src)], "manual", Some(&prev2)).unwrap().manifest;
        assert_ne!(m1.files[0].sha256, m3.files[0].sha256);
        assert_eq!(m3.files[0].sha256, manifest::sha256_bytes(b"world"));
    }

    #[test]
    fn a_corrupted_previous_backup_copy_is_not_reused() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("save.sav");
        fs::write(&src, b"hello").unwrap();
        let roots = roots(dir.path());
        let game = SavesGame { app_name: "g".into(), title: "Game".into(), runner: "sideload".into(), steam_app_id: None };
        let b1 = dir.path().join("b1");
        fs::create_dir_all(&b1).unwrap();
        let m1 = write_backup(&b1, &game, &roots, &[scanned(&src)], "manual", None).unwrap().manifest;
        // The stored copy is corrupted while the manifest still carries its hash.
        fs::write(b1.join("home/save.sav"), b"bad").unwrap();

        let b2 = dir.path().join("b2");
        fs::create_dir_all(&b2).unwrap();
        let prev = (b1, m1.clone());
        let m2 = write_backup(&b2, &game, &roots, &[scanned(&src)], "manual", Some(&prev)).unwrap().manifest;
        assert_eq!(fs::read(b2.join("home/save.sav")).unwrap(), b"hello");
        assert_eq!(m2.files[0].sha256, m1.files[0].sha256);
    }

    #[test]
    fn newest_own_backup_skips_legacy_and_the_new_folder() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy");
        fs::create_dir_all(&legacy).unwrap();
        let mut old = Manifest { format: manifest::FORMAT, created: "2025-01-01".into(), ..Default::default() };
        old.writer = "old-script".into();
        manifest::write_manifest(&legacy, &old).unwrap();
        let own = dir.path().join("own");
        fs::create_dir_all(&own).unwrap();
        let mut m = Manifest { format: manifest::FORMAT, created: "2026-01-01".into(), ..Default::default() };
        m.writer = manifest::WRITER.into();
        manifest::write_manifest(&own, &m).unwrap();
        let new = dir.path().join("new");
        fs::create_dir_all(&new).unwrap();
        let found = newest_own_backup(dir.path(), Some(&new)).unwrap();
        assert_eq!(found.0, own);
    }

    #[test]
    fn unchanged_scan_matches_previous_backup_until_a_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("save.sav");
        fs::write(&src, b"hello").unwrap();
        let roots = roots(dir.path());
        let game = SavesGame { app_name: "g".into(), title: "Game".into(), runner: "sideload".into(), steam_app_id: None };
        let b1 = dir.path().join("b1");
        fs::create_dir_all(&b1).unwrap();
        let m1 = write_backup(&b1, &game, &roots, &[scanned(&src)], "auto", None).unwrap().manifest;
        let prev = (b1.clone(), m1.clone());

        assert!(unchanged_from_previous(Some(&prev), &[scanned(&src)]));

        // An unsafe path is never treated as already backed up.
        let mut unsafe_scanned = scanned(&src);
        unsafe_scanned.rel = "../escape.sav".into();
        assert!(!unchanged_from_previous(Some(&prev), &[unsafe_scanned]));

        // Touched but same bytes: still unchanged.
        std::thread::sleep(Duration::from_millis(10));
        fs::write(&src, b"hello").unwrap();
        assert!(unchanged_from_previous(Some(&prev), &[scanned(&src)]));

        // Same size, different bytes: changed.
        std::thread::sleep(Duration::from_millis(10));
        fs::write(&src, b"world").unwrap();
        assert!(!unchanged_from_previous(Some(&prev), &[scanned(&src)]));

        // An extra or missing file is a change too.
        let extra = dir.path().join("extra.sav");
        fs::write(&extra, b"x").unwrap();
        let mut extra_scanned = scanned(&extra);
        extra_scanned.rel = "extra.sav".into();
        assert!(!unchanged_from_previous(Some(&prev), &[scanned(&src), extra_scanned]));
        assert!(!unchanged_from_previous(Some(&prev), &[]));
        assert!(!unchanged_from_previous(None, &[scanned(&src)]));
    }

    #[test]
    fn previous_noise_entries_are_ignored_when_matching() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("save.sav");
        fs::write(&src, b"save").unwrap();
        let noise = dir.path().join("Engine.ini");
        fs::write(&noise, b"cfg").unwrap();
        let mut noise_scanned = scanned(&noise);
        noise_scanned.root = "prefix".into();
        noise_scanned.rel = "drive_c/users/steamuser/AppData/Local/SB/Saved/Config/WindowsNoEditor/Engine.ini".into();
        let crash = dir.path().join("CrashContext.runtime-xml");
        fs::write(&crash, b"crash").unwrap();
        let mut crash_scanned = scanned(&crash);
        crash_scanned.root = "prefix".into();
        crash_scanned.rel = "drive_c/users/steamuser/AppData/Local/SB/Saved/Crashes/cc/CrashContext.runtime-xml".into();
        let roots = roots(dir.path());
        let game = SavesGame { app_name: "g".into(), title: "Game".into(), runner: "sideload".into(), steam_app_id: None };
        let b1 = dir.path().join("b1");
        fs::create_dir_all(&b1).unwrap();
        let m1 = write_backup(&b1, &game, &roots, &[scanned(&src), noise_scanned, crash_scanned], "auto", None).unwrap().manifest;
        assert_eq!(m1.files.len(), 3);
        assert!(unchanged_from_previous(Some(&(b1, m1)), &[scanned(&src)]));
    }

    #[test]
    fn in_flight_acquire_within_waits_for_the_running_backup_to_finish() {
        let _serial = IN_FLIGHT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let held = InFlight::acquire().unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            drop(held);
        });
        let acquired = InFlight::acquire_within(Duration::from_secs(2));
        assert!(acquired.is_some());
        drop(acquired);
        releaser.join().unwrap();
    }

    #[test]
    fn write_backup_refuses_unsafe_paths_and_unreadable_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("save.sav");
        fs::write(&src, b"save").unwrap();
        let missing = dir.path().join("missing.sav");
        let roots = roots(dir.path());
        let game = SavesGame { app_name: "g".into(), title: "Game".into(), runner: "sideload".into(), steam_app_id: None };
        let mut unsafe_file = scanned(&src);
        unsafe_file.rel = "../escape.sav".into();

        let out = dir.path().join("out-unsafe");
        fs::create_dir_all(&out).unwrap();
        let err = write_backup(&out, &game, &roots, &[unsafe_file], "manual", None).unwrap_err();
        assert!(err.to_string().contains("unsafe path"), "{err}");
        assert!(!out.join("manifest.json").exists(), "a refused backup gets no manifest");
        assert!(!out.parent().unwrap().join("escape.sav").exists());

        let mut missing_file = scanned(&missing);
        missing_file.rel = "missing.sav".into();
        let out = dir.path().join("out-partial");
        fs::create_dir_all(&out).unwrap();
        let written = write_backup(&out, &game, &roots, &[scanned(&src), missing_file], "manual", None).unwrap();
        assert_eq!(written.manifest.files.len(), 1, "the file that could be copied is kept");
        assert_eq!(written.failed.len(), 1);
        assert!(written.failed[0].contains("missing.sav"), "{:?}", written.failed);
        assert!(out.join("manifest.json").is_file(), "the partial backup keeps its manifest");
        assert!(out.join("home/save.sav").is_file());
    }

    #[test]
    fn a_failed_record_keeps_the_backup_and_still_prunes() {
        let _serial = IN_FLIGHT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(home.join("save.sav"), b"hello").unwrap();
        let backups = dir.path().join("backups");
        let mut cfg = SavesSettings {
            mode: "manual".into(),
            backup_path: backups.to_string_lossy().into_owned(),
            keep_backups: 1,
            ..Default::default()
        };
        cfg.game_paths.insert(
            "sideload:g".into(),
            SavesGamePaths {
                paths: vec![SavesPath { root: "home".into(), path: "save.sav".into(), extra: Default::default() }],
                extra: Default::default(),
            },
        );
        let game = SavesGame { app_name: "g".into(), title: "Game".into(), runner: "sideload".into(), steam_app_id: None };
        let game_dir = backups.join(manifest::game_folder(&game.title, &game.app_name));
        let old = game_dir.join("manual-20200101T000000Z");
        fs::create_dir_all(&old).unwrap();
        let old_manifest = Manifest {
            format: manifest::FORMAT,
            app: game.app_name.clone(),
            title: game.title.clone(),
            created: "2020-01-01T00:00:00.000Z".into(),
            mode: "manual".into(),
            writer: manifest::WRITER.into(),
            ..Default::default()
        };
        manifest::write_manifest(&old, &old_manifest).unwrap();
        let host = StubHost {
            home: home.to_string_lossy().into_owned(),
            data: dir.path().join("data"),
            cfg,
            fail_record: true,
            recorded: std::cell::Cell::new(0),
        };

        let result = backup_for_game(&host, &game, BackupReason::Manual);
        assert!(result.ran, "the saved backup is kept when recording it fails: {result:?}");
        assert_eq!(result.error, None);
        let path = PathBuf::from(result.backup_path.expect("the backup path is reported"));
        assert!(path.join("manifest.json").is_file());
        assert!(path.join("home/save.sav").is_file());
        assert!(!old.exists(), "retention still prunes old backups");
        assert_eq!(host.recorded.get(), 1, "the record failure is not turned into an error record");
    }
}
