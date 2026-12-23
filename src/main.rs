//! Replaylet — a tiny hardware-accelerated screen recorder for Windows 10/11.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod aenc;
mod agent;
mod audio;
mod capture;
mod config;
mod gpu;
mod icon_gen;
mod ipc;
mod log;
mod mfutil;
mod mux;
mod power;
mod recorder;
mod replay;
mod sources;
mod tray;
mod ui;
mod util;
mod venc;

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Threading::{CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, SetEvent};
use windows::core::{HSTRING, w};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("");
    if mode == "--ui" {
        // The window process: separate from the agent so its memory is freed
        // whenever the window is closed to the tray.
        log::init("ui", false);
        power::eco_ui();
        ui::run_ui();
        return;
    }
    log::init("", true);
    info!("Replaylet {} starting", env!("CARGO_PKG_VERSION"));

    if args.first().map(|a| a == "--selftest").unwrap_or(false) {
        std::process::exit(recorder::selftest(&args[1..]));
    }
    if args.first().map(|a| a == "--probe").unwrap_or(false) {
        // Prints what auto-pause sees (debug aid; also in the README).
        power::init();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let line = format!(
            "probe: locked={} display_off={} on_battery={} fullscreen_app={}",
            power::session_locked(),
            power::display_off(),
            power::on_battery(),
            power::fullscreen_app()
        );
        println!("{line}");
        info!("{line}");
        return;
    }

    // Single instance: a second launch asks the running agent to show its window.
    unsafe {
        let mutex = CreateMutexW(None, true, w!("Local\\Replaylet.ScreenRecorder.SingleInstance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(ev) = OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(ipc::show_event_name())) {
                let _ = SetEvent(ev);
            }
            return;
        }
        // The mutex handle intentionally lives until the process exits.
        std::mem::forget(mutex);
    }

    // `--background`: start in the tray only (e.g. for autostart).
    agent::run(!args.iter().any(|a| a == "--background"));
    info!("Replaylet exiting");
}
