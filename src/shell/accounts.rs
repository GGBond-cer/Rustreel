use super::*;

impl Shell {
    fn start_login_page(&mut self) {
        let had_web = if let Some(mut w) = self.login_ui.web.take() {
            w.destroy();
            true
        } else {
            false
        };
        let had_guard = if let Some(mut gr) = self.guard_refresh.take() {
            gr.destroy();
            true
        } else {
            false
        };
        self.clear_pending_guard_replies(None);
        let had_hidden = self.reply_page_fetch.is_some();
        if had_hidden {
            self.recycle_hidden_page("login page opened");
        }
        self.login_ui.reset_qr();
        self.login_ui.guard_pending_cookies = None;
        self.login_ui.guard_started_at = None;
        self.login_ui.cookie_err_count = 0;
        self.login_ui.status = "正在打开抖音官方登录页…".to_string();
        self.login_ui.status_bad = false;
        // 保留持久化 Profile 与 HTTP 缓存：s_v_web_id、ttwid 等安全 SDK 状态与已缓存静态 JS 能让官方 getQrcode 秒回。
        // 旧代码每次打开都 reset_persistent_profile（UI 线程最多重试 ~1.9s 且删缓存），冷启 SPA + 重新设备风控是首码慢的主因；
        // 显式退出登录时 logout_ui 已经清理过 Profile，正常关弹窗再开无需重复清。
        if had_web || had_guard || had_hidden || Self::webview2_child_alive() {
            // 不依赖固定毫秒数：轮询到旧 WebView2 浏览器子进程真正退出后再创建，
            // 并保留 120ms 缓冲让 WebView2 Loader 释放同 Profile 的环境状态。
            let now = Instant::now();
            self.login_ui.web_open_due = Some(now + Duration::from_millis(120));
            self.login_ui.web_open_wait_since = Some(now);
            crate::logln!(
                "[login] deferring WebView2 open until previous browser process exits (had_web={} had_guard={} had_hidden={} child_alive={})",
                had_web,
                had_guard,
                had_hidden,
                Self::webview2_child_alive()
            );
            self.ui_dirty = true;
            return;
        }
        self.open_login_web_now();
    }

    fn open_login_web_now(&mut self) {
        if !self.login_ui.modal || self.login_ui.web.is_some() {
            return;
        }
        let profile_dir = crate::weblogin::profile_dir(&self.opts.state_dir);
        let (cw, ch) = self.logical_size();
        // Hidden full-page layout size; host window is placed offscreen by WebLogin::open.
        let rect = ui::login_web_rect(cw, ch, true);
        match crate::weblogin::WebLogin::open(self.hwnd, rect, ui::ui_scale(), profile_dir) {
            Ok(w) => {
                crate::logln!("[login] WebView2 official login page opened (persistent profile kept, profile_reset=0, native QR mode)");
                self.login_ui.web = Some(w);
            }
            Err(e) => {
                crate::logln!("[login] WebView2 open failed: {}", e);
                self.login_ui.status = format!("登录组件不可用：{}", e);
                self.login_ui.status_bad = true;
            }
        }
        self.ui_dirty = true;
    }

    pub(super) fn tick_login_open_pending(&mut self) {
        if !self.login_ui.modal || self.login_ui.web.is_some() {
            self.login_ui.web_open_due = None;
            self.login_ui.web_open_wait_since = None;
            return;
        }
        let Some(due) = self.login_ui.web_open_due else { return };
        let now = Instant::now();
        if now < due {
            return;
        }
        if Self::webview2_child_alive() {
            let waited = self
                .login_ui
                .web_open_wait_since
                .map(|t| t.elapsed())
                .unwrap_or_default();
            if waited >= Duration::from_millis(6000) {
                crate::logln!(
                    "[login] deferred WebView2 open timed out after {}ms waiting for previous browser process exit",
                    waited.as_millis()
                );
                self.login_ui.web_open_due = None;
                self.login_ui.web_open_wait_since = None;
                self.login_ui.status = "登录页暂时无法打开，请重新点击登录".to_string();
                self.login_ui.status_bad = true;
                self.ui_dirty = true;
            }
            return;
        }
        let waited = self
            .login_ui
            .web_open_wait_since
            .map(|t| t.elapsed())
            .unwrap_or_default();
        self.login_ui.web_open_due = None;
        self.login_ui.web_open_wait_since = None;
        crate::logln!(
            "[login] previous WebView2 browser process exited after {}ms; opening login page",
            waited.as_millis()
        );
        self.open_login_web_now();
    }

    pub(super) fn open_login_modal(&mut self) {
        if self.login_ui.logged_in && !self.login_ui.expired {
            self.toggle_overlay(Overlay::AccountMenu);
            self.side_panel = ui::PANEL_NONE;
            self.ui_dirty = true;
            return;
        }
        if self.login_ui.web_open_due.is_some() {
            return;
        }
        self.login_ui.modal = true;
        self.close_overlay(Overlay::AccountMenu);
        self.side_panel = ui::PANEL_NONE;
        self.clear_context_menu();
        self.close_overlay(Overlay::Share);
        self.start_login_page();
        self.log_ctl("\"ev\":\"login_modal\",\"open\":true");
    }

