use super::*;
use serde::Deserialize;
use std::time::Instant;

fn measure_ref(pcm: &[f32], sr: u32) -> (f64, f64) {
    measure_ref_ch(pcm, sr, false)
}

/// `one_ch=true` 时只取 L 通道按 1 声道 BS.1770 测量（对应单声道源 dual-mono 播放时每声道响度）。
fn measure_ref_ch(pcm: &[f32], sr: u32, one_ch: bool) -> (f64, f64) {
    if pcm.is_empty() {
        return (f64::NEG_INFINITY, -120.0);
    }
    if one_ch {
        let mono: Vec<f32> = pcm.chunks_exact(2).map(|c| c[0]).collect();
        let mut e = EbuR128::new(1, sr, Mode::I | Mode::S | Mode::TRUE_PEAK).unwrap();
        let step = sr as usize / 10;
        for ch in mono.chunks(step) {
            e.add_frames_f32(ch).unwrap();
        }
        let i = e.loudness_global().unwrap_or(f64::NEG_INFINITY);
        let tp = e.true_peak(0).unwrap_or(0.0);
        (i, linear_to_db(tp))
    } else {
        let mut e = EbuR128::new(2, sr, Mode::I | Mode::S | Mode::TRUE_PEAK).unwrap();
        let step = (sr as usize / 10) * 2;
        for ch in pcm.chunks(step) {
            e.add_frames_f32(ch).unwrap();
        }
        let i = e.loudness_global().unwrap_or(f64::NEG_INFINITY);
        let tp = e.true_peak(0).unwrap_or(0.0).max(e.true_peak(1).unwrap_or(0.0));
        (i, linear_to_db(tp))
    }
}

/// 连续无欠载泵流：预充 D 帧由 drain 自动完成；渲染 total_f - d 帧后 flush_tail 取出 FIFO 尾部 D 帧，
/// 拼接得到长度严格等于 pcm 帧数的输出。时间戳连续性一并校验。hook(源帧起始索引, 本块帧数, stats)。
fn collect_stream<F>(
    proc: &mut LoudnessProcessor,
    pcm: &[f32],
    vol: f32,
    step_frames: usize,
    mut hook: F,
) -> Vec<f32>
where
    F: FnMut(&mut LoudnessProcessor, usize, usize, &DspChunkStats),
{
    let sr = proc.sr;
    let total_f = pcm.len() / 2;
    let d = proc.dsp.lookahead_frames();
    assert!(total_f > d);
    let body_target = total_f - d;
    let mut src_pos = 0usize;
    let mut rendered = Vec::with_capacity(pcm.len());
    let mut prev_end_pts: Option<i64> = None;
    while rendered.len() / 2 < body_target {
        let n = step_frames.min(body_target - rendered.len() / 2);
        if proc.available_frames() < n && src_pos < total_f {
            let push_n = 4800.min(total_f - src_pos);
            let pts = (src_pos as i64 * 1_000_000) / sr as i64;
            proc.push(&pcm[src_pos * 2..(src_pos + push_n) * 2], pts, 1.0);
            src_pos += push_n;
        }
        let drained_before = rendered.len() / 2;
        let mut st = DspChunkStats::default();
        let (o, pts) = proc.drain(n, vol, &mut st);
        assert_eq!(o.len(), n * 2);
        if let Some(pe) = prev_end_pts {
            assert!((pts - pe).abs() <= 1, "输出媒体时间轴跳变: {} vs {}", pts, pe);
        }
        prev_end_pts = Some(pts + (n as i64 * 1_000_000) / sr as i64);
        hook(proc, drained_before, n, &st);
        rendered.extend(o);
    }
    let tail = proc.flush_tail(vol, &mut DspChunkStats::default());
    assert_eq!(tail.len(), d * 2);
    rendered.extend(tail);
    assert_eq!(rendered.len(), pcm.len());
    rendered
}

struct Prng(u64);

impl Prng {
    fn next_f32(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        ((x >> 40) as f32 / (1u32 << 24) as f32) * 2.0 - 1.0
    }
}

/// 近似粉噪（1/f 倾斜）+ 慢包络，模拟自然节目素材。
fn synth_pink_seconds(sr: u32, secs: f32, rms_target: f32, seed: u64) -> Vec<f32> {
    let n = (sr as f32 * secs) as usize;
    let mut p = Prng(seed.max(1));
    let mut b0 = 0.0f32;
    let mut b1 = 0.0f32;
    let mut b2 = 0.0f32;
    let mut lp = 0.0f32;
    let mut mono = vec![0.0f32; n];
    let mut sum2 = 0.0f64;
    for (i, m) in mono.iter_mut().enumerate() {
        let w = p.next_f32();
        b0 = 0.99765 * b0 + w * 0.0990460;
        b1 = 0.96300 * b1 + w * 0.2965164;
        b2 = 0.57000 * b2 + w * 1.0526913;
        lp += 0.08 * (w - lp);
        let env = 0.75 + 0.25 * (2.0 * std::f32::consts::PI * i as f32 / (sr as f32 * 1.7)).sin();
        let v = (b0 + b1 + b2 + 0.5 * w + 0.35 * lp) * env;
        *m = v;
        sum2 += (v * v) as f64;
    }
    let cur_rms = (sum2 / n as f64).sqrt() as f32;
    let scale = rms_target / cur_rms.max(1e-6);
    let mut out = Vec::with_capacity(n * 2);
    for (i, m) in mono.into_iter().enumerate() {
        let l = m * scale;
        let r = m * scale * 0.96 + mono_side_offset(i, sr) * scale * 0.04;
        out.push(l);
        out.push(r);
    }
    out
}

fn mono_side_offset(i: usize, sr: u32) -> f32 {
    (2.0 * std::f32::consts::PI * 173.0 * i as f32 / sr as f32).sin() * 0.35
}

fn temp_dir_for(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "rustreel_loudness_{}_{}_{}",
        name,
        std::process::id(),
        now_unix_s().wrapping_add(
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as u64)
                .unwrap_or(0),
        )
    ));
    let _ = fs::create_dir_all(&p);
    p
}

#[test]
fn true_peak_4x_tracks_analytic_inter_samples() {
    // 8 kHz 正弦在 48 kHz 采样下相位偏移使离散样本峰值只有 0.866，而真实连续峰值是 1.0。
    let sr = 48000u32;
    let mut tp = TruePeak4x::new();
    let mut max_detect = 0.0f32;
    for n in 0..20000 {
        let t = n as f32 / sr as f32;
        let v = (2.0 * std::f32::consts::PI * 8000.0 * t + 2.0 * std::f32::consts::PI / 3.0).sin();
        max_detect = max_detect.max(tp.push(v, v));
    }
    let sample_pk: f32 = (0..20000)
        .map(|n| (2.0 * std::f32::consts::PI * 8000.0 * n as f32 / sr as f32 + 2.0 * std::f32::consts::PI / 3.0).sin().abs())
        .fold(0.0f32, f32::max);
    assert!(sample_pk < 0.875, "sample peak should stay ~0.866, got {}", sample_pk);
    assert!((max_detect - 1.0).abs() < 0.01, "4x TP must recover ~1.0, got {}", max_detect);

    // 多频率、多初相与 2048 倍加密解析曲线比对，误差小于 0.15 dB。
    for f in [1000.0f32, 5000.0, 9000.0, 14000.0, 18000.0] {
        for phase in [0.0f32, 0.23, 0.51, 0.77] {
            tp.reset();
            let mut det = 0.0f32;
            for n in 0..12000 {
                let v = (2.0 * std::f32::consts::PI * f * n as f32 / sr as f32 + phase).sin() * 0.4;
                let d_tp = tp.push(v, v);
                if n >= 200 { det = det.max(d_tp); }
            }
            let mut exact = 0.0f32;
            for k in 0..240000 {
                let pos = 1000.0 + k as f32 / 20.0; // 高密网格覆盖稳态段
                let v = (2.0 * std::f32::consts::PI * f * pos / sr as f32 + phase).sin().abs() * 0.4;
                if v > exact {
                    exact = v;
                }
            }
            let err_db = (20.0 * (det / exact).log10()).abs();
            assert!(err_db < 0.15, "f={} phase={} det={} exact={} err_db={}", f, phase, det, exact, err_db);
        }
    }
}

#[test]
fn partial_short_window_has_no_leading_zero_dilution() {
    for sr in [44100u32, 48000u32] {
        let pcm = synth_pink_seconds(sr, 5.0, 0.06, 99);
        let store = LoudnessStore::new_in_memory();
        let mut meter = LoudnessMeter::new(sr, store);
        let at = LoudnessAtomics::new();
        meter.set_enabled(true, &at);
        let s100 = (sr as usize + 5) / 10;
        let mut pos_f = 0usize;
        let mut step = 777usize;
        let mut max_dev = 0.0f64;
        while pos_f < pcm.len() / 2 {
            let n = step.min(pcm.len() / 2 - pos_f);
            meter.push_pcm(
                &pcm[pos_f * 2..(pos_f + n) * 2],
                (pos_f as i64 * 1_000_000) / sr as i64,
                1.0,
                &at,
            );
            pos_f += n;
            step = (step * 7 + 113) % 2900 + 300;
            if meter.blocks_fed >= MIN_WINDOW_BLOCKS
                && [4u64, 5, 7, 15, 29, 30, 31, 45].contains(&meter.blocks_fed)
            {
                let w_ms = (meter.blocks_fed.min(30) * 100) as u32;
                // 参考端一次性整段喂入同样的前缀音频（走完整首块路径），再读取同样长度的窗口。
                let prefix_samples = (meter.blocks_fed as usize * s100) * 2;
                let mut ref_ebu = EbuR128::new(2, sr, Mode::I | Mode::S | Mode::TRUE_PEAK).unwrap();
                ref_ebu.add_frames_f32(&pcm[..prefix_samples]).unwrap();
                let ref_s = ref_ebu.loudness_window(w_ms).unwrap_or(f64::NEG_INFINITY);
                let dev = (meter.s_lufs - ref_s).abs();
                max_dev = max_dev.max(dev);
                assert!(
                    dev < 1e-6,
                    "sr={} blocks={} got S={} ref={} dev={}",
                    sr,
                    meter.blocks_fed,
                    meter.s_lufs,
                    ref_s,
                    dev
                );
                if meter.blocks_fed >= 30 {
                    assert!((meter.s_lufs - ref_ebu.loudness_shortterm().unwrap()).abs() < 1e-6);
                }
            }
        }
        assert!(max_dev < 1e-6);
        println!("sr={} partial-window vs one-shot prefix reference max |dev| = {:.3e} LU", sr, max_dev);
    }
}

