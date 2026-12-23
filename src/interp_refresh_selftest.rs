//! 多刷新率适配自检（v1.0.39）：直接调用生产模块 `crate::interp_policy`，不再维护独立复制的旧策略。
//!
//! 判定标准：
//!   1. **自动档严格整除**：输出 = 面板 ≤120 的最大整数分频点，`display_hz / out` 为整数 vblank；
//!   2. **手动档全部合法**：每个手动档位都整除面板、落在 [48, 120]；
//!   3. **预算阶梯不破坏整除**：`ladder_down` 每一步都仍整除面板且严格下降；
//!   4. **真实输出帧率**：源帧率 ≥ 输出时返回源帧率（不插帧），否则返回策略输出；
//!   5. **回归防护**：旧实现（30fps 源按 round(target/30) 取整数倍）在 144Hz 下输出 60fps、
//!      144/60=2.4 不整除，必须被判定为非法——若有人改回旧策略，本自检会失败。

use crate::interp_policy::{
    actual_output_hz, auto_output_hz, format_hz, ladder_down, manual_output_options,
    refresh_divides, resolve_output_hz, vblank_multiple, MAX_OUT_HZ, MIN_MANUAL_OUT_HZ,
};

/// 旧实现的实际输出帧率：目标 → round(target/30) clamp 1..4 → 30*n（仅用于回归对照）。
fn legacy_actual_output_hz(target_hz: f32) -> f32 {
    let t = if target_hz.is_finite() && target_hz > 0.0 { target_hz } else { 60.0 };
    let n = (t / 30.0).round().clamp(1.0, 4.0);
    30.0 * n
}

