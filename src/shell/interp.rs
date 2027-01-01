use super::*;

impl Shell {
    /// 1.0.16：把真实帧 B 交给插帧管线，并在 A→B 之间渲染 `n-1` 张合成帧送显。
    ///
    /// 返回实际插入的合成帧数（0 表示没有可用光流对，调用方直接画真实帧）。
    ///
    /// 节拍模型：
    /// * 源帧间隔 `src_dt = 1/源fps`，目标间隔 `dst_dt = 1/interp_target_hz`；
    /// * 每个源间隔应插入 `n = round(target/src)` 帧（含真实帧 B 共 n 帧）；
    /// * 合成帧时间位置 `t_i = i / n`（i = 1..n-1），匀速推进、不产生节奏抖动。
    ///
    /// 安全阀：
    /// * 单次光流耗时连续超预算 12 帧（或单次超预算 >20%）→ 自动降一档质量（自动最低到请求档-1）
    /// * 任何 GPU 调用失败 → 返回 Err，调用方关闭插帧并回退到原始送显路径。
    #[allow(clippy::too_many_arguments)]
    /// v1.0.39：预算不足降一档：先降画质档（2→1→0），最低档仍超预算则沿面板整除阶梯
    /// 降低输出帧率（72→48→36…，仍整除面板且 ≥30fps）。
    /// 返回 (降档前, 降档后, 是否需要重建 GPU 管线)；已无档可降返回 None。
    /// 口径 A：返回连续大幅超预算（>预算×1.20）的持续墙钟时长（ms）；中断即清零。
    pub(super) fn interp_overrun_sustained_ms(&mut self, cost_ms: f32, budget_ms: f32) -> f32 {
        if cost_ms > budget_ms * INTERP_SEVERE_OVERRUN_FACTOR {
            let t0 = *self.interp_over_since.get_or_insert_with(Instant::now);
            t0.elapsed().as_secs_f32() * 1000.0
        } else {
            self.interp_over_since = None;
            0.0
        }
    }

    pub(super) fn interp_budget_downgrade(&mut self) -> Option<(String, String, bool)> {
        // 1.0.39 滞回修复：自动降档最多到「请求档 - 1」一次；请求均衡/画质已自动降过
        // 一档后不再继续降画质或降输出阶梯（防止 q2→q1→q0 / 连降两档）。
        let auto_floor = interp_auto_floor(self.interp_requested_quality);
        if self.interp_quality > auto_floor {
            let old_q = self.interp_quality.min(2) as usize;
            self.interp_quality = self.interp_quality.saturating_sub(1).min(2);
            let new_q = self.interp_quality as usize;
            // v1.1.3：记录降档时间与升档冷却退避（4s 内被打回则冷却翻倍封顶 60s，否则重置 10s）。
            let ago = self.interp_last_upgrade_attempt.map(|t| t.elapsed().as_secs_f32());
            self.interp_upgrade_cooldown_secs =
                interp_next_upgrade_cooldown(self.interp_upgrade_cooldown_secs, ago);
            self.interp_last_upgrade_attempt = None;
            self.interp_last_tier_change = Some(Instant::now());
            self.interp_occl_recover_since = None;
            self.interp_late_streak = 0;
            self.interp_over_budget = 0;
            self.interp_over_since = None;
            return Some((
                format!("画质 {}", INTERP_QUALITY_NAMES[old_q]),
                format!("画质 {}", INTERP_QUALITY_NAMES[new_q]),
                true,
            ));
        }
        // 性能档(q0)是用户显式请求的档位时，仍可按面板整除阶梯降低输出帧率（合并
        // feat/interp-pacing 的预算阶梯），但不会在 q1/q2 自动降档后再触发第二跳。
        if self.interp_requested_quality != 0 || self.interp_quality != 0 {
            return None;
        }
        let cur = crate::interp_policy::resolve_output_hz(
            self.display_hz,
            self.interp_target_choice,
            self.interp_out_step,
        );
        let next = crate::interp_policy::ladder_down(self.display_hz, cur)?;
        self.interp_out_step = self.interp_out_step.saturating_add(1);
        self.interp_late_streak = 0;
        self.interp_over_budget = 0;
        self.interp_over_since = None;
        Some((
            format!("输出 {} fps", crate::interp_policy::format_hz(cur)),
            format!("输出 {} fps", crate::interp_policy::format_hz(next)),
            false,
        ))
    }

