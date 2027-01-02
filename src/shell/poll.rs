use super::*;

impl Shell {
    pub(super) fn poll_picks_page(&mut self) {
        enum PicksPoll {
            Empty,
            Gone,
            Done(u64, i64, u64, Instant, Result<feed::PicksPageData, String>),
        }
        let poll = match self.picks_page_rx.as_ref() {
            None => PicksPoll::Empty,
            Some((gen, tag, idx, started, rx)) => match rx.try_recv() {
                Ok(r) => PicksPoll::Done(*gen, *tag, *idx, *started, r),
                Err(mpsc::TryRecvError::Empty) => PicksPoll::Empty,
                Err(mpsc::TryRecvError::Disconnected) => PicksPoll::Gone,
            },
        };
        match poll {
            PicksPoll::Empty => {}
            PicksPoll::Gone => {
                self.picks_page_rx = None;
                self.fetching = false;
                self.picks_refreshing_bg = false;
                self.feed_error = Some("精选加载失败，请重试".into());
                self.ui_dirty = true;
            }
            PicksPoll::Done(gen, tag, idx, started, r) => {
                self.picks_page_rx = None;
                let cur_tag = match &self.feed_source {
                    feed::FeedSource::Picks(t) => Some(*t),
                    _ => None,
                };
                if gen != self.feed_gen || cur_tag != Some(tag) {
                    self.fetching = false;
                    crate::logln!("[picks] stale page ignored tag={} idx={} gen={} cur_gen={}", tag, idx, gen, self.feed_gen);
                    return;
                }
                self.fetching = false;
                self.picks_refreshing_bg = false;
                match r {
                    Ok(page) => {
                        let ms = started.elapsed().as_secs_f64() * 1000.0;
                        self.apply_picks_page_result(tag, idx, page, ms);
                    }
                    Err(e) => self.handle_picks_page_error(e),
                }
            }
        }
    }

    pub(super) fn poll_picks_prefetch(&mut self) {
        enum PrefetchPoll {
            Empty,
            Gone,
            Done(i64, Instant, Result<feed::PicksPageData, String>),
        }
        let poll = match self.picks_prefetch_rx.as_ref() {
            None => PrefetchPoll::Empty,
            Some((tag, started, rx)) => match rx.try_recv() {
                Ok(r) => PrefetchPoll::Done(*tag, *started, r),
                Err(mpsc::TryRecvError::Empty) => PrefetchPoll::Empty,
                Err(mpsc::TryRecvError::Disconnected) => PrefetchPoll::Gone,
            },
        };
        match poll {
            PrefetchPoll::Empty => {}
            PrefetchPoll::Gone => self.picks_prefetch_rx = None,
            PrefetchPoll::Done(tag, started, r) => {
                self.picks_prefetch_rx = None;
                match r {
                    Ok(page) => self.apply_picks_prefetch(tag, page, started),
                    Err(e) => crate::logln!("[picks] prefetch failed tag={} err={}", tag, e.chars().take(160).collect::<String>()),
                }
            }
        }
        let Some(due) = self.picks_prefetch_due else { return };
        let now = Instant::now();
        if now < due {
            return;
        }
        if self.picks_prefetch_rx.is_some() || self.picks_page_rx.is_some() || matches!(self.feed_source, feed::FeedSource::Picks(_)) {
            self.picks_prefetch_due = None;
            return;
        }
        self.picks_prefetch_due = None;
        if self.picks_mem_cache.contains_key(&0) {
            return;
        }
        let logged_in = self.login_ui.logged_in && !self.login_ui.expired;
        if let Some(age) = feed::picks_cache_age(&self.opts.state_dir, 0, logged_in) {
            if age <= PICKS_PREFETCH_FRESH_S {
                return;
            }
        }
        if let Some(rx) = self.dispatch_picks_fetch(0, 1) {
            self.picks_prefetch_rx = Some((0, Instant::now(), rx));
            crate::logln!("[picks] prefetch dispatched tag=0");
        }
    }

    pub(super) fn poll_live_page(&mut self) {
        enum LivePoll {
            Empty,
            Gone,
            Done(u64, i64, Instant, Result<feed::LivePageData, String>),
        }
        let poll = match self.live_page_rx.as_ref() {
            None => LivePoll::Empty,
            Some((gen, cursor, started, rx)) => match rx.try_recv() {
                Ok(r) => LivePoll::Done(*gen, *cursor, *started, r),
                Err(mpsc::TryRecvError::Empty) => LivePoll::Empty,
                Err(mpsc::TryRecvError::Disconnected) => LivePoll::Gone,
            },
        };
        match poll {
            LivePoll::Empty => {}
            LivePoll::Gone => {
                self.live_page_rx = None;
                self.fetching = false;
                self.live_refreshing_bg = false;
                if matches!(self.feed_source, feed::FeedSource::Live) && self.videos.is_empty() {
                    self.feed_error = Some("直播加载失败，请重试".into());
                }
                self.ui_dirty = true;
            }
            LivePoll::Done(gen, cursor, started, r) => {
                self.live_page_rx = None;
                if gen != self.feed_gen || !matches!(self.feed_source, feed::FeedSource::Live) {
                    self.fetching = false;
                    crate::logln!("[live] stale page ignored cursor={} gen={} cur_gen={}", cursor, gen, self.feed_gen);
                    return;
                }
                self.fetching = false;
                self.live_refreshing_bg = false;
                match r {
                    Ok(page) => {
                        let ms = started.elapsed().as_secs_f64() * 1000.0;
                        self.apply_live_page_result(cursor, page, ms);
                    }
                    Err(e) => self.handle_live_page_error(e),
                }
            }
        }
    }

    pub(super) fn poll_live_prefetch(&mut self) {
        enum LivePrefetchPoll {
            Empty,
            Gone,
            Done(Instant, Result<feed::LivePageData, String>),
        }
        let poll = match self.live_prefetch_rx.as_ref() {
            None => LivePrefetchPoll::Empty,
            Some((started, rx)) => match rx.try_recv() {
                Ok(r) => LivePrefetchPoll::Done(*started, r),
                Err(mpsc::TryRecvError::Empty) => LivePrefetchPoll::Empty,
                Err(mpsc::TryRecvError::Disconnected) => LivePrefetchPoll::Gone,
            },
        };
        match poll {
            LivePrefetchPoll::Empty => {}
            LivePrefetchPoll::Gone => self.live_prefetch_rx = None,
            LivePrefetchPoll::Done(started, r) => {
                self.live_prefetch_rx = None;
                match r {
                    Ok(page) => self.apply_live_prefetch(page, started),
                    Err(e) => crate::logln!("[live] prefetch failed err={}", e.chars().take(160).collect::<String>()),
                }
            }
        }
        let Some(due) = self.live_prefetch_due else { return };
        if Instant::now() < due {
            return;
        }
        if self.live_prefetch_rx.is_some() || self.live_page_rx.is_some() || matches!(self.feed_source, feed::FeedSource::Live) {
            self.live_prefetch_due = None;
            return;
        }
        self.live_prefetch_due = None;
        if self.live_mem_cache.is_some() {
            return;
        }
        let logged_in = self.login_ui.logged_in && !self.login_ui.expired;
        if let Some(age) = feed::live_cache_age(&self.opts.state_dir, logged_in) {
            if age <= LIVE_PREFETCH_FRESH_S {
                return;
            }
        }
        if let Some(rx) = self.dispatch_live_fetch(0) {
            self.live_prefetch_rx = Some((Instant::now(), rx));
            crate::logln!("[live] prefetch dispatched");
        }
    }

    pub(super) fn poll_search_page(&mut self) {
        enum PRes {
            Empty,
            Done(u64, bool, Result<feed::SearchPageData, String>),
            Gone(u64),
        }
        let res = match self.search_page_rx.as_ref() {
            None => PRes::Empty,
            Some((gen, is_first, _, rx)) => match rx.try_recv() {
                Ok(r) => PRes::Done(*gen, *is_first, r),
                Err(std::sync::mpsc::TryRecvError::Empty) => PRes::Empty,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => PRes::Gone(*gen),
            },
        };
        match res {
            PRes::Empty => {}
            PRes::Gone(gen) => {
                if self.search_page_rx.as_ref().map(|r| r.0) == Some(gen) {
                    self.search_page_rx = None;
                    self.fetching = false;
                    self.ui_dirty = true;
                }
            }
            PRes::Done(gen, is_first, r) => {
                if gen != self.search_gen || !matches!(self.feed_source, feed::FeedSource::Search(_, _)) {
                    self.fetching = false;
                    crate::logln!("[search] stale page ignored gen={} cur_gen={}", gen, self.search_gen);
                    return;
                }
                self.search_page_rx = None;
                self.fetching = false;
                match r {
                    Ok(page) => self.apply_search_page_result(page, is_first),
                    Err(e) => {
                        if e.contains("搜索已取消") {
                            self.ui_dirty = true;
                            return;
                        }
                        crate::logln!("[search] page failed gen={} first={} err={}", gen, is_first, e.chars().take(200).collect::<String>());
                        if is_first {
                            let tip = if e.contains("status_code=2483") || e.contains("请先登录") {
                                "当前需要登录后才能搜索，请先登录后再试".to_string()
                            } else {
                                "搜索加载失败，请检查网络后重新搜索".to_string()
                            };
                            self.feed_error = Some(tip);
                            self.search_empty_done = true;
                            self.fetch_cooldown = Some(Instant::now() + Duration::from_millis(1200));
                        } else {
                            // 翻页失败只冷却 1.5s，不再永久关闭 has_more，也不覆盖首屏内容。
                            self.fetch_cooldown = Some(Instant::now() + Duration::from_millis(1500));
                        }
                        self.ui_dirty = true;
                    }
                }
            }
        }
    }

