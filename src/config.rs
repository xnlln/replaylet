//! Settings, persisted as a tiny `key=value` file at `%APPDATA%\Replaylet\replaylet.ini`
//! (or next to the exe when a `replaylet.ini` already exists there = portable mode).

use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    Performance,
    Balanced,
    Quality,
}

impl Preset {
    pub const ALL: [Preset; 3] = [Preset::Performance, Preset::Balanced, Preset::Quality];
    pub fn label(self) -> &'static str {
        match self {
            Preset::Performance => "Performance (fastest)",
            Preset::Balanced => "Balanced",
            Preset::Quality => "Quality",
        }
    }
    fn key(self) -> &'static str {
        match self {
            Preset::Performance => "performance",
            Preset::Balanced => "balanced",
            Preset::Quality => "quality",
        }
    }
    /// Value for CODECAPI_AVEncCommonQualityVsSpeed (0 = fastest, 100 = best).
    pub fn quality_vs_speed(self) -> u32 {
        match self {
            Preset::Performance => 0,
            Preset::Balanced => 50,
            Preset::Quality => 100,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    pub const ALL: [Codec; 2] = [Codec::H264, Codec::Hevc];
    pub fn label(self) -> &'static str {
        match self {
            Codec::H264 => "H.264 (plays everywhere)",
            Codec::Hevc => "HEVC / H.265 (≈35% smaller)",
        }
    }
    pub fn short(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
        }
    }
    fn key(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Hevc => "hevc",
        }
    }
}

/// What to capture. Windows are not persisted (handles change every run).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceSel {
    /// Index into the monitor list (0 = first enumerated monitor).
    Monitor(usize),
    Window { hwnd: isize, title: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub source: SourceSel,
    /// Output height: 720 or 1080.
    pub height: u32,
    /// 30 or 60.
    pub fps: u32,
    /// Video bitrate in kbps; 0 = automatic (recommended for res/fps).
    pub bitrate_kbps: u32,
    pub preset: Preset,
    pub system_audio: bool,
    pub microphone: bool,
    pub show_cursor: bool,
    pub output_dir: PathBuf,
    /// e.g. "F9", "Ctrl+Shift+KeyR".
    pub hotkey: String,
    pub minimize_to_tray: bool,
    /// Instant replay: keep the last `replay_secs` seconds encoded in memory.
    pub replay_enabled: bool,
    pub replay_secs: u32,
    /// Hotkey that saves the replay buffer as a clip, e.g. "Alt+F10".
    pub clip_hotkey: String,
    /// Play a sound when a clip is saved (useful in fullscreen games).
    pub clip_sound: bool,
    pub codec: Codec,
    /// Variable frame rate: skip frames when the screen did not change.
    pub vfr: bool,
    /// Pause instant replay while on battery power.
    pub pause_on_battery: bool,
    /// Run instant replay only while a fullscreen app/game is in front
    /// (and for 2 minutes after it leaves, so alt-tab doesn't drop the buffer).
    pub replay_games_only: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            source: SourceSel::Monitor(0),
            height: 1080,
            fps: 30,
            bitrate_kbps: 0,
            preset: Preset::Balanced,
            system_audio: true,
            microphone: false,
            show_cursor: true,
            output_dir: crate::util::default_output_dir(),
            hotkey: "F9".into(),
            minimize_to_tray: false,
            replay_enabled: true,
            replay_secs: 30,
            clip_hotkey: "Alt+F10".into(),
            clip_sound: true,
            codec: Codec::H264,
            vfr: true,
            pause_on_battery: false,
            replay_games_only: false,
        }
    }
}

/// Replay lengths offered in the UI (seconds).
pub const REPLAY_CHOICES: [u32; 6] = [10, 15, 30, 60, 120, 300];

/// Approximate RAM the replay buffer needs, in MB (video + audio, compressed).
pub fn replay_memory_mb(s: &Settings) -> u32 {
    let kbps = s.effective_kbps() + if s.system_audio || s.microphone { 192 } else { 0 };
    (kbps as u64 * (s.replay_secs as u64 + 2) / 8 / 1000) as u32
}

/// Recommended H.264 bitrate for screen content.
pub fn recommended_kbps(height: u32, fps: u32) -> u32 {
    match (height >= 1080, fps >= 60) {
        (true, false) => 8_000,
        (true, true) => 12_000,
        (false, false) => 5_000,
        (false, true) => 7_500,
    }
}

impl Settings {
    pub fn effective_kbps(&self) -> u32 {
        if self.bitrate_kbps == 0 {
            let k = recommended_kbps(self.height, self.fps);
            // HEVC reaches the same quality at roughly 2/3 of the H.264 bitrate.
            if self.codec == Codec::Hevc { k * 2 / 3 } else { k }
        } else {
            self.bitrate_kbps.clamp(500, 100_000)
        }
    }
}

pub fn config_path() -> PathBuf {
    let portable = crate::util::exe_dir().join("replaylet.ini");
    if portable.exists() {
        portable
    } else {
        crate::util::app_data_dir().join("replaylet.ini")
    }
}

pub fn load() -> Settings {
    match std::fs::read_to_string(config_path()) {
        Ok(text) => from_text(&text),
        Err(_) => Settings::default(),
    }
}

