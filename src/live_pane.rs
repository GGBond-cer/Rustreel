//! 多屏直播间轻量解码路（LivePane）：每路一条独立 worker 线程，
//! 用共享 master_hw 的 D3D11VA 设备打开 FLV、解码 H.264，只把最新一帧通过
//! 引用计数容器交接给 UI 线程；聚焦屏可选解 AAC 直推独立的 AudioEngine。
//!
//! 与单屏直播间主播放器完全解耦：不碰 seek/插帧/预取/音量均衡/弹幕等状态。
//! 资源上限：4 路，`extra_hw_frames = 6`（1080p 帧池约 22 片 ≈ 66 MiB/路）。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::audio::AudioEngine;
use crate::ffi::{frame, packet, Ffi, Vp, AVERROR_AGAIN, AVERROR_EOF};
use crate::session::{OpenPrio, Session, StreamHeaders};
use crate::logln;

pub const STATE_OPENING: u8 = 0;
pub const STATE_PLAYING: u8 = 1;
pub const STATE_RECONNECTING: u8 = 2;
pub const STATE_STOPPED: u8 = 3;

/// 多屏 pane 的帧池额外帧数：1080p 时 16+10=26 片 NV12 ≈ 78 MiB/路（主播放器是 16+16=32 片）。
pub const PANE_EXTRA_HW_FRAMES: i32 = 10;
const PANE_QUEUE_CAP: usize = 8;
const PANE_QUEUE_TARGET: usize = 3;
/// 连续多久没有新视频帧判定为冻结并重连。
const FREEZE_TIMEOUT: Duration = Duration::from_secs(8);

/// 一帧已解码的硬件画面（带自己的 AVFrame 容器，持有 D3D11VA texture 引用）。
/// 所有权在 worker 与 UI 之间交接：worker 接收 → shared.queue → UI take → draw → give_back → shared.recycle。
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
    pub pts_us: i64,
}

// AVFrame 容器只由当前持有者访问；D3D11 设备已 SetMultithreadProtected。
unsafe impl Send for PaneFrame {}

pub struct PaneDiagMeta {
    pub proto: String,
    pub codec: String,
    pub profile: i32,
    pub width: u32,
    pub height: u32,
    pub fps: f32,
}

impl Default for PaneDiagMeta {
    fn default() -> Self {
        Self {
            proto: "-".into(),
            codec: "-".into(),
            profile: 0,
            width: 0,
            height: 0,
            fps: 0.0,
        }
    }
}

pub struct PaneShared {
    stop: AtomicBool,
    audio_on: AtomicBool,
    volume_bits: AtomicU32,
    state: AtomicU8,
    frames: AtomicU64,
    presented: AtomicU64,
    audio_pushed: AtomicU64,
    overwritten: AtomicU64,
    decode_errs: AtomicU64,
    bytes: AtomicU64,
    read_gap_max_us: AtomicU64,
    decode_us_total: AtomicU64,
    decode_us_max: AtomicU64,
    decode_pkts: AtomicU64,
    audio_underruns: AtomicU64,
    q_obs_n: AtomicU64,
    q_obs_sum: AtomicU64,
    q_obs_max: AtomicU64,
    last_read_ms: AtomicU64,
    last_frame_ms: AtomicU64,
    err: Mutex<String>,
    queue: Mutex<VecDeque<PaneFrame>>,
    queue_cv: Condvar,
    queue_cap: AtomicU32,
    recycle: Mutex<Vec<PaneFrame>>,
    meta: Mutex<PaneDiagMeta>,
}

