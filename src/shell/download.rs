use super::*;

impl Shell {
    /// 1.0.13: 下载当前视频到 下载\Rust-DY（后台线程，完成后 toast）。
    /// 注：下载目录属于用户数据目录，按「只换皮不动状态」红线保持原名，不随品牌改名迁移。
    /// 下载画质默认跟随当前播放档位（实际播放中的流地址），可在设置中心切换最高/最低画质。
    pub(super) fn start_download_current(&mut self) {
        if self.download_rx.is_some() {
            self.toast_msg("已有下载任务正在进行");
            return;
        }
        let Some(v) = self.current_video() else {
            self.toast_msg("当前没有可下载的视频");
            return;
        };
        let (url, label, src) =
            select_download_source(&v, self.download_quality, &self.active_url, &self.quality_label);
        if url.is_empty() {
            self.toast_msg("该视频暂无可下载地址");
            return;
        }
        let aweme_id = v.aweme_id.clone();
        let mut slug = String::new();
        for ch in v.desc.chars() {
            if ch.is_alphanumeric() || ch == '_' || ch == '-' {
                slug.push(ch);
            } else if !slug.ends_with('_') && !slug.is_empty() {
                slug.push('_');
            }
            if slug.chars().count() >= 20 { break; }
        }
        let slug = slug.trim_matches('_').to_string();
        let file_name = if slug.is_empty() { format!("{}.mp4", aweme_id) } else { format!("{}_{}.mp4", aweme_id, slug) };
        let dir = std::env::var_os("USERPROFILE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("Downloads")
            .join("Rust-DY");
        let (tx, rx) = mpsc::channel();
        self.download_rx = Some(rx);
        crate::logln!(
            "[download] start mode={} quality={} aweme_id={} url_src={}",
            self.download_quality.min(2),
            if label.is_empty() { "默认" } else { &label },
            aweme_id,
            src
        );
        let toast_label = if label.is_empty() { "默认".to_string() } else { label.clone() };
        self.toast_msg(&format!("开始下载视频（{}）…", toast_label));
        std::thread::spawn(move || {
            let res: Result<String, String> = (|| {
                std::fs::create_dir_all(&dir).map_err(|e| format!("创建下载目录失败: {}", e))?;
                let path = dir.join(&file_name);
                let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(15)).build();
                let resp = agent
                    .get(&url)
                    .set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36")
                    .set("Referer", "https://www.douyin.com/")
                    .call()
                    .map_err(|e| format!("下载请求失败: {:?}", e.kind()))?;
                let mut reader = resp.into_reader();
                let mut f = std::fs::File::create(&path).map_err(|e| format!("创建文件失败: {}", e))?;
                std::io::copy(&mut reader, &mut f).map_err(|e| format!("写入文件失败: {}", e))?;
                Ok(path.to_string_lossy().to_string())
            })();
            let _ = tx.send(res);
        });
    }
}