    pub(super) fn close_login_modal(&mut self) {
        if self.follow_verify.is_some() {
            self.cancel_follow_verify("已取消身份验证");
            self.toast_msg("已取消身份验证");
            return;
        }
        if let Some(mut w) = self.login_ui.web.take() {
            w.destroy();
        }
        self.login_ui.reset_qr();
        self.login_ui.modal = false;
        self.close_overlay(Overlay::AccountMenu);
        self.login_ui.status.clear();
        self.login_ui.status_bad = false;
        self.login_ui.guard_pending_cookies = None;
        self.login_ui.guard_started_at = None;
        self.ui_dirty = true;
        crate::logln!("[login] login modal closed by user; login profile kept for next attempt/refresh");
        self.log_ctl("\"ev\":\"login_modal\",\"open\":false");
    }

    pub(super) fn finish_web_login(&mut self, cookies: Vec<(String, String)>, guard: Option<crate::guard::GuardMaterial>) {
        crate::logln!(
            "[login] finish start (cookie_count={}, guard_captured={}) - destroying WebView2",
            cookies.len(),
            guard.is_some()
        );
        let has_ms = cookies.iter().any(|(k, v)| k == "msToken" && !v.is_empty());
        crate::logln!("[login] captured cookie snapshot has_msToken={}", has_ms);
        // Capture done: tear down WebView2 + host window; keep persistent profile for guard refresh.
        if let Some(mut w) = self.login_ui.web.take() {
            w.destroy();
        }
        crate::logln!("[login] finish: WebView2 destroyed (persistent profile kept)");
        match &guard {
            Some(g) => match crate::guard::save_guard(&self.opts.state_dir, g) {
                Ok(()) => crate::logln!("[login] ticket-guard material saved (DPAPI encrypted guard.json)"),
                Err(e) => crate::logln!("[login] save guard material failed: {}", e),
            },
            None => crate::logln!("[login] ticket-guard material not captured; reply expansion will use hidden same-profile refresh"),
        }
        self.login_ui.guard_pending_cookies = None;
        self.login_ui.guard_started_at = None;
        self.login_ui.reset_qr();
        let mut cookies = cookies;
        let has_ttwid = cookies.iter().any(|(k, v)| k == "ttwid" && !v.is_empty());
        if !has_ttwid {
            let tw = self.ttwid_from_state();
            if !tw.is_empty() {
                cookies.push(("ttwid".to_string(), tw));
            }
        }
        self.login_ui.status = "已获得官方登录凭据，正在读取用户信息…".to_string();
        self.login_ui.status_bad = false;
        self.ui_dirty = true;
        crate::logln!("[login] official session cookies captured count={}; WebView2 destroyed; finishing in background", cookies.len());

        // Never block the UI thread on the profile HTTP request (up to several seconds):
        // fetch profile + DPAPI-save on a worker and deliver the session back via channel.
        let state_dir = self.opts.state_dir.clone();
        let (tx, rx) = std::sync::mpsc::channel::<Result<crate::login::LoginSession, String>>();
        self.login_ui.pending = Some(rx);
        let cancel = Arc::new(AtomicBool::new(false));
        self.login_ui.pending_cancel = cancel.clone();
        let spawned = std::thread::Builder::new().name("dy-login-finish".into()).spawn(move || {
            if cancel.load(Ordering::Acquire) {
                crate::logln!("[login] login cancelled before finish; credentials discarded");
                return;
            }
            let mut cookies = cookies;
            let (profile, set_cookies) = match crate::login::fetch_profile(&cookies) {
                Ok(p) => {
                    crate::logln!(
                        "[login] profile ok nickname_len={} avatar={} unique_len={} uid_len={}",
                        p.nickname.chars().count(),
                        if p.avatar_url.is_empty() { 0 } else { 1 },
                        p.unique_id.len(),
                        p.uid.len()
                    );
                    let sc = p.set_cookies.clone();
                    (p, sc)
                }
                Err(e) => {
                    crate::logln!("[login] profile fetch failed: {}", e);
                    (
                        crate::login::ProfileInfo {
                            nickname: "抖音用户".to_string(),
                            avatar_url: String::new(),
                            unique_id: String::new(),
                            uid: String::new(),
                            set_cookies: Vec::new(),
                        },
                        Vec::new(),
                    )
                }
            };
            if !set_cookies.is_empty() {
                let merged = crate::login::merge_set_cookie_headers(&mut cookies, &set_cookies);
                if merged > 0 {
                    crate::logln!("[login] profile merged set-cookie count={}", merged);
                }
            }
            if cancel.load(Ordering::Acquire) {
                crate::logln!("[login] login cancelled during finish; credentials discarded");
                return;
            }
            let sess = crate::login::LoginSession {
                cookies,
                nickname: profile.nickname,
                avatar_url: profile.avatar_url,
                unique_id: profile.unique_id,
                uid: profile.uid,
                saved_unix: crate::login::now_s(),
            };
            let res = match crate::login::save_session(&state_dir, &sess) {
                Ok(()) => {
                    crate::logln!(
                        "[login] success (DPAPI encrypted) cookies={} nickname_len={} unique_id_len={} uid_len={}",
                        sess.cookies.len(),
                        sess.nickname.chars().count(),
                        sess.unique_id.len(),
                        sess.uid.len()
                    );
                    Ok(sess)
                }
                Err(e) => {
                    crate::logln!("[login] save encrypted session failed: {}", e);
                    Err(format!("{}", e))
                }
            };
            let _ = tx.send(res);
        });
        if spawned.is_err() {
            self.login_ui.pending = None;
            self.login_ui.status = "登录收尾线程启动失败，请关闭弹窗后重试".to_string();
            self.login_ui.status_bad = true;
        }
    }

