//! Stage 0：P010 探针（官方 FFmpeg 后端）。
//!
//! 隐藏诊断子命令 `p010probe <url>`：用指定 `sw_format`（nv12 / p010）的 hw_frames 池
//! 打开真实流并硬解 N 帧，报告：
//!   - 能否打开/解出帧、失败阶段与 FFmpeg 错误串
//!   - 硬解帧数 / 软解帧数（sw_frames）、实际帧像素格式
//!   - 解码循环的进程 CPU（总量 / 每帧 / 相对单核百分比）与墙钟耗时
//!   - 流与首帧的色彩元数据（colorspace / range / trc / primaries），按元数据做参考转换
//!   - 可选导出 1 张 PNG 截图（NV12 8-bit 或 P010 10-bit → RGB；HDR 走 BT.2020/PQ/HLG → BT.709 SDR）
//!
//! 不动正式播放路径：正式路径仍走 `Session::open_retries_timeout`（NV12）。
//! P010 的像素格式 id 在运行时用 `av_get_pix_fmt("p010le")` 解析（禁止写死编号）。

use crate::ffi::*;
use crate::session::*;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::time::Instant;

/// 与 `probe` 一致的附加帧数（池 = 16 + 16 = 32 片）。
const EXTRA_HW_FRAMES: i32 = 16;
const MAX_PACKETS: usize = 4000;
const MAX_WALL_MS: u128 = 30_000;

macro_rules! ptrace {
    ($($a:tt)*) => {
        if std::env::var_os("P010_TRACE").is_some() {
            crate::logln!($($a)*);
        }
    };
}

fn host_of(url: &str) -> String {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")).unwrap_or(url);
    rest.split('/').next().unwrap_or("").to_string()
}

unsafe fn pix_fmt_id(f: &Ffi, name: &str) -> i32 {
    let c = CString::new(name).unwrap();
    (f.av_get_pix_fmt)(c.as_ptr())
}

unsafe fn pix_fmt_name(f: &Ffi, id: i32) -> String {
    if id < 0 {
        return String::new();
    }
    cstr((f.av_get_pix_fmt_name)(id))
}

fn fail_stage_of(e: &str) -> &'static str {
    if e.contains("avformat_open_input") || e.contains("invalid candidate url") {
        "open_input"
    } else if e.contains("avformat_find_stream_info") {
        "find_stream_info"
    } else if e.contains("avcodec_find_decoder") {
        "find_decoder"
    } else if e.contains("av_hwdevice_ctx_create") {
        "hwdevice_create"
    } else if e.contains("av_hwframe_ctx_alloc") {
        "hwframe_ctx_alloc"
    } else if e.contains("av_hwframe_ctx_init") {
        "hwframe_ctx_init"
    } else if e.contains("avcodec_open2") {
        "avcodec_open2"
    } else if e.contains("avcodec_parameters_to_context") {
        "parameters_to_context"
    } else if e.contains("no video stream") {
        "no_video_stream"
    } else {
        "other"
    }
}

/// 当前进程 CPU 时间（user + kernel，秒），用于「解码循环 CPU」计量。
fn proc_cpu_s() -> f64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    unsafe {
        let mut c = FILETIME::default();
        let mut e = FILETIME::default();
        let mut k = FILETIME::default();
        let mut u = FILETIME::default();
        if GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u).is_err() {
            return 0.0;
        }
        let f = |ft: FILETIME| (((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64) as f64 * 1e-7;
        f(k) + f(u)
    }
}

// ---------------------------------------------------------------- color math (reference conversion)

fn kr_kb(cs: i32, h: i32) -> (f32, f32) {
    match cs {
        1 => (0.2126, 0.0722),
        5 | 6 => (0.299, 0.114),
        9 | 10 => (0.2627, 0.0593),
        _ => {
            if h >= 720 {
                (0.2126, 0.0722)
            } else {
                (0.299, 0.114)
            }
        }
    }
}

