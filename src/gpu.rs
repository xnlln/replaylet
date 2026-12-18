//! One D3D11 device shared by capture (WGC), the video processor (scale +
//! BGRA->NV12) and the Media Foundation encoder, so frames never leave the GPU.

use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11VideoContext,
    ID3D11VideoDevice,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager};
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows::core::Interface;

use crate::util::{Ctx, Res};

#[derive(Clone)]
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub video_device: ID3D11VideoDevice,
    pub video_context: ID3D11VideoContext,
    pub winrt_device: IDirect3DDevice,
    pub manager: IMFDXGIDeviceManager,
    pub adapter: String,
}

impl Gpu {
    pub fn new() -> Res<Gpu> {
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .ctx("Could not create a Direct3D 11 video device")?;
            let device = device.ok_or("D3D11CreateDevice returned no device")?;
            let context = context.ok_or("D3D11CreateDevice returned no context")?;

            // The encoder MFT and our capture thread use the same immediate context.
            if let Ok(mt) = context.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let video_device: ID3D11VideoDevice = device.cast().ctx("GPU has no D3D11 video device")?;
            let video_context: ID3D11VideoContext = context.cast().ctx("GPU has no D3D11 video context")?;

            let dxgi: IDXGIDevice = device.cast().ctx("IDXGIDevice")?;
            // Higher GPU scheduling priority so a GPU-bound game doesn't starve capture.
            match dxgi.SetGPUThreadPriority(7) {
                Ok(()) => crate::info!("GPU thread priority raised"),
                Err(_) => crate::info!("GPU thread priority unchanged (needs admin rights)"),
            }
            let adapter = dxgi
                .GetAdapter()
                .and_then(|a| a.GetDesc())
                .map(|d| {
                    let n = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
                    String::from_utf16_lossy(&d.Description[..n])
                })
                .unwrap_or_else(|_| "unknown GPU".into());

            let winrt_device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)
                .ctx("CreateDirect3D11DeviceFromDXGIDevice")?
                .cast()
                .ctx("IDirect3DDevice")?;

            let mut token = 0u32;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager).ctx("MFCreateDXGIDeviceManager")?;
            let manager = manager.ok_or("no DXGI device manager")?;
            manager.ResetDevice(&device, token).ctx("IMFDXGIDeviceManager::ResetDevice")?;

            Ok(Gpu { device, context, video_device, video_context, winrt_device, manager, adapter })
        }
    }
}
