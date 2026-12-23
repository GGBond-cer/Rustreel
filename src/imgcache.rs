//! Background image cache (avatars / emoji / default images).
//! - Downloads only from ByteDance/Douyin image CDN hosts (https, 443).
//! - Decodes via the `image` crate in the worker, stores premultiplied BGRA + 8-byte dims header.
//! - Cache dir: %LOCALAPPDATA%\douyin-rs\image_cache (or DOUYIN_IMG_CACHE); cap 50 MB, prune to 45 MB.
use std::collections::{HashMap, HashSet};
use std::os::windows::ffi::OsStrExt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use windows::core::PCWSTR;
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use std::time::{Duration, Instant, SystemTime};

/// 抖音 `*-sign.douyinpic.com` 签名 CDN 域对普通客户端 GET 会返回 403 防盗链拦截；
/// 去掉 host 的 `-sign` 后缀并保留原 path+query（lk3s/x-signature）即可正常返回 200。
/// 统一在入队前规范化，让请求 URL 与磁盘缓存 key 一致并直接命中可用 CDN。
pub fn normalize_img_url(url: &str) -> String {
    for scheme in ["https://", "http://"] {
        if let Some(rest) = url.strip_prefix(scheme) {
            if let Some((host, tail)) = rest.split_once('/') {
                if let Some(sub) = host.strip_suffix("-sign.douyinpic.com") {
                    if !sub.is_empty() && sub.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                        return format!("{}{}.douyinpic.com/{}", scheme, sub, tail);
                    }
                }
            }
        }
    }
    url.to_string()
}

/// 下载失败后的冷却秒数：防止坏 URL 每帧重绘都重新入队，打满图片 worker 并刷屏日志。
const FAIL_COOLDOWN_SECS: u64 = 20;

const CAP: u64 = 50 * 1024 * 1024;
const PRUNE_TO: u64 = 45 * 1024 * 1024;
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

struct ImgJob {
    url: String,
    /// Pending-set key (`u:<url>` for covers, `L:<url>` for large 图文 images).
    key: String,
}

pub struct State {
    tx: Sender<ImgJob>,
    rx: Mutex<Receiver<String>>,
    pending: Mutex<HashSet<String>>,
    failed_at: Mutex<HashMap<String, Instant>>,
    dir: PathBuf,
}
static ST: OnceLock<State> = OnceLock::new();

fn fnv(url: &str) -> String {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    for b in url.as_bytes() {
        h1 ^= *b as u64;
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 = h2.rotate_left(7) ^ *b as u64;
        h2 = h2.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}{:016x}", h1, h2)
}

fn host_of(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let host = rest.split('/').next()?;
    let host = host.split(':').next()?;
    Some(host)
}

pub fn is_allowed_host(url: &str) -> bool {
    if !url.starts_with("https://") {
        return false;
    }
    match host_of(url) {
        Some(h) => {
            h == "douyinpic.com"
                || h.ends_with(".douyinpic.com")
                || h == "douyin.com"
                || h.ends_with(".douyin.com")
                || h == "byteimg.com"
                || h.ends_with(".byteimg.com")
                || h == "bytedance.com"
                || h.ends_with(".bytedance.com")
        }
        None => false,
    }
}

fn cache_dir() -> PathBuf {
    if let Ok(d) = std::env::var("DOUYIN_IMG_CACHE") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.is_empty() {
            return PathBuf::from(local).join("douyin-rs").join("image_cache");
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("image_cache")))
        .unwrap_or_else(|| PathBuf::from("image_cache"))
}

pub fn dir() -> &'static PathBuf {
    &init().dir
}

/// 1.0.61: 只读定位缓存目录，不触发 worker 初始化（供缓存管理页扫描/清理用）。
pub fn cache_dir_path() -> PathBuf {
    cache_dir()
}



