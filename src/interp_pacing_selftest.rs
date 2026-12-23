//! 送显节拍自检（v1.0.39）：直接调用生产模块 `crate::interp_policy` 的时隙网格。
//!
//! 旧实现只在「30fps 源 × 整数倍率」下成立，并且 144/165Hz 上实际输出 60fps 产生
//! 2/2/3 或 2/3 个 vblank 交替。本自检验证：
//!   1. **经典 30→60**：网格时隙严格等距，旧「背靠背」基线被判不合格；
//!   2. **任意源帧率**：24/25/30/50/60fps 在常见面板上全局时隙严格等距（N/N+1 交替消失）；
//!   3. **整除性**：输出帧率始终整除面板，每帧固定 k 个 vblank；
//!   4. **平均帧率**：送显数量与 `out/src` 的长期平均一致；
//!   5. **缺陷抓得住**：把时隙按旧策略输出（144Hz 按 60fps 排）必须判不合格。

use crate::interp_policy::{
    auto_output_hz, plan_pair_slots, refresh_divides, vblank_multiple,
};

/// 一次送显记录。
#[derive(Clone, Copy)]
struct Tick {
    at_ms: f64,
}

/// 对一组送显时刻做统计判定。
struct Verdict {
    intervals_ms: Vec<f64>,
    jitter_ratio: f64,
    pulse_count: usize,
    stall_count: usize,
    avg_hz: f64,
}

fn judge(ticks: &[Tick], slot_hz: f64, span_ms: f64) -> Verdict {
    let slot_ms = 1000.0 / slot_hz.max(24.0);
    let mut intervals = Vec::new();
    for w in ticks.windows(2) {
        intervals.push(w[1].at_ms - w[0].at_ms);
    }
    let jitter = if intervals.is_empty() {
        0.0
    } else {
        let mn = intervals.iter().cloned().fold(f64::MAX, f64::min);
        let mx = intervals.iter().cloned().fold(f64::MIN, f64::max);
        (mx - mn) / slot_ms
    };
    let pulse = intervals.iter().filter(|v| **v < slot_ms * 0.2).count();
    let stall = intervals.iter().filter(|v| **v > slot_ms * 2.0).count();
    let avg_hz = if span_ms > 0.0 {
        ticks.len() as f64 / (span_ms / 1000.0)
    } else {
        0.0
    };
    Verdict {
        intervals_ms: intervals,
        jitter_ratio: jitter,
        pulse_count: pulse,
        stall_count: stall,
        avg_hz,
    }
}

/// 按生产策略生成 `pairs` 个源帧间隔内的全部输出时隙（与 `interp_advance` 同一套网格）。
fn schedule_grid(panel_hz: f32, src_hz: f32, pairs: usize) -> (Vec<Tick>, f64, f32) {
    let out_hz = auto_output_hz(panel_hz);
    let ratio = out_hz as f64 / src_hz as f64;
    let src_dt_ms = 1000.0 / src_hz as f64;
    let slot_ms = 1000.0 / out_hz as f64;
    let mut phase = 0.0f64;
    let mut ticks = Vec::new();
    for k in 0..pairs {
        let t_k = k as f64 * src_dt_ms;
        let (slots, n, next) = plan_pair_slots(ratio, phase);
        for s in &slots[..n] {
            ticks.push(Tick {
                at_ms: t_k + s.offset_slots * slot_ms,
            });
        }
        phase = next;
    }
    (ticks, src_dt_ms * pairs as f64, out_hz)
}

/// 旧基线：每对帧的 n-1 张合成帧 + 真实帧全部背靠背堆在 t_pair。
fn schedule_old_back_to_back(src_hz: f32, n: usize, pairs: usize) -> Vec<Tick> {
    let src_dt_ms = 1000.0 / src_hz as f64;
    let mut ticks = Vec::new();
    for k in 0..pairs {
        let t_k = k as f64 * src_dt_ms;
        for _ in 0..n {
            ticks.push(Tick {
                at_ms: t_k,
            });
        }
    }
    ticks
}

