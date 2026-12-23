//! CAS acceptance harness: AMD CAS comparison crops (downscale / upscale),
//! CPU/GPU delta and 50 rapid level switches.
//!
//! Usage:
//!   Rustreel.exe cas-selftest
//! Environment:
//!   RUSTDY_CAS_OUT=<dir>   output directory (default: cas_report/cas_impl)

use std::ffi::c_void;
use std::time::Instant;

use windows::core::Interface;
use windows::Win32::Foundation::{BOOL, HINSTANCE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;

const WIN_W: u32 = 1280;
const WIN_H: u32 = 720;
// 100% crop rectangle in output pixels, chosen over the detail-rich part of the test scene.
const CROP_X: u32 = 300;
const CROP_Y: u32 = 160;
const CROP_W: u32 = 680;
const CROP_H: u32 = 400;

/// Deterministic synthetic test scene shared by both display conditions.
/// Includes high-contrast edges, thin lines, checkerboard, skin tone, noise and gradients.
pub(crate) fn scene_rgba(w: u32, h: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            // soft colorful background gradient
            let mut r = 28.0 + 70.0 * fx + 20.0 * fy;
            let mut g = 34.0 + 55.0 * (1.0 - fy);
            let mut b = 52.0 + 65.0 * fy + 25.0 * fx;
            // skin-tone block (CAS ringing is easiest to spot on soft skin gradients)
            if fx > 0.04 && fx < 0.30 && fy > 0.06 && fy < 0.56 {
                let t = (fx - 0.04) / 0.26;
                r = 198.0 + 24.0 * t;
                g = 145.0 + 26.0 * t;
                b = 112.0 + 18.0 * t;
            }
            // saturated color blocks
            if fx > 0.32 && fx < 0.50 && fy > 0.06 && fy < 0.26 {
                r = 226.0;
                g = 42.0;
                b = 54.0;
            }
            if fx > 0.32 && fx < 0.50 && fy > 0.28 && fy < 0.44 {
                r = 36.0;
                g = 110.0;
                b = 228.0;
            }
            if fx > 0.32 && fx < 0.50 && fy > 0.46 && fy < 0.56 {
                r = 240.0;
                g = 240.0;
                b = 240.0;
            }
            // fine detail zone: checkerboard, 1-2 px lines and high-contrast bars
            if fx > 0.53 && fx < 0.96 && fy > 0.08 && fy < 0.58 {
                let cw = (x * 64 / w).max(1); // intentionally pixel-frequency detail
                let chh = (y * 64 / h).max(1);
                if ((cw / 2) + (chh / 2)) % 2 == 0 {
                    r = 18.0;
                    g = 18.0;
                    b = 22.0;
                } else {
                    r = 238.0;
                    g = 238.0;
                    b = 238.0;
                }
                // crisp colored edges over the checkerboard
                if y % 9 < 3 {
                    r = 250.0;
                    g = 210.0;
                    b = 30.0;
                }
                if x % 13 < 2 {
                    r = 20.0;
                    g = 220.0;
                    b = 230.0;
                }
            }
            // white/black ring (halo / aliasing test)
            let dx = fx - 0.70;
            let dy = (fy - 0.74) * (h as f32 / w as f32);
            let d = (dx * dx + dy * dy).sqrt();
            if d < 0.125 && d > 0.105 {
                r = 245.0;
                g = 245.0;
                b = 245.0;
            } else if d < 0.095 && d > 0.075 {
                r = 12.0;
                g = 12.0;
                b = 12.0;
            }
            // deterministic noise patch (noise amplification check)
            if fx > 0.06 && fx < 0.28 && fy > 0.64 && fy < 0.93 {
                let n = ((x.wrapping_mul(1103515245).wrapping_add(y.wrapping_mul(12345)) ^ 0x5bf03635) >> 16) as i32;
                let d = ((n & 255) - 128) as f32 * 0.22;
                r = 118.0 + d;
                g = 118.0 + d;
                b = 118.0 + d;
            }
            // dark/light diagonal line zone (锯齿 check)
            if fx > 0.32 && fx < 0.60 && fy > 0.64 && fy < 0.93 {
                let stripe = ((x * 3 + y * 2) / 7) % 2 == 0;
                if stripe {
                    r = 12.0;
                    g = 12.0;
                    b = 12.0;
                } else {
                    r = 232.0;
                    g = 232.0;
                    b = 232.0;
                }
            }
            let o = ((y * w + x) * 4) as usize;
            out[o] = r.clamp(0.0, 255.0) as u8;
            out[o + 1] = g.clamp(0.0, 255.0) as u8;
            out[o + 2] = b.clamp(0.0, 255.0) as u8;
            out[o + 3] = 255;
        }
    }
    out
}

