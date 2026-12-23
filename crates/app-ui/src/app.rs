//! Main `eframe 0.38.1` / `egui 0.38.1` desktop application (`DidacPanelApp`).
//!
//! 100% OS-agnostic UI implementing:
//! - `App::logic()` (polls audio events, global hotkeys, system tray, Instant Replay, A/B test,
//!   and mixer off-RT reclamation even when hidden in system tray).
//! - `App::ui()` (modern dark studio UI with 3 tabs: Soundboard, 30s Instant Replay, Audio & AEC).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use dsp_core::{
    AB_TEST_DURATION_SECS, AecIntensity, DspParams, INTERNAL_SAMPLE_RATE, MeterSnapshot,
    REPLAY_DURATION_SECS, ReplaySnapshot, ReplayTrackMode as DspReplayTrackMode, ReplayWavFormat,
};
use egui::{Color32, CornerRadius, Frame, RichText, ScrollArea, Stroke, Ui, Vec2, ViewportCommand};
use library::{
    AppConfig, ClipFilter, ClipUpdate, ImportMode, ImportOptions, LocalLibraryProvider,
    ReplayTrackMode as ConfigReplayTrackMode, SoundClip, SoundProvider, analyze_loudness,
    is_supported_audio_extension,
};
use platform::{
    HotkeyAction, HotkeyBackend, StreamStatus, create_hotkey_backend, parse_hotkey_binding,
};

use crate::audio_controller::{AudioController, AudioDeviceSelection};
use crate::theme::{
    ACCENT_CYAN, ACCENT_INDIGO, BG_CARD, BG_PANEL, BORDER_SUBTLE, COLOR_AMBER, COLOR_GREEN,
    COLOR_RED, TEXT_MUTED, TrimDragTarget, apply_studio_theme, paint_mini_waveform,
    paint_replay_waveform_trimmer, paint_vu_meter,
};
use crate::tray::{SystemTray, TrayCommand};

const VB_CABLE_URL: &str = "https://vb-audio.com/Cable/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Soundboard,
    InstantReplay,
    AudioAec,
}

#[derive(Debug, Clone)]
struct ClipEditorState {
    clip_id_str: String,
    name: String,
    category: String,
    tags_csv: String,
    volume: f32,
    normalize: bool,
    hotkey_input: String,
    hotkey_error: Option<String>,
}

#[derive(Debug, Default)]
struct PeakHoldState {
    raw_mic: f32,
    clean_mic: f32,
    reference: f32,
    virtual_mic: f32,
}

impl PeakHoldState {
    fn new() -> Self {
        Self {
            raw_mic: -120.0,
            clean_mic: -120.0,
            reference: -120.0,
            virtual_mic: -120.0,
        }
    }

    fn update(&mut self, m: &MeterSnapshot, dt_secs: f32) {
        let decay = 18.0 * dt_secs.clamp(0.0, 0.2); // 18 dB/s smooth peak-hold decay
        self.raw_mic = (self.raw_mic - decay).max(m.raw_mic.peak_dbfs);
        self.clean_mic = (self.clean_mic - decay).max(m.clean_mic.peak_dbfs);
        self.reference = (self.reference - decay).max(m.reference.peak_dbfs);
        self.virtual_mic = (self.virtual_mic - decay).max(m.virtual_mic_out.peak_dbfs);
    }
}

/// Complete desktop application state.
pub struct DidacPanelApp {
    config: AppConfig,
    dsp_params: DspParams,
    library: LocalLibraryProvider,
    audio: AudioController,
    hotkeys: Option<Box<dyn HotkeyBackend>>,
    tray: Option<SystemTray>,

    active_tab: ActiveTab,
    window_visible: bool,
    quitting: bool,

    // Soundboard UI state
    search_query: String,
    selected_category: Option<String>,
    import_path_input: String,
    clip_editor: Option<ClipEditorState>,

    // Instant Replay UI state
    replay_snapshot: Option<ReplaySnapshot>,
    replay_peaks: Vec<f32>,
    replay_trim_start: f32,
    replay_trim_end: f32,
    replay_drag_target: TrimDragTarget,
    replay_clip_name: String,
    replay_clip_category: String,
    replay_normalize: bool,

    // 5-second A/B test playback normalization toggle (shared gain from raw_samples)
    ab_normalize_playback: bool,

    // Global hotkey draft inputs on Audio & AEC tab
    stop_all_hk_draft: String,
    replay_hk_draft: String,
    mute_hk_draft: String,
    hotkey_status_error: Option<String>,

    // Live meters & toast notifications
    meters: MeterSnapshot,
    peak_hold: PeakHoldState,
    last_meter_tick: Instant,
    status_toast: Option<(String, bool, Instant)>,
    replay_counter: u32,
}

impl DidacPanelApp {
    /// Initializes configuration, local library, audio controller, global hotkeys, and system tray.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_studio_theme(&cc.egui_ctx);

        let library = LocalLibraryProvider::open_default().unwrap_or_else(|err| {
            tracing::warn!("default library paths unavailable ({err}), using local fallback dir");
            let fallback = std::env::temp_dir().join("DidacPanel");
            LocalLibraryProvider::open_in_dir(fallback).expect("fallback temp library dir")
        });

        let mut config = AppConfig::load_from_paths(library.paths()).unwrap_or_else(|err| {
            tracing::warn!("failed to load config.toml ({err}); using defaults");
            AppConfig::default()
        });

        let dsp_params = config_to_dsp_params(&config);
        let initial_selection = AudioDeviceSelection {
            mic_device_id: config.mic_device.clone(),
            loopback_device_id: config.loopback_device.clone(),
            virtual_mic_device_id: config.virtual_mic_device.clone(),
            monitor_device_id: config.monitor_device.clone(),
            monitor_enabled: config.monitor_enabled,
        };

        let audio = AudioController::new(
            dsp_params.clone(),
            initial_selection,
            config.soundboard_master_volume,
            config.monitor_volume,
        );

        // Sync auto-detected VB-Cable back into config if previously unset.
        if config.virtual_mic_device.is_none()
            && let Some(ref vb_id) = audio.selection().virtual_mic_device_id
        {
            config.virtual_mic_device = Some(vb_id.clone());
        }

        let hotkeys = match create_hotkey_backend() {
            Ok(h) => Some(h),
            Err(err) => {
                tracing::warn!("global hotkeys unavailable: {err}");
                None
            }
        };

        let tray = SystemTray::try_new();

        let stop_all_hk_draft = config.stop_all_hotkey.clone().unwrap_or_default();
        let replay_hk_draft = config.instant_replay_hotkey.clone().unwrap_or_default();
        let mute_hk_draft = config.quick_mute_hotkey.clone().unwrap_or_default();

        let mut app = Self {
            config,
            dsp_params,
            library,
            audio,
            hotkeys,
            tray,
            active_tab: ActiveTab::Soundboard,
            window_visible: true,
            quitting: false,
            search_query: String::new(),
            selected_category: None,
            import_path_input: String::new(),
            clip_editor: None,
            replay_snapshot: None,
            replay_peaks: Vec::new(),
            replay_trim_start: 0.0,
            replay_trim_end: 0.0,
            replay_drag_target: TrimDragTarget::None,
            replay_clip_name: "Instant Replay".to_string(),
            replay_clip_category: "Replay".to_string(),
            replay_normalize: true,
            ab_normalize_playback: true,
            stop_all_hk_draft,
            replay_hk_draft,
            mute_hk_draft,
            hotkey_status_error: None,
            meters: MeterSnapshot::default(),
            peak_hold: PeakHoldState::new(),
            last_meter_tick: Instant::now(),
            status_toast: None,
            replay_counter: 1,
        };

