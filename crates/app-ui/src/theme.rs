//! Modern dark studio visual theme and custom-painted audio widgets (VU meters,
//! mini clip waveforms, and interactive draggable Instant Replay waveform trimmer).

use dsp_core::ChannelMeter;
use egui::{Color32, CornerRadius, CursorIcon, Pos2, Rect, Sense, Stroke, Ui, Vec2, Visuals};

// Studio dark palette
pub const BG_BASE: Color32 = Color32::from_rgb(15, 18, 25);
pub const BG_PANEL: Color32 = Color32::from_rgb(22, 26, 36);
pub const BG_CARD: Color32 = Color32::from_rgb(29, 35, 49);
pub const BG_CARD_HOVER: Color32 = Color32::from_rgb(38, 46, 64);
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(50, 60, 82);
pub const ACCENT_CYAN: Color32 = Color32::from_rgb(56, 189, 248);
pub const ACCENT_INDIGO: Color32 = Color32::from_rgb(99, 102, 241);
pub const COLOR_GREEN: Color32 = Color32::from_rgb(34, 197, 94);
pub const COLOR_AMBER: Color32 = Color32::from_rgb(245, 158, 11);
pub const COLOR_RED: Color32 = Color32::from_rgb(239, 68, 68);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(148, 163, 184);

/// Applies the modern dark audio-studio visuals to the `egui::Context`.
pub fn apply_studio_theme(ctx: &egui::Context) {
    let mut visuals = Visuals::dark();
    visuals.window_fill = BG_PANEL;
    visuals.panel_fill = BG_BASE;
    visuals.faint_bg_color = BG_CARD;
    visuals.extreme_bg_color = Color32::from_rgb(10, 12, 18);
    visuals.selection.bg_fill = Color32::from_rgb(37, 99, 235);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.bg_fill = BG_CARD;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.hovered.bg_fill = BG_CARD_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.widgets.active.bg_fill = Color32::from_rgb(45, 58, 84);
    visuals.widgets.active.bg_stroke = Stroke::new(1.5, ACCENT_CYAN);
    ctx.set_visuals(visuals);
}

/// Converts a dBFS level (`-60.0..=0.0`) into a normalized `[0.0, 1.0]` bar fill fraction.
#[inline]
pub fn dbfs_to_norm(dbfs: f32) -> f32 {
    if !dbfs.is_finite() {
        return 0.0;
    }
    ((dbfs + 60.0) / 60.0).clamp(0.0, 1.0)
}

/// Paints a sleek horizontal dBFS VU meter bar with RMS fill, peak-hold tick, and numeric readout.
pub fn paint_vu_meter(ui: &mut Ui, label: &str, meter: ChannelMeter, peak_hold_dbfs: f32) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(145.0, 20.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.label(egui::RichText::new(label).size(12.5));
            },
        );

        let bar_width = (ui.available_width() - 68.0).max(110.0);
        let (rect, _resp) = ui.allocate_exact_size(Vec2::new(bar_width, 16.0), Sense::hover());
        let painter = ui.painter();

        // Background track
        painter.rect_filled(rect, CornerRadius::same(4), Color32::from_rgb(13, 16, 24));
        painter.rect_stroke(
            rect,
            CornerRadius::same(4),
            Stroke::new(1.0, BORDER_SUBTLE),
            egui::StrokeKind::Inside,
        );

        // Filled bar segmented into green (-60..-12 dB), amber (-12..-3 dB), red (-3..0 dB)
        let rms_frac = dbfs_to_norm(meter.rms_dbfs);
        let peak_frac = dbfs_to_norm(meter.peak_dbfs);
        let hold_frac = dbfs_to_norm(peak_hold_dbfs);
        let active_frac = rms_frac.max(peak_frac * 0.85);

        if active_frac > 0.002 {
            let inner = rect.shrink(2.0);
            let w = inner.width();

            let green_end = 0.80_f32; // -12 dBFS
            let amber_end = 0.95_f32; // -3 dBFS

            let g_w = active_frac.min(green_end) * w;
            if g_w > 0.5 {
                let r = Rect::from_min_max(inner.min, Pos2::new(inner.min.x + g_w, inner.max.y));
                painter.rect_filled(r, CornerRadius::same(2), COLOR_GREEN);
            }

            if active_frac > green_end {
                let a_start = green_end * w;
                let a_end = active_frac.min(amber_end) * w;
                let r = Rect::from_min_max(
                    Pos2::new(inner.min.x + a_start, inner.min.y),
                    Pos2::new(inner.min.x + a_end, inner.max.y),
                );
                painter.rect_filled(r, CornerRadius::same(2), COLOR_AMBER);
            }

            if active_frac > amber_end {
                let r_start = amber_end * w;
                let r_end = active_frac * w;
                let r = Rect::from_min_max(
                    Pos2::new(inner.min.x + r_start, inner.min.y),
                    Pos2::new(inner.min.x + r_end, inner.max.y),
                );
                painter.rect_filled(r, CornerRadius::same(2), COLOR_RED);
            }
        }

        // Peak-hold tick mark
        if hold_frac > 0.01 {
            let inner = rect.shrink(2.0);
            let x = inner.min.x + hold_frac * inner.width();
            let tick_color = if hold_frac >= 0.95 {
                COLOR_RED
            } else if hold_frac >= 0.80 {
                COLOR_AMBER
            } else {
                Color32::WHITE
            };
            painter.line_segment(
                [Pos2::new(x, inner.min.y), Pos2::new(x, inner.max.y)],
                Stroke::new(2.0, tick_color),
            );
        }

        let readout = if meter.peak_dbfs <= -99.0 {
            "  -inf".to_string()
        } else {
            format!("{:+5.1} dB", meter.peak_dbfs.clamp(-99.9, 0.0))
        };
        ui.label(
            egui::RichText::new(readout)
                .monospace()
                .size(11.5)
                .color(TEXT_MUTED),
        );
    });
}

