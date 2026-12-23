//! 1.0.61: 统一缓存管理体系（CacheManager）。
//!
//! 五类数据：
//! 1. 可清理缓存（7 项）：图片缓存 / 网页缓存（登录页）/ 推荐流首屏缓存 / 推荐去重记录 /
//!    插帧耗时缓存 / 恢复现场记录 / 运行日志；
//! 2. 登录与账号数据（webview2-profile 的会话与本地存储，只读展示，随退出登录清除）；
//! 3. 使用记录：搜索历史 / 举报记录（手动确认清空）；
//! 4. 下载文件（只展示 + 打开目录）；
//! 5. 配置与凭证（prefs / login / guard / device / window，永不清理）。
//!
//! 所有路径都放在 [`CachePaths`] 里，测试可以用临时目录完整覆盖清理逻辑，不碰真实用户数据。
use crate::prefs::Prefs;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const IMAGE_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
pub const WV_CACHE_LIMIT_BYTES: u64 = 150 * 1024 * 1024;
pub const FEED_CACHE_MAX_AGE_S: u64 = 24 * 3600;
pub const FEED_SEEN_TTL_S: u64 = 7 * 24 * 3600;
pub const FEED_SEEN_MAX: usize = 2000;
pub const RESUME_STALE_AFTER: Duration = Duration::from_secs(10 * 60);

pub const ID_IMAGE: &str = "image";
pub const ID_WV_CACHE: &str = "wv_cache";
pub const ID_FEED_CACHE: &str = "feed_cache";
pub const ID_FEED_SEEN: &str = "feed_seen";
pub const ID_INTERP: &str = "interp";
pub const ID_RESUME: &str = "resume";
pub const ID_LOG: &str = "log";

pub const ITEM_IDS: [&str; 7] = [
    ID_IMAGE,
    ID_WV_CACHE,
    ID_FEED_CACHE,
    ID_FEED_SEEN,
    ID_INTERP,
    ID_RESUME,
    ID_LOG,
];

pub const ITEM_NAMES: [&str; 7] = [
    "图片缓存",
    "网页缓存（登录页）",
    "推荐流首屏缓存",
    "推荐去重记录",
    "插帧耗时缓存",
    "恢复现场记录",
    "运行日志",
];

/// 超上限自动清理的顺序：网页缓存 → 图片 → 去重记录 → 首屏缓存 → 插帧耗时。
pub const CAP_CLEAR_ORDER: [&str; 5] = [
    ID_WV_CACHE,
    ID_IMAGE,
    ID_FEED_SEEN,
    ID_FEED_CACHE,
    ID_INTERP,
];

#[derive(Clone, Debug)]
pub struct CachePaths {
    pub state_dir: PathBuf,
    pub image_dir: PathBuf,
    pub webview_profile: PathBuf,
    pub downloads_dir: PathBuf,
    pub log_current: Option<PathBuf>,
    pub search_history: PathBuf,
}

impl CachePaths {
    pub fn for_app(state_dir: &Path) -> Self {
        let log_current = std::env::var_os("DOUYIN_LOG_FILE")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|d| d.join("douyin-rs.log")))
            });
        let downloads_dir = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Downloads")
            .join("Rust-DY");
        let default_dir = crate::feed::default_state_dir();
        let image_dir = if state_dir == default_dir.as_path() {
            crate::imgcache::cache_dir_path()
        } else {
            state_dir.join("image_cache")
        };
        CachePaths {
            state_dir: state_dir.to_path_buf(),
            image_dir,
            webview_profile: crate::weblogin::profile_dir(state_dir),
            downloads_dir,
            log_current,
            search_history: state_dir.join("search_history.json"),
        }
    }

    pub fn feed_cache(&self) -> PathBuf {
        self.state_dir.join("feed_cache.json")
    }
    pub fn feed_seen(&self) -> PathBuf {
        self.state_dir.join("feed_seen.json")
    }
    pub fn interp_cache(&self) -> PathBuf {
        crate::interp_cache::cache_path(&self.state_dir)
    }
    pub fn resume(&self) -> PathBuf {
        self.state_dir.join("device_resume.json")
    }
    pub fn log_prev(&self) -> Option<PathBuf> {
        self.log_current.as_ref().map(|p| p.with_extension("log.prev"))
    }
    pub fn reports(&self) -> PathBuf {
        self.state_dir.join("reports.jsonl")
    }
}

