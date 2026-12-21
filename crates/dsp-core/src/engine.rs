use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rtrb::{Consumer, Producer, RingBuffer};
use serde::{Deserialize, Serialize};

use crate::aec::{AecConfig, AecIntensity, AecProcessor};
use crate::dynamics::{NoiseGate, PeakLimiter, SmoothedGain};
use crate::error::DspError;
use crate::mixer::{ClipSamples, MixerCommand, MixerHandle, SoundboardMixer};
use crate::replay::{InstantReplayBuffer, ReplayFrame};
use crate::rnnoise::RnnoiseProcessor;
use crate::telemetry::{
    AB_TEST_FRAMES, AbTestFrame, AbTestRecorder, AtomicMeters, ChannelMeter, MeterSnapshot,
};
use crate::util::{compute_peak_rms_dbfs, copy_sanitized, db_to_linear};
use crate::{FRAME_SAMPLES_10MS, INTERNAL_SAMPLE_RATE};

const CMD_QUEUE_CAPACITY: usize = 256;
const MIXER_CMD_CAPACITY: usize = 256;
const RETIRED_CLIP_CAPACITY: usize = 512;
const REPLAY_QUEUE_CAPACITY: usize = 256; // 2.56 s of lock-free slack between RT and UI
const AB_TEST_QUEUE_CAPACITY: usize = AB_TEST_FRAMES + 32;

/// Complete runtime-adjustable parameter set for the DSP pipeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DspParams {
    /// Enable/bypass WebRTC AEC3 echo cancellation.
    pub aec_enabled: bool,
    /// WebRTC AEC3 suppression aggressiveness preset.
    pub aec_intensity: AecIntensity,
    /// Enable WebRTC's pre-AEC high-pass filter (construction-time flag).
    pub aec_high_pass_filter: bool,
    /// Enable WebRTC's 48 kHz post-filter (construction-time flag).
    pub aec_post_filter: bool,
    /// Enable AEC3's internal noise suppression (default `false`; RNNoise handles NS).
    pub aec_internal_ns: bool,
    /// Enable AEC3's internal AGC2 (default `false`; Gain + Limiter handle dynamics).
    pub aec_internal_agc2: bool,
    /// External render-to-capture delay hint in milliseconds (`0..=500`).
    pub aec_delay_ms: i32,

    /// Enable/bypass RNNoise neural noise suppression.
    pub rnnoise_enabled: bool,

    /// Enable/bypass the smooth hysteresis noise gate.
    pub noise_gate_enabled: bool,
    /// Noise gate open threshold in dBFS (e.g. `-45.0`).
    pub noise_gate_threshold_db: f32,
    /// Noise gate closing hysteresis below threshold in dB (e.g. `4.0`).
    pub noise_gate_hysteresis_db: f32,
    /// Noise gate attack time in ms.
    pub noise_gate_attack_ms: f32,
    /// Noise gate release time in ms.
    pub noise_gate_release_ms: f32,
    /// Noise gate hold time in ms before release begins.
    pub noise_gate_hold_ms: f32,

    /// Pre-DSP microphone input gain in dB (`-40.0..=+24.0`).
    pub input_gain_db: f32,
    /// Post-DSP clean microphone output gain in dB (`-40.0..=+24.0`).
    pub output_gain_db: f32,

    /// Enable/bypass the anti-clipping brickwall peak limiter.
    pub limiter_enabled: bool,
    /// Peak limiter ceiling in dBFS (e.g. `-0.5`).
    pub limiter_ceiling_db: f32,

    /// Quick Mute toggle for the microphone path.
    pub mic_muted: bool,
    /// When `false` (default), Quick Mute mutes the microphone while still allowing soundboard
    /// clips into the virtual mic. When `true`, Quick Mute also mutes soundboard->mic output.
    pub mute_soundboard_with_mic: bool,
}

