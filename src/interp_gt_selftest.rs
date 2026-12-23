//! 插帧画质 Ground-Truth 基准自检（v1.1.3 新增，仅诊断/验收用途，不参与正常播放）。
//!
//! 与旧 `interp-jitter` 的区别：
//! - 不再用「合成帧 Laplacian 方差接近真实帧」当画质指标（双向错位直接平均会拉低高频方差，显得“干净”实则模糊）；
//! - 在 2x2 超采样下对多图层场景做连续时间参数 `u` 的解析渲染，得到任意时刻 `t` 的精确 Ground Truth（GT），
//!   直接衡量合成帧相对 GT 的 PSNR / SSIM / 纹理梯度保持率，既惩罚模糊也惩罚错位重影；
//! - 额外模拟生产中的「跳对保持 + 下一对 first_pair 恢复」压力序列，检验 hold 恢复后是否出现窄搜索/零流崩坏；
//! - 计算逐对 ghost 的均值与 p95（红线 < 3.0%），以及连续输出序列里「真实帧清晰、合成帧模糊」的画质呼吸差。
//!
//! 用法：Rustreel interp-gt
//! 环境变量：
//!   RUSTDY_GT_SCALE      光流分辨率比例（默认 0.75）
//!   RUSTDY_GT_RADIUS     光流搜索半径档位（默认 3）
//!   RUSTDY_GT_REPORT=1   只打印报告不返回 Err（用于标定基线）
//!   RUSTDY_GT_DUMP_DIR   可选：导出指定场景的 GT / Synth / A / B BMP 对比图

use std::ffi::c_void;

use windows::core::Interface;
use windows::Win32::Foundation::{BOOL, HINSTANCE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::interp::Interp;

const W: usize = 1280;
const H: usize = 720;
const W32: u32 = W as u32;
const H32: u32 = H as u32;

const YUV_PARAMS: [f32; 8] = [
    16.0 / 255.0,
    255.0 / 219.0,
    128.0 / 255.0,
    255.0 / 224.0,
    1.5748,
    0.1873,
    0.4681,
    1.8556,
];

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
        _ => Err("D3D11CreateDevice null".into()),
    }
}

unsafe fn make_tex_srv(
    d: &Dev,
    w: u32,
    h: u32,
    fmt: DXGI_FORMAT,
    pitch: u32,
    data: &[u8],
) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView), String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: fmt,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: data.as_ptr() as *const c_void,
        SysMemPitch: pitch,
        SysMemSlicePitch: 0,
    };
    let mut t: Option<ID3D11Texture2D> = None;
    d.device
        .CreateTexture2D(&desc, Some(&init), Some(&mut t))
        .map_err(|e| format!("CreateTexture2D: {}", e))?;
    let tex = t.ok_or("tex null")?;
    let res: ID3D11Resource = tex.cast().map_err(|e| e.to_string())?;
    let mut srv: Option<ID3D11ShaderResourceView> = None;
    d.device
        .CreateShaderResourceView(&res, None, Some(&mut srv))
        .map_err(|e| format!("CreateSRV: {}", e))?;
    Ok((tex, srv.ok_or("srv null")?))
}


struct GtTimer {
    event: ID3D11Query,
}

impl GtTimer {
    unsafe fn new(d: &Dev) -> Result<Self, String> {
        let desc = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
        let mut o: Option<ID3D11Query> = None;
        d.device
            .CreateQuery(&desc, Some(&mut o))
            .map_err(|e| format!("CreateQuery event: {}", e))?;
        Ok(Self { event: o.ok_or("event query null")? })
    }

    unsafe fn sync(&self, ctx: &ID3D11DeviceContext) -> Result<(), String> {
        ctx.End(&self.event);
        ctx.Flush();
        let start = std::time::Instant::now();
        loop {
            let mut done = BOOL(0);
            let r = ctx.GetData(&self.event, Some(&mut done as *mut _ as *mut c_void), 4, 0);
            if r.is_ok() && done.as_bool() {
                return Ok(());
            }
            if start.elapsed().as_millis() > 2000 {
                return Err("gpu event timeout (>2s)".into());
            }
            std::thread::sleep(std::time::Duration::from_micros(50));
        }
    }

    unsafe fn measure_ms<F: FnMut() -> Result<(), String>>(
        &self,
        ctx: &ID3D11DeviceContext,
        reps: usize,
        mut f: F,
    ) -> Result<f64, String> {
        f()?;
        self.sync(ctx)?;
        let reps = reps.max(1);
        let t0 = std::time::Instant::now();
        for _ in 0..reps {
            f()?;
        }
        self.sync(ctx)?;
        Ok(t0.elapsed().as_secs_f64() * 1000.0 / reps as f64)
    }
}

fn hash2(ix: i32, iy: i32, seed: u32) -> f32 {
    let mut h = (ix as u32).wrapping_mul(0x9E37_79B1) ^ (iy as u32).wrapping_mul(0x85EB_CA77) ^ seed.wrapping_mul(0xC2B2_AE3D);
    h ^= h >> 16;
    h = h.wrapping_mul(0x7FEB_352D);
    h ^= h >> 15;
    h = h.wrapping_mul(0x846C_A68B);
    h ^= h >> 16;
    (h & 0xFFFF) as f32 / 65535.0
}

fn sstep(t: f32) -> f32 {
    t * t * (3.0 - 2.0 * t)
}

fn vnoise(x: f32, y: f32, cell: f32, seed: u32) -> f32 {
    let fx = x / cell;
    let fy = y / cell;
    let x0 = fx.floor() as i32;
    let y0 = fy.floor() as i32;
    let tx = sstep(fx - x0 as f32);
    let ty = sstep(fy - y0 as f32);
    let a = hash2(x0, y0, seed);
    let b = hash2(x0 + 1, y0, seed);
    let c = hash2(x0, y0 + 1, seed);
    let d = hash2(x0 + 1, y0 + 1, seed);
    (a * (1.0 - tx) + b * tx) * (1.0 - ty) + (c * (1.0 - tx) + d * tx) * ty
}

fn texture_rich(x: f32, y: f32, seed: u32) -> [f32; 3] {
    // 多尺度纹理 + 细织物纹理，模拟真实衣物/布景高频细节
    let n = 0.45 * vnoise(x, y, 64.0, seed)
        + 0.30 * vnoise(x, y, 24.0, seed + 1)
        + 0.25 * vnoise(x, y, 9.0, seed + 2);
    let weave = ((x * 0.85 + y * 0.52).sin() * (x * 0.3 - y * 1.1).cos()) * 0.06;
    let base = (0.34 + 0.40 * n + weave).clamp(0.05, 0.95);
    [
        (base * 1.08).clamp(0.0, 1.0),
        (base * 0.98).clamp(0.0, 1.0),
        (base * 0.92).clamp(0.0, 1.0),
    ]
}

