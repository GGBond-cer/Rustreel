//! Decoder session over the official FFmpeg runtime: demux + video decode (D3D11VA
//! zero-copy) + audio decode. Public interface unchanged — the interpolation/render
//! pipeline is backend-agnostic.
use crate::ffi::*;
use std::ffi::CString;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Condvar, Mutex};

static OPEN_LOCK: Mutex<()> = Mutex::new(());

/// 解码池并发闸门：限制“正在建池/解码首帧待交付”的候选数量，避免快速切换时
/// 多路 hedged 竞速同时建出十几个 D3D11VA 帧池把显存和图形路径打满。
/// High（切视频/切清晰度/403 刷新）最多 3 路并发；Low（后台预取）最多 1 路，
/// 且仅在没有任何 High 活跃或等待时才能进入（Switch 永远优先）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpenPrio {
    High,
    Low,
}

struct OpenGateState {
    hi_active: usize,
    hi_waiting: usize,
    lo_active: usize,
}

static OPEN_GATE: (Mutex<OpenGateState>, Condvar) = (
    Mutex::new(OpenGateState { hi_active: 0, hi_waiting: 0, lo_active: 0 }),
    Condvar::new(),
);
const OPEN_GATE_HI_MAX: usize = 3;
const OPEN_GATE_LO_MAX: usize = 1;

/// 解码池并发名额的 RAII 句柄；Drop 时归还名额并唤醒等待者。
pub struct OpenPermit {
    prio: OpenPrio,
}

impl Drop for OpenPermit {
    fn drop(&mut self) {
        let (lock, cv) = &OPEN_GATE;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        match self.prio {
            OpenPrio::High => g.hi_active = g.hi_active.saturating_sub(1),
            OpenPrio::Low => g.lo_active = g.lo_active.saturating_sub(1),
        }
        cv.notify_all();
    }
}

fn open_gate_acquire(
    prio: OpenPrio,
    cancel: Option<&(dyn Fn() -> bool + Send + Sync)>,
) -> Result<OpenPermit, String> {
    let (lock, cv) = &OPEN_GATE;
    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if cancel.map(|c| c()).unwrap_or(false) {
            return Err("open canceled".into());
        }
        let can = match prio {
            OpenPrio::High => g.hi_active < OPEN_GATE_HI_MAX,
            OpenPrio::Low => g.hi_active == 0 && g.hi_waiting == 0 && g.lo_active < OPEN_GATE_LO_MAX,
        };
        if can {
            match prio {
                OpenPrio::High => g.hi_active += 1,
                OpenPrio::Low => g.lo_active += 1,
            }
            return Ok(OpenPermit { prio });
        }
        let waiting_hi = prio == OpenPrio::High;
        if waiting_hi {
            g.hi_waiting += 1;
        }
        let (ng, _) = cv
            .wait_timeout(g, std::time::Duration::from_millis(15))
            .unwrap_or_else(|e| e.into_inner());
        g = ng;
        if waiting_hi {
            g.hi_waiting = g.hi_waiting.saturating_sub(1);
        }
    }
}

/// Stage 1 A/B knobs: when > 0, override FFmpeg's default probesize (bytes) /
/// analyzeduration (microseconds) via avformat_open_input options. 0 = FFmpeg defaults.
/// The production defaults remain FFmpeg defaults until the A/B proves a safe win.
pub static PROBESIZE_OVERRIDE: AtomicI64 = AtomicI64::new(0);
pub static ANALYZEDURATION_OVERRIDE: AtomicI64 = AtomicI64::new(0);

macro_rules! trace { ($($a:tt)*) => { if std::env::var_os("TT_TRACE").is_some() { crate::logln!($($a)*); } } }

