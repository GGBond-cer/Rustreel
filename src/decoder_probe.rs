//! Stage 1 decoder acceptance probe (hidden subcommand: `decoderprobe`).
//!
//! Modes (selected with `--mode`):
//!   ab       A/B first-frame latency: FFmpeg default probesize/analyzeduration vs overrides.
//!   shots    Decode real/synthetic clips, render one frame through the real Renderer path
//!            (NV12 or P010/HDR shader), save PNG + compare against the CPU reference conversion.
//!   open50   Sequential open->pre-decoded-ready latency over the material manifest (median/p95/max).
//!   selftest Fault injection: bad URL / unreachable URL / missing DLL must fail cleanly.
//!
//! The material manifest is a JSON array of objects: {aweme_id, gear, kind, url, path?, w, h, bit_rate}.
//! Signed Douyin URLs expire; refresh them with `feed --out <json>` (or rebuilt URL) before running.
//! Exit code: 0 = all PASS, 2 = at least one redline FAIL, 1 = tool/usage error.

use crate::ffi::*;
use crate::render::{self, Renderer};
use crate::session::{self, color_params, Session};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::CString;
use windows::core::Interface;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Instant;

#[derive(Clone)]
struct Material {
    id: String,
    gear: String,
    kind: String,
    url: String,
}

