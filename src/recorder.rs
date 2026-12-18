//! Recording controller. A dedicated thread owns the active recording and is
//! driven by commands (UI button, global hotkey, tray menu), so recording
//! keeps working while the window is minimized or hidden, and slow work
//! (finalizing the MP4) never blocks the UI thread.
//!
//! Threads per recording: capture (WGC + GPU convert), audio (WASAPI + mix),
//! encoder (sink writer). They talk through one bounded channel.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFShutdown, MFStartup};
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindow, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
};

use crate::capture::{self, Capturer, Target};
use crate::config::{Settings, SourceSel};
use crate::encoder::{EncMsg, Encoder, EncoderConfig, unique_path};
use crate::gpu::Gpu;
use crate::util::{Ctx, Res, SendBox, qpc_100ns};

/// Our own top-level window (set by the UI), excluded from monitor capture.
pub static OWN_HWND: AtomicIsize = AtomicIsize::new(0);

/// State shared by the threads of one recording.
#[derive(Default)]
pub struct RecShared {
    pub stop: AtomicBool,
    pub frames: AtomicU64,
    pub dropped: AtomicU64,
    /// Why the recording ended on its own (text, is_error).
    pub ended: Mutex<Option<(String, bool)>>,
    /// Non-fatal notice for the status line.
    pub notice: Mutex<Option<String>>,
}

impl RecShared {
    /// Ends the recording from a worker thread (window closed, device lost...).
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
        }
    }
}

#[derive(Debug)]
pub enum Command {
    Start,
    Stop,
    Toggle,
    Quit,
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
        let (st, se) = (status.clone(), settings.clone());
        let thread = std::thread::Builder::new()
            .name("swift-controller".into())
            .spawn(move || controller_thread(rx, st, se, notify))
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

fn controller_thread(rx: Receiver<Command>, status: Arc<Mutex<Status>>, settings: Arc<Mutex<Settings>>, notify: Notify) {
    crate::util::com_init_mta();
    if let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) } {
        set_status(&status, &notify, |s| {
            s.message = format!("Media Foundation is not available: {}", e.message());
            s.is_error = true;
        });
        crate::error!("MFStartup failed: {}", e.message());
    }
    let mut rec: Option<Recording> = None;
    loop {
        let cmd = rx.recv_timeout(Duration::from_millis(250));
        let start = matches!(cmd, Ok(Command::Start)) || (matches!(cmd, Ok(Command::Toggle)) && rec.is_none());
        let stop = matches!(cmd, Ok(Command::Stop) | Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected))
            || (matches!(cmd, Ok(Command::Toggle)) && rec.is_some());

        if start && rec.is_none() {
            let s = settings.lock().map(|s| s.clone()).unwrap_or_default();
            set_status(&status, &notify, |st| {
                st.state = RecState::Starting;
                st.message = "Starting…".into();
                st.is_error = false;
            });
            match Recording::start(&s) {
                Ok(r) => {
                    let msg = format!(
                        "Recording {}×{} @ {} fps, {} kbps → {}",
                        r.size.0,
                        r.size.1,
                        s.fps,
                        s.effective_kbps(),
                        r.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
                    );
                    let enc = r.encoder.clone();
                    let size = r.size;
                    set_status(&status, &notify, |st| {
                        st.state = RecState::Recording;
                        st.started = Some(Instant::now());
                        st.message = msg;
                        st.is_error = false;
                        st.encoder = enc;
                        st.frames = 0;
                        st.dropped = 0;
                        st.out_size = size;
                    });
                    rec = Some(r);
                }
                Err(e) => {
                    crate::error!("start failed: {e}");
                    set_status(&status, &notify, |st| {
                        st.state = RecState::Idle;
                        st.started = None;
                        st.message = e;
                        st.is_error = true;
                    });
                }
            }
        }

        // Live stats; also notice when a worker ended the recording.
        let mut auto_stop = false;
        if let Some(r) = &rec {
            let frames = r.shared.frames.load(Ordering::Relaxed);
            let dropped = r.shared.dropped.load(Ordering::Relaxed);
            let notice = r.shared.notice.lock().ok().and_then(|mut n| n.take());
            auto_stop = r.shared.stop.load(Ordering::SeqCst);
            set_status(&status, &notify, |st| {
                st.frames = frames;
                st.dropped = dropped;
                if let Some(n) = notice {
                    st.message = n;
                }
            });
        }

        if (stop || auto_stop) && rec.is_some() {
            let r = rec.take().unwrap();
            set_status(&status, &notify, |st| {
                st.state = RecState::Stopping;
                st.message = "Finalizing file…".into();
            });
            let (path, ended, result, stats) = r.stop();
            set_status(&status, &notify, |st| {
                st.state = RecState::Idle;
                st.started = None;
                st.frames = stats.0;
                st.dropped = stats.1;
                match (&result, &ended) {
                    (Err(e), _) => {
                        st.message = e.clone();
                        st.is_error = true;
                    }
                    (Ok(()), Some((m, err))) => {
                        st.message = format!("{m} Saved {}", path.display());
                        st.is_error = *err;
                        st.last_file = Some(path.clone());
                    }
                    (Ok(()), None) => {
                        st.message = format!("Saved {}", path.display());
                        st.is_error = false;
                        st.last_file = Some(path.clone());
                    }
                }
            });
        }

        if matches!(cmd, Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected)) {
            break;
        }
    }
    unsafe {
        let _ = MFShutdown();
    }
}

