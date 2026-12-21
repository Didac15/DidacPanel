use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use rtrb::Consumer;

use crate::util::DB_FLOOR;
use crate::{FRAME_SAMPLES_10MS, INTERNAL_SAMPLE_RATE};

/// Duration of the A/B microphone calibration recording in seconds.
pub const AB_TEST_DURATION_SECS: usize = 5;

/// Number of 10 ms frames recorded during a 5-second A/B test (`500` frames).
pub const AB_TEST_FRAMES: usize = AB_TEST_DURATION_SECS * 100;

/// Total samples per track in a 5-second A/B test (`240_000` samples @ `48 kHz`).
pub const AB_TEST_CAPACITY_SAMPLES: usize = AB_TEST_DURATION_SECS * INTERNAL_SAMPLE_RATE as usize;

/// Peak and RMS loudness readings for a single audio channel in dBFS.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelMeter {
    /// Frame peak level in dBFS (`-120.0..=0.0+`).
    pub peak_dbfs: f32,
    /// Frame RMS level in dBFS (`-120.0..=0.0+`).
    pub rms_dbfs: f32,
}

impl Default for ChannelMeter {
    fn default() -> Self {
        Self {
            peak_dbfs: DB_FLOOR,
            rms_dbfs: DB_FLOOR,
        }
    }
}

/// Lock-free snapshot of all DSP telemetry and VU meters for UI rendering.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeterSnapshot {
    /// Raw physical microphone input (pre-DSP).
    pub raw_mic: ChannelMeter,
    /// Processed microphone signal (post-AEC3, RNNoise, Noise Gate, Output Gain).
    pub clean_mic: ChannelMeter,
    /// Speaker loopback reference signal fed into AEC3.
    pub reference: ChannelMeter,
    /// Final virtual microphone output (clean mic + post-AEC soundboard + limiter).
    pub virtual_mic_out: ChannelMeter,
    /// Local monitor speaker output (soundboard preview / monitor bus + limiter).
    pub local_monitor_out: ChannelMeter,
    /// RNNoise Voice Activity Detection probability (`0.0..=1.0`).
    pub rnnoise_vad: f32,
    /// Current noise gate linear gain (`0.0..=1.0`).
    pub gate_gain: f32,
    /// Peak gain reduction applied by the virtual mic limiter in dB (`<= 0.0`).
    pub limiter_gr_db: f32,
    /// Number of active soundboard voices.
    pub active_voices: u32,
    /// Total number of 10 ms frames processed by the engine.
    pub frames_processed: u64,
    /// Whether AEC3 is currently enabled.
    pub aec_active: bool,
}

impl Default for MeterSnapshot {
    fn default() -> Self {
        Self {
            raw_mic: ChannelMeter::default(),
            clean_mic: ChannelMeter::default(),
            reference: ChannelMeter::default(),
            virtual_mic_out: ChannelMeter::default(),
            local_monitor_out: ChannelMeter::default(),
            rnnoise_vad: 0.0,
            gate_gain: 1.0,
            limiter_gr_db: 0.0,
            active_voices: 0,
            frames_processed: 0,
            aec_active: false,
        }
    }
}

/// Lock-free, wait-free atomic meter storage shared between the RT audio thread and UI thread.
pub struct AtomicMeters {
    raw_mic_peak: AtomicU32,
    raw_mic_rms: AtomicU32,
    clean_mic_peak: AtomicU32,
    clean_mic_rms: AtomicU32,
    ref_peak: AtomicU32,
    ref_rms: AtomicU32,
    vmic_peak: AtomicU32,
    vmic_rms: AtomicU32,
    mon_peak: AtomicU32,
    mon_rms: AtomicU32,
    rnnoise_vad: AtomicU32,
    gate_gain: AtomicU32,
    limiter_gr_db: AtomicU32,
    active_voices: AtomicU32,
    frames_processed: AtomicU64,
    aec_active: AtomicBool,
}

impl Default for AtomicMeters {
    fn default() -> Self {
        Self::new()
    }
}

