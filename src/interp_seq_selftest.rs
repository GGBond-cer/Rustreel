//! 插帧「播放序列」集成自检：模拟真实播放循环的帧推进，验证 A/B 乒乓与插帧节奏。
//!
//! `interp-selftest` 只验证单对帧的合成正确性；本自检验证**连续多帧的管线状态机**，
//! 这是真实播放路径真正依赖的部分：
//!
//! 1. **A/B 乒乓正确**：喂 A→B→C→D 四帧，每对相邻帧的光流都必须对应真实的相邻帧，
//!    而不是「自己和自己」（后者光流恒为 0，插帧等于线性混合，属于静默失效）。
//! 2. **每对帧只生成一次**：`n` 张合成帧的节奏由 `n = round(target/src)` 决定。
//! 3. **切镜后恢复**：跨镜头跳过一次后，下一对同场景帧必须能正常插帧。
//! 4. **swap 后 A 是上一帧 B**：swap 之后 slot0 的 RGB 必须等于上一帧 B 的内容。
//!
//! 全部判定为确定性数值比较，无人眼目测。

use std::ffi::c_void;

use windows::core::Interface;
use windows::Win32::Foundation::HINSTANCE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

const W: u32 = 320;
const H: u32 = 192;
/// 相邻帧位移（全分辨率像素），保证光流可解
const STEP: i32 = 8;

fn lcg(seed: &mut u64) -> u8 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    ((*seed >> 33) & 0xFF) as u8
}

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

/// 生成场景底图（不位移），供多个位移帧共享同一场景。
fn scene_base(seed: u64) -> Vec<u8> {
    let w = W as usize;
    let h = H as usize;
    let n32 = value_noise(w, h, 32, seed);
    let n16 = value_noise(w, h, 16, seed ^ 0x5555);
    let n8 = value_noise(w, h, 8, seed ^ 0xAAAA);
    let mut base = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let mut v = 0.5 * n32[i] + 0.3 * n16[i] + 0.2 * n8[i];
            let bx = (x / 40) % 3;
            let by = (y / 40) % 3;
            if (bx + by) % 2 == 0 && (x % 40) > 12 && (y % 40) > 12 {
                v = 1.0 - v;
            }
            base[i] = (16.0 + v.clamp(0.0, 1.0) * 219.0) as u8;
        }
    }
    base
}