/// SMPTE ST 2084 PQ EOTF → 线性亮度，1.0 = 10000 nits。
fn pq_eotf(e: f32) -> f32 {
    let m1 = 0.1593017578125f32; // 2610/16384
    let m2 = 78.84375f32; // 2523/4096*128
    let c1 = 0.8359375f32; // 3424/4096
    let c2 = 18.8515625f32; // 2413/4096*32
    let c3 = 18.6875f32; // 2392/4096*32
    let e = e.clamp(0.0, 1.0);
    let p = e.powf(1.0 / m2);
    let num = (p - c1).max(0.0);
    let den = (c2 - c3 * p).max(1e-6);
    (num / den).powf(1.0 / m1)
}

/// ARIGB STD-B67 HLG 反 OETF → 线性，1.0 = 1000 nits（nominal peak）。
fn hlg_eotf(e: f32) -> f32 {
    let a = 0.17883277f32;
    let b = 0.28466892f32;
    let c = 0.55991073f32;
    let e = e.clamp(0.0, 1.0);
    if e <= 0.5 {
        e * e / 3.0
    } else {
        ((e - c) / a).exp() / 12.0 + b / 12.0
    }
}

fn bt709_oetf(l: f32) -> f32 {
    let l = l.clamp(0.0, 1.0);
    if l < 0.018 {
        4.5 * l
    } else {
        1.099 * l.powf(0.45) - 0.099
    }
}

fn bt709_inv_oetf(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v < 0.081 {
        v / 4.5
    } else {
        ((v + 0.099) / 1.099).powf(1.0 / 0.45)
    }
}

/// 线性 BT.2020 → 线性 BT.709 色域映射。
fn m2020_to_709(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    (
        1.6604910 * r - 0.5876411 * g - 0.0728499 * b,
        -0.1245505 * r + 1.1328999 * g - 0.0083494 * b,
        -0.0181508 * r - 0.1005789 * g + 1.1187297 * b,
    )
}

/// 高光软滚降：0.6 以下线性不变，以上渐近到 1.0（相对 SDR 参考白，避免高光硬切）。
fn tone_map(x: f32) -> f32 {
    let x = x.max(0.0);
    if x <= 0.6 {
        x
    } else {
        0.6 + 0.4 * (1.0 - (-(x - 0.6) / 0.4).exp())
    }
}

fn to8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

fn describe_color(cs: i32, cr: i32, trc: i32, prim: i32, h: i32) -> String {
    let (_, sp) = match cs {
        1 => ("", "bt709"),
        5 | 6 => ("", "bt601"),
        9 | 10 => ("", "bt2020"),
        _ => ("", if h >= 720 { "default->709" } else { "default->601" }),
    };
    let trc_s = match trc {
        1 => "bt709",
        8 => "linear",
        13 => "sRGB",
        14 | 15 => "bt2020-10/12",
        16 => "PQ(smpte2084)",
        18 => "HLG",
        _ => "unspecified/other",
    };
    let prim_s = match prim {
        1 => "bt709",
        9 => "bt2020",
        12 => "smpte432(p3)",
        _ => "unspecified/other",
    };
    let hdr = trc == 16 || trc == 18;
    let wide = prim == 9 || prim == 12 || cs == 9 || cs == 10;
    let path = if hdr {
        "EOTF(PQ/HLG) -> /203nits -> BT.2020->BT.709 gamut -> soft tone map -> BT.709 OETF"
    } else if wide {
        "SDR BT.2020: BT.709 inv-OETF -> gamut 2020->709 -> OETF"
    } else {
        "SDR BT.709 direct"
    };
    format!(
        "matrix={} range={} trc={}({}) primaries={}({}) convert=[{}]",
        sp,
        if cr == 2 { "full" } else { "limited" },
        trc,
        trc_s,
        prim,
        prim_s,
        path
    )
}

