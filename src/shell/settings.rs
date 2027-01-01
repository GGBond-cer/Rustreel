use super::*;

impl Shell {
    pub(super) fn save_prefs(&self) {
        let p = self.current_prefs();
        crate::prefs::save_to(&self.opts.state_dir, &p);
    }

    pub(super) fn open_settings_tab(&mut self, tab: u8) {
        self.settings_open = true;
        self.settings_tab = tab.min(ui::SETTINGS_TAB_MAX);
        self.settings_last_tab = self.settings_tab;
        self.settings_scroll = 0.0; self.settings_scroll_target = 0.0;
        self.settings_dropdown = 0;
        self.settings_confirm = None;
        self.help_open = false;
        self.close_overlay(Overlay::QualityMenu);
        self.refresh_cache_ui(true);
        self.save_prefs();
        self.ui_dirty = true;
    }

    pub(super) fn close_settings(&mut self) {
        self.settings_open = false;
        self.settings_dropdown = 0;
        self.settings_confirm = None;
        self.about_link_press = None;
        self.upd_notes_open = false;
        self.settings_scroll = 0.0; self.settings_scroll_target = 0.0;
        self.ui_dirty = true;
        self.log_ctl("\"ev\":\"settings\",\"open\":false");
    }

    pub(super) fn set_settings_tab(&mut self, tab: u8) {
        let tab = tab.min(ui::SETTINGS_TAB_MAX);
        if self.settings_tab == tab {
            return;
        }
        self.settings_tab = tab;
        self.settings_last_tab = tab;
        self.settings_scroll = 0.0; self.settings_scroll_target = 0.0;
        self.settings_dropdown = 0;
        self.settings_confirm = None;
        if tab == 2 {
            self.refresh_cache_ui(true);
        }
        self.save_prefs();
        self.ui_dirty = true;
        self.log_ctl(&format!("\"ev\":\"settings_tab\",\"tab\":{}", tab));
    }

