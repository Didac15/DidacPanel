use nnnoiseless::DenoiseState;

use crate::FRAME_SAMPLES_10MS;
use crate::util::sanitize_sample;

const I16_SCALE: f32 = 32_768.0;
const INV_I16_SCALE: f32 = 1.0 / 32_768.0;

/// Real-time RNNoise neural noise suppressor wrapping `nnnoiseless::DenoiseState`.
///
/// Handles the required `[-1.0, 1.0] <-> [-32768.0, 32767.0]` sample scaling, first-frame
/// fade-in suppression, and zero-allocation processing on 480-sample (10 ms @ 48 kHz) frames.
pub struct RnnoiseProcessor {
    state: Box<DenoiseState<'static>>,
    in_scaled: [f32; FRAME_SAMPLES_10MS],
    out_scaled: [f32; FRAME_SAMPLES_10MS],
    enabled: bool,
    discard_next_frame: bool,
    last_vad: f32,
}

impl RnnoiseProcessor {
    /// Creates a new RNNoise processor. Heap allocation occurs only here.
    pub fn new(enabled: bool) -> Self {
        debug_assert_eq!(DenoiseState::FRAME_SIZE, FRAME_SAMPLES_10MS);
        Self {
            state: DenoiseState::new(),
            in_scaled: [0.0; FRAME_SAMPLES_10MS],
            out_scaled: [0.0; FRAME_SAMPLES_10MS],
            enabled,
            discard_next_frame: true,
            last_vad: 0.0,
        }
    }

    /// Returns whether RNNoise is currently enabled.
    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Returns the Voice Activity Detection probability (`0.0..=1.0`) from the latest frame.
    #[inline]
    pub fn last_vad(&self) -> f32 {
        self.last_vad
    }

    /// Toggles RNNoise on or off at runtime without allocations.
    pub fn set_enabled(&mut self, enabled: bool) {
        if enabled && !self.enabled {
            self.reset();
        } else if !enabled {
            self.last_vad = 0.0;
        }
        self.enabled = enabled;
    }

    /// Zero-allocation reset: flushes overlap-add buffers with silent frames and marks the next
    /// frame for fade-in artifact suppression.
    pub fn reset(&mut self) {
        self.in_scaled.fill(0.0);
        for _ in 0..2 {
            let _ = self
                .state
                .process_frame(&mut self.out_scaled[..], &self.in_scaled[..]);
        }
        self.discard_next_frame = true;
        self.last_vad = 0.0;
    }

    /// Processes a 480-sample normalized `[-1.0, 1.0]` frame in place.
    ///
    /// Returns the RNNoise VAD probability (`0.0..=1.0`, or `0.0` when bypassed).
    pub fn process_in_place(&mut self, frame: &mut [f32; FRAME_SAMPLES_10MS]) -> f32 {
        if !self.enabled {
            self.last_vad = 0.0;
            return 0.0;
        }

        // Scale normalized [-1.0, 1.0] into nnnoiseless's required [-32768.0, 32767.0] domain.
        for i in 0..FRAME_SAMPLES_10MS {
            let s = sanitize_sample(frame[i]).clamp(-1.0, 1.0);
            self.in_scaled[i] = (s * I16_SCALE).clamp(-32_768.0, 32_767.0);
        }

        let vad = self
            .state
            .process_frame(&mut self.out_scaled[..], &self.in_scaled[..]);
        self.last_vad = if vad.is_finite() {
            vad.clamp(0.0, 1.0)
        } else {
            0.0
        };

        // First frame after initialization or reset contains overlap-add fade-in artifacts;
        // output silence for that single 10 ms priming frame to prevent clicks/artifacts.
        if self.discard_next_frame {
            self.discard_next_frame = false;
            frame.fill(0.0);
            return self.last_vad;
        }

        for i in 0..FRAME_SAMPLES_10MS {
            frame[i] = sanitize_sample(self.out_scaled[i] * INV_I16_SCALE);
        }

        self.last_vad
    }
}
