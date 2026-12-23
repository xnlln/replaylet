//! Small Win32 helpers: clock, wide strings, paths, dates.

use std::path::PathBuf;
use std::sync::OnceLock;

use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// Wraps a value that is safe to move to another thread but whose type is not
/// marked `Send` (COM interfaces from the free-threaded MTA / agile WinRT objects).
pub struct SendBox<T>(pub T);
// SAFETY: only used for COM objects that live in the multithreaded apartment
// (Media Foundation, D3D11 with multithread protection, agile WinRT objects).
unsafe impl<T> Send for SendBox<T> {}

/// Current time on the QueryPerformanceCounter clock, in 100 ns units.
/// This is the same clock used by Windows.Graphics.Capture `SystemRelativeTime`
/// and by WASAPI's `qpcPosition`, so audio and video share one timeline.
pub fn qpc_100ns() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
        }
        f.max(1)
    });
    let mut c = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
    }
    (c / freq) * 10_000_000 + (c % freq) * 10_000_000 / freq
}

/// Local time formatted as `YYYY-MM-DD_HH-MM-SS`.
pub fn local_timestamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// `%APPDATA%\Replaylet` (created on demand). Falls back to the exe folder.
pub fn app_data_dir() -> PathBuf {
    let dir = std::env::var_os("APPDATA")
        .map(|p| PathBuf::from(p).join("Replaylet"))
        .unwrap_or_else(|| exe_dir());
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The user's Videos folder + `\Replaylet`.
pub fn default_output_dir() -> PathBuf {
    use windows::Win32::UI::Shell::{FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) {
            let s = p.to_string().unwrap_or_default();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as _));
            if !s.is_empty() {
                return PathBuf::from(s).join("Replaylet");
            }
        }
    }
    std::env::var_os("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Videos").join("Replaylet"))
        .unwrap_or_else(exe_dir)
}

/// Formats a duration in seconds as `HH:MM:SS`.
pub fn fmt_hms(secs: u64) -> String {
    format!("{:02}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60)
}

/// Initializes COM for the calling thread in the multithreaded apartment.
pub fn com_init_mta() {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        );
    }
}

/// Result type used across the app: errors are user-presentable strings.
pub type Res<T> = Result<T, String>;

/// Adds a human-readable context to a Windows error.
pub trait Ctx<T> {
    fn ctx(self, what: &str) -> Res<T>;
}

impl<T> Ctx<T> for windows::core::Result<T> {
    fn ctx(self, what: &str) -> Res<T> {
        self.map_err(|e| describe_error(what, &e))
    }
}

pub fn describe_error(what: &str, e: &windows::core::Error) -> String {
    use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET};
    let code = e.code();
    if code == DXGI_ERROR_DEVICE_REMOVED || code == DXGI_ERROR_DEVICE_RESET {
        return format!("{what}: the graphics device was lost (driver update/reset?)");
    }
    let msg = e.message();
    let msg = msg.trim();
    if msg.is_empty() {
        format!("{what} (0x{:08X})", code.0 as u32)
    } else {
        format!("{what}: {msg} (0x{:08X})", code.0 as u32)
    }
}
