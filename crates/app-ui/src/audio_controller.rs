//! Real-time audio engine orchestrator bridging `platform::AudioBackend` streams
//! and `dsp_core::DspEngine` via lock-free `rtrb` ring buffers and adaptive resamplers.
//!
//! # Real-Time Safety Contract
//! The dedicated RT audio worker thread constructs [`DspEngine::from_endpoints`] on-thread
//! (required because WebRTC `aec3::LinearPipeline` is `!Send`) and executes a strictly
//! lock-free, allocation-free, panic-free 10 ms (`480` samples @ `48 kHz`) processing loop:
//! - ZERO mutexes, RwLocks, or condition variables.
//! - ZERO heap allocations or `Vec`/`Arc` drops inside the RT loop (retired I/O bundles and
//!   finished `Arc<ClipSamples>` are returned lock-free to the UI thread for off-RT dropping).
//! - ZERO `.unwrap()`, `.expect()`, or `panic!()` calls in the RT loop.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dsp_core::{
    AbTestRecorder, AdaptiveResampler, ClipSamples, DriftControlConfig, DspEngine, DspParams,
    DspRtEndpoints, DspUiHandles, FRAME_SAMPLES_10MS, INTERNAL_SAMPLE_RATE, InstantReplayBuffer,
    MeterSnapshot, create_dsp_channels,
};
use library::{DecodedClip, SoundClip};
use platform::{
    AudioBackend, AudioDeviceDirection, DeviceInventory, PlatformError, PlatformEvent,
    StreamConfig, StreamHandle, StreamStatus, create_audio_backend,
};
use rtrb::{Consumer, Producer, RingBuffer};

/// Ring buffer capacity between OS audio streams and the RT DSP worker (~170 ms @ 48 kHz,
/// ~85 ms @ 96 kHz — ample headroom for 30 ms PI drift targets without excess latency).
const STREAM_RING_CAPACITY: usize = 8_192;

/// Capacity of the lock-free I/O swap queue between UI and RT audio worker.
const IO_SWAP_QUEUE_CAPACITY: usize = 8;

/// Target 10 ms RT audio frame cadence.
const FRAME_PERIOD: Duration = Duration::from_millis(10);

/// Reserved logical clip ID range for local-only preview playback (clip preview, replay trim, A/B).
const PREVIEW_CLIP_ID: u64 = u64::MAX - 1;

/// Device selection applied to the audio controller.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AudioDeviceSelection {
    pub mic_device_id: Option<String>,
    pub loopback_device_id: Option<String>,
    pub virtual_mic_device_id: Option<String>,
    pub monitor_device_id: Option<String>,
    pub monitor_enabled: bool,
}

/// Summary of currently active OS streams for UI status badges.
#[derive(Debug, Clone, Default)]
pub struct StreamHealthSummary {
    pub mic_name: Option<String>,
    pub mic_rate: u32,
    pub mic_status: Option<StreamStatus>,
    pub loopback_name: Option<String>,
    pub loopback_rate: u32,
    pub loopback_status: Option<StreamStatus>,
    pub vmic_name: Option<String>,
    pub vmic_rate: u32,
    pub vmic_status: Option<StreamStatus>,
    pub monitor_name: Option<String>,
    pub monitor_rate: u32,
    pub monitor_status: Option<StreamStatus>,
    pub last_error: Option<String>,
}

/// Input endpoint (capture or loopback) paired with its pre-allocated adaptive resampler.
struct InputIo {
    consumer: Consumer<f32>,
    resampler: AdaptiveResampler,
}

/// Output endpoint (virtual mic or local monitor) paired with its pre-allocated adaptive resampler.
struct OutputIo {
    producer: Producer<f32>,
    resampler: AdaptiveResampler,
}

/// Complete set of lock-free stream endpoints owned by the RT worker thread.
///
/// Always constructed on the UI thread and retired back to the UI thread via `rtrb` so the RT
/// thread never allocates or frees resampler scratch buffers.
#[derive(Default)]
struct RtIoBundle {
    mic: Option<InputIo>,
    loopback: Option<InputIo>,
    virtual_mic: Option<OutputIo>,
    local_monitor: Option<OutputIo>,
}

struct RtWorkerArgs {
    rt_endpoints: DspRtEndpoints,
    io_swap_rx: Consumer<RtIoBundle>,
    io_retire_tx: Producer<RtIoBundle>,
    stop_flag: Arc<AtomicBool>,
    monitor_enabled: Arc<AtomicBool>,
    monitor_volume_bits: Arc<AtomicU32>,
    rt_running: Arc<AtomicBool>,
    init_failed: Arc<AtomicBool>,
}

/// Non-RT controller managing OS audio streams, the RT DSP worker thread, lock-free mixer,
/// instant replay buffer, A/B test recorder, and clip `Arc<ClipSamples>` cache.
pub struct AudioController {
    backend: Option<Box<dyn AudioBackend>>,
    inventory: DeviceInventory,
    selection: AudioDeviceSelection,

