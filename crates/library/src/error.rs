use std::path::PathBuf;
use thiserror::Error;
use uuid::Uuid;

/// Result alias for all operations in `crates/library`.
pub type Result<T> = std::result::Result<T, LibraryError>;

/// Errors produced by audio decoding, resampling, library management, or persistence.
#[derive(Debug, Error)]
pub enum LibraryError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("audio decode error: {0}")]
    Decode(String),

    #[error("audio resample error: {0}")]
    Resample(String),

    #[error("unsupported or missing audio track: {0}")]
    UnsupportedFormat(String),

    #[error("decoded audio contains no samples")]
    EmptyAudio,

    #[error("clip not found: {0}")]
    ClipNotFound(Uuid),

    #[error("invalid path: {0}")]
    InvalidPath(PathBuf),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("TOML serialization error: {0}")]
    TomlSerialize(#[from] toml::ser::Error),

    #[error("TOML deserialization error: {0}")]
    TomlDeserialize(#[from] toml::de::Error),

    #[error("could not resolve platform configuration/data directories")]
    DirectoriesUnavailable,
}
