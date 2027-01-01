//! Decoder session over the official FFmpeg runtime: demux + video decode (D3D11VA
//! zero-copy) + audio decode. Public interface unchanged — the interpolation/render
//! pipeline is backend-agnostic.
use crate::ffi::*;
use std::cell::{Cell, RefCell};
use std::ffi::CString;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::time::Instant;

const FF_LOG_INFO: i32 = 32;
const FF_LOG_TRACE: i32 = 56;

static LOG_FMT_LINE2: AtomicUsize = AtomicUsize::new(0);
static LOG_DEFAULT_CB: AtomicUsize = AtomicUsize::new(0);
static DIAG_INIT: Once = Once::new();

#[derive(Clone, Default)]
pub struct ReadDiag {
    pub requests: u32,
    pub http_status: i32,
    pub premature_at: i64,
    pub premature_end: i64,
    pub last_err: String,
    pub req_age_ms: i64,
}

struct DiagTls {
    mode: Cell<u8>,
    ic: Cell<usize>,
    url_ctx: Cell<usize>,
    reqs: Cell<u32>,
    status: Cell<i32>,
    prem_at: Cell<i64>,
    prem_end: Cell<i64>,
    last_err: RefCell<String>,
    req_at: Cell<Option<Instant>>,
}

impl DiagTls {
    fn new() -> DiagTls {
        DiagTls {
            mode: Cell::new(0),
            ic: Cell::new(0),
            url_ctx: Cell::new(0),
            reqs: Cell::new(0),
            status: Cell::new(0),
            prem_at: Cell::new(-1),
            prem_end: Cell::new(-1),
            last_err: RefCell::new(String::new()),
            req_at: Cell::new(None),
        }
    }
}

thread_local! {
    static DIAG: DiagTls = DiagTls::new();
}

static DIAG_SHARED: Mutex<Vec<(usize, ReadDiag)>> = Mutex::new(Vec::new());

fn publish_shared(d: &DiagTls) {
    let ic = d.ic.get();
    if ic == 0 {
        return;
    }
    let snap = read_tls(d);
    if let Ok(mut g) = DIAG_SHARED.lock() {
        if let Some(e) = g.iter_mut().find(|x| x.0 == ic) {
            e.1 = snap;
        } else {
            if g.len() >= 16 {
                g.remove(0);
            }
            g.push((ic, snap));
        }
    }
}

pub fn diag_snapshot_for(ic: Vp) -> Option<ReadDiag> {
    if ic.is_null() {
        return None;
    }
    let addr = ic as usize;
    DIAG_SHARED.lock().ok().and_then(|g| g.iter().find(|x| x.0 == addr).map(|x| x.1.clone()))
}

pub fn diag_forget_session(ic: Vp) {
    if ic.is_null() {
        return;
    }
    let addr = ic as usize;
    if let Ok(mut g) = DIAG_SHARED.lock() {
        g.retain(|x| x.0 != addr);
    }
}

#[cfg(test)]
fn diag_shared_len() -> usize {
    DIAG_SHARED.lock().map(|g| g.len()).unwrap_or(0)
}

fn parse_i32_after(s: &str, marker: &str) -> Option<i32> {
    let i = s.find(marker)?;
    let rest = &s[i + marker.len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<i32>().ok()
}

fn parse_premature(s: &str) -> Option<(i64, i64)> {
    let i = s.find("Stream ends prematurely at ")?;
    let rest = &s[i + "Stream ends prematurely at ".len()..];
    let comma = rest.find(", should be ")?;
    let a = rest[..comma].trim().parse::<i64>().ok()?;
    let tail = &rest[comma + ", should be ".len()..];
    let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
    let b = digits.parse::<i64>().ok()?;
    Some((a, b))
}

fn parse_reply_status(s: &str) -> Option<i32> {
    if !s.contains("HTTP reply header") && !s.contains("HTTP/1.") {
        return None;
    }
    let i = s.find("HTTP/1.")?;
    let rest = &s[i..];
    let sp = rest.find(' ')?;
    let after = rest[sp + 1..].trim_start();
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    let code = digits.parse::<i32>().ok()?;
    if (100..600).contains(&code) { Some(code) } else { None }
}

fn diag_ingest(d: &DiagTls, line: &str, level: i32) {
    if line.contains("request: ") && line.find("request: ").map(|i| {
        let after = line[i + "request: ".len()..].trim_start();
        after.starts_with("GET ") || after.starts_with("POST ") || after.starts_with("HEAD ")
    }).unwrap_or(false) {
        d.reqs.set(d.reqs.get().saturating_add(1));
        d.req_at.set(Some(Instant::now()));
        d.prem_at.set(-1);
        d.prem_end.set(-1);
        if let Ok(mut g) = d.last_err.try_borrow_mut() {
            g.clear();
        }
        publish_shared(d);
        return;
    }
    if let Some((a, b)) = parse_premature(line) {
        d.prem_at.set(a);
        d.prem_end.set(b);
    }
    if let Some(code) = parse_reply_status(line) {
        d.status.set(code);
    }
    if let Some(code) = parse_i32_after(line, "HTTP error ") {
        if (100..600).contains(&code) {
            d.status.set(code);
        }
    }
    if level <= 24 && !line.contains("://") && !line.contains("request: ") {
        let msg = match line.find("] ") {
            Some(i) => line[i + 2..].trim().to_string(),
            None => line.trim().to_string(),
        };
        if !msg.is_empty() {
            let clipped: String = msg.chars().take(160).collect();
            if let Ok(mut g) = d.last_err.try_borrow_mut() {
                *g = clipped;
            }
        }
    }
    publish_shared(d);
}

unsafe extern "C" fn ff_log_trampoline(avcl: *mut std::ffi::c_void, level: i32, fmt: *const std::ffi::c_char, vl: *mut std::ffi::c_void) {
    let fmt_addr = LOG_FMT_LINE2.load(Ordering::Relaxed);
    let def_addr = LOG_DEFAULT_CB.load(Ordering::Relaxed);
    if fmt_addr == 0 || def_addr == 0 {
        return;
    }
    let fmt_line2: unsafe extern "C" fn(*mut std::ffi::c_void, i32, *const std::ffi::c_char, *mut std::ffi::c_void, *mut std::ffi::c_char, i32, *mut i32) -> i32 = std::mem::transmute(fmt_addr);
    let default_cb: unsafe extern "C" fn(*mut std::ffi::c_void, i32, *const std::ffi::c_char, *mut std::ffi::c_void) = std::mem::transmute(def_addr);
    let captured = DIAG.try_with(|d| {
        let mode = d.mode.get();
        if mode == 0 {
            return false;
        }
        let a = avcl as usize;
        let want = if mode == 1 {
            true
        } else {
            if d.url_ctx.get() == 0 && d.ic.get() != 0 {
                let ic = d.ic.get() as Vp;
                let pb = fmt_ctx(ic).pb;
                if !pb.is_null() {
                    let op = (*(pb as *const AvioDiagView)).opaque as usize;
                    d.url_ctx.set(op);
                }
            }
            let url_hit = d.url_ctx.get() != 0 && a == d.url_ctx.get();
            let ic_hit = a == d.ic.get() && level <= FF_LOG_INFO;
            url_hit || ic_hit
        };
        if !want {
            return false;
        }
        let mut buf = [0i8; 1200];
        let mut print_prefix = 1i32;
        let n = fmt_line2(avcl, level, fmt, vl, buf.as_mut_ptr() as *mut std::ffi::c_char, buf.len() as i32, &mut print_prefix);
        if n > 0 {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let bytes: Vec<u8> = buf[..end].iter().map(|&c| c as u8).collect();
            let line = String::from_utf8_lossy(&bytes);
            diag_ingest(d, &line, level);
        }
        true
    }).unwrap_or(false);
    if captured {
        if level <= FF_LOG_INFO {
            default_cb(avcl, level, fmt, vl);
        }
    } else if level <= FF_LOG_INFO {
        default_cb(avcl, level, fmt, vl);
    }
}

pub unsafe fn diag_init(f: &Ffi) {
    DIAG_INIT.call_once(|| {
        LOG_FMT_LINE2.store(f.av_log_format_line2 as usize, Ordering::Relaxed);
        LOG_DEFAULT_CB.store(f.av_log_default_callback as usize, Ordering::Relaxed);
        (f.av_log_set_level)(FF_LOG_TRACE);
        (f.av_log_set_callback)(Some(ff_log_trampoline));
    });
}

pub fn diag_begin_open() {
    DIAG.with(|d| {
        d.mode.set(1);
        d.ic.set(0);
        d.url_ctx.set(0);
        d.reqs.set(0);
        d.status.set(0);
        d.prem_at.set(-1);
        d.prem_end.set(-1);
        d.req_at.set(None);
        if let Ok(mut g) = d.last_err.try_borrow_mut() {
            g.clear();
        }
    });
}

pub fn diag_end_open() -> ReadDiag {
    DIAG.with(|d| {
        let snap = read_tls(d);
        d.mode.set(0);
        d.ic.set(0);
        d.url_ctx.set(0);
        snap
    })
}

fn read_tls(d: &DiagTls) -> ReadDiag {
    let now = Instant::now();
    ReadDiag {
        requests: d.reqs.get(),
        http_status: d.status.get(),
        premature_at: d.prem_at.get(),
        premature_end: d.prem_end.get(),
        last_err: d.last_err.try_borrow().map(|g| g.clone()).unwrap_or_default(),
        req_age_ms: d.req_at.get().map(|t| now.saturating_duration_since(t).as_millis().min(i64::MAX as u128) as i64).unwrap_or(-1),
    }
}

pub fn diag_bind_session(ic: Vp, req0: u32, status0: i32, _opened_at: Instant) {
    DIAG.with(|d| {
        d.mode.set(2);
        d.ic.set(ic as usize);
        d.url_ctx.set(0);
        d.reqs.set(req0);
        d.status.set(status0);
        d.prem_at.set(-1);
        d.prem_end.set(-1);
        d.req_at.set(Some(Instant::now()));
        if let Ok(mut g) = d.last_err.try_borrow_mut() {
            g.clear();
        }
        publish_shared(d);
    });
}

pub fn diag_snapshot() -> ReadDiag {
    DIAG.with(|d| read_tls(d))
}

pub unsafe fn avio_diag(ic: Vp, f: &Ffi) -> (i64, i64, i64, i64, i64) {
    if ic.is_null() {
        return (-1, -1, -1, -1, -1);
    }
    let pb = fmt_ctx(ic).pb;
    if pb.is_null() {
        return (-1, -1, -1, -1, -1);
    }
    let v = &*(pb as *const AvioDiagView);
    let total = (f.avio_size)(pb);
    let tail = &*((pb as *const u8).add(std::mem::size_of::<AvioDiagView>()) as *const FfioDiagTail);
    (tail.bytes_read, total, v.pos, v.error as i64, tail.seek_count as i64)
}

static OPEN_LOCK: Mutex<()> = Mutex::new(());

/// FFmpeg AVIO 打断回调（interrupt_callback）：返回非 0 时阻塞中的 av_read_frame /
/// av_seek_frame 会尽快以 AVERROR_EXIT 返回。opaque 指向 Session 持有的 AtomicBool。
unsafe extern "C" fn avio_interrupt_cb(opaque: Vp) -> i32 {
    if opaque.is_null() {
        return 0;
    }
    let flag = &*(opaque as *const AtomicBool);
    if flag.load(Ordering::Relaxed) { 1 } else { 0 }
}

/// 给格式上下文挂/摘打断回调。`flag` 的生命周期由调用方保证（Session 持有一份 Arc，
/// 关闭前先摘掉回调再释放格式上下文）。
unsafe fn set_interrupt_callback(ic: Vp, flag: Option<&Arc<AtomicBool>>) {
    if ic.is_null() {
        return;
    }
    let cb = match flag {
        Some(f) => AVIOInterruptCB {
            callback: avio_interrupt_cb as *const () as Vp,
            opaque: Arc::as_ptr(f) as *const () as Vp,
        },
        None => AVIOInterruptCB { callback: std::ptr::null_mut(), opaque: std::ptr::null_mut() },
    };
    fmt_ctx_mut(ic).interrupt_callback = cb;
}

pub type OpenCancelArc = Arc<dyn Fn() -> bool + Send + Sync>;

/// 会话级 AVIO 打断桥接上下文：以 Arc 分配在堆上并由 Session 持有到 avformat_close_input 完成之后，
/// 因此 avformat_open_input 把 {callback, opaque} 按值复制进各层 URLContext 后，opaque 永远指向有效堆内存。
/// 槽内 cancel 用 Option<Arc<...>> 存放，平时为 None；读写均在 Mutex 下且回调先克隆 Arc 出锁再调用。
pub struct ReadStallWatch {
    base: Instant,
    last_ms: AtomicU64,
    limit_ms: AtomicU64,
}

impl ReadStallWatch {
    pub fn new(limit_ms: u64) -> Self {
        ReadStallWatch { base: Instant::now(), last_ms: AtomicU64::new(0), limit_ms: AtomicU64::new(limit_ms) }
    }
    pub fn touch(&self) {
        self.last_ms.store(self.base.elapsed().as_millis().min(u64::MAX as u128) as u64, Ordering::Relaxed);
    }
    pub fn limit_ms(&self) -> u64 {
        self.limit_ms.load(Ordering::Relaxed)
    }
    pub fn quiet_ms(&self) -> u64 {
        let now = self.base.elapsed().as_millis().min(u64::MAX as u128) as u64;
        now.saturating_sub(self.last_ms.load(Ordering::Relaxed))
    }
    pub fn tripped(&self) -> bool {
        let lim = self.limit_ms.load(Ordering::Relaxed);
        lim > 0 && self.quiet_ms() >= lim
    }
}

struct InterruptBridge {
    interrupt: Arc<AtomicBool>,
    cancel_slot: std::sync::Mutex<Option<OpenCancelArc>>,
    read_stall: std::sync::Mutex<Option<Arc<ReadStallWatch>>>,
}

unsafe extern "C" fn bridge_interrupt_cb(opaque: Vp) -> i32 {
    if opaque.is_null() {
        return 0;
    }
    let b = &*(opaque as *const InterruptBridge);
    if b.interrupt.load(Ordering::Relaxed) {
        return 1;
    }
    if let Ok(g) = b.read_stall.lock() {
        if let Some(w) = g.as_ref() {
            if w.tripped() {
                return 1;
            }
        }
    }
    let cb = b.cancel_slot.lock().ok().and_then(|g| g.clone());
    if let Some(c) = cb {
        if c() {
            return 1;
        }
    }
    0
}

// 桥接传导依赖说明：本函数写公开 AVFormatContext.interrupt_callback，由 avformat_open_input 按值复制进各层底层 URLContext。
// 本机钉版 FFmpeg 8.1 的私有 URLContext 内部结构中 interrupt_callback 位于偏移 48（私有内部布局，非公开 ABI 稳定性承诺），
// 阻塞中的协议/socket 层读取轮询的是该 URLContext 内的这份回调，其 opaque 指向堆上的 InterruptBridge。
// 注意：FFmpeg 升级必须复验偏移，否则取消静默失效（若私有 URLContext 布局或按值复制链路改变，桥接回调不再生效，阻塞读取将无法被 cancel 打断）。
unsafe fn set_bridge_interrupt_callback(ic: Vp, bridge: &Arc<InterruptBridge>) {
    if ic.is_null() {
        return;
    }
    fmt_ctx_mut(ic).interrupt_callback = AVIOInterruptCB {
        callback: bridge_interrupt_cb as *const () as Vp,
        opaque: Arc::as_ptr(bridge) as *const () as Vp,
    };
}

/// 已建立 Session 上阻塞窗口（如 av_seek_frame / decode_first_frame）的取消桥接作用域。
/// 会话在 open 时底层 URLContext 已指向 Session 的 InterruptBridge，这里只需在窗口期间把 cancel Arc
/// 放入共享槽，Drop 时清空槽位；同时借用 Session 保证作用域存活期间无法对 Session 调 close(&mut self)。
pub struct OpenCancelScope<'a> {
    bridge: Arc<InterruptBridge>,
    _sess: &'a Session,
}

