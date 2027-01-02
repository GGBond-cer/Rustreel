use super::*;

impl LiveMultiPane {
    pub(super) fn empty() -> Self {
        LiveMultiPane {
            item: None,
            platform: "douyin".into(),
            room_id: String::new(),
            nickname: String::new(),
            title: String::new(),
            avatar: String::new(),
            online: 0,
            resolving: false,
            resolve_rx: None,
            ext_rx: None,
            ext_request_qn: None,
            ext_need_fetch: false,
            ext_alt_tried: false,
            ext_use_alt: false,
            ext_refetch_streak: 0,
            ext_refetch_window: None,
            ext_refetch_window_count: 0,
            ext_cooldown_until: None,
            ext_wait_since: None,
            ext_auth_login: false,
            ext_fallback_tried: false,
            ext_login_error: String::new(),
            detail_fetched: false,
            pane: None,
            started: None,
            cur_frame: None,
            err: String::new(),
            fails: 0,
            given_up: false,
            muted: true,
            volume: 1.0,
            quality: None,
            diag_prev: (0, 0, 0, 0),
            diag_err_prev: 0,
            diag_audio_prev: 0,
            perf_on: false,
            perf_at: None,
            perf_prev: (0, 0, 0),
            perf_hist: VecDeque::new(),
            perf_vals: std::array::from_fn(|_| String::new()),
            perf_kinds: [0; 7],
            perf_present_fps: 0.0,
            perf_target_fps: 0.0,
            perf_intervals: Vec::new(),
            perf_last_pres: None,
            perf_off: None,
            pace_pts0: None,
            pace_t0: None,
        }
    }
    fn reset_perf(&mut self) {
        self.perf_on = false;
        self.perf_at = None;
        self.perf_prev = (0, 0, 0);
        self.perf_hist.clear();
        for v in self.perf_vals.iter_mut() {
            v.clear();
        }
        self.perf_kinds = [0; 7];
        self.perf_present_fps = 0.0;
        self.perf_target_fps = 0.0;
        self.perf_intervals.clear();
        self.perf_last_pres = None;
        self.perf_off = None;
        self.pace_pts0 = None;
        self.pace_t0 = None;
    }
    pub(super) fn has_room(&self) -> bool {
        !self.room_id.is_empty()
    }
    pub(super) fn is_ext(&self) -> bool {
        self.platform != "douyin"
    }
}

impl LiveMultiPickRow {
    pub(super) fn blank(kind: u8) -> Self {
        LiveMultiPickRow {
            kind,
            platform: String::new(),
            room_id: String::new(),
            nickname: String::new(),
            title: String::new(),
            category: String::new(),
            avatar: String::new(),
            online: 0,
            text: String::new(),
            live_now: false,
            in_use_pane: 0,
            pinned: false,
            can_pin: false,
            can_remove: false,
            followed: false,
            source_tag: String::new(),
            offline_count: 0,
            expanded: false,
            error: false,
            item: None,
        }
    }
    pub(super) fn header(kind: u8, text: impl Into<String>) -> Self {
        let mut r = Self::blank(kind);
        r.text = text.into();
        r
    }
    pub(super) fn placeholder(text: impl Into<String>) -> Self {
        let mut r = Self::blank(9);
        r.text = text.into();
        r
    }
}

impl LiveMulti {
    pub(super) fn new() -> Self {
        LiveMulti {
            layout: 2,
            focus: 0,
            panes: (0..4).map(|_| LiveMultiPane::empty()).collect(),
            queue: Vec::new(),
            last_start: None,
            picker_open: false,
            picker_target: 0,
            picker_tab: 0,
            picker_display: Vec::new(),
            picker_follow: Vec::new(),
            picker_douyin_rec: Vec::new(),
            picker_bili_rec: Vec::new(),
            picker_bili_rec_loading: false,
            picker_bili_rec_error: None,
            picker_bili_rec_rx: None,
            picker_status: std::collections::HashMap::new(),
            picker_status_cache: std::collections::HashMap::new(),
            picker_status_rx: None,
            picker_status_pending: 0,
            picker_status_epoch: 0,
            picker_status_loading: false,
            picker_status_deadline: None,
            picker_status_cancel: None,
            picker_offline_expanded: false,
            picker_unknown_expanded: false,
            picker_pinned_collapsed: false,
            picker_recent_collapsed: false,
            picker_follow_collapsed: false,
            picker_recommend_collapsed: false,
            picker_scroll: 0.0,
            search_text: String::new(),
            search_kw: String::new(),
            search_rows: Vec::new(),
            search_loading: false,
            search_error: None,
            search_rx: None,
            ext_search_rx: None,
            search_platform: String::new(),
            search_seq: 0,
            idle_wait_ms: 0,
            flash: None,
            minimized: false,
            halted: None,
            quality_menu: None,
            volume_menu: None,
            volume_menu_pinned: false,
            vol_drag: None,
            maximized: None,
            pre_max_mute: [true; 4],
            diag_last: Some(Instant::now()),
            diag_ticks: 0,
            diag_rebuilds: 0,
            diag_dirty_n: 0,
            diag_fp_n: 0,
            diag_ms_ui: 0.0,
            diag_ms_draw: 0.0,
            diag_ms_comp: 0.0,
            diag_ms_pres: 0.0,
        }
    }

    pub(super) fn tick_perf(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for i in 0..4usize {
            let due = {
                let p = &self.panes[i];
                p.perf_on && p.perf_at.map(|t| now.duration_since(t) >= Duration::from_millis(950)).unwrap_or(true)
            };
            if !due {
                continue;
            }
            let tier = self.pane_tier_label(i);
            let p = &mut self.panes[i];
            let (w, h, codec_raw, target_fps) = p.pane.as_ref().map(|pp| {
                let m = pp.meta();
                (m.width, m.height, m.codec.clone(), m.fps)
            }).unwrap_or((0, 0, String::new(), 0.0));
            let res = if w > 0 && h > 0 { format!("{}x{}", w, h) } else { String::new() };
            let codec_upper = codec_raw.trim().to_uppercase();
            let codec = if codec_upper.is_empty() {
                "-".to_string()
            } else if codec_upper.contains("HEVC") || codec_upper.contains("H265") || codec_upper.contains("HEV") {
                "HEVC".to_string()
            } else if codec_upper.contains("264") || codec_upper.contains("AVC") {
                "H264".to_string()
            } else {
                codec_upper
            };
            let tier_show = if tier.trim().is_empty() { "-" } else { tier.trim() };
            let (dec, pres, over) = match p.pane.as_ref() {
                Some(pp) => {
                    let s = pp.stats();
                    (s.0, s.1, s.2)
                }
                None => (0, 0, 0),
            };
            let qd = p.pane.as_ref().map(|pp| pp.queue_depth()).unwrap_or(0);
            let (dec_ms, dec_max_ms) = p.pane.as_ref().map(|pp| pp.shared.decode_timing_ms()).unwrap_or((0.0, 0.0));
            let underruns = p.pane.as_ref().map(|pp| pp.shared.audio_underruns()).unwrap_or(0);
            let muted = p.muted;
            let dt = p.perf_at.map(|t| now.duration_since(t).as_secs_f64()).unwrap_or(1.0).clamp(0.2, 5.0);
            let d_dec = dec.saturating_sub(p.perf_prev.0);
            let d_pres = pres.saturating_sub(p.perf_prev.1);
            let dec_fps = d_dec as f64 / dt;
            let pres_fps = d_pres as f64 / dt;
            p.perf_hist.push_back((now, over));
            while p.perf_hist.len() > 2 && p.perf_hist.front().map(|(t, _)| now.duration_since(*t) > Duration::from_millis(5500)).unwrap_or(false) {
                p.perf_hist.pop_front();
            }
            let base_over = p.perf_hist.front().map(|(_, o)| *o).unwrap_or(over);
            let drop5 = over.saturating_sub(base_over);
            let mut sorted = p.perf_intervals.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let pct = |q: f32| -> f32 {
                if sorted.is_empty() {
                    0.0
                } else {
                    let idx = ((sorted.len() as f32 * q).ceil() as usize).saturating_sub(1).min(sorted.len() - 1);
                    sorted[idx]
                }
            };
            let gap_p50 = pct(0.5);
            let gap_p95 = pct(0.95);
            let gap_max = sorted.last().copied().unwrap_or(0.0);
            let target = if target_fps > 1.0 { target_fps } else { 30.0 };
            let period = 1000.0 / target;
            let amber_ms = (period * 1.55).max(55.0);
            let red_ms = (period * 2.4).max(95.0);
            let flow = if w > 0 && h > 0 { format!("{} {} {}", res, codec, tier_show) } else { "-".to_string() };
            let vals = [
                format!("{:.1} fps", dec_fps),
                format!("vq {} / 8", qd),
                format!("p50 {:.0}  p95 {:.0}  max {:.0} ms", gap_p50, gap_p95, gap_max),
                format!("{} / 5s", drop5),
                if p.pane.is_some() { format!("{:.2} ms   峰值 {:.2} ms", dec_ms, dec_max_ms) } else { "-".to_string() },
                if muted { "静音".to_string() } else { format!("欠载 {}", underruns) },
                flow,
            ];
            let kinds = [
                0u8,
                0u8,
                if gap_p95 > red_ms { 3 } else if gap_p95 > amber_ms { 2 } else { 0 },
                if drop5 > 0 { 2 } else { 0 },
                if dec_max_ms > 25.0 { 2 } else { 0 },
                if !muted && underruns > 0 { 2 } else { 0 },
                0u8,
            ];
            if p.perf_vals != vals
                || p.perf_kinds != kinds
                || p.perf_present_fps.to_bits() != (pres_fps as f32).to_bits()
                || p.perf_target_fps.to_bits() != target.to_bits()
            {
                p.perf_vals = vals;
                p.perf_kinds = kinds;
                p.perf_present_fps = pres_fps as f32;
                p.perf_target_fps = target;
            }
            changed = true;
            p.perf_at = Some(now);
            p.perf_prev = (dec, pres, over);
        }
        changed
    }

    fn pane_tier_label(&self, i: usize) -> String {
        let p = &self.panes[i];
        let tiers: &[LiveTier] = p.item.as_ref().map(|v| v.live_tiers.as_slice()).unwrap_or(&[]);
        if let Some(t) = self.pane_tier_index(i).and_then(|k| tiers.get(k)) {
            if !t.name.trim().is_empty() {
                return t.name.trim().to_string();
            }
        }
        p.item.as_ref().map(|v| v.live_quality_name.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_default()
    }

    fn has_active_stream(&self) -> bool {
        (0..4usize).any(|i| {
            if !self.pane_active(i) {
                return false;
            }
            let p = &self.panes[i];
            p.has_room() && p.pane.is_some() && !p.given_up && p.err.is_empty()
        })
    }

    fn picker_cancel_status_refresh(&mut self) {
        if let Some(flag) = self.picker_status_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.picker_status_epoch = self.picker_status_epoch.wrapping_add(1);
        self.picker_status_rx = None;
        self.picker_status_pending = 0;
        self.picker_status_loading = false;
        self.picker_status_deadline = None;
    }

    pub(super) fn picker_status_mark_pending_unknown(&mut self) {
        let now = Instant::now();
        let mut unknown_keys: Vec<String> = Vec::new();
        for (k, v) in self.picker_status.iter_mut() {
            if matches!(v, PickerLiveState::Pending) {
                *v = PickerLiveState::Unknown;
                unknown_keys.push(k.clone());
            }
        }
        for k in unknown_keys {
            self.picker_status_cache.insert(k, (now, PickerLiveState::Unknown));
        }
        self.picker_status_pending = 0;
    }

    pub(super) fn picker_status_finish(&mut self) {
        self.picker_status_rx = None;
        self.picker_status_pending = 0;
        self.picker_status_loading = false;
        self.picker_status_deadline = None;
        self.picker_status_cancel = None;
    }

    /// 关闭并重置选房面板（含搜索状态）。
    fn picker_reset(&mut self) {
        self.picker_cancel_status_refresh();
        self.picker_open = false;
        self.picker_tab = 0;
        self.picker_display.clear();
        self.picker_follow.clear();
        self.picker_douyin_rec.clear();
        self.picker_bili_rec.clear();
        self.picker_bili_rec_loading = false;
        self.picker_bili_rec_error = None;
        self.picker_bili_rec_rx = None;
        self.picker_status.clear();
        self.picker_offline_expanded = false;
        self.picker_unknown_expanded = false;
        self.picker_pinned_collapsed = false;
        self.picker_recent_collapsed = false;
        self.picker_follow_collapsed = false;
        self.picker_recommend_collapsed = false;
        self.picker_scroll = 0.0;
        self.search_text.clear();
        self.search_kw.clear();
        self.search_rows.clear();
        self.search_loading = false;
        self.search_error = None;
        self.search_rx = None;
        self.ext_search_rx = None;
        self.search_platform.clear();
    }

    /// 退出搜索结果视图，回到默认候选列表（保留输入框文本）。
    pub(super) fn search_reset_mode(&mut self) {
        self.search_seq = self.search_seq.wrapping_add(1);
        self.search_kw.clear();
        self.search_rows.clear();
        self.search_error = None;
        self.search_loading = false;
        self.search_rx = None;
        self.ext_search_rx = None;
        self.search_platform.clear();
    }

    /// 供 UI 显示的单格阶段：0=空位 1=等待/连接中 2=播放中 3=失败可重试
    pub(super) fn pane_phase(&self, i: usize) -> u8 {
        let Some(p) = self.panes.get(i) else { return 0 };
        if !p.has_room() {
            return 0;
        }
        if p.given_up {
            return 3;
        }
        if let Some(pane) = p.pane.as_ref() {
            return match pane.shared.state() {
                // 连接成功但还没解出第一帧时仍显示「正在连接…」，避免黑屏空窗误导。
                crate::live_pane::STATE_PLAYING if pane.shared.frames() == 0 => 1,
                crate::live_pane::STATE_PLAYING => 2,
                crate::live_pane::STATE_STOPPED => 3,
                _ => 1,
            };
        }
        1
    }

    pub(super) fn flash_msg(&mut self, s: impl Into<String>) {
        self.flash = Some((s.into(), Instant::now()));
    }

    pub(super) fn enqueue(&mut self, i: usize) {
        if i < 4 && !self.queue.contains(&i) {
            self.queue.push(i);
        }
    }

    /// 停止并释放某格解码器（保留房间元数据与 tiers，便于切回时重新入队）。
    pub(super) fn release_pane(&mut self, i: usize, clear_room: bool) {
        self.queue.retain(|&x| x != i);
        if let Some(p) = self.panes.get_mut(i) {
            let pane = p.pane.take();
            if let Some(mut pane) = pane {
                // 归还 UI 持有的帧后停止 worker（异步 join，不阻塞 UI 线程）
                if let Some(fr) = p.cur_frame.take() {
                    pane.give_back(fr);
                }
                pane.stop();
            } else {
                p.cur_frame = None;
            }
            p.started = None;
            p.resolving = false;
            p.resolve_rx = None;
            p.ext_rx = None;
            p.diag_prev = (0, 0, 0, 0);
            p.diag_err_prev = 0;
            p.pace_pts0 = None;
            p.pace_t0 = None;
            if clear_room {
                *p = LiveMultiPane::empty();
            }
        }
    }

    fn release_all(&mut self) {
        for i in 0..4 {
            self.release_pane(i, false);
        }
        self.queue.clear();
    }

    pub(super) fn active_layout(&self) -> usize {
        self.layout.clamp(2, 4) as usize
    }

    /// 该格当前是否参与播放/取流：正常 = 布局内可见格；最大化 = 仅最大化那一格。
    pub(super) fn pane_active(&self, i: usize) -> bool {
        if i >= self.active_layout() {
            return false;
        }
        match self.maximized {
            Some(m) => m == i,
            None => true,
        }
    }

    /// 某格当前应使用的清晰度档位下标：手选优先（找不到则回退默认）；默认按屏数上限（2 屏蓝光/3 屏超清/4 屏高清）。
    pub(super) fn pane_tier_index(&self, i: usize) -> Option<usize> {
        let p = self.panes.get(i)?;
        let tiers = p.item.as_ref().map(|v| v.live_tiers.as_slice()).unwrap_or(&[]);
        if tiers.is_empty() {
            return None;
        }
        if p.is_ext() {
            let actual = p.item.as_ref().map(|v| v.live_quality_id.as_str()).unwrap_or("");
            if let Some(idx) = tiers.iter().position(|t| t.id == actual) {
                return Some(idx);
            }
            return Some(0);
        }
        if let Some(q) = p.quality.as_deref() {
            if !q.is_empty() {
                if let Some(idx) = tiers.iter().position(|t| t.id == q || t.name == q) {
                    return Some(idx);
                }
            }
        }
        Some(default_live_tier_index(tiers, self.active_layout()))
    }

    /// 最大化某格：记下各格静音状态，只保留该格解码（其余格立即释放暂停），该格有声。
    fn maximize_pane(&mut self, i: usize) -> bool {
        if !self.pane_active(i) || !self.panes[i].has_room() {
            return false;
        }
        let pm = [self.panes[0].muted, self.panes[1].muted, self.panes[2].muted, self.panes[3].muted];
        self.pre_max_mute = pm;
        self.maximized = Some(i);
        self.focus = i;
        self.quality_menu = None;
        self.volume_menu = None;
        self.volume_menu_pinned = false;
        self.vol_drag = None;
        for k in 0..4 {
            self.panes[k].muted = k != i;
            if k != i {
                self.release_pane(k, false);
                self.panes[k].err.clear();
                self.panes[k].given_up = false;
                self.panes[k].fails = 0;
            }
        }
        true
    }

    /// 退出最大化返回多屏：最大化格继续播放，其余格清掉旧地址并重新入队（刷新播放）。
    fn restore_from_max(&mut self) -> bool {
        let Some(mi) = self.maximized.take() else { return false };
        let layout = self.active_layout();
        let pm = self.pre_max_mute;
        self.halted = None;
        self.quality_menu = None;
        self.volume_menu = None;
        self.volume_menu_pinned = false;
        self.vol_drag = None;
        for k in 0..layout {
            if k == mi {
                continue;
            }
            self.release_pane(k, false);
            if !self.panes[k].has_room() {
                continue;
            }
            {
                let p = &mut self.panes[k];
                p.item = None;
                p.given_up = false;
                p.fails = 0;
                p.err.clear();
                p.muted = pm[k];
            }
            self.enqueue(k);
        }
        if mi < 4 {
            self.panes[mi].muted = false;
            if self.panes[mi].has_room() && self.panes[mi].pane.is_none() && !self.panes[mi].resolving {
                {
                    let p = &mut self.panes[mi];
                    p.given_up = false;
                    p.fails = 0;
                    p.err.clear();
                }
                self.enqueue(mi);
            }
        }
        true
    }
}

impl Shell {
    pub(super) fn live_ext_tab(&self) -> Option<&LivePlazaExtTab> {
        if self.live_platform == 1 {
            self.live_ext_tabs.first()
        } else if self.live_platform == 2 {
            self.live_ext_tabs.get(1)
        } else {
            None
        }
    }

