use std::path::Path;

use hound::{SampleFormat, WavSpec, WavWriter};
use rtrb::Consumer;
use serde::{Deserialize, Serialize};

use crate::error::DspError;
use crate::util::{sanitize_sample, soft_clip_unit};
use crate::{FRAME_SAMPLES_10MS, INTERNAL_SAMPLE_RATE};

/// Default Instant Replay rolling window length in seconds.
pub const REPLAY_DURATION_SECS: usize = 30;

/// Default Instant Replay circular buffer capacity per track (`30 * 48_000 = 1_440_000` samples).
pub const REPLAY_CAPACITY_SAMPLES: usize = REPLAY_DURATION_SECS * INTERNAL_SAMPLE_RATE as usize;

/// Track selection when freezing or previewing an Instant Replay snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ReplayTrackMode {
    /// Track A: Speaker loopback reference audio.
    SpeakerReference,
    /// Track B: Clean processed microphone audio.
    CleanMic,
    /// Sum of Track A + Track B with soft anti-clipping protection.
    #[default]
    Mix,
}

/// Output sample encoding format for Instant Replay WAV export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ReplayWavFormat {
    /// Standard 16-bit signed integer PCM WAV (`48 kHz`, mono).
    #[default]
    Pcm16,
    /// Lossless 32-bit IEEE float WAV (`48 kHz`, mono).
    Float32,
}

/// Fixed-size dual-track 10 ms frame pushed lock-free from the RT audio thread to the replay consumer.
#[derive(Debug, Clone, Copy)]
pub struct ReplayFrame {
    /// Track A: Speaker loopback reference (`480` samples @ `48 kHz`).
    pub reference: [f32; FRAME_SAMPLES_10MS],
    /// Track B: Clean processed microphone (`480` samples @ `48 kHz`).
    pub clean_mic: [f32; FRAME_SAMPLES_10MS],
}

impl Default for ReplayFrame {
    fn default() -> Self {
        Self {
            reference: [0.0; FRAME_SAMPLES_10MS],
            clean_mic: [0.0; FRAME_SAMPLES_10MS],
        }
    }
}

/// Immutable, frozen copy of an Instant Replay buffer safe for UI waveform display, trimming,
/// auditioning, and WAV export while live capture continues uninterrupted.
#[derive(Debug, Clone)]
pub struct ReplaySnapshot {
    samples: Vec<f32>,
    sample_rate: u32,
    mode: ReplayTrackMode,
}

impl ReplaySnapshot {
    /// Creates a snapshot from raw mono samples at `sample_rate`.
    pub fn from_samples(samples: Vec<f32>, sample_rate: u32, mode: ReplayTrackMode) -> Self {
        Self {
            samples,
            sample_rate: sample_rate.max(1),
            mode,
        }
    }

    /// Returns the audio samples in chronological order (`[-1.0, 1.0]`).
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    /// Returns the sample rate in Hz (`48_000`).
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns which track mode was used to construct this snapshot.
    pub fn mode(&self) -> ReplayTrackMode {
        self.mode
    }

    /// Returns the total duration in seconds.
    pub fn duration_secs(&self) -> f32 {
        self.samples.len() as f32 / self.sample_rate as f32
    }

    /// Returns true if the snapshot contains no samples.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Computes exact sample bounds `(start_idx, end_idx)` for `[start_secs, end_secs]`.
    fn resolve_sample_range(
        &self,
        start_secs: f32,
        end_secs: f32,
    ) -> Result<(usize, usize), DspError> {
        if self.samples.is_empty() {
            return Err(DspError::EmptyReplay);
        }
        let max_secs = self.duration_secs();
        if !start_secs.is_finite()
            || !end_secs.is_finite()
            || start_secs < 0.0
            || end_secs <= start_secs
            || start_secs >= max_secs
            || end_secs > max_secs + 1.0e-3
        {
            return Err(DspError::InvalidRange {
                start_secs,
                end_secs,
                max_secs,
            });
        }

        let sr = self.sample_rate as f64;
        let start_idx = ((start_secs as f64) * sr).round() as usize;
        let end_idx = (((end_secs as f64) * sr).round() as usize).min(self.samples.len());
        if start_idx >= end_idx || end_idx > self.samples.len() {
            return Err(DspError::InvalidRange {
                start_secs,
                end_secs,
                max_secs,
            });
        }
        Ok((start_idx, end_idx))
    }

