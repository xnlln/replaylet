//! Packet hub: every encoded packet lands here once, then goes to
//!  * the replay ring (last N seconds kept in RAM, compressed), and
//!  * the active recording file, if any.
//!
//! Producers append directly to reusable pages. Clip snapshots share those
//! pages, so neither disk IO nor copying an entire clip holds the ring lock.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender};

use crate::mfutil::{Formats, Packet, param_sets};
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
    /// How many seconds the ring keeps (0 = replay off).
    SetKeep(u32),
}

const SEC: i64 = 10_000_000;

#[derive(Clone, Copy)]
struct Meta {
    video: bool,
    key: bool,
    time: i64,
    duration: i64,
    /// Absolute byte position in the encoded stream.
    off: u64,
    len: u32,
}

const PAGE: usize = 256 * 1024;

#[derive(Clone, Default)]
struct Ring {
    pages: VecDeque<Arc<Vec<u8>>>,
    first_page: u64,
    end: u64,
    meta: VecDeque<Meta>,
    base_seq: u64,
    keys: VecDeque<u64>,
    newest_video: i64,
}

impl Ring {
    fn push(&mut self, p: &Packet, mut data: &[u8], spare: &mut Vec<Arc<Vec<u8>>>) {
        if p.video {
            self.newest_video = p.time;
            if p.key {
                self.keys.push_back(self.base_seq + self.meta.len() as u64);
            }
        }
        self.meta.push_back(Meta {
            video: p.video, key: p.key, time: p.time, duration: p.duration,
            off: self.end, len: data.len() as u32,
        });
        while !data.is_empty() {
            let offset = (self.end % PAGE as u64) as usize;
            if offset == 0 {
                self.pages.push_back(spare.pop().unwrap_or_else(|| Arc::new(Vec::with_capacity(PAGE))));
            }
            // Only the unfinished tail can need a copy during a clip save.
            let page = Arc::make_mut(self.pages.back_mut().unwrap());
            if page.capacity() < PAGE {
                // Vec::clone only preserves the length of the shared tail.
                page.reserve_exact(PAGE - offset);
            }
            let n = data.len().min(PAGE - offset);
            page.extend_from_slice(&data[..n]);
            self.end += n as u64;
            data = &data[n..];
        }
    }

    fn meta_at(&self, seq: u64) -> &Meta {
        &self.meta[(seq - self.base_seq) as usize]
    }

    /// Drops everything before the newest keyframe that is at or before
    /// `newest − keep`, so that keyframe stays the oldest thing kept.
    fn trim(&mut self, keep_secs: u32, spare: &mut Vec<Arc<Vec<u8>>>) {
        let cutoff = self.newest_video - keep_secs as i64 * SEC;
        while self.keys.len() >= 2 && self.meta_at(self.keys[1]).time <= cutoff {
            self.keys.pop_front();
            let keep_from = self.keys[0];
            while self.base_seq < keep_from {
                self.meta.pop_front();
                self.base_seq += 1;
            }
        }
        let first = self.meta.front().map_or(self.end, |m| m.off) / PAGE as u64;
        while self.first_page < first {
            let mut page = self.pages.pop_front().unwrap();
            self.first_page += 1;
            // Cache up to 2 MiB of expired pages for the next GOP.
            if spare.len() < 8 && let Some(bytes) = Arc::get_mut(&mut page) {
                bytes.clear();
                spare.push(page);
            }
        }
    }

    fn buffered_ms(&self) -> i64 {
        self.keys.front().map(|&k| (self.newest_video - self.meta_at(k).time) / 10_000).unwrap_or(0)
    }

    fn packet(&self, m: &Meta) -> Packet {
        let mut data = Vec::with_capacity(m.len as usize);
        while data.len() < m.len as usize {
            let off = m.off + data.len() as u64;
            let page = &self.pages[(off / PAGE as u64 - self.first_page) as usize];
            let start = (off % PAGE as u64) as usize;
            let n = (PAGE - start).min(m.len as usize - data.len());
            data.extend_from_slice(&page[start..start + n]);
        }
        Packet {
            video: m.video,
            key: m.key,
            time: m.time,
            duration: m.duration,
            data,
        }
    }

    /// Packets for a clip of the last `secs` seconds, starting on the last
    /// keyframe at or before the requested start.
    fn clip(&self, secs: u32) -> Option<impl Iterator<Item = Packet> + '_> {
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
                .filter(move |(i, m)| if m.video { *i >= first } else { m.time >= t0 })
                .map(|(_, m)| self.packet(m)),
        )
    }
}

