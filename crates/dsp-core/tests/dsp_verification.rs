use std::f32::consts::PI;
use std::sync::Arc;
use std::time::Instant;

use dsp_core::{
    AB_TEST_CAPACITY_SAMPLES, AB_TEST_FRAMES, AdaptiveResampler, AecConfig, AecIntensity,
    AecProcessor, ClipSamples, DriftControlConfig, DspEngine, DspParams, FRAME_SAMPLES_10MS,
    INTERNAL_SAMPLE_RATE, NoiseGate, ReplayTrackMode, ReplayWavFormat, RnnoiseProcessor,
    create_dsp_channels,
};
use rtrb::RingBuffer;

/// Deterministic xorshift64* PRNG for repeatable synthetic acoustic tests.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in `[-1.0, 1.0]`.
    fn next_f32(&mut self) -> f32 {
        let bits = (self.next_u64() >> 40) as u32;
        let unit = bits as f32 / ((1u32 << 24) as f32);
        unit * 2.0 - 1.0
    }
}

/// Generates speech-like broadband modulated noise (rich spectrum across 200 Hz..6 kHz)
/// ideal for driving WebRTC AEC3 adaptive filter convergence.
fn generate_speech_like_far_end(num_samples: usize, seed: u64) -> Vec<f32> {
    let mut rng = Rng::new(seed);
    let mut out = vec![0.0_f32; num_samples];
    // Simple 1-pole lowpass + highpass bandpass around speech frequencies + syllabic envelope.
    let mut lp = 0.0_f32;
    let mut hp_prev_x = 0.0_f32;
    let mut hp_prev_y = 0.0_f32;

    for (i, sample) in out.iter_mut().enumerate() {
        let t = i as f32 / INTERNAL_SAMPLE_RATE as f32;
        let raw = rng.next_f32();
        // Low-pass ~4.5 kHz
        lp += 0.42 * (raw - lp);
        // High-pass ~150 Hz
        let hp = 0.98 * (hp_prev_y + lp - hp_prev_x);
        hp_prev_x = lp;
        hp_prev_y = hp;

        // Syllabic modulation (never fully zero so AEC3 stays actively excited)
        let env = 0.45 + 0.35 * (2.0 * PI * 3.2 * t).sin().abs();
        *sample = (hp * env * 0.45).clamp(-0.5, 0.5);
    }
    out
}

/// Generates harmonic voiced speech-like signal (fundamental + vocal formants above HPF cutoff)
/// using properly integrated instantaneous phase (no FM phase runaway at large `t`).
fn generate_near_end_voice(num_samples: usize) -> Vec<f32> {
    let mut out = vec![0.0_f32; num_samples];
    let mut phase = 0.0_f32;
    let dt = 1.0 / INTERNAL_SAMPLE_RATE as f32;
    for (i, sample) in out.iter_mut().enumerate() {
        let t = i as f32 * dt;
        let f0 = 220.0 + 20.0 * (2.0 * PI * 2.1 * t).sin();
        phase = (phase + 2.0 * PI * f0 * dt) % (2.0 * PI);
        let voice = 0.45 * phase.sin()
            + 0.35 * (2.0 * phase).sin()
            + 0.25 * (3.0 * phase).sin()
            + 0.18 * (5.0 * phase).sin()
            + 0.12 * (7.0 * phase).sin();
        let env = 0.55 + 0.45 * (2.0 * PI * 3.5 * t).sin().max(0.0);
        *sample = voice * env * 0.28;
    }
    out
}

fn signal_energy(samples: &[f32]) -> f64 {
    samples.iter().map(|&s| (s as f64) * (s as f64)).sum()
}

