//! Daily cleanup of leftover OpenList download temp directories.
//!
//! Downloads land in `<download_path>/.oani-download-tmp/<task_id>/`. After a
//! successful move the task directory is removed, but the parent folder is
//! left behind, and failed or interrupted tasks can leave orphaned children.
//! This job deletes only inactive, aged entries and removes the parent folder
//! when it is empty and no download is still running.

use std::{collections::HashSet, path::Path};

use chrono::{DateTime, Duration, NaiveDateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use toml_edit::{DocumentMut, Item};

use crate::{
    config_store::{ConfigDocumentStore, ConfigStoreError},
    openlist::{OpenListClient, OpenListFile},
    storage::{LegacyDbPaths, LegacyTaskMementoStore},
};

pub const TEMP_DIRECTORY_NAME: &str = ".oani-download-tmp";

const DEFAULT_CHECK_TIME: &str = "03:18";
const DEFAULT_MIN_AGE_HOURS: i64 = 24;
const TERMINAL_TASK_STATES: [&str; 3] = ["completed", "failed", "cancelled"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TempCleanupSettings {
    pub enabled: bool,
    pub check_time: String,
    pub min_age_hours: i64,
    pub openlist_url: String,
    pub openlist_token: String,
    pub download_path: String,
}

#[derive(Clone, Debug, Default)]
pub struct CheckOptions {
    pub dry_run: bool,
    /// When true, a disabled feature returns immediately without listing
    /// OpenList. The daily scheduler sets this; a manual UI trigger does not.
    pub require_enabled: bool,
    /// Override "now" in tests. Production uses UTC wall clock.
    pub now: Option<DateTime<Utc>>,
    /// In-memory download workers that may not yet be visible as terminal
    /// mementos. These task IDs are never deleted.
    pub active_worker_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct TempCleanupEntryResult {
    pub name: String,
    pub action: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct TempCleanupReport {
    pub success: bool,
    pub skipped: bool,
    pub dry_run: bool,
    pub missing_root: bool,
    pub would_remove_root: bool,
    pub removed_root: bool,
    pub removed: Vec<String>,
    pub results: Vec<TempCleanupEntryResult>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckTime {
    pub hour: u32,
    pub minute: u32,
}

pub fn parse_check_time(value: &str) -> Option<CheckTime> {
    let value = value.trim();
    let (hour, minute) = value.split_once(':')?;
    if hour.is_empty() || minute.len() != 2 || hour.len() > 2 {
        return None;
    }
    let hour = hour.parse::<u32>().ok()?;
    let minute = minute.parse::<u32>().ok()?;
    (hour < 24 && minute < 60).then_some(CheckTime { hour, minute })
}

pub fn default_check_time() -> &'static str {
    DEFAULT_CHECK_TIME
}

pub fn default_min_age_hours() -> i64 {
    DEFAULT_MIN_AGE_HOURS
}

pub fn load_settings(path: &Path) -> Result<TempCleanupSettings, ConfigStoreError> {
    let source = std::fs::read_to_string(path)?;
    let document = source
        .parse::<DocumentMut>()
        .map_err(crate::config::ConfigError::from)?;
    Ok(settings_from_document(&document))
}

pub fn settings_from_document(document: &DocumentMut) -> TempCleanupSettings {
    let text = |section: &str, key: &str, default: &str| {
        document
            .get(section)
            .and_then(Item::as_table)
            .and_then(|table| table.get(key))
            .and_then(Item::as_str)
            .unwrap_or(default)
            .to_string()
    };
    let boolean = |section: &str, key: &str, default: bool| {
        document
            .get(section)
            .and_then(Item::as_table)
            .and_then(|table| table.get(key))
            .and_then(Item::as_bool)
            .unwrap_or(default)
    };
    let integer = |section: &str, key: &str, default: i64| {
        document
            .get(section)
            .and_then(Item::as_table)
            .and_then(|table| table.get(key))
            .and_then(Item::as_integer)
            .unwrap_or(default)
    };
    let check_time = text("temp_cleanup", "check_time", DEFAULT_CHECK_TIME);
    let check_time = if parse_check_time(&check_time).is_some() {
        check_time
    } else {
        DEFAULT_CHECK_TIME.to_string()
    };
    let min_age_hours = integer("temp_cleanup", "min_age_hours", DEFAULT_MIN_AGE_HOURS);
    let min_age_hours = if (0..=8_760).contains(&min_age_hours) {
        min_age_hours
    } else {
        DEFAULT_MIN_AGE_HOURS
    };
    TempCleanupSettings {
        enabled: boolean("temp_cleanup", "enabled", true),
        check_time,
        min_age_hours,
        openlist_url: text("openlist", "url", "http://localhost:5244"),
        openlist_token: text("openlist", "token", ""),
        download_path: text("openlist", "download_path", "/"),
    }
}

pub fn local_today() -> chrono::NaiveDate {
    crate::season_completion::local_today()
}

pub fn local_hour_minute() -> (u32, u32) {
    crate::season_completion::local_hour_minute()
}

pub async fn run_cleanup(
    config: &ConfigDocumentStore,
    databases: &LegacyDbPaths,
    options: CheckOptions,
) -> Result<TempCleanupReport, String> {
    let settings = load_settings(config.path()).map_err(|_| "configuration is unavailable")?;
    if options.require_enabled && !settings.enabled {
        crate::runtime::record(
            "INFO",
            "Temp download cleanup skipped because the feature is disabled",
        );
        return Ok(empty_report(true, options.dry_run, false));
    }

    let snapshot = load_protection_snapshot(databases, &options.active_worker_ids)?;
    let client = OpenListClient::new(&settings.openlist_url, &settings.openlist_token)
        .map_err(|_| "OpenList client could not be created".to_string())?;
    let temp_root = temp_root_path(&settings.download_path);
    let listing = match client.list_directory(&temp_root).await {
        Ok(listing) => listing,
        Err(_) => {
            return Err(format!(
                "could not list OpenList temp directory {temp_root}"
            ));
        }
    };
    let Some(entries) = listing else {
        crate::runtime::record(
            "INFO",
            &format!("Temp download cleanup found no directory at {temp_root}"),
        );
        return Ok(empty_report(false, options.dry_run, true));
    };

    let now = options.now.unwrap_or_else(Utc::now);
    let min_age = Duration::hours(settings.min_age_hours);
    let mut report = TempCleanupReport {
        success: true,
        skipped: false,
        dry_run: options.dry_run,
        missing_root: false,
        would_remove_root: false,
        removed_root: false,
        removed: Vec::new(),
        results: Vec::new(),
    };
    let mut remaining = 0usize;

    for entry in &entries {
        let decision = evaluate_entry(entry, &snapshot, now, min_age, settings.min_age_hours);
        match decision {
            EntryDecision::Skip { reason, warning } => {
                remaining += 1;
                crate::runtime::record(
                    if warning { "WARNING" } else { "INFO" },
                    &format!("Temp download cleanup skipped {}: {reason}", entry.name),
                );
                report.results.push(TempCleanupEntryResult {
                    name: entry.name.clone(),
                    action: "skipped".to_string(),
                    reason,
                });
            }
            EntryDecision::Remove { reason } => {
                if options.dry_run {
                    crate::runtime::record(
                        "INFO",
                        &format!(
                            "Temp download cleanup dry-run would remove {}: {reason}",
                            entry.name
                        ),
                    );
                    report.results.push(TempCleanupEntryResult {
                        name: entry.name.clone(),
                        action: "would_remove".to_string(),
                        reason,
                    });
                } else {
                    match client
                        .remove_path(&temp_root, std::slice::from_ref(&entry.name))
                        .await
                    {
                        Ok(true) => {
                            crate::runtime::record(
                                "INFO",
                                &format!("Temp download cleanup removed {}: {reason}", entry.name),
                            );
                            report.removed.push(entry.name.clone());
                            report.results.push(TempCleanupEntryResult {
                                name: entry.name.clone(),
                                action: "removed".to_string(),
                                reason,
                            });
                        }
                        _ => {
                            remaining += 1;
                            report.success = false;
                            let reason = "OpenList rejected the remove request".to_string();
                            crate::runtime::record(
                                "ERROR",
                                &format!(
                                    "Temp download cleanup failed to remove {}: {reason}",
                                    entry.name
                                ),
                            );
                            report.results.push(TempCleanupEntryResult {
                                name: entry.name.clone(),
                                action: "error".to_string(),
                                reason,
                            });
                        }
                    }
                }
            }
        }
    }

    let remaining_after = if options.dry_run {
        remaining
    } else {
        match client.list_directory(&temp_root).await {
            Ok(Some(leftover)) => leftover.len(),
            Ok(None) => 0,
            Err(_) => {
                report.success = false;
                remaining.max(1)
            }
        }
    };
    let active_now = load_protection_snapshot(databases, &options.active_worker_ids)
        .map(|snapshot| snapshot.has_active_work())
        .unwrap_or(true);
    if remaining_after == 0 && !active_now {
        if options.dry_run {
            report.would_remove_root = true;
            crate::runtime::record(
                "INFO",
                &format!("Temp download cleanup dry-run would remove empty {temp_root}"),
            );
        } else {
            let parent = parent_directory(&settings.download_path);
            match client
                .remove_path(&parent, &[TEMP_DIRECTORY_NAME.to_string()])
                .await
            {
                Ok(true) => {
                    report.removed_root = true;
                    crate::runtime::record(
                        "INFO",
                        &format!("Temp download cleanup removed empty {temp_root}"),
                    );
                }
                _ => {
                    report.success = false;
                    crate::runtime::record(
                        "ERROR",
                        &format!("Temp download cleanup could not remove empty {temp_root}"),
                    );
                }
            }
        }
    }

    crate::runtime::record(
        "INFO",
        &format!(
            "Temp download cleanup finished: {} removed, {} remaining{}{}",
            report.removed.len()
                + report
                    .results
                    .iter()
                    .filter(|item| item.action == "would_remove")
                    .count(),
            remaining_after,
            if report.removed_root || report.would_remove_root {
                ", empty parent eligible"
            } else {
                ""
            },
            if options.dry_run { " (dry-run)" } else { "" }
        ),
    );
    Ok(report)
}

fn empty_report(skipped: bool, dry_run: bool, missing_root: bool) -> TempCleanupReport {
    TempCleanupReport {
        success: true,
        skipped,
        dry_run,
        missing_root,
        would_remove_root: false,
        removed_root: false,
        removed: Vec::new(),
        results: Vec::new(),
    }
}

enum EntryDecision {
    Skip { reason: String, warning: bool },
    Remove { reason: String },
}

#[derive(Clone, Debug)]
struct TaskSnapshot {
    task_id: String,
    state: String,
    updated_at: String,
    created_at: String,
    temp_path: String,
    downloaded_directory_path: String,
}

#[derive(Clone, Debug, Default)]
struct ProtectionSnapshot {
    tasks: Vec<TaskSnapshot>,
    active_task_ids: HashSet<String>,
    reserved_task_ids: HashSet<String>,
    worker_ids: HashSet<String>,
}

impl ProtectionSnapshot {
    fn has_active_work(&self) -> bool {
        !self.active_task_ids.is_empty()
            || !self.reserved_task_ids.is_empty()
            || !self.worker_ids.is_empty()
    }

    fn matching_task(&self, name: &str) -> Option<&TaskSnapshot> {
        self.tasks.iter().find(|task| task_owns_entry(task, name))
    }

    fn is_protected(&self, name: &str) -> Option<String> {
        if self.worker_ids.contains(name) {
            return Some("download worker is still running for this task".to_string());
        }
        if self.reserved_task_ids.contains(name) {
            return Some("download reservation is still active for this task".to_string());
        }
        if self.active_task_ids.contains(name) {
            return Some("download task is still active or in progress".to_string());
        }
        if let Some(task) = self.matching_task(name) {
            if self.worker_ids.contains(&task.task_id) {
                return Some("download worker is still running for this task".to_string());
            }
            if self.reserved_task_ids.contains(&task.task_id) {
                return Some("download reservation is still active for this task".to_string());
            }
            if self.active_task_ids.contains(&task.task_id) {
                return Some("download task is still active or in progress".to_string());
            }
        }
        None
    }
}

fn load_protection_snapshot(
    databases: &LegacyDbPaths,
    worker_ids: &[String],
) -> Result<ProtectionSnapshot, String> {
    let mut snapshot = ProtectionSnapshot {
        worker_ids: worker_ids.iter().cloned().collect(),
        ..ProtectionSnapshot::default()
    };
    if !databases.task_mementos_db.exists() {
        return Ok(snapshot);
    }
    let store = LegacyTaskMementoStore::new(&databases.task_mementos_db);
    let records = store
        .load_all()
        .map_err(|_| "could not read download tasks".to_string())?;
    let reserved = store
        .load_active_reservation_task_ids()
        .map_err(|_| "could not read download reservations".to_string())?;
    snapshot.reserved_task_ids = reserved.into_iter().collect();
    for record in records {
        let payload: Value = serde_json::from_str(&record.payload_json).unwrap_or(Value::Null);
        let temp_path = payload
            .pointer("/downloader/payload/temp_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let downloaded_directory_path = payload
            .pointer("/pipeline/downloaded_directory_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let created_at = payload
            .get("created_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if !TERMINAL_TASK_STATES.contains(&record.state.as_str()) {
            snapshot.active_task_ids.insert(record.task_id.clone());
        }
        snapshot.tasks.push(TaskSnapshot {
            task_id: record.task_id,
            state: record.state,
            updated_at: record.updated_at,
            created_at,
            temp_path,
            downloaded_directory_path,
        });
    }
    Ok(snapshot)
}

fn evaluate_entry(
    entry: &OpenListFile,
    snapshot: &ProtectionSnapshot,
    now: DateTime<Utc>,
    min_age: Duration,
    min_age_hours: i64,
) -> EntryDecision {
    if !safe_entry_name(&entry.name) {
        return skip(
            "entry name is not a single safe path component; skipped conservatively",
            true,
        );
    }
    if let Some(reason) = snapshot.is_protected(&entry.name) {
        return skip(&reason, false);
    }

    let matched = snapshot.matching_task(&entry.name);
    let mut timestamps = Vec::new();
    if let Some(modified) = entry.modified.as_deref().and_then(parse_timestamp) {
        timestamps.push(modified);
    }
    if let Some(created) = entry.created.as_deref().and_then(parse_timestamp) {
        timestamps.push(created);
    }
    if let Some(task) = matched {
        if let Some(updated) = parse_timestamp(&task.updated_at) {
            timestamps.push(updated);
        }
        if let Some(created) = parse_timestamp(&task.created_at) {
            timestamps.push(created);
        }
    }
    let Some(newest) = timestamps.into_iter().max() else {
        let reason = if matched.is_some() {
            "could not determine the age of this leftover task directory"
        } else {
            "unknown temp entry has no parseable modified timestamp"
        };
        return skip(reason, true);
    };
    let age = now.signed_duration_since(newest);
    if age < min_age {
        return skip(
            &format!("entry is younger than min_age_hours={min_age_hours}"),
            false,
        );
    }
    let kind = match matched {
        Some(task) => format!("inactive {} task leftover", task.state),
        None => "orphaned temp entry".to_string(),
    };
    EntryDecision::Remove {
        reason: format!("{kind} is at least {min_age_hours} hour(s) old"),
    }
}

fn skip(reason: &str, warning: bool) -> EntryDecision {
    EntryDecision::Skip {
        reason: reason.to_string(),
        warning,
    }
}

fn task_owns_entry(task: &TaskSnapshot, name: &str) -> bool {
    task.task_id == name
        || last_component(&task.temp_path) == Some(name)
        || last_component(&task.downloaded_directory_path) == Some(name)
}

fn last_component(path: &str) -> Option<&str> {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|value| !value.is_empty())
}

fn safe_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

pub fn temp_root_path(download_path: &str) -> String {
    join_openlist_path(download_path, TEMP_DIRECTORY_NAME)
}

fn parent_directory(download_path: &str) -> String {
    let trimmed = download_path.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

fn join_openlist_path(root: &str, child: &str) -> String {
    let root = parent_directory(root);
    if root == "/" {
        format!("/{child}")
    } else {
        format!("{root}/{child}")
    }
}

pub fn parse_timestamp(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, format) {
            return Some(naive.and_utc());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use toml_edit::DocumentMut;

    #[test]
    fn parse_check_time_accepts_hh_mm_and_rejects_invalid_values() {
        assert_eq!(
            parse_check_time("03:18"),
            Some(CheckTime {
                hour: 3,
                minute: 18
            })
        );
        assert_eq!(
            parse_check_time("3:18"),
            Some(CheckTime {
                hour: 3,
                minute: 18
            })
        );
        assert!(parse_check_time("24:00").is_none());
        assert!(parse_check_time("03:60").is_none());
        assert!(parse_check_time("0318").is_none());
    }

    #[test]
    fn missing_config_keys_use_enabled_true_0318_and_24_hours() {
        let document = "[backend]\nhost = \"127.0.0.1\"\nport = 26666\n"
            .parse::<DocumentMut>()
            .unwrap();
        let settings = settings_from_document(&document);
        assert!(settings.enabled);
        assert_eq!(settings.check_time, "03:18");
        assert_eq!(settings.min_age_hours, 24);
    }

    #[test]
    fn invalid_check_time_and_min_age_fall_back_to_defaults() {
        let document =
            "[temp_cleanup]\nenabled = false\ncheck_time = \"nope\"\nmin_age_hours = -3\n"
                .parse::<DocumentMut>()
                .unwrap();
        let settings = settings_from_document(&document);
        assert!(!settings.enabled);
        assert_eq!(settings.check_time, "03:18");
        assert_eq!(settings.min_age_hours, 24);
    }

    #[test]
    fn temp_root_path_joins_download_path() {
        assert_eq!(temp_root_path("/library"), "/library/.oani-download-tmp");
        assert_eq!(temp_root_path("/"), "/.oani-download-tmp");
        assert_eq!(
            temp_root_path("/迅雷/videos/番/"),
            "/迅雷/videos/番/.oani-download-tmp"
        );
    }

    #[test]
    fn parse_timestamp_accepts_rfc3339_and_naive_values() {
        assert!(parse_timestamp("2026-03-18T12:00:00Z").is_some());
        assert!(parse_timestamp("2026-03-18T12:00:00.123+08:00").is_some());
        assert!(parse_timestamp("2026-03-18 12:00:00").is_some());
        assert!(parse_timestamp("not-a-time").is_none());
    }

    #[test]
    fn active_task_is_never_eligible_even_when_old() {
        let now = DateTime::parse_from_rfc3339("2026-03-20T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let snapshot = ProtectionSnapshot {
            active_task_ids: HashSet::from(["task-active".to_string()]),
            tasks: vec![TaskSnapshot {
                task_id: "task-active".to_string(),
                state: "downloading".to_string(),
                updated_at: "2026-03-01T00:00:00Z".to_string(),
                created_at: "2026-03-01T00:00:00Z".to_string(),
                temp_path: "/library/.oani-download-tmp/task-active".to_string(),
                downloaded_directory_path: String::new(),
            }],
            ..ProtectionSnapshot::default()
        };
        let entry = OpenListFile {
            name: "task-active".to_string(),
            is_dir: true,
            size: None,
            modified: Some("2026-03-01T00:00:00Z".to_string()),
            created: None,
        };
        match evaluate_entry(&entry, &snapshot, now, Duration::hours(24), 24) {
            EntryDecision::Skip { reason, .. } => {
                assert!(reason.contains("active") || reason.contains("in progress"));
            }
            EntryDecision::Remove { .. } => panic!("active task must not be removed"),
        }
    }

    #[test]
    fn young_orphan_is_skipped_and_old_orphan_is_removed() {
        let now = DateTime::parse_from_rfc3339("2026-03-20T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let snapshot = ProtectionSnapshot::default();
        let young = OpenListFile {
            name: "young-orphan".to_string(),
            is_dir: true,
            size: None,
            modified: Some("2026-03-20T00:00:00Z".to_string()),
            created: None,
        };
        let old = OpenListFile {
            name: "old-orphan".to_string(),
            is_dir: true,
            size: None,
            modified: Some("2026-03-18T12:00:00Z".to_string()),
            created: None,
        };
        match evaluate_entry(&young, &snapshot, now, Duration::hours(24), 24) {
            EntryDecision::Skip { reason, .. } => assert!(reason.contains("younger")),
            EntryDecision::Remove { .. } => panic!("young orphan must be skipped"),
        }
        match evaluate_entry(&old, &snapshot, now, Duration::hours(24), 24) {
            EntryDecision::Remove { reason } => assert!(reason.contains("orphaned")),
            EntryDecision::Skip { reason, .. } => panic!("old orphan should be removed: {reason}"),
        }
    }

    #[test]
    fn unknown_entry_without_timestamp_is_skipped() {
        let now = DateTime::parse_from_rfc3339("2026-03-20T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let entry = OpenListFile {
            name: "mystery".to_string(),
            is_dir: true,
            size: None,
            modified: None,
            created: None,
        };
        match evaluate_entry(
            &entry,
            &ProtectionSnapshot::default(),
            now,
            Duration::hours(24),
            24,
        ) {
            EntryDecision::Skip { warning, .. } => assert!(warning),
            EntryDecision::Remove { .. } => panic!("unknown undated entry must be skipped"),
        }
    }
}
