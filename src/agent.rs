//! Background agent: tray icon, global hotkeys, the capture controller and the
//! pipe the UI process talks to. It runs a plain Win32 message loop (no UI
//! framework, no OpenGL), so Replaylet costs only the capture pipeline's memory
//! while it sits in the tray. The window is a separate `replaylet.exe --ui`
//! process, started on demand and gone when closed to the tray.

use std::cell::RefCell;
use std::process::Child;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, PostMessageW,
    PostQuitMessage, RegisterClassW, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_ENDSESSION,
    WM_QUERYENDSESSION, WNDCLASSW,
};
use windows::core::{HSTRING, w};

use crate::config::{self, Settings};
use crate::ipc::{self, AgentInfo};
use crate::recorder::{Command, Controller, RecState, UI_PID};
use crate::tray::{Tray, UiCmd};
use crate::ui::hotkey_label;

enum AgentMsg {
    Status,
    ShowUi,
    Quit,
    UiDisconnected,
    /// A UI request that must run on the main thread; reply goes back.
    Ipc(String, Sender<String>),
}

struct Agent {
    ctl: Controller,
    notifications: crate::power::Notifications,
    tray: Option<Tray>,
    hk: Option<GlobalHotKeyManager>,
    registered: Vec<HotKey>,
    rec_id: Arc<AtomicU32>,
    clip_id: Arc<AtomicU32>,
    hotkeys_on: bool,
    info: Arc<Mutex<AgentInfo>>,
    ui: Option<Child>,
    rx: Receiver<AgentMsg>,
    quitting: bool,
}

thread_local! {
    static AGENT: RefCell<Option<Agent>> = const { RefCell::new(None) };
}
static MSG_HWND: AtomicIsize = AtomicIsize::new(0);