    pub(super) fn live_ext_tab_mut(&mut self) -> Option<&mut LivePlazaExtTab> {
        if self.live_platform == 1 {
            self.live_ext_tabs.first_mut()
        } else if self.live_platform == 2 {
            self.live_ext_tabs.get_mut(1)
        } else {
            None
        }
    }

    pub(super) fn live_ext_tab_for(&mut self, platform: usize) -> Option<&mut LivePlazaExtTab> {
        if platform == 1 {
            self.live_ext_tabs.first_mut()
        } else if platform == 2 {
            self.live_ext_tabs.get_mut(1)
        } else {
            None
        }
    }

    pub(super) fn live_plaza_ext_display(&self, platform: usize) -> Vec<crate::live_ext::LiveExtRoom> {
        let idx = match platform {
            1 => 0usize,
            2 => 1usize,
            _ => return Vec::new(),
        };
        let Some(tab) = self.live_ext_tabs.get(idx) else { return Vec::new() };
        let q = tab.query.trim();
        if q.is_empty() {
            tab.items.iter().filter(|r| r.is_live).cloned().collect()
        } else if platform == 2 {
            if crate::live_ext::douyu::parse_douyu_input(q).is_ok() {
                tab.search_results.as_ref().map(|v| v.iter().filter(|r| r.is_live).cloned().collect()).unwrap_or_default()
            } else {
                let ql = q.to_lowercase();
                tab.items
                    .iter()
                    .filter(|r| {
                        r.is_live
                            && (r.nickname.to_lowercase().contains(&ql)
                                || r.title.to_lowercase().contains(&ql)
                                || r.category.to_lowercase().contains(&ql))
                    })
                    .cloned()
                    .collect()
            }
        } else {
            tab.search_results.as_ref().map(|v| v.iter().filter(|r| r.is_live).cloned().collect()).unwrap_or_default()
        }
    }

    /// 直播广场：按当前频道 / 子标签过滤在播房间，返回两个池下标列表：
    /// `feat` = 仅频道过滤（前 4 个用于精选大卡 + 3 小卡）；`grid` = 跳过前 4 个后再套「更多直播」子标签。
    pub(super) fn live_plaza_lists(&self) -> (Vec<usize>, Vec<usize>) {
        let mut feat = Vec::new();
        let mut grid = Vec::new();
        for (i, v) in self.videos.iter().enumerate() {
            if live_plaza_match(v, self.live_chan, 0) {
                feat.push(i);
            }
        }
        for (pos, &i) in feat.iter().enumerate() {
            if pos < 4 {
                continue;
            }
            if self.live_sub > 0 && !live_plaza_match(&self.videos[i], 0, self.live_sub) {
                continue;
            }
            grid.push(i);
        }
        (feat, grid)
    }

    pub(super) fn live_cover_crop(&self) -> bool {
        false
    }

    pub(super) fn live_danmaku_animating(&self) -> bool {
        self.danmaku_on
            && self.live_multi.is_none()
            && self
                .live_room
                .as_ref()
                .map(|l| l.live_dm.borrow().has_activity())
                .unwrap_or(false)
    }

    /// 当前可见直播间聊天流第 idx 条消息的合并串（「昵称：正文」，与 UI 换行/选字完全一致）。
    pub(super) fn live_chat_visible_line_text(&self, idx: usize) -> Option<String> {
        let l = self.live_room.as_ref()?;
        if !l.panel_open {
            return None;
        }
        let hide = self.live_hide_enter;
        let hide_l = self.live_hide_lottery;
        let c = l.chats.iter().filter(|c| !live_chat_hidden(c, hide, hide_l)).nth(idx)?;
        let user = if c.user.is_empty() { "观众" } else { c.user.as_str() };
        Some(format!("{}：{}", user, c.text))
    }

    pub(super) fn live_chat_selection_text(&self) -> Option<String> {
        let sel = self.live_sel?;
        let s = self.live_chat_visible_line_text(sel.idx)?;
        let chars: Vec<char> = s.chars().collect();
        let (a, b) = sel.range();
        let a = a.min(chars.len());
        let b = b.min(chars.len());
        if b <= a {
            return None;
        }
        let text: String = chars[a..b].iter().collect();
        if text.is_empty() { None } else { Some(text) }
    }

    pub(super) fn live_chat_sel_at_now(&self, cw: f32, ch: f32, mx: f32, my: f32) -> Option<(usize, usize)> {
        let l = self.live_room.as_ref()?;
        if !l.panel_open || self.overlay_open(Overlay::LiveShare) || self.overlay_open(Overlay::Report) || self.help_open {
            return None;
        }
        let hide = self.live_hide_enter;
        let hide_l = self.live_hide_lottery;
        let chats = live_chats_for_ui(l, hide, hide_l);
        ui::with_font_scale(self.font_ui_level, || {
            ui::live_chat_sel_at(cw, ch, &chats, self.live_chat_font, self.live_chat_scroll, self.live_chat_follow, mx, my)
        })
    }

    pub(super) fn live_chat_sel_pos_clamped_now(&self, cw: f32, ch: f32, idx: usize, mx: f32, my: f32) -> Option<usize> {
        let l = self.live_room.as_ref()?;
        let hide = self.live_hide_enter;
        let hide_l = self.live_hide_lottery;
        let chats = live_chats_for_ui(l, hide, hide_l);
        ui::with_font_scale(self.font_ui_level, || {
            ui::live_chat_sel_pos_clamped(cw, ch, &chats, self.live_chat_font, self.live_chat_scroll, self.live_chat_follow, idx, mx, my)
        })
    }

    pub(super) fn toggle_live_multi_pane_perf(&mut self, i: usize) {
        let Some(lm) = self.live_multi.as_mut() else { return };
        let Some(p) = lm.panes.get_mut(i) else { return };
        if !p.has_room() {
            return;
        }
        p.perf_on = !p.perf_on;
        p.perf_at = None;
        p.perf_prev = (0, 0, 0);
        p.perf_hist.clear();
        p.perf_intervals.clear();
        p.perf_last_pres = None;
        let on = p.perf_on;
        crate::logln!("[live_multi] perf pane={} on={}", i, on as u8);
        self.ui_dirty = true;
    }

    /// 多屏「选房」候选：关注直播 + 已加载到内存的直播条目（去重、排除已在多屏中的房间）。
    fn live_multi_candidates_for(&self, _lm: &LiveMulti) -> Vec<VideoItem> {
        let mut out: Vec<VideoItem> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let push = |v: &VideoItem, out: &mut Vec<VideoItem>, seen: &mut std::collections::HashSet<String>| {
            if !(v.is_live || !v.live_room_id.is_empty()) {
                return;
            }
            let key = live_item_key(v);
            if live_room_key_of(v).is_empty() || !seen.insert(key) {
                return;
            }
            out.push(v.clone());
        };
        for v in &self.follow_live_items {
            push(v, &mut out, &mut seen);
        }
        for v in &self.videos {
            push(v, &mut out, &mut seen);
        }
        for v in &self.search_live_videos {
            push(v, &mut out, &mut seen);
        }
        out
    }

    /// 从单屏直播间点击「多屏」进入多屏页面：接管当前房间到第 1 格，第 2 格自动填一个不同候选（若有）。
    pub(super) unsafe fn enter_live_multi(&mut self) {
        if self.live_multi.is_some() {
            return;
        }
        let Some(lr) = self.live_room.as_ref() else { return };
        let cur_item = self
            .current
            .and_then(|i| self.videos.get(i))
            .filter(|v| v.is_live && !live_room_key_of(v).is_empty())
            .cloned()
            .or_else(|| self.follow_live_items.get(lr.idx).filter(|v| v.is_live).cloned());
        let room_id = lr.room_id.clone();
        let nickname = lr.nickname.clone();
        let avatar = lr.avatar.clone();
        let cur_title = cur_item.as_ref().map(|v| v.desc.clone()).unwrap_or_default();
        let cur_plat = cur_item.as_ref().map(live_item_platform).unwrap_or("douyin");
        let cur_online = if cur_plat == "douyin" { lr.online.max(cur_item.as_ref().map(|v| v.live_online).unwrap_or(0)) } else { lr.online };
        // 先离开单屏直播间（停弹幕/主解码/音频，保留 live_return 来路快照）
        self.leave_live_room("to_multi");
        let mut lm = LiveMulti::new();
        {
            let p = &mut lm.panes[0];
            let plat = cur_item.as_ref().map(live_item_platform).unwrap_or("douyin").to_string();
            if plat != "douyin" {
                let logged = self.ext_platform_logged_in(&plat);
                p.ext_request_qn = Some(ext_default_request(&plat, 2, logged));
            }
            p.platform = plat;
            p.item = cur_item;
            p.room_id = room_id.clone();
            p.nickname = nickname.clone();
            p.title = cur_title;
            p.avatar = avatar;
            p.online = cur_online;
        }
        // 新进入时各格独立音量默认取当前播放器音量（避免比单屏突然变响/变轻）
        let init_vol = if self.volume > 0.001 { self.volume.clamp(0.0, 1.0) } else { 1.0 };
        // 每格静音独立：默认仅第 1 格有声
        lm.panes[0].muted = false;
        for p in lm.panes.iter_mut() {
            p.volume = init_vol;
        }
        for i in 0..lm.layout as usize {
            if lm.panes[i].has_room() {
                lm.enqueue(i);
            }
        }
        // 清空滚轮累计，避免进入多屏前的残留滚轮量在退出后误触发推荐流切条。
        self.wheel_accum = 0;
        self.last_wheel_ev = None;
        crate::logln!(
            "[live_multi] enter pane0={} pane1={}",
            room_id,
            lm.panes[1].room_id
        );
        self.live_multi = Some(lm);
        self.live_multi_ui_fp = None;
        self.ui_dirty = true;
    }

    /// 退出多屏页面；`to_single=true` 时把聚焦格恢复为单屏直播间（保留最初来路快照）。
    pub(super) unsafe fn exit_live_multi(&mut self, to_single: bool) {
        self.live_multi_perf_drag = None;
        if self.focused(ui::InputFieldId::LiveMultiSearch) {
            self.blur(ui::InputFieldId::LiveMultiSearch);
        }
        if self.focused(ui::InputFieldId::LivePlazaSearch) {
            self.blur(ui::InputFieldId::LivePlazaSearch);
        }
        let Some(mut lm) = self.live_multi.take() else { return };
        let layout = lm.layout.clamp(2, 4) as usize;
        let fi = lm.focus.min(layout.saturating_sub(1));
        let target: Option<(String, String, String, VideoItem)> = if to_single && lm.panes.get(fi).map(|p| p.has_room()).unwrap_or(false) {
            let p = &lm.panes[fi];
            let plat = p.platform.clone();
            let mut item = p
                .item
                .clone()
                .or_else(|| self.follow_live_items.iter().find(|v| live_room_key_of(v) == p.room_id).cloned())
                .unwrap_or_else(|| Shell::live_multi_fallback_item(&p.room_id, &p.nickname, &p.avatar, &p.title));
            item.platform = plat;
            item.is_live = true;
            if item.live_room_id.is_empty() {
                item.live_room_id = p.room_id.clone();
            }
            Some((p.room_id.clone(), p.nickname.clone(), p.avatar.clone(), item))
        } else {
            None
        };
        lm.release_all();
        drop(lm);
        crate::logln!("[live_multi] exit to_single={}", to_single);
        if let Some((room_id, nickname, avatar, item)) = target {
            let idx = self
                .follow_live_items
                .iter()
                .position(|v| live_room_key_of(v) == room_id)
                .unwrap_or(usize::MAX);
            self.live_reenter_keep_return = true;
            self.enter_live_room(idx, room_id, nickname, avatar, Some(item));
        }
        // 多屏期间没有单屏会话：清掉可能残留的旧帧展示
        self.held = None;
        // 多屏期间吞掉过滚轮：退出时清空累计量，避免回到单屏/推荐流后残留滚轮触发切条。
        self.wheel_accum = 0;
        self.last_wheel_ev = None;
        self.live_multi_ui_fp = None;
        self.ui_dirty = true;
    }