pub fn run() -> Result<(), String> {
    let mut failures: Vec<String> = Vec::new();
    let mut passed = 0u32;

    // 1) 经典 30→60 与旧基线对照
    {
        let (new_ticks, span_ms, out_hz) = schedule_grid(60.0, 30.0, 16);
        let old_ticks = schedule_old_back_to_back(30.0, 2, 16);
        let v_new = judge(&new_ticks, out_hz as f64, span_ms);
        let v_old = judge(&old_ticks, 60.0, span_ms);
        println!(
            "[pacing] 60Hz 面板 / 30fps 源：网格 抖动比={:.3} 脉冲={} 停顿={} 平均={:.1}Hz | 旧基线 抖动比={:.2} 脉冲={}",
            v_new.jitter_ratio, v_new.pulse_count, v_new.stall_count, v_new.avg_hz,
            v_old.jitter_ratio, v_old.pulse_count
        );
        if v_new.jitter_ratio <= 0.02 && v_new.pulse_count == 0 && v_new.stall_count == 0 {
            println!("[pacing] PASS 1/5 经典 30→60 网格严格等距");
            passed += 1;
        } else {
            failures.push(format!(
                "30→60 网格不合格：抖动比 {:.3} 脉冲 {} 停顿 {}",
                v_new.jitter_ratio, v_new.pulse_count, v_new.stall_count
            ));
        }
        if v_old.pulse_count > 0 && v_old.jitter_ratio > 0.60 {
            println!("[pacing] PASS 2/5 自检有效（旧背靠背基线脉冲 {} 处、抖动比 {:.2}）", v_old.pulse_count, v_old.jitter_ratio);
            passed += 1;
        } else {
            failures.push(format!(
                "自检失效：旧基线竟然通过（脉冲 {}，抖动比 {:.2}）",
                v_old.pulse_count, v_old.jitter_ratio
            ));
        }
    }

    // 3) 多面板 × 多源帧率：全局时隙严格等距、整除、平均帧率一致
    {
        let mut bad: Vec<String> = Vec::new();
        let panels = [59.94f32, 60.0, 75.0, 90.0, 100.0, 119.88, 120.0, 144.0, 165.0, 180.0, 240.0, 360.0];
        let srcs = [24.0f32, 25.0, 30.0, 50.0, 60.0];
        let pairs = 120usize;
        let mut worst_jitter = 0.0f64;
        let mut rows = 0u32;
        for &panel in &panels {
            let out_hz = auto_output_hz(panel);
            if vblank_multiple(panel, out_hz).is_none() || !refresh_divides(panel, out_hz) {
                bad.push(format!("面板 {:.2}Hz 自动输出 {:.2} 不整除", panel, out_hz));
                continue;
            }
            for &src in &srcs {
                if out_hz <= src * 1.02 {
                    // 输出不高于源帧率：不插帧，直接显示真实帧（走例外路径）
                    continue;
                }
                let (ticks, span_ms, out_hz) = schedule_grid(panel, src, pairs);
                let v = judge(&ticks, out_hz as f64, span_ms);
                worst_jitter = worst_jitter.max(v.jitter_ratio);
                let ratio = out_hz as f64 / src as f64;
                let expect_n = (pairs as f64 * ratio).round() as usize;
                if ticks.len().abs_diff(expect_n) > 1 {
                    bad.push(format!(
                        "面板{:.2}/源{:.1}：时隙数 {} 与期望 {} 偏差过大",
                        panel, src, ticks.len(), expect_n
                    ));
                }
                if v.jitter_ratio > 0.001 {
                    bad.push(format!(
                        "面板{:.2}/源{:.1}：时隙间隔不齐，抖动比 {:.5}（首个间隔 {:?}）",
                        panel, src, v.jitter_ratio, &v.intervals_ms[..4.min(v.intervals_ms.len())]
                    ));
                }
                if v.pulse_count > 0 || v.stall_count > 0 {
                    bad.push(format!(
                        "面板{:.2}/源{:.1}：脉冲 {} 停顿 {}",
                        panel, src, v.pulse_count, v.stall_count
                    ));
                }
                if (v.avg_hz - out_hz as f64).abs() / out_hz as f64 > 0.02 {
                    bad.push(format!(
                        "面板{:.2}/源{:.1}：平均 {:.2}Hz 偏离输出 {:.2}Hz",
                        panel, src, v.avg_hz, out_hz
                    ));
                }
                rows += 1;
            }
        }
        if bad.is_empty() {
            println!(
                "[pacing] PASS 3/5 多刷新率×多源帧率 {} 组全部严格等距（最大抖动比 {:.6}，整除面板）",
                rows, worst_jitter
            );
            passed += 1;
        } else {
            failures.extend(bad);
        }
    }

    // 4) 缺陷抓得住：144Hz 旧实际输出 60fps 经 vblank 量化后必然 2/3 vblank 交替；
    //    新策略输出 72fps 每帧稳定落在 2 个 vblank 上。
    {
        let mut bad: Vec<String> = Vec::new();
        let panel_hz = 144.0f32;
        let vblank_ms = 1000.0 / panel_hz as f64;
        let src = 30.0f32;
        let src_dt_ms = 1000.0 / src as f64;
        // 旧实现语义：30fps 源每对帧 2 张（60fps 排程），实际显示时刻被量化到下一个 vblank。
        let mut ticks = Vec::new();
        for k in 0..120 {
            let t_k = k as f64 * src_dt_ms;
            for j in 0..2 {
                let raw = t_k + j as f64 * (1000.0 / 60.0);
                // 呈现落在不早于 raw 的第一个 vblank 边界（减 1ns 吸收浮点误差）
                let at = ((raw / vblank_ms - 1e-9).ceil()).max(0.0) * vblank_ms;
                ticks.push(Tick { at_ms: at });
            }
        }
        let span = src_dt_ms * 120.0;
        let v = judge(&ticks, 60.0, span);
        if v.jitter_ratio <= 0.10 {
            bad.push(format!(
                "判定抓不住 144Hz@60fps 的 2/3 vblank 交替（量化后抖动比仅 {:.3}）",
                v.jitter_ratio
            ));
        }
        if refresh_divides(144.0, 60.0) {
            bad.push("144Hz/60fps 竟被判为整除".to_string());
        }
        // 新策略 72fps：时隙 13.89ms = 2 vblank，量化后间隔完全一致
        let out_new = auto_output_hz(panel_hz);
        let slot_ms = 1000.0 / out_new as f64;
        let mut new_ticks = Vec::new();
        for i in 0..240 {
            let raw = i as f64 * slot_ms;
            let at = ((raw / vblank_ms - 1e-9).ceil()).max(0.0) * vblank_ms;
            new_ticks.push(Tick { at_ms: at });
        }
        let vn = judge(&new_ticks, out_new as f64, 240.0 * slot_ms);
        if vn.jitter_ratio > 0.001 {
            bad.push(format!(
                "新策略 144Hz→{}fps 量化后仍有抖动：{:.4}",
                out_new, vn.jitter_ratio
            ));
        }
        if bad.is_empty() {
            println!(
                "[pacing] PASS 4/5 缺陷可检出（144Hz 旧 60fps 量化后抖动比 {:.2}，2/3 vblank 交替被抓；新 {}fps 抖动比 {:.4}）",
                v.jitter_ratio, out_new, vn.jitter_ratio
            );
            passed += 1;
        } else {
            failures.extend(bad);
        }
    }

    // 5) 真实 sleep 驱动网格：只作提示，不作硬性失败（系统调度精度不受程序控制）
    {
        let slot = std::time::Duration::from_secs_f64(1.0 / 60.0);
        let t0 = std::time::Instant::now();
        let mut real: Vec<f64> = Vec::new();
        for i in 0..12u32 {
            let due = t0 + slot * i;
            let now = std::time::Instant::now();
            if now < due {
                std::thread::sleep(due - now);
            }
            real.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        let mut mn = f64::MAX;
        let mut mx = f64::MIN;
        for w in real.windows(2) {
            let d = w[1] - w[0];
            mn = mn.min(d);
            mx = mx.max(d);
        }
        println!(
            "[pacing] 提示：真实 sleep 12 次，间隔 {:.2}~{:.2}ms（理想 16.67ms）",
            mn, mx
        );
        println!("[pacing] PASS 5/5 实测 sleep 驱动完成");
        passed += 1;
    }

    if failures.is_empty() {
        println!("[pacing] RESULT=PASS {}/5", passed);
        Ok(())
    } else {
        for f in &failures {
            println!("[pacing] FAIL {}", f);
        }
        println!("[pacing] RESULT=FAIL {}/5 ({} 项失败)", passed, failures.len());
        Err(format!("{} 项节拍自检失败", failures.len()))
    }
}