    pub(super) fn set_login_status(&mut self, s: &str, bad: bool) {
        if self.login_ui.status != s || self.login_ui.status_bad != bad {
            self.login_ui.status = s.to_string();
            self.login_ui.status_bad = bad;
            self.ui_dirty = true;
        }
    }

    fn set_login_verify(&mut self, verify: bool) {
        if self.login_ui.verify == verify {
            return;
        }
        self.login_ui.verify = verify;
        let (cw, ch) = self.logical_size();
        let rect = ui::login_web_rect(cw, ch, true);
        if let Some(w) = self.login_ui.web.as_mut() {
            w.show_official_page(verify, rect, ui::ui_scale());
        }
        if !verify {
            unsafe {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(self.hwnd);
            }
        }
        crate::logln!(
            "[login] login mode switched: {}",
            if verify {
                "official verification page visible"
            } else {
                "native QR panel, official page hidden"
            }
        );
        self.ui_dirty = true;
    }

    pub(super) fn apply_qr_state(&mut self, res: Result<crate::weblogin::QrState, String>) {
        let st = match res {
            Ok(st) => {
                self.login_ui.qr_err_count = 0;
                st
            }
            Err(e) => {
                self.login_ui.qr_err_count = self.login_ui.qr_err_count.saturating_add(1);
                let n = self.login_ui.qr_err_count;
                if n == 1 || n == 10 || n == 50 {
                    crate::logln!("[login] qr state read failed (count={}): {}", n, e);
                }
                if n == 10 && !self.login_ui.status_bad {
                    self.set_login_status("读取官方二维码状态失败，正在重试…", false);
                    self.login_ui.qr_err_count = 0;
                }
                return;
            }
        };
        if st.verify {
            self.login_ui.qr_refresh_started_at = None;
            self.set_login_verify(true);
            self.set_login_status("请在官方页面完成安全验证，完成后自动继续登录", false);
            return;
        }
        if self.login_ui.verify {
            self.set_login_verify(false);
        }
        let old_scanned = self.login_ui.qr_scanned;
        let old_signed_in = self.login_ui.qr_signed_in;
        let was_expired = self.login_ui.qr_expired;
        self.login_ui.qr_scanned = st.scanned;
        self.login_ui.qr_signed_in = st.signed_in;
        if old_scanned != st.scanned || old_signed_in != st.signed_in {
            crate::logln!(
                "[login] official page state: scanned={} signed_in={} expired={} verify={}",
                st.scanned,
                st.signed_in,
                st.expired,
                st.verify
            );
            self.ui_dirty = true;
        }
        if st.scanned {
            self.login_ui.qr_expired = false;
            // 已进入手机确认阶段，撤销尚未落地的刷新等待，绝不在用户确认途中重载页面。
            self.login_ui.qr_refresh_started_at = None;
        }
        if !st.src.is_empty() {
            let hash = fnv1a64(st.src.as_bytes());
            if hash != self.login_ui.qr_src_hash {
                let decoded = crate::weblogin::data_url_image_bytes(&st.src)
                    .and_then(|b| crate::imgcache::decode_qr_png(&b))
                    .and_then(|(w, h, px)| {
                        if crate::weblogin::qr_image_looks_valid(w, h, &px) {
                            Ok((w, h, px))
                        } else {
                            Err("二维码像素特征校验未通过（疑似占位图）".into())
                        }
                    });
                match decoded {
                    Ok((w, h, px)) => {
                        let now = Instant::now();
                        if let Some(t0) = self.login_ui.qr_refresh_started_at.take() {
                            crate::logln!(
                                "[login] QR refresh completed in {:.0}ms",
                                t0.elapsed().as_secs_f32() * 1000.0
                            );
                        }
                        self.login_ui.qr_rev = self.login_ui.qr_rev.wrapping_add(1);
                        let key = format!("qr-{}", self.login_ui.qr_rev);
                        self.login_ui.qr = Some(LoginQrPix { key, w, h, px });
                        self.login_ui.qr_src_hash = hash;
                        self.login_ui.qr_issued_at = Some(now);
                        self.login_ui.qr_decode_err_hash = 0;
                        self.login_ui.qr_expired = false;
                        self.login_ui.qr_stall_reloaded = false;
                        crate::logln!("[login] official QR decoded {}x{}", w, h);
                        self.ui_dirty = true;
                    }
                    Err(e) => {
                        if self.login_ui.qr_decode_err_hash != hash {
                            self.login_ui.qr_decode_err_hash = hash;
                            crate::logln!("[login] official QR decode failed: {}", e);
                        }
                        if self.login_ui.qr.is_none() && !st.expired {
                            self.set_login_status("读取官方二维码失败，正在重试…", false);
                        }
                    }
                }
            }
        }

        // 官方过期状态严格以页面 #douyin_login_comp_scan_code_qrcode_expired 为准（官方 JS 不写死固定秒数 TTL，
        // 由服务端 status=4/5/expired 驱动，且出遮罩前官方已内部静默换码最多 5 次）。
        // 记录每张码真实存活时长（只记录毫秒，不记录 token/URL），便于核对官方超时规律。
        if st.expired && !was_expired {
            if let Some(t0) = self.login_ui.qr_issued_at {
                crate::logln!(
                    "[login] official QR reported expired after {:.1}s",
                    t0.elapsed().as_secs_f32()
                );
            }
        }
        self.login_ui.qr_expired = st.expired && !st.scanned;
        if self.login_ui.qr_expired != was_expired {
            self.ui_dirty = true;
        }

        let opened_secs = self
            .login_ui
            .web
            .as_ref()
            .map(|w| w.opened_for().as_secs())
            .unwrap_or(0);
        if st.scanned {
            self.set_login_status("已扫码，请在手机上确认登录", false);
        } else if st.signed_in {
            self.login_ui.qr_refresh_started_at = None;
            self.set_login_status("已确认登录，正在读取登录状态…", false);
        } else if self.login_ui.qr_expired {
            let manual_recent = self
                .login_ui
                .qr_manual_refresh_at
                .map(|t| t.elapsed().as_secs() < 6)
                .unwrap_or(false);
            if self.login_ui.qr_auto_refreshes < 2
                && !manual_recent
                && self.login_ui.qr_refresh_started_at.is_none()
                && self.login_ui.guard_pending_cookies.is_none()
            {
                self.manual_refresh_login_qr(true);
                return;
            }
            if self.login_ui.qr_refresh_started_at.is_some() {
                self.set_login_status("二维码已过期，正在重新获取…", false);
            } else {
                self.set_login_status("二维码已过期，点击「刷新二维码」立即换新", false);
            }
        } else if self.login_ui.qr_refresh_started_at.is_some() {
            self.set_login_status("正在刷新二维码…", false);
        } else if !st.src.is_empty() || self.login_ui.qr.is_some() {
            self.set_login_status("打开抖音 App，点击左上角 ≡ 扫一扫", false);
        } else if opened_secs >= 12 {
            self.set_login_status("二维码加载较慢，请检查网络或点击「刷新二维码」", false);
        } else {
            self.set_login_status("正在获取官方登录二维码…", false);
        }
    }

