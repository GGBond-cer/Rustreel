//! 多屏直播间轻量解码路（LivePane）：每路一条独立 worker 线程，
//! 用共享 master_hw 的 D3D11VA 设备打开 FLV、解码 H.264，只把最新一帧通过
//! 引用计数容器交接给 UI 线程；聚焦屏可选解 AAC 直推独立的 AudioEngine。
//!
//! 与单屏直播间主播放器完全解耦：不碰 seek/插帧/预取/音量均衡/弹幕等状态。
//! 资源上限：4 路，`extra_hw_frames = 6`（1080p 帧池约 22 片 ≈ 66 MiB/路）。

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::audio::AudioEngine;
use crate::ffi::{frame, packet, Ffi, Vp, AVERROR_AGAIN, AVERROR_EOF};
use crate::session::{OpenPrio, Session};
use crate::logln;

pub const STATE_OPENING: u8 = 0;
pub const STATE_PLAYING: u8 = 1;
pub const STATE_RECONNECTING: u8 = 2;
pub const STATE_STOPPED: u8 = 3;

/// 多屏 pane 的帧池额外帧数：1080p 时 16+6=22 片 NV12 ≈ 66 MiB/路（主播放器是 16+16=32 片）。
pub const PANE_EXTRA_HW_FRAMES: i32 = 6;
/// 连续多久没有新视频帧判定为冻结并重连。
const FREEZE_TIMEOUT: Duration = Duration::from_secs(8);

/// 一帧已解码的硬件画面（带自己的 AVFrame 容器，持有 D3D11VA texture 引用）。
/// 所有权在 worker 与 UI 之间交接：worker 接收 → shared.latest → UI take → draw → give_back → shared.recycle。
pub struct PaneFrame {
    pub frm: Vp,
    pub data0: Vp,
    pub slice: u32,
    pub fw: u32,
    pub fh: u32,
    pub tex_w: u32,
    pub tex_h: u32,
    pub cs: i32,
    pub cr: i32,
    pub trc: i32,
    pub prim: i32,
}

// AVFrame 容器只由当前持有者访问；D3D11 设备已 SetMultithreadProtected。
unsafe impl Send for PaneFrame {}

pub struct PaneShared {
    stop: AtomicBool,
    audio_on: AtomicBool,
    volume_bits: AtomicU32,
    state: AtomicU8,
    frames: AtomicU64,
    last_frame_ms: AtomicU64,
    err: Mutex<String>,
    latest: Mutex<Option<PaneFrame>>,
    recycle: Mutex<Vec<PaneFrame>>,
}

impl PaneShared {
    fn new() -> Arc<PaneShared> {
        Arc::new(PaneShared {
            stop: AtomicBool::new(false),
            audio_on: AtomicBool::new(false),
            volume_bits: AtomicU32::new(0.8f32.to_bits()),
            state: AtomicU8::new(STATE_OPENING),
            frames: AtomicU64::new(0),
            last_frame_ms: AtomicU64::new(0),
            err: Mutex::new(String::new()),
            latest: Mutex::new(None),
            recycle: Mutex::new(Vec::new()),
        })
    }
    pub fn state(&self) -> u8 {
        self.state.load(Ordering::Acquire)
    }
    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }
    pub fn error(&self) -> String {
        self.err.lock().map(|g| g.clone()).unwrap_or_default()
    }
    fn set_err(&self, s: &str) {
        if let Ok(mut g) = self.err.lock() {
            g.clear();
            g.push_str(s);
        }
    }
    pub fn last_frame_age(&self) -> Duration {
        let ms = self.last_frame_ms.load(Ordering::Relaxed);
        if ms == 0 {
            return Duration::from_secs(999);
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        Duration::from_millis(now.saturating_sub(ms))
    }
    fn touch_frame(&self) {
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        self.last_frame_ms.store(ms, Ordering::Release);
    }
}

/// UI 侧持有的单路句柄。Drop 或 stop() 只置停止位并异步回收线程（不在 UI 线程 join，
/// 避免阻塞在网络读/打开超时上）。
pub struct LivePane {
    pub shared: Arc<PaneShared>,
    th: Option<JoinHandle<()>>,
    pub url: String,
    pub backups: Vec<String>,
}