    /// 切布局（2/3/4 屏）：收缩时释放被隐藏格的解码器（保留房间元数据），扩展时把有房的格重新入队。
    /// 若正处于单格最大化则先退出最大化（其余格恢复刷新）；仍可见且采用默认档位的格会按新屏数上限重新取流。
    pub(super) unsafe fn live_multi_set_layout(&mut self, n: u8) {
        let n = n.clamp(2, 4);
        let Some(lm) = self.live_multi.as_mut() else { return };
        let was_max = lm.maximized.is_some();
        if was_max {
            lm.restore_from_max();
        }
        if lm.layout == n {
            if was_max {
                lm.flash_msg(format!("已返回 {} 屏，其他画面重新加载中…", n));
                crate::logln!("[live_multi] restore by layout={}", n);
                self.ui_dirty = true;
            }
            return;
        }
        lm.layout = n;
        lm.quality_menu = None;
        lm.volume_menu = None;
        lm.volume_menu_pinned = false;
        lm.vol_drag = None;
        if lm.focus >= n as usize {
            lm.focus = 0;
        }
        for i in n as usize..4 {
            lm.release_pane(i, false);
            lm.panes[i].item = None; // 重新显示时重新解析地址，避免过期 URL
            lm.panes[i].given_up = false;
            lm.panes[i].fails = 0;
            lm.panes[i].err.clear();
        }
        for i in 0..n as usize {
            if !lm.panes[i].has_room() {
                continue;
            }
            lm.panes[i].given_up = false;
            lm.panes[i].fails = 0;
            if lm.panes[i].is_ext() {
                let explicit_qn = lm.panes[i].ext_request_qn.is_some();
                let has_pane = lm.panes[i].pane.is_some();
                let resolving = lm.panes[i].resolving;
                if has_pane {
                    if explicit_qn {
                        continue;
                    }
                    lm.release_pane(i, false);
                    lm.panes[i].item = None;
                    lm.panes[i].ext_alt_tried = false;
                    lm.panes[i].ext_use_alt = false;
                    lm.enqueue(i);
                } else if !resolving {
                    lm.panes[i].item = None;
                    lm.enqueue(i);
                }
                continue;
            }
            let has_pane = lm.panes[i].pane.is_some();
            let resolving = lm.panes[i].resolving;
            let pinned_quality = lm.panes[i].quality.is_some();
            if has_pane {
                if pinned_quality {
                    continue; // 手选画质的格保留当前解码器不动
                }
                // 未手选画质的格跟随新屏数的默认码率上限：重启该格解码
                lm.release_pane(i, false);
                lm.enqueue(i);
            } else if !resolving {
                lm.enqueue(i);
            }
        }
        if !lm.panes[lm.focus].has_room() {
            if let Some(f) = (0..n as usize).find(|&i| lm.panes[i].has_room()) {
                lm.focus = f;
                lm.panes[f].muted = false;
            }
        }
        lm.flash_msg(format!("已切换为 {} 屏", n));
        crate::logln!("[live_multi] layout={} focus={}", n, lm.focus);
        self.ui_dirty = true;
    }

    /// 点击某格画面 → 设为聚焦（唯一有声）格，其余格静音。
    pub(super) unsafe fn live_multi_focus(&mut self, i: usize) {
        let Some(lm) = self.live_multi.as_mut() else { return };
        if !lm.pane_active(i) || !lm.panes[i].has_room() {
            return;
        }
        let layout = lm.active_layout();
        let changed = lm.focus != i || lm.panes[i].muted || (0..layout).any(|k| k != i && !lm.panes[k].muted);
        lm.focus = i;
        for k in 0..4 {
            lm.panes[k].muted = k != i;
        }
        if changed {
            lm.flash_msg(format!("第 {} 格已设为有声", i + 1));
            crate::logln!("[live_multi] focus={}", i);
        }
        self.ui_dirty = true;
    }

    /// 点击左上角「静音/有声」角标 → 独立切换该格静音（不影响其它格，可多格同时有声）。
    pub(super) unsafe fn live_multi_toggle_mute(&mut self, i: usize) {
        let Some(lm) = self.live_multi.as_mut() else { return };
        if !lm.pane_active(i) || !lm.panes[i].has_room() || lm.pane_phase(i) == 3 {
            return;
        }
        let now_muted = !lm.panes[i].muted;
        lm.panes[i].muted = now_muted;
        if !now_muted {
            // 音量为 0 时取消静音：恢复到 80%，避免“有声”却听不到
            if lm.panes[i].volume <= 0.001 {
                lm.panes[i].volume = 0.8;
            }
            lm.focus = i;
        }
        if lm.maximized == Some(i) {
            crate::logln!("[live_multi] mute pane={} muted={} (max)", i, now_muted);
        }
        lm.flash_msg(if now_muted {
            format!("第 {} 格已静音", i + 1)
        } else {
            format!("第 {} 格已开启声音", i + 1)
        });
        crate::logln!("[live_multi] mute pane={} muted={}", i, now_muted);
        self.ui_dirty = true;
    }

    /// 点击右上角放大按钮：未最大化 → 放大该格并暂停其它格；已最大化 → 返回多屏并刷新其它格。
    pub(super) unsafe fn live_multi_toggle_maximize(&mut self, i: usize) {
        let Some(lm) = self.live_multi.as_mut() else { return };
        if lm.maximized == Some(i) {
            if lm.restore_from_max() {
                let n = lm.active_layout();
                lm.flash_msg(format!("已返回 {} 屏，其他画面重新加载中…", n));
                crate::logln!("[live_multi] restore from maximize pane={}", i);
            }
        } else if lm.maximize_pane(i) {
            lm.flash_msg(format!("第 {} 格已放大，其他画面已暂停", i + 1));
            crate::logln!("[live_multi] maximize pane={} layout={}", i, lm.layout);
        }
        self.ui_dirty = true;
    }

    /// 当前多屏某格在逻辑坐标下的卡片矩形（最大化时返回铺满矩形；不可见返回 None）。
    pub(super) fn live_multi_pane_rect_at(&self, cw: f32, ch: f32, i: usize) -> Option<(f32, f32, f32, f32)> {
        let lm = self.live_multi.as_ref()?;
        let layout = lm.layout.clamp(2, 4) as usize;
        if i >= layout {
            return None;
        }
        if let Some(m) = lm.maximized.filter(|&m| m < layout) {
            return if m == i { Some(ui::live_multi_pane_maximized_rect(cw, ch)) } else { None };
        }
        Some(ui::live_multi_pane_rect(cw, ch, layout, i))
    }

    /// 点击某格右下角画质按钮：展开/收起该格的上拉画质菜单。
    pub(super) unsafe fn live_multi_toggle_quality_menu(&mut self, i: usize) {
        let Some(lm) = self.live_multi.as_mut() else { return };
        if !lm.pane_active(i) || !lm.panes[i].has_room() {
            return;
        }
        let n = lm.panes[i].item.as_ref().map(|v| v.live_tiers.len()).unwrap_or(0);
        if n == 0 {
            return;
        }
        let open = lm.quality_menu != Some(i);
        lm.quality_menu = if open { Some(i) } else { None };
        if open {
            lm.volume_menu = None;
            lm.volume_menu_pinned = false;
            lm.vol_drag = None;
        }
        crate::logln!("[live_multi] quality menu pane={} open={}", i, lm.quality_menu.is_some());
        self.ui_dirty = true;
    }

    /// 音量胶囊悬停触发/保持：鼠标移到某格右下角音量胶囊上自动展开该格的音量上拉弹层；
    /// 悬停展开（非点击固定）的弹层在鼠标离开「胶囊 + 弹层 + 连接带」后自动收起；
    /// 点击展开的弹层仍保持原有「点外部 / Esc / 点按钮收起」语义。
    pub(super) fn live_multi_sync_volume_hover(&mut self, cw: f32, ch: f32) {
        let Some((mx, my)) = self.mouse else { return };
        let mut log_chg: Option<(usize, bool)> = None;
        if let Some(lm) = self.live_multi.as_mut() {
            if lm.picker_open || lm.vol_drag.is_some() {
                return;
            }
            let layout = lm.layout.clamp(2, 4) as usize;
            let maxi = lm.maximized.filter(|&m| m < layout);
            let pane_rect = |i: usize| -> (f32, f32, f32, f32) {
                if maxi.is_some() {
                    ui::live_multi_pane_maximized_rect(cw, ch)
                } else {
                    ui::live_multi_pane_rect(cw, ch, layout, i)
                }
            };
            // 鼠标当前悬停在哪一格音量胶囊上（仅激活且可交互的格）
            let mut hover_btn: Option<usize> = None;
            for i in 0..layout {
                if maxi.map(|m| m != i).unwrap_or(false) {
                    continue;
                }
                if !lm.panes[i].has_room() || lm.pane_phase(i) == 3 {
                    continue;
                }
                if ui::live_multi_volume_btn_hovered(pane_rect(i), mx, my) {
                    hover_btn = Some(i);
                    break;
                }
            }
            if let Some(i) = hover_btn {
                if lm.volume_menu != Some(i) {
                    // 悬停到某格（原来未展开或展开的是别的格）：切到该格并按悬停临时展开，同时收起画质菜单
                    lm.volume_menu = Some(i);
                    lm.volume_menu_pinned = false;
                    lm.vol_drag = None;
                    lm.quality_menu = None;
                    log_chg = Some((i, true));
                }
            } else if let Some(vi) = lm.volume_menu {
                // 仅悬停临时展开的弹层会在移出保持区后自动收起；点击固定展开的保持原语义
                if !lm.volume_menu_pinned {
                    let vi_ok = vi < layout && maxi.map(|m| m == vi).unwrap_or(true) && lm.panes.get(vi).map(|p| p.has_room()).unwrap_or(false) && lm.pane_phase(vi) != 3;
                    let keep = vi_ok && ui::live_multi_volume_hover_zone(pane_rect(vi), mx, my);
                    if !keep {
                        lm.volume_menu = None;
                        lm.vol_drag = None;
                        log_chg = Some((vi, false));
                    }
                }
            }
        }
        if let Some((pane, open)) = log_chg {
            crate::logln!("[live_multi] volume menu pane={} open={}", pane, open);
            self.ui_dirty = true;
        }
    }

    /// 点击某格右下角音量胶囊：展开/收起该格的音量滑条弹层。
    /// 悬停临时展开时点击 = 固定展开（避免点击瞬间收起又被悬停重新弹出）；
    /// 点击固定的弹层再次点击 = 收起（点外部 / Esc 同样收起并解除固定）。
    pub(super) unsafe fn live_multi_toggle_volume_menu(&mut self, i: usize) {
        let Some(lm) = self.live_multi.as_mut() else { return };
        if !lm.pane_active(i) || !lm.panes[i].has_room() || lm.pane_phase(i) == 3 {
            return;
        }
        let open = lm.volume_menu != Some(i);
        if open {
            lm.volume_menu = Some(i);
            lm.volume_menu_pinned = true;
            lm.vol_drag = None;
            lm.quality_menu = None;
        } else if !lm.volume_menu_pinned {
            lm.volume_menu_pinned = true;
        } else {
            lm.volume_menu = None;
            lm.volume_menu_pinned = false;
            lm.vol_drag = None;
        }
        crate::logln!("[live_multi] volume menu pane={} open={}", i, lm.volume_menu.is_some());
        self.ui_dirty = true;
    }

    /// 设置某格独立音量（0.0..=1.0）：立即写入该格音频 worker（不重启解码，其它格不受影响）。
    /// 拖到 0 视为该格静音；调高自动取消该格静音（可多格同时有声）。
    pub(super) unsafe fn live_multi_set_pane_volume(&mut self, i: usize, v: f32, force_log: bool) {
        let global_muted = self.muted;
        let Some(lm) = self.live_multi.as_mut() else { return };
        if i >= 4 || !lm.pane_active(i) || !lm.panes[i].has_room() {
            return;
        }
        let v = v.clamp(0.0, 1.0);
        let old = lm.panes[i].volume.clamp(0.0, 1.0);
        {
            let p = &mut lm.panes[i];
            p.volume = v;
            p.muted = v <= 0.001;
        }
        if v > 0.001 {
            lm.focus = i;
        }
        let on = !lm.panes[i].muted && !global_muted;
        let pvol = if global_muted { 0.0 } else { v };
        if let Some(pane) = lm.panes[i].pane.as_ref() {
            pane.set_audio(on, pvol);
        }
        let pct_old = (old * 100.0).round() as i32;
        let pct_new = (v * 100.0).round() as i32;
        if force_log || pct_old / 5 != pct_new / 5 {
            crate::logln!("[live_multi] volume pane={} value={:.2}", i, v);
        }
        self.ui_dirty = true;
    }

    /// 在音量弹层竖条上按下：开始拖动该格音量并立即按落点设值。
    pub(super) unsafe fn live_multi_vol_drag_begin(&mut self, i: usize, my: f32) {
        let Some(lm) = self.live_multi.as_mut() else { return };
        if !lm.pane_active(i) || !lm.panes[i].has_room() || lm.pane_phase(i) == 3 {
            return;
        }
        lm.volume_menu = Some(i);
        lm.vol_drag = Some(i);
        let _ = SetCapture(self.hwnd);
        let (cw, ch) = self.logical_size();
        if let Some(pr) = self.live_multi_pane_rect_at(cw, ch, i) {
            let v = ui::live_multi_volume_from_y(pr, my);
            self.live_multi_set_pane_volume(i, v, true);
        }
        self.ui_dirty = true;
    }

    /// 画质上拉菜单选中某项：记录该格手选档位并重启该格解码（其它格不受影响）。
    pub(super) unsafe fn live_multi_set_quality(&mut self, pi: usize, k: usize) {
        let Some(lm) = self.live_multi.as_mut() else { return };
        lm.quality_menu = None;
        lm.volume_menu = None;
        lm.volume_menu_pinned = false;
        lm.vol_drag = None;
        if !lm.pane_active(pi) || !lm.panes[pi].has_room() {
            self.ui_dirty = true;
            return;
        }
        let picked = lm.panes[pi].item.as_ref().and_then(|v| v.live_tiers.get(k)).map(|t| (t.id.clone(), t.name.clone(), t.need_login));
        let Some((tid, tname, need_login)) = picked else {
            self.ui_dirty = true;
            return;
        };
        if need_login {
            lm.flash_msg("该清晰度档位需登录");
            self.ui_dirty = true;
            return;
        }
        if lm.panes[pi].is_ext() {
            let qn = tid.trim_start_matches("qn_").trim_start_matches("rate_").parse::<u32>().unwrap_or(0);
            if qn == 0 && !tid.trim_start_matches("qn_").trim_start_matches("rate_").starts_with('0') {
                self.ui_dirty = true;
                return;
            }
            let actual = lm.panes[pi].item.as_ref().map(|v| v.live_quality_id.clone()).unwrap_or_default();
            if lm.panes[pi].ext_request_qn == Some(qn) && actual == tid {
                self.ui_dirty = true;
                return;
            }
            lm.panes[pi].ext_request_qn = Some(qn);
            lm.panes[pi].ext_need_fetch = true;
            lm.panes[pi].ext_alt_tried = false;
            lm.panes[pi].ext_use_alt = false;
            lm.panes[pi].ext_refetch_streak = 0;
            lm.panes[pi].ext_cooldown_until = None;
            lm.panes[pi].given_up = false;
            lm.panes[pi].fails = 0;
            lm.panes[pi].err.clear();
            lm.halted = None;
            lm.release_pane(pi, false);
            lm.enqueue(pi);
            lm.flash_msg(format!("第 {} 格画质：请求 {}", pi + 1, tname));
            crate::logln!("[live_multi] quality ext pane={} request_qn={} name={}", pi, qn, tname);
            self.ui_dirty = true;
            return;
        }
        if lm.pane_tier_index(pi) == Some(k) {
            self.ui_dirty = true;
            return;
        }
        lm.panes[pi].quality = Some(tid.clone());
        lm.halted = None;
        lm.release_pane(pi, false);
        {
            let p = &mut lm.panes[pi];
            p.given_up = false;
            p.fails = 0;
            p.err.clear();
        }
        lm.enqueue(pi);
        lm.flash_msg(format!("第 {} 格画质：{}", pi + 1, tname));
        crate::logln!("[live_multi] quality pane={} tier={} name={}", pi, tid, tname);
        self.ui_dirty = true;
    }

