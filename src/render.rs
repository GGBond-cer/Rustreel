//! D3D11 renderer sharing the decoder's ID3D11Device + Win32 window plumbing.
use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use windows::core::{w, Interface, PCSTR, PCWSTR};
use windows::Win32::Foundation::{BOOL, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_UNSPECIFIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_P010,
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R16G16_UNORM,
    DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIDevice3, IDXGIFactory2, IDXGISwapChain1, IDXGISwapChain2,
    DXGI_ERROR_FRAME_STATISTICS_DISJOINT, DXGI_FRAME_STATISTICS, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryA};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWM_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, ScreenToClient, MONITORINFO, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::Ime::{
    ImmAssociateContext, ImmGetCompositionStringW, ImmGetContext, ImmNotifyIME, ImmReleaseContext,
    ImmSetCandidateWindow, ImmSetCompositionWindow, CANDIDATEFORM, COMPOSITIONFORM, CFS_CANDIDATEPOS,
    CFS_POINT, CPS_CANCEL, GCS_COMPSTR, GCS_CURSORPOS, GCS_RESULTSTR, HIMC, NI_COMPOSITIONSTR,
};
use windows::Win32::UI::WindowsAndMessaging::*;

pub static REQ_W: AtomicU32 = AtomicU32::new(0);
const BLUR_PS_CSO: &[u8] = include_bytes!("../shaders/blur_ps.cso");
// 抖音 PC 竖屏播放背景：模糊拉伸底图 + 压暗 0.77 + 四边暗角渐变（见 post.hlsl bg_ps）。
const BG_PS_CSO: &[u8] = include_bytes!("../shaders/bg_ps.cso");
const BLIT_PS_CSO: &[u8] = include_bytes!("../shaders/blit_ps.cso");
// v1.0.87 缩放清晰度：合成插帧前景 RGBA bicubic 16-tap（与真实帧统一，消除静态呼吸）。
const BLIT_BICUBIC_PS_CSO: &[u8] = include_bytes!("../shaders/blit_bicubic_ps.cso");
const OVERLAY_PS_CSO: &[u8] = include_bytes!("../shaders/overlay_ps.cso");

// ---- Single-pass two-texture premultiplied UI overlay shader (runtime compiled once) ----
type D3dCompileFn = unsafe extern "system" fn(
    *const c_void,
    usize,
    *const std::ffi::c_char,
    *const c_void,
    *mut c_void,
    *const std::ffi::c_char,
    *const std::ffi::c_char,
    u32,
    u32,
    *mut *mut D3dBlob,
    *mut *mut D3dBlob,
) -> windows::core::HRESULT;

#[repr(C)]
struct D3dBlob {
    vtbl: *const D3dBlobVtbl,
}

#[repr(C)]
struct D3dBlobVtbl {
    qi: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(*mut D3dBlob) -> u32,
    get_buffer_pointer: unsafe extern "system" fn(*mut D3dBlob) -> *mut c_void,
    get_buffer_size: unsafe extern "system" fn(*mut D3dBlob) -> usize,
}

unsafe fn release_blob(b: *mut D3dBlob) {
    if !b.is_null() {
        let vt = (*b).vtbl;
        if !vt.is_null() {
            ((*vt).release)(b);
        }
    }
}

/// Compile `overlay2_ps` from shaders/post.hlsl once at Renderer creation via system D3DCompiler_47.dll.
/// Returns None on any failure so callers fall back to the original two-pass `ps_overlay` path.
unsafe fn compile_overlay2_ps(device: &ID3D11Device) -> Option<ID3D11PixelShader> {
    let hmod = LoadLibraryA(PCSTR(b"d3dcompiler_47.dll\0".as_ptr())).ok()?;
    let far = GetProcAddress(hmod, PCSTR(b"D3DCompile\0".as_ptr()))?;
    let compile: D3dCompileFn = std::mem::transmute(far);
    let src = include_bytes!("../shaders/post.hlsl");
    let mut code: *mut D3dBlob = std::ptr::null_mut();
    let mut errs: *mut D3dBlob = std::ptr::null_mut();
    let hr = compile(
        src.as_ptr() as *const c_void,
        src.len(),
        std::ptr::null(),
        std::ptr::null(),
        std::ptr::null_mut(),
        b"overlay2_ps\0".as_ptr() as *const std::ffi::c_char,
        b"ps_5_0\0".as_ptr() as *const std::ffi::c_char,
        0,
        0,
        &mut code,
        &mut errs,
    );
    if !hr.is_ok() || code.is_null() {
        release_blob(code);
        release_blob(errs);
        crate::logln!("[render] overlay2_ps compile skipped (hr=0x{:08x}), fallback to 2-pass", hr.0 as u32);
        return None;
    }
    release_blob(errs);
    let vt = (*code).vtbl;
    let ptr = ((*vt).get_buffer_pointer)(code) as *const u8;
    let size = ((*vt).get_buffer_size)(code);
    let mut pso_opt: Option<ID3D11PixelShader> = None;
    let res = if ptr.is_null() || size == 0 {
        Err(windows::core::Error::from(windows::core::HRESULT(-1)))
    } else {
        let bytes = std::slice::from_raw_parts(ptr, size);
        device.CreatePixelShader(bytes, None, Some(&mut pso_opt))
    };
    release_blob(code);
    match res {
        Ok(()) => pso_opt,
        Err(e) => {
            crate::logln!("[render] CreatePixelShader(overlay2) failed: {}, fallback to 2-pass", e);
            None
        }
    }
}

/// Premultiplied two-layer formula equivalence check used by unit tests to guard shader math.
#[cfg(test)]
fn overlay_two_layers_premul(s: [f32; 4], d: [f32; 4], dst: [f32; 4]) -> [f32; 4] {
    let inv_da = 1.0 - d[3];
    let cs = [
        d[0] + s[0] * inv_da,
        d[1] + s[1] * inv_da,
        d[2] + s[2] * inv_da,
        d[3] + s[3] * inv_da,
    ];
    let inv_a = 1.0 - cs[3];
    [
        cs[0] + dst[0] * inv_a,
        cs[1] + dst[1] * inv_a,
        cs[2] + dst[2] * inv_a,
        cs[3] + dst[3] * inv_a,
    ]
}

#[cfg(test)]
fn overlay_two_draws_premul(s: [f32; 4], d: [f32; 4], mut dst: [f32; 4]) -> [f32; 4] {
    for (ch, sc) in dst.iter_mut().zip(s.iter()) {
        *ch = *sc + *ch * (1.0 - s[3]);
    }
    for (ch, dc) in dst.iter_mut().zip(d.iter()) {
        *ch = *dc + *ch * (1.0 - d[3]);
    }
    dst
}

#[test]
fn overlay_single_pass_matches_two_pass_math() {
    for &(sa, da) in &[(0.0f32, 0.0f32), (0.25, 0.75), (0.9, 0.1), (1.0, 1.0), (0.5, 0.5)] {
        let s = [0.6 * sa, 0.3 * sa, 0.1 * sa, sa];
        let d = [0.2 * da, 0.8 * da, 0.4 * da, da];
        let dst = [0.15f32, 0.25, 0.35, 1.0];
        let a = overlay_two_layers_premul(s, d, dst);
        let b = overlay_two_draws_premul(s, d, dst);
        for (x, y) in a.iter().zip(b.iter()) {
            assert!((x - y).abs() < 1e-6, "single-pass mismatch: {:?} vs {:?}", a, b);
        }
    }
}

struct Nv12Views {
    srv_y: ID3D11ShaderResourceView,
    srv_uv: ID3D11ShaderResourceView,
    is_p010: bool,
    tw: i32,
    th: i32,
}
// AMD FidelityFX CAS (standalone MIT header) final output pass.
const CAS_AMD_PS_CSO: &[u8] = include_bytes!("../shaders/cas_amd_ps.cso");
// v1.0.79 deband（f3kdb 系）去色带 pass，置于 CAS 之前。
const DEBAND_PS_CSO: &[u8] = include_bytes!("../shaders/deband_ps.cso");
// Stage 1: P010 (10-bit) + HDR metadata -> BT.709 SDR.
const P010_PS_CSO: &[u8] = include_bytes!("../shaders/p010_ps.cso");
// v1.0.87 缩放清晰度：NV12 luma Catmull-Rom bicubic（16-tap）放大/缩小，门控切换。
const NV12_BICUBIC_PS_CSO: &[u8] = include_bytes!("../shaders/nv12_bicubic_ps.cso");
// FSR1 EASU 超分：放大场景替代 bicubic luma 缩放（AMD FidelityFX-FSR v1.20210629，MIT；
// 头文件与许可说明见 shaders/third_party/）。下采样仍走上面的 bicubic 路径。
const FSR_EASU_NV12_PS_CSO: &[u8] = include_bytes!("../shaders/fsr_easu_nv12_ps.cso");
const FSR_EASU_RGBA_PS_CSO: &[u8] = include_bytes!("../shaders/fsr_easu_rgba_ps.cso");
pub static REQ_H: AtomicU32 = AtomicU32::new(0);
pub static RESIZED: AtomicBool = AtomicBool::new(false);
static MINIMIZED: AtomicBool = AtomicBool::new(false);
static FULLSCREEN: AtomicBool = AtomicBool::new(false);
/// 搜索联想 / 发现面板是否处于打开状态（由主循环按当前焦点同步，WM_NCHITTEST 读取）。
static SEARCH_DROPDOWN_OPEN: AtomicBool = AtomicBool::new(false);

pub fn set_search_dropdown_open(open: bool) {
    SEARCH_DROPDOWN_OPEN.store(open, Ordering::Release);
}

static MINI_MODE: AtomicBool = AtomicBool::new(false);
// 1.0.9: hover cursor kind. true = hand (clickable control / progress bar), false = arrow.
static CURSOR_HAND: AtomicBool = AtomicBool::new(false);
// 1.0.70: 评论区左缘可左右拉伸时的水平调整光标（优先级高于 hand）。
static CURSOR_RESIZE_WE: AtomicBool = AtomicBool::new(false);
// 评论区图片评论缩略图悬停：放大镜光标（系统无标准放大镜光标，运行时位图合成）。
static CURSOR_ZOOM: AtomicBool = AtomicBool::new(false);
static ZOOM_CURSOR: std::sync::OnceLock<isize> = std::sync::OnceLock::new();

fn apply_cursor() {
    unsafe {
        let id = if CURSOR_RESIZE_WE.load(Ordering::Acquire) {
            IDC_SIZEWE
        } else if CURSOR_ZOOM.load(Ordering::Acquire) {
            if let Some(hc) = zoom_cursor_handle() {
                let _ = SetCursor(hc);
                return;
            }
            IDC_ARROW
        } else if CURSOR_HAND.load(Ordering::Acquire) {
            IDC_HAND
        } else {
            IDC_ARROW
        };
        if let Ok(hc) = LoadCursorW(None, id) {
            let _ = SetCursor(hc);
        }
    }
}

fn zoom_cursor_handle() -> Option<HCURSOR> {
    let raw = *ZOOM_CURSOR.get_or_init(|| unsafe { build_zoom_cursor().unwrap_or(0) });
    if raw == 0 {
        None
    } else {
        Some(HCURSOR(raw as *mut c_void))
    }
}

/// 运行时合成 32x32 放大镜光标（白色镜片圆环 + 加号 + 斜柄，深色外轮廓保证深浅背景都可辨认）。
unsafe fn build_zoom_cursor() -> Option<isize> {
    use windows::Win32::Graphics::Gdi::{
        CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, ICONINFO};
    const N: usize = 32;
    const SS: usize = 4;

    // 单个采样点：返回在该坐标处最上层可见颜色的 (r, g, b, a)。
    fn sample(x: f32, y: f32) -> (f32, f32, f32, f32) {
        let r = ((x - 13.0) * (x - 13.0) + (y - 13.0) * (y - 13.0)).sqrt();
        // 斜柄：P1->P2 线段距离
        let (p1x, p1y, p2x, p2y) = (19.8f32, 19.8f32, 28.2f32, 28.2f32);
        let (vx, vy) = (p2x - p1x, p2y - p1y);
        let t = (((x - p1x) * vx + (y - p1y) * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
        let hd = ((x - (p1x + t * vx)).powi(2) + (y - (p1y + t * vy)).powi(2)).sqrt();
        let plus = (x >= 9.2 && x <= 16.8 && y >= 12.05 && y <= 13.95)
            || (y >= 9.2 && y <= 16.8 && x >= 12.05 && x <= 13.95);
        let plus_outer = (x >= 8.3 && x <= 17.7 && y >= 11.15 && y <= 14.85)
            || (y >= 8.3 && y <= 17.7 && x >= 11.15 && x <= 14.85);
        const EDGE: (f32, f32, f32, f32) = (0.10, 0.10, 0.12, 0.96);
        const WHITE: (f32, f32, f32, f32) = (1.0, 1.0, 1.0, 1.0);
        if hd <= 3.3 {
            return if hd <= 2.15 { WHITE } else { EDGE };
        }
        if (5.9..=9.9).contains(&r) {
            return if (7.0..=9.05).contains(&r) { WHITE } else { EDGE };
        }
        if plus_outer {
            return if plus { WHITE } else { EDGE };
        }
        if r < 5.9 {
            // 镜片内部：极淡的白，透出下方内容
            return (1.0, 1.0, 1.0, 0.18);
        }
        (0.0, 0.0, 0.0, 0.0)
    }

    let mut bgra = vec![0u8; N * N * 4];
    for py in 0..N {
        for px in 0..N {
            let (mut ar, mut ag, mut ab, mut aa) = (0f32, 0f32, 0f32, 0f32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let fx = px as f32 + (sx as f32 + 0.5) / SS as f32;
                    let fy = py as f32 + (sy as f32 + 0.5) / SS as f32;
                    let (r, g, b, a) = sample(fx, fy);
                    // 预乘后累加
                    ar += r * a;
                    ag += g * a;
                    ab += b * a;
                    aa += a;
                }
            }
            let n = (SS * SS) as f32;
            let a = (aa / n).clamp(0.0, 1.0);
            let (r, g, b) = if a > 0.0001 {
                ((ar / n / a).clamp(0.0, 1.0), (ag / n / a).clamp(0.0, 1.0), (ab / n / a).clamp(0.0, 1.0))
            } else {
                (0.0, 0.0, 0.0)
            };
            let o = (py * N + px) * 4;
            bgra[o] = (b * 255.0).round() as u8;
            bgra[o + 1] = (g * 255.0).round() as u8;
            bgra[o + 2] = (r * 255.0).round() as u8;
            bgra[o + 3] = (a * 255.0).round() as u8;
        }
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: N as i32,
            biHeight: -(N as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let color = match CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
        Ok(c) => c,
        Err(e) => {
            crate::logln!("[ui] zoom cursor dib err={:?}", e.code());
            return None;
        }
    };
    if bits.is_null() {
        crate::logln!("[ui] zoom cursor dib bits=null");
        let _ = DeleteObject(color);
        return None;
    }
    std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits as *mut u8, bgra.len());
    // WORD 对齐的 32x32 1bpp 掩码位图（每行 4 字节，共 128 字节）。
    let mask_buf = [0u16; 64];
    let mask = CreateBitmap(N as i32, N as i32, 1, 1, Some(mask_buf.as_ptr() as *const c_void));
    if mask.0.is_null() {
        crate::logln!("[ui] zoom cursor mask=null");
        let _ = DeleteObject(color);
        return None;
    }
    let ii = ICONINFO {
        fIcon: false.into(),
        xHotspot: 13,
        yHotspot: 13,
        hbmMask: mask,
        hbmColor: color,
    };
    let hc = match CreateIconIndirect(&ii) {
        Ok(h) => Some(h),
        Err(e) => {
            crate::logln!("[ui] zoom cursor icon err={:?}", e.code());
            None
        }
    };
    let _ = DeleteObject(mask);
    let _ = DeleteObject(color);
    hc.map(|h| h.0 as isize)
}

/// Switch the window cursor to the magnifier (comment image thumbnails).
pub fn set_zoom_cursor(on: bool) {
    if CURSOR_ZOOM.swap(on, Ordering::AcqRel) != on {
        crate::logln!("[ui] cursor zoom={}", on);
        apply_cursor();
    }
}

/// Switch the window cursor between the hand (clickable) and the default arrow.
/// Called by the UI layer whenever the hovered hit region changes; applies immediately.
pub fn set_hand_cursor(hand: bool) {
    if CURSOR_HAND.swap(hand, Ordering::AcqRel) != hand {
        crate::logln!("[ui] cursor hand={}", hand);
        apply_cursor();
    }
}

/// Switch to the horizontal resize cursor (comment panel left edge).
pub fn set_resize_cursor(on: bool) {
    if CURSOR_RESIZE_WE.swap(on, Ordering::AcqRel) != on {
        crate::logln!("[ui] cursor resize_we={}", on);
        apply_cursor();
    }
}

pub fn is_minimized() -> bool {
    MINIMIZED.load(Ordering::Acquire)
}

/// Frameless but still resizable / snap-capable: WS_THICKFRAME keeps Aero Snap and DWM shadow,
/// WS_CAPTION is removed and WM_NCCALCSIZE drops the non-client frame so the client fills the window.
fn frameless_style(visible: bool) -> WINDOW_STYLE {
    WINDOW_STYLE(
        WS_POPUP.0
            | WS_THICKFRAME.0
            | WS_MINIMIZEBOX.0
            | WS_MAXIMIZEBOX.0
            | WS_SYSMENU.0
            | if visible { WS_VISIBLE.0 } else { 0 },
    )
}

unsafe fn set_window_rounding(hwnd: HWND, round: bool) {
    let pref: DWM_WINDOW_CORNER_PREFERENCE = if round { DWMWCP_ROUND } else { DWMWCP_DONOTROUND };
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        &pref as *const DWM_WINDOW_CORNER_PREFERENCE as *const c_void,
        4,
    );
}

pub fn is_maximized(hwnd: HWND) -> bool {
    unsafe { IsZoomed(hwnd).as_bool() }
}

pub unsafe fn window_minimize(hwnd: HWND) {
    let _ = ShowWindow(hwnd, SW_MINIMIZE);
}

pub unsafe fn window_toggle_maximize(hwnd: HWND) {
    if IsZoomed(hwnd).as_bool() {
        let _ = ShowWindow(hwnd, SW_RESTORE);
    } else {
        let _ = ShowWindow(hwnd, SW_MAXIMIZE);
    }
}

pub unsafe fn window_close(hwnd: HWND) {
    let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
}

/// 1.0.13: Shift+Q 直接退出（跳过托盘最小化开关）。
pub unsafe fn quit_window(hwnd: HWND) {
    tray_remove(hwnd);
    let _ = DestroyWindow(hwnd);
}

/// 安装器请求退出以覆盖更新时使用的注册窗口消息名（与 packaging/Rustreel.iss 保持一致）。
pub const INSTALLER_QUIT_MESSAGE_NAME: &str = "Rustreel.InstallerQuitForUpdate";

/// 注册窗口消息号：由系统按字符串分配，进程内缓存一次；返回 0 表示注册失败。
pub fn installer_quit_message() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| {
        let wide: Vec<u16> = INSTALLER_QUIT_MESSAGE_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe { RegisterWindowMessageW(PCWSTR(wide.as_ptr())) }
    })
}

/// 判断是否安装器专用退出消息（排除 0 与普通 WM_CLOSE/WM_APP）。
pub fn is_installer_quit_message(msg: u32) -> bool {
    msg != 0 && msg == installer_quit_message()
}

/// 从托盘恢复并置前主窗口（托盘左键 / 单击更新通知共用）。
pub unsafe fn window_show_foreground(hwnd: HWND) {
    if IsIconic(hwnd).as_bool() {
        let _ = ShowWindow(hwnd, SW_RESTORE);
    } else {
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    let _ = BringWindowToTop(hwnd);
    let _ = SetForegroundWindow(hwnd);
}

pub unsafe fn is_window_visible(hwnd: HWND) -> bool {
    windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd).as_bool()
}

pub const SINGLE_INSTANCE_ACTIVATE_MESSAGE_NAME: &str = "Rustreel.SingleInstanceActivate";

pub static SINGLE_INSTANCE_ACTIVATE: AtomicBool = AtomicBool::new(false);

pub fn single_instance_activate_message() -> u32 {
    static MSG: OnceLock<u32> = OnceLock::new();
    *MSG.get_or_init(|| {
        let wide: Vec<u16> = SINGLE_INSTANCE_ACTIVATE_MESSAGE_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe { RegisterWindowMessageW(PCWSTR(wide.as_ptr())) }
    })
}

pub fn is_single_instance_activate_message(msg: u32) -> bool {
    msg != 0 && msg == single_instance_activate_message()
}

unsafe fn window_exe_matches_current(hwnd: HWND) -> bool {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 {
        return false;
    }
    let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
        return false;
    };
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
    let _ = CloseHandle(h);
    if !ok {
        return false;
    }
    let exe = String::from_utf16_lossy(&buf[..len as usize]);
    std::env::current_exe()
        .map(|p| p.to_string_lossy().eq_ignore_ascii_case(&exe))
        .unwrap_or(false)
}

unsafe fn find_running_instance_window() -> Option<HWND> {
    let mut after = HWND(std::ptr::null_mut());
    let mut fallback: Option<HWND> = None;
    loop {
        let Ok(h) = FindWindowExW(HWND(std::ptr::null_mut()), after, w!("TTSpikeWnd"), w!("Rustreel")) else {
            break;
        };
        if h.0.is_null() {
            break;
        }
        if window_exe_matches_current(h) {
            return Some(h);
        }
        if fallback.is_none() {
            fallback = Some(h);
        }
        after = h;
    }
    fallback
}

