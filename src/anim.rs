//! 按 Id 键控的补间存储：目标值一变就以「当前值 → 目标值」在给定时长内线性补间。
//!
//! 思路同即时模式 UI 里的 `animate_bool_with_time`：
//! - 动画状态集中在一个表里，调用方只说「目标是什么、走多久」，不再每帧手写 step/clamp；
//! - 当前值由时钟直接算出（不靠逐帧累加），同一帧内多次读取或重复绘制不会重复推进；
//! - 统一给出「是否还有动画在跑」与「最早到期时刻」，供静态层重建判定与主循环按需唤醒复用。
//!
//! 本模块只存**线性进度**；缓动曲线（如 `ease_out_cubic`）在取值处套用。

use std::time::{Duration, Instant};

/// 动画键。新增动画只加一个键，不再新增 Shell 字段与多处「还在动吗」的判定。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AnimKey {
    /// 控制条 / 右 rail / 顶栏等悬停高亮淡入淡出（`Ui` 持有独立的一份存储）
    Hover,
    /// 评论抽屉滑入滑出
    Comments,
    /// 搜索页左导航抽屉滑入滑出
    SearchDrawer,
    /// 音量浮层
    Volume,
    /// 控制条显隐
    Controls,
}

impl AnimKey {
    const COUNT: usize = 5;
    #[inline]
    fn idx(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, Debug)]
struct Track {
    /// 本次补间的起点值（目标变化那一刻的当前值）
    from: f32,
    /// 正在走向的目标值；补间结束后当前值恒等于它
    target: f32,
    /// 补间开始时刻（相对 `base` 的秒数）
    start: f64,
    /// 走完全程的秒数；0 表示立即到位
    dur: f32,
    /// 是否仍在补间中；到期后在 `advance` 里收口为 false
    active: bool,
}

impl Track {
    const fn idle() -> Self {
        Track { from: 0.0, target: 0.0, start: 0.0, dur: 0.0, active: false }
    }
}

#[derive(Clone, Debug)]
pub struct AnimStore {
    base: Instant,
    /// 当前时钟（秒，相对 `base`），每帧 `advance` 更新一次
    clock: f64,
    tracks: [Track; AnimKey::COUNT],
}

impl AnimStore {
    pub fn new() -> Self {
        AnimStore { base: Instant::now(), clock: 0.0, tracks: [Track::idle(); AnimKey::COUNT] }
    }

    /// 推进时钟，并把已到期的补间收口到精确目标值。每个 tick / draw 开头调用一次。
    pub fn advance(&mut self, now: Instant) {
        self.clock = now.saturating_duration_since(self.base).as_secs_f64();
        for t in self.tracks.iter_mut() {
            if t.active && self.clock >= t.start + t.dur as f64 {
                t.from = t.target;
                t.active = false;
            }
        }
    }

    /// 当前值（线性进度，未套缓动）。
    #[inline]
    pub fn value(&self, key: AnimKey) -> f32 {
        let t = &self.tracks[key.idx()];
        if !t.active {
            return t.target;
        }
        let u = if t.dur <= 0.0 {
            1.0
        } else {
            ((self.clock - t.start) / t.dur as f64).clamp(0.0, 1.0) as f32
        };
        t.from + (t.target - t.from) * u
    }

    /// 当前正在走向的目标值。
    #[inline]
    pub fn target(&self, key: AnimKey) -> f32 {
        self.tracks[key.idx()].target
    }

    /// 设置目标值：目标变化时从当前值重新起步，`dur` 为走完全程的秒数；目标没变时保持现状。
    pub fn set_target(&mut self, key: AnimKey, target: f32, dur: f32) {
        let cur = self.value(key);
        let t = &mut self.tracks[key.idx()];
        if (t.target - target).abs() < 1e-6 {
            // 已经在目标上或正在去同一个目标：不打断
            return;
        }
        t.from = cur;
        t.target = target;
        t.start = self.clock;
        t.dur = dur.max(0.0);
        if (cur - target).abs() < 1e-6 || t.dur <= 0.0 {
            t.from = target;
            t.active = false;
        } else {
            t.active = true;
        }
    }

    /// 立即把值定到 `v`（同时把目标也定为 `v`，后续 `set_target` 会从 `v` 起步）。
    pub fn snap(&mut self, key: AnimKey, v: f32) {
        let t = &mut self.tracks[key.idx()];
        t.from = v;
        t.target = v;
        t.active = false;
    }

    /// 把当前值抬到不低于 `floor`（拖住淡出用）：目标不变，从抬升点按剩余行程比例重算时长。
    pub fn raise(&mut self, key: AnimKey, floor: f32) {
        let cur = self.value(key);
        if cur >= floor {
            return;
        }
        let t = &mut self.tracks[key.idx()];
        if t.active {
            let total = (t.target - t.from).abs().max(1e-6);
            let remain = (t.target - floor).abs();
            t.from = floor;
            t.dur = t.dur * (remain / total).clamp(0.0, 1.0);
            t.start = self.clock;
            t.active = remain > 1e-6;
        } else {
            // 停在原地：先把当前值顶到 floor，下一次 set_target 会从这里起步
            t.from = floor;
            t.target = floor;
        }
    }

    /// 该键是否仍在补间中。
    #[inline]
    pub fn is_animating(&self, key: AnimKey) -> bool {
        self.tracks[key.idx()].active
    }

    /// 是否还有任意动画在跑。
    pub fn any_active(&self) -> bool {
        self.tracks.iter().any(|t| t.active)
    }

