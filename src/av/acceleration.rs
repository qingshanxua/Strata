//! Optional Media Foundation D3D11 path. Load these APIs only on demand,
//! so that storage operations still start in a small WinPE environment.
use super::*;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    ID3D11Device, ID3D11Multithread,
};

type MakeD3D = unsafe extern "system" fn(
    Raw,
    i32,
    Raw,
    u32,
    *const i32,
    u32,
    u32,
    *mut Raw,
    *mut i32,
    *mut Raw,
) -> HRESULT;
type MakeDxgi = unsafe extern "system" fn(*mut u32, *mut Raw) -> HRESULT;
struct D3dApi {
    create: MakeD3D,
    manager: MakeDxgi,
}
impl D3dApi {
    fn load() -> Option<Self> {
        // Signature and flags correspond to d3d11.h and mfapi.h.
        unsafe {
            let d = LoadLibraryExW(w!("d3d11.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let m = LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            Some(Self {
                create: std::mem::transmute::<unsafe extern "system" fn() -> isize, MakeD3D>(
                    GetProcAddress(d, PCSTR(c"D3D11CreateDevice".as_ptr().cast()))?,
                ),
                manager: std::mem::transmute::<unsafe extern "system" fn() -> isize, MakeDxgi>(
                    GetProcAddress(m, PCSTR(c"MFCreateDXGIDeviceManager".as_ptr().cast()))?,
                ),
            })
        }
    }
}
pub(super) struct VideoDevice {
    _manager: IMFDXGIDeviceManager,
    _device: ID3D11Device,
}
impl VideoDevice {
    pub(super) fn configure(opts: &IMFAttributes) -> Result<Self> {
        use std::ptr::{null, null_mut};
        static ENTRY: OnceLock<Option<D3dApi>> = OnceLock::new();
        let api = ENTRY
            .get_or_init(D3dApi::load)
            .as_ref()
            .context("系统缺少 D3D11 或 DXGI 媒体接口")?;
        let mut token = 0;
        unsafe {
            let flags = (D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT).0;
            // Default adapter, D3D_DRIVER_TYPE_HARDWARE, default feature levels.
            let device: ID3D11Device = create(|out| {
                (api.create)(
                    null_mut(),
                    1,
                    null_mut(),
                    flags,
                    null(),
                    0,
                    D3D11_SDK_VERSION,
                    out,
                    null_mut(),
                    null_mut(),
                )
            })?;
            let threading = device.cast::<ID3D11Multithread>()?;
            let _ = threading.SetMultithreadProtected(true);
            ensure!(
                threading.GetMultithreadProtected().as_bool(),
                "D3D11 跨线程保护未启用"
            );
            let manager: IMFDXGIDeviceManager = create(|out| (api.manager)(&mut token, out))?;
            manager.ResetDevice(&device, token)?;
            opts.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &manager)?;
            opts.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            opts.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            opts.SetUINT32(&MF_SOURCE_READER_DISABLE_DXVA, 0)?;
            Ok(Self {
                _manager: manager,
                _device: device,
            })
        }
    }
}

pub(super) fn surface(sample: &IMFSample) -> bool {
    unsafe { sample.GetBufferByIndex(0) }
        .and_then(|x| x.cast::<IMFDXGIBuffer>())
        .is_ok()
}