impl<'a> OpenCancelScope<'a> {
    pub fn new(sess: &'a Session, cancel: Option<OpenCancelArc>) -> Self {
        if let Ok(mut g) = sess.interrupt_bridge.cancel_slot.lock() {
            *g = cancel;
        }
        unsafe { set_bridge_interrupt_callback(sess.ic, &sess.interrupt_bridge) };
        OpenCancelScope { bridge: sess.interrupt_bridge.clone(), _sess: sess }
    }
}

impl<'a> Drop for OpenCancelScope<'a> {
    fn drop(&mut self) {
        if let Ok(mut g) = self.bridge.cancel_slot.lock() {
            *g = None;
        }
    }
}

#[cfg(test)]
impl OpenCancelScope<'static> {
    pub fn bridge_ptr_for_test(sess: &Session) -> Vp {
        Arc::as_ptr(&sess.interrupt_bridge) as *const InterruptBridge as Vp
    }
}

/// 解码池并发闸门：限制“正在建池/解码首帧待交付”的候选数量，避免快速切换时
/// 多路 hedged 竞速同时建出十几个 D3D11VA 帧池把显存和图形路径打满。
/// High（切视频/切清晰度/403 刷新）最多 3 路并发；Low（后台预取）最多 1 路，
/// 且仅在没有任何 High 活跃或等待时才能进入（Switch 永远优先）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpenPrio {
    High,
    Low,
}

#[derive(Clone, Copy, Default)]
struct OpenGateState {
    hi_active: usize,
    hi_waiting: usize,
    lo_active: usize,
}

impl OpenGateState {
    fn can_enter(&self, prio: OpenPrio) -> bool {
        match prio {
            OpenPrio::High => self.hi_active < OPEN_GATE_HI_MAX,
            OpenPrio::Low => self.hi_active == 0 && self.hi_waiting == 0 && self.lo_active < OPEN_GATE_LO_MAX,
        }
    }

    fn on_enter(&mut self, prio: OpenPrio) {
        match prio {
            OpenPrio::High => self.hi_active += 1,
            OpenPrio::Low => self.lo_active += 1,
        }
    }