pub fn activate_running_instance() -> bool {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let msg = single_instance_activate_message();
        if msg == 0 {
            return false;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(3000);
        loop {
            if let Some(hwnd) = find_running_instance_window() {
                let _ = PostMessageW(hwnd, msg, WPARAM(0), LPARAM(0));
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

/// 更新通知被单击（托盘气泡 NIN_BALLOONUSERCLICK）：由主循环轮询后打开设置 → 更新页。
pub static UPDATE_NOTIFY_CLICKED: AtomicBool = AtomicBool::new(false);

/// 窗口是否处于后台（隐藏到托盘 / 最小化 / 非前台）：用于决定要不要发系统通知。
pub fn window_in_background(hwnd: HWND) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return true;
        }
        GetForegroundWindow() != hwnd
    }
}

/// 通过系统托盘气泡发送 Windows 通知（标题 + 正文，单击后会收到 NIN_BALLOONUSERCLICK）。
pub unsafe fn tray_notify(hwnd: HWND, title: &str, body: &str) {
    let mut nid = tray_nid(hwnd);
    nid.uFlags = 0x10; // NIF_INFO
    nid.uCallbackMessage = WM_TRAY;
    nid.dwInfoFlags = 0x1; // NIIF_INFO
    nid.uTimeoutOrVersion = 10_000;
    let tt: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    for (i, c) in tt.iter().take(63).enumerate() {
        nid.szInfoTitle[i] = *c;
    }
    let bb: Vec<u16> = body.encode_utf16().chain(std::iter::once(0)).collect();
    for (i, c) in bb.iter().take(255).enumerate() {
        nid.szInfo[i] = *c;
    }
    let _ = Shell_NotifyIconW(1, &nid); // NIM_MODIFY
}

// ---------------------------------------------------------------- 1.0.13 tray + window geometry
const WM_TRAY: u32 = 0x8001;
#[repr(C)]
#[allow(non_snake_case)] // FFI：字段名与 Win32 NOTIFYICONDATAW 布局一一对应，保留原名便于对照文档
struct TrayNid {
    cbSize: u32,
    hWnd: *mut c_void,
    uID: u32,
    uFlags: u32,
    uCallbackMessage: u32,
    hIcon: *mut c_void,
    szTip: [u16; 128],
    dwState: u32,
    dwStateMask: u32,
    szInfo: [u16; 256],
    uTimeoutOrVersion: u32,
    szInfoTitle: [u16; 64],
    dwInfoFlags: u32,
    guidItem: [u8; 16],
    hBalloonIcon: *mut c_void,
}
#[link(name = "user32")]
extern "system" {
    fn Shell_NotifyIconW(dwMessage: u32, lpData: *const TrayNid) -> i32;
    fn CreatePopupMenu() -> *mut c_void;
    fn AppendMenuW(hmenu: *mut c_void, uFlags: u32, uIDNewItem: usize, lpNewItem: *const u16) -> i32;
    fn DestroyMenu(hmenu: *mut c_void) -> i32;
    #[link_name = "TrackPopupMenu"]
    fn track_popup_menu(hmenu: *mut c_void, uFlags: u32, x: i32, y: i32, nReserved: i32, hwnd: *mut c_void, prc: *const c_void) -> i32;
}

fn tray_nid(hwnd: HWND) -> TrayNid {
    let mut tip = [0u16; 128];
    for (i, c) in "Rustreel".encode_utf16().enumerate() {
        if i < 127 {
            tip[i] = c;
        }
    }
    let hicon = unsafe {
        GetModuleHandleW(None)
            .ok()
            .and_then(|hm| LoadIconW(HINSTANCE(hm.0), PCWSTR(1 as *const u16)).ok())
            .map(|h| h.0)
            .unwrap_or(std::ptr::null_mut())
    };
    TrayNid {
        cbSize: std::mem::size_of::<TrayNid>() as u32,
        hWnd: hwnd.0,
        uID: 1,
        uFlags: 0x1 | 0x2 | 0x4, // NIF_MESSAGE | NIF_ICON | NIF_TIP
        uCallbackMessage: WM_TRAY,
        hIcon: hicon,
        szTip: tip,
        dwState: 0,
        dwStateMask: 0,
        szInfo: [0; 256],
        uTimeoutOrVersion: 0,
        szInfoTitle: [0; 64],
        dwInfoFlags: 0,
        guidItem: [0; 16],
        hBalloonIcon: std::ptr::null_mut(),
    }
}

unsafe fn tray_add(hwnd: HWND) {
    let nid = tray_nid(hwnd);
    let _ = Shell_NotifyIconW(0, &nid); // NIM_ADD
}

unsafe fn tray_remove(hwnd: HWND) {
    let nid = tray_nid(hwnd);
    let _ = Shell_NotifyIconW(2, &nid); // NIM_DELETE
}

unsafe fn tray_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let show: Vec<u16> = "显示主窗口".encode_utf16().chain(std::iter::once(0)).collect();
    let quit: Vec<u16> = "退出 Rustreel".encode_utf16().chain(std::iter::once(0)).collect();
    let _ = AppendMenuW(menu, 0, 1, show.as_ptr());
    let _ = AppendMenuW(menu, 0, 2, quit.as_ptr());
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let cmd = track_popup_menu(menu, 0x0100 | 0x0002, pt.x, pt.y, 0, hwnd.0, std::ptr::null()); // TPM_RETURNCMD | TPM_RIGHTBUTTON
    let _ = DestroyMenu(menu);
    if cmd == 1 {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = SetForegroundWindow(hwnd);
    } else if cmd == 2 {
        tray_remove(hwnd);
        let _ = DestroyWindow(hwnd);
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct WinGeom {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

fn geom_path() -> std::path::PathBuf {
    crate::feed::default_state_dir().join("window.json")
}

unsafe fn save_window_geom(hwnd: HWND) {
    if !crate::prefs::load().remember_window {
        return;
    }
    if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
        return;
    }
    let mut rc = RECT::default();
    if GetWindowRect(hwnd, &mut rc).is_ok() {
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;
        if w >= 640 && h >= 400 {
            let g = WinGeom { x: rc.left, y: rc.top, w, h };
            if let Ok(s) = serde_json::to_string(&g) {
                let p = geom_path();
                if let Some(d) = p.parent() { let _ = std::fs::create_dir_all(d); }
                let _ = std::fs::write(p, s);
            }
        }
    }
}

unsafe fn restore_window_geom(hwnd: HWND) {
    if !crate::prefs::load().remember_window {
        return;
    }
    let Ok(s) = std::fs::read_to_string(geom_path()) else { return };
    let Ok(g) = serde_json::from_str::<WinGeom>(&s) else { return };
    if g.w < 640 || g.h < 400 {
        return;
    }
    let probe = POINT { x: g.x + 60, y: g.y + 40 };
    if MonitorFromPoint(probe, MONITOR_DEFAULTTONULL).0.is_null() {
        return;
    }
    let _ = SetWindowPos(
        hwnd,
        HWND(std::ptr::null_mut()),
        g.x,
        g.y,
        g.w,
        g.h,
        SWP_NOZORDER | SWP_NOACTIVATE,
    );
}

/// Mouse events pushed by wndproc (client coordinates in physical pixels for button/move).
pub enum MouseEv {
    Wheel(i32),
    LDown(i32, i32),
    RDown(i32, i32),
    Move(i32, i32),
    LUp(i32, i32),
    DblClick(i32, i32),
}
static MOUSEQ: Mutex<Vec<MouseEv>> = Mutex::new(Vec::new());

pub fn drain_mouse() -> Vec<MouseEv> {
    let mut q = MOUSEQ.lock().unwrap();
    std::mem::take(&mut *q)
}

/// v1.0.91：跨屏 / 显示配置变更信号（由 wndproc 置位，主循环消费）。
///
/// 只在「窗口所在 HMONITOR 变化」或「显示配置整体变化」时置位，
/// 同屏内拖动（WM_MOVE 高频）不置位，避免每帧重算插帧档位。
pub static MONITOR_DIRTY: AtomicBool = AtomicBool::new(false);
/// per-monitor DPI 变化信号：由 WM_DPICHANGED 置位，主循环重读窗口 DPI 并重算 UI 缩放。
pub static DPI_DIRTY: AtomicBool = AtomicBool::new(false);
/// 最近一次已知的窗口 HMONITOR 原始值；0 = 尚未初始化。
static LAST_HMON: AtomicIsize = AtomicIsize::new(0);

/// 取窗口当前 HMONITOR 并回写缓存；返回是否发生变化（跨屏）。
unsafe fn note_monitor(hwnd: HWND) -> bool {
    let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let cur = mon.0 as isize;
    if cur == 0 {
        return false;
    }
    let prev = LAST_HMON.swap(cur, Ordering::AcqRel);
    prev != 0 && prev != cur
}

/// 主循环调用：消费一次跨屏标记（读后清零）。
pub fn take_monitor_dirty() -> bool {
    MONITOR_DIRTY.swap(false, Ordering::AcqRel)
}

/// 主循环调用：消费一次 DPI 变化标记（读后清零）。
pub fn take_dpi_dirty() -> bool {
    DPI_DIRTY.swap(false, Ordering::AcqRel)
}

#[derive(Clone, Copy, Debug)]
pub struct KeyEv {
    pub vk: u32,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    /// 是否为按住后的自动重复（WM_KEYDOWN lparam bit 30：前一次按键状态为按下）。
    pub repeat: bool,
    /// WM_KEYDOWN lparam 低 16 位重复计数（首次按下为 1；自动重复时逐次执行的次数）。
    pub repeat_count: u16,
}

/// Key-down events (virtual-key code + modifier state) pushed by wndproc, drained by the playback loop.
/// 非编辑类按键的自动重复（lparam bit 30）仍在此过滤；退格 / Delete / 方向 / Home / End
/// 保留自动重复并带上重复计数，交给输入框编辑状态机连续删除 / 移动。
static KEYQ: Mutex<Vec<KeyEv>> = Mutex::new(Vec::new());

pub fn drain_keys() -> Vec<KeyEv> {
    let mut q = KEYQ.lock().unwrap();
    std::mem::take(&mut *q)
}

/// WM_CHAR 文本输入队列（搜索框 / 评论 / 弹幕输入；IME 组词上屏也走这里）。
/// 保存 UTF-16 码元而不是单个 char：中文 IME / emoji / 生僻字可能把代理对拆成两条 WM_CHAR
/// （高代理 + 低代理），逐条 char::from_u32 会把两条都丢掉；先攒原始 u16 再统一 decode。
static CHARQ: Mutex<Vec<u16>> = Mutex::new(Vec::new());

pub fn drain_chars() -> Vec<char> {
    let mut q = CHARQ.lock().unwrap();
    let units: Vec<u16> = std::mem::take(&mut *q);
    char::decode_utf16(units.into_iter()).filter_map(|r| r.ok()).collect()
}

// ---------------------------------------------------------------- IME（输入法组字）状态

#[derive(Clone, Debug)]
pub struct ImeSnapshot {
    /// 当前未上屏的组字串（UTF-8）；无组字时为空。
    pub comp: String,
    /// 组字串内光标位置（UTF-16 码元下标，来自 GCS_CURSORPOS）。
    pub cursor: u32,
    /// 组字状态每次变化递增，供 UI 检测脏状态。
    pub seq: u64,
}

struct ImeShared {
    comp: String,
    cursor: u32,
    seq: u64,
}

static IME_SHARED: Mutex<ImeShared> = Mutex::new(ImeShared {
    comp: String::new(),
    cursor: 0,
    seq: 0,
});

/// 主窗口 IME 关联状态（仅作用本进程窗口）：无输入焦点时保存原 HIMC 并解除关联，
/// 进入输入框时恢复同一个 HIMC。只改本 HWND 的 IME 上下文，不切换系统输入法/键盘布局，
/// 因此不会影响其他程序的输入法状态。
struct ImeAssocState {
    hwnd: isize,
    associated: bool,
    saved_himc: isize,
}

static IME_ASSOC: Mutex<ImeAssocState> = Mutex::new(ImeAssocState {
    hwnd: 0,
    associated: true,
    saved_himc: 0,
});

/// 统一同步主窗口 IME 关联（幂等）：`false` 走 ImmAssociateContext(hwnd, NULL) 并保存原 HIMC；
/// `true` 把保存的 HIMC 原样恢复，跟随系统当前输入法。只在 UI 线程调用。
pub fn set_ime_associated(hwnd: HWND, want_associated: bool) {
    let Ok(mut st) = IME_ASSOC.lock() else { return; };
    let hwnd_raw = hwnd.0 as isize;
    if st.hwnd != hwnd_raw {
        // 新窗口默认带系统分配的输入上下文；首次接管从“已关联”开始。
        st.hwnd = hwnd_raw;
        st.associated = true;
        st.saved_himc = 0;
    }
    if st.associated == want_associated {
        return;
    }
    // 组字窗/候选窗锚点随关联切换失效，下次进入输入框时由 caret 位置重新下发。
    LAST_IME_POS.with(|c| c.set((i32::MIN, 0, 0, 0)));
    if !want_associated {
        cancel_ime_composition(hwnd);
        let prev = unsafe { ImmAssociateContext(hwnd, HIMC(std::ptr::null_mut())) };
        st.saved_himc = prev.0 as isize;
        st.associated = false;
        crate::logln!(
            "[ime] disassociate hwnd=0x{:x} saved_himc=0x{:x}",
            hwnd.0 as usize, prev.0 as usize
        );
    } else {
        let saved = st.saved_himc;
        let old = unsafe { ImmAssociateContext(hwnd, HIMC(saved as *mut c_void)) };
        st.saved_himc = 0;
        st.associated = true;
        crate::logln!(
            "[ime] associate hwnd=0x{:x} restored_himc=0x{:x} replaced=0x{:x}",
            hwnd.0 as usize, saved, old.0 as usize
        );
    }
}

/// 窗口销毁前把保存的 HIMC 归还给窗口，让系统随窗口一起释放输入上下文。
fn restore_ime_before_destroy(hwnd: HWND) {
    let Ok(mut st) = IME_ASSOC.lock() else { return; };
    if st.hwnd == hwnd.0 as isize && !st.associated {
        if st.saved_himc != 0 {
            unsafe {
                let _ = ImmAssociateContext(hwnd, HIMC(st.saved_himc as *mut c_void));
            }
        }
        st.saved_himc = 0;
        st.associated = true;
    }
}

thread_local! {
    static IME_SYNC_TOUCHED: Cell<bool> = const { Cell::new(false) };
    static KEY_FROM_IME: Cell<bool> = const { Cell::new(false) };
    /// 最近一次锚定到 caret 的 IME 窗口物理客户区坐标 (px, py_bottom, py_top, pw)；i32::MIN 表示未锚定。
    static LAST_IME_POS: Cell<(i32, i32, i32, i32)> = const { Cell::new((i32::MIN, 0, 0, 0)) };
}

fn snap_u16_boundary(units: &[u16], pos: u32) -> u32 {
    let mut p = (pos as usize).min(units.len());
    if p > 0 && p < units.len() {
        if (0xDC00..=0xDFFF).contains(&units[p]) && (0xD800..=0xDBFF).contains(&units[p - 1]) {
            p -= 1;
        }
    }
    p as u32
}

unsafe fn imm_comp_units_read(hwnd: HWND) -> (Vec<u16>, i32) {
    let himc = ImmGetContext(hwnd);
    if himc.0.is_null() {
        return (Vec::new(), 0);
    }
    let cur_raw = ImmGetCompositionStringW(himc, GCS_CURSORPOS, None, 0);
    let bytes = ImmGetCompositionStringW(himc, GCS_COMPSTR, None, 0);
    let mut out: Vec<u16> = Vec::new();
    if bytes > 0 {
        let cap = (bytes as usize / 2) + 4;
        let mut buf = vec![0u16; cap];
        let got = ImmGetCompositionStringW(
            himc,
            GCS_COMPSTR,
            Some(buf.as_mut_ptr() as *mut c_void),
            (cap * 2) as u32,
        );
        if got > 0 {
            let n = (got as usize / 2).min(cap);
            out.extend_from_slice(&buf[..n]);
            while out.last() == Some(&0) {
                out.pop();
            }
        }
    }
    let _ = ImmReleaseContext(hwnd, himc);
    (out, cur_raw)
}

unsafe fn imm_comp_read(hwnd: HWND) -> (String, u32) {
    let (units, cur_raw) = imm_comp_units_read(hwnd);
    let cursor = if cur_raw > 0 { snap_u16_boundary(&units, cur_raw as u32) } else { 0 };
    (String::from_utf16_lossy(&units), cursor)
}

unsafe fn sync_ime_shared_from_imm(hwnd: HWND, force_seq: bool) {
    let (comp, cursor) = imm_comp_read(hwnd);
    if let Ok(mut st) = IME_SHARED.lock() {
        if force_seq || st.comp != comp || st.cursor != cursor {
            st.comp = comp;
            st.cursor = cursor;
            st.seq = st.seq.wrapping_add(1);
        }
    }
}

pub fn ime_snapshot() -> ImeSnapshot {
    match IME_SHARED.lock() {
        Ok(st) => ImeSnapshot { comp: st.comp.clone(), cursor: st.cursor, seq: st.seq },
        Err(_) => ImeSnapshot { comp: String::new(), cursor: 0, seq: 0 },
    }
}

pub fn cancel_ime_composition(hwnd: HWND) {
    unsafe {
        let himc = ImmGetContext(hwnd);
        if !himc.0.is_null() {
            let _ = ImmNotifyIME(himc, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
            let _ = ImmReleaseContext(hwnd, himc);
        }
    }
    if let Ok(mut st) = IME_SHARED.lock() {
        if !st.comp.is_empty() || st.cursor != 0 {
            st.comp.clear();
            st.cursor = 0;
            st.seq = st.seq.wrapping_add(1);
        }
    }
}

/// 将 IME 组字窗/候选窗锚定到当前输入框 caret。逻辑 UI 坐标乘以 ui_scale() 换算为物理客户区像素。
pub fn sync_ime_caret_position(hwnd: HWND, pos_logical: Option<(f32, f32, f32, f32)>) {
    let Some((lx, lbottom, ltop, lw)) = pos_logical else {
        LAST_IME_POS.with(|c| c.set((i32::MIN, 0, 0, 0)));
        return;
    };
    let s = crate::ui::ui_scale();
    let s = if s.is_finite() && s > 0.0 { s } else { 1.0 };
    let px = (lx * s).round() as i32;
    let py_bottom = (lbottom * s).round() as i32;
    let py_top = (ltop * s).round() as i32;
    let pw = (lw * s).round() as i32;
    LAST_IME_POS.with(|c| {
        if c.get() != (px, py_bottom, py_top, pw) {
            c.set((px, py_bottom, py_top, pw));
            unsafe { apply_imm_position(hwnd, px, py_bottom, py_top, pw) };
        }
    });
}

unsafe fn apply_imm_position(hwnd: HWND, px: i32, py_bottom: i32, py_top: i32, pw: i32) {
    let himc = ImmGetContext(hwnd);
    if himc.0.is_null() {
        return;
    }
    let cf = COMPOSITIONFORM {
        dwStyle: CFS_POINT,
        ptCurrentPos: POINT { x: px, y: py_top },
        rcArea: RECT { left: px, top: py_top, right: px + pw.max(1), bottom: py_bottom.max(py_top + 1) },
    };
    let _ = ImmSetCompositionWindow(himc, &cf);
    let cand = CANDIDATEFORM {
        dwIndex: 0,
        dwStyle: CFS_CANDIDATEPOS,
        ptCurrentPos: POINT { x: px, y: py_bottom + 2 },
        rcArea: RECT::default(),
    };
    let _ = ImmSetCandidateWindow(himc, &cand);
    let _ = ImmReleaseContext(hwnd, himc);
}

fn reapply_cached_imm_position(hwnd: HWND) {
    let (px, py_bottom, py_top, pw) = LAST_IME_POS.with(|c| c.get());
    if px != i32::MIN {
        unsafe { apply_imm_position(hwnd, px, py_bottom, py_top, pw) };
    }
}

fn clear_local_ime_state() {
    if let Ok(mut st) = IME_SHARED.lock() {
        if !st.comp.is_empty() || st.cursor != 0 {
            st.comp.clear();
            st.cursor = 0;
            st.seq = st.seq.wrapping_add(1);
        }
    }
}

/// Key-up events (physical release, for long-press handling).
static KEYUPQ: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub fn drain_keys_up() -> Vec<u32> {
    let mut q = KEYUPQ.lock().unwrap();
    std::mem::take(&mut *q)
}

pub const VK_SPACE: u32 = 0x20;
pub const VK_LEFT: u32 = 0x25;
pub const VK_UP: u32 = 0x26;
pub const VK_RIGHT: u32 = 0x27;
pub const VK_DOWN: u32 = 0x28;
pub const VK_ESCAPE: u32 = 0x1B;
pub const VK_F: u32 = 0x46;
pub const VK_F11: u32 = 0x7A;

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // 安装器专用退出通道：即使开启 tray_close 也走与 Shift+Q 一致的 quit_window 正常退出链，
    // 不进入 WM_CLOSE 的隐藏到托盘分支；普通 WM_CLOSE（点 × / Alt+F4）行为完全不变。
    if is_installer_quit_message(msg) {
        crate::logln!("[win] installer quit message received, quitting via quit_window");
        save_window_geom(hwnd);
        quit_window(hwnd);
        return LRESULT(0);
    }
    if is_single_instance_activate_message(msg) {
        SINGLE_INSTANCE_ACTIVATE.store(true, Ordering::Release);
        return LRESULT(0);
    }
    match msg {
        WM_NCCALCSIZE => {
            // Keep the full window rect as client area: no native caption, no thick-frame inset.
            if wparam.0 != 0 {
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_NCHITTEST => {
            let sx = (lparam.0 & 0xffff) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
            let mut pt = POINT { x: sx, y: sy };
            let _ = ScreenToClient(hwnd, &mut pt);
            let (cw_phys, ch_phys) = client_size(hwnd);
            let sc = crate::ui::ui_scale();
            let in_fs = FULLSCREEN.load(Ordering::Acquire);
            if !in_fs {
                let maximized = IsZoomed(hwnd).as_bool();
                if !maximized {
                    let b = ((5.0 * sc).round() as i32).max(4);
                    let left = pt.x < b;
                    let right = pt.x >= cw_phys as i32 - b;
                    let top = pt.y < b;
                    let bottom = pt.y >= ch_phys as i32 - b;
                    match (left, right, top, bottom) {
                        (true, _, true, _) => return LRESULT(HTTOPLEFT as isize),
                        (true, _, _, true) => return LRESULT(HTBOTTOMLEFT as isize),
                        (_, true, true, _) => return LRESULT(HTTOPRIGHT as isize),
                        (_, true, _, true) => return LRESULT(HTBOTTOMRIGHT as isize),
                        (true, _, _, _) => return LRESULT(HTLEFT as isize),
                        (_, true, _, _) => return LRESULT(HTRIGHT as isize),
                        (_, _, true, _) => return LRESULT(HTTOP as isize),
                        (_, _, _, true) => return LRESULT(HTBOTTOM as isize),
                        _ => {}
                    }
                }
                // Custom title bar: draggable except over the search box and the right-side controls.
                let cwl = cw_phys as f32 / sc;
                let lx = pt.x as f32 / sc;
                let ly = pt.y as f32 / sc;
                if ly < crate::ui::TOP_H {
                    let (qx, qy, qw, qh) = crate::ui::search_rect(cwl, true);
                    let on_search = lx >= qx && lx <= qx + qw && ly >= qy && ly <= qy + qh;
                    // 搜索完成页左上角返回按钮：必须留在客户区，否则真实鼠标点击会被
                    // WM_NCHITTEST 的 HTCAPTION 吞掉（表现为点击无响应）。
                    let (bx, by, bw, bh) = crate::ui::browse_search_back_rect();
                    let on_back = lx >= bx - 6.0 && lx <= bx + bw + 6.0 && ly >= by - 6.0 && ly <= by + bh + 6.0;
                    // 沉浸式视频详情页（个人/TA 作品页进入播放）左上返回箭头与搜索胶囊在 y=42..80，
                    // 上半部落在 TOP_H=64 的标题栏拖动区；旧代码只排除搜索页返回钮，沉浸返回钮
                    // y<64 的部分会被 HTCAPTION 吞掉（表现为悬停正常但点击无响应/变成拖窗）。
                    let on_immersive = crate::ui::immersive_topbar_client_at(lx, ly, cwl);
                    // 直播间左上返回/主播胶囊与右上侧栏折叠按钮同样位于 y<TOP_H，需留在客户区，
                    // 否则真实鼠标点击会被 HTCAPTION 吞掉（侧栏折叠图标表现为点不动）。
                    let on_live = crate::ui::live_room_topbar_client_at(lx, ly, cwl);
                    // 搜索联想面板打开时，顶栏左右空白区不再当标题栏拖动区：点击需进入客户区，
                    // 以便按「外部点击」关闭联想框并恢复原界面（不暂停视频、不切页）。
                    if !on_search && !on_back && !on_immersive && !on_live && lx < cwl - 350.0
                        && !SEARCH_DROPDOWN_OPEN.load(Ordering::Acquire)
                    {
                        return LRESULT(HTCAPTION as isize);
                    }
                    return LRESULT(HTCLIENT as isize);
                }
            }
            LRESULT(HTCLIENT as isize)
        }
        WM_KEYDOWN => {
            let repeat = (lparam.0 & (1 << 30)) != 0;
            // 低 16 位为重复计数：按住按键时 Windows 会把多次自动重复合并进一条消息（可能 >1）。
            let repeat_count = ((lparam.0 & 0xffff) as u32).clamp(1, 256) as u16;
            let from_ime = KEY_FROM_IME.with(|c| c.get());
            let vk = wparam.0 as u32;
            // 仅输入框编辑类按键保留自动重复（长按退格 / Delete 连续删、方向键连续移动）。
            let edit_repeat_vk = matches!(vk, 0x08 | 0x2E | 0x24 | 0x25 | 0x27 | 0x23);
            // VK_PROCESSKEY(0xE5) 与被 IME 组字消费的按键不进入应用快捷键/编辑队列。
            if (!repeat || edit_repeat_vk) && !from_ime && vk != 0xE5 {
                use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT};
                let down = |vk: u32| -> bool { GetKeyState(vk as i32) < 0 };
                let ev = KeyEv {
                    vk,
                    shift: down(VK_SHIFT.0 as u32),
                    ctrl: down(VK_CONTROL.0 as u32),
                    alt: down(VK_MENU.0 as u32),
                    repeat,
                    repeat_count,
                };
                if let Ok(mut q) = KEYQ.lock() {
                    q.push(ev);
                }
            }
            LRESULT(0)
        }
        WM_IME_STARTCOMPOSITION => {
            IME_SYNC_TOUCHED.with(|c| c.set(true));
            unsafe { sync_ime_shared_from_imm(hwnd, true) };
            reapply_cached_imm_position(hwnd);
            // 组字串由 UI 内联绘制，抑制系统默认组字浮窗。
            LRESULT(0)
        }
        WM_IME_COMPOSITION => {
            IME_SYNC_TOUCHED.with(|c| c.set(true));
            unsafe { sync_ime_shared_from_imm(hwnd, false) };
            reapply_cached_imm_position(hwnd);
            if (lparam.0 as u32) & GCS_RESULTSTR.0 != 0 {
                // 上屏结果串交给 DefWindowProcW 转成 WM_CHAR，沿用现有字符插入管线。
                DefWindowProcW(hwnd, msg, wparam, lparam)
            } else {
                LRESULT(0)
            }
        }
        WM_IME_ENDCOMPOSITION => {
            IME_SYNC_TOUCHED.with(|c| c.set(true));
            unsafe { sync_ime_shared_from_imm(hwnd, true) };
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_KILLFOCUS => {
            clear_local_ime_state();
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CHAR => {
            let u = wparam.0 as u32;
            // BMP 普通字符过滤控制码；代理对（0xD800..=0xDFFF）原样入队，交给 drain_chars 合并解码。
            let keep = if (0xD800..=0xDFFF).contains(&u) {
                true
            } else {
                char::from_u32(u).map(|c| !c.is_control()).unwrap_or(false)
            };
            if keep {
                if let Ok(mut q) = CHARQ.lock() {
                    q.push(u as u16);
                }
            }
            LRESULT(0)
        }
        WM_KEYUP => {
            if let Ok(mut q) = KEYUPQ.lock() {
                q.push(wparam.0 as u32);
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let sc = crate::ui::ui_scale();
            let x = ((lparam.0 & 0xffff) as i16 as f32 / sc).round() as i32;
            let y = (((lparam.0 >> 16) & 0xffff) as i16 as f32 / sc).round() as i32;
            if let Ok(mut q) = MOUSEQ.lock() {
                q.push(MouseEv::DblClick(x, y));
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
            let mini = MINI_MODE.load(Ordering::Acquire);
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let mut work_w = 0.0f32;
            let mut work_h = 0.0f32;
            if GetMonitorInfoW(mon, &mut mi).as_bool() {
                let w = &mi.rcWork;
                let m = &mi.rcMonitor;
                work_w = (w.right - w.left) as f32;
                work_h = (w.bottom - w.top) as f32;
                mmi.ptMaxPosition.x = w.left - m.left;
                mmi.ptMaxPosition.y = w.top - m.top;
                mmi.ptMaxSize.x = w.right - w.left;
                mmi.ptMaxSize.y = w.bottom - w.top;
            }
            let dpi = unsafe { GetDpiForWindow(hwnd) };
            let dpi_scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
            let (min_w, min_h) = crate::ui::min_track_size_for(dpi_scale, work_w, work_h, mini);
            mmi.ptMinTrackSize.x = min_w;
            mmi.ptMinTrackSize.y = min_h;
            LRESULT(0)
        }
        WM_SIZE => {
            let wp = wparam.0 as u32;
            if wp == 1 {
                // SIZE_MINIMIZED
                MINIMIZED.store(true, Ordering::Release);
                return LRESULT(0);
            }
            let w = (lparam.0 & 0xffff) as u32;
            let h = ((lparam.0 >> 16) & 0xffff) as u32;
            if w > 0 && h > 0 {
                MINIMIZED.store(false, Ordering::Release);
                REQ_W.store(w, Ordering::Relaxed);
                REQ_H.store(h, Ordering::Relaxed);
                RESIZED.store(true, Ordering::Release);
            }
            LRESULT(0)
        }
        // v1.0.91 跨屏监听：窗口拖动到另一台显示器时重算刷新率基准。
        // frameless 自定义拖拽走 HTCAPTION，仍会产生 WM_MOVE；WM_WINDOWPOSCHANGED 覆盖
        // SetWindowPos / 最大化 / 还原 / 程序化移动等不经过 WM_MOVE 的路径。
        // 两者都只比对 HMONITOR：同屏内移动不置位，避免高频重算插帧档位。
        WM_MOVE | WM_WINDOWPOSCHANGED => {
            if note_monitor(hwnd) {
                MONITOR_DIRTY.store(true, Ordering::Release);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // 显示配置变化（分辨率/刷新率/显示器插拔）：即使窗口没动，所在屏刷新率也可能变。
        WM_DISPLAYCHANGE => {
            MONITOR_DIRTY.store(true, Ordering::Release);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        // per-monitor DPI 变化（跨屏且两屏 DPI 不同时触发）：重算刷新率，并通知主循环
        // 重读 GetDpiForWindow 更新缩放基准；不在此处改窗口位置/尺寸，避免与 DPI 自适应逻辑互相打架。
        WM_DPICHANGED => {
            MONITOR_DIRTY.store(true, Ordering::Release);
            DPI_DIRTY.store(true, Ordering::Release);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xffff) as i16 as i32;
            if let Ok(mut q) = MOUSEQ.lock() {
                q.push(MouseEv::Wheel(delta));
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let sc = crate::ui::ui_scale();
            let x = ((lparam.0 & 0xffff) as i16 as f32 / sc).round() as i32;
            let y = (((lparam.0 >> 16) & 0xffff) as i16 as f32 / sc).round() as i32;
            if let Ok(mut q) = MOUSEQ.lock() {
                q.push(MouseEv::LDown(x, y));
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let sc = crate::ui::ui_scale();
            let x = ((lparam.0 & 0xffff) as i16 as f32 / sc).round() as i32;
            let y = (((lparam.0 >> 16) & 0xffff) as i16 as f32 / sc).round() as i32;
            if let Ok(mut q) = MOUSEQ.lock() {
                q.push(MouseEv::Move(x, y));
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let sc = crate::ui::ui_scale();
            let x = ((lparam.0 & 0xffff) as i16 as f32 / sc).round() as i32;
            let y = (((lparam.0 >> 16) & 0xffff) as i16 as f32 / sc).round() as i32;
            if let Ok(mut q) = MOUSEQ.lock() {
                q.push(MouseEv::LUp(x, y));
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            let sc = crate::ui::ui_scale();
            let x = ((lparam.0 & 0xffff) as i16 as f32 / sc).round() as i32;
            let y = (((lparam.0 >> 16) & 0xffff) as i16 as f32 / sc).round() as i32;
            if let Ok(mut q) = MOUSEQ.lock() {
                q.push(MouseEv::RDown(x, y));
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            // Keep the cursor in sync with the hovered UI control (hand vs arrow); Windows asks
            // every time the pointer enters/moves over the client area.
            let hit_test = (lparam.0 & 0xffff) as u32;
            if hit_test == HTCLIENT as u32 {
                apply_cursor();
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        msg if msg == WM_TRAY => {
            let ev = (lparam.0 & 0xffff) as u32;
            if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                window_show_foreground(hwnd);
            } else if ev == WM_RBUTTONUP {
                tray_menu(hwnd);
            } else if ev == 0x0405 {
                // NIN_BALLOONUSERCLICK：单击更新通知 → 打开设置 → 更新页查看更新内容
                UPDATE_NOTIFY_CLICKED.store(true, Ordering::Release);
            }
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            save_window_geom(hwnd);
            LRESULT(0)
        }
        WM_CLOSE => {
            crate::logln!("[win] WM_CLOSE received (fg={:?})", GetForegroundWindow());
            save_window_geom(hwnd);
            if crate::prefs::load().tray_close {
                let _ = ShowWindow(hwnd, SW_HIDE);
                crate::logln!("[win] closed to tray");
            } else {
                tray_remove(hwnd);
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            restore_ime_before_destroy(hwnd);
            tray_remove(hwnd);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub fn enable_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub unsafe fn create_window(title: &str, cw: i32, ch: i32, visible: bool) -> Result<HWND, String> {
    let hm = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW: {}", e))?;
    let hinst = HINSTANCE(hm.0);
    let cls = w!("TTSpikeWnd");
    let hicon = LoadIconW(hinst, PCWSTR(1 as *const u16)).unwrap_or_default();
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
        lpfnWndProc: Some(wndproc),
        hInstance: hinst,
        hIcon: hicon,
        lpszClassName: cls,
        ..Default::default()
    };
    RegisterClassW(&wc);
    let wt: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        cls,
        PCWSTR(wt.as_ptr()),
        frameless_style(visible),
        60,
        60,
        cw,
        ch,
        HWND(std::ptr::null_mut()),
        HMENU(std::ptr::null_mut()),
        hinst,
        None,
    )
    .map_err(|e| format!("CreateWindowExW: {}", e))?;
    if !hicon.0.is_null() {
        let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(0), LPARAM(hicon.0 as isize));
        let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(1), LPARAM(hicon.0 as isize));
    }
    // Dark Win11 caption bar to match the player chrome (ignored harmlessly on older builds).
    let dark: BOOL = BOOL(1);
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const BOOL as *const c_void, 4);
    let caption: u32 = 0x000c0909; // COLORREF 0x00BBGGRR -> #09090c
    let text_col: u32 = 0x00f8f4f4; // #f4f4f8
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &caption as *const u32 as *const c_void, 4);
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_TEXT_COLOR, &text_col as *const u32 as *const c_void, 4);
    // Official client has softly rounded outer window corners; DWM clips the frameless surface.
    set_window_rounding(hwnd, true);
    // Hide the default light DWM frame line against our dark chrome.
    let border: u32 = 0x00231816; // #161823 (COLORREF 0x00BBGGRR)
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &border as *const u32 as *const c_void, 4);
    restore_window_geom(hwnd);
    tray_add(hwnd);
    // A process started with STARTUPINFO(wShowWindow=SW_HIDE) has its first ShowWindow call
    // overridden to SW_HIDE (this also affects WS_VISIBLE at creation), so call it twice.
    if visible {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    Ok(hwnd)
}

/// Returns false when WM_QUIT was seen.
pub unsafe fn pump() -> bool {
    let mut msg = MSG::default();
    while PeekMessageW(&mut msg, HWND(std::ptr::null_mut()), 0, 0, PM_REMOVE).as_bool() {
        if msg.message == WM_QUIT {
            return false;
        }
        if msg.message == WM_KEYDOWN {
            // TranslateMessage 会同步驱动 IMM/TSF 处理按键。比较前后 HIMC 组字串与光标位置，
            // 可识别「本次按键被组字消费」（含 Esc 取消组字、Enter 上屏导致组字清空、左右键移动组字光标），
            // 避免 Backspace 误删已提交文本、Enter 误提交输入框、Esc 误关闭输入框。
            let hwnd = if msg.hwnd.0.is_null() { GetForegroundWindow() } else { msg.hwnd };
            let before = imm_comp_units_read(hwnd);
            IME_SYNC_TOUCHED.with(|c| c.set(false));
            let _ = TranslateMessage(&msg);
            let touched = IME_SYNC_TOUCHED.with(|c| c.get());
            let after = imm_comp_units_read(hwnd);
            KEY_FROM_IME.with(|c| c.set(touched || before != after));
            DispatchMessageW(&msg);
            KEY_FROM_IME.with(|c| c.set(false));
            continue;
        }
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    true
}

pub fn client_size(hwnd: HWND) -> (u32, u32) {
    unsafe {
        let mut r = RECT::default();
        let _ = GetClientRect(hwnd, &mut r);
        ((r.right - r.left) as u32, (r.bottom - r.top) as u32)
    }
}

pub fn cursor_client_logical(hwnd: HWND) -> Option<(f32, f32)> {
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return None;
        }
        let _ = ScreenToClient(hwnd, &mut pt);
        let (cw_p, ch_p) = client_size(hwnd);
        if cw_p == 0 || ch_p == 0 || pt.x < 0 || pt.y < 0 || pt.x >= cw_p as i32 || pt.y >= ch_p as i32 {
            return None;
        }
        let sc = crate::ui::ui_scale();
        Some((pt.x as f32 / sc, pt.y as f32 / sc))
    }
}

/// Toggle borderless fullscreen on the window's current monitor. `saved` keeps the windowed rect.
pub fn toggle_fullscreen(hwnd: HWND, fs: &mut bool, saved: &mut RECT) {
    unsafe {
        if !*fs {
            let _ = GetWindowRect(hwnd, saved);
            let mon = windows::Win32::Graphics::Gdi::MonitorFromWindow(
                hwnd,
                windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST,
            );
            let mut mi = windows::Win32::Graphics::Gdi::MONITORINFO {
                cbSize: std::mem::size_of::<windows::Win32::Graphics::Gdi::MONITORINFO>() as u32,
                ..Default::default()
            };
            if windows::Win32::Graphics::Gdi::GetMonitorInfoW(mon, &mut mi).as_bool() {
                let r = mi.rcMonitor;
                let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                SetWindowLongPtrW(
                    hwnd,
                    GWL_STYLE,
                    ((style as usize) & !(frameless_style(false).0 as usize)) as isize | (WS_POPUP.0 as usize | WS_VISIBLE.0 as usize) as isize,
                );
                FULLSCREEN.store(true, Ordering::Release);
                set_window_rounding(hwnd, false);
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                );
                *fs = true;
            }
        } else {
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
            SetWindowLongPtrW(
                hwnd,
                GWL_STYLE,
                ((style as usize) & !(WS_POPUP.0 as usize | WS_VISIBLE.0 as usize)) as isize
                    | frameless_style(true).0 as isize,
            );
            FULLSCREEN.store(false, Ordering::Release);
            set_window_rounding(hwnd, true);
            let _ = SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                saved.left,
                saved.top,
                saved.right - saved.left,
                saved.bottom - saved.top,
                SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
            *fs = false;
        }
    }
}

/// Toggle the compact always-on-top mini-player window (Douyin desktop 小窗模式).
/// Saves the windowed rect on entry and restores it on exit.
pub fn toggle_mini(hwnd: HWND, mini: &mut bool, saved: &mut RECT) {
    unsafe {
        if !*mini {
            MINI_MODE.store(true, Ordering::Release);
            let _ = GetWindowRect(hwnd, saved);
            let dpi = GetDpiForWindow(hwnd).max(96);
            let scale = dpi as f32 / 96.0;
            let w = (380.0 * scale) as i32;
            let h = (660.0 * scale) as i32;
            let (mut left, mut top) = (100i32, 100i32);
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(mon, &mut mi).as_bool() {
                let wa = mi.rcWork;
                left = (wa.right - w - 16).max(wa.left);
                top = (wa.bottom - h - 16).max(wa.top);
            }
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, left, top, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            *mini = true;
        } else {
            MINI_MODE.store(false, Ordering::Release);
            let _ = SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                saved.left,
                saved.top,
                saved.right - saved.left,
                saved.bottom - saved.top,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            *mini = false;
        }
    }
}

/// CAS is applied at final display resolution as the last video pass before UI compositing.
/// The level only gates work; whether downscale/upscale both use CAS is decided by measurements.
pub fn cas_effective_for_scale(fw: i32, fh: i32, scale: f32, level: u8) -> bool {
    fw > 0 && fh > 0 && level > 0 && scale.is_finite() && scale > 0.0
}

/// FSR1 EASU 仅在「放大」场景替代 bicubic：送显缩放系数 > 1（窗口/舞台大于源帧）。
/// 下采样与 1:1 仍走现有 bicubic；用户开关或 DOUYIN_SCALE_BICUBIC=0 兜底时也不启用。
pub fn fsr_easu_active(fsr_on: bool, scale_bicubic: bool, scale: f32) -> bool {
    fsr_on && scale_bicubic && scale.is_finite() && scale > 1.0 + 1e-4
}

/// FsrEasuCon() 的 CPU 侧等价实现（ffx_fsr1.h 常量打包，按 f32 位模式写入 uint4）。
/// vp_w/vp_h = 源有效画面（inputViewportInPixels），tex_w/tex_h = 源纹理实际尺寸
/// （inputSizeInPixels），out_w/out_h = 目标视口像素尺寸（outputSizeInPixels）。
pub fn fsr_easu_con(vp_w: f32, vp_h: f32, tex_w: f32, tex_h: f32, out_w: f32, out_h: f32) -> [u32; 16] {
    let iow = 1.0 / out_w.max(1.0);
    let ioh = 1.0 / out_h.max(1.0);
    let itw = 1.0 / tex_w.max(1.0);
    let ith = 1.0 / tex_h.max(1.0);
    let f = |v: f32| v.to_bits();
    [
        f(vp_w * iow),
        f(vp_h * ioh),
        f(0.5 * vp_w * iow - 0.5),
        f(0.5 * vp_h * ioh - 0.5),
        f(itw),
        f(ith),
        f(itw),
        f(-ith),
        f(-itw),
        f(2.0 * ith),
        f(itw),
        f(2.0 * ith),
        f(0.0),
        f(4.0 * ith),
        0,
        0,
    ]
}

/// 读取纹理格式是否为 P010（10-bit HDR 路径，保持原 p010 shader，不启用 EASU）。
unsafe fn tex_raw_is_p010(tex_raw: *mut c_void) -> bool {
    let tex: ID3D11Texture2D = Interface::from_raw(tex_raw);
    let mut td: D3D11_TEXTURE2D_DESC = std::mem::zeroed();
    tex.GetDesc(&mut td);
    std::mem::forget(tex);
    td.Format == DXGI_FORMAT_P010
}

/// P2-1: best-effort driver version lookup for the display-adapter class key.
/// DXGI_ADAPTER_DESC has no driver version, so read the matching display class
/// subkey (`DriverVersion`); returns empty on any failure — the cache key still
/// contains GPU name / vendor / device ids.
fn reg_query_sz(
    hkey: windows::Win32::System::Registry::HKEY,
    name: &str,
) -> Option<String> {
    use windows::Win32::System::Registry::{RegQueryValueExW, REG_VALUE_TYPE};
    let wname: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let mut ty = REG_VALUE_TYPE(0);
        let mut len = 0u32;
        let r = RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            None,
            Some(&mut len),
        );
        if r.0 != 0 || len == 0 {
            return None;
        }
        let mut buf = vec![0u16; (len as usize + 1) / 2 + 1];
        let mut len2 = len;
        let r2 = RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut len2),
        );
        if r2.0 != 0 {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }
}

fn query_adapter_driver_version(vendor_id: u32, device_id: u32, gpu_name: &str) -> String {
    use windows::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
    };
    let class_path: Vec<u16> = r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    unsafe {
        let mut hclass = HKEY::default();
        let rc = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(class_path.as_ptr()),
            0,
            KEY_READ,
            &mut hclass,
        );
        if rc.0 != 0 {
            return String::new();
        }
        let ven = format!("ven_{:04x}", vendor_id);
        let dev = format!("dev_{:04x}", device_id);
        let mut fallback = String::new();
        let mut index = 0u32;
        loop {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            let r = RegEnumKeyExW(
                hclass,
                index,
                windows::core::PWSTR(name.as_mut_ptr()),
                &mut len,
                None,
                windows::core::PWSTR::null(),
                None,
                None,
            );
            if r.0 != 0 {
                break;
            }
            index += 1;
            if len == 0 {
                continue;
            }
            let subname: Vec<u16> = name[..len as usize].to_vec();
            let subname_s = String::from_utf16_lossy(&subname);
            if !subname_s.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let mut hsub = HKEY::default();
            let mut subz = subname.clone();
            subz.push(0);
            if RegOpenKeyExW(hclass, PCWSTR(subz.as_ptr()), 0, KEY_READ, &mut hsub).0 != 0 {
                continue;
            }
            let matching = reg_query_sz(hsub, "MatchingDeviceId")
                .unwrap_or_default()
                .to_lowercase();
            let driver_desc = reg_query_sz(hsub, "DriverDesc").unwrap_or_default();
            let drv = reg_query_sz(hsub, "DriverVersion").unwrap_or_default();
            let _ = RegCloseKey(hsub);
            if drv.is_empty() {
                continue;
            }
            if (matching.contains(&ven) && matching.contains(&dev))
                || (!gpu_name.is_empty() && driver_desc.eq_ignore_ascii_case(gpu_name))
            {
                let _ = RegCloseKey(hclass);
                return drv;
            }
            if fallback.is_empty() && !driver_desc.is_empty() {
                fallback = format!("{}|{}", driver_desc, drv);
            }
        }
        let _ = RegCloseKey(hclass);
        fallback
    }
}

impl Renderer {
    fn note_cas(&mut self, active: bool, fw: i32, fh: i32, scale: f32) {
        let key = (self.cas_level.min(3), fw, fh);
        if self.cas_log_key != Some(key) {
            self.cas_log_key = Some(key);
            crate::logln!(
                "[video] amd cas level={} active={} src={}x{} display_scale={:.2} sharpness={:.2}",
                self.cas_level.min(3),
                if active { "on" } else { "off" },
                fw,
                fh,
                scale,
                crate::prefs::cas_sharpness(self.cas_level.min(3))
            );
        }
    }

    /// FSR EASU 生效状态日志（状态变化才打印）：下采样/关闭开关/bicubic 兜底/P010 时明确 active=off。
    fn note_fsr(&mut self, fw: i32, fh: i32, scale: f32, is_p010: bool) {
        let reason = if !self.fsr_easu {
            "toggle_off"
        } else if !self.scale_bicubic {
            "bicubic_off"
        } else if !(scale.is_finite() && scale > 1.0 + 1e-4) {
            "downscale"
        } else if is_p010 {
            "p010_hdr"
        } else {
            "upscale"
        };
        let active = reason == "upscale";
        let key = (active, fw, fh, reason);
        if self.fsr_log_key != Some(key) {
            self.fsr_log_key = Some(key);
            crate::logln!(
                "[video] fsr easu active={} reason={} src={}x{} display_scale={:.2}",
                if active { "on" } else { "off" },
                reason,
                fw,
                fh,
                scale
            );
        }
    }
}

/// v1.0.39：vblank 送显间隔验收统计（来自 DXGI `GetFrameStatistics`）。
///
/// 每次 Present 后采样 `PresentCount / PresentRefreshCount`：相邻两次采样 PresentCount 前进 1 时，
/// `ΔPresentRefreshCount` 即该帧占用的 vblank 数（144Hz 下 72fps 应恒为 2，60fps 会 2/3 交替）。
#[derive(Clone, Copy, Debug)]
pub struct VblankReport {
    /// 调用 waitable 等待对象的次数 / 超时次数
    pub waits: u64,
    pub timeouts: u64,
    /// 有效样本数（PresentCount 前进 1 的相邻采样）
    pub samples: u64,
    /// GetFrameStatistics 返回 DISJOINT（模式切换/首调）次数与其他错误次数
    pub disjoint: u64,
    pub errors: u64,
    /// 直方图：[0..7] = ΔPresentRefreshCount 1..=7，[7] = ≥8 或异常
    pub hist: [u64; 8],
    /// v1.0.91：swapchain 所见合成时钟实测值（Hz）。
    /// 由 `ΔPresentRefreshCount / Δt` 的滚动窗口得到，即 DWM 对该窗口所在输出真正使用的合成节拍；
    /// `EnumDisplaySettings` 只给标称值，无法区分「按窗口屏」与「按最高屏」两种合成策略。
    pub clock_hz: f32,
    /// 实测时钟累计窗口时长（秒）；0 = 尚无有效窗口
    pub clock_secs: f64,
}

impl Default for VblankReport {
    fn default() -> Self {
        Self {
            waits: 0,
            timeouts: 0,
            samples: 0,
            disjoint: 0,
            errors: 0,
            hist: [0; 8],
            clock_hz: 0.0,
            clock_secs: 0.0,
        }
    }
}

impl VblankReport {
    /// 众数（占用 vblank 数，1..=7）；无样本返回 0。
    pub fn modal(&self) -> u32 {
        let mut best = 0u64;
        let mut best_k = 0u32;
        for k in 1..=7u32 {
            let c = self.hist[(k - 1) as usize];
            if c > best {
                best = c;
                best_k = k;
            }
        }
        best_k
    }

    /// 非众数样本占比（%）：整除节奏应接近 0；N/N+1 交替会明显 > 0。
    pub fn non_modal_pct(&self) -> f64 {
        let total: u64 = self.hist.iter().sum();
        if total == 0 {
            return 0.0;
        }
        let m = self.modal();
        let modal_count = if m == 0 { 0 } else { self.hist[(m - 1) as usize] };
        ((total - modal_count) as f64) * 100.0 / total as f64
    }

    pub fn to_log(&self) -> String {
        format!(
            "waits={} timeouts={} samples={} disjoint={} errors={} hist[1..7]={:?} other={} modal={} non_modal={:.2}% clock={:.1}Hz clock_secs={:.1}",
            self.waits,
            self.timeouts,
            self.samples,
            self.disjoint,
            self.errors,
            &self.hist[..7],
            self.hist[7],
            self.modal(),
            self.non_modal_pct(),
            self.clock_hz,
            self.clock_secs
        )
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"waits\":{},\"timeouts\":{},\"samples\":{},\"disjoint\":{},\"errors\":{},\"hist\":[{},{},{},{},{},{},{},{}],\"modal\":{},\"non_modal_pct\":{:.2},\"clock_hz\":{:.1},\"clock_secs\":{:.1}}}",
            self.waits,
            self.timeouts,
            self.samples,
            self.disjoint,
            self.errors,
            self.hist[0], self.hist[1], self.hist[2], self.hist[3],
            self.hist[4], self.hist[5], self.hist[6], self.hist[7],
            self.modal(),
            self.non_modal_pct(),
            self.clock_hz,
            self.clock_secs
        )
    }
}

pub struct Renderer {
    pub device: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    pub swap: IDXGISwapChain1,
    /// v1.0.39：waitable swapchain 帧延迟对象（None = 创建失败，回退普通 Present）
    latency_wait: Option<HANDLE>,
    /// v1.0.41：当前帧是否已经取得 waitable 帧延迟对象（幂等等待，Present 后清零）
    latency_acquired: bool,
    /// v1.0.41：Present 非设备丢失错误计数/限频日志
    present_err_total: u64,
    present_err_logged: u64,
    /// v1.0.39：vblank 送显间隔验收统计
    pub vblank: VblankReport,
    last_present_count: Option<u32>,
    last_present_refresh: u32,
    /// v1.0.91：合成时钟实测窗口起点（PresentRefreshCount, 时刻）
    clock_base: Option<(u32, std::time::Instant)>,
    /// v1.0.91：合成时钟累计分子/分母（ΣΔPresentRefreshCount / ΣΔt），换屏 DISJOINT 时清零
    clock_acc_rc: u64,
    clock_acc_s: f64,
    rtv: Option<ID3D11RenderTargetView>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    ps_cas_amd: ID3D11PixelShader,
    ps_deband: ID3D11PixelShader,
    ps_p010: ID3D11PixelShader,
    /// v1.0.87 缩放清晰度：NV12 luma bicubic 缩放 shader（门控 scale_bicubic 启用）。
    ps_nv12_bicubic: ID3D11PixelShader,
    scale_bicubic: bool,
    /// FSR1 EASU 超分像素着色器：NV12 真实帧（luma EASU）与 RGBA 插帧合成帧。
    ps_fsr_nv12: ID3D11PixelShader,
    ps_fsr_rgba: ID3D11PixelShader,
    /// FSR 超分开关（prefs 持久化，默认开；仅放大场景生效）。
    fsr_easu: bool,
    /// FSR 生效状态/原因变更日志去重键：(active, fw, fh, reason)。
    fsr_log_key: Option<(bool, i32, i32, &'static str)>,
    // Stage 1: per-frame HDR metadata for the P010 shader path: [mode(0 SDR/1 PQ/2 HLG), wide, full_range, 0].
    hdr_meta: [f32; 4],
    ps_blur: ID3D11PixelShader,
    ps_bg: ID3D11PixelShader,
    ps_blit: ID3D11PixelShader,
    ps_blit_bicubic: ID3D11PixelShader,
    ps_overlay: ID3D11PixelShader,
    ps_overlay2: Option<ID3D11PixelShader>,
    /// P1-2：关注流直播预览中心 9:16 裁切用（开启 Scissor 的 RasterizerState）。
    raster_scissor: ID3D11RasterizerState,
    /// AMD CAS post-pass scratch copy of the video foreground region (same format/size as back buffer).
    cas_copy: Option<ID3D11Texture2D>,
    cas_copy_srv: Option<ID3D11ShaderResourceView>,
    /// 0=off 1=low(default) 2=medium 3=high
    cas_level: u8,
    deband_level: u8,
    cas_log_key: Option<(u8, i32, i32)>,
    blend_overlay: ID3D11BlendState,
    /// 切视频交叉淡化：BLEND_FACTOR / INV_BLEND_FACTOR（混合因子经 OMSetBlendState 的
    /// BlendFactor 传入，不依赖 shader 输出 alpha）。
    blend_fade: ID3D11BlendState,
    /// 仅作用于下一次 draw_stage_ex / draw_stage_rgba 的舞台淡化 alpha（None = 不透明覆盖）。
    stage_fade: Option<f32>,
    sampler: ID3D11SamplerState,
    cbuf: ID3D11Buffer,
    bg_w: u32,
    bg_h: u32,
    /// Presents skipped because DWM still held the queue (DO_NOT_WAIT). High values mean the
    /// compositor cannot keep up and the picture will look like dropped frames.
    pub nowait_skipped: u64,
    bg_a_tex: Option<ID3D11Texture2D>,
    bg_a_srv: Option<ID3D11ShaderResourceView>,
    bg_a_rtv: Option<ID3D11RenderTargetView>,
    bg_b_tex: Option<ID3D11Texture2D>,
    bg_b_srv: Option<ID3D11ShaderResourceView>,
    bg_b_rtv: Option<ID3D11RenderTargetView>,
    /// Blurred ambient background cache: built once per clip from its first frame (frozen for the
    /// whole clip, matching the Douyin PC reference) and invalidated on scene switch / seek /
    /// resize / texture recreation, avoiding 3 redundant GPU passes per video frame.
    bg_valid: bool,
    fb_copy: Option<ID3D11Texture2D>,
    pub cw: u32,
    pub ch: u32,
    /// 插帧管线：仅在用户开启插帧时创建（关闭 = 零资源零开销）。
    /// 1.0.19：插帧 GPU 实际耗时测量（延迟一帧读，不阻塞）
    pub gpu_timer: Option<GpuTimer>,
    pub interp: Option<crate::interp::Interp>,
    /// 1.0.35 P0-B：D3D11 设备丢失检测（Present 返回 REMOVED/RESET/HUNG/DRIVER_INTERNAL 或
    /// GetDeviceRemovedReason 报错）。一旦置位由 Shell 主循环走恢复流程。
    device_lost: bool,
    device_lost_detail: Option<String>,
    /// P2-1: adapter identity used as part of the persisted interp flow-cost cache key.
    gpu_name: String,
    gpu_driver: String,
}

fn stage_fit_rect(fw: i32, fh: i32, sx: f32, sy: f32, sw: f32, sh: f32, rail_safe: f32) -> (f32, f32, f32, f32) {
    let vw = fw.max(1) as f32;
    let vh = fh.max(1) as f32;
    let land = fh <= fw;
    let avail_w = if land { (sw - rail_safe).max(64.0) } else { sw };
    let sc = (avail_w / vw).min(sh / vh);
    let dw = vw * sc;
    let dh = vh * sc;
    (sx + (avail_w - dw) * 0.5, sy + (sh - dh) * 0.5, dw, dh)
}

impl Renderer {
    pub unsafe fn new(
        device_raw: *mut c_void,
        hwnd: HWND,
        w: u32,
        h: u32,
        vs_bytes: &[u8],
        ps_bytes: &[u8],
    ) -> Result<Renderer, String> {
        // Borrowed device pointer from FFmpeg's AVHWDeviceContext: wrap, AddRef via clone, forget the borrow.
        let borrowed: ID3D11Device = Interface::from_raw(device_raw);
        let device: ID3D11Device = borrowed.clone();
        std::mem::forget(borrowed);
        let ctx = device
            .GetImmediateContext()
            .map_err(|e| format!("GetImmediateContext: {}", e))?;

        let dxgi: IDXGIDevice = device.cast().map_err(|e| format!("cast IDXGIDevice: {}", e))?;
        let adapter = dxgi.GetAdapter().map_err(|e| format!("GetAdapter: {}", e))?;
        let ad = adapter.GetDesc().unwrap_or_default();
        let ad_end = ad
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(ad.Description.len());
        let gpu_name = String::from_utf16_lossy(&ad.Description[..ad_end])
            .trim()
            .to_string();
        let gpu_driver = query_adapter_driver_version(ad.VendorId, ad.DeviceId, &gpu_name);
        crate::logln!(
            "[render] adapter=\"{}\" vendor={:04x} device={:04x} driver={}",
            gpu_name,
            ad.VendorId,
            ad.DeviceId,
            if gpu_driver.is_empty() { "-" } else { gpu_driver.as_str() }
        );
        let factory: IDXGIFactory2 = adapter.GetParent().map_err(|e| format!("GetParent: {}", e))?;

        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: BOOL(0),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_UNSPECIFIED,
            // v1.0.39：Waitable SwapChain（允许 Present 前用帧延迟对象做 vblank 节拍同步）
            Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
        };
        let swap: IDXGISwapChain1 = factory
            .CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)
            .map_err(|e| format!("CreateSwapChainForHwnd: {}", e))?;
        // 最大帧延迟 1：配合帧延迟等待对象，一帧完成后立刻释放下一次绘制权，避免 DWM 排队堆积。
        let mut latency_wait: Option<HANDLE> = None;
        match swap.cast::<IDXGISwapChain2>() {
            Ok(swap2) => {
                if let Err(e) = swap2.SetMaximumFrameLatency(1) {
                    crate::logln!("[render] SetMaximumFrameLatency(1) failed: {}", e);
                }
                let h = swap2.GetFrameLatencyWaitableObject();
                if !h.0.is_null() {
                    latency_wait = Some(h);
                    crate::logln!("[render] waitable swapchain enabled (max frame latency=1)");
                } else {
                    crate::logln!("[render] GetFrameLatencyWaitableObject returned null; fallback present");
                }
            }
            Err(e) => {
                crate::logln!("[render] Cast IDXGISwapChain2 failed: {}; fallback present", e);
            }
        }

        let bb: ID3D11Texture2D = swap.GetBuffer(0).map_err(|e| format!("GetBuffer: {}", e))?;
        let bb_res: ID3D11Resource = bb.cast().map_err(|e| e.to_string())?;
        let mut rtv_opt: Option<ID3D11RenderTargetView> = None;
        device
            .CreateRenderTargetView(&bb_res, None, Some(&mut rtv_opt))
            .map_err(|e| format!("CreateRenderTargetView: {}", e))?;
        let rtv = rtv_opt.ok_or("CreateRenderTargetView returned null")?;

        let mut vs_opt: Option<ID3D11VertexShader> = None;
        device
            .CreateVertexShader(vs_bytes, None, Some(&mut vs_opt))
            .map_err(|e| format!("CreateVertexShader: {}", e))?;
        let vs = vs_opt.ok_or("CreateVertexShader returned null")?;

        let mut ps_opt: Option<ID3D11PixelShader> = None;
        device
            .CreatePixelShader(ps_bytes, None, Some(&mut ps_opt))
            .map_err(|e| format!("CreatePixelShader: {}", e))?;
        let ps = ps_opt.ok_or("CreatePixelShader returned null")?;

        let mut pcas_opt: Option<ID3D11PixelShader> = None;
        device
            .CreatePixelShader(CAS_AMD_PS_CSO, None, Some(&mut pcas_opt))
            .map_err(|e| format!("CreatePixelShader(cas amd): {}", e))?;
        let ps_cas_amd = pcas_opt.ok_or("CreatePixelShader(cas amd) returned null")?;

        let mut pdb_opt: Option<ID3D11PixelShader> = None;
        device
            .CreatePixelShader(DEBAND_PS_CSO, None, Some(&mut pdb_opt))
            .map_err(|e| format!("CreatePixelShader(deband): {}", e))?;
        let ps_deband = pdb_opt.ok_or("CreatePixelShader(deband) returned null")?;

        let mut psp10_opt: Option<ID3D11PixelShader> = None;
        device
            .CreatePixelShader(P010_PS_CSO, None, Some(&mut psp10_opt))
            .map_err(|e| format!("CreatePixelShader(p010): {}", e))?;
        let ps_p010 = psp10_opt.ok_or("CreatePixelShader(p010) returned null")?;

        let mut psbic_opt: Option<ID3D11PixelShader> = None;
        device
            .CreatePixelShader(NV12_BICUBIC_PS_CSO, None, Some(&mut psbic_opt))
            .map_err(|e| format!("CreatePixelShader(nv12 bicubic): {}", e))?;
        let ps_nv12_bicubic = psbic_opt.ok_or("CreatePixelShader(nv12 bicubic) returned null")?;

        let mut psfsrnv_opt: Option<ID3D11PixelShader> = None;
        device
            .CreatePixelShader(FSR_EASU_NV12_PS_CSO, None, Some(&mut psfsrnv_opt))
            .map_err(|e| format!("CreatePixelShader(fsr easu nv12): {}", e))?;
        let ps_fsr_nv12 = psfsrnv_opt.ok_or("CreatePixelShader(fsr easu nv12) returned null")?;

        let mut psfsrrgba_opt: Option<ID3D11PixelShader> = None;
        device
            .CreatePixelShader(FSR_EASU_RGBA_PS_CSO, None, Some(&mut psfsrrgba_opt))
            .map_err(|e| format!("CreatePixelShader(fsr easu rgba): {}", e))?;
        let ps_fsr_rgba = psfsrrgba_opt.ok_or("CreatePixelShader(fsr easu rgba) returned null")?;
        // v1.0.87 缩放清晰度：NV12 真实帧前景默认 Catmull-Rom bicubic（16-tap）缩放，
        // 实测 Tenengrad downscale +24% / upscale +39% 且 present_rate 不回归（87.6=87.6）。
        // DOUYIN_SCALE_BICUBIC=0 回退双线性（弱 GPU 兜底）。
        let scale_bicubic = std::env::var("DOUYIN_SCALE_BICUBIC").map(|v| v != "0").unwrap_or(true);
        if scale_bicubic {
            crate::logln!("[render] scaling=bicubic (Catmull-Rom 16-tap luma)");
        }

        let mut psb_opt: Option<ID3D11PixelShader> = None;
        device
            .CreatePixelShader(BLUR_PS_CSO, None, Some(&mut psb_opt))
            .map_err(|e| format!("CreatePixelShader(blur): {}", e))?;
        let ps_blur = psb_opt.ok_or("CreatePixelShader(blur) returned null")?;

        let mut psbg_opt: Option<ID3D11PixelShader> = None;
        device
            .CreatePixelShader(BG_PS_CSO, None, Some(&mut psbg_opt))
            .map_err(|e| format!("CreatePixelShader(bg): {}", e))?;
        let ps_bg = psbg_opt.ok_or("CreatePixelShader(bg) returned null")?;

        let mut psbl_opt: Option<ID3D11PixelShader> = None;
        device
            .CreatePixelShader(BLIT_PS_CSO, None, Some(&mut psbl_opt))
            .map_err(|e| format!("CreatePixelShader(blit): {}", e))?;
        let ps_blit = psbl_opt.ok_or("CreatePixelShader(blit) returned null")?;

        let mut psblbic_opt: Option<ID3D11PixelShader> = None;
        device
            .CreatePixelShader(BLIT_BICUBIC_PS_CSO, None, Some(&mut psblbic_opt))
            .map_err(|e| format!("CreatePixelShader(blit bicubic): {}", e))?;
        let ps_blit_bicubic = psblbic_opt.ok_or("CreatePixelShader(blit bicubic) returned null")?;

        let mut pso_opt: Option<ID3D11PixelShader> = None;
        device
            .CreatePixelShader(OVERLAY_PS_CSO, None, Some(&mut pso_opt))
            .map_err(|e| format!("CreatePixelShader(overlay): {}", e))?;
        let ps_overlay = pso_opt.ok_or("CreatePixelShader(overlay) returned null")?;
        // Premultiplied-alpha UI overlay: ONE + INV_SRC_ALPHA, no color write on the alpha channel needed.
        let mut bd0 = D3D11_BLEND_DESC::default();
        bd0.RenderTarget[0].BlendEnable = BOOL(1);
        bd0.RenderTarget[0].SrcBlend = D3D11_BLEND_ONE;
        bd0.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
        bd0.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
        bd0.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
        bd0.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
        bd0.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
        bd0.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
        let mut bs_opt: Option<ID3D11BlendState> = None;
        device
            .CreateBlendState(&bd0, Some(&mut bs_opt))
            .map_err(|e| format!("CreateBlendState(overlay): {}", e))?;
        let blend_overlay = bs_opt.ok_or("CreateBlendState(overlay) returned null")?;

        // 切视频交叉淡化：新舞台按 BlendFactor=a 叠在旧舞台之上（dst = a*src + (1-a)*dst）。
        let mut bdf = D3D11_BLEND_DESC::default();
        bdf.RenderTarget[0].BlendEnable = BOOL(1);
        bdf.RenderTarget[0].SrcBlend = D3D11_BLEND_BLEND_FACTOR;
        bdf.RenderTarget[0].DestBlend = D3D11_BLEND_INV_BLEND_FACTOR;
        bdf.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
        bdf.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_BLEND_FACTOR;
        bdf.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_BLEND_FACTOR;
        bdf.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
        bdf.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
        let mut bsf_opt: Option<ID3D11BlendState> = None;
        device
            .CreateBlendState(&bdf, Some(&mut bsf_opt))
            .map_err(|e| format!("CreateBlendState(fade): {}", e))?;
        let blend_fade = bsf_opt.ok_or("CreateBlendState(fade) returned null")?;

        let sd = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler_opt: Option<ID3D11SamplerState> = None;
        device
            .CreateSamplerState(&sd, Some(&mut sampler_opt))
            .map_err(|e| format!("CreateSamplerState: {}", e))?;
        let sampler = sampler_opt.ok_or("CreateSamplerState returned null")?;

        let mut rs_opt: Option<ID3D11RasterizerState> = None;
        let rd = D3D11_RASTERIZER_DESC {
            FillMode: windows::Win32::Graphics::Direct3D11::D3D11_FILL_SOLID,
            CullMode: windows::Win32::Graphics::Direct3D11::D3D11_CULL_NONE,
            ScissorEnable: BOOL(1),
            ..Default::default()
        };
        device
            .CreateRasterizerState(&rd, Some(&mut rs_opt))
            .map_err(|e| format!("CreateRasterizerState(scissor): {}", e))?;
        let raster_scissor = rs_opt.ok_or("CreateRasterizerState(scissor) returned null")?;

        let bd = D3D11_BUFFER_DESC {
            // 256B：前 16 float 供既有 shader（nv12/p010/cas/deband），FSR EASU 需要到 32 float。
            ByteWidth: 256,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut buf_opt: Option<ID3D11Buffer> = None;
        device
            .CreateBuffer(&bd, None, Some(&mut buf_opt))
            .map_err(|e| format!("CreateBuffer: {}", e))?;
        let cbuf = buf_opt.ok_or("CreateBuffer returned null")?;

        Ok(Renderer {
            nowait_skipped: 0,
            device: device.clone(),
            ctx,
            swap,
            latency_wait,
            latency_acquired: false,
            present_err_total: 0,
            present_err_logged: 0,
            vblank: VblankReport::default(),
            last_present_count: None,
            last_present_refresh: 0,
            clock_base: None,
            clock_acc_rc: 0,
            clock_acc_s: 0.0,
            rtv: Some(rtv),
            vs,
            ps,
            ps_cas_amd,
            ps_deband,
            ps_p010,
            ps_nv12_bicubic,
            scale_bicubic,
            ps_fsr_nv12,
            ps_fsr_rgba,
            fsr_easu: true,
            fsr_log_key: None,
            hdr_meta: [0.0; 4],
            ps_blur,
            ps_bg,
            ps_blit,
            ps_blit_bicubic,
            ps_overlay,
            ps_overlay2: compile_overlay2_ps(&device),
            raster_scissor,
            cas_copy: None,
            cas_copy_srv: None,
            cas_level: 1,
            deband_level: crate::prefs::load().deband.min(2),
            cas_log_key: None,
            blend_overlay,
            blend_fade,
            stage_fade: None,
            sampler,
            cbuf,
            bg_w: 0,
            bg_h: 0,
            bg_a_tex: None,
            bg_a_srv: None,
            bg_a_rtv: None,
            bg_b_tex: None,
            bg_b_srv: None,
            bg_b_rtv: None,
            bg_valid: false,
            fb_copy: None,
            cw: w,
            ch: h,
            gpu_timer: None,
            interp: None,
            device_lost: false,
            device_lost_detail: None,
            gpu_name,
            gpu_driver,
        })
    }

    pub fn gpu_name(&self) -> &str {
        &self.gpu_name
    }

    pub fn gpu_driver(&self) -> &str {
        &self.gpu_driver
    }

    /// 0=off 1=low(default) 2=medium 3=high. Out-of-range values clamp to the valid range.
    pub fn set_cas_level(&mut self, level: u8) {
        let level = level.min(3);
        if self.cas_level != level {
            self.cas_level = level;
            self.cas_log_key = None;
            crate::logln!("[video] cas_level={}", level);
        }
    }

    /// 1.0.79 deband 0=off 1=low 2=medium。
    pub fn set_deband_level(&mut self, level: u8) {
        let level = level.min(2);
        if self.deband_level != level {
            self.deband_level = level;
            crate::logln!("[video] deband={}", level);
        }
    }

    /// v1.0.87 缩放清晰度：切换 NV12 真实帧前景 bicubic 缩放（自测/门控用）。
    pub fn set_scale_bicubic(&mut self, on: bool) {
        self.scale_bicubic = on;
        self.fsr_log_key = None;
    }

    /// FSR1 EASU 超分开关（设置页「FSR 超分」，默认开）；仅放大场景生效，下采样仍走 bicubic。
    pub fn set_fsr_easu(&mut self, on: bool) {
        if self.fsr_easu != on {
            self.fsr_easu = on;
            self.fsr_log_key = None;
            crate::logln!("[video] fsr_easu={}", if on { "on" } else { "off" });
        }
    }

    /// 切视频交叉淡化：设置仅作用于下一次 stage 绘制的 alpha（0..=1；None 或 >=0.999 = 不透明覆盖）。
    /// draw_stage_ex / draw_stage_rgba 入口会 take() 掉它，只影响那一次调用。
    pub fn set_stage_fade(&mut self, a: Option<f32>) {
        self.stage_fade = a;
    }


    pub unsafe fn resize(&mut self, w: u32, h: u32) {
        self.bg_valid = false;
        if w == 0 || h == 0 || (w == self.cw && h == self.ch) {
            return;
        }
        self.rtv = None;
        self.fb_copy = None;
        self.cas_copy = None;
        self.cas_copy_srv = None;
        let r = self.swap.ResizeBuffers(
            0,
            w,
            h,
            DXGI_FORMAT_UNKNOWN,
            // 必须与创建时使用相同的 waitable flag，否则 ResizeBuffers 返回 INVALID_CALL。
            DXGI_SWAP_CHAIN_FLAG(DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0),
        );
        if r.is_err() {
            crate::logln!("[render] ResizeBuffers failed: {:?}", r);
            return;
        }
        // 尺寸变化后 PresentCount 基线可能跳变，重新建基线；waitable 状态重新获取。
        self.last_present_count = None;
        self.latency_acquired = false;
        match self.swap.GetBuffer::<ID3D11Texture2D>(0) {
            Ok(bb) => {
                let res: std::result::Result<ID3D11Resource, _> = bb.cast();
                if let Ok(res) = res {
                    let mut o: Option<ID3D11RenderTargetView> = None;
                    if self.device.CreateRenderTargetView(&res, None, Some(&mut o)).is_ok() {
                        self.rtv = o;
                    }
                }
            }
            Err(e) => crate::logln!("[render] GetBuffer after resize failed: {}", e),
        }
        self.cw = w;
        self.ch = h;
    }

    /// Draw one decoded NV12 D3D11 frame (texture-array slice) to the swap chain and present.
    pub unsafe fn clear_black(&mut self) {
        if let Some(rtv_ref) = self.rtv.as_ref() {
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv_ref.clone())]), None);
            self.ctx.ClearRenderTargetView(rtv_ref, &[0.0, 0.0, 0.0, 1.0]);
        }
    }


    /// Lazily allocate the scratch texture used to copy the rendered video region before CAS.
    unsafe fn ensure_cas_copy(&mut self) -> bool {
        if self.cas_copy.is_some() && self.cas_copy_srv.is_some() {
            return true;
        }
        let bb = match self.swap.GetBuffer::<ID3D11Texture2D>(0) {
            Ok(b) => b,
            Err(_) => return false,
        };
        let mut bd = D3D11_TEXTURE2D_DESC::default();
        bb.GetDesc(&mut bd);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: bd.Width,
            Height: bd.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: bd.Format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        if self.device.CreateTexture2D(&desc, None, Some(&mut tex_opt)).is_err() {
            return false;
        }
        let Some(tex) = tex_opt else { return false };
        let res: std::result::Result<ID3D11Resource, _> = tex.cast();
        let Ok(res) = res else { return false };
        let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
        if self.device.CreateShaderResourceView(&res, None, Some(&mut srv_opt)).is_err() {
            return false;
        }
        let Some(srv) = srv_opt else { return false };
        self.cas_copy = Some(tex);
        self.cas_copy_srv = Some(srv);
        true
    }

    /// Final video pass before UI compositing: AMD FidelityFX CAS on the aspect-fit foreground
    /// rectangle only (background blur/darken stays untouched). Works identically for downscaled
    /// and upscaled display rects because it operates on the already-scaled back-buffer pixels.
    unsafe fn apply_cas(&mut self, fx: f32, fy: f32, dw: f32, dh: f32) -> Result<(), String> {
        let level = self.cas_level.min(3);
        if level == 0 || dw < 1.0 || dh < 1.0 || !fx.is_finite() || !fy.is_finite() {
            return Ok(());
        }
        let cw = self.cw as f32;
        let ch = self.ch as f32;
        let x0 = fx.floor().clamp(0.0, cw) as i32;
        let y0 = fy.floor().clamp(0.0, ch) as i32;
        let x1 = (fx + dw).ceil().clamp(0.0, cw) as i32;
        let y1 = (fy + dh).ceil().clamp(0.0, ch) as i32;
        if x1 - x0 < 3 || y1 - y0 < 3 {
            return Ok(());
        }
        if !self.ensure_cas_copy() {
            return Ok(());
        }
        let back: ID3D11Texture2D = self.swap.GetBuffer(0).map_err(|e| format!("GetBuffer(cas): {}", e))?;
        let copy = self.cas_copy.as_ref().unwrap().clone();
        let srv = self.cas_copy_srv.as_ref().unwrap().clone();
        let src_res: ID3D11Resource = back.cast().map_err(|e| e.to_string())?;
        let dst_res: ID3D11Resource = copy.cast().map_err(|e| e.to_string())?;

        self.ctx.PSSetShaderResources(0, Some(&[None]));
        self.ctx.OMSetRenderTargets(Some(&[None]), None);
        let bx = D3D11_BOX {
            left: x0 as u32,
            top: y0 as u32,
            front: 0,
            right: x1 as u32,
            bottom: y1 as u32,
            back: 1,
        };
        self.ctx.CopySubresourceRegion(&dst_res, 0, x0 as u32, y0 as u32, 0, &src_res, 0, Some(&bx));

        let rtv = self.rtv.as_ref().ok_or("no rtv")?.clone();
        let vp = D3D11_VIEWPORT {
            TopLeftX: x0 as f32,
            TopLeftY: y0 as f32,
            Width: (x1 - x0) as f32,
            Height: (y1 - y0) as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        self.ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
        self.ctx.RSSetViewports(Some(&[vp]));
        self.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        self.ctx.VSSetShader(&self.vs, None);
        self.ctx.PSSetShader(&self.ps_cas_amd, None);
        self.ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
        self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
        let mut cb = [0.0f32; 16];
        cb[0] = crate::prefs::cas_sharpness(level);
        cb[1] = self.cw as f32;
        cb[2] = self.ch as f32;
        cb[4] = x0 as f32;
        cb[5] = y0 as f32;
        cb[6] = x1 as f32;
        cb[7] = y1 as f32;
        self.update_cb16(cb)?;
        self.ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
        self.ctx.Draw(3, 0);
        self.ctx.PSSetShaderResources(0, Some(&[None]));
        Ok(())
    }

    /// v1.0.79 deband：在 CAS 之前对视频前景去色带。复用 cas_copy scratch：
    /// 拷贝前景→scratch，deband 读 scratch 写回 back buffer；随后 CAS 再拷贝+锐化。
    unsafe fn apply_deband(&mut self, fx: f32, fy: f32, dw: f32, dh: f32) -> Result<(), String> {
        let level = self.deband_level.min(2);
        if level == 0 || dw < 1.0 || dh < 1.0 || !fx.is_finite() || !fy.is_finite() {
            return Ok(());
        }
        let cw = self.cw as f32;
        let ch = self.ch as f32;
        let x0 = fx.floor().clamp(0.0, cw) as i32;
        let y0 = fy.floor().clamp(0.0, ch) as i32;
        let x1 = (fx + dw).ceil().clamp(0.0, cw) as i32;
        let y1 = (fy + dh).ceil().clamp(0.0, ch) as i32;
        if x1 - x0 < 3 || y1 - y0 < 3 {
            return Ok(());
        }
        if !self.ensure_cas_copy() {
            return Ok(());
        }
        let back: ID3D11Texture2D = self.swap.GetBuffer(0).map_err(|e| format!("GetBuffer(deband): {}", e))?;
        let copy = self.cas_copy.as_ref().unwrap().clone();
        let srv = self.cas_copy_srv.as_ref().unwrap().clone();
        let src_res: ID3D11Resource = back.cast().map_err(|e| e.to_string())?;
        let dst_res: ID3D11Resource = copy.cast().map_err(|e| e.to_string())?;
        self.ctx.PSSetShaderResources(0, Some(&[None]));
        self.ctx.OMSetRenderTargets(Some(&[None]), None);
        let bx = D3D11_BOX { left: x0 as u32, top: y0 as u32, front: 0, right: x1 as u32, bottom: y1 as u32, back: 1 };
        self.ctx.CopySubresourceRegion(&dst_res, 0, x0 as u32, y0 as u32, 0, &src_res, 0, Some(&bx));
        let rtv = self.rtv.as_ref().ok_or("no rtv")?.clone();
        let vp = D3D11_VIEWPORT { TopLeftX: x0 as f32, TopLeftY: y0 as f32, Width: (x1 - x0) as f32, Height: (y1 - y0) as f32, MinDepth: 0.0, MaxDepth: 1.0 };
        self.ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
        self.ctx.RSSetViewports(Some(&[vp]));
        self.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        self.ctx.VSSetShader(&self.vs, None);
        self.ctx.PSSetShader(&self.ps_deband, None);
        self.ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
        self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
        let (strength, thr, grain, rad) = crate::prefs::deband_params(level);
        let mut cb = [0.0f32; 16];
        cb[0] = strength;
        cb[1] = self.cw as f32;
        cb[2] = self.ch as f32;
        cb[4] = x0 as f32;
        cb[5] = y0 as f32;
        cb[6] = x1 as f32;
        cb[7] = y1 as f32;
        cb[8] = thr;
        cb[9] = grain;
        cb[10] = rad;
        self.update_cb16(cb)?;
        self.ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
        self.ctx.Draw(3, 0);
        self.ctx.PSSetShaderResources(0, Some(&[None]));
        Ok(())
    }

    /// v1.0.39：等待 swapchain 可以接受下一帧（waitable 对象 signaled = 可绘制）。
    /// 在**绘制/合成之前**调用：把 Present 节拍对齐到帧延迟释放的时刻，避免连续绘制覆盖在途帧。
    /// 返回 true=获得绘制权或未启用 waitable（回退旧行为）；false=超时（仍继续，不阻塞播放）。
    pub fn wait_frame_latency(&mut self, timeout_ms: u32) -> bool {
        let Some(h) = self.latency_wait else {
            return true;
        };
        // v1.0.41：每帧最多正式等待一次；调用方在绘制前已 wait 时，Present 不再等待第二次。
        if self.latency_acquired {
            return true;
        }
        self.latency_acquired = true;
        self.vblank.waits += 1;
        let r = unsafe { WaitForSingleObject(h, timeout_ms) };
        if r.0 == 0 {
            true
        } else {
            self.vblank.timeouts += 1;
            false
        }
    }

    /// v1.0.39：读取 DXGI 帧统计，累计相邻 Present 的 ΔPresentRefreshCount 直方图。
    /// 每次 Present 后调用；首调或模式切换返回 `DXGI_ERROR_FRAME_STATISTICS_DISJOINT`，重建基线。
    pub unsafe fn poll_frame_statistics(&mut self) {
        let mut st = DXGI_FRAME_STATISTICS::default();
        let mut rc_ok: Option<u32> = None;
        match self.swap.GetFrameStatistics(&mut st) {
            Ok(()) => {
                rc_ok = Some(st.PresentRefreshCount);
                match self.last_present_count {
                    None => {
                        self.last_present_count = Some(st.PresentCount);
                        self.last_present_refresh = st.PresentRefreshCount;
                    }
                    Some(prev_pc) => {
                        let dp = st.PresentCount.wrapping_sub(prev_pc);
                        let dr = st.PresentRefreshCount.wrapping_sub(self.last_present_refresh);
                        if dp == 1 {
                            let bucket = if (1..=7).contains(&dr) {
                                (dr - 1) as usize
                            } else {
                                7
                            };
                            self.vblank.hist[bucket] += 1;
                            self.vblank.samples += 1;
                        }
                        if dp > 0 && dp <= 4 {
                            self.last_present_count = Some(st.PresentCount);
                            self.last_present_refresh = st.PresentRefreshCount;
                        } else {
                            // Present 计数回退/长时间未更新：重新建基线，避免污染样本。
                            self.last_present_count = Some(st.PresentCount);
                            self.last_present_refresh = st.PresentRefreshCount;
                        }
                    }
                }
            }
            Err(e) if e.code() == DXGI_ERROR_FRAME_STATISTICS_DISJOINT => {
                self.vblank.disjoint += 1;
                self.last_present_count = None;
            }
            Err(_) => {
                self.vblank.errors += 1;
            }
        }
        // v1.0.91：实测合成时钟 = ΔPresentRefreshCount / Δt。
        // v1.0.91：实测合成时钟 = ΣΔPresentRefreshCount / ΣΔt（**累计平均**，不是瞬时窗口）。
        // PresentRefreshCount 由 DWM 按该 swapchain 实际参与的合成节拍递增，
        // 因此这个比值直接回答「合成时钟是 180 还是 144」，无需依赖 EnumDisplaySettings 标称值。
        // 用累计而非 0.5s 滚动窗口：PresentRefreshCount 只在 flip 时递增，瞬时窗口会被
        // 单帧抖动放大到 ±30%（实测 178~347 乱跳）；累计平均在 30s 内收敛到 ±1Hz。
        // 换屏（模式切换）时 DXGI 返回 DISJOINT，累计自动清零重来。
        match self.clock_base {
            _ if rc_ok.is_none() => {
                // 本次统计无效（DISJOINT/错误）：丢弃累计，避免把无效 Δ 当成时钟样本。
                self.clock_base = None;
                self.clock_acc_rc = 0;
                self.clock_acc_s = 0.0;
            }
            None => self.clock_base = Some((rc_ok.unwrap_or(0), std::time::Instant::now())),
            Some((base_rc, base_t)) => {
                let st_refresh = rc_ok.unwrap_or(0);
                let dt = base_t.elapsed().as_secs_f64();
                if dt >= 0.25 {
                    let dr = st_refresh.wrapping_sub(base_rc);
                    // 单窗口合理性过滤：超过 1000Hz 或低于 20Hz 的窗口视为抖动，不累计。
                    let win_hz = dr as f64 / dt;
                    if win_hz.is_finite() && win_hz >= 20.0 && win_hz <= 1000.0 {
                        self.clock_acc_rc += dr as u64;
                        self.clock_acc_s += dt;
                        let total_hz = self.clock_acc_rc as f64 / self.clock_acc_s;
                        if total_hz.is_finite() && total_hz >= 20.0 && total_hz <= 1000.0 {
                            self.vblank.clock_hz = total_hz as f32;
                            self.vblank.clock_secs = self.clock_acc_s;
                        }
                    }
                    self.clock_base = Some((st_refresh, std::time::Instant::now()));
                }
            }
        }
    }

    /// Present the freshly drawn frame.
    pub unsafe fn present(&mut self) -> Result<(), String> {
        // v1.0.41：保证每次 Present 前只 acquire 一次 waitable 帧延迟对象；
        // 调用方（pump/正常播放）已 wait 时这里是幂等空操作，repaint/slide 路径也能补齐协议。
        self.wait_frame_latency(2);
        let hr = self.swap.Present(1, DXGI_PRESENT(0));
        self.latency_acquired = false;
        if hr.is_err() {
            self.note_present_err("Present", hr.0);
            return Err(format!("Present: {}", hr));
        }
        self.poll_frame_statistics();
        Ok(())
    }

    /// Present without waiting for the vertical blank (`SyncInterval = 0`).
    ///
    /// NOTE (1.0.8): do NOT pass `DXGI_PRESENT_DO_NOT_WAIT` here. On a flip-model swap chain
    /// `Present(0, DO_NOT_WAIT)` returns S_OK on this driver stack but never flips the
    /// swap chain — the picture froze on the first frame while the audio clock kept running and
    /// every counter (`presented`, `pts`) kept advancing (1.0.7 regression). SyncInterval 0
    /// without the flag is the non-blocking form that actually displays.
    pub unsafe fn present_nowait(&mut self) -> Result<(), String> {
        self.wait_frame_latency(2);
        let hr = self.swap.Present(0, DXGI_PRESENT(0));
        self.latency_acquired = false;
        if hr.is_err() {
            self.note_present_err("Present(nowait)", hr.0);
            return Err(format!("Present(nowait): {}", hr));
        }
        self.poll_frame_statistics();
        Ok(())
    }

    /// Present a real decoded video frame (`SyncInterval = 0`, same call that has always
    /// displayed correctly since 1.0.4). Every real frame goes through a flip that DWM actually
    /// composites; the caller keeps the frame on screen until the next one is presented.
    pub unsafe fn present_video_frame(&mut self) -> Result<(), String> {
        self.wait_frame_latency(2);
        let hr = self.swap.Present(0, DXGI_PRESENT(0));
        self.latency_acquired = false;
        if hr.is_err() {
            self.note_present_err("Present(video)", hr.0);
            return Err(format!("Present(video): {}", hr));
        }
        self.poll_frame_statistics();
        Ok(())
    }

    /// v1.0.77（排序2·空闲功耗）：最小化/长时间空闲时调用 DXGI Trim，
    /// 释放驱动侧暂存的显存分配，降低最小化/待机时的 GPU 显存占用与功耗。
    /// 幂等、无副作用；恢复播放时驱动会按需重新分配。
    pub unsafe fn trim(&mut self) {
        if let Ok(d3) = self.device.cast::<IDXGIDevice3>() {
            d3.Trim();
        }
    }

    /// P0-B：D3D11/DXGI 设备丢失类 HRESULT 判定。
    fn is_device_lost_code(code: i32) -> bool {
        matches!(
            code as u32,
            0x887A0005 // DXGI_ERROR_DEVICE_REMOVED
                | 0x887A0006 // DXGI_ERROR_DEVICE_HUNG
                | 0x887A0007 // DXGI_ERROR_DEVICE_RESET
                | 0x887A0020 // DXGI_ERROR_DRIVER_INTERNAL_ERROR
                | 0x887A0001 // DXGI_ERROR_INVALID_CALL（部分驱动丢失后首帧会报这个）
        )
    }

    fn note_present_err(&mut self, tag: &str, c: i32) {
        if Self::is_device_lost_code(c) {
            self.device_lost = true;
            let detail = format!("{} HRESULT 0x{:08X}", tag, c as u32);
            crate::logln!("[device] lost detected: {}", detail);
            if self.device_lost_detail.is_none() {
                self.device_lost_detail = Some(detail);
            }
        } else {
            // v1.0.41：非设备丢失 Present 错误此前完全静默（吞错）；限频落盘保留黑屏排查证据。
            self.present_err_total = self.present_err_total.saturating_add(1);
            let n = self.present_err_total;
            if self.present_err_logged < 5 || n % 1000 == 0 {
                self.present_err_logged += 1;
                crate::logln!(
                    "[present] error n={} {} HRESULT 0x{:08X}",
                    n,
                    tag,
                    c as u32
                );
            }
        }
    }

    /// P0-B：轮询设备是否丢失。正常设备返回 None；丢失时返回可读的 HRESULT 原因（只记录一次）。
    pub unsafe fn check_device_lost(&mut self) -> Option<String> {
        if self.device_lost {
            return self
                .device_lost_detail
                .clone()
                .or_else(|| Some("device lost".to_string()));
        }
        match self.device.GetDeviceRemovedReason() {
            Ok(()) => None,
            Err(e) => {
                let c = e.code().0;
                self.device_lost = true;
                let detail = format!("GetDeviceRemovedReason HRESULT 0x{:08X} ({})", c as u32, e.message());
                crate::logln!("[device] lost detected: {}", detail);
                self.device_lost_detail = Some(detail.clone());
                Some(detail)
            }
        }
    }

    /// P0-B 验收用：隐藏环境变量触发同一恢复分支，不依赖真实拔卡/驱动崩溃。
    pub fn simulate_device_lost(&mut self, why: &str) {
        self.device_lost = true;
        let detail = format!("simulated: {}", why);
        crate::logln!("[device] lost detected: {}", detail);
        if self.device_lost_detail.is_none() {
            self.device_lost_detail = Some(detail);
        }
    }

    /// Blend the static UI layer + dynamic UI layer (both premultiplied-alpha full-window D2D
    /// offscreen textures) over the back buffer, one full-screen triangle draw per layer.
    /// v1.0.33: previously the static layer was re-blitted into the dynamic D2D bitmap on every
    /// compose; now D3D blends them directly, cutting per-compose D2D work.
    pub unsafe fn composite_overlay(
        &mut self,
        static_srv: &ID3D11ShaderResourceView,
        dynamic_srv: &ID3D11ShaderResourceView,
    ) -> Result<(), String> {
        let rtv = self.rtv.as_ref().ok_or("no rtv")?.clone();
        let vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: self.cw as f32,
            Height: self.ch as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        self.ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
        self.ctx.RSSetViewports(Some(&[vp]));
        self.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        self.ctx.VSSetShader(&self.vs, None);
        self.ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
        self.ctx.OMSetBlendState(&self.blend_overlay, Some(&[0.0f32; 4]), 0xffffffff);
        if let Some(ps2) = &self.ps_overlay2 {
            self.ctx.PSSetShader(ps2, None);
            self.ctx.PSSetShaderResources(0, Some(&[Some(static_srv.clone()), Some(dynamic_srv.clone())]));
            self.ctx.Draw(3, 0);
            self.ctx.PSSetShaderResources(0, Some(&[None, None]));
        } else {
            self.ctx.PSSetShader(&self.ps_overlay, None);
            self.ctx.PSSetShaderResources(0, Some(&[Some(static_srv.clone())]));
            self.ctx.Draw(3, 0);
            self.ctx.PSSetShaderResources(0, Some(&[Some(dynamic_srv.clone())]));
            self.ctx.Draw(3, 0);
            self.ctx.PSSetShaderResources(0, Some(&[None]));
        }
        self.ctx.OMSetBlendState(None, None, 0xffffffff);
        Ok(())
    }


    pub unsafe fn draw_nv12(
        &mut self,
        tex_raw: *mut c_void,
        slice: u32,
        fw: i32,
        fh: i32,
        tex_w: i32,
        tex_h: i32,
        params: &[f32; 8],
    ) -> Result<(), String> {
        self.draw_video(tex_raw, slice, fw, fh, tex_w, tex_h, params)?;
        self.present()
    }

    /// Draw one decoded NV12 D3D11 frame into the swap chain back buffer (no Present).
    pub unsafe fn draw_video(
        &mut self,
        tex_raw: *mut c_void,
        slice: u32,
        fw: i32,
        fh: i32,
        tex_w: i32,
        tex_h: i32,
        params: &[f32; 8],
    ) -> Result<(), String> {
        // 借用解码池纹理：ManuallyDrop 防止任意 `?` 早退多 Release 一次导致引用计数击穿/UAF。
        let tex: std::mem::ManuallyDrop<ID3D11Texture2D> = std::mem::ManuallyDrop::new(Interface::from_raw(tex_raw));
        let res: ID3D11Resource = tex.cast().map_err(|e| format!("cast texture: {}", e))?;

        let srv_dim = windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION(5); // D3D11_SRV_DIMENSION_TEXTURE2DARRAY
        let mut dy: D3D11_SHADER_RESOURCE_VIEW_DESC = std::mem::zeroed();
        dy.Format = DXGI_FORMAT_R8_UNORM;
        dy.ViewDimension = srv_dim;
        dy.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_SRV {
            MostDetailedMip: 0,
            MipLevels: 1,
            FirstArraySlice: slice,
            ArraySize: 1,
        };
        let mut srv_y_opt: Option<ID3D11ShaderResourceView> = None;
        if let Err(e) = self.device.CreateShaderResourceView(&res, Some(&dy), Some(&mut srv_y_opt)) {
            let mut d: D3D11_TEXTURE2D_DESC = std::mem::zeroed();
            tex.GetDesc(&mut d);
            crate::logln!("[play] SRV Y fail slice={} fw={} fh={} tw={} th={} texfmt={} arr={} w={} h={} bind=0x{:x} misc=0x{:x} usage={} mip={} err={}", slice, fw, fh, tex_w, tex_h, d.Format.0, d.ArraySize, d.Width, d.Height, d.BindFlags, d.MiscFlags, d.Usage.0, d.MipLevels, e);
            return Err(format!("SRV Y: {}", e));
        }
        let srv_y = srv_y_opt.ok_or("SRV Y null")?;

        let mut duv: D3D11_SHADER_RESOURCE_VIEW_DESC = std::mem::zeroed();
        duv.Format = DXGI_FORMAT_R8G8_UNORM;
        duv.ViewDimension = srv_dim;
        duv.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_SRV {
            MostDetailedMip: 0,
            MipLevels: 1,
            FirstArraySlice: slice,
            ArraySize: 1,
        };
        let mut srv_uv_opt: Option<ID3D11ShaderResourceView> = None;
        self.device
            .CreateShaderResourceView(&res, Some(&duv), Some(&mut srv_uv_opt))
            .map_err(|e| format!("SRV UV: {}", e))?;
        let srv_uv = srv_uv_opt.ok_or("SRV UV null")?;

        let mut cb: [f32; 12] = [0.0; 12];
        cb[..8].copy_from_slice(params);
        cb[8] = if tex_w > 0 { fw as f32 / tex_w as f32 } else { 1.0 };
        cb[9] = if tex_h > 0 { fh as f32 / tex_h as f32 } else { 1.0 };
        let cb_res: ID3D11Resource = self.cbuf.cast().map_err(|e| e.to_string())?;
        self.ctx
            .UpdateSubresource(&cb_res, 0, None, cb.as_ptr() as *const c_void, 0, 0);

        let cw = self.cw as f32;
        let ch = self.ch as f32;
        let vw = fw as f32;
        let vh = fh as f32;
        let scale = (cw / vw).min(ch / vh);
        let dw = vw * scale;
        let dh = vh * scale;
        let vp = D3D11_VIEWPORT {
            TopLeftX: (cw - dw) * 0.5,
            TopLeftY: (ch - dh) * 0.5,
            Width: dw,
            Height: dh,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        let rtv_ref = self.rtv.as_ref().ok_or("no rtv")?;
        self.ctx.OMSetRenderTargets(Some(&[Some(rtv_ref.clone())]), None);
        self.ctx.ClearRenderTargetView(rtv_ref, &[0.0, 0.0, 0.0, 1.0]);
        self.ctx.RSSetViewports(Some(&[vp]));
        self.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        self.ctx.VSSetShader(&self.vs, None);
        self.ctx.PSSetShader(&self.ps, None);
        self.ctx.PSSetShaderResources(0, Some(&[Some(srv_y), Some(srv_uv)]));
        self.ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
        self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
        self.ctx.Draw(3, 0);
        // unbind SRVs before Present
        self.ctx.PSSetShaderResources(0, Some(&[None, None]));
        Ok(())
    }

    /// Stage 1: per-frame HDR metadata consumed by the P010 shader.
    /// mode: 0 SDR, 1 PQ (ST.2084), 2 HLG; wide: BT.2020 gamut; full: full-range 10-bit.
    /// Acceptance helper: copy the current swap-chain backbuffer (BGRA) to a staging texture and
/// write it as an 8-bit RGB PNG. Call after draw_stage()/overlay and before Present().
pub unsafe fn capture_backbuffer_rgb(&mut self) -> Result<(u32, u32, Vec<u8>), String> {
        let back: ID3D11Texture2D = self.swap.GetBuffer(0).map_err(|e| format!("GetBuffer: {}", e))?;
        let mut d: D3D11_TEXTURE2D_DESC = std::mem::zeroed();
        back.GetDesc(&mut d);
        let sd = D3D11_TEXTURE2D_DESC {
            Width: d.Width,
            Height: d.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: d.Format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut st_opt: Option<ID3D11Texture2D> = None;
        self.device
            .CreateTexture2D(&sd, None, Some(&mut st_opt))
            .map_err(|e| format!("staging tex: {}", e))?;
        let st = st_opt.ok_or("staging tex null")?;
        let src_res: ID3D11Resource = back.cast().map_err(|e| e.to_string())?;
        let dst_res: ID3D11Resource = st.cast().map_err(|e| e.to_string())?;
        self.ctx.CopyResource(&dst_res, &src_res);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        self.ctx
            .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("Map staging: {}", e))?;
        let w = d.Width as usize;
        let h = d.Height as usize;
        let row_bytes = mapped.RowPitch as usize;
        let base = mapped.pData as *const u8;
        let mut rgb = vec![0u8; w * h * 3];
        let bgra = d.Format == DXGI_FORMAT_B8G8R8A8_UNORM;
        for y in 0..h {
            let row = std::slice::from_raw_parts(base.add(y * row_bytes), w * 4);
            for x in 0..w {
                let (r, g, b) = if bgra {
                    (row[x * 4 + 2], row[x * 4 + 1], row[x * 4])
                } else {
                    (row[x * 4], row[x * 4 + 1], row[x * 4 + 2])
                };
                let o = (y * w + x) * 3;
                rgb[o] = r;
                rgb[o + 1] = g;
                rgb[o + 2] = b;
            }
        }
        self.ctx.Unmap(&dst_res, 0);
        Ok((d.Width, d.Height, rgb))
    }


    pub fn set_hdr_meta(&mut self, mode: f32, wide: f32, full: f32) {
        self.hdr_meta = [mode, wide, full, 0.0];
    }

    unsafe fn write_cbuf(&self, full: &[f32; 64]) -> Result<(), String> {
        let cb_res: ID3D11Resource = self.cbuf.cast().map_err(|e| e.to_string())?;
        self.ctx
            .UpdateSubresource(&cb_res, 0, None, full.as_ptr() as *const c_void, 0, 0);
        Ok(())
    }

    /// cbuf 实际 ByteWidth=256（64 float）：每次都以完整 256B 零填充数组上传，避免越界读。
    unsafe fn update_cb(&self, cb: [f32; 12]) -> Result<(), String> {
        let mut full = [0.0f32; 64];
        full[..12].copy_from_slice(&cb);
        self.write_cbuf(&full)
    }

    unsafe fn update_cb16(&self, cb: [f32; 16]) -> Result<(), String> {
        let mut full = [0.0f32; 64];
        full[..16].copy_from_slice(&cb);
        self.write_cbuf(&full)
    }

    unsafe fn update_cb32(&self, cb: [f32; 32]) -> Result<(), String> {
        let mut full = [0.0f32; 64];
        full[..32].copy_from_slice(&cb);
        self.write_cbuf(&full)
    }

    /// RGBA 合成帧送显缩放的 cbuffer：非 FSR 与旧 blit/bicubic 布局一致（12 float），
    /// FSR 时追加 con0..3 + rect（与 fsr_easu_rgba.hlsl 的 FsrCB 布局一致）。
    unsafe fn update_rgba_scale_cb(
        &self,
        fsr_up: bool,
        fw: i32,
        fh: i32,
        out_w: f32,
        out_h: f32,
    ) -> Result<(), String> {
        if fsr_up {
            let mut cb = [0.0f32; 32];
            cb[0] = 1.0;
            cb[1] = if fw > 0 { 1.0 / fw as f32 } else { 0.0 };
            cb[2] = if fh > 0 { 1.0 / fh as f32 } else { 0.0 };
            let con = fsr_easu_con(
                fw as f32, fh as f32, fw as f32, fh as f32,
                out_w.max(1.0), out_h.max(1.0),
            );
            for i in 0..16 {
                cb[12 + i] = f32::from_bits(con[i]);
            }
            cb[28] = 0.0;
            cb[29] = 0.0;
            cb[30] = out_w.max(1.0);
            cb[31] = out_h.max(1.0);
            self.update_cb32(cb)
        } else {
            let mut cb = [0.0f32; 12];
            cb[0] = 1.0;
            cb[1] = if fw > 0 { 1.0 / fw as f32 } else { 0.0 };
            cb[2] = if fh > 0 { 1.0 / fh as f32 } else { 0.0 };
            self.update_cb(cb)
        }
    }

    unsafe fn make_nv12_views(
        &self,
        tex_raw: *mut c_void,
        slice: u32,
        fw: i32,
        fh: i32,
        tex_w: i32,
        tex_h: i32,
    ) -> Result<Nv12Views, String> {
        // 借用解码池纹理：ManuallyDrop 防止任意 `?` 早退多 Release 一次导致引用计数击穿/UAF。
        let tex: std::mem::ManuallyDrop<ID3D11Texture2D> = std::mem::ManuallyDrop::new(Interface::from_raw(tex_raw));
        let res: ID3D11Resource = tex.cast().map_err(|e| format!("cast texture: {}", e))?;
        let mut td: D3D11_TEXTURE2D_DESC = std::mem::zeroed();
        tex.GetDesc(&mut td);
        let is_p010 = td.Format == DXGI_FORMAT_P010;
        let desc_w = td.Width as i32;
        let desc_h = td.Height as i32;
        if slice != u32::MAX && (desc_w != tex_w || desc_h != tex_h) {
            static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<(i32, i32, i32, i32)>>> = std::sync::OnceLock::new();
            let mut g = SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new())).lock().unwrap_or_else(|e| e.into_inner());
            if g.len() < 32 && g.insert((desc_w, desc_h, tex_w, tex_h)) {
                crate::logln!("[play] texdesc-mismatch desc={}x{} fmt={} arr={} slice={} fw={} fh={} cbtex={}x{}", desc_w, desc_h, td.Format.0, td.ArraySize, slice, fw, fh, tex_w, tex_h);
            }
        }
        // slice == u32::MAX means a standalone 2D snapshot texture (not a pool array slice).
        let mut dy: D3D11_SHADER_RESOURCE_VIEW_DESC = std::mem::zeroed();
        dy.Format = if is_p010 { DXGI_FORMAT_R16_UNORM } else { DXGI_FORMAT_R8_UNORM };
        if slice == u32::MAX {
            dy.ViewDimension = windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION(4);
            dy.Anonymous.Texture2D = D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 };
        } else {
            dy.ViewDimension = windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION(5);
            dy.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
                FirstArraySlice: slice,
                ArraySize: 1,
            };
        }
        let mut srv_y_opt: Option<ID3D11ShaderResourceView> = None;
        if let Err(e) = self.device.CreateShaderResourceView(&res, Some(&dy), Some(&mut srv_y_opt)) {
            let mut d: D3D11_TEXTURE2D_DESC = std::mem::zeroed();
            tex.GetDesc(&mut d);
            crate::logln!("[play] SRV Y fail slice={} fw={} fh={} tw={} th={} texfmt={} arr={} w={} h={} bind=0x{:x} misc=0x{:x} usage={} mip={} err={}", slice, fw, fh, tex_w, tex_h, d.Format.0, d.ArraySize, d.Width, d.Height, d.BindFlags, d.MiscFlags, d.Usage.0, d.MipLevels, e);
            return Err(format!("SRV Y: {}", e));
        }
        let srv_y = srv_y_opt.ok_or("SRV Y null")?;

        let mut duv: D3D11_SHADER_RESOURCE_VIEW_DESC = std::mem::zeroed();
        duv.Format = if is_p010 { DXGI_FORMAT_R16G16_UNORM } else { DXGI_FORMAT_R8G8_UNORM };
        if slice == u32::MAX {
            duv.ViewDimension = windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION(4);
            duv.Anonymous.Texture2D = D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 };
        } else {
            duv.ViewDimension = windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION(5);
            duv.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
                FirstArraySlice: slice,
                ArraySize: 1,
            };
        }
        let mut srv_uv_opt: Option<ID3D11ShaderResourceView> = None;
        self.device
            .CreateShaderResourceView(&res, Some(&duv), Some(&mut srv_uv_opt))
            .map_err(|e| format!("SRV UV: {}", e))?;
        let srv_uv = srv_uv_opt.ok_or("SRV UV null")?;
        Ok(Nv12Views { srv_y, srv_uv, is_p010, tw: desc_w, th: desc_h })
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn bind_nv12_views(
        &mut self,
        v: &Nv12Views,
        fw: i32,
        fh: i32,
        tex_w: i32,
        tex_h: i32,
        params: &[f32; 8],
        fsr_up: bool,
        out_w: f32,
        out_h: f32,
    ) -> Result<(), String> {
        let is_p010 = v.is_p010;
        let srv_y = v.srv_y.clone();
        let srv_uv = v.srv_uv.clone();
        let tex_w = if v.tw > 0 { v.tw } else { tex_w };
        let tex_h = if v.th > 0 { v.th } else { tex_h };
        let use_fsr = fsr_up && !is_p010 && self.fsr_easu && self.scale_bicubic;
        if use_fsr {
            // FSR1 EASU：前 12 float 与 nv12 shader 相同，其后 con0..3（16 float）+ rect（4 float）。
            let mut cb: [f32; 32] = [0.0; 32];
            cb[..8].copy_from_slice(params);
            cb[8] = if tex_w > 0 { fw as f32 / tex_w as f32 } else { 1.0 };
            cb[9] = if tex_h > 0 { fh as f32 / tex_h as f32 } else { 1.0 };
            cb[10] = if tex_w > 0 { 1.0 / tex_w as f32 } else { 0.0 };
            cb[11] = if tex_h > 0 { 1.0 / tex_h as f32 } else { 0.0 };
            let con = fsr_easu_con(
                fw as f32, fh as f32, tex_w as f32, tex_h as f32,
                out_w.max(1.0), out_h.max(1.0),
            );
            for i in 0..16 {
                cb[12 + i] = f32::from_bits(con[i]);
            }
            cb[28] = 0.0;
            cb[29] = 0.0;
            cb[30] = out_w.max(1.0);
            cb[31] = out_h.max(1.0);
            self.update_cb32(cb)?;
        } else {
            let mut cb: [f32; 16] = [0.0; 16];
            cb[..8].copy_from_slice(params);
            cb[8] = if tex_w > 0 { fw as f32 / tex_w as f32 } else { 1.0 };
            cb[9] = if tex_h > 0 { fh as f32 / tex_h as f32 } else { 1.0 };
            // P1-1: one source texel step for the CAS shader's 5-tap luma kernel (uvscale.zw).
            cb[10] = if tex_w > 0 { 1.0 / tex_w as f32 } else { 0.0 };
            cb[11] = if tex_h > 0 { 1.0 / tex_h as f32 } else { 0.0 };
            // Stage 1: P010 path reads hdr.xyz (mode, wide gamut, full range).
            cb[12..16].copy_from_slice(&self.hdr_meta);
            self.update_cb16(cb)?;
        }
        self.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        self.ctx.VSSetShader(&self.vs, None);
        let ps = if is_p010 {
            &self.ps_p010
        } else if use_fsr {
            &self.ps_fsr_nv12
        } else if self.scale_bicubic {
            &self.ps_nv12_bicubic
        } else {
            &self.ps
        };
        self.ctx.PSSetShader(ps, None);
        self.ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
        self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
        self.ctx.PSSetShaderResources(0, Some(&[Some(srv_y), Some(srv_uv)]));
        Ok(())
    }

    unsafe fn ensure_bg(&mut self, stage_w: f32, stage_h: f32) -> Result<(), String> {
        let nw = 256u32;
        let nh = if stage_w > 1.0 && stage_h > 1.0 {
            ((256.0 * stage_h / stage_w).round() as u32).clamp(64, 256)
        } else {
            144
        };
        if self.bg_w == nw && self.bg_h == nh && self.bg_a_tex.is_some() && self.bg_b_tex.is_some() {
            return Ok(());
        }
        // unbind before releasing the old views
        self.ctx.PSSetShaderResources(0, Some(&[None, None]));
        self.ctx.OMSetRenderTargets(Some(&[None]), None);
        self.bg_a_srv = None;
        self.bg_a_rtv = None;
        self.bg_a_tex = None;
        self.bg_b_srv = None;
        self.bg_b_rtv = None;
        self.bg_b_tex = None;
        self.bg_w = 0;
        self.bg_h = 0;

        let desc = D3D11_TEXTURE2D_DESC {
            Width: nw,
            Height: nh,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let make = |device: &ID3D11Device| -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView, ID3D11RenderTargetView), String> {
            let mut t_opt: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut t_opt))
                .map_err(|e| format!("CreateTexture2D(bg): {}", e))?;
            let t = t_opt.ok_or("CreateTexture2D(bg) null")?;
            let res: ID3D11Resource = t.cast().map_err(|e| format!("cast bg res: {}", e))?;
            let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
            device
                .CreateShaderResourceView(&res, None, Some(&mut srv_opt))
                .map_err(|e| format!("CreateShaderResourceView(bg): {}", e))?;
            let srv = srv_opt.ok_or("bg srv null")?;
            let mut rtv_opt: Option<ID3D11RenderTargetView> = None;
            device
                .CreateRenderTargetView(&res, None, Some(&mut rtv_opt))
                .map_err(|e| format!("CreateRenderTargetView(bg): {}", e))?;
            let rtv = rtv_opt.ok_or("bg rtv null")?;
            Ok((t, srv, rtv))
        };
        let (ta, sa, ra) = make(&self.device)?;
        let (tb, sb, rb) = make(&self.device)?;
        self.bg_a_tex = Some(ta);
        self.bg_a_srv = Some(sa);
        self.bg_a_rtv = Some(ra);
        self.bg_b_tex = Some(tb);
        self.bg_b_srv = Some(sb);
        self.bg_b_rtv = Some(rb);
        self.bg_w = nw;
        self.bg_h = nh;
        self.bg_valid = false;
        Ok(())
    }

    /// Force next draw to refresh the blurred ambient background (call on scene switch / seek).
    pub fn invalidate_bg(&mut self) {
        self.bg_valid = false;
    }

    /// Draw one decoded NV12 frame into the video stage with Douyin-PC-aligned blurred fill:
    /// low-res (256px wide) non-uniform stretch pass -> 2x separable blur (~0.0566*stage_h sigma)
    /// -> darken x0.77 + 4-edge vignette over the stage, then the sharp frame aspect-fit on top.
    /// The backdrop is frozen from the first frame of each clip (rebuilt only via invalidate_bg).
    /// Does not Present (UI overlay draws next).
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn draw_stage(
        &mut self,
        tex_raw: *mut c_void,
        slice: u32,
        fw: i32,
        fh: i32,
        tex_w: i32,
        tex_h: i32,
        params: &[f32; 8],
        sx: f32,
        sy: f32,
        sw: f32,
        sh: f32,
        rail_safe: f32,
        blur: bool,
        crop_9_16: bool,
    ) -> Result<(), String> {
        self.draw_stage_ex(tex_raw, slice, fw, fh, tex_w, tex_h, params, sx, sy, sw, sh, rail_safe, blur, true, crop_9_16)
    }

    #[allow(clippy::too_many_arguments)]
    pub unsafe fn draw_stage_ex(
        &mut self,
        tex_raw: *mut c_void,
        slice: u32,
        fw: i32,
        fh: i32,
        tex_w: i32,
        tex_h: i32,
        params: &[f32; 8],
        sx: f32,
        sy: f32,
        sw: f32,
        sh: f32,
        rail_safe: f32,
        blur: bool,
        clear: bool,
        crop_9_16: bool,
    ) -> Result<(), String> {
        // 切视频交叉淡化：仅本次调用的 alpha（take 掉，避免残留到下一次绘制）。
        let fade = self.stage_fade.take().map(|a| a.clamp(0.0, 1.0)).filter(|a| *a < 0.999);
        if sw <= 2.0 || sh <= 2.0 || fw <= 0 || fh <= 0 {
            return Ok(());
        }
        // 进入时先归零混合状态：背景 A/B 纹理的构建（拉伸/模糊）绝不能带混合。
        self.ctx.OMSetBlendState(None, None, 0xffffffff);
        let rtv = self.rtv.as_ref().ok_or("no rtv")?.clone();
        self.ctx.PSSetShaderResources(0, Some(&[None, None]));

        let vw = fw as f32;
        let vh = fh as f32;
        let (fg_x, fg_y, fg_w, fg_h, fg_vp, use_scissor, scale);
        if crop_9_16 {
            // P1-2：直播预览——舞台内居中 9:16 竖屏裁切（cover 取源画面中心），两侧保留模糊背景。
            let mut tw = sh * 9.0 / 16.0;
            let mut th = sh;
            if tw > sw {
                tw = sw;
                th = sw * 16.0 / 9.0;
            }
            let tx = sx + (sw - tw) * 0.5;
            let ty = sy + (sh - th) * 0.5;
            let cov = (tw / vw).max(th / vh);
            let ovw = vw * cov;
            let ovh = vh * cov;
            let vx = tx + (tw - ovw) * 0.5;
            let vy = ty + (th - ovh) * 0.5;
            fg_x = tx;
            fg_y = ty;
            fg_w = tw;
            fg_h = th;
            fg_vp = D3D11_VIEWPORT { TopLeftX: vx, TopLeftY: vy, Width: ovw, Height: ovh, MinDepth: 0.0, MaxDepth: 1.0 };
            use_scissor = true;
            scale = cov;
        } else {
            let (rx, ry, rw, rh) = stage_fit_rect(fw, fh, sx, sy, sw, sh, rail_safe);
            fg_x = rx;
            fg_y = ry;
            fg_w = rw;
            fg_h = rh;
            fg_vp = D3D11_VIEWPORT { TopLeftX: fg_x, TopLeftY: fg_y, Width: fg_w, Height: fg_h, MinDepth: 0.0, MaxDepth: 1.0 };
            use_scissor = false;
            scale = (rw / vw).min(rh / vh);
        }
        let cas_active = cas_effective_for_scale(fw, fh, scale, self.cas_level);
        self.note_cas(cas_active, fw, fh, scale);
        // FSR1 EASU：仅放大场景替换 bicubic luma 缩放（下采样/1:1 保持原路径）。
        let fsr_up = fsr_easu_active(self.fsr_easu, self.scale_bicubic, scale);
        self.note_fsr(fw, fh, scale, tex_raw_is_p010(tex_raw));

        let nv12 = self.make_nv12_views(tex_raw, slice, fw, fh, tex_w, tex_h)?;
        if blur {
            self.ensure_bg(sw, sh)?;
            let a_srv = self.bg_a_srv.as_ref().unwrap().clone();
            if !self.bg_valid {
            let bw = self.bg_w;
            let bh = self.bg_h;
            let a_rtv = self.bg_a_rtv.as_ref().unwrap().clone();
            let b_rtv = self.bg_b_rtv.as_ref().unwrap().clone();
            let b_srv = self.bg_b_srv.as_ref().unwrap().clone();

            // 1) 全幅非等比拉伸：源画面铺满整张 bg 纹理（对齐抖音 PC 竖屏实测：画面横向拉宽，
            //    两侧背景保留整幅画面自上而下的内容，不再等比 cover 放大裁切中心）
            self.ctx.OMSetRenderTargets(Some(&[Some(a_rtv.clone())]), None);
            self.ctx.ClearRenderTargetView(&a_rtv, &[0.0, 0.0, 0.0, 1.0]);
            let full_vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: bw as f32,
                Height: bh as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.ctx.RSSetViewports(Some(&[full_vp]));
            // Background is blurred/darkened: never sharpen it.
            self.bind_nv12_views(&nv12, fw, fh, tex_w, tex_h, params, false, 0.0, 0.0)?;
            self.ctx.Draw(3, 0);
            self.ctx.PSSetShaderResources(0, Some(&[None, None]));

            // 2) 两轮 9-tap 分离模糊：A -> B (horizontal), B -> A (vertical)。
            //    目标总 sigma ≈ 0.0566 × 舞台高（逐帧实测抖音 PC 竖屏背景）；bg 纹理高 bh 对应
            //    舞台高，sigma_tex = 0.0566 * bh。单轮 kernel 固有 sigma≈2.534 texel，两轮叠加 ×√2，
            //    故每轮步长倍率 k = sigma_tex / (2.534 * √2)（乘在 1/bw、1/bh 上）。
            let post_vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: bw as f32,
                Height: bh as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            let blur_k = (0.0566 * bh as f32) / (2.534 * std::f32::consts::SQRT_2);
            self.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.ctx.VSSetShader(&self.vs, None);
            self.ctx.PSSetShader(&self.ps_blur, None);
            self.ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));

            for _ in 0..2 {
                // horizontal A->B
                self.ctx.OMSetRenderTargets(Some(&[Some(b_rtv.clone())]), None);
                self.ctx.RSSetViewports(Some(&[post_vp]));
                let mut cb = [0.0f32; 12];
                cb[0] = blur_k / bw as f32;
                self.update_cb(cb)?;
                self.ctx.PSSetShaderResources(0, Some(&[Some(a_srv.clone())]));
                self.ctx.Draw(3, 0);
                self.ctx.PSSetShaderResources(0, Some(&[None]));

                // vertical B->A
                self.ctx.OMSetRenderTargets(Some(&[Some(a_rtv.clone())]), None);
                self.ctx.RSSetViewports(Some(&[post_vp]));
                let mut cb2 = [0.0f32; 12];
                cb2[1] = blur_k / bh as f32;
                self.update_cb(cb2)?;
                self.ctx.PSSetShaderResources(0, Some(&[Some(b_srv.clone())]));
                self.ctx.Draw(3, 0);
                self.ctx.PSSetShaderResources(0, Some(&[None]));
            }

            self.bg_valid = true;
            }

            // 3) stage background: blurred stretched backdrop, darkened x0.77 + 4-edge vignette
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            if clear {
                self.ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
            // 交叉淡化：背景与前景都按 fade 叠在旧舞台之上（clear=false 时旧画面作底）。
            if let Some(a) = fade {
                self.ctx.OMSetBlendState(Some(&self.blend_fade), Some(&[a, a, a, a]), 0xffffffff);
            }
            let bg_vp = D3D11_VIEWPORT { TopLeftX: sx, TopLeftY: sy, Width: sw, Height: sh, MinDepth: 0.0, MaxDepth: 1.0 };
            self.ctx.RSSetViewports(Some(&[bg_vp]));
            self.ctx.PSSetShader(&self.ps_bg, None);
            let mut cb3 = [0.0f32; 12];
            cb3[0] = 0.77;
            cb3[1] = sw;
            cb3[2] = sh;
            cb3[3] = 0.157 * sh;
            self.update_cb(cb3)?;
            self.ctx.PSSetShaderResources(0, Some(&[Some(a_srv)]));
            self.ctx.Draw(3, 0);
            self.ctx.PSSetShaderResources(0, Some(&[None]));
        } else {
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            if clear {
                self.ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
            }
        }

        // 4) sharp foreground frame (aspect fit); AMD CAS runs afterwards on the final output rect.
        self.ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
        self.ctx.RSSetViewports(Some(&[fg_vp]));
        if use_scissor {
            let sc_rect = RECT {
                left: fg_x.floor() as i32,
                top: fg_y.floor() as i32,
                right: (fg_x + fg_w).ceil() as i32,
                bottom: (fg_y + fg_h).ceil() as i32,
            };
            self.ctx.RSSetScissorRects(Some(&[sc_rect]));
            self.ctx.RSSetState(Some(&self.raster_scissor));
        }
        self.bind_nv12_views(&nv12, fw, fh, tex_w, tex_h, params, fsr_up, fg_vp.Width, fg_vp.Height)?;
        self.ctx.Draw(3, 0);
        self.ctx.PSSetShaderResources(0, Some(&[None, None]));
        if use_scissor {
            self.ctx.RSSetState(None);
        }
        // 淡化混合只覆盖背景+前景两笔；deband/CAS 读回的是已合成的 backbuffer，不透明处理。
        if fade.is_some() {
            self.ctx.OMSetBlendState(None, None, 0xffffffff);
        }
        // v1.0.79：deband 先于 CAS（独立于 cas_active）。
        self.apply_deband(fg_x, fg_y, fg_w, fg_h)?;
        if cas_active {
            self.apply_cas(fg_x, fg_y, fg_w, fg_h)?;
        }
        Ok(())
    }

    /// 多屏 pane：把一帧 NV12/P010 画进任意物理像素矩形，不整屏清屏、无模糊底、无 deband/CAS/FSR。
    /// `fit`: 0=contain（等比留边居中） 1=cover（铺满裁切） 2=fill（拉伸铺满）。
    /// 调用方负责在画所有 pane 前 clear_black；本函数只改 viewport（cover 时加 scissor）并在结束时恢复。
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn draw_pane_video(
        &mut self,
        tex_raw: *mut c_void,
        slice: u32,
        fw: i32,
        fh: i32,
        tex_w: i32,
        tex_h: i32,
        params: &[f32; 8],
        rx: f32,
        ry: f32,
        rw: f32,
        rh: f32,
        fit: u8,
    ) -> Result<(), String> {
        if rw <= 2.0 || rh <= 2.0 || fw <= 0 || fh <= 0 {
            return Ok(());
        }
        self.ctx.OMSetBlendState(None, None, 0xffffffff);
        let rtv = self.rtv.as_ref().ok_or("no rtv")?.clone();
        self.ctx.PSSetShaderResources(0, Some(&[None, None]));
        let vw = fw as f32;
        let vh = fh as f32;
        let (vp, scissor): (D3D11_VIEWPORT, Option<RECT>) = match fit {
            1 => {
                let cov = (rw / vw).max(rh / vh);
                let ovw = vw * cov;
                let ovh = vh * cov;
                (
                    D3D11_VIEWPORT {
                        TopLeftX: rx + (rw - ovw) * 0.5,
                        TopLeftY: ry + (rh - ovh) * 0.5,
                        Width: ovw,
                        Height: ovh,
                        MinDepth: 0.0,
                        MaxDepth: 1.0,
                    },
                    Some(RECT {
                        left: rx.floor() as i32,
                        top: ry.floor() as i32,
                        right: (rx + rw).ceil() as i32,
                        bottom: (ry + rh).ceil() as i32,
                    }),
                )
            }
            2 => (
                D3D11_VIEWPORT { TopLeftX: rx, TopLeftY: ry, Width: rw, Height: rh, MinDepth: 0.0, MaxDepth: 1.0 },
                None,
            ),
            _ => {
                let sc = (rw / vw).min(rh / vh);
                let dw = vw * sc;
                let dh = vh * sc;
                (
                    D3D11_VIEWPORT {
                        TopLeftX: rx + (rw - dw) * 0.5,
                        TopLeftY: ry + (rh - dh) * 0.5,
                        Width: dw,
                        Height: dh,
                        MinDepth: 0.0,
                        MaxDepth: 1.0,
                    },
                    None,
                )
            }
        };
        let nv12 = self.make_nv12_views(tex_raw, slice, fw, fh, tex_w, tex_h)?;
        self.ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
        self.ctx.RSSetViewports(Some(&[vp]));
        if let Some(sc) = scissor {
            self.ctx.RSSetScissorRects(Some(&[sc]));
            self.ctx.RSSetState(Some(&self.raster_scissor));
        }
        self.bind_nv12_views(&nv12, fw, fh, tex_w, tex_h, params, false, 0.0, 0.0)?;
        self.ctx.Draw(3, 0);
        self.ctx.PSSetShaderResources(0, Some(&[None, None]));
        if scissor.is_some() {
            self.ctx.RSSetState(None);
        }
        // 恢复整屏 viewport，避免影响随后的 D2D/合成步骤（它们自带 viewport，但保持不变量）。
        Ok(())
    }
}

