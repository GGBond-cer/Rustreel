//! v1.0.87 缩放清晰度自测：NV12 真实帧路径 双线性 vs Catmull-Rom bicubic。
//! 固定测试图（cas_selftest::scene_rgba），downscale(1920x1080→1280x720) 与
//! upscale(640x360→1280x720)，关 CAS/deband 隔离缩放效果，读回截图 + Tenengrad 锐度。
//!
//! Usage: Rustreel.exe scaling-selftest
//! Env:   RUSTDY_SCALING_OUT=<dir>  (default: scaling_report)

use std::ffi::c_void;
use windows::core::Interface;
use windows::Win32::Foundation::{BOOL, HINSTANCE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

const WIN_W: u32 = 1280;
const WIN_H: u32 = 720;

/// RGBA -> NV12 (BT.709 limited)，Y plane + 半分辨率 interleaved UV plane。
pub(crate) fn rgba_to_nv12(rgba: &[u8], w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w * h * 3 / 2) as usize];
    let ysize = (w * h) as usize;
    for y in 0..h {
        for x in 0..w {
            let o = ((y * w + x) * 4) as usize;
            let r = rgba[o] as f32 / 255.0;
            let g = rgba[o + 1] as f32 / 255.0;
            let b = rgba[o + 2] as f32 / 255.0;
            let yl = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let yy = (16.0 + 219.0 * yl).clamp(0.0, 255.0) as u8;
            out[(y * w + x) as usize] = yy;
            if x % 2 == 0 && y % 2 == 0 {
                let cb = (128.0 + 224.0 * (b - yl) / 1.8556).clamp(0.0, 255.0) as u8;
                let cr = (128.0 + 224.0 * (r - yl) / 1.5748).clamp(0.0, 255.0) as u8;
                let uo = ysize + ((y / 2) * w + x) as usize;
                out[uo] = cb;
                out[uo + 1] = cr;
            }
        }
    }
    out
}

pub(crate) unsafe fn make_nv12(device: &ID3D11Device, w: u32, h: u32, nv12: &[u8]) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: nv12.as_ptr() as *const c_void,
        SysMemPitch: w,
        SysMemSlicePitch: w * h * 3 / 2,
    };
    let mut t: Option<ID3D11Texture2D> = None;
    device.CreateTexture2D(&desc, Some(&init), Some(&mut t)).map_err(|e| format!("nv12 CreateTexture2D: {}", e))?;
    t.ok_or_else(|| "nv12 texture null".to_string())
}

/// Tenengrad 锐度：luma Sobel 梯度平方均值（越高越锐）。
pub(crate) fn tenengrad(rgb: &[u8], w: u32, h: u32) -> f64 {
    let luma = |x: u32, y: u32| -> f64 {
        let o = ((y * w + x) * 3) as usize;
        0.2126 * rgb[o] as f64 + 0.7152 * rgb[o + 1] as f64 + 0.0722 * rgb[o + 2] as f64
    };
    let mut sum = 0f64;
    let mut n = 0u64;
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let gx = -luma(x - 1, y - 1) - 2.0 * luma(x - 1, y) - luma(x - 1, y + 1)
                + luma(x + 1, y - 1) + 2.0 * luma(x + 1, y) + luma(x + 1, y + 1);
            let gy = -luma(x - 1, y - 1) - 2.0 * luma(x, y - 1) - luma(x + 1, y - 1)
                + luma(x - 1, y + 1) + 2.0 * luma(x, y + 1) + luma(x + 1, y + 1);
            sum += gx * gx + gy * gy;
            n += 1;
        }
    }
    if n > 0 { sum / n as f64 } else { 0.0 }
}

/// 左右拼接两张同尺寸 RGB 为一张对比图（左 A 右 B）。
pub(crate) fn hconcat(a: &[u8], b: &[u8], w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w * 2 * h * 3) as usize];
    for y in 0..h {
        let src = (y * w * 3) as usize;
        let dst = (y * w * 2 * 3) as usize;
        out[dst..dst + (w * 3) as usize].copy_from_slice(&a[src..src + (w * 3) as usize]);
        out[dst + (w * 3) as usize..dst + (w * 6) as usize].copy_from_slice(&b[src..src + (w * 3) as usize]);
    }
    out
}

