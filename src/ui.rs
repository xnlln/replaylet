//! egui front-end. Repaints only on input or, while recording / buffering,
//! a few times per second for the timers, so the UI costs ~nothing when idle.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText, Vec2};
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::config::{self, Preset, REPLAY_CHOICES, Settings, SourceSel};
use crate::recorder::{Command, Controller, OWN_HWND, RecState};
use crate::sources::{self, MonitorInfo, WindowInfo};
use crate::tray::{Tray, UiCmd};

const RED: Color32 = Color32::from_rgb(229, 72, 77);
const GREEN: Color32 = Color32::from_rgb(64, 190, 110);
const BLUE: Color32 = Color32::from_rgb(52, 120, 220);

/// Display form of a stored hotkey ("Ctrl+Shift+KeyR" -> "Ctrl+Shift+R").
pub fn hotkey_label(s: &str) -> String {
    s.split('+')
        .map(|t| t.strip_prefix("Key").filter(|r| r.len() == 1).unwrap_or(t))
        .collect::<Vec<_>>()
        .join("+")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Which {
    Record,
    Clip,
}

/// Maps an egui key to (global-hotkey token, needs a modifier to be safe).
fn key_token(k: egui::Key) -> Option<(String, bool)> {
    let name = k.name();
    let special = match name {
        "Insert" | "Delete" | "Home" | "End" | "PageUp" | "PageDown" => Some((name, false)),
        "Up" => Some(("ArrowUp", true)),
        "Down" => Some(("ArrowDown", true)),
        "Left" => Some(("ArrowLeft", true)),
        "Right" => Some(("ArrowRight", true)),
        "Space" | "Minus" | "Comma" | "Period" | "Semicolon" | "Slash" | "Backslash" | "Quote" => Some((name, true)),
        "Equals" => Some(("Equal", true)),
        "OpenBracket" => Some(("BracketLeft", true)),
        "CloseBracket" => Some(("BracketRight", true)),
        "Backtick" => Some(("Backquote", true)),
        _ => None,
    };
    if let Some((t, m)) = special {
        return Some((t.to_string(), m));
    }
    let b = name.as_bytes();
    if b.len() == 1 && (b[0].is_ascii_uppercase() || b[0].is_ascii_digit()) {
        return Some((name.to_string(), true)); // letters/digits alone would hijack typing
    }
    if let Some(n) = name.strip_prefix('F').and_then(|r| r.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            return Some((name.to_string(), false));
        }
    }
    None
}

pub struct SwiftApp {
    settings: Settings,
    saved: Settings,
    ctl: Controller,
    monitors: Vec<MonitorInfo>,
    windows: Vec<WindowInfo>,
    hk_manager: Option<GlobalHotKeyManager>,
    hk_registered: Vec<HotKey>,
    hk_record_id: Arc<AtomicU32>,
    hk_clip_id: Arc<AtomicU32>,
    hk_error: Option<String>,
    capturing: Option<Which>,
    tray: Option<Tray>,
    ui_rx: Receiver<UiCmd>,
    hidden: bool,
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