impl Default for DspParams {
    fn default() -> Self {
        Self {
            aec_enabled: true,
            aec_intensity: AecIntensity::Medium,
            aec_high_pass_filter: true,
            aec_post_filter: true,
            aec_internal_ns: false,
            aec_internal_agc2: false,
            aec_delay_ms: 0,
            rnnoise_enabled: true,
            noise_gate_enabled: false,
            noise_gate_threshold_db: -45.0,
            noise_gate_hysteresis_db: 4.0,
            noise_gate_attack_ms: 5.0,
            noise_gate_release_ms: 80.0,
            noise_gate_hold_ms: 40.0,
            input_gain_db: 0.0,
            output_gain_db: 0.0,
            limiter_enabled: true,
            limiter_ceiling_db: -0.5,
            mic_muted: false,
            mute_soundboard_with_mic: false,
        }
    }
}

impl DspParams {
    /// Extracts the [`AecConfig`] corresponding to these parameters.
    pub fn to_aec_config(&self) -> AecConfig {
        AecConfig {
            enabled: self.aec_enabled,
            intensity: self.aec_intensity,
            enable_high_pass_filter: self.aec_high_pass_filter,
            enable_post_filter: self.aec_post_filter,
            enable_internal_noise_suppression: self.aec_internal_ns,
            enable_internal_agc2: self.aec_internal_agc2,
            initial_delay_ms: self.aec_delay_ms,
        }
    }
}

/// Lock-free control commands sent from the UI/hotkey thread to the RT [`DspEngine`].
#[derive(Debug, Clone)]
pub enum DspCommand {
    /// Apply a full parameter update (all runtime-changeable parameters).
    UpdateParams(DspParams),
    /// Toggle WebRTC AEC3 on/off.
    SetAecEnabled(bool),
    /// Switch WebRTC AEC3 suppression intensity preset.
    SetAecIntensity(AecIntensity),
    /// Update WebRTC AEC3 external delay hint in ms.
    SetAecDelayMs(i32),
    /// Reset WebRTC AEC3 adaptive filter state.
    ResetAec,
    /// Toggle RNNoise on/off.
    SetRnnoiseEnabled(bool),
    /// Reset RNNoise state.
    ResetRnnoise,
    /// Toggle Noise Gate on/off.
    SetNoiseGateEnabled(bool),
    /// Update Noise Gate open threshold in dBFS.
    SetNoiseGateThresholdDb(f32),
    /// Update microphone input gain in dB.
    SetInputGainDb(f32),
    /// Update clean microphone output gain in dB.
    SetOutputGainDb(f32),
    /// Toggle anti-clipping peak limiter on/off.
    SetLimiterEnabled(bool),
    /// Update peak limiter ceiling in dBFS.
    SetLimiterCeilingDb(f32),
    /// Toggle Quick Mute on/off.
    SetMicMuted(bool),
    /// Configure whether Quick Mute also mutes soundboard->mic output.
    SetMuteSoundboardWithMic(bool),
    /// Start a 5-second lock-free raw vs clean A/B calibration capture.
    StartAbTest,
    /// Stop an in-progress A/B calibration capture early.
    StopAbTest,
}

/// Non-RT control handle used by the UI thread to send lock-free parameter commands to [`DspEngine`].
pub struct DspControlHandle {
    cmd_tx: Producer<DspCommand>,
    ab_recording: Arc<AtomicBool>,
}

impl DspControlHandle {
    /// Pushes an arbitrary [`DspCommand`] to the RT engine without blocking.
    pub fn send(&mut self, cmd: DspCommand) -> Result<(), DspError> {
        self.cmd_tx.push(cmd).map_err(|_| DspError::QueueFull)
    }

    /// Sends a full [`DspParams`] update.
    pub fn update_params(&mut self, params: DspParams) -> Result<(), DspError> {
        self.send(DspCommand::UpdateParams(params))
    }

    /// Toggles WebRTC AEC3 on/off.
    pub fn set_aec_enabled(&mut self, enabled: bool) -> Result<(), DspError> {
        self.send(DspCommand::SetAecEnabled(enabled))
    }

    /// Switches AEC3 suppression intensity.
    pub fn set_aec_intensity(&mut self, intensity: AecIntensity) -> Result<(), DspError> {
        self.send(DspCommand::SetAecIntensity(intensity))
    }

    /// Updates AEC3 external delay hint in ms.
    pub fn set_aec_delay_ms(&mut self, delay_ms: i32) -> Result<(), DspError> {
        self.send(DspCommand::SetAecDelayMs(delay_ms))
    }

    /// Resets AEC3 filter state.
    pub fn reset_aec(&mut self) -> Result<(), DspError> {
        self.send(DspCommand::ResetAec)
    }

