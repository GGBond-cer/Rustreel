use super::*;

impl Shell {
    pub(super) fn follow_err_non_retryable(err: &str) -> bool {
        is_session_expired_err(err)
            || err.contains("请先登录")
            || err.contains("status_code=5")
            || err.contains("参数")
            || err.contains("身份验证已取消")
            || err.contains("身份验证超时")
            || err.contains("身份验证未完成")
            || err.contains("需要安全验证")
            || err.contains("风控或身份验证")
    }

    pub(super) fn follow_live_region_at(&self, mx: f32, my: f32) -> bool {
        let layout = self.nav_layout_now();
        if layout == ui::NavLayout::Hidden {
            return false;
        }
        let (cw, ch) = self.logical_size();
        let count = self.follow_live.len().max(1);
        let page = self.browse_page_visible();
        let compact = matches!(layout, ui::NavLayout::Main { ox } if ox.abs() < 0.001) && ui::nav_compact_for_page(cw, page);
        let r = ui::follow_live_panel_rect_compact(cw, ch, count, layout, compact);
        let in_panel = mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3;
        let Some(nav) = ui::nav_item_rect_in_cw_compact(layout, cw, 3, compact) else { return in_panel };
        let in_bridge = mx >= nav.0 + nav.2 - 2.0 && mx < r.0 && my >= nav.1 && my <= nav.1 + nav.3;
        in_panel || in_bridge
    }

    pub(super) fn follow_live_hover_open(&self) -> bool {
        if self.scroll_drag.map(|d| d.id) == Some(ui::ScrollBarId::FollowLive) {
            return true;
        }
        // D19：关注页 / 直播间为整页接管形态，不弹「关注直播」浮层。
        if self.follow_page.open || self.live_room.is_some() {
            return false;
        }
        // 左导航不可见的页面（搜索页抽屉关闭 / 沉浸详情页抽屉关闭 / 全屏…）一律不弹「关注直播」浮层。
        if self.nav_layout_now() == ui::NavLayout::Hidden {
            return false;
        }
        if self.nav_hover == Some(3) {
            return true;
        }
        // 1.0.15: 只有从「关注」悬停进入（latch）后才允许在浮层/桥接区保持展开；
        // 鼠标从未悬停「关注」而只是划过浮层所在矩形时不再误展开。
        if !self.follow_live_latched {
            return false;
        }
        let Some((mx, my)) = self.mouse else { return false };
        self.follow_live_region_at(mx, my)
    }

    pub(super) fn follow_live_preview_active(&self) -> bool {
        self.follow_page.open
            && self.live_room.is_none()
            && self.current.and_then(|i| self.videos.get(i)).map(|v| v.is_live).unwrap_or(false)
    }

    /// P1-2：直播预览精简控制条「重播/刷新」——重新打开当前直播流。
    pub(super) unsafe fn follow_live_preview_refresh(&mut self) {
        if !self.follow_live_preview_active() {
            return;
        }
        let Some(cur) = self.current else { return };
        self.follow_page.transition_t = Some(Instant::now());
        self.begin_switch(cur, "follow_live_refresh");
        self.paused = false;
        if let Some(a) = &self.audio {
            a.set_paused(false);
        }
        self.ui_dirty = true;
        self.log_ctl("\"ev\":\"follow_live_refresh\"");
    }

    /// 关注页「正在直播」过滤后的原始下标（self.follow_live / follow_live_items 同序）。
    pub(super) fn follow_page_live_indices(&self) -> Vec<usize> {
        let q = self.follow_page.query.trim().to_lowercase();
        self.follow_live
            .iter()
            .enumerate()
            .filter(|(_, l)| q.is_empty() || l.nickname.to_lowercase().contains(&q))
            .map(|(i, _)| i)
            .collect()
    }

    /// 关注页「我的关注」过滤 + 排序后的原始下标（self.follow_page.users）。
    pub(super) fn follow_page_user_indices(&self) -> Vec<usize> {
        let q = self.follow_page.query.trim().to_lowercase();
        let mut v: Vec<usize> = self
            .follow_page
            .users
            .iter()
            .enumerate()
            .filter(|(_, u)| q.is_empty() || u.nickname.to_lowercase().contains(&q))
            .map(|(i, _)| i)
            .collect();
        if self.follow_page.live_first {
            v.sort_by_key(|&i| !self.follow_page.users[i].live);
        }
        v
    }