impl LivePane {
    /// 启动一路轻量直播解码。`urls[0]` 为首选地址，其余为断流重连的轮换备用地址。
    pub fn start(
        f: &'static Ffi,
        urls: Vec<String>,
        master_hw: Vp,
        audio_on: bool,
        volume: f32,
    ) -> Result<LivePane, String> {
        let mut urls: Vec<String> = urls.into_iter().filter(|u| !u.trim().is_empty()).collect();
        // 去重保序
        let mut seen = std::collections::HashSet::new();
        urls.retain(|u| seen.insert(u.clone()));
        if urls.is_empty() {
            return Err("无可用直播流地址".into());
        }
        let shared = PaneShared::new();
        shared.audio_on.store(audio_on, Ordering::Release);
        shared.volume_bits.store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Release);
        let sh = shared.clone();
        let first_url = urls[0].clone();
        let backups = urls[1..].to_vec();
        // 裸指针不能跨线程传递：按地址转 usize 传入 worker 再转回（D3D11 设备上下文线程安全；Ffi 为只读函数表）。
        let hw_addr = master_hw as usize;
        let f_addr = f as *const Ffi as usize;
        let th = std::thread::Builder::new()
            .name("live-pane".into())
            .spawn(move || {
                let f: &'static Ffi = unsafe { &*(f_addr as *const Ffi) };
                pane_worker(f, sh, hw_addr as Vp, urls);
            })
            .map_err(|e| format!("spawn live-pane: {}", e))?;
        Ok(LivePane { shared, th: Some(th), url: first_url, backups })
    }

    pub fn take_frame(&self) -> Option<PaneFrame> {
        self.shared.latest.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub fn give_back(&self, fr: PaneFrame) {
        self.shared.recycle.lock().unwrap_or_else(|e| e.into_inner()).push(fr);
    }

    /// 聚焦切换 / 静音 / 音量变化时调用；worker 最多 ~150ms 内生效。
    pub fn set_audio(&self, on: bool, volume: f32) {
        self.shared.volume_bits.store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Release);
        self.shared.audio_on.store(on, Ordering::Release);
    }

    /// 置停止位并异步回收 worker 线程（线程退出时释放 session/帧容器）。
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        let _ = self.shared.audio_on.swap(false, Ordering::AcqRel);
        if let Some(th) = self.th.take() {
            let _ = std::thread::Builder::new()
                .name("live-pane-reap".into())
                .spawn(move || {
                    let _ = th.join();
                });
        }
    }
}

impl Drop for LivePane {
    fn drop(&mut self) {
        self.stop();
    }
}

fn sleep_checked(shared: &PaneShared, d: Duration) {
    let mut left = d;
    while !left.is_zero() && !shared.stop.load(Ordering::Relaxed) {
        let step = left.min(Duration::from_millis(80));
        std::thread::sleep(step);
        left = left.saturating_sub(step);
    }
}

fn pane_worker(f: &'static Ffi, shared: Arc<PaneShared>, master_hw: Vp, urls: Vec<String>) {
    unsafe {
        let mut attempt: u32 = 0;
        let mut url_idx: usize = 0;
        let mut ever_played = false;
        while !shared.stop.load(Ordering::Relaxed) {
            let url = urls[url_idx % urls.len()].clone();
            shared.state.store(if ever_played { STATE_RECONNECTING } else { STATE_OPENING }, Ordering::Release);
            let sh_ref = &shared;
            let cancel = move || sh_ref.stop.load(Ordering::Relaxed);
            let opened = Session::open_retries_timeout_cancel(
                f,
                &url,
                true,
                PANE_EXTRA_HW_FRAMES,
                1,
                Some(master_hw),
                1,
                6000,
                Some(OpenPrio::High),
                Some(&cancel),
            );
            let mut sess = match opened {
                Ok(s) => s,
                Err(e) => {
                    if shared.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    shared.set_err(&e);
                    logln!("[live_multi] open fail attempt={} err={}", attempt, e);
                    sleep_checked(&shared, backoff(attempt));
                    attempt = attempt.saturating_add(1);
                    url_idx = url_idx.wrapping_add(1);
                    continue;
                }
            };
            if sess.vidx < 0 || sess.vctx.is_null() {
                shared.set_err("无视频流");
                sess.close();
                sleep_checked(&shared, backoff(attempt));
                attempt = attempt.saturating_add(1);
                url_idx = url_idx.wrapping_add(1);
                continue;
            }
            ever_played = true;
            shared.set_err("");
            shared.state.store(STATE_PLAYING, Ordering::Release);
            let frames_before = shared.frames.load(Ordering::Relaxed);
            let reason = read_loop(f, &shared, &mut sess);
            let got = shared.frames.load(Ordering::Relaxed).saturating_sub(frames_before);
            sess.close();
            if shared.stop.load(Ordering::Relaxed) {
                break;
            }
            let reason = reason.err().unwrap_or_else(|| "已停止".into());
            shared.set_err(&reason);
            shared.state.store(STATE_RECONNECTING, Ordering::Release);
            logln!("[live_multi] reconnect reason={} frames={}", reason, got);
            // 出过帧后短退避；连续失败则指数退避（上限 8s）
            if got >= 10 {
                attempt = 1;
            } else {
                attempt = attempt.saturating_add(1);
            }
            sleep_checked(&shared, backoff(attempt.saturating_sub(1)));
            url_idx = url_idx.wrapping_add(1);
        }
        // 清理 shared 里尚未被 UI 拿走的帧容器
        let mut left: Vec<PaneFrame> = Vec::new();
        if let Some(fr) = shared.latest.lock().unwrap_or_else(|e| e.into_inner()).take() {
            left.push(fr);
        }
        left.extend(shared.recycle.lock().unwrap_or_else(|e| e.into_inner()).drain(..));
        for mut fr in left {
            (f.av_frame_unref)(fr.frm);
            (f.av_frame_free)(&mut fr.frm);
        }
        shared.state.store(STATE_STOPPED, Ordering::Release);
    }
}

