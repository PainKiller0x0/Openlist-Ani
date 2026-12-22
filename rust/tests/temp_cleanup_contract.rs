use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{Json, Router, extract::State, routing::post};
use chrono::{TimeZone, Utc};
use openlist_ani_rs::{
    AppState,
    config_store::ConfigDocumentStore,
    router,
    storage::LegacyDbPaths,
    temp_cleanup::{CheckOptions, run_cleanup},
};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tower::ServiceExt;

const NOW: &str = "2026-03-20T12:00:00Z";
const YOUNG: &str = "2026-03-20T00:00:00Z";
const OLD: &str = "2026-03-18T12:00:00Z";
const TEMP_ROOT: &str = "/library/.oani-download-tmp";

#[derive(Clone, Debug)]
struct FsEntry {
    name: String,
    is_dir: bool,
    modified: Option<String>,
}

type DirectoryMap = Arc<Mutex<HashMap<String, Vec<FsEntry>>>>;
type RemovalLog = Arc<Mutex<Vec<(String, Vec<String>)>>>;

#[derive(Clone, Default)]
struct OpenListStub {
    directories: DirectoryMap,
    removals: RemovalLog,
}

async fn openlist_list(State(stub): State<OpenListStub>, Json(body): Json<Value>) -> Json<Value> {
    let path = body["path"].as_str().unwrap_or("").to_string();
    let directories = stub.directories.lock().unwrap();
    match directories.get(&path) {
        Some(entries) => Json(json!({
            "code": 200,
            "data": {
                "content": entries.iter().map(|entry| json!({
                    "name": entry.name,
                    "is_dir": entry.is_dir,
                    "size": 1,
                    "modified": entry.modified,
                })).collect::<Vec<_>>()
            }
        })),
        None => Json(json!({"code": 500, "message": "object not found"})),
    }
}

async fn openlist_remove(State(stub): State<OpenListStub>, Json(body): Json<Value>) -> Json<Value> {
    let dir = body["dir"].as_str().unwrap_or("").to_string();
    let names = body["names"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();
    stub.removals
        .lock()
        .unwrap()
        .push((dir.clone(), names.clone()));
    let mut directories = stub.directories.lock().unwrap();
    if let Some(entries) = directories.get_mut(&dir) {
        entries.retain(|entry| !names.iter().any(|name| name == &entry.name));
    }
    for name in &names {
        let child = if dir == "/" {
            format!("/{name}")
        } else {
            format!("{dir}/{name}")
        };
        directories.remove(&child);
    }
    Json(json!({"code": 200}))
}

fn write_task_db(path: &Path) {
    Connection::open(path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE task_mementos (
                task_id TEXT PRIMARY KEY,
                state TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                payload TEXT NOT NULL
            );
            CREATE TABLE task_memento_metadata (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );",
        )
        .unwrap();
}

fn insert_task(path: &Path, task_id: &str, state: &str, updated_at: &str) {
    let payload = json!({
        "created_at": updated_at,
        "updated_at": updated_at,
        "downloader": {"payload": {"temp_path": format!("{TEMP_ROOT}/{task_id}")}},
        "pipeline": {"downloaded_directory_path": format!("{TEMP_ROOT}/{task_id}")}
    });
    Connection::open(path)
        .unwrap()
        .execute(
            "INSERT INTO task_mementos (task_id, state, updated_at, payload) VALUES (?1, ?2, ?3, ?4)",
            params![task_id, state, updated_at, payload.to_string()],
        )
        .unwrap();
}

fn insert_reservation(path: &Path, task_id: &str, state: &str) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS rust_download_operations (
                task_id TEXT PRIMARY KEY,
                source_identity TEXT NOT NULL,
                state TEXT NOT NULL,
                provider_task_id TEXT,
                updated_at TEXT NOT NULL,
                last_error TEXT
            );",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO rust_download_operations (task_id, source_identity, state, updated_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![task_id, format!("source-{task_id}"), state, OLD],
        )
        .unwrap();
}

struct Harness {
    _directory: tempfile::TempDir,
    config_path: PathBuf,
    databases: LegacyDbPaths,
    stub: OpenListStub,
}

