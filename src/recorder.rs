//! Controller + capture/encode pipeline.
//!
//! One pipeline (capture → GPU convert → H.264/AAC encoders → packet hub)
//! runs while Instant Replay is on or a recording is active. Recording and
//! "save clip" are both just consumers of the same encoded packets, so doing
//! both at once costs nothing extra.
//!
//! A dedicated controller thread owns the pipeline and is driven by commands
//! (UI button, global hotkeys, tray menu), so everything keeps working while
//! the window is minimized or hidden in the tray.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFShutdown, MFStartup};
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindow, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
};

use crate::aenc::AacEncoder;
use crate::capture::{self, Capturer, Target};
use crate::config::{Codec, Preset, Settings, SourceSel};
use crate::gpu::Gpu;
use crate::mfutil::Formats;
use crate::mux::unique_path;
use crate::replay::{self, HubMsg, RecResult};
use crate::util::{Ctx, Res, SendBox, qpc_100ns};
use crate::venc::{VencConfig, VideoEncoder};

/// Our own top-level window (set by the UI), excluded from display capture.
pub static OWN_HWND: AtomicIsize = AtomicIsize::new(0);
/// Process id of the separate UI process (ignored by game detection).
pub static UI_PID: AtomicU32 = AtomicU32::new(0);

/// With "only while a game runs": keep the buffer this long after the game
/// leaves the foreground, so alt-tabbing never throws away the replay.
const GAME_GRACE: Duration = Duration::from_secs(120);
const WAIT_GAME: &str = "waiting for a fullscreen game";

/// State shared by the threads of one pipeline.
#[derive(Default)]
pub struct RecShared {
    pub stop: AtomicBool,
    pub frames: AtomicU64,
    pub dropped: AtomicU64,
    /// Ask the video encoder for an IDR frame (recording start).
    pub force_key: AtomicBool,
    /// How much replay is currently buffered, in ms.
    pub buffered_ms: AtomicI64,
    pub ring_bytes: AtomicU64,
    /// Why the pipeline ended on its own (text, is_error).
    pub ended: Mutex<Option<(String, bool)>>,
    /// Non-fatal notice for the status line.
    pub notice: Mutex<Option<String>>,
}