        app.sync_all_hotkeys();
        app
    }

    fn set_toast(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_toast = Some((msg.into(), is_error, Instant::now()));
    }

    fn save_config(&mut self) {
        if let Err(err) = self.config.save_to_paths(self.library.paths()) {
            tracing::warn!("failed to save config.toml: {err}");
        }
    }

    fn sync_dsp_from_config(&mut self) {
        let mic_muted = self.dsp_params.mic_muted;
        let delay_ms = self.dsp_params.aec_delay_ms;
        let limiter_enabled = self.dsp_params.limiter_enabled;
        self.dsp_params = config_to_dsp_params(&self.config);
        self.dsp_params.mic_muted = mic_muted;
        self.dsp_params.aec_delay_ms = delay_ms;
        self.dsp_params.limiter_enabled = limiter_enabled;
        self.audio.update_dsp_params(self.dsp_params.clone());
        self.audio
            .set_master_volume(self.config.soundboard_master_volume);
        self.audio.set_monitor_enabled(self.config.monitor_enabled);
        self.audio.set_monitor_volume(self.config.monitor_volume);
        self.save_config();
    }

    fn sync_all_hotkeys(&mut self) {
        let Some(ref mut hk_backend) = self.hotkeys else {
            return;
        };
        hk_backend.clear();

        if let Some(ref binding) = self.config.stop_all_hotkey
            && let Err(err) = hk_backend.register(binding, HotkeyAction::StopAll)
        {
            tracing::warn!("failed to register StopAll hotkey ({binding}): {err}");
        }
        if let Some(ref binding) = self.config.instant_replay_hotkey
            && let Err(err) = hk_backend.register(binding, HotkeyAction::SaveInstantReplay)
        {
            tracing::warn!("failed to register SaveInstantReplay hotkey ({binding}): {err}");
        }
        if let Some(ref binding) = self.config.quick_mute_hotkey
            && let Err(err) = hk_backend.register(binding, HotkeyAction::ToggleMute)
        {
            tracing::warn!("failed to register ToggleMute hotkey ({binding}): {err}");
        }

        if let Ok(clips) = self.library.list_clips() {
            for clip in clips {
                if let Some(ref binding) = clip.hotkey
                    && let Err(err) =
                        hk_backend.register(binding, HotkeyAction::PlayClip(clip.id.to_string()))
                {
                    tracing::warn!(
                        clip = clip.name,
                        binding,
                        "failed to register clip hotkey: {err}"
                    );
                }
            }
        }
    }

    fn toggle_quick_mute(&mut self) {
        self.dsp_params.mic_muted = !self.dsp_params.mic_muted;
        self.audio.set_mic_muted(self.dsp_params.mic_muted);
        if self.dsp_params.mic_muted {
            self.set_toast("Microphone muted", false);
        } else {
            self.set_toast("Microphone unmuted", false);
        }
    }

    fn play_clip_by_id_str(&mut self, clip_id_str: &str, send_to_mic: bool, send_to_monitor: bool) {
        let Ok(clips) = self.library.list_clips() else {
            return;
        };
        let Some(clip) = clips.into_iter().find(|c| c.id.to_string() == clip_id_str) else {
            return;
        };
        match self.library.load_audio(clip.id) {
            Ok(decoded) => {
                self.audio
                    .play_clip(&clip, decoded, send_to_mic, send_to_monitor);
            }
            Err(err) => {
                self.set_toast(format!("Failed to load '{}': {err}", clip.name), true);
            }
        }
    }

    fn capture_instant_replay(&mut self) {
        let dsp_mode = config_to_dsp_replay_mode(self.config.replay_track_mode);
        let snapshot = self.audio.replay_mut().freeze_snapshot(dsp_mode);
        if snapshot.is_empty() {
            self.set_toast("Instant Replay buffer is still empty — wait a moment", true);
            return;
        }
        let dur = snapshot.duration_secs();
        self.replay_peaks = snapshot.waveform_peaks(180);
        self.replay_trim_start = 0.0;
        self.replay_trim_end = dur;
        self.replay_clip_name = format!("Replay #{:02}", self.replay_counter);
        self.replay_counter = self.replay_counter.wrapping_add(1);
        self.replay_snapshot = Some(snapshot);
        self.set_toast(format!("Captured {dur:.1}s Instant Replay snapshot"), false);
    }

    fn save_replay_trim_to_soundboard(&mut self) {
        let Some(ref snapshot) = self.replay_snapshot else {
            self.set_toast("Capture a replay snapshot first", true);
            return;
        };

        if let Err(err) = self.library.paths().ensure_dirs() {
            self.set_toast(format!("Failed to prepare clips dir: {err}"), true);
            return;
        }

        let safe_stem: String = self
            .replay_clip_name
            .trim()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else if c.is_whitespace() {
                    '_'
                } else {
                    '-'
                }
            })
            .collect();
        let stem = if safe_stem.is_empty() {
            "instant_replay".to_string()
        } else {
            safe_stem
        };

        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let wav_path = self
            .library
            .paths()
            .clips_dir
            .join(format!("{stem}_{timestamp}.wav"));

        if let Err(err) = snapshot.export_wav(
            &wav_path,
            self.replay_trim_start,
            self.replay_trim_end,
            ReplayWavFormat::Pcm16,
        ) {
            self.set_toast(format!("WAV export failed: {err}"), true);
            return;
        }

        let options = ImportOptions {
            name: Some(self.replay_clip_name.trim().to_string()),
            category: self.replay_clip_category.trim().to_string(),
            tags: vec!["replay".to_string()],
            volume: 1.0,
            normalize: self.replay_normalize,
            hotkey: None,
            mode: ImportMode::ReferenceInPlace, // Already written inside managed clips_dir!
            ..ImportOptions::default()
        };

        match self.library.import_file(&wav_path, options) {
            Ok(clip) => {
                self.set_toast(
                    format!(
                        "Saved '{}' ({:.1}s) to Soundboard!",
                        clip.name, clip.duration_secs
                    ),
                    false,
                );
            }
            Err(err) => {
                let _ = std::fs::remove_file(&wav_path);
                self.set_toast(format!("Import into library failed: {err}"), true);
            }
        }
    }

    fn import_audio_paths(&mut self, paths: &[PathBuf]) {
        let mut imported = 0usize;
        let mut last_err = None;
        for path in paths {
            if !is_supported_audio_extension(path) {
                last_err = Some(format!(
                    "Unsupported file type: {}",
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown")
                ));
                continue;
            }
            match self.library.import_file(path, ImportOptions::default()) {
                Ok(_) => imported += 1,
                Err(err) => last_err = Some(err.to_string()),
            }
        }
        if imported > 0 {
            self.set_toast(format!("Imported {imported} audio clip(s)"), false);
        } else if let Some(err) = last_err {
            self.set_toast(format!("Import failed: {err}"), true);
        }
    }

    fn show_or_hide_window(&mut self, ctx: &egui::Context, visible: bool) {
        self.window_visible = visible;
        ctx.send_viewport_cmd(ViewportCommand::Visible(visible));
        if visible {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(ViewportCommand::Focus);
        }
    }

    fn initiate_quit(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        self.save_config();
        if let Some(ref mut hk) = self.hotkeys {
            hk.clear();
        }
        self.audio.shutdown();
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    // =========================================================================
    // UI RENDERERS
    // =========================================================================

    fn render_top_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("DidacPanel")
                    .strong()
                    .size(16.0)
                    .color(ACCENT_CYAN),
            );
            ui.separator();

            for (tab, label) in [
                (ActiveTab::Soundboard, "Soundboard"),
                (ActiveTab::InstantReplay, "Instant Replay (30s)"),
                (ActiveTab::AudioAec, "Audio & AEC"),
            ] {
                let selected = self.active_tab == tab;
                let btn = egui::Button::new(RichText::new(label).strong().color(if selected {
                    Color32::WHITE
                } else {
                    TEXT_MUTED
                }))
                .fill(if selected { ACCENT_INDIGO } else { BG_CARD })
                .corner_radius(CornerRadius::same(6));
                if ui.add(btn).clicked() {
                    self.active_tab = tab;
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.config.minimize_to_tray
                    && ui
                        .button("Hide to Tray")
                        .on_hover_text("Keep audio, AEC3 & hotkeys running with zero GPU usage")
                        .clicked()
                {
                    self.show_or_hide_window(ui.ctx(), false);
                }

                // Prominent STOP ALL button
                let voices = self.audio.active_voices();
                let stop_label = if voices > 0 {
                    format!("STOP ALL ({voices})")
                } else {
                    "STOP ALL".to_string()
                };
                let stop_btn =
                    egui::Button::new(RichText::new(stop_label).strong().color(Color32::WHITE))
                        .fill(if voices > 0 {
                            COLOR_RED
                        } else {
                            Color32::from_rgb(127, 29, 29)
                        })
                        .corner_radius(CornerRadius::same(6));
                if ui.add(stop_btn).clicked() {
                    self.audio.stop_all();
                }

                // Quick Mute toggle
                let muted = self.dsp_params.mic_muted;
                let mute_btn = egui::Button::new(
                    RichText::new(if muted { "MIC MUTED" } else { "Quick Mute" })
                        .strong()
                        .color(if muted {
                            Color32::WHITE
                        } else {
                            Color32::LIGHT_GRAY
                        }),
                )
                .fill(if muted { COLOR_AMBER } else { BG_CARD })
                .corner_radius(CornerRadius::same(6));
                if ui.add(mute_btn).clicked() {
                    self.toggle_quick_mute();
                }
            });
        });
    }

    fn render_status_bar(&mut self, ui: &mut Ui) {
        let health = self.audio.stream_health();
        let rt_ok = self.audio.is_rt_running();
        ui.horizontal(|ui| {
            let status_dot = |ui: &mut Ui,
                              name: &str,
                              dev_name: Option<&str>,
                              st: Option<StreamStatus>,
                              rate: u32| {
                let (color, state_txt) = match st {
                    Some(StreamStatus::Running) => (COLOR_GREEN, format!("{}k", rate / 1000)),
                    Some(StreamStatus::Recovering) => (COLOR_AMBER, "rec".to_string()),
                    Some(StreamStatus::Error) => (COLOR_RED, "err".to_string()),
                    _ => (TEXT_MUTED, "off".to_string()),
                };
                let tip = dev_name.unwrap_or("Not connected");
                ui.label(RichText::new("●").color(color).size(11.0))
                    .on_hover_text(tip);
                ui.label(
                    RichText::new(format!("{name}:{state_txt}"))
                        .size(11.5)
                        .color(TEXT_MUTED),
                )
                .on_hover_text(tip);
            };

            let rt_col = if rt_ok { COLOR_GREEN } else { COLOR_RED };
            ui.label(
                RichText::new(if rt_ok { "RT:OK" } else { "RT:ERR" })
                    .size(11.0)
                    .strong()
                    .color(rt_col),
            );
            ui.separator();

            status_dot(
                ui,
                "Mic",
                health.mic_name.as_deref(),
                health.mic_status,
                health.mic_rate,
            );
            ui.separator();
            status_dot(
                ui,
                "Loopback",
                health.loopback_name.as_deref(),
                health.loopback_status,
                health.loopback_rate,
            );
            ui.separator();
            status_dot(
                ui,
                "VB-Cable",
                health.vmic_name.as_deref(),
                health.vmic_status,
                health.vmic_rate,
            );
            ui.separator();
            status_dot(
                ui,
                "Monitor",
                health.monitor_name.as_deref(),
                health.monitor_status,
                health.monitor_rate,
            );
            ui.separator();

            let aec_col = if self.dsp_params.aec_enabled {
                ACCENT_CYAN
            } else {
                TEXT_MUTED
            };
            ui.label(
                RichText::new(if self.dsp_params.aec_enabled {
                    "AEC3 ON"
                } else {
                    "AEC3 OFF"
                })
                .size(11.5)
                .strong()
                .color(aec_col),
            );

            let rnn_col = if self.dsp_params.rnnoise_enabled {
                COLOR_GREEN
            } else {
                TEXT_MUTED
            };
            ui.label(
                RichText::new(if self.dsp_params.rnnoise_enabled {
                    "RNNoise ON"
                } else {
                    "RNNoise OFF"
                })
                .size(11.5)
                .strong()
                .color(rnn_col),
            );

            // Active toast (or stream error) on the right
            if let Some((ref msg, is_err, when)) = self.status_toast
                && when.elapsed() < Duration::from_secs(6)
            {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(msg).size(11.5).color(if is_err {
                        COLOR_AMBER
                    } else {
                        ACCENT_CYAN
                    }));
                });
            } else if let Some(ref err_msg) = health.last_error {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(err_msg).size(11.0).color(COLOR_AMBER));
                });
            }
        });
    }

    // -------------------------------------------------------------------------
    // TAB 1: SOUNDBOARD
    // -------------------------------------------------------------------------
    fn render_soundboard_tab(&mut self, ui: &mut Ui) {
        // Handle native drag-and-drop audio files
        let dropped: Vec<PathBuf> = ui.ctx().input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            self.import_audio_paths(&dropped);
        }

        let hovering_files = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
        if hovering_files {
            Frame::new()
                .fill(Color32::from_rgba_unmultiplied(56, 189, 248, 28))
                .stroke(Stroke::new(2.0, ACCENT_CYAN))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(10.0)
                .show(ui, |ui| {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            RichText::new("Drop MP3 / WAV / OGG / FLAC files here to import")
                                .strong()
                                .color(ACCENT_CYAN),
                        );
                    });
                });
            ui.add_space(6.0);
        }

        // Top controls: search + master volume + quick file-path import
        ui.horizontal(|ui| {
            ui.label("Search:");
            ui.add(
                egui::TextEdit::singleline(&mut self.search_query)
                    .hint_text("Filter clips by name, category or tag...")
                    .desired_width(240.0),
            );
            if !self.search_query.is_empty() && ui.button("✕").clicked() {
                self.search_query.clear();
            }

            ui.separator();
            ui.label("Master Vol:");
            let mut master_pct = self.config.soundboard_master_volume * 100.0;
            if ui
                .add(
                    egui::Slider::new(&mut master_pct, 0.0..=200.0)
                        .suffix("%")
                        .fixed_decimals(0),
                )
                .changed()
            {
                self.config.soundboard_master_volume = master_pct / 100.0;
                self.audio
                    .set_master_volume(self.config.soundboard_master_volume);
                self.save_config();
            }
        });

        ui.add_space(6.0);

        // Quick file-path import bar
        ui.horizontal(|ui| {
            ui.label("Import file:");
            ui.add(
                egui::TextEdit::singleline(&mut self.import_path_input)
                    .hint_text(
                        "Paste path to .mp3 / .wav / .ogg / .flac (or drag & drop anywhere)...",
                    )
                    .desired_width((ui.available_width() - 105.0).max(160.0)),
            );
            if ui.button("Import").clicked() {
                let raw = self.import_path_input.trim().trim_matches('"');
                if !raw.is_empty() {
                    let path = PathBuf::from(raw);
                    self.import_audio_paths(&[path]);
                    self.import_path_input.clear();
                }
            }
        });

        ui.add_space(6.0);

        // Category filter chips
        let categories = self.library.list_categories().unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            let all_sel = self.selected_category.is_none();
            if ui
                .selectable_label(all_sel, RichText::new("All").strong())
                .clicked()
            {
                self.selected_category = None;
            }
            for cat in categories {
                let is_sel = self.selected_category.as_deref() == Some(cat.as_str());
                if ui.selectable_label(is_sel, &cat).clicked() {
                    self.selected_category = Some(cat);
                }
            }
        });

        ui.separator();

        // Filter clips
        let filter = ClipFilter {
            query: if self.search_query.trim().is_empty() {
                None
            } else {
                Some(self.search_query.clone())
            },
            category: self.selected_category.clone(),
            tags: Vec::new(),
        };
        let clips = self.library.search_clips(&filter).unwrap_or_default();

        if clips.is_empty() {
            ui.add_space(36.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("No sound clips yet")
                        .size(18.0)
                        .strong()
                        .color(TEXT_MUTED),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Drag & drop MP3, WAV, OGG or FLAC files into this window, paste a file path above, or save a clip from Instant Replay (30s).",
                    )
                    .color(TEXT_MUTED),
                );
            });
            return;
        }

        // Responsive card grid
        let mut play_mic_id: Option<String> = None;
        let mut preview_id: Option<String> = None;
        let mut open_editor_clip: Option<SoundClip> = None;

        ScrollArea::vertical().show(ui, |ui| {
            let avail_w = ui.available_width();
            let card_min_w = 220.0_f32;
            let cols = ((avail_w / card_min_w).floor() as usize).clamp(1, 6);
            let spacing = 10.0_f32;
            let card_w =
                ((avail_w - spacing * (cols.saturating_sub(1) as f32)) / cols as f32).max(180.0);

            for row in clips.chunks(cols) {
                ui.horizontal(|ui| {
                    for clip in row {
                        let card_frame = Frame::new()
                            .fill(BG_CARD)
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(10.0);

                        card_frame.show(ui, |ui| {
                            ui.set_width(card_w - 22.0);

                            // Header: Name + Duration
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(&clip.name)
                                        .strong()
                                        .size(13.5)
                                        .color(Color32::WHITE),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            RichText::new(format_duration(clip.duration_secs))
                                                .monospace()
                                                .size(11.0)
                                                .color(TEXT_MUTED),
                                        );
                                    },
                                );
                            });

                            // Badges: Category + Hotkey
                            ui.horizontal(|ui| {
                                Frame::new()
                                    .fill(Color32::from_rgb(38, 48, 72))
                                    .corner_radius(CornerRadius::same(4))
                                    .inner_margin(egui::Margin::symmetric(5, 1))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(&clip.category)
                                                .size(10.5)
                                                .color(ACCENT_CYAN),
                                        );
                                    });
                                if let Some(ref hk) = clip.hotkey {
                                    Frame::new()
                                        .fill(Color32::from_rgb(55, 48, 107))
                                        .corner_radius(CornerRadius::same(4))
                                        .inner_margin(egui::Margin::symmetric(5, 1))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(hk)
                                                    .monospace()
                                                    .size(10.5)
                                                    .color(Color32::WHITE),
                                            );
                                        });
                                }
                            });

                            ui.add_space(4.0);

                            // Clickable mini waveform -> triggers broadcast playback
                            let (wf_rect, wf_resp) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), 34.0),
                                egui::Sense::click(),
                            );
                            paint_mini_waveform(ui, wf_rect, &clip.waveform_peaks, ACCENT_CYAN);
                            if wf_resp.clicked() {
                                play_mic_id = Some(clip.id.to_string());
                            }

                            ui.add_space(6.0);

                            // Card action buttons
                            ui.horizontal(|ui| {
                                let play_btn = egui::Button::new(
                                    RichText::new("▶ Play").strong().color(Color32::WHITE),
                                )
                                .fill(ACCENT_INDIGO)
                                .corner_radius(CornerRadius::same(5));
                                if ui.add(play_btn).clicked() {
                                    play_mic_id = Some(clip.id.to_string());
                                }
                                if ui
                                    .button("Preview")
                                    .on_hover_text("Play locally to monitor only (not Discord)")
                                    .clicked()
                                {
                                    preview_id = Some(clip.id.to_string());
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.button("Edit").clicked() {
                                            open_editor_clip = Some(clip.clone());
                                        }
                                    },
                                );
                            });
                        });
                    }
                });
                ui.add_space(6.0);
            }
        });

        if let Some(id) = play_mic_id {
            self.play_clip_by_id_str(&id, true, self.config.monitor_enabled);
        }
        if let Some(id) = preview_id {
            self.play_clip_by_id_str(&id, false, true);
        }
        if let Some(clip) = open_editor_clip {
            self.clip_editor = Some(ClipEditorState {
                clip_id_str: clip.id.to_string(),
                name: clip.name,
                category: clip.category,
                tags_csv: clip.tags.join(", "),
                volume: clip.volume,
                normalize: clip.normalize,
                hotkey_input: clip.hotkey.unwrap_or_default(),
                hotkey_error: None,
            });
        }
    }

    fn render_clip_editor_modal(&mut self, ctx: &egui::Context) {
        let Some(mut editor) = self.clip_editor.take() else {
            return;
        };

        let mut keep_open = true;
        let mut save_requested = false;
        let mut delete_requested = false;
        let mut preview_requested = false;

        egui::Window::new("Edit Sound Clip")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(400.0, 310.0))
            .open(&mut keep_open)
            .show(ctx, |ui| {
                egui::Grid::new("clip_editor_grid")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("Name:");
                        ui.text_edit_singleline(&mut editor.name);
                        ui.end_row();

                        ui.label("Category:");
                        ui.text_edit_singleline(&mut editor.category);
                        ui.end_row();

                        ui.label("Tags (comma):");
                        ui.text_edit_singleline(&mut editor.tags_csv);
                        ui.end_row();

                        ui.label("Volume:");
                        let mut pct = editor.volume * 100.0;
                        if ui
                            .add(
                                egui::Slider::new(&mut pct, 0.0..=200.0)
                                    .suffix("%")
                                    .fixed_decimals(0),
                            )
                            .changed()
                        {
                            editor.volume = pct / 100.0;
                        }
                        ui.end_row();

                        ui.label("Loudness Norm:");
                        ui.checkbox(&mut editor.normalize, "Normalize to -16 LUFS");
                        ui.end_row();

                        ui.label("Global Hotkey:");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut editor.hotkey_input)
                                    .hint_text("e.g. Ctrl+Alt+1 (leave blank for none)")
                                    .desired_width(190.0),
                            );
                            if ui.button("Clear").clicked() {
                                editor.hotkey_input.clear();
                                editor.hotkey_error = None;
                            }
                        });
                        ui.end_row();
                    });

                if let Some(ref err) = editor.hotkey_error {
                    ui.label(RichText::new(err).color(COLOR_RED).size(11.5));
                }

                ui.add_space(12.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Preview Locally").clicked() {
                        preview_requested = true;
                    }
                    let del_btn =
                        egui::Button::new(RichText::new("Delete Clip").color(Color32::WHITE))
                            .fill(Color32::from_rgb(153, 27, 27));
                    if ui.add(del_btn).clicked() {
                        delete_requested = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let save_btn = egui::Button::new(
                            RichText::new("Save Changes").strong().color(Color32::WHITE),
                        )
                        .fill(ACCENT_INDIGO);
                        if ui.add(save_btn).clicked() {
                            save_requested = true;
                        }
                    });
                });
            });

        if preview_requested {
            self.play_clip_by_id_str(&editor.clip_id_str, false, true);
        }

        if delete_requested {
            if let Ok(clips) = self.library.list_clips()
                && let Some(target) = clips
                    .into_iter()
                    .find(|c| c.id.to_string() == editor.clip_id_str)
            {
                let _ = self.library.remove_clip(target.id);
                self.audio.invalidate_clip_cache(&editor.clip_id_str);
                self.sync_all_hotkeys();
                self.set_toast(format!("Deleted clip '{}'", target.name), false);
            }
            return;
        }

        if save_requested {
            let trimmed_hk = editor.hotkey_input.trim();
            let parsed_hk = if trimmed_hk.is_empty() {
                Ok(None)
            } else {
                parse_hotkey_binding(trimmed_hk).map(Some)
            };

            match parsed_hk {
                Ok(canonical_hk) => {
                    if let Ok(clips) = self.library.list_clips()
                        && let Some(target) = clips
                            .into_iter()
                            .find(|c| c.id.to_string() == editor.clip_id_str)
                    {
                        let tags: Vec<String> = editor
                            .tags_csv
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        let update = ClipUpdate {
                            name: Some(editor.name.clone()),
                            category: Some(editor.category.clone()),
                            tags: Some(tags),
                            volume: Some(editor.volume),
                            normalize: Some(editor.normalize),
                            hotkey: Some(canonical_hk),
                        };
                        match self.library.update_clip(target.id, update) {
                            Ok(updated) => {
                                self.audio.invalidate_clip_cache(&editor.clip_id_str);
                                self.sync_all_hotkeys();
                                self.set_toast(format!("Updated '{}'", updated.name), false);
                                keep_open = false;
                            }
                            Err(err) => {
                                editor.hotkey_error = Some(format!("Save failed: {err}"));
                            }
                        }
                    }
                }
                Err(err) => {
                    editor.hotkey_error = Some(err.to_string());
                }
            }
        }

        if keep_open {
            self.clip_editor = Some(editor);
        }
    }

    // -------------------------------------------------------------------------
    // TAB 2: INSTANT REPLAY (30s)
    // -------------------------------------------------------------------------
    fn render_instant_replay_tab(&mut self, ui: &mut Ui) {
        let avail_secs = self.audio.replay().available_secs();
        let fill_frac = (avail_secs / REPLAY_DURATION_SECS as f32).clamp(0.0, 1.0);

        Frame::new()
            .fill(BG_PANEL)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let cap_label = match &self.config.instant_replay_hotkey {
                        Some(hk) => format!("Capture Last 30s ({hk})"),
                        None => "Capture Last 30s".to_string(),
                    };
                    let cap_btn = egui::Button::new(
                        RichText::new(cap_label)
                            .strong()
                            .size(14.0)
                            .color(Color32::WHITE),
                    )
                    .fill(ACCENT_INDIGO)
                    .corner_radius(CornerRadius::same(6));
                    if ui.add(cap_btn).clicked() {
                        self.capture_instant_replay();
                    }

                    if ui.button("Clear Live Buffer").clicked() {
                        self.audio.replay_mut().clear();
                        self.set_toast("Cleared live Instant Replay ring buffer", false);
                    }

                    ui.separator();
                    ui.label("Track Mode:");
                    for (mode, label) in [
                        (ConfigReplayTrackMode::DesktopOnly, "Altavoces (Speakers)"),
                        (ConfigReplayTrackMode::MicOnly, "Micro (Clean Mic)"),
                        (ConfigReplayTrackMode::Mix, "Mezcla (Mix)"),
                    ] {
                        if ui
                            .selectable_value(&mut self.config.replay_track_mode, mode, label)
                            .changed()
                        {
                            self.save_config();
                        }
                    }
                });

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Rolling Buffer: {avail_secs:.1} s / {:.1} s",
                            REPLAY_DURATION_SECS as f32
                        ))
                        .monospace()
                        .color(ACCENT_CYAN),
                    );
                    ui.add(
                        egui::ProgressBar::new(fill_frac)
                            .desired_width(ui.available_width().max(120.0))
                            .show_percentage(),
                    );
                });
            });

        ui.add_space(12.0);

        let snapshot_meta = self
            .replay_snapshot
            .as_ref()
            .map(|s| (s.duration_secs(), s.mode()));

        if let Some((duration, snap_mode)) = snapshot_meta {
            let mode_label = match snap_mode {
                DspReplayTrackMode::SpeakerReference => "Altavoces (Speaker Reference)",
                DspReplayTrackMode::CleanMic => "Micro (Clean Mic)",
                DspReplayTrackMode::Mix => "Mezcla (Speakers + Clean Mic)",
            };

            let mut preview_trim_clicked = false;
            let mut save_to_sb_clicked = false;
            let mut stop_preview_clicked = false;

            Frame::new()
                .fill(BG_PANEL)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(12.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("Captured Snapshot — {mode_label}"))
                                .strong()
                                .size(14.0),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let trim_dur = (self.replay_trim_end - self.replay_trim_start).max(0.0);
                            ui.label(
                                RichText::new(format!(
                                    "Selection: {:.2}s .. {:.2}s  (Trimmed: {:.2}s)",
                                    self.replay_trim_start, self.replay_trim_end, trim_dur
                                ))
                                .monospace()
                                .color(ACCENT_CYAN),
                            );
                        });
                    });

                    ui.add_space(6.0);

                    paint_replay_waveform_trimmer(
                        ui,
                        &self.replay_peaks,
                        duration,
                        &mut self.replay_trim_start,
                        &mut self.replay_trim_end,
                        &mut self.replay_drag_target,
                    );

                    ui.add_space(8.0);

                    // Fine-tune numeric controls + preview playback
                    ui.horizontal(|ui| {
                        ui.label("Start (s):");
                        ui.add(
                            egui::DragValue::new(&mut self.replay_trim_start)
                                .speed(0.05)
                                .range(0.0..=(self.replay_trim_end - 0.05).max(0.0))
                                .fixed_decimals(2),
                        );
                        ui.label("End (s):");
                        ui.add(
                            egui::DragValue::new(&mut self.replay_trim_end)
                                .speed(0.05)
                                .range((self.replay_trim_start + 0.05).min(duration)..=duration)
                                .fixed_decimals(2),
                        );

                        ui.separator();
                        if ui
                            .button("▶ Preview Trim")
                            .on_hover_text(
                                "Audition trimmed selection locally (not sent to Discord)",
                            )
                            .clicked()
                        {
                            preview_trim_clicked = true;
                        }
                        if ui.button("■ Stop Preview").clicked() {
                            stop_preview_clicked = true;
                        }
                    });

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(6.0);

                    // 1-click Save to Soundboard row
                    ui.horizontal(|ui| {
                        ui.label("Clip Name:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.replay_clip_name)
                                .desired_width(180.0),
                        );
                        ui.label("Category:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.replay_clip_category)
                                .desired_width(110.0),
                        );
                        ui.checkbox(&mut self.replay_normalize, "Normalize to -16 LUFS")
                            .on_hover_text(
                                "Applied consistently to both Preview Trim and saved Soundboard clip",
                            );

                        let save_btn = egui::Button::new(
                            RichText::new("Save to Soundboard")
                                .strong()
                                .color(Color32::BLACK),
                        )
                        .fill(COLOR_GREEN)
                        .corner_radius(CornerRadius::same(6));
                        if ui.add(save_btn).clicked() {
                            save_to_sb_clicked = true;
                        }
                    });
                });

            if stop_preview_clicked {
                self.audio.stop_all();
            }

            if preview_trim_clicked {
                let trim_res = self
                    .replay_snapshot
                    .as_ref()
                    .map(|s| s.trim(self.replay_trim_start, self.replay_trim_end));
                if let Some(res) = trim_res {
                    match res {
                        Ok(trimmed) => {
                            let norm_gain = if self.replay_normalize {
                                analyze_loudness(trimmed.samples(), INTERNAL_SAMPLE_RATE)
                                    .normalization_gain
                            } else {
                                1.0
                            };
                            self.audio
                                .preview_samples_with_gain(trimmed.samples().to_vec(), norm_gain);
                        }
                        Err(err) => {
                            self.set_toast(format!("Invalid trim range: {err}"), true);
                        }
                    }
                }
            }

            if save_to_sb_clicked {
                self.save_replay_trim_to_soundboard();
            }
        } else {
            ui.add_space(28.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("Click \"Capture Last 30s\" to freeze the rolling buffer")
                        .size(16.0)
                        .strong()
                        .color(TEXT_MUTED),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Live recording continues uninterrupted in the background while you trim, preview, and export clips to your Soundboard.",
                    )
                    .color(TEXT_MUTED),
                );
            });
        }
    }

    // -------------------------------------------------------------------------
    // TAB 3: AUDIO & AEC
    // -------------------------------------------------------------------------
    fn render_audio_aec_tab(&mut self, ui: &mut Ui) {
        ScrollArea::vertical().show(ui, |ui| {
            // 1. Prominent VB-Cable missing notice (if not detected)
            if self.audio.inventory().detected_vb_cable.is_none() {
                Frame::new()
                    .fill(Color32::from_rgb(56, 36, 16))
                    .stroke(Stroke::new(1.5, COLOR_AMBER))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(12.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("VB-Audio Virtual Cable not detected")
                                    .strong()
                                    .size(14.0)
                                    .color(COLOR_AMBER),
                            );
                            ui.hyperlink_to("Download VB-Cable (vb-audio.com/Cable)", VB_CABLE_URL);
                        });
                        ui.add_space(4.0);
                        ui.label(
                            "To route your clean AEC3 microphone + Soundboard into Discord: (1) Install VB-Cable and restart audio/PC; (2) Click 'Refresh Devices' below and select 'CABLE Input (VB-Audio Virtual Cable)' as Virtual Mic Output; (3) In Discord Voice & Video, set Input Device = 'CABLE Output (VB-Audio Virtual Cable)', Output Device = your speakers/headphones, and disable Discord Echo Cancellation, Krisp / Noise Suppression, and Automatic Gain Control.",
                        );
                    });
                ui.add_space(10.0);
            }

            // 1b. Warning if Windows currently has VB-Cable set as the OS Default Mic or Speakers
            let (def_cap_vb, def_ren_vb) = self.audio.is_windows_default_vb_cable();
            if def_cap_vb || def_ren_vb {
                let affected = match (def_cap_vb, def_ren_vb) {
                    (true, true) => "Default Playback and Default Recording devices",
                    (true, false) => "Default Recording device (microphone)",
                    (false, true) => "Default Playback device (speakers)",
                    (false, false) => "",
                };
                Frame::new()
                    .fill(Color32::from_rgb(56, 36, 16))
                    .stroke(Stroke::new(1.5, COLOR_AMBER))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(12.0)
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!(
                                "Windows {affected} currently set to VB-Cable"
                            ))
                            .strong()
                            .size(13.5)
                            .color(COLOR_AMBER),
                        );
                        ui.add_space(3.0);
                        ui.label(
                            "DidacPanel automatically avoids VB-Cable for your Physical Mic, Reference Speakers, and Local Monitor, but Windows desktop audio may be muted or routed into VB-Cable. Open Windows Sound Settings (Win+R → mmsys.cpl) and set your normal speakers/headphones and physical microphone back as the Default Device.",
                        );
                    });
                ui.add_space(10.0);
            }

            // 2. Real-time VU Meters
            Frame::new()
                .fill(BG_PANEL)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(12.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Real-Time VU Meters").strong().size(14.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let gr = self.meters.limiter_gr_db;
                            let gr_color = if gr < -0.5 { COLOR_AMBER } else { TEXT_MUTED };
                            ui.label(
                                RichText::new(format!(
                                    "Voices: {} | Limiter GR: {:.1} dB | VAD: {:.0}% | Gate: {}",
                                    self.meters.active_voices,
                                    gr,
                                    self.meters.rnnoise_vad * 100.0,
                                    if self.meters.gate_gain > 0.5 {
                                        "OPEN"
                                    } else {
                                        "CLOSED"
                                    }
                                ))
                                .monospace()
                                .size(11.5)
                                .color(gr_color),
                            );
                        });
                    });
                    ui.add_space(6.0);
                    paint_vu_meter(ui, "Raw Mic (Pre-DSP)", self.meters.raw_mic, self.peak_hold.raw_mic);
                    paint_vu_meter(ui, "Clean Mic (Post-DSP)", self.meters.clean_mic, self.peak_hold.clean_mic);
                    paint_vu_meter(ui, "Speaker Reference", self.meters.reference, self.peak_hold.reference);
                    paint_vu_meter(
                        ui,
                        "Virtual Mic Output",
                        self.meters.virtual_mic_out,
                        self.peak_hold.virtual_mic,
                    );
                });

            ui.add_space(10.0);

            // 3. Audio Devices Routing
            let inventory = self.audio.inventory().clone();
            let mut apply_devices = false;
            let mut refresh_devices = false;

            Frame::new()
                .fill(BG_PANEL)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(12.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Audio Devices & Routing").strong().size(14.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Refresh Devices").clicked() {
                                refresh_devices = true;
                            }
                        });
                    });
                    ui.add_space(6.0);

                    egui::Grid::new("device_routing_grid")
                        .num_columns(2)
                        .spacing([14.0, 8.0])
                        .show(ui, |ui| {
                            // Physical Mic
                            ui.label("Physical Microphone:");
                            let mic_label = device_display_label(
                                self.config.mic_device.as_deref(),
                                &inventory.capture_devices,
                                "System Default Mic",
                            );
                            egui::ComboBox::from_id_salt("combo_mic")
                                .width(380.0)
                                .selected_text(mic_label)
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_value(&mut self.config.mic_device, None, "System Default Mic")
                                        .changed()
                                    {
                                        apply_devices = true;
                                    }
                                    for dev in &inventory.capture_devices {
                                        let lbl = format_device_option(dev);
                                        if ui
                                            .selectable_value(
                                                &mut self.config.mic_device,
                                                Some(dev.id.clone()),
                                                lbl,
                                            )
                                            .changed()
                                        {
                                            apply_devices = true;
                                        }
                                    }
                                });
                            ui.end_row();

                            // Reference Speakers Loopback
                            ui.label("Reference Speakers (Loopback):");
                            let lb_label = device_display_label(
                                self.config.loopback_device.as_deref(),
                                &inventory.render_devices,
                                "System Default Speakers",
                            );
                            egui::ComboBox::from_id_salt("combo_loopback")
                                .width(380.0)
                                .selected_text(lb_label)
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_value(
                                            &mut self.config.loopback_device,
                                            None,
                                            "System Default Speakers",
                                        )
                                        .changed()
                                    {
                                        apply_devices = true;
                                    }
                                    for dev in &inventory.render_devices {
                                        let lbl = format_device_option(dev);
                                        if ui
                                            .selectable_value(
                                                &mut self.config.loopback_device,
                                                Some(dev.id.clone()),
                                                lbl,
                                            )
                                            .changed()
                                        {
                                            apply_devices = true;
                                        }
                                    }
                                });
                            ui.end_row();

                            // Virtual Mic Output (VB-Cable)
                            ui.label("Virtual Mic Output (VB-Cable):");
                            let vmic_label = device_display_label(
                                self.config.virtual_mic_device.as_deref(),
                                &inventory.render_devices,
                                "None (VB-Cable Disabled)",
                            );
                            egui::ComboBox::from_id_salt("combo_vmic")
                                .width(380.0)
                                .selected_text(vmic_label)
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_value(
                                            &mut self.config.virtual_mic_device,
                                            None,
                                            "None (Disabled)",
                                        )
                                        .changed()
                                    {
                                        apply_devices = true;
                                    }
                                    for dev in &inventory.render_devices {
                                        let lbl = format_device_option(dev);
                                        if ui
                                            .selectable_value(
                                                &mut self.config.virtual_mic_device,
                                                Some(dev.id.clone()),
                                                lbl,
                                            )
                                            .changed()
                                        {
                                            apply_devices = true;
                                        }
                                    }
                                });
                            ui.end_row();

                            // Optional Local Monitor Output
                            ui.label("Local Monitor Output:");
                            let mon_label = device_display_label(
                                self.config.monitor_device.as_deref(),
                                &inventory.render_devices,
                                "System Default Speakers",
                            );
                            egui::ComboBox::from_id_salt("combo_monitor")
                                .width(380.0)
                                .selected_text(mon_label)
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_value(
                                            &mut self.config.monitor_device,
                                            None,
                                            "System Default Speakers",
                                        )
                                        .changed()
                                    {
                                        apply_devices = true;
                                    }
                                    for dev in &inventory.render_devices {
                                        let lbl = format_device_option(dev);
                                        if ui
                                            .selectable_value(
                                                &mut self.config.monitor_device,
                                                Some(dev.id.clone()),
                                                lbl,
                                            )
                                            .changed()
                                        {
                                            apply_devices = true;
                                        }
                                    }
                                });
                            ui.end_row();

                            ui.label("Local Monitor Sidetone:");
                            ui.horizontal(|ui| {
                                if ui
                                    .checkbox(
                                        &mut self.config.monitor_enabled,
                                        "Hear soundboard clips locally",
                                    )
                                    .changed()
                                {
                                    self.sync_dsp_from_config();
                                }
                                let mut mon_pct = self.config.monitor_volume * 100.0;
                                if ui
                                    .add(
                                        egui::Slider::new(&mut mon_pct, 0.0..=150.0)
                                            .suffix("%")
                                            .fixed_decimals(0),
                                    )
                                    .changed()
                                {
                                    self.config.monitor_volume = mon_pct / 100.0;
                                    self.sync_dsp_from_config();
                                }
                            });
                            ui.end_row();
                        });
                });

            if refresh_devices {
                let res = self
                    .audio
                    .refresh_devices()
                    .map(|inv| (inv.capture_devices.len(), inv.render_devices.len()));
                match res {
                    Ok((mics, outs)) => {
                        self.set_toast(
                            format!("Refreshed: {mics} mic(s), {outs} output(s)"),
                            false,
                        );
                    }
                    Err(err) => self.set_toast(format!("Refresh failed: {err}"), true),
                }
            }

            if apply_devices {
                let sel = AudioDeviceSelection {
                    mic_device_id: self.config.mic_device.clone(),
                    loopback_device_id: self.config.loopback_device.clone(),
                    virtual_mic_device_id: self.config.virtual_mic_device.clone(),
                    monitor_device_id: self.config.monitor_device.clone(),
                    monitor_enabled: self.config.monitor_enabled,
                };
                self.audio.apply_device_selection(sel);
                self.save_config();
                self.set_toast("Applied audio device routing", false);
            }

            ui.add_space(10.0);

            // 4. DSP Pipeline Controls (AEC3, RNNoise, Noise Gate, Gains)
            let mut dsp_changed = false;

            Frame::new()
                .fill(BG_PANEL)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(12.0)
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("Real-Time Microphone DSP (WebRTC AEC3 + RNNoise)")
                            .strong()
                            .size(14.0),
                    );
                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        if ui
                            .checkbox(&mut self.config.aec3_enabled, "WebRTC AEC3 Echo Cancellation")
                            .changed()
                        {
                            dsp_changed = true;
                        }
                        ui.separator();
                        ui.label("Intensity:");
                        let mut intensity = float_to_aec_intensity(self.config.aec3_intensity);
                        for (preset, lbl) in [
                            (AecIntensity::Low, "Low"),
                            (AecIntensity::Medium, "Medium"),
                            (AecIntensity::High, "High"),
                        ] {
                            if ui.selectable_value(&mut intensity, preset, lbl).changed() {
                                self.config.aec3_intensity = aec_intensity_to_float(intensity);
                                dsp_changed = true;
                            }
                        }
                        ui.separator();
                        if ui.button("Reset AEC").clicked() {
                            self.audio.reset_aec();
                            self.set_toast("Reset WebRTC AEC3 adaptive filter", false);
                        }
                    });

                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        if ui
                            .checkbox(&mut self.config.rnnoise_enabled, "RNNoise Neural Denoiser")
                            .changed()
                        {
                            dsp_changed = true;
                        }
                        ui.separator();
                        if ui
                            .checkbox(&mut self.config.noise_gate_enabled, "Noise Gate")
                            .changed()
                        {
                            dsp_changed = true;
                        }
                        if ui
                            .add_enabled(
                                self.config.noise_gate_enabled,
                                egui::Slider::new(&mut self.config.noise_gate_threshold_db, -75.0..=-15.0)
                                    .text("Threshold (dB)")
                                    .fixed_decimals(1),
                            )
                            .changed()
                        {
                            dsp_changed = true;
                        }
                    });

                    ui.add_space(6.0);

                    egui::Grid::new("dsp_sliders_grid")
                        .num_columns(2)
                        .spacing([14.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Input Gain (dB):");
                            if ui
                                .add(
                                    egui::Slider::new(&mut self.config.input_gain_db, -24.0..=24.0)
                                        .suffix(" dB")
                                        .fixed_decimals(1),
                                )
                                .changed()
                            {
                                dsp_changed = true;
                            }
                            ui.end_row();

                            ui.label("Output Gain (dB):");
                            if ui
                                .add(
                                    egui::Slider::new(&mut self.config.output_gain_db, -24.0..=24.0)
                                        .suffix(" dB")
                                        .fixed_decimals(1),
                                )
                                .changed()
                            {
                                dsp_changed = true;
                            }
                            ui.end_row();

                            ui.label("AEC Delay Hint (ms):");
                            if ui
                                .add(
                                    egui::Slider::new(&mut self.dsp_params.aec_delay_ms, 0..=250)
                                        .suffix(" ms"),
                                )
                                .changed()
                            {
                                dsp_changed = true;
                            }
                            ui.end_row();
                        });
                });

            if dsp_changed {
                self.sync_dsp_from_config();
            }

            ui.add_space(10.0);

            // 5. 5-Second A/B Calibration Test
            Frame::new()
                .fill(BG_PANEL)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(12.0)
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("5-Second A/B Microphone Calibration Test")
                            .strong()
                            .size(14.0),
                    );
                    ui.label(
                        RichText::new(
                            "Play audio on your speakers while speaking to verify AEC3 + RNNoise locally via your monitor without transmitting to Discord.",
                        )
                        .size(11.5)
                        .color(TEXT_MUTED),
                    );
                    ui.add_space(6.0);

                    let recording = self.audio.is_ab_recording();
                    let recorded_secs = self.audio.ab_test().recorded_secs();
                    let progress = (recorded_secs / AB_TEST_DURATION_SECS as f32).clamp(0.0, 1.0);
                    let has_take = !self.audio.ab_test().raw_samples().is_empty() && !recording;

                    ui.horizontal(|ui| {
                        if recording {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Stop Recording").color(Color32::WHITE),
                                    )
                                    .fill(COLOR_RED),
                                )
                                .clicked()
                            {
                                self.audio.stop_ab_test();
                            }
                        } else if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Record 5s A/B Test")
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .fill(ACCENT_INDIGO),
                            )
                            .clicked()
                        {
                            self.audio.start_ab_test();
                            self.set_toast("Recording 5s A/B mic comparison...", false);
                        }

                        ui.add(
                            egui::ProgressBar::new(progress)
                                .text(format!("{recorded_secs:.1}s / {AB_TEST_DURATION_SECS}.0s"))
                                .desired_width(180.0),
                        );

                        ui.separator();

                        if ui
                            .add_enabled(has_take, egui::Button::new("▶ Play Raw"))
                            .on_hover_text("Play raw unprocessed mic audio locally")
                            .clicked()
                        {
                            let raw = self.audio.ab_test().raw_samples().to_vec();
                            let gain = if self.ab_normalize_playback {
                                analyze_loudness(&raw, INTERNAL_SAMPLE_RATE).normalization_gain
                            } else {
                                1.0
                            };
                            self.audio.preview_samples_with_gain(raw, gain);
                        }
                        if ui
                            .add_enabled(has_take, egui::Button::new("▶ Play Clean"))
                            .on_hover_text(
                                "Play AEC3 + RNNoise processed mic audio locally (using the exact same gain as Raw)",
                            )
                            .clicked()
                        {
                            let gain = if self.ab_normalize_playback {
                                analyze_loudness(
                                    self.audio.ab_test().raw_samples(),
                                    INTERNAL_SAMPLE_RATE,
                                )
                                .normalization_gain
                            } else {
                                1.0
                            };
                            let clean = self.audio.ab_test().clean_samples().to_vec();
                            self.audio.preview_samples_with_gain(clean, gain);
                        }
                    });

                    ui.add_space(4.0);
                    ui.checkbox(
                        &mut self.ab_normalize_playback,
                        "Match Soundboard volume (-16 LUFS)",
                    )
                    .on_hover_text(
                        "Computes one shared loudness gain from Raw and applies it identically to both Raw and Clean for a fair A/B comparison at Soundboard level",
                    );
                });

            ui.add_space(10.0);

            // 6. System Tray & Global Hotkeys
            Frame::new()
                .fill(BG_PANEL)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(12.0)
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("General & Global Hotkeys")
                            .strong()
                            .size(14.0),
                    );
                    ui.add_space(6.0);

                    if ui
                        .checkbox(
                            &mut self.config.minimize_to_tray,
                            "Minimize to System Tray on Close (keeps audio & hotkeys active with 0% GPU)",
                        )
                        .changed()
                    {
                        self.save_config();
                    }

                    ui.add_space(6.0);

                    let mut apply_hotkeys = false;
                    egui::Grid::new("global_hotkeys_grid")
                        .num_columns(3)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Stop All Sounds:");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.stop_all_hk_draft)
                                    .hint_text("e.g. Ctrl+Alt+0")
                                    .desired_width(180.0),
                            );
                            if ui.button("Clear##stop").clicked() {
                                self.stop_all_hk_draft.clear();
                                apply_hotkeys = true;
                            }
                            ui.end_row();

                            ui.label("Capture Instant Replay (30s):");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.replay_hk_draft)
                                    .hint_text("e.g. Ctrl+Alt+R")
                                    .desired_width(180.0),
                            );
                            if ui.button("Clear##replay").clicked() {
                                self.replay_hk_draft.clear();
                                apply_hotkeys = true;
                            }
                            ui.end_row();

                            ui.label("Quick Mute Mic:");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.mute_hk_draft)
                                    .hint_text("e.g. Ctrl+Alt+M")
                                    .desired_width(180.0),
                            );
                            if ui.button("Clear##mute").clicked() {
                                self.mute_hk_draft.clear();
                                apply_hotkeys = true;
                            }
                            ui.end_row();
                        });

                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Apply Global Hotkeys").clicked() {
                            apply_hotkeys = true;
                        }
                        if let Some(ref err) = self.hotkey_status_error {
                            ui.label(RichText::new(err).color(COLOR_RED).size(11.5));
                        }
                    });

                    if apply_hotkeys {
                        let parse_opt = |s: &str| -> Result<Option<String>, String> {
                            let t = s.trim();
                            if t.is_empty() {
                                Ok(None)
                            } else {
                                parse_hotkey_binding(t).map(Some).map_err(|e| e.to_string())
                            }
                        };
                        match (
                            parse_opt(&self.stop_all_hk_draft),
                            parse_opt(&self.replay_hk_draft),
                            parse_opt(&self.mute_hk_draft),
                        ) {
                            (Ok(s_hk), Ok(r_hk), Ok(m_hk)) => {
                                self.config.stop_all_hotkey = s_hk.clone();
                                self.config.instant_replay_hotkey = r_hk.clone();
                                self.config.quick_mute_hotkey = m_hk.clone();
                                self.stop_all_hk_draft = s_hk.unwrap_or_default();
                                self.replay_hk_draft = r_hk.unwrap_or_default();
                                self.mute_hk_draft = m_hk.unwrap_or_default();
                                self.hotkey_status_error = None;
                                self.sync_all_hotkeys();
                                self.save_config();
                                self.set_toast("Updated global hotkeys", false);
                            }
                            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                                self.hotkey_status_error = Some(e);
                            }
                        }
                    }
                });
        });
    }
}