fn set_status(status: &Mutex<Status>, notify: &Notify, f: impl FnOnce(&mut Status)) {
    if let Ok(mut s) = status.lock() {
        f(&mut s);
    }
    notify();
}

pub struct Recording {
    shared: Arc<RecShared>,
    capture: Option<JoinHandle<()>>,
    audio: Option<JoinHandle<()>>,
    encoder_thread: Option<JoinHandle<Res<()>>>,
    pub path: PathBuf,
    pub encoder: String,
    pub size: (u32, u32),
    excluded_self: bool,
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
    let probe = dir.join(".swift_write_test");
    std::fs::write(&probe, b"ok").map_err(|e| format!("Output folder is not writable ({}): {e}", dir.display()))?;
    let _ = std::fs::remove_file(probe);
    Ok(())
}

impl Recording {
    pub fn start(s: &Settings) -> Res<Recording> {
        if !capture::is_supported() {
            return Err("Screen capture (Windows.Graphics.Capture) is not supported on this system.".into());
        }
        let target = resolve_target(&s.source)?;
        check_writable(&s.output_dir)?;
        let path = unique_path(&s.output_dir);

        let gpu = Gpu::new()?;
        let item = capture::create_item(target)?;
        let src = item.Size().ctx("capture source size")?;
        let (w, h) = capture::output_size(src.Width, src.Height, s.height);
        let audio = s.system_audio || s.microphone;
        crate::info!(
            "start: source {:?} {}x{} -> {}x{} @{}fps {}kbps preset={:?} audio(sys={},mic={}) cursor={} gpu=\"{}\"",
            target, src.Width, src.Height, w, h, s.fps, s.effective_kbps(), s.preset, s.system_audio, s.microphone, s.show_cursor, gpu.adapter
        );

        let cfg = EncoderConfig {
            path: path.clone(),
            width: w,
            height: h,
            fps: s.fps,
            kbps: s.effective_kbps(),
            preset: s.preset,
            audio,
        };
        let encoder = Encoder::new(&cfg, &gpu)?;
        let encoder_name = format!("{} ({})", encoder.name, if encoder.hardware { "hardware" } else { "software" });
        crate::info!("encoder selected: {encoder_name}");

        let capturer = match Capturer::new(&gpu, item, s.show_cursor, w, h, s.fps) {
            Ok(c) => c,
            Err(e) => {
                drop(encoder);
                let _ = std::fs::remove_file(&path);
                return Err(e);
            }
        };

        // Keep our own window out of display captures.
        let mut excluded_self = false;
        let own = OWN_HWND.load(Ordering::SeqCst);
        if own != 0 && matches!(target, Target::Monitor(_)) {
            excluded_self = unsafe { SetWindowDisplayAffinity(HWND(own as _), WDA_EXCLUDEFROMCAPTURE) }.is_ok();
        }

        let shared = Arc::new(RecShared::default());
        // Bounded: if the encoder falls behind, video frames are dropped, memory doesn't grow.
        let (tx, rx) = mpsc::sync_channel::<EncMsg>(8);
        let t0 = qpc_100ns();

        let enc = SendBox(encoder);
        let sh = shared.clone();
        let encoder_thread = std::thread::Builder::new()
            .name("swift-encoder".into())
            .spawn(move || {
                crate::util::com_init_mta();
                let enc = enc;
                enc.0.run(rx, sh)
            })
            .map_err(|e| format!("Cannot start encoder thread: {e}"))?;

        let audio_thread = if audio {
            let (sh, tx) = (shared.clone(), tx.clone());
            let (sys, mic) = (s.system_audio, s.microphone);
            std::thread::Builder::new()
                .name("swift-audio".into())
                .spawn(move || crate::audio::run(sys, mic, t0, sh, tx))
                .ok()
        } else {
            None
        };

        let cap = SendBox(capturer);
        let sh = shared.clone();
        let capture_thread = std::thread::Builder::new()
            .name("swift-capture".into())
            .spawn(move || {
                crate::util::com_init_mta();
                let cap = cap;
                cap.0.run(t0, sh, tx)
            })
            .ok();
        if capture_thread.is_none() {
            shared.finish("Cannot start capture thread", true);
        }

        Ok(Recording {
            shared,
            capture: capture_thread,
            audio: audio_thread,
            encoder_thread: Some(encoder_thread),
            path,
            encoder: encoder_name,
            size: (w, h),
            excluded_self,
        })
    }

