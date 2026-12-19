//! Packet hub: every encoded packet lands here once, then goes to
//!  * the replay ring (last N seconds kept in RAM, compressed), and
//!  * the active recording file, if any.
//!
//! The ring is one contiguous, pre-sized byte buffer plus a small index, so a
//! long session doesn't churn thousands of heap allocations, and its memory
//! stays flat. It is trimmed at keyframes: it always holds the keyframe at or
//! before "now − N s", so a clip is never shorter than asked.
//! Saving a clip copies the needed packets out and writes the MP4 on its own
//! thread, so encoding never stalls.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender};

use crate::mfutil::{AAC_BYTES_PER_SEC, Formats, Packet, param_sets};
use crate::mux::Muxer;
use crate::recorder::{Command, RecShared};
use crate::util::Res;

/// Result of a finished recording: path, outcome, frames written.
pub type RecResult = (PathBuf, Res<()>, u64);

pub enum HubMsg {
    Packet(Packet),
    /// Start writing a file at the first keyframe at/after `from` (pipeline time).
    StartRecording { path: PathBuf, from: i64 },
    StopRecording(Sender<Option<RecResult>>),
    SaveClip { path: PathBuf, secs: u32 },
    /// How many seconds the ring keeps (0 = replay off: keep a minimal ring).
    SetKeep(u32),
}

const SEC: i64 = 10_000_000;

#[derive(Clone, Copy)]
struct Meta {
    video: bool,
    key: bool,
    time: i64,
    duration: i64,
    /// Absolute byte position (monotonic; position in `buf` is `off % cap`).
    off: u64,
    len: u32,
}

struct Ring {
    buf: Vec<u8>,
    start: u64,
    end: u64,
    meta: VecDeque<Meta>,
    /// Sequence number of `meta[0]`.
    base_seq: u64,
    /// Sequence numbers of video keyframes still in the ring.
    keys: VecDeque<u64>,
    newest_video: i64,
}

impl Ring {
    fn new(cap: usize) -> Ring {
        Ring {
            buf: vec![0; cap.max(1 << 20)],
            start: 0,
            end: 0,
            meta: VecDeque::new(),
            base_seq: 0,
            keys: VecDeque::new(),
            newest_video: 0,
        }
    }

    fn used(&self) -> usize {
        (self.end - self.start) as usize
    }

    fn copy_in(buf: &mut [u8], abs: u64, data: &[u8]) {
        let pos = (abs % buf.len() as u64) as usize;
        let first = (buf.len() - pos).min(data.len());
        buf[pos..pos + first].copy_from_slice(&data[..first]);
        buf[..data.len() - first].copy_from_slice(&data[first..]);
    }

    fn copy_out(buf: &[u8], abs: u64, len: usize) -> Vec<u8> {
        let pos = (abs % buf.len() as u64) as usize;
        let first = (buf.len() - pos).min(len);
        let mut v = Vec::with_capacity(len);
        v.extend_from_slice(&buf[pos..pos + first]);
        v.extend_from_slice(&buf[..len - first]);
        v
    }

    /// Re-lays the stored bytes into a buffer of `cap` bytes.
    fn resize(&mut self, cap: usize) {
        let cap = cap.max(self.used()).max(1 << 20);
        let data = Self::copy_out(&self.buf, self.start, self.used());
        let mut nb = vec![0u8; cap];
        Self::copy_in(&mut nb, self.start, &data);
        self.buf = nb;
        crate::info!("replay buffer resized to {} MB", cap >> 20);
    }

    fn push(&mut self, p: &Packet) {
        if self.used() + p.data.len() > self.buf.len() {
            // Bitrate spike beyond the estimate: grow (rare).
            self.resize((self.used() + p.data.len()) * 3 / 2);
        }
        Self::copy_in(&mut self.buf, self.end, &p.data);
        if p.video {
            self.newest_video = p.time;
            if p.key {
                self.keys.push_back(self.base_seq + self.meta.len() as u64);
            }
        }
        self.meta.push_back(Meta {
            video: p.video,
            key: p.key,
            time: p.time,
            duration: p.duration,
            off: self.end,
            len: p.data.len() as u32,
        });
        self.end += p.data.len() as u64;
    }

    fn meta_at(&self, seq: u64) -> &Meta {
        &self.meta[(seq - self.base_seq) as usize]
    }

    /// Drops everything before the newest keyframe that is at or before
    /// `newest − keep`, so that keyframe stays the oldest thing kept.
    fn trim(&mut self, keep_secs: u32) {
        let cutoff = self.newest_video - keep_secs as i64 * SEC;
        while self.keys.len() >= 2 && self.meta_at(self.keys[1]).time <= cutoff {
            self.keys.pop_front();
            let keep_from = self.keys[0];
            while self.base_seq < keep_from {
                if let Some(m) = self.meta.pop_front() {
                    self.start = m.off + m.len as u64;
                }
                self.base_seq += 1;
            }
        }
    }

    fn buffered_ms(&self) -> i64 {
        self.keys.front().map(|&k| (self.newest_video - self.meta_at(k).time) / 10_000).unwrap_or(0)
    }

    fn packet(&self, m: &Meta) -> Packet {
        Packet {
            video: m.video,
            key: m.key,
            time: m.time,
            duration: m.duration,
            data: Self::copy_out(&self.buf, m.off, m.len as usize),
        }
    }

