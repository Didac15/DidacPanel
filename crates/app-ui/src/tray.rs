//! OS-agnostic system tray integration built on `tray-icon 0.28.0`.
//!
//! Generates a crisp 32x32 RGBA icon programmatically (no external asset files required)
//! and degrades gracefully if the current desktop session does not provide a system tray.

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// Actions emitted by the system tray icon and context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ToggleWindow,
    ToggleMute,
    CaptureReplay,
    StopAll,
    Quit,
}

/// Manages the live [`TrayIcon`] and maps menu/click events into [`TrayCommand`]s.
pub struct SystemTray {
    _tray_icon: TrayIcon,
    id_toggle_window: MenuId,
    id_toggle_mute: MenuId,
    id_capture_replay: MenuId,
    id_stop_all: MenuId,
    id_quit: MenuId,
}

impl SystemTray {
    /// Creates the system tray icon and context menu. Returns `None` with a warning if
    /// unavailable (e.g., headless CI or desktop without tray support).
    pub fn try_new() -> Option<Self> {
        let (rgba, width, height) = generate_app_icon_rgba(32);
        let icon = match Icon::from_rgba(rgba, width, height) {
            Ok(i) => i,
            Err(err) => {
                tracing::warn!("failed to construct tray icon RGBA: {err}");
                return None;
            }
        };

        let item_toggle_window = MenuItem::new("Show / Hide DidacPanel", true, None);
        let item_toggle_mute = MenuItem::new("Toggle Quick Mute", true, None);
        let item_capture_replay = MenuItem::new("Capture Instant Replay (30s)", true, None);
        let item_stop_all = MenuItem::new("Stop All Sounds", true, None);
        let item_quit = MenuItem::new("Quit DidacPanel", true, None);

        let id_toggle_window = item_toggle_window.id().clone();
        let id_toggle_mute = item_toggle_mute.id().clone();
        let id_capture_replay = item_capture_replay.id().clone();
        let id_stop_all = item_stop_all.id().clone();
        let id_quit = item_quit.id().clone();

        let menu = Menu::new();
        let _ = menu.append(&item_toggle_window);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_toggle_mute);
        let _ = menu.append(&item_capture_replay);
        let _ = menu.append(&item_stop_all);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_quit);

        let tray_icon = match TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("DidacPanel — AEC3 / Soundboard / Replay")
            .with_icon(icon)
            .build()
        {
            Ok(t) => t,
            Err(err) => {
                tracing::warn!("system tray unavailable: {err}");
                return None;
            }
        };

        Some(Self {
            _tray_icon: tray_icon,
            id_toggle_window,
            id_toggle_mute,
            id_capture_replay,
            id_stop_all,
            id_quit,
        })
    }

    /// Non-blocking poll of tray icon clicks and context menu item clicks.
    pub fn poll_events(&self) -> Vec<TrayCommand> {
        let mut commands = Vec::new();

        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            match ev {
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
                | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } => {
                    commands.push(TrayCommand::ToggleWindow);
                }
                _ => {}
            }
        }

        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == self.id_toggle_window {
                commands.push(TrayCommand::ToggleWindow);
            } else if ev.id == self.id_toggle_mute {
                commands.push(TrayCommand::ToggleMute);
            } else if ev.id == self.id_capture_replay {
                commands.push(TrayCommand::CaptureReplay);
            } else if ev.id == self.id_stop_all {
                commands.push(TrayCommand::StopAll);
            } else if ev.id == self.id_quit {
                commands.push(TrayCommand::Quit);
            }
        }

        commands
    }
}

/// Programmatically generates a `size x size` RGBA icon (rounded dark-indigo badge with glowing
/// cyan soundwave bars) suitable for both the OS window icon and system tray icon.
pub fn generate_app_icon_rgba(size: u32) -> (Vec<u8>, u32, u32) {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;
    let center = (s - 1.0) * 0.5;
    let radius = s * 0.46;

    // 5 vertical equalizer bar heights (normalized)
    let bar_heights = [0.28_f32, 0.58, 0.84, 0.54, 0.32];

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = ((y * size + x) * 4) as usize;

            if dist > radius + 1.0 {
                continue;
            }

            // Smooth anti-aliased edge
            let alpha = ((radius + 0.8 - dist).clamp(0.0, 1.0) * 255.0) as u8;

            // Background deep indigo/slate gradient
            let grad = (y as f32 / s).clamp(0.0, 1.0);
            let mut r = (24.0 + grad * 18.0) as u8;
            let mut g = (30.0 + grad * 24.0) as u8;
            let mut b = (56.0 + grad * 40.0) as u8;

            // Subtle outer ring highlight
            if dist > radius - 1.8 {
                r = 56;
                g = 189;
                b = 248;
            } else {
                // Draw 5 crisp cyan/indigo soundwave bars inside the badge
                let nx = x as f32 / s;
                let ny = (y as f32 - center).abs() / (s * 0.42);
                for (bar_i, &h) in bar_heights.iter().enumerate() {
                    let bx = 0.24 + (bar_i as f32) * 0.13;
                    if (nx - bx).abs() <= 0.036 && ny <= h * 0.72 {
                        r = 56;
                        g = 210;
                        b = 250;
                        break;
                    }
                }
            }

            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = alpha;
        }
    }

    (rgba, size, size)
}
