//! 插帧管线自检：不需要网络、不需要视频文件，用合成 NV12 帧验证端到端正确性。
//!
//! 判定全部确定性、无人眼目测：
//! 1. **分辨率不变**：输出 RGBA 纹理尺寸 == 源 NV12 尺寸；
//! 2. **非黑屏非纯色**：输出平均亮度与动态范围合理；
//! 3. **运动补偿真的生效**：A 整体右移 4px 得到 B，t=0.5 的合成帧应落在「右移 2px」，
//!    因此 `MAD(out, mid) < MAD(out, A)` 且 `MAD(out, mid) < MAD(out, B)`；
//! 4. **优于线性混合**：位移画面直接平均会产生双影，运动补偿应更清晰；
//! 5. **可重复**：连续两次合成同一 t 结果一致；
//! 6. **时间方向正确**：t=0 贴近 A，t=1 贴近 B。
//!
//! 测试图用确定性伪随机噪声 + 低频渐变（非周期纹理）：周期条纹在位移=半周期时反相，
//! 会让块匹配退化到错误解，不能用于验证运动补偿。

use std::ffi::c_void;

use windows::core::Interface;
use windows::Win32::Foundation::HINSTANCE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const W: u32 = 320;
const H: u32 = 192;
const SHIFT: i32 = 8;

fn lcg(seed: &mut u64) -> u8 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    ((*seed >> 33) & 0xFF) as u8
}

/// 低频 value noise：在 `cell` 像素网格上取随机值再双线性插值。
/// 关键：像素级独立噪声在位移后完全不可匹配，块匹配会失效；
/// 必须让纹理在 >= 16px 的尺度上有结构，4px 位移才是可解的。
fn value_noise(w: usize, h: usize, cell: usize, seed0: u64) -> Vec<f32> {
    let gw = w / cell + 2;
    let gh = h / cell + 2;
    let mut g = vec![0f32; gw * gh];
    let mut seed = seed0;
    for v in g.iter_mut() {
        *v = lcg(&mut seed) as f32 / 255.0;
    }
    let mut out = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / cell as f32;
            let fy = y as f32 / cell as f32;
            let x0 = fx.floor() as usize;
            let y0 = fy.floor() as usize;
            let tx = fx - x0 as f32;
            let ty = fy - y0 as f32;
            let g00 = g[y0 * gw + x0];
            let g10 = g[y0 * gw + x0 + 1];
            let g01 = g[(y0 + 1) * gw + x0];
            let g11 = g[(y0 + 1) * gw + x0 + 1];
            let a = g00 * (1.0 - tx) + g10 * tx;
            let b = g01 * (1.0 - tx) + g11 * tx;
            out[y * w + x] = a * (1.0 - ty) + b * ty;
        }
    }
    out
}

/// 生成一帧 NV12 测试图：多尺度结构化纹理 + 硬边方块，整体右移 `dx` 像素。
fn make_nv12(dx: i32) -> (Vec<u8>, Vec<u8>) {
    let w = W as usize;
    let h = H as usize;
    // 三个尺度叠加：大块(32px) + 中块(16px) + 细节(8px)
    let n32 = value_noise(w, h, 32, 0x1111_2222_3333_4444);
    let n16 = value_noise(w, h, 16, 0x5555_6666_7777_8888);
    let n8 = value_noise(w, h, 8, 0x9999_AAAA_BBBB_CCCC);
    let n4 = value_noise(w, h, 4, 0xDDDD_EEEE_FFFF_0000);
    let mut base = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let mut v = 0.34 * n32[i] + 0.24 * n16[i] + 0.24 * n8[i] + 0.18 * n4[i];
            // 硬边方块：提供强梯度锚点，进一步保证唯一匹配
            let bx = (x / 40) % 3;
            let by = (y / 40) % 3;
            if (bx + by) % 2 == 0 && (x % 40) > 12 && (y % 40) > 12 {
                v = 1.0 - v;
            }
            base[i] = (16.0 + v.clamp(0.0, 1.0) * 219.0) as u8;
        }
    }
    let mut y_plane = vec![16u8; w * h];
    for row in 0..h {
        for col in 0..w {
            let sx = col as i32 - dx;
            if sx >= 0 && sx < W as i32 {
                y_plane[row * w + col] = base[row * w + sx as usize];
            }
        }
    }
    let (cw, ch) = (w / 2, h / 2);
    let mut uv = vec![128u8; cw * ch * 2];
    for row in 0..ch {
        for col in 0..cw {
            let sx = col as i32 - dx / 2;
            let (u, v) = if (0..cw as i32).contains(&sx) {
                let t = sx as f32 / cw as f32;
                ((128.0 - 50.0 * t) as u8, (128.0 + 70.0 * t) as u8)
            } else {
                (128u8, 128u8)
            };
            let i = (row * cw + col) * 2;
            uv[i] = u;
            uv[i + 1] = v;
        }
    }
    (y_plane, uv)
}


