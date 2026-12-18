//! Settings, persisted as a tiny `key=value` file at `%APPDATA%\Swift\swift.ini`
//! (or next to the exe when a `swift.ini` already exists there = portable mode).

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
        }
    }
}

/// Recommended H.264 bitrate for screen content.
/// Replay lengths offered in the UI (seconds).
pub const REPLAY_CHOICES: [u32; 6] = [10, 15, 30, 60, 120, 300];

/// Approximate RAM the replay buffer needs, in MB (video + audio, compressed).
pub fn replay_memory_mb(s: &Settings) -> u32 {
    let kbps = s.effective_kbps() + if s.system_audio || s.microphone { 192 } else { 0 };
    (kbps as u64 * (s.replay_secs as u64 + 2) / 8 / 1000) as u32
}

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
            recommended_kbps(self.height, self.fps)
        } else {
            self.bitrate_kbps.clamp(500, 100_000)
        }
    }
}

pub fn config_path() -> PathBuf {
    let portable = crate::util::exe_dir().join("swift.ini");
    if portable.exists() {
        portable
    } else {
        crate::util::app_data_dir().join("swift.ini")
    }
}

pub fn load() -> Settings {
    let mut s = Settings::default();
    let Ok(text) = std::fs::read_to_string(config_path()) else {
        return s;
    };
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
            _ => {}
        }
    }
    s
}

pub fn save(s: &Settings) -> std::io::Result<()> {
    let monitor = match s.source {
        SourceSel::Monitor(i) => i,
        SourceSel::Window { .. } => 0,
    };
    let text = format!(
        "# Swift screen recorder settings\nmonitor={monitor}\nheight={}\nfps={}\nbitrate_kbps={}\npreset={}\nsystem_audio={}\nmicrophone={}\nshow_cursor={}\noutput_dir={}\nhotkey={}\nminimize_to_tray={}\nreplay_enabled={}\nreplay_secs={}\nclip_hotkey={}\nclip_sound={}\n",
        s.height,
        s.fps,
        s.bitrate_kbps,
        s.preset.key(),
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
    );
    std::fs::write(config_path(), text)
}