#[test]
fn test_synthetic_aec3_erle_and_nearend_preservation() {
    let total_secs = 8;
    let total_frames = total_secs * 100;
    let total_samples = total_frames * FRAME_SAMPLES_10MS;

    let far_end = generate_speech_like_far_end(total_samples, 0xA3C3_1234);
    let near_end = generate_near_end_voice(total_samples);

    // Acoustic room echo path: 30 ms delay (1440 samples) + 2-tap room reflection.
    let delay_samples = 1_440usize; // 30 ms
    let mut echo = vec![0.0_f32; total_samples];
    for i in delay_samples..total_samples {
        echo[i] = 0.55 * far_end[i - delay_samples]
            + 0.15 * far_end[i.saturating_sub(delay_samples + 48)];
    }

    let aec_cfg = AecConfig {
        enabled: true,
        intensity: AecIntensity::Medium,
        enable_high_pass_filter: true,
        enable_post_filter: true,
        enable_internal_noise_suppression: false,
        enable_internal_agc2: false,
        initial_delay_ms: 30,
    };
    let mut aec = AecProcessor::new(&aec_cfg).expect("AEC3 init must succeed");

    // Frames 0..300 (0..3s): echo-only convergence.
    // Frames 300..500 (3..5s): echo-only ERLE measurement window.
    // Frames 500..800 (5..8s): double-talk (echo + near-end voice) preservation check.
    let mut echo_in_energy = 0.0_f64;
    let mut echo_out_energy = 0.0_f64;
    let mut nearend_ref_energy = 0.0_f64;
    let mut doubletalk_out_energy = 0.0_f64;

    let mut out_frame = [0.0_f32; FRAME_SAMPLES_10MS];
    for f in 0..total_frames {
        let start = f * FRAME_SAMPLES_10MS;
        let end = start + FRAME_SAMPLES_10MS;

        let mut render = [0.0_f32; FRAME_SAMPLES_10MS];
        render.copy_from_slice(&far_end[start..end]);

        let mut capture = [0.0_f32; FRAME_SAMPLES_10MS];
        if f < 500 {
            capture.copy_from_slice(&echo[start..end]);
        } else {
            for i in 0..FRAME_SAMPLES_10MS {
                capture[i] = (echo[start + i] + near_end[start + i]).clamp(-1.0, 1.0);
            }
        }

        aec.process_frame(&render, &capture, &mut out_frame);

        // Verify finiteness on every frame.
        assert!(out_frame.iter().all(|s| s.is_finite()));

        if (300..500).contains(&f) {
            echo_in_energy += signal_energy(&capture);
            echo_out_energy += signal_energy(&out_frame);
        } else if (550..800).contains(&f) {
            nearend_ref_energy += signal_energy(&near_end[start..end]);
            doubletalk_out_energy += signal_energy(&out_frame);
        }
    }

    let erle_db = 10.0 * (echo_in_energy / echo_out_energy.max(1.0e-12)).log10();
    let nearend_ratio = (doubletalk_out_energy / nearend_ref_energy.max(1.0e-12)).sqrt();
    println!(
        "[AEC3] Measured ERLE = {:.2} dB (target >= 15.0 dB), double-talk near-end RMS ratio = {:.2}",
        erle_db, nearend_ratio
    );

    assert!(
        erle_db >= 15.0,
        "Expected AEC3 ERLE >= 15.0 dB after convergence, got {:.2} dB",
        erle_db
    );
    assert!(
        nearend_ratio > 0.35,
        "Expected near-end speech energy to be preserved during double-talk, got RMS ratio {:.3}",
        nearend_ratio
    );
}

