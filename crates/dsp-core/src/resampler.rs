use audioadapter_buffers::direct::InterleavedSlice;
use rtrb::{Consumer, Producer};
use rubato::{
    Adjustable, Async, FixedAsync, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};

use crate::error::DspError;
use crate::util::sanitize_sample;

/// Maximum relative ratio adjustment allowed by the underlying Rubato resampler.
const MAX_RUBATO_REL_RATIO: f64 = 1.05;

/// Configuration for the PI adaptive clock-drift compensation controller.
#[derive(Debug, Clone, Copy)]
pub struct DriftControlConfig {
    /// Target ring-buffer fill level in samples (typically 20-40 ms at the variable side's rate).
    pub target_fill_samples: usize,
    /// Proportional gain (ratio shift per normalized fill error).
    pub kp: f64,
    /// Integral gain (ratio shift per second of sustained normalized fill error).
    pub ki: f64,
    /// Maximum relative drift correction (e.g. `0.02` = ±2%, i.e., ±20,000 ppm).
    pub max_drift_ratio: f64,
    /// Exponential low-pass smoothing factor (`0.0..=1.0`) applied to observed ring fill.
    pub fill_smoothing: f64,
}

impl DriftControlConfig {
    /// Sensible default drift controller tuned for a given stream sample rate (30 ms target fill).
    pub fn for_sample_rate(sample_rate: u32) -> Self {
        let sr = sample_rate.max(8_000) as usize;
        Self {
            target_fill_samples: (sr * 30) / 1000,
            kp: 0.004,
            ki: 0.0008,
            max_drift_ratio: 0.02,
            fill_smoothing: 0.15,
        }
    }
}

/// Telemetry returned by an adaptive resampler step.
#[derive(Debug, Clone, Copy, Default)]
pub struct ResamplerStepInfo {
    /// Number of input samples consumed from the ring buffer / scratch buffer.
    pub input_consumed: usize,
    /// Number of output samples produced.
    pub output_produced: usize,
    /// Current relative resampling ratio (`1.0` = nominal).
    pub relative_ratio: f64,
    /// True if an underflow occurred and silence padding was inserted.
    pub underflowed: bool,
    /// True if an overflow occurred and excess buffered samples were trimmed/dropped.
    pub overflowed: bool,
}

/// Real-time-safe asynchronous resampler with PI adaptive clock-drift compensation.
///
/// Wraps `rubato::Async<f32>` (mono, anti-aliased sinc interpolation) with pre-allocated scratch
/// buffers so **zero heap allocations** occur during steady-state RT audio processing.
///
/// Two modes are supported:
/// - **Input mode** ([`AdaptiveResampler::new_input`], `FixedAsync::Output`): pulls variable-sized
///   chunks from a capture/loopback `rtrb::Consumer<f32>` at `input_rate` and always produces
///   exactly `output_chunk_size` samples (e.g. `480`) at `output_rate` (e.g. `48_000 Hz`).
/// - **Output mode** ([`AdaptiveResampler::new_output`], `FixedAsync::Input`): accepts exactly
///   `input_chunk_size` samples (e.g. `480`) at `input_rate` (`48_000 Hz`) and pushes resampled
///   audio into a render `rtrb::Producer<f32>` at `output_rate`.
pub struct AdaptiveResampler {
    resampler: Async<f32>,
    fixed: FixedAsync,
    input_rate: u32,
    output_rate: u32,
    nominal_ratio: f64,
    in_scratch: Vec<f32>,
    out_scratch: Vec<f32>,
    drift_cfg: DriftControlConfig,
    drift_enabled: bool,
    filtered_fill: f64,
    fill_initialized: bool,
    integral_err: f64,
    current_rel_ratio: f64,
    underflow_count: u64,
    overflow_count: u64,
}

impl AdaptiveResampler {
    /// Creates an input-side resampler (`FixedAsync::Output`) that pulls from an arbitrary
    /// `input_rate` capture/loopback stream and produces fixed `output_chunk_size` frames
    /// (typically `480` samples @ `48_000 Hz`).
    pub fn new_input(
        input_rate: u32,
        output_rate: u32,
        output_chunk_size: usize,
        drift_cfg: DriftControlConfig,
    ) -> Result<Self, DspError> {
        Self::build(
            input_rate,
            output_rate,
            output_chunk_size,
            FixedAsync::Output,
            drift_cfg,
        )
    }