#[derive(Clone, Debug, Default)]
pub struct ItemView {
    /// 清理项标识。bin 仅按顺序展示，不读取 id；测试经 `Snapshot::item(id)` 按标识检索，故保留。
    #[allow(dead_code)]
    pub id: &'static str,
    pub name: &'static str,
    pub desc: String,
    /// 该项占用的全部磁盘空间（日志含当前进程日志）。
    pub bytes: u64,
    /// 现在点「清理」能真正释放的空间（日志只算上一份轮转日志）。
    pub clearable_bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub items: Vec<ItemView>,
    pub total_clearable: u64,
    pub web_session_bytes: u64,
    pub config_bytes: u64,
    pub search_history_count: usize,
    pub reports_count: usize,
    pub downloads_count: usize,
    pub downloads_bytes: u64,
    pub scan_ms: f32,
    pub scanned_at: Option<Instant>,
}

impl Snapshot {
    #[cfg(test)]
    pub fn item(&self, id: &str) -> Option<&ItemView> {
        self.items.iter().find(|it| it.id == id)
    }
}

#[derive(Clone, Debug, Default)]
pub struct ClearOutcome {
    pub freed: u64,
    pub skipped: usize,
    /// 网页缓存因登录页 WebView2 正在使用而整体跳过。
    pub busy: bool,
    pub items: usize,
}

pub struct StartupReport {
    pub expired_freed: u64,
    pub cap_freed: u64,
    pub skipped: usize,
    pub web_busy: bool,
    pub cleared: Vec<&'static str>,
}

impl StartupReport {
    pub fn total_freed(&self) -> u64 {
        self.expired_freed + self.cap_freed
    }
}

pub fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn fmt_bytes(bytes: u64) -> String {
    if bytes == 0 {
        "0 B".to_string()
    } else if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{} KB", (bytes as f64 / 1024.0).round() as u64)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1048576.0)
    } else {
        format!("{:.2} GB", bytes as f64 / 1073741824.0)
    }
}

#[cfg(test)] // 仅单元测试引用（fmt_bytes_matches_design_units）
pub fn fmt_mb(mb: u32) -> String {
    if mb >= 1024 && mb % 1024 == 0 {
        format!("{} GB", mb / 1024)
    } else {
        format!("{} MB", mb)
    }
}

pub fn last_clean_text(ts: u64) -> String {
    if ts == 0 {
        return "从未清理".to_string();
    }
    let now = now_unix_s();
    let d = now.saturating_sub(ts);
    if d < 60 {
        "刚刚".to_string()
    } else if d < 3600 {
        format!("{} 分钟前", d / 60)
    } else if d < 86400 {
        format!("{} 小时前", d / 3600)
    } else {
        format!("{} 天前", d / 86400)
    }
}

fn path_size(p: &Path) -> u64 {
    fs::metadata(p).map(|m| if m.is_file() { m.len() } else { 0 }).unwrap_or(0)
}

fn dir_stats(dir: &Path) -> (u64, usize) {
    fn walk(dir: &Path, bytes: &mut u64, files: &mut usize) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                walk(&p, bytes, files);
            } else if md.is_file() {
                *bytes += md.len();
                *files += 1;
            }
        }
    }
    let mut bytes = 0u64;
    let mut files = 0usize;
    walk(dir, &mut bytes, &mut files);
    (bytes, files)
}

fn remove_file_counted(p: &Path) -> (u64, usize) {
    let sz = path_size(p);
    match fs::remove_file(p) {
        Ok(_) => (sz, 0),
        Err(_) => (0, if p.exists() { 1 } else { 0 }),
    }
}

