//! Agent <-> UI protocol over a named pipe that only the current user can open.
//!
//! The agent (tray, hotkeys, capture) is the long-lived process; the window
//! is a separate process that only exists while it is open, so the ~100 MB
//! the UI's OpenGL driver costs is freed when Replaylet sits in the tray.
//!
//! One request line -> one reply line. Multi-line payloads (settings) encode
//! '\n' as US (0x1f); status fields are separated by RS (0x1e).

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::FromRawHandle;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{HSTRING, PWSTR};

use crate::recorder::{RecState, Status};
use crate::util::Res;

const US: char = '\u{1f}';
const RS: char = '\u{1e}';

pub fn pipe_name() -> String {
    let mut sid = 0u32;
    let _ = unsafe { ProcessIdToSessionId(std::process::id(), &mut sid) };
    format!(r"\\.\pipe\Replaylet.Agent.{sid}")
}

/// Named event a second launch sets to ask the agent to show its window.
pub fn show_event_name() -> String {
    let mut sid = 0u32;
    let _ = unsafe { ProcessIdToSessionId(std::process::id(), &mut sid) };
    format!(r"Local\Replaylet.ShowUI.{sid}")
}

pub fn encode(s: &str) -> String {
    s.replace(['\r'], "").replace('\n', &US.to_string())
}

pub fn decode(s: &str) -> String {
    s.replace(US, "\n")
}

fn clean(s: &str) -> String {
    s.chars().map(|c| if c == RS || c == '\n' || c == '\r' || c == US { ' ' } else { c }).collect()
}

/// Extra agent state sent along with the recorder status.
#[derive(Clone, Default, PartialEq)]
pub struct AgentInfo {
    pub hotkey_error: Option<String>,
    pub has_tray: bool,
    /// One-shot: the UI should bring itself to the front.
    pub focus: bool,
}

pub fn status_line(st: &Status, info: &AgentInfo) -> String {
    let state = match st.state {
        RecState::Idle => "idle",
        RecState::Starting => "starting",
        RecState::Recording => "recording",
        RecState::Stopping => "stopping",
    };
    let recording = st.state == RecState::Recording;
    let mut f = vec![
        format!("state={state}"),
        format!("msg={}", clean(&st.message)),
        format!("err={}", st.is_error as u8),
        format!("enc={}", clean(&st.encoder)),
        format!("ra={}", st.replay_active as u8),
        // Rounded so an idle, full buffer produces an identical line (no repaint).
        format!("rb={:.0}", st.replay_buffered),
        format!("sc={}", st.saving_clip as u8),
        format!("cd={}", st.capturing_display as u8),
        format!("tr={}", info.has_tray as u8),
        format!("fo={}", info.focus as u8),
    ];
    if recording {
        f.push(format!("el={}", st.started.map(|t| t.elapsed().as_millis() as u64).unwrap_or(0)));
        f.push(format!("fr={}", st.frames));
        f.push(format!("dr={}", st.dropped));
        f.push(format!("sz={}x{}", st.out_size.0, st.out_size.1));
    }
    if let Some(p) = &st.last_file {
        f.push(format!("lf={}", clean(&p.display().to_string())));
    }
    if let Some(p) = &st.replay_paused {
        f.push(format!("rp={}", clean(p)));
    }
    if let Some(e) = &info.hotkey_error {
        f.push(format!("hk={}", clean(e)));
    }
    f.join(&RS.to_string())
}

pub fn parse_status(line: &str) -> (Status, AgentInfo) {
    let mut st = Status::default();
    let mut info = AgentInfo::default();
    for field in line.split(RS) {
        let Some((k, v)) = field.split_once('=') else { continue };
        match k {
            "state" => {
                st.state = match v {
                    "starting" => RecState::Starting,
                    "recording" => RecState::Recording,
                    "stopping" => RecState::Stopping,
                    _ => RecState::Idle,
                }
            }
            "msg" => st.message = v.to_string(),
            "err" => st.is_error = v == "1",
            "enc" => st.encoder = v.to_string(),
            "ra" => st.replay_active = v == "1",
            "rb" => st.replay_buffered = v.parse().unwrap_or(0.0),
            "sc" => st.saving_clip = v == "1",
            "cd" => st.capturing_display = v == "1",
            "tr" => info.has_tray = v == "1",
            "fo" => info.focus = v == "1",
            "el" => {
                let ms: u64 = v.parse().unwrap_or(0);
                st.started = Instant::now().checked_sub(Duration::from_millis(ms));
            }
            "fr" => st.frames = v.parse().unwrap_or(0),
            "dr" => st.dropped = v.parse().unwrap_or(0),
            "sz" => {
                if let Some((w, h)) = v.split_once('x') {
                    st.out_size = (w.parse().unwrap_or(0), h.parse().unwrap_or(0));
                }
            }
            "lf" => st.last_file = Some(PathBuf::from(v)),
            "rp" => st.replay_paused = Some(v.to_string()),
            "hk" => info.hotkey_error = Some(v.to_string()),
            _ => {}
        }
    }
    (st, info)
}

