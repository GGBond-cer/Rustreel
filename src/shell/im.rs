use super::*;

pub(super) fn panel_video_error_text(current_is_none: bool, panel_detail: bool) -> &'static str {
    if current_is_none && !panel_detail { "信息流加载失败" } else { "播放失败" }
}

pub(super) struct PanelVideoSession {
    home_snap: Option<RecommendReturn>,
    home_comments_open: bool,
    home_nav_drawer_open: bool,
    return_panel: u8,
    open_rx: Option<Receiver<Result<Value, String>>>,
    target_aweme_id: String,
    mine_q: Option<MineQueueState>,
    panel_route: bool,
    pub(super) seed_item: Option<VideoItem>,
    parked: Option<ParkedMain>,
}

pub(super) struct PanelVideoSeed {
    pub title: String,
    pub author: String,
    pub author_avatar: String,
    pub cover: String,
}

struct ParkedMain {
    sess: Session,
    held: Option<HeldFrame>,
    demux: Option<Demux>,
    idx: usize,
    aweme_id: String,
    pos_us: i64,
    paused: bool,
    ended: bool,
}

struct MineQueueState {
    queue_ids: Vec<String>,
    slot_of_q: Vec<Option<usize>>,
    cur_qpos: usize,
    open_qpos: Option<usize>,
    open_initial: bool,
    retry_qpos: usize,
    mine_items_len_seen: usize,
    page_waiting: bool,
    page_cooldown_until: Option<Instant>,
    orig_mine_error: Option<String>,
    orig_sort_open: bool,
    orig_nav_sel: usize,
    orig_paused_by_leave: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MineQueueStep {
    NoMove,
    To(usize),
}

pub(super) fn mine_queue_step(base_qpos: usize, dir: i32, qlen: usize) -> MineQueueStep {
    if qlen == 0 || dir == 0 {
        return MineQueueStep::NoMove;
    }
    let cur = base_qpos.min(qlen - 1);
    if dir > 0 {
        if cur + 1 >= qlen { MineQueueStep::NoMove } else { MineQueueStep::To(cur + 1) }
    } else if cur == 0 {
        MineQueueStep::NoMove
    } else {
        MineQueueStep::To(cur - 1)
    }
}

pub(super) fn mine_detail_is_user_slide(reason: &str) -> bool {
    matches!(reason, "wheel" | "key_prev" | "key_next" | "arrow_prev" | "arrow_next")
}

pub(super) fn mine_queue_append_missing(queue_ids: &mut Vec<String>, slot_of_q: &mut Vec<Option<usize>>, candidates: &[String]) -> usize {
    let mut added = 0usize;
    for raw in candidates {
        let id = raw.trim();
        if id.is_empty() || queue_ids.iter().any(|x| x == id) {
            continue;
        }
        queue_ids.push(id.to_string());
        slot_of_q.push(None);
        added += 1;
    }
    added
}

impl Shell {
    fn panel_diag_start(&mut self, dir: &'static str) {
        self.panel_diag_seq = self.panel_diag_seq.wrapping_add(1);
        self.panel_diag = Some(PanelDiag {
            id: self.panel_diag_seq,
            dir,
            t0: Instant::now(),
            open_submit: None,
            shell_pending: true,
            gate_blocked: false,
            gate_block_at: None,
            first_decoded_logged: false,
        });
        self.panel_diag_event("click", "");
    }

    pub(super) fn panel_diag_event(&self, ev: &str, extra: &str) {
        if let Some(d) = &self.panel_diag {
            crate::logln!(
                "[panel-diag] id={} dir={} ev={} t={:.1} dt={:.1} {}",
                d.id,
                d.dir,
                ev,
                self.t_start.elapsed().as_secs_f64() * 1000.0,
                d.t0.elapsed().as_secs_f64() * 1000.0,
                extra
            );
        }
    }

    pub(super) fn panel_diag_shell_present(&mut self) {
        let pending = self.panel_diag.as_ref().map(|d| d.shell_pending).unwrap_or(false);
        if !pending {
            return;
        }
        if let Some(d) = self.panel_diag.as_mut() {
            d.shell_pending = false;
        }
        self.panel_diag_event("shell_present", "");
    }

    pub(super) fn panel_diag_open_submit(&mut self, reason: &str) {
        if let Some(d) = self.panel_diag.as_mut() {
            d.open_submit = Some(Instant::now());
        }
        self.panel_diag_event("open_submit", &format!("reason={}", reason));
    }

    pub(super) fn panel_diag_gate_wait(&mut self) {
        if self.panel_diag.is_none() {
            return;
        }
        let mut log_it = false;
        if let Some(d) = self.panel_diag.as_mut() {
            if !d.gate_blocked {
                d.gate_blocked = true;
                d.gate_block_at = Some(Instant::now());
                log_it = true;
            }
        }
        if log_it {
            self.panel_diag_event("gate_block", "");
        }
    }