    pub(super) fn poll_search_prefetch(&mut self) {
        if let Some((_, _, rx)) = self.search_prefetch_rx.as_ref() {
            match rx.try_recv() {
                Ok(Ok(page)) => {
                    let (key, _, _) = self.search_prefetch_rx.take().unwrap();
                    self.search_prefetch_cache = Some((key, Instant::now(), page));
                }
                Ok(Err(_)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.search_prefetch_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        let Some(due) = self.search_prefetch_due else { return };
        if Instant::now() < due {
            return;
        }
        self.search_prefetch_due = None;
        if !self.focused(ui::InputFieldId::Search) || self.help_open || self.login_ui.modal || self.settings_open {
            return;
        }
        // 组字进行中不预取，避免把拼音中间态当成关键词发搜索。
        if !render::ime_snapshot().comp.is_empty() {
            self.search_prefetch_due = Some(Instant::now() + Duration::from_millis(300));
            return;
        }
        let kw = self.search_text.trim().to_string();
        if kw.chars().count() < 2 || kw == self.search_kw_last.trim() {
            return;
        }
        if self.search_page_rx.is_some() || self.fetching || self.search_prefetch_rx.is_some() {
            return;
        }
        let sort = feed::SEARCH_GENERAL_MODE;
        let opts = feed::SearchQueryOpts::default();
        let key = Self::search_cache_key(&kw, sort, &opts);
        let cache_fresh = match self.search_prefetch_cache.as_ref() {
            Some((ck, at, _)) if ck == &key && at.elapsed() < Duration::from_secs(45) => true,
            _ => false,
        };
        if cache_fresh {
            return;
        }
        if let Some((lk, at)) = self.search_last_prefetch_key_at.as_ref() {
            if lk == &key && at.elapsed() < Duration::from_secs(60) {
                return;
            }
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        if self.search_feed_tx.send(FeedCmd::FetchSearchPage {
            kw: kw.clone(), sort, cursor: 0, opts, cancel: cancel.clone(), reply: tx,
        }).is_ok() {
            self.search_prefetch_rx = Some((key.clone(), cancel, rx));
            self.search_last_prefetch_key_at = Some((key, Instant::now()));
            crate::logln!("[search] prefetch dispatched kw_len={}", kw.len());
        }
    }

    /// 每帧任务看门狗：
    /// 1) 清理已收起/切视频/行消失的残留任务；
    /// 2) 超时任务（原生 12s / 页内 14s / 备用页 16s）清掉卡死在途句柄后交给自动恢复器换通道重试；
    /// 3) 自愈孤儿 loading（行 reply_loading=true 但无任何 ReplyTask）：自动重启请求或复位 loading，绝不永久卡死。
    pub(super) fn poll_reply_task_watchdog(&mut self) {
        let now = Instant::now();
        let mut stale_cids: Vec<String> = Vec::new();
        for (cid, task) in &self.reply_tasks {
            let row_ok = self.comments.iter().find(|c| &c.cid == cid).map(|c| c.expanded).unwrap_or(false)
                && self.comments_for.as_deref() == Some(task.aid.as_str());
            let limit = match task.stage {
                ReplyStage::Native => Duration::from_secs(12),
                ReplyStage::InPage => Duration::from_secs(14),
                ReplyStage::PageFetch => Duration::from_secs(16),
            };
            if !row_ok || now.saturating_duration_since(task.started) > limit {
                stale_cids.push(cid.clone());
            }
        }

        let mut timeouts: Vec<(String, u64, ReplyStage)> = Vec::new();
        for cid in stale_cids {
            let Some(task) = self.reply_tasks.get(&cid).cloned() else { continue };
            let row_ok = self.comments.iter().find(|c| c.cid == cid).map(|c| c.expanded).unwrap_or(false)
                && self.comments_for.as_deref() == Some(task.aid.as_str());
            if !row_ok {
                self.reply_tasks.remove(&cid);
                if let Some(c) = self.comments.iter_mut().find(|c| c.cid == cid) {
                    c.reply_loading = false;
                }
                continue;
            }
            match task.stage {
                ReplyStage::Native => {
                    self.replies_rxs.retain(|(_, _, c, cur, _, _)| !(c == &cid && *cur == task.cursor));
                }
                ReplyStage::InPage | ReplyStage::PageFetch => {
                    if let Some(jid) = task.job_id {
                        self.cancel_page_job(jid);
                    }
                    // 同页后台预热正拉这一楼时一并取消，避免用户任务超时后预热还占着请求。
                    if self.reply_bg_warm.as_ref().map(|bg| bg.cid == cid && bg.cursor == task.cursor).unwrap_or(false) {
                        if let Some(bg) = self.reply_bg_warm.take() {
                            self.cancel_page_job(bg.job_id);
                        }
                    }
                    // 超时说明页内请求可能挂起：仅当没有其它在飞任务时才回收整页（并发下不掐断其它请求），
                    // 否则只取消该条 job（已 abort XHR），由失败恢复器换通道重试。
                    if self.page_jobs.is_empty() {
                        if task.stage == ReplyStage::InPage {
                            self.reply_pf_prewarm_tried_at = None;
                        }
                        self.request_hidden_page_recycle("reply watchdog timeout");
                    }
                }
            }
            crate::logln!("[comments] reply watchdog timeout cid={} stage={:?} cursor={} — auto recovering", cid, task.stage, task.cursor);
            timeouts.push((cid.clone(), task.cursor, task.stage));
        }
        for (cid, cursor, stage) in timeouts {
            self.on_reply_task_failure(&cid, cursor, stage, "reply attempt timed out".into());
        }

        // 孤儿 loading 自愈：行在 loading 但没有任务表条目时，展开态自动补发请求、收起态复位 loading
        // 正在等待 guard 自动刷新/退避重试的待恢复评论不是孤儿，跳过以免重复发请求或空转。
        let pending_cids: Vec<String> = self.reply_guard_pending.iter().map(|(_, _, cid, _)| cid.clone()).collect();
        let mut orphan_restart: Vec<(usize, String, String, u64)> = Vec::new();
        let cur_aid = self.comments_for.clone();
        for (idx, c) in self.comments.iter_mut().enumerate() {
            if c.reply_loading && !self.reply_tasks.contains_key(&c.cid) && !pending_cids.iter().any(|pc| pc == &c.cid) {
                if c.expanded {
                    if let Some(aid) = cur_aid.clone() {
                        c.reply_loading = false; // 先复位，request_comment_replies 内会重新置 true
                        orphan_restart.push((idx, aid, c.cid.clone(), c.reply_cursor));
                    } else {
                        c.reply_loading = false;
                    }
                } else {
                    c.reply_loading = false;
                }
            }
        }
        for (idx, aid, cid, cursor) in orphan_restart {
            crate::logln!("[comments] watchdog restarting orphaned reply_loading cid={}", cid);
            self.request_comment_replies(idx, aid, cid, cursor);
            self.ui_dirty = true;
        }
    }

    pub(super) unsafe fn poll_refresh_stage(&mut self) {
        let res = match &self.refresh_rx {
            Some(rx) => match rx.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Empty) => {
                    if self.refresh_wait.as_ref().map(|w| w.4.elapsed() > Duration::from_secs(12)).unwrap_or(false) {
                        Some(Err("feed refresh timeout".to_string()))
                    } else {
                        None
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("feed worker disconnected".to_string())),
            },
            None => None,
        };
        let r = match res {
            Some(r) => r,
            None => return,
        };
        self.refresh_rx = None;
        let wait = match self.refresh_wait.take() {
            Some(w) => w,
            None => return,
        };
        let (idx, aweme_id, _orig, resume_us, _t0) = wait;
        // P0-C：代次/当前视频校验——等待结果期间用户已切走或发起了新刷新，旧结果直接作废。
        if self.refresh_wait_seq != self.refresh_seq || self.current != Some(idx) {
            self.stale_refresh_drops += 1;
            crate::logln!(
                "[gen] stale 403 refresh result dropped idx={} aweme_id={} current={:?} seq={}/{}",
                idx, aweme_id, self.current, self.refresh_wait_seq, self.refresh_seq
            );
            return;
        }
        let mut feed_hit: Option<Vec<CandReq>> = None;
        match r {
            Ok(Some(val)) => {
                if let Some(nv) = VideoItem::from_value(&val) {
                    let mut pick = nv.pick_quality();
                    if let Some(pref) = self.quality_pref.as_deref() {
                        if let Some(p) = nv.pick_candidates().into_iter().find(|p| quality_cat(&p.label) == pref) {
                            pick = p;
                        }
                    }
                    let msg = format!(
                        "{{\"t\":{:.2},\"ev\":\"feed_refresh_hit\",\"aweme_id\":\"{}\",\"quality\":\"{}\"}}",
                        self.t_start.elapsed().as_secs_f64(),
                        aweme_id,
                        pick.label
                    );
                    crate::logln!("[refresh] {}", msg);
                    self.refresh_log.push(msg);
                    let cands = self.candidates_for(&nv);
                    let mut hit = Vec::new();
                    if !pick.url.is_empty() && !pick.url.contains("/play/dash/") {
                        hit.push(CandReq {
                            url: pick.url.clone(),
                            label: pick.label.clone(),
                            gear: pick.gear.clone(),
                            source: "feed_by_aweme_id".into(),
                            expect_short: pick.expect_short,
                            keep_from_us: 0,
                            codec: normalize_codec_name(&pick.label),
                            w: 0,
                            h: pick.expect_short.max(0),
                            predecode_frames: 0,
                            vod_reconnect: true,
                        });
                    }
                    for c in cands {
                        if !hit.iter().any(|x| x.url == c.url) {
                            hit.push(c);
                        }
                    }
                    self.good_url = pick.url.clone();
                    self.quality_label = pick.label.clone();
                    if idx < self.videos.len() {
                        self.videos[idx] = nv;
                    }
                    feed_hit = Some(hit);
                }
            }
            Ok(None) => {
                let msg = format!("feed_refresh_miss aweme_id={} after parallel pages (budget {}ms)", aweme_id, REFRESH_FEED_BUDGET_MS);
                crate::logln!("[refresh] {}", msg);
                self.refresh_log.push(msg);
            }
            Err(e) => {
                let msg = format!("feed_refresh_timeout aweme_id={} err={}", aweme_id, e);
                crate::logln!("[refresh] {}", msg);
                self.refresh_log.push(msg);
            }
        }
        self.submit_refresh_candidates(idx, &aweme_id, resume_us, feed_hit);
    }

    /// 已登录但本地头像 URL 为空（例如历史登录时 profile 拉取失败缓存了空串）时后台补拉资料。
    /// 不阻塞 UI 线程，60s 冷却防抖；拿到头像后更新内存并落盘 login.json，下一帧右上角自动显示真实头像。
    pub(super) fn poll_profile_backfill(&mut self) {
        let done = self.login_ui.profile_backfill.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(r) => Some(Some(r)),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(None),
        });
        if let Some(res) = done {
            self.login_ui.profile_backfill = None;
            self.login_ui.profile_backfill_last = Some(Instant::now());
            if let Some(Ok(p)) = res {
                if self.login_ui.logged_in && !self.login_ui.expired {
                    if !p.set_cookies.is_empty() {
                        let mut merged = 0usize;
                        for raw in &p.set_cookies {
                            if self.jar.apply_set_cookie(raw).is_some() {
                                merged += 1;
                            }
                        }
                        if merged > 0 {
                            crate::logln!("[login] profile backfill merged set-cookie count={}", merged);
                        }
                    }
                    let mut changed = false;
                    if !p.avatar_url.is_empty() {
                        let fresh_avatar = crate::imgcache::canonical_avatar_url(&p.avatar_url);
                        if !fresh_avatar.is_empty() && fresh_avatar != self.login_ui.user_avatar {
                            self.login_ui.user_avatar = fresh_avatar;
                            changed = true;
                        }
                    }
                    if (self.login_ui.user_name.is_empty() || self.login_ui.user_name == "抖音用户") && !p.nickname.is_empty() {
                        self.login_ui.user_name = p.nickname.clone();
                        changed = true;
                    }
                    if self.login_ui.user_unique.is_empty() && !p.unique_id.is_empty() {
                        self.login_ui.user_unique = p.unique_id.clone();
                        changed = true;
                    }
                    if self.login_ui.user_uid.is_empty() && !p.uid.is_empty() {
                        self.login_ui.user_uid = p.uid.clone();
                        changed = true;
                    }
                    if changed {
                        self.ui_dirty = true;
                        let cookies = self.jar.snapshot();
                        if !cookies.is_empty() {
                            let sess = crate::login::LoginSession {
                                cookies,
                                nickname: self.login_ui.user_name.clone(),
                                avatar_url: self.login_ui.user_avatar.clone(),
                                unique_id: self.login_ui.user_unique.clone(),
                                uid: self.login_ui.user_uid.clone(),
                                saved_unix: crate::login::now_s(),
                            };
                            let _ = crate::login::save_session(&self.opts.state_dir, &sess);
                        }
                        crate::logln!("[login] backfilled missing profile fields (avatar_present={})", !self.login_ui.user_avatar.is_empty());
                    }
                }
            }
        }
        let avatar_legacy_signed = self.login_ui.user_avatar.contains("-sign.") || self.login_ui.user_avatar.contains("x-expires=");
        let avatar_load_failed = !self.login_ui.user_avatar.is_empty() && crate::imgcache::avatar_recently_failed(&self.login_ui.user_avatar);
        let avatar_needs_backfill = self.login_ui.user_avatar.is_empty() || avatar_legacy_signed || avatar_load_failed;
        if !self.login_ui.logged_in || self.login_ui.expired || !avatar_needs_backfill || self.login_ui.profile_backfill.is_some() {
            return;
        }
        if let Some(t) = self.login_ui.profile_backfill_last {
            if t.elapsed() < Duration::from_secs(60) {
                return;
            }
        }
        let mut cookies = self.jar.snapshot();
        if cookies.is_empty() {
            cookies = self.login_ui.cookies.clone();
        }
        if !crate::login::has_session_cookie(&cookies) {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new().name("dy-profile-backfill".into()).spawn(move || {
            let r = crate::login::fetch_profile(&cookies).map_err(|e| format!("{e}"));
            let _ = tx.send(r);
        });
        if spawned.is_ok() {
            self.login_ui.profile_backfill = Some(rx);
            self.login_ui.profile_backfill_last = Some(Instant::now());
        }
    }

    pub(super) fn poll_session_health(&mut self) {
        let res = self.login_ui.expiry_check.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(v) => Some(Some(v)),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(None),
        });
        if let Some(r) = res {
            self.login_ui.expiry_check = None;
            let src = self.login_ui.expiry_src.clone();
            match r {
                Some((confirmed, set_cookies)) => {
                    if !set_cookies.is_empty() {
                        let mut merged = 0usize;
                        for raw in &set_cookies {
                            if self.jar.apply_set_cookie(raw).is_some() {
                                merged += 1;
                            }
                        }
                        if merged > 0 {
                            crate::logln!("[login] profile check merged set-cookie count={}", merged);
                        }
                    }
                    if confirmed {
                        if self.login_ui.logged_in && !self.login_ui.expired {
                            self.login_ui.expired = true;
                            self.login_ui.cookies = self.jar.snapshot();
                            self.ui_dirty = true;
                            crate::logln!("[login] session verified expired (profile/self status_code=8) at {}; re-login required", src);
                            self.log_ctl(&format!("\"ev\":\"session_expired\",\"src\":\"{}\"", src));
                        }
                    } else {
                        crate::logln!("[login] status_code=8 at {} was endpoint-local (profile/self still OK); session kept", src);
                    }
                }
                None => {
                    crate::logln!("[login] session verify worker ended unexpectedly; session kept");
                }
            }
        }
    }

