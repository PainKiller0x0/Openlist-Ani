use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{Path as AxumPath, Query, State},
    routing::{get, post},
};
use openlist_ani_rs::{
    config_store::ConfigDocumentStore,
    season_completion::{CheckOptions, run_check},
    storage::LegacyDbPaths,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::TcpListener;

#[derive(Clone)]
struct TmdbStub {
    series: Value,
    season: Value,
}

#[derive(Clone)]
struct OpenListStub {
    files: Arc<Mutex<Vec<String>>>,
}

async fn tmdb_series(State(stub): State<TmdbStub>) -> Json<Value> {
    Json(stub.series)
}

async fn tmdb_season(
    State(stub): State<TmdbStub>,
    AxumPath((_id, _season)): AxumPath<(i64, i64)>,
    Query(_query): Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    Json(stub.season)
}

async fn openlist_list(State(stub): State<OpenListStub>, Json(_body): Json<Value>) -> Json<Value> {
    let files = stub.files.lock().unwrap().clone();
    Json(json!({
        "code": 200,
        "data": {
            "content": files.into_iter().map(|name| json!({"name": name, "is_dir": false, "size": 1})).collect::<Vec<_>>()
        }
    }))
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

fn finished_series() -> Value {
    json!({
        "id": 42,
        "status": "Ended",
        "next_episode_to_air": null,
        "last_episode_to_air": {"season_number": 1, "episode_number": 2}
    })
}

fn airing_series() -> Value {
    json!({
        "id": 42,
        "status": "Returning Series",
        "next_episode_to_air": {"season_number": 1, "episode_number": 3, "air_date": "2099-01-01"},
        "last_episode_to_air": {"season_number": 1, "episode_number": 2}
    })
}

fn two_episode_season() -> Value {
    json!({
        "episodes": [
            {"episode_number": 1, "air_date": "2020-01-01"},
            {"episode_number": 2, "air_date": "2020-01-08"}
        ]
    })
}

struct Harness {
    _directory: tempfile::TempDir,
    config_path: PathBuf,
    strm_root: PathBuf,
    databases: LegacyDbPaths,
}

async fn harness(
    series: Value,
    season: Value,
    openlist_files: Vec<String>,
    smartstrm: bool,
    enabled: bool,
    write_strm: bool,
) -> Harness {
    let tmdb = TmdbStub { series, season };
    let tmdb_app = Router::new()
        .route("/3/tv/{id}", get(tmdb_series))
        .route("/3/tv/{id}/season/{season}", get(tmdb_season))
        .with_state(tmdb);
    let tmdb_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tmdb_base = format!("http://{}", tmdb_listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(tmdb_listener, tmdb_app).await.unwrap();
    });

    let openlist = OpenListStub {
        files: Arc::new(Mutex::new(openlist_files)),
    };
    let openlist_app = Router::new()
        .route("/api/fs/list", post(openlist_list))
        .with_state(openlist);
    let openlist_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let openlist_base = format!("http://{}", openlist_listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(openlist_listener, openlist_app).await.unwrap();
    });

    let directory = tempdir().unwrap();
    let strm_root = directory.path().join("strm");
    let season_dir = strm_root.join("Finished Show").join("Season 1");
    fs::create_dir_all(&season_dir).unwrap();
    if write_strm {
        fs::write(season_dir.join("Finished Show - S01E01.strm"), "x").unwrap();
        fs::write(season_dir.join("Finished Show - S01E02.strm"), "x").unwrap();
    } else {
        fs::write(season_dir.join("Finished Show - S01E01.strm"), "x").unwrap();
    }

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

[llm]
tmdb_api_key = "local-tmdb-secret"
tmdb_base_url = "{tmdb_base}/3"
tmdb_language = "zh-CN"

[smartstrm]
enabled = {smartstrm}
strm_root = "{strm_root}"

[season_completion]
enabled = {enabled}
check_time = "03:08"

[[rss.subscriptions]]
url = "https://example.invalid/finished.xml"
name = "Finished Show"
anime_name = "Finished Show"
download_directory_name = "Finished Show"
season = 1
enabled = true
completed = false
tmdb_id = 42
"#,
            strm_root = strm_root.display(),
        ),
    )
    .unwrap();

    let data_db = directory.path().join("data.db");
    let task_db = directory.path().join("task_mementos.db");
    write_task_db(&task_db);
    Harness {
        _directory: directory,
        config_path,
        strm_root,
        databases: LegacyDbPaths {
            data_db,
            task_mementos_db: task_db,
        },
    }
}