async fn harness(enabled: bool, entries: Vec<FsEntry>, missing_root: bool) -> Harness {
    let stub = OpenListStub::default();
    if !missing_root {
        stub.directories
            .lock()
            .unwrap()
            .insert(TEMP_ROOT.to_string(), entries);
        stub.directories.lock().unwrap().insert(
            "/library".to_string(),
            vec![FsEntry {
                name: ".oani-download-tmp".to_string(),
                is_dir: true,
                modified: Some(OLD.to_string()),
            }],
        );
    } else {
        stub.directories
            .lock()
            .unwrap()
            .insert("/library".to_string(), Vec::new());
    }

    let app = Router::new()
        .route("/api/fs/list", post(openlist_list))
        .route("/api/fs/remove", post(openlist_remove))
        .with_state(stub.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let openlist_base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let directory = tempdir().unwrap();
    let config_path = directory.path().join("config.toml");
    fs::write(
        &config_path,
        format!(
            r#"# keep header comment
[backend]
host = "127.0.0.1"
port = 19004 # keep port comment

[openlist]
url = "{openlist_base}"
token = "token"
download_path = "/library"
rename_format = "{{anime_name}} - S{{season:02d}}E{{episode:02d}}"

[temp_cleanup]
enabled = {enabled}
check_time = "03:18"
min_age_hours = 24
"#
        ),
    )
    .unwrap();

    let data_db = directory.path().join("data.db");
    let task_db = directory.path().join("task_mementos.db");
    write_task_db(&task_db);
    Harness {
        _directory: directory,
        config_path,
        databases: LegacyDbPaths {
            data_db,
            task_mementos_db: task_db,
        },
        stub,
    }
}

fn dir(name: &str, modified: &str) -> FsEntry {
    FsEntry {
        name: name.to_string(),
        is_dir: true,
        modified: Some(modified.to_string()),
    }
}

fn frozen_now() -> CheckOptions {
    CheckOptions {
        dry_run: false,
        require_enabled: true,
        now: Some(Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap()),
        active_worker_ids: Vec::new(),
    }
}

fn remaining_names(stub: &OpenListStub) -> Vec<String> {
    stub.directories
        .lock()
        .unwrap()
        .get(TEMP_ROOT)
        .map(|entries| entries.iter().map(|entry| entry.name.clone()).collect())
        .unwrap_or_default()
}

fn parent_has_temp_root(stub: &OpenListStub) -> bool {
    stub.directories
        .lock()
        .unwrap()
        .get("/library")
        .is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry.name == ".oani-download-tmp")
        })
}

#[tokio::test]
async fn active_in_progress_task_subdirectory_is_never_deleted() {
    let harness = harness(true, vec![dir("task-active", OLD)], false).await;
    insert_task(
        &harness.databases.task_mementos_db,
        "task-active",
        "downloading",
        OLD,
    );
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_cleanup(&store, &harness.databases, frozen_now())
        .await
        .unwrap();
    assert!(report.removed.is_empty());
    assert_eq!(report.results[0].action, "skipped");
    assert!(
        report.results[0].reason.contains("active")
            || report.results[0].reason.contains("in progress")
    );
    assert_eq!(
        remaining_names(&harness.stub),
        vec!["task-active".to_string()]
    );
    assert!(parent_has_temp_root(&harness.stub));
    assert!(!report.removed_root);
}

#[tokio::test]
async fn active_reservation_subdirectory_is_never_deleted() {
    let harness = harness(true, vec![dir("task-reserved", OLD)], false).await;
    insert_reservation(
        &harness.databases.task_mementos_db,
        "task-reserved",
        "submitted",
    );
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_cleanup(&store, &harness.databases, frozen_now())
        .await
        .unwrap();
    assert!(report.removed.is_empty());
    assert_eq!(report.results[0].action, "skipped");
    assert!(report.results[0].reason.contains("reservation"));
    assert_eq!(
        remaining_names(&harness.stub),
        vec!["task-reserved".to_string()]
    );
}

#[tokio::test]
async fn young_failed_or_orphan_subdirectory_is_skipped() {
    let harness = harness(
        true,
        vec![dir("task-failed", YOUNG), dir("orphan-young", YOUNG)],
        false,
    )
    .await;
    insert_task(
        &harness.databases.task_mementos_db,
        "task-failed",
        "failed",
        YOUNG,
    );
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_cleanup(&store, &harness.databases, frozen_now())
        .await
        .unwrap();
    assert!(report.removed.is_empty());
    assert!(report.results.iter().all(|item| item.action == "skipped"));
    assert_eq!(remaining_names(&harness.stub).len(), 2);
    assert!(parent_has_temp_root(&harness.stub));
}

#[tokio::test]
async fn stale_failed_completed_and_orphan_subdirectories_are_deleted() {
    let harness = harness(
        true,
        vec![
            dir("task-failed", OLD),
            dir("task-completed", OLD),
            dir("orphan-old", OLD),
        ],
        false,
    )
    .await;
    insert_task(
        &harness.databases.task_mementos_db,
        "task-failed",
        "failed",
        OLD,
    );
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_cleanup(&store, &harness.databases, frozen_now())
        .await
        .unwrap();
    assert_eq!(report.removed.len(), 3);
    assert!(remaining_names(&harness.stub).is_empty());
    assert!(report.removed_root);
    assert!(!parent_has_temp_root(&harness.stub));
}

#[tokio::test]
async fn empty_parent_is_removed_when_no_active_tasks_exist() {
    let harness = harness(true, Vec::new(), false).await;
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_cleanup(&store, &harness.databases, frozen_now())
        .await
        .unwrap();
    assert!(report.removed.is_empty());
    assert!(report.removed_root);
    assert!(!parent_has_temp_root(&harness.stub));
    assert!(
        harness
            .stub
            .directories
            .lock()
            .unwrap()
            .get(TEMP_ROOT)
            .is_none()
    );
}