    /// 关闭某格：释放解码并清空房间（回到空位）。
    pub(super) unsafe fn live_multi_close_pane(&mut self, i: usize) {
        self.live_multi_perf_drag = None;
        let Some(lm) = self.live_multi.as_mut() else { return };
        if !lm.pane_active(i) {
            return;
        }
        let layout = lm.active_layout();
        let was_max = lm.maximized == Some(i);
        lm.quality_menu = None;
        lm.volume_menu = None;
        lm.volume_menu_pinned = false;
        if lm.vol_drag == Some(i) {
            lm.vol_drag = None;
            let _ = ReleaseCapture();
        }
        if was_max {
            // 关闭最大化格：退出最大化，其余格恢复多屏并重新取流
            lm.maximized = None;
            lm.halted = None;
            let pm = lm.pre_max_mute;
            for k in 0..layout {
                if k == i {
                    continue;
                }
                lm.release_pane(k, false);
                if !lm.panes[k].has_room() {
                    continue;
                }
                {
                    let p = &mut lm.panes[k];
                    p.item = None;
                    p.given_up = false;
                    p.fails = 0;
                    p.err.clear();
                    p.muted = pm[k];
                }
                lm.enqueue(k);
            }
        }
        lm.release_pane(i, true);
        if lm.focus == i || !lm.panes[lm.focus].has_room() {
            if let Some(f) = (0..layout).find(|&k| k != i && lm.panes[k].has_room()) {
                lm.focus = f;
                if was_max {
                    lm.panes[f].muted = false;
                }
            } else {
                lm.focus = 0;
            }
        }
        lm.flash_msg(format!("已移除第 {} 格", i + 1));
        self.ui_dirty = true;
    }

    /// 失败格「点击重试」：解除停队/失败计数，清掉旧房间地址重新解析取流。
    pub(super) unsafe fn live_multi_retry_pane(&mut self, i: usize) {
        let Some(lm) = self.live_multi.as_mut() else { return };
        if i >= 4 || !lm.pane_active(i) || !lm.panes[i].has_room() {
            return;
        }
        if lm.panes[i].is_ext() {
            if let Some(cd) = lm.panes[i].ext_cooldown_until {
                let now = Instant::now();
                if now < cd {
                    let secs = cd.duration_since(now).as_secs().max(1);
                    let lbl = crate::live_ext::platform_label(&lm.panes[i].platform);
                    lm.flash_msg(format!("{}直播流自愈冷却中，{} 秒后再试", lbl, secs));
                    self.ui_dirty = true;
                    return;
                }
            }
        }
        lm.halted = None;
        lm.quality_menu = None;
        lm.volume_menu = None;
        lm.volume_menu_pinned = false;
        lm.vol_drag = None;
        lm.release_pane(i, false);
        {
            let p = &mut lm.panes[i];
            p.item = None;
            p.given_up = false;
            p.fails = 0;
            p.err.clear();
            p.ext_need_fetch = p.is_ext();
            p.ext_alt_tried = false;
            p.ext_use_alt = false;
            p.ext_refetch_streak = 0;
            p.ext_refetch_window = None;
            p.ext_refetch_window_count = 0;
            p.ext_cooldown_until = None;
        }
        // 其它因风控被停队的激活格一并恢复入队
        for k in 0..lm.active_layout() {
            if !lm.pane_active(k) {
                continue;
            }
            if lm.panes[k].has_room() && lm.panes[k].pane.is_none() && lm.panes[k].given_up {
                lm.panes[k].given_up = false;
                lm.panes[k].fails = 0;
                lm.panes[k].err.clear();
                lm.panes[k].item = None;
                lm.panes[k].ext_need_fetch = lm.panes[k].is_ext();
                lm.panes[k].ext_alt_tried = false;
                lm.panes[k].ext_use_alt = false;
                lm.panes[k].ext_refetch_streak = 0;
                lm.panes[k].ext_cooldown_until = None;
                lm.enqueue(k);
            }
        }
        lm.enqueue(i);
        lm.flash_msg("正在重新取流…");
        self.ui_dirty = true;
    }

    pub(super) fn live_multi_rebuild_picker_display(&mut self) {
        let Some(lm) = self.live_multi.as_ref() else { return };
        let tab = lm.picker_tab;
        let search_mode = !lm.search_kw.is_empty();
        let search_loading = lm.search_loading;
        let search_error = lm.search_error.clone();
        let search_rows = lm.search_rows.clone();
        let status = lm.picker_status.clone();
        let refreshing = lm.picker_status_loading;
        let follow = lm.picker_follow.clone();
        let rec_dy = lm.picker_douyin_rec.clone();
        let rec_bili = lm.picker_bili_rec.clone();
        let rec_loading = lm.picker_bili_rec_loading;
        let rec_err = lm.picker_bili_rec_error.clone();
        let unknown_expanded = lm.picker_unknown_expanded;
        let offline_expanded = lm.picker_offline_expanded;
        let pinned_collapsed = lm.picker_pinned_collapsed;
        let recent_collapsed = lm.picker_recent_collapsed;
        let follow_collapsed = lm.picker_follow_collapsed;
        let recommend_collapsed = lm.picker_recommend_collapsed;
        let panes: Vec<(u8, String, String)> = lm
            .panes
            .iter()
            .enumerate()
            .filter(|(_, p)| p.has_room())
            .map(|(i, p)| (i as u8 + 1, p.platform.clone(), picker_room_norm(&p.room_id)))
            .collect();
        let input = PickerBuildInput {
            tab,
            search_mode,
            search_loading,
            search_error: search_error.as_deref(),
            search_rows: search_rows.as_slice(),
            records: self.live_recent.as_slice(),
            status: &status,
            refreshing,
            panes: panes.as_slice(),
            follow: follow.as_slice(),
            rec_dy: rec_dy.as_slice(),
            rec_bili: rec_bili.as_slice(),
            rec_bili_loading: rec_loading,
            rec_bili_error: rec_err.as_deref(),
            unknown_expanded,
            offline_expanded,
        };
        let mut rows = build_picker_rows(&input);
        Self::picker_apply_section_collapse(
            &mut rows,
            pinned_collapsed,
            recent_collapsed,
            follow_collapsed,
            recommend_collapsed,
        );
        if let Some(lm) = self.live_multi.as_mut() {
            lm.picker_display = rows;
        }
    }

    fn live_multi_refresh_statuses(&mut self, tab: u8) {
        let platform = picker_platform_for_tab(tab);
        let records = live_recent_probe_records(&self.live_recent, platform);
        let pane_keys: Vec<(String, String)> = self
            .live_multi
            .as_ref()
            .map(|lm| {
                lm.panes
                    .iter()
                    .filter(|p| p.has_room())
                    .map(|p| (p.platform.clone(), picker_room_norm(&p.room_id)))
                    .collect()
            })
            .unwrap_or_default();
        let in_use = |rid: &str| -> bool {
            let n = picker_room_norm(rid);
            pane_keys.iter().any(|(pl, pr)| pl == platform && *pr == n)
        };
        let now = Instant::now();
        if let Some(lm) = self.live_multi.as_mut() {
            lm.picker_status_cache.retain(|_, (t, _)| now.duration_since(*t) < PICKER_STATUS_CACHE_TTL);
        }
        let mut pending_keys: Vec<String> = Vec::new();
        let mut tasks_dy: Vec<(String, String)> = Vec::new();
        let mut tasks_bili: Vec<(String, String, String, String)> = Vec::new();
        let mut tasks_douyu: Vec<(String, String, String, String)> = Vec::new();
        let mut immediate_unknown: Vec<String> = Vec::new();
        let mut cached_inserts: Vec<(String, PickerLiveState)> = Vec::new();
        let mut cache_hits = 0usize;
        let mut skipped_in_use = 0usize;
        for r in &records {
            let key = live_platform_key(&r.platform, &r.room_id);
            if in_use(&r.room_id) {
                skipped_in_use += 1;
                continue;
            }
            let cached = self
                .live_multi
                .as_ref()
                .and_then(|lm| lm.picker_status_cache.get(&key))
                .filter(|(t, _)| now.duration_since(*t) < PICKER_STATUS_CACHE_TTL)
                .map(|(_, state)| state.clone());
            if let Some(state) = cached {
                cache_hits += 1;
                cached_inserts.push((key, state));
                continue;
            }
            if platform == "douyin" {
                if r.sec_uid.trim().is_empty() {
                    immediate_unknown.push(key);
                } else {
                    pending_keys.push(key);
                    tasks_dy.push((r.room_id.clone(), r.sec_uid.clone()));
                }
            } else if platform == "bilibili" {
                pending_keys.push(key);
                tasks_bili.push((r.room_id.clone(), r.nickname.clone(), r.avatar.clone(), r.title.clone()));
            } else {
                pending_keys.push(key);
                tasks_douyu.push((r.room_id.clone(), r.nickname.clone(), r.avatar.clone(), r.title.clone()));
            }
        }
        let has_tasks = match platform {
            "douyin" => !tasks_dy.is_empty(),
            "bilibili" => !tasks_bili.is_empty(),
            _ => !tasks_douyu.is_empty(),
        };
        let mut epoch = 0u64;
        if let Some(lm) = self.live_multi.as_mut() {
            lm.picker_cancel_status_refresh();
            epoch = lm.picker_status_epoch;
            lm.picker_status.retain(|k, _| !k.starts_with(&format!("{}:", platform)));
            for (k, state) in cached_inserts {
                lm.picker_status.insert(k, state);
            }
            for k in &pending_keys {
                lm.picker_status.insert(k.clone(), PickerLiveState::Pending);
            }
            for k in &immediate_unknown {
                lm.picker_status.insert(k.clone(), PickerLiveState::Unknown);
                lm.picker_status_cache.insert(k.clone(), (now, PickerLiveState::Unknown));
            }
            if has_tasks {
                lm.picker_status_pending = pending_keys.len();
            } else {
                lm.picker_status_finish();
            }
        }
        if has_tasks {
            let (tx, rx) = mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            let spawned = if platform == "douyin" {
                let cmd_tx = self.cmt_tx.clone();
                let cancel_worker = cancel.clone();
                std::thread::Builder::new().name("live-recent-status".into()).spawn(move || {
                    for (rid, sec) in tasks_dy {
                        if cancel_worker.load(Ordering::Relaxed) {
                            break;
                        }
                        let (rtx, rrx) = mpsc::channel();
                        if cmd_tx.send(FeedCmd::FetchUserLiveStatus { sec_uid: sec, reply: rtx }).is_err() {
                            break;
                        }
                        let deadline = Instant::now() + Duration::from_secs(8);
                        let res = loop {
                            if cancel_worker.load(Ordering::Relaxed) {
                                break Err("已取消".into());
                            }
                            let now = Instant::now();
                            if now >= deadline {
                                break Err("查询开播状态超时".into());
                            }
                            let wait = (deadline - now).min(Duration::from_millis(120));
                            match rrx.recv_timeout(wait) {
                                Ok(Ok(Some(val))) => match VideoItem::from_value(&val) {
                                    Some(mut it) => {
                                        it.is_live = true;
                                        it.platform = "douyin".into();
                                        break Ok(Some(it));
                                    }
                                    None => break Ok(None),
                                },
                                Ok(Ok(None)) => break Ok(None),
                                Ok(Err(e)) => break Err(e),
                                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                                Err(mpsc::RecvTimeoutError::Disconnected) => break Err("查询通道断开".into()),
                            }
                        };
                        if tx.send((epoch, "douyin".to_string(), rid, res)).is_err() {
                            break;
                        }
                    }
                })
            } else if platform == "bilibili" {
                let state_dir = self.opts.state_dir.clone();
                let cancel_worker = cancel.clone();
                std::thread::Builder::new().name("bili-status".into()).spawn(move || {
                    let buvid = shell_bili_buvid(&state_dir);
                    let agent = crate::live_ext::bilibili::http_agent();
                    for (rid, nick, avatar, title) in tasks_bili {
                        if cancel_worker.load(Ordering::Relaxed) {
                            break;
                        }
                        let res = match crate::live_ext::bilibili::fetch_room_status(&agent, &buvid, &rid) {
                            Ok(Some(room)) => {
                                let mut it = video_item_from_ext_room(&room);
                                if it.author.trim().is_empty() {
                                    it.author = nick;
                                }
                                if it.author_avatar.is_empty() {
                                    it.author_avatar = avatar;
                                }
                                if it.desc.trim().is_empty() {
                                    it.desc = title;
                                }
                                Ok(Some(it))
                            }
                            Ok(None) => Ok(None),
                            Err(e) => Err(e),
                        };
                        if tx.send((epoch, "bilibili".to_string(), rid, res)).is_err() {
                            break;
                        }
                    }
                })
            } else {
                let cancel_worker = cancel.clone();
                std::thread::Builder::new().name("douyu-status".into()).spawn(move || {
                    let agent = crate::live_ext::bilibili::http_agent();
                    for (rid, nick, avatar, title) in tasks_douyu {
                        if cancel_worker.load(Ordering::Relaxed) {
                            break;
                        }
                        let res = match crate::live_ext::douyu::fetch_room_status(&agent, &rid) {
                            Ok(Some(room)) => {
                                let mut it = video_item_from_ext_room(&room);
                                if it.live_online == 0 {
                                    it.live_online = room.online.max(room.hot);
                                }
                                if it.author.trim().is_empty() {
                                    it.author = nick;
                                }
                                if it.author_avatar.is_empty() {
                                    it.author_avatar = avatar;
                                }
                                if it.desc.trim().is_empty() {
                                    it.desc = title;
                                }
                                Ok(Some(it))
                            }
                            Ok(None) => Ok(None),
                            Err(e) => Err(e),
                        };
                        if tx.send((epoch, "douyu".to_string(), rid, res)).is_err() {
                            break;
                        }
                    }
                })
            };
            let spawn_failed = spawned.is_err();
            if let Some(lm) = self.live_multi.as_mut() {
                if spawn_failed {
                    lm.picker_status_mark_pending_unknown();
                    lm.picker_status_finish();
                } else {
                    lm.picker_status_rx = Some(rx);
                    lm.picker_status_loading = true;
                    lm.picker_status_deadline = Some(Instant::now() + LIVE_MULTI_PICKER_STATUS_TIMEOUT);
                    lm.picker_status_cancel = Some(cancel);
                }
            }
        }
        if has_tasks {
            crate::logln!(
                "[live_multi] picker status start platform={} probe_records={} tasks={} cache_hit={} skipped_in_use={} missing_sec={} timeout_ms={} concurrency=1",
                platform,
                records.len(),
                pending_keys.len(),
                cache_hits,
                skipped_in_use,
                immediate_unknown.len(),
                LIVE_MULTI_PICKER_STATUS_TIMEOUT.as_millis()
            );
        } else {
            crate::logln!(
                "[live_multi] picker status done platform={} probe_records={} tasks=0 cache_hit={} skipped_in_use={} missing_sec={}",
                platform,
                records.len(),
                cache_hits,
                skipped_in_use,
                immediate_unknown.len()
            );
        }
    }

    fn live_multi_refresh_bili_rec(&mut self) {
        let state_dir = self.opts.state_dir.clone();
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new().name("bili-recommend".into()).spawn(move || {
            let buvid = shell_bili_buvid(&state_dir);
            let agent = crate::live_ext::bilibili::http_agent();
            let res = crate::live_ext::bilibili::fetch_recommend(&agent, &buvid);
            let _ = tx.send(res);
        });
        if let Some(lm) = self.live_multi.as_mut() {
            lm.picker_bili_rec.clear();
            lm.picker_bili_rec_error = None;
            lm.picker_bili_rec_loading = spawned.is_ok();
            lm.picker_bili_rec_rx = if spawned.is_ok() { Some(rx) } else { None };
            if spawned.is_err() {
                lm.picker_bili_rec_error = Some("B站推荐加载失败，请稍后重试".into());
            }
        }
    }

    fn live_multi_refresh_douyin_picker_data(&mut self) {
        let rec = {
            let Some(lm) = self.live_multi.as_ref() else { return };
            self.live_multi_candidates_for(lm)
        };
        let rec_live: Vec<VideoItem> = rec.into_iter().filter(|v| v.is_live).collect();
        if let Some(lm) = self.live_multi.as_mut() {
            lm.picker_douyin_rec = rec_live;
        }
    }

