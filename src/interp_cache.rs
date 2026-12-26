//! P2-1 (rpv plan_cost.rs idea): persistent cache of measured flow cost, keyed by
//! GPU name + driver version + source resolution + interp quality tier.
//!
//! Re-implemented from scratch for Rust-DY; no code copied from rpv (GPL-3.0).
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// 串行化缓存文件写入（同步强制写盘与后台异步写共用），避免互相踩临时文件或乱序覆盖。
static SAVE_LOCK: Mutex<()> = Mutex::new(());
/// 最新待写快照序号：较旧的异步写线程拿到锁后若发现序号已过期就直接跳过。
static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// v4（GPU DIS 引擎）：光流内核整体替换为 GPU DIS（Dense Inverse Search）稠密光流，
/// 实测光流耗时约 3.1~3.6ms（远低于 BM 的 ~9.5ms），v3 缓存中的 BM 耗时会把 DIS 预检
/// 误降到 q0/q1（光流网格缩小导致画质发糊），必须整份作废，保证 DIS 首启即以请求档运行。
const CACHE_VERSION: u32 = 4;
const CACHE_FILE: &str = "interp_flow_cache.json";
const EMA_ALPHA: f32 = 0.30;
const MIN_SANE_MS: f32 = 0.01;
const MAX_SANE_MS: f32 = 2000.0;
/// 1.0.39 预检滞回阈值；v1.0.68 方案C 在运行期 1.20 基础上再放宽 5% 容差（=1.26）。
/// 预检读的是缓存 EMA 历史值，存在测量噪声：60fps 画质档缓存 8.00–8.04ms 仅超
/// severe 线（8.00ms）约 0.5%，旧版立即降档属误判。加 5% 容差后 8.04<8.40 不再误降；
/// 90fps 竖屏 5.79ms 仍高于 5.60ms 容差线，真实不达标继续保护。运行期 severe 仍 1.20。
const PREFLIGHT_SEVERE_OVERRUN_FACTOR: f32 = 1.26;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FlowSample {
    pub flow_ms: f32,
    pub samples: u32,
}

#[derive(Clone, Debug, Default)]
pub struct InterpFlowCache {
    pub entries: BTreeMap<String, FlowSample>,
    pub dirty: bool,
}

/// Stable, human-readable key. GPU/driver names are included verbatim (normalised
/// whitespace) so a driver update or adapter change automatically misses the entry.
pub fn cache_key(gpu: &str, driver: &str, fw: u32, fh: u32, quality: u8) -> String {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    format!(
        "{}|{}|{}x{}|q{}",
        norm(gpu),
        norm(driver),
        fw,
        fh,
        quality.min(2)
    )
}

pub fn cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join(CACHE_FILE)
}

/// 把缓存序列化成 JSON 文本（纯内存操作，供同步/异步写盘共用）。
fn snapshot_json(entries: &BTreeMap<String, FlowSample>) -> Result<String, String> {
    let mut map = serde_json::Map::new();
    for (k, v) in entries {
        map.insert(
            k.clone(),
            serde_json::json!({
                "flow_ms": (v.flow_ms * 1000.0).round() / 1000.0,
                "samples": v.samples,
            }),
        );
    }
    let doc = serde_json::json!({
        "version": CACHE_VERSION,
        "entries": map,
    });
    serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())
}

/// 落盘到 `<state_dir>/interp_flow_cache.json`：先写独立临时文件再原子重命名。
/// 做磁盘 I/O 时调用方必须已持有 `SAVE_LOCK`。
fn write_snapshot_files(state_dir: &Path, txt: &str, seq: u64) -> Result<(), String> {
    std::fs::create_dir_all(state_dir).map_err(|e| format!("create_dir_all: {}", e))?;
    let path = cache_path(state_dir);
    let tmp = state_dir.join(format!("{}.tmp.{}.{}", CACHE_FILE, std::process::id(), seq));
    std::fs::write(&tmp, txt).map_err(|e| format!("write tmp: {}", e))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename cache: {}", e)
    })
}