    /// Toggles RNNoise on/off.
    pub fn set_rnnoise_enabled(&mut self, enabled: bool) -> Result<(), DspError> {
        self.send(DspCommand::SetRnnoiseEnabled(enabled))
    }

    /// Toggles Quick Mute on/off.
    pub fn set_mic_muted(&mut self, muted: bool) -> Result<(), DspError> {
        self.send(DspCommand::SetMicMuted(muted))
    }

    /// Starts a 5-second A/B calibration recording.
    pub fn start_ab_test(&mut self) -> Result<(), DspError> {
        self.send(DspCommand::StartAbTest)
    }

    /// Stops an active A/B calibration recording.
    pub fn stop_ab_test(&mut self) -> Result<(), DspError> {
        self.send(DspCommand::StopAbTest)
    }

    /// Returns true while the RT thread is actively recording the 5-second A/B test.
    pub fn is_ab_recording(&self) -> bool {
        self.ab_recording.load(Ordering::Relaxed)
    }
}

/// Bundle of all `Send` UI-side handles returned by [`create_dsp_channels`].
pub struct DspUiHandles {
    /// Lock-free parameter & A/B control sender.
    pub control: DspControlHandle,
    /// Lock-free post-AEC soundboard mixer handle + off-RT `Arc` reclaimer.
    pub mixer: MixerHandle,
    /// Non-RT 30-second dual-track Instant Replay buffer consumer.
    pub replay: InstantReplayBuffer,
    /// Non-RT 5-second A/B test recording consumer.
    pub ab_test: AbTestRecorder,
    /// Shared lock-free VU meters and DSP telemetry.
    pub meters: Arc<AtomicMeters>,
}

/// `Send` bundle of RT-side channel endpoints moved into the dedicated RT audio worker thread.
///
/// Construct the [`DspEngine`] on the RT thread via [`DspEngine::from_endpoints`] (required
/// because `aec3::pipelines::linear::LinearPipeline` is single-threaded / `!Send`).
pub struct DspRtEndpoints {
    initial_params: DspParams,
    cmd_rx: Consumer<DspCommand>,
    mixer_cmd_rx: Consumer<MixerCommand>,
    retired_clip_tx: Producer<Arc<ClipSamples>>,
    replay_tx: Producer<ReplayFrame>,
    ab_test_tx: Producer<AbTestFrame>,
    meters: Arc<AtomicMeters>,
    active_voices: Arc<AtomicUsize>,
    ab_recording: Arc<AtomicBool>,
}

/// Creates the paired UI-side (`DspUiHandles`) and RT-side (`DspRtEndpoints`) lock-free channels.
///
/// Both returned structs are `Send`, allowing the UI thread to keep `DspUiHandles` and move
/// `DspRtEndpoints` into the spawned audio thread, which then calls [`DspEngine::from_endpoints`].
pub fn create_dsp_channels(initial_params: DspParams) -> (DspUiHandles, DspRtEndpoints) {
    let (cmd_tx, cmd_rx) = RingBuffer::<DspCommand>::new(CMD_QUEUE_CAPACITY);
    let (mixer_cmd_tx, mixer_cmd_rx) = RingBuffer::<MixerCommand>::new(MIXER_CMD_CAPACITY);
    let (retired_clip_tx, retired_clip_rx) =
        RingBuffer::<Arc<ClipSamples>>::new(RETIRED_CLIP_CAPACITY);
    let (replay_tx, replay_rx) = RingBuffer::<ReplayFrame>::new(REPLAY_QUEUE_CAPACITY);
    let (ab_test_tx, ab_test_rx) = RingBuffer::<AbTestFrame>::new(AB_TEST_QUEUE_CAPACITY);

    let meters = Arc::new(AtomicMeters::new());
    let active_voices = Arc::new(AtomicUsize::new(0));
    let ab_recording = Arc::new(AtomicBool::new(false));

    let ui = DspUiHandles {
        control: DspControlHandle {
            cmd_tx,
            ab_recording: Arc::clone(&ab_recording),
        },
        mixer: MixerHandle::new(mixer_cmd_tx, retired_clip_rx, Arc::clone(&active_voices)),
        replay: InstantReplayBuffer::new(replay_rx),
        ab_test: AbTestRecorder::new(ab_test_rx),
        meters: Arc::clone(&meters),
    };

    let rt = DspRtEndpoints {
        initial_params,
        cmd_rx,
        mixer_cmd_rx,
        retired_clip_tx,
        replay_tx,
        ab_test_tx,
        meters,
        active_voices,
        ab_recording,
    };

    (ui, rt)
}