    /// Persist `Set-Cookie` refreshes collected by the worker threads into login.json.
    pub(super) fn poll_session_cookies(&mut self) {
        if !(self.login_ui.logged_in && !self.login_ui.expired) {
            return;
        }
        let rev = self.jar.rev();
        if rev == self.cookie_rev_saved {
            return;
        }
        let now = Instant::now();
        if let Some(t) = self.last_cookie_persist {
            if now.duration_since(t) < Duration::from_secs(5) {
                return;
            }
        }
        let pairs = self.jar.snapshot();
        if pairs.is_empty() || !crate::login::has_session_cookie(&pairs) {
            return;
        }
        self.login_ui.cookies = pairs.clone();
        let sess = crate::login::LoginSession {
            cookies: pairs,
            nickname: self.login_ui.user_name.clone(),
            avatar_url: self.login_ui.user_avatar.clone(),
            unique_id: self.login_ui.user_unique.clone(),
            uid: self.login_ui.user_uid.clone(),
            saved_unix: crate::login::now_s(),
        };
        match crate::login::save_session(&self.opts.state_dir, &sess) {
            Ok(()) => {
                crate::logln!("[login] persisted Set-Cookie refresh to login.json (cookies={})", sess.cookies.len());
            }
            Err(e) => crate::logln!("[login] persist Set-Cookie refresh failed: {}", e),
        }
        self.cookie_rev_saved = rev;
        self.last_cookie_persist = Some(now);
    }

    pub(super) fn poll_login_events(&mut self) {
        if !self.login_ui.modal {
            return;
        }
        // Background login-finish result (profile fetch + DPAPI save done off the UI thread).
        enum PendingRes { Done(Result<crate::login::LoginSession, String>), Gone }
        let pending_res = self.login_ui.pending.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(r) => Some(PendingRes::Done(r)),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(PendingRes::Gone),
        });
        if let Some(pr) = pending_res {
            self.login_ui.pending = None;
            match pr {
                PendingRes::Done(Ok(sess)) => {
                    self.apply_login_session(sess, false);
                    self.login_ui.reset_qr();
                    self.login_ui.modal = false;
                    self.close_overlay(Overlay::AccountMenu);
                    self.login_ui.status.clear();
                    self.login_ui.status_bad = false;
                    self.toast = Some(("登录成功".into(), Instant::now()));
                    self.log_ctl("\"ev\":\"login_success\"");
                    self.log_ctl("\"ev\":\"login_modal\",\"open\":false");
                    // Re-fetch the current stream so the logged-in personalized recommendation
                    // (抖音推荐算法) takes effect immediately.
                    let src = self.feed_source.clone();
                    unsafe { self.switch_feed_source(src, "login_refresh"); }
                    self.ui_dirty = true;
                }
                PendingRes::Done(Err(e)) => {
                    self.login_ui.status = format!("登录成功，但保存凭据失败：{}", e);
                    self.login_ui.status_bad = true;
                    self.ui_dirty = true;
                }
                PendingRes::Gone => {
                    crate::logln!("[login] finish worker terminated unexpectedly");
                    self.login_ui.status = "登录收尾异常中断，请关闭弹窗后重试".to_string();
                    self.login_ui.status_bad = true;
                    self.ui_dirty = true;
                }
            }
            return;
        }
        let mut events = Vec::new();
        let mut cookie_result: Option<Result<Vec<(String, String)>, String>> = None;
        let mut cookie_req_err: Option<String> = None;
        let mut qr_result: Option<Result<crate::weblogin::QrState, String>> = None;
        let mut qr_req_err: Option<String> = None;
        let mut guard_result: Option<Result<Option<crate::guard::GuardMaterial>, String>> = None;
        let mut opened_secs = 0u64;
        let page_loaded_before = self.login_ui.page_loaded;
        if let Some(w) = self.login_ui.web.as_mut() {
            events = w.drain_events();
            // Async CookieManager.GetCookies: returns immediately, callback arrives via main loop pump.
            match w.start_cookie_poll() {
                Ok(_) => {}
                Err(e) => cookie_req_err = Some(e),
            }
            cookie_result = w.take_cookie_result();
            qr_result = w.take_qr_result();
            guard_result = w.take_guard_result();
            // 不再被 page_loaded 卡住：SPA 二次导航/部分资源跳转会把 page_loaded 短暂置 false；
            // request_qr_state 自带 200ms 节流、单在飞去重与 2s 回调超时自释放。
            if qr_result.is_none() {
                if let Err(e) = w.request_qr_state() {
                    qr_req_err = Some(e);
                }
            }
            if page_loaded_before && self.login_ui.guard_pending_cookies.is_some() {
                if let Err(e) = w.request_guard_state() {
                    crate::logln!("[login] guard state request failed: {}", e);
                }
            }
            opened_secs = w.opened_for().as_secs();
        }
        for ev in events {
            match ev {
                crate::weblogin::WebLoginEvent::PageStarted(host) => {
                    crate::logln!("[weblogin] page started host={}", host);
                    self.login_ui.page_loaded = false;
                    if !self.login_ui.status_bad && self.login_ui.qr.is_none() {
                        self.set_login_status("正在加载抖音官方登录页…", false);
                    }
                }
                crate::weblogin::WebLoginEvent::PageLoaded(host) => {
                    crate::logln!("[weblogin] page loaded host={}", host);
                    self.login_ui.page_loaded = true;
                    if !self.login_ui.verify && self.login_ui.qr.is_none() && !self.login_ui.qr_scanned {
                        self.set_login_status("正在获取官方登录二维码…", false);
                    }
                }
                crate::weblogin::WebLoginEvent::Blocked(host) => {
                    crate::logln!("[weblogin] navigation blocked: {}", host);
                    self.set_login_status(&format!("已拦截非官方页面：{}", host), true);
                }
            }
        }
        if let Some(e) = qr_req_err {
            self.login_ui.qr_err_count = self.login_ui.qr_err_count.saturating_add(1);
            let n = self.login_ui.qr_err_count;
            if n == 1 || n == 10 || n == 50 {
                crate::logln!("[login] qr state request failed (count={}): {}", n, e);
            }
        }
        if !self.login_ui.status_bad
            && opened_secs >= 25
            && self.login_ui.qr.is_none()
            && self.login_ui.status.contains("正在加载抖音官方登录页")
        {
            self.set_login_status("官方登录页加载较慢，可点击「刷新二维码」重新拉取", false);
        }
        if let Some(r) = qr_result {
            self.apply_qr_state(r);
        }
        self.tick_qr_refresh_watchdog();
        if let Some(e) = cookie_req_err {
            self.login_ui.cookie_err_count = self.login_ui.cookie_err_count.saturating_add(1);
            let n = self.login_ui.cookie_err_count;
            if n == 1 || n == 10 || n == 50 {
                crate::logln!("[login] cookie poll request failed (count={}): {}", n, e);
            }
        }
        match cookie_result {
            Some(Ok(cookies)) => {
                self.login_ui.cookie_err_count = 0;
                if crate::login::has_session_cookie(&cookies) {
                    if self.login_ui.guard_pending_cookies.is_some() {
                        // 正在等待 guard 素材：继续保留最新 Cookie 快照，不重复触发稳定判断。
                        self.login_ui.guard_pending_cookies = Some(cookies);
                    } else {
                        // The official page sets the final session cookies in several steps after QR
                        // confirmation (sessionid first, then msToken/UIFID/ttwid/web_sign_token...).
                        // Do NOT destroy WebView2 at the first sight of sessionid: wait until the
                        // cookie jar stops changing for ~1s (min 2.2s total, max 8s) so the saved
                        // snapshot is complete and stays valid without the browser.
                        let now = Instant::now();
                        let mut sig_src = String::new();
                        for (k, v) in &cookies {
                            sig_src.push_str(k);
                            sig_src.push('=');
                            sig_src.push_str(v);
                            sig_src.push(';');
                        }
                        let sig = fnv1a64(sig_src.as_bytes());
                        match self.login_ui.capture_at {
                            None => {
                                self.login_ui.capture_at = Some(now);
                                self.login_ui.capture_sig = sig;
                                self.login_ui.capture_stable_at = Some(now);
                                crate::logln!("[login] session cookie detected (count={}); waiting for official page to finish setting cookies", cookies.len());
                            }
                            Some(_) => {
                                if sig != self.login_ui.capture_sig {
                                    self.login_ui.capture_sig = sig;
                                    self.login_ui.capture_stable_at = Some(now);
                                }
                            }
                        }
                        let total = self.login_ui.capture_at.map(|t| now.duration_since(t).as_secs_f32()).unwrap_or(0.0);
                        let stable = self.login_ui.capture_stable_at.map(|t| now.duration_since(t).as_secs_f32()).unwrap_or(0.0);
                        if (total >= 2.2 && stable >= 1.0) || total >= 8.0 {
                            crate::logln!(
                                "[login] cookie jar stable after {:.1}s (cookies={}); capturing ticket-guard material before closing WebView2",
                                total,
                                cookies.len()
                            );
                            self.login_ui.guard_started_at = Some(now);
                            if let Some(w) = self.login_ui.web.as_mut() {
                                if let Err(e) = w.request_guard_state() {
                                    crate::logln!("[login] guard state request failed: {}", e);
                                }
                            }
                            self.login_ui.guard_pending_cookies = Some(cookies);
                        } else if self.login_ui.status != "已扫码，正在同步登录凭据…" {
                            self.set_login_status("已扫码，正在同步登录凭据…", false);
                        }
                    }
                }
            }
            Some(Err(e)) => {
                self.login_ui.cookie_err_count = self.login_ui.cookie_err_count.saturating_add(1);
                let n = self.login_ui.cookie_err_count;
                if n == 1 || n == 10 || n == 50 {
                    crate::logln!("[login] cookie poll failed (count={}): {}", n, e);
                }
                if n == 10 && !self.login_ui.status_bad {
                    self.login_ui.reset_qr();
                    self.set_login_status("读取登录状态失败，请关闭弹窗后重试", true);
                }
            }
            None => {}
        }
        // 登录收尾：等待 ticket-guard 素材（最多 2.5s；拿不到仍允许登录，后续隐藏刷新兜底）。
        if self.login_ui.guard_pending_cookies.is_some() {
            let mut finish: Option<(Vec<(String, String)>, Option<crate::guard::GuardMaterial>)> = None;
            match guard_result {
                Some(Ok(Some(m))) => {
                    let cookies = self.login_ui.guard_pending_cookies.take().unwrap_or_default();
                    crate::logln!("[login] ticket-guard material captured (ticket_len={} key_len={})", m.ticket.len(), m.private_key.len());
                    finish = Some((cookies, Some(m)));
                }
                Some(Ok(None)) => {}
                Some(Err(e)) => crate::logln!("[login] guard state read error: {}", e),
                None => {}
            }
            if finish.is_none()
                && self
                    .login_ui
                    .guard_started_at
                    .map(|t| t.elapsed() >= Duration::from_millis(2500))
                    .unwrap_or(false)
            {
                let cookies = self.login_ui.guard_pending_cookies.take().unwrap_or_default();
                crate::logln!("[login] guard capture timed out after 2.5s; continuing login without guard material");
                finish = Some((cookies, None));
            }
            if let Some((cookies, guard)) = finish {
                self.login_ui.guard_started_at = None;
                self.finish_web_login(cookies, guard);
            }
        }
    }