    /// Creates an output-side resampler (`FixedAsync::Input`) that consumes fixed
    /// `input_chunk_size` frames (typically `480` samples @ `48_000 Hz`) and pushes resampled
    /// audio to an arbitrary `output_rate` render stream.
    pub fn new_output(
        input_rate: u32,
        output_rate: u32,
        input_chunk_size: usize,
        drift_cfg: DriftControlConfig,
    ) -> Result<Self, DspError> {
        Self::build(
            input_rate,
            output_rate,
            input_chunk_size,
            FixedAsync::Input,
            drift_cfg,
        )
    }

    fn build(
        input_rate: u32,
        output_rate: u32,
        fixed_chunk_size: usize,
        fixed: FixedAsync,
        mut drift_cfg: DriftControlConfig,
    ) -> Result<Self, DspError> {
        if input_rate == 0 || output_rate == 0 || fixed_chunk_size == 0 {
            return Err(DspError::InvalidConfig(format!(
                "invalid resampler parameters: in={input_rate}, out={output_rate}, chunk={fixed_chunk_size}"
            )));
        }

        drift_cfg.max_drift_ratio = drift_cfg.max_drift_ratio.clamp(0.0001, 0.045);
        drift_cfg.fill_smoothing = drift_cfg.fill_smoothing.clamp(0.01, 1.0);
        if drift_cfg.target_fill_samples == 0 {
            let ref_rate = match fixed {
                FixedAsync::Output => input_rate,
                FixedAsync::Input => output_rate,
            };
            drift_cfg.target_fill_samples = ((ref_rate as usize) * 30) / 1000;
        }

        let nominal_ratio = output_rate as f64 / input_rate as f64;
        // Anti-aliased sinc resampler: fast enough for <0.05 ms/frame in release while cleanly
        // preventing aliasing when downsampling (e.g., 96 kHz -> 48 kHz).
        let sinc_params = SincInterpolationParameters {
            sinc_len: 64,
            f_cutoff: Some(0.94),
            oversampling_factor: 128,
            interpolation: SincInterpolationType::Linear,
            window: WindowFunction::BlackmanHarris2,
        };

        let resampler = Async::<f32>::new_sinc(
            nominal_ratio,
            MAX_RUBATO_REL_RATIO,
            &sinc_params,
            fixed_chunk_size,
            1,
            fixed,
        )
        .map_err(|e| DspError::ResamplerInit(e.to_string()))?;

        let in_max = resampler.input_frames_max().max(fixed_chunk_size) + 16;
        let out_max = resampler.output_frames_max().max(fixed_chunk_size) + 16;

        Ok(Self {
            resampler,
            fixed,
            input_rate,
            output_rate,
            nominal_ratio,
            in_scratch: vec![0.0_f32; in_max],
            out_scratch: vec![0.0_f32; out_max],
            drift_cfg,
            drift_enabled: true,
            filtered_fill: drift_cfg.target_fill_samples as f64,
            fill_initialized: false,
            integral_err: 0.0,
            current_rel_ratio: 1.0,
            underflow_count: 0,
            overflow_count: 0,
        })
    }

    /// Enables or disables adaptive drift compensation.
    pub fn set_drift_compensation_enabled(&mut self, enabled: bool) {
        self.drift_enabled = enabled;
        if !enabled {
            self.integral_err = 0.0;
            self.current_rel_ratio = 1.0;
            let _ = self.resampler.set_resample_ratio_relative(1.0, true);
        }
    }

    /// Resets the resampler filter memory and PI controller state.
    pub fn reset(&mut self) {
        self.resampler.reset();
        self.integral_err = 0.0;
        self.current_rel_ratio = 1.0;
        self.fill_initialized = false;
        self.filtered_fill = self.drift_cfg.target_fill_samples as f64;
    }

    /// Returns the configured input sample rate.
    #[inline]
    pub fn input_rate(&self) -> u32 {
        self.input_rate
    }

    /// Returns the configured output sample rate.
    #[inline]
    pub fn output_rate(&self) -> u32 {
        self.output_rate
    }