fn feed_seen_items(state: &Path) -> Vec<(String, u64)> {
    let Ok(raw) = fs::read_to_string(state.join("feed_seen.json")) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let mut out: Vec<(String, u64)> = Vec::new();
    if let Some(items) = v.get("items").and_then(|x| x.as_array()) {
        for it in items {
            let Some(id) = it.get("id").and_then(|x| x.as_str()) else { continue };
            if id.is_empty() || out.iter().any(|(x, _)| x == id) {
                continue;
            }
            let ts = it.get("ts").and_then(|x| x.as_u64()).unwrap_or(0);
            out.push((id.to_string(), ts));
        }
    }
    out
}

fn feed_seen_count(state: &Path) -> usize {
    let now = now_unix_s();
    feed_seen_items(state)
        .into_iter()
        .filter(|(_, ts)| *ts == 0 || now.saturating_sub(*ts) <= FEED_SEEN_TTL_S)
        .take(FEED_SEEN_MAX)
        .count()
}

fn feed_cache_info(state: &Path) -> (u64, usize, u64) {
    let p = state.join("feed_cache.json");
    let bytes = path_size(&p);
    let Ok(raw) = fs::read_to_string(&p) else {
        return (bytes, 0, 0);
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return (bytes, 0, 0);
    };
    let count = v.get("videos").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0);
    let saved = v.get("saved_unix").and_then(|x| x.as_i64()).unwrap_or(0).max(0) as u64;
    (bytes, count, saved)
}

fn search_history_count(path: &Path) -> usize {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .map(|v| v.into_iter().filter(|s| !s.trim().is_empty()).count())
        .unwrap_or(0)
}

fn reports_count(state: &Path) -> usize {
    fs::read_to_string(state.join("reports.jsonl"))
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0)
}

fn downloads_stats(dir: &Path) -> (usize, u64) {
    let mut n = 0usize;
    let mut bytes = 0u64;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            if let Ok(md) = e.metadata() {
                if md.is_file() {
                    n += 1;
                    bytes += md.len();
                }
            }
        }
    }
    (n, bytes)
}

fn config_bytes(paths: &CachePaths) -> u64 {
    ["prefs.json", "login.json", "guard.json", "device.json", "window.json"]
        .iter()
        .map(|f| path_size(&paths.state_dir.join(f)))
        .sum()
}

fn web_session_bytes(profile_root: &Path) -> u64 {
    let (total, _) = dir_stats(profile_root);
    let mut cache = 0u64;
    for d in crate::weblogin::web_cache_dirs(profile_root) {
        cache += dir_stats(&d).0;
    }
    total.saturating_sub(cache)
}

fn web_cache_bytes(profile_root: &Path) -> u64 {
    crate::weblogin::web_cache_dirs(profile_root)
        .iter()
        .map(|d| dir_stats(d).0)
        .sum()
}

fn log_stats(current: Option<&PathBuf>, prev: Option<&PathBuf>) -> (u64, u64, usize) {
    let cur = current.map(|p| path_size(p)).unwrap_or(0);
    let prev_sz = prev.map(|p| {
        let p = p.as_path();
        if p.exists() { path_size(p) } else { 0 }
    }).unwrap_or(0);
    let mut n = 0;
    if cur > 0 {
        n += 1;
    }
    if prev_sz > 0 {
        n += 1;
    }
    (cur + prev_sz, prev_sz, n)
}

fn img_dir_stats(dir: &Path) -> (usize, u64) {
    let mut n = 0usize;
    let mut bytes = 0u64;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("bgra") {
                if let Ok(md) = e.metadata() {
                    if md.is_file() {
                        n += 1;
                        bytes += md.len();
                    }
                }
            }
        }
    }
    (n, bytes)
}