    /// 刷新二维码（手动按钮 auto=false；官方过期自动兜底 auto=true）。
    /// - 非过期状态手动换码：保留 Profile/HTTP 缓存原地 `load_url(LOGIN_URL)`，干净重置官方 `M.current`/`S.current` 等全部 ref。
    /// - 过期状态：优先原地点击官方 `#douyin_login_comp_scan_code_qrcode_expired`（走官方 `onRefresh` 秒级换 token 与新图）；
    ///   若因官方 `F()` 不清 `M.current` 导致 3.2s 内仍无新码/再次过期，由看门狗自动升级为一次原地干净重载。
    pub(super) fn manual_refresh_login_qr(&mut self, auto: bool) {
        if !self.login_ui.modal || self.login_ui.verify || self.login_ui.qr_scanned {
            return;
        }
        if self.login_ui.guard_pending_cookies.is_some() {
            return;
        }
        let now = Instant::now();
        if auto {
            if self.login_ui.qr_auto_refreshes >= 2 {
                return;
            }
            if self
                .login_ui
                .qr_last_auto_refresh
                .map(|t| now.duration_since(t).as_secs() < 10)
                .unwrap_or(false)
            {
                return;
            }
            self.login_ui.qr_auto_refreshes += 1;
            self.login_ui.qr_last_auto_refresh = Some(now);
        } else {
            if self
                .login_ui
                .qr_manual_refresh_at
                .map(|t| now.duration_since(t).as_secs_f32() < 2.5)
                .unwrap_or(false)
            {
                return;
            }
            self.login_ui.qr_manual_refresh_at = Some(now);
        }

        if self.login_ui.web.is_none() {
            crate::logln!("[login] refresh requested but WebLogin missing; reopening login page");
            self.start_login_page();
            return;
        }

        self.login_ui.qr_err_count = 0;
        self.login_ui.qr_decode_err_hash = 0;
        self.login_ui.qr_reload_fallback_done = false;

        if self.login_ui.qr_expired {
            if let Some(w) = self.login_ui.web.as_mut() {
                if let Err(e) = w.refresh_qr_official() {
                    crate::logln!("[login] official refresh click failed: {}; reload directly", e);
                    let _ = w.reload_login_page();
                    self.login_ui.qr_reload_fallback_done = true;
                }
            }
            self.login_ui.qr_refresh_started_at = Some(now);
            self.login_ui.qr_refresh_prev_hash = self.login_ui.qr_src_hash;
            self.set_login_status("二维码已过期，正在重新获取…", false);
            crate::logln!("[login] {} QR refresh via official onRefresh", if auto { "auto" } else { "manual" });
        } else {
            if let Some(w) = self.login_ui.web.as_mut() {
                if let Err(e) = w.reload_login_page() {
                    crate::logln!("[login] reload_login_page failed: {}", e);
                }
            }
            self.login_ui.qr = None;
            self.login_ui.qr_src_hash = 0;
            self.login_ui.qr_expired = false;
            self.login_ui.qr_refresh_started_at = None;
            self.login_ui.page_loaded = false;
            self.set_login_status("正在刷新二维码…", false);
            crate::logln!("[login] {} QR refresh via clean in-place reload (profile kept)", if auto { "auto" } else { "manual" });
        }
        self.ui_dirty = true;
    }

