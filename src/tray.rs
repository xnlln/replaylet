//! Notification-area icon with a small menu: Start/Stop, Show, Quit.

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
    recording: bool,
}

fn icon(recording: bool) -> Option<Icon> {
    let sz = 32;
    Icon::from_rgba(crate::icon_gen::icon_rgba(sz, recording), sz, sz).ok()
}

impl Tray {
    pub fn create(ctl: Sender<Command>, ui: Sender<UiCmd>, ctx: eframe::egui::Context) -> Option<Tray> {
        let toggle = MenuItem::with_id("toggle", "Start recording", true, None);
        let show = MenuItem::with_id("show", "Show Swift", true, None);
        let quit = MenuItem::with_id("quit", "Quit", true, None);
        let menu = Menu::new();
        menu.append_items(&[&toggle, &show, &PredefinedMenuItem::separator(), &quit]).ok()?;

        let (ctl2, ui2, ctx2) = (ctl.clone(), ui.clone(), ctx.clone());
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
            match e.id.0.as_str() {
                "toggle" => {
                    let _ = ctl2.send(Command::Toggle);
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
            Ok(icon) => Some(Tray { icon, toggle, recording: false }),
            Err(e) => {
                crate::warn!("tray icon unavailable: {e}");
                None
            }
        }
    }

    pub fn set_recording(&mut self, recording: bool, hotkey: &str) {
        if recording == self.recording {
            return;
        }
        self.recording = recording;
        let (label, tip) = if recording {
            (format!("Stop recording\t{hotkey}"), "Swift – recording")
        } else {
            (format!("Start recording\t{hotkey}"), "Swift – ready")
        };
        self.toggle.set_text(label);
        let _ = self.icon.set_tooltip(Some(tip));
        let _ = self.icon.set_icon(icon(recording));
    }
}
