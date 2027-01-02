use super::*;

impl Shell {
    /// 评论抽屉当前是否可见（目标打开，或收起动画尚未落到 0）。
    #[inline]
    pub(super) fn comments_vis(&self) -> bool {
        self.comments_open || self.comment_anim.value() > 0.001
    }

    /// 在当前视频评论已加载时强制重拉首页（跳过短 TTL 缓存与提前 return，不闪空白）；
    /// 合并时保留已展开的回复楼与用户已加载的楼内分页，发评成功后新评论立即出现在列表里。
    pub(super) fn reload_current_comments(&mut self, aweme_id: &str) {
        if self.comments_for.as_deref() != Some(aweme_id) || self.comments_loading {
            return;
        }
        self.comments_first_cache.retain(|(k, _, _)| k != aweme_id);
        self.comments_loading_more = false;
        self.request_comments_page(aweme_id.to_string(), 0);
    }

    pub(super) fn start_comment_hidden_page_prewarm(&mut self) -> bool {
        if self.reply_page_fetch.is_some()
            || self.login_ui.web.is_some()
            || self.login_ui.modal
            || self.guard_refresh.is_some()
            || self.follow_verify.is_some()
            || !self.hidden_page_can_reopen()
            || self.hidden_page_in_create_cooldown()
        {
            return false;
        }
        if !crate::weblogin::profile_dir(&self.opts.state_dir).exists() {
            return false;
        }
        match self.open_hidden_page() {
            Ok(()) => {
                self.hidden_page_comment_mode = true;
                self.reply_pf_prefetch_aid = None;
                self.reply_bg_warm = None;
                crate::logln!("[hidden-page] prewarmed unified hidden page for comments");
                true
            }
            Err(e) => {
                crate::logln!("[hidden-page] prewarm open deferred/failed: {}", e.chars().take(120).collect::<String>());
                false
            }
        }
    }

    /// v1.0.76：回复线程展开后若服务端还有下一页（单页 20 条），自动续拉直到全部加载完，
    /// 上限 200 条防止异常分页死循环。配合 drain_comments 的调用点，
    /// 用户点击一次「展开 N 条回复」后按钮直接走到「收起」，不会再出现同名按钮需要二次点击。
    pub(super) unsafe fn toggle_comment_replies(&mut self, idx: usize, aid: String) {
        if self.comments_for.as_deref() != Some(aid.as_str()) {
            return;
        }
        if idx >= self.comments.len() || self.comments[idx].cid.is_empty() {
            return;
        }
        let cid = self.comments[idx].cid.clone();
        // 已展开（含加载中）：点击立即收起并撤销该楼在途请求的 UI 交付，绝不出现点击无反应
        if self.comments[idx].expanded {
            if self.comment_sel.map(|s| s.idx == idx && s.reply_idx.is_some()).unwrap_or(false) {
                self.clear_comment_selection();
            }
            if let Some(c) = self.comments.get_mut(idx) {
                if c.cid == cid {
                    c.expanded = false;
                    c.reply_loading = false;
                    c.reply_error = None;
                }
            }
            if let Some(old_task) = self.reply_tasks.remove(&cid) {
                if let Some(jid) = old_task.job_id {
                    // 收起该楼：明确撤销其在飞/等待中的页内请求并清空归属，不留半截 pending/queue。
                    self.cancel_page_job(jid);
                }
            }
            self.replies_rxs.retain(|(_, _, c, _, _, _)| c != &cid);
            if self.reply_bg_warm.as_ref().map(|bg| bg.cid == cid).unwrap_or(false) {
                if let Some(bg) = self.reply_bg_warm.take() {
                    self.cancel_page_job(bg.job_id);
                }
            }
            self.reply_guard_pending.retain(|(_, _, pc, _)| pc != &cid);
            if self.reply_guard_pending.is_empty() {
                self.reply_guard_retry_at = None;
            }
            self.ui_dirty = true;
            crate::logln!("[comments] reply collapse immediate cid={}", cid);
            return;
        }

        // 收起态：立即展开；若已全部加载过则 0ms 直接呈现，否则走任务化加载（缓存命中 0ms / 预热页内 XHR / 原生快通道）
        let preview_len = self.comments[idx].replies.len() as u64;
        let total = self.comments[idx].reply_total;
        let already_all_loaded = self.comments[idx].replies_loaded && !self.comments[idx].replies_has_more
            || (preview_len >= total && total > 0 && !self.comments[idx].replies_has_more);
        if let Some(c) = self.comments.get_mut(idx) {
            c.expanded = true;
            c.reply_error = None;
            if already_all_loaded {
                c.replies_loaded = true;
                c.reply_loading = false;
            } else {
                c.reply_loading = true;
            }
        }
        self.reply_guard_stale_attempts = 0;
        self.ui_dirty = true;
        crate::logln!("[comments] reply expand start cid={} cursor={}", cid, self.comments[idx].reply_cursor);
        if !already_all_loaded {
            let cursor = self.comments[idx].reply_cursor;
            self.request_comment_replies(idx, aid, cid, cursor);
        }
    }