    /// Packets for a clip of the last `secs` seconds, starting on the last
    /// keyframe at or before the requested start.
    fn clip(&self, secs: u32) -> Option<Vec<Packet>> {
        let from = self.newest_video - secs as i64 * SEC;
        let start = self
            .keys
            .iter()
            .rev()
            .copied()
            .find(|&k| self.meta_at(k).time <= from)
            .or_else(|| self.keys.front().copied())?;
        let t0 = self.meta_at(start).time;
        let first = (start - self.base_seq) as usize;
        // Audio arrives ~100 ms after the video it belongs to, so audio for
        // t >= t0 may sit before the keyframe in arrival order: scan it all.
        Some(
            self.meta
                .iter()
                .enumerate()
                .filter(|(i, m)| if m.video { *i >= first } else { m.time >= t0 })
                .map(|(_, m)| self.packet(m))
                .collect(),
        )
    }
}

/// Ring size for `keep` seconds at this bitrate, with headroom.
fn ring_bytes(fmt: &Formats, keep: u32) -> usize {
    let per_sec = fmt.kbps as usize * 125 + if fmt.audio.is_some() { AAC_BYTES_PER_SEC as usize } else { 0 };
    // keep + up to ~1.2 s to the previous keyframe + slack, ×1.3 for VBR peaks.
    per_sec * (keep.max(1) as usize + 3) * 13 / 10
}

struct Rec {
    path: PathBuf,
    from: i64,
    mux: Option<Muxer>,
    error: Option<String>,
}

pub fn run(rx: Receiver<HubMsg>, mut fmt: Formats, keep_secs: u32, events: Sender<Command>, shared: Arc<RecShared>) {
    let mut keep = keep_secs;
    let mut ring = Ring::new(ring_bytes(&fmt, keep));
    let mut rec: Option<Rec> = None;

    for msg in rx.iter() {
        match msg {
            HubMsg::Packet(p) => {
                if p.video && p.key && fmt.video_header.is_empty() {
                    if let Some(h) = param_sets(fmt.codec, &p.data) {
                        fmt.video_header = h;
                    }
                }
                if let Some(r) = rec.as_mut() {
                    feed(r, &p, &fmt);
                }
                ring.push(&p);
                ring.trim(keep);
                shared.buffered_ms.store(ring.buffered_ms(), Ordering::Relaxed);
            }
            HubMsg::StartRecording { path, from } => {
                if rec.is_none() {
                    shared.force_key.store(true, Ordering::SeqCst);
                    rec = Some(Rec { path, from, mux: None, error: None });
                }
            }
            HubMsg::StopRecording(reply) => {
                let _ = reply.send(rec.take().map(finish));
            }
            HubMsg::SaveClip { path, secs } => {
                let packets = ring.clip(secs);
                let fmt = fmt.clone();
                let events = events.clone();
                let spawn = std::thread::Builder::new().name("swift-clip".into()).spawn(move || {
                    crate::util::com_init_mta();
                    let r = match packets {
                        Some(packets) => write_clip(&path, &fmt, &packets),
                        None => Err("The replay buffer is still empty — try again in a moment.".into()),
                    };
                    let _ = events.send(Command::ClipDone(r));
                });
                if spawn.is_err() {
                    crate::error!("could not start clip writer thread");
                }
            }
            HubMsg::SetKeep(s) => {
                if s != keep {
                    keep = s;
                    let want = ring_bytes(&fmt, keep);
                    // Shrink a buffer that is now far too big; growth happens on demand.
                    if ring.buf.len() > want * 2 || ring.buf.len() < want {
                        ring.resize(want);
                    }
                }
            }
        }
    }
    // Channel closed: the pipeline is gone. Finalize a file still open.
    if let Some(r) = rec.take() {
        let (path, res, _) = finish(r);
        crate::info!("recording finalized at shutdown: {} {:?}", path.display(), res);
    }
}

fn feed(r: &mut Rec, p: &Packet, fmt: &Formats) {
    if r.error.is_some() {
        return;
    }
    if r.mux.is_none() {
        if !(p.video && p.key && p.time >= r.from) {
            return;
        }
        match Muxer::create(&r.path, fmt) {
            Ok(m) => r.mux = Some(m),
            Err(e) => {
                r.error = Some(e);
                return;
            }
        }
    }
    if let Some(m) = r.mux.as_mut() {
        if let Err(e) = m.write(p) {
            crate::error!("{e}");
            r.error = Some(e);
        }
    }
}

fn finish(r: Rec) -> RecResult {
    let path = r.path.clone();
    match (r.mux, r.error) {
        (Some(m), err) => {
            let frames = m.frames;
            let res = m.finish();
            (path, err.map(Err).unwrap_or(res), frames)
        }
        (None, Some(e)) => (path, Err(e), 0),
        (None, None) => (path, Err("Recording stopped before the first keyframe arrived.".into()), 0),
    }
}

fn write_clip(path: &PathBuf, fmt: &Formats, packets: &[Packet]) -> Res<(PathBuf, f64)> {
    let mut m = Muxer::create(path, fmt)?;
    for p in packets {
        m.write(p)?;
    }
    let secs = m.duration_secs();
    m.finish()?;
    crate::info!("clip saved: {} ({:.1} s)", path.display(), secs);
    Ok((path.clone(), secs))
}
