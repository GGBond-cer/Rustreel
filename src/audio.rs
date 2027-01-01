//! WASAPI shared-mode render engine (M0).
//!
//! Threading model: a dedicated audio thread owns the WASAPI client and keeps the endpoint fed
//! from a PCM ring buffer (interleaved stereo f32). The decoder thread pushes converted PCM and
//! reads the *audio clock* (IAudioClock::GetPosition) as the master playback clock.
//!
//! Stream format: we open the engine with the decoder's own sample rate (float32 stereo) and
//! let the audio engine convert with AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | SRC_DEFAULT_QUALITY
//! (swresample-6.dll ships only as avcodec's internal link dependency and is never called;
//! WASAPI does the rate conversion, so no resampling on our side).
//!
//! Clock model:
//!   master_media_us = anchor_media_us + (device_pos_us - anchor_pos_us)
//! The anchor pair is (re)set whenever a new generation starts (open/seek/reconnect): the first
//! PCM block pushed after `reset()` carries its media PTS, the audio thread starts the device
//! from a Reset() position and anchors the clock to that PTS. Volume is applied when copying
//! into the endpoint buffer. Pause freezes the clock and stops feeding the device.
//! M5: when the ring is empty while playing, a small 20 ms silence cushion is kept queued so the
//! shared-mode endpoint clock keeps advancing instead of freezing (a frozen GetPosition is a
//! starvation artifact, not a device failure). Underruns are counted once per starvation episode.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{GUID, HRESULT, Interface, IUnknown, PCWSTR};
use windows::Win32::Foundation::E_NOINTERFACE;
use windows::Win32::Media::Audio::{
    eConsole, eRender, EDataFlow, ERole, IAudioClient, IAudioClock, IAudioRenderClient, IMMDevice,
    IMMDeviceEnumerator, IMMNotificationClient, MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

use crate::loudness::{
    DspChunkStats, LoudnessAtomics, LoudnessDsp, LoudnessMeter, LoudnessParams, LoudnessSnapshot,
    LoudnessStart, TrackContext,
};

pub const NO_CLOCK: i64 = i64::MIN;

struct RingState {
    buf: VecDeque<f32>, // interleaved stereo f32 (2 values per frame)
    gen: u32,
    pending_start_us: Option<i64>,
    /// Media PTS of the sample currently at the head of `buf` (advanced as the audio thread
    /// drains frames); lets a mid-stream re-buffer re-anchor at the next unplayed sample.
    head_pts_us: Option<i64>,
}

pub struct AudioShared {
    ring: Mutex<RingState>,
    gen: AtomicU32,
    /// media time (microseconds) the device is playing right now; NO_CLOCK until anchored.
    master_us: AtomicI64,
    /// Minimum ring fill (milliseconds) required before the next anchor after a reset (one-shot).
    /// A live reconnect resumes at the live edge where the new connection delivers audio
    /// just-in-time with no CDN-burst headroom; anchoring on the bare first block left the ring
    /// at 0-60 ms and every later video frame 70-100 ms late (dropped_late storm). Waiting for
    /// the ring to hold this cushion before starting the endpoint reproduces the ~190 ms
    /// headroom of a cold start, with the audio content and master clock still aligned.
    prebuffer_ms: AtomicI64,
    /// `(master_us, audio_now_us())` sampled together under one lock. 1.0.25: the pacing
    /// extrapolator used to read `master_us` and `master_wall_us` as two independent atomics;
    /// a publish between the two loads produced a torn pair and ±10 ms jumps in the smooth
    /// clock (HUD p95 38 ms, occasional 5 ms early/late frames). Keep the pair consistent.
    clock_pair: Mutex<(i64, u64, f32)>,
    dev_pos_us: AtomicI64,
    paused: AtomicBool,
    /// True while the engine is re-buffering (ring ran low/dry in live-reconnect mode): the
    /// master is frozen and callers should drop incoming video frames / keep reading packets.
    rebuffering: AtomicBool,
    /// One-shot request from the presenter to start a re-buffer (see `request_rebuffer`).
    rebuffer_req: AtomicBool,
    volume: AtomicU32, // f32 bits
    /// 音量均衡（响度归一）开关：默认关，由 Shell 按用户偏好打开
    normalize: AtomicBool,
    speed: AtomicU32,  // playback rate (f32 bits), clock slope = speed
    stop: AtomicBool,
    /// 响度共享原子量（音频线程只碰原子量与本地 `LoudnessDsp`）
    loudness: LoudnessAtomics,
    /// BS.1770 响度估计器：只在非音频线程（push 调用方 / 设置开关 / UI 日志）加锁访问，音频线程绝不碰它
    loudness_meter: Mutex<LoudnessMeter>,
    // diagnostics
    pub stream_rate: u32,
    pub buf_frames: AtomicU32,
    /// Diagnostics: frames currently queued in the endpoint ahead of the play cursor.
    pub pad_frames: AtomicU32,
    pub clock_freq: AtomicU64,
    pub frames_written: AtomicU64,
    /// P1-11 看门狗口径：真正从 PCM 环取出并写入端点的非静音（非填充）帧数；
    /// 与 `frames_written` 不同，静音 padding 不计入。
    pub real_pcm_frames: AtomicU64,
    /// 连续音频欠载（开始填充静音后尚未恢复缓冲垫）已持续的毫秒数；0=健康。
    pub underrun_streak_ms: AtomicU64,
    pub underruns: AtomicU64,
    pub ring_drops: AtomicU64,
    pub resets: AtomicU64,
    pub anchor_us: AtomicI64,
    pub info: Mutex<String>,
    pub err: Mutex<Option<String>>,
}

pub struct AudioEngine {
    pub shared: Arc<AudioShared>,
    th: Option<JoinHandle<()>>,
}

const MAX_RING_FRAMES: usize = 48_000 * 4; // 4 s ceiling (stereo frames)

impl AudioEngine {
    /// Spawn the audio thread. `stream_rate` = decoder sample rate (Hz); output is always stereo f32.
    pub fn start(stream_rate: u32) -> Result<AudioEngine, String> {
        if stream_rate < 8000 || stream_rate > 192000 {
            return Err(format!("bad audio stream rate {}", stream_rate));
        }
        let shared = Arc::new(AudioShared {
            ring: Mutex::new(RingState { buf: VecDeque::new(), gen: 0, pending_start_us: None, head_pts_us: None }),
            gen: AtomicU32::new(0),
            master_us: AtomicI64::new(NO_CLOCK),
            prebuffer_ms: AtomicI64::new(0),
            clock_pair: Mutex::new((NO_CLOCK, 0, 1.0)),
            dev_pos_us: AtomicI64::new(0),
            paused: AtomicBool::new(false),
            rebuffering: AtomicBool::new(false),
            rebuffer_req: AtomicBool::new(false),
            volume: AtomicU32::new(1.0f32.to_bits()),
            normalize: AtomicBool::new(false),
            speed: AtomicU32::new(1.0f32.to_bits()),
            stop: AtomicBool::new(false),
            loudness: LoudnessAtomics::new(),
            loudness_meter: Mutex::new(LoudnessMeter::new(stream_rate, crate::loudness::global_store())),
            stream_rate,
            buf_frames: AtomicU32::new(0),
            pad_frames: AtomicU32::new(0),
            clock_freq: AtomicU64::new(0),
            frames_written: AtomicU64::new(0),
            real_pcm_frames: AtomicU64::new(0),
            underrun_streak_ms: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            ring_drops: AtomicU64::new(0),
            resets: AtomicU64::new(0),
            anchor_us: AtomicI64::new(NO_CLOCK),
            info: Mutex::new(String::new()),
            err: Mutex::new(None),
        });
        let sh = shared.clone();
        let th = std::thread::Builder::new()
            .name("wasapi-audio".into())
            .spawn(move || audio_thread(sh))
            .map_err(|e| format!("spawn audio thread: {}", e))?;
        Ok(AudioEngine { shared, th: Some(th) })
    }

    pub fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }

    /// Flush the ring and invalidate the clock; the next pushed block re-anchors the timeline.
    pub fn reset(&self) {
        self.shared.prebuffer_ms.store(0, Ordering::Release);
        self.flush_gen();
    }

    /// Flush the ring, invalidate the clock, and require the ring to hold at least
    /// `prebuffer_ms` of audio before anchoring (persistent until the next `reset()`).
    /// Used after a live reconnect: the fresh connection delivers just-in-time from the live
    /// edge, so waiting for a cushion before starting playback restores the ~190 ms headroom a
    /// cold start gets from the CDN burst. If the ring later runs dry again, the engine freezes
    /// the master and re-buffers to the same threshold instead of padding silence.
    pub fn reset_with_prebuffer_ms(&self, prebuffer_ms: i64) {
        self.shared.prebuffer_ms.store(prebuffer_ms.max(0), Ordering::Release);
        self.flush_gen();
    }

    /// Change the anchor prebuffer gate without flushing the ring (used to release a wait
    /// that timed out: the engine then anchors on whatever the ring holds).
    pub fn set_prebuffer_ms(&self, prebuffer_ms: i64) {
        self.shared.prebuffer_ms.store(prebuffer_ms.max(0), Ordering::Release);
    }

    fn flush_gen(&self) {
        {
            let mut r = self.shared.ring.lock().unwrap();
            r.buf.clear();
            r.pending_start_us = None;
            r.head_pts_us = None;
            r.gen = self.shared.gen.load(Ordering::Acquire).wrapping_add(1);
        }
        self.shared.gen.fetch_add(1, Ordering::AcqRel);
        set_clock_pair(&self.shared, NO_CLOCK, 0);
        self.shared.resets.fetch_add(1, Ordering::Relaxed);
    }

    /// Push interleaved stereo f32. `first_frame_media_us` = media PTS of the first sample (used
    /// to anchor the clock if this is the first block after `reset`).
    pub fn push(&self, samples: &[f32], first_frame_media_us: i64) {
        self.push_inner(samples, first_frame_media_us, true);
    }

    /// 引擎重建时抢救的环内 PCM：这些帧在推入旧引擎时已计入响度测量，不重复喂测量器。
    pub(crate) fn push_salvaged(&self, samples: &[f32], first_frame_media_us: i64) {
        self.push_inner(samples, first_frame_media_us, false);
    }

    fn push_inner(&self, samples: &[f32], first_frame_media_us: i64, measure: bool) {
        let frames = samples.len() / 2;
        if frames == 0 {
            return;
        }
        {
            let mut r = self.shared.ring.lock().unwrap();
            if r.gen != self.shared.gen.load(Ordering::Acquire) {
                // reset() raced us: drop stale block
                return;
            }
            if r.buf.is_empty() {
                // Head of the ring = this block; used to anchor the clock (first block after reset,
                // or the first block after a live-reconnect re-buffer drained the ring).
                r.pending_start_us = Some(first_frame_media_us);
                r.head_pts_us = Some(first_frame_media_us);
            }
            let cur_frames = r.buf.len() / 2;
            if cur_frames + frames > MAX_RING_FRAMES {
                self.shared.ring_drops.fetch_add((cur_frames + frames - MAX_RING_FRAMES) as u64, Ordering::Relaxed);
                return;
            }
            r.buf.extend(samples.iter().copied());
        }
        // 响度测量在 push 调用方线程做（绝不进 WASAPI 音频线程）；关闭开关时连 meter 锁都不拿，
        // 且不嵌套持有 ring 锁（ring 锁已释放后才拿 meter 锁，避免任何锁序反转）。
        if measure && self.shared.normalize.load(Ordering::Relaxed) {
            let speed = f32::from_bits(self.shared.speed.load(Ordering::Relaxed));
            if let Ok(mut m) = self.shared.loudness_meter.lock() {
                m.push_pcm(samples, first_frame_media_us, speed, &self.shared.loudness);
            }
        }
    }

    pub fn set_paused(&self, p: bool) {
        let was = self.shared.paused.swap(p, Ordering::AcqRel);
        if !p && was {
            // Restart interpolation from the frozen master time at the moment of resume.
            let mut g = self.shared.clock_pair.lock().unwrap();
            if g.0 != NO_CLOCK {
                g.1 = audio_now_us();
            }
        }
    }

    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Acquire)
    }

    /// True while the engine freezes the master to re-buffer after the live cushion ran low.
    pub fn is_rebuffering(&self) -> bool {
        self.shared.rebuffering.load(Ordering::Acquire)
    }

    /// PTS (µs) of the oldest undelivered audio frame in the ring, if any.
    pub fn head_pts_us(&self) -> Option<i64> {
        self.shared.ring.lock().unwrap().head_pts_us
    }

    /// Ask the audio thread to freeze the master and re-buffer up to the prebuffer gate.
    /// Only effective in live-reconnect cushion mode (`prebuffer_ms > 0`). Returns true when
    /// the request was accepted (caller may then hold the frame instead of counting it late).
    pub fn request_rebuffer(&self) -> bool {
        if self.shared.prebuffer_ms.load(Ordering::Acquire) > 0 && !self.is_rebuffering() {
            self.shared.rebuffer_req.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    pub fn set_volume(&self, v: f32) {
        self.shared.volume.store(v.clamp(0.0, 1.5).to_bits(), Ordering::Relaxed);
    }

    /// 音量均衡（响度归一）开关：80 ms 平滑叠化即时生效（关态淡出回 0 dB 原声、不削波），
    /// 打开即采用记忆固定增益或从当前 0 dB 收敛；重复调用同值幂等（拖动音量滑块不会重置估计）。
    pub fn set_normalize(&self, on: bool) {
        let prev = self.shared.normalize.swap(on, Ordering::Release);
        if prev != on {
            if let Ok(mut m) = self.shared.loudness_meter.lock() {
                m.set_enabled(on, &self.shared.loudness);
            }
        }
    }

    /// 配置当前音轨上下文（作品/直播间/图文音乐）与起步策略；在引擎 push 新曲目前调用。
    pub fn configure_loudness(&self, ctx: TrackContext, start: LoudnessStart) {
        if let Ok(mut m) = self.shared.loudness_meter.lock() {
            m.configure(ctx, start, &self.shared.loudness);
        }
    }

    /// seek：清响度测量段，保留当前平滑增益，不跳回 0 dB。
    pub fn notify_seek_loudness(&self) {
        if let Ok(mut m) = self.shared.loudness_meter.lock() {
            m.on_seek();
        }
    }

    /// 播放自然结束时结算覆盖率并尝试写入固定增益缓存（覆盖率 ≥80% 才持久化）。
    pub fn finish_loudness(&self) {
        if let Ok(mut m) = self.shared.loudness_meter.lock() {
            m.finish(&self.shared.loudness);
        }
    }

    pub fn current_loudness_gain_db(&self) -> f32 {
        self.shared.loudness.applied_gain_db()
    }

    /// UI 线程每秒诊断快照：meter 用 try_lock（不卡 UI、不阻塞音频线程），窗口最大 GR 原子读取。
    pub fn loudness_log_snapshot(&self) -> Option<LoudnessSnapshot> {
        if let Ok(m) = self.shared.loudness_meter.try_lock() {
            let gr = self.shared.loudness.take_window_gr_db();
            let gain = self.shared.loudness.applied_gain_db();
            Some(m.snapshot(self.shared.normalize.load(Ordering::Relaxed), gain, gr, &self.shared.loudness))
        } else {
            None
        }
    }

    pub fn set_speed(&self, s: f32) {
        self.shared.speed.store(s.clamp(0.5, 4.0).to_bits(), Ordering::Relaxed);
    }

    /// Current master media time in microseconds, or None if the clock is not anchored yet.
    /// This is the raw WASAPI-derived value (updated in ~10 ms steps); use it for stall
    /// detection so a frozen device clock is still observable.
    pub fn master_us(&self) -> Option<i64> {
        let m = self.shared.master_us.load(Ordering::Acquire);
        if m == NO_CLOCK { None } else { Some(m) }
    }

    /// Smooth master media time for frame pacing: extrapolates the latest device-clock sample
    /// with the monotonic wall clock. WASAPI's shared-mode position only steps on the audio
    /// engine period (~10 ms); using it directly quantizes video presentation intervals to
    /// 10-20 ms (30 fps p95 45 ms / max 48 ms). Extrapolation is clamped to 50 ms so a real
    /// audio stall still stops the video clock before the watchdog restarts the engine.
    pub fn master_us_smooth(&self) -> Option<i64> {
        let (m, t, slope) = *self.shared.clock_pair.lock().unwrap();
        if m == NO_CLOCK {
            return None;
        }
        if self.shared.paused.load(Ordering::Acquire) {
            return Some(m);
        }
        if t == 0 {
            return Some(m);
        }
        let dt_us = audio_now_us().saturating_sub(t).min(50_000) as f64;
        let speed = if slope > 0.0 { slope } else { f32::from_bits(self.shared.speed.load(Ordering::Relaxed)) } as f64;
        Some(m + (dt_us * speed) as i64)
    }

    pub fn ring_ms(&self) -> f32 {
        let r = self.shared.ring.lock().unwrap();
        (r.buf.len() / 2) as f32 * 1000.0 / self.shared.stream_rate as f32
    }

    /// P1-11 看门狗真实进展信号：从 PCM 环取出并写入端点的非静音帧累计数。
    pub fn real_pcm_frames(&self) -> u64 {
        self.shared.real_pcm_frames.load(Ordering::Relaxed)
    }

    /// 连续音频欠载毫秒数：静音填充开始后计时，直到 PCM 环重新攒回恢复水位、
    /// 暂停/切换/重缓冲/重置才清零。零星 23ms 包不足以清零。
    pub fn underrun_streak_ms(&self) -> u64 {
        self.shared.underrun_streak_ms.load(Ordering::Relaxed)
    }

    /// Diagnostics: frames currently queued in the endpoint ahead of the play cursor (ms).
    pub fn pad_ms(&self) -> f32 {
        self.shared.pad_frames.load(Ordering::Relaxed) as f32 * 1000.0 / self.shared.stream_rate as f32
    }

    /// Salvage queued PCM (and its pending start PTS) before tearing down an engine on restart.
    pub fn take_ring(&self) -> (Vec<f32>, Option<i64>) {
        let mut r = self.shared.ring.lock().unwrap();
        let samples: Vec<f32> = r.buf.drain(..).collect();
        let start = r.head_pts_us.take().or_else(|| r.pending_start_us.take());
        r.pending_start_us = None;
        r.head_pts_us = None;
        (samples, start)
    }

    pub fn error(&self) -> Option<String> {
        self.shared.err.lock().unwrap().clone()
    }

    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        // Detach instead of join: if the audio thread is wedged inside a WASAPI call a join would
        // hang the caller forever. The thread exits on its own once the call returns.
        let _ = self.th.take();
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

// ------------------------------------------------------------------ 音量均衡（响度归一）
// 新实现位于 `src/loudness.rs`：BS.1770 / EBU R128 的 LUFS（Integrated + Short-term）测量在
// push 调用方线程，音频线程只跑 `LoudnessDsp`（慢整体增益限速 + 8 ms 前瞻真峰值保险限幅，
// 最大本级衰减 6 dB，超出部分由整体增益微调承担，绝不逐样本硬削波）。开/关共用同一条
// 固定长度前瞻 FIFO，起播预充 D 帧并丢弃预卷静音，主时钟仍锚定原始首帧 PTS，零额外音画延迟。

impl AudioShared {
    fn fail(&self, msg: String) {
        *self.err.lock().unwrap() = Some(msg);
    }
}

fn atrace_on() -> bool {
    std::env::var_os("DY_TRACE").is_some()
}

/// Monotonic microsecond timestamp shared by the audio thread's clock publication and the
/// render thread's interpolation.
fn audio_now_us() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// Publish the raw master timestamp and remember when it was sampled. `force_wall` is used
/// when the mapping changes (anchor/resume/speed-change/endpoint rebuild) so the interpolator
/// starts from a fresh time base even if the media time value itself did not change.
fn set_clock_pair(sh: &AudioShared, media_us: i64, wall_us: u64) {
    let mut g = sh.clock_pair.lock().unwrap();
    *g = (media_us, wall_us, 1.0);
    sh.master_us.store(media_us, Ordering::Release);
}

fn publish_master_rate(sh: &AudioShared, media_us: i64, force_wall: bool, slope: f32) {
    let mut g = sh.clock_pair.lock().unwrap();
    if media_us == NO_CLOCK {
        *g = (NO_CLOCK, 0, 1.0);
        sh.master_us.store(NO_CLOCK, Ordering::Release);
        return;
    }
    let slope = if slope > 0.0 { slope } else { 1.0 };
    if force_wall || g.0 != media_us {
        *g = (media_us, audio_now_us(), slope);
    } else if (g.2 - slope).abs() > 1e-4 {
        g.2 = slope;
    }
    sh.master_us.store(media_us, Ordering::Release);
}

fn publish_master(sh: &AudioShared, media_us: i64, force_wall: bool) {
    let slope = f32::from_bits(sh.speed.load(Ordering::Relaxed));
    publish_master_rate(sh, media_us, force_wall, slope);
}

fn get_pos_us(clock: &IAudioClock, freq: u64) -> i64 {
    let mut pos: u64 = 0;
    unsafe {
        if clock.GetPosition(&mut pos, None).is_err() {
            return 0;
        }
    }
    if freq == 0 { 0 } else { (pos as u128 * 1_000_000u128 / freq as u128) as i64 }
}

fn audio_thread(sh: Arc<AudioShared>) {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.0 < 0 {
            sh.fail(format!("CoInitializeEx: 0x{:08x}", hr.0));
            return;
        }
        let enumerator: IMMDeviceEnumerator =
            match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                Ok(e) => e,
                Err(e) => {
                    sh.fail(format!("CoCreateInstance(MMDeviceEnumerator): {}", e));
                    CoUninitialize();
                    return;
                }
            };
        match audio_init(&sh, &enumerator) {
            Ok(client) => audio_loop(&sh, client, enumerator),
            Err(e) => sh.fail(e),
        }
        CoUninitialize();
    }
}