/// Parses the ini format. Also used over IPC, where a window source is
/// passed as `window_hwnd` / `window_title`.
pub fn from_text(text: &str) -> Settings {
    let mut s = Settings::default();
    let mut win: (Option<isize>, String) = (None, String::new());
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, v) = (k.trim(), v.trim());
        let b = v == "1" || v.eq_ignore_ascii_case("true");
        match k {
            "monitor" => {
                if let Ok(i) = v.parse() {
                    s.source = SourceSel::Monitor(i)
                }
            }
            "height" => s.height = if v == "720" { 720 } else { 1080 },
            "fps" => s.fps = if v == "60" { 60 } else { 30 },
            "bitrate_kbps" => s.bitrate_kbps = v.parse().unwrap_or(0),
            "preset" => {
                s.preset = Preset::ALL.into_iter().find(|p| p.key() == v).unwrap_or(Preset::Balanced)
            }
            "system_audio" => s.system_audio = b,
            "microphone" => s.microphone = b,
            "show_cursor" => s.show_cursor = b,
            "output_dir" if !v.is_empty() => s.output_dir = PathBuf::from(v),
            "hotkey" if !v.is_empty() => s.hotkey = v.to_string(),
            "minimize_to_tray" => s.minimize_to_tray = b,
            "replay_enabled" => s.replay_enabled = b,
            "replay_secs" => s.replay_secs = v.parse::<u32>().unwrap_or(30).clamp(5, 600),
            "clip_hotkey" => s.clip_hotkey = v.to_string(),
            "clip_sound" => s.clip_sound = b,
            "codec" => s.codec = Codec::ALL.into_iter().find(|c| c.key() == v).unwrap_or(Codec::H264),
            "vfr" => s.vfr = b,
            "pause_on_battery" => s.pause_on_battery = b,
            "replay_games_only" => s.replay_games_only = b,
            "window_hwnd" => win.0 = v.parse().ok(),
            "window_title" => win.1 = v.to_string(),
            _ => {}
        }
    }
    if let (Some(hwnd), title) = win {
        s.source = SourceSel::Window { hwnd, title };
    }
    s
}

pub fn save(s: &Settings) -> std::io::Result<()> {
    std::fs::write(config_path(), to_text(s, false))
}

/// Serializes settings; `with_window` adds the (non-persistent) window source.
pub fn to_text(s: &Settings, with_window: bool) -> String {
    let monitor = match s.source {
        SourceSel::Monitor(i) => i,
        SourceSel::Window { .. } => 0,
    };
    let mut t = format!(
        "# Replaylet screen recorder settings\nmonitor={monitor}\nheight={}\nfps={}\nbitrate_kbps={}\npreset={}\ncodec={}\nvfr={}\nsystem_audio={}\nmicrophone={}\nshow_cursor={}\noutput_dir={}\nhotkey={}\nminimize_to_tray={}\nreplay_enabled={}\nreplay_secs={}\nclip_hotkey={}\nclip_sound={}\npause_on_battery={}\nreplay_games_only={}\n",
        s.height,
        s.fps,
        s.bitrate_kbps,
        s.preset.key(),
        s.codec.key(),
        s.vfr as u8,
        s.system_audio as u8,
        s.microphone as u8,
        s.show_cursor as u8,
        s.output_dir.display(),
        s.hotkey,
        s.minimize_to_tray as u8,
        s.replay_enabled as u8,
        s.replay_secs,
        s.clip_hotkey,
        s.clip_sound as u8,
        s.pause_on_battery as u8,
        s.replay_games_only as u8,
    );
    if let (true, SourceSel::Window { hwnd, title }) = (with_window, &s.source) {
        t.push_str(&format!("window_hwnd={hwnd}\nwindow_title={}\n", title.replace(['\n', '\r'], " ")));
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_a_round_trip() {
        let s = Settings {
            source: SourceSel::Window { hwnd: 4242, title: "a = b".into() },
            height: 720,
            fps: 60,
            bitrate_kbps: 9_500,
            preset: Preset::Quality,
            system_audio: false,
            microphone: true,
            show_cursor: false,
            output_dir: PathBuf::from(r"D:\clips = best"),
            hotkey: "Ctrl+Shift+KeyR".into(),
            minimize_to_tray: true,
            replay_enabled: false,
            replay_secs: 120,
            clip_hotkey: "F8".into(),
            clip_sound: false,
            codec: Codec::Hevc,
            vfr: false,
            pause_on_battery: true,
            replay_games_only: true,
        };
        assert_eq!(from_text(&to_text(&s, true)), s);
        // The file never stores a window: its handle is meaningless next time.
        assert_eq!(from_text(&to_text(&s, false)).source, SourceSel::Monitor(0));
        assert_eq!(from_text(&to_text(&Settings::default(), false)), Settings::default());
    }

    #[test]
    fn a_damaged_file_falls_back_to_safe_values() {
        assert_eq!(from_text("\u{0}garbage\n=\nnope=1\nheight=banana"), Settings::default());
        let s = from_text("replay_secs=999999\nbitrate_kbps=-5\nfps=1000\noutput_dir=\nhotkey=");
        assert_eq!((s.replay_secs, s.bitrate_kbps, s.fps), (600, 0, 30));
        assert_eq!(s.output_dir, Settings::default().output_dir);
        assert_eq!(s.hotkey, "F9");
    }

    #[test]
    fn hevc_uses_two_thirds_of_the_automatic_bitrate_only() {
        let mut s = Settings { fps: 60, codec: Codec::Hevc, ..Default::default() };
        assert_eq!(s.effective_kbps(), 8_000);
        s.bitrate_kbps = 12_000;
        assert_eq!(s.effective_kbps(), 12_000);
    }
}
