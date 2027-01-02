use super::*;

impl Shell {
pub(super) fn request_feed_more(&mut self, force: bool) -> bool {
        if self.panel_video_detail_active() {
            return false;
        }
        if matches!(self.feed_source, feed::FeedSource::Search(_, _)) {
            self.request_search_page(force);
            return self.fetching;
        }
        if matches!(self.feed_source, feed::FeedSource::Picks(_)) {
            return self.request_picks_page(force);
        }
        if matches!(self.feed_source, feed::FeedSource::Live) {
            return self.request_live_page(force);
        }
        let cooldown_active = self.fetch_cooldown.map(|t| Instant::now() < t).unwrap_or(false);
        let is_picks = matches!(self.feed_source, feed::FeedSource::Picks(_));
        let gate = feed_more_gate_decision(force, self.fetching, self.feed_has_more, is_picks, cooldown_active);
        if gate == FeedMoreGate::AlreadyInFlight {
            self.log_feed_inflight_throttled(force);
        }
        if let Some(ret) = feed_more_gate_accept(gate) {
            return ret;
        }
        self.fetching = true;
        self.fetch_cooldown = None;
        try_send_feed_more_cmd(&self.cmd_tx, &mut self.fetching)
    }

    fn request_picks_page(&mut self, force: bool) -> bool {
        let tag = match &self.feed_source {
            feed::FeedSource::Picks(t) => *t,
            _ => return false,
        };
        let cooldown_active = self.fetch_cooldown.map(|t| Instant::now() < t).unwrap_or(false);
        let gate = feed_more_gate_decision(force, self.fetching, self.feed_has_more, true, cooldown_active);
        if gate == FeedMoreGate::AlreadyInFlight {
            self.log_feed_inflight_throttled(force);
        }
        if let Some(ret) = feed_more_gate_accept(gate) {
            return ret;
        }
        let idx = picks_request_index(self.picks_need_head_refresh, self.picks_next_idx);
        let gen = self.feed_gen;
        if idx == 1 {
            if matches!(self.picks_prefetch_rx.as_ref(), Some((t, _, _)) if *t == tag) {
                if let Some((_t, started, rx)) = self.picks_prefetch_rx.take() {
                    self.fetching = true;
                    self.fetch_cooldown = None;
                    self.picks_refreshing_bg = !self.videos.is_empty();
                    self.picks_page_rx = Some((gen, tag, 1, started, rx));
                    self.log_feed("picks attach in-flight prefetch");
                    self.ui_dirty = true;
                    return true;
                }
            }
        }
        match self.dispatch_picks_fetch(tag, idx) {
            Some(rx) => {
                self.fetching = true;
                self.fetch_cooldown = None;
                self.picks_refreshing_bg = !self.videos.is_empty() && (idx == 1 || force);
                self.picks_page_rx = Some((gen, tag, idx, Instant::now(), rx));
                crate::logln!("[picks] dispatch tag={} idx={} gen={} cached={}", tag, idx, gen, self.videos.len());
                self.ui_dirty = true;
                true
            }
            None => {
                self.fetching = false;
                self.feed_error = Some("精选加载失败，请重试".into());
                self.ui_dirty = true;
                false
            }
        }
    }

    fn request_live_page(&mut self, force: bool) -> bool {
        let cooldown_active = self.fetch_cooldown.map(|t| Instant::now() < t).unwrap_or(false);
        let gate = feed_more_gate_decision(force, self.fetching, self.feed_has_more, true, cooldown_active);
        if gate == FeedMoreGate::AlreadyInFlight {
            self.log_feed_inflight_throttled(force);
        }
        if let Some(ret) = feed_more_gate_accept(gate) {
            return ret;
        }
        let cursor = if force {
            let fresh = !self.videos.is_empty() && self.live_seed_age_s.map(|a| a <= LIVE_SWITCH_FRESH_S).unwrap_or(false);
            if fresh {
                self.live_refreshing_bg = false;
                self.ui_dirty = true;
                return false;
            }
            0
        } else {
            let c = self.live_next_cursor;
            if c <= 0 {
                self.feed_has_more = false;
                return false;
            }
            c
        };
        if cursor == 0 {
            if let Some((started, rx)) = self.live_prefetch_rx.take() {
                let gen = self.feed_gen;
                self.fetching = true;
                self.fetch_cooldown = None;
                self.live_refreshing_bg = !self.videos.is_empty();
                self.live_page_rx = Some((gen, 0, started, rx));
                crate::logln!("[live] attach in-flight prefetch gen={} cached={}", gen, self.videos.len());
                self.ui_dirty = true;
                return true;
            }
        }
        match self.dispatch_live_fetch(cursor) {
            Some(rx) => {
                let gen = self.feed_gen;
                self.fetching = true;
                self.fetch_cooldown = None;
                self.live_refreshing_bg = !self.videos.is_empty() && cursor == 0;
                self.live_page_rx = Some((gen, cursor, Instant::now(), rx));
                crate::logln!("[live] dispatch cursor={} gen={} cached={}", cursor, gen, self.videos.len());
                self.ui_dirty = true;
                true
            }
            None => {
                self.fetching = false;
                self.live_refreshing_bg = false;
                if self.videos.is_empty() {
                    self.feed_error = Some("直播加载失败，请重试".into());
                }
                self.ui_dirty = true;
                false
            }
        }
    }