// ---------------------------------------------------------------- 插帧（interp）集成
impl Renderer {
    /// 懒创建插帧管线。`enabled == false` 时完全不分配任何资源（关闭状态零开销）。
    pub unsafe fn interp_ensure(
        &mut self,
        full_w: u32,
        full_h: u32,
        flow_scale: f32,
    ) -> Result<(), String> {
        if self.interp.is_none() {
            let s = crate::interp::Interp::new(&self.device, full_w, full_h, flow_scale)?;
            crate::logln!(
                "[interp] created {}x{} flow={}x{} scale={:.2}",
                full_w, full_h, s.flow_w, s.flow_h, flow_scale
            );
            self.interp = Some(s);
            if self.gpu_timer.is_none() {
                match GpuTimer::new(&self.device) {
                    Ok(g) => {
                        crate::logln!("[gputimer] created");
                        self.gpu_timer = Some(g);
                    }
                    Err(e) => crate::logln!("[gputimer] create failed: {}", e),
                }
            }
            if let Some(g) = self.gpu_timer.as_mut() {
                g.reset_recent();
            }
            return Ok(());
        }
        let s = self.interp.as_mut().unwrap();
        s.alloc(&self.device, full_w, full_h, flow_scale)?;
        Ok(())
    }

    /// 丢弃插帧状态（seek / 切视频 / 分辨率变化 / 关闭插帧）。
    pub fn interp_reset(&mut self) {
        if let Some(s) = self.interp.as_mut() {
            s.ready = false;
            s.reset_jitter(&self.ctx);
        }
        if let Some(g) = self.gpu_timer.as_mut() {
            g.reset_recent();
        }
    }