    pub(super) fn settings_button_action(&mut self, id: u8) {
        if id >= ui::ST_BTN_ACCOUNT_LOGIN_BASE && id < ui::ST_BTN_ACCOUNT_LOGIN_BASE + 3 {
            let p = (id - ui::ST_BTN_ACCOUNT_LOGIN_BASE) as usize;
            if p == 0 && self.login_ui.logged_in && !self.login_ui.expired {
                return;
            }
            self.start_qr_login(p);
            return;
        }
        if id >= ui::ST_BTN_ACCOUNT_CHECK_BASE && id < ui::ST_BTN_ACCOUNT_CHECK_BASE + 3 {
            let p = (id - ui::ST_BTN_ACCOUNT_CHECK_BASE) as usize;
            self.account_check(p);
            return;
        }
        if id >= ui::ST_BTN_ACCOUNT_LOGOUT_BASE && id < ui::ST_BTN_ACCOUNT_LOGOUT_BASE + 3 {
            let p = (id - ui::ST_BTN_ACCOUNT_LOGOUT_BASE) as usize;
            self.account_logout(p);
            return;
        }
        if id == ui::ST_BTN_ACCOUNT_CLEAR_ALL {
            self.settings_confirm = Some(SettingsConfirm {
                kind: ConfirmKind::ClearAccounts,
                title: String::from("清除全部登录信息？"),
                body: String::from("将清掉本机保存的抖音、B站、斗鱼三个平台登录态，需要重新扫码登录。此操作不可恢复。"),
                ok_label: String::from("清除"),
            });
            self.ui_dirty = true;
            return;
        }
        if id >= ui::ST_BTN_UI_SIZE_BASE && id < ui::ST_BTN_UI_SIZE_BASE + 5 {
            let level = (id - ui::ST_BTN_UI_SIZE_BASE).min(ui::UI_SIZE_MAX);
            self.ui_size_level = level;
            self.update_responsive_scale(true);
            self.save_prefs();
            self.ui_dirty = true;
            self.toast_msg(&format!(
                "界面大小：{}（整窗缩放，系统 DPI 只叠加一次）",
                ui::UI_SIZE_LABELS[level as usize]
            ));
            self.log_ctl(&format!("\"ev\":\"ui_size\",\"level\":{}", level));
            return;
        }
        if id >= ui::ST_BTN_CAVATAR_BASE && id < ui::ST_BTN_CAVATAR_BASE + 3 {
            let level = (id - ui::ST_BTN_CAVATAR_BASE).min(2);
            self.comment_avatar_level = level;
            self.save_prefs();
            self.ui_dirty = true;
            self.toast_msg(&format!("评论区头像大小：{}", ui::COMMENT_AVATAR_LABELS[level as usize]));
            self.log_ctl(&format!("\"ev\":\"comment_avatar_size\",\"level\":{}", level));
            return;
        }
        if id >= ui::ST_BTN_RAIL_SIZE_BASE && id < ui::ST_BTN_RAIL_SIZE_BASE + 3 {
            let level = (id - ui::ST_BTN_RAIL_SIZE_BASE).min(2);
            self.rail_item_level = level;
            self.save_prefs();
            self.ui_dirty = true;
            self.toast_msg(&format!("右侧操作栏大小：{}", ui::RAIL_ITEM_LABELS[level as usize]));
            self.log_ctl(&format!("\"ev\":\"rail_item_size\",\"level\":{}", level));
            return;
        }
        if id >= ui::ST_BTN_KEY_CAT_BASE && id < ui::ST_BTN_KEY_CAT_BASE + 3 {
            let cat = (id - ui::ST_BTN_KEY_CAT_BASE).min(2);
            if self.settings_keys_tab != cat {
                self.settings_keys_tab = cat;
                self.ui_dirty = true;
                self.log_ctl(&format!("\"ev\":\"settings_keys_tab\",\"cat\":{}", cat));
            }
            return;
        }
        match id {
            ui::ST_BTN_CLEAR_ALL => {
                let n = self.cache_ui.rows.iter().filter(|r| r.clearable_bytes > 0).count();
                if n == 0 || self.cache_ui.total_clearable == 0 {
                    self.toast_msg("没有可清理的缓存");
                    return;
                }
                let size = crate::cache::fmt_bytes(self.cache_ui.total_clearable);
                self.settings_confirm = Some(SettingsConfirm {
                    kind: ConfirmKind::ClearAll,
                    title: String::from("清理缓存？"),
                    body: format!(
                        "将清理 {} 项可清理缓存，预计释放 {}。清理不会退出登录，也不会改动个人设置与使用记录；正在被占用的文件会自动跳过。",
                        n, size
                    ),
                    ok_label: String::from("清理"),
                });
                self.ui_dirty = true;
            }
            ui::ST_BTN_OPEN_CACHE_DIR | ui::ST_BTN_OPEN_STATE_DIR => {
                let dir = self.cache_ui.cache_dir.clone();
                let _ = std::fs::create_dir_all(&dir);
                match std::process::Command::new("explorer").arg(&dir).spawn() {
                    Ok(_) => self.log_ctl("\"ev\":\"cache_open_dir\""),
                    Err(e) => {
                        self.toast_msg(&format!("无法打开缓存目录：{}", e));
                        self.log_ctl(&format!("\"ev\":\"cache_open_dir\",\"error\":\"{}\"", e));
                    }
                }
            }
            ui::ST_BTN_CLEAR_HISTORY => {
                let n = self.cache_ui.search_history_count;
                if n == 0 {
                    return;
                }
                self.settings_confirm = Some(SettingsConfirm {
                    kind: ConfirmKind::ClearSearchHistory,
                    title: String::from("清空搜索历史？"),
                    body: format!("将删除本机保存的全部 {} 条搜索词，此操作不可恢复。", n),
                    ok_label: String::from("清空"),
                });
                self.ui_dirty = true;
            }
            ui::ST_BTN_CLEAR_REPORTS => {
                let n = self.cache_ui.reports_count;
                if n == 0 {
                    return;
                }
                self.settings_confirm = Some(SettingsConfirm {
                    kind: ConfirmKind::ClearReports,
                    title: String::from("清空举报记录？"),
                    body: format!("将删除本机保存的 {} 条举报记录（reports.jsonl），此操作不可恢复。", n),
                    ok_label: String::from("清空"),
                });
                self.ui_dirty = true;
            }
            ui::ST_BTN_OPEN_DOWNLOADS => {
                let dir = self.cache_ui.downloads_dir.clone();
                let _ = std::fs::create_dir_all(&dir);
                match std::process::Command::new("explorer").arg(&dir).spawn() {
                    Ok(_) => self.log_ctl("\"ev\":\"cache_open_downloads\""),
                    Err(e) => {
                        self.toast_msg(&format!("无法打开下载目录：{}", e));
                        self.log_ctl(&format!("\"ev\":\"cache_open_downloads\",\"error\":\"{}\"", e));
                    }
                }
            }
            ui::ST_BTN_KEYS_RESET => {
                self.toast_msg("已恢复默认快捷键");
                self.log_ctl("\"ev\":\"help_reset\"");
            }
            ui::ST_BTN_UPDATE_CHECK => match self.upd_status {
                0 | 2 | 6 => self.start_update_check(true),
                3 => self.start_update_download(),
                5 => self.install_update_now(),
                _ => {}
            },
            ui::ST_BTN_WHATS_NEW => {
                let cur = updater::current_version().text();
                self.open_update_notes(cur.clone(), format!("Rustreel {} 更新内容", cur));
            }
            ui::ST_BTN_COPY_VERSION => {
                let v = env!("CARGO_PKG_VERSION");
                if copy_text_clipboard(v) {
                    self.toast_msg(&format!("已复制版本号 v{}", v));
                    self.log_ctl("\"ev\":\"about_copy_version\"");
                } else {
                    self.toast_msg(&format!("Rustreel v{}", v));
                }
            }
            ui::ST_BTN_DIAGNOSTIC => self.export_diagnostic_log(),
            ui::ST_BTN_ABOUT_GITHUB | ui::ST_BTN_ABOUT_STAR => {
                self.open_external(ui::PROJECT_URL, "已在浏览器打开 GitHub 仓库");
                self.log_ctl("\"ev\":\"about_open_github\"");
            }
            ui::ST_BTN_ABOUT_ISSUES => {
                self.open_external(ui::ISSUES_URL, "已在浏览器打开问题反馈");
                self.log_ctl("\"ev\":\"about_open_issues\"");
            }
            ui::ST_BTN_ABOUT_RELEASES => {
                self.open_external(ui::RELEASES_URL, "已在浏览器打开发行版");
                self.log_ctl("\"ev\":\"about_open_releases\"");
            }
            _ if id >= ui::ST_BTN_CLEAR_ITEM_BASE && id < ui::ST_BTN_CLEAR_ITEM_BASE + 7 => {
                let i = (id - ui::ST_BTN_CLEAR_ITEM_BASE) as usize;
                let row = match self.cache_ui.rows.get(i) {
                    Some(r) if r.clearable_bytes > 0 => r.clone(),
                    _ => return,
                };
                let impact = ui::ST_ITEM_IMPACT.get(i).copied().unwrap_or("");
                if let Some(item) = crate::cache::ITEM_IDS.get(i) {
                    self.settings_confirm = Some(SettingsConfirm {
                        kind: ConfirmKind::ClearItem(*item),
                        title: format!("清理「{}」？", row.name),
                        body: format!(
                            "将删除{}，预计释放 {}。{}",
                            row.name,
                            crate::cache::fmt_bytes(row.clearable_bytes),
                            impact
                        ),
                        ok_label: String::from("清理"),
                    });
                    self.ui_dirty = true;
                }
            }
            _ => {}
        }
    }