    /// 关闭评论图片大图预览（幂等）。
    pub(super) fn close_comment_image_view(&mut self) {
        self.close_overlay(Overlay::CommentImageView);
        if self.comment_image_view.take().is_some() {
            self.ui_dirty = true;
            self.log_ctl("\"ev\":\"comment_image_view\",\"open\":false");
        }
    }

    /// 打开评论图片大图预览（主楼 / 楼中楼）。只记录展示所需的 URL 与宽高，不写日志 URL。
    pub(super) fn open_comment_image_view(&mut self, idx: usize, reply: Option<usize>, bi: usize) {
        let img = match reply {
            Some(ri) => self.comments.get(idx).and_then(|c| c.replies.get(ri)).and_then(|r| r.images.get(bi)),
            None => self.comments.get(idx).and_then(|c| c.images.get(bi)),
        }
        .cloned();
        let Some(img) = img else { return };
        self.clear_comment_selection();
        self.comment_image_view = Some(ui::CommentImageView {
            url: img.origin.clone(),
            thumb: img.thumb.clone(),
            width: img.width,
            height: img.height,
        });
        self.push_overlay(Overlay::CommentImageView);
        self.ui_dirty = true;
        self.log_ctl("\"ev\":\"comment_image_view\",\"open\":true");
    }

    /// 评论抽屉关闭：启动 60s 销毁计时；取消抽屉专属后台预热（在飞用户回复等其自然完成；
    /// 若 60s 到达时仍有在飞请求，TTL 销毁会等其完成/被看门狗取消后再回收，归属表状态已清理干净）。
    pub(super) fn on_comment_drawer_closed(&mut self) {
        self.comments_closed_at = Some(Instant::now());
        self.reply_pf_prewarm_due = None;
        if let Some(bg) = self.reply_bg_warm.take() {
            self.cancel_page_job(bg.job_id);
            crate::logln!("[hidden-page] drawer closed: cancelled bg warm job={} cid={}", bg.job_id, bg.cid);
        }
        crate::logln!(
            "[hidden-page] comments drawer closed; reply TTL={}s starts now (comment_mode={})",
            Self::reply_pf_idle_secs(),
            self.hidden_page_comment_mode
        );
    }

    pub(super) fn comment_sel_source_text(&self, idx: usize, reply_idx: Option<usize>) -> Option<&str> {
        let c = self.comments.get(idx)?;
        match reply_idx {
            Some(ri) if c.expanded => c.replies.get(ri).map(|r| r.text.as_str()),
            Some(_) => None,
            None => Some(c.text.as_str()),
        }
    }

    pub(super) fn comment_selection_text(&self) -> Option<String> {
        let sel = self.comment_sel?;
        if self.comment_sel_source_text(sel.idx, sel.reply_idx).is_none() {
            return None;
        }
        let (a, b) = sel.range();
        if b <= a {
            return None;
        }
        let src = self.comment_sel_source_text(sel.idx, sel.reply_idx)?;
        let text: String = src.chars().skip(a).take(b - a).collect();
        if text.is_empty() { None } else { Some(text) }
    }

