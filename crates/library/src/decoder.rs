//! Audio decoding (`symphonia 0.6.1`), resampling to 48 kHz mono (`rubato 5.1.1`),
//! and ITU-R BS.1770-4 K-weighted loudness normalization analysis.

use std::fs::File;
use std::io::Cursor;
use std::path::Path;

use audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Async, Fft, FixedAsync, FixedSync, Resampler, SincInterpolationParameters,
    SincInterpolationType, WindowFunction,
};
use symphonia::core::codecs::{CodecParameters, audio::AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;

use crate::error::{LibraryError, Result};

/// Standard sample rate used across the entire DSP pipeline and soundboard mixer.
pub const TARGET_SAMPLE_RATE: u32 = 48_000;

/// Target integrated loudness for automatic clip normalization (LUFS).
pub const TARGET_LUFS: f32 = -16.0;

/// Maximum peak level permitted after applying `normalization_gain` (prevents clipping).
pub const NORMALIZATION_PEAK_CEILING: f32 = 0.95;

/// Safety floor on computed normalization gain.
pub const MIN_NORMALIZATION_GAIN: f32 = 0.05;

/// Safety ceiling on computed normalization gain (prevents boosting quiet noise floors excessively).
pub const MAX_NORMALIZATION_GAIN: f32 = 16.0;

/// Supported audio file extensions for local soundboard import.
pub const SUPPORTED_AUDIO_EXTENSIONS: &[&str] = &["mp3", "wav", "ogg", "flac"];

/// Decoded mono 48 kHz audio clip along with loudness and normalization metadata.
#[derive(Debug, Clone)]
pub struct DecodedClip {
    /// Mono `f32` PCM samples at `sample_rate` (always `48_000` Hz), sanitized of `NaN`/`Inf`.
    pub samples: Vec<f32>,
    /// Sample rate in Hz (always [`TARGET_SAMPLE_RATE`] = `48_000`).
    pub sample_rate: u32,
    /// Duration in seconds.
    pub duration_secs: f32,
    /// Maximum absolute sample value in `samples`.
    pub peak: f32,
    /// Unweighted RMS level in dBFS (`-120.0` for silence).
    pub rms_db: f32,
    /// Integrated loudness estimate using ITU-R BS.1770-4 K-weighting (LUFS).
    pub estimated_lufs: f32,
    /// Recommended linear gain multiplier targeting [`TARGET_LUFS`] while guaranteeing
    /// `peak * normalization_gain <= 0.95`.
    pub normalization_gain: f32,
}

/// Loudness measurements and recommended normalization gain for a PCM buffer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoudnessAnalysis {
    pub peak: f32,
    pub rms_db: f32,
    pub estimated_lufs: f32,
    pub normalization_gain: f32,
}

/// Returns `true` if `path` has a supported audio extension (`mp3`, `wav`, `ogg`, `flac`).
pub fn is_supported_audio_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            SUPPORTED_AUDIO_EXTENSIONS
                .iter()
                .any(|s| s.eq_ignore_ascii_case(ext))
        })
        .unwrap_or(false)
}

/// Decode an audio file (MP3, WAV, OGG, FLAC) into mono 48 kHz `f32` samples with loudness analysis.
pub fn decode_audio_file(path: &Path) -> Result<DecodedClip> {
    let file = File::open(path)?;
    let ext = path.extension().and_then(|e| e.to_str());
    decode_media_source(Box::new(file), ext)
}

/// Decode in-memory audio bytes (MP3, WAV, OGG, FLAC) into mono 48 kHz `f32` samples.
pub fn decode_audio_bytes(bytes: Vec<u8>, extension_hint: Option<&str>) -> Result<DecodedClip> {
    decode_media_source(Box::new(Cursor::new(bytes)), extension_hint)
}

