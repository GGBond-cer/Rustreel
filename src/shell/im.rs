use super::*;

impl Shell {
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

    pub(super) fn open_notice_video(&mut self, aweme_id: String) {
        if self.open_video_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        if self.cmd_tx.send(FeedCmd::OpenAweme { aweme_id, reply: tx }).is_ok() {
            self.open_video_rx = Some(rx);
            self.toast_msg("正在打开视频…");
            self.log_ctl("\"ev\":\"open_notice_video\",\"phase\":\"request\"");
        } else {
            self.toast_msg("后台线程已停止");
        }
    }
}
