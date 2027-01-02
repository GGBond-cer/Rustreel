//! Background image cache (avatars / emoji / default images).
//! - Downloads only from ByteDance/Douyin image CDN hosts (https, 443).
//! - Decodes via Windows WIC in the worker, stores premultiplied BGRA + 8-byte dims header.
//! - Cache dir: %LOCALAPPDATA%\Rustreel\image_cache (or DOUYIN_IMG_CACHE); cap 256 MB, prune to 220 MB (throttled).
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
use std::sync::atomic::{AtomicU64, Ordering};

/// 图片异步就绪代号：每次 `drain_ready` 取到新完成的图片就递增，供离屏缓存判断是否需要重建。
static READY_GEN: AtomicU64 = AtomicU64::new(0);

/// 当前已交付就绪图片的代号（单调递增）。
pub fn ready_gen() -> u64 {
    READY_GEN.load(Ordering::Relaxed)
}

fn upgrade_https(url: &str) -> String {
    let u = url.trim();
    if let Some(rest) = u.strip_prefix("http://") {
        format!("https://{}", rest)
    } else {
        u.to_string()
    }
}

fn avatar_path_of(url: &str) -> Option<&str> {
    let u = url.trim();
    let rest = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://"))?;
    let (host, tail) = rest.split_once('/')?;
    if !host.to_ascii_lowercase().ends_with(".douyinpic.com") {
        return None;
    }
    let path = tail.split('?').next().unwrap_or(tail).split('#').next().unwrap_or("");
    if path.is_empty() || !path.to_ascii_lowercase().contains("avatar") {
        return None;
    }
    Some(path)
}

/// 头像 URL 规范化：**严格只处理头像路径**（path 含 `avatar`），封面/图文路径绝不动 `-sign`。
/// 头像 `-sign` 域 URL 带 `x-expires`/`x-signature`（实测约 48h 有效期），过期后必 403；
/// 而同一头像 path 在非签名域 `p3-pc.douyinpic.com` 去掉 query 实测 HTTP 200 且字节与签名版完全一致。
/// 统一收敛到无时效的 `p3-pc` 无 query URL，既解决重启后头像偶发不显示，又让磁盘缓存 key 不随签名轮换而失效。
pub fn canonical_avatar_url(url: &str) -> String {
    let u = upgrade_https(url);
    if let Some(path) = avatar_path_of(&u) {
        return format!("https://p3-pc.douyinpic.com/{}", path);
    }
    u
}

/// 规范化图片 URL：头像走 `canonical_avatar_url`（去时效签名）；封面只做 `http://` -> `https://`。
/// 封面铁律保持不变：`p3-pc-sign` / `p9-pc-sign` 封面原样带 query 请求，去掉 `-sign` 会触发
/// `code 1004 domain forbidden` 或 DNS 不存在（旧版去 `-sign` 规则曾导致整排封面全灰）。
pub fn normalize_img_url(url: &str) -> String {
    canonical_avatar_url(url)
}

/// 按优先级构造同一图片的候选下载 URL。
/// 头像优先无 query 非签名域（`p3-pc` -> `p11` -> `p3` -> `p26`，均已实测 200），原签名 URL 仅作最后兜底；
/// 封面绝不跨 `p3`/`p9` 前缀替换（CDN 域授权绑定前缀），保留原 `-pc` -> `-pc-sign` 原 query 备选。
pub fn candidate_urls(url: &str) -> Vec<String> {
    if avatar_path_of(url).is_some() {
        let canon = normalize_img_url(url);
        let path = canon.strip_prefix("https://p3-pc.douyinpic.com/").unwrap_or("");
        let mut out = Vec::new();
        for u in [
            canon.clone(),
            format!("https://p11.douyinpic.com/{}", path),
            format!("https://p3.douyinpic.com/{}", path),
            format!("https://p26.douyinpic.com/{}", path),
        ] {
            if !out.contains(&u) {
                out.push(u);
            }
        }
        let orig = upgrade_https(url);
        if orig != canon && orig.starts_with("https://") && !out.contains(&orig) {
            out.push(orig);
        }
        return out;
    }
    let canon = normalize_img_url(url);
    let mut out = vec![canon.clone()];
    if let Some(rest) = canon.strip_prefix("https://") {
        if let Some((host, tail)) = rest.split_once('/') {
            if let Some(prefix) = host.strip_suffix("-pc.douyinpic.com") {
                let digits_ok = !prefix.is_empty()
                    && prefix.starts_with('p')
                    && prefix[1..].bytes().all(|b| b.is_ascii_digit());
                if digits_ok {
                    let alt = format!("https://{}-pc-sign.douyinpic.com/{}", prefix, tail);
                    if alt != canon {
                        out.push(alt);
                    }
                }
            }
        }
    }
    out
}