impl eframe::App for DidacPanelApp {
    /// Background logic tick — executes before `ui()` AND while hidden in the system tray!
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 1. Intercept OS window close when minimize-to-tray is active.
        if !self.quitting && ctx.input(|i| i.viewport().close_requested()) {
            if self.config.minimize_to_tray && self.tray.is_some() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                self.show_or_hide_window(ctx, false);
            } else {
                self.initiate_quit(ctx);
            }
        }

        // 2. Maintain RT audio controller (reclaim retired clips/IO, drain replay & A/B, poll hotplug).
        let _audio_events = self.audio.poll_and_maintain();

        // 3. Poll and dispatch system-wide global hotkeys.
        let hk_actions = match self.hotkeys {
            Some(ref hk) => hk.poll_events(),
            None => Vec::new(),
        };
        for action in hk_actions {
            match action {
                HotkeyAction::PlayClip(id_str) => {
                    self.play_clip_by_id_str(&id_str, true, self.config.monitor_enabled);
                }
                HotkeyAction::StopAll => {
                    self.audio.stop_all();
                }
                HotkeyAction::SaveInstantReplay => {
                    self.capture_instant_replay();
                }
                HotkeyAction::ToggleMute => {
                    self.toggle_quick_mute();
                }
            }
        }

        // 4. Poll and dispatch system tray events.
        let tray_cmds = match self.tray {
            Some(ref tray) => tray.poll_events(),
            None => Vec::new(),
        };
        for cmd in tray_cmds {
            match cmd {
                TrayCommand::ToggleWindow => {
                    let next_vis = !self.window_visible;
                    self.show_or_hide_window(ctx, next_vis);
                }
                TrayCommand::ToggleMute => self.toggle_quick_mute(),
                TrayCommand::CaptureReplay => self.capture_instant_replay(),
                TrayCommand::StopAll => self.audio.stop_all(),
                TrayCommand::Quit => self.initiate_quit(ctx),
            }
        }

        // 5. Update VU meters when visible and schedule efficient repaint cadence.
        if self.window_visible {
            let now = Instant::now();
            let dt = now
                .saturating_duration_since(self.last_meter_tick)
                .as_secs_f32();
            self.last_meter_tick = now;
            self.meters = self.audio.meter_snapshot();
            self.peak_hold.update(&self.meters, dt);
            ctx.request_repaint_after(Duration::from_millis(40)); // ~25 Hz smooth meters
        } else {
            ctx.request_repaint_after(Duration::from_millis(200)); // ~5 Hz low-power tray poll
        }
    }

    /// Main UI layout rendered via `eframe 0.38.1` (`glow` backend).
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        egui::Panel::top("top_nav_bar")
            .frame(
                Frame::new()
                    .fill(BG_PANEL)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .inner_margin(egui::Margin::symmetric(12, 8)),
            )
            .show(ui, |ui| {
                self.render_top_bar(ui);
            });

        egui::Panel::bottom("bottom_status_bar")
            .frame(
                Frame::new()
                    .fill(BG_PANEL)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .inner_margin(egui::Margin::symmetric(12, 5)),
            )
            .show(ui, |ui| {
                self.render_status_bar(ui);
            });

        egui::CentralPanel::default()
            .frame(Frame::new().fill(crate::theme::BG_BASE).inner_margin(12.0))
            .show(ui, |ui| match self.active_tab {
                ActiveTab::Soundboard => self.render_soundboard_tab(ui),
                ActiveTab::InstantReplay => self.render_instant_replay_tab(ui),
                ActiveTab::AudioAec => self.render_audio_aec_tab(ui),
            });

        self.render_clip_editor_modal(ui.ctx());
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_config();
        if let Some(ref mut hk) = self.hotkeys {
            hk.clear();
        }
        self.audio.shutdown();
    }
}