impl PaneShared {
    fn new() -> Arc<PaneShared> {
        Arc::new(PaneShared {
            stop: AtomicBool::new(false),
            audio_on: AtomicBool::new(false),
            volume_bits: AtomicU32::new(0.8f32.to_bits()),
            state: AtomicU8::new(STATE_OPENING),
            frames: AtomicU64::new(0),
            presented: AtomicU64::new(0),
            audio_pushed: AtomicU64::new(0),
            overwritten: AtomicU64::new(0),
            decode_errs: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            read_gap_max_us: AtomicU64::new(0),
            decode_us_total: AtomicU64::new(0),
            decode_us_max: AtomicU64::new(0),
            decode_pkts: AtomicU64::new(0),
            audio_underruns: AtomicU64::new(0),
            q_obs_n: AtomicU64::new(0),
            q_obs_sum: AtomicU64::new(0),
            q_obs_max: AtomicU64::new(0),
            last_read_ms: AtomicU64::new(0),
            last_frame_ms: AtomicU64::new(0),
            err: Mutex::new(String::new()),
            queue: Mutex::new(VecDeque::with_capacity(PANE_QUEUE_CAP)),
            queue_cv: Condvar::new(),
            queue_cap: AtomicU32::new(PANE_QUEUE_CAP as u32),
            recycle: Mutex::new(Vec::new()),
            meta: Mutex::new(PaneDiagMeta::default()),
        })
    }
    pub fn stats(&self) -> (u64, u64, u64, u64) {
        (
            self.frames.load(Ordering::Relaxed),
            self.presented.load(Ordering::Relaxed),
            self.overwritten.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
        )
    }
    pub fn note_presented(&self) {
        self.presented.fetch_add(1, Ordering::Relaxed);
    }
    pub fn audio_pushed(&self) -> u64 {
        self.audio_pushed.load(Ordering::Relaxed)
    }
    pub fn queue_depth(&self) -> usize {
        self.queue.lock().map(|g| g.len()).unwrap_or(0)
    }
    pub fn decode_errors(&self) -> u64 {
        self.decode_errs.load(Ordering::Relaxed)
    }
    pub fn decode_timing_ms(&self) -> (f64, f64) {
        let n = self.decode_pkts.load(Ordering::Relaxed);
        let avg = if n > 0 {
            self.decode_us_total.load(Ordering::Relaxed) as f64 / n as f64 / 1000.0
        } else {
            0.0
        };
        (avg, self.decode_us_max.load(Ordering::Relaxed) as f64 / 1000.0)
    }
    pub fn audio_underruns(&self) -> u64 {
        self.audio_underruns.load(Ordering::Relaxed)
    }
    pub fn take_queue_stats(&self) -> (f64, u64) {
        let n = self.q_obs_n.swap(0, Ordering::Relaxed);
        let sum = self.q_obs_sum.swap(0, Ordering::Relaxed);
        let max = self.q_obs_max.swap(0, Ordering::Relaxed);
        let avg = if n > 0 { sum as f64 / n as f64 } else { 0.0 };
        (avg, max)
    }
    pub fn take_read_gap_max_ms(&self, now_ms: u64) -> f64 {
        let mut max_us = self.read_gap_max_us.swap(0, Ordering::Relaxed);
        let last = self.last_read_ms.load(Ordering::Relaxed);
        if last > 0 && now_ms > last {
            max_us = max_us.max(now_ms.saturating_sub(last).saturating_mul(1000));
        }
        max_us as f64 / 1000.0
    }
    pub fn meta(&self) -> PaneDiagMeta {
        self.meta.lock().map(|g| PaneDiagMeta {
            proto: g.proto.clone(),
            codec: g.codec.clone(),
            profile: g.profile,
            width: g.width,
            height: g.height,
            fps: g.fps,
        }).unwrap_or_default()
    }
    fn set_meta(&self, m: PaneDiagMeta) {
        self.queue_cap.store(PANE_QUEUE_CAP as u32, Ordering::Relaxed);
        if let Ok(mut g) = self.meta.lock() {
            *g = m;
        }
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
    fn touch_frame(&self) {
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        self.last_frame_ms.store(ms, Ordering::Release);
    }
}

/// UI 侧持有的单路句柄。Drop 或 stop() 只置停止位并异步回收线程（不在 UI 线程 join，
/// 避免阻塞在网络读/打开超时上）。
pub struct LivePane {
    pub shared: Arc<PaneShared>,
    f: &'static Ffi,
    th: Option<JoinHandle<()>>,
}

impl LivePane {
    pub fn start(
        f: &'static Ffi,
        urls: Vec<String>,
        master_hw: Vp,
        audio_on: bool,
        volume: f32,
    ) -> Result<LivePane, String> {
        Self::start_with_headers_mode(f, urls, master_hw, audio_on, volume, None, false)
    }

    pub fn start_with_headers_ext(
        f: &'static Ffi,
        urls: Vec<String>,
        master_hw: Vp,
        audio_on: bool,
        volume: f32,
        headers: Option<StreamHeaders>,
    ) -> Result<LivePane, String> {
        Self::start_with_headers_mode(f, urls, master_hw, audio_on, volume, headers, true)
    }