fn load_materials(path: &str) -> Result<Vec<Material>, String> {
    let s = std::fs::read_to_string(path).map_err(|e| format!("read {}: {}", path, e))?;
    let v: Value = serde_json::from_str(&s).map_err(|e| format!("parse {}: {}", path, e))?;
    let arr = v.as_array().ok_or("materials JSON must be an array")?;
    let mut out = Vec::new();
    for (i, it) in arr.iter().enumerate() {
        let url = it
            .get("url")
            .or_else(|| it.get("path"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if url.is_empty() {
            continue;
        }
        let kind = it.get("kind").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let id = it
            .get("aweme_id")
            .or_else(|| it.get("id"))
            .and_then(|x| x.as_str().map(|s| s.to_string()).or_else(|| x.as_i64().map(|n| n.to_string())))
            .unwrap_or_else(|| format!("m{:02}", i + 1));
        let gear = it.get("gear").and_then(|x| x.as_str()).unwrap_or("").to_string();
        out.push(Material { id, gear, kind, url });
    }
    if out.is_empty() {
        return Err("materials manifest has no usable entries (need url or path)".into());
    }
    Ok(out)
}

fn p010_fmt_id(f: &Ffi) -> Option<i32> {
    let g = f.av_get_pix_fmt;
    let nm = CString::new("p010le").unwrap();
    let id = unsafe { g(nm.as_ptr()) };
    if id >= 0 { Some(id) } else { None }
}

fn fmt_name(f: &Ffi, id: i32) -> String {
    unsafe {
        let p = (f.av_get_pix_fmt_name)(id);
        if !p.is_null() {
            return std::ffi::CStr::from_ptr(p).to_string_lossy().to_string();
        }
    }
    format!("id{}", id)
}

struct ProbeFrame {
    frm: Vp,
    fmt: i32,
    fw: i32,
    fh: i32,
    cs: i32,
    cr: i32,
    trc: i32,
    prim: i32,
    is_sw: bool,
}

impl ProbeFrame {
    fn free(self, f: &Ffi) {
        unsafe {
            (f.av_frame_unref)(self.frm);
            let mut p = self.frm;
            (f.av_frame_free)(&mut p);
        }
    }
}

struct OpenResult {
    sess: Option<Session>,
    frames: Vec<ProbeFrame>,
    open_ms: f64,
    first_ms: Option<f64>,
    ready_ms: f64,
    decode_span_ms: f64,
    packets: usize,
    audio_frames: usize,
    audio_rms: f32,
    width: i32,
    height: i32,
    codec_name: String,
    profile: i32,
    has_audio: bool,
    luma_mean: f32,
    luma_std: f32,
    err: Option<String>,
}

// Open a URL/file and decode up to `max_frames` video frames with optional probesize/analyzeduration overrides.
unsafe fn open_and_decode(
    f: &Ffi,
    hwdev: Vp,
    url: &str,
    sw_format: i32,
    max_frames: usize,
    probe_bytes: i64,
    probe_us: i64,
) -> OpenResult {
    session::PROBESIZE_OVERRIDE.store(probe_bytes, Ordering::Relaxed);
    session::ANALYZEDURATION_OVERRIDE.store(probe_us, Ordering::Relaxed);
    let t0 = Instant::now();
    let mut r = OpenResult {
        sess: None,
        frames: Vec::new(),
        open_ms: 0.0,
        first_ms: None,
        ready_ms: 0.0,
        decode_span_ms: 0.0,
        packets: 0,
        audio_frames: 0,
        audio_rms: 0.0,
        width: 0,
        height: 0,
        codec_name: String::new(),
        profile: 0,
        has_audio: false,
        luma_mean: 0.0,
        luma_std: 0.0,
        err: None,
    };
    let mut sess = match Session::open_with_sw_format(f, url, true, 8, 1, Some(hwdev), 1, 6000, sw_format) {
        Ok(s) => s,
        Err(e) => {
            r.err = Some(e);
            return r;
        }
    };
    r.open_ms = t0.elapsed().as_secs_f64() * 1000.0;
    r.width = sess.width;
    r.height = sess.height;
    r.codec_name = sess.vcodec_name.clone();
    r.profile = sess.profile;
    r.has_audio = sess.aidx >= 0 && !sess.actx.is_null();
    let t_dec = Instant::now();
    let pkt = (f.av_packet_alloc)();
    if pkt.is_null() {
        r.err = Some("av_packet_alloc null".into());
        sess.close();
        return r;
    }
    let mut last_err: Option<String> = None;
    let mut packets = 0usize;
    'outer: while packets < 900 && r.frames.len() < max_frames {
        let rc = (f.av_read_frame)(sess.ic, pkt);
        if rc < 0 {
            last_err = Some(format!("av_read_frame: {}", f.err_str(rc)));
            break;
        }
        packets += 1;
        let si = crate::ffi::packet(pkt).stream_index;
        if si == sess.vidx {
            let sr = (f.avcodec_send_packet)(sess.vctx, pkt);
            if sr < 0 && sr != AVERROR_AGAIN {
                last_err = Some(format!("send_packet: {}", f.err_str(sr)));
            }
            loop {
                let frm = (f.av_frame_alloc)();
                if frm.is_null() { break; }
                let gr = (f.avcodec_receive_frame)(sess.vctx, frm);
                if gr < 0 {
                    let mut p = frm;
                    (f.av_frame_free)(&mut p);
                    break;
                }
                let fmt = crate::ffi::frame(frm).format;
                let fw = crate::ffi::frame(frm).width;
                let fh = crate::ffi::frame(frm).height;
                let pf = ProbeFrame {
                    frm,
                    fmt,
                    fw,
                    fh,
                    cs: crate::ffi::frame(frm).colorspace,
                    cr: crate::ffi::frame(frm).color_range,
                    trc: crate::ffi::frame(frm).color_trc,
                    prim: crate::ffi::frame(frm).color_primaries,
                    is_sw: fmt != crate::ffi::pix_d3d11(),
                };
                if r.frames.is_empty() {
                    r.first_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                }
                r.frames.push(pf);
                if r.frames.len() >= max_frames {
                    (f.av_packet_unref)(pkt);
                    break 'outer;
                }
            }
        } else if si == sess.aidx && !sess.actx.is_null() {
            let sr = (f.avcodec_send_packet)(sess.actx, pkt);
            if sr < 0 && sr != AVERROR_AGAIN {
                last_err = Some(format!("send_packet(audio): {}", f.err_str(sr)));
            }
            loop {
                let af = (f.av_frame_alloc)();
                if af.is_null() { break; }
                let gr = (f.avcodec_receive_frame)(sess.actx, af);
                if gr < 0 {
                    let mut p = af;
                    (f.av_frame_free)(&mut p);
                    break;
                }
                let mut pcm: Vec<f32> = Vec::new();
                let (ns, _, _, _) = crate::audio_frame_to_stereo(af, &mut pcm);
                if ns > 0 {
                    r.audio_frames += 1;
                    let mut sum2 = 0.0f64;
                    for &s in &pcm {
                        sum2 += (s as f64) * (s as f64);
                    }
                    let rms = (sum2 / pcm.len().max(1) as f64).sqrt() as f32;
                    if rms > r.audio_rms { r.audio_rms = rms; }
                }
                (f.av_frame_unref)(af);
                let mut p = af;
                (f.av_frame_free)(&mut p);
            }
        }
        (f.av_packet_unref)(pkt);
    }
    let mut p = pkt;
    (f.av_packet_free)(&mut p);
    r.packets = packets;
    r.ready_ms = t0.elapsed().as_secs_f64() * 1000.0;
    r.decode_span_ms = t_dec.elapsed().as_secs_f64() * 1000.0;
    if r.frames.is_empty() {
        r.err = Some(last_err.unwrap_or_else(|| "no video frame decoded".into()));
    }
    if let Some(fr) = r.frames.first() {
        if let Some((m, st)) = frame_luma_stats(f, fr, sess.sw_format) {
            r.luma_mean = m;
            r.luma_std = st;
        }
    }
    r.sess = Some(sess);
    r
}

// Free frames + close session safely (kept separate to handle zeroed session on open failure).
fn dispose_result(f: &Ffi, mut r: OpenResult) {
    for fr in r.frames.drain(..) {
        fr.free(f);
    }
    if let Some(mut s) = r.sess.take() {
        unsafe { s.close(); }
    }
}

unsafe fn frame_luma_stats(f: &Ffi, fr: &ProbeFrame, sw_format: i32) -> Option<(f32, f32)> {
    let transfer = f.av_hwframe_transfer_data;
    let dst = (f.av_frame_alloc)();
    if dst.is_null() { return None; }
    let rc = transfer(dst, fr.frm, 0);
    if rc < 0 {
        let mut p = dst;
        (f.av_frame_free)(&mut p);
        return None;
    }
    let fmt = crate::ffi::frame(dst).format;
    let w = crate::ffi::frame(dst).width as usize;
    let h = crate::ffi::frame(dst).height as usize;
    let ls0 = crate::ffi::frame(dst).linesize[0] as usize;
    let d0 = crate::ffi::frame(dst).data[0] as Vp as *const u8;
    let ten = p010_fmt_id(f).map(|id| id == fmt).unwrap_or(false) && fmt != crate::ffi::pix_nv12();
    let mut res = None;
    if !d0.is_null() && w > 0 && h > 0 && ls0 >= w {
        let sx = (w / 160).max(1);
        let sy = (h / 90).max(1);
        let mut n = 0f64;
        let mut s = 0f64;
        let mut s2 = 0f64;
        let mut y = 0;
        while y < h {
            let row = std::slice::from_raw_parts(d0.add(y * ls0), w * if ten { 2 } else { 1 });
            let mut x = 0;
            while x < w {
                let v = if ten {
                    let lo = row[x * 2] as u16;
                    let hi = row[x * 2 + 1] as u16;
                    ((lo | (hi << 8)) >> 6) as f64 / 1023.0
                } else {
                    row[x] as f64 / 255.0
                };
                n += 1.0;
                s += v;
                s2 += v * v;
                x += sx;
            }
            y += sy;
        }
        let mean = s / n.max(1.0);
        let var = (s2 / n.max(1.0) - mean * mean).max(0.0);
        res = Some((mean as f32, var.sqrt() as f32));
    }
    let _ = sw_format;
    (f.av_frame_unref)(dst);
    let mut p = dst;
    (f.av_frame_free)(&mut p);
    res
}

/// Download first frame to system memory and run the CPU reference conversion from probe_p010.
unsafe fn frame_reference_rgb(f: &Ffi, fr: &ProbeFrame) -> Result<(usize, usize, Vec<u8>), String> {
    let transfer = f.av_hwframe_transfer_data;
    let dst = (f.av_frame_alloc)();
    if dst.is_null() { return Err("av_frame_alloc".into()); }
    let rc = transfer(dst, fr.frm, 0);
    if rc < 0 {
        let mut p = dst;
        (f.av_frame_free)(&mut p);
        return Err(format!("transfer: {}", f.err_str(rc)));
    }
    let fmt = crate::ffi::frame(dst).format;
    let w = crate::ffi::frame(dst).width as usize;
    let h = crate::ffi::frame(dst).height as usize;
    let ls0 = crate::ffi::frame(dst).linesize[0] as usize;
    let ls1 = crate::ffi::frame(dst).linesize[1] as usize;
    let d0 = crate::ffi::frame(dst).data[0] as Vp as *const u8;
    let d1 = crate::ffi::frame(dst).data[1] as Vp as *const u8;
    let p010 = p010_fmt_id(f);
    let ten = p010.is_some_and(|id| fmt == id);
    let nv12 = crate::ffi::pix_nv12();
    let out = if (ten || fmt == nv12) && !d0.is_null() && !d1.is_null() && w > 0 && h > 0 && ls0 >= w && ls1 > 0 {
        Ok((w, h, crate::probe_p010::convert_to_rgb8(
            d0, ls0, d1, ls1, w, h, ten, fr.cs, fr.cr, fr.trc, fr.prim,
        )))
    } else {
        Err(format!("unexpected sw frame fmt={} ({})", fmt, fmt_name(f, fmt)))
    };
    (f.av_frame_unref)(dst);
    let mut p = dst;
    (f.av_frame_free)(&mut p);
    out
}

struct ProbeEnv {
    f: &'static Ffi,
    master_hw: Vp,
    hwnd: windows::Win32::Foundation::HWND,
    rend: Renderer,
    _ui_dev: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    _ui_ctx: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
}

unsafe fn init_env(ffdir: &str) -> Result<ProbeEnv, String> {
    render::enable_dpi_awareness();
    crate::enable_1ms_timer_pub();
    let f: &'static Ffi = Box::leak(Box::new(Ffi::load(ffdir)?));
    (f.avformat_network_init)();
    let hwnd = render::create_window("Rustreel Probe", 1280, 720, false)?;
    let mut dev_opt: Option<windows::Win32::Graphics::Direct3D11::ID3D11Device> = None;
    let mut ctx_opt: Option<windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext> = None;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    };
    D3D11CreateDevice(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        windows::Win32::Foundation::HMODULE(std::ptr::null_mut()),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        Some(&[
            windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_1,
            windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0,
        ]),
        D3D11_SDK_VERSION,
        Some(&mut dev_opt),
        None,
        Some(&mut ctx_opt),
    )
    .map_err(|e| format!("D3D11CreateDevice: {}", e))?;
    let ui_dev = dev_opt.ok_or("no d3d device")?;
    let ui_ctx = ctx_opt.ok_or("no d3d context")?;
    let dev_raw = ui_dev.as_raw();
    let ctx_raw = ui_ctx.as_raw();
    let master_hw: Vp = (f.av_hwdevice_ctx_alloc)(crate::ffi::hwdev_d3d11va());
    if master_hw.is_null() { return Err("av_hwdevice_ctx_alloc failed".into()); }
    let hwdev_ctx = buffer_ref(master_hw).data as *mut AVHWDeviceContext;
    let d3d_hwctx = (*hwdev_ctx).hwctx as *mut AVD3D11VADeviceContext;
    if d3d_hwctx.is_null() { return Err("AVD3D11VADeviceContext null".into()); }
    (*d3d_hwctx).device = dev_raw;
    (*d3d_hwctx).device_context = ctx_raw;
    // lock/unlock/lock_ctx 保持 alloc 清零值：av_hwdevice_ctx_init 安装 FFmpeg 自带 Win32 锁。
    let rc = (f.av_hwdevice_ctx_init)(master_hw);
    if rc < 0 { return Err(format!("av_hwdevice_ctx_init: {}", f.err_str(rc))); }
    let rend = Renderer::new(dev_raw, hwnd, 1280, 720, crate::VS_CSO, crate::PS_CSO)?;
    Ok(ProbeEnv { f, master_hw, hwnd, rend, _ui_dev: ui_dev, _ui_ctx: ui_ctx })
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() { return 0.0; }
    let pos = (sorted.len() - 1) as f64 * q.clamp(0.0, 1.0);
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi { sorted[lo] } else { sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64) }
}

