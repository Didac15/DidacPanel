use aec3::api::config::EchoCanceller3Config;
use aec3::nodes::audio::AudioFormat;
use aec3::pipelines::linear::{self, LinearPipeline};
use serde::{Deserialize, Serialize};

use crate::error::DspError;
use crate::util::sanitize_slice;
use crate::{FRAME_SAMPLES_10MS, INTERNAL_SAMPLE_RATE};

/// Suppression aggressiveness preset for WebRTC AEC3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AecIntensity {
    /// Gentler residual echo suppression prioritizing near-end speech transparency.
    Low,
    /// Balanced WebRTC AEC3 reference defaults.
    #[default]
    Medium,
    /// More aggressive residual echo suppression for loud speakers / sensitive mics.
    High,
}

/// Construction-time and runtime configuration for the WebRTC AEC3 stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AecConfig {
    /// Enables or bypasses echo cancellation at runtime.
    pub enabled: bool,
    /// Suppression aggressiveness preset.
    pub intensity: AecIntensity,
    /// Enables WebRTC's pre-AEC high-pass filter (removes DC offset & low rumble).
    pub enable_high_pass_filter: bool,
    /// Enables WebRTC's 48 kHz full-band post-filter.
    pub enable_post_filter: bool,
    /// Enables AEC3's internal noise suppression (disabled by default so RNNoise is independent).
    pub enable_internal_noise_suppression: bool,
    /// Enables AEC3's internal AGC2 (disabled by default so Gain + Limiter are independent).
    pub enable_internal_agc2: bool,
    /// Initial external render-to-capture delay hint in milliseconds (`0..=500`).
    pub initial_delay_ms: i32,
}

impl Default for AecConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            intensity: AecIntensity::Medium,
            enable_high_pass_filter: true,
            enable_post_filter: true,
            enable_internal_noise_suppression: false,
            enable_internal_agc2: false,
            initial_delay_ms: 0,
        }
    }
}

/// Real-time WebRTC AEC3 processor operating on 10 ms mono frames (`480` samples @ `48 kHz`).
///
/// Internally pre-builds one `LinearPipeline` per [`AecIntensity`] preset so switching intensity
/// at runtime requires ZERO heap allocations on the real-time audio thread.
///
/// Note: Because `aec3::pipelines::linear::LinearPipeline` is `!Send` (single-threaded graph
/// runtime), construct `AecProcessor` (or `DspEngine`) directly on the real-time audio thread.
pub struct AecProcessor {
    pipelines: [LinearPipeline; 3],
    active_intensity: AecIntensity,
    enabled: bool,
    delay_ms: i32,
}

impl AecProcessor {
    /// Creates and warms up the WebRTC AEC3 processor on the current thread.
    pub fn new(config: &AecConfig) -> Result<Self, DspError> {
        let low = build_pipeline(config, AecIntensity::Low)?;
        let medium = build_pipeline(config, AecIntensity::Medium)?;
        let high = build_pipeline(config, AecIntensity::High)?;

        let mut proc = Self {
            pipelines: [low, medium, high],
            active_intensity: config.intensity,
            enabled: config.enabled,
            delay_ms: config.initial_delay_ms.clamp(0, 500),
        };

        // Prime thread-local buffer pools inside `aec3` with two silent frames so steady-state
        // RT frames reuse pooled buffers cleanly.
        let silence = [0.0_f32; FRAME_SAMPLES_10MS];
        let mut scratch = [0.0_f32; FRAME_SAMPLES_10MS];
        for p in &mut proc.pipelines {
            let _ = p.handle_render_frame(&silence);
            let _ = p.process_capture_frame(&silence, &mut scratch);
            let _ = p.reset_aec3();
        }

        Ok(proc)
    }

    #[inline]
    fn intensity_index(intensity: AecIntensity) -> usize {
        match intensity {
            AecIntensity::Low => 0,
            AecIntensity::Medium => 1,
            AecIntensity::High => 2,
        }
    }

    #[inline]
    fn active_pipeline_mut(&mut self) -> &mut LinearPipeline {
        &mut self.pipelines[Self::intensity_index(self.active_intensity)]
    }

    /// Returns whether AEC3 is currently enabled.
    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Returns the currently selected AEC3 intensity preset.
    #[inline]
    pub fn intensity(&self) -> AecIntensity {
        self.active_intensity
    }

    /// Returns the currently configured external delay hint in milliseconds.
    #[inline]
    pub fn delay_ms(&self) -> i32 {
        self.delay_ms
    }

    /// Toggles AEC3 on or off at runtime without allocations.
    ///
    /// Transitioning from disabled to enabled resets the adaptive filter so stale coefficients
    /// do not corrupt the first frames.
    pub fn set_enabled(&mut self, enabled: bool) {
        if enabled && !self.enabled {
            let _ = self.active_pipeline_mut().reset_aec3();
        }
        self.enabled = enabled;
    }