    /// 搜索分页请求（首页/加载更多统一入口）：走独立 search-feed-worker，带代次 gen 防跨词串数据。
    /// 首页优先消费输入期预取缓存或挂载在途预取接收端，命中缓存时零等待当帧出结果。
    pub(super) fn request_search_page(&mut self, force: bool) {
        if self.fetching && !force {
            return;
        }
        if !force {
            if !self.search_has_more {
                return;
            }
            if self.feed_error.is_some() {
                return;
            }
            if let Some(t) = self.fetch_cooldown {
                if Instant::now() < t {
                    return;
                }
            }
        }
        if self.search_page_rx.is_some() && !force {
            return;
        }
        let sort = match &self.feed_source {
            feed::FeedSource::Search(_, s) => *s,
            _ => return,
        };
        let is_first = self.videos.is_empty() && self.search_cursor == 0;
        let cursor = if is_first { 0 } else { self.search_cursor };
        let kw = self.search_query_kw();
        let opts = self.search_query_opts();

        // 取消上一个仍在飞的搜索请求（其重试/variant 切换会立即中止，不占用 worker）。
        if let Some(f) = self.search_cancel_flag.take() {
            f.store(true, Ordering::Relaxed);
        }

        if is_first {
            let key = Self::search_cache_key(&kw, sort, &opts);
            // 1) 预取已完成且在 45s 内：直接同步应用，本帧即出结果。
            let cached_hit = match self.search_prefetch_cache.as_ref() {
                Some((ck, at, _)) if ck == &key && at.elapsed() < Duration::from_secs(45) => true,
                _ => false,
            };
            if cached_hit {
                let (_, _, page) = self.search_prefetch_cache.take().unwrap();
                self.fetching = false;
                self.search_page_rx = None;
                self.search_empty_done = false;
                crate::logln!("[search] prefetch cache hit kw_len={} items={}", kw.len(), page.items.len());
                self.apply_search_page_result(page, true);
                return;
            }
            // 2) 预取正在飞且 key 一致：直接把它的接收端挂到当前首页 rx，复用同一请求不重复发。
            let inflight_match = matches!(self.search_prefetch_rx.as_ref(), Some((pk, _, _)) if pk == &key);
            if inflight_match {
                let (_, pf_cancel, rx) = self.search_prefetch_rx.take().unwrap();
                pf_cancel.store(false, Ordering::Relaxed);
                self.search_cancel_flag = Some(pf_cancel);
                let gen = self.search_gen;
                self.fetching = true;
                self.fetch_cooldown = None;
                self.search_empty_done = false;
                self.search_page_rx = Some((gen, true, 0, rx));
                crate::logln!("[search] attached in-flight prefetch kw_len={}", kw.len());
                self.ui_dirty = true;
                return;
            }
        }

        let is_prefetch_cancel_needed = self.search_prefetch_rx.take().map(|(_, pf_cancel, _)| {
            pf_cancel.store(true, Ordering::Relaxed);
            pf_cancel
        });
        let _ = is_prefetch_cancel_needed;

        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel_flag = Some(cancel.clone());
        let gen = self.search_gen;
        self.fetching = true;
        self.fetch_cooldown = None;
        self.search_empty_done = false;
        let (tx, rx) = mpsc::channel();
        if self.search_feed_tx.send(FeedCmd::FetchSearchPage { kw: kw.clone(), sort, cursor, opts, cancel, reply: tx }).is_ok() {
            self.search_page_rx = Some((gen, is_first, cursor, rx));
            crate::logln!("[search] dispatch page gen={} first={} cursor={} sort={} kw_len={}", gen, is_first, cursor, sort, kw.len());
        } else {
            self.fetching = false;
            self.feed_error = Some("搜索服务暂不可用，请重试".into());
            self.ui_dirty = true;
        }
    }

