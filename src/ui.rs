//! The window (`replaylet.exe --ui`): a separate process that talks to the agent
//! over a pipe and only exists while it is open. Repaints only on input or
//! when the agent's status changes (checked 4×/s by a background thread).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText, Vec2};
use global_hotkey::hotkey::HotKey;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE};

use crate::config::{self, Codec, Preset, REPLAY_CHOICES, Settings, SourceSel};
use crate::ipc::{self, AgentInfo, Client};
use crate::recorder::{OWN_HWND, RecState, Status};
use crate::sources::{self, MonitorInfo, WindowInfo};

const RED: Color32 = Color32::from_rgb(229, 72, 77);
const GREEN: Color32 = Color32::from_rgb(64, 190, 110);
const AMBER: Color32 = Color32::from_rgb(220, 160, 60);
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

struct Shared {
    status: Status,
    info: AgentInfo,
}

pub struct App {
    settings: Settings,
    saved: Settings,
    client: Arc<Mutex<Client>>,
    shared: Arc<Mutex<Shared>>,
    agent_gone: Arc<AtomicBool>,
    monitors: Vec<MonitorInfo>,
    windows: Vec<WindowInfo>,
    capturing: Option<Which>,
    local_error: Option<String>,
    excluded: bool,
    /// Closing hands control back to the tray (agent keeps running).
    to_tray: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, client: Client) -> App {
        if let Ok(h) = cc.window_handle() {
            if let RawWindowHandle::Win32(w) = h.as_raw() {
                OWN_HWND.store(w.hwnd.get(), Ordering::SeqCst);
            }
        }
        let ctx = cc.egui_ctx.clone();
        style(&ctx);

        let mut client = client;
        let _ = client.request(&format!("hello {}", std::process::id()));
        let settings = client
            .request("settings")
            .map(|t| config::from_text(&ipc::decode(&t)))
            .unwrap_or_else(|_| config::load());
        let (status, info) = client.request("status").map(|l| ipc::parse_status(&l)).unwrap_or_default();
        let client = Arc::new(Mutex::new(client));
        let shared = Arc::new(Mutex::new(Shared { status, info }));
        let agent_gone = Arc::new(AtomicBool::new(false));

        // Status poller: wakes the UI only when something visible changed.
        {
            let (client, shared, gone, ctx) = (client.clone(), shared.clone(), agent_gone.clone(), ctx.clone());
            let _ = std::thread::Builder::new().name("replaylet-ui-poll".into()).spawn(move || {
                let mut last = String::new();
                loop {
                    std::thread::sleep(Duration::from_millis(250));
                    let r = client.lock().map_err(|_| String::new()).and_then(|mut c| c.request("status"));
                    match r {
                        Ok(line) if line != last => {
                            let (st, info) = ipc::parse_status(&line);
                            if let Ok(mut g) = shared.lock() {
                                g.status = st;
                                g.info = info;
                            }
                            last = line;
                            ctx.request_repaint();
                        }
                        Ok(_) => {}
                        Err(_) => {
                            gone.store(true, Ordering::SeqCst);
                            ctx.request_repaint();
                            break;
                        }
                    }
                }
            });
        }

        App {
            saved: settings.clone(),
            settings,
            client,
            shared,
            agent_gone,
            monitors: sources::monitors(),
            windows: Vec::new(),
            capturing: None,
            local_error: None,
            excluded: false,
            to_tray: false,
        }
    }

    fn request(&self, req: &str) -> Option<String> {
        self.client.lock().ok()?.request(req).ok()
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

    /// Close the window but keep Replaylet running in the tray (frees the UI's memory).
    fn close_to_tray(&mut self, ctx: &egui::Context) {
        self.to_tray = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn persist(&mut self) {
        if self.settings == self.saved || self.capturing.is_some() {
            return;
        }
        let text = ipc::encode(&config::to_text(&self.settings, true));
        if self.request(&format!("set {text}")).is_none() {
            self.local_error = Some("Lost connection to the Replaylet agent.".into());
        }
        self.saved = self.settings.clone();
    }

    /// Hide our own window from capture while the agent captures a display.
    fn update_exclusion(&mut self, capturing_display: bool) {
        if capturing_display == self.excluded {
            return;
        }
        let h = OWN_HWND.load(Ordering::SeqCst);
        if h == 0 {
            return;
        }
        let aff = if capturing_display { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
        if unsafe { SetWindowDisplayAffinity(HWND(h as _), aff) }.is_ok() {
            self.excluded = capturing_display;
        }
    }

    /// While capturing a hotkey: the next key press (with modifiers) becomes it.
    fn handle_hotkey_capture(&mut self, ctx: &egui::Context) {
        let Some(which) = self.capturing else { return };
        let events = ctx.input(|i| i.events.clone());
        for ev in events {
            let egui::Event::Key { key, pressed: true, modifiers, .. } = ev else { continue };
            if key == egui::Key::Escape {
                self.end_capture();
                return;
            }
            let Some((token, needs_mod)) = key_token(key) else {
                self.local_error = Some(format!("{} can't be used as a hotkey.", key.name()));
                continue;
            };
            let has_mod = modifiers.ctrl || modifiers.alt || modifiers.shift;
            if needs_mod && !has_mod {
                self.local_error = Some(format!("Use Ctrl, Alt or Shift with {} (or pick an F-key).", key.name()));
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
                self.local_error = Some(format!("{} is already used for the other action.", hotkey_label(&combo)));
                continue;
            }
            if combo.parse::<HotKey>().is_err() {
                self.local_error = Some(format!("{} isn't supported as a global hotkey.", hotkey_label(&combo)));
                continue;
            }
            match which {
                Which::Record => self.settings.hotkey = combo,
                Which::Clip => self.settings.clip_hotkey = combo,
            }
            self.end_capture();
            return;
        }
    }

    fn end_capture(&mut self) {
        self.capturing = None;
        self.persist();
        let _ = self.request("hotkeys on");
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
                if ui.add_enabled(self.capturing.is_none(), egui::Button::new("Change…").small()).clicked() {
                    // Release the agent's hotkeys so the key press reaches this window.
                    let _ = self.request("hotkeys off");
                    self.local_error = None;
                    self.capturing = Some(which);
                }
            }
        });
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.agent_gone.load(Ordering::SeqCst) {
            // Agent quit (tray "Quit") or crashed: nothing left to control.
            self.to_tray = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let (capturing_display, focus, has_tray) = {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let f = g.info.focus;
            g.info.focus = false;
            (g.status.capturing_display, f, g.info.has_tray)
        };
        self.update_exclusion(capturing_display);
        if focus {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            native_show();
        }
        if self.settings.minimize_to_tray && has_tray && ctx.input(|i| i.viewport().minimized == Some(true)) {
            self.close_to_tray(ctx);
        }
        if ctx.input(|i| i.viewport().close_requested()) && self.settings.minimize_to_tray && has_tray {
            self.to_tray = true;
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_hotkey_capture(&ctx);
        let (st, info) = {
            let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (g.status.clone(), g.info.clone())
        };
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
                } else if st.replay_paused.is_some() {
                    AMBER
                } else {
                    Color32::from_gray(110)
                };
                ui.painter().circle_filled(rect.center(), 6.0, c);
                ui.label(RichText::new("Replaylet").size(20.0).strong());
                if st.replay_active {
                    ui.label(
                        RichText::new(format!(
                            "REPLAY {:.0}/{} s",
                            st.replay_buffered.min(self.settings.replay_secs as f32),
                            self.settings.replay_secs
                        ))
                        .small()
                        .color(GREEN),
                    );
                } else if let Some(r) = &st.replay_paused {
                    ui.label(RichText::new(format!("REPLAY PAUSED · {r}")).small().color(AMBER));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if info.has_tray
                        && ui
                            .button("Hide to tray")
                            .on_hover_text("Closes this window (freeing its memory); Replaylet keeps running in the tray")
                            .clicked()
                    {
                        self.close_to_tray(&ctx);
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

                        ui.label("Codec");
                        egui::ComboBox::from_id_salt("codec")
                            .selected_text(self.settings.codec.label())
                            .width(200.0)
                            .show_ui(ui, |ui| {
                                for c in Codec::ALL {
                                    ui.selectable_value(&mut self.settings.codec, c, c.label());
                                }
                            })
                            .response
                            .on_hover_text(
                                "HEVC: same quality in ~1/3 less space and replay RAM. \
                                 Windows needs the free \"HEVC Video Extensions\" to play it, \
                                 and some sites/apps (e.g. Discord previews) don't support it.",
                            );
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

                        ui.label("Efficiency");
                        ui.checkbox(&mut self.settings.vfr, "Skip unchanged frames").on_hover_text(
                            "When nothing on screen changes, Replaylet doesn't re-encode the same picture. \
                             Saves GPU/battery on the desktop and in menus; games change every frame anyway. \
                             Files get a variable frame rate (a few video editors handle that poorly).",
                        );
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
                        RichText::new(format!("Uses ≈{} MB of RAM while on.", config::replay_memory_mb(&self.settings)))
                            .weak()
                            .small(),
                    );
                    ui.end_row();

                    ui.label("Run");
                    ui.vertical(|ui| {
                        ui.checkbox(&mut self.settings.replay_games_only, "Only while a fullscreen game is open")
                            .on_hover_text(
                                "Starts when a fullscreen/borderless game (e.g. Valorant) is in front and keeps \
                                 running 2 minutes after you alt-tab away. Saves GPU and battery the rest of the time.",
                            );
                        ui.checkbox(&mut self.settings.pause_on_battery, "Pause on battery power");
                        ui.label(RichText::new("Always paused while the screen is locked or off.").weak().small());
                    });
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
                        info.has_tray,
                        egui::Checkbox::new(&mut self.settings.minimize_to_tray, "Close / minimize to tray"),
                    )
                    .on_hover_text(
                        "Closing or minimizing the window keeps Replaylet (and instant replay) running in the tray, \
                         and frees the ~100 MB the window itself uses.",
                    );
                    ui.end_row();
                });
                for e in [info.hotkey_error.as_ref(), self.local_error.as_ref()].into_iter().flatten() {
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
                    if !recording && matches!(self.settings.source, SourceSel::Monitor(_)) {
                        self.update_exclusion(true); // before the first frame is captured
                    }
                    let _ = self.request(if recording { "cmd stop" } else { "cmd start" });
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
                    .on_disabled_hover_text("Instant replay isn't running")
                    .clicked()
                {
                    let _ = self.request("cmd clip");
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
                    ctx.request_repaint_after(Duration::from_millis(500));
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
        if self.capturing.is_some() {
            let _ = self.request("hotkeys on");
        }
        self.capturing = None;
        self.persist();
        if !self.to_tray && !self.agent_gone.load(Ordering::SeqCst) {
            // Closing the window without "close to tray" quits Replaylet (the agent
            // finalizes any recording first).
            let _ = self.request("quit");
        }
    }
}