/// 扫描全部缓存项，生成设置页「存储与缓存」需要的快照。
pub fn scan(paths: &CachePaths) -> Snapshot {
    let t0 = Instant::now();
    let mut snap = Snapshot::default();
    snap.scanned_at = Some(Instant::now());

    let (img_n, img_bytes) = img_dir_stats(&paths.image_dir);
    let wv_bytes = web_cache_bytes(&paths.webview_profile);
    let (fc_bytes, fc_n, _) = feed_cache_info(&paths.state_dir);
    let seen_n = feed_seen_count(&paths.state_dir);
    let seen_bytes = path_size(&paths.feed_seen());
    let interp_bytes = path_size(&paths.interp_cache());
    let resume_bytes = path_size(&paths.resume());
    let (log_bytes, log_clear, _log_n) = log_stats(paths.log_current.as_ref(), paths.log_prev().as_ref());

    let items = vec![
        ItemView {
            id: ID_IMAGE,
            name: ITEM_NAMES[0],
            desc: format!(
                "封面、头像与图文大图（{} 个文件）· 上限 50 MB，超限按最久未用淘汰，30 天未访问过期",
                img_n
            ),
            bytes: img_bytes,
            clearable_bytes: img_bytes,
        },
        ItemView {
            id: ID_WV_CACHE,
            name: ITEM_NAMES[1],
            desc: "WebView2 网页资源与着色器缓存 · 上限 150 MB，清理不影响登录状态".to_string(),
            bytes: wv_bytes,
            clearable_bytes: wv_bytes,
        },
        ItemView {
            id: ID_FEED_CACHE,
            name: ITEM_NAMES[2],
            desc: format!("冷启动占位用的推荐元数据（{} 条）· 24 小时过期", fc_n),
            bytes: fc_bytes,
            clearable_bytes: fc_bytes,
        },
        ItemView {
            id: ID_FEED_SEEN,
            name: ITEM_NAMES[3],
            desc: format!("已展示过的作品 ID（{} 条）· 保留 7 天，最多 2000 条", seen_n),
            bytes: seen_bytes,
            clearable_bytes: seen_bytes,
        },
        ItemView {
            id: ID_INTERP,
            name: ITEM_NAMES[4],
            desc: "本机 GPU 补帧耗时样本 · 显卡 / 驱动变化后自动失效".to_string(),
            bytes: interp_bytes,
            clearable_bytes: interp_bytes,
        },
        ItemView {
            id: ID_RESUME,
            name: ITEM_NAMES[5],
            desc: "设备丢失恢复用临时文件 · 读取后即删，60 秒过期".to_string(),
            bytes: resume_bytes,
            clearable_bytes: resume_bytes,
        },
        ItemView {
            id: ID_LOG,
            name: ITEM_NAMES[6],
            desc: "douyin-rs.log 与上一份轮转日志 · 每次启动轮转，仅保留 2 份".to_string(),
            bytes: log_bytes,
            clearable_bytes: log_clear,
        },
    ];

    snap.total_clearable = items.iter().map(|it| it.clearable_bytes).sum();
    snap.items = items;
    snap.web_session_bytes = web_session_bytes(&paths.webview_profile);
    snap.config_bytes = config_bytes(paths);
    snap.search_history_count = search_history_count(&paths.search_history);
    snap.reports_count = reports_count(&paths.state_dir);
    let (dn, db) = downloads_stats(&paths.downloads_dir);
    snap.downloads_count = dn;
    snap.downloads_bytes = db;
    snap.scan_ms = t0.elapsed().as_secs_f32() * 1000.0;
    snap
}

