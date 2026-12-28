//! 真实视频离线诊断：用官方 FFmpeg 解码本地 MP4 的 Y 平面，接入与播放相同的
//! Interp 管线，逐对帧输出 flow/cut/jitter 指标，用于复现真实 1080p 视频上的
//! 光流失效与画面抖动问题。仅诊断用途，不参与正常播放路径。

use std::ffi::c_void;
use std::time::Instant;

use windows::core::Interface;
use windows::Win32::Foundation::HINSTANCE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::ffi::*;
use crate::interp::Interp;
use crate::session::Session;

struct Dev {
    device: ID3D11Device,
    device_ctx: ID3D11DeviceContext,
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
        (Some(d), Some(c)) => Ok(Dev { device: d, device_ctx: c }),
        _ => Err("D3D11CreateDevice returned null".into()),
    }
}

unsafe fn make_dynamic_r8(
    d: &Dev,
    w: u32,
    h: u32,
    data: &[u8],
) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView), String> {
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
        .map_err(|e| format!("r8 CreateTexture2D: {}", e))?;
    let tex = t.ok_or("r8 null")?;
    let res: ID3D11Resource = tex.cast().map_err(|e| e.to_string())?;
    let mut o: Option<ID3D11ShaderResourceView> = None;
    d.device
        .CreateShaderResourceView(&res, None, Some(&mut o))
        .map_err(|e| format!("r8 SRV: {}", e))?;
    Ok((tex, o.ok_or("r8 SRV null")?))
}

unsafe fn make_uv_128(d: &Dev, w: u32, h: u32) -> Result<ID3D11ShaderResourceView, String> {
    let (cw, ch) = (w / 2, h / 2);
    let data = vec![128u8; (cw * ch * 2) as usize];
    let desc = D3D11_TEXTURE2D_DESC {
        Width: cw,
        Height: ch,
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
        SysMemPitch: cw * 2,
        SysMemSlicePitch: 0,
    };
    let mut t: Option<ID3D11Texture2D> = None;
    d.device
        .CreateTexture2D(&desc, Some(&init), Some(&mut t))
        .map_err(|e| format!("uv CreateTexture2D: {}", e))?;
    let tex = t.ok_or("uv null")?;
    let res: ID3D11Resource = tex.cast().map_err(|e| e.to_string())?;
    let mut o: Option<ID3D11ShaderResourceView> = None;
    d.device
        .CreateShaderResourceView(&res, None, Some(&mut o))
        .map_err(|e| format!("uv SRV: {}", e))?;
    Ok(o.ok_or("uv SRV null")?)
}

unsafe fn make_uv_dynamic(d: &Dev, w: u32, h: u32, init: &[u8]) -> Result<(ID3D11Resource, ID3D11ShaderResourceView), String> {
    let (cw, ch) = (w / 2, h / 2);
    let desc = D3D11_TEXTURE2D_DESC {
        Width: cw,
        Height: ch,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
    };
    let init_desc = D3D11_SUBRESOURCE_DATA {
        pSysMem: init.as_ptr() as *const c_void,
        SysMemPitch: cw * 2,
        SysMemSlicePitch: 0,
    };
    let mut t: Option<ID3D11Texture2D> = None;
    d.device
        .CreateTexture2D(&desc, Some(&init_desc), Some(&mut t))
        .map_err(|e| format!("uv dyn CreateTexture2D: {}", e))?;
    let tex = t.ok_or("uv dyn null")?;
    let res: ID3D11Resource = tex.cast().map_err(|e| e.to_string())?;
    let mut o: Option<ID3D11ShaderResourceView> = None;
    d.device
        .CreateShaderResourceView(&res, None, Some(&mut o))
        .map_err(|e| format!("uv dyn SRV: {}", e))?;
    Ok((res, o.ok_or("uv dyn SRV null")?))
}