    pub(super) fn panel_diag_gate_clear(&mut self, why: &str) {
        let blocked = self.panel_diag.as_ref().map(|d| d.gate_blocked).unwrap_or(false);
        if !blocked {
            return;
        }
        let wait_ms = self
            .panel_diag
            .as_ref()
            .and_then(|d| d.gate_block_at)
            .map(|t| t.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        if let Some(d) = self.panel_diag.as_mut() {
            d.gate_blocked = false;
            d.gate_block_at = None;
        }
        self.panel_diag_event("gate_clear", &format!("wait_ms={:.1} why={}", wait_ms, why));
    }

    pub(super) fn panel_diag_install(&mut self, reason: &str, ready: &OpenReady) {
        if self.panel_diag.is_none() || !(self.panel_video_detail_active() || reason == "live_return_resume") {
            return;
        }
        let submit_ms = self
            .panel_diag
            .as_ref()
            .and_then(|d| d.open_submit)
            .map(|t| t.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(-1.0);
        let extra = format!(
            "reason={} stream_ms={:.1} seek_ms={:.1} decode_ms={:.1} submit_to_install_ms={:.1} http_reqs={}",
            reason,
            ready.stream_ms,
            ready.seek_ms,
            ready.decode_ms,
            submit_ms,
            ready.http_reqs
        );
        self.panel_diag_event("install", &extra);
    }

    /// 尝试为刚打开的会话排队一次服务端已读上报（隐藏页同源通道）。
    pub(super) fn queue_im_mark_read(&mut self, c: &feed::ChatEntry) {
        if !im_unread::im_mark_read_enabled() || self.im_mark_read_paused {
            return;
        }
        if c.local_cleared == 0 {
            return;
        }
        if self.im_mark_read_rx.is_some() {
            return;
        }
        let req = im_unread::pending_mark_read(c, &self.chats);
        if req.read_index <= 0 {
            // 会话条目暂未带出最新消息索引：等历史页返回后用最大消息索引补发。
            self.im_mark_read_pending = Some(req);
            return;
        }
        self.dispatch_im_mark_read(req);
    }

    /// 发送已读上报：同会话 10 秒去重、普通失败退避、鉴权/风控暂停、单在飞槽。
    pub(super) fn dispatch_im_mark_read(&mut self, req: PendingMarkRead) {
        if !im_unread::im_mark_read_enabled() || self.im_mark_read_paused || self.im_mark_read_rx.is_some() {
            return;
        }
        if req.read_index <= 0 || req.conv_id.is_empty() {
            self.im_mark_read_pending = Some(req);
            return;
        }
        let now = Instant::now();
        if let Some(t) = self.im_mark_read_next_at {
            if now < t {
                return;
            }
        }
        if let Some((cid, at)) = self.im_mark_read_last.as_ref() {
            if *cid == req.conv_id && now.saturating_duration_since(*at) < Duration::from_secs(10) {
                return;
            }
        }
        let (tx, rx) = mpsc::channel();
        let cmd = FeedCmd::ImMarkRead {
            conv_id: req.conv_id.clone(),
            conv_type: req.conv_type,
            short_id: req.short_id,
            read_index: req.read_index,
            conv_unread_count: req.conv_unread_count,
            total_unread_count: req.total_unread_count,
            reply: tx,
        };
        if self.send_im_cmd(cmd).is_ok() {
            self.im_mark_read_last = Some((req.conv_id.clone(), now));
            self.im_mark_read_rx = Some((req.conv_id, rx));
            self.im_mark_read_pending = None;
            crate::logln!("[im-read] mark read request sent conv_type={}", req.conv_type);
        }
    }

    pub(super) fn finish_im_mark_read_ok(&mut self, _cid: &str) {
        self.im_mark_read_fails = 0;
        self.im_mark_read_next_at = None;
        // 不单凭接口回执移除本地已读基线：下一次 FetchChats 返回该会话 unread=0 时才在合并阶段撤掉基线。
        // 这样即使服务端回执成功但未真正清掉未读，重新打开消息面板也不会把旧未读盖回来。
        crate::logln!("[im-read] mark read ok (local baseline kept until list confirms)");
        self.log_ctl("\"ev\":\"im_mark_read\",\"ok\":true");
    }

    pub(super) fn finish_im_mark_read_err(&mut self, e: String, now: Instant) {
        let t: String = e.chars().take(100).collect();
        if im_unread::unread_auth_stop_err(&e) {
            self.im_mark_read_paused = true;
            crate::logln!("[im-read] mark read paused (auth/risk): {}", t);
            self.log_ctl("\"ev\":\"im_mark_read\",\"paused\":true");
        } else if im_unread::im_mark_read_page_skip_err(&e) {
            crate::logln!("[im-read] mark read skipped (page unavailable): {}", t);
        } else {
            self.im_mark_read_fails = self.im_mark_read_fails.saturating_add(1);
            self.im_mark_read_next_at = Some(now + im_unread::im_mark_read_backoff_delay(self.im_mark_read_fails));
            crate::logln!("[im-read] mark read failed: {} (attempt {})", t, self.im_mark_read_fails);
            self.log_ctl("\"ev\":\"im_mark_read\",\"ok\":false");
        }
    }

    pub(super) fn do_im_send(&mut self) {
        if self.im_sending {
            return;
        }
        let txt = self.im_input.trim().to_string();
        if txt.is_empty() {
            self.toast_msg("请输入消息内容");
            return;
        }
        let Some(c) = self.im_cur.clone() else { return; };
        let (tx, rx) = mpsc::channel();
        let cmd = FeedCmd::ImSendText {
            conv_id: c.id.clone(),
            conv_type: c.conv_type,
            short_id: c.short_id,
            ticket: c.ticket.clone(),
            text: txt,
            my_uid: 0,
            reply: tx,
        };
        if self.send_im_cmd(cmd).is_ok() {
            self.im_sending = true;
            self.im_send_rx = Some((c.id.clone(), rx));
            self.ui_dirty = true;
            self.log_ctl("\"ev\":\"im_send\",\"phase\":\"request\"");
        } else {
            self.toast_msg("后台线程已停止");
        }
    }

    pub(super) fn sync_unread_messages_from_chats(&mut self) {
        let n = im_unread::display_total(&self.chats);
        if self.unread_messages != n {
            self.unread_messages = n;
            self.ui_dirty = true;
        }
    }

    pub(super) fn persist_im_chats_cache(&self) {
        let uid = self.login_ui.user_uid.clone();
        if !uid.is_empty() && !self.chats.is_empty() {
            feed::save_im_chats_cache(&self.opts.state_dir, &uid, &self.chats);
        }
    }

    pub(super) fn persist_im_history_cache(&self, cid: &str) {
        let uid = self.login_ui.user_uid.clone();
        if uid.is_empty() || cid.is_empty() || self.im_msgs.is_empty() {
            return;
        }
        let page = feed::ImHistoryPage {
            msgs: self.im_msgs.clone(),
            next_cursor: self.im_next_cursor,
            has_more: self.im_has_more,
        };
        feed::save_im_history_cache(&self.opts.state_dir, &uid, cid, &page);
    }

    /// IM 请求只受登录/验证弹窗阻断（与回复/写/关注共享唯一隐藏页，不要求页面空闲）。
    fn im_net_page_busy(&self) -> bool {
        self.follow_verify.is_some()
            || self.login_ui.web.is_some()
            || self.guard_refresh.is_some()
            || self.login_ui.modal
    }

    /// 每帧收取 IM 网络请求 worker 投递的任务（队列上限 16，超限立刻回执让 worker 原生兜底）。
    pub(super) fn drain_im_net_queue(&mut self) {
        while let Ok(job) = self.im_net_rx.try_recv() {
            if self.im_net_queue.len() >= 16 {
                let _ = job.reply.send(Err("IM 网络请求排队过多".into()));
            } else {
                self.im_net_queue.push_back(job);
            }
        }
    }

    /// 启动下一个 IM 二进制请求（统一隐藏页并发 job，高优先级）：每个请求独立 11s 超时，
    /// 最多同时 IM_WORKER_COUNT 个在飞请求，互不阻塞且超时只取消自己的 job。
    pub(super) fn kick_page_im_queue(&mut self) {
        const MAX_CONCURRENT_IM_PAGE_JOBS: usize = IM_WORKER_COUNT;
        if !self.active_im_nets.is_empty() {
            let mut timed_out = Vec::new();
            let mut keep = Vec::with_capacity(self.active_im_nets.len());
            for a in self.active_im_nets.drain(..) {
                if a.started.elapsed() >= Duration::from_secs(11) {
                    timed_out.push(a);
                } else {
                    keep.push(a);
                }
            }
            self.active_im_nets = keep;
            for a in timed_out {
                self.cancel_page_job(a.job_id);
                crate::logln!("[im-net] page request timeout job={}; cancelled (page kept)", a.job_id);
                let _ = a.job.reply.send(Err("隐藏页 IM 请求超时".into()));
            }
        }
        while self.active_im_nets.len() < MAX_CONCURRENT_IM_PAGE_JOBS {
            if self.im_net_queue.is_empty() || self.im_net_page_busy() {
                break;
            }
            if !self.can_use_page_writes() {
                if let Some(job) = self.im_net_queue.pop_front() {
                    let _ = job.reply.send(Err("官方隐藏页不可用".into()));
                }
                break;
            }
            if self.reply_page_fetch.is_none() {
                if let Err(e) = self.open_hidden_page() {
                    if let Some(job) = self.im_net_queue.pop_front() {
                        let _ = job.reply.send(Err(format!("隐藏页打开失败：{}", e)));
                    }
                    break;
                }
            }
            let Some(job) = self.im_net_queue.pop_front() else { break; };
            use base64::Engine as _;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&job.body);
            let begin = match self.reply_page_fetch.as_mut() {
                Some(pf) => pf.begin_im_post(job.url.clone(), b64),
                None => Err("官方隐藏页未创建".into()),
            };
            match begin {
                Ok(job_id) => {
                    crate::logln!(
                        "[im-net] page request start bytes={} queued={} active={} job={}",
                        job.body.len(),
                        self.im_net_queue.len(),
                        self.active_im_nets.len() + 1,
                        job_id
                    );
                    self.page_jobs.insert(job_id, PageJobInfo { kind: PageJobKind::Im });
                    self.active_im_nets.push(ActiveImNet { job, started: Instant::now(), job_id });
                }
                Err(e) => {
                    crate::logln!("[im-net] page begin failed: {}", e.chars().take(100).collect::<String>());
                    let _ = job.reply.send(Err(e));
                    break;
                }
            }
        }
    }

    /// IM 请求在统一隐藏页上的完成事件：Binary 回执给 worker；其余一律 Err 让 worker 原生兜底。
    pub(super) fn on_page_im_event(&mut self, job_id: u64, res: crate::weblogin::PageFetchPoll) {
        use crate::weblogin::PageFetchPoll;
        let Some(pos) = self.active_im_nets.iter().position(|a| a.job_id == job_id) else {
            crate::logln!("[im-net] stale/unknown job={} event ignored", job_id);
            return;
        };
        if matches!(res, PageFetchPoll::Pending) {
            return;
        }
        let a = self.active_im_nets.remove(pos);
        match res {
            PageFetchPoll::Pending => {}
            PageFetchPoll::Binary { status, body } => {
                crate::logln!(
                    "[im-net] page request done http={} bytes={} ms={:.0}",
                    status,
                    body.len(),
                    a.started.elapsed().as_secs_f64() * 1000.0
                );
                let _ = a.job.reply.send(Ok((status, body)));
            }
            PageFetchPoll::Done(_) => {
                let _ = a.job.reply.send(Err("隐藏页返回了非二进制响应".into()));
            }
            PageFetchPoll::Failed(e) => {
                crate::logln!("[im-net] page request failed: {}", e.chars().take(100).collect::<String>());
                let _ = a.job.reply.send(Err(e));
            }
            PageFetchPoll::VerifyShown => {
                let _ = a.job.reply.send(Err("需要完成抖音身份验证".into()));
            }
            PageFetchPoll::Passport(_) => {
                let _ = a.job.reply.send(Err("登录凭证需要刷新，请重新登录后再试".into()));
            }
        }
    }

    /// 隐藏页被回收时丢失的在飞 IM 请求：立刻回执 Err，worker 走原生兜底（不留半截 pending）。
    pub(super) fn on_page_im_lost(&mut self, job_id: u64, reason: &str) {
        if let Some(pos) = self.active_im_nets.iter().position(|a| a.job_id == job_id) {
            let a = self.active_im_nets.remove(pos);
            crate::logln!("[im-net] job={} lost on hidden page recycle ({}); native fallback", job_id, reason);
            let _ = a.job.reply.send(Err(format!("隐藏页已重建：{}", reason)));
        }
    }

    /// 把私信命令轮询分发到专用 IM 工作池，避免与 feed/评论请求互相排队。
    pub(super) fn send_im_cmd(&mut self, cmd: FeedCmd) -> Result<(), ()> {
        if self.im_txs.is_empty() {
            return self.cmd_tx.send(cmd).map_err(|_| ());
        }
        let i = self.im_worker_rr % self.im_txs.len();
        self.im_worker_rr = self.im_worker_rr.wrapping_add(1);
        self.im_txs[i].send(cmd).map_err(|_| ())
    }

    pub(super) fn panel_video_detail_active(&self) -> bool {
        self.panel_video_session.is_some()
    }

    fn request_panel_video_open_item(&mut self, aweme_id: String) {
        let Some(sess) = self.panel_video_session.as_mut() else { return; };
        if sess.open_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        if self.cmd_tx.send(FeedCmd::OpenAweme { aweme_id: aweme_id.clone(), reply: tx }).is_ok() {
            sess.open_rx = Some(rx);
            sess.target_aweme_id = aweme_id;
            self.loading_since = Some(Instant::now());
            self.play_error = None;
            self.play_error_skip = false;
            self.log_ctl("\"ev\":\"panel_video_open\",\"phase\":\"request\"");
            self.panel_diag_event("detail_req", "");
        } else {
            self.play_error = Some("后台线程已停止".into());
            self.play_error_skip = false;
            self.loading_since = None;
        }
        self.ui_dirty = true;
    }

    pub(super) unsafe fn open_panel_video_detail(&mut self, aweme_id: String, return_panel: u8, seed: PanelVideoSeed) {
        if aweme_id.is_empty() || self.panel_video_session.is_some() || self.browse_detail {
            return;
        }
        if return_panel != ui::PANEL_MESSAGES && return_panel != ui::PANEL_NOTIFY {
            return;
        }
        self.panel_diag_start("in");
        let pos_us = (self.display_pos_s().max(0.0) * 1e6).round() as i64;
        let home_snap = if self.videos.is_empty() {
            None
        } else {
            Some(RecommendReturn {
                videos: self.videos.clone(),
                seen: self.seen.clone(),
                current: self.current,
                pos_us,
                paused: self.paused,
                ended: self.ended,
            })
        };
        let seed_item = VideoItem {
            aweme_id: aweme_id.clone(),
            desc: seed.title.clone(),
            author: seed.author.clone(),
            author_avatar: seed.author_avatar.clone(),
            cover: seed.cover.clone(),
            ..VideoItem::default()
        };
        let was_paused = self.paused;
        let was_ended = self.ended;
        self.pause_main_playback("panel_video_open");
        let parked = self.park_recommend_session(was_paused, was_ended);
        self.panel_stage_placeholder = Some(seed.cover);
        let sess = PanelVideoSession {
            home_snap,
            home_comments_open: self.comments_open,
            home_nav_drawer_open: self.nav_drawer_open,
            return_panel,
            open_rx: None,
            target_aweme_id: aweme_id.clone(),
            mine_q: None,
            panel_route: true,
            seed_item: Some(seed_item),
            parked,
        };
        self.panel_video_session = Some(sess);
        send_feed_set_source_cmd(&self.cmd_tx, self.feed_source.clone(), &mut self.feed_gen);
        self.fetching = false;
        self.fetch_cooldown = None;
        self.videos.clear();
        self.seen.clear();
        self.current = None;
        self.author_works_entry = false;
        self.author_detail_home = None;
        self.play_error = None;
        self.play_error_skip = false;
        self.ended = false;
        self.feed_error = None;
        self.pending_switch = None;
        self.coalesced_switch = None;
        self.blur(ui::InputFieldId::Comment);
        self.close_overlay(Overlay::SearchFilter);
        self.nav_drawer_open = false;
        self.side_panel = ui::PANEL_NONE;
        self.browse_detail = true;
        self.comments_open = false;
        self.request_panel_video_open_item(aweme_id);
        if let Some(rr) = self.rend.as_mut() {
            rr.invalidate_bg();
        }
        self.ui_dirty = true;
    }

    unsafe fn park_recommend_session(&mut self, paused: bool, ended: bool) -> Option<ParkedMain> {
        if self.image_view.is_some() {
            return None;
        }
        let idx = self.current?;
        let v = self.videos.get(idx)?;
        let aweme_id = v.aweme_id.clone();
        let sess = self.s.take()?;
        let held = self.held.take();
        let pos_us = self.last_presented_pts_us.unwrap_or(0).max(0);
        let mut reap_frames: Vec<Vp> = Vec::new();
        if let Some(old) = self.reopen_kept.take() {
            if !old.snap && !old.frm.is_null() {
                reap_frames.push(old.frm);
            } else if old.snap && !old.data0.is_null() {
                let t: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D =
                    windows::core::Interface::from_raw(old.data0 as *mut std::ffi::c_void);
                drop(t);
            }
        }
        if let Some(old) = self.slide_prev_held.take() {
            if !old.snap && !old.frm.is_null() {
                reap_frames.push(old.frm);
            } else if old.snap && !old.data0.is_null() {
                let t: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D =
                    windows::core::Interface::from_raw(old.data0 as *mut std::ffi::c_void);
                drop(t);
            }
        }
        while let Some(qf) = self.vq.pop_front() {
            reap_frames.push(qf.frm);
        }
        let mut demux = self.demux.take();
        if let Some(d) = demux.as_mut() {
            d.stop();
        }
        self.clear_demux_queues();
        self.clear_pref_ready();
        self.pref_inflight = [None, None];
        self.pref_started = [None, None];
        self.pref_wait_by = None;
        self.pending_switch = None;
        self.coalesced_switch = None;
        self.slide = None;
        self.slide_prev_is_old = false;
        self.pending_slide_dir = 0;
        self.loading_since = None;
        self.switch_t0 = None;
        self.await_first_for_switch = false;
        self.last_master = None;
        self.wc_base = None;
        self.none_since = None;
        self.drop_v_before_us = None;
        self.drop_a_before_us = None;
        self.seek_snapshot = None;
        self.last_presented_pts_us = None;
        if !reap_frames.is_empty() {
            let job = ReapJob { frames: reap_frames, sess: None, demux: None, barrier: None, delay_ms: 0 };
            let job = match REAP_TX.get() {
                Some(tx) => match tx.lock() {
                    Ok(g) => match g.send(job) {
                        Ok(()) => None,
                        Err(e) => Some(e.0),
                    },
                    Err(_) => None,
                },
                None => None,
            };
            if let Some(j) = job {
                for fr in j.frames {
                    (self.f.av_frame_unref)(fr);
                    let mut p = fr;
                    (self.f.av_frame_free)(&mut p);
                }
            }
        }
        self.interp_reset_runtime(true);
        if let Some(rr) = self.rend.as_mut() {
            rr.invalidate_bg();
            rr.clear_black();
        }
        self.ui_dirty = true;
        crate::logln!(
            "[panel] parked main idx={} aweme_id={} pos_s={:.3} held={} paused={} ended={}",
            idx,
            aweme_id,
            pos_us as f64 / 1e6,
            held.is_some() as u8,
            paused as u8,
            ended as u8
        );
        Some(ParkedMain { sess, held, demux, idx, aweme_id, pos_us, paused, ended })
    }

    unsafe fn discard_parked_main(&mut self, pk: ParkedMain, reason: &str) {
        if let Some(mut d) = pk.demux {
            d.stop_and_join(self.f);
        }
        if let Some(h) = pk.held {
            self.release_held_frame(h);
        }
        let job = ReapJob { frames: Vec::new(), sess: Some(pk.sess), demux: None, barrier: None, delay_ms: 0 };
        let job = match REAP_TX.get() {
            Some(tx) => match tx.lock() {
                Ok(g) => match g.send(job) {
                    Ok(()) => None,
                    Err(e) => Some(e.0),
                },
                Err(_) => None,
            },
            None => None,
        };
        if let Some(j) = job {
            if let Some(mut sess) = j.sess {
                sess.close();
            }
        }
        crate::logln!("[panel] parked main discarded reason={}", reason);
    }

    unsafe fn resume_parked_session(&mut self, pk: ParkedMain) {
        let ParkedMain { sess, held, demux, idx, aweme_id, pos_us, paused, ended } = pk;
        if let Some(mut d) = demux {
            d.stop_and_join(self.f);
        }
        let tb = sess.tb();
        let units = if tb > 0.0 { (pos_us as f64 / 1e6 / tb) as i64 } else { 0 };
        self.clear_demux_queues();
        self.s = Some(sess);
        self.held = held;
        self.reopen_kept = None;
        self.current = Some(idx);
        self.ended = ended;
        self.paused = paused || ended;
        self.last_presented_pts_us = Some(pos_us);
        self.loading_since = Some(Instant::now());
        self.switch_t0 = Some(Instant::now());
        self.switch_max_gap_ms = 0.0;
        self.switch_reason = "live_return_resume".to_string();
        self.await_first_for_switch = true;
        self.pending_switch = None;
        self.pending_seek = None;
        self.seek_snapshot = None;
        self.eof_time = None;
        self.eof_pending = false;
        self.drop_v_before_us = if pos_us > 0 { Some(pos_us + 1) } else { None };
        self.drop_a_before_us = if pos_us > 0 { Some(pos_us + 1) } else { None };
        self.wc_base = None;
        self.last_master = None;
        self.none_since = None;
        self.decode_wait_since = None;
        self.last_av_t = None;
        self.pending_advance = false;
        self.interp_reset_runtime(true);
        if let Some(s) = &self.s {
            s.interrupt.store(false, Ordering::Release);
        }
        let f = self.f;
        if let Some(s) = &self.s {
            (f.avcodec_flush_buffers)(s.vctx);
            if !s.actx.is_null() {
                (f.avcodec_flush_buffers)(s.actx);
            }
        }
        self.start_or_reuse_audio();
        self.apply_volume();
        if let Some(a) = &self.audio {
            a.set_speed(self.play_speed);
            a.set_paused(self.paused || self.ended);
        }
        self.spawn_demux_inner(false, Some(units));
        if self.held.is_none() {
            let cover = self.videos.get(idx).map(|v| v.cover.clone()).unwrap_or_default();
            self.panel_stage_placeholder = Some(cover);
        } else {
            self.panel_stage_placeholder = None;
        }
        if let Some(rr) = self.rend.as_mut() {
            rr.invalidate_bg();
        }
        self.resume_override_us = None;
        self.resume_pause_override = false;
        self.ui_dirty = true;
        crate::logln!(
            "[panel] resume parked idx={} aweme_id={} pos_s={:.3} held={} paused={} ended={} seek_units={}",
            idx,
            aweme_id,
            pos_us as f64 / 1e6,
            self.held.is_some() as u8,
            self.paused as u8,
            self.ended as u8,
            units
        );
        self.panel_diag_event(
            "resume_parked",
            &format!(
                "pos_ms={:.1} held={} paused={} ended={} units={}",
                pos_us as f64 / 1000.0,
                self.held.is_some() as u8,
                self.paused as u8,
                self.ended as u8,
                units
            ),
        );
        self.repaint_current();
        self.panel_diag_event("repaint_done", "");
    }

    fn set_panel_video_error(&mut self, msg: String) {
        self.play_error = Some(msg);
        self.play_error_skip = false;
        self.feed_error = None;
        self.loading_since = None;
        self.switch_t0 = None;
        self.pending_switch = None;
        self.coalesced_switch = None;
        self.pending_advance = false;
    }

    pub(super) unsafe fn poll_panel_video_open(&mut self) {
        if self.panel_video_session.as_ref().map(|s| s.mine_q.is_some()).unwrap_or(false) {
            self.tick_mine_queue_sync();
        }
        let rx = match self.panel_video_session.as_mut().and_then(|s| s.open_rx.take()) {
            Some(rx) => rx,
            None => return,
        };
        match rx.try_recv() {
            Ok(Ok(val)) => {
                self.panel_diag_event("detail_resp", "ok=true");
                if let Some(item) = VideoItem::from_value(&val) {
                    if item.is_live {
                        let _ = self.close_panel_video_detail("live_item");
                        let rid = live_room_key_of(&item);
                        let nickname = if !item.author.is_empty() { item.author.clone() } else { "抖音主播".to_string() };
                        let avatar = item.author_avatar.clone();
                        self.enter_live_room(usize::MAX, rid, nickname, avatar, Some(item));
                        self.ui_dirty = true;
                        return;
                    }
                    if self.panel_video_session.as_ref().map(|s| s.mine_q.is_some()).unwrap_or(false) {
                        self.on_mine_queue_item_ok(item);
                    } else {
                    let cover_empty = self.panel_stage_placeholder.as_deref().map(|c| c.is_empty()).unwrap_or(false);
                    let mut new_cover: Option<String> = None;
                    if let Some(s) = self.panel_video_session.as_mut() {
                        if s.panel_route {
                            s.seed_item = Some(item.clone());
                            if cover_empty && !item.cover.is_empty() {
                                new_cover = Some(item.cover.clone());
                            }
                        }
                    }
                    if let Some(c) = new_cover {
                        self.panel_stage_placeholder = Some(c);
                    }
                    let aid = item.aweme_id.clone();
                    self.videos = vec![item];
                    self.seen.clear();
                    self.seen.insert(aid);
                    self.current = None;
                    self.play_error = None;
                    self.play_error_skip = false;
                    self.feed_error = None;
                    self.ended = false;
                    self.loading_since = Some(Instant::now());
                    self.paused = false;
                    if let Some(a) = &self.audio {
                        a.set_paused(false);
                    }
                    self.begin_switch(0, "panel_video_open");
                    self.log_ctl("\"ev\":\"panel_video_open\",\"phase\":\"ok\"");
                    }
                } else {
                    self.set_panel_video_error("视频已删除或暂不可播".into());
                    if self.panel_video_session.as_ref().map(|s| s.mine_q.is_some()).unwrap_or(false) {
                        let pos = self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()).map(|q| q.retry_qpos).unwrap_or(0);
                        self.log_ctl(&format!("\"ev\":\"mine_q_item\",\"phase\":\"unplayable\",\"qpos\":{}", pos));
                    } else {
                        self.log_ctl("\"ev\":\"panel_video_open\",\"phase\":\"unplayable\"");
                    }
                }
                self.ui_dirty = true;
            }
            Ok(Err(e)) => {
                let msg: String = e.chars().take(140).collect();
                self.panel_diag_event("detail_resp", "ok=false");
                self.set_panel_video_error(msg);
                crate::logln!("[panel] panel video open failed: {}", e.chars().take(140).collect::<String>());
                if self.panel_video_session.as_ref().map(|s| s.mine_q.is_some()).unwrap_or(false) {
                    let pos = self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()).map(|q| q.retry_qpos).unwrap_or(0);
                    self.log_ctl(&format!("\"ev\":\"mine_q_item\",\"phase\":\"fail\",\"qpos\":{}", pos));
                } else {
                    self.log_ctl("\"ev\":\"panel_video_open\",\"phase\":\"fail\"");
                }
                self.ui_dirty = true;
            }
            Err(mpsc::TryRecvError::Empty) => {
                if let Some(sess) = self.panel_video_session.as_mut() {
                    sess.open_rx = Some(rx);
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.set_panel_video_error("后台线程已停止".into());
                self.ui_dirty = true;
            }
        }
    }