#[tokio::test]
async fn empty_parent_is_preserved_when_an_active_task_exists() {
    let harness = harness(true, Vec::new(), false).await;
    insert_task(
        &harness.databases.task_mementos_db,
        "task-active",
        "pending",
        NOW,
    );
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_cleanup(&store, &harness.databases, frozen_now())
        .await
        .unwrap();
    assert!(!report.removed_root);
    assert!(parent_has_temp_root(&harness.stub));
}

#[tokio::test]
async fn remaining_entries_keep_the_parent_directory() {
    let harness = harness(
        true,
        vec![dir("task-active", OLD), dir("orphan-old", OLD)],
        false,
    )
    .await;
    insert_task(
        &harness.databases.task_mementos_db,
        "task-active",
        "downloading",
        OLD,
    );
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_cleanup(&store, &harness.databases, frozen_now())
        .await
        .unwrap();
    assert_eq!(report.removed, vec!["orphan-old".to_string()]);
    assert!(!report.removed_root);
    assert_eq!(
        remaining_names(&harness.stub),
        vec!["task-active".to_string()]
    );
    assert!(parent_has_temp_root(&harness.stub));
}

#[tokio::test]
async fn missing_temp_directory_is_a_clean_noop() {
    let harness = harness(true, Vec::new(), true).await;
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_cleanup(&store, &harness.databases, frozen_now())
        .await
        .unwrap();
    assert!(report.success);
    assert!(report.missing_root);
    assert!(report.removed.is_empty());
    assert!(!report.removed_root);
    assert!(harness.stub.removals.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dry_run_reports_actions_without_mutating_openlist() {
    let harness = harness(
        true,
        vec![dir("orphan-old", OLD), dir("orphan-young", YOUNG)],
        false,
    )
    .await;
    let store = ConfigDocumentStore::new(&harness.config_path);
    let mut options = frozen_now();
    options.dry_run = true;
    let report = run_cleanup(&store, &harness.databases, options)
        .await
        .unwrap();
    assert!(report.dry_run);
    assert!(report.removed.is_empty());
    assert!(!report.removed_root);
    assert!(!report.would_remove_root);
    assert!(
        report
            .results
            .iter()
            .any(|item| item.name == "orphan-old" && item.action == "would_remove")
    );
    assert!(
        report
            .results
            .iter()
            .any(|item| item.name == "orphan-young" && item.action == "skipped")
    );
    assert_eq!(remaining_names(&harness.stub).len(), 2);
    assert!(parent_has_temp_root(&harness.stub));
    assert!(harness.stub.removals.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dry_run_reports_would_remove_root_when_directory_would_become_empty() {
    let harness = harness(true, vec![dir("orphan-old", OLD)], false).await;
    let store = ConfigDocumentStore::new(&harness.config_path);
    let mut options = frozen_now();
    options.dry_run = true;
    let report = run_cleanup(&store, &harness.databases, options)
        .await
        .unwrap();
    assert!(report.would_remove_root);
    assert!(!report.removed_root);
    assert_eq!(
        remaining_names(&harness.stub),
        vec!["orphan-old".to_string()]
    );
    assert!(harness.stub.removals.lock().unwrap().is_empty());
}

#[tokio::test]
async fn disabled_feature_skips_the_scheduled_run() {
    let harness = harness(false, vec![dir("orphan-old", OLD)], false).await;
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_cleanup(&store, &harness.databases, frozen_now())
        .await
        .unwrap();
    assert!(report.skipped);
    assert!(report.removed.is_empty());
    assert_eq!(
        remaining_names(&harness.stub),
        vec!["orphan-old".to_string()]
    );
    assert!(harness.stub.removals.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unknown_undated_entry_is_skipped_conservatively() {
    let harness = harness(
        true,
        vec![FsEntry {
            name: "mystery".to_string(),
            is_dir: true,
            modified: None,
        }],
        false,
    )
    .await;
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_cleanup(&store, &harness.databases, frozen_now())
        .await
        .unwrap();
    assert!(report.removed.is_empty());
    assert_eq!(report.results[0].action, "skipped");
    assert!(
        report.results[0].reason.contains("timestamp") || report.results[0].reason.contains("age")
    );
    assert_eq!(remaining_names(&harness.stub), vec!["mystery".to_string()]);
}

#[tokio::test]
async fn ui_endpoint_accepts_dry_run_and_returns_the_report() {
    let harness = harness(true, vec![dir("orphan-old", OLD)], false).await;
    let app = router(
        AppState::new(
            harness.databases.data_db.clone(),
            harness.databases.task_mementos_db.clone(),
        )
        .with_config_file(&harness.config_path),
    );
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/ui/temp-cleanup/check")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(json!({"dry_run": true}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = axum::body::to_bytes(response.into_body(), 16 * 1024)
        .await
        .unwrap();
    let report: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(report["dry_run"], true);
    assert_eq!(report["results"][0]["action"], "would_remove");
    assert_eq!(
        remaining_names(&harness.stub),
        vec!["orphan-old".to_string()]
    );
}
