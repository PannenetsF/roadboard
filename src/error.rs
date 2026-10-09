//! Crate-wide error types.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum RoadError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("json: {0}")]
    Json(#[from] serde_json::Error),

    #[error("toml: {0}")]
    Toml(#[from] toml::de::Error),

    #[error("stale roadmap edit: {0}")]
    Stale(String),

    #[error("node not found: {0}")]
    NotFound(String),

    #[error("node has no id yet: {0}")]
    NoId(String),

    #[error("obsidian gateway: {0}")]
    Gateway(String),

    #[error("herdr cli: {0}")]
    Herdr(String),

    #[error("dispatch rejected: {0}")]
    Dispatch(String),

    #[error("protocol: {0}")]
    Protocol(String),

    #[error("{0}")]
    Other(String),
}

pub type RoadResult<T> = Result<T, RoadError>;

impl RoadError {
    pub fn other(msg: impl Into<String>) -> Self {
        RoadError::Other(msg.into())
    }
}