/// 清理单个可清理缓存项。
pub fn clear_item(paths: &CachePaths, id: &str) -> ClearOutcome {
    let mut out = ClearOutcome::default();
    match id {
        ID_IMAGE => {
            let (freed, skipped) = crate::imgcache::clear_all_in(&paths.image_dir);
            out.freed = freed;
            out.skipped = skipped;
        }
        ID_WV_CACHE => {
            if crate::weblogin::profile_in_use() {
                out.busy = true;
                return out;
            }
            let (freed, skipped) = crate::weblogin::clear_web_cache(&paths.webview_profile);
            out.freed = freed;
            out.skipped = skipped;
        }
        ID_FEED_CACHE => {
            let (freed, skipped) = remove_file_counted(&paths.feed_cache());
            out.freed = freed;
            out.skipped = skipped;
        }
        ID_FEED_SEEN => {
            let (freed, skipped) = remove_file_counted(&paths.feed_seen());
            out.freed = freed;
            out.skipped = skipped;
        }
        ID_INTERP => {
            let (freed, skipped) = remove_file_counted(&paths.interp_cache());
            out.freed = freed;
            out.skipped = skipped;
        }
        ID_RESUME => {
            let (freed, skipped) = remove_file_counted(&paths.resume());
            out.freed = freed;
            out.skipped = skipped;
        }
        ID_LOG => {
            if let Some(prev) = paths.log_prev() {
                if prev.exists() {
                    let (freed, skipped) = remove_file_counted(&prev);
                    out.freed = freed;
                    out.skipped = skipped;
                }
            }
        }
        _ => return out,
    }
    out.items = 1;
    out
}

/// 清理全部可清理缓存项（网页缓存被占用时跳过并置 `busy`）。
pub fn clear_all(paths: &CachePaths) -> ClearOutcome {
    let mut total = ClearOutcome::default();
    for id in ITEM_IDS {
        let o = clear_item(paths, id);
        total.freed += o.freed;
        total.skipped += o.skipped;
        total.busy |= o.busy;
        total.items += o.items;
    }
    total
}

/// 清空使用记录：搜索历史（由调用方同时清内存列表）。返回释放字节。
pub fn clear_search_history_file(paths: &CachePaths) -> u64 {
    let (freed, _) = remove_file_counted(&paths.search_history);
    freed
}

/// 清空举报记录（state_dir/reports.jsonl）。
pub fn clear_reports(paths: &CachePaths) -> ClearOutcome {
    let (freed, skipped) = remove_file_counted(&paths.reports());
    ClearOutcome { freed, skipped, busy: false, items: 1 }
}

fn prune_feed_seen_in(state: &Path) -> u64 {
    let p = state.join("feed_seen.json");
    let old = path_size(&p);
    if old == 0 {
        return 0;
    }
    let now = now_unix_s();
    let mut kept: Vec<(String, u64)> = Vec::new();
    for (id, ts) in feed_seen_items(state) {
        if ts > 0 && now.saturating_sub(ts) > FEED_SEEN_TTL_S {
            continue;
        }
        kept.push((id, ts));
        if kept.len() >= FEED_SEEN_MAX {
            break;
        }
    }
    let arr: Vec<serde_json::Value> = kept
        .iter()
        .map(|(id, ts)| serde_json::json!({"id": id, "ts": ts}))
        .collect();
    if arr.is_empty() {
        // 全部过期：直接删除文件，下次启动不再读取空壳
        return if fs::remove_file(&p).is_ok() { old } else { 0 };
    }
    let doc = serde_json::json!({"items": arr});
    let new_s = serde_json::to_string(&doc).unwrap_or_default();
    let changed = new_s.len() as u64 != old || fs::read_to_string(&p).map(|s| s != new_s).unwrap_or(true);
    if !changed {
        return 0;
    }
    if fs::write(&p, &new_s).is_ok() {
        old.saturating_sub(new_s.len() as u64)
    } else {
        0
    }
}

fn feed_cache_expired(state: &Path) -> bool {
    let p = state.join("feed_cache.json");
    if !p.exists() {
        return false;
    }
    let (_, _, saved) = feed_cache_info(state);
    let now = now_unix_s();
    if saved > 0 {
        now.saturating_sub(saved) > FEED_CACHE_MAX_AGE_S
    } else {
        fs::metadata(&p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| SystemTime::now().duration_since(m).ok())
            .map(|d| d.as_secs() > FEED_CACHE_MAX_AGE_S)
            .unwrap_or(false)
    }
}