/// Complete real-time OS-agnostic DSP engine operating on `48 kHz`, `10 ms` (`480` samples) frames.
///
/// Signal graph per frame:
/// 1. Drain lock-free control commands (`rtrb`).
/// 2. Sanitize speaker reference + raw mic inputs & meter pre-DSP levels.
/// 3. Smoothed Input Gain.
/// 4. WebRTC AEC3 (`LinearPipeline`, speaker reference -> echo removal).
/// 5. RNNoise (`nnnoiseless`, `[-32768, 32767]` scaled, fade-in safe).
/// 6. Smooth Hysteresis Noise Gate.
/// 7. Smoothed Output Gain + click-free Quick Mute ramp.
/// 8. Push dual-track `(reference, clean_mic)` frame lock-free to Instant Replay (`rtrb`).
/// 9. If 5 s A/B test is active, push `(raw_mic, clean_mic)` frame lock-free (`rtrb`).
/// 10. Render Post-AEC Soundboard Mixer (`mic_mix_out` + `monitor_out`), retiring finished
///     `Arc<ClipSamples>` back to the non-RT thread.
/// 11. Mix clean mic + post-AEC soundboard into `virtual_mic_out`, run brickwall anti-clipping
///     limiters on both `virtual_mic_out` and `monitor_out` (guaranteed strictly `[-1.0, 1.0]`,
///     zero `NaN`/`Inf`).
/// 12. Publish lock-free atomic VU meters & telemetry.
pub struct DspEngine {
    params: DspParams,
    aec: AecProcessor,
    rnnoise: RnnoiseProcessor,
    noise_gate: NoiseGate,
    input_gain: SmoothedGain,
    output_gain: SmoothedGain,
    mic_mute_gain: SmoothedGain,
    sb_mute_gain: SmoothedGain,
    virtual_mic_limiter: PeakLimiter,
    monitor_limiter: PeakLimiter,
    mixer: SoundboardMixer,

    cmd_rx: Consumer<DspCommand>,
    replay_tx: Producer<ReplayFrame>,
    ab_test_tx: Producer<AbTestFrame>,
    meters: Arc<AtomicMeters>,
    ab_recording: Arc<AtomicBool>,
    ab_frames_remaining: usize,
    frames_processed: u64,

    // Pre-allocated RT scratch buffers (zero heap allocation in `process_frame`).
    ref_buf: [f32; FRAME_SAMPLES_10MS],
    raw_mic_buf: [f32; FRAME_SAMPLES_10MS],
    mic_stage_a: [f32; FRAME_SAMPLES_10MS],
    mic_stage_b: [f32; FRAME_SAMPLES_10MS],
    sb_mic_buf: [f32; FRAME_SAMPLES_10MS],
    sb_mon_buf: [f32; FRAME_SAMPLES_10MS],
}