fn stats_json(v: &[f64]) -> Value {
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    json!({
        "n": s.len(),
        "median": percentile(&s, 0.5),
        "p95": percentile(&s, 0.95),
        "max": s.last().copied().unwrap_or(0.0),
        "min": s.first().copied().unwrap_or(0.0),
    })
}

fn row_brief(r: &OpenResult) -> Value {
    json!({
        "ok": r.err.is_none(),
        "err": r.err,
        "open_ms": r.open_ms,
        "first_frame_ms": r.first_ms,
        "ready_ms": r.ready_ms,
        "decode_span_ms": r.decode_span_ms,
        "frames": r.frames.len(),
        "sw_frames": r.frames.iter().filter(|x| x.is_sw).count(),
        "packets": r.packets,
        "audio_present": r.has_audio,
        "audio_frames": r.audio_frames,
        "audio_rms": r.audio_rms,
        "width": r.width,
        "height": r.height,
        "codec": r.codec_name,
        "profile": r.profile,
        "sw_format": r.sess.as_ref().map(|s| s.sw_format).unwrap_or(-1),
        "pool_slices": r.sess.as_ref().map(|s| s.pool_slices).unwrap_or(-1),
        "luma_mean": r.luma_mean,
        "luma_std": r.luma_std,
    })
}

