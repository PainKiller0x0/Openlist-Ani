//! Rust replacement backend for OpenList-Ani.

pub mod auth;
pub mod config;
pub mod config_store;
pub mod download_service;
pub mod download_workflow;
pub mod http;
pub mod llm;
pub mod metadata;
pub mod mikan;
pub mod naming;
pub mod openlist;
pub mod release_parser;
pub mod rss;
pub mod rss_scan;
pub mod runtime;
pub mod season_completion;
pub mod storage;
pub mod task_controls;
pub mod temp_cleanup;
pub mod torrent;

pub use auth::AuthSettings;
pub use config::AppConfig;
pub use http::{AppState, router};
