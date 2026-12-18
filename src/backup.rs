//! Backup layout and execution.
//!
//! Adapted from Ludusavi's `src/scan/layout.rs`. The on-disk format is
//! kept compatible: each game gets a folder containing `mapping.yaml`
//! plus `backup-<timestamp>/drive-C/...` file trees, so backups made
//! here can also be restored by Ludusavi itself.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

use crate::manifest::Os;
use crate::paths::{normalize, split_drive};
use crate::scanner::{ScanChange, ScanInfo, ScannedFile};

/// From Ludusavi's `prelude.rs`.
pub const INVALID_FILE_CHARS: &[char] = &['\\', '/', ':', '*', '?', '"', '<', '>', '|', '\0'];

const SAFE: &str = "_";

/// Copied from Ludusavi's `scan/layout.rs`.
pub fn escape_folder_name(name: &str) -> String {
    let mut escaped = String::from(name);

    // Leading dots would hide folders, and Windows Explorer has a bug
    // with trailing dots. This also covers the `.` and `..` cases.
    if escaped.starts_with('.') {
        escaped.replace_range(..1, SAFE);
    }
    if escaped.ends_with('.') {
        escaped.replace_range(escaped.len() - 1.., SAFE);
    }

    escaped.replace(INVALID_FILE_CHARS, SAFE)
}

/// Mirrors Ludusavi's `IndividualMappingFile`.
#[derive(Clone, Default, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct IndividualMappingFile {
    pub hash: String,
    pub size: u64,
}

/// Mirrors Ludusavi's `FullBackup`. `children` holds the differential
/// backups nested under this full backup; `comment`, `locked`,
/// `semantics` and `registry` are preserved verbatim via `rest`.
/// (`Eq` is impossible while `rest` holds `serde_yaml::Value`.)
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct FullBackup {
    pub name: String,
    pub when: chrono::DateTime<chrono::Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<Os>,
    pub files: BTreeMap<String, IndividualMappingFile>,
    /// Differential backups chained on this full backup.
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub children: VecDeque<DifferentialBackup>,
    #[serde(flatten)]
    pub rest: BTreeMap<String, serde_yaml::Value>,
}

/// Mirrors Ludusavi's `DifferentialBackup`. A `files` value of `None`
/// means the file was excluded in that snapshot.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DifferentialBackup {
    pub name: String,
    pub when: chrono::DateTime<chrono::Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<Os>,
    pub files: BTreeMap<String, Option<IndividualMappingFile>>,
    #[serde(flatten)]
    pub rest: BTreeMap<String, serde_yaml::Value>,
}

/// Mirrors Ludusavi's `IndividualMapping` (`mapping.yaml`).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct IndividualMapping {
    pub name: String,
    pub drives: BTreeMap<String, String>,
    pub backups: VecDeque<FullBackup>,
}

impl IndividualMapping {
    pub fn new(name: String) -> Self {
        Self {
            name,
            ..Default::default()
        }
    }

    fn reversed_drives(&self) -> BTreeMap<String, String> {
        self.drives.iter().map(|(k, v)| (v.to_owned(), k.to_owned())).collect()
    }

    /// From Ludusavi: folder name for a drive, e.g. `C:` -> `drive-C`.
    pub fn drive_folder_name(&mut self, drive: &str) -> String {
        if let Some(mapped) = self.reversed_drives().get(drive) {
            return mapped.clone();
        }
        let key = if drive.is_empty() {
            "drive-0".to_string()
        } else {
            format!("drive-{}", escape_folder_name(&drive.replace(':', "")))
        };
        self.drives.insert(key.clone(), drive.to_string());
        key
    }

    /// The last FULL backup. For "newest snapshot" semantics
    /// (differentials included) use `newest_snapshot`.
    pub fn latest_backup(&self) -> Option<&FullBackup> {
        self.backups.back()
    }

    /// The newest snapshot overall — the last differential child of the
    /// last full backup, or that full itself. Returns its folder name
    /// (`backup-<ts>`) and timestamp. `latest_backup()` alone misses
    /// differentials, which leaves restore/state checks stale whenever
    /// the newest snapshot is a diff.
    pub fn newest_snapshot(&self) -> Option<(&str, chrono::DateTime<chrono::Utc>)> {
        let last = self.backups.back()?;
        Some(
            last.children
                .back()
                .map(|c| (c.name.as_str(), c.when))
                .unwrap_or((last.name.as_str(), last.when)),
        )
    }

    /// Effective file set of snapshot `target`: the full backup's files
    /// with every intervening differential replayed — `Some` entries
    /// overlay, `None` tombstones delete. `None` when `target` is
    /// unknown. Same merge logic `restore_plan` uses, minus the
    /// per-file source-folder tracking restore needs.
    pub fn effective_files(
        &self,
        target: &str,
    ) -> Option<BTreeMap<String, IndividualMappingFile>> {
        for full in &self.backups {
            if full.name == target {
                return Some(full.files.clone());
            }
            let mut effective = full.files.clone();
            for child in &full.children {
                for (k, v) in &child.files {
                    match v {
                        Some(f) => {
                            effective.insert(k.clone(), f.clone());
                        }
                        None => {
                            effective.remove(k);
                        }
                    }
                }
                if child.name == target {
                    return Some(effective);
                }
            }
        }
        None
    }

    /// Effective file set of the newest snapshot — what a default
    /// restore would write and what change detection should compare
    /// against.
    pub fn newest_effective_files(&self) -> Option<BTreeMap<String, IndividualMappingFile>> {
        let name = self.newest_snapshot()?.0;
        self.effective_files(name)
    }

    pub fn load(path: &Path) -> Option<Self> {
        let content = std::fs::read_to_string(path).ok()?;
        serde_yaml::from_str(&content).ok()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let content = serde_yaml::to_string(self).map_err(|e| e.to_string())?;
        std::fs::write(path, content).map_err(|e| e.to_string())
    }
}

/// Result of backing up one game.
#[derive(Clone, Debug)]
pub struct BackupReport {
    pub game_name: String,
    pub backup_name: Option<String>,
    pub files_copied: usize,
    pub bytes_copied: u64,
    pub skipped_reason: Option<String>,
    pub errors: Vec<String>,
    /// How many older backups were pruned by retention limits.
    pub pruned: usize,
}

/// Result of restoring one game from its latest backup.
#[derive(Clone, Debug)]
pub struct RestoreReport {
    pub game_name: String,
    /// Which `backup-<timestamp>` was restored.
    pub backup_name: Option<String>,
    pub files_restored: usize,
    pub bytes_restored: u64,
    pub skipped_reason: Option<String>,
    pub errors: Vec<String>,
}