impl InterpFlowCache {
    pub fn load(state_dir: &Path) -> Self {
        let path = cache_path(state_dir);
        let txt = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(_) => return Self::default(),
        };
        let v: serde_json::Value = match serde_json::from_str(&txt) {
            Ok(v) => v,
            Err(e) => {
                crate::logln!("[interp] flow cache ignored (unreadable: {})", e);
                return Self::default();
            }
        };
        let ver = v.get("version").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
        if ver != CACHE_VERSION {
            crate::logln!(
                "[interp] flow cache ignored (version {} != {})",
                ver,
                CACHE_VERSION
            );
            return Self::default();
        }
        let mut out = Self::default();
        if let Some(obj) = v.get("entries").and_then(|x| x.as_object()) {
            for (k, val) in obj {
                let ms = val.get("flow_ms").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32;
                let samples = val.get("samples").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                if samples == 0 || !ms.is_finite() || ms <= 0.0 {
                    continue;
                }
                out.entries.insert(
                    k.clone(),
                    FlowSample {
                        flow_ms: ms.clamp(MIN_SANE_MS, MAX_SANE_MS),
                        samples,
                    },
                );
            }
        }
        out
    }

    /// 同步强制写盘（退出前调用；调用线程会等待磁盘 I/O 完成）。
    pub fn save(&mut self, state_dir: &Path) -> Result<(), String> {
        if self.entries.is_empty() {
            self.dirty = false;
            return Ok(());
        }
        let txt = snapshot_json(&self.entries)?;
        let seq = WRITE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        write_snapshot_files(state_dir, &txt, seq)?;
        self.dirty = false;
        Ok(())
    }

    /// 非阻塞保存：主线程只序列化内存快照（几十字节起），磁盘写入与重命名放到后台线程。
    /// 播放期间定期保存不再阻塞主循环（Windows 实时扫描/慢盘下重命名可能卡住数百毫秒）。
    pub fn save_async(&mut self, state_dir: &Path) -> Result<(), String> {
        if self.entries.is_empty() {
            self.dirty = false;
            return Ok(());
        }
        let txt = snapshot_json(&self.entries)?;
        let entries = self.entries.len();
        let path = cache_path(state_dir);
        let dir = state_dir.to_path_buf();
        let seq = WRITE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        std::thread::Builder::new()
            .name("interp-flow-save".to_string())
            .spawn(move || {
                let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                if seq != WRITE_SEQ.load(Ordering::SeqCst) {
                    // 已有更新的快照排队或已同步落盘，跳过旧快照。
                    return;
                }
                match write_snapshot_files(&dir, &txt, seq) {
                    Ok(()) => crate::logln!(
                        "[interp] flow cache saved entries={} path={}",
                        entries,
                        path.display()
                    ),
                    Err(e) => crate::logln!("[interp] flow cache save failed: {}", e),
                }
            })
            .map_err(|e| format!("spawn save thread: {}", e))?;
        self.dirty = false;
        Ok(())
    }

    pub fn lookup(
        &self,
        gpu: &str,
        driver: &str,
        fw: u32,
        fh: u32,
        quality: u8,
    ) -> Option<f32> {
        self.entries
            .get(&cache_key(gpu, driver, fw, fh, quality))
            .map(|s| s.flow_ms)
    }

    /// Blend a fresh measurement into the cached value with an EMA so one GPU
    /// contention spike cannot poison the next launch's initial tier choice.
    pub fn record(&mut self, gpu: &str, driver: &str, fw: u32, fh: u32, quality: u8, ms: f32) -> bool {
        if !ms.is_finite() || ms < MIN_SANE_MS || ms > MAX_SANE_MS {
            return false;
        }
        let key = cache_key(gpu, driver, fw, fh, quality);
        let e = self.entries.entry(key).or_insert(FlowSample {
            flow_ms: ms,
            samples: 0,
        });
        if e.samples == 0 {
            e.flow_ms = ms;
        } else {
            e.flow_ms = e.flow_ms * (1.0 - EMA_ALPHA) + ms * EMA_ALPHA;
        }
        e.samples = e.samples.saturating_add(1);
        self.dirty = true;
        true
    }

    /// 清除指定 (GPU, 驱动, 分辨率, 档位) 的陈旧实测记录（用户手动切档时调用，确保手动选择立即生效）。
    pub fn invalidate(&mut self, gpu: &str, driver: &str, fw: u32, fh: u32, quality: u8) {
        let k = cache_key(gpu, driver, fw, fh, quality);
        if self.entries.remove(&k).is_some() {
            self.dirty = true;
        }
    }

    /// Pick the starting tier for this source/window budget. Only ever steps
    /// *down* at most one tier from the current tier, and only when the cached
    /// EMA measurement exceeds the slot budget by more than 20%
    /// (`PREFLIGHT_SEVERE_OVERRUN_FACTOR`). Small boundary overruns (e.g.
    /// 4.11ms vs 4.00ms) do not trigger a preflight downgrade; unknown tiers are
    /// left to the runtime hysteresis path. Never upgrades above `requested`.
    pub fn choose_quality(
        &self,
        gpu: &str,
        driver: &str,
        fw: u32,
        fh: u32,
        requested: u8,
        slot_budget_ms: f32,
    ) -> (u8, Option<f32>) {
        let mut q = requested.min(2);
        if q > 0 && slot_budget_ms > 0.0 {
            if let Some(ms) = self.lookup(gpu, driver, fw, fh, q) {
                if ms > slot_budget_ms * PREFLIGHT_SEVERE_OVERRUN_FACTOR {
                    q -= 1;
                }
            }
        }
        (q, self.lookup(gpu, driver, fw, fh, q))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_and_lookup_roundtrip() {
        let mut c = InterpFlowCache::default();
        assert!(c.record("GTX 1650", "31.0.15.3623", 1920, 1080, 2, 9.5));
        let hit = c.lookup("GTX 1650", "31.0.15.3623", 1920, 1080, 2).unwrap();
        assert!((hit - 9.5).abs() < 1e-4);
        assert_eq!(c.lookup("GTX 1650", "31.0.15.3623", 1920, 1080, 1), None);
    }

    #[test]
    fn ema_smooths_spike() {
        let mut c = InterpFlowCache::default();
        c.record("g", "d", 1280, 720, 1, 4.0);
        c.record("g", "d", 1280, 720, 1, 6.0);
        let v = c.lookup("g", "d", 1280, 720, 1).unwrap();
        assert!((v - (4.0 * 0.7 + 6.0 * 0.3)).abs() < 1e-4);
    }

    #[test]
    fn key_invalidates_on_gpu_driver_resolution_quality() {
        let mut c = InterpFlowCache::default();
        c.record("RTX 3080", "drv1", 1920, 1080, 2, 1.2);
        assert!(c.lookup("RTX 3080", "drv1", 1920, 1080, 2).is_some());
        assert_eq!(c.lookup("RTX 3080", "drv2", 1920, 1080, 2), None);
        assert_eq!(c.lookup("GTX 1650", "drv1", 1920, 1080, 2), None);
        assert_eq!(c.lookup("RTX 3080", "drv1", 1280, 720, 2), None);
        assert_eq!(c.lookup("RTX 3080", "drv1", 1920, 1080, 1), None);
        // whitespace differences do not create a new key
        assert!(c.lookup("RTX  3080", "drv1", 1920, 1080, 2).is_some());
    }

    #[test]
    fn choose_quality_steps_down_at_most_one_tier_on_severe_cache() {
        let mut c = InterpFlowCache::default();
        c.record("g", "d", 1920, 1080, 2, 9.0);
        c.record("g", "d", 1920, 1080, 1, 6.0);
        c.record("g", "d", 1920, 1080, 0, 3.0);
        // budget 4.4ms, severe threshold 5.544ms (×1.26): q2 9.0 > 5.544 -> q1 (single
        // step only; q1 6.0 also over threshold but preflight must never cascade two tiers).
        let (q, hit) = c.choose_quality("g", "d", 1920, 1080, 2, 4.4);
        assert_eq!(q, 1);
        assert_eq!(hit, Some(6.0));
        // budget 7ms, severe threshold 8.82ms (×1.26): q2 9.0 > 8.82 -> q1 fits
        let (q, hit) = c.choose_quality("g", "d", 1920, 1080, 2, 7.0);
        assert_eq!(q, 1);
        assert_eq!(hit, Some(6.0));
    }

    #[test]
    fn choose_quality_ignores_small_boundary_overrun() {
        let mut c = InterpFlowCache::default();
        // Baseline report: 4.11ms vs 4.00ms budget (+2.75%) must NOT preflight downgrade.
        c.record("g", "d", 960, 540, 1, 4.11);
        let (q, hit) = c.choose_quality("g", "d", 960, 540, 1, 4.0);
        assert_eq!(q, 1);
        assert!((hit.unwrap() - 4.11).abs() < 1e-4);
        // v1.0.68 方案C：26% 容差边界（4.0×1.26=5.04）。5.04 不严格 > 5.04 -> 不降档；
        // 5.05 经 EMA 后越线 -> 单步降档。
        let mut c2 = InterpFlowCache::default();
        c2.record("g", "d", 960, 540, 1, 5.04);
        assert_eq!(c2.choose_quality("g", "d", 960, 540, 1, 4.0).0, 1);
        c2.record("g", "d", 960, 540, 1, 5.05);
        // EMA: 5.04*0.7 + 5.05*0.3 = 5.043 > 5.04 -> single severe step to q0
        assert_eq!(c2.choose_quality("g", "d", 960, 540, 1, 4.0).0, 0);
    }

    #[test]
    fn choose_quality_v1068_preflight_tolerance_60_vs_90fps() {
        // 方案C 核心场景：60fps 画质档缓存 EMA 8.00–8.04ms 仅超 severe(8.00) 约 0.5%，
        // 加 5% 容差后 severe_preflight=6.667×1.26≈8.40ms，8.04 不再误降档。
        let mut c = InterpFlowCache::default();
        c.record("g", "d", 1920, 1080, 2, 8.00);
        c.record("g", "d", 1920, 1080, 2, 8.04); // EMA 8.012
        let budget60 = (1000.0f32 / 60.0) * 0.40; // ≈6.667ms
        let (q, _) = c.choose_quality("g", "d", 1920, 1080, 2, budget60);
        assert_eq!(q, 2, "60fps 画质档 8.04ms 不应被预检误降档");
        // 90fps 竖屏 5.79ms 仍高于容差线 4.444×1.26≈5.60ms，真实不达标继续保护降档。
        let mut c2 = InterpFlowCache::default();
        c2.record("g", "d", 1080, 1920, 2, 5.79);
        c2.record("g", "d", 1080, 1920, 1, 3.0);
        let budget90 = (1000.0f32 / 90.0) * 0.40; // ≈4.444ms
        let (q, _) = c2.choose_quality("g", "d", 1080, 1920, 2, budget90);
        assert_eq!(q, 1, "90fps 竖屏 5.79ms 真实超预算应继续降档保护");
        // 真实严重超标（9.0ms > 8.40）仍降档，保护未被容差削弱。
        let mut c3 = InterpFlowCache::default();
        c3.record("g", "d", 1920, 1080, 2, 9.0);
        c3.record("g", "d", 1920, 1080, 1, 4.0);
        assert_eq!(c3.choose_quality("g", "d", 1920, 1080, 2, budget60).0, 1);
    }

    #[test]
    fn choose_quality_keeps_unknown_tier_and_never_overrides_preference_upward() {
        let c = InterpFlowCache::default();
        let (q, hit) = c.choose_quality("g", "d", 1920, 1080, 0, 4.4);
        assert_eq!(q, 0);
        assert_eq!(hit, None);
        let mut c = InterpFlowCache::default();
        c.record("g", "d", 1920, 1080, 2, 1.0);
        // user requested performance (0): cache must not upgrade against explicit preference
        let (q, _) = c.choose_quality("g", "d", 1920, 1080, 0, 4.4);
        assert_eq!(q, 0);
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "rustdy_flowcache_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut c = InterpFlowCache::default();
        c.record("GTX 1650", "31.0.15.3623", 1920, 1080, 1, 4.25);
        c.save(&dir).unwrap();
        let loaded = InterpFlowCache::load(&dir);
        let v = loaded.lookup("GTX 1650", "31.0.15.3623", 1920, 1080, 1).unwrap();
        assert!((v - 4.25).abs() < 2e-3);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn invalidate_removes_only_target_entry() {
        let mut c = InterpFlowCache::default();
        c.record("g", "d", 1920, 1080, 2, 9.1);
        c.record("g", "d", 1920, 1080, 1, 4.2);
        c.record("g", "d", 1280, 720, 2, 5.0);
        c.dirty = false;
        c.invalidate("g", "d", 1920, 1080, 2);
        assert_eq!(c.lookup("g", "d", 1920, 1080, 2), None);
        assert_eq!(c.lookup("g", "d", 1920, 1080, 1), Some(4.2));
        assert_eq!(c.lookup("g", "d", 1280, 720, 2), Some(5.0));
        assert!(c.dirty, "invalidate 后应标脏以便下次保存到磁盘");
    }

    #[test]
    fn cache_version_4_rejects_legacy_bm_json() {
        assert_eq!(CACHE_VERSION, 4, "GPU DIS 替换块匹配光流后 CACHE_VERSION 必须升到 4 使 v3 BM 缓存作废");
        let dir = std::env::temp_dir().join(format!(
            "rustdy_flowcache_v4_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // 构造用户磁盘上真实残留的 v3 (version=3, BM q2=9.5ms) 缓存
        let legacy = serde_json::json!({
            "version": 3,
            "entries": {
                "GTX 1650|drv|1920x1080|q2": {"flow_ms": 9.5, "samples": 12}
            }
        });
        std::fs::write(dir.join("interp_flow_cache.json"), legacy.to_string()).unwrap();
        let loaded = InterpFlowCache::load(&dir);
        assert!(loaded.entries.is_empty(), "version=3 的旧 BM 缓存必须被 load 整体拒绝");
        let (q, _) = loaded.choose_quality("GTX 1650", "drv", 1920, 1080, 2, (1000.0 / 60.0) * 0.40);
        assert_eq!(q, 2, "旧 BM 9.5ms 缓存不得再把 DIS 的 q2 预检降到 q1");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
