use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use rtrb::{Consumer, Producer};

use crate::dynamics::SmoothedGain;
use crate::error::DspError;
use crate::util::{db_to_linear, sanitize_sample};
use crate::{FRAME_SAMPLES_10MS, INTERNAL_SAMPLE_RATE};

/// Maximum number of simultaneously playing soundboard voices (pre-allocated fixed pool).
pub const MAX_VOICES: usize = 16;

/// Short anti-click fade-out length (32 samples ≈ 0.67 ms @ 48 kHz) when stopping clips early.
const STOP_FADE_SAMPLES: usize = 32;

/// Pre-decoded mono `48 kHz` audio clip shared lock-free with the real-time soundboard mixer.
#[derive(Debug, Clone)]
pub struct ClipSamples {
    /// Decoded mono `f32` samples at `48_000 Hz`, normalized in `[-1.0, 1.0]`.
    pub samples: Vec<f32>,
    /// Pre-computed loudness normalization linear gain (e.g. targeting `-14 dBFS` RMS).
    pub norm_gain: f32,
}

impl ClipSamples {
    /// Creates a `ClipSamples` with explicit loudness normalization gain.
    pub fn new(samples: Vec<f32>, norm_gain: f32) -> Self {
        let safe_gain = if norm_gain.is_finite() && norm_gain >= 0.0 {
            norm_gain.clamp(0.0, 16.0)
        } else {
            1.0
        };
        Self {
            samples,
            norm_gain: safe_gain,
        }
    }

    /// Creates a `ClipSamples` and computes `norm_gain` automatically to reach `target_rms_dbfs`
    /// (typically `-14.0` dBFS), clamped to `[0.1, 8.0]` so silence/very quiet clips don't explode.
    pub fn from_samples_auto_normalize(samples: Vec<f32>, target_rms_dbfs: f32) -> Self {
        if samples.is_empty() {
            return Self::new(samples, 1.0);
        }
        let mut sum_sq = 0.0_f64;
        for &raw in &samples {
            let s = sanitize_sample(raw) as f64;
            sum_sq += s * s;
        }
        let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
        if rms <= 1.0e-5 {
            return Self::new(samples, 1.0);
        }
        let target_lin = db_to_linear(target_rms_dbfs.clamp(-40.0, -1.0));
        let gain = (target_lin / rms).clamp(0.1, 8.0);
        Self::new(samples, gain)
    }

    /// Duration of this clip in seconds at `48 kHz`.
    pub fn duration_secs(&self) -> f32 {
        self.samples.len() as f32 / INTERNAL_SAMPLE_RATE as f32
    }
}

/// Lock-free commands sent from the UI/hotkey thread to the RT post-AEC soundboard mixer.
#[derive(Debug, Clone)]
pub enum MixerCommand {
    /// Trigger playback of a pre-decoded clip.
    Play {
        /// Logical clip identifier (used by [`MixerCommand::StopClip`]).
        id: u64,
        /// Shared clip audio payload. Retired back to the non-RT thread when finished.
        clip: Arc<ClipSamples>,
        /// Per-clip linear volume multiplier (e.g. `0.0..=2.0`, `1.0` = unity).
        volume: f32,
        /// Route clip output into the virtual microphone bus (POST-AEC).
        send_to_mic: bool,
        /// Route clip output into the local speaker monitor bus (preview / sidetone).
        send_to_monitor: bool,
    },
    /// Stop all active voices matching `id` (with a micro fade-out to avoid clicks).
    StopClip(u64),
    /// Stop every active soundboard voice immediately (with a micro fade-out).
    StopAll,
    /// Set master soundboard linear volume (`0.0..=2.0`).
    SetMasterVolume(f32),
}

/// Non-RT handle used by the UI/hotkey layer to control the soundboard mixer and reclaim
/// retired `Arc<ClipSamples>` off the RT audio thread.
pub struct MixerHandle {
    cmd_tx: Producer<MixerCommand>,
    retired_rx: Consumer<Arc<ClipSamples>>,
    active_voices: Arc<AtomicUsize>,
}