        // Global hotkeys -> controller directly (works while minimized, hidden or in a game).
        let hk_record_id = Arc::new(AtomicU32::new(0));
        let hk_clip_id = Arc::new(AtomicU32::new(0));
        let hk_manager = match GlobalHotKeyManager::new() {
            Ok(m) => Some(m),
            Err(e) => {
                crate::warn!("global hotkeys unavailable: {e}");
                None
            }
        };
        {
            let (tx, rec, clip, ctx) = (ctl.sender(), hk_record_id.clone(), hk_clip_id.clone(), ctx.clone());
            GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
                if e.state != HotKeyState::Pressed {
                    return;
                }
                if e.id == rec.load(Ordering::SeqCst) {
                    let _ = tx.send(Command::Toggle);
                } else if e.id == clip.load(Ordering::SeqCst) {
                    let _ = tx.send(Command::SaveClip);
                }
                ctx.request_repaint();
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
            hk_registered: Vec::new(),
            hk_record_id,
            hk_clip_id,
            hk_error: None,
            capturing: None,
            tray,
            ui_rx,
            hidden: false,
        };
        app.register_hotkeys();
        app
    }

    fn unregister_hotkeys(&mut self) {
        if let Some(m) = &self.hk_manager {
            for hk in self.hk_registered.drain(..) {
                let _ = m.unregister(hk);
            }
        }
        self.hk_record_id.store(0, Ordering::SeqCst);
        self.hk_clip_id.store(0, Ordering::SeqCst);
    }

    fn register_hotkeys(&mut self) {
        self.unregister_hotkeys();
        let Some(m) = &self.hk_manager else { return };
        let mut errors = Vec::new();
        for (which, text) in [(Which::Record, self.settings.hotkey.clone()), (Which::Clip, self.settings.clip_hotkey.clone())] {
            if text.trim().is_empty() {
                continue;
            }
            match text.parse::<HotKey>() {
                Ok(hk) => match m.register(hk) {
                    Ok(()) => {
                        let slot = if which == Which::Record { &self.hk_record_id } else { &self.hk_clip_id };
                        slot.store(hk.id(), Ordering::SeqCst);
                        self.hk_registered.push(hk);
                    }
                    Err(_) => errors.push(format!("{} is already used by another app", hotkey_label(&text))),
                },
                Err(e) => errors.push(format!("Invalid hotkey {text}: {e}")),
            }
        }
        self.hk_error = (!errors.is_empty()).then(|| errors.join(" · "));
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
            SourceSel::Window { title, .. } => format!("Window: {}", truncate(title, 30)),
        }
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.hidden = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        native_show();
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
        if self.settings == self.saved {
            return;
        }
        if let Ok(mut s) = self.ctl.settings.lock() {
            *s = self.settings.clone();
        }
        if self.capturing.is_none()
            && (self.settings.hotkey != self.saved.hotkey || self.settings.clip_hotkey != self.saved.clip_hotkey)
        {
            self.register_hotkeys();
        }
        if let Err(e) = config::save(&self.settings) {
            crate::warn!("could not save settings: {e}");
        }
        self.saved = self.settings.clone();
        self.ctl.send(Command::SettingsChanged);
    }

    /// While capturing a hotkey: the next key press (with modifiers) becomes it.
    fn handle_hotkey_capture(&mut self, ctx: &egui::Context) {
        let Some(which) = self.capturing else { return };
        let events = ctx.input(|i| i.events.clone());
        for ev in events {
            let egui::Event::Key { key, pressed: true, modifiers, .. } = ev else { continue };
            if key == egui::Key::Escape {
                self.capturing = None;
                self.register_hotkeys();
                return;
            }
            let Some((token, needs_mod)) = key_token(key) else {
                self.hk_error = Some(format!("{} can't be used as a hotkey.", key.name()));
                continue;
            };
            let has_mod = modifiers.ctrl || modifiers.alt || modifiers.shift;
            if needs_mod && !has_mod {
                self.hk_error = Some(format!("Use Ctrl, Alt or Shift with {} (or pick an F-key).", key.name()));
                continue;
            }
            let mut parts = Vec::new();
            if modifiers.ctrl {
                parts.push("Ctrl".to_string());
            }
            if modifiers.alt {
                parts.push("Alt".to_string());
            }
            if modifiers.shift {
                parts.push("Shift".to_string());
            }
            parts.push(token);
            let combo = parts.join("+");
            let other = if which == Which::Record { &self.settings.clip_hotkey } else { &self.settings.hotkey };
            if combo.eq_ignore_ascii_case(other) {
                self.hk_error = Some(format!("{} is already used for the other action.", hotkey_label(&combo)));
                continue;
            }
            if combo.parse::<HotKey>().is_err() {
                self.hk_error = Some(format!("{} isn't supported as a global hotkey.", hotkey_label(&combo)));
                continue;
            }
            match which {
                Which::Record => self.settings.hotkey = combo,
                Which::Clip => self.settings.clip_hotkey = combo,
            }
            self.capturing = None;
            self.register_hotkeys();
            return;
        }
    }

    fn hotkey_row(&mut self, ui: &mut egui::Ui, which: Which) {
        let current = match which {
            Which::Record => self.settings.hotkey.clone(),
            Which::Clip => self.settings.clip_hotkey.clone(),
        };
        ui.horizontal(|ui| {
            if self.capturing == Some(which) {
                ui.label(RichText::new("Press a key combo…  (Esc to cancel)").color(BLUE).strong());
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            } else {
                ui.label(RichText::new(hotkey_label(&current)).monospace().strong());
                if ui.small_button("Change…").clicked() {
                    // Release our hotkeys so the key press reaches this window.
                    self.unregister_hotkeys();
                    self.hk_error = None;
                    self.capturing = Some(which);
                }
            }
        });
    }
}

