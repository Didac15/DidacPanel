use std::f32::consts::TAU;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use library::{
    AppConfig, AppPaths, ClipFilter, ClipUpdate, ImportMode, ImportOptions, LibraryError,
    LocalLibraryProvider, NORMALIZATION_PEAK_CEILING, ReplayTrackMode, SoundProvider, TARGET_LUFS,
    TARGET_SAMPLE_RATE, analyze_loudness, compute_waveform_minmax, compute_waveform_peaks,
    compute_waveform_peaks_normalized, decode_audio_bytes, decode_audio_file,
    is_supported_audio_extension, resample_mono_to_48k,
};
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}_{}", Uuid::new_v4()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_wav_i16(path: &Path, sample_rate: u32, channels: u16, interleaved: &[f32]) {
    let spec = hound::WavSpec {
        channels,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).expect("create wav");
    for &s in interleaved {
        let clamped = s.clamp(-1.0, 1.0);
        let q = (clamped * i16::MAX as f32).round() as i16;
        writer.write_sample(q).expect("write i16 sample");
    }
    writer.finalize().expect("finalize wav");
}

fn write_wav_f32(path: &Path, sample_rate: u32, channels: u16, interleaved: &[f32]) {
    let spec = hound::WavSpec {
        channels,
        sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut writer = hound::WavWriter::create(path, spec).expect("create float wav");
    for &s in interleaved {
        writer.write_sample(s).expect("write f32 sample");
    }
    writer.finalize().expect("finalize float wav");
}

fn generate_sine(sample_rate: u32, duration_secs: f32, freq_hz: f32, amplitude: f32) -> Vec<f32> {
    let n = (sample_rate as f32 * duration_secs).round() as usize;
    (0..n)
        .map(|i| amplitude * (TAU * freq_hz * (i as f32 / sample_rate as f32)).sin())
        .collect()
}

fn estimate_zero_crossing_freq(samples: &[f32], sample_rate: u32) -> f32 {
    let mut crossings = 0usize;
    for pair in samples.windows(2) {
        if pair[0] <= 0.0 && pair[1] > 0.0 {
            crossings += 1;
        }
    }
    crossings as f32 / (samples.len() as f32 / sample_rate as f32)
}

#[test]
fn decode_48k_mono_and_44k1_stereo_resample_to_48k() {
    let tmp = TempDir::new("lib_decode_test");

    // 1. 48 kHz mono WAV (1.0 s, 1 kHz sine, amp 0.5)
    let wav_48k = tmp.path().join("tone_48k_mono.wav");
    let mono_48k = generate_sine(48_000, 1.0, 1000.0, 0.5);
    write_wav_i16(&wav_48k, 48_000, 1, &mono_48k);

    let decoded_48k = decode_audio_file(&wav_48k).expect("decode 48k mono wav");
    assert_eq!(decoded_48k.sample_rate, TARGET_SAMPLE_RATE);
    assert_eq!(decoded_48k.samples.len(), 48_000);
    assert!((decoded_48k.duration_secs - 1.0).abs() < 0.005);
    assert!((decoded_48k.peak - 0.5).abs() < 0.01);
    assert!(decoded_48k.samples.iter().all(|s| s.is_finite()));

    // 2. 44.1 kHz stereo WAV (1.0 s, 440 Hz): L = +0.6 * sin, R = +0.2 * sin -> mono avg = 0.4 * sin
    let wav_44k1 = tmp.path().join("tone_44k1_stereo.wav");
    let n_44k1 = 44_100usize;
    let mut stereo_44k1 = Vec::with_capacity(n_44k1 * 2);
    for i in 0..n_44k1 {
        let phase = TAU * 440.0 * (i as f32 / 44_100.0);
        let s = phase.sin();
        stereo_44k1.push(0.6 * s);
        stereo_44k1.push(0.2 * s);
    }
    write_wav_i16(&wav_44k1, 44_100, 2, &stereo_44k1);

    let decoded_44k1 = decode_audio_file(&wav_44k1).expect("decode 44.1k stereo wav");
    assert_eq!(decoded_44k1.sample_rate, TARGET_SAMPLE_RATE);
    // 1.0 second resampled to 48,000 Hz (allow tiny framing tolerance)
    let len_diff = (decoded_44k1.samples.len() as isize - 48_000).abs();
    assert!(
        len_diff <= 16,
        "expected ~48000 samples after resampling 1s 44.1k->48k, got {}",
        decoded_44k1.samples.len()
    );
    assert!((decoded_44k1.duration_secs - 1.0).abs() < 0.01);
    // Verify stereo downmix amplitude (~0.4) and preserved pitch (~440 Hz)
    assert!(
        (decoded_44k1.peak - 0.4).abs() < 0.03,
        "expected downmixed peak ~0.4, got {}",
        decoded_44k1.peak
    );
    let mid = &decoded_44k1.samples[4_800..43_200];
    let est_freq = estimate_zero_crossing_freq(mid, TARGET_SAMPLE_RATE);
    assert!(
        (est_freq - 440.0).abs() < 5.0,
        "expected ~440 Hz after resampling, got {est_freq} Hz"
    );

    // 3. In-memory decode from raw bytes
    let raw_bytes = fs::read(&wav_48k).expect("read wav bytes");
    let from_bytes = decode_audio_bytes(raw_bytes, Some("wav")).expect("decode bytes");
    assert_eq!(from_bytes.samples.len(), decoded_48k.samples.len());
    assert_eq!(from_bytes.sample_rate, TARGET_SAMPLE_RATE);

    // 4. Exotic sample rate fallback path (e.g. 22_050 Hz and non-standard 37_777 Hz)
    let odd_tone = generate_sine(37_777, 0.25, 500.0, 0.5);
    let resampled_odd = resample_mono_to_48k(&odd_tone, 37_777).expect("resample exotic rate");
    assert!((resampled_odd.len() as isize - 12_000).abs() <= 32);
}

#[test]
fn loudness_normalization_matches_quiet_and_loud_clips_without_clipping() {
    let tmp = TempDir::new("lib_norm_test");

    // Quiet 1 kHz sine (-26 dBFS RMS -> amp ~ 0.07)
    let quiet_path = tmp.path().join("quiet.wav");
    let quiet_samples = generate_sine(48_000, 1.2, 1000.0, 0.07);
    write_wav_f32(&quiet_path, 48_000, 1, &quiet_samples);

    // Loud 1 kHz sine (~ -4 dBFS RMS -> amp ~ 0.85)
    let loud_path = tmp.path().join("loud.wav");
    let loud_samples = generate_sine(48_000, 1.2, 1000.0, 0.85);
    write_wav_f32(&loud_path, 48_000, 1, &loud_samples);

    let quiet = decode_audio_file(&quiet_path).expect("decode quiet");
    let loud = decode_audio_file(&loud_path).expect("decode loud");

    assert!(quiet.estimated_lufs < loud.estimated_lufs);
    assert!(
        quiet.normalization_gain > 1.0,
        "quiet clip should be boosted"
    );
    assert!(
        loud.normalization_gain < 1.0,
        "loud clip should be attenuated"
    );

    // Apply normalization_gain to both and verify their resulting loudness matches TARGET_LUFS!
    let quiet_norm: Vec<f32> = quiet
        .samples
        .iter()
        .map(|&s| s * quiet.normalization_gain)
        .collect();
    let loud_norm: Vec<f32> = loud
        .samples
        .iter()
        .map(|&s| s * loud.normalization_gain)
        .collect();

    let q_after = analyze_loudness(&quiet_norm, TARGET_SAMPLE_RATE);
    let l_after = analyze_loudness(&loud_norm, TARGET_SAMPLE_RATE);

    assert!(
        (q_after.estimated_lufs - TARGET_LUFS).abs() < 0.5,
        "expected normalized quiet clip near {TARGET_LUFS} LUFS, got {}",
        q_after.estimated_lufs
    );
    assert!(
        (l_after.estimated_lufs - TARGET_LUFS).abs() < 0.5,
        "expected normalized loud clip near {TARGET_LUFS} LUFS, got {}",
        l_after.estimated_lufs
    );
    assert!(
        (q_after.estimated_lufs - l_after.estimated_lufs).abs() < 0.25,
        "normalized clips should match loudness: quiet={} loud={}",
        q_after.estimated_lufs,
        l_after.estimated_lufs
    );
    assert!(q_after.peak <= NORMALIZATION_PEAK_CEILING + 1e-4);
    assert!(l_after.peak <= NORMALIZATION_PEAK_CEILING + 1e-4);

    // Transient-heavy clip: very low RMS with a sharp 0.90 spike -> must be ceiling-clamped <= 0.95
    let mut spikey = generate_sine(48_000, 1.0, 1000.0, 0.03);
    spikey[24_000] = 0.90;
    let spikey_analysis = analyze_loudness(&spikey, TARGET_SAMPLE_RATE);
    assert!(
        spikey_analysis.peak * spikey_analysis.normalization_gain
            <= NORMALIZATION_PEAK_CEILING + 1e-5,
        "peak * gain exceeded ceiling: peak={} gain={}",
        spikey_analysis.peak,
        spikey_analysis.normalization_gain
    );

    // Short clip (< 400 ms) ungated path
    let short_tone = generate_sine(48_000, 0.15, 800.0, 0.2);
    let short_analysis = analyze_loudness(&short_tone, TARGET_SAMPLE_RATE);
    assert!(short_analysis.estimated_lufs.is_finite());
    assert!(short_analysis.estimated_lufs > -30.0);
    assert!(
        short_analysis.peak * short_analysis.normalization_gain
            <= NORMALIZATION_PEAK_CEILING + 1e-5
    );

    // Silence must not produce NaN/Inf or infinite boost
    let silence = vec![0.0_f32; 48_000];
    let silent_analysis = analyze_loudness(&silence, TARGET_SAMPLE_RATE);
    assert_eq!(silent_analysis.peak, 0.0);
    assert_eq!(silent_analysis.normalization_gain, 1.0);
    assert!(silent_analysis.rms_db <= -100.0);
}

#[test]
fn local_provider_import_search_update_remove_and_persistence_roundtrip() {
    let tmp = TempDir::new("lib_provider_test");
    let source_dir = tmp.path().join("sources");
    let lib_root = tmp.path().join("library_data");
    fs::create_dir_all(&source_dir).expect("create sources dir");

    let wav_a = source_dir.join("Air Horn!.wav");
    let wav_b = source_dir.join("sad_trombone.wav");
    let wav_ext = source_dir.join("external_ref.wav");

    write_wav_i16(&wav_a, 48_000, 1, &generate_sine(48_000, 0.5, 600.0, 0.7));
    write_wav_i16(&wav_b, 44_100, 2, &generate_sine(44_100, 0.8, 300.0, 0.2));
    write_wav_i16(&wav_ext, 48_000, 1, &generate_sine(48_000, 0.4, 900.0, 0.4));

    let mut provider = LocalLibraryProvider::open_in_dir(&lib_root).expect("open provider");
    assert_eq!(provider.provider_id(), "local");
    assert!(provider.list_clips().unwrap().is_empty());

    // Import clip A (CopyToLibrary)
    let clip_a = provider
        .import_file(
            &wav_a,
            ImportOptions {
                name: Some("Epic Airhorn".to_string()),
                category: "Memes".to_string(),
                tags: vec!["loud".into(), "horn".into(), "LOUD".into()], // duplicate tag deduped
                volume: 0.9,
                normalize: true,
                hotkey: Some("ctrl+alt+Digit1".to_string()),
                mode: ImportMode::CopyToLibrary,
                waveform_buckets: 64,
            },
        )
        .expect("import clip A");

    assert_eq!(clip_a.name, "Epic Airhorn");
    assert_eq!(clip_a.category, "Memes");
    assert_eq!(clip_a.tags, vec!["loud".to_string(), "horn".to_string()]);
    assert_eq!(clip_a.waveform_peaks.len(), 64);
    assert!(clip_a.file_path.exists());
    assert!(clip_a.file_path.starts_with(&provider.paths().clips_dir));
    assert!(provider.cached_audio(clip_a.id).is_some());

    // Import wav_a a second time to verify collision-safe naming
    let clip_a_dup = provider
        .import_file(&wav_a, ImportOptions::default())
        .expect("import duplicate clip A");
    assert_ne!(clip_a.file_path, clip_a_dup.file_path);
    assert!(clip_a_dup.file_path.exists());

    // Import clip B (44.1 kHz stereo -> resampled to 48 kHz)
    let clip_b = provider
        .import_file(
            &wav_b,
            ImportOptions {
                name: None, // defaults to file stem
                category: "Reactions".to_string(),
                tags: vec!["fail".into(), "brass".into()],
                mode: ImportMode::CopyToLibrary,
                ..ImportOptions::default()
            },
        )
        .expect("import clip B");
    assert_eq!(clip_b.name, "sad_trombone");
    let decoded_b = provider.load_audio(clip_b.id).expect("load audio B");
    assert_eq!(decoded_b.sample_rate, TARGET_SAMPLE_RATE);

    // Import external clip by reference (must NOT copy into clips_dir, must NOT delete on remove)
    let clip_ext = provider
        .import_file(
            &wav_ext,
            ImportOptions {
                name: Some("External Beep".to_string()),
                category: "SFX".to_string(),
                tags: vec!["beep".into()],
                mode: ImportMode::ReferenceInPlace,
                ..ImportOptions::default()
            },
        )
        .expect("import reference clip");
    assert!(!clip_ext.file_path.starts_with(&provider.paths().clips_dir));

    // Verify trait-object polymorphism (`Box<dyn SoundProvider>`) + search/category/tag filtering
    let mut boxed: Box<dyn SoundProvider> = Box::new(provider);
    assert_eq!(
        boxed.list_categories().unwrap(),
        vec!["General", "Memes", "Reactions", "SFX"]
    );

    let by_cat = boxed
        .search_clips(&ClipFilter {
            category: Some("memes".to_string()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(by_cat.len(), 1);
    assert_eq!(by_cat[0].id, clip_a.id);

    let by_query_tag = boxed
        .search_clips(&ClipFilter {
            query: Some("brass".to_string()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(by_query_tag.len(), 1);
    assert_eq!(by_query_tag[0].id, clip_b.id);

    let by_tags = boxed
        .search_clips(&ClipFilter {
            tags: vec!["HORN".to_string()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(by_tags.len(), 1);
    assert_eq!(by_tags[0].id, clip_a.id);

    // Update metadata (including clearing hotkey)
    let updated_a = boxed
        .update_clip(
            clip_a.id,
            ClipUpdate {
                name: Some("Mega Airhorn".to_string()),
                category: Some("Alerts".to_string()),
                tags: Some(vec!["alert".into(), "horn".into()]),
                volume: Some(0.75),
                normalize: Some(false),
                hotkey: Some(None),
            },
        )
        .expect("update clip A");
    assert_eq!(updated_a.name, "Mega Airhorn");
    assert_eq!(updated_a.category, "Alerts");
    assert_eq!(updated_a.volume, 0.75);
    assert!(!updated_a.normalize);
    assert_eq!(updated_a.hotkey, None);
    assert!((updated_a.effective_gain() - 0.75).abs() < 1e-6);

    // Remove duplicate managed clip -> its managed file should be deleted
    let removed_dup = boxed.remove_clip(clip_a_dup.id).expect("remove dup");
    assert!(!removed_dup.file_path.exists());

    // Remove external reference clip -> original external file MUST still exist!
    let _removed_ext = boxed.remove_clip(clip_ext.id).expect("remove ext");
    assert!(
        wav_ext.exists(),
        "external referenced file must never be deleted"
    );

    // Removing unknown UUID returns ClipNotFound
    let missing_err = boxed.remove_clip(Uuid::new_v4()).unwrap_err();
    assert!(matches!(missing_err, LibraryError::ClipNotFound(_)));

    // Drop provider and reopen fresh from disk to verify persistence round-trip
    drop(boxed);
    let mut reloaded = LocalLibraryProvider::open_in_dir(&lib_root).expect("reopen provider");
    let reloaded_clips = reloaded.list_clips().unwrap();
    assert_eq!(reloaded_clips.len(), 2);

    let reloaded_a = reloaded
        .get_clip(clip_a.id)
        .unwrap()
        .expect("clip A persisted");
    assert_eq!(reloaded_a.name, "Mega Airhorn");
    assert_eq!(reloaded_a.category, "Alerts");
    assert_eq!(reloaded_a.hotkey, None);
    assert_eq!(reloaded_a.waveform_peaks.len(), 64);

    // On-demand decode + cache hit after reload
    assert!(reloaded.cached_audio(clip_a.id).is_none());
    let loaded_1 = reloaded.load_audio(clip_a.id).expect("decode on demand");
    let loaded_2 = reloaded.load_audio(clip_a.id).expect("cache hit");
    assert!(Arc::ptr_eq(&loaded_1, &loaded_2));
    assert_eq!(loaded_1.sample_rate, TARGET_SAMPLE_RATE);

    reloaded.clear_audio_cache();
    assert!(reloaded.cached_audio(clip_a.id).is_none());
}

#[test]
fn app_config_and_paths_persistence_roundtrip() {
    let tmp = TempDir::new("lib_config_test");
    let paths = AppPaths::from_root(tmp.path());

    // Loading when config.toml does not exist returns default cleanly
    let default_cfg = AppConfig::load_from_paths(&paths).expect("load default config");
    assert_eq!(default_cfg, AppConfig::default());

    let custom_cfg = AppConfig {
        mic_device: Some("HyperX QuadCast".to_string()),
        loopback_device: Some("Speakers (Realtek)".to_string()),
        virtual_mic_device: Some("CABLE Input (VB-Audio Virtual Cable)".to_string()),
        monitor_device: Some("Headphones (USB)".to_string()),
        aec3_enabled: true,
        aec3_intensity: 0.85,
        rnnoise_enabled: true,
        noise_gate_enabled: true,
        noise_gate_threshold_db: -42.5,
        input_gain_db: 3.5,
        output_gain_db: -1.5,
        monitor_enabled: true,
        monitor_volume: 0.65,
        stop_all_hotkey: Some("ctrl+shift+Escape".to_string()),
        instant_replay_hotkey: Some("ctrl+shift+R".to_string()),
        quick_mute_hotkey: Some("ctrl+shift+M".to_string()),
        replay_track_mode: ReplayTrackMode::DesktopOnly,
        minimize_to_tray: false,
        soundboard_master_volume: 0.8,
    };

    custom_cfg.save_to_paths(&paths).expect("save config.toml");
    assert!(paths.config_file.is_file());

    // Overwrite atomically a second time to verify rename over existing file works on Windows
    let mut updated_cfg = custom_cfg.clone();
    updated_cfg.replay_track_mode = ReplayTrackMode::MicOnly;
    updated_cfg.soundboard_master_volume = 0.95;
    updated_cfg
        .save_to_paths(&paths)
        .expect("atomic overwrite config.toml");

    let loaded = AppConfig::load_from_paths(&paths).expect("reload config.toml");
    assert_eq!(loaded, updated_cfg);

    // Ensure no stray temp files left behind
    let leftover_tmps: Vec<_> = fs::read_dir(&paths.config_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(
        leftover_tmps.is_empty(),
        "temp files leaked: {leftover_tmps:?}"
    );

    // OS-agnostic ProjectDirs resolution works and uses the DidacPanel app name
    let os_paths = AppPaths::resolve_default().expect("resolve OS ProjectDirs");
    assert!(os_paths.config_file.ends_with("config.toml"));
    assert!(os_paths.library_file.ends_with("library.json"));
    assert!(
        os_paths
            .config_dir
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains("didacpanel"),
        "expected ProjectDirs path to contain DidacPanel, got {}",
        os_paths.config_dir.display()
    );
}

#[test]
fn waveform_peaks_and_minmax_accuracy_bounds_and_edge_cases() {
    // Edge cases
    assert!(compute_waveform_peaks(&[0.5, -0.5], 0).is_empty());
    assert_eq!(compute_waveform_peaks(&[], 8), vec![0.0; 8]);
    assert!(compute_waveform_minmax(&[0.5], 0).is_empty());
    assert_eq!(compute_waveform_minmax(&[], 4), vec![(0.0, 0.0); 4]);

    // Known 4-bucket signal with out-of-range and NaN/Inf samples
    let samples = vec![
        0.1,
        -0.25,
        0.15, // bucket 0 -> peak 0.25, minmax (-0.25, 0.15)
        f32::NAN,
        0.5,
        -0.4, // bucket 1 -> peak 0.5, minmax (-0.4, 0.5)
        1.8,
        -0.3,
        f32::INFINITY, // bucket 2 -> clamped peak 1.0, minmax (-0.3, 1.0)
        0.0,
        0.0,
        0.0, // bucket 3 -> peak 0.0, minmax (0.0, 0.0)
    ];

    let peaks = compute_waveform_peaks(&samples, 4);
    assert_eq!(peaks.len(), 4);
    assert!((peaks[0] - 0.25).abs() < 1e-6);
    assert!((peaks[1] - 0.5).abs() < 1e-6);
    assert!((peaks[2] - 1.0).abs() < 1e-6);
    assert!((peaks[3] - 0.0).abs() < 1e-6);
    assert!(peaks.iter().all(|&p| (0.0..=1.0).contains(&p)));

    let minmax = compute_waveform_minmax(&samples, 4);
    assert_eq!(minmax.len(), 4);
    assert!((minmax[0].0 - (-0.25)).abs() < 1e-6 && (minmax[0].1 - 0.15).abs() < 1e-6);
    assert!((minmax[1].0 - (-0.4)).abs() < 1e-6 && (minmax[1].1 - 0.5).abs() < 1e-6);
    assert!((minmax[2].0 - (-0.3)).abs() < 1e-6 && (minmax[2].1 - 1.0).abs() < 1e-6);
    assert_eq!(minmax[3], (0.0, 0.0));
    assert!(
        minmax
            .iter()
            .all(|&(lo, hi)| (-1.0..=1.0).contains(&lo) && (-1.0..=1.0).contains(&hi) && lo <= hi)
    );

    // Normalized peaks scale quiet waveform up to 1.0
    let quiet = vec![0.05, 0.10, -0.20, 0.05];
    let norm_peaks = compute_waveform_peaks_normalized(&quiet, 4);
    assert!((norm_peaks[2] - 1.0).abs() < 1e-6);
    assert!((norm_peaks[1] - 0.5).abs() < 1e-6);

    // Shorter than num_buckets still fills every bucket cleanly
    let short_peaks = compute_waveform_peaks(&[0.2, 0.8], 10);
    assert_eq!(short_peaks.len(), 10);
    assert!(short_peaks.iter().all(|&p| (0.0..=1.0).contains(&p)));

    // 30-second Instant Replay buffer (1,440,000 samples @ 48 kHz)
    let replay_buf = vec![0.35_f32; 30 * 48_000];
    let replay_peaks = compute_waveform_peaks(&replay_buf, 300);
    assert_eq!(replay_peaks.len(), 300);
    assert!(replay_peaks.iter().all(|&p| (p - 0.35).abs() < 1e-6));

    // Supported extension helper
    assert!(is_supported_audio_extension(Path::new("clip.MP3")));
    assert!(is_supported_audio_extension(Path::new("clip.wav")));
    assert!(is_supported_audio_extension(Path::new("clip.ogg")));
    assert!(is_supported_audio_extension(Path::new("clip.FLAC")));
    assert!(!is_supported_audio_extension(Path::new("notes.txt")));
}