    // Live OS stream handles (owned on UI thread; stopped/dropped cleanly off-RT).
    mic_stream: Option<StreamHandle>,
    loopback_stream: Option<StreamHandle>,
    vmic_stream: Option<StreamHandle>,
    monitor_stream: Option<StreamHandle>,

    // Sample rates each active AdaptiveResampler was constructed with (used to detect live
    // sample-rate changes after StreamRecovered, since StreamHandle updates atomically first).
    mic_resampler_rate: u32,
    loopback_resampler_rate: u32,
    vmic_resampler_rate: u32,
    monitor_resampler_rate: u32,

    // Grace deadline so monitor_enabled stays forced ON long enough for the RT mixer to pick up
    // a newly enqueued local preview voice before poll_and_maintain() sees active_voice_count==0.
    preview_grace_until: Option<Instant>,

    // Lock-free channels to/from the RT audio worker.
    ui_handles: DspUiHandles,
    io_swap_tx: Producer<RtIoBundle>,
    io_retire_rx: Consumer<RtIoBundle>,
    stop_flag: Arc<AtomicBool>,
    monitor_enabled: Arc<AtomicBool>,
    monitor_volume_bits: Arc<AtomicU32>,
    rt_running: Arc<AtomicBool>,
    init_failed: Arc<AtomicBool>,
    rt_thread: Option<JoinHandle<()>>,

    // Cached `Arc<ClipSamples>` keyed by clip UUID string so hotkeys/clicks don't re-clone audio.
    clip_cache: HashMap<String, (f32, Arc<ClipSamples>)>,
    next_clip_num_id: AtomicU64,
    last_error: Option<String>,
}

impl AudioController {
    /// Creates the audio controller, initializes the platform backend (degrading gracefully if
    /// unavailable), starts the RT DSP worker thread, and opens initial audio streams.
    pub fn new(
        initial_params: DspParams,
        mut selection: AudioDeviceSelection,
        initial_master_volume: f32,
        initial_monitor_volume: f32,
    ) -> Self {
        let (mut ui_handles, rt_endpoints) = create_dsp_channels(initial_params);
        let _ = ui_handles
            .mixer
            .set_master_volume(initial_master_volume.clamp(0.0, 2.0));

        let (io_swap_tx, io_swap_rx) = RingBuffer::<RtIoBundle>::new(IO_SWAP_QUEUE_CAPACITY);
        let (io_retire_tx, io_retire_rx) = RingBuffer::<RtIoBundle>::new(IO_SWAP_QUEUE_CAPACITY);

        let stop_flag = Arc::new(AtomicBool::new(false));
        let monitor_enabled = Arc::new(AtomicBool::new(selection.monitor_enabled));
        let monitor_volume_bits = Arc::new(AtomicU32::new(
            initial_monitor_volume.clamp(0.0, 2.0).to_bits(),
        ));
        let rt_running = Arc::new(AtomicBool::new(false));
        let init_failed = Arc::new(AtomicBool::new(false));

        let worker_args = RtWorkerArgs {
            rt_endpoints,
            io_swap_rx,
            io_retire_tx,
            stop_flag: Arc::clone(&stop_flag),
            monitor_enabled: Arc::clone(&monitor_enabled),
            monitor_volume_bits: Arc::clone(&monitor_volume_bits),
            rt_running: Arc::clone(&rt_running),
            init_failed: Arc::clone(&init_failed),
        };

        let rt_thread = thread::Builder::new()
            .name("dsp-rt-audio".to_string())
            .spawn(move || rt_audio_worker(worker_args))
            .ok();

        let mut last_error = None;
        let backend = match create_audio_backend() {
            Ok(b) => Some(b),
            Err(err) => {
                let msg = format!("Audio backend unavailable: {err}");
                tracing::warn!("{msg}");
                last_error = Some(msg);
                None
            }
        };

        let inventory = if let Some(ref b) = backend {
            match b.enumerate_devices() {
                Ok(inv) => inv,
                Err(err) => {
                    let msg = format!("Device enumeration failed: {err}");
                    tracing::warn!("{msg}");
                    last_error = Some(msg);
                    DeviceInventory::default()
                }
            }
        } else {
            DeviceInventory::default()
        };

        // Auto-select VB-Cable as virtual mic output if the user hasn't picked one yet.
        if selection.virtual_mic_device_id.is_none()
            && let Some(ref vb) = inventory.detected_vb_cable
        {
            selection.virtual_mic_device_id = Some(vb.id.clone());
        }

        let mut controller = Self {
            backend,
            inventory,
            selection: selection.clone(),
            mic_stream: None,
            loopback_stream: None,
            vmic_stream: None,
            monitor_stream: None,
            mic_resampler_rate: 0,
            loopback_resampler_rate: 0,
            vmic_resampler_rate: 0,
            monitor_resampler_rate: 0,
            preview_grace_until: None,
            ui_handles,
            io_swap_tx,
            io_retire_rx,
            stop_flag,
            monitor_enabled,
            monitor_volume_bits,
            rt_running,
            init_failed,
            rt_thread,
            clip_cache: HashMap::new(),
            next_clip_num_id: AtomicU64::new(1),
            last_error,
        };

        controller.apply_device_selection(selection);
        controller
    }