#[test]
fn off_bypass_is_bit_exact_and_skips_measurement() {
    for sr in [44100u32, 48000u32] {
        let pcm = synth_pink_seconds(sr, 2.0, 0.15, 7);
        let store = LoudnessStore::new_in_memory();
        let mut proc = LoudnessProcessor::new(sr, store, false);
        proc.configure(TrackContext::vod("off-test", 2_000_000, 2), LoudnessStart::Fresh);
        let out = collect_stream(&mut proc, &pcm, 1.0, 777, |_, _, _, _| {});
        assert_eq!(out.len(), pcm.len(), "关闭旁路不能多帧或少帧");
        for (i, (a, b)) in pcm.iter().zip(out.iter()).enumerate() {
            assert_eq!(a.to_bits(), b.to_bits(), "关闭态位精确失败 @sample {} sr={}", i, sr);
        }
        assert_eq!(proc.meter.blocks_fed, 0, "关闭时不得喂 ebur128");
        assert!(!proc.meter.i_lufs.is_finite());

        // 非 1 用户音量只是乘 vol，原始声音比例完全不变。
        let mut proc2 = LoudnessProcessor::new(sr, LoudnessStore::new_in_memory(), false);
        let out2 = collect_stream(&mut proc2, &pcm, 0.6, 512, |_, _, _, _| {});
        for (a, b) in pcm.iter().zip(out2.iter()) {
            assert_eq!((*a * 0.6f32).to_bits(), b.to_bits());
        }
    }
}

#[test]
fn toggle_off_midstream_crossfades_without_click_and_reaches_exact_bypass() {
    let sr = 48000u32;
    let pcm = synth_pink_seconds(sr, 4.0, 0.08, 123);
    let store = LoudnessStore::new_in_memory();
    let mut proc = LoudnessProcessor::new(sr, store, true);
    proc.configure(TrackContext::vod("tog", 4_000_000, 2), LoudnessStart::Fresh);
    let mut toggled = false;
    let rendered = collect_stream(&mut proc, &pcm, 1.0, 480, |p, start_f, _, _| {
        if !toggled && start_f >= sr as usize * 15 / 10 {
            p.set_enabled(false);
            toggled = true;
        }
    });
    assert_eq!(rendered.len(), pcm.len());
    // 关掉后第 0.15s 起 mix_on 已精确归零 -> 与输入逐位一致。
    let start_chk = (sr as usize * 15 / 10 + sr as usize * 15 / 100) * 2;
    for i in start_chk..rendered.len() {
        if rendered[i].to_bits() != pcm[i].to_bits() {
            let f = i / 2;
            let mut found = Vec::new();
            for df in -2000i32..=2000 {
                let ff = f as i32 + df;
                if ff >= 0 && (ff as usize) < pcm.len() / 2 && pcm[2 * ff as usize].to_bits() == rendered[i].to_bits() {
                    found.push(df);
                }
            }
            panic!("旁路稳态位精确失败 @sample {} sr={} frame={} offsets={:?} render={} pcm={}", i, sr, f, found, rendered[i], pcm[i]);
        }
    }
    // 叠化过渡区不得出现咔哒式异常跳变（粉噪斜率远小于 0.5）。
    for i in (sr as usize * 15 / 10 - 100)..(sr as usize * 17 / 10) {
        let d = (rendered[2 * (i + 1)] - rendered[2 * i]).abs();
        assert!(d < 0.5, "toggle jump too big {} at frame {}", d, i);
    }
}

#[test]
fn vod_gain_slew_rates_and_mute_freeze() {
    let sr = 48000u32;
    let mut pcm = Vec::new();
    pcm.extend(synth_pink_seconds(sr, 8.0, 0.025, 11)); // 轻声 ~ -32 LUFS
    pcm.extend(synth_pink_seconds(sr, 8.0, 0.35, 12)); // 很响 ~ -9 LUFS
    pcm.extend(synth_pink_seconds(sr, 5.0, 0.0002, 13)); // 安静底噪 < -50 LUFS
    pcm.extend(synth_pink_seconds(sr, 9.0, 0.05, 14)); // 回到中等响度
    let total_s = pcm.len() as f64 / 2.0 / sr as f64;
    let ctx = TrackContext::vod("slew-case", (total_s * 1e6) as i64, 2);
    let store = LoudnessStore::new_in_memory();
    let mut proc = LoudnessProcessor::new(sr, store, true);
    proc.configure(ctx, LoudnessStart::Fresh);

    let mut prev_gain = 0.0f32;
    let mut max_up = 0.0f32;
    let mut max_down = 0.0f32;
    let mut mute_goals = Vec::new();
    let rendered = collect_stream(&mut proc, &pcm, 1.0, 480, |p, start_f, n, st| {
        let dt = n as f32 / sr as f32;
        let dg = st.gain_db - prev_gain;
        if dg > 0.0 {
            max_up = max_up.max(dg / dt);
        } else {
            max_down = max_down.max(-dg / dt);
        }
        prev_gain = st.gain_db;
        let t_now = start_f as f64 / sr as f64;
        if (16.5..21.0).contains(&t_now) && p.meter.s_lufs < MUTE_SHORT_LUFS {
            mute_goals.push(p.meter.goal_gain_db);
        }
    });
    assert!(max_up <= VOD_UP_DB_S + 0.05, "点播升增益过快: {} dB/s", max_up);
    assert!(max_down <= VOD_DOWN_DB_S + 0.05, "点播降增益过快: {} dB/s", max_down);
    assert!(mute_goals.len() > 50, "静音窗口应有足够 Short-term<-50 样本，got {}", mute_goals.len());
    {
        let span = mute_goals.iter().cloned().fold(f32::NEG_INFINITY, f32::max)
            - mute_goals.iter().cloned().fold(f32::INFINITY, f32::min);
        assert!(span < 1e-4, "静音段目标增益应冻结，span={}", span);
    }
    let (i_out, tp_out) = measure_ref(&rendered, sr);
    let (i_in, _) = measure_ref(&pcm, sr);
    println!(
        "vod slew: I_in={:.2} I_out={:.2} TP_out={:.2} max_up={:.3} max_down={:.3} final_g={:.2}",
        i_in, i_out, tp_out, max_up, max_down, proc.meter.goal_gain_db
    );
    assert!(tp_out <= -0.9, "输出真峰值超标 {}", tp_out);
}

#[test]
fn live_uses_shortterm_rates_and_resets_gain_between_rooms() {
    let sr = 48000u32;
    let store = LoudnessStore::new_in_memory();
    let mut proc = LoudnessProcessor::new(sr, store, true);
    proc.configure(TrackContext::live("room-A", 2), LoudnessStart::Fresh);
    let (up, down) = proc.atomics.rates();
    assert!((up - LIVE_UP_DB_S).abs() < 1e-5 && (down - LIVE_DOWN_DB_S).abs() < 1e-5);

    let seg_a = synth_pink_seconds(sr, 12.0, 0.2, 31);
    let mut pos = 0usize;
    let mut st = DspChunkStats::default();
    while pos < seg_a.len() / 2 {
        let n = 960.min(seg_a.len() / 2 - pos);
        proc.push(&seg_a[pos * 2..(pos + n) * 2], (pos as i64 * 1_000_000) / sr as i64, 1.0);
        pos += n;
        if proc.available_frames() > 2400 {
            proc.drain(960, 1.0, &mut st);
        }
    }
    let goal_room_a = proc.meter.goal_gain_db;
    assert!(goal_room_a.abs() > 0.5, "直播应从 0 dB 收敛到偏离 0 的目标");
    // 直播目标只由 Short-term（及 TP 余量）决定，不看 Integrated。
    let expected_s_goal = (TARGET_LUFS - proc.meter.s_lufs)
        .min(CEILING_DBTP - proc.meter.tp_db)
        .clamp(MIN_GAIN_DB, MAX_GAIN_DB) as f32;
    assert!((goal_room_a - expected_s_goal).abs() < 1e-4);

    // 切到直播间 B：新会话从 0 dB 重新收敛，绝不能沿用 A 的增益。
    proc.configure(TrackContext::live("room-B", 2), LoudnessStart::Fresh);
    assert_eq!(proc.meter.goal_gain_db, 0.0);
    proc.drain(480, 1.0, &mut st); // 触发预充并装载 init_gain_db
    assert!(proc.dsp.current_gain_db().abs() < 1e-4, "切房间后首帧必须从 0 dB 起步");
    assert_eq!(proc.meter.blocks_fed, 0, "切房间后旧测量累积必须清零");
}

