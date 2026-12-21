use crate::INTERNAL_SAMPLE_RATE;
use crate::util::{db_to_linear, linear_to_db, sanitize_sample, time_constant_alpha};

/// Per-sample exponentially smoothed linear gain stage (click-free dB/mute transitions).
#[derive(Debug, Clone)]
pub struct SmoothedGain {
    current: f32,
    target: f32,
    alpha: f32,
}

impl SmoothedGain {
    /// Creates a new smoothed gain starting at `initial_linear` with smoothing time `smooth_ms`.
    pub fn new(initial_linear: f32, smooth_ms: f32, sample_rate: u32) -> Self {
        let init = if initial_linear.is_finite() && initial_linear >= 0.0 {
            initial_linear
        } else {
            1.0
        };
        Self {
            current: init,
            target: init,
            alpha: time_constant_alpha(smooth_ms, sample_rate as f32),
        }
    }

    /// Sets the target gain from decibels (clamped to `[-80.0, 24.0]` dB).
    #[inline]
    pub fn set_target_db(&mut self, db: f32) {
        let clamped = if db.is_finite() {
            db.clamp(-80.0, 24.0)
        } else {
            0.0
        };
        self.target = db_to_linear(clamped);
    }

    /// Sets the target linear gain directly (clamped to `[0.0, 16.0]`).
    #[inline]
    pub fn set_target_linear(&mut self, linear: f32) {
        self.target = if linear.is_finite() {
            linear.clamp(0.0, 16.0)
        } else {
            1.0
        };
    }

    /// Advances the smoother by one sample and returns the current linear gain.
    #[inline]
    pub fn next_gain(&mut self) -> f32 {
        self.current += self.alpha * (self.target - self.current);
        if (self.target - self.current).abs() < 1.0e-7 {
            self.current = self.target;
        }
        self.current
    }

    /// Applies the smoothed gain in place to a slice of audio samples.
    #[inline]
    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        if (self.current - self.target).abs() < 1.0e-7 && (self.target - 1.0).abs() < 1.0e-7 {
            return;
        }
        for s in samples.iter_mut() {
            let g = self.next_gain();
            *s = sanitize_sample(*s) * g;
        }
    }

    /// Returns the current smoothed linear gain.
    #[inline]
    pub fn current(&self) -> f32 {
        self.current
    }
}

/// Real-time noise gate with hysteresis, hold time, and smooth attack/release ramps.
#[derive(Debug, Clone)]
pub struct NoiseGate {
    sample_rate: f32,
    open_threshold_lin: f32,
    close_threshold_lin: f32,
    attack_alpha: f32,
    release_alpha: f32,
    env_attack_alpha: f32,
    env_release_alpha: f32,
    hold_samples: u32,
    hold_counter: u32,
    envelope: f32,
    gain: f32,
    is_open: bool,
}

impl NoiseGate {
    /// Creates a new noise gate configured in dBFS and milliseconds.
    pub fn new(
        threshold_db: f32,
        hysteresis_db: f32,
        attack_ms: f32,
        release_ms: f32,
        hold_ms: f32,
        sample_rate: u32,
    ) -> Self {
        let sr = (sample_rate.max(8_000)) as f32;
        let mut gate = Self {
            sample_rate: sr,
            open_threshold_lin: 0.0,
            close_threshold_lin: 0.0,
            attack_alpha: 1.0,
            release_alpha: 1.0,
            env_attack_alpha: time_constant_alpha(2.0, sr),
            env_release_alpha: time_constant_alpha(25.0, sr),
            hold_samples: 0,
            hold_counter: 0,
            envelope: 0.0,
            gain: 0.0,
            is_open: false,
        };
        gate.configure(threshold_db, hysteresis_db, attack_ms, release_ms, hold_ms);
        gate
    }

    /// Updates gate thresholds and timing constants without allocations.
    pub fn configure(
        &mut self,
        threshold_db: f32,
        hysteresis_db: f32,
        attack_ms: f32,
        release_ms: f32,
        hold_ms: f32,
    ) {
        let open_db = if threshold_db.is_finite() {
            threshold_db.clamp(-96.0, 0.0)
        } else {
            -45.0
        };
        let hyst = if hysteresis_db.is_finite() {
            hysteresis_db.clamp(0.0, 24.0)
        } else {
            4.0
        };
        let close_db = (open_db - hyst).max(-110.0);

        self.open_threshold_lin = db_to_linear(open_db);
        self.close_threshold_lin = db_to_linear(close_db);
        self.attack_alpha = time_constant_alpha(attack_ms.clamp(0.2, 200.0), self.sample_rate);
        self.release_alpha = time_constant_alpha(release_ms.clamp(5.0, 1_500.0), self.sample_rate);
        let hold_ms_clamped = if hold_ms.is_finite() {
            hold_ms.clamp(0.0, 500.0)
        } else {
            40.0
        };
        self.hold_samples = ((hold_ms_clamped * 0.001) * self.sample_rate) as u32;
    }