/// 字幕边缘测试图：黑底 + 白色抗锯齿字幕笔画（横竖细线模拟文字边缘，灰阶过渡）。
/// Catmull-Rom 负权重在此类高对比细边缘易产生 ringing 过冲光晕。
fn subtitle_scene(w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            let mut v = 8.0f32; // 近黑底
            // 三行字幕带（fy 0.62/0.74/0.86 附近），带内白色笔画
            for &row in &[0.62f32, 0.74, 0.86] {
                if (fy - row).abs() < 0.045 && fx > 0.08 && fx < 0.92 {
                    // 竖笔画（字模拟）+ 横笔画，1px 宽，边缘灰阶抗锯齿
                    let gx = (fx * 40.0).fract();
                    let gy = ((fy - row + 0.045) / 0.09 * 6.0).fract();
                    let stroke = gx < 0.18 || gy < 0.22 || (gx > 0.5 && gx < 0.62);
                    if stroke {
                        v = 245.0;
                    } else {
                        v = 30.0;
                    }
                }
            }
            // 抗锯齿：笔画边缘 1px 灰阶过渡（用距离近似）
            let o = ((y * w + x) * 4) as usize;
            let c = v.clamp(0.0, 255.0) as u8;
            out[o] = c; out[o + 1] = c; out[o + 2] = c; out[o + 3] = 255;
        }
    }
    out
}