/// Entry point of the window process.
pub fn run_ui() {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::{HSTRING, w};

    unsafe {
        let m = CreateMutexW(None, true, w!("Local\\Replaylet.ScreenRecorder.UI"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return; // the agent focuses the existing window
        }
        std::mem::forget(m);
    }
    let client = Client::connect(Duration::from_secs(2)).or_else(|| {
        // Started on its own: bring up the agent in the background, then connect.
        let exe = std::env::current_exe().ok()?;
        std::process::Command::new(exe).arg("--background").spawn().ok()?;
        Client::connect(Duration::from_secs(8))
    });
    let Some(client) = client else {
        unsafe {
            MessageBoxW(None, w!("Replaylet could not reach its background process."), w!("Replaylet"), MB_OK | MB_ICONERROR);
        }
        return;
    };

    let icon = egui::IconData { rgba: crate::icon_gen::icon_rgba(64, false), width: 64, height: 64 };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Replaylet")
            .with_inner_size([440.0, 820.0])
            .with_min_inner_size([400.0, 560.0])
            .with_maximize_button(false)
            .with_icon(icon),
        ..Default::default()
    };
    let result = eframe::run_native("Replaylet", options, Box::new(move |cc| Ok(Box::new(App::new(cc, client)))));
    if let Err(e) = result {
        crate::error!("UI failed: {e}");
        unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(format!("Replaylet could not open its window:\n{e}\n\nLog: {}", crate::log::log_path().display())),
                w!("Replaylet"),
                MB_OK | MB_ICONERROR,
            );
        }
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