#[test]
fn quiet_live_boost_lifts_gain_past_normal_cap_with_true_peak_protection() {
    let sr = 48000u32;
    let secs = 36usize;
    let mut pcm = synth_pink_seconds(sr, secs as f32, 0.008, 9001);
    let mut burst_f = sr as usize;
    while burst_f + 384 < sr as usize * secs {
        for k in 0..384 {
            let s = (std::f32::consts::TAU * 1000.0 * k as f32 / sr as f32).sin() * 0.14;
            pcm[(burst_f + k) * 2] += s;
            pcm[(burst_f + k) * 2 + 1] += s;
        }
        burst_f += sr as usize * 4;
    }
    let (i_in, tp_in) = measure_ref(&pcm, sr);
    let store = LoudnessStore::new_in_memory();
    let mut proc = LoudnessProcessor::new(sr, store, true);
    proc.configure(TrackContext::live("quiet-room", 2), LoudnessStart::Fresh);
    let mut prev_gain = 0.0f32;
    let mut max_up = 0.0f32;
    let mut max_down = 0.0f32;
    let mut max_stage_gr = 0.0f32;
    let mut max_total_gr = 0.0f32;
    let mut events = 0u64;
    let rendered = collect_stream(&mut proc, &pcm, 1.0, 960, |_, _, n, st| {
        let dt = n as f32 / sr as f32;
        let dg = st.gain_db - prev_gain;
        if dg > 0.0 {
            max_up = max_up.max(dg / dt);
        } else {
            max_down = max_down.max(-dg / dt);
        }
        prev_gain = st.gain_db;
        max_stage_gr = max_stage_gr.max(st.max_stage_gr_db);
        max_total_gr = max_total_gr.max(st.max_gr_db);
        events += st.events;
    });
    let mut recent_pk_lin = 0.0f32;
    for &p in proc.meter.peak_blocks.iter().take(proc.meter.peak_block_count) {
        if p > recent_pk_lin {
            recent_pk_lin = p;
        }
    }
    let recent_tp = linear_to_db(recent_pk_lin as f64);
    let recent_cap = CEILING_DBTP - recent_tp + LIVE_QUIET_PEAK_BUDGET_DB;
    let expected_goal = (TARGET_LUFS - proc.meter.s_lufs)
        .min(recent_cap)
        .clamp(MIN_GAIN_DB, LIVE_QUIET_MAX_GAIN_DB) as f32;
    let tail_off = (secs - 10) * sr as usize * 2;
    let (i_out_tail, tp_out_tail) = measure_ref(&rendered[tail_off..], sr);
    let (_, tp_out) = measure_ref(&rendered, sr);
    let (up, down) = proc.atomics.rates();
    let clipped = rendered.iter().filter(|&&x| x.abs() >= 1.0).count();
    println!(
        "quiet live: I_in={:.2} TP_in={:.2} goal={:.2} exp_goal={:.2} I_out_tail={:.2} TP_out={:.2}/{:.2} max_up={:.3} max_down={:.3} stage_gr={:.2} total_gr={:.2} events={} boost={}",
        i_in, tp_in, proc.meter.goal_gain_db, expected_goal, i_out_tail, tp_out, tp_out_tail, max_up, max_down, max_stage_gr, max_total_gr, events, proc.meter.live_quiet_boost
    );
    assert!(proc.meter.live_quiet_boost, "极低电平直播间应进入补偿模式");
    assert!((up - LIVE_QUIET_UP_DB_S).abs() < 1e-5 && (down - LIVE_DOWN_DB_S).abs() < 1e-5);
    assert!((proc.meter.goal_gain_db - expected_goal).abs() < 0.2, "目标增益 {} 应贴近余量帽 {}", proc.meter.goal_gain_db, expected_goal);
    assert!(proc.meter.goal_gain_db > MAX_GAIN_DB as f32 + 3.0, "低电平直播补偿应明显超过常规 +12 dB 上限");
    assert!(max_up <= LIVE_QUIET_UP_DB_S + 0.05, "quiet live up rate too high: {}", max_up);
    assert!(max_down <= LIVE_DOWN_DB_S + 0.05, "quiet live down rate too high: {}", max_down);
    assert!(max_stage_gr <= MAX_LIMITER_GR_DB as f32 + 1e-3, "limiter stage exceeded 6 dB: {}", max_stage_gr);
    assert!(tp_out <= -0.9, "quiet live output TP over ceiling: {}", tp_out);
    assert!(tp_out_tail <= -0.9);
    assert_eq!(clipped, 0);
    assert!(events > 0, "quiet live boost should rely on limiter for peaks");
    assert!(i_out_tail - i_in > 17.0, "quiet live should be boosted substantially: in={} out={}", i_in, i_out_tail);
}

#[test]
fn normal_live_keeps_normal_cap_and_quiet_boost_exits_on_loud_return() {
    let sr = 48000u32;
    let store = LoudnessStore::new_in_memory();
    let mut proc = LoudnessProcessor::new(sr, store, true);
    proc.configure(TrackContext::live("mixed-room", 2), LoudnessStart::Fresh);
    let mut pcm = synth_pink_seconds(sr, 8.0, 0.2, 4101);
    pcm.extend(synth_pink_seconds(sr, 14.0, 0.008, 4102));
    let mut quiet_start_goal = 0.0f32;
    let mut quiet_need = 0.0f64;
    let rendered = collect_stream(&mut proc, &pcm, 1.0, 960, |p, start_f, _, _| {
        if start_f == (sr as usize * 20) {
            quiet_start_goal = p.meter.goal_gain_db;
            quiet_need = TARGET_LUFS - p.meter.s_lufs;
        }
    });
    let (_, tp_out) = measure_ref(&rendered, sr);
    println!(
        "normal live dip: boost={} goal={:.2} need={:.2} I={:.2} TP_out={:.2}",
        proc.meter.live_quiet_boost, proc.meter.goal_gain_db, quiet_need, proc.meter.i_lufs, tp_out
    );
    assert!(!proc.meter.live_quiet_boost, "整体不低的直播间不应进入低电平补偿");
    assert!(quiet_need > 18.0, "测试前提：安静段瞬时需求应远超 +12 dB，实得 {}", quiet_need);
    assert!(quiet_start_goal <= MAX_GAIN_DB as f32 + 1e-3, "常规直播仍应受 +12 dB 上限约束: {}", quiet_start_goal);
    assert!(tp_out <= -0.9);
    assert_eq!(rendered.iter().filter(|&&x| x.abs() >= 1.0).count(), 0);

    let mut proc2 = LoudnessProcessor::new(sr, LoudnessStore::new_in_memory(), true);
    proc2.configure(TrackContext::live("quiet-then-loud", 2), LoudnessStart::Fresh);
    let mut pcm2 = synth_pink_seconds(sr, 12.0, 0.008, 4201);
    pcm2.extend(synth_pink_seconds(sr, 10.0, 0.2, 4202));
    let mut exited_at = None;
    let mut was_boosted = false;
    let rendered2 = collect_stream(&mut proc2, &pcm2, 1.0, 960, |p, start_f, _, _| {
        if start_f < sr as usize * 11 && p.meter.live_quiet_boost {
            was_boosted = true;
        }
        if start_f >= sr as usize * 12 && !p.meter.live_quiet_boost && exited_at.is_none() && p.meter.blocks_fed > 0 {
            exited_at = Some(start_f as f64 / sr as f64);
        }
    });
    let (_, tp_out2) = measure_ref(&rendered2, sr);
    println!(
        "quiet->loud: was_boosted={} boost={} goal={:.2} I={:.2} exited_at={:?} TP_out={:.2}",
        was_boosted, proc2.meter.live_quiet_boost, proc2.meter.goal_gain_db, proc2.meter.i_lufs, exited_at, tp_out2
    );
    assert!(was_boosted, "安静段应进入低电平补偿");
    assert!(!proc2.meter.live_quiet_boost, "响度恢复后应退出低电平补偿");
    assert!(exited_at.is_some(), "响段内应观察到退出低电平补偿");
    assert!(proc2.meter.goal_gain_db <= MAX_GAIN_DB as f32 + 1e-3, "退出补偿后目标应回到常规上限内: {}", proc2.meter.goal_gain_db);
    assert!(tp_out2 <= -0.9, "quiet->loud transition TP over ceiling: {}", tp_out2);
    assert_eq!(rendered2.iter().filter(|&&x| x.abs() >= 1.0).count(), 0);
}

#[test]
fn vod_quiet_tracks_stay_capped_at_12db() {
    assert_eq!(compute_fixed_gain_db(-42.0, -15.5), MAX_GAIN_DB);
    assert_eq!(compute_fixed_gain_db(-45.0, -15.5), MAX_GAIN_DB);
    let sr = 48000u32;
    let pcm = synth_pink_seconds(sr, 30.0, 0.008, 5101);
    let store = LoudnessStore::new_in_memory();
    let mut proc = LoudnessProcessor::new(sr, store, true);
    proc.configure(TrackContext::vod("quiet-vod", 30_000_000, 2), LoudnessStart::Fresh);
    let _ = collect_stream(&mut proc, &pcm, 1.0, 960, |_, _, _, _| {});
    println!(
        "quiet vod: goal={:.2} boost={} I={:.2} S={:.2} TP={:.2}",
        proc.meter.goal_gain_db, proc.meter.live_quiet_boost, proc.meter.i_lufs, proc.meter.s_lufs, proc.meter.tp_db
    );
    assert!(!proc.meter.live_quiet_boost);
    assert!(proc.meter.goal_gain_db <= MAX_GAIN_DB as f32 + 1e-3);
    assert!(proc.dsp.current_gain_db() <= MAX_GAIN_DB as f32 + 1e-3);
}

#[test]
fn limiter_stage_never_exceeds_6db_and_preserves_stereo_image() {
    let sr = 48000u32;
    // 底声 -32 LUFS（需要 +18dB 增益但被 +12dB 上限和 TP 帽约束），叠加巨大正交脉冲簇使限幅器被迫超 6 dB 能力。
    let pcm = synth_pink_seconds(sr, 4.0, 0.02, 77);
    // 取消 meter 的 TP 帽作用来强测 DSP 本体：直接把 goal 设 +12dB 并通过 atomics 关闭限速
    // （真实流程受 TP 帽保护触发少；本测试专测极端 DSP 保护上界）。
    let store = LoudnessStore::new_in_memory();
    let mut proc = LoudnessProcessor::new(sr, store, true);
    proc.configure(TrackContext::vod("peak-stress", 4_000_000, 2), LoudnessStart::Fresh);
    // 先预充
    let pre = pcm[..9600].to_vec();
    proc.push(&pre, 0, 1.0);
    let mut st = DspChunkStats::default();
    let _ = proc.drain(1, 1.0, &mut st);
    proc.atomics.set_goal(12.0);
    proc.atomics.set_rates(60.0, 60.0); // 测试专用快速到达 +12dB 以压力测试限幅器极限
    proc.dsp.set_gain_db(12.0);

    // 制造周期性硬瞬态，左声道尖峰是右声道的 3 倍（强偏左）。seg 的前 32 帧在 FIFO 延迟 D 帧后从输出弹出，
    // 因此与当前 chunk_out 的前 32 帧一一对应（比较上一批 seg 的输入尖峰）。
    let mut rendered = Vec::new();
    let d = proc.dsp.lookahead_frames();
    for burst in 0..30 {
        let mut seg = vec![0.0f32; (sr as usize * 100 / 1000) * 2];
        for k in 0..32 {
            seg[k * 2] = 0.95; // 左声道尖峰
            seg[k * 2 + 1] = 0.95 / 3.0; // 右声道尖峰（精确 3:1）
        }
        let mut chunk_out = vec![0.0f32; seg.len()];
        proc.dsp.process(&seg, &mut chunk_out, &LoudnessParams {
            enabled: true,
            goal_gain_db: 12.0,
            rate_up_db_s: 60.0,
            rate_down_db_s: 60.0,
            vol: 1.0,
        }, &mut st);
        assert!(st.max_stage_gr_db <= MAX_LIMITER_GR_DB as f32 + 1e-3, "限幅器本级超 6dB: {}", st.max_stage_gr_db);
        assert!(proc.dsp.limiter_gr_linear_to_db() <= MAX_LIMITER_GR_DB as f32 + 1e-3);
        if burst >= 1 {
            for k in 0..32 {
                let o_l = chunk_out[2 * (d + k)];
                let o_r = chunk_out[2 * (d + k) + 1];
                assert!(seg[2 * k] > 0.9);
                assert!(o_r > 1e-6, "尖峰幅度异常 o_r={}", o_r);
                let ratio = o_l / o_r;
                assert!((ratio - 3.0).abs() < 0.01, "声像比漂移 ratio={} burst={} k={}", ratio, burst, k);
            }
        }
        rendered.append(&mut chunk_out);
    }
    let (_, tp_out) = measure_ref(&rendered, sr);
    println!("limiter stress: TP_out={:.3} dBTP, max_stage_gr<=6dB", tp_out);
    assert!(tp_out <= -0.9, "强瞬态压力测试输出真峰值超标: {}", tp_out);
    for s in &rendered {
        assert!(s.abs() < 1.0, "不允许硬削波幅值 >= 1.0");
    }
}