    pub(super) unsafe fn request_switch(&mut self, dir: i32, reason: &str) {
        // 多屏页面独占播放期间，主流水线不响应切条请求（也不改 pending_advance / 触发拉流）。
        if live_multi_owns_main_input(self.live_multi.is_some()) {
            crate::logln!("[live_multi] switch request blocked dir={} reason={}", dir, reason);
            return;
        }
        if self.author_detail_return.is_some() {
            crate::logln!("[author-back] switch request blocked dir={} reason={}", dir, reason);
            return;
        }
        if self.mine_detail_handle_request_switch(dir, reason) {
            return;
        }
        let base = self
            .coalesced_switch
            .as_ref()
            .map(|c| c.idx)
            .or_else(|| self.pending_switch.as_ref().map(|p| p.idx))
            .or(self.current);
        match switch_step(base, dir, self.videos.len()) {
            SwitchStep::Go(idx) => {
                if switch_reason_coalescable(reason) {
                    self.queue_user_switch(idx, reason);
                } else {
                    self.coalesced_switch = None;
                    self.begin_switch(idx, reason);
                }
            }
            SwitchStep::WaitNextPage => {
                if self.panel_video_detail_active() {
                    self.pending_advance = false;
                    self.ui_dirty = true;
                    return;
                }
                if dir > 0 {
                    self.pending_advance = true;
                    let feed_ok = self.request_feed_more(false);
                    apply_pending_advance_result(&mut self.pending_advance, feed_ok);
                    self.ui_dirty = true;
                    if let Some(cur) = base {
                        crate::logln!(
                            "[switch] at end ({}), waiting for next page fetching={} has_more={} gen={}",
                            cur, self.fetching, self.feed_has_more, self.feed_gen
                        );
                    }
                }
            }
            SwitchStep::Ignore => {}
        }
    }

    pub(super) fn request_danmaku_for(&mut self, aweme_id: &str) {
        self.danmaku_for = Some(aweme_id.to_string());
        self.danmaku_error = None;
        // v1.0.71：命中会话缓存则直接上屏，免去最多 8 页重复 GET（弹幕为每视频静态内容）。
        if let Some(items) = danmaku_cache_hit(&mut self.danmaku_cache, aweme_id) {
            self.danmaku_items = items;
            self.danmaku_rx = None;
            crate::logln!("[danmaku] cache hit aweme_id={} n={}", aweme_id, self.danmaku_items.len());
            self.ui_dirty = true;
            return;
        }
        self.danmaku_items.clear();
        let (tx, rx) = mpsc::channel();
        if self
            .cmt_tx
            .send(FeedCmd::FetchDanmaku { aweme_id: aweme_id.to_string(), reply: tx })
            .is_ok()
        {
            self.danmaku_rx = Some(rx);
        }
        self.ui_dirty = true;
    }

    pub(super) fn request_comments_for(&mut self, aweme_id: &str) {
        if self.comments_for.as_deref() == Some(aweme_id)
            && self.comments_error.is_none()
            && (self.comments_rx.is_some() || !self.comments.is_empty() || self.comment_total > 0)
        {
            return;
        }
        self.clear_comment_selection();
        self.close_comment_image_view();
        self.comments_for = Some(aweme_id.to_string());
        self.comments_req += 1;
        self.comments.clear();
        ui::clear_comment_layout_cache();
        self.comment_order.clear();
        self.comment_total = 0;
        self.comments_cursor = 0;
        self.comments_has_more = false;
        self.comments_loading = false;
        self.comments_loading_more = false;
        self.comments_req_started_at = None;
        self.comments_error = None;
        self.comments_scroll = 0.0;
        self.comments_scroll_target = 0.0;
        self.replies_rxs.clear();
        // 切视频清空评论：把仍在飞的回复拉取任务从统一隐藏页撤销并清理归属，不留半截 pending。
        self.cancel_reply_page_jobs();
        self.reply_bg_warm = None;
        self.reply_pf_prefetch_aid = None;
        self.reply_page_cache.clear();
        self.reply_tasks.clear();
        self.reply_guard_pending.clear();
        self.reply_guard_retry_at = None;
        self.reply_guard_retry_inflight = false;
        self.reply_guard_stale_attempts = 0;
        self.comments_available = true;
        self.comments_rx = None;
        self.request_comments_page(aweme_id.to_string(), 0);
    }