pub(crate) unsafe fn make_scene_srv(
    device: &ID3D11Device,
    w: u32,
    h: u32,
    rgba: &[u8],
) -> Result<ID3D11ShaderResourceView, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: rgba.as_ptr() as *const c_void,
        SysMemPitch: w * 4,
        SysMemSlicePitch: 0,
    };
    let mut t_opt: Option<ID3D11Texture2D> = None;
    device
        .CreateTexture2D(&desc, Some(&init), Some(&mut t_opt))
        .map_err(|e| format!("scene CreateTexture2D: {}", e))?;
    let tex = t_opt.ok_or("scene texture null")?;
    let res: ID3D11Resource = tex.cast().map_err(|e| e.to_string())?;
    let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
    device
        .CreateShaderResourceView(&res, None, Some(&mut srv_opt))
        .map_err(|e| format!("scene CreateShaderResourceView: {}", e))?;
    srv_opt.ok_or_else(|| "scene srv null".to_string())
}

pub(crate) fn crop_rgb(rgb: &[u8], w: u32, h: u32, x0: u32, y0: u32, cw: u32, ch: u32) -> Vec<u8> {
    let x0 = x0.min(w.saturating_sub(1));
    let y0 = y0.min(h.saturating_sub(1));
    let cw = cw.min(w - x0);
    let ch = ch.min(h - y0);
    let mut out = vec![0u8; (cw * ch * 3) as usize];
    for y in 0..ch {
        let src = (((y0 + y) * w + x0) * 3) as usize;
        let dst = (y * cw * 3) as usize;
        out[dst..dst + (cw * 3) as usize].copy_from_slice(&rgb[src..src + (cw * 3) as usize]);
    }
    out
}

