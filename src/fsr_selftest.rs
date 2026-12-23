//! FSR1 EASU 超分自测（验收用）：同一 1080p 源、2K（2560x1440）窗口
//!  1) 放大 A/B：bicubic vs EASU 截图 + Tenengrad 锐度（关 CAS/deband 隔离缩放效果）；
//!  2) 下采样 4K -> 1440p 与 1:1：验证 EASU 自动不启用（开关开/关输出逐字节一致）；
//!  3) 合成帧 RGBA 路径：EASU vs bicubic，且与真实帧 EASU 锐度对比（静态呼吸）；
//!  4) GPU timestamp：bicubic vs EASU 单次前景绘制 GPU 耗时（等条件同分辨率）。
//!
//! Usage: Rustreel.exe fsr-selftest
//! Env:   RUSTDY_FSR_OUT=<dir>  (default: fsr_report)

use std::ffi::c_void;
use windows::core::Interface;
use windows::Win32::Foundation::HINSTANCE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;

const WIN_W: u32 = 2560;
const WIN_H: u32 = 1440;

fn fnv1a(rgb: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for &b in rgb {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// 面积平均重采样（仅缩小用）：RGBA 分离式水平 + 垂直，每目标像素覆盖的源区间按重叠面积加权。
fn area_resample(rgba: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let swf = sw as f64;
    let shf = sh as f64;
    let dwf = dw as f64;
    let dhf = dh as f64;
    // 水平：sw x sh -> dw x sh (f32 x 4)
    let mut tmp = vec![0f32; (dw * sh) as usize * 4];
    for y in 0..sh {
        let row = (y * sw) as usize * 4;
        for x in 0..dw {
            let x0 = x as f64 * swf / dwf;
            let x1 = (x as f64 + 1.0) * swf / dwf;
            let mut acc = [0f32; 4];
            let mut ix = x0.floor() as i64;
            let end = x1.ceil() as i64;
            while ix < end {
                let lo = (ix as f64).max(x0);
                let hi = ((ix + 1) as f64).min(x1);
                if hi > lo {
                    let wgt = (hi - lo) as f32;
                    let sx = ix.clamp(0, sw as i64 - 1) as usize;
                    let o = row + sx * 4;
                    for c in 0..4 {
                        acc[c] += rgba[o + c] as f32 * wgt;
                    }
                }
                ix += 1;
            }
            let inv = (dwf / swf) as f32;
            let o = ((y * dw + x) as usize) * 4;
            for c in 0..4 {
                tmp[o + c] = acc[c] * inv;
            }
        }
    }
    // 垂直：dw x sh -> dw x dh
    let mut out = vec![0u8; (dw * dh) as usize * 4];
    for y in 0..dh {
        let y0 = y as f64 * shf / dhf;
        let y1 = (y as f64 + 1.0) * shf / dhf;
        for x in 0..dw {
            let mut acc = [0f32; 4];
            let mut iy = y0.floor() as i64;
            let end = y1.ceil() as i64;
            while iy < end {
                let lo = (iy as f64).max(y0);
                let hi = ((iy + 1) as f64).min(y1);
                if hi > lo {
                    let wgt = (hi - lo) as f32;
                    let sy = iy.clamp(0, sh as i64 - 1) as usize;
                    let o = (sy * dw as usize + x as usize) * 4;
                    for c in 0..4 {
                        acc[c] += tmp[o + c] * wgt;
                    }
                }
                iy += 1;
            }
            let inv = (dhf / shf) as f32;
            let o = ((y * dw + x) as usize) * 4;
            for c in 0..4 {
                out[o + c] = (acc[c] * inv).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

/// PSNR（RGB 8-bit，三通道合并 MSE）。
fn psnr_rgb(a: &[u8], b: &[u8]) -> f64 {
    let mut se = 0f64;
    for (x, y) in a.iter().zip(b.iter()) {
        let d = *x as f64 - *y as f64;
        se += d * d;
    }
    let mse = se / a.len().max(1) as f64;
    10.0 * (255.0 * 255.0 / mse.max(1e-9)).log10()
}

/// 单次 foreground draw 的 GPU 耗时（毫秒，D3D11 timestamp query，阻塞读回）。
unsafe fn measure_gpu_ms(
    rr: &mut crate::render::Renderer,
    device: &ID3D11Device,
    raw: *mut c_void,
    sw: i32,
    sh: i32,
    params: &[f32; 8],
    out_w: f32,
    out_h: f32,
    fsr: bool,
    frames: u32,
) -> Result<(f64, f64), String> {
    rr.set_fsr_easu(fsr);
    rr.set_scale_bicubic(true);
    // 暖机 4 帧（编译/状态切换后首帧不代表稳态）
    for _ in 0..4 {
        rr.draw_stage(raw, u32::MAX, sw, sh, sw, sh, params, 0.0, 0.0, out_w, out_h, 0.0, false, false)?;
    }
    rr.ctx.Flush();
    let mk = |q: D3D11_QUERY| -> Result<ID3D11Query, String> {
        let desc = D3D11_QUERY_DESC { Query: q, MiscFlags: 0 };
        let mut o: Option<ID3D11Query> = None;
        device.CreateQuery(&desc, Some(&mut o)).map_err(|e| format!("CreateQuery: {}", e))?;
        o.ok_or_else(|| "CreateQuery null".to_string())
    };
    let dj = mk(D3D11_QUERY_TIMESTAMP_DISJOINT)?;
    let q0 = mk(D3D11_QUERY_TIMESTAMP)?;
    let q1 = mk(D3D11_QUERY_TIMESTAMP)?;
    let mut samples: Vec<f64> = Vec::new();
    let szd = std::mem::size_of::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>() as u32;
    let szu = std::mem::size_of::<u64>() as u32;
    for _ in 0..frames {
        rr.ctx.Begin(&dj);
        rr.ctx.End(&q0);
        rr.draw_stage(raw, u32::MAX, sw, sh, sw, sh, params, 0.0, 0.0, out_w, out_h, 0.0, false, false)?;
        rr.ctx.End(&q1);
        rr.ctx.End(&dj);
        rr.ctx.Flush();
        let mut attempts = 0u32;
        let ms = loop {
            let mut djd = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
            let mut t0: u64 = 0;
            let mut t1: u64 = 0;
            let ready = rr
                .ctx
                .GetData(&dj, Some(&mut djd as *mut _ as *mut c_void), szd, 0)
                .is_ok()
                && djd.Frequency != 0
                && !djd.Disjoint.as_bool();
            if ready
                && rr.ctx.GetData(&q0, Some(&mut t0 as *mut _ as *mut c_void), szu, 0).is_ok()
                && rr.ctx.GetData(&q1, Some(&mut t1 as *mut _ as *mut c_void), szu, 0).is_ok()
                && t1 > t0
            {
                break (t1 - t0) as f64 * 1000.0 / djd.Frequency as f64;
            }
            attempts += 1;
            if attempts > 20_000_000 {
                return Err("GPU timestamp query timeout".to_string());
            }
            std::thread::yield_now();
        };
        samples.push(ms);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = samples.len();
    let mean = samples.iter().sum::<f64>() / n as f64;
    let median = if n % 2 == 1 {
        samples[n / 2]
    } else {
        (samples[n / 2 - 1] + samples[n / 2]) * 0.5
    };
    Ok((mean, median))
}

pub fn run() -> Result<(), String> {
    let out = std::env::var("RUSTDY_FSR_OUT").unwrap_or_else(|_| "fsr_report".to_string());
    std::fs::create_dir_all(&out).map_err(|e| format!("create out dir: {}", e))?;
    unsafe {
        let hwnd = crate::render::create_window("Rustreel FSR SelfTest", WIN_W as i32, WIN_H as i32, false)?;
        let mut dev: Option<ID3D11Device> = None;
        let mut ctx: Option<ID3D11DeviceContext> = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HINSTANCE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .map_err(|e| format!("D3D11CreateDevice: {}", e))?;
        let device = dev.ok_or("device null")?;
        let mut rr = crate::render::Renderer::new(
            device.as_raw(),
            hwnd,
            WIN_W,
            WIN_H,
            crate::VS_CSO,
            crate::PS_CSO,
        )?;
        rr.set_cas_level(0);
        rr.set_deband_level(0);
        let (params, _, _) = crate::session::color_params(1, 1, 1080);
        let mut manifest = String::from("case,source,output,filter,tenengrad,hash,file\n");

        // ---------- 1) 放大 A/B：1080p 源 -> 2560x1440 窗口 ----------
        let (sw, sh) = (1920u32, 1080u32);
        let rgba = crate::cas_selftest::scene_rgba(sw, sh);
        let nv12 = crate::scaling_selftest::rgba_to_nv12(&rgba, sw, sh);
        let tex = crate::scaling_selftest::make_nv12(&device, sw, sh, &nv12)?;
        let raw = tex.as_raw();
        let mut ups: Vec<(String, f64, u64, Vec<u8>)> = Vec::new();
        for (fname, fsr) in [("bicubic", false), ("easu", true)] {
            rr.set_fsr_easu(fsr);
            rr.set_scale_bicubic(true);
            rr.draw_stage(
                raw, u32::MAX, sw as i32, sh as i32, sw as i32, sh as i32, &params,
                0.0, 0.0, WIN_W as f32, WIN_H as f32, 0.0, false, false,
            )?;
            rr.ctx.Flush();
            let (w, h, rgb) = rr.capture_backbuffer_rgb()?;
            let tg = crate::scaling_selftest::tenengrad(&rgb, w, h);
            let hsh = fnv1a(&rgb);
            let file = format!("upscale_1080p_to_1440p_{}.png", fname);
            crate::png::write_rgb_png(&format!("{}/{}", out, file), w, h, &rgb)?;
            println!("[fsr] upscale {} tenengrad={:.1} hash={:016x} -> {}", fname, tg, hsh, file);
            manifest.push_str(&format!(
                "upscale,1920x1080,2560x1440,{},{:.1},{:016x},{}\n", fname, tg, hsh, file
            ));
            ups.push((fname.to_string(), tg, hsh, rgb));
        }
        if ups[0].2 == ups[1].2 {
            return Err("EASU 放大输出与 bicubic 完全一致（EASU 未生效？）".to_string());
        }
        let tg_bic = ups[0].1;
        let tg_easu = ups[1].1;
        let delta_pct = 100.0 * (tg_easu - tg_bic) / tg_bic.max(1.0);
        println!(
            "[fsr] upscale A/B: bicubic={:.1} easu={:.1} delta={:+.1}%",
            tg_bic, tg_easu, delta_pct
        );
        // 局部对比：中心区域裁剪 640x360（左 bicubic / 右 EASU）
        let (crop_w, crop_h, cx, cy) = (640u32, 360u32, (WIN_W - 640) / 2, (WIN_H - 360) / 2);
        let c_bic = crate::cas_selftest::crop_rgb(&ups[0].3, WIN_W, WIN_H, cx, cy, crop_w, crop_h);
        let c_easu = crate::cas_selftest::crop_rgb(&ups[1].3, WIN_W, WIN_H, cx, cy, crop_w, crop_h);
        let cmp = crate::scaling_selftest::hconcat(&c_bic, &c_easu, crop_w, crop_h);
        crate::png::write_rgb_png(&format!("{}/upscale_compare_crop.png", out), crop_w * 2, crop_h, &cmp)?;
        println!("[fsr] upscale_compare_crop.png left=bicubic right=easu");

        // ---------- 2a) 下采样 4K -> 1440p：EASU 必须自动不启用（开关开/关逐字节一致） ----------
        {
            let (dw, dh) = (3840u32, 2160u32);
            let rgba4 = crate::cas_selftest::scene_rgba(dw, dh);
            let nv12_4 = crate::scaling_selftest::rgba_to_nv12(&rgba4, dw, dh);
            let tex4 = crate::scaling_selftest::make_nv12(&device, dw, dh, &nv12_4)?;
            let raw4 = tex4.as_raw();
            let mut hashes = [0u64; 2];
            for (i, fsr) in [false, true].into_iter().enumerate() {
                rr.set_fsr_easu(fsr);
                rr.set_scale_bicubic(true);
                rr.draw_stage(
                    raw4, u32::MAX, dw as i32, dh as i32, dw as i32, dh as i32, &params,
                    0.0, 0.0, WIN_W as f32, WIN_H as f32, 0.0, false, false,
                )?;
                rr.ctx.Flush();
                let (w, h, rgb) = rr.capture_backbuffer_rgb()?;
                hashes[i] = fnv1a(&rgb);
                if fsr {
                    crate::png::write_rgb_png(&format!("{}/downscale_2160p_to_1440p_easu_on.png", out), w, h, &rgb)?;
                }
            }
            if hashes[0] != hashes[1] {
                return Err(format!(
                    "下采样场景 EASU 未自动回退：fsr_off={:016x} fsr_on={:016x}", hashes[0], hashes[1]
                ));
            }
            println!("[fsr] downscale 2160p->1440p auto-fallback OK hash={:016x} (fsr on == off)", hashes[1]);
            manifest.push_str(&format!(
                "downscale,3840x2160,2560x1440,easu_auto_off,0,{:016x},\n", hashes[1]
            ));
        }

        // ---------- 2b) 1:1（1080p 源画 1920x1080 区域）：EASU 同样不启用 ----------
        {
            let mut hashes = [0u64; 2];
            for (i, fsr) in [false, true].into_iter().enumerate() {
                rr.set_fsr_easu(fsr);
                rr.set_scale_bicubic(true);
                rr.draw_stage(
                    raw, u32::MAX, sw as i32, sh as i32, sw as i32, sh as i32, &params,
                    0.0, 0.0, sw as f32, sh as f32, 0.0, false, false,
                )?;
                rr.ctx.Flush();
                let (_, _, rgb) = rr.capture_backbuffer_rgb()?;
                hashes[i] = fnv1a(&rgb);
            }
            if hashes[0] != hashes[1] {
                return Err(format!(
                    "1:1 场景 EASU 未自动回退：fsr_off={:016x} fsr_on={:016x}", hashes[0], hashes[1]
                ));
            }
            println!("[fsr] 1:1 1080p auto-fallback OK hash={:016x} (fsr on == off)", hashes[1]);
            manifest.push_str(&format!(
                "scale_1_1,1920x1080,1920x1080,easu_auto_off,0,{:016x},\n", hashes[1]
            ));
        }

        // ---------- 3) 合成帧 RGBA 路径（插帧送显）：EASU vs bicubic，与真实帧 EASU 对比 ----------
        {
            let srv = crate::cas_selftest::make_scene_srv(&device, sw, sh, &rgba)?;
            let mut syn: Vec<(String, f64, Vec<u8>)> = Vec::new();
            for (fname, fsr) in [("bicubic", false), ("easu", true)] {
                rr.set_fsr_easu(fsr);
                rr.set_scale_bicubic(true);
                rr.draw_stage_rgba(
                    &srv, 0.0, 0.0, WIN_W as f32, WIN_H as f32, sw as i32, sh as i32, 0.0, false,
                )?;
                rr.ctx.Flush();
                let (w, h, rgb) = rr.capture_backbuffer_rgb()?;
                let tg = crate::scaling_selftest::tenengrad(&rgb, w, h);
                let file = format!("synth_rgba_1440p_{}.png", fname);
                crate::png::write_rgb_png(&format!("{}/{}", out, file), w, h, &rgb)?;
                println!("[fsr] synth rgba {} tenengrad={:.1} -> {}", fname, tg, file);
                manifest.push_str(&format!(
                    "synth_rgba_upscale,1920x1080,2560x1440,{},{:.1},,{}\n", fname, tg, file
                ));
                syn.push((fname.to_string(), tg, rgb));
            }
            if syn[0].2 == syn[1].2 {
                return Err("RGBA 合成帧 EASU 未生效（与 bicubic 输出一致）".to_string());
            }
            let breath = 100.0 * (tg_easu - syn[1].1) / syn[1].1.max(1.0);
            println!(
                "[fsr] synth RGBA: bicubic={:.1} easu={:.1}; real_easu={:.1} vs synth_easu={:.1} breath_delta={:+.1}%",
                syn[0].1, syn[1].1, tg_easu, syn[1].1, breath
            );
            let c_real = crate::cas_selftest::crop_rgb(&ups[1].3, WIN_W, WIN_H, cx, cy, crop_w, crop_h);
            let c_syn = crate::cas_selftest::crop_rgb(&syn[1].2, WIN_W, WIN_H, cx, cy, crop_w, crop_h);
            let cmp2 = crate::scaling_selftest::hconcat(&c_real, &c_syn, crop_w, crop_h);
            crate::png::write_rgb_png(&format!("{}/breathing_real_vs_synth_easu.png", out), crop_w * 2, crop_h, &cmp2)?;
            println!("[fsr] breathing_real_vs_synth_easu.png left=real_nv12_easu right=synth_rgba_easu");
        }

        // ---------- 3b) 原生 1440p 参考：4K 场景面积下采样为 1080p 源，比较 EASU/bicubic 谁更接近原生 1440p ----------
        {
            let (hi_w, hi_h) = (3840u32, 2160u32);
            let hi = crate::cas_selftest::scene_rgba(hi_w, hi_h);
            let gt_rgba = area_resample(&hi, hi_w, hi_h, WIN_W, WIN_H);
            // 参考图转 RGB（10-bit 级精度已由 4K 面积下采样保证；PNG/PSNR 均用 RGB 8-bit）
            let mut gt = Vec::with_capacity((WIN_W * WIN_H * 3) as usize);
            for p in gt_rgba.chunks_exact(4) {
                gt.extend_from_slice(&p[..3]);
            }
            let src_rgba = area_resample(&hi, hi_w, hi_h, sw, sh);
            let nv_src = crate::scaling_selftest::rgba_to_nv12(&src_rgba, sw, sh);
            let tex_src = crate::scaling_selftest::make_nv12(&device, sw, sh, &nv_src)?;
            let mut psnr = [0f64; 2];
            let mut tg = [0f64; 2];
            for (i, fsr) in [false, true].into_iter().enumerate() {
                rr.set_fsr_easu(fsr);
                rr.set_scale_bicubic(true);
                rr.draw_stage(
                    tex_src.as_raw(), u32::MAX, sw as i32, sh as i32, sw as i32, sh as i32, &params,
                    0.0, 0.0, WIN_W as f32, WIN_H as f32, 0.0, false, false,
                )?;
                rr.ctx.Flush();
                let (w, h, rgb) = rr.capture_backbuffer_rgb()?;
                psnr[i] = psnr_rgb(&rgb, &gt);
                tg[i] = crate::scaling_selftest::tenengrad(&rgb, w, h);
                let file = format!("native1440p_gt_{}.png", if fsr { "easu" } else { "bicubic" });
                crate::png::write_rgb_png(&format!("{}/{}", out, file), w, h, &rgb)?;
            }
            let gt_tg = crate::scaling_selftest::tenengrad(&gt, WIN_W, WIN_H);
            crate::png::write_rgb_png(&format!("{}/native1440p_gt_reference.png", out), WIN_W, WIN_H, &gt)?;
            println!(
                "[fsr] native1440p GT: gt_tenengrad={:.1} | bicubic psnr={:.2}dB tg={:.1} | easu psnr={:.2}dB tg={:.1} | psnr_delta={:+.2}dB",
                gt_tg, psnr[0], tg[0], psnr[1], tg[1], psnr[1] - psnr[0]
            );
            manifest.push_str(&format!(
                "native_gt_psnr_4480to1080src,3840x2160,2560x1440,bicubic,{:.1},{:.2},\n", tg[0], psnr[0]
            ));
            manifest.push_str(&format!(
                "native_gt_psnr_4480to1080src,3840x2160,2560x1440,easu,{:.1},{:.2},\n", tg[1], psnr[1]
            ));

            // 默认画质档（CAS 低档）下再测一次：真实默认管线的 EASU vs bicubic 接近度。
            rr.set_cas_level(1);
            let mut psnr_cas = [0f64; 2];
            let mut tg_cas = [0f64; 2];
            for (i, fsr) in [false, true].into_iter().enumerate() {
                rr.set_fsr_easu(fsr);
                rr.set_scale_bicubic(true);
                rr.draw_stage(
                    tex_src.as_raw(), u32::MAX, sw as i32, sh as i32, sw as i32, sh as i32, &params,
                    0.0, 0.0, WIN_W as f32, WIN_H as f32, 0.0, false, false,
                )?;
                rr.ctx.Flush();
                let (w, h, rgb) = rr.capture_backbuffer_rgb()?;
                psnr_cas[i] = psnr_rgb(&rgb, &gt);
                tg_cas[i] = crate::scaling_selftest::tenengrad(&rgb, w, h);
                if fsr {
                    crate::png::write_rgb_png(&format!("{}/native1440p_gt_easu_cas_low.png", out), w, h, &rgb)?;
                }
            }
            println!(
                "[fsr] native1440p GT + CAS low: bicubic psnr={:.2}dB tg={:.1} | easu psnr={:.2}dB tg={:.1} | psnr_delta={:+.2}dB",
                psnr_cas[0], tg_cas[0], psnr_cas[1], tg_cas[1], psnr_cas[1] - psnr_cas[0]
            );
            manifest.push_str(&format!(
                "native_gt_psnr_cas_low,3840x2160,2560x1440,bicubic,{:.1},{:.2},\n", tg_cas[0], psnr_cas[0]
            ));
            manifest.push_str(&format!(
                "native_gt_psnr_cas_low,3840x2160,2560x1440,easu,{:.1},{:.2},\n", tg_cas[1], psnr_cas[1]
            ));
            rr.set_cas_level(0);
        }

        // ---------- 4) GPU 耗时：1920x1080 -> 2560x1440 同条件 bicubic vs EASU ----------
        {
            let frames = 24u32;
            let (bic_mean, bic_med) = measure_gpu_ms(
                &mut rr, &device, raw, sw as i32, sh as i32, &params,
                WIN_W as f32, WIN_H as f32, false, frames,
            )?;
            let (easu_mean, easu_med) = measure_gpu_ms(
                &mut rr, &device, raw, sw as i32, sh as i32, &params,
                WIN_W as f32, WIN_H as f32, true, frames,
            )?;
            println!(
                "[fsr] gpu draw 1080p->1440p: bicubic mean={:.3}ms median={:.3}ms; easu mean={:.3}ms median={:.3}ms; delta_mean={:+.3}ms",
                bic_mean, bic_med, easu_mean, easu_med, easu_mean - bic_mean
            );
            manifest.push_str(&format!(
                "gpu_ms,1920x1080,2560x1440,bicubic,{:.3},,\n", bic_med
            ));
            manifest.push_str(&format!(
                "gpu_ms,1920x1080,2560x1440,easu,{:.3},,\n", easu_med
            ));
        }

        rr.set_scale_bicubic(true);
        rr.set_fsr_easu(true);
        let lost = rr.check_device_lost();
        std::fs::write(format!("{}/manifest.csv", out), manifest).map_err(|e| format!("write manifest: {}", e))?;
        println!("[fsr] RESULT=PASS device_lost={:?} out={}", lost, out);
        Ok(())
    }
}