    pub(super) fn request_comments_page(&mut self, aweme_id: String, cursor: u64) {
        // 每次新首页意图都推进共享序号（含缓存命中），使 worker 队列里尚未执行的旧首页请求失效。
        let req_seq = if cursor == 0 {
            self.comments_req_seq = self.comments_req_seq.wrapping_add(1);
            self.comments_latest_first_seq.store(self.comments_req_seq, Ordering::Relaxed);
            self.comments_req_seq
        } else {
            self.comments_req_seq
        };
        // v1.0.74：首页(cursor 0)短 TTL 缓存命中 → 经同一通道交付，drain 统一应用，免网络。
        if cursor == 0 {
            if let Some(page) = comments_cache_hit(&mut self.comments_first_cache, &aweme_id, COMMENTS_FIRST_TTL) {
                let (tx, rx) = mpsc::channel();
                let _ = tx.send(Ok(page));
                self.comments_rx = Some(rx);
                self.comments_loading = true;
                self.comments_loading_more = false;
                self.comments_req_started_at = Some(Instant::now());
                self.comments_first_from_cache = true;
                crate::logln!("[comments] first-page cache hit aweme_id={}", aweme_id);
                return;
            }
        }
        let (tx, rx) = mpsc::channel();
        crate::logln!("[comments] request aweme_id={} cursor={}", aweme_id, cursor);
        let sent_ok = self
            .cmt_tx
            .send(FeedCmd::FetchComments { aweme_id, cursor, req_seq, reply: tx })
            .is_ok();
        apply_comments_dispatch_result(
            sent_ok,
            cursor,
            rx,
            &mut self.comments_rx,
            &mut self.comments_loading,
            &mut self.comments_loading_more,
            &mut self.comments_req_started_at,
            &mut self.comments_error,
            &mut self.ui_dirty,
        );
    }

    pub(super) fn request_more_comments(&mut self) {
        if self.comments_loading || self.comments_loading_more || self.comments_rx.is_some() || !self.comments_has_more {
            return;
        }
        let aweme_id = match &self.comments_for {
            Some(a) => a.clone(),
            None => return,
        };
        let cursor = self.comments_cursor;
        if self.comments_error.take().is_some() {
            crate::logln!("[comments] retry_more manual aweme_id={} cursor={}", aweme_id, cursor);
        }
        crate::logln!("[comments] load_more aweme_id={} cursor={}", aweme_id, cursor);
        self.ui_dirty = true;
        self.request_comments_page(aweme_id, cursor);
    }

