//! H.264 encoder MFT driven directly (no sink writer), so the encoded frames
//! can go both to the in-memory replay buffer and to a recording file.
//!
//! Hardware encoders (AMD AMF, Intel QSV, NVENC MFTs) are asynchronous and
//! D3D11-aware: they take our NV12 GPU textures directly. If none works we
//! fall back to the Microsoft software encoder (frames copied to RAM).

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

use crate::config::{Codec, Preset};
use crate::gpu::Gpu;
use crate::mfutil::{self, Packet, codec_subtype, enum_mfts, get_string, with_sample_bytes, video_media_type};
use crate::recorder::RecShared;
use crate::replay::Output;
use crate::util::{Ctx, Res, SendBox, describe_error};

pub struct VencConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
    pub preset: Preset,
    pub codec: Codec,
}

/// Force a keyframe if none came out for this long (VFR: the frame-count GOP
/// would otherwise stretch on a static screen; clips start on keyframes).
const KEY_EVERY: i64 = 12_000_000;

pub struct VideoEncoder {
    mft: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    api: Option<ICodecAPI>,
    provides_samples: bool,
    out_size: u32,
    d3d_aware: bool,
    width: u32,
    height: u32,
    interval: i64,
    last_key: i64,
    key_requested: i64,
    key_warned: bool,
    pub name: String,
    pub hardware: bool,
    /// Codec actually in use (HEVC falls back to H.264 if unavailable).
    pub codec: Codec,
}

fn set_codec(codec: &ICodecAPI, key: &windows::core::GUID, v: u32) -> bool {
    unsafe { codec.SetValue(key, &VARIANT::from(v)).is_ok() }
}

fn set_codec_bool(codec: &ICodecAPI, key: &windows::core::GUID, v: bool) -> bool {
    unsafe { codec.SetValue(key, &VARIANT::from(v)).is_ok() }
}

impl VideoEncoder {
    pub fn new(gpu: &Gpu, c: &VencConfig) -> Res<VideoEncoder> {
        let force_sw = std::env::var_os("REPLAYLET_FORCE_SOFTWARE").is_some();
        let flags_hw = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
        let flags_sw = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
        let mut last_err = String::from("No H.264 encoder is installed");
        let codecs: &[Codec] = if c.codec == Codec::Hevc { &[Codec::Hevc, Codec::H264] } else { &[Codec::H264] };
        for &codec in codecs {
          for hw in [true, false] {
            if hw && force_sw {
                continue;
            }
            let list = enum_mfts(
                MFT_CATEGORY_VIDEO_ENCODER,
                if hw { flags_hw } else { flags_sw },
                MFMediaType_Video,
                MFVideoFormat_NV12,
                codec_subtype(codec),
            );
            if codec != c.codec && hw {
                crate::warn!("no usable {} encoder; falling back to {}", c.codec.short(), codec.short());
            }
            for act in list {
                match Self::open(&act, gpu, c, hw, codec) {
                    Ok(e) => return Ok(e),
                    Err(e) => {
                        crate::warn!("encoder candidate rejected: {e}");
                        last_err = e;
                        unsafe {
                            let _ = act.ShutdownObject();
                        }
                    }
                }
            }
          }
        }
        Err(last_err)
    }

    fn open(act: &IMFActivate, gpu: &Gpu, c: &VencConfig, hardware: bool, codec: Codec) -> Res<VideoEncoder> {
        unsafe {
            let a: IMFAttributes = act.cast().ctx("activate attributes")?;
            let vendor = get_string(&a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute).map(|v| match v.to_ascii_uppercase().as_str() {
                "VEN_1002" | "VEN_1022" => "AMD".to_string(),
                "VEN_8086" => "Intel".to_string(),
                "VEN_10DE" => "NVIDIA".to_string(),
                _ => v,
            });
            let friendly = get_string(&a, &MFT_FRIENDLY_NAME_Attribute);
            let name = match (friendly, vendor) {
                (Some(n), Some(v)) if !n.to_ascii_uppercase().contains(&v.to_ascii_uppercase()) => format!("{v} {n}"),
                (Some(n), _) => n,
                (None, Some(v)) => format!("{v} {} hardware encoder", codec.short()),
                (None, None) if hardware => format!("{} hardware encoder", codec.short()),
                (None, None) => format!("Microsoft {} software encoder", codec.short()),
            };

            let start = Instant::now();
            let mft: IMFTransform = act.ActivateObject().ctx("Could not load the H.264 encoder")?;
            crate::info!("startup MFT activation: {:.2} ms", start.elapsed().as_secs_f64() * 1000.);
            let init = Instant::now();
            let ta = mft.GetAttributes().ok();
            let is_async = ta.as_ref().map(|t| t.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0).unwrap_or(false);
            if is_async {
                ta.as_ref().unwrap().SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).ctx("async unlock")?;
            }
            let d3d_aware = ta.as_ref().map(|t| t.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0).unwrap_or(false);
            if hardware && !d3d_aware {
                return Err(format!("{name}: not Direct3D 11 aware"));
            }
            if d3d_aware {
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize)
                    .ctx("encoder D3D manager")?;
            }