pub struct Buffer {
    fmt: Formats,
    keep: u32,
    ring: Ring,
    spare: Vec<Arc<Vec<u8>>>,
    recording: bool,
}

impl Buffer {
    pub fn new(fmt: Formats, keep: u32) -> Self {
        Self { fmt, keep, ring: Ring::default(), spare: Vec::new(), recording: false }
    }

    fn trim(&mut self, shared: &RecShared) {
        if self.keep == 0 {
            self.ring = Ring::default();
            self.spare.clear();
        } else {
            self.ring.trim(self.keep, &mut self.spare);
        }
        shared.buffered_ms.store(self.ring.buffered_ms(), Ordering::Relaxed);
        shared.ring_bytes.store(((self.ring.pages.len() + self.spare.len()) * PAGE) as u64, Ordering::Relaxed);
    }
}

/// The writer channel carries packets only during a recording.
#[derive(Clone)]
pub struct Output {
    pub buffer: Arc<Mutex<Buffer>>,
    pub writer: Sender<HubMsg>,
    pub shared: Arc<RecShared>,
}

impl Output {
    // Video borrows a locked MF buffer for the duration of this call. Audio
    // already owns its bytes and can transfer them to the writer unchanged.
    pub fn push(&self, mut packet: Packet, video: Option<&[u8]>) {
        let mut b = self.buffer.lock().unwrap();
        let data = video.unwrap_or(&packet.data);
        if packet.video && packet.key && b.fmt.video_header.is_empty()
            && let Some(h) = param_sets(b.fmt.codec, data)
        {
            b.fmt.video_header = h;
        }
        if b.keep != 0 {
            let Buffer { ring, spare, .. } = &mut *b;
            ring.push(&packet, data, spare);
            if packet.video {
                b.trim(&self.shared);
            }
        }
        if b.recording {
            if let Some(bytes) = video {
                packet.data = bytes.to_vec();
            }
            let _ = self.writer.send(HubMsg::Packet(packet));
        }
    }
}

struct Rec {
    path: PathBuf,
    from: i64,
    mux: Option<Muxer>,
    error: Option<String>,
}