/// 生成一张与 A 完全无关的图（跨镜头场景），用于验证切镜检测。
fn make_nv12_cut() -> (Vec<u8>, Vec<u8>) {
    let w = W as usize;
    let h = H as usize;
    let n = value_noise(w, h, 12, 0xDEAD_BEEF_CAFE_F00D);
    let mut y = vec![16u8; w * h];
    for i in 0..w * h {
        // 与 A 反相 + 不同噪声分布：平均绝对差很大
        y[i] = (16.0 + (1.0 - n[i]).clamp(0.0, 1.0) * 219.0) as u8;
    }
    let (cw, ch) = (w / 2, h / 2);
    let mut uv = vec![128u8; cw * ch * 2];
    for i in 0..cw * ch {
        uv[i * 2] = 200;
        uv[i * 2 + 1] = 60;
    }
    (y, uv)
}

struct Dev {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
}

unsafe fn create_device() -> Result<Dev, String> {
    let mut dev: Option<ID3D11Device> = None;
    let mut ctx: Option<ID3D11DeviceContext> = None;
    let r = D3D11CreateDevice(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        HINSTANCE::default(),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        None,
        D3D11_SDK_VERSION,
        Some(&mut dev),
        None,
        Some(&mut ctx),
    );
    if r.is_err() {
        return Err(format!("D3D11CreateDevice(HARDWARE) failed: {:?}", r.err()));
    }
    match (dev, ctx) {
        (Some(d), Some(c)) => Ok(Dev { device: d, ctx: c }),
        _ => Err("D3D11CreateDevice returned null device/context".into()),
    }
}

/// 建 Y 平面（R8_UNORM）纹理与 SRV。
unsafe fn make_plane_r8(d: &Dev, w: u32, h: u32, data: &[u8]) -> Result<ID3D11ShaderResourceView, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: data.as_ptr() as *const c_void,
        SysMemPitch: w,
        SysMemSlicePitch: 0,
    };
    let mut t: Option<ID3D11Texture2D> = None;
    d.device
        .CreateTexture2D(&desc, Some(&init), Some(&mut t))
        .map_err(|e| format!("plane R8 CreateTexture2D: {}", e))?;
    let tex = t.ok_or("plane R8 null")?;
    let res: ID3D11Resource = tex.cast().map_err(|e| format!("plane R8 cast: {}", e))?;
    let mut o: Option<ID3D11ShaderResourceView> = None;
    d.device
        .CreateShaderResourceView(&res, None, Some(&mut o))
        .map_err(|e| format!("plane R8 SRV: {}", e))?;
    o.ok_or_else(|| "plane R8 SRV null".to_string())
}

/// 建 UV 平面（R8G8_UNORM）纹理与 SRV。
unsafe fn make_plane_rg8(d: &Dev, w: u32, h: u32, data: &[u8]) -> Result<ID3D11ShaderResourceView, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: data.as_ptr() as *const c_void,
        SysMemPitch: w * 2,
        SysMemSlicePitch: 0,
    };
    let mut t: Option<ID3D11Texture2D> = None;
    d.device
        .CreateTexture2D(&desc, Some(&init), Some(&mut t))
        .map_err(|e| format!("plane R8G8 CreateTexture2D: {}", e))?;
    let tex = t.ok_or("plane R8G8 null")?;
    let res: ID3D11Resource = tex.cast().map_err(|e| format!("plane R8G8 cast: {}", e))?;
    let mut o: Option<ID3D11ShaderResourceView> = None;
    d.device
        .CreateShaderResourceView(&res, None, Some(&mut o))
        .map_err(|e| format!("plane R8G8 SRV: {}", e))?;
    o.ok_or_else(|| "plane R8G8 SRV null".to_string())
}