struct Engine {
    client: IAudioClient,
    render: IAudioRenderClient,
    clock: IAudioClock,
    buf_frames: u32,
    freq: u64,
    /// WASAPI endpoint id this client is bound to; compared against the current default
    /// render endpoint so we can follow Windows output-device switches.
    device_id: String,
}

// ---- P1-2: event-driven default render endpoint tracking (IMMNotificationClient) ----
// The COM callback runs on a Windows MMDevice thread and must stay trivial: it only raises a
// wake flag. All WASAPI client rebuilding still happens on the audio loop thread, which also
// keeps the existing 250 ms polling probe as a fallback if registration fails or an event is lost.

static EP_NOTIFY_WAKE: AtomicBool = AtomicBool::new(false);

#[repr(C)]
struct EndpointNotifyVtbl {
    qi: unsafe extern "system" fn(*mut core::ffi::c_void, *const GUID, *mut *mut core::ffi::c_void) -> HRESULT,
    addref: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    on_device_state_changed:
        unsafe extern "system" fn(*mut core::ffi::c_void, PCWSTR, DEVICE_STATE) -> HRESULT,
    on_device_added: unsafe extern "system" fn(*mut core::ffi::c_void, PCWSTR) -> HRESULT,
    on_device_removed: unsafe extern "system" fn(*mut core::ffi::c_void, PCWSTR) -> HRESULT,
    on_default_device_changed:
        unsafe extern "system" fn(*mut core::ffi::c_void, EDataFlow, ERole, PCWSTR) -> HRESULT,
    on_property_value_changed:
        unsafe extern "system" fn(*mut core::ffi::c_void, PCWSTR, PROPERTYKEY) -> HRESULT,
}

