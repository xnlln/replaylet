//! Tiny file logger: `%APPDATA%\Replaylet\replaylet.log`. No external crates.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

static LOG: Mutex<Option<File>> = Mutex::new(None);
static TAG: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

pub fn log_path() -> PathBuf {
    crate::util::app_data_dir().join("replaylet.log")
}

/// `tag` prefixes each line (e.g. "ui"); only the main process may truncate.
pub fn init(tag: &'static str, may_truncate: bool) {
    let _ = TAG.set(tag);
    let path = log_path();
    // Keep the log small: start fresh when it grows past 512 KB.
    let truncate = may_truncate && std::fs::metadata(&path).map(|m| m.len() > 512 * 1024).unwrap_or(false);
    let file = OpenOptions::new()
        .create(true)
        .append(!truncate)
        .write(true)
        .truncate(truncate)
        .open(&path)
        .ok();
    if let Ok(mut g) = LOG.lock() {
        *g = file;
    }
}

pub fn write(level: &str, msg: &str) {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    let line = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} [{level}]{} {msg}\n",
        t.wYear,
        t.wMonth,
        t.wDay,
        t.wHour,
        t.wMinute,
        t.wSecond,
        t.wMilliseconds,
        TAG.get().map(|t| if t.is_empty() { String::new() } else { format!(" [{t}]") }).unwrap_or_default()
    );
    #[cfg(debug_assertions)]
    eprint!("{line}");
    if let Ok(mut g) = LOG.lock() {
        if let Some(f) = g.as_mut() {
            let _ = f.write_all(line.as_bytes());
            let _ = f.flush();
        }
    }
}

#[macro_export]
macro_rules! info {
    ($($t:tt)*) => { $crate::log::write("INFO", &format!($($t)*)) };
}
#[macro_export]
macro_rules! warn {
    ($($t:tt)*) => { $crate::log::write("WARN", &format!($($t)*)) };
}
#[macro_export]
macro_rules! error {
    ($($t:tt)*) => { $crate::log::write("ERROR", &format!($($t)*)) };
}