    /// v1.0.41：统一复位插帧运行时状态（关闭/开启、手动切档/切目标、PTS 跳变、严重降质、
/// 分辨率或 flow_scale 变化都要走这里，避免旧 pending 时序/旧 A/B 纹理残留）。
    pub(super) fn interp_reset_runtime(&mut self, reset_pipeline: bool) {
        self.interp_pending.clear();
        self.interp_pair_ready = false;
        self.interp_swap_pending = false;
        self.interp_swap_pts = None;
        self.interp_had_pair = false;
        self.interp_over_budget = 0;
        self.interp_late_streak = 0;
        self.interp_over_since = None;
        self.interp_slot_phase = 0.0;
        self.interp_pair_t0 = None;
        self.interp_slot0_pts = None;
        self.interp_last_diff = 0.0;
        self.interp_occl_recover_since = None;
        if reset_pipeline {
            self.interp_pipeline_key = None;
            if let Some(rr) = self.rend.as_mut() {
                rr.interp_reset();
            }
        }
    }

    /// P0-A（v1.0.35）：本轮不插帧，立即把 held 里的真实帧 B 画上屏并 Present。
    /// 清空上一对未送出的合成帧，避免旧光流生成的画面对不上新画面；真实帧由 pump 走 held 路径。
    /// v1.0.41：content_pts_us 为画面内容真实 PTS（真实帧即当前帧 PTS），用于音画同步日志。
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn interp_show_real_now(
        &mut self,
        flow_scale: f32,
        fw: i32,
        fh: i32,
        sx: f32,
        sy: f32,
        sw: f32,
        sh: f32,
        rail: f32,
        content_pts_us: i64,
    ) -> u32 {
        // v1.0.39：例外路径（静止跳过/切镜/迟到/降档/不插帧）立即显示最新真实帧，
        // 同时清零时隙网格相位与锚点，下一对正常帧从新网格重新起算。
        self.interp_pending.clear();
        self.interp_slot_phase = 0.0;
        self.interp_pair_t0 = None;
        self.interp_pending.push(PendingSynth {
            t: 1.0,
            due: Instant::now(),
            is_real: true,
            content_pts_us,
        });
        self.interp_pump_pending(flow_scale, fw, fh, sx, sy, sw, sh, rail)
    }

/// v1.0.51：下一帧到达时，把上一对尚未到期的最后 1 个时隙立即补送。
    /// 非 30fps 整除的源（如 29.71fps → 60fps，ratio=2.02）每对会规划 2/3 个时隙，
    /// 最后一个时隙的 due 距离下一帧 PTS 只有约 0.3~0.6ms；旧逻辑在下一对开头直接
    /// `interp_pending.clear()` 把它静默吞掉，目标 60fps 实际只有 49~54fps。
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn interp_flush_pending_early(
        &mut self,
        flow_scale: f32,
        fw: i32,
        fh: i32,
        sx: f32,
        sy: f32,
        sw: f32,
        sh: f32,
        rail: f32,
    ) {
        if self.interp_pending.is_empty() {
            return;
        }
        // 只补偿最后一个（最接近当前时刻）的时隙；若主循环曾卡顿积压多个，旧帧已过展示时机。
        if let Some(mut last) = self.interp_pending.pop() {
            self.interp_pending.clear();
            last.due = Instant::now();
            self.interp_pending.push(last);
        }
        self.interp_pump_pending(flow_scale, fw, fh, sx, sy, sw, sh, rail);
    }

    /// v1.0.51：沿输出时隙网格连续推进本对的基准时刻。
    /// 旧实现在跳过/退路里直接把 `interp_pair_t0` 清成 None，下一对重新以帧到达时刻为锚点，
    /// 每次跳过都会产生一个 33ms 的节奏缺口（目标 60/90fps 时肉眼可见掉帧）。
    fn interp_next_pair_anchor(&mut self, now_arrival: Instant, src_fps: f32) -> Instant {
        let expected_dt = Duration::from_secs_f32(1.0 / src_fps.max(1.0));
        let tol = expected_dt.mul_f32(0.3).min(Duration::from_millis(6));
        let t_pair = match self.interp_pair_t0 {
            Some(prev) => {
                let exp = prev + expected_dt;
                let diff = if now_arrival >= exp { now_arrival - exp } else { exp - now_arrival };
                if diff <= tol { exp } else { now_arrival }
            }
            None => now_arrival,
        };
        self.interp_pair_t0 = Some(t_pair);
        t_pair
    }