#[repr(C)]
struct EndpointNotifyObj {
    lpvtbl: *const EndpointNotifyVtbl,
}
// The object is immutable and lives for the whole process; callbacks only touch atomics.
unsafe impl Sync for EndpointNotifyObj {}

unsafe extern "system" fn ep_notify_qi(
    this: *mut core::ffi::c_void,
    iid: *const GUID,
    out: *mut *mut core::ffi::c_void,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return HRESULT(0x80004003u32 as i32); // E_POINTER
    }
    let iid = &*iid;
    if *iid == <IMMNotificationClient as Interface>::IID || *iid == <IUnknown as Interface>::IID {
        *out = this;
        ep_notify_addref(this);
        HRESULT(0)
    } else {
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}
unsafe extern "system" fn ep_notify_addref(_this: *mut core::ffi::c_void) -> u32 {
    1
}
unsafe extern "system" fn ep_notify_release(_this: *mut core::ffi::c_void) -> u32 {
    1
}
unsafe extern "system" fn ep_notify_state_changed(
    _this: *mut core::ffi::c_void,
    _id: PCWSTR,
    _state: DEVICE_STATE,
) -> HRESULT {
    EP_NOTIFY_WAKE.store(true, Ordering::Release);
    HRESULT(0)
}
unsafe extern "system" fn ep_notify_added(
    _this: *mut core::ffi::c_void,
    _id: PCWSTR,
) -> HRESULT {
    EP_NOTIFY_WAKE.store(true, Ordering::Release);
    HRESULT(0)
}
unsafe extern "system" fn ep_notify_removed(
    _this: *mut core::ffi::c_void,
    _id: PCWSTR,
) -> HRESULT {
    EP_NOTIFY_WAKE.store(true, Ordering::Release);
    HRESULT(0)
}
unsafe extern "system" fn ep_notify_default_changed(
    _this: *mut core::ffi::c_void,
    flow: EDataFlow,
    _role: ERole,
    _id: PCWSTR,
) -> HRESULT {
    if flow == eRender {
        EP_NOTIFY_WAKE.store(true, Ordering::Release);
    }
    HRESULT(0)
}
unsafe extern "system" fn ep_notify_property_changed(
    _this: *mut core::ffi::c_void,
    _id: PCWSTR,
    _key: PROPERTYKEY,
) -> HRESULT {
    // Windows calls this slot during endpoint switches/property refreshes. Leaving it as a
    // null pointer made MMDevAPI jump to address 0 (0xc0000005) when the default output changed.
    EP_NOTIFY_WAKE.store(true, Ordering::Release);
    HRESULT(0)
}

static ENDPOINT_NOTIFY_VTBL: EndpointNotifyVtbl = EndpointNotifyVtbl {
    qi: ep_notify_qi,
    addref: ep_notify_addref,
    release: ep_notify_release,
    on_device_state_changed: ep_notify_state_changed,
    on_device_added: ep_notify_added,
    on_device_removed: ep_notify_removed,
    on_default_device_changed: ep_notify_default_changed,
    on_property_value_changed: ep_notify_property_changed,
};
static ENDPOINT_NOTIFY_OBJ: EndpointNotifyObj = EndpointNotifyObj { lpvtbl: &ENDPOINT_NOTIFY_VTBL };

/// Register the static notification sink. Returns the COM interface view we must pass back to
/// UnregisterEndpointNotificationCallback on shutdown.
unsafe fn register_endpoint_notify(
    enumerator: &IMMDeviceEnumerator,
) -> Option<IMMNotificationClient> {
    EP_NOTIFY_WAKE.store(false, Ordering::Release);
    let raw = &ENDPOINT_NOTIFY_OBJ as *const EndpointNotifyObj as *mut core::ffi::c_void;
    let client: IMMNotificationClient = Interface::from_raw(raw);
    match enumerator.RegisterEndpointNotificationCallback(&client) {
        Ok(()) => {
            crate::logln!("[audio] endpoint notify registered (IMMNotificationClient, event-driven + 250ms poll fallback)");
            Some(client)
        }
        Err(e) => {
            crate::logln!(
                "[audio] endpoint notify register failed: {} (keep 250ms polling fallback)",
                e
            );
            None
        }
    }
}

unsafe fn endpoint_id(device: &IMMDevice) -> Result<String, String> {
    let pw = device.GetId().map_err(|e| format!("IMMDevice::GetId: {}", e))?;
    let s = pw.to_string().map_err(|e| format!("IMMDevice::GetId decode: {}", e));
    CoTaskMemFree(Some(pw.0 as *const core::ffi::c_void));
    s
}

/// Current default render endpoint id, or None if Windows is mid-switch / no device exists.
unsafe fn default_render_endpoint_id(enumerator: &IMMDeviceEnumerator) -> Option<String> {
    let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
    endpoint_id(&device).ok()
}

unsafe fn audio_init(sh: &AudioShared, enumerator: &IMMDeviceEnumerator) -> Result<Engine, String> {
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .map_err(|e| format!("GetDefaultAudioEndpoint: {}", e))?;
    let device_id = endpoint_id(&device)?;
    let client: IAudioClient = device
        .Activate(CLSCTX_ALL, None)
        .map_err(|e| format!("IMMDevice::Activate(IAudioClient): {}", e))?;
    let rate = sh.stream_rate;
    // WAVE_FORMAT_IEEE_FLOAT (3), stereo, f32
    let fmt = WAVEFORMATEX {
        wFormatTag: 3,
        nChannels: 2,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    // 200 ms shared-mode buffer; engine converts rate/format for us.
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    client
        .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &fmt, None)
        .map_err(|e| format!("IAudioClient::Initialize(rate={}): {}", rate, e))?;
    let buf_frames = client.GetBufferSize().map_err(|e| format!("GetBufferSize: {}", e))?;
    let render: IAudioRenderClient = client.GetService().map_err(|e| format!("GetService(Render): {}", e))?;
    let clock: IAudioClock = client.GetService().map_err(|e| format!("GetService(Clock): {}", e))?;
    let freq = clock.GetFrequency().map_err(|e| format!("IAudioClock::GetFrequency: {}", e))?;
    sh.buf_frames.store(buf_frames, Ordering::Relaxed);
    sh.clock_freq.store(freq, Ordering::Relaxed);
    {
        let mut info = sh.info.lock().unwrap();
        *info = format!(
            "wasapi shared: stream_rate={} Hz stereo f32, endpoint_buffer={} frames ({} ms), device_clock_freq={} Hz, AUTOCONVERTPCM|SRC_DEFAULT_QUALITY",
            rate,
            buf_frames,
            buf_frames as f64 * 1000.0 / rate as f64,
            freq
        );
    }
    Ok(Engine { client, render, clock, buf_frames, freq, device_id })
}