pub fn run(rx: Receiver<HubMsg>, buffer: Arc<Mutex<Buffer>>, events: Sender<Command>, shared: Arc<RecShared>) {
    crate::util::com_init_mta();
    let mut fmt = buffer.lock().unwrap().fmt.clone();
    let mut rec: Option<Rec> = None;

    for msg in rx.iter() {
        match msg {
            HubMsg::Packet(p) => {
                if let Some(r) = rec.as_mut() {
                    if p.video && p.key && fmt.video_header.is_empty() {
                        fmt.video_header = buffer.lock().unwrap().fmt.video_header.clone();
                    }
                    feed(r, &p, &fmt);
                }
            }
            HubMsg::StartRecording { path, from } => {
                if rec.is_none() {
                    buffer.lock().unwrap().recording = true;
                    shared.force_key.store(true, Ordering::SeqCst);
                    rec = Some(Rec { path, from, mux: None, error: None });
                }
            }
            HubMsg::StopRecording(reply) => {
                buffer.lock().unwrap().recording = false;
                let _ = reply.send(rec.take().map(finish));
            }
            HubMsg::SaveClip { path, secs } => {
                let (ring, fmt) = {
                    let b = buffer.lock().unwrap();
                    (b.ring.clone(), b.fmt.clone())
                };
                let on_failure = events.clone();
                let events = events.clone();
                let spawn = std::thread::Builder::new().name("replaylet-clip".into()).spawn(move || {
                    crate::power::eco_thread();
                    crate::util::com_init_mta();
                    let r = match ring.clip(secs) {
                        Some(packets) => write_clip(&path, &fmt, packets),
                        None => Err("The replay buffer is still empty — try again in a moment.".into()),
                    };
                    let _ = events.send(Command::ClipDone(r));
                });
                if spawn.is_err() {
                    let _ = on_failure.send(Command::ClipDone(Err("Could not start clip writer thread".into())));
                }
            }
            HubMsg::SetKeep(s) => {
                let mut b = buffer.lock().unwrap();
                b.keep = s;
                b.trim(&shared);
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

/// Writes a clip. If that fails (disk full, drive unplugged), the unplayable
/// partial file is removed.
fn write_clip(path: &PathBuf, fmt: &Formats, packets: impl Iterator<Item = Packet>) -> Res<(PathBuf, f64)> {
    let r = write_packets(path, fmt, packets);
    if r.is_err() {
        let _ = std::fs::remove_file(path);
    }
    r
}

fn write_packets(path: &PathBuf, fmt: &Formats, packets: impl Iterator<Item = Packet>) -> Res<(PathBuf, f64)> {
    let mut m = Muxer::create(path, fmt)?;
    for p in packets {
        m.write(&p)?;
    }
    let secs = m.duration_secs();
    m.finish()?;
    crate::info!("clip saved: {} ({:.1} s)", path.display(), secs);
    Ok((path.clone(), secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(t: i64, key: bool) -> Packet {
        Packet { time: t * SEC, duration: SEC, video: true, key, data: Vec::new() }
    }

    #[test]
    fn snapshot_survives_page_recycling_and_split_packets() {
        let mut ring = Ring::default();
        let mut spare = Vec::new();
        let a = vec![17; PAGE - 3];
        let b = vec![26; PAGE * 2 + 10];
        ring.push(&packet(0, true), &a, &mut spare);
        ring.push(&packet(1, false), &b, &mut spare);
        let snapshot = ring.clone();
        for t in 2..80 {
            ring.push(&packet(t, true), &a, &mut spare);
            ring.trim(2, &mut spare);
            assert!(ring.pages.len() <= 6);
        }
        let saved: Vec<_> = snapshot.clip(30).unwrap().collect();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].data, a);
        assert_eq!(saved[1].data, b);
        assert_eq!(ring.buffered_ms(), 2000);
        assert!(ring.clip(2).unwrap().all(|p| p.data == a));
    }

    #[test]
    fn a_failed_clip_leaves_no_file_behind() {
        let path = std::env::temp_dir().join(format!("replaylet-test-{}.mp4", std::process::id()));
        std::fs::write(&path, b"partial").unwrap();
        // No keyframe was encoded yet, so the MP4 cannot be written.
        let fmt = Formats {
            width: 1280, height: 720, fps: 30, kbps: 5000,
            codec: crate::config::Codec::H264, video_header: Vec::new(), audio: None,
        };
        assert!(write_clip(&path, &fmt, std::iter::empty()).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn keyframe_cutoff_and_late_audio() {
        let mut ring = Ring::default();
        let mut spare = Vec::new();
        assert!(ring.clip(4).is_none());
        for t in 0..10 {
            ring.push(&packet(t, t % 3 == 0), &[t as u8], &mut spare);
            let mut audio = packet(t - 1, true);
            audio.video = false;
            ring.push(&audio, &[99], &mut spare);
            ring.trim(4, &mut spare);
        }
        let saved: Vec<_> = ring.clip(4).unwrap().collect();
        assert!(saved[0].video && saved[0].key);
        assert_eq!(saved[0].time, 3 * SEC);
        assert!(saved.iter().all(|p| p.time >= 3 * SEC));
        assert_eq!(saved.iter().filter(|p| !p.video).count(), 6);
        assert_eq!(ring.clip(3).unwrap().next().unwrap().time, 6 * SEC);
        ring.trim(1, &mut spare);
        assert_eq!(ring.buffered_ms(), 3000);
    }

    #[test]
    fn replay_bypasses_writer_until_recording() {
        let fmt = Formats {
            width: 1920, height: 1080, fps: 60, kbps: 12000,
            codec: crate::config::Codec::H264, video_header: vec![1], audio: None,
        };
        let (writer, rx) = std::sync::mpsc::channel();
        let out = Output {
            buffer: Arc::new(Mutex::new(Buffer::new(fmt, 30))),
            writer,
            shared: Arc::new(RecShared::default()),
        };
        out.push(packet(0, true), Some(&[1, 2, 3]));
        assert!(rx.try_recv().is_err());
        assert_eq!(out.shared.ring_bytes.load(Ordering::Relaxed), PAGE as u64);
        {
            let mut b = out.buffer.lock().unwrap();
            b.recording = true;
            b.keep = 0;
            b.trim(&out.shared);
        }
        out.push(packet(1, true), Some(&[7, 8]));
        assert!(matches!(rx.try_recv(), Ok(HubMsg::Packet(p)) if p.data == [7, 8]));
        assert_eq!(out.shared.ring_bytes.load(Ordering::Relaxed), 0);
    }
}