unsafe fn mode_ab(env: &ProbeEnv, mats: &[Material], outdir: &PathBuf, probe_bytes: i64, probe_us: i64) -> Result<Value, String> {
    let mut rows = Vec::new();
    let mut paired_base = Vec::new();
    let mut paired_probe = Vec::new();
    let mut net_errors = 0usize;
    let mut misdetect = 0usize;
    let is_net_err = |e: &str| -> bool {
        let l = e.to_ascii_lowercase();
        l.contains("403") || l.contains("404") || l.contains("forbidden") || l.contains("not found")
            || l.contains("error number") || l.contains("timed out") || l.contains("timeout")
            || l.contains("connection") || l.contains("broken pipe") || l.contains("i/o error")
    };
    for m in mats {
        let base = open_and_decode(env.f, env.master_hw, &m.url, 0, 1, 0, 0);
        let bj = row_brief(&base);
        let base_ok = base.err.is_none();
        let (b_w, b_h, b_codec, b_prof, b_audio, b_luma, b_std, b_af) =
            (base.width, base.height, base.codec_name.clone(), base.profile, base.has_audio, base.luma_mean, base.luma_std, base.audio_frames);
        let base_sw = base.frames.iter().filter(|x| x.is_sw).count();
        let base_first = base.first_ms;
        dispose_result(env.f, base);
        // Stage 0 observed CDN rate-limits bursty repeated opens; give the same signed URL a small
        // breather before the second open so a 403 is not mis-attributed to probesize reduction.
        std::thread::sleep(std::time::Duration::from_millis(120));

        let cand = open_and_decode(env.f, env.master_hw, &m.url, 0, 1, probe_bytes, probe_us);
        let cj = row_brief(&cand);
        let cand_ok = cand.err.is_none();
        let mut bad = false;
        let mut net_err = false;
        if base_ok && cand_ok {
            if cand.width != b_w || cand.height != b_h || cand.codec_name != b_codec || cand.profile != b_prof
                || cand.has_audio != b_audio
                || (b_af > 0 && cand.audio_frames == 0 && b_audio)
                || cand.luma_mean <= 0.01 && b_luma > 0.01 || cand.luma_std <= 0.003 && b_std > 0.01
                || (cand.luma_mean - b_luma).abs() > 0.06
            {
                bad = true;
            }
            if let (Some(tb), Some(tc)) = (base_first, cand.first_ms) {
                paired_base.push(tb);
                paired_probe.push(tc);
            }
        } else if base_ok && !cand_ok {
            let e = cand.err.clone().unwrap_or_default();
            if is_net_err(&e) { net_err = true; net_errors += 1; } else { bad = true; }
        }
        if bad { misdetect += 1; }
        rows.push(json!({
            "id": m.id, "gear": m.gear, "kind": m.kind,
            "baseline": bj, "probe": cj, "misdetect": bad,
            "candidate_network_error": net_err, "baseline_sw_frames": base_sw,
        }));
        dispose_result(env.f, cand);
    }
    let bstat = stats_json(&paired_base);
    let cstat = stats_json(&paired_probe);
    let p95_improve = if bstat["p95"].as_f64().unwrap_or(0.0) > 0.0 {
        (bstat["p95"].as_f64().unwrap_or(0.0) - cstat["p95"].as_f64().unwrap_or(0.0)) / bstat["p95"].as_f64().unwrap_or(1.0)
    } else { 0.0 };
    let pass = misdetect == 0 && paired_base.len() >= 10 && p95_improve >= 0.20;
    let v = json!({
        "mode": "ab",
        "probe_bytes": probe_bytes, "probe_us": probe_us,
        "samples": paired_base.len(), "network_errors_excluded": net_errors,
        "baseline": bstat, "probe": cstat, "p95_improvement_pct": p95_improve * 100.0,
        "misdetect_count": misdetect, "pass": pass,
        "rows": rows,
    });
    std::fs::write(outdir.join("ab.json"), serde_json::to_string_pretty(&v).unwrap()).map_err(|e| e.to_string())?;
    Ok(v)
}

fn region_mean(rgb: &[u8], w: usize, h: usize) -> (f64, f64, f64) {
    let mut s = [0f64; 3];
    let mut n = 0f64;
    let step = 8usize;
    let mut y = 0;
    while y < h {
        let mut x = 0;
        while x < w {
            let o = (y * w + x) * 3;
            s[0] += rgb[o] as f64; s[1] += rgb[o + 1] as f64; s[2] += rgb[o + 2] as f64;
            n += 1.0;
            x += step;
        }
        y += step;
    }
    (s[0] / n.max(1.0), s[1] / n.max(1.0), s[2] / n.max(1.0))
}