/// 下载到系统内存的 NV12（8-bit）或 P010（10-bit，16 位小端左对齐，>>6 得 10 位）帧 → RGB8。
/// 色彩转换严格按帧元数据（matrix / range / trc / primaries）分支。
pub(crate) unsafe fn convert_to_rgb8(
    y_ptr: *const u8,
    y_ls: usize,
    uv_ptr: *const u8,
    uv_ls: usize,
    w: usize,
    h: usize,
    ten_bit: bool,
    cs: i32,
    cr: i32,
    trc: i32,
    prim: i32,
) -> Vec<u8> {
    let (kr, kb) = kr_kb(cs, h as i32);
    let kg = 1.0 - kr - kb;
    let rv = 2.0 * (1.0 - kr);
    let bu = 2.0 * (1.0 - kb);
    let gu = 2.0 * kb * (1.0 - kb) / kg;
    let gv = 2.0 * kr * (1.0 - kr) / kg;
    let full = cr == 2;
    let (ysub, yspan, cmid, cspan) = if ten_bit {
        if full {
            (0.0f32, 1023.0f32, 512.0f32, 1023.0f32)
        } else {
            (64.0, 876.0, 512.0, 896.0)
        }
    } else if full {
        (0.0, 255.0, 128.0, 255.0)
    } else {
        (16.0, 219.0, 128.0, 224.0)
    };
    let hdr = trc == 16 || trc == 18;
    let wide = prim == 9 || prim == 12 || cs == 9 || cs == 10;
    let mut out = vec![0u8; w * h * 3];
    for y in 0..h {
        let yrow = y_ptr.add(y * y_ls);
        let uvrow = uv_ptr.add((y >> 1) * uv_ls);
        for x in 0..w {
            let (yy, uu, vv): (f32, f32, f32) = if ten_bit {
                let yw = u16::from_le_bytes([*yrow.add(x * 2), *yrow.add(x * 2 + 1)]) >> 6;
                let cbase = (x >> 1) * 4;
                let uw = u16::from_le_bytes([*uvrow.add(cbase), *uvrow.add(cbase + 1)]) >> 6;
                let vw = u16::from_le_bytes([*uvrow.add(cbase + 2), *uvrow.add(cbase + 3)]) >> 6;
                (yw as f32, uw as f32, vw as f32)
            } else {
                let yb = *yrow.add(x) as f32;
                let cbase = (x >> 1) * 2;
                (yb, *uvrow.add(cbase) as f32, *uvrow.add(cbase + 1) as f32)
            };
            let yn = (yy - ysub) / yspan;
            let un = (uu - cmid) / cspan;
            let vn = (vv - cmid) / cspan;
            let r = yn + rv * vn;
            let g = yn - gu * un - gv * vn;
            let b = yn + bu * un;
            let (ro, go, bo) = if hdr {
                let (lr, lg, lb) = match trc {
                    16 => (pq_eotf(r) * 10000.0, pq_eotf(g) * 10000.0, pq_eotf(b) * 10000.0),
                    _ => (hlg_eotf(r) * 1000.0, hlg_eotf(g) * 1000.0, hlg_eotf(b) * 1000.0),
                };
                let (mut lr, mut lg, mut lb) = (lr / 203.0, lg / 203.0, lb / 203.0);
                if wide {
                    let (r2, g2, b2) = m2020_to_709(lr, lg, lb);
                    lr = r2.max(0.0);
                    lg = g2.max(0.0);
                    lb = b2.max(0.0);
                }
                (
                    bt709_oetf(tone_map(lr)),
                    bt709_oetf(tone_map(lg)),
                    bt709_oetf(tone_map(lb)),
                )
            } else if wide {
                let (lr, lg, lb) = (bt709_inv_oetf(r), bt709_inv_oetf(g), bt709_inv_oetf(b));
                let (r2, g2, b2) = m2020_to_709(lr, lg, lb);
                (bt709_oetf(r2.max(0.0)), bt709_oetf(g2.max(0.0)), bt709_oetf(b2.max(0.0)))
            } else {
                (r, g, b)
            };
            let o = (y * w + x) * 3;
            out[o] = to8(ro);
            out[o + 1] = to8(go);
            out[o + 2] = to8(bo);
        }
    }
    out
}