            // Tuning (must precede SetOutputType for some encoders). Each is optional.
            let api: Option<ICodecAPI> = mft.cast().ok();
            if let Some(cd) = &api {
                set_codec(cd, &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32);
                set_codec(cd, &CODECAPI_AVEncCommonMeanBitRate, c.kbps * 1000);
                set_codec(cd, &CODECAPI_AVEncCommonQualityVsSpeed, c.preset.quality_vs_speed());
                // 1 s GOP: clips can start within a second of the requested point.
                set_codec(cd, &CODECAPI_AVEncMPVGOPSize, c.fps);
                // No B-frames: decode order == display order (simple, low latency).
                set_codec(cd, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
                // Low-latency mode: no lookahead/reordering, fewer frames held in
                // the encoder (less VRAM, less work per frame).
                if std::env::var_os("REPLAYLET_NO_LOWLATENCY").is_none() {
                    set_codec_bool(cd, &CODECAPI_AVLowLatencyMode, true);
                }
            }

            let f = mfutil::Formats {
                width: c.width,
                height: c.height,
                fps: c.fps,
                kbps: c.kbps,
                codec,
                video_header: Vec::new(),
                audio: None,
            };
            let out = mfutil::video_out_type(&f)?;
            mft.SetOutputType(0, &out, 0).ctx(&format!("{name}: output type rejected"))?;
            let input = video_media_type(&MFVideoFormat_NV12, c.width, c.height, c.fps)?;
            if mft.SetInputType(0, &input, 0).is_err() {
                // Try the encoder's own NV12 input type with our size/rate applied.
                let mut ok = false;
                for i in 0..32 {
                    let Ok(t) = mft.GetInputAvailableType(0, i) else { break };
                    if t.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                        let _ = t.SetUINT64(&MF_MT_FRAME_SIZE, ((c.width as u64) << 32) | c.height as u64);
                        let _ = t.SetUINT64(&MF_MT_FRAME_RATE, ((c.fps as u64) << 32) | 1);
                        ok = mft.SetInputType(0, &t, 0).is_ok();
                        break;
                    }
                }
                if !ok {
                    return Err(format!("{name}: does not accept NV12 {}x{}", c.width, c.height));
                }
            }
            let info = mft.GetOutputStreamInfo(0).ctx("output stream info")?;
            let provides_samples = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;