impl DspEngine {
    /// Builds the RT `DspEngine` on the current (audio worker) thread from [`DspRtEndpoints`].
    pub fn from_endpoints(endpoints: DspRtEndpoints) -> Result<Self, DspError> {
        let p = endpoints.initial_params;
        tracing::debug!(
            aec = p.aec_enabled,
            rnnoise = p.rnnoise_enabled,
            gate = p.noise_gate_enabled,
            delay_ms = p.aec_delay_ms,
            "initializing DspEngine on audio thread"
        );
        let aec = AecProcessor::new(&p.to_aec_config())?;
        let rnnoise = RnnoiseProcessor::new(p.rnnoise_enabled);
        let noise_gate = NoiseGate::new(
            p.noise_gate_threshold_db,
            p.noise_gate_hysteresis_db,
            p.noise_gate_attack_ms,
            p.noise_gate_release_ms,
            p.noise_gate_hold_ms,
            INTERNAL_SAMPLE_RATE,
        );
        let input_gain =
            SmoothedGain::new(db_to_linear(p.input_gain_db), 5.0, INTERNAL_SAMPLE_RATE);
        let output_gain =
            SmoothedGain::new(db_to_linear(p.output_gain_db), 5.0, INTERNAL_SAMPLE_RATE);
        let mic_mute_gain = SmoothedGain::new(
            if p.mic_muted { 0.0 } else { 1.0 },
            5.0,
            INTERNAL_SAMPLE_RATE,
        );
        let sb_mute_gain = SmoothedGain::new(
            if p.mic_muted && p.mute_soundboard_with_mic {
                0.0
            } else {
                1.0
            },
            5.0,
            INTERNAL_SAMPLE_RATE,
        );
        let virtual_mic_limiter =
            PeakLimiter::new(p.limiter_ceiling_db, 60.0, INTERNAL_SAMPLE_RATE);
        let monitor_limiter = PeakLimiter::new(-0.5, 60.0, INTERNAL_SAMPLE_RATE);
        let mixer = SoundboardMixer::new(
            endpoints.mixer_cmd_rx,
            endpoints.retired_clip_tx,
            endpoints.active_voices,
        );

        Ok(Self {
            params: p,
            aec,
            rnnoise,
            noise_gate,
            input_gain,
            output_gain,
            mic_mute_gain,
            sb_mute_gain,
            virtual_mic_limiter,
            monitor_limiter,
            mixer,
            cmd_rx: endpoints.cmd_rx,
            replay_tx: endpoints.replay_tx,
            ab_test_tx: endpoints.ab_test_tx,
            meters: endpoints.meters,
            ab_recording: endpoints.ab_recording,
            ab_frames_remaining: 0,
            frames_processed: 0,
            ref_buf: [0.0; FRAME_SAMPLES_10MS],
            raw_mic_buf: [0.0; FRAME_SAMPLES_10MS],
            mic_stage_a: [0.0; FRAME_SAMPLES_10MS],
            mic_stage_b: [0.0; FRAME_SAMPLES_10MS],
            sb_mic_buf: [0.0; FRAME_SAMPLES_10MS],
            sb_mon_buf: [0.0; FRAME_SAMPLES_10MS],
        })
    }

    /// Returns a reference to the active DSP parameter set.
    #[inline]
    pub fn params(&self) -> &DspParams {
        &self.params
    }

    /// Returns the total count of 10 ms frames processed so far.
    #[inline]
    pub fn frames_processed(&self) -> u64 {
        self.frames_processed
    }

    fn apply_mute_targets(&mut self) {
        self.mic_mute_gain
            .set_target_linear(if self.params.mic_muted { 0.0 } else { 1.0 });
        self.sb_mute_gain.set_target_linear(
            if self.params.mic_muted && self.params.mute_soundboard_with_mic {
                0.0
            } else {
                1.0
            },
        );
    }

