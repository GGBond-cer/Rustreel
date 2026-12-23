//! 最小 PNG 写出器（走 WIC 编码器），供解码器探针/验收工具导出截图。
//! 只做一件事：8-bit RGB（行优先，每像素 3 字节）→ PNG 文件。
use windows::core::PCWSTR;
use windows::Win32::Foundation::GENERIC_WRITE;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::IPropertyBag2;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

pub unsafe fn write_rgb_png(path: &str, w: u32, h: u32, rgb: &[u8]) -> Result<(), String> {
    if w == 0 || h == 0 || rgb.len() != (w as usize) * (h as usize) * 3 {
        return Err(format!("bad rgb buffer {}x{} len={}", w, h, rgb.len()));
    }
    // WIC 需要 COM；对已初始化过的线程重复调用是安全的（RPC_E_CHANGED_MODE 忽略）。
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
        .map_err(|e| format!("WIC factory: {}", e))?;
    let stream = factory.CreateStream().map_err(|e| format!("WIC stream: {}", e))?;
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    stream
        .InitializeFromFilename(PCWSTR(wide.as_ptr()), GENERIC_WRITE.0)
        .map_err(|e| format!("WIC stream init {}: {}", path, e))?;
    let enc = factory
        .CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())
        .map_err(|e| format!("WIC encoder: {}", e))?;
    enc.Initialize(&stream, WICBitmapEncoderNoCache)
        .map_err(|e| format!("WIC encoder init: {}", e))?;
    let mut frame_opt: Option<IWICBitmapFrameEncode> = None;
    enc.CreateNewFrame(&mut frame_opt, std::ptr::null_mut())
        .map_err(|e| format!("WIC new frame: {}", e))?;
    let frame = frame_opt.ok_or("WIC new frame returned null")?;
    frame
        .Initialize(None::<&IPropertyBag2>)
        .map_err(|e| format!("WIC frame init: {}", e))?;
    frame.SetSize(w, h).map_err(|e| format!("WIC frame size: {}", e))?;
    let mut pixfmt = GUID_WICPixelFormat24bppRGB;
    frame.SetPixelFormat(&mut pixfmt).map_err(|e| format!("WIC pixel format: {}", e))?;
    frame.WritePixels(h, w * 3, rgb).map_err(|e| format!("WIC write pixels: {}", e))?;
    frame.Commit().map_err(|e| format!("WIC frame commit: {}", e))?;
    enc.Commit().map_err(|e| format!("WIC encoder commit: {}", e))?;
    Ok(())
}