pub fn clear_all_in(dir: &Path) -> (u64, usize) {
    let mut freed = 0u64;
    let mut skipped = 0usize;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("");
            if ext == "bgra" || ext == "tmp" || ext == "src" {
                if let Ok(md) = e.metadata() {
                    if !md.is_file() {
                        continue;
                    }
                    let sz = md.len();
                    if fs::remove_file(&p).is_ok() {
                        freed += sz;
                    } else {
                        skipped += 1;
                    }
                }
            }
        }
    }
    (freed, skipped)
}


pub fn prune_expired_in(dir: &Path, max_age: Duration) -> (u64, usize) {
    let now = SystemTime::now();
    let mut freed = 0u64;
    let mut skipped = 0usize;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("bgra") {
                continue;
            }
            if let Ok(md) = e.metadata() {
                let age = md
                    .modified()
                    .ok()
                    .and_then(|m| now.duration_since(m).ok())
                    .unwrap_or_default();
                if age > max_age {
                    let sz = md.len();
                    if fs::remove_file(&p).is_ok() {
                        freed += sz;
                    } else {
                        skipped += 1;
                    }
                }
            }
        }
    }
    (freed, skipped)
}


/// 1.0.61: 对指定目录执行 50→45MB 超限淘汰（启动自动清理使用，便于测试隔离）。
pub fn prune_in(dir: &Path) {
    prune(&dir.to_path_buf());
}

pub fn init() -> &'static State {
    ST.get_or_init(|| {
        let dir = cache_dir();
        let _ = fs::create_dir_all(&dir);
        prune(&dir);
        let (tx, rx) = mpsc::channel::<ImgJob>();
        let (rtx, rrx) = mpsc::channel::<String>();
        let wdir = dir.clone();
        let _ = std::thread::Builder::new()
            .name("img-worker".into())
            .spawn(move || {
                unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
                let agent = ureq::AgentBuilder::new()
                    .timeout_connect(Duration::from_secs(4))
                    .timeout(Duration::from_secs(8))
                    .build();
                while let Ok(job) = rx.recv() {
                    let is_large = job.key.starts_with("L:");
                    let path = if is_large { cache_path_large(&wdir, &job.url) } else { cache_path(&wdir, &job.url) };
                    let mut ok = path.exists();
                    if !ok {
                        let max_side = if is_large { LARGE_MAX_SIDE } else { DECODE_MAX_SIDE };
                        let max_bytes = if is_large { 12 * 1024 * 1024 } else { 3 * 1024 * 1024 };
                        match fetch_decode(&agent, &job.url, max_side, max_bytes) {
                            Ok((w, h, px)) => {
                                let mut buf = Vec::with_capacity(8 + px.len());
                                buf.extend_from_slice(&w.to_le_bytes());
                                buf.extend_from_slice(&h.to_le_bytes());
                                buf.extend_from_slice(&px);
                                let tmp = path.with_extension("bgra.tmp");
                                if fs::write(&tmp, &buf).is_ok() {
                                    let _ = fs::rename(&tmp, &path);
                                }
                                ok = path.exists();
                            }
                            Err(e) => {
                                crate::logln!("[img] fail host={} err={} (cooldown {}s)", host_of(&job.url).unwrap_or("?"), e, FAIL_COOLDOWN_SECS);
                            }
                        }
                    }
                    if let Some(st) = ST.get() {
                        if let Ok(mut p) = st.pending.lock() {
                            p.remove(&job.key);
                        }
                        if let Ok(mut f) = st.failed_at.lock() {
                            if ok {
                                f.remove(&job.key);
                            } else {
                                f.insert(job.key.clone(), Instant::now());
                                if f.len() > 256 {
                                    f.retain(|_, t| t.elapsed() < Duration::from_secs(FAIL_COOLDOWN_SECS * 4));
                                }
                            }
                        }
                    }
                    if path.exists() {
                        let _ = rtx.send(job.url);
                    }
                    prune(&wdir);
                }
            });
        State { tx, rx: Mutex::new(rrx), pending: Mutex::new(HashSet::new()), failed_at: Mutex::new(HashMap::new()), dir }
    })
}

