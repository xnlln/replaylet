//! WASAPI capture: system audio (loopback of the default output device) and
//! the default microphone, mixed into one 48 kHz stereo stream.
//!
//! Both endpoints are opened in shared mode with AUTOCONVERTPCM so Windows
//! delivers 48 kHz stereo float regardless of the device format. Each packet
//! is placed on the recording timeline using its QPC timestamp (same clock as
//! the video), gaps (e.g. loopback is silent when nothing plays) are filled
//! with silence, and the mixer emits audio ~100 ms behind real time so late
//! packets from either device still land in the right spot.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::{
    SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, WAVE_FORMAT_EXTENSIBLE,
};
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};

use crate::aenc::AacEncoder;
use crate::mfutil::{AUDIO_CHANNELS, AUDIO_RATE};
use crate::replay::Output;
use crate::recorder::RecShared;
use crate::util::{Ctx, Res, qpc_100ns};

const CH: usize = AUDIO_CHANNELS as usize;
/// Emit audio this far behind "now" so both devices have delivered.
const LATENCY_FRAMES: i64 = AUDIO_RATE as i64 / 10; // 100 ms
/// Treat packets within 20 ms of the expected position as contiguous.
const TOLERANCE_FRAMES: i64 = AUDIO_RATE as i64 / 50;

fn to_frames(t100ns: i64) -> i64 {
    // 48000 / 10^7 = 3 / 625
    t100ns * 3 / 625
}
fn to_100ns(frames: i64) -> i64 {
    frames * 625 / 3
}

struct Source {
    name: &'static str,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    track: Track,
    failed: bool,
}

/// Samples of one source placed on the output timeline.
#[derive(Default)]
struct Track {
    buf: VecDeque<f32>,
    /// Timeline frame index of `buf[0]`.
    start: i64,
    /// Where the next contiguous packet is expected.
    expected: Option<i64>,
}

impl Track {
    fn end(&self) -> i64 {
        self.start + (self.buf.len() / CH) as i64
    }

    fn push(&mut self, mut idx: i64, mut data: &[f32], out_pos: i64) {
        let frames = (data.len() / CH) as i64;
        if let Some(exp) = self.expected {
            if (idx - exp).abs() <= TOLERANCE_FRAMES {
                idx = exp; // absorb timestamp jitter
            }
        }
        self.expected = Some(idx + frames);
        if idx < out_pos {
            let skip = (out_pos - idx) as usize * CH;
            if skip >= data.len() {
                return;
            }
            data = &data[skip..];
            idx = out_pos;
        }
        if self.buf.is_empty() {
            self.start = idx;
        } else {
            let end = self.end();
            if idx > end {
                self.buf.extend(std::iter::repeat(0.0).take((idx - end) as usize * CH));
            } else if idx < end {
                let skip = (end - idx) as usize * CH;
                if skip >= data.len() {
                    return;
                }
                data = &data[skip..];
            }
        }
        self.buf.extend(data.iter().copied());
        // Safety valve: never keep more than ~5 s buffered.
        let max = AUDIO_RATE as usize * 5 * CH;
        if self.buf.len() > max {
            let drop = self.buf.len() - max;
            self.buf.drain(..drop);
            self.start += (drop / CH) as i64;
        }
    }

    /// Adds frames [out_pos, out_pos + n) into `mix`.
    fn mix_into(&mut self, out_pos: i64, mix: &mut [f32]) {
        let n = (mix.len() / CH) as i64;
        if self.buf.is_empty() {
            return;
        }
        if self.start < out_pos {
            let stale = ((out_pos - self.start) as usize * CH).min(self.buf.len());
            self.buf.drain(..stale);
            self.start = out_pos;
            if self.buf.is_empty() {
                return;
            }
        }
        let offset = self.start - out_pos;
        if offset >= n {
            return;
        }
        let avail = ((self.buf.len() / CH) as i64).min(n - offset) as usize;
        let base = offset as usize * CH;
        for (i, s) in self.buf.drain(..avail * CH).enumerate() {
            mix[base + i] += s;
        }
        self.start += avail as i64;
    }
}

fn open(device: &IMMDevice, loopback: bool, name: &'static str) -> Res<Source> {
    unsafe {
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).ctx("IAudioClient")?;
        let block = (CH * 4) as u16;
        let fmt = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: CH as u16,
                nSamplesPerSec: AUDIO_RATE,
                nAvgBytesPerSec: AUDIO_RATE * block as u32,
                nBlockAlign: block,
                wBitsPerSample: 32,
                cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>()) as u16,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 32 },
            dwChannelMask: SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT,
            SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        };
        let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if loopback {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                2_000_000, // 200 ms device buffer
                0,
                &fmt as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX,
                None,
            )
            .ctx("IAudioClient::Initialize")?;
        let capture: IAudioCaptureClient = client.GetService().ctx("IAudioCaptureClient")?;
        client.Start().ctx("IAudioClient::Start")?;
        Ok(Source { name, client, capture, track: Track::default(), failed: false })
    }
}