    /// 楼中楼统一入口：只在当前行处于展开态时登记 ReplyTask 并请求；120s 页缓存命中则 0ms 先出首屏并自动续拉剩余页。
    pub(super) fn request_comment_replies(&mut self, _idx: usize, aid: String, cid: String, cursor: u64) {
        if self.comments_for.as_deref() != Some(aid.as_str()) {
            return;
        }
        let Some(pos) = self.comments.iter().position(|c| c.cid == cid) else { return };
        if !self.comments[pos].expanded {
            return;
        }
        if self.comments[pos].replies_loaded && !self.comments[pos].replies_has_more {
            self.comments[pos].reply_loading = false;
            self.ui_dirty = true;
            return;
        }

        // 选择最快可用通道：缓存预热的页内 XHR 已就绪时直接走页内（稳定 ~300ms，免原生 verify 试错）；
        // 页内未就绪且原生未处于验证冷却时走原生快通道（~120ms），失败自动切页内。
        let pf_warm_ready = self.reply_page_fetch.as_ref().map(|pf| pf.is_ready()).unwrap_or(false);
        let stage = if pf_warm_ready && self.reply_profile_ok() {
            ReplyStage::InPage
        } else if !self.reply_native_in_cooldown() {
            ReplyStage::Native
        } else if self.reply_profile_ok() {
            ReplyStage::InPage
        } else {
            ReplyStage::Native
        };

        self.reply_tasks.insert(cid.clone(), ReplyTask {
            aid: aid.clone(),
            cursor,
            stage,
            started: Instant::now(),
            stage_tries: 0,
            dup_steps: 0,
            job_id: None,
        });
        if let Some(c) = self.comments.get_mut(pos) {
            c.reply_loading = true;
            c.reply_error = None;
        }

        // 120s 页缓存命中：立即合并上屏，剩余页由 on_reply_task_ok 自动续拉
        if let Some((at, cached)) = self.reply_page_cache.get(&(cid.clone(), cursor)).cloned() {
            if at.elapsed() < Duration::from_secs(120) {
                crate::logln!("[comments] replies page cache hit cid={} cursor={}", cid, cursor);
                self.on_reply_task_ok(&cid, cursor, cached, stage);
                self.ui_dirty = true;
                return;
            }
        }
        if crate::guard::load_guard(&self.opts.state_dir).is_none() {
            self.reply_tasks.remove(&cid);
            self.handle_reply_guard_missing(pos, aid, cid, cursor, "precheck");
            self.ui_dirty = true;
            return;
        }
        if self.reply_profile_ok() {
            let _ = self.start_comment_hidden_page_prewarm();
        }
        self.dispatch_reply_task(&cid);
    }

    pub(super) fn request_comment_replies_inpage_only(&mut self, cid: &str, aid: &str, cursor: u64) {
        if let Some(t) = self.reply_tasks.get_mut(cid) {
            t.stage = ReplyStage::InPage;
            t.started = Instant::now();
            t.stage_tries = 0;
            t.job_id = None;
        } else {
            self.reply_tasks.insert(cid.to_string(), ReplyTask {
                aid: aid.to_string(),
                cursor,
                stage: ReplyStage::InPage,
                started: Instant::now(),
                stage_tries: 0,
                dup_steps: 0,
                job_id: None,
            });
        }
        self.dispatch_reply_task(cid);
    }

    /// 请求回收唯一隐藏页（延后到 poll_hidden_page 事件分发结束后执行，避免事件循环内递归清理）。
    pub(super) fn request_hidden_page_recycle(&mut self, reason: &str) {
        if self.reply_page_fetch.is_some() && self.hidden_page_recycle_request.is_none() {
            self.hidden_page_recycle_request = Some(reason.to_string());
        }
    }

    /// 查询单聊对方已读游标（只读接口，不改服务器状态）。
    pub(super) fn request_im_read_index(&mut self, c: &feed::ChatEntry) {
        if c.conv_type != 1 || self.im_read_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let cmd = FeedCmd::ImReadIndex {
            conv_id: c.id.clone(),
            conv_type: c.conv_type,
            short_id: c.short_id,
            my_uid: 0,
            reply: tx,
        };
        if self.send_im_cmd(cmd).is_ok() {
            self.im_read_rx = Some((c.id.clone(), rx));
        }
    }

    /// 发送成功后的静默历史刷新：取回服务器分配的 idx，用于已读回执比较（不显示加载态、不重置输入）。
    pub(super) fn request_im_history_silent(&mut self, c: &feed::ChatEntry) {
        if self.im_silent_rx.is_some() || self.im_history_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let cmd = FeedCmd::ImHistory {
            conv_id: c.id.clone(),
            conv_type: c.conv_type,
            short_id: c.short_id,
            direction: 3,
            anchor: 0,
            limit: 20,
            my_uid: 0,
            reply: tx,
        };
        if self.send_im_cmd(cmd).is_ok() {
            self.im_silent_rx = Some((c.id.clone(), rx));
        }
    }

    pub(super) fn request_im_history(&mut self, c: &feed::ChatEntry, direction: i32, anchor: i64, fresh: bool) {
        let (tx, rx) = mpsc::channel();
        let cmd = FeedCmd::ImHistory {
            conv_id: c.id.clone(),
            conv_type: c.conv_type,
            short_id: c.short_id,
            direction,
            anchor,
            limit: 20,
            my_uid: 0,
            reply: tx,
        };
        if self.send_im_cmd(cmd).is_ok() {
            if fresh {
                self.im_loading = true;
                self.im_error = None;
                self.im_history_rx = Some((c.id.clone(), rx));
            } else {
                self.im_loading_more = true;
                self.im_more_rx = Some((c.id.clone(), rx));
            }
        } else if fresh {
            self.im_loading = false;
            self.im_error = Some("后台线程已停止".into());
        } else {
            self.im_loading_more = false;
        }
    }