fn hash_rgb(rgb: &[u8]) -> u64 {
    // FNV-1a 64
    let mut h = 0xcbf29ce484222325u64;
    for &b in rgb {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

unsafe fn save_rgb(path: &str, w: u32, h: u32, rgb: &[u8]) -> Result<(), String> {
    crate::png::write_rgb_png(path, w, h, rgb)
}

unsafe fn gpu_sync(rr: &crate::render::Renderer) -> Result<(), String> {
    let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
    let mut o: Option<ID3D11Query> = None;
    rr.device.CreateQuery(&desc, Some(&mut o)).map_err(|e| format!("CreateQuery(event): {}", e))?;
    let ev = o.ok_or_else(|| "event query null".to_string())?;
    rr.ctx.End(&ev);
    rr.ctx.Flush();
    let mut done = BOOL(0);
    for _ in 0..200000 {
        let r = rr.ctx.GetData(&ev, Some(&mut done as *mut _ as *mut c_void), std::mem::size_of::<BOOL>() as u32, 0);
        if r.is_ok() && done.as_bool() {
            return Ok(());
        }
        std::thread::yield_now();
    }
    Err("gpu_sync timeout".to_string())
}

pub fn run() -> Result<(), String> {
    let out = std::env::var("RUSTDY_CAS_OUT").unwrap_or_else(|_| "cas_report/cas_impl".to_string());
    std::fs::create_dir_all(&out).map_err(|e| format!("create out dir: {}", e))?;

    unsafe {
        let hwnd = crate::render::create_window("Rustreel CAS SelfTest", WIN_W as i32, WIN_H as i32, false)?;
        let mut dev_opt: Option<ID3D11Device> = None;
        let mut ctx_opt: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HINSTANCE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev_opt),
            None,
            Some(&mut ctx_opt),
        )
        .map_err(|e| format!("D3D11CreateDevice: {}", e))?;
        let device = dev_opt.ok_or("d3d device null")?;
        let _ctx = ctx_opt.ok_or("d3d context null")?;
        let mut rr = crate::render::Renderer::new(
            device.as_raw(),
            hwnd,
            WIN_W,
            WIN_H,
            crate::VS_CSO,
            crate::PS_CSO,
        )?;

        // 隔离 CAS 锐化效果：关闭 FSR EASU（其自身对比见 fsr-selftest）。
        rr.set_fsr_easu(false);

        let mut manifest = String::new();
        manifest.push_str("condition,source,level,sharpness,file,crop_file,fnv64\n");

        // 1) comparison images: downscale (1920x1080 -> 1280x720) and upscale (640x360 -> 1280x720)
        let conditions: [(&str, u32, u32); 2] = [("downscale", 1920, 1080), ("upscale", 640, 360)];
        let levels: [(&str, u8); 3] = [("off", 0), ("low", 1), ("medium", 2)];
        let mut upscale_srv: Option<ID3D11ShaderResourceView> = None;
        for (cond, sw, sh) in conditions {
            let rgba = scene_rgba(sw, sh);
            let srv = make_scene_srv(&rr.device, sw, sh, &rgba)?;
            if cond == "upscale" {
                upscale_srv = Some(srv.clone());
            }
            for (lname, level) in levels {
                rr.set_cas_level(level);
                rr.draw_stage_rgba(&srv, 0.0, 0.0, WIN_W as f32, WIN_H as f32, sw as i32, sh as i32, 0.0, false)?;
                let (w, h, rgb) = rr.capture_backbuffer_rgb()?;
                let full_name = format!("{}_{}_full.png", cond, lname);
                let full_path = format!("{}/{}", out, full_name);
                save_rgb(&full_path, w, h, &rgb)?;
                let crop = crop_rgb(&rgb, w, h, CROP_X, CROP_Y, CROP_W, CROP_H);
                let crop_name = format!("{}_{}_crop.png", cond, lname);
                let crop_path = format!("{}/{}", out, crop_name);
                save_rgb(&crop_path, CROP_W.min(w), CROP_H.min(h), &crop)?;
                let hsh = hash_rgb(&rgb);
                manifest.push_str(&format!(
                    "{},{}x{},{} ({:.2}),{},{},{:016x}\n",
                    cond,
                    sw,
                    sh,
                    lname,
                    crate::prefs::cas_sharpness(level),
                    full_name,
                    crop_name,
                    hsh
                ));
                println!("[cas-shot] {} {} {} hash={:016x}", cond, lname, crop_name, hsh);
            }
        }

        // 2) 50 rapid level switches: every level must draw and read back cleanly; off must match
        // its own baseline bit-for-bit, non-off must actually change pixels.
        let srv = upscale_srv.clone().ok_or("upscale srv missing")?;
        rr.set_cas_level(0);
        rr.draw_stage_rgba(&srv, 0.0, 0.0, WIN_W as f32, WIN_H as f32, 640, 360, 0.0, false)?;
        let (_, _, off_ref) = rr.capture_backbuffer_rgb()?;
        let off_hash = hash_rgb(&off_ref);
        let mut switch_fail = 0u32;
        let mut switch_rows = String::from("step,level,hash,ok\n");
        for i in 0..50u8 {
            let level = match i % 4 {
                0 => 1,
                1 => 2,
                2 => 3,
                _ => 0,
            };
            rr.set_cas_level(level);
            rr.draw_stage_rgba(&srv, 0.0, 0.0, WIN_W as f32, WIN_H as f32, 640, 360, 0.0, false)?;
            let (_, _, rgb) = rr.capture_backbuffer_rgb()?;
            let hsh = hash_rgb(&rgb);
            // level 0 must match the reference; level>0 should differ (on this detail-rich scene)
            let ok = if level == 0 { hsh == off_hash } else { hsh != off_hash };
            if !ok {
                switch_fail += 1;
            }
            switch_rows.push_str(&format!("{},{},{:016x},{}\n", i + 1, level, hsh, ok));
        }
        let device_lost = rr.check_device_lost();
        println!("[cas-switch] switches=50 failures={} device_lost={:?}", switch_fail, device_lost);

        // 3) CPU/GPU delta: off vs low over 180 frames each on the detail-rich upscale scene.
        let mut bench = String::from("level,frames,cpu_avg_us,gpu_avg_ms,gpu_n,gpu_skips\n");
        for (lname, level) in [("off", 0u8), ("low", 1u8)] {
            rr.set_cas_level(level);
            // warmup
            for _ in 0..15 {
                rr.draw_stage_rgba(&srv, 0.0, 0.0, WIN_W as f32, WIN_H as f32, 640, 360, 0.0, false)?;
            }
            let mut cpu_sum_us = 0f64;
            let frames = 180usize;
            for _ in 0..frames {
                let t0 = Instant::now();
                rr.draw_stage_rgba(&srv, 0.0, 0.0, WIN_W as f32, WIN_H as f32, 640, 360, 0.0, false)?;
                cpu_sum_us += t0.elapsed().as_secs_f64() * 1_000_000.0;
                // GPU timing wraps the actual draw call
                // (GpuTimer begin must precede the draw; kept as a separate pass below for clarity)
            }
            // dedicated GPU-timed loop (GpuTimer requires begin before draw)
            let gpu = crate::render::GpuTimer::new(&rr.device)?;
            let mut gpu = gpu;
            for _ in 0..frames {
                gpu.begin(&rr.ctx);
                rr.draw_stage_rgba(&srv, 0.0, 0.0, WIN_W as f32, WIN_H as f32, 640, 360, 0.0, false)?;
                gpu.end(&rr.ctx);
                // 无 Present 的离屏基准需要手动提交命令并等待 GPU 完成，
                // 否则后续 GpuTimer 读取时查询尚未就绪。
                rr.ctx.Flush();
                gpu_sync(&rr)?;
            }
            let _ = rr.check_device_lost();
            for _ in 0..4 {
                rr.draw_stage_rgba(&srv, 0.0, 0.0, WIN_W as f32, WIN_H as f32, 640, 360, 0.0, false)?;
            }
            let gpu_avg = if gpu.n > 0 { gpu.sum_ms / gpu.n as f64 } else { 0.0 };
            let cpu_avg = cpu_sum_us / frames as f64;
            bench.push_str(&format!(
                "{},{},{:.2},{:.4},{},{}\n",
                lname,
                frames,
                cpu_avg,
                gpu_avg,
                gpu.n,
                gpu.skip_notready + gpu.skip_disjoint
            ));
            println!(
                "[cas-bench] level={} cpu_avg={:.2}us gpu_avg={:.4}ms n={} skips={}",
                lname,
                cpu_avg,
                gpu_avg,
                gpu.n,
                gpu.skip_notready + gpu.skip_disjoint
            );
        }

        std::fs::write(format!("{}/manifest.csv", out), manifest).map_err(|e| e.to_string())?;
        std::fs::write(format!("{}/switch_50.csv", out), switch_rows).map_err(|e| e.to_string())?;
        std::fs::write(format!("{}/bench.csv", out), bench).map_err(|e| e.to_string())?;
        println!("[cas-selftest] out={} switch_fail={} device_lost={:?}", out, switch_fail, device_lost);
        if switch_fail > 0 || device_lost.is_some() {
            return Err(format!("cas self-test failed: switch_fail={} device_lost={:?}", switch_fail, device_lost));
        }
        Ok(())
    }
}