    /// Returns a new trimmed `ReplaySnapshot` containing `[start_secs, end_secs]`.
    pub fn trim(&self, start_secs: f32, end_secs: f32) -> Result<ReplaySnapshot, DspError> {
        let (start_idx, end_idx) = self.resolve_sample_range(start_secs, end_secs)?;
        Ok(ReplaySnapshot {
            samples: self.samples[start_idx..end_idx].to_vec(),
            sample_rate: self.sample_rate,
            mode: self.mode,
        })
    }

    /// Computes a downsampled waveform peak envelope (`0.0..=1.0` per bucket) for UI rendering.
    pub fn waveform_peaks(&self, num_buckets: usize) -> Vec<f32> {
        compute_waveform_peaks(&self.samples, num_buckets)
    }

    /// Exports `[start_secs, end_secs]` of this snapshot to a `48 kHz` mono WAV file via `hound`.
    pub fn export_wav(
        &self,
        path: impl AsRef<Path>,
        start_secs: f32,
        end_secs: f32,
        format: ReplayWavFormat,
    ) -> Result<(), DspError> {
        let (start_idx, end_idx) = self.resolve_sample_range(start_secs, end_secs)?;
        let slice = &self.samples[start_idx..end_idx];

        let spec = match format {
            ReplayWavFormat::Pcm16 => WavSpec {
                channels: 1,
                sample_rate: self.sample_rate,
                bits_per_sample: 16,
                sample_format: SampleFormat::Int,
            },
            ReplayWavFormat::Float32 => WavSpec {
                channels: 1,
                sample_rate: self.sample_rate,
                bits_per_sample: 32,
                sample_format: SampleFormat::Float,
            },
        };

        let mut writer =
            WavWriter::create(path, spec).map_err(|e| DspError::WavExport(e.to_string()))?;

        match format {
            ReplayWavFormat::Pcm16 => {
                for &raw in slice {
                    let s = sanitize_sample(raw).clamp(-1.0, 1.0);
                    let pcm = (s * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16;
                    writer
                        .write_sample(pcm)
                        .map_err(|e| DspError::WavExport(e.to_string()))?;
                }
            }
            ReplayWavFormat::Float32 => {
                for &raw in slice {
                    let s = sanitize_sample(raw).clamp(-1.0, 1.0);
                    writer
                        .write_sample(s)
                        .map_err(|e| DspError::WavExport(e.to_string()))?;
                }
            }
        }

        writer
            .finalize()
            .map_err(|e| DspError::WavExport(e.to_string()))?;
        Ok(())
    }
}

/// Non-RT consumer managing the rolling 30-second dual-track Instant Replay circular buffers.
///
/// The RT audio thread pushes [`ReplayFrame`]s into the lock-free `rtrb` queue; the UI or a
/// background service periodically calls [`InstantReplayBuffer::drain`] and can call
/// [`InstantReplayBuffer::freeze_snapshot`] at any time without interrupting live capture.
pub struct InstantReplayBuffer {
    consumer: Consumer<ReplayFrame>,
    reference_ring: Vec<f32>,
    clean_mic_ring: Vec<f32>,
    capacity: usize,
    write_pos: usize,
    valid_samples: usize,
}

impl InstantReplayBuffer {
    /// Creates a rolling 30-second (`1_440_000` samples/track @ `48 kHz`) Instant Replay buffer.
    pub fn new(consumer: Consumer<ReplayFrame>) -> Self {
        Self::with_duration_secs(consumer, REPLAY_DURATION_SECS)
    }

    /// Creates a rolling Instant Replay buffer with a custom duration in seconds.
    pub fn with_duration_secs(consumer: Consumer<ReplayFrame>, duration_secs: usize) -> Self {
        let capacity = duration_secs.max(1) * INTERNAL_SAMPLE_RATE as usize;
        Self {
            consumer,
            reference_ring: vec![0.0; capacity],
            clean_mic_ring: vec![0.0; capacity],
            capacity,
            write_pos: 0,
            valid_samples: 0,
        }
    }

    /// Drains all queued frames from the lock-free `rtrb` consumer into the circular buffers.
    ///
    /// Returns the number of 10 ms frames drained.
    pub fn drain(&mut self) -> usize {
        let mut drained = 0usize;
        while let Ok(frame) = self.consumer.pop() {
            self.push_frame_internal(&frame);
            drained += 1;
        }
        drained
    }