    /// v1.0.51：本对不插帧（切镜/静止/超预算/无前瞻）时，仍按时隙网格重复显示当前真实帧 B。
    /// 这样输出仍严格落在 60/90fps 网格上，只牺牲这一对中间帧的平滑度，不牺牲送显节拍。
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn interp_schedule_hold_pair(
        &mut self,
        flow_scale: f32,
        fw: i32,
        fh: i32,
        sx: f32,
        sy: f32,
        sw: f32,
        sh: f32,
        rail: f32,
        cur_pts_us: i64,
        look_pts_us: Option<i64>,
        ratio: f64,
        out_hz: f32,
        src_fps: f32,
        now_arrival: Instant,
    ) -> u32 {
        let slot_dt = Duration::from_secs_f32(1.0 / out_hz.max(24.0));
        let (slots, nslots, next_phase) =
            crate::interp_policy::plan_pair_slots(ratio, self.interp_slot_phase);
        if nslots == 0 {
            return self.interp_show_real_now(flow_scale, fw, fh, sx, sy, sw, sh, rail, cur_pts_us);
        }
        let t_pair = self.interp_next_pair_anchor(now_arrival, src_fps);
        self.interp_out_hz = out_hz;
        self.dbg_target = out_hz;
        self.dbg_src_fps = src_fps;
        self.interp_slot_phase = next_phase;
        self.dbg_n = nslots as i32;
        self.interp_pair_n = self.dbg_n;
        self.interp_pending.clear();
        for s in &slots[..nslots] {
            self.interp_pending.push(PendingSynth {
                t: 0.0,
                due: t_pair + slot_dt.mul_f64(s.offset_slots),
                is_real: false,
                content_pts_us: cur_pts_us,
            });
        }
        let inserted = self.interp_pump_pending(flow_scale, fw, fh, sx, sy, sw, sh, rail);
        // 只有存在前瞻帧（已上传到 slot1）时才需要延迟交换 A/B；
        // look=None 时保持 slot0=当前 B，下一帧到达后会重新上传。
        self.interp_had_pair = false;
        if let Some(lpts) = look_pts_us {
            self.interp_swap_pending = true;
            self.interp_swap_pts = Some(lpts);
            self.interp_pair_ready = true;
            if self.interp_pending.is_empty() {
                self.finish_interp_pair_swap();
            }
        }
        inserted
    }

    fn interp_speed_allows(&self) -> bool {
        let src_fps = self.current_src_fps().unwrap_or(30.0);
        let eff = src_fps * self.play_speed.max(0.25);
        let policy_out = crate::interp_policy::resolve_output_hz(
            self.display_hz,
            self.interp_target_choice,
            self.interp_out_step,
        );
        let out_hz = if policy_out > 0.0 { policy_out } else { self.interp_target_hz };
        out_hz > 0.0 && eff < out_hz * 0.98
    }

    /// 运行时真实生效的插帧开关：用户开了 `interp_on` 且当前不在直播场景时才为 true。
    /// 只旁路运行时行为，绝不修改 `self.interp_on`（设置页开关状态不变），退出直播自动恢复。
    pub(super) fn interp_effectively_on(&self) -> bool {
        if !self.interp_on || !self.interp_speed_allows() {
            return false;
        }
        let is_live_item = self
            .current
            .and_then(|i| self.videos.get(i))
            .map(|v| v.is_live || !v.live_room_id.is_empty())
            .unwrap_or(false);
        let overlay_open = self.live_room.is_some();
        let live_src = matches!(self.feed_source, feed::FeedSource::Live);
        !live_interp_bypass(is_live_item, overlay_open, live_src)
    }

    /// 1.0.22：统一入口——按当前档位/分辨率补送已到期的合成帧。
    /// 抽出来是因为它需要在主循环的**每个分支**都能调用（含队列满的短睡分支）。
    pub(super) unsafe fn interp_pump_due(&mut self) -> u32 {
        if !self.interp_effectively_on() || self.interp_pending.is_empty() || self.slide.is_some() {
            return 0;
        }
        let q = self.interp_quality.min(2) as usize;
        let flow_scale = (INTERP_FLOW_SCALE[q] * self.interp_occl_scale).max(0.3);
        let (sx, sy, sw, sh) = self.stage_rect_phys();
        let rail = ui::RAIL_SAFE * ui::ui_scale();
        let (fw, fh) = self.interp_last_fwfh.unwrap_or((0, 0));
        if fw <= 0 || fh <= 0 {
            return 0;
        }
        self.interp_pump_pending(flow_scale, fw, fh, sx, sy, sw, sh, rail)
    }