fn blend_px(dst: &mut [f32; 3], src: [f32; 3], a: f32) {
    if a <= 0.0 {
        return;
    }
    let a = a.clamp(0.0, 1.0);
    for k in 0..3 {
        dst[k] = dst[k] * (1.0 - a) + src[k] * a;
    }
}

/// 有符号距离到线段（用于胶囊形手臂/腿）
fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (vx, vy) = (bx - ax, by - ay);
    let (wx, wy) = (px - ax, py - ay);
    let t = ((wx * vx + wy * vy) / (vx * vx + vy * vy + 1e-6)).clamp(0.0, 1.0);
    let dx = wx - t * vx;
    let dy = wy - t * vy;
    (dx * dx + dy * dy).sqrt()
}

/// 解析场景：返回 (R,G,B) 线性浮点 0..1。u 为连续源帧序号（A=u0，B=u0+1，GT=u0+t）。
fn render_scene(scene: usize, u: f32, x: f32, y: f32) -> [f32; 3] {
    match scene {
        0 => {
            // 场景 0：非刚性关节舞蹈（旋转手臂 + 高速位移 + 遮挡 + 背景横移）
            let bx = x - 2.2 * u;
            let by = y - 0.6 * u;
            let mut c = texture_rich(bx, by, 11);
            // 后景手臂（在身体后面）
            let cx = 640.0 + 9.5 * u + 28.0 * (0.17 * u).sin();
            let cy = 330.0 + 10.0 * (0.23 * u).sin();
            let sh_lx = cx - 55.0;
            let sh_ly = cy - 60.0;
            let a1 = 2.3 + 0.65 * (0.41 * u).sin();
            let hx1 = sh_lx + 180.0 * a1.cos();
            let hy1 = sh_ly + 180.0 * a1.sin();
            let d_arm1 = sd_segment(x, y, sh_lx, sh_ly, hx1, hy1) - 21.0;
            if d_arm1 < 0.5 {
                let local_x = (x - sh_lx) * a1.cos() + (y - sh_ly) * a1.sin();
                let tex = texture_rich(local_x * 1.2, u * 0.0 + (x - sh_lx) * 0.2, 77);
                let col = [0.78 + (tex[0] - 0.5) * 0.5, 0.30 + (tex[1] - 0.5) * 0.4, 0.26 + (tex[2] - 0.5) * 0.4];
                blend_px(&mut c, col, ((0.5 - d_arm1) * 2.0).clamp(0.0, 1.0));
            }
            // 躯干（椭圆 + 织物纹理 + 斜条纹）
            let ex = (x - cx) / 78.0;
            let ey = (y - (cy + 25.0)) / 112.0;
            let er = (ex * ex + ey * ey).sqrt();
            if er < 1.05 {
                let lx = x - cx;
                let ly = y - (cy + 25.0);
                let t = texture_rich(lx * 1.6, ly * 1.6, 33);
                let stripe = if ((lx + ly * 0.7).abs() % 11.0) < 3.2 { 0.13 } else { 0.0 };
                let col = [0.24 + t[0] * 0.5 + stripe, 0.30 + t[1] * 0.5 + stripe, 0.42 + t[2] * 0.5 + stripe];
                blend_px(&mut c, col, ((1.0 - er) * 14.0).clamp(0.0, 1.0));
            }
            // 前景手臂（在身体前面，挥舞幅度更大 -> 端部位移可达 25+ px/帧）
            let sh_rx = cx + 52.0;
            let sh_ry = cy - 55.0;
            let a2 = 0.7 + 0.75 * (0.37 * u + 1.1).sin();
            let hx2 = sh_rx + 205.0 * a2.cos();
            let hy2 = sh_ry + 205.0 * a2.sin();
            let d_arm2 = sd_segment(x, y, sh_rx, sh_ry, hx2, hy2) - 22.0;
            if d_arm2 < 0.5 {
                let lx = (x - sh_rx) * a2.cos() + (y - sh_ry) * a2.sin();
                let ly = -(x - sh_rx) * a2.sin() + (y - sh_ry) * a2.cos();
                let t = texture_rich(lx * 1.4, ly * 1.4, 91);
                let stripe = if (lx % 13.0).abs() < 2.8 { 0.18 } else { 0.0 };
                let col = [0.86 - t[0] * 0.22 + stripe, 0.52 + t[1] * 0.2 - stripe, 0.20 + t[2] * 0.2];
                blend_px(&mut c, col, ((0.5 - d_arm2) * 2.0).clamp(0.0, 1.0));
            }
            // 头部（带高频发丝纹理）
            let hcx = cx + 6.0 * (0.29 * u).sin();
            let hcy = cy - 135.0;
            let hr = ((x - hcx).powi(2) + (y - hcy).powi(2)).sqrt();
            if hr < 52.0 {
                let dx = x - hcx;
                let dy = y - hcy;
                let mut col = [0.82, 0.64, 0.52];
                if dy < -6.0 || hr > 40.0 {
                    // 头发区域：细密发丝条纹（直接检验涂抹/模糊）
                    let strand = ((dx * 1.9 + (dy * 0.35).sin() * 3.0).sin() * 0.5 + 0.5).powf(2.0);
                    let v = 0.10 + 0.38 * strand + 0.08 * texture_rich(dx * 3.0, dy * 3.0, 55)[0];
                    col = [v * 1.15, v * 0.95, v * 0.85];
                }
                blend_px(&mut c, col, ((51.0 - hr) * 1.5).clamp(0.0, 1.0));
            }
            // 静态高对比字幕条（固定在画面下方，检验运动背景下静态区是否微抖/变糊）
            if y > 636.0 && y < 692.0 {
                let mut on = false;
                let lx = x - 120.0;
                if lx > 0.0 && lx < 640.0 {
                    let cell_x = (lx / 32.0) as usize;
                    let in_cell_x = ((lx % 32.0) / 5.0) as usize; // 0..6（每字 5 列 + 间隔）
                    let row = ((y - 646.0) / 5.0) as usize; // 0..8（前 7 行有效）
                    let glyphs: [[u32; 7]; 6] = [
                        [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
                        [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
                        [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
                        [0b11110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11110],
                        [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
                        [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
                    ];
                    if cell_x < 6 && in_cell_x < 5 && row < 7 {
                        on = (glyphs[cell_x][row] & (1u32 << (4 - in_cell_x))) != 0;
                    }
                }
                blend_px(&mut c, [0.10, 0.10, 0.12], 0.85);
                if on {
                    blend_px(&mut c, [0.95, 0.95, 0.95], 1.0);
                }
            }
            c
        }
        1 => {
            // 场景 1：高速相机横摇（22px/帧）+ 反向运动物体（-14px/帧）+ 静态字幕
            let px = x + 22.0 * u;
            let py = y + 4.0 * u;
            let mut c = texture_rich(px, py, 202);
            // 快速扫过的墙面海报硬边色块
            let wx = (px % 240.0 + 240.0) % 240.0;
            let wy = (py % 200.0 + 200.0) % 200.0;
            if wx > 35.0 && wx < 175.0 && wy > 30.0 && wy < 150.0 {
                let t = texture_rich(px * 2.0, py * 2.0, 303);
                let col = if ((px as i32 / 12) + (py as i32 / 12)) % 2 == 0 {
                    [0.85 - t[0] * 0.2, 0.82 - t[1] * 0.2, 0.75 - t[2] * 0.2]
                } else {
                    [0.16 + t[0] * 0.2, 0.22 + t[1] * 0.2, 0.38 + t[2] * 0.2]
                };
                c = col;
            }
            // 反向运动圆盘（相对速度 36px/帧）
            let ox = 1100.0 - 14.0 * u;
            let oy = 340.0 + 20.0 * (0.2 * u).sin();
            let d = ((x - ox).powi(2) + (y - oy).powi(2)).sqrt();
            if d < 95.0 {
                let t = texture_rich((x - ox) * 1.8, (y - oy) * 1.8, 404);
                let ring = if (d % 16.0) < 5.0 { 0.18 } else { 0.0 };
                c = [0.85 - t[0] * 0.3 + ring, 0.22 + t[1] * 0.2, 0.18 + t[2] * 0.2];
            }
            // 静态字幕（抗大平移）
            if y > 640.0 && y < 688.0 {
                c = [0.12, 0.12, 0.14];
                let lx = (x - 200.0) % 40.0;
                if lx > 4.0 && lx < 24.0 && y > 648.0 && y < 680.0 {
                    c = [0.95, 0.95, 0.95];
                }
            }
            c
        }
        2 => {
            // 场景 2：双向对向交叉运动 + 大遮挡/去遮挡
            let bx = x + 2.5 * u;
            let by = y - 1.0 * u;
            let mut c = texture_rich(bx, by, 505);
            let ax = 380.0 + 12.0 * u;
            let ay = 360.0 + 5.0 * u;
            let bx2 = 920.0 - 15.0 * u;
            let by2 = 360.0 - 4.0 * u;
            // B 在 A 下方层
            let dbx = (x - bx2).abs();
            let dby = (y - by2).abs();
            if dbx < 92.0 && dby < 72.0 {
                let t = texture_rich((x - bx2) * 2.0, (y - by2) * 2.0, 606);
                let chk = if (((x - bx2) as i32 / 10) + ((y - by2) as i32 / 10)) % 2 == 0 { 0.15 } else { 0.0 };
                blend_px(&mut c, [0.18 + t[0] * 0.4 + chk, 0.55 + t[1] * 0.2 - chk, 0.35 + t[2] * 0.2], 1.0);
            }
            let dax = (x - ax).abs();
            let day = (y - ay).abs();
            if dax < 80.0 && day < 95.0 {
                let t = texture_rich((x - ax) * 2.2, (y - ay) * 2.2, 707);
                let st = if ((x - ax).abs() % 9.0) < 2.0 { 0.2 } else { 0.0 };
                blend_px(&mut c, [0.85 - t[0] * 0.3 + st, 0.75 - t[1] * 0.3, 0.25 + t[2] * 0.2 - st], 1.0);
            }
            c
        }
        _ => {
            // 场景 3：低纹理平滑区（d0 极小）里的运动 + 细线条/导线移动 + 局部纹理块
            let bx = x - 6.0 * u;
            let by = y - 1.2 * u;
            let n = vnoise(bx, by, 180.0, 888);
            let base = 0.52 + 0.14 * n; // 极平滑渐变，d0 远低于 0.10
            let mut c = [base * 1.05, base * 0.93, base * 0.85];
            // 局部移动精细纹理块（面积只占 ~12%，四周全是大面积平滑低纹理区）
            let px0 = 180.0 + 14.0 * u;
            let py0 = 150.0 + 4.0 * u;
            let dx = x - px0;
            let dy = y - py0;
            if dx > 0.0 && dx < 260.0 && dy > 0.0 && dy < 220.0 {
                let t = texture_rich(x - 14.0 * u + 14.0 * u, y - 4.0 * u + 4.0 * u, 999);
                c = [0.25 + t[0] * 0.5, 0.28 + t[1] * 0.5, 0.35 + t[2] * 0.5];
            }
            // 贯穿平滑区的 2 条 2px 细亮线随斜向运动（斜率不同 -> 非刚体局部速度差）
            for k in 0..2 {
                let slope = if k == 0 { 0.35 } else { -0.5 };
                let cx_line = 700.0 + (if k == 0 { 18.0 } else { -13.0 }) * u + if k == 0 { 0.0 } else { 320.0 };
                let line_y_at_x = 360.0 + slope * (x - cx_line);
                let d = (y - line_y_at_x).abs();
                if d < 2.0 {
                    blend_px(&mut c, [0.96, 0.96, 0.96], ((2.0 - d) * 1.2).clamp(0.0, 1.0));
                }
            }
            c
        }
    }
}

/// 渲染一帧 RGB（2x2 超采样 box 平均），再做与管线一致的 NV12 量化往返，返回 (Y_u8, UV_r8g8_u8, GT_RGB_u8)。
fn render_frame_yuv(scene: usize, u: f32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let n = W * H;
    let mut rgb = vec![[0f32; 3]; n];
    for y in 0..H {
        for x in 0..W {
            let mut acc = [0f32; 3];
            for sy in 0..2 {
                for sx in 0..2 {
                    let fx = x as f32 + 0.25 + 0.5 * sx as f32;
                    let fy = y as f32 + 0.25 + 0.5 * sy as f32;
                    let c = render_scene(scene, u, fx, fy);
                    for k in 0..3 {
                        acc[k] += c[k] * 0.25;
                    }
                }
            }
            rgb[y * W + x] = acc;
        }
    }
    // Y plane（BT.709 limited range，与 cs_nv12_to_rgb 完全互逆）
    let mut yp = vec![0u8; n];
    let mut yf = vec![0f32; n];
    for i in 0..n {
        let c = rgb[i];
        let l = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
        let yv = 16.0 + l.clamp(0.0, 1.0) * 219.0;
        let yq = yv.round().clamp(0.0, 255.0);
        yp[i] = yq as u8;
        yf[i] = (yq - 16.0) / 219.0;
    }
    // UV 2x2 平均后量化
    let (cw, ch) = (W / 2, H / 2);
    let mut uv = vec![128u8; cw * ch * 2];
    for cy in 0..ch {
        for cx in 0..cw {
            let mut uu = 0f32;
            let mut vv = 0f32;
            for dy in 0..2 {
                for dx in 0..2 {
                    let i = (cy * 2 + dy) * W + (cx * 2 + dx);
                    let c = rgb[i];
                    let y = yf[i];
                    uu += (c[2] - y) / 1.8556;
                    vv += (c[0] - y) / 1.5748;
                }
            }
            let u8v = (128.0 + (uu * 0.25) * 224.0).round().clamp(0.0, 255.0) as u8;
            let v8v = (128.0 + (vv * 0.25) * 224.0).round().clamp(0.0, 255.0) as u8;
            uv[(cy * cw + cx) * 2] = u8v;
            uv[(cy * cw + cx) * 2 + 1] = v8v;
        }
    }
    // 按 cs_nv12 双线性 UV 采样规则重建精确 GT RGB（消除色度子采样网格差异）
    let mut gt = vec![0u8; n * 4];
    for y in 0..H {
        for x in 0..W {
            let i = y * W + x;
            // UV 坐标：u = (x+0.5)*0.5 - 0.5（映射到 cw 宽纹理的 texel 中心）
            let ux = ((x as f32 + 0.5) * 0.5 - 0.5).clamp(0.0, cw as f32 - 1.0);
            let uy = ((y as f32 + 0.5) * 0.5 - 0.5).clamp(0.0, ch as f32 - 1.0);
            let x0 = ux.floor() as usize;
            let y0 = uy.floor() as usize;
            let x1 = (x0 + 1).min(cw - 1);
            let y1 = (y0 + 1).min(ch - 1);
            let ax = ux - x0 as f32;
            let ay = uy - y0 as f32;
            let get = |xx: usize, yy: usize, k: usize| uv[(yy * cw + xx) * 2 + k] as f32 / 255.0;
            let u_tex = (get(x0, y0, 0) * (1.0 - ax) + get(x1, y0, 0) * ax) * (1.0 - ay)
                + (get(x0, y1, 0) * (1.0 - ax) + get(x1, y1, 0) * ax) * ay;
            let v_tex = (get(x0, y0, 1) * (1.0 - ax) + get(x1, y0, 1) * ax) * (1.0 - ay)
                + (get(x0, y1, 1) * (1.0 - ax) + get(x1, y1, 1) * ax) * ay;
            let yy = (yp[i] as f32 / 255.0 - 16.0 / 255.0) * (255.0 / 219.0);
            let uu = (u_tex - 128.0 / 255.0) * (255.0 / 224.0);
            let vv = (v_tex - 128.0 / 255.0) * (255.0 / 224.0);
            let r = (yy + 1.5748 * vv).clamp(0.0, 1.0);
            let g = (yy - 0.1873 * uu - 0.4681 * vv).clamp(0.0, 1.0);
            let b = (yy + 1.8556 * uu).clamp(0.0, 1.0);
            gt[i * 4] = (r * 255.0).round() as u8;
            gt[i * 4 + 1] = (g * 255.0).round() as u8;
            gt[i * 4 + 2] = (b * 255.0).round() as u8;
            gt[i * 4 + 3] = 255;
        }
    }
    (yp, uv, gt)
}

fn to_gray(rgba: &[u8]) -> Vec<f32> {
    let n = W * H;
    let mut g = vec![0f32; n];
    for i in 0..n {
        g[i] = (0.2126 * rgba[i * 4] as f32 + 0.7152 * rgba[i * 4 + 1] as f32 + 0.0722 * rgba[i * 4 + 2] as f32) / 255.0;
    }
    g
}

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let mut se = 0f64;
    let n = W * H * 3;
    for i in 0..W * H {
        for k in 0..3 {
            let d = a[i * 4 + k] as f64 - b[i * 4 + k] as f64;
            se += d * d;
        }
    }
    let mse = se / n as f64;
    if mse < 1e-9 {
        60.0
    } else {
        10.0 * (255.0 * 255.0 / mse).log10()
    }
}

/// 标准 11x11 高斯窗口（sigma=1.5）亮度 SSIM。
fn ssim_luma(sa: &[u8], sb: &[u8]) -> f64 {
    let s = to_gray(sa);
    let t = to_gray(sb);
    let mut kernel = [0f64; 11];
    let mut ks = 0.0;
    for i in 0..11 {
        let x = i as f64 - 5.0;
        kernel[i] = (-x * x / (2.0 * 1.5 * 1.5)).exp();
        ks += kernel[i];
    }
    for k in kernel.iter_mut() {
        *k /= ks;
    }
    let w = W as i32;
    let h = H as i32;
    let mut total = 0f64;
    let mut cnt = 0f64;
    let c1 = 0.01 * 0.01;
    let c2 = 0.03 * 0.03;
    for y in (5..h - 5).step_by(2) {
        for x in (5..w - 5).step_by(2) {
            let mut mx = 0f64;
            let mut my = 0f64;
            for dy in -5..=5 {
                for dx in -5..=5 {
                    let wk = kernel[(dy + 5) as usize] * kernel[(dx + 5) as usize];
                    let idx = ((y + dy) * w + (x + dx)) as usize;
                    mx += wk * s[idx] as f64;
                    my += wk * t[idx] as f64;
                }
            }
            let mut vx = 0f64;
            let mut vy = 0f64;
            let mut cxy = 0f64;
            for dy in -5..=5 {
                for dx in -5..=5 {
                    let wk = kernel[(dy + 5) as usize] * kernel[(dx + 5) as usize];
                    let idx = ((y + dy) * w + (x + dx)) as usize;
                    let dxv = s[idx] as f64 - mx;
                    let dyv = t[idx] as f64 - my;
                    vx += wk * dxv * dxv;
                    vy += wk * dyv * dyv;
                    cxy += wk * dxv * dyv;
                }
            }
            let v = ((2.0 * mx * my + c1) * (2.0 * cxy + c2)) / ((mx * mx + my * my + c1) * (vx + vy + c2));
            total += v;
            cnt += 1.0;
        }
    }
    total / cnt.max(1.0)
}

/// 梯度幅值比值（>0.9 才不糊）与梯度方向相关（衡量结构对齐而非乱加噪）
fn grad_stats(sa: &[u8], gt: &[u8]) -> (f64, f64) {
    let s = to_gray(sa);
    let t = to_gray(gt);
    let (mut gs_sum, mut gt_sum, mut dot, mut ss, mut tt) = (0f64, 0f64, 0f64, 0f64, 0f64);
    for y in 2..H - 2 {
        for x in 2..W - 2 {
            let i = y * W + x;
            let gx_s = (s[i + 1] - s[i - 1]) * 0.5;
            let gy_s = (s[i + W] - s[i - W]) * 0.5;
            let gx_t = (t[i + 1] - t[i - 1]) * 0.5;
            let gy_t = (t[i + W] - t[i - W]) * 0.5;
            let mgs = (gx_s * gx_s + gy_s * gy_s).sqrt();
            let mgt = (gx_t * gx_t + gy_t * gy_t).sqrt();
            // 只在 GT 有纹理/边缘的区域统计，排除纯平坦区稀释
            if mgt > 0.012 {
                gs_sum += mgs as f64;
                gt_sum += mgt as f64;
                dot += (gx_s * gx_t + gy_s * gy_t) as f64;
                ss += (gx_s * gx_s + gy_s * gy_s) as f64;
                tt += (gx_t * gx_t + gy_t * gy_t) as f64;
            }
        }
    }
    let ratio = if gt_sum > 0.0 { gs_sum / gt_sum } else { 1.0 };
    let corr = if ss > 1e-12 && tt > 1e-12 { dot / (ss * tt).sqrt() } else { 1.0 };
    (ratio, corr)
}

/// 项目既有 ghost 口径（运动像素上 |S-A|>32/255 且 |S-B|>32/255）
fn ghost_pct(sa: &[u8], a: &[u8], b: &[u8]) -> f64 {
    let (mut m, mut g) = (0u64, 0u64);
    for i in 0..W * H {
        let d = (a[i * 4] as i32 - b[i * 4] as i32).abs();
        if d >= 8 {
            m += 1;
            let ds = (sa[i * 4] as i32 - a[i * 4] as i32).abs();
            let db = (sa[i * 4] as i32 - b[i * 4] as i32).abs();
            if ds > 32 && db > 32 {
                g += 1;
            }
        }
    }
    if m > 0 { 100.0 * g as f64 / m as f64 } else { 0.0 }
}

fn write_bmp(path: &str, rgba: &[u8]) -> Result<(), String> {
    let row = W * 3;
    let pad = (4 - (row % 4)) % 4;
    let imgsz = (row + pad) * H;
    let mut b = Vec::with_capacity(54 + imgsz);
    b.extend_from_slice(b"BM");
    b.extend_from_slice(&((54 + imgsz) as u32).to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&54u32.to_le_bytes());
    b.extend_from_slice(&40u32.to_le_bytes());
    b.extend_from_slice(&(W as i32).to_le_bytes());
    b.extend_from_slice(&(H as i32).to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&24u16.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&(imgsz as u32).to_le_bytes());
    b.extend_from_slice(&[0u8; 16]);
    for y in (0..H).rev() {
        for x in 0..W {
            let i = (y * W + x) * 4;
            b.push(rgba[i + 2]);
            b.push(rgba[i + 1]);
            b.push(rgba[i]);
        }
        b.extend(std::iter::repeat(0u8).take(pad));
    }
    std::fs::write(path, b).map_err(|e| format!("write bmp {}: {}", path, e))
}

struct SceneStat {
    name: &'static str,
    n_eval: usize,
    psnr_sum: f64,
    ssim_sum: f64,
    sharp_sum: f64,
    corr_sum: f64,
    gain_over_xfade: f64,
    ghost_vals: Vec<f64>,
    gt_ghost_vals: Vec<f64>,
    worst_psnr: f64,
    post_hold_psnr: Vec<f64>,
    solve_ms: Vec<f64>,
    synth_ms: Vec<f64>,
    anchor_psnr_sum: f64,
}

fn cross_dissolve(a: &[u8], b: &[u8], t: f32) -> Vec<u8> {
    let mut o = vec![255u8; W * H * 4];
    for i in 0..W * H {
        for k in 0..3 {
            let va = a[i * 4 + k] as f32;
            let vb = b[i * 4 + k] as f32;
            o[i * 4 + k] = (va * (1.0 - t) + vb * t).round().clamp(0.0, 255.0) as u8;
        }
    }
    o
}


pub fn run() -> Result<(), String> {
    if let Ok(dir) = std::env::var("RUSTDY_GT_EXPORT_DIR") {
        return export_cpu_frames(&dir);
    }
    unsafe { run_inner() }
}

/// 纯 CPU 导出精确 GT 帧序列（不创建 D3D11 设备），用于离线算法原型验证与上限标定。
fn export_cpu_frames(dir: &str) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("create export dir: {}", e))?;
    let pairs_n: usize = std::env::var("RUSTDY_GT_PAIRS").ok().and_then(|v| v.parse().ok()).unwrap_or(12);
    let ts = [1.0f32 / 3.0, 0.5, 2.0 / 3.0];
    for scene in 0..4 {
        let t0 = std::time::Instant::now();
        for u in 0..=(pairs_n + 1) {
            let (yp, _uv, gt_rgb) = render_frame_yuv(scene, u as f32);
            write_bmp(&format!("{}/s{}_f{:02}.bmp", dir, scene, u), &gt_rgb)?;
            std::fs::write(format!("{}/s{}_y{:02}.raw", dir, scene, u), &yp)
                .map_err(|e| format!("write y raw: {}", e))?;
        }
        for pair in 0..pairs_n {
            for &t in ts.iter() {
                let (_, _, gt_t) = render_frame_yuv(scene, pair as f32 + t);
                let t100 = (t * 100.0).round() as u32;
                write_bmp(&format!("{}/s{}_p{:02}_t{:03}_gt.bmp", dir, scene, pair, t100), &gt_t)?;
            }
        }
        println!("[gt-export] scene {} done in {:.1}s", scene, t0.elapsed().as_secs_f32());
    }
    Ok(())
}

unsafe fn run_inner() -> Result<(), String> {
    use std::io::Write as _;
    let d = create_device()?;
    if std::env::var("RUSTDY_GT_FULLHD_PERF").ok().as_deref() == Some("1") {
        let flow_scale: f32 = std::env::var("RUSTDY_GT_SCALE").ok().and_then(|v| v.parse().ok()).unwrap_or(0.75);
        let radius: i32 = std::env::var("RUSTDY_GT_RADIUS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
        let w: u32 = std::env::var("RUSTDY_GT_PERF_W").ok().and_then(|v| v.parse().ok()).unwrap_or(1920);
        let h: u32 = std::env::var("RUSTDY_GT_PERF_H").ok().and_then(|v| v.parse().ok()).unwrap_or(1080);
        let only_scene: Option<usize> = std::env::var("RUSTDY_GT_SCENE_ONLY").ok().and_then(|v| v.parse().ok());
        fn up_plane(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize, ch: usize) -> Vec<u8> {
            assert_eq!(src.len(), sw * sh * ch);
            let mut out = vec![0u8; dw * dh * ch];
            for y in 0..dh {
                let fy = ((y as f32 + 0.5) * (sh as f32 / dh as f32) - 0.5).max(0.0);
                let y0 = fy.floor() as usize;
                let y1 = (y0 + 1).min(sh - 1);
                let ty = fy - y0 as f32;
                for x in 0..dw {
                    let fx = ((x as f32 + 0.5) * (sw as f32 / dw as f32) - 0.5).max(0.0);
                    let x0 = fx.floor() as usize;
                    let x1 = (x0 + 1).min(sw - 1);
                    let tx = fx - x0 as f32;
                    for c in 0..ch {
                        let v00 = src[(y0 * sw + x0) * ch + c] as f32;
                        let v01 = src[(y0 * sw + x1) * ch + c] as f32;
                        let v10 = src[(y1 * sw + x0) * ch + c] as f32;
                        let v11 = src[(y1 * sw + x1) * ch + c] as f32;
                        let v = (v00 * (1.0 - tx) + v01 * tx) * (1.0 - ty) + (v10 * (1.0 - tx) + v11 * tx) * ty;
                        out[(y * dw + x) * ch + c] = v.round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
            out
        }
        for scene in 0..4 {
            if let Some(os) = only_scene { if scene != os { continue; } }
            let mut ip = Interp::new(&d.device, w, h, flow_scale)?;
            ip.set_occlusion_enabled(true);
            let timer = GtTimer::new(&d)?;
            let (y0, uv0, _) = render_frame_yuv(scene, 0.0);
            let y0u = up_plane(&y0, W, H, w as usize, h as usize, 1);
            let uv0u = up_plane(&uv0, W / 2, H / 2, (w / 2) as usize, (h / 2) as usize, 2);
            let (ty, srv_y) = make_tex_srv(&d, w, h, DXGI_FORMAT_R8_UNORM, w, &y0u)?;
            let (tuv, srv_uv) = make_tex_srv(&d, w / 2, h / 2, DXGI_FORMAT_R8G8_UNORM, w, &uv0u)?;
            let ty_res: ID3D11Resource = ty.cast().map_err(|e| e.to_string())?;
            let tuv_res: ID3D11Resource = tuv.cast().map_err(|e| e.to_string())?;
            ip.upload_planes(&d.ctx, 0, &srv_y, &srv_uv, &YUV_PARAMS)?;
            let mut solve_vals: Vec<f64> = Vec::new();
            let mut ratios: Vec<f32> = Vec::new();
            let mut raw_avgs: Vec<f32> = Vec::new();
            for pair in 0..12u32 {
                let (yb, uvb, _) = render_frame_yuv(scene, (pair + 1) as f32);
                let ybu = up_plane(&yb, W, H, w as usize, h as usize, 1);
                let uvbu = up_plane(&uvb, W / 2, H / 2, (w / 2) as usize, (h / 2) as usize, 2);
                d.ctx.UpdateSubresource(&ty_res, 0, None, ybu.as_ptr() as *const c_void, w, 0);
                d.ctx.UpdateSubresource(&tuv_res, 0, None, uvbu.as_ptr() as *const c_void, (w / 2) * 2, 0);
                ip.upload_planes(&d.ctx, 1, &srv_y, &srv_uv, &YUV_PARAMS)?;
                let s_ms = timer.measure_ms(&d.ctx, 5, || ip.solve_flow(&d.ctx, radius, pair == 0))?;
                solve_vals.push(s_ms);
                if let Ok(st) = ip.cut_stats(&d.device, &d.ctx) {
                    ratios.push(st.flow_ratio());
                    raw_avgs.push(st.raw_avg);
                }
                // swap A/B for temporal realism
                let (yb2, uvb2, _) = render_frame_yuv(scene, pair as f32);
                let ybu2 = up_plane(&yb2, W, H, w as usize, h as usize, 1);
                let uvbu2 = up_plane(&uvb2, W / 2, H / 2, (w / 2) as usize, (h / 2) as usize, 2);
                d.ctx.UpdateSubresource(&ty_res, 0, None, ybu2.as_ptr() as *const c_void, w, 0);
                d.ctx.UpdateSubresource(&tuv_res, 0, None, uvbu2.as_ptr() as *const c_void, (w / 2) * 2, 0);
                ip.upload_planes(&d.ctx, 0, &srv_y, &srv_uv, &YUV_PARAMS)?;
            }
            let mut sv = solve_vals.clone();
            sv.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let med = sv[sv.len() / 2];
            let minv = sv[0];
            let maxv = sv[sv.len() - 1];
            let rmax = ratios.iter().cloned().fold(0.0f32, f32::max);
            let ravg = if ratios.is_empty() { 0.0 } else { ratios.iter().sum::<f32>() / ratios.len() as f32 };
            let unrel_cnt = raw_avgs.iter().zip(ratios.iter()).filter(|(r, q)| **r >= 8.0 && **q >= 0.75).count();
            println!("[gt-perf] scene={} in={}x{} flow_scale={} radius={} solve_gpu_med={:.2}ms min={:.2} max={:.2} | cut_raw_avg_med={:.2} ratio_avg={:.3} ratio_max={:.3} flow_unreliable_hits={}/12",
                scene, w, h, flow_scale, radius, med, minv, maxv,
                raw_avgs.get(raw_avgs.len()/2).cloned().unwrap_or(0.0), ravg, rmax, unrel_cnt);
            std::io::stdout().flush().ok();
        }
        return Ok(());
    }
    let flow_scale: f32 = std::env::var("RUSTDY_GT_SCALE").ok().and_then(|v| v.parse().ok()).unwrap_or(0.75);
    let radius: i32 = std::env::var("RUSTDY_GT_RADIUS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let report_only = std::env::var("RUSTDY_GT_REPORT").map(|v| v == "1").unwrap_or(false);
    let dump_dir = std::env::var("RUSTDY_GT_DUMP_DIR").ok();
    let dump_flow = std::env::var("RUSTDY_GT_DUMP_FLOW").ok().as_deref() == Some("1");
    if let Some(dd) = &dump_dir {
        std::fs::create_dir_all(dd).map_err(|e| format!("create dump dir: {}", e))?;
    }
    let pairs_n: usize = std::env::var("RUSTDY_GT_PAIRS").ok().and_then(|v| v.parse().ok()).unwrap_or(10);
    let only_scene: Option<usize> = std::env::var("RUSTDY_GT_SCENE_ONLY").ok().and_then(|v| v.parse().ok());
    let scene_names = ["articulated_dance", "fast_pan_texture", "occlusion_crossing", "low_texture_motion"];
    let ts = [1.0f32 / 3.0, 0.5, 2.0 / 3.0];

    println!("[gt-selftest] start {}x{} flow_scale={} radius={} pairs={} (clean timer, hold-resume stress)",
        W, H, flow_scale, radius, pairs_n);
    let _ = std::io::stdout().flush();

    let mut all_ok = true;
    let (mut g_psnr, mut g_ssim, mut g_sharp, mut g_gain, mut g_cnt): (f64, f64, f64, f64, f64) = (0.0, 0.0, 0.0, 0.0, 0.0);

    for scene in 0..4 {
        if let Some(os) = only_scene {
            if scene != os { continue; }
        }
        let mut ip = Interp::new(&d.device, W32, H32, flow_scale)?;
        ip.set_occlusion_enabled(true);
        let timer = GtTimer::new(&d)?;

        let (y0, uv0, _) = render_frame_yuv(scene, 0.0);
        let (ty, srv_y) = make_tex_srv(&d, W32, H32, DXGI_FORMAT_R8_UNORM, W32, &y0)?;
        let (tuv, srv_uv) = make_tex_srv(&d, W32 / 2, H32 / 2, DXGI_FORMAT_R8G8_UNORM, W32, &uv0)?;
        let ty_res: ID3D11Resource = ty.cast().map_err(|e| e.to_string())?;
        let tuv_res: ID3D11Resource = tuv.cast().map_err(|e| e.to_string())?;
        ip.upload_planes(&d.ctx, 0, &srv_y, &srv_uv, &YUV_PARAMS)?;
        let mut a_rgba = ip.read_slot_rgba(&d.device, &d.ctx, 0)?;

        let mut st = SceneStat {
            name: scene_names[scene],
            n_eval: 0,
            psnr_sum: 0.0,
            ssim_sum: 0.0,
            sharp_sum: 0.0,
            corr_sum: 0.0,
            gain_over_xfade: 0.0,
            ghost_vals: Vec::new(),
            gt_ghost_vals: Vec::new(),
            worst_psnr: 100.0,
            post_hold_psnr: Vec::new(),
            solve_ms: Vec::new(),
            synth_ms: Vec::new(),
            anchor_psnr_sum: 0.0,
        };

        for pair in 0..pairs_n {
            let (_, _, gt_a) = render_frame_yuv(scene, pair as f32);
            let anchor_p = psnr(&a_rgba, &gt_a);
            st.anchor_psnr_sum += anchor_p;
            if anchor_p < 40.0 {
                println!("[gt-warn] scene={} pair={} anchor_psnr={:.2}", scene, pair, anchor_p);
            }
            let (yb, uvb, _) = render_frame_yuv(scene, (pair + 1) as f32);
            d.ctx.UpdateSubresource(&ty_res, 0, None, yb.as_ptr() as *const c_void, W32, 0);
            d.ctx.UpdateSubresource(&tuv_res, 0, None, uvb.as_ptr() as *const c_void, (W32 / 2) * 2, 0);
            ip.upload_planes(&d.ctx, 1, &srv_y, &srv_uv, &YUV_PARAMS)?;
            let b_rgba = ip.read_slot_rgba(&d.device, &d.ctx, 1)?;

            let is_hold_pair = matches!(pair, 4 | 5 | 8);
            let after_hold = matches!(pair, 5 | 6 | 9);
            let first_pair = pair == 0 || after_hold;

            if !is_hold_pair {
                let s_ms = timer.measure_ms(&d.ctx, 3, || ip.solve_flow(&d.ctx, radius, first_pair))?;
                st.solve_ms.push(s_ms);
                for &t in ts.iter() {
                    let y_ms = timer.measure_ms(&d.ctx, 3, || ip.synthesize(&d.ctx, t, 1.0 / flow_scale, W as f32 * 0.25).map(|_| ()))?;
                    st.synth_ms.push(y_ms);
                    ip.synthesize(&d.ctx, t, 1.0 / flow_scale, W as f32 * 0.25)?;
                    let s_rgba = ip.read_out_rgba(&d.device, &d.ctx)?;
                    let (_, _, gt_t) = render_frame_yuv(scene, pair as f32 + t);
                    let p = psnr(&s_rgba, &gt_t);
                    let ss = ssim_luma(&s_rgba, &gt_t);
                    let (shr, gc) = grad_stats(&s_rgba, &gt_t);
                    let gh = ghost_pct(&s_rgba, &a_rgba, &b_rgba);
                    st.psnr_sum += p;
                    st.ssim_sum += ss;
                    st.sharp_sum += shr;
                    st.corr_sum += gc;
                    st.worst_psnr = st.worst_psnr.min(p);
                    st.n_eval += 1;
                    g_psnr += p;
                    g_ssim += ss;
                    g_sharp += shr;
                    g_cnt += 1.0;
                    if (t - 0.5).abs() < 1e-3 {
                        st.ghost_vals.push(gh);
                        st.gt_ghost_vals.push(ghost_pct(&gt_t, &a_rgba, &b_rgba));
                        if after_hold {
                            st.post_hold_psnr.push(p);
                        }
                        if let Some(dd) = &dump_dir {
                            if pair == 3 {
                                write_bmp(&format!("{}/s{}_p{}_t05_synth.bmp", dd, scene, pair), &s_rgba)?;
                                write_bmp(&format!("{}/s{}_p{}_t05_gt.bmp", dd, scene, pair), &gt_t)?;
                                write_bmp(&format!("{}/s{}_p{}_a.bmp", dd, scene, pair), &a_rgba)?;
                                write_bmp(&format!("{}/s{}_p{}_b.bmp", dd, scene, pair), &b_rgba)?;
                                if dump_flow {
                                    for tag in ["luma"] {
                                        for dir in 0..2 {
                                            let (vals, w_, h_, ch_) = ip.debug_read_stage(&d.device, &d.ctx, tag, dir)?;
                                            let mut fb: Vec<u8> = Vec::with_capacity(vals.len() * 4 + 16);
                                            fb.extend_from_slice(&(w_ as u32).to_le_bytes());
                                            fb.extend_from_slice(&(h_ as u32).to_le_bytes());
                                            fb.extend_from_slice(&(ch_ as u32).to_le_bytes());
                                            fb.extend_from_slice(&(0u32).to_le_bytes());
                                            for v in &vals { fb.extend_from_slice(&v.to_le_bytes()); }
                                            std::fs::write(format!("{}/s{}_p{}_{}_d{}.bin", dd, scene, pair, tag, dir), &fb)
                                                .map_err(|e| format!("write stage bin: {}", e))?;
                                        }
                                    }
                                    for dir in 0..2 {
                                        let fl = ip.read_flow_field(&d.device, &d.ctx, dir)?;
                                        let mut fb: Vec<u8> = Vec::with_capacity(fl.len() * 4);
                                        for v in &fl {
                                            fb.extend_from_slice(&v.to_le_bytes());
                                        }
                                        std::fs::write(format!("{}/s{}_p{}_flow{}.bin", dd, scene, pair, dir), &fb)
                                            .map_err(|e| format!("write flow bin: {}", e))?;
                                    }
                                }
                            }
                        }
                    }
                    let p_xf = psnr(&cross_dissolve(&a_rgba, &b_rgba, t), &gt_t);
                    st.gain_over_xfade += p - p_xf;
                    g_gain += p - p_xf;
                }
            }

            ip.swap();
            a_rgba = b_rgba;
        }

        let n = st.n_eval.max(1) as f64;
        let mut gs = st.ghost_vals.clone();
        gs.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let gp95 = gs.get(((gs.len().saturating_sub(1)) as f64 * 0.95).round() as usize).copied().unwrap_or(0.0);
        let ghost_mean = if st.ghost_vals.is_empty() { 0.0 } else { st.ghost_vals.iter().sum::<f64>() / st.ghost_vals.len() as f64 };
        let mean_sharp = st.sharp_sum / n;
        let mean_corr = st.corr_sum / n;
        let mean_psnr = st.psnr_sum / n;
        let mean_ssim = st.ssim_sum / n;
        let gain = st.gain_over_xfade / n;
        let med = |v: &[f64]| -> f64 {
            if v.is_empty() { return 0.0; }
            let mut s = v.to_vec();
            s.sort_by(|a, b| a.partial_cmp(b).unwrap());
            s[s.len() / 2]
        };
        let solve_med = med(&st.solve_ms);
        let synth_med = med(&st.synth_ms);
        let post_psnr = if st.post_hold_psnr.is_empty() { mean_psnr } else { st.post_hold_psnr.iter().sum::<f64>() / st.post_hold_psnr.len() as f64 };

        let mut gts = st.gt_ghost_vals.clone();
        gts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let gt_gp95 = gts.get(((gts.len().saturating_sub(1)) as f64 * 0.95).round() as usize).copied().unwrap_or(0.0);
        let ghost_excess = gp95 - gt_gp95;
        // 门禁（v1.1.3 物理校准）：
        // - gain>=3.0 与 sharp∈[0.88,1.12] 保持原严门槛（基线 q2 gain +0.02/-0.43/-0.77/+2.57、
        //   sharp 0.592/0.612/0.573/0.758 四场景全 FAIL；v1 初版 gain 最大 +2.55、sharp 最大 0.829 也全 FAIL），
        //   专门拦截涂抹/叠化与纹理模糊（叠化降 gp95 的“伪无重影”陷阱被 sharp+gain 拦住）；
        // - grad_corr 由 0.72 收紧到 0.75；
        // - ghost 改用相对精确 GT 中间帧自身 gp95 的额外增量（ghost_excess <= 2.0pp）：
        //   快横摇场景背景每帧移 22px，精确 GT 边沿离开 A/B 像素位置，GT 自身 gp95 实测 10.07%（s3 3.73%），
        //   绝对 gp95<3.0 连真值本身都做不到；raw ghost_p95 仍照常打印，且 interp-jitter 保持 ghost_p95<3.0 红线。
        let ok = gain >= 3.0
            && mean_sharp >= 0.88
            && mean_sharp <= 1.12
            && mean_corr >= 0.75
            && ghost_excess <= 2.0
            && post_psnr >= mean_psnr - 1.2
            && mean_psnr >= 20.0;
        if !ok { all_ok = false; }
        println!(
            "[gt-scene] {} anchor_psnr={:.2} psnr={:.2}dB (min={:.2}) ssim={:.4} xfade_gain={:+.2}dB sharp={:.3} grad_corr={:.3} ghost_mean={:.2}% ghost_p95={:.2}% gt_ghost_p95={:.2}% ghost_excess={:+.2}% post_hold_psnr={:.2} (diff={:+.2}) solve_gpu={:.2}ms synth_gpu={:.2}ms pass={}",
            st.name, st.anchor_psnr_sum / pairs_n.max(1) as f64, mean_psnr, st.worst_psnr, mean_ssim, gain, mean_sharp, mean_corr,
            ghost_mean, gp95, gt_gp95, ghost_excess, post_psnr, post_psnr - mean_psnr, solve_med, synth_med, ok
        );
        let _ = std::io::stdout().flush();
        d.ctx.Flush();
    }

    let gn = g_cnt.max(1.0);
    println!(
        "[gt-selftest] OVERALL psnr={:.2}dB ssim={:.4} xfade_gain={:+.2}dB sharp={:.3} RESULT={}",
        g_psnr / gn, g_ssim / gn, g_gain / gn, g_sharp / gn,
        if all_ok { "PASS" } else { "FAIL" }
    );
    let _ = std::io::stdout().flush();
    if !all_ok && !report_only {
        return Err("interp-gt quality gates failed".into());
    }
    Ok(())
}