fn subscription_completed(config_path: &Path) -> bool {
    ConfigDocumentStore::new(config_path)
        .ui_subscriptions()
        .unwrap()[0]["completed"]
        == true
}

#[tokio::test]
async fn finished_season_with_files_and_strm_marks_subscription_completed() {
    let harness = harness(
        finished_series(),
        two_episode_season(),
        vec![
            "Finished Show - S01E01.mp4".into(),
            "Finished Show - S01E02.mp4".into(),
        ],
        true,
        true,
        true,
    )
    .await;
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_check(
        &store,
        &harness.databases,
        CheckOptions {
            dry_run: false,
            require_enabled: true,
            today: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(report.completed.len(), 1);
    assert!(subscription_completed(&harness.config_path));
    let saved = fs::read_to_string(&harness.config_path).unwrap();
    assert!(saved.contains("# keep header comment"));
    assert!(saved.contains("# keep port comment"));
    assert!(saved.contains("completed = true"));
}

#[tokio::test]
async fn missing_strm_file_does_not_complete_subscription() {
    let harness = harness(
        finished_series(),
        two_episode_season(),
        vec![
            "Finished Show - S01E01.mp4".into(),
            "Finished Show - S01E02.mp4".into(),
        ],
        true,
        true,
        false,
    )
    .await;
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_check(
        &store,
        &harness.databases,
        CheckOptions {
            dry_run: false,
            require_enabled: true,
            today: None,
        },
    )
    .await
    .unwrap();
    assert!(report.completed.is_empty());
    assert!(!subscription_completed(&harness.config_path));
    assert!(
        report.results[0].reason.contains(".strm"),
        "{}",
        report.results[0].reason
    );
}

#[tokio::test]
async fn missing_openlist_episode_does_not_complete_subscription() {
    let harness = harness(
        finished_series(),
        two_episode_season(),
        vec!["Finished Show - S01E01.mp4".into()],
        true,
        true,
        true,
    )
    .await;
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_check(
        &store,
        &harness.databases,
        CheckOptions {
            dry_run: false,
            require_enabled: true,
            today: None,
        },
    )
    .await
    .unwrap();
    assert!(report.completed.is_empty());
    assert!(!subscription_completed(&harness.config_path));
    assert!(report.results[0].reason.contains("missing episode"));
}

#[tokio::test]
async fn still_airing_season_does_not_complete_subscription() {
    let harness = harness(
        airing_series(),
        two_episode_season(),
        vec![
            "Finished Show - S01E01.mp4".into(),
            "Finished Show - S01E02.mp4".into(),
        ],
        true,
        true,
        true,
    )
    .await;
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_check(
        &store,
        &harness.databases,
        CheckOptions {
            dry_run: false,
            require_enabled: true,
            today: None,
        },
    )
    .await
    .unwrap();
    assert!(report.completed.is_empty());
    assert!(!subscription_completed(&harness.config_path));
    assert!(report.results[0].reason.contains("next_episode_to_air"));
}

#[tokio::test]
async fn disabled_feature_skips_the_scheduled_check() {
    let harness = harness(
        finished_series(),
        two_episode_season(),
        vec![
            "Finished Show - S01E01.mp4".into(),
            "Finished Show - S01E02.mp4".into(),
        ],
        true,
        false,
        true,
    )
    .await;
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_check(
        &store,
        &harness.databases,
        CheckOptions {
            dry_run: false,
            require_enabled: true,
            today: None,
        },
    )
    .await
    .unwrap();
    assert!(report.skipped);
    assert!(report.completed.is_empty());
    assert!(!subscription_completed(&harness.config_path));
}

#[tokio::test]
async fn empty_strm_root_does_not_complete_when_smartstrm_is_enabled() {
    let mut harness = harness(
        finished_series(),
        two_episode_season(),
        vec![
            "Finished Show - S01E01.mp4".into(),
            "Finished Show - S01E02.mp4".into(),
        ],
        true,
        true,
        true,
    )
    .await;
    let original = fs::read_to_string(&harness.config_path).unwrap();
    fs::write(
        &harness.config_path,
        original.replace(
            &format!("strm_root = \"{}\"", harness.strm_root.display()),
            "strm_root = \"\"",
        ),
    )
    .unwrap();
    let store = ConfigDocumentStore::new(&harness.config_path);
    let report = run_check(
        &store,
        &harness.databases,
        CheckOptions {
            dry_run: false,
            require_enabled: true,
            today: None,
        },
    )
    .await
    .unwrap();
    assert!(report.completed.is_empty());
    assert!(report.results[0].reason.contains("strm_root"));
    let _ = &mut harness;
}