    /// 最早到期的时刻（没有在跑的动画时为 None）。调用方据此安排下一次唤醒，避免睡过头。
    pub fn next_deadline(&self) -> Option<Instant> {
        let mut best: Option<f64> = None;
        for t in self.tracks.iter() {
            if t.active {
                let end = t.start + t.dur as f64;
                best = Some(match best {
                    Some(b) => b.min(end),
                    None => end,
                });
            }
        }
        best.map(|d| self.base + Duration::from_secs_f64(d.max(0.0)))
    }
}

impl Default for AnimStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_at(t0: Instant) -> AnimStore {
        let mut s = AnimStore::new();
        s.base = t0;
        s
    }

    #[test]
    fn target_change_interpolates_from_current_value_to_deadline() {
        let t0 = Instant::now();
        let mut s = store_at(t0);
        s.advance(t0);
        // 0 -> 1，0.2s
        s.set_target(AnimKey::Comments, 1.0, 0.2);
        assert!(s.is_animating(AnimKey::Comments));
        assert_eq!(s.value(AnimKey::Comments), 0.0);
        s.advance(t0 + Duration::from_millis(100));
        assert!((s.value(AnimKey::Comments) - 0.5).abs() < 1e-4);
        // 中途反向：从 0.5 回到 0，0.1s
        s.set_target(AnimKey::Comments, 0.0, 0.1);
        assert!((s.value(AnimKey::Comments) - 0.5).abs() < 1e-4);
        s.advance(t0 + Duration::from_millis(150));
        assert!((s.value(AnimKey::Comments) - 0.25).abs() < 1e-4);
        // 到期后在 advance 里精确收口
        s.advance(t0 + Duration::from_millis(205));
        assert_eq!(s.value(AnimKey::Comments), 0.0);
        assert!(!s.is_animating(AnimKey::Comments));
        assert!(s.next_deadline().is_none());
    }

    #[test]
    fn same_target_does_not_restart_and_deadline_is_earliest() {
        let t0 = Instant::now();
        let mut s = store_at(t0);
        s.advance(t0);
        s.set_target(AnimKey::Comments, 1.0, 0.2);
        s.set_target(AnimKey::Volume, 1.0, 0.12);
        s.advance(t0 + Duration::from_millis(60));
        // 重复设置同一目标不得把进度打回起点
        let mid = s.value(AnimKey::Comments);
        s.set_target(AnimKey::Comments, 1.0, 0.2);
        assert_eq!(s.value(AnimKey::Comments), mid);
        // 最早到期是 Volume（120ms），不是 Comments（200ms）
        let dl = s.next_deadline().expect("应有到期时刻");
        let expect = t0 + Duration::from_millis(120);
        let diff_ms = (dl - expect).as_millis() as i64;
        assert!(diff_ms.abs() <= 1, "deadline={:?} expect={:?}", dl, expect);
        s.advance(t0 + Duration::from_millis(125));
        assert!(!s.is_animating(AnimKey::Volume));
        assert!(s.is_animating(AnimKey::Comments));
        s.advance(t0 + Duration::from_millis(205));
        assert!(!s.any_active());
    }

    #[test]
    fn snap_and_raise_keep_fade_footage() {
        let t0 = Instant::now();
        let mut s = store_at(t0);
        s.advance(t0);
        // 悬停元素切换：先归零再淡入 0.11s
        s.set_target(AnimKey::Hover, 1.0, 0.11);
        s.advance(t0 + Duration::from_millis(55));
        assert!((s.value(AnimKey::Hover) - 0.5).abs() < 1e-3);
        s.snap(AnimKey::Hover, 0.0);
        assert_eq!(s.value(AnimKey::Hover), 0.0);
        assert_eq!(s.target(AnimKey::Hover), 0.0);
        assert!(!s.is_animating(AnimKey::Hover));

        // 另一份存储：淡出途中被 raise 顶回 0.4，目标不变，剩余行程按比例缩短
        let t1 = Instant::now();
        let mut s = store_at(t1);
        s.advance(t1);
        s.set_target(AnimKey::Volume, 1.0, 0.12);
        s.advance(t1 + Duration::from_millis(60));
        assert!((s.value(AnimKey::Volume) - 0.5).abs() < 1e-3);
        s.set_target(AnimKey::Volume, 0.0, 0.12); // 0.5 -> 0，0.12s
        s.advance(t1 + Duration::from_millis(132)); // 走了 60%，剩 0.2
        assert!((s.value(AnimKey::Volume) - 0.2).abs() < 1e-3);
        s.raise(AnimKey::Volume, 0.4);
        assert!((s.value(AnimKey::Volume) - 0.4).abs() < 1e-4);
        assert_eq!(s.target(AnimKey::Volume), 0.0);
        assert!(s.is_animating(AnimKey::Volume));
        s.advance(t1 + Duration::from_millis(235)); // 0.4 -> 0 用剩余时长 0.096s
        assert_eq!(s.value(AnimKey::Volume), 0.0);
        assert!(!s.any_active());
        // 静止状态下 raise：先定在 floor，下次 set_target 从这里起步
        s.raise(AnimKey::Volume, 0.4);
        assert_eq!(s.value(AnimKey::Volume), 0.4);
        s.set_target(AnimKey::Volume, 1.0, 0.12);
        assert_eq!(s.value(AnimKey::Volume), 0.4);
        // set_target 发生在时钟 235ms 处，0.12s 走完后半程：+60ms 时应到 0.7
        s.advance(t1 + Duration::from_millis(235 + 60));
        assert!((s.value(AnimKey::Volume) - 0.7).abs() < 1e-3);
    }

    #[test]
    fn zero_duration_snaps_immediately() {
        let t0 = Instant::now();
        let mut s = store_at(t0);
        s.advance(t0);
        s.set_target(AnimKey::Controls, 1.0, 0.0);
        assert_eq!(s.value(AnimKey::Controls), 1.0);
        assert!(!s.any_active());
    }
}