#[test]
fn test_synthetic_rnnoise_noise_reduction() {
    let mut rnnoise = RnnoiseProcessor::new(true);
    let mut rng = Rng::new(0xBEEF_CAFE);

    // Feed 3 seconds (300 frames) of stationary broadband noise (pink-weighted fan/room hiss,
    // ~-30 dBFS RMS) followed by 2 seconds of speech-like harmonic voice + noise.
    let mut lp1 = 0.0_f32;
    let mut lp2 = 0.0_f32;
    let mut raw_noise_energy = 0.0_f64;
    let mut clean_noise_energy = 0.0_f64;
    let mut speech_in_energy = 0.0_f64;
    let mut speech_out_energy = 0.0_f64;

    let voice = generate_near_end_voice(200 * FRAME_SAMPLES_10MS);

    for f in 0..500 {
        let mut frame = [0.0_f32; FRAME_SAMPLES_10MS];
        for (i, s) in frame.iter_mut().enumerate() {
            let white = rng.next_f32();
            // Realistic stationary broadband ambient/fan noise spectrum (weighted toward speech band)
            lp1 += 0.22 * (white - lp1);
            lp2 += 0.08 * (lp1 - lp2);
            let noise = (0.65 * lp1 + 0.35 * lp2 + 0.15 * white) * 0.12;
            if f < 300 {
                *s = noise;
            } else {
                let v_idx = (f - 300) * FRAME_SAMPLES_10MS + i;
                *s = (voice[v_idx] + noise).clamp(-1.0, 1.0);
            }
        }

        let in_e = signal_energy(&frame);
        let vad = rnnoise.process_in_place(&mut frame);

        assert!(vad.is_finite() && (0.0..=1.0).contains(&vad));
        assert!(frame.iter().all(|s| s.is_finite()));

        if f == 0 {
            // First frame must be suppressed to avoid overlap-add fade-in artifact.
            assert!(
                frame.iter().all(|&s| s == 0.0),
                "first RNNoise output frame must be muted for fade-in suppression"
            );
        } else if (50..300).contains(&f) {
            raw_noise_energy += in_e;
            clean_noise_energy += signal_energy(&frame);
        } else if f >= 320 {
            speech_in_energy += in_e;
            speech_out_energy += signal_energy(&frame);
        }
    }

    let noise_reduction_db = 10.0 * (raw_noise_energy / clean_noise_energy.max(1.0e-12)).log10();
    let speech_ratio = (speech_out_energy / speech_in_energy.max(1.0e-12)).sqrt();
    println!(
        "[RNNoise] Stationary broadband noise reduction = {:.2} dB, speech+noise preservation RMS ratio = {:.2}",
        noise_reduction_db, speech_ratio
    );
    assert!(
        noise_reduction_db >= 10.0,
        "Expected measurable RNNoise noise reduction >= 10.0 dB, got {:.2} dB",
        noise_reduction_db
    );
    assert!(
        speech_ratio > 0.4,
        "Expected RNNoise to preserve speech signal, got RMS ratio {:.3}",
        speech_ratio
    );

    // Verify runtime bypass passes samples unchanged.
    rnnoise.set_enabled(false);
    let mut bypass_frame = [0.25_f32; FRAME_SAMPLES_10MS];
    let vad = rnnoise.process_in_place(&mut bypass_frame);
    assert_eq!(vad, 0.0);
    assert!(bypass_frame.iter().all(|&s| (s - 0.25).abs() < 1e-6));
}