/// Paints a compact mirrored waveform preview inside `rect` for a soundboard clip card.
pub fn paint_mini_waveform(ui: &Ui, rect: Rect, peaks: &[f32], color: Color32) {
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(4), Color32::from_rgb(16, 20, 30));

    let mid_y = rect.center().y;
    painter.line_segment(
        [
            Pos2::new(rect.left(), mid_y),
            Pos2::new(rect.right(), mid_y),
        ],
        Stroke::new(1.0, Color32::from_rgb(38, 45, 62)),
    );

    if peaks.is_empty() {
        return;
    }

    let inner = rect.shrink2(Vec2::new(4.0, 3.0));
    let half_h = (inner.height() * 0.5).max(1.0);
    let max_bars = ((inner.width() / 3.0).floor() as usize).clamp(8, peaks.len());
    let step_x = inner.width() / max_bars as f32;

    for b in 0..max_bars {
        let idx = (b * peaks.len()) / max_bars;
        let amp = peaks[idx].clamp(0.04, 1.0);
        let x = inner.left() + (b as f32 + 0.5) * step_x;
        let dy = amp * half_h;
        painter.line_segment(
            [Pos2::new(x, mid_y - dy), Pos2::new(x, mid_y + dy)],
            Stroke::new((step_x * 0.62).clamp(1.2, 3.0), color),
        );
    }
}

/// Persistent drag state for the interactive Instant Replay waveform trimmer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrimDragTarget {
    #[default]
    None,
    Start,
    End,
}