/// 统一隐藏页每帧驱动（替代原 poll_comment_reply_pf + poll_reply_page_fetch + 各子系统各自 pf.poll）：
    /// 1) 检测评论抽屉开合沿；2) 驱动回复预热；3) 统一 poll 一次并把 (job_id, 结果) 路由回各子系统；
    /// 4) 处理验证弹窗轮询；5) 执行挂起的回收；6) 派发写/IM/关注/回复等待队列；7) 空闲 TTL 销毁。
    pub(super) fn poll_hidden_page(&mut self) {
        // 评论抽屉关闭沿：起算 TTL 销毁计时并取消抽屉专属后台预热（在飞用户回复等其自然完成）。
        if self.prev_comments_open && !self.comments_open {
            self.on_comment_drawer_closed();
        }
        if self.comments_open {
            self.comments_closed_at = None;
            if self.reply_page_fetch.is_some() {
                self.hidden_page_comment_mode = true;
            }
        }
        self.prev_comments_open = self.comments_open;

        // 1) 预热调度（原 poll_comment_reply_pf 的静止预热时机：抽屉展开动画落地 + 停手 1.2s）
        self.tick_reply_prewarm();

        // 2) 统一 poll 唯一隐藏页：一次取回本帧所有完成事件，按 job_id 精确分发
        if self.reply_page_fetch.is_some() {
            let suspend = self.reply_page_fetch.as_ref()
                .map(|pf| pf.is_ready() && pf.is_idle() && self.follow_verify.is_none())
                .unwrap_or(false);
            let (events, fatal, create_err) = match self.reply_page_fetch.as_mut() {
                Some(pf) => {
                    pf.set_idle_suspended(suspend);
                    let ev = pf.poll();
                    let fatal = pf.take_fatal_error();
                    let create_err = pf.take_create_error();
                    (ev, fatal, create_err)
                }
                None => (Vec::new(), None, None),
            };
            if let Some(reason) = create_err {
                // 异步创建失败（环境/控制器/初始脚本失败或超时）：回收槽位并走现有降级路径。
                self.on_hidden_page_create_failed(reason);
            } else if let Some(reason) = fatal {
                // 页级错误（如 12s 加载超时）：整页回收，事件对应的归属由 on_page_job_lost 统一清理/重排。
                self.recycle_hidden_page(&reason);
            } else {
                for (job_id, res) in events {
                    self.handle_page_event(job_id, res);
                }
            }
        }

        // 3) 验证弹窗轮询（passport 脚本；官方拦截器流程的事件由统一分发处理）
        if self.follow_verify.is_some() {
            self.poll_follow_verify();
        }
        // 4) 执行挂起的整页回收（验证拦截/连续失败/验证取消等）
        if let Some(reason) = self.hidden_page_recycle_request.take() {
            self.recycle_hidden_page(&reason);
        }

        // 5) 派发等待中的工作：写队列 → IM → 关注延迟队列 → 回复任务/后台预热（各自内部再按优先级让位）
        self.drain_im_net_queue();
        self.poll_page_write_queue();
        self.kick_page_im_queue();
        self.poll_deferred_follows();
        self.kick_reply_work();

        // 6) 空闲 TTL 销毁：抽屉关闭后默认 60s，纯写页默认 20s；有在飞请求时等其完成，绝不带请求硬杀。
        self.maybe_destroy_idle_hidden_page();
    }

    fn poll_follow_verify(&mut self) {
        let timed_out = self
            .follow_verify
            .map(|t| t.elapsed() >= Duration::from_secs(300))
            .unwrap_or(false);
        if self.follow_verify_official {
            // 官方拦截器流程：验证弹窗在隐藏页内，原关注请求保持挂起；完成/失败事件由 poll_hidden_page 统一分发。
            if timed_out {
                self.cancel_follow_verify("身份验证超时，请重试");
            }
            return;
        }
        let res = match self.reply_page_fetch.as_mut() {
            Some(pf) => pf.poll_passport_verify(),
            None => crate::weblogin::PassportPoll::Failed("官方验证页已关闭".into()),
        };
        match res {
            crate::weblogin::PassportPoll::Pending => {
                if timed_out {
                    self.cancel_follow_verify("身份验证超时，请重试");
                }
            }
            crate::weblogin::PassportPoll::Passed => {
                if self.follow_verify_for_write {
                    self.resume_write_after_verify();
                } else {
                    self.resume_follow_after_verify();
                }
            }
            crate::weblogin::PassportPoll::Failed(e) => {
                self.cancel_follow_verify(&format!("身份验证未完成：{}", e));
            }
        }
    }

    pub(super) fn poll_follow_cookie_sync(&mut self) {
        let Some(deadline) = self.follow_cookie_sync_deadline else { return };
        let got;
        let poll_err;
        {
            let Some(pf) = self.reply_page_fetch.as_mut() else {
                self.follow_cookie_sync_deadline = None;
                return;
            };
            got = pf.take_cookie_result();
            poll_err = pf.start_cookie_poll().err();
        }
        if let Some(res) = got {
            match res {
                Ok(pairs) => self.merge_page_cookies(pairs),
                Err(e) => crate::logln!("[follow-verify] page cookie read failed: {}", e),
            }
        }
        if let Some(e) = poll_err {
            crate::logln!("[follow-verify] page cookie poll failed: {}", e);
            self.follow_cookie_sync_deadline = None;
            return;
        }
        if Instant::now() >= deadline {
            self.follow_cookie_sync_deadline = None;
        }
    }

    /// guard 自愈：处理刷新成功后的延迟重试队列，并周期探测 guard.json 缺失/失效，
    /// profile 在时自动刷新（退避 + 限次），profile 不在时给出明确的重新扫码提示。
    fn poll_guard_selfheal(&mut self) {
        if self.guard_refresh.is_none() {
            if let Some(due) = self.reply_guard_retry_at {
                if Instant::now() >= due {
                    self.reply_guard_retry_at = None;
                    self.reply_guard_retry_inflight = false;
                    let pending = std::mem::take(&mut self.reply_guard_pending);
                    let mut requeue_items: Vec<(usize, String, String, u64)> = Vec::new();
                    let mut fail_items: Vec<(String, String, &'static str)> = Vec::new();
                    for (idx, aid, cid, cursor) in pending {
                        let still_current = self.comments_for.as_deref() == Some(aid.as_str())
                            && self.comments.get(idx).map(|c| c.cid == cid && c.expanded).unwrap_or(false);
                        if !still_current {
                            continue;
                        }
                        if crate::guard::load_guard(&self.opts.state_dir).is_none() {
                            if self.reply_profile_ok() {
                                requeue_items.push((idx, aid.clone(), cid.clone(), cursor));
                            } else {
                                self.show_guard_relogin_prompt(Some(&cid), "retry-missing");
                            }
                            continue;
                        }
                        crate::logln!(
                            "[guard-selfheal] retrying pending reply after backoff delay cid={} cursor={}",
                            cid, cursor
                        );
                        self.request_comment_replies(idx, aid, cid, cursor);
                        self.ui_dirty = true;
                    }
                    if !requeue_items.is_empty() {
                        for (idx, aid, cid, cursor) in requeue_items {
                            self.queue_guard_pending(idx, aid.clone(), cid.clone(), cursor);
                            if !self.trigger_guard_refresh_for_reply("retry-missing") {
                                fail_items.push((aid, cid, "回复签名仍不可用，请点击重试"));
                            }
                        }
                        for (aid, cid, msg) in fail_items {
                            self.fail_reply_guard_row(&aid, &cid, msg);
                        }
                        // requeue 后保证 retry_at 非空：guard_refresh 在途时定时器分支由 guard_refresh.is_none() 门控不会误发，
                        // refresh 若提前结束/异常路径未改队列，定时器兜底确保 pending 项仍能继续派发。
                        if !self.reply_guard_pending.is_empty() {
                            self.reply_guard_retry_at = Some(Instant::now() + REPLY_GUARD_RETRY_BACKOFF);
                            self.reply_guard_retry_inflight = true;
                        }
                    }
                }
            }
        }

        if self.guard_refresh.is_some() {
            return;
        }
        if !self.login_ui.logged_in || self.login_ui.expired {
            return;
        }
        if self.login_ui.web.is_some() || self.login_ui.modal || self.follow_verify.is_some() {
            return;
        }
        let now = Instant::now();
        if let Some(at) = self.guard_probe_at {
            if now.saturating_duration_since(at) < GUARD_SELFHEAL_PROBE_INTERVAL {
                return;
            }
        }
        self.guard_probe_at = Some(now);
        let guard_ok = crate::guard::load_guard(&self.opts.state_dir).is_some();
        if guard_ok {
            if self.guard_selfheal_attempts > 0 || self.reply_guard_cooldown.is_some() || self.guard_relogin_notice_shown {
                crate::logln!("[guard-selfheal] guard.json valid; reset self-heal state");
            }
            self.guard_selfheal_attempts = 0;
            self.reply_guard_cooldown = None;
            self.guard_relogin_notice_shown = false;
            return;
        }
        if !crate::weblogin::profile_dir(&self.opts.state_dir).exists() {
            if !self.guard_relogin_notice_shown {
                self.show_guard_relogin_prompt(None, "proactive-probe");
            }
            return;
        }
        if self.reply_guard_cooldown.map(|t| now < t).unwrap_or(false) {
            return;
        }
        if self.guard_selfheal_attempts >= GUARD_SELFHEAL_MAX_ATTEMPTS {
            return;
        }
        let attempt = self.guard_selfheal_attempts + 1;
        crate::logln!(
            "[guard-selfheal] guard.json missing/invalid; persistent profile present; starting auto refresh attempt={}/{}",
            attempt, GUARD_SELFHEAL_MAX_ATTEMPTS
        );
        match self.start_guard_refresh() {
            Ok(()) => {
                self.guard_selfheal_attempts = attempt;
                self.guard_relogin_notice_shown = false;
            }
            Err(e) => {
                crate::logln!(
                    "[guard-selfheal] auto refresh start failed attempt={}/{}: {}",
                    attempt, GUARD_SELFHEAL_MAX_ATTEMPTS, e.chars().take(160).collect::<String>()
                );
                self.guard_selfheal_attempts = attempt;
                self.reply_guard_cooldown = Some(now + guard_refresh_backoff(attempt));
            }
        }
    }

    pub(super) fn poll_guard_refresh(&mut self) {
        let status = match self.guard_refresh.as_mut() {
            Some(gr) => Some(gr.poll()),
            None => None,
        };
        if let Some(status) = status {
            match status {
                crate::weblogin::GuardPoll::Pending => {}
                crate::weblogin::GuardPoll::Ready(mat) => {
                    if let Some(mut gr) = self.guard_refresh.take() {
                        gr.destroy();
                    }
                    match crate::guard::save_guard(&self.opts.state_dir, &mat) {
                        Ok(()) => {
                            crate::logln!("[guard-refresh] guard material saved (DPAPI); reloading comment worker signer");
                            self.reload_guard_workers();
                            self.guard_selfheal_attempts = 0;
                            self.reply_guard_cooldown = None;
                            self.guard_relogin_notice_shown = false;
                            if !self.reply_guard_pending.is_empty() {
                                self.reply_guard_retry_inflight = true;
                                self.reply_guard_retry_at = Some(Instant::now() + REPLY_GUARD_RETRY_BACKOFF);
                                crate::logln!(
                                    "[guard-refresh] guard refreshed; pending replies scheduled retry after {}ms count={}",
                                    REPLY_GUARD_RETRY_BACKOFF.as_millis(),
                                    self.reply_guard_pending.len()
                                );
                            } else {
                                self.reply_guard_retry_inflight = false;
                                self.reply_guard_retry_at = None;
                            }
                        }
                        Err(e) => {
                            crate::logln!("[guard-refresh] save guard failed: {}", e);
                            self.fail_guard_refresh(format!("save guard failed: {}", e));
                        }
                    }
                }
                crate::weblogin::GuardPoll::Failed(reason) => {
                    if let Some(mut gr) = self.guard_refresh.take() {
                        gr.destroy();
                    }
                    crate::logln!("[guard-refresh] failed: {}", reason);
                    self.fail_guard_refresh(reason);
                }
            }
        }
        self.poll_guard_selfheal();
    }

    pub(super) fn poll_watch_later(&mut self) {
        let res = match &self.watch_later_rx {
            Some((_, rx)) => rx.try_recv(),
            None => return,
        };
        let r = match res {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.watch_later_rx = None;
                return;
            }
        };
        self.watch_later_rx = None;
        match r {
            Ok(_) => {
                self.toast_msg("已添加到稍后再看");
                self.log_ctl("\"ev\":\"watch_later\",\"ok\":1");
            }
            Err(e) => {
                let short: String = e.chars().take(120).collect();
                crate::logln!("[watchlater] failed err={}", short);
                self.toast_msg("添加稍后再看失败");
                self.log_ctl("\"ev\":\"watch_later\",\"ok\":0");
            }
        }
    }

    pub(super) fn poll_unread(&mut self) {
        if !self.login_ui.logged_in {
            let changed = self.unread_notices != 0 || self.unread_messages != 0;
            self.unread_notices = 0;
            self.unread_messages = 0;
            self.unread_rx = None;
            self.unread_next_notices = None;
            self.unread_next_messages = None;
            self.unread_notice_fails = 0;
            self.unread_message_fails = 0;
            self.unread_message_paused = false;
            if changed {
                self.ui_dirty = true;
            }
            return;
        }
        let now = Instant::now();
        if let Some((task, rx)) = self.unread_rx.take() {
            match rx.try_recv() {
                Ok(Ok(n)) => self.unread_done_ok(task, n, now),
                Ok(Err(e)) => self.unread_done_err(task, e, now),
                Err(mpsc::TryRecvError::Empty) => {
                    self.unread_rx = Some((task, rx));
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.unread_done_err(task, "后台线程已停止".into(), now);
                }
            }
        }
        // 消息面板打开期间由 FetchChats 负责刷新，后台私信轮询让路并顺延到关闭面板之后。
        if self.side_panel == ui::PANEL_MESSAGES && !self.unread_message_paused {
            self.unread_next_messages = Some(now + im_unread::unread_message_interval());
        }
        if self.unread_rx.is_some() {
            return;
        }
        let messages_allowed = !self.unread_message_paused && self.side_panel != ui::PANEL_MESSAGES;
        let both_due = messages_allowed
            && self.unread_next_notices.map(|t| now >= t).unwrap_or(true)
            && self.unread_next_messages.map(|t| now >= t).unwrap_or(true);
        if let Some(task) = im_unread::unread_next_task(now, self.unread_next_notices, self.unread_next_messages, messages_allowed) {
            self.launch_unread_task(task, now);
            if both_due {
                let other = match task {
                    UnreadTask::Notices => UnreadTask::Messages,
                    UnreadTask::Messages => UnreadTask::Notices,
                };
                let stagger = Duration::from_secs(3 + im_unread::unread_jitter_secs(5));
                self.schedule_unread_retry(other, now, stagger);
            }
        }
    }

    pub(super) fn poll_follow_live(&mut self) {
        let res = match &self.follow_live_rx {
            Some(rx) => match rx.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("follow live worker disconnected".into())),
            },
            None => None,
        };
        if let Some(r) = res {
            self.follow_live_rx = None;
            match r {
                Ok(entries) => {
                    self.follow_live.clear();
                    self.follow_live_items.clear();
                    let mut live_ui = Vec::new();
                    let mut live_items = Vec::new();
                    for e in entries {
                        if let Some(item) = VideoItem::from_value(&e.item) {
                            live_ui.push(ui::FollowLiveUi { nickname: e.nickname, avatar: e.avatar, badge: e.badge });
                            live_items.push(item);
                        }
                    }
                    self.follow_live = live_ui;
                    self.follow_live_items = live_items;
                    if self.follow_page.open {
                        self.sync_follow_live_preview_items();
                    }
                    self.follow_live_last_at = Some(Instant::now());
                    self.follow_live_error_at = None;
                    crate::logln!("[followlive] ready n={}", self.follow_live.len());
                    self.ui_dirty = true;
                }
                Err(e) => {
                    self.follow_live_error_at = Some(Instant::now());
                    let trunc: String = e.chars().take(120).collect();
                    crate::logln!("[followlive] unavailable err={}", trunc);
                }
            }
        }
        let logged = self.login_ui.logged_in && !self.login_ui.expired;
        if !logged {
            if !self.follow_live.is_empty() {
                self.follow_live.clear();
                self.follow_live_items.clear();
                self.ui_dirty = true;
            }
            return;
        }
        if self.follow_live_rx.is_some() {
            return;
        }
        let now = Instant::now();
        let due = if let Some(t) = self.follow_live_error_at {
            now.duration_since(t).as_secs() >= 20
        } else if let Some(t) = self.follow_live_last_at {
            now.duration_since(t).as_secs() >= 60
        } else {
            true
        };
        if due {
            let (tx, rx) = mpsc::channel();
            if self.cmd_tx.send(FeedCmd::FetchFollowLive { reply: tx }).is_ok() {
                self.follow_live_rx = Some(rx);
            }
        }
    }

    /// 写队列每帧驱动：超时清理 → 可选空闲预热 → 取下一个写任务发起（最高优先级，不要求页面空闲）。
    fn poll_page_write_queue(&mut self) {
        // 1) 排队超过 30s 仍未发出的请求（例如一直卡在其它弹窗/凭证刷新）超时提示并清理。
        let expired: Vec<u64> = self
            .write_job_meta
            .iter()
            .filter(|(_, m)| m.enqueued_at.elapsed() >= Duration::from_secs(30))
            .map(|(id, _)| *id)
            .collect();
        if !expired.is_empty() {
            for id in expired {
                let meta = self.write_job_meta.remove(&id);
                self.write_sched.remove_by_id(id);
                // 排队超时从未真正发出请求：若乐观 UI 仍是本次意图则回滚到 confirmed 基线，避免爱心/收藏亮着实际未生效。
                if let Some(m) = meta {
                    match m.ctx {
                        ActionCtx::Like { aweme_id, on } if self.liked.contains(&aweme_id) == on => {
                            let key = crate::write_queue::WriteKey::VideoLike(aweme_id.clone());
                            let base = self.write_sched.confirmed(&key).unwrap_or(!on);
                            self.set_video_liked_ui(&aweme_id, base);
                        }
                        ActionCtx::Collect { aweme_id, on } if self.collected.contains(&aweme_id) == on => {
                            let key = crate::write_queue::WriteKey::VideoCollect(aweme_id.clone());
                            let base = self.write_sched.confirmed(&key).unwrap_or(!on);
                            self.set_video_collected_ui(&aweme_id, base);
                        }
                        _ => {}
                    }
                }
            }
            self.toast_msg("操作排队超时，请重试");
            self.ui_dirty = true;
        }

        // 2) 默认关闭空闲预热：避免启动/登录后无写操作就拉起整套 WebView2 子进程并驻留大量内存。
        //    首次点赞/评论/收藏/IM 等真实需求触发时再按需创建；排障可设 RUSTDY_WRITE_PREWARM=1 恢复预热。
        let prewarm_opt_in = std::env::var("RUSTDY_WRITE_PREWARM").map(|v| v.trim() == "1").unwrap_or(false);
        if prewarm_opt_in
            && self.write_sched.is_empty()
            && !self.write_prewarm_done
            && Instant::now() >= self.write_prewarm_not_before
            && self.reply_page_fetch.is_none()
            && !self.page_writes_blocked()
            && self.can_use_page_writes()
        {
            self.write_prewarm_done = true;
            match self.open_hidden_page() {
                Ok(()) => crate::logln!("[write-page] prewarming idle hidden official page"),
                Err(e) => crate::logln!("[write-page] prewarm skipped: {}", e.chars().take(120).collect::<String>()),
            }
        }

        // 3) 从优先级队列取出下一个写任务并在共享隐藏页发起（单在飞写槽，不与另一写任务并发；可与回复/IM 并行）。
        if !self.write_sched.is_empty() && !self.page_writes_blocked() && self.active_write_job.is_none() {
            self.try_start_next_page_write();
        }
    }

    fn poll_deferred_follows(&mut self) {
        if self.deferred_follows.is_empty() {
            return;
        }
        // 清理过期延迟关注（>35s），回滚乐观状态并提示。
        let now = Instant::now();
        let mut i = 0;
        while i < self.deferred_follows.len() {
            if now.duration_since(self.deferred_follows[i].enqueued_at) >= Duration::from_secs(35) {
                let d = self.deferred_follows.remove(i).unwrap();
                self.finish_follow_page(d.key, d.on, Err("关注请求排队超时，请重试".into()));
            } else {
                i += 1;
            }
        }
        // 统一隐藏页并发多 job：关注只等「前一个关注/验证/登录/凭证刷新」让路，不再等写队列排空或页面空闲。
        if self.deferred_follows.is_empty()
            || self.follow_page_pending.is_some()
            || self.page_writes_blocked()
        {
            return;
        }
        if let Some(t) = self.last_follow_at {
            if t.elapsed() < Duration::from_millis(1200) {
                return;
            }
        }
        let Some(d) = self.deferred_follows.pop_front() else { return };
        if let Err(e) = self.start_follow_page_request_now(&d.uid, d.on, d.key.clone()) {
            crate::logln!("[follow-page] deferred start failed: {}", e.chars().take(120).collect::<String>());
            self.finish_follow_page(d.key, d.on, Err(e));
        }
    }

    pub(super) fn poll_download(&mut self) {
        let Some(rx) = self.download_rx.take() else { return };
        match rx.try_recv() {
            Ok(Ok(path)) => {
                crate::logln!("[download] ok path={}", path);
                self.toast_msg("视频已下载完成");
                self.log_ctl("\"ev\":\"download_ok\"");
            }
            Ok(Err(e)) => {
                crate::logln!("[download] failed: {}", e);
                self.toast_msg(&format!("下载失败：{}", e.chars().take(28).collect::<String>()));
                self.log_ctl("\"ev\":\"download_failed\"");
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => self.download_rx = Some(rx),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.toast_msg("下载任务已中断");
            }
        }
    }

    pub(super) fn poll_ext_follows(&mut self) {
        let mut changed = false;
        for idx in 0..2 {
            let got = match self.ext_follow_rx[idx].as_ref().map(|rx| rx.try_recv()) {
                None => continue,
                Some(Ok(v)) => Some(Some(v)),
                Some(Err(std::sync::mpsc::TryRecvError::Empty)) => continue,
                Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => Some(None),
            };
            self.ext_follow_rx[idx] = None;
            let platform = idx + 1;
            let Some(Some((gen, req_uid, res))) = got else { continue };
            if gen != self.ext_follow_gen[idx] {
                continue;
            }
            self.ext_follow_last_at[idx] = Some(Instant::now());
            match res {
                Ok(page) => {
                    let set_count = page.set_cookies.len();
                    let mut cookie_merged = false;
                    if !page.set_cookies.is_empty() {
                        let slot = if platform == 1 {
                            self.account_store.bilibili.as_mut()
                        } else {
                            self.account_store.douyu.as_mut()
                        };
                        if let Some(acc) = slot {
                            if acc.uid == req_uid {
                                let merged = crate::accounts::merge_set_cookies(&acc.cookie, &page.set_cookies, &[]);
                                if merged != acc.cookie {
                                    acc.cookie = merged;
                                    cookie_merged = true;
                                }
                            }
                        }
                    }
                    if cookie_merged {
                        self.save_account_store();
                        crate::logln!("[live_follow] merged set-cookie platform={} count={}", platform, set_count);
                    }
                    let rooms = page.rooms;
                    let n = rooms.len();
                    let rows = rooms
                        .iter()
                        .map(|r| ui::FollowLiveUi { nickname: r.nickname.clone(), avatar: r.avatar.clone(), badge: String::new() })
                        .collect();
                    self.ext_follows[idx] = ExtPlatformFollow { platform, logged_in: true, rows, rooms };
                    self.ext_follow_error_at[idx] = None;
                    changed = true;
                    crate::logln!("[live_follow] loaded platform={} n={}", platform, n);
                }
                Err(err) => {
                    self.ext_follow_error_at[idx] = Some(Instant::now());
                    crate::logln!(
                        "[live_follow] failed platform={} auth_expired={} msg={}",
                        platform,
                        err.auth_expired,
                        err.message.chars().take(80).collect::<String>()
                    );
                    if err.auth_expired {
                        let had = if platform == 1 { self.account_store.bilibili.is_some() } else { self.account_store.douyu.is_some() };
                        if had {
                            self.account_expired[platform] = true;
                            self.refresh_account_rows();
                            self.toast_msg(&format!("{}登录态已过期，请重新登录", crate::accounts::ACCOUNT_LABELS[platform]));
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed {
            self.ui_dirty = true;
        }
    }

    pub(super) fn poll_douyin_rank(&mut self) {
        let res = {
            let Some(l) = self.live_room.as_ref().filter(|l| l.platform == "douyin") else { return };
            let Some(rx) = l.douyin_rank_rx.as_ref() else { return };
            match rx.try_recv() {
                Ok(r) => r,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => Err("rank request cancelled".into()),
            }
        };
        let pending_login = self.live_room.as_ref().map(|l| l.rank_pending_login).unwrap_or(false);
        let can_login = self.login_ui.logged_in && !self.login_ui.expired;
        let ctl_evt: Option<String>;
        let mut fallback_login: Option<String> = None;
        {
            let Some(l) = self.live_room.as_mut() else { return };
            if l.platform != "douyin" {
                return;
            }
            l.douyin_rank_rx = None;
            l.rank_pending = false;
            l.rank_pending_login = false;
            let room_id = l.room_id.clone();
            let mode = if pending_login { "login" } else { "guest" };
            match res {
                Ok(ranks) => {
                    let mut top: Vec<crate::live::AudienceRank> = ranks.into_iter().filter(|r| !r.nickname.trim().is_empty()).collect();
                    top.sort_by_key(|r| if r.rank == 0 { u64::MAX } else { r.rank });
                    top.truncate(3);
                    let nonzero = top.iter().filter(|r| r.score > 0).count();
                    if !pending_login && nonzero == 0 && can_login && !room_id.is_empty() {
                        l.ranks.clear();
                        l.rank_next_refresh = None;
                        l.rank_use_login = true;
                        crate::logln!(
                            "[live_ranks] guest masked platform=douyin room={} count={} nonzero=0 fallback=login",
                            room_id,
                            top.len()
                        );
                        fallback_login = Some(room_id);
                        ctl_evt = Some("\"ev\":\"live_rank_guest_masked\",\"platform\":\"douyin\",\"fallback\":\"login\"".into());
                    } else if !pending_login && nonzero == 0 {
                        l.ranks.clear();
                        l.rank_next_refresh = Some(Instant::now() + Duration::from_secs(LIVE_RANK_REFRESH_SECS));
                        crate::logln!(
                            "[live_ranks] apply platform=douyin room={} source=api count=0 nonzero=0 mode=guest next_refresh_s={} placeholder=1 reason=guest_masked",
                            room_id,
                            LIVE_RANK_REFRESH_SECS
                        );
                        ctl_evt = Some("\"ev\":\"live_rank_placeholder\",\"platform\":\"douyin\",\"reason\":\"guest_masked\"".into());
                    } else {
                        if pending_login {
                            l.rank_use_login = true;
                        }
                        l.ranks = top;
                        l.rank_next_refresh = Some(Instant::now() + Duration::from_secs(LIVE_RANK_REFRESH_SECS));
                        crate::logln!(
                            "[live_ranks] apply platform=douyin room={} source=api count={} nonzero={} mode={} next_refresh_s={}",
                            room_id,
                            l.ranks.len(),
                            nonzero,
                            mode,
                            LIVE_RANK_REFRESH_SECS
                        );
                        ctl_evt = Some(format!(
                            "\"ev\":\"live_rank_ok\",\"platform\":\"douyin\",\"mode\":\"{}\",\"count\":{}",
                            mode,
                            l.ranks.len()
                        ));
                    }
                }
                Err(e) => {
                    l.ranks.clear();
                    l.rank_next_refresh = None;
                    crate::logln!(
                        "[live_ranks] err platform=douyin room={} retry=0 mode={} err={}",
                        room_id,
                        mode,
                        e.chars().take(120).collect::<String>()
                    );
                    ctl_evt = Some(format!("\"ev\":\"live_rank_err\",\"platform\":\"douyin\",\"mode\":\"{}\",\"retry\":0", mode));
                }
            }
        }
        if let Some(evt) = ctl_evt {
            self.log_ctl(&evt);
        }
        if let Some(room_id) = fallback_login {
            self.request_douyin_rank(&room_id, "login_fallback", true);
        }
        self.ui_dirty = true;
    }

    pub(super) fn poll_ext_danmu(&mut self, cw: f32, ch: f32) {
        let info = self.live_room.as_ref().and_then(|l| {
            let shared = l.ext_danmu.clone()?;
            Some((shared, l.platform.clone(), l.room_id.clone(), l.ext_uid.clone()))
        });
        let Some((shared, plat, rid, uid)) = info else { return };
        let account_updates = shared.take_bili_updates();
        self.apply_danmu_account_updates(account_updates);
        let chats = shared.take_chats();
        let online = shared.online();
        let connected = shared.connected();
        let gave_up = shared.gave_up();
        let mut dirty = false;
        let mut dropped: Vec<LiveChatLine> = Vec::new();
        let mut gave_up_now = false;
        if let Some(l) = self.live_room.as_mut() {
            if !gave_up {
                if let Some(v) = online {
                    if v > 0 {
                        if l.online != v {
                            l.online = v;
                            dirty = true;
                        }
                        l.danmu_online_locked = true;
                    }
                }
            }
            if l.connected != connected {
                l.connected = connected;
                dirty = true;
            }
            if gave_up && !l.ext_danmu_gave_up {
                l.ext_danmu_gave_up = true;
                dirty = true;
                gave_up_now = true;
            }
            let dm_on = self.danmaku_on;
            let (chat_dirty, mut chat_dropped) = apply_ext_danmu_chats(l, chats, dm_on);
            dirty |= chat_dirty;
            dropped.append(&mut chat_dropped);
        }
        if gave_up_now {
            self.live_sel = None;
            if let Some(l) = self.live_room.as_mut() {
                l.danmu_online_locked = false;
            }
            self.live_viewers.request(&plat, &rid, &uid);
        }
        for old in &dropped {
            self.live_chat_on_pop(cw, ch, old);
        }
        if dirty {
            if let Some(l) = self.live_room.as_mut() {
                l.ui_dirty_pending = true;
            }
        }
    }

    pub(super) fn poll_mine(&mut self) {
        if let Some(rx) = self.mine.profile_rx.take() {
            match rx.try_recv() {
                Ok(Ok(p)) => {
                    let mut p = p;
                    if p.nickname.is_empty() {
                        p.nickname = self.login_ui.user_name.clone();
                    }
                    if p.avatar.is_empty() {
                        p.avatar = self.login_ui.user_avatar.clone();
                    }
                    if p.unique_id.is_empty() {
                        p.unique_id = self.login_ui.user_unique.clone();
                    }
                    self.mine.profile = Some(p);
                    self.mine.profile_loading = false;
                    self.ui_dirty = true;
                }
                Ok(Err(e)) => {
                    self.mine.profile_loading = false;
                    crate::logln!("[mine] profile failed: {}", e.chars().take(120).collect::<String>());
                    self.ui_dirty = true;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.mine.profile_rx = Some(rx);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.mine.profile_loading = false;
                }
            }
        }
        // 加载状态机/封面回填期间保持刷新（转圈 → 骨架 → 元数据先行 → 封面逐张回填）
        if self.mine.open {
            if let Some(t) = self.mine.load_started {
                if t.elapsed() < Duration::from_millis(700) {
                    self.ui_dirty = true;
                }
            }
            if let Some(t) = self.mine.loaded_at {
                if t.elapsed() < Duration::from_millis(720) {
                    self.ui_dirty = true;
                } else {
                    self.mine.loaded_at = None;
                }
            }
        }
        let Some(rx) = self.mine.rx.take() else { return };
        match rx.try_recv() {
            Ok(Ok((items, next_cursor, has_more))) => {
                let before = self.mine.items.len();
                for v in items {
                    let aid = v.get("aweme_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    if aid.is_empty() || self.mine.items.iter().any(|x| x.aweme_id == aid) {
                        continue;
                    }
                    self.mine.items.push(ui::MineItemUi {
                        aweme_id: aid,
                        desc: v.get("desc").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        author: v.get("author").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        cover: v.get("cover").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        digg: v.get("digg_count").and_then(|x| x.as_u64()).unwrap_or(0),
                        duration_ms: v.get("duration_ms").and_then(|x| x.as_i64()).unwrap_or(0),
                        pinned: v.get("is_top").and_then(|x| x.as_i64()).unwrap_or(0) != 0,
                        is_images: v.get("aweme_type").and_then(|x| x.as_i64()).unwrap_or(0) == 68,
                        create_time: v.get("create_time").and_then(|x| x.as_i64()).unwrap_or(0),
                    });
                }
                self.mine.cursor = next_cursor;
                self.mine.has_more = has_more;
                self.mine.loading = false;
                self.mine.loading_more = false;
                self.mine.error = None;
                if before == 0 {
                    self.mine.loaded_at = Some(Instant::now());
                }
                // 清理已不在列表中的勾选
                let ids: Vec<String> = self.mine.items.iter().map(|x| x.aweme_id.clone()).collect();
                self.mine.selected.retain(|id| ids.contains(id));
                if self.mine.tab == 0 {
                    if let Some(p) = self.mine.profile.as_mut() {
                        if self.mine.items.len() as u64 > p.aweme_count {
                            p.aweme_count = self.mine.items.len() as u64;
                        }
                    }
                }
                crate::logln!(
                    "[mine] loaded tab={} total={} (+{}) has_more={} cursor={}",
                    self.mine.tab, self.mine.items.len(), self.mine.items.len() - before, has_more, next_cursor
                );
                self.log_ctl(&format!(
                    "\"ev\":\"mine_loaded\",\"tab\":{},\"count\":{},\"more\":{}",
                    self.mine.tab, self.mine.items.len(), has_more
                ));
            }
            Ok(Err(e)) => {
                self.mine.loading = false;
                self.mine.loading_more = false;
                self.mine.loaded_at = None;
                let trunc: String = e.chars().take(200).collect();
                crate::logln!("[mine] load failed tab={} cursor={}: {}", self.mine.tab, self.mine.cursor, trunc);
                self.log_ctl(&format!("\"ev\":\"mine_error\",\"tab\":{}", self.mine.tab));
                if is_session_expired_err(&e) {
                    self.mark_session_expired("mine");
                    self.mine.error = Some("登录已过期，请重新登录".into());
                } else {
                    self.mine.error = Some(e);
                }
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.mine.rx = Some(rx);
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.mine.loading = false;
                self.mine.loading_more = false;
                self.mine.error = Some("后台线程已停止".into());
            }
        }
        self.ui_dirty = true;
    }

    pub(super) fn poll_search_hot(&mut self) {
        let Some(rx) = self.search_hot_rx.take() else { return };
        match rx.try_recv() {
            Ok(Ok(list)) => {
                if !list.is_empty() {
                    self.search_hot = list;
                    self.search_hot_at = Some(Instant::now());
                    self.ui_dirty = true;
                    crate::logln!("[search] hot n={}", self.search_hot.len());
                }
            }
            Ok(Err(e)) => crate::logln!("[search] hot failed: {}", e),
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.search_hot_rx = Some(rx);
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
        }
    }

    /// 读取联想结果并在防抖到期后派发新请求。旧请求的结果通过序号丢弃。
pub(super) fn poll_search_suggest(&mut self) {
        // 先轮询「为当前搜索词补充的分类胶囊联想」回包（与输入框是否聚焦无关）
        if let Some((kw, rx)) = self.search_chip_sug_rx.as_ref() {
            match rx.try_recv() {
                Ok(Ok(list)) => {
                    let kw = kw.clone();
                    self.search_chip_sug_rx = None;
                    let still_here = self.search_kw_last == kw
                        && self.search_text.trim() == kw
                        && matches!(self.feed_source, feed::FeedSource::Search(_, _))
                        && self.search_chip_active == 0;
                    if still_here && !list.is_empty() {
                        self.search_chips = build_search_chips(&kw, &kw, &list);
                        self.ui_dirty = true;
                    }
                }
                Ok(Err(_)) => { self.search_chip_sug_rx = None; }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => { self.search_chip_sug_rx = None; }
            }
        }

        enum SugRes {
            Empty,
            Done(u64, String, Result<Vec<String>, String>),
            Gone(u64),
        }
        let res = match self.search_sug_rx.as_ref() {
            None => SugRes::Empty,
            Some((seq, kw, rx)) => match rx.try_recv() {
                Ok(r) => SugRes::Done(*seq, kw.clone(), r),
                Err(std::sync::mpsc::TryRecvError::Empty) => SugRes::Empty,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => SugRes::Gone(*seq),
            },
        };
        match res {
            SugRes::Empty => {}
            SugRes::Gone(seq) => {
                self.search_sug_rx = None;
                if seq == self.search_sug_seq {
                    self.search_sug_loading = false;
                }
            }
            SugRes::Done(seq, kw, r) => {
                self.search_sug_rx = None;
                if seq == self.search_sug_seq && self.focused(ui::InputFieldId::Search) && kw == self.search_text.trim() {
                    match r {
                        Ok(list) => {
                            self.search_sugs_kw = kw.clone();
                            self.search_sugs = list;
                            self.search_sug_sel = None;
                            self.ui_dirty = true;
                        }
                        Err(e) => {
                            crate::logln!("[search] suggest failed: {}", e);
                        }
                    }
                    self.search_sug_loading = false;
                }
            }
        }
        if !self.focused(ui::InputFieldId::Search) {
            return;
        }
        let now = Instant::now();
        if let Some(due) = self.search_sug_due {
            if now >= due {
                self.search_sug_due = None;
                let kw = self.search_text.trim().to_string();
                if kw.is_empty() {
                    self.clear_suggest();
                    return;
                }
                self.search_sug_seq = self.search_sug_seq.wrapping_add(1);
                let seq = self.search_sug_seq;
                let (tx, rx) = mpsc::channel();
                // 发往 cmt_tx（comment-worker 支持 FetchSuggest），不再占用 feed-worker 主队列
                if self.cmt_tx.send(FeedCmd::FetchSuggest { keyword: kw.clone(), reply: tx }).is_ok() {
                    self.search_sug_rx = Some((seq, kw, rx));
                } else {
                    self.search_sug_loading = false;
                }
            }
        }
    }

    pub(super) fn poll_live_search(&mut self) {
        let mut done: Option<Result<feed::LiveSearchPage, String>> = None;
        if let Some(rx) = self.search_live_rx.as_ref() {
            match rx.try_recv() {
                Ok(r) => done = Some(r),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    done = Some(Err("直播搜索通道中断".into()));
                }
            }
        }
        if let Some(res) = done {
            self.search_live_rx = None;
            self.search_live_loading = false;
            match res {
                Ok(page) => {

                    let mut added = 0usize;
                    for v in &page.items {
                        let vid = v.get("live_room_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        if vid.is_empty() { continue; }
                        if self.search_live_videos.iter().any(|it| it.live_room_id == vid) { continue; }
                        if let Some(item) = VideoItem::from_value(v) {
                            self.search_live_videos.push(item);
                            added += 1;
                        }
                    }
                    self.search_live_has_more = page.has_more && !page.items.is_empty();
                    if page.next_offset > self.search_live_offset {
                        self.search_live_offset = page.next_offset;
                    } else if added > 0 {
                        self.search_live_offset += added as i64;
                    }
                    if !page.search_id.is_empty() {
                        self.search_live_sid = page.search_id;
                    }
                    self.search_live_for = self.search_kw_last.clone();
                    self.search_live_error = None;
                    self.log_ctl(&format!("\"ev\":\"live_search_resp\",\"added\":{},\"total\":{},\"has_more\":{},\"offset\":{}", added, self.search_live_videos.len(), self.search_live_has_more, self.search_live_offset));
                    crate::logln!("[search] live ok added={} total={} more={} offset={}", added, self.search_live_videos.len(), self.search_live_has_more, self.search_live_offset);
                }
                Err(e) => {
                    crate::logln!("[search] live failed: {}", e.chars().take(100).collect::<String>());
                    self.log_ctl(&format!("\"ev\":\"live_search_err\",\"msg\":\"{}\"", e.chars().take(40).collect::<String>().replace('"', "'")));
                    self.search_live_error = Some(format!("直播搜索失败：{}", e.chars().take(40).collect::<String>()));
                }
            }
            self.ui_dirty = true;
        }
    }

    pub(super) fn poll_search_home_profile(&mut self) {
        let mut done: Option<Result<Value, String>> = None;
        if let Some(rx) = self.search_home_profile_rx.as_ref() {
            match rx.try_recv() {
                Ok(r) => done = Some(r),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    done = Some(Err("用户资料请求中断".into()));
                }
            }
        }
        if let Some(res) = done {
            self.search_home_profile_rx = None;
            if let Some(h) = self.search_user_home.as_mut() {
                h.profile_loading = false;
                match res {
                    Ok(v) => {
                        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
                        let n = s("nickname"); if !n.is_empty() { h.nickname = n; }
                        let a = s("avatar"); if !a.is_empty() { h.avatar = a; }
                        let u = s("unique_id"); if !u.is_empty() { h.unique_id = u; }
                        let sig = s("signature"); if !sig.is_empty() { h.signature = sig; }
                        let vf = s("custom_verify"); if !vf.is_empty() { h.verify = vf; }
                        let ip = s("ip_location"); if !ip.is_empty() { h.ip_location = ip; }
                        if let Some(x) = v.get("follower_count").and_then(|x| x.as_u64()) { h.fans = x; }
                        if let Some(x) = v.get("following_count").and_then(|x| x.as_u64()) { h.following = x; }
                        if let Some(x) = v.get("total_favorited").and_then(|x| x.as_u64()) { h.likes = x; }
                        if let Some(x) = v.get("aweme_count").and_then(|x| x.as_u64()) { h.aweme_count = x; }
                        crate::logln!("[search] user profile ok nick={} fans={} works={}", h.nickname, h.fans, h.aweme_count);
                        self.log_ctl("\"ev\":\"search_home_profile_ok\"");
                    }
                    Err(e) => {
                        crate::logln!("[search] user profile failed: {}", e);
                        self.log_ctl("\"ev\":\"search_home_profile_err\"");
                    }
                }
            }
            self.ui_dirty = true;
        }
    }

    pub(super) fn poll_user_search(&mut self) {
        let res = match &self.search_users_rx {
            Some(rx) => match rx.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("user search worker disconnected".into())),
            },
            None => None,
        };
        let Some(r) = res else { return };
        self.search_users_rx = None;
        self.search_users_loading = false;
        let mut err_msg: Option<String> = None;
        match r {
            Ok((list, next, has_more)) => {
                for v in list {
                    let nickname = v.get("nickname").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
                    if nickname.is_empty() {
                        continue;
                    }
                    let strish = |key: &str| -> String {
                        v.get(key)
                            .map(|x| x.as_str().map(|s| s.to_string()).unwrap_or_else(|| x.to_string().trim_matches('"').to_string()))
                            .unwrap_or_default()
                    };
                    let uid = strish("uid");
                    if !uid.is_empty() && self.search_users.iter().any(|u| u.uid == uid) {
                        continue;
                    }
                    let verify = v.get("custom_verify").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
                    self.search_users.push(SearchUserItem {
                        uid,
                        sec_uid: strish("sec_uid"),
                        nickname,
                        avatar: v.get("avatar").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                        follower_count: v.get("follower_count").and_then(|x| x.as_u64()).unwrap_or(0),
                        signature: v.get("signature").and_then(|x| x.as_str()).unwrap_or("").trim().to_string(),
                        unique_id: v.get("unique_id").and_then(|x| x.as_str()).unwrap_or("").trim().to_string(),
                        verify,
                    });
                }
                self.search_users_offset = next;
                self.search_users_has_more = has_more;
                self.search_users_error = None;
                crate::logln!("[search] users ok n={} more={}", self.search_users.len(), has_more);
            }
            Err(e) => {
                crate::logln!("[search] users failed: {}", e.chars().take(100).collect::<String>());
                err_msg = Some(format!("用户搜索失败：{}", e.chars().take(30).collect::<String>()));
            }
        }
        if let Some(m) = err_msg {
            self.search_users_error = Some(m);
        }
        self.ui_dirty = true;
    }

    pub(super) fn poll_mix(&mut self) {
        let res = match self.mix.as_ref().and_then(|m| m.rx.as_ref()) {
            Some(rx) => match rx.try_recv() {
                Ok(r) => Some(r),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("mix worker disconnected".into())),
            },
            None => None,
        };
        let Some(r) = res else { return };
        if let Some(m) = self.mix.as_mut() {
            m.rx = None;
            m.loading = false;
            match r {
                Ok((list, next, more)) => {
                    for v in list {
                        if let Some(it) = VideoItem::from_value(&v) {
                            if !m.items.iter().any(|x| x.aweme_id == it.aweme_id) {
                                if m.mix_name.is_empty() && !it.mix_name.is_empty() {
                                    m.mix_name = it.mix_name.clone();
                                }
                                m.items.push(it);
                            }
                        }
                    }
                    m.cursor = next;
                    m.has_more = more;
                    m.error = None;
                    crate::logln!("[mix] loaded items={} more={}", m.items.len(), more);
                }
                Err(e) => {
                    crate::logln!("[mix] load failed: {}", e.chars().take(100).collect::<String>());
                    m.error = Some(format!("合集加载失败：{}", e.chars().take(30).collect::<String>()));
                }
            }
        }
        self.ui_dirty = true;
    }
}

