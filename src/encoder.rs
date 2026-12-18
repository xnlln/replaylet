//! Media Foundation sink writer: H.264 (hardware MFT preferred) + AAC into MP4.
//!
//! The sink writer is given our D3D11 device (MF_SINK_WRITER_D3D_MANAGER) and
//! hardware transforms are enabled, so on AMD it loads the AMF H.264 encoder
//! MFT and consumes our NV12 GPU textures directly. If that path fails we retry
//! with software transforms (Microsoft H.264 encoder).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use windows::Win32::Media::MediaFoundation::*;
use windows::core::{GUID, HSTRING, Interface, PWSTR};

use crate::config::Preset;
use crate::gpu::Gpu;
use crate::recorder::RecShared;
use crate::util::{Ctx, Res, SendBox};

pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;

pub enum EncMsg {
    /// NV12 GPU sample with time/duration already set (100 ns, relative to t0).
    Video(SendBox<IMFSample>),
    /// Interleaved stereo 16-bit PCM at 48 kHz.
    Audio { pcm: Vec<i16>, time: i64, duration: i64 },
}

pub struct EncoderConfig {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
    pub preset: Preset,
    pub audio: bool,
}

pub struct Encoder {
    writer: IMFSinkWriter,
    video: u32,
    audio: Option<u32>,
    pub name: String,
    pub hardware: bool,
}

fn attrs(n: u32) -> Res<IMFAttributes> {
    let mut a: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut a, n) }.ctx("MFCreateAttributes")?;
    a.ok_or_else(|| "MFCreateAttributes returned nothing".into())
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

pub fn video_media_type(subtype: &GUID, w: u32, h: u32, fps: u32) -> Res<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType().ctx("MFCreateMediaType")?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ctx("media type")?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype).ctx("media type")?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h)).ctx("media type")?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).ctx("media type")?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).ctx("media type")?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).ctx("media type")?;
        // BT.709 limited range: matches what the video processor writes.
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32).ctx("media type")?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32).ctx("media type")?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32).ctx("media type")?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32).ctx("media type")?;
        Ok(t)
    }
}

fn audio_media_type(subtype: &GUID) -> Res<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType().ctx("MFCreateMediaType")?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).ctx("audio type")?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype).ctx("audio type")?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).ctx("audio type")?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE).ctx("audio type")?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS).ctx("audio type")?;
        Ok(t)
    }
}

impl Encoder {
    pub fn new(cfg: &EncoderConfig, gpu: &Gpu) -> Res<Encoder> {
        let force_sw = std::env::var_os("SWIFT_FORCE_SOFTWARE").is_some();
        if !force_sw {
            match Self::create(cfg, gpu, true) {
                Ok(e) => return Ok(e),
                Err(e) => {
                    crate::warn!("hardware encoder path failed: {e}; trying software encoder");
                    let _ = std::fs::remove_file(&cfg.path);
                }
            }
        }
        Self::create(cfg, gpu, false)
    }

