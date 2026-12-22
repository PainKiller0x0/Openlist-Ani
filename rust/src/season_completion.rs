//! Daily TMDB season-completion checks for active subscriptions.
//!
//! A subscription is marked completed only when every conservative guard
//! passes: TMDB says the tracked season has finished airing, OpenList already
//! holds every regular episode, no download for that subscription is still
//! running, and — when SmartStrm is enabled — every expected `.strm` file is
//! present on the local VPS path.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::{Local, NaiveDate, Timelike};
use reqwest::{Client, Url};
use serde::Serialize;
use serde_json::Value;
use toml_edit::{DocumentMut, Item};

use crate::{
    config_store::{ConfigDocumentStore, ConfigStoreError},
    openlist::OpenListClient,
    storage::{LegacyDbPaths, LegacyTaskMementoStore},
};

/// Days to wait after the last listed episode when TMDB has not published a
/// later-season `next_episode_to_air` and the series is still `Returning Series`.
/// Weekly shows often have a 7-day gap; 14 days avoids treating an unlisted
/// next episode as a finished season.
pub const AIR_DATE_BUFFER_DAYS: i64 = 14;

const DEFAULT_CHECK_TIME: &str = "03:08";
const TMDB_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeasonCompletionSettings {
    pub enabled: bool,
    pub check_time: String,
    pub smartstrm_enabled: bool,
    pub strm_root: String,
    pub tmdb_api_key: String,
    pub tmdb_language: String,
    pub tmdb_base_url: String,
    pub openlist_url: String,
    pub openlist_token: String,
    pub download_path: String,
}