    pub(super) fn clear_comment_selection(&mut self) {
        let had = self.comment_sel.take().is_some() || self.comment_sel_menu.take().is_some();
        self.comment_sel_drag = false;
        self.comment_sel_hold_at = None;
        self.comment_sel_hold_origin = None;
        if had {
            self.ui_dirty = true;
        }
    }

    pub(super) fn copy_comment_selection(&mut self) {
        if let Some(text) = self.comment_selection_text() {
            let _ = copy_text_clipboard(&text);
            let n = text.chars().count();
            self.comment_sel_menu = None;
            self.ui_dirty = true;
            self.toast_msg("已复制评论内容");
            self.log_ctl(&format!("\"ev\":\"comment_sel_copy\",\"chars\":{}", n));
        } else {
            self.comment_sel_menu = None;
            self.ui_dirty = true;
        }
    }

    pub(super) fn toggle_comments_action(&mut self, via: &str) {
        self.clear_comment_selection();
        self.close_comment_image_view();
        if self.comments_open {
            // 已在评论页签时再次点评论入口 = 收起分栏；
            // 当前停留在作者主页/相关推荐页签时则切回评论页签并保持展开，不把整栏收起。
            if self.comment_tab == 0 {
                self.comments_open = false;
                self.comment_anim.set_target(0.0);
                self.reply_pf_prewarm_due = None;
                ui::set_comment_t(self.comment_anim.value());
                self.blur(ui::InputFieldId::Comment);
                self.ui_dirty = true;
                self.log_ctl(&format!("\"ev\":\"comments\",\"open\":false,\"via\":\"{}\"", via));
                return;
            }
            let aid = match self.current_video() {
                Some(v) => v.aweme_id.clone(),
                None => {
                    self.comments_open = false;
                    self.comment_anim.set_target(0.0);
                    self.reply_pf_prewarm_due = None;
                    ui::set_comment_t(self.comment_anim.value());
                    self.blur(ui::InputFieldId::Comment);
                    self.ui_dirty = true;
                    self.log_ctl(&format!("\"ev\":\"comments\",\"open\":false,\"via\":\"{}\"", via));
                    return;
                }
            };
            self.comment_tab = 0;
            self.author_collection_open = false;
            self.comments_error = None;
            self.blur(ui::InputFieldId::Comment);
            self.close_overlay(Overlay::CommentEmoji);
            self.close_overlay(Overlay::CommentMention);
            self.close_overlay(Overlay::CommentSortMenu);
            self.request_comments_for(&aid);
            self.ensure_comment_search_kw();
            self.ui_dirty = true;
            self.log_ctl(&format!("\"ev\":\"comment_tab\",\"tab\":0,\"via\":\"{}\"", via));
            return;
        }
        let aid = match self.current_video() {
            Some(v) => v.aweme_id.clone(),
            None => {
                self.log_ctl("\"ev\":\"comments\",\"open\":false,\"reason\":\"no_video\"");
                return;
            }
        };
        // Comments are fetched lazily (M9 cost win). Availability is therefore per video and
        // must never gate opening the panel, otherwise a single failed fetch would disable the
        // panel for the whole session.
        self.comments_available = true;
        self.comments_error = None;
        self.comments_open = true;
        self.comment_anim.set_target(1.0);
        ui::set_comment_t(self.comment_anim.value());
        self.side_panel = ui::PANEL_NONE;
        self.blur(ui::InputFieldId::Comment);
        self.comment_tab = 0;
        self.close_overlay(Overlay::CommentEmoji);
        self.close_overlay(Overlay::CommentSortMenu);
        self.request_comments_for(&aid);
        self.ensure_author_works_for_current();
        self.ensure_comment_search_kw();
        self.ui_dirty = true;
        self.log_ctl(&format!("\"ev\":\"comments\",\"open\":true,\"via\":\"{}\"", via));
    }

    fn apply_comment_sort(&mut self) {
        sort_comments_in_place(&mut self.comments, self.comment_sort);
    }

    pub(super) fn set_comment_sort(&mut self, sort: u8) {
        let sort = sort.min(COMMENT_SORT_MAX);
        self.comment_sort = sort;
        self.apply_comment_sort();
        self.comments_scroll = 0.0;
        self.comments_scroll_target = 0.0;
        self.clear_comment_selection();
        self.ui_dirty = true;
        self.log_ctl(&format!("\"ev\":\"comment_sort\",\"value\":{},\"sort_mode\":\"{}\"", sort, comment_sort_mode_name(sort)));
    }