fn decode_media_source(
    source: Box<dyn MediaSource>,
    extension_hint: Option<&str>,
) -> Result<DecodedClip> {
    let mss = MediaSourceStream::new(source, MediaSourceStreamOptions::default());

    let mut hint = Hint::new();
    if let Some(ext) = extension_hint {
        hint.with_extension(ext);
    }

    let mut reader = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| LibraryError::Decode(format!("failed to probe audio stream: {e}")))?;

    let track = reader
        .default_track(TrackType::Audio)
        .ok_or_else(|| LibraryError::UnsupportedFormat("no audio track found".to_string()))?;

    let track_id = track.id;
    let audio_params = match track.codec_params.as_ref() {
        Some(CodecParameters::Audio(params)) => params.clone(),
        _ => {
            return Err(LibraryError::UnsupportedFormat(
                "default audio track has no audio codec parameters".to_string(),
            ));
        }
    };

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&audio_params, &AudioDecoderOptions::default())
        .map_err(|e| LibraryError::Decode(format!("failed to create audio decoder: {e}")))?;

    let mut source_rate: Option<u32> = audio_params.sample_rate;
    let mut mono_samples: Vec<f32> = Vec::new();
    let mut interleaved_scratch: Vec<f32> = Vec::new();

    while let Some(packet) = reader
        .next_packet()
        .map_err(|e| LibraryError::Decode(format!("failed reading packet: {e}")))?
    {
        if packet.track_id != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(SymphoniaError::DecodeError(msg)) => {
                // Skip corrupted individual packets (common in MP3s) and keep decoding.
                tracing::warn!("skipping corrupted audio packet: {msg}");
                continue;
            }
            Err(e) => {
                return Err(LibraryError::Decode(format!("packet decode error: {e}")));
            }
        };

        let frames = decoded.frames();
        let channels = decoded.num_planes();
        if frames == 0 || channels == 0 {
            continue;
        }

        if source_rate.is_none() {
            source_rate = Some(decoded.spec().rate());
        }

        let total_samples = frames * channels;
        if interleaved_scratch.len() < total_samples {
            interleaved_scratch.resize(total_samples, 0.0);
        }
        decoded.copy_to_slice_interleaved::<f32, _>(&mut interleaved_scratch[..total_samples]);

        mono_samples.reserve(frames);
        if channels == 1 {
            for &s in &interleaved_scratch[..frames] {
                mono_samples.push(if s.is_finite() { s } else { 0.0 });
            }
        } else {
            let inv_ch = 1.0 / channels as f32;
            for frame in interleaved_scratch[..total_samples].chunks_exact(channels) {
                let mut sum = 0.0_f32;
                for &s in frame {
                    if s.is_finite() {
                        sum += s;
                    }
                }
                mono_samples.push(sum * inv_ch);
            }
        }
    }

    if mono_samples.is_empty() {
        return Err(LibraryError::EmptyAudio);
    }

    let in_rate = source_rate.unwrap_or(TARGET_SAMPLE_RATE);
    if in_rate == 0 {
        return Err(LibraryError::Decode(
            "invalid source sample rate: 0 Hz".to_string(),
        ));
    }

    let samples = if in_rate == TARGET_SAMPLE_RATE {
        mono_samples
    } else {
        resample_mono_to_48k(&mono_samples, in_rate)?
    };

    if samples.is_empty() {
        return Err(LibraryError::EmptyAudio);
    }

    let analysis = analyze_loudness(&samples, TARGET_SAMPLE_RATE);
    let duration_secs = samples.len() as f32 / TARGET_SAMPLE_RATE as f32;

    Ok(DecodedClip {
        samples,
        sample_rate: TARGET_SAMPLE_RATE,
        duration_secs,
        peak: analysis.peak,
        rms_db: analysis.rms_db,
        estimated_lufs: analysis.estimated_lufs,
        normalization_gain: analysis.normalization_gain,
    })
}

