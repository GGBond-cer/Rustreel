//! 插帧送显节奏纯策略（无 GPU / 无窗口依赖，生产代码与自检共用同一份实现）。
//!
//! 核心目标（v1.0.39）：
//!   1. **输出帧率必须严格整除面板刷新率**：`out_hz = display_hz / k`（k 为正整数），
//!      这样每一帧固定占用 k 个 vblank，不存在 N/N+1 交替；
//!   2. **输出帧率不超过 120fps**：取不超过 120 的最大整除点，
//!      `out_hz = display_hz / ceil(display_hz / 120)`；
//!   3. **不再要求「源帧率整数倍」**：源帧可以是 24/25/30/50/60fps 任意值，
//!      合成帧按输出时隙网格用任意 `t` 生成（`plan_pair_slots` 做相位累加）。
//!
//! 例：60→60、75→75、90→90、100→100、120→120、144→72、165→82.5、180→90、
//!     240→120、360→120、59.94→59.94、119.88→119.88。

/// 输出帧率上限（与旧版 target 上限一致）。
pub const MAX_OUT_HZ: f32 = 120.0;
/// 手动档选项的最小输出帧率；低于该值体验太差，不列为可选项。
/// 45fps 是 180Hz（k=4）与 90Hz（k=2）的标准整数分频点，且 30fps 源经相位网格可等距均匀输出。
pub const MIN_MANUAL_OUT_HZ: f32 = 45.0;
/// 预算降档阶梯允许的最低输出帧率。
pub const MIN_LADDER_OUT_HZ: f32 = 30.0;
/// 判断「面板 ÷ 帧率是否为整数」时的相对容差（吸收 59.94/119.88）。
pub const REFRESH_TOL: f32 = 0.005;

/// 判断「面板刷新率 ÷ 帧率」是否为正整数（允许 0.5% 误差，吸收 EDID 的 59.94/119.88）。
pub fn refresh_divides(display_hz: f32, fps: f32) -> bool {
    if !(display_hz.is_finite() && fps.is_finite() && display_hz > 0.0 && fps > 0.0) {
        return false;
    }
    let ratio = display_hz / fps;
    let nearest = ratio.round();
    if nearest < 1.0 {
        return false;
    }
    (ratio - nearest).abs() / nearest <= REFRESH_TOL
}

/// 面板刷新率对应的「每帧占用 vblank 数」；不整除返回 None。
pub fn vblank_multiple(display_hz: f32, out_hz: f32) -> Option<u32> {
    if !refresh_divides(display_hz, out_hz) {
        return None;
    }
    let k = (display_hz / out_hz).round();
    if k >= 1.0 && k <= 16.0 {
        Some(k as u32)
    } else {
        None
    }
}

/// 自动档输出帧率：不超过 120fps 的最大「面板整数分频点」。
///
/// `out_hz = display_hz / ceil(display_hz / 120)`。
/// 面板异常（非有限值或 < 48Hz）返回 0，表示不建议开启插帧。
pub fn auto_output_hz(display_hz: f32) -> f32 {
    if !(display_hz.is_finite() && display_hz >= 48.0 && display_hz <= 1000.0) {
        return 0.0;
    }
    let k = (display_hz / MAX_OUT_HZ).ceil().max(1.0);
    display_hz / k
}

/// 手动档可选项：面板的整数分频点里落在 `[45, 120]` 的输出帧率，按从高到低最多 3 个。
///
/// 例：144→[72, 48]；165→[82.5, 55]；180→[90, 60, 45]；90→[90, 45]；240→[120, 80, 60]；
///     100→[100, 50]；120→[120, 60]；60→[60]；75→[75]。
pub fn manual_output_options(display_hz: f32) -> ([f32; 3], usize) {
    let mut out = [0.0f32; 3];
    let mut n = 0usize;
    if !(display_hz.is_finite() && display_hz >= 24.0) {
        return (out, 0);
    }
    let kmax = ((display_hz / MIN_MANUAL_OUT_HZ).ceil() as u32 + 2).min(24);
    for k in 1..=kmax {
        let cand = display_hz / k as f32;
        if cand < MIN_MANUAL_OUT_HZ - 0.01 || cand > MAX_OUT_HZ + 0.01 {
            continue;
        }
        if !refresh_divides(display_hz, cand) {
            continue;
        }
        // 去重（浮点除法可能产生 1e-6 级差异）
        if out[..n].iter().any(|v| (v - cand).abs() < 0.05) {
            continue;
        }
        out[n] = cand;
        n += 1;
        if n == out.len() {
            break;
        }
    }
    (out, n)
}

/// 预算不足时的下一档整除输出（严格低于 `from_hz`，仍整除面板，且 ≥ 30fps）。
pub fn ladder_down(display_hz: f32, from_hz: f32) -> Option<f32> {
    if !(display_hz.is_finite() && display_hz > 0.0 && from_hz.is_finite() && from_hz > 0.0) {
        return None;
    }
    let kmax = (display_hz / MIN_LADDER_OUT_HZ).floor().max(1.0) as u32;
    for k in 1..=kmax.min(24) {
        let cand = display_hz / k as f32;
        if cand > MAX_OUT_HZ + 0.01 || cand >= from_hz - 0.05 {
            continue;
        }
        if cand < MIN_LADDER_OUT_HZ - 0.01 {
            continue;
        }
        if refresh_divides(display_hz, cand) {
            return Some(cand);
        }
    }
    None
}

