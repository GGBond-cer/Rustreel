//! 1.0.13: 用户偏好持久化（%LOCALAPPDATA%\Rustreel\prefs.json）。
//! 1.0.61: 新增缓存管理相关字段 auto_clean / cache_cap_mb / settings_last_tab / cache_last_clean。
//! 旧版 prefs.json 缺字段时由 `#[serde(default)]` 自动补默认值（前向兼容）。
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// 缓存上限可选档位（MB）：200 MB / 500 MB / 1 GB。
pub const CACHE_CAP_CHOICES_MB: [u32; 3] = [200, 500, 1024];
pub const DEFAULT_CACHE_CAP_MB: u32 = 500;

/// 下载画质模式：0=跟随当前播放（默认） 1=最高画质 2=最低画质。
pub const DOWNLOAD_QUALITY_LABELS: [&str; 3] = ["跟随当前播放", "最高画质", "最低画质"];
pub const DEFAULT_DOWNLOAD_QUALITY: u8 = 0;

/// 把任意缓存上限值规整到三个合法档位之一（未知值回退默认 500 MB）。
pub fn normalize_cache_cap_mb(mb: u32) -> u32 {
    CACHE_CAP_CHOICES_MB
        .iter()
        .copied()
        .find(|c| *c == mb)
        .unwrap_or(DEFAULT_CACHE_CAP_MB)
}

pub fn cache_cap_choice(mb: u32) -> u8 {
    let mb = normalize_cache_cap_mb(mb);
    CACHE_CAP_CHOICES_MB.iter().position(|c| *c == mb).unwrap_or(1) as u8
}

/// AMD CAS 强度档位：0=关 1=低（默认） 2=中 3=高。
pub const CAS_LEVEL_NAMES: [&str; 4] = ["关", "低", "中", "高"];
pub const DEFAULT_CAS_LEVEL: u8 = 1;

/// Map UI level to AMD FidelityFX CAS sharpness parameter (0..1).
/// Low stays deliberately mild; no automatic escalation.
pub fn cas_sharpness(level: u8) -> f32 {
    match level.min(3) {
        0 => 0.0,
        1 => 0.25,
        2 => 0.55,
        _ => 0.85,
    }
}

pub fn cas_level_label(level: u8) -> &'static str {
    CAS_LEVEL_NAMES[level.min(3) as usize]
}

/// 1.0.79 deband 参数：(blend strength, luma range threshold, grain, radius)。
/// 0=关返回 strength 0；低/中保守，避免高细节区发糊/加噪。
pub fn deband_params(level: u8) -> (f32, f32, f32, f32) {
    match level.min(2) {
        0 => (0.0, 0.10, 0.0, 2.0),
        1 => (0.5, 0.10, 0.006, 2.0),
        _ => (0.8, 0.16, 0.010, 2.0),
    }
}

/// 字体档位当前语义版本（v4：五档 特小/小/标准/大/特大，标准为中间第 3 档）。
pub const FONT_LEVEL_VER_CURRENT: u8 = 4;