    /// 1.0.62：双向流遮挡平滑开关（关闭回退 v1.0.60 硬回退路径）。
    pub fn set_interp_occlusion(&mut self, on: bool) {
        if let Some(s) = self.interp.as_mut() {
            s.set_occlusion_enabled(on);
        }
    }

    /// 真实帧推进后交换 A/B：B 变成新的 A，省掉一次 NV12->RGBA 转换。
    pub fn interp_swap_pair(&mut self) {
        if let Some(s) = self.interp.as_mut() {
            s.swap();
        }
    }

    /// 上传一帧 NV12 到插帧管线的 slot（0=A 1=B）。
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn interp_upload(
        &mut self,
        slot: usize,
        tex_raw: *mut c_void,
        slice: u32,
        fw: i32,
        fh: i32,
        tex_w: i32,
        tex_h: i32,
        params: &[f32; 8],
    ) -> Result<(), String> {
        let device = self.device.clone();
        let ctx = self.ctx.clone();
        let s = self.interp.as_mut().ok_or("interp not created")?;
        s.upload(&device, &ctx, slot, tex_raw, slice, fw, fh, tex_w, tex_h, params)
    }

    /// v1.1.1：切镜分数 + 光流可靠性分母（同一次 GPU 扫描读回）。
    pub unsafe fn interp_cut_stats(&mut self) -> Result<crate::interp::CutStat, String> {
        let device = self.device.clone();
        let ctx = self.ctx.clone();
        let s = self.interp.as_mut().ok_or("interp not created")?;
        s.cut_stats(&device, &ctx)
    }