    pub(super) fn request_im_members(&mut self, c: &feed::ChatEntry) {
        let (tx, rx) = mpsc::channel();
        let cmd = FeedCmd::ImMembers {
            conv_id: c.id.clone(),
            conv_type: c.conv_type,
            short_id: c.short_id,
            limit: 100,
            my_uid: 0,
            reply: tx,
        };
        if self.send_im_cmd(cmd).is_ok() {
            self.im_members_rx = Some((c.id.clone(), rx));
        }
    }

    pub(super) fn request_im_emojis(&mut self) {
        if self.im_emoji_loading {
            return;
        }
        self.im_emoji_loading = true;
        self.im_emoji_error = None;
        let (tx, rx) = mpsc::channel();
        if self.send_im_cmd(FeedCmd::FetchImEmojis { reply: tx }).is_ok() {
            self.im_emojis_rx = Some(rx);
        } else {
            self.im_emoji_loading = false;
            self.im_emoji_error = Some("后台线程已停止".into());
        }
        self.ui_dirty = true;
    }

    pub(super) fn request_im_more(&mut self) {
        if self.im_loading || self.im_loading_more || !self.im_has_more || self.im_next_cursor <= 0 {
            return;
        }
        let Some(c) = self.im_cur.clone() else { return; };
        self.im_img_tick = Some(Instant::now());
        self.request_im_history(&c, 1, self.im_next_cursor, false);
        self.ui_dirty = true;
    }

    pub(super) fn request_panel_data(&mut self, panel: u8) {
        if !self.login_ui.logged_in {
            return;
        }
        self.panel_error = None;
        self.panel_scroll = 0.0; self.panel_scroll_target = 0.0;
        self.panel_loading = true;
        if panel == ui::PANEL_NOTIFY {
            let (tx, rx) = mpsc::channel();
            if self.cmd_tx.send(FeedCmd::FetchNotices { mark_read: false, reply: tx }).is_ok() {
                self.notices_rx = Some(rx);
            } else {
                self.panel_loading = false;
                self.panel_error = Some("后台线程已停止".into());
            }
        } else if panel == ui::PANEL_MESSAGES {
            // 秒开：先用上次落盘的会话列表铺底（同账号才命中），同时照常后台拉最新列表覆盖。
            let uid = self.login_ui.user_uid.clone();
            let mut showed_cache = false;
            if self.chats.is_empty() && !uid.is_empty() {
                if let Some(cached) = feed::load_im_chats_cache(&self.opts.state_dir, &uid) {
                    if !cached.is_empty() {
                        self.im_ledger.remember_chats(&cached);
                        self.chats = cached;
                        self.sync_unread_messages_from_chats();
                        self.panel_loading = false;
                        showed_cache = true;
                        crate::logln!("[panel] chats cache hit count={} unread_total={}", self.chats.len(), self.unread_messages);
                    }
                }
            }
            // 顺带后台预热官方表情列表（缺失或超过 7 天时），打开聊天/表情面板即刻可用。
            if (self.im_emojis.is_empty()
                || now_unix_s().saturating_sub(self.im_emojis_cache_ts) > 7 * 24 * 3600)
                && !self.im_emoji_loading
            {
                self.request_im_emojis();
            }
            let (tx, rx) = mpsc::channel();
            if self.send_im_cmd(FeedCmd::FetchChats { reply: tx }).is_ok() {
                self.chats_rx = Some(rx);
                if showed_cache {
                    // 已有内容可看，不再进入「正在同步」空态；结果回来直接替换。
                    self.panel_loading = false;
                }
            } else {
                self.panel_loading = false;
                if self.chats.is_empty() {
                    self.panel_error = Some("后台线程已停止".into());
                }
            }
        }
        self.ui_dirty = true;
        self.log_ctl(&format!("\"ev\":\"panel_fetch\",\"panel\":{}", panel));
    }