/// Returns the cached premultiplied-BGRA file for `url` if present; otherwise queues a background
/// download+decode (deduped) and returns None so the caller can draw a placeholder.
fn in_fail_cooldown(st: &State, key: &str) -> bool {
    let now = Instant::now();
    match st.failed_at.lock() {
        Ok(mut f) => match f.get(key) {
            Some(t) if now.duration_since(*t) < Duration::from_secs(FAIL_COOLDOWN_SECS) => true,
            Some(_) => {
                f.remove(key);
                false
            }
            None => false,
        },
        Err(_) => false,
    }
}

pub fn request(url: &str) -> Option<PathBuf> {
    let canon = normalize_img_url(url);
    let url = canon.as_str();
    if url.is_empty() {
        return None;
    }
    let st = init();
    let path = cache_path(&st.dir, url);
    if path.exists() {
        return Some(path);
    }
    if !is_allowed_host(url) {
        return None;
    }
    let key = format!("u:{}", url);
    if in_fail_cooldown(&st, &key) {
        return None;
    }
    let should = {
        let mut p = st.pending.lock().unwrap();
        p.insert(key)
    };
    if should {
        let _ = st.tx.send(ImgJob { url: url.to_string(), key: format!("u:{}", url) });
    }
    None
}

/// 1:1 复刻（2026-12-20）：图文作品大图（最大边 1280 解码，单独缓存 `L<fnv>.bgra`）。
/// 命中返回缓存路径；未命中则后台下载解码并返回 None（调用方先画加载态）。
pub fn request_large(url: &str) -> Option<PathBuf> {
    let canon = normalize_img_url(url);
    let url = canon.as_str();
    if url.is_empty() {
        return None;
    }
    let st = init();
    let path = cache_path_large(&st.dir, url);
    if path.exists() {
        return Some(path);
    }
    if !is_allowed_host(url) {
        return None;
    }
    let key = format!("L:{}", url);
    if in_fail_cooldown(&st, &key) {
        return None;
    }
    let should = {
        let mut p = st.pending.lock().unwrap();
        p.insert(key.clone())
    };
    if should {
        let _ = st.tx.send(ImgJob { url: url.to_string(), key });
    }
    None
}

/// Load a large cached `.bgra` file (up to 2048px side) into (w, h, pixels).
pub fn load_bgra_large(path: &PathBuf) -> Option<(u32, u32, Vec<u8>)> {
    let buf = fs::read(path).ok()?;
    if buf.len() < 8 {
        return None;
    }
    let w = u32::from_le_bytes(buf[0..4].try_into().ok()?);
    let h = u32::from_le_bytes(buf[4..8].try_into().ok()?);
    if w == 0 || h == 0 || w > 2048 || h > 2048 {
        return None;
    }
    let need = (w as usize) * (h as usize) * 4;
    if buf.len() < 8 + need {
        return None;
    }
    Some((w, h, buf[8..8 + need].to_vec()))
}

pub fn drain_ready() -> Vec<String> {
    let st = init();
    let mut out = Vec::new();
    if let Ok(rx) = st.rx.lock() {
        while let Ok(u) = rx.try_recv() {
            out.push(u);
        }
    }
    out
}

/// Load a cached .bgra file into (w, h, pixels).
pub fn load_bgra(path: &PathBuf) -> Option<(u32, u32, Vec<u8>)> {
    let buf = fs::read(path).ok()?;
    if buf.len() < 8 {
        return None;
    }
    let w = u32::from_le_bytes(buf[0..4].try_into().ok()?);
    let h = u32::from_le_bytes(buf[4..8].try_into().ok()?);
    if w == 0 || h == 0 || w > 1024 || h > 1024 {
        return None;
    }
    let need = (w as usize) * (h as usize) * 4;
    if buf.len() < 8 + need {
        return None;
    }
    Some((w, h, buf[8..8 + need].to_vec()))
}