    /// Returns the nominal resampling ratio (`output_rate / input_rate`).
    #[inline]
    pub fn nominal_ratio(&self) -> f64 {
        self.nominal_ratio
    }

    /// Returns the current relative drift ratio (`1.0` = nominal).
    #[inline]
    pub fn current_relative_ratio(&self) -> f64 {
        self.current_rel_ratio
    }

    /// Returns the total number of buffer underflows observed.
    #[inline]
    pub fn underflow_count(&self) -> u64 {
        self.underflow_count
    }

    /// Returns the total number of buffer overflows observed.
    #[inline]
    pub fn overflow_count(&self) -> u64 {
        self.overflow_count
    }

    /// Updates the PI clock-drift controller from the observed ring buffer fill level.
    ///
    /// Both input-pull (`FixedAsync::Output`) and output-push (`FixedAsync::Input`) share the
    /// same control sign:
    /// - `fill > target` -> buffer too full -> decrease `out/in` ratio (`rel_ratio < 1.0`)
    ///   so input pulls consume MORE samples or output pushes emit FEWER samples.
    /// - `fill < target` -> buffer draining -> increase `out/in` ratio (`rel_ratio > 1.0`).
    fn update_drift_controller(&mut self, observed_fill: usize, dt_secs: f64) {
        if !self.drift_enabled {
            return;
        }
        let fill = observed_fill as f64;
        if !self.fill_initialized {
            self.filtered_fill = fill;
            self.fill_initialized = true;
        } else {
            let a = self.drift_cfg.fill_smoothing;
            self.filtered_fill += a * (fill - self.filtered_fill);
        }

        let target = self.drift_cfg.target_fill_samples.max(1) as f64;
        let norm_err = (self.filtered_fill - target) / target;

        // Clamp integrator to prevent windup during startup/underrun transients.
        let max_drift = self.drift_cfg.max_drift_ratio;
        let ki = self.drift_cfg.ki;
        if ki > 0.0 {
            let max_i = (max_drift * 0.85) / ki;
            self.integral_err = (self.integral_err + norm_err * dt_secs).clamp(-max_i, max_i);
        }

        let adjustment = -(self.drift_cfg.kp * norm_err + ki * self.integral_err);
        let rel_ratio = (1.0 + adjustment).clamp(1.0 - max_drift, 1.0 + max_drift);
        self.current_rel_ratio = rel_ratio;

        let _ = self.resampler.set_resample_ratio_relative(rel_ratio, true);
    }