/// Security descriptor allowing only the current user (and SYSTEM).
fn user_only_sa() -> Option<(SECURITY_ATTRIBUTES, PSECURITY_DESCRIPTOR)> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut len = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut len);
        let mut buf = vec![0u8; len as usize];
        let ok = GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr() as _), len, &mut len).is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(token);
        if !ok {
            return None;
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sid_str = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid_str).ok()?;
        let sid = sid_str.to_string().unwrap_or_default();
        let _ = LocalFree(Some(HLOCAL(sid_str.0 as _)));
        let sddl = HSTRING::from(format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)"));
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None).ok()?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        Some((sa, sd))
    }
}

/// Agent side: serves one UI at a time, forever. `handle` maps a request to a reply.
pub fn serve(mut handle: impl FnMut(&str) -> String, on_disconnect: impl Fn()) {
    let name = HSTRING::from(pipe_name());
    let sa = user_only_sa();
    if sa.is_none() {
        crate::warn!("could not build a user-only pipe ACL; using the default");
    }
    loop {
        let h = unsafe {
            CreateNamedPipeW(
                &name,
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                64 * 1024,
                64 * 1024,
                0,
                sa.as_ref().map(|(a, _)| a as *const _),
            )
        };
        if h == INVALID_HANDLE_VALUE || h.is_invalid() {
            crate::error!("could not create the UI pipe");
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }
        if let Err(e) = unsafe { ConnectNamedPipe(h, None) } {
            if e.code() != ERROR_PIPE_CONNECTED.to_hresult() {
                unsafe {
                    let _ = windows::Win32::Foundation::CloseHandle(h);
                }
                continue;
            }
        }
        let file = unsafe { File::from_raw_handle(h.0) };
        let Ok(wfile) = file.try_clone() else { continue };
        let mut w = wfile;
        let mut r = BufReader::new(file);
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let reply = handle(line.trim_end_matches(['\r', '\n']));
            if w.write_all(format!("{reply}\n").as_bytes()).is_err() {
                break;
            }
        }
        on_disconnect();
    }
}

/// UI side connection.
pub struct Client {
    r: BufReader<File>,
    w: File,
}

impl Client {
    pub fn connect(wait: Duration) -> Option<Client> {
        let t = Instant::now();
        let name = pipe_name();
        loop {
            if let Ok(f) = OpenOptions::new().read(true).write(true).open(&name) {
                let w = f.try_clone().ok()?;
                return Some(Client { r: BufReader::new(f), w });
            }
            if t.elapsed() > wait {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn request(&mut self, req: &str) -> Res<String> {
        self.w.write_all(format!("{req}\n").as_bytes()).map_err(|e| format!("Replaylet agent: {e}"))?;
        let mut line = String::new();
        match self.r.read_line(&mut line) {
            Ok(0) => Err("Replaylet agent closed the connection".into()),
            Ok(_) => Ok(line.trim_end_matches(['\r', '\n']).to_string()),
            Err(e) => Err(format!("Replaylet agent: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_survives_the_pipe() {
        let st = Status {
            state: RecState::Recording,
            started: Some(Instant::now()),
            message: "Saved: a=b\nsecond line".into(),
            is_error: true,
            encoder: "AMDh264Encoder (H.264, hardware)".into(),
            last_file: Some(PathBuf::from(r"D:\my clips\x=1.mp4")),
            frames: 360,
            dropped: 2,
            out_size: (1920, 1080),
            replay_active: true,
            replay_buffered: 30.0,
            saving_clip: true,
            capturing_display: true,
            ..Default::default()
        };
        let info = AgentInfo { hotkey_error: Some("F9 is taken".into()), has_tray: true, focus: true };
        let line = status_line(&st, &info);
        assert!(!line.contains(['\n', '\r']), "a reply must stay on one line");

        let (got, got_info) = parse_status(&line);
        assert!(got_info == info);
        assert_eq!(got.state, RecState::Recording);
        assert_eq!(got.message, "Saved: a=b second line");
        assert_eq!((got.is_error, got.saving_clip, got.capturing_display), (true, true, true));
        assert_eq!((got.frames, got.dropped, got.out_size), (360, 2, (1920, 1080)));
        assert_eq!((got.encoder, got.last_file), (st.encoder, st.last_file));
    }

    #[test]
    fn settings_text_travels_as_one_line() {
        let text = "a=1\nb=2\n";
        assert!(!encode(text).contains('\n'));
        assert_eq!(decode(&encode(text)), text);
        assert_eq!(decode(&encode("a=1\r\nb=2")), "a=1\nb=2");
    }

    #[test]
    fn nonsense_from_the_pipe_is_ignored() {
        let (st, info) = parse_status("state=dancing\u{1e}fr=many\u{1e}sz=big\u{1e}???");
        assert_eq!((st.state, st.frames, st.out_size), (RecState::Idle, 0, (0, 0)));
        assert!(info == AgentInfo::default());
    }
}
