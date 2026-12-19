//! MP4 writer for already-encoded packets (sink writer in passthrough mode:
//! input type == output type, so nothing is re-encoded).

use std::path::{Path, PathBuf};

use windows::Win32::Media::MediaFoundation::*;
use windows::core::HSTRING;

use crate::mfutil::{self, Formats, Packet};
use crate::util::{Ctx, Res};

pub struct Muxer {
    writer: IMFSinkWriter,
    video: u32,
    audio: Option<u32>,
    /// Pipeline time of the first written keyframe (becomes 0 in the file).
    base: Option<i64>,
    last_video: i64,
    last_audio: i64,
    pub frames: u64,
    pub path: PathBuf,
}

impl Muxer {
    pub fn create(path: &Path, f: &Formats) -> Res<Muxer> {
        if f.video_header.is_empty() {
            return Err("No video keyframe has been encoded yet".into());
        }
        unsafe {
            let a = mfutil::attrs(2)?;
            a.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4).ctx("writer attrs")?;
            // We feed both streams from one thread; never block on interleaving.
            a.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1).ctx("writer attrs")?;
            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &a)
                .ctx("Cannot create the output file (is the folder writable?)")?;

            let vt = mfutil::video_out_type(f)?;
            let video = writer.AddStream(&vt).ctx("MP4 video stream")?;
            writer.SetInputMediaType(video, &vt, None).ctx("MP4 video passthrough")?;

            let audio = match &f.audio {
                Some(ud) => {
                    let at = mfutil::audio_media_type(&MFAudioFormat_AAC)?;
                    at.SetBlob(&MF_MT_USER_DATA, ud).ctx("AAC config")?;
                    let idx = writer.AddStream(&at).ctx("MP4 audio stream")?;
                    writer.SetInputMediaType(idx, &at, None).ctx("MP4 audio passthrough")?;
                    Some(idx)
                }
                None => None,
            };
            writer.BeginWriting().ctx("Could not start writing the MP4")?;
            Ok(Muxer {
                writer,
                video,
                audio,
                base: None,
                last_video: i64::MIN,
                last_audio: i64::MIN,
                frames: 0,
                path: path.to_path_buf(),
            })
        }
    }

    /// Writes a packet. The file starts at the first video keyframe; earlier
    /// or out-of-order packets are skipped.
    pub fn write(&mut self, p: &Packet) -> Res<()> {
        let base = match self.base {
            Some(b) => b,
            None if p.video && p.key => {
                self.base = Some(p.time);
                p.time
            }
            None => return Ok(()),
        };
        let t = p.time - base;
        if t < 0 {
            return Ok(());
        }
        let (stream, last) = if p.video {
            (self.video, &mut self.last_video)
        } else {
            match self.audio {
                Some(a) => (a, &mut self.last_audio),
                None => return Ok(()),
            }
        };
        if t <= *last {
            return Ok(());
        }
        *last = t;
        let s = mfutil::sample_from_bytes(&p.data, t, p.duration)?;
        unsafe {
            if p.key && p.video {
                let _ = s.SetUINT32(&MFSampleExtension_CleanPoint, 1);
            }
            self.writer.WriteSample(stream, &s).ctx("Writing the MP4 failed")?;
        }
        if p.video {
            self.frames += 1;
        }
        Ok(())
    }

    pub fn duration_secs(&self) -> f64 {
        self.last_video.max(0) as f64 / 10_000_000.0
    }

    /// Finishes the file. A file with no video is deleted.
    pub fn finish(self) -> Res<()> {
        if self.frames == 0 {
            drop(self.writer);
            let _ = std::fs::remove_file(&self.path);
            return Err("Nothing was recorded (no video frames).".into());
        }
        unsafe { self.writer.Finalize() }.ctx("Could not finalize the MP4 file")
    }
}

/// Picks a unique `<prefix>_YYYY-MM-DD_HH-MM-SS.mp4` path in `dir`.
pub fn unique_path(dir: &Path, prefix: &str) -> PathBuf {
    let base = format!("{prefix}_{}", crate::util::local_timestamp());
    let mut p = dir.join(format!("{base}.mp4"));
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{base}_{n}.mp4"));
        n += 1;
    }
    p
}
