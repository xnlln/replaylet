//! Windows.Graphics.Capture (WGC) + D3D11 video processor.
//!
//! Frame path (all on the GPU):
//!   WGC BGRA texture --VideoProcessorBlt (scale + BGRA->NV12)--> NV12 texture
//!   from an MF sample pool --IMFSample--> encoder thread --> H.264 MFT.
//!
//! Two pacing modes:
//!  * variable frame rate (default): a frame is converted and encoded only when
//!    the screen changed (WGC signals FrameArrived), capped at the target fps.
//!    An unchanged screen costs ~nothing: the thread sleeps on an event and
//!    re-sends the last frame only twice a second.
//!  * constant frame rate: every tick sends the newest frame, or the previous
//!    one again when nothing changed (for editors that dislike VFR).
//! If the encoder falls behind, the sample pool or the bounded channel is full
//! and the frame is dropped.

use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent, WaitForSingleObject};
use windows::core::w;

use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface};

use crate::mfutil::video_media_type;
use crate::gpu::Gpu;
use crate::recorder::RecShared;
use crate::util::{Ctx, Res, SendBox, qpc_100ns};

#[derive(Clone, Copy, Debug)]
pub enum Target {
    Monitor(isize),
    Window(isize),
}

pub fn is_supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

pub fn create_item(target: Target) -> Res<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .ctx("Windows Graphics Capture is not available")?;
    unsafe {
        match target {
            Target::Monitor(h) => interop.CreateForMonitor(HMONITOR(h as _)).ctx("Cannot capture this display"),
            Target::Window(h) => interop.CreateForWindow(HWND(h as _)).ctx("Cannot capture this window"),
        }
    }
}

/// Output size for a source: the requested height, width from the source
/// aspect ratio (rounded to a multiple of 16, max 2560). The picture is
/// letterboxed if the source later changes shape (window resize).
pub fn output_size(src_w: i32, src_h: i32, height: u32) -> (u32, u32) {
    let (sw, sh) = (src_w.max(1) as f64, src_h.max(1) as f64);
    let w = (sw * height as f64 / sh / 16.0).round() as u32 * 16;
    (w.clamp(320, 2560), height)
}

const FMT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
const POOL_BUFFERS: i32 = 3;
/// VFR: an unchanged screen is still re-sent this often (100 ns units), so
/// players and the 1 s keyframe cadence stay regular.
const HEARTBEAT: i64 = 5_000_000;

/// Auto-reset Win32 event shared with the FrameArrived callback. Closed when
/// the last owner (capturer or the WinRT delegate) is dropped.
struct Event(HANDLE);
unsafe impl Send for Event {}
unsafe impl Sync for Event {}
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub struct Capturer {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    closed: Arc<AtomicBool>,
    pool_size: SizeInt32,
    conv: Converter,
    fps: u32,
    vfr: bool,
    frame_event: Arc<Event>,
    arrived_token: Option<i64>,
}

impl Capturer {
    pub fn new(gpu: &Gpu, item: GraphicsCaptureItem, cursor: bool, out_w: u32, out_h: u32, fps: u32, vfr: bool) -> Res<Capturer> {
        let size = item.Size().ctx("capture item size")?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&gpu.winrt_device, FMT, POOL_BUFFERS, size)
            .ctx("Could not create the capture frame pool")?;
        let session = pool.CreateCaptureSession(&item).ctx("Could not create the capture session")?;
        // Optional features: older Windows builds simply don't have them.
        if let Err(e) = session.SetIsCursorCaptureEnabled(cursor) {
            crate::warn!("cursor toggle not supported on this Windows build: {}", e.message());
        }
        if let Err(e) = session.SetIsBorderRequired(false) {
            crate::info!("capture border cannot be disabled on this Windows build: {}", e.message());
        }
        // Windows 11 24H2+: don't let the compositor copy frames faster than we use them.
        // Leave room for refresh quantization. The capture loop enforces the
        // final cap. A full interval lost frames on a 144 Hz desktop.
        let interval = 10_000_000 / fps as i64 * 9 / 10;
        if let Err(e) = session.SetMinUpdateInterval(TimeSpan { Duration: interval }) {
            crate::info!("WGC frame rate limit unavailable: {}", e.message());
        }
        // Keep WGC's complete frames. Dirty-only rendering would require
        // reconstructing skipped regions before encoding or repeating a frame.