#[test]
fn test_instant_replay_30s_wraparound_trim_and_wav_export() {
    // Disable AEC & RNNoise so Track B clean_mic carries our exact deterministic test waveform.
    let params = DspParams {
        aec_enabled: false,
        rnnoise_enabled: false,
        noise_gate_enabled: false,
        limiter_enabled: false,
        ..DspParams::default()
    };
    let (mut ui, rt) = create_dsp_channels(params);
    let mut engine = DspEngine::from_endpoints(rt).expect("engine init");

    // Feed 36 seconds (3,600 frames) -> wraps around the 30s (1,440,000 samples) ring by 6 seconds!
    let total_frames = 3_600usize;
    let mut vmic_out = [0.0_f32; FRAME_SAMPLES_10MS];
    let mut mon_out = [0.0_f32; FRAME_SAMPLES_10MS];

    // Encode each frame index into a unique constant amplitude in [-0.8, 0.8] per frame so we
    // can verify exact chronological wrap-around alignment sample-for-sample.
    let frame_ref_val =
        |frame_idx: usize| -> f32 { -0.75 + 1.5 * (frame_idx as f32 / total_frames as f32) };
    let frame_mic_val = |frame_idx: usize| -> f32 { 0.5 * ((frame_idx as f32) * 0.03).sin() };

    for f in 0..total_frames {
        let ref_frame = [frame_ref_val(f); FRAME_SAMPLES_10MS];
        let mic_frame = [frame_mic_val(f); FRAME_SAMPLES_10MS];
        engine.process_frame(&ref_frame, &mic_frame, &mut vmic_out, &mut mon_out);

        // Drain periodically as the UI loop would (every 50 frames = 0.5 s).
        if f % 50 == 49 {
            ui.replay.drain();
        }
    }
    ui.replay.drain();

    assert_eq!(
        ui.replay.available_samples(),
        30 * INTERNAL_SAMPLE_RATE as usize
    );
    assert!((ui.replay.available_secs() - 30.0).abs() < 1e-4);

    // Freeze snapshots for all 3 modes.
    let snap_ref = ui.replay.freeze_snapshot(ReplayTrackMode::SpeakerReference);
    let snap_mic = ui.replay.freeze_snapshot(ReplayTrackMode::CleanMic);
    let snap_mix = ui.replay.freeze_snapshot(ReplayTrackMode::Mix);

    assert_eq!(snap_ref.samples().len(), 1_440_000);
    assert_eq!(snap_mic.samples().len(), 1_440_000);
    assert_eq!(snap_mix.samples().len(), 1_440_000);

    // The rolling 30s window must hold frames 600..3600 (t = 6.0s..36.0s)!
    let expected_first_ref = frame_ref_val(600);
    let expected_last_ref = frame_ref_val(3_599);
    assert!(
        (snap_ref.samples()[0] - expected_first_ref).abs() < 1e-5,
        "wraparound start mismatch: got {}, expected {}",
        snap_ref.samples()[0],
        expected_first_ref
    );
    assert!(
        (snap_ref.samples()[1_439_999] - expected_last_ref).abs() < 1e-5,
        "wraparound end mismatch: got {}, expected {}",
        snap_ref.samples()[1_439_999],
        expected_last_ref
    );

    // Verify freezing does not interrupt live capture: push 10 more frames with value 0.9.
    let live_ref = [0.9_f32; FRAME_SAMPLES_10MS];
    let live_mic = [-0.4_f32; FRAME_SAMPLES_10MS];
    for _ in 0..10 {
        engine.process_frame(&live_ref, &live_mic, &mut vmic_out, &mut mon_out);
    }
    let snap_after = ui.replay.freeze_snapshot(ReplayTrackMode::SpeakerReference);
    assert!((snap_after.samples()[1_439_999] - 0.9).abs() < 1e-5);
    // Original frozen snapshot must remain unchanged!
    assert!((snap_ref.samples()[1_439_999] - expected_last_ref).abs() < 1e-5);

    // Trim subrange [10.0s, 15.5s] of snap_ref -> corresponds to original frames 1600..2150.
    let trimmed = snap_ref
        .trim(10.0, 15.5)
        .expect("trim valid subrange must succeed");
    assert_eq!(
        trimmed.samples().len(),
        (5.5 * INTERNAL_SAMPLE_RATE as f32) as usize
    );
    assert!((trimmed.samples()[0] - frame_ref_val(1_600)).abs() < 1e-5);

    // Waveform peak summary.
    let peaks = trimmed.waveform_peaks(100);
    assert_eq!(peaks.len(), 100);
    assert!(
        peaks
            .iter()
            .all(|&p| p.is_finite() && (0.0..=1.0).contains(&p))
    );

    // Export both Float32 and Pcm16 WAV files and verify via `hound`.
    let temp_dir = std::env::temp_dir();
    let wav_f32_path = temp_dir.join("dsp_core_test_replay_f32.wav");
    let wav_i16_path = temp_dir.join("dsp_core_test_replay_i16.wav");

    snap_ref
        .export_wav(&wav_f32_path, 10.0, 12.0, ReplayWavFormat::Float32)
        .expect("export float32 WAV");
    snap_mic
        .export_wav(&wav_i16_path, 5.0, 7.0, ReplayWavFormat::Pcm16)
        .expect("export pcm16 WAV");

    // Read back Float32 WAV.
    {
        let mut reader = hound::WavReader::open(&wav_f32_path).expect("open float32 WAV");
        let spec = reader.spec();
        assert_eq!(spec.channels, 1);
        assert_eq!(spec.sample_rate, INTERNAL_SAMPLE_RATE);
        assert_eq!(spec.bits_per_sample, 32);
        assert_eq!(spec.sample_format, hound::SampleFormat::Float);
        let samples: Vec<f32> = reader.samples::<f32>().map(|r| r.unwrap()).collect();
        assert_eq!(samples.len(), 2 * INTERNAL_SAMPLE_RATE as usize);
        assert!((samples[0] - frame_ref_val(1_600)).abs() < 1e-6);
        assert!((samples[samples.len() - 1] - frame_ref_val(1_799)).abs() < 1e-6);
    }

    // Read back Pcm16 WAV.
    {
        let mut reader = hound::WavReader::open(&wav_i16_path).expect("open pcm16 WAV");
        let spec = reader.spec();
        assert_eq!(spec.channels, 1);
        assert_eq!(spec.sample_rate, INTERNAL_SAMPLE_RATE);
        assert_eq!(spec.bits_per_sample, 16);
        assert_eq!(spec.sample_format, hound::SampleFormat::Int);
        let samples: Vec<i16> = reader.samples::<i16>().map(|r| r.unwrap()).collect();
        assert_eq!(samples.len(), 2 * INTERNAL_SAMPLE_RATE as usize);
        let expected_first_i16 = (frame_mic_val(1_100) * 32_767.0).round() as i16;
        assert!(
            (samples[0] as i32 - expected_first_i16 as i32).abs() <= 1,
            "PCM16 sample mismatch: got {}, expected {}",
            samples[0],
            expected_first_i16
        );
    }

    let _ = std::fs::remove_file(&wav_f32_path);
    let _ = std::fs::remove_file(&wav_i16_path);
}