    /// Stops all threads and finalizes the MP4.
    /// Returns (path, reason it ended by itself, finalize result, (frames, dropped)).
    pub fn stop(mut self) -> (PathBuf, Option<(String, bool)>, Res<()>, (u64, u64)) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.capture.take() {
            let _ = t.join();
        }
        if let Some(t) = self.audio.take() {
            let _ = t.join();
        }
        let result = match self.encoder_thread.take().map(|t| t.join()) {
            Some(Ok(r)) => r,
            Some(Err(_)) => Err("Encoder thread crashed".into()),
            None => Ok(()),
        };
        if self.excluded_self {
            let own = OWN_HWND.load(Ordering::SeqCst);
            unsafe {
                let _ = SetWindowDisplayAffinity(HWND(own as _), WDA_NONE);
            }
        }
        let frames = self.shared.frames.load(Ordering::Relaxed);
        let dropped = self.shared.dropped.load(Ordering::Relaxed);
        let ended = self.shared.ended.lock().ok().and_then(|g| g.clone());
        match &result {
            Ok(()) => crate::info!("saved {} ({} frames, {} dropped)", self.path.display(), frames, dropped),
            Err(e) => crate::error!("recording failed: {e}"),
        }
        (self.path.clone(), ended, result, (frames, dropped))
    }
}

/// `swift.exe --selftest [seconds] [--fps N] [--height N] [--window TITLE] [--mic] [--no-audio] [--out DIR]`
/// Records the first display (or a window) headlessly and logs the outcome. Exit code 0 = ok.
pub fn selftest(args: &[String]) -> i32 {
    let mut s = crate::config::load();
    s.source = SourceSel::Monitor(0);
    let mut secs = 5u64;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--fps" => {
                i += 1;
                s.fps = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(30)
            }
            "--height" => {
                i += 1;
                s.height = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(1080)
            }
            "--out" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    s.output_dir = PathBuf::from(v);
                }
            }
            "--window" => {
                i += 1;
                let needle = args.get(i).cloned().unwrap_or_default().to_lowercase();
                match crate::sources::windows().into_iter().find(|w| w.title.to_lowercase().contains(&needle)) {
                    Some(w) => s.source = SourceSel::Window { hwnd: w.hwnd, title: w.title },
                    None => {
                        println!("no window title contains {needle:?}");
                        return 3;
                    }
                }
            }
            "--mic" => s.microphone = true,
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
    crate::util::com_init_mta();
    unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    }
    crate::info!("selftest: recording {secs} s");
    let code = match Recording::start(&s) {
        Ok(r) => {
            println!("encoder: {}", r.encoder);
            std::thread::sleep(Duration::from_secs(secs));
            let (path, ended, result, (frames, dropped)) = r.stop();
            let line = format!(
                "selftest: {:?} file={} frames={frames} dropped={dropped} ended={ended:?}",
                result,
                path.display()
            );
            println!("{line}");
            crate::info!("{line}");
            if result.is_ok() { 0 } else { 1 }
        }
        Err(e) => {
            println!("selftest start failed: {e}");
            crate::error!("selftest start failed: {e}");
            2
        }
    };
    unsafe {
        let _ = MFShutdown();
    }
    code
}
