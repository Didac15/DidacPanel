//! OS-agnostic real-time audio DSP engine, WebRTC AEC3, RNNoise, adaptive clock-drift resampler,
//! 30-second Instant Replay buffer, post-AEC lock-free soundboard mixer, and atomic telemetry.

pub mod aec;
pub mod dynamics;
pub mod engine;
pub mod error;
pub mod mixer;
pub mod replay;
pub mod resampler;
pub mod rnnoise;
pub mod telemetry;
pub mod util;

/// Canonical internal audio sample rate (`48_000 Hz`).
pub const INTERNAL_SAMPLE_RATE: u32 = 48_000;

/// Canonical 10 ms frame size at 48 kHz (`480` samples per channel).
pub const FRAME_SAMPLES_10MS: usize = 480;

pub use aec::{AecConfig, AecIntensity, AecProcessor};
pub use dynamics::{NoiseGate, PeakLimiter, SmoothedGain};
pub use engine::{
    DspCommand, DspControlHandle, DspEngine, DspParams, DspRtEndpoints, DspUiHandles,
    create_dsp_channels,
};
pub use error::DspError;
pub use mixer::{ClipSamples, MAX_VOICES, MixerCommand, MixerHandle, SoundboardMixer};
pub use replay::{
    InstantReplayBuffer, REPLAY_CAPACITY_SAMPLES, REPLAY_DURATION_SECS, ReplayFrame,
    ReplaySnapshot, ReplayTrackMode, ReplayWavFormat, compute_waveform_peaks,
};
pub use resampler::{AdaptiveResampler, DriftControlConfig, ResamplerStepInfo};
pub use rnnoise::RnnoiseProcessor;
pub use telemetry::{
    AB_TEST_CAPACITY_SAMPLES, AB_TEST_DURATION_SECS, AB_TEST_FRAMES, AbTestFrame, AbTestRecorder,
    AtomicMeters, ChannelMeter, MeterSnapshot,
};
pub use util::{DB_FLOOR, compute_peak_rms_dbfs, db_to_linear, linear_to_db};