    pub(super) fn tick_qr_refresh_watchdog(&mut self) {
        if !self.login_ui.modal || self.login_ui.web.is_none() || self.login_ui.verify {
            return;
        }
        if self.login_ui.qr_scanned || self.login_ui.qr_signed_in || self.login_ui.guard_pending_cookies.is_some() {
            self.login_ui.qr_refresh_started_at = None;
            return;
        }
        if let Some(t0) = self.login_ui.qr_refresh_started_at {
            if t0.elapsed() >= Duration::from_millis(3200) {
                self.login_ui.qr_refresh_started_at = None;
                if !self.login_ui.qr_reload_fallback_done {
                    self.login_ui.qr_reload_fallback_done = true;
                    crate::logln!("[login] official onRefresh produced no new QR within 3.2s (likely M.current>=5); escalating to clean in-place reload");
                    self.login_ui.qr = None;
                    self.login_ui.qr_src_hash = 0;
                    self.login_ui.qr_expired = false;
                    self.login_ui.page_loaded = false;
                    if let Some(w) = self.login_ui.web.as_mut() {
                        let _ = w.reload_login_page();
                    }
                    self.set_login_status("正在重新获取二维码，请稍候…", false);
                    self.ui_dirty = true;
                }
            }
        }

        // 首次拉码兜底：若打开超过 15s 仍完全没有二维码（且不在过期/验证/扫码中），自动原地重载一次。
        let opened_ms = self.login_ui.web.as_ref().map(|w| w.opened_for().as_millis()).unwrap_or(0);
        if self.login_ui.qr.is_none()
            && !self.login_ui.qr_expired
            && self.login_ui.qr_refresh_started_at.is_none()
            && !self.login_ui.qr_stall_reloaded
            && opened_ms >= 15_000
        {
            self.login_ui.qr_stall_reloaded = true;
            crate::logln!("[login] no QR after 15s; triggering one clean in-place reload");
            if let Some(w) = self.login_ui.web.as_mut() {
                let _ = w.reload_login_page();
            }
            self.login_ui.page_loaded = false;
            self.set_login_status("二维码加载较慢，已重新拉取…", false);
            self.ui_dirty = true;
        }
    }

    pub(super) fn ext_account_cookie_for(&self, platform: &str) -> Option<String> {
        if platform == "douyu" && self.douyu_login_fetch_failed {
            return None;
        }
        let acc = if platform == "bilibili" && !self.account_expired[1] {
            self.account_store.bilibili.as_ref()
        } else if platform == "douyu" && !self.account_expired[2] {
            self.account_store.douyu.as_ref()
        } else {
            None
        };
        acc.map(|a| a.cookie.trim().to_string()).filter(|c| !c.is_empty())
    }

    pub(super) fn note_douyu_login_failed(&mut self, reason: &str, room_id: &str, req: u32) {
        let newly = douyu_session_mark_failed(&mut self.douyu_login_fetch_failed);
        let guest_req = douyu_guest_request_rate("douyu", req);
        crate::logln!(
            "[live] douyu guest fallback reason={} room={} req={} auth=guest",
            reason,
            room_id,
            guest_req
        );
        if newly {
            self.toast_msg("登录取流失败，已用游客画质");
        }
    }