/// 把用户选择解析为输出帧率（`choice`：0=自动，1..=3 = `manual_output_options` 的档位）。
/// `step` 为预算降档阶梯步数（0=不降档）。返回 0 表示面板异常不建议插帧。
pub fn resolve_output_hz(display_hz: f32, choice: u8, step: u8) -> f32 {
    let auto = auto_output_hz(display_hz);
    let mut out = if choice == 0 {
        auto
    } else {
        let (opts, cnt) = manual_output_options(display_hz);
        let idx = choice as usize;
        if idx >= 1 && idx <= cnt {
            opts[idx - 1]
        } else {
            auto
        }
    };
    for _ in 0..step {
        match ladder_down(display_hz, out) {
            Some(next) => out = next,
            None => break,
        }
    }
    out
}

/// v1.0.91：跨屏手动档映射——把 `from_hz` 就近映射到 `panel_hz` 的合法手动档。
///
/// 用**对数距离**而不是线性距离：60→72 与 90→72 在感知上是倍率关系，
/// 线性距离会把高档位系统性拉向低档。面板无合法档时返回 None。
///
/// 这是「首次进入某屏」的一次性映射；之后该屏的档位由调用方按屏记住
/// （见 `shell::manual_hz_by_mon`），否则 180→144→180 往返会把 90 漂移成 60。
pub fn nearest_manual_hz(panel_hz: f32, from_hz: f32) -> Option<f32> {
    let (opts, cnt) = manual_output_options(panel_hz);
    if cnt == 0 {
        return None;
    }
    if !(from_hz.is_finite() && from_hz > 0.0) {
        return Some(opts[0]);
    }
    let lf = from_hz.ln();
    let mut best = opts[0];
    let mut best_d = (opts[0].ln() - lf).abs();
    for i in 1..cnt {
        let d = (opts[i].ln() - lf).abs();
        if d < best_d {
            best_d = d;
            best = opts[i];
        }
    }
    Some(best)
}

/// v1.0.91：把手动档的**输出帧率**换算成某面板的 choice 索引（1..=3）；无匹配返回 0（自动）。
///
/// 跨屏不能直接沿用 choice 索引：180Hz 的 idx1=90、144Hz 的 idx1=72，索引语义跨面板会漂移。
pub fn choice_for_output_hz(panel_hz: f32, want_hz: f32) -> u8 {
    if !(want_hz.is_finite() && want_hz > 0.0) {
        return 0;
    }
    let (opts, cnt) = manual_output_options(panel_hz);
    for i in 0..cnt {
        if (opts[i] - want_hz).abs() < 0.6 {
            return (i + 1) as u8;
        }
    }
    0
}

/// v1.0.94：档位基准判定所需的实测合成时钟最少样本时长（秒）。
///
/// `VblankReport.clock_hz` 是 `ΣΔPresentRefreshCount / ΣΔt` 的累计平均，0.25s 窗口累加一次。
/// 实测：累计 1s 时抖动可达 ±5Hz（179~184 乱跳），累计 2s 起稳定在 ±1Hz。
/// 取 2.0s 作为「样本充足」阈值——足够快（跨屏后 2 秒内跟上新基准），也足够稳。
pub const CLOCK_MIN_SECS: f64 = 2.0;

/// v1.0.94：实测合成时钟与标称刷新率的可接受相对偏差。
///
/// 实测正常值 179.2~180.3（±0.5%），高负载时会被抬到 183~196（+2%~9%）。
/// 超过 1.5% 视为测量不可信（受后台 CPU 抢占影响），退回标称值。
/// 取 1.5% 而不是 2%：实测出现过 183.0（+1.67%）被误判为可信、进而把基准改成 183
/// 并算出 91.5→92 这种非整档（日志 `pacing base 180 -> 183 Hz`），必须挡掉。
pub const CLOCK_TOLERANCE: f32 = 0.015;