/// One row of a game's on-disk backup history.
#[derive(Clone, Debug)]
pub struct HistoryRow {
    /// `true` = differential snapshot nested under a full backup.
    pub differential: bool,
    /// Folder name (`backup-<ts>`) — the restore target identifier.
    pub name: String,
    pub when: chrono::DateTime<chrono::Utc>,
    /// Files recorded in this snapshot (differentials exclude `None`
    /// tombstones from the count).
    pub files: usize,
    /// Logical size of the snapshot — sum of recorded file sizes.
    pub size: u64,
}

/// Simplified version of Ludusavi's `BackupLayout`.
pub struct BackupLayout {
    pub base: PathBuf,
}

impl BackupLayout {
    pub fn new(base: PathBuf) -> Self {
        Self { base }
    }

    pub fn game_folder(&self, game_name: &str) -> PathBuf {
        self.base.join(escape_folder_name(game_name))
    }

    fn mapping_file(game_folder: &Path) -> PathBuf {
        game_folder.join("mapping.yaml")
    }

    pub fn load_mapping(&self, game_name: &str) -> Option<IndividualMapping> {
        IndividualMapping::load(&Self::mapping_file(&self.game_folder(game_name)))
    }

    /// Latest snapshot timestamp for a game — differentials included.
    #[allow(dead_code)]
    pub fn latest_backup_time(&self, game_name: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        self.load_mapping(game_name)
            .and_then(|m| m.newest_snapshot().map(|(_, when)| when))
    }

    /// Every snapshot for a game, newest first: the full backups in
    /// `mapping.yaml` plus the differentials nested under each.
    pub fn backup_history(&self, game_name: &str) -> Vec<HistoryRow> {
        let Some(mapping) = self.load_mapping(game_name) else {
            return vec![];
        };
        let mut rows = Vec::new();
        for b in &mapping.backups {
            rows.push(HistoryRow {
                differential: false,
                name: b.name.clone(),
                when: b.when,
                files: b.files.len(),
                size: b.files.values().map(|f| f.size).sum(),
            });
            for d in &b.children {
                rows.push(HistoryRow {
                    differential: true,
                    name: d.name.clone(),
                    when: d.when,
                    files: d.files.values().flatten().count(),
                    size: d.files.values().flatten().map(|f| f.size).sum(),
                });
            }
        }
        rows.sort_by(|a, b| b.when.cmp(&a.when));
        rows
    }