    /// Switches AEC3 suppression intensity at runtime without allocations.
    pub fn set_intensity(&mut self, intensity: AecIntensity) {
        if intensity != self.active_intensity {
            self.active_intensity = intensity;
            let delay = self.delay_ms;
            let p = self.active_pipeline_mut();
            let _ = p.reset_aec3();
            let _ = p.set_delay_ms(delay);
        }
    }

    /// Updates the external render-to-capture delay hint in milliseconds (`0..=500`).
    pub fn set_delay_ms(&mut self, delay_ms: i32) {
        let clamped = delay_ms.clamp(0, 500);
        if clamped != self.delay_ms {
            self.delay_ms = clamped;
            for p in &mut self.pipelines {
                let _ = p.set_delay_ms(clamped);
            }
        }
    }

    /// Resets the active AEC3 filter state without allocations.
    pub fn reset(&mut self) {
        let p = self.active_pipeline_mut();
        let _ = p.reset_aec3();
        let _ = p.reset_high_pass();
        let _ = p.reset_post_filter();
    }

    /// Feeds one 10 ms speaker reference frame and processes one 10 ms microphone capture frame.
    ///
    /// Both input slices must contain normalized `[-1.0, 1.0]` `f32` audio at `48 kHz`.
    /// When AEC is disabled, copies `capture` directly to `output`. Never panics.
    pub fn process_frame(
        &mut self,
        render_ref: &[f32; FRAME_SAMPLES_10MS],
        capture: &[f32; FRAME_SAMPLES_10MS],
        output: &mut [f32; FRAME_SAMPLES_10MS],
    ) {
        if !self.enabled {
            output.copy_from_slice(capture);
            sanitize_slice(output);
            return;
        }

        let pipeline = self.active_pipeline_mut();
        if pipeline.handle_render_frame(render_ref).is_err() {
            output.copy_from_slice(capture);
            sanitize_slice(output);
            return;
        }

        match pipeline.process_capture_frame(capture, output) {
            Ok(true) => sanitize_slice(output),
            Ok(false) | Err(_) => {
                output.copy_from_slice(capture);
                sanitize_slice(output);
            }
        }
    }
}

fn build_aec3_config(intensity: AecIntensity) -> EchoCanceller3Config {
    let mut cfg = EchoCanceller3Config::default();
    match intensity {
        AecIntensity::Low => {
            cfg.suppressor.normal_tuning.mask_lf.enr_transparent = 0.45;
            cfg.suppressor.normal_tuning.mask_lf.enr_suppress = 0.65;
            cfg.suppressor.normal_tuning.mask_hf.enr_transparent = 0.12;
            cfg.suppressor.normal_tuning.mask_hf.enr_suppress = 0.22;
            cfg.suppressor.normal_tuning.max_dec_factor_lf = 0.40;
            cfg.suppressor.nearend_tuning.mask_lf.enr_transparent = 1.25;
            cfg.suppressor.nearend_tuning.mask_lf.enr_suppress = 1.35;
        }
        AecIntensity::Medium => {
            // Standard WebRTC AEC3 reference tuning.
        }
        AecIntensity::High => {
            cfg.suppressor.normal_tuning.mask_lf.enr_transparent = 0.15;
            cfg.suppressor.normal_tuning.mask_lf.enr_suppress = 0.25;
            cfg.suppressor.normal_tuning.mask_hf.enr_transparent = 0.04;
            cfg.suppressor.normal_tuning.mask_hf.enr_suppress = 0.07;
            cfg.suppressor.normal_tuning.max_dec_factor_lf = 0.15;
            cfg.suppressor.nearend_tuning.mask_lf.enr_transparent = 0.85;
            cfg.suppressor.nearend_tuning.mask_lf.enr_suppress = 0.95;
            cfg.suppressor.conservative_hf_suppression = true;
        }
    }
    cfg.validate();
    cfg
}

fn build_pipeline(config: &AecConfig, intensity: AecIntensity) -> Result<LinearPipeline, DspError> {
    let fmt = AudioFormat::ten_ms(INTERNAL_SAMPLE_RATE, 1);
    let aec_cfg = build_aec3_config(intensity);
    linear::builder(fmt, fmt)
        .aec3_config(aec_cfg)
        .enable_high_pass_filter(config.enable_high_pass_filter)
        .enable_post_filter(config.enable_post_filter)
        .enable_noise_suppression(config.enable_internal_noise_suppression)
        .enable_gain_controller2(config.enable_internal_agc2)
        .initial_delay_ms(config.initial_delay_ms.clamp(0, 500))
        .build()
        .map_err(|e| DspError::AecInit(e.to_string()))
}