    /// Returns the most recently enumerated audio device inventory.
    pub fn inventory(&self) -> &DeviceInventory {
        &self.inventory
    }

    /// Returns the active device selection.
    pub fn selection(&self) -> &AudioDeviceSelection {
        &self.selection
    }

    /// Returns `true` if the RT audio worker thread is running normally.
    pub fn is_rt_running(&self) -> bool {
        self.rt_running.load(Ordering::Relaxed) && !self.init_failed.load(Ordering::Relaxed)
    }

    /// Returns the latest lock-free VU meters and DSP telemetry snapshot.
    pub fn meter_snapshot(&self) -> MeterSnapshot {
        self.ui_handles.meters.snapshot()
    }

    /// Mutable access to the 30-second Instant Replay consumer buffer.
    pub fn replay_mut(&mut self) -> &mut InstantReplayBuffer {
        &mut self.ui_handles.replay
    }

    /// Shared access to the 30-second Instant Replay consumer buffer.
    pub fn replay(&self) -> &InstantReplayBuffer {
        &self.ui_handles.replay
    }

    /// Shared access to the 5-second A/B test recorder.
    pub fn ab_test(&self) -> &AbTestRecorder {
        &self.ui_handles.ab_test
    }

    /// Returns true while the RT engine is actively recording a 5-second A/B test take.
    pub fn is_ab_recording(&self) -> bool {
        self.ui_handles.control.is_ab_recording()
    }

    /// Returns the number of currently active soundboard voices.
    pub fn active_voices(&self) -> usize {
        self.ui_handles.mixer.active_voice_count()
    }

    /// Summarizes the status and sample rates of all open audio streams.
    pub fn stream_health(&self) -> StreamHealthSummary {
        StreamHealthSummary {
            mic_name: self
                .mic_stream
                .as_ref()
                .map(|s| s.device_name().to_string()),
            mic_rate: self
                .mic_stream
                .as_ref()
                .map_or(0, StreamHandle::sample_rate),
            mic_status: self.mic_stream.as_ref().map(StreamHandle::status),
            loopback_name: self
                .loopback_stream
                .as_ref()
                .map(|s| s.device_name().to_string()),
            loopback_rate: self
                .loopback_stream
                .as_ref()
                .map_or(0, StreamHandle::sample_rate),
            loopback_status: self.loopback_stream.as_ref().map(StreamHandle::status),
            vmic_name: self
                .vmic_stream
                .as_ref()
                .map(|s| s.device_name().to_string()),
            vmic_rate: self
                .vmic_stream
                .as_ref()
                .map_or(0, StreamHandle::sample_rate),
            vmic_status: self.vmic_stream.as_ref().map(StreamHandle::status),
            monitor_name: self
                .monitor_stream
                .as_ref()
                .map(|s| s.device_name().to_string()),
            monitor_rate: self
                .monitor_stream
                .as_ref()
                .map_or(0, StreamHandle::sample_rate),
            monitor_status: self.monitor_stream.as_ref().map(StreamHandle::status),
            last_error: self.last_error.clone(),
        }
    }

    /// Returns `(default_capture_is_vb_cable, default_render_is_vb_cable)` so the UI can warn
    /// the user if installing VB-Cable took over the Windows default mic or speakers.
    pub fn is_windows_default_vb_cable(&self) -> (bool, bool) {
        let cap_is_vb = self
            .inventory
            .default_capture()
            .is_some_and(|d| d.is_virtual_cable);
        let ren_is_vb = self
            .inventory
            .default_render()
            .is_some_and(|d| d.is_virtual_cable);
        (cap_is_vb, ren_is_vb)
    }

    /// Re-enumerates OS audio devices without disturbing active streams unless the user applies changes.
    pub fn refresh_devices(&mut self) -> Result<&DeviceInventory, PlatformError> {
        let Some(ref backend) = self.backend else {
            return Err(PlatformError::InitializationFailed(
                "audio backend is not initialized".to_string(),
            ));
        };
        let inv = backend.enumerate_devices()?;
        self.inventory = inv;
        Ok(&self.inventory)
    }