pub struct Session {
    pub f: *const Ffi,
    pub ic: Vp,
    pub vidx: i32,
    pub aidx: i32,
    pub vctx: Vp,
    pub actx: Vp,
    pub tb_num: i32,
    pub tb_den: i32,
    pub duration_s: f64,
    pub hwdev: Vp,   // AVBufferRef*, owned ref (may be null when hw=false)
    pub device: Vp,  // ID3D11Device* borrowed from hwdev hwctx
    pub vcodec_name: String,
    pub acodec_name: String,
    pub codec_id: i32,
    pub profile: i32,
    pub level: i32,
    pub width: i32,
    pub height: i32,
    pub bit_rate: i64,
    pub fps_num: i32,
    pub fps_den: i32,
    pub hw_active: bool,
    /// Stage 1: effective hw frames pool sw_format (NV12 for 8-bit, P010 for HEVC Main10).
    pub sw_format: i32,
    /// Number of slices requested for the own hw frames pool (base 16 + extra_hw_frames).
    pub pool_slices: i32,
    pub tex_w: i32,
    pub tex_h: i32,
    pub hwframes: Vp,
    /// 建池时占用的并发闸门名额；open_one_candidate 取走后在其返回时释放。
    pub gate_permit: Option<OpenPermit>,
    // ---- audio stream info ----
    pub a_sample_rate: i32, // AVCodecParameters.sample_rate
    pub a_channels: i32,    // AVCodecParameters.ch_layout.nb_channels
    pub atb_num: i32,       // audio stream time_base num
    pub atb_den: i32,       // audio stream time_base den
}

impl Session {
    /// Open url. `hwdev_in`: reuse an existing D3D11VA AVBufferRef (switching / reconnect).
    pub unsafe fn open(
        f: &Ffi,
        url: &str,
        hw: bool,
        extra_hw_frames: i32,
        threads: i32,
        hwdev_in: Option<Vp>,
    ) -> Result<Session, String> {
        Session::open_retries(f, url, hw, extra_hw_frames, threads, hwdev_in, 10)
    }

    /// Same as `open`, with an explicit number of `avformat_open_input` attempts (shell uses 1-2
    /// for fast failure so the 403 refresh chain can kick in without a 6 s retry stall).
    pub unsafe fn open_retries(
        f: &Ffi,
        url: &str,
        hw: bool,
        extra_hw_frames: i32,
        threads: i32,
        hwdev_in: Option<Vp>,
        attempts: u32,
    ) -> Result<Session, String> {
        Session::open_retries_timeout(f, url, hw, extra_hw_frames, threads, hwdev_in, attempts, 0)
    }

    /// M5: `open_retries` with an FFmpeg protocol I/O timeout (`rw_timeout` + `timeout`, µs).
    /// The shell uses a bounded timeout so a slow CDN open fails over instead of hanging ~7 s.
    pub unsafe fn open_retries_timeout(
        f: &Ffi,
        url: &str,
        hw: bool,
        extra_hw_frames: i32,
        threads: i32,
        hwdev_in: Option<Vp>,
        attempts: u32,
        timeout_ms: u32,
    ) -> Result<Session, String> {
        Session::open_inner(f, url, hw, extra_hw_frames, threads, hwdev_in, attempts, timeout_ms, 0, None, None) // 0 = auto: HEVC Main10 -> P010, else NV12
    }