fn backoff(attempt: u32) -> Duration {
    let ms = 600u64.saturating_mul(1u64 << attempt.min(4));
    Duration::from_millis(ms.min(8000))
}

/// 复用一个空的 AVFrame 容器：优先用调用方暂存的 spare，其次用 UI 归还的 recycle。
/// 绝不从 `latest` 取——`latest` 是尚未被 UI 消费的最新帧，取走会让 UI 永远拿不到画面。
unsafe fn take_container(f: &'static Ffi, shared: &Arc<PaneShared>, spare: &mut Vp) -> Vp {
    if !spare.is_null() {
        return std::mem::replace(spare, std::ptr::null_mut());
    }
    if let Some(old) = shared.recycle.lock().unwrap_or_else(|e| e.into_inner()).pop() {
        (f.av_frame_unref)(old.frm);
        return old.frm;
    }
    (f.av_frame_alloc)()
}

/// 排空视频解码器：每解出一帧就放进 shared.latest（旧的未消费帧会被回收复用，等价于只保留最新帧）。
unsafe fn drain_video(
    f: &'static Ffi,
    shared: &Arc<PaneShared>,
    vctx: Vp,
    tex_w: u32,
    tex_h: u32,
    spare: &mut Vp,
    last_vid: &mut Instant,
) -> Result<(), String> {
    loop {
        let c = take_container(f, shared, spare);
        if c.is_null() {
            return Err("av_frame_alloc failed".into());
        }
        let gr = (f.avcodec_receive_frame)(vctx, c);
        if gr < 0 {
            *spare = c;
            return Ok(());
        }
        let fr = frame(c);
        let pf = PaneFrame {
            frm: c,
            data0: fr.data[0] as Vp,
            slice: fr.data[1] as usize as i64 as u32,
            fw: fr.width.max(0) as u32,
            fh: fr.height.max(0) as u32,
            tex_w,
            tex_h,
            cs: fr.colorspace,
            cr: fr.color_range,
            trc: fr.color_trc,
            prim: fr.color_primaries,
        };
        {
            let mut lg = shared.latest.lock().unwrap_or_else(|e| e.into_inner());
            // 正常不会覆盖未消费帧（take_container 已先取走）；双保险：旧帧交回复用池。
            if let Some(old) = lg.take() {
                (f.av_frame_unref)(old.frm);
                shared.recycle.lock().unwrap_or_else(|e| e.into_inner()).push(old);
            }
            *lg = Some(pf);
        }
        shared.frames.fetch_add(1, Ordering::Relaxed);
        shared.touch_frame();
        *last_vid = Instant::now();
    }
}

unsafe fn drain_audio(
    f: &'static Ffi,
    actx: Vp,
    afrm: Vp,
    pcm: &mut Vec<f32>,
    engine: &mut Option<AudioEngine>,
    audio_pts_us: &mut i64,
) {
    loop {
        if (f.avcodec_receive_frame)(actx, afrm) < 0 {
            break;
        }
        let fr = frame(afrm);
        let sr = if fr.sample_rate > 0 { fr.sample_rate } else { 44100 };
        pcm.clear();
        let (ns, _fmt, _sr, _ch) = crate::audio_frame_to_stereo(afrm, pcm);
        (f.av_frame_unref)(afrm);
        if ns > 0 {
            if let Some(e) = engine.as_ref() {
                if e.ring_ms() < 1500.0 {
                    e.push(pcm, *audio_pts_us);
                }
                *audio_pts_us += (ns as i64) * 1_000_000 / (sr.max(1) as i64);
            }
        }
    }
}