/// 用官方 FFmpeg 硬解整个文件，用 D3D11 staging 下载 [start, start+count) 帧的 Y 平面。
unsafe fn decode_y_frames(
    f: &Ffi,
    path: &str,
    start: usize,
    count: usize,
) -> Result<(Vec<Vec<u8>>, Vec<Vec<u8>>, u32, u32, f64), String> {
    let sess = Session::open(f, path, true, 16, 1, None)?;
    let w = sess.width as u32;
    let h = sess.height as u32;
    let src_fps = if sess.fps_den > 0 && sess.fps_num > 0 {
        sess.fps_num as f64 / sess.fps_den as f64
    } else {
        30.0
    };
    if sess.device.is_null() {
        return Err("hw device null".into());
    }
    let dev: std::mem::ManuallyDrop<ID3D11Device> = std::mem::ManuallyDrop::new(Interface::from_raw(sess.device));
    let dev_ctx = dev
        .GetImmediateContext()
        .map_err(|e| format!("immediate ctx: {}", e))?;
    let pkt = (f.av_packet_alloc)();
    if pkt.is_null() {
        return Err("av_packet_alloc null".into());
    }
    let mut out: Vec<Vec<u8>> = Vec::with_capacity(count);
    let mut out_uv: Vec<Vec<u8>> = Vec::with_capacity(count);
    let mut seen = 0usize;
    let mut last_err = String::new();
    let mut dbg_fmt = -1i32;
    'outer: loop {
        let r = (f.av_read_frame)(sess.ic, pkt);
        if r < 0 {
            break;
        }
        let si = crate::ffi::packet(pkt).stream_index;
        if si == sess.vidx {
            let sr = (f.avcodec_send_packet)(sess.vctx, pkt);
            if sr < 0 && sr != AVERROR_AGAIN {
                last_err = format!("send_packet: {}", f.err_str(sr));
            }
            loop {
                let frm = (f.av_frame_alloc)();
                if frm.is_null() {
                    break;
                }
                let gr = (f.avcodec_receive_frame)(sess.vctx, frm);
                if gr < 0 {
                    let mut p = frm;
                    (f.av_frame_free)(&mut p);
                    break;
                }
                if seen >= start && out.len() < count {
                    let fmt = crate::ffi::frame(frm).format;
                    if dbg_fmt != fmt {
                        dbg_fmt = fmt;
                        println!("[video] frame fmt={} (174=D3D11,23=NV12)", fmt);
                    }
                    if fmt == crate::ffi::pix_d3d11() {
                        let data0 = crate::ffi::frame(frm).data[0] as Vp;
                        let slice = crate::ffi::frame(frm).data[1] as usize as i64 as u32;
                        if data0.is_null() {
                            last_err = "null d3d11 texture".into();
                        } else {
                            println!("[dbg] data0={:?} slice={}", data0, slice);
                            let src_tex: std::mem::ManuallyDrop<ID3D11Texture2D> = std::mem::ManuallyDrop::new(Interface::from_raw(data0));
                            println!("[dbg] before GetDesc");
                            let mut sd = D3D11_TEXTURE2D_DESC::default();
                            src_tex.GetDesc(&mut sd);
                            println!("[dbg] desc {}x{} fmt={} arr={}", sd.Width, sd.Height, sd.Format.0, sd.ArraySize);
                            let sdesc = D3D11_TEXTURE2D_DESC {
                                Width: sd.Width,
                                Height: sd.Height,
                                MipLevels: 1,
                                ArraySize: 1,
                                Format: sd.Format,
                                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                                Usage: D3D11_USAGE_STAGING,
                                BindFlags: 0,
                                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                                MiscFlags: 0,
                            };
                            let mut st: Option<ID3D11Texture2D> = None;
                            dev.CreateTexture2D(&sdesc, None, Some(&mut st))
                                .map_err(|e| format!("staging tex: {}", e))?;
                            let st = st.ok_or("staging null")?;
                            println!("[dbg] before copy");
                            let src_res: ID3D11Resource = src_tex.cast().map_err(|e| e.to_string())?;
                            let dst_res: ID3D11Resource = st.cast().map_err(|e| e.to_string())?;
                            dev_ctx.CopySubresourceRegion(&dst_res, 0, 0, 0, 0, &src_res, slice, None);
                            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                            dev_ctx
                                .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut m))
                                .map_err(|e| format!("staging map: {}", e))?;
                            let row = w as usize;
                            let fhei = h as usize;
                            let stride = m.RowPitch as usize;
                            let base = m.pData as *const u8;
                            let mut y = vec![0u8; row * fhei];
                            for row_i in 0..fhei {
                                let src = base.add(row_i * stride);
                                std::ptr::copy_nonoverlapping(src, y.as_mut_ptr().add(row_i * row), row);
                            }
                            // NV12 staging 紧跟 Y 平面之后的 fhei/2 行即 UV 平面（行宽 w 字节）
                            let mut uv = vec![128u8; row * (fhei / 2)];
                            if (sd.Height as usize) > 0 {
                                for r_uv in 0..(fhei / 2) {
                                    let src = base.add((sd.Height as usize + r_uv) * stride);
                                    std::ptr::copy_nonoverlapping(src, uv.as_mut_ptr().add(r_uv * row), row);
                                }
                            }
                            println!("[dbg] copied rows pitch={}", m.RowPitch);
                            dev_ctx.Unmap(&dst_res, 0);
                            out.push(y);
                            out_uv.push(uv);
                        }
                    } else {
                        let fw = crate::ffi::frame(frm).width as usize;
                        let fh = crate::ffi::frame(frm).height as usize;
                        let data0 = crate::ffi::frame(frm).data[0] as Vp as *const u8;
                        let ls = crate::ffi::frame(frm).linesize[0];
                        if data0.is_null() || fw == 0 || fh == 0 {
                            last_err = format!("null frame data fmt={} {}x{}", fmt, fw, fh);
                        } else {
                            let row = fw.min(w as usize);
                            let stride = ls.unsigned_abs() as usize;
                            let mut y = vec![0u8; row * fh];
                            for row_i in 0..fh {
                                let src = data0.add(row_i * stride);
                                std::ptr::copy_nonoverlapping(src, y.as_mut_ptr().add(row_i * row), row);
                            }
                            out.push(y);
                            out_uv.push(vec![128u8; row * (fh / 2)]);
                        }
                    }
                }
                seen += 1;
                (f.av_frame_unref)(frm);
                let mut p = frm;
                (f.av_frame_free)(&mut p);
                if out.len() >= count {
                    (f.av_packet_unref)(pkt);
                    break 'outer;
                }
            }
        }
        (f.av_packet_unref)(pkt);
    }
    let _ = last_err;
    let mut p = pkt;
    (f.av_packet_free)(&mut p);
    Ok((out, out_uv, w, h, src_fps))
}