    /// 重算双向光流（每对真实帧一次）。
    pub unsafe fn interp_solve(&mut self, radius: i32, first_pair: bool) -> Result<(), String> {
        let t0 = std::time::Instant::now();
        let ctx = self.ctx.clone();
        if let Some(g) = self.gpu_timer.as_mut() {
            g.begin(&ctx);
        }
        let s = self.interp.as_mut().ok_or("interp not created")?;
        s.solve_flow(&ctx, radius, first_pair)?;
        s.last_ms = t0.elapsed().as_secs_f32() * 1000.0;
        if let Some(g) = self.gpu_timer.as_mut() {
            g.end(&ctx);
        }
        Ok(())
    }


    /// P0-A：预算判定专用的 GPU 耗时——最近 8 个样本的中位数；样本不足 5 个
    /// （刚创建/切档/seek 后的驱动编译与时钟爬升暖机期）返回 None，不参与降档判定。
    pub fn interp_gpu_budget_ms(&self) -> Option<f32> {
        self.gpu_timer.as_ref().and_then(|g| {
            if g.recent_n >= 5 {
                Some(g.recent_ms())
            } else {
                None
            }
        })
    }

    /// 插帧 GPU 耗时平均值（自会话开始）。
    pub fn interp_gpu_avg_ms(&self) -> f32 {
        self.gpu_timer
            .as_ref()
            .map(|g| if g.n > 0 { (g.sum_ms / g.n as f64) as f32 } else { 0.0 })
            .unwrap_or(0.0)
    }