impl AtomicMeters {
    /// Creates a zeroed/floor-initialized atomic telemetry block.
    pub fn new() -> Self {
        let floor_bits = DB_FLOOR.to_bits();
        Self {
            raw_mic_peak: AtomicU32::new(floor_bits),
            raw_mic_rms: AtomicU32::new(floor_bits),
            clean_mic_peak: AtomicU32::new(floor_bits),
            clean_mic_rms: AtomicU32::new(floor_bits),
            ref_peak: AtomicU32::new(floor_bits),
            ref_rms: AtomicU32::new(floor_bits),
            vmic_peak: AtomicU32::new(floor_bits),
            vmic_rms: AtomicU32::new(floor_bits),
            mon_peak: AtomicU32::new(floor_bits),
            mon_rms: AtomicU32::new(floor_bits),
            rnnoise_vad: AtomicU32::new(0.0_f32.to_bits()),
            gate_gain: AtomicU32::new(1.0_f32.to_bits()),
            limiter_gr_db: AtomicU32::new(0.0_f32.to_bits()),
            active_voices: AtomicU32::new(0),
            frames_processed: AtomicU64::new(0),
            aec_active: AtomicBool::new(false),
        }
    }

    /// Wait-free publish from the RT audio thread.
    #[inline]
    pub fn publish(&self, snap: &MeterSnapshot) {
        self.raw_mic_peak
            .store(snap.raw_mic.peak_dbfs.to_bits(), Ordering::Relaxed);
        self.raw_mic_rms
            .store(snap.raw_mic.rms_dbfs.to_bits(), Ordering::Relaxed);
        self.clean_mic_peak
            .store(snap.clean_mic.peak_dbfs.to_bits(), Ordering::Relaxed);
        self.clean_mic_rms
            .store(snap.clean_mic.rms_dbfs.to_bits(), Ordering::Relaxed);
        self.ref_peak
            .store(snap.reference.peak_dbfs.to_bits(), Ordering::Relaxed);
        self.ref_rms
            .store(snap.reference.rms_dbfs.to_bits(), Ordering::Relaxed);
        self.vmic_peak
            .store(snap.virtual_mic_out.peak_dbfs.to_bits(), Ordering::Relaxed);
        self.vmic_rms
            .store(snap.virtual_mic_out.rms_dbfs.to_bits(), Ordering::Relaxed);
        self.mon_peak.store(
            snap.local_monitor_out.peak_dbfs.to_bits(),
            Ordering::Relaxed,
        );
        self.mon_rms
            .store(snap.local_monitor_out.rms_dbfs.to_bits(), Ordering::Relaxed);
        self.rnnoise_vad
            .store(snap.rnnoise_vad.to_bits(), Ordering::Relaxed);
        self.gate_gain
            .store(snap.gate_gain.to_bits(), Ordering::Relaxed);
        self.limiter_gr_db
            .store(snap.limiter_gr_db.to_bits(), Ordering::Relaxed);
        self.active_voices
            .store(snap.active_voices, Ordering::Relaxed);
        self.frames_processed
            .store(snap.frames_processed, Ordering::Relaxed);
        self.aec_active.store(snap.aec_active, Ordering::Relaxed);
    }