fn y_to_gray(y: &[u8]) -> Vec<u8> {
    y.iter()
        .map(|v| {
            ((*v as f32 - 16.0) * (255.0 / 219.0))
                .round()
                .clamp(0.0, 255.0) as u8
        })
        .collect()
}

fn gray_diff_stats(a: &[u8], b: &[u8], w: usize, h: usize) -> (f64, f64) {
    let mut sum = 0i64;
    let mut abs_sum = 0u64;
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let d = a[i] as i32 - b[i] as i32;
            sum += d as i64;
            abs_sum += d.unsigned_abs() as u64;
        }
    }
    let n = (w * h).max(1) as f64;
    (sum as f64 / n, abs_sum as f64 / n)
}

fn sample_bilinear(g: &[u8], w: usize, h: usize, x: f32, y: f32) -> f32 {
    let x = x.clamp(0.0, (w - 1) as f32);
    let y = y.clamp(0.0, (h - 1) as f32);
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let p00 = g[y0 * w + x0] as f32;
    let p10 = g[y0 * w + x1] as f32;
    let p01 = g[y1 * w + x0] as f32;
    let p11 = g[y1 * w + x1] as f32;
    (p00 * (1.0 - fx) + p10 * fx) * (1.0 - fy) + (p01 * (1.0 - fx) + p11 * fx) * fy
}

pub fn run() -> Result<(), String> {
    unsafe { run_inner() }
}

