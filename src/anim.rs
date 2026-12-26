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
    /// 搜索页左导航抽屉滑入滑出
    SearchDrawer,
    /// 音量浮层
    Volume,
    /// 控制条显隐
    Controls,
}

impl AnimKey {
    const COUNT: usize = 4;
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

/// 临界阻尼弹簧：解析解直接由时钟推进（不逐帧积分），保留位置与速度。
///
/// 评论抽屉用它替代「目标一变就从当前值线性重走 220ms」的补间：
/// - 从静止起步平滑加速，没有 ease-out 首帧的突兀跳动，尾部也不会长时间停住；
/// - 中途反向时不重置速度，快速连点展开/收起会自然减速再折返，不出现顿挫；
/// - 不产生过冲（临界阻尼），面板宽度不需要额外限位。
#[derive(Clone, Debug)]
pub struct Spring {
    pos: f32,
    vel: f32,
    target: f32,
    /// 自然频率（rad/s），越大越快。
    omega: f32,
    last: Option<Instant>,
}

impl Spring {
    pub fn new(omega: f32, initial: f32) -> Self {
        let omega = if omega.is_finite() { omega.max(1.0) } else { 24.0 };
        Spring { pos: initial, vel: 0.0, target: initial, omega, last: None }
    }

    /// 切换目标：只改目标值，保留当前位置与速度，下一次 `advance` 从当前状态连续演化。
    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }

    #[inline]
    pub fn value(&self) -> f32 {
        self.pos.clamp(0.0, 1.0)
    }

    #[inline]
    pub fn target(&self) -> f32 {
        self.target
    }

    /// 立即落到指定值并停在原地（重置场景用）。
    pub fn snap(&mut self, v: f32) {
        self.pos = v;
        self.vel = 0.0;
        self.target = v;
        self.last = None;
    }

    /// 是否仍在运动中。收口阈值按逻辑像素取：0.3% 行程 + 极小速度，肉眼不可辨。
    #[inline]
    pub fn is_active(&self) -> bool {
        (self.pos - self.target).abs() > 1e-4 || self.vel.abs() > 1e-3
    }

    /// 推进到 `now`，返回推进后是否仍在运动。
    pub fn advance(&mut self, now: Instant) -> bool {
        let dt = match self.last {
            Some(t) => now.saturating_duration_since(t).as_secs_f32(),
            None => 0.0,
        };
        self.last = Some(now);
        if dt > 0.0 && ((self.pos - self.target).abs() > 0.0 || self.vel != 0.0) {
            let dt = dt.min(0.25);
            let w = self.omega;
            let x = self.pos - self.target;
            let v = self.vel;
            let b = v + w * x;
            let e = (-w * dt).exp();
            self.pos = self.target + (x + b * dt) * e;
            self.vel = (v - w * b * dt) * e;
            if (self.pos - self.target).abs() < 0.003 && self.vel.abs() < 0.06 {
                self.pos = self.target;
                self.vel = 0.0;
            }
        }
        self.is_active()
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
        s.set_target(AnimKey::SearchDrawer, 1.0, 0.2);
        assert!(s.is_animating(AnimKey::SearchDrawer));
        assert_eq!(s.value(AnimKey::SearchDrawer), 0.0);
        s.advance(t0 + Duration::from_millis(100));
        assert!((s.value(AnimKey::SearchDrawer) - 0.5).abs() < 1e-4);
        // 中途反向：从 0.5 回到 0，0.1s
        s.set_target(AnimKey::SearchDrawer, 0.0, 0.1);
        assert!((s.value(AnimKey::SearchDrawer) - 0.5).abs() < 1e-4);
        s.advance(t0 + Duration::from_millis(150));
        assert!((s.value(AnimKey::SearchDrawer) - 0.25).abs() < 1e-4);
        // 到期后在 advance 里精确收口
        s.advance(t0 + Duration::from_millis(205));
        assert_eq!(s.value(AnimKey::SearchDrawer), 0.0);
        assert!(!s.is_animating(AnimKey::SearchDrawer));
        assert!(s.next_deadline().is_none());
    }