    fn drain_commands(&mut self) {
        while let Ok(cmd) = self.cmd_rx.pop() {
            match cmd {
                DspCommand::UpdateParams(new_p) => {
                    self.aec.set_enabled(new_p.aec_enabled);
                    self.aec.set_intensity(new_p.aec_intensity);
                    self.aec.set_delay_ms(new_p.aec_delay_ms);
                    self.rnnoise.set_enabled(new_p.rnnoise_enabled);
                    self.noise_gate.configure(
                        new_p.noise_gate_threshold_db,
                        new_p.noise_gate_hysteresis_db,
                        new_p.noise_gate_attack_ms,
                        new_p.noise_gate_release_ms,
                        new_p.noise_gate_hold_ms,
                    );
                    self.input_gain.set_target_db(new_p.input_gain_db);
                    self.output_gain.set_target_db(new_p.output_gain_db);
                    self.virtual_mic_limiter
                        .set_ceiling_db(new_p.limiter_ceiling_db);

                    self.params.aec_enabled = new_p.aec_enabled;
                    self.params.aec_intensity = new_p.aec_intensity;
                    self.params.aec_delay_ms = new_p.aec_delay_ms.clamp(0, 500);
                    self.params.rnnoise_enabled = new_p.rnnoise_enabled;
                    self.params.noise_gate_enabled = new_p.noise_gate_enabled;
                    self.params.noise_gate_threshold_db = new_p.noise_gate_threshold_db;
                    self.params.noise_gate_hysteresis_db = new_p.noise_gate_hysteresis_db;
                    self.params.noise_gate_attack_ms = new_p.noise_gate_attack_ms;
                    self.params.noise_gate_release_ms = new_p.noise_gate_release_ms;
                    self.params.noise_gate_hold_ms = new_p.noise_gate_hold_ms;
                    self.params.input_gain_db = new_p.input_gain_db;
                    self.params.output_gain_db = new_p.output_gain_db;
                    self.params.limiter_enabled = new_p.limiter_enabled;
                    self.params.limiter_ceiling_db = new_p.limiter_ceiling_db;
                    self.params.mic_muted = new_p.mic_muted;
                    self.params.mute_soundboard_with_mic = new_p.mute_soundboard_with_mic;
                    self.apply_mute_targets();
                }
                DspCommand::SetAecEnabled(enabled) => {
                    self.params.aec_enabled = enabled;
                    self.aec.set_enabled(enabled);
                }
                DspCommand::SetAecIntensity(intensity) => {
                    self.params.aec_intensity = intensity;
                    self.aec.set_intensity(intensity);
                }
                DspCommand::SetAecDelayMs(delay_ms) => {
                    self.params.aec_delay_ms = delay_ms.clamp(0, 500);
                    self.aec.set_delay_ms(delay_ms);
                }
                DspCommand::ResetAec => {
                    self.aec.reset();
                }
                DspCommand::SetRnnoiseEnabled(enabled) => {
                    self.params.rnnoise_enabled = enabled;
                    self.rnnoise.set_enabled(enabled);
                }
                DspCommand::ResetRnnoise => {
                    self.rnnoise.reset();
                }
                DspCommand::SetNoiseGateEnabled(enabled) => {
                    self.params.noise_gate_enabled = enabled;
                    if !enabled {
                        self.noise_gate.reset();
                    }
                }
                DspCommand::SetNoiseGateThresholdDb(db) => {
                    self.params.noise_gate_threshold_db = db;
                    self.noise_gate.configure(
                        db,
                        self.params.noise_gate_hysteresis_db,
                        self.params.noise_gate_attack_ms,
                        self.params.noise_gate_release_ms,
                        self.params.noise_gate_hold_ms,
                    );
                }
                DspCommand::SetInputGainDb(db) => {
                    self.params.input_gain_db = db;
                    self.input_gain.set_target_db(db);
                }
                DspCommand::SetOutputGainDb(db) => {
                    self.params.output_gain_db = db;
                    self.output_gain.set_target_db(db);
                }
                DspCommand::SetLimiterEnabled(enabled) => {
                    self.params.limiter_enabled = enabled;
                }
                DspCommand::SetLimiterCeilingDb(db) => {
                    self.params.limiter_ceiling_db = db;
                    self.virtual_mic_limiter.set_ceiling_db(db);
                }
                DspCommand::SetMicMuted(muted) => {
                    self.params.mic_muted = muted;
                    self.apply_mute_targets();
                }
                DspCommand::SetMuteSoundboardWithMic(mute_sb) => {
                    self.params.mute_soundboard_with_mic = mute_sb;
                    self.apply_mute_targets();
                }
                DspCommand::StartAbTest => {
                    self.ab_frames_remaining = AB_TEST_FRAMES;
                    self.ab_recording.store(true, Ordering::Relaxed);
                }
                DspCommand::StopAbTest => {
                    self.ab_frames_remaining = 0;
                    self.ab_recording.store(false, Ordering::Relaxed);
                }
            }
        }
    }

