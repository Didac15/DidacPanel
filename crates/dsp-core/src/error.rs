use thiserror::Error;

/// Errors returned by non-real-time DSP setup, control, or export operations.
#[derive(Debug, Error)]
pub enum DspError {
    /// Failed to initialize the WebRTC AEC3 pipeline.
    #[error("failed to initialize AEC3 pipeline: {0}")]
    AecInit(String),

    /// Failed to initialize the Rubato adaptive resampler.
    #[error("failed to initialize adaptive resampler: {0}")]
    ResamplerInit(String),

    /// Invalid configuration parameter supplied by caller.
    #[error("invalid DSP configuration: {0}")]
    InvalidConfig(String),

    /// Lock-free command queue between UI and RT audio thread is full.
    #[error("real-time command queue is full")]
    QueueFull,

    /// Requested replay trim or export range is invalid.
    #[error("invalid time range [{start_secs:.3}s, {end_secs:.3}s] for clip of {max_secs:.3}s")]
    InvalidRange {
        start_secs: f32,
        end_secs: f32,
        max_secs: f32,
    },

    /// Attempted to trim or export an empty replay snapshot.
    #[error("replay snapshot contains no audio samples")]
    EmptyReplay,

    /// WAV encoding or file export error.
    #[error("WAV export error: {0}")]
    WavExport(String),

    /// Underlying filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
