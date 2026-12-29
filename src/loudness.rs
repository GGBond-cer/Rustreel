//! 保音质音量均衡：ITU-R BS.1770 / EBU R128 测量 + 慢整体增益 + 前瞻真峰值保险限幅 + 哈希 LRU 缓存。
//!
//! 线程模型：
//! - `ebur128` 测量只在 `LoudnessMeter` 内执行，由 `AudioEngine::push`（调用方线程）驱动，从不进入
//!   WASAPI 音频线程；关闭开关时 `push` 与 `LoudnessMeter` 双重检查直接跳过测量。
//! - 音频线程只持有 `LoudnessDsp`（全部缓冲区在初始化时预分配，`process` 内零堆分配、零互斥锁），
//!   通过 `LoudnessAtomics` 读取目标增益/限速参数并回写每秒诊断所需的原子统计量。
//! - 开启/关闭共用同一条固定前瞻延迟线（默认 8 ms），开关只改变同一信号上的乘法增益权重，不做
//!   干/湿错位混音，避免梳状滤波；重置时在输出前预充前瞻帧并丢弃预卷静音，主时钟仍锚定原始首帧 PTS，
//!   不增加呈现延迟。

use ebur128::{EbuR128, Mode};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TARGET_LUFS: f64 = -14.0;
pub const CEILING_DBTP: f64 = -1.0;
/// 内部限幅检测天花板略低于 -1.0 dBTP，留出 4 倍过采样相位估计余量，保证外部复测 <= -1.0 dBTP。
pub const LIMITER_CEILING_DBTP: f64 = -1.05;
pub const LOOKAHEAD_MS: u32 = 8;
pub const LIMITER_ATTACK_MS: f64 = 1.5;
pub const LIMITER_RELEASE_MS: f64 = 100.0;
pub const MAX_LIMITER_GR_DB: f64 = 6.0;
/// 初播峰值余量滑动窗口长度（100 个 100ms 块 = 10 s）：滑窗淘汰旧峰值，不做全程累计最大 TP 永久惩罚。
pub const PEAK_CAP_WINDOW_BLOCKS: usize = 100;
/// 超出限幅本级 6 dB 能力的峰值由平滑整体减量包络承担，恢复速率 3 dB/s（与慢速整体增益同量级，杜绝泵动）。
pub const OVER_GAIN_RELEASE_DB_S: f32 = 3.0;
pub const OVER_GAIN_ATTACK_MS: f64 = 1.2;
pub const MIN_GAIN_DB: f64 = -24.0;
pub const MAX_GAIN_DB: f64 = 12.0;
pub const LIVE_QUIET_ENTER_I_LUFS: f64 = -32.0;
pub const LIVE_QUIET_EXIT_I_LUFS: f64 = -28.0;
pub const LIVE_QUIET_MAX_GAIN_DB: f64 = 24.0;
pub const LIVE_QUIET_PEAK_BUDGET_DB: f64 = 6.0;
pub const LIVE_QUIET_UP_DB_S: f32 = 1.0;
pub const MUTE_SHORT_LUFS: f64 = -50.0;
pub const MIN_WINDOW_BLOCKS: u64 = 4; // 400 ms 起有 Short-term 读数，之前保持初始增益
pub const VOD_UP_DB_S: f32 = 1.0;
pub const VOD_DOWN_DB_S: f32 = 3.0;
pub const LIVE_UP_DB_S: f32 = 0.5;
pub const LIVE_DOWN_DB_S: f32 = 2.0;
pub const TOGGLE_XFADE_S: f32 = 0.080;
pub const START_FADE_S: f32 = 0.060;
pub const MAX_CHUNK_FRAMES: usize = 1024;
pub const CACHE_MAX_ENTRIES: usize = 5000;
pub const CACHE_MIN_COVERAGE: f64 = 0.80;
pub const CACHE_VERSION: u32 = 1;
pub const CACHE_FILE_NAME: &str = "loudness_cache.json";

const DB_TO_LINEAR: f32 = 0.115_129_254_65; // ln(10) / 20
const LN10_OVER_20: f64 = 0.115_129_254_649_702_28;
const TP_PHASES: usize = 4;
const TP_TAPS_PER_PHASE: usize = 32; // 128 抽头 Kaiser 原型，每相 32 抽头，抑制方波/近奈奎斯特分量的插值峰低估
const TP_PROTO_LEN: usize = TP_PHASES * TP_TAPS_PER_PHASE;

#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    (db * DB_TO_LINEAR).exp()
}

#[inline]
pub fn linear_to_db(lin: f64) -> f64 {
    20.0 * lin.max(1e-12).log10()
}

/// 缓存固定增益：min(-14 - I, -1 - TP, +12)，再限制在 [-24, +12] dB 内。
/// `i_lufs` / `tp_dbtp` 都是原始输入（未加增益前）的 Integrated LUFS 与 True Peak (dBTP)。
pub fn compute_fixed_gain_db(i_lufs: f64, tp_dbtp: f64) -> f64 {
    (TARGET_LUFS - i_lufs)
        .min(CEILING_DBTP - tp_dbtp)
        .min(MAX_GAIN_DB)
        .max(MIN_GAIN_DB)
}

fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// SHA-256 截断前 16 字节（32 位小写十六进制）；带用途前缀避免直播/点播/图文音乐 ID 串号。
pub fn hash_track_key(scope: &str, raw_id: &str) -> String {
    let input = format!("{}:{}", scope, raw_id);
    let d = ring::digest::digest(&ring::digest::SHA256, input.as_bytes());
    let mut s = String::with_capacity(32);
    for b in d.as_ref()[..16].iter() {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

fn is_hash_key(k: &str) -> bool {
    k.len() == 32 && k.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackContext {
    /// 缓存键兼会话标识（已哈希，不含明文作品/房间号）。
    pub key: String,
    pub is_live: bool,
    /// 视频时长（µs）；直播或未知时长传 <= 0（未知时长不写入持久固定增益缓存）。
    pub duration_us: i64,
    pub source_channels: u32,
}

impl TrackContext {
    pub fn vod(aweme_id: &str, duration_us: i64, source_channels: u32) -> Self {
        Self {
            key: hash_track_key("vod", aweme_id),
            is_live: false,
            duration_us: duration_us.max(0),
            source_channels: source_channels.max(1),
        }
    }

    pub fn live(room_id: &str, source_channels: u32) -> Self {
        Self {
            key: hash_track_key("live", room_id),
            is_live: true,
            duration_us: 0,
            source_channels: source_channels.max(1),
        }
    }

    pub fn music(music_id: &str, source_channels: u32) -> Self {
        Self {
            key: hash_track_key("music", music_id),
            is_live: false,
            duration_us: 0,
            source_channels: source_channels.max(1),
        }
    }

    pub fn anonymous() -> Self {
        Self {
            key: String::new(),
            is_live: false,
            duration_us: 0,
            source_channels: 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LoudnessStart {
    /// 同一身份保持当前会话与平滑增益（画质切换/重连同曲目）；不同身份重置为新曲目。
    Auto,
    /// 强制开启全新播放会话（重播）：查缓存固定增益或从 0 dB 收敛。
    Fresh,
    /// 音频引擎中途重建：以调用方给定的当前平滑增益起步，重新开始当前段测量。
    ContinueAt(f32),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CacheEntry {
    pub key: String,
    pub integrated_lufs: f64,
    pub true_peak_dbtp: f64,
    pub coverage: f64,
    pub updated_ts: u64,
    pub version: u32,
}

impl CacheEntry {
    pub fn is_valid_for_lookup(&self) -> bool {
        self.version == CACHE_VERSION
            && is_hash_key(&self.key)
            && self.integrated_lufs.is_finite()
            && (-80.0..=20.0).contains(&self.integrated_lufs)
            && self.true_peak_dbtp.is_finite()
            && (-120.0..=30.0).contains(&self.true_peak_dbtp)
            && self.coverage.is_finite()
            && self.coverage >= CACHE_MIN_COVERAGE
            && self.coverage <= 1.000001
    }

    pub fn fixed_gain_db(&self) -> f32 {
        compute_fixed_gain_db(self.integrated_lufs, self.true_peak_dbtp) as f32
    }
}

fn merge_valid_entries(dst: &mut HashMap<String, CacheEntry>, src: Vec<CacheEntry>) {
    for mut e in src {
        if !e.is_valid_for_lookup() {
            continue;
        }
        e.coverage = e.coverage.clamp(CACHE_MIN_COVERAGE, 1.0);
        match dst.get_mut(&e.key) {
            Some(old) if old.updated_ts > e.updated_ts => {}
            Some(old) => *old = e,
            None => {
                dst.insert(e.key.clone(), e);
            }
        }
    }
    trim_map_to_cap(dst);
}

fn trim_map_to_cap(map: &mut HashMap<String, CacheEntry>) {
    while map.len() > CACHE_MAX_ENTRIES {
        let oldest_key = map
            .iter()
            .min_by_key(|(_, e)| e.updated_ts)
            .map(|(k, _)| k.clone());
        match oldest_key {
            Some(k) => {
                map.remove(&k);
            }
            None => break,
        }
    }
}

fn load_map_from_file(path: &Path) -> HashMap<String, CacheEntry> {
    let mut map = HashMap::new();
    if let Ok(bytes) = fs::read(path) {
        if let Ok(list) = serde_json::from_slice::<Vec<CacheEntry>>(&bytes) {
            merge_valid_entries(&mut map, list);
        }
    }
    map
}

fn write_map_to_file(path: &Path, map: &HashMap<String, CacheEntry>) -> std::io::Result<usize> {
    static WRITE_LOCK: Mutex<()> = Mutex::new(());
    let _write_guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut entries: Vec<CacheEntry> = map.values().cloned().collect();
    entries.sort_by(|a, b| b.updated_ts.cmp(&a.updated_ts).then_with(|| a.key.cmp(&b.key)));
    entries.truncate(CACHE_MAX_ENTRIES);
    let json = serde_json::to_string_pretty(&entries)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json.as_bytes())?;
    fs::rename(&tmp, path).or_else(|_| {
        // 某些 Windows 环境下目标文件短暂被占用时回退删除再改名。
        let _ = fs::remove_file(path);
        fs::rename(&tmp, path)
    })?;
    Ok(entries.len())
}

/// 响度固定增益缓存：内存 HashMap 供切换时 O(1) 无盘读取；磁盘读写与 LRU 落盘都在后台线程。
pub struct LoudnessStore {
    dir: Option<PathBuf>,
    map: Arc<Mutex<HashMap<String, CacheEntry>>>,
    save_tx: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
}

impl LoudnessStore {
    pub fn new_in_memory() -> Arc<Self> {
        Arc::new(Self {
            dir: None,
            map: Arc::new(Mutex::new(HashMap::new())),
            save_tx: Mutex::new(None),
        })
    }

    pub fn open_dir(dir: &Path) -> Arc<Self> {
        let map = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        let path_bg = dir.join(CACHE_FILE_NAME);
        let map_bg = map.clone();
        let spawn_res = std::thread::Builder::new()
            .name("loudness-cache".into())
            .spawn(move || {
                let loaded_map = load_map_from_file(&path_bg);
                if let Ok(mut m) = map_bg.lock() {
                    merge_valid_entries(&mut m, loaded_map.into_values().collect());
                }
                while rx.recv().is_ok() {
                    // 300 ms 静默合并窗口：把连续更新合并成一次磁盘快照写入。
                    loop {
                        match rx.recv_timeout(Duration::from_millis(300)) {
                            Ok(()) => continue,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    let snapshot_map = match map_bg.lock() {
                        Ok(mut m) => {
                            trim_map_to_cap(&mut m);
                            m.clone()
                        }
                        Err(_) => return,
                    };
                    let _ = write_map_to_file(&path_bg, &snapshot_map);
                }
            });
        Arc::new(Self {
            dir: Some(dir.to_path_buf()),
            map,
            save_tx: Mutex::new(if spawn_res.is_ok() { Some(tx) } else { None }),
        })
    }

    #[cfg(test)]
    pub(crate) fn reload_from_disk(&self) {
        if let Some(dir) = &self.dir {
            let loaded = load_map_from_file(&dir.join(CACHE_FILE_NAME));
            if let Ok(mut m) = self.map.lock() {
                merge_valid_entries(&mut m, loaded.into_values().collect());
            }
        }
    }

    pub fn len(&self) -> usize {
        self.map.lock().map(|m| m.len()).unwrap_or(0)
    }

    /// O(1) 内存查询固定增益；直播、空键、覆盖率 <80% 或版本不符一律不命中。零磁盘 I/O。
    pub fn lookup_gain(&self, key: &str) -> Option<f32> {
        if key.is_empty() {
            return None;
        }
        let mut m = self.map.lock().ok()?;
        let e = m.get_mut(key)?;
        if !e.is_valid_for_lookup() {
            return None;
        }
        e.updated_ts = now_unix_s();
        Some(e.fixed_gain_db())
    }

    #[cfg(test)]
    pub(crate) fn lookup_entry(&self, key: &str) -> Option<CacheEntry> {
        self.map.lock().ok()?.get(key).cloned().filter(|e| e.is_valid_for_lookup())
    }

    /// 写入有效测量（内部强制校验版本与覆盖率 >=80%，不合格返回 false，不落持久缓存）。
    pub fn put(&self, mut entry: CacheEntry) -> bool {
        self.upsert_with_ts(&mut entry, now_unix_s())
    }

    fn upsert_with_ts(&self, entry: &mut CacheEntry, ts: u64) -> bool {
        entry.version = CACHE_VERSION;
        entry.updated_ts = ts;
        entry.coverage = if entry.coverage.is_finite() {
            entry.coverage.clamp(0.0, 1.0)
        } else {
            0.0
        };
        entry.integrated_lufs = (entry.integrated_lufs * 10_000.0).round() / 10_000.0;
        entry.true_peak_dbtp = (entry.true_peak_dbtp * 10_000.0).round() / 10_000.0;
        if !entry.is_valid_for_lookup() {
            return false;
        }
        if let Ok(mut m) = self.map.lock() {
            m.insert(entry.key.clone(), entry.clone());
            trim_map_to_cap(&mut m);
        } else {
            return false;
        }
        self.request_async_save();
        true
    }

    fn request_async_save(&self) {
        if let Ok(txg) = self.save_tx.lock() {
            if let Some(tx) = txg.as_ref() {
                let _ = tx.try_send(());
            }
        }
    }

    /// 同步落盘（用于退出收尾或测试确定性校验）。后台自动保存仍由工作线程执行。
    pub fn save_now(&self) -> std::io::Result<usize> {
        let Some(dir) = &self.dir else { return Ok(self.len()) };
        let map = self.map.lock().map(|m| m.clone()).unwrap_or_default();
        write_map_to_file(&dir.join(CACHE_FILE_NAME), &map)
    }

    #[cfg(test)]
    pub(crate) fn insert_raw_for_test(&self, entry: CacheEntry, ts: u64) -> bool {
        // 保留调用方给的原始 version/coverage（用于模拟磁盘上旧版本或坏条目，检验读取侧校验）。
        let mut e = entry;
        e.updated_ts = ts;
        if let Ok(mut m) = self.map.lock() {
            m.insert(e.key.clone(), e);
            trim_map_to_cap(&mut m);
            true
        } else {
            false
        }
    }
}

static GLOBAL_STORE: OnceLock<Arc<LoudnessStore>> = OnceLock::new();
static FALLBACK_STORE: OnceLock<Arc<LoudnessStore>> = OnceLock::new();

pub fn init_global_store(dir: &Path) {
    let _ = GLOBAL_STORE.set(LoudnessStore::open_dir(dir));
}

pub fn global_store() -> Arc<LoudnessStore> {
    if let Some(s) = GLOBAL_STORE.get() {
        return s.clone();
    }
    FALLBACK_STORE
        .get_or_init(|| LoudnessStore::new_in_memory())
        .clone()
}

pub fn flush_global_store() {
    if let Some(s) = GLOBAL_STORE.get() {
        let _ = s.save_now();
    }
}

/// 音频线程与测量线程共享的全部参数/统计原子量；音频线程访问它们零互斥锁。
pub struct LoudnessAtomics {
    goal_gain_db: AtomicU32,
    init_gain_db: AtomicU32,
    init_seq: AtomicU32,
    rate_up_db_s: AtomicU32,
    rate_down_db_s: AtomicU32,
    applied_gain_db: AtomicU32,
    max_gr_db: AtomicU32,
    lim_events: AtomicU64,
    max_gr_session_db: AtomicU32,
    gr_area_scaled: AtomicU64,
}

impl LoudnessAtomics {
    pub fn new() -> Self {
        Self {
            goal_gain_db: AtomicU32::new(0.0f32.to_bits()),
            init_gain_db: AtomicU32::new(0.0f32.to_bits()),
            init_seq: AtomicU32::new(1),
            rate_up_db_s: AtomicU32::new(VOD_UP_DB_S.to_bits()),
            rate_down_db_s: AtomicU32::new(VOD_DOWN_DB_S.to_bits()),
            applied_gain_db: AtomicU32::new(0.0f32.to_bits()),
            max_gr_db: AtomicU32::new(0.0f32.to_bits()),
            lim_events: AtomicU64::new(0),
            max_gr_session_db: AtomicU32::new(0.0f32.to_bits()),
            gr_area_scaled: AtomicU64::new(0),
        }
    }

    pub fn set_goal(&self, db: f32) {
        self.goal_gain_db.store(db.to_bits(), Ordering::Relaxed);
    }

    pub fn goal_db(&self) -> f32 {
        f32::from_bits(self.goal_gain_db.load(Ordering::Relaxed))
    }

    pub fn set_rates(&self, up: f32, down: f32) {
        self.rate_up_db_s.store(up.to_bits(), Ordering::Relaxed);
        self.rate_down_db_s.store(down.to_bits(), Ordering::Relaxed);
    }

    pub fn publish_init(&self, gain_db: f32) {
        // 新作品 / 重播 / 开启开关：限幅统计随新曲目归零，保证日志触发次数对应该曲目。
        self.max_gr_db.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.max_gr_session_db.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.gr_area_scaled.store(0, Ordering::Relaxed);
        self.lim_events.store(0, Ordering::Relaxed);
        self.init_gain_db.store(gain_db.to_bits(), Ordering::Release);
        self.init_seq.fetch_add(1, Ordering::Release);
    }

    pub fn record_dsp(&self, gain_db: f32, gr_db: f32, events: u64, gr_area_db_ms: f32) {
        self.applied_gain_db.store(gain_db.to_bits(), Ordering::Relaxed);
        if gr_db > 0.0 {
            for atom in [&self.max_gr_db, &self.max_gr_session_db] {
                let mut cur = atom.load(Ordering::Relaxed);
                while gr_db > f32::from_bits(cur) {
                    match atom.compare_exchange_weak(
                        cur,
                        gr_db.to_bits(),
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break,
                        Err(v) => cur = v,
                    }
                }
            }
        }
        if gr_area_db_ms > 0.0 {
            // 以 0.01 dB·ms 为最小刻度累加，读取时换算为 dB·s。
            let scaled = (gr_area_db_ms * 100.0).round() as u64;
            self.gr_area_scaled.fetch_add(scaled, Ordering::Relaxed);
        }
        if events > 0 {
            self.lim_events.fetch_add(events, Ordering::Relaxed);
        }
    }

    /// 读取并清零最近一秒窗口的最大 GR（供每秒诊断日志使用，正常段持续为 0.00）。
    pub fn take_window_gr_db(&self) -> f32 {
        f32::from_bits(self.max_gr_db.swap(0.0f32.to_bits(), Ordering::Relaxed))
    }

    /// 当前曲目累计限幅统计：(触发次数, 曲内最大总衰减 dB, 累计衰减量 dB·s)。
    pub fn limiter_totals(&self) -> (u64, f32, f32) {
        let n = self.lim_events.load(Ordering::Relaxed);
        let max_gr = f32::from_bits(self.max_gr_session_db.load(Ordering::Relaxed));
        let area_s = self.gr_area_scaled.load(Ordering::Relaxed) as f32 / 100_000.0;
        (n, max_gr, area_s)
    }

    pub fn applied_gain_db(&self) -> f32 {
        f32::from_bits(self.applied_gain_db.load(Ordering::Relaxed))
    }

    /// 音频线程读取 `(init_seq, init_gain_db)`：序号变化时把初值装载进本地平滑增益，
    /// 同一次会话内的普通音频块无需重装，保证 seek 延续增益不被拉回 0 dB。
    pub fn init_snapshot(&self) -> (u32, f32) {
        let seq = self.init_seq.load(Ordering::Acquire);
        let g = f32::from_bits(self.init_gain_db.load(Ordering::Relaxed));
        (seq, g)
    }

    pub fn rates(&self) -> (f32, f32) {
        (
            f32::from_bits(self.rate_up_db_s.load(Ordering::Relaxed)),
            f32::from_bits(self.rate_down_db_s.load(Ordering::Relaxed)),
        )
    }
}

pub struct LoudnessMeter {
    sr: u32,
    samples_100: usize,
    ebu: EbuR128,
    /// 测量器声道数：源为单声道（解码后 dual-mono 复制为 L=R）时为 1，避免 L+R 求和引入 +3.01 LU 系统偏差。
    ebu_channels: u32,
    /// 固定容量 100 ms 累积缓冲（交织立体声或单声道）；只在凑满整 100 ms 时喂给 ebur128，预分配不扩容。
    block_buf: Vec<f32>,
    store: Arc<LoudnessStore>,
    enabled_flag: bool,
    ctx: TrackContext,
    initialized: bool,
    blocks_fed: u64,
    measured_s: f64,
    last_pts_end_us: Option<i64>,
    speed_nonunity: bool,
    fixed_gain_db: Option<f32>,
    goal_gain_db: f32,
    cache_hit: bool,
    live_quiet_boost: bool,
    i_lufs: f64,
    s_lufs: f64,
    tp_db: f64,
    /// 最近 100 个 100ms 块的块内真峰值（线性值，定长环形数组，零扩容分配）。
    peak_blocks: [f32; PEAK_CAP_WINDOW_BLOCKS],
    peak_block_pos: usize,
    peak_block_count: usize,
    /// 临时测量值（含覆盖率 <80% 的情形）：仅保存在当前会话内存，不写盘也不供下次命中。
    temp_entry: Option<CacheEntry>,
    persisted_cov: f64,
}

impl LoudnessMeter {
    pub fn new(sr: u32, store: Arc<LoudnessStore>) -> Self {
        let mode = Mode::I | Mode::S | Mode::TRUE_PEAK;
        let ebu = EbuR128::new(2, sr, mode).expect("ebur128 2ch init");
        let samples_100 = ((sr as usize) + 5) / 10;
        Self {
            sr,
            samples_100,
            ebu,
            ebu_channels: 2,
            block_buf: Vec::with_capacity(samples_100 * 2),
            store,
            enabled_flag: false,
            ctx: TrackContext::anonymous(),
            initialized: false,
            blocks_fed: 0,
            measured_s: 0.0,
            last_pts_end_us: None,
            speed_nonunity: false,
            fixed_gain_db: None,
            goal_gain_db: 0.0,
            cache_hit: false,
            live_quiet_boost: false,
            i_lufs: f64::NEG_INFINITY,
            s_lufs: f64::NEG_INFINITY,
            tp_db: 0.0,
            peak_blocks: [0.0; PEAK_CAP_WINDOW_BLOCKS],
            peak_block_pos: 0,
            peak_block_count: 0,
            temp_entry: None,
            persisted_cov: -1.0,
        }
    }

    fn ebu_channels_for(source_channels: u32) -> u32 {
        if source_channels == 1 { 1 } else { 2 }
    }

    fn read_tp_db(&self) -> f64 {
        let tpl = self.ebu.true_peak(0).unwrap_or(0.0);
        let tp = if self.ebu_channels == 1 {
            tpl
        } else {
            tpl.max(self.ebu.true_peak(1).unwrap_or(0.0))
        };
        linear_to_db(tp)
    }

    /// 只在非音频输出线程的 configure 中调用：源声道数变化时按新声道数重建 ebur128（滤波系数不变，权重变）。
    fn ensure_ebu_channels(&mut self) {
        let want = Self::ebu_channels_for(self.ctx.source_channels);
        if self.ebu_channels != want {
            let mode = Mode::I | Mode::S | Mode::TRUE_PEAK;
            self.ebu = EbuR128::new(want, self.sr, mode).expect("ebur128 channel reconfig");
            self.ebu_channels = want;
            self.block_buf.clear();
        }
    }

    fn reset_estimator_data(&mut self) {
        self.ebu.reset();
        self.block_buf.clear();
        self.blocks_fed = 0;
        self.measured_s = 0.0;
        self.last_pts_end_us = None;
        self.speed_nonunity = false;
        self.i_lufs = f64::NEG_INFINITY;
        self.s_lufs = f64::NEG_INFINITY;
        self.tp_db = 0.0;
        self.peak_blocks = [0.0; PEAK_CAP_WINDOW_BLOCKS];
        self.peak_block_pos = 0;
        self.peak_block_count = 0;
        self.temp_entry = None;
        self.persisted_cov = -1.0;
        self.live_quiet_boost = false;
    }

    fn set_rates_for_ctx(&self, at: &LoudnessAtomics) {
        if self.ctx.is_live {
            let up = if self.live_quiet_boost { LIVE_QUIET_UP_DB_S } else { LIVE_UP_DB_S };
            at.set_rates(up, LIVE_DOWN_DB_S);
        } else {
            at.set_rates(VOD_UP_DB_S, VOD_DOWN_DB_S);
        }
    }

    pub fn set_enabled(&mut self, on: bool, at: &LoudnessAtomics) {
        self.enabled_flag = on;
        if on {
            self.reset_estimator_data();
            self.set_rates_for_ctx(at);
            let fixed = if self.ctx.is_live {
                None
            } else {
                self.store.lookup_gain(&self.ctx.key)
            };
            self.fixed_gain_db = fixed;
            self.cache_hit = fixed.is_some();
            self.goal_gain_db = fixed.unwrap_or(0.0);
            at.set_goal(self.goal_gain_db);
            at.publish_init(self.goal_gain_db);
        }
    }

    pub fn configure(&mut self, ctx: TrackContext, start: LoudnessStart, at: &LoudnessAtomics) {
        let want_ch = Self::ebu_channels_for(ctx.source_channels);
        let same_track = self.initialized
            && ctx.key == self.ctx.key
            && ctx.is_live == self.ctx.is_live
            && want_ch == self.ebu_channels;
        if start == LoudnessStart::Auto && same_track {
            // 同一视频/直播间的画质切换或断线重连：只刷新时长与声道元数据，保留整体增益和累计估计。
            self.ctx = ctx;
            self.set_rates_for_ctx(at);
            return;
        }
        self.ctx = ctx;
        self.initialized = true;
        self.ensure_ebu_channels();
        self.reset_estimator_data();
        self.set_rates_for_ctx(at);
        match start {
            LoudnessStart::ContinueAt(g) => {
                self.fixed_gain_db = None;
                self.cache_hit = false;
                let max_g = if self.ctx.is_live { LIVE_QUIET_MAX_GAIN_DB } else { MAX_GAIN_DB };
                self.goal_gain_db = (g as f64).clamp(MIN_GAIN_DB, max_g) as f32;
            }
            _ => {
                let fixed = if self.ctx.is_live {
                    None
                } else {
                    self.store.lookup_gain(&self.ctx.key)
                };
                self.fixed_gain_db = fixed;
                self.cache_hit = fixed.is_some();
                self.goal_gain_db = fixed.unwrap_or(0.0);
            }
        }
        at.set_goal(self.goal_gain_db);
        at.publish_init(self.goal_gain_db);
    }

    /// seek：清空响度累积使新段独立成连续区间（避免跨跳点拼接污染 Integrated），
    /// 但保留当前平滑目标增益，配合播放端 50 ms 淡入避免爆音与忽大忽小。
    pub fn on_seek(&mut self) {
        self.reset_estimator_data();
    }

    pub fn push_pcm(&mut self, samples: &[f32], first_pts_us: i64, speed: f32, at: &LoudnessAtomics) {
        if !self.enabled_flag {
            return;
        }
        let frames = samples.len() / 2;
        if frames == 0 {
            return;
        }
        if let Some(prev_end) = self.last_pts_end_us {
            let delta = first_pts_us.saturating_sub(prev_end);
            // 倍速下 first_pts_us 是变速前媒体 PTS，单块间隔可大于输出 PCM 帧数，不按普通差值误判跳变。
            let nonunity = (speed - 1.0).abs() > 0.01;
            if delta > 500_000 || (!nonunity && delta < -500_000) {
                // PTS 跳变（未显式走 seek 的调用方兜底）：开启新的连续测量段。
                self.reset_estimator_data();
            }
        }
        if (speed - 1.0).abs() > 0.01 {
            // 倍速下 WSOLA 后的短时窗积分不代表原速整曲响度，只作临时值，不写持久缓存。
            self.speed_nonunity = true;
        }
        self.last_pts_end_us = Some(
            first_pts_us.saturating_add((frames as i64 * 1_000_000) / self.sr.max(1) as i64),
        );

        let mut offset = 0usize;
        let ch_u = self.ebu_channels as usize;
        while offset < frames {
            let cur_f = self.block_buf.len() / ch_u;
            let take_f = (self.samples_100 - cur_f).min(frames - offset);
            if ch_u == 1 {
                // 单声道源在引擎里 dual-mono 播放（L=R），测量只取 L 单通道使 BS.1770 读数对应实际每声道响度。
                for k in 0..take_f {
                    self.block_buf.push(samples[(offset + k) * 2]);
                }
            } else {
                let s0 = offset * 2;
                let s1 = (offset + take_f) * 2;
                self.block_buf.extend_from_slice(&samples[s0..s1]);
            }
            offset += take_f;
            if self.block_buf.len() == self.samples_100 * ch_u {
                let _ = self.ebu.add_frames_f32(&self.block_buf);
                // prev_true_peak 在每次 add_frames 前重置，给出本 100ms 块精确真峰值（含 FIR 插值与采样峰值较大者）。
                let mut blk_tp = self.ebu.prev_true_peak(0).unwrap_or(0.0);
                if ch_u == 2 {
                    blk_tp = blk_tp.max(self.ebu.prev_true_peak(1).unwrap_or(0.0));
                }
                self.peak_blocks[self.peak_block_pos] = blk_tp as f32;
                self.peak_block_pos = (self.peak_block_pos + 1) % PEAK_CAP_WINDOW_BLOCKS;
                self.peak_block_count = (self.peak_block_count + 1).min(PEAK_CAP_WINDOW_BLOCKS);
                self.block_buf.clear();
                self.blocks_fed += 1;
                self.measured_s += self.samples_100 as f64 / self.sr as f64;
                self.update_loudness(at);
            }
        }
        at.set_goal(self.goal_gain_db);
        self.maybe_persist(false);
    }

    fn update_loudness(&mut self, at: &LoudnessAtomics) {
        if self.blocks_fed >= MIN_WINDOW_BLOCKS {
            // ebur128 窗口缓冲从开头顺序写满；按已写入的整 100 ms 块数读取对应长度窗口，
            // 避免把窗口尾部的预分配零样本算进 3 秒分母导致起播响度偏低。
            // 当 blocks_fed >= 30 时窗口为 3000 ms，与 loudness_shortterm() 完全一致。
            let w_ms = (self.blocks_fed.min(30) * 100) as u32;
            self.s_lufs = self.ebu.loudness_window(w_ms).unwrap_or(f64::NEG_INFINITY);
            self.i_lufs = self.ebu.loudness_global().unwrap_or(f64::NEG_INFINITY);
        } else {
            self.s_lufs = f64::NEG_INFINITY;
            self.i_lufs = f64::NEG_INFINITY;
        }
        self.tp_db = self.read_tp_db();

        if self.ctx.is_live
            && self.blocks_fed >= MIN_WINDOW_BLOCKS
            && self.i_lufs.is_finite()
            && self.i_lufs > -70.0
        {
            let was = self.live_quiet_boost;
            if !was && self.i_lufs < LIVE_QUIET_ENTER_I_LUFS {
                self.live_quiet_boost = true;
            } else if was && self.i_lufs > LIVE_QUIET_EXIT_I_LUFS {
                self.live_quiet_boost = false;
            }
            if self.live_quiet_boost != was {
                self.set_rates_for_ctx(at);
            }
        }

        // 缓存固定增益模式：整条播放保持固定目标不变；ebur128 继续跑只为诊断与刷新缓存。
        if self.fixed_gain_db.is_some() {
            return;
        }
        if self.blocks_fed < MIN_WINDOW_BLOCKS {
            return;
        }
        // Short-term < -50 LUFS（或无效）：冻结增益，不把安静底噪推高。
        if !self.s_lufs.is_finite() || self.s_lufs < MUTE_SHORT_LUFS {
            return;
        }
        let l_est = if self.ctx.is_live {
            // 直播永远只看 Short-term，不看 Integrated，防止长直播间整体增益漂移。
            self.s_lufs
        } else if self.blocks_fed >= 30 && self.i_lufs.is_finite() && self.i_lufs > -80.0 {
            // 前 3 秒用 Short-term；3 秒后 Integrated 权重随已播时长从 0 增至 0.85，保留 15% S 辅助。
            let w_i = ((self.measured_s - 3.0) / 15.0).clamp(0.0, 0.85);
            (1.0 - w_i) * self.s_lufs + w_i * self.i_lufs
        } else {
            self.s_lufs
        };
        let live_quiet = self.ctx.is_live && self.live_quiet_boost;
        let mut g = TARGET_LUFS - l_est;
        // 最近 10s 滑窗峰值余量约束（点播/直播初播共用）：当素材峰值不允许更高整体增益时，
        // 让慢速整体增益按限速（升 1/0.5 dB/s、降 3/2 dB/s）下调承担，而不是让限幅器持续硬压峰值。
        // 与“全程累计最大 TP”不同，滑窗会淘汰超过 10 s 的旧峰值，单次早段爆炸不会永久压低后续几小时人声增益。
        if self.peak_block_count > 0 {
            let mut pk_lin = 0.0f32;
            for &p in self.peak_blocks.iter().take(self.peak_block_count) {
                if p > pk_lin {
                    pk_lin = p;
                }
            }
            let recent_tp_db = linear_to_db(pk_lin as f64);
            if recent_tp_db.is_finite() {
                let budget = if live_quiet { LIVE_QUIET_PEAK_BUDGET_DB } else { 0.0 };
                g = g.min(CEILING_DBTP - recent_tp_db + budget);
            }
        }
        let max_g = if live_quiet { LIVE_QUIET_MAX_GAIN_DB } else { MAX_GAIN_DB };
        self.goal_gain_db = g.clamp(MIN_GAIN_DB, max_g) as f32;
    }

    pub fn coverage(&self) -> f64 {
        let ch_u = self.ebu_channels as usize;
        if self.ctx.duration_us <= 0 || self.ctx.is_live {
            return 0.0;
        }
        let partial_real_s = (self.block_buf.len() / ch_u) as f64 / self.sr as f64;
        (((self.measured_s + partial_real_s) * 1e6) / self.ctx.duration_us as f64).clamp(0.0, 1.0)
    }

    fn maybe_persist(&mut self, force_eof: bool) {
        if self.ctx.is_live || self.ctx.duration_us <= 0 || self.ctx.key.is_empty() {
            return;
        }
        let cov = self.coverage();
        if self.blocks_fed >= MIN_WINDOW_BLOCKS && self.i_lufs.is_finite() && self.tp_db.is_finite() {
            self.temp_entry = Some(CacheEntry {
                key: self.ctx.key.clone(),
                integrated_lufs: self.i_lufs,
                true_peak_dbtp: self.tp_db,
                coverage: cov,
                updated_ts: now_unix_s(),
                version: CACHE_VERSION,
            });
        }
        if self.speed_nonunity || cov < CACHE_MIN_COVERAGE {
            return;
        }
        if !(self.persisted_cov < 0.0
            || (force_eof && cov > self.persisted_cov + 0.005)
            || (!force_eof && cov - self.persisted_cov >= 0.15))
        {
            return;
        }
        if let Some(e) = self.temp_entry.clone() {
            let mut entry = e;
            entry.coverage = cov;
            if self.store.put(entry) {
                self.persisted_cov = cov;
            }
        }
    }

    /// 播放自然结束时结算：不把不足 100 ms 的尾巴补零喂进 ebur128，只把真实尾帧计入覆盖率。
    pub fn finish(&mut self, at: &LoudnessAtomics) {
        if !self.enabled_flag {
            return;
        }
        self.update_loudness(at);
        self.maybe_persist(true);
        at.set_goal(self.goal_gain_db);
    }

    pub fn snapshot(&self, enabled: bool, gain_db: f32, gr_db: f32, at: &LoudnessAtomics) -> LoudnessSnapshot {
        let mode = if !enabled {
            "off"
        } else if self.ctx.is_live {
            "live"
        } else if self.fixed_gain_db.is_some() {
            "vod_fixed"
        } else {
            "vod"
        };
        let (lim_events_total, gr_max_total_db, gr_sum_db_s) = at.limiter_totals();
        LoudnessSnapshot {
            mode,
            i_lufs: self.i_lufs,
            s_lufs: self.s_lufs,
            gain_db,
            gr_db,
            gr_max_total_db,
            gr_sum_db_s,
            lim_events_total,
            tp_in_dbtp: self.tp_db,
            coverage: self.coverage(),
            cache_hit: self.cache_hit,
            live_quiet_boost: self.live_quiet_boost,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LoudnessSnapshot {
    pub mode: &'static str,
    pub i_lufs: f64,
    pub s_lufs: f64,
    pub gain_db: f32,
    pub gr_db: f32,
    pub gr_max_total_db: f32,
    pub gr_sum_db_s: f32,
    pub lim_events_total: u64,
    pub tp_in_dbtp: f64,
    pub coverage: f64,
    pub cache_hit: bool,
    pub live_quiet_boost: bool,
}

impl LoudnessSnapshot {
    pub fn log_line(&self) -> String {
        format!(
            "[loudness] mode={} I={:.2} S={:.2} gain={:.2} GR={:.2} GR_max={:.2} GR_sum={:.2} lim_n={} tp_in={:.2} cov={:.3} fixed={}{}",
            self.mode,
            self.i_lufs,
            self.s_lufs,
            self.gain_db,
            self.gr_db,
            self.gr_max_total_db,
            self.gr_sum_db_s,
            self.lim_events_total,
            self.tp_in_dbtp,
            self.coverage,
            if self.cache_hit { 1 } else { 0 },
            if self.live_quiet_boost { " quiet=1" } else { "" }
        )
    }
}

fn bessel_i0(x: f64) -> f64 {
    // 幂级数展开 I0(x) = sum_k (x^2/4)^k / (k!)^2，20 项即达 f64 精度
    let y = x * x / 4.0;
    let mut sum = 1.0f64;
    let mut term = 1.0f64;
    for k in 1..=24 {
        term *= y / (k as f64 * k as f64);
        sum += term;
        if term.abs() < 1e-16 * sum {
            break;
        }
    }
    sum
}

/// ITU-R BS.1770 结构的 4 倍过采样真峰值检测器（128 抽头 Kaiser 窗 sinc，各相位直流增益归一）。
pub struct TruePeak4x {
    proto: [f32; TP_PROTO_LEN],
    hist_l: [f32; TP_TAPS_PER_PHASE],
    hist_r: [f32; TP_TAPS_PER_PHASE],
    pos: usize,
}

impl TruePeak4x {
    pub fn new() -> Self {
        let mut proto = [0.0f32; TP_PROTO_LEN];
        let beta = 8.0f64;
        let i0_beta = bessel_i0(beta);
        let center = (TP_PROTO_LEN as f64 - 1.0) / 2.0;
        for j in 0..TP_PROTO_LEN {
            let u = (j as f64 - center) / 4.0;
            let sinc = if u.abs() < 1e-12 {
                1.0
            } else {
                (std::f64::consts::PI * u).sin() / (std::f64::consts::PI * u)
            };
            let t = j as f64 / (TP_PROTO_LEN as f64 - 1.0);
            let arg = beta * (1.0 - (2.0 * t - 1.0).powi(2)).max(0.0).sqrt();
            let win = bessel_i0(arg) / i0_beta;
            proto[j] = (sinc * win) as f32;
        }
        // 每相列和归一化为 1，保证直流信号严格无偏移、无相间直流纹波。
        for p in 0..TP_PHASES {
            let mut sum = 0.0f64;
            for k in 0..TP_TAPS_PER_PHASE {
                sum += proto[4 * k + p] as f64;
            }
            if sum.abs() > 1e-12 {
                for k in 0..TP_TAPS_PER_PHASE {
                    proto[4 * k + p] = (proto[4 * k + p] as f64 / sum) as f32;
                }
            }
        }
        Self {
            proto,
            hist_l: [0.0; TP_TAPS_PER_PHASE],
            hist_r: [0.0; TP_TAPS_PER_PHASE],
            pos: 0,
        }
    }

    pub fn reset(&mut self) {
        self.hist_l = [0.0; TP_TAPS_PER_PHASE];
        self.hist_r = [0.0; TP_TAPS_PER_PHASE];
        self.pos = 0;
    }

    /// 用延迟线尾部若干帧重置历史窗口（旁路切回正常限幅时接续 FIR 历史）。
    pub fn seed_tail(&mut self, stereo_tail: &[f32]) {
        self.reset();
        let start = stereo_tail.len().saturating_sub(TP_TAPS_PER_PHASE * 2);
        for pair in stereo_tail[start..].chunks_exact(2) {
            self.hist_l[self.pos] = pair[0];
            self.hist_r[self.pos] = pair[1];
            self.pos = (self.pos + 1) % TP_TAPS_PER_PHASE;
        }
    }

    #[inline]
    pub fn push(&mut self, l: f32, r: f32) -> f32 {
        self.hist_l[self.pos] = l;
        self.hist_r[self.pos] = r;
        let mut max_p = l.abs().max(r.abs());
        for p in 0..TP_PHASES {
            let mut yl = 0.0f32;
            let mut yr = 0.0f32;
            for k in 0..TP_TAPS_PER_PHASE {
                let idx = (self.pos + TP_TAPS_PER_PHASE - k) % TP_TAPS_PER_PHASE;
                let c = self.proto[4 * k + p];
                yl += c * self.hist_l[idx];
                yr += c * self.hist_r[idx];
            }
            let m = yl.abs().max(yr.abs());
            if m > max_p {
                max_p = m;
            }
        }
        self.pos = (self.pos + 1) % TP_TAPS_PER_PHASE;
        max_p
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LoudnessParams {
    pub enabled: bool,
    pub goal_gain_db: f32,
    pub rate_up_db_s: f32,
    pub rate_down_db_s: f32,
    pub vol: f32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DspChunkStats {
    pub gain_db: f32,
    pub max_gr_db: f32,
    pub max_stage_gr_db: f32,
    pub events: u64,
    /// 本块总保险衰减量的时间积分（单位 dB·ms，含限幅级与超限平滑整体减量包络）。
    pub gr_area_db_ms: f32,
}

impl DspChunkStats {
    fn merge(&mut self, other: &DspChunkStats) {
        self.gain_db = other.gain_db;
        self.max_gr_db = self.max_gr_db.max(other.max_gr_db);
        self.max_stage_gr_db = self.max_stage_gr_db.max(other.max_stage_gr_db);
        self.events += other.events;
        self.gr_area_db_ms += other.gr_area_db_ms;
    }
}

/// 音频线程本地的增益平滑 + 真峰值前瞻保险限幅器 + 固定延迟线。
/// 所有内存在 `new` 一次分配，`process` 内零分配；CPU 侧开销为纯标量/固定数组运算。
pub struct LoudnessDsp {
    sr: u32,
    lookahead: usize,
    samples: Vec<f32>,
    tp_in: Vec<f32>,
    win_tp: Vec<f32>,
    deque: Vec<u32>,
    detector: TruePeak4x,
    bypassed_last: bool,
    gain_db: f32,
    mix_on: f32,
    lim_gain: f32,
    over_gain: f32,
    lim_active: bool,
    fade_total: f32,
    fade_left: f32,
    att_alpha: f32,
    over_att_alpha: f32,
    rel_alpha: f32,
    over_rel_mult: f32,
    lim_min_lin: f32,
    ceil_lin: f32,
}

impl LoudnessDsp {
    pub fn new(sr: u32) -> Self {
        let sr = sr.max(8000);
        let lookahead = ((sr as usize * LOOKAHEAD_MS as usize) + 500) / 1000;
        let lookahead = lookahead.clamp((sr as usize * 5 / 1000).max(16), sr as usize / 100 * 1);
        let cap = lookahead + MAX_CHUNK_FRAMES;
        let alpha = |tau_ms: f64| (1.0 - (-1.0 / (tau_ms / 1000.0 * sr as f64)).exp()) as f32;
        let over_rel_mult = ((OVER_GAIN_RELEASE_DB_S as f64 * LN10_OVER_20) / sr as f64).exp() as f32;
        Self {
            sr,
            lookahead,
            samples: vec![0.0; cap * 2],
            tp_in: vec![0.0; cap],
            win_tp: vec![0.0; MAX_CHUNK_FRAMES],
            deque: vec![0u32; cap + 8],
            detector: TruePeak4x::new(),
            bypassed_last: true,
            gain_db: 0.0,
            mix_on: 0.0,
            lim_gain: 1.0,
            over_gain: 1.0,
            lim_active: false,
            fade_total: sr as f32 * START_FADE_S,
            fade_left: sr as f32 * START_FADE_S,
            att_alpha: alpha(LIMITER_ATTACK_MS),
            over_att_alpha: alpha(OVER_GAIN_ATTACK_MS),
            rel_alpha: alpha(LIMITER_RELEASE_MS),
            over_rel_mult,
            lim_min_lin: db_to_linear((-MAX_LIMITER_GR_DB) as f32),
            ceil_lin: (LIMITER_CEILING_DBTP * LN10_OVER_20).exp() as f32,
        }
    }

    pub fn lookahead_frames(&self) -> usize {
        self.lookahead
    }

    #[cfg(test)]
    pub(crate) fn current_gain_db(&self) -> f32 {
        self.gain_db
    }

    #[cfg(test)]
    pub(crate) fn limiter_gr_linear_to_db(&self) -> f32 {
        -20.0 * self.lim_gain.max(1e-6).log10()
    }

    pub fn set_gain_db(&mut self, g: f32) {
        self.gain_db = g.clamp(MIN_GAIN_DB as f32, LIVE_QUIET_MAX_GAIN_DB as f32);
    }

    /// 清空固定前瞻延迟线并回到预卷零状态；下次 `process` 的前 D 帧输出为预卷静音（由调用方预充丢弃）。
    pub fn delay_reset(&mut self, norm_on: bool) {
        self.samples.fill(0.0);
        self.tp_in.fill(0.0);
        self.detector.reset();
        self.bypassed_last = !norm_on;
        self.mix_on = if norm_on { 1.0 } else { 0.0 };
        self.lim_gain = 1.0;
        self.over_gain = 1.0;
        self.lim_active = false;
        self.fade_left = if norm_on { self.fade_total } else { 0.0 };
    }

    pub fn process(
        &mut self,
        input: &[f32],
        out: &mut [f32],
        p: &LoudnessParams,
        stats: &mut DspChunkStats,
    ) {
        debug_assert_eq!(input.len(), out.len());
        debug_assert_eq!(input.len() % 2, 0);
        *stats = DspChunkStats {
            gain_db: p.goal_gain_db,
            max_gr_db: 0.0,
            max_stage_gr_db: 0.0,
            events: 0,
            gr_area_db_ms: 0.0,
        };
        for (ic, oc) in input
            .chunks(MAX_CHUNK_FRAMES * 2)
            .zip(out.chunks_mut(MAX_CHUNK_FRAMES * 2))
        {
            let mut st = DspChunkStats::default();
            self.process_chunk(ic, oc, p, &mut st);
            stats.merge(&st);
        }
    }

    fn process_chunk(
        &mut self,
        input: &[f32],
        out: &mut [f32],
        p: &LoudnessParams,
        stats: &mut DspChunkStats,
    ) {
        let n = input.len() / 2;
        if n == 0 {
            return;
        }
        let d = self.lookahead;
        let vol = p.vol.max(0.0);

        // 关闭稳定后的零开销旁路：不跑 ebur128、不跑 4x 真峰值 FIR、不跑限幅器，仅做 D 帧纯内存延迟与用户音量。
        // FIFO 不变量必须与通用路径一致：samples[0..d] 恒为待输出的 d 帧；新输入先写尾部，再取前 n 帧，再左移。
        if !p.enabled && self.mix_on <= 0.0 && self.fade_left <= 0.0 {
            self.samples[d * 2..(d + n) * 2].copy_from_slice(&input[..n * 2]);
            if (vol - 1.0).abs() <= 1e-7 {
                out[..n * 2].copy_from_slice(&self.samples[..n * 2]);
            } else {
                for j in 0..n {
                    out[2 * j] = self.samples[2 * j] * vol;
                    out[2 * j + 1] = self.samples[2 * j + 1] * vol;
                }
            }
            self.samples.copy_within(n * 2..(d + n) * 2, 0);
            self.bypassed_last = true;
            stats.gain_db = 0.0;
            return;
        }

        // 从纯旁路切回正常路径：延迟线里旧 D 帧填样本峰值作初值，FIR 历史从延迟线尾部接续，
        // 随后新输入的真峰值逐帧精确计算。旧 D 帧在 mix_on 很小时流出，不会引起限幅突变。
        if self.bypassed_last {
            for j in 0..d {
                self.tp_in[j] = self.samples[2 * j].abs().max(self.samples[2 * j + 1].abs());
            }
            self.detector
                .seed_tail(&self.samples[(d.saturating_sub(TP_TAPS_PER_PHASE)) * 2..d * 2]);
            self.bypassed_last = false;
        }

        // 新帧写入 FIFO 尾部，计算其 4 倍过采样峰值；FIFO 前 d 帧为将输出的最老帧。
        self.samples[d * 2..(d + n) * 2].copy_from_slice(&input[..n * 2]);
        for j in 0..n {
            self.tp_in[d + j] = self.detector.push(input[2 * j], input[2 * j + 1]);
        }

        // 滑动窗口最大值：为每个将输出样本 j 取 [j, j + d) 范围内输入真峰值的未来最大值（O(n) 单调队列）。
        let mut head = 0usize;
        let mut tail = 0usize;
        let total_items = d + n - 1;
        for i in 0..total_items {
            let v = self.tp_in[i];
            while tail > head && self.tp_in[self.deque[tail - 1] as usize] <= v {
                tail -= 1;
            }
            self.deque[tail] = i as u32;
            tail += 1;
            if i + 1 >= d {
                let j = i + 1 - d;
                while head < tail && (self.deque[head] as usize) < j {
                    head += 1;
                }
                if j < n {
                    self.win_tp[j] = self.tp_in[self.deque[head] as usize];
                }
            }
        }

        let sr_f = self.sr as f32;
        let up_step = p.rate_up_db_s.max(0.0) / sr_f;
        let down_step = p.rate_down_db_s.max(0.0) / sr_f;
        let mix_step = 1.0 / (sr_f * TOGGLE_XFADE_S);
        let target_mix = if p.enabled { 1.0 } else { 0.0 };
        let goal_lin = db_to_linear(p.goal_gain_db);

        for j in 0..n {
            if p.enabled {
                if self.gain_db < p.goal_gain_db {
                    self.gain_db = (self.gain_db + up_step).min(p.goal_gain_db);
                } else if self.gain_db > p.goal_gain_db {
                    self.gain_db = (self.gain_db - down_step).max(p.goal_gain_db);
                }
            }
            if self.mix_on < target_mix {
                self.mix_on = (self.mix_on + mix_step).min(target_mix);
            } else if self.mix_on > target_mix {
                self.mix_on = (self.mix_on - mix_step).max(target_mix);
            }
            let mix = self.mix_on;
            let mix_inv = 1.0 - mix;

            let mut lim_mult_eff = 1.0;
            let mut over_mult_eff = 1.0;
            if mix > 0.0 {
                // 前瞻窗内增益最多变化 0.024 dB（8 ms @ 3 dB/s），用当前/目标较大线性增益做保守峰值预估。
                let norm_lin = db_to_linear(self.gain_db);
                let mult_est = vol * (mix_inv + mix * norm_lin.max(goal_lin));
                let post_win_peak = self.win_tp[j] * mult_est;

                // 所需总保险线性系数；本级前瞻限幅最多承担 6 dB，超出部分由平滑整体减量包络承担。
                let need_lin = if post_win_peak.is_finite() && post_win_peak > self.ceil_lin {
                    (self.ceil_lin / post_win_peak).clamp(1e-4, 1.0)
                } else {
                    1.0
                };
                let lim_target = need_lin.max(self.lim_min_lin);
                let over_target = (need_lin / lim_target).clamp(1e-4, 1.0);

                // 两级包络目标独立由前瞻窗峰值决定、互不由对方当前状态反推，避免攻击期重复计算。
                if lim_target < self.lim_gain {
                    self.lim_gain += (lim_target - self.lim_gain) * self.att_alpha;
                } else {
                    self.lim_gain += (1.0 - self.lim_gain) * self.rel_alpha;
                }
                self.lim_gain = self.lim_gain.clamp(self.lim_min_lin, 1.0);

                if over_target < self.over_gain {
                    self.over_gain += (over_target - self.over_gain) * self.over_att_alpha;
                } else {
                    self.over_gain = (self.over_gain * self.over_rel_mult).min(1.0);
                }
                self.over_gain = self.over_gain.clamp(1e-4, 1.0);

                lim_mult_eff = mix_inv + mix * self.lim_gain;
                over_mult_eff = mix_inv + mix * self.over_gain;
            } else {
                self.lim_gain = 1.0;
                self.over_gain = 1.0;
            }

            let norm_lin_now = if mix > 0.0 { db_to_linear(self.gain_db) } else { 1.0 };
            let g_norm_eff = mix_inv + mix * norm_lin_now;
            // 只对音频乘平滑变化的包络乘子（L/R 同系数），绝不逐样本跳变硬压波形，无硬削波、无台阶调幅失真。
            let m_no_fade = vol * g_norm_eff * lim_mult_eff * over_mult_eff;

            let stage_att_db = if mix > 0.0 {
                (-20.0 * lim_mult_eff.max(1e-6).log10()).max(0.0)
            } else {
                0.0
            };
            let total_att_db = if mix > 0.0 && vol * g_norm_eff > 1e-9 {
                (-20.0 * (m_no_fade / (vol * g_norm_eff)).clamp(1e-6, 1.0).log10()).max(0.0)
            } else {
                0.0
            };
            if total_att_db > stats.max_gr_db {
                stats.max_gr_db = total_att_db;
            }
            if stage_att_db > stats.max_stage_gr_db {
                stats.max_stage_gr_db = stage_att_db;
            }
            if total_att_db >= 0.1 {
                if !self.lim_active {
                    self.lim_active = true;
                    stats.events += 1;
                }
            } else if total_att_db < 0.05 {
                self.lim_active = false;
            }
            stats.gr_area_db_ms += total_att_db * (1000.0 / sr_f);

            let mut m = m_no_fade;
            if self.fade_left > 0.0 {
                let prog = 1.0 - (self.fade_left / self.fade_total).clamp(0.0, 1.0);
                let fade = 0.5 - 0.5 * (std::f32::consts::PI * prog).cos();
                m *= fade;
                self.fade_left -= 1.0;
            }
            out[2 * j] = self.samples[2 * j] * m;
            out[2 * j + 1] = self.samples[2 * j + 1] * m;
        }

        let end_mix = self.mix_on;
        let eff_norm_db = if end_mix > 0.0 {
            20.0 * (1.0 - end_mix + end_mix * db_to_linear(self.gain_db)).max(1e-6).log10()
        } else {
            0.0
        };
        stats.gain_db = eff_norm_db;

        // FIFO 始终保持 d 个已喂入但未输出的最新帧。
        self.samples.copy_within(n * 2..(d + n) * 2, 0);
        self.tp_in.copy_within(n..d + n, 0);
        self.bypassed_last = false;
    }
}

/// 供离线合成/真实样本验收与单元测试复用完整链路的组合器（复刻 AudioEngine 的源队列 + 预充锚定流程）。
#[cfg(test)]
pub(crate) struct LoudnessProcessor {
    pub(crate) atomics: LoudnessAtomics,
    pub(crate) meter: LoudnessMeter,
    pub(crate) dsp: LoudnessDsp,
    pub(crate) enabled: bool,
    sr: u32,
    queue: std::collections::VecDeque<f32>,
    queue_head_pts_us: i64,
    out_pts_us: i64,
    primed: bool,
    applied_init_seq: u32,
}

#[cfg(test)]
impl LoudnessProcessor {
    pub(crate) fn new(sr: u32, store: Arc<LoudnessStore>, enabled: bool) -> Self {
        let atomics = LoudnessAtomics::new();
        let mut meter = LoudnessMeter::new(sr, store);
        meter.set_enabled(enabled, &atomics);
        let mut dsp = LoudnessDsp::new(sr);
        dsp.delay_reset(enabled);
        let applied_init_seq = atomics.init_seq.load(Ordering::Acquire);
        Self {
            atomics,
            meter,
            dsp,
            enabled,
            sr,
            queue: std::collections::VecDeque::new(),
            queue_head_pts_us: 0,
            out_pts_us: 0,
            primed: false,
            applied_init_seq,
        }
    }

    pub(crate) fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
        self.meter.set_enabled(on, &self.atomics);
    }

    pub(crate) fn configure(&mut self, ctx: TrackContext, start: LoudnessStart) {
        self.meter.configure(ctx, start, &self.atomics);
    }

    pub(crate) fn notify_seek(&mut self, new_pts_us: i64) {
        self.meter.on_seek();
        self.queue.clear();
        self.queue_head_pts_us = new_pts_us;
        self.out_pts_us = new_pts_us;
        self.primed = false;
        self.dsp.delay_reset(self.enabled);
    }

    pub(crate) fn available_frames(&self) -> usize {
        self.queue.len() / 2
    }

    pub(crate) fn push(&mut self, samples: &[f32], first_pts_us: i64, speed: f32) {
        if self.queue.is_empty() {
            self.queue_head_pts_us = first_pts_us;
        }
        self.queue.extend(samples.iter().copied());
        if self.enabled {
            self.meter.push_pcm(samples, first_pts_us, speed, &self.atomics);
        }
    }

    fn params(&self, vol: f32) -> LoudnessParams {
        let (up, down) = self.atomics.rates();
        LoudnessParams {
            enabled: self.enabled,
            goal_gain_db: self.atomics.goal_db(),
            rate_up_db_s: up,
            rate_down_db_s: down,
            vol,
        }
    }

    fn apply_init_if_changed(&mut self) {
        let seq = self.atomics.init_seq.load(Ordering::Acquire);
        if seq != self.applied_init_seq {
            let init_g = f32::from_bits(self.atomics.init_gain_db.load(Ordering::Acquire));
            self.dsp.set_gain_db(init_g);
            self.applied_init_seq = seq;
        }
    }

    /// 弹出最多 `max_frames` 帧送往声卡：首次调用先弹出 D 帧预充延迟线并丢弃预卷静音，
    /// 然后把主时钟输出起点锚定在原始首帧媒体 PTS 上。返回 (样本, 首样本媒体 PTS µs)。
    pub(crate) fn drain(&mut self, max_frames: usize, vol: f32, stats: &mut DspChunkStats) -> (Vec<f32>, i64) {
        let d = self.dsp.lookahead_frames();
        let p = self.params(vol);
        if !self.primed {
            self.apply_init_if_changed();
            let avail = self.available_frames();
            let real_pop = avail.min(d);
            let mut prime_in = vec![0.0f32; d * 2];
            for i in 0..real_pop {
                prime_in[2 * i] = self.queue.pop_front().unwrap_or(0.0);
                prime_in[2 * i + 1] = self.queue.pop_front().unwrap_or(0.0);
            }
            let mut discard = vec![0.0f32; d * 2];
            let mut st = DspChunkStats::default();
            self.dsp.process(&prime_in, &mut discard, &p, &mut st);
            let popped_us = (real_pop as i64 * 1_000_000) / self.sr as i64;
            self.queue_head_pts_us = self.queue_head_pts_us.saturating_add(popped_us);
            self.out_pts_us = self.queue_head_pts_us.saturating_sub(popped_us);
            self.primed = true;
        }
        self.apply_init_if_changed();
        let real_n = self.available_frames().min(max_frames);
        let mut in_b = Vec::with_capacity(max_frames * 2);
        for _ in 0..(real_n * 2) {
            in_b.push(self.queue.pop_front().unwrap_or(0.0));
        }
        if real_n < max_frames {
            in_b.resize(max_frames * 2, 0.0); // 与端点欠载补零一致，输出始终为请求帧数
        }
        let mut out_b = vec![0.0f32; max_frames * 2];
        self.dsp.process(&in_b, &mut out_b, &p, stats);
        self.queue_head_pts_us = self
            .queue_head_pts_us
            .saturating_add((real_n as i64 * 1_000_000) / self.sr as i64);
        let pts = self.out_pts_us;
        self.out_pts_us = self
            .out_pts_us
            .saturating_add((max_frames as i64 * 1_000_000) / self.sr as i64);
        (out_b, pts)
    }

    /// 流末尾排空延迟线内剩余的 D 帧（不喂给测量器，避免把尾静音计入 Integrated）。
    pub(crate) fn flush_tail(&mut self, vol: f32, stats: &mut DspChunkStats) -> Vec<f32> {
        if !self.primed {
            return Vec::new();
        }
        let d = self.dsp.lookahead_frames();
        let zeros = vec![0.0f32; d * 2];
        let mut out_b = vec![0.0f32; d * 2];
        let p = self.params(vol);
        self.dsp.process(&zeros, &mut out_b, &p, stats);
        self.out_pts_us = self.out_pts_us.saturating_add((d as i64 * 1_000_000) / self.sr as i64);
        out_b
    }
}

#[cfg(test)]
mod tests {
    include!("loudness/tests.rs");
}