    fn start_with_headers_mode(
        f: &'static Ffi,
        urls: Vec<String>,
        master_hw: Vp,
        audio_on: bool,
        volume: f32,
        headers: Option<StreamHeaders>,
        ext_mode: bool,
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
        // 裸指针不能跨线程传递：按地址转 usize 传入 worker 再转回（D3D11 设备上下文线程安全；Ffi 为只读函数表）。
        let hw_addr = master_hw as usize;
        let f_addr = f as *const Ffi as usize;
        let th = std::thread::Builder::new()
            .name("live-pane".into())
            .spawn(move || {
                let f: &'static Ffi = unsafe { &*(f_addr as *const Ffi) };
                pane_worker(f, sh, hw_addr as Vp, urls, headers, ext_mode);
            })
            .map_err(|e| format!("spawn live-pane: {}", e))?;
        Ok(LivePane { shared, f, th: Some(th), })
    }

    pub fn stats(&self) -> (u64, u64, u64, u64) {
        self.shared.stats()
    }

    pub fn queue_depth(&self) -> usize {
        self.shared.queue_depth()
    }

    pub fn meta(&self) -> PaneDiagMeta {
        self.shared.meta()
    }

    pub fn take_frame(&self) -> Option<PaneFrame> {
        let f = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        if f.is_some() {
            self.shared.queue_cv.notify_one();
        }
        f
    }
    pub fn front_pts_us(&self) -> Option<i64> {
        let (front, len) = {
            let q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            (q.front().map(|f| f.pts_us), q.len())
        };
        self.shared.q_obs_n.fetch_add(1, Ordering::Relaxed);
        self.shared.q_obs_sum.fetch_add(len as u64, Ordering::Relaxed);
        self.shared.q_obs_max.fetch_max(len as u64, Ordering::Relaxed);
        front
    }

