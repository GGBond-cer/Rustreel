#![recursion_limit = "512"]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Rustreel — native single-process Douyin player shell (Rust).
//!
//! Playback layer: official FFmpeg LGPL runtime (pinned BtbN build, runtime-loaded from
//! the exe directory) D3D11VA zero-copy decode -> D3D11 present, WASAPI shared-mode audio
//! (audio clock is the master clock), EOF/403 reconnect with resume-at-breakpoint,
//! pinned-version check, pause/seek/volume/fullscreen/resize.
mod anim;
mod audio;
mod cache;
mod diagnostic;
mod cas_selftest;
mod scaling_selftest;
mod fsr_selftest;
mod feed;
mod im_unread;
mod ffi;
mod guard;
mod imgcache;
mod interp;
mod live_pane;
mod loudness;
mod interp_policy;
mod interp_cache;
mod telemetry;
mod interp_pacing_selftest;
mod interp_jitter_selftest;
mod interp_video_selftest;
mod interp_gt_selftest;
mod interp_refresh_selftest;
mod interp_seq_selftest;
mod interp_selftest;
mod login;
mod live;
mod png;
mod prefs;
mod probe_p010;
mod decoder_probe;
mod qr;
mod render;
mod session;
mod shell;
mod text_edit;
mod ui;
mod updater;
mod weblogin;
mod websign;
mod write_queue;

use audio::AudioEngine;
use ffi::*;
use session::*;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, RECT};

const VS_CSO: &[u8] = include_bytes!("../shaders/nv12_vs.cso");
const PS_CSO: &[u8] = include_bytes!("../shaders/nv12_ps.cso");

extern "system" {
    fn LoadLibraryW(lpLibFileName: *const u16) -> Vp;
    fn GetProcAddress(hModule: Vp, lpProcName: *const u8) -> Vp;
}

fn dytrace_on() -> bool {
    std::env::var_os("DY_TRACE").is_some()
}

unsafe fn enable_1ms_timer() {
    let w: Vec<u16> = "winmm.dll\0".encode_utf16().collect();
    let h = LoadLibraryW(w.as_ptr());
    if !h.is_null() {
        let p = GetProcAddress(h, b"timeBeginPeriod\0".as_ptr());
        if !p.is_null() {
            let f: unsafe extern "system" fn(u32) -> u32 = std::mem::transmute(p);
            f(1);
        }
    }
}

pub(crate) unsafe fn enable_1ms_timer_pub() {
    enable_1ms_timer();
}

struct Args {
    pos: Vec<String>,
    kv: HashMap<String, String>,
    fl: HashSet<String>,
}

fn parse_args(args: &[String]) -> Args {
    let value_flags = [
        "--ffmpeg-dir",
        "--op",
        "--raw",
        "--full",
        "--conv",
        "--batch",
        "--short",
        "--conv-type",
        "--dir",
        "--anchor",
        "--limit",
        "--sort",
        "--cursor",
        "--con-type",
        "--include-role",
        "--exclude-role",
        "--cold",
        "--push-status",
        "--seconds",
        "--duration",
        "--size",
        "--out",
        "--log",
        "--x",
        "--y",
        "--extra-hw-frames",
        "--threads",
        "--title",
        "--volume",
        "--drift-out",
        "--reconnect-test-sec",
        "--stop-after",
        "--pages",
        "--start",
        "--open-dropdown",
        "--open-tab",
        "--live-post",
        "--live-get2",
        "--state",
        "--inject-403-at",
        "--ui-scale",
        "--reply-cid",
        "--frame-log",
        "--title-expanded",
        "--source",
        "--tag",
        "--sec",
        "--keyword",
        "--sw-format",
        "--frames",
        "--shot-frame",
        "--shot",
        "--timeout-ms",
        "--retries",
"--mode",
        "--materials",
        "--files",
        "--outdir",
        "--cycles",
        "--depth",
        "--probe-bytes",
        "--probe-us",
        "--aweme-id",
        "--post-sec",
        // D19 直播诊断子命令（livequal / danmakuprobe / followlist）
        "--room",
        "--secs",
        "--count",
        "--wanted",
        "--max",
        "--offset",
        // v1.0.72 rawprobe 通用签名探针
        "--get",
        "--live",
        "--post",
        "--post-plain",
        "--extra",
        "--body",
        "--referer",
        "--base",
        "--show",
    ];
    let mut pos = vec![];
    let mut kv = HashMap::new();
    let mut fl = HashSet::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a.starts_with("--") {
            if value_flags.contains(&a.as_str()) && i + 1 < args.len() {
                kv.insert(a.clone(), args[i + 1].clone());
                i += 2;
                continue;
            }
            fl.insert(a.clone());
            i += 1;
        } else {
            pos.push(a.clone());
            i += 1;
        }
    }
    Args { pos, kv, fl }
}


// ---------------------------------------------------------------- async log file (release GUI subsystem)
enum LogMsg {
    Line(String),
    Flush(Sender<()>),
}
static LOG_TX: OnceLock<Sender<LogMsg>> = OnceLock::new();
/// 最近日志的内存环形缓冲（诊断日志使用）：即使安装目录不可写导致日志文件缺失，
/// 也能拿到本次运行的最近日志；每行截断以控制内存。
static LOG_RING: OnceLock<std::sync::Mutex<VecDeque<String>>> = OnceLock::new();
const LOG_RING_CAP: usize = 800;
const LOG_RING_LINE_MAX: usize = 1000;

fn log_ring_push(s: &str) {
    let ring = LOG_RING.get_or_init(|| std::sync::Mutex::new(VecDeque::with_capacity(LOG_RING_CAP)));
    if let Ok(mut q) = ring.lock() {
        let line = if s.chars().count() > LOG_RING_LINE_MAX {
            s.chars().take(LOG_RING_LINE_MAX).collect::<String>()
        } else {
            s.to_string()
        };
        if q.len() >= LOG_RING_CAP {
            q.pop_front();
        }
        q.push_back(line);
    }
}

/// 取内存缓冲里的最近日志行（按时间顺序，最多 LOG_RING_CAP 行）。
pub fn recent_log_lines() -> Vec<String> {
    LOG_RING
        .get()
        .and_then(|m| m.lock().ok().map(|q| q.iter().cloned().collect()))
        .unwrap_or_default()
}

pub fn init_log_file() {
    let custom = std::env::var_os("DOUYIN_LOG_FILE").map(std::path::PathBuf::from);
    let path = custom.clone().or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("Rustreel.log")))
    });
    let mut file = None;
    if let Some(p) = path {
        if let Some(par) = p.parent() {
            let _ = std::fs::create_dir_all(par);
        }
        if custom.is_none() {
            // 兼容旧版日志名 douyin-rs.log：首次启动改名为 Rustreel.log 沿用内容，旧的轮转备份直接清掉。
            let legacy = p.with_file_name("douyin-rs.log");
            if !p.exists() && legacy.exists() {
                let _ = std::fs::rename(&legacy, &p);
            }
            let _ = std::fs::remove_file(p.with_file_name("douyin-rs.log.prev"));
        }
        let prev = p.with_extension("log.prev");
        if p.exists() {
            let _ = std::fs::remove_file(&prev);
            let _ = std::fs::rename(&p, &prev);
        }
        if let Ok(f) = std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(&p) {
            file = Some(f);
        }
    }
    let (tx, rx) = std::sync::mpsc::channel::<LogMsg>();
    let _ = LOG_TX.set(tx);
    let _ = std::thread::Builder::new().name("log-writer".into()).spawn(move || {
        use std::io::{BufWriter, Write as _};
        use std::sync::mpsc::RecvTimeoutError;
        let mut w = file.map(BufWriter::new);
        let mut pending = 0u32;
        loop {
            let msg = if pending > 0 {
                match rx.recv_timeout(std::time::Duration::from_millis(25)) {
                    Ok(m) => Some(m),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => {
                        if let Some(bw) = w.as_mut() {
                            let _ = bw.flush();
                        }
                        break;
                    }
                }
            } else {
                match rx.recv() {
                    Ok(m) => Some(m),
                    Err(_) => break,
                }
            };
            match msg {
                Some(LogMsg::Line(s)) => {
                    if let Some(bw) = w.as_mut() {
                        let _ = writeln!(bw, "{}", s);
                    }
                    let _ = writeln!(std::io::stderr(), "{}", s);
                    pending += 1;
                    if pending >= 32 {
                        if let Some(bw) = w.as_mut() {
                            let _ = bw.flush();
                        }
                        pending = 0;
                    }
                }
                Some(LogMsg::Flush(ack)) => {
                    if let Some(bw) = w.as_mut() {
                        let _ = bw.flush();
                    }
                    pending = 0;
                    let _ = ack.send(());
                }
                None => {
                    if let Some(bw) = w.as_mut() {
                        let _ = bw.flush();
                    }
                    pending = 0;
                }
            }
        }
    });
}

pub fn log_line(s: &str) {
    log_ring_push(s);
    if let Some(tx) = LOG_TX.get() {
        if tx.send(LogMsg::Line(s.to_string())).is_ok() {
            return;
        }
    }
    let _ = writeln!(std::io::stderr(), "{}", s);
}