/// `av_hwframe_transfer_data` 把 D3D11 帧下载到系统内存（P010/NV12），按元数据转 RGB8 并写 PNG。
/// 返回截图说明（sw 帧格式/尺寸/转换路径）。
unsafe fn dump_shot(
    f: &Ffi,
    frame: Vp,
    p010_id: i32,
    nv12_id: i32,
    cs: i32,
    cr: i32,
    trc: i32,
    prim: i32,
    path: &str,
) -> Result<(String, String), String> {
    let transfer = f.av_hwframe_transfer_data;
    let dst = (f.av_frame_alloc)();
    if dst.is_null() {
        return Err("av_frame_alloc null".into());
    }
    let rc = transfer(dst, frame, 0);
    if rc < 0 {
        let mut p = dst;
        (f.av_frame_free)(&mut p);
        return Err(format!("av_hwframe_transfer_data: {}", f.err_str(rc)));
    }
    let res = (|| -> Result<(String, String), String> {
        let fmt = crate::ffi::frame(dst).format;
        let mut w = crate::ffi::frame(dst).width;
        let mut h = crate::ffi::frame(dst).height;
        if w <= 0 || h <= 0 {
            w = crate::ffi::frame(frame).width;
            h = crate::ffi::frame(frame).height;
        }
        let ls0 = crate::ffi::frame(dst).linesize[0] as isize;
        let ls1 = crate::ffi::frame(dst).linesize[1] as isize;
        let d0 = crate::ffi::frame(dst).data[0] as Vp as *const u8;
        let d1 = crate::ffi::frame(dst).data[1] as Vp as *const u8;
        if w <= 0 || h <= 0 || d0.is_null() || d1.is_null() || ls0 < w as isize || ls1 <= 0 {
            return Err(format!("bad sw frame layout fmt={} {}x{} ls0={} ls1={}", fmt, w, h, ls0, ls1));
        }
        let ten_bit = fmt == p010_id && p010_id >= 0;
        if !ten_bit && !(fmt == nv12_id) {
            return Err(format!(
                "unexpected downloaded pix_fmt={} ({})",
                fmt,
                pix_fmt_name(f, fmt)
            ));
        }
        let rgb = convert_to_rgb8(
            d0,
            ls0 as usize,
            d1,
            ls1 as usize,
            w as usize,
            h as usize,
            ten_bit,
            cs,
            cr,
            trc,
            prim,
        );
        crate::png::write_rgb_png(path, w as u32, h as u32, &rgb)?;
        let note = format!(
            "sw_pix_fmt={} ({}) {}x{} linesize=({},{}) -> rgb8[{}x{}]; {}",
            fmt,
            pix_fmt_name(f, fmt),
            w,
            h,
            ls0,
            ls1,
            w,
            h,
            describe_color(cs, cr, trc, prim, h)
        );
        Ok((note, path.to_string()))
    })();
    (f.av_frame_unref)(dst);
    let mut p = dst;
    (f.av_frame_free)(&mut p);
    res
}