    /// 1 秒节流读取插帧画面抖动指标并写入日志 / 性能监视器。
    unsafe fn interp_poll_jitter(&mut self) {
        // v1.0.39：每秒输出一次 waitable + vblank 直方图摘要（用于验收送显节奏是否整除面板）。
        let vblank_due = self
            .vblank_log_at
            .map(|t| t.elapsed() >= Duration::from_secs(1))
            .unwrap_or(true);
        if vblank_due {
            self.vblank_log_at = Some(Instant::now());
            if let Some(rr) = self.rend.as_ref() {
                if rr.vblank.waits > 0 || rr.vblank.samples > 0 {
                    crate::logln!("[vblank] {}", rr.vblank.to_log());
                }
            }
            // v1.0.41：记录“当前上屏画面内容的媒体时间戳”与主时钟的差，
            // 直接验证一帧前瞻后 audio/video 内容时间是否对齐（旧配对约 -1 个源帧）。
            if self.interp_on {
                let master = self
                    .audio
                    .as_ref()
                    .and_then(|a| a.master_us_smooth())
                    .or_else(|| {
                        let b = self.wc_base?;
                        Some(self.wc_pts0 + (b.elapsed().as_secs_f64() * self.play_speed.max(0.25) as f64 * 1e6) as i64)
                    });
                if let (Some(cp), Some(m)) = (self.interp_last_content_pts_us, master) {
                    crate::logln!(
                        "[sync] content_lag_ms={:.1} out_hz={:.1} slot_phase={:.3}",
                        (cp - m) as f64 / 1000.0,
                        self.interp_out_hz,
                        self.interp_slot_phase
                    );
                }
            }
            if self.interp_on {
                let nowi = Instant::now();
                let dt = self
                    .ir_last_t
                    .map(|t| nowi.duration_since(t).as_secs_f32())
                    .unwrap_or(1.0)
                    .max(0.001);
                let dp = self.presented.saturating_sub(self.ir_last_presented);
                crate::logln!(
                    "[interp-rate] present={:.1}/s pairs={} anchor={} synth={} real={} look_none={} static={} late={} cut={} motion={} drop_late={} draw_fail={} target={:.0} skip_total={} errs={}",
                    dp as f32 / dt,
                    self.ir_pairs,
                    self.ir_anchor,
                    self.ir_synth,
                    self.ir_real,
                    self.ir_look_none,
                    self.ir_static,
                    self.ir_late,
                    self.ir_cut,
                    self.ir_motion,
                    self.ir_drop_late,
                    self.ir_draw_fail,
                    self.interp_out_hz,
                    self.dropped_skip,
                    self.errs
                );
                self.ir_pairs = 0;
                self.ir_look_none = 0;
                self.ir_static = 0;
                self.ir_late = 0;
                self.ir_cut = 0;
                self.ir_motion = 0;
                self.ir_anchor = 0;
                self.ir_synth = 0;
                self.ir_real = 0;
                self.ir_drop_late = 0;
                self.ir_draw_fail = 0;
                self.ir_last_presented = self.presented;
                self.ir_last_t = Some(nowi);
            }
        }
        if !self.interp_effectively_on() {
            return;
        }
        let sample = match self.rend.as_mut() {
            Some(rr) => rr.interp_poll_jitter(),
            None => return,
        };
        if let Ok(Some(s)) = sample {
            self.interp_e_static = s.e_static;
            self.interp_ghost_pct = s.ghost_pct;
            crate::logln!(
                "[jitter] E_static={:.2} static_bad={:.2}% subtitle_E={:.2} ghost={:.2}% flow_smooth={:.2} fb_err={:.2} fb_bad={:.2}% frames={}",
                s.e_static, s.static_bad_pct, s.subtitle_e, s.ghost_pct,
                s.flow_smooth, s.fb_err, s.fb_bad_pct, s.frames
            );
        }
    }

    /// 1.0.22：距离下一个待送帧到期还有多久（无待送帧返回 0）。
    pub(super) fn interp_next_due_in(&self) -> Duration {
        match self.interp_pending.first() {
            Some(p) => {
                let now = Instant::now();
                if p.due > now { p.due - now } else { Duration::ZERO }
            }
            None => Duration::ZERO,
        }
    }

