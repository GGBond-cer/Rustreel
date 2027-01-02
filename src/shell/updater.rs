use super::*;

impl Shell {
    /// 下载中切换线路 / 代理：取消当前下载并回到「发现新版本」；返回 true 表示应立即按新线路重下。
    pub(super) fn cancel_update_download_for_route_change(&mut self) -> bool {
        if self.upd_status == 4 {
            self.upd_cancel.store(true, Ordering::SeqCst);
            self.upd_status = 3;
            self.upd_progress = 0;
            self.upd_speed_text.clear();
            self.upd_error.clear();
            self.ui_dirty = true;
            true
        } else {
            false
        }
    }

    pub(super) fn start_update_check(&mut self, manual: bool) {
        if self.upd_status == 1 || self.upd_status == 4 {
            return;
        }
        self.upd_status = 1;
        self.upd_error.clear();
        self.upd_speed_text.clear();
        self.ui_dirty = true;
        self.log_ctl(&format!(
            "\"ev\":\"update_check\",\"manual\":{},\"channel\":{}",
            manual, self.update_channel
        ));
        let state_dir = self.opts.state_dir.clone();
        let include_preview = self.update_channel == 1;
        let installed = updater::current_version();
        let tx = self.upd_tx.clone();
        std::thread::spawn(move || {
            let outcome = updater::check_for_update(include_preview, &installed, &state_dir);
            let ts = crate::cache::now_unix_s();
            let _ = tx.send(updater::UpdateMsg::CheckDone(outcome, ts));
        });
    }

    /// 安装已下载并通过校验的更新：启动辅助脚本（等本进程退出 → 静默安装 → 拉起新版本）并退出。
    pub(super) fn install_update_now(&mut self) {
        let Some(path) = self.upd_installer_path.clone() else {
            self.toast_msg("尚未下载更新安装包");
            return;
        };
        let dir = updater::updates_dir(&self.opts.state_dir);
        match updater::launch_installer(&path, &dir) {
            Ok(()) => {
                self.log_ctl(&format!("\"ev\":\"update_install\",\"path\":\"{}\"", path.display()));
                unsafe {
                    render::quit_window(self.hwnd);
                }
            }
            Err(e) => self.toast_msg(format!("无法启动安装程序：{}", e)),
        }
    }

    /// 打开更新内容面板：优先使用缓存，否则后台拉取该版本 Release 说明。
    pub(super) fn open_update_notes(&mut self, version: String, title: String) {
        self.upd_notes_open = true;
        self.upd_notes_title = title;
        self.upd_notes_scroll = 0.0; self.upd_notes_scroll_target = 0.0;
        if let Some((_, body)) = self.upd_notes_cache.iter().find(|(v, _)| *v == version) {
            self.upd_notes_body = body.clone();
            self.upd_notes_loading = false;
            self.ui_dirty = true;
            return;
        }
        self.upd_notes_body.clear();
        self.upd_notes_loading = true;
        self.ui_dirty = true;
        let state_dir = self.opts.state_dir.clone();
        let tx = self.upd_tx.clone();
        std::thread::spawn(move || {
            let mut body = updater::fetch_release_notes(&version, &state_dir);
            // 刚更新后首启可能恰好赶上 Release 说明尚未同步完成，短暂重试一次。
            if let Err(ref e) = body {
                if e.contains("尚未发布") {
                    std::thread::sleep(std::time::Duration::from_millis(1500));
                    body = updater::fetch_release_notes(&version, &state_dir);
                }
            }
            let _ = tx.send(updater::UpdateMsg::Notes {
                version,
                body,
            });
        });
    }

    pub(super) fn start_update_download(&mut self) {
        if self.upd_status == 1 || self.upd_status == 4 {
            return;
        }
        let Some(rel) = self.upd_release.clone() else {
            return;
        };
        if let Err(e) = updater::validate_release(&rel) {
            self.upd_status = 3;
            self.upd_error = e;
            self.ui_dirty = true;
            return;
        }
        self.upd_status = 4;
        self.upd_error.clear();
        self.upd_progress = 0;
        self.upd_speed_text.clear();
        self.upd_installer_path = None;
        self.upd_cancel.store(false, Ordering::SeqCst);
        self.ui_dirty = true;
        self.log_ctl(&format!(
            "\"ev\":\"update_download\",\"version\":\"{}\",\"route\":{},\"proxy\":{}",
            rel.version_text, self.update_route, self.update_proxy
        ));
        let dir = updater::updates_dir(&self.opts.state_dir);
        let route = self.update_route;
        let proxy = self.update_proxy as usize;
        let cancel = self.upd_cancel.clone();
        let tx = self.upd_tx.clone();
        std::thread::spawn(move || {
            let mut prog = |tick: updater::DownloadTick| {
                let _ = tx.send(updater::UpdateMsg::Download(tick));
            };
            let res = updater::download_installer(&rel, route, proxy, &dir, &cancel, &mut prog);
            let _ = tx.send(updater::UpdateMsg::DownloadDone(res));
        });
    }
}