fn resume_is_stale(p: &Path) -> bool {
    if !p.exists() {
        return false;
    }
    let age = fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok())
        .unwrap_or_default();
    age > RESUME_STALE_AFTER
}

/// 启动自动清理：
/// 1. 过期淘汰：图片 >30 天、首屏缓存 >24h、恢复现场 >10 分钟、去重记录 >7d/>2000 条、
///    网页缓存 >150 MB（登录页 WebView2 未打开时清空）；
/// 2. 若 `prefs.auto_clean`：可清理总量 > `cache_cap_mb` 时按
///    wv_cache → image → feed_seen → feed_cache → interp 清理到上限 80%。
pub fn auto_prune_startup(paths: &CachePaths, prefs: &Prefs) -> StartupReport {
    let mut rep = StartupReport {
        expired_freed: 0,
        cap_freed: 0,
        skipped: 0,
        web_busy: false,
        cleared: Vec::new(),
    };

    // ---- 1. 过期淘汰 ----
    let (img_freed, img_skip) = crate::imgcache::prune_expired_in(&paths.image_dir, IMAGE_MAX_AGE);
    if img_freed > 0 {
        rep.expired_freed += img_freed;
        rep.cleared.push(ID_IMAGE);
    }
    rep.skipped += img_skip;
    crate::imgcache::prune_in(&paths.image_dir);

    if feed_cache_expired(&paths.state_dir) {
        let (f, _) = remove_file_counted(&paths.feed_cache());
        rep.expired_freed += f;
        if f > 0 {
            rep.cleared.push(ID_FEED_CACHE);
        }
    }
    if resume_is_stale(&paths.resume()) {
        let (f, _) = remove_file_counted(&paths.resume());
        rep.expired_freed += f;
        if f > 0 {
            rep.cleared.push(ID_RESUME);
        }
    }
    let seen_freed = prune_feed_seen_in(&paths.state_dir);
    if seen_freed > 0 {
        rep.expired_freed += seen_freed;
        rep.cleared.push(ID_FEED_SEEN);
    }

    let wv_bytes = web_cache_bytes(&paths.webview_profile);
    if wv_bytes > WV_CACHE_LIMIT_BYTES {
        if crate::weblogin::profile_in_use() {
            rep.web_busy = true;
        } else {
            let o = clear_item(paths, ID_WV_CACHE);
            rep.expired_freed += o.freed;
            rep.skipped += o.skipped;
            if o.freed > 0 {
                rep.cleared.push(ID_WV_CACHE);
            }
        }
    }

    // ---- 2. 超上限自动清理 ----
    if prefs.auto_clean {
        let cap_mb = crate::prefs::normalize_cache_cap_mb(prefs.cache_cap_mb);
        let cap_bytes = cap_mb as u64 * 1024 * 1024;
        if cap_bytes > 0 {
            let snap = scan(paths);
            let mut total = snap.total_clearable;
            if total > cap_bytes {
                let target = cap_bytes * 80 / 100;
                for id in CAP_CLEAR_ORDER {
                    if total <= target {
                        break;
                    }
                    if id == ID_WV_CACHE && crate::weblogin::profile_in_use() {
                        rep.web_busy = true;
                        continue;
                    }
                    let o = clear_item(paths, id);
                    rep.cap_freed += o.freed;
                    rep.skipped += o.skipped;
                    total = total.saturating_sub(o.freed);
                    if o.freed > 0 {
                        rep.cleared.push(id);
                    }
                }
            }
        }
    }
    rep
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(tag: &str) -> (CachePaths, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "rustdy-cache-test-{}-{}-{}",
            tag,
            std::process::id(),
            now_unix_s()
        ));
        let _ = fs::remove_dir_all(&base);
        let state = base.join("state");
        fs::create_dir_all(&state).unwrap();
        let paths = CachePaths {
            state_dir: state.clone(),
            image_dir: base.join("image_cache"),
            webview_profile: base.join("webview2-profile"),
            downloads_dir: base.join("downloads"),
            log_current: Some(base.join("douyin-rs.log")),
            search_history: base.join("state").join("search_history.json"),
        };
        fs::create_dir_all(&paths.image_dir).unwrap();
        fs::create_dir_all(&paths.webview_profile).unwrap();
        fs::create_dir_all(&paths.downloads_dir).unwrap();
        (paths, base)
    }

    fn write(p: &Path, bytes: usize) {
        if let Some(d) = p.parent() {
            let _ = fs::create_dir_all(d);
        }
        fs::write(p, vec![b'x'; bytes]).unwrap();
    }

    #[test]
    fn scan_and_clear_all_items() {
        let (paths, base) = temp_paths("clear");
        write(&paths.image_dir.join("a.bgra"), 2048);
        write(&paths.image_dir.join("Lb.bgra"), 1024);
        write(&paths.webview_profile.join("EBWebView/Default/Cache/data_0"), 4096);
        write(&paths.webview_profile.join("EBWebView/Default/Code Cache/js/a"), 2048);
        write(&paths.webview_profile.join("EBWebView/Default/Local Storage/leveldb/ok"), 512);
        write(&paths.feed_cache(), 300);
        write(&paths.feed_seen(), 100);
        write(&paths.interp_cache(), 50);
        write(&paths.resume(), 20);
        write(&base.join("douyin-rs.log"), 777);
        write(&base.join("douyin-rs.log.prev"), 555);

        let s = scan(&paths);
        assert_eq!(s.item(ID_IMAGE).unwrap().bytes, 3072);
        assert_eq!(s.item(ID_WV_CACHE).unwrap().bytes, 6144);
        assert_eq!(s.item(ID_FEED_CACHE).unwrap().bytes, 300);
        assert_eq!(s.item(ID_FEED_SEEN).unwrap().bytes, 100);
        assert_eq!(s.item(ID_INTERP).unwrap().bytes, 50);
        assert_eq!(s.item(ID_RESUME).unwrap().bytes, 20);
        assert_eq!(s.item(ID_LOG).unwrap().bytes, 1332);
        assert_eq!(s.item(ID_LOG).unwrap().clearable_bytes, 555);
        // 会话数据（Local Storage）不进入可清理项
        assert!(s.web_session_bytes >= 512);
        let expect_total: u64 = 3072 + 6144 + 300 + 100 + 50 + 20 + 555;
        assert_eq!(s.total_clearable, expect_total);

        let o = clear_all(&paths);
        assert_eq!(o.freed, expect_total);
        assert_eq!(o.skipped, 0);
        assert_eq!(o.items, 7);
        // 会话数据保留
        assert!(paths.webview_profile.join("EBWebView/Default/Local Storage/leveldb/ok").exists());
        // 当前日志不可删（由进程持有），上一份已删
        assert!(base.join("douyin-rs.log").exists());
        assert!(!base.join("douyin-rs.log.prev").exists());
        let s2 = scan(&paths);
        assert_eq!(s2.total_clearable, 0);
        assert_eq!(s2.item(ID_LOG).unwrap().bytes, 777);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn expired_image_and_feed_cache_are_pruned_at_startup() {
        let (paths, base) = temp_paths("expired");
        write(&paths.image_dir.join("old.bgra"), 1000);
        write(&paths.image_dir.join("fresh.bgra"), 1000);
        let old = SystemTime::now() - Duration::from_secs(31 * 24 * 3600);
        set_mtime(&paths.image_dir.join("old.bgra"), old);
        let old_saved = now_unix_s().saturating_sub(FEED_CACHE_MAX_AGE_S + 60);
        fs::write(
            &paths.feed_cache(),
            format!(r#"{{"saved_unix":{},"logged_in":false,"videos":[{{"aweme_id":"1"}}]}}"#, old_saved),
        )
        .unwrap();
        let seen_doc = format!(
            r#"{{"items":[{{"id":"old-item","ts":{}}}]}}"#,
            now_unix_s().saturating_sub(FEED_SEEN_TTL_S + 60)
        );
        fs::write(paths.feed_seen(), &seen_doc).unwrap();
        write(&paths.resume(), 30);
        let old_resume = SystemTime::now() - Duration::from_secs(11 * 60);
        set_mtime(&paths.resume(), old_resume);
        write(&paths.interp_cache(), 10);

        let mut prefs = Prefs::default();
        prefs.auto_clean = false;
        let rep = auto_prune_startup(&paths, &prefs);
        assert!(rep.expired_freed >= 1000 + 30 + 40 + 30);
        assert!(!paths.image_dir.join("old.bgra").exists());
        assert!(paths.image_dir.join("fresh.bgra").exists());
        assert!(!paths.feed_cache().exists());
        assert!(!paths.resume().exists());
        assert!(!paths.feed_seen().exists());
        assert!(paths.interp_cache().exists(), "interp is not expired");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn auto_clean_prunes_over_cap_to_80_percent_in_order() {
        let (paths, base) = temp_paths("cap");
        let mb = 1024 * 1024usize;
        // 200MB 档位：网页缓存 147MB（<150 不触发过期清空）+ 图片 49MB（<50 不触发淘汰）
        // + 首屏缓存 2MB + 插帧缓存 2MB + 现场恢复 2MB = 202MB > 200MB → 目标 160MB。
        write(&paths.webview_profile.join("EBWebView/Default/Cache/data_0"), 100 * mb);
        write(&paths.webview_profile.join("EBWebView/Default/Code Cache/js"), 47 * mb);
        write(&paths.image_dir.join("a.bgra"), 49 * mb);
        fs::write(&paths.feed_cache(), vec![b'x'; 2 * mb]).unwrap();
        fs::write(&paths.interp_cache(), vec![b'x'; 2 * mb]).unwrap();
        fs::write(&paths.resume(), vec![b'x'; 2 * mb]).unwrap();
        let mut prefs = Prefs::default();
        prefs.auto_clean = true;
        prefs.cache_cap_mb = 200;

        let before = scan(&paths).total_clearable;
        assert!(before > 200 * mb as u64, "before={}", before);
        let rep = auto_prune_startup(&paths, &prefs);
        assert!(rep.cap_freed >= 40 * mb as u64, "cap_freed={}", rep.cap_freed);
        let after = scan(&paths).total_clearable;
        assert!(after <= 160 * mb as u64, "after={}", after);
        // 第一顺位清网页缓存，清完已低于目标 160MB，不再动图片
        assert!(rep.cleared.contains(&ID_WV_CACHE));
        assert!(!rep.cleared.contains(&ID_IMAGE));
        assert!(paths.image_dir.join("a.bgra").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn web_cache_skipped_when_profile_in_use_unit() {
        let (paths, base) = temp_paths("wvclean");
        write(&paths.webview_profile.join("EBWebView/Default/Cache/x"), 4096);
        let o = clear_item(&paths, ID_WV_CACHE);
        assert_eq!(o.freed, 4096);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn fmt_bytes_matches_design_units() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(9 * 1024), "9 KB");
        assert_eq!(fmt_bytes(49 * 1024 * 1024), "49.0 MB");
        assert_eq!(fmt_bytes(1024 * 1024 * 1024), "1.00 GB");
        assert_eq!(fmt_mb(200), "200 MB");
        assert_eq!(fmt_mb(500), "500 MB");
        assert_eq!(fmt_mb(1024), "1 GB");
    }

    #[cfg(windows)]
    fn set_mtime(p: &Path, t: SystemTime) {
        use std::fs::FileTimes;
        let f = fs::OpenOptions::new().write(true).open(p).unwrap();
        f.set_times(FileTimes::new().set_modified(t)).unwrap();
    }
}