    /// 关注页内容区卡片对应的 self.videos 下标（按作者/文案过滤）。
    /// P1-2：普通作品与直播预览卡交错排列（每 2 条作品后插 1 条直播预览，末尾补齐）。
    pub(super) fn follow_page_card_positions(&self) -> Vec<usize> {
        let q = self.follow_page.query.trim().to_lowercase();
        let normal: Vec<usize> = self
            .videos
            .iter()
            .enumerate()
            .filter(|(_, v)| {
                !v.is_live
                    && (q.is_empty()
                        || v.author.to_lowercase().contains(&q)
                        || v.desc.to_lowercase().contains(&q))
            })
            .map(|(i, _)| i)
            .collect();
        let lives: Vec<usize> = self
            .videos
            .iter()
            .enumerate()
            .filter(|(_, v)| {
                v.is_live
                    && !v.live_room_id.is_empty()
                    && (q.is_empty()
                        || v.author.to_lowercase().contains(&q)
                        || v.desc.to_lowercase().contains(&q))
            })
            .map(|(i, _)| i)
            .collect();
        if lives.is_empty() {
            return normal;
        }
        let mut out = Vec::with_capacity(normal.len() + lives.len());
        let mut li = 0usize;
        for (k, &p) in normal.iter().enumerate() {
            out.push(p);
            if (k + 1) % 2 == 0 && li < lives.len() {
                out.push(lives[li]);
                li += 1;
            }
        }
        while li < lives.len() {
            out.push(lives[li]);
            li += 1;
        }
        out
    }

    pub(super) fn follow_page_active(&self) -> bool {
        self.follow_page.open && self.current.and_then(|i| self.videos.get(i)).is_some()
    }

    /// 关注页切条：在当前关注流卡片（按作者/文案过滤后的顺序）中前后切换；到末尾自动请求下一页。
    pub(super) unsafe fn follow_switch_card(&mut self, dir: i32) {
        if !self.follow_page.open {
            return;
        }
        let cards = self.follow_page_card_positions();
        if cards.is_empty() {
            if dir > 0 {
                self.request_feed_more(false);
                self.follow_page.pending_next = true;
            }
            return;
        }
        let cur_pos = self.current.and_then(|c| cards.iter().position(|&i| i == c));
        let target_pos = match (cur_pos, dir >= 0) {
            (None, true) => 0,
            (None, false) => 0,
            (Some(p), true) => {
                if p + 1 >= cards.len() {
                    if self.follow_page.has_more || self.follow_page.loading_more {
                        self.request_feed_more(false);
                        self.follow_page.pending_next = true;
                        self.toast_msg("正在加载更多关注动态…");
                    } else {
                        self.toast_msg("已经看完了关注流最新内容");
                    }
                    return;
                }
                p + 1
            }
            (Some(p), false) => {
                if p == 0 {
                    self.toast_msg("已经是第一条");
                    return;
                }
                p - 1
            }
        };
        let Some(&idx) = cards.get(target_pos) else { return };
        self.follow_page.pending_next = false;
        self.follow_page.transition_t = Some(Instant::now());
        if self.current == Some(idx) {
            self.paused = false;
            if let Some(a) = &self.audio {
                a.set_paused(false);
            }
            self.ui_dirty = true;
            return;
        }
        self.begin_switch(idx, "follow_switch");
        if let Some(a) = &self.audio {
            a.set_paused(false);
        }
        self.paused = false;
        self.ui_dirty = true;
        self.log_ctl(&format!("\"ev\":\"follow_switch\",\"dir\":{},\"idx\":{}", dir, idx));
    }

    pub(super) unsafe fn follow_seek_by(&mut self, delta_s: f64) {
        if !self.follow_page_active() {
            return;
        }
        let dur = self.duration_s();
        if dur <= 0.5 {
            return;
        }
        let target = (self.display_pos_s() + delta_s).clamp(0.0, (dur - 0.3).max(0.0));
        self.do_seek(target);
        self.ui_dirty = true;
    }

    pub(super) fn follow_toggle_theater(&mut self) {
        self.follow_page.theater = !self.follow_page.theater;
        self.ui_dirty = true;
        self.log_ctl(&format!("\"ev\":\"follow_theater\",\"on\":{}", self.follow_page.theater));
    }

    /// 关注页底部“清晰度”按钮：按 智能→HEVC1080→H264 1080→720→576 循环切换。
    pub(super) unsafe fn follow_cycle_quality(&mut self) {
        let cur = match self.quality_pref.as_deref() {
            Some("hevc1080") => 1,
            Some("h264_1080") => 2,
            Some("720") => 3,
            Some("576") => 4,
            _ => 0,
        };
        let next = (cur + 1) % 5;
        self.switch_quality_option(next);
        self.ui_dirty = true;
    }
}