/// 连续欠载的恢复水位（ms）：欠载开始后，只有 PCM 环重新攒回该缓冲垫才结束本轮欠载；
/// 单个 AAC 帧（约 23ms）或 0.3× 实时滴流不足以清零，避免“持续欠载”被零星包切成碎片。
const STARVE_RECOVER_RING_MS: f32 = 200.0;

/// 连续欠载计时器（纯状态，便于单测）：静音填充开始计时，恢复水位/暂停/切源清零。
#[derive(Default)]
struct StarvationState {
    since: Option<Instant>,
}

impl StarvationState {
    fn reset(&mut self) {
        self.since = None;
    }

    fn on_underflow(&mut self, now: Instant) {
        if self.since.is_none() {
            self.since = Some(now);
        }
    }

    fn on_real_pcm(&mut self, ring_ms: f32) {
        if self.since.is_some() && ring_ms >= STARVE_RECOVER_RING_MS {
            self.since = None;
        }
    }

    fn streak_ms(&self, now: Instant) -> u64 {
        self.since
            .map(|t| now.saturating_duration_since(t).as_millis().min(u64::MAX as u128) as u64)
            .unwrap_or(0)
    }

    fn is_active(&self) -> bool {
        self.since.is_some()
    }
}

unsafe fn audio_loop(sh: &Arc<AudioShared>, mut e: Engine, enumerator: IMMDeviceEnumerator) {
    // P1-2: subscribe to default-endpoint notifications. If registration fails we simply keep
    // the 250 ms polling probe below as the fallback.
    let notify_client = register_endpoint_notify(&enumerator);
    let sim_ms: Option<u64> = std::env::var("RUSTDY_SIMULATE_ENDPOINT_CHANGE_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok());
    let loop_started = Instant::now();
    let mut sim_done = false;
    let mut sim_force_rebuild = false;
    let mut anchored = false;
    let mut anchor_media: i64 = 0;
    let mut anchor_pos_us: i64 = 0;
    let mut rp = RatePipeline::new(sh.stream_rate);
    let mut last_gen: u32 = u32::MAX;
    let mut was_paused = false;
    let mut frozen_master: i64 = NO_CLOCK;
    let mut started = false;
    let mut iter: u64 = 0;
    let mut last_pos: u64 = u64::MAX;
    let mut last_pos_change = Instant::now();
    let mut in_underrun = false;
    let mut starve = StarvationState::default();
    // Live-reconnect re-buffer: master value frozen while the ring refills after running dry.
    let mut rebuffer_frozen: i64 = NO_CLOCK;
    let mut last_endpoint_probe = Instant::now();
    let mut endpoint_rebuild_failed_logged = false;
    let silence_target_frames = (sh.stream_rate / 50).max(2); // 20 ms cushion

    let mut dsp = LoudnessDsp::new(sh.stream_rate);
    let lookahead_frames = dsp.lookahead_frames();
    let init_cap = (e.buf_frames.max(4096) as usize) * 2;
    let mut dsp_in: Vec<f32> = vec![0.0; init_cap];
    let mut dsp_out: Vec<f32> = vec![0.0; init_cap];
    let mut dsp_stats = DspChunkStats::default();
    let mut last_init_seq: u32 = 0;
    let trace = atrace_on();
    let mut last_trace = std::time::Instant::now();
    loop {
        if sh.stop.load(Ordering::Acquire) {
            break;
        }
        iter += 1;

        // ---- follow the Windows default render endpoint ----
        // A WASAPI shared-mode client stays bound to the endpoint it was created on even when
        // the user switches the default output (e.g. headphones -> speakers); audio then keeps
        // playing to the old, inaudible endpoint while other apps move to the new one.
        // P1-2: wake on IMMNotificationClient events (fast path) and still probe every 250 ms as
        // a safety net. Either way the actual rebuild runs here on the audio loop thread.
        if let Some(ms) = sim_ms {
            if !sim_done && loop_started.elapsed().as_millis() as u64 >= ms {
                sim_done = true;
                sim_force_rebuild = true;
                // Hidden acceptance hook: invoke the same COM callback vtable entry Windows calls.
                let this = &ENDPOINT_NOTIFY_OBJ as *const EndpointNotifyObj as *mut core::ffi::c_void;
                let _ = (ENDPOINT_NOTIFY_VTBL.on_default_device_changed)(this, eRender, eConsole, PCWSTR::null());
            }
        }
        let notified = EP_NOTIFY_WAKE.swap(false, Ordering::AcqRel);
        let poll_due = last_endpoint_probe.elapsed() >= Duration::from_millis(250);
        if notified || poll_due {
            last_endpoint_probe = Instant::now();
            if let Some(cur_id) = default_render_endpoint_id(&enumerator) {
                let forced = std::mem::take(&mut sim_force_rebuild);
                if forced || cur_id != e.device_id {
                    let trigger = if notified { "notify" } else { "poll" };
                    match audio_init(sh, &enumerator) {
                        Ok(new_e) => {
                            let was_playing = anchored && started;
                            let old_pos = if was_playing { get_pos_us(&e.clock, e.freq) } else { 0 };
                            let sh_paused = sh.paused.load(Ordering::Acquire);
                            let frozen = was_paused || sh_paused;
                            let old_master = if was_paused && frozen_master != NO_CLOCK {
                                frozen_master
                            } else if was_playing {
                                rp.master_at(old_pos, anchor_pos_us).map(|v| v.0).unwrap_or_else(|| sh.master_us.load(Ordering::Acquire))
                            } else {
                                sh.master_us.load(Ordering::Acquire)
                            };
                            let old_padding = if was_playing { e.client.GetCurrentPadding().unwrap_or(0) } else { 0 };
                            let _ = e.client.Stop();
                            e = new_e;
                            last_pos = u64::MAX;
                            last_pos_change = Instant::now();
                            in_underrun = false;
                            starve.reset();
                            sh.underrun_streak_ms.store(0, Ordering::Relaxed);
                            anchored = false;
                            started = false;
                            if old_master != NO_CLOCK {
                                if frozen {
                                    // Keep the stream paused; resume re-anchors and starts the new client.
                                    frozen_master = old_master;
                                    was_paused = true;
                                    anchor_media = old_master;
                                    anchor_pos_us = 0;
                                    anchored = true;
                                    publish_master(sh, old_master, true);
                                    sh.dev_pos_us.store(0, Ordering::Release);
                                    sh.anchor_us.store(old_master, Ordering::Release);
                                } else {
                                    // Frames still queued in the old endpoint buffer are discarded by Stop().
                                    // Defer to the unified anchor block below in this same loop turn so the
                                    // lookahead FIFO is re-primed from the ring head and the clock anchors
                                    // on the exact first PCM frame the new endpoint will play.
                                    let _ = old_master;
                                    anchored = false;
                                    started = false;
                                }
                            }
                            endpoint_rebuild_failed_logged = false;
                            let state = if frozen {
                                "paused_or_ended_preserved"
                            } else if was_playing {
                                "playing"
                            } else {
                                "idle"
                            };
                            crate::logln!(
                                "[audio] default output endpoint changed trigger={} rebuilt WASAPI client rate={} buffer={}ms state={} old_padding={} frames",
                                trigger,
                                sh.stream_rate,
                                e.buf_frames as f64 * 1000.0 / sh.stream_rate as f64,
                                state,
                                old_padding
                            );
                        }
                        Err(err) => {
                            if !endpoint_rebuild_failed_logged {
                                endpoint_rebuild_failed_logged = true;
                                crate::logln!(
                                    "[audio] default output changed trigger={} but rebuild failed (will retry): {}",
                                    trigger,
                                    err
                                );
                            }
                        }
                    }
                } else {
                    endpoint_rebuild_failed_logged = false;
                }
            }
        }

        let gen = sh.gen.load(Ordering::Acquire);
        if trace && last_trace.elapsed() >= Duration::from_millis(500) {
            last_trace = std::time::Instant::now();
            let mut p: u64 = 0;
            let _ = e.clock.GetPosition(&mut p, None);
            crate::logln!(
                "[atrace] gen={} last_gen={} anchored={} started={} paused={} pos={} dev_pos_us={} master={} anchor_media={} anchor_pos_us={} written={} under={} err={:?}",
                gen, last_gen, anchored, started, sh.paused.load(Ordering::Relaxed), p,
                sh.dev_pos_us.load(Ordering::Relaxed), sh.master_us.load(Ordering::Relaxed),
                anchor_media, anchor_pos_us,
                sh.frames_written.load(Ordering::Relaxed), sh.underruns.load(Ordering::Relaxed),
                *sh.err.lock().unwrap()
            );
        }
        // ---- generation change: flush device stream, wait for new data ----
        if gen != last_gen {
            last_gen = gen;
            let _rs = e.client.Stop();
            let _rr = e.client.Reset();
            started = false;
            anchored = false;
            in_underrun = false;
            starve.reset();
            sh.underrun_streak_ms.store(0, Ordering::Relaxed);
            rebuffer_frozen = NO_CLOCK;
            rp.reset();
            sh.rebuffering.store(false, Ordering::Release);
            sh.rebuffer_req.store(false, Ordering::Release);
            last_pos = u64::MAX;
            last_pos_change = Instant::now();
            set_clock_pair(sh, NO_CLOCK, 0);
            sh.dev_pos_us.store(0, Ordering::Release);
            sh.anchor_us.store(NO_CLOCK, Ordering::Release);
        }
        // ---- pause: freeze clock, stop feeding the endpoint ----
        if sh.paused.load(Ordering::Acquire) {
            if !was_paused {
                frozen_master = sh.master_us.load(Ordering::Acquire);
                was_paused = true;
                in_underrun = false;
                starve.reset();
                sh.underrun_streak_ms.store(0, Ordering::Relaxed);
                if started {
                    let _ = e.client.Stop();
                }
            }
            std::thread::sleep(Duration::from_millis(16));
            continue;
        }
        if was_paused {
            was_paused = false;
            if anchored && frozen_master != NO_CLOCK {
                if started {
                    let _ = e.client.Start();
                    publish_master(sh, frozen_master, true);
                } else {
                    anchored = false;
                }
            }
        }

        // ---- anchor on first data after a reset ----
        if !anchored {
            let d = lookahead_frames;
            let gate_ms = sh.prebuffer_ms.load(Ordering::Acquire);
            let norm_on = sh.normalize.load(Ordering::Relaxed);
            let speed_now = f32::from_bits(sh.speed.load(Ordering::Relaxed));
            let bypass_now = (speed_now - 1.0).abs() < 0.01;
            let sr_now = sh.stream_rate;
            let n_frame = (((sr_now as f32) * 0.020).round() as usize).max(64) & !1usize;
            let delta_f = (((sr_now as f32) * 0.005).round() as usize).max(8);
            let prime_raw_need = if d == 0 || bypass_now {
                d
            } else {
                ((d as f64 * speed_now as f64).ceil() as usize).saturating_add(n_frame).saturating_add(delta_f)
            };
            let mut primed_media: Option<i64> = None;
            'prime: {
                let start_media = {
                    let r = match sh.ring.try_lock() {
                        Ok(g) => g,
                        Err(_) => break 'prime,
                    };
                    if r.gen != gen {
                        break 'prime;
                    }
                    let have_frames = r.buf.len() / 2;
                    if have_frames < prime_raw_need {
                        break 'prime;
                    }
                    let have_ms = have_frames as f64 * 1000.0 / sh.stream_rate as f64;
                    if gate_ms > 0 && have_ms < gate_ms as f64 {
                        break 'prime;
                    }
                    match r.head_pts_us.or(r.pending_start_us) {
                        Some(v) => v,
                        None => break 'prime,
                    }
                };

                dsp.delay_reset(norm_on);
                let (init_seq, init_g) = sh.loudness.init_snapshot();
                if init_seq != last_init_seq {
                    dsp.set_gain_db(init_g);
                    last_init_seq = init_seq;
                }
                dsp_stats = DspChunkStats::default();

                if d > 0 {
                    if dsp_in.capacity() < d * 2 {
                        dsp_in.reserve(d * 2);
                    }
                    dsp_in.resize(d * 2, 0.0);
                    let mut r = match sh.ring.try_lock() {
                        Ok(g) => g,
                        Err(_) => break 'prime,
                    };
                    if r.gen != gen {
                        break 'prime;
                    }
                    rp.start_timeline(start_media, speed_now);
                    rp.produce(&mut r, d, speed_now);
                    if rp.out_q_frames() < d {
                        rp.reset();
                        break 'prime;
                    }
                    rp.pop_out(&mut dsp_in[..d * 2]);
                } else {
                    rp.start_timeline(start_media, speed_now);
                }
                let (ru, rd) = sh.loudness.rates();
                let p = LoudnessParams {
                    enabled: norm_on,
                    goal_gain_db: sh.loudness.goal_db(),
                    rate_up_db_s: ru,
                    rate_down_db_s: rd,
                    vol: f32::from_bits(sh.volume.load(Ordering::Relaxed)),
                };
                if dsp_out.capacity() < d * 2 {
                    dsp_out.reserve(d * 2);
                }
                dsp_out.resize(d * 2, 0.0);
                if d > 0 {
                    dsp.process(&dsp_in[..d * 2], &mut dsp_out[..d * 2], &p, &mut dsp_stats);
                }
                sh.loudness.record_dsp(dsp_stats.gain_db, dsp_stats.max_gr_db, dsp_stats.events, dsp_stats.gr_area_db_ms);
                primed_media = Some(start_media);
            }
            if let Some(start_media) = primed_media {
                if !started {
                    let r = e.client.Start();
                    started = true;
                    if trace {
                        crate::logln!("[atrace] client.Start -> {:?}", r);
                    }
                }
                let pos = get_pos_us(&e.clock, e.freq);
                let need = sh.prebuffer_ms.load(Ordering::Acquire);
                if need > 0 || rebuffer_frozen != NO_CLOCK {
                    let ring_ms = (sh.ring.lock().unwrap().buf.len() / 2) as f64 * 1000.0 / sh.stream_rate as f64;
                    crate::logln!(
                        "[audio] anchor {} ring={:.0}ms gate={}ms (start_media={} frozen_was={})",
                        if rebuffer_frozen != NO_CLOCK { "after rebuffer" } else { "after prebuffer" },
                        ring_ms, need, start_media, rebuffer_frozen
                    );
                }
                rebuffer_frozen = NO_CLOCK;
                anchor_media = start_media;
                anchor_pos_us = pos;
                anchored = true;
                last_pos = u64::MAX;
                last_pos_change = Instant::now();
                sh.anchor_us.store(anchor_media, Ordering::Release);
                publish_master(sh, anchor_media, true);
                // Clear the re-buffer flag only after the new master is published, so readers
                // that see `rebuffering == false` also see the re-anchored master.
                sh.rebuffering.store(false, Ordering::Release);
                sh.dev_pos_us.store(pos, Ordering::Release);
            }
        }

        let mut did_work = false;
        // v1.0.31：若本次把端点缓冲取到的空位全部填满（take==avail），下一次循环的可用空间
        // 要等设备消费一个周期后才会出现；此时直接休眠，避免每次填充后立刻多空转一轮
        // GetCurrentPadding/GetPosition。只有环形缓冲被取空（take<avail）才需要马上继续填。
        let mut endpoint_full = false;
        if anchored && started {
            // Live-reconnect cushion mode (prebuffer_ms > 0): the presenter asks for a re-buffer
            // when video frames start arriving late against the audio master (the cushion is
            // shrinking but no frame has crossed the 100 ms late-drop line yet). Freeze the
            // master, stop the endpoint and wait for the anchor gate above to re-anchor at the
            // ring head PTS. (Ring-size low-water is not usable as a trigger: 60 fps rooms run
            // with a naturally small ring yet stay in sync.)
            let gate_ms = sh.prebuffer_ms.load(Ordering::Acquire);
            if gate_ms > 0 && sh.rebuffer_req.swap(false, Ordering::AcqRel) {
                let pos = get_pos_us(&e.clock, e.freq);
                let frozen = rp.master_at(pos, anchor_pos_us).map(|v| v.0).unwrap_or_else(|| sh.master_us.load(Ordering::Acquire));
                rebuffer_frozen = if frozen == NO_CLOCK { anchor_media } else { frozen };
                anchored = false;
                started = false;
                in_underrun = false;
                starve.reset();
                sh.underrun_streak_ms.store(0, Ordering::Relaxed);
                sh.rebuffering.store(true, Ordering::Release);
                last_pos = u64::MAX;
                last_pos_change = Instant::now();
                let _ = e.client.Stop();
                let _ = e.client.Reset();
                publish_master(sh, rebuffer_frozen, true);
                crate::logln!(
                    "[audio] rebuffer: requested (gate={}ms), frozen master={} pos={}",
                    gate_ms, rebuffer_frozen, pos
                );
            }
        }
        if anchored && started {
            let padding = e.client.GetCurrentPadding().unwrap_or(e.buf_frames);
            sh.pad_frames.store(padding, Ordering::Relaxed);
            let avail = e.buf_frames.saturating_sub(padding);
            if avail > 0 {
                let vol = f32::from_bits(sh.volume.load(Ordering::Relaxed));
                let norm_on = sh.normalize.load(Ordering::Relaxed);
                let want_cap = (avail as usize).max(silence_target_frames as usize) * 2;
                if dsp_in.capacity() < want_cap {
                    dsp_in.reserve(want_cap);
                }
                dsp_in.resize(want_cap, 0.0);
                if dsp_out.capacity() < want_cap {
                    dsp_out.reserve(want_cap);
                }
                dsp_out.resize(want_cap, 0.0);
                let (init_seq, init_g) = sh.loudness.init_snapshot();
                if init_seq != last_init_seq {
                    dsp.set_gain_db(init_g);
                    last_init_seq = init_seq;
                }
                let (ru, rd) = sh.loudness.rates();
                let goal_db = sh.loudness.goal_db();
                let cur_speed = f32::from_bits(sh.speed.load(Ordering::Relaxed));
                let mut take: u32 = 0;
                let mut ring_after_ms = 0.0f32;
                let mut stale_gen = false;
                {
                    let mut r = sh.ring.lock().unwrap();
                    if r.gen == gen {
                        rp.produce(&mut r, avail as usize, cur_speed);
                        let q = rp.out_q_frames();
                        take = (avail as usize).min(q).min(avail as usize) as u32;
                        if take > 0 {
                            rp.pop_out(&mut dsp_in[..take as usize * 2]);
                        }
                        ring_after_ms = (r.buf.len() / 2) as f32 * 1000.0 / sh.stream_rate as f32;
                    } else {
                        stale_gen = true;
                    }
                }
                if take > 0 {
                    let n2 = take as usize * 2;
                    let p = LoudnessParams {
                        enabled: norm_on,
                        goal_gain_db: goal_db,
                        rate_up_db_s: ru,
                        rate_down_db_s: rd,
                        vol,
                    };
                    dsp.process(&dsp_in[..n2], &mut dsp_out[..n2], &p, &mut dsp_stats);
                    sh.loudness.record_dsp(dsp_stats.gain_db, dsp_stats.max_gr_db, dsp_stats.events, dsp_stats.gr_area_db_ms);
                    in_underrun = false;
                    match e.render.GetBuffer(take) {
                        Ok(ptr) => {
                            let dst = std::slice::from_raw_parts_mut(ptr as *mut f32, n2);
                            dst.copy_from_slice(&dsp_out[..n2]);
                            let _ = e.render.ReleaseBuffer(take, 0);
                            sh.pad_frames.store(padding + take, Ordering::Relaxed);
                            sh.frames_written.fetch_add(take as u64, Ordering::Relaxed);
                            sh.real_pcm_frames.fetch_add(take as u64, Ordering::Relaxed);
                            starve.on_real_pcm(ring_after_ms);
                            did_work = true;
                            endpoint_full = take >= avail;
                        }
                        Err(_) => {
                            let _ = e.client.Stop();
                            started = false;
                            starve.reset();
                            sh.underrun_streak_ms.store(0, Ordering::Relaxed);
                        }
                    }
                } else if stale_gen || sh.gen.load(Ordering::Acquire) != gen {
                    did_work = false;
                } else if padding < silence_target_frames {
                    let gate_ms = sh.prebuffer_ms.load(Ordering::Acquire);
                    if gate_ms > 0 {
                        let pos = get_pos_us(&e.clock, e.freq);
                        let frozen = rp.master_at(pos, anchor_pos_us).map(|v| v.0).unwrap_or_else(|| sh.master_us.load(Ordering::Acquire));
                        rebuffer_frozen = if frozen == NO_CLOCK { anchor_media } else { frozen };
                        anchored = false;
                        started = false;
                        in_underrun = false;
                        starve.reset();
                        sh.underrun_streak_ms.store(0, Ordering::Relaxed);
                        rp.reset();
                        sh.rebuffering.store(true, Ordering::Release);
                        last_pos = u64::MAX;
                        last_pos_change = Instant::now();
                        let _ = e.client.Stop();
                        let _ = e.client.Reset();
                        publish_master(sh, rebuffer_frozen, true);
                        crate::logln!(
                            "[audio] rebuffer: ring dry (gate={}ms), frozen master={} pos={}",
                            gate_ms, rebuffer_frozen, pos
                        );
                    } else {
                    starve.on_underflow(Instant::now());
                    if !in_underrun {
                        in_underrun = true;
                        let n = sh.underruns.fetch_add(1, Ordering::Relaxed) + 1;
                        crate::logln!(
                            "[audio] underrun event #{} at dev_pos_us={} master_us={} padding={}",
                            n,
                            sh.dev_pos_us.load(Ordering::Relaxed),
                            sh.master_us.load(Ordering::Relaxed),
                            padding
                        );
                    }
                    let fill = (silence_target_frames - padding).min(avail);
                    if fill > 0 {
                        rp.feed_silence(fill as usize, cur_speed);
                        rp.pop_out(&mut dsp_in[..fill as usize * 2]);
                        let n2 = fill as usize * 2;
                        let p = LoudnessParams {
                            enabled: norm_on,
                            goal_gain_db: goal_db,
                            rate_up_db_s: ru,
                            rate_down_db_s: rd,
                            vol,
                        };
                        dsp.process(&dsp_in[..n2], &mut dsp_out[..n2], &p, &mut dsp_stats);
                        sh.loudness.record_dsp(dsp_stats.gain_db, dsp_stats.max_gr_db, dsp_stats.events, dsp_stats.gr_area_db_ms);
                        match e.render.GetBuffer(fill) {
                            Ok(ptr) => {
                                let dst = std::slice::from_raw_parts_mut(ptr as *mut f32, n2);
                                dst.copy_from_slice(&dsp_out[..n2]);
                                let _ = e.render.ReleaseBuffer(fill, 0);
                                sh.pad_frames.store(padding + fill, Ordering::Relaxed);
                                sh.frames_written.fetch_add(fill as u64, Ordering::Relaxed);
                                did_work = true;
                                endpoint_full = fill >= avail;
                            }
                            Err(_) => {
                                let _ = e.client.Stop();
                                started = false;
                                starve.reset();
                                sh.underrun_streak_ms.store(0, Ordering::Relaxed);
                            }
                        }
                    }
                    }
                } else {
                    // Endpoint still has buffered audio; an empty ring here is normal while the
                    // decoder waits on the video queue and is not an underrun.
                    in_underrun = false;
                }
            }
        }
        // ---- refresh clock (every iteration; cheap) ----
        if anchored && started {
            let mut raw: u64 = 0;
            let ok = unsafe { e.clock.GetPosition(&mut raw, None).is_ok() };
            let pos = if ok && e.freq > 0 { (raw as u128 * 1_000_000u128 / e.freq as u128) as i64 } else { 0 };
            sh.dev_pos_us.store(pos, Ordering::Release);
            if ok {
                if raw != last_pos {
                    last_pos = raw;
                    last_pos_change = Instant::now();
                } else if last_pos_change.elapsed() > Duration::from_millis(1200) {
                    sh.fail(format!("audio clock stalled: device position frozen at {} ({:.1}s of media) while stream is started", raw, pos as f64 / 1e6));
                    break;
                }
                if pos >= anchor_pos_us || anchored {
                    if let Some((master, slope)) = rp.master_at(pos, anchor_pos_us) {
                        publish_master_rate(sh, master, false, slope);
                    }
                }
            } else if last_pos_change.elapsed() > Duration::from_millis(1200) {
                sh.fail("audio clock GetPosition failed while stream is started (device invalidated?)".to_string());
                break;
            }
        } else if anchored {
            last_pos = u64::MAX;
            last_pos_change = Instant::now();
        }
        sh.underrun_streak_ms.store(starve.streak_ms(Instant::now()), Ordering::Relaxed);
        if did_work && !endpoint_full {
            // More room is available immediately because take < avail was limited by ring size.
            if iter % 64 == 0 {
                std::thread::yield_now();
            }
        } else {
            // Re-buffer: keep publishing the frozen master while waiting for the ring to refill,
            // so the presenter holds the next frame instead of falling back to wall pacing.
            if rebuffer_frozen != NO_CLOCK && !anchored {
                publish_master(sh, rebuffer_frozen, true);
            }
            // The shared-mode endpoint buffer is ~200 ms; 10 ms polling keeps it full without
            // burning CPU on 3 ms wakeups/GetCurrentPadding calls.
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    if let Some(client) = notify_client.as_ref() {
        let _ = enumerator.UnregisterEndpointNotificationCallback(client);
    }
    let _ = e.client.Stop();
}
// ------------------------------------------------------------------ WSOLA time-stretch
// Pitch-preserving playback-rate change for stereo f32 PCM. Gentle speed-ups (1.25x-2x)
// used to be done with a linear-interpolation resampler, which also raised pitch by the
// same factor ("chipmunk" / strongly distorted voices). WSOLA copies pitch-intact input
// grains with an analysis hop `speed * hop_synth` and aligns each new grain to the
// previous grain's natural continuation by cross-correlation, so formants and pitch stay
// original while duration shrinks by `speed`.
pub struct TimeStretch {
    sr: u32,
    frame: usize,
    hs: usize,
    delta: usize,
    win: Vec<f32>,
    buf: Vec<f32>,
    origin: usize,
    prev_a: usize,
    schedule: f64,
    started: bool,
    out_tail: Vec<f32>,
}

impl TimeStretch {
    pub fn new() -> Self {
        let mut s = TimeStretch {
            sr: 48000,
            frame: 0,
            hs: 0,
            delta: 0,
            win: Vec::new(),
            buf: Vec::new(),
            origin: 0,
            prev_a: 0,
            schedule: 0.0,
            started: false,
            out_tail: Vec::new(),
        };
        s.configure(48000);
        s
    }

    fn configure(&mut self, sr: u32) {
        let sr = sr.max(8000).min(192000);
        let n = (((sr as f32) * 0.020).round() as usize).max(64);
        let n = n & !1usize;
        self.sr = sr;
        self.frame = n;
        self.hs = n / 2;
        self.delta = (((sr as f32) * 0.005).round() as usize).max(8);
        self.win = (0..n)
            .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / n as f32).cos())
            .collect();
        self.out_tail = vec![0.0f32; self.hs * 2];
        self.clear_stream();
    }

    pub fn reset(&mut self, sr: u32) {
        if sr as u32 != self.sr || self.frame == 0 {
            self.configure(sr);
        } else {
            self.clear_stream();
        }
    }

    fn clear_stream(&mut self) {
        self.buf.clear();
        self.origin = 0;
        self.prev_a = 0;
        self.schedule = 0.0;
        self.started = false;
        for v in self.out_tail.iter_mut() {
            *v = 0.0;
        }
    }

    pub fn feed(&mut self, src: &[f32], speed: f32, out: &mut Vec<f32>) {
        let speed = speed.clamp(0.5, 4.0);
        let sframes = src.len() / 2;
        if sframes == 0 {
            return;
        }
        self.buf.extend_from_slice(&src[..sframes * 2]);
        let n = self.frame;
        let hs = self.hs;
        let delta = self.delta;
        loop {
            let buf_frames = self.buf.len() / 2;
            let abs_end = self.origin + buf_frames;
            let cand = if !self.started {
                if buf_frames < n {
                    break;
                }
                0usize
            } else {
                let nominal = self.schedule.round() as usize;
                let lo = nominal.saturating_sub(delta).max(self.origin);
                let hi = nominal + delta;
                let need = hi.saturating_add(n).max(self.prev_a.saturating_add(n));
                if abs_end < need {
                    break;
                }
                let target_abs = self.prev_a + hs;
                let t_lo = target_abs - self.origin;
                let mut best_d: isize = 0;
                let mut best_score = f32::MIN;
                let mut d = -(delta as isize);
                while d <= delta as isize {
                    let c = nominal as isize + d;
                    if c < lo as isize || (c as usize) + n > abs_end {
                        d += 2;
                        continue;
                    }
                    let c_lo = (c as usize - self.origin) * 2;
                    let t_lo2 = t_lo * 2;
                    let mut dot = 0.0f32;
                    let mut en = 0.0f32;
                    let mut i = 0usize;
                    while i < hs {
                        let cl = self.buf[c_lo + i * 2];
                        let cr = self.buf[c_lo + i * 2 + 1];
                        let tl = self.buf[t_lo2 + i * 2];
                        let tr = self.buf[t_lo2 + i * 2 + 1];
                        dot += cl * tl + cr * tr;
                        en += cl * cl + cr * cr;
                        i += 1;
                    }
                    let score = dot / (en.sqrt() + 1e-6);
                    if score > best_score {
                        best_score = score;
                        best_d = d;
                    }
                    d += 2;
                }
                (nominal as isize + best_d) as usize
            };
            let c_off = (cand - self.origin) * 2;
            for i in 0..hs {
                let w = self.win[i];
                let l = self.buf[c_off + i * 2] * w;
                let r = self.buf[c_off + i * 2 + 1] * w;
                out.push(self.out_tail[i * 2] + l);
                out.push(self.out_tail[i * 2 + 1] + r);
            }
            for i in 0..hs {
                let w = self.win[hs + i];
                self.out_tail[i * 2] = self.buf[c_off + (hs + i) * 2] * w;
                self.out_tail[i * 2 + 1] = self.buf[c_off + (hs + i) * 2 + 1] * w;
            }
            self.prev_a = cand;
            self.started = true;
            self.schedule += hs as f64 * speed as f64;
            let keep_from = self.prev_a.min(self.schedule.floor() as usize).saturating_sub(delta);
            if keep_from > self.origin {
                let drop_frames = keep_from - self.origin;
                let drop_samples = drop_frames * 2;
                if drop_samples <= self.buf.len() {
                    self.buf.drain(..drop_samples);
                    self.origin = keep_from;
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct SpeedSeg {
    start_frame: u64,
    media_start_us: i64,
    speed: f32,
}

struct RatePipeline {
    sr: u32,
    stretch: TimeStretch,
    ws_mode: bool,
    out_q: VecDeque<f32>,
    produced_frames: u64,
    segs: VecDeque<SpeedSeg>,
    scratch_in: Vec<f32>,
    scratch_out: Vec<f32>,
}

impl RatePipeline {
    fn new(sr: u32) -> Self {
        let mut stretch = TimeStretch::new();
        stretch.reset(sr);
        RatePipeline {
            sr,
            stretch,
            ws_mode: false,
            out_q: VecDeque::new(),
            produced_frames: 0,
            segs: VecDeque::new(),
            scratch_in: Vec::new(),
            scratch_out: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.stretch.reset(self.sr);
        self.ws_mode = false;
        self.out_q.clear();
        self.produced_frames = 0;
        self.segs.clear();
    }

    fn start_timeline(&mut self, media_us: i64, speed: f32) {
        self.reset();
        self.segs.push_back(SpeedSeg { start_frame: 0, media_start_us: media_us, speed });
    }

    fn seg_media_at(seg: &SpeedSeg, frame: u64, sr: u32) -> i64 {
        seg.media_start_us
            + ((frame.saturating_sub(seg.start_frame) as f64) * 1_000_000.0 / sr as f64 * seg.speed as f64) as i64
    }

    fn ensure_seg(&mut self, speed: f32) {
        let pf = self.produced_frames;
        let sr = self.sr;
        match self.segs.back() {
            None => {
                self.segs.push_back(SpeedSeg { start_frame: 0, media_start_us: 0, speed });
            }
            Some(back) => {
                if (back.speed - speed).abs() > 1e-3 {
                    if back.start_frame == pf {
                        if let Some(b) = self.segs.back_mut() {
                            b.speed = speed;
                        }
                    } else {
                        let m = Self::seg_media_at(back, pf, sr);
                        self.segs.push_back(SpeedSeg { start_frame: pf, media_start_us: m, speed });
                    }
                }
            }
        }
    }

    fn out_q_frames(&self) -> usize {
        self.out_q.len() / 2
    }

    fn produce(&mut self, ring: &mut RingState, want: usize, speed: f32) {
        if want == 0 {
            return;
        }
        let sr = self.sr;
        if (speed - 1.0).abs() < 0.01 {
            if self.ws_mode {
                self.stretch.reset(sr);
                self.ws_mode = false;
            }
            while self.out_q_frames() < want {
                let ring_frames = ring.buf.len() / 2;
                if ring_frames == 0 {
                    break;
                }
                let take = (want - self.out_q_frames()).min(ring_frames).min(4096);
                self.ensure_seg(1.0);
                for _ in 0..take * 2 {
                    self.out_q.push_back(ring.buf.pop_front().unwrap_or(0.0));
                }
                let adv = take as i64 * 1_000_000 / sr as i64;
                if let Some(h) = ring.head_pts_us.as_mut() {
                    *h = h.saturating_add(adv);
                }
                self.produced_frames += take as u64;
            }
        } else {
            if !self.ws_mode {
                self.stretch.reset(sr);
                self.ws_mode = true;
            }
            while self.out_q_frames() < want {
                let ring_frames = ring.buf.len() / 2;
                if ring_frames == 0 {
                    break;
                }
                let deficit = want - self.out_q_frames();
                let batch = ring_frames.min(2048).min(deficit.saturating_mul(2).saturating_add(2048));
                self.scratch_in.clear();
                self.scratch_in.reserve(batch * 2);
                for _ in 0..batch * 2 {
                    self.scratch_in.push(ring.buf.pop_front().unwrap_or(0.0));
                }
                let adv = batch as i64 * 1_000_000 / sr as i64;
                if let Some(h) = ring.head_pts_us.as_mut() {
                    *h = h.saturating_add(adv);
                }
                self.ensure_seg(speed);
                self.scratch_out.clear();
                self.stretch.feed(&self.scratch_in, speed, &mut self.scratch_out);
                let out_frames = self.scratch_out.len() / 2;
                self.out_q.extend(self.scratch_out.iter().copied());
                self.produced_frames += out_frames as u64;
                if out_frames == 0 && ring_frames <= batch {
                    break;
                }
            }
        }
    }

    fn feed_silence(&mut self, frames: usize, speed: f32) {
        if frames == 0 {
            return;
        }
        self.ensure_seg(speed);
        self.out_q.extend(std::iter::repeat(0.0f32).take(frames * 2));
        self.produced_frames += frames as u64;
    }

    fn pop_out(&mut self, dst: &mut [f32]) -> usize {
        let frames = (dst.len() / 2).min(self.out_q_frames());
        for v in dst[..frames * 2].iter_mut() {
            *v = self.out_q.pop_front().unwrap_or(0.0);
        }
        frames
    }

    fn master_at(&mut self, pos_us: i64, anchor_pos_us: i64) -> Option<(i64, f32)> {
        if self.segs.is_empty() {
            return None;
        }
        let sr = self.sr;
        let f = (((pos_us - anchor_pos_us).max(0) as f64) * sr as f64 / 1_000_000.0) as u64;
        while self.segs.len() > 1 && self.segs[1].start_frame <= f {
            self.segs.pop_front();
        }
        let seg = self.segs.front().copied()?;
        let f = f.max(seg.start_frame);
        Some((Self::seg_media_at(&seg, f, sr), seg.speed))
    }
}
#[cfg(test)]
mod endpoint_notify_tests {
    use super::*;

    #[test]
    fn property_value_changed_callback_slot_is_valid() {
        // Regression: this slot used to be a null placeholder. During output-device switches
        // MMDevAPI invokes it and a null entry crashes the process at address 0 (0xc0000005).
        EP_NOTIFY_WAKE.store(false, Ordering::Release);
        unsafe {
            let raw = &ENDPOINT_NOTIFY_OBJ as *const EndpointNotifyObj
                as *mut core::ffi::c_void;
            let client: IMMNotificationClient = Interface::from_raw(raw);
            let hr = client.OnPropertyValueChanged(PCWSTR::null(), PROPERTYKEY::default());
            assert!(hr.is_ok(), "OnPropertyValueChanged returned {:?}", hr);
        }
        assert!(EP_NOTIFY_WAKE.load(Ordering::Acquire));
    }
}

#[cfg(test)]
mod stretch_tests {
    use super::{RatePipeline, RingState, TimeStretch};
    use std::collections::VecDeque;

    fn make_ring(frames: usize, pts_us: i64) -> RingState {
        let mut buf = VecDeque::with_capacity(frames * 2);
        for i in 0..frames {
            let s = (std::f32::consts::TAU * 440.0 * i as f32 / 48000.0).sin() * 0.5;
            buf.push_back(s);
            buf.push_back(s);
        }
        RingState { buf, gen: 0, pending_start_us: None, head_pts_us: Some(pts_us) }
    }

    fn drain_pipeline(rp: &mut RatePipeline, ring: &mut RingState, speed: f32, chunk: usize) -> usize {
        let mut out = vec![0.0f32; chunk * 2];
        let mut produced = 0usize;
        let mut idle = 0;
        loop {
            rp.produce(ring, chunk, speed);
            let got = rp.pop_out(&mut out);
            produced += got;
            if got == 0 {
                idle += 1;
                if idle > 4 || ring.buf.is_empty() {
                    break;
                }
            } else {
                idle = 0;
            }
        }
        produced
    }

    #[test]
    fn rate_pipeline_speed_two_halves_output_and_maps_clock() {
        let sr = 48000u32;
        let mut ring = make_ring(48000, 1_000_000);
        let mut rp = RatePipeline::new(sr);
        rp.start_timeline(1_000_000, 2.0);
        let produced = drain_pipeline(&mut rp, &mut ring, 2.0, 480);
        assert!((produced as i64 - 24000).abs() < 1000, "produced {}", produced);
        assert_eq!(ring.buf.len(), 0);
        let head = ring.head_pts_us.unwrap();
        assert!((head - 2_000_000).abs() < 5000, "head {}", head);
        let (m, slope) = rp.master_at(250_000, 0).unwrap();
        assert!((slope - 2.0).abs() < 1e-3);
        assert!((m - 1_500_000).abs() < 1000, "master {}", m);
    }

    #[test]
    fn rate_pipeline_live_speed_change_keeps_clock_continuous() {
        let sr = 48000u32;
        let mut rp = RatePipeline::new(sr);
        rp.start_timeline(2_000_000, 1.0);
        let mut ring = make_ring(4800, 2_000_000);
        let mut buf = vec![0.0f32; 960];
        rp.produce(&mut ring, 480, 1.0);
        assert_eq!(rp.pop_out(&mut buf), 480);
        let (m0, s0) = rp.master_at(10_000, 0).unwrap();
        assert!((s0 - 1.0).abs() < 1e-3);
        assert!((m0 - 2_010_000).abs() < 50, "m0 {}", m0);
        ring.buf.clear();
        let mut more = make_ring(9600, 2_100_000);
        more.buf.extend(ring.buf.drain(..));
        ring = more;
        rp.produce(&mut ring, 480, 2.0);
        assert_eq!(rp.pop_out(&mut buf), 480);
        let (m1, s1) = rp.master_at(10_000, 0).unwrap();
        assert!((s1 - 2.0).abs() < 1e-3);
        assert!((m1 - 2_010_000).abs() < 100, "m1 {}", m1);
        let (m2, s2) = rp.master_at(20_000, 0).unwrap();
        assert!((s2 - 2.0).abs() < 1e-3);
        assert!((m2 - 2_030_000).abs() < 100, "m2 {}", m2);
    }

    #[test]
    fn wsola_preserves_pitch_and_halves_duration() {
        let sr = 48000u32;
        let n = 48000usize;
        let mut input = Vec::with_capacity(n * 2);
        for i in 0..n {
            let s = (std::f32::consts::TAU * 440.0 * i as f32 / sr as f32).sin() * 0.5;
            input.push(s);
            input.push(s);
        }
        let mut ts = TimeStretch::new();
        ts.reset(sr);
        let mut out = Vec::new();
        ts.feed(&input, 2.0, &mut out);
        let out_frames = out.len() / 2;
        assert!((out_frames as i64 - 24000).abs() < 1200, "frames {}", out_frames);
        // Autocorrelation pitch on the steady middle part (skip fade-in/out grains).
        let seg_start = 4800usize;
        let seg_len = 8000usize;
        let mut best_lag = 0usize;
        let mut best = f32::MIN;
        for lag in 50..220usize {
            let mut s = 0.0f32;
            for i in 0..seg_len {
                s += out[(seg_start + i) * 2] * out[(seg_start + i + lag) * 2];
            }
            if s > best { best = s; best_lag = lag; }
        }
        let freq = sr as f32 / best_lag as f32;
        println!("WSOLA lag={} freq={:.1} frames={}", best_lag, freq, out_frames);
        assert!((freq - 440.0).abs() < 20.0, "pitch {} lag {} frames {}", freq, best_lag, out_frames);
    }

    #[test]
    fn wsola_tempo_is_exact_across_speeds() {
        let sr = 48000u32;
        let n = 48000usize * 3;
        let mut input = Vec::with_capacity(n * 2);
        for i in 0..n {
            // Speech-like mix of incommensurate tones + noise-free harmonic movement.
            let t = i as f32 / sr as f32;
            let s = 0.3 * (std::f32::consts::TAU * 220.0 * t).sin()
                + 0.2 * (std::f32::consts::TAU * 530.0 * t).sin()
                + 0.15 * (std::f32::consts::TAU * 1100.0 * t).sin();
            input.push(s);
            input.push(s);
        }
        for speed in [1.25f32, 1.5, 2.0] {
            let mut ts = TimeStretch::new();
            ts.reset(sr);
            let mut out = Vec::new();
            ts.feed(&input, speed, &mut out);
            let out_frames = (out.len() / 2) as f32;
            let expect = n as f32 / speed;
            let ratio = out_frames / expect;
            println!("speed={} frames={} expect={} ratio={:.4}", speed, out_frames, expect, ratio);
            assert!((ratio - 1.0).abs() < 0.03, "speed {} ratio {} frames {}", speed, ratio, out_frames);
        }
    }

    #[test]
    fn wsola_live_speed_change_keeps_stream() {
        let sr = 48000u32;
        let n = 48000usize;
        let mut input = Vec::with_capacity(n * 2);
        for i in 0..n {
            let s = (std::f32::consts::TAU * 440.0 * i as f32 / sr as f32).sin() * 0.5;
            input.push(s);
            input.push(s);
        }
        let mut ts = TimeStretch::new();
        ts.reset(sr);
        let mut out = Vec::new();
        ts.feed(&input[..24000 * 2], 2.0, &mut out);
        let first = out.len() / 2;
        ts.feed(&input[24000 * 2..], 1.0, &mut out);
        let total = out.len() / 2;
        let second = total - first;
        println!("speed change first={} second={} total={}", first, second, total);
        assert!((first as i64 - 12000).abs() < 1500, "first {}", first);
        assert!((second as i64 - 24000).abs() < 2000, "second {}", second);
    }
}

#[cfg(test)]
mod norm_tests {
    use super::DspChunkStats;
    use crate::loudness::{LoudnessDsp, LoudnessParams};

    const SR: u32 = 48000;

    fn sine_stereo(frames: usize, freq: f32, amp: f32) -> Vec<f32> {
        let mut v = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = (std::f32::consts::TAU * freq * i as f32 / SR as f32).sin() * amp;
            v.push(s);
            v.push(s);
        }
        v
    }

    #[test]
    fn lookahead_fifo_off_is_bit_exact_and_aligns_after_priming() {
        let mut dsp = LoudnessDsp::new(SR);
        let d = dsp.lookahead_frames();
        let sig = sine_stereo(SR as usize, 440.0, 0.4);
        let p = LoudnessParams { enabled: false, goal_gain_db: 8.0, rate_up_db_s: 1.0, rate_down_db_s: 3.0, vol: 1.0 };
        let mut st = DspChunkStats::default();

        // 与 audio_loop 锚定一致：弹 D 帧预充进 FIFO 并丢弃预卷输出，随后设备写入全部来自 FIFO 输出。
        dsp.delay_reset(false);
        let prime = &sig[..d * 2];
        let mut pout = vec![0.0f32; d * 2];
        dsp.process(prime, &mut pout, &p, &mut st);
        assert!(pout.iter().all(|&x| x == 0.0));

        let mut written = Vec::new();
        let mut pos = d;
        while pos < SR as usize {
            let end = (pos + 480).min(SR as usize);
            let mut o = vec![0.0f32; (end - pos) * 2];
            dsp.process(&sig[pos * 2..end * 2], &mut o, &p, &mut st);
            written.extend_from_slice(&o);
            pos = end;
        }
        let mut zo = vec![0.0f32; d * 2];
        let zeros = vec![0.0f32; d * 2];
        dsp.process(&zeros, &mut zo, &p, &mut st);
        written.extend_from_slice(&zo);
        assert_eq!(&written[..sig.len()], &sig[..], "预充后关态输出必须与原始 PCM 逐样本一致");

        // 非 1.0 用户音量下仅整体乘音量，不跑限幅
        dsp.delay_reset(false);
        dsp.process(prime, &mut pout, &LoudnessParams { vol: 0.5, ..p }, &mut st);
        assert!(pout.iter().all(|&x| x == 0.0));
        let mut o = vec![0.0f32; (SR as usize - d) * 2];
        dsp.process(&sig[d * 2..], &mut o, &LoudnessParams { vol: 0.5, ..p }, &mut st);
        for (got, raw) in o.iter().zip(sig[..sig.len() - d * 2].iter()) {
            assert!((got - raw * 0.5).abs() < 1e-6);
        }
    }

    #[test]
    fn lookahead_limiter_never_hard_clips_and_preserves_stereo_ratio() {
        let mut dsp = LoudnessDsp::new(SR);
        let d = dsp.lookahead_frames();
        dsp.delay_reset(true);
        dsp.set_gain_db(10.0);
        let p = LoudnessParams { enabled: true, goal_gain_db: 10.0, rate_up_db_s: 10.0, rate_down_db_s: 10.0, vol: 1.0 };
        let mut st = DspChunkStats::default();
        let mut collected = Vec::new();
        for k in 0..80 {
            let mut block = vec![0.0f32; 480 * 2];
            for i in 0..480 {
                let f = k * 480 + i;
                let s = (std::f32::consts::TAU * 997.0 * f as f32 / SR as f32).sin() * 0.25;
                block[i * 2] = s * 3.0;
                block[i * 2 + 1] = s;
            }
            if k == 20 {
                block[100 * 2] = 0.99;
                block[100 * 2 + 1] = 0.33;
            }
            let mut o = vec![0.0f32; block.len()];
            dsp.process(&block, &mut o, &p, &mut st);
            collected.extend_from_slice(&o);
            assert!(st.max_stage_gr_db <= 6.001, "本级限幅 GR 不得超过 6dB: {}", st.max_stage_gr_db);
        }
        let tail = &collected[(d + SR as usize / 2) * 2..];
        for pair in tail.chunks_exact(2) {
            if pair[1].abs() > 0.02 {
                let ratio = pair[0] / pair[1];
                assert!((ratio - 3.0).abs() < 0.05, "限幅不得破坏声像比例 L/R=3: ratio={}", ratio);
            }
        }
    }

    #[test]
    fn starvation_streak_survives_sparse_pcm_trickle_and_resets_on_cushion() {
        use super::StarvationState;
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let mut s = StarvationState::default();
        // 正常播放时 real_pcm 调用不产生欠载状态。
        s.on_real_pcm(1000.0);
        assert!(!s.is_active());
        assert_eq!(s.streak_ms(t0), 0);

        // 0.3× 实时滴流：每 80ms 只到 1 个 23ms AAC 帧，环始终低于 200ms 恢复水位，
        // 欠载计时不能被零星 PCM 清零。
        s.on_underflow(t0);
        for i in 1..=25u64 {
            let now = t0 + Duration::from_millis(i * 80);
            s.on_real_pcm(23.0);
            assert!(s.is_active(), "sparse 23ms packet must not reset starvation at step {}", i);
            assert!(s.streak_ms(now) >= i * 80);
        }
        assert!(s.streak_ms(t0 + Duration::from_millis(2000)) >= 2000);

        // 缓冲垫恢复到 199ms 仍不算恢复，到 200ms 才结束本轮欠载。
        s.on_real_pcm(199.0);
        assert!(s.is_active());
        s.on_real_pcm(200.0);
        assert!(!s.is_active());
        assert_eq!(s.streak_ms(t0 + Duration::from_millis(2100)), 0);

        // 显式 reset（暂停/切源/重建/重缓冲）立即清零。
        s.on_underflow(t0);
        assert!(s.is_active());
        s.reset();
        assert!(!s.is_active());
        assert_eq!(s.streak_ms(t0 + Duration::from_millis(500)), 0);
    }
}