    fn sync_ext_follow_accounts(&mut self) {
        for (i, platform) in [(0usize, 1usize), (1usize, 2usize)] {
            let logged = if platform == 1 {
                self.account_store.bilibili.is_some() && !self.account_expired[1]
            } else {
                self.account_store.douyu.is_some() && !self.account_expired[2]
            };
            self.ext_follows[i].platform = platform;
            if logged {
                self.ext_follows[i].logged_in = true;
            } else {
                let was = self.ext_follows[i].logged_in;
                if was || !self.ext_follows[i].rows.is_empty() || !self.ext_follows[i].rooms.is_empty() || self.ext_follow_rx[i].is_some() {
                    self.ext_follow_gen[i] = self.ext_follow_gen[i].wrapping_add(1);
                    self.ext_follow_rx[i] = None;
                    self.ext_follows[i].rows.clear();
                    self.ext_follows[i].rooms.clear();
                }
                self.ext_follows[i].logged_in = false;
            }
        }
    }

    pub(super) fn mine_toggle_save_login(&mut self) {
        self.save_login_info = !self.save_login_info;
        self.save_prefs();
        self.ui_dirty = true;
        let msg = if self.save_login_info { "已开启保存登录信息" } else { "已关闭保存登录信息（下次启动生效）" };
        self.toast_msg(msg);
    }

    pub(super) fn current_account_platform(&self) -> usize {
        if let Some(r) = self.live_room.as_ref() {
            if r.platform.contains("bili") { return 1; }
            if r.platform.contains("douyu") { return 2; }
            if r.platform.contains("douyin") { return 0; }
        }
        if self.browse_page_kind() == ui::BROWSE_LIVE_EXT && matches!(self.live_platform, 1 | 2) {
            return self.live_platform;
        }
        0
    }

    pub(super) fn save_account_store(&mut self) {
        if let Err(e) = crate::accounts::save_store(&self.opts.state_dir, &self.account_store) {
            crate::logln!("[accounts] save failed: {}", e);
        }
    }

    pub(super) fn apply_danmu_account_updates(&mut self, updates: Vec<crate::live_ext::danmu::BiliAccountUpdate>) {
        if updates.is_empty() {
            return;
        }
        let cur_uid = self.account_store.bilibili.as_ref().map(|a| a.uid.clone());
        let mut cookie_changed = false;
        let mut expired_changed = false;
        for update in updates {
            match update {
                crate::live_ext::danmu::BiliAccountUpdate::Cookies { account_uid, set_cookies } => {
                    if set_cookies.is_empty() || cur_uid.as_deref() != Some(account_uid.as_str()) {
                        continue;
                    }
                    if let Some(acc) = self.account_store.bilibili.as_mut() {
                        let merged = crate::accounts::merge_set_cookies(&acc.cookie, &set_cookies, &[]);
                        if merged != acc.cookie {
                            acc.cookie = merged;
                            cookie_changed = true;
                        }
                    }
                }
                crate::live_ext::danmu::BiliAccountUpdate::Expired { account_uid, reason } => {
                    if cur_uid.as_deref() != Some(account_uid.as_str()) {
                        continue;
                    }
                    if !self.account_expired[1] {
                        self.account_expired[1] = true;
                        expired_changed = true;
                        crate::logln!("[accounts] bili login marked expired by danmu reason={}", reason.chars().take(80).collect::<String>());
                    }
                }
            }
        }
        if cookie_changed {
            self.save_account_store();
            crate::logln!("[accounts] bili cookie refreshed by danmu");
        }
        if expired_changed {
            self.refresh_account_rows();
            self.toast_msg("B站登录态已过期，请重新登录");
            self.ui_dirty = true;
        }
    }

    pub(super) fn refresh_account_rows(&mut self) {
        let now_logged = self.login_ui.logged_in && !self.login_ui.expired;
        if now_logged && !self.last_douyin_logged {
            self.account_store.douyin_last_login = crate::accounts::today_string();
            self.save_account_store();
        }
        self.last_douyin_logged = now_logged;
        if self.account_store.douyin_last_login.is_empty() && now_logged {
            self.account_store.douyin_last_login = crate::accounts::today_string();
            self.save_account_store();
        }
        let dy_last = if self.account_store.douyin_last_login.is_empty() {
            crate::accounts::today_string()
        } else {
            self.account_store.douyin_last_login.clone()
        };
        let mut rows = Vec::with_capacity(3);
        rows.push(crate::ui::AccountRowUi {
            platform: String::from("抖音"),
            nickname: if self.login_ui.user_name.is_empty() { String::from("抖音用户") } else { self.login_ui.user_name.clone() },
            avatar: self.login_ui.user_avatar.clone(),
            logged_in: self.login_ui.logged_in,
            expired: self.login_ui.expired || self.account_expired[0],
            checking: self.account_checking[0],
            last_login: dy_last,
        });
        let bili_logged = self.account_store.bilibili.is_some();
        let b = self.account_store.bilibili.clone().unwrap_or_default();
        rows.push(crate::ui::AccountRowUi {
            platform: String::from("B站"),
            nickname: if b.nickname.is_empty() { String::from("B站用户") } else { b.nickname.clone() },
            avatar: b.avatar.clone(),
            logged_in: bili_logged,
            expired: bili_logged && self.account_expired[1],
            checking: self.account_checking[1],
            last_login: if b.last_login.is_empty() { crate::accounts::today_string() } else { b.last_login.clone() },
        });
        let douyu_logged = self.account_store.douyu.is_some();
        let d = self.account_store.douyu.clone().unwrap_or_default();
        rows.push(crate::ui::AccountRowUi {
            platform: String::from("斗鱼"),
            nickname: if d.nickname.is_empty() { String::from("斗鱼用户") } else { d.nickname.clone() },
            avatar: d.avatar.clone(),
            logged_in: douyu_logged,
            expired: douyu_logged && self.account_expired[2],
            checking: self.account_checking[2],
            last_login: if d.last_login.is_empty() { crate::accounts::today_string() } else { d.last_login.clone() },
        });
        self.account_rows_ui = rows;
        self.sync_ext_follow_accounts();
    }