    fn on_leave(&mut self, prio: OpenPrio) {
        match prio {
            OpenPrio::High => self.hi_active = self.hi_active.saturating_sub(1),
            OpenPrio::Low => self.lo_active = self.lo_active.saturating_sub(1),
        }
    }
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
        g.on_leave(self.prio);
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
        if g.can_enter(prio) {
            g.on_enter(prio);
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

#[cfg(test)]
mod gate_permit_release_tests {
    use super::*;

    #[test]
    fn default_douyin_stream_headers_values_unchanged() {
        let h = default_stream_headers();
        assert_eq!(
            h.user_agent,
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
        );
        assert_eq!(h.referer.as_deref(), Some("https://www.douyin.com/"));
        assert_eq!(h.origin, None);
        let custom = StreamHeaders {
            user_agent: "UA-X".into(),
            referer: None,
            origin: Some("https://live.bilibili.com".into()),
        };
        assert_eq!(custom.user_agent, "UA-X");
        assert!(custom.referer.is_none());
        assert_eq!(custom.origin.as_deref(), Some("https://live.bilibili.com"));
    }

    #[test]
    fn holding_gate_through_playback_blocks_fourth_high_and_low_while_release_at_open_end_frees_them() {
        // 对照修前行为模型：分屏把 permit 一直握在 read_loop 整个生命周期里。
        let mut held_for_playback = OpenGateState::default();
        for _ in 0..3 {
            assert!(held_for_playback.can_enter(OpenPrio::High));
            held_for_playback.on_enter(OpenPrio::High);
        }
        assert!(!held_for_playback.can_enter(OpenPrio::High), "4th High blocked when 3 panes hold permits all playback");
        assert!(!held_for_playback.can_enter(OpenPrio::Low), "Low prefetch blocked while High permits held");

        // 修后行为模型：每路分屏 open 返回即 drop(sess.gate_permit.take())，建池名额立刻归还。
        let mut released_on_open_return = held_for_playback;
        for done_panes in 1..=3 {
            released_on_open_return.on_leave(OpenPrio::High);
            assert_eq!(released_on_open_return.hi_active, 3 - done_panes);
        }
        assert_eq!(released_on_open_return.hi_active, 0);
        assert!(released_on_open_return.can_enter(OpenPrio::High), "4th pane High open can enter immediately after prior open returns");
        released_on_open_return.on_enter(OpenPrio::High);
        assert_eq!(released_on_open_return.hi_active, 1);
        released_on_open_return.on_leave(OpenPrio::High);
        assert_eq!(released_on_open_return.hi_active, 0);
        assert!(released_on_open_return.can_enter(OpenPrio::Low), "Low prefetch can enter once High build slots released");

        let mut idle = OpenGateState::default();
        idle.on_leave(OpenPrio::High);
        idle.on_leave(OpenPrio::Low);
        assert_eq!((idle.hi_active, idle.lo_active), (0, 0), "extra drop must saturate at zero without underflow");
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
    /// AVIO 打断标志：true 时 FFmpeg 阻塞调用（av_read_frame 等）经 interrupt_callback 退出。
    pub interrupt: Arc<AtomicBool>,
    interrupt_bridge: Arc<InterruptBridge>,
    pub opened_at: Instant,
    pub http_reqs: u32,
    pub http_status: i32,
}

#[derive(Clone, Debug)]
pub struct StreamHeaders {
    pub user_agent: String,
    pub referer: Option<String>,
    pub origin: Option<String>,
}

pub fn default_stream_headers() -> StreamHeaders {
    StreamHeaders {
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".to_string(),
        referer: Some("https://www.douyin.com/".to_string()),
        origin: None,
    }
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
        Session::open_inner(f, url, hw, extra_hw_frames, threads, hwdev_in, attempts, timeout_ms, 0, None, None, None, false)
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
        cancel: Option<OpenCancelArc>,
    ) -> Result<Session, String> {
        Session::open_inner(f, url, hw, extra_hw_frames, threads, hwdev_in, attempts, timeout_ms, 0, prio, cancel, None, false)
    }

    pub unsafe fn open_retries_timeout_cancel_headers(
        f: &Ffi,
        url: &str,
        hw: bool,
        extra_hw_frames: i32,
        threads: i32,
        hwdev_in: Option<Vp>,
        attempts: u32,
        timeout_ms: u32,
        prio: Option<OpenPrio>,
        cancel: Option<OpenCancelArc>,
        headers: Option<&StreamHeaders>,
    ) -> Result<Session, String> {
        Session::open_inner(f, url, hw, extra_hw_frames, threads, hwdev_in, attempts, timeout_ms, 0, prio, cancel, headers, false)
    }

    pub unsafe fn open_retries_timeout_cancel_headers_vod(
        f: &Ffi,
        url: &str,
        hw: bool,
        extra_hw_frames: i32,
        threads: i32,
        hwdev_in: Option<Vp>,
        attempts: u32,
        timeout_ms: u32,
        prio: Option<OpenPrio>,
        cancel: Option<OpenCancelArc>,
        headers: Option<&StreamHeaders>,
    ) -> Result<Session, String> {
        Session::open_inner(f, url, hw, extra_hw_frames, threads, hwdev_in, attempts, timeout_ms, 0, prio, cancel, headers, true)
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
        Session::open_inner(f, url, hw, extra_hw_frames, threads, hwdev_in, attempts, timeout_ms, sw_format, None, None, None, false)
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
        cancel: Option<OpenCancelArc>,
        headers: Option<&StreamHeaders>,
        vod_reconnect: bool,
    ) -> Result<Session, String> {
        diag_init(f);
        diag_begin_open();
        let mut opened_at: Option<Instant> = None;
        let canceled = || cancel.as_ref().map(|c| c()).unwrap_or(false);
        let interrupt = Arc::new(AtomicBool::new(false));
        let bridge = Arc::new(InterruptBridge {
            interrupt: interrupt.clone(),
            cancel_slot: std::sync::Mutex::new(cancel.clone()),
            read_stall: std::sync::Mutex::new(None),
        });
        let curl = CString::new(url).map_err(|_| "url contains NUL byte".to_string())?;
        let mut ic: Vp = std::ptr::null_mut();
        // Douyin's signed play URLs answer 403 to FFmpeg's default "Lavf/x" UA and to requests
        // without a douyin.com referer; the browser UA + referer pair is what the CDN checks.
        let is_http = url.starts_with("http://") || url.starts_with("https://");
        let mut opts: Vp = std::ptr::null_mut();
        if is_http {
            let default_h = default_stream_headers();
            let h = headers.unwrap_or(&default_h);
            let k_ua = CString::new("user_agent").unwrap();
            let v_ua = CString::new(h.user_agent.as_str()).unwrap();
            (f.av_dict_set)(&mut opts, k_ua.as_ptr(), v_ua.as_ptr(), 0);
            let v_ref = h.referer.as_deref().filter(|s| !s.is_empty()).map(|r| CString::new(r).unwrap());
            if let Some(vr) = v_ref.as_ref() {
                let k_ref = CString::new("referer").unwrap();
                (f.av_dict_set)(&mut opts, k_ref.as_ptr(), vr.as_ptr(), 0);
            }
            let v_org = h.origin.as_deref().filter(|s| !s.is_empty()).map(|s| CString::new(s).unwrap());
            if let Some(vo) = v_org.as_ref() {
                let k_org = CString::new("origin").unwrap();
                (f.av_dict_set)(&mut opts, k_org.as_ptr(), vo.as_ptr(), 0);
            }
            if timeout_ms > 0 {
                let tv = CString::new((timeout_ms as u64 * 1000).to_string()).unwrap();
                let k_rw = CString::new("rw_timeout").unwrap();
                let k_to = CString::new("timeout").unwrap();
                (f.av_dict_set)(&mut opts, k_rw.as_ptr(), tv.as_ptr(), 0);
                (f.av_dict_set)(&mut opts, k_to.as_ptr(), tv.as_ptr(), 0);
            }
            if vod_reconnect {
                for (k, v) in [
                    ("reconnect", "1"),
                    ("reconnect_at_eof", "0"),
                    ("reconnect_on_network_error", "1"),
                    ("reconnect_delay_max", "2"),
                    ("reconnect_max_retries", "1"),
                ] {
                    let ck = CString::new(k).unwrap();
                    let cv = CString::new(v).unwrap();
                    (f.av_dict_set)(&mut opts, ck.as_ptr(), cv.as_ptr(), 0);
                }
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
        // 探测阶段底层 URLContext 从 ic 复制回调：这里挂堆上 bridge 的地址（Arc 常驻），并把 cancel Arc 放进共享槽。
        // 闭包内所有提前 Err 都只返回到闭包边界；闭包结束后（所有阻塞 FFmpeg 调用均已返回）立即清空槽中的 cancel Arc，
        // 后续各错误分支 close_input、返回 Session 以及 Session 生命周期内，AVIO 回调都只读 Arc 堆上的本地打断标志与空槽。
        if !ic.is_null() {
            set_bridge_interrupt_callback(ic, &bridge);
        }
        let prep: Result<(), String> = (|| {
            let mut open_rc = -1i32;
            for attempt in 0..attempts.max(1) {
                if canceled() {
                    return Err("open canceled".into());
                }
                // 按 avformat.h 接口约定：demux 的 interrupt_callback 必须在 avformat_open_input 前
                // 挂到用户预分配的 AVFormatContext 上，avio_open2 才会把它传导到协议/IO 层 URLContext。
                // avformat_open_input 失败会释放用户传入的 ic 并置 NULL，所以每轮重试若 ic 为空须重新分配挂载。
                if ic.is_null() {
                    ic = (f.avformat_alloc_context)();
                    if ic.is_null() {
                        return Err("avformat_alloc_context null".into());
                    }
                }
                set_bridge_interrupt_callback(ic, &bridge);
                open_rc = (f.avformat_open_input)(&mut ic, curl.as_ptr(), std::ptr::null_mut(), &mut opts);
                if open_rc >= 0 { break; }
                trace!("[trace] open attempt {} rc={}", attempt, open_rc);
                // Sleep in short slices so a superseded candidate leaves promptly.
                for _ in 0..6 {
                    if canceled() {
                        return Err("open canceled".into());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
            if canceled() {
                return Err("open canceled".into());
            }
            if open_rc < 0 {
                return Err(format!("avformat_open_input: {}", f.err_str(open_rc)));
            }
            opened_at = Some(Instant::now());
            trace!("[trace] open_input ok ic={:?}", ic);
            if !ic.is_null() {
                set_bridge_interrupt_callback(ic, &bridge);
            }
            let info_rc = (f.avformat_find_stream_info)(ic, std::ptr::null_mut());
            if canceled() {
                return Err("open canceled".into());
            }
            if info_rc < 0 {
                return Err(format!("avformat_find_stream_info: {}", f.err_str(info_rc)));
            }
            trace!("[trace] find_stream_info r={}", info_rc);
            Ok(())
        })();
        if let Ok(mut g) = bridge.cancel_slot.lock() {
            *g = None;
        }
        if !ic.is_null() {
            set_bridge_interrupt_callback(ic, &bridge);
        }
        if !opts.is_null() {
            (f.av_dict_free)(&mut opts);
        }
        if let Err(e) = prep {
            diag_end_open();
            if !ic.is_null() {
                (f.avformat_close_input)(&mut ic);
            }
            return Err(e);
        }
        let open_diag = diag_end_open();
        let opened_at = opened_at.unwrap_or_else(Instant::now);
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
                match open_gate_acquire(pr, cancel.as_deref()) {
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
                let mut c = (f.avcodec_alloc_context3)(ac);
                if !c.is_null() && (f.avcodec_parameters_to_context)(c, ast.codecpar as Vp) >= 0 {
                    codec_ctx_mut(c).pkt_timebase = ast.time_base;
                    if (f.avcodec_open2)(c, ac, std::ptr::null_mut()) == 0 {
                        actx = c;
                        c = std::ptr::null_mut();
                    }
                }
                if !c.is_null() {
                    (f.avcodec_free_context)(&mut c);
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
            interrupt,
            interrupt_bridge: bridge,
            opened_at,
            http_reqs: open_diag.requests,
            http_status: open_diag.http_status,
        })
    }

    pub fn set_read_stall_watch(&self, w: Option<Arc<ReadStallWatch>>) {
        if let Ok(mut g) = self.interrupt_bridge.read_stall.lock() {
            *g = w;
        }
    }

    pub fn tb(&self) -> f64 {
        self.tb_num as f64 / self.tb_den as f64
    }

    pub fn atb(&self) -> f64 {
        self.atb_num as f64 / self.atb_den as f64
    }

    pub unsafe fn close(&mut self) {
        let f = &*self.f;
        // 先打断可能仍在阻塞的底层 IO，再摘掉回调并释放格式上下文。
        self.interrupt.store(true, Ordering::Release);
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
            diag_forget_session(self.ic);
            set_interrupt_callback(self.ic, None);
            (f.avformat_close_input)(&mut self.ic);
            self.ic = std::ptr::null_mut();
        }
        // 帧池与解码器全部释放后再归还并发名额。
        self.gate_permit = None;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        diag_forget_session(self.ic);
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
pub(crate) mod test_ffmpeg_locator {
    use std::path::{Path, PathBuf};

    /// 测试用 FFmpeg 目录候选：优先环境变量 RUSTREEL_TEST_FFMPEG_DIR，再回退仓库内相对目录。
    pub(crate) fn dir_candidates() -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Ok(d) = std::env::var("RUSTREEL_TEST_FFMPEG_DIR") {
            if Path::new(&d).join("avformat-62.dll").exists() {
                out.push(d);
            }
        }
        for rel in ["dist/Rustreel-1.1.20", "target/release", "target/debug"] {
            if Path::new(rel).join("avformat-62.dll").exists() {
                out.push(rel.to_string());
            }
        }
        out
    }

    /// 测试用 ffmpeg CLI 路径：优先环境变量，再回退候选目录与 PATH 中的 ffmpeg.exe。
    pub(crate) fn ffmpeg_exe() -> Option<PathBuf> {
        if let Ok(e) = std::env::var("RUSTREEL_TEST_FFMPEG_EXE") {
            let p = PathBuf::from(e);
            if p.is_file() {
                return Some(p);
            }
        }
        if let Ok(d) = std::env::var("RUSTREEL_TEST_FFMPEG_DIR") {
            let p = PathBuf::from(d).join("ffmpeg.exe");
            if p.is_file() {
                return Some(p);
            }
        }
        for rel in ["dist/Rustreel-1.1.20", "target/release", "target/debug"] {
            let p = Path::new(rel).join("ffmpeg.exe");
            if p.is_file() {
                return Some(p);
            }
        }
        if let Some(pv) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&pv) {
                let p = dir.join("ffmpeg.exe");
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod open_url_validation_tests {
    use super::*;

    fn load_test_ffmpeg() -> Option<Ffi> {
        let candidates = crate::session::test_ffmpeg_locator::dir_candidates();
        for dir in &candidates {
            if std::path::Path::new(dir).exists() {
                if let Ok(f) = unsafe { Ffi::load(dir) } {
                    return Some(f);
                }
            }
        }
        None
    }

    #[test]
    fn open_rejects_url_with_nul_byte_without_panic() {
        let Some(f) = load_test_ffmpeg() else {
            return;
        };
        let res = unsafe {
            Session::open_retries_timeout(&f, "http://127.0.0.1:1/bad\0.mp4", false, 0, 1, None, 1, 500)
        };
        assert!(res.is_err(), "URL with interior NUL must return clean Err, not panic");
        assert_eq!(res.err().expect("expected NUL rejection Err"), "url contains NUL byte");
    }
}

#[cfg(test)]
mod open_gate_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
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
        // 不用固定 sleep 假设子线程已被调度：以 t4 自己的取消闭包调用次数作为确定同步信号
        // （只有 t4 调用该闭包）。第 2 次调用发生时，t4 已完成第 1 轮 can_enter=false → 排队等待
        // → 回到循环顶检查取消；h1/h2/h3 在函数结束前一直持有，cancel=false 时 t4 拿不到 permit。
        let cancel4 = Arc::new(AtomicBool::new(false));
        let cancel4_calls = Arc::new(AtomicUsize::new(0));
        let c4 = cancel4.clone();
        let cc4 = cancel4_calls.clone();
        let t4 = std::thread::spawn(move || {
            let start = Instant::now();
            let cf = || {
                cc4.fetch_add(1, Ordering::SeqCst);
                c4.load(Ordering::SeqCst)
            };
            let r = open_gate_acquire(OpenPrio::High, Some(&cf));
            (r.is_err(), start.elapsed())
        });
        let queue_deadline = Instant::now() + Duration::from_secs(2);
        while cancel4_calls.load(Ordering::SeqCst) < 2 {
            assert!(Instant::now() < queue_deadline, "4th high did not enter gate wait queue within 2s");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!t4.is_finished(), "4th high must still be inside gate queue before cancel");
        cancel4.store(true, Ordering::SeqCst);
        let (err4, waited) = t4.join().unwrap();
        let cancel_calls = cancel4_calls.load(Ordering::SeqCst);
        eprintln!("4th high canceled after queued loop: waited={:?}, cancel_calls={}", waited, cancel_calls);
        assert!(err4, "4th high should be canceled while 3 are active");
        assert!(cancel_calls >= 2, "4th high must complete at least one gate wait iteration before cancel");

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

#[cfg(test)]
mod interrupt_cb_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn load_test_ffmpeg() -> Option<Ffi> {
        let candidates = crate::session::test_ffmpeg_locator::dir_candidates();
        for dir in &candidates {
            if std::path::Path::new(dir).exists() {
                if let Ok(f) = unsafe { Ffi::load(dir) } {
                    return Some(f);
                }
            }
        }
        None
    }

    #[test]
    fn avio_interrupt_cb_reads_atomic_flag() {
        assert_eq!(unsafe { avio_interrupt_cb(std::ptr::null_mut()) }, 0);
        let flag = Arc::new(AtomicBool::new(false));
        let p = Arc::as_ptr(&flag) as *const () as Vp;
        assert_eq!(unsafe { avio_interrupt_cb(p) }, 0);
        flag.store(true, Ordering::Release);
        assert_eq!(unsafe { avio_interrupt_cb(p) }, 1);
        flag.store(false, Ordering::Release);
        assert_eq!(unsafe { avio_interrupt_cb(p) }, 0);
    }

    fn test_wav_header(data_len: u32) -> Vec<u8> {
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&(data_len + 36).to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes());
        h.extend_from_slice(&8000u32.to_le_bytes());
        h.extend_from_slice(&8000u32.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes());
        h.extend_from_slice(&8u16.to_le_bytes());
        h.extend_from_slice(b"data");
        h.extend_from_slice(&data_len.to_le_bytes());
        h
    }

    fn set_u32_opt(f: &Ffi, dict: &mut Vp, k: &str, v: &str) {
        let ck = CString::new(k).unwrap();
        let cv = CString::new(v).unwrap();
        unsafe { (f.av_dict_set)(dict, ck.as_ptr(), cv.as_ptr(), 0) };
    }

    /// 对照组：open_input 前不挂 interrupt 回调（复刻修前顺序），即使外部取消标志置位，
    /// 协议层也看不到回调，必须等满 socket rw_timeout（1.2s）才返回。
    #[test]
    fn control_without_preopen_interrupt_waits_full_socket_timeout() {
        let Some(f) = load_test_ffmpeg() else { return };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_w = stop_srv.clone();
        let srv = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let deadline = Instant::now() + Duration::from_secs(8);
            while !stop_srv_w.load(Ordering::Acquire) && Instant::now() < deadline {
                if let Ok((sock, _)) = listener.accept() {
                    let hold_until = Instant::now() + Duration::from_secs(8);
                    while !stop_srv_w.load(Ordering::Acquire) && Instant::now() < hold_until {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    drop(sock);
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let flag = Arc::new(AtomicBool::new(false));
        let flag_w = flag.clone();
        let trig = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            flag_w.store(true, Ordering::Release);
        });

        let url = CString::new(format!("http://127.0.0.1:{}/control.mp4", port)).unwrap();
        let t0 = Instant::now();
        let mut ic = unsafe { (f.avformat_alloc_context)() };
        assert!(!ic.is_null());
        let mut opts: Vp = std::ptr::null_mut();
        set_u32_opt(&f, &mut opts, "rw_timeout", "1200000");
        set_u32_opt(&f, &mut opts, "timeout", "1200000");
        // 故意不在 open_input 前调用 set_interrupt_callback（修前代码路径）。
        let r = unsafe { (f.avformat_open_input)(&mut ic, url.as_ptr(), std::ptr::null_mut(), &mut opts) };
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if !opts.is_null() {
            unsafe { (f.av_dict_free)(&mut opts) };
        }
        if !ic.is_null() {
            unsafe { (f.avformat_close_input)(&mut ic) };
        }
        stop_srv.store(true, Ordering::Release);
        let _ = trig.join();
        let _ = srv.join();

        eprintln!("[P1-02][control_no_preopen_cb] rc={} cancel_flag_after_150ms=true rw_timeout_ms=1200 elapsed_ms={:.1}", r, elapsed_ms);
        assert!(r < 0, "blackhole control open must fail, got {}", r);
        assert!(elapsed_ms >= 900.0, "without pre-open interrupt cb open should block until ~1200ms rw_timeout, got {:.1}ms", elapsed_ms);
        assert!(elapsed_ms < 4000.0, "rw_timeout must still bound control open (<4s), got {:.1}ms", elapsed_ms);
    }

    /// 已建立连接上的黑读验证 + 打断后重新打开健康服务恢复读包。
    #[test]
    fn established_av_read_block_interrupts_fast_and_recovers_on_reopen() {
        let Some(f) = load_test_ffmpeg() else { return };
        // --- 连接 1：服务端回合法 WAV 头 + 64KB PCM 后停发保持连接（黑洞卡死已建立流） ---
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback 1");
        let port1 = listener.local_addr().unwrap().port();
        let stop1 = Arc::new(AtomicBool::new(false));
        let stop1_w = stop1.clone();
        let srv1 = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let deadline = Instant::now() + Duration::from_secs(12);
            while !stop1_w.load(Ordering::Acquire) && Instant::now() < deadline {
                if let Ok((mut sock, _)) = listener.accept() {
                    let _ = sock.set_read_timeout(Some(Duration::from_millis(1000)));
                    let mut reqbuf = [0u8; 1024];
                    let _ = std::io::Read::read(&mut sock, &mut reqbuf);
                    let hdr = test_wav_header(20_000_000);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        20_000_044u32
                    );
                    if std::io::Write::write_all(&mut sock, resp.as_bytes()).is_err() {
                        break;
                    }
                    if std::io::Write::write_all(&mut sock, &hdr).is_err() {
                        break;
                    }
                    let chunk = vec![0x55u8; 65536];
                    if std::io::Write::write_all(&mut sock, &chunk).is_err() {
                        break;
                    }
                    let hold_until = Instant::now() + Duration::from_secs(10);
                    while !stop1_w.load(Ordering::Acquire) && Instant::now() < hold_until {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    drop(sock);
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let flag = Arc::new(AtomicBool::new(false));
        let mut ic = unsafe { (f.avformat_alloc_context)() };
        assert!(!ic.is_null());
        unsafe { set_interrupt_callback(ic, Some(&flag)) };
        let url1 = CString::new(format!("http://127.0.0.1:{}/blackhole.wav", port1)).unwrap();
        let mut opts: Vp = std::ptr::null_mut();
        set_u32_opt(&f, &mut opts, "rw_timeout", "8000000");
        set_u32_opt(&f, &mut opts, "timeout", "8000000");
        set_u32_opt(&f, &mut opts, "probesize", "8192");
        set_u32_opt(&f, &mut opts, "analyzeduration", "0");
        let open_rc = unsafe { (f.avformat_open_input)(&mut ic, url1.as_ptr(), std::ptr::null_mut(), &mut opts) };
        if !opts.is_null() {
            unsafe { (f.av_dict_free)(&mut opts) };
        }
        if open_rc < 0 {
            stop1.store(true, Ordering::Release);
            let _ = srv1.join();
            panic!("blackhole WAV open_input should succeed with 64KB preface, rc={}", open_rc);
        }

        let pkt = unsafe { (f.av_packet_alloc)() };
        assert!(!pkt.is_null());
        let ic_usize = ic as usize;
        let pkt_usize = pkt as usize;
        let read_fn = f.av_read_frame;
        let unref_fn = f.av_packet_unref;
        let (done_tx, done_rx) = std::sync::mpsc::channel::<i32>();
        let reader = std::thread::spawn(move || {
            let mut last_rc = -1;
            for _ in 0..20000 {
                let rc = unsafe { read_fn(ic_usize as Vp, pkt_usize as Vp) };
                unsafe { unref_fn(pkt_usize as Vp) };
                last_rc = rc;
                if rc < 0 {
                    break;
                }
            }
            let _ = done_tx.send(last_rc);
            last_rc
        });

        // 给读包线程 250ms 把 64KB 预发数据读完并卡在后续 socket recv 上。
        std::thread::sleep(Duration::from_millis(250));
        let still_blocked_before_int = done_rx.try_recv().is_err();
        let t_int = Instant::now();
        flag.store(true, Ordering::Release);
        let int_recv = done_rx.recv_timeout(Duration::from_millis(1500));
        let interrupt_ms = t_int.elapsed().as_secs_f64() * 1000.0;

        // 无论断言成败，先释放服务端 socket 解锁读线程，再回收全部资源。
        stop1.store(true, Ordering::Release);
        let joined_rc = reader.join().ok();
        unsafe {
            let mut ic_close = ic;
            (f.avformat_close_input)(&mut ic_close);
            let mut pkt_close = pkt;
            (f.av_packet_free)(&mut pkt_close);
        }
        let _ = srv1.join();

        eprintln!(
            "[P1-02][established_read_block] open_rc={} blocked_250ms_after_start={} interrupt_to_exit_ms={:.2} recv_ok={} last_rc={:?} joined_rc={:?}",
            open_rc,
            still_blocked_before_int,
            interrupt_ms,
            int_recv.is_ok(),
            int_recv.as_ref().ok(),
            joined_rc
        );
        assert!(still_blocked_before_int, "reader thread must be genuinely blocked in socket recv before interrupt (64KB drained)");
        assert!(int_recv.is_ok(), "blocked av_read_frame did not exit within 1.5s of interrupt flag");
        assert!(interrupt_ms < 1000.0, "interrupt took too long: {:.2}ms", interrupt_ms);
        assert!(int_recv.unwrap() < 0, "interrupted av_read_frame must return negative error code");

        // --- 恢复腿：换全新健康 WAV 服务，重新 alloc ic 并预挂回调，open + find_stream_info + av_read_frame 正常读包 ---
        let l2 = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback 2");
        let port2 = l2.local_addr().unwrap().port();
        let srv2 = std::thread::spawn(move || {
            if let Ok((mut sock, _)) = l2.accept() {
                let _ = sock.set_read_timeout(Some(Duration::from_millis(1000)));
                let mut buf = [0u8; 1024];
                let _ = std::io::Read::read(&mut sock, &mut buf);
                let pcm = vec![0x33u8; 8000]; // 8000 samples @ 8kHz = 1.0s PCM
                let hdr = test_wav_header(8000);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    8044
                );
                let _ = std::io::Write::write_all(&mut sock, resp.as_bytes());
                let _ = std::io::Write::write_all(&mut sock, &hdr);
                let _ = std::io::Write::write_all(&mut sock, &pcm);
            }
        });

        let flag2 = Arc::new(AtomicBool::new(false));
        let mut ic2 = unsafe { (f.avformat_alloc_context)() };
        assert!(!ic2.is_null());
        unsafe { set_interrupt_callback(ic2, Some(&flag2)) };
        let url2 = CString::new(format!("http://127.0.0.1:{}/healthy.wav", port2)).unwrap();
        let mut opts2: Vp = std::ptr::null_mut();
        set_u32_opt(&f, &mut opts2, "rw_timeout", "5000000");
        set_u32_opt(&f, &mut opts2, "timeout", "5000000");
        let rc_open2 = unsafe { (f.avformat_open_input)(&mut ic2, url2.as_ptr(), std::ptr::null_mut(), &mut opts2) };
        if !opts2.is_null() {
            unsafe { (f.av_dict_free)(&mut opts2) };
        }
        let mut packets_read = 0i32;
        if rc_open2 >= 0 {
            let info_rc = unsafe { (f.avformat_find_stream_info)(ic2, std::ptr::null_mut()) };
            if info_rc >= 0 {
                let pkt2 = unsafe { (f.av_packet_alloc)() };
                for _ in 0..32 {
                    let r = unsafe { (f.av_read_frame)(ic2, pkt2) };
                    if r < 0 {
                        break;
                    }
                    packets_read += 1;
                    unsafe { (f.av_packet_unref)(pkt2) };
                    if packets_read >= 4 {
                        break;
                    }
                }
                unsafe {
                    let mut p = pkt2;
                    (f.av_packet_free)(&mut p);
                }
            }
            unsafe {
                let mut ic_close2 = ic2;
                (f.avformat_close_input)(&mut ic_close2);
            }
        }
        let _ = srv2.join();
        eprintln!(
            "[P1-02][recovery_reopen] open_rc={} packets_read={} flag2_triggered={}",
            rc_open2, packets_read, flag2.load(Ordering::Relaxed)
        );
        assert_eq!(rc_open2, 0, "reopen on healthy server must succeed after blackhole interrupt");
        assert!(packets_read >= 1, "reopened session must read packets normally, got {}", packets_read);
        assert!(!flag2.load(Ordering::Relaxed), "healthy reopen stream should not need interrupt flag");
    }

    #[test]
    fn preallocated_ic_interrupts_loopback_blackhole_open_immediately() {
        let Some(f) = load_test_ffmpeg() else {
            eprintln!("skipping loopback FFmpeg test (DLL unavailable)");
            return;
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_w = stop_srv.clone();
        let srv = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let deadline = Instant::now() + Duration::from_secs(6);
            while !stop_srv_w.load(Ordering::Acquire) && Instant::now() < deadline {
                if let Ok((_sock, _)) = listener.accept() {
                    // 黑洞：accept 后故意不回任何字节，保持 socket 打开模拟真实网络卡死。
                    let hold = Instant::now() + Duration::from_secs(5);
                    while !stop_srv_w.load(Ordering::Acquire) && Instant::now() < hold {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let flag = Arc::new(AtomicBool::new(false));
        let flag_w = flag.clone();
        let trig = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            flag_w.store(true, Ordering::Release);
        });

        let url = CString::new(format!("http://127.0.0.1:{}/blackhole.mp4", port)).unwrap();
        let start = Instant::now();
        let r = unsafe {
            let mut ic = (f.avformat_alloc_context)();
            assert!(!ic.is_null(), "avformat_alloc_context returned null");
            set_interrupt_callback(ic, Some(&flag));
            assert!(!fmt_ctx(ic).interrupt_callback.callback.is_null());
            let mut opts: Vp = std::ptr::null_mut();
            let k_rw = CString::new("rw_timeout").unwrap();
            let k_to = CString::new("timeout").unwrap();
            let tv = CString::new("5000000").unwrap();
            (f.av_dict_set)(&mut opts, k_rw.as_ptr(), tv.as_ptr(), 0);
            (f.av_dict_set)(&mut opts, k_to.as_ptr(), tv.as_ptr(), 0);
            let rc = (f.avformat_open_input)(&mut ic, url.as_ptr(), std::ptr::null_mut(), &mut opts);
            if !opts.is_null() {
                (f.av_dict_free)(&mut opts);
            }
            if rc >= 0 {
                (f.avformat_close_input)(&mut ic);
            } else {
                // 接口约定：open_input 失败已释放用户预分配的 ic 并置 NULL。
                assert!(ic.is_null(), "avformat_open_input failure must clear ic");
            }
            rc
        };
        let elapsed = start.elapsed();
        stop_srv.store(true, Ordering::Release);
        let _ = trig.join();
        let _ = srv.join();
        assert!(r < 0, "blackhole open must fail when interrupted, got rc={}", r);
        assert!(
            elapsed < Duration::from_millis(2000),
            "AVIO interrupt should break blocking socket read well before 5s rw_timeout, took {:?}",
            elapsed
        );
    }

}

#[cfg(test)]
mod open_cancel_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    fn load_test_ffmpeg() -> Option<Ffi> {
        let candidates = crate::session::test_ffmpeg_locator::dir_candidates();
        for dir in &candidates {
            if std::path::Path::new(dir).exists() {
                if let Ok(f) = unsafe { Ffi::load(dir) } {
                    return Some(f);
                }
            }
        }
        None
    }

    struct TempTs(PathBuf);
    impl Drop for TempTs {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn make_ts_fixture() -> Option<TempTs> {
        let Some(ffmpeg_bin) = crate::session::test_ffmpeg_locator::ffmpeg_exe() else {
            return None;
        };
        if !ffmpeg_bin.exists() {
            return None;
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let path = std::env::temp_dir().join(format!("rr_p105_ts_{}_{}.ts", std::process::id(), nanos));
        let path_str = path.to_str()?.to_string();
        let vsrc = "testsrc=size=320x240:rate=30:duration=6".to_string();
        let ok = std::process::Command::new(&ffmpeg_bin)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", &vsrc,
                   "-c:v", "mpeg2video", "-b:v", "1200k", "-pix_fmt", "yuv420p", "-f", "mpegts", &path_str])
            .status().map(|s| s.success()).unwrap_or(false);
        if !ok || !path.exists() {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        Some(TempTs(path))
    }

    /// 多连接友好的本地流服务器：每个连接独立线程服务；open_done=false 时发送请求偏移起的前 64KB 前缀供 probe，
    /// open_done=true 后所有连接都立即转为黑洞（0 字节、保持连接不断），确保后续 av_read_frame 卡在 socket 上。
    struct MultiConnStreamServer {
        port: u16,
        stop: Arc<AtomicBool>,
        open_done: Arc<AtomicBool>,
        handles: Arc<std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>>,
    }

    impl MultiConnStreamServer {
        fn start(body: Vec<u8>, prefix_len: usize) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind multi stream server");
            let port = listener.local_addr().unwrap().port();
            let stop = Arc::new(AtomicBool::new(false));
            let open_done = Arc::new(AtomicBool::new(false));
            let stop_w = stop.clone();
            let open_done_w = open_done.clone();
            let handles = Arc::new(std::sync::Mutex::new(Vec::new()));
            let handles_w = handles.clone();
            let srv = std::thread::spawn(move || {
                let _ = listener.set_nonblocking(true);
                let deadline = Instant::now() + Duration::from_secs(15);
                while !stop_w.load(Ordering::Acquire) && Instant::now() < deadline {
                    if let Ok((sock, _)) = listener.accept() {
                        let stop_c = stop_w.clone();
                        let done_c = open_done_w.clone();
                        let body_c = body.clone();
                        let h = std::thread::spawn(move || {
                            let mut s = sock;
                            let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
                            let _ = s.set_read_timeout(Some(Duration::from_millis(800)));
                            let mut req = [0u8; 2048];
                            let n = s.read(&mut req).unwrap_or(0);
                            let req_str = String::from_utf8_lossy(&req[..n]);
                            let mut start_off = 0usize;
                            for line in req_str.lines() {
                                let low = line.to_ascii_lowercase();
                                if let Some(rest) = low.strip_prefix("range: bytes=") {
                                    if let Some(first) = rest.split('-').next() {
                                        start_off = first.trim().parse::<usize>().unwrap_or(0).min(body_c.len());
                                    }
                                }
                            }
                            let status = if start_off > 0 { "206 Partial Content" } else { "200 OK" };
                            let hdr = if start_off > 0 {
                                format!("HTTP/1.1 {}\r\nContent-Type: video/mp2t\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        status, start_off, body_c.len() - 1, body_c.len(), body_c.len() - start_off)
                            } else {
                                format!("HTTP/1.1 {}\r\nContent-Type: video/mp2t\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        status, body_c.len())
                            };
                            if s.write_all(hdr.as_bytes()).is_err() {
                                return;
                            }
                            let end = (start_off + prefix_len).min(body_c.len());
                            if start_off < end && s.write_all(&body_c[start_off..end]).is_err() {
                                return;
                            }
                            // open 完成前少量补块帮助探测；一旦 open_done 置位立即黑洞停发。
                            let mut off = end;
                            let extra_cap = (end + 32768).min(body_c.len());
                            while !stop_c.load(Ordering::Acquire) {
                                if done_c.load(Ordering::Acquire) {
                                    std::thread::sleep(Duration::from_millis(20));
                                } else if off < extra_cap {
                                    let step = 4096usize.min(extra_cap - off);
                                    if s.write_all(&body_c[off..off + step]).is_err() {
                                        break;
                                    }
                                    off += step;
                                    std::thread::sleep(Duration::from_millis(5));
                                } else {
                                    std::thread::sleep(Duration::from_millis(20));
                                }
                            }
                        });
                        handles_w.lock().unwrap().push(h);
                    } else {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            });
            handles.lock().unwrap().push(srv);
            MultiConnStreamServer { port, stop, open_done, handles }
        }

        fn finish(self) {
            self.stop.store(true, Ordering::Release);
            let hs = std::mem::take(&mut *self.handles.lock().unwrap());
            for h in hs {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn bridge_interrupt_cb_bridges_cancel_arc_and_local_flag() {
        unsafe {
            assert_eq!(bridge_interrupt_cb(std::ptr::null_mut()), 0);
            let flag = Arc::new(AtomicBool::new(false));
            let bridge = InterruptBridge { interrupt: flag.clone(), cancel_slot: std::sync::Mutex::new(None), read_stall: std::sync::Mutex::new(None) };
            let p = &bridge as *const InterruptBridge as Vp;
            assert_eq!(bridge_interrupt_cb(p), 0);

            if let Ok(mut g) = bridge.cancel_slot.lock() {
                let f_false: OpenCancelArc = Arc::new(|| false);
                *g = Some(f_false);
            }
            assert_eq!(bridge_interrupt_cb(p), 0);

            if let Ok(mut g) = bridge.cancel_slot.lock() {
                let f_true: OpenCancelArc = Arc::new(|| true);
                *g = Some(f_true);
            }
            assert_eq!(bridge_interrupt_cb(p), 1);

            if let Ok(mut g) = bridge.cancel_slot.lock() {
                *g = None;
            }
            flag.store(true, Ordering::Relaxed);
            assert_eq!(bridge_interrupt_cb(p), 1);
            flag.store(false, Ordering::Relaxed);
            assert_eq!(bridge_interrupt_cb(p), 0);
        }
    }

    /// loopback 慢滴漏：每 200ms 送 8 字节（40 B/s 远低于 rw_timeout 8s 超时阈值）使 moov 一直收不齐。
    /// cancel Arc 在打开 120ms 后变 true，AVIO interrupt 桥接必须打断 open 阶段阻塞并返回 open canceled。
    #[test]
    fn slow_drip_loopback_open_cancels_fast_despite_active_bytes() {
        let Some(f) = load_test_ffmpeg() else {
            eprintln!("skipping loopback slow drip test (FFmpeg DLL unavailable)");
            return;
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind slow drip");
        let port = listener.local_addr().unwrap().port();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let bytes_sent = Arc::new(AtomicUsize::new(0));
        let bytes_sent_srv = bytes_sent.clone();
        let stop_srv_w = stop_srv.clone();
        let srv = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let deadline = Instant::now() + Duration::from_secs(10);
            while !stop_srv_w.load(Ordering::Acquire) && Instant::now() < deadline {
                if let Ok((mut sock, _)) = listener.accept() {
                    let _ = sock.set_write_timeout(Some(Duration::from_secs(2)));
                    let mut reqbuf = [0u8; 1024];
                    let _ = sock.read(&mut reqbuf);
                    let hdr = b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 50000000\r\nConnection: close\r\n\r\n";
                    if sock.write_all(hdr).is_err() {
                        break;
                    }
                    let mut prefix = Vec::new();
                    prefix.extend_from_slice(&24u32.to_be_bytes());
                    prefix.extend_from_slice(b"ftypisom");
                    prefix.extend_from_slice(&0x00000200u32.to_be_bytes());
                    prefix.extend_from_slice(b"isomiso2");
                    let remain_box = 20_000_000u32;
                    prefix.extend_from_slice(&remain_box.to_be_bytes());
                    prefix.extend_from_slice(b"moov");
                    while prefix.len() < 256 {
                        prefix.push(0);
                    }
                    if sock.write_all(&prefix).is_err() {
                        break;
                    }
                    bytes_sent_srv.fetch_add(prefix.len(), Ordering::Relaxed);
                    let drip = [0u8; 8];
                    let start_hold = Instant::now();
                    while !stop_srv_w.load(Ordering::Acquire) && start_hold.elapsed() < Duration::from_secs(9) {
                        std::thread::sleep(Duration::from_millis(200));
                        if sock.write_all(&drip).is_err() {
                            break;
                        }
                        bytes_sent_srv.fetch_add(drip.len(), Ordering::Relaxed);
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let t0 = Instant::now();
        let cancel: OpenCancelArc = Arc::new(move || t0.elapsed() >= Duration::from_millis(120));
        let url = format!("http://127.0.0.1:{}/slow.mp4", port);
        let res = unsafe { Session::open_retries_timeout_cancel(&f, &url, false, 0, 1, None, 1, 8000, None, Some(cancel)) };
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        stop_srv.store(true, Ordering::Release);
        let _ = srv.join();
        let err_msg = match res {
            Ok(mut s) => { unsafe { s.close(); } String::from("<unexpected Ok>") }
            Err(e) => e,
        };
        eprintln!(
            "[P1-05][slow_drip_open] err={} elapsed_ms={:.1} rw_timeout_ms=8000 total_body_bytes={} steady_drip_rate_bps={}",
            err_msg,
            elapsed_ms,
            bytes_sent.load(Ordering::Relaxed),
            8 * 1000 / 200
        );
        assert_eq!(err_msg, "open canceled", "cancelled slow-drip open must report open canceled, got {}", err_msg);
        assert!(elapsed_ms >= 100.0, "cancel should fire after ~120ms, got {:.1}ms", elapsed_ms);
        assert!(elapsed_ms < 1500.0, "slow-drip open must abort well before 8s rw_timeout, got {:.1}ms", elapsed_ms);
        assert!(bytes_sent.load(Ordering::Relaxed) < 16_384, "only tiny slow drip bytes should have arrived");
    }

    /// OpenCancelScope 在已建立 Session 上把 cancel Arc 放进共享 bridge 槽，底层 URLContext 的 interrupt_callback
    /// 在阻塞 av_read_frame 轮询时直接调到该 cancel 闭包（计数器 >0 证明走的是 AVIO 回调链）并打断黑洞读取；
    /// Drop 后槽清空为 None、interrupt 标志未被污染、回调 opaque 保持为堆上 bridge Arc 指针。
    #[test]
    fn open_cancel_scope_bridges_cancel_into_blocked_av_read_frame_on_session() {
        let Some(f) = load_test_ffmpeg() else { return };
        let Some(ts) = make_ts_fixture() else {
            eprintln!("skipping: ffmpeg mpegts fixture generator unavailable");
            return;
        };
        let body = std::fs::read(&ts.0).expect("read ts fixture bytes");
        let srv = MultiConnStreamServer::start(body, 65536);

        let url = format!("http://127.0.0.1:{}/stream.ts", srv.port);
        let open_res = unsafe { Session::open_retries_timeout_cancel(&f, &url, false, 0, 1, None, 1, 8000, None, None) };
        srv.open_done.store(true, Ordering::Release);
        let Ok(mut sess) = open_res else {
            srv.finish();
            panic!("mpegts session over initial prefix must open");
        };

        let avio_calls = Arc::new(AtomicUsize::new(0));
        let ac_w = avio_calls.clone();
        let cancel_start = Instant::now();
        let cancel: OpenCancelArc = Arc::new(move || {
            ac_w.fetch_add(1, Ordering::SeqCst);
            cancel_start.elapsed() >= Duration::from_millis(150)
        });
        let t0 = Instant::now();
        let (rc_final, drained_ok_packets) = {
            let _scope = OpenCancelScope::new(&sess, Some(cancel));
            assert!(sess.interrupt_bridge.cancel_slot.lock().map(|g| g.is_some()).unwrap_or(false));
            assert_eq!(unsafe { fmt_ctx(sess.ic).interrupt_callback.opaque }, Arc::as_ptr(&sess.interrupt_bridge) as *const InterruptBridge as Vp);
            unsafe {
                let pkt = (f.av_packet_alloc)();
                assert!(!pkt.is_null());
                let mut drained = 0usize;
                let mut last_rc = 0i32;
                for _ in 0..5000 {
                    let rc = (f.av_read_frame)(sess.ic, pkt);
                    (f.av_packet_unref)(pkt);
                    last_rc = rc;
                    if rc < 0 {
                        break;
                    }
                    drained += 1;
                }
                let mut p = pkt;
                (f.av_packet_free)(&mut p);
                (last_rc, drained)
            }
        };

        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let avio_calls_n = avio_calls.load(Ordering::SeqCst);
        let slot_empty_after_drop = sess.interrupt_bridge.cancel_slot.lock().map(|g| g.is_none()).unwrap_or(false);
        let interrupt_flag_untouched = !sess.interrupt.load(Ordering::Relaxed);
        eprintln!(
            "[P1-05][open_cancel_scope_session_blocked_read] rc={} buffered_drained={} avio_cancel_calls={} elapsed_ms={:.1} rw_timeout_ms=8000 cb_restored_slot_none={} interrupt_flag_untouched={}",
            rc_final, drained_ok_packets, avio_calls_n, total_ms, slot_empty_after_drop, interrupt_flag_untouched
        );
        unsafe { sess.close() };
        srv.finish();

        assert!(rc_final < 0, "blocked av_read_frame must be interrupted and return rc<0, got {}", rc_final);
        assert!(avio_calls_n > 0, "cancel closure must be called via AVIO bridge callback, calls={}", avio_calls_n);
        assert!(slot_empty_after_drop, "OpenCancelScope Drop must clear cancel Arc from bridge slot");
        assert!(interrupt_flag_untouched, "OpenCancelScope must not pollute Session local interrupt flag");
        assert!(total_ms < 1500.0, "AVIO bridge must break blocked av_read_frame well before 8s rw_timeout, got {:.1}ms", total_ms);
    }

    /// 带 cancel Arc 的 Session 健康打开成功后：bridge 槽已清空为 None，AVIO 回调函数指针及 opaque 保持不变
    /// （opaque 仍是堆上 bridge 地址而非栈地址），且之后无论谁轮询 interrupt_callback 都不会再调 open 时的 cancel 闭包。
    #[test]
    fn open_with_cancel_ok_leaves_bridge_on_heap_without_borrowed_closure() {
        let Some(f) = load_test_ffmpeg() else { return };
        let Some(ts) = make_ts_fixture() else { return };
        let path_str = ts.0.to_str().unwrap().to_string();
        let calls = Arc::new(AtomicUsize::new(0));
        let cw = calls.clone();
        let cancel: OpenCancelArc = Arc::new(move || {
            cw.fetch_add(1, Ordering::SeqCst);
            false
        });
        let mut sess = unsafe { Session::open_retries_timeout_cancel(&f, &path_str, false, 0, 1, None, 1, 8000, None, Some(cancel)) }
            .expect("healthy local TS session with non-triggered cancel must open");
        let slot_none = sess.interrupt_bridge.cancel_slot.lock().map(|g| g.is_none()).unwrap_or(false);
        let (cb_addr, opaque_ptr) = unsafe {
            let cb = fmt_ctx(sess.ic).interrupt_callback;
            (cb.callback, cb.opaque)
        };
        assert_eq!(cb_addr, bridge_interrupt_cb as *const () as Vp);
        assert_eq!(opaque_ptr, OpenCancelScope::bridge_ptr_for_test(&sess));
        let calls_at_open_end = calls.load(Ordering::SeqCst);
        let invoke_rc = unsafe {
            let fptr: unsafe extern "C" fn(Vp) -> i32 = std::mem::transmute(cb_addr);
            fptr(opaque_ptr)
        };
        let calls_after = calls.load(Ordering::SeqCst);
        eprintln!(
            "[P1-05][open_ok_bridge_heap_only] slot_none={} cb_is_bridge={} opaque_is_bridge_heap={} cancel_calls_during_open={} callback_after_open_rc={} cancel_calls_after_open={}",
            slot_none, cb_addr == bridge_interrupt_cb as *const () as Vp, opaque_ptr == OpenCancelScope::bridge_ptr_for_test(&sess),
            calls_at_open_end, invoke_rc, calls_after
        );
        unsafe { sess.close() };
        assert!(slot_none, "cancel_slot must be None after open_inner finishes");
        assert_eq!(calls_after, calls_at_open_end, "open-time cancel closure must not be called after open_inner returns");
        assert_eq!(invoke_rc, 0, "bridge callback after open with interrupt=false must return 0");
    }
}

#[cfg(test)]
mod p202_audio_open_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    static HOOK_LOCK: Mutex<()> = Mutex::new(());
    static REAL_OPEN2: AtomicUsize = AtomicUsize::new(0);
    static REAL_ALLOC3: AtomicUsize = AtomicUsize::new(0);
    static REAL_FREE: AtomicUsize = AtomicUsize::new(0);
    static REAL_PARAMS: AtomicUsize = AtomicUsize::new(0);

    static MODE: AtomicUsize = AtomicUsize::new(0);
    static ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);
    static FREE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static NULL_FREE_CALLS: AtomicUsize = AtomicUsize::new(0);
    static AUDIO_ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);
    static VIDEO_ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);
    static AUDIO_PARAMS_CALLS: AtomicUsize = AtomicUsize::new(0);
    static AUDIO_OPEN2_CALLS: AtomicUsize = AtomicUsize::new(0);
    static LAST_AUDIO_CTX: AtomicUsize = AtomicUsize::new(0);
    static FREED_PTRS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

    struct TempAv(PathBuf);
    impl Drop for TempAv {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn load_ffmpeg() -> Option<Ffi> {
        let candidates = crate::session::test_ffmpeg_locator::dir_candidates();
        for dir in &candidates {
            if PathBuf::from(dir).exists() {
                if let Ok(f) = unsafe { Ffi::load(dir) } {
                    return Some(f);
                }
            }
        }
        None
    }

    fn make_av_fixture() -> Option<TempAv> {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        let path = dir.join(format!("rr_p202_av_{}_{}.ts", std::process::id(), nanos));
        std::fs::write(&path, include_bytes!("testdata/av_fixture.ts")).ok()?;
        Some(TempAv(path))
    }

    fn track_alloc(c: Vp) -> Vp {
        if !c.is_null() {
            ALLOC_CALLS.fetch_add(1, Ordering::SeqCst);
            let ct = unsafe { crate::ffi::codec_ctx(c).codec_type };
            if ct == 1 {
                AUDIO_ALLOC_CALLS.fetch_add(1, Ordering::SeqCst);
                LAST_AUDIO_CTX.store(c as usize, Ordering::SeqCst);
            } else if ct == 0 {
                VIDEO_ALLOC_CALLS.fetch_add(1, Ordering::SeqCst);
            }
        }
        c
    }

    unsafe extern "C" fn hook_alloc_entry(ac: Vp) -> Vp {
        let real: unsafe extern "C" fn(Vp) -> Vp = std::mem::transmute(REAL_ALLOC3.load(Ordering::SeqCst));
        if MODE.load(Ordering::SeqCst) == 2 {
            let probe = real(ac);
            if probe.is_null() {
                return std::ptr::null_mut();
            }
            if crate::ffi::codec_ctx(probe).codec_type == 1 {
                let mut tmp = probe;
                let real_free: unsafe extern "C" fn(*mut Vp) = std::mem::transmute(REAL_FREE.load(Ordering::SeqCst));
                real_free(&mut tmp);
                AUDIO_ALLOC_CALLS.fetch_add(1, Ordering::SeqCst);
                LAST_AUDIO_CTX.store(0, Ordering::SeqCst);
                return std::ptr::null_mut();
            }
            return track_alloc(probe);
        }
        track_alloc(real(ac))
    }

    unsafe extern "C" fn hook_params(c: Vp, par: Vp) -> std::os::raw::c_int {
        if !c.is_null() && crate::ffi::codec_ctx(c).codec_type == 1 {
            AUDIO_PARAMS_CALLS.fetch_add(1, Ordering::SeqCst);
            if MODE.load(Ordering::SeqCst) == 3 {
                return -22;
            }
        }
        let real: unsafe extern "C" fn(Vp, Vp) -> std::os::raw::c_int = std::mem::transmute(REAL_PARAMS.load(Ordering::SeqCst));
        real(c, par)
    }

    unsafe extern "C" fn hook_open2(c: Vp, codec: Vp, opts: *mut Vp) -> std::os::raw::c_int {
        if !c.is_null() && crate::ffi::codec_ctx(c).codec_type == 1 {
            AUDIO_OPEN2_CALLS.fetch_add(1, Ordering::SeqCst);
            if MODE.load(Ordering::SeqCst) == 1 {
                return -22;
            }
        }
        let real: unsafe extern "C" fn(Vp, Vp, *mut Vp) -> std::os::raw::c_int = std::mem::transmute(REAL_OPEN2.load(Ordering::SeqCst));
        real(c, codec, opts)
    }

    unsafe extern "C" fn hook_free(pp: *mut Vp) {
        if !pp.is_null() && !(*pp).is_null() {
            FREE_CALLS.fetch_add(1, Ordering::SeqCst);
            FREED_PTRS.lock().unwrap_or_else(|e| e.into_inner()).push(*pp as usize);
        } else {
            NULL_FREE_CALLS.fetch_add(1, Ordering::SeqCst);
        }
        let real: unsafe extern "C" fn(*mut Vp) = std::mem::transmute(REAL_FREE.load(Ordering::SeqCst));
        real(pp);
    }

    unsafe fn install_hooks(base: &Ffi, mode: usize) -> Ffi {
        REAL_OPEN2.store(base.avcodec_open2 as usize, Ordering::SeqCst);
        REAL_ALLOC3.store(base.avcodec_alloc_context3 as usize, Ordering::SeqCst);
        REAL_FREE.store(base.avcodec_free_context as usize, Ordering::SeqCst);
        REAL_PARAMS.store(base.avcodec_parameters_to_context as usize, Ordering::SeqCst);
        MODE.store(mode, Ordering::SeqCst);
        ALLOC_CALLS.store(0, Ordering::SeqCst);
        FREE_CALLS.store(0, Ordering::SeqCst);
        NULL_FREE_CALLS.store(0, Ordering::SeqCst);
        AUDIO_ALLOC_CALLS.store(0, Ordering::SeqCst);
        VIDEO_ALLOC_CALLS.store(0, Ordering::SeqCst);
        AUDIO_PARAMS_CALLS.store(0, Ordering::SeqCst);
        AUDIO_OPEN2_CALLS.store(0, Ordering::SeqCst);
        LAST_AUDIO_CTX.store(0, Ordering::SeqCst);
        FREED_PTRS.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let mut f_local: Ffi = std::ptr::read(base as *const Ffi);
        f_local.avcodec_open2 = hook_open2;
        f_local.avcodec_alloc_context3 = hook_alloc_entry;
        f_local.avcodec_parameters_to_context = hook_params;
        f_local.avcodec_free_context = hook_free;
        f_local
    }

    #[test]
    fn p202_healthy_audio_stream_actx_nonnull_and_hook_sanity() {
        let _lk = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let f = load_ffmpeg().expect("ffmpeg runtime required");
        let fx = make_av_fixture().expect("av fixture required");
        let url = fx.0.to_string_lossy().replace('\\', "/");
        unsafe {
            let mut s = Session::open_retries_timeout(&f, &url, false, 0, 1, None, 1, 3000).expect("healthy open");
            assert!(!s.actx.is_null() && s.a_sample_rate > 0 && s.a_channels > 0, "healthy audio stream must open actx");
            assert!(!s.vctx.is_null());
            s.close();
            assert!(s.actx.is_null() && s.vctx.is_null());

            let f_local = install_hooks(&f, 0);
            let mut s2 = Session::open_retries_timeout(&f_local, &url, false, 0, 1, None, 1, 3000).expect("hooked healthy open");
            assert!(!s2.actx.is_null());
            assert_eq!(AUDIO_ALLOC_CALLS.load(Ordering::SeqCst), 1, "audio alloc classification sanity");
            assert_eq!(VIDEO_ALLOC_CALLS.load(Ordering::SeqCst), 1, "video alloc classification sanity");
            assert_eq!(AUDIO_PARAMS_CALLS.load(Ordering::SeqCst), 1);
            assert_eq!(AUDIO_OPEN2_CALLS.load(Ordering::SeqCst), 1);
            s2.close();
            assert_eq!(ALLOC_CALLS.load(Ordering::SeqCst), FREE_CALLS.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn p202_audio_open2_fail_frees_audio_ctx() {
        let _lk = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let f = load_ffmpeg().expect("ffmpeg runtime required");
        let fx = make_av_fixture().expect("av fixture required");
        let url = fx.0.to_string_lossy().replace('\\', "/");
        let f_local = unsafe { install_hooks(&f, 1) };
        unsafe {
            for iter in 0..5 {
                let a0 = ALLOC_CALLS.load(Ordering::SeqCst);
                let f0 = FREE_CALLS.load(Ordering::SeqCst);
                let mut s = Session::open_retries_timeout(&f_local, &url, false, 0, 1, None, 1, 3000)
                    .expect("video stream must still open when audio open2 fails");
                assert!(s.actx.is_null(), "iteration {}: failed audio decoder must not be kept", iter);
                assert!(!s.vctx.is_null(), "iteration {}: video decoder must remain open", iter);
                let da = ALLOC_CALLS.load(Ordering::SeqCst) - a0;
                let df_open = FREE_CALLS.load(Ordering::SeqCst) - f0;
                assert_eq!(da, 2, "iteration {}: video and audio contexts each allocated once", iter);
                assert_eq!(df_open, 1, "iteration {}: failed audio context must be freed immediately during open", iter);
                assert_eq!(AUDIO_OPEN2_CALLS.load(Ordering::SeqCst), iter + 1);
                let last_audio = LAST_AUDIO_CTX.load(Ordering::SeqCst);
                assert_ne!(last_audio, 0);
                let vctx_addr = s.vctx as usize;
                {
                    let freed = FREED_PTRS.lock().unwrap_or_else(|e| e.into_inner());
                    let this_round = &freed[f0 as usize..];
                    assert!(this_round.contains(&last_audio), "iteration {}: this round frees must include failed audio ctx", iter);
                    assert!(!this_round.contains(&vctx_addr), "iteration {}: live video ctx must not be freed during open", iter);
                }
                s.close();
                {
                    let freed = FREED_PTRS.lock().unwrap_or_else(|e| e.into_inner());
                    assert!(freed[f0 as usize..].contains(&vctx_addr), "iteration {}: close must free video ctx once", iter);
                }
                let df_after = FREE_CALLS.load(Ordering::SeqCst) - f0;
                assert_eq!(da, df_after, "iteration {}: total alloc/free after close must balance", iter);
                assert_eq!(NULL_FREE_CALLS.load(Ordering::SeqCst), 0, "never free a null context pointer");
            }
        }
    }

    #[test]
    fn p202_audio_alloc_null_skips_open() {
        let _lk = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let f = load_ffmpeg().expect("ffmpeg runtime required");
        let fx = make_av_fixture().expect("av fixture required");
        let url = fx.0.to_string_lossy().replace('\\', "/");
        let f_local = unsafe { install_hooks(&f, 2) };
        unsafe {
            let mut s = Session::open_retries_timeout(&f_local, &url, false, 0, 1, None, 1, 3000)
                .expect("video must still open when audio context alloc returns null");
            assert!(s.actx.is_null());
            assert!(!s.vctx.is_null());
            assert_eq!(AUDIO_ALLOC_CALLS.load(Ordering::SeqCst), 1);
            assert_eq!(AUDIO_PARAMS_CALLS.load(Ordering::SeqCst), 0, "parameters_to_context skipped on null ctx");
            assert_eq!(AUDIO_OPEN2_CALLS.load(Ordering::SeqCst), 0, "open2 skipped on null ctx");
            assert_eq!(ALLOC_CALLS.load(Ordering::SeqCst), 1, "only video context allocated to caller");
            assert_eq!(FREE_CALLS.load(Ordering::SeqCst), 0);
            assert_eq!(NULL_FREE_CALLS.load(Ordering::SeqCst), 0, "free_context must not be called with null");
            s.close();
            assert_eq!(ALLOC_CALLS.load(Ordering::SeqCst), FREE_CALLS.load(Ordering::SeqCst));
            assert_eq!(NULL_FREE_CALLS.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn p202_audio_params_fail_frees_audio_ctx() {
        let _lk = HOOK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let f = load_ffmpeg().expect("ffmpeg runtime required");
        let fx = make_av_fixture().expect("av fixture required");
        let url = fx.0.to_string_lossy().replace('\\', "/");
        let f_local = unsafe { install_hooks(&f, 3) };
        unsafe {
            let a0 = ALLOC_CALLS.load(Ordering::SeqCst);
            let f0 = FREE_CALLS.load(Ordering::SeqCst);
            let mut s = Session::open_retries_timeout(&f_local, &url, false, 0, 1, None, 1, 3000)
                .expect("video must still open when audio parameters_to_context fails");
            assert!(s.actx.is_null(), "failed parameters_to_context must leave actx null");
            assert!(!s.vctx.is_null());
            assert_eq!(AUDIO_PARAMS_CALLS.load(Ordering::SeqCst), 1);
            assert_eq!(AUDIO_OPEN2_CALLS.load(Ordering::SeqCst), 0, "open2 must be skipped when parameters_to_context fails");
            assert_eq!(FREE_CALLS.load(Ordering::SeqCst) - f0, 1, "failed audio context freed during open");
            let last_audio = LAST_AUDIO_CTX.load(Ordering::SeqCst);
            assert!(FREED_PTRS.lock().unwrap_or_else(|e| e.into_inner()).contains(&last_audio));
            assert!(!FREED_PTRS.lock().unwrap_or_else(|e| e.into_inner()).contains(&(s.vctx as usize)));
            s.close();
            assert_eq!(ALLOC_CALLS.load(Ordering::SeqCst) - a0, FREE_CALLS.load(Ordering::SeqCst) - f0);
            assert_eq!(NULL_FREE_CALLS.load(Ordering::SeqCst), 0);
        }
    }
}

#[cfg(test)]
mod read_stall_watch_tests {
    use super::*;

    #[test]
    fn watch_trips_after_limit_and_touch_resets_quiet() {
        let w = ReadStallWatch::new(80);
        assert!(!w.tripped());
        w.touch();
        assert!(!w.tripped());
        std::thread::sleep(std::time::Duration::from_millis(120));
        assert!(w.tripped());
        w.touch();
        assert!(!w.tripped());
        let off = ReadStallWatch::new(0);
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(!off.tripped());
    }
}

#[cfg(test)]
mod diag_shared_tests {
    use super::*;

    #[test]
    fn diag_shared_forgets_on_close_and_reused_address_reads_fresh_data() {
        let addr = 0x0000_7f00_1234_0000usize as Vp;
        diag_forget_session(addr);
        diag_bind_session(addr, 7, 206, Instant::now());
        DIAG.with(|d| {
            d.mode.set(2);
            diag_ingest(d, "[http] Stream ends prematurely at 123, should be 456", 24);
        });
        let a = diag_snapshot_for(addr).expect("bound session visible");
        assert_eq!(a.requests, 7);
        assert_eq!(a.http_status, 206);
        assert_eq!(a.premature_at, 123);
        assert_eq!(a.premature_end, 456);

        diag_forget_session(addr);
        assert!(diag_snapshot_for(addr).is_none(), "closed session entry must be removed");

        diag_bind_session(addr, 1, 0, Instant::now());
        let b = diag_snapshot_for(addr).expect("new session at same address visible");
        assert_eq!(b.requests, 1);
        assert_eq!(b.http_status, 0);
        assert_eq!(b.premature_at, -1);
        assert_eq!(b.premature_end, -1);
        assert_ne!(a.requests, b.requests);
        diag_forget_session(addr);
    }

    #[test]
    fn diag_shared_entries_stay_bounded_and_cleanup_empties_map() {
        let base = 0x0000_7f00_2345_0000usize;
        let addrs: Vec<Vp> = (0..40).map(|i| (base + i * 0x10) as Vp).collect();
        for a in &addrs {
            diag_bind_session(*a, 1, 200, Instant::now());
        }
        assert!(diag_shared_len() <= 16, "shared map must stay bounded");
        for a in &addrs {
            diag_forget_session(*a);
        }
        assert_eq!(diag_shared_len(), 0);
    }
}