    /// v1.0.39：端点时隙直接取 A/B 纹理（省一次光流合成）。
    pub fn interp_anchor_srv(&self, t: f32) -> Option<ID3D11ShaderResourceView> {
        self.interp.as_ref().and_then(|s| s.anchor_srv(t))
    }

    /// 合成 t 时刻的中间帧；返回该帧的 SRV。
    pub unsafe fn interp_synthesize(
        &mut self,
        t: f32,
        flow_scale: f32,
        max_flow_px: f32,
    ) -> Result<ID3D11ShaderResourceView, String> {
        let ctx = self.ctx.clone();
        let s = self.interp.as_mut().ok_or("interp not created")?;
        let scale_px = if flow_scale > 0.0 { 1.0 / flow_scale } else { 1.0 };
        s.synthesize(&ctx, t, scale_px, max_flow_px)
    }

    /// v1.1.3：非阻塞读取当前对刚计算的缩略帧差（无 1 对滞后）。
    pub unsafe fn interp_poll_current_diff(&mut self) -> Option<f32> {
        let ctx = self.ctx.clone();
        self.interp.as_mut().and_then(|s| s.poll_current_diff(&ctx))
    }

    /// 播放路径：每满 1 秒读回一次抖动窗口统计。
    pub unsafe fn interp_poll_jitter(
        &mut self,
    ) -> Result<Option<crate::interp::JitterSample>, String> {
        let s = self.interp.as_mut().ok_or("interp not created")?;
        s.poll_jitter(&self.ctx)
    }


