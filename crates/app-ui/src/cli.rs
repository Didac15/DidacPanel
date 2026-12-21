//! CLI diagnostic sub-modes (`--list-devices` and `--self-test`).

use std::f32::consts::TAU;
use std::sync::Arc;
use std::time::Instant;

use clap::Parser;
use dsp_core::{
    AecIntensity, ClipSamples, DspEngine, DspParams, FRAME_SAMPLES_10MS, INTERNAL_SAMPLE_RATE,
    ReplayTrackMode, create_dsp_channels,
};
use library::{AppConfig, AppPaths, analyze_loudness, compute_waveform_peaks};
use platform::create_audio_backend;

/// Command-line options for the DidacPanel desktop application.
#[derive(Debug, Parser)]
#[command(
    name = "DidacPanel",
    version,
    about = "DidacPanel — Lightweight OS-agnostic Soundboard, WebRTC AEC3/RNNoise Mic DSP & 30s Instant Replay"
)]
pub struct CliArgs {
    /// Enumerate available OS audio capture/render devices and detect VB-Cable, then exit.
    #[arg(long)]
    pub list_devices: bool,

    /// Run a headless end-to-end self-test (platform enumeration, DSP pipeline + ERLE, library) and exit.
    #[arg(long)]
    pub self_test: bool,
}

/// Executes `--list-devices` and returns process exit code (`0` on success).
pub fn run_list_devices() -> i32 {
    println!("=== DidacPanel: Audio Device Inventory ===");
    let backend = match create_audio_backend() {
        Ok(b) => b,
        Err(err) => {
            eprintln!("ERROR: Could not initialize platform audio backend: {err}");
            return 1;
        }
    };

    let inventory = match backend.enumerate_devices() {
        Ok(inv) => inv,
        Err(err) => {
            eprintln!("ERROR: Failed to enumerate audio devices: {err}");
            return 1;
        }
    };

    println!(
        "\nPhysical Capture Devices (Microphones): {}",
        inventory.capture_devices.len()
    );
    if inventory.capture_devices.is_empty() {
        println!("  (none detected)");
    } else {
        for (i, dev) in inventory.capture_devices.iter().enumerate() {
            let def = if dev.is_default { " [DEFAULT]" } else { "" };
            let vb = if dev.is_virtual_cable {
                " [VB-CABLE]"
            } else {
                ""
            };
            println!(
                "  {}. {}{}{} | {} Hz, {} ch | id={}",
                i + 1,
                dev.name,
                def,
                vb,
                dev.sample_rate,
                dev.channels,
                dev.id
            );
        }
    }

    println!(
        "\nRender Devices (Speakers / Virtual Cables): {}",
        inventory.render_devices.len()
    );
    if inventory.render_devices.is_empty() {
        println!("  (none detected)");
    } else {
        for (i, dev) in inventory.render_devices.iter().enumerate() {
            let def = if dev.is_default { " [DEFAULT]" } else { "" };
            let vb = if dev.is_virtual_cable {
                " [VB-CABLE]"
            } else {
                ""
            };
            println!(
                "  {}. {}{}{} | {} Hz, {} ch | id={}",
                i + 1,
                dev.name,
                def,
                vb,
                dev.sample_rate,
                dev.channels,
                dev.id
            );
        }
    }

    println!("\nVB-Cable Detection Status:");
    match &inventory.detected_vb_cable {
        Some(vb) => {
            println!(
                "  DETECTED: {} ({} Hz, {} ch, id={})",
                vb.name, vb.sample_rate, vb.channels, vb.id
            );
        }
        None => {
            println!(
                "  NOT DETECTED (Optional for local testing; required for Discord virtual mic)"
            );
            println!("  Install VB-Audio Virtual Cable from: https://vb-audio.com/Cable/");
        }
    }

    0
}