    fn create(cfg: &EncoderConfig, gpu: &Gpu, hardware: bool) -> Res<Encoder> {
        unsafe {
            let a = attrs(4)?;
            a.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, hardware as u32).ctx("writer attrs")?;
            a.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &gpu.manager).ctx("writer attrs")?;
            a.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4).ctx("writer attrs")?;
            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(cfg.path.as_os_str()), None, &a)
                .ctx("Cannot create the output file (is the folder writable?)")?;

            // ---- video stream
            let out = video_media_type(&MFVideoFormat_H264, cfg.width, cfg.height, cfg.fps)?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, cfg.kbps * 1000).ctx("bitrate")?;
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32).ctx("profile")?;
            let video = writer.AddStream(&out).ctx("AddStream (H.264)")?;
            let input = video_media_type(&MFVideoFormat_NV12, cfg.width, cfg.height, cfg.fps)?;

            // Encoder knobs (ICodecAPI via the sink writer). Retried without them
            // if an encoder refuses any of these settings.
            let params = attrs(4)?;
            params.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32).ok();
            params.SetUINT32(&CODECAPI_AVEncCommonMeanBitRate, cfg.kbps * 1000).ok();
            params.SetUINT32(&CODECAPI_AVEncCommonQualityVsSpeed, cfg.preset.quality_vs_speed()).ok();
            params.SetUINT32(&CODECAPI_AVEncMPVGOPSize, cfg.fps * 2).ok();
            if let Err(e) = writer.SetInputMediaType(video, &input, &params) {
                crate::warn!("encoder rejected tuning parameters ({}), using defaults", e.message());
                writer.SetInputMediaType(video, &input, None).ctx("Encoder does not accept NV12 input")?;
            }

            // ---- audio stream
            let audio = if cfg.audio {
                let aout = audio_media_type(&MFAudioFormat_AAC)?;
                aout.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000).ctx("aac bitrate")?; // 192 kbps
                let idx = writer.AddStream(&aout).ctx("AddStream (AAC)")?;
                let ain = audio_media_type(&MFAudioFormat_PCM)?;
                ain.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 2 * AUDIO_CHANNELS).ctx("pcm type")?;
                ain.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 2 * AUDIO_CHANNELS * AUDIO_RATE).ctx("pcm type")?;
                writer.SetInputMediaType(idx, &ain, None).ctx("AAC encoder setup failed")?;
                Some(idx)
            } else {
                None
            };

            writer.BeginWriting().ctx("Could not start the encoder")?;

            let (name, is_hw) = identify_encoder(&writer, video);
            if hardware && !is_hw {
                crate::warn!("hardware transforms enabled but a software encoder was selected");
            }
            Ok(Encoder { writer, video, audio, name, hardware: is_hw })
        }
    }

    /// Encoder thread body: writes samples until all senders are gone, then finalizes.
    pub fn run(self, rx: Receiver<EncMsg>, shared: Arc<RecShared>) -> Res<()> {
        let mut error: Option<String> = None;
        let mut first_video = true;
        for msg in rx.iter() {
            let r = match msg {
                EncMsg::Video(s) => {
                    if first_video {
                        first_video = false;
                        unsafe {
                            let _ = s.0.SetUINT32(&MFSampleExtension_CleanPoint, 1);
                        }
                    }
                    unsafe { self.writer.WriteSample(self.video, &s.0) }.ctx("Video encoding failed")
                }
                EncMsg::Audio { pcm, time, duration } => match self.audio {
                    Some(idx) => self.write_audio(idx, &pcm, time, duration),
                    None => Ok(()),
                },
            };
            if let Err(e) = r {
                shared.finish(&e, true);
                error = Some(e);
                break; // dropping rx makes the producers stop
            }
        }
        drop(rx);
        let fin = unsafe { self.writer.Finalize() }.ctx("Could not finalize the MP4 file");
        match (error, fin) {
            (Some(e), _) => Err(e),
            (None, r) => r,
        }
    }

    fn write_audio(&self, idx: u32, pcm: &[i16], time: i64, duration: i64) -> Res<()> {
        let bytes = (pcm.len() * 2) as u32;
        if bytes == 0 {
            return Ok(());
        }
        unsafe {
            let buf = MFCreateMemoryBuffer(bytes).ctx("MFCreateMemoryBuffer")?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None).ctx("audio buffer lock")?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, p, bytes as usize);
            buf.Unlock().ctx("audio buffer unlock")?;
            buf.SetCurrentLength(bytes).ctx("audio buffer length")?;
            let s = MFCreateSample().ctx("MFCreateSample")?;
            s.AddBuffer(&buf).ctx("AddBuffer")?;
            s.SetSampleTime(time).ctx("audio time")?;
            s.SetSampleDuration(duration).ctx("audio duration")?;
            self.writer.WriteSample(idx, &s).ctx("Audio encoding failed")
        }
    }
}

/// Finds the H.264 encoder MFT the sink writer loaded and reports its name.
fn identify_encoder(writer: &IMFSinkWriter, stream: u32) -> (String, bool) {
    let Ok(ex) = writer.cast::<IMFSinkWriterEx>() else {
        return ("unknown encoder".into(), false);
    };
    for i in 0..16 {
        let mut cat = GUID::zeroed();
        let mut t: Option<IMFTransform> = None;
        if unsafe { ex.GetTransformForStream(stream, i, Some(&mut cat), &mut t) }.is_err() {
            break;
        }
        if cat != MFT_CATEGORY_VIDEO_ENCODER {
            continue;
        }
        let Some(t) = t else { continue };
        let Ok(a) = (unsafe { t.GetAttributes() }) else {
            return ("H.264 encoder (no attributes)".into(), false);
        };
        let hw = get_string(&a, &MFT_ENUM_HARDWARE_URL_Attribute).is_some();
        let vendor = get_string(&a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute).map(|v| {
            match v.to_ascii_uppercase().as_str() {
                "VEN_1002" | "VEN_1022" => "AMD".to_string(),
                "VEN_8086" => "Intel".to_string(),
                "VEN_10DE" => "NVIDIA".to_string(),
                _ => v,
            }
        });
        // Friendly name, else the name the MFT was registered with (via its CLSID).
        let name = get_string(&a, &MFT_FRIENDLY_NAME_Attribute).or_else(|| unsafe {
            let clsid = a.GetGUID(&MFT_TRANSFORM_CLSID_Attribute).ok()?;
            let mut p = PWSTR::null();
            MFTGetInfo(clsid, Some(&mut p), None, None, None, None, None).ok()?;
            let s = p.to_string().ok();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as _));
            s
        });
        let name = match (name, vendor) {
            (Some(n), Some(v)) if !n.to_ascii_uppercase().contains(&v.to_ascii_uppercase()) => format!("{v} {n}"),
            (Some(n), _) => n,
            (None, Some(v)) => format!("{v} H.264 hardware encoder"),
            (None, None) if hw => "H.264 hardware encoder".into(),
            (None, None) => "Microsoft H.264 software encoder".into(),
        };
        return (name, hw);
    }
    ("unknown encoder".into(), false)
}

fn get_string(a: &IMFAttributes, key: &GUID) -> Option<String> {
    unsafe {
        let mut p = PWSTR::null();
        let mut len = 0u32;
        a.GetAllocatedString(key, &mut p, &mut len).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as _));
        s
    }
}

/// Picks a unique `Recording_YYYY-MM-DD_HH-MM-SS.mp4` path in `dir`.
pub fn unique_path(dir: &Path) -> PathBuf {
    let base = format!("Recording_{}", crate::util::local_timestamp());
    let mut p = dir.join(format!("{base}.mp4"));
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{base}_{n}.mp4"));
        n += 1;
    }
    p
}
