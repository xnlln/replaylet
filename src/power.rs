//! System state used to pause instant replay when nobody can be playing:
//! session locked, display off (also covers modern-standby sleep), on battery,
//! and "is a fullscreen game/app in front".

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Once, OnceLock, mpsc::Sender};

use crate::recorder::Command;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, GetSystemPowerStatus, POWERBROADCAST_SETTING, PowerSettingRegisterNotification,
    SYSTEM_POWER_STATUS,
};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
    WTS_CURRENT_SESSION, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows::Win32::System::SystemServices::{GUID_CONSOLE_DISPLAY_STATE, GUID_ACDC_POWER_SOURCE};
use windows::Win32::UI::Shell::{ABM_NEW, ABM_REMOVE, APPBARDATA, SHAppBarMessage, QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_SYSTEM_FOREGROUND, WINEVENT_OUTOFCONTEXT, WM_APP,
    DEVICE_NOTIFY_CALLBACK, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId,
};
use windows::core::PWSTR;

/// 0 = off, 1 = on, 2 = dimmed (GUID_CONSOLE_DISPLAY_STATE values).
static DISPLAY_STATE: AtomicU32 = AtomicU32::new(1);
static INIT: Once = Once::new();
static EVENTS: OnceLock<Sender<Command>> = OnceLock::new();
static SESSION_OK: AtomicBool = AtomicBool::new(false);
static GAME_OK: AtomicBool = AtomicBool::new(false);
static BATTERY_OK: AtomicBool = AtomicBool::new(false);
static GAME_PENDING: AtomicBool = AtomicBool::new(false);

pub fn changed() {
    if let Some(tx) = EVENTS.get() {
        let _ = tx.send(Command::PowerChanged);
    }
}

pub fn needs_poll(battery: bool, games: bool) -> bool {
    !SESSION_OK.load(Ordering::Acquire)
        || (battery && !BATTERY_OK.load(Ordering::Acquire))
        || (games && !GAME_OK.load(Ordering::Acquire))
}

pub fn game_event_received() {
    GAME_PENDING.store(false, Ordering::Release);
}

pub const SHELL_NOTIFY: u32 = WM_APP + 2;

unsafe extern "system" fn window_changed(
    _: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32,
) {
    foreground_changed();
}

pub fn foreground_changed() {
    if let Some(tx) = EVENTS.get() && !GAME_PENDING.swap(true, Ordering::AcqRel) {
        let _ = tx.send(Command::ForegroundChanged);
    }
}

/// Owned by the agent message thread. No code runs in the target process.
pub struct Notifications {
    hwnd: HWND,
    foreground: Option<HWINEVENTHOOK>,
    shell: bool,
}

impl Notifications {
    pub fn new(hwnd: HWND, tx: Sender<Command>, games: bool) -> Self {
        let _ = EVENTS.set(tx);
        let ok = unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) }.is_ok();
        SESSION_OK.store(ok, Ordering::Release);
        let mut this = Self { hwnd, foreground: None, shell: false };
        this.watch_games(games);
        changed(); // close the race with the controller's initial check
        this
    }

    pub fn watch_games(&mut self, enabled: bool) {
        if enabled && self.foreground.is_none() {
            let h = unsafe {
                SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND,
                    None, Some(window_changed), 0, 0, WINEVENT_OUTOFCONTEXT)
            };
            self.foreground = (!h.is_invalid()).then_some(h);
        } else if !enabled && let Some(h) = self.foreground.take() {
            unsafe { let _ = UnhookWinEvent(h); }
        }
        // Fullscreen can toggle without a focus change. Subscribe to the
        // shell's fullscreen messages on the hidden window. Never request
        // an appbar position or reserve any desktop space. A WinEvent
        // location listener would also wake for high-rate cursor updates.
        if enabled != self.shell {
            let mut data = APPBARDATA {
                cbSize: std::mem::size_of::<APPBARDATA>() as u32,
                hWnd: self.hwnd,
                uCallbackMessage: SHELL_NOTIFY,
                ..Default::default()
            };
            let ok = unsafe { SHAppBarMessage(if enabled { ABM_NEW } else { ABM_REMOVE }, &mut data) };
            self.shell = enabled && ok != 0;
        }
        GAME_OK.store(self.foreground.is_some() && self.shell, Ordering::Release);
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        self.watch_games(false);
        if SESSION_OK.swap(false, Ordering::AcqRel) {
            unsafe { let _ = WTSUnRegisterSessionNotification(self.hwnd); }
        }
    }
}

unsafe extern "system" fn on_power_setting(_ctx: *const core::ffi::c_void, _ty: u32, setting: *const core::ffi::c_void) -> u32 {
    let s = setting as *const POWERBROADCAST_SETTING;
    if !s.is_null() {
        unsafe {
            if (*s).PowerSetting == GUID_CONSOLE_DISPLAY_STATE && (*s).DataLength >= 4 {
                let v = std::ptr::read_unaligned((*s).Data.as_ptr() as *const u32);
                DISPLAY_STATE.store(v, Ordering::SeqCst);
                changed();
            } else if (*s).PowerSetting == GUID_ACDC_POWER_SOURCE {
                changed();
            }
        }
    }
    0
}