    pub(super) unsafe fn close_panel_video_detail(&mut self, reason: &str) -> bool {
        let Some(sess) = self.panel_video_session.take() else { return false; };
        self.panel_diag_start("out");
        self.panel_diag_event("back", &format!("reason={}", reason));
        let mine_q = sess.mine_q;
        let panel_route = sess.panel_route;
        let mut parked = sess.parked;
        self.open_seq += 1;
        SWITCH_SUPERSEDE_BEFORE.store(self.open_seq, Ordering::Relaxed);
        if panel_route {
            self.discard_main_session("panel_back");
            self.interp_reset_runtime(true);
            self.panel_stage_placeholder = None;
        } else {
            self.pause_main_playback("panel_video_back");
        }
        if self.image_view.is_some() {
            self.stop_image_post();
        }
        send_feed_set_source_cmd(&self.cmd_tx, self.feed_source.clone(), &mut self.feed_gen);
        self.fetching = false;
        self.fetch_cooldown = None;
        self.reset_on_next_page = false;
        self.videos.clear();
        self.seen.clear();
        self.current = None;
        self.ended = false;
        self.eof_time = None;
        self.eof_pending = false;
        self.play_error = None;
        self.play_error_skip = false;
        self.feed_error = None;
        self.author_works_entry = false;
        self.browse_detail = false;
        self.comments_open = sess.home_comments_open;
        self.nav_drawer_open = sess.home_nav_drawer_open;
        self.side_panel = sess.return_panel;
        if let Some(mq) = mine_q {
            self.mine.open = true;
            self.mine.error = mq.orig_mine_error;
            self.mine.sort_open = mq.orig_sort_open;
            self.mine.paused_by_leave = mq.orig_paused_by_leave;
            self.nav_sel = mq.orig_nav_sel;
            self.author_detail_home = None;
            self.side_panel = ui::PANEL_NONE;
            self.blur(ui::InputFieldId::MineSearch);
        }
        self.settings_open = false;
        self.close_overlay(Overlay::SearchFilter);
        if let Some(snap) = sess.home_snap {
            self.videos = snap.videos;
            self.seen = snap.seen;
            self.startup_cache_ids.clear();
            self.current = snap.current;
            self.paused = snap.paused || snap.ended;
            if let Some(a) = &self.audio {
                a.set_paused(true);
            }
            if let Some(cur) = snap.current {
                if cur < self.videos.len() {
                    if panel_route {
                        let aid = self.videos[cur].aweme_id.clone();
                        let mut resumed_parked = false;
                        match parked.take() {
                            Some(pk) if pk.idx == cur && pk.aweme_id == aid => {
                                self.resume_parked_session(pk);
                                resumed_parked = true;
                            }
                            Some(pk) => {
                                self.discard_parked_main(pk, "panel_mismatch");
                            }
                            None => {}
                        }
                        if !resumed_parked {
                            let cover = self.videos.get(cur).map(|v| v.cover.clone()).unwrap_or_default();
                            self.panel_stage_placeholder = Some(cover);
                            self.resume_override_us = Some(snap.pos_us.max(0));
                            self.resume_pause_override = snap.paused || snap.ended;
                            self.begin_switch(cur, "live_return_resume");
                        }
                    } else {
                        self.resume_override_us = Some(snap.pos_us.max(0));
                        self.resume_pause_override = snap.paused || snap.ended;
                        self.begin_switch(cur, "live_return_resume");
                    }
                } else if let Some(pk) = parked.take() {
                    self.discard_parked_main(pk, "panel_no_cur");
                }
            } else {
                if let Some(pk) = parked.take() {
                    self.discard_parked_main(pk, "panel_no_cur");
                }
                set_paused_audio(&self.audio, true);
            }
        } else {
            if let Some(pk) = parked.take() {
                self.discard_parked_main(pk, "panel_no_snap");
            }
            self.paused = true;
            set_paused_audio(&self.audio, true);
        }
        self.ui_dirty = true;
        self.panel_diag_event(
            "return_state",
            &format!(
                "panel_route={} held={} placeholder={}",
                panel_route as u8,
                self.held.is_some() as u8,
                self.panel_stage_placeholder.is_some() as u8
            ),
        );
        self.log_ctl(&format!("\"ev\":\"panel_video_back\",\"via\":\"{}\"", reason));
        true
    }