pub fn flush_log() {
    if let Some(tx) = LOG_TX.get() {
        let (atx, arx) = std::sync::mpsc::channel::<()>();
        if tx.send(LogMsg::Flush(atx)).is_ok() {
            let _ = arx.recv_timeout(std::time::Duration::from_millis(800));
        }
    }
}

#[macro_export]
macro_rules! logln {
    ($($arg:tt)*) => {{
        let __s = format!($($arg)*);
        crate::log_line(&__s);
    }};
}

fn acquire_single_instance() -> bool {
    use windows::core::w;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
    };
    // 自动化测试钩子：允许测试实例与用户正在运行的实例并存（默认仍严格单实例）。
    if std::env::var_os("RUSTDY_NO_SINGLE_INSTANCE").is_some() {
        return true;
    }
    unsafe {
        // 红线：单实例 mutex 名称保持不变（否则新旧两份会同时运行）。
        match CreateMutexW(None, false, w!("Local\\Rust-DY_SingleInstance")) {
            Ok(h) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let _ = CloseHandle(h);
                    MessageBoxW(
                        None,
                        w!("Rustreel 已经在运行，可能最小化在后台或系统托盘中。\n\n请切换到已打开的窗口；为避免多个实例抢占前台和音频设备，本次启动已取消。"),
                        w!("Rustreel 单实例保护"),
                        MB_OK | MB_ICONINFORMATION | MB_TOPMOST | MB_SETFOREGROUND,
                    );
                    false
                } else {
                    // HANDLE 没有 Drop，离开作用域也不会调用 CloseHandle；
                    // 句柄会一直保留到进程退出，由系统自动关闭并释放互斥量。
                    let _ = h;
                    true
                }
            }
            Err(_) => true,
        }
    }
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if (argv.is_empty() || argv[0] == "shell") && !acquire_single_instance() {
        std::process::exit(0);
    }
    init_log_file();
    if argv.is_empty() {
        // Double-click / no arguments: launch the M2 shell directly.
        let res = shell::cmd_shell(&[], &HashMap::new(), &HashSet::new());
        if let Err(e) = res {
            crate::logln!("ERROR: {}", e);
            flush_log();
            std::process::exit(1);
        }
        flush_log();
        return;
    }
    let cmd = argv[0].as_str();
    let a = parse_args(&argv[1..]);
    let res = match cmd {
        "abi" | "ffverify" => cmd_ffverify(&a),
        "gpuprofiles" => cmd_gpuprofiles(&a),
        "probe" => cmd_probe(&a),
        "play" => cmd_play(&a),
        "p010probe" => probe_p010::cmd_p010probe(&a.pos, &a.kv, &a.fl),
        "decoderprobe" => decoder_probe::cmd_decoderprobe(&a.pos, &a.kv, &a.fl),
        "feed" => feed::cmd_feed(&a.pos, &a.kv, &a.fl),
        "comments" => feed::cmd_comments(&a.pos, &a.kv, &a.fl),
        "dmprobe" => feed::cmd_dmprobe(&a.pos, &a.kv, &a.fl),
        "feedsrc" => feed::cmd_feedsrc(&a.pos, &a.kv, &a.fl),
        "searchprobe" => feed::cmd_searchprobe(&a.pos, &a.kv, &a.fl),
        "liveprobe" => feed::cmd_liveprobe(&a.pos, &a.kv, &a.fl),
        "followlive" => feed::cmd_followlive(&a.pos, &a.kv, &a.fl),
            "followlistprobe" => feed::cmd_followlistprobe(&a.pos, &a.kv, &a.fl),
        "followlist" => feed::cmd_followlist(&a.pos, &a.kv, &a.fl),
        "livequal" => feed::cmd_livequal(&a.pos, &a.kv, &a.fl),
        "danmakuprobe" => feed::cmd_danmakuprobe(&a.pos, &a.kv, &a.fl),
        "hotsearch" => feed::cmd_hotsearch(&a.pos, &a.kv, &a.fl),
        "watchlaterprobe" => feed::cmd_watchlaterprobe(&a.pos, &a.kv, &a.fl),
        "userstat" => feed::cmd_userstat(&a.pos, &a.kv, &a.fl),
        "websignprobe" => feed::cmd_websignprobe(&a.pos, &a.kv, &a.fl),
        "rawprobe" => feed::cmd_rawprobe(&a.pos, &a.kv, &a.fl),
        "improbe" => feed::cmd_improbe(&a.pos, &a.kv, &a.fl),
        "shell" => shell::cmd_shell(&a.pos, &a.kv, &a.fl),
        "interp-selftest" => interp_selftest::run(),
        "interp-seq" => interp_seq_selftest::run(),
        "interp-pacing" => interp_pacing_selftest::run(),
        "interp-refresh" => interp_refresh_selftest::run(),
        "interp-jitter" => interp_jitter_selftest::run(),
        "interp-video" => interp_video_selftest::run(),
        "interp-gt" => interp_gt_selftest::run(),
        "cas-selftest" => cas_selftest::run(),
        "scaling-selftest" => scaling_selftest::run(),
        "fsr-selftest" => fsr_selftest::run(),
        "dropdown-geom" => ui::dropdown_geometry_selftest(),
        "caret-selftest" => ui::caret_selftest(),
        _ => Err(format!("unknown command {} (usage: Rustreel [shell|abi|probe|feed|play])", cmd)),
    };
    match res {
        Ok(()) => {}
        Err(e) => {
            crate::logln!("ERROR: {}", e);
            flush_log();
            std::process::exit(1);
        }
    }
    flush_log();
}

/// FFmpeg runtime directory: --ffmpeg-dir override, else the exe's own directory.
fn ffmpeg_dir(a: &Args) -> String {
    a.kv.get("--ffmpeg-dir").cloned().unwrap_or_else(ffi::default_runtime_dir)
}

fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let mut it = s.split(['x', 'X']);
    let w: u32 = it.next().and_then(|v| v.parse().ok()).ok_or("bad --size")?;
    let h: u32 = it.next().and_then(|v| v.parse().ok()).ok_or("bad --size")?;
    Ok((w, h))
}