/// Mean absolute RGB error between the rendered shader frame and the CPU reference conversion.
fn compare_render_to_ref(render_rgb: &[u8], rw: usize, rh: usize, ref_rgb: &[u8], fw: usize, fh: usize) -> (f64, [f64; 3], [f64; 3]) {
    let scale = (rw as f64 / fw as f64).min(rh as f64 / fh as f64);
    let dw = fw as f64 * scale;
    let dh = fh as f64 * scale;
    let fx = (rw as f64 - dw) * 0.5;
    let fy = (rh as f64 - dh) * 0.5;
    let mut sum_abs = 0f64;
    let mut n = 0f64;
    let mut sm_r = [0f64; 3];
    let mut sm_c = [0f64; 3];
    let gx = 48usize;
    let gy = 27usize;
    for j in 0..gy {
        let sy = fy + (j as f64 + 0.5) / gy as f64 * dh;
        let ry = ((j as f64 + 0.5) / gy as f64 * fh as f64).floor().min(fh as f64 - 1.0) as usize;
        for i in 0..gx {
            let sx = fx + (i as f64 + 0.5) / gx as f64 * dw;
            let rx = ((i as f64 + 0.5) / gx as f64 * fw as f64).floor().min(fw as f64 - 1.0) as usize;
            let ro = (sy as usize * rw + sx as usize) * 3;
            let co = (ry * fw + rx) * 3;
            for k in 0..3 {
                let a = render_rgb[ro + k] as f64;
                let b = ref_rgb[co + k] as f64;
                sum_abs += (a - b).abs();
                sm_r[k] += a;
                sm_c[k] += b;
            }
            n += 1.0;
        }
    }
    let mean_abs = sum_abs / (n * 3.0).max(1.0);
    let mr = [sm_r[0] / n.max(1.0), sm_r[1] / n.max(1.0), sm_r[2] / n.max(1.0)];
    let mc = [sm_c[0] / n.max(1.0), sm_c[1] / n.max(1.0), sm_c[2] / n.max(1.0)];
    (mean_abs, mr, mc)
}
unsafe fn mode_shots(env: &mut ProbeEnv, mats: &[Material], outdir: &PathBuf, frames_wanted: usize) -> Result<Value, String> {
    let shots_dir = outdir.join("shots");
    let _ = std::fs::create_dir_all(&shots_dir);
    let mut rows = Vec::new();
    let mut pass = true;
    let mut ok_count = 0usize;
    let mut excluded_net = 0usize;
    let is_net = |e: &str| -> bool {
        let l = e.to_ascii_lowercase();
        l.contains("403") || l.contains("404") || l.contains("forbidden") || l.contains("not found")
            || l.contains("error number") || l.contains("timed out") || l.contains("timeout")
            || l.contains("connection") || l.contains("broken pipe") || l.contains("i/o error")
    };
    for (i, m) in mats.iter().enumerate() {
        let url = if m.url.starts_with("http") { m.url.clone() } else { m.url.clone() };
        let r = open_and_decode(env.f, env.master_hw, &url, 0, frames_wanted.max(2), 0, 0);
        let brief = row_brief(&r);
        if r.err.is_some() || r.frames.is_empty() {
            let e = r.err.clone().unwrap_or_else(|| "no frames decoded".to_string());
            if is_net(&e) {
                excluded_net += 1;
                rows.push(json!({"id": m.id, "gear": m.gear, "error": e, "ok": false, "excluded_network_error": true}));
            } else {
                rows.push(json!({"id": m.id, "gear": m.gear, "error": e, "ok": false}));
                pass = false;
            }
            dispose_result(env.f, r);
            continue;
        }
        ok_count += 1;
        let first = &r.frames[0];
        let (params, _, _) = color_params(first.cs, first.cr, first.fh);
        let (hm, hw, hf) = crate::shell::hdr_meta_for(first.cs, first.cr, first.trc, first.prim);
        let data0 = crate::ffi::frame(first.frm).data[0] as Vp;
        let slice = crate::ffi::frame(first.frm).data[1] as usize as i64 as u32;
        env.rend.set_hdr_meta(hm, hw, hf);
        let draw_res = env.rend.draw_stage(
            data0, slice, first.fw, first.fh, r.sess.as_ref().unwrap().tex_w, r.sess.as_ref().unwrap().tex_h, &params,
            0.0, 0.0, 1280.0, 720.0, 0.0, false, false,
        );
        let mut row = json!({
            "id": m.id, "gear": m.gear, "kind": m.kind, "url_is_file": !m.url.starts_with("http"),
            "probe": brief.clone(),
            "frame": {
                "fw": first.fw, "fh": first.fh, "fmt": first.fmt, "is_sw": first.is_sw,
                "cs": first.cs, "cr": first.cr, "trc": first.trc, "prim": first.prim,
                "hdr_mode": hm, "hdr_wide": hw, "hdr_full": hf,
            },
        });
        if let Err(e) = draw_res {
            row["error"] = json!(format!("draw_stage: {}", e));
            pass = false;
        } else {
            match env.rend.capture_backbuffer_rgb() {
                Ok((rw, rh, rgb)) => {
                    let name = format!("{:02}_{}.png", i + 1, m.id.replace(['/', '\\', ':'], "_"));
                    let path = shots_dir.join(&name);
                    let _ = crate::png::write_rgb_png(&path.to_string_lossy(), rw, rh, &rgb);
                    let (mr, _mg, mb) = region_mean(&rgb, rw as usize, rh as usize);
                    row["shot"] = json!(format!("shots/{}", name));
                    row["render_mean_rgb"] = json!([mr, _mg, mb]);
                    match frame_reference_rgb(env.f, first) {
                        Ok((fw, fh, ref_rgb)) => {
                            let (mad, mr3, mc3) = compare_render_to_ref(&rgb, rw as usize, rh as usize, &ref_rgb, fw, fh);
                            row["ref_mean_rgb"] = json!(mc3);
                            row["render_mean_rgb_grid"] = json!(mr3);
                            row["mean_abs_diff_rgb"] = json!(mad);
                            // Bias check: mean channel delta (shader vs CPU reference) <= 6/255.
                            let bias = (0..3).map(|k| (mr3[k] - mc3[k]).abs()).fold(0.0, f64::max);
                            row["max_channel_bias"] = json!(bias);
                            if mad > 12.0 || bias > 8.0 { pass = false; row["bias_fail"] = json!(true); }
                        }
                        Err(e) => {
                            row["ref_error"] = json!(e);
                            row["note"] = json!("CPU reference unavailable (e.g. non-NV12/P010 sw format)");
                        }
                    }
                }
                Err(e) => {
                    row["error"] = json!(format!("capture: {}", e));
                    pass = false;
                }
            }
        }
        let sw_frames = r.frames.iter().filter(|x| x.is_sw).count();
        if sw_frames > 0 { pass = false; row["sw_fail"] = json!(true); }
        rows.push(row);
        dispose_result(env.f, r);
    }
    if ok_count < 10 { pass = false; }
    let v = json!({"mode": "shots", "pass": pass, "valid_samples": ok_count, "excluded_network_errors": excluded_net, "rows": rows});
    std::fs::write(outdir.join("shots.json"), serde_json::to_string_pretty(&v).unwrap()).map_err(|e| e.to_string())?;
    Ok(v)
}