fn float_to_aec_intensity(v: f32) -> AecIntensity {
    if v <= 0.4 {
        AecIntensity::Low
    } else if v <= 1.4 {
        AecIntensity::Medium
    } else {
        AecIntensity::High
    }
}

fn aec_intensity_to_float(i: AecIntensity) -> f32 {
    match i {
        AecIntensity::Low => 0.0,
        AecIntensity::Medium => 1.0,
        AecIntensity::High => 2.0,
    }
}

fn config_to_dsp_params(cfg: &AppConfig) -> DspParams {
    DspParams {
        aec_enabled: cfg.aec3_enabled,
        aec_intensity: float_to_aec_intensity(cfg.aec3_intensity),
        rnnoise_enabled: cfg.rnnoise_enabled,
        noise_gate_enabled: cfg.noise_gate_enabled,
        noise_gate_threshold_db: cfg.noise_gate_threshold_db,
        input_gain_db: cfg.input_gain_db,
        output_gain_db: cfg.output_gain_db,
        ..DspParams::default()
    }
}

fn config_to_dsp_replay_mode(mode: ConfigReplayTrackMode) -> DspReplayTrackMode {
    match mode {
        ConfigReplayTrackMode::Mix => DspReplayTrackMode::Mix,
        ConfigReplayTrackMode::DesktopOnly => DspReplayTrackMode::SpeakerReference,
        ConfigReplayTrackMode::MicOnly => DspReplayTrackMode::CleanMic,
    }
}

fn device_display_label(
    selected_id: Option<&str>,
    devices: &[platform::AudioDeviceInfo],
    default_label: &str,
) -> String {
    let Some(sel) = selected_id else {
        return default_label.to_string();
    };
    if let Some(dev) = devices
        .iter()
        .find(|d| d.id == sel || d.name.eq_ignore_ascii_case(sel))
    {
        format_device_option(dev)
    } else {
        format!("{sel} (disconnected)")
    }
}

fn format_device_option(dev: &platform::AudioDeviceInfo) -> String {
    let mut tags = String::new();
    if dev.is_default {
        tags.push_str(" [Default]");
    }
    if dev.is_virtual_cable {
        tags.push_str(" [VB-Cable]");
    }
    format!(
        "{}{} ({} Hz, {} ch)",
        dev.name, tags, dev.sample_rate, dev.channels
    )
}

fn format_duration(secs: f32) -> String {
    let total = secs.max(0.0);
    let mins = (total / 60.0).floor() as u32;
    let rem = total - (mins as f32 * 60.0);
    if mins > 0 {
        format!("{mins}:{rem:04.1}")
    } else {
        format!("{rem:.1}s")
    }
}