    pub(super) fn retry_panel_video_open(&mut self) {
        if let Some(q) = self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()) {
            let pos = q.retry_qpos;
            self.request_mine_queue_item_open(pos, false);
            return;
        }
        let aid = match self.panel_video_session.as_ref() {
            Some(s) => s.target_aweme_id.clone(),
            None => return,
        };
        if self.panel_video_session.as_ref().and_then(|s| s.open_rx.as_ref()).is_some() {
            return;
        }
        self.request_panel_video_open_item(aid);
    }

    fn request_mine_queue_item_open(&mut self, pos: usize, initial: bool) {
        let (aid, qlen) = match self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()).and_then(|q| q.queue_ids.get(pos).map(|id| (id.clone(), q.queue_ids.len()))) {
            Some(v) => v,
            None => return,
        };
        if qlen == 0 || aid.is_empty() {
            return;
        }
        if self.panel_video_session.as_ref().and_then(|s| s.open_rx.as_ref()).is_some() {
            return;
        }
        let initial_eff = initial || self.current.is_none();
        let (tx, rx) = mpsc::channel();
        if self.cmd_tx.send(FeedCmd::OpenAweme { aweme_id: aid.clone(), reply: tx }).is_ok() {
            if let Some(sess) = self.panel_video_session.as_mut() {
                sess.open_rx = Some(rx);
                sess.target_aweme_id = aid;
                if let Some(q) = sess.mine_q.as_mut() {
                    q.open_qpos = Some(pos);
                    q.open_initial = initial_eff;
                    q.retry_qpos = pos;
                }
            }
            if initial_eff {
                self.loading_since = Some(Instant::now());
            }
            self.play_error = None;
            self.play_error_skip = false;
            self.feed_error = None;
            self.log_ctl(&format!("\"ev\":\"mine_q_item\",\"phase\":\"request\",\"qpos\":{},\"initial\":{}", pos, initial_eff));
        } else {
            self.set_panel_video_error("后台线程已停止".into());
            self.log_ctl(&format!("\"ev\":\"mine_q_item\",\"phase\":\"fail\",\"qpos\":{},\"send_fail\":true", pos));
        }
        self.ui_dirty = true;
    }

    pub(super) unsafe fn open_mine_video_detail(&mut self, display_idx: usize) {
        if !self.mine.open || self.mine.subtab != 1 || self.mine.batch || self.panel_video_session.is_some() || self.browse_detail {
            return;
        }
        let idxs = self.mine_filtered_indices();
        let Some(&orig) = idxs.get(display_idx) else { return; };
        let clicked_aid = self.mine.items.get(orig).map(|it| it.aweme_id.clone()).unwrap_or_default();
        if clicked_aid.is_empty() {
            return;
        }
        let candidates: Vec<String> = idxs.iter().filter_map(|&i| self.mine.items.get(i).map(|it| it.aweme_id.clone())).collect();
        let mut queue_ids: Vec<String> = Vec::new();
        let mut slot_of_q: Vec<Option<usize>> = Vec::new();
        mine_queue_append_missing(&mut queue_ids, &mut slot_of_q, &candidates);
        let Some(q_pos) = queue_ids.iter().position(|id| id == &clicked_aid) else { return; };
        let qlen = queue_ids.len();

        let pos_us = (self.display_pos_s().max(0.0) * 1e6).round() as i64;
        let home_snap = if self.videos.is_empty() {
            None
        } else {
            Some(RecommendReturn {
                videos: self.videos.clone(),
                seen: self.seen.clone(),
                current: self.current,
                pos_us,
                paused: self.paused,
                ended: self.ended,
            })
        };
        let mine_q = MineQueueState {
            queue_ids,
            slot_of_q,
            cur_qpos: q_pos,
            open_qpos: None,
            open_initial: true,
            retry_qpos: q_pos,
            mine_items_len_seen: self.mine.items.len(),
            page_waiting: false,
            page_cooldown_until: None,
            orig_mine_error: self.mine.error.clone(),
            orig_sort_open: self.mine.sort_open,
            orig_nav_sel: self.nav_sel,
            orig_paused_by_leave: self.mine.paused_by_leave,
        };
        let sess = PanelVideoSession {
            home_snap,
            home_comments_open: self.comments_open,
            home_nav_drawer_open: self.nav_drawer_open,
            return_panel: ui::PANEL_NONE,
            open_rx: None,
            target_aweme_id: clicked_aid,
            mine_q: Some(mine_q),
            panel_route: false,
            seed_item: None,
            parked: None,
        };
        self.panel_video_session = Some(sess);
        self.pause_main_playback("mine_q_open");
        send_feed_set_source_cmd(&self.cmd_tx, self.feed_source.clone(), &mut self.feed_gen);
        self.fetching = false;
        self.fetch_cooldown = None;
        self.videos.clear();
        self.seen.clear();
        self.current = None;
        self.author_works_entry = false;
        self.author_detail_home = None;
        self.play_error = None;
        self.play_error_skip = false;
        self.ended = false;
        self.feed_error = None;
        self.pending_switch = None;
        self.coalesced_switch = None;
        self.blur(ui::InputFieldId::Comment);
        self.blur(ui::InputFieldId::MineSearch);
        self.close_overlay(Overlay::SearchFilter);
        self.nav_drawer_open = false;
        self.side_panel = ui::PANEL_NONE;
        self.mine.open = false;
        self.mine.sort_open = false;
        self.browse_detail = true;
        self.comments_open = false;
        self.log_ctl(&format!("\"ev\":\"mine_q_open\",\"tab\":{},\"subtab\":{},\"qpos\":{},\"qlen\":{}", self.mine.tab, self.mine.subtab, q_pos, qlen));
        self.request_mine_queue_item_open(q_pos, true);
        self.ui_dirty = true;
    }

    unsafe fn on_mine_queue_item_ok(&mut self, item: VideoItem) {
        let (pos, has_room) = {
            let Some(q) = self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()) else { return; };
            if q.queue_ids.is_empty() {
                (0, false)
            } else {
                let p = q.open_qpos.unwrap_or(q.retry_qpos).min(q.queue_ids.len() - 1);
                (p, true)
            }
        };
        if !has_room {
            return;
        }
        let vidx_and_init = {
            let Some(q) = self.panel_video_session.as_mut().and_then(|s| s.mine_q.as_mut()) else { return; };
            q.open_qpos = None;
            q.cur_qpos = pos;
            q.retry_qpos = pos;
            let init_flag = q.open_initial;
            let existing = q.slot_of_q.get(pos).copied().flatten();
            match existing {
                Some(v) if v < self.videos.len() => {
                    self.videos[v] = item.clone();
                    (v, init_flag)
                }
                _ => {
                    self.videos.push(item.clone());
                    let v = self.videos.len() - 1;
                    if pos < q.slot_of_q.len() {
                        q.slot_of_q[pos] = Some(v);
                    }
                    (v, init_flag)
                }
            }
        };
        let (vidx, open_initial) = vidx_and_init;
        self.seen.insert(item.aweme_id.clone());
        self.play_error = None;
        self.play_error_skip = false;
        self.feed_error = None;
        self.ended = false;
        if open_initial {
            self.paused = false;
            if let Some(a) = &self.audio {
                a.set_paused(false);
            }
        }
        self.begin_switch(vidx, if open_initial { "mine_q_open" } else { "mine_q_slide" });
        self.log_ctl(&format!("\"ev\":\"mine_q_item\",\"phase\":\"ok\",\"qpos\":{},\"vidx\":{}", pos, vidx));
        self.ui_dirty = true;
    }

    fn maybe_request_mine_detail_next_page(&mut self) {
        let allowed = self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()).map(|q| {
            let cooldown_ok = q.page_cooldown_until.map(|t| Instant::now() >= t).unwrap_or(true);
            self.mine.has_more
                && !q.page_waiting
                && cooldown_ok
                && Self::mine_api_tab(self.mine.tab).is_some()
                && !self.mine.loading
                && !self.mine.loading_more
                && self.mine.rx.is_none()
        }).unwrap_or(false);
        if !allowed {
            self.log_ctl("\"ev\":\"mine_q_boundary\",\"edge\":\"end\"");
            self.ui_dirty = true;
            return;
        }
        let cursor = self.mine.cursor;
        if let Some(q) = self.panel_video_session.as_mut().and_then(|s| s.mine_q.as_mut()) {
            q.page_waiting = true;
            q.page_cooldown_until = Some(Instant::now() + Duration::from_millis(1500));
        }
        self.log_ctl(&format!("\"ev\":\"mine_q_page\",\"phase\":\"request\",\"cursor\":{}", cursor));
        self.request_mine_page(cursor);
        self.ui_dirty = true;
    }

    fn tick_mine_queue_sync(&mut self) {
        let (page_waiting, page_finished) = match self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()) {
            Some(q) => (q.page_waiting, self.mine.rx.is_none() && !self.mine.loading_more),
            None => return,
        };
        let page_just_finished = page_waiting && page_finished;
        let should_sync = page_just_finished
            || self.mine.items.len() != self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()).map(|q| q.mine_items_len_seen).unwrap_or(usize::MAX);
        let added = if should_sync {
            let candidates: Vec<String> = self.mine_filtered_indices().into_iter().filter_map(|i| self.mine.items.get(i).map(|it| it.aweme_id.clone())).collect();
            let new_len = self.mine.items.len();
            let a = if let Some(q) = self.panel_video_session.as_mut().and_then(|s| s.mine_q.as_mut()) {
                let a = mine_queue_append_missing(&mut q.queue_ids, &mut q.slot_of_q, &candidates);
                q.mine_items_len_seen = new_len;
                a
            } else {
                0
            };
            a
        } else {
            0
        };
        if page_just_finished {
            let has_err = self.mine.error.is_some();
            let orig_err = self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()).and_then(|q| q.orig_mine_error.clone());
            if let Some(q) = self.panel_video_session.as_mut().and_then(|s| s.mine_q.as_mut()) {
                q.page_waiting = false;
                if has_err {
                    q.page_cooldown_until = Some(Instant::now() + Duration::from_millis(2500));
                }
            }
            if has_err {
                self.mine.error = orig_err;
                self.log_ctl("\"ev\":\"mine_q_page\",\"phase\":\"fail\"");
            } else {
                self.log_ctl(&format!("\"ev\":\"mine_q_page\",\"phase\":\"ok\",\"added\":{}", added));
            }
        }
        if should_sync || page_just_finished {
            self.ui_dirty = true;
        }
    }

    pub(super) unsafe fn mine_detail_handle_request_switch(&mut self, dir: i32, reason: &str) -> bool {
        if self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()).is_none() {
            return false;
        }
        self.pending_advance = false;
        self.ui_dirty = true;
        if dir == 0 || reason == "eio_fallback_next" || reason == "skip_403" {
            return true;
        }
        if !mine_detail_is_user_slide(reason) && reason != "auto_next" {
            return true;
        }
        if self.panel_video_session.as_ref().and_then(|s| s.open_rx.as_ref()).is_some() {
            return true;
        }
        let qlen = self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()).map(|q| q.queue_ids.len()).unwrap_or(0);
        if qlen == 0 {
            return true;
        }
        let base_qpos = self.current
            .and_then(|c| self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()).and_then(|q| q.slot_of_q.iter().position(|slot| *slot == Some(c))))
            .unwrap_or_else(|| self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()).map(|q| q.cur_qpos).unwrap_or(0));
        match mine_queue_step(base_qpos, dir, qlen) {
            MineQueueStep::NoMove => {
                if dir < 0 {
                    self.log_ctl("\"ev\":\"mine_q_boundary\",\"edge\":\"start\"");
                } else if mine_detail_is_user_slide(reason) {
                    self.maybe_request_mine_detail_next_page();
                } else {
                    self.log_ctl("\"ev\":\"mine_q_boundary\",\"edge\":\"end\"");
                }
            }
            MineQueueStep::To(target) => {
                let loaded_slot = self.panel_video_session.as_ref().and_then(|s| s.mine_q.as_ref()).and_then(|q| q.slot_of_q.get(target).copied().flatten());
                match loaded_slot {
                    Some(vidx) if vidx < self.videos.len() => {
                        if let Some(q) = self.panel_video_session.as_mut().and_then(|s| s.mine_q.as_mut()) {
                            q.cur_qpos = target;
                            q.retry_qpos = target;
                        }
                        self.play_error = None;
                        self.play_error_skip = false;
                        self.feed_error = None;
                        self.log_ctl(&format!("\"ev\":\"mine_q_slide\",\"qpos\":{},\"loaded\":1", target));
                        self.begin_switch(vidx, "mine_q_slide");
                    }
                    _ => {
                        self.log_ctl(&format!("\"ev\":\"mine_q_slide\",\"qpos\":{},\"loaded\":0", target));
                        self.request_mine_queue_item_open(target, false);
                    }
                }
            }
        }
        self.ui_dirty = true;
        true
    }

    pub(super) fn poll_panel_responses(&mut self) {
        if let Some(rx) = self.notices_rx.take() {
            match rx.try_recv() {
                Ok(Ok(list)) => {
                    self.notices = list;
                    self.panel_loading = false;
                    self.panel_error = None;
                    self.ui_dirty = true;
                    crate::logln!("[panel] notices loaded count={}", self.notices.len());
                    self.log_ctl(&format!("\"ev\":\"notices\",\"ok\":true,\"count\":{}", self.notices.len()));
                }
                Ok(Err(e)) => {
                    self.panel_loading = false;
                    let t: String = e.chars().take(120).collect();
                    crate::logln!("[panel] notices failed: {}", t);
                    self.log_ctl("\"ev\":\"notices\",\"ok\":false");
                    self.panel_error = Some(e);
                    self.ui_dirty = true;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.notices_rx = Some(rx);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.panel_loading = false;
                    self.panel_error = Some("后台线程已停止".into());
                    self.ui_dirty = true;
                }
            }
        }
        if let Some(rx) = self.chats_rx.take() {
            match rx.try_recv() {
                Ok(Ok(mut list)) => {
                    // 合并本地已读账本：服务端尚未确认清掉的旧未读不能因列表刷新重新冒出；
                    // 若用户在列表返回前已点进某个会话，同样把该会话新未读并入账本。
                    let open_id = if self.im_view == 1 {
                        self.im_cur.as_ref().map(|c| c.id.clone())
                    } else {
                        None
                    };
                    let local_changed = self.im_ledger.apply_server_list(&mut list, open_id.as_deref());
                    if local_changed {
                        self.unread_messages_gen = self.unread_messages_gen.wrapping_add(1);
                    }
                    self.chats = list;
                    self.sync_unread_messages_from_chats();
                    self.unread_message_fails = 0;
                    self.unread_message_paused = false;
                    self.unread_next_messages = Some(Instant::now() + im_unread::unread_message_interval());
                    self.panel_loading = false;
                    self.panel_error = None;
                    self.persist_im_chats_cache();
                    self.ui_dirty = true;
                    crate::logln!("[panel] chats loaded count={} unread_total={}", self.chats.len(), self.unread_messages);
                    self.log_ctl(&format!("\"ev\":\"chats\",\"ok\":true,\"count\":{},\"unread\":{}", self.chats.len(), self.unread_messages));
                }
                Ok(Err(e)) => {
                    self.panel_loading = false;
                    let t: String = e.chars().take(120).collect();
                    crate::logln!("[panel] chats failed: {}", t);
                    self.log_ctl("\"ev\":\"chats\",\"ok\":false");
                    if self.chats.is_empty() {
                        self.panel_error = Some(e);
                    }
                    self.ui_dirty = true;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.chats_rx = Some(rx);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.panel_loading = false;
                    if self.chats.is_empty() {
                        self.panel_error = Some("后台线程已停止".into());
                    }
                    self.ui_dirty = true;
                }
            }
        }
    }
}