    pub(super) fn request_author_collection_page(&mut self, mix_id: String, cursor: i64, append: bool) {
        if self.author_collection_loading || mix_id.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        if self.cmt_tx.send(FeedCmd::FetchMixAweme { mix_id, cursor, reply: tx }).is_ok() {
            if !append {
                self.author_collection_works.clear();
                self.author_collection_items.clear();
                self.author_collection_error = None;
            }
            self.author_collection_loading = true;
            self.author_collection_rx = Some(rx);
            self.ui_dirty = true;
        }
    }

    /// P1-3：请求当前作品的相关推荐（用于作者分栏「相关推荐」Tab）。
    pub(super) fn request_author_related(&mut self) {
        let Some(v) = self.current_video() else { return };
        if v.aweme_id.is_empty() || self.author_related_loading {
            return;
        }
        if self.author_related_for.as_deref() == Some(v.aweme_id.as_str()) && self.author_related_error.is_none() {
            if !self.author_related_items.is_empty() {
                return;
            }
        }
        let (tx, rx) = mpsc::channel();
        if self.cmd_tx.send(FeedCmd::FetchRelated { aweme_id: v.aweme_id.clone(), reply: tx }).is_ok() {
            self.author_related_works.clear();
            self.author_related_items.clear();
            self.author_related_for = Some(v.aweme_id.clone());
            self.author_related_loading = true;
            self.author_related_error = None;
            self.author_related_rx = Some(rx);
            self.ui_dirty = true;
            self.log_ctl(&format!("\"ev\":\"author_related\",\"req\":1"));
        }
    }

    pub(super) fn request_author_fav_page(&mut self, sec_uid: String, cursor: i64, append: bool) {
        if self.author_fav_loading || sec_uid.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        if self.cmt_tx.send(FeedCmd::FetchUserFavorites { sec_uid: sec_uid.clone(), max_cursor: cursor, reply: tx }).is_ok() {
            if !append {
                self.author_fav_works.clear();
                self.author_fav_items.clear();
                self.author_fav_cursor = 0;
                self.author_fav_has_more = false;
                self.author_fav_error = None;
            }
            self.author_fav_for = Some(sec_uid);
            self.author_fav_loading = true;
            self.author_fav_rx = Some(rx);
            self.ui_dirty = true;
        }
    }

    pub(super) fn request_author_mixes_page(&mut self, sec_uid: String, cursor: i64, append: bool) {
        if self.author_mixes_loading || sec_uid.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        if self.cmt_tx.send(FeedCmd::FetchUserMixes { sec_uid: sec_uid.clone(), cursor, reply: tx }).is_ok() {
            if !append {
                self.author_mixes.clear();
                self.author_mixes_cursor = 0;
                self.author_mixes_has_more = false;
                self.author_mixes_error = None;
            }
            self.author_mixes_for = Some(sec_uid);
            self.author_mixes_loading = true;
            self.author_mixes_rx = Some(rx);
            self.ui_dirty = true;
        }
    }

    pub(super) fn request_author_mix_aweme_page(&mut self, mix_id: String, cursor: i64, append: bool) {
        if self.author_mix_loading || mix_id.is_empty() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        if self.cmt_tx.send(FeedCmd::FetchMixAweme { mix_id, cursor, reply: tx }).is_ok() {
            if !append {
                self.author_mix_works.clear();
                self.author_mix_items.clear();
                self.author_mix_cursor = 0;
                self.author_mix_has_more = false;
                self.author_mix_error = None;
                self.author_works_scroll = 0.0; self.author_works_scroll_target = 0.0;
            }
            self.author_mix_loading = true;
            self.author_mix_rx = Some(rx);
            self.ui_dirty = true;
        }
    }

    pub(super) fn request_author_rel_page(&mut self, sec_uid: String, uid: String, kind: u8, max_time: u64, offset: u64, append: bool) {
        if self.author_rel_loading || sec_uid.is_empty() || (kind != 3 && kind != 4) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        if self.cmt_tx.send(FeedCmd::FetchUserRelation { sec_uid: sec_uid.clone(), uid, kind, max_time, offset, count: 20, reply: tx }).is_ok() {
            if !append {
                self.author_rel_users.clear();
                self.author_rel_cursor = 0;
                self.author_rel_offset = 0;
                self.author_rel_has_more = false;
                self.author_rel_error = None;
                self.author_works_scroll = 0.0; self.author_works_scroll_target = 0.0;
            }
            self.author_rel_kind = kind;
            self.author_rel_for = Some(sec_uid);
            self.author_rel_loading = true;
            self.author_rel_rx = Some(rx);
            self.ui_dirty = true;
        }
    }