    pub(super) fn ensure_comment_search_kw(&mut self) {
        let Some(aweme_id) = self.comments_for.clone() else { return };
        if self.comment_kw_for.as_deref() == Some(aweme_id.as_str()) {
            return;
        }
        let Some(v) = self.current_video() else { return };
        let raw = v.desc.lines().next().unwrap_or("").trim().to_string();
        let base: String = raw.chars().filter(|c| *c != '#' && *c != '\n').take(14).collect::<String>().trim().to_string();
        if base.is_empty() {
            return;
        }
        self.comment_kw_for = Some(aweme_id.clone());
        self.comment_search_kw = base.clone();
        let (tx, rx) = mpsc::channel();
        if self.cmt_tx.send(FeedCmd::FetchSuggest { keyword: base, reply: tx }).is_ok() {
            self.comment_kw_rx = Some((aweme_id, rx));
        }
        self.ui_dirty = true;
    }

    pub(super) fn do_comment_like(&mut self, idx: usize) {
        let Some(cid) = self.comments.get(idx).map(|c| c.cid.clone()) else { return };
        self.do_comment_like_cid(idx, cid, 1);
    }

    pub(super) fn do_comment_like_sub(&mut self, parent_idx: usize, sub_idx: usize) {
        let Some(cid) = self.comments.get(parent_idx).and_then(|c| c.replies.get(sub_idx)).map(|r| r.cid.clone()) else { return };
        if cid.is_empty() {
            return;
        }
        self.do_comment_like_cid(parent_idx, cid, 3);
    }

    /// 按 cid 精确定位主楼或楼内子评论做乐观更新与回执/回滚；level=1 主楼赞、level=3 回复赞（官方契约）。
    fn do_comment_like_cid(&mut self, hint_idx: usize, cid: String, level: u32) {
        if !self.login_ui.logged_in || self.login_ui.expired {
            self.open_login_modal();
            return;
        }
        let Some(aid) = self.comments_for.clone() else { return };
        if cid.is_empty() {
            return;
        }
        let mut target_on = false;
        let found = self.with_comment_mut_by_cid(hint_idx, &cid, |c| {
            target_on = !c.liked;
            if target_on {
                c.disliked = false;
            }
            c.liked = target_on;
            c.digg = if target_on {
                c.digg.saturating_add(1)
            } else {
                c.digg.saturating_sub(1)
            };
        });
        if !found {
            return;
        }
        self.log_ctl(&format!(
            "comment_digg click cid={} level={} liked={} (optimistic)",
            cid, level, target_on
        ));
        self.dispatch_action(
            WriteAction::CommentDigg { aweme_id: aid, cid: cid.clone(), level, on: target_on },
            ActionCtx::CommentDigg { idx: hint_idx, cid, on: target_on },
        );
    }

    /// D14：评论点踩（心碎图标）。与点赞互斥：已点赞的评论被点踩时先乐观取消点赞并同步取消点赞写接口；
    /// 点踩本身官方写接口未验证，仅本地乐观状态 + 日志事件，不派发未确认的写请求。
    pub(super) fn do_comment_dislike(&mut self, idx: usize) {
        if !self.login_ui.logged_in || self.login_ui.expired {
            self.open_login_modal();
            return;
        }
        let Some(aid) = self.comments_for.clone() else { return };
        let (was_liked, new_on, cid) = match self.comments.get(idx) {
            Some(c) => (c.liked, !c.disliked, c.cid.clone()),
            None => return,
        };
        if was_liked && new_on {
            if let Some(c) = self.comments.get_mut(idx) {
                c.liked = false;
                c.digg = c.digg.saturating_sub(1);
            }
            self.log_ctl(&format!("\"ev\":\"comment_digg\",\"idx\":{},\"on\":false", idx));
            self.dispatch_action(
                WriteAction::CommentDigg { aweme_id: aid.clone(), cid: cid.clone(), level: 1, on: false },
                ActionCtx::CommentDigg { idx, cid: cid.clone(), on: false },
            );
        }
        if let Some(c) = self.comments.get_mut(idx) {
            c.disliked = new_on;
        }
        // v1.0.72 U05：点踩走官方 `/aweme/v1/web/comment/digg` 同一接口，digg_type=3（踩）/4（取消踩）。
        self.dispatch_action(
            WriteAction::CommentDislike { aweme_id: aid, cid: cid.clone(), level: 1, on: new_on },
            ActionCtx::CommentDislike { idx, cid, on: new_on },
        );
        self.ui_dirty = true;
        self.log_ctl(&format!("\"ev\":\"comment_dislike\",\"idx\":{},\"on\":{}", idx, new_on));
    }