#[test]
fn replay_cache_hits_first_frame_and_lru_cap_5000() {
    let sr = 48000u32;
    let pcm = synth_pink_seconds(sr, 12.0, 0.05, 555);
    let dur_us = (pcm.len() as i64 * 1_000_000) / (2 * sr as i64);
    let ctx = TrackContext::vod("cache-case-001", dur_us, 2);
    let dir = temp_dir_for("cache_replay");
    let store = LoudnessStore::open_dir(&dir);

    // 第一遍：无缓存，完整播放 -> 覆盖率达 100% 写入缓存。
    let mut p1 = LoudnessProcessor::new(sr, store.clone(), true);
    p1.configure(ctx.clone(), LoudnessStart::Fresh);
    assert!(!p1.meter.cache_hit);
    let _ = collect_stream(&mut p1, &pcm, 1.0, 960, |_, _, _, _| {});
    p1.meter.finish(&p1.atomics);
    assert!(store.lookup_gain(&ctx.key).is_some(), "覆盖率 >=80% 应写入持久缓存");
    store.save_now().unwrap();
    let fixed_g = store.lookup_gain(&ctx.key).unwrap();

    // 第二遍：全新 processor（跨会话模拟退出重开）共享同一目录存储 -> 首帧即固定增益。
    let store2 = LoudnessStore::open_dir(&dir);
    store2.reload_from_disk();
    let mut p2 = LoudnessProcessor::new(sr, store2.clone(), true);
    p2.configure(ctx.clone(), LoudnessStart::Fresh);
    assert!(p2.meter.cache_hit);
    assert_eq!(p2.meter.fixed_gain_db, Some(fixed_g));
    assert_eq!(p2.atomics.goal_db(), fixed_g);

    let rendered2 = collect_stream(&mut p2, &pcm, 1.0, 960, |p, _, _, s2| {
        // 第二遍固定增益应保持恒定、不被缓慢跟踪改变
        assert!((p.meter.goal_gain_db - fixed_g).abs() < 1e-5);
        assert_eq!(s2.events, 0, "缓存固定增益给足 TP 余量后不应触发限幅");
    });

    // 前 2 秒（避开 50 ms 淡入，取 0.2..2.2s）响度偏差 < 0.5 LU（实测应 <0.05 LU）
    let w0 = (sr as usize * 200 / 1000) * 2;
    let w1 = (sr as usize * 2200 / 1000) * 2;
    let (l_in_w, _) = measure_ref(&pcm[w0..w1], sr);
    let (l_out_w, _) = measure_ref(&rendered2[w0..w1], sr);
    let dev_2s = (l_out_w - (l_in_w + fixed_g as f64)).abs();
    let (i_out2, tp_out2) = measure_ref(&rendered2, sr);
    let (i_in_all, _) = measure_ref(&pcm, sr);
    let expected_full_i = i_in_all + fixed_g as f64;
    println!(
        "replay: fixed_g={:.3} L2s_dev={:.4} LU I_in={:.2} I_out2={:.2} expected={:.2} TP_out={:.2}",
        fixed_g, dev_2s, i_in_all, i_out2, expected_full_i, tp_out2
    );
    assert!(dev_2s < 0.5);
    assert!((i_out2 - expected_full_i).abs() < 0.15, "纯固定增益输出 LUFS 偏差应极小");
    assert!(tp_out2 <= -0.9);

    // 低覆盖率（60%）只写临时值，不写持久缓存、不参与下次固定命中。
    let ctx_low = TrackContext::vod("cache-case-lowcov", dur_us * 2, 2);
    let mut pl = LoudnessProcessor::new(sr, store2.clone(), true);
    pl.configure(ctx_low.clone(), LoudnessStart::Fresh);
    pl.push(&pcm, 0, 1.0); // 实收时长 = 一半 duration = 50% < 80%
    pl.meter.finish(&pl.atomics);
    assert!(pl.meter.temp_entry.is_some());
    assert!(pl.meter.temp_entry.as_ref().unwrap().coverage < 0.8);
    assert!(store2.lookup_gain(&ctx_low.key).is_none());
    assert!(store2.lookup_entry(&ctx_low.key).is_none());

    // 版本不符（读取侧拒绝）与覆盖率 <80% 正常 put（写入侧拒绝）一律不命中。
    let bogus = CacheEntry {
        key: ctx_low.key.clone(),
        integrated_lufs: -20.0,
        true_peak_dbtp: -3.0,
        coverage: 0.99,
        updated_ts: now_unix_s(),
        version: CACHE_VERSION + 1,
    };
    assert!(store2.insert_raw_for_test(bogus, now_unix_s()));
    assert!(store2.lookup_entry(&ctx_low.key).is_none());
    assert!(store2.lookup_gain(&ctx_low.key).is_none());
    let low_cov_put = CacheEntry {
        key: ctx_low.key.clone(),
        integrated_lufs: -20.0,
        true_peak_dbtp: -3.0,
        coverage: 0.5,
        updated_ts: 0,
        version: CACHE_VERSION,
    };
    assert!(!store2.put(low_cov_put));

    // LRU 上限 5000 + 淘汰最旧条目 + JSON 可读回读。
    let lru_dir = temp_dir_for("lru5000");
    let lru_store = LoudnessStore::open_dir(&lru_dir);
    for i in 0..(CACHE_MAX_ENTRIES + 120) {
        let key = hash_track_key("lru", &i.to_string());
        let e = CacheEntry {
            key,
            integrated_lufs: -18.0 - (i % 40) as f64 * 0.25,
            true_peak_dbtp: -2.0,
            coverage: 0.95,
            updated_ts: 1000 + i as u64,
            version: CACHE_VERSION,
        };
        assert!(lru_store.insert_raw_for_test(e, 1000 + i as u64));
    }
    assert_eq!(lru_store.len(), CACHE_MAX_ENTRIES);
    assert!(lru_store.lookup_entry(&hash_track_key("lru", "0")).is_none());
    assert!(lru_store.lookup_entry(&hash_track_key("lru", "119")).is_none());
    assert!(lru_store.lookup_entry(&hash_track_key("lru", "120")).is_some());
    lru_store.save_now().unwrap();
    let file_txt = fs::read_to_string(lru_dir.join(CACHE_FILE_NAME)).unwrap();
    assert!(file_txt.contains("\"integrated_lufs\"") && file_txt.contains("\"coverage\""));

    // 篡改其中一条版本号，验证打开磁盘时不加载旧算法/版本条目。
    let mutated = file_txt.replacen("\"version\": 1", "\"version\": 99", 1);
    assert_ne!(mutated, file_txt);
    fs::write(lru_dir.join(CACHE_FILE_NAME), mutated).unwrap();
    let lru_store2 = LoudnessStore::open_dir(&lru_dir);
    lru_store2.reload_from_disk();
    assert_eq!(lru_store2.len(), CACHE_MAX_ENTRIES - 1);

    let _ = fs::remove_dir_all(dir);
    let _ = fs::remove_dir_all(lru_dir);
}

#[test]
fn seek_and_pts_jump_keep_smooth_gain_and_nonunity_speed_not_persisted() {
    let sr = 48000u32;
    let pcm = synth_pink_seconds(sr, 20.0, 0.06, 808);
    let dur_us = (pcm.len() as i64 * 1_000_000) / (2 * sr as i64);
    let store = LoudnessStore::new_in_memory();
    let mut proc = LoudnessProcessor::new(sr, store.clone(), true);
    proc.configure(TrackContext::vod("seek-case", dur_us, 2), LoudnessStart::Fresh);
    let mut st = DspChunkStats::default();
    for k in 0..20 {
        proc.push(&pcm[k * 48000..(k + 1) * 48000], (k * 1_000_000) as i64, 1.0);
        proc.drain(480, 1.0, &mut st);
    }
    assert!(proc.meter.goal_gain_db.abs() > 0.5);
    let g_before_seek = proc.meter.goal_gain_db;
    let seq_before = proc.atomics.init_seq.load(Ordering::Acquire);
    proc.notify_seek(35_000_000);
    assert_eq!(proc.meter.goal_gain_db, g_before_seek, "seek 不应把平滑目标跳回 0 dB");
    assert_eq!(proc.atomics.init_seq.load(Ordering::Acquire), seq_before, "seek 不应触发 init 跳变");

    // 倍速下播放覆盖率即使达到 100% 也只留临时值不写持久缓存。
    let ctx_speed = TrackContext::vod("speed-case", dur_us, 2);
    proc.configure(ctx_speed.clone(), LoudnessStart::Fresh);
    proc.meter.push_pcm(&pcm, 0, 1.5, &proc.atomics);
    proc.meter.finish(&proc.atomics);
    assert!(proc.meter.speed_nonunity);
    assert!(store.lookup_gain(&ctx_speed.key).is_none());
}

// ==================== 真实语料与性能验收（#[ignore]，由脚本显式触发） ====================

#[derive(Deserialize)]
struct CorpusItem {
    file: String,
    category: String,
    #[serde(default)]
    channels: Option<u32>,
}

