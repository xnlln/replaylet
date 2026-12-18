//! egui front-end. Repaints only on input or, while recording, 4x per second
//! for the timer, so the UI costs ~nothing when idle.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText, Vec2};
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::config::{self, Preset, Settings, SourceSel};
use crate::recorder::{Command, Controller, OWN_HWND, RecState};
use crate::sources::{self, MonitorInfo, WindowInfo};
use crate::tray::{Tray, UiCmd};

const RED: Color32 = Color32::from_rgb(229, 72, 77);
const HOTKEY_PRESETS: [&str; 8] = ["F9", "F10", "F8", "F7", "Ctrl+F9", "Alt+F9", "Ctrl+Shift+KeyR", "Ctrl+Alt+KeyR"];

fn hotkey_label(s: &str) -> String {
    s.replace("Key", "")
}

pub struct SwiftApp {
    settings: Settings,
    saved: Settings,
    ctl: Controller,
    monitors: Vec<MonitorInfo>,
    windows: Vec<WindowInfo>,
    hk_manager: Option<GlobalHotKeyManager>,
    hk_current: Option<HotKey>,
    hk_id: Arc<AtomicU32>,
    hk_error: Option<String>,
    tray: Option<Tray>,
    ui_rx: Receiver<UiCmd>,
    hidden: bool,
    quitting: bool,
}

impl SwiftApp {
    pub fn new(cc: &eframe::CreationContext<'_>, settings: Settings) -> SwiftApp {
        if let Ok(h) = cc.window_handle() {
            if let RawWindowHandle::Win32(w) = h.as_raw() {
                OWN_HWND.store(w.hwnd.get(), Ordering::SeqCst);
            }
        }
        let ctx = cc.egui_ctx.clone();
        style(&ctx);

        let repaint_ctx = ctx.clone();
        let ctl = Controller::spawn(settings.clone(), Arc::new(move || repaint_ctx.request_repaint()));

        // Global hotkey -> controller directly (works while minimized/hidden).
        let hk_id = Arc::new(AtomicU32::new(0));
        let hk_manager = match GlobalHotKeyManager::new() {
            Ok(m) => Some(m),
            Err(e) => {
                crate::warn!("global hotkeys unavailable: {e}");
                None
            }
        };
        {
            let (tx, id, ctx) = (ctl.sender(), hk_id.clone(), ctx.clone());
            GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
                if e.state == HotKeyState::Pressed && e.id == id.load(Ordering::SeqCst) {
                    let _ = tx.send(Command::Toggle);
                    ctx.request_repaint();
                }
            }));
        }

        let (ui_tx, ui_rx) = mpsc::channel();
        let tray = Tray::create(ctl.sender(), ui_tx, ctx.clone());

        let mut app = SwiftApp {
            saved: settings.clone(),
            settings,
            ctl,
            monitors: sources::monitors(),
            windows: Vec::new(),
            hk_manager,
            hk_current: None,
            hk_id,
            hk_error: None,
            tray,
            ui_rx,
            hidden: false,
            quitting: false,
        };
        app.register_hotkey();
        app
    }

    fn register_hotkey(&mut self) {
        let Some(m) = &self.hk_manager else { return };
        if let Some(old) = self.hk_current.take() {
            let _ = m.unregister(old);
        }
        self.hk_error = None;
        match self.settings.hotkey.parse::<HotKey>() {
            Ok(hk) => match m.register(hk) {
                Ok(()) => {
                    self.hk_id.store(hk.id(), Ordering::SeqCst);
                    self.hk_current = Some(hk);
                }
                Err(e) => {
                    self.hk_error = Some(format!("Hotkey {} is in use by another app ({e})", hotkey_label(&self.settings.hotkey)));
                }
            },
            Err(e) => self.hk_error = Some(format!("Invalid hotkey: {e}")),
        }
    }

    fn refresh_sources(&mut self) {
        self.monitors = sources::monitors();
        self.windows = sources::windows();
    }

    fn source_label(&self) -> String {
        match &self.settings.source {
            SourceSel::Monitor(i) => self
                .monitors
                .get(*i)
                .map(|m| m.label.clone())
                .unwrap_or_else(|| format!("Display {}", i + 1)),
            SourceSel::Window { title, .. } => format!("Window: {}", truncate(title, 38)),
        }
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.hidden = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        native_show(true);
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        if self.tray.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            return;
        }
        self.hidden = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    fn persist(&mut self) {
        if self.settings != self.saved {
            if let Ok(mut s) = self.ctl.settings.lock() {
                *s = self.settings.clone();
            }
            if self.settings.hotkey != self.saved.hotkey {
                self.register_hotkey();
            }
            if let Err(e) = config::save(&self.settings) {
                crate::warn!("could not save settings: {e}");
            }
            self.saved = self.settings.clone();
        }
    }
}