fn wake() {
    let h = MSG_HWND.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as _)), WM_APP, WPARAM(0), LPARAM(0));
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_APP {
        let busy = AGENT.with(|a| match a.try_borrow_mut() {
            Ok(mut g) => {
                if let Some(ag) = g.as_mut() {
                    ag.drain();
                    if ag.quitting {
                        unsafe { PostQuitMessage(0) };
                    }
                }
                false
            }
            Err(_) => true,
        });
        if busy {
            wake(); // re-entered (e.g. from a nested message loop): try again later
        }
        return LRESULT(0);
    }
    match msg {
        crate::power::SHELL_NOTIFY => {
            if wp.0 == windows::Win32::UI::Shell::ABN_FULLSCREENAPP as usize {
                crate::power::foreground_changed();
            }
            return LRESULT(0);
        }
        windows::Win32::UI::WindowsAndMessaging::WM_WTSSESSION_CHANGE => {
            crate::power::changed();
            return LRESULT(0);
        }
        // Graceful close request (e.g. `taskkill` without /F, installers).
        WM_CLOSE => {
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        WM_QUERYENDSESSION => return LRESULT(1),
        // Windows is shutting down / logging off: the process is terminated
        // right after this returns, so finalize a recording here.
        WM_ENDSESSION if wp.0 != 0 => {
            crate::info!("session ending: finalizing");
            shutdown_agent();
            return LRESULT(0);
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn create_message_window() -> Option<HWND> {
    unsafe {
        let inst = GetModuleHandleW(None).ok()?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: w!("ReplayletAgentMessages"),
            ..Default::default()
        };
        RegisterClassW(&wc);
        // A hidden top-level window (never shown), not a message-only one:
        // only top-level windows get WM_CLOSE / WM_QUERYENDSESSION / WM_ENDSESSION.
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("ReplayletAgentMessages"),
            w!("Replaylet agent"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .ok()
    }
}

/// Runs the agent until Quit. `open_ui`: show the window at start.
pub fn run(open_ui: bool) {
    let Some(hwnd) = create_message_window() else {
        crate::error!("could not create the agent message window");
        return;
    };
    MSG_HWND.store(hwnd.0 as isize, Ordering::SeqCst);

    let (tx, rx) = mpsc::channel::<AgentMsg>();
    let settings = config::load();

    crate::power::eco_thread();
    let games = settings.replay_enabled && settings.replay_games_only;
    let txn = tx.clone();
    let ctl = Controller::spawn(
        settings,
        Arc::new(move || {
            let _ = txn.send(AgentMsg::Status);
            wake();
        }),
    );

    let notifications = crate::power::Notifications::new(hwnd, ctl.sender(), games);

    // Hotkeys: straight to the controller (no main-thread hop, minimal latency).
    let rec_id = Arc::new(AtomicU32::new(0));
    let clip_id = Arc::new(AtomicU32::new(0));
    {
        let (ctl_tx, rec, clip) = (ctl.sender(), rec_id.clone(), clip_id.clone());
        GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
            if e.state != HotKeyState::Pressed {
                return;
            }
            if e.id == rec.load(Ordering::SeqCst) {
                let _ = ctl_tx.send(Command::Toggle);
            } else if e.id == clip.load(Ordering::SeqCst) {
                let _ = ctl_tx.send(Command::SaveClip);
            }
        }));
    }
    let hk = match GlobalHotKeyManager::new() {
        Ok(m) => Some(m),
        Err(e) => {
            crate::warn!("global hotkeys unavailable: {e}");
            None
        }
    };

    let txt = tx.clone();
    let tray = Tray::create(
        ctl.sender(),
        Arc::new(move |c| {
            let _ = txt.send(match c {
                UiCmd::Show => AgentMsg::ShowUi,
                UiCmd::Quit => AgentMsg::Quit,
            });
            wake();
        }),
    );
    let info = Arc::new(Mutex::new(AgentInfo { has_tray: tray.is_some(), ..Default::default() }));

    // UI pipe server.
    {
        let (status, settings, ctl_tx, info, tx) = (ctl.status.clone(), ctl.settings.clone(), ctl.sender(), info.clone(), tx.clone());
        let tx2 = tx.clone();
        let _ = std::thread::Builder::new().name("replaylet-ipc".into()).spawn(move || {
            crate::power::eco_thread();
            ipc::serve(
                move |req| {
                    let (verb, rest) = req.split_once(' ').unwrap_or((req, ""));
                    match verb {
                        "stats" => {
                            let st = status.lock().unwrap_or_else(|e| e.into_inner());
                            format!("frames={} dropped={} ring_bytes={} buffered={:.3}",
                                st.frames, st.dropped, st.ring_bytes, st.replay_buffered)
                        }
                        "status" => {
                            let st = status.lock().map(|s| s.clone()).unwrap_or_default();
                            let mut i = info.lock().unwrap_or_else(|e| e.into_inner());
                            let line = ipc::status_line(&st, &i);
                            i.focus = false;
                            line
                        }
                        "settings" => {
                            let s = settings.lock().map(|s| s.clone()).unwrap_or_default();
                            ipc::encode(&config::to_text(&s, true))
                        }
                        "hello" => {
                            UI_PID.store(rest.parse().unwrap_or(0), Ordering::SeqCst);
                            "ok".into()
                        }
                        "cmd" => {
                            let c = match rest {
                                "start" => Some(Command::Start),
                                "stop" => Some(Command::Stop),
                                "toggle" => Some(Command::Toggle),
                                "clip" => Some(Command::SaveClip),
                                _ => None,
                            };
                            match c {
                                Some(c) => {
                                    let _ = ctl_tx.send(c);
                                    "ok".into()
                                }
                                None => "error unknown command".into(),
                            }
                        }
                        _ => {
                            let (rtx, rrx) = mpsc::channel();
                            let _ = tx.send(AgentMsg::Ipc(req.to_string(), rtx));
                            wake();
                            rrx.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| "error timeout".into())
                        }
                    }
                },
                move || {
                    let _ = tx2.send(AgentMsg::UiDisconnected);
                    wake();
                },
            )
        });
    }

    // A second `replaylet.exe` launch sets this event to ask us to show the window.
    {
        let tx = tx.clone();
        let name = HSTRING::from(ipc::show_event_name());
        if let Ok(ev) = unsafe { CreateEventW(None, false, false, &name) } {
            let ev = ev.0 as isize;
            let _ = std::thread::Builder::new().name("replaylet-show".into()).spawn(move || loop {
                unsafe { WaitForSingleObject(windows::Win32::Foundation::HANDLE(ev as _), INFINITE) };
                let _ = tx.send(AgentMsg::ShowUi);
                wake();
            });
        }
    }

    let mut agent = Agent {
        ctl,
        notifications,
        tray,
        hk,
        registered: Vec::new(),
        rec_id,
        clip_id,
        hotkeys_on: true,
        info,
        ui: None,
        rx,
        quitting: false,
    };
    agent.register_hotkeys();
    agent.update_tray();
    if open_ui {
        agent.show_ui();
    }
    AGENT.with(|a| *a.borrow_mut() = Some(agent));
    crate::info!("agent running");

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    shutdown_agent();
}