impl MixerHandle {
    pub(crate) fn new(
        cmd_tx: Producer<MixerCommand>,
        retired_rx: Consumer<Arc<ClipSamples>>,
        active_voices: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            cmd_tx,
            retired_rx,
            active_voices,
        }
    }

    /// Drains and drops all finished/stopped `Arc<ClipSamples>` returned by the RT mixer.
    ///
    /// Call periodically from the UI loop (e.g. every UI frame) so `Arc` deallocations always
    /// happen on the non-RT thread. Returns the number of reclaimed clips.
    pub fn reclaim_retired(&mut self) -> usize {
        let mut count = 0;
        while let Ok(retired_arc) = self.retired_rx.pop() {
            drop(retired_arc);
            count += 1;
        }
        count
    }

    /// Triggers playback of `clip` on the RT soundboard mixer.
    pub fn play(
        &mut self,
        id: u64,
        clip: Arc<ClipSamples>,
        volume: f32,
        send_to_mic: bool,
        send_to_monitor: bool,
    ) -> Result<(), DspError> {
        self.reclaim_retired();
        self.cmd_tx
            .push(MixerCommand::Play {
                id,
                clip,
                volume,
                send_to_mic,
                send_to_monitor,
            })
            .map_err(|_| DspError::QueueFull)
    }

    /// Stops all voices playing clip `id`.
    pub fn stop_clip(&mut self, id: u64) -> Result<(), DspError> {
        self.reclaim_retired();
        self.cmd_tx
            .push(MixerCommand::StopClip(id))
            .map_err(|_| DspError::QueueFull)
    }

    /// Stops all active soundboard voices.
    pub fn stop_all(&mut self) -> Result<(), DspError> {
        self.reclaim_retired();
        self.cmd_tx
            .push(MixerCommand::StopAll)
            .map_err(|_| DspError::QueueFull)
    }

    /// Sets the master soundboard linear volume (`0.0..=2.0`).
    pub fn set_master_volume(&mut self, volume: f32) -> Result<(), DspError> {
        self.reclaim_retired();
        self.cmd_tx
            .push(MixerCommand::SetMasterVolume(volume))
            .map_err(|_| DspError::QueueFull)
    }

    /// Returns the number of voices currently playing on the RT mixer.
    pub fn active_voice_count(&self) -> usize {
        self.active_voices.load(Ordering::Relaxed)
    }
}

struct ActiveVoice {
    id: u64,
    clip: Arc<ClipSamples>,
    position: usize,
    gain: f32,
    send_to_mic: bool,
    send_to_monitor: bool,
    started_seq: u64,
    stopping: bool,
    fade_remaining: usize,
}

/// Real-time lock-free post-AEC soundboard mixer with a fixed 16-voice pool.
///
/// Guarantees:
/// - ZERO heap allocations on the RT thread.
/// - ZERO `Arc<ClipSamples>` deallocations on the RT thread: completed, stopped, or stolen
///   voices are pushed onto `retired_tx` for off-RT reclamation.
/// - Separate `mic_mix_out` (mixed POST-AEC into virtual mic) and `monitor_out` (local speakers).
pub struct SoundboardMixer {
    voices: [Option<ActiveVoice>; MAX_VOICES],
    cmd_rx: Consumer<MixerCommand>,
    retired_tx: Producer<Arc<ClipSamples>>,
    active_voices: Arc<AtomicUsize>,
    master_volume: SmoothedGain,
    next_seq: u64,
}