impl eframe::App for SwiftApp {
    /// Runs even while the window is hidden in the tray.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(cmd) = self.ui_rx.try_recv() {
            match cmd {
                UiCmd::Show => self.show_window(ctx),
                UiCmd::Quit => {
                    self.quitting = true;
                    self.show_window(ctx);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        let st = self.ctl.status();
        let recording = matches!(st.state, RecState::Recording | RecState::Starting);
        let label = hotkey_label(&self.settings.hotkey);
        if let Some(t) = &mut self.tray {
            t.set_recording(recording, &label);
        }
        if self.settings.minimize_to_tray && !self.hidden && ctx.input(|i| i.viewport().minimized == Some(true)) {
            self.hide_to_tray(ctx);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let st = self.ctl.status();
        let busy = st.state != RecState::Idle;
        let recording = st.state == RecState::Recording;

        egui::CentralPanel::default().show(ui, |ui| {
            // ---- header
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
                let blink = !recording || (ctx.input(|i| i.time) * 2.0) as i64 % 2 == 0;
                let c = if recording {
                    if blink { RED } else { RED.gamma_multiply(0.35) }
                } else {
                    Color32::from_gray(110)
                };
                ui.painter().circle_filled(rect.center(), 6.0, c);
                ui.label(RichText::new("Swift").size(20.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.tray.is_some() && ui.button("Hide to tray").clicked() {
                        self.hide_to_tray(&ctx);
                    }
                });
            });
            ui.separator();

            // ---- settings
            ui.add_enabled_ui(!busy, |ui| {
                egui::Grid::new("settings").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label("Source");
                    ui.horizontal(|ui| {
                        let r = egui::ComboBox::from_id_salt("source")
                            .selected_text(self.source_label())
                            .width(190.0)
                            .show_ui(ui, |ui| {
                                ui.label(RichText::new("Displays").weak());
                                for (i, m) in self.monitors.iter().enumerate() {
                                    ui.selectable_value(&mut self.settings.source, SourceSel::Monitor(i), &m.label);
                                }
                                ui.separator();
                                ui.label(RichText::new("Windows").weak());
                                if self.windows.is_empty() {
                                    ui.label(RichText::new("(none)").weak());
                                }
                                for w in &self.windows {
                                    let sel = SourceSel::Window { hwnd: w.hwnd, title: w.title.clone() };
                                    ui.selectable_value(&mut self.settings.source, sel, truncate(&w.title, 48));
                                }
                            });
                        if r.response.clicked() {
                            self.refresh_sources();
                        }
                        if ui.button("Refresh").on_hover_text("Refresh the display and window lists").clicked() {
                            self.refresh_sources();
                        }
                    });
                    ui.end_row();

                    ui.label("Resolution");
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut self.settings.height, 1080, "1080p");
                        ui.radio_value(&mut self.settings.height, 720, "720p");
                    });
                    ui.end_row();

                    ui.label("Frame rate");
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut self.settings.fps, 30, "30 fps");
                        ui.radio_value(&mut self.settings.fps, 60, "60 fps");
                    });
                    ui.end_row();

                    ui.label("Encoder preset");
                    egui::ComboBox::from_id_salt("preset")
                        .selected_text(self.settings.preset.label())
                        .width(230.0)
                        .show_ui(ui, |ui| {
                            for p in Preset::ALL {
                                ui.selectable_value(&mut self.settings.preset, p, p.label());
                            }
                        });
                    ui.end_row();

                    ui.label("Bitrate");
                    ui.horizontal(|ui| {
                        let mut auto = self.settings.bitrate_kbps == 0;
                        if ui.checkbox(&mut auto, "Auto").changed() {
                            self.settings.bitrate_kbps =
                                if auto { 0 } else { config::recommended_kbps(self.settings.height, self.settings.fps) };
                        }
                        if auto {
                            ui.label(
                                RichText::new(format!("{:.1} Mbps", self.settings.effective_kbps() as f32 / 1000.0))
                                    .weak(),
                            );
                        } else {
                            ui.add(
                                egui::Slider::new(&mut self.settings.bitrate_kbps, 1000..=50_000)
                                    .logarithmic(true)
                                    .suffix(" kbps"),
                            );
                        }
                    });
                    ui.end_row();

                    ui.label("Audio");
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.settings.system_audio, "System audio");
                        ui.checkbox(&mut self.settings.microphone, "Microphone");
                    });
                    ui.end_row();

                    ui.label("Cursor");
                    ui.checkbox(&mut self.settings.show_cursor, "Show cursor");
                    ui.end_row();

                    ui.label("Save to");
                    ui.horizontal(|ui| {
                        let p = self.settings.output_dir.display().to_string();
                        ui.add(egui::Label::new(RichText::new(truncate_left(&p, 30)).monospace()).truncate())
                            .on_hover_text(&p);
                    });
                    ui.end_row();

                    ui.label("");
                    ui.horizontal(|ui| {
                        if ui.button("Browse…").clicked() {
                            if let Some(dir) = rfd::FileDialog::new()
                                .set_title("Choose the folder for recordings")
                                .set_directory(&self.settings.output_dir)
                                .pick_folder()
                            {
                                self.settings.output_dir = dir;
                            }
                        }
                        if ui.button("Open folder").clicked() {
                            let _ = std::fs::create_dir_all(&self.settings.output_dir);
                            let _ = std::process::Command::new("explorer").arg(&self.settings.output_dir).spawn();
                        }
                    });
                    ui.end_row();

                    ui.label("Hotkey");
                    egui::ComboBox::from_id_salt("hotkey")
                        .selected_text(hotkey_label(&self.settings.hotkey))
                        .width(120.0)
                        .show_ui(ui, |ui| {
                            for h in HOTKEY_PRESETS {
                                ui.selectable_value(&mut self.settings.hotkey, h.to_string(), hotkey_label(h));
                            }
                        });
                    ui.end_row();

                    ui.label("Tray");
                    ui.add_enabled(
                        self.tray.is_some(),
                        egui::Checkbox::new(&mut self.settings.minimize_to_tray, "Minimize to tray"),
                    );
                    ui.end_row();
                });
            });
            if let Some(e) = &self.hk_error {
                ui.label(RichText::new(e).color(RED).small());
            }

            ui.add_space(10.0);

            // ---- start / stop
            ui.vertical_centered(|ui| {
                let hk = hotkey_label(&self.settings.hotkey);
                let (text, fill) = match st.state {
                    RecState::Idle => (format!("Start recording   ({hk})"), Color32::from_rgb(52, 120, 220)),
                    RecState::Starting => ("Starting…".to_string(), Color32::from_gray(80)),
                    RecState::Recording => (format!("Stop recording   ({hk})"), RED),
                    RecState::Stopping => ("Finalizing…".to_string(), Color32::from_gray(80)),
                };
                let enabled = matches!(st.state, RecState::Idle | RecState::Recording);
                let btn = egui::Button::new(RichText::new(text).size(16.0).color(Color32::WHITE))
                    .fill(fill)
                    .min_size(Vec2::new(ui.available_width().min(320.0), 42.0));
                if ui.add_enabled(enabled, btn).clicked() {
                    self.persist();
                    self.ctl.send(if recording { Command::Stop } else { Command::Start });
                }

                ui.add_space(6.0);
                if let (true, Some(started)) = (recording, st.started) {
                    let secs = started.elapsed().as_secs();
                    ui.label(RichText::new(format!("REC  {}", crate::util::fmt_hms(secs))).size(22.0).color(RED).monospace());
                    let drop_txt = if st.dropped > 0 { format!(" · {} dropped", st.dropped) } else { String::new() };
                    ui.label(
                        RichText::new(format!("{}×{} · {} frames{drop_txt}", st.out_size.0, st.out_size.1, st.frames))
                            .weak()
                            .small(),
                    );
                    ctx.request_repaint_after(Duration::from_millis(250));
                } else {
                    ui.label(RichText::new("00:00:00").size(22.0).weak().monospace());
                }
            });

            // ---- status line
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                if let Some(f) = &st.last_file {
                    if !busy && ui.small_button("Show last recording").clicked() {
                        let _ = std::process::Command::new("explorer").arg(format!("/select,{}", f.display())).spawn();
                    }
                }
                if !st.encoder.is_empty() {
                    ui.label(RichText::new(format!("Encoder: {}", st.encoder)).weak().small());
                }
                let color = if st.is_error { RED } else { ui.visuals().text_color() };
                ui.add(egui::Label::new(RichText::new(&st.message).color(color).small()).wrap());
                ui.separator();
            });
        });

        self.persist();
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.persist();
        // Stops an active recording and finalizes the MP4 before the process exits.
        self.ctl.shutdown();
    }
}

fn style(ctx: &egui::Context) {
    ctx.set_visuals(egui::Visuals::dark());
    ctx.global_style_mut(|s| {
        s.spacing.button_padding = Vec2::new(10.0, 5.0);
        s.spacing.item_spacing = Vec2::new(8.0, 6.0);
    });
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n - 1).collect::<String>())
    }
}

fn truncate_left(s: &str, n: usize) -> String {
    let c = s.chars().count();
    if c <= n {
        s.to_string()
    } else {
        format!("…{}", s.chars().skip(c - n + 1).collect::<String>())
    }
}

/// Win32 fallback to show our window (e.g. when restored from the tray).
fn native_show(show: bool) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_RESTORE, SetForegroundWindow, ShowWindow};
    let h = OWN_HWND.load(Ordering::SeqCst);
    if h == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(h as _);
        let _ = ShowWindow(hwnd, if show { SW_RESTORE } else { SW_HIDE });
        if show {
            let _ = SetForegroundWindow(hwnd);
        }
    }
}
