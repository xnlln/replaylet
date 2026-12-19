//! System state used to pause instant replay when nobody can be playing:
//! session locked, display off (also covers modern-standby sleep), on battery,
//! and "is a fullscreen game/app in front".

use std::sync::Once;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::System::Power::{
    DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, GetSystemPowerStatus, POWERBROADCAST_SETTING, PowerSettingRegisterNotification,
    SYSTEM_POWER_STATUS,
};
use windows::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SESSION, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
use windows::Win32::UI::Shell::{QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_CALLBACK, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId,
};
use windows::core::PWSTR;

/// 0 = off, 1 = on, 2 = dimmed (GUID_CONSOLE_DISPLAY_STATE values).
static DISPLAY_STATE: AtomicU32 = AtomicU32::new(1);
static INIT: Once = Once::new();

unsafe extern "system" fn on_power_setting(_ctx: *const core::ffi::c_void, _ty: u32, setting: *const core::ffi::c_void) -> u32 {
    let s = setting as *const POWERBROADCAST_SETTING;
    if !s.is_null() {
        unsafe {
            if (*s).PowerSetting == GUID_CONSOLE_DISPLAY_STATE && (*s).DataLength >= 4 {
                let v = std::ptr::read_unaligned((*s).Data.as_ptr() as *const u32);
                DISPLAY_STATE.store(v, Ordering::SeqCst);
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
/// is in the foreground. Swift itself and the desktop don't count.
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