    fn push_frame_internal(&mut self, frame: &ReplayFrame) {
        let n = FRAME_SAMPLES_10MS;
        let first_part = n.min(self.capacity - self.write_pos);
        let second_part = n - first_part;

        self.reference_ring[self.write_pos..self.write_pos + first_part]
            .copy_from_slice(&frame.reference[..first_part]);
        self.clean_mic_ring[self.write_pos..self.write_pos + first_part]
            .copy_from_slice(&frame.clean_mic[..first_part]);

        if second_part > 0 {
            self.reference_ring[..second_part].copy_from_slice(&frame.reference[first_part..]);
            self.clean_mic_ring[..second_part].copy_from_slice(&frame.clean_mic[first_part..]);
        }

        self.write_pos = (self.write_pos + n) % self.capacity;
        self.valid_samples = (self.valid_samples + n).min(self.capacity);
    }

    /// Returns the maximum capacity in samples per track.
    pub fn capacity_samples(&self) -> usize {
        self.capacity
    }

    /// Returns the number of valid recorded samples currently stored (up to capacity).
    pub fn available_samples(&self) -> usize {
        self.valid_samples
    }

    /// Returns the currently buffered replay duration in seconds.
    pub fn available_secs(&self) -> f32 {
        self.valid_samples as f32 / INTERNAL_SAMPLE_RATE as f32
    }

    /// Clears all buffered replay audio (does not affect the live RT producer).
    pub fn clear(&mut self) {
        self.reference_ring.fill(0.0);
        self.clean_mic_ring.fill(0.0);
        self.write_pos = 0;
        self.valid_samples = 0;
    }

    /// Drains pending frames and freezes a chronological [`ReplaySnapshot`] for the selected
    /// track mode without interrupting live capture.
    pub fn freeze_snapshot(&mut self, mode: ReplayTrackMode) -> ReplaySnapshot {
        self.drain();

        let len = self.valid_samples;
        if len == 0 {
            return ReplaySnapshot::from_samples(Vec::new(), INTERNAL_SAMPLE_RATE, mode);
        }

        let start = if len < self.capacity {
            0
        } else {
            self.write_pos
        };
        let first_len = len.min(self.capacity - start);
        let second_len = len - first_len;

        let mut out = Vec::with_capacity(len);
        match mode {
            ReplayTrackMode::SpeakerReference => {
                out.extend_from_slice(&self.reference_ring[start..start + first_len]);
                if second_len > 0 {
                    out.extend_from_slice(&self.reference_ring[..second_len]);
                }
            }
            ReplayTrackMode::CleanMic => {
                out.extend_from_slice(&self.clean_mic_ring[start..start + first_len]);
                if second_len > 0 {
                    out.extend_from_slice(&self.clean_mic_ring[..second_len]);
                }
            }
            ReplayTrackMode::Mix => {
                for i in 0..first_len {
                    let sum = self.reference_ring[start + i] + self.clean_mic_ring[start + i];
                    out.push(soft_clip_unit(sum));
                }
                for i in 0..second_len {
                    let sum = self.reference_ring[i] + self.clean_mic_ring[i];
                    out.push(soft_clip_unit(sum));
                }
            }
        }

        ReplaySnapshot::from_samples(out, INTERNAL_SAMPLE_RATE, mode)
    }
}

/// Downsamples a mono audio slice into `num_buckets` peak amplitudes in `[0.0, 1.0]`.
pub fn compute_waveform_peaks(samples: &[f32], num_buckets: usize) -> Vec<f32> {
    if samples.is_empty() || num_buckets == 0 {
        return Vec::new();
    }
    let buckets = num_buckets.min(samples.len());
    let mut peaks = Vec::with_capacity(buckets);
    let len = samples.len();
    for b in 0..buckets {
        let start = (b * len) / buckets;
        let end = (((b + 1) * len) / buckets).max(start + 1).min(len);
        let mut peak = 0.0_f32;
        for &raw in &samples[start..end] {
            let a = sanitize_sample(raw).abs();
            if a > peak {
                peak = a;
            }
        }
        peaks.push(peak.min(1.0));
    }
    peaks
}