    /// 在 comments 主楼或某主楼的 replies 中按 cid 找到对应评论并执行修改；找不到返回 false。
    fn with_comment_mut_by_cid(&mut self, hint_idx: usize, cid: &str, f: impl FnOnce(&mut crate::ui::CommentUi)) -> bool {
        if cid.is_empty() {
            return false;
        }
        let mut found_idx: Option<(Option<usize>, usize)> = None;
        if hint_idx < self.comments.len() && self.comments[hint_idx].cid == cid {
            found_idx = Some((None, hint_idx));
        } else if hint_idx < self.comments.len() {
            if let Some(si) = self.comments[hint_idx].replies.iter().position(|r| r.cid == cid) {
                found_idx = Some((Some(hint_idx), si));
            }
        }
        if found_idx.is_none() {
            for (pi, c) in self.comments.iter().enumerate() {
                if c.cid == cid {
                    found_idx = Some((None, pi));
                    break;
                }
                if let Some(si) = c.replies.iter().position(|r| r.cid == cid) {
                    found_idx = Some((Some(pi), si));
                    break;
                }
            }
        }
        let Some((parent, inner)) = found_idx else { return false };
        if let Some(pi) = parent {
            if let Some(r) = self.comments.get_mut(pi).and_then(|c| c.replies.get_mut(inner)) {
                f(r);
            } else {
                return false;
            }
        } else if let Some(c) = self.comments.get_mut(inner) {
            f(c);
        } else {
            return false;
        }
        self.ui_dirty = true;
        true
    }

    pub(super) fn set_comment_liked_ui(&mut self, idx: usize, cid: &str, on: bool) {
        self.with_comment_mut_by_cid(idx, cid, |c| {
            crate::write_queue::apply_comment_like_state(&mut c.liked, &mut c.digg, on);
            if on {
                c.disliked = false;
            }
        });
    }

    pub(super) fn set_comment_disliked_ui(&mut self, idx: usize, cid: &str, on: bool) {
        self.with_comment_mut_by_cid(idx, cid, |c| {
            c.disliked = on;
        });
    }

    pub(super) fn focus_comment_input(&mut self, reply_cid: String, reply_to: String) {
        if !self.login_ui.logged_in {
            self.open_login_modal();
            return;
        }
        if self.focused(ui::InputFieldId::Search) {
            self.blur(ui::InputFieldId::Search);
            self.clear_suggest();
        }
        self.comments_open = true;
        self.set_focus(ui::InputFieldId::Comment);
        self.comment_reply_cid = reply_cid;
        self.comment_reply_sub_cid.clear();
        self.comment_reply_to = reply_to;
        if let Some(v) = self.current_video() {
            let aid = v.aweme_id.clone();
            self.request_comments_for(&aid);
        }
        self.ensure_author_works_for_current();
        self.ui_dirty = true;
    }

    /// 点击某条子回复下的「回复」：输入框占位显示「回复 @子楼作者」，发布时携带 reply_id=主楼cid 与 reply_to_reply_id=该子回复cid。
    pub(super) fn focus_comment_sub_reply(&mut self, root_cid: String, sub_cid: String, reply_to: String) {
        self.focus_comment_input(root_cid, reply_to);
        self.comment_reply_sub_cid = sub_cid;
        self.ui_dirty = true;
    }