impl eframe::App for SwiftApp {
    /// Runs even while the window is hidden in the tray.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(cmd) = self.ui_rx.try_recv() {
            match cmd {
                UiCmd::Show => self.show_window(ctx),
                UiCmd::Quit => {
                    self.show_window(ctx);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        let st = self.ctl.status();
        let recording = matches!(st.state, RecState::Recording | RecState::Starting);
        let (rec_label, clip_label) = (hotkey_label(&self.settings.hotkey), hotkey_label(&self.settings.clip_hotkey));
        if let Some(t) = &mut self.tray {
            t.update(recording, st.replay_active, &rec_label, &clip_label);
        }
        if self.settings.minimize_to_tray && !self.hidden && ctx.input(|i| i.viewport().minimized == Some(true)) {
            self.hide_to_tray(ctx);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_hotkey_capture(&ctx);
        let st = self.ctl.status();
        let busy = st.state != RecState::Idle;
        let recording = st.state == RecState::Recording;

        egui::CentralPanel::default().show(ui, |ui| {
            // ---- header
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), egui::Sense::hover());
                let blink = (ctx.input(|i| i.time) * 2.0) as i64 % 2 == 0;
                let c = if recording {
                    if blink { RED } else { RED.gamma_multiply(0.35) }
                } else if st.replay_active {
                    GREEN
                } else {
                    Color32::from_gray(110)
                };
                ui.painter().circle_filled(rect.center(), 6.0, c);
                ui.label(RichText::new("Swift").size(20.0).strong());
                if st.replay_active {
                    ui.label(
                        RichText::new(format!("REPLAY {:.0}/{} s", st.replay_buffered.min(self.settings.replay_secs as f32), self.settings.replay_secs))
                            .small()
                            .color(GREEN),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.tray.is_some() && ui.button("Hide to tray").clicked() {
                        self.hide_to_tray(&ctx);
                    }
                });
            });
            ui.separator();

            let bottom_h = 200.0;
            egui::ScrollArea::vertical().max_height((ui.available_height() - bottom_h).max(120.0)).show(ui, |ui| {
                // ---- capture settings (locked while recording)
                ui.label(RichText::new("CAPTURE").small().weak());
                ui.add_enabled_ui(!busy, |ui| {
                    egui::Grid::new("capture").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
                        ui.label("Source");
                        ui.horizontal(|ui| {
                            let r = egui::ComboBox::from_id_salt("source")
                                .selected_text(self.source_label())
                                .width(200.0)
                                .show_ui(ui, |ui| {
                                    ui.label(RichText::new("Displays").weak());
                                    for (i, m) in self.monitors.iter().enumerate() {
                                        ui.selectable_value(&mut self.settings.source, SourceSel::Monitor(i), &m.label);
                                    }
                                    ui.separator();
                                    ui.label(RichText::new("Windows").weak());
                                    if self.windows.is_empty() {
                                        ui.label(RichText::new("(none — click Refresh)").weak());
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
                            .width(200.0)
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
                                    RichText::new(format!("{:.1} Mbps", self.settings.effective_kbps() as f32 / 1000.0)).weak(),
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
                    });
                });

                ui.add_space(6.0);
                ui.label(RichText::new("INSTANT REPLAY").small().weak());
                egui::Grid::new("replay").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
                    ui.label("Replay");
                    ui.add_enabled_ui(!busy, |ui| {
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut self.settings.replay_enabled, "Keep the last");
                            egui::ComboBox::from_id_salt("replay_len")
                                .selected_text(fmt_len(self.settings.replay_secs))
                                .width(80.0)
                                .show_ui(ui, |ui| {
                                    for s in REPLAY_CHOICES {
                                        ui.selectable_value(&mut self.settings.replay_secs, s, fmt_len(s));
                                    }
                                });
                        });
                    });
                    ui.end_row();

                    ui.label("");
                    ui.label(
                        RichText::new(format!("Uses ≈{} MB of RAM, ~1% CPU while on.", config::replay_memory_mb(&self.settings)))
                            .weak()
                            .small(),
                    );
                    ui.end_row();

                    ui.label("Save clip key");
                    self.hotkey_row(ui, Which::Clip);
                    ui.end_row();

                    ui.label("Clip sound");
                    ui.checkbox(&mut self.settings.clip_sound, "Beep when a clip is saved");
                    ui.end_row();
                });

                ui.add_space(6.0);
                ui.label(RichText::new("RECORDING & FILES").small().weak());
                egui::Grid::new("files").num_columns(2).spacing([12.0, 7.0]).show(ui, |ui| {
                    ui.label("Record key");
                    self.hotkey_row(ui, Which::Record);
                    ui.end_row();

                    ui.label("Save to");
                    ui.horizontal(|ui| {
                        let p = self.settings.output_dir.display().to_string();
                        ui.add(egui::Label::new(RichText::new(truncate_left(&p, 28)).monospace()).truncate())
                            .on_hover_text(&p);
                    });
                    ui.end_row();

                    ui.label("");
                    ui.add_enabled_ui(!busy, |ui| {
                        ui.horizontal(|ui| {
                            if ui.button("Browse…").clicked() {
                                if let Some(dir) = rfd::FileDialog::new()
                                    .set_title("Choose the folder for recordings and clips")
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
                    });
                    ui.end_row();

                    ui.label("Tray");
                    ui.add_enabled(
                        self.tray.is_some(),
                        egui::Checkbox::new(&mut self.settings.minimize_to_tray, "Minimize to tray"),
                    );
                    ui.end_row();
                });
                if let Some(e) = &self.hk_error {
                    ui.label(RichText::new(e).color(RED).small());
                }
            });

            ui.separator();

            // ---- actions
            ui.vertical_centered(|ui| {
                let hk = hotkey_label(&self.settings.hotkey);
                let (text, fill) = match st.state {
                    RecState::Idle => (format!("Start recording   ({hk})"), BLUE),
                    RecState::Starting => ("Starting…".to_string(), Color32::from_gray(80)),
                    RecState::Recording => (format!("Stop recording   ({hk})"), RED),
                    RecState::Stopping => ("Finalizing…".to_string(), Color32::from_gray(80)),
                };
                let enabled = matches!(st.state, RecState::Idle | RecState::Recording);
                let w = ui.available_width().min(330.0);
                let btn = egui::Button::new(RichText::new(text).size(16.0).color(Color32::WHITE))
                    .fill(fill)
                    .min_size(Vec2::new(w, 40.0));
                if ui.add_enabled(enabled, btn).clicked() {
                    self.persist();
                    self.ctl.send(if recording { Command::Stop } else { Command::Start });
                }

                let clip_text = if st.saving_clip {
                    "Saving clip…".to_string()
                } else {
                    format!("Save last {}   ({})", fmt_len(self.settings.replay_secs), hotkey_label(&self.settings.clip_hotkey))
                };
                let clip_btn = egui::Button::new(RichText::new(clip_text).size(14.0).color(Color32::WHITE))
                    .fill(Color32::from_rgb(40, 140, 85))
                    .min_size(Vec2::new(w, 32.0));
                if ui
                    .add_enabled(st.replay_active && !st.saving_clip, clip_btn)
                    .on_disabled_hover_text("Turn on Instant Replay first")
                    .clicked()
                {
                    self.ctl.send(Command::SaveClip);
                }

                ui.add_space(4.0);
                if let (true, Some(started)) = (recording, st.started) {
                    let secs = started.elapsed().as_secs();
                    ui.label(RichText::new(format!("REC  {}", crate::util::fmt_hms(secs))).size(20.0).color(RED).monospace());
                    let drop_txt = if st.dropped > 0 { format!(" · {} dropped", st.dropped) } else { String::new() };
                    ui.label(
                        RichText::new(format!("{}×{} · {} frames{drop_txt}", st.out_size.0, st.out_size.1, st.frames))
                            .weak()
                            .small(),
                    );
                    ctx.request_repaint_after(Duration::from_millis(250));
                } else if st.replay_active {
                    // Keep the buffer counter fresh while it fills up.
                    if st.replay_buffered < self.settings.replay_secs as f32 || st.saving_clip {
                        ctx.request_repaint_after(Duration::from_millis(500));
                    }
                }
            });

            // ---- status line
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                if let Some(f) = &st.last_file {
                    if ui.small_button("Show last file").clicked() {
                        let _ = std::process::Command::new("explorer").arg(format!("/select,{}", f.display())).spawn();
                    }
                }
                if !st.encoder.is_empty() {
                    ui.label(RichText::new(format!("Encoder: {}", st.encoder)).weak().small());
                }
                let color = if st.is_error { RED } else { ui.visuals().text_color() };
                ui.add(egui::Label::new(RichText::new(&st.message).color(color).small()).wrap());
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

fn fmt_len(s: u32) -> String {
    if s >= 60 && s % 60 == 0 { format!("{} min", s / 60) } else { format!("{s} s") }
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
fn native_show() {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{SW_RESTORE, SetForegroundWindow, ShowWindow};
    let h = OWN_HWND.load(Ordering::SeqCst);
    if h == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(h as _);
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    }
}