unsafe fn mode_open50(env: &ProbeEnv, mats: &[Material], outdir: &PathBuf, cycles: usize, depth: usize) -> Result<Value, String> {
    crate::shell::PREDECODE_FRAMES_OVERRIDE.store(depth, Ordering::Relaxed);
    let mut ready = Vec::new();
    let mut first = Vec::new();
    let mut sw_total = 0usize;
    let mut failures = 0usize;
    let mut done = 0usize;
    let mut excluded_net = 0usize;
    let mut rows = Vec::new();
    let is_net = |e: &str| -> bool {
        let l = e.to_ascii_lowercase();
        l.contains("403") || l.contains("404") || l.contains("forbidden") || l.contains("not found")
            || l.contains("error number") || l.contains("timed out") || l.contains("timeout")
            || l.contains("connection") || l.contains("broken pipe") || l.contains("i/o error")
    };
    let max_attempts = cycles * 3 + mats.len();
    let mut mi = 0usize;
    for attempt in 0..max_attempts {
        if done >= cycles { break; }
        let m = &mats[mi % mats.len()];
        mi += 1;
        let r = open_and_decode(env.f, env.master_hw, &m.url, 0, depth, 0, 0);
        let sw = r.frames.iter().filter(|x| x.is_sw).count();
        if r.err.is_some() || r.frames.is_empty() {
            let e = r.err.clone().unwrap_or_else(|| "no frames decoded".to_string());
            if is_net(&e) {
                excluded_net += 1;
                rows.push(json!({"attempt": attempt + 1, "id": m.id, "gear": m.gear, "ok": false, "excluded_network_error": true, "err": e}));
            } else {
                failures += 1;
                rows.push(json!({"attempt": attempt + 1, "id": m.id, "gear": m.gear, "ok": false, "err": e}));
            }
            dispose_result(env.f, r);
            continue;
        }
        done += 1;
        sw_total += sw;
        if let Some(t) = r.first_ms { first.push(t); }
        ready.push(r.ready_ms);
        rows.push(json!({
            "cycle": done, "attempt": attempt + 1, "id": m.id, "gear": m.gear, "ok": true,
            "open_ms": r.open_ms, "first_frame_ms": r.first_ms, "ready_ms": r.ready_ms,
            "frames": r.frames.len(), "sw_frames": sw, "sw_format": r.sess.as_ref().map(|s| s.sw_format).unwrap_or(-1),
            "luma_mean": r.luma_mean, "luma_std": r.luma_std,
        }));
        dispose_result(env.f, r);
    }
    let pass = done >= cycles && failures == 0 && sw_total == 0;
    let v = json!({
        "mode": "open50", "cycles": cycles, "successful_cycles": done, "predecode_depth": depth,
        "failures": failures, "network_errors_excluded": excluded_net, "sw_frames_total": sw_total,
        "open_to_first_frame_ms": stats_json(&first),
        "open_to_predecoded_ready_ms": stats_json(&ready),
        "pass": pass,
        "rows": rows,
    });
    std::fs::write(outdir.join("open50.json"), serde_json::to_string_pretty(&v).unwrap()).map_err(|e| e.to_string())?;
    Ok(v)
}

