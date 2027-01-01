use super::*;

impl Shell {
    pub(super) unsafe fn drain_danmaku(&mut self) {
        let res = match &self.danmaku_rx {
            Some(rx) => match rx.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("danmaku worker disconnected".into())),
            },
            None => None,
        };
        if let Some(r) = res {
            self.danmaku_rx = None;
            match r {
                Ok(items) => {
                    self.danmaku_error = None;
                    // v1.0.71：成功结果（含空列表=无弹幕）入会话缓存，切回免重抓；失败不缓存。
                    if let Some(id) = self.danmaku_for.clone() {
                        danmaku_cache_store(&mut self.danmaku_cache, id, items.clone());
                    }
                    self.danmaku_items = items;
                    crate::logln!("[danmaku] ready aweme_id={} n={}", self.danmaku_for.clone().unwrap_or_default(), self.danmaku_items.len());
                }
                Err(e) => {
                    let trunc: String = e.chars().take(140).collect();
                    crate::logln!("[danmaku] unavailable aweme_id={} err={}", self.danmaku_for.clone().unwrap_or_default(), trunc);
                    self.danmaku_error = Some(e);
                }
            }
            self.ui_dirty = true;
        }
    }

    /// 弹幕设置浮层的几何锚点：复用 UiModel 同一套 quality/speed 文案，保证命中与绘制一致。
    fn dm_menu_anchor(&self, cw: f32, ch: f32) -> (f32, f32, f32, f32) {
        if self.live_room.is_some() && !self.mini {
            let p_open = self.live_room.as_ref().map(|l| l.panel_open).unwrap_or(false);
            let qtxt = self.live_quality_text_now();
            return ui::with_font_scale(self.font_ui_level, || ui::live_dm_menu_rect(cw, ch, &qtxt, p_open));
        }
        let quality = if self.current.is_some() { smart_button_label(self.quality_pref.as_deref()) } else { String::new() };
        let speed = fmt_speed(self.play_speed);
        ui::dm_menu_rect(cw, ch, self.stage_full(), self.comments_vis(), &quality, &speed)
    }

    /// 根据鼠标 x 更新弹幕设置某个滑块的值（拖动中实时调用；不落盘，松手时统一保存）。
    pub(super) fn dm_slider_apply(&mut self, cw: f32, ch: f32, i: usize, mx: f32) {
        let (px, _, _, _) = self.dm_menu_anchor(cw, ch);
        let f = ui::dm_slider_fraction(px, mx);
        match i {
            0 => self.danmaku_rows = ui::dm_rows_from_fraction(f),
            1 => self.danmaku_size = ui::dm_level_from_fraction(f),
            2 => self.danmaku_opacity = ui::dm_opacity_from_fraction(f),
            3 => self.danmaku_speed = ui::dm_level_from_fraction(f),
            _ => return,
        }
        self.ui_dirty = true;
    }

    /// 弹幕设置「恢复默认设置」：2 行 / 字号适中 / 不透明度 100 / 速度适中。
    pub(super) fn dm_reset_action(&mut self) {
        self.danmaku_rows = ui::DM_ROWS_DEFAULT;
        self.danmaku_size = ui::DM_LEVEL_DEFAULT;
        self.danmaku_opacity = ui::DM_OPACITY_DEFAULT;
        self.danmaku_speed = ui::DM_LEVEL_DEFAULT;
        self.ui_dirty = true;
        self.save_prefs();
        self.log_ctl("\"ev\":\"danmaku_reset\"");
    }

    pub(super) fn dm_setting_log(&mut self, i: usize) {
        self.log_ctl(&format!(
            "\"ev\":\"danmaku_setting\",\"item\":{},\"rows\":{},\"size\":{},\"opacity\":{:.2},\"speed\":{}",
            i, self.danmaku_rows, self.danmaku_size, self.danmaku_opacity, self.danmaku_speed
        ));
    }

    /// v1.0.85 U10：视频弹幕真实发送（`POST /aweme/v1/web/danmaku/post_v2/`）。
    /// 成功回执后才上屏并清空输入；失败原样 toast + 日志（输入保留），不再出现「仅本机显示」。
    pub(super) unsafe fn submit_danmaku(&mut self) {
        if !self.login_ui.logged_in || self.login_ui.expired {
            self.blur(ui::InputFieldId::Danmaku);
            self.open_login_modal();
            return;
        }
        let text = self.dm_input.trim().to_string();
        if text.is_empty() {
            self.toast_msg("请输入弹幕内容");
            return;
        }
        if self.pending_actions.iter().any(|p| matches!(p.ctx, ActionCtx::Danmaku { .. })) {
            self.toast_msg("上一条弹幕发送中，请稍候");
            return;
        }
        let Some(v) = self.current_video() else { return };
        if v.aweme_id.is_empty() {
            return;
        }
        let dur_ms = (self.duration_s() * 1000.0) as u64;
        let mut t_ms = (self.last_presented_pts_us.unwrap_or(0).max(0) as u64) / 1000;
        if dur_ms > 0 && t_ms >= dur_ms.saturating_sub(200) {
            t_ms = 0;
        }
        let uid = self.login_ui.user_uid.clone();
        self.dispatch_action(
            WriteAction::DanmakuSend { aweme_id: v.aweme_id.clone(), uid, offset_ms: t_ms, text: text.clone() },
            ActionCtx::Danmaku { aweme_id: v.aweme_id.clone(), t_ms, text: text.clone() },
        );
        self.toast_msg("正在发送弹幕…");
        self.log_ctl(&format!("\"ev\":\"danmaku_send_req\",\"t_ms\":{},\"n\":{}", t_ms, text.chars().count()));
    }

    pub(super) fn toggle_danmaku(&mut self) {
        self.danmaku_on = !self.danmaku_on;
        if !self.danmaku_on {
            if let Some(l) = self.live_room.as_ref() {
                let s = l.live_dm.borrow().stats();
                l.live_dm.borrow_mut().clear();
                if s.pushed > 0 || s.on_screen > 0 {
                    crate::logln!(
                        "[live-dm] cleared reason=toggle_off pushed={} admitted={} dropped_full={} dropped_cap={} max_on_screen={}",
                        s.pushed,
                        s.admitted,
                        s.dropped_full,
                        s.dropped_cap,
                        s.max_on_screen
                    );
                }
            }
            if self.live_room.is_some() && self.overlay_open(Overlay::DmMenu) {
                self.close_overlay(Overlay::DmMenu);
                self.log_ctl("\"ev\":\"danmaku_menu\",\"open\":false,\"via\":\"toggle_off\"");
            }
        }
        self.ui_dirty = true;
        self.save_prefs();
        self.log_ctl(&format!("\"ev\":\"danmaku\",\"on\":{}", self.danmaku_on));
    }

    /// 弹幕线程启动：先向 feed worker 要共享 ttwid（共享 cookie 续期），拿到后起 live-danmaku 线程。
    pub(super) fn start_live_danmaku(&mut self, room_id: String) {
        if room_id.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        if self.cmd_tx.send(FeedCmd::GetTtwid { reply: tx }).is_ok() {
            if let Some(l) = self.live_room.as_mut() {
                l.ttwid_rx = Some(rx);
            }
        } else {
            let (etx, erx) = mpsc::channel();
            let stop = self.live_room.as_ref().map(|l| l.stop.clone());
            if let Some(l) = self.live_room.as_mut() {
                l.events_rx = Some(erx);
            }
            if let Some(stop) = stop {
                spawn_danmaku_worker(room_id, String::new(), etx, stop);
            }
        }
    }
}