/// 旧版 prefs.json 没有 font_level_ver：serde 缺省时按 0 处理以触发一次换算。
fn legacy_font_level_ver() -> u8 {
    0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub tray_close: bool,
    pub remember_window: bool,
    pub autostart: bool,
    pub perf_hud: bool,
    /// 1.0.16 实时插帧开关（默认关闭：开启会增加约 1 个源帧延迟）
    pub interp_on: bool,
    /// 0=性能 1=均衡 2=画质
    pub interp_quality: u8,
    /// 1.0.20 插帧目标：0=自动（按面板刷新率推导）1=60 2=90 3=120
    pub interp_target: u8,
    /// 1.0.61 启动时自动清理过期缓存 + 超上限自动清理（默认开启）
    pub auto_clean: bool,
    /// 1.0.61 可清理缓存总上限（MB）：200 / 500 / 1024，默认 500
    pub cache_cap_mb: u32,
    /// 1.0.61 设置中心上次停留的 Tab（0 基本 1 播放 2 存储 3 快捷键 4 关于 5 更新）
    pub settings_last_tab: u8,
    /// 1.0.61 上次手动清理缓存的时间（Unix 秒，0=从未）
    pub cache_last_clean: u64,
    /// AMD CAS 锐化强度：0=关 1=低（默认） 2=中 3=高；不自动升档
    pub cas_level: u8,
    /// 1.0.79 deband 去色带：0=关 1=低（默认） 2=中；暗场/低码率色带改善，GPU 开销小
    pub deband: u8,
    /// FSR1 EASU 超分开关（设置 → 播放与画质）：默认开；仅放大场景生效，下采样仍走 bicubic
    pub fsr_easu: bool,
    /// 音量均衡（设置 → 播放与画质 → 声音）：默认开；向 -14 LUFS 缓慢靠拢并记忆重播固定增益。
    /// 已在 prefs.json 显式保存 `true`/`false` 的用户保持其选择，仅缺字段或全新安装默认开启。
    pub volume_normalize: bool,
    /// 1.0.62 双向流显式遮挡 mask 平滑混合（默认开启；关闭回退 v1.0.60 硬回退路径）
    pub interp_occlusion: bool,
    /// 1.0.64「记住这些设置」：记住播放/音量/清晰度/连播/清屏/弹幕与性能监测小窗位置
    pub remember_settings: bool,
    pub play_speed: f32,
    pub volume: f32,
    pub muted: bool,
    /// 固定画质档位分类："hevc1080" / "h264_1080" / "720" / "576"；None=智能
    pub quality_pref: Option<String>,
    /// 下载视频画质：0=跟随当前播放（默认） 1=最高画质 2=最低画质
    pub download_quality: u8,
    pub auto_next: bool,
    pub auto_replay: bool,
    pub clear_screen: bool,
    pub danmaku_on: bool,
    pub danmaku_opacity: f32,
    /// 弹幕设置四轴：显示行数（1..=12，默认 2）/ 字号区间档（0..4，默认 2=适中）/ 弹幕速度档（0..4，默认 2=适中）
    pub danmaku_rows: u8,
    pub danmaku_size: u8,
    pub danmaku_speed: u8,
    /// 性能监测小窗左上角逻辑坐标（窗口内位置；None=默认左上角）
    pub perf_hud_pos: Option<[f32; 2]>,
    /// 1.0.70 评论区面板宽度（逻辑像素，默认 360；运行时按窗口宽度自适应并限位 300..=640）
    pub comment_w: f32,
    pub notify_w: f32,
    pub message_w: f32,
    pub ui_size_level: u8,
    pub font_ui: u8,
    pub font_comment: u8,
    pub font_nav: u8,
    pub font_danmaku: u8,
    /// v1.0.92 视频播放页左下角作者/详情/声明文字档位（0=小 1=标准 2=更大）
    pub font_detail: u8,
    /// 字体档位语义版本：旧配置无此字段时按 0 处理并一次性换算到新档位
    #[serde(default = "legacy_font_level_ver")]
    pub font_level_ver: u8,
    /// 设置面板「字体大小」分组折叠状态（默认折叠）
    pub font_group_collapsed: bool,
    /// 评论区头像大小档位：0=小(80%) 1=标准(100%，默认) 2=大(125%)
    pub comment_avatar_level: u8,
    /// 视频右侧操作栏（作者头像/点赞/评论/收藏/分享等）大小档位：0=小(85%) 1=标准(100%，默认) 2=大(120%)
    pub rail_item_level: u8,
    /// v1.0.89 首次展开评论回复的淡提示是否已经展示过（只弹一次）
    pub reply_hint_seen: bool,
    /// P0：个人主页“保存登录信息”开关（默认开启）
    pub save_login_info: bool,
    /// ---- 更新设置（设置 → 更新）----
    /// 自动检查更新：每天检查一次，新版本在后台下载，安装前需手动确认（默认开启）
    pub auto_check_update: bool,
    /// 有新版本时发送通知：窗口隐藏在托盘或未处于前台时通过系统通知提示（默认开启）
    pub notify_update: bool,
    /// 更新后显示更新内容：关闭后仅在右下角提示已更新（默认开启）
    pub show_whats_new: bool,
    /// 更新通道：0=稳定版（默认） 1=测试版
    pub update_channel: u8,
    /// 下载线路：0=自动（GitHub、官方镜像、加速代理） 1=GitHub 2=官方镜像 3=加速代理
    pub update_route: u8,
    /// 加速代理选择（ACCEL_PROXIES 下标），默认 0=gh-proxy.com
    pub update_proxy: u8,
    /// 上次检查更新的时间（Unix 秒，0=从未）
    pub update_last_check: u64,
    /// 上次运行时的版本号（用于「更新后显示更新内容」判断）
    pub last_run_version: String,
    pub live_hide_lottery: bool,
    /// 直播间评论侧栏：屏蔽「昵称 来了」进场消息（默认关闭，开启后评论区不显示进场消息）
    pub live_hide_enter: bool,
    /// 直播间评论区字号档位：0=标准（默认） 1=更大（持久化，跨房间/重启保留）
    pub live_chat_font: u8,
    /// 直播间右侧评论侧栏宽度（逻辑像素；0=自动随窗口缩放，默认自动；>0 为用户拖拽后的宽度）
    pub live_panel_w: f32,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            tray_close: false,
            remember_window: true,
            autostart: false,
            perf_hud: false,
            interp_on: false,
            interp_quality: 0,
            interp_target: 0,
            auto_clean: true,
            cache_cap_mb: DEFAULT_CACHE_CAP_MB,
            settings_last_tab: 0,
            cache_last_clean: 0,
            cas_level: DEFAULT_CAS_LEVEL,
            deband: 1,
            fsr_easu: true,
            volume_normalize: true,
            interp_occlusion: true,
            remember_settings: true,
            play_speed: 1.0,
            volume: 1.0,
            muted: false,
            quality_pref: None,
            download_quality: DEFAULT_DOWNLOAD_QUALITY,
            auto_next: true,
            auto_replay: false,
            clear_screen: false,
            danmaku_on: true,
            danmaku_opacity: crate::ui::DM_OPACITY_DEFAULT,
            danmaku_rows: crate::ui::DM_ROWS_DEFAULT,
            danmaku_size: crate::ui::DM_LEVEL_DEFAULT,
            danmaku_speed: crate::ui::DM_LEVEL_DEFAULT,
            perf_hud_pos: None,
            comment_w: crate::ui::COMMENT_W,
            notify_w: crate::ui::SIDE_PANEL_W,
            message_w: crate::ui::SIDE_PANEL_W,
            ui_size_level: crate::ui::UI_SIZE_DEFAULT,
            font_ui: 2,
            font_comment: 3,
            font_nav: 2,
            font_danmaku: 3,
            font_detail: 2,
            font_level_ver: FONT_LEVEL_VER_CURRENT,
            // 字体大小默认收成一行入口（点开才展开 5 类文字 × 5 档 + 评论头像 / 操作栏尺寸）
            font_group_collapsed: true,
            comment_avatar_level: 1,
            rail_item_level: 1,
            reply_hint_seen: false,
            save_login_info: true,
            auto_check_update: true,
            notify_update: true,
            show_whats_new: true,
            update_channel: 0,
            update_route: 0,
            update_proxy: 0,
            update_last_check: 0,
            last_run_version: String::new(),
            live_hide_lottery: false,
            live_hide_enter: false,
            live_chat_font: 0,
            live_panel_w: 0.0,
        }
    }
}


