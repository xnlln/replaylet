//! Swift — a tiny hardware-accelerated screen recorder for Windows 10/11.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod aenc;
mod audio;
mod capture;
mod config;
mod gpu;
mod icon_gen;
mod log;
mod mfutil;
mod mux;
mod recorder;
mod replay;
mod sources;
mod tray;
mod ui;
mod util;
mod venc;

use eframe::egui;
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, MB_ICONERROR, MB_OK, MessageBoxW, SW_RESTORE, SetForegroundWindow, ShowWindow,
};
use windows::core::{HSTRING, w};

fn main() {
    log::init();
    info!("Swift {} starting", env!("CARGO_PKG_VERSION"));

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(|a| a == "--selftest").unwrap_or(false) {
        std::process::exit(recorder::selftest(&args[1..]));
    }

    // Single instance: a second launch just brings the first window forward.
    unsafe {
        let _mutex = CreateMutexW(None, true, w!("Local\\Swift.ScreenRecorder.SingleInstance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(h) = FindWindowW(None, w!("Swift")) {
                let _ = ShowWindow(h, SW_RESTORE);
                let _ = SetForegroundWindow(h);
            }
            return;
        }
        // The mutex handle intentionally lives until the process exits.
        std::mem::forget(_mutex);
    }

    let settings = config::load();
    let icon = egui::IconData { rgba: icon_gen::icon_rgba(64, false), width: 64, height: 64 };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Swift")
            .with_inner_size([440.0, 760.0])
            .with_min_inner_size([400.0, 560.0])
            .with_maximize_button(false)
            .with_icon(icon),
        ..Default::default()
    };
    let result = eframe::run_native(
        "Swift",
        options,
        Box::new(move |cc| Ok(Box::new(ui::SwiftApp::new(cc, settings)))),
    );
    if let Err(e) = result {
        error!("UI failed: {e}");
        unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(format!("Swift could not start its window:\n{e}\n\nLog: {}", log::log_path().display())),
                w!("Swift"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    info!("Swift exiting");
}