/// v1.0.94：档位基准 = DWM 实际合成时钟。
///
/// 背景（v1.0.93 实测结论）：Win11 DWM **按最高刷新率屏合成**，不是按窗口所在屏。
/// 主屏 180Hz + 副屏 144Hz 时，副屏窗口的 swapchain 也跑在 180Hz 合成时钟上。
/// 因此档位必须按 180 推导（自动 90、手动 90/60），按 144 推 72 会得到 180/72=2.5 的
/// 非整数倍，反而制造 N/N+1 交替并把 present_rate 压低。
///
/// 判定顺序：
///   1. 实测样本充足（`clock_secs >= CLOCK_MIN_SECS`）+ 值可信（偏离最高标称 ≤1.5%）
///      + **能吸附到已知面板值** → 用吸附后的实测值；
///   2. 否则回退到「标称刷新率中的最高值」（= 启动初期 DWM 必然按最高屏合成）；
///   3. 两者都拿不到（异常）→ 用窗口所在屏标称值兜底。
///
/// 为什么要求「能吸附到已知面板值」：若实测落在两个已知值之间（如 183），
/// 直接采用会推出 91.5 这种非整档，违反「档位必须整除面板」的前提。
pub fn pacing_base_hz(
    window_panel_hz: f32,
    max_panel_hz: f32,
    measured_clock_hz: f32,
    measured_secs: f64,
) -> f32 {
    // 1. 实测优先：样本足够 + 值在合理范围 + 与最高标称值偏差在容差内 + 可吸附到已知面板值。
    if measured_secs >= CLOCK_MIN_SECS
        && measured_clock_hz.is_finite()
        && measured_clock_hz >= 20.0
        && measured_clock_hz <= 500.0
    {
        let ref_hz = if max_panel_hz.is_finite() && max_panel_hz >= 20.0 {
            max_panel_hz
        } else {
            window_panel_hz
        };
        let dev = if ref_hz > 0.0 {
            (measured_clock_hz - ref_hz).abs() / ref_hz
        } else {
            0.0
        };
        if dev <= CLOCK_TOLERANCE {
            let snapped = snap_hz(measured_clock_hz);
            // 只有吸附成功（落在某个已知面板值上）才采用；否则说明实测值不可信。
            if (snapped - measured_clock_hz).abs() <= 0.75 && snapped != measured_clock_hz {
                return snapped;
            }
            // 实测值本身就是一个已知面板值（如恰好 180.0）→ 直接采用。
            if KNOWN_PANEL_HZ.iter().any(|&k| (k - measured_clock_hz).abs() < 0.05) {
                return measured_clock_hz;
            }
        }
    }
    // 2. 回退：最高标称刷新率（启动初期 DWM 按最高屏合成）。
    if max_panel_hz.is_finite() && max_panel_hz >= 20.0 {
        return max_panel_hz;
    }
    // 3. 兜底：窗口所在屏标称值。
    window_panel_hz
}

/// 常见面板标称刷新率（含 59.94/119.88 这类 EDID 值）。`snap_hz` 只吸附到这些值。
const KNOWN_PANEL_HZ: [f32; 18] = [
    24.0, 30.0, 48.0, 50.0, 59.94, 60.0, 72.0, 75.0, 90.0, 100.0, 119.88, 120.0, 144.0, 165.0,
    180.0, 240.0, 360.0, 480.0,
];

/// 把实测合成时钟吸附到**已知面板刷新率**（179.5→180、143.8→144、119.9→119.88）。
///
/// 为什么不用「四舍五入到任意整数」：`179.5` 与 `82.5` 到相邻整数的距离都是 0.5，
/// 对称阈值无法同时做到「179.5→180」和「82.5 不被改成 83」。而实测输入永远是
/// **面板刷新率**（DWM 合成时钟 = 某台显示器的刷新率），吸附到已知面板值即可。
/// 吸附半径 0.75Hz：覆盖实测抖动（179.2~180.3），又不会跨档误吸。
pub fn snap_hz(hz: f32) -> f32 {
    if !hz.is_finite() || hz <= 0.0 {
        return hz;
    }
    let mut best = hz;
    let mut best_d = 0.75f32;
    for &k in KNOWN_PANEL_HZ.iter() {
        let d = (hz - k).abs();
        if d <= best_d {
            best_d = d;
            best = k;
        }
    }
    best
}

/// 当前源帧率下用户实际看到的输出帧率（用于 UI 显示，必须与调度一致）。
///
/// 当源帧率未知（`src_fps <= 1`）时返回策略输出；当输出不高于源帧率（不插帧，直接显示真实帧）
/// 时返回源帧率本身。
pub fn actual_output_hz(out_hz: f32, src_fps: f32) -> f32 {
    if out_hz <= 0.0 {
        return 0.0;
    }
    if src_fps.is_finite() && src_fps > 1.0 && src_fps < 240.0 && out_hz <= src_fps * 1.02 {
        src_fps
    } else {
        out_hz
    }
}

/// 格式化帧率显示：整数不带小数，非整数保留 1 位；59.94/119.88 这类贴整数值显示为整数。
pub fn format_hz(hz: f32) -> String {
    if !hz.is_finite() || hz <= 0.0 {
        return "-".to_string();
    }
    let r = hz.round();
    if (hz - r).abs() < 0.04 {
        format!("{:.0}", r)
    } else {
        let s = format!("{:.2}", hz);
        let s = s.trim_end_matches('0').trim_end_matches('.').to_string();
        s
    }
}

/// 一个源帧间隔内的单个输出时隙。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PairSlot {
    /// 相对源帧到达时刻的偏移，单位=输出时隙（0.0 表示该源帧到达的瞬间）。
    pub offset_slots: f64,
    /// 合成时刻 t ∈ [0, 1)，对应当前 A→B 帧对。
    pub t: f32,
}