        let closed = Arc::new(AtomicBool::new(false));
        let c = closed.clone();
        item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            c.store(true, Ordering::SeqCst);
            Ok(())
        }))
        .ctx("capture item Closed handler")?;

        let frame_event = Arc::new(Event(unsafe { CreateEventW(None, false, false, None) }.ctx("capture event")?));
        // CFR always wakes on its own clock and never waits for this event.
        let arrived_token = if vfr {
            let ev = frame_event.clone();
            pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
                unsafe { let _ = SetEvent(ev.0); }
                Ok(())
            })).ok()
        } else {
            None
        };

        let conv = Converter::new(gpu, out_w, out_h, fps)?;
        let start = qpc_100ns();
        session.StartCapture().ctx("Could not start capture")?;
        crate::info!("startup StartCapture: {:.2} ms", (qpc_100ns() - start) as f64 / 10_000.);
        Ok(Capturer { item, pool, session, closed, pool_size: size, conv, fps, vfr, frame_event, arrived_token })
    }

    /// Capture loop; returns when `shared.stop` is set or on a fatal error.
    pub fn run(mut self, t0: i64, shared: Arc<RecShared>, tx: SyncSender<SendBox<IMFSample>>) {
        // Ask MMCSS to schedule this thread ahead of a busy game.
        let mut task = 0u32;
        let _ = unsafe { AvSetMmThreadCharacteristicsW(w!("Capture"), &mut task) };
        let interval = 10_000_000 / self.fps as i64;
        let mut next_tick = qpc_100ns();
        let mut last: Option<Direct3D11CaptureFrame> = None;
        let mut last_sent = i64::MIN / 2;
        let mut first_frame_wait = 0u32;
        crate::info!("capture pacing: {}", if self.vfr { "variable frame rate (skip unchanged frames)" } else { "constant frame rate" });

        'run: while !shared.stop.load(Ordering::SeqCst) {
            // Rate cap: never faster than the target fps.
            let now = qpc_100ns();
            if next_tick > now {
                std::thread::sleep(std::time::Duration::from_nanos(((next_tick - now) * 100) as u64));
            }
            if self.closed.load(Ordering::SeqCst) {
                shared.finish("The captured window was closed; capture stopped.", false);
                break;
            }

            let mut fresh = match self.take_newest(&mut last) {
                Ok(f) => f,
                Err(e) => {
                    shared.finish(&e, true);
                    break;
                }
            };
            if self.vfr && !fresh && last.is_some() {
                // Nothing changed: sleep until WGC delivers a frame or the heartbeat is due.
                let deadline = last_sent + HEARTBEAT;
                loop {
                    let now = qpc_100ns();
                    if now >= deadline || shared.stop.load(Ordering::SeqCst) || self.closed.load(Ordering::SeqCst) {
                        break;
                    }
                    let ms = ((deadline - now) / 10_000).clamp(1, 100) as u32;
                    unsafe {
                        let _ = WaitForSingleObject(self.frame_event.0, ms);
                    }
                    match self.take_newest(&mut last) {
                        Ok(true) => {
                            fresh = true;
                            break;
                        }
                        Ok(false) => {}
                        Err(e) => {
                            shared.finish(&e, true);
                            break 'run;
                        }
                    }
                }
                if shared.stop.load(Ordering::SeqCst) || self.closed.load(Ordering::SeqCst) {
                    continue;
                }
            }
            let _ = fresh;

            let Some(frame) = last.as_ref() else {
                // Nothing captured yet (e.g. minimized window): wait up to ~5 s.
                first_frame_wait += 1;
                if first_frame_wait == (5 * self.fps) {
                    crate::warn!("no frames from the capture source yet");
                }
                next_tick = qpc_100ns() + interval;
                continue;
            };

            let now = qpc_100ns();
            let pts = if self.vfr { now - t0 } else { next_tick - t0 }.max(0);
            match self.convert(frame) {
                Ok(Some(sample)) => unsafe {
                    let _ = sample.SetSampleTime(pts);
                    let _ = sample.SetSampleDuration(interval);
                    match tx.try_send(SendBox(sample)) {
                        Ok(()) => {
                            shared.frames.fetch_add(1, Ordering::Relaxed);
                            last_sent = now;
                        }
                        Err(TrySendError::Full(_)) => {
                            shared.dropped.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(TrySendError::Disconnected(_)) => break,
                    }
                },
                Ok(None) => {
                    // Sample pool empty: encoder is behind, drop this frame.
                    shared.dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    shared.finish(&e, true);
                    break;
                }
            }

            next_tick += interval;
            let now = qpc_100ns();
            if self.vfr {
                if next_tick <= now {
                    next_tick = now + interval / 2; // was idle or late: re-anchor the grid
                }
            } else if now - next_tick > interval * 2 {
                // We fell far behind (system stall): skip ticks, count them as dropped.
                let behind = (now - next_tick) / interval;
                shared.dropped.fetch_add(behind as u64, Ordering::Relaxed);
                next_tick += behind * interval;
            }
        }

        if let Some(f) = last {
            let _ = f.Close();
        }
        let _ = self.session.Close();
        if let Some(t) = self.arrived_token.take() {
            let _ = self.pool.RemoveFrameArrived(t);
        }
        let _ = self.pool.Close();
        let _ = &self.item;
    }

    /// Takes the newest queued WGC frame (releasing older ones); handles source
    /// resizes. Returns whether a new frame arrived.
    fn take_newest(&mut self, last: &mut Option<Direct3D11CaptureFrame>) -> Res<bool> {
        let mut newest: Option<Direct3D11CaptureFrame> = None;
        while let Ok(f) = self.pool.TryGetNextFrame() {
            if let Some(old) = newest.replace(f) {
                let _ = old.Close();
            }
        }
        let Some(f) = newest else { return Ok(false) };
        if let Ok(cs) = f.ContentSize() {
            if cs.Width > 0 && cs.Height > 0 && (cs.Width != self.pool_size.Width || cs.Height != self.pool_size.Height) {
                crate::info!("source resized to {}x{}", cs.Width, cs.Height);
                self.pool
                    .Recreate(&self.conv.gpu.winrt_device, FMT, POOL_BUFFERS, cs)
                    .map_err(|e| crate::util::describe_error("Capture resize failed", &e))?;
                self.pool_size = cs;
            }
        }
        if let Some(old) = last.replace(f) {
            let _ = old.Close();
        }
        Ok(true)
    }

    fn convert(&mut self, frame: &Direct3D11CaptureFrame) -> Res<Option<IMFSample>> {
        let surface = frame.Surface().ctx("frame surface")?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast().ctx("IDirect3DDxgiInterfaceAccess")?;
        let tex: ID3D11Texture2D = unsafe { access.GetInterface() }.ctx("frame texture")?;
        let cs = frame.ContentSize().unwrap_or(self.pool_size);
        self.conv.convert(&tex, cs.Width.max(1) as u32, cs.Height.max(1) as u32)
    }
}