    pub(super) fn topbar_account_info(&self) -> (bool, String, String, bool) {
        let p = self.current_account_platform();
        let row = self.account_rows_ui.get(p).cloned().unwrap_or_default();
        let expired = row.logged_in && row.expired && self.account_store.expire_notify;
        (row.logged_in, row.avatar, row.nickname, expired)
    }

    pub(super) fn close_qr_login(&mut self, mark_done: bool) {
        if let Some(c) = self.qr_cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        if let Some(q) = self.qr_login.as_mut() {
            if mark_done { q.done = true; }
        }
        self.qr_login = None;
        self.qr_rx = None;
        self.ui_dirty = true;
    }

    pub(super) fn start_qr_login(&mut self, platform: usize) {
        if platform == 0 {
            if self.login_ui.logged_in && !self.login_ui.expired {
                return;
            }
            self.open_login_modal();
            return;
        }
        self.close_qr_login(false);
        self.qr_gen = self.qr_gen.wrapping_add(1);
        let gen = self.qr_gen;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_t = cancel.clone();
        let (tx, rx) = std::sync::mpsc::channel::<QrMsg>();
        self.qr_cancel = Some(cancel);
        self.qr_rx = Some(rx);
        self.qr_login = Some(QrLoginState {
            platform,
            gen,
            qr: None,
            started: Instant::now(),
            expires: Duration::from_secs(180),
            status: String::from("正在获取二维码…"),
            status_bad: false,
            busy: true,
            expired: false,
            done: false,
        });
        self.account_expanded = None;
        self.ui_dirty = true;
        let spawned = std::thread::Builder::new().name("account-qr-login".into()).spawn(move || {
            let challenge = if platform == 1 { crate::accounts::bili_generate() } else { crate::accounts::douyu_generate() };
            let ch = match challenge {
                Ok(c) => c,
                Err(e) => { let _ = tx.send(QrMsg::Failed { gen, msg: e }); return; }
            };
            let Some(qr) = crate::qr::encode(&ch.url) else {
                let _ = tx.send(QrMsg::Failed { gen, msg: String::from("二维码生成失败：内容过长") });
                return;
            };
            let expires = Duration::from_secs(ch.expires_in);
            if tx.send(QrMsg::Ready { gen, platform, qr, status: String::from("等待扫码"), expires }).is_err() {
                return;
            }
            let started = Instant::now();
            let cookie = ch.cookie.clone();
            let mut fails = 0u32;
            loop {
                for _ in 0..20 {
                    if cancel_t.load(Ordering::Relaxed) { return; }
                    std::thread::sleep(Duration::from_millis(100));
                }
                if cancel_t.load(Ordering::Relaxed) { return; }
                if started.elapsed() >= expires {
                    let _ = tx.send(QrMsg::Status { gen, status: String::from("二维码已过期"), bad: true, expired: true });
                    return;
                }
                let poll = if platform == 1 { crate::accounts::bili_poll(&ch.code) } else { crate::accounts::douyu_poll(&ch.code, &cookie) };
                match poll {
                    Ok(crate::accounts::QrPoll::Waiting) => { fails = 0; }
                    Ok(crate::accounts::QrPoll::Scanned) => {
                        fails = 0;
                        let _ = tx.send(QrMsg::Status { gen, status: String::from("已扫描，请在手机上确认"), bad: false, expired: false });
                    }
                    Ok(crate::accounts::QrPoll::Expired(msg)) => {
                        let _ = tx.send(QrMsg::Status { gen, status: msg, bad: true, expired: true });
                        return;
                    }
                    Ok(crate::accounts::QrPoll::Success(account)) => {
                        let _ = tx.send(QrMsg::Success { gen, platform, account, saved_expired_reason: None });
                        return;
                    }
                    Ok(crate::accounts::QrPoll::SavedExpired(account, reason)) => {
                        let _ = tx.send(QrMsg::Success { gen, platform, account, saved_expired_reason: Some(reason) });
                        return;
                    }
                    Err(e) => {
                        fails += 1;
                        if fails >= 3 {
                            let _ = tx.send(QrMsg::Failed { gen, msg: e });
                            return;
                        }
                    }
                }
            }
        });
        if spawned.is_err() {
            self.close_qr_login(false);
            self.toast_msg("无法启动扫码登录");
        }
    }