            let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).ctx("begin streaming")?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).ctx("start of stream")?;
            let events = if is_async { Some(mft.cast::<IMFMediaEventGenerator>().ctx("encoder events")?) } else { None };

            crate::info!("startup encoder configuration + begin streaming: {:.2} ms", init.elapsed().as_secs_f64() * 1000.);
            Ok(VideoEncoder {
                mft,
                events,
                api,
                provides_samples,
                out_size: info.cbSize.max(1 << 20),
                d3d_aware,
                width: c.width,
                height: c.height,
                interval: 10_000_000 / c.fps as i64,
                last_key: i64::MIN / 2,
                key_requested: i64::MIN / 2,
                key_warned: false,
                name,
                hardware,
                codec,
            })
        }
    }

    /// Encoder thread body. Ends when the frame channel closes (after draining).
    pub fn run(mut self, rx: Receiver<SendBox<IMFSample>>, hub: Output, shared: Arc<RecShared>) {
        let r = if self.events.is_some() { self.run_async(&rx, &hub, &shared) } else { self.run_sync(&rx, &hub, &shared) };
        if let Err(e) = r {
            shared.finish(&e, true);
        }
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }

    fn run_async(&mut self, rx: &Receiver<SendBox<IMFSample>>, hub: &Output, shared: &RecShared) -> Res<()> {
        let ev = self.events.clone().unwrap();
        let mut draining: Option<Instant> = None;
        loop {
            let flags = if draining.is_some() { MF_EVENT_FLAG_NO_WAIT } else { MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0) };
            let e = match unsafe { ev.GetEvent(flags) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if draining.map(|d| d.elapsed() > Duration::from_secs(3)).unwrap_or(false) {
                        crate::warn!("encoder drain timed out");
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(e) => return Err(describe_error("Video encoder stopped", &e)),
            };
            let t = unsafe { e.GetType() }.ctx("encoder event")?;
            if t == METransformNeedInput.0 as u32 {
                if draining.is_some() {
                    continue;
                }
                match rx.recv() {
                    Ok(s) => self.feed(s.0, shared)?,
                    Err(_) => unsafe {
                        let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                        self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0).ctx("encoder drain")?;
                        draining = Some(Instant::now());
                    },
                }
            } else if t == METransformHaveOutput.0 as u32 {
                self.pull(hub)?;
            } else if t == METransformDrainComplete.0 as u32 {
                return Ok(());
            }
        }
    }

    fn run_sync(&mut self, rx: &Receiver<SendBox<IMFSample>>, hub: &Output, shared: &RecShared) -> Res<()> {
        for s in rx.iter() {
            self.feed(s.0, shared)?;
            while self.pull(hub)? {}
        }
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        while self.pull(hub)? {}
        Ok(())
    }

    fn feed(&mut self, sample: IMFSample, shared: &RecShared) -> Res<()> {
        let t = unsafe { sample.GetSampleTime() }.unwrap_or(0);
        let overdue = t - self.last_key >= KEY_EVERY && t - self.key_requested >= KEY_EVERY / 2;
        if shared.force_key.swap(false, Ordering::SeqCst) || overdue {
            self.key_requested = t;
            if let Some(c) = &self.api {
                if !set_codec(c, &CODECAPI_AVEncVideoForceKeyFrame, 1) && !self.key_warned {
                    self.key_warned = true;
                    crate::info!("encoder ignores forced keyframes; relying on its regular GOP");
                }
            }
        }
        let sample = if self.d3d_aware { sample } else { self.to_system_memory(&sample)? };
        unsafe { self.mft.ProcessInput(0, &sample, 0) }.ctx("Video encoding failed")
    }

    /// Software encoder only: copy the NV12 GPU surface to system memory.
    fn to_system_memory(&self, s: &IMFSample) -> Res<IMFSample> {
        unsafe {
            let buf = s.GetBufferByIndex(0).ctx("sample buffer")?;
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut p, None, Some(&mut len)).ctx("NV12 readback")?;
            let need = (self.width * self.height * 3 / 2) as usize;
            let bytes = std::slice::from_raw_parts(p, (len as usize).min(need)).to_vec();
            let _ = buf.Unlock();
            mfutil::sample_from_bytes(&bytes, s.GetSampleTime().unwrap_or(0), s.GetSampleDuration().unwrap_or(self.interval))
        }
    }

    /// Pulls one output; returns false when the encoder needs more input.
    fn pull(&mut self, hub: &Output) -> Res<bool> {
        unsafe {
            let provided = if self.provides_samples {
                None
            } else {
                let buf = MFCreateMemoryBuffer(self.out_size).ctx("output buffer")?;
                let s = MFCreateSample().ctx("output sample")?;
                s.AddBuffer(&buf).ctx("output sample")?;
                Some(s)
            };
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let r = self.mft.ProcessOutput(0, &mut out, &mut status);
            let sample = ManuallyDrop::take(&mut out[0].pSample);
            drop(ManuallyDrop::take(&mut out[0].pEvents));
            match r {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    let t = self.mft.GetOutputAvailableType(0, 0).ctx("encoder format change")?;
                    self.mft.SetOutputType(0, &t, 0).ctx("encoder format change")?;
                    return Ok(true);
                }
                Err(e) => return Err(describe_error("Video encoding failed", &e)),
            }
            let Some(s) = sample else { return Ok(true) };
            let p = Packet {
                video: true,
                key: s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0,
                time: s.GetSampleTime().unwrap_or(0),
                duration: s.GetSampleDuration().unwrap_or(self.interval),
                data: Vec::new(),
            };
            if p.key {
                self.last_key = p.time;
            }
            with_sample_bytes(&s, |data| hub.push(p, Some(data)))?;
            Ok(true)
        }
    }
}