/// 生成「当前源帧间隔内」的输出时隙（相位累加网格，支持任意非整数倍率）。
///
/// `ratio = out_hz / src_fps`（每源帧间隔平均输出槽数），`phase ∈ [0,1)` 为上一对帧
/// 遗留的相位（首对从 0 开始）。返回：(时隙列表, 本对有效数, 下一对相位)。
///
/// 例：ratio=2.4（144Hz / 30fps）：5 对帧依次输出 3,2,3,2,2 个槽，共 12 槽 = 2.4/对；
/// 时隙在全局时间轴严格等距（间隔恒为 `1/out_hz`）。
pub fn plan_pair_slots(ratio: f64, phase: f64) -> ([PairSlot; 8], usize, f64) {
    let mut out = [PairSlot { offset_slots: 0.0, t: 0.0 }; 8];
    if !(ratio.is_finite() && ratio > 0.0) {
        return (out, 0, 0.0);
    }
    let ratio = ratio.min(7.5);
    let phase = if phase.is_finite() { phase.rem_euclid(1.0) } else { 0.0 };
    let mut off = if phase <= 1e-9 { 0.0 } else { 1.0 - phase };
    let mut n = 0usize;
    while off < ratio - 1e-9 && n < out.len() {
        let t = (off / ratio).clamp(0.0, 0.999_999) as f32;
        out[n] = PairSlot { offset_slots: off, t };
        n += 1;
        off += 1.0;
    }
    let next_phase = (phase + ratio).fract();
    (out, n, next_phase)
}

/// v1.1.1：光流不可信判定（快速运动追不上 → 本对跳过合成、回退真实帧）。
///
/// `raw_avg` / `comp_avg` 来自 cs_cut 同一次扫描（0..255 亮度域）：
/// `raw_avg = mean|A-B|`，`comp_avg = mean|A(x)-B(x+mv)|`（前向 warp 残差）。
/// 光流可靠时 warp 能解释掉大部分帧差（comp/raw 0.2~0.7）；位移超出预测邻域
/// 后 mv 是错场、残余≈原始帧差（comp/raw→1），此时合成帧必然撕裂/涂抹。
/// 两个条件同时满足才判不可信：
/// 1) `raw_avg >= min_raw`：确实有明显运动（近静止帧 raw≈2~6 时比值被噪声抬到 1+，不能算）；
/// 2) `comp_avg >= raw_avg * min_ratio`：warp 没把残差压下去。
pub fn flow_unreliable(raw_avg: f32, comp_avg: f32, min_raw: f32, min_ratio: f32) -> bool {
    if raw_avg.is_nan() || comp_avg.is_nan() {
        return false;
    }
    raw_avg >= min_raw && comp_avg >= raw_avg * min_ratio
}

/// v1.1.1：光流不可信判定阈值（生产 shell.rs 与离线 interp-video 自检共用）。
/// 标定：1080p 30fps 舞蹈快动作段 9 对帧 GPU 实测 ratio（comp/raw）
/// 0.49/0.67（正常）→ 0.78/0.82/0.85/0.86/0.82（追不上，合成帧撕裂）→ 0.74/0.68；
/// 近静止段 raw 4~6、ratio 可到 1+，由 MIN_RAW 排除。
pub const FLOW_UNRELIABLE_MIN_RAW: f32 = 8.0;
pub const FLOW_UNRELIABLE_MIN_RATIO: f32 = 0.75;