    #[test]
    fn same_target_does_not_restart_and_deadline_is_earliest() {
        let t0 = Instant::now();
        let mut s = store_at(t0);
        s.advance(t0);
        s.set_target(AnimKey::SearchDrawer, 1.0, 0.2);
        s.set_target(AnimKey::Volume, 1.0, 0.12);
        s.advance(t0 + Duration::from_millis(60));
        // 重复设置同一目标不得把进度打回起点
        let mid = s.value(AnimKey::SearchDrawer);
        s.set_target(AnimKey::SearchDrawer, 1.0, 0.2);
        assert_eq!(s.value(AnimKey::SearchDrawer), mid);
        // 最早到期是 Volume（120ms），不是 SearchDrawer（200ms）
        let dl = s.next_deadline().expect("应有到期时刻");
        let expect = t0 + Duration::from_millis(120);
        let diff_ms = (dl - expect).as_millis() as i64;
        assert!(diff_ms.abs() <= 1, "deadline={:?} expect={:?}", dl, expect);
        s.advance(t0 + Duration::from_millis(125));
        assert!(!s.is_animating(AnimKey::Volume));
        assert!(s.is_animating(AnimKey::SearchDrawer));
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

    #[test]
    fn spring_starts_soft_and_settles_without_overshoot() {
        let t0 = Instant::now();
        let mut sp = Spring::new(28.0, 0.0);
        assert!(!sp.is_active());
        sp.set_target(1.0);
        assert!(sp.is_active());
        // 首步 0ms 不跳；33ms 约 24%，明显比 ease-out 首帧柔和
        sp.advance(t0);
        assert_eq!(sp.value(), 0.0);
        sp.advance(t0 + Duration::from_millis(33));
        let v33 = sp.value();
        assert!(v33 > 0.18 && v33 < 0.30, "v33={}", v33);
        // 中途仍平滑推进且不过冲
        sp.advance(t0 + Duration::from_millis(100));
        let v100 = sp.value();
        assert!(v100 > 0.70 && v100 < 0.84, "v100={}", v100);
        sp.advance(t0 + Duration::from_millis(160));
        assert!(sp.value() > 0.90 && sp.value() <= 1.0);
        // 约 300ms 内收口并停稳
        sp.advance(t0 + Duration::from_millis(320));
        assert_eq!(sp.value(), 1.0);
        assert!(!sp.is_active());
    }

    #[test]
    fn spring_retarget_keeps_velocity_and_reverses_smoothly() {
        let t0 = Instant::now();
        let mut sp = Spring::new(28.0, 0.0);
        sp.set_target(1.0);
        sp.advance(t0);
        sp.advance(t0 + Duration::from_millis(100));
        let p0 = sp.value();
        let vel0 = sp.vel;
        assert!(vel0 > 0.0);
        // 展开途中反向：位置连续、速度保持正向一小段时间后才折返，不瞬间重置
        sp.set_target(0.0);
        assert_eq!(sp.value(), p0);
        sp.advance(t0 + Duration::from_millis(106));
        assert!(sp.value() >= p0 - 1e-4, "reverse should ease out, not snap back: {} -> {}", p0, sp.value());
        assert!(sp.vel > 0.0, "velocity must remain continuous right after retarget");
        // 折返后一路回到 0 并停稳
        sp.advance(t0 + Duration::from_millis(200));
        let mid = sp.value();
        assert!(mid > 0.0 && mid < p0, "mid={}", mid);
        sp.advance(t0 + Duration::from_millis(520));
        assert_eq!(sp.value(), 0.0);
        assert!(!sp.is_active());
    }

    #[test]
    fn spring_rapid_toggle_is_interruptible() {
        let t0 = Instant::now();
        let mut sp = Spring::new(28.0, 0.0);
        for (i, target) in [1.0, 0.0, 1.0, 0.0, 1.0].into_iter().enumerate() {
            sp.set_target(target);
            let base = t0 + Duration::from_millis(40 * i as u64);
            sp.advance(base);
            sp.advance(base + Duration::from_millis(25));
            let v = sp.value();
            assert!((0.0..=1.0).contains(&v));
        }
        sp.set_target(1.0);
        sp.advance(t0 + Duration::from_secs(1));
        assert!(sp.value() > 0.99, "value={}", sp.value());
        sp.advance(t0 + Duration::from_secs(1) + Duration::from_millis(300));
        assert_eq!(sp.value(), 1.0);
        assert!(!sp.is_active());
    }
}