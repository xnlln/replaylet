//! Packet hub: every encoded packet lands here once, then goes to
//!  * the replay ring (last N seconds kept in RAM, compressed), and
//!  * the active recording file, if any.
//! Saving a clip copies references to the ring's packets (cheap) and writes
//! the MP4 on a separate thread, so encoding never stalls.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender};

use crate::mfutil::{Formats, Packet, h264_param_sets};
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

struct Rec {
    path: PathBuf,
    from: i64,
    mux: Option<Muxer>,
    error: Option<String>,
}

const SEC: i64 = 10_000_000;

pub fn run(rx: Receiver<HubMsg>, mut fmt: Formats, keep_secs: u32, events: Sender<Command>, shared: Arc<RecShared>) {
    let mut ring: VecDeque<Packet> = VecDeque::new();
    let mut keep = keep_secs;
    let mut newest_video = 0i64;
    let mut rec: Option<Rec> = None;

    for msg in rx.iter() {
        match msg {
            HubMsg::Packet(p) => {
                if p.video {
                    newest_video = p.time;
                    if p.key && fmt.video_header.is_empty() {
                        if let Some(h) = h264_param_sets(&p.data) {
                            fmt.video_header = h;
                        }
                    }
                }
                if let Some(r) = rec.as_mut() {
                    feed(r, &p, &fmt);
                }
                ring.push_back(p);
                // Keep `keep` seconds plus one GOP of slack (clips start on a keyframe).
                let span = (keep.max(2) as i64 + 2) * SEC;
                while ring.front().map(|f| newest_video - f.time > span).unwrap_or(false) {
                    ring.pop_front();
                }
                let oldest_key = ring.iter().find(|p| p.video && p.key).map(|p| p.time).unwrap_or(newest_video);
                shared.buffered_ms.store((newest_video - oldest_key) / 10_000, Ordering::Relaxed);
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
                let result = clip_packets(&ring, secs);
                let fmt = fmt.clone();
                let events = events.clone();
                let spawn = std::thread::Builder::new().name("swift-clip".into()).spawn(move || {
                    crate::util::com_init_mta();
                    let r = match result {
                        Some(packets) => write_clip(&path, &fmt, &packets),
                        None => Err("The replay buffer is still empty — try again in a moment.".into()),
                    };
                    let _ = events.send(Command::ClipDone(r));
                });
                if spawn.is_err() {
                    crate::error!("could not start clip writer thread");
                }
            }
            HubMsg::SetKeep(s) => keep = s,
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

/// The packets for a clip of the last `secs` seconds, starting on the last
/// keyframe at or before the requested start (so a clip is never shorter).
fn clip_packets(ring: &VecDeque<Packet>, secs: u32) -> Option<Vec<Packet>> {
    let newest = ring.iter().rev().find(|p| p.video)?.time;
    let from = newest - secs as i64 * SEC;
    let start = ring
        .iter()
        .rposition(|p| p.video && p.key && p.time <= from)
        .or_else(|| ring.iter().position(|p| p.video && p.key))?;
    let t0 = ring[start].time;
    let out: Vec<Packet> = ring
        .iter()
        .enumerate()
        .filter(|(i, p)| if p.video { *i >= start } else { p.time >= t0 })
        .map(|(_, p)| p.clone())
        .collect();
    Some(out)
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