    /// 1.0.19：把已到期的帧送显（非阻塞，主循环每轮调用）。
    ///
    /// 队列里既有合成帧（t<1，用 interp_synthesize + draw_stage_rgba）也有真实帧
    /// （t=1.0，用 held 里的 AVFrame + draw_stage）。两者共用同一条时隙时间轴。
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn interp_pump_pending(
        &mut self,
        flow_scale: f32,
        fw: i32,
        fh: i32,
        sx: f32,
        sy: f32,
        sw: f32,
        sh: f32,
        rail: f32,
    ) -> u32 {
        if self.interp_pending.is_empty() {
            self.finish_interp_pair_swap();
            self.interp_poll_jitter();
            return 0;
        }
        let slot_dt = Duration::from_secs_f32(1.0 / self.interp_out_hz.max(24.0));
        // v1.0.39：每帧提前 300us 唤醒，用于覆盖 waitable wait + 绘制 + Present 的固定开销，
        // 让 Present 落在目标时隙上；等待用高精度定时器 + 最后 60us 自旋，不再因剩余不足
        // 300us 就 break（旧逻辑会把排空推迟到下一轮主循环，swap 后纹理语义错位）。
        let lead = Duration::from_micros(300);
        let mut sent = 0u32;
        while let Some(p) = self.interp_pending.first().copied() {
            // v1.0.45：非阻塞——未到期就立即返回主循环，由主循环精确短睡后再次调用。
            if Instant::now() + lead < p.due {
                break;
            }
            // 落后超过 2 个时隙：丢弃合成帧保持节奏；真实帧不能丢（它是画面本体）
            let now_i = Instant::now();
            if !p.is_real && now_i.duration_since(p.due) > slot_dt.mul_f32(2.0) {
                self.ir_drop_late = self.ir_drop_late.saturating_add(1);
                self.interp_pending.remove(0);
                continue;
            }
            self.interp_pending.remove(0);

            // v1.0.39：拿到 swapchain 帧延迟对象（waitable）后再合成/绘制，保证每张画面对齐一个输出时隙。
            let live_crop = self.live_cover_crop();
            if let Some(rr) = self.rend.as_mut() {
                rr.wait_frame_latency(2);
            }
            if p.is_real {
                // 例外路径：用 held 里的 AVFrame 绘制
                let ok = if self.held.is_some() {
                    self.draw_held_stage(self.held.unwrap());
                    true
                } else {
                    false
                };
                if !ok {
                    self.ir_draw_fail = self.ir_draw_fail.saturating_add(1);
                    continue;
                }
            } else {
                // P2-2: synthesis stage = flow-warp + composite draw for a synthetic frame.
                let t_syn = Instant::now();
                let ok = {
                    let rr = match self.rend.as_mut() {
                        Some(r) => r,
                        None => return sent,
                    };
                    // t 落在端点（0/1）时直接取 A/B 的 RGBA 纹理，省一次完整光流合成。
                    if let Some(srv) = rr.interp_anchor_srv(p.t) {
                        rr.draw_stage_rgba(&srv, sx, sy, sw, sh, fw, fh, rail, live_crop)
                            .map(|_| true)
                            .unwrap_or(false)
                    } else {
                        match rr.interp_synthesize(p.t, flow_scale, fw as f32 * 0.25) {
                            Ok(srv) => rr
                                .draw_stage_rgba(&srv, sx, sy, sw, sh, fw, fh, rail, live_crop)
                                .map(|_| true)
                                .unwrap_or(false),
                            Err(_) => false,
                        }
                    }
                };
                self.stage_metrics
                    .synth
                    .push(t_syn.elapsed().as_secs_f32() * 1000.0);
                if !ok {
                    self.ir_draw_fail = self.ir_draw_fail.saturating_add(1);
                    continue;
                }
            }
            self.draw_ui_overlay();
            let t_pres = Instant::now();
            let mut present_err: Option<String> = None;
            if let Some(rr) = self.rend.as_mut() {
                if let Err(e) = rr.present_video_frame() {
                    present_err = Some(e);
                }
            }
            self.stage_metrics
                .present
                .push(t_pres.elapsed().as_secs_f32() * 1000.0);
            if let Some(e) = present_err {
                self.errs += 1;
                if self.errs < 10 {
                    crate::logln!("[interp] present: {}", e);
                }
            }
            // v1.0.41：每次真正 Present 的视频帧（真实 anchor 或合成帧）只计一次。
            // 以前入口对真实帧先计一次、pump 又只计合成帧，导致真实帧被重复计数，
            // HUD 90fps 目标下出现 105.5fps 虚高；同时统一记录画面内容时间戳用于音画同步。
            let nowp = Instant::now();
            self.note_video_presented(nowp);
            self.note_present(nowp);
            self.interp_last_content_pts_us = Some(p.content_pts_us);
            if !p.is_real {
                self.synth_presented += 1;
                self.interp_gen_count += 1;
                if p.t <= 0.002 {
                    self.ir_anchor = self.ir_anchor.saturating_add(1);
                } else {
                    self.ir_synth = self.ir_synth.saturating_add(1);
                }
            } else {
                self.real_presented_in_pump += 1;
                self.ir_real = self.ir_real.saturating_add(1);
            }
            sent += 1;
        }
        if self.interp_pending.is_empty() {
            self.finish_interp_pair_swap();
        }
        self.interp_poll_jitter();
        sent
    }
}