struct DecodedStereo {
    sr: u32,
    pcm: Vec<f32>,
    src_channels: u32,
}

fn decode_wav_stereo(path: &Path) -> DecodedStereo {
    let b = fs::read(path).expect("read wav");
    assert!(b.len() > 44 && &b[0..4] == b"RIFF" && &b[8..12] == b"WAVE", "not wav: {}", path.display());
    let mut pos = 12usize;
    let mut fmt_audio = 1u16;
    let mut ch = 2u16;
    let mut sr = 48000u32;
    let mut bits = 16u16;
    let mut data: Option<&[u8]> = None;
    while pos + 8 <= b.len() {
        let id = &b[pos..pos + 4];
        let sz = u32::from_le_bytes([b[pos + 4], b[pos + 5], b[pos + 6], b[pos + 7]]) as usize;
        let body_start = pos + 8;
        if body_start + sz > b.len() {
            break;
        }
        if id == b"fmt " {
            let f = &b[body_start..body_start + sz];
            fmt_audio = u16::from_le_bytes([f[0], f[1]]);
            ch = u16::from_le_bytes([f[2], f[3]]);
            sr = u32::from_le_bytes([f[4], f[5], f[6], f[7]]);
            bits = u16::from_le_bytes([f[14], f[15]]);
            if fmt_audio == 0xFFFE && f.len() >= 26 {
                fmt_audio = u16::from_le_bytes([f[24], f[25]]);
            }
        } else if id == b"data" {
            data = Some(&b[body_start..body_start + sz]);
        }
        pos = body_start + sz + (sz & 1);
    }
    let d = data.expect("wav missing data chunk");
    let ch_us = ch.max(1) as usize;
    let bytes_per = (bits as usize) / 8;
    let frame_bytes = ch_us * bytes_per;
    let frames = d.len() / frame_bytes.max(1);
    let mut pcm = Vec::with_capacity(frames * 2);
    for f in 0..frames {
        let base = f * frame_bytes;
        let read_at = |c: usize| -> f32 {
            let off = base + c * bytes_per;
            match (fmt_audio, bits) {
                (3, 32) => f32::from_le_bytes([d[off], d[off + 1], d[off + 2], d[off + 3]]),
                (3, 64) => f64::from_le_bytes([
                    d[off], d[off + 1], d[off + 2], d[off + 3],
                    d[off + 4], d[off + 5], d[off + 6], d[off + 7],
                ]) as f32,
                (1, 16) => i16::from_le_bytes([d[off], d[off + 1]]) as f32 / 32768.0,
                (1, 24) => {
                    let v = ((d[off] as i32) | ((d[off + 1] as i32) << 8) | ((d[off + 2] as i32) << 16)) << 8 >> 8;
                    v as f32 / 8388608.0
                }
                (1, 32) => i32::from_le_bytes([d[off], d[off + 1], d[off + 2], d[off + 3]]) as f32 / 2147483648.0,
                (1, 8) => (d[off] as f32 - 128.0) / 128.0,
                _ => panic!("unsupported wav format {} bits {}", fmt_audio, bits),
            }
        };
        let l = read_at(0);
        let r = if ch_us >= 2 { read_at(1) } else { l }; // 单声道复制成双声道 dual-mono 播放
        pcm.push(l);
        pcm.push(r);
    }
    DecodedStereo { sr, pcm, src_channels: if ch_us >= 2 { 2 } else { 1 } }
}

/// 真实短音效（枪声/爆炸常只有 1~3 秒）用 150ms 等功率交叠重复拼成足够长度，仅用于压测和整段 LUFS 统计，
/// 原采样率保持不变（引擎全程不重采样）。返回拼接后 PCM 与原始源文件时长秒数。
fn loop_crossfade_to(pcm: &[f32], sr: u32, target_sec: f64) -> (Vec<f32>, f64) {
    let src_f = pcm.len() / 2;
    let orig_s = src_f as f64 / sr as f64;
    let target_f = (sr as f64 * target_sec) as usize;
    if src_f >= target_f {
        return (pcm[..target_f * 2].to_vec(), orig_s);
    }
    let xf_f = (sr as usize * 150 / 1000).min(src_f / 3).max(64);
    let period_f = src_f.saturating_sub(xf_f).max(1);
    let out_frames = if orig_s >= 6.0 { orig_s } else { target_sec };
    let out_total = (sr as f64 * out_frames) as usize;
    let mut out = pcm.to_vec();
    while out.len() / 2 < out_total {
        let mut next = pcm.to_vec();
        // 将 out 尾部 xf_f 与 next 头部 xf_f 线性等功率交叠
        let base = out.len() - xf_f * 2;
        for k in 0..xf_f {
            let t = k as f32 / xf_f as f32;
            out[base + 2 * k] = out[base + 2 * k] * (1.0 - t) + next[2 * k] * t;
            out[base + 2 * k + 1] = out[base + 2 * k + 1] * (1.0 - t) + next[2 * k + 1] * t;
        }
        next.drain(..xf_f * 2);
        out.extend_from_slice(&next);
    }
    out.truncate(out_total * 2);
    let _ = period_f;
    (out, orig_s)
}

struct PassMetrics {
    out_pcm: Vec<f32>,
    i_out: f64,
    tp_out: f64,
    l2s_out: f64,
    l2s_in: f64,
    i_in: f64,
    tp_in: f64,
    fixed_gain: Option<f32>,
    cache_hit: bool,
    max_up_db_s: f32,
    max_down_db_s: f32,
    lim_events: u64,
    lim_max_gr_db: f32,
    lim_max_stage_gr_db: f32,
    lim_active_s: f32,
    final_gain_db: f32,
    sec_max_gr: Vec<f32>,
    l1s_min: f64,
    l1s_max: f64,
    in_1s_span: f64,
    dyn_gain_err_max: f64,
    sample_peak_dbfs: f64,
    clipped_samples: usize,
}

fn run_corpus_pass(
    sr: u32,
    pcm: &[f32],
    store: Arc<LoudnessStore>,
    ctx: TrackContext,
    enabled: bool,
) -> PassMetrics {
    let mono_ref = ctx.source_channels == 1;
    let mut proc = LoudnessProcessor::new(sr, store, enabled);
    proc.configure(ctx, LoudnessStart::Fresh);
    let mut prev_g: Option<f32> = None;
    let mut max_up = 0.0f32;
    let mut max_down = 0.0f32;
    let mut lim_events = 0u64;
    let mut max_gr = 0.0f32;
    let mut max_stage = 0.0f32;
    let mut lim_active_s = 0.0f32;
    let mut sec_buckets: Vec<f32> = Vec::new();
    let drain_f = (sr as usize / 50).max(64); // 20 ms

    let rendered = collect_stream(&mut proc, pcm, 1.0, drain_f, |_, start_f, n, st| {
        let dt = n as f32 / sr as f32;
        // 首块已在预充阶段装载 init_gain_db（重播首帧即为固定增益），首块仅作基线、不参与跨块差分。
        if let Some(pg) = prev_g {
            let dg = st.gain_db - pg;
            if dg > 0.0 {
                max_up = max_up.max(dg / dt);
            } else {
                max_down = max_down.max(-dg / dt);
            }
        }
        prev_g = Some(st.gain_db);
        lim_events += st.events;
        max_gr = max_gr.max(st.max_gr_db);
        max_stage = max_stage.max(st.max_stage_gr_db);
        if st.max_gr_db >= 0.1 {
            lim_active_s += n as f32 / sr as f32;
        }
        let sb_idx = start_f / sr as usize;
        while sec_buckets.len() <= sb_idx {
            sec_buckets.push(0.0);
        }
        sec_buckets[sb_idx] = sec_buckets[sb_idx].max(st.max_gr_db);
    });
    if proc.meter.enabled_flag {
        proc.meter.finish(&proc.atomics);
    }

    let (i_in, tp_in) = measure_ref_ch(pcm, sr, mono_ref);
    let (i_out, tp_out) = measure_ref_ch(&rendered, sr, mono_ref);
    let w0 = (sr as usize * 200 / 1000) * 2;
    let w1 = (sr as usize * 2200 / 1000).min(rendered.len() / 2) * 2;
    let mut l2s_in = measure_ref_ch(&pcm[w0..w1], sr, mono_ref).0;
    let mut l2s_out = measure_ref_ch(&rendered[w0..w1], sr, mono_ref).0;
    if !l2s_in.is_finite() || !l2s_out.is_finite() {
        // 片头纯静音下 0.2–2.2s 窗响度为 -inf，改用 3.0–5.0s 有声窗核对固定增益对齐。
        let v0 = sr as usize * 3 * 2;
        let v1 = (sr as usize * 5).min(pcm.len() / 2) * 2;
        if v1 > v0 {
            l2s_in = measure_ref_ch(&pcm[v0..v1], sr, mono_ref).0;
            l2s_out = measure_ref_ch(&rendered[v0..v1], sr, mono_ref).0;
        }
    }

    // 1 秒分段响度（跳过首 1s）：固定以“输入该 1s 窗 > -50 LUFS”筛选同一批窗口，避免增益放大后
    // 原本低于 -50 的安静窗被纳入输出统计而造成跨度口径不一致。
    let mut l1s_min = f64::INFINITY;
    let mut l1s_max = f64::NEG_INFINITY;
    let mut il1s_min = f64::INFINITY;
    let mut il1s_max = f64::NEG_INFINITY;
    let mut dyn_gain_err_max = 0.0f64;
    let fixed_gain = proc.meter.fixed_gain_db;
    let g_fixed_for_err = fixed_gain.unwrap_or(0.0) as f64;
    let sec_f = sr as usize;
    let mut s0 = sec_f;
    while (s0 + sec_f) * 2 <= rendered.len() {
        let (li, _) = measure_ref_ch(&pcm[s0 * 2..(s0 + sec_f) * 2], sr, mono_ref);
        if li.is_finite() && li > MUTE_SHORT_LUFS {
            let (l1, _) = measure_ref_ch(&rendered[s0 * 2..(s0 + sec_f) * 2], sr, mono_ref);
            if l1.is_finite() {
                l1s_min = l1s_min.min(l1);
                l1s_max = l1s_max.max(l1);
                il1s_min = il1s_min.min(li);
                il1s_max = il1s_max.max(li);
                if fixed_gain.is_some() {
                    let err = ((l1 - li) - g_fixed_for_err).abs();
                    if err > dyn_gain_err_max {
                        dyn_gain_err_max = err;
                    }
                }
            }
        }
        s0 += sec_f;
    }
    let in_1s_span = if il1s_max >= il1s_min { il1s_max - il1s_min } else { f64::NAN };
    let sp = rendered.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
    let clipped_samples = rendered.iter().filter(|&&x| x.abs() >= 1.0).count();

    PassMetrics {
        out_pcm: rendered,
        i_out,
        tp_out,
        l2s_out,
        l2s_in,
        i_in,
        tp_in,
        fixed_gain: proc.meter.fixed_gain_db,
        cache_hit: proc.meter.cache_hit,
        max_up_db_s: max_up,
        max_down_db_s: max_down,
        lim_events,
        lim_max_gr_db: max_gr,
        lim_max_stage_gr_db: max_stage,
        lim_active_s,
        final_gain_db: proc.meter.goal_gain_db,
        sec_max_gr: sec_buckets,
        l1s_min,
        l1s_max,
        in_1s_span,
        dyn_gain_err_max,
        sample_peak_dbfs: linear_to_db(sp as f64),
        clipped_samples,
    }
}