// ---------------------------------------------------------------- ffverify
/// Version-pin + struct-layout selftest for the official FFmpeg runtime.
/// (Replaces the old fork ABI fingerprint guard; checks public version APIs and
/// known default field values through the transcribed official structs.)
fn cmd_ffverify(a: &Args) -> Result<(), String> {
    let dir = ffmpeg_dir(a);
    unsafe {
        let f = Ffi::load(&dir)?;
        let (report, failures) = ffi::layout_selftest(&f);
        println!("{}", report);
        if let Some(out) = a.kv.get("--out") {
            std::fs::write(out, &report).map_err(|e| e.to_string())?;
        }
        if failures.is_empty() {
            println!("FFMPEG LAYOUT OK");
        } else {
            crate::logln!("FFMPEG LAYOUT SELFTEST FAILED ({} problem(s)):", failures.len());
            for l in &failures {
                crate::logln!("  - {}", l);
            }
            std::process::exit(ffi::EXIT_FFMPEG_RUNTIME);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- gpuprofiles
/// FFmpeg 单后端开工前置：枚举本机 D3D11VA 硬件解码 profile（验收报告 GPU 能力节）。
/// 纯 D3D11 查询，不依赖任何 FFmpeg DLL。输出 JSON（--out 可写文件）。
fn cmd_gpuprofiles(a: &Args) -> Result<(), String> {
    use windows::core::GUID;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11VideoDevice, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
        D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10,
        D3D11_DECODER_PROFILE_MPEG2_VLD, D3D11_DECODER_PROFILE_VC1_VLD,
        D3D11_DECODER_PROFILE_VP9_VLD_10BIT_PROFILE2, D3D11_DECODER_PROFILE_VP9_VLD_PROFILE0,
        D3D11_SDK_VERSION,
    };
    let known: &[(GUID, &str)] = &[
        (D3D11_DECODER_PROFILE_MPEG2_VLD, "MPEG2_VLD"),
        (D3D11_DECODER_PROFILE_VC1_VLD, "VC1_VLD"),
        (D3D11_DECODER_PROFILE_H264_VLD_NOFGT, "H264_VLD_NOFGT"),
        (D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, "HEVC_VLD_MAIN"),
        (D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10, "HEVC_VLD_MAIN10"),
        (D3D11_DECODER_PROFILE_VP9_VLD_PROFILE0, "VP9_VLD_PROFILE0"),
        (D3D11_DECODER_PROFILE_VP9_VLD_10BIT_PROFILE2, "VP9_VLD_10BIT_PROFILE2"),
        (D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, "AV1_VLD_PROFILE0"),
    ];
    unsafe {
        let mut dev_opt: Option<ID3D11Device> = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE(std::ptr::null_mut()),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut dev_opt),
            None,
            None,
        )
        .map_err(|e| format!("D3D11CreateDevice(VIDEO): {}", e))?;
        let dev = dev_opt.ok_or("D3D11CreateDevice returned no device")?;
        let vd: ID3D11VideoDevice = windows::core::Interface::cast(&dev)
            .map_err(|e| format!("ID3D11VideoDevice cast: {}", e))?;
        let n = vd.GetVideoDecoderProfileCount();
        let mut rows: Vec<String> = Vec::new();
        for i in 0..n {
            let g = match vd.GetVideoDecoderProfile(i) {
                Ok(g) => g,
                Err(_) => continue,
            };
            let name = known
                .iter()
                .find(|(kg, _)| *kg == g)
                .map(|(_, nm)| nm.to_string())
                .unwrap_or_else(|| format!("{:?}", g));
            rows.push(format!(
                "{{\"index\":{},\"profile\":\"{}\",\"guid\":\"{:?}\"}}",
                i, name, g
            ));
        }
        let report = format!("{{\"count\":{},\"profiles\":[{}]}}", n, rows.join(","));
        println!("{}", report);
        if let Some(out) = a.kv.get("--out") {
            std::fs::write(out, &report).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- probe
/// Opens a stream and reports both stream metadata and the first decoded audio/video frame
/// fields, so the transcribed AVFrame layout can be checked against the stream's declared
/// values at runtime.
fn cmd_probe(a: &Args) -> Result<(), String> {
    let url = a.pos.get(0).ok_or("probe <url>")?;
    let threads: i32 = a.kv.get("--threads").and_then(|s| s.parse().ok()).unwrap_or(1);
    unsafe {
        let f = Ffi::load(&ffmpeg_dir(a))?;
        (f.avformat_network_init)();
        let s = Session::open(&f, url, true, 16, threads, None)?;
        let pkt = (f.av_packet_alloc)();
        let frame = (f.av_frame_alloc)();
        let aframe = (f.av_frame_alloc)();
        let mut got: Option<(i32, i32, i32, i32, i32, i32)> = None;
        let mut agot: Option<(i32, i32, i32, i32, i64)> = None; // nb_samples, format, sample_rate, channels, pts
        let mut av: Vec<String> = Vec::new();
        let mut tries = 0;
        'outer: loop {
            if tries > 800 {
                break;
            }
            let r = (f.av_read_frame)(s.ic, pkt);
            if r < 0 {
                break;
            }
            let si = crate::ffi::packet(pkt).stream_index;
            if si == s.vidx && got.is_none() {
                (f.avcodec_send_packet)(s.vctx, pkt);
                loop {
                    let gr = (f.avcodec_receive_frame)(s.vctx, frame);
                    if gr < 0 {
                        break;
                    }
                    got = Some((
                        crate::ffi::frame(frame).format,
                        crate::ffi::frame(frame).width,
                        crate::ffi::frame(frame).height,
                        crate::ffi::frame(frame).colorspace,
                        crate::ffi::frame(frame).color_range,
                        crate::ffi::frame(frame).color_trc,
                    ));
                    (f.av_frame_unref)(frame);
                    if agot.is_some() {
                        break 'outer;
                    }
                }
                tries += 1;
            } else if si == s.aidx && !s.actx.is_null() && av.len() < 4 {
                (f.avcodec_send_packet)(s.actx, pkt);
                loop {
                    let gr = (f.avcodec_receive_frame)(s.actx, aframe);
                    if gr < 0 {
                        break;
                    }
                    let arow = (
                        crate::ffi::frame(aframe).nb_samples,
                        crate::ffi::frame(aframe).format,
                        crate::ffi::frame(aframe).sample_rate,
                        crate::ffi::frame(aframe).ch_layout.nb_channels,
                        crate::ffi::frame(aframe).pts,
                    );
                    if av.len() < 4 {
                        av.push(format!(
                            "{{\"nb_samples\":{},\"format\":{},\"sample_rate\":{},\"channels\":{},\"pts\":{},\"nb_pos\":{}}}",
                            arow.0, arow.1, arow.2, arow.3, arow.4,
                            crate::ffi::frame(aframe).format
                        ));
                    }
                    if agot.is_none() {
                        agot = Some(arow);
                    }
                    (f.av_frame_unref)(aframe);
                    if got.is_some() && av.len() >= 4 {
                        break 'outer;
                    }
                }
                tries += 1;
            }
            (f.av_packet_unref)(pkt);
            if got.is_some() && av.len() >= 4 {
                break;
            }
        }
        let (pixfmt, fw, fh, cs, cr, trc) = got.unwrap_or((-1, 0, 0, 0, 0, 0));
        let (asamp, afmt, asrate, ach, apts) = agot.unwrap_or((-1, -1, -1, -1, i64::MIN));
        let (_, space, rng) = color_params(cs, cr, fh);
        let json = format!(
            "{{\"url\":\"{}\",\"vcodec\":\"{}\",\"acodec\":\"{}\",\"profile\":{},\"level\":{},\"width\":{},\"height\":{},\"bit_rate\":{},\"fps\":\"{}/{}\",\"time_base\":\"{}/{}\",\"duration_s\":{:.3},\"hw\":{},\"first_frame\":{{\"pix_fmt\":{},\"w\":{},\"h\":{},\"colorspace\":{},\"color_range\":{},\"color_trc\":{},\"space\":\"{}\",\"range\":\"{}\"}},\"audio_stream\":{{\"sample_rate\":{},\"channels\":{},\"time_base\":\"{}/{}\"}},\"first_audio_frame\":{{\"nb_samples\":{},\"format\":{},\"sample_rate\":{},\"channels\":{},\"pts\":{}}}}}",
            json_escape(url), s.vcodec_name, s.acodec_name, s.profile, s.level, s.width, s.height, s.bit_rate,
            s.fps_num, s.fps_den, s.tb_num, s.tb_den, s.duration_s, s.hw_active, pixfmt, fw, fh, cs, cr, trc, space, rng,
            s.a_sample_rate, s.a_channels, s.atb_num, s.atb_den, asamp, afmt, asrate, ach, apts
        );
        let json = json.replace("\"first_audio_frame\":{", &format!("\"audio_frames\":[{}],\"first_audio_frame\":{{", av.join(",")));
        println!("{}", json);
        if let Some(out) = a.kv.get("--out") {
            std::fs::write(out, &json).map_err(|e| e.to_string())?;
        }
        let mut p = pkt;
        (f.av_packet_free)(&mut p);
        let mut fr = frame;
        (f.av_frame_free)(&mut fr);
        let mut af = aframe;
        (f.av_frame_free)(&mut af);
        let mut ss = s;
        ss.close();
        Ok(())
    }
}

// ---------------------------------------------------------------- play

#[derive(Default)]
struct Stats {
    decoded: u64,
    presented: u64,
    sw_frames: u64,
    dropped_late: u64,
    dropped_skip: u64,
    audio_frames: u64,
    audio_pushed_frames: u64,
    errs: u64,
    reanchors: u64,
    reconnects: u64,
    audio_restarts: u64,
    seeks: u64,
    pauses: u64,
    loops: u64,
    resizes: u64,
    volume_changes: u64,
    fullscreen_toggles: u64,
    first_pts: f64,
    last_pts: f64,
    w: i32,
    h: i32,
    pixfmt_first: i32,
    cs_first: i32,
    cr_first: i32,
    trc_first: i32,
    space: String,
    range: String,
    elapsed: f64,
    draw_err_first: String,
    drift_av_max_ms: f64,
    drift_av_last_ms: f64,
    drift_wall_max_ms: f64,
    drift_wall_last_ms: f64,
    drift_samples: u64,
    audio_diag_first: String,
    reconnect_log: Vec<String>,
    seek_log: Vec<String>,
    dropped_late_since_reconnect: u64,
    drift_av_max_since_reconnect_ms: f64,
}

/// 重连后音频环开工前的最小预缓冲（ms）：新连接的音频包比同内容的视频包早到 L_a≈240–350ms
/// （实测 av_diff ≈ 总余量 − L_a），缓冲余量必须 > L_a 视频才能按点送达。新连接从直播边缘
/// 续上时几乎没有冷启动那种 CDN 突发，200ms 只能覆盖有余量的连接（rb_t2 环掉到 76–154ms
/// 时仍有 1 次 late）；450ms 留出 ~100ms 以上安全边际。等待/重缓冲期间只丢弃早于音频环首块
/// 锚点的视频帧（首块及之后保留进队列、队列上限放宽到 40 帧），音频仍严格按环首块 PTS 锚定，
/// A/V 内容对齐；起播后若帧晚到逼近 100ms 丢帧线，主循环请求音频冻结主时钟再攒到门限重锚定。
const RECONNECT_AUDIO_PREBUFFER_MS: i64 = 450;
/// 预缓冲等待上限（ms）：新连接持续没有足够数据时放弃等待、恢复入队，避免一直黑屏。
const RECONNECT_PREBUFFER_MAX_WAIT_MS: u64 = 4000;
/// 重连后的 late-drop 宽限窗口（ms）：窗口内对「晚到但不超过 500ms」的帧先送显，不丢。
const RECONNECT_GRACE_MS: u64 = 2000;
const RECONNECT_GRACE_MAX_LATE_US: i64 = 500_000;

fn stats_json(s: &Stats, extra: &str) -> String {
    format!(
        "{{\"decoded\":{},\"presented\":{},\"sw_frames\":{},\"dropped_late\":{},\"dropped_skip\":{},\"audio_frames\":{},\"audio_pushed_frames\":{},\"errs\":{},\"reanchors\":{},\"reconnects\":{},\"audio_restarts\":{},\"seeks\":{},\"pauses\":{},\"loops\":{},\"resizes\":{},\"volume_changes\":{},\"fullscreen_toggles\":{},\"first_pts\":{:.3},\"last_pts\":{:.3},\"w\":{},\"h\":{},\"pixfmt_first\":{},\"colorspace_first\":{},\"color_range_first\":{},\"color_trc_first\":{},\"space\":\"{}\",\"range\":\"{}\",\"elapsed\":{:.2},\"draw_err_first\":\"{}\",\"drift_av_max_ms\":{:.2},\"drift_av_last_ms\":{:.2},\"drift_wall_max_ms\":{:.2},\"drift_wall_last_ms\":{:.2},\"drift_samples\":{},\"dropped_late_since_reconnect\":{},\"drift_av_max_since_reconnect_ms\":{:.2},\"audio_diag_first\":\"{}\",\"reconnect_log\":[{}],\"seek_log\":[{}]{}}}",
        s.decoded, s.presented, s.sw_frames, s.dropped_late, s.dropped_skip, s.audio_frames, s.audio_pushed_frames, s.errs, s.reanchors,
        s.reconnects, s.audio_restarts, s.seeks, s.pauses, s.loops, s.resizes, s.volume_changes, s.fullscreen_toggles, s.first_pts, s.last_pts, s.w, s.h,
        s.pixfmt_first, s.cs_first, s.cr_first, s.trc_first, s.space, s.range, s.elapsed, json_escape(&s.draw_err_first),
        s.drift_av_max_ms, s.drift_av_last_ms, s.drift_wall_max_ms, s.drift_wall_last_ms, s.drift_samples,
        s.dropped_late_since_reconnect, s.drift_av_max_since_reconnect_ms,
        json_escape(&s.audio_diag_first),
        s.reconnect_log.join(","),
        s.seek_log.join(","),
        if extra.is_empty() { String::new() } else { format!(",{}", extra) }
    )
}

struct PlayOpts {
    duration: Option<f64>,
    loop_: bool,
    timeout: f64,
    hw: bool,
    extra_hw_frames: i32,
    threads: i32,
    title: String,
    cw: i32,
    ch: i32,
    headless: bool,
    audio: bool,
    volume: f32,
    reconnect_test_sec: Option<f64>,
    drift_out: Option<String>,
}

/// Convert one decoded audio AVFrame to interleaved stereo f32 (appended to `out`).
/// Returns (samples_per_channel, format, sample_rate, channels).
unsafe fn audio_frame_to_stereo(frame: Vp, out: &mut Vec<f32>) -> (usize, i32, i32, i32) {
    let ns = crate::ffi::frame(frame).nb_samples.max(0) as usize;
    let fmt = crate::ffi::frame(frame).format;
    let sr = crate::ffi::frame(frame).sample_rate;
    let ch = crate::ffi::frame(frame).ch_layout.nb_channels.max(1) as usize;
    let ext = crate::ffi::frame(frame).extended_data as Vp;
    let _data_arr = frame as *const u8; // AVFrame.data[0..8]
    let base: *const u8 = if !ext.is_null() { ext as *const u8 } else { frame as *const u8 };
    if ns == 0 || ns > 1_000_000 {
        return (0, fmt, sr, ch as i32);
    }
    macro_rules! planar {
        ($t:ty, $conv:expr) => {{
            let pp = base as *const *const $t;
            let p0 = *pp;
            let p1 = if ch >= 2 { *pp.add(1) } else { p0 };
            let c: fn($t) -> f32 = $conv;
            for i in 0..ns {
                let l = c(*p0.add(i));
                let r = if ch >= 2 { c(*p1.add(i)) } else { l };
                out.push(l);
                out.push(r);
            }
        }};
    }
    macro_rules! interleaved {
        ($t:ty, $conv:expr) => {{
            let p = base as *const $t;
            let c: fn($t) -> f32 = $conv;
            for i in 0..ns {
                let l = c(*p.add(i * ch));
                let r = if ch >= 2 { c(*p.add(i * ch + 1)) } else { l };
                out.push(l);
                out.push(r);
            }
        }};
    }
    match fmt {
        8 => planar!(f32, |v| v),                                              // FLTP
        3 => interleaved!(f32, |v| v),                                        // FLT
        6 => planar!(i16, |v| v as f32 / 32768.0),                            // S16P
        1 => interleaved!(i16, |v| v as f32 / 32768.0),                       // S16
        7 => planar!(i32, |v| v as f32 / 2147483648.0),                       // S32P
        2 => interleaved!(i32, |v| v as f32 / 2147483648.0),                  // S32
        5 => planar!(u8, |v| (v as f32 - 128.0) / 128.0),                     // U8P
        0 => interleaved!(u8, |v| (v as f32 - 128.0) / 128.0),                // U8
        9 => planar!(f64, |v| v as f32),                                      // DBLP
        4 => interleaved!(f64, |v| v as f32),                                 // DBL
        _ => {}
    }
    (ns, fmt, sr, ch as i32)
}

/// One decoded D3D11 video frame waiting for its presentation time.
struct QFrame {
    frm: Vp,
    pts_us: i64,
    fmt: i32,
    fw: i32,
    fh: i32,
    cs: i32,
    cr: i32,
}

struct Player<'a> {
    f: &'a Ffi,
    url: String,
    opts: &'a PlayOpts,
    s: Session,
    master_hw: Vp, // AVBufferRef* (owned) to the D3D11VA device, kept across reconnects
    hwnd: HWND,
    rend: Option<render::Renderer>,
    audio: Option<AudioEngine>,
    pkt: Vp,
    frame: Vp,
    aframe: Vp,
    // decoded video frames awaiting their presentation time (pts-ordered)
    vq: VecDeque<QFrame>,
    st: Stats,
    pcm: Vec<f32>,
    paused: bool,
    volume: f32,
    fullscreen: bool,
    fs_saved: RECT,
    pending_seek: Option<f64>,
    quit: bool,
    // frame drop gates (media us): drop decoded frames with pts < value
    drop_v_before_us: Option<i64>,
    drop_a_before_us: Option<i64>,
    // wall clock fallback pacing
    wc_base: Option<Instant>,
    wc_pts0: i64,
    // drift
    drift_f: Option<std::fs::File>,
    drift_t0: Option<(Instant, i64)>, // (instant of first presented frame, its pts us)
    last_drift_t: Option<Instant>,
    // reconnect-test hook
    sim_fired: bool,
    // last values
    last_presented_pts_us: Option<i64>,
    t_start: Instant,
    debug_trace: bool,
    trace_last: Option<Instant>,
    last_master: Option<(i64, Instant)>, // (media us, when it last changed) for the audio watchdog
    reconnect_grace_until: Option<Instant>,
    // 重连预缓冲等待中：丢弃到达的视频帧让读包门保持打开，直到音频环攒够预缓冲并锚定。
    reconnect_prebuffer_wait: bool,
    reconnect_prebuffer_until: Option<Instant>,
    // 上一次看到的音频主时钟（用于检测重缓冲重新锚定时的前跳）。
    master_prev: Option<i64>,
    // 上一轮是否观察到引擎在重缓冲（只有重缓冲结束后才检查主时钟前跳）。
    audio_was_rebuffering: bool,
}

impl<'a> Player<'a> {
    unsafe fn process_keys(&mut self) {
        for k in render::drain_keys() {
            match k.vk {
                render::VK_SPACE => {
                    self.paused = !self.paused;
                    if let Some(a) = &self.audio {
                        a.set_paused(self.paused);
                    }
                    self.st.pauses += 1;
                    crate::logln!("[ctl] {}", if self.paused { "paused" } else { "resumed" });
                }
                render::VK_LEFT => {
                    let cur = self.last_presented_pts_us.unwrap_or(0) as f64 / 1e6;
                    self.pending_seek = Some((cur - 5.0).max(0.0));
                }
                render::VK_RIGHT => {
                    let cur = self.last_presented_pts_us.unwrap_or(0) as f64 / 1e6;
                    self.pending_seek = Some(cur + 5.0);
                }
                render::VK_UP => {
                    self.volume = (self.volume + 0.05).min(1.25);
                    if let Some(a) = &self.audio {
                        a.set_volume(self.volume);
                    }
                    self.st.volume_changes += 1;
                    crate::logln!("[ctl] volume {:.0}%", self.volume * 100.0);
                }
                render::VK_DOWN => {
                    self.volume = (self.volume - 0.05).max(0.0);
                    if let Some(a) = &self.audio {
                        a.set_volume(self.volume);
                    }
                    self.st.volume_changes += 1;
                    crate::logln!("[ctl] volume {:.0}%", self.volume * 100.0);
                }
                render::VK_F | render::VK_F11 => {
                    if self.hwnd.0 != std::ptr::null_mut() {
                        render::toggle_fullscreen(self.hwnd, &mut self.fullscreen, &mut self.fs_saved);
                        self.st.fullscreen_toggles += 1;
                        crate::logln!("[ctl] fullscreen={}", self.fullscreen);
                    }
                }
                render::VK_ESCAPE => {
                    if self.fullscreen && self.hwnd.0 != std::ptr::null_mut() {
                        render::toggle_fullscreen(self.hwnd, &mut self.fullscreen, &mut self.fs_saved);
                        self.st.fullscreen_toggles += 1;
                        crate::logln!("[ctl] fullscreen=false");
                    }
                }
                _ => {}
            }
        }
    }

    unsafe fn do_seek(&mut self, target_s: f64) {
        let dur = self.s.duration_s;
        let t = if dur > 0.0 { target_s.clamp(0.0, (dur - 0.3).max(0.0)) } else { target_s.max(0.0) };
        let tb = self.s.tb();
        let units = (t / tb) as i64;
        let r = (self.f.av_seek_frame)(self.s.ic, self.s.vidx, units, 1);
        (self.f.avcodec_flush_buffers)(self.s.vctx);
        if !self.s.actx.is_null() {
            (self.f.avcodec_flush_buffers)(self.s.actx);
        }
        if let Some(a) = &self.audio {
            a.reset();
        }
        let tu = (t * 1e6) as i64;
        self.drop_v_before_us = Some(tu);
        self.drop_a_before_us = Some(tu);
        self.wc_base = None;
        self.drift_t0 = None;
        self.last_drift_t = None;
        self.st.seeks += 1;
        let line = format!(
            "{{\"t\":{:.2},\"ev\":\"seek\",\"to_s\":{:.2},\"rc\":{},\"ok\":{}}}",
            self.t_start.elapsed().as_secs_f64(),
            t,
            r,
            r >= 0
        );
        crate::logln!("[ctl] {}", line);
        self.st.seek_log.push(line);
    }

    /// Re-open the network session (same URL) keeping the D3D11 device, then seek back to the
    /// last presented position. Used on early EOF and read errors (403 etc.).
    unsafe fn reconnect(&mut self, reason: &str) -> Result<(), String> {
        self.st.reconnects += 1;
        let resume_us = self.last_presented_pts_us.unwrap_or(0);
        let t_ev = self.t_start.elapsed().as_secs_f64();
        crate::logln!("[reconnect] reason={} at_s={:.2} resume_us={}", reason, t_ev, resume_us);
        self.s.close();
        let mut last_err = String::new();
        let mut ns_opt: Option<Session> = None;
        for attempt in 0..8 {
            match Session::open(self.f, &self.url, self.opts.hw, self.opts.extra_hw_frames, self.opts.threads, Some(self.master_hw)) {
                Ok(ns) => {
                    ns_opt = Some(ns);
                    break;
                }
                Err(e) => {
                    last_err = e;
                    crate::logln!("[reconnect] reopen attempt {} failed: {}", attempt, last_err);
                    std::thread::sleep(Duration::from_millis(800));
                }
            }
        }
        let ns = match ns_opt {
            Some(n) => n,
            None => {
                let line = format!(
                    "{{\"t\":{:.2},\"ev\":\"reconnect\",\"reason\":\"{}\",\"ok\":false,\"err\":\"{}\"}}",
                    t_ev, json_escape(reason), json_escape(&last_err)
                );
                self.st.reconnect_log.push(line);
                return Err(format!("reconnect failed: {}", last_err));
            }
        };
        self.s = ns;
        let tb = self.s.tb();
        let target_units = (resume_us as f64 / 1e6 / tb) as i64;
        let r = (self.f.av_seek_frame)(self.s.ic, self.s.vidx, target_units, 1);
        (self.f.avcodec_flush_buffers)(self.s.vctx);
        if !self.s.actx.is_null() {
            (self.f.avcodec_flush_buffers)(self.s.actx);
        }
        if let Some(a) = &self.audio {
            // 重连：音频环清空 + 起播前先攒够预缓冲（见 RECONNECT_AUDIO_PREBUFFER_MS），
            // 让新连接先攒出和冷启动一样的 ~190ms 余量，视频帧不再一到达就 late。
            a.reset_with_prebuffer_ms(RECONNECT_AUDIO_PREBUFFER_MS);
        }
        // 直播 FLV 不支持 seek（seek_rc=-40）：新流从实时边缘开始，旧 resume 位置不能再当丢帧门槛。
        if r >= 0 {
            self.drop_v_before_us = Some(resume_us + 1);
            self.drop_a_before_us = Some(resume_us + 1);
        } else {
            self.drop_v_before_us = None;
            self.drop_a_before_us = None;
        }
        self.wc_base = None;
        self.last_drift_t = None;
        self.reconnect_grace_until = Some(Instant::now() + Duration::from_millis(RECONNECT_GRACE_MS));
        self.master_prev = None;
        self.audio_was_rebuffering = false;
        if self.audio.is_some() {
            self.reconnect_prebuffer_wait = true;
            self.reconnect_prebuffer_until = Some(Instant::now() + Duration::from_millis(RECONNECT_PREBUFFER_MAX_WAIT_MS));
        }
        self.st.dropped_late_since_reconnect = 0;
        self.st.drift_av_max_since_reconnect_ms = 0.0;
        let line = format!(
            "{{\"t\":{:.2},\"ev\":\"reconnect\",\"reason\":\"{}\",\"ok\":true,\"resume_s\":{:.3},\"seek_rc\":{},\"duration_s\":{:.1},\"vcodec\":\"{}\",\"prebuffer_ms\":{},\"grace_ms\":{}}}",
            t_ev, json_escape(reason), resume_us as f64 / 1e6, r, self.s.duration_s, self.s.vcodec_name,
            RECONNECT_AUDIO_PREBUFFER_MS, RECONNECT_GRACE_MS
        );
        self.st.reconnect_log.push(line);
        Ok(())
    }

/// Present one queued frame now (draw + stats + drift + test hook).
    unsafe fn present_frame(&mut self, qf: QFrame) -> Result<(), String> {
        let QFrame { frm, pts_us, fmt, fw, fh, cs, cr } = qf;
        let ts = pts_us as f64 / 1e6;
        if fmt == crate::ffi::pix_d3d11() {
            let data0 = crate::ffi::frame(frm).data[0] as Vp;
            let slice = crate::ffi::frame(frm).data[1] as usize as i64 as u32;
            let (params, space, rng) = color_params(cs, cr, fh);
            if self.st.space.is_empty() {
                self.st.space = space.to_string();
                self.st.range = rng.to_string();
            }
            if let Some(rr) = self.rend.as_mut() {
                if render::RESIZED.swap(false, Ordering::AcqRel) {
                    let (w, h) = render::client_size(self.hwnd);
                    rr.resize(w, h);
                    self.st.resizes += 1;
                }
                match rr.draw_nv12(data0, slice, fw, fh, self.s.tex_w, self.s.tex_h, &params) {
                    Ok(_) => {
                        self.st.presented += 1;
                    }
                    Err(e) => {
                        if self.st.draw_err_first.is_empty() {
                            self.st.draw_err_first = e.clone();
                        }
                        self.st.errs += 1;
                        if self.st.errs < 10 {
                            crate::logln!("[play] draw: {}", e);
                        }
                    }
                }
            } else {
                self.st.presented += 1;
            }
            self.st.last_pts = ts;
            self.last_presented_pts_us = Some(pts_us);
            let master = self.audio.as_ref().and_then(|a| a.master_us());
            self.record_drift(pts_us, master);
            if let Some(t) = self.opts.reconnect_test_sec {
                // 测试钩子按墙钟计时（重连一次）：直播 PTS 是开播以来的秒数，按 PTS 比较会在首帧就触发。
                if !self.sim_fired && self.t_start.elapsed().as_secs_f64() >= t {
                    self.sim_fired = true;
                    (self.f.av_frame_unref)(frm);
                    let mut p = frm;
                    (self.f.av_frame_free)(&mut p);
                    self.reconnect("simulated_eof(test hook)")?;
                    self.drop_queue();
                    return Ok(());
                }
            }
        } else {
            self.st.sw_frames += 1;
        }
        (self.f.av_frame_unref)(frm);
        let mut p = frm;
        (self.f.av_frame_free)(&mut p);
        Ok(())
    }

    /// Take one decoded video frame: apply the drop gate, then queue it for presentation.
    /// Returns true when the frame was moved into the queue (caller must supply a fresh AVFrame).
    unsafe fn take_decoded_video_frame(&mut self, frm: Vp) -> Result<bool, String> {
        self.st.decoded += 1;
        let fmt = crate::ffi::frame(frm).format;
        let fw = crate::ffi::frame(frm).width;
        let fh = crate::ffi::frame(frm).height;
        let cs = crate::ffi::frame(frm).colorspace;
        let cr = crate::ffi::frame(frm).color_range;
        if self.st.decoded == 1 {
            self.st.pixfmt_first = fmt;
            self.st.cs_first = cs;
            self.st.cr_first = cr;
            self.st.trc_first = crate::ffi::frame(frm).color_trc;
            self.st.w = fw;
            self.st.h = fh;
        }
        let mut pts = crate::ffi::frame(frm).best_effort_timestamp;
        if pts == i64::MIN {
            pts = crate::ffi::frame(frm).pts;
        }
        if pts == i64::MIN {
            (self.f.av_frame_unref)(frm);
            return Ok(false);
        }
        let tb = self.s.tb();
        let ts = pts as f64 * tb;
        let pts_us = (ts * 1e6) as i64;
        if self.st.first_pts == 0.0 {
            self.st.first_pts = ts;
        }
        // drop gate (seek / reconnect catch-up)
        if let Some(du) = self.drop_v_before_us {
            if pts_us < du {
                self.st.dropped_skip += 1;
                (self.f.av_frame_unref)(frm);
                return Ok(false);
            }
            self.drop_v_before_us = None;
        }
        let audio_rebuffering = self.audio.as_ref().map(|a| a.is_rebuffering()).unwrap_or(false);
        if self.reconnect_prebuffer_wait || audio_rebuffering {
            // 重连预缓冲/环亏空重缓冲：只丢弃早于音频环首块（即将锚定的起点）的画面；首块及之后
            // 的画面保留进队列（读包门对此场景放宽队列上限），重新锚定后即可无缝接着播。
            // 若整段全丢，重锚后视频队列断档，几帧后又会滑过 late 线再次触发重缓冲（风暴）。
            let keep = match self.audio.as_ref().and_then(|a| a.head_pts_us()) {
                Some(h) => pts_us >= h,
                None => false,
            };
            // 队列上限 16 帧（硬件帧池有限，攒太多会耗尽 surface pool）：超出的较新帧按 skip
            // 丢弃，读包不停（音频环继续攒），锚点后先播队列里这 16 帧，再无缝接上实时边缘。
            if !keep || self.vq.len() >= 16 {
                self.st.dropped_skip += 1;
                (self.f.av_frame_unref)(frm);
                return Ok(false);
            }
        }
        self.vq.push_back(QFrame { frm, pts_us, fmt, fw, fh, cs, cr });
        Ok(true)
    }

    /// Sample A/V sync once per second: av = video_pts - audio_master; wall = pts progress vs wall clock.
    unsafe fn record_drift(&mut self, pts_us: i64, master: Option<i64>) {
        let now = Instant::now();
        if self.drift_t0.is_none() {
            // warm-up: wait until the audio master is anchored and startup transients are over
            if master.is_none() || self.t_start.elapsed() < Duration::from_secs(1) {
                return;
            }
            self.drift_t0 = Some((now, pts_us));
            self.last_drift_t = Some(now);
        }
        if let Some(t) = self.last_drift_t {
            if now.duration_since(t) < Duration::from_secs(1) {
                return;
            }
        }
        self.last_drift_t = Some(now);
        let (t0, p0) = self.drift_t0.unwrap();
        let el = now.duration_since(t0).as_secs_f64();
        let av_diff_ms = master.map(|m| (pts_us - m) as f64 / 1000.0);
        let wall_diff_ms = (pts_us - p0) as f64 / 1000.0 - el * 1000.0;
        self.st.drift_samples += 1;
        if let Some(v) = av_diff_ms {
            let a = v.abs();
            if a > self.st.drift_av_max_ms {
                self.st.drift_av_max_ms = a;
            }
            if a > self.st.drift_av_max_since_reconnect_ms {
                self.st.drift_av_max_since_reconnect_ms = a;
            }
            self.st.drift_av_last_ms = v;
        }
        let wa = wall_diff_ms.abs();
        if wa > self.st.drift_wall_max_ms {
            self.st.drift_wall_max_ms = wa;
        }
        self.st.drift_wall_last_ms = wall_diff_ms;
        if let Some(f) = self.drift_f.as_mut() {
            let (ring, under) = match &self.audio {
                Some(a) => (a.ring_ms(), a.shared.underruns.load(Ordering::Relaxed)),
                None => (0.0, 0),
            };
            let m_s = master.map(|m| format!("{:.3}", m as f64 / 1e6)).unwrap_or_default();
            let av_s = av_diff_ms.map(|v| format!("{:.2}", v)).unwrap_or_else(|| "nan".to_string());
            let _ = writeln!(f, "{:.3},{:.3},{},{},{:.2},{:.1},{}", el, pts_us as f64 / 1e6, m_s, av_s, wall_diff_ms, ring, under);
        }
    }

    unsafe fn handle_audio_frame(&mut self, frame: Vp) {
        self.st.audio_frames += 1;
        let mut pts = crate::ffi::frame(frame).pts;
        if pts == i64::MIN {
            pts = crate::ffi::frame(frame).best_effort_timestamp;
        }
        let tb_a = self.s.atb();
        let pts_us = if pts == i64::MIN { None } else { Some((pts as f64 * tb_a * 1e6) as i64) };
        if let (Some(du), Some(p)) = (self.drop_a_before_us, pts_us) {
            if p < du {
                self.st.dropped_skip += 1;
                (self.f.av_frame_unref)(frame);
                return;
            }
            self.drop_a_before_us = None;
        } else if self.drop_a_before_us.is_some() && pts_us.is_none() {
            (self.f.av_frame_unref)(frame);
            return;
        }
        self.pcm.clear();
        let (ns, fmt, sr, ch) = audio_frame_to_stereo(frame, &mut self.pcm);
        if self.st.audio_diag_first.is_empty() {
            self.st.audio_diag_first = format!(
                "nb_samples={} fmt={} sample_rate={} channels={} stream_rate={} pts_us={:?}",
                ns, fmt, sr, ch, self.s.a_sample_rate, pts_us
            );
        }
        if ns > 0 {
            self.st.audio_pushed_frames += ns as u64;
            if let Some(a) = &self.audio {
                let start_us = pts_us.unwrap_or_else(|| self.last_presented_pts_us.unwrap_or(0));
                a.push(&self.pcm, start_us);
            }
        }
        (self.f.av_frame_unref)(frame);
    }

    /// Recreate the WASAPI engine after a stall/device loss. The new engine anchors its clock on the
/// next audio block pushed by the decoder; until then the presenter falls back to wall pacing.
    unsafe fn restart_audio(&mut self, why: &str) {
        self.st.audio_restarts += 1;
        self.reconnect_prebuffer_wait = false;
        self.audio_was_rebuffering = false;
        self.master_prev = None;
        crate::logln!("[audio] restart #{}: {}", self.st.audio_restarts, why);
        if let Some(mut a) = self.audio.take() {
            a.stop();
        }
        self.last_master = None;
        self.wc_base = None;
        let rate = self.s.a_sample_rate;
        if self.opts.audio && rate > 0 {
            match AudioEngine::start(rate as u32) {
                Ok(e) => {
                    e.set_volume(self.volume);
                    e.set_paused(self.paused);
                    self.audio = Some(e);
                    crate::logln!("[audio] restarted ok (rate={})", rate);
                }
                Err(e) => {
                    crate::logln!("[audio] restart failed: {} (falling back to wall clock)", e);
                }
            }
        }
    }

    unsafe fn drop_queue(&mut self) {
        while let Some(qf) = self.vq.pop_front() {
            (self.f.av_frame_unref)(qf.frm);
            let mut p = qf.frm;
            (self.f.av_frame_free)(&mut p);
        }
    }

    unsafe fn run(&mut self) -> Result<(), String> {
        let mut eof_time: Option<Instant> = None;
        let mut none_since: Option<Instant> = None;
        loop {
            // ---- window / control housekeeping ----
            if !render::pump() {
                crate::logln!("[run] break: WM_QUIT");
                break;
            }
            if self.quit {
                crate::logln!("[run] break: quit flag");
                break;
            }
            if self.rend.is_some() && render::RESIZED.swap(false, Ordering::AcqRel) {
                let (w, h) = render::client_size(self.hwnd);
                if let Some(rr) = self.rend.as_mut() {
                    rr.resize(w, h);
                }
                self.st.resizes += 1;
            }
            self.process_keys();
            if let Some(t) = self.pending_seek.take() {
                self.do_seek(t);
                self.drop_queue();
                eof_time = None;
            }
            let el = self.t_start.elapsed().as_secs_f64();
            if let Some(d) = self.opts.duration {
                if el > d {
                    crate::logln!("[run] break: duration {:.2} > {}", el, d);
                    break;
                }
            }
            if el > self.opts.timeout {
                crate::logln!("[run] break: timeout {:.2}", el);
                break;
            }
            if self.debug_trace
                && self.trace_last.map(|t| t.elapsed() >= Duration::from_millis(500)).unwrap_or(true)
            {
                self.trace_last = Some(Instant::now());
                if let Some(a) = &self.audio {
                    crate::logln!(
                        "[trace] t={:.2} dec={} pres={} drop={} q={} audio_frames={} pushed={} master={:?} ring={:.0}ms pad={:.0}ms written={} under={}",
                        el,
                        self.st.decoded,
                        self.st.presented,
                        self.st.dropped_late + self.st.dropped_skip,
                        self.vq.len(),
                        self.st.audio_frames,
                        self.st.audio_pushed_frames,
                        a.master_us().map(|m| m as f64 / 1e6),
                        a.ring_ms(),
                        a.pad_ms(),
                        a.shared.frames_written.load(Ordering::Relaxed),
                        a.shared.underruns.load(Ordering::Relaxed)
                    );
                } else {
                    crate::logln!(
                        "[trace] t={:.2} dec={} pres={} q={} audio_frames={} (no audio engine)",
                        el, self.st.decoded, self.st.presented, self.vq.len(), self.st.audio_frames
                    );
                }
            }
            if self.paused {
                std::thread::sleep(Duration::from_millis(6));
                continue;
            }
            if let Some(t) = eof_time {
                if self.vq.is_empty() {
                    if t.elapsed().as_secs_f64() > 0.2 {
                        crate::logln!("[run] break: eof_linger");
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
            }
            if let Some(a) = &self.audio {
                if let Some(e) = a.error() {
                    crate::logln!("[audio] engine reported error: {}", e);
                    self.restart_audio(&e);
                }
            }
            // ---- audio clock watchdog: the master must keep advancing while playing ----
            let mut stalled_at: Option<i64> = None;
            if self.paused {
                self.last_master = None;
            } else {
                match (self.audio.as_ref().and_then(|a| a.master_us()), self.last_master) {
                    (Some(m), Some((lm, t))) => {
                        if lm == m {
                            if t.elapsed() > Duration::from_millis(1500) {
                                stalled_at = Some(m);
                            }
                        } else {
                            self.last_master = Some((m, Instant::now()));
                        }
                    }
                    (Some(m), None) => self.last_master = Some((m, Instant::now())),
                    (None, _) => self.last_master = None,
                }
            }
            if let Some(m) = stalled_at {
                crate::logln!("[audio] watchdog: master frozen at {:.3}s for 1.5s", m as f64 / 1e6);
                self.restart_audio("audio master clock frozen (watchdog)");
            }

            // 主时钟前跳（重连重缓冲重新锚定到环首块 PTS）：残留队列里早于新锚点的帧是音频已跳过的
            // 内容，按 skip 丢弃，不计入 dropped_late。仅在观察到「重缓冲 -> 重新锚定」转折时
            // 判定，避免把 av_read_frame 偶发网络阻塞造成的主时钟正常推进误判为跳变。
            {
                let reb = self.audio.as_ref().map(|a| a.is_rebuffering()).unwrap_or(false);
                if reb {
                    self.audio_was_rebuffering = true;
                }
                let m_raw = self.audio.as_ref().and_then(|a| a.master_us());
                match m_raw {
                    Some(m) => {
                        if self.audio_was_rebuffering && !reb {
                            self.audio_was_rebuffering = false;
                            if let Some(prev) = self.master_prev {
                                if m.saturating_sub(prev) > 30_000 {
                                    let mut n = 0u64;
                                    while let Some(q) = self.vq.front() {
                                        if q.pts_us < m {
                                            let qf = self.vq.pop_front().unwrap();
                                            self.st.dropped_skip += 1;
                                            n += 1;
                                            (self.f.av_frame_unref)(qf.frm);
                                            let mut p = qf.frm;
                                            (self.f.av_frame_free)(&mut p);
                                        } else {
                                            break;
                                        }
                                    }
                                    if n > 0 {
                                        crate::logln!(
                                            "[reconnect] master jump {:.3}s -> {:.3}s, skipped {} stale frame(s)",
                                            prev as f64 / 1e6, m as f64 / 1e6, n
                                        );
                                    }
                                }
                            }
                        }
                        self.master_prev = Some(m);
                    }
                    None => self.master_prev = None,
                }
            }

            // 重连预缓冲等待：音频环一锚定（master 出现）或等待超时即恢复收帧。
            if self.reconnect_prebuffer_wait {
                let anchored = self.audio.as_ref().map(|a| a.master_us().is_some()).unwrap_or(true);
                let expired = self.reconnect_prebuffer_until.map(|t| Instant::now() >= t).unwrap_or(true);
                if anchored || expired {
                    self.reconnect_prebuffer_wait = false;
                    if expired && !anchored {
                        // 新连接迟迟攒不够预缓冲：放开起播门，按现有数据锚定，避免一直黑屏/无声。
                        if let Some(a) = &self.audio {
                            a.set_prebuffer_ms(0);
                        }
                    }
                    crate::logln!(
                        "[reconnect] prebuffer wait end (anchored={} expired={} skipped={})",
                        anchored, expired, self.st.dropped_skip
                    );
                }
            }

            // ---- 1) present due frames (audio-clock master; wall clock fallback if no audio) ----
            loop {
                let front_pts = match self.vq.front() {
                    Some(q) => q.pts_us,
                    None => break,
                };
                // 重连预缓冲/环亏空重缓冲：主时钟未锚定或已冻结，此阶段不送显、不判 late；
                // 攒够锚点后由上方 master jump flush 清掉早于新锚点的残留帧。
                if self.reconnect_prebuffer_wait
                    || self.audio.as_ref().map(|a| a.is_rebuffering()).unwrap_or(false)
                {
                    break;
                }
                let due: Option<bool> = if let Some(a) = &self.audio {
                    match a.master_us_smooth() {
                        Some(m) => {
                            none_since = None;
                            if front_pts <= m {
                                let late = m - front_pts;
                                // 晚到逼近丢帧线（100ms）之前主动请求重缓冲：让音频冻结主时钟等新数据，
                                // 避免这一帧及后续帧滑过 100ms 被判 late 丢弃（重连缓冲模式下生效）。
                                let req_ok = if late > 65_000 { a.request_rebuffer() } else { false };
                                if late > 100_000 {
                                    // 重连宽限窗口内：晚到但不超过 500ms 的帧先送显，不丢。
                                    let grace = self.reconnect_grace_until.map(|t| Instant::now() < t).unwrap_or(false);
                                    if grace && late <= RECONNECT_GRACE_MAX_LATE_US {
                                        Some(true)
                                    } else if req_ok {
                                        // 已请求重缓冲：先不丢也不送，等主时钟冻结后由上方 master jump
                                        // flush 把这批早于新锚点的帧按 skip 清掉（不计 dropped_late）。
                                        None
                                    } else {
                                        Some(false) // more than 100 ms late: drop, keep A/V error bounded
                                    }
                                } else {
                                    Some(true)
                                }
                            } else {
                                None
                            }
                        }
                        None => {
                            let ns = *none_since.get_or_insert_with(Instant::now);
                            if ns.elapsed().as_millis() > 600 {
                                Some(true)
                            } else {
                                None
                            }
                        }
                    }
                } else {
                    match self.wc_base {
                        None => Some(true),
                        Some(b) => {
                            let due_s = (front_pts - self.wc_pts0) as f64 / 1e6;
                            let due_at = b + Duration::from_secs_f64(due_s.max(0.0));
                            let now = Instant::now();
                            if now > due_at + Duration::from_millis(1500) {
                                self.wc_base = Some(now);
                                self.wc_pts0 = front_pts;
                                self.st.reanchors += 1;
                                Some(true)
                            } else if now >= due_at {
                                Some(true)
                            } else {
                                None
                            }
                        }
                    }
                };
                match due {
                    None => break,
                    Some(false) => {
                        let qf = self.vq.pop_front().unwrap();
                        self.st.dropped_late += 1;
                        self.st.dropped_late_since_reconnect += 1;
                        (self.f.av_frame_unref)(qf.frm);
                        let mut p = qf.frm;
                        (self.f.av_frame_free)(&mut p);
                    }
                    Some(true) => {
                        let qf = self.vq.pop_front().unwrap();
                        if self.audio.is_none() && self.wc_base.is_none() {
                            self.wc_base = Some(Instant::now());
                            self.wc_pts0 = qf.pts_us;
                        }
                        self.present_frame(qf)?;
                        if self.pending_seek.is_some() {
                            break;
                        }
                        if eof_time.is_some() && self.vq.is_empty() {
                            break;
                        }
                    }
                }
            }
            if self.pending_seek.is_some() {
                continue;
            }
            if eof_time.is_some() {
                // drained at real EOF: linger loop handled at top
                std::thread::sleep(Duration::from_millis(3));
                continue;
            }

            // ---- 2) feed: read/decode packets while the video queue is shallow / not far ahead ----
            let master_now = self.audio.as_ref().and_then(|a| a.master_us_smooth());
            // 重连预缓冲/重缓冲期间：视频帧在 take_decoded_video_frame 里按锚点和 16 帧上限取舍
            // （保留锚定点起的前 16 帧，其余随解随丢），读包门必须常开、不受队列长度限制，
            // 否则满队列会卡住 av_read_frame，音频环永远攒不到预缓冲阈值。
            let audio_rebuffering = self.audio.as_ref().map(|a| a.is_rebuffering()).unwrap_or(false);
            let cushion_wait = audio_rebuffering || self.reconnect_prebuffer_wait;
            let q_ok = cushion_wait
                || (self.vq.len() < 12
                    && match (self.vq.back(), master_now) {
                        (Some(q), Some(m)) => q.pts_us <= m + 1_500_000,
                        _ => true,
                    });
            if !q_ok {
                let mut wait = Duration::from_millis(2);
                if let (Some(q), Some(a)) = (self.vq.front(), self.audio.as_ref()) {
                    if let Some(m) = a.master_us_smooth() {
                        let remain_us = q.pts_us.saturating_sub(m) as f64;
                        wait = Duration::from_micros(remain_us.max(0.0).min(4000.0) as u64);
                    }
                }
                crate::shell::wait_precise(wait);
                continue;
            }
            let r = (self.f.av_read_frame)(self.s.ic, self.pkt);
            if r < 0 {
                if r == AVERROR_EOF {
                    let dur = self.s.duration_s;
                    let pos_s = self.last_presented_pts_us.unwrap_or(0) as f64 / 1e6;
                    let real_end = dur > 0.0 && pos_s >= dur - 1.5;
                    if real_end {
                        if self.opts.loop_ {
                            self.st.loops += 1;
                            self.do_seek(0.0);
                            self.drop_queue();
                            eof_time = None;
                            continue;
                        } else {
                            eof_time = Some(Instant::now());
                            continue;
                        }
                    } else {
                        // early EOF: re-open and resume at the last presented frame
                        self.reconnect(&format!("eof_early(at {:.1}s of {:.1}s)", pos_s, dur))?;
                        self.drop_queue();
                        continue;
                    }
                } else {
                    self.st.errs += 1;
                    let es = self.f.err_str(r);
                    if self.st.errs < 20 {
                        crate::logln!("[play] av_read_frame: {}", es);
                    }
                    self.reconnect(&format!("read_err: {}", es))?;
                    self.drop_queue();
                    continue;
                }
            }
            let si = crate::ffi::packet(self.pkt).stream_index;
            if si == self.s.vidx {
                let sr = (self.f.avcodec_send_packet)(self.s.vctx, self.pkt);
                if sr < 0 && sr != AVERROR_AGAIN {
                    self.st.errs += 1;
                }
                loop {
                    let gr = (self.f.avcodec_receive_frame)(self.s.vctx, self.frame);
                    if gr < 0 {
                        break;
                    }
                    let queued = self.take_decoded_video_frame(self.frame)?;
                    if queued {
                        self.frame = (self.f.av_frame_alloc)();
                    }
                }
            } else if si == self.s.aidx && !self.s.actx.is_null() {
                let _ = (self.f.avcodec_send_packet)(self.s.actx, self.pkt);
                loop {
                    let gr = (self.f.avcodec_receive_frame)(self.s.actx, self.aframe);
                    if gr < 0 {
                        break;
                    }
                    self.handle_audio_frame(self.aframe);
                }
            }
            (self.f.av_packet_unref)(self.pkt);
        }
        self.st.elapsed = self.t_start.elapsed().as_secs_f64();
        Ok(())
    }

    unsafe fn shutdown(&mut self) {
        self.drop_queue();
        if let Some(a) = self.audio.as_mut() {
            a.stop();
        }
        self.audio = None;
        self.rend = None;
        self.s.close();
        if !self.master_hw.is_null() {
            (self.f.av_buffer_unref)(&mut self.master_hw);
            self.master_hw = std::ptr::null_mut();
        }
        let mut p = self.pkt;
        (self.f.av_packet_free)(&mut p);
        let mut fr = self.frame;
        (self.f.av_frame_free)(&mut fr);
        let mut af = self.aframe;
        (self.f.av_frame_free)(&mut af);
    }
}

fn cmd_play(a: &Args) -> Result<(), String> {
    let url = a.pos.get(0).ok_or("play <url> [--duration S] [--loop]")?.clone();
    let (cw, ch) = parse_size(a.kv.get("--size").map(|s| s.as_str()).unwrap_or("1280x720"))?;
    let o = PlayOpts {
        duration: a.kv.get("--duration").and_then(|s| s.parse().ok()),
        loop_: a.fl.contains("--loop"),
        timeout: a.kv.get("--timeout").and_then(|s| s.parse().ok()).unwrap_or(3600.0),
        hw: !a.fl.contains("--no-hw"),
        extra_hw_frames: a.kv.get("--extra-hw-frames").and_then(|s| s.parse().ok()).unwrap_or(16),
        threads: a.kv.get("--threads").and_then(|s| s.parse().ok()).unwrap_or(1),
        title: a.kv.get("--title").cloned().unwrap_or_else(|| "Rustreel".to_string()),
        cw: cw as i32,
        ch: ch as i32,
        headless: a.fl.contains("--headless"),
        audio: !a.fl.contains("--no-audio"),
        volume: a.kv.get("--volume").and_then(|s| s.parse().ok()).unwrap_or(1.0f32),
        reconnect_test_sec: a.kv.get("--reconnect-test-sec").and_then(|s| s.parse().ok()),
        drift_out: a.kv.get("--drift-out").cloned(),
    };
    unsafe {
        render::enable_dpi_awareness();
        enable_1ms_timer();
        let f = Ffi::load(&ffmpeg_dir(a))?;
        (f.avformat_network_init)();
        let s = Session::open(&f, &url, o.hw, o.extra_hw_frames, o.threads, None)?;
        let master_hw = if !s.hwdev.is_null() { (f.av_buffer_ref)(s.hwdev) } else { std::ptr::null_mut() };

        // ---- audio engine ----
        let mut audio: Option<AudioEngine> = None;
        if o.audio && !s.actx.is_null() && s.a_sample_rate > 0 && s.a_channels >= 1 {
            match AudioEngine::start(s.a_sample_rate as u32) {
                Ok(e) => {
                    e.set_volume(o.volume);
                    if let Ok(info) = e.shared.info.lock() {
                        if !info.is_empty() {
                            crate::logln!("[audio] {}", *info);
                        }
                    }
                    audio = Some(e);
                }
                Err(e) => {
                    crate::logln!("[audio] WASAPI engine failed to start, falling back to wall clock: {}", e);
                }
            }
        } else {
            crate::logln!("[audio] disabled or no decodable audio stream (acodec={:?}, rate={}, ch={})", s.acodec_name, s.a_sample_rate, s.a_channels);
        }

        let hwnd = if o.headless {
            HWND(std::ptr::null_mut())
        } else {
            render::create_window(&o.title, o.cw, o.ch, !a.fl.contains("--hidden"))?
        };
        let mut rend = if o.headless || !s.hw_active {
            None
        } else {
            let (w, h) = render::client_size(hwnd);
            Some(render::Renderer::new(s.device, hwnd, w, h, VS_CSO, PS_CSO)?)
        };

        let drift_f = match &o.drift_out {
            Some(p) => {
                let mut fh = std::fs::File::create(p).map_err(|e| e.to_string())?;
                let _ = writeln!(fh, "t_s,video_pts_s,master_s,av_diff_ms,wall_diff_ms,ring_ms,underruns");
                Some(fh)
            }
            None => None,
        };

        let pkt = (f.av_packet_alloc)();
        let frame = (f.av_frame_alloc)();
        let aframe = (f.av_frame_alloc)();

        let mut pl = Player {
            f: &f,
            url: url.clone(),
            opts: &o,
            s,
            master_hw,
            hwnd,
            rend: rend.take(),
            audio,
            pkt,
            frame,
            aframe,
            vq: VecDeque::new(),
            st: Stats::default(),
            pcm: Vec::with_capacity(4096),
            paused: false,
            volume: o.volume,
            fullscreen: false,
            fs_saved: RECT::default(),
            pending_seek: None,
            quit: false,
            drop_v_before_us: None,
            drop_a_before_us: None,
            wc_base: None,
            wc_pts0: 0,
            drift_f,
            drift_t0: None,
            last_drift_t: None,
            sim_fired: false,
            last_presented_pts_us: None,
            t_start: Instant::now(),
            debug_trace: dytrace_on(),
            trace_last: None,
            last_master: None,
            reconnect_grace_until: None,
            reconnect_prebuffer_wait: false,
            reconnect_prebuffer_until: None,
            master_prev: None,
            audio_was_rebuffering: false,
        };
        let run_res = pl.run();
        pl.st.elapsed = pl.t_start.elapsed().as_secs_f64();
        let audio_info = pl.audio.as_ref().map(|a| {
            format!(
                "{{\"wasapi\":true,\"stream_rate\":{},\"endpoint_buffer_frames\":{},\"clock_freq\":{},\"frames_written\":{},\"underruns\":{},\"ring_drops\":{},\"resets\":{},\"info\":\"{}\"}}",
                a.shared.stream_rate,
                a.shared.buf_frames.load(Ordering::Relaxed),
                a.shared.clock_freq.load(Ordering::Relaxed),
                a.shared.frames_written.load(Ordering::Relaxed),
                a.shared.underruns.load(Ordering::Relaxed),
                a.shared.ring_drops.load(Ordering::Relaxed),
                a.shared.resets.load(Ordering::Relaxed),
                json_escape(&a.shared.info.lock().map(|s| s.clone()).unwrap_or_default())
            )
        }).unwrap_or_else(|| "{\"wasapi\":false}".to_string());
        let extra = format!(
            "\"hw_active\":{},\"vcodec\":\"{}\",\"acodec\":\"{}\",\"audio\":{},\"url\":\"{}\",\"ffmpeg_version\":\"{}\"",
            pl.s.hw_active, pl.s.vcodec_name, pl.s.acodec_name, audio_info, json_escape(&url), json_escape(&pl.f.version_info())
        );
        let json = stats_json(&pl.st, &extra);
        println!("{}", json);
        if let Some(out) = a.kv.get("--out") {
            std::fs::write(out, &json).map_err(|e| e.to_string())?;
        }
        pl.shutdown();
        run_res
    }
}