#[derive(Clone, Debug, Default)]
pub struct CheckOptions {
    pub dry_run: bool,
    /// When true, a disabled feature returns immediately without inspecting
    /// subscriptions. The daily scheduler sets this; a manual UI trigger does
    /// not, so an operator can still verify the check on demand.
    pub require_enabled: bool,
    /// Override "today" in tests. Production uses the local calendar date.
    pub today: Option<NaiveDate>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SubscriptionCheckResult {
    pub url: String,
    pub name: String,
    pub action: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SeasonCompletionReport {
    pub success: bool,
    pub skipped: bool,
    pub dry_run: bool,
    pub checked: usize,
    pub completed: Vec<String>,
    pub results: Vec<SubscriptionCheckResult>,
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

pub fn load_settings(path: &Path) -> Result<SeasonCompletionSettings, ConfigStoreError> {
    let source = std::fs::read_to_string(path)?;
    let document = source
        .parse::<DocumentMut>()
        .map_err(crate::config::ConfigError::from)?;
    Ok(settings_from_document(&document))
}

pub fn settings_from_document(document: &DocumentMut) -> SeasonCompletionSettings {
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
    let check_time = text("season_completion", "check_time", DEFAULT_CHECK_TIME);
    let check_time = if parse_check_time(&check_time).is_some() {
        check_time
    } else {
        DEFAULT_CHECK_TIME.to_string()
    };
    SeasonCompletionSettings {
        enabled: boolean("season_completion", "enabled", true),
        check_time,
        smartstrm_enabled: boolean("smartstrm", "enabled", false),
        strm_root: text("smartstrm", "strm_root", ""),
        tmdb_api_key: text("llm", "tmdb_api_key", ""),
        tmdb_language: text("llm", "tmdb_language", "zh-CN"),
        tmdb_base_url: text("llm", "tmdb_base_url", "https://api.tmdb.org/3/"),
        openlist_url: text("openlist", "url", "http://localhost:5244"),
        openlist_token: text("openlist", "token", ""),
        download_path: text("openlist", "download_path", "/"),
    }
}

pub fn local_today() -> NaiveDate {
    Local::now().date_naive()
}

pub fn local_hour_minute() -> (u32, u32) {
    let now = Local::now();
    (now.hour(), now.minute())
}

pub async fn run_check(
    config: &ConfigDocumentStore,
    databases: &LegacyDbPaths,
    options: CheckOptions,
) -> Result<SeasonCompletionReport, String> {
    let settings = load_settings(config.path()).map_err(|_| "configuration is unavailable")?;
    if options.require_enabled && !settings.enabled {
        crate::runtime::record(
            "INFO",
            "Season completion check skipped because the feature is disabled",
        );
        return Ok(SeasonCompletionReport {
            success: true,
            skipped: true,
            dry_run: options.dry_run,
            checked: 0,
            completed: Vec::new(),
            results: Vec::new(),
        });
    }

    let subscriptions = config
        .ui_subscriptions()
        .map_err(|_| "could not read subscriptions".to_string())?;
    let today = options.today.unwrap_or_else(local_today);
    let client = Client::builder()
        .timeout(TMDB_TIMEOUT)
        .user_agent("OpenList-Ani/1.0")
        .build()
        .map_err(|_| "could not create HTTP client".to_string())?;
    let openlist = OpenListClient::new(&settings.openlist_url, &settings.openlist_token).ok();
    let active_tasks = load_active_tasks(databases);

    let mut report = SeasonCompletionReport {
        success: true,
        skipped: false,
        dry_run: options.dry_run,
        checked: 0,
        completed: Vec::new(),
        results: Vec::new(),
    };

    for subscription in subscriptions {
        if !is_active_subscription(&subscription) {
            continue;
        }
        report.checked += 1;
        let url = text_field(&subscription, "url");
        let name = display_name(&subscription);
        let outcome = evaluate_subscription(
            &client,
            openlist.as_ref(),
            &settings,
            &subscription,
            active_tasks.as_ref().map_err(String::as_str),
            today,
        )
        .await;
        match outcome {
            Evaluation::Ready { reason } => {
                if options.dry_run {
                    crate::runtime::record(
                        "INFO",
                        &format!("Season completion dry-run would complete {name}: {reason}"),
                    );
                    report.results.push(SubscriptionCheckResult {
                        url: url.clone(),
                        name,
                        action: "would_complete".to_string(),
                        reason,
                    });
                } else {
                    match config.set_ui_subscription_completed(&url, true) {
                        Ok(_) => {
                            crate::runtime::record(
                                "INFO",
                                &format!("Auto-completed subscription {name}: {reason}"),
                            );
                            report.completed.push(url.clone());
                            report.results.push(SubscriptionCheckResult {
                                url,
                                name,
                                action: "completed".to_string(),
                                reason,
                            });
                        }
                        Err(_) => {
                            report.success = false;
                            let reason =
                                "could not persist completed=true for the subscription".to_string();
                            crate::runtime::record(
                                "ERROR",
                                &format!("Season completion failed for {name}: {reason}"),
                            );
                            report.results.push(SubscriptionCheckResult {
                                url,
                                name,
                                action: "error".to_string(),
                                reason,
                            });
                        }
                    }
                }
            }
            Evaluation::Skip { reason, warning } => {
                crate::runtime::record(
                    if warning { "WARNING" } else { "INFO" },
                    &format!("Season completion skipped {name}: {reason}"),
                );
                report.results.push(SubscriptionCheckResult {
                    url,
                    name,
                    action: "skipped".to_string(),
                    reason,
                });
            }
        }
    }

    crate::runtime::record(
        "INFO",
        &format!(
            "Season completion check finished: {} active subscription(s), {} auto-completed{}",
            report.checked,
            report.completed.len(),
            if options.dry_run { " (dry-run)" } else { "" }
        ),
    );
    Ok(report)
}

enum Evaluation {
    Ready { reason: String },
    Skip { reason: String, warning: bool },
}

async fn evaluate_subscription(
    client: &Client,
    openlist: Option<&OpenListClient>,
    settings: &SeasonCompletionSettings,
    subscription: &Value,
    active_tasks: Result<&Vec<ActiveTask>, &str>,
    today: NaiveDate,
) -> Evaluation {
    let Some(tmdb_id) = subscription
        .get("tmdb_id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
    else {
        return skip("missing tmdb_id; skipped without contacting TMDB", false);
    };
    let season = subscription
        .get("season")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    if season < 1 {
        return skip("subscription season is not a regular TMDB season", false);
    }
    if settings.tmdb_api_key.trim().is_empty() {
        return skip("TMDB API key is not configured", true);
    }

    let series = match tmdb_get(client, settings, &format!("tv/{tmdb_id}")).await {
        Ok(value) => value,
        Err(reason) => return skip(&reason, true),
    };
    let season_payload =
        match tmdb_get(client, settings, &format!("tv/{tmdb_id}/season/{season}")).await {
            Ok(value) => value,
            Err(reason) => return skip(&reason, true),
        };

    let finished = match season_finished_on_tmdb(&series, &season_payload, season, today) {
        Ok(finished) => finished,
        Err(reason) => return skip(&reason, false),
    };
    if !finished.finished {
        return skip(&finished.reason, false);
    }

    let expected: Vec<i64> = (1..=finished.episode_count).collect();
    let directory = season_directory(settings, subscription);
    let Some(openlist) = openlist else {
        return skip("OpenList client could not be created", true);
    };
    let files = match openlist.list_files(&directory).await {
        Ok(files) => files,
        Err(_) => {
            return skip(
                &format!("could not list OpenList season directory {directory}"),
                true,
            );
        }
    };
    let filename_season = filename_season(subscription);
    let present = episode_numbers_in_names(
        files
            .iter()
            .filter(|file| !file.is_dir)
            .map(|file| file.name.as_str()),
        filename_season,
    );
    if let Some(missing) = expected.iter().find(|episode| !present.contains(episode)) {
        return skip(
            &format!("OpenList is missing episode {missing} in {directory}"),
            false,
        );
    }

    match active_tasks {
        Ok(tasks) => {
            if tasks
                .iter()
                .any(|task| task_matches_subscription(task, subscription, &directory))
            {
                return skip(
                    "subscription still has an active or in-progress download task",
                    false,
                );
            }
        }
        Err(reason) => return skip(reason, true),
    }

    if settings.smartstrm_enabled {
        if let Err(reason) = verify_strm_files(settings, subscription, filename_season, &expected) {
            return skip(&reason, true);
        }
    }

    Evaluation::Ready {
        reason: format!(
            "TMDB season {season} finished with {} episode(s); OpenList{} files are complete",
            finished.episode_count,
            if settings.smartstrm_enabled {
                " and .strm"
            } else {
                ""
            }
        ),
    }
}

fn skip(reason: &str, warning: bool) -> Evaluation {
    Evaluation::Skip {
        reason: reason.to_string(),
        warning,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct SeasonAiringDecision {
    pub finished: bool,
    pub episode_count: i64,
    pub reason: String,
}

/// Conservative TMDB finished-season test.
///
/// All of the following must hold:
/// 1. The season lists at least one regular episode (`episode_number >= 1`).
/// 2. Every regular episode has a `YYYY-MM-DD` `air_date` on or before `today`.
/// 3. `next_episode_to_air` is absent or belongs to a different season.
/// 4. At least one "really over" signal is present:
///    - series `status` is `Ended` or `Canceled`, or
///    - `next_episode_to_air.season_number` is greater than this season, or
///    - `next_episode_to_air` is null **and** the last regular episode aired at
///      least [`AIR_DATE_BUFFER_DAYS`] ago **and** `last_episode_to_air` is
///      absent or matches this season's last listed episode.
///
/// Rule 4 exists because TMDB often lists only already-aired episodes for a
/// weekly show. Without the later-season / Ended / 14-day buffer, an ongoing
/// cour whose future episodes are not yet on TMDB would look finished.
pub fn season_finished_on_tmdb(
    series: &Value,
    season_payload: &Value,
    season: i64,
    today: NaiveDate,
) -> Result<SeasonAiringDecision, String> {
    let episodes = season_payload
        .get("episodes")
        .and_then(Value::as_array)
        .ok_or_else(|| "TMDB season payload has no episode list".to_string())?;
    let mut regular = Vec::new();
    for episode in episodes {
        let number = episode
            .get("episode_number")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if number >= 1 {
            regular.push(episode);
        }
    }
    if regular.is_empty() {
        return Ok(SeasonAiringDecision {
            finished: false,
            episode_count: 0,
            reason: "TMDB season has no regular episodes".to_string(),
        });
    }
    regular.sort_by_key(|episode| {
        episode
            .get("episode_number")
            .and_then(Value::as_i64)
            .unwrap_or(0)
    });

    let mut last_air_date = None;
    let mut last_episode_number = 0;
    for episode in &regular {
        let number = episode
            .get("episode_number")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let Some(air_date) = episode
            .get("air_date")
            .and_then(Value::as_str)
            .and_then(parse_air_date)
        else {
            return Ok(SeasonAiringDecision {
                finished: false,
                episode_count: regular.len() as i64,
                reason: format!("episode {number} has no valid air_date"),
            });
        };
        if air_date > today {
            return Ok(SeasonAiringDecision {
                finished: false,
                episode_count: regular.len() as i64,
                reason: format!("episode {number} air_date {air_date} is still in the future"),
            });
        }
        last_air_date = Some(air_date);
        last_episode_number = number;
    }

    if let Some(next) = series
        .get("next_episode_to_air")
        .filter(|value| !value.is_null())
    {
        let next_season = next.get("season_number").and_then(Value::as_i64);
        if next_season == Some(season) {
            return Ok(SeasonAiringDecision {
                finished: false,
                episode_count: regular.len() as i64,
                reason: "next_episode_to_air still belongs to the current season".to_string(),
            });
        }
    }

    let status = series
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let ended = status.eq_ignore_ascii_case("Ended") || status.eq_ignore_ascii_case("Canceled");
    let next_later_season = series
        .get("next_episode_to_air")
        .filter(|value| !value.is_null())
        .and_then(|next| next.get("season_number").and_then(Value::as_i64))
        .is_some_and(|next_season| next_season > season);
    let last_air_date = last_air_date.expect("regular episodes is non-empty");
    let buffered = last_air_date + chrono::Duration::days(AIR_DATE_BUFFER_DAYS) <= today;
    let last_episode_matches = match series
        .get("last_episode_to_air")
        .filter(|value| !value.is_null())
    {
        None => true,
        Some(last) => {
            last.get("season_number").and_then(Value::as_i64) == Some(season)
                && last.get("episode_number").and_then(Value::as_i64) == Some(last_episode_number)
        }
    };
    let next_is_null = series
        .get("next_episode_to_air")
        .map(Value::is_null)
        .unwrap_or(true);

    if ended || next_later_season || (next_is_null && buffered && last_episode_matches) {
        let signal = if ended {
            format!("series status is {status}")
        } else if next_later_season {
            "next_episode_to_air is in a later season".to_string()
        } else {
            format!(
                "last episode aired on {last_air_date} and the {AIR_DATE_BUFFER_DAYS}-day buffer has passed"
            )
        };
        return Ok(SeasonAiringDecision {
            finished: true,
            episode_count: regular
                .iter()
                .filter_map(|episode| episode.get("episode_number").and_then(Value::as_i64))
                .max()
                .unwrap_or(regular.len() as i64),
            reason: signal,
        });
    }

    Ok(SeasonAiringDecision {
        finished: false,
        episode_count: regular.len() as i64,
        reason: "season is still airing or TMDB has not confirmed it is finished".to_string(),
    })
}

fn parse_air_date(value: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d").ok()
}

async fn tmdb_get(
    client: &Client,
    settings: &SeasonCompletionSettings,
    path: &str,
) -> Result<Value, String> {
    let mut url = Url::parse(&format!(
        "{}/{path}",
        settings.tmdb_base_url.trim().trim_end_matches('/')
    ))
    .map_err(|_| "TMDB base URL is invalid".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("TMDB base URL is invalid".to_string());
    }
    url.query_pairs_mut()
        .append_pair("api_key", settings.tmdb_api_key.trim())
        .append_pair("language", settings.tmdb_language.trim());
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|_| "TMDB request failed".to_string())?;
    if !response.status().is_success() {
        return Err("TMDB request failed".to_string());
    }
    let text = response
        .text()
        .await
        .map_err(|_| "TMDB request failed".to_string())?;
    if text.len() > 2 * 1024 * 1024 {
        return Err("TMDB response is too large".to_string());
    }
    serde_json::from_str(&text).map_err(|_| "TMDB response is invalid".to_string())
}

fn is_active_subscription(subscription: &Value) -> bool {
    subscription.get("enabled").and_then(Value::as_bool) != Some(false)
        && subscription.get("completed").and_then(Value::as_bool) != Some(true)
}

fn text_field(subscription: &Value, key: &str) -> String {
    subscription
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn display_name(subscription: &Value) -> String {
    [
        text_field(subscription, "name"),
        text_field(subscription, "anime_name"),
        text_field(subscription, "url"),
    ]
    .into_iter()
    .find(|value| !value.trim().is_empty())
    .unwrap_or_else(|| "未命名订阅".to_string())
}

fn sanitize_directory_name(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if "<>:\"/\\|?*".contains(character) {
                ' '
            } else {
                character
            }
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn show_directory_name(subscription: &Value) -> String {
    [
        text_field(subscription, "download_directory_name"),
        text_field(subscription, "anime_name"),
        text_field(subscription, "name"),
    ]
    .into_iter()
    .find(|value| !value.trim().is_empty())
    .map(|value| sanitize_directory_name(&value))
    .filter(|value| !value.is_empty())
    .unwrap_or_else(|| "未命名订阅".to_string())
}

fn directory_season(subscription: &Value) -> i64 {
    let override_season = subscription
        .get("directory_season_override")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if override_season > 0 {
        override_season
    } else {
        subscription
            .get("season")
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .max(1)
    }
}

fn filename_season(subscription: &Value) -> i64 {
    let override_season = subscription
        .get("filename_season_override")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if override_season > 0 {
        override_season
    } else {
        subscription
            .get("season")
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .max(1)
    }
}

fn season_directory(settings: &SeasonCompletionSettings, subscription: &Value) -> String {
    if let Some(existing) = subscription
        .get("download_directory")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return existing.to_string();
    }
    let root = settings.download_path.trim_end_matches('/');
    format!(
        "{root}/{}/Season {}",
        show_directory_name(subscription),
        directory_season(subscription)
    )
}

pub fn episode_numbers_in_names<'a>(
    names: impl IntoIterator<Item = &'a str>,
    filename_season: i64,
) -> HashSet<i64> {
    names
        .into_iter()
        .filter_map(|name| episode_from_filename(name, filename_season))
        .collect()
}

pub fn episode_from_filename(name: &str, filename_season: i64) -> Option<i64> {
    let stem = Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name);
    let bytes = stem.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let marker = bytes[index];
        if marker == b'S' || marker == b's' {
            if let Some((season, after_season)) = parse_number(bytes, index + 1) {
                if after_season < bytes.len()
                    && (bytes[after_season] == b'E' || bytes[after_season] == b'e')
                {
                    if let Some((episode, _)) = parse_number(bytes, after_season + 1) {
                        if i64::from(season) == filename_season && episode > 0 {
                            return Some(i64::from(episode));
                        }
                    }
                }
            }
        }
        index += 1;
    }
    None
}

fn parse_number(bytes: &[u8], start: usize) -> Option<(u32, usize)> {
    if start >= bytes.len() || !bytes[start].is_ascii_digit() {
        return None;
    }
    let mut index = start;
    let mut value = 0u32;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        value = value
            .saturating_mul(10)
            .saturating_add(u32::from(bytes[index] - b'0'));
        index += 1;
        if index - start > 3 {
            return None;
        }
    }
    Some((value, index))
}

fn verify_strm_files(
    settings: &SeasonCompletionSettings,
    subscription: &Value,
    filename_season: i64,
    expected: &[i64],
) -> Result<(), String> {
    let root = settings.strm_root.trim();
    if root.is_empty() {
        return Err(
            "SmartStrm is enabled but [smartstrm].strm_root is empty; refusing to auto-complete"
                .to_string(),
        );
    }
    let directory = PathBuf::from(root)
        .join(show_directory_name(subscription))
        .join(format!("Season {}", directory_season(subscription)));
    let entries = std::fs::read_dir(&directory).map_err(|_| {
        format!(
            "SmartStrm directory is inaccessible: {}",
            directory.display()
        )
    })?;
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("strm") {
            continue;
        }
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            names.push(name.to_string());
        }
    }
    let present = episode_numbers_in_names(names.iter().map(String::as_str), filename_season);
    if let Some(missing) = expected.iter().find(|episode| !present.contains(episode)) {
        return Err(format!(
            "missing .strm file for episode {missing} in {}",
            directory.display()
        ));
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct ActiveTask {
    state: String,
    anime_name: String,
    season: Option<i64>,
    target_directory: String,
    source_url: String,
}

fn load_active_tasks(databases: &LegacyDbPaths) -> Result<Vec<ActiveTask>, String> {
    if !databases.task_mementos_db.exists() {
        return Ok(Vec::new());
    }
    let records = LegacyTaskMementoStore::new(&databases.task_mementos_db)
        .load_all()
        .map_err(|_| "could not read download tasks".to_string())?;
    let mut tasks = Vec::new();
    for record in records {
        if matches!(record.state.as_str(), "completed" | "failed" | "cancelled") {
            continue;
        }
        let payload: Value = serde_json::from_str(&record.payload_json).unwrap_or(Value::Null);
        let release = payload.get("release").cloned().unwrap_or(Value::Null);
        tasks.push(ActiveTask {
            state: record.state,
            anime_name: release
                .get("anime_name_override")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .or_else(|| release.get("anime_name").and_then(Value::as_str))
                .unwrap_or("")
                .to_string(),
            season: release.get("season").and_then(Value::as_i64),
            target_directory: payload
                .get("target_directory")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            source_url: release
                .get("source_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        });
    }
    Ok(tasks)
}

fn task_matches_subscription(task: &ActiveTask, subscription: &Value, directory: &str) -> bool {
    if !task.target_directory.is_empty() && task.target_directory == directory {
        return true;
    }
    let url = text_field(subscription, "url");
    if !task.source_url.is_empty() && task.source_url == url {
        return true;
    }
    let anime_name = text_field(subscription, "anime_name");
    let season = subscription
        .get("season")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    !task.anime_name.is_empty()
        && task.anime_name == anime_name
        && task.season == Some(season)
        && !matches!(task.state.as_str(), "completed" | "failed" | "cancelled")
}

pub fn seconds_until_next_check(
    now_hour: u32,
    now_minute: u32,
    now_second: u32,
    check: CheckTime,
) -> u64 {
    let now = now_hour * 3600 + now_minute * 60 + now_second;
    let target = check.hour * 3600 + check.minute * 60;
    if now < target {
        u64::from(target - now)
    } else {
        u64::from(24 * 3600 - now + target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 3, 20).unwrap()
    }

    fn episode(number: i64, air_date: &str) -> Value {
        json!({"episode_number": number, "air_date": air_date})
    }

    #[test]
    fn parse_check_time_accepts_hh_mm_and_rejects_invalid_values() {
        assert_eq!(
            parse_check_time("03:08"),
            Some(CheckTime { hour: 3, minute: 8 })
        );
        assert_eq!(
            parse_check_time("3:08"),
            Some(CheckTime { hour: 3, minute: 8 })
        );
        assert!(parse_check_time("24:00").is_none());
        assert!(parse_check_time("03:60").is_none());
        assert!(parse_check_time("0308").is_none());
    }

    #[test]
    fn missing_config_keys_use_enabled_true_and_0308() {
        let document = "[backend]\nhost = \"127.0.0.1\"\nport = 26666\n"
            .parse::<DocumentMut>()
            .unwrap();
        let settings = settings_from_document(&document);
        assert!(settings.enabled);
        assert_eq!(settings.check_time, "03:08");
        assert!(!settings.smartstrm_enabled);
        assert!(settings.strm_root.is_empty());
    }

    #[test]
    fn ended_series_with_aired_episodes_is_finished() {
        let series = json!({
            "status": "Ended",
            "next_episode_to_air": null,
            "last_episode_to_air": {"season_number": 1, "episode_number": 2}
        });
        let season = json!({"episodes": [episode(1, "2026-03-01"), episode(2, "2026-03-08")]});
        let decision = season_finished_on_tmdb(&series, &season, 1, today()).unwrap();
        assert!(decision.finished);
        assert_eq!(decision.episode_count, 2);
    }

    #[test]
    fn next_episode_in_current_season_is_not_finished() {
        let series = json!({
            "status": "Returning Series",
            "next_episode_to_air": {"season_number": 1, "episode_number": 3, "air_date": "2026-03-22"}
        });
        let season = json!({"episodes": [episode(1, "2026-03-01"), episode(2, "2026-03-08")]});
        let decision = season_finished_on_tmdb(&series, &season, 1, today()).unwrap();
        assert!(!decision.finished);
        assert!(decision.reason.contains("next_episode_to_air"));
    }

    #[test]
    fn future_air_date_is_not_finished() {
        let series = json!({"status": "Ended", "next_episode_to_air": null});
        let season = json!({"episodes": [episode(1, "2026-03-01"), episode(2, "2026-03-22")]});
        let decision = season_finished_on_tmdb(&series, &season, 1, today()).unwrap();
        assert!(!decision.finished);
    }

    #[test]
    fn returning_series_without_later_season_needs_air_date_buffer() {
        let series = json!({
            "status": "Returning Series",
            "next_episode_to_air": null,
            "last_episode_to_air": {"season_number": 1, "episode_number": 2}
        });
        let season = json!({"episodes": [episode(1, "2026-03-01"), episode(2, "2026-03-15")]});
        let too_soon = season_finished_on_tmdb(&series, &season, 1, today()).unwrap();
        assert!(!too_soon.finished);

        let later = NaiveDate::from_ymd_opt(2026, 3, 29).unwrap();
        let ready = season_finished_on_tmdb(&series, &season, 1, later).unwrap();
        assert!(ready.finished);
    }

    #[test]
    fn later_season_next_episode_marks_current_season_finished() {
        let series = json!({
            "status": "Returning Series",
            "next_episode_to_air": {"season_number": 2, "episode_number": 1, "air_date": "2026-07-01"}
        });
        let season = json!({"episodes": [episode(1, "2026-03-01"), episode(2, "2026-03-08")]});
        let decision = season_finished_on_tmdb(&series, &season, 1, today()).unwrap();
        assert!(decision.finished);
    }

    #[test]
    fn filename_parser_respects_filename_season() {
        assert_eq!(episode_from_filename("Show - S01E03.mp4", 1), Some(3));
        assert_eq!(episode_from_filename("Show - S06E12.strm", 6), Some(12));
        assert_eq!(episode_from_filename("Show - S01E03.mp4", 6), None);
    }

    #[test]
    fn seconds_until_next_check_wraps_to_the_following_day() {
        let check = CheckTime { hour: 3, minute: 8 };
        assert_eq!(seconds_until_next_check(3, 7, 0, check), 60);
        assert_eq!(seconds_until_next_check(3, 8, 0, check), 24 * 3600);
        assert_eq!(seconds_until_next_check(4, 0, 0, check), 23 * 3600 + 8 * 60);
    }
}