    /// Lock-free read of the latest meter snapshot from the UI thread.
    #[inline]
    pub fn snapshot(&self) -> MeterSnapshot {
        MeterSnapshot {
            raw_mic: ChannelMeter {
                peak_dbfs: f32::from_bits(self.raw_mic_peak.load(Ordering::Relaxed)),
                rms_dbfs: f32::from_bits(self.raw_mic_rms.load(Ordering::Relaxed)),
            },
            clean_mic: ChannelMeter {
                peak_dbfs: f32::from_bits(self.clean_mic_peak.load(Ordering::Relaxed)),
                rms_dbfs: f32::from_bits(self.clean_mic_rms.load(Ordering::Relaxed)),
            },
            reference: ChannelMeter {
                peak_dbfs: f32::from_bits(self.ref_peak.load(Ordering::Relaxed)),
                rms_dbfs: f32::from_bits(self.ref_rms.load(Ordering::Relaxed)),
            },
            virtual_mic_out: ChannelMeter {
                peak_dbfs: f32::from_bits(self.vmic_peak.load(Ordering::Relaxed)),
                rms_dbfs: f32::from_bits(self.vmic_rms.load(Ordering::Relaxed)),
            },
            local_monitor_out: ChannelMeter {
                peak_dbfs: f32::from_bits(self.mon_peak.load(Ordering::Relaxed)),
                rms_dbfs: f32::from_bits(self.mon_rms.load(Ordering::Relaxed)),
            },
            rnnoise_vad: f32::from_bits(self.rnnoise_vad.load(Ordering::Relaxed)),
            gate_gain: f32::from_bits(self.gate_gain.load(Ordering::Relaxed)),
            limiter_gr_db: f32::from_bits(self.limiter_gr_db.load(Ordering::Relaxed)),
            active_voices: self.active_voices.load(Ordering::Relaxed),
            frames_processed: self.frames_processed.load(Ordering::Relaxed),
            aec_active: self.aec_active.load(Ordering::Relaxed),
        }
    }
}

/// Fixed-size 10 ms raw/clean microphone frame pair sent lock-free for 5-second A/B calibration.
#[derive(Debug, Clone, Copy)]
pub struct AbTestFrame {
    /// Raw physical microphone audio (pre-DSP).
    pub raw_mic: [f32; FRAME_SAMPLES_10MS],
    /// Clean processed microphone audio (post-AEC3, RNNoise, Noise Gate, Output Gain).
    pub clean_mic: [f32; FRAME_SAMPLES_10MS],
}

/// Non-RT consumer that accumulates the 5-second A/B calibration recording for local UI playback.
pub struct AbTestRecorder {
    consumer: Consumer<AbTestFrame>,
    raw_samples: Vec<f32>,
    clean_samples: Vec<f32>,
}

impl AbTestRecorder {
    /// Creates a new A/B test recorder with pre-allocated 5-second buffers (`240_000` samples each).
    pub fn new(consumer: Consumer<AbTestFrame>) -> Self {
        Self {
            consumer,
            raw_samples: Vec::with_capacity(AB_TEST_CAPACITY_SAMPLES),
            clean_samples: Vec::with_capacity(AB_TEST_CAPACITY_SAMPLES),
        }
    }

    /// Drains newly recorded frames from the lock-free queue (clamped to 5 seconds max).
    ///
    /// Returns the number of 10 ms frames drained.
    pub fn drain(&mut self) -> usize {
        let mut drained = 0usize;
        while let Ok(frame) = self.consumer.pop() {
            if self.raw_samples.len() + FRAME_SAMPLES_10MS <= AB_TEST_CAPACITY_SAMPLES {
                self.raw_samples.extend_from_slice(&frame.raw_mic);
                self.clean_samples.extend_from_slice(&frame.clean_mic);
            }
            drained += 1;
        }
        drained
    }

    /// Clears stored samples and discards any queued stale frames before starting a new 5 s take.
    pub fn reset(&mut self) {
        while self.consumer.pop().is_ok() {}
        self.raw_samples.clear();
        self.clean_samples.clear();
    }

    /// Returns the recorded raw (pre-DSP) microphone samples at `48 kHz`.
    pub fn raw_samples(&self) -> &[f32] {
        &self.raw_samples
    }

    /// Returns the recorded clean (post-DSP) microphone samples at `48 kHz`.
    pub fn clean_samples(&self) -> &[f32] {
        &self.clean_samples
    }

    /// Returns how many seconds have been captured so far (`0.0..=5.0`).
    pub fn recorded_secs(&self) -> f32 {
        self.raw_samples.len() as f32 / INTERNAL_SAMPLE_RATE as f32
    }

    /// Returns true once the full 5-second capture (`240_000` samples) is complete.
    pub fn is_complete(&self) -> bool {
        self.raw_samples.len() >= AB_TEST_CAPACITY_SAMPLES
    }
}
