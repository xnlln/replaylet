//! Notification-area icon with a small menu: Start/Stop, Save clip, Show, Quit.

use std::sync::mpsc::Sender;

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::recorder::Command;

pub enum UiCmd {
    Show,
    Quit,
}

pub struct Tray {
    icon: TrayIcon,
    toggle: MenuItem,
    clip: MenuItem,
    /// (recording, replay active, record key, clip key) last shown.
    shown: Option<(bool, bool, String, String)>,
}

fn icon(recording: bool) -> Option<Icon> {
    let sz = 32;
    Icon::from_rgba(crate::icon_gen::icon_rgba(sz, recording), sz, sz).ok()
}

impl Tray {
    pub fn create(ctl: Sender<Command>, ui: Sender<UiCmd>, ctx: eframe::egui::Context) -> Option<Tray> {
        let toggle = MenuItem::with_id("toggle", "Start recording", true, None);
        let clip = MenuItem::with_id("clip", "Save replay clip", false, None);
        let show = MenuItem::with_id("show", "Show Swift", true, None);
        let quit = MenuItem::with_id("quit", "Quit", true, None);
        let menu = Menu::new();
        menu.append_items(&[&toggle, &clip, &show, &PredefinedMenuItem::separator(), &quit]).ok()?;

        let (ctl2, ui2, ctx2) = (ctl.clone(), ui.clone(), ctx.clone());
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
            match e.id.0.as_str() {
                "toggle" => {
                    let _ = ctl2.send(Command::Toggle);
                }
                "clip" => {
                    let _ = ctl2.send(Command::SaveClip);
                }
                "show" => {
                    let _ = ui2.send(UiCmd::Show);
                }
                "quit" => {
                    let _ = ui2.send(UiCmd::Quit);
                }
                _ => {}
            }
            ctx2.request_repaint();
        })));
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            let show = matches!(
                e,
                TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
                    | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. }
            );
            if show {
                let _ = ui.send(UiCmd::Show);
                ctx.request_repaint();
            }
        }));

        let mut b = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("Swift – ready");
        if let Some(i) = icon(false) {
            b = b.with_icon(i);
        }
        match b.build() {
            Ok(icon) => Some(Tray { icon, toggle, clip, shown: None }),
            Err(e) => {
                crate::warn!("tray icon unavailable: {e}");
                None
            }
        }
    }

    pub fn update(&mut self, recording: bool, replay: bool, rec_key: &str, clip_key: &str) {
        let now = (recording, replay, rec_key.to_string(), clip_key.to_string());
        if self.shown.as_ref() == Some(&now) {
            return;
        }
        let icon_changed = self.shown.as_ref().map(|s| s.0 != recording).unwrap_or(true);
        self.shown = Some(now);
        let verb = if recording { "Stop" } else { "Start" };
        self.toggle.set_text(format!("{verb} recording\t{rec_key}"));
        self.clip.set_text(format!("Save replay clip\t{clip_key}"));
        self.clip.set_enabled(replay);
        let tip = match (recording, replay) {
            (true, _) => "Swift – recording".to_string(),
            (false, true) => format!("Swift – instant replay on ({clip_key} saves a clip)"),
            (false, false) => "Swift – ready".to_string(),
        };
        let _ = self.icon.set_tooltip(Some(tip));
        if icon_changed {
            let _ = self.icon.set_icon(icon(recording));
        }
    }
}