#[cfg(test)]
fn write_wav_f32le(path: &std::path::Path, pcm: &[f32], sr: u32) {
    use std::io::Write;
    let data_bytes = (pcm.len() * 4) as u32;
    let mut f = std::fs::File::create(path).unwrap();
    f.write_all(b"RIFF").unwrap();
    f.write_all(&(36 + data_bytes).to_le_bytes()).unwrap();
    f.write_all(b"WAVEfmt ").unwrap();
    f.write_all(&16u32.to_le_bytes()).unwrap();
    f.write_all(&3u16.to_le_bytes()).unwrap(); // WAVE_FORMAT_IEEE_FLOAT
    f.write_all(&2u16.to_le_bytes()).unwrap();
    f.write_all(&sr.to_le_bytes()).unwrap();
    f.write_all(&(sr * 8).to_le_bytes()).unwrap();
    f.write_all(&8u16.to_le_bytes()).unwrap();
    f.write_all(&32u16.to_le_bytes()).unwrap();
    f.write_all(b"data").unwrap();
    f.write_all(&data_bytes.to_le_bytes()).unwrap();
    let mut buf = Vec::with_capacity(data_bytes as usize);
    for &s in pcm {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    f.write_all(&buf).unwrap();
}

#[test]
#[ignore]
fn loudness_corpus_acceptance() {
    let manifest_path = std::env::var("RUSTDY_LOUDNESS_MANIFEST").expect("set RUSTDY_LOUDNESS_MANIFEST");
    let manifest_file = PathBuf::from(&manifest_path);
    let base_dir = manifest_file.parent().unwrap_or(Path::new(".")).to_path_buf();
    let items: Vec<CorpusItem> = serde_json::from_str(
        &fs::read_to_string(&manifest_file).expect("read manifest"),
    )
    .expect("parse manifest");

    let mut results = Vec::new();
    let mut cat_stats: std::collections::BTreeMap<String, Vec<usize>> = Default::default();

    for (idx, item) in items.iter().enumerate() {
        let path = if Path::new(&item.file).is_absolute() {
            PathBuf::from(&item.file)
        } else {
            base_dir.join(&item.file)
        };
        let dec = decode_wav_stereo(&path);
        let (pcm, orig_s) = loop_crossfade_to(&dec.pcm, dec.sr, 16.0);
        let dur_us = (pcm.len() as i64 * 1_000_000) / (2 * dec.sr as i64);
        let src_ch = item.channels.unwrap_or(dec.src_channels);
        let ctx = TrackContext::vod(&format!("corpus-item-{}-{}", idx, item.file), dur_us, src_ch);

        let store = LoudnessStore::new_in_memory();
        let p1 = run_corpus_pass(dec.sr, &pcm, store.clone(), ctx.clone(), true);
        let cached_entry = store.lookup_entry(&ctx.key);
        let p2 = run_corpus_pass(dec.sr, &pcm, store.clone(), ctx.clone(), true);
        // 开关关闭基线输出只跑一次核对（前 2 个样本足够验证真实素材零副作用）
        if idx < 2 {
            let off = run_corpus_pass(dec.sr, &pcm, store.clone(), ctx.clone(), false);
            assert_eq!(off.out_pcm, pcm, "关闭均衡时真实语料必须逐样本原样输出");
        }

        assert!(p1.tp_out <= -0.9, "{} pass1 TP_out 超 -0.9: {}", item.file, p1.tp_out);
        assert!(p2.tp_out <= -0.9, "{} pass2 TP_out 超 -0.9: {}", item.file, p2.tp_out);
        assert!(p1.lim_max_stage_gr_db <= 6.001, "限幅本级 >6dB: {}", p1.lim_max_stage_gr_db);
        assert!(p1.max_up_db_s <= 1.05, "点播升增益超 1dB/s: {}", p1.max_up_db_s);
        assert!(p1.max_down_db_s <= 3.15, "点播降增益超 3dB/s: {}", p1.max_down_db_s);

        assert!(p2.cache_hit, "{} 覆盖率足够却未命中缓存", item.file);
        let g2 = p2.fixed_gain.unwrap_or(0.0) as f64;
        let dev_2s_gain_expect = if p2.l2s_in.is_finite() && p2.l2s_out.is_finite() {
            p2.l2s_out - (p2.l2s_in + g2)
        } else {
            0.0
        };
        // 若前 2s 内限幅/安全保险介入，额外响度下降等于限幅衰减量，归入容差；固定乘子本身由下方 up/down < 0.05 严格验证。
        let dev_2s_tol = 0.5 + p2.lim_max_gr_db.max(0.0) as f64;
        assert!(dev_2s_gain_expect.abs() < dev_2s_tol, "前2s与目标增益预期偏差超容差: {} (tol={})", dev_2s_gain_expect, dev_2s_tol);
        // 任务单：限幅是保险，预期几乎不触发、触发说明原因。
        // 理论输出 TP 低于 -1.25 dBTP（留足 -1.05 保险线余量）时必须零触发；
        // 若素材本身峰值逼近天花板，固定增益按 min(-14-I, -1-TP) 把峰值精确放在 -1.0 dBTP，允许保险级微触但不得大幅压缩。
        let p2_theory_tp = p1.tp_in + g2;
        if p2_theory_tp < -1.25 {
            assert!(p2.lim_events == 0, "有余量样本缓存固定增益触发限幅 {} 次", p2.lim_events);
        } else {
            assert!(p2.lim_max_gr_db <= 1.5, "TP 顶格样本重播保险减量过大: {}", p2.lim_max_gr_db);
        }
        assert!(p2.max_up_db_s < 0.05 && p2.max_down_db_s < 0.05, "固定增益不应爬坡");
        assert_eq!(p1.clipped_samples + p2.clipped_samples, 0, "不得出现满幅削波样本");
        if p1.in_1s_span.is_finite() && p1.in_1s_span > 0.5 && p2.lim_max_gr_db < 0.2 {
            // 重播固定增益且保险零介入时：各 1s 窗增益偏移必须等于 g2（纯线性乘子不改动态跨度）。
            let p2_span = p2.l1s_max - p2.l1s_min;
            assert!((p2_span - p1.in_1s_span).abs() < 0.25, "{} 重播 1s 动态跨度改变: in={} out={}", item.file, p1.in_1s_span, p2_span);
        }

        let pcm_dir = std::env::var("RUSTDY_LOUDNESS_PCM_DIR").ok().map(PathBuf::from);
        if let Some(dir) = &pcm_dir {
            fs::create_dir_all(dir).unwrap();
            write_wav_f32le(&dir.join(format!("in_{:02}.wav", idx)), &pcm, dec.sr);
            write_wav_f32le(&dir.join(format!("p1_{:02}.wav", idx)), &p1.out_pcm, dec.sr);
            write_wav_f32le(&dir.join(format!("p2_{:02}.wav", idx)), &p2.out_pcm, dec.sr);
        }
        let span_ratio = if p1.in_1s_span.is_finite() && p1.in_1s_span > 0.5 {
            (p1.l1s_max - p1.l1s_min) / p1.in_1s_span
        } else {
            f64::NAN
        };

        // 缓存是否受 +12dB / 峰值余量限制而不能精确达到 -14 LUFS：检查理论目标是否与固定增益一致
        let theory_g_to_target = TARGET_LUFS - p1.i_in;
        let gain_matches_target = (g2 - theory_g_to_target.clamp(MIN_GAIN_DB, MAX_GAIN_DB)).abs() < 0.05
            && (g2 - theory_g_to_target).abs() < 0.05;
        let i_err_to_target = (p2.i_out - TARGET_LUFS).abs();
        if gain_matches_target && p2.lim_max_gr_db < 0.2 {
            assert!(i_err_to_target < 0.5, "未受限样本缓存目标偏差 {} 超 0.5 LU", i_err_to_target);
        }

        let obj = serde_json::json!({
            "file": path.file_name().unwrap().to_string_lossy(),
            "category": item.category,
            "sr": dec.sr,
            "channels": src_ch,
            "orig_sec": (orig_s * 100.0).round() / 100.0,
            "play_sec": ((pcm.len() / 2) as f64 / dec.sr as f64 * 100.0).round() / 100.0,
            "in_i_lufs": (p1.i_in * 100.0).round() / 100.0,
            "in_tp_dbtp": (p1.tp_in * 100.0).round() / 100.0,
            "p1_goal_end_db": (p1.final_gain_db as f64 * 100.0).round() / 100.0,
            "p1_i_lufs": (p1.i_out * 100.0).round() / 100.0,
            "p1_tp_dbtp": (p1.tp_out * 100.0).round() / 100.0,
            "p1_up_db_s": (p1.max_up_db_s as f64 * 1000.0).round() / 1000.0,
            "p1_down_db_s": (p1.max_down_db_s as f64 * 1000.0).round() / 1000.0,
            "p1_lim_events": p1.lim_events,
            "p1_lim_active_s": (p1.lim_active_s as f64 * 100.0).round() / 100.0,
            "p1_lim_max_gr_db": (p1.lim_max_gr_db as f64 * 100.0).round() / 100.0,
            "p1_lim_max_stage_gr_db": (p1.lim_max_stage_gr_db as f64 * 100.0).round() / 100.0,
            "in_plr_lu": ((p1.tp_in - p1.i_in) * 100.0).round() / 100.0,
            "p2_lim_max_gr_db": (p2.lim_max_gr_db as f64 * 100.0).round() / 100.0,
            "p2_lim_max_stage_gr_db": (p2.lim_max_stage_gr_db as f64 * 100.0).round() / 100.0,
            "p2_lim_active_s": (p2.lim_active_s as f64 * 100.0).round() / 100.0,
            "p2_max_up_db_s": (p2.max_up_db_s as f64 * 1000.0).round() / 1000.0,
            "p2_max_down_db_s": (p2.max_down_db_s as f64 * 1000.0).round() / 1000.0,
            "p1_1s_lufs_span": ((p1.l1s_max - p1.l1s_min) * 100.0).round() / 100.0,
            "p2_1s_lufs_span": ((p2.l1s_max - p2.l1s_min) * 100.0).round() / 100.0,
            "p2_1s_gain_err_max_lu": (p2.dyn_gain_err_max * 1000.0).round() / 1000.0,
            "in_1s_lufs_span": if p1.in_1s_span.is_finite() { serde_json::Value::from((p1.in_1s_span * 100.0).round() / 100.0) } else { serde_json::Value::Null },
            "p1_1s_span_ratio": if span_ratio.is_finite() { serde_json::Value::from((span_ratio * 1000.0).round() / 1000.0) } else { serde_json::Value::Null },
            "p1_sample_peak_dbfs": (p1.sample_peak_dbfs * 100.0).round() / 100.0,
            "p2_sample_peak_dbfs": (p2.sample_peak_dbfs * 100.0).round() / 100.0,
            "p1_clipped_samples": p1.clipped_samples,
            "p2_clipped_samples": p2.clipped_samples,
            "p1_lufs_1s_sec_gr": p1.sec_max_gr.iter().map(|g| (*g as f64 * 100.0).round() / 100.0).collect::<Vec<_>>(),
            "cov_written": cached_entry.as_ref().map(|e| (e.coverage * 1000.0).round() / 1000.0),
            "p2_fixed_g_db": (g2 * 1000.0).round() / 1000.0,
            "p2_cache_hit": p2.cache_hit,
            "p2_i_lufs": (p2.i_out * 100.0).round() / 100.0,
            "p2_first2s_lufs": (p2.l2s_out * 100.0).round() / 100.0,
            "p2_first2s_dev_from_gain_exp": (dev_2s_gain_expect * 1000.0).round() / 1000.0,
            "p2_tp_dbtp": (p2.tp_out * 100.0).round() / 100.0,
            "p2_lim_events": p2.lim_events,
            "p2_unconstrained_by_cap": gain_matches_target,
            "p2_i_err_to_target_lu": (i_err_to_target * 100.0).round() / 100.0,
        });
        println!("{}", serde_json::to_string(&obj).unwrap());
        cat_stats.entry(item.category.clone()).or_default().push(idx);
        results.push(obj);
    }

    if let Ok(out_path) = std::env::var("RUSTDY_LOUDNESS_OUT") {
        fs::write(out_path, serde_json::to_string_pretty(&results).unwrap()).unwrap();
    }
    println!("corpus acceptance done: {} clips OK", results.len());
}

#[test]
fn synthetic_sine_and_pink_noise_converge_to_target_without_clip() {
    let sr = 48000u32;
    // 1) 正弦两种电平（小声 -24 LUFS、大声 -6 LUFS）：余量充足，纯线性收敛到 -14±0.2，限幅零触发。
    for (name, target_i) in [("sine_quiet_-24LUFS", -24.0), ("sine_loud_-6LUFS", -6.0)] {
        let secs = 18usize;
        let rms_t = 10f64.powf((target_i + 0.691) / 20.0);
        let amp = (rms_t * std::f64::consts::SQRT_2) as f32;
        let mut pcm = Vec::with_capacity(sr as usize * secs * 2);
        for i in 0..(sr as usize * secs) {
            let s = (std::f32::consts::TAU * 1000.0 * i as f32 / sr as f32).sin() * amp;
            pcm.push(s);
            pcm.push(s);
        }
        let store = LoudnessStore::new_in_memory();
        let mut proc = LoudnessProcessor::new(sr, store, true);
        proc.configure(TrackContext::vod(name, (secs as i64) * 1_000_000, 2), LoudnessStart::Fresh);
        let rendered = collect_stream(&mut proc, &pcm, 1.0, 960, |_, _, _, _| {});
        let tail_off = 11 * sr as usize * 2;
        let (i_tail, tp_tail) = measure_ref(&rendered[tail_off..], sr);
        let (_, tp_full) = measure_ref(&rendered, sr);
        let clipped = rendered.iter().filter(|&&x| x.abs() >= 1.0).count();
        println!("synthetic {}: I_tail={:.3} TP_tail={:.3} TP_full={:.3} clipped={}", name, i_tail, tp_tail, tp_full, clipped);
        assert!((i_tail - TARGET_LUFS).abs() <= 0.2, "{} 末段未收敛 -14: {}", name, i_tail);
        assert!(tp_full <= -0.9, "{} TP 超限 {}", name, tp_full);
        assert_eq!(clipped, 0);
    }

    // 2) 低波峰因数粉谱噪声（24 个 1/sqrt(f) 振幅多正弦叠加，PLR < 13 LU 纯线性余量预算内）：
    //    不加限幅也应收敛 -14±0.3、TP≤-0.9、0 削波。
    {
        let secs = 18usize;
        let n = sr as usize * secs;
        let mut mono = vec![0.0f32; n];
        for k in 1..=24usize {
            let fk = 130.0 * (k as f32).powf(1.18);
            let a = 1.0 / (k as f32).sqrt();
            let ph = (k as f32 * 2.399_963) % std::f32::consts::TAU;
            for (i, m) in mono.iter_mut().enumerate() {
                *m += a * (std::f32::consts::TAU * fk * i as f32 / sr as f32 + ph).sin();
            }
        }
        let mut pcm = Vec::with_capacity(n * 2);
        for &m in &mono {
            pcm.push(m * 0.06);
            pcm.push(m * 0.06);
        }
        let (i0, _) = measure_ref(&pcm, sr);
        let sc = db_to_linear((-22.0 - i0) as f32);
        for x in &mut pcm {
            *x *= sc;
        }
        let (i_in, tp_in) = measure_ref(&pcm, sr);
        assert!(tp_in - i_in < 12.5, "测试前提：粉谱多正弦 PLR 应在纯线性余量内，实得 {}", tp_in - i_in);
        let store = LoudnessStore::new_in_memory();
        let mut proc = LoudnessProcessor::new(sr, store, true);
        proc.configure(TrackContext::vod("pinkish-lowcrest", (secs as i64) * 1_000_000, 2), LoudnessStart::Fresh);
        let rendered = collect_stream(&mut proc, &pcm, 1.0, 960, |_, _, _, _| {});
        let (i_tail, tp_tail) = measure_ref(&rendered[11 * sr as usize * 2..], sr);
        let (_, tp_full) = measure_ref(&rendered, sr);
        let clipped = rendered.iter().filter(|&&x| x.abs() >= 1.0).count();
        println!("synthetic pink_spectrum_lowcrest: I_in={:.2} TP_in={:.2} I_tail={:.3} TP_tail={:.3} TP_full={:.3}", i_in, tp_in, i_tail, tp_tail, tp_full);
        assert!((i_tail - TARGET_LUFS).abs() <= 0.3, "低波峰粉谱噪声末段未收敛 -14: {}", i_tail);
        assert!(tp_full <= -0.9, "低波峰粉谱噪声 TP 超限 {}", tp_full);
        assert_eq!(clipped, 0);
    }

    // 3) 自然高斯粉噪（PLR≈14.4 LU > 13 LU 预算）：不硬压峰值，应收敛到峰值余量帽允许的理论整体增益且 TP≤-0.9。
    {
        let secs = 18usize;
        let pcm = synth_pink_seconds(sr, secs as f32, 0.05, 778);
        let (i_in, tp_in) = measure_ref(&pcm, sr);
        let store = LoudnessStore::new_in_memory();
        let mut proc = LoudnessProcessor::new(sr, store, true);
        proc.configure(TrackContext::vod("pink-gaussian-cap", (secs as i64) * 1_000_000, 2), LoudnessStart::Fresh);
        let rendered = collect_stream(&mut proc, &pcm, 1.0, 960, |_, _, _, _| {});
        let (i_tail, _) = measure_ref(&rendered[11 * sr as usize * 2..], sr);
        let (_, tp_full) = measure_ref(&rendered, sr);
        let g_cap = (CEILING_DBTP - tp_in).clamp(MIN_GAIN_DB, MAX_GAIN_DB);
        let i_exp = (i_in + g_cap).min(TARGET_LUFS);
        println!("synthetic pink_gaussian_headroom_cap: I_in={:.2} TP_in={:.2} g_cap={:.2} I_tail={:.3} exp={:.3} TP_full={:.3}", i_in, tp_in, g_cap, i_tail, i_exp, tp_full);
        assert!((i_tail - i_exp).abs() < 0.8, "高斯粉噪末段 {} 与余量帽预期 {} 偏差超 0.8", i_tail, i_exp);
        assert!(tp_full <= -0.9, "高斯粉噪 TP 超限 {}", tp_full);
        assert_eq!(rendered.iter().filter(|&&x| x.abs() >= 1.0).count(), 0);
    }
}

#[test]
fn mono_source_dual_mono_playback_matches_per_speaker_target_lufs() {
    // 单声道源在引擎中按 dual-mono（L=R 同信号）播放；测量按 1ch BS.1770，避免 L+R 相加导致 -3 dB 系统偏轻。
    for &sr in &[44100u32, 48000u32] {
        let stereo_src = synth_pink_seconds(sr, 14.0, 0.05, 778 + sr as u64);
        let mut mono_v: Vec<f32> = stereo_src.chunks_exact(2).map(|c| c[0]).collect();
        let mono_wav: Vec<f32> = mono_v.iter().flat_map(|&x| [x, x]).collect();
        let (i0, _) = measure_ref_ch(&mono_wav, sr, true);
        let norm_scale = db_to_linear((-20.0 - i0) as f32);
        for v in &mut mono_v {
            *v *= norm_scale;
        }
        let mut pcm = Vec::with_capacity(mono_v.len() * 2);
        for v in mono_v {
            pcm.push(v);
            pcm.push(v); // 纯 L=R 单声道源 dual-mono
        }
        let (i_in_mono, _) = measure_ref_ch(&pcm, sr, true);
        assert!((i_in_mono - (-20.0)).abs() < 0.2, "归一后单声道输入应接近 -20 LUFS，实得 {}", i_in_mono);
        let store = LoudnessStore::new_in_memory();
        let mut proc = LoudnessProcessor::new(sr, store.clone(), true);
        proc.configure(TrackContext::vod(&format!("mono-test-{}", sr), 14_000_000, 1), LoudnessStart::Fresh);
        let rendered = collect_stream(&mut proc, &pcm, 1.0, 960, |_, _, _, _| {});
        proc.meter.finish(&proc.atomics); // 自然播完：按完整覆盖率持久化整曲 I 与 TP
        // 检查输出仍严格 L=R（声像/声道结构未被改变）
        for f in rendered.chunks_exact(2) {
            assert_eq!(f[0].to_bits(), f[1].to_bits(), "dual-mono 输出 L 与 R 必须一致");
        }
        // 初播前段按 1 dB/s 限速爬坡会拉低全段均值，收敛后偏差取末 4s 稳态窗衡量。
        // 高斯粉噪 PLR≈14.4 LU 高于 -14 LUFS 在 -1 dBTP 顶下的纯线性余量预算（13 LU），保音质不硬压峰值时
        // 末段应收敛到峰值余量允许的理论整体增益 min(-14-I, -1-TP)，而不是靠限幅把峰压掉 1.4 dB 来凑 -14。
        let tail_off = 10 * sr as usize * 2;
        let (i_tail_per_spk, tp_out) = measure_ref_ch(&rendered[tail_off..], sr, true);
        let (_, tp_full_in_early) = measure_ref_ch(&pcm, sr, true);
        let g_pk_cap_exp = (CEILING_DBTP - tp_full_in_early).clamp(MIN_GAIN_DB, MAX_GAIN_DB);
        assert!(g_pk_cap_exp < TARGET_LUFS - i_in_mono, "测试前提：粉噪样本应处于峰值余量受限区");
        let i_tail_exp = i_in_mono + g_pk_cap_exp;
        assert!(i_tail_per_spk <= TARGET_LUFS + 0.3, "sr={} 粉噪末段不得超过目标+0.3: {}", sr, i_tail_per_spk);
        assert!((i_tail_per_spk - i_tail_exp).abs() < 0.8, "sr={} 粉噪末4s每扬声器响度 {} 与峰值余量下纯线性预期 {} 偏差超 0.8 LU", sr, i_tail_per_spk, i_tail_exp);
        assert!(tp_out <= -0.9, "mono TP 超限 {}", tp_out);

        // 重播命中缓存固定增益：第一帧即固定增益，固定增益严格等于任务公式 min(-14-I, -1-TP, +12)
        let (i_full_in, tp_full_in) = measure_ref_ch(&pcm, sr, true);
        let g_fix_exp = (TARGET_LUFS - i_full_in).min(CEILING_DBTP - tp_full_in).clamp(MIN_GAIN_DB as f64, MAX_GAIN_DB as f64);
        let mut proc_rep = LoudnessProcessor::new(sr, store, true);
        proc_rep.configure(TrackContext::vod(&format!("mono-test-{}", sr), 14_000_000, 1), LoudnessStart::Fresh);
        assert!(proc_rep.meter.cache_hit, "重播必须命中 mono 缓存");
        let g2 = proc_rep.meter.fixed_gain_db.unwrap() as f64;
        assert!((g2 - g_fix_exp).abs() < 0.15, "mono 缓存固定增益 {} 与任务公式预期 {} 不符", g2, g_fix_exp);
        let rendered_rep = collect_stream(&mut proc_rep, &pcm, 1.0, 960, |_, _, _, _| {});
        let (i_rep_per_spk, tp_rep_out) = measure_ref_ch(&rendered_rep, sr, true);
        let (i_rep_stereo_sum, _) = measure_ref(&rendered_rep, sr);
        assert!(tp_rep_out <= -0.9, "mono 重播 TP 超限 {}", tp_rep_out);
        assert!((i_rep_per_spk - (i_full_in + g2)).abs() < 0.4, "mono 重播响度应等于 输入I + 固定增益（保险微触除外），实得 {}", i_rep_per_spk);
        assert!((i_rep_stereo_sum - (i_rep_per_spk + 3.0103)).abs() < 0.15, "立体声 2ch 求和口径应恰高 3.01 LU");

        // 低峰值 1 kHz 正弦：不受 TP 帽约束，初播收敛末 4s 与重播整条都必须精确 -14±0.5
        let mut sine_pcm = Vec::with_capacity(sr as usize * 12 * 2);
        let rms_t = 10f64.powf((-20.0 + 0.691) / 20.0);
        let amp = (rms_t * std::f64::consts::SQRT_2) as f32;
        for i in 0..(sr as usize * 12) {
            let s = (std::f32::consts::TAU * 1000.0 * i as f32 / sr as f32).sin() * amp;
            sine_pcm.push(s);
            sine_pcm.push(s);
        }
        let (i_sine_in, _) = measure_ref_ch(&sine_pcm, sr, true);
        let store2 = LoudnessStore::new_in_memory();
        let mut proc2 = LoudnessProcessor::new(sr, store2.clone(), true);
        let key_s = format!("mono-sine-{}", sr);
        proc2.configure(TrackContext::vod(&key_s, 12_000_000, 1), LoudnessStart::Fresh);
        let rendered2 = collect_stream(&mut proc2, &sine_pcm, 1.0, 960, |_, _, _, _| {});
        proc2.meter.finish(&proc2.atomics);
        let tail2 = 8 * sr as usize * 2;
        let (i_sine_per_spk, _) = measure_ref_ch(&rendered2[tail2..], sr, true);
        assert!((i_sine_per_spk - TARGET_LUFS).abs() < 0.5, "sr={} 单声道正弦收敛后每扬声器响度 {} 未达 -14±0.5", sr, i_sine_per_spk);

        let mut proc2_rep = LoudnessProcessor::new(sr, store2, true);
        proc2_rep.configure(TrackContext::vod(&key_s, 12_000_000, 1), LoudnessStart::Fresh);
        assert!(proc2_rep.meter.cache_hit, "sine 重播必须命中缓存");
        let rendered2_rep = collect_stream(&mut proc2_rep, &sine_pcm, 1.0, 960, |_, _, _, _| {});
        let (i_sine_rep, _) = measure_ref_ch(&rendered2_rep, sr, true);
        assert!((i_sine_in + proc2_rep.meter.fixed_gain_db.unwrap() as f64 - i_sine_rep).abs() < 0.2);
        assert!((i_sine_rep - TARGET_LUFS).abs() < 0.5, "sr={} 单声道正弦重播整条响度 {} 未对齐 -14±0.5", sr, i_sine_rep);
    }
}

#[test]
#[ignore]
fn loudness_cpu_perf_bench() {
    let sr = 48000u32;
    // 60 秒真实感粉噪循环成 10 分钟，按 20 ms 端点块测 开关=关 与 开关=开 的 CPU 单核占用。
    let base = synth_pink_seconds(sr, 10.0, 0.06, 4242);
    let total_sec = 600.0f64;
    let total_f = (sr as f64 * total_sec) as usize;

    for enabled in [false, true] {
        let store = LoudnessStore::new_in_memory();
        let mut proc = LoudnessProcessor::new(sr, store, enabled);
        proc.configure(TrackContext::vod("perf-case", (total_sec * 1e6) as i64, 2), LoudnessStart::Fresh);
        // 预热 1 秒不计入测量
        let mut wpos = 0usize;
        while wpos < sr as usize {
            let n = 960;
            let p = wpos % (base.len() / 2);
            let avail = (base.len() / 2 - p).min(n);
            proc.push(&base[p * 2..(p + avail) * 2], (wpos as i64 * 1_000_000) / sr as i64, 1.0);
            if avail < n {
                proc.push(&base[..(n - avail) * 2], ((wpos + avail) as i64 * 1_000_000) / sr as i64, 1.0);
            }
            wpos += n;
            let _ = proc.drain(n, 1.0, &mut DspChunkStats::default());
        }
        let mut out_sink = 0.0f32;
        let start = Instant::now();
        let mut pos = 0usize;
        let block = 960usize;
        while pos < total_f {
            if proc.available_frames() < block * 4 {
                let p = pos % (base.len() / 2);
                let n = block.min(base.len() / 2 - p);
                let take = n.min(block);
                proc.push(&base[p * 2..(p + take) * 2], (pos as i64 * 1_000_000) / sr as i64, 1.0);
                pos += take;
            }
            let (o, _) = proc.drain(block, 1.0, &mut DspChunkStats::default());
            if !o.is_empty() {
                out_sink += o[o.len() - 1];
            }
        }
        let elapsed_s = start.elapsed().as_secs_f64();
        let audio_s = pos as f64 / sr as f64;
        let cpu_pct = elapsed_s / audio_s * 100.0;
        let blocks_fed = proc.meter.blocks_fed;
        let res = serde_json::json!({
            "enabled": enabled,
            "audio_sec": (audio_s * 10.0).round() / 10.0,
            "elapsed_ms": (elapsed_s * 1000.0 * 100.0).round() / 100.0,
            "cpu_single_core_pct": (cpu_pct * 1000.0).round() / 1000.0,
            "meter_blocks_fed": blocks_fed,
            "sink": (out_sink * 1000.0).round() / 1000.0,
        });
        println!("PERF {}", res);
        if enabled {
            assert_eq!(blocks_fed, (audio_s as u64 * 10), "开启时应确实测量");
            assert!(cpu_pct < 15.0, "开启 CPU 单核超 15%: {}", cpu_pct);
        } else {
            assert_eq!(blocks_fed, 0, "关闭时 ebur128 必须零测量");
        }
        if let Ok(p) = std::env::var("RUSTDY_LOUDNESS_PERF_OUT") {
            let line = format!("{}\n", res);
            use std::io::Write;
            if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&p) {
                let _ = f.write_all(line.as_bytes());
            }
        }
    }
}