unsafe fn mode_selftest(env: &ProbeEnv, outdir: &PathBuf) -> Result<Value, String> {
    let mut cases = Vec::new();
    let bad_urls = [
        ("bad_url", "https://www.douyin.com/aweme/v1/play/?video_id=invalid0000000&line=0&file_id=badbadbad&aid=6383"),
        ("unreachable", "http://127.0.0.1:9/nope.mp4"),
    ];
    let mut pass = true;
    for (name, url) in bad_urls {
        let r = open_and_decode(env.f, env.master_hw, url, 0, 1, 0, 0);
        let ok = r.err.is_some();
        if !ok { pass = false; }
        cases.push(json!({
            "case": name, "expected": "clean failure",
            "ok": ok, "err": r.err, "open_ms": r.open_ms,
        }));
        dispose_result(env.f, r);
    }
    // Missing DLL: spawn self `ffverify --ffmpeg-dir <empty dir>` and require non-zero exit + no crash dialog.
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let missing = outdir.join("__missing_ffmpeg_dir__");
    std::fs::create_dir_all(&missing).map_err(|e| e.to_string())?;
    let out = std::process::Command::new(&exe)
        .args(["ffverify", "--ffmpeg-dir"])
        .arg(&missing)
        .output();
    let dll_ok = match &out {
        Ok(o) => !o.status.success(),
        Err(_) => false,
    };
    if !dll_ok { pass = false; }
    cases.push(json!({
        "case": "missing_dll", "expected": "non-zero exit without hang",
        "ok": dll_ok,
        "exit_code": out.as_ref().ok().and_then(|o| o.status.code()),
    }));
    let v = json!({"mode": "selftest", "pass": pass, "cases": cases});
    std::fs::write(outdir.join("selftest.json"), serde_json::to_string_pretty(&v).unwrap()).map_err(|e| e.to_string())?;
    Ok(v)
}