impl SoundboardMixer {
    pub(crate) fn new(
        cmd_rx: Consumer<MixerCommand>,
        retired_tx: Producer<Arc<ClipSamples>>,
        active_voices: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            voices: [const { None }; MAX_VOICES],
            cmd_rx,
            retired_tx,
            active_voices,
            master_volume: SmoothedGain::new(1.0, 5.0, INTERNAL_SAMPLE_RATE),
            next_seq: 1,
        }
    }

    /// Retires an `Arc<ClipSamples>` onto the lock-free return queue so drop happens off-RT.
    #[inline]
    fn retire_clip(&mut self, clip: Arc<ClipSamples>) {
        // If the return queue has space (normal operation), the Arc moves off the RT thread.
        // If the UI completely stopped draining for >512 clips, PushError carries the Arc back;
        // we never panic.
        let _ = self.retired_tx.push(clip);
    }

    fn drain_commands(&mut self) {
        while let Ok(cmd) = self.cmd_rx.pop() {
            match cmd {
                MixerCommand::Play {
                    id,
                    clip,
                    volume,
                    send_to_mic,
                    send_to_monitor,
                } => {
                    if clip.samples.is_empty() || (!send_to_mic && !send_to_monitor) {
                        self.retire_clip(clip);
                        continue;
                    }
                    let vol = if volume.is_finite() {
                        volume.clamp(0.0, 4.0)
                    } else {
                        1.0
                    };
                    let norm = if clip.norm_gain.is_finite() {
                        clip.norm_gain.clamp(0.0, 16.0)
                    } else {
                        1.0
                    };
                    let combined_gain = (vol * norm).clamp(0.0, 16.0);

                    // Find a free voice slot; otherwise steal the oldest active voice.
                    let slot_idx = if let Some(idx) = self.voices.iter().position(|v| v.is_none()) {
                        idx
                    } else {
                        let mut oldest_idx = 0usize;
                        let mut oldest_seq = u64::MAX;
                        for (idx, voice_opt) in self.voices.iter().enumerate() {
                            if let Some(v) = voice_opt
                                && v.started_seq < oldest_seq
                            {
                                oldest_seq = v.started_seq;
                                oldest_idx = idx;
                            }
                        }
                        if let Some(stolen) = self.voices[oldest_idx].take() {
                            self.retire_clip(stolen.clip);
                        }
                        oldest_idx
                    };

                    let seq = self.next_seq;
                    self.next_seq = self.next_seq.wrapping_add(1);
                    self.voices[slot_idx] = Some(ActiveVoice {
                        id,
                        clip,
                        position: 0,
                        gain: combined_gain,
                        send_to_mic,
                        send_to_monitor,
                        started_seq: seq,
                        stopping: false,
                        fade_remaining: 0,
                    });
                }
                MixerCommand::StopClip(target_id) => {
                    for v in self.voices.iter_mut().flatten() {
                        if v.id == target_id && !v.stopping {
                            v.stopping = true;
                            v.fade_remaining = STOP_FADE_SAMPLES;
                        }
                    }
                }
                MixerCommand::StopAll => {
                    for v in self.voices.iter_mut().flatten() {
                        if !v.stopping {
                            v.stopping = true;
                            v.fade_remaining = STOP_FADE_SAMPLES;
                        }
                    }
                }
                MixerCommand::SetMasterVolume(vol) => {
                    let clamped = if vol.is_finite() {
                        vol.clamp(0.0, 2.0)
                    } else {
                        1.0
                    };
                    self.master_volume.set_target_linear(clamped);
                }
            }
        }
    }

    /// Renders one 10 ms (`480` samples) frame into `mic_mix_out` and `monitor_out`.
    ///
    /// Both output buffers are overwritten cleanly. Returns the number of active voices remaining.
    pub fn process_frame(
        &mut self,
        mic_mix_out: &mut [f32; FRAME_SAMPLES_10MS],
        monitor_out: &mut [f32; FRAME_SAMPLES_10MS],
    ) -> usize {
        self.drain_commands();

        mic_mix_out.fill(0.0);
        monitor_out.fill(0.0);

        // Pre-compute per-sample smoothed master gain across the 480-sample frame on the stack.
        let mut master_gains = [0.0_f32; FRAME_SAMPLES_10MS];
        for g in &mut master_gains {
            *g = self.master_volume.next_gain();
        }

        let mut active_count = 0usize;

        for slot_idx in 0..MAX_VOICES {
            let mut finished = false;
            if let Some(voice) = self.voices[slot_idx].as_mut() {
                let samples = &voice.clip.samples;
                let total_len = samples.len();
                let voice_gain = voice.gain;
                let to_mic = voice.send_to_mic;
                let to_mon = voice.send_to_monitor;

                for i in 0..FRAME_SAMPLES_10MS {
                    if voice.position >= total_len {
                        finished = true;
                        break;
                    }

                    let fade = if voice.stopping {
                        if voice.fade_remaining == 0 {
                            finished = true;
                            break;
                        }
                        let f = voice.fade_remaining as f32 / STOP_FADE_SAMPLES as f32;
                        voice.fade_remaining -= 1;
                        f
                    } else {
                        1.0
                    };

                    let sample = sanitize_sample(samples[voice.position])
                        * voice_gain
                        * fade
                        * master_gains[i];
                    voice.position += 1;

                    if to_mic {
                        mic_mix_out[i] += sample;
                    }
                    if to_mon {
                        monitor_out[i] += sample;
                    }

                    if voice.position >= total_len || (voice.stopping && voice.fade_remaining == 0)
                    {
                        finished = true;
                        break;
                    }
                }
            }

            if finished {
                if let Some(done_voice) = self.voices[slot_idx].take() {
                    self.retire_clip(done_voice.clip);
                }
            } else if self.voices[slot_idx].is_some() {
                active_count += 1;
            }
        }

        self.active_voices.store(active_count, Ordering::Relaxed);
        active_count
    }
}