/// Subscribes to display on/off notifications (once per process).
pub fn init() {
    INIT.call_once(|| unsafe {
        // Must outlive the registration: leaked on purpose (process lifetime).
        let params = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(on_power_setting),
            Context: std::ptr::null_mut(),
        }));
        let mut handle = std::ptr::null_mut();
        let r = PowerSettingRegisterNotification(
            &GUID_CONSOLE_DISPLAY_STATE,
            DEVICE_NOTIFY_CALLBACK,
            windows::Win32::Foundation::HANDLE(params as *mut _ as *mut _),
            &mut handle,
        );
        if r.0 != 0 {
            crate::warn!("display power notifications unavailable ({})", r.0);
        }
        let r = PowerSettingRegisterNotification(
            &GUID_ACDC_POWER_SOURCE, DEVICE_NOTIFY_CALLBACK,
            windows::Win32::Foundation::HANDLE(params as *mut _ as *mut _), &mut handle,
        );
        BATTERY_OK.store(r.0 == 0, Ordering::Release);
    });
}

pub fn display_off() -> bool {
    DISPLAY_STATE.load(Ordering::SeqCst) == 0
}

pub fn session_locked() -> bool {
    unsafe {
        let mut buf = PWSTR::null();
        let mut n = 0u32;
        if WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, WTSSessionInfoEx, &mut buf, &mut n).is_err() || buf.is_null() {
            return false;
        }
        let info = &*(buf.0 as *const WTSINFOEXW);
        // Windows 8+ semantics: 0 = locked, 1 = unlocked.
        let locked = info.Level == 1 && info.Data.WTSInfoExLevel1.SessionFlags == 0;
        WTSFreeMemory(buf.0 as _);
        locked
    }
}

pub fn on_battery() -> bool {
    let mut s = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut s).is_ok() && s.ACLineStatus == 0 }
}

/// A fullscreen app (game, borderless or exclusive, or a fullscreen video)
/// is in the foreground. Replaylet itself and the desktop don't count.
pub fn fullscreen_app() -> bool {
    unsafe {
        if let Ok(q) = SHQueryUserNotificationState() {
            if q == QUNS_BUSY || q == QUNS_RUNNING_D3D_FULL_SCREEN {
                return true;
            }
        }
        // Fallback: foreground window covering its whole monitor.
        let fg = GetForegroundWindow();
        if fg.0.is_null() || is_shell_or_self(fg) {
            return false;
        }
        let mut r = RECT::default();
        if GetWindowRect(fg, &mut r).is_err() {
            return false;
        }
        let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        let m = mi.rcMonitor;
        r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
    }
}

unsafe fn is_shell_or_self(h: HWND) -> bool {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    if pid == std::process::id() || crate::recorder::UI_PID.load(Ordering::SeqCst) == pid {
        return true;
    }
    let mut cls = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut cls) } as usize;
    let cls = String::from_utf16_lossy(&cls[..n]);
    matches!(cls.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

/// Holds the 1 ms system timer while an encoder runs.
///
/// At the default 15.6 ms tick, AMD's hardware encoder sometimes falls behind at
/// 60 fps and about one frame in five is dropped. An open audio stream hid this,
/// so it only showed up in captures without sound. See docs/TESTING.md.
pub struct FineTimer(());

impl FineTimer {
    pub fn new() -> Self {
        use windows::Win32::System::Threading::*;
        // Windows 11 may ignore the request while our window is hidden, unless
        // the process opts out.
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        unsafe {
            // Best effort: older systems may reject it.
            let _ = SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling,
                std::ptr::from_ref(&state).cast(), std::mem::size_of_val(&state) as u32);
            windows::Win32::Media::timeBeginPeriod(1);
        }
        FineTimer(())
    }
}

impl Drop for FineTimer {
    fn drop(&mut self) {
        unsafe { windows::Win32::Media::timeEndPeriod(1) };
    }
}

/// Best-effort EcoQoS for non-media work. Older systems may reject it.
pub fn eco_thread() {
    use windows::Win32::System::Threading::*;
    let state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    };
    unsafe {
        if let Err(e) = SetThreadInformation(GetCurrentThread(), ThreadPowerThrottling,
            std::ptr::from_ref(&state).cast(), std::mem::size_of_val(&state) as u32)
        {
            crate::info!("Thread EcoQoS unavailable: {}", e.message());
        }
    }
}

pub fn eco_ui() {
    use windows::Win32::System::Threading::*;
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    };
    unsafe {
        if let Err(e) = SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling,
            std::ptr::from_ref(&state).cast(), std::mem::size_of_val(&state) as u32)
        {
            crate::info!("UI EcoQoS unavailable: {}", e.message());
        }
    }
}