pub fn run() -> Result<(), String> {
    let mut failures: Vec<String> = Vec::new();
    let mut passed = 0u32;

    // 常见面板刷新率（含 EDID 的 59.94 / 119.88 变体）
    let panels: [f32; 12] = [
        59.94, 60.0, 75.0, 90.0, 100.0, 119.88, 120.0, 144.0, 165.0, 180.0, 240.0, 360.0,
    ];
    println!("[refresh] 覆盖 {} 种面板刷新率（直接调用 interp_policy）", panels.len());

    for &hz in &panels {
        let out = auto_output_hz(hz);
        let k = vblank_multiple(hz, out);
        let (opts, cnt) = manual_output_options(hz);
        println!(
            "[refresh] {:>6.2}Hz -> 自动输出 {} fps（每帧 {:?} vblank）· 手动档 {:?}",
            hz,
            format_hz(out),
            k,
            &opts[..cnt]
        );
    }

    // 1) 自动档：非 0、≤120、≤面板、严格整除（整数 vblank）
    {
        let mut bad: Vec<String> = Vec::new();
        for &hz in &panels {
            let out = auto_output_hz(hz);
            if out <= 0.0 {
                bad.push(format!("{:.2}Hz 未给出自动输出帧率", hz));
                continue;
            }
            if out > MAX_OUT_HZ + 0.01 {
                bad.push(format!("{:.2}Hz 自动输出 {:.2} 超过 120fps 上限", hz, out));
            }
            if out > hz * 1.002 {
                bad.push(format!("{:.2}Hz 自动输出 {:.2} 超过面板刷新率", hz, out));
            }
            if vblank_multiple(hz, out).is_none() {
                bad.push(format!(
                    "{:.2}Hz 自动输出 {:.2} 不能整除面板（比值 {:.4}）",
                    hz,
                    out,
                    hz / out
                ));
            }
        }
        if bad.is_empty() {
            println!("[refresh] PASS 1/6 自动档全部为面板的整数分频点（整数 vblank）");
            passed += 1;
        } else {
            failures.extend(bad);
        }
    }

    // 2) 自动档期望表（防止策略漂移成「接近 60 的任意值」）
    {
        let mut bad: Vec<String> = Vec::new();
        let cases: &[(f32, f32)] = &[
            (60.0, 60.0),
            (75.0, 75.0),
            (90.0, 90.0),
            (100.0, 100.0),
            (120.0, 120.0),
            (144.0, 72.0),
            (165.0, 82.5),
            (180.0, 90.0),
            (240.0, 120.0),
            (360.0, 120.0),
        ];
        for &(hz, want) in cases {
            let got = auto_output_hz(hz);
            if (got - want).abs() > 0.06 {
                bad.push(format!("{:.0}Hz 自动档应为 {:.1}，实际 {:.2}", hz, want, got));
            }
        }
        if bad.is_empty() {
            println!("[refresh] PASS 2/6 自动档期望表正确（144→72、165→82.5、180→90、240/360→120）");
            passed += 1;
        } else {
            failures.extend(bad);
        }
    }

    // 3) 手动档：全部整除面板、范围合法，且按索引选择能解析到对应档位
    {
        let mut bad: Vec<String> = Vec::new();
        for &hz in &panels {
            let (opts, cnt) = manual_output_options(hz);
            if cnt == 0 || cnt > 3 {
                bad.push(format!("{:.2}Hz 手动档数量 {} 不在 1..=3", hz, cnt));
                continue;
            }
            for (i, &o) in opts[..cnt].iter().enumerate() {
                if vblank_multiple(hz, o).is_none() {
                    bad.push(format!("{:.2}Hz 手动档 {:.2} 不整除面板", hz, o));
                }
                if o > MAX_OUT_HZ + 0.01 || o < MIN_MANUAL_OUT_HZ - 0.01 {
                    bad.push(format!("{:.2}Hz 手动档 {:.2} 超出 [48,120]", hz, o));
                }
                let resolved = resolve_output_hz(hz, (i + 1) as u8, 0);
                if (resolved - o).abs() > 0.01 {
                    bad.push(format!(
                        "{:.2}Hz 选档 {} 解析为 {:.2}，应为 {:.2}",
                        hz,
                        i + 1,
                        resolved,
                        o
                    ));
                }
            }
            // 越界索引必须安全回退到自动档
            let fallback = resolve_output_hz(hz, 3, 0);
            if !(fallback > 0.0 && refresh_divides(hz, fallback)) {
                bad.push(format!("{:.2}Hz 越界档位回退到非整除输出 {:.2}", hz, fallback));
            }
        }
        if bad.is_empty() {
            println!("[refresh] PASS 3/6 全部面板的手动档位均整除面板且解析一致");
            passed += 1;
        } else {
            failures.extend(bad);
        }
    }

    // 4) 预算降档阶梯：每一步都严格下降、仍整除、≥30fps
    {
        let mut bad: Vec<String> = Vec::new();
        for &hz in &panels {
            let mut cur = auto_output_hz(hz);
            let mut steps = 0;
            while let Some(next) = ladder_down(hz, cur) {
                if next >= cur - 0.04 {
                    bad.push(format!("{:.0}Hz 阶梯未下降：{:.2} -> {:.2}", hz, cur, next));
                }
                if vblank_multiple(hz, next).is_none() {
                    bad.push(format!("{:.0}Hz 阶梯 {:.2} 不整除面板", hz, next));
                }
                if next < 30.0 - 0.01 {
                    bad.push(format!("{:.0}Hz 阶梯 {:.2} 低于 30fps", hz, next));
                }
                cur = next;
                steps += 1;
                if steps > 32 {
                    bad.push(format!("{:.0}Hz 阶梯疑似死循环", hz));
                    break;
                }
            }
            // resolve_output_hz 带 step 与循环 ladder_down 等价
            let stepped = resolve_output_hz(hz, 0, 1);
            if let Some(next) = ladder_down(hz, auto_output_hz(hz)) {
                if (stepped - next).abs() > 0.01 {
                    bad.push(format!("{:.0}Hz step=1 解析 {:.2} ≠ 阶梯 {:.2}", hz, stepped, next));
                }
            }
        }
        if bad.is_empty() {
            println!("[refresh] PASS 4/6 预算降档阶梯始终位于面板整除点");
            passed += 1;
        } else {
            failures.extend(bad);
        }
    }

    // 5) 真实输出帧率：高分频档位遇到高源帧率时不能虚标（输出≤源 → 返回源帧率）
    {
        let mut bad: Vec<String> = Vec::new();
        let cases: &[(f32, f32, f32)] = &[
            (144.0, 30.0, 72.0),
            (144.0, 24.0, 72.0),
            (144.0, 60.0, 72.0),
            (144.0, 72.0, 72.0),
            (144.0, 120.0, 120.0),
            (165.0, 30.0, 82.5),
            (240.0, 60.0, 120.0),
            (120.0, 24.0, 120.0),
        ];
        for &(panel, src, want) in cases {
            let out = actual_output_hz(auto_output_hz(panel), src);
            if (out - want).abs() > 0.06 {
                bad.push(format!(
                    "面板{:.0} 源{:.0} → 实际输出 {:.2}，期望 {:.1}",
                    panel, src, out, want
                ));
            }
        }
        if bad.is_empty() {
            println!("[refresh] PASS 5/6 真实输出帧率随源帧率变化（不虚标）");
            passed += 1;
        } else {
            failures.extend(bad);
        }
    }

    // 6) 回归防护：旧策略 144Hz 实际输出 60fps（144/60=2.4）必须被判定为非法
    {
        let mut bad: Vec<String> = Vec::new();
        let old_144 = legacy_actual_output_hz(auto_output_hz(144.0));
        if (old_144 - 60.0).abs() > 0.01 {
            bad.push(format!(
                "旧实现对照失效：144Hz 下 round(72/30)*30 应是 60，实际 {:.1}",
                old_144
            ));
        }
        if refresh_divides(144.0, old_144) {
            bad.push("判定失效：144Hz / 60fps = 2.4 竟然被判为整除".to_string());
        }
        // 新策略在 144Hz 输出 72：144/72=2，节奏均匀
        if vblank_multiple(144.0, auto_output_hz(144.0)) != Some(2) {
            bad.push(format!(
                "新策略 144Hz 应每帧 2 vblank，实际 {:?}",
                vblank_multiple(144.0, auto_output_hz(144.0))
            ));
        }
        if bad.is_empty() {
            println!("[refresh] PASS 6/6 回归防护有效（旧的 144Hz→60fps 2.4 vblank 被判非法）");
            passed += 1;
        } else {
            failures.extend(bad);
        }
    }

    if failures.is_empty() {
        println!("[refresh] RESULT=PASS {}/6", passed);
        Ok(())
    } else {
        for f in &failures {
            println!("[refresh] FAIL {}", f);
        }
        println!("[refresh] RESULT=FAIL {}/6 ({} 项失败)", passed, failures.len());
        Err(format!("{} 项刷新率自检失败", failures.len()))
    }
}