pub fn path_in(dir: &Path) -> PathBuf {
    dir.join("prefs.json")
}

pub fn load() -> Prefs {
    load_from(&crate::feed::default_state_dir())
}

pub fn load_from(dir: &Path) -> Prefs {
    let mut p = fs::read_to_string(path_in(dir))
        .ok()
        .and_then(|s| serde_json::from_str::<Prefs>(&s).ok())
        .unwrap_or_default();
    p.cache_cap_mb = normalize_cache_cap_mb(p.cache_cap_mb);
    // 设置中心 6 个 Tab（0 基本 1 播放 2 存储 3 快捷键 4 关于 5 更新）
    p.settings_last_tab = p.settings_last_tab.min(5);
    p.update_channel = p.update_channel.min(1);
    p.update_route = p.update_route.min(3);
    p.update_proxy = p.update_proxy.min((crate::updater::ACCEL_PROXIES.len() - 1) as u8);
    p.cas_level = p.cas_level.min(3);
    if !p.play_speed.is_finite() {
        p.play_speed = 1.0;
    }
    p.play_speed = p.play_speed.clamp(0.5, 4.0);
    if !p.volume.is_finite() {
        p.volume = 1.0;
    }
    p.volume = p.volume.clamp(0.0, 1.0);
    p.quality_pref = p.quality_pref.as_deref().and_then(|q| {
        matches!(q, "hevc1080" | "h264_1080" | "720" | "576").then(|| q.to_string())
    });
    p.download_quality = p.download_quality.min(2);
    if !p.danmaku_opacity.is_finite() {
        p.danmaku_opacity = 1.0;
    }
    p.danmaku_opacity = p.danmaku_opacity.clamp(0.0, 1.0);
    p.danmaku_rows = p.danmaku_rows.clamp(crate::ui::DM_ROWS_MIN, crate::ui::DM_ROWS_MAX);
    p.danmaku_size = p.danmaku_size.min(4);
    p.danmaku_speed = p.danmaku_speed.min(4);
    if let Some([x, y]) = p.perf_hud_pos {
        if !x.is_finite() || !y.is_finite() {
            p.perf_hud_pos = None;
        }
    }
    if !p.comment_w.is_finite() {
        p.comment_w = crate::ui::COMMENT_W;
    }
    p.comment_w = p.comment_w.clamp(crate::ui::COMMENT_W_MIN, crate::ui::COMMENT_W_MAX);
    if !p.notify_w.is_finite() || p.notify_w <= 0.0 {
        p.notify_w = crate::ui::SIDE_PANEL_W;
    }
    p.notify_w = p.notify_w.clamp(crate::ui::SIDE_PANEL_W_MIN, crate::ui::SIDE_PANEL_W_MAX);
    if !p.message_w.is_finite() || p.message_w <= 0.0 {
        p.message_w = crate::ui::SIDE_PANEL_W;
    }
    p.message_w = p.message_w.clamp(crate::ui::SIDE_PANEL_W_MIN, crate::ui::SIDE_PANEL_W_MAX);
    p.ui_size_level = p.ui_size_level.min(crate::ui::UI_SIZE_MAX);
    // 字体档统一为五档：0=特小 1=小 2=标准（中间档，默认） 3=大 4=特大。
    // 旧语义版本按等效视觉大小映射到新档位（保留原系数先归一到 ver3 的 0/1，再 +2）：
    //   ver<2 原始 0/1/2（1.0/1.15/1.32）→ 2/2/3；ver2（1.15/1.32/1.50）→ 2/3/4；ver3（1.15/1.32）→ 2/3。
    let font_ver = p.font_level_ver;
    let map_font_level = |v: u8, ver: u8| -> u8 {
        match ver {
            0 | 1 => (v.min(2).saturating_sub(1)).min(1) + crate::ui::FONT_LEVEL_STANDARD,
            2 => v.min(2) + crate::ui::FONT_LEVEL_STANDARD,
            3 => v.min(1) + crate::ui::FONT_LEVEL_STANDARD,
            _ => v.min(crate::ui::FONT_LEVEL_MAX),
        }
    };
    if font_ver < FONT_LEVEL_VER_CURRENT {
        p.font_ui = map_font_level(p.font_ui, font_ver);
        p.font_comment = map_font_level(p.font_comment, font_ver);
        p.font_nav = map_font_level(p.font_nav, font_ver);
        p.font_danmaku = map_font_level(p.font_danmaku, font_ver);
        p.font_detail = map_font_level(p.font_detail, font_ver);
        p.font_level_ver = FONT_LEVEL_VER_CURRENT;
    }
    // 五档上限（2=标准）；旧版本/损坏文件里的越界值一律钳到 0..=4。
    p.font_ui = p.font_ui.min(crate::ui::FONT_LEVEL_MAX);
    p.font_comment = p.font_comment.min(crate::ui::FONT_LEVEL_MAX);
    p.font_nav = p.font_nav.min(crate::ui::FONT_LEVEL_MAX);
    p.font_danmaku = p.font_danmaku.min(crate::ui::FONT_LEVEL_MAX);
    p.font_detail = p.font_detail.min(crate::ui::FONT_LEVEL_MAX);
    p.comment_avatar_level = p.comment_avatar_level.min(2);
    p.rail_item_level = p.rail_item_level.min(2);
    p.live_chat_font = p.live_chat_font.min(1);
    if !p.live_panel_w.is_finite() || p.live_panel_w < 0.0 {
        p.live_panel_w = 0.0;
    }
    p.live_panel_w = p.live_panel_w.min(crate::ui::LIVE_PANEL_MAX_W);
    p
}