/// 根据图片魔数识别真实扩展名（WIC `CreateDecoderFromFilename` 依赖扩展名选择解码器，
/// 旧的固定 `.src` 后缀会让 WebP/PNG 在部分机器上选不到 codec）。
fn sniff_img_ext(bytes: &[u8]) -> &'static str {
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        ".webp"
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        ".png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        ".jpg"
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        ".heic"
    } else if bytes.starts_with(&[0x47, 0x49, 0x46, 0x38]) {
        ".gif"
    } else {
        ".jpg"
    }
}

/// 下载失败后的冷却秒数：防止坏 URL 每帧重绘都重新入队，打满图片 worker 并刷屏日志。
const FAIL_COOLDOWN_SECS: u64 = 6;

const CAP: u64 = 256 * 1024 * 1024;
const PRUNE_TO: u64 = 220 * 1024 * 1024;
/// 图片并发下载 worker 数：原 1 个串行 worker 遇到慢头像/慢大图会队头阻塞所有封面；
/// 8 路并发让搜索首屏 ~17 张封面与头像在 2 批内完成加载，减少封面逐张慢出观感。
const IMG_WORKERS: usize = 8;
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
    let rest = &url["https://".len()..];
    if rest.chars().any(|c| c == '\\' || c <= '\x1f' || c == '\x7f' || c.is_whitespace()) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('[') || authority.contains(']') {
        return false;
    }
    let host_part = match authority.matches(':').count() {
        0 => authority,
        1 => {
            let (h, p) = authority.split_once(':').unwrap_or(("", ""));
            if p != "443" {
                return false;
            }
            h
        }
        _ => return false,
    };
    let hl = host_part.to_ascii_lowercase();
    host_part == "douyinpic.com"
        || host_part.ends_with(".douyinpic.com")
        || host_part == "douyin.com"
        || host_part.ends_with(".douyin.com")
        || host_part == "byteimg.com"
        || host_part.ends_with(".byteimg.com")
        || host_part == "bytedance.com"
        || host_part.ends_with(".bytedance.com")
        || hl == "i0.hdslb.com"
        || hl == "i1.hdslb.com"
        || hl == "apic.douyucdn.cn"
        || hl == "rpic.douyucdn.cn"
}