    pub(super) fn account_logout(&mut self, platform: usize) {
        match platform {
            0 => {
                self.logout_ui();
                self.account_expired[0] = false;
                self.account_checking[0] = false;
            }
            1 => {
                self.account_store.bilibili = None;
                self.account_expired[1] = false;
                self.account_checking[1] = false;
                self.save_account_store();
                self.toast_msg("已退出 B站账号");
            }
            _ => {
                self.account_store.douyu = None;
                self.account_expired[2] = false;
                self.account_checking[2] = false;
                self.douyu_refresh_rx = None;
                self.douyu_fetch_wait = None;
                douyu_session_clear(&mut self.douyu_login_fetch_failed);
                self.save_account_store();
                self.toast_msg("已退出斗鱼账号");
            }
        }
        self.account_expanded = None;
        self.refresh_account_rows();
        self.ui_dirty = true;
    }

    pub(super) fn clear_all_accounts(&mut self) {
        self.logout_ui();
        self.account_store.bilibili = None;
        self.account_store.douyu = None;
        self.account_store.douyin_last_login.clear();
        self.account_expired = [false; 3];
        self.account_checking = [false; 3];
        self.douyu_refresh_rx = None;
        self.douyu_fetch_wait = None;
        douyu_session_clear(&mut self.douyu_login_fetch_failed);
        self.save_account_store();
        self.close_qr_login(false);
        self.account_expanded = None;
        self.refresh_account_rows();
        self.toast_msg("已清除全部登录信息");
        self.ui_dirty = true;
    }

    pub(super) fn handle_qr_msg(&mut self, msg: QrMsg) -> bool {
        let cur_gen = self.qr_login.as_ref().map(|q| q.gen).unwrap_or(0);
        match msg {
            QrMsg::Ready { gen, platform, qr, status, expires } => {
                if gen == cur_gen && platform == self.qr_login.as_ref().map(|q| q.platform).unwrap_or(99) {
                    if let Some(q) = self.qr_login.as_mut() {
                        q.qr = Some(qr);
                        q.status = status;
                        q.busy = false;
                        q.expires = expires;
                        q.started = Instant::now();
                        q.expired = false;
                    }
                    self.ui_dirty = true;
                }
                true
            }
            QrMsg::Status { gen, status, bad, expired } => {
                if gen == cur_gen {
                    if let Some(q) = self.qr_login.as_mut() {
                        q.status = status;
                        q.status_bad = bad;
                        q.expired = expired;
                        q.busy = false;
                    }
                    self.ui_dirty = true;
                }
                true
            }
            QrMsg::Success { gen, platform, account, saved_expired_reason } => {
                if gen == cur_gen {
                    let mut degraded = false;
                    if platform == 1 {
                        self.account_store.bilibili = Some(account);
                        self.account_expired[1] = false;
                        self.toast_msg("B站登录成功");
                    } else if platform == 2 {
                        self.account_store.douyu = Some(account);
                        if let Some(reason) = saved_expired_reason {
                            degraded = true;
                            self.account_expired[2] = true;
                            self.douyu_login_fetch_failed = true;
                            crate::logln!("[accounts] douyu login saved expired reason={} playback=guest", reason);
                            self.toast_msg("斗鱼登录已保存，但状态校验失败，请重新登录");
                        } else {
                            self.account_store.douyu_last_refresh = crate::accounts::now_unix();
                            self.account_expired[2] = false;
                            douyu_session_clear(&mut self.douyu_login_fetch_failed);
                            crate::logln!("[accounts] douyu login ok");
                            self.toast_msg("斗鱼登录成功");
                        }
                    }
                    self.save_account_store();
                    if let Some(c) = self.qr_cancel.take() { c.store(true, Ordering::Relaxed); }
                    self.qr_login = None;
                    self.qr_rx = None;
                    self.refresh_account_rows();
                    if platform == 1 || (platform == 2 && !degraded) {
                        self.unlock_current_live_tiers_for(platform);
                        self.refresh_ext_follow_for(platform, true);
                    }
                    self.ui_dirty = true;
                }
                false
            }
            QrMsg::Failed { gen, msg } => {
                if gen == cur_gen {
                    if let Some(q) = self.qr_login.as_mut() {
                        q.status = msg;
                        q.status_bad = true;
                        q.busy = false;
                    }
                    self.ui_dirty = true;
                }
                true
            }
        }
    }
}