/// Win32 fallback to bring our window to the front.
fn native_show() {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_offered_key_works_as_a_global_hotkey() {
        for &key in egui::Key::ALL {
            if let Some((token, _)) = key_token(key) {
                assert!(format!("Ctrl+{token}").parse::<HotKey>().is_ok(), "{token}");
            }
        }
    }

    #[test]
    fn keys_used_for_typing_need_a_modifier() {
        assert_eq!(key_token(egui::Key::R), Some(("R".into(), true)));
        assert_eq!(key_token(egui::Key::Space), Some(("Space".into(), true)));
        assert_eq!(key_token(egui::Key::F9), Some(("F9".into(), false)));
        assert_eq!(key_token(egui::Key::Enter), None);
    }

    #[test]
    fn long_text_is_shortened_without_splitting_characters() {
        assert_eq!(truncate("héllo wörld", 6), "héllo…");
        assert_eq!(truncate_left("C:/vidéos/clips", 6), "…clips");
        assert_eq!(truncate("short", 5), "short");
        assert_eq!(hotkey_label("Ctrl+Shift+KeyR"), "Ctrl+Shift+R");
        assert_eq!((fmt_len(30), fmt_len(120), fmt_len(90)), ("30 s".into(), "2 min".into(), "90 s".into()));
    }
}
