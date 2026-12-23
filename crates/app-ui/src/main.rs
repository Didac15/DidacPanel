//! Desktop UI and CLI entry point for DidacPanel (`app-ui`).
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod app;
mod audio_controller;
mod cli;
mod theme;
mod tray;

use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::app::DidacPanelApp;
use crate::cli::{CliArgs, run_list_devices, run_self_test};
use crate::tray::generate_app_icon_rgba;

fn main() -> ExitCode {
    if std::env::args_os().len() > 1 {
        platform::attach_parent_console_if_available();
    }

    let args = CliArgs::parse();

    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,winit=warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .try_init();

    if args.list_devices {
        return ExitCode::from(run_list_devices() as u8);
    }

    if args.self_test {
        return ExitCode::from(run_self_test() as u8);
    }

    let (icon_rgba, icon_w, icon_h) = generate_app_icon_rgba(32);
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("DidacPanel — AEC3 / Soundboard / Instant Replay")
            .with_inner_size([1140.0, 760.0])
            .with_min_inner_size([860.0, 580.0])
            .with_drag_and_drop(true)
            .with_icon(egui::IconData {
                rgba: icon_rgba,
                width: icon_w,
                height: icon_h,
            }),
        ..eframe::NativeOptions::default()
    };

    match eframe::run_native(
        "DidacPanel",
        native_options,
        Box::new(|cc| Ok(Box::new(DidacPanelApp::new(cc)))),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("eframe exited with error: {err}");
            ExitCode::FAILURE
        }
    }
}