    /// Applies a new device selection, cleanly restarting OS streams and swapping lock-free
    /// ring-buffer/resampler endpoints into the RT thread without stopping `DspEngine`.
    pub fn apply_device_selection(&mut self, selection: AudioDeviceSelection) {
        self.selection = selection.clone();
        self.monitor_enabled
            .store(selection.monitor_enabled, Ordering::Relaxed);

        // Drain any previously retired I/O bundles before swapping.
        self.reclaim_retired_io();

        // First swap an empty bundle into the RT thread and stop old streams so no old
        // producer/consumer is accessed after we drop the OS handles.
        let _ = self.io_swap_tx.push(RtIoBundle::default());
        self.stop_all_streams();

        let Some(ref backend) = self.backend else {
            return;
        };

        let mut errors: Vec<String> = Vec::new();
        let mut new_io = RtIoBundle::default();

        // 1. Physical microphone capture stream (never auto-route System Default to VB-Cable)
        let (mic_prod, mic_cons) = RingBuffer::<f32>::new(STREAM_RING_CAPACITY);
        let mic_cfg = StreamConfig {
            device_id: resolve_physical_device_id(
                selection.mic_device_id.as_deref(),
                &self.inventory.capture_devices,
            ),
            target_sample_rate: INTERNAL_SAMPLE_RATE,
            channels: 1,
            buffer_ms: 10,
            fallback_to_default: true,
        };
        match backend.start_capture_stream(mic_cfg, mic_prod) {
            Ok(handle) => {
                let rate = handle.sample_rate().max(8_000);
                match AdaptiveResampler::new_input(
                    rate,
                    INTERNAL_SAMPLE_RATE,
                    FRAME_SAMPLES_10MS,
                    DriftControlConfig::for_sample_rate(rate),
                ) {
                    Ok(resampler) => {
                        tracing::info!(
                            device = handle.device_name(),
                            sample_rate = rate,
                            "started mic capture stream"
                        );
                        self.mic_stream = Some(handle);
                        self.mic_resampler_rate = rate;
                        new_io.mic = Some(InputIo {
                            consumer: mic_cons,
                            resampler,
                        });
                    }
                    Err(err) => {
                        errors.push(format!("Mic resampler init failed: {err}"));
                    }
                }
            }
            Err(err) => {
                tracing::warn!("Mic capture stream unavailable: {err}");
                errors.push(format!("Mic: {err}"));
            }
        }

        // 2. Speaker loopback reference stream (for WebRTC AEC3 & Instant Replay; never auto-route to VB-Cable)
        let (ref_prod, ref_cons) = RingBuffer::<f32>::new(STREAM_RING_CAPACITY);
        let loopback_cfg = StreamConfig {
            device_id: resolve_physical_device_id(
                selection.loopback_device_id.as_deref(),
                &self.inventory.render_devices,
            ),
            target_sample_rate: INTERNAL_SAMPLE_RATE,
            channels: 1,
            buffer_ms: 10,
            fallback_to_default: true,
        };
        match backend.start_loopback_stream(loopback_cfg, ref_prod) {
            Ok(handle) => {
                let rate = handle.sample_rate().max(8_000);
                match AdaptiveResampler::new_input(
                    rate,
                    INTERNAL_SAMPLE_RATE,
                    FRAME_SAMPLES_10MS,
                    DriftControlConfig::for_sample_rate(rate),
                ) {
                    Ok(resampler) => {
                        tracing::info!(
                            device = handle.device_name(),
                            sample_rate = rate,
                            "started speaker loopback stream"
                        );
                        self.loopback_stream = Some(handle);
                        self.loopback_resampler_rate = rate;
                        new_io.loopback = Some(InputIo {
                            consumer: ref_cons,
                            resampler,
                        });
                    }
                    Err(err) => {
                        errors.push(format!("Loopback resampler init failed: {err}"));
                    }
                }
            }
            Err(err) => {
                tracing::warn!("Loopback stream unavailable: {err}");
                errors.push(format!("Loopback: {err}"));
            }
        }

        // 3. Virtual microphone render output (VB-Cable) — NEVER fall back to default speakers!
        let vmic_target_id = selection
            .virtual_mic_device_id
            .as_deref()
            .and_then(|id| resolve_device_id(Some(id), &self.inventory.render_devices))
            .or_else(|| {
                self.inventory
                    .detected_vb_cable
                    .as_ref()
                    .map(|d| d.id.clone())
            });

        if let Some(vmic_id) = vmic_target_id {
            let (vmic_prod, vmic_cons) = RingBuffer::<f32>::new(STREAM_RING_CAPACITY);
            let vmic_cfg = StreamConfig {
                device_id: Some(vmic_id),
                target_sample_rate: INTERNAL_SAMPLE_RATE,
                channels: 1,
                buffer_ms: 10,
                fallback_to_default: false,
            };
            match backend.start_render_stream(vmic_cfg, vmic_cons) {
                Ok(handle) => {
                    let rate = handle.sample_rate().max(8_000);
                    match AdaptiveResampler::new_output(
                        INTERNAL_SAMPLE_RATE,
                        rate,
                        FRAME_SAMPLES_10MS,
                        DriftControlConfig::for_sample_rate(rate),
                    ) {
                        Ok(resampler) => {
                            tracing::info!(
                                device = handle.device_name(),
                                sample_rate = rate,
                                "started virtual mic render stream"
                            );
                            self.vmic_stream = Some(handle);
                            self.vmic_resampler_rate = rate;
                            new_io.virtual_mic = Some(OutputIo {
                                producer: vmic_prod,
                                resampler,
                            });
                        }
                        Err(err) => {
                            errors.push(format!("Virtual mic resampler init failed: {err}"));
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!("Virtual mic render stream unavailable: {err}");
                    errors.push(format!("Virtual Mic: {err}"));
                }
            }
        } else {
            tracing::info!("No VB-Cable / virtual mic selected; running without virtual mic sink");
        }

        // 4. Optional local monitor render output (for clip preview, replay trim, A/B test, sidetone)
        let monitor_target = resolve_physical_device_id(
            selection.monitor_device_id.as_deref(),
            &self.inventory.render_devices,
        );
        // Always open the monitor render stream when a render device exists so preview/A/B works
        // even if live soundboard sidetone monitoring is toggled off.
        if !self.inventory.render_devices.is_empty() {
            let (mon_prod, mon_cons) = RingBuffer::<f32>::new(STREAM_RING_CAPACITY);
            let mon_cfg = StreamConfig {
                device_id: monitor_target,
                target_sample_rate: INTERNAL_SAMPLE_RATE,
                channels: 1,
                buffer_ms: 10,
                fallback_to_default: true,
            };
            match backend.start_render_stream(mon_cfg, mon_cons) {
                Ok(handle) => {
                    let rate = handle.sample_rate().max(8_000);
                    match AdaptiveResampler::new_output(
                        INTERNAL_SAMPLE_RATE,
                        rate,
                        FRAME_SAMPLES_10MS,
                        DriftControlConfig::for_sample_rate(rate),
                    ) {
                        Ok(resampler) => {
                            tracing::info!(
                                device = handle.device_name(),
                                sample_rate = rate,
                                "started local monitor render stream"
                            );
                            self.monitor_stream = Some(handle);
                            self.monitor_resampler_rate = rate;
                            new_io.local_monitor = Some(OutputIo {
                                producer: mon_prod,
                                resampler,
                            });
                        }
                        Err(err) => {
                            errors.push(format!("Monitor resampler init failed: {err}"));
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!("Local monitor stream unavailable: {err}");
                    errors.push(format!("Monitor: {err}"));
                }
            }
        }

        // Push the new I/O bundle lock-free to the RT thread.
        if self.io_swap_tx.push(new_io).is_err() {
            tracing::warn!("RT I/O swap queue full; retrying after brief drain");
            self.reclaim_retired_io();
        }

        self.last_error = if errors.is_empty() {
            None
        } else {
            Some(errors.join(" | "))
        };
    }

    /// Plays a soundboard clip via the lock-free post-AEC mixer.
    pub fn play_clip(
        &mut self,
        clip: &SoundClip,
        decoded: Arc<DecodedClip>,
        send_to_mic: bool,
        send_to_monitor: bool,
    ) {
        let key = clip.id.to_string();
        let norm_gain = if clip.normalize {
            clip.normalization_gain
        } else {
            1.0
        };

        let cached_arc = match self.clip_cache.get(&key) {
            Some((cached_norm, arc)) if (*cached_norm - norm_gain).abs() < 1e-4 => Arc::clone(arc),
            _ => {
                let arc = Arc::new(ClipSamples::new(decoded.samples.clone(), norm_gain));
                self.clip_cache.insert(key, (norm_gain, Arc::clone(&arc)));
                arc
            }
        };

        let numeric_id = self.next_clip_num_id.fetch_add(1, Ordering::Relaxed);
        let is_local_preview = !send_to_mic && send_to_monitor;
        let effective_monitor = if is_local_preview {
            self.preview_grace_until = Some(Instant::now() + Duration::from_millis(150));
            self.monitor_enabled.store(true, Ordering::Relaxed);
            true
        } else {
            send_to_monitor && self.selection.monitor_enabled
        };
        if let Err(err) = self.ui_handles.mixer.play(
            numeric_id,
            cached_arc,
            clip.volume,
            send_to_mic,
            effective_monitor,
        ) {
            tracing::warn!("failed to enqueue clip playback: {err}");
        }
    }

    /// Plays arbitrary 48 kHz mono samples ONLY to the local monitor output (never to Discord/mic)
    /// with unity gain (`1.0`).
    #[allow(dead_code)]
    pub fn preview_samples(&mut self, samples: Vec<f32>) {
        self.preview_samples_with_gain(samples, 1.0);
    }

    /// Plays arbitrary 48 kHz mono samples ONLY to the local monitor output (never to Discord/mic)
    /// with an explicit loudness normalization multiplier (`norm_gain`, safely clamped to `0.0..=16.0`).
    ///
    /// Used for soundboard clip preview, Instant Replay trim audition, and 5s A/B Raw vs Clean.
    pub fn preview_samples_with_gain(&mut self, samples: Vec<f32>, norm_gain: f32) {
        if samples.is_empty() {
            return;
        }
        let safe_gain = if norm_gain.is_finite() {
            norm_gain.clamp(0.0, 16.0)
        } else {
            1.0
        };
        // Stop any previous preview voice so rapid A/B comparisons switch instantaneously.
        let _ = self.ui_handles.mixer.stop_clip(PREVIEW_CLIP_ID);
        let clip = Arc::new(ClipSamples::new(samples, safe_gain));
        // Ensure monitor output is audible for previews even if sidetone is off, and keep a
        // short grace window so poll_and_maintain() doesn't reset monitor_enabled before the RT
        // worker pops MixerCommand::Play and increments active_voice_count().
        self.preview_grace_until = Some(Instant::now() + Duration::from_millis(150));
        self.monitor_enabled.store(true, Ordering::Relaxed);
        if let Err(err) = self
            .ui_handles
            .mixer
            .play(PREVIEW_CLIP_ID, clip, 1.0, false, true)
        {
            tracing::warn!("failed to enqueue preview playback: {err}");
        }
    }

    /// Stops all currently playing soundboard & preview voices immediately.
    pub fn stop_all(&mut self) {
        self.preview_grace_until = None;
        let _ = self.ui_handles.mixer.stop_all();
    }

    /// Pushes a complete DSP parameter update lock-free to the RT engine.
    pub fn update_dsp_params(&mut self, params: DspParams) {
        let _ = self.ui_handles.control.update_params(params);
    }

    /// Sets Quick Mute state lock-free.
    pub fn set_mic_muted(&mut self, muted: bool) {
        let _ = self.ui_handles.control.set_mic_muted(muted);
    }

    /// Resets the WebRTC AEC3 adaptive filter state lock-free.
    pub fn reset_aec(&mut self) {
        let _ = self.ui_handles.control.reset_aec();
    }

    /// Updates master soundboard linear volume (`0.0..=2.0`).
    pub fn set_master_volume(&mut self, volume: f32) {
        let _ = self
            .ui_handles
            .mixer
            .set_master_volume(volume.clamp(0.0, 2.0));
    }

    /// Updates whether soundboard clips are monitored locally through speakers.
    pub fn set_monitor_enabled(&mut self, enabled: bool) {
        self.selection.monitor_enabled = enabled;
        self.monitor_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Updates local monitor linear volume (`0.0..=2.0`).
    pub fn set_monitor_volume(&mut self, volume: f32) {
        self.monitor_volume_bits
            .store(volume.clamp(0.0, 2.0).to_bits(), Ordering::Relaxed);
    }

    /// Starts a fresh 5-second A/B raw vs clean microphone test recording.
    pub fn start_ab_test(&mut self) {
        self.ui_handles.ab_test.reset();
        let _ = self.ui_handles.control.start_ab_test();
    }

    /// Stops an in-progress 5-second A/B test recording early.
    pub fn stop_ab_test(&mut self) {
        let _ = self.ui_handles.control.stop_ab_test();
    }

    /// Invalidates a clip from the local `Arc<ClipSamples>` cache (e.g. after deletion or update).
    pub fn invalidate_clip_cache(&mut self, clip_id: &str) {
        self.clip_cache.remove(clip_id);
    }

    /// Must be called periodically from the UI `logic()` loop (even when hidden in tray):
    /// - Reclaims finished `Arc<ClipSamples>` and retired `RtIoBundle`s off the RT thread.
    /// - Drains the 30s Instant Replay buffer and 5s A/B test recorder.
    /// - Polls platform audio hotplug & recovery events and refreshes streams when needed.
    pub fn poll_and_maintain(&mut self) -> Vec<PlatformEvent> {
        self.ui_handles.mixer.reclaim_retired();
        self.reclaim_retired_io();
        self.ui_handles.replay.drain();
        self.ui_handles.ab_test.drain();

        // Restore user's monitor_enabled preference when no preview voice is playing and any
        // newly-triggered preview has cleared its RT command-pickup grace window.
        let in_preview_grace = self
            .preview_grace_until
            .is_some_and(|until| Instant::now() < until);
        if !in_preview_grace {
            self.preview_grace_until = None;
            if self.ui_handles.mixer.active_voice_count() == 0 {
                self.monitor_enabled
                    .store(self.selection.monitor_enabled, Ordering::Relaxed);
            }
        }

        let events = match self.backend {
            Some(ref backend) => backend.poll_events(),
            None => Vec::new(),
        };

        let mut need_refresh_inventory = false;
        let mut need_reapply_streams = false;

        // Also detect any live atomic sample-rate drift on active StreamHandles vs the rate
        // their AdaptiveResampler was built with.
        if self.mic_stream.as_ref().is_some_and(|s| {
            self.mic_resampler_rate != 0 && s.sample_rate() != self.mic_resampler_rate
        }) || self.loopback_stream.as_ref().is_some_and(|s| {
            self.loopback_resampler_rate != 0 && s.sample_rate() != self.loopback_resampler_rate
        }) || self.vmic_stream.as_ref().is_some_and(|s| {
            self.vmic_resampler_rate != 0 && s.sample_rate() != self.vmic_resampler_rate
        }) || self.monitor_stream.as_ref().is_some_and(|s| {
            self.monitor_resampler_rate != 0 && s.sample_rate() != self.monitor_resampler_rate
        }) {
            need_reapply_streams = true;
        }

        for ev in &events {
            match ev {
                PlatformEvent::DeviceAdded(_)
                | PlatformEvent::DeviceRemoved(_)
                | PlatformEvent::DefaultDeviceChanged { .. } => {
                    need_refresh_inventory = true;
                }
                PlatformEvent::StreamRecovered {
                    direction,
                    sample_rate,
                    ..
                } => {
                    let rate_changed = match direction {
                        AudioDeviceDirection::Capture => {
                            self.mic_resampler_rate != 0 && self.mic_resampler_rate != *sample_rate
                        }
                        AudioDeviceDirection::Loopback => {
                            self.loopback_resampler_rate != 0
                                && self.loopback_resampler_rate != *sample_rate
                        }
                        AudioDeviceDirection::Render => {
                            let vmic_diff = self.vmic_resampler_rate != 0
                                && self
                                    .vmic_stream
                                    .as_ref()
                                    .is_some_and(|s| s.sample_rate() != self.vmic_resampler_rate);
                            let mon_diff = self.monitor_resampler_rate != 0
                                && self.monitor_stream.as_ref().is_some_and(|s| {
                                    s.sample_rate() != self.monitor_resampler_rate
                                });
                            vmic_diff || mon_diff
                        }
                    };
                    if rate_changed {
                        tracing::info!(
                            ?direction,
                            sample_rate,
                            "stream recovered with new sample rate; rebuilding resamplers"
                        );
                        need_reapply_streams = true;
                    }
                }
                PlatformEvent::StreamError(msg) => {
                    self.last_error = Some(msg.clone());
                }
            }
        }

        if need_refresh_inventory {
            let had_vb_cable = self.inventory.detected_vb_cable.is_some();
            if self.refresh_devices().is_ok() {
                // If VB-Cable just appeared and user had none selected, auto-attach it!
                if !had_vb_cable
                    && self.selection.virtual_mic_device_id.is_none()
                    && let Some(ref vb) = self.inventory.detected_vb_cable
                {
                    self.selection.virtual_mic_device_id = Some(vb.id.clone());
                    need_reapply_streams = true;
                }
            }
        }

        if need_reapply_streams {
            let sel = self.selection.clone();
            self.apply_device_selection(sel);
        }

        events
    }

    fn reclaim_retired_io(&mut self) {
        while let Ok(retired) = self.io_retire_rx.pop() {
            drop(retired);
        }
    }

    fn stop_all_streams(&mut self) {
        if let Some(mut s) = self.mic_stream.take() {
            s.stop();
        }
        if let Some(mut s) = self.loopback_stream.take() {
            s.stop();
        }
        if let Some(mut s) = self.vmic_stream.take() {
            s.stop();
        }
        if let Some(mut s) = self.monitor_stream.take() {
            s.stop();
        }
        self.mic_resampler_rate = 0;
        self.loopback_resampler_rate = 0;
        self.vmic_resampler_rate = 0;
        self.monitor_resampler_rate = 0;
    }

    /// Cleanly stops the RT worker thread and all active OS audio streams.
    pub fn shutdown(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.rt_thread.take() {
            let _ = handle.join();
        }
        self.stop_all_streams();
        self.reclaim_retired_io();
        self.ui_handles.mixer.reclaim_retired();
    }
}

impl Drop for AudioController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Resolves a stored device preference (which may be either an exact endpoint ID or a friendly
/// device name) against the current device inventory.
fn resolve_device_id(
    preferred: Option<&str>,
    devices: &[platform::AudioDeviceInfo],
) -> Option<String> {
    let pref = preferred?.trim();
    if pref.is_empty() {
        return None;
    }
    if let Some(exact) = devices.iter().find(|d| d.id == pref) {
        return Some(exact.id.clone());
    }
    if let Some(by_name) = devices.iter().find(|d| d.name.eq_ignore_ascii_case(pref)) {
        return Some(by_name.id.clone());
    }
    None
}

/// Resolves a physical audio endpoint (Physical Mic, Speaker Loopback Reference, or Local Monitor)
/// so that `"System Default"` (`preferred == None`) NEVER accidentally routes to a VB-Cable
/// virtual endpoint when Windows sets VB-Cable as the default device after installation.
///
/// Explicit user choices (`preferred == Some(...)`) are always respected via [`resolve_device_id`].
fn resolve_physical_device_id(
    preferred: Option<&str>,
    devices: &[platform::AudioDeviceInfo],
) -> Option<String> {
    if let Some(pref) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        return resolve_device_id(Some(pref), devices);
    }

    if let Some(def) = devices.iter().find(|d| d.is_default && !d.is_virtual_cable) {
        return Some(def.id.clone());
    }

    if let Some(first_physical) = devices.iter().find(|d| !d.is_virtual_cable) {
        return Some(first_physical.id.clone());
    }

    None
}

/// Dedicated real-time audio worker thread.
///
/// Constructs `DspEngine` on this thread (`!Send` AEC3 requirement) and runs a strictly
/// lock-free, zero-allocation, zero-panic 10 ms frame loop until `stop_flag` is signaled.
fn rt_audio_worker(mut args: RtWorkerArgs) {
    let mut engine = match DspEngine::from_endpoints(args.rt_endpoints) {
        Ok(e) => e,
        Err(err) => {
            tracing::error!("failed to initialize DspEngine on RT thread: {err}");
            args.init_failed.store(true, Ordering::Release);
            return;
        }
    };

    args.rt_running.store(true, Ordering::Release);

    // Pre-allocate all frame scratch buffers on the stack BEFORE entering the RT loop.
    let mut active_io = RtIoBundle::default();
    let mut ref_frame = [0.0_f32; FRAME_SAMPLES_10MS];
    let mut mic_frame = [0.0_f32; FRAME_SAMPLES_10MS];
    let mut vmic_out = [0.0_f32; FRAME_SAMPLES_10MS];
    let mut mon_out = [0.0_f32; FRAME_SAMPLES_10MS];
    let mut mon_gain_current = if args.monitor_enabled.load(Ordering::Relaxed) {
        f32::from_bits(args.monitor_volume_bits.load(Ordering::Relaxed)).clamp(0.0, 2.0)
    } else {
        0.0
    };

    let mut next_tick = Instant::now() + FRAME_PERIOD;

    // ===================== STRICT REAL-TIME AUDIO LOOP =====================
    // ZERO mutexes, ZERO heap allocations, ZERO panics/unwraps, ZERO Arc/Vec drops!
    while !args.stop_flag.load(Ordering::Acquire) {
        // 1. Check for lock-free I/O bundle swaps; retire the old bundle back to UI thread.
        while let Ok(new_io) = args.io_swap_rx.pop() {
            let old_io = core::mem::replace(&mut active_io, new_io);
            let _ = args.io_retire_tx.push(old_io);
        }

        // 2. Pull speaker loopback reference (or exact silence if inactive).
        if let Some(ref mut loopback) = active_io.loopback {
            let _ = loopback
                .resampler
                .pull_from_ring(&mut loopback.consumer, &mut ref_frame);
        } else {
            ref_frame.fill(0.0);
        }

        // 3. Pull physical microphone capture (or exact silence if inactive).
        if let Some(ref mut mic) = active_io.mic {
            let _ = mic
                .resampler
                .pull_from_ring(&mut mic.consumer, &mut mic_frame);
        } else {
            mic_frame.fill(0.0);
        }

        // 4. Execute full DSP pipeline (AEC3 -> RNNoise -> Gate -> Gain -> Replay/AB -> Post-AEC Mixer -> Limiters).
        engine.process_frame(&ref_frame, &mic_frame, &mut vmic_out, &mut mon_out);

        // 5. Push processed virtual mic audio to VB-Cable render stream (if connected).
        if let Some(ref mut vmic) = active_io.virtual_mic {
            let _ = vmic.resampler.push_to_ring(&vmic_out, &mut vmic.producer);
        }

        // 6. Apply click-free smoothed monitor volume and push to local monitor stream.
        if let Some(ref mut mon) = active_io.local_monitor {
            let mon_on = args.monitor_enabled.load(Ordering::Relaxed);
            let raw_vol = f32::from_bits(args.monitor_volume_bits.load(Ordering::Relaxed));
            let target_gain = if mon_on && raw_vol.is_finite() {
                raw_vol.clamp(0.0, 2.0)
            } else {
                0.0
            };
            for sample in &mut mon_out {
                mon_gain_current += 0.015 * (target_gain - mon_gain_current);
                let scaled = *sample * mon_gain_current;
                *sample = if scaled.is_finite() {
                    scaled.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
            }
            let _ = mon.resampler.push_to_ring(&mon_out, &mut mon.producer);
        }

        // 7. Pace loop cleanly at 10 ms cadence without spinning CPU or bursting after sleep.
        let now = Instant::now();
        if next_tick > now {
            let wait = next_tick.saturating_duration_since(now);
            thread::sleep(wait);
            next_tick += FRAME_PERIOD;
        } else if now.saturating_duration_since(next_tick) > Duration::from_millis(50) {
            next_tick = now + FRAME_PERIOD;
        } else {
            next_tick += FRAME_PERIOD;
        }
    }
    // =================== END STRICT REAL-TIME AUDIO LOOP ===================

    // Retire active I/O back to UI thread before exiting.
    let _ = args.io_retire_tx.push(active_io);
    args.rt_running.store(false, Ordering::Release);
}
