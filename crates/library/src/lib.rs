//! Soundboard library management, audio file decoding, loudness normalization,
//! waveform generation, and cross-platform configuration persistence.

pub mod config;
pub mod decoder;
pub mod error;
pub mod model;
pub mod provider;
pub mod waveform;

pub use config::{AppConfig, AppPaths, ReplayTrackMode, atomic_write};
pub use decoder::{
    DecodedClip, LoudnessAnalysis, MAX_NORMALIZATION_GAIN, MIN_NORMALIZATION_GAIN,
    NORMALIZATION_PEAK_CEILING, SUPPORTED_AUDIO_EXTENSIONS, TARGET_LUFS, TARGET_SAMPLE_RATE,
    analyze_loudness, decode_audio_bytes, decode_audio_file, is_supported_audio_extension,
    resample_mono_to_48k,
};
pub use error::{LibraryError, Result};
pub use model::{
    ClipFilter, ClipUpdate, DEFAULT_CATEGORY, DEFAULT_WAVEFORM_BUCKETS, ImportMode, ImportOptions,
    SoundClip,
};
pub use provider::{LocalLibraryProvider, SoundProvider};
pub use waveform::{
    compute_waveform_minmax, compute_waveform_peaks, compute_waveform_peaks_normalized,
};