    /// 与 `open_retries_timeout` 相同，但额外支持：
    /// - `prio`：建池前申请解码池并发名额（High=切视频/质量/刷新，Low=后台预取）；
    /// - `cancel`：在 HTTP 等待、流信息探测、等锁与建池前检查取消，被取代/落败的候选
    ///   不再白白创建 24-slice 帧池。
    pub unsafe fn open_retries_timeout_cancel(
        f: &Ffi,
        url: &str,
        hw: bool,
        extra_hw_frames: i32,
        threads: i32,
        hwdev_in: Option<Vp>,
        attempts: u32,
        timeout_ms: u32,
        prio: Option<OpenPrio>,
        cancel: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<Session, String> {
        Session::open_inner(f, url, hw, extra_hw_frames, threads, hwdev_in, attempts, timeout_ms, 0, prio, cancel)
    }

    /// Stage 0：探针用的同一打开路径，但 hw frames 池的 `sw_format` 由调用方指定
    /// （NV12 / P010 等；像素格式 id 一律由 `av_get_pix_fmt` 运行时按名解析，不硬编码编号）。
    pub unsafe fn open_with_sw_format(
        f: &Ffi,
        url: &str,
        hw: bool,
        extra_hw_frames: i32,
        threads: i32,
        hwdev_in: Option<Vp>,
        attempts: u32,
        timeout_ms: u32,
        sw_format: i32,
    ) -> Result<Session, String> {
        Session::open_inner(f, url, hw, extra_hw_frames, threads, hwdev_in, attempts, timeout_ms, sw_format, None, None)
    }

    unsafe fn open_inner(
        f: &Ffi,
        url: &str,
        hw: bool,
        extra_hw_frames: i32,
        threads: i32,
        hwdev_in: Option<Vp>,
        attempts: u32,
        timeout_ms: u32,
        sw_format: i32,
        prio: Option<OpenPrio>,
        cancel: Option<&(dyn Fn() -> bool + Send + Sync)>,
    ) -> Result<Session, String> {
        let canceled = || cancel.map(|c| c()).unwrap_or(false);
        let curl = CString::new(url).unwrap();
        let mut ic: Vp = std::ptr::null_mut();
        let mut r = -1;
        // Douyin's signed play URLs answer 403 to FFmpeg's default "Lavf/x" UA and to requests
        // without a douyin.com referer; the browser UA + referer pair is what the CDN checks.
        let is_http = url.starts_with("http://") || url.starts_with("https://");
        let mut opts: Vp = std::ptr::null_mut();
        if is_http {
            let k_ua = CString::new("user_agent").unwrap();
            let v_ua = CString::new("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36").unwrap();
            let k_ref = CString::new("referer").unwrap();
            let v_ref = CString::new("https://www.douyin.com/").unwrap();
            (f.av_dict_set)(&mut opts, k_ua.as_ptr(), v_ua.as_ptr(), 0);
            (f.av_dict_set)(&mut opts, k_ref.as_ptr(), v_ref.as_ptr(), 0);
            if timeout_ms > 0 {
                let tv = CString::new((timeout_ms as u64 * 1000).to_string()).unwrap();
                let k_rw = CString::new("rw_timeout").unwrap();
                let k_to = CString::new("timeout").unwrap();
                (f.av_dict_set)(&mut opts, k_rw.as_ptr(), tv.as_ptr(), 0);
                (f.av_dict_set)(&mut opts, k_to.as_ptr(), tv.as_ptr(), 0);
            }
        }
        // Stage 1 A/B: optional probesize / analyzeduration override (microseconds for duration).
        let _ps_k = CString::new("probesize").unwrap();
        let _ad_k = CString::new("analyzeduration").unwrap();
        let mut _ps_v: Option<CString> = None;
        let mut _ad_v: Option<CString> = None;
        let ps_ov = PROBESIZE_OVERRIDE.load(Ordering::Relaxed);
        let ad_ov = ANALYZEDURATION_OVERRIDE.load(Ordering::Relaxed);
        if ps_ov > 0 {
            let v = CString::new(ps_ov.to_string()).unwrap();
            (f.av_dict_set)(&mut opts, _ps_k.as_ptr(), v.as_ptr(), 0);
            _ps_v = Some(v);
        }
        if ad_ov > 0 {
            let v = CString::new(ad_ov.to_string()).unwrap();
            (f.av_dict_set)(&mut opts, _ad_k.as_ptr(), v.as_ptr(), 0);
            _ad_v = Some(v);
        }
        if ps_ov > 0 || ad_ov > 0 {
            crate::logln!("[decoder] open opts probesize={} analyzeduration={} (override)", ps_ov, ad_ov);
        }
        for attempt in 0..attempts.max(1) {
            if canceled() {
                break;
            }
            r = (f.avformat_open_input)(&mut ic, curl.as_ptr(), std::ptr::null_mut(), &mut opts);
            if r >= 0 { break; }
            trace!("[trace] open attempt {} rc={}", attempt, r);
            // Sleep in short slices so a superseded candidate leaves promptly.
            for _ in 0..6 {
                if canceled() { break; }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        if !opts.is_null() {
            (f.av_dict_free)(&mut opts);
        }
        if r < 0 {
            if canceled() {
                return Err("open canceled".into());
            }
            return Err(format!("avformat_open_input: {}", f.err_str(r)));
        }
        if canceled() {
            (f.avformat_close_input)(&mut ic);
            return Err("open canceled".into());
        }
        trace!("[trace] open_input ok ic={:?}", ic);
        let r = (f.avformat_find_stream_info)(ic, std::ptr::null_mut());
        if r < 0 {
            (f.avformat_close_input)(&mut ic);
            return Err(format!("avformat_find_stream_info: {}", f.err_str(r)));
        }
        if canceled() {
            (f.avformat_close_input)(&mut ic);
            return Err("open canceled".into());
        }

        trace!("[trace] find_stream_info r={}", r);
        let mut dummy: Vp = std::ptr::null_mut();
        let vidx = (f.av_find_best_stream)(ic, 0, -1, -1, &mut dummy, 0);
        trace!("[trace] vidx={} nb={}", vidx, fmt_ctx(ic).nb_streams);
        if vidx < 0 {
            (f.avformat_close_input)(&mut ic);
            return Err(format!("no video stream: {}", f.err_str(vidx)));
        }
        let fc = fmt_ctx(ic);
        let nb = fc.nb_streams as i32;
        let streams = fc.streams;
        let mut aidx = -1i32;
        for i in 0..nb {
            let st = *streams.add(i as usize);
            if (*st).codecpar.is_null() { continue; }
            if codecpar((*st).codecpar as Vp).codec_type == 1 {
                aidx = i;
                break;
            }
        }

        trace!("[trace] aidx={}", aidx);
        let vst = &*(*streams.add(vidx as usize));
        let vpar = codecpar(vst.codecpar as Vp);
        let codec_id = vpar.codec_id;
        let profile = vpar.profile;
        let level = vpar.level;
        let width = vpar.width;
        let height = vpar.height;
        let bit_rate = vpar.bit_rate;
        let tb_num = vst.time_base.num;
        let tb_den = vst.time_base.den;
        let fps_num = vst.avg_frame_rate.num;
        let fps_den = vst.avg_frame_rate.den;
        let dur_raw = fc.duration;
        let duration_s = if dur_raw > 0 && dur_raw != i64::MIN {
            dur_raw as f64 / 1_000_000.0
        } else {
            0.0
        };
        let vcodec_name = f.codec_name(codec_id);
        trace!("[trace] codec_id={} name={} {}x{} tb={}/{} dur={}", codec_id, vcodec_name, width, height, tb_num, tb_den, duration_s);

        // ---- audio stream info (read before we build decoders) ----
        let mut a_sample_rate = 0i32;
        let mut a_channels = 0i32;
        let mut atb_num = 1i32;
        let mut atb_den = 1i32;
        if aidx >= 0 {
            let ast = &*(*streams.add(aidx as usize));
            let apar = codecpar(ast.codecpar as Vp);
            a_channels = apar.ch_layout.nb_channels;
            a_sample_rate = apar.sample_rate;
            atb_num = ast.time_base.num;
            atb_den = ast.time_base.den;
        }

        // ---- video decoder ----
        let codec = (f.avcodec_find_decoder)(codec_id);
        if codec.is_null() {
            (f.avformat_close_input)(&mut ic);
            return Err(format!("avcodec_find_decoder failed for {}", vcodec_name));
        }
        let mut vctx = (f.avcodec_alloc_context3)(codec);
        if vctx.is_null() {
            (f.avformat_close_input)(&mut ic);
            return Err("avcodec_alloc_context3 null".into());
        }
        let r = (f.avcodec_parameters_to_context)(vctx, vst.codecpar as Vp);
        if r < 0 {
            (f.avcodec_free_context)(&mut vctx);
            (f.avformat_close_input)(&mut ic);
            return Err(format!("avcodec_parameters_to_context: {}", f.err_str(r)));
        }
        // best_effort_timestamp is expressed in pkt_timebase units; pin it to the stream
        // time_base so the shell's pts->µs arithmetic (sess.tb()) stays exact.
        codec_ctx_mut(vctx).pkt_timebase = vst.time_base;

        trace!("[trace] vctx={:?} opening codec", vctx);
        let mut hwdev: Vp = std::ptr::null_mut();
        let mut device: Vp = std::ptr::null_mut();
        let mut hw_active = false;
        let mut tw = 0i32;
        let mut th = 0i32;
        let mut hwframes: Vp = std::ptr::null_mut();
        // 解码池并发闸门：只在真正要建 D3D11VA 帧池之前申请名额；
        // 之前的 HTTP/探流阶段被取消的候选不会占用名额，也不会建池。
        let mut gate_permit: Option<OpenPermit> = None;
        if hw {
            if let Some(pr) = prio {
                match open_gate_acquire(pr, cancel) {
                    Ok(p) => gate_permit = Some(p),
                    Err(e) => {
                        (f.avcodec_free_context)(&mut vctx);
                        (f.avformat_close_input)(&mut ic);
                        return Err(e);
                    }
                }
            }
        }
        if canceled() {
            (f.avcodec_free_context)(&mut vctx);
            (f.avformat_close_input)(&mut ic);
            return Err("open canceled".into());
        }
        let _open_guard = if hw { Some(OPEN_LOCK.lock().unwrap_or_else(|e| e.into_inner())) } else { None };
        // 等 OPEN_LOCK 期间可能已被更新请求取代：拿到锁后、建池前再确认一次。
        if canceled() {
            (f.avcodec_free_context)(&mut vctx);
            (f.avformat_close_input)(&mut ic);
            return Err("open canceled".into());
        }
        // Stage 1: automatic frames-pool pixel format. HEVC Main10 (profile==2) needs a P010 pool
        // (NV12 pool would silently downgrade Main10 to software decode); every 8-bit stream keeps NV12.
        // An explicit non-zero sw_format (p010probe / tests) bypasses the auto rule.
        let eff_sw = if sw_format == 0 {
            if vcodec_name == "hevc" && profile == 2 {
                let p010 = pix_p010();
                if p010 >= 0 {
                    p010
                } else {
                    crate::logln!("[decode] p010le pixel format unavailable, fallback NV12 (Main10 may use sw decode)");
                    pix_nv12()
                }
            } else {
                pix_nv12()
            }
        } else {
            sw_format
        };
        let pool_slices = 16 + if extra_hw_frames > 0 { extra_hw_frames } else { 0 };
        if hw {
            crate::logln!(
                "[decode] pool sw_format={} ({}) profile={} codec={} {}x{} slices={} extra={}",
                eff_sw,
                if eff_sw == pix_nv12() { "nv12" } else if vcodec_name == "hevc" && profile == 2 { "p010" } else { "explicit" },
                profile, vcodec_name, width, height, pool_slices, extra_hw_frames
            );
            if let Some(h) = hwdev_in {
                hwdev = (f.av_buffer_ref)(h);
            } else {
                let r = (f.av_hwdevice_ctx_create)(&mut hwdev, hwdev_d3d11va(), std::ptr::null(), std::ptr::null_mut(), 0);
                if r < 0 {
                    (f.avcodec_free_context)(&mut vctx);
                    (f.avformat_close_input)(&mut ic);
                    return Err(format!("av_hwdevice_ctx_create(D3D11VA): {}", f.err_str(r)));
                }
            }
            let d3d_dev = buffer_ref(hwdev).data as *const AVHWDeviceContext;
            let d3dctx = (*d3d_dev).hwctx as *const AVD3D11VADeviceContext;
            device = (*d3dctx).device;
            trace!("[trace] hwdev={:?} device={:?}", hwdev, device);
            // hw decode: get_format_cb picks D3D11 (strictly — no sw fallback), and the
            // per-context hw_frames_ctx registry below injects this session's own frames pool.
            GET_FORMAT_HW.store(true, Ordering::Relaxed);
            let vc = codec_ctx_mut(vctx);
            vc.get_format = Some(get_format_cb);
            vc.hw_device_ctx = (f.av_buffer_ref)(hwdev) as *mut AVBufferRef;
            vc.extra_hw_frames = extra_hw_frames;
            // own hw frames ctx: decoder pool texture array + SHADER_RESOURCE bind flag so we can SRV slices
            let align: i32 = if vcodec_name == "hevc" || vcodec_name == "av1" { 128 } else { 16 };
            tw = (width + align - 1) & !(align - 1);
            th = (height + align - 1) & !(align - 1);
            let frames = (f.av_hwframe_ctx_alloc)(hwdev);
            if frames.is_null() {
                (f.av_buffer_unref)(&mut hwdev);
                (f.avcodec_free_context)(&mut vctx);
                (f.avformat_close_input)(&mut ic);
                return Err("av_hwframe_ctx_alloc null".into());
            }
            let hf = hwframes_ctx_mut(buffer_ref(frames).data as Vp);
            hf.format = pix_d3d11();
            hf.sw_format = eff_sw;
            hf.width = tw;
            hf.height = th;
            let base_pool: i32 = 16;
            hf.initial_pool_size = base_pool + if extra_hw_frames > 0 { extra_hw_frames } else { 0 };
            let fhw = hf.hwctx as *mut AVD3D11VAFramesContext;
            (*fhw).BindFlags = D3D11_BIND_DECODER_SR; // DECODER(0x200) | SHADER_RESOURCE(0x8)
            let r = (f.av_hwframe_ctx_init)(frames);
            if r < 0 {
                let mut fr0 = frames; (f.av_buffer_unref)(&mut fr0);
                (f.av_buffer_unref)(&mut hwdev);
                (f.avcodec_free_context)(&mut vctx);
                (f.avformat_close_input)(&mut ic);
                return Err(format!("av_hwframe_ctx_init: {}", f.err_str(r)));
            }
            GF_BUFREF.store((f.av_buffer_ref) as *const () as *mut std::ffi::c_void, Ordering::Relaxed);
            // 1.0.28: get_format 实际在首帧解码时才触发（ff_get_format 会先 unref 旧的
            // hw_frames_ctx），因此按 AVCodecContext 指针登记本会话自己的帧池；回调里
            // 精确注入，不再用进程级共享槽，避免并发预取/竞速会话串池造成偶发花屏。
            crate::ffi::register_hw_frames(vctx, frames);
            hwframes = frames;
            trace!("[trace] frames ctx {}x{} pool={} bindfl=0x208", tw, th, base_pool + extra_hw_frames);
            hw_active = !device.is_null();
        }
        if threads > 0 {
            codec_ctx_mut(vctx).thread_count = threads;
        }
        let r = (f.avcodec_open2)(vctx, codec, std::ptr::null_mut());
        if r < 0 {
            if !hwframes.is_null() {
                crate::ffi::unregister_hw_frames(vctx);
                (f.av_buffer_unref)(&mut hwframes);
            }
            if !hwdev.is_null() {
                (f.av_buffer_unref)(&mut hwdev);
            }
            (f.avcodec_free_context)(&mut vctx);
            (f.avformat_close_input)(&mut ic);
            return Err(format!("avcodec_open2(video {}): {}", vcodec_name, f.err_str(r)));
        }
        drop(_open_guard);

        trace!("[trace] avcodec_open2 rc={} vctx opened", r);
        // ---- audio decoder ----
        let mut actx: Vp = std::ptr::null_mut();
        let mut acodec_name = String::new();
        if aidx >= 0 {
            let ast = &*(*streams.add(aidx as usize));
            let apar = codecpar(ast.codecpar as Vp);
            let audio_codec_id = apar.codec_id;
            acodec_name = f.codec_name(audio_codec_id);
            let ac = (f.avcodec_find_decoder)(audio_codec_id);
            if !ac.is_null() {
                let c = (f.avcodec_alloc_context3)(ac);
                (f.avcodec_parameters_to_context)(c, ast.codecpar as Vp);
                codec_ctx_mut(c).pkt_timebase = ast.time_base;
                let r = (f.avcodec_open2)(c, ac, std::ptr::null_mut());
                if r == 0 {
                    actx = c;
                }
            }
        }

        Ok(Session {
            f,
            ic,
            vidx,
            aidx,
            vctx,
            actx,
            tb_num,
            tb_den,
            duration_s,
            hwdev,
            device,
            vcodec_name,
            acodec_name,
            codec_id,
            profile,
            level,
            width,
            height,
            bit_rate,
            fps_num,
            fps_den,
            hw_active,
            sw_format: eff_sw,
            pool_slices,
            tex_w: tw,
            tex_h: th,
            hwframes,
            gate_permit,
            a_sample_rate,
            a_channels,
            atb_num,
            atb_den,
        })
    }

    pub fn tb(&self) -> f64 {
        self.tb_num as f64 / self.tb_den as f64
    }

    pub fn atb(&self) -> f64 {
        self.atb_num as f64 / self.atb_den as f64
    }

    pub unsafe fn close(&mut self) {
        let f = &*self.f;
        if !self.vctx.is_null() {
            crate::ffi::unregister_hw_frames(self.vctx);
            let mut p = self.vctx;
            (f.avcodec_free_context)(&mut p);
            self.vctx = std::ptr::null_mut();
        }
        if !self.actx.is_null() {
            let mut p = self.actx;
            (f.avcodec_free_context)(&mut p);
            self.actx = std::ptr::null_mut();
        }
        if !self.hwframes.is_null() {
            (f.av_buffer_unref)(&mut self.hwframes);
            self.hwframes = std::ptr::null_mut();
        }
        if !self.hwdev.is_null() {
            (f.av_buffer_unref)(&mut self.hwdev);
            self.hwdev = std::ptr::null_mut();
        }
        if !self.ic.is_null() {
            (f.avformat_close_input)(&mut self.ic);
            self.ic = std::ptr::null_mut();
        }
        // 帧池与解码器全部释放后再归还并发名额。
        self.gate_permit = None;
    }
}

/// Convert FFmpeg color metadata into the 8 shader constants:
/// [y_sub, y_mul, c_sub, c_mul, rv, gu, gv, bu]
pub fn color_params(colorspace: i32, color_range: i32, height: i32) -> ([f32; 8], &'static str, &'static str) {
    // colorspace: 1 BT709, 5 BT470BG, 6 SMPTE170M, 9 BT2020_NCL, 10 BT2020_CL, 0 unknown
    let (kr, kb, space) = match colorspace {
        1 => (0.2126f32, 0.0722f32, "bt709"),
        5 | 6 => (0.299, 0.114, "bt601"),
        9 | 10 => (0.2627, 0.0593, "bt2020"),
        _ => {
            if height >= 720 {
                (0.2126, 0.0722, "default->709")
            } else {
                (0.299, 0.114, "default->601")
            }
        }
    };
    let kg = 1.0 - kr - kb;
    let rv = 2.0 * (1.0 - kr);
    let bu = 2.0 * (1.0 - kb);
    let gu = 2.0 * kb * (1.0 - kb) / kg;
    let gv = 2.0 * kr * (1.0 - kr) / kg;
    // color_range: 1 MPEG(limited), 2 JPEG(full), 0 unspecified -> treat as limited (video default)
    let (y_sub, y_mul, c_sub, c_mul, rng) = if color_range == 2 {
        (0.0f32, 1.0f32, 0.5f32, 1.0f32, "full")
    } else {
        (16.0 / 255.0, 255.0 / 219.0, 128.0 / 255.0, 255.0 / 224.0, "limited")
    };
    ([y_sub, y_mul, c_sub, c_mul, rv, gu, gv, bu], space, rng)
}

#[cfg(test)]
mod open_gate_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// 仅此测试触碰全局闸门：依次验证 High 上限 3、取消退出排队、Low 让位 High、
    /// Low 活跃时 High 仍可立即进入。
    #[test]
    fn gate_caps_high_and_defers_low() {
        let h1 = open_gate_acquire(OpenPrio::High, None).unwrap();
        let h2 = open_gate_acquire(OpenPrio::High, None).unwrap();
        let h3 = open_gate_acquire(OpenPrio::High, None).unwrap();

        // 第 4 个 High 必须排队，取消后返回 Err。
        let cancel4 = Arc::new(AtomicBool::new(false));
        let c4 = cancel4.clone();
        let t4 = std::thread::spawn(move || {
            let start = Instant::now();
            let cf = || c4.load(Ordering::SeqCst);
            let r = open_gate_acquire(OpenPrio::High, Some(&cf));
            (r.is_err(), start.elapsed())
        });
        std::thread::sleep(Duration::from_millis(60));
        cancel4.store(true, Ordering::SeqCst);
        let (err4, waited) = t4.join().unwrap();
        assert!(err4, "4th high should be canceled while 3 are active");
        assert!(waited >= Duration::from_millis(50), "4th high should wait, waited {:?}", waited);

        // High 活跃时 Low 不能进入；High 全部释放后 Low 才能拿到名额。
        let lo_got = Arc::new(AtomicBool::new(false));
        let lo_cancel = Arc::new(AtomicBool::new(false));
        let lg = lo_got.clone();
        let lc = lo_cancel.clone();
        let (tx_lo, rx_lo) = mpsc::channel::<bool>();
        let tl = std::thread::spawn(move || {
            let cf = || lc.load(Ordering::SeqCst);
            let r = open_gate_acquire(OpenPrio::Low, Some(&cf));
            if r.is_ok() {
                lg.store(true, Ordering::SeqCst);
            }
            let _ = tx_lo.send(r.is_ok());
            r
        });
        std::thread::sleep(Duration::from_millis(60));
        assert!(!lo_got.load(Ordering::SeqCst), "low must wait while high is active");
        drop(h1);
        std::thread::sleep(Duration::from_millis(40));
        assert!(!lo_got.load(Ordering::SeqCst), "low must wait while high is still active");
        drop(h2);
        drop(h3);
        let got = rx_lo.recv_timeout(Duration::from_secs(1)).expect("low should acquire once high is idle");
        assert!(got);
        let low_permit = tl.join().unwrap().expect("low permit");
        // Low 活跃期间 High 仍可立即进入（Switch 永远优先，不被后台预取卡住）。
        let h4 = open_gate_acquire(OpenPrio::High, None).expect("high should not be blocked by low");
        drop(h4);
        drop(low_permit);
    }
}