    /// 把一张全分辨率 RGBA 纹理当作视频帧画进舞台（与 draw_stage 相同的几何/背景处理）。
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn draw_stage_rgba(
        &mut self,
        srv: &ID3D11ShaderResourceView,
        sx: f32,
        sy: f32,
        sw: f32,
        sh: f32,
        fw: i32,
        fh: i32,
        rail_safe: f32,
        crop_9_16: bool,
    ) -> Result<(), String> {
        // 切视频交叉淡化：仅本次调用的 alpha（take 掉，避免残留到下一次绘制）。
        let fade = self.stage_fade.take().map(|a| a.clamp(0.0, 1.0)).filter(|a| *a < 0.999);
        if sw <= 2.0 || sh <= 2.0 || fw <= 0 || fh <= 0 {
            return Ok(());
        }
        // 进入时先归零混合状态：背景 A/B 纹理的构建（拉伸/模糊）绝不能带混合。
        self.ctx.OMSetBlendState(None, None, 0xffffffff);
        let rtv = self.rtv.as_ref().ok_or("no rtv")?.clone();
        self.ctx.PSSetShaderResources(0, Some(&[None, None]));
        let vw = fw as f32;
        let vh = fh as f32;
        let (fg_x, fg_y, fg_w, fg_h, fg_vp, use_scissor, scale);
        if crop_9_16 {
            let mut tw = sh * 9.0 / 16.0;
            let mut th = sh;
            if tw > sw {
                tw = sw;
                th = sw * 16.0 / 9.0;
            }
            let tx = sx + (sw - tw) * 0.5;
            let ty = sy + (sh - th) * 0.5;
            let cov = (tw / vw).max(th / vh);
            let ovw = vw * cov;
            let ovh = vh * cov;
            let vx = tx + (tw - ovw) * 0.5;
            let vy = ty + (th - ovh) * 0.5;
            fg_x = tx;
            fg_y = ty;
            fg_w = tw;
            fg_h = th;
            fg_vp = D3D11_VIEWPORT { TopLeftX: vx, TopLeftY: vy, Width: ovw, Height: ovh, MinDepth: 0.0, MaxDepth: 1.0 };
            use_scissor = true;
            scale = cov;
        } else {
            let (rx, ry, rw, rh) = stage_fit_rect(fw, fh, sx, sy, sw, sh, rail_safe);
            fg_x = rx;
            fg_y = ry;
            fg_w = rw;
            fg_h = rh;
            fg_vp = D3D11_VIEWPORT { TopLeftX: fg_x, TopLeftY: fg_y, Width: fg_w, Height: fg_h, MinDepth: 0.0, MaxDepth: 1.0 };
            use_scissor = false;
            scale = (rw / vw).min(rh / vh);
        }
        let cas_active = cas_effective_for_scale(fw, fh, scale, self.cas_level);
        self.note_cas(cas_active, fw, fh, scale);
        // FSR1 EASU：合成帧与真实帧统一放大路径（避免真假帧清晰度交替的静态呼吸）。
        let fsr_up = fsr_easu_active(self.fsr_easu, self.scale_bicubic, scale);
        self.note_fsr(fw, fh, scale, false);

        self.ensure_bg(sw, sh)?;
        let bw = self.bg_w;
        let bh = self.bg_h;
        let a_rtv = self.bg_a_rtv.as_ref().unwrap().clone();
        let a_srv = self.bg_a_srv.as_ref().unwrap().clone();
        let b_rtv = self.bg_b_rtv.as_ref().unwrap().clone();
        let b_srv = self.bg_b_srv.as_ref().unwrap().clone();

        // 1.0.19 性能优化 + 对齐抖音 PC 竖屏：模糊背景每个视频只建一次（静态底图），
        // 由 invalidate_bg 在切视频/seek/改尺寸时失效；同一视频的多张合成帧直接复用。
        if !self.bg_valid {
            // 1) 全幅非等比拉伸（同 NV12 路径：源画面铺满整张 bg 纹理，不裁切中心）
            self.ctx.OMSetRenderTargets(Some(&[Some(a_rtv.clone())]), None);
            self.ctx.ClearRenderTargetView(&a_rtv, &[0.0, 0.0, 0.0, 1.0]);
            let full_vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: bw as f32,
                Height: bh as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.ctx.RSSetViewports(Some(&[full_vp]));
            self.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.ctx.VSSetShader(&self.vs, None);
            self.ctx.PSSetShader(&self.ps_blit, None);
            self.ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.ctx.PSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
            let mut cb = [0.0f32; 12];
            cb[0] = 1.0;
            self.update_cb(cb)?;
            self.ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
            self.ctx.Draw(3, 0);
            self.ctx.PSSetShaderResources(0, Some(&[None]));

            // 2) 两轮 9-tap 分离模糊 A -> B -> A（参数同 NV12 路径：总 sigma ≈ 0.0566 × 舞台高）
            let post_vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: bw as f32,
                Height: bh as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            let blur_k = (0.0566 * bh as f32) / (2.534 * std::f32::consts::SQRT_2);
            self.ctx.PSSetShader(&self.ps_blur, None);
            for _ in 0..2 {
                self.ctx.OMSetRenderTargets(Some(&[Some(b_rtv.clone())]), None);
                self.ctx.RSSetViewports(Some(&[post_vp]));
                let mut cb = [0.0f32; 12];
                cb[0] = blur_k / bw as f32;
                self.update_cb(cb)?;
                self.ctx.PSSetShaderResources(0, Some(&[Some(a_srv.clone())]));
                self.ctx.Draw(3, 0);
                self.ctx.PSSetShaderResources(0, Some(&[None]));

                self.ctx.OMSetRenderTargets(Some(&[Some(a_rtv.clone())]), None);
                self.ctx.RSSetViewports(Some(&[post_vp]));
                let mut cb2 = [0.0f32; 12];
                cb2[1] = blur_k / bh as f32;
                self.update_cb(cb2)?;
                self.ctx.PSSetShaderResources(0, Some(&[Some(b_srv.clone())]));
                self.ctx.Draw(3, 0);
                self.ctx.PSSetShaderResources(0, Some(&[None]));
            }
            self.bg_valid = true;
        }

        // 3) 舞台背景：模糊拉伸底图，压暗 0.77 + 四边暗角（不 clear：下面整块铺满，省一次全屏写）
        self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
        // 交叉淡化：背景与前景都按 fade 叠在旧舞台之上。
        if let Some(a) = fade {
            self.ctx.OMSetBlendState(Some(&self.blend_fade), Some(&[a, a, a, a]), 0xffffffff);
        }
        let bg_vp = D3D11_VIEWPORT { TopLeftX: sx, TopLeftY: sy, Width: sw, Height: sh, MinDepth: 0.0, MaxDepth: 1.0 };
        self.ctx.RSSetViewports(Some(&[bg_vp]));
        self.ctx.PSSetShader(&self.ps_bg, None);
        let mut cb3 = [0.0f32; 12];
        cb3[0] = 0.77;
        cb3[1] = sw;
        cb3[2] = sh;
        cb3[3] = 0.157 * sh;
        self.update_cb(cb3)?;
        self.ctx.PSSetShaderResources(0, Some(&[Some(a_srv)]));
        self.ctx.Draw(3, 0);
        self.ctx.PSSetShaderResources(0, Some(&[None]));

        // 4) 前景：插帧结果，等比适配；锐化统一由之后的 AMD CAS 输出通道处理（真假帧一致）
        self.ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
        self.ctx.RSSetViewports(Some(&[fg_vp]));
        if use_scissor {
            let sc_rect = RECT {
                left: fg_x.floor() as i32,
                top: fg_y.floor() as i32,
                right: (fg_x + fg_w).ceil() as i32,
                bottom: (fg_y + fg_h).ceil() as i32,
            };
            self.ctx.RSSetScissorRects(Some(&[sc_rect]));
            self.ctx.RSSetState(Some(&self.raster_scissor));
        }
        // v1.0.87：合成帧前景与真实帧统一缩放，消除静态呼吸（双线性合成帧 delta 37.9%）。
        // FSR 超分：放大场景与真实帧同样走 EASU（RGBA 三通道），下采样保持 bicubic。
        let fg_ps = if fsr_up {
            &self.ps_fsr_rgba
        } else if self.scale_bicubic {
            &self.ps_blit_bicubic
        } else {
            &self.ps_blit
        };
        self.ctx.PSSetShader(fg_ps, None);
        self.update_rgba_scale_cb(fsr_up, fw, fh, fg_vp.Width, fg_vp.Height)?;
        self.ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
        self.ctx.Draw(3, 0);
        self.ctx.PSSetShaderResources(0, Some(&[None]));
        if use_scissor {
            self.ctx.RSSetState(None);
        }
        // 淡化混合只覆盖背景+前景两笔；deband/CAS 读回的是已合成的 backbuffer，不透明处理。
        if fade.is_some() {
            self.ctx.OMSetBlendState(None, None, 0xffffffff);
        }
        // v1.0.79：deband 先于 CAS（独立于 cas_active）。
        self.apply_deband(fg_x, fg_y, fg_w, fg_h)?;
        if cas_active {
            self.apply_cas(fg_x, fg_y, fg_w, fg_h)?;
        }
        Ok(())
    }
}