    /// Scan the backup directory for games that already have backups,
    /// like Ludusavi's `BackupLayout::load`.
    pub fn restorable_games(&self) -> Vec<(String, chrono::DateTime<chrono::Utc>)> {
        let mut games = vec![];
        let Ok(entries) = std::fs::read_dir(&self.base) else {
            return games;
        };
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let mapping_file = Self::mapping_file(&entry.path());
            if let Some(mapping) = IndividualMapping::load(&mapping_file)
                && let Some((_, when)) = mapping.newest_snapshot()
            {
                games.push((mapping.name.clone(), when));
            }
        }
        games
    }

    /// Back up one game's scanned files — full or differential, decided
    /// per the app's design rule:
    ///
    /// * no previous backup, or EVERY file changed → **full**
    /// * only some files changed → **diff** chained on the latest full,
    ///   holding just the changed files plus tombstones for deletions
    /// * the chain is already `retention_total` long → **full** regardless:
    ///   one more diff would overflow the budget, and the retention pass
    ///   that runs right after backup would prune the snapshot the user
    ///   just made (or the ancestors it depends on) on the spot.
    pub fn back_up_game(&self, scan: &ScanInfo, retention_total: u8) -> BackupReport {
        let mut report = BackupReport {
            game_name: scan.game_name.clone(),
            backup_name: None,
            files_copied: 0,
            bytes_copied: 0,
            skipped_reason: None,
            errors: vec![],
            pruned: 0,
        };

        if scan.found_files.is_empty() {
            report.skipped_reason = Some("no save files found".to_string());
            return report;
        }

        let game_folder = self.game_folder(&scan.game_name);
        let mut mapping = self
            .load_mapping(&scan.game_name)
            .unwrap_or_else(|| IndividualMapping::new(scan.game_name.clone()));

        // Files the newest snapshot knows that are gone locally —
        // deletion is a change too, even when every surviving file is
        // byte-identical.
        let previous_effective: BTreeMap<String, IndividualMappingFile> = mapping
            .newest_snapshot()
            .and_then(|(name, _)| mapping.effective_files(name))
            .unwrap_or_default();
        let deletions: Vec<String> = previous_effective
            .keys()
            .filter(|k| !scan.found_files.contains_key(*k))
            .cloned()
            .collect();

        // Like Ludusavi's constructive backups: skip if nothing changed.
        if mapping.latest_backup().is_some() && scan.all_same() && deletions.is_empty() {
            report.skipped_reason = Some("no changes since last backup".to_string());
            return report;
        }

        let budget = retention_total.max(1) as usize;
        let chain_len = mapping
            .backups
            .back()
            .map(|f| 1 + f.children.len())
            .unwrap_or(0);
        let any_unchanged = scan
            .found_files
            .values()
            .any(|f| f.change == ScanChange::Same);
        let write_full = mapping.latest_backup().is_none()
            || !any_unchanged
            || chain_len >= budget;

        // Snapshot names are the mapping's primary key AND the restore
        // replay's lookup — two backups landing in the same second would
        // share one folder and `effective_files` would match the wrong
        // snapshot. Bump the clock until the name is unique.
        let mut now = chrono::Utc::now();
        let mut backup_name = format!("backup-{}", now.format("%Y%m%dT%H%M%SZ"));
        let name_taken = |n: &str| {
            mapping
                .backups
                .iter()
                .any(|f| f.name == n || f.children.iter().any(|c| c.name == n))
        };
        while name_taken(&backup_name) {
            now += chrono::Duration::seconds(1);
            backup_name = format!("backup-{}", now.format("%Y%m%dT%H%M%SZ"));
        }

        // What goes into this snapshot: everything for a full, only
        // New/Different files for a diff. `Unknown` never copies either
        // way — it's the scan's "couldn't compare" marker.
        let mut backed_up_files: BTreeMap<String, IndividualMappingFile> = BTreeMap::new();
        for (original_path, file) in &scan.found_files {
            let copyable = match file.change {
                ScanChange::Unknown => false,
                ScanChange::Same => write_full,
                ScanChange::New | ScanChange::Different => true,
            };
            if !copyable {
                continue;
            }
            let (drive, plain_path) = split_drive(original_path);
            let drive_folder = mapping.drive_folder_name(&drive);
            let target = game_folder.join(&backup_name).join(&drive_folder).join(&plain_path);

            if let Some(parent) = target.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                report.errors.push(format!("{original_path}: {e}"));
                continue;
            }
            match std::fs::copy(Path::new(&normalize(original_path)), &target) {
                Ok(bytes) => {
                    report.files_copied += 1;
                    report.bytes_copied += bytes;
                    backed_up_files.insert(
                        original_path.clone(),
                        IndividualMappingFile {
                            hash: file.hash.clone(),
                            size: file.size,
                        },
                    );
                }
                Err(e) => report.errors.push(format!("{original_path}: {e}")),
            }
        }

        // A diff consisting of tombstones alone is still a real change
        // (files were deleted); a copy failure on every file is not.
        if backed_up_files.is_empty() && (write_full || deletions.is_empty()) {
            report.skipped_reason = Some("no files could be copied".to_string());
            return report;
        }

        if write_full {
            mapping.backups.push_back(FullBackup {
                name: backup_name.clone(),
                when: now,
                os: Some(Os::HOST),
                files: backed_up_files,
                children: VecDeque::new(),
                rest: BTreeMap::new(),
            });
        } else {
            let diff_files: BTreeMap<String, Option<IndividualMappingFile>> = backed_up_files
                .into_iter()
                .map(|(k, v)| (k, Some(v)))
                .chain(deletions.into_iter().map(|k| (k, None)))
                .collect();
            if let Some(full) = mapping.backups.back_mut() {
                full.children.push_back(DifferentialBackup {
                    name: backup_name.clone(),
                    when: now,
                    os: Some(Os::HOST),
                    files: diff_files,
                    rest: BTreeMap::new(),
                });
            }
        }

        if let Err(e) = mapping.save(&Self::mapping_file(&game_folder)) {
            report.errors.push(format!("failed to save mapping.yaml: {e}"));
        }

        report.backup_name = Some(backup_name);
        report
    }

    /// "Total backups to keep": keep at most `total` snapshots counting
    /// FULLS AND DIFFERENTIALS together, deleting from the oldest end
    /// while never orphaning a differential. Works backwards from the
    /// newest snapshot — keeping a diff also keeps its parent full and
    /// every earlier sibling it depends on, so every kept point is
    /// always restorable. When a diff's whole ancestor chain doesn't
    /// fit the budget, that diff is dropped but older points still can
    /// be kept, so the result is as close to `total` as chains allow.
    /// Returns how many snapshots were removed.
    pub fn enforce_total_retention(&self, game_name: &str, total: u8) -> usize {
        let game_folder = self.game_folder(game_name);
        let Some(mut mapping) = self.load_mapping(game_name) else {
            return 0;
        };
        let budget = total.max(1) as usize;

        // Flatten to (full idx, child idx or None, name, when) — the
        // indices are the pruning unit's identity in the mapping.
        let mut points: Vec<(usize, Option<usize>, String, chrono::DateTime<chrono::Utc>)> =
            Vec::new();
        for (fi, full) in mapping.backups.iter().enumerate() {
            points.push((fi, None, full.name.clone(), full.when));
            for (ci, child) in full.children.iter().enumerate() {
                points.push((fi, Some(ci), child.name.clone(), child.when));
            }
        }
        if points.len() <= budget {
            return 0;
        }
        points.sort_by(|a, b| a.3.cmp(&b.3));

        // Newest → oldest: keep a point when it plus its unkept
        // ancestors still fit. An unkept point can't be depended on by
        // anything already kept (dependents are newer, processed first,
        // and would have pulled it in) — so skipping is always safe.
        let mut keep: std::collections::HashSet<(usize, Option<usize>)> =
            std::collections::HashSet::new();
        for &(fi, ci, _, _) in points.iter().rev() {
            let mut required = vec![(fi, ci)];
            if let Some(c) = ci {
                required.push((fi, None));
                required.extend((0..c).map(|a| (fi, Some(a))));
            }
            let need = required.iter().filter(|r| !keep.contains(*r)).count();
            if keep.len() + need <= budget {
                keep.extend(required);
            }
        }

        // Delete every unkept point's snapshot folder from disk —
        // dropping a full removes its whole chain with it.
        let mut removed = 0usize;
        for (fi, ci, name, _) in &points {
            if !keep.contains(&(*fi, *ci)) {
                let dir = game_folder.join(name);
                if dir.exists() {
                    let _ = std::fs::remove_dir_all(&dir);
                }
                removed += 1;
            }
        }

        // Rewrite the mapping: kept fulls keep only kept children;
        // unkept fulls (and their whole child chains) are gone.
        let backups: Vec<FullBackup> = std::mem::take(&mut mapping.backups).into();
        for (fi, mut full) in backups.into_iter().enumerate() {
            if keep.contains(&(fi, None)) {
                full.children = full
                    .children
                    .into_iter()
                    .enumerate()
                    .filter(|(ci, _)| keep.contains(&(fi, Some(*ci))))
                    .map(|(_, c)| c)
                    .collect();
                mapping.backups.push_back(full);
            }
        }
        let _ = mapping.save(&Self::mapping_file(&game_folder));
        removed
    }

    /// Compute the effective restore plan for snapshot `target`:
    /// `file -> (info, source folder)`. A full backup contributes all
    /// its files from its own folder; a differential replays its parent
    /// full plus every intervening differential — `Some` entries
    /// override, `None` tombstones delete — so the result is the state
    /// at that point in time. Returns `None` when `target` is unknown.
    fn restore_plan(
        mapping: &IndividualMapping,
        target: &str,
    ) -> Option<(String, BTreeMap<String, (IndividualMappingFile, String)>)> {
        for full in &mapping.backups {
            if full.name == target {
                return Some((
                    full.name.clone(),
                    full.files
                        .iter()
                        .map(|(k, v)| (k.clone(), (v.clone(), full.name.clone())))
                        .collect(),
                ));
            }
            let mut effective: BTreeMap<String, (IndividualMappingFile, String)> = full
                .files
                .iter()
                .map(|(k, v)| (k.clone(), (v.clone(), full.name.clone())))
                .collect();
            for child in &full.children {
                for (k, v) in &child.files {
                    match v {
                        Some(f) => {
                            effective.insert(k.clone(), (f.clone(), child.name.clone()));
                        }
                        None => {
                            effective.remove(k);
                        }
                    }
                }
                if child.name == target {
                    return Some((child.name.clone(), effective));
                }
            }
        }
        None
    }

    /// The newest snapshot overall — the last child of the last full,
    /// or the last full itself.
    fn newest_name(mapping: &IndividualMapping) -> Option<&str> {
        let last = mapping.backups.back()?;
        Some(&last.children.back().map(|c| &c.name).unwrap_or(&last.name))
    }

    /// Restore one game from a SPECIFIC backup name (`backup-<ts>`);
    /// `None` = newest snapshot. Reads `mapping.yaml` and copies each
    /// file from `<game>/<snapshot>/drive-<X>/<path>` back to its
    /// original absolute path, mirroring Ludusavi's restore.
    pub fn restore_game_version(&self, game_name: &str, backup_name: Option<&str>) -> RestoreReport {
        let mut report = RestoreReport {
            game_name: game_name.to_string(),
            backup_name: None,
            files_restored: 0,
            bytes_restored: 0,
            skipped_reason: None,
            errors: vec![],
        };

        let game_folder = self.game_folder(game_name);
        let Some(mapping) = self.load_mapping(game_name) else {
            report.skipped_reason = Some("no backup found".to_string());
            return report;
        };
        let Some(target) = backup_name
            .map(str::to_string)
            .or_else(|| Self::newest_name(&mapping).map(str::to_string))
        else {
            report.skipped_reason = Some("backup has no snapshots".to_string());
            return report;
        };
        let Some((resolved_name, effective)) = Self::restore_plan(&mapping, &target) else {
            report.skipped_reason = Some(format!("backup {target:?} not found"));
            return report;
        };
        report.backup_name = Some(resolved_name);

        // mapping.drives is folder-name -> drive letter ("drive-C" -> "C:");
        // invert it so we can locate each file's archived copy.
        let folder_for: BTreeMap<String, String> = mapping
            .drives
            .iter()
            .map(|(folder, drive)| (drive.clone(), folder.clone()))
            .collect();

        for (original_path, (_info, source_folder)) in &effective {
            let (drive, plain) = split_drive(original_path);
            let Some(drive_folder) = folder_for.get(&drive) else {
                report.errors.push(format!("{original_path}: unknown drive mapping {drive:?}"));
                continue;
            };
            let source = game_folder
                .join(source_folder)
                .join(drive_folder)
                .join(&plain);
            // Rewrite stale known-folder prefixes to their CURRENT
            // location — a file recorded under `~/Documents` must land
            // in `OneDrive/Documents` when that's where Documents now
            // points, or the game never sees it.
            let redirected = crate::paths::redirect_restore_target(original_path);
            let target = Path::new(&redirected).to_path_buf();
            if normalize(&redirected) != normalize(original_path) {
                log::info!(
                    "restore redirect: {original_path} -> {redirected}"
                );
            }

            if !source.is_file() {
                report.errors.push(format!("{original_path}: missing from backup"));
                continue;
            }
            if let Some(parent) = target.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                report.errors.push(format!("{original_path}: {e}"));
                continue;
            }
            match std::fs::copy(&source, &target) {
                Ok(bytes) => {
                    log::info!("restore write: {}", target.display());
                    report.files_restored += 1;
                    report.bytes_restored += bytes;
                }
                Err(e) => {
                    log::error!("restore write failed: {} -> {}: {e}", original_path, target.display());
                    report.errors.push(format!("{original_path}: {e}"));
                }
            }
        }
        report
    }

    /// Whether the local scan is content-identical to ANY recorded
    /// snapshot: every file in some effective restore plan exists
    /// locally with the same hash+size, and the scan holds no extra
    /// files. `std::fs::copy` preserves the source mtime, so a
    /// just-restored file keeps the backup-era date — timestamps alone
    /// can't tell "old data" from "in sync", but hashes can. Checking
    /// every snapshot (not just the newest) means a deliberate older
    /// restore still counts as synchronized.
    pub fn is_synced(&self, game_name: &str, found: &BTreeMap<String, ScannedFile>) -> bool {
        let Some(mapping) = self.load_mapping(game_name) else {
            return false;
        };
        if found.is_empty() {
            return false;
        }
        // Compare in canonical space: a file restored to
        // `OneDrive/Documents` must still match a mapping key recorded
        // under the stale `~/Documents` location, and vice versa.
        // BTreeMap ordering puts the legacy alias before the canonical
        // path, so on collision the canonical-location file wins.
        let found_canonical: BTreeMap<String, &ScannedFile> = found
            .iter()
            .map(|(k, v)| (crate::paths::redirect_restore_target(k), v))
            .collect();
        let matches = |effective: &BTreeMap<String, (IndividualMappingFile, String)>| {
            let effective_canonical: BTreeMap<String, &IndividualMappingFile> = effective
                .iter()
                .map(|(k, (v, _))| (crate::paths::redirect_restore_target(k), v))
                .collect();
            effective_canonical.len() == found_canonical.len()
                && effective_canonical.iter().all(|(path, info)| {
                    found_canonical
                        .get(path)
                        .is_some_and(|f| f.hash == info.hash && f.size == info.size)
                })
        };
        for full in &mapping.backups {
            let mut effective: BTreeMap<String, (IndividualMappingFile, String)> = full
                .files
                .iter()
                .map(|(k, v)| (k.clone(), (v.clone(), full.name.clone())))
                .collect();
            if matches(&effective) {
                return true;
            }
            for child in &full.children {
                for (k, v) in &child.files {
                    match v {
                        Some(f) => {
                            effective.insert(k.clone(), (f.clone(), child.name.clone()));
                        }
                        None => {
                            effective.remove(k);
                        }
                    }
                }
                if matches(&effective) {
                    return true;
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::ScannedFile;

    fn fake_scan(game: &str, files: &[&Path]) -> ScanInfo {
        let mut found = BTreeMap::new();
        for p in files {
            let key = normalize(&p.to_string_lossy());
            found.insert(
                key,
                ScannedFile {
                    size: std::fs::metadata(p).unwrap().len(),
                    hash: "x".to_string(),
                    change: ScanChange::New,
                    mtime: None,
                },
            );
        }
        ScanInfo {
            game_name: game.to_string(),
            found_files: found,
        }
    }

    /// Scan builder with explicit change markers — the writer's
    /// full/diff decision keys off these, so tests set them directly.
    fn scan_marked(game: &str, files: &[(&Path, ScanChange)]) -> ScanInfo {
        let mut found = BTreeMap::new();
        for (p, change) in files {
            let key = normalize(&p.to_string_lossy());
            found.insert(
                key,
                ScannedFile {
                    size: std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
                    hash: "x".to_string(),
                    change: change.clone(),
                    mtime: None,
                },
            );
        }
        ScanInfo {
            game_name: game.to_string(),
            found_files: found,
        }
    }

    fn write_saves(dir: &Path, names: &[&str]) -> Vec<PathBuf> {
        std::fs::create_dir_all(dir).unwrap();
        names
            .iter()
            .map(|n| {
                let p = dir.join(n);
                std::fs::write(&p, b"save-data").unwrap();
                p
            })
            .collect()
    }

    #[test]
    fn partial_change_writes_differential_not_full() {
        let base = std::env::temp_dir().join("gsc-tests").join("diffwrite");
        let _ = std::fs::remove_dir_all(&base);
        let saves = base.join("saves");
        let files = write_saves(&saves, &["a.sav", "b.sav"]);
        let layout = BackupLayout::new(base.join("backup"));
        let game = "DiffGame";

        // First backup — everything New — must be a full.
        let scan = scan_marked(game, &[(&files[0], ScanChange::New), (&files[1], ScanChange::New)]);
        let r1 = layout.back_up_game(&scan, 5);
        assert!(r1.backup_name.is_some());

        // Second — one Same, one Different — must chain a diff holding
        // ONLY the changed file.
        let scan = scan_marked(game, &[(&files[0], ScanChange::Same), (&files[1], ScanChange::Different)]);
        let r2 = layout.back_up_game(&scan, 5);
        assert!(r2.backup_name.is_some());
        assert_eq!(r2.files_copied, 1, "diff copies only the changed file");

        let mapping = layout.load_mapping(game).unwrap();
        assert_eq!(mapping.backups.len(), 1, "no new full for a partial change");
        let diff = mapping.backups[0].children.iter().next().expect("diff child exists");
        assert_eq!(diff.files.len(), 1);
        let changed_key = normalize(&files[1].to_string_lossy());
        assert!(diff.files.contains_key(&changed_key));
        // The diff snapshot folder holds just the one file.
        let diff_dir = base.join("backup").join(game).join(&diff.name);
        let count = std::fs::read_dir(&diff_dir.join("drive-C")).map(|_| {
            fn count_files(d: &Path) -> usize {
                let mut n = 0;
                for e in std::fs::read_dir(d).unwrap().flatten() {
                    if e.path().is_dir() {
                        n += count_files(&e.path());
                    } else {
                        n += 1;
                    }
                }
                n
            }
            count_files(&diff_dir)
        }).unwrap_or(0);
        assert_eq!(count, 1);
    }

    #[test]
    fn all_changed_writes_new_full() {
        let base = std::env::temp_dir().join("gsc-tests").join("allfull");
        let _ = std::fs::remove_dir_all(&base);
        let saves = base.join("saves");
        let files = write_saves(&saves, &["a.sav", "b.sav"]);
        let layout = BackupLayout::new(base.join("backup"));
        let game = "FullGame";

        let scan = scan_marked(game, &[(&files[0], ScanChange::New), (&files[1], ScanChange::New)]);
        layout.back_up_game(&scan, 5);
        // Every file Different — no survivors — forces a new full.
        let scan = scan_marked(game, &[(&files[0], ScanChange::Different), (&files[1], ScanChange::Different)]);
        layout.back_up_game(&scan, 5);

        let mapping = layout.load_mapping(game).unwrap();
        assert_eq!(mapping.backups.len(), 2, "second chain head expected");
        assert!(mapping.backups[0].children.is_empty());
    }

    #[test]
    fn chain_at_budget_forces_full_so_newest_survives() {
        let base = std::env::temp_dir().join("gsc-tests").join("chaincap");
        let _ = std::fs::remove_dir_all(&base);
        let saves = base.join("saves");
        let files = write_saves(&saves, &["a.sav", "b.sav"]);
        let layout = BackupLayout::new(base.join("backup"));
        let game = "CapGame";

        // Budget 2: full + one diff fills the chain; the third backup
        // must be a full or pruning would eat the just-written diff.
        let scan = scan_marked(game, &[(&files[0], ScanChange::New), (&files[1], ScanChange::New)]);
        layout.back_up_game(&scan, 2);
        let scan = scan_marked(game, &[(&files[0], ScanChange::Same), (&files[1], ScanChange::Different)]);
        layout.back_up_game(&scan, 2);
        let scan = scan_marked(game, &[(&files[0], ScanChange::Same), (&files[1], ScanChange::Different)]);
        layout.back_up_game(&scan, 2);

        let mapping = layout.load_mapping(game).unwrap();
        assert_eq!(mapping.backups.len(), 2, "chain cap must force a new full");
        assert_eq!(mapping.backups[0].children.len(), 1);
    }

    #[test]
    fn deletion_is_tombstoned_and_not_skipped() {
        let base = std::env::temp_dir().join("gsc-tests").join("tombstone");
        let _ = std::fs::remove_dir_all(&base);
        let saves = base.join("saves");
        let files = write_saves(&saves, &["a.sav", "b.sav"]);
        let layout = BackupLayout::new(base.join("backup"));
        let game = "TombGame";

        let scan = scan_marked(game, &[(&files[0], ScanChange::New), (&files[1], ScanChange::New)]);
        layout.back_up_game(&scan, 5);

        // b.sav deleted locally, a.sav unchanged — must produce a diff
        // with a None tombstone, and must NOT be skipped as "no changes".
        std::fs::remove_file(&files[1]).unwrap();
        let scan = scan_marked(game, &[(&files[0], ScanChange::Same)]);
        let r = layout.back_up_game(&scan, 5);
        assert!(r.backup_name.is_some(), "deletion alone still backs up: {:?}", r.skipped_reason);

        let mapping = layout.load_mapping(game).unwrap();
        let diff = mapping.backups[0].children.iter().next().expect("tombstone diff exists");
        let deleted_key = normalize(&files[1].to_string_lossy());
        assert_eq!(diff.files.get(&deleted_key), Some(&None), "tombstone recorded");

        // Effective state after replay: the deleted file is gone.
        let effective = mapping.effective_files(&diff.name).unwrap();
        assert!(!effective.contains_key(&deleted_key));
        assert_eq!(effective.len(), 1);
    }

    /// The user's exact scenario: a full followed by chained diffs,
    /// then EVERY local file wiped — restoring the diff must reassemble
    /// all files from their physical snapshot folders, not just the
    /// diff's own contents.
    #[test]
    fn restore_diff_reassembles_full_chain_from_empty_local() {
        let base = std::env::temp_dir().join("gsc-tests").join("chainrestore");
        let _ = std::fs::remove_dir_all(&base);
        let saves = base.join("saves");
        std::fs::create_dir_all(&saves).unwrap();
        let fa = saves.join("a.sav");
        let fb = saves.join("b.sav");
        std::fs::write(&fa, b"alpha-v1").unwrap();
        std::fs::write(&fb, b"beta-v1").unwrap();
        let layout = BackupLayout::new(base.join("backup"));
        let game = "ChainGame";

        // v1: full backup of both files.
        let scan = scan_marked(game, &[(&fa, ScanChange::New), (&fb, ScanChange::New)]);
        layout.back_up_game(&scan, 5);

        // v2: only b changes -> diff.
        std::fs::write(&fb, b"beta-v2").unwrap();
        let scan = scan_marked(game, &[(&fa, ScanChange::Same), (&fb, ScanChange::Different)]);
        layout.back_up_game(&scan, 5);

        let mapping = layout.load_mapping(game).unwrap();
        let diff_name = mapping.backups[0].children[0].name.clone();

        // Wipe EVERYTHING local, then restore the diff.
        std::fs::remove_file(&fa).unwrap();
        std::fs::remove_file(&fb).unwrap();
        let report = layout.restore_game_version(game, Some(&diff_name));

        assert_eq!(report.errors, Vec::<String>::new(), "clean restore: {:?}", report.errors);
        assert_eq!(report.files_restored, 2, "both files come back");
        // a.sav is the full's copy (v1 bytes), b.sav the diff's (v2).
        assert_eq!(std::fs::read(&fa).unwrap(), b"alpha-v1");
        assert_eq!(std::fs::read(&fb).unwrap(), b"beta-v2");
    }

    /// Tombstones must hold at restore: a file deleted in the target
    /// diff does NOT come back, even though the full still archives it.
    #[test]
    fn restore_diff_respects_tombstones() {
        let base = std::env::temp_dir().join("gsc-tests").join("tombrestore");
        let _ = std::fs::remove_dir_all(&base);
        let saves = base.join("saves");
        let files = write_saves(&saves, &["a.sav", "b.sav"]);
        let layout = BackupLayout::new(base.join("backup"));
        let game = "TombRestoreGame";

        let scan = scan_marked(game, &[(&files[0], ScanChange::New), (&files[1], ScanChange::New)]);
        layout.back_up_game(&scan, 5);

        // Delete b locally -> tombstone diff.
        std::fs::remove_file(&files[1]).unwrap();
        let scan = scan_marked(game, &[(&files[0], ScanChange::Same)]);
        layout.back_up_game(&scan, 5);

        let mapping = layout.load_mapping(game).unwrap();
        let diff_name = mapping.backups[0].children[0].name.clone();

        // Restore the diff from empty local: a returns, b stays absent.
        std::fs::remove_file(&files[0]).unwrap();
        let report = layout.restore_game_version(game, Some(&diff_name));
        assert_eq!(report.files_restored, 1);
        assert!(files[0].is_file());
        assert!(!files[1].exists(), "tombstoned file must not be restored");
    }

    /// `None` target = newest snapshot — which after chained backups
    /// IS the diff; the default restore path must resolve it.
    #[test]
    fn restore_default_target_is_newest_diff() {
        let base = std::env::temp_dir().join("gsc-tests").join("newestdiff");
        let _ = std::fs::remove_dir_all(&base);
        let saves = base.join("saves");
        std::fs::create_dir_all(&saves).unwrap();
        let fa = saves.join("a.sav");
        std::fs::write(&fa, b"v1").unwrap();
        let fb = saves.join("b.sav");
        std::fs::write(&fb, b"v1").unwrap();
        let layout = BackupLayout::new(base.join("backup"));
        let game = "NewestGame";

        let scan = scan_marked(game, &[(&fa, ScanChange::New), (&fb, ScanChange::New)]);
        layout.back_up_game(&scan, 5);
        std::fs::write(&fb, b"v2").unwrap();
        let scan = scan_marked(game, &[(&fa, ScanChange::Same), (&fb, ScanChange::Different)]);
        layout.back_up_game(&scan, 5);

        std::fs::remove_file(&fa).unwrap();
        std::fs::remove_file(&fb).unwrap();
        let report = layout.restore_game_version(game, None);
        assert_eq!(report.files_restored, 2, "newest (a diff) restores fully");
        assert_eq!(std::fs::read(&fb).unwrap(), b"v2");
    }

    #[test]
    fn restore_puts_files_back_at_original_paths() {
        let base = std::env::temp_dir().join("gsc-tests").join("restore");
        let _ = std::fs::remove_dir_all(&base);
        let saves = base.join("saves");
        std::fs::create_dir_all(&saves).unwrap();
        let file_a = saves.join("slot1.sav");
        let file_b = saves.join("profile.dat");
        std::fs::write(&file_a, b"original-a").unwrap();
        std::fs::write(&file_b, b"original-b").unwrap();

        let layout = BackupLayout::new(base.join("backups"));
        std::fs::create_dir_all(&layout.base).unwrap();
        let report = layout.back_up_game(&fake_scan("Restore Game", &[&file_a, &file_b]), 5);
        assert_eq!(report.files_copied, 2);

        // Destroy the originals.
        std::fs::write(&file_a, b"corrupted").unwrap();
        std::fs::remove_file(&file_b).unwrap();

        let restored = layout.restore_game_version("Restore Game", None);
        assert!(restored.backup_name.is_some());
        assert_eq!(restored.files_restored, 2);
        assert!(restored.errors.is_empty());
        assert_eq!(std::fs::read(&file_a).unwrap(), b"original-a");
        assert_eq!(std::fs::read(&file_b).unwrap(), b"original-b");

        // A game with no backup is skipped cleanly.
        let none = layout.restore_game_version("Never Backed Up", None);
        assert!(none.backup_name.is_none());
        assert_eq!(none.skipped_reason.as_deref(), Some("no backup found"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn backup_history_lists_full_and_differential() {
        let base = std::env::temp_dir().join("gsc-tests").join("history");
        let _ = std::fs::remove_dir_all(&base);
        let game_dir = base.join("SomeGame");
        std::fs::create_dir_all(&game_dir).unwrap();
        // Ludusavi schema: differentials nest under their full backup,
        // and a null file entry is an exclusion tombstone.
        std::fs::write(
            game_dir.join("mapping.yaml"),
            r#"---
name: SomeGame
drives: {}
backups:
  - name: backup-20240101T000000Z
    when: 2024-01-01T00:00:00Z
    os: windows
    files:
      "C:/Saves/a.sav": { hash: h1, size: 100 }
      "C:/Saves/b.sav": { hash: h2, size: 200 }
    children:
      - name: backup-20240102T000000Z
        when: 2024-01-02T00:00:00Z
        os: windows
        files:
          "C:/Saves/a.sav": { hash: h3, size: 150 }
          "C:/Saves/b.sav": ~
  - name: backup-20240103T000000Z
    when: 2024-01-03T00:00:00Z
    os: windows
    files:
      "C:/Saves/a.sav": { hash: h4, size: 120 }
"#,
        )
        .unwrap();

        let rows = BackupLayout::new(base.clone()).backup_history("SomeGame");
        assert_eq!(rows.len(), 3);
        // Newest first.
        assert_eq!(rows[0].when.to_rfc3339(), "2024-01-03T00:00:00+00:00");
        assert!(!rows[0].differential);
        assert_eq!((rows[0].files, rows[0].size), (1, 120));
        // The differential child: tombstones don't count as files.
        assert!(rows[1].differential);
        assert_eq!(rows[1].when.to_rfc3339(), "2024-01-02T00:00:00+00:00");
        assert_eq!((rows[1].files, rows[1].size), (1, 150));
        // The original full, with its children preserved.
        assert!(!rows[2].differential);
        assert_eq!((rows[2].files, rows[2].size), (2, 300));

        // Round-trip: children + unknown fields must survive
        // deserialize -> serialize, not be dropped silently.
        let mapping = BackupLayout::new(base.clone()).load_mapping("SomeGame").unwrap();
        let yaml = serde_yaml::to_string(&mapping).unwrap();
        let reparsed: IndividualMapping = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(reparsed.backups[0].children.len(), 1);
        assert_eq!(reparsed.backups[0].children[0].files["C:/Saves/b.sav"], None);

        assert!(BackupLayout::new(base.clone()).backup_history("NoGame").is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_specific_version_replays_chain() {
        let base = std::env::temp_dir().join("gsc-tests").join("versions");
        let _ = std::fs::remove_dir_all(&base);
        let saves = base.join("saves");
        std::fs::create_dir_all(&saves).unwrap();
        let save_dir = normalize(&saves.to_string_lossy());
        let game_dir = base.join("VerGame");
        // Backed-up files live at `drive-<X>/<path-after-drive>` — the
        // full path mirrors under the drive folder.
        let plain_dir = split_drive(&save_dir).1;
        // Filesystem: full holds a(v1)+b; diff holds a(v2)+c, and a
        // tombstone on b.
        let full_dir = game_dir.join("backup-20240101T000000Z");
        let diff_dir = game_dir.join("backup-20240102T000000Z");
        std::fs::create_dir_all(full_dir.join(format!("drive-C/{plain_dir}"))).unwrap();
        std::fs::create_dir_all(diff_dir.join(format!("drive-C/{plain_dir}"))).unwrap();
        std::fs::write(full_dir.join(format!("drive-C/{plain_dir}/a.sav")), b"a-v1").unwrap();
        std::fs::write(full_dir.join(format!("drive-C/{plain_dir}/b.sav")), b"b-v1").unwrap();
        std::fs::write(diff_dir.join(format!("drive-C/{plain_dir}/a.sav")), b"a-v2").unwrap();
        std::fs::write(diff_dir.join(format!("drive-C/{plain_dir}/c.sav")), b"c-v2").unwrap();
        std::fs::write(
            game_dir.join("mapping.yaml"),
            format!(
                r#"---
name: VerGame
drives:
  drive-C: "C:"
backups:
  - name: backup-20240101T000000Z
    when: 2024-01-01T00:00:00Z
    files:
      "{save_dir}/a.sav": {{ hash: h1, size: 4 }}
      "{save_dir}/b.sav": {{ hash: h2, size: 4 }}
    children:
      - name: backup-20240102T000000Z
        when: 2024-01-02T00:00:00Z
        files:
          "{save_dir}/a.sav": {{ hash: h3, size: 4 }}
          "{save_dir}/b.sav": ~
          "{save_dir}/c.sav": {{ hash: h4, size: 4 }}
"#
            ),
        )
        .unwrap();

        let layout = BackupLayout::new(base.clone());

        // Newest overall = the differential child.
        let r = layout.restore_game_version("VerGame", None);
        assert_eq!(r.backup_name.as_deref(), Some("backup-20240102T000000Z"));
        assert_eq!(std::fs::read(saves.join("a.sav")).unwrap(), b"a-v2");
        assert_eq!(std::fs::read(saves.join("c.sav")).unwrap(), b"c-v2");
        // Tombstoned file is not part of the diff snapshot — untouched.
        assert!(!saves.join("b.sav").exists());

        // Choosing the FULL backup restores the older state: a-v1 + b.
        std::fs::remove_file(saves.join("a.sav")).unwrap();
        std::fs::remove_file(saves.join("c.sav")).unwrap();
        let r = layout.restore_game_version("VerGame", Some("backup-20240101T000000Z"));
        assert_eq!(r.backup_name.as_deref(), Some("backup-20240101T000000Z"));
        assert_eq!(std::fs::read(saves.join("a.sav")).unwrap(), b"a-v1");
        assert_eq!(std::fs::read(saves.join("b.sav")).unwrap(), b"b-v1");

        // Unknown version name → clean skip, no panic, no writes.
        let r = layout.restore_game_version("VerGame", Some("backup-999"));
        assert!(r.backup_name.is_none());
        assert_eq!(r.skipped_reason.as_deref(), Some("backup \"backup-999\" not found"));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `is_synced` compares the local scan against every snapshot's
    /// effective plan — hashes, not mtimes. Restored files keep their
    /// original timestamps, so a correct restore still shows an old
    /// "local save" date; this is the check that catches that.
    #[test]
    fn is_synced_compares_hashes_against_newest_snapshot() {
        let base = std::env::temp_dir().join("gsc-tests").join("synced");
        let _ = std::fs::remove_dir_all(&base);
        let game_dir = base.join("SyncGame");
        std::fs::create_dir_all(&game_dir).unwrap();
        std::fs::write(
            game_dir.join("mapping.yaml"),
            r#"---
name: SyncGame
drives: {}
backups:
  - name: backup-20240101T000000Z
    when: 2024-01-01T00:00:00Z
    files:
      "C:/Saves/a.sav": { hash: h1, size: 100 }
      "C:/Saves/b.sav": { hash: h2, size: 200 }
    children:
      - name: backup-20240102T000000Z
        when: 2024-01-02T00:00:00Z
        files:
          "C:/Saves/a.sav": { hash: h3, size: 150 }
          "C:/Saves/b.sav": ~
"#,
        )
        .unwrap();
        let layout = BackupLayout::new(base.clone());
        let file = |hash: &str, size: u64| ScannedFile {
            size,
            hash: hash.to_string(),
            change: ScanChange::Same,
            mtime: None,
        };
        let scan = |files: &[(&str, &str, u64)]| {
            files
                .iter()
                .map(|(p, h, s)| (p.to_string(), file(h, *s)))
                .collect::<BTreeMap<_, _>>()
        };

        // Newest = the differential: a@h3 only (b tombstoned).
        assert!(layout.is_synced("SyncGame", &scan(&[("C:/Saves/a.sav", "h3", 150)])));
        // The tombstoned file still being there → not synced.
        assert!(!layout.is_synced(
            "SyncGame",
            &scan(&[("C:/Saves/a.sav", "h3", 150), ("C:/Saves/b.sav", "h2", 200)])
        ));
        // The full backup's state IS a recorded snapshot — restoring an
        // older version still counts as synchronized.
        assert!(layout.is_synced(
            "SyncGame",
            &scan(&[("C:/Saves/a.sav", "h1", 100), ("C:/Saves/b.sav", "h2", 200)])
        ));
        // Changed hash, missing file, extra file, empty scan → false.
        assert!(!layout.is_synced("SyncGame", &scan(&[("C:/Saves/a.sav", "hx", 150)])));
        assert!(!layout.is_synced("SyncGame", &scan(&[])));
        // No backup at all → false.
        assert!(!layout.is_synced("NoGame", &scan(&[("C:/a", "h", 1)])));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// `newest_snapshot`/`newest_effective_files` must see DIFFERENTIAL
    /// children, not just the last full — otherwise restorable dates go
    /// stale and diff-covered files read as perpetually "changed".
    #[test]
    fn newest_snapshot_includes_differentials() {
        let base = std::env::temp_dir().join("gsc-tests").join("newest");
        let _ = std::fs::remove_dir_all(&base);
        let game_dir = base.join("DiffGame");
        std::fs::create_dir_all(&game_dir).unwrap();
        std::fs::write(
            game_dir.join("mapping.yaml"),
            r#"---
name: DiffGame
drives: {}
backups:
  - name: backup-20240101T000000Z
    when: 2024-01-01T00:00:00Z
    files:
      "C:/Saves/a.sav": { hash: h1, size: 100 }
      "C:/Saves/b.sav": { hash: h2, size: 200 }
    children:
      - name: backup-20240102T000000Z
        when: 2024-01-02T00:00:00Z
        files:
          "C:/Saves/a.sav": { hash: h3, size: 150 }
          "C:/Saves/c.sav": { hash: h9, size: 50 }
          "C:/Saves/b.sav": ~
"#,
        )
        .unwrap();

        let layout = BackupLayout::new(base.clone());
        // restorable_games reports the DIFF's timestamp, not the full's.
        let games = layout.restorable_games();
        assert_eq!(games.len(), 1);
        assert_eq!(
            games[0].1.to_rfc3339(),
            "2024-01-02T00:00:00+00:00",
            "restorable date must be the newest DIFF, not its parent full"
        );

        let mapping = layout.load_mapping("DiffGame").unwrap();
        let (name, when) = mapping.newest_snapshot().unwrap();
        assert_eq!(name, "backup-20240102T000000Z");
        assert_eq!(when.to_rfc3339(), "2024-01-02T00:00:00+00:00");

        // Effective files = full replayed through the diff: a@h3, c@h9,
        // b tombstoned out.
        let files = mapping.newest_effective_files().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files["C:/Saves/a.sav"].hash, "h3");
        assert_eq!(files["C:/Saves/c.sav"].hash, "h9");
        assert!(!files.contains_key("C:/Saves/b.sav"));

        // An explicit older target resolves to its own state.
        let files = mapping.effective_files("backup-20240101T000000Z").unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files["C:/Saves/a.sav"].hash, "h1");
        assert!(files.contains_key("C:/Saves/b.sav"));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Total-retention pruning: exactly N restorable points, newest
    /// first, never orphaning a differential — keeping a diff pulls in
    /// its parent full and earlier siblings.
    #[test]
    fn enforce_total_retention_counts_all_snapshots_preserves_chains() {
        let base = std::env::temp_dir().join("gsc-tests").join("retention");
        let _ = std::fs::remove_dir_all(&base);
        let game_dir = base.join("RetGame");
        std::fs::create_dir_all(&game_dir).unwrap();
        // 6 points: F1 + d1 + d2 + d3 | F2 | F3
        std::fs::write(
            game_dir.join("mapping.yaml"),
            r#"---
name: RetGame
drives: {}
backups:
  - name: backup-20240101T000000Z
    when: 2024-01-01T00:00:00Z
    files: { "C:/a": { hash: h, size: 1 } }
    children:
      - name: backup-20240102T000000Z
        when: 2024-01-02T00:00:00Z
        files: { "C:/a": { hash: h, size: 1 } }
      - name: backup-20240103T000000Z
        when: 2024-01-03T00:00:00Z
        files: { "C:/a": { hash: h, size: 1 } }
      - name: backup-20240104T000000Z
        when: 2024-01-04T00:00:00Z
        files: { "C:/a": { hash: h, size: 1 } }
  - name: backup-20240105T000000Z
    when: 2024-01-05T00:00:00Z
    files: { "C:/a": { hash: h, size: 1 } }
  - name: backup-20240106T000000Z
    when: 2024-01-06T00:00:00Z
    files: { "C:/a": { hash: h, size: 1 } }
"#,
        )
        .unwrap();
        // On-disk snapshot folders that pruning must remove too.
        for d in [
            "backup-20240101T000000Z", "backup-20240102T000000Z",
            "backup-20240103T000000Z", "backup-20240104T000000Z",
            "backup-20240105T000000Z", "backup-20240106T000000Z",
        ] {
            std::fs::create_dir_all(game_dir.join(d)).unwrap();
        }
        let layout = BackupLayout::new(base.clone());

        // N=4: F3+F2 kept; d3/d2's ancestors (F1+d1+d2) cost too much
        // so they drop; d1 fits with F1 — exactly 4 restorable points.
        assert_eq!(layout.enforce_total_retention("RetGame", 4), 2);
        let kept = layout.load_mapping("RetGame").unwrap();
        let kept_names: Vec<String> = kept
            .backups
            .iter()
            .flat_map(|f| {
                std::iter::once(f.name.clone())
                    .chain(f.children.iter().map(|c| c.name.clone()))
            })
            .collect();
        assert_eq!(
            kept_names,
            vec![
                "backup-20240101T000000Z", // full — needed by d1
                "backup-20240102T000000Z", // d1 — kept, chain intact
                "backup-20240105T000000Z", // F2
                "backup-20240106T000000Z", // F3
            ]
        );
        assert!(game_dir.join("backup-20240103T000000Z").is_dir() == false);
        assert!(game_dir.join("backup-20240104T000000Z").is_dir() == false);
        assert!(game_dir.join("backup-20240101T000000Z").is_dir());
        assert!(game_dir.join("backup-20240102T000000Z").is_dir());

        // N=1 on the remaining {F1,d1,F2,F3}: only F3 survives — a
        // diff's whole chain can't fit, and the orphaned F1+d1 go too.
        assert_eq!(layout.enforce_total_retention("RetGame", 1), 3);
        let kept = layout.load_mapping("RetGame").unwrap();
        assert_eq!(kept.backups.len(), 1);
        assert_eq!(kept.backups[0].name, "backup-20240106T000000Z");
        assert!(kept.backups[0].children.is_empty());
        assert!(game_dir.join("backup-20240101T000000Z").is_dir() == false);
        assert!(game_dir.join("backup-20240102T000000Z").is_dir() == false);

        // Already within budget → no-op.
        assert_eq!(layout.enforce_total_retention("RetGame", 1), 0);

        let _ = std::fs::remove_dir_all(&base);
    }
}