unsafe fn run_inner() -> Result<(), String> {
    let path = std::env::var("RUSTDY_VIDEO_PATH")
        .map_err(|_| "需要设置 RUSTDY_VIDEO_PATH 指向本地测试视频".to_string())?;
    let start: usize = std::env::var("RUSTDY_VIDEO_START")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let count: usize = std::env::var("RUSTDY_VIDEO_FRAMES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(120);
    let flow_scale: f32 = std::env::var("RUSTDY_JITTER_SCALE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.625);
    let radius: i32 = std::env::var("RUSTDY_JITTER_RADIUS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    let max_frames = std::env::var("RUSTDY_VIDEO_MAX_FLOW_DBG")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40usize);
    let ffdir = std::env::var("RUSTDY_FFMPEG_DIR")
        .map_err(|_| "需要设置 RUSTDY_FFMPEG_DIR 指向官方 FFmpeg 运行库目录（含 avutil/avcodec/avformat DLL）".to_string())?;
    let ffi = Ffi::load(&ffdir)?;
    println!(
        "[video] decode {} start={} count={} ({}...)",
        path, start, count, &ffdir
    );
    let (frames, uv_frames, w, h, src_fps) = decode_y_frames(&ffi, &path, start, count)?;
    if frames.len() < 2 {
        return Err(format!("decoded only {} frames", frames.len()));
    }
    println!(
        "[video] decoded {} frames {}x{} fps={:.3}",
        frames.len(),
        w,
        h,
        src_fps
    );

    let d = create_device()?;
    let mut ip = Interp::new(&d.device, w, h, flow_scale)?;
    let params: [f32; 8] = [
        16.0 / 255.0,
        255.0 / 219.0,
        128.0 / 255.0,
        255.0 / 224.0,
        1.5748,
        0.1873,
        0.1873,
        1.8556,
    ];
    // 复现真实解码器纹理对齐 padding（HEVC/AV1 128 对齐，1920x1080 → 1920x1152）：
    // 验证 NV12→RGBA 按源纹理尺寸取样时，输出与无 padding 时逐像素一致。
    let pad128 = std::env::var("RUSTDY_VIDEO_PAD128").is_ok();
    let (tw, th): (u32, u32) = if pad128 { ((w + 127) & !127, (h + 127) & !127) } else { (w, h) };
    let (twu, thu) = (tw as usize, th as usize);
    let (wu, hu) = (w as usize, h as usize);
    let fa = &frames[0];
    let fa_pad;
    if pad128 {
        let mut b = vec![0u8; twu * thu];
        for y in 0..hu { b[y * twu..y * twu + wu].copy_from_slice(&fa[y * wu..y * wu + wu]); }
        fa_pad = b;
    } else {
        fa_pad = fa.clone();
    }
    let color_uv = std::env::var("RUSTDY_VIDEO_COLOR_UV").is_ok() && uv_frames.len() >= frames.len();
    let make_uv_buf = |fi: usize| -> Vec<u8> {
        let mut b = vec![128u8; twu * (thu / 2)];
        if fi < uv_frames.len() {
            let src = &uv_frames[fi];
            let src_row = wu;
            for r in 0..(hu / 2) {
                let copy_w = (src_row).min(twu).min(src.len().saturating_sub(r * src_row));
                if copy_w > 0 {
                    b[r * twu..r * twu + copy_w].copy_from_slice(&src[r * src_row..r * src_row + copy_w]);
                }
            }
        }
        b
    };
    let (ty, srv_y) = make_dynamic_r8(&d, tw, th, &fa_pad)?;
    let (srv_uv, tuv_for_update): (ID3D11ShaderResourceView, Option<ID3D11Resource>) = if color_uv {
        let b0 = make_uv_buf(0);
        let (tr, sv_uv) = make_uv_dynamic(&d, tw, th, &b0)?;
        (sv_uv, Some(tr))
    } else {
        (make_uv_128(&d, tw, th)?, None)
    };
    let ty_res: ID3D11Resource = ty.cast().map_err(|e| e.to_string())?;
    ip.upload_planes_sized(&d.device_ctx, 0, &srv_y, &srv_uv, &params, tw as i32, th as i32)?;

    let fw = ((w as f32 * flow_scale).round() as usize).max(16);
    let fh = ((h as f32 * flow_scale).round() as usize).max(16);
    let mut a_gray = y_to_gray(fa);
    let mut cut_skips = 0u32;
    let mut motion_skips = 0u32;
    let force_first = std::env::var("RUSTDY_FORCE_FIRST").is_ok();
    let reset_on_cut = std::env::var("RUSTDY_RESET_ON_CUT").is_ok();
    let mut need_first = false;
    let mut cut_scores: Vec<f32> = Vec::new();
    let mut prev_flow0: Option<Vec<f32>> = None;
    let mut pair_idx = 0usize;
    let t_start = Instant::now();
    ip.reset_jitter(&d.device_ctx);

    for fi in 1..frames.len() {
        let fb = &frames[fi];
        let fb_pad: Vec<u8>;
        if pad128 {
            let mut b = vec![0u8; twu * thu];
            for y in 0..hu { b[y * twu..y * twu + wu].copy_from_slice(&fb[y * wu..y * wu + wu]); }
            fb_pad = b;
        } else {
            fb_pad = fb.clone();
        }
        d.device_ctx.UpdateSubresource(&ty_res, 0, None, fb_pad.as_ptr() as *const c_void, tw, 0);
        if let Some(ref tuv_res) = tuv_for_update {
            let b_uv = make_uv_buf(fi);
            d.device_ctx.UpdateSubresource(tuv_res, 0, None, b_uv.as_ptr() as *const c_void, tw, 0);
        }
        ip.upload_planes_sized(&d.device_ctx, 1, &srv_y, &srv_uv, &params, tw as i32, th as i32)?;
        let first_pair = pair_idx == 0 || force_first || need_first;
        need_first = false;
        ip.solve_flow(&d.device_ctx, radius, first_pair)?;
        let cstat = ip.cut_stats(&d.device, &d.device_ctx).unwrap_or_default();
        let cut = cstat.score;
        cut_scores.push(cut);
        // v1.1.1：与生产 shell.rs 同一条光流不可信判定（快速运动追不上 → 整对回退真实帧）
        let motion_skip = cstat.flow_unreliable(
            crate::interp_policy::FLOW_UNRELIABLE_MIN_RAW,
            crate::interp_policy::FLOW_UNRELIABLE_MIN_RATIO,
        );
        if motion_skip && pair_idx < max_frames {
            println!(
                "[motion] pair={:02} raw_avg={:.1} comp_avg={:.1} ratio={:.2} -> skip generation (hold real frames)",
                pair_idx,
                cstat.raw_avg,
                cstat.comp_avg,
                cstat.flow_ratio()
            );
        }

        // 逐对诊断前若干帧：流场统计 + 帧间运动幅度
        if pair_idx < max_frames {
            let flow_to_full = 1.0 / flow_scale;
            let mut flds: [Option<Vec<f32>>; 2] = [None, None];
            for dir in 0..2 {
                if let Ok(fld) = ip.read_flow_field(&d.device, &d.device_ctx, dir) {
                    let (mut sx, mut sy, mut n) = (0f64, 0f64, 0u64);
                    let mut mags: Vec<f32> = Vec::with_capacity(fw * fh);
                    let (mut zero, mut big) = (0u64, 0u64);
                    for fyy in 0..fh {
                        for fxx in 0..fw {
                            let vx = fld[(fyy * fw + fxx) * 2] * flow_to_full;
                            let vy = fld[(fyy * fw + fxx) * 2 + 1] * flow_to_full;
                            sx += vx as f64;
                            sy += vy as f64;
                            let m = (vx * vx + vy * vy).sqrt();
                            mags.push(m);
                            if m < 0.05 {
                                zero += 1;
                            }
                            if m > 4.0 {
                                big += 1;
                            }
                            n += 1;
                        }
                    }
                    mags.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                    let p = |q: f64| -> f32 {
                        mags[((mags.len() - 1) as f64 * q) as usize]
                    };
                    if pair_idx < 12 || pair_idx % 15 == 0 {
                        println!(
                            "[flow] pair={:02} dir={} mean=({:+.2},{:+.2})fullpx p50={:.2} p90={:.2} p99={:.2} max={:.1} zero={:.1}% >4px={:.1}% cut={:.1}",
                            pair_idx,
                            dir,
                            sx / n as f64,
                            sy / n as f64,
                            p(0.5),
                            p(0.9),
                            p(0.99),
                            p(1.0),
                            (100.0 * zero as f64 / n as f64),
                            (100.0 * big as f64 / n as f64),
                            cut
                        );
                    }
                    if dir == 0 {
                        if let Some(pv) = prev_flow0.take() {
                            if pv.len() == fld.len() {
                                let (mut td, mut tdx, mut tdy, mut tb, mut tn) = (0f64, 0f64, 0f64, 0u64, 0u64);
                                for i in (0..fld.len()).step_by(2) {
                                    let dx = (fld[i] - pv[i]) * flow_to_full;
                                    let dy = (fld[i + 1] - pv[i + 1]) * flow_to_full;
                                    let d = (dx * dx + dy * dy).sqrt();
                                    td += d as f64;
                                    tdx += dx.abs() as f64;
                                    tdy += dy.abs() as f64;
                                    if d > 2.0 { tb += 1; }
                                    tn += 1;
                                }
                                if pair_idx < 12 || pair_idx % 15 == 0 {
                                    println!(
                                        "[temp] pair={:03} dir=0 flow_tdiff_mean={:.2}px tx={:.2} ty={:.2} >2px={:.1}%",
                                        pair_idx,
                                        td / tn as f64,
                                        tdx / tn as f64,
                                        tdy / tn as f64,
                                        100.0 * tb as f64 / tn as f64
                                    );
                                }
                            }
                        }
                        prev_flow0 = Some(fld.clone());
                    }
                    flds[dir] = Some(fld);
                }
            }
            // 原始 A/B 帧差：估算真实运动量
            if pair_idx < 12 || pair_idx % 15 == 0 {
                let bg = y_to_gray(fb);
                let (mean, abs_mean) = gray_diff_stats(&a_gray, &bg, w as usize, h as usize);
                println!(
                    "[frames] pair={:02} mean_diff={:+.2} abs_diff={:.2}",
                    pair_idx, mean, abs_mean
                );
                if let (Some(f0), Some(f1)) = (&flds[0], &flds[1]) {
                    let fa_raw = &frames[fi - 1];
                    let (mut raw_sum, mut comp_sum) = (0f64, 0f64);
                    let (mut cons, mut cnt) = (0u32, 0u32);
                    let wu = w as usize;
                    let hu = h as usize;
                    let mut fy = 0usize;
                    while fy < fh {
                        let mut fx = 0usize;
                        while fx < fw {
                            let ax = ((fx as f32 + 0.5) / flow_scale - 0.5)
                                .clamp(0.0, (wu - 1) as f32);
                            let ay = ((fy as f32 + 0.5) / flow_scale - 0.5)
                                .clamp(0.0, (hu - 1) as f32);
                            let a_val = fa_raw[ay as usize * wu + ax as usize] as f32;
                            let b_val = fb[ay as usize * wu + ax as usize] as f32;
                            raw_sum += (a_val - b_val).abs() as f64;
                            let mx = f0[(fy * fw + fx) * 2];
                            let my = f0[(fy * fw + fx) * 2 + 1];
                            let bs = sample_bilinear(
                                fb,
                                wu,
                                hu,
                                ax + mx * flow_to_full,
                                ay + my * flow_to_full,
                            );
                            comp_sum += (a_val - bs).abs() as f64;
                            let bfx = (fx as f32 + mx).round() as i32;
                            let bfy = (fy as f32 + my).round() as i32;
                            if bfx >= 0
                                && bfx < fw as i32
                                && bfy >= 0
                                && bfy < fh as i32
                            {
                                let bi = (bfy as usize * fw + bfx as usize) * 2;
                                let bmx = f1[bi];
                                let bmy = f1[bi + 1];
                                if ((mx + bmx).powi(2) + (my + bmy).powi(2)).sqrt() <= 2.0 {
                                    cons += 1;
                                }
                            }
                            cnt += 1;
                            fx += 4;
                        }
                        fy += 4;
                    }
                    let c = cnt.max(1) as f64;
                    println!(
                        "[comp] pair={:02} raw={:.1} comp={:.1} cons={:.1}% | cut={:.1} gpu_raw={:.1} gpu_comp={:.1} ratio={:.2}",
                        pair_idx,
                        raw_sum / c,
                        comp_sum / c,
                        100.0 * cons as f64 / c,
                        cstat.score,
                        cstat.raw_avg,
                        cstat.comp_avg,
                        cstat.flow_ratio()
                    );
                }
            }
        }

        let dump_pair: Option<usize> = std::env::var("RUSTDY_VIDEO_DUMP_PAIR").ok().and_then(|v| v.parse().ok());
        // v1.1.2 诊断：逗号分隔的多个 pair 编号，一次全片运行里导出多对；
        // 并额外导出 t=0.5（30→60fps 实际播放用的相位）。
        let dump_list: Vec<usize> = std::env::var("RUSTDY_VIDEO_DUMP_LIST")
            .ok()
            .map(|s| s.split(',').filter_map(|x| x.trim().parse().ok()).collect())
            .unwrap_or_default();
        if dump_pair == Some(pair_idx) || dump_list.contains(&pair_idx) {
            let dir = std::env::var("RUSTDY_VIDEO_DUMP_DIR").unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().to_string());
            let _ = std::fs::create_dir_all(&dir);
            let max_flow_px = w as f32 * 0.25;
            ip.synthesize(&d.device_ctx, 1.0 / 3.0, 1.0 / flow_scale, max_flow_px)?;
            let rgba1 = ip.read_out_rgba(&d.device, &d.device_ctx)?;
            save_rgba_bmp(&format!("{}\\dump_{:03}_s1.bmp", dir, pair_idx), &rgba1, w as usize, h as usize)?;
            ip.synthesize(&d.device_ctx, 0.5, 1.0 / flow_scale, max_flow_px)?;
            let rgbam = ip.read_out_rgba(&d.device, &d.device_ctx)?;
            save_rgba_bmp(&format!("{}\\dump_{:03}_mid.bmp", dir, pair_idx), &rgbam, w as usize, h as usize)?;
            ip.synthesize(&d.device_ctx, 2.0 / 3.0, 1.0 / flow_scale, max_flow_px)?;
            let rgba2 = ip.read_out_rgba(&d.device, &d.device_ctx)?;
            save_rgba_bmp(&format!("{}\\dump_{:03}_s2.bmp", dir, pair_idx), &rgba2, w as usize, h as usize)?;
            save_gray_bmp(&format!("{}\\dump_{:03}_a.bmp", dir, pair_idx), &frames[fi - 1], w as usize, h as usize)?;
            save_gray_bmp(&format!("{}\\dump_{:03}_b.bmp", dir, pair_idx), fb, w as usize, h as usize)?;
            if color_uv {
                if let Ok(rca) = ip.read_slot_rgba(&d.device, &d.device_ctx, 0) {
                    save_rgba_bmp(&format!("{}\\dump_{:03}_ca.bmp", dir, pair_idx), &rca, w as usize, h as usize)?;
                }
                if let Ok(rcb) = ip.read_slot_rgba(&d.device, &d.device_ctx, 1) {
                    save_rgba_bmp(&format!("{}\\dump_{:03}_cb.bmp", dir, pair_idx), &rcb, w as usize, h as usize)?;
                }
            }
            for fdir in 0..2 {
                if let Ok(fld) = ip.read_flow_field(&d.device, &d.device_ctx, fdir) {
                    let bytes: Vec<u8> = fld.iter().flat_map(|v| v.to_le_bytes()).collect();
                    let _ = std::fs::write(format!("{}\\dump_{:03}_flow{}.bin", dir, pair_idx, fdir), &bytes);
                }
            }
            println!("[dump] pair={} -> {}", pair_idx, dir);
        }
        if cut > 34.0 || motion_skip {
            if cut > 34.0 {
                cut_skips += 1;
                if reset_on_cut {
                    need_first = true;
                }
                println!("[cut] pair={:02} score={:.1} -> skip", pair_idx, cut);
            }
            if motion_skip {
                motion_skips += 1;
            }
        } else {
            let max_flow_px = w as f32 * 0.25;
            ip.synthesize(&d.device_ctx, 1.0 / 3.0, 1.0 / flow_scale, max_flow_px)?;
            ip.synthesize(&d.device_ctx, 2.0 / 3.0, 1.0 / flow_scale, max_flow_px)?;
        }
        ip.swap();
        a_gray = y_to_gray(fb);
        pair_idx += 1;

        if pair_idx % 30 == 0 {
            let s = ip.read_jitter(&d.device_ctx)?;
            let avg_cut = cut_scores.iter().sum::<f32>() / cut_scores.len().max(1) as f32;
            let max_cut = cut_scores.iter().cloned().fold(0.0f32, f32::max);
            match s {
                Some(s) => println!(
                    "[video-jitter] pair={:03} t={:.1}s E_static={:.2} static_bad={:.2}% sub_E={:.2} ghost={:.2}% flow_smooth={:.2} fb_err={:.2} fb_bad={:.2}% frames={} | cut_skips={} cut_avg={:.1} cut_max={:.1}",
                    pair_idx,
                    pair_idx as f64 / src_fps,
                    s.e_static,
                    s.static_bad_pct,
                    s.subtitle_e,
                    s.ghost_pct,
                    s.flow_smooth,
                    s.fb_err,
                    s.fb_bad_pct,
                    s.frames,
                    cut_skips,
                    avg_cut,
                    max_cut
                ),
                None => println!(
                    "[video-jitter] pair={:03} no frames synthesized (cut_skips={})",
                    pair_idx, cut_skips
                ),
            }
            cut_scores.clear();
        }
    }
    let elapsed = t_start.elapsed().as_secs_f64() * 1000.0;
    println!(
        "[video] done pairs={} wall={:.0}ms ({:.2}ms/pair) cut_skips={} motion_skips={}",
        pair_idx,
        elapsed,
        elapsed / pair_idx.max(1) as f64,
        cut_skips,
        motion_skips
    );
    // v1.1.1：可选 GPU 耗时基准（与生产 gpu_timer 同口径的 D3D11 时间戳查询）。
    // 用法：RUSTDY_VIDEO_BENCH=80，验证画质档两阶段 refine 是否回到 60fps 预算 6.67ms 内。
    if let Ok(ns) = std::env::var("RUSTDY_VIDEO_BENCH") {
        if let Ok(n) = ns.parse::<usize>() {
            if n > 0 {
                let ms = bench_flow_gpu_ms(&d, &mut ip, radius, n)?;
                println!(
                    "[bench] solve_flow radius={} flow_scale={} n={} gpu_ms_median={:.2}",
                    radius, flow_scale, n, ms
                );
                let sms = bench_synth_gpu_ms(&d, &mut ip, flow_scale, n)?;
                println!(
                    "[bench] synthesize t=0.5 flow_scale={} n={} gpu_ms_median={:.3}",
                    flow_scale, n, sms
                );
            }
        }
    }
    Ok(())
}

/// v1.1.1：用 D3D11 时间戳查询测量 `solve_flow` 的 GPU 耗时（中位数，跳过前 3 次暖机）。
unsafe fn bench_flow_gpu_ms(d: &Dev, ip: &mut Interp, radius: i32, n: usize) -> Result<f32, String> {
    let mk = |q: D3D11_QUERY| -> Result<ID3D11Query, String> {
        let desc = D3D11_QUERY_DESC { Query: q, MiscFlags: 0 };
        let mut o: Option<ID3D11Query> = None;
        d.device
            .CreateQuery(&desc, Some(&mut o))
            .map_err(|e| format!("CreateQuery: {}", e))?;
        o.ok_or_else(|| "bench query null".to_string())
    };
    let dj = mk(D3D11_QUERY_TIMESTAMP_DISJOINT)?;
    let q0 = mk(D3D11_QUERY_TIMESTAMP)?;
    let q1 = mk(D3D11_QUERY_TIMESTAMP)?;
    let ctx = &d.device_ctx;
    let dd_size = std::mem::size_of::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>() as u32;
    let ts_size = std::mem::size_of::<u64>() as u32;
    let mut samples: Vec<f32> = Vec::with_capacity(n);
    for i in 0..n + 3 {
        ctx.Begin(&dj);
        ctx.End(&q0);
        ip.solve_flow(ctx, radius, false)?;
        ctx.End(&q1);
        ctx.End(&dj);
        let mut dd = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        let mut t0: u64 = 0;
        let mut t1: u64 = 0;
        // S_FALSE 也被 windows crate 映射成 Ok，必须用 Frequency!=0 判断查询真正就绪
        let mut guard = 0u32;
        loop {
            let _ = ctx.GetData(&dj, Some(&mut dd as *mut _ as *mut c_void), dd_size, 0);
            if dd.Frequency != 0 {
                break;
            }
            guard += 1;
            if guard > 2_000_000 {
                return Err("bench: timestamp query never ready".into());
            }
        }
        let _ = ctx.GetData(&q0, Some(&mut t0 as *mut _ as *mut c_void), ts_size, 0);
        let _ = ctx.GetData(&q1, Some(&mut t1 as *mut _ as *mut c_void), ts_size, 0);
        if i >= 3 && !dd.Disjoint.as_bool() && t1 > t0 {
            samples.push(((t1 - t0) as f64 * 1000.0 / dd.Frequency as f64) as f32);
        }
    }
    if samples.is_empty() {
        return Err("bench: no valid GPU timestamp samples".into());
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Ok(samples[samples.len() / 2])
}

/// 背靠背连续执行 synthesize 的纯 GPU 时间戳耗时（不插 CPU 回读同步，口径同 solve_flow bench）。
unsafe fn bench_synth_gpu_ms(d: &Dev, ip: &mut Interp, flow_scale: f32, n: usize) -> Result<f32, String> {
    let mk = |q: D3D11_QUERY| -> Result<ID3D11Query, String> {
        let desc = D3D11_QUERY_DESC { Query: q, MiscFlags: 0 };
        let mut o: Option<ID3D11Query> = None;
        d.device
            .CreateQuery(&desc, Some(&mut o))
            .map_err(|e| format!("CreateQuery: {}", e))?;
        o.ok_or_else(|| "bench query null".to_string())
    };
    let dj = mk(D3D11_QUERY_TIMESTAMP_DISJOINT)?;
    let q0 = mk(D3D11_QUERY_TIMESTAMP)?;
    let q1 = mk(D3D11_QUERY_TIMESTAMP)?;
    let ctx = &d.device_ctx;
    let dd_size = std::mem::size_of::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>() as u32;
    let ts_size = std::mem::size_of::<u64>() as u32;
    let mut samples: Vec<f32> = Vec::with_capacity(n);
    for i in 0..n + 5 {
        ctx.Begin(&dj);
        ctx.End(&q0);
        ip.synthesize(ctx, 0.5, 1.0 / flow_scale, 220.0)?;
        ctx.End(&q1);
        ctx.End(&dj);
        let mut dd = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        let mut t0: u64 = 0;
        let mut t1: u64 = 0;
        let mut guard = 0u32;
        loop {
            let _ = ctx.GetData(&dj, Some(&mut dd as *mut _ as *mut c_void), dd_size, 0);
            if dd.Frequency != 0 {
                break;
            }
            guard += 1;
            if guard > 2_000_000 {
                return Err("synth bench: timestamp query never ready".into());
            }
        }
        let _ = ctx.GetData(&q0, Some(&mut t0 as *mut _ as *mut c_void), ts_size, 0);
        let _ = ctx.GetData(&q1, Some(&mut t1 as *mut _ as *mut c_void), ts_size, 0);
        if i >= 5 && !dd.Disjoint.as_bool() && t1 > t0 {
            samples.push(((t1 - t0) as f64 * 1000.0 / dd.Frequency as f64) as f32);
        }
    }
    if samples.is_empty() {
        return Err("synth bench: no valid GPU timestamp samples".into());
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Ok(samples[samples.len() / 2])
}

fn save_rgba_bmp(path: &str, rgba: &[u8], w: usize, h: usize) -> Result<(), String> {
    let row_pad = (3 * w + 3) & !3usize;
    let data_size = row_pad * h;
    let mut out = Vec::with_capacity(54 + data_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + data_size) as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(data_size as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        for x in 0..w {
            let i = (y * w + x) * 4;
            out.push(rgba[i + 2]); out.push(rgba[i + 1]); out.push(rgba[i]);
        }
        for _ in 0..(row_pad - 3 * w) { out.push(0); }
    }
    std::fs::write(path, out).map_err(|e| format!("write {}: {}", path, e))
}

fn save_gray_bmp(path: &str, gray: &[u8], w: usize, h: usize) -> Result<(), String> {
    let row_pad = (3 * w + 3) & !3usize;
    let data_size = row_pad * h;
    let mut out = Vec::with_capacity(54 + data_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + data_size) as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(data_size as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        for x in 0..w {
            let g = gray[y * w + x];
            out.push(g); out.push(g); out.push(g);
        }
        for _ in 0..(row_pad - 3 * w) { out.push(0); }
    }
    std::fs::write(path, out).map_err(|e| format!("write {}: {}", path, e))
}
