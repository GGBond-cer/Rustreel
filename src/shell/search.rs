use super::*;

impl Shell {
    /// 搜索分页请求（首页/加载更多统一入口）：走独立 search-feed-worker，带代次 gen 防跨词串数据。
    /// 当前搜索实际发给接口的 keyword（综合 tab 选中筛选胶囊时为 `原词 + 空格 + 胶囊词`，输入框仍只显示原词）。
    pub(super) fn search_query_kw_for_tab(&self, tab: u8) -> String {
        let base = if !self.search_kw_base.trim().is_empty() {
            self.search_kw_base.trim().to_string()
        } else {
            self.search_kw_last.trim().to_string()
        };
        if tab == 0 && self.search_chip_active > 0 {
            if let Some(chip) = self.search_chips.get(self.search_chip_active) {
                let chip = chip.trim();
                if !chip.is_empty() && chip != "全部" {
                    return format!("{} {}", base, chip);
                }
            }
        }
        base
    }

    pub(super) fn search_query_kw(&self) -> String {
        self.search_query_kw_for_tab(self.search_tab)
    }

    pub(super) fn search_query_opts_for_tab(&self, tab: u8) -> feed::SearchQueryOpts {
        let is_general = tab == 0;
        let fs = if is_general {
            feed::general_filter_selected_json(self.search_filter_sort_val, self.search_filter_time_val)
        } else {
            String::new()
        };
        feed::SearchQueryOpts {
            source: if is_general && self.search_chip_active > 0 { "guide_search".into() } else { "normal_search".into() },
            filter_selected: fs,
            publish_time: self.search_filter_time_val.to_string(),
        }
    }

    pub(super) fn search_query_opts(&self) -> feed::SearchQueryOpts {
        self.search_query_opts_for_tab(self.search_tab)
    }

    pub(super) fn search_cache_key(kw: &str, sort: u8, opts: &feed::SearchQueryOpts) -> String {
        format!("{}|{}|{}|{}|{}", kw, sort, opts.source, opts.filter_selected, opts.publish_time)
    }

    pub(super) fn search_tab_cache_key_for(&self, tab: u8) -> String {
        if tab == 0 {
            let kw = self.search_query_kw_for_tab(0);
            let opts = self.search_query_opts_for_tab(0);
            format!("g|{}", Self::search_cache_key(&kw, feed::SEARCH_GENERAL_MODE, &opts))
        } else {
            let kw = self.search_query_kw_for_tab(1);
            let opts = self.search_query_opts_for_tab(1);
            format!("v|{}", Self::search_cache_key(&kw, self.search_sort.min(2), &opts))
        }
    }

    /// 搜索联想/发现面板当前是否打开（与 ui::hit_test / 绘制的显示条件一致）。
    pub(super) fn search_panel_open(&self) -> bool {
        if self.fullscreen || self.active_focus() != Some(ui::InputFieldId::Search) {
            return false;
        }
        let sp = self.browse_page_visible() == ui::BROWSE_SEARCH;
        if sp {
            !self.search_sugs.is_empty()
        } else {
            !self.search_history.is_empty() || !self.search_guess_list().is_empty() || !self.search_hot.is_empty()
        }
    }

    pub(super) fn search_detail_active(&self) -> bool {
        self.browse_detail && !self.author_works_entry && self.browse_page_kind() == ui::BROWSE_SEARCH
    }

    /// D9：搜索页抽屉当前水平偏移（0 = 完全展开，-NAV_W = 完全收起），与绘制/命中共享。
    pub(super) fn search_drawer_x(&self) -> f32 {
        -ui::NAV_W * (1.0 - ease_out_cubic(self.anims.value(AnimKey::SearchDrawer)))
    }

    /// 1:1 复刻：搜索发现面板「猜你想搜」3×3 词条。
    /// 输入为空 → 取真实抖音热榜（置顶/要闻在前）；有输入 → 优先真实联想词，不足 9 条用热榜补齐；
    /// 去重、不包含输入词本身，并支持「换一换」按 SEARCH_GUESS_MAX 步长轮转。
    pub(super) fn search_guess_list(&self) -> Vec<String> {
        let kw = self.search_text.trim().to_lowercase();
        let mut pool: Vec<String> = Vec::new();
        if !kw.is_empty() {
            for s in &self.search_sugs {
                let t = s.trim();
                if !t.is_empty() && !pool.iter().any(|x| x == t) {
                    pool.push(t.to_string());
                }
            }
        }
        for h in &self.search_hot {
            let t = h.trim();
            if !t.is_empty() && !pool.iter().any(|x| x == t) {
                pool.push(t.to_string());
            }
        }
        let n = pool.len();
        if n == 0 {
            return Vec::new();
        }
        let shift = self.search_guess_shift % n;
        let mut out = Vec::with_capacity(ui::SEARCH_GUESS_MAX);
        for k in 0..n {
            let w = &pool[(k + shift) % n];
            if !kw.is_empty() && w.to_lowercase() == kw {
                continue;
            }
            out.push(w.clone());
            if out.len() >= ui::SEARCH_GUESS_MAX {
                break;
            }
        }
        out
    }

    /// 点击相关搜索 / 分类胶囊时发起一次新的搜索。
    pub(super) unsafe fn search_term(&mut self, term: &str) {
        let t = term.trim().to_string();
        if t.is_empty() { return; }
        self.search_text = t;
        self.submit_search();
    }

    /// 输入关键词停顿 420ms 后预取第一页综合搜索（官方输入期预热思路）：用户回车/点击时可直接命中缓存。
    pub(super) fn schedule_search_prefetch(&mut self) {
        if !self.focused(ui::InputFieldId::Search) {
            return;
        }
        if self.search_text.trim().chars().count() < 2 {
            self.search_prefetch_due = None;
            return;
        }
        self.search_prefetch_due = Some(Instant::now() + Duration::from_millis(420));
    }

    pub(super) fn record_search_history(&mut self, kw: &str) {
        let kw = kw.trim();
        if kw.is_empty() {
            return;
        }
        self.search_history.retain(|s| s != kw);
        self.search_history.insert(0, kw.to_string());
        self.search_history.truncate(12);
        save_search_history(&self.search_history);
    }

    pub(super) fn clear_suggest(&mut self) {
        self.search_sug_due = None;
        self.search_sug_rx = None;
        self.search_sug_loading = false;
        self.search_sug_seq = self.search_sug_seq.wrapping_add(1);
        if !self.search_sugs.is_empty() || self.search_sug_sel.is_some() {
            self.search_sugs.clear();
            self.search_sug_sel = None;
            self.ui_dirty = true;
        }
    }

    /// 输入变化后安排一次防抖联想请求（immediate=true 用于点击搜索框/清空后立即查询）。
    pub(super) fn schedule_suggest(&mut self, immediate: bool) {
        let kw = self.search_text.trim().to_string();
        self.search_sug_sel = None;
        if kw.is_empty() {
            self.clear_suggest();
            return;
        }
        let delay = if immediate { 0 } else { 170 };
        self.search_sug_due = Some(Instant::now() + Duration::from_millis(delay));
        self.search_sug_loading = true;
        self.ui_dirty = true;
    }

    pub(super) fn reset_live_search_cache(&mut self) {
        self.search_live_videos.clear();
        self.search_live_loading = false;
        self.search_live_has_more = false;
        self.search_live_error = None;
        self.search_live_scroll = 0.0; self.search_live_scroll_target = 0.0;
        self.search_live_offset = 0;
        self.search_live_for.clear();
        self.search_live_sid.clear();
        self.search_live_rx = None;
    }
}