pub fn save_to(dir: &Path, p: &Prefs) {
    let path = path_in(dir);
    if let Some(d) = path.parent() {
        let _ = fs::create_dir_all(d);
    }
    if let Ok(s) = serde_json::to_string_pretty(p) {
        let _ = fs::write(path, s);
    }
}

pub fn autostart_command() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let s = exe.to_string_lossy().to_string();
    Some(format!("\"{}\" shell", s))
}

/// 1.0.29: 以无控制台窗口方式启动 reg.exe，避免冷启动/切自启开关时闪出 cmd 黑框。
fn reg_command(args: &[&str]) -> std::process::Command {
    let mut c = std::process::Command::new("reg");
    c.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// 查询注册表 HKCU Run 是否已写入自启项。
/// 红线：注册表值名保持 "Rust-DY" 不变（属于本机状态，改名会让既有自启勾选丢失）。
pub fn autostart_registered() -> bool {
    let out = reg_command(&["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "Rust-DY"])
        .output();
    matches!(out, Ok(o) if o.status.success())
}

pub fn set_autostart(on: bool) -> Result<(), String> {
    if on {
        let cmd = autostart_command().ok_or("无法定位 Rustreel.exe 路径")?;
        let st = reg_command(&[
            "add",
            r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
            "/v",
            "Rust-DY",
            "/t",
            "REG_SZ",
            "/d",
            &cmd,
            "/f",
        ])
        .status()
        .map_err(|e| format!("reg add 失败: {}", e))?;
        if !st.success() {
            return Err("写入开机自启注册表失败".into());
        }
    } else {
        let st = reg_command(&["delete", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "Rust-DY", "/f"])
            .status()
            .map_err(|e| format!("reg delete 失败: {}", e))?;
        let _ = st;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_prefs_json_gets_cache_defaults() {
        let p: Prefs = serde_json::from_str(
            r#"{"tray_close":true,"remember_window":false,"auto_clean":false}"#,
        )
        .expect("partial prefs");
        assert!(p.tray_close);
        assert!(!p.remember_window);
        assert!(!p.auto_clean, "explicit false must survive");
        assert_eq!(p.cache_cap_mb, DEFAULT_CACHE_CAP_MB);
        assert_eq!(p.interp_target, 0);
        assert_eq!(p.settings_last_tab, 0);
        assert_eq!(p.cache_last_clean, 0);
        assert!(p.remember_settings);
        assert_eq!(p.play_speed, 1.0);
        assert!(p.auto_next);
        assert!(p.danmaku_on);
        assert_eq!(p.perf_hud_pos, None);
        assert_eq!((p.font_ui, p.font_comment, p.font_nav, p.font_danmaku, p.font_detail), (2, 3, 2, 3, 2));
        assert_eq!((p.font_group_collapsed, p.comment_avatar_level, p.rail_item_level), (true, 1, 1));
        assert!(!p.reply_hint_seen);
        assert_eq!(p.download_quality, DEFAULT_DOWNLOAD_QUALITY);
        assert!(p.fsr_easu, "FSR 超分默认开启");
        assert!(p.volume_normalize, "音量均衡默认开启");
        let missing: Prefs = serde_json::from_str("{}").unwrap();
        assert!(missing.volume_normalize, "旧配置缺少字段时应回退默认开启");
    }

    #[test]
    fn volume_normalize_prefs_roundtrip() {
        let off: Prefs = serde_json::from_str(r#"{"volume_normalize":false}"#).unwrap();
        assert!(!off.volume_normalize);
        let dir = std::env::temp_dir().join(format!("rust-dy-prefs-volnorm-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        save_to(&dir, &off);
        assert!(!load_from(&dir).volume_normalize, "关闭状态需持久化");
        save_to(&dir, &Prefs::default());
        assert!(load_from(&dir).volume_normalize, "默认开启需持久化");
        let explicit_on: Prefs = serde_json::from_str(r#"{"volume_normalize":true}"#).unwrap();
        save_to(&dir, &explicit_on);
        assert!(load_from(&dir).volume_normalize, "已显式开启的偏好必须保留 true");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fsr_easu_prefs_roundtrip() {
        let off: Prefs = serde_json::from_str(r#"{"fsr_easu":false}"#).unwrap();
        assert!(!off.fsr_easu);
        let dir = std::env::temp_dir().join(format!("rust-dy-prefs-fsr-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        save_to(&dir, &off);
        assert!(!load_from(&dir).fsr_easu, "关闭状态需持久化");
        save_to(&dir, &Prefs::default());
        assert!(load_from(&dir).fsr_easu, "默认开启需持久化");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_quality_roundtrip_and_clamp() {
        for raw in [0u8, 1, 2, 9] {
            let p: Prefs = serde_json::from_str(&format!(r#"{{"download_quality":{}}}"#, raw)).unwrap();
            let dir = std::env::temp_dir().join(format!("rust-dy-prefs-dlq-{}-{}", std::process::id(), raw));
            let _ = fs::create_dir_all(&dir);
            save_to(&dir, &p);
            let back = load_from(&dir);
            assert_eq!(back.download_quality, raw.min(2));
            let _ = fs::remove_dir_all(&dir);
        }
        assert_eq!(Prefs::default().download_quality, 0, "默认跟随当前播放");
    }

    #[test]
    fn font_prefs_roundtrip_and_clamp() {
        let p: Prefs = serde_json::from_str(
            r#"{"font_ui":9,"font_comment":0,"font_nav":255,"font_danmaku":2,"font_detail":7,"font_level_ver":2,"reply_hint_seen":true,"comment_avatar_level":5,"rail_item_level":9}"#,
        )
        .unwrap();
        let dir = std::env::temp_dir().join(format!("rust-dy-prefs-font-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        save_to(&dir, &p);
        let back = load_from(&dir);
        // ver2 三档（1.15/1.32/1.50）→ 五档 标准(2)/大(3)/特大(4)，越界钳到 2 再映射。
        assert_eq!((back.font_ui, back.font_comment), (4, 2));
        assert_eq!((back.font_nav, back.font_danmaku, back.font_detail), (4, 4, 4));
        assert_eq!((back.comment_avatar_level, back.rail_item_level), (2, 2));
        assert!(back.reply_hint_seen);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_font_levels_migrate_once_to_new_scale() {
        // 无 font_level_ver 的最老三档（1.0/1.15/1.32）：按 ver3 归一后落入五档 标准(2)/标准(2)/大(3)。
        let legacy: Prefs = serde_json::from_str(
            r#"{"font_ui":2,"font_comment":1,"font_nav":0,"font_danmaku":2,"font_detail":1}"#,
        )
        .unwrap();
        assert_eq!(legacy.font_level_ver, 0);
        let dir = std::env::temp_dir().join(format!("rust-dy-prefs-font-legacy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        save_to(&dir, &legacy);
        let migrated = load_from(&dir);
        assert_eq!(
            (migrated.font_ui, migrated.font_comment, migrated.font_nav, migrated.font_danmaku, migrated.font_detail),
            (3, 2, 2, 3, 2)
        );
        assert_eq!(migrated.font_level_ver, FONT_LEVEL_VER_CURRENT);
        // ver3 两档（标准 1.15 / 更大 1.32）→ 五档 标准(2) / 大(3)。
        let v3: Prefs = serde_json::from_str(
            r#"{"font_ui":1,"font_comment":0,"font_nav":1,"font_danmaku":0,"font_detail":1,"font_level_ver":3}"#,
        )
        .unwrap();
        save_to(&dir, &v3);
        let m3 = load_from(&dir);
        assert_eq!(
            (m3.font_ui, m3.font_comment, m3.font_nav, m3.font_danmaku, m3.font_detail),
            (3, 2, 3, 2, 3)
        );
        assert_eq!(m3.font_level_ver, FONT_LEVEL_VER_CURRENT);
        // 写回新版本后再读不重复换算；越界值（9）无条件钳到 4=特大。
        let mut again = migrated.clone();
        again.font_ui = 9;
        save_to(&dir, &again);
        let reloaded = load_from(&dir);
        assert_eq!(reloaded.font_ui, 4);
        assert_eq!((reloaded.font_comment, reloaded.font_nav, reloaded.font_danmaku, reloaded.font_detail), (2, 2, 3, 2));
        // 全新默认：界面/导航/详情为 2=「标准」（中间档），评论/弹幕为 3=「大」；版本为当前值；头像/操作栏仍为 1=100%。
        let fresh = Prefs::default();
        assert_eq!((fresh.font_ui, fresh.font_comment, fresh.font_nav, fresh.font_danmaku, fresh.font_detail), (2, 3, 2, 3, 2));
        assert_eq!((fresh.comment_avatar_level, fresh.rail_item_level), (1, 1));
        assert_eq!(fresh.font_level_ver, FONT_LEVEL_VER_CURRENT);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remembered_settings_roundtrip_and_normalize() {
        let mut p = Prefs::default();
        p.remember_settings = false;
        p.play_speed = 1.5;
        p.volume = 0.42;
        p.muted = true;
        p.quality_pref = Some("720".into());
        p.auto_next = false;
        p.auto_replay = true;
        p.clear_screen = true;
        p.danmaku_on = false;
        p.danmaku_opacity = 0.7;
        p.danmaku_rows = 5;
        p.danmaku_size = 4;
        p.danmaku_speed = 1;
        p.perf_hud_pos = Some([321.0, 123.0]);
        let s = serde_json::to_string(&p).unwrap();
        let back = load_from(std::env::temp_dir().join("rust-dy-prefs-nonexistent").as_path());
        assert!(back.remember_settings);
        let parsed: Prefs = serde_json::from_str(&s).unwrap();
        assert!(!parsed.remember_settings);
        assert_eq!(parsed.play_speed, 1.5);
        assert_eq!(parsed.quality_pref.as_deref(), Some("720"));
        assert_eq!(parsed.perf_hud_pos, Some([321.0, 123.0]));
        assert_eq!(parsed.danmaku_rows, 5);
        assert_eq!(parsed.danmaku_size, 4);
        assert_eq!(parsed.danmaku_speed, 1);
    }

    #[test]
    fn legacy_danmaku_prefs_fall_back_to_new_defaults() {
        // 旧版 prefs.json 的 danmaku_area / danmaku_scale 不再使用，新版三轴缺省回落默认值（2 行 / 适中 / 适中）。
        let p: Prefs = serde_json::from_str(r#"{"danmaku_area":2,"danmaku_scale":0,"danmaku_opacity":0.4}"#)
            .expect("legacy prefs");
        assert_eq!(p.danmaku_rows, crate::ui::DM_ROWS_DEFAULT);
        assert_eq!(p.danmaku_size, crate::ui::DM_LEVEL_DEFAULT);
        assert_eq!(p.danmaku_speed, crate::ui::DM_LEVEL_DEFAULT);
        assert_eq!(p.danmaku_opacity, 0.4);
    }

    #[test]
    fn empty_json_uses_defaults() {
        let p: Prefs = serde_json::from_str("{}").expect("empty prefs");
        assert!(p.auto_clean);
        assert_eq!(p.cache_cap_mb, 500);
        assert_eq!(cache_cap_choice(p.cache_cap_mb), 1);
        assert!(!p.live_hide_lottery);
        assert!(!p.live_hide_enter);
    }

    #[test]
    fn live_hide_prefs_default_and_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rust-dy-prefs-livehide-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let base = load_from(&dir);
        assert!(!base.live_hide_lottery);
        assert!(!base.live_hide_enter);
        let mut p = base;
        p.live_hide_lottery = true;
        p.live_hide_enter = true;
        save_to(&dir, &p);
        let loaded = load_from(&dir);
        assert!(loaded.live_hide_lottery);
        assert!(loaded.live_hide_enter);
        p.live_hide_lottery = false;
        save_to(&dir, &p);
        let loaded2 = load_from(&dir);
        assert!(!loaded2.live_hide_lottery);
        assert!(loaded2.live_hide_enter);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_cap_normalized_to_three_tiers() {
        assert_eq!(normalize_cache_cap_mb(200), 200);
        assert_eq!(normalize_cache_cap_mb(500), 500);
        assert_eq!(normalize_cache_cap_mb(1024), 1024);
        assert_eq!(normalize_cache_cap_mb(123), 500);
        assert_eq!(cache_cap_choice(200), 0);
        assert_eq!(cache_cap_choice(1024), 2);
    }

    #[test]
    fn comment_width_default_and_clamped_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rust-dy-prefs-commentw-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let base: Prefs = serde_json::from_str("{}").expect("empty prefs");
        assert_eq!(base.comment_w, crate::ui::COMMENT_W);
        assert_eq!(base.comment_w, 380.0, "评论区默认宽度 380");
        for (raw, expect) in [(999.0f32, 640.0f32), (10.0, 300.0), (512.0, 512.0)] {
            fs::write(path_in(&dir), format!(r#"{{"comment_w":{}}}"#, raw)).unwrap();
            let p = load_from(&dir);
            assert_eq!(p.comment_w, expect);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn side_panel_width_defaults_and_clamped_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rust-dy-prefs-sidepanelw-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let base: Prefs = serde_json::from_str("{}").expect("empty prefs");
        assert_eq!(base.notify_w, crate::ui::SIDE_PANEL_W);
        assert_eq!(base.message_w, crate::ui::SIDE_PANEL_W);
        assert_eq!(base.notify_w, 424.0);
        assert_eq!(base.message_w, 424.0);
        for (raw, en, em) in [
            (r#"{"notify_w":999,"message_w":10}"#, 640.0f32, 280.0f32),
            (r#"{"notify_w":512,"message_w":460}"#, 512.0, 460.0),
            (r#"{"notify_w":0,"message_w":0}"#, 424.0, 424.0),
        ] {
            fs::write(path_in(&dir), raw).unwrap();
            let p = load_from(&dir);
            assert_eq!(p.notify_w, en);
            assert_eq!(p.message_w, em);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}