fn cache_dir() -> PathBuf {
    if let Ok(d) = std::env::var("DOUYIN_IMG_CACHE") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.is_empty() {
            return PathBuf::from(local).join("Rustreel").join("image_cache");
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

static LAST_PRUNE: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn prune_throttled(dir: &PathBuf) {
    let cell = LAST_PRUNE.get_or_init(|| Mutex::new(None));
    if let Ok(mut last) = cell.lock() {
        let due = last.map(|t| t.elapsed() >= Duration::from_secs(30)).unwrap_or(true);
        if due {
            *last = Some(Instant::now());
            prune(dir);
        }
    }
}

pub fn init() -> &'static State {
    ST.get_or_init(|| {
        let dir = cache_dir();
        let _ = fs::create_dir_all(&dir);
        prune(&dir);
        let (tx, rx) = mpsc::channel::<ImgJob>();
        let (rtx, rrx) = mpsc::channel::<String>();
        let shared_rx = std::sync::Arc::new(Mutex::new(rx));
        let work_dir = dir.clone();
        for wid in 0..IMG_WORKERS {
            let work_rx = shared_rx.clone();
            let wdir = work_dir.clone();
            let rtx = rtx.clone();
            std::thread::Builder::new()
                .name(format!("img-worker-{}", wid))
                .spawn(move || {
                    unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
                    let agent = ureq::AgentBuilder::new()
                        .timeout_connect(Duration::from_secs(3))
                        .timeout(Duration::from_secs(6))
                        .user_agent(UA)
                        .build();
                    loop {
                        let job = {
                            let guard = match work_rx.lock() {
                                Ok(g) => g,
                                Err(_) => break,
                            };
                            match guard.recv() {
                                Ok(j) => j,
                                Err(_) => break,
                            }
                        };
                        let is_large = job.key.starts_with("L:");
                        let is_comment = job.key.starts_with("C:");
                        let path = if is_large {
                            cache_path_large(&wdir, &job.url)
                        } else if is_comment {
                            cache_path_comment(&wdir, &job.url)
                        } else {
                            cache_path(&wdir, &job.url)
                        };
                        let mut ok = path.exists();
                        if !ok {
                            let max_side = if is_large {
                                LARGE_MAX_SIDE
                            } else if is_comment {
                                COMMENT_MAX_SIDE
                            } else {
                                DECODE_MAX_SIDE
                            };
                            let max_bytes = if is_large { 12 * 1024 * 1024 } else { 3 * 1024 * 1024 };
                            match fetch_decode(&agent, &job.url, max_side, max_bytes) {
                                Ok((w, h, px)) => {
                                    let mut buf = Vec::with_capacity(8 + px.len());
                                    buf.extend_from_slice(&w.to_le_bytes());
                                    buf.extend_from_slice(&h.to_le_bytes());
                                    buf.extend_from_slice(&px);
                                    let tmp = path.with_extension(format!("tmp{}", wid));
                                    if fs::write(&tmp, &buf).is_ok() {
                                        if fs::rename(&tmp, &path).is_err() {
                                            let _ = fs::remove_file(&tmp);
                                        }
                                    } else {
                                        let _ = fs::remove_file(&tmp);
                                    }
                                    ok = path.exists();
                                }
                                Err(e) => {
                                    crate::logln!("[img] fail host={} err={} (cooldown {}s)", host_of(&job.url).unwrap_or("?"), e.chars().take(120).collect::<String>(), FAIL_COOLDOWN_SECS);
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
                        prune_throttled(&wdir);
                    }
                    unsafe { CoUninitialize(); }
                })
                .ok();
        }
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

/// 当前头像是否正处于下载失败冷却期（供 `poll_profile_backfill` 在 URL 非空但加载失败时补拉新 URL）。
pub fn avatar_recently_failed(url: &str) -> bool {
    let canon = normalize_img_url(url);
    if canon.is_empty() {
        return false;
    }
    let Some(st) = ST.get() else { return false };
    let key = format!("u:{}", canon);
    match st.failed_at.lock() {
        Ok(f) => f
            .get(&key)
            .map(|t| t.elapsed() < Duration::from_secs(FAIL_COOLDOWN_SECS))
            .unwrap_or(false),
        Err(_) => false,
    }
}

pub fn cached_path(url: &str) -> Option<PathBuf> {
    let canon = normalize_img_url(url);
    if canon.is_empty() {
        return None;
    }
    let st = init();
    let path = cache_path(&st.dir, canon.as_str());
    if path.exists() {
        Some(path)
    } else {
        None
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

/// 评论区图片缩略图（最长边 420 解码，单独缓存 `C<fnv>.bgra`）：只服务评论区小图展示，
/// 不占用头像/封面缓存键，也不把 591px 的中图整张常驻内存。
/// 命中返回缓存路径；未命中则后台下载解码并返回 None（调用方先画加载占位）。
pub fn request_comment(url: &str) -> Option<PathBuf> {
    let canon = normalize_img_url(url);
    let url = canon.as_str();
    if url.is_empty() {
        return None;
    }
    let st = init();
    let path = cache_path_comment(&st.dir, url);
    if path.exists() {
        return Some(path);
    }
    if !is_allowed_host(url) {
        return None;
    }
    let key = format!("C:{}", url);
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
    if !out.is_empty() {
        READY_GEN.fetch_add(out.len() as u64, Ordering::Relaxed);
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
    let cands = candidate_urls(url);
    let mut last_err = String::new();
    for cand in &cands {
        match fetch_decode_one(agent, cand, max_side, max_bytes) {
            Ok(v) => return Ok(v),
            Err(e) => {
                last_err = format!("{}: {}", host_of(cand).unwrap_or("?"), e);
            }
        }
    }
    Err(last_err)
}

fn fetch_decode_one(agent: &ureq::Agent, url: &str, max_side: u32, max_bytes: u64) -> Result<(u32, u32, Vec<u8>), String> {
    if !is_allowed_host(url) { return Err("image host not allowed".into()); }
    let is_bili = host_of(url).map(|h| h.eq_ignore_ascii_case("i0.hdslb.com") || h.eq_ignore_ascii_case("i1.hdslb.com")).unwrap_or(false);
    let referer = if is_bili { "https://live.bilibili.com/" } else { "https://www.douyin.com/" };
    let origin = if is_bili { "https://live.bilibili.com" } else { "https://www.douyin.com" };
    let resp = agent
        .get(url)
        .set("Referer", referer)
        .set("Origin", origin)
        .set("Accept", "image/webp,image/apng,image/*,*/*;q=0.8")
        .call()
        .map_err(|e| match e {
            // 错误信息不拼 URL，避免日志截断后只看到签名链接而看不到 HTTP 状态码，也避免把签名参数写进日志。
            ureq::Error::Status(code, _) => format!("HTTP {}", code),
            ureq::Error::Transport(t) => {
                let msg: String = t.message().unwrap_or("").chars().take(60).collect();
                if msg.is_empty() {
                    format!("transport {:?}", t.kind())
                } else {
                    format!("transport {:?} {}", t.kind(), msg)
                }
            }
        })?;
    let mut raw = Vec::with_capacity(256 * 1024);
    let mut limited = resp.into_reader().take(max_bytes);
    limited.read_to_end(&mut raw).map_err(|e| e.to_string())?;
    if raw.len() < 64 {
        return Err("response too small".into());
    }
    decode_bytes(raw, max_side)
}

#[cfg(test)]
mod url_tests {
    use super::*;

    #[test]
    fn signed_avatar_urls_normalize_to_permanent_non_sign_url_with_fallbacks() {
        let signed = "https://p3-pc-sign.douyinpic.com/aweme/100x100/aweme-avatar/abcDEF123?x-expires=1700000000&x-signature=deadbeef";
        let canon = "https://p3-pc.douyinpic.com/aweme/100x100/aweme-avatar/abcDEF123";
        assert_eq!(normalize_img_url(signed), canon);
        assert_eq!(canonical_avatar_url("http://p11.douyinpic.com/aweme/100x100/aweme-avatar/abcDEF123?lk3s=1"), canon);
        let cands = candidate_urls(signed);
        assert_eq!(cands[0], canon);
        assert!(cands.iter().any(|u| u == "https://p11.douyinpic.com/aweme/100x100/aweme-avatar/abcDEF123"));
        assert_eq!(cands.last().unwrap(), signed, "原签名 URL 仅作最后兜底");
        // 两个不同签名 query 指向同一头像 path 时缓存 key 一致（磁盘缓存命中）。
        let signed2 = "https://p3-pc-sign.douyinpic.com/aweme/100x100/aweme-avatar/abcDEF123?x-expires=1799999999&x-signature=9999";
        assert_eq!(candidate_urls(signed2)[0], candidate_urls(signed)[0]);
    }

    #[test]
    fn cover_urls_keep_sign_and_query_untouched() {
        let cover = "https://p3-pc-sign.douyinpic.com/tos-cn-i-0813c000-ce/oQExampleCover~tplv-dy-aweme-images:q75.webp?lk3s=138a59ce&x-expires=1700000000&x-signature=sig";
        assert_eq!(normalize_img_url(cover), cover, "封面绝不剥离 -sign 或去 query（避免 code 1004）");
        let cover_non_sign = "https://p3-pc.douyinpic.com/tos-cn-i-0813/oQExampleCover~tplv.webp?lk3s=1";
        let cc = candidate_urls(cover_non_sign);
        assert_eq!(cc[0], cover_non_sign);
        assert_eq!(cc.len(), 2, "封面保留原 -pc -> -pc-sign 备选");
    }
}

/// Decode compressed image bytes to premultiplied BGRA (max side `max_side`) through WIC.
fn decode_bytes(bytes: Vec<u8>, max_side: u32) -> Result<(u32, u32, Vec<u8>), String> {
    // 唯一临时文件名（进程内原子序号 + 全量字节 FNV-1a 哈希 + 长度）+ 魔数真实后缀，
    // 保证多 worker 并发解码绝不写同一临时路径，且 WIC 按真实魔数选中正确 codec。
    let ext = sniff_img_ext(&bytes);
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in &bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let tmp = std::env::temp_dir().join(format!("rfd_{}_{}_{}_{}{}", std::process::id(), seq, h, bytes.len(), ext));
    fs::write(&tmp, &bytes).map_err(|e| format!("tmp {}", e))?;
    let res = unsafe { wic_decode_file_impl(&tmp, max_side) };
    let _ = fs::remove_file(&tmp);
    res
}

/// Decode an official login QR PNG (512x512 palette PNG) to premultiplied BGRA, max side 320.
/// WIC `CreateDecoderFromFilename` 按扩展名选解码器：跨域回退 `fetch` 拉到的官方二维码可能是 JPEG，
/// 若统一写 `.png` 后缀会导致 PNG 解码器打不开 JPEG。按魔数选匹配扩展名（未知默认 `.png`）。
pub(crate) fn qr_bytes_ext(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpg"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "gif"
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp"
    } else {
        "png"
    }
}

pub fn decode_qr_png(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    static QR_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = QR_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let ext = qr_bytes_ext(bytes);
    let p = std::env::temp_dir().join(format!("rust-dy-qr-{}-{}.{}", std::process::id(), seq, ext));
    fs::write(&p, bytes).map_err(|e| format!("qr tmp {}", e))?;
    let res = unsafe { wic_decode_file_impl(&p, 320) };
    let _ = fs::remove_file(&p);
    res
}

/// Decode the embedded Rustreel wordmark PNG (`icons/rustreel-wordmark-modern.png`,
/// 2381×537 透明底白字定版) to premultiplied BGRA, max side 960（2x 屏上显示也足够）。
/// 供启动页与设置页「关于」使用。
///
/// WIC 要求当前线程已初始化 COM；UI 主线程从未 CoInitialize（且 WebView2 依赖 STA），
/// 所以这里放到一次性的 MTA worker 线程里解码（只在首次使用时发生一次）。
pub fn decode_wordmark_png(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    std::thread::scope(|sc| {
        sc.spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let r = wic_decode_bytes_impl(bytes, 960);
            CoUninitialize();
            r
        })
        .join()
        .unwrap_or_else(|_| Err("wordmark decode thread panicked".into()))
    })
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

/// 评论图片缩略图缓存上限：列表最大显示约 134 逻辑像素、ui_scale ≤ 1.0，420 足够清晰。
const COMMENT_MAX_SIDE: u32 = 420;

/// 评论图片缩略图缓存文件（`C` 前缀，与头像/封面/图文大图缓存互不覆盖）。
fn cache_path_comment(dir: &PathBuf, url: &str) -> PathBuf {
    dir.join(format!("C{}.bgra", fnv(&format!("v2:{}", url))))
}

unsafe fn wic_decode_source_impl(
    factory: &IWICImagingFactory,
    frame: &IWICBitmapSource,
    maxd: u32,
) -> Result<(u32, u32, Vec<u8>), String> {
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
            .Initialize(frame, w, h, WICBitmapInterpolationModeFant)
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
            frame,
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

unsafe fn wic_decode_bytes_impl(bytes: &[u8], maxd: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
        .map_err(|e| format!("WIC factory {}", e))?;
    let stream = factory.CreateStream().map_err(|e| format!("WIC stream {}", e))?;
    stream
        .InitializeFromMemory(bytes)
        .map_err(|e| format!("WIC stream init {}", e))?;
    let dec = factory
        .CreateDecoderFromStream(&*stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad)
        .map_err(|e| format!("WIC decoder {}", e))?;
    let frame = dec.GetFrame(0).map_err(|e| format!("WIC frame {}", e))?;
    wic_decode_source_impl(&factory, &frame, maxd)
}

unsafe fn wic_decode_file_impl(path: &std::path::Path, maxd: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
        .map_err(|e| format!("WIC factory {}", e))?;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let dec = factory
        .CreateDecoderFromFilename(PCWSTR(wide.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnLoad)
        .map_err(|e| format!("WIC decoder {}", e))?;
    let frame = dec.GetFrame(0).map_err(|e| format!("WIC frame {}", e))?;
    wic_decode_source_impl(&factory, &frame, maxd)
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
    use super::{candidate_urls, is_allowed_host, normalize_img_url, sniff_img_ext};

    #[test]
    fn normalize_preserves_sign_host_and_upgrades_http() {
        let u = "https://p3-pc-sign.douyinpic.com/tos-cn-i-dy/abc~tplv-dy-cropcenter:323:430.jpeg?lk3s=100&x-signature=Sig%3D";
        assert_eq!(normalize_img_url(u), u);
        assert_eq!(normalize_img_url(&normalize_img_url(u)), u);
        assert_eq!(
            normalize_img_url("http://p9-pc-sign.douyinpic.com/a.jpeg"),
            "https://p9-pc-sign.douyinpic.com/a.jpeg"
        );
        assert_eq!(normalize_img_url("https://p3-sign.byteimg.com/a.jpeg"), "https://p3-sign.byteimg.com/a.jpeg");
        assert_eq!(normalize_img_url("https://example.com/a.jpeg"), "https://example.com/a.jpeg");
        assert!(is_allowed_host(&normalize_img_url(u)));
        assert!(is_allowed_host(&normalize_img_url("http://p9-pc-sign.douyinpic.com/a.jpeg")));
    }

    #[test]
    fn candidate_urls_fallback_keeps_same_pc_prefix() {
        let u3 = "https://p3-pc.douyinpic.com/tos-cn-i-dy/a.jpeg?x-signature=S";
        let c3 = candidate_urls(u3);
        assert_eq!(c3[0], u3);
        assert_eq!(c3[1], "https://p3-pc-sign.douyinpic.com/tos-cn-i-dy/a.jpeg?x-signature=S");
        assert_eq!(c3.len(), 2);

        let u9 = "https://p9-pc.douyinpic.com/tos-cn-i-dy/b.jpeg?l=123";
        let c9 = candidate_urls(u9);
        assert_eq!(c9[1], "https://p9-pc-sign.douyinpic.com/tos-cn-i-dy/b.jpeg?l=123");

        let us = "https://p3-pc-sign.douyinpic.com/tos-cn-i-dy/a.jpeg";
        assert_eq!(candidate_urls(us), vec![us.to_string()]);
        let ub = "https://evil-pc.douyinpic.com/a.jpeg";
        assert_eq!(candidate_urls(ub), vec![ub.to_string()]);
    }

    #[test]
    fn sniff_img_ext_matches_real_magic() {
        assert_eq!(sniff_img_ext(b"RIFF\x24\x00\x00\x00WEBPVP8 "), ".webp");
        assert_eq!(sniff_img_ext(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]), ".jpg");
        assert_eq!(sniff_img_ext(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A]), ".png");
    }
}

#[cfg(test)]
mod qr_magic_ext_tests {
    #[test]
    fn qr_ext_follows_magic_bytes() {
        assert_eq!(super::qr_bytes_ext(b"\x89PNG\r\n\x1a\nxxxx"), "png");
        assert_eq!(super::qr_bytes_ext(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]), "jpg");
        assert_eq!(super::qr_bytes_ext(b"GIF89a...."), "gif");
        assert_eq!(super::qr_bytes_ext(b"RIFF\x00\x00\x00\x00WEBPVP8 "), "webp");
        assert_eq!(super::qr_bytes_ext(b"unknown"), "png");
    }
}

#[cfg(test)]
mod p207_authority_tests {
    use super::*;

    #[test]
    fn p207_rejects_parser_differential_and_port_bypasses() {
        let bad = [
            "https://evil.example?@p3.douyinpic.com/a.jpg",
            "https://evil.example#@p3.douyinpic.com/a.jpg",
            r"https://127.0.0.1\@p3.douyinpic.com/a.jpg",
            "https://p3.douyinpic.com:8443/x.jpg",
            "https://evil-douyinpic.com/a.jpg",
            "https://douyinpic.com.evil.com/a.jpg",
            "https://user@p3.douyinpic.com/a.jpg",
            "https://user:pass@p3.douyinpic.com:443/a.jpg",
            "https://p3.douyinpic.com:/a.jpg",
            "https://p3.douyinpic.com:4430/a.jpg",
            "https://p3.douyinpic.com:443:80/a.jpg",
            "https://p3.douyinpic.com:/443/a.jpg",
            "https://:443/a.jpg",
            "https:///a.jpg",
            "https://?x=1",
            "https://[::1]@p3.douyinpic.com/a.jpg",
            "https://[::1]/a.jpg",
            r"https://p3.douyinpic.com\evil.com/a.jpg",
            "http://p3.douyinpic.com/a.jpg",
            "HTTPS://p3.douyinpic.com/a.jpg",
            "https://p3.douyinpic.com/a.jpg\n",
            "https://p3.douyinpic.com:44 3/a.jpg",
        ];
        let accepted: Vec<&str> = bad.iter().copied().filter(|u| is_allowed_host(u)).collect();
        assert!(accepted.is_empty(), "wrongly accepted non-whitelisted URLs: {:?}", accepted);

        let controls = [
            format!("https://p3.douyinpic.com/\u{0000}a.jpg"),
            format!("https://p3.douyinpic.com/\u{001f}a.jpg"),
            format!("https://p3.douyinpic.com/\u{007f}a.jpg"),
            format!("https://p3.douyinpic.com/\u{3000}a.jpg"),
        ];
        for u in &controls {
            assert!(!is_allowed_host(u), "control/space char URL must be rejected");
        }
    }

    #[test]
    fn p207_accepts_normal_whitelist_https_urls() {
        let good = [
            "https://p3-pc-sign.douyinpic.com/a.jpg",
            "https://p3.douyinpic.com:443/a.jpg",
            "https://p3-sign.byteimg.com/b.jpg",
            "https://douyinpic.com/a.jpg",
            "https://p3.douyin.com/c.jpg",
            "https://lf3.bytedance.com/d.png",
            "https://p3-pc.douyinpic.com/tos-cn/abc.webp?lk3s=123&x-signature=abc#frag",
            "https://p3.douyinpic.com?a=1",
            "https://p3.douyinpic.com:443/a.jpg?x=1",
        ];
        for u in good {
            assert!(is_allowed_host(u), "normal CDN URL must stay allowed");
        }
        assert_eq!(host_of("https://p3.douyinpic.com:8443/a.jpg"), Some("p3.douyinpic.com"));
    }

    #[test]
    fn bili_hdslb_image_hosts_strict_https_only() {
        assert!(is_allowed_host("https://i0.hdslb.com/bfs/face/a.jpg"));
        assert!(is_allowed_host("https://i1.hdslb.com/bfs/face/b.jpg"));
        assert!(is_allowed_host("https://i0.hdslb.com:443/bfs/face/a.jpg"));
        assert!(!is_allowed_host("http://i0.hdslb.com/bfs/face/a.jpg"));
        assert!(!is_allowed_host("https://i2.hdslb.com/bfs/face/a.jpg"));
        assert!(!is_allowed_host("https://i0.hdslb.com.evil.com/a.jpg"));
        assert!(!is_allowed_host("https://i0.hdslb.com@evil.com/a.jpg"));
        assert!(!is_allowed_host("https://i0.hdslb.com:8443/a.jpg"));
        assert!(!is_allowed_host("https://a.hdslb.com/a.jpg"));
        assert_eq!(candidate_urls("https://i0.hdslb.com/bfs/face/a.jpg"), vec!["https://i0.hdslb.com/bfs/face/a.jpg".to_string()]);
    }

    #[test]
    fn p207_candidate_urls_all_pass_strict_host_check() {
        let inputs = [
            "https://p3-pc-sign.douyinpic.com/aweme/100x100/aweme-avatar/abc123?x-expires=1700000000&x-signature=deadbeef",
            "http://p11.douyinpic.com/aweme/100x100/aweme-avatar/def456?lk3s=1",
            "https://p3-pc.douyinpic.com/tos-cn-i-0813/cover.webp?lk3s=1",
            "https://p3-pc-sign.douyinpic.com/tos-cn-i-0813c000-ce/oQCover~tplv.webp?lk3s=1&x-signature=sig",
            "https://p3-sign.byteimg.com/tos-cn-i/avatar.jpg?x=1",
        ];
        for u in inputs {
            let cands = candidate_urls(u);
            assert!(!cands.is_empty());
            for c in &cands {
                assert!(is_allowed_host(c), "candidate URL must pass strict check");
            }
        }
    }

    #[test]
    fn p207_fetch_decode_rechecks_before_any_request() {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(std::time::Duration::from_millis(500))
            .timeout(std::time::Duration::from_millis(800))
            .build();
        let bad_direct = "http://127.0.0.1:9/x.jpg";
        let e1 = fetch_decode_one(&agent, bad_direct, 128, 1024 * 1024).unwrap_err();
        assert_eq!(e1, "image host not allowed", "fetch_decode_one must reject before network call");
        let bad_port = "https://127.0.0.1:9/x.jpg";
        let e2 = fetch_decode_one(&agent, bad_port, 128, 1024 * 1024).unwrap_err();
        assert_eq!(e2, "image host not allowed", "non-443 port rejected before request");

        let e3 = fetch_decode(&agent, bad_direct, 128, 1024 * 1024).unwrap_err();
        assert!(e3.ends_with("image host not allowed"), "fetch_decode candidates must each be rechecked: {e3}");
    }
}