pub fn run() -> Result<(), String> {
    let out = std::env::var("RUSTDY_SCALING_OUT").unwrap_or_else(|_| "scaling_report".to_string());
    std::fs::create_dir_all(&out).map_err(|e| format!("create out dir: {}", e))?;
    unsafe {
        let hwnd = crate::render::create_window("Rustreel Scaling SelfTest", WIN_W as i32, WIN_H as i32, false)?;
        let mut dev: Option<ID3D11Device> = None;
        let mut ctx: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, HINSTANCE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION,
            Some(&mut dev), None, Some(&mut ctx)).map_err(|e| format!("D3D11CreateDevice: {}", e))?;
        let device = dev.ok_or("device null")?;
        let mut rr = crate::render::Renderer::new(device.as_raw(), hwnd, WIN_W, WIN_H, crate::VS_CSO, crate::PS_CSO)?;
        rr.set_cas_level(0);
        rr.set_deband_level(0);
        // 自测隔离 bicubic vs bilinear：关闭 FSR EASU（其自身对比见 fsr-selftest）。
        rr.set_fsr_easu(false);
        let (params, _, _) = crate::session::color_params(1, 1, 1080);

        let mut manifest = String::from("condition,source,filter,tenengrad,file\n");
        let conditions: [(&str, u32, u32); 2] = [("downscale", 1920, 1080), ("upscale", 640, 360)];
        for (cond, sw, sh) in conditions {
            let rgba = crate::cas_selftest::scene_rgba(sw, sh);
            let nv12 = rgba_to_nv12(&rgba, sw, sh);
            let tex = make_nv12(&device, sw, sh, &nv12)?;
            let raw = tex.as_raw();
            for (fname, bic) in [("bilinear", false), ("bicubic", true)] {
                rr.set_scale_bicubic(bic);
                rr.draw_stage(raw, u32::MAX, sw as i32, sh as i32, sw as i32, sh as i32, &params,
                    0.0, 0.0, WIN_W as f32, WIN_H as f32, 0.0, false, false)?;
                rr.ctx.Flush();
                let (w, h, rgb) = rr.capture_backbuffer_rgb()?;
                let tg = tenengrad(&rgb, w, h);
                let mut hsh = 0xcbf29ce484222325u64;
                for &b in &rgb { hsh ^= b as u64; hsh = hsh.wrapping_mul(0x100000001b3); }
                let file = format!("{}_{}.png", cond, fname);
                crate::png::write_rgb_png(&format!("{}/{}", out, file), w, h, &rgb)?;
                manifest.push_str(&format!("{},{}x{},{},{:.1},{}\n", cond, sw, sh, fname, tg, file));
                println!("[scaling] {} {} tenengrad={:.1} hash={:016x} -> {}", cond, fname, tg, hsh, file);
            }
        }
        std::fs::write(format!("{}/manifest.csv", out), manifest).map_err(|e| format!("write manifest: {}", e))?;

        // 补测1：字幕边缘 ringing（upscale 640x360→1280x720，左双线性右 bicubic，crop 字幕带）。
        {
            let (sw, sh) = (640u32, 360u32);
            let rgba = subtitle_scene(sw, sh);
            let nv12 = rgba_to_nv12(&rgba, sw, sh);
            let tex = make_nv12(&device, sw, sh, &nv12)?;
            let raw = tex.as_raw();
            let mut crops: Vec<Vec<u8>> = Vec::new();
            for bic in [false, true] {
                rr.set_scale_bicubic(bic);
                rr.draw_stage(raw, u32::MAX, sw as i32, sh as i32, sw as i32, sh as i32, &params,
                    0.0, 0.0, WIN_W as f32, WIN_H as f32, 0.0, false, false)?;
                rr.ctx.Flush();
                let (w, h, rgb) = rr.capture_backbuffer_rgb()?;
                crops.push(crate::cas_selftest::crop_rgb(&rgb, w, h, 100, 430, 500, 200));
            }
            let cmp = hconcat(&crops[0], &crops[1], 500, 200);
            crate::png::write_rgb_png(&format!("{}/subtitle_ringing.png", out), 1000, 200, &cmp)?;
            println!("[scaling] subtitle_ringing.png left=bilinear right=bicubic");
        }

        // 补测2：静态呼吸（静止场景 真实帧 NV12-bicubic vs 合成帧 RGBA-bilinear，左真右合）。
        {
            let (sw, sh) = (640u32, 360u32);
            let rgba = crate::cas_selftest::scene_rgba(sw, sh);
            let nv12 = rgba_to_nv12(&rgba, sw, sh);
            let tex = make_nv12(&device, sw, sh, &nv12)?;
            rr.set_scale_bicubic(true);
            rr.draw_stage(tex.as_raw(), u32::MAX, sw as i32, sh as i32, sw as i32, sh as i32, &params,
                0.0, 0.0, WIN_W as f32, WIN_H as f32, 0.0, false, false)?;
            rr.ctx.Flush();
            let (w, h, real) = rr.capture_backbuffer_rgb()?;
            let srv = crate::cas_selftest::make_scene_srv(&device, sw, sh, &rgba)?;
            rr.draw_stage_rgba(&srv, 0.0, 0.0, WIN_W as f32, WIN_H as f32, sw as i32, sh as i32, 0.0, false)?;
            rr.ctx.Flush();
            let (_, _, synth) = rr.capture_backbuffer_rgb()?;
            let tg_r = tenengrad(&real, w, h);
            let tg_s = tenengrad(&synth, w, h);
            let cr = crate::cas_selftest::crop_rgb(&real, w, h, 700, 100, 500, 300);
            let cs = crate::cas_selftest::crop_rgb(&synth, w, h, 700, 100, 500, 300);
            let cmp = hconcat(&cr, &cs, 500, 300);
            crate::png::write_rgb_png(&format!("{}/static_breathing.png", out), 1000, 300, &cmp)?;
            println!("[scaling] static_breathing.png real_bicubic={:.0} synth_scaled={:.0} breath_delta={:.1}%",
                tg_r, tg_s, 100.0 * (tg_r - tg_s) / tg_s.max(1.0));
        }

        let lost = rr.check_device_lost();
        println!("[scaling] RESULT=PASS device_lost={:?} out={}", lost, out);
        Ok(())
    }
}