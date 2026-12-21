//! Fast waveform peak and min/max envelope generators for UI rendering.

/// Compute `num_buckets` peak amplitude values in `[0.0, 1.0]` across `samples`.
///
/// Designed to run fast on both short soundboard clips and 30-second Instant Replay buffers
/// (1.44M samples @ 48 kHz). Non-finite samples (`NaN`/`Inf`) are ignored.
pub fn compute_waveform_peaks(samples: &[f32], num_buckets: usize) -> Vec<f32> {
    if num_buckets == 0 {
        return Vec::new();
    }
    if samples.is_empty() {
        return vec![0.0; num_buckets];
    }

    let len = samples.len();
    let mut peaks = Vec::with_capacity(num_buckets);

    if len < num_buckets {
        for i in 0..num_buckets {
            let idx = (i * len) / num_buckets;
            let v = samples[idx];
            let peak = if v.is_finite() {
                v.abs().clamp(0.0, 1.0)
            } else {
                0.0
            };
            peaks.push(peak);
        }
        return peaks;
    }

    for i in 0..num_buckets {
        let start = (i * len) / num_buckets;
        let end = (((i + 1) * len) / num_buckets).max(start + 1).min(len);
        let mut max_abs = 0.0_f32;
        for &s in &samples[start..end] {
            if s.is_finite() {
                let a = s.abs();
                if a > max_abs {
                    max_abs = a;
                }
            }
        }
        peaks.push(max_abs.clamp(0.0, 1.0));
    }

    peaks
}

/// Compute `num_buckets` `(min, max)` sample pairs in `[-1.0, 1.0]` for symmetrical waveform
/// rendering in `egui` (soundboard clip preview and Instant Replay trim timeline).
pub fn compute_waveform_minmax(samples: &[f32], num_buckets: usize) -> Vec<(f32, f32)> {
    if num_buckets == 0 {
        return Vec::new();
    }
    if samples.is_empty() {
        return vec![(0.0, 0.0); num_buckets];
    }

    let len = samples.len();
    let mut result = Vec::with_capacity(num_buckets);

    if len < num_buckets {
        for i in 0..num_buckets {
            let idx = (i * len) / num_buckets;
            let v = samples[idx];
            if v.is_finite() {
                let c = v.clamp(-1.0, 1.0);
                result.push((c.min(0.0), c.max(0.0)));
            } else {
                result.push((0.0, 0.0));
            }
        }
        return result;
    }

    for i in 0..num_buckets {
        let start = (i * len) / num_buckets;
        let end = (((i + 1) * len) / num_buckets).max(start + 1).min(len);
        let mut min_v = 0.0_f32;
        let mut max_v = 0.0_f32;
        let mut any_finite = false;

        for &s in &samples[start..end] {
            if s.is_finite() {
                let c = s.clamp(-1.0, 1.0);
                if !any_finite {
                    min_v = c;
                    max_v = c;
                    any_finite = true;
                } else {
                    if c < min_v {
                        min_v = c;
                    }
                    if c > max_v {
                        max_v = c;
                    }
                }
            }
        }

        result.push((min_v, max_v));
    }

    result
}

/// Compute `num_buckets` peak values scaled so the tallest bucket reaches `1.0` (useful for
/// keeping quiet clips visually legible while preserving relative dynamics).
pub fn compute_waveform_peaks_normalized(samples: &[f32], num_buckets: usize) -> Vec<f32> {
    let mut peaks = compute_waveform_peaks(samples, num_buckets);
    let global_max = peaks.iter().copied().fold(0.0_f32, f32::max);
    if global_max > 1e-6 {
        let inv = 1.0 / global_max;
        for p in &mut peaks {
            *p = (*p * inv).clamp(0.0, 1.0);
        }
    }
    peaks
}