/// Resample a mono `f32` PCM buffer from `source_rate` Hz to [`TARGET_SAMPLE_RATE`] (48,000 Hz)
/// using `rubato 5.1.1` `Resampler::process_all` (automatically trims startup delay).
pub fn resample_mono_to_48k(samples: &[f32], source_rate: u32) -> Result<Vec<f32>> {
    if source_rate == 0 {
        return Err(LibraryError::Resample(
            "source sample rate cannot be 0".to_string(),
        ));
    }
    if samples.is_empty() || source_rate == TARGET_SAMPLE_RATE {
        return Ok(samples
            .iter()
            .map(|&s| if s.is_finite() { s } else { 0.0 })
            .collect());
    }

    let in_rate = source_rate as usize;
    let out_rate = TARGET_SAMPLE_RATE as usize;
    let g = gcd(in_rate, out_rate);
    let min_block_in = in_rate / g;
    let min_block_out = out_rate / g;

    let input_adapter = InterleavedSlice::new(samples, 1, samples.len())
        .map_err(|e| LibraryError::Resample(format!("input adapter error: {e}")))?;

    // Prefer exact synchronous FFT resampler for all standard sample rates (44.1k, 22.05k, 32k,
    // 16k, 8k, 96k, 192k, etc.), and gracefully fall back to high-quality sinc async resampler
    // for exotic prime/irrational sample rates where an FFT block would be excessively large.
    let resampled = if min_block_in <= 2048 && min_block_out <= 2048 {
        let mut resampler = Fft::<f32>::new(in_rate, out_rate, 1024, 1, FixedSync::Input)
            .map_err(|e| LibraryError::Resample(format!("FFT resampler init failed: {e}")))?;
        resampler
            .process_all(&input_adapter, samples.len(), None)
            .map_err(|e| LibraryError::Resample(format!("FFT resampling failed: {e}")))?
    } else {
        let ratio = out_rate as f64 / in_rate as f64;
        let params = SincInterpolationParameters {
            sinc_len: 256,
            f_cutoff: Some(0.95),
            interpolation: SincInterpolationType::Cubic,
            oversampling_factor: 128,
            window: WindowFunction::BlackmanHarris2,
        };
        let mut resampler = Async::<f32>::new_sinc(ratio, 1.0, &params, 1024, 1, FixedAsync::Input)
            .map_err(|e| LibraryError::Resample(format!("sinc resampler init failed: {e}")))?;
        resampler
            .process_all(&input_adapter, samples.len(), None)
            .map_err(|e| LibraryError::Resample(format!("sinc resampling failed: {e}")))?
    };

    let mut out = resampled.take_data();
    for s in &mut out {
        if !s.is_finite() {
            *s = 0.0;
        }
    }
    Ok(out)
}

/// Analyze peak amplitude, unweighted RMS (dBFS), ITU-R BS.1770-4 K-weighted integrated loudness
/// (LUFS), and safe normalization gain targeting [`TARGET_LUFS`] (`-16.0 LUFS`).
///
/// The returned `normalization_gain` always satisfies `peak * normalization_gain <= 0.95`
/// (anti-clipping peak ceiling) and stays clamped within safe bounds.
pub fn analyze_loudness(samples: &[f32], sample_rate: u32) -> LoudnessAnalysis {
    if samples.is_empty() {
        return LoudnessAnalysis {
            peak: 0.0,
            rms_db: -120.0,
            estimated_lufs: -120.0,
            normalization_gain: 1.0,
        };
    }

    let mut peak = 0.0_f32;
    let mut sum_sq = 0.0_f64;

    for &s in samples {
        if s.is_finite() {
            let a = s.abs();
            if a > peak {
                peak = a;
            }
            let d = f64::from(s);
            sum_sq += d * d;
        }
    }

    let mean_sq = sum_sq / samples.len() as f64;
    let rms = mean_sq.sqrt();
    let rms_db = if rms > 1e-6 {
        (20.0 * rms.log10()) as f32
    } else {
        -120.0
    };

    let estimated_lufs = compute_k_weighted_lufs(samples, sample_rate);

    let normalization_gain = compute_normalization_gain(peak, estimated_lufs);

    LoudnessAnalysis {
        peak,
        rms_db,
        estimated_lufs,
        normalization_gain,
    }
}

fn compute_normalization_gain(peak: f32, estimated_lufs: f32) -> f32 {
    if peak <= 1e-6 || estimated_lufs <= -70.0 || !estimated_lufs.is_finite() {
        return 1.0;
    }

    let desired_db = TARGET_LUFS - estimated_lufs;
    let desired_gain = 10.0_f32.powf(desired_db / 20.0);
    let clamped_gain = desired_gain.clamp(MIN_NORMALIZATION_GAIN, MAX_NORMALIZATION_GAIN);
    let max_safe_gain = NORMALIZATION_PEAK_CEILING / peak;

    clamped_gain.min(max_safe_gain)
}