fn mad_gray(a: &[u8], b: &[u8]) -> f64 {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0.0;
    }
    let s: u64 = a[..n]
        .iter()
        .zip(&b[..n])
        .map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as u64)
        .sum();
    s as f64 / n as f64
}

fn rgba_to_gray(rgba: &[u8], w: u32, h: u32) -> Vec<u8> {
    let mut g = vec![0u8; (w * h) as usize];
    for i in 0..(w * h) as usize {
        let o = i * 4;
        let l = 0.2126 * rgba[o] as f32 + 0.7152 * rgba[o + 1] as f32 + 0.0722 * rgba[o + 2] as f32;
        g[i] = l.round().clamp(0.0, 255.0) as u8;
    }
    g
}

/// limited-range Y（16..235）→ RGB 灰度域，才能与管线输出直接比较。
fn y_to_gray(y: &[u8]) -> Vec<u8> {
    y.iter()
        .map(|v| (((*v as f32 - 16.0) * (255.0 / 219.0)).round().clamp(0.0, 255.0)) as u8)
        .collect()
}

pub fn run() -> Result<(), String> {
    unsafe { run_inner() }
}

unsafe fn run_inner() -> Result<(), String> {
    let d = create_device()?;
    let mut failures: Vec<String> = Vec::new();
    let mut passed = 0u32;

    let (ya, uva) = make_nv12(0);
    let (yb, uvb) = make_nv12(SHIFT);
    let (ymid, _) = make_nv12(SHIFT / 2);
    let ga = y_to_gray(&ya);
    let gb = y_to_gray(&yb);
    let gmid = y_to_gray(&ymid);

    let ya_srv = make_plane_r8(&d, W, H, &ya)?;
    let uva_srv = make_plane_rg8(&d, W / 2, H / 2, &uva)?;
    let yb_srv = make_plane_r8(&d, W, H, &yb)?;
    let uvb_srv = make_plane_rg8(&d, W / 2, H / 2, &uvb)?;

    let params: [f32; 8] = [
        16.0 / 255.0,
        255.0 / 219.0,
        128.0 / 255.0,
        255.0 / 224.0,
        1.5748,
        0.1873,
        0.4681,
        1.8556,
    ];

    let mut ip = crate::interp::Interp::new(&d.device, W, H, 0.5)?;
    println!(
        "[selftest] pipeline {}x{} flow={}x{}",
        ip.full_w, ip.full_h, ip.flow_w, ip.flow_h
    );

    let (ow, oh) = ip.out_size();
    if (ow, oh) != (W, H) {
        failures.push(format!("分辨率被改变: 输出 {}x{} != 源 {}x{}", ow, oh, W, H));
    } else {
        println!("[selftest] PASS 1/7 分辨率不变 {}x{}", ow, oh);
        passed += 1;
    }

    ip.upload_planes(&d.ctx, 0, &ya_srv, &uva_srv, &params)?;
    ip.upload_planes(&d.ctx, 1, &yb_srv, &uvb_srv, &params)?;
    ip.solve_flow(&d.ctx, 2, true)?;
    println!("[selftest] flow ready={}", ip.ready);
    // 诊断：光流值应为「A->B 位移」= -SHIFT/2（光流分辨率 = 半分辨率，故 -SHIFT/4 光流像素）
    // 直接读 pred 场，确认 predict 阶段是否真的清零
    for dir in 0..2 {
        match ip.read_pred_stats(&d.device, &d.ctx, dir) {
            Ok((mnx, mxx, ax, ay)) => println!("[selftest] pred[{}] x[{:.2}..{:.2}] mean=({:.2},{:.2})", dir, mnx, mxx, ax, ay),
            Err(e) => println!("[selftest] pred[{}] failed: {}", dir, e),
        }
    }
    for dir in 0..2 {
        match ip.read_flow_stats(&d.device, &d.ctx, dir) {
            Ok((mnx, mxx, avx, avy)) => println!(
                "[selftest] flow[{}] x[{:.2}..{:.2}] mean=({:.2},{:.2}) 期望 x≈{}",
                dir, mnx, mxx, avx, avy,
                if dir == 0 { (SHIFT as f32) / 4.0 } else { -(SHIFT as f32) / 4.0 }
            ),
            Err(e) => println!("[selftest] flow[{}] readback failed: {}", dir, e),
        }
    }
    for slot in 0..2 {
        match ip.read_luma_stats(&d.device, &d.ctx, slot) {
            Ok((mn, mx, av)) => println!("[selftest] luma[{}] min={:.0} max={:.0} mean={:.1}", slot, mn, mx, av),
            Err(e) => println!("[selftest] luma[{}] failed: {}", slot, e),
        }
    }
    // 切镜检测基线：同一场景、1px 位移的相邻帧。
    // 必须与 shell 路径同序：upload(slot1) -> solve_flow -> cut_score，
    // 因为 cs_cut 用 dense[0]（前向光流）把 B 补偿回 A；跳过 solve_flow 会读到上一对的陈旧光流。
    let (ysmall, uvsmall) = make_nv12(1);
    let ys_srv = make_plane_r8(&d, W, H, &ysmall)?;
    let uvs_srv = make_plane_rg8(&d, W / 2, H / 2, &uvsmall)?;
    ip.upload_planes(&d.ctx, 1, &ys_srv, &uvs_srv, &params)?;
    ip.solve_flow(&d.ctx, 2, false)?;
    let cut_same = ip.cut_score(&d.device, &d.ctx)?;
    // 恢复 B 作为 slot 1，供后续合成测试使用
    ip.upload_planes(&d.ctx, 1, &yb_srv, &uvb_srv, &params)?;
    ip.solve_flow(&d.ctx, 2, false)?;
    ip.synthesize(&d.ctx, 0.5, 2.0, 32.0)?;
    let out_gray = rgba_to_gray(&ip.read_out_rgba(&d.device, &d.ctx)?, W, H);

    let mean: f64 = out_gray.iter().map(|v| *v as f64).sum::<f64>() / out_gray.len() as f64;
    let mn = *out_gray.iter().min().unwrap() as f64;
    let mx = *out_gray.iter().max().unwrap() as f64;
    if mean < 8.0 || (mx - mn) < 20.0 {
        failures.push(format!(
            "输出疑似黑屏或纯色: mean={:.1} min={:.0} max={:.0}",
            mean, mn, mx
        ));
    } else {
        println!(
            "[selftest] PASS 2/7 输出非黑非纯色 mean={:.1} range={:.0}..{:.0}",
            mean, mn, mx
        );
        passed += 1;
    }

    let d_mid = mad_gray(&out_gray, &gmid);
    let d_a = mad_gray(&out_gray, &ga);
    let d_b = mad_gray(&out_gray, &gb);
    println!(
        "[selftest] MAD out~mid={:.2} out~A={:.2} out~B={:.2} A~B={:.2}",
        d_mid,
        d_a,
        d_b,
        mad_gray(&ga, &gb)
    );
    if !(d_mid < d_a && d_mid < d_b) {
        failures.push(format!(
            "运动补偿未生效: 合成帧更接近端点而非中间位置 (mid={:.2} A={:.2} B={:.2})",
            d_mid, d_a, d_b
        ));
    } else {
        println!("[selftest] PASS 3/7 运动补偿生效（合成帧落在 A/B 中间位置）");
        passed += 1;
    }

    let mut lin = vec![0u8; gmid.len()];
    for i in 0..lin.len() {
        lin[i] = ((ya[i] as u16 + yb[i] as u16) / 2) as u8;
    }
    let lin_g = y_to_gray(&lin);
    let d_lin = mad_gray(&lin_g, &gmid);
    println!(
        "[selftest] 线性混合 MAD(lin~mid)={:.2}   本实现 MAD(out~mid)={:.2}   改善 {:.1}%",
        d_lin,
        d_mid,
        (1.0 - d_mid / d_lin.max(0.01)) * 100.0
    );
    if d_mid >= d_lin {
        failures.push(format!(
            "合成质量未优于线性混合: out={:.2} lin={:.2}",
            d_mid, d_lin
        ));
    } else {
        println!("[selftest] PASS 4/7 合成质量优于线性混合");
        passed += 1;
    }

    ip.synthesize(&d.ctx, 0.5, 2.0, 32.0)?;
    let out2 = rgba_to_gray(&ip.read_out_rgba(&d.device, &d.ctx)?, W, H);
    let diff = mad_gray(&out2, &out_gray);
    if diff > 0.01 {
        failures.push(format!("同一 t 两次合成结果不一致: MAD={:.4}", diff));
    } else {
        println!("[selftest] PASS 5/7 可重复（两次合成 MAD={:.4}）", diff);
        passed += 1;
    }

    ip.synthesize(&d.ctx, 0.0, 2.0, 32.0)?;
    let g0 = rgba_to_gray(&ip.read_out_rgba(&d.device, &d.ctx)?, W, H);
    ip.synthesize(&d.ctx, 1.0, 2.0, 32.0)?;
    let g1 = rgba_to_gray(&ip.read_out_rgba(&d.device, &d.ctx)?, W, H);
    let e0 = mad_gray(&g0, &ga);
    let e0w = mad_gray(&g0, &gb);
    let e1 = mad_gray(&g1, &gb);
    let e1w = mad_gray(&g1, &ga);
    println!(
        "[selftest] t=0 MAD~A={:.2} (~B={:.2}) ; t=1 MAD~B={:.2} (~A={:.2})",
        e0, e0w, e1, e1w
    );
    if e0 <= e0w && e1 <= e1w {
        println!("[selftest] PASS 6/7 时间方向正确（t=0≈A，t=1≈B）");
        passed += 1;
    } else {
        failures.push(format!(
            "时间方向可疑: t=0 A={:.2}/B={:.2} ; t=1 B={:.2}/A={:.2}",
            e0, e0w, e1, e1w
        ));
    }

    // 7) 切镜检测：换成完全不同的画面，分数应显著高于同场景
    {
        let (yc, uvc) = make_nv12_cut();
        let yc_srv = make_plane_r8(&d, W, H, &yc)?;
        let uvc_srv = make_plane_rg8(&d, W / 2, H / 2, &uvc)?;
        ip.upload_planes(&d.ctx, 1, &yc_srv, &uvc_srv, &params)?;
        ip.solve_flow(&d.ctx, 2, false)?;
        let cut_diff = ip.cut_score(&d.device, &d.ctx)?;
        // 直接算 CPU 参考值，确认 shader 累加是否真的工作
        let mut cpu_sum = 0f64;
        for i in 0..(W * H) as usize {
            cpu_sum += (ya[i] as f64 - yc[i] as f64).abs();
        }
        let cpu_ref = cpu_sum / (W * H) as f64;
        println!("[selftest] CPU 参考 cut_score(ya,yc) = {:.2}", cpu_ref);
        println!(
            "[selftest] cut_score 同场景={:.2}  跨场景={:.2}  (阈值 16.0)",
            cut_same, cut_diff
        );
        // 关键：同场景的正常运动（1px/帧）绝不能被判成切镜
        if cut_same > 16.0 {
            failures.push(format!(
                "同场景被误判为切镜: 1px/帧位移的残差={:.2} > 阈值 16.0",
                cut_same
            ));
        }
        if cut_diff > cut_same * 2.0 + 4.0 && cut_diff > 16.0 {
            println!("[selftest] PASS 7/7 切镜检测可区分跨镜头");
            passed += 1;
        } else {
            failures.push(format!(
                "切镜检测区分度不足: 同场景={:.2} 跨场景={:.2}",
                cut_same, cut_diff
            ));
        }
    }

    if failures.is_empty() {
        println!("[selftest] RESULT=PASS {}/7", passed);
        Ok(())
    } else {
        for f in &failures {
            println!("[selftest] FAIL {}", f);
        }
        println!(
            "[selftest] RESULT=FAIL {}/6 ({} 项失败)",
            passed,
            failures.len()
        );
        Err(format!("{} 项自检失败", failures.len()))
    }
}