/// Finalizes any recording and stops capture. The UI notices the closed pipe.
fn shutdown_agent() {
    let agent = AGENT.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.take()));
    if let Some(mut a) = agent {
        a.unregister_hotkeys();
        a.ctl.shutdown();
        drop(a.tray.take());
    }
}

impl Agent {
    fn settings(&self) -> Settings {
        self.ctl.settings.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn drain(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                AgentMsg::Status => self.update_tray(),
                AgentMsg::ShowUi => self.show_ui(),
                AgentMsg::Quit => self.quitting = true,
                AgentMsg::UiDisconnected => {
                    // A UI that died mid hotkey-capture must not leave hotkeys off.
                    if !self.hotkeys_on {
                        self.hotkeys_on = true;
                        self.register_hotkeys();
                    }
                    UI_PID.store(0, Ordering::SeqCst);
                }
                AgentMsg::Ipc(req, reply) => {
                    let r = self.handle(&req);
                    let _ = reply.send(r);
                }
            }
        }
    }

    fn handle(&mut self, req: &str) -> String {
        let (verb, rest) = req.split_once(' ').unwrap_or((req, ""));
        match verb {
            "set" => {
                let old = self.settings();
                let new = config::from_text(&ipc::decode(rest));
                if let Ok(mut s) = self.ctl.settings.lock() {
                    *s = new.clone();
                }
                if let Err(e) = config::save(&new) {
                    crate::warn!("could not save settings: {e}");
                }
                if self.hotkeys_on && (old.hotkey != new.hotkey || old.clip_hotkey != new.clip_hotkey) {
                    self.register_hotkeys();
                }
                self.notifications.watch_games(new.replay_enabled && new.replay_games_only);
                self.ctl.send(Command::SettingsChanged);
                self.update_tray();
                "ok".into()
            }
            "hotkeys" => {
                self.hotkeys_on = rest == "on";
                if self.hotkeys_on {
                    self.register_hotkeys();
                } else {
                    self.unregister_hotkeys();
                }
                "ok".into()
            }
            "quit" => {
                self.quitting = true;
                "ok".into()
            }
            _ => "error unknown request".into(),
        }
    }

    fn show_ui(&mut self) {
        if let Some(c) = self.ui.as_mut() {
            if matches!(c.try_wait(), Ok(None)) {
                let pid = c.id();
                unsafe {
                    let _ = AllowSetForegroundWindow(pid);
                }
                if let Ok(mut i) = self.info.lock() {
                    i.focus = true;
                }
                return;
            }
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| "replaylet.exe".into());
        match std::process::Command::new(exe).arg("--ui").spawn() {
            Ok(c) => {
                unsafe {
                    let _ = AllowSetForegroundWindow(c.id());
                }
                UI_PID.store(c.id(), Ordering::SeqCst);
                self.ui = Some(c);
            }
            Err(e) => crate::error!("could not start the Replaylet window: {e}"),
        }
    }

    fn update_tray(&mut self) {
        let st = self.ctl.status();
        let s = self.settings();
        let recording = matches!(st.state, RecState::Recording | RecState::Starting);
        if let Some(t) = &mut self.tray {
            t.update(recording, st.replay_active, &hotkey_label(&s.hotkey), &hotkey_label(&s.clip_hotkey));
        }
    }

    fn unregister_hotkeys(&mut self) {
        if let Some(m) = &self.hk {
            for hk in self.registered.drain(..) {
                let _ = m.unregister(hk);
            }
        }
        self.rec_id.store(0, Ordering::SeqCst);
        self.clip_id.store(0, Ordering::SeqCst);
    }

    fn register_hotkeys(&mut self) {
        self.unregister_hotkeys();
        let s = self.settings();
        let Some(m) = &self.hk else { return };
        let mut errors = Vec::new();
        for (is_rec, text) in [(true, s.hotkey.clone()), (false, s.clip_hotkey.clone())] {
            if text.trim().is_empty() {
                continue;
            }
            match text.parse::<HotKey>() {
                Ok(hk) => match m.register(hk) {
                    Ok(()) => {
                        let slot = if is_rec { &self.rec_id } else { &self.clip_id };
                        slot.store(hk.id(), Ordering::SeqCst);
                        self.registered.push(hk);
                    }
                    Err(_) => errors.push(format!("{} is already used by another app", hotkey_label(&text))),
                },
                Err(e) => errors.push(format!("Invalid hotkey {text}: {e}")),
            }
        }
        if !errors.is_empty() {
            crate::warn!("hotkeys: {}", errors.join("; "));
        }
        if let Ok(mut i) = self.info.lock() {
            i.hotkey_error = (!errors.is_empty()).then(|| errors.join(" · "));
        }
    }
}