impl RecShared {
    /// Ends the pipeline from a worker thread (window closed, device lost...).
    pub fn finish(&self, msg: &str, is_error: bool) {
        if is_error {
            crate::error!("{msg}");
        } else {
            crate::info!("{msg}");
        }
        if let Ok(mut g) = self.ended.lock() {
            if g.is_none() {
                *g = Some((msg.to_string(), is_error));
            }
        }
        self.stop.store(true, Ordering::SeqCst);
    }
    pub fn note(&self, msg: &str) {
        if let Ok(mut g) = self.notice.lock() {
            *g = Some(msg.to_string());
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecState {
    Idle,
    Starting,
    Recording,
    Stopping,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub state: RecState,
    pub started: Option<Instant>,
    pub message: String,
    pub is_error: bool,
    pub encoder: String,
    pub last_file: Option<PathBuf>,
    pub frames: u64,
    pub dropped: u64,
    pub out_size: (u32, u32),
    /// Instant replay buffer is running.
    pub replay_active: bool,
    pub replay_buffered: f32,
    pub ring_bytes: u64,
    /// Why instant replay is paused (screen locked, on battery, ...).
    pub replay_paused: Option<String>,
    pub saving_clip: bool,
    /// The pipeline is capturing a display (the UI hides itself from capture).
    pub capturing_display: bool,
}

impl Default for Status {
    fn default() -> Self {
        Status {
            state: RecState::Idle,
            started: None,
            message: "Ready.".into(),
            is_error: false,
            encoder: String::new(),
            last_file: None,
            frames: 0,
            dropped: 0,
            out_size: (0, 0),
            replay_active: false,
            replay_buffered: 0.0,
            ring_bytes: 0,
            replay_paused: None,
            saving_clip: false,
            capturing_display: false,
        }
    }
}

pub enum Command {
    Start,
    Stop,
    Toggle,
    SaveClip,
    /// Settings were edited (applied after a short quiet period).
    SettingsChanged,
    PowerChanged,
    ForegroundChanged,
    Quit,
    /// Internal: a clip writer finished.
    ClipDone(Res<(PathBuf, f64)>),
}

pub type Notify = Arc<dyn Fn() + Send + Sync>;

pub struct Controller {
    tx: Sender<Command>,
    pub status: Arc<Mutex<Status>>,
    pub settings: Arc<Mutex<Settings>>,
    thread: Option<JoinHandle<()>>,
}

impl Controller {
    pub fn spawn(settings: Settings, notify: Notify) -> Controller {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let settings = Arc::new(Mutex::new(settings));
        let (st, se, tx2) = (status.clone(), settings.clone(), tx.clone());
        let thread = std::thread::Builder::new()
            .name("replaylet-controller".into())
            .spawn(move || Ctl::new(st, se, notify, tx2).run(rx))
            .ok();
        Controller { tx, status, settings, thread }
    }

    pub fn sender(&self) -> Sender<Command> {
        self.tx.clone()
    }

    pub fn send(&self, c: Command) {
        let _ = self.tx.send(c);
    }

    pub fn status(&self) -> Status {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// Stops any recording (finalizing the file) and ends the controller thread.
    pub fn shutdown(&mut self) {
        let _ = self.tx.send(Command::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Pipeline-relevant settings: a change here restarts the pipeline.
#[derive(Clone, PartialEq, Debug)]
struct PipeCfg {
    source: SourceSel,
    height: u32,
    fps: u32,
    kbps: u32,
    preset: Preset,
    codec: Codec,
    vfr: bool,
    system_audio: bool,
    microphone: bool,
    show_cursor: bool,
}

impl PipeCfg {
    fn from(s: &Settings) -> PipeCfg {
        PipeCfg {
            source: s.source.clone(),
            height: s.height,
            fps: s.fps,
            kbps: s.effective_kbps(),
            preset: s.preset,
            codec: s.codec,
            vfr: s.vfr,
            system_audio: s.system_audio,
            microphone: s.microphone,
            show_cursor: s.show_cursor,
        }
    }
}

struct Ctl {
    status: Arc<Mutex<Status>>,
    settings: Arc<Mutex<Settings>>,
    notify: Notify,
    events: Sender<Command>,
    pipe: Option<Pipeline>,
    prepared: Option<Prepared>,
    recording: bool,
    settings_dirty: Option<Instant>,
    retry_at: Option<Instant>,
    retries: u32,
    /// Why replay is paused right now (None = it may run).
    paused: Option<String>,
    in_game: bool,
    grace_until: Option<Instant>,
    pause_check: Option<Instant>,
    /// Replay failed to start with the current settings; wait for a change.
    replay_failed: bool,
}

impl Ctl {
    fn new(status: Arc<Mutex<Status>>, settings: Arc<Mutex<Settings>>, notify: Notify, events: Sender<Command>) -> Ctl {
        Ctl {
            status,
            settings,
            notify,
            events,
            pipe: None,
            prepared: None,
            recording: false,
            settings_dirty: None,
            retry_at: None,
            retries: 0,
            paused: None,
            in_game: false,
            grace_until: None,
            pause_check: None,
            replay_failed: false,
        }
    }

    fn settings(&self) -> Settings {
        self.settings.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn set(&self, f: impl FnOnce(&mut Status)) {
        if let Ok(mut s) = self.status.lock() {
            f(&mut s);
        }
        (self.notify)();
    }

    fn run(mut self, rx: Receiver<Command>) {
        crate::util::com_init_mta();
        if let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) } {
            self.set(|s| {
                s.message = format!("Media Foundation is not available: {}", e.message());
                s.is_error = true;
            });
        }
        crate::power::eco_thread();
        crate::power::init();
        self.check_pause(true);
        if self.settings().replay_enabled {
            self.apply_settings();
        }
        loop {
            // With no pipeline or pending deadline, sleep until a command or
            // OS notification. Only an active pipeline needs live stats.
            let deadline = [
                self.pipe.as_ref().map(|_| Instant::now() + Duration::from_millis(250)),
                self.settings_dirty.filter(|_| !self.recording).map(|t| t + Duration::from_millis(700)),
                self.retry_at.filter(|_| !self.recording),
                self.pause_check,
            ].into_iter().flatten().min();
            let cmd = match deadline {
                Some(t) => rx.recv_timeout(t.saturating_duration_since(Instant::now())),
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match cmd {
                Ok(Command::Start) => self.start_recording(),
                Ok(Command::Stop) => self.stop_recording(),
                Ok(Command::Toggle) => {
                    if self.recording {
                        self.stop_recording()
                    } else {
                        self.start_recording()
                    }
                }
                Ok(Command::PowerChanged) => self.pause_check = Some(Instant::now()),
                Ok(Command::ForegroundChanged) => {
                    crate::power::game_event_received();
                    // Coalesce resize bursts and give the shell time to settle.
                    let t = Instant::now() + Duration::from_millis(180);
                    self.pause_check = Some(self.pause_check.map_or(t, |old| old.min(t)));
                }
                Ok(Command::SaveClip) => self.save_clip(),
                Ok(Command::SettingsChanged) => self.settings_dirty = Some(Instant::now()),
                Ok(Command::ClipDone(r)) => self.clip_done(r),
                Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
            // Apply edited settings once the user stops fiddling (and not mid-recording).
            if let Some(t) = self.settings_dirty {
                if !self.recording && t.elapsed() >= Duration::from_millis(700) {
                    self.settings_dirty = None;
                    self.retries = 0;
                    self.replay_failed = false;
                    self.check_pause(true);
                    self.apply_settings();
                }
            }
            if let Some(t) = self.retry_at {
                if Instant::now() >= t && !self.recording {
                    self.retry_at = None;
                    crate::info!("restarting instant replay (attempt {})", self.retries);
                    self.apply_settings();
                }
            }
            self.check_pause(false);
            self.poll_pipeline();
        }
        if self.recording {
            self.stop_recording();
        }
        if let Some(p) = self.pipe.take() {
            p.stop();
        }
        drop(self.prepared.take());
        unsafe {
            let _ = MFShutdown();
        }
    }

    fn want_replay(&self, s: &Settings) -> bool {
        s.replay_enabled && self.paused.is_none() && !self.replay_failed
    }

    /// Why replay should not run right now. Lock / display-off / battery
    /// apply at once; "games only" keeps running for GAME_GRACE after the
    /// game leaves the foreground (restarting capture mid-match would stutter).
    fn pause_reason(&mut self, s: &Settings) -> Option<String> {
        if !s.replay_enabled || !s.replay_games_only {
            self.in_game = false;
            self.grace_until = None;
        }
        if !s.replay_enabled {
            return None;
        }
        if crate::power::session_locked() {
            return Some("screen locked".into());
        }
        if crate::power::display_off() {
            return Some("display off".into());
        }
        if s.pause_on_battery && crate::power::on_battery() {
            return Some("on battery".into());
        }
        if s.replay_games_only && !self.game_in_grace(crate::power::fullscreen_app(), Instant::now()) {
            return Some(WAIT_GAME.into());
        }
        None
    }

    /// Start the grace timer when the game leaves the foreground, even if
    /// the previous notification was several hours ago.
    fn game_in_grace(&mut self, active: bool, now: Instant) -> bool {
        if active {
            self.grace_until = None;
        } else if self.in_game {
            self.grace_until = Some(now + GAME_GRACE);
        }
        self.in_game = active;
        self.grace_until = self.grace_until.filter(|&end| end > now);
        active || self.grace_until.is_some()
    }

    fn check_pause(&mut self, force: bool) {
        let now = Instant::now();
        if !force && self.pause_check.is_none_or(|t| t > now) {
            return;
        }
        let s = self.settings();
        let reason = self.pause_reason(&s);
        self.pause_check = self.grace_until.filter(|&t| t > now);
        if s.replay_enabled && crate::power::needs_poll(s.pause_on_battery, s.replay_games_only) {
            let fallback = now + Duration::from_secs(1);
            self.pause_check = Some(self.pause_check.map_or(fallback, |t| t.min(fallback)));
        }
        if reason != self.paused {
            match &reason {
                Some(r) => crate::info!("instant replay paused: {r}"),
                None => crate::info!("instant replay resumed"),
            }
            self.paused = reason;
            if !force && !self.recording && self.settings_dirty.is_none() {
                self.apply_settings();
            } else {
                self.update_replay_status(&s);
            }
        }
    }

    /// Makes the running pipeline match the settings and pause state.
    fn apply_settings(&mut self) {
        let s = self.settings();
        let want = PipeCfg::from(&s);
        let replay = self.want_replay(&s);
        if let Some(p) = &self.pipe {
            let _ = p.hub.send(HubMsg::SetKeep(if s.replay_enabled { s.replay_secs } else { 0 }));
            if self.recording || (p.cfg == want && replay) {
                // Keep it (a recording finishes with the settings it started with).
                self.update_replay_status(&s);
                return;
            }
            if let Some(p) = self.pipe.take() {
                p.stop();
            }
        }
        if !replay {
            // Holding an encoder while paused costs memory and an encoder
            // session. Opt in only for games-only mode, never lock/display off.
            if self.paused.as_deref() != Some(WAIT_GAME) || std::env::var_os("REPLAYLET_PREWARM").is_none() {
                self.prepared = None;
            } else if self.prepared.as_ref().is_none_or(|p| p.cfg != want) {
                self.prepared = None;
                match Prepared::new(&s) {
                    Ok(p) => {
                        crate::info!("game replay encoder prepared");
                        self.prepared = Some(p);
                    }
                    Err(e) => crate::warn!("encoder preparation skipped: {e}"),
                }
            }
        } else {
            match Pipeline::start(&s, self.events.clone(), self.prepared.take()) {
                Ok(p) => {
                    let (enc, size, disp) = (p.encoder.clone(), p.size, p.excluded_display);
                    self.pipe = Some(p);
                    self.set(|st| {
                        st.encoder = enc;
                        st.out_size = size;
                        st.capturing_display = disp;
                        if !st.is_error || st.message.contains("replay") {
                            st.message = format!("Instant replay on — press {} to save the last {} s.", label(&s.clip_hotkey), s.replay_secs);
                            st.is_error = false;
                        }
                    });
                }
                Err(e) => {
                    self.replay_failed = true;
                    self.set(|st| {
                        st.message = format!("Instant replay could not start: {e}");
                        st.is_error = true;
                    });
                }
            }
        }
        self.update_replay_status(&s);
    }

    fn update_replay_status(&self, s: &Settings) {
        let active = s.replay_enabled && self.pipe.is_some();
        let paused = if s.replay_enabled && !active { self.paused.clone() } else { None };
        let disp = self.pipe.as_ref().map(|p| p.excluded_display).unwrap_or(false);
        self.set(|st| {
            st.replay_active = active;
            if !active {
                st.ring_bytes = 0;
                st.replay_buffered = 0.0;
            }
            st.replay_paused = paused;
            st.capturing_display = disp;
        });
    }

    fn ensure_pipeline(&mut self, s: &Settings) -> Res<()> {
        let want = PipeCfg::from(s);
        if self.pipe.as_ref().map(|p| p.cfg != want).unwrap_or(false) {
            if let Some(p) = self.pipe.take() {
                p.stop();
            }
        }
        if self.pipe.is_none() {
            let p = Pipeline::start(s, self.events.clone(), self.prepared.take())?;
            let _ = p.hub.send(HubMsg::SetKeep(if s.replay_enabled { s.replay_secs } else { 0 }));
            let (enc, size, disp) = (p.encoder.clone(), p.size, p.excluded_display);
            self.pipe = Some(p);
            self.set(|st| {
                st.encoder = enc;
                st.out_size = size;
                st.capturing_display = disp;
            });
        }
        Ok(())
    }

    fn start_recording(&mut self) {
        if self.recording {
            return;
        }
        let s = self.settings();
        self.set(|st| {
            st.state = RecState::Starting;
            st.message = "Starting…".into();
            st.is_error = false;
        });
        let r = check_writable(&s.output_dir).and_then(|_| self.ensure_pipeline(&s));
        match r {
            Ok(()) => {
                let p = self.pipe.as_ref().unwrap();
                let path = unique_path(&s.output_dir, "Recording");
                let from = qpc_100ns() - p.t0;
                let _ = p.hub.send(HubMsg::StartRecording { path: path.clone(), from });
                self.recording = true;
                crate::info!("recording to {}", path.display());
                let msg = format!(
                    "Recording {}×{} @ {} fps, {} kbps → {}",
                    p.size.0,
                    p.size.1,
                    s.fps,
                    s.effective_kbps(),
                    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
                );
                self.set(|st| {
                    st.state = RecState::Recording;
                    st.started = Some(Instant::now());
                    st.message = msg;
                });
            }
            Err(e) => {
                crate::error!("start failed: {e}");
                self.set(|st| {
                    st.state = RecState::Idle;
                    st.started = None;
                    st.message = e;
                    st.is_error = true;
                });
            }
        }
        self.update_replay_status(&s);
    }

    fn stop_recording(&mut self) {
        if !self.recording {
            return;
        }
        self.recording = false;
        self.set(|st| {
            st.state = RecState::Stopping;
            st.message = "Finalizing file…".into();
        });
        let s = self.settings();
        let result = match &self.pipe {
            Some(p) => {
                let (tx, rx) = mpsc::channel();
                let _ = p.hub.send(HubMsg::StopRecording(tx));
                rx.recv_timeout(Duration::from_secs(20)).ok().flatten()
            }
            None => None,
        };
        self.report_recording(result, None);
        self.check_pause(true);
        // Stops the pipeline if replay is off/paused, or applies settings
        // edited during the recording.
        self.settings_dirty = None;
        self.replay_failed = false;
        self.apply_settings();
        self.update_replay_status(&s);
    }

    fn report_recording(&self, result: Option<RecResult>, ended: Option<(String, bool)>) {
        self.set(|st| {
            st.state = RecState::Idle;
            st.started = None;
            match (result, ended) {
                (Some((path, Ok(()), frames)), ended) => {
                    crate::info!("saved {} ({frames} frames)", path.display());
                    let prefix = ended.as_ref().map(|(m, _)| format!("{m} ")).unwrap_or_default();
                    st.message = format!("{prefix}Saved {}", path.display());
                    st.is_error = ended.map(|(_, e)| e).unwrap_or(false);
                    st.last_file = Some(path);
                }
                (Some((_, Err(e), _)), _) => {
                    crate::error!("recording failed: {e}");
                    st.message = e;
                    st.is_error = true;
                }
                (None, Some((m, e))) => {
                    st.message = m;
                    st.is_error = e;
                }
                (None, None) => {
                    st.message = "Recording stopped.".into();
                }
            }
        });
    }

    fn save_clip(&mut self) {
        let s = self.settings();
        let Some(p) = self.pipe.as_ref().filter(|_| s.replay_enabled) else {
            let msg = match &self.paused {
                Some(r) if s.replay_enabled => format!("Instant replay is paused ({r}) — nothing to save."),
                _ => "Instant replay is off — turn it on to save clips.".into(),
            };
            if s.clip_sound {
                beep(false);
            }
            self.set(|st| {
                st.message = msg;
                st.is_error = true;
            });
            return;
        };
        if let Err(e) = check_writable(&s.output_dir) {
            if s.clip_sound {
                beep(false);
            }
            self.set(|st| {
                st.message = e;
                st.is_error = true;
            });
            return;
        }
        let path = unique_path(&s.output_dir, "Clip");
        let _ = p.hub.send(HubMsg::SaveClip { path, secs: s.replay_secs });
        self.set(|st| st.saving_clip = true);
    }

    fn clip_done(&mut self, r: Res<(PathBuf, f64)>) {
        let sound = self.settings().clip_sound;
        match r {
            Ok((path, secs)) => {
                if sound {
                    beep(true);
                }
                self.set(|st| {
                    st.saving_clip = false;
                    st.message = format!("Clip saved ({secs:.0} s): {}", path.display());
                    st.is_error = false;
                    st.last_file = Some(path);
                });
            }
            Err(e) => {
                crate::error!("clip failed: {e}");
                if sound {
                    beep(false);
                }
                self.set(|st| {
                    st.saving_clip = false;
                    st.message = format!("Clip failed: {e}");
                    st.is_error = true;
                });
            }
        }
    }

    /// Live stats, and teardown when a worker ended the pipeline (error, window closed).
    fn poll_pipeline(&mut self) {
        let Some(p) = &self.pipe else { return };
        let frames = p.shared.frames.load(Ordering::Relaxed);
        let dropped = p.shared.dropped.load(Ordering::Relaxed);
        let buffered = p.shared.buffered_ms.load(Ordering::Relaxed) as f32 / 1000.0;
        let notice = p.shared.notice.lock().ok().and_then(|mut n| n.take());
        let failed = p.shared.stop.load(Ordering::SeqCst);
        // Stats change constantly: store them quietly (the UI polls while it
        // shows them) and only wake the UI for a new notice.
        let wake = notice.is_some();
        if let Ok(mut st) = self.status.lock() {
            st.frames = frames;
            st.dropped = dropped;
            st.replay_buffered = buffered;
            st.ring_bytes = p.shared.ring_bytes.load(Ordering::Relaxed);
            if let Some(n) = notice {
                st.message = n;
            }
        }
        if wake {
            (self.notify)();
        }
        if !failed {
            if self.retries > 0 && frames > 0 && buffered > 30.0 {
                self.retries = 0; // healthy again
            }
            return;
        }
        let p = self.pipe.take().unwrap();
        let ended = p.shared.ended.lock().ok().and_then(|g| g.clone());
        let rec = if self.recording {
            self.recording = false;
            let (tx, rx) = mpsc::channel();
            let _ = p.hub.send(HubMsg::StopRecording(tx));
            rx.recv_timeout(Duration::from_secs(20)).ok().flatten()
        } else {
            None
        };
        p.stop();
        self.report_recording(rec, ended.clone());
        // Device loss etc.: retry instant replay a few times. A closed window is final.
        let s = self.settings();
        if s.replay_enabled && ended.map(|(_, e)| e).unwrap_or(true) && self.retries < 3 {
            self.retries += 1;
            self.retry_at = Some(Instant::now() + Duration::from_secs(3));
        }
        self.update_replay_status(&s);
    }
}

fn label(hotkey: &str) -> String {
    hotkey.replace("Key", "")
}

fn beep(ok: bool) {
    use windows::Win32::System::Diagnostics::Debug::MessageBeep;
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONASTERISK, MB_ICONHAND};
    unsafe {
        let _ = MessageBeep(if ok { MB_ICONASTERISK } else { MB_ICONHAND });
    }
}

fn resolve_target(sel: &SourceSel) -> Res<Target> {
    match sel {
        SourceSel::Monitor(i) => {
            let mons = crate::sources::monitors();
            let m = mons.get(*i).or_else(|| mons.first()).ok_or("No display found to record.")?;
            Ok(Target::Monitor(m.handle))
        }
        SourceSel::Window { hwnd, title } => {
            if unsafe { IsWindow(Some(HWND(*hwnd as _))) }.as_bool() {
                Ok(Target::Window(*hwnd))
            } else {
                Err(format!("The window \"{title}\" no longer exists. Pick another source."))
            }
        }
    }
}

fn check_writable(dir: &PathBuf) -> Res<()> {
    std::fs::create_dir_all(dir).map_err(|e| format!("Cannot create output folder {}: {e}", dir.display()))?;
    let probe = dir.join(".replaylet_write_test");
    std::fs::write(&probe, b"ok").map_err(|e| format!("Output folder is not writable ({}): {e}", dir.display()))?;
    let _ = std::fs::remove_file(probe);
    Ok(())
}

/// Optional startup work for games-only replay. No capture session, frame
/// pool or audio client is opened until replay actually starts.
struct Prepared {
    cfg: PipeCfg,
    size: (u32, u32),
    encoder: VideoEncoder,
    gpu: Gpu,
}

fn open_encoder(gpu: &Gpu, s: &Settings, (width, height): (u32, u32)) -> Res<VideoEncoder> {
    VideoEncoder::new(gpu, &VencConfig {
        width, height, fps: s.fps, kbps: s.effective_kbps(), preset: s.preset, codec: s.codec,
    })
}

impl Prepared {
    fn new(s: &Settings) -> Res<Self> {
        let item = capture::create_item(resolve_target(&s.source)?)?;
        let src = item.Size().ctx("capture source size")?;
        let size = capture::output_size(src.Width, src.Height, s.height);
        let gpu = Gpu::new()?;
        let encoder = open_encoder(&gpu, s, size)?;
        Ok(Self { cfg: PipeCfg::from(s), size, encoder, gpu })
    }
}

/// Capture + encode threads feeding the packet hub.
pub struct Pipeline {
    shared: Arc<RecShared>,
    hub: Sender<HubMsg>,
    capture: Option<JoinHandle<()>>,
    audio: Option<JoinHandle<()>>,
    venc: Option<JoinHandle<()>>,
    hub_thread: Option<JoinHandle<()>>,
    cfg: PipeCfg,
    t0: i64,
    excluded_self: bool,
    /// Capturing a display (our window should be hidden from capture).
    pub excluded_display: bool,
    pub encoder: String,
    pub size: (u32, u32),
}

impl Pipeline {
    fn start(s: &Settings, events: Sender<Command>, prepared: Option<Prepared>) -> Res<Pipeline> {
        if !capture::is_supported() {
            return Err("Screen capture (Windows.Graphics.Capture) is not supported on this system.".into());
        }
        let target = resolve_target(&s.source)?;
        let mut stamp = Instant::now();
        let mut phase = |label: &str| {
            use windows::Win32::System::{ProcessStatus::*, Threading::GetCurrentProcess};
            let elapsed = stamp.elapsed().as_secs_f64() * 1000.;
            let mut m = PROCESS_MEMORY_COUNTERS_EX::default();
            let size = std::mem::size_of_val(&m) as u32;
            m.cb = size;
            let result = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), std::ptr::from_mut(&mut m).cast(), size) };
            if result.is_ok() {
                crate::info!("startup {label}: {elapsed:.2} ms, {:.1} MiB private", m.PrivateUsage as f64 / 1048576.);
            } else {
                crate::info!("startup {label}: {elapsed:.2} ms");
            }
            stamp = Instant::now();
        };
        phase("base");
        let (gpu, prepared) = match prepared {
            Some(p) if p.cfg == PipeCfg::from(s) && unsafe { p.gpu.device.GetDeviceRemovedReason() }.is_ok() => {
                (p.gpu, Some((p.encoder, p.size)))
            }
            _ => (Gpu::new()?, None),
        };
        phase("device");
        let item = capture::create_item(target)?;
        let src = item.Size().ctx("capture source size")?;
        let (w, h) = capture::output_size(src.Width, src.Height, s.height);
        let audio = s.system_audio || s.microphone;
        crate::info!(
            "pipeline: source {:?} {}x{} -> {}x{} @{}fps {}kbps preset={:?} audio(sys={},mic={}) cursor={} gpu=\"{}\"",
            target, src.Width, src.Height, w, h, s.fps, s.effective_kbps(), s.preset, s.system_audio, s.microphone, s.show_cursor, gpu.adapter
        );

        phase("capture item");
        let venc = match prepared.filter(|(_, size)| *size == (w, h)) {
            Some((v, _)) => {
                crate::info!("using prepared encoder");
                v
            }
            None => open_encoder(&gpu, s, (w, h))?,
        };
        phase("encoder");
        let encoder = format!("{} ({}, {})", venc.name, venc.codec.short(), if venc.hardware { "hardware" } else { "software" });
        crate::info!("encoder selected: {encoder}");
        let aenc = if audio { Some(AacEncoder::new()?) } else { None };
        let formats = Formats {
            width: w,
            height: h,
            fps: s.fps,
            kbps: s.effective_kbps(),
            codec: venc.codec,
            video_header: Vec::new(),
            audio: aenc.as_ref().map(|a| a.user_data.clone()),
        };
        phase("audio");
        let capturer = Capturer::new(&gpu, item, s.show_cursor, w, h, s.fps, s.vfr)?;

        phase("WGC+allocator");
        // Keep our own window out of display captures.
        let mut excluded_self = false;
        let own = OWN_HWND.load(Ordering::SeqCst);
        if own != 0 && matches!(target, Target::Monitor(_)) {
            excluded_self = unsafe { SetWindowDisplayAffinity(HWND(own as _), WDA_EXCLUDEFROMCAPTURE) }.is_ok();
        }

        let shared = Arc::new(RecShared::default());
        // Bounded: if the encoder falls behind, frames are dropped; memory doesn't grow.
        let (frame_tx, frame_rx) = mpsc::sync_channel::<SendBox<windows::Win32::Media::MediaFoundation::IMFSample>>(4);
        let (hub_tx, hub_rx) = mpsc::channel::<HubMsg>();
        let t0 = qpc_100ns();
        let keep = if s.replay_enabled { s.replay_secs } else { 0 };

        let sh = shared.clone();
        let buffer = Arc::new(Mutex::new(replay::Buffer::new(formats, keep)));
        let output = replay::Output { buffer: buffer.clone(), writer: hub_tx.clone(), shared: shared.clone() };
        let hub_thread = std::thread::Builder::new()
            .name("replaylet-hub".into())
            .spawn(move || replay::run(hub_rx, buffer, events, sh))
            .map_err(|e| format!("Cannot start thread: {e}"))?;

        let (venc, sh, htx) = (SendBox(venc), shared.clone(), output.clone());
        let venc_thread = std::thread::Builder::new()
            .name("replaylet-encoder".into())
            .spawn(move || {
                crate::util::com_init_mta();
                let venc = venc;
                let _timer = crate::power::FineTimer::new();
                venc.0.run(frame_rx, htx, sh)
            })
            .map_err(|e| format!("Cannot start thread: {e}"))?;

        let audio_thread = match aenc {
            Some(a) => {
                let (a, sh, htx) = (SendBox(a), shared.clone(), output.clone());
                let (sys, mic) = (s.system_audio, s.microphone);
                std::thread::Builder::new()
                    .name("replaylet-audio".into())
                    .spawn(move || {
                        let a = a;
                        crate::audio::run(sys, mic, t0, sh, a.0, htx)
                    })
                    .ok()
            }
            None => None,
        };

        let (cap, sh) = (SendBox(capturer), shared.clone());
        let capture_thread = std::thread::Builder::new()
            .name("replaylet-capture".into())
            .spawn(move || {
                crate::util::com_init_mta();
                let cap = cap;
                cap.0.run(t0, sh, frame_tx)
            })
            .ok();
        if capture_thread.is_none() {
            shared.finish("Cannot start capture thread", true);
        }

        Ok(Pipeline {
            shared,
            hub: hub_tx,
            capture: capture_thread,
            audio: audio_thread,
            venc: Some(venc_thread),
            hub_thread: Some(hub_thread),
            cfg: PipeCfg::from(s),
            t0,
            excluded_self,
            excluded_display: matches!(target, Target::Monitor(_)),
            encoder,
            size: (w, h),
        })
    }

    /// Stops all threads (encoders drain first, so nothing is lost).
    fn stop(mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        for t in [self.capture.take(), self.audio.take(), self.venc.take()].into_iter().flatten() {
            let _ = t.join();
        }
        drop(self.hub);
        if let Some(t) = self.hub_thread.take() {
            let _ = t.join();
        }
        if self.excluded_self {
            let own = OWN_HWND.load(Ordering::SeqCst);
            unsafe {
                let _ = SetWindowDisplayAffinity(HWND(own as _), WDA_NONE);
            }
        }
        crate::info!(
            "pipeline stopped ({} frames, {} dropped)",
            self.shared.frames.load(Ordering::Relaxed),
            self.shared.dropped.load(Ordering::Relaxed)
        );
    }
}

/// Headless test, logs the outcome (exit code 0 = ok):
/// `replaylet.exe --selftest [seconds] [--clip SECS] [--fps N] [--height N]
///            [--window TITLE] [--mic] [--no-audio] [--out DIR]`
/// Without `--clip` it records `seconds`; with `--clip` it runs instant
/// replay for `seconds`, then saves a clip of the last SECS seconds.
pub fn selftest(args: &[String]) -> i32 {
    let mut s = crate::config::load();
    s.source = SourceSel::Monitor(0);
    let mut secs = 5u64;
    let mut clip: Option<u32> = None;
    let mut i = 0;
    while i < args.len() {
        let next = |i: &mut usize| {
            *i += 1;
            args.get(*i).cloned().unwrap_or_default()
        };
        match args[i].as_str() {
            "--fps" => s.fps = next(&mut i).parse().unwrap_or(30),
            "--height" => s.height = next(&mut i).parse().unwrap_or(1080),
            "--out" => s.output_dir = PathBuf::from(next(&mut i)),
            "--clip" => clip = next(&mut i).parse().ok(),
            "--window" => {
                let needle = next(&mut i).to_lowercase();
                match crate::sources::windows().into_iter().find(|w| w.title.to_lowercase().contains(&needle)) {
                    Some(w) => s.source = SourceSel::Window { hwnd: w.hwnd, title: w.title },
                    None => {
                        println!("no window title contains {needle:?}");
                        return 3;
                    }
                }
            }
            "--mic" => s.microphone = true,
            "--hevc" => s.codec = Codec::Hevc,
            "--h264" => s.codec = Codec::H264,
            "--cfr" => s.vfr = false,
            "--vfr" => s.vfr = true,
            "--no-audio" => {
                s.system_audio = false;
                s.microphone = false
            }
            v => {
                if let Ok(n) = v.parse() {
                    secs = n
                }
            }
        }
        i += 1;
    }
    s.replay_enabled = clip.is_some();
    if let Some(c) = clip {
        s.replay_secs = c;
        s.clip_sound = false;
    }
    crate::info!("selftest: {secs} s, clip={clip:?}");
    let mut ctl = Controller::spawn(s, Arc::new(|| {}));
    let wait = |ctl: &Controller, cond: &dyn Fn(&Status) -> bool, max: u64| {
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(max) {
            if cond(&ctl.status()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    };
    let ok = if clip.is_some() {
        wait(&ctl, &|st| st.replay_active || st.is_error, 10);
        std::thread::sleep(Duration::from_secs(secs));
        let before = ctl.status().last_file.clone();
        ctl.send(Command::SaveClip);
        wait(&ctl, &|st| st.last_file != before || (st.is_error && !st.saving_clip), 20) && !ctl.status().is_error
    } else {
        ctl.send(Command::Start);
        wait(&ctl, &|st| st.state == RecState::Recording || st.is_error, 10);
        std::thread::sleep(Duration::from_secs(secs));
        ctl.send(Command::Stop);
        wait(&ctl, &|st| st.state == RecState::Idle, 20) && !ctl.status().is_error
    };
    let st = ctl.status();
    let line = format!(
        "selftest: ok={ok} encoder=\"{}\" frames={} dropped={} buffered={:.1}s file={:?} message=\"{}\"",
        st.encoder, st.frames, st.dropped, st.replay_buffered, st.last_file, st.message
    );
    println!("{line}");
    crate::info!("{line}");
    ctl.shutdown();
    if ok { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grace_starts_on_focus_loss_and_does_not_slide() {
        let (tx, _) = mpsc::channel();
        let mut ctl = Ctl::new(Default::default(), Default::default(), Arc::new(|| {}), tx);
        let start = Instant::now();
        assert!(!ctl.game_in_grace(false, start));
        assert!(ctl.game_in_grace(true, start));
        let lost = start + Duration::from_secs(3600);
        assert!(ctl.game_in_grace(false, lost));
        assert!(ctl.game_in_grace(false, lost + Duration::from_secs(119)));
        assert!(!ctl.game_in_grace(false, lost + GAME_GRACE));
        assert!(ctl.game_in_grace(true, lost + GAME_GRACE));
        assert_eq!(ctl.grace_until, None);
    }
}