    /// Processes a frame in place and returns the ending gate gain (`0.0..=1.0`).
    #[inline]
    pub fn process_in_place(&mut self, samples: &mut [f32]) -> f32 {
        for s in samples.iter_mut() {
            let x = sanitize_sample(*s);
            let level = x.abs();

            // Peak-tracking envelope detector with fast attack and smooth release.
            let env_alpha = if level > self.envelope {
                self.env_attack_alpha
            } else {
                self.env_release_alpha
            };
            self.envelope += env_alpha * (level - self.envelope);

            // Hysteresis + hold state machine.
            if self.is_open {
                if self.envelope >= self.close_threshold_lin {
                    self.hold_counter = self.hold_samples;
                } else if self.hold_counter > 0 {
                    self.hold_counter -= 1;
                } else {
                    self.is_open = false;
                }
            } else if self.envelope >= self.open_threshold_lin {
                self.is_open = true;
                self.hold_counter = self.hold_samples;
            }

            // Click-free gain smoothing.
            let target_gain = if self.is_open { 1.0 } else { 0.0 };
            let g_alpha = if target_gain > self.gain {
                self.attack_alpha
            } else {
                self.release_alpha
            };
            self.gain += g_alpha * (target_gain - self.gain);
            if self.gain < 1.0e-6 && !self.is_open {
                self.gain = 0.0;
            }

            *s = x * self.gain;
        }
        self.gain
    }

    /// Resets the internal envelope and gain state.
    pub fn reset(&mut self) {
        self.envelope = 0.0;
        self.gain = 0.0;
        self.is_open = false;
        self.hold_counter = 0;
    }

    /// Returns the most recent linear gate gain (`0.0..=1.0`).
    #[inline]
    pub fn current_gain(&self) -> f32 {
        self.gain
    }
}

/// Real-time anti-clipping brickwall peak limiter with smooth gain reduction and NaN sanitization.
///
/// Guarantees every output sample is strictly finite and within `[-1.0, 1.0]`.
#[derive(Debug, Clone)]
pub struct PeakLimiter {
    ceiling_lin: f32,
    attack_alpha: f32,
    release_alpha: f32,
    gain: f32,
    last_min_gain: f32,
}

impl PeakLimiter {
    /// Creates a new limiter with ceiling in dBFS (e.g. `-0.5` dBFS) and release time in ms.
    pub fn new(ceiling_db: f32, release_ms: f32, sample_rate: u32) -> Self {
        let sr = (sample_rate.max(8_000)) as f32;
        let mut limiter = Self {
            ceiling_lin: 0.944,
            attack_alpha: time_constant_alpha(0.3, sr),
            release_alpha: time_constant_alpha(release_ms.clamp(10.0, 500.0), sr),
            gain: 1.0,
            last_min_gain: 1.0,
        };
        limiter.set_ceiling_db(ceiling_db);
        limiter
    }

    /// Creates a default limiter for 48 kHz (`-0.5` dBFS ceiling, 60 ms release).
    pub fn default_48k() -> Self {
        Self::new(-0.5, 60.0, INTERNAL_SAMPLE_RATE)
    }

    /// Sets the limiter ceiling in dBFS (clamped to `[-12.0, 0.0]` dBFS).
    #[inline]
    pub fn set_ceiling_db(&mut self, ceiling_db: f32) {
        let clamped_db = if ceiling_db.is_finite() {
            ceiling_db.clamp(-12.0, 0.0)
        } else {
            -0.5
        };
        self.ceiling_lin = db_to_linear(clamped_db).clamp(0.25, 1.0);
    }

    /// Processes a frame in place when `enabled` is true; when `enabled` is false, still
    /// sanitizes `NaN`/`Inf` and hard-clamps to `[-1.0, 1.0]` so downstream streams never clip.
    ///
    /// Returns the peak gain reduction applied during this frame in dB (`<= 0.0`).
    #[inline]
    pub fn process_in_place(&mut self, samples: &mut [f32], enabled: bool) -> f32 {
        if !enabled {
            self.gain = 1.0;
            self.last_min_gain = 1.0;
            for s in samples.iter_mut() {
                *s = sanitize_sample(*s).clamp(-1.0, 1.0);
            }
            return 0.0;
        }

        let ceiling = self.ceiling_lin;
        let mut min_gain = 1.0_f32;

        for s in samples.iter_mut() {
            let x = sanitize_sample(*s);
            let abs = x.abs();

            let desired_gain = if abs > ceiling { ceiling / abs } else { 1.0 };

            if desired_gain < self.gain {
                // Fast attack; snap immediately if instantaneous peak would exceed 1.0.
                let instant_out = abs * self.gain;
                if instant_out > ceiling {
                    self.gain = desired_gain;
                } else {
                    self.gain += self.attack_alpha * (desired_gain - self.gain);
                }
            } else {
                self.gain += self.release_alpha * (desired_gain - self.gain);
            }

            if self.gain < min_gain {
                min_gain = self.gain;
            }

            // Apply gain reduction + final soft-safety brickwall clamp strictly within [-1.0, 1.0].
            let limited = (x * self.gain).clamp(-ceiling, ceiling);
            *s = sanitize_sample(limited).clamp(-1.0, 1.0);
        }

        self.last_min_gain = min_gain;
        if min_gain >= 0.9999 {
            0.0
        } else {
            linear_to_db(min_gain).min(0.0)
        }
    }

    /// Resets internal gain reduction state.
    pub fn reset(&mut self) {
        self.gain = 1.0;
        self.last_min_gain = 1.0;
    }

    /// Returns the most recent frame's peak gain reduction in dB (`<= 0.0`).
    #[inline]
    pub fn last_gain_reduction_db(&self) -> f32 {
        if self.last_min_gain >= 0.9999 {
            0.0
        } else {
            linear_to_db(self.last_min_gain).min(0.0)
        }
    }
}