    fn live_multi_refresh_picker_follow(&mut self, tab: u8) {
        let platform = picker_platform_for_tab(tab);
        let items: Vec<VideoItem> = match platform {
            "douyin" => self.follow_live_items.iter().filter(|v| v.is_live).cloned().collect(),
            "bilibili" => ext_follow_ref(&self.ext_follows, 1)
                .map(|f| {
                    let mut seen = std::collections::HashSet::new();
                    f.rooms
                        .iter()
                        .filter(|r| r.is_live)
                        .filter(|r| seen.insert(picker_room_norm(&r.room_id)))
                        .map(video_item_from_ext_room)
                        .collect()
                })
                .unwrap_or_default(),
            "douyu" => ext_follow_ref(&self.ext_follows, 2)
                .map(|f| {
                    let mut seen = std::collections::HashSet::new();
                    f.rooms
                        .iter()
                        .filter(|r| r.is_live)
                        .filter(|r| seen.insert(picker_room_norm(&r.room_id)))
                        .map(video_item_from_ext_room)
                        .collect()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        if let Some(lm) = self.live_multi.as_mut() {
            lm.picker_follow = items;
        }
    }

    pub(super) fn live_plaza_ensure_ext_loaded(&mut self, platform: usize, refresh_cached: bool) {
        if platform != 1 && platform != 2 {
            return;
        }
        self.refresh_ext_follow_for(platform, false);
        let Some(tab) = self.live_ext_tab_for(platform) else { return };
        if tab.loading || tab.rx.is_some() {
            return;
        }
        if !refresh_cached && !tab.items.is_empty() {
            return;
        }
        let had_items = !tab.items.is_empty();
        let gen = tab.gen.wrapping_add(1);
        tab.gen = gen;
        tab.loading = true;
        tab.error = None;
        tab.loading_more = false;
        tab.more_error = false;
        tab.more_rx = None;
        let (tx, rx) = mpsc::channel();
        let sd = self.opts.state_dir.clone();
        let plat = platform;
        let spawned = std::thread::Builder::new().name("plaza-ext-list".into()).spawn(move || {
            let agent = crate::live_ext::bilibili::http_agent();
            let res = if plat == 1 {
                let buvid = shell_bili_buvid(&sd);
                crate::live_ext::bilibili::fetch_recommend_page(&agent, &buvid, 1)
            } else {
                crate::live_ext::douyu::fetch_hot_page(&agent, 1)
            };
            let _ = tx.send((gen, res));
        });
        if spawned.is_ok() {
            let tab = self.live_ext_tab_for(platform).unwrap();
            tab.rx = Some((gen, rx));
            let page_size = if platform == 1 {
                crate::live_ext::bilibili::RECOMMEND_PAGE_SIZE
            } else {
                crate::live_ext::douyu::HOT_PAGE_SIZE
            };
            let mode = if had_items { "background_refresh" } else { "initial" };
            crate::logln!(
                "[live_plaza] ext list request platform={} page=1 page_size={} gen={} mode={}",
                platform,
                page_size,
                gen,
                mode
            );
        } else if let Some(tab) = self.live_ext_tab_for(platform) {
            tab.loading = false;
            tab.loaded = true;
            tab.items.clear();
            tab.page = 0;
            tab.has_more = false;
            tab.error = Some("加载线程启动失败".into());
            crate::logln!("[live_plaza] ext list failed platform={} gen={} page=1 retry=manual err=spawn", platform, gen);
        }
        self.ui_dirty = true;
    }

    pub(super) fn live_plaza_load_more(&mut self, platform: usize, manual: bool) {
        if platform != 1 && platform != 2 {
            return;
        }
        let Some(tab) = self.live_ext_tab_for(platform) else { return };
        if !tab.loaded || tab.loading || tab.loading_more || !tab.has_more {
            return;
        }
        if tab.more_error && !manual {
            return;
        }
        if !tab.query.trim().is_empty() {
            return;
        }
        let gen = tab.gen;
        let next_page = tab.page.saturating_add(1).max(2);
        tab.loading_more = true;
        tab.more_error = false;
        let (tx, rx) = mpsc::channel();
        let sd = self.opts.state_dir.clone();
        let plat = platform;
        let spawned = std::thread::Builder::new().name("plaza-ext-more".into()).spawn(move || {
            let agent = crate::live_ext::bilibili::http_agent();
            let res = if plat == 1 {
                let buvid = shell_bili_buvid(&sd);
                crate::live_ext::bilibili::fetch_recommend_page(&agent, &buvid, next_page)
            } else {
                crate::live_ext::douyu::fetch_hot_page(&agent, next_page)
            };
            let _ = tx.send((gen, next_page, res));
        });
        if spawned.is_ok() {
            let tab = self.live_ext_tab_for(platform).unwrap();
            tab.more_rx = Some((gen, next_page, rx));
            let page_size = if platform == 1 {
                crate::live_ext::bilibili::RECOMMEND_PAGE_SIZE
            } else {
                crate::live_ext::douyu::HOT_PAGE_SIZE
            };
            let trigger = if manual { "retry" } else { "scroll" };
            crate::logln!(
                "[live_plaza] ext list more request platform={} page={} page_size={} gen={} trigger={}",
                platform,
                next_page,
                page_size,
                gen,
                trigger
            );
        } else if let Some(tab) = self.live_ext_tab_for(platform) {
            tab.loading_more = false;
            tab.more_error = true;
            crate::logln!(
                "[live_plaza] ext list more failed platform={} page={} gen={} retry=manual err=spawn",
                platform,
                next_page,
                gen
            );
        }
        self.ui_dirty = true;
    }

    pub(super) fn live_plaza_retry_list(&mut self, platform: usize) {
        if let Some(tab) = self.live_ext_tab_for(platform) {
            tab.rx = None;
            tab.loading = false;
            tab.loading_more = false;
            tab.more_rx = None;
            tab.more_error = false;
            tab.error = None;
        }
        self.live_plaza_ensure_ext_loaded(platform, true);
    }

    pub(super) fn live_plaza_retry_more(&mut self, platform: usize) {
        if let Some(tab) = self.live_ext_tab_for(platform) {
            tab.more_error = false;
        }
        self.live_plaza_load_more(platform, true);
    }

    pub(super) fn live_plaza_ext_status_flags(&self, platform: usize) -> (bool, bool, bool) {
        let Some(tab) = self.live_ext_tab_for_ref(platform) else { return (false, false, false) };
        if !tab.query.trim().is_empty() {
            return (false, false, false);
        }
        let loading_more = tab.loading_more;
        let more_error = tab.more_error && !tab.loading_more;
        let done = tab.loaded
            && !tab.loading
            && tab.error.is_none()
            && !tab.has_more
            && !tab.items.is_empty()
            && !loading_more
            && !more_error;
        (loading_more, more_error, done)
    }

    fn live_ext_tab_for_ref(&self, platform: usize) -> Option<&LivePlazaExtTab> {
        if platform == 1 {
            self.live_ext_tabs.first()
        } else if platform == 2 {
            self.live_ext_tabs.get(1)
        } else {
            None
        }
    }

    pub(super) fn live_plaza_ext_footer_h(&self, platform: usize) -> f32 {
        let (a, b, c) = self.live_plaza_ext_status_flags(platform);
        if a || b || c {
            ui::LIVE_EXT_STATUS_H
        } else {
            0.0
        }
    }

    pub(super) fn live_plaza_submit_search(&mut self) {
        let Some(platform) = (match self.live_platform { 1 => Some(1usize), 2 => Some(2usize), _ => None }) else {
            return;
        };
        self.blur(ui::InputFieldId::LivePlazaSearch);
        let q = self.live_ext_tab().map(|t| t.query.trim().to_string()).unwrap_or_default();
        if q.is_empty() {
            if let Some(t) = self.live_ext_tab_for(platform) {
                t.search_seq = t.search_seq.wrapping_add(1);
                t.search_rx = None;
                t.search_loading = false;
                t.search_results = None;
                t.search_error = None;
            }
            self.browse_scroll = 0.0;
            self.browse_scroll_target = 0.0;
            self.ui_dirty = true;
            return;
        }
        if platform == 2 {
            let direct = crate::live_ext::douyu::parse_douyu_input(&q).is_ok();
            if !direct {
                let ql = q.to_lowercase();
                let items = self.live_ext_tab().map(|t| t.items.clone()).unwrap_or_default();
                let filtered: Vec<crate::live_ext::LiveExtRoom> = items
                    .iter()
                    .filter(|r| {
                        r.is_live
                            && (r.nickname.to_lowercase().contains(&ql)
                                || r.title.to_lowercase().contains(&ql)
                                || r.category.to_lowercase().contains(&ql))
                    })
                    .cloned()
                    .collect();
                if let Some(t) = self.live_ext_tab_for(platform) {
                    t.search_seq = t.search_seq.wrapping_add(1);
                    t.search_rx = None;
                    t.search_loading = false;
                    t.search_error = None;
                    t.search_results = Some(filtered);
                    t.search_query = q.clone();
                }
                self.browse_scroll = 0.0;
                self.browse_scroll_target = 0.0;
                self.live_plaza_ensure_ext_loaded(2, false);
                crate::logln!("[live_plaza] douyu local filter len={}", q.chars().count());
                self.ui_dirty = true;
                return;
            }
        }
        let seq = self.live_ext_tab().map(|t| t.search_seq.wrapping_add(1)).unwrap_or(1);
        let (tx, rx) = mpsc::channel();
        let sd = self.opts.state_dir.clone();
        let q2 = q.clone();
        let spawned = std::thread::Builder::new().name("plaza-ext-search".into()).spawn(move || {
            let agent = crate::live_ext::bilibili::http_agent();
            let res: Result<Vec<crate::live_ext::LiveExtRoom>, String> = if platform == 1 {
                let buvid = shell_bili_buvid(&sd);
                if crate::live_ext::bilibili::parse_bili_input(&q2).is_ok() {
                    crate::live_ext::bilibili::fetch_room_by_input(&agent, &buvid, &q2).map(|r| vec![r])
                } else {
                    crate::live_ext::bilibili::fetch_search(&agent, &buvid, &q2).map(|list| list.into_iter().filter(|r| r.is_live).collect())
                }
            } else if crate::live_ext::douyu::parse_douyu_input(&q2).is_ok() {
                crate::live_ext::douyu::fetch_room_by_input(&agent, &q2).map(|r| vec![r])
            } else {
                Err("请输入房间号或直播间链接".into())
            };
            let _ = tx.send((seq, res));
        });
        if spawned.is_ok() {
            if let Some(t) = self.live_ext_tab_for(platform) {
                t.search_seq = seq;
                t.search_rx = Some((seq, rx));
                t.search_loading = true;
                t.search_error = None;
                t.search_results = None;
                t.search_query = q.clone();
            }
            self.browse_scroll = 0.0;
            self.browse_scroll_target = 0.0;
            let plat_name = if platform == 1 { "bilibili" } else { "douyu" };
            crate::logln!("[live_plaza] ext search request platform={} len={}", plat_name, q.chars().count());
        } else if let Some(t) = self.live_ext_tab_for(platform) {
            t.search_loading = false;
            t.search_error = Some("搜索线程启动失败".into());
        }
        self.ui_dirty = true;
    }

    pub(super) fn live_plaza_poll_ext(&mut self) {
        let mut dirty = false;
        let mut rank_ctl_evt: Option<String> = None;
        for ev in self.live_viewers.poll() {
            let from_ranks = ev.ranks.is_some();
            if let Some(v) = ev.value {
                dirty = true;
                if let Some(l) = self.live_room.as_mut() {
                    if l.platform == ev.platform && l.room_id == ev.room_id {
                        let realtime_block = l.danmu_online_locked;
                        if !realtime_block && l.online != v {
                            l.online = v;
                        }
                        if !from_ranks {
                            l.viewer_next_refresh = Some(Instant::now() + Duration::from_secs(LIVE_VIEWER_REFRESH_SECS));
                        }
                    }
                }
                if let Some(lm) = self.live_multi.as_mut() {
                    for i in 0..lm.panes.len() {
                        let p = &mut lm.panes[i];
                        if p.has_room() && p.platform == ev.platform && p.room_id == ev.room_id && p.online != v {
                            p.online = v;
                            dirty = true;
                        }
                    }
                }
            }
            if ev.ranks.is_some() || ev.rank_err.is_some() {
                if let Some(l) = self.live_room.as_mut() {
                    if l.platform == ev.platform && l.room_id == ev.room_id {
                        l.rank_pending = false;
                        if let Some(data) = ev.ranks {
                            let mut top = if l.platform == "douyu" {
                                data.groups[0].iter().flat_map(|g| g.seats.iter().cloned()).collect::<Vec<_>>()
                            } else {
                                data.ranks
                            };
                            top.retain(|r| !r.nickname.trim().is_empty());
                            top.sort_by_key(|r| if r.rank == 0 { u64::MAX } else { r.rank });
                            top.truncate(3);
                            l.ranks = top;
                            l.rank_next_refresh = Some(Instant::now() + Duration::from_secs(LIVE_RANK_REFRESH_SECS));
                            dirty = true;
                            crate::logln!(
                                "[live_ranks] apply platform={} room={} count={} next_refresh_s={}",
                                l.platform,
                                l.room_id,
                                l.ranks.len(),
                                LIVE_RANK_REFRESH_SECS
                            );
                            rank_ctl_evt = Some(format!("\"ev\":\"live_rank_ok\",\"platform\":\"{}\",\"count\":{}", l.platform, l.ranks.len()));
                        } else if let Some(e) = ev.rank_err {
                            l.ranks.clear();
                            l.rank_next_refresh = None;
                            crate::logln!(
                                "[live_ranks] err platform={} room={} retry=0 err={}",
                                l.platform,
                                l.room_id,
                                e.chars().take(120).collect::<String>()
                            );
                            rank_ctl_evt = Some(format!("\"ev\":\"live_rank_err\",\"platform\":\"{}\",\"retry\":0", l.platform));
                        }
                    }
                }
            }
        }
        if let Some(evt) = rank_ctl_evt {
            self.log_ctl(&evt);
        }
        for idx in 0..2usize {
            let platform = idx + 1;
            let mut list_res: Option<(u64, Result<crate::live_ext::ExtRoomPage, String>)> = None;
            let mut more_res: Option<(u64, u32, Result<crate::live_ext::ExtRoomPage, String>)> = None;
            let mut search_res: Option<(u64, Result<Vec<crate::live_ext::LiveExtRoom>, String>)> = None;
            let tab = &mut self.live_ext_tabs[idx];
            if let Some((gen, rx)) = tab.rx.as_ref() {
                match rx.try_recv() {
                    Ok(r) => list_res = Some(r),
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => list_res = Some((*gen, Err("列表线程已停止".into()))),
                }
            }
            if let Some((gen, page, rx)) = tab.more_rx.as_ref() {
                match rx.try_recv() {
                    Ok(r) => more_res = Some(r),
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => more_res = Some((*gen, *page, Err("列表线程已停止".into()))),
                }
            }
            if let Some((seq, rx)) = tab.search_rx.as_ref() {
                match rx.try_recv() {
                    Ok((_, r)) => search_res = Some((*seq, r)),
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => search_res = Some((*seq, Err("搜索线程已停止".into()))),
                }
            }
            if let Some((rgen, r)) = list_res {
                tab.rx = None;
                if rgen != tab.gen {
                    crate::logln!(
                        "[live_plaza] ext list stale platform={} gen={} current_gen={}",
                        platform,
                        rgen,
                        tab.gen
                    );
                } else {
                    tab.loading = false;
                    tab.loaded = true;
                    match r {
                        Ok(page) => {
                            let raw = page.raw_count;
                            let mut out: Vec<crate::live_ext::LiveExtRoom> = Vec::new();
                            for x in page.items.into_iter().filter(|x| x.is_live) {
                                if !out.iter().any(|y| y.room_id == x.room_id) {
                                    out.push(x);
                                }
                            }
                            let kept = out.len();
                            tab.items = out;
                            tab.page = 1;
                            tab.has_more = page.has_more && !tab.items.is_empty();
                            tab.error = None;
                            tab.loading_more = false;
                            tab.more_error = false;
                            tab.more_rx = None;
                            crate::logln!(
                                "[live_plaza] ext list loaded platform={} page=1 gen={} raw={} kept={} has_more={}",
                                platform,
                                rgen,
                                raw,
                                kept,
                                tab.has_more
                            );
                            if platform == 2 {
                                let q = tab.query.trim().to_string();
                                if !q.is_empty() && crate::live_ext::douyu::parse_douyu_input(&q).is_err() && tab.search_rx.is_none() {
                                    let ql = q.to_lowercase();
                                    tab.search_results = Some(
                                        tab.items
                                            .iter()
                                            .filter(|r| r.nickname.to_lowercase().contains(&ql) || r.title.to_lowercase().contains(&ql) || r.category.to_lowercase().contains(&ql))
                                            .cloned()
                                            .collect(),
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            tab.items.clear();
                            tab.page = 0;
                            tab.has_more = false;
                            tab.loading_more = false;
                            tab.more_error = false;
                            tab.more_rx = None;
                            tab.error = Some(e.clone());
                            crate::logln!(
                                "[live_plaza] ext list failed platform={} page=1 gen={} retry=manual err={}",
                                platform,
                                rgen,
                                e.chars().take(120).collect::<String>()
                            );
                        }
                    }
                    dirty = true;
                }
            }
            if let Some((rgen, rpage, r)) = more_res {
                tab.more_rx = None;
                if rgen != tab.gen || rpage != tab.page.saturating_add(1) || rpage < 2 {
                    tab.loading_more = false;
                    crate::logln!(
                        "[live_plaza] ext list more stale platform={} gen={} page={} current_gen={} current_page={}",
                        platform,
                        rgen,
                        rpage,
                        tab.gen,
                        tab.page
                    );
                } else {
                    tab.loading_more = false;
                    match r {
                        Ok(page) => {
                            let raw = page.raw_count;
                            let returned = page.items.len();
                            let mut added = 0usize;
                            let mut dup = 0usize;
                            for x in page.items.into_iter().filter(|x| x.is_live) {
                                if tab.items.iter().any(|y| y.room_id == x.room_id) {
                                    dup += 1;
                                } else {
                                    tab.items.push(x);
                                    added += 1;
                                }
                            }
                            tab.page = rpage;
                            tab.has_more = page.has_more && returned > 0 && added > 0;
                            tab.more_error = false;
                            crate::logln!(
                                "[live_plaza] ext list more loaded platform={} page={} gen={} raw={} returned={} added={} dup={} total={} has_more={}",
                                platform,
                                rpage,
                                rgen,
                                raw,
                                returned,
                                added,
                                dup,
                                tab.items.len(),
                                tab.has_more
                            );
                        }
                        Err(e) => {
                            tab.more_error = true;
                            crate::logln!(
                                "[live_plaza] ext list more failed platform={} page={} gen={} retry=manual err={}",
                                platform,
                                rpage,
                                rgen,
                                e.chars().take(120).collect::<String>()
                            );
                        }
                    }
                    dirty = true;
                }
            }
            if let Some((rseq, r)) = search_res {
                let latest = tab.search_seq;
                tab.search_rx = None;
                if rseq == latest {
                    tab.search_loading = false;
                    match r {
                        Ok(v) => {
                            tab.search_results = Some(v.into_iter().filter(|x| x.is_live).collect());
                            tab.search_error = None;
                        }
                        Err(e) => {
                            tab.search_results = None;
                            tab.search_error = Some(e);
                        }
                    }
                    dirty = true;
                }
            }
        }
        if dirty {
            self.ui_dirty = true;
        }
    }

    pub(super) unsafe fn live_multi_fill_pane_with_room(&mut self, room: &crate::live_ext::LiveExtRoom) {
        let layout = self.live_multi.as_ref().map(|lm| lm.active_layout() as usize).unwrap_or(2);
        let default_logged = self.ext_platform_logged_in(&room.platform);
        let default_req = ext_default_request(&room.platform, layout as u8, default_logged);
        let Some(lm) = self.live_multi.as_mut() else { return };
        let key = format!("{}:{}", room.platform, room.room_id);
        for i in 0..layout {
            if lm.panes[i].has_room() {
                let k = format!("{}:{}", lm.panes[i].platform, lm.panes[i].room_id);
                if k == key {
                    lm.flash_msg(format!("该直播间已在第 {} 格", i + 1));
                    self.ui_dirty = true;
                    return;
                }
            }
        }
        let Some(target) = (0..layout).find(|&i| !lm.panes[i].has_room()) else {
            lm.flash_msg("当前没有空位，请先关闭一格");
            self.ui_dirty = true;
            return;
        };
        {
            let p = &mut lm.panes[target];
            p.reset_perf();
            p.platform = room.platform.clone();
            p.item = Some(video_item_from_ext_room(room));
            p.room_id = room.room_id.clone();
            p.nickname = room.nickname.clone();
            p.title = room.title.clone();
            p.avatar = room.avatar.clone();
            p.online = 0;
            p.quality = None;
            p.err.clear();
            p.fails = 0;
            p.given_up = false;
            p.resolving = false;
            p.resolve_rx = None;
            p.ext_rx = None;
            p.ext_need_fetch = true;
            p.ext_request_qn = Some(default_req);
            p.ext_alt_tried = false;
            p.ext_use_alt = false;
            p.ext_refetch_streak = 0;
            p.ext_cooldown_until = None;
            p.ext_refetch_window = None;
            p.ext_refetch_window_count = 0;
            p.detail_fetched = false;
            p.ext_wait_since = None;
            p.ext_auth_login = false;
            p.ext_fallback_tried = false;
            p.ext_login_error.clear();
        }
        lm.halted = None;
        lm.focus = target;
        lm.enqueue(target);
        lm.flash_msg(format!("{}直播间已放入第 {} 格", crate::live_ext::platform_label(&room.platform), target + 1));
        crate::logln!("[live_multi] fill ext pane={} platform={} room={}", target, room.platform, room.room_id);
        self.record_live_recent(
            &room.platform,
            &room.room_id,
            &room.nickname,
            &room.avatar,
            &room.title,
            &room.category,
            room.online.max(room.hot),
            "",
        );
        self.ui_dirty = true;
    }

    pub(super) fn live_multi_switch_tab(&mut self, tab: u8) {
        let tab = tab.min(2);
        if let Some(lm) = self.live_multi.as_mut() {
            lm.picker_tab = tab;
            lm.search_reset_mode();
            lm.search_text.clear();
            lm.picker_offline_expanded = false;
            lm.picker_unknown_expanded = false;
            lm.picker_scroll = 0.0;
            lm.picker_cancel_status_refresh();
        }
        if self.focused(ui::InputFieldId::LiveMultiSearch) {
            self.blur(ui::InputFieldId::LiveMultiSearch);
        }
        self.live_multi_refresh_picker_follow(tab);
        match tab {
            0 => {
                self.live_multi_refresh_douyin_picker_data();
                self.live_multi_refresh_statuses(0);
            }
            1 => {
                self.live_multi_refresh_bili_rec();
                self.live_multi_refresh_statuses(1);
            }
            _ => {
                self.live_multi_refresh_statuses(2);
            }
        }
        self.live_multi_rebuild_picker_display();
        crate::logln!("[live_multi] picker tab={}", tab);
        self.ui_dirty = true;
    }

    pub(super) unsafe fn live_multi_open_picker(&mut self, target: usize) {
        if let Some(lm) = self.live_multi.as_mut() {
            lm.picker_target = target.min(3);
            lm.picker_open = true;
            lm.picker_tab = 0;
            lm.picker_offline_expanded = false;
            lm.picker_unknown_expanded = false;
            lm.picker_pinned_collapsed = false;
            lm.picker_recent_collapsed = false;
            lm.picker_follow_collapsed = false;
            lm.picker_recommend_collapsed = false;
            lm.picker_scroll = 0.0;
            lm.picker_cancel_status_refresh();
            lm.picker_status.clear();
            lm.picker_bili_rec.clear();
            lm.picker_bili_rec_loading = false;
            lm.picker_bili_rec_error = None;
            lm.picker_bili_rec_rx = None;
            lm.search_text.clear();
            lm.search_reset_mode();
        }
        self.live_multi_refresh_picker_follow(0);
        self.live_multi_refresh_douyin_picker_data();
        self.live_multi_refresh_statuses(0);
        self.live_multi_rebuild_picker_display();
        if let Some(lm) = self.live_multi.as_ref() {
            crate::logln!(
                "[live_multi] picker open target={} tab={} rows={} recent={} status_pending={} recent_collapsed={} recommend_collapsed={}",
                lm.picker_target,
                lm.picker_tab,
                lm.picker_display.len(),
                self.live_recent.iter().filter(|r| r.platform == "douyin").count(),
                lm.picker_status_pending,
                lm.picker_recent_collapsed,
                lm.picker_recommend_collapsed
            );
        }
        self.ui_dirty = true;
    }

    /// 关闭选房面板（失焦搜索框 + 清空面板/搜索状态）。
    pub(super) unsafe fn live_multi_close_picker(&mut self, source: &str) {
        let was_open = self.live_multi.as_ref().map(|lm| lm.picker_open).unwrap_or(false);
        self.blur(ui::InputFieldId::LiveMultiSearch);
        if let Some(lm) = self.live_multi.as_mut() {
            lm.picker_reset();
        }
        self.ui_dirty = true;
        crate::logln!("[live_multi] picker close via={} was_open={}", source, was_open);
    }

    /// 退出搜索结果视图，回到默认候选列表（保留搜索框文本）。
    unsafe fn live_multi_exit_search(&mut self) {
        if let Some(lm) = self.live_multi.as_mut() {
            lm.search_reset_mode();
            lm.picker_scroll = 0.0;
        }
        self.live_multi_rebuild_picker_display();
        self.ui_dirty = true;
        crate::logln!("[live_multi] search exit mode");
    }

    /// 清空搜索框并回到默认候选列表。
    pub(super) unsafe fn live_multi_clear_search(&mut self) {
        if let Some(lm) = self.live_multi.as_mut() {
            lm.search_text.clear();
            lm.search_reset_mode();
            lm.picker_scroll = 0.0;
        }
        if self.focused(ui::InputFieldId::LiveMultiSearch) {
            self.edit.reset(0);
        }
        self.live_multi_rebuild_picker_display();
        self.ui_dirty = true;
    }

    /// 选房面板：提交直播搜索（Enter / 点「搜索」），结果由 poll_live_multi 收取。
    pub(super) unsafe fn live_multi_submit_search(&mut self) {
        let (kw, tab, seq) = match self.live_multi.as_mut() {
            Some(lm) if lm.picker_open => {
                lm.search_seq = lm.search_seq.wrapping_add(1);
                (lm.search_text.trim().to_string(), lm.picker_tab, lm.search_seq)
            }
            _ => return,
        };
        if kw.is_empty() {
            return;
        }
        let platform = match tab {
            1 => "bilibili",
            2 => "douyu",
            _ => "douyin",
        };
        let mut rx_ext: Option<Receiver<(u64, String, Result<Vec<VideoItem>, String>)>> = None;
        let mut rx_dy: Option<Receiver<Result<feed::LiveSearchPage, String>>> = None;
        let mut spawn_err: Option<String> = None;
        if tab == 1 {
            let state_dir = self.opts.state_dir.clone();
            let (tx, rx) = mpsc::channel();
            let kw2 = kw.clone();
            let spawned = std::thread::Builder::new().name("bili-search".into()).spawn(move || {
                let buvid = shell_bili_buvid(&state_dir);
                let agent = crate::live_ext::bilibili::http_agent();
                let res: Result<Vec<VideoItem>, String> = if crate::live_ext::bilibili::parse_bili_input(&kw2).is_ok() {
                    crate::live_ext::bilibili::fetch_room_by_input(&agent, &buvid, &kw2).map(|r| vec![video_item_from_ext_room(&r)])
                } else {
                    crate::live_ext::bilibili::fetch_search(&agent, &buvid, &kw2).map(|list| list.iter().map(video_item_from_ext_room).collect())
                };
                let _ = tx.send((seq, "bilibili".to_string(), res));
            });
            if spawned.is_ok() {
                rx_ext = Some(rx);
            } else {
                spawn_err = Some("搜索通道不可用，请稍后重试".into());
            }
        } else if tab == 2 {
            let (tx, rx) = mpsc::channel();
            let kw2 = kw.clone();
            let spawned = std::thread::Builder::new().name("douyu-search".into()).spawn(move || {
                let agent = crate::live_ext::bilibili::http_agent();
                let res: Result<Vec<VideoItem>, String> = if crate::live_ext::douyu::parse_douyu_input(&kw2).is_ok() {
                    crate::live_ext::douyu::fetch_room_by_input(&agent, &kw2).map(|r| {
                        let mut it = video_item_from_ext_room(&r);
                        if it.live_online == 0 {
                            it.live_online = r.online.max(r.hot);
                        }
                        vec![it]
                    })
                } else {
                    crate::live_ext::douyu::fetch_search(&agent, &kw2, 1).map(|list| {
                        list.into_iter()
                            .map(|r| {
                                let mut it = video_item_from_ext_room(&r);
                                if it.live_online == 0 {
                                    it.live_online = r.online.max(r.hot);
                                }
                                it
                            })
                            .collect()
                    })
                };
                let _ = tx.send((seq, "douyu".to_string(), res));
            });
            if spawned.is_ok() {
                rx_ext = Some(rx);
            } else {
                spawn_err = Some("搜索通道不可用，请稍后重试".into());
            }
        } else {
            let (tx, rx) = mpsc::channel();
            let sent = self
                .cmt_tx
                .send(FeedCmd::FetchLiveSearch {
                    keyword: kw.clone(),
                    offset: 0,
                    search_id: String::new(),
                    include_offline: false,
                    reply: tx,
                })
                .is_ok();
            if sent {
                rx_dy = Some(rx);
            } else {
                spawn_err = Some("搜索通道不可用，请稍后重试".into());
            }
        }
        let loading = spawn_err.is_none();
        if let Some(lm) = self.live_multi.as_mut() {
            lm.search_kw = kw.clone();
            lm.search_platform = platform.into();
            lm.search_seq = seq;
            lm.search_rows.clear();
            lm.search_error = spawn_err;
            lm.search_loading = loading;
            lm.search_rx = rx_dy;
            lm.ext_search_rx = rx_ext;
            lm.picker_scroll = 0.0;
        }
        self.live_multi_rebuild_picker_display();
        crate::logln!("[live_multi] search req tab={} platform={} kw_len={}", tab, platform, kw.chars().count());
        self.ui_dirty = true;
    }

    pub(super) unsafe fn live_multi_pick_row(&mut self, row: usize) {
        let (target, row_data) = {
            let Some(lm) = self.live_multi.as_ref() else { return };
            let Some(r) = lm.picker_display.get(row).cloned() else { return };
            (lm.picker_target.min(3), r)
        };
        match row_data.kind {
            PICKER_ROW_PINNED_HEADER | PICKER_ROW_HEADER | PICKER_ROW_FOLLOW_HEADER | PICKER_ROW_RECOMMEND_HEADER => {
                let which = match row_data.kind {
                    PICKER_ROW_PINNED_HEADER => "pinned",
                    PICKER_ROW_HEADER => "recent",
                    PICKER_ROW_FOLLOW_HEADER => "follow",
                    _ => "recommend",
                };
                let collapsed = if let Some(lm) = self.live_multi.as_mut() {
                    let v = match row_data.kind {
                        PICKER_ROW_PINNED_HEADER => {
                            lm.picker_pinned_collapsed = !lm.picker_pinned_collapsed;
                            lm.picker_pinned_collapsed
                        }
                        PICKER_ROW_HEADER => {
                            lm.picker_recent_collapsed = !lm.picker_recent_collapsed;
                            lm.picker_recent_collapsed
                        }
                        PICKER_ROW_FOLLOW_HEADER => {
                            lm.picker_follow_collapsed = !lm.picker_follow_collapsed;
                            lm.picker_follow_collapsed
                        }
                        _ => {
                            lm.picker_recommend_collapsed = !lm.picker_recommend_collapsed;
                            lm.picker_recommend_collapsed
                        }
                    };
                    lm.picker_scroll = 0.0;
                    v
                } else {
                    false
                };
                self.live_multi_rebuild_picker_display();
                crate::logln!("[live_multi] picker section={} collapsed={}", which, collapsed);
                self.ui_dirty = true;
                return;
            }
            PICKER_ROW_OFFLINE_FOLD => {
                if let Some(lm) = self.live_multi.as_mut() {
                    if row_data.offline_count > 0 {
                        lm.picker_offline_expanded = !lm.picker_offline_expanded;
                    }
                }
                self.live_multi_rebuild_picker_display();
                self.ui_dirty = true;
                return;
            }
            PICKER_ROW_UNKNOWN_FOLD => {
                if let Some(lm) = self.live_multi.as_mut() {
                    if row_data.offline_count > 0 {
                        lm.picker_unknown_expanded = !lm.picker_unknown_expanded;
                    }
                }
                self.live_multi_rebuild_picker_display();
                self.ui_dirty = true;
                return;
            }
            PICKER_ROW_PLACEHOLDER => {
                if row_data.error {
                    let is_search = self.live_multi.as_ref().map(|lm| !lm.search_kw.is_empty()).unwrap_or(false);
                    if is_search {
                        self.live_multi_submit_search();
                    } else {
                        self.live_multi_refresh_bili_rec();
                    }
                }
                return;
            }
            PICKER_ROW_PINNED_LIVE
            | PICKER_ROW_RECENT_LIVE
            | PICKER_ROW_FOLLOW_LIVE
            | PICKER_ROW_RECOMMEND_LIVE
            | PICKER_ROW_SEARCH_LIVE
            | PICKER_ROW_UNKNOWN_ROOM => {}
            _ => return,
        }
        if row_data.in_use_pane > 0 {
            if let Some(lm) = self.live_multi.as_mut() {
                lm.flash_msg(format!("该直播间已在第 {} 格播放", row_data.in_use_pane));
            }
            crate::logln!("[live_multi] pick blocked in_use pane={} room={}", row_data.in_use_pane, row_data.room_id);
            self.ui_dirty = true;
            return;
        }
        let Some(item) = row_data.item else { return };
        if !item.is_live {
            if let Some(lm) = self.live_multi.as_mut() {
                lm.flash_msg("该主播暂未开播，不能加入多屏");
            }
            self.ui_dirty = true;
            return;
        }
        self.live_multi_close_picker("assign");
        self.live_multi_assign_room(target, item);
    }

    pub(super) fn live_multi_picker_pin(&mut self, row: usize) {
        let Some(r) = self.live_multi.as_ref().and_then(|lm| lm.picker_display.get(row)).cloned() else { return };
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let Some(new_state) = self
            .live_multi
            .as_mut()
            .and_then(|lm| picker_pin_toggle_record(lm, &mut self.live_recent, &r, now_s))
        else {
            return;
        };
        let platform = if r.platform.is_empty() { "douyin" } else { r.platform.as_str() };
        let rid = picker_room_norm(&r.room_id);
        if let Some(lm) = self.live_multi.as_mut() {
            lm.flash_msg(if new_state { "已置顶" } else { "已取消置顶" });
        }
        self.save_live_recent();
        self.live_multi_rebuild_picker_display();
        crate::logln!("[live_multi] picker pin platform={} room={} pinned={}", platform, rid, new_state);
        self.ui_dirty = true;
    }

    pub(super) fn live_multi_picker_remove(&mut self, row: usize) {
        let Some(r) = self.live_multi.as_ref().and_then(|lm| lm.picker_display.get(row)).cloned() else { return };
        if !r.can_remove || r.room_id.trim().is_empty() {
            return;
        }
        let platform = if r.platform.is_empty() { "douyin" } else { r.platform.as_str() };
        let rid = picker_room_norm(&r.room_id);
        if live_recent_remove(&mut self.live_recent, platform, &rid) {
            crate::logln!("[live_multi] picker remove platform={} room={}", platform, rid);
            if let Some(lm) = self.live_multi.as_mut() {
                lm.flash_msg("已从常看移除");
            }
            self.save_live_recent();
            self.live_multi_rebuild_picker_display();
        }
        self.ui_dirty = true;
    }

    /// 把某房间绑定到指定格（替换原内容）；若该格在当前布局可见则入队取流。
    unsafe fn live_multi_assign_room(&mut self, i: usize, item: VideoItem) {
        let room_id = live_room_key_of(&item);
        if room_id.is_empty() {
            return;
        }
        let platform = live_item_platform(&item).to_string();
        let category = item.live_category.clone();
        let rec = (item.author.clone(), item.author_avatar.clone(), item.desc.clone(), item.live_online, item.author_sec_uid.clone());
        let pane_online = if platform == "douyin" { rec.3 } else { 0 };
        let init_vol = if self.volume > 0.001 { self.volume.clamp(0.0, 1.0) } else { 1.0 };
        {
            let Some(lm) = self.live_multi.as_mut() else { return };
            lm.release_pane(i, true);
            {
                let p = &mut lm.panes[i];
                p.item = Some(item);
                p.platform = platform.clone();
                p.room_id = room_id.clone();
                p.nickname = rec.0.clone();
                p.title = rec.2.clone();
                p.avatar = rec.1.clone();
                p.online = pane_online;
                p.volume = init_vol;
                p.quality = None;
                p.ext_request_qn = None;
                p.ext_alt_tried = false;
                p.ext_use_alt = false;
                p.ext_refetch_streak = 0;
                p.ext_refetch_window = None;
                p.ext_refetch_window_count = 0;
                p.ext_cooldown_until = None;
            }
            let layout = lm.active_layout();
            if i < layout {
                if !lm.panes[lm.focus].has_room() && lm.pane_phase(lm.focus) != 2 {
                    lm.focus = i;
                }
                if lm.focus == i && lm.maximized.is_none() {
                    // 新加入的格成为主格：设为唯一有声，其余格静音
                    for k in 0..4 {
                        lm.panes[k].muted = k != i;
                    }
                }
                lm.enqueue(i);
            }
            lm.flash_msg(format!("第 {} 格：{}", i + 1, if rec.0.is_empty() { "主播" } else { rec.0.as_str() }));
            self.ui_dirty = true;
        }
        crate::logln!("[live_multi] assign pane={} platform={} room={}", i, platform, room_id);
        self.record_live_recent(&platform, &room_id, &rec.0, &rec.1, &rec.2, &category, rec.3, &rec.4);
    }

    pub(super) fn live_multi_static_fp(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let (cw, ch) = self.logical_size();
        cw.to_bits().hash(&mut h);
        ch.to_bits().hash(&mut h);
        ui::ui_scale().to_bits().hash(&mut h);
        self.font_ui_level.min(ui::FONT_LEVEL_MAX).hash(&mut h);
        self.stage_full().hash(&mut h);
        crate::render::is_maximized(self.hwnd).hash(&mut h);
        self.muted.hash(&mut h);
        if let Some(t) = self.single_instance_bubble_at {
            (t.elapsed() < Duration::from_millis(SINGLE_INSTANCE_BUBBLE_MS)).hash(&mut h);
        } else {
            false.hash(&mut h);
        }
        if let Some(lm) = self.live_multi.as_ref() {
            lm.layout.hash(&mut h);
            lm.maximized.hash(&mut h);
            lm.focus.hash(&mut h);
            lm.picker_open.hash(&mut h);
            lm.picker_target.hash(&mut h);
            lm.quality_menu.hash(&mut h);
            lm.volume_menu.hash(&mut h);
            lm.volume_menu_pinned.hash(&mut h);
            lm.minimized.hash(&mut h);
            lm.search_text.hash(&mut h);
            lm.search_kw.hash(&mut h);
            lm.search_loading.hash(&mut h);
            lm.search_error.hash(&mut h);
            self.focused(ui::InputFieldId::LiveMultiSearch).hash(&mut h);
            for i in 0..4 {
                let p = &lm.panes[i];
                p.has_room().hash(&mut h);
                if !p.has_room() {
                    continue;
                }
                lm.pane_phase(i).hash(&mut h);
                p.room_id.hash(&mut h);
                p.nickname.hash(&mut h);
                p.title.hash(&mut h);
                p.avatar.hash(&mut h);
                p.online.hash(&mut h);
                p.err.hash(&mut h);
                p.muted.hash(&mut h);
                p.volume.to_bits().hash(&mut h);
                p.quality.hash(&mut h);
                p.resolving.hash(&mut h);
                p.detail_fetched.hash(&mut h);
                p.perf_on.hash(&mut h);
                for v in p.perf_vals.iter() {
                    v.hash(&mut h);
                }
                for k in p.perf_kinds.iter() {
                    k.hash(&mut h);
                }
                p.perf_present_fps.to_bits().hash(&mut h);
                p.perf_target_fps.to_bits().hash(&mut h);
                if let Some((ox, oy)) = p.perf_off {
                    true.hash(&mut h);
                    ox.to_bits().hash(&mut h);
                    oy.to_bits().hash(&mut h);
                } else {
                    false.hash(&mut h);
                }
                lm.pane_tier_index(i).hash(&mut h);
                if let Some(it) = p.item.as_ref() {
                    it.live_tiers.len().hash(&mut h);
                    for t in &it.live_tiers {
                        t.id.hash(&mut h);
                        t.name.hash(&mut h);
                    }
                }
            }
            if lm.picker_open {
                lm.picker_tab.hash(&mut h);
                lm.picker_scroll.to_bits().hash(&mut h);
                lm.picker_display.len().hash(&mut h);
                for r in lm.picker_display.iter() {
                    r.kind.hash(&mut h);
                    r.platform.hash(&mut h);
                    r.room_id.hash(&mut h);
                    r.nickname.hash(&mut h);
                    r.title.hash(&mut h);
                    r.category.hash(&mut h);
                    r.avatar.hash(&mut h);
                    r.online.hash(&mut h);
                    r.text.hash(&mut h);
                    r.live_now.hash(&mut h);
                    r.in_use_pane.hash(&mut h);
                    r.pinned.hash(&mut h);
                    r.can_pin.hash(&mut h);
                    r.can_remove.hash(&mut h);
                    r.followed.hash(&mut h);
                    r.source_tag.hash(&mut h);
                    r.offline_count.hash(&mut h);
                    r.expanded.hash(&mut h);
                    r.error.hash(&mut h);
                }
            }
            if let Some((s, t)) = lm.flash.as_ref() {
                let act = t.elapsed() < Duration::from_millis(3200);
                act.hash(&mut h);
                if act {
                    s.hash(&mut h);
                }
            }
        }
        h.finish()
    }

    pub(super) fn live_multi_wait_ms(&mut self, presented: bool) -> u64 {
        let Some(lm) = self.live_multi.as_mut() else { return 2 };
        if presented {
            lm.idle_wait_ms = 0;
            return 1;
        }
        if !lm.has_active_stream() {
            lm.idle_wait_ms = 0;
            if lm.picker_open || lm.quality_menu.is_some() || lm.volume_menu.is_some() {
                return 4;
            }
            return 50;
        }
        let next = if lm.idle_wait_ms == 0 { 2 } else { ((lm.idle_wait_ms * 3) / 2).min(6) };
        lm.idle_wait_ms = next;
        next as u64
    }

    pub(super) fn live_multi_log_diag(&mut self) {
        let Some(lm) = self.live_multi.as_mut() else { return };
        let now = Instant::now();
        let last = lm.diag_last.unwrap_or(now);
        if now.duration_since(last) < Duration::from_secs(5) {
            return;
        }
        let elapsed_ms = now.duration_since(last).as_millis().max(1) as u64;
        lm.diag_last = Some(now);
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let tk = lm.diag_ticks.max(1) as f64;
        crate::logln!(
            "[live_multi] diag_tick ticks={} rebuilds={} dirty_n={} fpmiss_n={} ui_ms={:.1} draw_ms={:.1} comp_ms={:.1} pres_ms={:.1}",
            lm.diag_ticks,
            lm.diag_rebuilds,
            lm.diag_dirty_n,
            lm.diag_fp_n,
            lm.diag_ms_ui / tk,
            lm.diag_ms_draw / tk,
            lm.diag_ms_comp / tk,
            lm.diag_ms_pres / tk
        );
        lm.diag_ticks = 0;
        lm.diag_rebuilds = 0;
        lm.diag_dirty_n = 0;
        lm.diag_fp_n = 0;
        lm.diag_ms_ui = 0.0;
        lm.diag_ms_draw = 0.0;
        lm.diag_ms_comp = 0.0;
        lm.diag_ms_pres = 0.0;
        for pi in 0..4 {
            if !lm.panes[pi].has_room() {
                continue;
            }
            let platform = lm.panes[pi].platform.clone();
            let tier_name = lm
                .pane_tier_index(pi)
                .and_then(|k| lm.panes[pi].item.as_ref().and_then(|v| v.live_tiers.get(k)).map(|t| t.name.clone()))
                .filter(|s| !s.trim().is_empty())
                .or_else(|| lm.panes[pi].item.as_ref().map(|v| v.live_quality_name.clone()))
                .unwrap_or_default();
            let tier: String = tier_name.chars().filter(|c| !c.is_whitespace()).collect();
            let tier = if tier.is_empty() { "-".to_string() } else { tier };
            let info = lm.panes[pi].pane.as_ref().map(|pane| {
                let (dec, pres, over, bytes) = pane.shared.stats();
                let meta = pane.shared.meta();
                let qd = pane.shared.queue_depth();
                let (qavg, qmax) = pane.shared.take_queue_stats();
                let gap_ms = pane.shared.take_read_gap_max_ms(now_ms);
                let derr = pane.shared.decode_errors();
                (dec, pres, over, bytes, meta, qd, qavg, qmax, gap_ms, derr)
            });
            match info {
                Some((dec, pres, over, bytes, meta, qd, qavg, qmax, gap_ms, derr)) => {
                    let (pdec, ppres, pover, pbytes) = lm.panes[pi].diag_prev;
                    let dd = dec.saturating_sub(pdec);
                    let pd = pres.saturating_sub(ppres);
                    let od = over.saturating_sub(pover);
                    let bd = bytes.saturating_sub(pbytes);
                    let derr5 = derr.saturating_sub(lm.panes[pi].diag_err_prev);
                    let kbps = (bd as f64 * 8.0 / elapsed_ms as f64).round() as u64;
                    lm.panes[pi].diag_prev = (dec, pres, over, bytes);
                    lm.panes[pi].diag_err_prev = derr;
                    crate::logln!(
                        "[live_multi] diag pane={} platform={} proto={} codec={} profile={} res={}x{} src_fps={:.2} tier={} bitrate_kbps={} dec5s={} present5s={} overwrite_drop={} decode_err={} read_gap_max_ms={:.0} queue_depth={} queue_avg={:.2} queue_max={}",
                        pi, platform, meta.proto, meta.codec, meta.profile, meta.width, meta.height, meta.fps, tier, kbps, dd, pd, od, derr5, gap_ms, qd, qavg, qmax
                    );
                    if let Some(pane) = lm.panes[pi].pane.as_ref() {
                        let aud = pane.shared.audio_pushed();
                        let da = aud.saturating_sub(lm.panes[pi].diag_audio_prev);
                        lm.panes[pi].diag_audio_prev = aud;
                        crate::logln!("[live_multi] audio pane={} pushed5s={}", pi, da);
                    }
                }
                None => {
                    lm.panes[pi].diag_prev = (0, 0, 0, 0);
                    lm.panes[pi].diag_err_prev = 0;
                    crate::logln!(
                        "[live_multi] diag pane={} platform={} proto=- codec=- profile=0 res=0x0 src_fps=0.00 tier={} bitrate_kbps=0 dec5s=0 present5s=0 overwrite_drop=0 decode_err=0 read_gap_max_ms=0 queue_depth=0 queue_avg=0.00 queue_max=0",
                        pi, platform, tier
                    );
                }
            }
        }
    }

    /// 最小化：释放所有多屏解码器并暂停队列（恢复后重新解析入队）。
    pub(super) fn live_multi_on_minimized(&mut self) {
        if let Some(lm) = self.live_multi.as_mut() {
            lm.minimized = true;
            lm.release_all();
            lm.flash = None;
        }
    }

    /// 最小化恢复：各格重新解析地址并按串行队列重新取流。
    pub(super) fn live_multi_on_restored(&mut self) {
        let mut any = false;
        if let Some(lm) = self.live_multi.as_mut() {
            if lm.minimized {
                lm.minimized = false;
                lm.quality_menu = None;
                lm.volume_menu = None;
                lm.volume_menu_pinned = false;
                lm.vol_drag = None;
                let layout = lm.layout.clamp(2, 4) as usize;
                for i in 0..layout {
                    if !lm.pane_active(i) {
                        continue; // 最大化时只恢复放大格，其余格保持暂停
                    }
                    if lm.panes[i].has_room() {
                        lm.panes[i].given_up = false;
                        lm.panes[i].fails = 0;
                        lm.panes[i].item = None;
                        lm.panes[i].err.clear();
                        lm.enqueue(i);
                        any = true;
                    }
                }
            }
        }
        if any {
            self.ui_dirty = true;
        }
    }

    /// 失败处理：风控类错误立即停队并把未开播格标为可重试；普通失败累计到上限后停止自动重试。
    pub(super) fn live_multi_pane_fail(lm: &mut LiveMulti, pi: usize, err: String, layout: usize) {
        let risk = live_multi_is_risk_err(&err);
        if risk {
            lm.halted = Some(err.clone());
            lm.queue.clear();
            for k in 0..4 {
                let p = &mut lm.panes[k];
                if p.has_room() && p.pane.is_none() {
                    p.given_up = true;
                    p.resolving = false;
                    p.resolve_rx = None;
                    if p.err.is_empty() {
                        p.err = "已暂停取流（风控保护）".into();
                    }
                }
            }
            if let Some(p) = lm.panes.get_mut(pi) {
                if err.contains("B站风控") {
                    p.err = err.clone();
                } else {
                    p.err = "已暂停取流（风控保护）".into();
                }
                p.given_up = true;
                p.resolving = false;
                p.ext_rx = None;
            }
            if err.contains("B站风控") {
                lm.flash_msg(format!("{}，已停止自动取流", err));
            } else {
                lm.flash_msg("触发风控校验，已暂停取流；稍后点击重试恢复");
            }
            crate::logln!("[live_multi] halt by risk err={}", err);
            return;
        }
        if lm.panes.get(pi).map(|p| p.is_ext()).unwrap_or(false) {
            let now = Instant::now();
            let ext_platform = lm.panes[pi].platform.clone();
            let ext_label = crate::live_ext::platform_label(&ext_platform);
            if err.contains("未开播") || err.contains("不存在") || (ext_platform != "douyu" && (err.contains("失效") || err.contains("回放"))) {
                if let Some(p) = lm.panes.get_mut(pi) {
                    p.err = err.clone();
                    p.given_up = true;
                    p.resolving = false;
                    p.ext_rx = None;
                    p.resolve_rx = None;
                    p.started = None;
                }
                crate::logln!("[live_multi] ext terminal pane={} err={}", pi, err.chars().take(100).collect::<String>());
                return;
            }
            let tier_idx = lm.pane_tier_index(pi);
            let has_alt = lm
                .panes
                .get(pi)
                .and_then(|p| p.item.as_ref())
                .and_then(|v| tier_idx.and_then(|k| v.live_tiers.get(k)))
                .map(|t| !t.alt.is_empty())
                .unwrap_or(false);
            let alt_tried = lm.panes[pi].ext_alt_tried;
            if !alt_tried && has_alt {
                let p = &mut lm.panes[pi];
                p.err = err.clone();
                p.fails = p.fails.saturating_add(1);
                p.started = None;
                p.ext_alt_tried = true;
                p.ext_use_alt = true;
                p.resolving = false;
                p.resolve_rx = None;
                p.ext_rx = None;
                if pi < layout {
                    lm.enqueue(pi);
                }
                crate::logln!("[live_multi] ext alt host pane={} err={}", pi, err.chars().take(80).collect::<String>());
                return;
            }
            let p = &mut lm.panes[pi];
            p.err = err.clone();
            p.fails = p.fails.saturating_add(1);
            p.started = None;
            p.resolving = false;
            p.resolve_rx = None;
            p.ext_rx = None;
            if let Some(cd) = p.ext_cooldown_until {
                if now < cd {
                    p.given_up = true;
                    p.err = format!("{}直播流自愈冷却中，{} 秒后可手动重试", ext_label, cd.duration_since(now).as_secs().max(1));
                    crate::logln!("[live_multi] ext cooldown pane={} err={}", pi, err.chars().take(80).collect::<String>());
                    return;
                }
            }
            if p.ext_refetch_streak >= 3 {
                p.given_up = true;
                p.ext_cooldown_until = Some(now + Duration::from_secs(300));
                p.err = format!("{}直播流连续自愈失败，已进入错误态；冷却 5 分钟后可手动重试", ext_label);
                crate::logln!("[live_multi] ext self-heal exhausted pane={} streak=3 cooldown=300s err={}", pi, err.chars().take(80).collect::<String>());
                return;
            }
            let within = p.ext_refetch_window.map(|t| now.duration_since(t) < Duration::from_secs(60)).unwrap_or(false);
            if within && p.ext_refetch_window_count >= 1 {
                p.given_up = true;
                p.err = format!("{}直播流重取过于频繁（60 秒内最多 1 次），已进入错误态，请稍后手动重试", ext_label);
                crate::logln!("[live_multi] ext refetch rate-limited pane={} err={}", pi, err.chars().take(80).collect::<String>());
                return;
            }
            if !within {
                p.ext_refetch_window = Some(now);
                p.ext_refetch_window_count = 0;
            }
            p.ext_refetch_window_count = p.ext_refetch_window_count.saturating_add(1);
            p.ext_refetch_streak = p.ext_refetch_streak.saturating_add(1);
            p.ext_need_fetch = true;
            p.item = None;
            p.ext_alt_tried = false;
            p.ext_use_alt = false;
            p.given_up = false;
            p.err.clear();
            let streak = p.ext_refetch_streak;
            if pi < layout {
                lm.enqueue(pi);
            }
            crate::logln!("[live_multi] ext refetch pane={} streak={} err={}", pi, streak, err.chars().take(80).collect::<String>());
            return;
        }
        let mut give_up = false;
        if let Some(p) = lm.panes.get_mut(pi) {
            p.err = err.clone();
            p.fails = p.fails.saturating_add(1);
            p.started = None;
            if p.fails >= 2 {
                // 下一次重新解析地址（URL 可能已过期/被拒）
                p.item = None;
            }
            if p.fails >= LIVE_MULTI_MAX_FAILS {
                p.given_up = true;
                give_up = true;
            }
        }
        crate::logln!("[live_multi] pane_fail pane={} err={}", pi, err);
        if !give_up && pi < layout {
            lm.enqueue(pi);
        }
    }

    /// 退出多屏回单屏时的兜底直播条目（仅缺完整 item 时使用；enter_live_room 会再拉一次房间详情）。
    pub(super) fn live_multi_fallback_item(room_id: &str, nickname: &str, avatar: &str, title: &str) -> VideoItem {
        let desc = if title.is_empty() {
            format!("{} 正在直播", if nickname.is_empty() { "主播" } else { nickname })
        } else {
            title.to_string()
        };
        VideoItem::from_value(&serde_json::json!({
            "aweme_id": format!("live_{}", room_id),
            "desc": desc,
            "author": nickname,
            "author_avatar": avatar,
            "live_room": true,
            "live_room_id": room_id,
        }))
        .unwrap_or_else(|| VideoItem::from_value(&serde_json::json!({"aweme_id": format!("live_{}", room_id)})).expect("video item"))
    }

    /// 直播间评论区当前滚动几何（按当前字号 / 进场屏蔽 / 侧栏宽度计算；侧栏关闭或非评论页签返回 None）。
    /// 滚轮滚动、滚动条拖拽/翻页与绘制共用同一套换行高度计算，保证边界一致。
    pub(super) fn live_chat_scroll_geom_now(&self, cw: f32, ch: f32) -> Option<ui::LiveChatScrollGeom> {
        let l = self.live_room.as_ref()?;
        if !l.panel_open || self.overlay_open(Overlay::LiveShare) {
            return None;
        }
        let hide_enter = self.live_hide_enter;
        let hide_l = self.live_hide_lottery;
        let chats = live_chats_for_ui(l, hide_enter, hide_l);
        Some(ui::with_font_scale(self.font_ui_level, || {
            ui::live_chat_scroll_geom(cw, ch, &chats, self.live_chat_font, self.live_chat_scroll, self.live_chat_follow)
        }))
    }

    /// 滚轮滚动直播间评论流：只更新平滑目标（tick_anims 统一按评论区的指数逼近收口）。
    /// 贴底跟随时以当前生效的底部偏移为起点，避免从旧值长距离滑到目标；滚到底即恢复跟随。
    pub(super) fn live_chat_wheel_scroll(&mut self, delta: f32, g: &ui::LiveChatScrollGeom) {
        let base = if self.live_chat_follow {
            self.live_chat_scroll = g.max_scroll;
            self.live_chat_scroll_target = g.max_scroll;
            g.max_scroll
        } else {
            self.live_chat_scroll_target.clamp(0.0, g.max_scroll)
        };
        let t = (base + delta).clamp(0.0, g.max_scroll);
        self.live_chat_scroll_target = t;
        if t >= g.max_scroll - 0.5 {
            self.live_chat_scroll = g.max_scroll;
            self.live_chat_scroll_target = g.max_scroll;
            self.live_chat_follow = true;
        } else {
            self.live_chat_follow = false;
        }
        self.ui_dirty = true;
        crate::logln!(
            "[live] chat scroll cur={:.1} target={:.1}/{:.1} follow={}",
            self.live_chat_scroll,
            self.live_chat_scroll_target,
            g.max_scroll,
            self.live_chat_follow
        );
    }

    /// 评论流超过保留上限丢弃最旧消息时：若用户正在上滚阅读（未贴底），减去被丢弃消息的高度，
    /// 保持视口锚定的内容不跳动；被屏蔽的进场消息不占布局高度，无需调整。
    pub(super) fn live_chat_on_pop(&mut self, cw: f32, ch: f32, old: &LiveChatLine) {
        // 旧消息被丢弃后可见聊天流下标整体前移，选字区间会错位，直接清掉选区。
        self.clear_live_selection();
        if self.live_chat_follow || (self.live_hide_enter && old.enter) || (self.live_hide_lottery && old.lottery) {
            return;
        }
        let h = ui::with_font_scale(self.font_ui_level, || {
            ui::live_chat_msg_height(cw, ch, &old.user, &old.text, self.live_chat_font)
        });
        self.live_chat_scroll = (self.live_chat_scroll - h).max(0.0);
        self.live_chat_scroll_target = (self.live_chat_scroll_target - h).max(0.0);
        self.ui_dirty = true;
    }

    pub(super) fn live_quality_text_now(&self) -> String {
        self.current
            .and_then(|i| self.videos.get(i))
            .filter(|v| v.is_live)
            .map(|v| {
                if !v.live_quality_name.is_empty() {
                    v.live_quality_name.clone()
                } else {
                    "直播原画".to_string()
                }
            })
            .unwrap_or_default()
    }

    pub(super) fn schedule_live_prefetch(&mut self, delay_ms: u64) {
        self.live_prefetch_due = Some(Instant::now() + Duration::from_millis(delay_ms));
    }

    pub(super) fn clear_live_selection(&mut self) {
        let had = self.live_sel.take().is_some() || self.live_sel_menu.take().is_some();
        self.live_sel_drag = false;
        self.live_sel_hold_at = None;
        self.live_sel_hold_origin = None;
        if had {
            self.ui_dirty = true;
        }
    }

    pub(super) fn copy_live_selection(&mut self) {
        if let Some(text) = self.live_chat_selection_text() {
            let _ = copy_text_clipboard(&text);
            let n = text.chars().count();
            self.live_sel_menu = None;
            self.ui_dirty = true;
            self.toast_msg("已复制评论内容");
            self.log_ctl(&format!("\"ev\":\"live_chat_sel_copy\",\"chars\":{}", n));
        } else {
            self.live_sel_menu = None;
            self.ui_dirty = true;
        }
    }

    pub(super) fn tick_live_rank_refresh(&mut self) {
        let viewer_due = self.live_room.as_mut().and_then(|l| {
            if (l.platform == "bilibili" || l.platform == "douyu")
                && l.viewer_next_refresh.is_some_and(|t| Instant::now() >= t)
            {
                l.viewer_next_refresh = None;
                Some((l.platform.clone(), l.room_id.clone(), l.ext_uid.clone()))
            } else {
                None
            }
        });
        if let Some((platform, room_id, uid)) = viewer_due {
            self.live_viewers.request(&platform, &room_id, &uid);
            crate::logln!("[live_viewers] request platform={} room={} reason=refresh", platform, room_id);
        }
        let target = match self.live_room.as_ref() {
            Some(l) if l.platform == "douyin" && !l.rank_pending && l.rank_next_refresh.is_some_and(|t| Instant::now() >= t) => {
                Some(("douyin".to_string(), l.room_id.clone(), l.ext_uid.clone(), l.rank_use_login))
            }
            Some(l)
                if (l.platform == "bilibili" || l.platform == "douyu")
                    && !l.rank_pending
                    && l.rank_next_refresh.is_some_and(|t| Instant::now() >= t) =>
            {
                Some((l.platform.clone(), l.room_id.clone(), l.ext_uid.clone(), false))
            }
            _ => None,
        };
        let Some((platform, room_id, uid, use_login)) = target else { return };
        if platform == "douyin" {
            self.request_douyin_rank(&room_id, "refresh", use_login);
            return;
        }
        if let Some(l) = self.live_room.as_mut() {
            l.rank_pending = true;
            l.rank_next_refresh = None;
        }
        self.live_viewers.request_ranks(&platform, &room_id, &uid);
        crate::logln!(
            "[live_ranks] request platform={} room={} reason=refresh mode=guest account_cookie=0 page_size={}",
            platform,
            room_id,
            if platform == "bilibili" { 50 } else { 0 }
        );
        self.log_ctl(&format!("\"ev\":\"live_rank_req\",\"reason\":\"refresh\",\"platform\":\"{}\"", platform));
    }

    pub(super) fn record_live_recent(&mut self, platform: &str, room_id: &str, nickname: &str, avatar: &str, title: &str, category: &str, online: u64, sec_uid: &str) {
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let platform = if platform.is_empty() { "douyin" } else { platform };
        let Some(rid) = live_recent_record_watch(
            &mut self.live_recent,
            platform,
            room_id,
            nickname,
            avatar,
            title,
            category,
            online,
            sec_uid,
            now_s,
        ) else {
            return;
        };
        self.save_live_recent();
        crate::logln!("[live_recent] record platform={} room={} total={}", platform, rid, self.live_recent.len());
    }

    /// 设置评论区滚动位置（内容顶部偏移 y0）：贴底判定带 0.5px 容差，到底即恢复跟随最新消息。
    pub(super) fn set_live_chat_scroll_y0(&mut self, y0: f32, g: &ui::LiveChatScrollGeom) {
        let ny = y0.clamp(0.0, g.max_scroll);
        self.live_chat_scroll = ny;
        self.live_chat_scroll_target = ny;
        self.live_chat_follow = ny >= g.max_scroll - 0.5;
        self.ui_dirty = true;
    }

    pub(super) fn toggle_live_hide_lottery(&mut self) {
        self.clear_live_selection();
        self.live_hide_lottery = !self.live_hide_lottery;
        self.ui_dirty = true;
        self.save_prefs();
        let on = self.live_hide_lottery;
        self.log_ctl(&format!("\"ev\":\"live_hide_lottery\",\"on\":{}", on));
    }

    pub(super) fn toggle_live_hide_enter(&mut self) {
        self.clear_live_selection();
        self.live_hide_enter = !self.live_hide_enter;
        self.ui_dirty = true;
        self.save_prefs();
        let on = self.live_hide_enter;
        self.log_ctl(&format!("\"ev\":\"live_hide_enter\",\"on\":{}", on));
    }
}