    pub(super) fn request_following_page(&mut self, reset: bool) {
        if reset {
            self.follow_page.loading = true;
            self.follow_page.error = None;
            self.follow_page.loading_more = false;
            self.follow_page.max_time = 0;
            self.follow_page.has_more = false;
        } else if self.follow_page.loading_more || self.follow_page.rx.is_some() || !self.follow_page.has_more {
            return;
        } else {
            self.follow_page.loading_more = true;
        }
        let (tx, rx) = mpsc::channel();
        let max_time = if reset { 0 } else { self.follow_page.max_time };
        if self.cmd_tx.send(FeedCmd::FetchFollowingList { max_time, count: 20, reply: tx }).is_ok() {
            self.follow_page.rx = Some(rx);
        } else {
            self.follow_page.loading = false;
            self.follow_page.loading_more = false;
            self.follow_page.error = Some("后台线程已停止".into());
        }
        self.ui_dirty = true;
    }

    pub(super) fn request_douyin_rank(&mut self, room_id: &str, reason: &str, use_login: bool) {
        let rid = room_id.trim().trim_start_matches("live_").to_string();
        if rid.is_empty() {
            return;
        }
        let use_login = use_login && self.login_ui.logged_in && !self.login_ui.expired;
        let (tx, rx) = mpsc::channel();
        let (anchor_id, sec_anchor_id) = self
            .live_room
            .as_ref()
            .map(|l| (l.anchor_uid.clone(), l.anchor_sec_uid.clone()))
            .unwrap_or_default();
        if self.cmt_tx.send(FeedCmd::FetchLiveRank { room_id: rid.clone(), anchor_id, sec_anchor_id, use_login, reply: tx }).is_err() {
            if let Some(l) = self.live_room.as_mut() {
                if l.platform == "douyin" && l.room_id == rid {
                    l.rank_pending = false;
                    l.rank_pending_login = false;
                    l.rank_next_refresh = None;
                    l.ranks.clear();
                }
            }
            crate::logln!(
                "[live_ranks] err platform=douyin room={} retry=0 mode={} err=queue_closed",
                rid,
                if use_login { "login" } else { "guest" }
            );
            self.ui_dirty = true;
            return;
        }
        if let Some(l) = self.live_room.as_mut() {
            if l.platform == "douyin" && l.room_id == rid {
                l.rank_pending = true;
                l.rank_pending_login = use_login;
                l.rank_next_refresh = None;
                l.douyin_rank_rx = Some(rx);
            }
        }
        crate::logln!(
            "[live_ranks] request platform=douyin room={} reason={} mode={} account_cookie={} page_size=3",
            rid,
            reason,
            if use_login { "login" } else { "guest" },
            if use_login { 1 } else { 0 }
        );
        self.log_ctl(&format!(
            "\"ev\":\"live_rank_req\",\"reason\":\"{}\",\"platform\":\"douyin\",\"mode\":\"{}\"",
            reason,
            if use_login { "login" } else { "guest" }
        ));
    }

    pub(super) fn request_mine_profile(&mut self) {
        if self.mine.profile_loading {
            return;
        }
        let (tx, rx) = mpsc::channel();
        if self.cmd_tx.send(FeedCmd::FetchSelfProfile { reply: tx }).is_ok() {
            self.mine.profile_rx = Some(rx);
            self.mine.profile_loading = true;
        }
    }

    pub(super) fn request_mine_page(&mut self, cursor: i64) {
        let Some(api_tab) = Self::mine_api_tab(self.mine.tab) else {
            self.mine.loading = false;
            self.mine.loading_more = false;
            return;
        };
        let (tx, rx) = mpsc::channel();
        if self.cmd_tx.send(FeedCmd::FetchMine { tab: api_tab, cursor, reply: tx }).is_ok() {
            self.mine.rx = Some(rx);
            self.mine.req_id += 1;
            if cursor == 0 {
                self.mine.loading = true;
                self.mine.load_started = Some(Instant::now());
            } else {
                self.mine.loading_more = true;
            }
        } else {
            self.mine.loading = false;
            self.mine.loading_more = false;
            self.mine.error = Some("后台线程已停止".into());
        }
        self.ui_dirty = true;
    }
}