impl Source {
    /// Moves all pending packets into the track.
    fn drain(&mut self, t0: i64, out_pos: i64) -> windows::core::Result<bool> {
        let mut active = false;
        unsafe {
            loop {
                if self.capture.GetNextPacketSize()? == 0 {
                    return Ok(active);
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut qpc = 0u64;
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                let n = frames as usize * CH;
                let idx = to_frames(qpc as i64 - t0);
                if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 {
                    self.track.expected = None;
                }
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    let zeros = vec![0.0f32; n];
                    self.track.push(idx, &zeros, out_pos);
                } else {
                    let s = std::slice::from_raw_parts(data as *const f32, n);
                    active |= s.iter().any(|&v| v != 0.0);
                    self.track.push(idx, s, out_pos);
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
    }
}

fn poll_interval_ms(mic: bool, quiet: u32) -> u64 {
    if !mic && quiet >= 10 { 60 } else { 25 }
}

/// Audio thread body.
pub fn run(system: bool, mic: bool, t0: i64, shared: Arc<RecShared>, mut aac: AacEncoder, hub: Output) {
    crate::util::com_init_mta();
    let mut task = 0u32;
    let _ = unsafe { windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW(windows::core::w!("Audio"), &mut task) };
    let mut packets = Vec::new();
    let mut sources: Vec<Source> = Vec::new();
    match unsafe { CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
        Ok(en) => {
            if system {
                match unsafe { en.GetDefaultAudioEndpoint(eRender, eConsole) }
                    .ctx("no output device")
                    .and_then(|d| open(&d, true, "system audio"))
                {
                    Ok(s) => sources.push(s),
                    Err(e) => {
                        crate::warn!("system audio unavailable: {e}");
                        shared.note("System audio unavailable; recording without it.");
                    }
                }
            }
            if mic {
                match unsafe { en.GetDefaultAudioEndpoint(eCapture, eConsole) }
                    .ctx("no microphone")
                    .and_then(|d| open(&d, false, "microphone"))
                {
                    Ok(s) => sources.push(s),
                    Err(e) => {
                        crate::warn!("microphone unavailable: {e}");
                        shared.note("Microphone unavailable; recording without it.");
                    }
                }
            }
        }
        Err(e) => crate::warn!("MMDeviceEnumerator failed: {}", e.message()),
    }
    crate::info!(
        "audio: {} source(s): {}",
        sources.len(),
        sources.iter().map(|s| s.name).collect::<Vec<_>>().join(", ")
    );

    // Even with no working source we keep emitting silence so the audio
    // track stays continuous and in sync.
    let mut out_pos: i64 = 0;
    let mut quiet = 0u32;
    let mut mix = Vec::new();
    let mut pcm = Vec::new();
    loop {
        let stopping = shared.stop.load(Ordering::SeqCst);
        if !stopping {
            // Back off after ~250 ms of quiet loopback. Stay within both
            // the 100 ms mix delay and the 200 ms WASAPI capture buffer.
            let ms = poll_interval_ms(mic, quiet);
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
        let mut active = false;
        for s in sources.iter_mut().filter(|s| !s.failed) {
            match s.drain(t0, out_pos) {
                Ok(sound) => active |= sound,
                Err(e) => {
                    crate::warn!("{} stopped: {}", s.name, e.message());
                    shared.note(&format!("{} device lost; continuing without it.", s.name));
                    s.failed = true;
                    s.track = Track::default();
                }
            }
        }
        quiet = if active { 0 } else { quiet.saturating_add(1) };
        let now = to_frames(qpc_100ns() - t0);
        let target = if stopping { now } else { now - LATENCY_FRAMES };
        // Emit in >= 20 ms chunks (or whatever is left when stopping).
        if target - out_pos >= AUDIO_RATE as i64 / 50 || (stopping && target > out_pos) {
            let n = (target - out_pos) as usize;
            mix.clear();
            mix.resize(n * CH, 0.0f32);
            for s in sources.iter_mut() {
                s.track.mix_into(out_pos, &mut mix);
            }
            pcm.clear();
            pcm.extend(mix.iter().map(|v| (v.clamp(-1.0, 1.0) * 32767.0) as i16));
            let time = to_100ns(out_pos);
            let duration = to_100ns(target) - time;
            if let Err(e) = aac.encode(&pcm, time, duration, &mut packets) {
                shared.finish(&e, true);
                break;
            }
            send_all(&hub, &mut packets);
            out_pos = target;
        }
        if stopping {
            if aac.flush(&mut packets).is_ok() {
                send_all(&hub, &mut packets);
            }
            break;
        }
    }
    for s in &sources {
        unsafe {
            let _ = s.client.Stop();
        }
    }
}

fn send_all(hub: &Output, packets: &mut Vec<crate::mfutil::Packet>) {
    for p in packets.drain(..) {
        hub.push(p, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_loopback_backs_off_within_mix_delay() {
        assert_eq!(poll_interval_ms(false, 9), 25);
        assert_eq!(poll_interval_ms(false, 10), 60);
        assert_eq!(poll_interval_ms(true, 500), 25);
        assert!(to_frames(poll_interval_ms(false, 10) as i64 * 10_000) < LATENCY_FRAMES);
    }

    #[test]
    fn sound_after_silence_keeps_its_qpc_position() {
        let mut track = Track::default();
        let start = to_frames(10_000_000);
        track.push(start, &[0.5, -0.5, 0.25, 0.25], start - 100);
        let mut buf = [0.; 8];
        track.mix_into(start - 2, &mut buf);
        assert_eq!(buf, [0., 0., 0., 0., 0.5, -0.5, 0.25, 0.25]);
    }
}