fn apply_ext_danmu_chats(
    l: &mut LiveRoomState,
    chats: Vec<crate::live_ext::danmu::ExtDanmuChat>,
    dm_on: bool,
) -> (bool, Vec<LiveChatLine>) {
    let mut dirty = false;
    let mut dropped = Vec::new();
    for c in chats {
        if c.text.trim().is_empty() {
            continue;
        }
        let uname = if c.user.trim().is_empty() { "观众".to_string() } else { c.user };
        let text = c.text;
        if dm_on {
            l.live_dm.borrow_mut().push(&text);
        }
        if let Some(old) = live_chat_push_trim(&mut l.chats, LiveChatLine { user: uname, text, enter: false, lottery: false }) {
            dropped.push(old);
        }
        dirty = true;
    }
    (dirty, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_ext::danmu::ExtDanmuChat;

    fn chat(user: &str, text: &str) -> ExtDanmuChat {
        ExtDanmuChat { user: user.to_string(), text: text.to_string() }
    }

    fn scroll_texts(l: &LiveRoomState) -> Vec<String> {
        l.live_dm.borrow().items().iter().map(|it| it.text.clone()).collect()
    }

    #[test]
    fn ext_danmu_scroll_pushes_body_only_and_keeps_chat() {
        let mut l = LiveRoomState::new(0, "10001".into(), "虚构主播".into(), String::new());
        let (dirty, dropped) = apply_ext_danmu_chats(
            &mut l,
            vec![chat("虚构用户甲", "这波操作可以"), chat("", "666")],
            true,
        );
        assert!(dirty);
        assert!(dropped.is_empty());
        assert_eq!(l.chats.len(), 2);
        assert_eq!(l.chats[0].user, "虚构用户甲");
        assert_eq!(l.chats[0].text, "这波操作可以");
        assert_eq!(l.chats[1].user, "观众");
        assert!(!l.chats[0].enter && !l.chats[0].lottery);
        l.live_dm.borrow_mut().reconcile(4, 18.0, 1200.0, 150.0);
        let texts = scroll_texts(&l);
        assert_eq!(texts.len(), 2);
        assert!(texts.iter().any(|t| t == "这波操作可以"));
        assert!(texts.iter().any(|t| t == "666"));
        for t in &texts {
            assert!(!t.contains("虚构用户甲"));
            assert!(!t.contains('：'));
        }
        assert_eq!(l.live_dm.borrow().stats().pushed, 2);
    }

    #[test]
    fn ext_danmu_scroll_off_only_stops_overlay_and_chat_continues() {
        let mut l = LiveRoomState::new(0, "10002".into(), "虚构主播乙".into(), String::new());
        let (dirty, _) = apply_ext_danmu_chats(
            &mut l,
            vec![chat("用户A", "关闭时也进聊天流"), chat("用户B", "第二条")],
            false,
        );
        assert!(dirty);
        l.live_dm.borrow_mut().reconcile(4, 18.0, 1200.0, 150.0);
        assert!(l.live_dm.borrow().items().is_empty());
        assert!(!l.live_dm.borrow().has_activity());
        assert_eq!(l.live_dm.borrow().stats().pushed, 0);
        assert_eq!(l.chats.len(), 2);
        assert_eq!(l.chats[0].user, "用户A");
        assert_eq!(l.chats[0].text, "关闭时也进聊天流");
    }

    #[test]
    fn ext_danmu_scroll_toggle_off_clear_and_reenable_drops_old() {
        let mut l = LiveRoomState::new(0, "10003".into(), "虚构主播丙".into(), String::new());
        apply_ext_danmu_chats(&mut l, vec![chat("用户C", "关闭前的弹幕")], true);
        l.live_dm.borrow_mut().reconcile(4, 18.0, 1200.0, 150.0);
        assert_eq!(l.live_dm.borrow().items().len(), 1);
        l.live_dm.borrow_mut().clear();
        apply_ext_danmu_chats(&mut l, vec![chat("用户D", "关闭期间弹幕")], false);
        l.live_dm.borrow_mut().reconcile(4, 18.0, 1200.0, 150.0);
        assert_eq!(l.live_dm.borrow().stats().pushed, 0);
        assert!(l.live_dm.borrow().items().is_empty());
        apply_ext_danmu_chats(&mut l, vec![chat("用户E", "重新开启后的弹幕")], true);
        l.live_dm.borrow_mut().reconcile(4, 18.0, 1200.0, 150.0);
        let texts = scroll_texts(&l);
        assert_eq!(texts, vec!["重新开启后的弹幕".to_string()]);
        assert_eq!(l.chats.len(), 3);
    }

    #[test]
    fn ext_danmu_scroll_skips_blank_and_never_scrolls_disconnect_banner() {
        let mut l = LiveRoomState::new(0, "10004".into(), "虚构主播丁".into(), String::new());
        l.platform = "bilibili".into();
        apply_ext_danmu_chats(&mut l, vec![chat("用户F", "   "), chat("用户G", "正常弹幕")], true);
        l.ext_danmu_gave_up = true;
        let ui_chats = live_chats_for_ui(&l, false, false);
        assert_eq!(ui_chats.first().map(|c| c.text), Some("弹幕连接已断开"));
        l.live_dm.borrow_mut().reconcile(4, 18.0, 1200.0, 150.0);
        assert_eq!(l.live_dm.borrow().stats().pushed, 1);
        assert_eq!(scroll_texts(&l), vec!["正常弹幕".to_string()]);
        assert_eq!(l.chats.len(), 1);
    }
}