pub fn sparse_gap_hold_due(remain_us: f64, slot_us: f64) -> bool {
    remain_us.is_finite() && slot_us.is_finite() && slot_us > 0.0 && remain_us > slot_us * 1.5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_table_is_divisor_based() {
        let cases: &[(f32, f32)] = &[
            (59.94, 59.94),
            (60.0, 60.0),
            (75.0, 75.0),
            (90.0, 90.0),
            (100.0, 100.0),
            (119.88, 119.88),
            (120.0, 120.0),
            (144.0, 72.0),
            (165.0, 82.5),
            (180.0, 90.0),
            (240.0, 120.0),
            (360.0, 120.0),
        ];
        for &(panel, want) in cases {
            let out = auto_output_hz(panel);
            assert!((out - want).abs() < 0.05, "panel {panel} -> {out}, want {want}");
            assert!(vblank_multiple(panel, out).is_some(), "panel {panel} out {out} not integral vblank");
            assert!(out <= MAX_OUT_HZ + 0.01);
            assert!(out <= panel * 1.002);
        }
        assert_eq!(auto_output_hz(20.0), 0.0);
        assert_eq!(auto_output_hz(f32::NAN), 0.0);
    }

    #[test]
    fn manual_options_all_divide_panel() {
        for &panel in &[59.94f32, 60.0, 75.0, 90.0, 100.0, 119.88, 120.0, 144.0, 165.0, 180.0, 240.0, 360.0] {
            let (opts, cnt) = manual_output_options(panel);
            assert!(cnt >= 1, "panel {panel} has no manual option");
            for &o in &opts[..cnt] {
                assert!(vblank_multiple(panel, o).is_some(), "panel {panel} manual {o}");
                assert!(o <= MAX_OUT_HZ + 0.01);
                assert!(o >= MIN_MANUAL_OUT_HZ - 0.01);
            }
            for i in 1..=cnt {
                let out = resolve_output_hz(panel, i as u8, 0);
                assert!(vblank_multiple(panel, out).is_some());
            }
        }
        let (o, n) = manual_output_options(144.0);
        assert_eq!(n, 2);
        assert!((o[0] - 72.0).abs() < 0.01 && (o[1] - 48.0).abs() < 0.01);
        let (o, n) = manual_output_options(240.0);
        assert_eq!(n, 3);
        assert!((o[0] - 120.0).abs() < 0.01 && (o[1] - 80.0).abs() < 0.01 && (o[2] - 60.0).abs() < 0.01);
        let (o, n) = manual_output_options(165.0);
        assert_eq!(n, 2);
        assert!((o[0] - 82.5).abs() < 0.01 && (o[1] - 55.0).abs() < 0.01);
        // 180Hz 整数分频档：90(k=2)、60(k=3)、45(k=4)，存量 idx1/idx2 含义不变，45 为新增 idx3
        let (o180, n180) = manual_output_options(180.0);
        assert_eq!(n180, 3, "180Hz 应提供 [90, 60, 45] 三档手动输出");
        assert!((o180[0] - 90.0).abs() < 0.01 && (o180[1] - 60.0).abs() < 0.01 && (o180[2] - 45.0).abs() < 0.01);
        assert_eq!(vblank_multiple(180.0, 45.0), Some(4));
        assert!((resolve_output_hz(180.0, 3, 0) - 45.0).abs() < 0.01);
        // 90Hz 面板 45(k=2) 同为整数分频；120/144Hz 不能整除出 45，绝不硬塞
        assert_eq!(choice_for_output_hz(180.0, 45.0), 3);
        assert_eq!(choice_for_output_hz(90.0, 45.0), 2);
        assert_eq!(choice_for_output_hz(120.0, 45.0), 0);
        assert_eq!(choice_for_output_hz(144.0, 45.0), 0);
    }

    #[test]
    fn ladder_down_stays_integral_and_decreasing() {
        for &panel in &[100.0f32, 120.0, 144.0, 165.0, 180.0, 240.0, 360.0] {
            let mut cur = auto_output_hz(panel);
            let mut steps = 0;
            while let Some(n) = ladder_down(panel, cur) {
                assert!(n < cur - 0.04);
                assert!(vblank_multiple(panel, n).is_some(), "panel {panel} ladder {n}");
                assert!(n >= MIN_LADDER_OUT_HZ - 0.01);
                cur = n;
                steps += 1;
                assert!(steps < 32);
            }
        }
    }

    #[test]
    fn plan_slots_is_uniform_grid_for_many_sources() {
        let cases: &[(f32, f32)] = &[
            (144.0, 30.0), (165.0, 30.0), (180.0, 30.0), (75.0, 30.0), (100.0, 30.0),
            (144.0, 24.0), (120.0, 25.0), (60.0, 24.0), (180.0, 60.0), (240.0, 60.0),
            (120.0, 30.0), (240.0, 24.0), (360.0, 25.0), (165.0, 25.0), (180.0, 24.0),
        ];
        for &(panel, src) in cases {
            let out = auto_output_hz(panel);
            assert!(vblank_multiple(panel, out).is_some());
            let ratio = out as f64 / src as f64;
            assert!(ratio > 1.0);
            let src_dt = 1.0 / src as f64;
            let slot_dt = 1.0 / out as f64;
            let pairs = 60usize;
            let mut phase = 0.0f64;
            let mut times: Vec<f64> = Vec::new();
            for k in 0..pairs {
                let t_k = k as f64 * src_dt;
                let (slots, n, next) = plan_pair_slots(ratio, phase);
                assert!(n >= 1, "panel {panel} src {src}: empty pair");
                let mut prev_t = -1.0f32;
                for s in &slots[..n] {
                    assert!(s.t >= 0.0 && s.t < 1.0);
                    assert!(s.t > prev_t, "panel {panel} src {src}: t must increase within a pair");
                    prev_t = s.t;
                    times.push(t_k + s.offset_slots * slot_dt);
                }
                phase = next;
            }
            let expect_n = (pairs as f64 * ratio).round() as usize;
            assert!(
                (times.len() as i32 - expect_n as i32).abs() <= 1,
                "panel {panel} src {src}: slots {} vs expect {expect_n}",
                times.len()
            );
            for w in times.windows(2) {
                let d = w[1] - w[0];
                assert!(
                    (d - slot_dt).abs() < 2e-6,
                    "panel {panel} src {src}: grid gap {:.6}ms vs slot {:.6}ms",
                    d * 1000.0,
                    slot_dt * 1000.0
                );
            }
        }
    }

    #[test]
    fn legacy_broken_configs_are_detected() {
        // 旧自动档在 144Hz 下实际输出 60fps：144/60=2.4，不是整数 vblank
        assert_eq!(vblank_multiple(144.0, 60.0), None);
        assert_eq!(vblank_multiple(165.0, 60.0), None);
        assert_eq!(vblank_multiple(144.0, 72.0), Some(2));
        assert_eq!(vblank_multiple(180.0, 90.0), Some(2));
    }

    #[test]
    fn actual_output_respects_real_source_fps() {
        assert!((actual_output_hz(72.0, 30.0) - 72.0).abs() < 0.01);
        assert!((actual_output_hz(72.0, 24.0) - 72.0).abs() < 0.01);
        assert!((actual_output_hz(60.0, 60.0) - 60.0).abs() < 0.01);
        assert!((actual_output_hz(60.0, 120.0) - 120.0).abs() < 0.01);
        // 未知源帧率时显示策略值
        assert!((actual_output_hz(82.5, 0.0) - 82.5).abs() < 0.01);
    }

    #[test]
    fn format_hz_examples() {
        assert_eq!(format_hz(60.0), "60");
        assert_eq!(format_hz(72.0), "72");
        assert_eq!(format_hz(82.5), "82.5");
        assert_eq!(format_hz(59.94), "59.94");
        assert_eq!(format_hz(119.88), "119.88");
        assert_eq!(format_hz(41.25), "41.25");
    }

    /// v1.0.91：跨屏手动档映射（评审 §2.3）。180Hz 主屏 ↔ 144Hz 副屏。
    /// 45fps 手动档（180Hz/90Hz 整数分频 k=4 / k=2）：30/25/24fps 源下输出时隙与内容时间戳严格等距同步。
    #[test]
    fn out45_grid_uniform_and_content_pts_synced() {
        for &panel in &[180.0f32, 90.0] {
            assert!(vblank_multiple(panel, 45.0).is_some(), "panel {panel} 45Hz 必须整除 vblank");
            let choice = choice_for_output_hz(panel, 45.0);
            assert!(choice >= 1, "panel {panel} 应提供手动 45fps 选项");
            let out = resolve_output_hz(panel, choice, 0);
            assert!((out - 45.0).abs() < 0.01, "resolve choice={choice} -> {out}, want 45");

            for &src in &[24.0f64, 25.0, 30.0] {
                let ratio = out as f64 / src;
                let src_dt = 1.0 / src;
                let slot_dt = 1.0 / out as f64;
                let mut phase = 0.0f64;
                let mut present_t = Vec::new();
                let mut content_t = Vec::new();
                for k in 0..200usize {
                    let t_k = k as f64 * src_dt;
                    let (slots, n, next) = plan_pair_slots(ratio, phase);
                    assert!(n >= 1);
                    for s in &slots[..n] {
                        present_t.push(t_k + s.offset_slots * slot_dt);
                        content_t.push(t_k + s.t as f64 * src_dt);
                    }
                    phase = next;
                }
                for i in 1..present_t.len() {
                    let dp = (present_t[i] - present_t[i - 1]) - slot_dt;
                    assert!(dp.abs() < 1e-6, "panel {panel} src {src}: 送显间隔偏离 22.22ms: {dp}");
                }
                for i in 0..present_t.len() {
                    // 内容时间戳与送显墙钟严格对齐（无 3:2 pulldown 抖动、无音画偏移）
                    assert!((content_t[i] - present_t[i]).abs() < 1e-3, "panel {panel} src {src}: 内容时间偏移 idx={i} diff={}", content_t[i] - present_t[i]);
                }
            }
        }
        // 源帧率高于 45fps（如 60fps 源）时 actual_output_hz 如实显示源帧率（不插帧回退）
        assert!((actual_output_hz(45.0, 60.0) - 60.0).abs() < 0.01);
        assert!((actual_output_hz(45.0, 30.0) - 45.0).abs() < 0.01);
        // 预算阶梯从 45 继续向下仍整除面板且严格递减
        assert!(vblank_multiple(180.0, ladder_down(180.0, 45.0).unwrap()).is_some());
    }

    #[test]
    fn nearest_manual_maps_across_panels_by_log_distance() {
        // 180→[90,60]，144→[72,48]
        assert_eq!(nearest_manual_hz(144.0, 90.0), Some(72.0));
        assert_eq!(nearest_manual_hz(144.0, 60.0), Some(72.0));
        assert_eq!(nearest_manual_hz(180.0, 72.0), Some(60.0));
        // 对数距离：90→72（比值 1.25）比 90→48（1.875）近
        assert_eq!(nearest_manual_hz(144.0, 100.0), Some(72.0));
        // 非法输入回退首档；无合法档返回 None
        assert_eq!(nearest_manual_hz(144.0, 0.0), Some(72.0));
        assert_eq!(nearest_manual_hz(10.0, 60.0), None);
    }

    /// v1.0.91：输出帧率 → 面板 choice 索引（跨面板索引语义不同，必须按帧率换算）。
    #[test]
    fn choice_for_output_matches_panel_tiers() {
        assert_eq!(choice_for_output_hz(180.0, 90.0), 1); // 180 → idx1 = 90
        assert_eq!(choice_for_output_hz(180.0, 60.0), 2); // 180 → idx2 = 60
        assert_eq!(choice_for_output_hz(144.0, 72.0), 1); // 144 → idx1 = 72
        assert_eq!(choice_for_output_hz(144.0, 48.0), 2); // 144 → idx2 = 48
        // 该面板没有的帧率 → 自动（0），绝不硬塞一个不整除的值
        assert_eq!(choice_for_output_hz(144.0, 90.0), 0);
        assert_eq!(choice_for_output_hz(180.0, 72.0), 0);
        assert_eq!(choice_for_output_hz(180.0, 0.0), 0);
    }

    /// v1.0.91：往返稳定性——只靠「就近映射」会漂移，这是选择「按屏记住」的直接理由。
    #[test]
    fn naive_remap_drifts_but_memo_does_not() {
        // 只做就近映射：180 选 90 → 144 映 72 → 回 180 映 60（漂移，不可接受）
        let a = nearest_manual_hz(144.0, 90.0).unwrap();
        assert_eq!(a, 72.0);
        let b = nearest_manual_hz(180.0, a).unwrap();
        assert_eq!(b, 60.0, "纯就近映射必然把 90 漂成 60");

        // 按屏记住：每屏各记一份输出帧率，往返恒定
        use std::collections::HashMap;
        let mut memo: HashMap<&str, f32> = HashMap::new();
        let mut enter = |dev: &'static str, panel: f32, cur: f32| -> f32 {
            if let Some(v) = memo.get(dev) {
                *v
            } else {
                let v = nearest_manual_hz(panel, cur).unwrap_or(0.0);
                memo.insert(dev, v);
                v
            }
        };
        let mut v = 90.0f32;
        for _ in 0..5 {
            v = enter("P180", 180.0, v);
            assert_eq!(v, 90.0);
            v = enter("S144", 144.0, v);
            assert_eq!(v, 72.0);
        }
        v = enter("P180", 180.0, v);
        assert_eq!(v, 90.0, "按屏记住后往返不漂移");
    }

    /// v1.0.94：档位基准 = DWM 实测合成时钟；样本不足回退最高屏标称值。
    #[test]
    fn pacing_base_prefers_measured_clock_then_falls_back() {
        // 1. 启动初期无样本（clock_secs=0）→ 回退最高标称 180，绝不按窗口屏 144 推 72
        assert_eq!(pacing_base_hz(144.0, 180.0, 0.0, 0.0), 180.0);
        // 2. 样本不足（<2s）→ 仍回退 180
        assert_eq!(pacing_base_hz(144.0, 180.0, 179.6, 1.9), 180.0);
        // 3. 样本充足且可信 → 用实测值并贴整数档（179.5 → 180）
        assert_eq!(pacing_base_hz(144.0, 180.0, 179.5, 30.0), 180.0);
        assert_eq!(pacing_base_hz(144.0, 180.0, 180.3, 30.0), 180.0);
        // 4. 实测偏离最高标称 >1.5%（高负载噪声）→ 判为不可信，退回 180
        assert_eq!(pacing_base_hz(144.0, 180.0, 190.0, 30.0), 180.0);
        // 4b. 实测 183.0（+1.67%，实测复现过的误判点）→ 退回 180，绝不产生 183 基准
        assert_eq!(pacing_base_hz(144.0, 180.0, 183.0, 30.0), 180.0);
        // 4c. 实测 182.5（+1.4%，容差内但不在已知面板值上）→ 吸附失败，退回 180
        assert_eq!(pacing_base_hz(144.0, 180.0, 182.5, 30.0), 180.0);
        // 5. 单屏 60Hz 机器实测 59.8 → 吸附到最近的已知面板值 59.94（EDID 常见值，差 0.14）
        assert_eq!(pacing_base_hz(60.0, 60.0, 59.8, 30.0), 59.94);
        // 6. 最高标称缺失（枚举失败）→ 用窗口屏标称兜底
        assert_eq!(pacing_base_hz(144.0, 0.0, 0.0, 0.0), 144.0);
        // 7. 实测为 144（合成时钟真的按窗口屏时）也能正确采用
        assert_eq!(pacing_base_hz(144.0, 144.0, 143.8, 30.0), 144.0);
    }

    /// v1.0.94：snap_hz 吸附到已知面板刷新率，179.5→180 且 82.5 不被改成 83。
    #[test]
    fn snap_hz_keeps_real_fractional_refresh() {
        assert_eq!(snap_hz(179.5), 180.0);
        assert_eq!(snap_hz(180.3), 180.0);
        assert_eq!(snap_hz(143.8), 144.0);
        assert_eq!(snap_hz(119.9), 119.88); // EDID 值优先（差 0.02 < 差 0.1）
        assert_eq!(snap_hz(59.94), 59.94);
        // 82.5 不在白名单里，但 82.5 是 165 面板的派生档；实测输入是面板值 165，
        // 所以这里断言「不被强行改成 83」
        assert_eq!(snap_hz(82.5), 82.5);
        assert_eq!(snap_hz(165.0), 165.0);
        assert_eq!(snap_hz(0.0), 0.0);
    }

    /// v1.0.94：副屏预期——档位基准 180 时，副屏与主屏档位完全一致（自动 90 / 手动 90、60）。
    #[test]
    fn secondary_panel_gets_same_tiers_as_main_on_180_base() {
        // 主屏基准 180
        assert_eq!(auto_output_hz(180.0), 90.0);
        let (m_opts, m_cnt) = manual_output_options(180.0);
        assert_eq!(&m_opts[..m_cnt], &[90.0, 60.0, 45.0]);
        // 副屏（窗口屏 144）在 180 基准下：档位与主屏一致，而不是 72/48
        let base = pacing_base_hz(144.0, 180.0, 179.5, 30.0);
        assert_eq!(base, 180.0);
        assert_eq!(auto_output_hz(base), 90.0);
        let (s_opts, s_cnt) = manual_output_options(base);
        assert_eq!(&s_opts[..s_cnt], &[90.0, 60.0, 45.0]);
        // 手动 60 在 180 基准下整除（k=3），不会 N/N+1
        assert_eq!(vblank_multiple(base, 60.0), Some(3));
        assert_eq!(vblank_multiple(base, 45.0), Some(4));
        assert_eq!(vblank_multiple(base, 90.0), Some(2));
    }

    /// v1.1.1：光流不可信判定 —— 用 1080p 舞蹈片段实测的 GPU 统计标定。
    #[test]
    fn flow_unreliable_flags_fast_motion_only() {
        const MIN_RAW: f32 = 8.0;
        const MIN_RATIO: f32 = 0.75;
        // 正常慢动作（start=30 实测 pair00/01）：warp 解释掉一半帧差 → 可插帧
        assert!(!flow_unreliable(5.5, 2.7, MIN_RAW, MIN_RATIO));
        assert!(!flow_unreliable(5.3, 3.6, MIN_RAW, MIN_RATIO));
        // 快速舞蹈段（pair03~06 实测）：raw 大且 warp 残差 ≈ 原始帧差 → 判不可信
        assert!(flow_unreliable(15.5, 12.7, MIN_RAW, MIN_RATIO));
        assert!(flow_unreliable(19.1, 16.2, MIN_RAW, MIN_RATIO));
        assert!(flow_unreliable(15.7, 13.5, MIN_RAW, MIN_RATIO));
        assert!(flow_unreliable(11.7, 9.6, MIN_RAW, MIN_RATIO));
        // 同场景速度回落（pair07/08）：ratio 0.74/0.68 未越线 → 恢复插帧
        assert!(!flow_unreliable(9.2, 6.7, MIN_RAW, MIN_RATIO));
        assert!(!flow_unreliable(7.7, 5.2, MIN_RAW, MIN_RATIO));
        // 快速横摇/平移：raw 大但 warp 解释得好（ratio 0.25）→ 仍插帧
        assert!(!flow_unreliable(25.0, 6.25, MIN_RAW, MIN_RATIO));
        // 近静止帧：raw 小，即使 ratio>1 也被 min_raw 拦住（0.75s 后实测 4.4/4.5）
        assert!(!flow_unreliable(4.4, 4.5, MIN_RAW, MIN_RATIO));
        assert!(!flow_unreliable(1.6, 4.2, MIN_RAW, MIN_RATIO));
        // 边界：raw=min_raw 且 ratio=min_ratio 即触发；任一略低则不触发
        assert!(flow_unreliable(8.0, 6.0, MIN_RAW, MIN_RATIO));
        assert!(!flow_unreliable(7.99, 6.0, MIN_RAW, MIN_RATIO));
        assert!(!flow_unreliable(8.0, 5.99, MIN_RAW, MIN_RATIO));
        // 非有限值保护：NaN 不触发；+inf 残差意味着完全没补偿 → 触发
        assert!(!flow_unreliable(f32::NAN, 1.0, MIN_RAW, MIN_RATIO));
        assert!(!flow_unreliable(10.0, f32::NAN, MIN_RAW, MIN_RATIO));
        assert!(flow_unreliable(10.0, f32::INFINITY, MIN_RAW, MIN_RATIO));
    }

    #[test]
    fn sparse_gap_hold_due_only_on_wide_gaps() {
        assert!(!sparse_gap_hold_due(16_667.0, 16_667.0));
        assert!(!sparse_gap_hold_due(25_000.0, 16_667.0));
        assert!(sparse_gap_hold_due(25_001.0, 16_667.0));
        assert!(sparse_gap_hold_due(1_000_000.0, 16_667.0));
        assert!(!sparse_gap_hold_due(f64::NAN, 16_667.0));
        assert!(!sparse_gap_hold_due(100_000.0, 0.0));
        assert!(!sparse_gap_hold_due(100_000.0, f64::INFINITY));
    }
}