    pub fn give_back(&self, fr: PaneFrame) {
        unsafe {
            (self.f.av_frame_unref)(fr.frm);
        }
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
        self.shared.queue_cv.notify_all();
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

fn pane_worker(f: &'static Ffi, shared: Arc<PaneShared>, master_hw: Vp, urls: Vec<String>, headers: Option<StreamHeaders>, ext_mode: bool) {
    unsafe {
        let mut attempt: u32 = 0;
        let mut url_idx: usize = 0;
        let mut ever_played = false;
        let mut tries: usize = 0;
        let max_tries: usize = if ext_mode { urls.len().min(2).max(1) } else { usize::MAX };
        while !shared.stop.load(Ordering::Relaxed) {
            if tries >= max_tries {
                let cur = shared.error();
                if cur.is_empty() {
                    shared.set_err("直播流地址失效");
                }
                break;
            }
            tries += 1;
            let url = urls[url_idx % urls.len()].clone();
            shared.state.store(if ever_played { STATE_RECONNECTING } else { STATE_OPENING }, Ordering::Release);
            let sh_ref = shared.clone();
            let cancel: crate::session::OpenCancelArc = std::sync::Arc::new(move || sh_ref.stop.load(Ordering::Relaxed));
            let opened = Session::open_retries_timeout_cancel_headers(
                f,
                &url,
                true,
                PANE_EXTRA_HW_FRAMES,
                1,
                Some(master_hw),
                1,
                6000,
                Some(OpenPrio::High),
                Some(cancel),
                headers.as_ref(),
            );
            let mut sess = match opened {
                Ok(s) => s,
                Err(e) => {
                    if shared.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    shared.set_err(&e);
                    logln!("[live_multi] open fail attempt={}", attempt);
                    if tries >= max_tries {
                        break;
                    }
                    sleep_checked(&shared, backoff(if ext_mode { 0 } else { attempt }));
                    attempt = attempt.saturating_add(1);
                    url_idx = url_idx.wrapping_add(1);
                    continue;
                }
            };
            // 建池已完成，立刻归还 High 并发闸门名额；绝不能用 `let _p = ...` 握到 read_loop 结束，
            // 否则 3 路播放就会把第 4 路、Low 预取与主 Switch 全部挡死。
            drop(sess.gate_permit.take());
            if sess.vidx < 0 || sess.vctx.is_null() {
                shared.set_err("无视频流");
                sess.close();
                if tries >= max_tries {
                    break;
                }
                sleep_checked(&shared, backoff(if ext_mode { 0 } else { attempt }));
                attempt = attempt.saturating_add(1);
                url_idx = url_idx.wrapping_add(1);
                continue;
            }
            let path = url.split('?').next().unwrap_or("").to_ascii_lowercase();
            let proto = if path.contains(".m3u8") { "HLS" } else { "FLV" };
            let vc = sess.vcodec_name.to_ascii_lowercase();
            let codec = match vc.as_str() {
                "h264" | "avc" | "avc1" => "H264".to_string(),
                "hevc" | "h265" => "HEVC".to_string(),
                other => other.to_ascii_uppercase(),
            };
            let fps = if sess.fps_num > 0 && sess.fps_den > 0 {
                sess.fps_num as f32 / sess.fps_den as f32
            } else {
                0.0
            };
            shared.set_meta(PaneDiagMeta {
                proto: proto.to_string(),
                codec,
                profile: sess.profile,
                width: sess.width.max(0) as u32,
                height: sess.height.max(0) as u32,
                fps,
            });
            ever_played = true;
            shared.set_err("");
            shared.state.store(STATE_PLAYING, Ordering::Release);
            let frames_before = shared.frames.load(Ordering::Relaxed);
            shared.decode_errs.store(0, Ordering::Relaxed);
            shared.decode_us_total.store(0, Ordering::Relaxed);
            shared.decode_us_max.store(0, Ordering::Relaxed);
            shared.decode_pkts.store(0, Ordering::Relaxed);
            shared.q_obs_n.store(0, Ordering::Relaxed);
            shared.q_obs_sum.store(0, Ordering::Relaxed);
            shared.q_obs_max.store(0, Ordering::Relaxed);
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
            if ext_mode {
                if tries >= max_tries {
                    break;
                }
                sleep_checked(&shared, backoff(0));
                url_idx = url_idx.wrapping_add(1);
                continue;
            }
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
        let mut left: Vec<PaneFrame> = shared.queue.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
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

/// 排空视频解码器：每解出一帧就放进 shared.queue（4 帧环形队列，队列满丢最旧并计入 overwrite_drop）。
unsafe fn drain_video(
    f: &'static Ffi,
    shared: &Arc<PaneShared>,
    vctx: Vp,
    tex_w: u32,
    tex_h: u32,
    tb_num: i32,
    tb_den: i32,
    spare: &mut Vp,
    last_vid: &mut Instant,
    last_pts: &mut i64,
    fps_fallback: f32,
    dec_us: &mut u64,
) -> Result<(), String> {
    loop {
        let c = take_container(f, shared, spare);
        if c.is_null() {
            return Err("av_frame_alloc failed".into());
        }
        let t_recv = Instant::now();
        let gr = (f.avcodec_receive_frame)(vctx, c);
        *dec_us = dec_us.saturating_add(t_recv.elapsed().as_micros().min(u64::MAX as u128) as u64);
        if gr < 0 {
            *spare = c;
            if gr != AVERROR_AGAIN {
                shared.decode_errs.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(());
        }
        let fr = frame(c);
        let fw = fr.width.max(0) as u32;
        let fh = fr.height.max(0) as u32;
        let bad = fr.data[0].is_null() || fw == 0 || fh == 0 || fw > tex_w || fh > tex_h || fr.decode_error_flags != 0;
        if bad {
            shared.decode_errs.fetch_add(1, Ordering::Relaxed);
            (f.av_frame_unref)(c);
            *spare = c;
            continue;
        }
        let ts = fr.best_effort_timestamp;
        let pts_us = if ts != i64::MIN && tb_num > 0 && tb_den > 0 {
            ((ts as i128) * (tb_num as i128) * 1_000_000i128 / (tb_den as i128)) as i64
        } else {
            let step = if fps_fallback > 1.0 { (1_000_000.0 / fps_fallback) as i64 } else { 40_000 };
            *last_pts + step
        };
        *last_pts = pts_us;
        let pf = PaneFrame {
            frm: c,
            data0: fr.data[0] as Vp,
            slice: fr.data[1] as usize as i64 as u32,
            fw,
            fh,
            tex_w,
            tex_h,
            cs: fr.colorspace,
            cr: fr.color_range,
            pts_us,
        };
        let cap = shared.queue_cap.load(Ordering::Relaxed).max(1) as usize;
        let mut waited_ms: u64 = 0;
        let dropped = loop {
            let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.len() < cap {
                q.push_back(pf);
                break None;
            }
            if waited_ms >= 240 || shared.stop.load(Ordering::Relaxed) {
                let old = q.pop_front();
                q.push_back(pf);
                break old;
            }
            drop(q);
            std::thread::sleep(Duration::from_millis(1));
            waited_ms += 1;
        };
        if let Some(old) = dropped {
            shared.overwritten.fetch_add(1, Ordering::Relaxed);
            (f.av_frame_unref)(old.frm);
            shared.recycle.lock().unwrap_or_else(|e| e.into_inner()).push(old);
        }
        shared.frames.fetch_add(1, Ordering::Relaxed);
        shared.touch_frame();
        *last_vid = Instant::now();
    }
}

unsafe fn drain_audio(
    f: &'static Ffi,
    shared: &PaneShared,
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
                    shared.audio_pushed.fetch_add(1, Ordering::Relaxed);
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
    let tb_num = s.tb_num;
    let tb_den = s.tb_den;
    let fps_fallback = if s.fps_num > 0 && s.fps_den > 0 { s.fps_num as f32 / s.fps_den as f32 } else { 30.0 };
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
    let mut last_pts: i64 = 0;
    let mut last_pkt_at: Option<Instant> = None;
    let mut last_audio_check = Instant::now();
    let mut aud_err_logged = false;

    let res: Result<(), String> = loop {
        if shared.stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        {
            let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            while q.len() > PANE_QUEUE_TARGET && !shared.stop.load(Ordering::Relaxed) {
                let waited = shared.queue_cv.wait_timeout(q, Duration::from_millis(50));
                q = match waited {
                    Ok((g, _)) => g,
                    Err(e) => e.into_inner().0,
                };
            }
        }
        let r = (f.av_read_frame)(pctx, pkt);
        if r < 0 {
            if r == AVERROR_EOF {
                break Err("直播流结束".into());
            }
            break Err(format!("读流失败: {}", f.err_str(r)));
        }
        let pkt_at = Instant::now();
        if let Some(prev) = last_pkt_at {
            let gap_us = pkt_at.duration_since(prev).as_micros().min(u64::MAX as u128) as u64;
            shared.read_gap_max_us.fetch_max(gap_us, Ordering::Relaxed);
        }
        last_pkt_at = Some(pkt_at);
        let pkt_bytes = packet(pkt).size.max(0) as u64;
        if pkt_bytes > 0 {
            shared.bytes.fetch_add(pkt_bytes, Ordering::Relaxed);
        }
        let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        shared.last_read_ms.store(now_ms, Ordering::Relaxed);
        let pi = packet(pkt).stream_index;
        if pi == vidx {
            let mut dec_us: u64 = 0;
            let t_send = Instant::now();
            let mut sr = (f.avcodec_send_packet)(vctx, pkt);
            dec_us = dec_us.saturating_add(t_send.elapsed().as_micros().min(u64::MAX as u128) as u64);
            if sr == AVERROR_AGAIN {
                if let Err(e) = drain_video(f, shared, vctx, tex_w, tex_h, tb_num, tb_den, &mut spare_v, &mut last_vid, &mut last_pts, fps_fallback, &mut dec_us) {
                    (f.av_packet_unref)(pkt);
                    break Err(e);
                }
                let t_send = Instant::now();
                sr = (f.avcodec_send_packet)(vctx, pkt);
                dec_us = dec_us.saturating_add(t_send.elapsed().as_micros().min(u64::MAX as u128) as u64);
            }
            if sr < 0 && sr != AVERROR_AGAIN {
                shared.decode_errs.fetch_add(1, Ordering::Relaxed);
            }
            if let Err(e) = drain_video(f, shared, vctx, tex_w, tex_h, tb_num, tb_den, &mut spare_v, &mut last_vid, &mut last_pts, fps_fallback, &mut dec_us) {
                (f.av_packet_unref)(pkt);
                break Err(e);
            }
            shared.decode_us_total.fetch_add(dec_us, Ordering::Relaxed);
            shared.decode_us_max.fetch_max(dec_us, Ordering::Relaxed);
            shared.decode_pkts.fetch_add(1, Ordering::Relaxed);
        } else if pi == aidx && !actx.is_null() {
            let want = shared.audio_on.load(Ordering::Relaxed);
            if want {
                let mut sr = (f.avcodec_send_packet)(actx, pkt);
                if sr == AVERROR_AGAIN {
                    drain_audio(f, shared, actx, afrm, &mut pcm, &mut engine, &mut audio_pts_us);
                    sr = (f.avcodec_send_packet)(actx, pkt);
                }
                let _ = sr;
                drain_audio(f, shared, actx, afrm, &mut pcm, &mut engine, &mut audio_pts_us);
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
                        logln!("[live_multi] audio engine started rate={}", sample_rate);
                        engine = Some(e);
                        shared.audio_underruns.store(0, Ordering::Relaxed);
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
                shared.audio_underruns.store(e.shared.underruns.load(Ordering::Relaxed), Ordering::Relaxed);
            }
        }
        if let Some(e) = engine.as_ref() {
            shared.audio_underruns.store(e.shared.underruns.load(Ordering::Relaxed), Ordering::Relaxed);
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