/// 1.0.19：GPU 时间测量（延迟读取，绝不阻塞送显）。
///
/// 为什么需要它：`光流 0.0 ms` 是 CPU 提交耗时，GPU 异步执行，CPU 侧测不到真实开销。
/// 之前所有"性能提升 140 倍"的推算都缺少实测支撑。这里用 D3D11 timestamp query
/// 测量「一帧插帧工作」的 GPU 实际耗时。
///
/// 1.0.33：四槽环形缓冲。双槽实测 GetData 100/100 次 not-ready（只隔 1 次真实帧约 33ms，
/// 且下一帧就覆盖无法再等）；四槽可读 2 次真实帧之前（约 66ms）的查询且不会被覆盖。
pub struct GpuTimer {
    disjoint: [Option<ID3D11Query>; 4],
    begin: [Option<ID3D11Query>; 4],
    end: [Option<ID3D11Query>; 4],
    /// 当前写入的槽位
    cur: usize,
    /// 最近一次成功读取的 GPU 耗时（毫秒）
    pub last_ms: f32,
    /// 累计样本数与总和（用于 HUD 平均值）
    pub sum_ms: f64,
    pub n: u64,
    pub skip_notready: u64,
    pub skip_disjoint: u64,
    pub begin_calls: u64,
    pub end_calls: u64,
    written: u64,
    /// P0-A：最近 8 个 GPU 样本（取中位数做预算判定，滤掉单次尖峰/预热抖动）
    recent: [f32; 8],
    recent_n: u32,
    recent_i: usize,
}

impl GpuTimer {
    pub unsafe fn new(device: &ID3D11Device) -> Result<GpuTimer, String> {
        let mk = |q: D3D11_QUERY| -> Result<ID3D11Query, String> {
            let desc = D3D11_QUERY_DESC { Query: q, MiscFlags: 0 };
            let mut o: Option<ID3D11Query> = None;
            device
                .CreateQuery(&desc, Some(&mut o))
                .map_err(|e| format!("CreateQuery: {}", e))?;
            o.ok_or_else(|| "CreateQuery null".to_string())
        };
        Ok(GpuTimer {
            disjoint: [
                Some(mk(D3D11_QUERY_TIMESTAMP_DISJOINT)?),
                Some(mk(D3D11_QUERY_TIMESTAMP_DISJOINT)?),
                Some(mk(D3D11_QUERY_TIMESTAMP_DISJOINT)?),
                Some(mk(D3D11_QUERY_TIMESTAMP_DISJOINT)?),
            ],
            begin: [
                Some(mk(D3D11_QUERY_TIMESTAMP)?),
                Some(mk(D3D11_QUERY_TIMESTAMP)?),
                Some(mk(D3D11_QUERY_TIMESTAMP)?),
                Some(mk(D3D11_QUERY_TIMESTAMP)?),
            ],
            end: [
                Some(mk(D3D11_QUERY_TIMESTAMP)?),
                Some(mk(D3D11_QUERY_TIMESTAMP)?),
                Some(mk(D3D11_QUERY_TIMESTAMP)?),
                Some(mk(D3D11_QUERY_TIMESTAMP)?),
            ],
            cur: 0,
            last_ms: 0.0,
            sum_ms: 0.0,
            n: 0,
            skip_notready: 0,
            skip_disjoint: 0,
            begin_calls: 0,
            end_calls: 0,
            written: 0,
            recent: [0.0; 8],
            recent_n: 0,
            recent_i: 0,
        })
    }

    /// 开始测量（在插帧 GPU 工作之前调用）。
    pub unsafe fn begin(&mut self, ctx: &ID3D11DeviceContext) {
        self.begin_calls += 1;
        if let Some(d) = self.disjoint[self.cur].as_ref() {
            ctx.Begin(d);
        }
        if let Some(b) = self.begin[self.cur].as_ref() {
            ctx.End(b);
        }
    }

    /// 结束测量（在插帧 GPU 工作之后调用），并尝试读取 2 次写入之前的结果。
    pub unsafe fn end(&mut self, ctx: &ID3D11DeviceContext) {
        self.end_calls += 1;
        if let Some(e) = self.end[self.cur].as_ref() {
            ctx.End(e);
        }
        if let Some(d) = self.disjoint[self.cur].as_ref() {
            ctx.End(d);
        }
        self.written += 1;
        let read_slot = (self.cur + 2) % 4;
        self.cur = (self.cur + 1) % 4;
        if self.written > 2 {
            self.try_read(ctx, read_slot);
        }
    }

    /// 丢弃最近 GPU 样本（切档/重建管线/seek 后重新暖机，避免旧档耗时影响新档预算判定）。
    pub fn reset_recent(&mut self) {
        self.recent = [0.0; 8];
        self.recent_n = 0;
        self.recent_i = 0;
    }

    /// 最近最多 8 个样本的中位数；暂无样本时退回 last_ms。
    pub fn recent_ms(&self) -> f32 {
        let n = self.recent_n.min(8) as usize;
        if n == 0 {
            return self.last_ms;
        }
        let mut v: Vec<f32> = self.recent[..n].to_vec();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        if n % 2 == 1 {
            v[n / 2]
        } else {
            (v[n / 2 - 1] + v[n / 2]) * 0.5
        }
    }

    unsafe fn try_read(&mut self, ctx: &ID3D11DeviceContext, slot: usize) {
        let (Some(dj), Some(b), Some(e)) = (
            self.disjoint[slot].as_ref(),
            self.begin[slot].as_ref(),
            self.end[slot].as_ref(),
        ) else {
            return;
        };
        let mut dj_data = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        let dj_size = std::mem::size_of::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>() as u32;
        if ctx.GetData(dj, Some(&mut dj_data as *mut _ as *mut c_void), dj_size, 0).is_err() {
            self.skip_notready += 1;
            return; // 查询未完成（GPU 还在跑）或参数无效
        }
        if dj_data.Disjoint.as_bool() {
            self.skip_disjoint += 1;
            return; // 被抢占（频率切换），本帧数据不可信
        }
        let mut t0: u64 = 0;
        let ts_size = std::mem::size_of::<u64>() as u32;
        if ctx.GetData(b, Some(&mut t0 as *mut _ as *mut c_void), ts_size, 0).is_err() {
            self.skip_notready += 1;
            return;
        }
        let mut t1: u64 = 0;
        if ctx.GetData(e, Some(&mut t1 as *mut _ as *mut c_void), ts_size, 0).is_err() {
            self.skip_notready += 1;
            return;
        }
        // windows crate 把 S_FALSE（未就绪）也映射成 Ok(())，所以不能只看 is_err()。
        // 必须自己校验数据有效性：frequency 非 0 且 t1 >= t0 且跨度合理。
        if dj_data.Frequency == 0 || t1 <= t0 {
            self.skip_notready += 1;
            return;
        }
        let ms = (t1 - t0) as f64 * 1000.0 / dj_data.Frequency as f64;
        self.last_ms = ms as f32;
        self.sum_ms += ms;
        self.n += 1;
        self.recent[self.recent_i % 8] = self.last_ms;
        self.recent_i = (self.recent_i + 1) % 8;
        if self.recent_n < 8 {
            self.recent_n += 1;
        }
    }
}

#[cfg(test)]
mod cas_policy_tests {
    use super::cas_effective_for_scale;

    #[test]
    fn cas_level_gates_both_display_directions() {
        // level 0 = off regardless of scale
        assert!(!cas_effective_for_scale(1920, 1080, 2.0, 0));
        assert!(!cas_effective_for_scale(1920, 1080, 0.5, 0));
        // level >= 1 applies for upscale, 1:1 and downscale (decided by measured comparison)
        assert!(cas_effective_for_scale(1920, 1080, 1.6, 1));
        assert!(cas_effective_for_scale(1920, 1080, 0.5, 1));
        assert!(cas_effective_for_scale(1920, 1080, 1.0, 2));
        assert!(cas_effective_for_scale(1920, 1080, 2.0, 3));
        // invalid geometry never enables CAS
        assert!(!cas_effective_for_scale(0, 1080, 2.0, 1));
        assert!(!cas_effective_for_scale(1920, 1080, f32::NAN, 1));
        assert!(!cas_effective_for_scale(1920, 1080, 0.0, 1));
    }
}

#[cfg(test)]
mod fsr_policy_tests {
    use super::{fsr_easu_active, fsr_easu_con};

    #[test]
    fn fsr_only_enabled_for_upscale() {
        // 1080p -> 1440p (scale 1.333) 放大启用
        assert!(fsr_easu_active(true, true, 2560.0 / 1920.0));
        // 1:1 与下采样（4K -> 1440p）保持 bicubic，不启用 EASU
        assert!(!fsr_easu_active(true, true, 1.0));
        assert!(!fsr_easu_active(true, true, 2560.0 / 3840.0));
        // 用户关闭 / DOUYIN_SCALE_BICUBIC=0 兜底
        assert!(!fsr_easu_active(false, true, 1.5));
        assert!(!fsr_easu_active(true, false, 1.5));
        // 非法缩放
        assert!(!fsr_easu_active(true, true, f32::NAN));
        assert!(!fsr_easu_active(true, true, f32::INFINITY));
        assert!(!fsr_easu_active(true, true, 0.0));
    }

    #[test]
    fn fsr_con_matches_reference_constants() {
        // 1080p -> 1440p：inputViewport = inputSize = 1920x1080, output = 2560x1440
        let c = fsr_easu_con(1920.0, 1080.0, 1920.0, 1080.0, 2560.0, 1440.0);
        let f = |i: usize| f32::from_bits(c[i]);
        assert!((f(0) - 0.75).abs() < 1e-6, "con0.x = 1920/2560");
        assert!((f(1) - 0.75).abs() < 1e-6);
        assert!((f(2) - (0.5 * 0.75 - 0.5)).abs() < 1e-6);
        assert!((f(3) - (0.5 * 0.75 - 0.5)).abs() < 1e-6);
        assert!((f(4) - 1.0 / 1920.0).abs() < 1e-9);
        assert!((f(7) + 1.0 / 1080.0).abs() < 1e-9);
        assert!((f(9) - 2.0 / 1080.0).abs() < 1e-9);
        assert!((f(13) - 4.0 / 1080.0).abs() < 1e-9);
        assert_eq!(c[14], 0);
        assert_eq!(c[15], 0);
    }

    #[test]
    fn snap_u16_boundary_avoids_splitting_surrogates() {
        let units: Vec<u16> = "a😀b".encode_utf16().collect();
        assert_eq!(crate::render::snap_u16_boundary(&units, 0), 0);
        assert_eq!(crate::render::snap_u16_boundary(&units, 1), 1);
        assert_eq!(crate::render::snap_u16_boundary(&units, 2), 1);
        assert_eq!(crate::render::snap_u16_boundary(&units, 3), 3);
        assert_eq!(crate::render::snap_u16_boundary(&units, 4), 4);
        assert_eq!(crate::render::snap_u16_boundary(&units, 50), 4);

        // 纹理对齐 padding：viewport 1920x1080，纹理 1920x1088，输出 2560x1440
        let pad = fsr_easu_con(1920.0, 1080.0, 1920.0, 1088.0, 2560.0, 1440.0);
        assert!((f32::from_bits(pad[0]) - 0.75).abs() < 1e-6, "viewport 比例不随纹理 padding 变化");
        assert!((f32::from_bits(pad[5]) - 1.0 / 1088.0).abs() < 1e-9, "采样归一化用实际纹理高度");
        assert!((f32::from_bits(pad[13]) - 4.0 / 1088.0).abs() < 1e-9);
    }
}

#[cfg(test)]
mod stage_fit_tests {
    use super::stage_fit_rect;

    #[test]
    fn live_sources_fit_inside_stage_preserving_ratio() {
        let (x, y, w, h) = stage_fit_rect(1920, 1080, 100.0, 50.0, 1600.0, 900.0, 0.0);
        assert!((x - 100.0).abs() < 0.01);
        assert!((y - 50.0).abs() < 0.01);
        assert!((w - 1600.0).abs() < 0.01);
        assert!((h - 900.0).abs() < 0.01);

        let (x, y, w, h) = stage_fit_rect(1080, 1920, 100.0, 50.0, 1600.0, 900.0, 0.0);
        assert!((h - 900.0).abs() < 0.01);
        assert!((w - 506.25).abs() < 0.01);
        assert!((x - (100.0 + (1600.0 - 506.25) * 0.5)).abs() < 0.01);
        assert!((y - 50.0).abs() < 0.01);

        let (x, y, w, h) = stage_fit_rect(1920, 1080, 0.0, 0.0, 500.0, 900.0, 0.0);
        assert!((w - 500.0).abs() < 0.01);
        assert!((h - 281.25).abs() < 0.01);
        assert!((x - 0.0).abs() < 0.01);
        assert!((y - (900.0 - 281.25) * 0.5).abs() < 0.01);

        let (_, _, w, h) = stage_fit_rect(1440, 1080, 0.0, 0.0, 1600.0, 900.0, 0.0);
        assert!((w / h - 4.0 / 3.0).abs() < 1e-4);
        assert!(w <= 1600.0 + 0.01);
        assert!(h <= 900.0 + 0.01);

        let (_, _, w, h) = stage_fit_rect(1920, 1080, 0.0, 0.0, 1600.0, 900.0, 100.0);
        assert!((w - 1500.0).abs() < 0.01);
        assert!((h - 843.75).abs() < 0.01);
    }
}

#[cfg(test)]
mod single_instance_message_tests {
    use super::{
        is_single_instance_activate_message, single_instance_activate_message,
        SINGLE_INSTANCE_ACTIVATE_MESSAGE_NAME,
    };
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{RegisterWindowMessageW, WM_APP, WM_CLOSE};

    #[test]
    fn single_instance_activate_message_registers_stable_nonzero_id() {
        let id = single_instance_activate_message();
        assert_ne!(id, 0, "RegisterWindowMessageW must succeed");
        assert_eq!(single_instance_activate_message(), id, "cached message id must be stable");
        assert!(id >= WM_APP, "registered messages live in 0x8000..=0xBFFF range");
        let wide: Vec<u16> = SINGLE_INSTANCE_ACTIVATE_MESSAGE_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let direct = unsafe { RegisterWindowMessageW(PCWSTR(wide.as_ptr())) };
        assert_eq!(direct, id, "must match system RegisterWindowMessage for the same name");
        assert!(is_single_instance_activate_message(id));
        assert!(!is_single_instance_activate_message(0));
        assert!(!is_single_instance_activate_message(WM_CLOSE));
    }

    #[test]
    fn second_launch_signals_existing_instance_without_message_box() {
        let main = include_str!("main.rs");
        let start = main
            .find("fn acquire_single_instance() -> bool {")
            .expect("acquire_single_instance found");
        let body = &main[start..];
        let end = body.find("\n}\n").map(|i| start + i).unwrap_or(main.len());
        let body = &main[start..end];
        assert!(body.contains("crate::render::activate_running_instance();"));
        assert!(!body.contains("MessageBoxW"));
    }
}

#[cfg(test)]
mod installer_quit_message_tests {
    use super::{
        installer_quit_message, is_installer_quit_message, INSTALLER_QUIT_MESSAGE_NAME,
    };
    use windows::core::PCWSTR;
    use windows::Win32::UI::WindowsAndMessaging::{RegisterWindowMessageW, WM_APP, WM_CLOSE};

    #[test]
    fn installer_quit_message_registers_stable_nonzero_id() {
        let id = installer_quit_message();
        assert_ne!(id, 0, "RegisterWindowMessageW must succeed");
        assert_eq!(installer_quit_message(), id, "cached message id must be stable");
        assert_ne!(id, WM_CLOSE);
        assert!(id >= WM_APP, "registered messages live in 0x8000..=0xBFFF range");

        let wide: Vec<u16> = INSTALLER_QUIT_MESSAGE_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let direct = unsafe { RegisterWindowMessageW(PCWSTR(wide.as_ptr())) };
        assert_eq!(direct, id, "must match system RegisterWindowMessage for the same name");
    }

    #[test]
    fn installer_quit_predicate_ignores_normal_close_and_zero() {
        let id = installer_quit_message();
        assert!(is_installer_quit_message(id));
        assert!(!is_installer_quit_message(0));
        assert!(!is_installer_quit_message(WM_CLOSE));
        assert!(!is_installer_quit_message(WM_APP));
    }

    #[test]
    fn wndproc_and_iss_wiring_guard() {
        let src = include_str!("render.rs");
        let anchor = "fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {";
        let start = src.find(&anchor).expect("wndproc found");
        let tail = &src[start..];
        let close_idx = tail.find("WM_CLOSE => {").expect("WM_CLOSE arm found");
        let head = &tail[..close_idx];
        assert!(head.contains("if is_installer_quit_message(msg) {"));
        assert!(head.contains("save_window_geom(hwnd);"));
        assert!(head.contains("quit_window(hwnd);"));
        assert!(head.contains("return LRESULT(0);"));
        assert!(!head.contains("prefs::load().tray_close"));

        let iss = include_str!("../packaging/Rustreel.iss");
        assert!(iss.contains("RegisterWindowMessageW@user32.dll stdcall"));
        assert!(iss.contains("INSTALLER_QUIT_MESSAGE = 'Rustreel.InstallerQuitForUpdate';"));
        assert!(iss.contains("RegisterWindowMessageW(INSTALLER_QUIT_MESSAGE)"));
        assert!(iss.contains("if I = 5 then"));
        assert!(iss.contains("PostMessage(Wnd, WM_CLOSE, 0, 0);"));
    }

    #[test]
    fn iss_upgrade_state_preservation_guards_profile_and_settings() {
        let iss = include_str!("../packaging/Rustreel.iss");
        assert!(iss.contains("login.json guard.json device.json prefs.json window.json"));
        assert!(iss.contains("HadProfileBeforeBackup := ProfileDirPresent(StateDir);"));
        assert!(iss.contains("or (HadProfileBeforeBackup and (not ProfileDirPresent(StateDir)))"));
        assert!(iss.contains("CopyProfileDir(StateDir, StateBackupNewDir, False)"));
        assert!(iss.contains("CopyProfileDir(StateBackupDir, StateDir, True)"));
        assert!(iss.contains("function InitializeUninstall(): Boolean;"));
        assert!(iss.contains("if not ClearUserData then"));
        assert!(iss.contains("'/CLEARDATA'"));
    }
}