#[cfg(test)]
mod panel_video_detail_tests {
    use super::{mine_detail_is_user_slide, mine_queue_append_missing, mine_queue_step, panel_video_error_text, MineQueueStep};

    #[test]
    fn panel_detail_error_uses_play_failed_text() {
        assert_eq!(panel_video_error_text(true, true), "播放失败");
        assert_eq!(panel_video_error_text(false, true), "播放失败");
    }

    #[test]
    fn non_panel_error_text_unchanged() {
        assert_eq!(panel_video_error_text(true, false), "信息流加载失败");
        assert_eq!(panel_video_error_text(false, false), "播放失败");
    }

    #[test]
    fn mine_queue_step_stops_at_bounds_without_wrap() {
        assert_eq!(mine_queue_step(0, -1, 10), MineQueueStep::NoMove);
        assert_eq!(mine_queue_step(9, 1, 10), MineQueueStep::NoMove);
        assert_eq!(mine_queue_step(0, 1, 1), MineQueueStep::NoMove);
        assert_eq!(mine_queue_step(0, -1, 1), MineQueueStep::NoMove);
        assert_eq!(mine_queue_step(0, 1, 0), MineQueueStep::NoMove);
        assert_eq!(mine_queue_step(0, 0, 5), MineQueueStep::NoMove);
    }