/// 读包/解码主循环；返回 Err(reason) 表示需要重连（或 Ok(()) 表示收到停止信号）。
unsafe fn read_loop(f: &'static Ffi, shared: &Arc<PaneShared>, s: &mut Session) -> Result<(), String> {
    let pctx = s.ic;
    let vctx = s.vctx;
    let actx = s.actx;
    let aidx = s.aidx;
    let vidx = s.vidx;
    let tex_w = s.tex_w.max(1) as u32;
    let tex_h = s.tex_h.max(1) as u32;
    let sample_rate = s.a_sample_rate.max(8000) as u32;

    let mut pkt = (f.av_packet_alloc)();
    if pkt.is_null() {
        return Err("packet alloc failed".into());
    }
    let mut spare_v: Vp = std::ptr::null_mut();
    let mut afrm = (f.av_frame_alloc)();
    let mut pcm: Vec<f32> = Vec::new();
    let mut engine: Option<AudioEngine> = None;
    let mut applied_vol: u32 = shared.volume_bits.load(Ordering::Acquire);
    let mut audio_pts_us: i64 = 0;
    let mut last_vid = Instant::now();
    let mut last_audio_check = Instant::now();
    let mut aud_err_logged = false;

    let res: Result<(), String> = loop {
        if shared.stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        let r = (f.av_read_frame)(pctx, pkt);
        if r < 0 {
            if r == AVERROR_EOF {
                break Err("直播流结束".into());
            }
            break Err(format!("读流失败: {}", f.err_str(r)));
        }
        let pi = packet(pkt).stream_index;
        if pi == vidx {
            let mut sr = (f.avcodec_send_packet)(vctx, pkt);
            if sr == AVERROR_AGAIN {
                if let Err(e) = drain_video(f, shared, vctx, tex_w, tex_h, &mut spare_v, &mut last_vid) {
                    (f.av_packet_unref)(pkt);
                    break Err(e);
                }
                sr = (f.avcodec_send_packet)(vctx, pkt);
            }
            let _ = sr;
            if let Err(e) = drain_video(f, shared, vctx, tex_w, tex_h, &mut spare_v, &mut last_vid) {
                (f.av_packet_unref)(pkt);
                break Err(e);
            }
        } else if pi == aidx && !actx.is_null() {
            let want = shared.audio_on.load(Ordering::Relaxed);
            if want {
                let mut sr = (f.avcodec_send_packet)(actx, pkt);
                if sr == AVERROR_AGAIN {
                    drain_audio(f, actx, afrm, &mut pcm, &mut engine, &mut audio_pts_us);
                    sr = (f.avcodec_send_packet)(actx, pkt);
                }
                let _ = sr;
                drain_audio(f, actx, afrm, &mut pcm, &mut engine, &mut audio_pts_us);
            }
        }
        (f.av_packet_unref)(pkt);

        // 音频开关/音量同步（~150ms 粒度，足够跟手）
        let now = Instant::now();
        if now.duration_since(last_audio_check) >= Duration::from_millis(150) {
            last_audio_check = now;
            let want = shared.audio_on.load(Ordering::Relaxed) && !actx.is_null();
            if want && engine.is_none() {
                match AudioEngine::start(sample_rate) {
                    Ok(e) => {
                        applied_vol = shared.volume_bits.load(Ordering::Acquire);
                        e.set_volume(f32::from_bits(applied_vol));
                        engine = Some(e);
                        audio_pts_us = 0;
                        aud_err_logged = false;
                    }
                    Err(e) => {
                        if !aud_err_logged {
                            aud_err_logged = true;
                            logln!("[live_multi] audio start failed: {}", e);
                        }
                    }
                }
            } else if !want && engine.is_some() {
                if let Some(mut e) = engine.take() {
                    e.stop();
                }
            }
            let vb = shared.volume_bits.load(Ordering::Acquire);
            if let Some(e) = engine.as_ref() {
                if vb != applied_vol {
                    applied_vol = vb;
                    e.set_volume(f32::from_bits(vb));
                }
            }
        }
        if last_vid.elapsed() >= FREEZE_TIMEOUT {
            break Err("画面冻结（8s 无新帧）".into());
        }
    };

    if let Some(mut e) = engine.take() {
        e.stop();
    }
    (f.av_packet_free)(&mut pkt);
    if !spare_v.is_null() {
        (f.av_frame_unref)(spare_v);
        (f.av_frame_free)(&mut spare_v);
    }
    if !afrm.is_null() {
        (f.av_frame_free)(&mut afrm);
    }
    res
}