/// Direct Form II Transposed biquad filter in `f64` for accurate K-weighting.
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn new(b0: f64, b1: f64, b2: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Compute ITU-R BS.1770-4 K-weighted integrated loudness (LUFS) for mono PCM.
///
/// Uses the exact BS.1770-4 48 kHz two-stage K-weighting filters (high-shelf pre-filter + RLB
/// high-pass filter) and 400 ms gated blocks with 75% overlap (100 ms hop). For short soundboard
/// SFX clips (< 400 ms), falls back cleanly to ungated K-weighted loudness.
fn compute_k_weighted_lufs(samples: &[f32], sample_rate: u32) -> f32 {
    let sr = if sample_rate == 0 {
        TARGET_SAMPLE_RATE
    } else {
        sample_rate
    };

    // ITU-R BS.1770-4 standard K-weighting coefficients at 48 kHz.
    // Stage 1: Acoustic head-effect high-shelf (+4 dB around 1.68 kHz).
    let mut pre_filter = Biquad::new(
        1.535_124_859_586_97,
        -2.691_696_189_406_38,
        1.198_392_810_852_85,
        -1.690_659_293_182_41,
        0.732_480_774_215_85,
    );
    // Stage 2: Revised Low-frequency B-weighting (RLB) high-pass (~38 Hz).
    let mut rlb_filter = Biquad::new(1.0, -2.0, 1.0, -1.990_047_454_833_98, 0.990_072_250_366_21);

    let mut filtered_sq = Vec::with_capacity(samples.len());
    let mut total_sq = 0.0_f64;

    for &s in samples {
        let x = if s.is_finite() { f64::from(s) } else { 0.0 };
        let y = if sr == TARGET_SAMPLE_RATE {
            let s1 = pre_filter.process(x);
            rlb_filter.process(s1)
        } else {
            x
        };
        let sq = y * y;
        total_sq += sq;
        filtered_sq.push(sq);
    }

    let block_len = ((sr as usize) * 4) / 10; // 400 ms
    let hop_len = ((sr as usize) / 10).max(1); // 100 ms (75% overlap)

    if filtered_sq.len() < block_len || block_len == 0 {
        // Short clip (< 400 ms): ungated integrated loudness.
        let mean_z = total_sq / filtered_sq.len().max(1) as f64;
        return energy_to_lufs(mean_z);
    }

    // Prefix sum for O(1) per-block mean-square energy computation.
    let mut prefix = Vec::with_capacity(filtered_sq.len() + 1);
    prefix.push(0.0_f64);
    let mut acc = 0.0_f64;
    for sq in &filtered_sq {
        acc += *sq;
        prefix.push(acc);
    }

    let mut block_energies = Vec::new();
    let mut start = 0;
    while start + block_len <= filtered_sq.len() {
        let energy = (prefix[start + block_len] - prefix[start]) / block_len as f64;
        block_energies.push(energy);
        start += hop_len;
    }

    // Step 1: Absolute gate at -70 LUFS.
    let abs_gated: Vec<f64> = block_energies
        .iter()
        .copied()
        .filter(|&z| energy_to_lufs(z) > -70.0)
        .collect();

    if abs_gated.is_empty() {
        return -120.0;
    }

    let mean_abs = abs_gated.iter().sum::<f64>() / abs_gated.len() as f64;
    let rel_threshold = energy_to_lufs(mean_abs) - 10.0;

    // Step 2: Relative gate at (ungated_mean - 10 LU).
    let rel_gated: Vec<f64> = abs_gated
        .iter()
        .copied()
        .filter(|&z| energy_to_lufs(z) > rel_threshold)
        .collect();

    if rel_gated.is_empty() {
        return energy_to_lufs(mean_abs);
    }

    let mean_rel = rel_gated.iter().sum::<f64>() / rel_gated.len() as f64;
    energy_to_lufs(mean_rel)
}

#[inline]
fn energy_to_lufs(mean_sq: f64) -> f32 {
    if mean_sq <= 1e-12 {
        -120.0
    } else {
        (-0.691 + 10.0 * mean_sq.log10()) as f32
    }
}

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}