    pub(super) fn submit_comment(&mut self) {
        if !self.login_ui.logged_in {
            self.open_login_modal();
            return;
        }
        let Some(v) = self.current_video() else { return };
        let raw = self.comment_input.clone();
        let text = raw.trim().to_string();
        if text.is_empty() {
            self.toast_msg("请输入评论内容");
            return;
        }
        let reply_id = if self.comment_reply_cid.is_empty() { String::new() } else { self.comment_reply_cid.clone() };
        let reply_to_reply_id = if self.comment_reply_sub_cid.is_empty() || self.comment_reply_sub_cid == reply_id { String::new() } else { self.comment_reply_sub_cid.clone() };
        // v1.0.72 U04：把选中的 @ 好友编码为官方 text_extra（字段形状取自线上真实评论）。
        let lead = raw.chars().take_while(|c| c.is_whitespace()).count();
        let raw_len = raw.chars().count();
        let mut extra: Vec<Value> = Vec::new();
        for m in &self.comment_mentions {
            if m.start < lead || m.end > raw_len || m.end <= m.start {
                continue;
            }
            let seg: String = raw.chars().skip(m.start - lead).take(m.end - m.start).collect();
            if seg != format!("@{}", m.nickname) || m.uid.is_empty() {
                continue;
            }
            extra.push(serde_json::json!({
                "end": m.end - lead,
                "hashtag_id": "",
                "hashtag_name": "",
                "sec_uid": m.sec_uid,
                "start": m.start - lead,
                "type": 0,
                "user_id": m.uid,
            }));
        }
        let text_extra = if extra.is_empty() { "[]".to_string() } else { Value::Array(extra).to_string() };
        self.dispatch_action(
            WriteAction::Comment { aweme_id: v.aweme_id.clone(), text, reply_id, reply_to_reply_id, text_extra },
            ActionCtx::Comment { aweme_id: v.aweme_id },
        );
        self.blur(ui::InputFieldId::Comment);
        self.close_overlay(Overlay::CommentMention);
        self.toast_msg("正在发布评论…");
        self.log_ctl(&format!("\"ev\":\"comment_submit\",\"mentions\":{}", self.comment_mentions.len()));
    }

    pub(super) fn maybe_prefetch_more_comments(&mut self, view_h: f32, max_scroll: f32) {
        if !self.comments_open || self.comment_tab != 0 {
            return;
        }
        if !comment_more_prefetch_gate(
            self.comments_has_more,
            self.comments_loading,
            self.comments_loading_more,
            self.comments_rx.is_some(),
            self.comments_error.is_some(),
            self.comments.len(),
            self.comments_cursor,
        ) {
            return;
        }
        let target = self.comments_scroll_target.clamp(0.0, max_scroll);
        if comment_prefetch_due(target, max_scroll, view_h) {
            let remaining = max_scroll - target;
            crate::logln!(
                "[comments] prefetch trigger remaining={:.1} view_h={:.1} scroll={:.1} target={:.1} max_scroll={:.1} cursor={}",
                remaining, view_h, self.comments_scroll, target, max_scroll, self.comments_cursor
            );
            self.request_more_comments();
        }
    }

    pub(super) fn handle_native_reply_result(&mut self, idx: usize, aid: String, cid: String, req_cursor: u64, _was_guard_retry: bool, r: Result<CommentsPage, String>) {
        if self.comments_for.as_deref() != Some(aid.as_str()) {
            crate::logln!("[comments] stale native reply dropped cid={}", cid);
            return;
        }
        match r {
            Ok(page) => self.on_reply_task_ok(&cid, req_cursor, page, ReplyStage::Native),
            Err(e) => self.on_reply_task_failure(&cid, req_cursor, ReplyStage::Native, e),
        }
        let _ = idx;
    }

    /// v1.0.72 U04：评论输入变化后剔除已失效的 mention（区间文本不再等于 `@昵称`）。
    pub(super) fn prune_mentions(&mut self) {
        if self.comment_mentions.is_empty() {
            return;
        }
        let chars: Vec<char> = self.comment_input.chars().collect();
        self.comment_mentions.retain(|m| {
            if m.end > chars.len() || m.end <= m.start {
                return false;
            }
            let seg: String = chars[m.start..m.end].iter().collect();
            seg == format!("@{}", m.nickname)
        });
    }
}
