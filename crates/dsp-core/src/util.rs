/// Minimum floor in dBFS reported for silent signals.
pub const DB_FLOOR: f32 = -120.0;

/// Minimum linear amplitude corresponding to `DB_FLOOR` (`10^(-120/20) = 1e-6`).
const LINEAR_FLOOR: f32 = 1.0e-6;

/// Converts decibels to a finite linear amplitude multiplier.
#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    if !db.is_finite() || db <= DB_FLOOR {
        0.0
    } else {
        10.0_f32.powf(db * 0.05)
    }
}

/// Converts a linear amplitude (`>= 0.0`) to dBFS, clamped to `[DB_FLOOR, +inf)`.
#[inline]
pub fn linear_to_db(linear: f32) -> f32 {
    let abs = if linear.is_finite() {
        linear.abs()
    } else {
        0.0
    };
    if abs <= LINEAR_FLOOR {
        DB_FLOOR
    } else {
        20.0 * abs.log10()
    }
}

/// Replaces `NaN` and `+/-inf` with `0.0`.
#[inline]
pub fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

/// Sanitizes an audio buffer in place, replacing any `NaN`/`Inf` with `0.0`.
#[inline]
pub fn sanitize_slice(samples: &mut [f32]) {
    for s in samples.iter_mut() {
        if !s.is_finite() {
            *s = 0.0;
        }
    }
}

/// Copies `src` into `dst` while sanitizing non-finite values.
#[inline]
pub fn copy_sanitized(src: &[f32], dst: &mut [f32]) {
    let len = src.len().min(dst.len());
    for i in 0..len {
        let s = src[i];
        dst[i] = if s.is_finite() { s } else { 0.0 };
    }
}

/// Computes `(peak_dbfs, rms_dbfs)` for a frame without allocating or panicking.
#[inline]
pub fn compute_peak_rms_dbfs(frame: &[f32]) -> (f32, f32) {
    if frame.is_empty() {
        return (DB_FLOOR, DB_FLOOR);
    }
    let mut peak = 0.0_f32;
    let mut sum_sq = 0.0_f64;
    for &raw in frame {
        let s = sanitize_sample(raw);
        let a = s.abs();
        if a > peak {
            peak = a;
        }
        sum_sq += (s as f64) * (s as f64);
    }
    let rms = (sum_sq / frame.len() as f64).sqrt() as f32;
    (linear_to_db(peak), linear_to_db(rms))
}

/// Soft-saturating anti-clipping function strictly bounded within `[-1.0, 1.0]`.
///
/// Linear below `knee` (`0.85`), smoothly compressed via hyperbolic tangent above `knee`,
/// and hard-clamped to `[-1.0, 1.0]` as an absolute guarantee.
#[inline]
pub fn soft_clip_unit(sample: f32) -> f32 {
    let s = sanitize_sample(sample);
    const KNEE: f32 = 0.85;
    const HEADROOM: f32 = 1.0 - KNEE;
    let abs = s.abs();
    if abs <= KNEE {
        s
    } else {
        let excess = (abs - KNEE) / HEADROOM;
        let shaped = KNEE + HEADROOM * excess.tanh();
        shaped.copysign(s).clamp(-1.0, 1.0)
    }
}

/// Computes an exponential smoothing coefficient for a given time constant in milliseconds.
#[inline]
pub fn time_constant_alpha(time_ms: f32, sample_rate: f32) -> f32 {
    if !time_ms.is_finite() || time_ms <= 0.05 || !sample_rate.is_finite() || sample_rate <= 0.0 {
        return 1.0;
    }
    let samples = (time_ms * 0.001) * sample_rate;
    1.0 - (-1.0 / samples).exp()
}