    /// 执行确认弹窗中的清理动作（同步完成，完成后立即重扫并刷新界面）。
    pub(super) fn settings_confirm_exec(&mut self) {
        let Some(cf) = self.settings_confirm.take() else { return };
        self.ui_dirty = true;
        let paths = self.cache_paths();
        match cf.kind {
            ConfirmKind::ClearAll => {
                let out = crate::cache::clear_all(&paths);
                let freed = out.freed;
                self.cache_last_clean = crate::cache::now_unix_s();
                self.save_prefs();
                self.refresh_cache_ui(true);
                let mut msg = if freed > 0 {
                    format!("已释放 {}", crate::cache::fmt_bytes(freed))
                } else {
                    String::from("没有可清理的缓存")
                };
                if out.busy {
                    msg.push_str("（网页缓存正被登录页占用，已跳过）");
                } else if out.skipped > 0 {
                    msg.push_str(&format!("（{} 个文件被占用，已跳过）", out.skipped));
                }
                self.toast_msg(&msg);
                self.log_ctl(&format!(
                    "\"ev\":\"cache_clear_all\",\"freed\":{},\"skipped\":{},\"web_busy\":{}",
                    freed, out.skipped, out.busy
                ));
            }
            ConfirmKind::ClearItem(id) => {
                let out = crate::cache::clear_item(&paths, id);
                let freed = out.freed;
                let name = crate::cache::ITEM_NAMES
                    .get(crate::cache::ITEM_IDS.iter().position(|x| *x == id).unwrap_or(99))
                    .copied()
                    .unwrap_or(id);
                if id == crate::cache::ID_INTERP {
                    self.flow_cache = crate::interp_cache::InterpFlowCache::default();
                } else if id == crate::cache::ID_FEED_SEEN {
                    self.recent_seen.clear();
                }
                self.cache_last_clean = crate::cache::now_unix_s();
                self.save_prefs();
                self.refresh_cache_ui(true);
                let mut msg = format!("已清理「{}」，释放 {}", name, crate::cache::fmt_bytes(freed));
                if out.busy {
                    msg.push_str("（网页缓存正被登录页占用，已跳过）");
                } else if out.skipped > 0 {
                    msg.push_str(&format!("（{} 个文件被占用，已跳过）", out.skipped));
                }
                self.toast_msg(&msg);
                self.log_ctl(&format!(
                    "\"ev\":\"cache_clear_item\",\"id\":\"{}\",\"freed\":{},\"skipped\":{},\"web_busy\":{}",
                    id, freed, out.skipped, out.busy
                ));
            }
            ConfirmKind::ClearSearchHistory => {
                self.search_history.clear();
                save_search_history(&self.search_history);
                let _ = crate::cache::clear_search_history_file(&paths);
                self.refresh_cache_ui(true);
                self.toast_msg("已清空搜索历史");
                self.log_ctl("\"ev\":\"search_history_clear\"");
            }
            ConfirmKind::ClearReports => {
                let out = crate::cache::clear_reports(&paths);
                self.refresh_cache_ui(true);
                self.toast_msg("已清空举报记录");
                self.log_ctl(&format!("\"ev\":\"reports_clear\",\"freed\":{}", out.freed));
            }
            ConfirmKind::ClearAccounts => {
                self.clear_all_accounts();
                self.log_ctl("\"ev\":\"accounts_clear_all\"");
            }
        }
    }

    /// 1.0.21：该设置项是否用下拉框（而不是点击循环切换）。
    pub(super) fn settings_item_opens_dropdown(&self, i: usize) -> bool {
        i == 2 || i == 3
    }
}