    /// Processes a single 10 ms (`480` samples @ `48 kHz`) frame through the full DSP pipeline.
    ///
    /// Strictly real-time safe: ZERO locks, ZERO heap allocations in `dsp-core`, ZERO panics,
    /// and guaranteed finite outputs strictly within `[-1.0, 1.0]`.
    pub fn process_frame(
        &mut self,
        reference_48k: &[f32; FRAME_SAMPLES_10MS],
        mic_48k: &[f32; FRAME_SAMPLES_10MS],
        virtual_mic_out: &mut [f32; FRAME_SAMPLES_10MS],
        monitor_out: &mut [f32; FRAME_SAMPLES_10MS],
    ) {
        // 1. Lock-free parameter updates.
        self.drain_commands();

        // 2. Sanitize inputs and compute pre-DSP meters.
        copy_sanitized(reference_48k, &mut self.ref_buf);
        copy_sanitized(mic_48k, &mut self.raw_mic_buf);
        let (ref_peak, ref_rms) = compute_peak_rms_dbfs(&self.ref_buf);
        let (raw_peak, raw_rms) = compute_peak_rms_dbfs(&self.raw_mic_buf);

        // 3. Input Gain (smoothed per-sample).
        self.mic_stage_a.copy_from_slice(&self.raw_mic_buf);
        self.input_gain.process_in_place(&mut self.mic_stage_a);

        // 4. WebRTC AEC3 (speaker reference + mic capture -> echo-cancelled mic).
        self.aec
            .process_frame(&self.ref_buf, &self.mic_stage_a, &mut self.mic_stage_b);

        // 5. RNNoise neural noise suppression.
        let vad = self.rnnoise.process_in_place(&mut self.mic_stage_b);

        // 6. Optional smooth Noise Gate with hysteresis.
        let gate_gain = if self.params.noise_gate_enabled {
            self.noise_gate.process_in_place(&mut self.mic_stage_b)
        } else {
            1.0
        };

        // 7. Output Gain + Quick Mute smooth ramp.
        self.output_gain.process_in_place(&mut self.mic_stage_b);
        self.mic_mute_gain.process_in_place(&mut self.mic_stage_b);

        let (clean_peak, clean_rms) = compute_peak_rms_dbfs(&self.mic_stage_b);

        // 8. Push dual-track frame lock-free into Instant Replay ring buffer.
        let _ = self.replay_tx.push(ReplayFrame {
            reference: self.ref_buf,
            clean_mic: self.mic_stage_b,
        });

        // 9. Lock-free 5-second A/B test capture.
        if self.ab_frames_remaining > 0 {
            let _ = self.ab_test_tx.push(AbTestFrame {
                raw_mic: self.raw_mic_buf,
                clean_mic: self.mic_stage_b,
            });
            self.ab_frames_remaining -= 1;
            if self.ab_frames_remaining == 0 {
                self.ab_recording.store(false, Ordering::Relaxed);
            }
        }

        // 10. Post-AEC Soundboard Mixer (never cancelled by AEC3!).
        let active_voices = self
            .mixer
            .process_frame(&mut self.sb_mic_buf, &mut self.sb_mon_buf);
        self.sb_mute_gain.process_in_place(&mut self.sb_mic_buf);

        // 11. Combine clean mic + post-AEC soundboard and apply anti-clipping limiters.
        for i in 0..FRAME_SAMPLES_10MS {
            virtual_mic_out[i] = self.mic_stage_b[i] + self.sb_mic_buf[i];
            monitor_out[i] = self.sb_mon_buf[i];
        }

        let limiter_gr_db = self
            .virtual_mic_limiter
            .process_in_place(virtual_mic_out, self.params.limiter_enabled);
        let _ = self.monitor_limiter.process_in_place(monitor_out, true);

        let (vmic_peak, vmic_rms) = compute_peak_rms_dbfs(virtual_mic_out);
        let (mon_peak, mon_rms) = compute_peak_rms_dbfs(monitor_out);

        // 12. Publish lock-free telemetry snapshot.
        self.frames_processed = self.frames_processed.wrapping_add(1);
        self.meters.publish(&MeterSnapshot {
            raw_mic: ChannelMeter {
                peak_dbfs: raw_peak,
                rms_dbfs: raw_rms,
            },
            clean_mic: ChannelMeter {
                peak_dbfs: clean_peak,
                rms_dbfs: clean_rms,
            },
            reference: ChannelMeter {
                peak_dbfs: ref_peak,
                rms_dbfs: ref_rms,
            },
            virtual_mic_out: ChannelMeter {
                peak_dbfs: vmic_peak,
                rms_dbfs: vmic_rms,
            },
            local_monitor_out: ChannelMeter {
                peak_dbfs: mon_peak,
                rms_dbfs: mon_rms,
            },
            rnnoise_vad: vad,
            gate_gain,
            limiter_gr_db,
            active_voices: active_voices as u32,
            frames_processed: self.frames_processed,
            aec_active: self.aec.is_enabled(),
        });
    }
}