struct Vp {
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    in_w: u32,
    in_h: u32,
}

/// GPU scaler + color converter writing into pooled NV12 MF samples.
struct Converter {
    gpu: Gpu,
    allocator: IMFVideoSampleAllocatorEx,
    out_w: u32,
    out_h: u32,
    fps: u32,
    vp: Option<Vp>,
    in_views: Vec<(usize, ID3D11VideoProcessorInputView)>,
    out_views: Vec<((usize, u32), ID3D11VideoProcessorOutputView)>,
    /// Fallback when the driver can't take WGC textures directly as VP input.
    copy_mode: bool,
    copy_tex: Option<(ID3D11Texture2D, u32, u32)>,
    frame_no: u32,
}

impl Converter {
    fn new(gpu: &Gpu, out_w: u32, out_h: u32, fps: u32) -> Res<Converter> {
        unsafe {
            let mut raw = std::ptr::null_mut();
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw)
                .ctx("MFCreateVideoSampleAllocatorEx")?;
            let allocator = IMFVideoSampleAllocatorEx::from_raw(raw);
            allocator.SetDirectXManager(&gpu.manager).ctx("sample allocator D3D manager")?;
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 2).ctx("MFCreateAttributes")?;
            let attrs = attrs.ok_or("no attributes")?;
            attrs
                .SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32)
                .ctx("allocator bind flags")?;
            let mt = video_media_type(&MFVideoFormat_NV12, out_w, out_h, fps)?;
            // Small fixed pool: bounds GPU memory; when empty we drop frames.
            allocator
                .InitializeSampleAllocatorEx(4, 10, &attrs, &mt)
                .ctx("Could not allocate NV12 GPU surfaces")?;
            Ok(Converter {
                gpu: gpu.clone(),
                allocator,
                out_w,
                out_h,
                fps,
                vp: None,
                in_views: Vec::new(),
                out_views: Vec::new(),
                copy_mode: false,
                copy_tex: None,
                frame_no: 0,
            })
        }
    }

    fn ensure_vp(&mut self, in_w: u32, in_h: u32) -> Res<()> {
        if let Some(vp) = &self.vp {
            if vp.in_w == in_w && vp.in_h == in_h {
                return Ok(());
            }
        }
        self.vp = None;
        self.in_views.clear();
        self.out_views.clear();
        unsafe {
            let rate = DXGI_RATIONAL { Numerator: self.fps, Denominator: 1 };
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: in_w,
                InputHeight: in_h,
                OutputFrameRate: rate,
                OutputWidth: self.out_w,
                OutputHeight: self.out_h,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let vd = &self.gpu.video_device;
            let vc = &self.gpu.video_context;
            let enumerator = vd.CreateVideoProcessorEnumerator(&desc).ctx("CreateVideoProcessorEnumerator")?;
            let processor = vd.CreateVideoProcessor(&enumerator, 0).ctx("CreateVideoProcessor")?;

            vc.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vc.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            // Input: full-range RGB. Output: BT.709 limited range (what players expect for H.264).
            let input_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            let output_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) };
            vc.VideoProcessorSetStreamColorSpace(&processor, 0, &input_cs);
            vc.VideoProcessorSetOutputColorSpace(&processor, &output_cs);
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 { RGBA: D3D11_VIDEO_COLOR_RGBA { R: 0.0, G: 0.0, B: 0.0, A: 1.0 } },
            };
            vc.VideoProcessorSetOutputBackgroundColor(&processor, false, &black);
            let full = RECT { left: 0, top: 0, right: self.out_w as i32, bottom: self.out_h as i32 };
            vc.VideoProcessorSetOutputTargetRect(&processor, true, Some(&full));

            crate::info!("video processor: {}x{} -> {}x{} NV12", in_w, in_h, self.out_w, self.out_h);
            self.vp = Some(Vp { enumerator, processor, in_w, in_h });
        }
        Ok(())
    }

    fn input_view(&mut self, tex: &ID3D11Texture2D) -> windows::core::Result<ID3D11VideoProcessorInputView> {
        let key = tex.as_raw() as usize;
        if let Some((_, v)) = self.in_views.iter().find(|(k, _)| *k == key) {
            return Ok(v.clone());
        }
        let vp = self.vp.as_ref().expect("vp");
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut view = None;
        unsafe {
            self.gpu.video_device.CreateVideoProcessorInputView(tex, &vp.enumerator, &desc, Some(&mut view))?;
        }
        let view = view.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        if self.in_views.len() >= 8 {
            self.in_views.clear();
        }
        self.in_views.push((key, view.clone()));
        Ok(view)
    }

    fn output_view(&mut self, tex: &ID3D11Texture2D, sub: u32) -> Res<ID3D11VideoProcessorOutputView> {
        let key = (tex.as_raw() as usize, sub);
        if let Some((_, v)) = self.out_views.iter().find(|(k, _)| *k == key) {
            return Ok(v.clone());
        }
        let vp = self.vp.as_ref().expect("vp");
        let mut td = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut td) };
        let desc = if td.ArraySize > 1 {
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2DArray: D3D11_TEX2D_ARRAY_VPOV { MipSlice: 0, FirstArraySlice: sub, ArraySize: 1 },
                },
            }
        } else {
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            }
        };
        let mut view = None;
        unsafe {
            self.gpu
                .video_device
                .CreateVideoProcessorOutputView(tex, &vp.enumerator, &desc, Some(&mut view))
                .ctx("CreateVideoProcessorOutputView (NV12)")?;
        }
        let view = view.ok_or("no output view")?;
        if self.out_views.len() >= 16 {
            self.out_views.clear();
        }
        self.out_views.push((key, view.clone()));
        Ok(view)
    }

    /// GPU-to-GPU copy of the WGC texture (only used if the driver rejects it as VP input).
    fn copy_input(&mut self, src: &ID3D11Texture2D, w: u32, h: u32) -> Res<ID3D11Texture2D> {
        let reuse = matches!(&self.copy_tex, Some((_, cw, ch)) if *cw == w && *ch == h);
        if !reuse {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut t = None;
            unsafe { self.gpu.device.CreateTexture2D(&desc, None, Some(&mut t)) }.ctx("CreateTexture2D (copy)")?;
            self.copy_tex = Some((t.ok_or("no texture")?, w, h));
            self.in_views.clear();
        }
        let dst = self.copy_tex.as_ref().unwrap().0.clone();
        unsafe { self.gpu.context.CopyResource(&dst, src) };
        Ok(dst)
    }

    fn convert(&mut self, src: &ID3D11Texture2D, content_w: u32, content_h: u32) -> Res<Option<IMFSample>> {
        let mut sd = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut sd) };
        let (tw, th) = (sd.Width, sd.Height);
        self.ensure_vp(tw, th)?;

        let sample = match unsafe { self.allocator.AllocateSample() } {
            Ok(s) => s,
            Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => return Ok(None),
            Err(e) => return Err(crate::util::describe_error("AllocateSample", &e)),
        };
        let (dst, sub) = unsafe {
            let buffer = sample.GetBufferByIndex(0).ctx("sample buffer")?;
            // DXGI buffers start with CurrentLength = 0, which encoders reject.
            if buffer.GetCurrentLength().unwrap_or(0) == 0 {
                if let Ok(len) = buffer.cast::<IMF2DBuffer>().and_then(|b| b.GetContiguousLength()) {
                    let _ = buffer.SetCurrentLength(len);
                }
            }
            let dxgi: IMFDXGIBuffer = buffer.cast().ctx("IMFDXGIBuffer")?;
            let mut raw = std::ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw).ctx("NV12 texture")?;
            (ID3D11Texture2D::from_raw(raw), dxgi.GetSubresourceIndex().unwrap_or(0))
        };

        let input = if self.copy_mode { self.copy_input(src, tw, th)? } else { src.clone() };
        let in_view = match self.input_view(&input) {
            Ok(v) => v,
            Err(e) if !self.copy_mode => {
                crate::warn!("driver rejected capture texture as VP input ({}); using GPU copy", e.message());
                self.copy_mode = true;
                let input = self.copy_input(src, tw, th)?;
                self.input_view(&input).map_err(|e| crate::util::describe_error("CreateVideoProcessorInputView", &e))?
            }
            Err(e) => return Err(crate::util::describe_error("CreateVideoProcessorInputView", &e)),
        };
        let out_view = self.output_view(&dst, sub)?;

        // Source rect = valid content; destination = aspect-correct, centered.
        let cw = content_w.min(tw);
        let ch = content_h.min(th);
        let scale = (self.out_w as f64 / cw as f64).min(self.out_h as f64 / ch as f64);
        let dw = (((cw as f64 * scale) / 2.0).round() as i32 * 2).min(self.out_w as i32);
        let dh = (((ch as f64 * scale) / 2.0).round() as i32 * 2).min(self.out_h as i32);
        let dx = ((self.out_w as i32 - dw) / 4) * 2;
        let dy = ((self.out_h as i32 - dh) / 4) * 2;
        let src_rect = RECT { left: 0, top: 0, right: cw as i32, bottom: ch as i32 };
        let dst_rect = RECT { left: dx, top: dy, right: dx + dw, bottom: dy + dh };

        let vp = self.vp.as_ref().unwrap();
        let vc = &self.gpu.video_context;
        let result = unsafe {
            vc.VideoProcessorSetStreamSourceRect(&vp.processor, 0, true, Some(&src_rect));
            vc.VideoProcessorSetStreamDestRect(&vp.processor, 0, true, Some(&dst_rect));
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(in_view)),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };
            let start = if self.frame_no == 0 { qpc_100ns() } else { 0 };
            let r = vc.VideoProcessorBlt(&vp.processor, &out_view, self.frame_no, std::slice::from_ref(&stream));
            if self.frame_no == 0 {
                crate::info!("startup first VideoProcessorBlt: {:.2} ms", (qpc_100ns() - start) as f64 / 10_000.);
            }
            ManuallyDrop::drop(&mut stream.pInputSurface);
            ManuallyDrop::drop(&mut stream.pInputSurfaceRight);
            r
        };
        self.frame_no = self.frame_no.wrapping_add(1);
        result.ctx("GPU color conversion (VideoProcessorBlt) failed")?;
        Ok(Some(sample))
    }
}

#[cfg(test)]
mod tests {
    use super::output_size;

    #[test]
    fn output_keeps_the_shape_of_the_source() {
        assert_eq!(output_size(1920, 1080, 1080), (1920, 1080));
        assert_eq!(output_size(3840, 2160, 720), (1280, 720));
        assert_eq!(output_size(1920, 1200, 1080), (1728, 1080));
    }

    #[test]
    fn output_width_is_always_something_an_encoder_accepts() {
        for (w, h) in [(0, 0), (1, 5000), (9999, 1), (5120, 1440), (333, 777)] {
            let (ow, _) = output_size(w, h, 1080);
            assert!((320..=2560).contains(&ow) && ow % 16 == 0, "{w}x{h} -> {ow}");
        }
    }
}