/// 从场景底图取一帧，整体右移 `dx` 像素。
fn frame_at(base: &[u8], dx: i32) -> (Vec<u8>, Vec<u8>) {
    let w = W as usize;
    let h = H as usize;
    let mut y = vec![16u8; w * h];
    for row in 0..h {
        for col in 0..w {
            let sx = col as i32 - dx;
            if sx >= 0 && sx < W as i32 {
                y[row * w + col] = base[row * w + sx as usize];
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
        return Err(format!("D3D11CreateDevice failed: {:?}", r.err()));
    }
    match (dev, ctx) {
        (Some(d), Some(c)) => Ok(Dev { device: d, ctx: c }),
        _ => Err("null device/context".into()),
    }
}

unsafe fn plane_r8(d: &Dev, w: u32, h: u32, data: &[u8]) -> Result<ID3D11ShaderResourceView, String> {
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
        .map_err(|e| format!("R8 tex: {}", e))?;
    let tex = t.ok_or("R8 null")?;
    let res: ID3D11Resource = tex.cast().map_err(|e| e.to_string())?;
    let mut o: Option<ID3D11ShaderResourceView> = None;
    d.device
        .CreateShaderResourceView(&res, None, Some(&mut o))
        .map_err(|e| format!("R8 srv: {}", e))?;
    o.ok_or_else(|| "R8 srv null".to_string())
}

unsafe fn plane_rg8(d: &Dev, w: u32, h: u32, data: &[u8]) -> Result<ID3D11ShaderResourceView, String> {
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
        .map_err(|e| format!("RG8 tex: {}", e))?;
    let tex = t.ok_or("RG8 null")?;
    let res: ID3D11Resource = tex.cast().map_err(|e| e.to_string())?;
    let mut o: Option<ID3D11ShaderResourceView> = None;
    d.device
        .CreateShaderResourceView(&res, None, Some(&mut o))
        .map_err(|e| format!("RG8 srv: {}", e))?;
    o.ok_or_else(|| "RG8 srv null".to_string())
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

fn y_to_gray(y: &[u8]) -> Vec<u8> {
    y.iter()
        .map(|v| (((*v as f32 - 16.0) * (255.0 / 219.0)).round().clamp(0.0, 255.0)) as u8)
        .collect()
}

pub fn run() -> Result<(), String> {
    unsafe { run_inner() }
}

/// 模拟 shell 侧的 A/B 乒乓状态机（与 `interp_advance` 同构，但去掉渲染/UI 依赖）。
struct Sequence {
    ip: crate::interp::Interp,
    pair_ready: bool,
    /// 已生成合成帧总数
    generated: u32,
    /// 跳过（切镜）次数
    skipped: u32,
    /// 是否已有历史光流可作预测
    had_pair: bool,
}

impl Sequence {
    /// 喂一帧；返回本次生成的合成帧数。`n` 为每个源间隔的目标帧数。
    unsafe fn feed(
        &mut self,
        d: &Dev,
        ys: &ID3D11ShaderResourceView,
        uvs: &ID3D11ShaderResourceView,
        params: &[f32; 8],
        n: i32,
    ) -> Result<u32, String> {
        // 首帧进 slot0（A），之后永远进 slot1（B）；swap 后 A 已就位，pair_ready 保持 true。
        let slot = if self.pair_ready { 1 } else { 0 };
        self.ip.upload_planes(&d.ctx, slot, ys, uvs, params)?;
        if !self.pair_ready {
            self.pair_ready = true;
            return Ok(0);
        }
        // 首次没有历史预测，必须 first_pair=true，否则会读到未初始化的 pred 场
        let first = !self.had_pair;
        self.ip.solve_flow(&d.ctx, 2, first)?;
        self.had_pair = true;
        let cut = self.ip.cut_score(&d.device, &d.ctx)?;
        println!("[seq]   cut_score={:.2}", cut);
        if cut > 16.0 {
            // 跨镜头：丢弃这一对，但 B 已经成为新的 A（swap 保持 pair_ready=true）
            self.skipped += 1;
            self.ip.swap();
            return Ok(0);
        }
        let mut made = 0u32;
        for i in 1..n {
            let t = i as f32 / n as f32;
            self.ip.synthesize(&d.ctx, t, 2.0, 32.0)?;
            made += 1;
        }
        self.generated += made;
        // B 变新的 A（pair_ready 保持 true）
        self.ip.swap();
        Ok(made)
    }

    unsafe fn read_flow_mean(
        &self,
        d: &Dev,
    ) -> Result<(f32, f32), String> {
        let (_, _, ax, ay) = self.ip.read_flow_stats(&d.device, &d.ctx, 0)?;
        Ok((ax, ay))
    }
}

unsafe fn run_inner() -> Result<(), String> {
    let d = create_device()?;
    let mut failures: Vec<String> = Vec::new();
    let mut passed = 0u32;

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

    // 同一场景的 4 帧：位移 0, STEP, 2*STEP, 3*STEP（对应 A,B,C,D）
    let base = scene_base(0x1234_5678_9ABC_DEF0);
    let mut frames: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = Vec::new();
    for k in 0..4 {
        let (y, uv) = frame_at(&base, k * STEP);
        frames.push((y.clone(), uv, y));
    }
    // 每帧的灰度参考（用于后续断言）
    let grays: Vec<Vec<u8>> = frames.iter().map(|f| y_to_gray(&f.2)).collect();

    let mut ip = crate::interp::Interp::new(&d.device, W, H, 0.5)?;
    let mut seq = Sequence {
        ip: std::mem::replace(&mut ip, crate::interp::Interp::new(&d.device, 1, 1, 1.0)?),
        pair_ready: false,
        generated: 0,
        skipped: 0,
        had_pair: false,
    };

    // ---------- 检查 1：A/B 乒乓正确（光流必须是真实相邻帧位移，不能恒为 0）
    let srvs: Vec<(ID3D11ShaderResourceView, ID3D11ShaderResourceView)> = frames
        .iter()
        .map(|(y, uv, _)| {
            (
                plane_r8(&d, W, H, y).unwrap(),
                plane_rg8(&d, W / 2, H / 2, uv).unwrap(),
            )
        })
        .collect();

    let mut flow_means: Vec<(f32, f32)> = Vec::new();
    let mut gen_counts: Vec<u32> = Vec::new();
    for (i, (ys, uvs)) in srvs.iter().enumerate() {
        let made = seq.feed(&d, ys, uvs, &params, 2)?;
        gen_counts.push(made);
        if i >= 1 {
            // 每次 solve_flow 之后读回前向光流均值
            // 注意：feed 内部已 swap，这里读的是 swap 后的 dense[0]，故用绝对值判断
            let m = seq.read_flow_mean(&d)?;
            flow_means.push(m);
        }
        println!("[seq] frame {} -> generated {}", i, made);
    }

    // 期望：30fps 源、target 60 → n=2 → 每对帧生成 1 张
    println!("[seq] gen_counts={:?}", gen_counts);
    if gen_counts == vec![0, 1, 1, 1] {
        println!("[seq] PASS 1/5 节奏正确（首帧 0，之后每对 1 张）");
        passed += 1;
    } else {
        failures.push(format!(
            "节奏错误：期望 [0,1,1,1]，实际 {:?}",
            gen_counts
        ));
    }

    // 光流必须非零（否则 A/B 乒乓坏了，自己在跟自己算光流）
    println!("[seq] flow_means(swap 后 dense[0]) = {:?}", flow_means);
    let all_nonzero = flow_means
        .iter()
        .all(|(x, y)| x.abs() + y.abs() > 0.5);
    if all_nonzero && !flow_means.is_empty() {
        println!("[seq] PASS 2/5 A/B 乒乓正确（光流非零，说明算的是真实相邻帧）");
        passed += 1;
    } else {
        failures.push(format!(
            "A/B 乒乓疑似失效：光流均值为 {:?}（恒 0 说明同一张图在自比）",
            flow_means
        ));
    }

    // ---------- 检查 2：swap 后 slot0 的 RGB 必须等于「上一帧 B」的内容
    // 直接读回 slot0/slot1 的 RGBA，与各帧灰度参考比对。这是对 swap 语义最直接的断言。
    {
        let s0 = seq.ip.read_slot_rgba(&d.device, &d.ctx, 0)?;
        let s1 = seq.ip.read_slot_rgba(&d.device, &d.ctx, 1)?;
        let g_s0 = rgba_to_gray(&s0, W, H);
        let _ = &s1;
        // swap 在每次生成后执行，故循环结束后 A 应等于**最后喂入的帧**（frames[3]），
        // slot1 保留的是 swap 前的旧 A（frames[2]）—— 下一次上传会覆盖它，语义正确。
        let e_a_3 = mad_gray(&g_s0, &grays[3]);
        let e_a_2 = mad_gray(&g_s0, &grays[2]);
        println!(
            "[seq] slot0(A) MAD~f3={:.2} ~f2={:.2}  (期望贴近 f3，即最后喂入的帧)",
            e_a_3, e_a_2
        );
        if e_a_3 < 1.0 && e_a_3 < e_a_2 {
            println!("[seq] PASS 3/5 swap 语义正确（A 恒为最后喂入的帧）");
            passed += 1;
        } else {
            failures.push(format!(
                "swap 语义错误：slot0 应等于最后喂入的 f3（MAD={:.2}，对照 f2={:.2}）",
                e_a_3, e_a_2
            ));
        }
    }

    // ---------- 检查 3：切镜后能恢复
    {
        let other = scene_base(0xDEAD_BEEF_CAFE_F00D);
        let (yo, uvo) = frame_at(&other, 0);
        let so = plane_r8(&d, W, H, &yo)?;
        let souv = plane_rg8(&d, W / 2, H / 2, &uvo)?;
        // 当前 A 是 C（场景 1），喂场景 2 的首帧 → 应触发切镜
        let cut_made = seq.feed(&d, &so, &souv, &params, 2)?;
        // 再喂场景 2 的下一帧 → 应恢复插帧
        let (yo2, uvo2) = frame_at(&other, STEP);
        let so2 = plane_r8(&d, W, H, &yo2)?;
        let so2uv = plane_rg8(&d, W / 2, H / 2, &uvo2)?;
        let resume_made = seq.feed(&d, &so2, &so2uv, &params, 2)?;
        println!(
            "[seq] cut_made={} resume_made={} skipped={}",
            cut_made, resume_made, seq.skipped
        );
        if cut_made == 0 && resume_made == 1 && seq.skipped >= 1 {
            println!("[seq] PASS 4/5 切镜跳过且下一对同场景帧恢复正常插帧");
            passed += 1;
        } else {
            failures.push(format!(
                "切镜恢复失败：cut_made={} resume_made={} skipped={}",
                cut_made, resume_made, seq.skipped
            ));
        }
    }

    // ---------- 检查 5：PTS 跳变（seek）后必须能重建 A/B 对
    {
        // 模拟 seek：清空状态机（与 shell 的 pts jump 分支同构）
        seq.pair_ready = false;
        seq.ip.ready = false;
        seq.had_pair = false;
        let (y1, uv1) = frame_at(&base, 2 * STEP);
        let (y2, uv2) = frame_at(&base, 3 * STEP);
        let s1 = plane_r8(&d, W, H, &y1)?;
        let s1uv = plane_rg8(&d, W / 2, H / 2, &uv1)?;
        let s2 = plane_r8(&d, W, H, &y2)?;
        let s2uv = plane_rg8(&d, W / 2, H / 2, &uv2)?;
        let first = seq.feed(&d, &s1, &s1uv, &params, 2)?;
        let second = seq.feed(&d, &s2, &s2uv, &params, 2)?;
        println!("[seq] seek 后 first={} second={}", first, second);
        if first == 0 && second == 1 {
            println!("[seq] PASS 5/5 PTS 跳变后能重建 A/B 对并恢复插帧");
            passed += 1;
        } else {
            failures.push(format!(
                "seek 后重建失败：first={} second={}（期望 0,1）",
                first, second
            ));
        }
    }

    println!("[seq] total generated={} skipped={}", seq.generated, seq.skipped);
    if failures.is_empty() {
        println!("[seq] RESULT=PASS {}/5", passed);
        Ok(())
    } else {
        for f in &failures {
            println!("[seq] FAIL {}", f);
        }
        println!("[seq] RESULT=FAIL {}/5 ({} 项失败)", passed, failures.len());
        Err(format!("{} 项序列自检失败", failures.len()))
    }
}