#[test]
fn test_post_aec_mixer_normalization_mute_retirement_and_anti_clipping() {
    // Enable AEC3 at HIGH intensity to prove soundboard clips are mixed POST-AEC and NOT cancelled!
    let params = DspParams {
        aec_enabled: true,
        aec_intensity: AecIntensity::High,
        rnnoise_enabled: false,
        noise_gate_enabled: false,
        limiter_enabled: true,
        limiter_ceiling_db: -0.5,
        ..DspParams::default()
    };
    let (mut ui, rt) = create_dsp_channels(params);
    let mut engine = DspEngine::from_endpoints(rt).expect("engine init");

    // Build a quiet 200 ms clip (0.05 amplitude) and auto-normalize to -14 dBFS (~0.20 RMS).
    let clip_len = 20 * FRAME_SAMPLES_10MS; // 200 ms
    let raw_clip: Vec<f32> = (0..clip_len)
        .map(|i| 0.05 * (2.0 * PI * 440.0 * i as f32 / INTERNAL_SAMPLE_RATE as f32).sin())
        .collect();
    let clip = Arc::new(ClipSamples::from_samples_auto_normalize(raw_clip, -14.0));
    assert!(
        clip.norm_gain > 3.0,
        "quiet clip should be boosted by auto-normalization, got norm_gain={}",
        clip.norm_gain
    );

    // Trigger clip on both virtual mic and local monitor with volume 0.8.
    ui.mixer
        .play(1, Arc::clone(&clip), 0.8, true, true)
        .expect("play clip");
    assert_eq!(Arc::strong_count(&clip), 2);

    let silence = [0.0_f32; FRAME_SAMPLES_10MS];
    let mut vmic_out = [0.0_f32; FRAME_SAMPLES_10MS];
    let mut mon_out = [0.0_f32; FRAME_SAMPLES_10MS];

    let mut total_vmic_energy = 0.0_f64;
    let mut total_mon_energy = 0.0_f64;
    let mut expected_clip_energy = 0.0_f64;

    // Feed the EXACT clip waveform as the speaker reference into AEC3 while mic is silent.
    // Because the mixer runs POST-AEC, AEC3 must NEVER cancel the soundboard clip!
    for f in 0..25 {
        let mut ref_frame = [0.0_f32; FRAME_SAMPLES_10MS];
        if f < 20 {
            let s = f * FRAME_SAMPLES_10MS;
            ref_frame.copy_from_slice(&clip.samples[s..s + FRAME_SAMPLES_10MS]);
            for &x in &ref_frame {
                let scaled = (x * clip.norm_gain * 0.8) as f64;
                expected_clip_energy += scaled * scaled;
            }
        }
        engine.process_frame(&ref_frame, &silence, &mut vmic_out, &mut mon_out);
        total_vmic_energy += signal_energy(&vmic_out);
        total_mon_energy += signal_energy(&mon_out);
        assert!(vmic_out.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        assert!(mon_out.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    let vmic_ratio = (total_vmic_energy / expected_clip_energy).sqrt();
    let mon_ratio = (total_mon_energy / expected_clip_energy).sqrt();
    println!(
        "[Post-AEC Mixer] vmic energy ratio = {:.3}, monitor energy ratio = {:.3}",
        vmic_ratio, mon_ratio
    );
    assert!(
        (vmic_ratio - 1.0).abs() < 0.05,
        "Clip was unexpectedly altered/cancelled on virtual mic bus: ratio={vmic_ratio}"
    );
    assert!(
        (mon_ratio - 1.0).abs() < 0.05,
        "Clip was unexpectedly altered on local monitor bus: ratio={mon_ratio}"
    );

    // Clip has finished playing; its Arc MUST be sitting in the lock-free retired queue
    // (NOT dropped on the RT thread!), so strong_count is still 2 until UI calls reclaim_retired().
    assert_eq!(Arc::strong_count(&clip), 2);
    let reclaimed = ui.mixer.reclaim_retired();
    assert_eq!(reclaimed, 1);
    assert_eq!(Arc::strong_count(&clip), 1);

    // Verify Quick Mute mutes mic while soundboard still plays when mute_soundboard_with_mic=false.
    ui.control.set_mic_muted(true).expect("mute mic");
    let loud_clip = Arc::new(ClipSamples::new(vec![0.4; 5 * FRAME_SAMPLES_10MS], 1.0));
    ui.mixer
        .play(2, Arc::clone(&loud_clip), 1.0, true, false)
        .expect("play during mute");
    let loud_mic = [0.5_f32; FRAME_SAMPLES_10MS];
    // Run 4 frames so mute ramp settles.
    for _ in 0..4 {
        engine.process_frame(&silence, &loud_mic, &mut vmic_out, &mut mon_out);
    }
    let rms_vmic = (signal_energy(&vmic_out) / FRAME_SAMPLES_10MS as f64).sqrt();
    assert!(
        (rms_vmic - 0.4).abs() < 0.08,
        "Expected soundboard clip (~0.4) to pass while mic is muted, got RMS={rms_vmic}"
    );

    // Extreme overdrive + NaN/Inf sanitization stress test: stack 16 loud voices + NaN mic samples.
    ui.control.set_mic_muted(false).expect("unmute");
    ui.control
        .send(dsp_core::DspCommand::SetInputGainDb(24.0))
        .expect("gain");
    let hot_clip = Arc::new(ClipSamples::new(vec![0.95; 4 * FRAME_SAMPLES_10MS], 4.0));
    for id in 10..26 {
        ui.mixer
            .play(id, Arc::clone(&hot_clip), 2.0, true, true)
            .expect("stack voice");
    }
    let mut dirty_mic = [0.9_f32; FRAME_SAMPLES_10MS];
    dirty_mic[0] = f32::NAN;
    dirty_mic[1] = f32::INFINITY;
    dirty_mic[2] = f32::NEG_INFINITY;

    for _ in 0..4 {
        engine.process_frame(&dirty_mic, &dirty_mic, &mut vmic_out, &mut mon_out);
        for &s in vmic_out.iter().chain(mon_out.iter()) {
            assert!(s.is_finite(), "output contained non-finite sample: {s}");
            assert!(
                s.abs() <= 1.0,
                "anti-clipping limiter violated [-1.0, 1.0] bound: {s}"
            );
        }
    }
    let snap = ui.meters.snapshot();
    assert!(
        snap.limiter_gr_db < -1.0,
        "expected measurable limiter gain reduction under overdrive, got {} dB",
        snap.limiter_gr_db
    );
}

#[test]
fn test_adaptive_resampling_and_sustained_clock_drift() {
    // Test both +500 ppm (fast source clock) and -500 ppm (slow source clock) at 44.1 kHz -> 48 kHz.
    for &ppm in &[500.0_f64, -500.0_f64] {
        let in_rate = 44_100u32;
        let out_rate = INTERNAL_SAMPLE_RATE;
        let drift_cfg = DriftControlConfig::for_sample_rate(in_rate);
        let target_fill = drift_cfg.target_fill_samples;
        let ring_cap = target_fill * 6; // ~180 ms buffer

        let (mut prod, mut cons) = RingBuffer::<f32>::new(ring_cap);
        let mut resampler =
            AdaptiveResampler::new_input(in_rate, out_rate, FRAME_SAMPLES_10MS, drift_cfg)
                .expect("resampler init");

        // Pre-fill ring buffer to target latency with a clean 1 kHz sine wave.
        let mut src_sample_idx: u64 = 0;
        let freq = 1_000.0_f64;
        for _ in 0..target_fill {
            let s = (2.0 * std::f64::consts::PI * freq * src_sample_idx as f64 / in_rate as f64)
                .sin() as f32
                * 0.5;
            prod.push(s).expect("prefill");
            src_sample_idx += 1;
        }

        // Simulate 20 seconds (2,000 frames @ 10 ms) of sustained clock drift!
        let actual_in_rate = (in_rate as f64) * (1.0 + ppm * 1.0e-6);
        let samples_per_10ms = actual_in_rate * 0.010;
        let mut frac_accum = 0.0_f64;

        let mut out_frame = [0.0_f32; FRAME_SAMPLES_10MS];
        let mut min_fill_steady = usize::MAX;
        let mut max_fill_steady = 0usize;
        let mut prev_sample = 0.0_f32;
        let mut max_step_steady = 0.0_f32;

        for f in 0..2_000usize {
            // Producer pushes drifted 10 ms batch.
            frac_accum += samples_per_10ms;
            let to_push = frac_accum.floor() as usize;
            frac_accum -= to_push as f64;
            for _ in 0..to_push {
                let s = (2.0 * std::f64::consts::PI * freq * src_sample_idx as f64 / in_rate as f64)
                    .sin() as f32
                    * 0.5;
                let _ = prod.push(s);
                src_sample_idx += 1;
            }

            let info = resampler.pull_from_ring(&mut cons, &mut out_frame);
            assert_eq!(info.output_produced, FRAME_SAMPLES_10MS);
            assert!(out_frame.iter().all(|s| s.is_finite()));

            if f >= 400 {
                // After PI lock-in (4 s), buffer fill must remain tightly bounded with 0 underruns/overruns.
                let fill = cons.slots();
                min_fill_steady = min_fill_steady.min(fill);
                max_fill_steady = max_fill_steady.max(fill);
                assert!(
                    !info.underflowed,
                    "unexpected underflow at frame {f} (ppm={ppm})"
                );
                assert!(
                    !info.overflowed,
                    "unexpected overflow at frame {f} (ppm={ppm})"
                );

                // Continuity check: a 1 kHz sine of amplitude 0.5 at 48 kHz has max sample-to-sample
                // derivative of 0.5 * 2*pi*1000/48000 ≈ 0.0654. Any glitch/click would spike well above 0.2.
                for &s in &out_frame {
                    let step = (s - prev_sample).abs();
                    if f > 400 {
                        max_step_steady = max_step_steady.max(step);
                    }
                    prev_sample = s;
                }
            }
        }

        println!(
            "[Drift {:+.0} ppm] target_fill={}, steady fill=[{}, {}], rel_ratio={:.6}, max_step={:.4}",
            ppm,
            target_fill,
            min_fill_steady,
            max_fill_steady,
            resampler.current_relative_ratio(),
            max_step_steady
        );

        assert!(
            min_fill_steady > target_fill / 3 && max_fill_steady < target_fill * 2,
            "ring fill drifted outside safe window for ppm={ppm}: [{min_fill_steady}, {max_fill_steady}] vs target={target_fill}"
        );
        assert!(
            max_step_steady < 0.15,
            "detected waveform discontinuity/click during drifted resampling: max_step={max_step_steady}"
        );
    }

    // Also verify output-side 48 kHz -> 96 kHz resampler pushes smoothly without panics or NaNs.
    let (mut out_prod, mut out_cons) = RingBuffer::<f32>::new(16_384);
    let mut out_resampler = AdaptiveResampler::new_output(
        INTERNAL_SAMPLE_RATE,
        96_000,
        FRAME_SAMPLES_10MS,
        DriftControlConfig::for_sample_rate(96_000),
    )
    .expect("output resampler 48k->96k");
    let frame_48k = [0.25_f32; FRAME_SAMPLES_10MS];
    for _ in 0..50 {
        let info = out_resampler.push_to_ring(&frame_48k, &mut out_prod);
        assert!(info.output_produced > 900 && info.output_produced < 1020);
        let mut drain_buf = [0.0_f32; 1024];
        let (popped_slice, _) = out_cons.pop_partial_slice(&mut drain_buf[..info.output_produced]);
        assert_eq!(popped_slice.len(), info.output_produced);
        assert!(popped_slice.iter().all(|s| s.is_finite()));
    }
}

#[test]
fn test_noise_gate_and_5s_ab_test_and_meters() {
    // 1. Noise gate unit check: closes on -60 dBFS, opens smoothly on -12 dBFS.
    let mut gate = NoiseGate::new(-35.0, 4.0, 5.0, 40.0, 10.0, INTERNAL_SAMPLE_RATE);
    let mut quiet = [0.001_f32; FRAME_SAMPLES_10MS]; // -60 dBFS
    for _ in 0..10 {
        gate.process_in_place(&mut quiet);
    }
    assert!(gate.current_gain() < 0.01);

    let mut loud = [0.25_f32; FRAME_SAMPLES_10MS]; // -12 dBFS
    for _ in 0..5 {
        loud.fill(0.25);
        gate.process_in_place(&mut loud);
    }
    assert!(gate.current_gain() > 0.95);

    // 2. 5-second A/B test capture through full DspEngine.
    let params = DspParams {
        aec_enabled: false,
        rnnoise_enabled: true,
        noise_gate_enabled: true,
        noise_gate_threshold_db: -40.0,
        ..DspParams::default()
    };
    let (mut ui, rt) = create_dsp_channels(params);
    let mut engine = DspEngine::from_endpoints(rt).expect("engine init");

    ui.control.start_ab_test().expect("start ab test");

    let silence = [0.0_f32; FRAME_SAMPLES_10MS];
    let mic = [0.02_f32; FRAME_SAMPLES_10MS];
    let mut vmic_out = [0.0_f32; FRAME_SAMPLES_10MS];
    let mut mon_out = [0.0_f32; FRAME_SAMPLES_10MS];

    for f in 0..(AB_TEST_FRAMES + 20) {
        engine.process_frame(&silence, &mic, &mut vmic_out, &mut mon_out);
        if f % 50 == 49 {
            ui.ab_test.drain();
        }
    }
    ui.ab_test.drain();

    assert!(!ui.control.is_ab_recording());
    assert!(ui.ab_test.is_complete());
    assert_eq!(ui.ab_test.raw_samples().len(), AB_TEST_CAPACITY_SAMPLES);
    assert_eq!(ui.ab_test.clean_samples().len(), AB_TEST_CAPACITY_SAMPLES);
    assert!((ui.ab_test.recorded_secs() - 5.0).abs() < 1e-4);

    let meters = ui.meters.snapshot();
    assert_eq!(meters.frames_processed, (AB_TEST_FRAMES + 20) as u64);
    assert!(meters.raw_mic.rms_dbfs > -40.0);
}

#[test]
fn test_full_pipeline_release_performance() {
    let params = DspParams {
        aec_enabled: true,
        aec_intensity: AecIntensity::Medium,
        rnnoise_enabled: true,
        noise_gate_enabled: true,
        noise_gate_threshold_db: -45.0,
        input_gain_db: 2.0,
        output_gain_db: 1.0,
        limiter_enabled: true,
        limiter_ceiling_db: -0.5,
        ..DspParams::default()
    };
    let (mut ui, rt) = create_dsp_channels(params);
    let mut engine = DspEngine::from_endpoints(rt).expect("engine init");

    let num_frames = 1_200usize; // 12 seconds of 48 kHz audio
    let total_samples = num_frames * FRAME_SAMPLES_10MS;
    let far_end = generate_speech_like_far_end(total_samples, 0x1234_5678);
    let near_end = generate_near_end_voice(total_samples);

    // Trigger 4 simultaneous 12-second clips in the post-AEC mixer to benchmark worst-case load.
    let sb_clip = Arc::new(ClipSamples::new(vec![0.15; total_samples], 1.0));
    for id in 1..=4 {
        ui.mixer
            .play(id, Arc::clone(&sb_clip), 0.5, true, true)
            .expect("trigger clip");
    }
    ui.control.start_ab_test().expect("start ab test");

    let mut vmic_out = [0.0_f32; FRAME_SAMPLES_10MS];
    let mut mon_out = [0.0_f32; FRAME_SAMPLES_10MS];

    // Pre-build frames so timing measures ONLY DSP execution, not signal generation.
    let mut ref_frames = Vec::with_capacity(num_frames);
    let mut mic_frames = Vec::with_capacity(num_frames);
    for f in 0..num_frames {
        let s = f * FRAME_SAMPLES_10MS;
        let mut r = [0.0_f32; FRAME_SAMPLES_10MS];
        let mut m = [0.0_f32; FRAME_SAMPLES_10MS];
        r.copy_from_slice(&far_end[s..s + FRAME_SAMPLES_10MS]);
        for i in 0..FRAME_SAMPLES_10MS {
            m[i] = (near_end[s + i] + 0.3 * far_end[s + i]).clamp(-1.0, 1.0);
        }
        ref_frames.push(r);
        mic_frames.push(m);
    }

    let start = Instant::now();
    for f in 0..num_frames {
        engine.process_frame(&ref_frames[f], &mic_frames[f], &mut vmic_out, &mut mon_out);
        if f % 100 == 99 {
            ui.replay.drain();
            ui.ab_test.drain();
            ui.mixer.reclaim_retired();
        }
    }
    let elapsed = start.elapsed();
    let avg_ms_per_frame = (elapsed.as_secs_f64() * 1_000.0) / (num_frames as f64);

    println!(
        "[Perf] Processed {} frames (12.0s audio) in {:.2} ms => {:.4} ms / 10ms frame (build={})",
        num_frames,
        elapsed.as_secs_f64() * 1_000.0,
        avg_ms_per_frame,
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
    );

    assert!(vmic_out.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    assert!(mon_out.iter().all(|s| s.is_finite() && s.abs() <= 1.0));

    #[cfg(not(debug_assertions))]
    assert!(
        avg_ms_per_frame < 2.5,
        "Release full-pipeline processing too slow: {:.4} ms/frame (budget < 2.5 ms)",
        avg_ms_per_frame
    );
}