pub fn cmd_p010probe(pos: &[String], kv: &HashMap<String, String>, _fl: &HashSet<String>) -> Result<(), String> {
    let url = pos
        .first()
        .cloned()
        .ok_or("p010probe <url> [--sw-format p010|nv12] [--frames N] [--shot-frame K] [--shot out.png] [--out out.json]")?;
    let sw_arg = kv.get("--sw-format").cloned().unwrap_or_else(|| "p010".into());
    let want_frames: usize = kv.get("--frames").and_then(|s| s.parse().ok()).unwrap_or(10).max(1);
    let default_shot = want_frames.min(5).max(1);
    let shot_frame: usize = kv
        .get("--shot-frame")
        .and_then(|s| s.parse().ok())
        .unwrap_or(default_shot)
        .clamp(1, want_frames);
    let threads: i32 = kv.get("--threads").and_then(|s| s.parse().ok()).unwrap_or(1);
    let shot_path = kv.get("--shot").cloned();
    let out_path = kv.get("--out").cloned();
    let ffdir = kv.get("--ffmpeg-dir").cloned().unwrap_or_else(crate::ffi::default_runtime_dir);
    let timeout_ms: u32 = kv.get("--timeout-ms").and_then(|s| s.parse().ok()).unwrap_or(0);
    let attempts: u32 = kv.get("--retries").and_then(|s| s.parse().ok()).unwrap_or(1).max(1);

    unsafe {
        crate::logln!(
            "[p010probe] sw={} frames={} threads={} url_host={} url_len={}",
            sw_arg,
            want_frames,
            threads,
            host_of(&url),
            url.len()
        );
        let f = Ffi::load(&ffdir)?;
        (f.avformat_network_init)();

        let mut rep: Map<String, Value> = Map::new();
        rep.insert("url".into(), json!(url));
        rep.insert("url_host".into(), json!(host_of(&url)));
        rep.insert("ffmpeg_dir".into(), json!(ffdir));
        rep.insert("requested_sw_format".into(), json!(sw_arg));

        // ---- 运行时解析像素格式 id（不写死）----
        let nv12_id = pix_fmt_id(&f, "nv12");
        let p010_id = pix_fmt_id(&f, "p010le");
        let sw_id = match sw_arg.as_str() {
            "nv12" => nv12_id,
            "p010" | "p010le" => p010_id,
            other => return Err(format!("unknown --sw-format {} (nv12|p010)", other)),
        };
        rep.insert("nv12_id".into(), json!(nv12_id));
        rep.insert("p010_id".into(), json!(p010_id));
        rep.insert("p010_name".into(), json!(pix_fmt_name(&f, p010_id)));
        rep.insert("sw_format_id".into(), json!(sw_id));
        rep.insert("frames_requested".into(), json!(want_frames));

        let finish = |rep: &Map<String, Value>| -> Result<(), String> {
            let s = serde_json::to_string(&Value::Object(rep.clone())).map_err(|e| e.to_string())?;
            println!("{}", s);
            if let Some(out) = &out_path {
                if let Some(p) = std::path::Path::new(out).parent() {
                    let _ = std::fs::create_dir_all(p);
                }
                std::fs::write(out, &s).map_err(|e| format!("write {}: {}", out, e))?;
            }
            Ok(())
        };

        if sw_id < 0 {
            rep.insert("ok".into(), json!(false));
            rep.insert("fail_stage".into(), json!("pixfmt_resolve"));
            rep.insert("error".into(), json!(format!("av_get_pix_fmt({}) failed (export missing or unknown name)", sw_arg)));
            return finish(&rep);
        }

        // ---- open ----
        ptrace!("[ptrace] before open sw_id={}", sw_id);
        let t_open = Instant::now();
        let opened = Session::open_with_sw_format(
            &f,
            &url,
            true,
            EXTRA_HW_FRAMES,
            threads,
            None,
            attempts,
            timeout_ms,
            sw_id,
        );
        let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
        rep.insert("open_ms".into(), json!((open_ms * 10.0).round() / 10.0));
        let sess = match opened {
            Ok(s) => s,
            Err(e) => {
                rep.insert("ok".into(), json!(false));
                rep.insert("fail_stage".into(), json!(fail_stage_of(&e)));
                rep.insert("error".into(), json!(e));
                return finish(&rep);
            }
        };
        ptrace!("[ptrace] after open open_ms={:.0} hwdev={:?} ic={:?}", open_ms, sess.hwdev, sess.ic);
        rep.insert("open_ok".into(), json!(true));
        rep.insert("vcodec".into(), json!(sess.vcodec_name));
        rep.insert("codec_id".into(), json!(sess.codec_id));
        rep.insert("profile".into(), json!(sess.profile));
        rep.insert("level".into(), json!(sess.level));
        rep.insert("width".into(), json!(sess.width));
        rep.insert("height".into(), json!(sess.height));
        rep.insert("bit_rate".into(), json!(sess.bit_rate));
        rep.insert("duration_s".into(), json!((sess.duration_s * 1000.0).round() / 1000.0));
        rep.insert("fps".into(), json!(format!("{}/{}", sess.fps_num, sess.fps_den)));
        rep.insert("hw_active".into(), json!(sess.hw_active));
        rep.insert("tex".into(), json!(format!("{}x{}", sess.tex_w, sess.tex_h)));
        // stream codecpar pixel format（流声明的 sw 像素格式）
        {
            let nb = crate::ffi::fmt_ctx(sess.ic).nb_streams as i32;
            let streams = crate::ffi::fmt_ctx(sess.ic).streams as Vp as *const Vp;
            if sess.vidx >= 0 && sess.vidx < nb && !streams.is_null() {
                let vst = *streams.add(sess.vidx as usize);
                let vpar = crate::ffi::stream(vst).codecpar as Vp;
                let cfmt = crate::ffi::codecpar(vpar).format;
                rep.insert("cpar_pix_fmt".into(), json!(cfmt));
                rep.insert("cpar_pix_fmt_name".into(), json!(pix_fmt_name(&f, cfmt)));
            }
        }

        // 注：硬解能力以 Stage 1 的 D3D11 能力自检（ID3D11VideoDevice profile 枚举，
        // gpuprofiles 子命令）为准；官方 FFmpeg 的 av_hwdevice_get_hwframe_constraints
        // 可正常调用（保留为可选导出，不作为探测依赖）。

        // ---- decode loop ----
        let pkt = (f.av_packet_alloc)();
        let frame = (f.av_frame_alloc)();
        let mut frames = 0usize;
        let mut hw_frames = 0usize;
        let mut sw_frames = 0usize;
        let mut seen_fmts: Vec<i32> = Vec::new();
        let mut send_errs = 0usize;
        let mut recv_errs = 0usize;
        let mut first_err = String::new();
        let mut read_err = String::new();
        let mut packets = 0usize;
        let mut first_frame: Option<Value> = None;
        let mut shot_note = String::new();
        let mut shot_err = String::new();
        let mut shot_cpu_ms = 0.0f64;
        let mut first_frame_ms = 0.0f64;
        let cpu0 = proc_cpu_s();
        let w0 = Instant::now();
        'outer: while frames < want_frames {
            if packets >= MAX_PACKETS || w0.elapsed().as_millis() > MAX_WALL_MS {
                first_err = format!("{}; stopped: packets={} wall_ms={}", first_err, packets, w0.elapsed().as_millis());
                break;
            }
            let r = (f.av_read_frame)(sess.ic, pkt);
            if r < 0 {
                read_err = f.err_str(r);
                break;
            }
            packets += 1;
            let si = crate::ffi::packet(pkt).stream_index;
            if si == sess.vidx {
                let sr = (f.avcodec_send_packet)(sess.vctx, pkt);
                if sr < 0 && sr != AVERROR_AGAIN {
                    send_errs += 1;
                    if first_err.is_empty() {
                        first_err = format!("send_packet: {}", f.err_str(sr));
                    }
                }
                loop {
                    let gr = (f.avcodec_receive_frame)(sess.vctx, frame);
                    if gr < 0 {
                        if gr != AVERROR_AGAIN && gr != AVERROR_EOF {
                            recv_errs += 1;
                            if first_err.is_empty() {
                                first_err = format!("receive_frame: {}", f.err_str(gr));
                            }
                        }
                        break;
                    }
                    frames += 1;
                    ptrace!("[ptrace] frame #{} got", frames);
                    let fmt = crate::ffi::frame(frame).format;
                    let fw = crate::ffi::frame(frame).width;
                    let fh = crate::ffi::frame(frame).height;
                    let cs = crate::ffi::frame(frame).colorspace;
                    let cr = crate::ffi::frame(frame).color_range;
                    let trc = crate::ffi::frame(frame).color_trc;
                    let prim = crate::ffi::frame(frame).color_primaries;
                    if fmt == crate::ffi::pix_d3d11() {
                        hw_frames += 1;
                    } else {
                        sw_frames += 1;
                    }
                    if !seen_fmts.contains(&fmt) {
                        seen_fmts.push(fmt);
                    }
                    if frames == 1 {
                        first_frame_ms = w0.elapsed().as_secs_f64() * 1000.0;
                        first_frame = Some(json!({
                            "pix_fmt": fmt, "pix_fmt_name": pix_fmt_name(&f, fmt),
                            "w": fw, "h": fh, "colorspace": cs, "color_range": cr,
                            "color_trc": trc, "color_primaries": prim,
                            "color_note": describe_color(cs, cr, trc, prim, fh),
                        }));
                    }
                    if let Some(sp) = &shot_path {
                        if frames == shot_frame && shot_note.is_empty() && shot_err.is_empty() {
                            if fmt != crate::ffi::pix_d3d11() {
                                shot_err = format!("frame#{} is not a D3D11 hw frame (pix_fmt={})", frames, fmt);
                            } else {
                                // 截图（下载 + CPU 色彩转换 + PNG 编码）的 CPU 单独计量，不混入解码 CPU。
                                let sc0 = proc_cpu_s();
                                match dump_shot(&f, frame, p010_id, nv12_id, cs, cr, trc, prim, sp) {
                                    Ok((note, _)) => shot_note = format!("frame#{} {}", frames, note),
                                    Err(e) => shot_err = e,
                                }
                                shot_cpu_ms += (proc_cpu_s() - sc0) * 1000.0;
                            }
                        }
                    }
                    (f.av_frame_unref)(frame);
                    if frames >= want_frames {
                        break 'outer;
                    }
                }
            }
            (f.av_packet_unref)(pkt);
        }
        let cpu_ms = (proc_cpu_s() - cpu0) * 1000.0;
        let wall_ms = w0.elapsed().as_secs_f64() * 1000.0;
        ptrace!("[ptrace] loop end frames={} packets={} wall_ms={:.0} read_err={}", frames, packets, wall_ms, read_err);

        let fmt_list: Vec<Value> = seen_fmts
            .iter()
            .map(|&i| json!(format!("{}:{}", pix_fmt_name(&f, i), i)))
            .collect();
        let ok = frames > 0 && sw_frames == 0 && send_errs == 0 && recv_errs == 0 && shot_err.is_empty() && match &shot_path { Some(_) => !shot_note.is_empty(), None => true };
        rep.insert("ok".into(), json!(ok));
        if !ok {
            rep.insert("fail_stage".into(), json!(if frames == 0 { "decode" } else if sw_frames > 0 { "software_fallback" } else { "decode_err" }));
        }
        rep.insert("frames".into(), json!(frames));
        rep.insert("hw_frames".into(), json!(hw_frames));
        rep.insert("sw_frames".into(), json!(sw_frames));
        rep.insert("frame_pix_fmts".into(), json!(fmt_list));
        rep.insert("packets".into(), json!(packets));
        rep.insert("send_errs".into(), json!(send_errs));
        rep.insert("recv_errs".into(), json!(recv_errs));
        rep.insert("first_err".into(), json!(first_err));
        rep.insert("read_err".into(), json!(read_err));
        rep.insert("first_frame_ms".into(), json!((first_frame_ms * 10.0).round() / 10.0));
        rep.insert("first_frame".into(), first_frame.unwrap_or(Value::Null));
        rep.insert("cpu_ms_total".into(), json!((cpu_ms * 10.0).round() / 10.0));
        rep.insert("wall_ms".into(), json!((wall_ms * 10.0).round() / 10.0));
        let decode_cpu_ms = (cpu_ms - shot_cpu_ms).max(0.0);
        if shot_cpu_ms > 0.0 {
            rep.insert("shot_cpu_ms".into(), json!((shot_cpu_ms * 10.0).round() / 10.0));
        }
        rep.insert("decode_cpu_ms_total".into(), json!((decode_cpu_ms * 10.0).round() / 10.0));
        if frames > 0 {
            rep.insert("cpu_ms_per_frame".into(), json!(((decode_cpu_ms / frames as f64) * 100.0).round() / 100.0));
            rep.insert("wall_ms_per_frame".into(), json!(((wall_ms / frames as f64) * 100.0).round() / 100.0));
        }
        if wall_ms > 0.0 {
            rep.insert("decode_cpu_pct_one_core".into(), json!(((decode_cpu_ms / wall_ms) * 1000.0).round() / 10.0));
        }
        if !shot_note.is_empty() {
            rep.insert("shot".into(), json!(shot_note));
        }
        if !shot_err.is_empty() {
            rep.insert("shot_err".into(), json!(shot_err));
        }

        ptrace!("[ptrace] before cleanup");
        (f.av_packet_unref)(pkt);
        let mut p = pkt;
        (f.av_packet_free)(&mut p);
        let mut fr = frame;
        (f.av_frame_free)(&mut fr);
        ptrace!("[ptrace] before session close");
        let mut ss = sess;
        ss.close();
        ptrace!("[ptrace] before finish");
        let r = finish(&rep);
        ptrace!("[ptrace] after finish");
        r
    }
}