    /// **Input mode (`FixedAsync::Output`)**: pulls audio from `consumer` and writes exactly
    /// `output.len()` resampled samples at `output_rate` (must equal `output_chunk_size`).
    ///
    /// Strictly zero-allocation and zero-panic.
    pub fn pull_from_ring(
        &mut self,
        consumer: &mut Consumer<f32>,
        output: &mut [f32],
    ) -> ResamplerStepInfo {
        if self.fixed != FixedAsync::Output {
            output.fill(0.0);
            return ResamplerStepInfo::default();
        }

        let capacity = consumer.buffer().capacity();
        let mut available = consumer.slots();
        let mut overflowed = false;

        // Hard overflow guard: if the upstream ring exceeds 85% capacity, trim excess oldest
        // samples back toward target so latency never runs away.
        let high_water = ((capacity as f64) * 0.85) as usize;
        let target = self.drift_cfg.target_fill_samples.min(capacity / 2);
        if capacity > 0 && available > high_water && available > target {
            let to_drop = available - target;
            if let Ok(chunk) = consumer.read_chunk(to_drop) {
                chunk.commit_all();
                available = consumer.slots();
                overflowed = true;
                self.overflow_count += 1;
            }
        }

        let dt_secs = output.len() as f64 / self.output_rate as f64;
        self.update_drift_controller(available, dt_secs);

        let needed_in = self.resampler.input_frames_next();
        let expected_out = self.resampler.output_frames_next();

        if needed_in > self.in_scratch.len()
            || expected_out > self.out_scratch.len()
            || output.len() < expected_out
        {
            output.fill(0.0);
            return ResamplerStepInfo {
                relative_ratio: self.current_rel_ratio,
                overflowed,
                ..ResamplerStepInfo::default()
            };
        }

        let mut underflowed = false;
        let (read_slice, rest_slice) =
            consumer.pop_partial_slice(&mut self.in_scratch[..needed_in]);
        let read_count = read_slice.len();
        if !rest_slice.is_empty() {
            rest_slice.fill(0.0);
            underflowed = true;
            self.underflow_count += 1;
        }
        for s in &mut self.in_scratch[..read_count] {
            *s = sanitize_sample(*s);
        }

        let (consumed, produced) =
            match InterleavedSlice::new(&self.in_scratch[..needed_in], 1, needed_in) {
                Ok(in_adapter) => {
                    match InterleavedSlice::new_mut(
                        &mut self.out_scratch[..expected_out],
                        1,
                        expected_out,
                    ) {
                        Ok(mut out_adapter) => {
                            match self.resampler.process_into_buffer(
                                &in_adapter,
                                &mut out_adapter,
                                None,
                            ) {
                                Ok(counts) => counts,
                                Err(_) => {
                                    self.out_scratch[..expected_out].fill(0.0);
                                    (needed_in, expected_out)
                                }
                            }
                        }
                        Err(_) => {
                            self.out_scratch[..expected_out].fill(0.0);
                            (needed_in, expected_out)
                        }
                    }
                }
                Err(_) => {
                    self.out_scratch[..expected_out].fill(0.0);
                    (needed_in, expected_out)
                }
            };

        let copy_len = produced.min(output.len());
        for i in 0..copy_len {
            output[i] = sanitize_sample(self.out_scratch[i]);
        }
        if copy_len < output.len() {
            output[copy_len..].fill(0.0);
        }

        ResamplerStepInfo {
            input_consumed: consumed,
            output_produced: copy_len,
            relative_ratio: self.current_rel_ratio,
            underflowed,
            overflowed,
        }
    }

    /// **Output mode (`FixedAsync::Input`)**: resamples `input` (length must match
    /// `input_chunk_size`) at `input_rate` and pushes the resulting samples into `producer`
    /// at `output_rate` while tracking `producer`'s fill level to compensate clock drift.
    ///
    /// Strictly zero-allocation and zero-panic.
    pub fn push_to_ring(
        &mut self,
        input: &[f32],
        producer: &mut Producer<f32>,
    ) -> ResamplerStepInfo {
        if self.fixed != FixedAsync::Input {
            return ResamplerStepInfo::default();
        }

        let capacity = producer.buffer().capacity();
        let free_slots = producer.slots();
        let current_fill = capacity.saturating_sub(free_slots);

        let dt_secs = input.len() as f64 / self.input_rate as f64;
        self.update_drift_controller(current_fill, dt_secs);

        let needed_in = self.resampler.input_frames_next();
        let expected_out = self.resampler.output_frames_next();

        if needed_in > self.in_scratch.len()
            || expected_out > self.out_scratch.len()
            || input.len() < needed_in
        {
            return ResamplerStepInfo {
                relative_ratio: self.current_rel_ratio,
                ..ResamplerStepInfo::default()
            };
        }

        for i in 0..needed_in {
            self.in_scratch[i] = sanitize_sample(input[i]);
        }

        let (consumed, produced) =
            match InterleavedSlice::new(&self.in_scratch[..needed_in], 1, needed_in) {
                Ok(in_adapter) => {
                    match InterleavedSlice::new_mut(
                        &mut self.out_scratch[..expected_out],
                        1,
                        expected_out,
                    ) {
                        Ok(mut out_adapter) => self
                            .resampler
                            .process_into_buffer(&in_adapter, &mut out_adapter, None)
                            .unwrap_or_default(),
                        Err(_) => (0, 0),
                    }
                }
                Err(_) => (0, 0),
            };

        for s in &mut self.out_scratch[..produced] {
            *s = sanitize_sample(*s);
        }

        let (written_slice, _) = producer.push_partial_slice(&self.out_scratch[..produced]);
        let written = written_slice.len();
        let overflowed = written < produced;
        if overflowed {
            self.overflow_count += 1;
        }

        ResamplerStepInfo {
            input_consumed: consumed,
            output_produced: written,
            relative_ratio: self.current_rel_ratio,
            underflowed: false,
            overflowed,
        }
    }
}