fn fetch_decode(agent: &ureq::Agent, url: &str, max_side: u32, max_bytes: u64) -> Result<(u32, u32, Vec<u8>), String> {
    if !is_allowed_host(url) {
        return Err("host not allowed".into());
    }
    let resp = agent
        .get(url)
        .set("User-Agent", UA)
        .set("Referer", "https://www.douyin.com/")
        .call()
        .map_err(|e| format!("http {}", e))?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(max_bytes)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    decode_bytes(bytes, max_side)
}

/// Decode compressed image bytes to premultiplied BGRA (max side `max_side`) through WIC.
fn decode_bytes(bytes: Vec<u8>, max_side: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let dir = dir().clone();
    let tmp = dir.join(format!("dec_{}.src", std::process::id()));
    fs::write(&tmp, &bytes).map_err(|e| format!("tmp {}", e))?;
    let res = unsafe { wic_decode_file_impl(&tmp, max_side) };
    let _ = fs::remove_file(&tmp);
    res
}

/// Decode an official login QR PNG (512x512 palette PNG) to premultiplied BGRA, max side 320.
pub fn decode_qr_png(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let p = std::env::temp_dir().join(format!("rust-dy-qr-{}.png", std::process::id()));
    fs::write(&p, bytes).map_err(|e| format!("qr tmp {}", e))?;
    let res = unsafe { wic_decode_file_impl(&p, 320) };
    let _ = fs::remove_file(&p);
    res
}

/// Decode the embedded Rustreel wordmark PNG（`icons/rustreel-wordmark-transparent.png`，
/// 1472×382 透明底白字定版）to premultiplied BGRA, max side 960（2x 屏上显示也足够）。
/// 供启动页与设置页「关于」使用。
///
/// WIC 要求当前线程已初始化 COM；UI 主线程从未 CoInitialize（且 WebView2 依赖 STA），
/// 所以这里放到一次性的 MTA worker 线程里解码（只在首次使用时发生一次）。
pub fn decode_wordmark_png(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let p = std::env::temp_dir().join(format!("rustreel-wordmark-{}.png", std::process::id()));
    fs::write(&p, bytes).map_err(|e| format!("wordmark tmp {}", e))?;
    let p2 = p.clone();
    let res = std::thread::scope(|sc| {
        sc.spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let r = wic_decode_file_impl(&p2, 960);
            CoUninitialize();
            r
        })
        .join()
        .unwrap_or_else(|_| Err("wordmark decode thread panicked".into()))
    });
    let _ = fs::remove_file(&p);
    res
}

/// Covers are shown up to ~900px wide (精选 hero card); avatars keep their native ~100px size.
/// Bump the cache-key prefix whenever decode resolution changes so stale low-res cache files miss.
const DECODE_MAX_SIDE: u32 = 960;
/// 图文大图解码上限（舞台高度最高 1440 物理像素，1280 足够且解码/内存可控）。
const LARGE_MAX_SIDE: u32 = 1280;

fn cache_path(dir: &PathBuf, url: &str) -> PathBuf {
    dir.join(format!("{}.bgra", fnv(&format!("v2:{}", url))))
}

/// 图文大图缓存文件（`L` 前缀 + 不同哈希，和封面缓存互不覆盖）。
fn cache_path_large(dir: &PathBuf, url: &str) -> PathBuf {
    dir.join(format!("L{}.bgra", fnv(&format!("v2:{}", url))))
}