/// Executes `--self-test` verifying platform enumeration, full `dsp-core` pipeline (with ERLE &
/// latency measurements), and `library` paths/config/waveform/loudness checks.
pub fn run_self_test() -> i32 {
    println!("=== DidacPanel: Headless End-to-End Self-Test ===\n");

    // -------------------------------------------------------------------------
    // (a) Platform Audio Backend & Device Enumeration
    // -------------------------------------------------------------------------
    print!("[1/3] Platform audio backend & device enumeration ... ");
    match create_audio_backend() {
        Ok(backend) => match backend.enumerate_devices() {
            Ok(inv) => {
                println!(
                    "OK ({} capture, {} render, VB-Cable: {})",
                    inv.capture_devices.len(),
                    inv.render_devices.len(),
                    inv.detected_vb_cable
                        .as_ref()
                        .map_or("not detected", |d| d.name.as_str())
                );
            }
            Err(err) => {
                println!("FAILED ({err})");
                return 1;
            }
        },
        Err(err) => {
            println!("FAILED ({err})");
            return 1;
        }
    }

    // -------------------------------------------------------------------------
    // (b) Full DSP-Core Pipeline (AEC3 + RNNoise + Gate + Gain + Limiter +
    //     30s Instant Replay + Post-AEC Mixer)
    // -------------------------------------------------------------------------
    print!(
        "[2/3] Full dsp-core RT pipeline (AEC3 + RNNoise + Gate + Limiter + Replay + Mixer) ... "
    );
    let params = DspParams {
        aec_enabled: true,
        aec_intensity: AecIntensity::Medium,
        aec_delay_ms: 30,
        rnnoise_enabled: true,
        noise_gate_enabled: true,
        noise_gate_threshold_db: -55.0,
        input_gain_db: 0.0,
        output_gain_db: 0.0,
        limiter_enabled: true,
        limiter_ceiling_db: -0.5,
        mic_muted: false,
        ..DspParams::default()
    };

    let (mut ui, rt) = create_dsp_channels(params);
    let mut engine = match DspEngine::from_endpoints(rt) {
        Ok(e) => e,
        Err(err) => {
            println!("FAILED (DspEngine init: {err})");
            return 1;
        }
    };

    // Synthetic 5.0 s signal (500 frames @ 10 ms):
    // Speech-like broadband bandpass-modulated far-end speaker signal + 30 ms (1440 samples)
    // acoustic room echo path with early reflection.
    const TOTAL_FRAMES: usize = 500;
    const CONVERGE_FRAMES: usize = 300; // 3.0 s AEC3 convergence
    const MEASURE_END_FRAME: usize = 450; // 1.5 s ERLE measurement window (far-end echo only)
    const DELAY_SAMPLES: usize = 1_440; // 30 ms @ 48 kHz

    let mut rng_state: u64 = 0xA3C3_1234_5678_9ABC;
    let mut next_noise = || -> f32 {
        let mut x = rng_state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        rng_state = x;
        let bits = (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40) as u32;
        (bits as f32 / ((1u32 << 24) as f32)) * 2.0 - 1.0
    };

    let total_samples = TOTAL_FRAMES * FRAME_SAMPLES_10MS;
    let mut far_end_all = vec![0.0_f32; total_samples];
    let mut lp = 0.0_f32;
    let mut hp_prev_x = 0.0_f32;
    let mut hp_prev_y = 0.0_f32;
    for (i, sample) in far_end_all.iter_mut().enumerate() {
        let t = i as f32 / INTERNAL_SAMPLE_RATE as f32;
        let raw = next_noise();
        lp += 0.42 * (raw - lp);
        let hp = 0.98 * (hp_prev_y + lp - hp_prev_x);
        hp_prev_x = lp;
        hp_prev_y = hp;
        let env = 0.45 + 0.35 * (TAU * 3.2 * t).sin().abs();
        *sample = (hp * env * 0.45).clamp(-0.5, 0.5);
    }

    let mut ref_buf = [0.0_f32; FRAME_SAMPLES_10MS];
    let mut mic_buf = [0.0_f32; FRAME_SAMPLES_10MS];
    let mut vmic_out = [0.0_f32; FRAME_SAMPLES_10MS];
    let mut mon_out = [0.0_f32; FRAME_SAMPLES_10MS];

    let mut echo_in_energy = 0.0_f64;
    let mut residual_out_energy = 0.0_f64;
    let mut mixer_vmic_peak = 0.0_f32;
    let mut mixer_mon_peak = 0.0_f32;
    let mut total_elapsed_secs = 0.0_f64;

    // Pre-build a 0.3 s 440 Hz post-AEC soundboard clip to inject at frame 455.
    let sb_samples: Vec<f32> = (0..(INTERNAL_SAMPLE_RATE as usize * 3 / 10))
        .map(|i| 0.4 * (TAU * 440.0 * (i as f32) / INTERNAL_SAMPLE_RATE as f32).sin())
        .collect();
    let sb_clip = Arc::new(ClipSamples::new(sb_samples, 1.0));

    for frame_idx in 0..TOTAL_FRAMES {
        if frame_idx == 455 {
            let _ = ui.mixer.play(1, Arc::clone(&sb_clip), 1.0, true, true);
        }

        let base = frame_idx * FRAME_SAMPLES_10MS;
        for i in 0..FRAME_SAMPLES_10MS {
            let idx = base + i;
            ref_buf[i] = far_end_all[idx];
            mic_buf[i] = if idx >= DELAY_SAMPLES {
                let d1 = far_end_all[idx - DELAY_SAMPLES];
                let d2 = far_end_all[idx.saturating_sub(DELAY_SAMPLES + 48)];
                (0.55 * d1 + 0.15 * d2).clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }

        let t0 = Instant::now();
        engine.process_frame(&ref_buf, &mic_buf, &mut vmic_out, &mut mon_out);
        total_elapsed_secs += t0.elapsed().as_secs_f64();

        // Check strict finite & [-1.0, 1.0] invariants on every sample.
        for i in 0..FRAME_SAMPLES_10MS {
            if !vmic_out[i].is_finite()
                || vmic_out[i].abs() > 1.0001
                || !mon_out[i].is_finite()
                || mon_out[i].abs() > 1.0001
            {
                println!("FAILED (non-finite or clipped sample at frame {frame_idx})");
                return 1;
            }
        }

        if (CONVERGE_FRAMES..MEASURE_END_FRAME).contains(&frame_idx) {
            for i in 0..FRAME_SAMPLES_10MS {
                echo_in_energy += (mic_buf[i] as f64) * (mic_buf[i] as f64);
                residual_out_energy += (vmic_out[i] as f64) * (vmic_out[i] as f64);
            }
        }

        if frame_idx >= 455 {
            for i in 0..FRAME_SAMPLES_10MS {
                mixer_vmic_peak = mixer_vmic_peak.max(vmic_out[i].abs());
                mixer_mon_peak = mixer_mon_peak.max(mon_out[i].abs());
            }
        }

        // Periodically drain replay & retired clips just like the UI thread does.
        if frame_idx % 20 == 0 {
            ui.replay.drain();
            ui.mixer.reclaim_retired();
        }
    }

    ui.replay.drain();
    ui.mixer.reclaim_retired();

    let erle_db = if residual_out_energy > 1e-12 {
        10.0 * (echo_in_energy / residual_out_energy).log10()
    } else {
        60.0
    };
    let avg_ms_per_frame = (total_elapsed_secs * 1000.0) / (TOTAL_FRAMES as f64);
    let snap = ui.replay.freeze_snapshot(ReplayTrackMode::Mix);
    let trimmed_ok = snap.trim(1.0, 3.0).is_ok();
    let meters = ui.meters.snapshot();

    if erle_db < 15.0 || mixer_vmic_peak < 0.15 || mixer_mon_peak < 0.15 || !trimmed_ok {
        println!(
            "FAILED (ERLE={erle_db:.2} dB, mixer_vmic={mixer_vmic_peak:.3}, mixer_mon={mixer_mon_peak:.3}, trim={trimmed_ok})"
        );
        return 1;
    }

    println!("OK");
    println!("      - Measured AEC3+RNNoise ERLE : {erle_db:.2} dB");
    println!(
        "      - Mean DSP time / 10ms frame : {avg_ms_per_frame:.4} ms ({} frames)",
        meters.frames_processed
    );
    println!(
        "      - Post-AEC Soundboard Mixer  : vmic_peak={mixer_vmic_peak:.3}, monitor_peak={mixer_mon_peak:.3}"
    );
    println!(
        "      - 30s Instant Replay buffer  : {:.2} s captured, trim(1.0..3.0s) OK",
        snap.duration_secs()
    );

    // -------------------------------------------------------------------------
    // (c) Library Paths, Config & Waveform/Loudness Check
    // -------------------------------------------------------------------------
    print!("[3/3] Library paths, AppConfig, loudness & waveform peaks ... ");
    let paths = match AppPaths::resolve_default() {
        Ok(p) => p,
        Err(err) => {
            println!("FAILED (AppPaths: {err})");
            return 1;
        }
    };
    let cfg = AppConfig::default();
    let test_wave: Vec<f32> = (0..4800)
        .map(|i| 0.5 * (TAU * 440.0 * (i as f32) / 48_000.0).sin())
        .collect();
    let peaks = compute_waveform_peaks(&test_wave, 64);
    let loudness = analyze_loudness(&test_wave, INTERNAL_SAMPLE_RATE);

    if peaks.len() != 64 || !loudness.normalization_gain.is_finite() {
        println!("FAILED (invalid waveform peaks or loudness analysis)");
        return 1;
    }

    println!("OK");
    println!(
        "      - Config file path           : {}",
        paths.config_file.display()
    );
    println!(
        "      - Library clips dir          : {}",
        paths.clips_dir.display()
    );
    println!(
        "      - Default config             : aec3={}, rnnoise={}, minimize_to_tray={}",
        cfg.aec3_enabled, cfg.rnnoise_enabled, cfg.minimize_to_tray
    );
    println!(
        "      - Waveform & Loudness        : {} buckets, est={:.1} LUFS, norm_gain={:.2}x",
        peaks.len(),
        loudness.estimated_lufs,
        loudness.normalization_gain
    );

    println!("\nALL SELF-TESTS PASSED.");
    0
}