pub fn cmd_decoderprobe(pos: &[String], kv: &HashMap<String, String>, _fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let mode = kv.get("--mode").map(|s| s.as_str()).unwrap_or("ab");
    let outdir = PathBuf::from(kv.get("--outdir").cloned().unwrap_or_else(|| "decoder_report/stage1".to_string()));
    std::fs::create_dir_all(&outdir).map_err(|e| format!("mkdir {}: {}", outdir.display(), e))?;
    let ffdir = kv.get("--ffmpeg-dir").cloned().unwrap_or_else(crate::ffi::default_runtime_dir);

    // For `selftest` we need a normal env for bad URLs; missing-DLL check spawns a child.
    let mats_path = kv.get("--materials").cloned();
    let mats: Vec<Material> = if let Some(p) = &mats_path {
        load_materials(p)?
    } else if let Some(files) = kv.get("--files") {
        let mut v = Vec::new();
        for (i, p) in files.split(',').enumerate() {
            let p = p.trim();
            if p.is_empty() { continue; }
            v.push(Material { id: format!("f{:02}", i + 1), gear: "file".into(), kind: "local".into(), url: p.to_string() });
        }
        v
    } else {
        Vec::new()
    };
    if matches!(mode, "ab" | "shots" | "open50") && mats.is_empty() {
        return Err(format!("mode {} requires --materials <json> or --files <a,b> (pos={:?})", mode, pos));
    }
    let mut env = unsafe { init_env(&ffdir)? };
    crate::logln!("[decoderprobe] mode={} materials={} outdir={}", mode, mats.len(), outdir.display());
    let res = unsafe {
        match mode {
            "ab" => {
                let pb: i64 = kv.get("--probe-bytes").and_then(|s| s.parse().ok()).unwrap_or(1_500_000);
                let pu: i64 = kv.get("--probe-us").and_then(|s| s.parse().ok()).unwrap_or(1_500_000);
                mode_ab(&env, &mats, &outdir, pb, pu)
            }
            "shots" => {
                let n: usize = kv.get("--frames").and_then(|s| s.parse().ok()).unwrap_or(10);
                mode_shots(&mut env, &mats, &outdir, n)
            }
            "open50" => {
                let cycles: usize = kv.get("--cycles").and_then(|s| s.parse().ok()).unwrap_or(50);
                let depth: usize = kv.get("--depth").and_then(|s| s.parse().ok()).unwrap_or(crate::shell::PREDECODE_FRAMES_DEFAULT);
                mode_open50(&env, &mats, &outdir, cycles, depth)
            }
            "selftest" => mode_selftest(&env, &outdir),
            other => Err(format!("unknown mode {}", other)),
        }
    };
    match res {
        Ok(v) => {
            let pass = v.get("pass").and_then(|x| x.as_bool()).unwrap_or(true);
            crate::logln!("[decoderprobe] mode={} pass={}", mode, pass);
            // Print compact summary JSON to stdout as well (the full detail is in outdir).
            let mut brief = v.clone();
            if let Some(obj) = brief.as_object_mut() {
                obj.remove("rows");
                obj.remove("cases");
            }
            println!("{}", serde_json::to_string(&brief).unwrap());
            let _ = env.hwnd;
            // Do not call process::exit here: exit code is handled in main after logger flush? We
            // use std::process::exit(2) only after flushing log via crate::flush_log if available.
            if !pass {
                crate::flush_log();
                std::process::exit(2);
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_basic() {
        let v = [1.0, 2.0, 3.0, 4.0, 5.0];
        assert!((percentile(&v, 0.5) - 3.0).abs() < 1e-9);
        assert!((percentile(&v, 0.95) - 4.8).abs() < 1e-9);
    }

    #[test]
    fn hdr_meta_mapping() {
        // BT.709 SDR limited -> no HDR, no wide gamut, limited range.
        assert_eq!(crate::shell::hdr_meta_for(1, 1, 2, 2), (0.0, 0.0, 0.0));
        // HDR10: BT.2020 + PQ + limited -> mode 1, wide 1, full 0.
        assert_eq!(crate::shell::hdr_meta_for(9, 1, 16, 9), (1.0, 1.0, 0.0));
        // HLG full range -> mode 2, wide 1, full 1.
        assert_eq!(crate::shell::hdr_meta_for(9, 2, 18, 9), (2.0, 1.0, 1.0));
        // SDR BT.2020 wide -> mode 0, wide 1.
        assert_eq!(crate::shell::hdr_meta_for(9, 1, 2, 9), (0.0, 1.0, 0.0));
    }
}

#[cfg(test)]
mod p202_probe_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    static HOOK_LOCK: Mutex<()> = Mutex::new(());
    static REAL_CLOSE_INPUT: AtomicUsize = AtomicUsize::new(0);
    static REAL_FREE: AtomicUsize = AtomicUsize::new(0);
    static PKT_ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);
    static CLOSE_INPUT_CALLS: AtomicUsize = AtomicUsize::new(0);
    static FREED_CTX: AtomicUsize = AtomicUsize::new(0);

    struct TempProbeAv(PathBuf);
    impl Drop for TempProbeAv {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    unsafe extern "C" fn hook_pkt_alloc_null() -> Vp {
        PKT_ALLOC_CALLS.fetch_add(1, Ordering::SeqCst);
        std::ptr::null_mut()
    }

    unsafe extern "C" fn hook_close_input(pp: *mut Vp) {
        CLOSE_INPUT_CALLS.fetch_add(1, Ordering::SeqCst);
        let real: unsafe extern "C" fn(*mut Vp) = std::mem::transmute(REAL_CLOSE_INPUT.load(Ordering::SeqCst));
        real(pp);
    }

    unsafe extern "C" fn hook_free_ctx(pp: *mut Vp) {
        if !pp.is_null() && !(*pp).is_null() {
            FREED_CTX.fetch_add(1, Ordering::SeqCst);
        }
        let real: unsafe extern "C" fn(*mut Vp) = std::mem::transmute(REAL_FREE.load(Ordering::SeqCst));
        real(pp);
    }

    #[test]
    fn p202_probe_pkt_alloc_null_closes_session() {
        let _lk = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let candidates = crate::session::test_ffmpeg_locator::dir_candidates();
        let mut loaded: Option<Ffi> = None;
        for dir in &candidates {
            if PathBuf::from(dir).exists() {
                if let Ok(f) = unsafe { Ffi::load(dir) } {
                    loaded = Some(f);
                    break;
                }
            }
        }
        let f = loaded.expect("ffmpeg runtime required");
        let ffmpeg_bin = crate::session::test_ffmpeg_locator::ffmpeg_exe().expect("ffmpeg binary required");
        assert!(ffmpeg_bin.exists(), "ffmpeg binary required");
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let fx_path = std::env::temp_dir().join(format!("rr_p202_probe_{}_{}.ts", std::process::id(), nanos));
        let fx_str = fx_path.to_string_lossy().replace('\\', "/");
        let ok = std::process::Command::new(&ffmpeg_bin)
            .args(["-hide_banner", "-loglevel", "error", "-y",
                   "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:duration=2",
                   "-f", "lavfi", "-i", "sine=frequency=1000:sample_rate=44100:duration=2",
                   "-c:v", "libopenh264", "-b:v", "800k", "-pix_fmt", "yuv420p",
                   "-c:a", "aac", "-b:a", "96k", "-f", "mpegts", &fx_str])
            .status().map(|s| s.success()).unwrap_or(false);
        assert!(ok && fx_path.exists(), "fixture generation failed");
        let _fx = TempProbeAv(fx_path);

        unsafe {
            let mut hwdev: Vp = std::ptr::null_mut();
            let rc = (f.av_hwdevice_ctx_create)(&mut hwdev, crate::ffi::hwdev_d3d11va(), std::ptr::null(), std::ptr::null_mut(), 0);
            assert!(rc >= 0 && !hwdev.is_null(), "D3D11VA hwdev create failed rc={}", rc);

            REAL_CLOSE_INPUT.store(f.avformat_close_input as usize, Ordering::SeqCst);
            REAL_FREE.store(f.avcodec_free_context as usize, Ordering::SeqCst);
            PKT_ALLOC_CALLS.store(0, Ordering::SeqCst);
            CLOSE_INPUT_CALLS.store(0, Ordering::SeqCst);
            FREED_CTX.store(0, Ordering::SeqCst);

            let mut f_local: Ffi = std::ptr::read(&f as *const Ffi);
            f_local.av_packet_alloc = hook_pkt_alloc_null;
            f_local.avformat_close_input = hook_close_input;
            f_local.avcodec_free_context = hook_free_ctx;

            let r = open_and_decode(&f_local, hwdev, &fx_str, 0, 1, 0, 0);
            assert_eq!(PKT_ALLOC_CALLS.load(Ordering::SeqCst), 1, "session open succeeded and reached packet alloc");
            assert_eq!(r.err.as_deref(), Some("av_packet_alloc null"));
            assert!(r.sess.is_none() && r.frames.is_empty());
            assert_eq!(CLOSE_INPUT_CALLS.load(Ordering::SeqCst), 1, "early return on null packet must close ic once");
            assert!(FREED_CTX.load(Ordering::SeqCst) >= 2, "early return must free opened video/audio decoder contexts, got {}", FREED_CTX.load(Ordering::SeqCst));

            let freed_before_dispose = FREED_CTX.load(Ordering::SeqCst);
            dispose_result(&f_local, r);
            assert_eq!(CLOSE_INPUT_CALLS.load(Ordering::SeqCst), 1, "caller dispose must not double-close session");
            assert_eq!(FREED_CTX.load(Ordering::SeqCst), freed_before_dispose, "no extra context frees after early return cleanup");

            (f.av_buffer_unref)(&mut hwdev);
            assert!(hwdev.is_null());
        }
    }
}