unsafe fn wic_decode_file_impl(path: &std::path::Path, maxd: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
        .map_err(|e| format!("WIC factory {}", e))?;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let dec = factory
        .CreateDecoderFromFilename(PCWSTR(wide.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnLoad)
        .map_err(|e| format!("WIC decoder {}", e))?;
    let frame = dec.GetFrame(0).map_err(|e| format!("WIC frame {}", e))?;
    let mut w0 = 0u32;
    let mut h0 = 0u32;
    frame.GetSize(&mut w0, &mut h0).map_err(|e| e.to_string())?;
    if w0 == 0 || h0 == 0 || w0 > 4096 || h0 > 4096 {
        return Err("bad dims".into());
    }
    let (w, h) = if w0 > maxd || h0 > maxd {
        let s = (maxd as f32 / w0.max(h0) as f32).max(0.01);
        (((w0 as f32 * s).round() as u32).max(1), ((h0 as f32 * s).round() as u32).max(1))
    } else {
        (w0, h0)
    };
    let conv = factory.CreateFormatConverter().map_err(|e| format!("WIC conv {}", e))?;
    if (w, h) != (w0, h0) {
        let scaler = factory.CreateBitmapScaler().map_err(|e| format!("WIC scaler {}", e))?;
        scaler
            .Initialize(&frame, w, h, WICBitmapInterpolationModeFant)
            .map_err(|e| format!("WIC scale init {}", e))?;
        conv.Initialize(
            &scaler,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None::<&IWICPalette>,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .map_err(|e| format!("WIC conv init {}", e))?;
    } else {
        conv.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None::<&IWICPalette>,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .map_err(|e| format!("WIC conv init {}", e))?;
    }
    let stride = w * 4;
    let mut px = vec![0u8; (stride * h) as usize];
    conv.CopyPixels(std::ptr::null(), stride, &mut px)
        .map_err(|e| format!("WIC copy {}", e))?;
    Ok((w, h, px))
}

fn prune(dir: &PathBuf) {
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut total = 0u64;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            if let Ok(md) = e.metadata() {
                let p = e.path();
                let sz = md.len();
                if p.extension().and_then(|x| x.to_str()) == Some("tmp") {
                    let _ = fs::remove_file(&p);
                    continue;
                }
                if p.extension().and_then(|x| x.to_str()) != Some("bgra") {
                    continue;
                }
                total += sz;
                files.push((md.modified().unwrap_or(SystemTime::UNIX_EPOCH), sz, p));
            }
        }
    }
    if total <= CAP {
        return;
    }
    files.sort_by_key(|f| f.0);
    for (_, sz, p) in files {
        if total <= PRUNE_TO {
            break;
        }
        if fs::remove_file(&p).is_ok() {
            total = total.saturating_sub(sz);
        }
    }
}

pub fn cache_stats() -> (usize, u64) {
    let dir = dir();
    let mut n = 0usize;
    let mut bytes = 0u64;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().extension().and_then(|x| x.to_str()) == Some("bgra") {
                if let Ok(md) = e.metadata() {
                    n += 1;
                    bytes += md.len();
                }
            }
        }
    }
    (n, bytes)
}

#[cfg(test)]
mod tests {
    use super::normalize_img_url;

    #[test]
    fn normalize_sign_douyinpic_host_keeps_path_and_query() {
        let u = "https://p3-pc-sign.douyinpic.com/aweme/100x100/aweme-avatar/tos-cn-i-abc.jpeg?lk3s=100&x-expires=179&x-signature=Sig%3D%3D";
        let n = normalize_img_url(u);
        assert_eq!(n, "https://p3-pc.douyinpic.com/aweme/100x100/aweme-avatar/tos-cn-i-abc.jpeg?lk3s=100&x-expires=179&x-signature=Sig%3D%3D");
        assert_eq!(normalize_img_url(&n), n);
        assert_eq!(normalize_img_url("https://p3-pc.douyinpic.com/a.jpeg"), "https://p3-pc.douyinpic.com/a.jpeg");
        assert_eq!(normalize_img_url("https://p3-sign.byteimg.com/a.jpeg"), "https://p3-sign.byteimg.com/a.jpeg");
        assert_eq!(normalize_img_url("https://example.com/a.jpeg"), "https://example.com/a.jpeg");
    }
}