/// Paints the interactive Instant Replay waveform view with draggable Start and End trim handles,
/// shaded non-selected regions, highlighted selection, and time ruler markers.
pub fn paint_replay_waveform_trimmer(
    ui: &mut Ui,
    peaks: &[f32],
    duration_secs: f32,
    start_secs: &mut f32,
    end_secs: &mut f32,
    drag_target: &mut TrimDragTarget,
) {
    let desired_size = Vec2::new(ui.available_width().max(300.0), 150.0);
    let (rect, response) = ui.allocate_exact_size(desired_size, Sense::click_and_drag());
    let painter = ui.painter();

    // Outer frame
    painter.rect_filled(rect, CornerRadius::same(8), Color32::from_rgb(13, 16, 24));
    painter.rect_stroke(
        rect,
        CornerRadius::same(8),
        Stroke::new(1.0, BORDER_SUBTLE),
        egui::StrokeKind::Inside,
    );

    let wave_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 10.0, rect.top() + 12.0),
        Pos2::new(rect.right() - 10.0, rect.bottom() - 22.0),
    );
    let safe_dur = duration_secs.max(0.01);
    let min_gap = (safe_dur * 0.005).clamp(0.05, 0.25);

    *start_secs = start_secs.clamp(0.0, (safe_dur - min_gap).max(0.0));
    *end_secs = end_secs.clamp((*start_secs + min_gap).min(safe_dur), safe_dur);

    let sec_to_x =
        |s: f32| -> f32 { wave_rect.left() + (s / safe_dur).clamp(0.0, 1.0) * wave_rect.width() };
    let x_to_sec = |x: f32| -> f32 {
        (((x - wave_rect.left()) / wave_rect.width().max(1.0)).clamp(0.0, 1.0)) * safe_dur
    };

    let start_x = sec_to_x(*start_secs);
    let end_x = sec_to_x(*end_secs);

    // Handle pointer interaction for dragging Start or End trim handles
    if let Some(pointer_pos) = response.interact_pointer_pos() {
        if response.drag_started() || response.clicked() {
            let d_start = (pointer_pos.x - start_x).abs();
            let d_end = (pointer_pos.x - end_x).abs();
            if d_start <= d_end {
                *drag_target = TrimDragTarget::Start;
            } else {
                *drag_target = TrimDragTarget::End;
            }
        }
        if response.dragged() || response.clicked() {
            let new_sec = x_to_sec(pointer_pos.x);
            match *drag_target {
                TrimDragTarget::Start => {
                    *start_secs = new_sec.clamp(0.0, (*end_secs - min_gap).max(0.0));
                }
                TrimDragTarget::End => {
                    *end_secs = new_sec.clamp((*start_secs + min_gap).min(safe_dur), safe_dur);
                }
                TrimDragTarget::None => {}
            }
        }
    }
    if response.drag_stopped() {
        *drag_target = TrimDragTarget::None;
    }

    if let Some(hover_pos) = response.hover_pos()
        && ((hover_pos.x - start_x).abs() < 12.0 || (hover_pos.x - end_x).abs() < 12.0)
    {
        ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
    }

    let start_x = sec_to_x(*start_secs);
    let end_x = sec_to_x(*end_secs);

    // Highlighted selected region
    let selected_rect = Rect::from_min_max(
        Pos2::new(start_x, wave_rect.top()),
        Pos2::new(end_x, wave_rect.bottom()),
    );
    painter.rect_filled(
        selected_rect,
        CornerRadius::ZERO,
        Color32::from_rgba_unmultiplied(56, 189, 248, 32),
    );

    // Center zero line
    let mid_y = wave_rect.center().y;
    painter.line_segment(
        [
            Pos2::new(wave_rect.left(), mid_y),
            Pos2::new(wave_rect.right(), mid_y),
        ],
        Stroke::new(1.0, Color32::from_rgb(42, 50, 68)),
    );

    // Waveform bars (cyan inside selection, muted slate outside selection)
    if !peaks.is_empty() {
        let half_h = (wave_rect.height() * 0.46).max(2.0);
        let n = peaks.len();
        let step = wave_rect.width() / n as f32;
        for (i, &pk) in peaks.iter().enumerate() {
            let x = wave_rect.left() + (i as f32 + 0.5) * step;
            let amp = pk.clamp(0.02, 1.0);
            let dy = amp * half_h;
            let in_sel = x >= start_x && x <= end_x;
            let color = if in_sel {
                ACCENT_CYAN
            } else {
                Color32::from_rgb(72, 84, 108)
            };
            painter.line_segment(
                [Pos2::new(x, mid_y - dy), Pos2::new(x, mid_y + dy)],
                Stroke::new((step * 0.7).clamp(1.0, 3.0), color),
            );
        }
    }

    // Dimmed overlay outside selection
    if start_x > wave_rect.left() {
        painter.rect_filled(
            Rect::from_min_max(wave_rect.min, Pos2::new(start_x, wave_rect.bottom())),
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(8, 10, 16, 120),
        );
    }
    if end_x < wave_rect.right() {
        painter.rect_filled(
            Rect::from_min_max(Pos2::new(end_x, wave_rect.top()), wave_rect.max),
            CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(8, 10, 16, 120),
        );
    }

    // Start & End draggable handles
    for (hx, handle_color, tag) in [(start_x, COLOR_GREEN, "IN"), (end_x, COLOR_AMBER, "OUT")] {
        painter.line_segment(
            [
                Pos2::new(hx, wave_rect.top()),
                Pos2::new(hx, wave_rect.bottom()),
            ],
            Stroke::new(2.5, handle_color),
        );
        let knob =
            Rect::from_center_size(Pos2::new(hx, wave_rect.top() + 8.0), Vec2::new(28.0, 16.0));
        painter.rect_filled(knob, CornerRadius::same(4), handle_color);
        painter.text(
            knob.center(),
            egui::Align2::CENTER_CENTER,
            tag,
            egui::FontId::proportional(9.5),
            Color32::BLACK,
        );
    }

    // Bottom time ruler ticks
    let tick_count = 6;
    for i in 0..=tick_count {
        let frac = i as f32 / tick_count as f32;
        let tx = wave_rect.left() + frac * wave_rect.width();
        let t_sec = frac * safe_dur;
        painter.line_segment(
            [
                Pos2::new(tx, wave_rect.bottom()),
                Pos2::new(tx, wave_rect.bottom() + 4.0),
            ],
            Stroke::new(1.0, BORDER_SUBTLE),
        );
        painter.text(
            Pos2::new(tx, rect.bottom() - 8.0),
            egui::Align2::CENTER_CENTER,
            format!("{t_sec:.1}s"),
            egui::FontId::monospace(10.0),
            TEXT_MUTED,
        );
    }
}