    #[test]
    fn mine_queue_step_moves_exact_neighbors_in_bounds() {
        assert_eq!(mine_queue_step(4, 1, 10), MineQueueStep::To(5));
        assert_eq!(mine_queue_step(4, -1, 10), MineQueueStep::To(3));
        assert_eq!(mine_queue_step(5, -1, 10), MineQueueStep::To(4));
        assert_eq!(mine_queue_step(8, 1, 10), MineQueueStep::To(9));
    }

    #[test]
    fn mine_queue_user_slide_reasons_exclude_auto_and_recovery() {
        for r in ["wheel", "key_prev", "key_next", "arrow_prev", "arrow_next"] {
            assert!(mine_detail_is_user_slide(r), "user slide reason {r} should pass");
        }
        for r in ["auto_next", "eio_fallback_next", "skip_403", "not_interested", "stall_retry"] {
            assert!(!mine_detail_is_user_slide(r), "non-user slide reason {r} must not pass");
        }
    }

    #[test]
    fn mine_queue_append_missing_dedups_and_keeps_slot_alignment() {
        let mut q = vec!["a".to_string()];
        let mut s = vec![None];
        let cand = vec!["b".to_string(), "a".to_string(), "".to_string(), "  ".to_string(), "c".to_string()];
        let added = mine_queue_append_missing(&mut q, &mut s, &cand);
        assert_eq!(added, 2);
        assert_eq!(q, vec!["a".to_string(), "b".to_string(), "c".to_string()]);
        assert_eq!(s.len(), q.len());
        assert!(s.iter().all(|x| x.is_none()));
    }
}
