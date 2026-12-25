//! Direct2D + DirectWrite overlay UI (same D3D11 device as D3D11VA decode).
//! Layout follows 《界面规格：抖音原生客户端（M2）》 (2026-12-17):
//! top bar 56, left nav 168, stage with <=256px blurred cover fill, right rail,
//! bottom-left caption with 160px scrim, 48px control bar, 360px read-only comment panel,
//! vector-path icons (1.5px white strokes, no icon fonts / no image assets),
//! brand red only on the progress fill and the follow "+" badge.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

thread_local! {
    /// Current layout mode for geometry helpers that only take `fullscreen`:
    /// true = official immersive layout (secondary video-detail page / full-height top-left search),
    /// false = legacy main layout (left nav + centered top search) and other browse pages.
    static IMMERSIVE_LAYOUT: Cell<bool> = const { Cell::new(false) };
    /// 直播间顶栏状态位：bit0=直播间打开、bit1=右侧侧栏展开、bit2=已关注。
    /// WM_NCHITTEST 用它判断顶栏哪些区域是控件、必须留在客户区（否则会被 HTCAPTION 吞掉点击）。
    static LIVE_CHROME: Cell<u8> = const { Cell::new(0) };
}

/// 1.0.36: select legacy main layout vs immersive secondary-page layout for geometry helpers.
pub fn set_immersive_layout(v: bool) {
    IMMERSIVE_LAYOUT.with(|c| c.set(v));
}

pub fn immersive_layout_ctx() -> bool {
    IMMERSIVE_LAYOUT.with(|c| c.get())
}

/// 同步直播间顶栏状态位（hit_test / draw 每帧写入，WM_NCHITTEST 同线程读取）。
pub fn set_live_chrome(open: bool, panel_open: bool, followed: bool) {
    let mut v = 0u8;
    if open {
        v |= 1;
    }
    if panel_open {
        v |= 2;
    }
    if followed {
        v |= 4;
    }
    LIVE_CHROME.with(|c| c.set(v));
}

/// 直播间全屏（含网页全屏）时窗口按钮隐藏，右上角展开胶囊贴右缘，WM_NCHITTEST 需同步该状态位。
pub fn set_live_chrome_full(full: bool) {
    LIVE_CHROME.with(|c| {
        let v = c.get();
        c.set(if full { v | 8 } else { v & !8 });
    });
}

static UI_PROF_STATIC_CALLS: AtomicU64 = AtomicU64::new(0);
static UI_PROF_STATIC_NS: AtomicU64 = AtomicU64::new(0);
static UI_PROF_DRAW_CALLS: AtomicU64 = AtomicU64::new(0);
static UI_PROF_IMG_NS: AtomicU64 = AtomicU64::new(0);
static UI_PROF_DYN_NS: AtomicU64 = AtomicU64::new(0);

static UI_SCALE_BITS: AtomicU32 = AtomicU32::new(0x3F800000); // 1.0f32
static COMMENT_T_BITS: AtomicU32 = AtomicU32::new(0x3F800000); // 0..1 slide-in progress
static COMMENT_W_BITS: AtomicU32 = AtomicU32::new(0x43B40000); // 360.0f32 default panel width
/// 直播间右侧评论侧栏宽度偏好（逻辑像素）：0 = 自动（随窗口缩放，默认 538×k）；>0 = 用户拖拽后的宽度。
static LIVE_PANEL_W_BITS: AtomicU32 = AtomicU32::new(0);

/// Rustreel 艺术字透明底定版 `icons/rustreel-wordmark-transparent.png`：白字透明底，1472×382，
/// 已裁掉黑底原图的大黑边（黑底 `rustreel-wordmark.png` 仅作存档，界面不直接用）。
/// UI 里按位图原始宽高比等比显示：不拉伸变形、不加描边阴影、不改字距。
const WORDMARK_ASPECT: f32 = 1472.0 / 382.0;

pub fn set_ui_scale(s: f32) {
    let s = if s.is_finite() && s >= 0.5 && s <= 4.0 { s } else { 1.0 };
    UI_SCALE_BITS.store(s.to_bits(), Ordering::Relaxed);
}

pub fn ui_scale() -> f32 {
    f32::from_bits(UI_SCALE_BITS.load(Ordering::Relaxed))
}

pub fn set_comment_t(t: f32) {
    COMMENT_T_BITS.store(t.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
}

pub fn comment_t() -> f32 {
    f32::from_bits(COMMENT_T_BITS.load(Ordering::Relaxed))
}

/// 评论区宽度设置（绝对限位 [300, 640]，默认 360）。返回保存的原始偏好值。
pub fn comment_width_setting() -> f32 {
    let w = f32::from_bits(COMMENT_W_BITS.load(Ordering::Relaxed));
    if w.is_finite() {
        w.clamp(COMMENT_W_MIN, COMMENT_W_MAX)
    } else {
        COMMENT_W
    }
}

/// 写入评论区宽度偏好（仅做绝对限位；窗口自适应在 `comment_width_for` 中完成）。
pub fn set_comment_width(w: f32) {
    if w.is_finite() {
        COMMENT_W_BITS.store(w.clamp(COMMENT_W_MIN, COMMENT_W_MAX).to_bits(), Ordering::Relaxed);
    }
}

/// 结合当前窗口宽度计算生效宽度：
/// - 绝对范围 300..=640；
/// - 不超过窗口宽度的 62%，且按主界面（160 导航）计算仍至少给视频舞台留 320px；
/// - 仍保证不小于最小值（极小窗口下允许占满剩余空间，但不会低于 300）。
fn clamp_comment_width_for(w: f32, cw: f32) -> f32 {
    let w = if w.is_finite() { w.clamp(COMMENT_W_MIN, COMMENT_W_MAX) } else { COMMENT_W };
    if !cw.is_finite() || cw <= 1.0 {
        return w;
    }
    let max_rel = (cw * 0.62).min(COMMENT_W_MAX);
    // 主界面左侧还有 160px 导航栏：按最保守情况保证视频舞台仍至少留 320px。
    let max_stage = (cw - NAV_W - 320.0).min(COMMENT_W_MAX);
    let max_w = max_rel.min(max_stage).max(COMMENT_W_MIN);
    let min_w = COMMENT_W_MIN.min(max_w);
    w.clamp(min_w, max_w)
}

/// 当前窗口下的评论面板生效宽度（供舞台/抽屉/胶囊/命中检测统一使用）。
pub fn comment_width_for(cw: f32) -> f32 {
    clamp_comment_width_for(comment_width_setting(), cw)
}

/// 拖拽调整时写入并返回当前窗口下的生效宽度（避免在窄窗口下保存不可见的超出值）。
pub fn set_comment_width_drag(cw: f32, desired: f32) -> f32 {
    let eff = clamp_comment_width_for(desired, cw);
    COMMENT_W_BITS.store(eff.to_bits(), Ordering::Relaxed);
    eff
}

/// 直播间侧栏宽度偏好（0 = 自动；>0 为用户保存的逻辑像素宽度）。
/// 注意：这里只做绝对上限保护（≤ LIVE_PANEL_MAX_W），下限必须留给 clamp_live_panel_w_for 按 live_k(cw)
/// 实时计算——否则小窗拖到 440×k 后被这里再抬回 440 会卡死在下限上方（曾导致 1597 宽拖拽最小只能到 440）。
pub fn live_panel_width_setting() -> f32 {
    let w = f32::from_bits(LIVE_PANEL_W_BITS.load(Ordering::Relaxed));
    if w.is_finite() && w > 0.0 {
        w.min(LIVE_PANEL_MAX_W)
    } else {
        0.0
    }
}
/// 写入直播间侧栏宽度偏好：<=0 / 非有限值 = 恢复自动。
pub fn set_live_panel_width(w: f32) {
    if w.is_finite() && w > 0.0 {
        LIVE_PANEL_W_BITS.store(w.min(LIVE_PANEL_MAX_W).to_bits(), Ordering::Relaxed);
    } else {
        LIVE_PANEL_W_BITS.store(0, Ordering::Relaxed);
    }
}
/// 按当前窗口宽度夹取直播间侧栏宽度：
/// - 默认自动 = 538×k，随窗口等比缩放（k 下限 0.85，小窗不再缩成看不清的细条）；
/// - 用户拖拽值在 [440×k, 760×k] 内；
/// - 同时给视频区至少留 520×k（且不低于窗口 55% / 120px 兜底），保证画面与控制行不被侧栏挤没。
fn clamp_live_panel_w_for(w: f32, cw: f32) -> f32 {
    let k = live_k(cw);
    // 自动宽度 = 538×k，但不超过窗口宽的 36%（小窗默认关闭态不要把画面挤到一半以下；
    // 如 960 宽时 538×0.85=457 会占 47%，被压到 374 下限 ≈ 39%；1597 宽时仍是 457 ≈ 28.6%）。
    let auto = if cw.is_finite() && cw > 1.0 {
        (LIVE_PANEL_BASE_W * k).min(cw * 0.36)
    } else {
        LIVE_PANEL_BASE_W * k
    };
    let raw = if w.is_finite() && w > 0.0 {
        w.clamp(LIVE_PANEL_MIN_W * k, LIVE_PANEL_MAX_W * k)
    } else {
        auto
    };
    if !cw.is_finite() || cw <= 1.0 {
        return raw;
    }
    let min_video = (520.0 * k).min(cw * 0.55).max(120.0);
    let max_win = (cw - min_video).max(80.0);
    let max_w = (LIVE_PANEL_MAX_W * k).min(max_win).max(80.0);
    let min_w = (LIVE_PANEL_MIN_W * k).min(max_w).max(80.0);
    raw.clamp(min_w, max_w)
}
/// 当前窗口下直播间侧栏生效宽度（布局 / 命中 / 舞台收缩统一使用）。
pub fn live_panel_width_for(cw: f32) -> f32 {
    clamp_live_panel_w_for(live_panel_width_setting(), cw)
}
/// 拖拽时写入并返回当前窗口下生效的侧栏宽度（到达限位时返回夹取后的值）。
pub fn set_live_panel_width_drag(cw: f32, desired: f32) -> f32 {
    let eff = clamp_live_panel_w_for(desired, cw);
    LIVE_PANEL_W_BITS.store(eff.to_bits(), Ordering::Relaxed);
    eff
}
/// 直播间侧栏左缘拉伸手柄命中区（±7px，贯穿整个窗口高度）。
pub fn live_panel_resize_hit(cw: f32, ch: f32, mx: f32, my: f32) -> bool {
    let (px, _, _, _) = live_panel_rect(cw, ch);
    my >= 0.0 && my <= ch && (mx - px).abs() <= 7.0
}
use windows::core::{w, Interface};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Graphics::Direct2D as d2d;
use windows::Win32::Graphics::Direct2D::Common as d2dc;
use windows::Win32::Graphics::DirectWrite as dw;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Resource, ID3D11ShaderResourceView, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface, IDXGISwapChain1};

pub const TOP_H: f32 = 64.0;
pub const NAV_W: f32 = 160.0;
pub const CTRL_H: f32 = 48.0;
pub const COMMENT_W: f32 = 360.0;
pub const COMMENT_W_MIN: f32 = 300.0;
pub const COMMENT_W_MAX: f32 = 640.0;
pub const RAIL_SAFE: f32 = 88.0;
/// Gap between the rounded stage bottom edge and the window bottom (official 8.8.1).
pub const BOTTOM_MARGIN: f32 = 10.0;
/// Official desktop keeps a dark strip between the stage and the window's right edge
/// (the vertical prev/next capsule sits in this strip).
pub const STAGE_RIGHT_GUTTER: f32 = 66.0;
// Official desktop chrome geometry (measured from the 8.8.1 client at 125% scaling):
// 56 logical top bar, 160 sidebar, custom Windows caption buttons drawn by the app itself.
pub const WIN_BTN_W: f32 = 46.0;
pub const WIN_BTN_H: f32 = 36.0;
pub const WIN_BTN_COUNT: usize = 3;
pub const TOP_ICON_COUNT: usize = 2;
pub const TOP_ICON_SIZE: f32 = 36.0;
pub const AVATAR_D: f32 = 38.0;
/// Gap between the top-right avatar and caption buttons reserved for the pin + separator.
pub const PIN_SLOT: f32 = 36.0;
pub const SIDE_PANEL_W: f32 = 424.0;
pub const PANEL_NONE: u8 = 0;
pub const PANEL_NOTIFY: u8 = 1;
pub const PANEL_MESSAGES: u8 = 2;

#[derive(Clone)]
pub struct CommentUi {
    pub cid: String,
    pub user: String,
    pub text: String,
    pub digg: u64,
    /// Local optimistic like state (comment/digg API).
    pub liked: bool,
    /// D14: 点踩（心碎图标）本地乐观状态；点踩与点赞互斥。
    pub disliked: bool,
    pub avatar: String,
    pub time_ago: String,
    /// 发布时间（Unix 秒，评论排序用；0 表示未知）。
    pub create_time: i64,
    /// 最新回复时间（自身发布时间与已解析回复时间取最大，评论排序用）。
    pub latest_reply_time: i64,
    pub ip: String,
    pub author: bool,
    pub pinned: bool,
    pub reply_total: u64,
    pub replies: Vec<CommentUi>,
    pub expanded: bool,
    pub reply_loading: bool,
    pub replies_loaded: bool,
    pub reply_cursor: u64,
    pub replies_has_more: bool,
    pub reply_error: Option<String>,
    /// 被回复的那条评论 cid（接口 reply_to_reply_id；"0"/空 表示直接回复主楼）。
    pub reply_to_reply_id: String,
    /// 接口直接给出的被回复人昵称（部分回复分页返回，作补全兜底）。
    pub reply_to_username: String,
    /// 归一化后的「谁回复谁」目标昵称：仅回复楼中楼成员时非空，UI 画 `昵称 › reply_to`。
    pub reply_to: String,
    /// 视频作者赞过该评论（接口 is_author_digged）。
    pub author_digged: bool,
}

impl CommentUi {
    pub fn reply_badge(&self) -> &'static str {
        if self.author {
            "作者"
        } else if self.pinned {
            "置顶"
        } else {
            ""
        }
    }

    /// Label for the reply expand/collapse toggle; shared by layout and drawing so hit width always matches text.
    pub fn reply_toggle_label(&self) -> String {
        if self.reply_loading {
            "加载回复中…".to_string()
        } else if self.expanded {
            if self.replies_has_more && !self.replies_loaded && self.reply_error.is_none() {
                "展开更多回复".to_string()
            } else {
                "收起".to_string()
            }
        } else if self.reply_error.is_some() {
            "展开失败，点击重试".to_string()
        } else {
            format!("展开 {} 条回复", self.reply_total.max(self.replies.len() as u64))
        }
    }
}
pub struct QualityOpt {
    pub label: &'static str,
    pub available: bool,
    pub active: bool,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FlashKind {
    Play,
    Pause,
    SeekMinus,
    SeekPlus,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OverlayKind {
    None,
    Loading,
    ErrorRetry,
    ErrorSkip,
    Replay,
}
pub enum Overlay<'a> {
    None,
    Loading(&'a str),
    Error {
        text: &'a str,
        detail: &'a str,
        retry: bool,
        skip: bool,
        network: bool,
    },
    Replay,
}
pub fn overlay_kind(o: &Overlay) -> OverlayKind {
    match o {
        Overlay::None => OverlayKind::None,
        Overlay::Loading(_) => OverlayKind::Loading,
        Overlay::Error { retry: true, .. } => OverlayKind::ErrorRetry,
        Overlay::Error { skip: true, .. } => OverlayKind::ErrorSkip,
        Overlay::Error { .. } => OverlayKind::Loading,
        Overlay::Replay => OverlayKind::Replay,
    }
}

#[derive(Clone, Debug, Default)]
pub struct MineItemUi {
    pub aweme_id: String,
    pub desc: String,
    pub author: String,
    pub cover: String,
    pub digg: u64,
    pub duration_ms: i64,
    /// 1:1 复刻：TA 的作品网格角标（作者置顶作品 / 图文作品）。
    pub pinned: bool,
    pub is_images: bool,
    /// P0：发布时间戳（秒），用于「最新发布」筛选排序与日期分组
    pub create_time: i64,
}

#[derive(Clone, Debug, Default)]
pub struct FollowLiveUi {
    pub nickname: String,
    pub avatar: String,
    pub badge: String,
}

/// 浏览页（精选 / 搜索完成页）卡片数据。
#[derive(Clone, Debug, Default)]
pub struct BrowseCardUi {
    pub title: String,
    pub author: String,
    pub meta: String,
    pub cover: String,
    pub digg: u64,
    pub duration_ms: i64,
}

pub const BROWSE_NONE: u8 = 0;
pub const BROWSE_PICKS: u8 = 1;
pub const BROWSE_SEARCH: u8 = 2;
/// 「直播」tab：官方 PC 客户端式直播广场（频道 tabs + 精选大卡/我的关注/3 小卡 + 更多直播 5 列网格）。
pub const BROWSE_LIVE: u8 = 3;

/// 直播广场卡片数据（对应 `VideoItem` 里的一个在播房间）。
#[derive(Clone, Debug, Default)]
pub struct LiveCardUi {
    /// 直播标题（已去掉「直播中 · 」前缀；无标题时为空串，UI 兜底显示「正在直播」）。
    pub title: String,
    pub author: String,
    pub avatar: String,
    pub cover: String,
    pub online: u64,
    /// 已关注主播（网格卡左上角「你的关注」角标）。
    pub followed: bool,
}

/// 1:1 复刻（2026-12-20）：图文作品播放页数据（D17）。
/// 图文模式：整页模糊底 + 居中竖图 + 精简控制条（顺序连播/清屏/画中画/音量/全屏），无进度条与弹幕。
#[derive(Clone, Copy)]
pub struct ImagePostUi<'a> {
    pub url: &'a str,
    pub search_title: &'a str,
    /// D17+：翻页横向滑动过渡中的旧图 URL（过渡结束/未过渡时为空）。
    pub from_url: &'a str,
    /// D17+：+1 下一张（内容向左滑出、新图从右滑入）/ -1 上一张（反向）/ 0 无过渡。
    pub slide_dir: i8,
    /// D17+：滑动进度 0..1（已 ease-out）。
    pub slide_p: f32,
    /// D17+：当前图文作品的图片总数（> 1 才显示左右翻页圆钮）。
    pub count: usize,
}

/// v1.0.87 U12：作者主页「合集」条目（封面 + 名称 + 集数）。
#[derive(Clone, Copy)]
pub struct AuthorMixUi<'a> {
    pub mix_id: &'a str,
    pub name: &'a str,
    pub cover: &'a str,
    pub episodes: u32,
    pub play: u64,
}

/// P1-3：作者头部合集胶囊展开的剧集行。
#[derive(Clone, Copy)]
pub struct AuthorCollectionRowUi<'a> {
    pub title: &'a str,
    pub ep: u32,
    pub cur: bool,
}

/// v1.0.87 U12：作者主页「关注 / 粉丝」列表行。
#[derive(Clone, Copy)]
pub struct AuthorUserUi<'a> {
    pub nickname: &'a str,
    pub avatar: &'a str,
    /// 0 无认证 / 1 蓝V / 2 黄V
    pub verify: u8,
    pub secondary: &'a str,
}

/// D19 关注页「我的关注」行数据。
#[derive(Clone, Copy)]
pub struct FollowUserUi<'a> {
    pub nickname: &'a str,
    pub avatar: &'a str,
    /// 0 无认证 / 1 蓝V / 2 黄V
    pub verify: u8,
    pub secondary: &'a str,
    pub unread: bool,
}

/// D19 关注页三栏（左导航 + 关注列表栏 + 内容区）数据。
pub struct FollowPageUi<'a> {
    pub open: bool,
    pub loading: bool,
    pub loading_more: bool,
    pub error: Option<&'a str>,
    pub live_rows: &'a [FollowLiveUi],
    pub users: &'a [FollowUserUi<'a>],
    pub total: u64,
    pub list_scroll: f32,
    pub grid_scroll: f32,
    pub query: &'a str,
    pub query_focus: bool,
    pub sort_label: &'a str,
    pub cards: &'a [BrowseCardUi],
    pub grid_loading: bool,
    /// P0：站内关注播放流——全屏沉浸态、切条过渡进度(0..1,1=完成)、首帧加载中、已有激活视频
    pub theater: bool,
    pub transition: f32,
    pub media_loading: bool,
    pub active: bool,
    /// P1-2：当前关注流卡片为直播预览（精简控制条 + 点击/按 B 进直播间）
    pub live_preview: bool,
    pub live_nick: &'a str,
    pub live_desc: &'a str,
}

#[derive(Clone, Copy)]
pub struct LiveChatUi<'a> {
    pub user: &'a str,
    pub text: &'a str,
}

#[derive(Clone, Copy)]
pub struct LiveRankUi<'a> {
    pub rank: u32,
    pub nickname: &'a str,
    /// v1.0.85 U07f：非空 → 分档标题行（如「51级及以上观众」），本行不画名次与昵称
    pub group: &'a str,
    pub group_count: u64,
    pub level: u32,
    pub score: u64,
}

/// D19 直播间全宽沉浸页数据（视频画面由渲染层直绘，这里只画 chrome / 面板 / 弹幕）。
pub struct LiveRoomUi<'a> {
    pub open: bool,
    pub room_id: &'a str,
    pub nickname: &'a str,
    pub avatar: &'a str,
    pub quality: &'a str,
    pub online: u64,
    pub like_total: u64,
    pub chats: &'a [LiveChatUi<'a>],
    pub ranks: &'a [LiveRankUi<'a>],
    pub panel_open: bool,
    pub panel_tab: u8,
    /// 礼物特效开关（右下「礼」按钮亮/灭，仅界面状态）
    pub gift_fx: bool,
    pub input: &'a str,
    pub input_focus: bool,
    pub loading: bool,
    pub error: Option<&'a str>,
    pub idx: usize,
    pub total: usize,
    pub share_open: bool,
    pub connected: bool,
    pub player_error: Option<&'a str>,
    /// v1.0.72 U07d：可选清晰度名称（>1 时顶部胶囊可点开下拉切换）+ 下拉是否展开
    pub quality_opts: &'a [String],
    pub quality_menu_open: bool,
    /// v1.0.85 U07b：主播是否已关注 / 关注请求在途
    pub followed: bool,
    pub follow_pending: bool,
    /// v1.0.85 U07f：分榜 Tab 人数 [1000贡献用户, 高等级用户]（未加载为 None）+ 状态文案（加载中/失败/空）
    pub rank_counts: [Option<u64>; 2],
    pub rank_msg: Option<&'a str>,
    pub rank_loading: bool,
    /// v1.0.85 U07a：直播间点赞请求在途
    pub like_pending: bool,
    /// v1.0.85 U07c：直播间发言请求在途
    pub input_sending: bool,
    /// v1.0.85 U07e：直播间分享二维码（本地 QR 矩阵）与链接
    pub share_qr: Option<(usize, &'a [bool])>,
    pub share_url: &'a str,
    /// 直播间底部控制行（左下暂停/刷新、右下清晰度/弹幕/音量/小窗/全屏、右侧切换直播胶囊）是否显示：
    /// 对齐官方「无操作约 6 秒自动隐藏、移动鼠标重现」，顶栏与侧栏常驻。
    pub ctl_show: bool,
    /// 侧栏底部「屏蔽『来了』进场消息」开关是否开启
    pub hide_enter: bool,
    /// 直播间评论区字号档位：0=标准（默认）1=更大
    pub chat_font: u8,
    /// 评论区聊天流滚动：内容顶部偏移（像素；chat_follow=true 时忽略并贴底跟随最新）
    pub chat_scroll: f32,
    /// 评论区聊天流是否贴底跟随最新消息（在底部时新消息自动顶上来；上滚阅读旧评论后保持视口不动）
    pub chat_follow: bool,
    /// 是否正在拖动评论区滚动条（仅用于滑块高亮）
    pub chat_scroll_dragging: bool,
}

pub struct UiModel<'a> {
    pub title: &'a str,
    pub author: &'a str,
    pub author_avatar: &'a str,
    pub author_meta: &'a str,
    pub declaration: &'a str,
    pub music: &'a str,
    pub share_count: u64,
    pub title_expanded: bool,
    pub slide_dy: f32,
    pub controls_alpha: f32,
    pub volume_t: f32,
    pub comments_scroll: f32,
    pub comments_t: f32,
    pub comments_loading_more: bool,
    pub comment_error: Option<&'a str>,
    pub quality: &'a str,
    pub speed: &'a str,
    pub pos_s: f64,
    pub dur_s: f64,
    pub preview_s: Option<f64>,
    pub paused: bool,
    pub ended: bool,
    pub volume: f32,
    pub muted: bool,
    pub fullscreen: bool,
    pub mini: bool,
    pub show_controls: bool,
    pub has_video: bool,
    pub nav_sel: usize,
    pub nav_hover: Option<usize>,
    pub mouse: Option<(f32, f32)>,
    pub comments_open: bool,
    pub comments: &'a [CommentUi],
    pub comment_total: u64,
    pub like_count: u64,
    pub comment_count: u64,
    pub collect_count: u64,
    pub dragging_progress: bool,
    pub flash: Option<(FlashKind, f32)>,
    pub speed_holding: bool,
    pub switch_loading: bool,
    pub feed_refreshing: bool,
    pub anim_s: f32,
    /// Rustreel 启动页：首屏（feed）就绪前只画黑底 + 居中艺术字 + 版本号小字。
    pub splash: bool,
    pub overlay: Overlay<'a>,
    pub quality_menu_open: bool,
    pub quality_opts: &'a [QualityOpt],
    pub auto_next: bool,
    pub auto_replay: bool,
    pub clear_screen: bool,
    pub danmaku_on: bool,
    // 1.0.9: 弹幕 (list from /danmaku/list/, local optimistic send, display settings)
    pub danmaku_items: &'a [(u64, String)],
    pub danmaku_opacity: f32,
    pub danmaku_area: u8,
    pub danmaku_scale: u8,
    pub dm_menu_open: bool,
    pub dm_input: &'a str,
    pub dm_input_focus: bool,
    pub toast: Option<&'a str>,
    /// v1.0.89：字体大小档位（0=小 1=大 2=更大），四类独立
    pub font_ui_level: u8,
    pub font_comment_level: u8,
    pub font_nav_level: u8,
    pub font_danmaku_level: u8,
    /// v1.0.92：视频左下角作者/详情/声明文字档位（0=小 1=大 2=更大）
    pub font_detail_level: u8,
    pub comment_avatar_level: u8,
    pub rail_item_level: u8,
    /// v1.0.89：首次展开回复提示的当前透明度（None=不显示；由 shell 按 2.6s 淡入淡出计算）
    pub reply_hint_alpha: Option<f32>,
    // M7 original Douyin official-page login (WebView2 inside the login modal)
    pub logged_in: bool,
    pub login_expired: bool,
    pub auth_name: &'a str,
    pub auth_avatar: &'a str,
    pub liked: bool,
    pub collected: bool,
    pub followed: bool,
    pub side_panel: u8,
    pub window_maximized: bool,
    pub login_modal: bool,
    pub login_verify: bool,
    pub login_follow_verify: bool,
    pub login_has_web: bool,
    pub login_qr_scanned: bool,
    pub login_qr_expired: bool,
    pub login_qr: Option<(&'a str, u32, u32, &'a [u8])>,
    pub login_status: &'a str,
    pub login_status_bad: bool,
    pub account_menu: bool,
    pub search_text: &'a str,
    pub search_focus: bool,
    pub search_sugs: &'a [String],
    pub search_sug_sel: Option<usize>,
    /// 1:1 复刻：搜索发现面板「猜你想搜」3×3 词条（由真实联想词 / 热搜轮转生成）。
    pub search_guess: &'a [String],
    pub pick_active: bool,
    pub pick_tab: usize,
    pub help_open: bool,
    pub comment_input: &'a str,
    pub comment_input_focus: bool,
    pub comment_reply_to: &'a str,
    pub notices: &'a [crate::feed::NoticeEntry],
    pub chats: &'a [crate::feed::ChatEntry],
    pub panel_loading: bool,
    pub panel_error: Option<&'a str>,
    pub panel_scroll: f32,
    pub unread_notices: u32,
    // M8: context menu (right click / "更多"), share panel, "我的" page
    pub ctx_menu: Option<(f32, f32)>,
    pub share_open: bool,
    pub share_url: &'a str,
    pub share_qr: Option<(usize, &'a [bool])>,
    pub mine_open: bool,
    pub mine_tab: usize,
    pub mine_items: &'a [MineItemUi],
    pub mine_loading: bool,
    pub mine_loading_more: bool,
    pub mine_error: Option<&'a str>,
    pub mine_scroll: f32,
    // P0：官方个人主页形态
    pub mine_profile_name: &'a str,
    pub mine_profile_avatar: &'a str,
    pub mine_profile_unique: &'a str,
    pub mine_following: u64,
    pub mine_followers: u64,
    pub mine_likes: u64,
    pub mine_aweme_count: u64,
    pub mine_live_count: usize,
    pub mine_subtab: u8,
    pub mine_search: &'a str,
    pub mine_search_focus: bool,
    pub mine_sort_open: bool,
    pub mine_sort_mode: u8,
    pub mine_view_list: bool,
    pub mine_batch: bool,
    pub mine_selected: &'a [String],
    pub mine_reveal: usize,
    pub mine_loading_age_ms: u32,
    pub mine_has_more: bool,
    pub mine_save_login: bool,
    pub settings_open: bool,
    pub perf_hud_on: bool,
    pub perf_hud: &'a PerfHudUi,
    /// 1.0.21：哪个设置项的下拉框正展开（0=无，2=插帧目标，3=插帧档位）
    pub settings_dropdown: u8,
    /// 1.0.61：设置中心模态弹窗数据
    pub settings: SettingsUi<'a>,
    /// v1.0.39：当前面板手动分频档位数量（0..=3）
    pub interp_manual_count: u8,
    // 1.0.12
    pub follow_live: &'a [FollowLiveUi],
    pub follow_live_open: bool,
    pub follow_live_scroll: f32,
    pub comment_tab: u8,
    /// 评论区左缘正在被拖拽拉伸（用于手柄高亮与左右拉伸光标）。
    pub comment_resizing: bool,
    /// 直播间右侧评论侧栏左缘正在被拖拽拉伸（用于手柄高亮与左右拉伸光标）。
    pub live_panel_resizing: bool,
    /// 1.0.27: 评论区文字选中态（评论下标 + 字符区间 [start,end)）
    pub comment_sel: Option<CommentSelUi>,
    /// 1.0.27: 选中文字后右键弹出的「复制」浮层位置
    pub comment_sel_menu: Option<(f32, f32)>,
    pub comment_search_kw: &'a str,
    pub comment_emoji_open: bool,
    /// v1.0.72 U04：@ 好友候选层展开 + 候选昵称
    pub comment_mention_open: bool,
    pub comment_mention_nicks: &'a [String],
    /// 评论排序：0 热门 / 1 最新回复 / 2 发布时间
    pub comment_sort: u8,
    /// 评论排序下拉框是否展开
    pub comment_sort_menu_open: bool,
    pub author_works: &'a [MineItemUi],
    pub author_works_loading: bool,
    pub author_works_error: Option<&'a str>,
    pub author_works_scroll: f32,
    pub author_works_has_more: bool,
    /// v1.0.87 U12：作者主页子页签（0 作品 / 1 喜欢 / 2 合集 / 3 关注 / 4 粉丝）。
    pub author_subtab: u8,
    /// 进入合集后显示合集名（返回按钮）；None 表示未进入合集。
    pub author_mix_open: Option<&'a str>,
    pub author_mixes: &'a [AuthorMixUi<'a>],
    pub author_mixes_loading: bool,
    pub author_mixes_error: Option<&'a str>,
    pub author_mixes_has_more: bool,
    pub author_users: &'a [AuthorUserUi<'a>],
    pub author_users_loading: bool,
    pub author_users_error: Option<&'a str>,
    pub author_users_has_more: bool,
    /// P1-3：作者分栏「相关推荐」Tab 数据
    pub author_related_works: &'a [MineItemUi],
    pub author_related_loading: bool,
    pub author_related_error: Option<&'a str>,
    pub author_related_has_more: bool,
    /// P1-3：作者头部合集胶囊 + 展开剧集面板
    pub author_collection_name: &'a str,
    pub author_collection_open: bool,
    pub author_collection_loading: bool,
    pub author_collection_error: Option<&'a str>,
    pub author_collection_rows: &'a [AuthorCollectionRowUi<'a>],
    /// 1:1 复刻：TA 的作品作者头部（昵称 / 粉丝 / 获赞）与当前播放作品 ID（「播放中」覆盖层）。
    pub author_info_nick: &'a str,
    pub author_info_fans: u64,
    pub author_info_likes: u64,
    pub current_aweme_id: &'a str,
    /// v1.0.72 U08：搜索「用户」页签结果（discover/search type=1）
    pub search_users: &'a [SearchUserUi<'a>],
    pub search_users_loading: bool,
    pub search_users_error: Option<&'a str>,
    pub search_users_has_more: bool,
    pub search_users_scroll: f32,
    /// v1.0.72 U09：合集剧集面板（合集胶囊点击展开）
    pub mix_panel_open: bool,
    pub mix_items: &'a [MixRowUi],
    pub mix_loading: bool,
    pub mix_error: Option<&'a str>,
    pub mix_name: &'a str,
    pub search_history: &'a [String],
    pub search_hot: &'a [String],
    pub search_sort: u8,
    pub search_results: bool,
    pub report_open: bool,
    pub report_reason: usize,
    // 浏览页（精选 / 搜索完成页）
    pub browse_page: u8,
    pub browse_detail: bool,
    /// 从个人/TA作品页打开的二级播放：隐藏沉浸顶栏右上角的「账户」与「消息」两个入口。
    pub hide_immersive_top_icons: bool,
    pub browse_cards: &'a [BrowseCardUi],
    pub browse_scroll: f32,
    pub browse_single: bool,
    pub browse_loading: bool,
    pub browse_error: Option<&'a str>,
    /// 直播广场：顶部频道 tab / 「更多直播」子标签（0=全部）
    pub live_chan: usize,
    pub live_sub: usize,
    /// 直播广场：精选区（频道过滤后，最多画前 4 个：0=大卡，1..=3=小卡）
    pub live_cards: &'a [LiveCardUi],
    /// 直播广场：「更多直播」5 列网格（频道+子标签过滤后，排除精选区已用的房间）
    pub live_grid: &'a [LiveCardUi],
    /// 直播广场原始房间池大小（用于区分「加载中/暂无直播」与「该分类暂无直播」）
    pub live_pool_len: usize,
    /// 直播广场悬停预览：Some((被悬停卡片 hit 下标, (x, y, w, h) 逻辑坐标))，该矩形留空露出底层直播画面。
    pub live_preview: Option<(usize, (f32, f32, f32, f32))>,
    pub search_tab: u8,
    pub search_filter_open: bool,
    pub search_chips: &'a [String],
    pub search_related: &'a [String],
    pub search_chip_active: usize,
    pub search_filter_sort_val: u8,
    pub search_filter_time_val: u8,
    /// 1.0.34：官方沉浸式推荐页布局（无左侧导航/顶栏，视频区=整窗-底部控制条）
    pub immersive: bool,
    /// 1.0.34：点击左上返回箭头打开的导航抽屉
    pub nav_drawer_open: bool,
    /// D9：搜索页左上「侧栏」按钮打开的左导航抽屉
    pub search_drawer_open: bool,
    /// D9：搜索页抽屉当前水平偏移（0 = 完全展开，-NAV_W = 完全收起；带缓动）
    pub search_drawer_x: f32,
    /// 1.0.34：合集胶囊文案（空 = 不显示）
    pub collection: &'a str,
    /// 1:1 复刻（2026-12-20）：图文作品播放页（Some = 图文模式）。
    pub image_post: Option<ImagePostUi<'a>>,
    /// D19：关注页三栏。
    pub follow_page: FollowPageUi<'a>,
    /// D19：直播间全宽沉浸页。
    pub live_room: LiveRoomUi<'a>,
    /// U06 私信聊天页状态。
    pub im: ImUi<'a>,
    /// 当前正在 IME 组字的输入框；无组字时为 None。
    pub ime_field: Option<InputFieldId>,
    /// 未上屏的 IME 组字串（内联显示在对应输入框已提交文本之后）。
    pub ime_comp: &'a str,
    /// 组字串内光标位置（UTF-16 码元下标）。
    pub ime_cursor: u32,
    /// caret 本帧是否点亮（输入/组字后强制常亮，空闲时闪烁）。
    pub caret_on: bool,
}

/// U06 私信聊天：会话列表 / 单聊·群聊页 / 群设置页所需的只读视图快照。
#[derive(Clone, Copy)]
pub struct ImUi<'a> {
    pub view: u8,
    pub tab: u8,
    pub cur: Option<&'a crate::feed::ChatEntry>,
    pub msgs: &'a [crate::feed::ImMsg],
    pub members: &'a [crate::feed::ImMember],
    pub loading: bool,
    pub loading_more: bool,
    pub has_more: bool,
    pub error: Option<&'a str>,
    pub scroll: f32,
    pub input: &'a str,
    pub input_focus: bool,
    pub sending: bool,
    pub search: &'a str,
    pub search_focus: bool,
    pub muted: bool,
    pub pinned: bool,
    pub setting_scroll: f32,
    pub emojis: &'a [crate::feed::ImEmoji],
    pub emoji_open: bool,
    pub emoji_loading: bool,
    pub emoji_error: Option<&'a str>,
    pub emoji_scroll: f32,
}

/// Live playback telemetry snapshot shown by the in-app performance monitor
/// (设置 → 性能监测). The shell refills it about four times per second; `tick`
/// lets `Ui::draw` notice new data without forcing a static-layer rebuild.
#[derive(Clone, Default)]
pub struct PerfHudUi {
    pub tick: u32,
    pub fps: f32,
    pub dec_fps: f32,
    pub hb_fps: f32,
    pub target_fps: f32,
    pub vq: usize,
    pub gap_p50: f32,
    pub gap_p95: f32,
    pub gap_max: f32,
    pub present_ms: f32,
    pub present_max_ms: f32,
    pub decode_ms: f32,
    pub decode_max_ms: f32,
    // P2-2: per-stage p50/p95 buckets (decode wait / optical flow / synthesis / present)
    pub stage_wait_p50: f32,
    pub stage_wait_p95: f32,
    pub stage_flow_p50: f32,
    pub stage_flow_p95: f32,
    pub stage_synth_p50: f32,
    pub stage_synth_p95: f32,
    pub stage_present_p50: f32,
    pub stage_present_p95: f32,
    pub av_ms: f32,
    pub underruns: u64,
    pub dropped_late: u64,
    pub dropped_skip: u64,
    pub errs: u64,
    pub res: String,
    pub speed: f32,
    pub paused: bool,
    pub pos_s: f64,
    pub dur_s: f64,
    pub intervals: Vec<f32>,
    // 1.0.16 实时插帧统计
    /// 插帧是否开启
    pub interp_on: bool,
    /// 插帧档位名（性能/均衡/画质）
    pub interp_quality: &'static str,
    /// 目标输出帧率
    pub interp_target_hz: f32,
    /// 本会话累计生成帧数
    pub interp_gen: u64,
    /// 最近一次双向光流耗时（毫秒）
    pub interp_flow_ms: f32,
    /// 1 秒窗口静止区位移误差 E_static（画面抖动指标）
    pub interp_e_static: f32,
    /// 1 秒窗口运动区重影率（%）
    pub interp_ghost_pct: f32,
    /// 1.0.64 用户拖动后的小窗左上角逻辑坐标；None=默认左上角位置
    pub pos: Option<(f32, f32)>,
    /// v1.0.91：窗口所在显示器实测刷新率（Hz，0 = 未知）
    pub display_hz: f32,
    /// v1.0.94：档位基准 Hz（= DWM 实测合成时钟；样本不足时回退最高屏标称值）
    pub pacing_base_hz: f32,
    /// v1.0.91：窗口所在显示器 GDI 设备名（如 `\\.\DISPLAY1`），空 = 未知
    pub display_dev: String,
    /// v1.0.91：swapchain 所见合成时钟实测值（Hz，0 = 尚未采到）
    pub clock_hz: f32,
}

/// 性能监测小窗尺寸与命中几何（绘制与 shell 拖动/关闭命中共用同一套坐标）。
pub const PERF_HUD_W: f32 = 320.0;
pub const PERF_HUD_HEAD_H: f32 = 28.0;
pub const PERF_HUD_FPS_H: f32 = 40.0;
pub const PERF_HUD_SPARK_H: f32 = 28.0;
pub const PERF_HUD_ROW_H: f32 = 19.0;
pub const PERF_HUD_ROWS: usize = 15;

pub fn perf_hud_height() -> f32 {
    PERF_HUD_HEAD_H + PERF_HUD_FPS_H + PERF_HUD_SPARK_H + PERF_HUD_ROWS as f32 * PERF_HUD_ROW_H + 10.0
}

/// 返回性能监测小窗矩形 `(x, y, w, h)`；传入用户位置时自动夹在当前舞台范围内。
pub fn perf_hud_rect(
    cw: f32,
    ch: f32,
    fullscreen: bool,
    immersive: bool,
    comments_open: bool,
    pick_active: bool,
    pos: Option<(f32, f32)>,
) -> (f32, f32, f32, f32) {
    let (sx, sy, sw, sh) = if immersive {
        stage_rect_imm(cw, ch, comments_open)
    } else {
        stage_rect(cw, ch, fullscreen, comments_open)
    };
    let w = PERF_HUD_W;
    let hh = perf_hud_height();
    let (mut x, mut y) = match pos {
        Some((px, py)) => (px, py),
        None => (
            sx + 12.0,
            sy + if pick_active && !fullscreen {
                14.0 + 38.0 * 2.0 + 4.0
            } else {
                12.0
            },
        ),
    };
    let min_x = sx + 4.0;
    let max_x = (sx + sw - w - 4.0).max(min_x);
    let min_y = sy + 4.0;
    let max_y = (sy + sh - hh - 4.0).max(min_y);
    x = x.clamp(min_x, max_x);
    y = y.clamp(min_y, max_y);
    (x, y, w, hh)
}

/// 小窗右上角关闭按钮 24×24 命中区域。
pub fn perf_hud_close_rect(rect: (f32, f32, f32, f32)) -> (f32, f32, f32, f32) {
    (rect.0 + rect.2 - 28.0, rect.1 + 4.0, 24.0, 24.0)
}

/// 1.0.65 全屏顶部退出按钮：鼠标进入顶部热区（逻辑像素）才显示。
pub const FULLSCREEN_EXIT_ZONE_H: f32 = 64.0;
pub const FULLSCREEN_EXIT_BTN_D: f32 = 44.0;
pub const FULLSCREEN_EXIT_BTN_TOP: f32 = 12.0;

/// 全屏顶部居中圆形 × 按钮矩形。
pub fn fullscreen_exit_button_rect(cw: f32) -> (f32, f32, f32, f32) {
    let d = FULLSCREEN_EXIT_BTN_D;
    ((cw - d) * 0.5, FULLSCREEN_EXIT_BTN_TOP, d, d)
}

/// 鼠标是否触碰全屏顶端热区。
pub fn fullscreen_exit_top_hover(mouse: Option<(f32, f32)>) -> bool {
    mouse.map(|(_, my)| my <= FULLSCREEN_EXIT_ZONE_H).unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiHit {
    None,
    Video,
    /// D17+：图文作品左右翻页圆钮（上一张 / 下一张，仅多图显示）。
    ImgPrev,
    ImgNext,
    Progress,
    PlayPause,
    Speed,
    Quality,
    QualityOpt(usize),
    MenuSwallow,
    VolumeIcon,
    VolumeSlider,
    /// 进度条下方控制条空白区：吞掉点击（不暂停、不切全屏、不显示手型）。
    ControlDead,
    Fullscreen,
    CommentIcon,
    CommentClose,
    CommentPanel,
    Nav(usize),
    Search,
    /// 搜索框右侧「搜索」按钮：有内容时直接提交搜索（不再只聚焦输入框）。
    SearchSubmit,
    SearchSug(usize),
    SearchClear,
    SearchSwallow,
    SearchHist(usize),
    SearchHistClear,
    SearchHot(usize),
    /// 1:1 复刻：历史胶囊右上角「×」删除单条 / 猜你想搜词条 / 换一换 / 联想面板「收起」
    SearchHistDel(usize),
    SearchGuess(usize),
    SearchGuessRefresh,
    SearchSugCollapse,
    SearchSort(u8),
    ReportReason(usize),
    ReportCancel,
    ReportSubmit,
    ReportClose,
    ReportSwallow,
    TopIcon(usize),
    WinMin,
    WinMax,
    WinClose,
    Like,
    Collect,
    Share,
    /// 点击作者头像：在右侧面板打开作者主页（TA的作品）
    AuthorHome,
    /// 点击头像下方红色 + / 已关注勾：关注 / 取消关注
    Follow,
    PanelClose,
    SidePanel,
    PanelLogin,
    DanmakuToggle,
    DanmakuInput,
    DanmakuSetting,
    DanmakuSend,
    DmSettingItem(usize),
    DmMenuSwallow,
    AutoNext,
    ClearScreen,
    /// 图文控制条「画中画」按钮（D17）：点击进入小窗模式。
    Pip,
    Smart,
    Retry,
    Skip,
    Replay,
    LoginBtn,
    LoginClose,
    LogoutBtn,
    LoginSwallow,
    LoginMask,
    LoginRefresh,
    PickTab(usize),
    HelpOverlay,
    HelpReset,
    HelpSave,
    HelpSwallow,
    PanelRow(usize),
    // ---- U06 私信聊天交互 ----
    ImBack,
    ImTab(u8),
    ImPopout,
    ImMore,
    ImSearch,
    ImPlus,
    ImInput,
    ImSend,
    ImAttach,
    ImEmoji,
    ImEmojiCell(usize),
    ImEmojiPanel,
    ImRetry,
    ImRow(usize),
    ImVideo(usize),
    ImMemberInvite,
    ImShareGroup,
    ImMembersMore,
    ImMuteToggle,
    ImPinToggle,
    ImReport,
    ImLeave,
    // M8
    More,
    RailPrev,
    RailNext,
    CtxItem(usize),
    CtxSwallow,
    CtxDismiss,
    ShareClose,
    ShareCopyLink,
    ShareCopyToken,
    ShareSwallow,
    ShareDismiss,
    MineTab(usize),
    MineRow(usize),
    MineClose,
    MineSwallow,
    // P0：官方个人主页交互
    MineSubtab(u8),
    MineSortToggle,
    MineSortOpt(u8),
    MineViewToggle,
    MineBatchToggle,
    MineBatchAll,
    MineBatchRemove,
    MineBatchDone,
    MineSearch,
    MineSearchClear,
    MineSaveLogin,
    Settings,
    SettingsItem(usize),
    SettingsSwallow,
    /// 1.0.21：设置下拉框的选项点击（anchor_item, option_idx）
    SettingsDropdown(u8, u8),
    /// 下拉框空白区（吞掉点击，避免穿透）
    SettingsDropdownSwallow,
    // ---- 1.0.61 设置中心（960×700 模态弹窗） ----
    SettingsClose,
    SettingsTab(u8),
    SettingsToggle(u8),
    SettingsDropdownOpen(u8),
    SettingsDropdownPick(u8, u8),
    SettingsButton(u8),
    SettingsRow(u8),
    SettingsModalSwallow,
    SettingsMask,
    SettingsConfirmOk,
    SettingsConfirmCancel,
    SettingsConfirmSwallow,
    /// 设置 → 更新：「查看本版更新」/ 通知点击弹出的更新内容面板
    SettingsNotesClose,
    SettingsNotesSwallow,
    SettingsNotesMask,
    HelpIcon,
    FollowLiveRow(usize),
    FollowLiveSwallow,
    /// D19：关注页三栏
    FollowColLive(usize),
    FollowUserRow(usize),
    FollowSearch,
    FollowSort,
    FollowCard(usize),
    FollowBack,
    FollowSwallow,
    // P0：站内关注播放流
    FollowVideo,
    FollowProgress,
    FollowCtrl(u8),
    FollowRail(u8),
    /// P1-2：直播预览精简控制条 0 暂停 / 1 刷新 / 2 连播 / 3 音量 / 4 更多
    FollowLiveCtrl(u8),
    /// D19：直播间全宽沉浸页
    LiveBack,
    LiveMore,
    LivePanelToggle,
    LivePanelTab(usize),
    /// 直播间侧栏底部：屏蔽「昵称 来了」进场消息开关
    LiveHideEnter,
    LiveInput,
    LiveSend,
    LiveUp,
    LiveDown,
    LiveShareCopy,
    LiveShareToken,
    LiveShareClose,
    /// v1.0.85 U07a：直播间点赞按钮；U07b：直播间关注按钮
    LiveLike,
    LiveFollow,
    /// 直播间改版：左下刷新 / 左上「加会员」/ 右下礼物特效开关 / 网页全屏
    LiveRefresh,
    LiveMember,
    LiveGiftFx,
    LiveWebFull,
    /// v1.0.72 U07d：直播间清晰度胶囊 / 下拉选项
    LiveQuality,
    LiveQualityPick(usize),
    /// 直播间右下控制行：评论区字号胶囊（标准 / 更大）
    LiveFontSize,
    LiveSwallow,
    BrowseBack,
    BrowseCard(usize),
    BrowseTab(u8),
    BrowseCols(bool),
    BrowseFilter,
    BrowseChip(usize),
    BrowseRelated(usize),
    BrowseSwallow,
    /// 直播广场：顶部频道 tab / 「更多直播」子标签 / 卡片（0..4=精选大卡+3小卡，4+=网格）/ 「我的关注」头像
    LiveChan(usize),
    LiveSub(usize),
    LiveCard(usize),
    LivePlazaFollow(usize),
    LivePlazaSwallow,
    /// v1.0.72 U08：搜索「用户」页签第 i 行（进入该用户主页）
    SearchUser(usize),
    /// v1.0.72 U09：合集面板第 i 集
    MixRow(usize),
    /// 1.0.34：官方沉浸布局左上返回箭头
    BackArrow,
    DrawerDismiss,
    DrawerSwallow,
    /// D9：搜索页左上第二个按钮（侧栏/弹出）
    SearchSidebar,
    Collection,
}

// ------------------------------------------------------------------ layout geometry

pub fn stage_rect(cw: f32, ch: f32, fullscreen: bool, comments_open: bool) -> (f32, f32, f32, f32) {
    let ct = if comments_open { comment_t().clamp(0.0, 1.0) } else { 0.0 };
    let cw_eff = comment_width_for(cw) * ct;
    if fullscreen {
        let w = (cw - cw_eff).max(1.0);
        (0.0, 0.0, w, ch.max(1.0))
    } else {
        // Legacy (搜索完成页/精选页/我的页) stage: right of the left nav, below the top bar.
        let gutter = STAGE_RIGHT_GUTTER * (1.0 - ct);
        let w = (cw - NAV_W - cw_eff - gutter).max(1.0);
        let h = (ch - TOP_H - BOTTOM_MARGIN).max(1.0);
        (NAV_W, TOP_H, w, h)
    }
}

/// 1.0.34: 官方沉浸式推荐/详情页舞台——整窗宽 × 整窗高；底部 48px 控制条独立在视频之外，
/// 视频按 (ch - CTRL_H) 等比适配，字幕不再被控制条遮挡或裁切。
pub fn stage_rect_imm(cw: f32, ch: f32, comments_open: bool) -> (f32, f32, f32, f32) {
    let ct = if comments_open { comment_t().clamp(0.0, 1.0) } else { 0.0 };
    let cw_eff = comment_width_for(cw) * ct;
    let w = (cw - cw_eff).max(1.0);
    (0.0, 0.0, w, ch.max(1.0))
}

/// Current stage geometry for either real fullscreen, immersive secondary page, or legacy main UI.
pub fn stage_rect_layout(cw: f32, ch: f32, fullscreen: bool, comments_open: bool) -> (f32, f32, f32, f32) {
    if fullscreen {
        stage_rect(cw, ch, true, comments_open)
    } else if immersive_layout_ctx() {
        stage_rect_imm(cw, ch, comments_open)
    } else {
        stage_rect(cw, ch, false, comments_open)
    }
}

pub fn comment_panel_rect(cw: f32, ch: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    // Legacy main/browse layout keeps the panel between top bar and bottom margin; fullscreen and
    // the immersive secondary page use the full window height.
    let w = comment_width_for(cw);
    let (y, bottom) = if fullscreen || immersive_layout_ctx() { (0.0, 0.0) } else { (TOP_H, BOTTOM_MARGIN) };
    (cw - w * comment_t(), y, w, (ch - y - bottom).max(1.0))
}

/// 1.0.34: 沉浸播放页左上返回箭头（点击打开/收起导航抽屉）。
pub fn back_arrow_rect() -> (f32, f32, f32, f32) {
    (42.0, 42.0, 40.0, 38.0)
}

/// 沉浸式详情页顶栏左上交互控件（返回箭头 + 搜索胶囊）命中判定，含 6px 外扩（逻辑坐标）。
/// 供 render.rs 的 WM_NCHITTEST 排除标题栏拖动区：这两个控件位于 y=42..80，上半部在
/// TOP_H 内，若返回 HTCAPTION 真实鼠标点击会被系统当成拖窗而吞掉。
pub fn immersive_topbar_client_at(lx: f32, ly: f32, cw: f32) -> bool {
    if !immersive_layout_ctx() {
        return false;
    }
    let pad = 6.0;
    let hit = |r: (f32, f32, f32, f32)| {
        lx >= r.0 - pad && lx <= r.0 + r.2 + pad && ly >= r.1 - pad && ly <= r.1 + r.3 + pad
    };
    hit(back_arrow_rect()) || hit(search_rect(cw, true))
}

pub fn drawer_rect(_cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    (0.0, 0.0, 196.0, ch.max(1.0))
}

pub fn drawer_item_rect(i: usize) -> (f32, f32, f32, f32) {
    let r = nav_rank(i).unwrap_or(0.0);
    let y = 24.0 + r * 52.0 + if i == 6 { 14.0 } else { 0.0 };
    (14.0, y, 168.0, 44.0)
}

/// 1.0.34: 左下合集胶囊（与绘制共用）。
pub fn collection_pill_rect(cw: f32, ch: f32, full: bool, text: &str) -> (f32, f32, f32, f32) {
    let (sx, sy, _sw, sh) = if full { stage_rect(cw, ch, true, false) } else { stage_rect_layout(cw, ch, false, false) };
    let bar_top = sy + sh - CTRL_H;
    let cap_bottom = bar_top - 42.0;
    let w = (est_text_w(text, 13.0) + 54.0).clamp(160.0, 420.0);
    (sx + 20.0, cap_bottom - 34.0, w, 34.0)
}

/// 1.0.34: 顶栏右侧「消息」胶囊 + 账户槽位（位于窗口按钮左侧）。
/// D17：评论抽屉展开时舞台右缘左移，消息/账户胶囊跟随停留在舞台右上角（官方图文页实测）。
pub fn immersive_msg_rect_ex(cw: f32, comments_open: bool) -> (f32, f32, f32, f32) {
    let right = if comments_open {
        let ct = comment_t().clamp(0.0, 1.0);
        cw - comment_width_for(cw) * ct - 12.0
    } else {
        cw - WIN_BTN_COUNT as f32 * WIN_BTN_W - 10.0
    };
    (right - 76.0, 42.0, 76.0, 36.0)
}
pub fn immersive_account_rect_ex(cw: f32, logged_in: bool, comments_open: bool) -> (f32, f32, f32, f32) {
    let m = immersive_msg_rect_ex(cw, comments_open);
    if logged_in {
        (m.0 - 8.0 - 36.0, 42.0, 36.0, 36.0)
    } else {
        (m.0 - 8.0 - 72.0, 42.0, 72.0, 36.0)
    }
}

/// 沉浸顶栏「账户 + 消息」组合命中判定（纯函数）。
/// 个人/TA作品页打开的二级播放传入 `hide = true` 时返回 `None`，使这两块区域既不命中账户也不命中消息，
/// 点击/悬停/手型光标自然穿透到下层舞台；返回箭头与搜索框位置与之不相交，不受影响。
pub fn immersive_top_account_msg_hit(
    cw: f32,
    mx: f32,
    my: f32,
    comments_open: bool,
    logged_in: bool,
    hide: bool,
) -> Option<UiHit> {
    if hide {
        return None;
    }
    let (ax, ay, aw, ah) = immersive_account_rect_ex(cw, logged_in, comments_open);
    if mx >= ax && mx <= ax + aw && my >= ay && my <= ay + ah {
        return Some(UiHit::LoginBtn);
    }
    let (mx0, my0, mw, mh) = immersive_msg_rect_ex(cw, comments_open);
    if mx >= mx0 && mx <= mx0 + mw && my >= my0 && my <= my0 + mh {
        return Some(UiHit::TopIcon(1));
    }
    None
}

pub fn comment_close_rect(cw: f32, ch: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    let (px, py, pw, _) = comment_panel_rect(cw, ch, fullscreen);
    (px + pw - 14.0 - 32.0, py + 10.0, 32.0, 32.0)
}

/// 评论面板左边缘左右拉伸热区（面板完全展开时生效，沿整条左缘 10px 宽）。
pub fn comment_resize_hit_rect(cw: f32, ch: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    let (px, py, _, ph) = comment_panel_rect(cw, ch, fullscreen);
    (px - 5.0, py, 10.0, ph)
}

pub fn comment_resize_hit(cw: f32, ch: f32, fullscreen: bool, mx: f32, my: f32) -> bool {
    if comment_t() < 0.85 {
        return false;
    }
    let r = comment_resize_hit_rect(cw, ch, fullscreen);
    mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3
}

// The AI 抖音 entry is intentionally not reproduced (out of scope for this rebuild), so the
// nav keeps its 7 logical slots but hides slot 2; see `nav_rank`.
pub const NAV_ITEMS: [&str; 7] = ["精选", "推荐", "", "关注", "朋友", "我的", "直播"];

/// Visible row rank of a nav slot (slot 2 = AI 抖音 is not shown), `None` = hidden.
fn nav_rank(i: usize) -> Option<f32> {
    match i {
        0 => Some(0.0),
        1 => Some(1.0),
        3 => Some(2.0),
        4 => Some(3.0),
        5 => Some(4.0),
        6 => Some(5.0),
        _ => None,
    }
}

pub fn nav_item_rect(i: usize) -> (f32, f32, f32, f32) {
    let r = nav_rank(i).unwrap_or(0.0);
    let y = TOP_H + 12.0 + r * 48.0 + if r >= 2.0 { 8.0 } else { 0.0 } + if i == 6 { 20.0 } else { 0.0 };
    (16.0, y, 128.0, 40.0)
}

/// 左侧导航当前所处的布局形态。**唯一判据**：左导航绘制、命中测试、悬停高亮、「关注」悬停
/// 弹出的「关注直播」浮层全部以此为准，避免页面根本没有渲染导航栏时左边缘仍能 hover/点击导航项。
/// - `Hidden`：当前页面没有可见左导航（全屏/小窗、搜索页抽屉关闭、沉浸详情页抽屉关闭…）；
/// - `Main { ox }`：常规左导航（`nav_item_rect` 几何；`ox` 为 D9 搜索页抽屉滑入时的水平偏移）；
/// - `Drawer`：沉浸详情页点左上返回箭头打开的导航抽屉（`drawer_item_rect` 几何）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NavLayout {
    Hidden,
    Main { ox: f32 },
    Drawer,
}

/// 由各页面状态推导左导航布局（绘制条件：`!full && !sp && (!immersive || nav_drawer_open)`）。
pub fn nav_layout(fullscreen: bool, browse_search: bool, immersive: bool, nav_drawer_open: bool, search_drawer_open: bool, search_drawer_x: f32) -> NavLayout {
    if fullscreen {
        return NavLayout::Hidden;
    }
    if browse_search {
        return if search_drawer_open { NavLayout::Main { ox: search_drawer_x } } else { NavLayout::Hidden };
    }
    if immersive {
        return if nav_drawer_open { NavLayout::Drawer } else { NavLayout::Hidden };
    }
    NavLayout::Main { ox: 0.0 }
}

/// 导航项在给定布局下的命中矩形；`Hidden` 或 AI 抖音入口（i == 2，不做）返回 None。
pub fn nav_item_rect_in(layout: NavLayout, i: usize) -> Option<(f32, f32, f32, f32)> {
    if i == 2 || nav_rank(i).is_none() {
        return None;
    }
    match layout {
        NavLayout::Hidden => None,
        NavLayout::Main { ox } => {
            let r = nav_item_rect(i);
            Some((r.0 + ox, r.1, r.2, r.3))
        }
        NavLayout::Drawer => Some(drawer_item_rect(i)),
    }
}

/// Official nav dividers: one below 推荐 and one between 我的 and 直播.
pub fn nav_divider_ys() -> [f32; 2] {
    [TOP_H + 12.0 + 48.0 + 40.0 + 2.0, TOP_H + 12.0 + 4.0 * 48.0 + 8.0 + 40.0 + 14.0]
}

/// Bottom-left small settings/help icons below the navigation list.
pub fn settings_icon_rect(ch: f32) -> (f32, f32, f32, f32) {
    (28.0, ch - 42.0, 28.0, 28.0)
}
pub fn help_icon_rect(ch: f32) -> (f32, f32, f32, f32) {
    (68.0, ch - 42.0, 28.0, 28.0)
}

/// Official 键盘快捷键 modal geometry (shared by hit-test and draw).
pub fn help_modal_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let pw = 620.0f32.min(cw - 32.0);
    let ph = 660.0f32.min(ch - 20.0);
    ((cw - pw) * 0.5, (ch - ph) * 0.5, pw, ph)
}
pub fn help_reset_btn_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (px, py, _pw, ph) = help_modal_rect(cw, ch);
    (px + 22.0, py + ph - 44.0, 96.0, 30.0)
}
pub fn help_save_btn_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (px, py, pw, ph) = help_modal_rect(cw, ch);
    (px + pw - 118.0, py + ph - 44.0, 96.0, 30.0)
}

/// 1.0.16: 设置菜单新增「实时插帧」与「插帧档位」两项。
/// 1.0.18: 重排为三组（播放与画质 / 窗口与启动 / 帮助与关于），索引语义保持不变。
pub const SETTINGS_MENU_ITEMS: [&str; 9] = [
    "性能监测",
    "实时插帧",
    "插帧目标",
    "插帧档位",
    "关闭时最小化到托盘",
    "记住窗口位置与大小",
    "开机自启",
    "键盘快捷键",
    "关于 Rustreel",
];
pub const SETTINGS_MENU_W: f32 = 304.0;
const SETTINGS_HEAD_H: f32 = 40.0;
const SETTINGS_GROUP_H: f32 = 26.0;
const SETTINGS_PAD_B: f32 = 8.0;

fn settings_item_heights() -> [f32; 9] {
    // 1=实时插帧带双行副标题(54)，2=插帧目标带双行副标题(54)，3=插帧档位(44)
    [42.0, 54.0, 54.0, 44.0, 42.0, 42.0, 42.0, 44.0, 44.0]
}


/// 每个条目的顶部偏移（相对面板顶），分组标题与条目之间已计入间距。
fn settings_item_offsets() -> [f32; 9] {
    let hs = settings_item_heights();
    let mut out = [0.0f32; 9];
    let mut y = SETTINGS_HEAD_H + SETTINGS_GROUP_H;
    // 1.0.21：必须遍历全部 9 项。之前写死 0..8 只算 8 项，
    // 第 9 项 offset 恒为 0 -> settings_total_h 算出 52px（正确应 482px）,
    // 面板被压成一条并贴到窗口底部，表现为"设置面板完全不显示"。
    for i in 0..SETTINGS_MENU_ITEMS.len() {
        // 分组起始项：4（窗口与启动）/ 7（帮助与关于）
        if i == 4 || i == 7 {
            y += SETTINGS_GROUP_H;
        }
        out[i] = y;
        y += hs[i];
    }
    out
}

fn settings_total_h() -> f32 {
    let off = settings_item_offsets();
    let hs = settings_item_heights();
    // 1.0.21：9 项，最后一项下标 8（之前写死 7 会少算一项高度，导致面板超出窗口底部）
    let last = SETTINGS_MENU_ITEMS.len() - 1;
    off[last] + hs[last] + SETTINGS_PAD_B
}


pub fn settings_menu_rect(ch: f32) -> (f32, f32, f32, f32) {
    let (gx, gy, _, _) = settings_icon_rect(ch);
    let h = settings_total_h();
    // 1.0.21：面板优先向上展开（锚定设置图标）；窗口太矮时夹在窗口内，
    // 保证底部不被裁切（之前只做 max(TOP_H+4)，矮窗口会把底部切掉）。
    let want = gy - h - 6.0;
    let max_y = (ch - h - 8.0).max(TOP_H + 4.0);
    let y = want.clamp(TOP_H + 4.0, max_y);
    (gx - 4.0, y, SETTINGS_MENU_W, h)
}

/// 1.0.21：设置项的下拉框几何（紧凑：宽按最长选项自适应，高度按项数）。
///
/// `count` = 选项个数；`anchor_item` = 锚定的设置项下标（2=插帧目标 3=插帧档位）。
/// 下拉框右对齐锚定项右侧、垂直居中，且不超出设置面板左右边界与窗口底部。
pub fn settings_dropdown_rect(
    ch: f32,
    anchor_item: usize,
    count: usize,
    w_hint: f32,
) -> (f32, f32, f32, f32) {
    let r = settings_item_rect(ch, anchor_item);
    // 紧凑宽度：容纳 4 个中文字符 + 内边距 + 勾选点（约 96 足够，不铺满面板 304）
    let w = w_hint.clamp(88.0, 120.0);
    let item_h = 30.0f32;
    let h = 8.0 + count as f32 * item_h + 8.0;
    let (px, _, pw, _) = settings_menu_rect(ch);
    let x = (r.0 + r.2 - w).clamp(px + 8.0, (px + pw - w - 8.0).max(px + 8.0));
    // 优先向下展开；下方空间不足则向上；两者都不够时夹在窗口内（不裁切）
    // 1.0.21：优先在锚定项**右侧**展开（像原生 select 那样不遮挡选项本身），
    // 空间不足再退回下方/上方。
    let (px, _, pw, _) = settings_menu_rect(ch);
    let right_x = r.0 + r.2 + 6.0;
    if right_x + w <= px + pw + 120.0 && right_x + w <= 1200.0 {
        let y = (r.1 + r.3 * 0.5 - h * 0.5).clamp(TOP_H + 4.0, (ch - h - 8.0).max(TOP_H + 4.0));
        return (right_x, y, w, h);
    }
    let below = r.1 + r.3 + 4.0;
    let above = r.1 - h - 4.0;
    let y = if below + h <= ch - 8.0 {
        below
    } else if above >= TOP_H + 4.0 {
        above
    } else {
        (ch - h - 8.0).max(TOP_H + 4.0)
    };
    (x, y, w, h)
}

/// 下拉框内第 `idx` 个选项的矩形。
pub fn settings_dropdown_option_rect(
    ch: f32,
    anchor_item: usize,
    count: usize,
    w_hint: f32,
    idx: usize,
) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = settings_dropdown_rect(ch, anchor_item, count, w_hint);
    (x + 4.0, y + 8.0 + idx as f32 * 30.0, w - 8.0, 30.0)
}

pub fn settings_item_rect(ch: f32, i: usize) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = settings_menu_rect(ch);
    let off = settings_item_offsets();
    let hs = settings_item_heights();
    (x + 8.0, y + off[i.min(8)] + 2.0, w - 16.0, (hs[i.min(8)] - 4.0).max(20.0))
}

// ===================== 1.0.61 设置中心（960×700 模态弹窗） =====================
pub const SETTINGS_W: f32 = 960.0;
pub const SETTINGS_H: f32 = 700.0;
pub const SETTINGS_SIDE_W: f32 = 212.0;

pub const SETTINGS_TAB_COUNT: usize = 6;
pub const SETTINGS_TAB_MAX: u8 = 5;
pub const SETTINGS_TAB_NAMES: [&str; 6] = ["基本设置", "播放与画质", "存储与缓存", "快捷键", "关于 Rustreel", "更新"];
pub const SETTINGS_TAB_SUBS: [&str; 6] = [
    "窗口行为与本地记录",
    "补帧与性能显示 · 改动即时生效并写入 prefs.json",
    "管理 Rustreel 在本机产生的缓存、使用记录与下载文件",
    "F1 可从任意界面直达本页；快捷键一览与默认方案",
    "版本信息",
    "更新通道、下载线路与版本更新",
];

/// 设置中心下拉框 id（独立于旧版 2/3 编号）。
pub const ST_DD_TARGET: u8 = 1;
pub const ST_DD_QUALITY: u8 = 2;
pub const ST_DD_CAP: u8 = 3;
pub const ST_DD_CAS: u8 = 4;
pub const ST_DD_DEBAND: u8 = 5;
pub const ST_DD_DOWNLOAD: u8 = 6;
pub const ST_DD_CHANNEL: u8 = 7;
pub const ST_DD_ROUTE: u8 = 8;
pub const ST_DD_PROXY: u8 = 9;

/// 开关 id。
pub const ST_TOGGLE_TRAY: u8 = 0;
pub const ST_TOGGLE_REMEMBER: u8 = 1;
pub const ST_TOGGLE_AUTOSTART: u8 = 2;
pub const ST_TOGGLE_INTERP: u8 = 3;
pub const ST_TOGGLE_PERF: u8 = 4;
pub const ST_TOGGLE_AUTOCLEAN: u8 = 5;
pub const ST_TOGGLE_OCCLUSION: u8 = 6;
pub const ST_TOGGLE_REMEMBER_SETTINGS: u8 = 7;
pub const ST_TOGGLE_AUTOCHECK: u8 = 8;
pub const ST_TOGGLE_UPDATE_NOTIFY: u8 = 9;
pub const ST_TOGGLE_WHATS_NEW: u8 = 10;
/// FSR 超分开关（设置 → 播放与画质 → 画质增强）
pub const ST_TOGGLE_FSR: u8 = 11;
/// 音量均衡开关（设置 → 播放与画质 → 声音）
pub const ST_TOGGLE_VOL_NORM: u8 = 12;

/// 按钮 id。
pub const ST_BTN_CLEAR_ALL: u8 = 1;
pub const ST_BTN_CLEAR_ITEM_BASE: u8 = 10; // 10 + item idx (0..7)
pub const ST_BTN_OPEN_CACHE_DIR: u8 = 20;
pub const ST_BTN_CLEAR_HISTORY: u8 = 21;
pub const ST_BTN_CLEAR_REPORTS: u8 = 22;
pub const ST_BTN_OPEN_DOWNLOADS: u8 = 23;
pub const ST_BTN_KEY_CAT_BASE: u8 = 30; // 30 + cat (0..3)
pub const ST_BTN_KEYS_RESET: u8 = 34;
pub const ST_BTN_COPY_VERSION: u8 = 36;
pub const ST_BTN_OPEN_STATE_DIR: u8 = 37;
/// v1.0.89：字体大小分段按钮 id 基址：48 + cat*3 + level（cat: 0=界面 1=评论 2=导航栏 3=弹幕 4=视频详情；level: 0=小 1=大 2=更大）
pub const ST_BTN_FONT_BASE: u8 = 48;
/// 设置「字体大小」分组标题栏折叠/展开按钮 id
pub const ST_BTN_FONT_TOGGLE: u8 = 63;
/// 评论区头像大小三档分段按钮基址（64..=66）
pub const ST_BTN_CAVATAR_BASE: u8 = 64;
/// 右侧操作栏大小三档分段按钮基址（67..=69）
pub const ST_BTN_RAIL_SIZE_BASE: u8 = 67;
/// 设置 → 更新：状态卡主按钮（检查更新 / 下载更新 / 安装更新）
pub const ST_BTN_UPDATE_CHECK: u8 = 70;
/// 设置 → 更新：「查看本版更新」按钮
pub const ST_BTN_WHATS_NEW: u8 = 71;
/// 设置 → 关于：「诊断日志」按钮（在桌面生成脱敏诊断日志并复制到剪贴板）
pub const ST_BTN_DIAGNOSTIC: u8 = 72;
/// 字体大小五类设置行（标题 / 副标题）
pub const ST_FONT_ROWS: [(&str, &str); 5] = [
    ("界面文字", "设置、面板与通用界面文字"),
    ("评论文字", "评论、回复与评论输入框"),
    ("导航栏文字", "顶部与左侧导航栏"),
    ("弹幕文字", "视频画面弹幕"),
    ("视频详情文字", "视频左下角作者、文案、话题与声明"),
];

/// 整行可点的行 id。
pub const ST_ROW_STORAGE: u8 = 1; // 基本设置 → 存储与缓存
pub const ST_ROW_KEYS: u8 = 2; // 关于 → 快捷键
pub const ST_ROW_VOL_NORM: u8 = 3; // 播放与画质 → 声音 → 音量均衡（整行可点切换 + 悬停 Tooltip）

pub const ST_BASIC_ROWS: [(&str, &str); 3] = [
    ("关闭时最小化到托盘", "点击窗口关闭按钮时最小化到系统托盘，不退出进程"),
    ("记住窗口位置与大小", "下次启动时恢复上次关闭时的窗口布局"),
    ("开机自启", "登录 Windows 后自动启动 Rustreel"),
];

pub const ST_REMEMBER_SETTINGS_ROW: (&str, &str) = (
    "记住这些设置",
    "记住音量、倍速、清晰度、连播/重播、清屏、弹幕与性能监测小窗位置，下次启动自动恢复",
);

pub const ST_PLAY_ROWS: [(&str, &str); 3] = [
    ("实时插帧", "实时补帧 · 一帧前瞻 · 音画同步"),
    ("插帧目标", "按显示器刷新率选择；非整数倍时给出抖动提示"),
    ("插帧档位", "画质档耗时最高，核显或老显卡建议「性能」"),
];
pub const ST_FSR_ROW: (&str, &str) = (
    "FSR 超分",
    "窗口大于片源时用 FSR1 EASU 放大替代 bicubic（默认开）；下采样仍走 bicubic",
);
pub const ST_CAS_ROW: (&str, &str) = (
    "CAS 锐化",
    "AMD FidelityFX 对比度自适应锐化，默认低档；关闭/低/中/高即时生效",
);
pub const ST_DEBAND_ROW: (&str, &str) = (
    "去色带",
    "暗部/天空渐变去色阶断层（f3kdb 系），默认低档；关闭/低/中即时生效",
);
/// 音量均衡（设置 → 播放与画质 → 声音）：默认开，悬停整行弹出 Tooltip 说明。
pub const ST_VOLNORM_ROW: (&str, &str) = (
    "音量均衡",
    "自动均衡不同视频的响度，刷视频时不再忽大忽小",
);
pub const ST_VOLNORM_TIP_TITLE: &str = "什么是音量均衡？";
pub const ST_VOLNORM_TIP_BODY: &str = "自动均衡不同视频的播放响度：偏响的视频会适当压低、偏轻的会适当提升，刷视频时不用反复调音量。只影响当前播放的声音，不会改变系统音量或音量滑块。";
pub const ST_OCCL_ROW: (&str, &str) = (
    "遮挡平滑",
    "显式遮挡 mask + 加权平滑混合；关闭回退旧版硬回退逻辑",
);
pub const ST_DOWNLOAD_ROW: (&str, &str) = (
    "下载画质",
    "右键「下载视频」使用的档位：默认跟随当前播放，也可固定为最高/最低画质",
);

/// 单项清理确认弹窗里的影响说明（顺序与 cache::ITEM_IDS 一致）。
pub const ST_ITEM_IMPACT: [&str; 7] = [
    "清理后再次浏览时，封面与头像会按需重新缓存。",
    "仅清理网页资源与着色器缓存，不会退出登录。",
    "下次冷启动首屏需等待网络加载。",
    "清理后已刷过的作品可能再次推荐。",
    "首次播放时会重新测量补帧耗时。",
    "仅清理尚未使用的临时恢复文件。",
    "清理历史运行日志，不影响正在运行的进程。",
];

/// 快捷键一览（三分类：互动类 / 功能类 / 播放类），与旧 F1 弹窗内容一致。
pub const ST_KEYS: [&[(&str, &str)]; 3] = [
    &[
        ("赞/取消赞", "Z"),
        ("收藏/取消收藏", "C"),
        ("关注/取消关注", "G"),
        ("进入作者主页", "F"),
        ("评论", "X"),
        ("复制分享口令", "V"),
        ("推荐给朋友", "P"),
        ("不感兴趣", "R"),
    ],
    &[("相关推荐", "N"), ("多窗口", "Q"), ("关闭窗口", "Shift+Q")],
    &[
        ("开始/关闭弹幕", "B"),
        ("清屏", "J"),
        ("自动连播", "K"),
        ("网页内全屏", "Y"),
        ("全屏", "H"),
        ("稍后再看", "L"),
        ("小窗模式", "U"),
        ("音量调整", "Shift +/-"),
        ("上下翻页", "↑ ↓"),
        ("快进快退（长按 → 2 倍速）", "← →"),
        ("暂停", "空格"),
    ],
];
pub const ST_KEY_CATS: [&str; 3] = ["互动类", "功能类", "播放类"];

#[derive(Clone, Copy)]
pub struct SettingsConfirmUi<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub ok_label: &'a str,
}

/// 设置 → 更新页数据（全部为展示用快照；实际状态由 Shell 的更新状态机维护）。
#[derive(Clone, Copy, Default)]
pub struct SettingsUpdateUi<'a> {
    /// 0=未检查 1=检查中 2=已是最新 3=发现新版本(待下载/下载失败) 4=下载中 5=已下载可安装 6=检查失败
    pub status: u8,
    pub auto_check: bool,
    pub notify: bool,
    pub show_whats_new: bool,
    /// 0=稳定版 1=测试版
    pub channel: u8,
    /// 0=自动 1=GitHub 2=官方镜像 3=加速代理
    pub route: u8,
    /// 加速代理下标（ACCEL_PROXIES）
    pub proxy: u8,
    /// 上次检查时刻（Unix 秒，0=从未检查；绘制时转本地 MM-DD HH:MM）
    pub last_check_ts: u64,
    pub source_text: &'a str,
    /// 发现的新版本号（status 3/4/5 时显示）
    pub new_version: &'a str,
    pub progress: u8,
    pub speed_text: &'a str,
    pub error_text: &'a str,
    /// 「查看本版更新」/ 通知点击弹出的更新内容面板
    pub notes_open: bool,
    pub notes_title: &'a str,
    pub notes_body: &'a str,
    pub notes_loading: bool,
    /// 更新内容面板内部滚动偏移（px）
    pub notes_scroll: f32,
}

/// 更新内容面板正文区域（用于滚轮最大滚动量计算）。
pub fn settings_update_notes_text_h(content: &str, w: f32) -> f32 {
    // 粗略估算：每行约 (w / 12.8) 个半宽字符 ≈ 每字符 0.55 行宽（中文）；足够做滚动上限。
    let mut lines = 0.0f32;
    for raw in content.lines() {
        let per_line = (w / 12.8).max(8.0);
        // 中文按 1 个宽度、ASCII 按 0.55 个宽度估算
        let width_units: f32 = raw
            .chars()
            .map(|c| if c.is_ascii() { 0.55 } else { 1.0 })
            .sum();
        lines += (width_units / per_line).ceil().max(1.0);
    }
    lines * 19.2
}

/// 更新内容面板几何（「查看本版更新」与更新后自动展示共用）。
pub fn settings_update_notes_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let w = 560.0f32.min((cw - 40.0).max(320.0));
    let h = 500.0f32.min((ch - 40.0).max(260.0));
    ((cw - w) * 0.5, (ch - h) * 0.5, w, h)
}

#[derive(Clone, Debug, Default)]
pub struct SettingsCacheRowUi {
    pub name: &'static str,
    pub desc: String,
    pub bytes: u64,
    pub clearable_bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub struct SettingsCacheUi {
    pub rows: Vec<SettingsCacheRowUi>,
    pub total_clearable: u64,
    pub session_bytes: u64,
    pub search_history_count: usize,
    pub reports_count: usize,
    pub downloads_count: usize,
    pub downloads_bytes: u64,
    pub cache_dir: String,
    pub downloads_dir: String,
}

pub fn settings_cache_ui_from(paths: &crate::cache::CachePaths, snap: &crate::cache::Snapshot) -> SettingsCacheUi {
    SettingsCacheUi {
        rows: snap
            .items
            .iter()
            .map(|it| SettingsCacheRowUi {
                name: it.name,
                desc: it.desc.clone(),
                bytes: it.bytes,
                clearable_bytes: it.clearable_bytes,
            })
            .collect(),
        total_clearable: snap.total_clearable,
        session_bytes: snap.web_session_bytes,
        search_history_count: snap.search_history_count,
        reports_count: snap.reports_count,
        downloads_count: snap.downloads_count,
        downloads_bytes: snap.downloads_bytes,
        cache_dir: paths.state_dir.display().to_string(),
        downloads_dir: paths.downloads_dir.display().to_string(),
    }
}

#[derive(Clone, Copy)]
pub struct SettingsUi<'a> {
    pub tab: u8,
    pub scroll: f32,
    pub dropdown: u8,
    pub auto_clean: bool,
    pub cap_choice: u8,
    pub last_clean_text: &'a str,
    pub cache: &'a SettingsCacheUi,
    pub confirm: Option<SettingsConfirmUi<'a>>,
    pub keys_tab: u8,
    pub tray_close: bool,
    pub remember_window: bool,
    pub remember_settings: bool,
    pub autostart: bool,
    pub interp_on: bool,
    pub interp_quality: u8,
    /// v1.0.68 方案C：当前运行档（可能因性能保护低于请求档 interp_quality），用于降档标注。
    pub interp_runtime_quality: u8,
    pub interp_occlusion: bool,
    pub perf_hud: bool,
    pub target_choice: u8,
    pub cas_level: u8,
    pub deband: u8,
    /// FSR1 EASU 超分开关（默认开；仅放大场景生效）
    pub fsr_easu: bool,
    /// 音量均衡开关（默认开；自动均衡不同视频/直播的播放响度）
    pub volume_normalize: bool,
    /// 下载画质模式：0=跟随当前播放 1=最高画质 2=最低画质
    pub download_quality: u8,
    pub target_opts: &'a [String],
    pub interp_out_text: &'a str,
    pub version: &'a str,
    pub state_dir: &'a str,
    /// v1.0.89：字体大小档位（0=小 1=大 2=更大）
    pub font_ui: u8,
    pub font_comment: u8,
    pub font_nav: u8,
    pub font_danmaku: u8,
    /// v1.0.92：视频左下角作者/详情/声明文字档位
    pub font_detail: u8,
    pub font_group_collapsed: bool,
    pub comment_avatar: u8,
    pub rail_item: u8,
    pub update: SettingsUpdateUi<'a>,
}

pub fn settings_modal_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let w = SETTINGS_W.min((cw - 32.0).max(480.0));
    let h = SETTINGS_H.min((ch - 32.0).max(360.0));
    ((cw - w) * 0.5, (ch - h) * 0.5, w, h)
}

pub fn settings_confirm_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let w = 408.0f32.min((cw - 32.0).max(320.0));
    let h = 196.0f32;
    ((cw - w) * 0.5, (ch - h) * 0.5, w, h)
}

/// 返回 (确定按钮, 取消按钮) 矩形。
pub fn settings_confirm_buttons(cw: f32, ch: f32) -> ((f32, f32, f32, f32), (f32, f32, f32, f32)) {
    let (dx, dy, dw, dh) = settings_confirm_rect(cw, ch);
    let ok = (dx + dw - 22.0 - 92.0, dy + dh - 18.0 - 36.0, 92.0, 36.0);
    let cancel = (ok.0 - 10.0 - 76.0, ok.1, 76.0, 36.0);
    (ok, cancel)
}

pub fn settings_dd_options(s: &SettingsUi, id: u8) -> Vec<String> {
    match id {
        ST_DD_TARGET => s.target_opts.to_vec(),
        ST_DD_QUALITY => vec!["性能".to_string(), "均衡".to_string(), "画质".to_string()],
        ST_DD_CAP => vec!["200 MB".to_string(), "500 MB".to_string(), "1 GB".to_string()],
        ST_DD_CAS => vec!["关".to_string(), "低".to_string(), "中".to_string(), "高".to_string()],
        ST_DD_DEBAND => vec!["关".to_string(), "低".to_string(), "中".to_string()],
        ST_DD_DOWNLOAD => crate::prefs::DOWNLOAD_QUALITY_LABELS.iter().map(|s| s.to_string()).collect(),
        ST_DD_CHANNEL => crate::updater::CHANNEL_LABELS.iter().map(|s| s.to_string()).collect(),
        ST_DD_ROUTE => crate::updater::ROUTE_LABELS.iter().map(|s| s.to_string()).collect(),
        ST_DD_PROXY => crate::updater::ACCEL_PROXY_LABELS.iter().map(|s| s.to_string()).collect(),
        _ => Vec::new(),
    }
}

pub fn settings_dd_selected(s: &SettingsUi, id: u8) -> usize {
    match id {
        ST_DD_TARGET => (s.target_choice as usize).min(s.target_opts.len().saturating_sub(1)),
        ST_DD_QUALITY => (s.interp_quality as usize).min(2),
        ST_DD_CAP => (s.cap_choice as usize).min(2),
        ST_DD_CAS => (s.cas_level as usize).min(3),
        ST_DD_DEBAND => (s.deband as usize).min(2),
        ST_DD_DOWNLOAD => (s.download_quality as usize).min(2),
        ST_DD_CHANNEL => (s.update.channel as usize).min(crate::updater::CHANNEL_LABELS.len() - 1),
        ST_DD_ROUTE => (s.update.route as usize).min(crate::updater::ROUTE_LABELS.len() - 1),
        ST_DD_PROXY => (s.update.proxy as usize).min(crate::updater::ACCEL_PROXY_LABELS.len() - 1),
        _ => 0,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SettingsHit {
    Tab(u8),
    Close,
    Toggle(u8),
    Dropdown(u8),
    DropdownOption(u8, u8),
    Button(u8),
    Row(u8),
}

#[derive(Clone, Copy, Debug)]
pub struct SettingsLayoutElem {
    pub hit: SettingsHit,
    pub rect: (f32, f32, f32, f32),
    pub in_body: bool,
}

#[derive(Clone, Debug)]
pub struct SettingsLayout {
    pub modal: (f32, f32, f32, f32),
    pub body: (f32, f32, f32, f32),
    pub elems: Vec<SettingsLayoutElem>,
    pub content_h: f32,
    pub max_scroll: f32,
    pub dropdown_menu: Option<(u8, (f32, f32, f32, f32))>,
}

impl Default for SettingsLayout {
    fn default() -> Self {
        SettingsLayout {
            modal: (0.0, 0.0, 0.0, 0.0),
            body: (0.0, 0.0, 0.0, 0.0),
            elems: Vec::new(),
            content_h: 0.0,
            max_scroll: 0.0,
            dropdown_menu: None,
        }
    }
}

const ST_SEC_H: f32 = 34.0;
/// 设置页统一行高（基本/播放/存储列表行、开关行、下拉行一致）。
pub const ST_ROW_H: f32 = 58.0;
/// 下拉框统一尺寸（右对齐，不再随文案长短抖动）。
const ST_DD_W: f32 = 124.0;
const ST_DD_H: f32 = 30.0;
/// 小号开关：命中区 40×24，轨道 32×18，开启态红 / 关闭态深灰。
const ST_TOG_HIT_W: f32 = 40.0;
const ST_TOG_HIT_H: f32 = 24.0;
pub const ST_TOG_TRACK_W: f32 = 32.0;
pub const ST_TOG_TRACK_H: f32 = 18.0;
/// 行尾操作按钮（清理/清空/打开文件夹/复制）统一尺寸，右对齐。
pub const ST_ACTION_W: f32 = 80.0;
pub const ST_ACTION_H: f32 = 28.0;
/// 快捷键页键帽统一尺寸。
const ST_KEYCAP_W: f32 = 54.0;
const ST_KEYCAP_H: f32 = 24.0;
/// 设置 → 更新页：每项独立卡片（布局与绘制共用；总高 108+62+84+62+84+84+62+6×8=594 ≤ 内容区 598）。
pub const UPDATE_CARD_GAP: f32 = 8.0;
pub const UPDATE_CARD_STATUS_H: f32 = 108.0;
pub const UPDATE_CARD_ONE_LINE_H: f32 = 62.0;
pub const UPDATE_CARD_TWO_LINE_H: f32 = 84.0;

/// 设置中心交互布局：绘制与命中测试共用同一份几何（保证 1:1 对齐）。
pub fn settings_layout(cw: f32, ch: f32, s: &SettingsUi) -> SettingsLayout {
    let (mx, my, mw, mh) = settings_modal_rect(cw, ch);
    let side_w = SETTINGS_SIDE_W.min((mw * 0.32).max(150.0));
    let bx = mx + side_w + 30.0;
    let bw = (mw - side_w - 60.0).max(200.0);
    let body_top = my + 86.0;
    let body_bottom = my + mh - 16.0;
    let body_h = (body_bottom - body_top).max(80.0);
    let mut lay = SettingsLayout {
        modal: (mx, my, mw, mh),
        body: (bx, body_top, bw, body_h),
        ..Default::default()
    };
    let right = bx + bw;
    let scroll = s.scroll.max(0.0);

    // 左侧 6 个 Tab + 右上关闭按钮（不随内容滚动）
    for i in 0..SETTINGS_TAB_COUNT as u8 {
        lay.elems.push(SettingsLayoutElem {
            hit: SettingsHit::Tab(i),
            rect: (mx + 12.0, my + 68.0 + i as f32 * 48.0, side_w - 24.0, 44.0),
            in_body: false,
        });
    }
    lay.elems.push(SettingsLayoutElem {
        hit: SettingsHit::Close,
        rect: (mx + mw - 48.0, my + 16.0, 32.0, 32.0),
        in_body: false,
    });

    macro_rules! st_push_body {
        ($elems:expr, $hit:expr, $r:tt $(,)?) => {
            $elems.push(SettingsLayoutElem { hit: $hit, rect: $r, in_body: true })
        };
    }
    macro_rules! st_push_dd {
        ($elems:expr, $id:expr, $row_local_y:expr, $row_h:expr) => {{
            let r = (right - 16.0 - ST_DD_W, body_top + $row_local_y - scroll + ($row_h - ST_DD_H) * 0.5, ST_DD_W, ST_DD_H);
            $elems.push(SettingsLayoutElem { hit: SettingsHit::Dropdown($id), rect: r, in_body: true });
            r
        }};
    }
    macro_rules! st_push_toggle {
        ($elems:expr, $id:expr, $row_local_y:expr, $row_h:expr) => {{
            let cy = body_top + $row_local_y - scroll + $row_h * 0.5;
            let r = (right - 16.0 - ST_TOG_HIT_W, cy - ST_TOG_HIT_H * 0.5, ST_TOG_HIT_W, ST_TOG_HIT_H);
            $elems.push(SettingsLayoutElem { hit: SettingsHit::Toggle($id), rect: r, in_body: true });
        }};
    }
    macro_rules! st_push_action {
        ($elems:expr, $hit:expr, $row_local_y:expr, $row_h:expr) => {{
            $elems.push(SettingsLayoutElem {
                hit: $hit,
                rect: (
                    right - 16.0 - ST_ACTION_W,
                    body_top + $row_local_y - scroll + ($row_h - ST_ACTION_H) * 0.5,
                    ST_ACTION_W,
                    ST_ACTION_H,
                ),
                in_body: true,
            });
        }};
    }

    let content_h;
    match s.tab.min(SETTINGS_TAB_MAX) {
        0 => {
            // 基本设置：窗口与启动 / 偏好记忆 / 使用记录 / 存储 / 字体大小（折叠入口）/ 界面布局
            let mut y = 0.0f32;
            y += ST_SEC_H;
            for i in 0..3usize {
                let tid = [ST_TOGGLE_TRAY, ST_TOGGLE_REMEMBER, ST_TOGGLE_AUTOSTART][i];
                st_push_toggle!(lay.elems, tid, y + i as f32 * ST_ROW_H, ST_ROW_H);
            }
            y += 3.0 * ST_ROW_H;
            y += ST_SEC_H;
            st_push_toggle!(lay.elems, ST_TOGGLE_REMEMBER_SETTINGS, y, ST_ROW_H);
            y += ST_ROW_H;
            y += ST_SEC_H;
            if s.cache.search_history_count > 0 {
                st_push_action!(lay.elems, SettingsHit::Button(ST_BTN_CLEAR_HISTORY), y, ST_ROW_H);
            }
            y += ST_ROW_H;
            y += ST_SEC_H;
            st_push_body!(lay.elems, SettingsHit::Row(ST_ROW_STORAGE), (bx, body_top + y - scroll, bw, ST_ROW_H));
            y += ST_ROW_H;
            // 「字体大小」收成一行入口卡片：点开才在同一张卡片内列出 5 类文字 × 3 档 + 评论区头像 / 右侧操作栏尺寸
            y += ST_SEC_H;
            let font_entry_y = y;
            st_push_body!(lay.elems, SettingsHit::Button(ST_BTN_FONT_TOGGLE), (bx, body_top + font_entry_y - scroll, bw, ST_ROW_H));
            y += ST_ROW_H;
            if !s.font_group_collapsed {
                let font_y = y;
                for cat in 0..7usize {
                    let row_y = font_y + cat as f32 * ST_ROW_H;
                    let base_id = if cat < 5 {
                        ST_BTN_FONT_BASE + (cat as u8) * 3
                    } else if cat == 5 {
                        ST_BTN_CAVATAR_BASE
                    } else {
                        ST_BTN_RAIL_SIZE_BASE
                    };
                    for level in 0..3u8 {
                        let bx0 = right - 16.0 - 174.0 + level as f32 * 60.0;
                        st_push_body!(
                            lay.elems,
                            SettingsHit::Button(base_id + level),
                            (bx0, body_top + row_y - scroll + (ST_ROW_H - 30.0) * 0.5, 54.0, 30.0)
                        );
                    }
                }
                y += 7.0 * ST_ROW_H;
            }
content_h = y;
        }
        1 => {
            // 播放与画质
            let mut y = 0.0f32;
            y += ST_SEC_H;
            st_push_toggle!(lay.elems, ST_TOGGLE_INTERP, y, ST_ROW_H);
            if s.interp_on {
                st_push_dd!(lay.elems, ST_DD_TARGET, y + ST_ROW_H, ST_ROW_H);
                st_push_dd!(lay.elems, ST_DD_QUALITY, y + 2.0 * ST_ROW_H, ST_ROW_H);
                st_push_toggle!(lay.elems, ST_TOGGLE_OCCLUSION, y + 3.0 * ST_ROW_H, ST_ROW_H);
            }
            y += 4.0 * ST_ROW_H;
            y += ST_SEC_H;
            st_push_toggle!(lay.elems, ST_TOGGLE_FSR, y, ST_ROW_H);
            y += ST_ROW_H;
            st_push_dd!(lay.elems, ST_DD_CAS, y, ST_ROW_H);
            y += ST_ROW_H;
            st_push_dd!(lay.elems, ST_DD_DEBAND, y, ST_ROW_H);
            y += ST_ROW_H;
            y += ST_SEC_H;
            // 声音 → 音量均衡（整行可点；悬停出 Tooltip）
            st_push_body!(
                lay.elems,
                SettingsHit::Row(ST_ROW_VOL_NORM),
                (bx, body_top + y - scroll, bw, ST_ROW_H)
            );
            st_push_toggle!(lay.elems, ST_TOGGLE_VOL_NORM, y, ST_ROW_H);
            y += ST_ROW_H;
            y += ST_SEC_H;
            st_push_dd!(lay.elems, ST_DD_DOWNLOAD, y, ST_ROW_H);
            y += ST_ROW_H;
            y += ST_SEC_H;
            st_push_toggle!(lay.elems, ST_TOGGLE_PERF, y, ST_ROW_H);
            y += ST_ROW_H;
            y += 14.0 + 56.0; // hint 说明卡
            content_h = y;
        }
        2 => {
            // 存储与缓存
            let mut y = 0.0f32;
            let hero_h = 216.0f32;
            if s.cache.total_clearable > 0 {
                st_push_body!(lay.elems,
                    SettingsHit::Button(ST_BTN_CLEAR_ALL),
                    (right - 20.0 - 116.0, body_top + 18.0 - scroll, 116.0, 42.0),
                );
            }
            let foot_y = hero_h - 14.0 - 30.0;
            let link_w = 84.0;
            st_push_body!(lay.elems,
                SettingsHit::Button(ST_BTN_OPEN_CACHE_DIR),
                (right - 20.0 - link_w, body_top + foot_y - scroll + 3.0, link_w, 24.0),
            );
            y += hero_h;
            y += ST_SEC_H;
            for i in 0..7usize {
                let row_y = y + i as f32 * ST_ROW_H;
                let can = s.cache.rows.get(i).map(|r| r.clearable_bytes > 0).unwrap_or(false);
                if can {
                    st_push_action!(lay.elems, SettingsHit::Button(ST_BTN_CLEAR_ITEM_BASE + i as u8), row_y, ST_ROW_H);
                }
            }
            y += 7.0 * ST_ROW_H;
            y += ST_SEC_H;
            y += ST_ROW_H; // 登录会话与网页数据（只读）
            y += ST_SEC_H;
            let hist_y = y;
            if s.cache.search_history_count > 0 {
                st_push_action!(lay.elems, SettingsHit::Button(ST_BTN_CLEAR_HISTORY), hist_y, ST_ROW_H);
            }
            let rep_y = y + ST_ROW_H;
            if s.cache.reports_count > 0 {
                st_push_action!(lay.elems, SettingsHit::Button(ST_BTN_CLEAR_REPORTS), rep_y, ST_ROW_H);
            }
            y += 2.0 * ST_ROW_H;
            y += ST_SEC_H;
            let dl_y = y;
            st_push_action!(lay.elems, SettingsHit::Button(ST_BTN_OPEN_DOWNLOADS), dl_y, ST_ROW_H);
            y += ST_ROW_H;
            y += ST_SEC_H;
            st_push_toggle!(lay.elems, ST_TOGGLE_AUTOCLEAN, y, ST_ROW_H);
            if s.auto_clean {
                st_push_dd!(lay.elems, ST_DD_CAP, y + ST_ROW_H, ST_ROW_H);
            }
            y += 2.0 * ST_ROW_H;
            y += 14.0 + 44.0; // foot note
            content_h = y;
        }
        3 => {
            // 快捷键
            let mut y = 0.0f32;
            let seg_y = y;
            for c in 0..3usize {
                st_push_body!(lay.elems,
                    SettingsHit::Button(ST_BTN_KEY_CAT_BASE + c as u8),
                    (bx + 4.0 + c as f32 * 86.0, body_top + seg_y - scroll + 4.0, 84.0, 32.0),
                );
            }
            y += 40.0 + 14.0;
            let cat = (s.keys_tab as usize).min(2);
            let items = ST_KEYS[cat];
            let rows = (items.len() + 1) / 2;
            y += rows as f32 * 48.0 + (rows.saturating_sub(1)) as f32 * 8.0;
            y += 16.0;
            // 恢复默认 / 保存修改 放右下角右对齐（保存修改绘制在恢复默认右侧，无独立热区，改键逻辑不变）
            st_push_body!(lay.elems,
                SettingsHit::Button(ST_BTN_KEYS_RESET),
                (right - 16.0 - 96.0 - 10.0 - 96.0, body_top + y - scroll, 96.0, 36.0),
            );
            y += 36.0;
            content_h = y;
        }
        4 => {
            // 关于 Rustreel：字标、版本号、免责声明、「版本信息」卡片与「问题反馈（诊断日志）」卡片
            // （去掉运行环境 / 配置与缓存目录 / 键盘快捷键入口三项）
            let wm_w = 300.0f32;
            let wm_h = wm_w / WORDMARK_ASPECT;
            let group_y = 16.0 + wm_h + 56.0 + 24.0;
            st_push_action!(lay.elems, SettingsHit::Button(ST_BTN_COPY_VERSION), group_y, ST_ROW_H);
            let diag_y = group_y + ST_ROW_H + 12.0;
            st_push_action!(lay.elems, SettingsHit::Button(ST_BTN_DIAGNOSTIC), diag_y, 72.0);
            content_h = diag_y + 72.0 + 14.0 + 24.0;
        }
        _ => {
            // 更新：每项独立圆角卡片（图标 + 标题/说明 + 右侧按钮 / 开关 / 下拉）。
            // 卡片高度与 draw_settings_menu 的「更新」分支共用同一组常量（见 UPDATE_CARD_*）。
            let mut y = 0.0f32;
            // 1) 状态卡：检查更新 / 下载 / 安装按钮
            let bh0 = UPDATE_CARD_STATUS_H;
            st_push_body!(
                lay.elems,
                SettingsHit::Button(ST_BTN_UPDATE_CHECK),
                (
                    right - 16.0 - 96.0,
                    body_top + y - scroll + (bh0 - 32.0) * 0.5,
                    96.0,
                    32.0,
                )
            );
            y += bh0 + UPDATE_CARD_GAP;
            // 2) 自动检查更新
            st_push_toggle!(lay.elems, ST_TOGGLE_AUTOCHECK, y, UPDATE_CARD_ONE_LINE_H);
            y += UPDATE_CARD_ONE_LINE_H + UPDATE_CARD_GAP;
            // 3) 有新版本时发送通知
            st_push_toggle!(lay.elems, ST_TOGGLE_UPDATE_NOTIFY, y, UPDATE_CARD_TWO_LINE_H);
            y += UPDATE_CARD_TWO_LINE_H + UPDATE_CARD_GAP;
            // 4) 更新后显示更新内容（开关 + 查看本版更新按钮）
            st_push_toggle!(lay.elems, ST_TOGGLE_WHATS_NEW, y, UPDATE_CARD_ONE_LINE_H);
            st_push_body!(
                lay.elems,
                SettingsHit::Button(ST_BTN_WHATS_NEW),
                (
                    right - 16.0 - ST_TOG_HIT_W - 10.0 - 96.0,
                    body_top + y - scroll + (UPDATE_CARD_ONE_LINE_H - 28.0) * 0.5,
                    96.0,
                    28.0,
                )
            );
            y += UPDATE_CARD_ONE_LINE_H + UPDATE_CARD_GAP;
            // 5) 更新通道
            let dd_ch = (right - 16.0 - 116.0, body_top + y - scroll + (UPDATE_CARD_TWO_LINE_H - ST_DD_H) * 0.5, 116.0, ST_DD_H);
            st_push_body!(lay.elems, SettingsHit::Dropdown(ST_DD_CHANNEL), dd_ch);
            y += UPDATE_CARD_TWO_LINE_H + UPDATE_CARD_GAP;
            // 6) 下载线路
            let dd_rt = (right - 16.0 - 250.0, body_top + y - scroll + (UPDATE_CARD_TWO_LINE_H - ST_DD_H) * 0.5, 250.0, ST_DD_H);
            st_push_body!(lay.elems, SettingsHit::Dropdown(ST_DD_ROUTE), dd_rt);
            y += UPDATE_CARD_TWO_LINE_H + UPDATE_CARD_GAP;
            // 7) 加速代理
            let dd_px = (right - 16.0 - 150.0, body_top + y - scroll + (UPDATE_CARD_ONE_LINE_H - ST_DD_H) * 0.5, 150.0, ST_DD_H);
            st_push_body!(lay.elems, SettingsHit::Dropdown(ST_DD_PROXY), dd_px);
            y += UPDATE_CARD_ONE_LINE_H;
            content_h = y;
        }
    }

    lay.content_h = content_h;
    lay.max_scroll = (content_h - body_h).max(0.0);
    // 折叠后内容总高变小，若外部传入的 scroll 超出新 max_scroll，自动把超出偏移补偿回所有可视热区，
    // 使返回的 elem.rect 与绘制端 scroll.clamp(0.0, lay.max_scroll) 保持像素级一致（自适应不乱）。
    let eff_scroll = scroll.min(lay.max_scroll);
    let dy_fix = scroll - eff_scroll;
    if dy_fix.abs() > 0.001 {
        for e in lay.elems.iter_mut().filter(|e| e.in_body) {
            e.rect.1 += dy_fix;
        }
    }

    // 展开的下拉框：菜单浮在内容之上，最后入列保证命中优先
    if s.dropdown != 0 {
        if let Some(e) = lay.elems.iter().find(|e| matches!(e.hit, SettingsHit::Dropdown(id) if id == s.dropdown)) {
            let opts = settings_dd_options(s, s.dropdown);
            let n = opts.len();
            if n > 0 {
                let (tx, ty, tw, th) = e.rect;
                let menu_w = if s.dropdown == ST_DD_TARGET {
                    148.0
                } else if s.dropdown == ST_DD_CAP {
                    132.0
                } else if s.dropdown == ST_DD_DOWNLOAD {
                    148.0
                } else if s.dropdown == ST_DD_CAS {
                    104.0
                } else if s.dropdown == ST_DD_ROUTE {
                    304.0
                } else if s.dropdown == ST_DD_PROXY {
                    172.0
                } else if s.dropdown == ST_DD_CHANNEL {
                    124.0
                } else {
                    120.0
                };
                let menu_h = n as f32 * 34.0 + 10.0;
                let mut y0 = ty + th + 6.0;
                if y0 + menu_h > my + mh - 10.0 {
                    y0 = ty - 6.0 - menu_h;
                }
                let x0 = (tx + tw - menu_w).clamp(mx + 8.0, (mx + mw - menu_w - 8.0).max(mx + 8.0));
                let mrect = (x0, y0, menu_w, menu_h);
                for i in 0..n {
                    lay.elems.push(SettingsLayoutElem {
                        hit: SettingsHit::DropdownOption(s.dropdown, i as u8),
                        rect: (x0 + 5.0, y0 + 5.0 + i as f32 * 34.0, menu_w - 10.0, 34.0),
                        in_body: false,
                    });
                }
                lay.dropdown_menu = Some((s.dropdown, mrect));
            }
        }
    }
    lay
}

/// 1.0.9: 弹幕设置 popover anchored above the second 弹 control-bar glyph.
pub const DM_MENU_ITEMS: usize = 3;
pub const DM_MENU_W: f32 = 188.0;
pub const DM_MENU_ITEM_H: f32 = 36.0;

pub fn dm_menu_rect(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, quality: &str, speed: &str) -> (f32, f32, f32, f32) {
    let l = controls_layout(cw, ch, fullscreen, comments_open, quality, speed);
    let h = 8.0 + DM_MENU_ITEMS as f32 * DM_MENU_ITEM_H + 8.0;
    let x = (l.danmaku_toggle.0 + 30.0).clamp(8.0, (cw - DM_MENU_W - 8.0).max(8.0));
    let y = (l.bar_y - h - 6.0).max(8.0);
    (x, y, DM_MENU_W, h)
}

pub fn dm_menu_item_rect(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, quality: &str, speed: &str, i: usize) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = dm_menu_rect(cw, ch, fullscreen, comments_open, quality, speed);
    (x + 6.0, y + 8.0 + i as f32 * DM_MENU_ITEM_H, w - 12.0, DM_MENU_ITEM_H - 2.0)
}

/// Custom window buttons at the far right of the top bar (0=minimize, 1=maximize/restore, 2=close).
pub fn win_btn_rect(cw: f32, i: usize) -> (f32, f32, f32, f32) {
    let i = i.min(WIN_BTN_COUNT.saturating_sub(1));
    (cw - WIN_BTN_W * (WIN_BTN_COUNT - i) as f32, (TOP_H - WIN_BTN_H) * 0.5, WIN_BTN_W, WIN_BTN_H)
}

/// Top-right avatar circle (logged in) or placeholder next to the login pill (logged out).
pub fn avatar_rect(cw: f32) -> (f32, f32, f32, f32) {
    let x = cw - WIN_BTN_COUNT as f32 * WIN_BTN_W - PIN_SLOT - 12.0 - AVATAR_D;
    (x, (TOP_H - AVATAR_D) * 0.5, AVATAR_D, AVATAR_D)
}

/// Left edge of the top-bar notification/message icon group.
pub fn top_icons_start(cw: f32, logged_in: bool) -> f32 {
    let anchor_left = if logged_in {
        avatar_rect(cw).0
    } else {
        login_btn_rect(cw).0
    };
    anchor_left - 8.0 - TOP_ICON_COUNT as f32 * TOP_ICON_SIZE - (TOP_ICON_COUNT as f32 - 1.0) * 4.0
}

pub fn search_rect(cw: f32, logged_in: bool) -> (f32, f32, f32, f32) {
    search_rect_ex(cw, logged_in, false)
}

/// 搜索框几何：搜索完成页（`search_page=true`）隐藏左侧导航，搜索框在整窗居中且更宽。
pub fn search_rect_ex(cw: f32, logged_in: bool, search_page: bool) -> (f32, f32, f32, f32) {
    if !search_page && immersive_layout_ctx() {
        // 1.0.34 official immersive top-left search box (outlined pill, right of back arrow).
        let x = if compact_chrome(cw) { 58.0 } else { 96.0 };
        let right_reserve = if compact_chrome(cw) { 168.0 } else { 260.0 };
        let w = 278.0f32.min((cw - x - right_reserve).max(160.0));
        return (x, 42.0, w, 38.0);
    }
    // 搜索完成页：对齐官方居中 500×35 搜索框（左上 y=5.5）；主界面沿用 520×44。
    let left = if search_page { 96.0 } else { NAV_W + 16.0 };
    let right = top_icons_start(cw, logged_in) - 16.0;
    if search_page {
        let w = 500.0f32.min((right - left).max(200.0));
        let x = ((cw - w) * 0.5).clamp(left, (right - w).max(left));
        return (x, 5.5, w, 35.0);
    }
    let w = 520.0f32.min((right - left).max(160.0));
    let x = ((cw - w) * 0.5).clamp(left, (right - w).max(left));
    (x, (TOP_H - 44.0) * 0.5, w, 44.0)
}

/// Clear (×) button inside the focused search box, left of the divider/search button.
pub fn search_clear_rect(cw: f32, logged_in: bool, search_page: bool) -> (f32, f32, f32, f32) {
    let (qx, qy, qw, qh) = search_rect_ex(cw, logged_in, search_page);
    let dx = qx + qw - if search_page { 82.0 } else { 88.0 };
    let cy = if search_page { qy + (qh - 20.0) * 0.5 } else { qy + 8.0 };
    let sz = if search_page { 20.0 } else { 24.0 };
    (dx - if search_page { 24.0 } else { 30.0 }, cy, sz, sz)
}

/// 1:1 复刻（2026-12-20）：搜索联想面板行高 27、最多 10 条（对齐官方 8.8.1 实测）。
pub const SEARCH_SUG_ROW_H: f32 = 27.0;
pub const SEARCH_SUG_MAX: usize = 10;

/// Suggestion dropdown panel below the search box (max 10 rows).
pub fn search_sug_rect(cw: f32, logged_in: bool, count: usize, search_page: bool) -> (f32, f32, f32, f32) {
    let (qx, qy, qw, qh) = search_rect_ex(cw, logged_in, search_page);
    let rows = count.min(SEARCH_SUG_MAX) as f32;
    (qx, qy + qh + 6.0, qw, 12.0 + rows * SEARCH_SUG_ROW_H)
}

/// 联想面板右上角「收起」按钮。
pub fn search_sug_collapse_rect(cw: f32, logged_in: bool, count: usize, search_page: bool) -> (f32, f32, f32, f32) {
    let (dx, dy, dw, _) = search_sug_rect(cw, logged_in, count, search_page);
    (dx + dw - 34.0, dy + 4.0, 28.0, 24.0)
}

/// 搜索发现面板（历史记录胶囊流 + 猜你想搜 3×3 + 抖音热点置顶/排行）。
pub const SEARCH_DISC_HEAD_H: f32 = 28.0;
pub const SEARCH_DISC_PAD_X: f32 = 14.0;
pub const SEARCH_DISC_HIST_H: f32 = 28.0;
pub const SEARCH_DISC_HIST_GAP: f32 = 8.0;
pub const SEARCH_DISC_HIST_MAX: usize = 8;
pub const SEARCH_DISC_HIST_ROWS: usize = 2;
pub const SEARCH_GUESS_COLS: usize = 3;
pub const SEARCH_GUESS_MAX: usize = 9;
pub const SEARCH_GUESS_ROW_H: f32 = 32.0;
pub const SEARCH_DISC_HOT_ROW_H: f32 = 30.0;
pub const SEARCH_DISC_HOT_MAX: usize = 6;

#[derive(Clone, Default)]
pub struct SearchDiscLayout {
    pub panel: (f32, f32, f32, f32),
    pub hist_clear: (f32, f32, f32, f32),
    /// (x, y, w, h, 文本可用宽度)
    pub hist_chips: Vec<(f32, f32, f32, f32, f32)>,
    pub has_hist: bool,
    pub guess_title_y: f32,
    pub guess_refresh: (f32, f32, f32, f32),
    pub guess_cells: Vec<(f32, f32, f32, f32)>,
    pub has_guess: bool,
    pub hot_title_y: f32,
    /// (x, y, w, h, 文本可用宽度)
    pub hot_rows: Vec<(f32, f32, f32, f32, f32)>,
}

impl SearchDiscLayout {
    pub fn any(&self) -> bool {
        self.has_hist || self.has_guess || !self.hot_rows.is_empty()
    }
}

/// 历史胶囊右上角「×」删除热区（悬停胶囊时出现）。
pub fn search_disc_hist_del_rect(chip: &(f32, f32, f32, f32, f32)) -> (f32, f32, f32, f32) {
    (chip.0 + chip.2 - 12.0, chip.1 - 6.0, 18.0, 18.0)
}

pub fn search_disc_layout(
    cw: f32,
    logged_in: bool,
    search_page: bool,
    history: &[String],
    guess_count: usize,
    hot_count: usize,
) -> SearchDiscLayout {
    let (qx, qy, qw, qh) = search_rect_ex(cw, logged_in, search_page);
    let top = qy + qh + 6.0;
    let left = qx + SEARCH_DISC_PAD_X;
    let inner_w = (qw - SEARCH_DISC_PAD_X * 2.0).max(60.0);
    let mut y = top + 10.0;
    let mut out = SearchDiscLayout::default();
    // ---- 历史记录：流式胶囊，最多 2 行 / 8 个
    let hist_n = history.len().min(SEARCH_DISC_HIST_MAX);
    if hist_n > 0 {
        out.has_hist = true;
        out.hist_clear = (qx + qw - SEARCH_DISC_PAD_X - 80.0, y - 2.0, 80.0, SEARCH_DISC_HEAD_H - 2.0);
        y += SEARCH_DISC_HEAD_H;
        let mut cx = left;
        let mut rows = 0usize;
        for s in history.iter().take(hist_n) {
            let tw = est_text_w(s, 13.0).min(inner_w - 24.0);
            let chip_w = (tw + 24.0).min(inner_w);
            if cx > left && cx + chip_w > left + inner_w {
                rows += 1;
                if rows >= SEARCH_DISC_HIST_ROWS {
                    break;
                }
                cx = left;
                y += SEARCH_DISC_HIST_H + SEARCH_DISC_HIST_GAP;
            }
            out.hist_chips.push((cx, y, chip_w, SEARCH_DISC_HIST_H, chip_w - 20.0));
            cx += chip_w + SEARCH_DISC_HIST_GAP;
        }
        y += SEARCH_DISC_HIST_H;
    }
    // ---- 猜你想搜：3 列 × 3 行
    let gn = guess_count.min(SEARCH_GUESS_MAX);
    if gn > 0 {
        if out.has_hist {
            y += 12.0;
        }
        out.has_guess = true;
        out.guess_title_y = y;
        out.guess_refresh = (qx + qw - SEARCH_DISC_PAD_X - 72.0, y - 2.0, 72.0, SEARCH_DISC_HEAD_H - 2.0);
        y += SEARCH_DISC_HEAD_H;
        let cell_w = inner_w / SEARCH_GUESS_COLS as f32;
        for i in 0..gn {
            let col = i % SEARCH_GUESS_COLS;
            let row = i / SEARCH_GUESS_COLS;
            out.guess_cells.push((left + col as f32 * cell_w, y + row as f32 * SEARCH_GUESS_ROW_H, cell_w, SEARCH_GUESS_ROW_H));
        }
        let rows = (gn + SEARCH_GUESS_COLS - 1) / SEARCH_GUESS_COLS;
        y += rows as f32 * SEARCH_GUESS_ROW_H;
    }
    // ---- 抖音热点：第 1 条置顶（蓝图钉，无序号）+ 排行 1..5（彩色徽章）
    let hotn = hot_count.min(SEARCH_DISC_HOT_MAX);
    if hotn > 0 {
        if out.has_hist || out.has_guess {
            y += 12.0;
        }
        out.hot_title_y = y;
        y += SEARCH_DISC_HEAD_H;
        for i in 0..hotn {
            out.hot_rows.push((left - 6.0, y + i as f32 * SEARCH_DISC_HOT_ROW_H, inner_w + 12.0, SEARCH_DISC_HOT_ROW_H, inner_w - 26.0));
        }
        y += hotn as f32 * SEARCH_DISC_HOT_ROW_H;
    }
    y += 10.0;
    out.panel = (qx, top, qw, (y - top).max(20.0));
    out
}

/// 1.0.13: 搜索结果分类 tab（综合 / 最多点赞 / 最新发布）。
pub const SEARCH_SORT_TABS: [&str; 3] = ["综合", "最多点赞", "最新发布"];
pub fn search_sort_tab_rect(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, i: usize) -> (f32, f32, f32, f32) {
    let (sx, sy, sw, _) = stage_rect(cw, ch, fullscreen, comments_open);
    let tw = 86.0f32;
    let gap = 10.0f32;
    let total = tw * 3.0 + gap * 2.0;
    let x0 = sx + (sw - total) * 0.5;
    (x0 + i as f32 * (tw + gap), sy + 16.0, tw, 32.0)
}

/// 1.0.13: 举报弹窗几何。
pub const REPORT_REASONS: [&str; 5] = ["色情低俗", "违法犯罪", "人身攻击", "虚假信息", "其他"];
pub fn report_modal_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let w = 420.0f32;
    let h = 402.0f32;
    ((cw - w) * 0.5, (ch - h) * 0.5 - 10.0, w, h)
}
pub fn report_reason_rect(cw: f32, ch: f32, i: usize) -> (f32, f32, f32, f32) {
    let (px, py, pw, _) = report_modal_rect(cw, ch);
    (px + 22.0, py + 88.0 + i as f32 * 44.0, pw - 44.0, 38.0)
}
pub fn report_close_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (px, py, pw, _) = report_modal_rect(cw, ch);
    (px + pw - 44.0, py + 12.0, 30.0, 30.0)
}
pub fn report_cancel_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (px, py, pw, ph) = report_modal_rect(cw, ch);
    (px + pw - 202.0, py + ph - 52.0, 82.0, 34.0)
}
pub fn report_submit_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (px, py, pw, ph) = report_modal_rect(cw, ch);
    (px + pw - 110.0, py + ph - 52.0, 88.0, 34.0)
}

pub fn top_icon_rect(cw: f32, i: usize, logged_in: bool) -> (f32, f32, f32, f32) {
    let x = top_icons_start(cw, logged_in) + i as f32 * (TOP_ICON_SIZE + 4.0);
    (x, (TOP_H - TOP_ICON_SIZE) * 0.5, TOP_ICON_SIZE, TOP_ICON_SIZE)
}

/// 1.0.18: logged-out state shows a single 78x34 red 登录 pill occupying the avatar slot
/// (no duplicate empty placeholder avatar), shifting notifications left by ~38px.
pub fn login_btn_rect(cw: f32) -> (f32, f32, f32, f32) {
    let av = avatar_rect(cw);
    (av.0 + av.2 + 6.0 - 78.0, (TOP_H - 34.0) * 0.5, 78.0, 34.0)
}

/// Pin / 置顶 hover target at the top-right, between separator and caption buttons.
pub fn pin_btn_rect(cw: f32) -> (f32, f32, f32, f32) {
    let win_left = cw - WIN_BTN_COUNT as f32 * WIN_BTN_W;
    (win_left - 33.0, (TOP_H - 38.0) * 0.5, 36.0, 38.0)
}

/// 1.0.18: small-window breakpoint — hide secondary top-bar text labels below 1000px.
pub fn compact_chrome(cw: f32) -> bool {
    cw < 1000.0 || ui_scale() < 0.88
}

/// Right-side drawer below the top bar (通知 / 消息) and its close button.
pub fn side_panel_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let w = SIDE_PANEL_W.min((cw - NAV_W - 8.0).max(280.0));
    (cw - w, TOP_H, w, (ch - TOP_H - BOTTOM_MARGIN).max(1.0))
}

pub fn side_panel_close_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (px, py, pw, _) = side_panel_rect(cw, ch);
    (px + pw - 16.0 - 32.0, py + 14.0, 32.0, 32.0)
}

pub fn panel_login_btn_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (px, py, pw, _) = side_panel_rect(cw, ch);
    (px + (pw - 120.0) * 0.5, py + 164.0, 120.0, 36.0)
}

// ===================== U06 私信聊天：几何与布局（绘制与命中测试共用） =====================
pub const IM_ROW_H: f32 = 84.0;
pub const IM_LIST_TOP_OFF: f32 = 134.0;
pub const IM_HEADER_H: f32 = 58.0;
pub const IM_TABS_H: f32 = 55.0;
pub const IM_INPUT_AREA_H: f32 = 73.0;
/// 聊天区左右留白 / 头像半径 / 间距（按参考截图 1:1 量测）。
pub const IM_PAD_L: f32 = 10.0;
pub const IM_AVATAR_R: f32 = 20.0;
pub const IM_AVATAR_GAP: f32 = 10.0;
pub const IM_PAD_R: f32 = 22.0;
pub const IM_SELF_GAP: f32 = 11.0;
/// 对方内容左缘相对面板：10 + 40 + 10 = 60。
pub const IM_CONTENT_L: f32 = IM_PAD_L + IM_AVATAR_R * 2.0 + IM_AVATAR_GAP;
/// 自己内容右缘留白：22 + 40 + 11 = 73。
pub const IM_CONTENT_R_PAD: f32 = IM_PAD_R + IM_AVATAR_R * 2.0 + IM_SELF_GAP;
/// 群聊发送者昵称行高。
pub const IM_NAME_ROW_H: f32 = 22.0;

pub fn im_list_search_rect(px: f32, py: f32, pw: f32) -> (f32, f32, f32, f32) {
    (px + 20.0, py + 76.0, (pw - 97.0).max(60.0), 41.0)
}

pub fn im_list_plus_rect(px: f32, py: f32, pw: f32) -> (f32, f32, f32, f32) {
    (px + pw - 44.0 - 18.0, py + 76.0, 36.0, 41.0)
}

pub fn im_header_back_rect(px: f32, py: f32) -> (f32, f32, f32, f32) {
    (px + 6.0, py + 10.0, 40.0, 38.0)
}

/// 单聊头部「•••」更多按钮（群聊头部没有此按钮）。
pub fn im_header_more_rect(px: f32, py: f32, pw: f32) -> (f32, f32, f32, f32) {
    (px + pw - 126.0 - 17.0, py + 13.0, 34.0, 34.0)
}

pub fn im_header_popout_rect(px: f32, py: f32, pw: f32) -> (f32, f32, f32, f32) {
    (px + pw - 16.0 - 32.0 - 40.0, py + 13.0, 34.0, 34.0)
}

pub fn im_tab_rects(px: f32, py: f32, pw: f32) -> [(f32, f32, f32, f32); 4] {
    let tw = ((pw - 40.0) / 4.0).max(40.0);
    let y = py + IM_HEADER_H;
    [
        (px + 20.0, y, tw, IM_TABS_H),
        (px + 20.0 + tw, y, tw, IM_TABS_H),
        (px + 20.0 + tw * 2.0, y, tw, IM_TABS_H),
        (px + 20.0 + tw * 3.0, y, tw, IM_TABS_H),
    ]
}

pub fn im_input_rect(px: f32, py: f32, pw: f32, ph: f32) -> (f32, f32, f32, f32) {
    (px + 20.0, py + ph - 71.0, pw - 40.0, 55.0)
}

pub fn im_send_rect(px: f32, py: f32, pw: f32, ph: f32) -> (f32, f32, f32, f32) {
    let b = im_input_rect(px, py, pw, ph);
    (b.0 + b.2 - 7.0 - 36.0, b.1 + 9.5, 36.0, 36.0)
}

pub fn im_emoji_rect(px: f32, py: f32, pw: f32, ph: f32) -> (f32, f32, f32, f32) {
    let s = im_send_rect(px, py, pw, ph);
    (s.0 - 2.0 - 32.0, s.1 + 2.0, 32.0, 32.0)
}

pub fn im_attach_rect(px: f32, py: f32, pw: f32, ph: f32) -> (f32, f32, f32, f32) {
    let e = im_emoji_rect(px, py, pw, ph);
    (e.0 - 2.0 - 32.0, e.1, 32.0, 32.0)
}

// ---- U06 表情面板几何 ----
pub const IM_EMOJI_PANEL_H: f32 = 320.0;
pub const IM_EMOJI_COLS: usize = 8;
const IM_EMOJI_CELL_H: f32 = 45.0;
const IM_EMOJI_PAD_X: f32 = 10.0;
const IM_EMOJI_PAD_Y: f32 = 8.0;
const IM_EMOJI_FOOTER_H: f32 = 30.0;

/// 输入栏上方的表情浮层（贴输入栏上沿，高度不足时向上收窄）。
pub fn im_emoji_panel_rect(px: f32, py: f32, pw: f32, ph: f32) -> (f32, f32, f32, f32) {
    let ib = im_input_rect(px, py, pw, ph);
    let min_top = py + IM_HEADER_H + 8.0;
    let x = px + 20.0;
    let w = (pw - 40.0).max(200.0);
    let max_h = (ib.1 - 8.0 - min_top).max(180.0);
    let h = IM_EMOJI_PANEL_H.min(max_h);
    let y = (ib.1 - 8.0 - h).max(min_top);
    (x, y, w, h)
}

/// 浮层内可滚动的表情网格区域（不含底部说明栏）。
pub fn im_emoji_grid_rect(px: f32, py: f32, pw: f32, ph: f32) -> (f32, f32, f32, f32) {
    let (x, y, w, h) = im_emoji_panel_rect(px, py, pw, ph);
    let gx = x + IM_EMOJI_PAD_X;
    let gy = y + IM_EMOJI_PAD_Y;
    let gw = (w - IM_EMOJI_PAD_X * 2.0).max(1.0);
    let gh = (h - IM_EMOJI_FOOTER_H - IM_EMOJI_PAD_Y).max(1.0);
    (gx, gy, gw, gh)
}

pub fn im_emoji_max_scroll(count: usize, px: f32, py: f32, pw: f32, ph: f32) -> f32 {
    if count == 0 {
        return 0.0;
    }
    let rows = (count + IM_EMOJI_COLS - 1) / IM_EMOJI_COLS;
    let total = rows as f32 * IM_EMOJI_CELL_H + IM_EMOJI_PAD_Y;
    let (_, _, _, gh) = im_emoji_grid_rect(px, py, pw, ph);
    (total - gh).max(0.0)
}

pub fn im_emoji_hit_index(im: &ImUi, px: f32, py: f32, pw: f32, ph: f32, mx: f32, my: f32) -> Option<usize> {
    if im.emojis.is_empty() {
        return None;
    }
    let (gx, gy, gw, gh) = im_emoji_grid_rect(px, py, pw, ph);
    if mx < gx || mx > gx + gw || my < gy || my > gy + gh {
        return None;
    }
    let cell_w = gw / IM_EMOJI_COLS as f32;
    let scroll = im.emoji_scroll.clamp(0.0, im_emoji_max_scroll(im.emojis.len(), px, py, pw, ph));
    let col = ((mx - gx) / cell_w).floor();
    let row = ((my - gy + scroll) / IM_EMOJI_CELL_H).floor();
    if col < 0.0 || row < 0.0 {
        return None;
    }
    let idx = row as usize * IM_EMOJI_COLS + col as usize;
    if idx < im.emojis.len() { Some(idx) } else { None }
}

/// 聊天内容区域（不含顶部栏/Tab 与底部输入栏）。
pub fn im_chat_view(px: f32, py: f32, pw: f32, ph: f32, is_group: bool) -> (f32, f32, f32, f32) {
    let top = py + IM_HEADER_H + if is_group { IM_TABS_H } else { 0.0 };
    let bottom = py + ph - IM_INPUT_AREA_H;
    (px, top, pw, (bottom - top).max(1.0))
}

/// 会话列表按搜索关键词过滤后的原始下标（保持 chats 顺序）。
pub fn im_filtered_indices(chats: &[crate::feed::ChatEntry], q: &str) -> Vec<usize> {
    let kw = q.trim().to_lowercase();
    let mut out = Vec::new();
    for (i, c) in chats.iter().enumerate() {
        if kw.is_empty() || c.name.to_lowercase().contains(&kw) || c.preview.to_lowercase().contains(&kw) {
            out.push(i);
        }
    }
    out
}

fn im_civil(ts: i64) -> (i64, i64, i64, i64, i64, i64) {
    let z = ts + 8 * 3600;
    let days = z.div_euclid(86400);
    let sod = z.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    (y, m, d, sod / 3600, (sod % 3600) / 60, days)
}

const IM_WEEKDAYS: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];

fn im_weekday(days: i64) -> &'static str {
    IM_WEEKDAYS[((days + 3).rem_euclid(7)) as usize]
}

/// 会话列表右侧时间：今天 HH:MM，昨天 HH:MM，一周内 周X，更早 MM/DD。
pub fn im_time_list(ts: i64, now: i64) -> String {
    let mut t = ts;
    if t > 1_000_000_000_000 { t /= 1000; }
    if t <= 0 { return String::new(); }
    let (_, _, _, h, mi, days) = im_civil(t);
    let (_, _, _, _, _, today) = im_civil(now);
    let diff = today - days;
    if diff == 0 {
        format!("{:02}:{:02}", h, mi)
    } else if diff == 1 {
        format!("昨天 {:02}:{:02}", h, mi)
    } else if (1..7).contains(&diff) {
        im_weekday(days).to_string()
    } else {
        let (_, mo, d, _, _, _) = im_civil(t);
        format!("{:02}/{:02}", mo, d)
    }
}

/// 聊天页居中时间分隔：今天 HH:MM，昨天 HH:MM，前天 HH:MM，一周内 周X HH:MM，更早 MM/DD HH:MM。
pub fn im_time_chat(ts: i64, now: i64) -> String {
    let mut t = ts;
    if t > 1_000_000_000_000 { t /= 1000; }
    if t <= 0 { return String::new(); }
    let (_, mo, d, h, mi, days) = im_civil(t);
    let (_, _, _, _, _, today) = im_civil(now);
    let diff = today - days;
    if diff == 0 {
        format!("{:02}:{:02}", h, mi)
    } else if diff == 1 {
        format!("昨天 {:02}:{:02}", h, mi)
    } else if diff == 2 {
        "前天".to_string()
    } else if (1..7).contains(&diff) {
        format!("{} {:02}:{:02}", im_weekday(days), h, mi)
    } else {
        format!("{:02}/{:02} {:02}:{:02}", mo, d, h, mi)
    }
}

fn im_char_w(c: char, size: f32) -> f32 {
    if c.is_ascii() {
        if c == ' ' { size * 0.30 } else if c.is_ascii_punctuation() { size * 0.42 } else { size * 0.62 }
    } else if (c as u32) < 0x2000 {
        size * 0.6
    } else {
        size
    }
}

fn im_wrap(s: &str, size: f32, max_w: f32) -> (usize, f32) {
    let mut lines = 1usize;
    let mut cur = 0.0f32;
    let mut maxw = 0.0f32;
    for ch in s.chars() {
        if ch == '\n' {
            maxw = maxw.max(cur);
            lines += 1;
            cur = 0.0;
            continue;
        }
        let w = im_char_w(ch, size);
        if cur + w > max_w && cur > 0.0 {
            maxw = maxw.max(cur);
            lines += 1;
            cur = w;
        } else {
            cur += w;
        }
    }
    maxw = maxw.max(cur);
    (lines.max(1), maxw)
}

/// 聊天页单行排版（y 为相对消息内容顶部的坐标）。
#[derive(Clone, Default)]
pub struct ImRow {
    pub idx: usize,
    pub y: f32,
    pub h: f32,
    pub time_label: String,
    pub notice_label: String,
    pub is_time: bool,
    pub is_notice: bool,
    pub show_avatar: bool,
    pub show_name: bool,
    pub bubble_w: f32,
    pub bubble_h: f32,
}

fn im_card_w() -> f32 { 134.0 }

const IM_BUBBLE_FONT: f32 = 19.5;
const IM_BUBBLE_PAD_X: f32 = 13.0;
const IM_BUBBLE_LINE_H: f32 = 27.0;

/// 依据消息列表与面板宽度生成排版行；返回 (rows, total_height)。
pub fn im_chat_rows(im: &ImUi, pw: f32) -> (Vec<ImRow>, f32) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let is_group = im.cur.map(|c| c.conv_type == 2).unwrap_or(false);
    let max_bw = (pw - IM_CONTENT_L - IM_CONTENT_R_PAD).clamp(120.0, 320.0);
    let mut rows: Vec<ImRow> = Vec::new();
    let mut y = 4.0f32;
    let mut prev_t = 0i64;
    let mut prev_sender = i64::MIN;
    for (i, m) in im.msgs.iter().enumerate() {
        let ts = m.time_ms / 1000;
        if prev_t == 0 || ts - prev_t > 300 || ts < prev_t {
            let mut r = ImRow::default();
            r.idx = i;
            r.is_time = true;
            r.y = y;
            r.h = 36.0;
            r.time_label = im_time_chat(ts, now);
            rows.push(r);
            y += 36.0;
            prev_sender = i64::MIN;
        }
        prev_t = ts;
        if m.kind == crate::feed::ImMsgKind::Notice {
            let mut r = ImRow::default();
            r.idx = i;
            r.is_notice = true;
            r.y = y;
            r.h = 32.0;
            r.notice_label = m.text.clone();
            rows.push(r);
            y += 32.0;
            prev_sender = i64::MIN;
            continue;
        }
        let run_start = m.sender_uid != prev_sender;
        let show_avatar = run_start;
        let show_name = run_start && is_group && !m.is_self;
        let (bw, bh, _) = match m.kind {
            crate::feed::ImMsgKind::Text => {
                let (lines, maxw) = im_wrap(&m.text, IM_BUBBLE_FONT, max_bw - IM_BUBBLE_PAD_X * 2.0);
                let w = (maxw + IM_BUBBLE_PAD_X * 2.0).clamp(44.0, max_bw);
                (w, lines as f32 * IM_BUBBLE_LINE_H + 22.0, lines)
            }
            crate::feed::ImMsgKind::Image => {
                let ratio = if m.height > 1.0 && m.width > 1.0 { (m.width / m.height).clamp(0.5, 1.8) } else { 0.82 };
                let w = 148.0;
                let h = (w / ratio).clamp(96.0, 220.0);
                (w, h, 0)
            }
            crate::feed::ImMsgKind::VideoCard => (im_card_w(), 186.0, 0),
            crate::feed::ImMsgKind::LiveCard => (im_card_w(), 180.0, 0),
            crate::feed::ImMsgKind::Emoji => (64.0, 64.0, 0),
            _ => {
                let (lines, maxw) = im_wrap(if m.text.is_empty() { "[暂不支持的消息]" } else { &m.text }, IM_BUBBLE_FONT, max_bw - IM_BUBBLE_PAD_X * 2.0);
                ((maxw + IM_BUBBLE_PAD_X * 2.0).clamp(44.0, max_bw), lines as f32 * IM_BUBBLE_LINE_H + 22.0, lines)
            }
        };
        let mut r = ImRow::default();
        r.idx = i;
        r.show_avatar = show_avatar;
        r.show_name = show_name;
        r.bubble_w = bw;
        r.bubble_h = bh;
        let mut h = bh + if show_name { IM_NAME_ROW_H } else { 0.0 };
        if show_avatar && h < 40.0 { h = 40.0; }
        if !rows.is_empty() {
            y += 12.0;
        }
        r.y = y;
        r.h = h;
        rows.push(r);
        y += h;
        prev_sender = m.sender_uid;
    }
    // 已读回执：单聊在最后一条自己发出的消息下方留出回执行（哪怕后面还有对方的消息）
    if !is_group {
        let last_self_row = rows.iter().rposition(|r| {
            !r.is_time && !r.is_notice && im.msgs.get(r.idx).map(|m| m.is_self).unwrap_or(false)
        });
        if let Some(li) = last_self_row {
            for r in rows.iter_mut().skip(li + 1) {
                r.y += 22.0;
            }
            y += 22.0;
        }
    }
    (rows, y + 6.0)
}

pub fn im_chat_max_scroll(im: &ImUi, pw: f32, ph: f32, is_group: bool) -> f32 {
    let (_, total) = im_chat_rows(im, pw);
    let (_, _, _, vh) = im_chat_view(0.0, 0.0, pw, ph, is_group);
    (total - vh).max(0.0)
}

/// 群设置页卡片布局（坐标相对面板左侧与内容顶部）。
pub struct ImSettingsLayout {
    pub card1: (f32, f32, f32, f32),
    pub title_h: f32,
    pub member_cells: Vec<(f32, f32, f32, f32)>,
    pub invite_cell: (f32, f32, f32, f32),
    pub share_row: (f32, f32, f32, f32),
    pub card2: (f32, f32, f32, f32),
    pub mute_row: (f32, f32, f32, f32),
    pub pin_row: (f32, f32, f32, f32),
    pub report_row: (f32, f32, f32, f32),
    pub leave_row: (f32, f32, f32, f32),
    pub total_h: f32,
}

pub fn im_settings_layout(pw: f32, member_count: usize) -> ImSettingsLayout {
    let x0 = 14.0f32;
    let cw = (pw - 28.0).max(120.0);
    let y0 = 8.0f32;
    let title_h = 52.0f32;
    let n_show = member_count.min(7);
    let cells = n_show + 1;
    let rows = (cells + 3) / 4;
    let cell_w = cw / 4.0;
    let cell_h = 86.0f32;
    let grid_top = y0 + title_h;
    let mut member_cells = Vec::new();
    for i in 0..n_show {
        let col = i % 4;
        let row = i / 4;
        member_cells.push((x0 + col as f32 * cell_w, grid_top + row as f32 * cell_h, cell_w, cell_h));
    }
    let icol = n_show % 4;
    let irow = n_show / 4;
    let invite_cell = (x0 + icol as f32 * cell_w, grid_top + irow as f32 * cell_h, cell_w, cell_h);
    let after_grid = grid_top + rows as f32 * cell_h + 6.0;
    let share_row = (x0, after_grid, cw, 48.0);
    let c1_h = after_grid + 48.0 - y0;
    let c2_y = y0 + c1_h + 10.0;
    let card2 = (x0, c2_y, cw, 112.0);
    let mute_row = (x0, c2_y, cw, 56.0);
    let pin_row = (x0, c2_y + 56.0, cw, 56.0);
    let c3_y = c2_y + 112.0 + 10.0;
    let report_row = (x0, c3_y, cw, 54.0);
    let c4_y = c3_y + 54.0 + 10.0;
    let leave_row = (x0, c4_y, cw, 54.0);
    let total_h = c4_y + 54.0 + 16.0;
    ImSettingsLayout {
        card1: (x0, y0, cw, c1_h),
        title_h,
        member_cells,
        invite_cell,
        share_row,
        card2,
        mute_row,
        pin_row,
        report_row,
        leave_row,
        total_h,
    }
}

/// 群设置页滚动上限。
pub fn im_settings_total_h(pw: f32, member_count: usize) -> f32 {
    im_settings_layout(pw, member_count).total_h
}

fn im_panel_hit(im: &ImUi, chats: &[crate::feed::ChatEntry], px: f32, py: f32, pw: f32, ph: f32, mx: f32, my: f32) -> UiHit {
    let inside = |x: f32, y: f32, w: f32, h: f32| mx >= x && mx <= x + w && my >= y && my <= y + h;
    if im.view == 0 {
        if inside(im_list_search_rect(px, py, pw).0, im_list_search_rect(px, py, pw).1, im_list_search_rect(px, py, pw).2, im_list_search_rect(px, py, pw).3) {
            return UiHit::ImSearch;
        }
        let pr = im_list_plus_rect(px, py, pw);
        if inside(pr.0, pr.1, pr.2, pr.3) {
            return UiHit::ImPlus;
        }
        let y0 = py + IM_LIST_TOP_OFF;
        if my >= y0 && my <= py + ph - 6.0 {
            let raw = ((my - y0 + im.scroll.max(0.0)) / IM_ROW_H).floor() as usize;
            let list = im_filtered_indices(chats, im.search);
            if raw < list.len() {
                return UiHit::ImRow(list[raw]);
            }
        }
        return UiHit::SidePanel;
    }
    let Some(cur) = im.cur else { return UiHit::SidePanel; };
    let is_group = cur.conv_type == 2;
    if inside(im_header_back_rect(px, py).0, im_header_back_rect(px, py).1, im_header_back_rect(px, py).2, im_header_back_rect(px, py).3) {
        return UiHit::ImBack;
    }
    let po = im_header_popout_rect(px, py, pw);
    if inside(po.0, po.1, po.2, po.3) {
        return UiHit::ImPopout;
    }
    if !is_group {
        let mr = im_header_more_rect(px, py, pw);
        if inside(mr.0, mr.1, mr.2, mr.3) {
            return UiHit::ImMore;
        }
    }
    if is_group {
        for (i, r) in im_tab_rects(px, py, pw).iter().enumerate() {
            if inside(r.0, r.1, r.2, r.3) {
                return UiHit::ImTab(i as u8);
            }
        }
    }
    if is_group && im.tab == 3 {
        let content_top = py + IM_HEADER_H + IM_TABS_H;
        let content_h = (py + ph - content_top).max(1.0);
        if my < content_top {
            return UiHit::SidePanel;
        }
        let mc = im.members.len();
        let total = im_settings_total_h(pw, mc);
        let scroll = im.setting_scroll.clamp(0.0, (total - content_h).max(0.0));
        let ry = my - content_top + scroll;
        let lay = im_settings_layout(pw, mc);
        let to_panel = |r: (f32, f32, f32, f32)| (px + r.0, content_top + r.1 - scroll, r.2, r.3);
        let share = to_panel(lay.share_row);
        let mute = to_panel(lay.mute_row);
        let pin = to_panel(lay.pin_row);
        let report = to_panel(lay.report_row);
        let leave = to_panel(lay.leave_row);
        let title = to_panel((lay.card1.0, lay.card1.1, lay.card1.2, lay.title_h));
        if inside(share.0, share.1, share.2, share.3) {
            return UiHit::ImShareGroup;
        }
        if inside(mute.0, mute.1, mute.2, mute.3) {
            return UiHit::ImMuteToggle;
        }
        if inside(pin.0, pin.1, pin.2, pin.3) {
            return UiHit::ImPinToggle;
        }
        if inside(report.0, report.1, report.2, report.3) {
            return UiHit::ImReport;
        }
        if inside(leave.0, leave.1, leave.2, leave.3) {
            return UiHit::ImLeave;
        }
        if inside(title.0, title.1, title.2, title.3) {
            return UiHit::ImMembersMore;
        }
        let inv = to_panel(lay.invite_cell);
        if inside(inv.0, inv.1, inv.2, inv.3) {
            return UiHit::ImMemberInvite;
        }
        for c in &lay.member_cells {
            let r = to_panel(*c);
            if inside(r.0, r.1, r.2, r.3) {
                return UiHit::ImMembersMore;
            }
        }
        let _ = ry;
        return UiHit::SidePanel;
    }
    if is_group && (im.tab == 1 || im.tab == 2) {
        return UiHit::SidePanel;
    }
    if im.emoji_open && im.tab == 0 {
        if let Some(idx) = im_emoji_hit_index(im, px, py, pw, ph, mx, my) {
            return UiHit::ImEmojiCell(idx);
        }
        let ep = im_emoji_panel_rect(px, py, pw, ph);
        if inside(ep.0, ep.1, ep.2, ep.3) {
            return UiHit::ImEmojiPanel;
        }
    }
    // 聊天页输入栏
    let s = im_send_rect(px, py, pw, ph);
    if inside(s.0, s.1, s.2, s.3) {
        return UiHit::ImSend;
    }
    let e = im_emoji_rect(px, py, pw, ph);
    if inside(e.0, e.1, e.2, e.3) {
        return UiHit::ImEmoji;
    }
    let a = im_attach_rect(px, py, pw, ph);
    if inside(a.0, a.1, a.2, a.3) {
        return UiHit::ImAttach;
    }
    let ib = im_input_rect(px, py, pw, ph);
    if inside(ib.0, ib.1, ib.2, ib.3) {
        return UiHit::ImInput;
    }
    let (vx, vy, vw, vh) = im_chat_view(px, py, pw, ph, is_group);
    if mx >= vx && mx <= vx + vw && my >= vy && my <= vy + vh {
        if let Some(_e) = im.error {
            if im.msgs.is_empty() {
                return UiHit::ImRetry;
            }
        }
        let (rows, total) = im_chat_rows(im, pw);
        let max_scroll = (total - vh).max(0.0);
        let offset = max_scroll - im.scroll.clamp(0.0, max_scroll);
        for row in &rows {
            if row.is_time || row.is_notice {
                continue;
            }
            let Some(m) = im.msgs.get(row.idx) else { continue };
            let ry = vy + row.y - offset;
            if my < ry || my > ry + row.h {
                continue;
            }
            let by = ry + if row.show_name { IM_NAME_ROW_H } else { 0.0 };
            let (bx0, bx1) = if m.is_self {
                let r = px + pw - IM_CONTENT_R_PAD;
                (r - row.bubble_w, r)
            } else {
                let l = px + IM_CONTENT_L;
                (l, l + row.bubble_w)
            };
            if mx >= bx0 - 4.0 && mx <= bx1 + 4.0 && my >= by && my <= by + row.bubble_h {
                if m.kind == crate::feed::ImMsgKind::VideoCard && !m.item_id.is_empty() {
                    return UiHit::ImVideo(row.idx);
                }
                if m.kind == crate::feed::ImMsgKind::LiveCard && !m.room_id.is_empty() {
                    return UiHit::ImVideo(row.idx);
                }
                return UiHit::SidePanel;
            }
        }
    }
    UiHit::SidePanel
}

/// Compact native QR login panel: WebView2 stays hidden offscreen during normal QR scan.
/// Only when Douyin's official page asks for captcha/second verification does the modal expand
/// to 960 x 660 and show the official page body for the user to complete verification.
pub const LOGIN_HEADER_H: f32 = 52.0;
pub const LOGIN_FOOTER_H: f32 = 44.0;
pub const LOGIN_QR_CARD_W: f32 = 420.0;
pub const LOGIN_QR_CARD_H: f32 = 560.0;

pub fn login_modal_rect(cw: f32, ch: f32, verify: bool) -> (f32, f32, f32, f32) {
    let (want_w, want_h) = if verify { (960.0, 660.0) } else { (LOGIN_QR_CARD_W, LOGIN_QR_CARD_H) };
    let w = want_w.min((cw - 24.0).max(320.0));
    let h = want_h.min((ch - 24.0).max(300.0));
    ((cw - w) * 0.5, (ch - h) * 0.5, w, h)
}

/// WebView2 body rect (logical, relative to client area) inside the expanded verification modal.
pub fn login_web_rect(cw: f32, ch: f32, verify: bool) -> (f32, f32, f32, f32) {
    let (mx, my, mw, mh) = login_modal_rect(cw, ch, verify);
    (mx, my + LOGIN_HEADER_H, mw, (mh - LOGIN_HEADER_H - LOGIN_FOOTER_H).max(80.0))
}

pub fn login_close_rect(cw: f32, ch: f32, verify: bool) -> (f32, f32, f32, f32) {
    let (mx, my, mw, _) = login_modal_rect(cw, ch, verify);
    (mx + mw - 42.0, my + 6.0, 36.0, 36.0)
}

/// Compact QR card 中二维码白色方砖的位置（绘制与命中测试共用同一几何来源，避免偏差）。
pub fn login_qr_tile_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (mx, my, mw, mh) = login_modal_rect(cw, ch, false);
    let tile = ((mw - 96.0).min(mh - LOGIN_HEADER_H - 196.0)).clamp(140.0, 264.0);
    let tx = mx + (mw - tile) * 0.5;
    let ty = my + LOGIN_HEADER_H + 14.0;
    (tx, ty, tile, tile)
}

/// 登录二维码卡片底部「刷新二维码」胶囊按钮位置。
pub fn login_refresh_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (mx, my, mw, mh) = login_modal_rect(cw, ch, false);
    let (_, ty, _, tile) = login_qr_tile_rect(cw, ch);
    let bw = 168.0;
    let bh = 34.0;
    let by = (ty + tile + 58.0).min(my + mh - 80.0).max(ty + tile + 8.0);
    (mx + (mw - bw) * 0.5, by, bw, bh)
}

/// Account popup anchored under the top-right avatar (only when logged in).
pub fn account_menu_rect(cw: f32) -> (f32, f32, f32, f32) {
    let w = 220.0;
    (cw - WIN_BTN_COUNT as f32 * WIN_BTN_W - PIN_SLOT - 12.0 - w, TOP_H + 8.0, w, 104.0)
}

pub fn logout_btn_rect(cw: f32) -> (f32, f32, f32, f32) {
    let (mx, my, mw, mh) = account_menu_rect(cw);
    (mx + 12.0, my + mh - 44.0, mw - 24.0, 32.0)
}

/// Progress bar geometry: (x0, x1, cy) where cy is the stage-bottom line (bar bottom).
pub fn progress_geometry(cw: f32, ch: f32, fullscreen: bool, comments_open: bool) -> (f32, f32, f32) {
    let (sx, sy, sw, sh) = stage_rect_layout(cw, ch, fullscreen, comments_open);
    if !fullscreen && immersive_layout_ctx() {
        // Official immersive controls: progress line sits at the top edge of the full-width bar.
        (sx, sx + sw, sy + sh - CTRL_H + 1.5)
    } else {
        (sx, sx + sw, sy + sh - CTRL_H)
    }
}

pub struct ControlsLayout {
    pub bar_y: f32,
    pub cy: f32,
    pub play: (f32, f32, f32, f32),
    pub time_x: f32,
    pub danmaku_toggle: (f32, f32, f32, f32),
    pub input: (f32, f32, f32, f32),
    pub send: (f32, f32, f32, f32),
    pub auto: (f32, f32, f32, f32),
    pub clear: (f32, f32, f32, f32),
    pub smart: (f32, f32, f32, f32),
    pub speed: (f32, f32, f32, f32),
    pub qual: (f32, f32, f32, f32),
    pub pip: (f32, f32, f32, f32),
    pub vol: (f32, f32, f32, f32),
    pub fs: (f32, f32, f32, f32),
    pub slider_x0: f32,
    pub slider_x1: f32,
    pub slider_y: f32,
}

/// v1.0.89：字体大小三档（小 / 大 / 更大）。缩放因子放在 thread-local 中，
/// 渲染与命中计算都在 UI 线程串行执行：读取是一次 TLS 访问（无锁、零分配、无热路径开销）。
pub const FONT_LEVEL_FACTORS: [f32; 3] = [1.0, 1.15, 1.32];
/// 评论区头像大小三档系数（0=小 80%，1=标准 100% 默认，2=大 125%）。
pub const COMMENT_AVATAR_SCALES: [f32; 3] = [0.8, 1.0, 1.25];
pub const COMMENT_AVATAR_LABELS: [&str; 3] = ["80%", "100%", "125%"];
/// 右侧操作栏（作者头像/点赞/评论/收藏/分享等）大小三档系数（0=小 85%，1=标准 100% 默认，2=大 120%）。
pub const RAIL_ITEM_SCALES: [f32; 3] = [0.85, 1.0, 1.2];
pub const RAIL_ITEM_LABELS: [&str; 3] = ["85%", "100%", "120%"];

#[inline]
pub fn rail_item_scale_factor(level: u8) -> f32 {
    RAIL_ITEM_SCALES[(level as usize).min(2)]
}
pub const FONT_LEVEL_LABELS: [&str; 3] = ["小", "大", "更大"];
thread_local! {
    static FONT_SCALE: std::cell::Cell<f32> = std::cell::Cell::new(1.0);
}
#[inline]
pub fn font_scale() -> f32 {
    FONT_SCALE.with(|c| c.get())
}
#[inline]
pub fn font_level_scale(level: u8) -> f32 {
    FONT_LEVEL_FACTORS[(level as usize).min(2)]
}
#[inline]
fn set_font_scale(v: f32) {
    FONT_SCALE.with(|c| c.set(v.clamp(0.7, 1.5)));
}
/// RAII 守卫：进入作用域设置缩放，离开时恢复上一层（支持嵌套）。
pub struct FontScaleGuard(f32);
impl Drop for FontScaleGuard {
    fn drop(&mut self) {
        set_font_scale(self.0);
    }
}
#[inline]
pub fn font_scale_guard(scale: f32) -> FontScaleGuard {
    let prev = font_scale();
    set_font_scale(scale);
    FontScaleGuard(prev)
}
#[inline]
pub fn font_scope(level: u8) -> FontScaleGuard {
    let prev = font_scale();
    set_font_scale(font_level_scale(level));
    FontScaleGuard(prev)
}
/// 在指定字体档位下执行闭包（命中测试 / 布局计算用，保证与绘制同一套排版）。
#[inline]
pub fn with_font_scale<R>(level: u8, f: impl FnOnce() -> R) -> R {
    let _g = font_scope(level);
    f()
}

thread_local! {
    static COMMENT_AVATAR_SCALE: std::cell::Cell<f32> = std::cell::Cell::new(1.0);
}

#[inline]
pub fn comment_avatar_scale() -> f32 {
    COMMENT_AVATAR_SCALE.with(|c| c.get())
}

#[inline]
fn set_comment_avatar_scale(s: f32) {
    COMMENT_AVATAR_SCALE.with(|c| c.set(s.clamp(0.5, 1.8)));
}

pub struct CommentAvatarGuard(f32);
impl Drop for CommentAvatarGuard {
    fn drop(&mut self) {
        set_comment_avatar_scale(self.0);
    }
}

#[inline]
pub fn comment_avatar_scope(level: u8) -> CommentAvatarGuard {
    let prev = comment_avatar_scale();
    set_comment_avatar_scale(COMMENT_AVATAR_SCALES[(level as usize).min(2)]);
    CommentAvatarGuard(prev)
}

/// 评论布局/命中组合作用域：同时固定评论字体档位与评论头像档位，确保排版与点击几何一致。
#[inline]
pub fn with_comment_layout_scale<R>(font_level: u8, avatar_level: u8, f: impl FnOnce() -> R) -> R {
    let _fg = font_scope(font_level);
    let _ag = comment_avatar_scope(avatar_level);
    f()
}

/// 自绘输入框标识：用于把 IME 组字串、组字光标与候选窗锚定到唯一聚焦输入框。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InputFieldId {
    Search,
    Comment,
    Danmaku,
    MineSearch,
    FollowSearch,
    LiveInput,
    ImSearch,
    ImInput,
}

/// 当前聚焦输入框 caret 在逻辑 UI 坐标系中的位置（供 IMM 候选窗按物理像素锚定）。
#[derive(Clone, Copy, Debug)]
pub struct CaretAnchor {
    pub field: InputFieldId,
    pub x: f32,
    pub bottom: f32,
    pub top: f32,
    pub width: f32,
}

thread_local! {
    static CARET_ANCHOR: Cell<Option<CaretAnchor>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct InputCaretGeom {
    pub caret_x: f32,
    pub bar_top: f32,
    pub bar_h: f32,
    pub scroll_x: f32,
    pub caret_rel: f32,
    pub caret_u16: u32,
    pub inner_w: f32,
    pub box_x: f32,
}

impl<'a> UiModel<'a> {
    pub(crate) fn ime_for(&self, field: InputFieldId) -> Option<(&'a str, u32)> {
        if self.ime_field == Some(field) {
            Some((self.ime_comp, self.ime_cursor))
        } else {
            None
        }
    }
}

pub fn focused_caret_anchor() -> Option<CaretAnchor> {
    CARET_ANCHOR.with(|c| c.get())
}

/// 将 UTF-16 下标夹取并吸附到合法字符边界（避免落在代理对中间）。
pub(crate) fn snap_utf16_pos(s: &str, pos: u32) -> u32 {
    let mut u16_acc = 0u32;
    for c in s.chars() {
        if u16_acc >= pos {
            return u16_acc;
        }
        let next = u16_acc + c.len_utf16() as u32;
        if next > pos {
            return u16_acc;
        }
        u16_acc = next;
    }
    u16_acc
}

/// 输入框水平滚动偏移：文本短时偏移为 0；caret 越过右边界后让文本左移，保证 caret 始终可见。
pub(crate) fn input_scroll_x(caret_rel: f32, inner_w: f32) -> f32 {
    if inner_w <= 0.0 || caret_rel <= inner_w {
        0.0
    } else {
        caret_rel - inner_w
    }
}

pub(crate) fn est_text_w(s: &str, size: f32) -> f32 {
    est_text_w_raw(s, size * font_scale())
}

fn est_text_w_raw(s: &str, size: f32) -> f32 {
    let mut w = 0.0;
    for c in s.chars() {
        w += if (c as u32) < 0x2E80 { size * 0.56 } else { size };
    }
    w
}

/// D17：单行文本超宽时按估算字宽截断并追加「…」（图文页顶部搜索框显示作品标题用）。
fn fit_text_ellipsis(s: &str, size: f32, max_w: f32) -> String {
    let size = size * font_scale();
    if est_text_w_raw(s, size) <= max_w {
        return s.to_string();
    }
    let ell_w = size;
    let mut out = String::new();
    let mut w = 0.0f32;
    for c in s.chars() {
        let cw = if (c as u32) < 0x2E80 { size * 0.56 } else { size };
        if w + cw + ell_w > max_w {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

/// 猜你想搜命中判断：词条包含输入 / 输入包含词条 / 词条首个单词是输入的前缀（忽略大小写）。
fn guess_word_matched(kw_lower: &str, word: &str) -> bool {
    if kw_lower.is_empty() {
        return false;
    }
    let wl = word.to_lowercase();
    if wl.contains(kw_lower) || kw_lower.contains(&wl) {
        return true;
    }
    let tok = wl.split_whitespace().next().unwrap_or("");
    tok.chars().count() >= 2 && kw_lower.starts_with(tok)
}

/// Control strip geometry. The strip overlays the bottom 48px *inside* the rounded stage,
/// matching official Douyin 8.8.1: play + padded time + two 弹 buttons + rounded danmaku
/// input on the left, switches + 智能 + 倍速 + settings/pip/volume/fullscreen on the right.
pub fn controls_layout(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, quality: &str, speed: &str) -> ControlsLayout {
    // `quality` 是控制条画质按钮（智能 / 固定档位名）的文字，按钮宽度随文字自适应。
    let _ = speed;
    let (sx, sy, sw, sh) = stage_rect_layout(cw, ch, fullscreen, comments_open);
    let bar_y = sy + sh - CTRL_H;
    let cy = bar_y + CTRL_H * 0.5;
    let right = sx + sw;
    // Right icon group, fixed 38px center spacing.
    let fs_cx = right - 32.0;
    let fs = (fs_cx - 12.0, cy - 12.0, 24.0, 24.0);
    let vol_cx = fs_cx - 38.0;
    let vol = (vol_cx - 12.0, cy - 12.0, 24.0, 24.0);
    let pip_cx = vol_cx - 38.0;
    let pip = (pip_cx - 11.0, cy - 11.0, 22.0, 22.0);
    let qual_cx = pip_cx - 38.0;
    let qual = (qual_cx - 11.0, cy - 11.0, 22.0, 22.0);
    let sw_w = 34.0;
    let speed_r = (qual_cx - 20.0 - sw_w, cy - 15.0, sw_w, 30.0);
    let smart_w = (est_text_w(quality, 13.0) + 16.0).max(30.0);
    let smart = (speed_r.0 - 12.0 - smart_w, cy - 15.0, smart_w, 30.0);
    let toggle_w = 64.0;
    let clear = (smart.0 - 12.0 - toggle_w, cy - 15.0, toggle_w, 30.0);
    let auto = (clear.0 - 10.0 - toggle_w, cy - 15.0, toggle_w, 30.0);
    let right_start = auto.0;

    let play = (sx + 8.0, bar_y + 6.0, 36.0, 36.0);
    let time_x = sx + 48.0;
    let danmaku_toggle = (sx + 150.0, bar_y + 6.0, 68.0, 36.0);
    let in_x = sx + 224.0;
    let in_w = (right_start - 14.0 - in_x).clamp(120.0, 620.0);
    let input = (in_x, bar_y + 8.0, in_w, 32.0);
    let send = (in_x + in_w - 68.0, bar_y + 9.0, 66.0, 30.0);

    let pop_x = vol_cx - 48.0;
    let pop_y = bar_y - 8.0 - 32.0;
    let slider_x0 = pop_x + 13.0;
    let slider_x1 = slider_x0 + 70.0;
    let slider_y = pop_y + 16.0;
    ControlsLayout {
        bar_y,
        cy,
        play,
        time_x,
        danmaku_toggle,
        input,
        send,
        auto,
        clear,
        smart,
        speed: speed_r,
        qual,
        pip,
        vol,
        fs,
        slider_x0,
        slider_x1,
        slider_y,
    }
}

pub fn quality_menu_geometry(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, quality: &str, speed: &str, count: usize) -> (f32, f32, f32, f32) {
    let l = controls_layout(cw, ch, fullscreen, comments_open, quality, speed);
    let mw = 168.0f32;
    let mh = 12.0 + count as f32 * 36.0;
    let mx = (l.smart.0 + l.smart.2 + 10.0 - mw).clamp(8.0, (cw - mw - 8.0).max(8.0));
    let my = l.bar_y - 6.0 - mh;
    (mx, my, mw, mh)
}

pub fn quality_option_rect(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, quality: &str, speed: &str, count: usize, idx: usize) -> (f32, f32, f32, f32) {
    let (mx, my, mw, _) = quality_menu_geometry(cw, ch, fullscreen, comments_open, quality, speed, count);
    (mx, my + 6.0 + idx as f32 * 36.0, mw, 36.0)
}

/// v1.0.92：音量悬浮触发展开区 —— 只覆盖音量喇叭按钮本体（含 2px 余量），
/// 不再覆盖左侧的小窗按钮；滑条浮层展开后由 `volume_popup_hover` 保持。
pub fn volume_hover_trigger(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, quality: &str, speed: &str, mx: f32, my: f32) -> bool {
    let l = controls_layout(cw, ch, fullscreen, comments_open, quality, speed);
    mx >= l.vol.0 - 2.0 && mx <= l.vol.0 + l.vol.2 + 2.0 && my >= l.vol.1 - 2.0 && my <= l.vol.1 + l.vol.3 + 2.0
}

/// 音量滑条浮层展开后的保持区域：滑条浮层面板本身 + 喇叭按钮正上方的竖向连接带（不含小窗按钮）。
pub fn volume_popup_hover(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, quality: &str, speed: &str, mx: f32, my: f32) -> bool {
    let l = controls_layout(cw, ch, fullscreen, comments_open, quality, speed);
    let in_pop = mx >= l.vol.0 - 36.0 && mx <= l.vol.0 + 60.0 && my >= l.bar_y - 40.0 && my <= l.bar_y - 8.0;
    let stem_x0 = l.vol.0 - 2.0;
    let stem_x1 = l.vol.0 + l.vol.2 + 2.0;
    let in_stem = mx >= stem_x0 && mx <= stem_x1 && my >= l.bar_y - 42.0 && my <= l.vol.1 + l.vol.3 + 2.0;
    in_pop || in_stem
}


pub fn volume_from_x(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, quality: &str, speed: &str, mx: f32) -> f32 {
    let l = controls_layout(cw, ch, fullscreen, comments_open, quality, speed);
    ((mx - l.slider_x0) / (l.slider_x1 - l.slider_x0)).clamp(0.0, 1.0)
}

pub fn center_button_rect(cw: f32, ch: f32, fullscreen: bool, comments_open: bool) -> (f32, f32, f32, f32) {
    let (sx, sy, sw, sh) = stage_rect_layout(cw, ch, fullscreen, comments_open);
    (sx + sw * 0.5 - 48.0, sy + sh * 0.5 + 28.0, 96.0, 36.0)
}

pub struct RailLayout {
    pub avatar: (f32, f32), // center
    pub like: (f32, f32),   // glyph center
    pub comment: Option<(f32, f32)>,
    pub collect: (f32, f32),
    pub share: (f32, f32),
    pub listen: (f32, f32), // headphone glyph center; label sits 37px below
    pub more: (f32, f32),   // ellipsis center
    pub scale: f32,
}

pub fn rail_layout(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, rail_level: u8) -> RailLayout {
    let rs = rail_item_scale_factor(rail_level);
    let (sx, sy, sw, sh) = stage_rect_layout(cw, ch, fullscreen, comments_open);
    // Reference geometry (official 8.8.1 client @125%, stage 1616x910 logical):
    // rail center sits 46px inside the stage's right edge and every item is anchored
    // bottom-up from the stage bottom with generous spacing.
    let cx = (sx + sw - 46.0).max(sx + 46.0);
    let sb = sy + sh - CTRL_H - 0.4;
    let h_eff = (sb - sy).max(1.0);
    let k = (h_eff / 910.0).clamp(0.72, 1.12);
    // 自适应垂直排布：标准档（rs=1）在空间充足时与原公式 sb - off*k 完全恒等；
    // 放大档或窗口较矮导致顶部头像超出安全区时，围绕底部 more 等比压缩间距，保证不顶穿舞台顶。
    let more_y = sb - 38.0 * k * rs;
    let min_cy = sy + 34.0 + 23.0 * rs;
    let span_top = (more_y - (sb - 515.0 * k * rs)).max(1.0);
    let avail = (more_y - min_cy).max(90.0);
    let fit = (avail / span_top).clamp(0.42, 1.0);
    let y_at = |off: f32| more_y - (off - 38.0) * k * rs * fit;
    let avatar = (cx, y_at(515.0));
    let like = (cx, y_at(440.0));
    let comment = Some((cx, y_at(359.0)));
    let collect = (cx, y_at(274.0));
    let share = (cx, y_at(192.0));
    let listen = (cx, y_at(111.0));
    let more = (cx, y_at(38.0));
    RailLayout { avatar, like, comment, collect, share, listen, more, scale: rs }
}

/// 图文作品播放页右 rail（D17）。
/// 1.1.12：与视频播放页统一尺寸（头像 23 / 图标 30 / 计数 16，按舞台高度 k 与 rail 档位 rs 等比缩放，
/// 矮窗口自动压缩间距）；仅因图文页没有「听抖音」，整列相对视频页少占一格、逐项下移一档，
/// 保持与视频页相同的项间距，避免多出空洞。
pub fn image_rail_layout(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, rail_level: u8) -> RailLayout {
    let rs = rail_item_scale_factor(rail_level);
    let (sx, sy, sw, sh) = stage_rect_layout(cw, ch, fullscreen, comments_open);
    let cx = (sx + sw - 46.0).max(sx + 46.0);
    let sb = sy + sh - CTRL_H - 0.4;
    let h_eff = (sb - sy).max(1.0);
    let k = (h_eff / 910.0).clamp(0.72, 1.12);
    let more_y = sb - 38.0 * k * rs;
    let min_cy = sy + 34.0 + 23.0 * rs;
    let span_top = (more_y - (sb - 440.0 * k * rs)).max(1.0);
    let avail = (more_y - min_cy).max(90.0);
    let fit = (avail / span_top).clamp(0.42, 1.0);
    let y_at = |off: f32| more_y - (off - 38.0) * k * rs * fit;
    RailLayout {
        avatar: (cx, y_at(440.0)),
        like: (cx, y_at(359.0)),
        comment: Some((cx, y_at(274.0))),
        collect: (cx, y_at(192.0)),
        share: (cx, y_at(111.0)),
        listen: (cx, y_at(0.0)), // 图文页无「听抖音」，仅占位
        more: (cx, y_at(38.0)),
        scale: rs,
    }
}

/// 右侧 rail 关注加号徽标的圆心与半径（绘制、hover、点击共用同一几何，且保证下缘不侵入点赞热区槽位）。
/// 1.1.12：图文页与视频页统一徽标尺寸（偏移 22.5、半径 14.5，均按 rail 档位缩放），不再区分紧凑版。
pub fn rail_follow_badge(r: &RailLayout, _imode: bool) -> (f32, f32, f32) {
    let rs = r.scale;
    let bcy = r.avatar.1 + 22.5 * rs;
    let like_y = r.like.1;
    let fr = (14.5 * rs).min(((like_y - bcy) * 0.5 - 2.0).max(6.0));
    (r.avatar.0, bcy, fr)
}

/// 右侧 rail 五个功能项（点赞/评论/收藏/分享/更多）的可点与 hover 共用矩形热区。
/// 相邻按钮以中心连线中点划分槽位（「听抖音」也参与槽位切分），因此任意档位和窗口高度下热区两两绝不重叠。
pub fn rail_action_rects(r: &RailLayout, imode: bool) -> [(UiHit, (f32, f32, f32, f32)); 5] {
    let rs = r.scale;
    let (bcx, bcy, fr) = rail_follow_badge(r, imode);
    let _ = (bcx, bcy);
    let like_y = r.like.1;
    // 从上到下排列的槽位参考点（None 表示「听抖音」占位槽，不生成独立按钮但分隔上下热区）
    let mut slots: Vec<(Option<UiHit>, f32)> = Vec::with_capacity(6);
    slots.push((Some(UiHit::Like), r.like.1));
    if let Some(c) = r.comment {
        slots.push((Some(UiHit::CommentIcon), c.1));
    }
    slots.push((Some(UiHit::Collect), r.collect.1));
    slots.push((Some(UiHit::Share), r.share.1));
    if !imode {
        slots.push((None, r.listen.1));
    }
    slots.push((Some(UiHit::More), r.more.1));
    let n = slots.len();
    let mut out = [(UiHit::Like, (0.0, 0.0, 0.0, 0.0)); 5];
    let mut oi = 0usize;
    let w = (48.0 * rs.clamp(0.85, 1.2)).clamp(36.0, 60.0);
    for i in 0..n {
        let Some(h) = slots[i].0 else { continue };
        let cy = slots[i].1;
        let up = if i == 0 {
            (bcy + fr).min(cy - 10.0 * rs)
        } else {
            (slots[i - 1].1 + cy) * 0.5
        };
        let down = if i + 1 == n {
            cy + 50.0 * rs
        } else {
            (cy + slots[i + 1].1) * 0.5
        };
        let mut top = (cy - 24.0 * rs).max(up);
        let mut bot = (cy + 50.0 * rs).min(down);
        if bot - top < 10.0 {
            top = up;
            bot = (up + (down - up).max(10.0)).min(down);
        }
        out[oi] = (h, (r.like.0 - w * 0.5, top, w, (bot - top).max(8.0)));
        oi += 1;
    }
    let _ = like_y;
    debug_assert_eq!(oi, 5);
    out
}
#[inline]
fn r_like_dist(r: &RailLayout) -> f32 {
    (r.like.1 - r.avatar.1).abs()
}


/// 图文作品精简控制条（D17）：左 ⏸/▶，右「≡ 顺序连播 / 清屏开关 / 画中画 / 音量 / 全屏」；
/// 无进度条、时间、弹幕输入、智能、倍速、画质、设置。fs/vol 与标准控制条同坐标（音量滑杆几何复用）。
pub struct ImgControls {
    pub bar_y: f32,
    pub cy: f32,
    pub play: (f32, f32, f32, f32),
    pub order: (f32, f32, f32, f32),
    pub clear: (f32, f32, f32, f32),
    pub pip: (f32, f32, f32, f32),
    pub vol: (f32, f32, f32, f32),
    pub fs: (f32, f32, f32, f32),
    pub slider_x0: f32,
    pub slider_x1: f32,
    pub slider_y: f32,
}

pub fn image_controls_layout(cw: f32, ch: f32, fullscreen: bool, comments_open: bool) -> ImgControls {
    let (sx, sy, sw, sh) = stage_rect_layout(cw, ch, fullscreen, comments_open);
    let bar_y = sy + sh - CTRL_H;
    let cy = bar_y + CTRL_H * 0.5;
    let right = sx + sw;
    let fs_cx = right - 32.0;
    let fs = (fs_cx - 12.0, cy - 12.0, 24.0, 24.0);
    let vol_cx = fs_cx - 38.0;
    let vol = (vol_cx - 12.0, cy - 12.0, 24.0, 24.0);
    let pip_cx = vol_cx - 38.0;
    let pip = (pip_cx - 11.0, cy - 11.0, 22.0, 22.0);
    let clear_w = 30.0 + 4.0 + 28.0;
    let clear = (pip_cx - 28.0 - clear_w, cy - 15.0, clear_w, 30.0);
    let order_w = 22.0 + 56.0;
    let order = (clear.0 - 14.0 - order_w, cy - 15.0, order_w, 30.0);
    let play = (sx + 8.0, bar_y + 6.0, 36.0, 36.0);
    let pop_x = vol_cx - 48.0;
    let pop_y = bar_y - 8.0 - 32.0;
    let slider_x0 = pop_x + 13.0;
    let slider_x1 = slider_x0 + 70.0;
    let slider_y = pop_y + 16.0;
    ImgControls { bar_y, cy, play, order, clear, pip, vol, fs, slider_x0, slider_x1, slider_y }
}

/// D17+：图文作品左右翻页圆钮几何（位于舞台两侧中部）。
/// 1.1.12：圆钮基准半径 18→23（直径 46，大一号），并与右 rail 同源按舞台可用高度等比缩放
/// （h_eff/910，夹在 [0.75, 1.12]：720p 约 38px、2560×1380 约 52px、更小窗口不低于 35px），
/// 圆底、chevron、线宽与命中区都由同一半径派生，窗口缩放时同步自适应。
/// 垂直：圆心 y = sy + (bar_y - sy) * 0.477；
/// 水平：左圆心距舞台左缘 clamp(sw*0.089, 56, 132)；右圆心对称但额外避让舞台内右 rail，
/// 故右侧缩进至少 104px。返回 (左, 右) 命中矩形：圆 + 5px 外扩（随缩放同步）。
pub const IMG_ARROW_R: f32 = 23.0;
pub fn image_arrow_scale(cw: f32, ch: f32, fullscreen: bool, comments_open: bool) -> f32 {
    let (_sx, _sy, _sw, sh) = stage_rect_layout(cw, ch, fullscreen, comments_open);
    ((sh - CTRL_H).max(1.0) / 910.0).clamp(0.75, 1.12)
}
/// 翻页圆钮 (左圆心, 右圆心, 半径)，绘制与命中同源。
pub fn image_arrows_geom(cw: f32, ch: f32, fullscreen: bool, comments_open: bool) -> ((f32, f32), (f32, f32), f32) {
    let (sx, sy, sw, sh) = stage_rect_layout(cw, ch, fullscreen, comments_open);
    let bar_y = sy + sh - CTRL_H;
    let cy = sy + (bar_y - sy).max(1.0) * 0.477;
    let inset_l = (sw * 0.089).clamp(56.0, 132.0);
    let inset_r = (sw * 0.089).clamp(56.0, 132.0).max(104.0);
    let lx = sx + inset_l;
    let rx = sx + sw - inset_r;
    let r = IMG_ARROW_R * image_arrow_scale(cw, ch, fullscreen, comments_open);
    ((lx, cy), (rx, cy), r)
}
pub fn image_arrows_rects(cw: f32, ch: f32, fullscreen: bool, comments_open: bool) -> ((f32, f32, f32, f32), (f32, f32, f32, f32)) {
    let ((lx, ly), (rx, ry), r) = image_arrows_geom(cw, ch, fullscreen, comments_open);
    let hs = r * 2.0 + 10.0;
    ((lx - hs * 0.5, ly - hs * 0.5, hs, hs), (rx - hs * 0.5, ry - hs * 0.5, hs, hs))
}

/// D17+：翻页圆钮圆心（绘制与命中同源）。
pub fn image_arrows_centers(cw: f32, ch: f32, fullscreen: bool, comments_open: bool) -> ((f32, f32), (f32, f32)) {
    let (l, r, _) = image_arrows_geom(cw, ch, fullscreen, comments_open);
    (l, r)
}

/// Right gutter previous/next capsule hit rects: (up, down). Mirrors the drawing geometry.
pub fn rail_nav_rects(cw: f32, ch: f32, fullscreen: bool, comments_open: bool) -> Option<((f32, f32, f32, f32), (f32, f32, f32, f32))> {
    if fullscreen || comments_open {
        return None;
    }
    let imm = immersive_layout_ctx();
    let (sx, sy, sw, sh) = stage_rect_layout(cw, ch, fullscreen, comments_open);
    let gutter_w = cw - (sx + sw);
    let sb = sy + sh - CTRL_H - 0.4;
    let k = ((sb - sy).max(1.0) / 910.0).clamp(0.72, 1.12);
    if imm {
        // 1.0.34 immersive: capsule floats on the right gradient gutter at the rail column.
        let cx = if gutter_w < 44.0 { (sx + sw - 46.0).max(sx + 46.0) } else { sx + sw + gutter_w * 0.5 };
        let cy = sb - 760.0 * k;
        Some(((cx - 18.0, cy - 46.0, 36.0, 44.0), (cx - 18.0, cy - 2.0, 36.0, 44.0)))
    } else {
        // Legacy main UI: capsule lives in the right gutter; hidden when the gutter is too narrow.
        if gutter_w < 44.0 {
            return None;
        }
        let cx = sx + sw + gutter_w * 0.5;
        let cy = sb - 424.0 * k;
        Some(((cx - 18.0, cy - 40.0, 36.0, 40.0), (cx - 18.0, cy, 36.0, 40.0)))
    }
}

/// 1:1 复刻（D17）：图文作品页右 rail 列上的上/下一个胶囊（评论抽屉展开时仍保留在舞台右缘）。
/// 参考 790 高窗口：胶囊 36×66，中心位于头像中心上方 83px；按舞台高 k 缩放高度/间距，宽度固定 36。
pub fn image_nav_rects(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, rail_level: u8) -> Option<((f32, f32, f32, f32), (f32, f32, f32, f32))> {
    if fullscreen {
        return None;
    }
    let rail = image_rail_layout(cw, ch, fullscreen, comments_open, rail_level);
    let (_sx, sy, _sw, sh) = stage_rect_layout(cw, ch, fullscreen, comments_open);
    let sb = sy + sh - CTRL_H - 0.4;
    let k = ((sb - sy).max(1.0) / 910.0).clamp(0.72, 1.12);
    let cx = rail.avatar.0;
    let cy = rail.avatar.1 - 108.0 * k;
    let hh = 43.0 * k;
    Some(((cx - 18.0, cy - hh, 36.0, hh), (cx - 18.0, cy, 36.0, hh)))
}

/// 上下切换胶囊统一入口：
/// - 沉浸式详情页 + 评论抽屉展开：胶囊停在舞台右缘 rail 列（宽 36，高 66k，中心在头像上方 83k），
///   图文页与视频页共用同一紧凑样式（D17：官方图文页实测，抽屉展开时胶囊仍可见）；
/// - 其余情况：图文页用紧凑胶囊，否则沿用原 rail_nav_rects。
pub fn immersive_rail_capsule(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, image_post: bool, rail_level: u8) -> Option<((f32, f32, f32, f32), (f32, f32, f32, f32))> {
    if fullscreen || !comments_open || !immersive_layout_ctx() {
        return None;
    }
    let rail = if image_post {
        image_rail_layout(cw, ch, fullscreen, comments_open, rail_level)
    } else {
        rail_layout(cw, ch, fullscreen, comments_open, rail_level)
    };
    let (_sx, sy, _sw, sh) = stage_rect_layout(cw, ch, fullscreen, comments_open);
    let sb = sy + sh - CTRL_H - 0.4;
    let k = ((sb - sy).max(1.0) / 910.0).clamp(0.72, 1.12);
    let cx = rail.avatar.0;
    let cy = rail.avatar.1 - 108.0 * k;
    let hh = 43.0 * k;
    Some(((cx - 18.0, cy - hh, 36.0, hh), (cx - 18.0, cy, 36.0, hh)))
}

pub fn nav_capsule_rects(cw: f32, ch: f32, fullscreen: bool, comments_open: bool, image_post: bool, rail_level: u8) -> Option<((f32, f32, f32, f32), (f32, f32, f32, f32))> {
    if fullscreen {
        return None;
    }
    if let Some(r) = immersive_rail_capsule(cw, ch, fullscreen, comments_open, image_post, rail_level) {
        return Some(r);
    }
    if image_post {
        image_nav_rects(cw, ch, fullscreen, comments_open, rail_level)
    } else {
        rail_nav_rects(cw, ch, fullscreen, comments_open)
    }
}

// ------------------------------------------------------------------ M8 geometry: context menu / share panel / mine page

pub const CTX_MENU_ITEMS: [&str; 7] = ["不感兴趣", "举报", "下载视频", "复制链接", "自动重播", "清屏", "性能监测"];
/// 直播间右键菜单：与主播放器右键菜单共用同一套浮层绘制/命中/关闭逻辑，仅「性能监测」一项，
/// 开关状态与设置中心 / 主播放器右键菜单共用 perf_hud_on（prefs.perf_hud）。
pub const LIVE_CTX_MENU_ITEMS: [&str; 1] = ["性能监测"];
pub const CTX_MENU_W: f32 = 188.0;
pub const CTX_MENU_ROW_H: f32 = 40.0;
pub const CTX_MENU_PAD: f32 = 6.0;

pub fn ctx_menu_rect_n(cw: f32, ch: f32, pos: (f32, f32), count: usize) -> (f32, f32, f32, f32) {
    let h = CTX_MENU_PAD * 2.0 + count as f32 * CTX_MENU_ROW_H;
    let x = pos.0.min(cw - CTX_MENU_W - 8.0).max(8.0);
    let y = pos.1.min(ch - h - 8.0).max(8.0);
    (x, y, CTX_MENU_W, h)
}
pub fn ctx_menu_rect(cw: f32, ch: f32, pos: (f32, f32)) -> (f32, f32, f32, f32) {
    ctx_menu_rect_n(cw, ch, pos, CTX_MENU_ITEMS.len())
}

pub fn ctx_menu_item_rect_n(cw: f32, ch: f32, pos: (f32, f32), count: usize, i: usize) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = ctx_menu_rect_n(cw, ch, pos, count);
    (x + 6.0, y + CTX_MENU_PAD + i as f32 * CTX_MENU_ROW_H, w - 12.0, CTX_MENU_ROW_H)
}
pub fn ctx_menu_item_rect(cw: f32, ch: f32, pos: (f32, f32), i: usize) -> (f32, f32, f32, f32) {
    ctx_menu_item_rect_n(cw, ch, pos, CTX_MENU_ITEMS.len(), i)
}

pub const SHARE_PANEL_W: f32 = 360.0;
pub const SHARE_PANEL_H: f32 = 380.0;

pub fn share_panel_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    ((cw - SHARE_PANEL_W) * 0.5, (ch - SHARE_PANEL_H) * 0.5, SHARE_PANEL_W, SHARE_PANEL_H)
}
pub fn share_close_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = share_panel_rect(cw, ch);
    (x + w - 16.0 - 28.0, y + 10.0, 28.0, 28.0)
}
pub fn share_copy_link_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (x, y, _, _) = share_panel_rect(cw, ch);
    (x + 24.0, y + 306.0, 150.0, 38.0)
}
pub fn share_copy_token_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = share_panel_rect(cw, ch);
    (x + w - 24.0 - 150.0, y + 306.0, 150.0, 38.0)
}

pub const MINE_ROW_H: f32 = 84.0;

// ---------------------------------------------------------------- P0：官方个人主页几何
pub const MINE_TAB_COUNT: usize = 7;
pub const MINE_TAB_LABELS: [&str; MINE_TAB_COUNT] = ["作品", "推荐", "喜欢", "收藏", "观看历史", "稍后再看", "我的预约"];
pub const MINE_TAB_LOCKED: [bool; MINE_TAB_COUNT] = [false, false, true, true, true, true, true];
pub const MINE_TAB_WIDTHS: [f32; MINE_TAB_COUNT] = [92.0, 68.0, 84.0, 84.0, 118.0, 118.0, 118.0];
pub const MINE_SUBTABS: [&str; 4] = ["用户", "视频", "影综", "直播"];
pub const MINE_SORT_OPTS: [&str; 3] = ["默认排序", "最多点赞", "最新发布"];
pub const MINE_HEADER_H: f32 = 96.0;
pub const MINE_PAD_X: f32 = 36.0;
pub const MINE_TABS_Y: f32 = 98.0;
pub const MINE_TOOLBAR_Y: f32 = 142.0;
pub const MINE_VIEWPORT_Y: f32 = 184.0;
pub const MINE_GROUP_H: f32 = 26.0;
pub const MINE_GRID_GAP: f32 = 12.0;

pub fn mine_close_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (sx, sy, sw, _) = stage_rect(cw, ch, false, false);
    (sx + sw - 14.0 - 30.0, sy + 10.0, 30.0, 30.0)
}

pub fn mine_tab_rect(cw: f32, ch: f32, i: usize) -> (f32, f32, f32, f32) {
    let (sx, sy, _, _) = stage_rect(cw, ch, false, false);
    let mut x = sx + MINE_PAD_X;
    for k in 0..i.min(MINE_TAB_COUNT - 1) {
        x += MINE_TAB_WIDTHS[k] + 4.0;
    }
    (x, sy + MINE_TABS_Y, MINE_TAB_WIDTHS[i.min(MINE_TAB_COUNT - 1)], 34.0)
}

pub fn mine_batch_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (sx, sy, sw, _) = stage_rect(cw, ch, false, false);
    (sx + sw - MINE_PAD_X - 78.0, sy + MINE_TABS_Y + 2.0, 78.0, 30.0)
}

pub fn mine_subtab_rect(cw: f32, ch: f32, i: usize) -> (f32, f32, f32, f32) {
    let (sx, sy, _, _) = stage_rect(cw, ch, false, false);
    let w = 54.0;
    (sx + MINE_PAD_X + i as f32 * (w + 4.0), sy + MINE_TOOLBAR_Y, w, 30.0)
}

pub fn mine_view_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (sx, sy, sw, _) = stage_rect(cw, ch, false, false);
    (sx + sw - MINE_PAD_X - 30.0, sy + MINE_TOOLBAR_Y, 30.0, 30.0)
}

pub fn mine_sort_button_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (vx, vy, _, vh) = mine_view_rect(cw, ch);
    (vx - 8.0 - 66.0, vy, 66.0, vh)
}

pub fn mine_search_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (bx, by, _, bh) = mine_sort_button_rect(cw, ch);
    (bx - 10.0 - 196.0, by, 196.0, bh)
}

pub fn mine_search_clear_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (x, y, w, h) = mine_search_rect(cw, ch);
    (x + w - 28.0, y + 3.0, 24.0, h - 6.0)
}

pub fn mine_sort_opt_rect(cw: f32, ch: f32, i: usize) -> (f32, f32, f32, f32) {
    let (bx, by, bw, _) = mine_sort_button_rect(cw, ch);
    (bx - 6.0, by + 34.0 + i as f32 * 34.0, bw + 12.0, 34.0)
}

pub fn mine_save_toggle_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (sx, sy, sw, _) = stage_rect(cw, ch, false, false);
    (sx + sw - MINE_PAD_X - 116.0, sy + 62.0, 116.0, 28.0)
}

pub fn mine_batch_bar_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (sx, sy, sw, sh) = stage_rect(cw, ch, false, false);
    (sx, sy + sh - 48.0, sw, 48.0)
}
pub fn mine_batch_done_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (sx, sy, sw, _) = stage_rect(cw, ch, false, false);
    (sx + sw - MINE_PAD_X - 70.0, sy + (ch - TOP_H - BOTTOM_MARGIN) - 41.0, 70.0, 34.0)
}
pub fn mine_batch_remove_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (dx, dy, _, dh) = mine_batch_done_rect(cw, ch);
    (dx - 8.0 - 78.0, dy, 78.0, dh)
}
pub fn mine_batch_all_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (sx, sy, _, _) = stage_rect(cw, ch, false, false);
    (sx + MINE_PAD_X, sy + (ch - TOP_H - BOTTOM_MARGIN) - 39.0, 84.0, 30.0)
}

/// 网格/列表内容视口（不含资料头、Tab、工具栏；内部顶部 26px 为「今天」分组头）。
pub fn mine_list_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (sx, sy, sw, sh) = stage_rect(cw, ch, false, false);
    (sx, sy + MINE_VIEWPORT_Y, sw, (sh - MINE_VIEWPORT_Y).max(1.0))
}

pub fn mine_grid_cols(cw: f32) -> usize {
    let (_, _, sw, _) = stage_rect(cw, 720.0, false, false);
    let content_w = (sw - MINE_PAD_X * 2.0).max(120.0);
    let cols = ((content_w + MINE_GRID_GAP) / (150.0 + MINE_GRID_GAP)).floor() as usize;
    cols.clamp(2, 6)
}

pub fn mine_grid_metrics(cw: f32, ch: f32) -> (f32, f32, f32, f32, usize, f32, f32, f32) {
    let (sx, sy, sw, sh) = stage_rect(cw, ch, false, false);
    let content_w = (sw - MINE_PAD_X * 2.0).max(120.0);
    let cols = mine_grid_cols(cw);
    let card_w = ((content_w - (cols as f32 - 1.0) * MINE_GRID_GAP) / cols as f32).max(40.0);
    let cover_h = card_w * 4.0 / 3.0;
    let row_h = cover_h + 48.0;
    let viewport_h = (sh - MINE_VIEWPORT_Y).max(1.0);
    (sx + MINE_PAD_X, sy + MINE_VIEWPORT_Y, content_w, viewport_h, cols, card_w, cover_h, row_h)
}

pub fn mine_grid_content_height(cw: f32, ch: f32, count: usize) -> f32 {
    let (_, _, _, _, cols, _, _, row_h) = mine_grid_metrics(cw, ch);
    let rows = (count + cols - 1) / cols.max(1);
    MINE_GROUP_H + rows as f32 * row_h + 52.0
}

pub fn mine_list_content_height(count: usize) -> f32 {
    MINE_GROUP_H + count as f32 * 86.0 + 52.0
}

pub fn mine_max_scroll(cw: f32, ch: f32, count: usize, view_list: bool) -> f32 {
    let (_, _, _, vh, _, _, _, _) = mine_grid_metrics(cw, ch);
    let content_h = if view_list {
        mine_list_content_height(count)
    } else {
        mine_grid_content_height(cw, ch, count)
    };
    (content_h - vh).max(0.0)
}

/// 网格卡片（返回 x, y, w, 封面高, 行高）；y 为卡片顶部（含滚动偏移）。
pub fn mine_grid_item_rect(cw: f32, ch: f32, idx: usize, scroll: f32) -> (f32, f32, f32, f32, f32) {
    let (gx, gy, _, _, cols, card_w, cover_h, row_h) = mine_grid_metrics(cw, ch);
    let row = idx / cols.max(1);
    let col = idx % cols.max(1);
    let x = gx + col as f32 * (card_w + MINE_GRID_GAP);
    let y = gy + MINE_GROUP_H - scroll + row as f32 * row_h;
    (x, y, card_w, cover_h, row_h)
}

pub fn mine_list_item_rect(cw: f32, ch: f32, idx: usize, scroll: f32) -> (f32, f32, f32, f32) {
    let (gx, gy, content_w, _, _, _, _, _) = mine_grid_metrics(cw, ch);
    let y = gy + MINE_GROUP_H - scroll + idx as f32 * 86.0;
    (gx, y, content_w, 80.0)
}

// ---------------------------------------------------------------- P0：关注页站内播放流几何
pub const FOLLOW_RAIL_W: f32 = 66.0;
pub const FOLLOW_CTRL_BAR_H: f32 = 46.0;

pub fn follow_content_rect(cw: f32, ch: f32, theater: bool) -> (f32, f32, f32, f32) {
    if theater {
        (0.0, 0.0, cw.max(1.0), ch.max(1.0))
    } else {
        let x = NAV_W + FOLLOW_COL_W;
        (x, TOP_H, (cw - x).max(1.0), (ch - TOP_H).max(1.0))
    }
}

/// 中栏播放器区域（视频 + 模糊边都以该矩形为舞台等比适配）。
/// 直播预览在 theater（全窗）下不画右侧互动栏，舞台直接铺满整窗，不再预留 FOLLOW_RAIL_W 的空白带。
pub fn follow_player_rect_ex(cw: f32, ch: f32, theater: bool, live_preview: bool) -> (f32, f32, f32, f32) {
    if theater {
        if live_preview {
            return (0.0, 0.0, cw.max(1.0), ch.max(1.0));
        }
        let w = (cw - FOLLOW_RAIL_W - 10.0).max(1.0);
        (0.0, 0.0, w, ch.max(1.0))
    } else {
        let (cx, cy, cw0, ch0) = follow_content_rect(cw, ch, false);
        let pad = 16.0;
        (cx + pad, cy + pad, (cw0 - FOLLOW_RAIL_W - pad * 2.0).max(1.0), (ch0 - pad * 2.0).max(1.0))
    }
}
pub fn follow_player_rect(cw: f32, ch: f32, theater: bool) -> (f32, f32, f32, f32) {
    follow_player_rect_ex(cw, ch, theater, false)
}

pub struct FollowControlsLayout {
    pub bar: (f32, f32, f32, f32),
    pub progress: (f32, f32, f32, f32),
    pub play: (f32, f32, f32, f32),
    pub time: (f32, f32, f32, f32),
    pub danmaku: (f32, f32, f32, f32),
    pub auto: (f32, f32, f32, f32),
    pub clear: (f32, f32, f32, f32),
    pub quality: (f32, f32, f32, f32),
    pub speed: (f32, f32, f32, f32),
    pub pip: (f32, f32, f32, f32),
    pub volume: (f32, f32, f32, f32),
    pub fs: (f32, f32, f32, f32),
}

pub fn follow_controls_layout(cw: f32, ch: f32, theater: bool) -> FollowControlsLayout {
    let (px, py, pw, ph) = follow_player_rect(cw, ch, theater);
    let bar_y = py + ph - FOLLOW_CTRL_BAR_H;
    let by = bar_y + 6.0;
    let bh = 34.0;
    let progress = (px + 18.0, bar_y - 2.0, (pw - 36.0).max(10.0), 4.0);
    let play = (px + 12.0, by, 30.0, bh);
    let time = (px + 46.0, by, 86.0, bh);
    let widths = [52.0f32, 48.0, 46.0, 78.0, 50.0, 32.0, 64.0, 32.0];
    let mut x = px + pw - 8.0;
    let mut rects: [((f32, f32, f32, f32)); 8] = [play; 8];
    let kinds = [2u8, 3, 4, 5, 6, 7, 8, 9]; // 2 danmaku,3 auto,4 clear,5 quality,6 speed,7 pip,8 volume,9 fs
    for k in (0..8).rev() {
        x -= widths[k];
        rects[k] = (x, by, widths[k], bh);
        x -= 4.0;
    }
    let _ = kinds;
    FollowControlsLayout {
        bar: (px, bar_y, pw, FOLLOW_CTRL_BAR_H),
        progress,
        play,
        time,
        danmaku: rects[0],
        auto: rects[1],
        clear: rects[2],
        quality: rects[3],
        speed: rects[4],
        pip: rects[5],
        volume: rects[6],
        fs: rects[7],
    }
}

pub fn follow_progress_span(cw: f32, ch: f32, theater: bool) -> Option<(f32, f32)> {
    let l = follow_controls_layout(cw, ch, theater);
    Some((l.progress.0, l.progress.2))
}

/// P1-2：直播预览精简控制条几何（暂停 / 刷新 / 连播 / 音量 / 更多 + 居中进直播间胶囊）。
pub struct FollowLiveCtrlLayout {
    pub bar: (f32, f32, f32, f32),
    pub pause: (f32, f32, f32, f32),
    pub refresh: (f32, f32, f32, f32),
    pub auto: (f32, f32, f32, f32),
    pub volume: (f32, f32, f32, f32),
    pub more: (f32, f32, f32, f32),
    pub enter: (f32, f32, f32, f32),
}

pub fn follow_live_ctrl_layout(cw: f32, ch: f32, theater: bool) -> FollowLiveCtrlLayout {
    let (px, py, pw, ph) = follow_player_rect_ex(cw, ch, theater, true);
    let bar_y = py + ph - FOLLOW_CTRL_BAR_H;
    let by = bar_y + 6.0;
    let bh = 34.0;
    let enter_w = (est_text_w("点击或按 B 进入直播间", 13.5) + 72.0).max(206.0);
    FollowLiveCtrlLayout {
        bar: (px, bar_y, pw, FOLLOW_CTRL_BAR_H),
        pause: (px + 12.0, by, 34.0, bh),
        refresh: (px + 52.0, by, 34.0, bh),
        auto: (px + pw - 202.0, by, 76.0, bh),
        volume: (px + pw - 118.0, by, 34.0, bh),
        more: (px + pw - 44.0, by, 34.0, bh),
        enter: (px + (pw - enter_w) * 0.5, bar_y - 58.0, enter_w, 38.0),
    }
}

pub fn follow_rail_center(cw: f32) -> f32 {
    (cw - FOLLOW_RAIL_W * 0.5).max(20.0)
}

pub fn follow_rail_rect(cw: f32, ch: f32, theater: bool, i: u8) -> (f32, f32, f32, f32) {
    let cx = follow_rail_center(cw);
    let ry0 = if theater { (ch * 0.22).max(96.0) } else { TOP_H + 44.0 };
    match i {
        0 => (cx - 23.0, ry0 - 23.0, 46.0, 46.0),
        6 => (cx - 12.0, ry0 + 8.0, 24.0, 24.0),
        1..=5 => {
            let y = ry0 + 82.0 + (i as f32 - 1.0) * 64.0;
            (cx - 18.0, y - 18.0, 36.0, 40.0)
        }
        _ => (0.0, 0.0, 0.0, 0.0),
    }
}

pub const COMMENT_HEADER: f32 = 56.0;
pub const COMMENT_BOTTOM: f32 = 78.0;
/// Fixed header inside the 评论 tab: "大家都在搜" + "全部评论(N)" rows.
pub const COMMENT_TAB_TOP_H: f32 = 78.0;
pub const COMMENT_BODY_LH: f32 = 22.0;
/// 主楼正文 / 昵称基础字号（绘制前乘 font_scale）。
pub const COMMENT_BODY_FONT: f32 = 14.0;
pub const COMMENT_NICK_FONT: f32 = 13.5;
/// 子楼正文与昵称基础字号。
pub const COMMENT_REPLY_SIZE: f32 = 13.0;
pub const COMMENT_REPLY_LH: f32 = 20.0;
/// 面板内部水平几何（逻辑 px，不随字号缩放横向放大，保证大字号下正文仍够宽）。
const C_MAIN_AVATAR_X: f32 = 34.0;
const C_MAIN_AVATAR_R: f32 = 18.0;
const C_MAIN_NX: f32 = 68.0;
const C_RIGHT_PAD: f32 = 18.0;
const C_SUB_AVATAR_X: f32 = 42.0;
const C_SUB_AVATAR_R: f32 = 14.0;
const C_SUB_CNX: f32 = 72.0;

/// 1.0.27: 评论正文文字选中区间（字符下标，按 `comments[idx].text`）。
#[derive(Clone, Copy, Debug)]
pub struct CommentSelUi {
    pub idx: usize,
    pub start: usize,
    pub end: usize,
}

/// 评论区专用保守字宽：宁可比 DWrite 实际字形略宽，保证逐行估算换行后绘制时绝不被右裁切。
/// 特别注意 ASCII 大写/宽字母（M/W/m/w/@）、表情符号与全角标点。
fn comment_char_w(c: char, size: f32) -> f32 {
    let size = size * font_scale();
    let u = c as u32;
    if u == 0x200D || u == 0xFE0F || u == 0xFE0E || (0x0300..=0x036F).contains(&u) || c == '\r' {
        return 0.0;
    }
    if c == '\n' {
        return 0.0;
    }
    if c.is_ascii() {
        let k = match c {
            '\t' => 1.50,
            ' ' => 0.34,
            'i' | 'l' | 'I' | '!' | '.' | ',' | ':' | ';' | '\'' | '|' => 0.34,
            'j' => 0.38,
            'f' | 't' | 'r' | '(' | ')' | '[' | ']' | '-' | '/' | '\\' | '"' | '`' => 0.48,
            'm' | 'w' | 'M' | 'W' | '@' | '%' | '&' => 1.02,
            'A'..='Z' => 0.80,
            'a'..='z' => 0.66,
            '0'..='9' => 0.66,
            _ => 0.66,
        };
        size * k
    } else if u >= 0x1F000 || (0x2190..=0x2BFF).contains(&u) {
        // 彩色 emoji / 符号/箭头通常按 1.2em 左右回退绘制，给足余量避免行尾截断。
        size * 1.35
    } else {
        size * 1.06
    }
}

fn comment_measure_w(s: &str, size: f32) -> f32 {
    s.chars().map(|c| comment_char_w(c, size)).sum()
}

/// v1.0.76：把评论正文某一行的字符区间 `[ls, le)` 切成 `(起, 止, 是否 @提及)` 片段。
/// `@` 仅在行首 / 空白 / 常见标点之后才视为提及（避免误伤邮箱、URL），提及一直延续到
/// 空白或下一个 `@` 为止。整行没有提及时返回单个普通片段，绘制路径与原实现完全一致。
fn comment_mention_spans(chars: &[char], ls: usize, le: usize) -> Vec<(usize, usize, bool)> {
    let mut out: Vec<(usize, usize, bool)> = Vec::new();
    let mut seg = ls;
    let mut i = ls;
    while i < le {
        let ch = chars[i];
        if ch == '@' || ch == '＠' {
            let prev_ok = i == ls
                || chars[i - 1].is_whitespace()
                || matches!(
                    chars[i - 1],
                    ',' | '，' | '、' | ':' | '：' | ';' | '；' | '。' | '!' | '！' | '?' | '？' | '~' | '～' | ']'
                );
            if prev_ok && i + 1 < le && !chars[i + 1].is_whitespace() {
                if i > seg {
                    out.push((seg, i, false));
                }
                let mut j = i + 1;
                // 提及到空白 / 下一个 @ / 句读标点 / `[表情码]` 前结束，避免把后面的文字一起染成金色。
                while j < le
                    && !chars[j].is_whitespace()
                    && chars[j] != '@'
                    && chars[j] != '＠'
                    && !matches!(chars[j], '[' | '：' | ':' | '，' | ',' | '。' | '！' | '!' | '；' | ';' | '？' | '?')
                {
                    j += 1;
                }
                out.push((i, j, true));
                i = j;
                seg = j;
                continue;
            }
        }
        i += 1;
    }
    if seg < le {
        out.push((seg, le, false));
    }
    out
}

/// 评论/回复单行可用宽度：估算宽度比实际绘制宽度再留 8px 余量。
fn comment_main_wrap_w(content_w: f32) -> f32 {
    (content_w - 8.0).max(40.0)
}

fn comment_reply_wrap_w(rw: f32) -> f32 {
    (rw - 6.0).max(30.0)
}

#[inline]
/// 评论头像档位缩放下的水平几何（绘制/命中/选区/按钮布局共用，保证任何档位下头像与正文间距恒定不重叠）：
/// 头像左边距恒为 16（子楼 28），正文左起点随头像右缘等距右移，档位 1（100%）与旧版像素级一致。
#[inline]
pub fn c_main_avatar_r() -> f32 {
    C_MAIN_AVATAR_R * comment_avatar_scale()
}
#[inline]
pub fn c_main_avatar_x_off() -> f32 {
    C_MAIN_AVATAR_X + (c_main_avatar_r() - C_MAIN_AVATAR_R)
}
#[inline]
pub fn c_main_nx_rel() -> f32 {
    C_MAIN_NX + 2.0 * (c_main_avatar_r() - C_MAIN_AVATAR_R)
}
#[inline]
pub fn c_sub_avatar_r() -> f32 {
    C_SUB_AVATAR_R * comment_avatar_scale()
}
#[inline]
pub fn c_sub_avatar_x_off() -> f32 {
    C_SUB_AVATAR_X + (c_sub_avatar_r() - C_SUB_AVATAR_R)
}
#[inline]
pub fn c_sub_cnx_rel() -> f32 {
    C_SUB_CNX + 2.0 * (c_sub_avatar_r() - C_SUB_AVATAR_R)
}

fn comment_main_nx(px: f32) -> f32 {
    px + c_main_nx_rel()
}

#[inline]
fn comment_main_content_w(pw: f32) -> f32 {
    (pw - c_main_nx_rel() - C_RIGHT_PAD).max(80.0)
}

#[inline]
fn comment_reply_cnx(px: f32) -> f32 {
    px + c_sub_cnx_rel()
}

#[inline]
fn comment_reply_content_w(pw: f32) -> f32 {
    (pw - c_sub_cnx_rel() - C_RIGHT_PAD).max(80.0)
}

/// 主楼垂直几何（返回相对主楼行顶 row.y 的偏移，均已乘 font_scale）。
/// 布局、绘制、操作栏命中、文本选区全部共用，保证任何字号档位下坐标一致。
struct CommentMainGeom {
    body_y: f32,
    body_h: f32,
    lh: f32,
    meta_y: f32,
    act_y: f32,
    ah: f32,
    core_h: f32,
}

fn comment_main_geom(text: &str, content_w: f32) -> CommentMainGeom {
    let sc = font_scale();
    let lines = comment_body_wrap(text, COMMENT_BODY_FONT, comment_main_wrap_w(content_w)).len().max(1) as f32;
    let lh = comment_body_lh();
    let body_y = 32.0 * sc;
    let body_h = lines * lh;
    let meta_y = body_y + body_h + 6.0 * sc;
    let act_y = meta_y + 18.0 * sc + 5.0 * sc;
    let ah = 28.0 * sc;
    let core_h = act_y + ah;
    CommentMainGeom { body_y, body_h, lh, meta_y, act_y, ah, core_h }
}

/// 子楼垂直几何（返回相对子楼块顶的 (body_y, meta_y, act_y, h)，均已乘 font_scale）。
fn comment_reply_metrics(rl: usize) -> (f32, f32, f32, f32) {
    let sc = font_scale();
    let body_y = 27.0 * sc;
    let body_h = rl.max(1) as f32 * comment_reply_lh();
    let meta_y = body_y + body_h + 3.0 * sc;
    let act_y = meta_y + 17.0 * sc + 3.0 * sc;
    let h = act_y + 24.0 * sc + 12.0 * sc;
    (body_y, meta_y, act_y, h)
}
/// v1.0.89：评论正文实际行高（随评论字号缩放，布局/绘制/命中三处共用）。
#[inline]
fn comment_body_lh() -> f32 {
    COMMENT_BODY_LH * font_scale()
}
/// v1.0.89：回复正文实际行高（随评论字号缩放）。
#[inline]
fn comment_reply_lh() -> f32 {
    COMMENT_REPLY_LH * font_scale()
}

/// 评论区单行文本保守截断（用于超长昵称，避免 DWrite 把半边字硬裁在容器边界）。
fn comment_fit_text(s: &str, size: f32, max_w: f32) -> (String, f32) {
    let full = comment_measure_w(s, size);
    if full <= max_w {
        return (s.to_string(), full);
    }
    let ell = comment_char_w('…', size);
    let mut out = String::new();
    let mut w = 0.0f32;
    for ch in s.chars() {
        let cw = comment_char_w(ch, size);
        if w + cw + ell > max_w {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    (out, (w + ell).min(max_w))
}

/// 评论正文按与绘制一致的宽度逐字换行，返回每行的字符下标区间 `[start,end)`。
fn comment_body_wrap(text: &str, size: f32, max_w: f32) -> Vec<(usize, usize)> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return vec![(0, 0)];
    }
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut line_start = 0usize;
    let mut w = 0.0f32;
    for (i, &ch) in chars.iter().enumerate() {
        if ch == '\n' {
            lines.push((line_start, i));
            line_start = i + 1;
            w = 0.0;
            continue;
        }
        if ch == '\r' {
            continue;
        }
        let cw = comment_char_w(ch, size);
        if w + cw > max_w && i > line_start {
            lines.push((line_start, i));
            line_start = i;
            w = cw;
        } else {
            w += cw;
        }
    }
    if line_start <= chars.len() {
        lines.push((line_start, chars.len()));
    }
    if lines.is_empty() {
        lines.push((0, 0));
    }
    lines
}

fn comment_line_pos(chars: &[char], ls: usize, le: usize, rel_x: f32) -> usize {
    let mut w = 0.0f32;
    for (i, &ch) in chars.iter().enumerate().take(le).skip(ls) {
        let cw = comment_char_w(ch, 14.0);
        if rel_x < w + cw * 0.5 {
            return i;
        }
        w += cw;
    }
    le
}

/// 命中的评论正文位置 -> (评论下标, 字符位置)。只在评论 tab 的正文区域内生效。
pub fn comment_sel_at(
    cw: f32,
    ch: f32,
    fullscreen: bool,
    comments: &[CommentUi],
    scroll: f32,
    mx: f32,
    my: f32,
) -> Option<(usize, usize)> {
    let (px, py, pw, ph) = comment_panel_rect(cw, ch, fullscreen);
    let rows_top = py + COMMENT_HEADER + COMMENT_TAB_TOP_H;
    let list_bottom = py + ph - COMMENT_BOTTOM;
    if mx < px || mx > px + pw || my < rows_top || my > list_bottom {
        return None;
    }
    let lay = comment_list_layout(comments, pw);
    let content_w = comment_main_content_w(pw);
    let nx = comment_main_nx(px);
    let wrap_w = comment_main_wrap_w(content_w);
    for row in &lay.rows {
        let Some(c) = comments.get(row.idx) else { continue };
        let lines = comment_body_wrap(&c.text, COMMENT_BODY_FONT, wrap_w);
        let gm = comment_main_geom(&c.text, content_w);
        let body_lh = gm.lh;
        let body_y = rows_top - scroll + row.y + gm.body_y;
        let body_h = lines.len() as f32 * body_lh;
        if mx >= nx - 6.0 && mx <= nx + content_w && my >= body_y && my <= body_y + body_h {
            let li = (((my - body_y) / body_lh).floor().max(0.0) as usize).min(lines.len().saturating_sub(1));
            let (ls, le) = lines[li];
            let chars: Vec<char> = c.text.chars().collect();
            return Some((row.idx, comment_line_pos(&chars, ls, le, mx - nx)));
        }
    }
    None
}

/// 拖拽选区时把鼠标位置夹到锚定评论的正文范围（拖出正文则自动选到末尾/开头）。
pub fn comment_sel_pos_clamped(
    cw: f32,
    ch: f32,
    fullscreen: bool,
    comments: &[CommentUi],
    scroll: f32,
    idx: usize,
    mx: f32,
    my: f32,
) -> Option<usize> {
    let c = comments.get(idx)?;
    let (px, py, pw, ph) = comment_panel_rect(cw, ch, fullscreen);
    let rows_top = py + COMMENT_HEADER + COMMENT_TAB_TOP_H;
    let lay = comment_list_layout(comments, pw);
    let row = lay.rows.iter().find(|r| r.idx == idx)?;
    let content_w = comment_main_content_w(pw);
    let nx = comment_main_nx(px);
    let wrap_w = comment_main_wrap_w(content_w);
    let lines = comment_body_wrap(&c.text, COMMENT_BODY_FONT, wrap_w);
    let chars: Vec<char> = c.text.chars().collect();
    let gm = comment_main_geom(&c.text, content_w);
    let body_lh = gm.lh;
    let body_y = rows_top - scroll + row.y + gm.body_y;
    let _ = (ch, ph);
    if my < body_y {
        return Some(0);
    }
    let body_h = lines.len() as f32 * body_lh;
    if my >= body_y + body_h {
        return Some(chars.len());
    }
    let li = (((my - body_y) / body_lh).floor().max(0.0) as usize).min(lines.len().saturating_sub(1));
    let (ls, le) = lines[li];
    Some(comment_line_pos(&chars, ls, le, mx - nx))
}

/// 选中评论后右键弹出的「复制」按钮浮层矩形。
pub fn comment_sel_menu_rect(cw: f32, ch: f32, pos: (f32, f32)) -> (f32, f32, f32, f32) {
    let w = 86.0f32;
    let h = 34.0f32;
    let x = pos.0.clamp(8.0, (cw - w - 8.0).max(8.0));
    let y = pos.1.clamp(8.0, (ch - h - 8.0).max(8.0));
    (x, y, w, h)
}

#[derive(Clone)]
pub struct ReplyRowGeom {
    pub r_idx: usize,
    /// 相对主楼行顶 row.y 的偏移。
    pub y: f32,
    pub h: f32,
    pub lines: usize,
    /// x 相对面板左缘 px，y 相对主楼行顶 row.y。
    pub reply_btn: (f32, f32, f32, f32),
    pub like_btn: (f32, f32, f32, f32),
}

#[derive(Clone)]
pub struct CommentRowLayout {
    pub idx: usize,
    pub y: f32,
    pub h: f32,
    pub toggle: Option<(f32, f32, f32, f32)>,
    pub replies: Vec<ReplyRowGeom>,
}

pub struct CommentListLayout {
    pub rows: Vec<CommentRowLayout>,
    pub total_h: f32,
}

pub fn wrap_lines(text: &str, size: f32, max_w: f32) -> usize {
    if text.is_empty() || max_w <= 1.0 {
        return 1;
    }
    let mut lines = 1usize;
    let mut w = 0.0f32;
    for ch in text.chars() {
        let cw = title_char_w(ch, size);
        if w + cw > max_w {
            lines += 1;
            w = cw;
        } else {
            w += cw;
        }
    }
    lines
}

/// 子楼「回复」「♡」两个按钮矩形（x 相对 px，y 相对子楼块顶 sy；rl 必须为该条回复的实际换行行数）。
fn comment_reply_buttons(rl: usize, digg: u64) -> ((f32, f32, f32, f32), (f32, f32, f32, f32)) {
    let sc = font_scale();
    let (_, _, act_y, _) = comment_reply_metrics(rl);
    let ah = 24.0 * sc;
    let x0 = c_sub_cnx_rel() - 8.0;
    let rw_txt = est_text_w("回复", 11.5);
    let bw1 = (8.0 + 13.0 + 4.0 + rw_txt + 8.0).max(54.0);
    let like_txt = fmt_count(digg);
    let lw_txt = est_text_w(&like_txt, 11.5);
    let bw2 = (8.0 + 13.0 + 4.0 + lw_txt + 8.0).max(48.0);
    let b1 = (x0, act_y, bw1, ah);
    let x2 = b1.0 + bw1 + 16.0;
    let b2 = (x2, act_y, bw2, ah);
    (b1, b2)
}

pub fn comment_list_layout(comments: &[CommentUi], pw: f32) -> CommentListLayout {
    let content_w = comment_main_content_w(pw);
    let sc = font_scale();
    let mut rows = Vec::with_capacity(comments.len());
    let mut y = 8.0f32;
    for (idx, c) in comments.iter().enumerate() {
        let gm = comment_main_geom(&c.text, content_w);
        let mut h = gm.core_h;
        let mut toggle = None;
        let mut reply_geoms = Vec::new();
        if c.reply_total > 0 || !c.replies.is_empty() || c.expanded {
            let label = c.reply_toggle_label();
            let tw = (est_text_w(&label, 12.5) + 40.0).min(content_w + 16.0);
            let tg_y = h + 3.0 * sc;
            toggle = Some((c_main_nx_rel() - 2.0, tg_y, tw, 26.0 * sc));
            h = tg_y + 26.0 * sc + 4.0 * sc;
            if c.expanded {
                let rw = comment_reply_content_w(pw);
                for (r_idx, r) in c.replies.iter().enumerate() {
                    let rl = comment_body_wrap(&r.text, COMMENT_REPLY_SIZE, comment_reply_wrap_w(rw)).len().max(1);
                    let (b1, b2) = comment_reply_buttons(rl, r.digg);
                    let (_, _, _, rh) = comment_reply_metrics(rl);
                    let b1_rel = (b1.0, h + b1.1, b1.2, b1.3);
                    let b2_rel = (b2.0, h + b2.1, b2.2, b2.3);
                    reply_geoms.push(ReplyRowGeom { r_idx, y: h, h: rh, lines: rl, reply_btn: b1_rel, like_btn: b2_rel });
                    h += rh;
                }
                h += 6.0 * sc;
            } else {
                h += 10.0 * sc;
            }
        } else {
            h += 16.0 * sc;
        }
        rows.push(CommentRowLayout { idx, y, h, toggle, replies: reply_geoms });
        y += h;
    }
    CommentListLayout { rows, total_h: y + 8.0, }
}

/// Geometry of a comment row's action row: (回复, 分享, 点赞, 点踩) hit rectangles.
/// 重排：按钮宽度按文字实测宽度留白、组间留足间距不贴边；点踩固定在操作行最右侧防误触。
pub fn comment_row_action_rects(row_y: f32, px: f32, pw: f32, text: &str, digg: u64) -> ((f32, f32, f32, f32), (f32, f32, f32, f32), (f32, f32, f32, f32), (f32, f32, f32, f32)) {
    let sc = font_scale();
    let content_w = comment_main_content_w(pw);
    let gm = comment_main_geom(text, content_w);
    let ay = row_y + gm.act_y;
    let ah = gm.ah;
    let nx = comment_main_nx(px);
    // 图标画在 bx+4，文字画在 bx+24（点赞心形 16px 文字在 bx+25），右侧留 4px 内边距。
    let w_rep = (4.0 + 15.0 + 5.0 + est_text_w("回复", 12.5) + 4.0).max(50.0);
    let w_sh = (4.0 + 15.0 + 5.0 + est_text_w("分享", 12.5) + 4.0).max(50.0);
    let like_label = fmt_count(digg);
    let w_lk = (4.0 + 16.0 + 5.0 + est_text_w(&like_label, 12.5) + 4.0).max(48.0);
    let dw = 30.0f32;
    let dis_x = px + pw - C_RIGHT_PAD - dw;
    let mut gap = 20.0 * sc;
    let avail = (dis_x - 10.0) - nx;
    if w_rep + w_sh + w_lk + 2.0 * gap > avail {
        gap = ((avail - w_rep - w_sh - w_lk) / 2.0).max(4.0);
    }
    let r1 = (nx, ay, w_rep, ah);
    let x2 = r1.0 + r1.2 + gap;
    let r2 = (x2, ay, w_sh, ah);
    let x3 = r2.0 + r2.2 + gap;
    let r3 = (x3, ay, w_lk, ah);
    let r4 = (dis_x, ay, dw, ah);
    (r1, r2, r3, r4)
}

pub fn comment_tab_rect(cw: f32, ch: f32, fullscreen: bool, i: usize) -> (f32, f32, f32, f32) {
    let (px, py, pw, _) = comment_panel_rect(cw, ch, fullscreen);
    // P1-3：评论 / TA的作品 / 相关推荐（三等分；AI Tab 按产品口径不做）
    let avail = (pw - 72.0).max(210.0);
    let w = avail / 3.0;
    let idx = i.min(2);
    (px + 16.0 + idx as f32 * w, py + 6.0, w, COMMENT_HEADER - 10.0)
}

pub fn comment_tab_search_rect(cw: f32, ch: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    let (px, py, pw, _) = comment_panel_rect(cw, ch, fullscreen);
    (px + 16.0, py + COMMENT_HEADER + 4.0, pw - 32.0, 28.0)
}

/// 1.0.32: “大家都在搜”拆成纯展示标签 + 仅关键词可点击的热区。
/// 返回关键词实际绘制/命中矩形（与 draw 共用同一套排版宽度，避免标签区域也被判定为可点击）。
pub fn comment_tab_search_kw_rect(cw: f32, ch: f32, fullscreen: bool, kw: &str) -> Option<(f32, f32, f32, f32)> {
    if kw.is_empty() {
        return None;
    }
    let sr = comment_tab_search_rect(cw, ch, fullscreen);
    const LABEL: &str = "大家都在搜：";
    let lx = sr.0;
    let kw_x = lx + est_text_w(LABEL, 12.0) + 4.0;
    let max_w = (sr.0 + sr.2 - kw_x).max(1.0);
    let show = fit_text(kw, max_w, 12.5);
    let kw_w = est_text_w(&show, 12.5).min(max_w).max(1.0);
    Some((kw_x, sr.1, kw_w, sr.3))
}

pub const COMMENT_SORT_LABELS: [&str; 3] = ["热门", "最新回复", "发布时间"];
pub const COMMENT_SORT_ITEM_H: f32 = 32.0;
pub const COMMENT_SORT_MENU_W: f32 = 112.0;

pub fn comment_tab_sort_rect(cw: f32, ch: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    let (px, py, pw, _) = comment_panel_rect(cw, ch, fullscreen);
    (px + pw - 16.0 - 92.0, py + COMMENT_HEADER + 36.0, 92.0, 28.0)
}

/// 评论排序下拉面板矩形：右对齐排序按钮，向下覆盖评论列表顶部。
pub fn comment_sort_menu_rect(cw: f32, ch: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    let (px, _, pw, _) = comment_panel_rect(cw, ch, fullscreen);
    let sr = comment_tab_sort_rect(cw, ch, fullscreen);
    let w = COMMENT_SORT_MENU_W.min((pw - 24.0).max(80.0));
    let x = (sr.0 + sr.2 - w).max(px + 8.0);
    let y = sr.1 + sr.3 + 4.0;
    let h = 8.0 + COMMENT_SORT_ITEM_H * COMMENT_SORT_LABELS.len() as f32;
    (x, y, w, h)
}

pub fn comment_sort_option_rect(cw: f32, ch: f32, fullscreen: bool, i: usize) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = comment_sort_menu_rect(cw, ch, fullscreen);
    (x + 4.0, y + 4.0 + i as f32 * COMMENT_SORT_ITEM_H, w - 8.0, COMMENT_SORT_ITEM_H)
}

pub fn comment_input_pill_rect(cw: f32, ch: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    let (px, py, pw, ph) = comment_panel_rect(cw, ch, fullscreen);
    (px + 16.0, py + ph - COMMENT_BOTTOM + 14.0, pw - 32.0, 44.0)
}

pub fn comment_icon_rects(cw: f32, ch: f32, fullscreen: bool, has_text: bool) -> ((f32, f32, f32, f32), (f32, f32, f32, f32), (f32, f32, f32, f32), (f32, f32, f32, f32)) {
    let (x, y, w, h) = comment_input_pill_rect(cw, ch, fullscreen);
    let shift = if has_text { 44.0 } else { 0.0 };
    let img = (x + w - 108.0 - shift, y + 6.0, 30.0, h - 12.0);
    let at = (x + w - 72.0 - shift, y + 6.0, 28.0, h - 12.0);
    let emoji = (x + w - 40.0 - shift, y + 6.0, 30.0, h - 12.0);
    let send = (x + w - 50.0, y + 7.0, 40.0, h - 14.0);
    (img, at, emoji, send)
}

pub const COMMENT_EMOJIS: [&str; 8] = ["😀", "😂", "❤️", "👍", "🔥", "😭", "🥰", "🤔"];

// ---- v1.0.72 U04：评论 @ 好友候选层（悬浮在输入胶囊上方，最多展示 6 行）
pub const COMMENT_MENTION_ROWS: usize = 6;
pub const COMMENT_MENTION_ROW_H: f32 = 34.0;

pub fn comment_mention_panel_rect(cw: f32, ch: f32, fullscreen: bool, count: usize) -> (f32, f32, f32, f32) {
    let (ix, iy, iw, _) = comment_input_pill_rect(cw, ch, fullscreen);
    let rows = count.min(COMMENT_MENTION_ROWS).max(1) as f32;
    let h = 12.0 + rows * COMMENT_MENTION_ROW_H;
    let w = (iw - 32.0).clamp(176.0, 280.0);
    (ix + 20.0, (iy - h - 10.0).max(8.0), w, h)
}

pub fn comment_mention_rect(cw: f32, ch: f32, fullscreen: bool, count: usize, i: usize) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = comment_mention_panel_rect(cw, ch, fullscreen, count);
    (x + 6.0, y + 6.0 + i as f32 * COMMENT_MENTION_ROW_H, w - 12.0, COMMENT_MENTION_ROW_H)
}

pub fn comment_emoji_panel_rect(cw: f32, ch: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    let (ix, iy, iw, _) = comment_input_pill_rect(cw, ch, fullscreen);
    (ix + iw - 210.0, iy - 96.0, 200.0, 88.0)
}

pub fn comment_emoji_rect(cw: f32, ch: f32, fullscreen: bool, i: usize) -> (f32, f32, f32, f32) {
    let (x, y, _, _) = comment_emoji_panel_rect(cw, ch, fullscreen);
    let col = i % 4;
    let row = i / 4;
    (x + 10.0 + col as f32 * 45.0, y + 8.0 + row as f32 * 36.0, 40.0, 34.0)
}

/// 1.0.18: centered retry pill for the comment failure state.
pub fn comment_retry_rect(cw: f32, ch: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    let (px, py, pw, ph) = comment_panel_rect(cw, ch, fullscreen);
    let rows_top = py + COMMENT_HEADER + COMMENT_TAB_TOP_H;
    let list_bottom = py + ph - COMMENT_BOTTOM;
    let cy = rows_top + (list_bottom - rows_top) * 0.42;
    (px + (pw - 112.0) * 0.5, cy, 112.0, 36.0)
}

/// 1.0.18: centered retry pill for the TA 作品 failure state.
pub fn author_retry_rect(cw: f32, ch: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    let (px, py, pw, ph) = comment_panel_rect(cw, ch, fullscreen);
    let list_top = py + COMMENT_HEADER;
    let list_bottom = py + ph - COMMENT_BOTTOM;
    let cy = list_top + (list_bottom - list_top) * 0.45;
    (px + (pw - 112.0) * 0.5, cy, 112.0, 36.0)
}

/// "TA的作品" grid card geometry (already includes scroll offset).
/// 1:1 复刻（2026-12-20）：官方 3 列 3:4 封面网格，列间距 4，左右边距 12，无标题/点赞区；头部固定不滚动。
pub const AUTHOR_GRID_COLS: usize = 3;
pub const AUTHOR_GRID_GAP: f32 = 4.0;
pub const AUTHOR_GRID_PAD: f32 = 12.0;
pub const AUTHOR_HEADER_H: f32 = 140.0;
pub fn author_grid_metrics(pw: f32) -> (f32, f32) {
    let card_w = ((pw - AUTHOR_GRID_PAD * 2.0 - AUTHOR_GRID_GAP * (AUTHOR_GRID_COLS as f32 - 1.0)) / AUTHOR_GRID_COLS as f32).max(60.0);
    let cover_h = card_w * 4.0 / 3.0;
    (card_w, cover_h)
}
pub fn author_follow_rect(cw: f32, ch: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    let (px, py, pw, _) = comment_panel_rect(cw, ch, fullscreen);
    (px + pw - 16.0 - 76.0, py + COMMENT_HEADER + 14.0, 76.0, 30.0)
}
pub fn author_grid_card_rect(cw: f32, ch: f32, fullscreen: bool, idx: usize, scroll: f32) -> (f32, f32, f32, f32) {
    let (px, py, pw, _) = comment_panel_rect(cw, ch, fullscreen);
    let (card_w, cover_h) = author_grid_metrics(pw);
    let col = idx % AUTHOR_GRID_COLS;
    let row = idx / AUTHOR_GRID_COLS;
    let x = px + AUTHOR_GRID_PAD + col as f32 * (card_w + AUTHOR_GRID_GAP);
    let y = py + COMMENT_HEADER + AUTHOR_HEADER_H - scroll + row as f32 * (cover_h + AUTHOR_GRID_GAP);
    (x, y, card_w, cover_h)
}

pub fn author_grid_total_h(cw: f32, ch: f32, fullscreen: bool, count: usize) -> f32 {
    if count == 0 {
        return 0.0;
    }
    let (_px, _py, pw, _) = comment_panel_rect(cw, ch, fullscreen);
    let (_card_w, cover_h) = author_grid_metrics(pw);
    let rows = (count + AUTHOR_GRID_COLS - 1) / AUTHOR_GRID_COLS;
    // v1.0.89：为底部「继续下滑加载更多作品」预留 46px 页脚，避免提示文字压到最后一排封面的点赞数。
    AUTHOR_HEADER_H + rows as f32 * (cover_h + AUTHOR_GRID_GAP) + 46.0
}

/// v1.0.87 U12：作者主页子页签（作品 / 喜欢 / 合集 / 关注 / 粉丝）。
/// 子页签行画在 AUTHOR_HEADER_H 之内（昵称/统计行下方），因此已有 3 列网格几何完全不变。
pub const AUTHOR_SUBTAB_N: usize = 5;
pub const AUTHOR_SUBTABS: [&str; 5] = ["作品", "喜欢", "合集", "关注", "粉丝"];
pub const AUTHOR_MIX_ROW_H: f32 = 84.0;
pub const AUTHOR_USER_ROW_H: f32 = 60.0;

pub fn author_subtab_rect(cw: f32, ch: f32, fullscreen: bool, i: usize) -> (f32, f32, f32, f32) {
    let (px, py, pw, _) = comment_panel_rect(cw, ch, fullscreen);
    let avail = (pw - 24.0).max(40.0);
    let w = avail / AUTHOR_SUBTAB_N as f32;
    (px + 12.0 + i as f32 * w, py + COMMENT_HEADER + 92.0, w, 34.0)
}

/// P1-3：作者头部合集胶囊（位于统计行与子页签行之间）。
pub fn author_collection_capsule_rect(cw: f32, ch: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    let (px, py, pw, _) = comment_panel_rect(cw, ch, fullscreen);
    (px + 16.0, py + COMMENT_HEADER + 57.0, (pw - 32.0).min(236.0).max(120.0), 28.0)
}

/// P1-3：作者头部合集胶囊展开的剧集面板（覆盖子页签行与网格）。
pub fn author_collection_panel_rect(cw: f32, ch: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    let (px, py, pw, _) = comment_panel_rect(cw, ch, fullscreen);
    let top = py + COMMENT_HEADER + 90.0;
    let h = (ch - top - 20.0).clamp(140.0, 330.0);
    (px + 12.0, top, (pw - 24.0).max(120.0), h)
}

pub fn author_collection_row_rect(cw: f32, ch: f32, fullscreen: bool, i: usize) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = author_collection_panel_rect(cw, ch, fullscreen);
    (x + 8.0, y + 42.0 + i as f32 * 44.0, w - 16.0, 40.0)
}

/// 作者主页内容区（子页签之下）顶部 Y —— 与 author_grid_card_rect 的首行起点一致。
pub fn author_list_top(cw: f32, ch: f32, fullscreen: bool) -> f32 {
    let (_px, py, _pw, _) = comment_panel_rect(cw, ch, fullscreen);
    py + COMMENT_HEADER + AUTHOR_HEADER_H
}

pub fn author_mix_row_rect(cw: f32, ch: f32, fullscreen: bool, idx: usize, scroll: f32) -> (f32, f32, f32, f32) {
    let (px, _py, pw, _) = comment_panel_rect(cw, ch, fullscreen);
    let top = author_list_top(cw, ch, fullscreen);
    (px + 12.0, top - scroll + idx as f32 * AUTHOR_MIX_ROW_H + 4.0, (pw - 24.0).max(40.0), AUTHOR_MIX_ROW_H - 8.0)
}

pub fn author_mix_total_h(count: usize) -> f32 {
    count as f32 * AUTHOR_MIX_ROW_H + 52.0
}

pub fn author_user_row_rect(cw: f32, ch: f32, fullscreen: bool, idx: usize, scroll: f32) -> (f32, f32, f32, f32) {
    let (px, _py, pw, _) = comment_panel_rect(cw, ch, fullscreen);
    let top = author_list_top(cw, ch, fullscreen);
    (px + 12.0, top - scroll + idx as f32 * AUTHOR_USER_ROW_H + 2.0, (pw - 24.0).max(40.0), AUTHOR_USER_ROW_H - 4.0)
}

pub fn author_user_total_h(count: usize) -> f32 {
    count as f32 * AUTHOR_USER_ROW_H + 52.0
}

pub struct CommentHitCtx<'a> {
    pub tab: u8,
    pub comments: &'a [CommentUi],
    pub scroll: f32,
    pub author_works: &'a [MineItemUi],
    pub author_scroll: f32,
    pub author_loading: bool,
    pub author_error: Option<&'a str>,
    /// v1.0.87 U12：作者主页子页签 / 合集视图 / 列表长度 / 当前模式能否加载更多。
    pub author_subtab: u8,
    pub author_mix_open: bool,
    pub author_mixes_len: usize,
    pub author_users_len: usize,
    pub author_has_more: bool,
    pub emoji_open: bool,
    /// v1.0.72 U04：@ 好友候选层是否展开 + 候选昵称（最多展示 COMMENT_MENTION_ROWS 项）
    pub mention_open: bool,
    pub mention_nicks: &'a [String],
    pub search_kw: &'a str,
    pub has_input_text: bool,
    /// 评论排序下拉框是否展开（选项层优先于列表命中）。
    pub sort_menu_open: bool,
    /// P1-3：作者合集胶囊可用 / 展开面板 / 剧集行数。
    pub author_collection_available: bool,
    pub author_collection_open: bool,
    pub author_collection_rows: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CommentHit {
    None,
    Close,
    Input,
    Send,
    Panel,
    Toggle(usize),
    Reply(usize),
    Share(usize),
    Like(usize),
    /// 回复某条子评论：(主楼下标, 子回复下标)。
    ReplyTarget(usize, usize),
    /// 子评论点赞/取消点赞：(主楼下标, 子回复下标)。
    ReplyLike(usize, usize),
    /// D14: 点踩（心碎图标）。
    Dislike(usize),
    Tab(usize),
    SearchKw,
    Sort,
    /// 评论排序下拉面板第 i 项（0 热门 / 1 最新回复 / 2 发布时间）。
    SortOpt(usize),
    Image,
    EmojiToggle,
    At,
    EmojiPick(usize),
    /// v1.0.72 U04：评论 @ 好友候选层选中第 i 项
    AtPick(usize),
    AuthorRow(usize),
    AuthorRetry,
    AuthorLoadMore,
    /// 1:1 复刻：TA 的作品作者头部「+ 关注 / 已关注」按钮。
    AuthorFollow,
    /// v1.0.87 U12：作者主页子页签切换 / 合集视图返回 / 合集行 / 关注·粉丝行。
    AuthorSubTab(usize),
    AuthorMixBack,
    AuthorMixRow(usize),
    AuthorUserRow(usize),
    /// P1-3：作者头部合集胶囊 / 合集剧集面板行 / 空白处收起面板。
    AuthorCollectionToggle,
    AuthorCollectionRow(usize),
    AuthorCollectionDismiss,
}

pub fn comment_hit_at(cw: f32, ch: f32, fullscreen: bool, ctx: &CommentHitCtx, mx: f32, my: f32) -> CommentHit {
    let close = comment_close_rect(cw, ch, fullscreen);
    if mx >= close.0 && mx <= close.0 + close.2 && my >= close.1 && my <= close.1 + close.3 {
        return CommentHit::Close;
    }
    let (px, py, pw, ph) = comment_panel_rect(cw, ch, fullscreen);
    if mx < px || mx > px + pw || my < py || my > py + ph {
        return CommentHit::None;
    }
    // Header tabs: 评论 / TA的作品 / 相关推荐.
    for i in 0..3 {
        let r = comment_tab_rect(cw, ch, fullscreen, i);
        if mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3 {
            return CommentHit::Tab(i);
        }
    }
    let list_top = py + COMMENT_HEADER;
    let list_bottom = py + ph - COMMENT_BOTTOM;
    // 评论排序下拉展开时，选项层浮在列表之上，优先命中。
    if ctx.tab == 0 && ctx.sort_menu_open {
        let (mx0, my0, mw0, mh0) = comment_sort_menu_rect(cw, ch, fullscreen);
        if mx >= mx0 && mx <= mx0 + mw0 && my >= my0 && my <= my0 + mh0 {
            for i in 0..COMMENT_SORT_LABELS.len() {
                let r = comment_sort_option_rect(cw, ch, fullscreen, i);
                if mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3 {
                    return CommentHit::SortOpt(i);
                }
            }
            return CommentHit::Panel;
        }
    }
    // Emoji picker floats above the input pill and overlaps the list area: hit-test it first.
    if ctx.emoji_open {
        let pr = comment_emoji_panel_rect(cw, ch, fullscreen);
        if mx >= pr.0 && mx <= pr.0 + pr.2 && my >= pr.1 && my <= pr.1 + pr.3 {
            for i in 0..COMMENT_EMOJIS.len() {
                let r = comment_emoji_rect(cw, ch, fullscreen, i);
                if mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3 {
                    return CommentHit::EmojiPick(i);
                }
            }
            return CommentHit::Panel;
        }
    }
    // v1.0.72 U04：@ 好友候选层（与 emoji 层同样浮在列表之上，优先命中）
    if ctx.mention_open && !ctx.mention_nicks.is_empty() {
        let pr = comment_mention_panel_rect(cw, ch, fullscreen, ctx.mention_nicks.len());
        if mx >= pr.0 && mx <= pr.0 + pr.2 && my >= pr.1 && my <= pr.1 + pr.3 {
            for i in 0..ctx.mention_nicks.len().min(COMMENT_MENTION_ROWS) {
                let r = comment_mention_rect(cw, ch, fullscreen, ctx.mention_nicks.len(), i);
                if mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3 {
                    return CommentHit::AtPick(i);
                }
            }
            return CommentHit::Panel;
        }
    }
    // Bottom input pill + icons.
    if my >= list_bottom {
        let (img, at, emoji, send) = comment_icon_rects(cw, ch, fullscreen, ctx.has_input_text);
        let inr = |r: (f32, f32, f32, f32)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3;
        if ctx.has_input_text && inr(send) {
            return CommentHit::Send;
        }
        if inr(img) {
            return CommentHit::Image;
        }
        if inr(at) {
            return CommentHit::At;
        }
        if inr(emoji) {
            return CommentHit::EmojiToggle;
        }
        return CommentHit::Input;
    }
    if ctx.tab == 1 || ctx.tab == 2 {
        // TA的作品 / 相关推荐 grid. v1.0.87 U12：作者头部内子页签 + 合集 / 关注粉丝列表模式。
        if ctx.tab == 1 {
            let in_col_panel = |mx: f32, my: f32| -> bool {
                let (cx, cy, cw0, ch0) = author_collection_panel_rect(cw, ch, fullscreen);
                mx >= cx && mx <= cx + cw0 && my >= cy && my <= cy + ch0
            };
            if my >= list_top && my < list_top + AUTHOR_HEADER_H {
                // P1-3：作者头部合集胶囊（点击展开 / 收起剧集面板）
                if ctx.author_collection_available {
                    let cr = author_collection_capsule_rect(cw, ch, fullscreen);
                    if mx >= cr.0 && mx <= cr.0 + cr.2 && my >= cr.1 && my <= cr.1 + cr.3 {
                        return CommentHit::AuthorCollectionToggle;
                    }
                }
                // 1:1 复刻：作者头部固定区内的「+ 关注 / 已关注」按钮。
                let fr = author_follow_rect(cw, ch, fullscreen);
                if mx >= fr.0 && mx <= fr.0 + fr.2 && my >= fr.1 && my <= fr.1 + fr.3 {
                    return CommentHit::AuthorFollow;
                }
                // 合集剧集面板展开时覆盖子页签行与网格：命中行或空白处收起。
                if ctx.author_collection_open && my >= list_top + 90.0 {
                    for i in 0..ctx.author_collection_rows {
                        let r = author_collection_row_rect(cw, ch, fullscreen, i);
                        if mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3 {
                            return CommentHit::AuthorCollectionRow(i);
                        }
                    }
                    if in_col_panel(mx, my) || my < list_top + AUTHOR_HEADER_H {
                        return CommentHit::AuthorCollectionDismiss;
                    }
                }
                if ctx.author_mix_open {
                    // 合集内视图：头部子页签行换成「‹ 返回合集」。
                    let r0 = author_subtab_rect(cw, ch, fullscreen, 0);
                    if mx >= r0.0 && mx <= r0.0 + r0.2 * 2.0 && my >= r0.1 && my <= r0.1 + r0.3 {
                        return CommentHit::AuthorMixBack;
                    }
                } else {
                    for i in 0..AUTHOR_SUBTAB_N {
                        let r = author_subtab_rect(cw, ch, fullscreen, i);
                        if mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3 {
                            return CommentHit::AuthorSubTab(i);
                        }
                    }
                }
            } else if ctx.author_collection_open && in_col_panel(mx, my) {
                for i in 0..ctx.author_collection_rows {
                    let r = author_collection_row_rect(cw, ch, fullscreen, i);
                    if mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3 {
                        return CommentHit::AuthorCollectionRow(i);
                    }
                }
                return CommentHit::AuthorCollectionDismiss;
            }
        }
        if ctx.tab == 1 && !ctx.author_mix_open && ctx.author_subtab == 2 {
            for i in 0..ctx.author_mixes_len {
                let r = author_mix_row_rect(cw, ch, fullscreen, i, ctx.author_scroll);
                if my >= r.1 && my <= r.1 + r.3 && mx >= r.0 && mx <= r.0 + r.2 {
                    return CommentHit::AuthorMixRow(i);
                }
            }
            if ctx.author_has_more && my >= list_bottom - 30.0 {
                return CommentHit::AuthorLoadMore;
            }
            return CommentHit::Panel;
        }
        // 关注 / 粉丝列表
        if ctx.tab == 1 && !ctx.author_mix_open && ctx.author_subtab >= 3 {
            for i in 0..ctx.author_users_len {
                let r = author_user_row_rect(cw, ch, fullscreen, i, ctx.author_scroll);
                if my >= r.1 && my <= r.1 + r.3 && mx >= r.0 && mx <= r.0 + r.2 {
                    return CommentHit::AuthorUserRow(i);
                }
            }
            if ctx.author_has_more && my >= list_bottom - 30.0 {
                return CommentHit::AuthorLoadMore;
            }
            return CommentHit::Panel;
        }
        if ctx.author_works.is_empty() {
            if ctx.author_error.is_some() && !ctx.author_loading {
                let rr = author_retry_rect(cw, ch, fullscreen);
                if mx >= rr.0 && mx <= rr.0 + rr.2 && my >= rr.1 && my <= rr.1 + rr.3 {
                    return CommentHit::AuthorRetry;
                }
            }
            return CommentHit::Panel;
        }
        let total_h = author_grid_total_h(cw, ch, fullscreen, ctx.author_works.len());
        let view_h = (list_bottom - list_top).max(1.0);
        let max_s = (total_h - view_h).max(0.0);
        if my >= list_bottom - 26.0 && ctx.author_scroll < max_s - 1.0 && mx > px + pw - 32.0 {
            return CommentHit::AuthorLoadMore;
        }
        for i in 0..ctx.author_works.len() {
            let r = author_grid_card_rect(cw, ch, fullscreen, i, ctx.author_scroll);
            if my >= r.1 && my <= r.1 + r.3 && mx >= r.0 && mx <= r.0 + r.2 {
                return CommentHit::AuthorRow(i);
            }
        }
        return CommentHit::Panel;
    }
    // 评论 tab: fixed hint + count header.
    if let Some(kr) = comment_tab_search_kw_rect(cw, ch, fullscreen, ctx.search_kw) {
        if mx >= kr.0 && mx <= kr.0 + kr.2 && my >= kr.1 && my <= kr.1 + kr.3 {
            return CommentHit::SearchKw;
        }
    }
    let sort_r = comment_tab_sort_rect(cw, ch, fullscreen);
    if mx >= sort_r.0 && mx <= sort_r.0 + sort_r.2 && my >= sort_r.1 && my <= sort_r.1 + sort_r.3 {
        return CommentHit::Sort;
    }
    let rows_top = list_top + COMMENT_TAB_TOP_H;
    if my < rows_top || my > list_bottom {
        return CommentHit::Panel;
    }
    let lay = comment_list_layout(ctx.comments, pw);
    for row in &lay.rows {
        let ry = rows_top - ctx.scroll + row.y;
        if my >= ry && my <= ry + row.h {
            let c = &ctx.comments[row.idx];
            let (rr, sh, lk, dis) = comment_row_action_rects(ry, px, pw, &c.text, c.digg);
            if mx >= rr.0 && mx <= rr.0 + rr.2 && my >= rr.1 && my <= rr.1 + rr.3 {
                return CommentHit::Reply(row.idx);
            }
            if mx >= sh.0 && mx <= sh.0 + sh.2 && my >= sh.1 && my <= sh.1 + sh.3 {
                return CommentHit::Share(row.idx);
            }
            if mx >= lk.0 && mx <= lk.0 + lk.2 && my >= lk.1 && my <= lk.1 + lk.3 {
                return CommentHit::Like(row.idx);
            }
            if mx >= dis.0 && mx <= dis.0 + dis.2 && my >= dis.1 && my <= dis.1 + dis.3 {
                return CommentHit::Dislike(row.idx);
            }
            if c.expanded {
                for rg in &row.replies {
                    let rb = (px + rg.reply_btn.0, ry + rg.reply_btn.1, rg.reply_btn.2, rg.reply_btn.3);
                    if mx >= rb.0 && mx <= rb.0 + rb.2 && my >= rb.1 && my <= rb.1 + rb.3 {
                        return CommentHit::ReplyTarget(row.idx, rg.r_idx);
                    }
                    let lb = (px + rg.like_btn.0, ry + rg.like_btn.1, rg.like_btn.2, rg.like_btn.3);
                    if mx >= lb.0 && mx <= lb.0 + lb.2 && my >= lb.1 && my <= lb.1 + lb.3 {
                        return CommentHit::ReplyLike(row.idx, rg.r_idx);
                    }
                }
            }
            if let Some(t) = row.toggle {
                let (tx, ty, tw, th) = (px + t.0, ry + t.1, t.2, t.3);
                if mx >= tx && mx <= tx + tw && my >= ty && my <= ty + th {
                    return CommentHit::Toggle(row.idx);
                }
            }
            return CommentHit::Panel;
        }
    }
    CommentHit::Panel
}

/// 1.0.13: 关注直播浮层 — 收紧尺寸，最多同时显示 5 个主播，支持滚轮滚动。
pub const FOLLOW_LIVE_ROW_H: f32 = 52.0;
pub const FOLLOW_LIVE_VISIBLE: usize = 5;
pub fn follow_live_max_scroll(count: usize) -> f32 {
    ((count.min(999) as f32 - FOLLOW_LIVE_VISIBLE as f32).max(0.0)) * FOLLOW_LIVE_ROW_H
}
/// 「关注直播」浮层矩形：锚定在「关注」(index 3) 导航项右侧 4px。
/// 调用方必须先确认 `layout != NavLayout::Hidden`（导航栏不可见时不允许出现浮层）。
pub fn follow_live_panel_rect(cw: f32, ch: f32, count: usize, layout: NavLayout) -> (f32, f32, f32, f32) {
    let _ = cw;
    let nav = match layout {
        NavLayout::Drawer => drawer_item_rect(3),
        NavLayout::Main { ox } => {
            let r = nav_item_rect(3);
            (r.0 + ox, r.1, r.2, r.3)
        }
        NavLayout::Hidden => {
            let r = nav_item_rect(3);
            r
        }
    };
    let x = nav.0 + nav.2 + 4.0;
    let w = 156.0;
    let vis = count.min(FOLLOW_LIVE_VISIBLE) as f32;
    let h = (12.0 + vis * FOLLOW_LIVE_ROW_H).min((ch - TOP_H - 24.0).max(120.0));
    let y = (nav.1 - 6.0).min((ch - h - 12.0).max(TOP_H));
    (x, y.max(TOP_H), w, h)
}

/// Row geometry inside the popover (visible slot index; actual index = slot + scroll/ROW_H).
pub fn follow_live_row_rect(cw: f32, ch: f32, count: usize, i: usize, layout: NavLayout) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = follow_live_panel_rect(cw, ch, count, layout);
    (x + 6.0, y + 6.0 + i as f32 * FOLLOW_LIVE_ROW_H, w - 12.0, FOLLOW_LIVE_ROW_H - 2.0)
}

// ───────────────────────────── D19：关注页三栏 + 直播间沉浸页几何 ─────────────────────────────

pub const FOLLOW_COL_W: f32 = 248.0;
pub const FOLLOW_ROW_H: f32 = 54.0;
pub const FOLLOW_MY_ROW_H: f32 = 48.0;

pub fn follow_col_rect(ch: f32) -> (f32, f32, f32, f32) {
    (NAV_W, TOP_H, FOLLOW_COL_W, (ch - TOP_H).max(1.0))
}
pub fn follow_back_rect() -> (f32, f32, f32, f32) {
    (NAV_W + 12.0, TOP_H + 10.0, 86.0, 32.0)
}
pub fn follow_sort_rect() -> (f32, f32, f32, f32) {
    (NAV_W + FOLLOW_COL_W - 104.0, TOP_H + 10.0, 92.0, 32.0)
}
pub fn follow_search_rect() -> (f32, f32, f32, f32) {
    (NAV_W + 12.0, TOP_H + 50.0, FOLLOW_COL_W - 24.0, 36.0)
}
pub fn follow_live_y0() -> f32 {
    TOP_H + 98.0
}
pub fn follow_my_label_y(n_live: usize) -> f32 {
    follow_live_y0() + n_live as f32 * FOLLOW_ROW_H + 10.0
}
pub fn follow_live_rect(i: usize, scroll: f32) -> (f32, f32, f32, f32) {
    (NAV_W + 6.0, follow_live_y0() + i as f32 * FOLLOW_ROW_H - scroll, FOLLOW_COL_W - 12.0, FOLLOW_ROW_H)
}
pub fn follow_my_rect(i: usize, n_live: usize, scroll: f32) -> (f32, f32, f32, f32) {
    (NAV_W + 6.0, follow_my_label_y(n_live) + 30.0 + i as f32 * FOLLOW_MY_ROW_H - scroll, FOLLOW_COL_W - 12.0, FOLLOW_MY_ROW_H)
}
pub fn follow_list_max_scroll(ch: f32, n_live: usize, n_users: usize) -> f32 {
    let total_h = follow_my_label_y(n_live) + 30.0 + n_users as f32 * FOLLOW_MY_ROW_H + 20.0 - TOP_H;
    (total_h - (ch - TOP_H)).max(0.0)
}

pub fn follow_grid_area(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let x = NAV_W + FOLLOW_COL_W + 16.0;
    (x, TOP_H + 14.0, (cw - x - 16.0).max(120.0), (ch - TOP_H - 14.0).max(1.0))
}
pub fn follow_grid_cols(cw: f32) -> usize {
    let (_, _, w, _) = follow_grid_area(cw, 100.0);
    (((w + 14.0) / (168.0 + 14.0)).floor() as usize).clamp(2, 6)
}
/// 返回 (x, y, 卡宽, 封面高, 行高)
pub fn follow_grid_card(cw: f32, ch: f32, i: usize, scroll: f32) -> (f32, f32, f32, f32, f32) {
    let (gx, gy, gw, _) = follow_grid_area(cw, ch);
    let cols = follow_grid_cols(cw);
    let gap = 14.0f32;
    let w = (gw - gap * (cols as f32 - 1.0)) / cols as f32;
    let cover_h = w * 1.22;
    let row_h = cover_h + 50.0;
    let col = i % cols;
    let row = i / cols;
    (gx + col as f32 * (w + gap), gy + row as f32 * (row_h + gap) - scroll, w, cover_h, row_h)
}
pub fn follow_grid_max_scroll(cw: f32, ch: f32, n: usize) -> f32 {
    if n == 0 {
        return 0.0;
    }
    let (_, gy, _, gh) = follow_grid_area(cw, ch);
    let cols = follow_grid_cols(cw);
    let rows = (n + cols - 1) / cols;
    let (_, _, _, _, row_h) = follow_grid_card(cw, ch, 0, 0.0);
    let total = (gy - TOP_H) + rows as f32 * (row_h + 14.0) - 14.0;
    (total - gh).max(0.0)
}

/// 直播间评论流逐字换行用的保守字宽（与评论区一致，宁可比实际字形略宽，避免绘制时右缘被裁切）。
fn live_chat_char_w(c: char, size: f32) -> f32 {
    let u = c as u32;
    if u == 0x200D || u == 0xFE0F || u == 0xFE0E || (0x0300..=0x036F).contains(&u) || c == '\r' || c == '\n' {
        return 0.0;
    }
    if c.is_ascii() {
        let k = match c {
            '\t' => 1.50,
            ' ' => 0.34,
            'i' | 'l' | 'I' | '!' | '.' | ',' | ':' | ';' | '\'' | '|' => 0.34,
            'j' => 0.38,
            'f' | 't' | 'r' | '(' | ')' | '[' | ']' | '-' | '/' | '\\' | '"' | '`' => 0.48,
            'm' | 'w' | 'M' | 'W' | '@' | '%' | '&' => 1.02,
            'A'..='Z' => 0.80,
            'a'..='z' => 0.66,
            '0'..='9' => 0.66,
            _ => 0.66,
        };
        size * k
    } else if u >= 0x1F000 || (0x2190..=0x2BFF).contains(&u) {
        size * 1.35
    } else {
        size * 1.06
    }
}

/// 直播间评论流：把「昵称：正文」拼成整条消息并按可用宽度逐字换行（不截断、不加省略号）。
/// 返回 (整条显示串, 昵称+全角冒号的字符数, 每行字符区间)。侧栏拖拽/窗口缩放时用新宽度重算即可自适应。
fn live_chat_wrap(user: &str, text: &str, size: f32, max_w: f32) -> (String, usize, Vec<(usize, usize)>) {
    let user = if user.is_empty() { "观众" } else { user };
    let mut s = String::with_capacity(user.len() + text.len() + 4);
    s.push_str(user);
    s.push('：');
    let prefix = s.chars().count();
    s.push_str(text);
    let chars: Vec<char> = s.chars().collect();
    let max_w = max_w.max(1.0);
    let mut lines: Vec<(usize, usize)> = Vec::new();
    let mut line_start = 0usize;
    let mut w = 0.0f32;
    for (i, &ch) in chars.iter().enumerate() {
        if ch == '\n' {
            lines.push((line_start, i));
            line_start = i + 1;
            w = 0.0;
            continue;
        }
        if ch == '\r' { continue; }
        let cw = live_chat_char_w(ch, size);
        if w + cw > max_w && i > line_start {
            lines.push((line_start, i));
            line_start = i;
            w = cw;
        } else {
            w += cw;
        }
    }
    if line_start <= chars.len() {
        lines.push((line_start, chars.len()));
    }
    if lines.is_empty() {
        lines.push((0, 0));
    }
    (s, prefix, lines)
}

/// 直播间评论区字号档位：0=标准（默认，16k）/ 1=更大（1.32×，与设置中心「更大」同比例）。
pub fn live_chat_font_scale(level: u8) -> f32 {
    if level == 0 { 1.0 } else { FONT_LEVEL_FACTORS[2] }
}
pub fn live_chat_font_label(level: u8) -> &'static str {
    if level == 0 { "标准" } else { "更大" }
}
/// 右下控制行字号胶囊文案（两档字数相同，切换时胶囊宽度不跳动）。
pub const LIVE_CHAT_FONT_PILL_TEXT: [&str; 2] = ["字号 标准", "字号 更大"];
pub fn live_chat_font_pill_label(level: u8) -> &'static str {
    LIVE_CHAT_FONT_PILL_TEXT[if level == 0 { 0 } else { 1 }]
}
/// 直播间评论区聊天流滚动几何（列表区 + 滚动条滑块）。
pub struct LiveChatScrollGeom {
    pub list_x: f32,
    pub list_top: f32,
    pub list_w: f32,
    pub list_bot: f32,
    pub view_h: f32,
    pub max_scroll: f32,
    /// 当前生效的内容顶部偏移（像素；follow=true 时恒等于 max_scroll，贴底显示最新消息）
    pub y0: f32,
    pub track: (f32, f32, f32, f32),
    pub thumb: (f32, f32, f32, f32),
    pub scrollbar_pad: f32,
}
impl LiveChatScrollGeom {
    /// 内容高度超出可视区（可以滚动）
    pub fn scrollable(&self) -> bool {
        self.max_scroll > 0.5
    }
    /// 指针是否落在聊天列表纵向区域（滚轮滚动用，横向由调用方按侧栏宽度判断）
    pub fn in_rows(&self, my: f32) -> bool {
        my >= self.list_top && my <= self.list_bot
    }
    /// 命中滚动条加宽热区：Some(true)=按在滑块上（可拖动），Some(false)=按在轨道空白（翻页）。
    pub fn scrollbar_hit(&self, mx: f32, my: f32) -> Option<bool> {
        if !self.scrollable() || !self.in_rows(my) {
            return None;
        }
        let t = self.track;
        let pad = self.scrollbar_pad;
        if mx >= t.0 - pad && mx <= t.0 + t.2 + pad && my >= t.1 - pad && my <= t.1 + t.3 + pad {
            let th = self.thumb;
            Some(my >= th.1 && my <= th.1 + th.3)
        } else {
            None
        }
    }
}
/// 由评论流总高度（全部消息换行后累加）计算列表几何、有效顶部偏移与滚动条滑块位置。
pub fn live_chat_scroll_geom_from(cw: f32, ch: f32, total_h: f32, chat_font: u8, scroll: f32, follow: bool) -> LiveChatScrollGeom {
    let k = live_k(cw);
    let (px, _, pw, _) = live_panel_rect(cw, ch);
    let tbh = LIVE_TOP_BLOCK_H * k;
    let hr = live_hide_enter_rect(cw, ch);
    let list_x = px + 22.0 * k;
    let list_w = (pw - 44.0 * k).max(60.0);
    let list_top = tbh + 10.0 * k;
    let list_bot = (hr.1 - 6.0 * k).max(list_top + 30.0 * k);
    let view_h = (list_bot - list_top).max(1.0);
    let max_scroll = (total_h - view_h).max(0.0);
    let y0 = if follow { max_scroll } else { scroll.clamp(0.0, max_scroll) };
    let sb_w = 4.0 * k;
    let sb_x = px + pw - 14.0 * k;
    let track = (sb_x, list_top + 2.0 * k, sb_w, (list_bot - list_top - 4.0 * k).max(8.0));
    let min_thumb = (28.0 * k).min(track.3);
    let thumb_h = (track.3 * (view_h / total_h.max(1.0))).max(min_thumb).min(track.3);
    let frac = if max_scroll > 0.5 { (y0 / max_scroll).clamp(0.0, 1.0) } else { 1.0 };
    let thumb_y = track.1 + (track.3 - thumb_h) * frac;
    let thumb = (sb_x, thumb_y, sb_w, thumb_h);
    LiveChatScrollGeom { list_x, list_top, list_w, list_bot, view_h, max_scroll, y0, track, thumb, scrollbar_pad: 8.0 * k }
}
/// 按当前（已按屏蔽开关过滤的）评论流计算滚动几何。
pub fn live_chat_scroll_geom(cw: f32, ch: f32, chats: &[LiveChatUi], chat_font: u8, scroll: f32, follow: bool) -> LiveChatScrollGeom {
    let k = live_k(cw);
    let (_, _, pw, _) = live_panel_rect(cw, ch);
    let list_w = (pw - 44.0 * k).max(60.0);
    let sc = live_chat_font_scale(chat_font);
    let fsize = 16.0 * k * sc;
    let line_h = 23.0 * k * sc;
    let msg_gap = 11.0 * k * sc;
    let mut total_h = 0.0f32;
    for c in chats {
        let (_, _, lines) = live_chat_wrap(c.user, c.text, fsize, list_w);
        total_h += lines.len() as f32 * line_h + msg_gap;
    }
    live_chat_scroll_geom_from(cw, ch, total_h, chat_font, scroll, follow)
}
/// 单条评论按当前侧栏宽度与字号换行后的占位高度（丢弃最旧消息时用于保持上滚阅读位置不跳动）。
pub fn live_chat_msg_height(cw: f32, ch: f32, user: &str, text: &str, chat_font: u8) -> f32 {
    let k = live_k(cw);
    let (_, _, pw, _) = live_panel_rect(cw, ch);
    let list_w = (pw - 44.0 * k).max(60.0);
    let sc = live_chat_font_scale(chat_font);
    let fsize = 16.0 * k * sc;
    let line_h = 23.0 * k * sc;
    let msg_gap = 11.0 * k * sc;
    let (_, _, lines) = live_chat_wrap(user, text, fsize, list_w);
    lines.len() as f32 * line_h + msg_gap
}

/// 直播间 UI 缩放系数：以 2560 宽参考稿（官方直播页 2560×1229，右侧栏 538px）为 1.0 设计基准，
/// 随窗口宽度等比缩放并夹在 [0.85, 1.0]。
/// 下限不能太低：之前 0.50 让 1280~1600 宽小窗的底栏图标缩到 22px、文字 8px 几乎看不清；
/// 0.85 保证小窗底栏按钮仍有 ~37px、正文 ~13.6px，同时窗口 ≥2176 宽后继续平滑放大到 1.0。
pub fn live_k(cw: f32) -> f32 {
    (cw / 2560.0).clamp(0.85, 1.0)
}
/// 直播间右侧观众/互动侧栏默认宽度：参考稿 538/2560 ≈ 21%。
pub const LIVE_PANEL_BASE_W: f32 = 538.0;
/// 用户拖拽侧栏的宽度限位（乘 live_k；随窗口缩放保持与 UI 比例协调）。
pub const LIVE_PANEL_MIN_W: f32 = 440.0;
pub const LIVE_PANEL_MAX_W: f32 = 760.0;
pub const LIVE_PANEL_W_RATIO: f32 = 0.211;
pub fn live_panel_w(cw: f32) -> f32 {
    live_panel_width_for(cw)
}
/// 视频区右边界：侧栏展开时让出侧栏宽度；折叠（或网页全屏）时视频铺满整窗。
pub fn live_video_right_ex(cw: f32, panel_open: bool) -> f32 {
    if panel_open {
        (cw - live_panel_w(cw)).max(160.0)
    } else {
        cw
    }
}
/// 视频区右边界（侧栏展开）。
pub fn live_video_right(cw: f32) -> f32 {
    live_video_right_ex(cw, true)
}
pub fn live_right_limit(cw: f32, panel_open: bool) -> f32 {
    live_video_right_ex(cw, panel_open)
}
/// 左上返回键（2560 宽设计稿）：24..76。
pub fn live_back_rect(cw: f32) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    (24.0 * k, 18.0 * k, 52.0 * k, 52.0 * k)
}
/// 主播信息玻璃胶囊基准 x（2560 宽设计稿）：返回键右缘 76 之后留 12px 玻璃间隔，
/// 胶囊从 88 起；头像圆左缘 102，与返回键净距 26px，不再贴在一起。
pub const LIVE_ANCHOR_X: f32 = 88.0;
/// 左上主播信息玻璃胶囊（头像 + 昵称/点赞 + 加粉丝团 + 加会员 + 「…」）。
/// 宽度跟随关注态：未关注时右缘紧贴「…」按钮右缘（88+272+36=396），已关注时到「加会员 + …」右缘（500），
/// 不再固定 412k 导致未关注态胶囊右侧多出一截空阴影。
pub fn live_anchor_capsule_rect_ex(cw: f32, followed: bool) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    let w = if followed { 412.0 } else { 308.0 };
    (LIVE_ANCHOR_X * k, 14.0 * k, w * k, 58.0 * k)
}
/// 兼容旧签名（默认已关注态胶囊）。
pub fn live_anchor_capsule_rect(cw: f32) -> (f32, f32, f32, f32) {
    live_anchor_capsule_rect_ex(cw, true)
}
/// 「…」更多（分享）：已关注时排在「加粉丝团 + 加会员」右侧；未关注时紧挨「关注」按钮。
pub fn live_more_rect_ex(cw: f32, followed: bool) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    let x = if followed { LIVE_ANCHOR_X + 376.0 } else { LIVE_ANCHOR_X + 272.0 } * k;
    (x, 25.0 * k, 36.0 * k, 36.0 * k)
}
pub fn live_more_rect(cw: f32) -> (f32, f32, f32, f32) {
    live_more_rect_ex(cw, true)
}
/// 「加会员」棕金胶囊（仅已关注时展示）。
pub fn live_member_pill_rect(cw: f32) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    ((LIVE_ANCHOR_X + 286.0) * k, 24.0 * k, 88.0 * k, 38.0 * k)
}
/// 主播昵称右侧的关注胶囊：未关注 = 粉色「关注 +」；已关注 = 金色「加粉丝团」。
pub fn live_follow_pill_rect_ex(cw: f32, followed: bool) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    if followed {
        ((LIVE_ANCHOR_X + 162.0) * k, 24.0 * k, 118.0 * k, 38.0 * k)
    } else {
        ((LIVE_ANCHOR_X + 162.0) * k, 25.0 * k, 98.0 * k, 36.0 * k)
    }
}
/// 兼容旧签名（默认已关注态胶囊）。
pub fn live_follow_pill_rect(cw: f32, _nickname: &str) -> (f32, f32, f32, f32) {
    live_follow_pill_rect_ex(cw, true)
}
/// 侧栏展开态：标题行最左的「折叠侧栏」按钮命中区（36×36，图标≡+→，标题从 px+56 起）。
pub fn live_panel_toggle_rect(cw: f32) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    let (px, _, _, _) = live_panel_rect(cw, 100.0);
    (px + 12.0 * k, 10.0 * k, 36.0 * k, 36.0 * k)
}
/// 侧栏展开态标题文字起始 x（在折叠按钮右缘 px+48 后留 8px 间距，图标右缘 px+38.5）。
pub fn live_panel_head_x(cw: f32) -> f32 {
    let k = live_k(cw);
    let (px, _, _, _) = live_panel_rect(cw, 100.0);
    px + 56.0 * k
}
/// 侧栏折叠态：右上角「展开侧栏 + Top3 头像 + 在线人数」胶囊（窗口态让出右上角窗口按钮；
/// 全屏/网页全屏没有窗口按钮，胶囊直接贴右缘，保留评论区展开入口）。
pub fn live_panel_expand_rect_ex(cw: f32, fullscreen: bool) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    let w = 172.0 * k;
    let right = if fullscreen { cw - 14.0 } else { cw - WIN_BTN_COUNT as f32 * WIN_BTN_W - 14.0 };
    ((right - w).max(8.0), 9.0 * k, w, 44.0 * k)
}
pub fn live_panel_expand_rect(cw: f32) -> (f32, f32, f32, f32) {
    live_panel_expand_rect_ex(cw, false)
}
pub fn live_panel_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let w = live_panel_w(cw);
    ((cw - w).max(0.0), 0.0, w, ch)
}
/// 直播间顶栏交互控件命中判定（含 6px 外扩）。供 render.rs 的 WM_NCHITTEST 排除标题栏拖动区：
/// 直播间左上「返回 + 主播胶囊」与右上「侧栏折叠按钮 / 折叠态展开胶囊」都落在 y<TOP_H 内，
/// 若不排除会被系统当成 HTCAPTION 拖窗吞掉真实鼠标点击（表现为悬停正常但点击无响应）。
pub fn live_room_topbar_client_at(lx: f32, ly: f32, cw: f32) -> bool {
    let st = LIVE_CHROME.with(|c| c.get());
    if st & 1 == 0 {
        return false;
    }
    let pad = 6.0;
    let hit = |r: (f32, f32, f32, f32)| {
        lx >= r.0 - pad && lx <= r.0 + r.2 + pad && ly >= r.1 - pad && ly <= r.1 + r.3 + pad
    };
    // 左上：返回键 + 主播信息胶囊（关注/粉丝团/会员/更多；宽度随关注态收缩）
    if hit(live_back_rect(cw)) || hit(live_anchor_capsule_rect_ex(cw, st & 4 != 0)) {
        return true;
    }
    if st & 2 != 0 {
        // 展开态：侧栏标题行整行（折叠按钮、在线观众标题）都留在客户区
        let (px, _, _, _) = live_panel_rect(cw, 100.0);
        if lx >= px - pad {
            return true;
        }
    } else if hit(live_panel_expand_rect_ex(cw, st & 8 != 0)) {
        // 折叠态：右上角展开胶囊（全屏时贴右缘）
        return true;
    }
    false
}
/// 侧栏顶部浅色圆角块高度（在线观众标题 + 三 Tab + Top3 席位）。
pub const LIVE_TOP_BLOCK_H: f32 = 295.0;
pub fn live_tab_width(cw: f32, i: usize) -> f32 {
    let k = live_k(cw);
    match i {
        0 => 62.0 * k,
        1 => 178.0 * k,
        _ => 132.0 * k,
    }
}
pub fn live_tab_rect(cw: f32, i: usize) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    let (px, _, _, _) = live_panel_rect(cw, 100.0);
    let mut x = px + 22.0 * k;
    for j in 0..i.min(2) {
        x += live_tab_width(cw, j) + 10.0 * k;
    }
    (x, 58.0 * k, live_tab_width(cw, i), 36.0 * k)
}
/// 侧栏顶部 Top3 观众席位行（i = 0..3）。
pub fn live_rank_seat_rect(cw: f32, i: usize) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    let (px, _, pw, _) = live_panel_rect(cw, 100.0);
    (px + 8.0 * k, 118.0 * k + i as f32 * 59.5 * k, pw - 16.0 * k, 59.5 * k)
}
/// 侧栏底部「屏蔽『来了』进场消息」开关行（紧贴输入框上方）。
pub fn live_hide_enter_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    let (px, _, pw, _) = live_panel_rect(cw, ch);
    let (_, iy, _, _) = live_input_rect(cw, ch);
    (px + 10.0 * k, (iy - 38.0 * k).max(0.0), (pw - 20.0 * k).max(80.0), 32.0 * k)
}
/// 侧栏底部输入框「与大家互动一下…」。
pub fn live_input_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    let (px, _, pw, _) = live_panel_rect(cw, ch);
    (px + 10.0 * k, (ch - 79.0 * k).max(0.0), (pw - 20.0 * k).max(80.0), 58.0 * k)
}
pub fn live_send_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    let (x, y, w, h) = live_input_rect(cw, ch);
    (x + w - 48.0 * k, y + (h - 44.0 * k) * 0.5, 44.0 * k, 44.0 * k)
}
pub fn live_emoji_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    let (x, y, w, h) = live_input_rect(cw, ch);
    (x + w - 94.0 * k, y + (h - 44.0 * k) * 0.5, 44.0 * k, 44.0 * k)
}
/// 视频区左下：暂停 / 刷新 圆钮 44×44。
pub fn live_pause_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    (24.0 * k, (ch - 72.0 * k).max(4.0), 44.0 * k, 44.0 * k)
}
pub fn live_refresh_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    (74.0 * k, (ch - 72.0 * k).max(4.0), 44.0 * k, 44.0 * k)
}
/// 底部右侧控制文案（对齐官方：仅清晰度名，如「原画 / 蓝光 1080P」）。
pub fn live_quality_label(lr: &LiveRoomUi) -> String {
    lr.quality.to_string()
}
/// 视频区右下控制行（对齐官方：清晰度 / 字号 / 弹幕 / 礼物特效 / 音量 / 小窗 / 网页全屏 / 全屏）。
pub struct LiveCtlRow {
    pub qual: (f32, f32, f32, f32),
    /// 评论区字号胶囊（「字号 标准」/「字号 更大」）；极端窄视频区放不下时宽高为 0（收起不绘制）
    pub font: (f32, f32, f32, f32),
    pub dm: (f32, f32, f32, f32),
    pub gift: (f32, f32, f32, f32),
    pub vol: (f32, f32, f32, f32),
    pub pip: (f32, f32, f32, f32),
    pub webfs: (f32, f32, f32, f32),
    pub fs: (f32, f32, f32, f32),
}
pub fn live_ctl_row(cw: f32, ch: f32, qtxt: &str, panel_open: bool) -> LiveCtlRow {
    let k = live_k(cw);
    let vr = live_video_right_ex(cw, panel_open);
    let y = (ch - 72.0 * k).max(4.0);
    let sz = 44.0 * k;
    let step = 46.0 * k;
    let fs = (vr - 22.0 * k - sz, y, sz, sz);
    let webfs = (fs.0 - step, y, sz, sz);
    let pip = (webfs.0 - step, y, sz, sz);
    let vol = (pip.0 - step, y, sz, sz);
    let gift = (vol.0 - step, y, sz, sz);
    let dm = (gift.0 - step, y, sz, sz);
    // 左下暂停/刷新按钮（24k..118k）右侧留 8k 热区
    let left_reserve = 126.0 * k;
    let q_min = 68.0 * k;
    // 评论区字号胶囊：放在清晰度胶囊左侧（原画之前），文字两档同宽；太窄放不下时收起，优先保证清晰度胶囊不压左下按钮。
    // 34k 内边距：fit_text 的省略号预留（0.8em）大于 15k 字号下的剩余余量，26k 会把「字号 标准」截成「字号 标…」
    let natural_fw = (est_text_w(LIVE_CHAT_FONT_PILL_TEXT[0], 15.0 * k) + 34.0 * k).max(64.0 * k);
    let max_fw = vr - 304.0 * k - left_reserve - q_min;
    let fw = if max_fw >= 52.0 * k { natural_fw.min(max_fw) } else { 0.0 };
    let font = if fw > 0.0 { (dm.0 - 4.0 * k - fw, y, fw, sz) } else { (0.0, 0.0, 0.0, 0.0) };
    // 清晰度胶囊：文案 + 右侧下拉箭头（12k），左右各留 12k 内边距；无多档时箭头不画但宽度不变。
    // 窄窗口/侧栏拉宽时视频区会变窄：胶囊最大宽度受「左下暂停/刷新按钮右侧热区 + 8k 间隙」约束，
    // 太窄就压缩胶囊（绘制时 fit_text 省略），避免清晰度胶囊压到左下按钮或伸出视频区。
    let avail_q = (vr - 304.0 * k - fw - left_reserve).max(q_min);
    let qw = (est_text_w(qtxt, 16.0 * k) + 48.0 * k).max(q_min).min(avail_q);
    let qx = if fw > 0.0 { font.0 - 4.0 * k - qw } else { dm.0 - 4.0 * k - qw };
    let qual = (qx, y, qw, sz);
    LiveCtlRow { qual, font, dm, gift, vol, pip, webfs, fs }
}
pub fn live_quality_rect_ex(cw: f32, ch: f32, qtxt: &str, panel_open: bool) -> (f32, f32, f32, f32) {
    live_ctl_row(cw, ch, qtxt, panel_open).qual
}
pub fn live_quality_rect(cw: f32, ch: f32, qtxt: &str) -> (f32, f32, f32, f32) {
    live_quality_rect_ex(cw, ch, qtxt, true)
}
pub fn live_nav_rects(cw: f32, ch: f32, panel_open: bool) -> ((f32, f32, f32, f32), (f32, f32, f32, f32)) {
    let k = live_k(cw);
    let right = live_video_right_ex(cw, panel_open);
    let cx = (right - 34.0 * k).max(24.0);
    let cy = ch * 0.5;
    let (w, h) = (40.0 * k, 46.0 * k);
    ((cx - w * 0.5, cy - h - 3.0 * k, w, h), (cx - w * 0.5, cy + 3.0 * k, w, h))
}
/// v1.0.85 U07e：直播间分享面板与视频分享面板同构（二维码 + 链接 + 复制链接 / 复制口令）。
pub fn live_share_panel_rect(cw: f32) -> (f32, f32, f32, f32) {
    let w = 300.0;
    ((cw - w - 16.0).max(8.0), 60.0, w, 388.0)
}
pub fn live_share_qr_rect(cw: f32) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = live_share_panel_rect(cw);
    let qs = 164.0;
    (x + (w - qs) * 0.5, y + 46.0, qs, qs)
}
pub fn live_share_copy_rect(cw: f32) -> (f32, f32, f32, f32) {
    let (x, y, w, h) = live_share_panel_rect(cw);
    (x + 20.0, y + h - 104.0, w - 40.0, 36.0)
}
pub fn live_share_token_rect(cw: f32) -> (f32, f32, f32, f32) {
    let (x, y, w, h) = live_share_panel_rect(cw);
    (x + 20.0, y + h - 60.0, w - 40.0, 36.0)
}
pub fn live_share_close_rect(cw: f32) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = live_share_panel_rect(cw);
    (x + w - 36.0, y + 8.0, 26.0, 26.0)
}

/// D19 关注页三栏命中测试（在 hit_test 中位于登录弹窗/右键菜单/分享面板之后）。
fn follow_page_hit(cw: f32, ch: f32, m: &HitCtx, mx: f32, my: f32) -> UiHit {
    let in_r = |r: (f32, f32, f32, f32)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3;
    let theater = m.follow_theater;
    if !theater {
        // 左导航（关注页左导航始终可见）
        for i in 0..7 {
            if i == 2 {
                continue;
            }
            if in_r(nav_item_rect(i)) {
                return UiHit::Nav(i);
            }
        }
        if mx < NAV_W {
            return UiHit::FollowSwallow;
        }
        // 顶栏搜索框（与主界面同一几何）
        if in_r(search_rect_ex(cw, m.logged_in, false)) {
            return UiHit::Search;
        }
        if in_r(follow_back_rect()) {
            return UiHit::FollowBack;
        }
        if in_r(follow_sort_rect()) {
            return UiHit::FollowSort;
        }
        if in_r(follow_search_rect()) {
            return UiHit::FollowSearch;
        }
        let (col_x, _, col_w, _) = follow_col_rect(ch);
        if mx >= col_x && mx <= col_x + col_w {
            if my >= TOP_H + 96.0 && my <= ch {
                // 按屏幕坐标从后往前命中（视觉上更靠下的行优先）
                for i in (0..m.follow_live_rows).rev() {
                    let r = follow_live_rect(i, m.follow_list_scroll);
                    if r.1 >= TOP_H + 96.0 - 44.0 && r.1 + r.3 <= ch + 0.1 && in_r(r) {
                        return UiHit::FollowColLive(i);
                    }
                }
                for i in (0..m.follow_users).rev() {
                    let r = follow_my_rect(i, m.follow_live_rows, m.follow_list_scroll);
                    if r.1 >= TOP_H + 96.0 - 20.0 && r.1 + r.3 <= ch + 0.1 && in_r(r) {
                        return UiHit::FollowUserRow(i);
                    }
                }
            }
            return UiHit::FollowSwallow;
        }
    }
    // P0/P1：右侧中栏播放器 + 互动栏 + 控制条
    if m.follow_live_preview {
        // P1-2：直播预览——不显示互动栏/弹幕/进度条，只保留精简控制条 + 点击画面进直播间。
        let ll = follow_live_ctrl_layout(cw, ch, theater);
        if in_r(ll.pause) {
            return UiHit::FollowLiveCtrl(0);
        }
        if in_r(ll.refresh) {
            return UiHit::FollowLiveCtrl(1);
        }
        if in_r(ll.auto) {
            return UiHit::FollowLiveCtrl(2);
        }
        if in_r(ll.volume) {
            return UiHit::FollowLiveCtrl(3);
        }
        if in_r(ll.more) {
            return UiHit::FollowLiveCtrl(4);
        }
        let (px, py, pw, ph) = follow_player_rect_ex(cw, ch, theater, true);
        if mx >= px && mx <= px + pw && my >= py && my <= py + ph {
            return UiHit::FollowVideo;
        }
        return UiHit::FollowSwallow;
    }
    for i in 0..=6u8 {
        if in_r(follow_rail_rect(cw, ch, theater, i)) {
            return UiHit::FollowRail(i);
        }
    }
    let cl = follow_controls_layout(cw, ch, theater);
    if in_r(cl.progress) {
        return UiHit::FollowProgress;
    }
    if in_r(cl.play) {
        return UiHit::FollowCtrl(0);
    }
    if in_r(cl.danmaku) {
        return UiHit::FollowCtrl(1);
    }
    if in_r(cl.auto) {
        return UiHit::FollowCtrl(2);
    }
    if in_r(cl.clear) {
        return UiHit::FollowCtrl(3);
    }
    if in_r(cl.quality) {
        return UiHit::FollowCtrl(4);
    }
    if in_r(cl.speed) {
        return UiHit::FollowCtrl(5);
    }
    if in_r(cl.pip) {
        return UiHit::FollowCtrl(6);
    }
    if in_r(cl.volume) {
        return UiHit::FollowCtrl(7);
    }
    if in_r(cl.fs) {
        return UiHit::FollowCtrl(8);
    }
    let (px, py, pw, ph) = follow_player_rect(cw, ch, theater);
    if mx >= px && mx <= px + pw && my >= py && my <= py + ph {
        return UiHit::FollowVideo;
    }
    UiHit::FollowSwallow
}

/// 直播间主播昵称下方副标题文案（本场点赞 / 在线人数 / 直播中）。
/// 本场点赞短文案（对齐官方胶囊「1631本场点赞」的紧凑单行；万级以上用「万/亿」避免被截断）。
fn live_room_sub_text(lr: &LiveRoomUi) -> String {
    if lr.like_total > 0 {
        let n = lr.like_total;
        if n >= 100_000_000 {
            format!("{:.1}亿本场点赞", n as f64 / 100_000_000.0)
        } else if n >= 10_000 {
            format!("{:.1}万本场点赞", n as f64 / 10_000.0)
        } else {
            format!("{}本场点赞", n)
        }
    } else if lr.online > 0 {
        format!("{}人在线", lr.online)
    } else {
        "直播中".to_string()
    }
}

/// 清晰度下拉：锚定在右下「原画」按钮上方展开。
pub fn live_quality_menu_rect(cw: f32, pill: (f32, f32, f32, f32), count: usize, panel_open: bool) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    // 菜单至少 172k 宽，保证「蓝光 1080P60」「超清 720P60」等最长档位名完整展示不省略。
    let w = pill.2.max(172.0 * k);
    let h = count as f32 * 40.0 * k + 8.0 * k;
    let x = pill.0.min((live_video_right_ex(cw, panel_open) - w - 8.0 * k).max(8.0));
    (x, (pill.1 - 6.0 * k - h).max(8.0), w, h)
}

pub fn live_quality_option_rect(cw: f32, menu: (f32, f32, f32, f32), i: usize) -> (f32, f32, f32, f32) {
    let k = live_k(cw);
    (menu.0 + 4.0 * k, menu.1 + 4.0 * k + i as f32 * 40.0 * k, menu.2 - 8.0 * k, 40.0 * k)
}

/// 观众榜默认头像底色（按昵称稳定散列到 8 色盘，无头像图时使用）。
fn live_avatar_rgb(name: &str) -> (f32, f32, f32) {
    const PAL: [(f32, f32, f32); 8] = [
        (0.36, 0.45, 0.78),
        (0.62, 0.42, 0.72),
        (0.78, 0.48, 0.40),
        (0.34, 0.60, 0.60),
        (0.72, 0.56, 0.32),
        (0.48, 0.53, 0.76),
        (0.70, 0.42, 0.56),
        (0.42, 0.58, 0.44),
    ];
    let mut h: u32 = 2166136261;
    for b in name.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(16777619);
    }
    PAL[(h as usize) % PAL.len()]
}

/// D19 直播间全宽沉浸页命中测试。
fn live_room_hit(cw: f32, ch: f32, m: &HitCtx, mx: f32, my: f32) -> UiHit {
    let in_r = |r: (f32, f32, f32, f32)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3;
    if m.live_share_open {
        if in_r(live_share_copy_rect(cw)) {
            return UiHit::LiveShareCopy;
        }
        if in_r(live_share_token_rect(cw)) {
            return UiHit::LiveShareToken;
        }
        return UiHit::LiveShareClose;
    }
    // 清晰度下拉展开时优先命中选项；右下「原画」按钮可点。控制行隐藏（无操作自动隐藏）时不响应。
    let open = m.live_panel_open;
    let row = live_ctl_row(cw, ch, "", open);
    if m.live_ctl_show {
        if let Some(pill) = m.live_qual_pill {
            if m.live_quality_menu_open && m.live_quality_count > 1 {
                let mr = live_quality_menu_rect(cw, pill, m.live_quality_count, open);
                if in_r(mr) {
                    for i in 0..m.live_quality_count {
                        if in_r(live_quality_option_rect(cw, mr, i)) {
                            return UiHit::LiveQualityPick(i);
                        }
                    }
                    return UiHit::LiveSwallow;
                }
            }
            if in_r(pill) {
                return UiHit::LiveQuality;
            }
        }
    }
    if in_r(live_back_rect(cw)) {
        return UiHit::LiveBack;
    }
    // 主播信息胶囊：关注/加粉丝团 / 加会员（仅已关注）/ 「…」分享
    if let Some(fp) = m.live_follow_pill {
        if in_r(fp) {
            return UiHit::LiveFollow;
        }
    }
    if m.live_followed && in_r(live_member_pill_rect(cw)) {
        return UiHit::LiveMember;
    }
    if in_r(live_more_rect_ex(cw, m.live_followed)) {
        return UiHit::LiveMore;
    }
    // 视频区左下：暂停 / 刷新；右下：字号 / 清晰度 / 弹幕 / 礼物特效 / 音量 / 小窗 / 网页全屏 / 全屏
    if m.live_ctl_show {
        if in_r(live_pause_rect(cw, ch)) {
            return UiHit::PlayPause;
        }
        if in_r(live_refresh_rect(cw, ch)) {
            return UiHit::LiveRefresh;
        }
        if row.font.2 > 1.0 && in_r(row.font) {
            return UiHit::LiveFontSize;
        }
        if in_r(row.dm) {
            return UiHit::DanmakuToggle;
        }
        if in_r(row.gift) {
            return UiHit::LiveGiftFx;
        }
        if in_r(row.vol) {
            return UiHit::VolumeIcon;
        }
        if in_r(row.pip) {
            return UiHit::Pip;
        }
        if in_r(row.webfs) {
            return UiHit::LiveWebFull;
        }
        if in_r(row.fs) {
            return UiHit::Fullscreen;
        }
    }
    // 右侧侧栏：展开态可折叠 / 切 Tab / 输入；折叠态命中右上角展开胶囊
    if open {
        let (px, _, pw, _) = live_panel_rect(cw, ch);
        if mx >= px && mx <= px + pw {
            if in_r(live_panel_toggle_rect(cw)) {
                return UiHit::LivePanelToggle;
            }
            for i in 0..3 {
                if in_r(live_tab_rect(cw, i)) {
                    return UiHit::LivePanelTab(i);
                }
            }
            if in_r(live_hide_enter_rect(cw, ch)) {
                return UiHit::LiveHideEnter;
            }
            if in_r(live_input_rect(cw, ch)) {
                if in_r(live_send_rect(cw, ch)) {
                    return UiHit::LiveSend;
                }
                return UiHit::LiveInput;
            }
            return UiHit::LiveSwallow;
        }
    } else if in_r(live_panel_expand_rect_ex(cw, m.fullscreen && !m.mini)) {
        return UiHit::LivePanelToggle;
    }
    if m.live_ctl_show {
        let (up, down) = live_nav_rects(cw, ch, open);
        if in_r(up) {
            return UiHit::LiveUp;
        }
        if in_r(down) {
            return UiHit::LiveDown;
        }
    }
    UiHit::LiveSwallow
}

pub struct HitCtx<'a> {
    pub fullscreen: bool,
    /// 1.0.34
    pub immersive: bool,
    pub nav_drawer_open: bool,
    /// D9：搜索页左导航抽屉
    pub search_drawer_open: bool,
    pub search_drawer_x: f32,
    pub collection: &'a str,
    /// 1:1 复刻（2026-12-20）：图文作品播放页（D17）。
    pub image_post: bool,
    /// D17+：图文作品图片总数（>1 才参与左右翻页圆钮命中）。
    pub image_count: usize,
    pub clear_screen: bool,
    pub rail_item_level: u8,
    pub mini: bool,
    pub logged_in: bool,
    pub comments_open: bool,
    pub side_panel: u8,
    pub has_video: bool,
    pub show_controls: bool,
    pub quality: &'a str,
    pub speed: &'a str,
    pub quality_menu_open: bool,
    /// 音量滑条浮层当前是否处于展开/拖拽态（未展开时滑条热区不参与命中）。
    pub volume_open: bool,
    pub quality_count: usize,
    pub overlay: OverlayKind,
    pub login_modal: bool,
    pub login_verify: bool,
    pub account_menu: bool,
    pub pick_active: bool,
    pub help_open: bool,
    /// 1.0.21：展开中的设置下拉框（0=无，2=插帧目标，3=插帧档位）
    pub settings_dropdown: u8,
    /// 1.0.61：设置中心模态弹窗数据
    pub settings: SettingsUi<'a>,
    /// v1.0.39：插帧目标下拉框的手动档位数量（含「自动」共 1+count 项）
    pub interp_manual_count: usize,
    pub panel_rows: usize,
    pub panel_scroll: f32,
    // 搜索联想下拉（点击搜索框/输入文字时展示）
    pub search_focus: bool,
    pub search_sug_count: usize,
    pub search_has_text: bool,
    pub follow_live_count: usize,
    pub follow_live_open: bool,
    pub follow_live_scroll: f32,
    // M8
    pub ctx_menu: Option<(f32, f32)>,
    pub share_open: bool,
    pub mine_open: bool,
    pub mine_rows: usize,
    pub mine_scroll: f32,
    pub mine_tab: usize,
    pub mine_view_list: bool,
    pub mine_sort_open: bool,
    pub mine_batch: bool,
    pub mine_search_has_text: bool,
    pub settings_open: bool,
    pub search_hot_count: usize,
    /// 1:1 复刻：历史胶囊流式布局需要真实词条；猜你想搜词条数（3×3 网格）。
    pub search_history: &'a [String],
    pub search_guess_count: usize,
    pub search_results: bool,
    pub report_open: bool,
    pub dm_menu_open: bool,
    // 浏览页（精选 / 搜索完成页）
    pub browse_page: u8,
    pub browse_detail: bool,
    pub hide_immersive_top_icons: bool,
    pub browse_cards_len: usize,
    pub browse_scroll: f32,
    pub browse_single: bool,
    pub search_filter_open: bool,
    pub search_chips: &'a [String],
    pub search_related: &'a [String],
    // 直播广场（BROWSE_LIVE）：频道 / 子标签 / 精选区卡片数（≤4）/ 网格卡片数 / 我的关注头像数
    pub live_chan: usize,
    pub live_sub: usize,
    pub live_feat_len: usize,
    pub live_grid_len: usize,
    pub live_follows_len: usize,
    // D19：关注页三栏 / 直播间沉浸页命中上下文
    pub follow_open: bool,
    pub follow_live_rows: usize,
    pub follow_users: usize,
    pub follow_cards: usize,
    pub follow_list_scroll: f32,
    pub follow_grid_scroll: f32,
    pub follow_theater: bool,
    /// P1-2：当前为关注流直播预览
    pub follow_live_preview: bool,
    pub live_room_open: bool,
    pub live_panel_open: bool,
    /// 当前主播是否已关注（决定顶部胶囊：关注 / 加粉丝团 + 加会员）
    pub live_followed: bool,
    pub live_share_open: bool,
    /// v1.0.72 U07d：清晰度胶囊命中区 / 可选档位数 / 下拉是否展开
    pub live_qual_pill: Option<(f32, f32, f32, f32)>,
    pub live_quality_count: usize,
    pub live_quality_menu_open: bool,
    /// 直播间底部控制行是否可见（隐藏时不响应命中，点击落到 LiveSwallow 仅唤起控制行）
    pub live_ctl_show: bool,
    /// v1.0.85 U07b：直播间顶部关注胶囊命中区（按主播昵称实测宽度定位）
    pub live_follow_pill: Option<(f32, f32, f32, f32)>,
    /// v1.0.72 U08：搜索「用户」页签行数 / 滚动偏移 / 当前搜索页签
    pub search_users_len: usize,
    pub search_users_scroll: f32,
    pub search_tab: u8,
    /// v1.0.72 U09：合集面板是否展开 / 剧集行数
    pub mix_panel_open: bool,
    pub mix_rows_len: usize,
    /// U06 私信聊天命中上下文。
    pub im: ImUi<'a>,
    pub im_chats: &'a [crate::feed::ChatEntry],
}

/// 精选页（浏览页）分类标签：只展示前 8 个主分类，单行排列，选中项红字+红色下划线。
pub const PICK_DISPLAY_COUNT: usize = 8;
pub fn pick_tab_rects(cw: f32, _ch: f32, fullscreen: bool, _comments_open: bool) -> Vec<(f32, f32, f32, f32)> {
    let mut out = Vec::new();
    if fullscreen {
        return out;
    }
    let (_, iw) = browse_inner(cw, BROWSE_PICKS);
    let max_x = iw.0 + iw.1 - 4.0;
    let mut x = iw.0;
    for (_, label) in crate::feed::PICK_TABS.iter().take(PICK_DISPLAY_COUNT) {
        let w = (label.chars().count() as f32 * 15.0 + 26.0).max(54.0);
        if x + w > max_x { break; }
        out.push((x, TOP_H + 8.0, w, 36.0));
        x += w + 14.0;
    }
    out
}

/// 浏览页整块内容区域（不含顶栏）。
pub fn browse_content_rect(cw: f32, ch: f32, page: u8) -> (f32, f32, f32, f32) {
    if page == BROWSE_PICKS || page == BROWSE_LIVE {
        (NAV_W, TOP_H, (cw - NAV_W).max(1.0), (ch - TOP_H).max(1.0))
    } else {
        (0.0, TOP_H, cw.max(1.0), (ch - TOP_H).max(1.0))
    }
}

/// 页面内左右留白后的内容宽度：picks / 直播广场左对齐侧栏+22；search 居中、最大 1536。
fn browse_inner(cw: f32, page: u8) -> ((f32, f32), (f32, f32)) {
    // 返回 ((x, w), (page_left, page_right))
    if page == BROWSE_PICKS || page == BROWSE_LIVE {
        let left = NAV_W + 22.0;
        let right = (cw - 22.0).max(left + 120.0);
        ((left, right - left), (NAV_W, cw))
    } else {
        let (x, w) = search_multi_inner(cw);
        ((x, w), (0.0, cw))
    }
}

pub fn browse_search_back_rect() -> (f32, f32, f32, f32) {
    (16.0, 6.0, 34.0, 34.0)
}

/// D9：搜索页顶栏左上第二个按钮（与返回钮同尺寸 32×32、圆角 10、间距 6）。
pub fn browse_search_sidebar_rect() -> (f32, f32, f32, f32) {
    let b = browse_search_back_rect();
    (b.0 + b.2 + 6.0, b.1, b.2, b.3)
}

/// 从卡片详情返回列表的浮动按钮（位于视频舞台左上）。
pub fn browse_detail_back_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let (sx, sy, _, _) = stage_rect(cw, ch, false, false);
    (sx + 14.0, sy + 14.0, 88.0, 34.0)
}

pub const SEARCH_TABS: [&str; 4] = ["综合", "视频", "用户", "直播"];
pub const SEARCH_WIDE_TAB_W: f32 = 64.0;
pub const SEARCH_WIDE_TAB_GAP: f32 = 22.0;

/// 综合筛选下拉 7 个选项（前 3 为排序，后 4 为发布时间；文案自解释无需分组表头）。
pub const SEARCH_FILTER_MENU_ITEMS: [&str; 7] = ["综合排序", "最新发布", "最多点赞", "不限时间", "一天内", "一周内", "半年内"];
/// 官方 sort_type 值：0=综合排序 2=最新发布 1=最多点赞（与 SEARCH_FILTER_MENU_ITEMS[0..3] 一一对应）。
pub const SEARCH_FILTER_SORT_VALUES: [u8; 3] = [0, 2, 1];
/// 官方 publish_time 值：0=不限 1=一天 7=一周 180=半年（与 SEARCH_FILTER_MENU_ITEMS[3..7] 一一对应）。
pub const SEARCH_FILTER_TIME_VALUES: [u8; 4] = [0, 1, 7, 180];

pub fn search_filter_option_selected(i: usize, sort_val: u8, time_val: u8) -> bool {
    if i < 3 {
        SEARCH_FILTER_SORT_VALUES[i] == sort_val
    } else if i < 7 {
        SEARCH_FILTER_TIME_VALUES[i - 3] == time_val
    } else {
        false
    }
}

/// 返回选择第 `i` 个下拉项后的新 (sort_val, time_val)。
pub fn search_filter_option_apply(i: usize, sort_val: u8, time_val: u8) -> (u8, u8) {
    if i < 3 {
        (SEARCH_FILTER_SORT_VALUES[i], time_val)
    } else if i < 7 {
        (sort_val, SEARCH_FILTER_TIME_VALUES[i - 3])
    } else {
        (sort_val, time_val)
    }
}

pub fn search_multi_cols(cw: f32) -> usize {
    (((cw - 48.0) / 262.0).floor() as usize).clamp(2, 5)
}

/// 官方多列网格固定逻辑卡宽 240、列间距 22，整格居中（cw=1706.67 时 x0≈209.33，5 列 grid_w=1288）。
fn search_multi_inner(cw: f32) -> (f32, f32) {
    let cols = search_multi_cols(cw);
    let card_w = 240.0f32;
    let gap = 22.0f32;
    let grid_w = cols as f32 * card_w + (cols as f32 - 1.0) * gap;
    ((cw - grid_w) * 0.5, grid_w)
}

pub fn browse_search_tab_rect(cw: f32, i: usize) -> (f32, f32, f32, f32) {
    let ((ix, _), _) = browse_inner(cw, BROWSE_SEARCH);
    (ix + i as f32 * 90.0, 54.0, 76.0, 24.0)
}

/// 搜索页右侧「多列 / 单列」分段按钮（与 tabs 同一行，右对齐到网格右缘）。
pub fn search_cols_rect(cw: f32, single_btn: bool) -> (f32, f32, f32, f32) {
    let ((ix, iw), _) = browse_inner(cw, BROWSE_SEARCH);
    let right = ix + iw;
    let filter_w = 56.0;
    let seg_w = 56.0;
    if single_btn {
        (right - filter_w - 8.0 - seg_w, 54.0, seg_w, 24.0)
    } else {
        (right - filter_w - 8.0 - seg_w * 2.0, 54.0, seg_w, 24.0)
    }
}

pub fn search_filter_rect(cw: f32) -> (f32, f32, f32, f32) {
    let ((ix, iw), _) = browse_inner(cw, BROWSE_SEARCH);
    (ix + iw - 56.0, 54.0, 56.0, 24.0)
}

pub fn search_filter_menu_rect(cw: f32) -> (f32, f32, f32, f32) {
    let (fx, fy, fw, fh) = search_filter_rect(cw);
    (fx + fw - 176.0, fy + fh + 6.0, 176.0, 7.0 * 32.0 + 12.0)
}

pub fn search_filter_option_rect(cw: f32, i: usize) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = search_filter_menu_rect(cw);
    (x + 6.0, y + 6.0 + i as f32 * 32.0, w - 12.0, 30.0)
}

/// 筛选胶囊：单行排列不换行，超出右缘即截断后续胶囊，保证网格顶部位置恒定。
pub fn search_chip_rects(cw: f32, chips: &[String]) -> Vec<(f32, f32, f32, f32)> {
    let mut out = Vec::new();
    if chips.is_empty() { return out; }
    let ((ix, iw), _) = browse_inner(cw, BROWSE_SEARCH);
    let max_x = ix + iw;
    let mut x = ix;
    let y = 92.0;
    for s in chips {
        let w = (est_text_w(s, 12.0) + 20.0).clamp(44.0, 150.0);
        if x + w > max_x {
            break;
        }
        out.push((x, y, w, 24.0));
        x += w + 10.0;
    }
    out
}

fn search_chips_bottom(cw: f32, chips: &[String]) -> f32 {
    let last_b = search_chip_rects(cw, chips).iter().map(|r| r.1 + r.3).fold(116.0, f32::max);
    last_b + 18.0
}

// ---- v1.0.72 U09：合集剧集面板（浮在播放器左下、合集胶囊上方）
#[derive(Clone)]
pub struct MixRowUi {
    pub title: String,
    pub cover: String,
    pub ep: u64,
    pub cur: bool,
}

pub const MIX_PANEL_W: f32 = 320.0;
pub const MIX_ROW_H: f32 = 48.0;

pub fn mix_panel_rect(cw: f32, ch: f32) -> (f32, f32, f32, f32) {
    let w = MIX_PANEL_W.min((cw - 48.0).max(200.0));
    let h = (ch - TOP_H - 120.0).clamp(160.0, 420.0);
    (24.0, (ch - TOP_H - h).max(TOP_H + 8.0), w, h)
}

pub fn mix_row_rect(cw: f32, ch: f32, i: usize) -> (f32, f32, f32, f32) {
    let (x, y, w, _) = mix_panel_rect(cw, ch);
    (x + 8.0, y + 46.0 + i as f32 * MIX_ROW_H, w - 16.0, MIX_ROW_H - 4.0)
}

// ---- v1.0.72 U08：搜索「用户」页签结果列表（discover/search type=1）
pub const SEARCH_USER_ROW_H: f32 = 78.0;

#[derive(Clone, Copy)]
pub struct SearchUserUi<'a> {
    pub nickname: &'a str,
    pub avatar: &'a str,
    pub follower_count: u64,
    pub signature: &'a str,
    pub unique_id: &'a str,
    pub verify: &'a str,
}

pub fn search_users_top(cw: f32, chips: &[String]) -> f32 {
    search_chips_bottom(cw, chips).max(TOP_H + 104.0)
}

pub fn browse_search_user_row_rect(cw: f32, ch: f32, chips: &[String], i: usize, scroll: f32) -> (f32, f32, f32, f32) {
    let (bx, _by, bw, _bh) = browse_content_rect(cw, ch, BROWSE_SEARCH);
    (bx + 16.0, search_users_top(cw, chips) + i as f32 * SEARCH_USER_ROW_H - scroll, (bw - 32.0).max(200.0), SEARCH_USER_ROW_H)
}

pub struct SearchGridMetrics {
    pub x0: f32,
    pub top: f32,
    pub w: f32,
    pub gap: f32,
    pub cols: usize,
    pub card_w: f32,
    pub thumb_h: f32,
    pub card_h: f32,
    pub single: bool,
    pub related_slot: Option<usize>,
    pub slots: usize,
    pub scroll_h: f32,
}

pub fn search_grid_metrics(cw: f32, ch: f32, chips: &[String], related_n: usize, n: usize, single: bool) -> SearchGridMetrics {
    let top = search_chips_bottom(cw, chips);
    if single {
        let w = (cw - 64.0).clamp(300.0, 1536.0);
        let x0 = (cw - w) * 0.5;
        let card_h = 148.0;
        let gap = 16.0;
        let rows = n;
        let content_h = rows as f32 * (card_h + gap);
        let view_h = (ch - top - 10.0).max(60.0);
        let scroll_h = (content_h - view_h + 16.0).max(0.0);
        return SearchGridMetrics { x0, top, w, gap, cols: 1, card_w: w, thumb_h: 132.0, card_h, single, related_slot: None, slots: n, scroll_h };
    }
    let (x0, w) = search_multi_inner(cw);
    let cols = search_multi_cols(cw);
    let card_w = 240.0f32;
    let gap = 22.0f32;
    let thumb_h = (card_w * 4.0 / 3.0).round();
    let card_h = thumb_h + 84.0;
    let related_slot = if related_n > 0 && n >= 8 { Some(7) } else { None };
    let slots = n + usize::from(related_slot.is_some());
    let rows = if slots == 0 { 0 } else { (slots + cols - 1) / cols };
    let content_h = if rows == 0 { 0.0 } else { (rows as f32 - 1.0) * (card_h + gap) + card_h };
    let view_h = (ch - top - 12.0).max(60.0);
    let scroll_h = (content_h - view_h + 16.0).max(0.0);
    SearchGridMetrics { x0, top, w, gap, cols, card_w, thumb_h, card_h, single, related_slot, slots, scroll_h }
}

/// 网格槽位 `slot` 的矩形（未减滚动）。
pub fn search_slot_rect(m: &SearchGridMetrics, slot: usize) -> (f32, f32, f32, f32) {
    if m.single {
        return (m.x0, m.top + slot as f32 * (m.card_h + m.gap), m.card_w, m.card_h);
    }
    let col = slot % m.cols;
    let row = slot / m.cols;
    (m.x0 + col as f32 * (m.card_w + m.gap), m.top + row as f32 * (m.card_h + m.gap), m.card_w, m.card_h)
}

pub fn search_slot_video_idx(m: &SearchGridMetrics, slot: usize) -> Option<usize> {
    if let Some(rs) = m.related_slot {
        if slot == rs { return None; }
        if slot > rs { return Some(slot - 1); }
    }
    Some(slot)
}

/// 相关搜索面板每一行的矩形。
pub fn search_related_row_rect(m: &SearchGridMetrics, slot: usize, i: usize) -> (f32, f32, f32, f32) {
    let (x, y, w, h) = search_slot_rect(m, slot);
    let row_h = ((h - 58.0) / 8.0_f32.max(1.0)).max(20.0);
    (x + 10.0, y + 48.0 + i as f32 * row_h, w - 20.0, (row_h - 2.0).max(16.0))
}

pub struct PicksCardRect {
    pub idx: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub thumb_h: f32,
    pub h: f32,
    pub hero: bool,
}

/// 精选页混合信息流：左大卡（3/5 宽）+ 右 2×2 + 底部一排 5 卡 + 后续 5 列网格。
pub fn picks_top() -> f32 { TOP_H + 48.0 }

pub fn picks_card_rects(cw: f32, n: usize) -> Vec<PicksCardRect> {
    let mut out = Vec::new();
    if n == 0 { return out; }
    let ((x0, inner), _) = browse_inner(cw, BROWSE_PICKS);
    let gap = 16.0;
    let col_w = ((inner - gap * 4.0) / 5.0).max(110.0);
    let y0 = picks_top();
    let hero_w = col_w * 3.0 + gap * 2.0;
    let right_x = x0 + hero_w + gap;
    let right_w = (x0 + inner) - right_x;
    let r_w = ((right_w - gap) / 2.0).max(90.0);
    let r_thumb_h = (r_w * 0.60).clamp(78.0, 190.0);
    let r_text_h = 66.0;
    let right_total = (r_thumb_h + r_text_h) * 2.0 + gap;
    let hero_h = (hero_w * 0.50).max(right_total);
    if n >= 1 {
        out.push(PicksCardRect { idx: 0, x: x0, y: y0, w: hero_w, thumb_h: hero_h, h: hero_h, hero: true });
    }
    for k in 0..4usize {
        let idx = 1 + k;
        if idx >= n { break; }
        let row = k / 2;
        let col = k % 2;
        let y = y0 + row as f32 * (r_thumb_h + r_text_h + gap);
        out.push(PicksCardRect { idx, x: right_x + col as f32 * (r_w + gap), y, w: r_w, thumb_h: r_thumb_h, h: r_thumb_h + r_text_h, hero: false });
    }
    let b_thumb_h = (col_w * 0.58).clamp(72.0, 200.0);
    let b_h = b_thumb_h + 66.0;
    let b_y = y0 + hero_h + gap;
    for k in 0..5usize {
        let idx = 5 + k;
        if idx >= n { break; }
        out.push(PicksCardRect { idx, x: x0 + k as f32 * (col_w + gap), y: b_y, w: col_w, thumb_h: b_thumb_h, h: b_h, hero: false });
    }
    let g_y = b_y + b_h + gap;
    let mut idx = 10usize;
    let mut row = 0usize;
    while idx < n {
        let y = g_y + row as f32 * (b_h + gap);
        for k in 0..5usize {
            if idx >= n { break; }
            out.push(PicksCardRect { idx, x: x0 + k as f32 * (col_w + gap), y, w: col_w, thumb_h: b_thumb_h, h: b_h, hero: false });
            idx += 1;
        }
        row += 1;
    }
    out
}

pub fn picks_scroll_max(cw: f32, ch: f32, n: usize) -> f32 {
    let rects = picks_card_rects(cw, n);
    let bottom = rects.iter().map(|r| r.y + r.h).fold(picks_top(), f32::max);
    (bottom - (ch - 16.0) + 8.0).max(0.0)
}

// ------------------------------------------------------------------ 直播广场（BROWSE_LIVE）几何
pub const LIVE_CHAN_TABS: [&str; 9] = ["全部", "聊天", "音乐", "游戏", "二次元", "舞蹈", "文化", "生活", "运动"];
pub const LIVE_SUB_TABS: [&str; 8] = ["全部", "舞蹈", "音乐", "王者荣耀", "和平精英", "无畏契约", "CSGO", "三角洲行动"];
pub const LIVE_MAX_FOLLOWS: usize = 6;
pub const LIVE_BIG_FOOT_H: f32 = 40.0;
pub const LIVE_STRIP_H: f32 = 122.0;
pub const LIVE_SMALL_TEXT_H: f32 = 66.0;
pub const LIVE_MORE_H: f32 = 34.0;
pub const LIVE_GRID_GAP: f32 = 16.0;
pub const LIVE_HOVER_TEXT: &str = "点击进入直播间";

/// 直播广场内容区（可滚动部分）顶部：固定的频道 tabs 行之下。
pub fn live_plaza_top() -> f32 { TOP_H + 52.0 }

/// 顶部频道 tabs（固定行，不随内容滚动）。
pub fn live_plaza_chan_rects(cw: f32) -> Vec<(f32, f32, f32, f32)> {
    let ((x0, _), _) = browse_inner(cw, BROWSE_LIVE);
    let mut out = Vec::new();
    let mut x = x0;
    for label in LIVE_CHAN_TABS.iter() {
        let w = est_text_w(label, 16.0) + 34.0;
        out.push((x, TOP_H + 4.0, w, 44.0));
        x += w + 2.0;
    }
    out
}

#[derive(Clone, Copy)]
pub struct LivePlazaGeo {
    pub x0: f32,
    pub inner: f32,
    /// 精选大卡（封面区；底部播放器条高度 = LIVE_BIG_FOOT_H）
    pub big_x: f32,
    pub big_y: f32,
    pub big_w: f32,
    pub big_h: f32,
    /// 右列：我的关注 + 3 小卡
    pub right_x: f32,
    pub right_w: f32,
    pub label_y: f32,
    pub strip_y: f32,
    pub strip_h: f32,
    /// 3 张小卡封面矩形 (x, y, w, cover_h)
    pub small: [(f32, f32, f32, f32); 3],
    pub small_text_h: f32,
    pub feat_bottom: f32,
    /// 「更多直播」行 y 与网格起点
    pub more_y: f32,
    pub grid_top: f32,
    pub col_w: f32,
    pub card_h: f32,
    pub col_gap: f32,
}

pub fn live_plaza_geo(cw: f32, _ch: f32) -> LivePlazaGeo {
    let ((x0, inner), _) = browse_inner(cw, BROWSE_LIVE);
    let gap = 16.0;
    let y0 = live_plaza_top();
    let total = (inner - gap).max(220.0);
    let big_w = (total * 0.50).max(220.0);
    let right_w = (total - big_w).max(180.0);
    let right_x = x0 + big_w + gap;
    let big_h = (big_w / 1.60).max(180.0);
    let label_h = 28.0;
    let strip_y = y0 + label_h + 6.0;
    let small_w = ((right_w - 2.0 * gap) / 3.0).max(80.0);
    let small_cover_h = (small_w * 1.38).max(120.0);
    let small_y = strip_y + LIVE_STRIP_H + 12.0;
    let right_bottom = small_y + small_cover_h + LIVE_SMALL_TEXT_H;
    let left_bottom = y0 + big_h + LIVE_BIG_FOOT_H;
    let feat_bottom = left_bottom.max(right_bottom);
    let more_y = feat_bottom + 22.0;
    let grid_top = more_y + LIVE_MORE_H + 12.0;
    let col_gap = LIVE_GRID_GAP;
    let col_w = ((inner - col_gap * 4.0) / 5.0).max(110.0);
    let card_h = col_w * 1.47;
    let mut small = [(0.0f32, 0.0f32, 0.0f32, 0.0f32); 3];
    for k in 0..3 {
        small[k] = (right_x + k as f32 * (small_w + gap), small_y, small_w, small_cover_h);
    }
    LivePlazaGeo {
        x0, inner, big_x: x0, big_y: y0, big_w, big_h, right_x, right_w,
        label_y: y0, strip_y, strip_h: LIVE_STRIP_H, small, small_text_h: LIVE_SMALL_TEXT_H,
        feat_bottom, more_y, grid_top, col_w, card_h, col_gap,
    }
}

/// 「更多直播」子标签矩形（内容坐标，随滚动）。
pub fn live_plaza_sub_rects(cw: f32, ch: f32) -> Vec<(f32, f32, f32, f32)> {
    let g = live_plaza_geo(cw, ch);
    let mut x = g.x0 + est_text_w("更多直播", 17.0) + 30.0;
    let mut out = Vec::new();
    for label in LIVE_SUB_TABS.iter() {
        let w = est_text_w(label, 14.5) + 26.0;
        out.push((x, g.more_y + 1.0, w, LIVE_MORE_H - 2.0));
        x += w;
    }
    out
}

/// 「我的关注」头像槽位（内容坐标，随滚动）。
pub fn live_plaza_follow_rects(cw: f32, ch: f32, n: usize) -> Vec<(f32, f32, f32, f32)> {
    let g = live_plaza_geo(cw, ch);
    let n = n.min(LIVE_MAX_FOLLOWS);
    let slot = ((g.right_w - 20.0) / LIVE_MAX_FOLLOWS as f32).clamp(56.0, 92.0);
    let mut out = Vec::new();
    for i in 0..n {
        out.push((g.right_x + 12.0 + i as f32 * slot, g.strip_y + 2.0, slot, g.strip_h - 4.0));
    }
    out
}

/// 「更多直播」网格第 gi 张卡（内容坐标，随滚动）。
pub fn live_plaza_grid_rect(cw: f32, ch: f32, gi: usize) -> (f32, f32, f32, f32) {
    let g = live_plaza_geo(cw, ch);
    let row = gi / 5;
    let col = gi % 5;
    (
        g.x0 + col as f32 * (g.col_w + g.col_gap),
        g.grid_top + row as f32 * (g.card_h + g.col_gap),
        g.col_w,
        g.card_h,
    )
}

pub fn live_plaza_scroll_max(cw: f32, ch: f32, grid_len: usize) -> f32 {
    let g = live_plaza_geo(cw, ch);
    let mut bottom = g.feat_bottom;
    if grid_len > 0 {
        let rows = (grid_len + 4) / 5;
        bottom = bottom.max(g.grid_top + rows as f32 * g.card_h + rows.saturating_sub(1) as f32 * g.col_gap);
    }
    (bottom - (ch - 16.0) + 8.0).max(0.0)
}

/// 直播广场可点击卡片矩形（内容坐标，未减 scroll）：(hit_idx, (x, y, w, h))。
/// hit_idx：0 = 精选大卡（仅封面区）、1..=3 = 右侧小卡（封面区）、4+ = 网格卡（整卡）。
pub fn live_plaza_card_rects(cw: f32, ch: f32, feat_len: usize, grid_len: usize) -> Vec<(usize, (f32, f32, f32, f32))> {
    let g = live_plaza_geo(cw, ch);
    let mut out = Vec::new();
    if feat_len > 0 {
        out.push((0usize, (g.big_x, g.big_y, g.big_w, g.big_h)));
    }
    for k in 0..3usize {
        if 1 + k < feat_len {
            out.push((1 + k, g.small[k]));
        }
    }
    for gi in 0..grid_len {
        out.push((4 + gi, live_plaza_grid_rect(cw, ch, gi)));
    }
    out
}

/// 任意浏览页当前最大可滚动距离。
/// 注意：BROWSE_LIVE 的 `n` 传「更多直播」网格卡片数。
pub fn browse_max_scroll(cw: f32, ch: f32, page: u8, n: usize, chips: &[String], related_n: usize, single: bool) -> f32 {
    match page {
        BROWSE_PICKS => picks_scroll_max(cw, ch, n),
        BROWSE_SEARCH => search_grid_metrics(cw, ch, chips, related_n, n, single).scroll_h,
        BROWSE_LIVE => live_plaza_scroll_max(cw, ch, n),
        _ => 0.0,
    }
}

/// 滚动条滑块矩形（返回 None 表示内容无需滚动）。
pub fn browse_scroll_thumb(cw: f32, ch: f32, page: u8, scroll: f32, max_scroll: f32) -> Option<(f32, f32, f32, f32)> {
    if max_scroll <= 1.0 { return None; }
    let top = match page {
        BROWSE_PICKS => picks_top(),
        BROWSE_LIVE => live_plaza_top(),
        _ => TOP_H + 92.0,
    };
    let (_x0, x1) = if page == BROWSE_PICKS || page == BROWSE_LIVE { (NAV_W + 8.0, cw - 8.0) } else { (8.0, cw - 8.0) };
    let track_y = top;
    let track_b = ch - 10.0;
    let track_h = (track_b - track_y).max(40.0);
    let view_h = track_h.min(track_h * track_h / (track_h + max_scroll));
    let thumb_h = view_h.clamp(32.0, track_h);
    let t = (scroll / max_scroll).clamp(0.0, 1.0);
    let y = track_y + (track_h - thumb_h) * t;
    Some((x1 - 6.0, y, 4.0, thumb_h))
}

/// Build comment hit context from the live UI model (shared by hover/cursor and drawing).
pub fn comment_hit_ctx<'a>(model: &'a UiModel<'a>) -> CommentHitCtx<'a> {
    let author_has_more = if model.author_subtab == 2 && model.author_mix_open.is_none() {
        model.author_mixes_has_more
    } else if model.author_subtab >= 3 {
        model.author_users_has_more
    } else {
        model.author_works_has_more
    };
    CommentHitCtx {
        tab: model.comment_tab,
        comments: model.comments,
        scroll: model.comments_scroll,
        author_works: if model.comment_tab == 2 { model.author_related_works } else { model.author_works },
        author_scroll: model.author_works_scroll,
        author_loading: model.author_works_loading,
        author_error: model.author_works_error,
        author_subtab: model.author_subtab,
        author_mix_open: model.author_mix_open.is_some(),
        author_mixes_len: model.author_mixes.len(),
        author_users_len: model.author_users.len(),
        author_has_more,
        emoji_open: model.comment_emoji_open,
        mention_open: model.comment_mention_open,
        mention_nicks: model.comment_mention_nicks,
        search_kw: model.comment_search_kw,
        has_input_text: !model.comment_input.is_empty(),
        sort_menu_open: model.comment_sort_menu_open,
        author_collection_available: !model.author_collection_name.is_empty(),
        author_collection_open: model.author_collection_open,
        author_collection_rows: model.author_collection_rows.len(),
    }
}

pub fn hit_test(cw: f32, ch: f32, model: &HitCtx, mx: f32, my: f32) -> UiHit {
    // Geometry helpers that only receive `fullscreen` read the active layout mode from TLS.
    set_immersive_layout(model.immersive);
    set_live_chrome(model.live_room_open, model.live_panel_open, model.live_followed);
    set_live_chrome_full(model.fullscreen && !model.mini);
    let in_r = |r: (f32, f32, f32, f32)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3;
    let sp = model.browse_page == BROWSE_SEARCH;
    // 左导航布局唯一判据：隐藏状态下不响应导航命中，也不弹「关注直播」浮层。
    let nav_lay = nav_layout(model.fullscreen, sp, model.immersive, model.nav_drawer_open, model.search_drawer_open, model.search_drawer_x);

    // Top bar: window buttons stay clickable above modals/menus.
    if !model.fullscreen {
        if in_r(win_btn_rect(cw, 0)) {
            return UiHit::WinMin;
        }
        if in_r(win_btn_rect(cw, 1)) {
            return UiHit::WinMax;
        }
        if in_r(win_btn_rect(cw, 2)) {
            return UiHit::WinClose;
        }
    }
    // 登录弹窗也绘制在全屏内容之上：全屏打开登录时关闭/刷新同样要可点，且不穿透到底层视频控件。
    if model.login_modal {
        if in_r(login_close_rect(cw, ch, model.login_verify)) {
            return UiHit::LoginClose;
        }
        if !model.login_verify {
            if in_r(login_refresh_rect(cw, ch)) {
                return UiHit::LoginRefresh;
            }
            // 直接点击二维码方砖也可刷新（显式点击，2.5s 防连点防抖）。
            if in_r(login_qr_tile_rect(cw, ch)) {
                return UiHit::LoginRefresh;
            }
        }
        let (qx, qy, qw, qh) = login_modal_rect(cw, ch, model.login_verify);
        if mx >= qx && mx <= qx + qw && my >= qy && my <= qy + qh {
            return UiHit::LoginSwallow;
        }
        return UiHit::LoginMask;
    }
    // 1.0.61：设置中心模态弹窗（960×700）优先于一切业务层与浮层；遮罩吞掉其余点击。
    if !model.fullscreen && model.settings_open && !model.login_modal && !model.help_open {
        let lay = settings_layout(cw, ch, &model.settings);
        // 「查看本版更新」/ 通知点击的更新内容面板：最顶层，点面板外或关闭按钮都关闭。
        if model.settings.update.notes_open {
            let (nx, ny, nw, nh) = settings_update_notes_rect(cw, ch);
            if in_r((nx + nw - 48.0, ny + 15.0, 30.0, 30.0)) {
                return UiHit::SettingsNotesClose;
            }
            if in_r((nx, ny, nw, nh)) {
                return UiHit::SettingsNotesSwallow;
            }
            return UiHit::SettingsNotesMask;
        }
        if let Some(cf) = model.settings.confirm {
            let _ = cf;
            let (ok, cancel) = settings_confirm_buttons(cw, ch);
            if in_r(ok) {
                return UiHit::SettingsConfirmOk;
            }
            if in_r(cancel) {
                return UiHit::SettingsConfirmCancel;
            }
            return UiHit::SettingsConfirmSwallow;
        }
        for e in lay.elems.iter().rev() {
            if !in_r(e.rect) {
                continue;
            }
            if e.in_body {
                let b = lay.body;
                if mx < b.0 || mx > b.0 + b.2 || my < b.1 || my > b.1 + b.3 {
                    continue;
                }
            }
            return match e.hit {
                SettingsHit::Tab(i) => UiHit::SettingsTab(i),
                SettingsHit::Close => UiHit::SettingsClose,
                SettingsHit::Toggle(id) => UiHit::SettingsToggle(id),
                SettingsHit::Dropdown(id) => UiHit::SettingsDropdownOpen(id),
                SettingsHit::DropdownOption(id, i) => UiHit::SettingsDropdownPick(id, i),
                SettingsHit::Button(id) => UiHit::SettingsButton(id),
                SettingsHit::Row(id) => UiHit::SettingsRow(id),
            };
        }
        let m = lay.modal;
        if mx >= m.0 && mx <= m.0 + m.2 && my >= m.1 && my <= m.1 + m.3 {
            return UiHit::SettingsModalSwallow;
        }
        return UiHit::SettingsMask;
    }
    // 1.0.13: 举报弹窗（模态）浮在右键菜单/分享之上。
    if model.report_open {
        let (px, py, pw, ph) = report_modal_rect(cw, ch);
        if mx >= px && mx <= px + pw && my >= py && my <= py + ph {
            if in_r(report_close_rect(cw, ch)) {
                return UiHit::ReportClose;
            }
            if in_r(report_cancel_rect(cw, ch)) {
                return UiHit::ReportCancel;
            }
            if in_r(report_submit_rect(cw, ch)) {
                return UiHit::ReportSubmit;
            }
            for i in 0..REPORT_REASONS.len() {
                if in_r(report_reason_rect(cw, ch, i)) {
                    return UiHit::ReportReason(i);
                }
            }
            return UiHit::ReportSwallow;
        }
        return UiHit::ReportCancel;
    }
    // M8: context menu and share panel float above everything except the login modal.
    if let Some(pos) = model.ctx_menu {
        let count = if model.live_room_open { LIVE_CTX_MENU_ITEMS.len() } else { CTX_MENU_ITEMS.len() };
        let (x0, y0, w, h) = ctx_menu_rect_n(cw, ch, pos, count);
        if mx >= x0 && mx <= x0 + w && my >= y0 && my <= y0 + h {
            for i in 0..count {
                if in_r(ctx_menu_item_rect_n(cw, ch, pos, count, i)) {
                    return UiHit::CtxItem(i);
                }
            }
            return UiHit::CtxSwallow;
        }
        return UiHit::CtxDismiss;
    }
    if model.share_open {
        let (px, py, pw, ph) = share_panel_rect(cw, ch);
        if mx >= px && mx <= px + pw && my >= py && my <= py + ph {
            if in_r(share_close_rect(cw, ch)) {
                return UiHit::ShareClose;
            }
            if in_r(share_copy_link_rect(cw, ch)) {
                return UiHit::ShareCopyLink;
            }
            if in_r(share_copy_token_rect(cw, ch)) {
                return UiHit::ShareCopyToken;
            }
            return UiHit::ShareSwallow;
        }
        return UiHit::ShareDismiss;
    }
    // D19：关注页三栏 / 直播间沉浸页优先接管（位于共享面板/登录弹窗/右键菜单之上）。
    // 直播间全屏同样走直播间自绘布局与命中（仅小窗保持原通用播放器界面）。
    if model.live_room_open && !model.mini {
        // 全屏顶部居中圆形 × 按钮在直播间全屏时同样优先命中（避免被直播间 LiveSwallow 吞掉）。
        if model.fullscreen
            && !model.live_share_open
            && my <= FULLSCREEN_EXIT_ZONE_H
            && in_r(fullscreen_exit_button_rect(cw))
        {
            return UiHit::Fullscreen;
        }
        return live_room_hit(cw, ch, model, mx, my);
    }
    if !model.fullscreen && model.follow_open {
        return follow_page_hit(cw, ch, model, mx, my);
    }
    // 1.0.12: followed-live popover floats above nav/stage. 仅在左导航可见（「关注」项真的画在屏幕上）时可命中。
    if !model.fullscreen && nav_lay != NavLayout::Hidden && model.follow_live_open && model.follow_live_count > 0 {
        let (fx, fy, fw, fh) = follow_live_panel_rect(cw, ch, model.follow_live_count, nav_lay);
        if mx >= fx && mx <= fx + fw && my >= fy && my <= fy + fh {
            let vis = model.follow_live_count.min(FOLLOW_LIVE_VISIBLE);
            let (_, ry0, _, _) = follow_live_row_rect(cw, ch, model.follow_live_count, 0, nav_lay);
            let band_h = vis as f32 * FOLLOW_LIVE_ROW_H;
            if my >= ry0 && my <= ry0 + band_h {
                let idx = ((my - ry0 + model.follow_live_scroll.max(0.0)) / FOLLOW_LIVE_ROW_H).floor() as i32;
                if idx >= 0 && (idx as usize) < model.follow_live_count {
                    return UiHit::FollowLiveRow(idx as usize);
                }
            }
            return UiHit::FollowLiveSwallow;
        }
    }
    // 1.0.23: 浏览详情左上「返回列表」必须最高优先级，避免被其它浮层/透明区域抢走点击。
    if !model.fullscreen && !model.login_modal && !model.help_open && model.browse_detail && !model.immersive
        && in_r(browse_detail_back_rect(cw, ch))
    {
        return UiHit::BrowseBack;
    }
    // D9：搜索页左导航抽屉打开时，遮罩拦截搜索页内容点击；抽屉内导航项/底部设置帮助可点，
    // 顶栏左上返回+侧栏两钮保持可用（再点侧栏钮收起），窗口按钮已在最上方优先处理。
    if !model.fullscreen && !model.immersive && model.browse_page == BROWSE_SEARCH && model.search_drawer_open {
        if in_r(browse_search_sidebar_rect()) {
            return UiHit::SearchSidebar;
        }
        if in_r(browse_search_back_rect()) {
            return UiHit::BrowseBack;
        }
        let ox = model.search_drawer_x;
        for i in 0..7usize {
            if i == 2 {
                continue;
            }
            let r = nav_item_rect(i);
            if in_r((r.0 + ox, r.1, r.2, r.3)) {
                return UiHit::Nav(i);
            }
        }
        let s = settings_icon_rect(ch);
        if in_r((s.0 + ox, s.1, s.2, s.3)) {
            return UiHit::Settings;
        }
        let h = help_icon_rect(ch);
        if in_r((h.0 + ox, h.1, h.2, h.3)) {
            return UiHit::HelpIcon;
        }
        if mx <= ox + NAV_W {
            return UiHit::DrawerSwallow;
        }
        return UiHit::DrawerDismiss;
    }
    if !model.fullscreen {
        if model.immersive {
            if in_r(back_arrow_rect()) {
                return if model.nav_drawer_open { UiHit::DrawerDismiss } else { UiHit::BackArrow };
            }
            if !model.nav_drawer_open {
                if let Some(hit) = immersive_top_account_msg_hit(
                    cw,
                    mx,
                    my,
                    model.comments_open,
                    model.logged_in,
                    model.hide_immersive_top_icons,
                ) {
                    return hit;
                }
            }
        } else {
            if model.logged_in {
                if in_r(avatar_rect(cw)) {
                    return UiHit::LoginBtn;
                }
            } else if in_r(login_btn_rect(cw)) {
                return UiHit::LoginBtn;
            }
            for i in 0..TOP_ICON_COUNT {
                if in_r(top_icon_rect(cw, i, model.logged_in)) {
                    return UiHit::TopIcon(i);
                }
            }
        }
        if model.search_focus && model.search_has_text && in_r(search_clear_rect(cw, model.logged_in, sp)) {
            return UiHit::SearchClear;
        }
        if (!model.immersive || !model.nav_drawer_open) {
            let (qx, qy, qw, qh) = search_rect_ex(cw, model.logged_in, sp);
            // 右侧 88px 是独立「搜索」按钮区域：有输入时点击立即检索，空输入时才回落到聚焦。
            if in_r((qx, qy, qw, qh)) && in_r((qx + qw - 88.0, qy, 88.0, qh)) {
                return UiHit::SearchSubmit;
            }
            if in_r((qx, qy, qw, qh)) {
                return UiHit::Search;
            }
        }
    }
    // Search dropdown sits under the top bar; hit-test before panels below it.
    // 1:1 复刻：搜索页聚焦且有联想 → 联想词面板（10 行 + 右上收起）；其余聚焦态 → 发现面板（历史胶囊 / 猜你想搜 / 抖音热点）。
    if !model.fullscreen && model.search_focus {
        let in4 = |x: f32, y: f32, w: f32, h: f32| mx >= x && mx <= x + w && my >= y && my <= y + h;
        let show_sug = sp && model.search_sug_count > 0;
        if show_sug {
            let cnt = model.search_sug_count.min(SEARCH_SUG_MAX);
            let (dx, dy, dw, dh) = search_sug_rect(cw, model.logged_in, cnt, sp);
            if in4(dx, dy, dw, dh) {
                if in_r(search_sug_collapse_rect(cw, model.logged_in, cnt, sp)) {
                    return UiHit::SearchSugCollapse;
                }
                let idx = ((my - (dy + 6.0)) / SEARCH_SUG_ROW_H).floor() as i32;
                if idx >= 0 && (idx as usize) < cnt {
                    return UiHit::SearchSug(idx as usize);
                }
                return UiHit::SearchSwallow;
            }
        } else {
            let lay = search_disc_layout(cw, model.logged_in, sp, model.search_history, model.search_guess_count, model.search_hot_count);
            let (dx, dy, dw, dh) = lay.panel;
            if lay.any() && in4(dx, dy, dw, dh) {
                for (i, c) in lay.hist_chips.iter().enumerate() {
                    let d = search_disc_hist_del_rect(c);
                    if in4(d.0, d.1, d.2, d.3) {
                        return UiHit::SearchHistDel(i);
                    }
                }
                for (i, c) in lay.hist_chips.iter().enumerate() {
                    if in4(c.0, c.1, c.2, c.3) {
                        return UiHit::SearchHist(i);
                    }
                }
                if lay.has_hist && in4(lay.hist_clear.0, lay.hist_clear.1, lay.hist_clear.2, lay.hist_clear.3) {
                    return UiHit::SearchHistClear;
                }
                if lay.has_guess && in4(lay.guess_refresh.0, lay.guess_refresh.1, lay.guess_refresh.2, lay.guess_refresh.3) {
                    return UiHit::SearchGuessRefresh;
                }
                for (i, c) in lay.guess_cells.iter().enumerate() {
                    if in4(c.0, c.1, c.2, c.3) {
                        return UiHit::SearchGuess(i);
                    }
                }
                for (i, r) in lay.hot_rows.iter().enumerate() {
                    if in4(r.0, r.1, r.2, r.3) {
                        return UiHit::SearchHot(i);
                    }
                }
                return UiHit::SearchSwallow;
            }
        }
    }
    if !model.fullscreen && model.search_results && !model.search_focus {
        for i in 0..SEARCH_SORT_TABS.len() {
            if in_r(search_sort_tab_rect(cw, ch, model.fullscreen, model.comments_open, i)) {
                return UiHit::SearchSort(i as u8);
            }
        }
    }
    if model.account_menu {
        if in_r(logout_btn_rect(cw)) {
            return UiHit::LogoutBtn;
        }
        let (qx, qy, qw, qh) = account_menu_rect(cw);
        if mx >= qx && mx <= qx + qw && my >= qy && my <= qy + qh {
            return UiHit::LoginSwallow;
        }
    }
    if model.help_open {
        let (mx0, my0, mw0, mh0) = help_modal_rect(cw, ch);
        if mx >= mx0 && mx <= mx0 + mw0 && my >= my0 && my <= my0 + mh0 {
            if in_r(help_reset_btn_rect(cw, ch)) {
                return UiHit::HelpReset;
            }
            if in_r(help_save_btn_rect(cw, ch)) {
                return UiHit::HelpSave;
            }
            return UiHit::HelpSwallow;
        }
        return UiHit::HelpOverlay;
    }
    // 1.0.65：全屏顶部热区内的居中圆形 × 退出全屏按钮
    if model.fullscreen
        && my <= FULLSCREEN_EXIT_ZONE_H
        && in_r(fullscreen_exit_button_rect(cw))
    {
        return UiHit::Fullscreen;
    }
    if model.settings_open && !model.fullscreen {
        // 1.0.21：下拉框展开时，它的选项优先于普通设置项命中
        if model.settings_dropdown == 2 || model.settings_dropdown == 3 {
            let anchor = model.settings_dropdown as usize;
            let (count, w_hint) = if anchor == 2 {
                ((1 + model.interp_manual_count as usize).min(4), 96.0f32)
            } else {
                (3usize, 96.0f32)
            };
            for idx in 0..count {
                if in_r(settings_dropdown_option_rect(ch, anchor, count, w_hint, idx)) {
                    return UiHit::SettingsDropdown(anchor as u8, idx as u8);
                }
            }
            if in_r(settings_dropdown_rect(ch, anchor, count, w_hint)) {
                return UiHit::SettingsDropdownSwallow;
            }
        }
        for i in 0..SETTINGS_MENU_ITEMS.len() {
            if in_r(settings_item_rect(ch, i)) {
                return UiHit::SettingsItem(i);
            }
        }
        let (mx0, my0, mw0, mh0) = settings_menu_rect(ch);
        if mx >= mx0 && mx <= mx0 + mw0 && my >= my0 && my <= my0 + mh0 {
            return UiHit::SettingsSwallow;
        }
    }
    // 1.0.34: 沉浸页导航抽屉（点击左上返回箭头打开）。
    if !model.fullscreen && model.immersive && model.nav_drawer_open {
        for i in 0..7usize {
            if i == 2 {
                continue;
            }
            if in_r(drawer_item_rect(i)) {
                return UiHit::Nav(i);
            }
        }
        let (dx, dy, dw, dh) = drawer_rect(cw, ch);
        if mx >= dx && mx <= dx + dw && my >= dy && my <= dy + dh {
            return UiHit::DrawerSwallow;
        }
        // 顶栏窗口按钮已在上方优先处理，其余点击只收起抽屉。
        return UiHit::DrawerDismiss;
    }

    // 浏览页（精选 / 搜索完成页）与详情返回
    if !model.fullscreen && model.browse_detail && in_r(browse_detail_back_rect(cw, ch)) {
        return UiHit::BrowseBack;
    }
    if !model.fullscreen && model.browse_page == BROWSE_SEARCH && model.side_panel == PANEL_NONE {
        if in_r(browse_search_back_rect()) {
            return UiHit::BrowseBack;
        }
        if in_r(browse_search_sidebar_rect()) {
            return UiHit::SearchSidebar;
        }
        if model.search_filter_open {
            for i in 0..SEARCH_FILTER_MENU_ITEMS.len() {
                if in_r(search_filter_option_rect(cw, i)) {
                    return UiHit::SearchSort(i as u8);
                }
            }
            if in_r(search_filter_menu_rect(cw)) {
                return UiHit::BrowseSwallow;
            }
        }
        for i in 0..SEARCH_TABS.len() {
            if in_r(browse_search_tab_rect(cw, i)) {
                return UiHit::BrowseTab(i as u8);
            }
        }
        if in_r(search_cols_rect(cw, false)) {
            return UiHit::BrowseCols(false);
        }
        if in_r(search_cols_rect(cw, true)) {
            return UiHit::BrowseCols(true);
        }
        if in_r(search_filter_rect(cw)) {
            return UiHit::BrowseFilter;
        }
        let chips = model.search_chips;
        for (i, r) in search_chip_rects(cw, chips).into_iter().enumerate() {
            if in_r(r) {
                return UiHit::BrowseChip(i);
            }
        }
        // v1.0.72 U08：用户搜索页签按行命中（点击进入该用户主页）
        if model.search_tab == 2 {
            let top = search_users_top(cw, chips);
            if my >= top {
                let row = ((my - top + model.search_users_scroll) / SEARCH_USER_ROW_H).floor();
                if row >= 0.0 {
                    let i = row as usize;
                    if i < model.search_users_len {
                        return UiHit::SearchUser(i);
                    }
                }
            }
        }
        let (bx, by, bw, bh) = browse_content_rect(cw, ch, BROWSE_SEARCH);
        if mx >= bx && mx <= bx + bw && my >= by && my <= by + bh {
            if model.search_tab >= 2 {
                return UiHit::BrowseSwallow;
            }
            let m = search_grid_metrics(cw, ch, chips, model.search_related.len(), model.browse_cards_len, model.browse_single);
            if mx >= m.x0 && mx <= m.x0 + m.w && my >= m.top && my <= ch - 6.0 {
                let rel = my + model.browse_scroll - m.top;
                if rel >= 0.0 {
                    if m.single {
                        let slot = (rel / (m.card_h + m.gap)).floor() as usize;
                        if slot < m.slots {
                            let sr = search_slot_rect(&m, slot);
                            if mx >= sr.0 && mx <= sr.0 + sr.2 {
                                if let Some(idx) = search_slot_video_idx(&m, slot) {
                                    if idx < model.browse_cards_len { return UiHit::BrowseCard(idx); }
                                }
                            }
                        }
                    } else {
                        let row = (rel / (m.card_h + m.gap)).floor() as usize;
                        let colf = (mx - m.x0) / (m.card_w + m.gap);
                        let col = colf.floor() as usize;
                        if col < m.cols {
                            let cell_x = m.x0 + col as f32 * (m.card_w + m.gap);
                            if mx <= cell_x + m.card_w {
                                let slot = row * m.cols + col;
                                if slot < m.slots {
                                    if m.related_slot == Some(slot) {
                                        for i in 0..model.search_related.len().min(8usize) {
                                            let rr = search_related_row_rect(&m, slot, i);
                                            let rr = (rr.0, rr.1 - model.browse_scroll, rr.2, rr.3);
                                            if in_r(rr) { return UiHit::BrowseRelated(i); }
                                        }
                                    } else if let Some(idx) = search_slot_video_idx(&m, slot) {
                                        if idx < model.browse_cards_len {
                                            return UiHit::BrowseCard(idx);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            return UiHit::BrowseSwallow;
        }
    }
    if !model.fullscreen && model.browse_page == BROWSE_PICKS && model.side_panel == PANEL_NONE {
        for (i, r) in pick_tab_rects(cw, ch, model.fullscreen, model.comments_open).into_iter().enumerate() {
            if in_r(r) {
                return UiHit::PickTab(i);
            }
        }
        let (bx, by, bw, bh) = browse_content_rect(cw, ch, BROWSE_PICKS);
        if mx >= bx && mx <= bx + bw && my >= by && my <= by + bh {
            if my >= picks_top() {
                for r in picks_card_rects(cw, model.browse_cards_len) {
                    let rr = (r.x, r.y - model.browse_scroll, r.w, r.h);
                    if in_r(rr) {
                        return UiHit::BrowseCard(r.idx);
                    }
                }
            }
            return UiHit::BrowseSwallow;
        }
    }
    if !model.fullscreen && model.browse_page == BROWSE_LIVE && model.side_panel == PANEL_NONE {
        // 顶部频道 tabs（固定行）
        for (i, r) in live_plaza_chan_rects(cw).into_iter().enumerate() {
            if in_r(r) {
                return UiHit::LiveChan(i);
            }
        }
        let (bx, by, bw, bh) = browse_content_rect(cw, ch, BROWSE_LIVE);
        if mx >= bx && mx <= bx + bw && my >= by && my <= by + bh {
            let top = live_plaza_top();
            if my >= top {
                let sc = model.browse_scroll;
                for (i, r) in live_plaza_sub_rects(cw, ch).into_iter().enumerate() {
                    let rr = (r.0, r.1 - sc, r.2, r.3);
                    if in_r(rr) {
                        return UiHit::LiveSub(i);
                    }
                }
                for (i, r) in live_plaza_follow_rects(cw, ch, model.live_follows_len).into_iter().enumerate() {
                    let rr = (r.0, r.1 - sc, r.2, r.3);
                    if in_r(rr) {
                        return UiHit::LivePlazaFollow(i);
                    }
                }
                for (idx, r) in live_plaza_card_rects(cw, ch, model.live_feat_len, model.live_grid_len) {
                    let rr = (r.0, r.1 - sc, r.2, r.3);
                    if in_r(rr) {
                        return UiHit::LiveCard(idx);
                    }
                }
            }
            return UiHit::LivePlazaSwallow;
        }
    }
    if model.pick_active && !model.fullscreen {
        for (i, r) in pick_tab_rects(cw, ch, model.fullscreen, model.comments_open).into_iter().enumerate() {
            if in_r(r) {
                return UiHit::PickTab(i);
            }
        }
    }
    if model.side_panel != PANEL_NONE && !model.fullscreen {
        if in_r(side_panel_close_rect(cw, ch)) {
            return UiHit::PanelClose;
        }
        let (px, py, pw, ph) = side_panel_rect(cw, ch);
        if mx >= px && mx <= px + pw && my >= py && my <= py + ph {
            if !model.logged_in {
                if in_r(panel_login_btn_rect(cw, ch)) {
                    return UiHit::PanelLogin;
                }
                return UiHit::SidePanel;
            }
            if model.side_panel == PANEL_MESSAGES {
                return im_panel_hit(&model.im, model.im_chats, px, py, pw, ph, mx, my);
            }
            if model.panel_rows > 0 && my >= py + 57.0 && my <= py + ph - 6.0 {
                let idx = ((my - (py + 57.0) + model.panel_scroll.max(0.0)) / 82.0).floor() as usize;
                if idx < model.panel_rows {
                    return UiHit::PanelRow(idx);
                }
            }
            return UiHit::SidePanel;
        }
    }

    // 1.0.9: 弹幕 settings popover floats above the controls, below dropdowns.
    if model.dm_menu_open {
        for i in 0..DM_MENU_ITEMS {
            if in_r(dm_menu_item_rect(cw, ch, model.fullscreen, model.comments_open, model.quality, model.speed, i)) {
                return UiHit::DmSettingItem(i);
            }
        }
        let (dx0, dy0, dw0, dh0) = dm_menu_rect(cw, ch, model.fullscreen, model.comments_open, model.quality, model.speed);
        if mx >= dx0 && mx <= dx0 + dw0 && my >= dy0 && my <= dy0 + dh0 {
            return UiHit::DmMenuSwallow;
        }
    }

    // Quality dropdown first (it floats above everything).
    if model.quality_menu_open {
        let count = model.quality_count;
        for i in 0..count {
            let r = quality_option_rect(cw, ch, model.fullscreen, model.comments_open, model.quality, model.speed, count, i);
            if in_r(r) {
                return UiHit::QualityOpt(i);
            }
        }
        let (mx0, my0, mw, mh) = quality_menu_geometry(cw, ch, model.fullscreen, model.comments_open, model.quality, model.speed, count);
        if mx >= mx0 && mx <= mx0 + mw && my >= my0 && my <= my0 + mh {
            return UiHit::MenuSwallow;
        }
    }

    // v1.0.72 U09：合集面板（浮在播放器左下，优先于播放器控件命中）
    if model.mix_panel_open {
        let (x, y, w, h) = mix_panel_rect(cw, ch);
        if mx >= x && mx <= x + w && my >= y && my <= y + h {
            for i in 0..model.mix_rows_len {
                let r = mix_row_rect(cw, ch, i);
                if in_r(r) {
                    return UiHit::MixRow(i);
                }
            }
            return UiHit::MenuSwallow;
        }
    }

    // Overlay buttons swallow the rest.
    let ok = model.overlay;
    if ok != OverlayKind::None {
        let btn = center_button_rect(cw, ch, model.fullscreen, model.comments_open);
        if in_r(btn) {
            match ok {
                OverlayKind::ErrorRetry => return UiHit::Retry,
                OverlayKind::ErrorSkip => return UiHit::Skip,
                OverlayKind::Replay => return UiHit::Replay,
                _ => {}
            }
        }
        if ok == OverlayKind::ErrorRetry || ok == OverlayKind::ErrorSkip || ok == OverlayKind::Replay {
            return UiHit::None;
        }
    }

    // Top bar nav (search and right icons were handled above).
    if !model.fullscreen && !model.immersive {
        if in_r(settings_icon_rect(ch)) {
            return UiHit::Settings;
        }
        if in_r(help_icon_rect(ch)) {
            return UiHit::HelpIcon;
        }
        for i in 0..7 {
            if let Some(r) = nav_item_rect_in(nav_lay, i) {
                if in_r(r) {
                    return UiHit::Nav(i);
                }
            }
        }
    }

    // M8: "我的" page covers the stage (tabs + rows + close).
    if model.mine_open && !model.fullscreen {
        let (sx, sy, sw, sh) = stage_rect(cw, ch, model.fullscreen, model.comments_open);
        if mx >= sx && mx <= sx + sw && my >= sy && my <= sy + sh {
            if in_r(mine_close_rect(cw, ch)) {
                return UiHit::MineClose;
            }
            if in_r(mine_save_toggle_rect(cw, ch)) {
                return UiHit::MineSaveLogin;
            }
            for i in 0..MINE_TAB_COUNT {
                if in_r(mine_tab_rect(cw, ch, i)) {
                    return UiHit::MineTab(i);
                }
            }
            if in_r(mine_batch_rect(cw, ch)) {
                return UiHit::MineBatchToggle;
            }
            // 筛选下拉展开时优先命中选项
            if model.mine_sort_open {
                for i in 0..MINE_SORT_OPTS.len() {
                    if in_r(mine_sort_opt_rect(cw, ch, i)) {
                        return UiHit::MineSortOpt(i as u8);
                    }
                }
                let (sx0, sy0, _, _) = mine_sort_button_rect(cw, ch);
                let menu_r = (sx0 - 6.0, sy0 + 34.0, sx0, sy0 + 34.0 + MINE_SORT_OPTS.len() as f32 * 34.0 + 2.0);
                if mx >= menu_r.0 && mx <= sx0 + 72.0 && my >= menu_r.1 && my <= menu_r.3 {
                    return UiHit::MineSwallow;
                }
            }
            if in_r(mine_search_rect(cw, ch)) {
                if model.mine_search_has_text && in_r(mine_search_clear_rect(cw, ch)) {
                    return UiHit::MineSearchClear;
                }
                return UiHit::MineSearch;
            }
            if in_r(mine_sort_button_rect(cw, ch)) {
                return UiHit::MineSortToggle;
            }
            if in_r(mine_view_rect(cw, ch)) {
                return UiHit::MineViewToggle;
            }
            for i in 0..MINE_SUBTABS.len() {
                if in_r(mine_subtab_rect(cw, ch, i)) {
                    return UiHit::MineSubtab(i as u8);
                }
            }
            if model.mine_batch {
                if in_r(mine_batch_done_rect(cw, ch)) {
                    return UiHit::MineBatchDone;
                }
                if in_r(mine_batch_remove_rect(cw, ch)) {
                    return UiHit::MineBatchRemove;
                }
                if in_r(mine_batch_all_rect(cw, ch)) {
                    return UiHit::MineBatchAll;
                }
            }
            let (_, vy, vw, vh) = mine_list_rect(cw, ch);
            if my >= vy && my <= vy + vh && my <= sy + sh - if model.mine_batch { 48.0 } else { 0.0 } {
                if model.mine_view_list {
                    let gy = vy + MINE_GROUP_H - model.mine_scroll.max(0.0);
                    if my >= gy && my <= gy + model.mine_rows as f32 * 86.0 {
                        let idx = ((my - gy) / 86.0).floor() as usize;
                        if idx < model.mine_rows && mx >= sx + MINE_PAD_X && mx <= sx + MINE_PAD_X + vw - MINE_PAD_X * 2.0 {
                            return UiHit::MineRow(idx);
                        }
                    }
                } else {
                    let (gx, gy0, _, _, cols, card_w, cover_h, row_h) = mine_grid_metrics(cw, ch);
                    let gy = gy0 + MINE_GROUP_H - model.mine_scroll.max(0.0);
                    let cw_gap = card_w + MINE_GRID_GAP;
                    if my >= gy && mx >= gx {
                        let col = ((mx - gx) / cw_gap).floor() as usize;
                        let col_x = gx + col as f32 * cw_gap;
                        if col < cols && mx <= col_x + card_w {
                            let row = ((my - gy) / row_h).floor() as usize;
                            let idx = row * cols + col;
                            if idx < model.mine_rows && my <= gy + row as f32 * row_h + row_h {
                                let _ = cover_h;
                                return UiHit::MineRow(idx);
                            }
                        }
                    }
                }
            }
            return UiHit::MineSwallow;
        }
    }

    // Comment panel.
    if model.comments_open {
        if in_r(comment_close_rect(cw, ch, model.fullscreen)) {
            return UiHit::CommentClose;
        }
        let pr = comment_panel_rect(cw, ch, model.fullscreen);
        if mx >= pr.0 && mx <= pr.0 + pr.2 && my >= pr.1 && my <= pr.1 + pr.3 {
            return UiHit::CommentPanel;
        }
    }

    // Mini-player (小窗模式): only a compact bar + progress bar + click-to-toggle.
    if model.mini {
        let (_, _, cy) = progress_geometry(cw, ch, true, false);
        if model.show_controls {
            if my >= cy && my <= ch {
                if mx >= 6.0 && mx <= 42.0 {
                    return UiHit::PlayPause;
                }
                return UiHit::Video;
            }
            if my >= cy - 10.0 && my < cy {
                return UiHit::Progress;
            }
        }
        return UiHit::Video;
    }

    // Controls + progress.
    if model.show_controls {
        if model.image_post {
            // 1:1 复刻（D17）：图文作品精简控制条（顺序连播 / 清屏 / 画中画 / 音量 / 全屏，无进度条）。
            let l = image_controls_layout(cw, ch, model.fullscreen, model.comments_open);
            if in_r(l.play) {
                return UiHit::PlayPause;
            }
            if in_r(l.order) {
                return UiHit::AutoNext;
            }
            if in_r(l.clear) {
                return UiHit::ClearScreen;
            }
            if in_r(l.pip) {
                return UiHit::Pip;
            }
            if in_r(l.fs) {
                return UiHit::Fullscreen;
            }
            let hover = model.volume_open && mx >= l.slider_x0 - 8.0 && mx <= l.slider_x1 + 8.0 && (my - l.slider_y).abs() <= 14.0;
            if hover {
                return UiHit::VolumeSlider;
            }
            if in_r((l.vol.0 - 4.0, l.vol.1, l.vol.2 + 8.0, l.vol.3)) {
                return UiHit::VolumeIcon;
            }
        } else {
        let l = controls_layout(cw, ch, model.fullscreen, model.comments_open, model.quality, model.speed);
        if in_r(l.play) {
            return UiHit::PlayPause;
        }
        if in_r(l.danmaku_toggle) {
            // left half toggles danmaku on/off, right half opens the 弹幕 settings popover
            if mx >= l.danmaku_toggle.0 + 34.0 {
                return UiHit::DanmakuSetting;
            }
            return UiHit::DanmakuToggle;
        }
        if in_r(l.send) {
            return UiHit::DanmakuSend;
        }
        if in_r(l.input) {
            return UiHit::DanmakuInput;
        }
        if in_r(l.auto) {
            return UiHit::AutoNext;
        }
        if in_r(l.clear) {
            return UiHit::ClearScreen;
        }
        if in_r(l.smart) {
            return UiHit::Smart;
        }
        if in_r(l.speed) {
            return UiHit::Speed;
        }
        if in_r(l.qual) {
            return if model.immersive { UiHit::Settings } else { UiHit::Quality };
        }
        if in_r(l.pip) {
            return UiHit::Pip;
        }
        if in_r(l.fs) {
            return UiHit::Fullscreen;
        }
        let hover = model.volume_open && mx >= l.slider_x0 - 8.0 && mx <= l.slider_x1 + 8.0 && (my - l.slider_y).abs() <= 14.0;
        if hover {
            return UiHit::VolumeSlider;
        }
        if in_r((l.vol.0 - 4.0, l.vol.1, l.vol.2 + 8.0, l.vol.3)) {
            return UiHit::VolumeIcon;
        }
        let (x0, x1, cy) = progress_geometry(cw, ch, model.fullscreen, model.comments_open);
        if mx >= x0 && mx <= x1 && my >= cy - 10.0 && my <= cy + 2.0 {
            return UiHit::Progress;
        }
        // v1.0.92：进度条下方区域全部吞掉点击（包括控制条按钮间的空隙与底边）——不暂停视频、不触发双击全屏。
        let (sx0, sy0, sw0, sh0) = stage_rect_layout(cw, ch, model.fullscreen, model.comments_open);
        if mx >= sx0 && mx <= sx0 + sw0 && my > cy + 2.0 && my <= sy0 + sh0 {
            return UiHit::ControlDead;
        }
        }
    }

    // D17+：图文作品左右翻页圆钮（多图才显示；清屏/小窗时跟随隐藏）。
    // 位置在舞台中部，优先级在控制条之后、右 rail / 上下作品胶囊之前（与绘制层一致）。
    if model.image_post && model.image_count > 1 && !model.clear_screen && !model.mini {
        let (lp, rp) = image_arrows_rects(cw, ch, model.fullscreen, model.comments_open);
        if in_r(lp) {
            return UiHit::ImgPrev;
        }
        if in_r(rp) {
            return UiHit::ImgNext;
        }
    }

    // Rail: avatar (+ follow), heart, comment, star, share.
    if model.has_video {
        let imode = model.image_post;
        let rail = if imode {
            image_rail_layout(cw, ch, model.fullscreen, model.comments_open, model.rail_item_level)
        } else {
            rail_layout(cw, ch, model.fullscreen, model.comments_open, model.rail_item_level)
        };
        let rs = rail.scale;
        // 1.1.12：图文页热区按 5 项（无「听抖音」）切分，尺寸/间距与视频页一致。
        let zones = rail_action_rects(&rail, imode);
        // 先判 CommentIcon / Like / Collect / Share / More 之外的头像与关注加号，保持原 Follow/AuthorHome 优先级
        let (acx, acy) = rail.avatar;
        let (bcx, bcy, fr) = rail_follow_badge(&rail, false);
        let _ = bcx;
        let db = (mx - acx).powi(2) + (my - bcy).powi(2);
        if db <= fr * fr {
            return UiHit::Follow;
        }
        let da = (mx - acx).powi(2) + (my - acy).powi(2);
        let da_r = (25.0 * rs).min((r_like_dist(&rail) - 4.0).max(12.0));
        if da <= da_r * da_r {
            return UiHit::AuthorHome;
        }
        for (h, rc) in zones.iter() {
            if in_r(*rc) {
                return *h;
            }
        }
    }

    // Right gutter previous/next capsule (drawn only when the gutter has room; image post keeps it).
    if !model.mine_open {
        if let Some((up, down)) = nav_capsule_rects(cw, ch, model.fullscreen, model.comments_open, model.image_post, model.rail_item_level) {
            if in_r(up) {
                return UiHit::RailPrev;
            }
            if in_r(down) {
                return UiHit::RailNext;
            }
        }
    }

    // 1.0.34: 合集胶囊（点击只吞掉，避免误触暂停视频）。
    if !model.fullscreen && model.has_video && !model.comments_open && !model.collection.is_empty()
        && matches!(model.overlay, OverlayKind::None)
    {
        let cr = collection_pill_rect(cw, ch, model.fullscreen, model.collection);
        if in_r(cr) {
            return UiHit::Collection;
        }
    }

    // Stage = video click area.
    let (sx, sy, sw, sh) = stage_rect_layout(cw, ch, model.fullscreen, model.comments_open);
    if mx >= sx && mx <= sx + sw && my >= sy && my <= sy + sh {
        return UiHit::Video;
    }
    UiHit::None
}

// ------------------------------------------------------------------ drawing

fn hover(m: Option<(f32, f32)>, r: (f32, f32, f32, f32)) -> bool {
    match m {
        Some((x, y)) => x >= r.0 && x <= r.0 + r.2 && y >= r.1 && y <= r.1 + r.3,
        None => false,
    }
}

fn solid(ctx: &d2d::ID2D1DeviceContext, r: f32, g: f32, b: f32, a: f32) -> d2d::ID2D1SolidColorBrush {
    unsafe {
        let c = d2dc::D2D1_COLOR_F { r, g, b, a };
        ctx.CreateSolidColorBrush(&c, None).expect("CreateSolidColorBrush")
    }
}

struct Palette {
    bg0: d2d::ID2D1SolidColorBrush,         // official --color-bg-b0 #161823
    pill: d2d::ID2D1SolidColorBrush,        // selected nav pill #2C2E38 (rgba(255,255,255,.08) on #161823)
    panel: d2d::ID2D1SolidColorBrush,       // --color-bg-b1 #252632
    input: d2d::ID2D1SolidColorBrush,       // --color-bg-b2 #33343F
    search_bg: d2d::ID2D1SolidColorBrush,   // search field #393A44 (sampled from official 8.8.1)
    hover: d2d::ID2D1SolidColorBrush,       // rgba(255,255,255,.08)
    text: d2d::ID2D1SolidColorBrush,        // --color-text-t0 rgba(255,255,255,.92)
    sub: d2d::ID2D1SolidColorBrush,         // --color-text-t1 rgba(255,255,255,.72)
    weak: d2d::ID2D1SolidColorBrush,        // --color-text-t2 rgba(255,255,255,.46)
    hairline: d2d::ID2D1SolidColorBrush,    // rgba(255,255,255,.06)
    track: d2d::ID2D1SolidColorBrush,       // rgba(255,255,255,.20)
    red: d2d::ID2D1SolidColorBrush,         // #FE2C55
    yellow: d2d::ID2D1SolidColorBrush,      // #FAD015 (official yellow-500, hashtag link color)
    black: d2d::ID2D1SolidColorBrush,
    black_a: d2d::ID2D1SolidColorBrush,     // rgba(0,0,0,0.45)
    shadow: d2d::ID2D1SolidColorBrush,      // rgba(0,0,0,0.82) 亮色画面文字投影
    scrim: d2d::ID2D1LinearGradientBrush,
}

#[derive(Clone, Copy)]
enum Seg {
    M(f32, f32),
    L(f32, f32),
    C(f32, f32, f32, f32, f32, f32),
    Z,
}

struct Icons {
    compass_needle: d2d::ID2D1PathGeometry,
    sparkle: d2d::ID2D1PathGeometry,
    heart: d2d::ID2D1PathGeometry,
    comment: d2d::ID2D1PathGeometry,
    bubble_fill: d2d::ID2D1PathGeometry,
    star: d2d::ID2D1PathGeometry,
    play: d2d::ID2D1PathGeometry,
    fs_enter: d2d::ID2D1PathGeometry,
    fs_exit: d2d::ID2D1PathGeometry,
    volume: d2d::ID2D1PathGeometry,
    volume_waves: d2d::ID2D1PathGeometry,
    mute_x: d2d::ID2D1PathGeometry,
    note: d2d::ID2D1PathGeometry,
    close: d2d::ID2D1PathGeometry,
    check: d2d::ID2D1PathGeometry,
    plus: d2d::ID2D1PathGeometry,
    replay: d2d::ID2D1PathGeometry,
    search: d2d::ID2D1PathGeometry,
    image: d2d::ID2D1PathGeometry,
    bell: d2d::ID2D1PathGeometry,
    person: d2d::ID2D1PathGeometry,
    people: d2d::ID2D1PathGeometry,
    chat: d2d::ID2D1PathGeometry,
    share: d2d::ID2D1PathGeometry,
    share_fill: d2d::ID2D1PathGeometry,
    headphone: d2d::ID2D1PathGeometry,
    chev_up: d2d::ID2D1PathGeometry,
    chev_down: d2d::ID2D1PathGeometry,
    pin: d2d::ID2D1PathGeometry,
    gear: d2d::ID2D1PathGeometry,
    playc: d2d::ID2D1PathGeometry,
    db: d2d::ID2D1PathGeometry,
    key: d2d::ID2D1PathGeometry,
    info: d2d::ID2D1PathGeometry,
    chev_right: d2d::ID2D1PathGeometry,
    chev_left: d2d::ID2D1PathGeometry,
    popout: d2d::ID2D1PathGeometry,
    folder: d2d::ID2D1PathGeometry,
    smile: d2d::ID2D1PathGeometry,
    send_arrow: d2d::ID2D1PathGeometry,
    bell_off: d2d::ID2D1PathGeometry,
    exit_door: d2d::ID2D1PathGeometry,
    // 设置 → 更新页图标（下载 / 时钟 / 文档 / 地球 / 上下箭头）
    download: d2d::ID2D1PathGeometry,
    clock: d2d::ID2D1PathGeometry,
    doc: d2d::ID2D1PathGeometry,
    globe: d2d::ID2D1PathGeometry,
    swap: d2d::ID2D1PathGeometry,
    stroke: d2d::ID2D1StrokeStyle,
}

const S_PLAYC: &[Seg] = &[
    Seg::M(20.5, 12.0),
    Seg::C(20.5, 16.7, 16.7, 20.5, 12.0, 20.5),
    Seg::C(7.3, 20.5, 3.5, 16.7, 3.5, 12.0),
    Seg::C(3.5, 7.3, 7.3, 3.5, 12.0, 3.5),
    Seg::C(16.7, 3.5, 20.5, 7.3, 20.5, 12.0),
    Seg::Z,
    Seg::M(10.0, 8.3),
    Seg::L(16.0, 12.0),
    Seg::L(10.0, 15.7),
    Seg::Z,
];
const S_DB: &[Seg] = &[
    Seg::M(4.0, 6.0),
    Seg::C(4.0, 3.9, 7.6, 2.6, 12.0, 2.6),
    Seg::C(16.4, 2.6, 20.0, 3.9, 20.0, 6.0),
    Seg::C(20.0, 8.1, 16.4, 9.4, 12.0, 9.4),
    Seg::C(7.6, 9.4, 4.0, 8.1, 4.0, 6.0),
    Seg::Z,
    Seg::M(4.0, 6.0),
    Seg::L(4.0, 18.0),
    Seg::C(4.0, 20.1, 7.6, 21.4, 12.0, 21.4),
    Seg::C(16.4, 21.4, 20.0, 20.1, 20.0, 18.0),
    Seg::L(20.0, 6.0),
    Seg::M(4.0, 12.0),
    Seg::C(4.0, 14.1, 7.6, 15.4, 12.0, 15.4),
    Seg::C(16.4, 15.4, 20.0, 14.1, 20.0, 12.0),
];
const S_KEY: &[Seg] = &[
    Seg::M(11.6, 12.6),
    Seg::C(11.6, 14.7, 9.9, 16.4, 7.8, 16.4),
    Seg::C(5.7, 16.4, 4.0, 14.7, 4.0, 12.6),
    Seg::C(4.0, 10.5, 5.7, 8.8, 7.8, 8.8),
    Seg::C(9.9, 8.8, 11.6, 10.5, 11.6, 12.6),
    Seg::M(10.9, 11.3),
    Seg::L(20.0, 2.6),
    Seg::M(16.2, 6.3),
    Seg::L(18.8, 8.8),
    Seg::M(13.4, 9.0),
    Seg::L(15.6, 11.1),
];
const S_INFO: &[Seg] = &[
    Seg::M(20.6, 12.0),
    Seg::C(20.6, 16.7, 16.7, 20.6, 12.0, 20.6),
    Seg::C(7.3, 20.6, 3.4, 16.7, 3.4, 12.0),
    Seg::C(3.4, 7.3, 7.3, 3.4, 12.0, 3.4),
    Seg::C(16.7, 3.4, 20.6, 7.3, 20.6, 12.0),
    Seg::Z,
    Seg::M(12.0, 11.2),
    Seg::L(12.0, 16.4),
    Seg::M(12.0, 7.9),
    Seg::L(12.0, 8.0),
];
const S_CHEV_RIGHT: &[Seg] = &[Seg::M(9.5, 6.5), Seg::L(15.0, 12.0), Seg::L(9.5, 17.5)];

const S_SHARE: &[Seg] = &[
    Seg::M(13.5, 5.0),
    Seg::L(19.5, 10.0),
    Seg::L(13.5, 15.0),
    Seg::M(19.0, 10.0),
    Seg::L(11.5, 10.0),
    Seg::L(8.0, 12.0),
    Seg::L(6.0, 15.0),
    Seg::L(6.0, 19.5),
];
const S_MUSIC: &[Seg] = &[
    Seg::M(9.0, 17.5),
    Seg::L(9.0, 6.0),
    Seg::L(18.0, 4.0),
    Seg::L(18.0, 14.8),
];
const S_BUBBLE: &[Seg] = &[
    Seg::M(4.5, 5.0),
    Seg::L(19.5, 5.0),
    Seg::L(19.5, 16.0),
    Seg::L(12.5, 16.0),
    Seg::L(8.5, 20.0),
    Seg::L(8.5, 16.0),
    Seg::L(4.5, 16.0),
    Seg::Z,
];
/// Filled speech bubble with lower-left tail used by the right action rail.
const S_BUBBLE_FILL: &[Seg] = &[
    Seg::M(5.6, 3.6),
    Seg::L(18.4, 3.6),
    Seg::C(19.9, 3.6, 21.0, 4.7, 21.0, 6.2),
    Seg::L(21.0, 14.6),
    Seg::C(21.0, 16.1, 19.9, 17.2, 18.4, 17.2),
    Seg::L(12.4, 17.2),
    Seg::L(8.0, 21.0),
    Seg::L(8.0, 17.2),
    Seg::L(5.6, 17.2),
    Seg::C(4.1, 17.2, 3.0, 16.1, 3.0, 14.6),
    Seg::L(3.0, 6.2),
    Seg::C(3.0, 4.7, 4.1, 3.6, 5.6, 3.6),
    Seg::Z,
];
/// Filled curved share arrow (24x24 box).
const S_SHARE_FILL: &[Seg] = &[
    Seg::M(13.6, 4.6),
    Seg::L(21.8, 11.4),
    Seg::L(13.6, 18.2),
    Seg::L(13.6, 14.0),
    Seg::C(8.4, 14.0, 5.2, 15.9, 3.4, 20.2),
    Seg::C(2.8, 13.6, 6.9, 9.0, 13.6, 9.0),
    Seg::Z,
];
/// Headphone band for the "听抖音" rail entry; earcups are filled capsule rects.
const S_HEADPHONE: &[Seg] = &[
    Seg::M(4.4, 17.0),
    Seg::L(4.4, 11.8),
    Seg::C(4.4, 7.4, 7.7, 3.9, 12.0, 3.9),
    Seg::C(16.3, 3.9, 19.6, 7.4, 19.6, 11.8),
    Seg::L(19.6, 17.0),
];
const S_CHEV_UP: &[Seg] = &[
    Seg::M(7.0, 14.5),
    Seg::L(12.0, 9.5),
    Seg::L(17.0, 14.5),
];
const S_CHEV_DOWN: &[Seg] = &[
    Seg::M(7.0, 9.5),
    Seg::L(12.0, 14.5),
    Seg::L(17.0, 9.5),
];
const S_CHAT: &[Seg] = &[
    Seg::M(4.2, 6.2),
    Seg::C(4.2, 4.9, 5.3, 3.8, 6.6, 3.8),
    Seg::L(17.4, 3.8),
    Seg::C(18.7, 3.8, 19.8, 4.9, 19.8, 6.2),
    Seg::L(19.8, 14.3),
    Seg::C(19.8, 15.6, 18.7, 16.7, 17.4, 16.7),
    Seg::L(10.8, 16.7),
    Seg::L(6.6, 20.2),
    Seg::L(6.6, 16.7),
    Seg::C(5.3, 16.7, 4.2, 15.6, 4.2, 14.3),
    Seg::Z,
];
const S_PEOPLE: &[Seg] = &[
    // front person: head + shoulders
    Seg::M(9.0, 4.6),
    Seg::C(10.8, 4.6, 12.3, 6.1, 12.3, 7.9),
    Seg::C(12.3, 9.7, 10.8, 11.2, 9.0, 11.2),
    Seg::C(7.2, 11.2, 5.7, 9.7, 5.7, 7.9),
    Seg::C(5.7, 6.1, 7.2, 4.6, 9.0, 4.6),
    Seg::Z,
    Seg::M(2.8, 20.0),
    Seg::C(2.8, 16.1, 5.5, 14.1, 9.0, 14.1),
    Seg::C(12.5, 14.1, 15.2, 16.1, 15.2, 20.0),
    // back person (partial)
    Seg::M(16.4, 5.4),
    Seg::C(17.9, 5.4, 19.1, 6.6, 19.1, 8.2),
    Seg::C(19.1, 9.8, 17.9, 11.0, 16.4, 11.0),
    Seg::M(16.8, 14.4),
    Seg::C(19.6, 14.8, 21.4, 16.7, 21.4, 20.0),
];
const S_CORNERS_IN: &[Seg] = &[
    Seg::M(3.5, 9.0),
    Seg::L(3.5, 3.5),
    Seg::L(9.0, 3.5),
    Seg::M(15.0, 3.5),
    Seg::L(20.5, 3.5),
    Seg::L(20.5, 9.0),
    Seg::M(20.5, 15.0),
    Seg::L(20.5, 20.5),
    Seg::L(15.0, 20.5),
    Seg::M(9.0, 20.5),
    Seg::L(3.5, 20.5),
    Seg::L(3.5, 15.0),
];
const S_CORNERS_OUT: &[Seg] = &[
    Seg::M(3.5, 9.0),
    Seg::L(9.0, 9.0),
    Seg::L(9.0, 3.5),
    Seg::M(15.0, 3.5),
    Seg::L(15.0, 9.0),
    Seg::L(20.5, 9.0),
    Seg::M(20.5, 15.0),
    Seg::L(15.0, 15.0),
    Seg::L(15.0, 20.5),
    Seg::M(9.0, 20.5),
    Seg::L(9.0, 15.0),
    Seg::L(3.5, 15.0),
];
const S_VOL: &[Seg] = &[
    Seg::M(4.0, 9.0),
    Seg::L(7.5, 9.0),
    Seg::L(12.0, 5.0),
    Seg::L(12.0, 19.0),
    Seg::L(7.5, 15.0),
    Seg::L(4.0, 15.0),
    Seg::Z,
];
const S_VOL_WAVES: &[Seg] = &[
    Seg::M(15.2, 9.2),
    Seg::C(16.8, 10.8, 16.8, 13.2, 15.2, 14.8),
    Seg::M(17.8, 6.8),
    Seg::C(20.6, 9.6, 20.6, 14.4, 17.8, 17.2),
];
const S_MUTE_X: &[Seg] = &[
    Seg::M(15.5, 9.5),
    Seg::L(20.2, 14.5),
    Seg::M(20.2, 9.5),
    Seg::L(15.5, 14.5),
];
const S_CLOSE: &[Seg] = &[
    Seg::M(6.0, 6.0),
    Seg::L(18.0, 18.0),
    Seg::M(18.0, 6.0),
    Seg::L(6.0, 18.0),
];
const S_CHECK: &[Seg] = &[
    Seg::M(5.0, 12.5),
    Seg::L(10.0, 17.5),
    Seg::L(19.0, 7.0),
];
const S_PLUS: &[Seg] = &[
    Seg::M(12.0, 6.0),
    Seg::L(12.0, 18.0),
    Seg::M(6.0, 12.0),
    Seg::L(18.0, 12.0),
];
const S_REPLAY: &[Seg] = &[
    Seg::M(19.0, 12.0),
    Seg::C(19.0, 16.2, 15.6, 19.5, 11.5, 19.5),
    Seg::C(7.4, 19.5, 4.5, 16.2, 4.5, 12.0),
    Seg::C(4.5, 7.8, 7.4, 4.5, 11.5, 4.5),
    Seg::C(14.6, 4.5, 17.2, 6.2, 18.4, 8.8),
    Seg::M(19.2, 4.2),
    Seg::L(18.4, 8.8),
    Seg::L(14.2, 7.6),
];

unsafe fn build_geom(factory: &d2d::ID2D1Factory, segs: &[Seg], filled: bool) -> d2d::ID2D1PathGeometry {
    let g = factory.CreatePathGeometry().expect("CreatePathGeometry");
    let sink = g.Open().expect("Open sink");
    let begin = if filled { d2dc::D2D1_FIGURE_BEGIN_FILLED } else { d2dc::D2D1_FIGURE_BEGIN_HOLLOW };
    let mut open = false;
    for s in segs {
        match *s {
            Seg::M(x, y) => {
                if open {
                    sink.EndFigure(d2dc::D2D1_FIGURE_END_OPEN);
                }
                sink.BeginFigure(d2dc::D2D_POINT_2F { x, y }, begin);
                open = true;
            }
            Seg::L(x, y) => {
                if open {
                    sink.AddLine(d2dc::D2D_POINT_2F { x, y });
                }
            }
            Seg::C(x1, y1, x2, y2, x3, y3) => {
                if open {
                    sink.AddBezier(&d2dc::D2D1_BEZIER_SEGMENT {
                        point1: d2dc::D2D_POINT_2F { x: x1, y: y1 },
                        point2: d2dc::D2D_POINT_2F { x: x2, y: y2 },
                        point3: d2dc::D2D_POINT_2F { x: x3, y: y3 },
                    });
                }
            }
            Seg::Z => {
                if open {
                    sink.EndFigure(d2dc::D2D1_FIGURE_END_CLOSED);
                    open = false;
                }
            }
        }
    }
    if open {
        sink.EndFigure(d2dc::D2D1_FIGURE_END_OPEN);
    }
    sink.Close().expect("sink close");
    g
}

const HEART: &[Seg] = &[
    Seg::M(12.0, 20.6),
    Seg::C(12.0, 20.6, 2.2, 14.3, 2.2, 8.5),
    Seg::C(2.2, 5.0, 4.9, 2.6, 8.3, 2.6),
    Seg::C(10.2, 2.6, 11.4, 3.8, 12.0, 5.1),
    Seg::C(12.6, 3.8, 13.8, 2.6, 15.7, 2.6),
    Seg::C(19.1, 2.6, 21.8, 5.0, 21.8, 8.5),
    Seg::C(21.8, 14.3, 12.0, 20.6, 12.0, 20.6),
    Seg::Z,
];
const STAR: &[Seg] = &[
    Seg::M(12.0, 2.0),
    Seg::L(14.85, 8.2),
    Seg::L(21.8, 9.15),
    Seg::L(16.7, 14.1),
    Seg::L(17.85, 21.0),
    Seg::L(12.0, 17.8),
    Seg::L(6.15, 21.0),
    Seg::L(7.3, 14.1),
    Seg::L(2.2, 9.15),
    Seg::L(9.15, 8.2),
    Seg::Z,
];
const NEEDLE: &[Seg] = &[
    Seg::M(16.4, 7.6),
    Seg::L(13.9, 13.9),
    Seg::L(7.6, 16.4),
    Seg::L(10.1, 10.1),
    Seg::Z,
];
// 放大镜：圆环（4 段三次贝塞尔）+ 手柄。此前这里只有手柄一根斜线，没有圆环，
// 在沉浸式顶栏/相关搜索行等只调 icon() 的地方会被看成搜索文字前多了一个「、」。
const S_SEARCH: &[Seg] = &[
    Seg::M(17.4, 10.8),
    Seg::C(17.4, 14.445, 14.445, 17.4, 10.8, 17.4),
    Seg::C(7.155, 17.4, 4.2, 14.445, 4.2, 10.8),
    Seg::C(4.2, 7.155, 7.155, 4.2, 10.8, 4.2),
    Seg::C(14.445, 4.2, 17.4, 7.155, 17.4, 10.8),
    Seg::Z,
    Seg::M(15.65, 15.65),
    Seg::L(20.6, 20.6),
];
const S_IMAGE: &[Seg] = &[
    Seg::M(4.0, 5.0),
    Seg::L(20.0, 5.0),
    Seg::L(20.0, 19.0),
    Seg::L(4.0, 19.0),
    Seg::Z,
    Seg::M(5.0, 16.0),
    Seg::L(10.0, 11.0),
    Seg::L(14.0, 15.0),
    Seg::L(17.0, 12.0),
    Seg::L(20.0, 15.0),
];
const S_BELL: &[Seg] = &[
    Seg::M(12.0, 3.0),
    Seg::C(8.7, 3.0, 6.3, 5.5, 6.3, 8.9),
    Seg::L(6.3, 12.7),
    Seg::L(4.1, 15.9),
    Seg::L(19.9, 15.9),
    Seg::L(17.7, 12.7),
    Seg::L(17.7, 8.9),
    Seg::C(17.7, 5.5, 15.3, 3.0, 12.0, 3.0),
    Seg::Z,
    Seg::M(9.7, 18.5),
    Seg::C(10.2, 19.8, 11.0, 20.6, 12.0, 20.6),
    Seg::C(13.0, 20.6, 13.8, 19.8, 14.3, 18.5),
];
const S_PIN: &[Seg] = &[
    // diagonal pushpin: cap bar, tapered body with flange, needle to bottom-left
    Seg::M(14.7, 4.1),
    Seg::L(18.1, 7.5),
    Seg::M(14.7, 4.1),
    Seg::L(12.2, 8.7),
    Seg::M(18.1, 7.5),
    Seg::L(13.5, 10.0),
    Seg::M(12.2, 8.7),
    Seg::L(13.5, 10.0),
    Seg::M(12.85, 9.35),
    Seg::L(8.9, 13.3),
];
const S_PERSON: &[Seg] = &[
    Seg::M(12.0, 4.0),
    Seg::C(9.8, 4.0, 8.2, 5.8, 8.2, 8.2),
    Seg::C(8.2, 10.6, 9.8, 12.4, 12.0, 12.4),
    Seg::C(14.2, 12.4, 15.8, 10.6, 15.8, 8.2),
    Seg::C(15.8, 5.8, 14.2, 4.0, 12.0, 4.0),
    Seg::Z,
    Seg::M(4.5, 20.0),
    Seg::C(4.5, 16.0, 8.0, 14.5, 12.0, 14.5),
    Seg::C(16.0, 14.5, 19.5, 16.0, 19.5, 20.0),
];
const SPARKLE: &[Seg] = &[
    Seg::M(12.0, 2.2),
    Seg::C(12.8, 7.6, 16.4, 11.2, 21.8, 12.0),
    Seg::C(16.4, 12.8, 12.8, 16.4, 12.0, 21.8),
    Seg::C(11.2, 16.4, 7.6, 12.8, 2.2, 12.0),
    Seg::C(7.6, 11.2, 11.2, 7.6, 12.0, 2.2),
    Seg::Z,
];
/// 设置 → 更新页图标（24×24 线性图标，与现有图标同笔画）。
const S_DOWNLOAD: &[Seg] = &[
    Seg::M(12.0, 3.6),
    Seg::L(12.0, 14.6),
    Seg::M(7.6, 10.4),
    Seg::L(12.0, 14.8),
    Seg::L(16.4, 10.4),
    Seg::M(4.6, 16.8),
    Seg::L(4.6, 19.6),
    Seg::L(19.4, 19.6),
    Seg::L(19.4, 16.8),
];
const S_CLOCK: &[Seg] = &[
    Seg::M(12.0, 3.4),
    Seg::C(16.7, 3.4, 20.6, 7.3, 20.6, 12.0),
    Seg::C(20.6, 16.7, 16.7, 20.6, 12.0, 20.6),
    Seg::C(7.3, 20.6, 3.4, 16.7, 3.4, 12.0),
    Seg::C(3.4, 7.3, 7.3, 3.4, 12.0, 3.4),
    Seg::Z,
    Seg::M(12.0, 7.2),
    Seg::L(12.0, 12.2),
    Seg::L(15.7, 14.3),
];
const S_DOC: &[Seg] = &[
    Seg::M(6.2, 3.6),
    Seg::L(14.4, 3.6),
    Seg::L(18.4, 7.6),
    Seg::L(18.4, 20.4),
    Seg::L(6.2, 20.4),
    Seg::Z,
    Seg::M(14.4, 3.6),
    Seg::L(14.4, 7.6),
    Seg::L(18.4, 7.6),
    Seg::M(9.0, 12.0),
    Seg::L(15.6, 12.0),
    Seg::M(9.0, 15.5),
    Seg::L(15.6, 15.5),
    Seg::M(9.0, 8.8),
    Seg::L(11.3, 8.8),
];
const S_GLOBE: &[Seg] = &[
    Seg::M(12.0, 3.4),
    Seg::C(16.7, 3.4, 20.6, 7.3, 20.6, 12.0),
    Seg::C(20.6, 16.7, 16.7, 20.6, 12.0, 20.6),
    Seg::C(7.3, 20.6, 3.4, 16.7, 3.4, 12.0),
    Seg::C(3.4, 7.3, 7.3, 3.4, 12.0, 3.4),
    Seg::Z,
    Seg::M(3.7, 12.0),
    Seg::L(20.3, 12.0),
    Seg::M(12.0, 3.4),
    Seg::C(14.8, 6.0, 15.6, 9.0, 15.6, 12.0),
    Seg::C(15.6, 15.0, 14.8, 18.0, 12.0, 20.6),
    Seg::M(12.0, 3.4),
    Seg::C(9.2, 6.0, 8.4, 9.0, 8.4, 12.0),
    Seg::C(8.4, 15.0, 9.2, 18.0, 12.0, 20.6),
];
const S_SWAP: &[Seg] = &[
    Seg::M(8.0, 4.0),
    Seg::L(8.0, 19.6),
    Seg::M(4.4, 7.6),
    Seg::L(8.0, 4.0),
    Seg::L(11.6, 7.6),
    Seg::M(16.0, 20.0),
    Seg::L(16.0, 4.4),
    Seg::M(12.4, 16.4),
    Seg::L(16.0, 20.0),
    Seg::L(19.6, 16.4),
];

impl Icons {
    unsafe fn new(ctx: &d2d::ID2D1DeviceContext) -> Icons {
        let factory: d2d::ID2D1Factory = ctx.GetFactory().expect("GetFactory");
        let props = d2d::D2D1_STROKE_STYLE_PROPERTIES {
            startCap: d2d::D2D1_CAP_STYLE_ROUND,
            endCap: d2d::D2D1_CAP_STYLE_ROUND,
            dashCap: d2d::D2D1_CAP_STYLE_ROUND,
            lineJoin: d2d::D2D1_LINE_JOIN_ROUND,
            miterLimit: 4.0,
            dashStyle: d2d::D2D1_DASH_STYLE_SOLID,
            dashOffset: 0.0,
        };
        let stroke = factory.CreateStrokeStyle(&props, None).expect("CreateStrokeStyle");
        // 齿轮：外圈 + 内圈 + 8 个齿
        let mut gear: Vec<Seg> = Vec::new();
        for (r, segs) in [(6.4f32, 28usize), (2.5f32, 18usize)] {
            gear.push(Seg::M(12.0 + r, 12.0));
            for i in 1..=segs {
                let a = i as f32 / segs as f32 * std::f32::consts::TAU;
                gear.push(Seg::L(12.0 + r * a.cos(), 12.0 + r * a.sin()));
            }
            gear.push(Seg::Z);
        }
        for i in 0..8 {
            let a = i as f32 / 8.0 * std::f32::consts::TAU + 0.3927;
            gear.push(Seg::M(12.0 + 6.4 * a.cos(), 12.0 + 6.4 * a.sin()));
            gear.push(Seg::L(12.0 + 8.3 * a.cos(), 12.0 + 8.3 * a.sin()));
        }
        Icons {
            compass_needle: build_geom(&factory, NEEDLE, true),
            sparkle: build_geom(&factory, SPARKLE, true),
            heart: build_geom(&factory, HEART, true),
            comment: build_geom(&factory, S_BUBBLE, false),
            bubble_fill: build_geom(&factory, S_BUBBLE_FILL, true),
            star: build_geom(&factory, STAR, true),
            play: build_geom(&factory, &[Seg::M(8.0, 5.0), Seg::L(19.0, 12.0), Seg::L(8.0, 19.0), Seg::Z], true),
            fs_enter: build_geom(&factory, S_CORNERS_IN, false),
            fs_exit: build_geom(&factory, S_CORNERS_OUT, false),
            volume: build_geom(&factory, S_VOL, false),
            volume_waves: build_geom(&factory, S_VOL_WAVES, false),
            mute_x: build_geom(&factory, S_MUTE_X, false),
            note: build_geom(&factory, S_MUSIC, false),
            close: build_geom(&factory, S_CLOSE, false),
            check: build_geom(&factory, S_CHECK, false),
            plus: build_geom(&factory, S_PLUS, false),
            replay: build_geom(&factory, S_REPLAY, false),
            search: build_geom(&factory, S_SEARCH, false),
            image: build_geom(&factory, S_IMAGE, false),
            bell: build_geom(&factory, S_BELL, false),
            person: build_geom(&factory, S_PERSON, false),
            people: build_geom(&factory, S_PEOPLE, false),
            chat: build_geom(&factory, S_CHAT, false),
            share: build_geom(&factory, S_SHARE, false),
            share_fill: build_geom(&factory, S_SHARE_FILL, true),
            headphone: build_geom(&factory, S_HEADPHONE, false),
            chev_up: build_geom(&factory, S_CHEV_UP, false),
            chev_down: build_geom(&factory, S_CHEV_DOWN, false),
            pin: build_geom(&factory, S_PIN, false),
            gear: build_geom(&factory, &gear, false),
            playc: build_geom(&factory, S_PLAYC, false),
            db: build_geom(&factory, S_DB, false),
            key: build_geom(&factory, S_KEY, false),
            info: build_geom(&factory, S_INFO, false),
            chev_right: build_geom(&factory, S_CHEV_RIGHT, false),
            chev_left: build_geom(&factory, &[Seg::M(15.0, 5.0), Seg::L(8.0, 12.0), Seg::L(15.0, 19.0)], false),
            popout: build_geom(&factory, &[
                Seg::M(14.0, 4.0), Seg::L(20.0, 4.0), Seg::L(20.0, 10.0),
                Seg::M(20.0, 4.0), Seg::L(11.0, 13.0),
                Seg::M(9.5, 5.5), Seg::L(6.0, 5.5), Seg::C(4.3, 5.5, 3.0, 6.8, 3.0, 8.5),
                Seg::L(3.0, 17.5), Seg::C(3.0, 19.2, 4.3, 20.5, 6.0, 20.5),
                Seg::L(15.5, 20.5), Seg::C(17.2, 20.5, 18.5, 19.2, 18.5, 17.5), Seg::L(18.5, 14.5),
            ], false),
            folder: build_geom(&factory, &[
                Seg::M(3.0, 7.0), Seg::C(3.0, 5.9, 3.9, 5.0, 5.0, 5.0), Seg::L(9.2, 5.0),
                Seg::L(11.3, 7.4), Seg::L(19.0, 7.4), Seg::C(20.1, 7.4, 21.0, 8.3, 21.0, 9.4),
                Seg::L(21.0, 17.6), Seg::C(21.0, 18.7, 20.1, 19.6, 19.0, 19.6), Seg::L(5.0, 19.6),
                Seg::C(3.9, 19.6, 3.0, 18.7, 3.0, 17.6), Seg::Z,
            ], false),
            smile: build_geom(&factory, &[
                Seg::M(20.5, 12.0), Seg::C(20.5, 16.7, 16.7, 20.5, 12.0, 20.5),
                Seg::C(7.3, 20.5, 3.5, 16.7, 3.5, 12.0), Seg::C(3.5, 7.3, 7.3, 3.5, 12.0, 3.5),
                Seg::C(16.7, 3.5, 20.5, 7.3, 20.5, 12.0), Seg::Z,
                Seg::M(8.2, 14.0), Seg::C(9.2, 16.2, 14.8, 16.2, 15.8, 14.0),
                Seg::M(8.8, 9.4), Seg::L(8.9, 9.4), Seg::M(15.1, 9.4), Seg::L(15.2, 9.4),
            ], false),
            send_arrow: build_geom(&factory, &[Seg::M(12.0, 19.0), Seg::L(12.0, 5.5), Seg::M(6.0, 11.5), Seg::L(12.0, 5.5), Seg::L(18.0, 11.5)], false),
            bell_off: build_geom(&factory, &[
                Seg::M(18.0, 15.0), Seg::L(18.0, 10.0), Seg::C(18.0, 6.7, 15.3, 4.0, 12.0, 4.0),
                Seg::C(8.7, 4.0, 6.0, 6.7, 6.0, 10.0), Seg::L(6.0, 15.0), Seg::L(4.0, 17.0), Seg::L(20.0, 17.0), Seg::Z,
                Seg::M(10.0, 20.0), Seg::C(10.6, 20.9, 13.4, 20.9, 14.0, 20.0),
                Seg::M(4.0, 4.0), Seg::L(20.0, 20.0),
            ], false),
            exit_door: build_geom(&factory, &[
                Seg::M(10.0, 4.0), Seg::L(5.5, 4.0), Seg::C(4.1, 4.0, 3.0, 5.1, 3.0, 6.5), Seg::L(3.0, 17.5),
                Seg::C(3.0, 18.9, 4.1, 20.0, 5.5, 20.0), Seg::L(10.0, 20.0),
                Seg::M(15.5, 8.0), Seg::L(19.5, 12.0), Seg::L(15.5, 16.0), Seg::M(19.5, 12.0), Seg::L(9.0, 12.0),
            ], false),
            download: build_geom(&factory, S_DOWNLOAD, false),
            clock: build_geom(&factory, S_CLOCK, false),
            doc: build_geom(&factory, S_DOC, false),
            globe: build_geom(&factory, S_GLOBE, false),
            swap: build_geom(&factory, S_SWAP, false),
            stroke,
        }
    }
}

#[derive(Hash, PartialEq, Eq, Clone, Copy)]
struct FmtKey {
    size10: u16,
    weight: i32,
    ha: u8,
    va: u8,
    wrap: bool,
}

struct CachedAvatar {
    brush: d2d::ID2D1BitmapBrush1,
    w: f32,
    h: f32,
}

/// v1.0.31: 一条弹幕的固定排版结果。车道分配与文本宽度只跟弹幕列表/字号/舞台宽度有关，
/// 缓存后逐帧只遍历当前可见的若干条，不再每帧对整份列表做 O(N×lanes) 贪心，也不再
/// 每帧重建 DirectWrite 文本布局（267 条弹幕、~10 条同屏时占 UI 合成耗时的大头）。
const DM_LANE_GAP_PX: f32 = 40.0;

/// One scheduled scrolling danmaku after lane assignment.
#[derive(Debug, Clone, Copy, PartialEq)]
struct DmSlot {
    idx: usize,
    t: f64,
    w: f32,
    lane: usize,
    travel: f64,
}

/// P1-3: deterministic lane planner. A lane is eligible only when the previous item's tail plus
/// `DM_LANE_GAP_PX` has fully cleared the right edge (`free[lane] <= t`). When all lanes are busy
/// at `t`, the item is dropped instead of being stacked on the least-busy lane (the old greedy
/// `min(free)` bug forced overlap whenever the 16 lanes were full).
fn layout_danmaku(
    items: &[(u64, String)],
    lanes: usize,
    base: f32,
    sw: f32,
    speed: f32,
) -> Vec<DmSlot> {
    let lanes = lanes.clamp(1, 16);
    let speed = (speed.max(1.0)) as f64;
    let sw = sw as f64;
    let gap = DM_LANE_GAP_PX as f64;
    let mut free = [-1.0e9f64; 16];
    let mut out = Vec::with_capacity(items.len());
    for (idx, (t_ms, text)) in items.iter().enumerate() {
        if text.is_empty() {
            continue;
        }
        let t = *t_ms as f64 / 1000.0;
        let w = est_text_w(text, base) + 2.0;
        let mut lane: Option<usize> = None;
        let mut best_free = f64::INFINITY;
        for (l, f) in free.iter().enumerate().take(lanes) {
            if *f <= t && *f < best_free {
                best_free = *f;
                lane = Some(l);
            }
        }
        let Some(lane) = lane else {
            continue;
        };
        free[lane] = t + (w as f64 + gap) / speed;
        let travel = (sw + w as f64) / speed;
        out.push(DmSlot { idx, t, w, lane, travel });
    }
    out
}

struct DmPlanItem {
    idx: usize,
    t: f64,
    w: f32,
    lane: usize,
    travel: f64,
    layout: Option<dw::IDWriteTextLayout>,
    bmp: Option<d2d::ID2D1Bitmap1>,
}

struct DmPlan {
    // ptr,len,first_t,last_t,content_hash,lanes,base_bits,sw_bits,speed_bits,ui_scale_bits
    sig: (usize, usize, u64, u64, u64, usize, u32, u32, u32, u32),
    max_travel: f64,
    cached_bmps: usize,
    items: Vec<DmPlanItem>,
}

impl DmPlan {
    fn empty() -> Self {
        DmPlan { sig: (0, 0, 0, 0, 0, 0, 0, 0, 0, 0), max_travel: 0.0, cached_bmps: 0, items: Vec::new() }
    }
}

/// 弹幕列表内容指纹：换视频后 `clear()` 往往复用同一块内存且长度/首尾时间可能巧合相同，
/// 仅靠 ptr+len+首尾时间会误命中旧计划，这里把全部时间与文本纳入 FNV-1a 校验（267 条约数微秒）。
fn danmaku_content_hash(items: &[(u64, String)]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for (t, s) in items {
        for b in t.to_le_bytes().iter().chain(core::iter::once(&0xff)).chain(s.as_bytes().iter()).chain(core::iter::once(&0xfe)) {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    h
}

/// 用 DirectWrite 实测从行首到 caret（UTF-16 下标 `u16_pos` 处左边缘）的横向距离。
/// 取前一个码元簇的 trailing hit，兼容字距调整、比例字体、CJK、尾随空格与代理对。
unsafe fn layout_caret_x(l: &dw::IDWriteTextLayout, u16_pos: u32, total_u16: u32) -> f32 {
    if total_u16 == 0 {
        return 0.0;
    }
    let pos = u16_pos.min(total_u16);
    let mut x = 0.0f32;
    let mut y = 0.0f32;
    let mut hm = dw::DWRITE_HIT_TEST_METRICS::default();
    let r = if pos == 0 {
        l.HitTestTextPosition(0, false, &mut x, &mut y, &mut hm)
    } else {
        l.HitTestTextPosition(pos - 1, true, &mut x, &mut y, &mut hm)
    };
    if r.is_ok() && x.is_finite() {
        x.max(0.0)
    } else {
        0.0
    }
}

pub struct Ui {
    ctx: d2d::ID2D1DeviceContext,
    /// v1.0.31: 独立于主合成上下文的离屏上下文，用于把每条弹幕一次性光栅化成小位图，
    /// 逐帧只做 DrawBitmap 平移，省掉同屏十几条文字的阴影+正文两次 DrawTextLayout。
    dm_ctx: d2d::ID2D1DeviceContext,
    dm_shadow: d2d::ID2D1SolidColorBrush,
    dm_white: d2d::ID2D1SolidColorBrush,
    dwrite: dw::IDWriteFactory,
    pub bmp_w: f32,
    pub bmp_h: f32,
    pal: Palette,
    icons: Icons,
    formats: RefCell<HashMap<FmtKey, dw::IDWriteTextFormat>>,
    texts: RefCell<HashMap<(String, u32, i32, u8, u8, bool, u32, u32), dw::IDWriteTextLayout>>,
    trim_texts: RefCell<HashMap<(String, i32, u32, u32, u32), dw::IDWriteTextLayout>>,
    imgs: RefCell<HashMap<String, Option<d2d::ID2D1Bitmap1>>>,
    brushes: RefCell<HashMap<String, Option<CachedAvatar>>>,
    dm_plan: RefCell<DmPlan>,
    overlay_bmp: Option<d2d::ID2D1Bitmap1>,
    overlay_img: Option<d2d::ID2D1Image>,
    // 1.0.33: 静态层（overlay）与动态层（comp）拆分：静态 UI 只在 redraw_cache 时画一次到
    // 独立 D3D 纹理；每帧动态层不再整窗 DrawImage 拷贝静态 UI，而由 D3D 依次叠加两层。
    overlay_tex: Option<ID3D11Texture2D>,
    overlay_srv: Option<ID3D11ShaderResourceView>,
    // Full-window premultiplied-alpha dynamic UI layer rendered offscreen and blended by D3D11.
    comp_tex: Option<ID3D11Texture2D>,
    comp_srv: Option<ID3D11ShaderResourceView>,
    comp_bmp: Option<d2d::ID2D1Bitmap1>,
    last_comp: Option<std::time::Instant>,
    last_hud_tick: u32,
    // 1.0.9: hover fade animation (clickable controls get a soft white wash that fades in/out)
    hov_hit: UiHit,
    hov_t: f32,
    hov_target: f32,
    hov_drawn_t: f32,
    hov_last: Option<std::time::Instant>,
    qr_bmp: RefCell<Option<(String, d2d::ID2D1Bitmap1)>>,
    /// 内嵌 Rustreel 艺术字位图缓存：None=未加载，Some(None)=解码/创建失败，Some(Some)=可用。
    wordmark_bmp: RefCell<Option<Option<d2d::ID2D1Bitmap1>>>,
}

impl Ui {
    pub unsafe fn new(device: &ID3D11Device, _swap: &IDXGISwapChain1) -> Result<Ui, String> {
        let dxgi_dev: IDXGIDevice = device.cast().map_err(|e| format!("cast IDXGIDevice: {}", e))?;
        let d2d_device: d2d::ID2D1Device = d2d::D2D1CreateDevice(&dxgi_dev, None)
            .map_err(|e| format!("D2D1CreateDevice: {}", e))?;
        let ctx: d2d::ID2D1DeviceContext = d2d_device
            .CreateDeviceContext(d2d::D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .map_err(|e| format!("CreateDeviceContext: {}", e))?;
        let dm_ctx: d2d::ID2D1DeviceContext = d2d_device
            .CreateDeviceContext(d2d::D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .map_err(|e| format!("CreateDeviceContext(dm): {}", e))?;
        let dwrite: dw::IDWriteFactory =
            dw::DWriteCreateFactory(dw::DWRITE_FACTORY_TYPE_SHARED).map_err(|e| format!("DWriteCreateFactory: {}", e))?;
        let _ = ctx.SetDpi(96.0, 96.0);
        let _ = ctx.SetTextAntialiasMode(d2d::D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let _ = dm_ctx.SetDpi(96.0, 96.0);
        let _ = dm_ctx.SetTextAntialiasMode(d2d::D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let dm_shadow = solid(&dm_ctx, 0.0, 0.0, 0.0, 0.55);
        let dm_white = solid(&dm_ctx, 1.0, 1.0, 1.0, 0.96);
        let stops = [
            d2dc::D2D1_GRADIENT_STOP { position: 0.0, color: d2dc::D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 } },
            d2dc::D2D1_GRADIENT_STOP { position: 0.45, color: d2dc::D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.18 } },
            d2dc::D2D1_GRADIENT_STOP { position: 1.0, color: d2dc::D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.72 } },
        ];
        let rt: &d2d::ID2D1RenderTarget = &ctx;
        let coll = rt
            .CreateGradientStopCollection(&stops, d2d::D2D1_GAMMA_2_2, d2d::D2D1_EXTEND_MODE_CLAMP)
            .map_err(|e| format!("CreateGradientStopCollection: {}", e))?;
        let gprops = d2d::D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
            startPoint: d2dc::D2D_POINT_2F { x: 0.0, y: 0.0 },
            endPoint: d2dc::D2D_POINT_2F { x: 0.0, y: 160.0 },
        };
        let scrim = rt
            .CreateLinearGradientBrush(&gprops, None, &coll)
            .map_err(|e| format!("CreateLinearGradientBrush: {}", e))?;
        let pal = Palette {
            bg0: solid(&ctx, 0.0863, 0.0941, 0.1373, 1.0),
            pill: solid(&ctx, 0.1725, 0.1804, 0.2196, 1.0),
            panel: solid(&ctx, 0.1451, 0.1490, 0.1961, 1.0),
            input: solid(&ctx, 0.2000, 0.2039, 0.2471, 1.0),
            search_bg: solid(&ctx, 0.2235, 0.2275, 0.2667, 1.0),
            hover: solid(&ctx, 1.0, 1.0, 1.0, 0.08),
            text: solid(&ctx, 0.92, 0.92, 0.93, 1.0),
            sub: solid(&ctx, 0.72, 0.72, 0.75, 1.0),
            weak: solid(&ctx, 0.46, 0.46, 0.50, 1.0),
            hairline: solid(&ctx, 1.0, 1.0, 1.0, 0.06),
            track: solid(&ctx, 1.0, 1.0, 1.0, 0.20),
            red: solid(&ctx, 0.9961, 0.1725, 0.3333, 1.0),
            yellow: solid(&ctx, 0.9804, 0.8078, 0.0824, 1.0),
            black: solid(&ctx, 0.0, 0.0, 0.0, 1.0),
            black_a: solid(&ctx, 0.0, 0.0, 0.0, 0.45),
            shadow: solid(&ctx, 0.0, 0.0, 0.0, 0.82),
            scrim,
        };
        let icons = Icons::new(&ctx);
        Ok(Ui {
            ctx,
            dm_ctx,
            dm_shadow,
            dm_white,
            dwrite,
            bmp_w: 0.0,
            bmp_h: 0.0,
            pal,
            icons,
            formats: RefCell::new(HashMap::new()),
            texts: RefCell::new(HashMap::new()),
            trim_texts: RefCell::new(HashMap::new()),
            imgs: RefCell::new(HashMap::new()),
            brushes: RefCell::new(HashMap::new()),
            dm_plan: RefCell::new(DmPlan::empty()),
            overlay_bmp: None,
            overlay_img: None,
            overlay_tex: None,
            overlay_srv: None,
            comp_tex: None,
            comp_srv: None,
            comp_bmp: None,
            last_comp: None,
            last_hud_tick: 0,
            hov_hit: UiHit::None,
            hov_t: 0.0,
            hov_target: 0.0,
            hov_drawn_t: 0.0,
            hov_last: None,
            qr_bmp: RefCell::new(None),
            wordmark_bmp: RefCell::new(None),
        })
    }

    pub unsafe fn recreate(&mut self, device: &ID3D11Device, swap: &IDXGISwapChain1) -> Result<(), String> {
        self.comp_tex = None;
        self.comp_srv = None;
        self.comp_bmp = None;
        self.overlay_bmp = None;
        self.overlay_img = None;
        self.overlay_tex = None;
        self.overlay_srv = None;
        self.last_comp = None;
        *self.wordmark_bmp.borrow_mut() = None;
        self.ctx.SetTarget(None::<&d2d::ID2D1Image>);
        let bb: ID3D11Texture2D = swap.GetBuffer(0).map_err(|e| format!("GetBuffer(0): {}", e))?;
        let mut desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
        bb.GetDesc(&mut desc);
        self.bmp_w = desc.Width as f32;
        self.bmp_h = desc.Height as f32;
        // Offscreen composition target: BGRA8, premultiplied alpha, usable as D3D11 shader input.
        let tdesc = D3D11_TEXTURE2D_DESC {
            Width: desc.Width,
            Height: desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut t_opt: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&tdesc, None, Some(&mut t_opt))
            .map_err(|e| format!("CreateTexture2D(ui comp): {}", e))?;
        let tex = t_opt.ok_or("CreateTexture2D(ui comp) returned null")?;
        let res: ID3D11Resource = tex.cast().map_err(|e| format!("cast ui comp resource: {}", e))?;
        let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
        device
            .CreateShaderResourceView(&res, None, Some(&mut srv_opt))
            .map_err(|e| format!("CreateShaderResourceView(ui comp): {}", e))?;
        let srv = srv_opt.ok_or("CreateShaderResourceView(ui comp) returned null")?;
        let dxgi_surface: IDXGISurface = tex.cast().map_err(|e| format!("cast IDXGISurface(ui comp): {}", e))?;
        let props = d2d::D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: d2dc::D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: d2dc::D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: d2d::D2D1_BITMAP_OPTIONS_TARGET | d2d::D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let bitmap = self
            .ctx
            .CreateBitmapFromDxgiSurface(&dxgi_surface, Some(&props))
            .map_err(|e| format!("CreateBitmapFromDxgiSurface(ui comp): {}", e))?;
        let _ = self.ctx.SetDpi(96.0, 96.0);
        let _ = self.ctx.SetTextAntialiasMode(d2d::D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        self.comp_tex = Some(tex);
        self.comp_srv = Some(srv);
        self.comp_bmp = Some(bitmap);

        // Static UI layer: identical D3D11 texture backing, target for draw_body() and shader
        // resource for the D3D composite pass. Reused across redraws (no per-redraw allocation).
        let mut o_opt: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&tdesc, None, Some(&mut o_opt))
            .map_err(|e| format!("CreateTexture2D(ui static): {}", e))?;
        let otex = o_opt.ok_or("CreateTexture2D(ui static) returned null")?;
        let ores: ID3D11Resource = otex.cast().map_err(|e| format!("cast ui static resource: {}", e))?;
        let mut osrv_opt: Option<ID3D11ShaderResourceView> = None;
        device
            .CreateShaderResourceView(&ores, None, Some(&mut osrv_opt))
            .map_err(|e| format!("CreateShaderResourceView(ui static): {}", e))?;
        let osrv = osrv_opt.ok_or("CreateShaderResourceView(ui static) returned null")?;
        let osurface: IDXGISurface = otex.cast().map_err(|e| format!("cast IDXGISurface(ui static): {}", e))?;
        let obitmap = self
            .ctx
            .CreateBitmapFromDxgiSurface(&osurface, Some(&props))
            .map_err(|e| format!("CreateBitmapFromDxgiSurface(ui static): {}", e))?;
        let oimg: d2d::ID2D1Image = obitmap.cast().map_err(|e| format!("cast ui static D2D image: {}", e))?;
        self.overlay_tex = Some(otex);
        self.overlay_srv = Some(osrv);
        self.overlay_bmp = Some(obitmap);
        self.overlay_img = Some(oimg);
        Ok(())
    }

    /// D3D11 shader view of the latest composed dynamic UI layer (used by composite_overlay).
    pub fn comp_srv(&self) -> Option<ID3D11ShaderResourceView> {
        self.comp_srv.clone()
    }

    /// D3D11 shader view of the cached static UI layer.
    pub fn overlay_srv(&self) -> Option<ID3D11ShaderResourceView> {
        self.overlay_srv.clone()
    }

    pub fn drop_surface(&mut self) {
        unsafe {
            self.ctx.SetTarget(None::<&d2d::ID2D1Image>);
        }
        self.comp_tex = None;
        self.comp_srv = None;
        self.comp_bmp = None;
        self.last_comp = None;
        self.overlay_bmp = None;
        self.overlay_img = None;
        self.overlay_tex = None;
        self.overlay_srv = None;
    }

    fn fmt(&self, size: f32, weight: i32, ha: u8, va: u8, wrap: bool) -> dw::IDWriteTextFormat {
        let key = FmtKey { size10: (size * 10.0).round() as u16, weight, ha, va, wrap };
        if let Some(f) = self.formats.borrow().get(&key) {
            return f.clone();
        }
        let halign = match ha {
            1 => dw::DWRITE_TEXT_ALIGNMENT_CENTER,
            2 => dw::DWRITE_TEXT_ALIGNMENT_TRAILING,
            _ => dw::DWRITE_TEXT_ALIGNMENT_LEADING,
        };
        let valign = match va {
            1 => dw::DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            2 => dw::DWRITE_PARAGRAPH_ALIGNMENT_FAR,
            _ => dw::DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
        };
        let fmt = unsafe {
            let f = self
                .dwrite
                .CreateTextFormat(
                    w!("Microsoft YaHei UI"),
                    None,
                    dw::DWRITE_FONT_WEIGHT(weight),
                    dw::DWRITE_FONT_STYLE_NORMAL,
                    dw::DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("zh-CN"),
                )
                .expect("CreateTextFormat");
            let wm = if wrap { dw::DWRITE_WORD_WRAPPING_WRAP } else { dw::DWRITE_WORD_WRAPPING_NO_WRAP };
            let _ = f.SetWordWrapping(wm);
            let _ = f.SetTextAlignment(halign);
            let _ = f.SetParagraphAlignment(valign);
            f
        };
        self.formats.borrow_mut().insert(key, fmt.clone());
        fmt
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn cached_layout(
        &self,
        s: &str,
        size: f32,
        weight: i32,
        ha: u8,
        va: u8,
        wrap: bool,
        w: f32,
        h: f32,
    ) -> Option<dw::IDWriteTextLayout> {
        // v1.0.89：字号统一在此乘上当前字体缩放（缓存 key 也使用缩放后字号，不同档位互不串用）
        let size = size * font_scale();
        let fmt = self.fmt(size, weight, ha, va, wrap);
        let qw = (w * 2.0).round() as u32;
        let qh = (h * 2.0).round() as u32;
        let key = (s.to_string(), (size * 100.0).round() as u32, weight, ha, va, wrap, qw, qh);
        let mut cache = self.texts.borrow_mut();
        if let Some(l) = cache.get(&key) {
            return Some(l.clone());
        }
        let wide: Vec<u16> = s.encode_utf16().collect();
        match self.dwrite.CreateTextLayout(&wide, &fmt, w, h) {
            Ok(l) => {
                if cache.len() >= 2048 {
                    if let Some(k) = cache.keys().next().cloned() {
                        cache.remove(&k);
                    }
                }
                cache.insert(key, l.clone());
                Some(l)
            }
            Err(_) => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn text(
        &self,
        s: &str,
        size: f32,
        weight: i32,
        ha: u8,
        va: u8,
        wrap: bool,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        brush: &d2d::ID2D1SolidColorBrush,
    ) {
        if s.is_empty() || w <= 1.0 || h <= 1.0 {
            return;
        }
        let layout = self.cached_layout(s, size, weight, ha, va, wrap, w, h);
        if let Some(l) = layout {
            let origin = d2dc::D2D_POINT_2F { x, y };
            let _ = self.ctx.DrawTextLayout(origin, &l, brush, d2d::D2D1_DRAW_TEXT_OPTIONS_CLIP);
        } else {
            let fmt = self.fmt(size * font_scale(), weight, ha, va, wrap);
            let wide: Vec<u16> = s.encode_utf16().collect();
            let r = d2dc::D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h };
            let _ = self.ctx.DrawText(
                &wide,
                &fmt,
                &r,
                brush,
                d2d::D2D1_DRAW_TEXT_OPTIONS_CLIP,
                dw::DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn text_shadow(
        &self,
        s: &str,
        size: f32,
        weight: i32,
        ha: u8,
        va: u8,
        wrap: bool,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        brush: &d2d::ID2D1SolidColorBrush,
    ) {
        self.text(s, size, weight, ha, va, wrap, x + 0.8, y + 1.6, w, h, &self.pal.black_a);
        self.text(s, size, weight, ha, va, wrap, x, y, w, h, brush);
    }

    /// v1.0.92：亮色画面上更清晰的双层投影（左下角作者/详情/声明专用）。
    #[allow(clippy::too_many_arguments)]
    unsafe fn text_shadow_strong(
        &self,
        s: &str,
        size: f32,
        weight: i32,
        ha: u8,
        va: u8,
        wrap: bool,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        brush: &d2d::ID2D1SolidColorBrush,
    ) {
        self.text(s, size, weight, ha, va, wrap, x + 1.2, y + 1.8, w, h, &self.pal.shadow);
        self.text(s, size, weight, ha, va, wrap, x - 1.1, y + 0.5, w, h, &self.pal.shadow);
        self.text(s, size, weight, ha, va, wrap, x - 0.4, y - 1.2, w, h, &self.pal.shadow);
        self.text(s, size, weight, ha, va, wrap, x + 1.5, y - 0.3, w, h, &self.pal.shadow);
        self.text(s, size, weight, ha, va, wrap, x, y, w, h, brush);
    }

    /// v1.0.76：评论/回复正文单行绘制。行内没有 `@提及` 时直接走原来的一次 `text()`（零额外开销）；
    /// 含 `@昵称` 时按片段顺序绘制，提及片段用与「大家都在搜」关键词同款的金色（1.0,0.78,0.29）+ 中等字重，
    /// 和普通评论文字（`brush` / 400）明显区分。
    #[allow(clippy::too_many_arguments)]
    unsafe fn comment_rich_line(
        &self,
        chars: &[char],
        ls: usize,
        le: usize,
        size: f32,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        brush: &d2d::ID2D1SolidColorBrush,
    ) {
        if le <= ls {
            return;
        }
        let spans = comment_mention_spans(chars, ls, le);
        if !spans.iter().any(|s| s.2) {
            let line: String = chars[ls..le].iter().collect();
            let line = line.trim_end_matches('\r');
            if !line.is_empty() {
                self.text(line, size, 400, 0, 0, false, x, y, w, h, brush);
            }
            return;
        }
        let kw_col = solid(&self.ctx, 1.0, 0.78, 0.29, 1.0);
        let mut pen = x;
        for &(a, b, is_m) in &spans {
            let txt: String = chars[a..b].iter().collect();
            let txt = txt.trim_end_matches('\r');
            if txt.is_empty() {
                continue;
            }
            let (weight, col): (i32, &d2d::ID2D1SolidColorBrush) = if is_m { (500, &kw_col) } else { (400, brush) };
            let adv = self.measure_text_w(&txt, size, weight);
            // 绘制盒比实测宽度多留 4px，避免 D2D1_DRAW_TEXT_OPTIONS_CLIP 裁到最后一个字形边缘
            let box_w = (adv + 4.0).max(1.0);
            self.text(&txt, size, weight, 0, 0, false, pen, y, box_w, h, col);
            pen += adv;
        }
    }

    pub(crate) fn comp_tex(&self) -> Option<ID3D11Texture2D> {
        self.comp_tex.clone()
    }

    pub(crate) fn comp_bmp(&self) -> Option<d2d::ID2D1Bitmap1> {
        self.comp_bmp.clone()
    }

    /// v1.0.76：用与实际绘制同参数（字体/字号/字重/不换行）的 DWrite 布局测量单行文本真实宽度，
    /// 让 `@提及` 分段绘制时后续片段与整行绘制时落在完全相同的 x 坐标上（不依赖估算字宽）。
    /// 布局宽度给足 4096 避免溢出被夹断；布局对象统一走 `cached_layout` 缓存，稳态下不产生重建。
    unsafe fn measure_text_w(&self, s: &str, size: f32, weight: i32) -> f32 {
        if let Some(l) = self.cached_layout(s, size, weight, 0, 0, false, 4096.0, 4096.0) {
            let mut m = dw::DWRITE_TEXT_METRICS::default();
            if l.GetMetrics(&mut m).is_ok() && m.widthIncludingTrailingWhitespace > 0.0 {
                return m.widthIncludingTrailingWhitespace;
            }
        }
        comment_measure_w(s, size)
    }

    /// 自绘输入框统一入口：caret 的 x 坐标由 DirectWrite `HitTestTextPosition` 实测当前文本宽度得到，
    /// 不使用字符数×固定字宽估算，也不拼接 `"|"` 字符；支持 IME 组字内联下划线与组字光标、长文本水平滚动。
    /// 坐标与字号参数语义与 `self.text` 完全一致（size 未乘 font_scale，ctx 已带 ui_scale 变换），
    /// 因此逻辑坐标下的 caret 与文本在任意 DPI/ui_scale/font_scale 下同步缩放。
    #[allow(clippy::too_many_arguments)]
    pub(crate) unsafe fn draw_input_field(
        &self,
        field: InputFieldId,
        text: &str,
        size: f32,
        x: f32,
        y: f32,
        view_w: f32,
        h: f32,
        focused: bool,
        ime: Option<(&str, u32)>,
        caret_on: bool,
    ) -> InputCaretGeom {
        if !focused {
            if !text.is_empty() {
                self.text(text, size, 400, 0, 1, false, x, y, view_w.max(1.0), h, &self.pal.text);
            }
            return InputCaretGeom::default();
        }
        let (comp, comp_cursor) = ime.unwrap_or(("", 0));
        let display = if comp.is_empty() {
            text.to_string()
        } else {
            let mut s = String::with_capacity(text.len() + comp.len());
            s.push_str(text);
            s.push_str(comp);
            s
        };
        let text_u16 = text.encode_utf16().count() as u32;
        let comp_u16 = comp.encode_utf16().count() as u32;
        let total_u16 = text_u16 + comp_u16;
        let caret_u16 = if comp_u16 == 0 {
            text_u16
        } else {
            text_u16 + snap_utf16_pos(comp, comp_cursor).min(comp_u16)
        };
        // maxWidth 给足避免换行/截断；垂直参数 va=1 与高度 h 与 self.text 相同，保证文字绘制位置一致。
        let layout = self.cached_layout(&display, size, 400, 0, 1, false, 32768.0, h.max(1.0));
        let caret_rel = layout
            .as_ref()
            .map(|l| layout_caret_x(l, caret_u16, total_u16))
            .unwrap_or(0.0);
        let view_w = view_w.max(8.0);
        let inner_w = (view_w - 3.0).max(4.0);
        let scroll_x = input_scroll_x(caret_rel, inner_w);
        let bar_h = (size * font_scale() * 1.15).clamp(8.0, (h - 4.0).max(8.0));
        let bar_top = y + ((h - bar_h) * 0.5).max(0.0);

        let clip = d2dc::D2D_RECT_F { left: x, top: y, right: x + view_w, bottom: y + h.max(1.0) };
        self.ctx.PushAxisAlignedClip(&clip, d2d::D2D1_ANTIALIAS_MODE_ALIASED);
        if let Some(l) = layout.as_ref() {
            if !display.is_empty() {
                let _ = self.ctx.DrawTextLayout(
                    d2dc::D2D_POINT_2F { x: x - scroll_x, y },
                    l,
                    &self.pal.text,
                    d2d::D2D1_DRAW_TEXT_OPTIONS_NONE,
                );
            }
            if comp_u16 > 0 {
                let cs_rel = layout_caret_x(l, text_u16, total_u16);
                let ce_rel = layout_caret_x(l, text_u16 + comp_u16, total_u16);
                let ux0 = (x + cs_rel - scroll_x).max(x);
                let ux1 = (x + ce_rel - scroll_x).min(x + view_w);
                if ux1 > ux0 + 0.5 {
                    let uy = (bar_top + bar_h - 1.0).clamp(y, (y + h - 1.0).max(y));
                    self.fill_r(ux0, uy, ux1 - ux0, 1.0, &self.pal.text);
                }
            }
        }
        self.ctx.PopAxisAlignedClip();

        let caret_x = (x + caret_rel - scroll_x).clamp(x, x + inner_w);
        if caret_on {
            self.fill_r(caret_x, bar_top, 1.5, bar_h, &self.pal.text);
        }
        CARET_ANCHOR.with(|c| {
            c.set(Some(CaretAnchor { field, x: caret_x, bottom: bar_top + bar_h, top: bar_top, width: view_w }))
        });
        InputCaretGeom { caret_x, bar_top, bar_h, scroll_x, caret_rel, caret_u16, inner_w, box_x: x }
    }

    unsafe fn fill_r(&self, x: f32, y: f32, w: f32, h: f32, b: &d2d::ID2D1SolidColorBrush) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let r = d2dc::D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h };
        let _ = self.ctx.FillRectangle(&r, b);
    }

    /// 底部平滑渐变压暗：复用主舞台的三停靠线性渐变（0 → 0.18 → 0.72），
    /// 单次填充即可得到连续过渡，避免多层半透明矩形叠色留下阶梯硬边（波浪形蒙版）。
    unsafe fn fill_bottom_scrim(&self, x: f32, w: f32, top: f32, bottom: f32) {
        if w <= 0.0 || bottom <= top + 1.0 {
            return;
        }
        self.pal.scrim.SetStartPoint(d2dc::D2D_POINT_2F { x, y: top });
        self.pal.scrim.SetEndPoint(d2dc::D2D_POINT_2F { x, y: bottom });
        let r = d2dc::D2D_RECT_F { left: x, top, right: x + w, bottom };
        let _ = self.ctx.FillRectangle(&r, &self.pal.scrim);
    }

    unsafe fn fill_rr(&self, x: f32, y: f32, w: f32, h: f32, rad: f32, b: &d2d::ID2D1SolidColorBrush) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let rr = d2d::D2D1_ROUNDED_RECT {
            rect: d2dc::D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h },
            radiusX: rad.min(w * 0.5).min(h * 0.5),
            radiusY: rad.min(w * 0.5).min(h * 0.5),
        };
        let _ = self.ctx.FillRoundedRectangle(&rr, b);
    }

    unsafe fn fill_circle(&self, cx: f32, cy: f32, r: f32, b: &d2d::ID2D1SolidColorBrush) {
        if r <= 0.0 {
            return;
        }
        let el = d2d::D2D1_ELLIPSE { point: d2dc::D2D_POINT_2F { x: cx, y: cy }, radiusX: r, radiusY: r };
        let _ = self.ctx.FillEllipse(&el, b);
    }

    unsafe fn stroke_circle(&self, cx: f32, cy: f32, r: f32, sw: f32, b: &d2d::ID2D1SolidColorBrush) {
        let el = d2d::D2D1_ELLIPSE { point: d2dc::D2D_POINT_2F { x: cx, y: cy }, radiusX: r, radiusY: r };
        let _ = self.ctx.DrawEllipse(&el, b, sw, Some(&self.icons.stroke));
    }

    /// Draw a 24x24 icon geometry at (x,y) with box size `size`.
    unsafe fn icon(
        &self,
        geom: &d2d::ID2D1PathGeometry,
        x: f32,
        y: f32,
        size: f32,
        brush: &d2d::ID2D1SolidColorBrush,
        stroke_w: f32,
    ) {
        let sc = size / 24.0;
        let s = ui_scale();
        let m = Matrix3x2 { M11: sc * s, M12: 0.0, M21: 0.0, M22: sc * s, M31: x * s, M32: y * s };
        let _ = self.ctx.SetTransform(&m);
        let _ = self.ctx.DrawGeometry(geom, brush, stroke_w / sc, Some(&self.icons.stroke));
        let base = Matrix3x2 { M11: s, M12: 0.0, M21: 0.0, M22: s, M31: 0.0, M32: 0.0 };
        let _ = self.ctx.SetTransform(&base);
    }

    unsafe fn icon_fill(&self, geom: &d2d::ID2D1PathGeometry, x: f32, y: f32, size: f32, brush: &d2d::ID2D1SolidColorBrush) {
        let sc = size / 24.0;
        let s = ui_scale();
        let m = Matrix3x2 { M11: sc * s, M12: 0.0, M21: 0.0, M22: sc * s, M31: x * s, M32: y * s };
        let _ = self.ctx.SetTransform(&m);
        let _ = self.ctx.FillGeometry(geom, brush, None::<&d2d::ID2D1Brush>);
        let base = Matrix3x2 { M11: s, M12: 0.0, M21: 0.0, M22: s, M31: 0.0, M32: 0.0 };
        let _ = self.ctx.SetTransform(&base);
    }

    /// 顶栏品牌：Rustreel 透明底艺术字（定版等比，替代原「音符图标 + 抖音」）。
    unsafe fn draw_topbar_brand(&self) {
        const WM_W: f32 = 126.0;
        self.draw_wordmark(18.0 + WM_W * 0.5, TOP_H * 0.5, WM_W, 1.0);
    }

    unsafe fn spinner(&self, cx: f32, cy: f32, age: f32) {
        // 8 dots ring, thin, white
        let phase = (age * 1.6) % 1.0;
        for i in 0..8 {
            let a = i as f32 / 8.0 * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
            let k = (i as f32 / 8.0 - phase).rem_euclid(1.0);
            let alpha = 0.16 + 0.84 * k * k;
            let c = d2dc::D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: alpha };
            if let Ok(b) = self.ctx.CreateSolidColorBrush(&c, None) {
                let x = cx + a.cos() * 9.0;
                let y = cy + a.sin() * 9.0;
                self.fill_circle(x, y, 1.5, &b);
            }
        }
    }

    pub unsafe fn draw(&mut self, model: &UiModel, cw: f32, ch: f32, redraw_cache: bool) {
        set_immersive_layout(model.immersive);
        set_live_chrome(model.live_room.open, model.live_room.panel_open, model.live_room.followed);
        set_live_chrome_full(model.fullscreen && !model.mini);
        if self.comp_bmp.is_none() || self.comp_srv.is_none() {
            return;
        }
        let pw = self.bmp_w.round() as u32;
        let ph = self.bmp_h.round() as u32;
        if pw == 0 || ph == 0 {
            return;
        }
        let base_s = ui_scale();
        // ---- 1.0.9 hover: hand/arrow cursor + fade state (advanced once per draw call)
        let hov_now = std::time::Instant::now();
        let hov_dt = self.hov_last.map(|t| hov_now.duration_since(t).as_secs_f32()).unwrap_or(0.016).clamp(0.0, 0.1);
        self.hov_last = Some(hov_now);
        match model.mouse {
            Some((mx, my)) => {
                let hit = self.hit_under(model, cw, ch, mx, my);
                let clickable = self.hit_clickable(hit, model, cw, ch, mx, my);
                let edge_hover = model.comments_open
                    && comment_t() >= 0.85
                    && comment_resize_hit(cw, ch, model.fullscreen, mx, my);
                let live_edge_hover = model.live_room.open
                    && model.live_room.panel_open
                    && live_panel_resize_hit(cw, ch, mx, my);
                let resize_cursor = edge_hover || model.comment_resizing || live_edge_hover || model.live_panel_resizing;
                crate::render::set_hand_cursor(clickable && !resize_cursor);
                crate::render::set_resize_cursor(resize_cursor);
                if self.hov_hit != hit {
                    // new hovered element: restart the fade-in from zero
                    self.hov_hit = hit;
                    self.hov_t = 0.0;
                }
                let target = if clickable && Self::hover_painted(self.hov_hit) { 1.0 } else { 0.0 };
                self.hov_target = target;
                if self.hov_t < target {
                    self.hov_t = (self.hov_t + hov_dt / 0.11).min(target);
                } else if self.hov_t > target {
                    self.hov_t = (self.hov_t - hov_dt / 0.10).max(target);
                }
            }
            None => {
                self.hov_t = 0.0;
                self.hov_target = 0.0;
                self.hov_hit = UiHit::None;
                crate::render::set_hand_cursor(false);
                crate::render::set_resize_cursor(model.comment_resizing || model.live_panel_resizing);
            }
        }
        if redraw_cache || self.overlay_bmp.is_none() {
            let _pt = std::time::Instant::now();
            // 1.0.33: overlay 纹理在 recreate() 里一次性创建，重绘仅复用同一目标，不再每轮 CreateBitmap。
            if let Some(oimg) = &self.overlay_img {
                self.ctx.SetTarget(oimg);
                self.ctx.BeginDraw();
                let _ = self.ctx.Clear(Some(&d2dc::D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
                let _ = self.ctx.SetTransform(&Matrix3x2 { M11: base_s, M12: 0.0, M21: 0.0, M22: base_s, M31: 0.0, M32: 0.0 });
                let _ = self.ctx.SetTextAntialiasMode(d2d::D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                self.draw_body(model, cw, ch, true);
                let _ = self.ctx.EndDraw(None, None);
            }
            UI_PROF_STATIC_CALLS.fetch_add(1, Ordering::Relaxed);
            UI_PROF_STATIC_NS.fetch_add(_pt.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        // Re-compose the full-window premultiplied UI layer only when needed. Panels, menus,
        // hovers and animations re-compose at frame rate; plain playback (windowed mode keeps
        // the control bar shown) recomposes at ~15 Hz, enough for the thin progress bar and the
        // once-per-second time label. The D3D11 composite itself runs every frame and is cheap.
        let fast = redraw_cache
            || model.controls_alpha < 0.995
            || model.switch_loading
            || model.comments_open
            || model.side_panel != PANEL_NONE
            || model.login_modal
            || model.help_open
            // 1.0.21：设置面板（含其下拉框）必须走快速重绘，否则缓存不重建、
            // 面板不显示（本项目实测：settings_open=true 但界面无变化）
            || model.settings_open
            || model.settings_dropdown != 0
            || model.ctx_menu.is_some()
            || model.share_open
            || model.mine_open
            || model.account_menu
            || model.pick_active
            || model.browse_page != BROWSE_NONE
            || model.follow_page.open
            || model.search_drawer_open
            || model.browse_detail
            || model.browse_loading
            || model.quality_menu_open
            || model.search_focus
            || model.comment_input_focus
            || model.toast.is_some()
            || model.flash.is_some()
            || model.panel_loading
            || model.mine_loading
            || model.mine_loading_more
            || model.comments_loading_more
            || model.settings_open
            || model.dm_menu_open
            || (self.hov_t - self.hov_drawn_t).abs() > 0.0005
            || (model.danmaku_on
                && !model.clear_screen
                && model.has_video
                && !model.paused
                && !model.ended
                && !model.danmaku_items.is_empty()
                && !model.login_modal
                && !model.share_open
                && model.ctx_menu.is_none())
            || (model.perf_hud_on && model.perf_hud.tick != self.last_hud_tick);
        if model.perf_hud_on {
            self.last_hud_tick = model.perf_hud.tick;
        }
        let due = if fast {
            true
        } else {
            match self.last_comp {
                None => true,
                Some(t) => t.elapsed().as_millis() >= 66,
            }
        };
        if !due {
            return;
        }
        self.last_comp = Some(std::time::Instant::now());
        let _pt_dyn = std::time::Instant::now();
        if let Some(comp) = &self.comp_bmp {
            self.ctx.SetTarget(comp);
            self.ctx.BeginDraw();
            let _ = self.ctx.Clear(Some(&d2dc::D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
            let _ = self.ctx.SetTransform(&Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 });
            let _ = self.ctx.SetTextAntialiasMode(d2d::D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let _ = self.ctx.SetTransform(&Matrix3x2 { M11: base_s, M12: 0.0, M21: 0.0, M22: base_s, M31: 0.0, M32: 0.0 });
            let full = model.fullscreen;
            let comments_open = model.comments_open;
            self.draw_dynamic(model, cw, ch, full, comments_open);
            let _ = self.ctx.EndDraw(None, None);
        }
        self.hov_drawn_t = self.hov_t;
        UI_PROF_DYN_NS.fetch_add(_pt_dyn.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let n = UI_PROF_DRAW_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
        if n % 150 == 0 && std::env::var_os("DOUYIN_PROF").is_some() {
            let sc = UI_PROF_STATIC_CALLS.swap(0, Ordering::Relaxed);
            let sn = UI_PROF_STATIC_NS.swap(0, Ordering::Relaxed) as f64 / 1e6;
            let comp = UI_PROF_DYN_NS.swap(0, Ordering::Relaxed) as f64 / 1e6;
            let _ = UI_PROF_IMG_NS.swap(0, Ordering::Relaxed);
            crate::logln!(
                "[uiprof] composed=150 static_calls={} static_ms={:.1} (avg {:.2}) comp_ms_total={:.1} ({:.2}/compose)",
                sc, sn, if sc > 0 { sn / sc as f64 } else { 0.0 }, comp, comp / 150.0
            );
        }
    }
    unsafe fn draw_dynamic(&self, model: &UiModel, cw: f32, ch: f32, full: bool, comments_open: bool) {
        if model.splash {
            // 启动页是纯静态画面：动态层（进度条/控制条/弹幕等）全部不画。
            return;
        }
        if !model.follow_page.open && !model.mine_open && !model.live_room.open && (model.browse_page == BROWSE_NONE || model.browse_detail) {
            self.draw_danmaku(model, cw, ch, full, comments_open);
        }
        // D17+：图文作品左右翻页圆钮（固定在动态层，不随卡片滑动）。
        if model.image_post.is_some() && !model.follow_page.open {
            self.draw_image_arrows(model, cw, ch, full, comments_open);
        }
        // ---- progress bar + preview bubble (animated with controls)
        // 直播间全宽沉浸页不再画标准进度条/时间（layout 由 draw_live_room 自绘）。
        if !model.follow_page.open && !model.live_room.open && model.show_controls && model.controls_alpha > 0.005 && model.image_post.is_none() {
            let mut pushed_layer = false;
            if model.controls_alpha < 0.995 {
                let params = d2d::D2D1_LAYER_PARAMETERS1 {
                    contentBounds: d2dc::D2D_RECT_F { left: 0.0, top: 0.0, right: cw, bottom: ch },
                    geometricMask: std::mem::ManuallyDrop::new(None),
                    maskAntialiasMode: d2d::D2D1_ANTIALIAS_MODE_ALIASED,
                    maskTransform: Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 },
                    opacity: model.controls_alpha.clamp(0.0, 1.0),
                    opacityBrush: std::mem::ManuallyDrop::new(None),
                    layerOptions: d2d::D2D1_LAYER_OPTIONS1_NONE,
                };
                let _ = self.ctx.PushLayer(&params, None::<&d2d::ID2D1Layer>);
                pushed_layer = true;
            }
            let (x0, x1, cy) = progress_geometry(cw, ch, full, comments_open);
            let mouse_on_bar = model.mouse.map(|(mx, my)| mx >= x0 && mx <= x1 && my >= cy - 10.0 && my <= cy + 2.0).unwrap_or(false);
            let active = model.dragging_progress || mouse_on_bar;
            let bh = if active { 4.5 } else { 3.0 };
            let frac = if model.dur_s > 0.0 { (model.pos_s / model.dur_s).clamp(0.0, 1.0) as f32 } else { 0.0 };
            self.fill_rr(x0, cy - bh, x1 - x0, bh, bh * 0.5, &self.pal.track);
            if frac > 0.0 {
                self.fill_rr(x0, cy - bh, ((x1 - x0) * frac).max(bh), bh, bh * 0.5, &self.pal.red);
            }
            if active {
                let kx = x0 + (x1 - x0) * frac;
                self.fill_circle(kx, cy - 1.0, 5.5, &self.pal.text);
            }
            if let Some(ps) = model.preview_s {
                let kx = if model.dur_s > 0.0 {
                    x0 + (x1 - x0) * (ps / model.dur_s).clamp(0.0, 1.0) as f32
                } else {
                    x0
                };
                let bx = (kx - 22.0).clamp(x0, (x1 - 44.0).max(x0));
                let by = cy - bh - 30.0;
                self.fill_rr(bx, by, 44.0, 22.0, 5.0, &self.pal.input);
                let ts = fmt_time(ps);
                self.text(&ts, 12.0, 400, 1, 1, false, bx, by, 44.0, 22.0, &self.pal.text);
            } else if mouse_on_bar && model.dur_s > 0.0 {
                // Official client previews the target time while the pointer is merely over the
                // progress bar, before any drag starts.
                if let Some((mx, _)) = model.mouse {
                    let f = ((mx - x0) / (x1 - x0).max(1.0)).clamp(0.0, 1.0);
                    let hs = f as f64 * model.dur_s;
                    let bx = (mx - 22.0).clamp(x0, (x1 - 44.0).max(x0));
                    let by = cy - bh - 30.0;
                    self.fill_rr(bx, by, 44.0, 22.0, 5.0, &self.pal.input);
                    let ts = fmt_time(hs);
                    self.text(&ts, 12.0, 400, 1, 1, false, bx, by, 44.0, 22.0, &self.pal.text);
                }
            }
            if pushed_layer {
                let _ = self.ctx.PopLayer();
            }
        }
        // ---- control bar time text
        if !model.follow_page.open && !model.live_room.open && model.show_controls && model.controls_alpha > 0.005 && model.image_post.is_none() {
            let mut pushed_layer = false;
            if model.controls_alpha < 0.995 {
                let params = d2d::D2D1_LAYER_PARAMETERS1 {
                    contentBounds: d2dc::D2D_RECT_F { left: 0.0, top: 0.0, right: cw, bottom: ch },
                    geometricMask: std::mem::ManuallyDrop::new(None),
                    maskAntialiasMode: d2d::D2D1_ANTIALIAS_MODE_ALIASED,
                    maskTransform: Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 },
                    opacity: model.controls_alpha.clamp(0.0, 1.0),
                    opacityBrush: std::mem::ManuallyDrop::new(None),
                    layerOptions: d2d::D2D1_LAYER_OPTIONS1_NONE,
                };
                let _ = self.ctx.PushLayer(&params, None::<&d2d::ID2D1Layer>);
                pushed_layer = true;
            }
            let l = controls_layout(cw, ch, full, comments_open, model.quality, model.speed);
            let ts = format!("{} / {}", fmt_time_pad(model.pos_s), fmt_time_pad(model.dur_s));
            self.text(&ts, 13.0, 500, 0, 1, false, l.time_x, l.bar_y, 132.0, CTRL_H, &self.pal.text);
            if pushed_layer {
                let _ = self.ctx.PopLayer();
            }
        }
        self.draw_pick_tabs(model, cw, ch, comments_open);
        self.draw_search_sort_tabs(model, cw, ch, comments_open);
        if !model.follow_page.open && model.mini && model.show_controls && model.controls_alpha > 0.005 {
            // Compact mini-player bar: covers the full control strip with play/pause, time,
            // thin progress line and an exit hint.
            let (x0, x1, cy) = progress_geometry(cw, ch, true, false);
            let bar_bg = solid(&self.ctx, 8.0 / 255.0, 8.0 / 255.0, 10.0 / 255.0, 1.0);
            self.fill_r(0.0, (cy - 4.0).max(0.0), cw, (ch - cy + 4.0).max(1.0), &bar_bg);
            let frac = if model.dur_s > 0.0 { (model.pos_s / model.dur_s).clamp(0.0, 1.0) as f32 } else { 0.0 };
            let px0 = x0 + 10.0;
            let px1 = x1 - 10.0;
            self.fill_r(px0, cy + 4.0, (px1 - px0).max(1.0), 2.5, &self.pal.track);
            self.fill_r(px0, cy + 4.0, (px1 - px0).max(1.0) * frac, 2.5, &self.pal.red);
            let iy = cy + 16.0;
            if model.paused {
                self.icon(&self.icons.play, 12.0, iy, 20.0, &self.pal.text, 1.7);
            } else {
                self.fill_r(13.0, iy + 3.0, 3.5, 14.0, &self.pal.text);
                self.fill_r(20.0, iy + 3.0, 3.5, 14.0, &self.pal.text);
            }
            let ts = format!("{} / {}", fmt_time_pad(model.pos_s), fmt_time_pad(model.dur_s));
            self.text(&ts, 11.5, 500, 0, 1, false, 42.0, cy + 13.0, 150.0, 26.0, &self.pal.text);
            self.text("U 还原", 11.0, 500, 2, 1, false, x1 - 58.0, cy + 13.0, 50.0, 26.0, &self.pal.text);
        }
        // 直播间全宽沉浸页接管正文（含关注页进入时 follow_page.open 仍为 true 的情形），关注页浮层不得叠画。
        if model.follow_page.open && !full && !model.live_room.open {
            self.draw_follow_overlay(model, cw, ch);
        }
        if model.mine_open && !full {
            self.draw_mine_page(model, cw, ch);
        }
        if model.browse_page != BROWSE_NONE && !full {
            self.draw_browse_page(model, cw, ch);
        }
        self.draw_search_drawer(model, cw, ch, full);
        if model.browse_detail && !full && !model.immersive {
            self.draw_browse_detail_back(model, cw, ch);
        }
        self.draw_side_panel(model, cw, ch);
        self.draw_login_overlay(model, cw, ch);
        if model.perf_hud_on && !model.login_modal && !model.share_open && model.ctx_menu.is_none() {
            self.draw_perf_hud(model, cw, ch);
        }
        self.draw_hover_overlay(model, cw, ch, full, comments_open);
        self.draw_follow_live_popover(model, cw, ch, full);
        if model.settings_open && !model.login_modal && !model.help_open && !full {
            self.draw_settings_menu(model, cw, ch);
            // 设置中心内的操作提示（清理/复制/打开目录等）需要浮在模态遮罩之上，否则会被弹窗盖住。
            if let Some(t) = model.toast {
                let tw = est_text_w(t, 14.0) + 36.0;
                let tx = (cw - tw) * 0.5;
                let ty = (ch - 120.0).max(20.0);
                self.fill_rr(tx - 1.0, ty - 1.0, tw + 2.0, 38.0, 11.0, &solid(&self.ctx, 0.30, 0.32, 0.40, 0.9));
                self.fill_rr(tx, ty, tw, 36.0, 10.0, &self.pal.input);
                self.text(t, 14.0, 500, 1, 1, false, tx, ty, tw, 36.0, &self.pal.text);
            }
        }
        if model.dm_menu_open && !model.login_modal && !model.help_open && !model.settings_open {
            self.draw_dm_menu(model, cw, ch, full, comments_open);
        }
        if model.help_open && !model.login_modal {
            self.draw_help_overlay(model, cw, ch);
        }
        if let Some(pos) = model.ctx_menu {
            self.draw_context_menu(model, cw, ch, pos);
        }
        if let Some(pos) = model.comment_sel_menu {
            self.draw_comment_sel_menu(model, cw, ch, pos);
        }
        if model.share_open {
            self.draw_share_panel(model, cw, ch);
        }
        if model.report_open && !model.login_modal {
            self.draw_report_modal(model, cw, ch);
        }
        self.draw_search_overlay(model, cw, ch);
        // 1.0.65：全屏顶部热区显示居中圆形 × 按钮，平时隐藏；点击退出全屏。
        if full
            && fullscreen_exit_top_hover(model.mouse)
            && !model.login_modal
            && !model.help_open
            && !model.report_open
            && !model.share_open
            && !model.live_room.share_open
            && model.ctx_menu.is_none()
            && model.comment_sel_menu.is_none()
        {
            self.draw_fullscreen_exit_button(model, cw);
        }
    }

    /// 评论面板左缘左右拉伸手柄。
    unsafe fn draw_comment_resize_handle(&self, model: &UiModel, cw: f32, ch: f32, full: bool) {
        let (px, py, _pw, ph) = comment_panel_rect(cw, ch, full);
        if px < -2.0 || px > cw + 2.0 {
            return;
        }
        let hit = comment_resize_hit_rect(cw, ch, full);
        let hot = model
            .mouse
            .map(|(mx, my)| mx >= hit.0 && mx <= hit.0 + hit.2 && my >= hit.1 && my <= hit.1 + hit.3)
            .unwrap_or(false);
        let active = model.comment_resizing;
        if active || hot {
            let a = if active { 0.42 } else { 0.26 };
            self.fill_r(px - 1.0, py, 2.0, ph, &solid(&self.ctx, 1.0, 1.0, 1.0, a));
            self.fill_r(px - 1.0, py, 1.0, ph, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.30));
        }
        let cy = py + ph * 0.5;
        let (gw, gh, alpha) = if active {
            (4.0, 64.0, 0.90)
        } else if hot {
            (4.0, 56.0, 0.74)
        } else {
            (3.0, 40.0, 0.32)
        };
        // 轻柔投影 + 白色胶囊握把，保证在深色面板与亮/暗视频画面上都能看清。
        self.fill_rr(
            px - gw * 0.5 - 1.0,
            cy - gh * 0.5 - 1.0,
            gw + 2.0,
            gh + 2.0,
            (gw + 2.0) * 0.5,
            &solid(&self.ctx, 0.0, 0.0, 0.0, if active || hot { 0.34 } else { 0.18 }),
        );
        self.fill_rr(
            px - gw * 0.5,
            cy - gh * 0.5,
            gw,
            gh,
            gw * 0.5,
            &solid(&self.ctx, 1.0, 1.0, 1.0, alpha),
        );
        if active || hot {
            // 握把中央的微小指示点，强调「此处可左右拖动」。
            let dot_a = if active { 0.55 } else { 0.40 };
            let dot = solid(&self.ctx, 0.08, 0.08, 0.10, dot_a);
            for i in -1..=1 {
                let dy = i as f32 * 7.0;
                self.fill_circle(px, cy + dy, 0.9, &dot);
            }
        }
        if active {
            // 拖拽时显示当前生效宽度，方便确认已到达限位。
            let label = format!("{:.0} px", _pw);
            self.fill_rr(px - 78.0, cy - 13.0, 64.0, 26.0, 8.0, &solid(&self.ctx, 0.04, 0.05, 0.07, 0.90));
            self.fill_r(px - 78.0, cy - 13.0, 64.0, 1.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.10));
            self.text(&label, 12.0, 500, 1, 1, false, px - 78.0, cy - 13.0, 64.0, 26.0, &self.pal.text);
        }
    }

    /// 直播间评论侧栏左缘拉伸手柄：与评论面板同款白色胶囊握把，悬停/拖拽高亮并提示当前宽度。
    unsafe fn draw_live_resize_handle(&self, model: &UiModel, cw: f32, ch: f32, px: f32, pw: f32, ph: f32) {
        if px < -2.0 || px > cw + 2.0 {
            return;
        }
        let k = live_k(cw);
        let hot = model
            .mouse
            .map(|(mx, my)| live_panel_resize_hit(cw, ch, mx, my))
            .unwrap_or(false);
        let active = model.live_panel_resizing;
        if active || hot {
            let a = if active { 0.42 } else { 0.26 };
            self.fill_r(px - 1.0, 0.0, 2.0, ph, &solid(&self.ctx, 1.0, 1.0, 1.0, a));
            self.fill_r(px - 1.0, 0.0, 1.0, ph, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.30));
        }
        let cy = ph * 0.5;
        let (gw, gh, alpha) = if active {
            (4.4 * k, 66.0 * k, 0.90)
        } else if hot {
            (4.4 * k, 56.0 * k, 0.74)
        } else {
            (3.4 * k, 40.0 * k, 0.32)
        };
        self.fill_rr(
            px - gw * 0.5 - 1.0,
            cy - gh * 0.5 - 1.0,
            gw + 2.0,
            gh + 2.0,
            (gw + 2.0) * 0.5,
            &solid(&self.ctx, 0.0, 0.0, 0.0, if active || hot { 0.34 } else { 0.18 }),
        );
        self.fill_rr(
            px - gw * 0.5,
            cy - gh * 0.5,
            gw,
            gh,
            gw * 0.5,
            &solid(&self.ctx, 1.0, 1.0, 1.0, alpha),
        );
        if active || hot {
            let dot_a = if active { 0.55 } else { 0.40 };
            let dot = solid(&self.ctx, 0.08, 0.08, 0.10, dot_a);
            for i in -1..=1 {
                let dy = i as f32 * 7.0 * k;
                self.fill_circle(px, cy + dy, 0.9 * k, &dot);
            }
        }
        if active {
            let label = format!("{:.0} px", pw);
            let (bw, bh) = (72.0, 28.0);
            self.fill_rr(px - bw - 12.0, cy - bh * 0.5, bw, bh, 8.0, &solid(&self.ctx, 0.04, 0.05, 0.07, 0.90));
            self.fill_r(px - bw - 12.0, cy - bh * 0.5, bw, 1.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.10));
            self.text(&label, 12.5, 500, 1, 1, false, px - bw - 12.0, cy - bh * 0.5, bw, bh, &self.pal.text);
        }
    }

    /// 1.0.65 全屏顶部居中圆形 × 退出按钮。
    unsafe fn draw_fullscreen_exit_button(&self, model: &UiModel, cw: f32) {
        let (bx, by, bw, bh) = fullscreen_exit_button_rect(cw);
        let cx = bx + bw * 0.5;
        let cy = by + bh * 0.5;
        let hot = hover(model.mouse, (bx, by, bw, bh));
        let bg_a = if hot { 0.72 } else { 0.54 };
        self.fill_circle(cx, cy + 1.0, FULLSCREEN_EXIT_BTN_D * 0.5, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.28));
        self.fill_circle(cx, cy, FULLSCREEN_EXIT_BTN_D * 0.5, &solid(&self.ctx, 0.03, 0.04, 0.06, bg_a));
        self.stroke_circle(
            cx,
            cy,
            FULLSCREEN_EXIT_BTN_D * 0.5 - 1.0,
            1.2,
            &solid(&self.ctx, 1.0, 1.0, 1.0, if hot { 0.68 } else { 0.36 }),
        );
        let xcol = solid(&self.ctx, 1.0, 1.0, 1.0, if hot { 1.0 } else { 0.92 });
        let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
        let r = 7.2f32;
        let sw = if hot { 2.4 } else { 2.1 };
        let _ = self.ctx.DrawLine(
            d2dc::D2D_POINT_2F { x: cx - r, y: cy - r },
            d2dc::D2D_POINT_2F { x: cx + r, y: cy + r },
            &xcol,
            sw,
            &st,
        );
        let _ = self.ctx.DrawLine(
            d2dc::D2D_POINT_2F { x: cx + r, y: cy - r },
            d2dc::D2D_POINT_2F { x: cx - r, y: cy + r },
            &xcol,
            sw,
            &st,
        );
    }

    /// D19 关注页三栏：左导航 + 关注列表栏 + 内容区视频网格。
    /// P0：关注页动态层——加载占位/旋转点、标题作者、进度条、底部控制条、切条过渡遮罩。
    unsafe fn draw_follow_overlay(&self, model: &UiModel, cw: f32, ch: f32) {
        let fp = &model.follow_page;
        if !fp.active && !fp.media_loading && fp.transition >= 1.0 {
            // 完全空态由静态层绘制（下面仍绘制占位）
        }
        let theater = fp.theater;
        let (px, py, pw, ph) = follow_player_rect_ex(cw, ch, theater, fp.live_preview);
        let l = follow_controls_layout(cw, ch, theater);
        let in_r = |r: (f32, f32, f32, f32)| model.mouse.map(|(mx, my)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3).unwrap_or(false);
        let _ = self.ctx.PushAxisAlignedClip(
            &d2dc::D2D_RECT_F { left: px, top: py, right: px + pw, bottom: py + ph },
            d2d::D2D1_ANTIALIAS_MODE_ALIASED,
        );
        let t_ms = (model.anim_s * 1000.0) as u32;
        let spinner = |s: &Self, cx: f32, cy: f32| {
            let a = t_ms as f32 / 1000.0 * 2.6;
            let cyan = solid(&s.ctx, 0.12, 0.86, 0.90, 1.0);
            s.fill_circle(cx + a.cos() * 11.0, cy + a.sin() * 11.0, 4.2, &s.pal.red);
            s.fill_circle(cx - a.cos() * 11.0, cy - a.sin() * 11.0, 4.2, &cyan);
        };
        if !fp.active || fp.media_loading {
            let bg = solid(&self.ctx, 0.055, 0.060, 0.080, if !fp.active { 1.0 } else { 0.74 });
            self.fill_r(px, py, pw, ph, &bg);
            let b1 = solid(&self.ctx, 0.28, 0.20, 0.62, if fp.active { 0.14 } else { 0.24 });
            let b2 = solid(&self.ctx, 0.12, 0.34, 0.68, if fp.active { 0.10 } else { 0.20 });
            self.fill_circle(px + pw * 0.62, py + ph * 0.42, 92.0, &b1);
            self.fill_circle(px + pw * 0.40, py + ph * 0.58, 76.0, &b2);
            spinner(self, px + pw * 0.5, py + ph * 0.5 - 8.0);
            let msg = if !fp.active { "正在加载关注动态…" } else { "视频加载中…" };
            self.text(msg, 13.0, 400, 1, 1, false, px, py + ph * 0.5 + 16.0, pw, 24.0, &self.pal.sub);
        }
        if fp.active && !fp.media_loading && fp.live_preview {
            // P1-2：直播预览卡——9:16 直播画面（底层渲染）+ 左下直播信息 + 居中进直播间胶囊 + 精简控制条。
            let ll = follow_live_ctrl_layout(cw, ch, theater);
            // 底部平滑渐变压暗（单次线性渐变，无分层硬边）
            self.fill_bottom_scrim(px, pw, (py + ph - 180.0).max(py), py + ph);
            // 左下：直播中角标 + 主播名 + 直播文案
            let bx = px + 18.0;
            let badge_y = ll.bar.1 - 96.0;
            self.fill_rr(bx, badge_y, 40.0, 18.0, 4.0, &self.pal.red);
            self.text("直播中", 9.5, 600, 1, 1, false, bx, badge_y, 40.0, 18.0, &self.pal.text);
            let nick = if fp.live_nick.is_empty() { model.author } else { fp.live_nick };
            let nick_fit = fit_text(&format!("@{}", nick), (pw * 0.42).max(120.0), 14.5);
            self.text(&nick_fit, 14.5, 600, 0, 1, false, bx, badge_y + 20.0, (pw * 0.46).max(130.0), 22.0, &self.pal.text);
            if !fp.live_desc.is_empty() {
                let desc_fit = fit_text(fp.live_desc, (pw * 0.42).max(140.0), 12.0);
                self.text(&desc_fit, 12.0, 400, 0, 1, false, bx, badge_y + 42.0, (pw * 0.48).max(150.0), 20.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.82));
            }
            // 居中浮层：点击或按 B 进入直播间
            let er = ll.enter;
            let ehot = in_r(er);
            self.fill_rr(er.0, er.1, er.2, er.3, er.3 * 0.5, &solid(&self.ctx, 1.0, 1.0, 1.0, if ehot { 0.34 } else { 0.20 }));
            self.fill_rr(er.0 + 1.0, er.1 + 1.0, er.2 - 2.0, er.3 - 2.0, (er.3 - 2.0) * 0.5, &solid(&self.ctx, 0.06, 0.06, 0.08, if ehot { 0.50 } else { 0.40 }));
            let icx = er.0 + 22.0;
            let icy = er.1 + er.3 * 0.5;
            for (k, bh) in [8.0f32, 14.0, 10.0].iter().enumerate() {
                self.fill_rr(icx + k as f32 * 4.0, icy - *bh * 0.5, 2.4, *bh, 1.2, &self.pal.text);
            }
            let et = fit_text("点击或按 B 进入直播间", er.2 - 46.0, 13.5);
            self.text(&et, 13.5, 500, 0, 1, false, er.0 + 38.0, er.1, er.2 - 46.0, er.3, &self.pal.text);
            // 精简控制条（背景已由底部渐变承接，不再单独铺硬边底色）
            // 暂停 / 继续
            if in_r(ll.pause) {
                self.fill_circle(ll.pause.0 + 17.0, ll.pause.1 + 17.0, 15.0, &self.pal.hover);
            }
            if model.paused {
                self.icon(&self.icons.play, ll.pause.0 + 8.0, ll.pause.1 + 8.0, 18.0, &self.pal.text, 1.7);
            } else {
                self.fill_r(ll.pause.0 + 11.0, ll.pause.1 + 10.0, 4.2, 14.0, &self.pal.text);
                self.fill_r(ll.pause.0 + 18.0, ll.pause.1 + 10.0, 4.2, 14.0, &self.pal.text);
            }
            // 刷新 / 重播
            if in_r(ll.refresh) {
                self.fill_circle(ll.refresh.0 + 17.0, ll.refresh.1 + 17.0, 15.0, &self.pal.hover);
            }
            self.icon(&self.icons.replay, ll.refresh.0 + 8.0, ll.refresh.1 + 8.0, 18.0, &self.pal.text, 1.5);
            // 连播开关
            let ar = ll.auto;
            let acol = if model.auto_next { &self.pal.red } else { &self.pal.sub };
            self.text("连播", 12.0, 500, 0, 1, false, ar.0 + 4.0, ar.1, 30.0, ar.3, acol);
            let sw_x = ar.0 + 38.0;
            let sw_y = ar.1 + 11.0;
            let sw_w = 30.0;
            let sw_h = 14.0;
            let sw_bg = if model.auto_next { solid(&self.ctx, 0.99, 0.17, 0.33, 0.95) } else { solid(&self.ctx, 1.0, 1.0, 1.0, 0.24) };
            self.fill_rr(sw_x, sw_y, sw_w, sw_h, sw_h * 0.5, &sw_bg);
            let kx = if model.auto_next { sw_x + sw_w - 7.0 } else { sw_x + 7.0 };
            self.fill_circle(kx, sw_y + sw_h * 0.5, 5.0, &self.pal.text);
            // 音量
            if in_r(ll.volume) {
                self.fill_circle(ll.volume.0 + 17.0, ll.volume.1 + 17.0, 15.0, &self.pal.hover);
            }
            if model.muted || model.volume <= 0.001 {
                self.icon(&self.icons.mute_x, ll.volume.0 + 8.0, ll.volume.1 + 8.0, 18.0, &self.pal.text, 1.5);
            } else if model.volume > 0.5 {
                self.icon(&self.icons.volume_waves, ll.volume.0 + 8.0, ll.volume.1 + 8.0, 18.0, &self.pal.text, 1.5);
            } else {
                self.icon(&self.icons.volume, ll.volume.0 + 8.0, ll.volume.1 + 8.0, 18.0, &self.pal.text, 1.5);
            }
            // 更多
            if in_r(ll.more) {
                self.fill_circle(ll.more.0 + 17.0, ll.more.1 + 17.0, 15.0, &self.pal.hover);
            }
            for k in 0..3 {
                self.fill_circle(ll.more.0 + 10.0 + k as f32 * 7.0, ll.more.1 + 17.0, 2.1, &self.pal.text);
            }
        }
        if fp.active && !fp.media_loading && !fp.live_preview {
            // 底部平滑渐变压暗（单次线性渐变，无分层硬边）
            self.fill_bottom_scrim(px, pw, (py + ph - 180.0).max(py), py + ph);
            // 标题 + 作者（清屏时隐藏）
            if !model.clear_screen {
                let tx = px + 18.0;
                let tw = (pw - 120.0).max(80.0);
                if !model.title.is_empty() {
                    let t = fit_text(model.title, tw, 14.5);
                    self.text(&t, 14.5, 600, 0, 1, false, tx, l.bar.1 - 60.0, tw, 24.0, &self.pal.text);
                }
                let au = if model.author.is_empty() { String::new() } else { format!("@{}", model.author) };
                if !au.is_empty() {
                    self.text(&au, 12.5, 400, 0, 1, false, tx, l.bar.1 - 34.0, tw, 20.0, &self.pal.sub);
                }
            }
            // 进度条
            let (gx, gy, gw, gh) = l.progress;
            let frac = if model.dur_s > 0.0 { (model.pos_s / model.dur_s).clamp(0.0, 1.0) as f32 } else { 0.0 };
            let hot_prog = model.mouse.map(|(mx, my)| mx >= gx - 4.0 && mx <= gx + gw + 4.0 && my >= gy - 6.0 && my <= gy + 12.0).unwrap_or(false);
            let pht = if hot_prog { 5.0 } else { 3.0 };
            let track = solid(&self.ctx, 1.0, 1.0, 1.0, 0.26);
            self.fill_rr(gx, gy + (gh - pht) * 0.5, gw, pht, pht * 0.5, &track);
            if frac > 0.0 {
                self.fill_rr(gx, gy + (gh - pht) * 0.5, (gw * frac).max(pht), pht, pht * 0.5, &self.pal.red);
            }
            let kx = gx + gw * frac;
            self.fill_circle(kx, gy + gh * 0.5, if hot_prog { 6.0 } else { 4.6 }, &self.pal.text);
            // 底部控制条（背景已由底部渐变承接，不再单独铺硬边底色）
            // 播放/暂停
            if in_r(l.play) {
                self.fill_circle(l.play.0 + 15.0, l.play.1 + 17.0, 14.0, &self.pal.hover);
            }
            if model.paused {
                self.icon(&self.icons.play, l.play.0 + 5.0, l.play.1 + 7.0, 20.0, &self.pal.text, 1.7);
            } else {
                self.fill_r(l.play.0 + 8.0, l.play.1 + 9.0, 4.5, 16.0, &self.pal.text);
                self.fill_r(l.play.0 + 15.0, l.play.1 + 9.0, 4.5, 16.0, &self.pal.text);
            }
            // 时间
            let ts = format!("{} / {}", fmt_time(model.pos_s), fmt_time(model.dur_s));
            self.text(&ts, 11.5, 500, 0, 1, false, l.time.0, l.time.1, l.time.2, l.time.3, &self.pal.text);
            // 弹幕
            let col_dm = if model.danmaku_on { &self.pal.red } else { &self.pal.sub };
            if in_r(l.danmaku) {
                self.fill_rr(l.danmaku.0 + 2.0, l.danmaku.1, l.danmaku.2 - 4.0, l.danmaku.3, 6.0, &self.pal.hover);
            }
            self.text("弹幕", 11.5, 500, 1, 1, false, l.danmaku.0, l.danmaku.1, l.danmaku.2, l.danmaku.3, col_dm);
            // 连播
            let col_auto = if model.auto_next { &self.pal.red } else { &self.pal.sub };
            if in_r(l.auto) {
                self.fill_rr(l.auto.0 + 2.0, l.auto.1, l.auto.2 - 4.0, l.auto.3, 6.0, &self.pal.hover);
            }
            self.text("连播", 11.5, 500, 1, 1, false, l.auto.0, l.auto.1, l.auto.2, l.auto.3, col_auto);
            // 清屏
            if in_r(l.clear) {
                self.fill_rr(l.clear.0 + 2.0, l.clear.1, l.clear.2 - 4.0, l.clear.3, 6.0, &self.pal.hover);
            }
            let col_clear = if model.clear_screen { &self.pal.red } else { &self.pal.sub };
            self.text("清屏", 11.5, 500, 1, 1, false, l.clear.0, l.clear.1, l.clear.2, l.clear.3, col_clear);
            // 清晰度
            if in_r(l.quality) {
                self.fill_rr(l.quality.0 + 2.0, l.quality.1, l.quality.2 - 4.0, l.quality.3, 6.0, &self.pal.hover);
            }
            self.text(model.quality, 11.5, 500, 1, 1, false, l.quality.0, l.quality.1, l.quality.2, l.quality.3, &self.pal.sub);
            // 倍速
            if in_r(l.speed) {
                self.fill_rr(l.speed.0 + 2.0, l.speed.1, l.speed.2 - 4.0, l.speed.3, 6.0, &self.pal.hover);
            }
            self.text(model.speed, 11.5, 500, 1, 1, false, l.speed.0, l.speed.1, l.speed.2, l.speed.3, &self.pal.sub);
            // 画中画
            if in_r(l.pip) {
                self.fill_rr(l.pip.0 + 2.0, l.pip.1, l.pip.2 - 4.0, l.pip.3, 6.0, &self.pal.hover);
            }
            let pcx = l.pip.0 + 12.0;
            let pcy = l.pip.1 + 9.0;
            let pcol = &self.pal.sub;
            self.icon_fill(&self.icons.image, l.pip.0 + 4.0, l.pip.1 + 7.0, 24.0, pcol);
            self.fill_rr(l.pip.0 + 16.0, l.pip.1 + 20.0, 12.0, 9.0, 1.5, &self.pal.panel);
            let _ = (pcx, pcy);
            // 音量 + 小滑条
            if in_r(l.volume) {
                self.fill_rr(l.volume.0 + 2.0, l.volume.1, l.volume.2 - 4.0, l.volume.3, 6.0, &self.pal.hover);
            }
            if model.muted || model.volume <= 0.001 {
                self.icon(&self.icons.mute_x, l.volume.0 + 4.0, l.volume.1 + 8.0, 18.0, &self.pal.text, 1.5);
            } else if model.volume > 0.5 {
                self.icon(&self.icons.volume_waves, l.volume.0 + 4.0, l.volume.1 + 8.0, 18.0, &self.pal.text, 1.5);
            } else {
                self.icon(&self.icons.volume, l.volume.0 + 4.0, l.volume.1 + 8.0, 18.0, &self.pal.text, 1.5);
            }
            let vx = l.volume.0 + 27.0;
            let vy = l.volume.1 + 17.0;
            let vw = (l.volume.2 - 34.0).max(12.0);
            let vt = solid(&self.ctx, 1.0, 1.0, 1.0, 0.22);
            self.fill_rr(vx, vy - 1.5, vw, 3.0, 1.5, &vt);
            let vol = if model.muted { 0.0 } else { model.volume.clamp(0.0, 1.0) };
            self.fill_rr(vx, vy - 1.5, (vw * vol).max(1.5), 3.0, 1.5, &self.pal.text);
            // 全屏/theater
            if in_r(l.fs) {
                self.fill_rr(l.fs.0 + 2.0, l.fs.1, l.fs.2 - 4.0, l.fs.3, 6.0, &self.pal.hover);
            }
            let fgeom = if theater { &self.icons.fs_exit } else { &self.icons.fs_enter };
            self.icon(fgeom, l.fs.0 + 6.0, l.fs.1 + 8.0, 20.0, &self.pal.text, 1.6);
        }
        // 切条过渡遮罩：老画面淡入暗色 + 旋转点
        if fp.transition < 1.0 {
            let k = (1.0 - fp.transition).clamp(0.0, 1.0);
            let a = k * 0.88;
            self.fill_r(px, py, pw, ph, &solid(&self.ctx, 0.035, 0.040, 0.058, a));
            let b1 = solid(&self.ctx, 0.30, 0.22, 0.58, k * 0.35);
            let b2 = solid(&self.ctx, 0.10, 0.34, 0.64, k * 0.30);
            self.fill_circle(px + pw * 0.36, py + ph * 0.46, 120.0, &b1);
            self.fill_circle(px + pw * 0.64, py + ph * 0.56, 104.0, &b2);
            spinner(self, px + pw * 0.5, py + ph * 0.5 - 6.0);
            let hint = if fp.media_loading { "加载中…" } else { "切换中…" };
            self.text(hint, 12.5, 500, 1, 1, false, px, py + ph * 0.5 + 18.0, pw, 22.0, &self.pal.text);
        }
        let _ = self.ctx.PopAxisAlignedClip();
        if theater {
            self.text("Esc 退出全屏播放", 11.5, 400, 0, 1, false, 18.0, 12.0, 200.0, 22.0, &self.pal.weak);
        }
    }

unsafe fn draw_follow_page(&self, model: &UiModel, cw: f32, ch: f32) {
        let fp = &model.follow_page;
        let theater = fp.theater;
        let in_r = |r: (f32, f32, f32, f32)| model.mouse.map(|(mx, my)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3).unwrap_or(false);
        let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
        /***** 背景 *****/
        // 注意：播放器矩形内部必须保持透明，让底层 D3D 视频合成层透出；
        // 下面只填充顶栏、左导航、关注栏与播放器四周空白区。
        if !theater {
            /***** 顶栏 *****/
            self.fill_r(0.0, 0.0, cw, TOP_H, &self.pal.bg0);
            self.draw_topbar_brand();
        let (qx, qy, qw, qh) = search_rect_ex(cw, model.logged_in, false);
        self.fill_rr(qx, qy, qw, qh, 12.0, &self.pal.search_bg);
        self.text("搜索你感兴趣的内容", 14.0, 400, 0, 1, false, qx + 16.0, qy, (qw - 110.0).max(20.0), qh, &self.pal.weak);
        let dx = qx + qw - 88.0;
        self.fill_r(dx, qy + 10.0, 1.0, qh - 20.0, &self.pal.track);
        self.icon(&self.icons.search, dx + 10.0, qy + 11.0, 20.0, &self.pal.sub, 1.6);
        self.text("搜索", 14.0, 400, 0, 1, false, dx + 34.0, qy, 52.0, qh, &self.pal.sub);
        let geoms: [&d2d::ID2D1PathGeometry; 2] = [&self.icons.bell, &self.icons.chat];
        for (i, g) in geoms.iter().enumerate() {
            let r = top_icon_rect(cw, i, model.logged_in);
            let cx = r.0 + r.2 * 0.5;
            self.icon(g, cx - 10.0, r.1 + 8.0, 20.0, &self.pal.sub, 1.6);
        }
        let ar = avatar_rect(cw);
        let acx = ar.0 + ar.2 * 0.5;
        let acy = ar.1 + ar.3 * 0.5;
        if model.logged_in {
            let av_r = (ar.2 * 0.5 - 1.0).max(12.0);
            self.fill_circle(acx, acy, av_r + 1.0, &self.pal.pill);
            if model.auth_avatar.is_empty() || !self.draw_avatar_url(model.auth_avatar, acx, acy, av_r) {
                self.fill_circle(acx, acy, av_r, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.08));
                self.icon(&self.icons.person, acx - av_r * 0.56, acy - av_r * 0.56, av_r * 1.12, &self.pal.sub, 1.5);
            }
            self.stroke_circle(acx, acy, av_r + 0.5, 1.0, &self.pal.track);
        } else {
            let lr = login_btn_rect(cw);
            self.fill_rr(lr.0, lr.1, lr.2, lr.3, lr.3 * 0.5, &self.pal.red);
            self.text("登录", 14.5, 600, 1, 1, false, lr.0, lr.1, lr.2, lr.3, &self.pal.text);
        }
        self.draw_window_buttons(model, cw);
        /***** 左导航 *****/
        self.fill_r(0.0, TOP_H, NAV_W, (ch - TOP_H).max(1.0), &self.pal.bg0);
        self.draw_nav_list(model, ch, 0.0, false);
        /***** 关注列表栏 *****/
        let col_bg = solid(&self.ctx, 0.086, 0.090, 0.114, 1.0);
        self.fill_r(NAV_W, TOP_H, FOLLOW_COL_W, (ch - TOP_H).max(1.0), &col_bg);
        self.fill_r(NAV_W + FOLLOW_COL_W - 1.0, TOP_H, 1.0, (ch - TOP_H).max(0.0), &self.pal.hairline);
        let br = follow_back_rect();
        if in_r(br) {
            self.fill_rr(br.0, br.1, br.2, br.3, 8.0, &self.pal.hover);
        }
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: br.0 + 16.0, y: br.1 + 10.0 }, d2dc::D2D_POINT_2F { x: br.0 + 11.0, y: br.1 + 16.0 }, &self.pal.sub, 1.6, &st);
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: br.0 + 11.0, y: br.1 + 16.0 }, d2dc::D2D_POINT_2F { x: br.0 + 16.0, y: br.1 + 22.0 }, &self.pal.sub, 1.6, &st);
        self.text("列表", 13.5, 500, 0, 1, false, br.0 + 24.0, br.1, 54.0, br.3, &self.pal.sub);
        let sr = follow_sort_rect();
        if in_r(sr) {
            self.fill_rr(sr.0, sr.1, sr.2, sr.3, 8.0, &self.pal.hover);
        }
        self.text(fp.sort_label, 13.0, 500, 2, 1, false, sr.0, sr.1, sr.2 - 22.0, sr.3, &self.pal.sub);
        let six = sr.0 + sr.2 - 18.0;
        let siy = sr.1 + sr.3 * 0.5;
        for (k, w) in [(0.0f32, 9.0f32), (4.0, 6.0), (8.0, 3.0)] {
            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: six, y: siy - 4.0 + k }, d2dc::D2D_POINT_2F { x: six + w, y: siy - 4.0 + k }, &self.pal.sub, 1.4, &st);
        }
        let qr = follow_search_rect();
        self.fill_rr(qr.0, qr.1, qr.2, qr.3, 10.0, &self.pal.search_bg);
        if fp.query_focus {
            let edge = solid(&self.ctx, 0.98, 0.98, 0.98, 0.24);
            let rr = d2d::D2D1_ROUNDED_RECT {
                rect: d2dc::D2D_RECT_F { left: qr.0 + 0.75, top: qr.1 + 0.75, right: qr.0 + qr.2 - 0.75, bottom: qr.1 + qr.3 - 0.75 },
                radiusX: 10.0,
                radiusY: 10.0,
            };
            let _ = self.ctx.DrawRoundedRectangle(&rr, &edge, 1.2, None);
        }
        self.icon(&self.icons.search, qr.0 + 10.0, qr.1 + 9.0, 18.0, &self.pal.weak, 1.5);
        if fp.query.is_empty() && !fp.query_focus {
            self.text("搜索用户名或抖音号", 13.0, 400, 0, 1, false, qr.0 + 34.0, qr.1, qr.2 - 44.0, qr.3, &self.pal.weak);
        } else {
            self.draw_input_field(InputFieldId::FollowSearch, fp.query, 13.0, qr.0 + 34.0, qr.1, (qr.2 - 52.0).max(20.0), qr.3, fp.query_focus, model.ime_for(InputFieldId::FollowSearch), model.caret_on);
        }
        /***** 列表（带裁剪与滚动） *****/
        let sc = fp.list_scroll;
        let _ = self.ctx.PushAxisAlignedClip(
            &d2dc::D2D_RECT_F { left: NAV_W, top: TOP_H + 96.0, right: NAV_W + FOLLOW_COL_W, bottom: ch },
            d2d::D2D1_ANTIALIAS_MODE_ALIASED,
        );
        let ly = follow_live_y0() - 26.0 - sc;
        self.text(&format!("正在直播({})", fp.live_rows.len()), 13.0, 600, 0, 1, false, NAV_W + 16.0, ly, FOLLOW_COL_W - 32.0, 22.0, &self.pal.sub);
        for (i, row) in fp.live_rows.iter().enumerate() {
            let r = follow_live_rect(i, sc);
            if r.1 + r.3 < TOP_H + 90.0 || r.1 > ch {
                continue;
            }
            if in_r(r) {
                self.fill_rr(r.0, r.1 + 1.0, r.2, r.3 - 2.0, 10.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.07));
            }
            let cx = r.0 + 30.0;
            let cy = r.1 + r.3 * 0.5;
            self.fill_circle(cx, cy, 21.0, &self.pal.pill);
            if !(row.avatar.is_empty() || self.draw_avatar_url(&row.avatar, cx, cy, 19.0)) {
                self.icon(&self.icons.person, cx - 9.0, cy - 9.0, 18.0, &self.pal.sub, 1.5);
            }
            self.stroke_circle(cx, cy, 21.0, 1.8, &self.pal.red);
            self.fill_rr(cx - 17.0, cy + 12.0, 34.0, 13.0, 4.0, &self.pal.red);
            self.text("直播中", 7.5, 600, 1, 1, false, cx - 17.0, cy + 12.0, 34.0, 13.0, &self.pal.text);
            let nm = fit_text(&row.nickname, r.2 - 76.0, 14.0);
            self.text(&nm, 14.0, 500, 0, 1, false, r.0 + 60.0, r.1, r.2 - 70.0, r.3, &self.pal.text);
        }
        let my_label_y = follow_my_label_y(fp.live_rows.len()) - sc;
        self.text(&format!("我的关注({})", fp.total), 13.0, 600, 0, 1, false, NAV_W + 16.0, my_label_y, FOLLOW_COL_W - 32.0, 24.0, &self.pal.sub);
        for (i, u) in fp.users.iter().enumerate() {
            let r = follow_my_rect(i, fp.live_rows.len(), sc);
            if r.1 + r.3 < TOP_H + 90.0 || r.1 > ch {
                continue;
            }
            if in_r(r) {
                self.fill_rr(r.0, r.1 + 1.0, r.2, r.3 - 2.0, 10.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
            }
            let cx = r.0 + 28.0;
            let cy = r.1 + r.3 * 0.5;
            self.fill_circle(cx, cy, 18.0, &self.pal.pill);
            if !(u.avatar.is_empty() || self.draw_avatar_url(u.avatar, cx, cy, 16.0)) {
                self.icon(&self.icons.person, cx - 8.0, cy - 8.0, 16.0, &self.pal.sub, 1.5);
            }
            let has_sec = !u.secondary.is_empty();
            let name_y = if has_sec { r.1 + 4.0 } else { r.1 };
            let name_h = if has_sec { 22.0 } else { r.3 };
            let nm = fit_text(u.nickname, r.2 - 88.0, 14.0);
            self.text(&nm, 14.0, 400, 0, 1, false, r.0 + 56.0, name_y, r.2 - 66.0, name_h, &self.pal.text);
            if u.verify != 0 {
                let vcol = if u.verify == 1 { solid(&self.ctx, 0.20, 0.56, 0.98, 1.0) } else { solid(&self.ctx, 0.98, 0.72, 0.18, 1.0) };
                let vx = r.0 + 60.0 + est_text_w(&nm, 14.0).min(r.2 - 96.0);
                self.fill_circle(vx + 6.0, name_y + name_h * 0.5, 4.6, &vcol);
                self.text("V", 7.0, 700, 1, 1, false, vx, name_y + name_h * 0.5 - 6.0, 12.0, 12.0, &self.pal.text);
            }
            if has_sec {
                let sec = fit_text(u.secondary, r.2 - 66.0, 11.0);
                let seccol = if u.unread { &self.pal.sub } else { &self.pal.weak };
                self.text(&sec, 11.0, 400, 0, 1, false, r.0 + 56.0, r.1 + 22.0, r.2 - 66.0, 20.0, seccol);
            }
        }
        if fp.loading && fp.users.is_empty() {
            self.text("加载中…", 13.0, 400, 1, 1, false, NAV_W, ch * 0.45, FOLLOW_COL_W, 24.0, &self.pal.weak);
        } else if let Some(e) = fp.error {
            let em = fit_text(e, FOLLOW_COL_W - 32.0, 12.0);
            self.text(&em, 12.0, 400, 1, 1, false, NAV_W, ch * 0.45, FOLLOW_COL_W, 24.0, &self.pal.weak);
        } else if fp.loading_more {
            let by = follow_my_label_y(fp.live_rows.len()) + 30.0 + fp.users.len() as f32 * FOLLOW_MY_ROW_H - sc + 4.0;
            self.text("加载更多…", 12.0, 400, 1, 1, false, NAV_W, by, FOLLOW_COL_W, 22.0, &self.pal.weak);
        }
        let _ = self.ctx.PopAxisAlignedClip();
        } // !theater
        /***** P0：中栏播放器 + 右侧互动栏 *****/
        let (px, py, pw, ph) = follow_player_rect_ex(cw, ch, theater, fp.live_preview);
        let (cx0, cy0, cw0, ch0) = follow_content_rect(cw, ch, theater);
        let content_bg = solid(&self.ctx, 0.060, 0.066, 0.086, 1.0);
        // 只填充播放器四周，播放器区域留给底层视频（模糊边 + 等比画面）
        let top_h = (py - cy0).max(0.0);
        if top_h > 0.5 { self.fill_r(cx0, cy0, cw0, top_h, &content_bg); }
        let bot_y = py + ph;
        let bot_h = (cy0 + ch0 - bot_y).max(0.0);
        if bot_h > 0.5 { self.fill_r(cx0, bot_y, cw0, bot_h, &content_bg); }
        let left_w = (px - cx0).max(0.0);
        if left_w > 0.5 { self.fill_r(cx0, py, left_w, ph, &content_bg); }
        let right_x = px + pw;
        let right_w = (cx0 + cw0 - right_x).max(0.0);
        if right_w > 0.5 { self.fill_r(right_x, py, right_w, ph, &content_bg); }
        // 播放器细描边
        self.fill_r(px, py, pw, 1.0, &self.pal.hairline);
        self.fill_r(px, py + ph - 1.0, pw, 1.0, &self.pal.hairline);
        self.fill_r(px, py, 1.0, ph, &self.pal.hairline);
        self.fill_r(px + pw - 1.0, py, 1.0, ph, &self.pal.hairline);

        // 右互动栏（头像 + 关注加号 + 赞/评/藏/分享/更多）；P1-2：直播预览不显示互动栏。
        if !fp.live_preview {
        let rail_bg = solid(&self.ctx, 0.0, 0.0, 0.0, if theater { 0.22 } else { 0.0 });
        if theater {
            let (rcx, rcy, rcw, rch) = follow_rail_rect(cw, ch, theater, 1);
            let _ = (rcx, rcy, rcw, rch);
            self.fill_r(cw - FOLLOW_RAIL_W, 0.0, FOLLOW_RAIL_W, ch, &rail_bg);
        }
        let ar = follow_rail_rect(cw, ch, theater, 0);
        let acx = ar.0 + ar.2 * 0.5;
        let acy = ar.1 + ar.3 * 0.5;
        self.fill_circle(acx, acy, 23.0, &self.pal.pill);
        if model.author_avatar.is_empty() || !self.draw_avatar_url(model.author_avatar, acx, acy, 21.0) {
            self.icon(&self.icons.person, acx - 11.0, acy - 11.0, 22.0, &self.pal.sub, 1.6);
        }
        self.stroke_circle(acx, acy, 23.0, 1.2, &self.pal.track);
        let fr = follow_rail_rect(cw, ch, theater, 6);
        self.fill_circle(fr.0 + fr.2 * 0.5, fr.1 + fr.3 * 0.5, 10.5, &self.pal.red);
        self.icon(&self.icons.plus, fr.0 + 4.5, fr.1 + 4.5, 15.0, &self.pal.text, 2.0);
        for i in 1..=5u8 {
            let r = follow_rail_rect(cw, ch, theater, i);
            let icx = r.0 + r.2 * 0.5;
            let icy = r.1 + 13.0;
            if in_r(r) {
                self.fill_circle(icx, icy + 2.0, 19.0, &self.pal.hover);
            }
            match i {
                1 => {
                    self.icon_fill(&self.icons.heart, icx - 14.0, icy - 12.0, 28.0, if model.liked { &self.pal.red } else { &self.pal.text });
                    self.text(&fmt_count(model.like_count), 11.5, 500, 1, 1, false, r.0 - 6.0, r.1 + 28.0, r.2 + 12.0, 16.0, &self.pal.sub);
                }
                2 => {
                    self.icon(&self.icons.comment, icx - 14.0, icy - 13.0, 28.0, &self.pal.text, 1.8);
                    self.text(&fmt_count(model.comment_count), 11.5, 500, 1, 1, false, r.0 - 6.0, r.1 + 28.0, r.2 + 12.0, 16.0, &self.pal.sub);
                }
                3 => {
                    if model.collected {
                        self.icon_fill(&self.icons.star, icx - 14.0, icy - 13.0, 28.0, &self.pal.yellow);
                    } else {
                        self.icon(&self.icons.star, icx - 14.0, icy - 13.0, 28.0, &self.pal.text, 1.8);
                    }
                    self.text(&fmt_count(model.collect_count), 11.5, 500, 1, 1, false, r.0 - 6.0, r.1 + 28.0, r.2 + 12.0, 16.0, &self.pal.sub);
                }
                4 => {
                    self.icon(&self.icons.share, icx - 14.0, icy - 13.0, 28.0, &self.pal.text, 1.8);
                    self.text(&fmt_count(model.share_count), 11.5, 500, 1, 1, false, r.0 - 6.0, r.1 + 28.0, r.2 + 12.0, 16.0, &self.pal.sub);
                }
                _ => {
                    for k in 0..3 {
                        self.fill_circle(icx, icy - 6.0 + k as f32 * 6.0, 2.2, &self.pal.text);
                    }
                    self.text("更多", 11.5, 400, 1, 1, false, r.0 - 6.0, r.1 + 28.0, r.2 + 12.0, 16.0, &self.pal.weak);
                }
            }
        }
        }
        /***** 轻提示 *****/
        if let Some(t) = model.toast {
            let tw = est_text_w(t, 14.0) + 36.0;
            let tx = (cw - tw) * 0.5;
            let ty = (ch - 144.0).max(20.0);
            self.fill_rr(tx, ty, tw, 36.0, 8.0, &self.pal.input);
            self.text(t, 14.0, 400, 1, 1, false, tx, ty, tw, 36.0, &self.pal.text);
        }
    }

    /// v1.0.72 U09：合集剧集面板（左下滑出：合集名 + 剧集行，当前集高亮）。
    unsafe fn draw_mix_panel(&self, model: &UiModel, cw: f32, ch: f32) {
        let in_r = |r: (f32, f32, f32, f32)| {
            model
                .mouse
                .map(|(mx, my)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3)
                .unwrap_or(false)
        };
        let (x, y, w, h) = mix_panel_rect(cw, ch);
        self.fill_rr(x - 2.0, y - 2.0, w + 4.0, h + 4.0, 16.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.42));
        self.fill_rr(x, y, w, h, 14.0, &solid(&self.ctx, 0.086, 0.090, 0.125, 0.97));
        let title = if model.mix_name.is_empty() {
            "合集".to_string()
        } else {
            format!("合集 · {}", fit_text(model.mix_name, w - 110.0, 14.0))
        };
        self.text(&title, 14.0, 600, 0, 1, false, x + 14.0, y + 10.0, w - 28.0, 26.0, &self.pal.text);
        let n = model.mix_items.len();
        let _ = self.ctx.PushAxisAlignedClip(
            &d2dc::D2D_RECT_F { left: x, top: y + 42.0, right: x + w, bottom: y + h },
            d2d::D2D1_ANTIALIAS_MODE_ALIASED,
        );
        if n == 0 {
            let (msg, col) = if let Some(e) = model.mix_error {
                (e.to_string(), &self.pal.sub)
            } else if model.mix_loading {
                ("正在加载合集…".to_string(), &self.pal.sub)
            } else {
                ("合集暂无剧集".to_string(), &self.pal.weak)
            };
            self.text(&msg, 13.0, 400, 1, 1, true, x, y + 90.0, w, 30.0, col);
        } else {
            for i in 0..n {
                let r = mix_row_rect(cw, ch, i);
                if r.1 + r.3 > y + h || r.1 < y + 42.0 {
                    continue;
                }
                let it = &model.mix_items[i];
                let hot = in_r(r);
                if it.cur || hot {
                    self.fill_rr(r.0, r.1, r.2, r.3, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, if it.cur { 0.10 } else { 0.06 }));
                }
                let ep_txt = if it.ep > 0 { format!("第{}集", it.ep) } else { format!("{}", i + 1) };
                self.text(&ep_txt, 12.0, if it.cur { 600 } else { 400 }, 0, 1, false, r.0 + 8.0, r.1, 48.0, r.3, if it.cur { &self.pal.red } else { &self.pal.sub });
                let t = fit_text(&it.title, r.2 - 70.0, 13.0);
                self.text(&t, 13.0, if it.cur { 600 } else { 400 }, 0, 1, false, r.0 + 58.0, r.1, r.2 - 64.0, r.3, &self.pal.text);
            }
        }
        let _ = self.ctx.PopAxisAlignedClip();
    }

    /// D19 直播间全宽沉浸页 chrome：返回+主播信息+本场点赞 / 观众面板（真实榜单+弹幕）/ 弹幕浮层 / 输入条 / 切换直播 / 分享面板。
/// 直播间侧栏观众席位行：名次（1/2 高亮，其余「-」）+ 圆形头像 + 昵称 + 等级胶囊（紧跟昵称）。
    unsafe fn draw_live_seat(&self, k: f32, rx: f32, ry: f32, rw: f32, rh: f32, rk: &LiveRankUi) {
        let rnum = if rk.rank == 1 || rk.rank == 2 { format!("{}", rk.rank) } else { "-".to_string() };
        let rcol = match rk.rank {
            1 => solid(&self.ctx, 1.0, 0.24, 0.33, 1.0),
            2 => solid(&self.ctx, 1.0, 0.55, 0.24, 1.0),
            _ => solid(&self.ctx, 1.0, 1.0, 1.0, 0.45),
        };
        self.text(&rnum, 19.0 * k, if rk.rank <= 2 { 700 } else { 500 }, 1, 1, false, rx + 4.0 * k, ry, 32.0 * k, rh, &rcol);
        let acx = rx + 72.0 * k;
        let acy = ry + rh * 0.5;
        let ar = 23.0 * k;
        let (c_r, c_g, c_b) = live_avatar_rgb(rk.nickname);
        self.fill_circle(acx, acy, ar, &solid(&self.ctx, c_r, c_g, c_b, 1.0));
        let initial: String = rk.nickname.chars().next().map(|c| c.to_string()).unwrap_or_default();
        self.text(&initial, 18.0 * k, 600, 1, 1, false, acx - ar, acy - ar, ar * 2.0, ar * 2.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.95));
        let lbtxt = if rk.level > 0 { format!("{}", rk.level) } else { String::new() };
        let lh = 20.0 * k;
        let lw = if rk.level > 0 { 25.0 * k + est_text_w(&lbtxt, 12.5 * k) } else { 0.0 };
        let nx = rx + 106.0 * k;
        let nw = (rw - 106.0 * k - 4.0 * k - if lw > 0.0 { lw + 10.0 * k } else { 0.0 }).max(20.0);
        let nm = fit_text(rk.nickname, nw, 16.0 * k);
        self.text(&nm, 16.0 * k, 400, 0, 1, false, nx, ry, nw, rh, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.94));
        if rk.level > 0 {
            let tw = est_text_w(&nm, 16.0 * k).min(nw);
            let lx = (nx + tw + 8.0 * k).min(rx + rw - lw);
            let ly = ry + (rh - lh) * 0.5;
            let (br, bg, bb) = if rk.level >= 25 { (0.47, 0.36, 0.93) } else if rk.level >= 15 { (0.36, 0.42, 0.90) } else { (0.29, 0.47, 0.87) };
            self.fill_rr(lx, ly, lw, lh, lh * 0.5, &solid(&self.ctx, br, bg, bb, 0.96));
            self.fill_circle(lx + 9.0 * k, ly + lh * 0.5, 2.4 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.92));
            self.text(&lbtxt, 12.5 * k, 600, 0, 1, false, lx + 15.0 * k, ly, lw - 19.0 * k, lh, &self.pal.text);
        }
    }

    /// 直播间右下「弹 / 礼」开关按钮（对齐官方：白色圆角方块贴纸 + 镂空字 + 右下角圆点；关闭变暗并加斜杠）。
    unsafe fn draw_live_fx_btn(&self, k: f32, r: (f32, f32, f32, f32), glyph: &str, on: bool, hot: bool) {
        let cx = r.0 + r.2 * 0.5;
        let cy = r.1 + r.3 * 0.5;
        if hot {
            self.fill_circle(cx, cy, 22.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.14));
        }
        let sz = 25.0 * k;
        let bx = cx - sz * 0.5 - 2.0 * k;
        let by = cy - sz * 0.5;
        let bg = if on { solid(&self.ctx, 1.0, 1.0, 1.0, 0.96) } else { solid(&self.ctx, 1.0, 1.0, 1.0, 0.38) };
        self.fill_rr(bx, by, sz, sz, 5.0 * k, &bg);
        let hole = if on { solid(&self.ctx, 0.115, 0.113, 0.145, 1.0) } else { solid(&self.ctx, 0.115, 0.113, 0.145, 0.85) };
        self.text(glyph, 18.5 * k, 700, 1, 1, false, bx, by, sz, sz, &hole);
        // 右下角圆点（白环 + 深色圆心；关闭时画斜杠）
        let dx = bx + sz - 1.0 * k;
        let dy = by + sz - 1.0 * k;
        if on {
            self.fill_circle(dx, dy, 5.6 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.98));
            self.fill_circle(dx, dy, 2.2 * k, &solid(&self.ctx, 0.115, 0.113, 0.145, 1.0));
        } else {
            let _ = self.ctx.DrawLine(
                d2dc::D2D_POINT_2F { x: cx - 9.0 * k, y: cy + 10.0 * k },
                d2dc::D2D_POINT_2F { x: cx + 9.0 * k, y: cy - 10.0 * k },
                &solid(&self.ctx, 1.0, 1.0, 1.0, 0.62),
                1.8 * k,
                &self.icons.stroke,
            );
        }
    }

    /// 全部 Tab 列表区中的普通观众行（Top3 之后：序号「-」+ 小圆头像 + 昵称 + 等级胶囊）。
    unsafe fn draw_live_roster_row(&self, k: f32, rx: f32, ry: f32, rw: f32, rh: f32, rk: &LiveRankUi) {
        let rcol = solid(&self.ctx, 1.0, 1.0, 1.0, 0.40);
        let rnum = if rk.rank > 0 { format!("{}", rk.rank) } else { "-".to_string() };
        self.text(&rnum, 14.0 * k, 400, 1, 1, false, rx, ry, 18.0 * k, rh, &rcol);
        let acx = rx + 32.0 * k;
        let acy = ry + rh * 0.5;
        let ar = 12.5 * k;
        let (c_r, c_g, c_b) = live_avatar_rgb(rk.nickname);
        self.fill_circle(acx, acy, ar, &solid(&self.ctx, c_r, c_g, c_b, 1.0));
        let initial: String = rk.nickname.chars().next().map(|c| c.to_string()).unwrap_or_default();
        self.text(&initial, 10.5 * k, 600, 1, 1, false, acx - ar, acy - ar, ar * 2.0, ar * 2.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.95));
        let lbtxt = if rk.level > 0 { format!("{}", rk.level) } else { String::new() };
        let lh = 15.0 * k;
        let lw = if rk.level > 0 { 18.0 * k + est_text_w(&lbtxt, 10.5 * k) } else { 0.0 };
        let nx = rx + 51.0 * k;
        let nw = (rw - 51.0 * k - if lw > 0.0 { lw + 8.0 * k } else { 0.0 }).max(20.0);
        let nm = fit_text(rk.nickname, nw, 15.0 * k);
        self.text(&nm, 15.0 * k, 400, 0, 1, false, nx, ry, nw, rh, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.80));
        if rk.level > 0 {
            let tw = est_text_w(&nm, 15.0 * k).min(nw);
            let lx = (nx + tw + 7.0 * k).min(rx + rw - lw);
            let ly = ry + (rh - lh) * 0.5;
            let (br, bg, bb) = if rk.level >= 25 { (0.47, 0.36, 0.93) } else if rk.level >= 15 { (0.36, 0.42, 0.90) } else { (0.29, 0.47, 0.87) };
            self.fill_rr(lx, ly, lw, lh, lh * 0.5, &solid(&self.ctx, br, bg, bb, 0.96));
            self.text(&lbtxt, 10.5 * k, 600, 0, 1, false, lx + 6.0 * k, ly, lw - 8.0 * k, lh, &self.pal.text);
        }
    }

    unsafe fn draw_live_room(&self, model: &UiModel, cw: f32, ch: f32) {
        // 直播间按 2560 宽官方布局 1:1 复刻：几何与字号都用 live_k 基准，这里把全局 UI 字号档位归 1.0，
        // 避免用户的「更大」字号档位把胶囊/标签/榜单文字撑出固定几何（danmaku 同款做法）。
        let _fg_live = font_scale_guard(1.0);
        let lr = &model.live_room;
        let k = live_k(cw);
        let in_r = |r: (f32, f32, f32, f32)| model.mouse.map(|(mx, my)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3).unwrap_or(false);
        let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
        let panel_open = lr.panel_open;
        let video_right = live_video_right_ex(cw, panel_open);
        let grad_rr = |x: f32,
                       y: f32,
                       w: f32,
                       h: f32,
                       rad: f32,
                       stops: &[(f32, f32, f32, f32, f32)],
                       p0: (f32, f32),
                       p1: (f32, f32)| {
            let gs: Vec<d2dc::D2D1_GRADIENT_STOP> = stops
                .iter()
                .map(|&(p, r, g, b, a)| d2dc::D2D1_GRADIENT_STOP {
                    position: p,
                    color: d2dc::D2D1_COLOR_F { r, g, b, a },
                })
                .collect();
            let rt: &d2d::ID2D1RenderTarget = &self.ctx;
            if let Ok(coll) = rt.CreateGradientStopCollection(&gs, d2d::D2D1_GAMMA_2_2, d2d::D2D1_EXTEND_MODE_CLAMP) {
                let props = d2d::D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                    startPoint: d2dc::D2D_POINT_2F { x: p0.0, y: p0.1 },
                    endPoint: d2dc::D2D_POINT_2F { x: p1.0, y: p1.1 },
                };
                if let Ok(br) = rt.CreateLinearGradientBrush(&props, None, &coll) {
                    let rr = d2d::D2D1_ROUNDED_RECT {
                        rect: d2dc::D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h },
                        radiusX: rad.min(w * 0.5).min(h * 0.5),
                        radiusY: rad.min(w * 0.5).min(h * 0.5),
                    };
                    let _ = self.ctx.FillRoundedRectangle(&rr, &br);
                }
            }
        };
        // ── 左上：返回 + 主播信息玻璃胶囊（头像/昵称/本场点赞/加粉丝团/加会员/…）──
        let br = live_back_rect(cw);
        let b_hot = in_r(br);
        self.fill_rr(br.0, br.1, br.2, br.3, 16.0 * k, &solid(&self.ctx, 0.0, 0.0, 0.0, if b_hot { 0.42 } else { 0.26 }));
        let bcx = br.0 + br.2 * 0.5;
        let bcy = br.1 + br.3 * 0.5;
        let chw = 9.0 * k;
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: bcx + chw * 0.45, y: bcy - chw }, d2dc::D2D_POINT_2F { x: bcx - chw * 0.55, y: bcy }, &self.pal.text, 2.4 * k, &st);
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: bcx - chw * 0.55, y: bcy }, d2dc::D2D_POINT_2F { x: bcx + chw * 0.45, y: bcy + chw }, &self.pal.text, 2.4 * k, &st);
        let cap = live_anchor_capsule_rect_ex(cw, lr.followed);
        self.fill_rr(cap.0, cap.1, cap.2, cap.3, cap.3 * 0.5, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.30));
        let acx = (LIVE_ANCHOR_X + 38.0) * k;
        let acy = 43.0 * k;
        self.fill_circle(acx, acy, 24.0 * k, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.34));
        if !(lr.avatar.is_empty() || self.draw_avatar_url(lr.avatar, acx, acy, 22.0 * k)) {
            self.icon(&self.icons.person, acx - 11.0 * k, acy - 11.0 * k, 22.0 * k, &self.pal.sub, 1.4);
        }
        self.stroke_circle(acx, acy, 23.2 * k, 2.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.90));
        let nk = fit_text(lr.nickname, 96.0 * k, 19.0 * k);
        self.text(&nk, 19.0 * k, 600, 0, 1, false, (LIVE_ANCHOR_X + 70.0) * k, 16.0 * k, 96.0 * k, 28.0 * k, &self.pal.text);
        let sub = fit_text(&live_room_sub_text(lr), 98.0 * k, 13.0 * k);
        self.text(&sub, 13.0 * k, 400, 0, 1, false, (LIVE_ANCHOR_X + 70.0) * k, 44.0 * k, 98.0 * k, 20.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.60));
        // 关注胶囊：未关注 = 粉色「关注 +」；已关注 = 金色「加粉丝团」+「加会员」（对齐官方两态）
        let fpr = live_follow_pill_rect_ex(cw, lr.followed);
        let f_hot = in_r(fpr);
        let frad = fpr.3 * 0.5;
        if lr.followed {
            let hk: f32 = if f_hot { 0.08 } else { 0.0 };
            grad_rr(
                fpr.0,
                fpr.1,
                fpr.2,
                fpr.3,
                frad,
                &[(0.0, 1.0, (0.77 + hk).min(1.0), (0.34 + hk).min(1.0), 1.0), (1.0, 1.0, (0.56 + hk).min(1.0), (0.16 + hk).min(1.0), 1.0)],
                (fpr.0, fpr.1),
                (fpr.0 + fpr.2, fpr.1 + fpr.3),
            );
            if lr.follow_pending {
                self.text("…", 16.0 * k, 600, 1, 1, false, fpr.0, fpr.1, fpr.2, fpr.3, &self.pal.text);
            } else {
                self.icon_fill(&self.icons.heart, fpr.0 + 13.0 * k, fpr.1 + (fpr.3 - 18.0 * k) * 0.5, 18.0 * k, &self.pal.text);
                self.text("加粉丝团", 15.5 * k, 600, 1, 1, false, fpr.0 + 30.0 * k, fpr.1, fpr.2 - 36.0 * k, fpr.3, &self.pal.text);
            }
            // 加会员（棕金胶囊）
            let mpr = live_member_pill_rect(cw);
            let m_hot = in_r(mpr);
            let mk: f32 = if m_hot { 0.07 } else { 0.0 };
            grad_rr(
                mpr.0,
                mpr.1,
                mpr.2,
                mpr.3,
                mpr.3 * 0.5,
                &[(0.0, 0.65 + mk, 0.46 + mk, 0.19 + mk, 1.0), (1.0, 0.66 + mk, 0.49 + mk, 0.28 + mk, 1.0)],
                (mpr.0, mpr.1),
                (mpr.0 + mpr.2, mpr.1),
            );
            self.text("+V", 13.5 * k, 800, 1, 1, false, mpr.0 + 7.0 * k, mpr.1, 24.0 * k, mpr.3, &solid(&self.ctx, 1.0, 0.88, 0.62, 1.0));
            self.text("加会员", 14.5 * k, 600, 1, 1, false, mpr.0 + 29.0 * k, mpr.1, mpr.2 - 32.0 * k, mpr.3, &solid(&self.ctx, 1.0, 0.95, 0.86, 1.0));
        } else {
            let hk: f32 = if f_hot { 0.06 } else { 0.0 };
            grad_rr(
                fpr.0,
                fpr.1,
                fpr.2,
                fpr.3,
                frad,
                &[(0.0, (1.0), (0.25 + hk).min(1.0), (0.45 + hk).min(1.0), 1.0), (1.0, (1.0), (0.16 + hk).min(1.0), (0.36 + hk).min(1.0), 1.0)],
                (fpr.0, fpr.1),
                (fpr.0 + fpr.2, fpr.1 + fpr.3),
            );
            if lr.follow_pending {
                self.text("…", 16.0 * k, 600, 1, 1, false, fpr.0, fpr.1, fpr.2, fpr.3, &self.pal.text);
            } else {
                self.text("关注", 15.5 * k, 600, 1, 1, false, fpr.0 + 10.0 * k, fpr.1, fpr.2 - 44.0 * k, fpr.3, &self.pal.text);
                // 白底圆角小方块 + 粉色加号（官方「关注」按钮右侧的 + 徽标）
                let pb = 20.0 * k;
                let px0 = fpr.0 + fpr.2 - 10.0 * k - pb;
                let py0 = fpr.1 + (fpr.3 - pb) * 0.5;
                self.fill_rr(px0, py0, pb, pb, 6.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.96));
                let pcx = px0 + pb * 0.5;
                let pcy = py0 + pb * 0.5;
                let pcol = solid(&self.ctx, 0.996, 0.173, 0.333, 1.0);
                self.fill_rr(pcx - 5.0 * k, pcy - 1.3 * k, 10.0 * k, 2.6 * k, 1.3 * k, &pcol);
                self.fill_rr(pcx - 1.3 * k, pcy - 5.0 * k, 2.6 * k, 10.0 * k, 1.3 * k, &pcol);
            }
        }
        // 「…」更多（分享）
        let mr = live_more_rect_ex(cw, lr.followed);
        let m_hot2 = in_r(mr) || lr.share_open;
        let mcx = mr.0 + mr.2 * 0.5;
        let mcy = mr.1 + mr.3 * 0.5;
        self.fill_circle(mcx, mcy, mr.2 * 0.5, &solid(&self.ctx, 1.0, 1.0, 1.0, if m_hot2 { 0.26 } else { 0.16 }));
        for j in -1..=1 {
            self.fill_circle(mcx + j as f32 * 7.6 * k, mcy, 2.2 * k, &self.pal.text);
        }
        // 底部控制行（左下暂停/刷新、右下清晰度/弹幕/音量/小窗/全屏、右侧切换直播胶囊）：
        // 对齐官方「无操作约 6 秒自动隐藏、移动鼠标重现」；顶栏与侧栏常驻（cf 由 shell 按空闲时长维护）。
        let cf = lr.ctl_show;
        if cf {
        // ── 视频区左下：暂停 / 刷新 ──
        let pr = live_pause_rect(cw, ch);
        let pcx = pr.0 + pr.2 * 0.5;
        let pcy = pr.1 + pr.3 * 0.5;
        if in_r(pr) {
            self.fill_circle(pcx, pcy, 22.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.14));
        }
        if model.paused {
            self.icon_fill(&self.icons.play, pcx - 12.0 * k, pcy - 12.0 * k, 24.0 * k, &self.pal.text);
        } else {
            self.fill_rr(pcx - 7.4 * k, pcy - 9.0 * k, 5.4 * k, 18.0 * k, 1.8 * k, &self.pal.text);
            self.fill_rr(pcx + 2.0 * k, pcy - 9.0 * k, 5.4 * k, 18.0 * k, 1.8 * k, &self.pal.text);
        }
        let rr = live_refresh_rect(cw, ch);
        let rcx = rr.0 + rr.2 * 0.5;
        let rcy = rr.1 + rr.3 * 0.5;
        if in_r(rr) {
            self.fill_circle(rcx, rcy, 22.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.14));
        }
        self.icon(&self.icons.replay, rcx - 11.0 * k, rcy - 11.0 * k, 22.0 * k, &self.pal.text, 1.9);
        // ── 视频区右下：清晰度 / 弹幕 / 礼物特效 / 音量 / 小窗 / 网页全屏 / 全屏（对齐官方：纯白图标 + 悬停圆底）──
        let qtxt = live_quality_label(lr);
        let row = live_ctl_row(cw, ch, &qtxt, panel_open);
        // 评论区字号胶囊（标准 / 更大；点击切换，悬停显示「评论区字号」名称气泡）
        if row.font.2 > 1.0 {
            let fr = row.font;
            if in_r(fr) {
                self.fill_rr(fr.0 + 2.0 * k, fr.1 + 5.0 * k, fr.2 - 4.0 * k, fr.3 - 10.0 * k, 10.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.16));
            }
            let flabel = live_chat_font_pill_label(lr.chat_font);
            let ff = fit_text(flabel, fr.2 - 16.0 * k, 15.0 * k);
            self.text(&ff, 15.0 * k, 600, 1, 1, false, fr.0, fr.1, fr.2, fr.3, &self.pal.text);
        }
        if !lr.quality.is_empty() {
            let q_hot = in_r(row.qual) || lr.quality_menu_open;
            if q_hot {
                self.fill_rr(row.qual.0 + 2.0 * k, row.qual.1 + 5.0 * k, row.qual.2 - 4.0 * k, row.qual.3 - 10.0 * k, 10.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.16));
            }
            // 清晰度文案 + 右侧下拉小箭头（多档可选时显示；菜单展开时箭头朝上，参考 dy-live 清晰度按钮）
            let q_multi = lr.quality_opts.len() > 1;
            let qf = fit_text(&qtxt, row.qual.2 - (if q_multi { 32.0 } else { 20.0 }) * k, 16.0 * k);
            let qtw = est_text_w(&qf, 16.0 * k);
            let q_cw = qtw + if q_multi { 14.0 * k } else { 0.0 };
            let q_x0 = row.qual.0 + ((row.qual.2 - q_cw) * 0.5).max(0.0);
            self.text(&qf, 16.0 * k, 600, 0, 1, false, q_x0, row.qual.1, qtw + 4.0 * k, row.qual.3, &self.pal.text);
            if q_multi {
                let ax = q_x0 + qtw + 4.5 * k;
                let acy = row.qual.1 + row.qual.3 * 0.5;
                let acol = solid(&self.ctx, 1.0, 1.0, 1.0, 0.86);
                let (dy0, dy1) = if lr.quality_menu_open { (1.8 * k, -1.8 * k) } else { (-1.8 * k, 1.8 * k) };
                let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ax, y: acy + dy0 }, d2dc::D2D_POINT_2F { x: ax + 4.5 * k, y: acy + dy1 }, &acol, 1.8 * k, &st);
                let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ax + 4.5 * k, y: acy + dy1 }, d2dc::D2D_POINT_2F { x: ax + 9.0 * k, y: acy + dy0 }, &acol, 1.8 * k, &st);
            }
            // 清晰度下拉（锚定在右下清晰度胶囊上方；当前档高亮 + 红字）
            if lr.quality_opts.len() > 1 && lr.quality_menu_open {
                let n = lr.quality_opts.len();
                let mrq = live_quality_menu_rect(cw, row.qual, n, panel_open);
                self.fill_rr(mrq.0 - 1.0, mrq.1 - 1.0, mrq.2 + 2.0, mrq.3 + 2.0, 11.0 * k, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.42));
                self.fill_rr(mrq.0, mrq.1, mrq.2, mrq.3, 10.0 * k, &solid(&self.ctx, 0.10, 0.105, 0.145, 0.97));
                for i in 0..n {
                    let r = live_quality_option_rect(cw, mrq, i);
                    let sel = lr.quality_opts[i] == lr.quality;
                    if sel || in_r(r) {
                        self.fill_rr(r.0, r.1, r.2, r.3, 7.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.10));
                    }
                    let label = fit_text(&lr.quality_opts[i], r.2 - 20.0 * k, 15.0 * k);
                    self.text(&label, 15.0 * k, if sel { 600 } else { 400 }, 0, 1, false, r.0 + 10.0 * k, r.1, r.2 - 14.0 * k, r.3, if sel { &self.pal.red } else { &self.pal.text });
                }
            }
        }
        // 弹幕开关（贴纸「弹」+ 圆点开 / 斜杠关）
        self.draw_live_fx_btn(k, row.dm, "弹", model.danmaku_on, in_r(row.dm));
        // 礼物特效开关（贴纸「礼」+ 圆点开 / 斜杠关；与官方控制行同款）
        self.draw_live_fx_btn(k, row.gift, "礼", lr.gift_fx, in_r(row.gift));
        // 音量（点击静音切换）
        {
            let v = row.vol;
            let vcx = v.0 + v.2 * 0.5;
            let vcy = v.1 + v.3 * 0.5;
            if in_r(v) {
                self.fill_circle(vcx, vcy, 22.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.14));
            }
            // 喇叭本体 + 声波/静音叉（单用 volume_waves 只有两条弧线，参考稿是完整喇叭图标）
            self.icon(&self.icons.volume, vcx - 13.0 * k, vcy - 13.0 * k, 26.0 * k, &self.pal.text, 1.9);
            if model.muted || model.volume <= 0.001 {
                self.icon(&self.icons.mute_x, vcx - 13.0 * k, vcy - 13.0 * k, 26.0 * k, &self.pal.text, 1.9);
            } else if model.volume > 0.5 {
                self.icon(&self.icons.volume_waves, vcx - 13.0 * k, vcy - 13.0 * k, 26.0 * k, &self.pal.text, 1.9);
            }
        }
        // 小窗（画中画）
        {
            let p = row.pip;
            let pcx2 = p.0 + p.2 * 0.5;
            let pcy2 = p.1 + p.3 * 0.5;
            if in_r(p) {
                self.fill_circle(pcx2, pcy2, 22.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.14));
            }
            let ox = pcx2 - 12.0 * k;
            let oy = pcy2 - 10.0 * k;
            let orect = d2d::D2D1_ROUNDED_RECT {
                rect: d2dc::D2D_RECT_F { left: ox + 0.9 * k, top: oy + 0.9 * k, right: ox + 23.1 * k, bottom: oy + 19.1 * k },
                radiusX: 3.0 * k,
                radiusY: 3.0 * k,
            };
            let _ = self.ctx.DrawRoundedRectangle(&orect, &self.pal.text, 1.8 * k, None);
            self.fill_rr(ox + 11.0 * k, oy + 9.4 * k, 9.6 * k, 7.2 * k, 1.4 * k, &self.pal.text);
        }
        // 网页全屏（圆角框 + 对角展开箭头；收起侧栏铺满整窗，折叠态高亮）
        {
            let wb = row.webfs;
            let wcx = wb.0 + wb.2 * 0.5;
            let wcy = wb.1 + wb.3 * 0.5;
            if in_r(wb) {
                self.fill_circle(wcx, wcy, 22.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.14));
            }
            let col = if !panel_open { solid(&self.ctx, 1.0, 0.35, 0.52, 0.98) } else { self.pal.text.clone() };
            let ox = wcx - 12.0 * k;
            let oy = wcy - 10.0 * k;
            let orect = d2d::D2D1_ROUNDED_RECT {
                rect: d2dc::D2D_RECT_F { left: ox + 0.9 * k, top: oy + 0.9 * k, right: ox + 23.1 * k, bottom: oy + 19.1 * k },
                radiusX: 3.0 * k,
                radiusY: 3.0 * k,
            };
            let _ = self.ctx.DrawRoundedRectangle(&orect, &col, 1.8 * k, None);
            let pt = |a: f32, b: f32| d2dc::D2D_POINT_2F { x: ox + a * k, y: oy + b * k };
            let _ = self.ctx.DrawLine(pt(5.0, 5.0), pt(10.5, 10.5), &col, 1.8 * k, &st);
            let _ = self.ctx.DrawLine(pt(10.5, 10.5), pt(6.6, 10.5), &col, 1.8 * k, &st);
            let _ = self.ctx.DrawLine(pt(10.5, 10.5), pt(10.5, 6.6), &col, 1.8 * k, &st);
            let _ = self.ctx.DrawLine(pt(18.0, 14.0), pt(12.5, 8.5), &col, 1.8 * k, &st);
            let _ = self.ctx.DrawLine(pt(12.5, 8.5), pt(16.4, 8.5), &col, 1.8 * k, &st);
            let _ = self.ctx.DrawLine(pt(12.5, 8.5), pt(12.5, 12.4), &col, 1.8 * k, &st);
        }
        // 全屏
        {
            let f = row.fs;
            let fcx = f.0 + f.2 * 0.5;
            let fcy = f.1 + f.3 * 0.5;
            if in_r(f) {
                self.fill_circle(fcx, fcy, 22.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.14));
            }
            let fs_icon = if model.fullscreen && !model.mini { &self.icons.fs_exit } else { &self.icons.fs_enter };
            self.icon(fs_icon, fcx - 12.0 * k, fcy - 12.0 * k, 24.0 * k, &self.pal.text, 1.8);
        }
        // 切换直播胶囊
        if lr.total > 1 {
            let (up, down) = live_nav_rects(cw, ch, panel_open);
            let cx = up.0 + up.2 * 0.5;
            let cy = up.1 + 46.0 * k;
            self.fill_rr(cx - 20.0 * k, cy - 48.0 * k, 40.0 * k, 96.0 * k, 20.0 * k, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.34));
            let uh = in_r(up);
            let dh = in_r(down);
            self.icon(&self.icons.chev_up, cx - 12.0 * k, cy - 38.0 * k, 24.0 * k, if uh { &self.pal.text } else { &self.pal.sub }, 2.0);
            self.icon(&self.icons.chev_down, cx - 12.0 * k, cy + 14.0 * k, 24.0 * k, if dh { &self.pal.text } else { &self.pal.sub }, 2.0);
        }
        } // cf
        // 加载/错误提示
        let tip = if lr.loading {
            Some("直播间加载中…".to_string())
        } else if let Some(e) = lr.error {
            Some(e.to_string())
        } else {
            lr.player_error.map(|e| e.to_string())
        };
        if let Some(t) = tip {
            let em = fit_text(&t, (video_right - 80.0 * k).max(120.0), 17.0 * k);
            self.text(&em, 17.0 * k, 400, 1, 1, false, 0.0, ch * 0.42, video_right, 36.0 * k, &self.pal.text);
        }
        // ── 右侧固定侧栏：在线观众 + Top3 席位 + 互动消息 + 输入框（可折叠）──
        if panel_open {
            let (px, _py, pw, ph) = live_panel_rect(cw, ch);
            let tbh = LIVE_TOP_BLOCK_H * k;
            self.fill_r(px, 0.0, pw, ph, &solid(&self.ctx, 0.145, 0.149, 0.196, 1.0));
            self.fill_r(px, 0.0, 1.0, ph, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.035));
            // 顶部浅色块（底部圆角）
            self.fill_rr(px, -18.0 * k, pw, tbh + 18.0 * k, 18.0 * k, &solid(&self.ctx, 0.200, 0.204, 0.247, 1.0));
            // 标题行：折叠侧栏图标（≡ + →，箭头向右表示把侧栏收到右边）+ 在线观众 · N + ?
            let tg = live_panel_toggle_rect(cw);
            let tg_hot = in_r(tg);
            if tg_hot {
                self.fill_rr(tg.0, tg.1, tg.2, tg.3, 8.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.12));
            }
            {
                let tcx = tg.0 + tg.2 * 0.5;
                let tcy = tg.1 + tg.3 * 0.5;
                let tcol = solid(&self.ctx, 1.0, 1.0, 1.0, 0.86);
                let pt = |a: f32, b: f32| d2dc::D2D_POINT_2F { x: tcx + a * k, y: tcy + b * k };
                // 三条横线在左（≡）
                for (j, lw) in [11.0f32, 8.0, 11.0].iter().enumerate() {
                    self.fill_rr(tcx - 12.0 * k, tcy - 6.6 * k + j as f32 * 5.0 * k, lw * k, 2.2 * k, 1.1 * k, &tcol);
                }
                // 右箭头（折叠 = 侧栏向右收起）
                let _ = self.ctx.DrawLine(pt(-0.6, 0.0), pt(8.0, 0.0), &tcol, 1.8 * k, &st);
                let _ = self.ctx.DrawLine(pt(4.4, -3.8), pt(8.2, 0.0), &tcol, 1.8 * k, &st);
                let _ = self.ctx.DrawLine(pt(4.4, 3.8), pt(8.2, 0.0), &tcol, 1.8 * k, &st);
            }
            let head = if lr.online > 0 { format!("在线观众 · {}", lr.online) } else { "在线观众".to_string() };
            let hx = live_panel_head_x(cw);
            self.text(&head, 19.0 * k, 500, 0, 1, false, hx, 14.0 * k, (pw - 56.0 * k - 66.0 * k).max(60.0 * k), 36.0 * k, &self.pal.text);
            let hw = est_text_w(&head, 19.0 * k);
            let qx = hx + hw + 17.0 * k;
            if qx + 10.0 * k < px + pw - 62.0 * k {
                self.stroke_circle(qx, 32.0 * k, 9.2 * k, 1.2 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.42));
                self.text("?", 12.0 * k, 600, 1, 1, false, qx - 9.0 * k, 24.0 * k, 18.0 * k, 16.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.55));
            }
            // 三个 Tab
            let tab1 = match lr.rank_counts[0] {
                Some(n) => format!("1000贡献用户({})", n),
                None => "1000贡献用户(0)".to_string(),
            };
            let tab2 = match lr.rank_counts[1] {
                Some(n) => format!("高等级用户({})", n),
                None => "高等级用户".to_string(),
            };
            let tabs: [&str; 3] = ["全部", tab1.as_str(), tab2.as_str()];
            for (i, t) in tabs.iter().enumerate() {
                let r = live_tab_rect(cw, i);
                let sel = lr.panel_tab == i as u8;
                let hot = in_r(r);
                let bg = if sel {
                    solid(&self.ctx, 0.29, 0.294, 0.353, 1.0)
                } else if hot {
                    solid(&self.ctx, 0.265, 0.27, 0.325, 1.0)
                } else {
                    solid(&self.ctx, 0.235, 0.24, 0.295, 1.0)
                };
                self.fill_rr(r.0, r.1, r.2, r.3, 9.0 * k, &bg);
                let tcol = if sel { self.pal.text.clone() } else { solid(&self.ctx, 1.0, 1.0, 1.0, 0.80) };
                let tf = fit_text(t, r.2 - 12.0 * k, 14.5 * k);
                self.text(&tf, 14.5 * k, if sel { 600 } else { 400 }, 1, 1, false, r.0, r.1, r.2, r.3, &tcol);
            }
            // Top3 席位
            let seats: Vec<&LiveRankUi> = lr.ranks.iter().filter(|r| r.group.is_empty() && !r.nickname.is_empty()).collect();
            if !seats.is_empty() {
                for i in 0..3 {
                    if let Some(rk) = seats.get(i) {
                        let r = live_rank_seat_rect(cw, i);
                        self.draw_live_seat(k, r.0, r.1, r.2, r.3, rk);
                    }
                }
            } else if lr.rank_msg.is_none() {
                self.text("暂无观众榜单数据", 16.0 * k, 400, 1, 1, false, px, 150.0 * k, pw, 32.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.42));
            }
            // 消息 / 分榜列表区
            let ir = live_input_rect(cw, ch);
            let hr = live_hide_enter_rect(cw, ch);
            let list_x = px + 22.0 * k;
            let list_w = (pw - 44.0 * k).max(60.0);
            let list_top = tbh + 10.0 * k;
            let list_bot = (hr.1 - 6.0 * k).max(list_top + 30.0 * k);
            if lr.panel_tab == 0 {
                let sc = live_chat_font_scale(lr.chat_font);
                let fsize = 16.0 * k * sc;
                let line_h = 23.0 * k * sc;
                let msg_gap = 11.0 * k * sc; // 标准档单行总占位 34k；更大档按 1.32× 等比放大
                // 对齐官方 PC 端：全部页消息区 = 聊天流（顶部对齐、新消息向下追加）。
                // 1.1.12：昵称后补全角冒号，不再用省略号截断任意一边；「昵称：正文」按当前侧栏宽度逐字换行。
                // 滚动模型：全部消息（最多 LIVE_CHAT_KEEP 条）从顶部起顺序排版，total_h 决定可滚动范围；
                // chat_follow=true 时视口贴底跟随最新消息，上滚后以 chat_scroll（内容顶部偏移）锚定阅读位置，
                // 新消息追加在底部不会把正在看的旧评论顶走；右侧显示滚动条（拖滑块 / 滚轮 / 点轨道翻页）。
                if lr.chats.is_empty() {
                    let hint = if lr.connected { "欢迎来到直播间，文明发言" } else { "弹幕连接中…" };
                    self.text(hint, fsize, 400, 0, 1, false, list_x, list_top, list_w, 30.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.40));
                } else {
                    let mut blocks: Vec<(String, usize, Vec<(usize, usize)>, f32)> = Vec::with_capacity(lr.chats.len());
                    let mut total_h = 0.0f32;
                    for c in lr.chats.iter() {
                        let (s, prefix, lines) = live_chat_wrap(c.user, c.text, fsize, list_w);
                        let bh = lines.len() as f32 * line_h + msg_gap;
                        blocks.push((s, prefix, lines, total_h));
                        total_h += bh;
                    }
                    let geom = live_chat_scroll_geom_from(cw, ch, total_h, lr.chat_font, lr.chat_scroll, lr.chat_follow);
                    let y0 = geom.y0;
                    let vis_top = y0;
                    let vis_bot = y0 + geom.view_h;
                    let user_brush = solid(&self.ctx, 0.44, 0.82, 1.0, 0.96);
                    let text_brush = solid(&self.ctx, 1.0, 1.0, 1.0, 0.93);
                    let _ = self.ctx.PushAxisAlignedClip(
                        &d2dc::D2D_RECT_F { left: geom.list_x, top: geom.list_top, right: geom.list_x + geom.list_w, bottom: geom.list_bot },
                        d2d::D2D1_ANTIALIAS_MODE_ALIASED,
                    );
                    for (s, prefix, lines, top) in &blocks {
                        let bh = lines.len() as f32 * line_h + msg_gap;
                        if *top + bh < vis_top - 0.5 || *top > vis_bot + 0.5 {
                            continue;
                        }
                        let chars: Vec<char> = s.chars().collect();
                        for (li, (ls, le)) in lines.iter().enumerate() {
                            let ly = geom.list_top + (*top - y0) + li as f32 * line_h;
                            if ly + line_h < geom.list_top - 0.5 || ly > geom.list_bot + 0.5 {
                                continue;
                            }
                            let mut seg = *ls;
                            let mut x = geom.list_x;
                            while seg < *le {
                                let is_user = seg < *prefix;
                                let end = if is_user { (*le).min(*prefix) } else { *le };
                                if end > seg {
                                    let part: String = chars[seg..end].iter().collect();
                                    let (col, weight) = if is_user { (&user_brush, 500) } else { (&text_brush, 400) };
                                    let w_rem = (geom.list_w - (x - geom.list_x)).max(1.0);
                                    self.text(&part, fsize, weight, 0, 1, false, x, ly, w_rem, line_h, col);
                                    x += self.measure_text_w(&part, fsize, weight);
                                }
                                seg = end;
                            }
                        }
                    }
                    let _ = self.ctx.PopAxisAlignedClip();
                    // 滚动条：内容超出可视区时显示；滑块高亮（悬停或拖拽中）
                    if geom.scrollable() {
                        let sb_hot = lr.chat_scroll_dragging
                            || model.mouse.map(|(mx, my)| geom.scrollbar_hit(mx, my).is_some()).unwrap_or(false);
                        let tr = geom.track;
                        self.fill_rr(tr.0, tr.1, tr.2, tr.3, tr.2 * 0.5, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.10));
                        let th = geom.thumb;
                        self.fill_rr(th.0, th.1, th.2, th.3, th.2 * 0.5, &solid(&self.ctx, 1.0, 1.0, 1.0, if sb_hot { 0.72 } else { 0.44 }));
                    }
                }
            } else if let Some(msg) = lr.rank_msg {
                let fm = fit_text(msg, list_w, 16.0 * k);
                self.text(&fm, 16.0 * k, 400, 1, 1, true, list_x, list_top + 30.0 * k, list_w, 60.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.45));
            } else {
                // 分榜：Top3 已在上方浅色块展示，剩余席位及分组标题在列表区继续展示
                let mut y = list_top;
                let mut seat_idx = 0usize;
                let mut any = false;
                let grp_h = 40.0 * k;
                let row_h = 56.0 * k;
                for rk in lr.ranks.iter() {
                    if !rk.group.is_empty() {
                        if seat_idx >= 3 {
                            if y + grp_h > list_bot {
                                break;
                            }
                            self.fill_rr(list_x, y + 3.0 * k, list_w, grp_h - 6.0 * k, 8.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
                            let g = fit_text(rk.group, list_w - 84.0 * k, 14.5 * k);
                            self.text(&g, 14.5 * k, 600, 0, 1, false, list_x + 10.0 * k, y + 3.0 * k, list_w - 76.0 * k, grp_h - 6.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.72));
                            let cnt = format!("{}人", rk.group_count);
                            self.text(&cnt, 13.5 * k, 400, 2, 1, false, list_x + 4.0 * k, y + 3.0 * k, list_w - 14.0 * k, grp_h - 6.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.45));
                            y += grp_h;
                        }
                        continue;
                    }
                    if rk.nickname.is_empty() {
                        continue;
                    }
                    if seat_idx < 3 {
                        seat_idx += 1;
                        continue;
                    }
                    seat_idx += 1;
                    if y + row_h > list_bot {
                        break;
                    }
                    self.draw_live_seat(k, list_x, y, list_w, row_h, rk);
                    any = true;
                    y += row_h;
                }
                if !any && seats.len() <= 3 {
                    self.text("暂无更多榜单数据", 16.0 * k, 400, 1, 1, false, list_x, list_top + 30.0 * k, list_w, 30.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.38));
                }
            }
            // 悬停「在线观众」标题行 → 在 Top3 下方展开完整观众名单浮层（对齐官方 PC 端：第 4 名起「- 头像 昵称 等级」行，
            // 行悬停高亮，鼠标移开即收起）；仅「全部」页生效（分榜页列表区本身就是名单）。
            if lr.panel_tab == 0 && in_r((px + 6.0 * k, 8.0 * k, pw - 96.0 * k, 40.0 * k)) {
                let roster: Vec<&LiveRankUi> = seats.iter().skip(3).copied().collect();
                if !roster.is_empty() {
                    let row_h = 34.0 * k;
                    let cap = (((list_bot - tbh - 14.0 * k) / row_h).floor() as usize).max(1);
                    let n = roster.len().min(cap);
                    let oy = tbh + 4.0 * k;
                    let oh = n as f32 * row_h + 10.0 * k;
                    self.fill_rr(px + 8.0 * k, oy, pw - 16.0 * k, oh, 12.0 * k, &solid(&self.ctx, 0.170, 0.174, 0.220, 0.985));
                    for i in 0..n {
                        let ry = oy + 5.0 * k + i as f32 * row_h;
                        let rx = px + 16.0 * k;
                        let rw = pw - 32.0 * k;
                        if in_r((rx, ry, rw, row_h)) {
                            self.fill_rr(rx, ry + 1.0 * k, rw, row_h - 2.0 * k, 8.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.07));
                        }
                        self.draw_live_roster_row(k, rx, ry, rw, row_h, roster[i]);
                    }
                }
            }
            // 底部开关：屏蔽「昵称 来了」进场消息（位于输入框上方，开启后评论流不显示进场消息）
            {
                let h_hot = in_r(hr);
                if h_hot || lr.hide_enter {
                    self.fill_rr(hr.0, hr.1, hr.2, hr.3, 8.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, if h_hot { 0.09 } else { 0.05 }));
                }
                let sw_w = 32.0 * k;
                let sw_h = 18.0 * k;
                let sw_x = hr.0 + 8.0 * k;
                let sw_y = hr.1 + (hr.3 - sw_h) * 0.5;
                let track = if lr.hide_enter {
                    solid(&self.ctx, 0.996, 0.173, 0.333, 1.0)
                } else {
                    solid(&self.ctx, 1.0, 1.0, 1.0, 0.22)
                };
                self.fill_rr(sw_x, sw_y, sw_w, sw_h, sw_h * 0.5, &track);
                let knob_cx = if lr.hide_enter { sw_x + sw_w - 9.0 * k } else { sw_x + 9.0 * k };
                self.fill_circle(knob_cx, sw_y + sw_h * 0.5, 6.5 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.96));
                let lcol = if lr.hide_enter {
                    solid(&self.ctx, 1.0, 1.0, 1.0, 0.92)
                } else {
                    solid(&self.ctx, 1.0, 1.0, 1.0, 0.66)
                };
                self.text("屏蔽「来了」进场消息", 14.0 * k, 500, 0, 1, false, hr.0 + 50.0 * k, hr.1, (hr.2 - 58.0 * k).max(40.0), hr.3, &lcol);
            }
            // 输入框（与大家互动一下... + 表情 + 发送）
            let in_hot = in_r(ir);
            let in_bg = if lr.input_focus {
                solid(&self.ctx, 0.30, 0.305, 0.35, 1.0)
            } else if in_hot {
                solid(&self.ctx, 0.275, 0.28, 0.325, 1.0)
            } else {
                solid(&self.ctx, 0.255, 0.259, 0.298, 1.0)
            };
            self.fill_rr(ir.0, ir.1, ir.2, ir.3, 14.0 * k, &in_bg);
            if lr.input_focus {
                let edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.45);
                let rrb = d2d::D2D1_ROUNDED_RECT {
                    rect: d2dc::D2D_RECT_F { left: ir.0 + 0.8 * k, top: ir.1 + 0.8 * k, right: ir.0 + ir.2 - 0.8 * k, bottom: ir.1 + ir.3 - 0.8 * k },
                    radiusX: 14.0 * k,
                    radiusY: 14.0 * k,
                };
                let _ = self.ctx.DrawRoundedRectangle(&rrb, &edge, 1.5 * k, None);
            }
            let tx = ir.0 + 16.0 * k;
            let text_w = (ir.2 - 16.0 * k - 112.0 * k).max(30.0 * k);
            if lr.input.is_empty() && !lr.input_focus {
                self.text("与大家互动一下...", 17.0 * k, 400, 0, 1, false, tx, ir.1, text_w, ir.3, &solid(&self.ctx, 0.58, 0.60, 0.64, 1.0));
            } else {
                self.draw_input_field(InputFieldId::LiveInput, lr.input, 17.0 * k, tx, ir.1, text_w - 4.0 * k, ir.3, lr.input_focus, model.ime_for(InputFieldId::LiveInput), model.caret_on);
            }
            // 表情 icon
            let er = live_emoji_rect(cw, ch);
            let ecx = er.0 + er.2 * 0.5;
            let ecy = er.1 + er.3 * 0.5;
            if in_r(er) {
                self.fill_circle(ecx, ecy, 20.0 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.10));
            }
            let ecol = solid(&self.ctx, 1.0, 1.0, 1.0, 0.64);
            self.stroke_circle(ecx, ecy, 13.5 * k, 1.8 * k, &ecol);
            self.fill_circle(ecx - 4.6 * k, ecy - 3.2 * k, 1.9 * k, &ecol);
            self.fill_circle(ecx + 4.6 * k, ecy - 3.2 * k, 1.9 * k, &ecol);
            self.fill_rr(ecx - 5.0 * k, ecy + 3.4 * k, 10.0 * k, 2.2 * k, 1.1 * k, &ecol);
            // 发送圆钮（↑）
            let snd = live_send_rect(cw, ch);
            let scx = snd.0 + snd.2 * 0.5;
            let scy = snd.1 + snd.3 * 0.5;
            let can_send = !lr.input.trim().is_empty();
            let s_bg = if can_send { solid(&self.ctx, 0.996, 0.173, 0.333, 1.0) } else { solid(&self.ctx, 0.48, 0.485, 0.53, 1.0) };
            self.fill_circle(scx, scy, 17.0 * k, &s_bg);
            self.fill_rr(scx - 1.2 * k, scy - 6.8 * k, 2.4 * k, 12.4 * k, 1.2 * k, &self.pal.text);
            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: scx - 5.2 * k, y: scy - 1.6 * k }, d2dc::D2D_POINT_2F { x: scx, y: scy - 6.6 * k }, &self.pal.text, 2.1 * k, &st);
            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: scx + 5.2 * k, y: scy - 1.6 * k }, d2dc::D2D_POINT_2F { x: scx, y: scy - 6.6 * k }, &self.pal.text, 2.1 * k, &st);
            // 侧栏左缘拉伸手柄（悬停/拖拽高亮，拖拽时显示当前宽度）
            self.draw_live_resize_handle(model, cw, ch, px, pw, ph);
        } else {
            // ── 侧栏折叠态：右上角胶囊「展开侧栏图标 + Top3 头像 + 在线人数」（对齐官方；全屏时贴右缘）──
            let er = live_panel_expand_rect_ex(cw, model.fullscreen && !model.mini);
            let ehot = in_r(er);
            self.fill_rr(er.0, er.1, er.2, er.3, er.3 * 0.5, &solid(&self.ctx, 0.05, 0.055, 0.08, if ehot { 0.88 } else { 0.70 }));
            let iy = er.1 + er.3 * 0.5;
            let ix = er.0 + 16.0 * k;
            let ic = solid(&self.ctx, 1.0, 1.0, 1.0, 0.92);
            let ipt = |a: f32, b: f32| d2dc::D2D_POINT_2F { x: ix + a * k, y: iy + b * k };
            // 左箭头
            let _ = self.ctx.DrawLine(ipt(0.0, 0.0), ipt(11.0, 0.0), &ic, 1.8 * k, &st);
            let _ = self.ctx.DrawLine(ipt(4.6, -3.8), ipt(0.0, 0.0), &ic, 1.8 * k, &st);
            let _ = self.ctx.DrawLine(ipt(4.6, 3.8), ipt(0.0, 0.0), &ic, 1.8 * k, &st);
            // 三条横线
            for j in 0..3 {
                self.fill_rr(ix + 14.0 * k, iy - 6.6 * k + j as f32 * 5.0 * k, 11.0 * k, 2.2 * k, 1.1 * k, &ic);
            }
            // Top3 观众头像
            let e_seats: Vec<&LiveRankUi> = lr.ranks.iter().filter(|r| r.group.is_empty() && !r.nickname.is_empty()).collect();
            let mut ax = er.0 + 56.0 * k;
            let acy = iy;
            for rk in e_seats.iter().take(3) {
                let (c_r, c_g, c_b) = live_avatar_rgb(rk.nickname);
                self.stroke_circle(ax, acy, 14.2 * k, 1.4 * k, &solid(&self.ctx, 0.05, 0.055, 0.08, 1.0));
                self.fill_circle(ax, acy, 13.2 * k, &solid(&self.ctx, c_r, c_g, c_b, 1.0));
                let initial: String = rk.nickname.chars().next().map(|c| c.to_string()).unwrap_or_default();
                self.text(&initial, 11.5 * k, 600, 1, 1, false, ax - 13.2 * k, acy - 13.2 * k, 26.4 * k, 26.4 * k, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.95));
                ax += 24.0 * k;
            }
            if lr.online > 0 {
                let cnt = format!("{}", lr.online);
                self.text(&cnt, 15.0 * k, 500, 2, 1, false, er.0 + 4.0 * k, er.1, er.2 - 16.0 * k, er.3, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.90));
            }
        }
        // 分享面板（v1.0.85 U07e：与视频分享面板同构——二维码 + 链接 + 复制链接 / 复制口令）
        if lr.share_open {
            let (sx, sy, sw, sh) = live_share_panel_rect(cw);
            self.fill_rr(sx, sy, sw, sh, 12.0, &solid(&self.ctx, 0.11, 0.12, 0.155, 0.98));
            let edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.08);
            let rr = d2d::D2D1_ROUNDED_RECT {
                rect: d2dc::D2D_RECT_F { left: sx + 0.5, top: sy + 0.5, right: sx + sw - 0.5, bottom: sy + sh - 0.5 },
                radiusX: 12.0,
                radiusY: 12.0,
            };
            let _ = self.ctx.DrawRoundedRectangle(&rr, &edge, 1.0, None);
            self.text("分享直播间", 14.0, 600, 0, 1, false, sx + 16.0, sy + 10.0, sw - 60.0, 24.0, &self.pal.text);
            let cr = live_share_close_rect(cw);
            let ccx = cr.0 + cr.2 * 0.5;
            let ccy = cr.1 + cr.3 * 0.5;
            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ccx - 5.0, y: ccy - 5.0 }, d2dc::D2D_POINT_2F { x: ccx + 5.0, y: ccy + 5.0 }, &self.pal.sub, 1.5, &st);
            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ccx + 5.0, y: ccy - 5.0 }, d2dc::D2D_POINT_2F { x: ccx - 5.0, y: ccy + 5.0 }, &self.pal.sub, 1.5, &st);
            // 二维码（本地 QR 矩阵，白底 + 10px 静区）
            let (qx, qy, qs, _) = live_share_qr_rect(cw);
            self.fill_rr(qx - 8.0, qy - 8.0, qs + 16.0, qs + 16.0, 10.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 1.0));
            if let Some((n, modules)) = lr.share_qr {
                let n = n.max(1);
                if modules.len() >= n * n {
                    let cell = qs / n as f32;
                    let black = solid(&self.ctx, 0.0, 0.0, 0.0, 1.0);
                    for row in 0..n {
                        let mut col = 0usize;
                        while col < n {
                            if modules[row * n + col] {
                                let start = col;
                                while col < n && modules[row * n + col] {
                                    col += 1;
                                }
                                self.fill_r(qx + start as f32 * cell, qy + row as f32 * cell, (col - start) as f32 * cell, cell, &black);
                            } else {
                                col += 1;
                            }
                        }
                    }
                }
            } else {
                self.text("二维码生成中…", 12.5, 400, 1, 1, false, qx, qy, qs, qs, &self.pal.weak);
            }
            let link = fit_text(lr.share_url, sw - 40.0, 12.0);
            self.text(&link, 12.0, 400, 1, 1, false, sx + 20.0, qy + qs + 14.0, sw - 40.0, 20.0, &self.pal.sub);
            for (r, label, primary) in [
                (live_share_copy_rect(cw), "复制链接", true),
                (live_share_token_rect(cw), "复制口令", false),
            ] {
                let hot = in_r(r);
                if primary {
                    let bg = if hot { solid(&self.ctx, 0.89, 0.17, 0.33, 1.0) } else { solid(&self.ctx, 0.996, 0.173, 0.333, 1.0) };
                    self.fill_rr(r.0, r.1, r.2, r.3, 18.0, &bg);
                } else {
                    self.fill_rr(r.0, r.1, r.2, r.3, 18.0, &self.pal.input);
                }
                self.text(label, 13.0, 600, 1, 1, false, r.0, r.1, r.2, r.3, &self.pal.text);
            }
        }
        // 窗口按钮（最小化/最大化/关闭）保持在最上层：直播间同样可关窗/最大化；全屏态没有窗口按钮。
        if !(model.fullscreen && !model.mini) {
            self.draw_window_buttons(model, cw);
        }
        // 底部控制行功能键悬停名称气泡（清晰度 / 评论区字号 / 弹幕 / 礼物特效 / 音量 / 小窗 / 网页全屏 / 全屏）
        if self.hov_t >= 0.985 && self.hov_target > 0.5 && model.ctx_menu.is_none() && !lr.share_open {
            if let Some((mx, my)) = model.mouse {
                let label: Option<String> = match self.hov_hit {
                    UiHit::LiveQuality => Some("清晰度".to_string()),
                    UiHit::LiveFontSize => Some(format!("评论区字号：{}", live_chat_font_label(lr.chat_font))),
                    UiHit::DanmakuToggle => Some(if model.danmaku_on { "关闭弹幕" } else { "开启弹幕" }.to_string()),
                    UiHit::LiveGiftFx => Some(if lr.gift_fx { "关闭礼物特效" } else { "开启礼物特效" }.to_string()),
                    UiHit::VolumeIcon => Some(if model.muted || model.volume <= 0.001 { "取消静音" } else { "静音" }.to_string()),
                    UiHit::Pip => Some("小窗播放".to_string()),
                    UiHit::LiveWebFull => Some(if lr.panel_open { "网页全屏" } else { "退出网页全屏" }.to_string()),
                    UiHit::Fullscreen => Some(if model.fullscreen && !model.mini { "退出全屏" } else { "全屏" }.to_string()),
                    _ => None,
                };
                if let Some(label) = label {
                    let ts = 13.0 * k.max(0.9);
                    let th = 28.0 * k.max(0.9);
                    let tw = est_text_w(&label, ts) + 20.0 * k;
                    let bx = (mx - tw * 0.5).clamp(4.0, (cw - tw - 4.0).max(4.0));
                    let by = if my > ch - 150.0 * k { (my - th - 16.0 * k).max(4.0) } else { (my + 18.0 * k).min(ch - th - 4.0) };
                    self.fill_rr(bx, by, tw, th, 6.0 * k, &solid(&self.ctx, 0.10, 0.11, 0.14, 0.96));
                    self.text(&label, ts, 500, 0, 1, false, bx + 10.0 * k, by, tw - 10.0 * k, th, &self.pal.text);
                }
            }
        }
        if let Some(t) = model.toast {
            let tw = est_text_w(t, 14.0) + 36.0;
            let tx = (cw - tw) * 0.5;
            let ty = (ch - 144.0).max(20.0);
            self.fill_rr(tx, ty, tw, 36.0, 8.0, &self.pal.input);
            self.text(t, 14.0, 400, 1, 1, false, tx, ty, tw, 36.0, &self.pal.text);
        }
    }
    /// 1.0.13: 关注 nav hover popover — 紧凑版，最多显示 5 个主播，滚轮真实滚动。
    unsafe fn draw_follow_live_popover(&self, model: &UiModel, cw: f32, ch: f32, full: bool) {
        let nav_lay = nav_layout(model.fullscreen, model.browse_page == BROWSE_SEARCH, model.immersive, model.nav_drawer_open, model.search_drawer_open, model.search_drawer_x);
        if full
            || nav_lay == NavLayout::Hidden
            || model.mini
            || model.login_modal
            || model.help_open
            || model.share_open
            || model.ctx_menu.is_some()
            || model.mine_open
            || model.settings_open
            || model.dm_menu_open
            || model.live_room.open
            || !model.follow_live_open
            || model.follow_live.is_empty()
        {
            return;
        }
        let count = model.follow_live.len();
        let (x, y, w, h) = follow_live_panel_rect(cw, ch, count, nav_lay);
        let _ = self.ctx.PushAxisAlignedClip(
            &d2dc::D2D_RECT_F { left: x.max(0.0), top: y.max(0.0), right: (x + w).min(cw), bottom: (y + h).min(ch) },
            d2d::D2D1_ANTIALIAS_MODE_ALIASED,
        );
        self.fill_rr(x - 1.0, y + 2.0, w + 2.0, h, 13.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.35));
        let bg = solid(&self.ctx, 30.0 / 255.0, 31.0 / 255.0, 38.0 / 255.0, 0.99);
        self.fill_rr(x, y, w, h, 11.0, &bg);
        self.fill_rr(x + 0.5, y + 0.5, w - 1.0, h - 1.0, 11.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
        let red = solid(&self.ctx, 254.0 / 255.0, 44.0 / 255.0, 85.0 / 255.0, 1.0);
        let pink = solid(&self.ctx, 1.0, 0.44, 0.56, 1.0);
        let vis = count.min(FOLLOW_LIVE_VISIBLE);
        let scroll = model.follow_live_scroll.clamp(0.0, follow_live_max_scroll(count));
        let (rx0, ry0, rw, rh0) = follow_live_row_rect(cw, ch, count, 0, nav_lay);
        let start = (scroll / FOLLOW_LIVE_ROW_H).floor() as usize;
        let frac = scroll - start as f32 * FOLLOW_LIVE_ROW_H;
        let band_top = ry0;
        let band_bot = ry0 + vis as f32 * FOLLOW_LIVE_ROW_H;
        for slot in 0..=(vis) {
            let idx = start + slot;
            if idx >= count {
                break;
            }
            let ry = ry0 - frac + slot as f32 * FOLLOW_LIVE_ROW_H;
            if ry + rh0 < band_top || ry > band_bot {
                continue;
            }
            if matches!(self.hov_hit, UiHit::FollowLiveRow(k) if k == idx) {
                self.fill_rr(rx0, ry, rw, rh0, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.075));
            }
            let lv = &model.follow_live[idx];
            let acx = rx0 + 8.0 + 17.0;
            let acy = ry + rh0 * 0.5 + 2.5;
            self.fill_circle(acx, acy, 18.0, &red);
            self.fill_circle(acx, acy, 16.0, &bg);
            self.draw_avatar(&lv.avatar, &lv.nickname, acx, acy, 14.6);
            let bw = 28.0;
            let bx = acx - bw * 0.5;
            let byb = acy - 21.5;
            self.fill_rr(bx, byb, bw, 12.5, 4.0, &red);
            self.text("直播", 8.0, 600, 1, 1, false, bx, byb, bw, 12.5, &self.pal.text);
            let tx = rx0 + 47.0;
            let tw = rw - 55.0;
            let has_badge = !lv.badge.is_empty();
            let ny = if has_badge { ry + 5.0 } else { ry + 14.0 };
            let mut it = lv.nickname.chars();
            let head: String = it.by_ref().take(5).collect();
            let nick_raw = if it.next().is_some() { format!("{}…", head) } else { head };
            let nick = fit_text(&nick_raw, tw, 13.5);
            self.text(&nick, 13.5, 500, 0, 1, false, tx, ny, tw, 19.0, &self.pal.text);
            if has_badge {
                let label = fit_text(&lv.badge, tw - 20.0, 10.0);
                let bw2 = (est_text_w(&label, 10.0) + 18.0).min(tw);
                let by2 = ry + 25.0;
                self.fill_rr(tx, by2, bw2, 16.0, 4.0, &solid(&self.ctx, 254.0 / 255.0, 44.0 / 255.0, 85.0 / 255.0, 0.18));
                self.fill_circle(tx + 8.0, by2 + 8.0, 2.0, &pink);
                self.text(&label, 9.5, 500, 0, 1, false, tx + 13.0, by2, (bw2 - 15.0).max(10.0), 16.0, &pink);
            }
        }
        if count > FOLLOW_LIVE_VISIBLE {
            let max_s = follow_live_max_scroll(count).max(1.0);
            let track_x = x + w - 6.5;
            let track_y = y + 10.0;
            let track_h = (h - 20.0).max(20.0);
            let thumb_h = (track_h * vis as f32 / count as f32).max(22.0);
            let thumb_y = track_y + (track_h - thumb_h) * (scroll / max_s).clamp(0.0, 1.0);
            self.fill_rr(track_x, track_y, 3.0, track_h, 1.5, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.08));
            self.fill_rr(track_x, thumb_y, 3.0, thumb_h, 1.5, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.32));
        }
        let _ = self.ctx.PopAxisAlignedClip();
    }
    /// D9：左侧导航列表（图标/文字/分隔线/底部设置与帮助），供主界面左导航、沉浸页抽屉与搜索页抽屉复用。
    /// `ox` 为水平偏移（搜索页抽屉滑入）；`drawer_mode` = 沉浸页抽屉几何（drawer_item_rect，不画分隔线与底部图标）。
    unsafe fn draw_nav_list(&self, model: &UiModel, ch: f32, ox: f32, drawer_mode: bool) {
                // v1.0.89：导航栏文字使用独立字号档位
                let _fg_nav = font_scope(model.font_nav_level);
                for i in 0..7 {
                    if i == 2 {
                        continue;
                    }
                    let (rx, y, w, h) = if drawer_mode { drawer_item_rect(i) } else { nav_item_rect(i) };
                    let x = rx + ox;
                    let selected = model.nav_sel == i;
                    if selected {
                        self.fill_rr(x, y, w, h, 10.0, &self.pal.pill);
                    } else if model.nav_hover == Some(i) {
                        self.fill_rr(x, y, w, h, 10.0, &self.pal.hover);
                    }
                    let col = if selected { &self.pal.text } else { &self.pal.sub };
                    let ix = x + 15.0;
                    let iy = y + h * 0.5 - 10.0;
                    match i {
                        0 => {
                            // 精选: official rounded smile-bag glyph.
                            let stroke: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
                            let body = d2d::D2D1_ROUNDED_RECT {
                                rect: d2dc::D2D_RECT_F { left: ix + 1.8, top: iy + 3.4, right: ix + 18.2, bottom: iy + 18.6 },
                                radiusX: 6.2, radiusY: 6.2,
                            };
                            let _ = self.ctx.DrawRoundedRectangle(&body, col, 1.55, &stroke);
                            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ix + 7.4, y: iy + 3.2 }, d2dc::D2D_POINT_2F { x: ix + 9.4, y: iy + 1.2 }, col, 1.55, &stroke);
                            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ix + 12.6, y: iy + 3.2 }, d2dc::D2D_POINT_2F { x: ix + 10.6, y: iy + 1.2 }, col, 1.55, &stroke);
                            self.fill_circle(ix + 7.6, iy + 10.0, 1.25, col);
                            self.fill_circle(ix + 12.4, iy + 10.0, 1.25, col);
                            let mut prev: Option<d2dc::D2D_POINT_2F> = None;
                            for k in 0..5 {
                                let t = (k as f32 / 4.0) * 2.0 - 1.0;
                                let px = ix + 10.0 + t * 3.0;
                                let py = iy + 12.2 + t * t * 2.0;
                                if let Some(pp) = prev { let _ = self.ctx.DrawLine(pp, d2dc::D2D_POINT_2F { x: px, y: py }, col, 1.4, &stroke); }
                                prev = Some(d2dc::D2D_POINT_2F { x: px, y: py });
                            }
                        }
                        1 => {
                            if selected {
                                self.icon_fill(&self.icons.sparkle, ix, iy, 20.0, col);
                            } else {
                                self.icon(&self.icons.sparkle, ix, iy, 20.0, col, 1.5);
                            }
                            // official tiny secondary dot at the sparkle's upper-right
                            self.fill_circle(ix + 16.6, iy + 3.4, 1.35, col);
                        }
                        2 => {
                            // AI抖音: four-leaf clover mark (diagonal petals).
                            let fx = ix + 10.0;
                            let fy = iy + 10.0;
                            for (ox, oy) in [(-3.0, -3.0), (3.0, -3.0), (-3.0, 3.0), (3.0, 3.0)] {
                                self.stroke_circle(fx + ox, fy + oy, 3.6, 1.45, col);
                            }
                            self.fill_circle(fx, fy, 1.2, col);
                        }
                        3 => {
                            // 关注: person outline with the official small check at the right.
                            self.icon(&self.icons.person, ix, iy, 20.0, col, 1.5);
                            let stroke: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
                            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ix + 14.2, y: iy + 10.4 }, d2dc::D2D_POINT_2F { x: ix + 16.4, y: iy + 12.6 }, col, 1.65, &stroke);
                            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ix + 16.4, y: iy + 12.6 }, d2dc::D2D_POINT_2F { x: ix + 19.8, y: iy + 7.8 }, col, 1.65, &stroke);
                            // 1.0.12: followed account currently live -> red-ringed avatar at nav right edge
                            if let Some(lv) = model.follow_live.first() {
                                let acx = x + w - 23.0;
                                let acy = y + h * 0.5;
                                let ring = solid(&self.ctx, 254.0 / 255.0, 44.0 / 255.0, 85.0 / 255.0, 1.0);
                                self.fill_circle(acx, acy, 14.0, &ring);
                                self.fill_circle(acx, acy, 11.5, &self.pal.bg0);
                                self.draw_avatar(&lv.avatar, &lv.nickname, acx, acy, 10.5);
                            }
                        }
                        5 => {
                            self.icon(&self.icons.person, ix, iy, 20.0, col, 1.5);
                        }
                        4 => {
                            self.icon(&self.icons.people, ix, iy, 20.0, col, 1.5);
                        }
                        _ => {
                            // 直播: TV outline with two rabbit-ear antennas.
                            let stroke: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
                            let tv = d2dc::D2D_RECT_F { left: ix + 3.2, top: iy + 6.4, right: ix + 16.8, bottom: iy + 17.6 };
                            let _ = self.ctx.DrawRoundedRectangle(
                                &d2d::D2D1_ROUNDED_RECT { rect: tv, radiusX: 3.2, radiusY: 3.2 },
                                col, 1.5, &stroke,
                            );
                            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ix + 7.4, y: iy + 6.4 }, d2dc::D2D_POINT_2F { x: ix + 5.4, y: iy + 2.6 }, col, 1.5, &stroke);
                            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ix + 12.6, y: iy + 6.4 }, d2dc::D2D_POINT_2F { x: ix + 14.6, y: iy + 2.6 }, col, 1.5, &stroke);
                            // three vertical signal bars inside the TV screen (official 直播 glyph)
                            for bx in [8.1f32, 10.0, 11.9] {
                                let hh = if (bx - 10.0).abs() < 0.2 { 5.4 } else { 3.8 };
                                let _ = self.ctx.DrawLine(
                                    d2dc::D2D_POINT_2F { x: ix + bx, y: iy + 14.6 },
                                    d2dc::D2D_POINT_2F { x: ix + bx, y: iy + 14.6 - hh },
                                    col, 1.45, &stroke,
                                );
                            }
                        }
                    }
                    let wt = if selected { 600 } else { 400 };
                    self.text(NAV_ITEMS[i], 15.0, wt, 0, 1, false, x + 46.0, y, w - 50.0, h, col);
                    if i == 1 && model.nav_hover == Some(1) {
                        // Refresh glyph only appears while hovering the recommend entry
                        // (normal/selected state shows just the 推荐 label).
                        let rx = x + w - 20.0;
                        let ry = y + h * 0.5;
                        let rot = if model.feed_refreshing { model.anim_s * 5.0 } else { 0.0 };
                        let r = 6.0f32;
                        let sweep = std::f32::consts::TAU * 0.78;
                        let start = rot - 0.55;
                        let nst: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
                        let mut prevp: Option<d2dc::D2D_POINT_2F> = None;
                        let segs = 20;
                        for k in 0..=segs {
                            let t = k as f32 / segs as f32;
                            let a = start + sweep * t;
                            let p = d2dc::D2D_POINT_2F { x: rx + a.cos() * r, y: ry + a.sin() * r };
                            if let Some(pp) = prevp {
                                let _ = self.ctx.DrawLine(pp, p, col, 1.5, &nst);
                            }
                            prevp = Some(p);
                        }
                        let a_end = start + sweep;
                        let pe = d2dc::D2D_POINT_2F { x: rx + a_end.cos() * r, y: ry + a_end.sin() * r };
                        let tx = -a_end.sin();
                        let ty = a_end.cos();
                        let nx = a_end.cos();
                        let ny = a_end.sin();
                        let tip = d2dc::D2D_POINT_2F { x: pe.x + tx * 3.0, y: pe.y + ty * 3.0 };
                        let _ = self.ctx.DrawLine(tip, d2dc::D2D_POINT_2F { x: pe.x + nx * 3.0, y: pe.y + ny * 3.0 }, col, 1.5, &nst);
                        let _ = self.ctx.DrawLine(tip, d2dc::D2D_POINT_2F { x: pe.x - nx * 3.0, y: pe.y - ny * 3.0 }, col, 1.5, &nst);
                    }
                }
                // Official dividers: after AI抖音 and between 我的 / 直播.
                if !drawer_mode {
                    for dy_line in nav_divider_ys() {
                        self.fill_r(22.0 + ox, dy_line, NAV_W - 44.0, 1.0, &self.pal.hairline);
                    }
                }
                // Bottom-left settings/help glyphs (old nav layout only).
                if !drawer_mode {
                    let (gx0, gy, gw, gh) = settings_icon_rect(ch);
                    let gx = gx0 + ox;
                let gcx = gx + gw * 0.5;
                let gcy = gy + gh * 0.5;
                let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
                self.stroke_circle(gcx, gcy, 6.2, 1.4, &self.pal.sub);
                self.fill_circle(gcx, gcy, 2.0, &self.pal.sub);
                for k in 0..8 {
                    let a = k as f32 * std::f32::consts::PI * 0.25 + std::f32::consts::FRAC_PI_8;
                    let _ = self.ctx.DrawLine(
                        d2dc::D2D_POINT_2F { x: gcx + a.cos() * 6.2, y: gcy + a.sin() * 6.2 },
                        d2dc::D2D_POINT_2F { x: gcx + a.cos() * 8.0, y: gcy + a.sin() * 8.0 },
                        &self.pal.sub, 1.5, &st,
                    );
                }
                let (hx0, hy, hw, hh) = help_icon_rect(ch);
                    let hx = hx0 + ox;
                let hcx = hx + hw * 0.5;
                let hcy = hy + hh * 0.5;
                self.stroke_circle(hcx, hcy, 7.4, 1.4, &self.pal.sub);
                self.text("?", 12.5, 500, 1, 1, false, hx, hy - 0.5, hw, hh, &self.pal.sub);
                }
    }
    /// D9：搜索页顶栏左上两枚圆角方钮（返回 ‹ + 侧栏/弹出图标），静态顶栏与抽屉遮罩之上复用同一绘制。
    unsafe fn draw_search_top_buttons(&self, model: &UiModel) {
        // 对齐官方搜索页左上两枚 #272933 圆角方钮（34×34，r=8）。
        let btn_bg = solid(&self.ctx, 39.0 / 255.0, 41.0 / 255.0, 51.0 / 255.0, 1.0);
        let btn_hot = solid(&self.ctx, 52.0 / 255.0, 54.0 / 255.0, 66.0 / 255.0, 1.0);
        let br = browse_search_back_rect();
        let hot = hover(model.mouse, br);
        self.fill_rr(br.0, br.1, br.2, br.3, 8.0, if hot { &btn_hot } else { &btn_bg });
        let cx = br.0 + br.2 * 0.5 + 1.0;
        let cy = br.1 + br.3 * 0.5;
        let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
        let ccol = if hot { &self.pal.text } else { &self.pal.sub };
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cx + 4.2, y: cy - 6.0 }, d2dc::D2D_POINT_2F { x: cx - 1.8, y: cy }, ccol, 1.8, &st);
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cx - 1.8, y: cy }, d2dc::D2D_POINT_2F { x: cx + 4.2, y: cy + 6.0 }, ccol, 1.8, &st);
        let sr = browse_search_sidebar_rect();
        let shot = hover(model.mouse, sr);
        self.fill_rr(sr.0, sr.1, sr.2, sr.3, 8.0, if shot { &btn_hot } else { &btn_bg });
        let scol = if shot { &self.pal.text } else { &self.pal.sub };
        self.draw_sidebar_pop_icon(sr.0 + 7.6, sr.1 + 6.5, scol, 1.7);
    }

    /// D9：侧栏/弹出按钮图标——叠放圆角方框（左下后方 L 形 + 右上圆角方框）+ 指向右上方的箭头，
    /// 以官方搜索页视频帧放大图为基准，画在 20×20 逻辑框 (ix, iy) 内。
    unsafe fn draw_sidebar_pop_icon(&self, ix: f32, iy: f32, col: &d2d::ID2D1SolidColorBrush, sw: f32) {
        let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
        let line = |x0: f32, y0: f32, x1: f32, y1: f32| {
            let _ = self.ctx.DrawLine(
                d2dc::D2D_POINT_2F { x: ix + x0, y: iy + y0 },
                d2dc::D2D_POINT_2F { x: ix + x1, y: iy + y1 },
                col, sw, &st,
            );
        };
        let poly = |pts: &[(f32, f32)]| {
            for w in pts.windows(2) {
                line(w[0].0, w[0].1, w[1].0, w[1].1);
            }
        };
        let arc = |cx: f32, cy: f32, r: f32, a0: f32, a1: f32, n: usize| -> Vec<(f32, f32)> {
            (0..=n).map(|k| {
                let a = a0 + (a1 - a0) * (k as f32 / n as f32);
                (cx + r * a.cos(), cy + r * a.sin())
            }).collect()
        };
        use std::f32::consts::{FRAC_PI_2, PI};
        // 后方窗框：左下 L 形（左边 + 圆角 + 底边）
        let mut p1: Vec<(f32, f32)> = vec![(1.5, 6.4), (1.5, 14.7)];
        p1.extend(arc(4.2, 14.7, 2.7, PI, FRAC_PI_2, 6));
        p1.push((12.6, 17.4));
        poly(&p1);
        // 前方窗框：圆角方框，右上角留缺口给箭头
        let mut p2: Vec<(f32, f32)> = vec![(10.3, 3.8)];
        p2.extend(arc(6.9, 6.4, 2.6, -FRAC_PI_2, -PI, 6));
        p2.extend(arc(6.9, 11.8, 2.6, PI, FRAC_PI_2, 6));
        p2.push((12.2, 14.4));
        p2.extend(arc(12.2, 11.8, 2.6, FRAC_PI_2, 0.0, 6));
        p2.push((14.8, 9.4));
        poly(&p2);
        // 指向右上方的箭头
        line(9.8, 10.2, 16.6, 3.4);
        poly(&[(12.2, 3.4), (16.6, 3.4), (16.6, 7.8)]);
    }

    /// D9：搜索页左导航抽屉——复用 `draw_nav_list` 的左导航绘制，覆盖层 + 半透明遮罩，
    /// 滑入位移由 shell 的 220ms ease-out-cubic 进度给出；顶栏左上两钮与窗口按钮保持在最上层。
    unsafe fn draw_search_drawer(&self, model: &UiModel, cw: f32, ch: f32, full: bool) {
        if full
            || model.immersive
            || model.browse_page != BROWSE_SEARCH
            || !model.search_drawer_open
        {
            return;
        }
        let px = model.search_drawer_x.clamp(-NAV_W, 0.0);
        let e = (1.0 + px / NAV_W).clamp(0.0, 1.0);
        if e <= 0.001 {
            return;
        }
        // 半透明遮罩：盖住整个搜索页（含顶栏），随抽屉滑入淡入
        self.fill_r(0.0, 0.0, cw, ch, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.5 * e));
        // 抽屉面板（全高，复用主界面左导航配色 bg0 + 右侧 hairline 描边）
        let right = (px + NAV_W).max(0.0);
        let _ = self.ctx.PushAxisAlignedClip(
            &d2dc::D2D_RECT_F { left: 0.0, top: 0.0, right, bottom: ch },
            d2d::D2D1_ANTIALIAS_MODE_ALIASED,
        );
        self.fill_r(px, 0.0, NAV_W, ch, &self.pal.bg0);
        self.fill_r(px + NAV_W - 1.0, 0.0, 1.0, ch, &self.pal.hairline);
        // 复用主界面左导航绘制（精选/推荐/关注/朋友/我的/直播 + 分隔线 + 底部设置/帮助）
        self.draw_nav_list(model, ch, px, false);
        let _ = self.ctx.PopAxisAlignedClip();
        // 遮罩之上保留顶栏左上返回+侧栏两钮与窗口按钮（再点侧栏钮收起 / 可关窗）
        self.draw_search_top_buttons(model);
        self.draw_window_buttons(model, cw);
    }
    /// 搜索交互增强：搜索框/搜索按钮悬停反馈、清除按钮、联想下拉面板（最多 8 条，
    /// 带悬停/键盘选中高亮）。绘制在动态层，不缓存，输入与鼠标移动即时可见。
    unsafe fn draw_search_overlay(&self, model: &UiModel, cw: f32, ch: f32) {
        if model.fullscreen
            || model.login_modal
            || model.help_open
            || model.share_open
            || model.ctx_menu.is_some()
            || model.mine_open
            || model.settings_open
            || model.report_open
            || (model.browse_page == BROWSE_SEARCH && model.search_drawer_open)
        {
            return;
        }
        let sp = model.browse_page == BROWSE_SEARCH;
        let (qx, qy, qw, qh) = search_rect_ex(cw, model.logged_in, sp);
        let in_r = |r: (f32, f32, f32, f32)| {
            model
                .mouse
                .map(|(mx, my)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3)
                .unwrap_or(false)
        };
        if !model.search_focus && in_r((qx, qy, qw, qh)) {
            self.fill_rr(qx, qy, qw, qh, if sp { 10.0 } else { 12.0 }, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.055));
        }
        let sp_btn_w = if sp { 78.0 } else { 88.0 };
        if in_r((qx + qw - sp_btn_w, qy, sp_btn_w, qh)) && !model.search_focus {
            self.fill_rr(qx + qw - sp_btn_w + 2.0, qy + 2.0, sp_btn_w - 4.0, qh - 4.0, if sp { 8.0 } else { 10.0 }, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.05));
        }
        if model.search_focus && !model.search_text.is_empty() {
            let cr = search_clear_rect(cw, model.logged_in, sp);
            let hot = in_r(cr);
            let cx = cr.0 + cr.2 * 0.5;
            let cy = cr.1 + cr.3 * 0.5;
            if hot {
                self.fill_circle(cx, cy, 11.0, &self.pal.hover);
            }
            let col = if hot { &self.pal.text } else { &self.pal.sub };
            let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
            let _ = self.ctx.DrawLine(
                d2dc::D2D_POINT_2F { x: cx - 4.0, y: cy - 4.0 },
                d2dc::D2D_POINT_2F { x: cx + 4.0, y: cy + 4.0 },
                col,
                1.6,
                &st,
            );
            let _ = self.ctx.DrawLine(
                d2dc::D2D_POINT_2F { x: cx + 4.0, y: cy - 4.0 },
                d2dc::D2D_POINT_2F { x: cx - 4.0, y: cy + 4.0 },
                col,
                1.6,
                &st,
            );
        }
// 1:1 复刻（2026-12-20）：
        //   搜索页聚焦 + 有联想 → 联想词面板（行高 27、最多 10 条、公共前缀品牌红、右上「收起」）
        //   其余聚焦态（推荐页输入 / 搜索页无联想）→ 发现面板（历史胶囊 + 猜你想搜 3×3 + 抖音热点）
        let show_sug = sp && model.search_focus && !model.search_sugs.is_empty();
        let disc = if model.search_focus && !show_sug {
            let lay = search_disc_layout(cw, model.logged_in, sp, model.search_history, model.search_guess.len(), model.search_hot.len());
            if lay.any() { Some(lay) } else { None }
        } else {
            None
        };
        if show_sug {
            let count = model.search_sugs.len().min(SEARCH_SUG_MAX);
            let (dx, dy, dw, dh) = search_sug_rect(cw, model.logged_in, count, sp);
            let _ = ch;
            self.fill_rr(dx + 1.0, dy + 3.0, dw, dh, 12.0, &self.pal.black_a);
            self.fill_rr(dx, dy, dw, dh, 12.0, &solid(&self.ctx, 0.141, 0.141, 0.188, 1.0));
            let edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.08);
            let rr = d2d::D2D1_ROUNDED_RECT {
                rect: d2dc::D2D_RECT_F { left: dx + 0.5, top: dy + 0.5, right: dx + dw - 0.5, bottom: dy + dh - 0.5 },
                radiusX: 12.0,
                radiusY: 12.0,
            };
            let _ = self.ctx.DrawRoundedRectangle(&rr, &edge, 1.0, None);
            let red = solid(&self.ctx, 0.996, 0.173, 0.333, 1.0);
            let kw_chars: Vec<char> = model.search_text.trim().chars().flat_map(|c| c.to_lowercase()).collect();
            for i in 0..count {
                let ry = dy + 6.0 + i as f32 * SEARCH_SUG_ROW_H;
                let row = (dx + 6.0, ry, dw - 12.0, SEARCH_SUG_ROW_H);
                let hot = in_r(row);
                let sel = model.search_sug_sel == Some(i);
                if hot || sel {
                    self.fill_rr(row.0, row.1 + 0.5, row.2, row.3 - 1.0, 7.0, &self.pal.hover);
                }
                let col = if hot || sel { &self.pal.text } else { &self.pal.sub };
                let sug = &model.search_sugs[i];
                // 与输入词的公共前缀（忽略大小写）用品牌红高亮
                let mut pre_n = 0usize;
                if !kw_chars.is_empty() {
                    for (a, b) in sug.chars().zip(kw_chars.iter()) {
                        if a.to_lowercase().next() == Some(*b) {
                            pre_n += 1;
                        } else {
                            break;
                        }
                    }
                }
                let maxw = row.2 - 24.0;
                let shown = if est_text_w(sug, 14.0) > maxw { fit_text(sug, maxw, 14.0) } else { sug.clone() };
                if pre_n > 0 {
                    let schars: Vec<char> = shown.chars().collect();
                    let pn = pre_n.min(schars.len());
                    let pre: String = schars[..pn].iter().collect();
                    let rest: String = schars[pn..].iter().collect();
                    let pw = est_text_w(&pre, 14.0);
                    self.text(&pre, 14.0, 400, 0, 1, false, row.0 + 12.0, ry, pw + 6.0, row.3, &red);
                    if !rest.is_empty() {
                        self.text(&rest, 14.0, 400, 0, 1, false, row.0 + 12.0 + pw, ry, (maxw - pw).max(10.0), row.3, col);
                    }
                } else {
                    self.text(&shown, 14.0, 400, 0, 1, false, row.0 + 12.0, ry, maxw, row.3, col);
                }
            }
            // 右上「收起」（双箭头向上，点击收起联想面板）
            let cr = search_sug_collapse_rect(cw, model.logged_in, count, sp);
            let chot = in_r(cr);
            if chot {
                self.fill_rr(cr.0, cr.1, cr.2, cr.3, 6.0, &self.pal.hover);
            }
            let ccol = if chot { &self.pal.text } else { &self.pal.sub };
            self.icon(&self.icons.chev_up, cr.0 + 9.0, cr.1 + 3.5, 10.0, ccol, 1.5);
            self.icon(&self.icons.chev_up, cr.0 + 9.0, cr.1 + 9.5, 10.0, ccol, 1.5);
        } else if let Some(lay) = disc.as_ref() {
            let (dx, dy, dw, dh) = lay.panel;
            self.fill_rr(dx + 1.0, dy + 3.0, dw, dh, 12.0, &self.pal.black_a);
            let panel_bg = solid(&self.ctx, 0.141, 0.141, 0.188, 1.0); // #242430
            self.fill_rr(dx, dy, dw, dh, 12.0, &panel_bg);
            let edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.08);
            let rr = d2d::D2D1_ROUNDED_RECT {
                rect: d2dc::D2D_RECT_F { left: dx + 0.5, top: dy + 0.5, right: dx + dw - 0.5, bottom: dy + dh - 0.5 },
                radiusX: 12.0,
                radiusY: 12.0,
            };
            let _ = self.ctx.DrawRoundedRectangle(&rr, &edge, 1.0, None);
            let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
            let red = solid(&self.ctx, 0.996, 0.173, 0.333, 1.0);
            // ---- 历史记录：标题 + 「清除记录」+ 流式胶囊（悬停右上角 × 删除单条）
            if lay.has_hist {
                self.text("历史记录", 12.5, 400, 0, 1, false, dx + SEARCH_DISC_PAD_X, dy + 8.0, 140.0, SEARCH_DISC_HEAD_H, &self.pal.weak);
                let cr = lay.hist_clear;
                let chot = in_r(cr);
                if chot {
                    self.fill_rr(cr.0, cr.1, cr.2, cr.3, 6.0, &self.pal.hover);
                }
                let ccol = if chot { &self.pal.text } else { &self.pal.weak };
                // 垃圾桶图标（盖 + 提手 + 桶身）
                let tx0 = cr.0 + 6.0;
                let ty0 = cr.1 + cr.3 * 0.5;
                let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: tx0 + 1.0, y: ty0 - 4.0 }, d2dc::D2D_POINT_2F { x: tx0 + 11.0, y: ty0 - 4.0 }, ccol, 1.3, &st);
                let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: tx0 + 4.0, y: ty0 - 6.2 }, d2dc::D2D_POINT_2F { x: tx0 + 8.0, y: ty0 - 6.2 }, ccol, 1.3, &st);
                let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: tx0 + 2.5, y: ty0 - 4.0 }, d2dc::D2D_POINT_2F { x: tx0 + 3.5, y: ty0 + 6.0 }, ccol, 1.3, &st);
                let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: tx0 + 9.5, y: ty0 - 4.0 }, d2dc::D2D_POINT_2F { x: tx0 + 8.5, y: ty0 + 6.0 }, ccol, 1.3, &st);
                let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: tx0 + 3.5, y: ty0 + 6.0 }, d2dc::D2D_POINT_2F { x: tx0 + 8.5, y: ty0 + 6.0 }, ccol, 1.3, &st);
                self.text("清除记录", 12.0, 400, 0, 1, false, cr.0 + 22.0, cr.1, 56.0, cr.3, ccol);
                for (i, c) in lay.hist_chips.iter().enumerate() {
                    let Some(label) = model.search_history.get(i) else { continue };
                    let hot = in_r((c.0, c.1, c.2, c.3));
                    let bg = if hot { solid(&self.ctx, 0.27, 0.27, 0.32, 1.0) } else { solid(&self.ctx, 0.208, 0.208, 0.247, 1.0) }; // #35353f
                    self.fill_rr(c.0, c.1, c.2, c.3, 6.0, &bg);
                    let show = if est_text_w(label, 13.0) <= c.4 { label.clone() } else { fit_text(label, c.4, 13.0) };
                    self.text(&show, 13.0, 400, 0, 1, false, c.0 + 12.0, c.1, c.4 + 6.0, c.3, if hot { &self.pal.text } else { &self.pal.sub });
                    if hot {
                        let d = search_disc_hist_del_rect(c);
                        let cxc = d.0 + d.2 * 0.5;
                        let cyc = d.1 + d.3 * 0.5;
                        let dhot = in_r(d);
                        self.fill_circle(cxc, cyc, 8.0, &solid(&self.ctx, 0.09, 0.09, 0.12, 1.0));
                        if dhot {
                            self.fill_circle(cxc, cyc, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.18));
                        }
                        let xc = if dhot { &self.pal.text } else { &self.pal.sub };
                        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cxc - 3.0, y: cyc - 3.0 }, d2dc::D2D_POINT_2F { x: cxc + 3.0, y: cyc + 3.0 }, xc, 1.4, &st);
                        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cxc + 3.0, y: cyc - 3.0 }, d2dc::D2D_POINT_2F { x: cxc - 3.0, y: cyc + 3.0 }, xc, 1.4, &st);
                    }
                }
            }
            // ---- 猜你想搜：3×3 网格，命中输入的词整条品牌红，右侧「换一换」
            if lay.has_guess {
                self.text("猜你想搜", 12.5, 400, 0, 1, false, dx + SEARCH_DISC_PAD_X, lay.guess_title_y, 140.0, SEARCH_DISC_HEAD_H, &self.pal.weak);
                let gr = lay.guess_refresh;
                let ghot = in_r(gr);
                if ghot {
                    self.fill_rr(gr.0, gr.1, gr.2, gr.3, 6.0, &self.pal.hover);
                }
                let gcol = if ghot { &self.pal.text } else { &self.pal.weak };
                self.icon(&self.icons.replay, gr.0 + 16.0, gr.1 + (gr.3 - 13.0) * 0.5, 13.0, gcol, 1.4);
                self.text("换一换", 12.0, 400, 0, 1, false, gr.0 + 34.0, gr.1, 40.0, gr.3, gcol);
                let kw = model.search_text.trim().to_lowercase();
                for (i, c) in lay.guess_cells.iter().enumerate() {
                    let Some(word) = model.search_guess.get(i) else { continue };
                    let hot = in_r((c.0, c.1, c.2, c.3));
                    let matched = guess_word_matched(&kw, word);
                    if hot {
                        self.fill_rr(c.0 - 4.0, c.1 + 1.0, (c.2 - 2.0).max(10.0), c.3 - 2.0, 6.0, &self.pal.hover);
                    }
                    let gw = (c.2 - 12.0).max(10.0);
                    let show = if est_text_w(word, 14.0) <= gw { word.clone() } else { fit_text(word, gw, 14.0) };
                    let col = if matched {
                        &red
                    } else if hot {
                        &self.pal.text
                    } else {
                        &self.pal.sub
                    };
                    self.text(&show, 14.0, 400, 0, 1, false, c.0 + 2.0, c.1, c.2 - 6.0, c.3, col);
                }
            }
            // ---- 抖音热点：第 1 条蓝色图钉置顶（无序号），随后 1..5 彩色徽章排行
            if !lay.hot_rows.is_empty() {
                self.text("抖音热点", 12.5, 400, 0, 1, false, dx + SEARCH_DISC_PAD_X, lay.hot_title_y, 140.0, SEARCH_DISC_HEAD_H, &self.pal.weak);
                for (i, r) in lay.hot_rows.iter().enumerate() {
                    let Some(word) = model.search_hot.get(i) else { continue };
                    let hot = in_r((r.0, r.1, r.2, r.3));
                    if hot {
                        self.fill_rr(r.0, r.1 + 1.0, r.2, r.3 - 2.0, 6.0, &self.pal.hover);
                    }
                    let col = if hot { &self.pal.text } else { &self.pal.sub };
                    let hw = (r.4 - 4.0).max(20.0);
                    let show = if est_text_w(word, 14.0) <= hw { word.clone() } else { fit_text(word, hw, 14.0) };
                    if i == 0 {
                        let blue = solid(&self.ctx, 0.24, 0.62, 1.0, 1.0);
                        self.icon(&self.icons.pin, r.0 + 9.0, r.1 + (r.3 - 15.0) * 0.5, 15.0, &blue, 1.6);
                    } else {
                        let rank = i;
                        let (bx, bw_d, by, bh_d) = (r.0 + 8.0, 18.0, r.1 + (r.3 - 17.0) * 0.5, 17.0);
                        if rank <= 3 {
                            let bcol = if rank == 1 {
                                solid(&self.ctx, 1.0, 0.45, 0.16, 1.0)
                            } else if rank == 2 {
                                solid(&self.ctx, 0.68, 0.71, 0.78, 1.0)
                            } else {
                                solid(&self.ctx, 0.82, 0.53, 0.32, 1.0)
                            };
                            self.fill_rr(bx, by, bw_d, bh_d, 5.0, &bcol);
                            self.text(&format!("{}", rank), 11.5, 700, 1, 1, false, bx, by, bw_d, bh_d, &self.pal.text);
                        } else {
                            self.text(&format!("{}", rank), 13.5, 600, 1, 1, false, bx, r.1, bw_d, r.3, &self.pal.weak);
                        }
                    }
                    self.text(&show, 14.0, 400, 0, 1, false, r.0 + 30.0, r.1, r.4, r.3, col);
                }
            }
        }
    }

    /// 1.0.13: 搜索结果分类 tab 行（综合 / 最多点赞 / 最新发布）。
    unsafe fn draw_search_sort_tabs(&self, model: &UiModel, cw: f32, ch: f32, comments_open: bool) {
        if model.fullscreen || !model.search_results || model.search_focus || model.mini || model.mine_open || model.login_modal || model.help_open || model.browse_detail {
            return;
        }
        for i in 0..SEARCH_SORT_TABS.len() {
            let r = search_sort_tab_rect(cw, ch, model.fullscreen, comments_open, i);
            let sel = model.search_sort as usize == i;
            let hot = model.mouse.map(|(mx, my)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3).unwrap_or(false);
            let bg = if sel {
                solid(&self.ctx, 1.0, 1.0, 1.0, 0.92)
            } else if hot {
                solid(&self.ctx, 1.0, 1.0, 1.0, 0.22)
            } else {
                solid(&self.ctx, 0.0, 0.0, 0.0, 0.46)
            };
            self.fill_rr(r.0, r.1, r.2, r.3, 16.0, &bg);
            let col = if sel {
                solid(&self.ctx, 0.06, 0.06, 0.08, 1.0)
            } else {
                solid(&self.ctx, 1.0, 1.0, 1.0, 0.92)
            };
            self.text(SEARCH_SORT_TABS[i], 13.5, if sel { 600 } else { 500 }, 1, 1, false, r.0, r.1, r.2, r.3, &col);
        }
    }

    /// 1.0.13: 举报原因选择弹窗。
    unsafe fn draw_report_modal(&self, model: &UiModel, cw: f32, ch: f32) {
        let scrim = solid(&self.ctx, 0.0, 0.0, 0.0, 0.62);
        self.fill_r(0.0, 0.0, cw, ch, &scrim);
        let (px, py, pw, ph) = report_modal_rect(cw, ch);
        self.fill_rr(px + 1.0, py + 3.0, pw, ph, 16.0, &self.pal.black_a);
        self.fill_rr(px, py, pw, ph, 14.0, &self.pal.panel);
        let edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.08);
        let rr = d2d::D2D1_ROUNDED_RECT {
            rect: d2dc::D2D_RECT_F { left: px + 0.5, top: py + 0.5, right: px + pw - 0.5, bottom: py + ph - 0.5 },
            radiusX: 14.0,
            radiusY: 14.0,
        };
        let _ = self.ctx.DrawRoundedRectangle(&rr, &edge, 1.0, None);
        self.text("举报该视频", 17.0, 600, 0, 1, false, px + 22.0, py + 14.0, 220.0, 30.0, &self.pal.text);
        self.text("请选择举报原因，我们会对内容进行核实处理", 12.0, 400, 0, 1, false, px + 22.0, py + 46.0, pw - 44.0, 22.0, &self.pal.weak);
        let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
        let cx = px + pw - 30.0;
        let cy = py + 27.0;
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cx - 5.0, y: cy - 5.0 }, d2dc::D2D_POINT_2F { x: cx + 5.0, y: cy + 5.0 }, &self.pal.sub, 1.5, &st);
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cx + 5.0, y: cy - 5.0 }, d2dc::D2D_POINT_2F { x: cx - 5.0, y: cy + 5.0 }, &self.pal.sub, 1.5, &st);
        for i in 0..REPORT_REASONS.len() {
            let r = report_reason_rect(cw, ch, i);
            let sel = model.report_reason == i;
            let hot = model.mouse.map(|(mx, my)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3).unwrap_or(false);
            if sel || hot {
                self.fill_rr(r.0, r.1, r.2, r.3, 8.0, &self.pal.hover);
            }
            let col = if sel { &self.pal.text } else { &self.pal.sub };
            // radio
            let rx = r.0 + 20.0;
            let ry = r.1 + r.3 * 0.5;
            let _ = self.ctx.DrawEllipse(
                &d2d::D2D1_ELLIPSE { point: d2dc::D2D_POINT_2F { x: rx, y: ry }, radiusX: 8.0, radiusY: 8.0 },
                if sel { &self.pal.red } else { &self.pal.sub }, 1.5, &st,
            );
            if sel {
                self.fill_circle(rx, ry, 4.0, &self.pal.red);
            }
            self.text(REPORT_REASONS[i], 14.0, if sel { 600 } else { 400 }, 0, 1, false, r.0 + 42.0, r.1, r.2 - 50.0, r.3, col);
        }
        self.fill_r(px, py + ph - 62.0, pw, 1.0, &self.pal.hairline);
        let cr = report_cancel_rect(cw, ch);
        if cr.0 > px {
            self.fill_rr(cr.0, cr.1, cr.2, cr.3, 8.0, &self.pal.input);
            self.text("取消", 13.0, 500, 1, 1, false, cr.0, cr.1, cr.2, cr.3, &self.pal.sub);
        }
        let sr = report_submit_rect(cw, ch);
        if sr.0 > px {
            self.fill_rr(sr.0, sr.1, sr.2, sr.3, 8.0, &self.pal.red);
            self.text("提交举报", 13.0, 600, 1, 1, false, sr.0, sr.1, sr.2, sr.3, &self.pal.text);
        }
    }

    /// 1.0.9: hover hit-test / cursor kind / fade overlay + danmaku rendering + dm settings popover.
    pub fn anim_active(&self) -> bool {
        (self.hov_t - self.hov_target).abs() > 0.0005 || (self.hov_t - self.hov_drawn_t).abs() > 0.0005
    }

    fn hit_under(&self, model: &UiModel, cw: f32, ch: f32, mx: f32, my: f32) -> UiHit {
        let panel_rows = if model.side_panel == PANEL_NOTIFY {
            model.notices.len()
        } else if model.side_panel == PANEL_MESSAGES {
            model.chats.len()
        } else {
            0
        };
        let ctx = HitCtx {
            rail_item_level: model.rail_item_level,
            settings_dropdown: model.settings_dropdown,
            settings: model.settings,
            interp_manual_count: model.interp_manual_count as usize,
            fullscreen: model.fullscreen,
            mini: model.mini,
            logged_in: model.logged_in,
            comments_open: model.comments_open,
            side_panel: model.side_panel,
            has_video: model.has_video,
            image_post: model.image_post.is_some(),
            image_count: model.image_post.map(|p| p.count).unwrap_or(0),
            clear_screen: model.clear_screen,
            show_controls: model.show_controls,
            quality: model.quality,
            speed: model.speed,
            quality_menu_open: model.quality_menu_open,
            volume_open: model.volume_t > 0.02,
            quality_count: model.quality_opts.len().max(1),
            overlay: overlay_kind(&model.overlay),
            login_modal: model.login_modal,
            login_verify: model.login_verify,
            account_menu: model.account_menu,
            pick_active: model.pick_active,
            help_open: model.help_open,
            panel_rows,
            panel_scroll: model.panel_scroll,
            ctx_menu: model.ctx_menu,
            share_open: model.share_open,
            mine_open: model.mine_open,
            mine_rows: model.mine_items.len(),
            mine_scroll: model.mine_scroll,
            mine_tab: model.mine_tab,
            mine_view_list: model.mine_view_list,
            mine_sort_open: model.mine_sort_open,
            mine_batch: model.mine_batch,
            mine_search_has_text: !model.mine_search.is_empty(),
            settings_open: model.settings_open,
            dm_menu_open: model.dm_menu_open,
            search_focus: model.search_focus,
            search_sug_count: model.search_sugs.len(),
            search_has_text: !model.search_text.is_empty(),
            search_hot_count: model.search_hot.len(),
            search_history: model.search_history,
            search_guess_count: model.search_guess.len(),
            search_results: model.search_results,
            report_open: model.report_open,
            follow_live_count: model.follow_live.len(),
            follow_live_open: model.follow_live_open,
            follow_live_scroll: model.follow_live_scroll,
            browse_page: model.browse_page,
            browse_detail: model.browse_detail,
            hide_immersive_top_icons: model.hide_immersive_top_icons,
            browse_cards_len: model.browse_cards.len(),
            browse_scroll: model.browse_scroll,
            browse_single: model.browse_single,
            search_filter_open: model.search_filter_open,
            search_chips: model.search_chips,
            search_related: model.search_related,
            immersive: model.immersive,
            nav_drawer_open: model.nav_drawer_open,
            search_drawer_open: model.search_drawer_open,
            search_drawer_x: model.search_drawer_x,
            collection: model.collection,
            follow_open: model.follow_page.open,
            follow_live_rows: model.follow_page.live_rows.len(),
            follow_users: model.follow_page.users.len(),
            follow_cards: model.follow_page.cards.len(),
            follow_list_scroll: model.follow_page.list_scroll,
            follow_grid_scroll: model.follow_page.grid_scroll,
            follow_theater: model.follow_page.theater,
            follow_live_preview: model.follow_page.live_preview,
            live_room_open: model.live_room.open,
            live_panel_open: model.live_room.panel_open,
            live_followed: model.live_room.followed,
            live_share_open: model.live_room.share_open,
            live_qual_pill: if model.live_room.open && !model.live_room.quality.is_empty() {
                let qtxt = live_quality_label(&model.live_room);
                Some(live_quality_rect_ex(cw, ch, &qtxt, model.live_room.panel_open))
            } else {
                None
            },
            live_quality_count: model.live_room.quality_opts.len(),
            live_quality_menu_open: model.live_room.quality_menu_open,
            live_ctl_show: model.live_room.ctl_show,
            live_follow_pill: if model.live_room.open {
                Some(live_follow_pill_rect_ex(cw, model.live_room.followed))
            } else {
                None
            },
            search_users_len: model.search_users.len(),
            search_users_scroll: model.search_users_scroll,
            search_tab: model.search_tab,
            live_chan: model.live_chan,
            live_sub: model.live_sub,
            live_feat_len: model.live_cards.len().min(4),
            live_grid_len: model.live_grid.len(),
            live_follows_len: model.follow_live.len().min(LIVE_MAX_FOLLOWS),
            mix_panel_open: model.mix_panel_open,
            mix_rows_len: model.mix_items.len(),
            im: model.im,
            im_chats: model.chats,
        };
        hit_test(cw, ch, &ctx, mx, my)
    }

    fn hit_clickable(&self, hit: UiHit, model: &UiModel, cw: f32, ch: f32, mx: f32, my: f32) -> bool {
        match hit {
            UiHit::None | UiHit::HelpOverlay | UiHit::HelpSwallow | UiHit::LoginMask => false,
            UiHit::CommentPanel => with_comment_layout_scale(model.font_comment_level, model.comment_avatar_level, || {
                match comment_hit_at(cw, ch, model.fullscreen, &comment_hit_ctx(model), mx, my) {
                CommentHit::None | CommentHit::Panel => {
                    // 1.0.18: the failed-state retry pill is a real clickable target.
                    let failed = model.comment_tab == 0
                        && model.comments.is_empty()
                        && model.comment_error.is_some()
                        && !model.comments_loading_more;
                    if failed {
                        let rr = comment_retry_rect(cw, ch, model.fullscreen);
                        mx >= rr.0 && mx <= rr.0 + rr.2 && my >= rr.1 && my <= rr.1 + rr.3
                    } else {
                        false
                    }
                }
                _ => true,
                }
            }),
            UiHit::SidePanel
            | UiHit::ControlDead
            | UiHit::MineSwallow
            | UiHit::MenuSwallow
            | UiHit::ShareSwallow
            | UiHit::CtxSwallow
            | UiHit::SettingsSwallow
            | UiHit::SettingsNotesSwallow
            | UiHit::DmMenuSwallow
            | UiHit::SearchSwallow
            | UiHit::FollowLiveSwallow
            | UiHit::LiveSwallow
            | UiHit::BrowseSwallow
            | UiHit::LivePlazaSwallow
            | UiHit::LoginSwallow => false,
            _ => true,
        }
    }

    fn hover_painted(h: UiHit) -> bool {
        matches!(
            h,
            UiHit::PlayPause
                | UiHit::DanmakuToggle
                | UiHit::DanmakuSetting
                | UiHit::DanmakuInput
                | UiHit::DanmakuSend
                | UiHit::AutoNext
                | UiHit::ClearScreen
                | UiHit::Smart
                | UiHit::Speed
                | UiHit::Quality
                | UiHit::Fullscreen
                | UiHit::Pip
                | UiHit::VolumeIcon
                | UiHit::Like
                | UiHit::CommentIcon
                | UiHit::Collect
                | UiHit::Share
                | UiHit::More
                | UiHit::AuthorHome
                | UiHit::Follow
                | UiHit::ImgPrev
                | UiHit::ImgNext
                | UiHit::RailPrev
                | UiHit::RailNext
                | UiHit::Settings
                | UiHit::HelpIcon
                | UiHit::Nav(_)
                | UiHit::TopIcon(_)
                | UiHit::PickTab(_)
                | UiHit::WinMin
                | UiHit::WinMax
                | UiHit::WinClose
                // 直播间：悬停显示控制键名称（draw_live_room 末尾自绘气泡）
                | UiHit::LiveQuality
                | UiHit::LiveGiftFx
                | UiHit::LiveWebFull
                | UiHit::LiveFontSize
        )
    }

    /// Soft white hover wash (fades in/out via `hov_t`) for clickable controls that previously had
    /// no hover feedback at all: control bar, right rail, top bar buttons, nav items, pick chips.
    unsafe fn draw_hover_overlay(&self, model: &UiModel, cw: f32, ch: f32, full: bool, comments_open: bool) {
        if model.browse_page != 0 || model.browse_detail {
            return;
        }
        // 直播间全宽沉浸页的悬停反馈在 draw_live_room 内按新布局坐标自绘，标准控制条悬停层不参与。
        if model.live_room.open {
            return;
        }
        let t = self.hov_t.clamp(0.0, 1.0);
        if t <= 0.003 || model.login_modal || model.help_open || model.share_open || model.ctx_menu.is_some() {
            return;
        }
        if model.mine_open && !matches!(self.hov_hit, UiHit::MineTab(_) | UiHit::MineRow(_) | UiHit::MineClose) {
            // the 我的 page covers the stage; keep only the top bar / nav buttons alive
        }
        if full
            && matches!(
                self.hov_hit,
                UiHit::Settings | UiHit::HelpIcon | UiHit::Nav(_) | UiHit::TopIcon(_) | UiHit::WinMin | UiHit::WinMax | UiHit::WinClose
            )
        {
            return;
        }
        let l = controls_layout(cw, ch, full, comments_open, model.quality, model.speed);
        let r: Option<(f32, f32, f32, f32, f32)> = match self.hov_hit {
            UiHit::PlayPause => Some((l.play.0, l.play.1, l.play.2, l.play.3, 8.0)),
            UiHit::DanmakuToggle => Some((l.danmaku_toggle.0, l.bar_y + 6.0, 34.0, 36.0, 8.0)),
            UiHit::DanmakuSetting => Some((l.danmaku_toggle.0 + 34.0, l.bar_y + 6.0, 34.0, 36.0, 8.0)),
            UiHit::DanmakuInput => Some((l.input.0, l.input.1, l.input.2, l.input.3, 16.0)),
            UiHit::DanmakuSend => Some((l.send.0, l.send.1, l.send.2, l.send.3, 15.0)),
            UiHit::AutoNext => Some((l.auto.0, l.auto.1, l.auto.2, l.auto.3, 8.0)),
            UiHit::ClearScreen => Some((l.clear.0, l.clear.1, l.clear.2, l.clear.3, 8.0)),
            UiHit::Smart => Some((l.smart.0, l.smart.1, l.smart.2, l.smart.3, 8.0)),
            UiHit::Speed => Some((l.speed.0, l.speed.1, l.speed.2, l.speed.3, 8.0)),
            UiHit::Quality => Some((l.qual.0 - 4.0, l.qual.1 - 4.0, l.qual.2 + 8.0, l.qual.3 + 8.0, 8.0)),
            UiHit::Fullscreen => {
                if full && fullscreen_exit_top_hover(model.mouse) {
                    None
                } else {
                    Some((l.fs.0 - 2.0, l.fs.1 - 2.0, l.fs.2 + 4.0, l.fs.3 + 4.0, 8.0))
                }
            }
            UiHit::VolumeIcon => Some((l.vol.0 - 2.0, l.vol.1 - 2.0, l.vol.2 + 4.0, l.vol.3 + 4.0, 8.0)),
            UiHit::Pip => Some((l.pip.0 - 2.0, l.pip.1 - 2.0, l.pip.2 + 4.0, l.pip.3 + 4.0, 8.0)),
            UiHit::Settings => {
                let r0 = settings_icon_rect(ch);
                Some((r0.0 - 2.0, r0.1 - 2.0, r0.2 + 4.0, r0.3 + 4.0, 8.0))
            }
            UiHit::HelpIcon => {
                let r0 = help_icon_rect(ch);
                Some((r0.0 - 2.0, r0.1 - 2.0, r0.2 + 4.0, r0.3 + 4.0, 8.0))
            }
            UiHit::Nav(i) => {
                let r0 = nav_item_rect(i);
                Some((r0.0, r0.1, r0.2, r0.3, 10.0))
            }
            UiHit::TopIcon(i) => {
                let r0 = top_icon_rect(cw, i, model.logged_in);
                Some((r0.0, r0.1, r0.2, r0.3, 10.0))
            }
            UiHit::PickTab(i) => pick_tab_rects(cw, ch, full, comments_open).get(i).map(|r0| (r0.0, r0.1, r0.2, r0.3, 8.0)),
            UiHit::WinMin => {
                let r0 = win_btn_rect(cw, 0);
                Some((r0.0, r0.1, r0.2, r0.3, 6.0))
            }
            UiHit::WinMax => {
                let r0 = win_btn_rect(cw, 1);
                Some((r0.0, r0.1, r0.2, r0.3, 6.0))
            }
            UiHit::WinClose => {
                let r0 = win_btn_rect(cw, 2);
                Some((r0.0, r0.1, r0.2, r0.3, 0.0))
            }
            UiHit::Like | UiHit::CommentIcon | UiHit::Collect | UiHit::Share | UiHit::More => {
                if !model.has_video {
                    None
                } else {
                    let imode = model.image_post.is_some();
                    let rail = if imode {
                        image_rail_layout(cw, ch, full, comments_open, model.rail_item_level)
                    } else {
                        rail_layout(cw, ch, full, comments_open, model.rail_item_level)
                    };
                    let zones = rail_action_rects(&rail, imode);
                    let hr = zones.iter().find(|(h, _)| *h == self.hov_hit).map(|(_, rc)| *rc);
                    hr.map(|r0| {
                        // hover 外框只包住图标及数字周围紧凑一圈，视觉轻巧且仍不越界侵入相邻槽位
                        let (zx, zy, zw, zh) = r0;
                        let hh = (zh - 6.0).max(28.0).min(56.0);
                        let cy_mid = zy + zh * 0.5;
                        ((zx - 1.0).max(r0.0), cy_mid - hh * 0.5, (zw + 2.0), hh, 14.0)
                    })
                }
            }
            UiHit::AuthorHome => {
                if !model.has_video {
                    None
                } else {
                    let rs = rail_item_scale_factor(model.rail_item_level);
                    let rail = if model.image_post.is_some() {
                        image_rail_layout(cw, ch, full, comments_open, model.rail_item_level)
                    } else {
                        rail_layout(cw, ch, full, comments_open, model.rail_item_level)
                    };
                    let rr = 25.0 * rs;
                    Some((rail.avatar.0 - rr, rail.avatar.1 - rr, rr * 2.0, rr * 2.0, rr))
                }
            }
            UiHit::Follow => {
                if !model.has_video {
                    None
                } else {
                    let imode = model.image_post.is_some();
                    let rail = if imode {
                        image_rail_layout(cw, ch, full, comments_open, model.rail_item_level)
                    } else {
                        rail_layout(cw, ch, full, comments_open, model.rail_item_level)
                    };
                    let (fx, fy, fr) = rail_follow_badge(&rail, false);
                    Some((fx - fr, fy - fr, fr * 2.0, fr * 2.0, fr))
                }
            }
            UiHit::RailPrev | UiHit::RailNext => nav_capsule_rects(cw, ch, full, comments_open, model.image_post.is_some(), model.rail_item_level).and_then(|(up, down)| {
                let r0 = if self.hov_hit == UiHit::RailPrev { up } else { down };
                Some((r0.0, r0.1, r0.2, r0.3, r0.2 * 0.5))
            }),
            _ => None,
        };
        if let Some((x, y, w, h, rad)) = r {
            let close = self.hov_hit == UiHit::WinClose;
            let a = if close { 0.35 } else { 0.16 } * t;
            let col = if close {
                solid(&self.ctx, 0.90, 0.16, 0.22, a)
            } else {
                solid(&self.ctx, 1.0, 1.0, 1.0, a)
            };
            if rad > 0.0 {
                self.fill_rr(x, y, w, h, rad, &col);
            } else {
                self.fill_r(x, y, w, h, &col);
            }
        }
        // 1.0.18: lightweight tooltip bubbles for common icon controls after hover settles.
        if self.hov_t >= 0.985 && self.hov_target > 0.5 && !model.mouse.is_none() {
            let label: Option<String> = match self.hov_hit {
                UiHit::PlayPause => Some(if model.paused || model.ended { "播放" } else { "暂停" }.to_string()),
                UiHit::DanmakuToggle => Some(if model.danmaku_on { "关闭弹幕" } else { "开启弹幕" }.to_string()),
                UiHit::DanmakuSetting => Some("弹幕设置".to_string()),
                UiHit::DanmakuInput => Some("发弹幕".to_string()),
                UiHit::DanmakuSend => Some("发送弹幕".to_string()),
                UiHit::AutoNext => Some("自动连播".to_string()),
                UiHit::ClearScreen => Some("清屏".to_string()),
                UiHit::Smart => Some("画质".to_string()),
                UiHit::Speed => Some("倍速".to_string()),
                UiHit::Quality => Some("清晰度".to_string()),
                UiHit::Fullscreen => Some(if full { "退出全屏" } else { "全屏" }.to_string()),
                UiHit::VolumeIcon => Some(if model.muted { "取消静音" } else { "静音" }.to_string()),
                UiHit::Pip => Some("小窗播放".to_string()),
                UiHit::Like => Some("赞".to_string()),
                UiHit::CommentIcon => Some("评论".to_string()),
                UiHit::Collect => Some("收藏".to_string()),
                UiHit::Share => Some("分享".to_string()),
                UiHit::More => Some("更多".to_string()),
                UiHit::AuthorHome => Some(if model.comments_open && model.comment_tab == 1 { "退出作者主页" } else { "进入作者主页" }.to_string()),
                UiHit::Follow => Some(if model.followed { "已关注" } else { "关注" }.to_string()),
                UiHit::ImgPrev => Some("上一张".to_string()),
                UiHit::ImgNext => Some("下一张".to_string()),
                UiHit::RailPrev => Some("上一个".to_string()),
                UiHit::RailNext => Some("下一个".to_string()),
                UiHit::Settings => Some("设置".to_string()),
                UiHit::HelpIcon => Some("键盘快捷键".to_string()),
                UiHit::TopIcon(0) => Some("通知".to_string()),
                UiHit::TopIcon(1) => Some("消息".to_string()),
                UiHit::WinMin => Some("最小化".to_string()),
                UiHit::WinMax => Some(if model.window_maximized { "向下还原" } else { "最大化" }.to_string()),
                UiHit::WinClose => Some("关闭".to_string()),
                _ => None,
            };
            if let (Some(label), Some((mx, my))) = (label, model.mouse) {
                let key_hint: Option<&str> = match self.hov_hit {
                    UiHit::AuthorHome => Some("F"),
                    _ => None,
                };
                let tw = est_text_w(&label, 11.5) + 18.0 + if key_hint.is_some() { 26.0 } else { 0.0 };
                let th = 24.0f32;
                let bx = (mx - tw * 0.5).clamp(4.0, (cw - tw - 4.0).max(4.0));
                let by = if my > ch - 150.0 { (my - th - 16.0).max(4.0) } else { (my + 18.0).min(ch - th - 4.0) };
                self.fill_rr(bx, by, tw, th, 6.0, &solid(&self.ctx, 0.10, 0.11, 0.14, 0.96));
                self.text(&label, 11.5, 500, 0, 1, false, bx + 9.0, by, tw - 9.0 - if key_hint.is_some() { 30.0 } else { 9.0 }, th, &self.pal.text);
                if key_hint.is_some() {
                    let kx = bx + tw - 26.0;
                    let ky = by + 4.0;
                    self.fill_rr(kx, ky, 18.0, 16.0, 4.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.18));
                    self.text("F", 10.0, 600, 1, 1, false, kx, ky, 18.0, 16.0, &self.pal.text);
                }
            }
        }
    }

    /// 1.0.9: scrolling bullet comments across the top band of the stage. Lane assignment is a
    /// deterministic greedy pass over the time-sorted list so items never overlap while the
    /// position keys purely off `model.pos_s` (seek / pause / speed stay in sync with the video).
    unsafe fn draw_danmaku(&self, model: &UiModel, cw: f32, ch: f32, full: bool, comments_open: bool) {
        // v1.0.89：弹幕字号已直接乘进 base（并进入缓存签名），这里把环境缩放归 1 避免被 UI 档位二次叠加
        let _fg_dm = font_scale_guard(1.0);
        if !model.danmaku_on || model.clear_screen || !model.has_video || model.danmaku_items.is_empty() || model.image_post.is_some() {
            return;
        }
        if overlay_kind(&model.overlay) != OverlayKind::None || model.login_modal || model.share_open || model.ctx_menu.is_some() || model.mine_open {
            return;
        }
        let alpha = model.danmaku_opacity.clamp(0.0, 1.0);
        if alpha <= 0.01 {
            return;
        }
        let (sx, sy, sw, sh) = if model.immersive { stage_rect_imm(cw, ch, comments_open) } else { stage_rect(cw, ch, full, comments_open) };
        // v1.0.89：弹幕基础字号叠加「弹幕文字」档位缩放（同时进入下面的 sig，档位切换会自动重建弹幕位图缓存）
        let base: f32 = match model.danmaku_scale {
            0 => 15.0,
            1 => 18.0,
            _ => 22.0,
        } * font_level_scale(model.font_danmaku_level);
        let lh = base * 1.5;
        let top_pad = if full { 18.0 } else { 46.0 };
        let area_h = match model.danmaku_area {
            0 => (sh * 0.25).max(lh),
            1 => (sh * 0.5).max(lh),
            _ => (sh - 116.0).max(lh),
        };
        let lanes = ((area_h / lh).floor() as usize).clamp(1, 16);
        let kzoom = (sw / 1100.0).clamp(0.8, 1.6);
        let spd_k: f32 = match model.danmaku_scale {
            0 => 0.92,
            1 => 1.0,
            _ => 1.08,
        };
        let speed = 150.0 * kzoom * spd_k;
        let clip_top = sy + top_pad - 4.0;
        let clip_bottom = (sy + top_pad + lanes as f32 * lh).min(sy + sh - CTRL_H);
        if clip_bottom <= clip_top + 4.0 {
            return;
        }
        let _ = self.ctx.PushAxisAlignedClip(
            &d2dc::D2D_RECT_F { left: sx, top: clip_top, right: sx + sw, bottom: clip_bottom },
            d2d::D2D1_ANTIALIAS_MODE_ALIASED,
        );
        let sig = (
            model.danmaku_items.as_ptr() as usize,
            model.danmaku_items.len(),
            model.danmaku_items.first().map(|x| x.0).unwrap_or(0),
            model.danmaku_items.last().map(|x| x.0).unwrap_or(0),
            danmaku_content_hash(model.danmaku_items),
            lanes,
            base.to_bits(),
            sw.to_bits(),
            speed.to_bits(),
            ui_scale().to_bits(),
        );
        let mut plan = self.dm_plan.borrow_mut();
        if plan.sig != sig {
            let slots = layout_danmaku(model.danmaku_items, lanes, base, sw, speed);
            let non_empty = model.danmaku_items.iter().filter(|(_, s)| !s.is_empty()).count();
            if slots.len() < non_empty {
                crate::logln!(
                    "[danmaku] lanes={} kept={} dropped_full={} (lane-busy items skipped to avoid overlap)",
                    lanes,
                    slots.len(),
                    non_empty - slots.len()
                );
            }
            let mut max_travel = 0.0f64;
            let mut items = Vec::with_capacity(slots.len());
            for s in slots {
                if s.travel > max_travel {
                    max_travel = s.travel;
                }
                items.push(DmPlanItem {
                    idx: s.idx,
                    t: s.t,
                    w: s.w,
                    lane: s.lane,
                    travel: s.travel,
                    layout: None,
                    bmp: None,
                });
            }
            plan.sig = sig;
            plan.max_travel = max_travel;
            plan.cached_bmps = 0;
            plan.items = items;
        }
        let now = model.pos_s as f64;
        if plan.cached_bmps >= 512 {
            let mut removed = 0usize;
            for d in plan.items.iter_mut() {
                if d.bmp.is_some() && now > d.t + d.travel + 1.0 {
                    d.bmp = None;
                    removed += 1;
                }
            }
            plan.cached_bmps = plan.cached_bmps.saturating_sub(removed);
        }
        let allow_cache = plan.cached_bmps < 512;
        let scale = ui_scale().max(1.0);
        let mut new_bmps = 0usize;
        let max_travel = plan.max_travel;
        let lo = plan.items.partition_point(|d| now > d.t + max_travel);
        let upper = plan.items.partition_point(|d| d.t <= now);
        for i in lo..upper {
            let d = &mut plan.items[i];
            if now > d.t + d.travel {
                continue;
            }
            let xf = (sx + sw) as f64 - (now - d.t) * speed as f64;
            if xf > (sx + sw) as f64 || (xf + d.w as f64) < sx as f64 {
                continue;
            }
            let x = xf as f32;
            let y = sy + top_pad + d.lane as f32 * lh;
            let mut drawn = false;
            if allow_cache {
                if d.bmp.is_none() {
                    if d.layout.is_none() {
                        let (_, text) = &model.danmaku_items[d.idx];
                        let fmt = self.fmt(base, 600, 0, 1, false);
                        let wide: Vec<u16> = text.encode_utf16().collect();
                        d.layout = self.dwrite.CreateTextLayout(&wide, &fmt, d.w + 8.0, lh).ok();
                    }
                    let pw = (((d.w + 8.0) * scale).ceil() as u32).max(1);
                    let ph = ((lh * scale).ceil() as u32).max(1);
                    let props = d2d::D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: d2dc::D2D1_PIXEL_FORMAT {
                            format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            alphaMode: d2dc::D2D1_ALPHA_MODE_PREMULTIPLIED,
                        },
                        dpiX: 96.0 * scale,
                        dpiY: 96.0 * scale,
                        bitmapOptions: d2d::D2D1_BITMAP_OPTIONS_TARGET,
                        colorContext: std::mem::ManuallyDrop::new(None),
                    };
                    let size = d2dc::D2D_SIZE_U { width: pw, height: ph };
                    if let Ok(bmp) = self.dm_ctx.CreateBitmap(size, None, 0, &props) {
                        if let Ok(img) = bmp.cast::<d2d::ID2D1Image>() {
                            self.dm_ctx.SetTarget(&img);
                            let _ = self.dm_ctx.SetDpi(96.0 * scale, 96.0 * scale);
                            self.dm_ctx.BeginDraw();
                            let _ = self.dm_ctx.Clear(Some(&d2dc::D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
                            let _ = self.dm_ctx.SetTransform(&Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 });
                            if let Some(l) = d.layout.as_ref() {
                                let _ = self.dm_ctx.DrawTextLayout(
                                    d2dc::D2D_POINT_2F { x: 1.4, y: 1.4 },
                                    l,
                                    &self.dm_shadow,
                                    d2d::D2D1_DRAW_TEXT_OPTIONS_CLIP,
                                );
                                let _ = self.dm_ctx.DrawTextLayout(
                                    d2dc::D2D_POINT_2F { x: 0.0, y: 0.0 },
                                    l,
                                    &self.dm_white,
                                    d2d::D2D1_DRAW_TEXT_OPTIONS_CLIP,
                                );
                            }
                            let _ = self.dm_ctx.EndDraw(None, None);
                            self.dm_ctx.SetTarget(None::<&d2d::ID2D1Image>);
                            d.bmp = Some(bmp);
                            d.layout = None;
                            new_bmps += 1;
                        }
                    }
                }
                if let Some(b) = d.bmp.as_ref() {
                    // v1.0.74：位图按设备像素 1:1 对齐绘制，消除移动时亚像素重采样模糊。
                    // 位置吸附到设备像素整数边界；目标逻辑尺寸=位图像素尺寸/scale，
                    // 经 ctx(base_s=scale) 变换后设备下恰好 pw×ph，无缩放重采样。
                    let pw = (((d.w + 8.0) * scale).ceil() as u32).max(1) as f32;
                    let ph = ((lh * scale).ceil() as u32).max(1) as f32;
                    let left = (xf * scale as f64).round() as f32 / scale;
                    let top = (y as f64 * scale as f64).round() as f32 / scale;
                    let dst = d2dc::D2D_RECT_F { left, top, right: left + pw / scale, bottom: top + ph / scale };
                    let _ = self.ctx.DrawBitmap(
                        b,
                        Some(&dst),
                        alpha.clamp(0.0, 1.0),
                        d2d::D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                    drawn = true;
                }
            }
            if !drawn {
                if d.layout.is_none() {
                    let (_, text) = &model.danmaku_items[d.idx];
                    let fmt = self.fmt(base, 600, 0, 1, false);
                    let wide: Vec<u16> = text.encode_utf16().collect();
                    d.layout = self.dwrite.CreateTextLayout(&wide, &fmt, d.w + 8.0, lh).ok();
                }
                if let Some(l) = d.layout.as_ref() {
                    let sh = solid(&self.ctx, 0.0, 0.0, 0.0, 0.55 * alpha);
                    let wh = solid(&self.ctx, 1.0, 1.0, 1.0, 0.96 * alpha);
                    let _ = self.ctx.DrawTextLayout(
                        d2dc::D2D_POINT_2F { x: x + 1.4, y: y + 1.4 },
                        l,
                        &sh,
                        d2d::D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                    let _ = self.ctx.DrawTextLayout(d2dc::D2D_POINT_2F { x, y }, l, &wh, d2d::D2D1_DRAW_TEXT_OPTIONS_CLIP);
                }
            }
        }
        if new_bmps > 0 {
            plan.cached_bmps += new_bmps;
        }
        drop(plan);
        let _ = self.ctx.PopAxisAlignedClip();
    }

    unsafe fn draw_dm_menu(&self, model: &UiModel, cw: f32, ch: f32, full: bool, comments_open: bool) {
        let (x, y, w, h) = dm_menu_rect(cw, ch, full, comments_open, model.quality, model.speed);
        self.fill_rr(x + 1.0, y + 3.0, w, h, 10.0, &self.pal.black_a);
        self.fill_rr(x, y, w, h, 10.0, &self.pal.panel);
        let edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.08);
        let rr = d2d::D2D1_ROUNDED_RECT {
            rect: d2dc::D2D_RECT_F { left: x + 0.5, top: y + 0.5, right: x + w - 0.5, bottom: y + h - 0.5 },
            radiusX: 10.0,
            radiusY: 10.0,
        };
        let _ = self.ctx.DrawRoundedRectangle(&rr, &edge, 1.0, None);
        let op = if model.danmaku_opacity > 0.85 {
            "不透明度：100%"
        } else if model.danmaku_opacity > 0.55 {
            "不透明度：70%"
        } else {
            "不透明度：40%"
        };
        let area = ["显示区域：顶部", "显示区域：上半屏", "显示区域：全屏"][(model.danmaku_area as usize).min(2)];
        let scale = ["字号：小", "字号：标准", "字号：大"][(model.danmaku_scale as usize).min(2)];
        for (i, label) in [op, area, scale].iter().enumerate() {
            let r = dm_menu_item_rect(cw, ch, full, comments_open, model.quality, model.speed, i);
            if hover(model.mouse, r) {
                self.fill_rr(r.0, r.1, r.2, r.3, 6.0, &self.pal.hover);
            }
            self.text(label, 14.0, 400, 0, 1, false, r.0 + 12.0, r.1, r.2 - 24.0, r.3, &self.pal.sub);
        }
    }

    unsafe fn draw_context_menu(&self, model: &UiModel, cw: f32, ch: f32, pos: (f32, f32)) {
        let live = model.live_room.open;
        let items: &[&str] = if live { &LIVE_CTX_MENU_ITEMS } else { &CTX_MENU_ITEMS };
        let count = items.len();
        let (x, y, w, h) = ctx_menu_rect_n(cw, ch, pos, count);
        self.fill_rr(x + 1.0, y + 3.0, w, h, 10.0, &self.pal.black_a);
        self.fill_rr(x, y, w, h, 10.0, &self.pal.panel);
        let edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.08);
        let rr = d2d::D2D1_ROUNDED_RECT {
            rect: d2dc::D2D_RECT_F { left: x + 0.5, top: y + 0.5, right: x + w - 0.5, bottom: y + h - 0.5 },
            radiusX: 10.0,
            radiusY: 10.0,
        };
        let _ = self.ctx.DrawRoundedRectangle(&rr, &edge, 1.0, None);
        for i in 0..count {
            let r = ctx_menu_item_rect_n(cw, ch, pos, count, i);
            let hot = hover(model.mouse, r);
            if hot {
                self.fill_rr(r.0, r.1, r.2, r.3, 6.0, &self.pal.hover);
            }
            self.text(items[i], 14.0, 400, 0, 1, false, r.0 + 14.0, r.1, r.2 - 20.0, r.3, &self.pal.text);
            // 1.0.32: 自动重播为开关项，右侧显示当前状态（开启为品牌红）。
            if !live && i == 4 {
                let (st, col) = if model.auto_replay { ("已开启", &self.pal.red) } else { ("已关闭", &self.pal.weak) };
                self.text(st, 12.0, 500, 2, 1, false, r.0, r.1, r.2 - 14.0, r.3, col);
            }
            // v1.0.87：性能监测开关项（主播放器右键 i=6 / 直播间右键 i=0），与设置页第 0 项共用同一状态（perf_hud_on）。
            if (live && i == 0) || (!live && i == 6) {
                let (st, col) = if model.perf_hud_on { ("已开启", &self.pal.red) } else { ("已关闭", &self.pal.weak) };
                self.text(st, 12.0, 500, 2, 1, false, r.0, r.1, r.2 - 14.0, r.3, col);
            }
        }
    }

    /// 1.0.27: 评论选中文字后的右键复制浮层（单按钮，贴近鼠标并夹在窗口内）。
    unsafe fn draw_comment_sel_menu(&self, model: &UiModel, cw: f32, ch: f32, pos: (f32, f32)) {
        let _fg_c = font_scope(model.font_comment_level);
        let (x, y, w, h) = comment_sel_menu_rect(cw, ch, pos);
        self.fill_rr(x + 1.0, y + 3.0, w, h, 9.0, &self.pal.black_a);
        self.fill_rr(x, y, w, h, 9.0, &self.pal.panel);
        let edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.10);
        let rr = d2d::D2D1_ROUNDED_RECT {
            rect: d2dc::D2D_RECT_F { left: x + 0.5, top: y + 0.5, right: x + w - 0.5, bottom: y + h - 0.5 },
            radiusX: 9.0,
            radiusY: 9.0,
        };
        let _ = self.ctx.DrawRoundedRectangle(&rr, &edge, 1.0, None);
        let hot = hover(model.mouse, (x, y, w, h));
        if hot {
            self.fill_rr(x + 3.0, y + 3.0, w - 6.0, h - 6.0, 6.0, &self.pal.hover);
        }
        self.text("复制", 13.5, 500, 1, 1, false, x, y, w, h, &self.pal.text);
    }

    unsafe fn draw_share_panel(&self, model: &UiModel, cw: f32, ch: f32) {
        let scrim = solid(&self.ctx, 0.0, 0.0, 0.0, 0.55);
        self.fill_r(0.0, 0.0, cw, ch, &scrim);
        let (x, y, w, h) = share_panel_rect(cw, ch);
        self.fill_rr(x + 2.0, y + 4.0, w, h, 14.0, &self.pal.black_a);
        self.fill_rr(x, y, w, h, 14.0, &self.pal.panel);
        self.text("分享视频", 16.0, 600, 0, 1, false, x + 20.0, y, w - 80.0, 48.0, &self.pal.text);
        let cr = share_close_rect(cw, ch);
        if hover(model.mouse, cr) {
            self.fill_circle(cr.0 + 14.0, cr.1 + 14.0, 14.0, &self.pal.hover);
        }
        self.icon(&self.icons.close, cr.0 + 6.0, cr.1 + 6.0, 16.0, &self.pal.sub, 1.5);
        // QR tile (local QR matrix, white quiet zone)
        let qs = 168.0f32;
        let qx = x + (w - qs) * 0.5;
        let qy = y + 58.0;
        let white = solid(&self.ctx, 1.0, 1.0, 1.0, 1.0);
        self.fill_rr(qx - 10.0, qy - 10.0, qs + 20.0, qs + 20.0, 10.0, &white);
        if let Some((n, modules)) = model.share_qr {
            let n = n.max(1);
            if modules.len() >= n * n {
                let cell = qs / n as f32;
                let black = solid(&self.ctx, 0.0, 0.0, 0.0, 1.0);
                for r in 0..n {
                    let mut c = 0usize;
                    while c < n {
                        if modules[r * n + c] {
                            let start = c;
                            while c < n && modules[r * n + c] {
                                c += 1;
                            }
                            self.fill_r(qx + start as f32 * cell, qy + r as f32 * cell, (c - start) as f32 * cell, cell, &black);
                        } else {
                            c += 1;
                        }
                    }
                }
            }
        } else {
            self.text("二维码生成中…", 13.0, 400, 1, 1, false, qx, qy, qs, qs, &self.pal.weak);
        }
        // link line
        let link = fit_text(model.share_url, w - 48.0, 12.5);
        self.text(&link, 12.5, 400, 1, 1, false, x + 24.0, qy + qs + 18.0, w - 48.0, 20.0, &self.pal.sub);
        // buttons
        for (r, label, primary) in [
            (share_copy_link_rect(cw, ch), "复制链接", true),
            (share_copy_token_rect(cw, ch), "复制口令", false),
        ] {
            let hot = hover(model.mouse, r);
            if primary {
                let bg = if hot { solid(&self.ctx, 0.89, 0.17, 0.33, 1.0) } else { solid(&self.ctx, 0.996, 0.173, 0.333, 1.0) };
                self.fill_rr(r.0, r.1, r.2, r.3, 19.0, &bg);
            } else {
                self.fill_rr(r.0, r.1, r.2, r.3, 19.0, &self.pal.input);
            }
            self.text(label, 14.0, 600, 1, 1, false, r.0, r.1, r.2, r.3, &self.pal.text);
        }
        self.text("用抖音 App 扫码，或复制链接 / 口令分享给好友", 12.0, 400, 1, 1, false, x + 20.0, y + h - 30.0, w - 40.0, 18.0, &self.pal.weak);
    }

    unsafe fn draw_browse_detail_back(&self, model: &UiModel, cw: f32, ch: f32) {
        let r = browse_detail_back_rect(cw, ch);
        let hot = hover(model.mouse, r);
        let bg = if hot { solid(&self.ctx, 0.0, 0.0, 0.0, 0.72) } else { solid(&self.ctx, 0.0, 0.0, 0.0, 0.58) };
        self.fill_rr(r.0, r.1, r.2, r.3, 17.0, &bg);
        let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
        let cx = r.0 + 22.0;
        let cy = r.1 + r.3 * 0.5;
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cx + 3.5, y: cy - 5.5 }, d2dc::D2D_POINT_2F { x: cx - 2.0, y: cy }, &self.pal.text, 1.7, &st);
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cx - 2.0, y: cy }, d2dc::D2D_POINT_2F { x: cx + 3.5, y: cy + 5.5 }, &self.pal.text, 1.7, &st);
        self.text("返回列表", 13.0, 500, 0, 1, false, r.0 + 32.0, r.1, r.2 - 38.0, r.3, &self.pal.text);
    }

    unsafe fn browse_thumb_badges(&self, x: f32, y: f32, w: f32, h: f32, digg: u64, dur_ms: i64) {
        if w < 80.0 || h < 50.0 { return; }
        let dur_s = (dur_ms / 1000).max(0) as f64;
        let ds = fmt_time(dur_s);
        let dw = est_text_w(&ds, 11.0) + 12.0;
        self.fill_rr(x + w - dw - 7.0, y + h - 24.0, dw, 17.0, 4.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.62));
        self.text(&ds, 11.0, 500, 1, 1, false, x + w - dw - 7.0, y + h - 24.0, dw, 17.0, &self.pal.text);
        let like = fmt_count(digg);
        let lw = est_text_w(&like, 11.5) + 22.0;
        self.fill_rr(x + 7.0, y + h - 25.0, lw, 18.0, 9.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.42));
        self.icon(&self.icons.heart, x + 13.0, y + h - 21.5, 11.0, &self.pal.text, 1.5);
        self.text(&like, 11.5, 500, 0, 1, false, x + 27.0, y + h - 25.0, lw - 28.0, 18.0, &self.pal.text);
    }

    /// 严格两行自动换行 + DirectWrite 字符级省略号截断（SetTrimming）：不会多出第 3 行残边。
    /// 独立 trim_texts 缓存，避免污染共享 cached_layout（无 SetTrimming 的普通文本不受影响）。
    #[allow(clippy::too_many_arguments)]
    unsafe fn text_2line_ellipsis(&self, s: &str, size: f32, weight: i32, x: f32, y: f32, w: f32, h: f32, brush: &d2d::ID2D1SolidColorBrush) {
        if s.is_empty() || w <= 1.0 || h <= 1.0 {
            return;
        }
        let eff_size = size * font_scale();
        let key = (s.to_string(), weight, (eff_size * 100.0).round() as u32, (w * 2.0).round() as u32, (h * 2.0).round() as u32);
        let mut cache = self.trim_texts.borrow_mut();
        let layout = if let Some(l) = cache.get(&key) {
            Some(l.clone())
        } else {
            let fmt = self.fmt(eff_size, weight, 0, 0, true);
            let trim = dw::DWRITE_TRIMMING {
                granularity: dw::DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                delimiter: 0x2026, // '…'
                delimiterCount: 1,
            };
            let wide: Vec<u16> = s.encode_utf16().collect();
            match self.dwrite.CreateTextLayout(&wide, &fmt, w.max(1.0), h.max(1.0)) {
                Ok(l) => {
                    let _ = l.SetTrimming(&trim, None::<&dw::IDWriteInlineObject>);
                    if cache.len() >= 512 {
                        if let Some(k) = cache.keys().next().cloned() {
                            cache.remove(&k);
                        }
                    }
                    cache.insert(key, l.clone());
                    Some(l)
                }
                Err(_) => None,
            }
        };
        if let Some(l) = layout {
            let _ = self.ctx.DrawTextLayout(d2dc::D2D_POINT_2F { x, y }, &l, brush, d2d::D2D1_DRAW_TEXT_OPTIONS_CLIP);
        }
    }

    /// 搜索页卡片角标（对齐官方图二）：底部轻压暗 + 左下心形点赞（无药丸底）+ 右下黑底 mm:ss 时长胶囊。
    unsafe fn search_card_badges(&self, x: f32, y: f32, w: f32, h: f32, digg: u64, dur_ms: i64) {
        if w < 80.0 || h < 50.0 { return; }
        self.fill_bottom_scrim(x, w, y + h - 50.0, y + h);
        let ds = fmt_time_pad((dur_ms / 1000).max(0) as f64);
        let dw = est_text_w(&ds, 11.5) + 12.0;
        self.fill_rr(x + w - dw - 10.0, y + h - 29.0, dw, 19.0, 4.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.58));
        self.text(&ds, 11.5, 500, 1, 1, false, x + w - dw - 10.0, y + h - 29.0, dw, 19.0, &self.pal.text);
        let like = fmt_count(digg);
        let lw = est_text_w(&like, 12.0) + 2.0;
        self.icon(&self.icons.heart, x + 12.0, y + h - 28.0, 14.0, &self.pal.text, 1.4);
        self.text_shadow(&like, 12.0, 500, 0, 1, false, x + 29.0, y + h - 30.0, lw.max(20.0), 20.0, &self.pal.text);
    }

    unsafe fn draw_browse_page(&self, model: &UiModel, cw: f32, ch: f32) {
        match model.browse_page {
            BROWSE_SEARCH => self.draw_browse_search(model, cw, ch),
            BROWSE_PICKS => self.draw_browse_picks(model, cw, ch),
            BROWSE_LIVE => self.draw_browse_live(model, cw, ch),
            _ => {}
        }
    }

    unsafe fn draw_browse_search(&self, model: &UiModel, cw: f32, ch: f32) {
        // 对齐官方图二：搜索页整页与顶栏同为 #161823 底色。
        let page_bg = self.pal.bg0.clone();
        self.fill_r(0.0, TOP_H, cw, (ch - TOP_H).max(0.0), &page_bg);
        let in_r = |r: (f32, f32, f32, f32)| {
            model.mouse.map(|(mx, my)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3).unwrap_or(false)
        };
        let tab_inactive_col = solid(&self.ctx, 197.0 / 255.0, 197.0 / 255.0, 200.0 / 255.0, 1.0);
        // ---- tabs: 综合 / 视频 / 用户 / 直播（选中红字 #FE2C55 无下划线，左对齐网格左缘）
        for (i, label) in SEARCH_TABS.iter().enumerate() {
            let r = browse_search_tab_rect(cw, i);
            let sel = model.search_tab as usize == i;
            let hot = in_r(r);
            let col = if sel { &self.pal.red } else if hot { &self.pal.text } else { &tab_inactive_col };
            self.text(label, 15.0, if sel { 600 } else { 400 }, 0, 1, false, r.0, r.1, r.2, r.3, col);
        }
        // ---- 多列 / 单列 segmented toggle + 筛选（与 tabs 同行右对齐到网格右缘）
        let r_multi = search_cols_rect(cw, false);
        let r_single = search_cols_rect(cw, true);
        let seg_bg = solid(&self.ctx, 30.0 / 255.0, 31.0 / 255.0, 41.0 / 255.0, 1.0);
        self.fill_rr(r_multi.0, r_multi.1, (r_single.0 + r_single.2) - r_multi.0, r_multi.3, 6.0, &seg_bg);
        for (r, label, is_single) in [(&r_multi, "多列", false), (&r_single, "单列", true)] {
            let sel = model.browse_single == is_single;
            let hot = in_r(*r);
            if sel {
                self.fill_rr(r.0 + 1.0, r.1 + 1.0, r.2 - 2.0, r.3 - 2.0, 5.0, &solid(&self.ctx, 57.0 / 255.0, 58.0 / 255.0, 68.0 / 255.0, 1.0));
            } else if hot {
                self.fill_rr(r.0 + 1.0, r.1 + 1.0, r.2 - 2.0, r.3 - 2.0, 5.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.05));
            }
            self.text(label, 12.0, if sel { 500 } else { 400 }, 1, 1, false, r.0, r.1, r.2, r.3, if sel || hot { &self.pal.text } else { &self.pal.sub });
        }
        let fr = search_filter_rect(cw);
        let fhot = in_r(fr) || model.search_filter_open;
        self.fill_rr(fr.0, fr.1, fr.2, fr.3, 6.0, if fhot { &self.pal.search_bg } else { &seg_bg });
        self.text("筛选", 12.0, 400, 0, 1, false, fr.0 + 10.0, fr.1, 28.0, fr.3, if fhot { &self.pal.text } else { &tab_inactive_col });
        {
            let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
            let cx = fr.0 + fr.2 - 11.0;
            let cy = fr.1 + fr.3 * 0.5 + 0.5;
            let d = if model.search_filter_open { -1.5 } else { 1.5 };
            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cx - 3.2, y: cy - d }, d2dc::D2D_POINT_2F { x: cx, y: cy + d }, &self.pal.sub, 1.3, &st);
            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cx, y: cy + d }, d2dc::D2D_POINT_2F { x: cx + 3.2, y: cy - d }, &self.pal.sub, 1.3, &st);
        }
        // ---- 筛选胶囊（guide_search_words 短词；选中暗红底 #2E1A28 + 红字 #FE2C55，未选中 #393A44 + 白字）
        let chips = model.search_chips;
        for (i, r) in search_chip_rects(cw, chips).into_iter().enumerate() {
            if i >= chips.len() { break; }
            let sel = i == model.search_chip_active;
            let hot = in_r(r);
            let bg = if sel {
                solid(&self.ctx, 46.0 / 255.0, 26.0 / 255.0, 40.0 / 255.0, 1.0)
            } else if hot {
                solid(&self.ctx, 70.0 / 255.0, 71.0 / 255.0, 84.0 / 255.0, 1.0)
            } else {
                solid(&self.ctx, 57.0 / 255.0, 58.0 / 255.0, 68.0 / 255.0, 1.0)
            };
            self.fill_rr(r.0, r.1, r.2, r.3, 6.0, &bg);
            let col = if sel { &self.pal.red } else { &self.pal.text };
            self.text(&chips[i], 12.0, if sel { 500 } else { 400 }, 1, 1, false, r.0, r.1, r.2, r.3, col);
        }
        if model.search_tab == 2 {
            // v1.0.72 U08：用户搜索结果列表
            let top = search_users_top(cw, chips);
            let _ = self.ctx.PushAxisAlignedClip(
                &d2dc::D2D_RECT_F { left: 0.0, top, right: cw, bottom: ch },
                d2d::D2D1_ANTIALIAS_MODE_ALIASED,
            );
            let n = model.search_users.len();
            if n == 0 {
                let (msg, col) = if let Some(e) = model.search_users_error {
                    (e.to_string(), &self.pal.sub)
                } else if model.search_users_loading {
                    ("正在搜索用户…".to_string(), &self.pal.sub)
                } else {
                    ("没有找到相关用户".to_string(), &self.pal.weak)
                };
                self.text(&msg, 14.0, 400, 1, 1, true, 0.0, top + 80.0, cw, 40.0, col);
            } else {
                for i in 0..n {
                    let r = browse_search_user_row_rect(cw, ch, chips, i, model.search_users_scroll);
                    if r.1 + r.3 < top - 2.0 || r.1 > ch + 2.0 {
                        continue;
                    }
                    let u = &model.search_users[i];
                    let hot = in_r(r);
                    let bg = if hot { solid(&self.ctx, 1.0, 1.0, 1.0, 0.08) } else { solid(&self.ctx, 1.0, 1.0, 1.0, 0.035) };
                    self.fill_rr(r.0, r.1, r.2, r.3 - 2.0, 10.0, &bg);
                    let ax = r.0 + 40.0;
                    let ay = r.1 + 38.0;
                    if !(u.avatar.is_empty() || self.draw_avatar_url(u.avatar, ax, ay, 22.0)) {
                        self.fill_circle(ax, ay, 22.0, &self.pal.input);
                        self.icon(&self.icons.person, ax - 11.0, ay - 11.0, 22.0, &self.pal.sub, 1.5);
                    }
                    let nx = r.0 + 76.0;
                    let tw = (r.2 - 76.0 - 96.0).max(90.0);
                    let name = fit_text(u.nickname, tw, 15.0);
                    self.text(&name, 15.0, 600, 0, 1, false, nx, r.1 + 9.0, tw, 22.0, &self.pal.text);
                    let mut meta = String::new();
                    if !u.unique_id.is_empty() {
                        meta.push_str(&format!("抖音号：{}", u.unique_id));
                    }
                    if u.follower_count > 0 {
                        if !meta.is_empty() {
                            meta.push_str("  ·  ");
                        }
                        meta.push_str(&format!("{}粉丝", fmt_count(u.follower_count)));
                    }
                    if !u.verify.is_empty() {
                        if !meta.is_empty() {
                            meta.push_str("  ·  ");
                        }
                        meta.push_str(u.verify);
                    }
                    if !meta.is_empty() {
                        let m = fit_text(&meta, tw, 11.5);
                        self.text(&m, 11.5, 400, 0, 1, false, nx, r.1 + 32.0, tw, 18.0, &self.pal.weak);
                    }
                    if !u.signature.is_empty() {
                        let sg = fit_text(u.signature, tw, 12.0);
                        self.text(&sg, 12.0, 400, 0, 1, false, nx, r.1 + 51.0, tw, 18.0, &self.pal.sub);
                    }
                    self.text("查看主页 ›", 12.0, 400, 1, 1, false, r.0 + r.2 - 98.0, r.1, 86.0, r.3, &self.pal.weak);
                }
                if model.search_users_loading {
                    self.text("正在加载更多…", 12.0, 400, 1, 1, false, 0.0, ch - 36.0, cw, 24.0, &self.pal.weak);
                } else if !model.search_users_has_more && n > 0 {
                    self.text("— 没有更多用户了 —", 12.0, 400, 1, 1, false, 0.0, top + n as f32 * SEARCH_USER_ROW_H - model.search_users_scroll + 6.0, cw, 24.0, &self.pal.weak);
                }
            }
            let _ = self.ctx.PopAxisAlignedClip();
            self.draw_search_filter_dropdown(model, cw);
            return;
        }
        if model.search_tab == 3 {
            self.text("直播搜索暂未接入，先看看综合 / 视频结果", 14.0, 400, 1, 1, true, 0.0, TOP_H + 180.0, cw, 40.0, &self.pal.weak);
            self.draw_search_filter_dropdown(model, cw);
            return;
        }
        let n = model.browse_cards.len();
        let m = search_grid_metrics(cw, ch, chips, model.search_related.len(), n, model.browse_single);
        let clip_top = m.top;
        let _ = self.ctx.PushAxisAlignedClip(
            &d2dc::D2D_RECT_F { left: 0.0, top: clip_top, right: cw, bottom: ch },
            d2d::D2D1_ANTIALIAS_MODE_ALIASED,
        );
        let card_bg = solid(&self.ctx, 37.0 / 255.0, 38.0 / 255.0, 50.0 / 255.0, 1.0);
        let card_bg_hot = solid(&self.ctx, 45.0 / 255.0, 46.0 / 255.0, 60.0 / 255.0, 1.0);
        let author_col = solid(&self.ctx, 168.0 / 255.0, 168.0 / 255.0, 173.0 / 255.0, 1.0);
        if n == 0 {
            if model.browse_loading && model.browse_error.is_none() {
                // 官方 skeletonNum 骨架屏：点击搜索立即出现 2 行竖版骨架卡片，取代空白等待。
                for slot in 0..(m.cols * 2) {
                    let (rx, ry0, rw, rh) = search_slot_rect(&m, slot);
                    let ry = ry0 - model.browse_scroll;
                    if ry > ch + 2.0 { continue; }
                    self.fill_rr(rx, ry, rw, rh, 8.0, &card_bg);
                    let sk = solid(&self.ctx, 48.0 / 255.0, 50.0 / 255.0, 62.0 / 255.0, 1.0);
                    self.fill_rr(rx, ry, rw, m.thumb_h, 8.0, &sk);
                    self.fill_rr(rx + 12.0, ry + m.thumb_h + 12.0, rw * 0.82, 11.0, 4.0, &sk);
                    self.fill_rr(rx + 12.0, ry + m.thumb_h + 29.0, rw * 0.58, 11.0, 4.0, &sk);
                    self.fill_rr(rx + 12.0, ry + m.card_h - 22.0, rw * 0.45, 10.0, 4.0, &sk);
                }
            } else {
                let (msg, col) = if let Some(e) = model.browse_error {
                    (e.to_string(), &self.pal.sub)
                } else if model.search_tab == 0 {
                    ("没有找到相关结果，试试切换「视频」或「用户」页签".to_string(), &self.pal.weak)
                } else {
                    ("没有找到相关视频".to_string(), &self.pal.weak)
                };
                self.text(&msg, 14.0, 400, 1, 1, true, m.x0, ch * 0.42, m.w, 40.0, &col);
            }
        } else {
            for slot in 0..m.slots {
                let (rx, ry0, rw, rh) = search_slot_rect(&m, slot);
                let ry = ry0 - model.browse_scroll;
                if ry + rh < clip_top - 2.0 || ry > ch + 2.0 { continue; }
                if m.related_slot == Some(slot) {
                    self.fill_rr(rx, ry, rw, rh, 8.0, &card_bg);
                    self.text("相关搜索", 14.0, 500, 0, 1, false, rx + 14.0, ry + 12.0, rw - 28.0, 26.0, &self.pal.text);
                    let terms = model.search_related.len().min(8);
                    for i in 0..terms {
                        let r0 = search_related_row_rect(&m, slot, i);
                        let r = (r0.0, r0.1 - model.browse_scroll, r0.2, r0.3);
                        let hot = in_r(r);
                        if hot {
                            self.fill_rr(r.0, r.1, r.2, r.3, 6.0, &self.pal.hover);
                        }
                        let iy = r.1 + (r.3 - 14.0) * 0.5;
                        self.icon(&self.icons.search, r.0 + 8.0, iy, 14.0, &self.pal.weak, 1.4);
                        self.text(&model.search_related[i], 12.5, 400, 0, 1, false, r.0 + 28.0, r.1, (r.2 - 34.0).max(20.0), r.3, if hot { &self.pal.text } else { &self.pal.sub });
                    }
                    continue;
                }
                let idx = match search_slot_video_idx(&m, slot) { Some(v) => v, None => continue };
                if idx >= n { continue; }
                let c = &model.browse_cards[idx];
                let hot = in_r((rx, ry, rw, rh));
                if m.single {
                    let bg = if hot { &card_bg_hot } else { &card_bg };
                    self.fill_rr(rx, ry, rw, rh, 10.0, bg);
                    let tw = (m.card_w * 0.24).clamp(150.0, 260.0);
                    let tx = rx + 8.0;
                    let ty = ry + 8.0;
                    let th = rh - 16.0;
                    self.fill_rr(tx, ty, tw, th, 8.0, &self.pal.input);
                    let _ = self.draw_image_cover(&c.cover, tx, ty, tw, th);
                    self.browse_thumb_badges(tx, ty, tw, th, c.digg, c.duration_ms);
                    let ox = tx + tw + 14.0;
                    let ow = (rx + rw - ox - 14.0).max(60.0);
                    self.text_2line_ellipsis(&c.title, 15.0, 500, ox, ry + 12.0, ow, 44.0, &self.pal.text);
                    let meta = format!("@{} · {}", c.author, c.meta);
                    self.text(&meta, 12.5, 400, 0, 1, false, ox, ry + rh - 34.0, (ow).min(est_text_w(&meta, 12.5) + 4.0), 20.0, &author_col);
                } else {
                    // 官方竖版 3:4 封面全幅 center-crop（无黑边）+ #252632 圆角卡底文字区。
                    self.fill_rr(rx, ry, rw, rh, 8.0, if hot { &card_bg_hot } else { &card_bg });
                    self.fill_rr(rx, ry, rw, m.thumb_h, 8.0, &self.pal.input);
                    let _ = self.draw_image_cover(&c.cover, rx, ry, rw, m.thumb_h);
                    if hot {
                        self.fill_rr(rx, ry, rw, m.thumb_h, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
                    }
                    self.search_card_badges(rx, ry, rw, m.thumb_h, c.digg, c.duration_ms);
                    self.text_2line_ellipsis(&c.title, 14.0, 500, rx + 12.0, ry + m.thumb_h + 7.0, rw - 24.0, 44.0, &self.pal.text);
                    let meta = fit_text(&format!("@{} · {}", c.author, c.meta), rw - 24.0, 12.0);
                    self.text(&meta, 12.0, 400, 0, 1, false, rx + 12.0, ry + m.thumb_h + 52.0, rw - 24.0, 20.0, &author_col);
                }
            }
            if model.browse_loading && n > 0 {
                self.text("正在加载更多…", 12.0, 400, 1, 1, false, m.x0, ch - 24.0, 120.0, 20.0, &self.pal.weak);
            }
        }
        let _ = self.ctx.PopAxisAlignedClip();
        if let Some((tx, ty, tw, th)) = browse_scroll_thumb(cw, ch, BROWSE_SEARCH, model.browse_scroll, m.scroll_h) {
            self.fill_rr(tx, ty, tw, th, 2.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.28));
        }
           self.draw_search_filter_dropdown(model, cw);
    }


    unsafe fn draw_search_filter_dropdown(&self, model: &UiModel, cw: f32) {
        if !model.search_filter_open {
            return;
        }
        let in_r = |r: (f32, f32, f32, f32)| {
            model.mouse.map(|(mx, my)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3).unwrap_or(false)
        };
        let (mx0, my0, mw0, mh0) = search_filter_menu_rect(cw);
        self.fill_rr(mx0 + 1.0, my0 + 4.0, mw0, mh0, 10.0, &self.pal.black_a);
        self.fill_rr(mx0, my0, mw0, mh0, 10.0, &solid(&self.ctx, 37.0 / 255.0, 38.0 / 255.0, 50.0 / 255.0, 1.0));
        let edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.10);
        let rr = d2d::D2D1_ROUNDED_RECT {
            rect: d2dc::D2D_RECT_F { left: mx0 + 0.5, top: my0 + 0.5, right: mx0 + mw0 - 0.5, bottom: my0 + mh0 - 0.5 },
            radiusX: 10.0, radiusY: 10.0,
        };
        let _ = self.ctx.DrawRoundedRectangle(&rr, &edge, 1.0, None);
        for i in 0..SEARCH_FILTER_MENU_ITEMS.len() {
            let r = search_filter_option_rect(cw, i);
            let sel = search_filter_option_selected(i, model.search_filter_sort_val, model.search_filter_time_val);
            let hot = in_r(r);
            if sel {
                self.fill_rr(r.0, r.1, r.2, r.3, 6.0, &self.pal.hover);
            } else if hot {
                self.fill_rr(r.0, r.1, r.2, r.3, 6.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.05));
            }
            let col = if sel { &self.pal.red } else { &self.pal.text };
            self.text(SEARCH_FILTER_MENU_ITEMS[i], 12.5, if sel { 500 } else { 400 }, 0, 1, false, r.0 + 10.0, r.1, r.2 - 28.0, r.3, col);
            if sel {
                self.icon(&self.icons.check, r.0 + r.2 - 24.0, r.1 + 8.0, 14.0, &self.pal.red, 1.8);
            }
        }
    
    }

    unsafe fn draw_browse_picks(&self, model: &UiModel, cw: f32, ch: f32) {
        let page_bg = solid(&self.ctx, 0.063, 0.071, 0.102, 1.0); // #10121a
        self.fill_r(NAV_W, TOP_H, (cw - NAV_W).max(0.0), (ch - TOP_H).max(0.0), &page_bg);
        let in_r = |r: (f32, f32, f32, f32)| {
            model.mouse.map(|(mx, my)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3).unwrap_or(false)
        };
        // ---- 精选分类标签（全部/公开课/游戏/二次元/音乐/美食/知识/体育）
        for (i, r) in pick_tab_rects(cw, ch, false, false).into_iter().enumerate() {
            let label = crate::feed::PICK_TABS.get(i).map(|x| x.1).unwrap_or("");
            let sel = model.pick_tab == i;
            let hot = in_r(r);
            if hot && !sel {
                self.fill_rr(r.0, r.1 + 2.0, r.2, r.3 - 4.0, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
            }
            let col = if sel { &self.pal.text } else { &self.pal.sub };
            self.text(label, 15.0, if sel { 600 } else { 400 }, 1, 1, false, r.0, r.1, r.2, r.3, col);
            if sel {
                let lw = est_text_w(label, 15.0).min(r.2 - 14.0);
                self.fill_rr(r.0 + (r.2 - lw) * 0.5, r.1 + r.3 - 5.0, lw, 3.0, 1.5, &self.pal.red);
            }
        }
        // ---- 混合信息流
        let clip_top = picks_top();
        let _ = self.ctx.PushAxisAlignedClip(
            &d2dc::D2D_RECT_F { left: NAV_W, top: clip_top, right: cw, bottom: ch },
            d2d::D2D1_ANTIALIAS_MODE_ALIASED,
        );
        let n = model.browse_cards.len();
        if n == 0 {
            if model.browse_loading && model.browse_error.is_none() {
                // 1:1 复刻：官方精选页加载骨架（左大播放卡 + 抖音 logo 占位 / 右侧 2 列卡片 / 下方 5 列卡片网格）
                let sk = solid(&self.ctx, 1.0, 1.0, 1.0, 0.055);
                let sk2 = solid(&self.ctx, 1.0, 1.0, 1.0, 0.032);
                for r in picks_card_rects(cw, 20) {
                    let y = r.y - model.browse_scroll;
                    if y + r.h < clip_top - 2.0 || y > ch + 2.0 {
                        continue;
                    }
                    if r.hero {
                        self.fill_rr(r.x, y, r.w, r.thumb_h, 12.0, &sk);
                        let ncx = r.x + r.w * 0.5;
                        let ncy = y + r.thumb_h * 0.5;
                        self.icon(&self.icons.note, ncx - 26.0, ncy - 26.0, 52.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.07), 1.5);
                    } else {
                        self.fill_rr(r.x, y, r.w, r.thumb_h, 8.0, &sk);
                        self.fill_rr(r.x, y + r.thumb_h + 8.0, r.w * 0.9, 12.0, 4.0, &sk2);
                        self.fill_rr(r.x, y + r.thumb_h + 26.0, r.w * 0.55, 10.0, 4.0, &sk2);
                    }
                }
            } else {
                let (msg, col) = if let Some(e) = model.browse_error {
                    (e.to_string(), &self.pal.sub)
                } else {
                    ("暂无精选内容".to_string(), &self.pal.weak)
                };
                self.text(&msg, 14.0, 400, 1, 1, true, NAV_W + 20.0, TOP_H + 180.0, (cw - NAV_W - 40.0).max(120.0), 40.0, col);
            }
        } else {
            for r in picks_card_rects(cw, n) {
                if r.idx >= n { continue; }
                let y = r.y - model.browse_scroll;
                if y + r.h < clip_top - 2.0 || y > ch + 2.0 { continue; }
                let c = &model.browse_cards[r.idx];
                let hot = in_r((r.x, y, r.w, r.h));
                if r.hero {
                    // 左侧大播放卡
                    self.fill_rr(r.x, y, r.w, r.thumb_h, 12.0, &self.pal.input);
                    let _ = self.draw_image_rect(&c.cover, r.x, y, r.w, r.thumb_h);
                    let _ = self.ctx.PushAxisAlignedClip(
                        &d2dc::D2D_RECT_F { left: r.x, top: y, right: r.x + r.w, bottom: y + r.thumb_h },
                        d2d::D2D1_ANTIALIAS_MODE_ALIASED,
                    );
                    self.pal.scrim.SetStartPoint(d2dc::D2D_POINT_2F { x: r.x, y: (y + r.thumb_h - 200.0).max(y) });
                    self.pal.scrim.SetEndPoint(d2dc::D2D_POINT_2F { x: r.x, y: y + r.thumb_h });
                    let gr = d2dc::D2D_RECT_F { left: r.x, top: (y + r.thumb_h - 200.0).max(y), right: r.x + r.w, bottom: y + r.thumb_h };
                    let _ = self.ctx.FillRectangle(&gr, &self.pal.scrim);
                    if hot {
                        self.fill_r(r.x, y, r.w, r.thumb_h, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.04));
                        let pcx = r.x + r.w * 0.5;
                        let pcy = y + r.thumb_h * 0.5 - 12.0;
                        self.fill_circle(pcx, pcy, 30.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.45));
                        self.icon(&self.icons.play, pcx - 12.0, pcy - 13.0, 24.0, &self.pal.text, 1.8);
                    }
                    // 底部信息：作者 · 时间 / 两行标题
                    let meta = format!("@{} · {}", c.author, c.meta);
                    let meta = fit_text(&meta, r.w - 40.0, 14.5);
                    self.text(&meta, 14.5, 500, 0, 1, false, r.x + 20.0, y + r.thumb_h - 132.0, r.w - 40.0, 22.0, &self.pal.text);
                    let title = fit_title_two(&c.title, 19.0, r.w - 48.0);
                    self.text(&title, 19.0, 600, 0, 0, true, r.x + 20.0, y + r.thumb_h - 106.0, r.w - 40.0, 52.0, &self.pal.text);
                    // 播放进度条 + 控件栏
                    let by = y + r.thumb_h - 36.0;
                    self.fill_rr(r.x + 20.0, by, r.w - 40.0, 3.0, 1.5, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.26));
                    self.fill_rr(r.x + 20.0, by, (r.w - 40.0) * 0.16, 3.0, 1.5, &self.pal.red);
                    self.fill_circle(r.x + 20.0 + (r.w - 40.0) * 0.16, by + 1.5, 4.5, &self.pal.text);
                    let cy = y + r.thumb_h - 20.0;
                    // 播放态图标（两竖条）
                    self.fill_rr(r.x + 22.0, cy - 7.0, 3.5, 14.0, 1.0, &self.pal.text);
                    self.fill_rr(r.x + 28.5, cy - 7.0, 3.5, 14.0, 1.0, &self.pal.text);
                    let ds = fmt_time((c.duration_ms / 1000).max(0) as f64);
                    let ts = format!("00:00 / {}", ds);
                    self.text(&ts, 12.5, 500, 0, 1, false, r.x + 42.0, cy - 10.0, 140.0, 20.0, &self.pal.text);
                    // 右侧小控件图标：列表 / 音量 / 放大
                    let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
                    let gy = cy - 6.0;
                    let gx = r.x + r.w - 82.0;
                    for k in 0..3 {
                        let ly = gy + k as f32 * 6.0 - 2.0;
                        let lw = if k == 2 { 8.0 } else { 13.0 };
                        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: gx, y: ly }, d2dc::D2D_POINT_2F { x: gx + lw, y: ly }, &self.pal.text, 1.5, &st);
                    }
                    let vx = gx + 38.0;
                    let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: vx + 1.0, y: gy - 2.0 }, d2dc::D2D_POINT_2F { x: vx + 5.0, y: gy - 6.0 }, &self.pal.text, 1.5, &st);
                    let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: vx + 1.0, y: gy + 4.0 }, d2dc::D2D_POINT_2F { x: vx + 5.0, y: gy + 8.0 }, &self.pal.text, 1.5, &st);
                    self.fill_rr(vx - 5.0, gy - 1.0, 5.0, 5.0, 1.0, &self.pal.text);
                    let ex = gx + 72.0;
                    for (ox, oy, sx, sy) in [(0.0f32, 0.0f32, 1.0f32, 1.0f32), (10.0, 0.0, -1.0, 1.0), (0.0, 10.0, 1.0, -1.0), (10.0, 10.0, -1.0, -1.0)] {
                        let px = ex + ox;
                        let py = gy - 2.0 + oy;
                        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: px, y: py }, d2dc::D2D_POINT_2F { x: px + sx * 4.0, y: py }, &self.pal.text, 1.5, &st);
                        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: px, y: py }, d2dc::D2D_POINT_2F { x: px, y: py + sy * 4.0 }, &self.pal.text, 1.5, &st);
                    }
                    let _ = self.ctx.PopAxisAlignedClip();
                } else {
                    // 普通卡片：封面 + 标题 + 作者
                    self.fill_rr(r.x, y, r.w, r.thumb_h, 8.0, &self.pal.input);
                    let _ = self.draw_image_rect(&c.cover, r.x, y, r.w, r.thumb_h);
                    if hot {
                        self.fill_rr(r.x, y, r.w, r.thumb_h, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
                        let pcx = r.x + r.w * 0.5;
                        let pcy = y + r.thumb_h * 0.5;
                        self.fill_circle(pcx, pcy, 24.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.42));
                        self.icon(&self.icons.play, pcx - 10.0, pcy - 11.0, 20.0, &self.pal.text, 1.8);
                    }
                    self.browse_thumb_badges(r.x, y, r.w, r.thumb_h, c.digg, c.duration_ms);
                    let title = fit_title_two(&c.title, 14.5, r.w);
                    self.text(&title, 14.5, 500, 0, 0, true, r.x, y + r.thumb_h + 7.0, r.w, 42.0, &self.pal.text);
                    let meta = format!("@{} · {}", c.author, c.meta);
                    let meta = fit_text(&meta, r.w, 12.5);
                    self.text(&meta, 12.5, 400, 0, 1, false, r.x, y + r.h - 20.0, r.w, 18.0, &self.pal.sub);
                }
            }
            if model.browse_loading && n > 0 {
                let ty = ch - 22.0;
                self.fill_r(NAV_W, ty, cw - NAV_W, 22.0, &page_bg);
                self.text("正在加载更多…", 12.0, 400, 1, 1, false, NAV_W, ty, cw - NAV_W, 22.0, &self.pal.weak);
            }
        }
        let _ = self.ctx.PopAxisAlignedClip();
        // 滚动条
        let max_s = picks_scroll_max(cw, ch, n);
        if let Some((tx, ty, tw, th)) = browse_scroll_thumb(cw, ch, BROWSE_PICKS, model.browse_scroll, max_s) {
            self.fill_rr(tx, ty, tw, th, 2.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.28));
        }
    }

    /// 直播广场 hover 居中胶囊：「≡ 点击进入直播间」。
    unsafe fn draw_live_hover_pill(&self, cx: f32, cy: f32, h: f32, fs: f32) {
        let tw = est_text_w(LIVE_HOVER_TEXT, fs);
        let w = tw + fs * 0.72 + 54.0;
        let x = cx - w * 0.5;
        let y = cy - h * 0.5;
        self.fill_rr(x, y, w, h, h * 0.5, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.62));
        // 左侧三条竖条图标
        let bx = x + 19.0;
        let bh = fs * 0.88;
        let bw = 2.6f32.max(fs * 0.18);
        for k in 0..3 {
            let kh = if k == 1 { bh * 0.62 } else { bh };
            self.fill_rr(bx + k as f32 * (bw + 2.2), cy - kh * 0.5, bw * 0.86, kh, 1.2, &self.pal.text);
        }
        self.text(LIVE_HOVER_TEXT, fs, 500, 0, 1, false, bx + 3.0 * (bw + 2.2) + 7.0, y, tw + 8.0, h, &self.pal.text);
    }

    /// 粉红「直播 / 直播中」小标签。
    unsafe fn draw_live_tag(&self, x: f32, y: f32, w: f32, h: f32, label: &str, fs: f32) {
        let red = solid(&self.ctx, 254.0 / 255.0, 44.0 / 255.0, 85.0 / 255.0, 1.0);
        self.fill_rr(x, y, w, h, (h * 0.26).min(7.0), &red);
        self.text(label, fs, 500, 1, 1, false, x, y, w, h, &self.pal.text);
    }

    /// 眼睛图标 + 在线人数（右边界 right，垂直中心 cy）。
    unsafe fn draw_live_eye_metric(&self, right: f32, cy: f32, online: u64, brush: &d2d::ID2D1SolidColorBrush) {
        let s = fmt_count(online);
        let tw = est_text_w(&s, 12.5);
        self.text(&s, 12.5, 500, 2, 1, false, right - tw - 2.0, cy - 10.0, tw + 4.0, 20.0, brush);
        let ecx = right - tw - 17.0;
        let el = d2d::D2D1_ELLIPSE { point: d2dc::D2D_POINT_2F { x: ecx, y: cy }, radiusX: 7.6, radiusY: 5.0 };
        let _ = self.ctx.DrawEllipse(&el, brush, 1.4, Some(&self.icons.stroke));
        self.fill_circle(ecx, cy, 2.2, brush);
    }

    /// 「直播」tab：官方 PC 客户端式直播广场（频道 tabs + 精选大卡 + 我的关注 + 3 小卡 + 更多直播 5 列网格）。
    unsafe fn draw_browse_live(&self, model: &UiModel, cw: f32, ch: f32) {
        let _fg = font_scale_guard(1.0);
        let page_bg = solid(&self.ctx, 0.063, 0.071, 0.102, 1.0); // #10121a
        let clip_top = live_plaza_top();
        // 顶部频道行条带始终实心。
        self.fill_r(NAV_W, TOP_H, (cw - NAV_W).max(0.0), (clip_top - TOP_H).max(0.0), &page_bg);
        match model.live_preview {
            Some((_, (hx, hy, hw, hh))) if hw > 1.0 && hh > 1.0 => {
                // 悬停预览：内容区围绕预览矩形分 4 块填充，矩形内留空露出底层直播画面。
                let y0 = hy.max(clip_top);
                let y1 = (hy + hh).min(ch);
                let x0 = hx.max(NAV_W);
                let x1 = (hx + hw).min(cw);
                if y1 > y0 && x1 > x0 {
                    if y0 > clip_top {
                        self.fill_r(NAV_W, clip_top, (cw - NAV_W).max(0.0), y0 - clip_top, &page_bg);
                    }
                    if ch > y1 {
                        self.fill_r(NAV_W, y1, (cw - NAV_W).max(0.0), ch - y1, &page_bg);
                    }
                    if x0 > NAV_W {
                        self.fill_r(NAV_W, y0, x0 - NAV_W, y1 - y0, &page_bg);
                    }
                    if cw > x1 {
                        self.fill_r(x1, y0, cw - x1, y1 - y0, &page_bg);
                    }
                } else {
                    self.fill_r(NAV_W, clip_top, (cw - NAV_W).max(0.0), (ch - clip_top).max(0.0), &page_bg);
                }
            }
            _ => {
                self.fill_r(NAV_W, clip_top, (cw - NAV_W).max(0.0), (ch - clip_top).max(0.0), &page_bg);
            }
        }
        let pv_hit = model.live_preview.map(|(h, _)| h);
        let in_r = |r: (f32, f32, f32, f32)| {
            model.mouse.map(|(mx, my)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3).unwrap_or(false)
        };
        // ---- 顶部频道 tabs（固定行，不随内容滚动）
        for (i, r) in live_plaza_chan_rects(cw).into_iter().enumerate() {
            let label = LIVE_CHAN_TABS.get(i).copied().unwrap_or("");
            let sel = model.live_chan == i;
            let hot = in_r(r);
            if hot && !sel {
                self.fill_rr(r.0 + 2.0, r.1 + 6.0, r.2 - 4.0, r.3 - 12.0, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
            }
            let col = if sel || hot { &self.pal.text } else { &self.pal.sub };
            self.text(label, 16.0, if sel { 600 } else { 400 }, 1, 1, false, r.0, r.1, r.2, r.3 - 6.0, col);
            if sel {
                let lw = est_text_w(label, 16.0).min(r.2 - 16.0);
                self.fill_rr(r.0 + (r.2 - lw) * 0.5, r.1 + r.3 - 9.0, lw, 3.0, 1.5, &self.pal.red);
            }
        }
        let clip_top = live_plaza_top();
        let _ = self.ctx.PushAxisAlignedClip(
            &d2dc::D2D_RECT_F { left: NAV_W, top: clip_top, right: cw, bottom: ch },
            d2d::D2D1_ANTIALIAS_MODE_ALIASED,
        );
        let g = live_plaza_geo(cw, ch);
        let sc = model.browse_scroll;
        let nfeat = model.live_cards.len().min(4);
        let ngrid = model.live_grid.len();
        if nfeat == 0 && ngrid == 0 {
            if model.browse_loading && model.browse_error.is_none() {
                // 加载骨架：大卡 + 关注条 + 3 小卡 + 更多直播 + 2 行网格
                let sk = solid(&self.ctx, 1.0, 1.0, 1.0, 0.055);
                let sk2 = solid(&self.ctx, 1.0, 1.0, 1.0, 0.032);
                self.fill_rr(g.big_x, g.big_y - sc, g.big_w, g.big_h + LIVE_BIG_FOOT_H, 12.0, &sk);
                self.fill_rr(g.right_x, g.label_y - sc + 4.0, 72.0, 18.0, 5.0, &sk2);
                self.fill_rr(g.right_x, g.strip_y - sc, g.right_w, g.strip_h, 10.0, &sk2);
                for k in 0..3 {
                    let (sx, sy, sw, sh) = g.small[k];
                    self.fill_rr(sx, sy - sc, sw, sh, 10.0, &sk);
                    self.fill_rr(sx, sy - sc + sh + 10.0, sw * 0.86, 14.0, 4.0, &sk2);
                    self.fill_rr(sx, sy - sc + sh + 34.0, sw * 0.5, 12.0, 4.0, &sk2);
                }
                self.fill_rr(g.x0, g.more_y - sc + 6.0, 84.0, 18.0, 5.0, &sk2);
                for gi in 0..10usize {
                    let (gx, gy, gw, gh) = live_plaza_grid_rect(cw, ch, gi);
                    let y = gy - sc;
                    if y + gh < clip_top - 2.0 || y > ch + 2.0 { continue; }
                    self.fill_rr(gx, y, gw, gh, 12.0, &sk);
                }
            } else if model.live_pool_len > 0 {
                let label = LIVE_CHAN_TABS.get(model.live_chan).copied().unwrap_or("全部");
                let sub = LIVE_SUB_TABS.get(model.live_sub).copied().unwrap_or("全部");
                let cat = if sub != "全部" { sub } else { label };
                let msg = format!("「{}」分类暂时没有直播", cat);
                self.text(&msg, 16.0, 500, 1, 1, false, NAV_W, clip_top + 200.0, (cw - NAV_W).max(120.0), 30.0, &self.pal.sub);
                if model.live_chan != 0 || model.live_sub != 0 {
                    self.text("点击「全部」查看全部正在直播的主播", 13.0, 400, 1, 1, false, NAV_W, clip_top + 238.0, (cw - NAV_W).max(120.0), 24.0, &self.pal.weak);
                }
            } else {
                let (msg, col) = if let Some(e) = model.browse_error {
                    (e.to_string(), &self.pal.sub)
                } else {
                    ("暂无直播".to_string(), &self.pal.weak)
                };
                self.text(&msg, 14.0, 400, 1, 1, true, NAV_W + 20.0, clip_top + 180.0, (cw - NAV_W - 40.0).max(120.0), 40.0, col);
            }
        } else {
            // ========== 精选区：左大卡 + 右（我的关注 / 3 小卡） ==========
            let follow_n = model.follow_live.len().min(LIVE_MAX_FOLLOWS);
            // ---- 左侧精选大卡 ----
            let by = g.big_y - sc;
            if nfeat >= 1 && by + g.big_h + LIVE_BIG_FOOT_H > clip_top - 2.0 && by < ch + 2.0 {
                let c = &model.live_cards[0];
                let big_pv = pv_hit == Some(0);
                // 卡片底（含底部控制条）；悬停预览中封面区留空露出直播画面，只填底部控制条。
                if big_pv {
                    self.fill_r(g.big_x, by + g.big_h, g.big_w, LIVE_BIG_FOOT_H, &solid(&self.ctx, 0.078, 0.084, 0.112, 1.0));
                } else {
                    self.fill_rr(g.big_x, by, g.big_w, g.big_h + LIVE_BIG_FOOT_H, 12.0, &solid(&self.ctx, 0.078, 0.084, 0.112, 1.0));
                }
                if by + g.big_h > clip_top - 2.0 {
                    if !big_pv {
                        let _ = self.draw_image_cover(&c.cover, g.big_x, by, g.big_w, g.big_h);
                    }
                    // 底部渐变遮罩 + 「主播名正在直播」
                    let gh = (g.big_h * 0.30).clamp(120.0, 260.0);
                    self.pal.scrim.SetStartPoint(d2dc::D2D_POINT_2F { x: g.big_x, y: by + g.big_h - gh });
                    self.pal.scrim.SetEndPoint(d2dc::D2D_POINT_2F { x: g.big_x, y: by + g.big_h });
                    let gr = d2dc::D2D_RECT_F { left: g.big_x, top: by + g.big_h - gh, right: g.big_x + g.big_w, bottom: by + g.big_h };
                    let _ = self.ctx.FillRectangle(&gr, &self.pal.scrim);
                    let title = if c.author.is_empty() { "正在直播".to_string() } else { format!("{}正在直播", c.author) };
                    let title = fit_text(&title, g.big_w - 220.0, 20.0);
                    self.text_shadow(&title, 20.0, 600, 0, 1, false, g.big_x + 18.0, by + g.big_h - 48.0, g.big_w - 36.0, 34.0, &self.pal.text);
                    // 左上粉红「直播」角标
                    self.draw_live_tag(g.big_x + 14.0, by + 14.0, 58.0, 28.0, "直播", 13.5);
                    // hover：微亮 + 居中胶囊（预览中胶囊隐藏，直播画面直出）
                    if in_r((g.big_x, by, g.big_w, g.big_h)) && !big_pv {
                        self.fill_rr(g.big_x, by, g.big_w, g.big_h, 12.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.05));
                        self.draw_live_hover_pill(g.big_x + g.big_w * 0.5, by + g.big_h * 0.5, 46.0, 16.0);
                    }
                }
                // 底部控制条：暂停 / 刷新（左） + 音量（右）
                let fy = by + g.big_h;
                if fy + LIVE_BIG_FOOT_H > clip_top && fy < ch {
                    let icy = fy + LIVE_BIG_FOOT_H * 0.5;
                    self.fill_rr(g.big_x + 18.0, icy - 8.0, 4.6, 16.0, 1.6, &self.pal.text);
                    self.fill_rr(g.big_x + 26.0, icy - 8.0, 4.6, 16.0, 1.6, &self.pal.text);
                    self.icon(&self.icons.replay, g.big_x + 50.0, icy - 9.0, 18.0, &self.pal.text, 1.8);
                    let vx = g.big_x + g.big_w - 40.0;
                    self.icon(&self.icons.volume, vx, icy - 10.0, 20.0, &self.pal.text, 1.8);
                    if model.muted || model.volume <= 0.001 {
                        self.icon(&self.icons.mute_x, vx, icy - 10.0, 20.0, &self.pal.text, 1.8);
                    } else if model.volume > 0.5 {
                        self.icon(&self.icons.volume_waves, vx, icy - 10.0, 20.0, &self.pal.text, 1.8);
                    }
                }
            }
            // ---- 右列：我的关注 ----
            let ly = g.label_y - sc;
            if g.right_x < g.x0 + g.inner - 20.0 && ly + 26.0 > clip_top - 2.0 && ly < ch + 2.0 {
                self.text("我的关注", 16.0, 600, 0, 1, false, g.right_x, ly, 200.0, 26.0, &self.pal.text);
                let sy = g.strip_y - sc;
                self.fill_rr(g.right_x, sy, g.right_w, g.strip_h, 10.0, &solid(&self.ctx, 0.114, 0.120, 0.153, 1.0));
                if follow_n == 0 {
                    let msg = if model.logged_in { "关注的主播暂未开播" } else { "登录后查看关注的主播" };
                    self.text(msg, 13.5, 400, 0, 1, false, g.right_x + 18.0, sy, g.right_w - 36.0, g.strip_h, &self.pal.weak);
                } else {
                    let red = solid(&self.ctx, 254.0 / 255.0, 44.0 / 255.0, 85.0 / 255.0, 1.0);
                    for (i, r) in live_plaza_follow_rects(cw, ch, follow_n).into_iter().enumerate() {
                        let f = &model.follow_live[i];
                        let cx = r.0 + r.2 * 0.5;
                        let cy = sy + 46.0;
                        if in_r((r.0, r.1 - sc, r.2, r.3)) {
                            self.fill_rr(r.0 + 2.0, sy + 6.0, r.2 - 4.0, g.strip_h - 12.0, 10.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
                        }
                        self.stroke_circle(cx, cy, 29.0, 2.4, &red);
                        self.fill_circle(cx, cy, 26.0, &solid(&self.ctx, 0.114, 0.120, 0.153, 1.0));
                        self.draw_avatar(&f.avatar, &f.nickname, cx, cy, 25.0);
                        self.draw_live_tag(cx - 27.0, cy + 18.0, 54.0, 19.0, "直播中", 10.5);
                        let nick = fit_text(&f.nickname, r.2 - 8.0, 12.5);
                        self.text(&nick, 12.5, 400, 1, 1, false, r.0 + 2.0, cy + 44.0, r.2 - 4.0, 20.0, &self.pal.sub);
                    }
                }
            }
            // ---- 右列：3 张小卡 ----
            for k in 0..3usize {
                if 1 + k >= nfeat { break; }
                let c = &model.live_cards[1 + k];
                let (sx, sy0, sw, sh) = g.small[k];
                let sy = sy0 - sc;
                if sy + sh + g.small_text_h < clip_top - 2.0 || sy > ch + 2.0 { continue; }
                if sy + sh > clip_top - 2.0 {
                    let small_pv = pv_hit == Some(1 + k);
                    if !small_pv {
                        self.fill_rr(sx, sy, sw, sh, 10.0, &self.pal.input);
                        let _ = self.draw_image_cover(&c.cover, sx, sy, sw, sh);
                    }
                    if in_r((sx, sy, sw, sh)) {
                        if !small_pv {
                            self.fill_rr(sx, sy, sw, sh, 10.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.32));
                            self.draw_live_hover_pill(sx + sw * 0.5, sy + sh * 0.5, 38.0, 14.5);
                        }
                        self.draw_live_tag(sx + sw - 14.0 - 60.0, sy + 12.0, 60.0, 24.0, "直播中", 12.0);
                    }
                }
                let ty = sy + sh + 9.0;
                if ty + g.small_text_h > clip_top && ty < ch {
                    let title = if c.title.is_empty() { format!("{} 正在直播", c.author) } else { c.title.clone() };
                    let title = fit_text(&title, sw - 6.0, 15.0);
                    self.text(&title, 15.0, 500, 0, 1, false, sx, ty, sw, 24.0, &self.pal.text);
                    let meta = fit_text(&format!("@{}", c.author), sw - 78.0, 12.5);
                    self.text(&meta, 12.5, 400, 0, 1, false, sx, ty + 26.0, sw - 78.0, 20.0, &self.pal.sub);
                    self.draw_live_eye_metric(sx + sw, ty + 36.0, c.online, &self.pal.sub);
                }
            }
            // ========== 「更多直播」行 ==========
            let my = g.more_y - sc;
            if my + LIVE_MORE_H > clip_top - 2.0 && my < ch + 2.0 {
                let lw = est_text_w("更多直播", 17.0);
                self.text("更多直播", 17.0, 600, 0, 1, false, g.x0, my, lw + 10.0, LIVE_MORE_H, &self.pal.text);
                let dvx = g.x0 + lw + 16.0;
                self.fill_r(dvx, my + 9.0, 1.0, LIVE_MORE_H - 18.0, &self.pal.track);
                for (i, r) in live_plaza_sub_rects(cw, ch).into_iter().enumerate() {
                    let rr = (r.0, r.1 - sc, r.2, r.3);
                    let label = LIVE_SUB_TABS.get(i).copied().unwrap_or("");
                    let sel = model.live_sub == i;
                    let hot = in_r(rr);
                    if hot && !sel {
                        self.fill_rr(rr.0 + 2.0, rr.1 + 3.0, rr.2 - 4.0, rr.3 - 6.0, 7.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
                    }
                    let col = if sel || hot { &self.pal.text } else { &self.pal.sub };
                    self.text(label, 14.5, if sel { 600 } else { 400 }, 1, 1, false, rr.0, rr.1, rr.2, rr.3, col);
                }
            }
            // ========== 5 列竖版卡片网格 ==========
            for gi in 0..ngrid {
                let c = &model.live_grid[gi];
                let (gx, gy0, gw, gh) = live_plaza_grid_rect(cw, ch, gi);
                let y = gy0 - sc;
                if y + gh < clip_top - 2.0 || y > ch + 2.0 { continue; }
                let hot = in_r((gx, y, gw, gh));
                let grid_pv = pv_hit == Some(4 + gi);
                if !grid_pv {
                    self.fill_rr(gx, y, gw, gh, 12.0, &self.pal.input);
                    let _ = self.draw_image_cover(&c.cover, gx, y, gw, gh);
                }
                // 底部渐变遮罩
                let gh2 = (gh * 0.30).clamp(110.0, 210.0);
                self.pal.scrim.SetStartPoint(d2dc::D2D_POINT_2F { x: gx, y: y + gh - gh2 });
                self.pal.scrim.SetEndPoint(d2dc::D2D_POINT_2F { x: gx, y: y + gh });
                let gr = d2dc::D2D_RECT_F { left: gx, top: y + gh - gh2, right: gx + gw, bottom: y + gh };
                let _ = self.ctx.FillRectangle(&gr, &self.pal.scrim);
                // 标题（1 行） + @主播 + 在线人数
                let title = if c.title.is_empty() { format!("{} 正在直播", c.author) } else { c.title.clone() };
                let title = fit_text(&title, gw - 28.0, 15.5);
                self.text_shadow(&title, 15.5, 600, 0, 1, false, gx + 14.0, y + gh - 62.0, gw - 28.0, 24.0, &self.pal.text);
                let meta = fit_text(&format!("@{}", c.author), gw - 112.0, 13.0);
                self.text(&meta, 13.0, 400, 0, 1, false, gx + 14.0, y + gh - 34.0, gw - 112.0, 20.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.82));
                self.draw_live_eye_metric(gx + gw - 14.0, y + gh - 24.0, c.online, &self.pal.text);
                // 左上「你的关注」角标
                if c.followed {
                    let white = solid(&self.ctx, 0.93, 0.94, 0.95, 0.94);
                    let ink = solid(&self.ctx, 0.075, 0.078, 0.102, 1.0);
                    self.fill_rr(gx + 12.0, y + 12.0, 68.0, 24.0, 6.0, &white);
                    self.text("你的关注", 12.0, 500, 1, 1, false, gx + 12.0, y + 12.0, 68.0, 24.0, &ink);
                }
                // hover：居中胶囊 + 右上「直播中」（预览中胶囊隐藏，直播画面直出）
                if hot {
                    if !grid_pv {
                        self.fill_rr(gx, y, gw, gh, 12.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.28));
                        self.draw_live_hover_pill(gx + gw * 0.5, y + gh * 0.5, 40.0, 15.0);
                    }
                    self.draw_live_tag(gx + gw - 12.0 - 62.0, y + 12.0, 62.0, 24.0, "直播中", 12.0);
                }
            }
            if ngrid == 0 && !model.browse_loading {
                // 子标签/频道过滤后网格为空（但精选区仍有内容）：给出空态提示。
                let sub = LIVE_SUB_TABS.get(model.live_sub).copied().unwrap_or("全部");
                let msg = format!("「{}」分类暂时没有更多直播，点击「全部」查看其他直播", sub);
                let my = g.grid_top - sc;
                if my + 30.0 > clip_top && my < ch {
                    self.text(&msg, 14.0, 400, 0, 1, false, g.x0, my + 4.0, g.inner, 28.0, &self.pal.sub);
                }
            }
            if model.browse_loading {
                let ty = ch - 22.0;
                self.fill_r(NAV_W, ty, cw - NAV_W, 22.0, &page_bg);
                self.text("正在加载更多…", 12.0, 400, 1, 1, false, NAV_W, ty, cw - NAV_W, 22.0, &self.pal.weak);
            }
        }
        let _ = self.ctx.PopAxisAlignedClip();
        // 滚动条
        let max_s = live_plaza_scroll_max(cw, ch, ngrid);
        if let Some((tx, ty, tw, th)) = browse_scroll_thumb(cw, ch, BROWSE_LIVE, sc, max_s) {
            self.fill_rr(tx, ty, tw, th, 2.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.28));
        }
    }

    unsafe fn draw_mine_spinner(&self, cx: f32, cy: f32, age_ms: u32) {
        let a = (age_ms as f32 / 420.0) * std::f32::consts::TAU;
        let cyan = solid(&self.ctx, 0.12, 0.86, 0.90, 1.0);
        self.fill_circle(cx + a.cos() * 9.0, cy + a.sin() * 9.0, 3.6, &self.pal.red);
        self.fill_circle(cx - a.cos() * 9.0, cy - a.sin() * 9.0, 3.6, &cyan);
    }

    unsafe fn draw_mine_lock(&self, cx: f32, cy: f32, brush: &d2d::ID2D1SolidColorBrush) {
        self.stroke_circle(cx, cy - 2.6, 3.8, 1.5, brush);
        self.fill_rr(cx - 4.8, cy - 1.2, 9.6, 8.2, 2.0, brush);
    }

    /// P0：官方个人主页形态——资料头 + 7 Tab + 二级分类/搜索/筛选/视图 + 6 列网格 + 批量管理 + 状态机。
    unsafe fn draw_mine_page(&self, model: &UiModel, cw: f32, ch: f32) {
        let (sx, sy, sw, sh) = stage_rect(cw, ch, false, false);
        self.fill_r(sx, sy, sw, sh, &self.pal.bg0);
        let pad = MINE_PAD_X;
        let content_x = sx + pad;
        let content_w = (sw - pad * 2.0).max(120.0);

        // ---- 资料头：右侧紫蓝渐变光晕 ----
        let _ = self.ctx.PushAxisAlignedClip(
            &d2dc::D2D_RECT_F { left: sx, top: sy, right: sx + sw, bottom: sy + MINE_HEADER_H },
            d2d::D2D1_ANTIALIAS_MODE_ALIASED,
        );
        let g1 = solid(&self.ctx, 0.36, 0.20, 0.72, 0.30);
        let g2 = solid(&self.ctx, 0.13, 0.34, 0.78, 0.24);
        let g3 = solid(&self.ctx, 0.55, 0.20, 0.62, 0.16);
        self.fill_circle(sx + sw - 110.0, sy + 8.0, 126.0, &g1);
        self.fill_circle(sx + sw - 232.0, sy + 92.0, 108.0, &g2);
        self.fill_circle(sx + sw - 36.0, sy + 86.0, 70.0, &g3);
        let _ = self.ctx.PopAxisAlignedClip();

        let avatar = model.mine_profile_avatar;
        let name = if model.mine_profile_name.is_empty() { "我的" } else { model.mine_profile_name };
        let av_cx = content_x + 34.0;
        let av_cy = sy + 40.0;
        self.fill_circle(av_cx, av_cy, 34.0, &self.pal.input);
        if !self.draw_avatar_url(avatar, av_cx, av_cy, 32.0) {
            let ch0 = name.chars().next().map(|c| c.to_string()).unwrap_or_else(|| "我".into());
            self.text(&ch0, 24.0, 600, 1, 1, false, av_cx - 24.0, av_cy - 24.0, 48.0, 48.0, &self.pal.text);
        }
        let info_x = content_x + 82.0;
        let name_w = est_text_w(name, 19.0).clamp(24.0, (content_w - 120.0).max(24.0));
        self.text(name, 19.0, 600, 0, 1, false, info_x, sy + 12.0, name_w + 8.0, 28.0, &self.pal.text);
        // 编辑铅笔
        let px0 = info_x + name_w + 10.0;
        let py0 = sy + 27.0;
        let st = self.icons.stroke.clone();
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: px0, y: py0 }, d2dc::D2D_POINT_2F { x: px0 + 9.0, y: py0 - 9.0 }, &self.pal.sub, 1.6, &st);
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: px0 - 2.0, y: py0 + 2.0 }, d2dc::D2D_POINT_2F { x: px0 + 1.0, y: py0 - 1.0 }, &self.pal.sub, 1.6, &st);

        // 统计行：关注 N [N人正在直播] 粉丝 N 获赞 N
        let mut mx = info_x;
        let stat_y = sy + 42.0;
        let s_follow = format!("关注 {}", fmt_count(model.mine_following));
        let w1 = est_text_w(&s_follow, 13.0) + 16.0;
        self.text(&s_follow, 13.0, 400, 0, 1, false, mx, stat_y, w1, 22.0, &self.pal.sub);
        mx += w1;
        if model.mine_live_count > 0 {
            let lt = format!("{}人正在直播", model.mine_live_count);
            let lw = est_text_w(&lt, 11.5) + 18.0;
            let live_bg = solid(&self.ctx, 0.99, 0.17, 0.33, 0.16);
            self.fill_rr(mx, stat_y + 1.0, lw, 20.0, 10.0, &live_bg);
            let live_dot = solid(&self.ctx, 0.99, 0.20, 0.35, 1.0);
            self.fill_circle(mx + 9.0, stat_y + 11.0, 3.0, &live_dot);
            self.text(&lt, 11.5, 500, 0, 1, false, mx + 15.0, stat_y + 1.0, lw - 15.0, 20.0, &self.pal.red);
            mx += lw + 8.0;
        }
        let s_fans = format!("粉丝 {}", fmt_count(model.mine_followers));
        let w2 = est_text_w(&s_fans, 13.0) + 16.0;
        self.text(&s_fans, 13.0, 400, 0, 1, false, mx, stat_y, w2, 22.0, &self.pal.sub);
        mx += w2;
        let s_likes = format!("获赞 {}", fmt_count(model.mine_likes));
        let w3 = est_text_w(&s_likes, 13.0) + 16.0;
        self.text(&s_likes, 13.0, 400, 0, 1, false, mx, stat_y, w3, 22.0, &self.pal.sub);

        // 第三行：抖音号 + 性别徽标 + 群聊胶囊 + 保存登录信息开关
        let uid_txt = if model.mine_profile_unique.is_empty() {
            "抖音号：—".to_string()
        } else {
            format!("抖音号：{}", model.mine_profile_unique)
        };
        let uw = est_text_w(&uid_txt, 12.0).min((content_w - 300.0).max(70.0));
        self.text(&uid_txt, 12.0, 400, 0, 1, false, info_x, sy + 67.0, uw + 4.0, 20.0, &self.pal.weak);
        let gx0 = info_x + uw + 8.0;
        let gender_bg = solid(&self.ctx, 0.20, 0.52, 0.95, 0.85);
        self.fill_rr(gx0, sy + 69.0, 16.0, 16.0, 4.0, &gender_bg);
        self.text("♂", 10.5, 600, 1, 1, false, gx0, sy + 68.5, 16.0, 16.0, &self.pal.text);
        let gpt = "我公开展示的群聊 ›";
        let gpw = est_text_w(gpt, 11.5) + 18.0;
        let gpr = (gx0 + 24.0, sy + 65.0, gpw, 24.0);
        self.fill_rr(gpr.0, gpr.1, gpr.2, gpr.3, 12.0, &self.pal.pill);
        self.text(gpt, 11.5, 400, 1, 1, false, gpr.0, gpr.1, gpr.2, gpr.3, &self.pal.sub);
        let svr = mine_save_toggle_rect(cw, ch);
        self.text("保存登录信息", 11.5, 400, 0, 1, false, svr.0, svr.1, 78.0, svr.3, &self.pal.sub);
        let sw_x = svr.0 + svr.2 - 34.0;
        let sw_y = svr.1 + 5.0;
        let track_b = if model.mine_save_login { &self.pal.red } else { &self.pal.track };
        self.fill_rr(sw_x, sw_y, 32.0, 18.0, 9.0, track_b);
        let knob_x = if model.mine_save_login { sw_x + 23.0 } else { sw_x + 9.0 };
        self.fill_circle(knob_x, sw_y + 9.0, 7.0, &self.pal.text);

        // 关闭按钮
        let cr = mine_close_rect(cw, ch);
        if hover(model.mouse, cr) {
            self.fill_circle(cr.0 + 15.0, cr.1 + 15.0, 15.0, &self.pal.hover);
        }
        self.icon(&self.icons.close, cr.0 + 8.0, cr.1 + 8.0, 14.0, &self.pal.sub, 1.6);

        // ---- 7 个主 Tab ----
        self.fill_r(sx, sy + MINE_HEADER_H - 1.0, sw, 1.0, &self.pal.hairline);
        let tabs = MINE_TAB_LABELS;
        for (i, t) in tabs.iter().enumerate() {
            let r = mine_tab_rect(cw, ch, i);
            let sel = model.mine_tab == i;
            if sel {
                let under = (r.0 + r.2 * 0.5 - 14.0, r.1 + r.3 - 1.0, 28.0, 3.5);
                self.fill_rr(under.0, under.1, under.2, under.3, 1.8, &self.pal.red);
            } else if hover(model.mouse, r) {
                self.fill_rr(r.0, r.1 + 2.0, r.2, r.3 - 4.0, 8.0, &self.pal.hover);
            }
            let label = if i == 0 {
                format!("作品 {}", fmt_count(model.mine_aweme_count))
            } else {
                (*t).to_string()
            };
            let lw = est_text_w(&label, 14.0);
            let col = if sel { &self.pal.text } else { &self.pal.sub };
            let lock = MINE_TAB_LOCKED[i];
            let total = lw + if lock { 15.0 } else { 0.0 };
            let tx0 = r.0 + (r.2 - total) * 0.5;
            self.text(&label, 14.0, if sel { 600 } else { 400 }, 0, 1, false, tx0, r.1, lw + 2.0, r.3, col);
            if lock {
                self.draw_mine_lock(tx0 + lw + 7.0, r.1 + r.3 * 0.5 + 0.5, &self.pal.weak);
            }
        }
        // 批量管理按钮
        let br = mine_batch_rect(cw, ch);
        let batch_bg = if model.mine_batch { solid(&self.ctx, 0.99, 0.17, 0.33, 0.18) } else if hover(model.mouse, br) { solid(&self.ctx, 1.0, 1.0, 1.0, 0.08) } else { solid(&self.ctx, 1.0, 1.0, 1.0, 0.06) };
        self.fill_rr(br.0, br.1, br.2, br.3, 15.0, &batch_bg);
        self.text(if model.mine_batch { "完成" } else { "批量管理" }, 12.5, 500, 1, 1, false, br.0, br.1, br.2, br.3, if model.mine_batch { &self.pal.red } else { &self.pal.sub });

        // ---- 工具栏：二级分类 + 页内搜索 + 筛选 + 视图切换 ----
        for i in 0..MINE_SUBTABS.len() {
            let r = mine_subtab_rect(cw, ch, i);
            let sel = model.mine_subtab as usize == i;
            if sel {
                self.fill_rr(r.0, r.1, r.2, r.3, 15.0, &self.pal.red);
            } else if hover(model.mouse, r) {
                self.fill_rr(r.0, r.1, r.2, r.3, 15.0, &self.pal.hover);
            }
            self.text(MINE_SUBTABS[i], 12.5, if sel { 600 } else { 400 }, 1, 1, false, r.0, r.1, r.2, r.3, if sel { &self.pal.text } else { &self.pal.sub });
        }
        let sr = mine_search_rect(cw, ch);
        if model.mine_search_focus {
            self.fill_rr(sr.0 - 1.0, sr.1 - 1.0, sr.2 + 2.0, sr.3 + 2.0, 8.0, &self.pal.red);
            self.fill_rr(sr.0, sr.1, sr.2, sr.3, 7.0, &self.pal.search_bg);
        } else {
            self.fill_rr(sr.0, sr.1, sr.2, sr.3, 7.0, &self.pal.search_bg);
        }
        let placeholder = match model.mine_tab {
            0 => "搜索我的作品",
            1 => "搜索我的推荐",
            2 => "搜索我的喜欢",
            3 => "搜索我的收藏",
            4 => "搜索观看历史",
            5 => "搜索稍后再看",
            _ => "搜索我的预约",
        };
        self.icon(&self.icons.search, sr.0 + 9.0, sr.1 + 8.0, 14.0, &self.pal.weak, 1.5);
        if model.mine_search.is_empty() && !model.mine_search_focus {
            self.text(placeholder, 12.0, 400, 0, 1, false, sr.0 + 29.0, sr.1, sr.2 - 38.0, sr.3, &self.pal.weak);
        } else {
            self.draw_input_field(InputFieldId::MineSearch, model.mine_search, 12.5, sr.0 + 29.0, sr.1, (sr.2 - 66.0).max(20.0), sr.3, model.mine_search_focus, model.ime_for(InputFieldId::MineSearch), model.caret_on);
        }
        if !model.mine_search.is_empty() {
            let cr2 = mine_search_clear_rect(cw, ch);
            self.fill_circle(cr2.0 + 12.0, cr2.1 + cr2.3 * 0.5, 8.0, &self.pal.track);
            self.icon(&self.icons.close, cr2.0 + 8.0, cr2.1 + cr2.3 * 0.5 - 4.0, 8.0, &self.pal.bg0, 1.6);
        }
        // 筛选按钮
        let fr = mine_sort_button_rect(cw, ch);
        if model.mine_sort_open || hover(model.mouse, fr) {
            let hb = solid(&self.ctx, 1.0, 1.0, 1.0, 0.08);
            self.fill_rr(fr.0, fr.1, fr.2, fr.3, 7.0, &hb);
        } else {
            self.fill_rr(fr.0, fr.1, fr.2, fr.3, 7.0, &self.pal.input);
        }
        self.text("筛选", 12.0, 400, 0, 1, false, fr.0 + 10.0, fr.1, 30.0, fr.3, &self.pal.sub);
        self.icon(&self.icons.chev_down, fr.0 + fr.2 - 19.0, fr.1 + 10.0, 10.0, &self.pal.sub, 1.5);
        // 视图切换
        let vr = mine_view_rect(cw, ch);
        if hover(model.mouse, vr) {
            let hb = solid(&self.ctx, 1.0, 1.0, 1.0, 0.08);
            self.fill_rr(vr.0, vr.1, vr.2, vr.3, 7.0, &hb);
        } else {
            self.fill_rr(vr.0, vr.1, vr.2, vr.3, 7.0, &self.pal.input);
        }
        if model.mine_view_list {
            for k in 0..3 {
                self.fill_rr(vr.0 + 8.0, vr.1 + 8.0 + k as f32 * 6.0, 14.0, 2.0, 1.0, &self.pal.sub);
            }
        } else {
            for r0 in 0..2 {
                for c0 in 0..2 {
                    self.fill_rr(vr.0 + 8.0 + c0 as f32 * 8.0, vr.1 + 8.0 + r0 as f32 * 8.0, 6.0, 6.0, 1.2, &self.pal.sub);
                }
            }
        }

        // ---- 内容视口 ----
        let (_, vy, vw, vh) = mine_list_rect(cw, ch);
        let _ = self.ctx.PushAxisAlignedClip(
            &d2dc::D2D_RECT_F { left: sx, top: vy, right: sx + sw, bottom: sy + sh },
            d2d::D2D1_ANTIALIAS_MODE_ALIASED,
        );

        let non_video_sub = model.mine_subtab != 1;
        let count = model.mine_items.len();
        let scroll = model.mine_scroll.clamp(0.0, mine_max_scroll(cw, ch, count, model.mine_view_list));

        if non_video_sub {
            if model.mine_subtab == 0 {
                let card = (content_x, vy + 28.0, content_w.min(520.0), 74.0);
                self.fill_rr(card.0, card.1, card.2, card.3, 10.0, &self.pal.panel);
                let uc_x = card.0 + 38.0;
                let uc_y = card.1 + 37.0;
                self.fill_circle(uc_x, uc_y, 26.0, &self.pal.input);
                let _ = self.draw_avatar_url(avatar, uc_x, uc_y, 24.0);
                self.text(name, 15.0, 600, 0, 1, false, card.0 + 76.0, card.1 + 12.0, card.2 - 100.0, 24.0, &self.pal.text);
                let sub = format!("抖音号：{} · 关注 {} · 粉丝 {}", if model.mine_profile_unique.is_empty() { "—" } else { model.mine_profile_unique }, fmt_count(model.mine_following), fmt_count(model.mine_followers));
                self.text(&sub, 12.0, 400, 0, 1, false, card.0 + 76.0, card.1 + 38.0, card.2 - 100.0, 20.0, &self.pal.weak);
            } else {
                let msg = if model.mine_subtab == 2 { "暂无影综内容" } else { "暂无直播内容" };
                self.text(msg, 14.0, 400, 1, 1, false, sx, vy + 110.0, sw, 24.0, &self.pal.weak);
            }
        } else if count == 0 {
            if model.mine_loading {
                let age = model.mine_loading_age_ms;
                if age < 120 {
                    for i in 0..6usize {
                        let (x, y, w, cover_h, _) = mine_grid_item_rect(cw, ch, i, 0.0);
                        if y > vy + vh { break; }
                        self.fill_rr(x, y, w, cover_h, 8.0, &self.pal.input);
                        self.fill_circle(x + w * 0.5, y + cover_h * 0.5, 22.0, &self.pal.track);
                        self.icon(&self.icons.note, x + w * 0.5 - 10.0, y + cover_h * 0.5 - 10.0, 20.0, &self.pal.text, 2.0);
                        self.fill_rr(x, y + cover_h + 9.0, w * 0.72, 9.0, 4.0, &self.pal.input);
                        self.fill_rr(x, y + cover_h + 26.0, w * 0.42, 8.0, 4.0, &self.pal.hairline);
                    }
                } else if age < 360 {
                    self.draw_mine_spinner(sx + sw * 0.5 - 6.0, vy + vh * 0.40, age);
                } else {
                    for i in 0..6usize {
                        let (x, y, w, cover_h, _) = mine_grid_item_rect(cw, ch, i, 0.0);
                        if y > vy + vh { break; }
                        self.fill_rr(x, y, w, cover_h, 8.0, &self.pal.input);
                        let logo_bg = solid(&self.ctx, 1.0, 1.0, 1.0, 0.06);
                        self.fill_circle(x + w * 0.5, y + cover_h * 0.5, 20.0, &logo_bg);
                        self.fill_rr(x, y + cover_h + 9.0, w * 0.78, 9.0, 4.0, &self.pal.input);
                        self.fill_rr(x, y + cover_h + 26.0, w * 0.46, 8.0, 4.0, &self.pal.hairline);
                    }
                    self.draw_mine_spinner(sx + sw * 0.5 - 6.0, vy + 14.0, age);
                }
            } else if let Some(e) = model.mine_error {
                let expired = e.contains("登录已过期");
                let head = if expired { "登录已过期" } else { "加载失败" };
                let sub = if expired { "请点击右上角头像或重新扫码登录".to_string() } else { e.chars().take(64).collect() };
                self.text(head, 15.0, 600, 1, 1, false, sx, vy + 70.0, sw, 24.0, &self.pal.text);
                self.text(&sub, 12.5, 400, 1, 1, false, sx + 20.0, vy + 100.0, (sw - 40.0).max(80.0), 40.0, &self.pal.weak);
            } else {
                let msg = if model.mine_tab == 1 {
                    "暂无推荐内容"
                } else if model.mine_tab == 6 {
                    "暂无预约内容"
                } else if !model.mine_search.is_empty() {
                    "没有找到相关内容"
                } else {
                    "暂无内容"
                };
                let empty_bg = solid(&self.ctx, 1.0, 1.0, 1.0, 0.04);
                self.fill_circle(sx + sw * 0.5, vy + 92.0, 34.0, &empty_bg);
                self.icon(&self.icons.note, sx + sw * 0.5 - 16.0, vy + 76.0, 32.0, &self.pal.weak, 2.0);
                self.text(msg, 14.0, 400, 1, 1, false, sx, vy + 140.0, sw, 24.0, &self.pal.weak);
            }
        } else {
            self.text("今天", 12.0, 500, 0, 1, false, content_x, vy + 2.0, 120.0, 20.0, &self.pal.sub);
            if model.mine_view_list {
                let start = (scroll / 86.0).floor() as usize;
                for idx in start..count {
                    let (x, y, w, h) = mine_list_item_rect(cw, ch, idx, scroll);
                    if y > vy + vh { break; }
                    if y + h < vy { continue; }
                    let it = &model.mine_items[idx];
                    let rr = (x, y + 2.0, w, h - 4.0);
                    if hover(model.mouse, rr) {
                        self.fill_rr(rr.0, rr.1, rr.2, rr.3, 8.0, &self.pal.hover);
                    }
                    let cx0 = x + 8.0;
                    let cy0 = y + 8.0;
                    let cw0 = 112.0;
                    let ch0 = 63.0;
                    self.fill_rr(cx0, cy0, cw0, ch0, 6.0, &self.pal.input);
                    if idx < model.mine_reveal || !model.mine_loading {
                        self.draw_image_rect(&it.cover, cx0, cy0, cw0, ch0);
                    }
                    if it.duration_ms > 0 {
                        let ds = fmt_time(it.duration_ms as f64 / 1000.0);
                        let bw = est_text_w(&ds, 11.0) + 12.0;
                        self.fill_rr(cx0 + cw0 - bw - 4.0, cy0 + ch0 - 20.0, bw, 16.0, 3.0, &self.pal.black_a);
                        self.text(&ds, 11.0, 400, 1, 1, false, cx0 + cw0 - bw - 4.0, cy0 + ch0 - 20.0, bw, 16.0, &self.pal.text);
                    }
                    let tx = cx0 + cw0 + 14.0;
                    let tw = (x + w - tx - 16.0).max(80.0);
                    let title = fit_text(&it.desc, tw, 15.0);
                    self.text(&title, 15.0, 500, 0, 1, false, tx, y + 12.0, tw, 22.0, &self.pal.text);
                    let author = fit_text(&format!("@{}", it.author), (tw * 0.55).max(40.0), 12.5);
                    self.text(&author, 12.5, 400, 0, 1, false, tx, y + 42.0, (tw * 0.55).max(40.0), 20.0, &self.pal.sub);
                    let dg = format!("♥ {}", fmt_count(it.digg));
                    self.text(&dg, 12.0, 400, 2, 1, false, tx + tw - 100.0, y + 42.0, 100.0, 20.0, &self.pal.weak);
                    if model.mine_batch {
                        let sel = model.mine_selected.iter().any(|s| s == &it.aweme_id);
                        let bx = x + 24.0;
                        let by = y + 24.0;
                        self.fill_circle(bx, by, 11.0, &self.pal.black_a);
                        if sel {
                            self.fill_circle(bx, by, 10.0, &self.pal.red);
                            self.icon(&self.icons.check, bx - 6.0, by - 6.0, 12.0, &self.pal.text, 2.0);
                        } else {
                            self.stroke_circle(bx, by, 9.5, 1.5, &self.pal.text);
                        }
                    }
                    self.fill_r(content_x, y + 85.0, content_w, 1.0, &self.pal.hairline);
                }
            } else {
                let progress_ph = 0.0;
                let _ = progress_ph;
                let _ = (vw, scroll);
                let first_row = (scroll / mine_grid_metrics(cw, ch).7).floor() as usize;
                let cols = mine_grid_metrics(cw, ch).4;
                let start = first_row.saturating_sub(1) * cols;
                let cover_h = mine_grid_metrics(cw, ch).6;
                for idx in start..count {
                    let (x, y, w, ch0, _) = mine_grid_item_rect(cw, ch, idx, scroll);
                    if y > vy + vh { break; }
                    if y + ch0 < vy { continue; }
                    let it = &model.mine_items[idx];
                    self.fill_rr(x, y, w, cover_h, 8.0, &self.pal.input);
                    let revealed = idx < model.mine_reveal;
                    if revealed {
                        let _ = self.draw_image_rect(&it.cover, x, y, w, cover_h);
                    } else {
                        let logo_bg = solid(&self.ctx, 1.0, 1.0, 1.0, 0.07);
                        self.fill_circle(x + w * 0.5, y + cover_h * 0.5, 20.0, &logo_bg);
                        self.icon(&self.icons.note, x + w * 0.5 - 9.0, y + cover_h * 0.5 - 9.0, 18.0, &self.pal.sub, 2.0);
                    }
                    let shade = solid(&self.ctx, 0.0, 0.0, 0.0, 0.34);
                    self.fill_rr(x, y + cover_h - 30.0, w, 30.0, 0.0, &shade);
                    self.icon_fill(&self.icons.heart, x + 8.0, y + cover_h - 24.0, 13.0, &self.pal.text);
                    self.text(&fmt_count(it.digg), 11.5, 500, 0, 1, false, x + 24.0, y + cover_h - 25.0, w - 30.0, 16.0, &self.pal.text);
                    if it.pinned {
                        self.fill_rr(x + 6.0, y + 6.0, 34.0, 18.0, 4.0, &self.pal.yellow);
                        self.text("置顶", 10.0, 600, 1, 1, false, x + 6.0, y + 6.0, 34.0, 18.0, &self.pal.black);
                    }
                    if it.is_images {
                        self.fill_rr(x + w - 30.0, y + 6.0, 24.0, 18.0, 4.0, &self.pal.black_a);
                        self.icon(&self.icons.image, x + w - 26.0, y + 9.0, 12.0, &self.pal.text, 1.4);
                    }
                    if model.mine_batch {
                        let selected = model.mine_selected.iter().any(|s| s == &it.aweme_id);
                        let bx = x + 16.0;
                        let by = y + 16.0;
                        self.fill_circle(bx, by, 11.0, &self.pal.black_a);
                        if selected {
                            self.fill_circle(bx, by, 10.0, &self.pal.red);
                            self.icon(&self.icons.check, bx - 6.0, by - 6.0, 12.0, &self.pal.text, 2.0);
                        } else {
                            self.stroke_circle(bx, by, 9.5, 1.5, &self.pal.text);
                        }
                    }
                    let title = fit_text(&it.desc, w - 4.0, 13.0);
                    self.text(&title, 13.0, 500, 0, 1, false, x, y + cover_h + 6.0, w, 20.0, &self.pal.text);
                    let meta = if it.author.is_empty() { "我的作品".to_string() } else { format!("@{}", it.author) };
                    let meta = fit_text(&meta, w - 4.0, 11.5);
                    self.text(&meta, 11.5, 400, 0, 1, false, x, y + cover_h + 26.0, w, 16.0, &self.pal.weak);
                }
            }
            let content_h = if model.mine_view_list { mine_list_content_height(count) } else { mine_grid_content_height(cw, ch, count) };
            let fy = vy + content_h - scroll - 44.0;
            if model.mine_loading_more {
                self.draw_mine_spinner(sx + sw * 0.5 - 6.0, fy + 14.0, 300);
                self.text("正在加载更多…", 12.0, 400, 1, 1, false, sx, fy + 22.0, sw, 22.0, &self.pal.weak);
            } else if !model.mine_has_more {
                self.fill_r(sx + sw * 0.5 - 22.0, fy + 16.0, 44.0, 1.0, &self.pal.hairline);
                self.text("到底了", 12.0, 400, 1, 1, false, sx, fy + 20.0, sw, 22.0, &self.pal.weak);
            }
        }
        let _ = self.ctx.PopAxisAlignedClip();

        // 滚动条
        let content_h = if model.mine_view_list { mine_list_content_height(count) } else { mine_grid_content_height(cw, ch, count) };
        if count > 0 && model.mine_subtab == 1 && content_h > vh {
            let max_s = (content_h - vh).max(1.0);
            let track_x = sx + sw - 7.0;
            let thumb_h = (vh * vh / content_h).clamp(24.0, vh);
            let thumb_y = vy + (vh - thumb_h) * (scroll / max_s);
            self.fill_rr(track_x, vy + 4.0, 2.5, vh - 8.0, 1.25, &self.pal.hairline);
            self.fill_rr(track_x, thumb_y, 2.5, thumb_h, 1.25, &self.pal.weak);
        }

        // 批量操作底栏
        if model.mine_batch {
            let bb = mine_batch_bar_rect(cw, ch);
            self.fill_r(bb.0, bb.1, bb.2, bb.3, &self.pal.panel);
            self.fill_r(bb.0, bb.1, bb.2, 1.0, &self.pal.hairline);
            let sel_n = model.mine_selected.len();
            self.text(&format!("已选 {} 项", sel_n), 13.0, 500, 0, 1, false, content_x + 100.0, bb.1, 140.0, bb.3, &self.pal.text);
            let ar = mine_batch_all_rect(cw, ch);
            self.fill_rr(ar.0, ar.1, ar.2, ar.3, 15.0, &self.pal.input);
            let all_sel = count > 0 && model.mine_items.iter().all(|it| model.mine_selected.iter().any(|s| s == &it.aweme_id));
            self.text(if all_sel { "取消全选" } else { "全选" }, 12.5, 500, 1, 1, false, ar.0, ar.1, ar.2, ar.3, &self.pal.sub);
            let rr = mine_batch_remove_rect(cw, ch);
            if sel_n > 0 {
                let rm_bg = solid(&self.ctx, 0.99, 0.17, 0.33, 0.18);
                self.fill_rr(rr.0, rr.1, rr.2, rr.3, 17.0, &rm_bg);
                self.text("移除", 12.5, 600, 1, 1, false, rr.0, rr.1, rr.2, rr.3, &self.pal.red);
            } else {
                self.fill_rr(rr.0, rr.1, rr.2, rr.3, 17.0, &self.pal.input);
                self.text("移除", 12.5, 500, 1, 1, false, rr.0, rr.1, rr.2, rr.3, &self.pal.weak);
            }
            let dr = mine_batch_done_rect(cw, ch);
            self.fill_rr(dr.0, dr.1, dr.2, dr.3, 17.0, &self.pal.red);
            self.text("完成", 12.5, 600, 1, 1, false, dr.0, dr.1, dr.2, dr.3, &self.pal.text);
        }

        // 筛选下拉菜单（覆盖在内容之上）
        if model.mine_sort_open {
            let fr = mine_sort_button_rect(cw, ch);
            let mx0 = fr.0 - 6.0;
            let my0 = fr.1 + 34.0;
            let mw = fr.2 + 12.0;
            let mh = MINE_SORT_OPTS.len() as f32 * 34.0 + 4.0;
            self.fill_rr(mx0 + 1.0, my0 + 2.0, mw, mh, 8.0, &self.pal.black_a);
            self.fill_rr(mx0, my0, mw, mh, 8.0, &self.pal.panel);
            for (i, opt) in MINE_SORT_OPTS.iter().enumerate() {
                let r = mine_sort_opt_rect(cw, ch, i);
                let sel = model.mine_sort_mode as usize == i;
                if sel || hover(model.mouse, r) {
                    self.fill_rr(r.0 + 3.0, r.1 + 2.0, r.2 - 6.0, r.3 - 4.0, 6.0, &self.pal.hover);
                }
                self.text(opt, 12.5, if sel { 600 } else { 400 }, 0, 1, false, r.0 + 12.0, r.1, r.2 - 24.0, r.3, if sel { &self.pal.red } else { &self.pal.sub });
                if sel {
                    self.icon(&self.icons.check, r.0 + r.2 - 26.0, r.1 + 10.0, 12.0, &self.pal.red, 2.0);
                }
            }
        }
    }

    unsafe fn draw_pick_tabs(&self, model: &UiModel, cw: f32, ch: f32, comments_open: bool) {
        if !model.pick_active || model.fullscreen {
            return;
        }
        let rects = pick_tab_rects(cw, ch, model.fullscreen, comments_open);
        for (i, r) in rects.into_iter().enumerate() {
            let (tab_id, label) = crate::feed::PICK_TABS[i];
            let selected = model.pick_tab == i;
            let hot = hover(model.mouse, r);
            if selected {
                self.fill_rr(r.0, r.1, r.2, r.3, 15.0, &self.pal.red);
            } else {
                let bg = solid(&self.ctx, 0.0, 0.0, 0.0, if hot { 0.72 } else { 0.52 });
                self.fill_rr(r.0, r.1, r.2, r.3, 15.0, &bg);
            }
            let col = if selected { &self.pal.text } else { &self.pal.sub };
            self.text(label, 13.0, if selected { 600 } else { 500 }, 1, 1, false, r.0, r.1, r.2, r.3, col);
            let _ = tab_id;
        }
    }

    unsafe fn draw_help_overlay(&self, model: &UiModel, cw: f32, ch: f32) {
        let scrim = solid(&self.ctx, 0.0, 0.0, 0.0, 0.62);
        self.fill_r(0.0, 0.0, cw, ch, &scrim);
        let (px, py, pw, ph) = help_modal_rect(cw, ch);
        self.fill_rr(px + 1.0, py + 3.0, pw, ph, 16.0, &self.pal.black_a);
        self.fill_rr(px, py, pw, ph, 14.0, &self.pal.panel);
        self.text("键盘快捷键", 18.0, 600, 0, 1, false, px + 22.0, py + 10.0, 220.0, 34.0, &self.pal.text);
        let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
        let cx = px + pw - 28.0;
        let cy = py + 27.0;
        let _ = self.ctx.DrawLine(
            d2dc::D2D_POINT_2F { x: cx - 5.0, y: cy - 5.0 },
            d2dc::D2D_POINT_2F { x: cx + 5.0, y: cy + 5.0 },
            &self.pal.sub, 1.5, &st,
        );
        let _ = self.ctx.DrawLine(
            d2dc::D2D_POINT_2F { x: cx + 5.0, y: cy - 5.0 },
            d2dc::D2D_POINT_2F { x: cx - 5.0, y: cy + 5.0 },
            &self.pal.sub, 1.5, &st,
        );
        self.fill_r(px, py + 46.0, pw, 1.0, &self.pal.hairline);

        // Left category tabs (official three groups).
        let tabs: [(&str, u8); 3] = [("互动类", 0), ("功能类", 1), ("播放类", 2)];
        for (i, (label, kind)) in tabs.iter().enumerate() {
            let tx = px + 10.0;
            let ty = py + 58.0 + i as f32 * 40.0;
            let tw = 116.0;
            let th = 34.0;
            if i == 0 {
                self.fill_rr(tx, ty, tw, th, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.08));
            }
            let col = if i == 0 { &self.pal.text } else { &self.pal.sub };
            let ix = tx + 12.0;
            let iy = ty + 9.0;
            match *kind {
                0 => self.icon(&self.icons.heart, ix, iy, 16.0, col, 1.4),
                1 => self.icon(&self.icons.compass_needle, ix, iy, 16.0, col, 1.4),
                _ => self.icon(&self.icons.play, ix, iy, 16.0, col, 1.4),
            }
            self.text(label, 13.5, if i == 0 { 600 } else { 400 }, 0, 1, false, tx + 36.0, ty, tw - 40.0, th, col);
        }

        // Right shortcut list: three sections exactly as official PC panel.
        let sections: [(&str, &[(&str, &str)]); 3] = [
            ("互动类", &[
                ("赞/取消赞", "Z"),
                ("收藏/取消收藏", "C"),
                ("关注/取消关注", "G"),
                ("进入作者主页", "F"),
                ("评论", "X"),
                ("复制分享口令", "V"),
                ("推荐给朋友", "P"),
                ("不感兴趣", "R"),
            ]),
            ("功能类", &[
                ("相关推荐", "N"),
                ("多窗口", "Q"),
                ("关闭窗口", "Shift+Q"),
            ]),
            ("播放类", &[
                ("开始/关闭弹幕", "B"),
                ("清屏", "J"),
                ("自动连播", "K"),
                ("网页内全屏", "Y"),
                ("全屏", "H"),
                ("稍后再看", "L"),
                ("小窗模式", "U"),
                ("音量调整", "Shift +/Shift -"),
                ("上下翻页", "↑ ↓"),
                ("快进快退（长按 → 时2倍速）", "← →"),
                ("暂停", "空格"),
            ]),
        ];
        let lx = px + 138.0;
        let lw = pw - 138.0 - 22.0;
        let hdr_h = 22.0f32;
        let row_h = 21.5f32;
        let mut y = py + 56.0;
        for (sec, rows) in sections.iter() {
            self.text(sec, 14.5, 600, 0, 1, false, lx, y, lw, hdr_h, &self.pal.text);
            y += hdr_h;
            for (label, key) in rows.iter() {
                let kw = 108.0f32;
                let kh = 20.0f32;
                let kx = lx + lw - kw;
                let ky = y + (row_h - kh) * 0.5;
                self.fill_rr(kx, ky, kw, kh, 6.0, &self.pal.input);
                let key_edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.08);
                let krr = d2d::D2D1_ROUNDED_RECT { rect: d2dc::D2D_RECT_F { left: kx + 0.5, top: ky + 0.5, right: kx + kw - 0.5, bottom: ky + kh - 0.5 }, radiusX: 6.0, radiusY: 6.0 };
                let _ = self.ctx.DrawRoundedRectangle(&krr, &key_edge, 1.0, None);
                let ksize = if key.chars().count() > 10 { 10.5 } else if key.chars().count() > 4 { 11.5 } else { 12.0 };
                self.text(key, ksize, 600, 1, 1, false, kx, ky, kw, kh, &self.pal.text);
                self.text(label, 12.5, 400, 0, 1, false, lx, y, lw - kw - 10.0, row_h, &self.pal.sub);
                y += row_h;
            }
        }

        // Footer: 恢复默认 / 保存修改.
        self.fill_r(px, py + ph - 54.0, pw, 1.0, &self.pal.hairline);
        let (rx, ry, rw, rh) = help_reset_btn_rect(cw, ch);
        let rr = d2d::D2D1_ROUNDED_RECT {
            rect: d2dc::D2D_RECT_F { left: rx, top: ry, right: rx + rw, bottom: ry + rh },
            radiusX: 8.0, radiusY: 8.0,
        };
        let _ = self.ctx.DrawRoundedRectangle(&rr, &self.pal.track, 1.0, &st);
        self.icon(&self.icons.replay, rx + 10.0, ry + 7.0, 16.0, &self.pal.text, 1.4);
        self.text("恢复默认", 12.5, 500, 0, 1, false, rx + 30.0, ry, rw - 34.0, rh, &self.pal.text);
        let (sx2, sy2, sw2, sh2) = help_save_btn_rect(cw, ch);
        self.fill_rr(sx2, sy2, sw2, sh2, 8.0, &self.pal.input);
        self.text("保存修改", 12.5, 500, 1, 1, false, sx2, sy2, sw2, sh2, &self.pal.weak);
        let _ = model;
    }

    /// Live text (no layout cache): telemetry strings change every tick and would churn the
    /// shared 1024-entry layout cache used by the rest of the UI.
    #[allow(clippy::too_many_arguments)]
    unsafe fn text_live(
        &self,
        s: &str,
        size: f32,
        weight: i32,
        ha: u8,
        va: u8,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        brush: &d2d::ID2D1SolidColorBrush,
    ) {
        if s.is_empty() || w <= 1.0 || h <= 1.0 {
            return;
        }
        // v1.0.89：与 Ui::text 一致，未缓存文本也跟随当前字体缩放
        let size = size * font_scale();
        let fmt = self.fmt(size, weight, ha, va, false);
        let wide: Vec<u16> = s.encode_utf16().collect();
        if let Ok(l) = self.dwrite.CreateTextLayout(&wide, &fmt, w, h) {
            let origin = d2dc::D2D_POINT_2F { x, y };
            let _ = self.ctx.DrawTextLayout(origin, &l, brush, d2d::D2D1_DRAW_TEXT_OPTIONS_CLIP);
        }
    }


    /// v1.0.61 设置中心（960×700 模态弹窗）：5 Tab + 下拉 + 确认弹窗，几何与 hit_test 共用 `settings_layout`。
    unsafe fn draw_settings_menu(&self, model: &UiModel, cw: f32, ch: f32) {
        let s = &model.settings;
        let lay = settings_layout(cw, ch, s);
        let (mx, my, mw, mh) = lay.modal;
        let (bx, by, bw, bh) = lay.body;
        let right = bx + bw;
        let scroll = s.scroll.clamp(0.0, lay.max_scroll);

        let t0 = solid(&self.ctx, 1.0, 1.0, 1.0, 0.93);
        let t1 = solid(&self.ctx, 1.0, 1.0, 1.0, 0.68);
        let t2 = solid(&self.ctx, 1.0, 1.0, 1.0, 0.44);
        let weak = solid(&self.ctx, 1.0, 1.0, 1.0, 0.30);
        let white = solid(&self.ctx, 1.0, 1.0, 1.0, 1.0);
        let red = solid(&self.ctx, 0.9961, 0.1725, 0.3333, 1.0);
        let cyan = solid(&self.ctx, 0.1451, 0.9569, 0.9333, 1.0);
        let purple = solid(&self.ctx, 0.545, 0.561, 1.0, 1.0);
        let card = solid(&self.ctx, 1.0, 1.0, 1.0, 0.035);
        let card_edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.055);
        let row_hover = solid(&self.ctx, 1.0, 1.0, 1.0, 0.045);
        let sep = solid(&self.ctx, 1.0, 1.0, 1.0, 0.045);
        let sec_col = solid(&self.ctx, 0.557, 0.569, 0.627, 1.0);
        let link_col = solid(&self.ctx, 0.561, 0.718, 1.0, 1.0);

        let find = |hit: SettingsHit| -> Option<(f32, f32, f32, f32)> {
            lay.elems.iter().find(|e| e.hit == hit).map(|e| e.rect)
        };
        let stroke_rr = |x: f32, y: f32, w: f32, h: f32, rad: f32, b: &d2d::ID2D1SolidColorBrush, sw: f32| {
            if w <= 0.0 || h <= 0.0 {
                return;
            }
            let rr = d2d::D2D1_ROUNDED_RECT {
                rect: d2dc::D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h },
                radiusX: rad.min(w * 0.5).min(h * 0.5),
                radiusY: rad.min(w * 0.5).min(h * 0.5),
            };
            let _ = self.ctx.DrawRoundedRectangle(&rr, b, sw, None);
        };
        let grad_rr = |x: f32,
                       y: f32,
                       w: f32,
                       h: f32,
                       rad: f32,
                       stops: &[(f32, f32, f32, f32, f32)],
                       p0: (f32, f32),
                       p1: (f32, f32)| {
            let gs: Vec<d2dc::D2D1_GRADIENT_STOP> = stops
                .iter()
                .map(|&(p, r, g, b, a)| d2dc::D2D1_GRADIENT_STOP {
                    position: p,
                    color: d2dc::D2D1_COLOR_F { r, g, b, a },
                })
                .collect();
            let rt: &d2d::ID2D1RenderTarget = &self.ctx;
            if let Ok(coll) = rt.CreateGradientStopCollection(&gs, d2d::D2D1_GAMMA_2_2, d2d::D2D1_EXTEND_MODE_CLAMP) {
                let props = d2d::D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                    startPoint: d2dc::D2D_POINT_2F { x: p0.0, y: p0.1 },
                    endPoint: d2dc::D2D_POINT_2F { x: p1.0, y: p1.1 },
                };
                if let Ok(br) = rt.CreateLinearGradientBrush(&props, None, &coll) {
                    let rr = d2d::D2D1_ROUNDED_RECT {
                        rect: d2dc::D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h },
                        radiusX: rad.min(w * 0.5).min(h * 0.5),
                        radiusY: rad.min(w * 0.5).min(h * 0.5),
                    };
                    let _ = self.ctx.FillRoundedRectangle(&rr, &br);
                }
            }
        };

        // 1) 全窗遮罩
        let scrim = solid(&self.ctx, 0.0, 0.0, 0.0, 0.62);
        self.fill_r(0.0, 0.0, cw, ch, &scrim);

        // 2) 弹窗阴影 + 底板 + 描边
        let sh1 = solid(&self.ctx, 0.0, 0.0, 0.0, 0.35);
        self.fill_rr(mx - 12.0, my + 14.0, mw + 24.0, mh, 24.0, &sh1);
        let sh2 = solid(&self.ctx, 0.0, 0.0, 0.0, 0.65);
        self.fill_rr(mx, my + 12.0, mw, mh, 16.0, &sh2);
        grad_rr(
            mx,
            my,
            mw,
            mh,
            16.0,
            &[
                (0.0, 32.0 / 255.0, 33.0 / 255.0, 44.0 / 255.0, 1.0),
                (1.0, 28.0 / 255.0, 29.0 / 255.0, 39.0 / 255.0, 1.0),
            ],
            (0.0, my),
            (0.0, my + mh),
        );
        stroke_rr(mx + 0.5, my + 0.5, mw - 1.0, mh - 1.0, 16.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.08), 1.0);

        // 3) 左侧栏
        let side_w = SETTINGS_SIDE_W.min((mw * 0.32).max(150.0));
        self.fill_r(mx + side_w, my + 1.0, 1.0, mh - 2.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
        self.text("设置", 21.0, 700, 0, 1, false, mx + 24.0, my + 22.0, side_w - 40.0, 30.0, &t0);
        let tab_icons: [&d2d::ID2D1PathGeometry; SETTINGS_TAB_COUNT] = [
            &self.icons.gear,
            &self.icons.playc,
            &self.icons.db,
            &self.icons.key,
            &self.icons.info,
            &self.icons.download,
        ];
        for i in 0..SETTINGS_TAB_COUNT {
            let r = match find(SettingsHit::Tab(i as u8)) {
                Some(r) => r,
                None => continue,
            };
            let active = s.tab as usize == i;
            let hot = hover(model.mouse, r);
            if active {
                self.fill_rr(r.0, r.1, r.2, r.3, 10.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.095));
                self.fill_rr(r.0, r.1 + 13.0, 3.0, 18.0, 1.5, &red);
            } else if hot {
                self.fill_rr(r.0, r.1, r.2, r.3, 10.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.055));
            }
            let col = if active || hot { &t0 } else { &t1 };
            self.icon(tab_icons[i], r.0 + 12.0, r.1 + 13.0, 18.0, col, 1.6);
            self.text(
                SETTINGS_TAB_NAMES[i],
                14.0,
                if active { 600 } else { 500 },
                0,
                1,
                false,
                r.0 + 41.0,
                r.1,
                r.2 - 48.0,
                r.3,
                col,
            );
        }
        let ver_small = format!("Rustreel {}", s.version);
        self.text(&ver_small, 11.5, 400, 0, 1, false, mx + 24.0, my + mh - 38.0, side_w - 40.0, 18.0, &weak);

        // 右上关闭按钮
        if let Some(r) = find(SettingsHit::Close) {
            if hover(model.mouse, r) {
                self.fill_circle(r.0 + r.2 * 0.5, r.1 + r.3 * 0.5, 16.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.09));
            }
            self.icon(&self.icons.close, r.0 + 8.0, r.1 + 8.0, 16.0, &t1, 1.6);
        }

        // 4) Tab 头部（固定，不随内容滚动）
        let tab = s.tab.min(SETTINGS_TAB_MAX) as usize;
        self.text(SETTINGS_TAB_NAMES[tab], 20.0, 600, 0, 1, false, bx, my + 22.0, bw - 56.0, 30.0, &t0);
        self.text(SETTINGS_TAB_SUBS[tab], 12.5, 400, 0, 1, false, bx, my + 52.0, bw - 56.0, 18.0, &t2);

        // 通用控件绘制
        let draw_toggle = |r: (f32, f32, f32, f32), on: bool, enabled: bool| {
            let a = if enabled { 1.0 } else { 0.42 };
            let tx = r.0 + (r.2 - ST_TOG_TRACK_W) * 0.5;
            let ty = r.1 + (r.3 - ST_TOG_TRACK_H) * 0.5;
            // 开启态红，关闭态深灰（不抢视觉，红只留选中态）
            let track = if on {
                solid(&self.ctx, 0.9961, 0.1725, 0.3333, a)
            } else {
                solid(&self.ctx, 0.27, 0.28, 0.31, a)
            };
            self.fill_rr(tx, ty, ST_TOG_TRACK_W, ST_TOG_TRACK_H, ST_TOG_TRACK_H * 0.5, &track);
            let rad = 6.5f32;
            let kx = tx + if on { ST_TOG_TRACK_W - 2.5 - rad } else { 2.5 + rad };
            let kb = solid(&self.ctx, 1.0, 1.0, 1.0, if enabled { 1.0 } else { 0.55 });
            self.fill_circle(kx, ty + ST_TOG_TRACK_H * 0.5, rad, &kb);
        };
        let draw_dd = |r: (f32, f32, f32, f32), val: &str, open: bool, enabled: bool| {
            let a = if enabled { 1.0 } else { 0.42 };
            let bg = solid(&self.ctx, 1.0, 1.0, 1.0, if open { 0.10 } else { 0.06 } * a);
            self.fill_rr(r.0, r.1, r.2, r.3, 8.0, &bg);
            stroke_rr(r.0 + 0.5, r.1 + 0.5, r.2 - 1.0, r.3 - 1.0, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.12 * a), 1.0);
            let tc = if enabled { &t0 } else { &weak };
            self.text(val, 12.5, 500, 0, 1, false, r.0 + 11.0, r.1, r.2 - 32.0, r.3, tc);
            self.icon(&self.icons.chev_down, r.0 + r.2 - 25.0, r.1 + (r.3 - 14.0) * 0.5, 14.0, if enabled { &t2 } else { &weak }, 1.6);
        };
        let draw_pill = |r: (f32, f32, f32, f32), label: &str, enabled: bool| {
            let hot = enabled && hover(model.mouse, r);
            let a = if enabled { if hot { 0.14 } else { 0.08 } } else { 0.04 };
            self.fill_rr(r.0, r.1, r.2, r.3, r.3 * 0.5, &solid(&self.ctx, 1.0, 1.0, 1.0, a));
            let tc = if enabled { &t0 } else { &weak };
            self.text(label, 12.2, 500, 1, 1, false, r.0, r.1, r.2, r.3, tc);
        };
        let draw_primary = |r: (f32, f32, f32, f32), label: &str, enabled: bool| {
            let hot = enabled && hover(model.mouse, r);
            let (cr, cg, cb, ca) = if enabled {
                if hot {
                    (1.0, 65.0 / 255.0, 102.0 / 255.0, 1.0)
                } else {
                    (0.9961, 0.1725, 0.3333, 1.0)
                }
            } else {
                (0.9961, 0.1725, 0.3333, 0.32)
            };
            self.fill_rr(r.0, r.1, r.2, r.3, r.3 * 0.5, &solid(&self.ctx, cr, cg, cb, ca));
            let tc = solid(&self.ctx, 1.0, 1.0, 1.0, if enabled { 1.0 } else { 0.55 });
            self.text(label, 13.5, 600, 1, 1, false, r.0, r.1, r.2, r.3, &tc);
        };
        let sy = |ly: f32| by + ly - scroll;
        let sec = |ly: f32, title: &str| {
            self.text(title, 12.5, 500, 0, 1, false, bx + 2.0, sy(ly) + 8.0, bw - 4.0, 22.0, &sec_col);
        };
        let group = |ly: f32, h: f32, row_hs: &[f32]| {
            let y = sy(ly);
            self.fill_rr(bx, y, bw, h, 12.0, &card);
            stroke_rr(bx + 0.5, y + 0.5, bw - 1.0, h - 1.0, 12.0, &card_edge, 1.0);
            let mut yy = y;
            for (i, rh) in row_hs.iter().enumerate() {
                if i > 0 {
                    self.fill_r(bx + 16.0, yy, bw - 32.0, 1.0, &sep);
                }
                yy += *rh;
            }
        };
        let row_text = |ly: f32, rh: f32, title: &str, sub: &str, reserve: f32, dim: bool, two_line: bool| {
            let y = sy(ly);
            let col = if dim { &weak } else { &t0 };
            let subc = if dim { &weak } else { &t2 };
            let ty = y + if two_line { 11.0 } else { 9.5 };
            let syy = y + if two_line { 31.5 } else { 29.0 };
            let avail_w = (bw - 32.0 - reserve).max(40.0);
            // 随 font_ui 放大时若超出右侧控件前的可用宽，按比微缩字号（带下限），避免裁掉后半句或挤到按钮
            let fit_fs = |base: f32, floor: f32| -> f32 {
                let tw = est_text_w(if base > 12.0 { title } else { sub }, base);
                if tw > avail_w && tw > 0.1 { (base * avail_w / tw).max(floor) } else { base }
            };
            let t_fs = fit_fs(13.6, 10.8);
            let s_fs = if two_line { 11.5 } else { fit_fs(11.5, 9.6) };
            self.text(title, t_fs, 500, 0, 0, false, bx + 16.0, ty, avail_w, 19.0, col);
            self.text(
                sub,
                s_fs,
                400,
                0,
                0,
                two_line,
                bx + 16.0,
                syy,
                (bw - 32.0 - reserve).max(40.0),
                if two_line { (rh - 36.0).max(16.0) } else { 17.0 },
                subc,
            );
        };
        let keycap = |x: f32, y: f32, label: &str| -> f32 {
            // 键位徽章统一尺寸（所有键帽同宽同高，文字居中）
            let kw = ST_KEYCAP_W;
            self.fill_rr(x, y, kw, ST_KEYCAP_H, 6.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.09));
            stroke_rr(x + 0.5, y + 0.5, kw - 1.0, ST_KEYCAP_H - 1.0, 6.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.13), 1.0);
            self.fill_rr(x + 3.0, y + ST_KEYCAP_H - 3.5, kw - 6.0, 2.0, 1.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.38));
            self.text(label, 11.5, 600, 1, 1, false, x, y, kw, ST_KEYCAP_H - 1.0, &t0);
            kw
        };

        // 5) 内容区裁剪
        let clip = d2dc::D2D_RECT_F { left: bx - 4.0, top: by, right: right + 4.0, bottom: by + bh };
        let _ = self.ctx.PushAxisAlignedClip(&clip, d2d::D2D1_ANTIALIAS_MODE_ALIASED);

        match tab {
            0 => {
                // ---- 基本设置 ----
                let mut y = 0.0f32;
                // 窗口与启动
                sec(y, "窗口与启动");
                let g1 = y + ST_SEC_H;
                group(g1, 3.0 * ST_ROW_H, &[ST_ROW_H; 3]);
                let togs = [
                    (ST_TOGGLE_TRAY, s.tray_close),
                    (ST_TOGGLE_REMEMBER, s.remember_window),
                    (ST_TOGGLE_AUTOSTART, s.autostart),
                ];
                for i in 0..3usize {
                    let ly = g1 + i as f32 * ST_ROW_H;
                    row_text(ly, ST_ROW_H, ST_BASIC_ROWS[i].0, ST_BASIC_ROWS[i].1, 84.0, false, false);
                    let r = find(SettingsHit::Toggle(togs[i].0))
                        .unwrap_or((right - 16.0 - ST_TOG_HIT_W, sy(ly) + (ST_ROW_H - ST_TOG_HIT_H) * 0.5, ST_TOG_HIT_W, ST_TOG_HIT_H));
                    draw_toggle(r, togs[i].1, true);
                }
                y = g1 + 3.0 * ST_ROW_H;

                // 偏好记忆
                sec(y, "偏好记忆");
                let g2 = y + ST_SEC_H;
                group(g2, ST_ROW_H, &[ST_ROW_H]);
                row_text(g2, ST_ROW_H, ST_REMEMBER_SETTINGS_ROW.0, ST_REMEMBER_SETTINGS_ROW.1, 84.0, false, false);
                if let Some(r) = find(SettingsHit::Toggle(ST_TOGGLE_REMEMBER_SETTINGS)) {
                    draw_toggle(r, s.remember_settings, true);
                } else {
                    let tr = (right - 16.0 - ST_TOG_HIT_W, sy(g2) + (ST_ROW_H - ST_TOG_HIT_H) * 0.5, ST_TOG_HIT_W, ST_TOG_HIT_H);
                    draw_toggle(tr, s.remember_settings, false);
                }
                y = g2 + ST_ROW_H;

                // 使用记录
                sec(y, "使用记录");
                let g3 = y + ST_SEC_H;
                group(g3, ST_ROW_H, &[ST_ROW_H]);
                row_text(g3, ST_ROW_H, "搜索历史", "最近搜索词保存在本机，最多 12 条；搜索面板内仍可逐条删除", 170.0, false, false);
                let cnt_s = format!("{} 条", s.cache.search_history_count);
                self.text(
                    &cnt_s,
                    12.5,
                    500,
                    2,
                    1,
                    false,
                    right - 16.0 - ST_ACTION_W - 8.0 - 64.0,
                    sy(g3),
                    64.0,
                    ST_ROW_H,
                    if s.cache.search_history_count == 0 { &weak } else { &t1 },
                );
                let pr = find(SettingsHit::Button(ST_BTN_CLEAR_HISTORY))
                    .unwrap_or((right - 16.0 - ST_ACTION_W, sy(g3) + (ST_ROW_H - ST_ACTION_H) * 0.5, ST_ACTION_W, ST_ACTION_H));
                draw_pill(pr, "清空", s.cache.search_history_count > 0);
                y = g3 + ST_ROW_H;

                // 存储
                sec(y, "存储");
                let g4 = y + ST_SEC_H;
                group(g4, ST_ROW_H, &[ST_ROW_H]);
                let row_r = (bx, sy(g4), bw, ST_ROW_H);
                if hover(model.mouse, row_r) {
                    self.fill_rr(row_r.0, row_r.1, row_r.2, row_r.3, 12.0, &row_hover);
                }
                row_text(g4, ST_ROW_H, "缓存管理", "图片缓存、网页缓存、暂存数据与自动清理规则", 170.0, false, false);
                let total_s = crate::cache::fmt_bytes(s.cache.total_clearable);
                self.text(&total_s, 13.5, 600, 2, 1, false, right - 16.0 - 22.0 - 140.0, sy(g4), 140.0, ST_ROW_H, &t0);
                self.icon(&self.icons.chev_right, right - 16.0 - 16.0, sy(g4) + (ST_ROW_H - 16.0) * 0.5, 16.0, &t2, 1.6);
                y = g4 + ST_ROW_H;

                // 字体大小：一行入口卡片（点击展开/收起；展开后在同一张卡片内列出 5 类文字 + 2 项尺寸）
                y += ST_SEC_H;
                let g5 = y;
                let font_open = !s.font_group_collapsed;
                let frows: usize = if font_open { 8 } else { 1 };
                group(g5, frows as f32 * ST_ROW_H, &vec![ST_ROW_H; frows]);
                let tgl_r = find(SettingsHit::Button(ST_BTN_FONT_TOGGLE)).unwrap_or((bx, sy(g5), bw, ST_ROW_H));
                if hover(model.mouse, tgl_r) {
                    self.fill_rr(bx, sy(g5), bw, ST_ROW_H, 12.0, &row_hover);
                    self.fill_r(bx + 16.0, sy(g5), bw - 32.0, 1.0, &sep);
                }
                row_text(
                    g5,
                    ST_ROW_H,
                    "字体大小",
                    "界面、评论、导航栏、弹幕与视频详情文字；评论区头像与右侧操作栏大小",
                    150.0,
                    false,
                    false,
                );
                let fold_hint = if s.font_group_collapsed { "已收起 · 点击展开" } else { "点击收起" };
                let fhw = est_text_w(fold_hint, 11.5) + 30.0;
                self.text(fold_hint, 11.5, 400, 1, 1, false, right - 18.0 - fhw, sy(g5), fhw - 22.0, ST_ROW_H, &t2);
                self.icon(
                    if s.font_group_collapsed { &self.icons.chev_right } else { &self.icons.chev_down },
                    right - 18.0 - 16.0,
                    sy(g5) + (ST_ROW_H - 14.0) * 0.5,
                    14.0,
                    &t2,
                    1.6,
                );
                if font_open {
                    let font_levels = [s.font_ui, s.font_comment, s.font_nav, s.font_danmaku, s.font_detail];
                    for cat in 0..5usize {
                        let ly = g5 + (1 + cat) as f32 * ST_ROW_H;
                        row_text(ly, ST_ROW_H, ST_FONT_ROWS[cat].0, ST_FONT_ROWS[cat].1, 180.0, false, false);
                        let cur = font_levels[cat].min(2) as usize;
                        let sgx = right - 16.0 - 174.0 - 3.0;
                        self.fill_rr(sgx, sy(ly) + (ST_ROW_H - 30.0) * 0.5, 180.0, 30.0, 15.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.05));
                        for level in 0..3usize {
                            let r = find(SettingsHit::Button(ST_BTN_FONT_BASE + cat as u8 * 3 + level as u8))
                                .unwrap_or((right - 16.0 - 174.0 + level as f32 * 60.0, sy(ly) + (ST_ROW_H - 30.0) * 0.5, 54.0, 30.0));
                            let on = cur == level;
                            let hot = hover(model.mouse, r);
                            if on {
                                self.fill_rr(r.0, r.1, r.2, r.3, 15.0, &red);
                            } else if hot {
                                self.fill_rr(r.0, r.1, r.2, r.3, 15.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.13));
                            }
                            let tc = if on { &white } else if hot { &t0 } else { &t1 };
                            self.text(FONT_LEVEL_LABELS[level], 12.5, if on { 600 } else { 500 }, 1, 1, false, r.0, r.1, r.2, r.3, tc);
                        }
                    }
                    let extra_rows: [(u8, &str, &str, u8, &[&str; 3]); 2] = [
                        (ST_BTN_CAVATAR_BASE, "评论区头像大小", "主楼与楼中楼回复的头像大小（正文自动让位）", s.comment_avatar.min(2), &COMMENT_AVATAR_LABELS),
                        (ST_BTN_RAIL_SIZE_BASE, "右侧操作栏大小", "作者头像、关注与点赞/评论/收藏/分享图标及数字", s.rail_item.min(2), &RAIL_ITEM_LABELS),
                    ];
                    for (i, (base_id, title, sub, cur_u8, labels)) in extra_rows.iter().enumerate() {
                        let ly = g5 + (6 + i) as f32 * ST_ROW_H;
                        row_text(ly, ST_ROW_H, title, sub, 180.0, false, false);
                        let cur = (*cur_u8).min(2) as usize;
                        let sgx = right - 16.0 - 174.0 - 3.0;
                        self.fill_rr(sgx, sy(ly) + (ST_ROW_H - 30.0) * 0.5, 180.0, 30.0, 15.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.05));
                        for level in 0..3usize {
                            let r = find(SettingsHit::Button(*base_id + level as u8))
                                .unwrap_or((right - 16.0 - 174.0 + level as f32 * 60.0, sy(ly) + (ST_ROW_H - 30.0) * 0.5, 54.0, 30.0));
                            let on = cur == level;
                            let hot = hover(model.mouse, r);
                            if on {
                                self.fill_rr(r.0, r.1, r.2, r.3, 15.0, &red);
                            } else if hot {
                                self.fill_rr(r.0, r.1, r.2, r.3, 15.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.13));
                            }
                            let tc = if on { &white } else if hot { &t0 } else { &t1 };
                            self.text(labels[level], 12.0, if on { 600 } else { 500 }, 1, 1, false, r.0, r.1, r.2, r.3, tc);
                        }
                    }
                }
            }
            1 => {
                // ---- 播放与画质 ----
                let mut y = 0.0f32;
                // 视频插帧
                sec(y, "视频插帧");
                let g1 = y + ST_SEC_H;
                group(g1, 4.0 * ST_ROW_H, &[ST_ROW_H; 4]);
                let r0 = g1;
                let r1 = g1 + ST_ROW_H;
                let r2 = g1 + 2.0 * ST_ROW_H;
                let r3 = g1 + 3.0 * ST_ROW_H;
                let sub0 = if s.interp_on { s.interp_out_text } else { ST_PLAY_ROWS[0].1 };
                row_text(r0, ST_ROW_H, ST_PLAY_ROWS[0].0, sub0, 84.0, false, false);
                if let Some(r) = find(SettingsHit::Toggle(ST_TOGGLE_INTERP)) {
                    draw_toggle(r, s.interp_on, true);
                }
                let dim = !s.interp_on;
                row_text(r1, ST_ROW_H, ST_PLAY_ROWS[1].0, ST_PLAY_ROWS[1].1, 170.0, dim, false);
                let tlabel = s
                    .target_opts
                    .get(settings_dd_selected(s, ST_DD_TARGET))
                    .cloned()
                    .unwrap_or_else(|| "自动".to_string());
                if let Some(r) = find(SettingsHit::Dropdown(ST_DD_TARGET)) {
                    draw_dd(r, &tlabel, s.dropdown == ST_DD_TARGET, true);
                } else {
                    draw_dd((right - 16.0 - ST_DD_W, sy(r1) + (ST_ROW_H - ST_DD_H) * 0.5, ST_DD_W, ST_DD_H), &tlabel, false, false);
                }
                // v1.0.68 方案C：下拉显示用户请求档；若性能保护自动降档，副标题标注当前运行档。
                let qsub = if s.interp_on && s.interp_runtime_quality < s.interp_quality {
                    format!(
                        "当前运行：{}（性能保护，重选可恢复）",
                        ["性能", "均衡", "画质"][(s.interp_runtime_quality as usize).min(2)]
                    )
                } else {
                    ST_PLAY_ROWS[2].1.to_string()
                };
                row_text(r2, ST_ROW_H, ST_PLAY_ROWS[2].0, &qsub, 150.0, dim, false);
                let qlabel = ["性能", "均衡", "画质"][(s.interp_quality as usize).min(2)];
                if let Some(r) = find(SettingsHit::Dropdown(ST_DD_QUALITY)) {
                    draw_dd(r, qlabel, s.dropdown == ST_DD_QUALITY, true);
                } else {
                    draw_dd((right - 16.0 - ST_DD_W, sy(r2) + (ST_ROW_H - ST_DD_H) * 0.5, ST_DD_W, ST_DD_H), qlabel, false, false);
                }
                row_text(r3, ST_ROW_H, ST_OCCL_ROW.0, ST_OCCL_ROW.1, 170.0, dim, false);
                if let Some(r) = find(SettingsHit::Toggle(ST_TOGGLE_OCCLUSION)) {
                    draw_toggle(r, s.interp_occlusion, true);
                } else {
                    let tr = (right - 16.0 - ST_TOG_HIT_W, sy(r3) + (ST_ROW_H - ST_TOG_HIT_H) * 0.5, ST_TOG_HIT_W, ST_TOG_HIT_H);
                    draw_toggle(tr, s.interp_occlusion, false);
                }
                y = g1 + 4.0 * ST_ROW_H;

                // 画质增强
                sec(y, "画质增强");
                let g2 = y + ST_SEC_H;
                group(g2, 3.0 * ST_ROW_H, &[ST_ROW_H; 3]);
                let c0 = g2;
                let c1 = g2 + ST_ROW_H;
                let c2 = g2 + 2.0 * ST_ROW_H;
                row_text(c0, ST_ROW_H, ST_FSR_ROW.0, ST_FSR_ROW.1, 150.0, false, false);
                if let Some(r) = find(SettingsHit::Toggle(ST_TOGGLE_FSR)) {
                    draw_toggle(r, s.fsr_easu, true);
                } else {
                    let tr = (right - 16.0 - ST_TOG_HIT_W, sy(c0) + (ST_ROW_H - ST_TOG_HIT_H) * 0.5, ST_TOG_HIT_W, ST_TOG_HIT_H);
                    draw_toggle(tr, s.fsr_easu, false);
                }
                row_text(c1, ST_ROW_H, ST_CAS_ROW.0, ST_CAS_ROW.1, 150.0, false, false);
                let cas_label = crate::prefs::cas_level_label(s.cas_level);
                if let Some(r) = find(SettingsHit::Dropdown(ST_DD_CAS)) {
                    draw_dd(r, cas_label, s.dropdown == ST_DD_CAS, true);
                } else {
                    draw_dd((right - 16.0 - ST_DD_W, sy(c1) + (ST_ROW_H - ST_DD_H) * 0.5, ST_DD_W, ST_DD_H), cas_label, false, false);
                }
                row_text(c2, ST_ROW_H, ST_DEBAND_ROW.0, ST_DEBAND_ROW.1, 150.0, false, false);
                let db_label = ["关", "低", "中"][(s.deband as usize).min(2)];
                if let Some(r) = find(SettingsHit::Dropdown(ST_DD_DEBAND)) {
                    draw_dd(r, db_label, s.dropdown == ST_DD_DEBAND, true);
                } else {
                    draw_dd((right - 16.0 - ST_DD_W, sy(c2) + (ST_ROW_H - ST_DD_H) * 0.5, ST_DD_W, ST_DD_H), db_label, false, false);
                }
                y = g2 + 3.0 * ST_ROW_H;

                // 声音：音量均衡（悬停整行弹 Tooltip 说明，见本函数 6.5 节）
                sec(y, "声音");
                let gv = y + ST_SEC_H;
                group(gv, ST_ROW_H, &[ST_ROW_H]);
                let vol_row_hot = find(SettingsHit::Row(ST_ROW_VOL_NORM))
                    .map(|r| hover(model.mouse, r))
                    .unwrap_or(false);
                if vol_row_hot {
                    self.fill_rr(
                        bx + 1.0,
                        sy(gv) + 1.0,
                        bw - 2.0,
                        ST_ROW_H - 2.0,
                        11.0,
                        &solid(&self.ctx, 1.0, 1.0, 1.0, 0.035),
                    );
                }
                row_text(gv, ST_ROW_H, ST_VOLNORM_ROW.0, ST_VOLNORM_ROW.1, 84.0, false, false);
                let vn_info_x = bx + 16.0 + est_text_w(ST_VOLNORM_ROW.0, 13.6) + 7.0;
                self.icon(
                    &self.icons.info,
                    vn_info_x,
                    sy(gv) + 12.0,
                    14.0,
                    if vol_row_hot { &t0 } else { &t2 },
                    1.3,
                );
                if let Some(r) = find(SettingsHit::Toggle(ST_TOGGLE_VOL_NORM)) {
                    draw_toggle(r, s.volume_normalize, true);
                } else {
                    let tr = (
                        right - 16.0 - ST_TOG_HIT_W,
                        sy(gv) + (ST_ROW_H - ST_TOG_HIT_H) * 0.5,
                        ST_TOG_HIT_W,
                        ST_TOG_HIT_H,
                    );
                    draw_toggle(tr, s.volume_normalize, false);
                }
                y = gv + ST_ROW_H;

                // 视频下载
                sec(y, "视频下载");
                let g3 = y + ST_SEC_H;
                group(g3, ST_ROW_H, &[ST_ROW_H]);
                row_text(g3, ST_ROW_H, ST_DOWNLOAD_ROW.0, ST_DOWNLOAD_ROW.1, 150.0, false, false);
                let dq_label = crate::prefs::DOWNLOAD_QUALITY_LABELS[(s.download_quality as usize).min(2)];
                if let Some(r) = find(SettingsHit::Dropdown(ST_DD_DOWNLOAD)) {
                    draw_dd(r, dq_label, s.dropdown == ST_DD_DOWNLOAD, true);
                } else {
                    draw_dd((right - 16.0 - ST_DD_W, sy(g3) + (ST_ROW_H - ST_DD_H) * 0.5, ST_DD_W, ST_DD_H), dq_label, false, false);
                }
                y = g3 + ST_ROW_H;

                // 状态显示
                sec(y, "状态显示");
                let g4 = y + ST_SEC_H;
                group(g4, ST_ROW_H, &[ST_ROW_H]);
                row_text(
                    g4,
                    ST_ROW_H,
                    "性能监测",
                    "在画面上方显示帧率、丢帧与插帧抖动数据（仍可用快捷键切换）",
                    84.0,
                    false,
                    false,
                );
                if let Some(r) = find(SettingsHit::Toggle(ST_TOGGLE_PERF)) {
                    draw_toggle(r, s.perf_hud, true);
                }
                y = g4 + ST_ROW_H;

                // 说明卡
                let hy = sy(y + 14.0);
                self.fill_rr(bx, hy, bw, 56.0, 10.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.025));
                self.text(
                    "插帧耗时样本缓存在本机（interp_flow_cache.json），更换显卡、驱动或客户端版本后会自动失效并重新测速；可在「存储与缓存」中手动清理。",
                    11.5,
                    400,
                    0,
                    0,
                    true,
                    bx + 12.0,
                    hy + 8.0,
                    bw - 24.0,
                    44.0,
                    &t2,
                );
            }
            2 => {
                // ---- 存储与缓存 ----
                let hy = sy(0.0);
                grad_rr(
                    bx,
                    hy,
                    bw,
                    216.0,
                    14.0,
                    &[
                        (0.0, 43.0 / 255.0, 45.0 / 255.0, 60.0 / 255.0, 1.0),
                        (0.55, 36.0 / 255.0, 38.0 / 255.0, 50.0 / 255.0, 1.0),
                        (1.0, 32.0 / 255.0, 34.0 / 255.0, 45.0 / 255.0, 1.0),
                    ],
                    (bx, hy),
                    (bx + bw, hy + 216.0),
                );
                stroke_rr(bx + 0.5, hy + 0.5, bw - 1.0, 215.0, 14.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.07), 1.0);
                self.text("可清理缓存", 12.5, 500, 0, 0, false, bx + 20.0, hy + 16.0, 220.0, 18.0, &t1);
                let total_s = crate::cache::fmt_bytes(s.cache.total_clearable);
                self.text(&total_s, 34.0, 700, 0, 0, false, bx + 20.0, hy + 34.0, bw - 210.0, 46.0, &t0);
                let sub = format!("共 7 项 · 上次清理：{}", s.last_clean_text);
                self.text(&sub, 11.8, 400, 0, 0, false, bx + 20.0, hy + 84.0, bw - 210.0, 17.0, &t2);
                let clear_r = find(SettingsHit::Button(ST_BTN_CLEAR_ALL))
                    .unwrap_or((right - 20.0 - 116.0, hy + 18.0, 116.0, 42.0));
                {
                    let enabled = s.cache.total_clearable > 0;
                    let hot = enabled && hover(model.mouse, clear_r);
                    let (cr, cg, cb, ca) = if enabled {
                        if hot { (1.0, 65.0 / 255.0, 102.0 / 255.0, 1.0) } else { (0.9961, 0.1725, 0.3333, 1.0) }
                    } else {
                        (0.9961, 0.1725, 0.3333, 0.32)
                    };
                    self.fill_rr(clear_r.0, clear_r.1, clear_r.2, clear_r.3, 21.0, &solid(&self.ctx, cr, cg, cb, ca));
                    let tc = solid(&self.ctx, 1.0, 1.0, 1.0, if enabled { 1.0 } else { 0.55 });
                    self.icon_fill(&self.icons.sparkle, clear_r.0 + 16.0, clear_r.1 + 13.0, 16.0, &tc);
                    self.text("清理缓存", 13.5, 600, 1, 1, false, clear_r.0 + 14.0, clear_r.1, clear_r.2 - 20.0, clear_r.3, &tc);
                }
                // 比例条
                let bar_x = bx + 20.0;
                let bar_y = hy + 118.0;
                let bar_w = bw - 40.0;
                self.fill_rr(bar_x, bar_y, bar_w, 8.0, 4.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.07));
                let img_b = s.cache.rows.get(0).map(|r| r.clearable_bytes).unwrap_or(0);
                let wv_b = s.cache.rows.get(1).map(|r| r.clearable_bytes).unwrap_or(0);
                let other_b: u64 = s.cache.rows.iter().skip(2).map(|r| r.clearable_bytes).sum();
                let tot = s.cache.total_clearable.max(1);
                let mut cx = bar_x;
                for (bytes, col) in [(img_b, &red), (wv_b, &cyan), (other_b, &purple)] {
                    if bytes == 0 {
                        continue;
                    }
                    let sw = (bar_w * bytes as f32 / tot as f32).max(0.0);
                    self.fill_rr(cx, bar_y, sw.min(bar_x + bar_w - cx), 8.0, 4.0, col);
                    cx += sw;
                }
                // 图例
                let mut lx = bar_x;
                let ly = hy + 136.0;
                for (label, bytes, col) in [
                    ("图片缓存", img_b, &red),
                    ("网页缓存", wv_b, &cyan),
                    ("其他", other_b, &purple),
                ] {
                    let txt = format!("{} {}", label, crate::cache::fmt_bytes(bytes));
                    self.fill_circle(lx + 3.0, ly + 8.5, 3.0, col);
                    self.text(&txt, 11.5, 400, 0, 1, false, lx + 11.0, ly, 180.0, 17.0, &t2);
                    lx += 11.0 + est_text_w(&txt, 11.5) + 18.0;
                }
                // hero 底部路径行
                let fy = hy + 172.0;
                self.fill_r(bx + 20.0, fy - 10.0, bw - 40.0, 1.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
                let link_r = find(SettingsHit::Button(ST_BTN_OPEN_CACHE_DIR))
                    .unwrap_or((right - 20.0 - 84.0, fy + 3.0, 84.0, 24.0));
                let path_w = (link_r.0 - 10.0 - (bx + 20.0) - 8.0).max(60.0);
                self.fill_rr(bx + 20.0, fy + 2.0, path_w, 26.0, 6.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.22));
                self.text(&s.cache.cache_dir, 11.0, 400, 0, 1, false, bx + 28.0, fy + 2.0, path_w - 16.0, 26.0, &t2);
                let link_hot = hover(model.mouse, link_r);
                self.text(
                    "打开缓存目录",
                    12.0,
                    500,
                    1,
                    1,
                    false,
                    link_r.0,
                    link_r.1,
                    link_r.2,
                    link_r.3,
                    if link_hot { &white } else { &link_col },
                );

                // 可清理缓存 7 项（统一行高 58 / 统一清理按钮 80×28 右对齐）
                let mut y = 216.0f32;
                sec(y, "可清理缓存 · 7 项（一键清理不包含登录数据、使用记录与下载文件）");
                let g1 = y + ST_SEC_H;
                group(g1, 7.0 * ST_ROW_H, &[ST_ROW_H; 7]);
                for i in 0..7usize {
                    let ly = g1 + i as f32 * ST_ROW_H;
                    let row = match s.cache.rows.get(i) {
                        Some(r) => r,
                        None => continue,
                    };
                    row_text(ly, ST_ROW_H, row.name, &row.desc, 186.0, false, false);
                    let pr = find(SettingsHit::Button(ST_BTN_CLEAR_ITEM_BASE + i as u8))
                        .unwrap_or((right - 16.0 - ST_ACTION_W, sy(ly) + (ST_ROW_H - ST_ACTION_H) * 0.5, ST_ACTION_W, ST_ACTION_H));
                    draw_pill(pr, "清理", row.clearable_bytes > 0);
                    let size_s = crate::cache::fmt_bytes(row.bytes);
                    self.text(
                        &size_s,
                        12.5,
                        500,
                        2,
                        1,
                        false,
                        right - 16.0 - ST_ACTION_W - 8.0 - 84.0,
                        sy(ly),
                        84.0,
                        ST_ROW_H,
                        if row.bytes == 0 { &weak } else { &t1 },
                    );
                }
                y = g1 + 7.0 * ST_ROW_H;

                // 登录与账号数据（只读，不参与缓存清理）
                sec(y, "登录与账号数据");
                let g2 = y + ST_SEC_H;
                group(g2, ST_ROW_H, &[ST_ROW_H]);
                row_text(
                    g2,
                    ST_ROW_H,
                    "登录会话与网页数据",
                    "Cookies、Local Storage 与登录凭证 · 仅在「退出登录」时清除，不参与缓存清理",
                    240.0,
                    false,
                    false,
                );
                let login_sz = crate::cache::fmt_bytes(s.cache.session_bytes);
                self.text(&login_sz, 12.5, 500, 2, 1, false, right - 16.0 - 84.0, sy(g2), 84.0, ST_ROW_H, &t1);
                let tag_w = 106.0;
                let tag_r = (right - 16.0 - 84.0 - 8.0 - tag_w, sy(g2) + (ST_ROW_H - 22.0) * 0.5, tag_w, 22.0);
                self.fill_rr(tag_r.0, tag_r.1, tag_r.2, tag_r.3, 6.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.05));
                stroke_rr(tag_r.0 + 0.5, tag_r.1 + 0.5, tag_r.2 - 1.0, tag_r.3 - 1.0, 6.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.10), 1.0);
                self.text("随退出登录清除", 11.0, 500, 1, 1, false, tag_r.0, tag_r.1, tag_r.2, tag_r.3, &t2);
                y = g2 + ST_ROW_H;

                // 使用记录
                sec(y, "使用记录");
                let g3 = y + ST_SEC_H;
                group(g3, 2.0 * ST_ROW_H, &[ST_ROW_H; 2]);
                let hg = g3;
                let rg = g3 + ST_ROW_H;
                row_text(hg, ST_ROW_H, "搜索历史", "最近搜索词（search_history.json）· 最多 12 条", 170.0, false, false);
                let hc = format!("{} 条", s.cache.search_history_count);
                self.text(&hc, 12.5, 500, 2, 1, false, right - 16.0 - ST_ACTION_W - 8.0 - 64.0, sy(hg), 64.0, ST_ROW_H, if s.cache.search_history_count == 0 { &weak } else { &t1 });
                let hpr = find(SettingsHit::Button(ST_BTN_CLEAR_HISTORY)).unwrap_or((right - 16.0 - ST_ACTION_W, sy(hg) + (ST_ROW_H - ST_ACTION_H) * 0.5, ST_ACTION_W, ST_ACTION_H));
                draw_pill(hpr, "清空", s.cache.search_history_count > 0);
                row_text(rg, ST_ROW_H, "举报记录", "本机提交的举报记录（reports.jsonl）· 长期保留，不自动清理", 170.0, false, false);
                let rc = format!("{} 条", s.cache.reports_count);
                self.text(&rc, 12.5, 500, 2, 1, false, right - 16.0 - ST_ACTION_W - 8.0 - 64.0, sy(rg), 64.0, ST_ROW_H, if s.cache.reports_count == 0 { &weak } else { &t1 });
                let rpr = find(SettingsHit::Button(ST_BTN_CLEAR_REPORTS)).unwrap_or((right - 16.0 - ST_ACTION_W, sy(rg) + (ST_ROW_H - ST_ACTION_H) * 0.5, ST_ACTION_W, ST_ACTION_H));
                draw_pill(rpr, "清空", s.cache.reports_count > 0);
                y = g3 + 2.0 * ST_ROW_H;

                // 下载文件
                sec(y, "下载文件");
                let g4 = y + ST_SEC_H;
                group(g4, ST_ROW_H, &[ST_ROW_H]);
                let dl_sub = format!("下载目录：{} · 用户文件，不参与缓存清理", s.cache.downloads_dir);
                row_text(g4, ST_ROW_H, "下载的视频", &dl_sub, 250.0, false, false);
                let dl_r = find(SettingsHit::Button(ST_BTN_OPEN_DOWNLOADS)).unwrap_or((right - 16.0 - ST_ACTION_W, sy(g4) + (ST_ROW_H - ST_ACTION_H) * 0.5, ST_ACTION_W, ST_ACTION_H));
                draw_pill(dl_r, "打开文件夹", true);
                let dl_s = format!("{} 个 · {}", s.cache.downloads_count, crate::cache::fmt_bytes(s.cache.downloads_bytes));
                self.text(&dl_s, 12.5, 500, 2, 1, false, dl_r.0 - 8.0 - 110.0, sy(g4), 110.0, ST_ROW_H, if s.cache.downloads_count == 0 { &weak } else { &t1 });
                y = g4 + ST_ROW_H;

                // 自动清理
                sec(y, "自动清理");
                let g5 = y + ST_SEC_H;
                group(g5, 2.0 * ST_ROW_H, &[ST_ROW_H; 2]);
                row_text(
                    g5,
                    ST_ROW_H,
                    "启动时自动清理",
                    "清理过期条目；可清理缓存总和超过上限时按最久未用淘汰（清理至上限的 80%）",
                    84.0,
                    false,
                    false,
                );
                if let Some(r) = find(SettingsHit::Toggle(ST_TOGGLE_AUTOCLEAN)) {
                    draw_toggle(r, s.auto_clean, true);
                }
                let cap_y = g5 + ST_ROW_H;
                row_text(cap_y, ST_ROW_H, "可清理缓存上限", "超过此值后自动淘汰最旧缓存；默认 500 MB", 170.0, !s.auto_clean, false);
                let cap = ["200 MB", "500 MB", "1 GB"][(s.cap_choice as usize).min(2)];
                if let Some(r) = find(SettingsHit::Dropdown(ST_DD_CAP)) {
                    draw_dd(r, cap, s.dropdown == ST_DD_CAP, true);
                } else {
                    draw_dd((right - 16.0 - ST_DD_W, sy(cap_y) + (ST_ROW_H - ST_DD_H) * 0.5, ST_DD_W, ST_DD_H), cap, false, false);
                }
                let note = format!(
                    "缓存目录：{}　·　清理时正在被占用的文件会自动跳过，不影响正常观看；清理不会退出登录，也不会改动个人设置。",
                    s.cache.cache_dir
                );
                self.text(&note, 11.3, 400, 0, 0, true, bx + 2.0, sy(g5 + 2.0 * ST_ROW_H + 14.0), bw - 4.0, 44.0, &weak);
            }
            3 => {
                // ---- 快捷键 ----
                let seg_y = sy(0.0);
                self.fill_rr(bx, seg_y, 264.0, 40.0, 11.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.05));
                for c in 0..3usize {
                    if let Some(r) = find(SettingsHit::Button(ST_BTN_KEY_CAT_BASE + c as u8)) {
                        let active = s.keys_tab as usize == c;
                        if active {
                            self.fill_rr(r.0, r.1, r.2, r.3, 8.0, &red);
                        } else if hover(model.mouse, r) {
                            self.fill_rr(r.0, r.1, r.2, r.3, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
                        }
                        self.text(ST_KEY_CATS[c], 13.0, if active { 600 } else { 500 }, 1, 1, false, r.0, r.1, r.2, r.3, if active { &white } else { &t1 });
                    }
                }
                let gy0 = 54.0f32;
                let cat = (s.keys_tab as usize).min(2);
                let items = ST_KEYS[cat];
                let gap = 10.0f32;
                let col_w = (bw - gap) * 0.5;
                let rh = 48.0f32;
                let vgap = 8.0f32;
                for (idx, (label, key)) in items.iter().enumerate() {
                    let col = idx % 2;
                    let row = idx / 2;
                    let x = bx + col as f32 * (col_w + gap);
                    let y = sy(gy0 + row as f32 * (rh + vgap));
                    self.fill_rr(x, y, col_w, rh, 10.0, &card);
                    stroke_rr(x + 0.5, y + 0.5, col_w - 1.0, rh - 1.0, 10.0, &card_edge, 1.0);
                    // 右侧键帽（统一尺寸，从右向左排布；支持空格分隔的多键）
                    let toks: Vec<&str> = key.split(' ').collect();
                    let total_w = toks.len() as f32 * (ST_KEYCAP_W + 4.0) - 4.0;
                    let mut kx = x + col_w - 10.0 - total_w;
                    for t in &toks {
                        let kw = keycap(kx, y + (rh - ST_KEYCAP_H) * 0.5, t);
                        kx += kw + 4.0;
                    }
                    let lw = (col_w - 28.0 - total_w - 8.0).max(40.0);
                    self.text(label, 13.0, 500, 0, 1, false, x + 14.0, y, lw, rh, &t1);
                }
                let rows = (items.len() + 1) / 2;
                let fy = gy0 + rows as f32 * rh + rows.saturating_sub(1) as f32 * vgap + 16.0;
                // 底部主操作按钮：恢复默认（深灰）+ 保存修改（主题红），整体右下角右对齐
                let btn_y = sy(fy);
                let save_r = (right - 16.0 - 96.0, btn_y, 96.0, 36.0);
                let reset_r = (save_r.0 - 10.0 - 96.0, btn_y, 96.0, 36.0);
                let r = find(SettingsHit::Button(ST_BTN_KEYS_RESET)).unwrap_or(reset_r);
                let hot = hover(model.mouse, r);
                self.fill_rr(r.0, r.1, r.2, r.3, 18.0, &solid(&self.ctx, 1.0, 1.0, 1.0, if hot { 0.14 } else { 0.08 }));
                self.text("恢复默认", 13.0, 500, 1, 1, false, r.0, r.1, r.2, r.3, &t0);
                // 「保存修改」主题红实心（当前版本未实现自定义改键，无热区，改键逻辑不变）
                self.fill_rr(save_r.0, save_r.1, save_r.2, save_r.3, 18.0, &solid(&self.ctx, 0.9961, 0.1725, 0.3333, 1.0));
                self.text("保存修改", 13.0, 600, 1, 1, false, save_r.0, save_r.1, save_r.2, save_r.3, &white);
                let _ = fy;
            }
            4 => {
                // ---- 关于 Rustreel ----
                // 只保留：rustreel 字标、版本号、免责声明、版本信息卡片
                // （去掉运行环境 / 配置与缓存目录 / 键盘快捷键入口三项）
                let cxm = bx + bw * 0.5;
                // 艺术字置顶（透明底白字定版，等比显示：不拉伸变形、不加描边阴影、不改字距）
                let wm_w = 300.0f32;
                let wm_h = wm_w / WORDMARK_ASPECT;
                self.draw_wordmark(cxm, sy(16.0 + wm_h * 0.5), wm_w, 1.0);
                let ver_line = format!("版本 {}", s.version);
                self.text(&ver_line, 12.5, 400, 1, 0, false, bx, sy(16.0 + wm_h + 12.0), bw, 18.0, &t2);
                self.text(
                    "Rustreel 是个人开源学习项目，与抖音及字节跳动旗下任何其他产品没有任何官方关联、授权或背书",
                    11.5,
                    400,
                    1,
                    0,
                    false,
                    bx,
                    sy(16.0 + wm_h + 34.0),
                    bw,
                    18.0,
                    &solid(&self.ctx, 1.0, 1.0, 1.0, 0.34),
                );

                let g0 = 16.0 + wm_h + 56.0 + 24.0;
                group(g0, ST_ROW_H, &[ST_ROW_H]);
                // 仅保留「版本信息」一行
                row_text(g0, ST_ROW_H, "版本信息", &format!("当前构建 {}（2026-12-21 设计基线）", s.version), 170.0, false, false);
                let cp = find(SettingsHit::Button(ST_BTN_COPY_VERSION)).unwrap_or((right - 16.0 - ST_ACTION_W, sy(g0) + (ST_ROW_H - ST_ACTION_H) * 0.5, ST_ACTION_W, ST_ACTION_H));
                draw_pill(cp, "复制", true);
                self.text(s.version, 12.5, 500, 2, 1, false, cp.0 - 8.0 - 64.0, sy(g0), 64.0, ST_ROW_H, &t1);

                // 「问题反馈」卡片：诊断日志（不与「更新」放在一起；点击后在桌面生成日志并复制）
                const DIAG_H: f32 = 72.0;
                let g1 = g0 + ST_ROW_H + 12.0;
                group(g1, DIAG_H, &[DIAG_H]);
                row_text(
                    g1,
                    DIAG_H,
                    "问题反馈",
                    "遇到闪退、黑屏、卡顿或更新失败等问题时，点击右侧「诊断日志」：会在桌面生成一份已自动脱敏的诊断文本并复制到剪贴板，可直接粘贴到 GitHub Issue 反馈。",
                    104.0,
                    false,
                    true,
                );
                let dp = find(SettingsHit::Button(ST_BTN_DIAGNOSTIC)).unwrap_or((
                    right - 16.0 - ST_ACTION_W,
                    sy(g1) + (DIAG_H - ST_ACTION_H) * 0.5,
                    ST_ACTION_W,
                    ST_ACTION_H,
                ));
                draw_pill(dp, "诊断日志", true);
            }
            _ => {
                // ---- 更新 ----
                // 每项独立圆角卡片：左侧图标 + 标题/说明，右侧按钮 / 开关 / 下拉。
                let u = &s.update;
                let upd_card = |y: f32,
                                h: f32,
                                icon: &d2d::ID2D1PathGeometry,
                                title: &str,
                                desc: &str,
                                desc_h: f32,
                                reserve: f32| {
                    self.fill_rr(bx, y, bw, h, 12.0, &card);
                    stroke_rr(bx + 0.5, y + 0.5, bw - 1.0, h - 1.0, 12.0, &card_edge, 1.0);
                    let ic = 22.0f32;
                    self.icon(icon, bx + 18.0, y + (h - ic) * 0.5, ic, &t1, 1.55);
                    let tx = bx + 56.0;
                    let tw = (bw - 56.0 - reserve - 12.0).max(120.0);
                    self.text(title, 14.5, 600, 0, 0, false, tx, y + 11.0, tw, 21.0, &t0);
                    self.text(desc, 11.8, 400, 0, 0, true, tx, y + 33.0, tw, desc_h, &t2);
                };

                // 1) 状态卡
                let sy0 = sy(0.0);
                let status_h = UPDATE_CARD_STATUS_H;
                self.fill_rr(bx, sy0, bw, status_h, 12.0, &card);
                stroke_rr(bx + 0.5, sy0 + 0.5, bw - 1.0, status_h - 1.0, 12.0, &card_edge, 1.0);
                self.icon(&self.icons.download, bx + 18.0, sy0 + 20.0, 22.0, &t1, 1.55);
                let tx = bx + 56.0;
                let tw = (bw - 56.0 - 96.0 - 16.0 - 12.0).max(180.0);
                let title = match u.status {
                    1 => String::from("正在检查更新…"),
                    2 => String::from("已是最新版本"),
                    3 => format!("发现新版本 {}", u.new_version),
                    4 => format!("正在下载新版本 {}", u.new_version),
                    5 => format!("新版本 {} 已就绪", u.new_version),
                    6 => String::from("检查更新失败"),
                    _ => String::from("检查更新"),
                };
                let cur_line = format!(
                    "当前版本 {} · {}",
                    s.version,
                    crate::updater::CHANNEL_LABELS[(u.channel as usize).min(1)]
                );
                let last_time = crate::updater::fmt_local_mmdd_hhmm(u.last_check_ts);
                let last_line = if last_time.is_empty() {
                    String::from("尚未检查更新。")
                } else {
                    format!("上次检查：{}，来自 {}。", last_time, u.source_text)
                };
                let detail = match u.status {
                    0 => String::from("点击右侧按钮检查新版本。"),
                    1 => String::from("正在连接 GitHub 获取最新发布信息…"),
                    3 => {
                        if !u.error_text.is_empty() {
                            format!("下载未完成：{}", u.error_text.chars().take(40).collect::<String>())
                        } else {
                            String::from("新版本将在后台下载，安装前需手动确认。")
                        }
                    }
                    4 => {
                        if u.speed_text.is_empty() {
                            format!("正在下载… {}%", u.progress)
                        } else {
                            format!("{} · {}%", u.speed_text, u.progress)
                        }
                    }
                    5 => String::from("下载完成并通过 SHA-256 校验，点击右侧按钮安装。"),
                    6 => {
                        let e: String = u.error_text.chars().take(40).collect();
                        if e.is_empty() {
                            String::from("请检查网络后重试。")
                        } else {
                            e
                        }
                    }
                    _ => String::new(),
                };
                self.text(&title, 16.0, 600, 0, 0, false, tx, sy0 + 12.0, tw, 22.0, &t0);
                self.text(&cur_line, 12.0, 400, 0, 0, false, tx, sy0 + 36.0, tw, 16.0, &t1);
                self.text(&last_line, 11.5, 400, 0, 0, false, tx, sy0 + 54.0, tw, 16.0, &t2);
                let dcol = if u.status == 6 { &red } else { &t2 };
                self.text(&detail, 11.5, 400, 0, 0, false, tx, sy0 + 72.0, tw, 16.0, dcol);
                if u.status == 4 || u.status == 5 {
                    let bar_y = sy0 + status_h - 12.0;
                    let bar_w = (bw - 56.0 - 16.0).max(40.0);
                    self.fill_rr(tx, bar_y, bar_w, 4.0, 2.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.08));
                    let pct = if u.status == 5 { 1.0 } else { (u.progress.min(100) as f32) / 100.0 };
                    if pct > 0.0 {
                        self.fill_rr(tx, bar_y, (bar_w * pct).max(4.0), 4.0, 2.0, &red);
                    }
                }
                if let Some(r) = find(SettingsHit::Button(ST_BTN_UPDATE_CHECK)) {
                    let enabled = matches!(u.status, 0 | 2 | 3 | 5 | 6);
                    let label = match u.status {
                        1 => "检查中…",
                        3 => "下载更新",
                        4 => "下载中…",
                        5 => "安装更新",
                        _ => "检查更新",
                    };
                    if u.status == 5 {
                        draw_primary(r, label, true);
                    } else {
                        draw_pill(r, label, enabled);
                    }
                }

                // 2) 自动检查更新
                let mut y = UPDATE_CARD_STATUS_H + UPDATE_CARD_GAP;
                upd_card(sy(y), UPDATE_CARD_ONE_LINE_H, &self.icons.clock, "自动检查更新", "每天检查一次，新版本在后台下载，安装前需手动确认。", 18.0, ST_TOG_HIT_W + 18.0);
                if let Some(r) = find(SettingsHit::Toggle(ST_TOGGLE_AUTOCHECK)) {
                    draw_toggle(r, u.auto_check, true);
                }
                y += UPDATE_CARD_ONE_LINE_H + UPDATE_CARD_GAP;

                // 3) 有新版本时发送通知
                upd_card(sy(y), UPDATE_CARD_TWO_LINE_H, &self.icons.bell, "有新版本时发送通知", "窗口隐藏在托盘或未处于前台时，通过 Windows 通知提示新版本，单击通知可查看更新内容。关闭后仅在窗口中提示。", 38.0, ST_TOG_HIT_W + 18.0);
                if let Some(r) = find(SettingsHit::Toggle(ST_TOGGLE_UPDATE_NOTIFY)) {
                    draw_toggle(r, u.notify, true);
                }
                y += UPDATE_CARD_TWO_LINE_H + UPDATE_CARD_GAP;

                // 4) 更新后显示更新内容
                upd_card(sy(y), UPDATE_CARD_ONE_LINE_H, &self.icons.doc, "更新后显示更新内容", "关闭后仅在右下角提示已更新。", 18.0, ST_TOG_HIT_W + 10.0 + 96.0 + 18.0);
                if let Some(r) = find(SettingsHit::Toggle(ST_TOGGLE_WHATS_NEW)) {
                    draw_toggle(r, u.show_whats_new, true);
                }
                if let Some(r) = find(SettingsHit::Button(ST_BTN_WHATS_NEW)) {
                    draw_pill(r, "查看本版更新", true);
                }
                y += UPDATE_CARD_ONE_LINE_H + UPDATE_CARD_GAP;

                // 5) 更新通道
                upd_card(sy(y), UPDATE_CARD_TWO_LINE_H, &self.icons.sparkle, "更新通道", "测试版提前提供新功能，稳定性可能不及稳定版。由测试版切换到稳定版后，需等到稳定版的版本号高于当前版本时才会更新。", 38.0, 116.0 + 20.0);
                if let Some(r) = find(SettingsHit::Dropdown(ST_DD_CHANNEL)) {
                    let ch = crate::updater::CHANNEL_LABELS[(u.channel as usize).min(1)];
                    draw_dd(r, ch, s.dropdown == ST_DD_CHANNEL, true);
                }
                y += UPDATE_CARD_TWO_LINE_H + UPDATE_CARD_GAP;

                // 6) 下载线路
                upd_card(sy(y), UPDATE_CARD_TWO_LINE_H, &self.icons.globe, "下载线路", "加速代理由第三方提供，可获知本机的 IP 地址及所下载的文件；安装包须通过 SHA-256 与版本号校验。", 38.0, 250.0 + 20.0);
                if let Some(r) = find(SettingsHit::Dropdown(ST_DD_ROUTE)) {
                    let rt = crate::updater::ROUTE_LABELS[(u.route as usize).min(3)];
                    draw_dd(r, rt, s.dropdown == ST_DD_ROUTE, true);
                }
                y += UPDATE_CARD_TWO_LINE_H + UPDATE_CARD_GAP;

                // 7) 加速代理
                upd_card(sy(y), UPDATE_CARD_ONE_LINE_H, &self.icons.swap, "加速代理", "GitHub 和官方镜像均连接失败时，依次尝试此代理和其他内置代理。", 18.0, 150.0 + 20.0);
                if let Some(r) = find(SettingsHit::Dropdown(ST_DD_PROXY)) {
                    let px = crate::updater::ACCEL_PROXY_LABELS[(u.proxy as usize).min(1)];
                    draw_dd(r, px, s.dropdown == ST_DD_PROXY, true);
                }
            }
        }
        let _ = self.ctx.PopAxisAlignedClip();

        // 6) 滚动条
        if lay.max_scroll > 0.5 {
            let track_x = mx + mw - 12.0;
            let thumb_h = (bh * bh / (bh + lay.max_scroll)).clamp(36.0, bh);
            let t = (scroll / lay.max_scroll).clamp(0.0, 1.0);
            let ty = by + (bh - thumb_h) * t;
            self.fill_rr(track_x, ty, 6.0, thumb_h, 3.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.14));
        }

        // 6.5) 音量均衡 Tooltip：悬停整行（含 i 图标与开关）时在行下方弹出说明气泡
        if tab == 1 && s.dropdown == 0 && s.confirm.is_none() && !s.update.notes_open {
            if let (Some((mpx, mpy)), Some(row)) = (model.mouse, find(SettingsHit::Row(ST_ROW_VOL_NORM))) {
                let in_row = mpx >= row.0 && mpx <= row.0 + row.2 && mpy >= row.1 && mpy <= row.1 + row.3;
                let in_body = mpx >= bx && mpx <= right && mpy >= by && mpy <= by + bh;
                if in_row && in_body {
                    let tip_w = 360.0f32.min(mw - 24.0);
                    let pad = 14.0f32;
                    let body_w = tip_w - pad * 2.0;
                    // 用 DWrite 实际折行后的高度排版，避免估算少算标点避头尾导致行距被压缩
                    let body_h = {
                        let mut measured = 0.0f32;
                        if let Some(l) = self.cached_layout(ST_VOLNORM_TIP_BODY, 11.5, 400, 0, 0, true, body_w, 1000.0) {
                            let mut m = dw::DWRITE_TEXT_METRICS::default();
                            if l.GetMetrics(&mut m).is_ok() && m.height > 1.0 {
                                measured = m.height;
                            }
                        }
                        if measured > 0.0 {
                            measured + 2.0
                        } else {
                            (wrap_lines(ST_VOLNORM_TIP_BODY, 11.5, body_w).max(1) + 1) as f32 * 17.5 + 2.0
                        }
                    };
                    let tip_h = pad + 21.0 + body_h + pad - 4.0;
                    let tx = (mpx - 56.0).clamp(mx + 12.0, mx + mw - tip_w - 12.0);
                    let below = row.1 + row.3 + 8.0;
                    let ty = if below + tip_h <= my + mh - 12.0 {
                        below
                    } else {
                        (row.1 - 8.0 - tip_h).max(my + 12.0)
                    };
                    // 阴影 + 底板 + 描边（保持与浮层菜单一致的深色玻璃质感）
                    self.fill_rr(tx, ty + 5.0, tip_w, tip_h, 10.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.42));
                    self.fill_rr(tx, ty, tip_w, tip_h, 10.0, &solid(&self.ctx, 30.0 / 255.0, 32.0 / 255.0, 44.0 / 255.0, 0.985));
                    stroke_rr(
                        tx + 0.5,
                        ty + 0.5,
                        tip_w - 1.0,
                        tip_h - 1.0,
                        10.0,
                        &solid(&self.ctx, 1.0, 1.0, 1.0, 0.14),
                        1.0,
                    );
                    // 左侧红色小竖条 + 标题
                    self.fill_rr(tx + pad, ty + pad + 2.0, 3.0, 14.0, 1.5, &red);
                    self.text(
                        ST_VOLNORM_TIP_TITLE,
                        12.5,
                        600,
                        0,
                        1,
                        false,
                        tx + pad + 10.0,
                        ty + pad - 1.0,
                        body_w - 10.0,
                        19.0,
                        &t0,
                    );
                    self.text(
                        ST_VOLNORM_TIP_BODY,
                        11.5,
                        400,
                        0,
                        0,
                        true,
                        tx + pad,
                        ty + pad + 21.0,
                        body_w,
                        body_h,
                        &t1,
                    );
                }
            }
        }

        // 7) 下拉菜单（浮在内容之上）
        if let Some((dd_id, mr)) = lay.dropdown_menu {
            let sh = solid(&self.ctx, 0.0, 0.0, 0.0, 0.38);
            self.fill_rr(mr.0, mr.1 + 4.0, mr.2, mr.3, 10.0, &sh);
            self.fill_rr(mr.0, mr.1, mr.2, mr.3, 10.0, &solid(&self.ctx, 44.0 / 255.0, 46.0 / 255.0, 59.0 / 255.0, 1.0));
            stroke_rr(mr.0 + 0.5, mr.1 + 0.5, mr.2 - 1.0, mr.3 - 1.0, 10.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.12), 1.0);
            let opts = settings_dd_options(s, dd_id);
            let sel = settings_dd_selected(s, dd_id);
            for (i, opt) in opts.iter().enumerate() {
                let or = (mr.0 + 5.0, mr.1 + 5.0 + i as f32 * 34.0, mr.2 - 10.0, 34.0);
                if hover(model.mouse, or) {
                    self.fill_rr(or.0, or.1, or.2, or.3, 7.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.08));
                }
                self.text(opt, 12.8, if i == sel { 600 } else { 400 }, 0, 1, false, or.0 + 10.0, or.1, or.2 - 34.0, or.3, if i == sel { &t0 } else { &t1 });
                if i == sel {
                    self.icon(&self.icons.check, or.0 + or.2 - 24.0, or.1 + (or.3 - 14.0) * 0.5, 14.0, &red, 2.0);
                }
            }
        }

        // 8) 确认弹窗（最顶层）
        if let Some(cf) = s.confirm {
            self.fill_r(0.0, 0.0, cw, ch, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.52));
            let (dx, dy, dw, dh) = settings_confirm_rect(cw, ch);
            self.fill_rr(dx, dy + 8.0, dw, dh, 16.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.60));
            self.fill_rr(dx, dy, dw, dh, 16.0, &solid(&self.ctx, 37.0 / 255.0, 38.0 / 255.0, 51.0 / 255.0, 1.0));
            stroke_rr(dx + 0.5, dy + 0.5, dw - 1.0, dh - 1.0, 16.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.09), 1.0);
            self.text(cf.title, 16.5, 600, 0, 0, false, dx + 22.0, dy + 20.0, dw - 44.0, 24.0, &t0);
            self.text(cf.body, 13.0, 400, 0, 0, true, dx + 22.0, dy + 50.0, dw - 44.0, 84.0, &t1);
            let (okr, cr) = settings_confirm_buttons(cw, ch);
            let chot = hover(model.mouse, cr);
            self.fill_rr(cr.0, cr.1, cr.2, cr.3, 18.0, &solid(&self.ctx, 1.0, 1.0, 1.0, if chot { 0.14 } else { 0.08 }));
            self.text("取消", 13.0, 500, 1, 1, false, cr.0, cr.1, cr.2, cr.3, &t0);
            draw_primary(okr, cf.ok_label, true);
        }

        // 9) 更新内容面板（最顶层）：查看本版更新 / 更新后自动展示 / 单击更新通知
        if s.update.notes_open {
            self.fill_r(0.0, 0.0, cw, ch, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.55));
            let (nx, ny, nw, nh) = settings_update_notes_rect(cw, ch);
            self.fill_rr(nx, ny + 8.0, nw, nh, 16.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.60));
            self.fill_rr(nx, ny, nw, nh, 16.0, &solid(&self.ctx, 37.0 / 255.0, 38.0 / 255.0, 51.0 / 255.0, 1.0));
            stroke_rr(nx + 0.5, ny + 0.5, nw - 1.0, nh - 1.0, 16.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.09), 1.0);
            self.text(s.update.notes_title, 17.0, 600, 0, 1, false, nx + 24.0, ny + 16.0, nw - 84.0, 30.0, &t0);
            let close_r = (nx + nw - 48.0, ny + 15.0, 30.0, 30.0);
            if hover(model.mouse, close_r) {
                self.fill_circle(close_r.0 + 15.0, close_r.1 + 15.0, 15.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.09));
            }
            self.icon(&self.icons.close, close_r.0 + 7.0, close_r.1 + 7.0, 16.0, &t1, 1.6);
            self.fill_r(nx + 24.0, ny + 58.0, nw - 48.0, 1.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.07));
            let nclip = d2dc::D2D_RECT_F { left: nx + 4.0, top: ny + 66.0, right: nx + nw - 4.0, bottom: ny + nh - 12.0 };
            let _ = self.ctx.PushAxisAlignedClip(&nclip, d2d::D2D1_ANTIALIAS_MODE_ALIASED);
            if s.update.notes_loading {
                self.text("正在加载更新内容…", 13.0, 400, 0, 0, false, nx + 26.0, ny + 78.0, nw - 52.0, 24.0, &t1);
            } else {
                let body_raw = if s.update.notes_body.trim().is_empty() {
                    "暂无更新说明。"
                } else {
                    s.update.notes_body
                };
                let body_clean = crate::updater::plain_notes(body_raw);
                let body_y = ny + 76.0 - s.update.notes_scroll.max(0.0);
                self.text(&body_clean, 12.8, 400, 0, 0, true, nx + 26.0, body_y, nw - 52.0, (nh - 96.0 + s.update.notes_scroll.max(0.0)).max(60.0), &t1);
                // 内容超出时右侧显示细滚动条 + 底部提示
                let avail = (nh - 96.0).max(60.0);
                let total_h = settings_update_notes_text_h(&body_clean, nw - 52.0);
                if total_h > avail + 2.0 {
                    let track_x = nx + nw - 14.0;
                    let track_y = ny + 68.0;
                    let track_h = nh - 80.0;
                    self.fill_rr(track_x, track_y, 4.0, track_h, 2.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
                    let thumb_h = (track_h * avail / total_h).clamp(24.0, track_h);
                    let max_scroll = (total_h - avail).max(1.0);
                    let t = (s.update.notes_scroll / max_scroll).clamp(0.0, 1.0);
                    self.fill_rr(track_x, track_y + (track_h - thumb_h) * t, 4.0, thumb_h, 2.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.22));
                }
            }
            let _ = self.ctx.PopAxisAlignedClip();
        }
    }

    unsafe fn draw_perf_hud(&self, model: &UiModel, cw: f32, ch: f32) {
        let h = model.perf_hud;
        let (x, y, w, hh) = perf_hud_rect(
            cw,
            ch,
            model.fullscreen,
            model.immersive,
            model.comments_open,
            model.pick_active,
            h.pos,
        );
        let pad = 14.0f32;
        let row_h = PERF_HUD_ROW_H;
        let head_h = PERF_HUD_HEAD_H;
        let fps_h = PERF_HUD_FPS_H;
        let spark_h = PERF_HUD_SPARK_H;
        let bg = solid(&self.ctx, 0.0, 0.0, 0.0, 0.60);
        self.fill_rr(x, y, w, hh, 10.0, &bg);
        let edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.08);
        let rr = d2d::D2D1_ROUNDED_RECT {
            rect: d2dc::D2D_RECT_F { left: x + 0.5, top: y + 0.5, right: x + w - 0.5, bottom: y + hh - 0.5 },
            radiusX: 10.0,
            radiusY: 10.0,
        };
        let _ = self.ctx.DrawRoundedRectangle(&rr, &edge, 1.0, None);
        let green = solid(&self.ctx, 0.32, 0.88, 0.55, 1.0);
        let amber = solid(&self.ctx, 1.0, 0.78, 0.25, 1.0);
        let red = solid(&self.ctx, 1.0, 0.38, 0.38, 1.0);
        // header: title + state + close × (drag anywhere else on the HUD)
        self.text("性能监测", 12.5, 600, 0, 1, false, x + pad, y + 4.0, 90.0, 22.0, &self.pal.sub);
        let state_txt = if h.paused { "已暂停" } else { "实时" };
        self.text(state_txt, 11.5, 500, 2, 1, false, x + w - 36.0 - 64.0, y + 4.0, 64.0, 22.0, &self.pal.weak);
        let close_r = perf_hud_close_rect((x, y, w, hh));
        let close_hot = hover(model.mouse, close_r);
        if close_hot {
            self.fill_rr(close_r.0, close_r.1, close_r.2, close_r.3, 6.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.14));
        }
        let cx = close_r.0 + close_r.2 * 0.5;
        let cy = close_r.1 + close_r.3 * 0.5;
        let xcol: &d2d::ID2D1SolidColorBrush = if close_hot { &self.pal.text } else { &self.pal.weak };
        let xr = 4.2f32;
        let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
        let _ = self.ctx.DrawLine(
            d2dc::D2D_POINT_2F { x: cx - xr, y: cy - xr },
            d2dc::D2D_POINT_2F { x: cx + xr, y: cy + xr },
            xcol,
            1.4,
            &st,
        );
        let _ = self.ctx.DrawLine(
            d2dc::D2D_POINT_2F { x: cx + xr, y: cy - xr },
            d2dc::D2D_POINT_2F { x: cx - xr, y: cy + xr },
            xcol,
            1.4,
            &st,
        );
        // big fps number, colour reflects how close it is to the stream cadence
        let target = if h.target_fps > 1.0 { h.target_fps } else { 30.0 };
        // thresholds follow the stream cadence: a 24/25 fps stream legitimately has 40-42 ms gaps
        let period = 1000.0 / target;
        let amber_ms = (period * 1.55).max(55.0);
        let red_ms = (period * 2.4).max(95.0);
        let ratio = h.fps / target;
        let fps_col: &d2d::ID2D1SolidColorBrush = if h.fps <= 0.05 {
            &self.pal.weak
        } else if ratio >= 0.85 {
            &green
        } else if ratio >= 0.5 {
            &amber
        } else {
            &red
        };
        let fps_s = format!("{:.1}", h.fps);
        self.text_live(&fps_s, 28.0, 700, 0, 1, x + pad - 1.0, y + head_h - 2.0, 110.0, 34.0, fps_col);
        self.text("FPS", 12.0, 600, 0, 1, false, x + pad + 72.0, y + head_h + 8.0, 40.0, 20.0, &self.pal.sub);
        let src_s = format!("码流 {:.1} fps", h.target_fps);
        self.text_live(&src_s, 12.0, 400, 2, 1, x + w - pad - 150.0, y + head_h + 8.0, 150.0, 20.0, &self.pal.sub);
        // sparkline of the most recent video frame intervals
        let sy0 = y + head_h + fps_h;
        let bars_n = 90usize;
        let gap = 1.0f32;
        let bw = ((w - pad * 2.0) - gap * (bars_n as f32 - 1.0)) / bars_n as f32;
        let max_ms = (period * 2.2).max(70.0);
        let base = sy0 + spark_h - 4.0;
        let hairl = solid(&self.ctx, 1.0, 1.0, 1.0, 0.10);
        self.fill_r(x + pad, base, w - pad * 2.0, 1.0, &hairl);
        let off = bars_n.saturating_sub(h.intervals.len());
        for (i, &ms) in h.intervals.iter().enumerate() {
            let bh = ((ms / max_ms).clamp(0.0, 1.0) * (spark_h - 6.0)).max(1.5);
            let bx = x + pad + (off + i) as f32 * (bw + gap);
            let col: &d2d::ID2D1SolidColorBrush = if ms > red_ms {
                &red
            } else if ms > amber_ms {
                &amber
            } else {
                &green
            };
            self.fill_r(bx, base - bh, bw.max(1.0), bh, col);
        }
        let rows: [(&str, String, u8); 15] = [
            // v1.0.91：窗口所在屏实测刷新率（不是主屏、也不是估计值）
            // v1.0.94：同时显示档位基准（合成时钟）——副屏上两者不同（144 屏 / 180 基准）
            // 行宽有限（320px 小窗），用短标签并去掉 \\.\ 前缀，避免被截断
            (
                "显示器",
                if h.display_hz > 0.0 {
                    let mut parts: Vec<String> = Vec::with_capacity(4);
                    if !h.display_dev.is_empty() {
                        parts.push(
                            h.display_dev
                                .rsplit('\\')
                                .next()
                                .unwrap_or(&h.display_dev)
                                .to_string(),
                        );
                    }
                    parts.push(format!("{:.0}Hz", h.display_hz));
                    if h.pacing_base_hz > 0.0 && (h.pacing_base_hz - h.display_hz).abs() >= 0.5 {
                        parts.push(format!("基准{:.0}", h.pacing_base_hz));
                    }
                    if h.clock_hz > 0.0 {
                        parts.push(format!("合成{:.0}", h.clock_hz));
                    }
                    parts.join(" ")
                } else {
                    "未知".to_string()
                },
                0,
            ),
            ("解码", format!("{:.1} fps   心跳 {:.1}/s", h.dec_fps, h.hb_fps), 0),
            ("队列", format!("vq {} / 12", h.vq), 0),
            (
                "帧间隔",
                format!("p50 {:.0}  p95 {:.0}  max {:.0} ms", h.gap_p50, h.gap_p95, h.gap_max),
                // 颜色按 p95 判定（偶发单个 max 尖峰只影响趋势图单根柱，不把整行长期标红）；
                // 真正持续卡顿时 p95 会越过阈值。max 仍显示在数值里供定位。
                if h.gap_p95 > red_ms { 3 } else if h.gap_p95 > amber_ms { 2 } else { 0 },
            ),
            (
                "上屏耗时",
                format!("{:.1} ms   峰值 {:.1} ms", h.present_ms, h.present_max_ms),
                if h.present_max_ms > 25.0 { 2 } else { 0 },
            ),
            (
                "解码耗时",
                format!("{:.2} ms   峰值 {:.2} ms", h.decode_ms, h.decode_max_ms),
                if h.decode_max_ms > 25.0 { 2 } else { 0 },
            ),
            (
                "音画偏差",
                format!("{:+.1} ms", h.av_ms),
                if h.av_ms.abs() > 80.0 { 2 } else { 0 },
            ),
            (
                "丢帧",
                format!("late {}  skip {}  错误 {}", h.dropped_late, h.dropped_skip, h.errs),
                if h.dropped_late + h.dropped_skip + h.errs > 0 { 2 } else { 0 },
            ),
            ("音频", format!("欠载 {}", h.underruns), if h.underruns > 0 { 2 } else { 0 }),
            (
                "插帧",
                if h.interp_on {
                    format!(
                        "{}  目标 {:.0} fps  已生成 {}  光流 {:.1} ms",
                        h.interp_quality, h.interp_target_hz, h.interp_gen, h.interp_flow_ms
                    )
                } else {
                    "关闭".to_string()
                },
                if h.interp_on && h.interp_flow_ms > 12.0 { 2 } else { 0 },
            ),
            (
                "画面抖动",
                if h.interp_on {
                    format!("E_static {:.2}   重影 {:.1}%", h.interp_e_static, h.interp_ghost_pct)
                } else {
                    "-".to_string()
                },
                if h.interp_on && h.interp_e_static > 5.0 { 3 } else if h.interp_on && h.interp_e_static > 2.0 { 2 } else { 0 },
            ),
            ("流信息", format!("{}  {:.2}x", h.res, h.speed), 0),
            ("播放位置", format!("{} / {}", fmt_time_pad(h.pos_s), fmt_time_pad(h.dur_s)), 0),
            (
                "分项 p50",
                format!(
                    "等待 {:.1}  光流 {:.1}  合成 {:.1}  送显 {:.1} ms",
                    h.stage_wait_p50, h.stage_flow_p50, h.stage_synth_p50, h.stage_present_p50
                ),
                0,
            ),
            (
                "分项 p95",
                format!(
                    "等待 {:.1}  光流 {:.1}  合成 {:.1}  送显 {:.1} ms",
                    h.stage_wait_p95, h.stage_flow_p95, h.stage_synth_p95, h.stage_present_p95
                ),
                0,
            ),
        ];
        let mut ry = sy0 + spark_h;
        for (label, value, kind) in rows.iter() {
            let bb: &d2d::ID2D1SolidColorBrush = match kind {
                1 => &green,
                2 => &amber,
                3 => &red,
                _ => &self.pal.text,
            };
            self.text(label, 12.0, 400, 0, 1, false, x + pad, ry, 64.0, row_h, &self.pal.weak);
            self.text_live(value, 12.0, 500, 0, 1, x + pad + 64.0, ry, w - pad * 2.0 - 64.0, row_h, bb);
            ry += row_h;
        }
    }

    /// Custom frameless caption buttons matching the official Windows 11 title bar glyphs.
    unsafe fn draw_window_buttons(&self, model: &UiModel, cw: f32) {
        for i in 0..WIN_BTN_COUNT {
            let r = win_btn_rect(cw, i);
            let hot = hover(model.mouse, r);
            let close = i == 2;
            if hot {
                if close {
                    let bg = solid(&self.ctx, 0.9098, 0.0667, 0.1373, 1.0);
                    self.fill_rr(r.0, r.1, r.2, r.3, 6.0, &bg);
                } else {
                    self.fill_rr(r.0, r.1, r.2, r.3, 6.0, &self.pal.hover);
                }
            }
            let col = if hot { &self.pal.text } else { &self.pal.sub };
            let cx = r.0 + r.2 * 0.5;
            let cy = r.1 + r.3 * 0.5;
            let line = |x0: f32, y0: f32, x1: f32, y1: f32| {
                let _ = self.ctx.DrawLine(
                    d2dc::D2D_POINT_2F { x: x0, y: y0 },
                    d2dc::D2D_POINT_2F { x: x1, y: y1 },
                    col,
                    1.1,
                    None,
                );
            };
            match i {
                0 => line(cx - 5.0, cy + 0.5, cx + 5.0, cy + 0.5),
                1 => {
                    if model.window_maximized {
                        let r1 = d2dc::D2D_RECT_F { left: cx - 3.4, top: cy - 5.2, right: cx + 5.2, bottom: cy + 3.4 };
                        let r2 = d2dc::D2D_RECT_F { left: cx - 5.2, top: cy - 3.4, right: cx + 3.4, bottom: cy + 5.2 };
                        let _ = self.ctx.DrawRectangle(&r1, col, 1.05, None);
                        let _ = self.ctx.DrawRectangle(&r2, col, 1.05, None);
                    } else {
                        let rr = d2dc::D2D_RECT_F { left: cx - 5.0, top: cy - 5.0, right: cx + 5.0, bottom: cy + 5.0 };
                        let _ = self.ctx.DrawRectangle(&rr, col, 1.05, None);
                    }
                }
                _ => {
                    line(cx - 5.0, cy - 5.0, cx + 5.0, cy + 5.0);
                    line(cx + 5.0, cy - 5.0, cx - 5.0, cy + 5.0);
                }
            }
        }
    }

    /// Right-side drawer for 通知 / 消息.
    unsafe fn draw_side_panel(&self, model: &UiModel, cw: f32, ch: f32) {
        if model.fullscreen || model.side_panel == PANEL_NONE || model.live_room.open {
            return;
        }
        let notify = model.side_panel == PANEL_NOTIFY;
        let (px, py, pw, ph) = side_panel_rect(cw, ch);
        if !notify {
            self.draw_im_panel(model, cw, ch, px, py, pw, ph);
            return;
        }
        self.fill_r(px, py, pw, ph, &self.pal.panel);
        self.fill_r(px, py, 1.0, ph, &self.pal.hairline);
        let title = if notify { "通知" } else { "消息" };
        self.text(title, 18.0, 600, 0, 1, false, px + 20.0, py, pw - 88.0, 56.0, &self.pal.text);
        let cr = side_panel_close_rect(cw, ch);
        let hot = hover(model.mouse, cr);
        if hot {
            self.fill_circle(cr.0 + 16.0, cr.1 + 16.0, 16.0, &self.pal.hover);
        }
        self.icon(&self.icons.close, cr.0 + 8.0, cr.1 + 8.0, 16.0, &self.pal.sub, 1.5);
        self.fill_r(px, py + 55.0, pw, 1.0, &self.pal.hairline);

        let ccx = px + pw * 0.5;
        let ccy = py + 172.0;
        self.fill_circle(ccx, ccy, 28.0, &self.pal.pill);
        let g = if notify { &self.icons.bell } else { &self.icons.chat };
        self.icon(g, ccx - 13.0, ccy - 13.0, 26.0, &self.pal.sub, 1.6);
        if !model.logged_in {
            let msg = if notify { "登录后查看通知" } else { "登录后查看消息" };
            self.text(msg, 15.0, 500, 1, 1, false, px + 20.0, py + 214.0, pw - 40.0, 24.0, &self.pal.text);
            self.text("扫码登录后即可同步你的通知和私信", 13.0, 400, 1, 1, false, px + 20.0, py + 240.0, pw - 40.0, 20.0, &self.pal.weak);
            let br = panel_login_btn_rect(cw, ch);
            let bhot = hover(model.mouse, br);
            if bhot {
                let b2 = solid(&self.ctx, 0.8235, 0.1059, 0.2745, 1.0);
                self.fill_rr(br.0, br.1, br.2, br.3, 18.0, &b2);
            } else {
                self.fill_rr(br.0, br.1, br.2, br.3, 18.0, &self.pal.red);
            }
            self.text("立即登录", 14.0, 600, 1, 1, false, br.0, br.1, br.2, br.3, &self.pal.text);
        } else {
            let rowh: f32 = if notify { 82.0 } else { 74.0 };
            let list_top = py + 57.0;
            let list_h = (ph - 57.0 - 6.0).max(1.0);
            let n = if notify { model.notices.len() } else { model.chats.len() };
            let empty = n == 0;
            if empty && model.panel_loading {
                self.text("正在加载…", 14.0, 400, 1, 1, false, px + 20.0, py + 214.0, pw - 40.0, 24.0, &self.pal.sub);
                self.text(if notify { "正在同步你的通知" } else { "正在同步你的私信会话" }, 12.5, 400, 1, 1, false, px + 20.0, py + 240.0, pw - 40.0, 20.0, &self.pal.weak);
            } else if empty && model.panel_error.is_some() {
                let e = model.panel_error.unwrap_or("");
                let short: String = e.chars().take(42).collect();
                self.text("加载失败", 15.0, 500, 1, 1, false, px + 20.0, py + 214.0, pw - 40.0, 24.0, &self.pal.text);
                self.text(&short, 12.0, 400, 1, 1, false, px + 20.0, py + 240.0, pw - 40.0, 20.0, &self.pal.weak);
            } else if empty {
                let msg = if notify { "暂无新通知" } else { "暂无新消息" };
                let hint = if notify { "有人点赞、评论或关注你时会显示在这里" } else { "收到私信或群聊消息后会显示在这里" };
                self.text(msg, 15.0, 500, 1, 1, false, px + 20.0, py + 214.0, pw - 40.0, 24.0, &self.pal.text);
                self.text(hint, 13.0, 400, 1, 1, false, px + 20.0, py + 240.0, pw - 40.0, 20.0, &self.pal.weak);
            } else {
                let clip = d2dc::D2D_RECT_F { left: px, top: list_top, right: px + pw, bottom: py + ph };
                let _ = self.ctx.PushAxisAlignedClip(&clip, d2d::D2D1_ANTIALIAS_MODE_ALIASED);
                let scroll = model.panel_scroll.clamp(0.0, (n as f32 * rowh - list_h).max(0.0));
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                let start = (scroll / rowh).floor() as usize;
                let mut y = list_top - scroll + start as f32 * rowh;
                for idx in start..n {
                    if y > py + ph {
                        break;
                    }
                    let row_rect = (px, y, pw, rowh);
                    if hover(model.mouse, row_rect) {
                        self.fill_r(px, y, pw, rowh, &self.pal.hover);
                    }
                    let (name, action, text, ts, avatar) = if notify {
                        let e = &model.notices[idx];
                        (e.user.as_str(), e.action.as_str(), e.text.as_str(), e.time, e.avatar.as_str())
                    } else {
                        let c = &model.chats[idx];
                        (c.name.as_str(), "", c.preview.as_str(), c.time, c.avatar.as_str())
                    };
                    let name_disp = if name.trim().is_empty() { "抖音用户" } else { name.trim() };
                    let acx = px + 18.0 + 21.0;
                    let acy = y + rowh * 0.5;
                    self.draw_avatar(avatar, name_disp, acx, acy, 21.0);
                    let tx = px + 70.0;
                    let tw = (pw - 70.0 - 14.0).max(80.0);
                    let name_show = fit_text(name_disp, tw - 62.0, 14.0);
                    self.text(&name_show, 14.0, 600, 0, 1, false, tx, y + 10.0, tw - 58.0, 22.0, &self.pal.text);
                    let rel = fmt_rel_time(ts, now);
                    self.text(&rel, 11.5, 400, 2, 1, false, px + pw - 76.0, y + 10.0, 62.0, 22.0, &self.pal.weak);
                    if notify {
                        let line2 = if action.is_empty() { "互动消息".to_string() } else { action.to_string() };
                        self.text(&line2, 13.0, 500, 0, 1, false, tx, y + 34.0, tw, 20.0, &self.pal.sub);
                        let body_show = fit_text(text.trim(), tw, 12.5);
                        self.text(&body_show, 12.5, 400, 0, 1, false, tx, y + 55.0, tw, 20.0, &self.pal.weak);
                    } else {
                        let prev_show = fit_text(text.trim(), tw, 13.0);
                        self.text(&prev_show, 13.0, 400, 0, 1, false, tx, y + 35.0, tw, 20.0, &self.pal.weak);
                    }
                    self.fill_r(tx, y + rowh - 1.0, pw - 70.0 - 14.0, 1.0, &self.pal.hairline);
                    y += rowh;
                }
                let _ = self.ctx.PopAxisAlignedClip();
            }
        }
    }

// ===================== U06 私信聊天：绘制 =====================
    unsafe fn draw_im_close_btn(&self, model: &UiModel, cw: f32, ch: f32) {
        let cr = side_panel_close_rect(cw, ch);
        if hover(model.mouse, cr) {
            self.fill_circle(cr.0 + 16.0, cr.1 + 16.0, 16.0, &self.pal.hover);
        }
        self.icon(&self.icons.close, cr.0 + 8.0, cr.1 + 8.0, 16.0, &self.pal.sub, 1.5);
    }

    unsafe fn draw_im_popout_btn(&self, model: &UiModel, px: f32, py: f32, pw: f32) {
        let r = im_header_popout_rect(px, py, pw);
        if hover(model.mouse, r) {
            self.fill_circle(r.0 + 17.0, r.1 + 17.0, 16.0, &self.pal.hover);
        }
        self.icon(&self.icons.popout, r.0 + 8.0, r.1 + 8.0, 18.0, &self.pal.sub, 1.5);
    }

    unsafe fn draw_im_scrollbar(&self, px: f32, pw: f32, vy: f32, vh: f32, total: f32, offset: f32, max_scroll: f32) {
        if max_scroll <= 0.5 || total <= vh {
            return;
        }
        let thumb_h = (vh * vh / total).clamp(24.0, vh - 8.0);
        let frac = (offset / max_scroll).clamp(0.0, 1.0);
        let ty = vy + 4.0 + (vh - thumb_h - 8.0) * frac;
        let sb = solid(&self.ctx, 1.0, 1.0, 1.0, 0.16);
        self.fill_rr(px + pw - 5.0, ty, 3.0, thumb_h, 1.5, &sb);
    }

    unsafe fn draw_im_panel(&self, model: &UiModel, cw: f32, ch: f32, px: f32, py: f32, pw: f32, ph: f32) {
        self.fill_r(px, py, pw, ph, &self.pal.panel);
        self.fill_r(px, py, 1.0, ph, &self.pal.hairline);
        if !model.logged_in {
            self.text("消息", 18.0, 600, 0, 1, false, px + 20.0, py, pw - 110.0, IM_HEADER_H, &self.pal.text);
            self.draw_im_popout_btn(model, px, py, pw);
            self.draw_im_close_btn(model, cw, ch);
            let ccx = px + pw * 0.5;
            let ccy = py + 172.0;
            self.fill_circle(ccx, ccy, 28.0, &self.pal.pill);
            self.icon(&self.icons.chat, ccx - 13.0, ccy - 13.0, 26.0, &self.pal.sub, 1.6);
            self.text("登录后查看消息", 15.0, 500, 1, 1, false, px + 20.0, py + 214.0, pw - 40.0, 24.0, &self.pal.text);
            self.text("扫码登录后即可同步你的通知和私信", 13.0, 400, 1, 1, false, px + 20.0, py + 240.0, pw - 40.0, 20.0, &self.pal.weak);
            let br = panel_login_btn_rect(cw, ch);
            if hover(model.mouse, br) {
                let b2 = solid(&self.ctx, 0.8235, 0.1059, 0.2745, 1.0);
                self.fill_rr(br.0, br.1, br.2, br.3, 18.0, &b2);
            } else {
                self.fill_rr(br.0, br.1, br.2, br.3, 18.0, &self.pal.red);
            }
            self.text("立即登录", 14.0, 600, 1, 1, false, br.0, br.1, br.2, br.3, &self.pal.text);
            return;
        }
        let im = &model.im;
        if im.view == 0 || im.cur.is_none() {
            self.draw_im_list(model, cw, ch, px, py, pw, ph);
        } else {
            self.draw_im_detail(model, cw, ch, px, py, pw, ph);
        }
    }

    unsafe fn draw_im_list(&self, model: &UiModel, cw: f32, ch: f32, px: f32, py: f32, pw: f32, ph: f32) {
        let im = &model.im;
        self.text("消息", 18.0, 600, 0, 1, false, px + 20.0, py, pw - 110.0, IM_HEADER_H, &self.pal.text);
        self.draw_im_popout_btn(model, px, py, pw);
        self.draw_im_close_btn(model, cw, ch);
        self.fill_r(px, py + IM_HEADER_H - 1.0, pw, 1.0, &self.pal.hairline);
        // 搜索条 + 加号（参考：(69,70,80) 圆角条 + 描边圆圈加号）
        let sr = im_list_search_rect(px, py, pw);
        let search_bg = solid(&self.ctx, 69.0 / 255.0, 70.0 / 255.0, 80.0 / 255.0, 1.0);
        self.fill_rr(sr.0, sr.1, sr.2, sr.3, 12.0, &search_bg);
        let sicon = if im.search_focus || !im.search.is_empty() { &self.pal.sub } else { &self.pal.weak };
        self.icon(&self.icons.search, sr.0 + 12.0, sr.1 + 11.5, 18.0, sicon, 1.5);
        let ph_col = solid(&self.ctx, 1.0, 1.0, 1.0, 0.42);
        if im.search.is_empty() && !im.search_focus {
            self.text("搜索", 16.0, 400, 0, 1, false, sr.0 + 38.0, sr.1, sr.2 - 48.0, sr.3, &ph_col);
        } else {
            self.draw_input_field(InputFieldId::ImSearch, im.search, 16.0, sr.0 + 38.0, sr.1, (sr.2 - 54.0).max(20.0), sr.3, im.search_focus, model.ime_for(InputFieldId::ImSearch), model.caret_on);
        }
        let pr = im_list_plus_rect(px, py, pw);
        let pcx = pr.0 + 18.0;
        let pcy = pr.1 + 20.5;
        if hover(model.mouse, pr) {
            self.fill_circle(pcx, pcy, 17.0, &self.pal.hover);
        }
        self.stroke_circle(pcx, pcy, 14.0, 1.5, &self.pal.text);
        self.icon(&self.icons.plus, pcx - 8.0, pcy - 8.0, 16.0, &self.pal.text, 1.7);

        let list_top = py + IM_LIST_TOP_OFF;
        let list_h = (ph - IM_LIST_TOP_OFF - 6.0).max(1.0);
        let filtered = im_filtered_indices(model.chats, im.search);
        let n = filtered.len();
        if n == 0 {
            let (m1, m2): (&str, &str) = if model.chats.is_empty() && model.panel_loading {
                ("正在加载…", "正在同步你的私信会话")
            } else if model.chats.is_empty() {
                if let Some(e) = model.panel_error {
                    let _ = e;
                    ("加载失败", "请稍后重试")
                } else {
                    ("暂无新消息", "收到私信或群聊消息后会显示在这里")
                }
            } else if !im.search.trim().is_empty() {
                ("没有找到相关会话", "换个关键词试试")
            } else {
                ("暂无新消息", "收到私信或群聊消息后会显示在这里")
            };
            self.text(m1, 15.0, 500, 1, 1, false, px + 20.0, py + 214.0, pw - 40.0, 24.0, &self.pal.text);
            self.text(m2, 12.5, 400, 1, 1, false, px + 20.0, py + 240.0, pw - 40.0, 20.0, &self.pal.weak);
            return;
        }
        let clip = d2dc::D2D_RECT_F { left: px, top: list_top, right: px + pw, bottom: py + ph };
        let _ = self.ctx.PushAxisAlignedClip(&clip, d2d::D2D1_ANTIALIAS_MODE_ALIASED);
        let max_scroll = (n as f32 * IM_ROW_H - list_h).max(0.0);
        let scroll = model.panel_scroll.clamp(0.0, max_scroll);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let start = (scroll / IM_ROW_H).floor() as usize;
        let mut y = list_top - scroll + start as f32 * IM_ROW_H;
        let blue = solid(&self.ctx, 22.0 / 255.0, 142.0 / 255.0, 249.0 / 255.0, 1.0);
        let gold = solid(&self.ctx, 0.96, 0.77, 0.32, 1.0);
        let gold_bg = solid(&self.ctx, 0.96, 0.77, 0.32, 0.14);
        let prev_col = solid(&self.ctx, 1.0, 1.0, 1.0, 0.50);
        for k in start..n {
            if y > py + ph {
                break;
            }
            let c = &model.chats[filtered[k]];
            let row_rect = (px, y, pw, IM_ROW_H);
            if hover(model.mouse, row_rect) {
                self.fill_r(px, y, pw, IM_ROW_H, &self.pal.hover);
            }
            let nm = if c.name.trim().is_empty() { "抖音用户" } else { c.name.trim() };
            self.draw_avatar(&c.avatar, nm, px + 20.0 + 31.0, y + IM_ROW_H * 0.5, 31.0);
            let tx = px + 98.0;
            let tright = px + pw - 20.0;
            let tw = (tright - tx).max(60.0);
            // 右上时间 / 免打扰
            let ts_txt = im_time_list(c.time, now);
            if !ts_txt.is_empty() {
                let tw_time = est_text_w(&ts_txt, 13.0).max(34.0);
                let time_x = tright - tw_time;
                self.text(&ts_txt, 13.0, 400, 2, 1, false, time_x, y + 16.0, tw_time, 20.0, &self.pal.weak);
                if c.muted {
                    self.icon(&self.icons.bell_off, time_x - 22.0, y + 19.0, 16.0, &self.pal.weak, 1.4);
                }
            }
            // 名称 + 标签
            let name_show = fit_text(nm, tw * 0.62, 17.0);
            let nw = est_text_w(&name_show, 17.0);
            self.text(&name_show, 17.0, 600, 0, 1, false, tx, y + 11.0, nw + 8.0, 26.0, &self.pal.text);
            let mut bx = tx + nw + 7.0;
            if c.is_ai && bx + 48.0 < tright - 44.0 {
                self.fill_rr(bx, y + 16.0, 44.0, 18.0, 5.0, &gold_bg);
                self.text("AI分身", 10.5, 500, 1, 1, false, bx, y + 16.0, 44.0, 18.0, &gold);
                bx += 50.0;
            }
            if c.unread > 0 && bx + 26.0 < tright - 44.0 {
                let cnt = if c.unread > 99 { "99+".to_string() } else { c.unread.to_string() };
                let bw = est_text_w(&cnt, 10.5).max(10.0) + 10.0;
                self.fill_rr(bx, y + 16.0, bw, 17.0, 4.5, &blue);
                self.text(&cnt, 10.5, 600, 1, 1, false, bx, y + 16.0, bw, 17.0, &self.pal.text);
            }
            // 预览
            let prev = c.preview.trim();
            let prev_show = fit_text(prev, tw - 4.0, 15.0);
            self.text(&prev_show, 15.0, 400, 0, 1, false, tx, y + 43.0, tw, 22.0, &prev_col);
            self.fill_r(tx, y + IM_ROW_H - 1.0, (px + pw - 16.0) - tx, 1.0, &self.pal.hairline);
            y += IM_ROW_H;
        }
        self.draw_im_scrollbar(px, pw, list_top, list_h, n as f32 * IM_ROW_H, scroll, max_scroll);
        let _ = self.ctx.PopAxisAlignedClip();
    }

    unsafe fn draw_im_header(&self, model: &UiModel, cw: f32, ch: f32, px: f32, py: f32, pw: f32, cur: &crate::feed::ChatEntry) {
        let br = im_header_back_rect(px, py);
        if hover(model.mouse, br) {
            self.fill_circle(br.0 + 20.0, br.1 + 19.0, 17.0, &self.pal.hover);
        }
        self.icon(&self.icons.chev_left, br.0 + 12.0, br.1 + 10.0, 18.0, &self.pal.text, 1.9);
        let is_group = cur.conv_type == 2;
        let nm = if cur.name.trim().is_empty() {
            if is_group { "群聊" } else { "私信会话" }
        } else {
            cur.name.trim()
        };
        self.draw_avatar(&cur.avatar, nm, px + 68.0, py + 29.0, 18.0);
        let count = if is_group {
            let p = cur.participants as usize;
            if p > 0 { p } else { model.im.members.len() }
        } else {
            0
        };
        let title = if is_group && count > 0 { format!("{}({})", nm, count) } else { nm.to_string() };
        let tx = px + 98.0;
        let right_reserve = if is_group { 16.0 + 32.0 + 42.0 } else { 143.0 };
        let maxw = (px + pw - right_reserve - tx).max(60.0);
        let show = fit_text(&title, maxw, 18.0);
        self.text(&show, 18.0, 600, 0, 1, false, tx, py, maxw, IM_HEADER_H, &self.pal.text);
        if !is_group && cur.is_ai {
            let tw = est_text_w(&show, 18.0);
            let tag_x = (tx + tw + 8.0).min(px + pw - right_reserve - 44.0);
            let gold = solid(&self.ctx, 0.96, 0.77, 0.32, 1.0);
            let gold_bg = solid(&self.ctx, 0.96, 0.77, 0.32, 0.14);
            self.fill_rr(tag_x, py + 20.0, 44.0, 18.0, 5.0, &gold_bg);
            self.text("AI分身", 10.5, 500, 1, 1, false, tag_x, py + 20.0, 44.0, 18.0, &gold);
        }
        if !is_group {
            self.draw_im_more_btn(model, px, py, pw);
        }
        self.draw_im_popout_btn(model, px, py, pw);
        self.draw_im_close_btn(model, cw, ch);
    }

    unsafe fn draw_im_more_btn(&self, model: &UiModel, px: f32, py: f32, pw: f32) {
        let r = im_header_more_rect(px, py, pw);
        let cx = r.0 + r.2 * 0.5;
        let cy = r.1 + r.3 * 0.5;
        if hover(model.mouse, r) {
            self.fill_circle(cx, cy, 16.0, &self.pal.hover);
        }
        let dot = solid(&self.ctx, 1.0, 1.0, 1.0, 0.74);
        for dx in [-7.5f32, 0.0, 7.5] {
            self.fill_circle(cx + dx, cy, 1.8, &dot);
        }
    }

    unsafe fn draw_im_tabs(&self, model: &UiModel, px: f32, py: f32, pw: f32, tab: u8) {
        let labels = ["聊天", "公告", "收藏", "设置"];
        let pill = solid(&self.ctx, 69.0 / 255.0, 70.0 / 255.0, 80.0 / 255.0, 1.0);
        let py_pill = 11.0;
        for (i, r) in im_tab_rects(px, py, pw).iter().enumerate() {
            let cx = r.0 + r.2 * 0.5;
            let sel = tab as usize == i;
            let pr = (cx - 41.0, r.1 + py_pill, 82.0, 33.0);
            if sel {
                self.fill_rr(pr.0, pr.1, pr.2, pr.3, 10.0, &pill);
            } else if hover(model.mouse, pr) {
                self.fill_rr(pr.0, pr.1, pr.2, pr.3, 10.0, &self.pal.hover);
            }
            let col = if sel { &self.pal.text } else { &self.pal.sub };
            self.text(labels[i], 16.5, if sel { 600 } else { 400 }, 1, 1, false, r.0, r.1, r.2, IM_TABS_H, col);
        }
        self.fill_r(px, py + IM_HEADER_H + IM_TABS_H - 1.0, pw, 1.0, &self.pal.hairline);
    }

    unsafe fn draw_im_detail(&self, model: &UiModel, cw: f32, ch: f32, px: f32, py: f32, pw: f32, ph: f32) {
        let im = &model.im;
        let Some(cur) = im.cur else {
            self.draw_im_list(model, cw, ch, px, py, pw, ph);
            return;
        };
        let is_group = cur.conv_type == 2;
        self.draw_im_header(model, cw, ch, px, py, pw, cur);
        if !is_group {
            self.fill_r(px, py + IM_HEADER_H - 1.0, pw, 1.0, &self.pal.hairline);
        }
        if is_group {
            self.draw_im_tabs(model, px, py, pw, im.tab);
            if im.tab == 3 {
                self.draw_im_settings(model, px, py, pw, ph, cur);
                return;
            }
        }
        if is_group && (im.tab == 1 || im.tab == 2) {
            let top = py + IM_HEADER_H + IM_TABS_H;
            let (m1, m2) = if im.tab == 1 {
                ("暂无群公告", "群主发布公告后会显示在这里")
            } else {
                ("暂无群收藏", "群聊内收藏的消息会显示在这里")
            };
            self.text(m1, 15.0, 500, 1, 1, false, px + 20.0, top + 110.0, pw - 40.0, 24.0, &self.pal.text);
            self.text(m2, 12.5, 400, 1, 1, false, px + 20.0, top + 136.0, pw - 40.0, 20.0, &self.pal.weak);
            return;
        }
        self.draw_im_chat_body(model, px, py, pw, ph, cur, is_group);
        self.draw_im_input(model, px, py, pw, ph);
        self.draw_im_emoji_panel(model, px, py, pw, ph);
    }

    unsafe fn draw_im_chat_body(&self, model: &UiModel, px: f32, py: f32, pw: f32, ph: f32, cur: &crate::feed::ChatEntry, is_group: bool) {
        let im = &model.im;
        let (vx, vy, vw, vh) = im_chat_view(px, py, pw, ph, is_group);
        if im.msgs.is_empty() {
            if im.loading {
                self.text("正在加载消息…", 13.5, 400, 1, 1, false, vx, vy, vw, vh, &self.pal.sub);
            } else if let Some(e) = im.error {
                let short: String = e.chars().take(40).collect();
                self.text("加载失败，点击重试", 14.5, 500, 1, 1, false, vx, vy + vh * 0.5 - 26.0, vw, 24.0, &self.pal.text);
                self.text(&short, 12.0, 400, 1, 1, false, vx + 20.0, vy + vh * 0.5 + 2.0, vw - 40.0, 20.0, &self.pal.weak);
            } else {
                self.text("暂无消息", 13.5, 400, 1, 1, false, vx, vy, vw, vh, &self.pal.weak);
            }
            return;
        }
        let (rows, total) = im_chat_rows(im, pw);
        let max_scroll = (total - vh).max(0.0);
        let scroll = im.scroll.clamp(0.0, max_scroll);
        let offset = max_scroll - scroll;
        let clip = d2dc::D2D_RECT_F { left: vx, top: vy, right: vx + vw, bottom: vy + vh };
        let _ = self.ctx.PushAxisAlignedClip(&clip, d2d::D2D1_ANTIALIAS_MODE_ALIASED);
        let blue = solid(&self.ctx, 22.0 / 255.0, 142.0 / 255.0, 249.0 / 255.0, 1.0);
        let other_bg = solid(&self.ctx, 65.0 / 255.0, 66.0 / 255.0, 76.0 / 255.0, 1.0);
        let card_bg = solid(&self.ctx, 0.13, 0.14, 0.17, 1.0);
        let dim = solid(&self.ctx, 0.0, 0.0, 0.0, 0.42);
        let brown = solid(&self.ctx, 0.115, 0.085, 0.055, 1.0);
        let warm = solid(&self.ctx, 0.56, 0.42, 0.27, 1.0);
        let sender_col = solid(&self.ctx, 0.74, 0.75, 0.82, 1.0);
        let owner_bg = solid(&self.ctx, 0.43, 0.20, 0.24, 1.0);
        let owner_col = solid(&self.ctx, 1.0, 0.42, 0.46, 1.0);
        let mut last_self_row: Option<&ImRow> = None;
        for row in &rows {
            let ry = vy + row.y - offset;
            if ry > vy + vh + 12.0 {
                break;
            }
            if ry + row.h < vy - 12.0 {
                continue;
            }
            if row.is_time {
                self.text(&row.time_label, 13.0, 400, 1, 1, false, vx + 20.0, ry, vw - 40.0, row.h, &self.pal.weak);
                continue;
            }
            if row.is_notice {
                let s = fit_text(&row.notice_label, vw - 70.0, 15.0);
                self.text(&s, 15.0, 400, 1, 1, false, vx + 20.0, ry, vw - 40.0, row.h, &self.pal.weak);
                continue;
            }
            let Some(m) = im.msgs.get(row.idx) else { continue };
            if !is_group && m.is_self {
                last_self_row = Some(row);
            }
            let by = ry + if row.show_name { IM_NAME_ROW_H } else { 0.0 };
            if row.show_avatar {
                if m.is_self {
                    let an = if model.auth_name.is_empty() { "我" } else { model.auth_name };
                    self.draw_avatar(model.auth_avatar, an, px + pw - IM_PAD_R - IM_AVATAR_R, by + IM_AVATAR_R, IM_AVATAR_R);
                } else {
                    let an = if m.sender_name.is_empty() { "用户" } else { m.sender_name.as_str() };
                    self.draw_avatar(&m.sender_avatar, an, px + IM_PAD_L + IM_AVATAR_R, by + IM_AVATAR_R, IM_AVATAR_R);
                }
            }
            let owner_tag_w = 34.0f32;
            if row.show_name {
                let nm = if m.sender_name.is_empty() { "用户" } else { m.sender_name.as_str() };
                let is_owner = (cur.owner_uid != 0 && m.sender_uid == cur.owner_uid)
                    || (!cur.owner_sec.is_empty() && !m.sender_sec.is_empty() && m.sender_sec == cur.owner_sec);
                let max_nm_w = if is_owner { 230.0 } else { 270.0 };
                let s = fit_text(nm, max_nm_w, 14.5);
                let nw = est_text_w(&s, 14.5);
                self.text(&s, 14.5, 500, 0, 1, false, px + IM_CONTENT_L, ry, max_nm_w + 4.0, IM_NAME_ROW_H - 2.0, &sender_col);
                if is_owner {
                    let tx = px + IM_CONTENT_L + nw + 7.0;
                    self.fill_rr(tx, ry + 1.0, owner_tag_w, 20.0, 5.0, &owner_bg);
                    self.text("群主", 11.5, 500, 1, 1, false, tx, ry + 1.0, owner_tag_w, 20.0, &owner_col);
                }
            }
            let (bx, bw, bh) = if m.is_self {
                let r = px + pw - IM_CONTENT_R_PAD;
                (r - row.bubble_w, row.bubble_w, row.bubble_h)
            } else {
                let l = px + IM_CONTENT_L;
                (l, row.bubble_w, row.bubble_h)
            };
            match m.kind {
                crate::feed::ImMsgKind::Text | crate::feed::ImMsgKind::Other => {
                    let bg = if m.is_self { &blue } else { &other_bg };
                    self.fill_rr(bx, by, bw, bh, 12.0, bg);
                    let t = if m.text.is_empty() { "[暂不支持的消息]" } else { m.text.as_str() };
                    self.text(t, IM_BUBBLE_FONT, 400, 0, 1, true, bx + IM_BUBBLE_PAD_X, by, (bw - IM_BUBBLE_PAD_X * 2.0 + 10.0).max(10.0), bh, &self.pal.text);
                }
                crate::feed::ImMsgKind::Image => {
                    let ph_bg = solid(&self.ctx, 1.0, 1.0, 1.0, 0.08);
                    self.fill_rr(bx, by, bw, bh, 10.0, &ph_bg);
                    if !self.draw_image_rect(&m.image_url, bx, by, bw, bh) {
                        self.icon(&self.icons.image, bx + bw * 0.5 - 11.0, by + bh * 0.5 - 11.0, 22.0, &self.pal.weak, 1.5);
                    }
                }
                crate::feed::ImMsgKind::Emoji => {
                    if !self.draw_image_rect(&m.image_url, bx, by, bw, bh) {
                        let t = if m.text.is_empty() { "[表情]" } else { m.text.as_str() };
                        self.text(t, 26.0, 400, 1, 1, false, bx, by, bw, bh, &self.pal.text);
                    }
                }
                crate::feed::ImMsgKind::VideoCard => {
                    self.fill_rr(bx, by, bw, bh, 10.0, &card_bg);
                    let clip2 = d2dc::D2D_RECT_F { left: bx, top: by, right: bx + bw, bottom: by + bh };
                    let _ = self.ctx.PushAxisAlignedClip(&clip2, d2d::D2D1_ANTIALIAS_MODE_ALIASED);
                    let ok = self.draw_image_rect(&m.cover, bx, by, bw, bh);
                    if ok {
                        let dim2 = solid(&self.ctx, 0.0, 0.0, 0.0, 0.22);
                        self.fill_r(bx, by + bh - 62.0, bw, 62.0, &dim2);
                        self.fill_r(bx, by + bh - 34.0, bw, 34.0, &dim);
                    }
                    let _ = self.ctx.PopAxisAlignedClip();
                    let wb = solid(&self.ctx, 1.0, 1.0, 1.0, 0.96);
                    self.icon_fill(&self.icons.play, bx + bw * 0.5 - 17.0, by + bh * 0.5 - 21.0, 36.0, &wb);
                    let av = if m.author_avatar.is_empty() { m.sender_avatar.as_str() } else { m.author_avatar.as_str() };
                    let an0 = if m.author.is_empty() { m.sender_name.as_str() } else { m.author.as_str() };
                    let an = if an0.is_empty() { "抖音用户" } else { an0 };
                    let acy = by + bh - 21.0;
                    self.draw_avatar(av, an, bx + 19.0, acy, 9.5);
                    let s = fit_text(an, bw - 46.0, 13.5);
                    self.text(&s, 13.5, 500, 0, 1, false, bx + 34.0, acy - 11.0, bw - 40.0, 22.0, &self.pal.text);
                }
                crate::feed::ImMsgKind::LiveCard => {
                    // 参考：暗棕暖光卡片（不使用封面图），顶部「直播未开始」+ 居中头像 + 主播昵称
                    self.fill_rr(bx, by, bw, bh, 10.0, &brown);
                    let clip2 = d2dc::D2D_RECT_F { left: bx, top: by, right: bx + bw, bottom: by + bh };
                    let _ = self.ctx.PushAxisAlignedClip(&clip2, d2d::D2D1_ANTIALIAS_MODE_ALIASED);
                    let gcx = bx + bw * 0.5;
                    let gcy = by + bh * 0.66;
                    for k in 0..16 {
                        let rad = 104.0 - k as f32 * 5.8;
                        let c = solid(&self.ctx, 0.56, 0.42, 0.27, 0.015);
                        self.fill_circle(gcx, gcy, rad, &c);
                    }
                    let _ = self.ctx.PopAxisAlignedClip();
                    let head = "直播未开始";
                    let hcol = solid(&self.ctx, 1.0, 1.0, 1.0, 0.62);
                    self.text(head, 17.0, 500, 1, 1, false, bx + 10.0, by + 18.0, bw - 20.0, 24.0, &hcol);
                    let an0 = if m.author.is_empty() { m.sender_name.as_str() } else { m.author.as_str() };
                    let an = if an0.is_empty() { "主播" } else { an0 };
                    self.draw_avatar(&m.author_avatar, an, gcx, by + 99.0, 21.0);
                    let s = fit_text(an, bw - 20.0, 15.5);
                    self.text(&s, 15.5, 500, 1, 1, false, bx + 10.0, by + 132.0, bw - 20.0, 24.0, &self.pal.text);
                    let _ = warm;
                }
                crate::feed::ImMsgKind::Notice | crate::feed::ImMsgKind::Hidden => {}
            }
        }
        // 已读回执：单聊在最后一条自己发出的消息下方显示「已读」（即使后面还有对方的消息）
        if !is_group {
            if let Some(lr) = last_self_row {
                let read_y = vy + lr.y - offset + lr.h + 5.0;
                if read_y + 22.0 <= vy + vh && read_y >= vy - 4.0 {
                    let s = "已读";
                    let w = est_text_w(s, 12.5).max(24.0) + 2.0;
                    let right = px + pw - IM_CONTENT_R_PAD;
                    let rx = right - w;
                    self.text(s, 12.5, 400, 2, 1, false, rx, read_y, w, 22.0, &self.pal.weak);
                    self.draw_avatar(&cur.avatar, if cur.name.is_empty() { "用户" } else { cur.name.as_str() }, rx - 5.0 - 9.0, read_y + 11.0, 9.0);
                }
            }
        }
        if im.loading_more {
            self.text("正在加载更早消息…", 11.0, 400, 1, 1, false, vx, vy + 6.0, vw, 18.0, &self.pal.weak);
        } else if im.has_more && scroll >= max_scroll - 1.0 {
            self.text("上滑加载更早消息", 11.0, 400, 1, 1, false, vx, vy + 6.0, vw, 18.0, &self.pal.weak);
        }
        let _ = self.ctx.PopAxisAlignedClip();
        self.draw_im_scrollbar(px, pw, vy, vh, total, offset, max_scroll);
    }

    unsafe fn draw_im_switch(&self, x: f32, y: f32, on: bool, on_b: &d2d::ID2D1SolidColorBrush, off_b: &d2d::ID2D1SolidColorBrush) {
        self.fill_rr(x, y, 44.0, 26.0, 13.0, if on { on_b } else { off_b });
        let kx = if on { x + 44.0 - 13.0 } else { x + 13.0 };
        self.fill_circle(kx, y + 13.0, 9.5, &self.pal.text);
    }

    unsafe fn draw_im_settings(&self, model: &UiModel, px: f32, py: f32, pw: f32, ph: f32, cur: &crate::feed::ChatEntry) {
        let im = &model.im;
        let top = py + IM_HEADER_H + IM_TABS_H;
        let vh = (py + ph - top).max(1.0);
        let mc = im.members.len();
        let total = im_settings_total_h(pw, mc);
        let max_scroll = (total - vh).max(0.0);
        let scroll = im.setting_scroll.clamp(0.0, max_scroll);
        let lay = im_settings_layout(pw, mc);
        let clip = d2dc::D2D_RECT_F { left: px, top, right: px + pw, bottom: py + ph };
        let _ = self.ctx.PushAxisAlignedClip(&clip, d2d::D2D1_ANTIALIAS_MODE_ALIASED);
        let card_bg = solid(&self.ctx, 1.0, 1.0, 1.0, 0.065);
        let green = solid(&self.ctx, 0.17, 0.78, 0.38, 1.0);
        let off = solid(&self.ctx, 1.0, 1.0, 1.0, 0.20);
        let inv_bg = solid(&self.ctx, 1.0, 1.0, 1.0, 0.08);
        let inv_bg_h = solid(&self.ctx, 1.0, 1.0, 1.0, 0.14);
        // 卡片 1：群聊成员
        {
            let c = lay.card1;
            self.fill_rr(px + c.0, top + c.1 - scroll, c.2, c.3, 12.0, &card_bg);
            let ty = top + c.1 - scroll;
            let cnt = {
                let p = cur.participants as usize;
                p.max(mc)
            };
            let ttxt = format!("群聊成员 {}/500", cnt);
            self.text(&ttxt, 15.0, 600, 0, 1, false, px + c.0 + 16.0, ty, c.2 - 56.0, lay.title_h, &self.pal.text);
            self.icon(&self.icons.chev_right, px + c.0 + c.2 - 16.0 - 16.0, ty + lay.title_h * 0.5 - 8.0, 16.0, &self.pal.weak, 1.6);
        }
        for (i, r) in lay.member_cells.iter().enumerate() {
            let Some(m) = im.members.get(i) else { break };
            let x = px + r.0;
            let y = top + r.1 - scroll;
            if y + r.3 < top || y > py + ph {
                continue;
            }
            let cx = x + r.2 * 0.5;
            let nm = if m.name.is_empty() { "群成员" } else { m.name.as_str() };
            self.draw_avatar(&m.avatar, nm, cx, y + 30.0, 23.0);
            let s = fit_text(nm, r.2 - 8.0, 11.5);
            self.text(&s, 11.5, 400, 1, 1, false, x + 2.0, y + 59.0, r.2 - 4.0, 18.0, &self.pal.sub);
        }
        {
            let r = lay.invite_cell;
            let x = px + r.0;
            let y = top + r.1 - scroll;
            if y + r.3 >= top && y <= py + ph {
                let cx = x + r.2 * 0.5;
                let cy = y + 30.0;
                let hot = hover(model.mouse, (x, y, r.2, r.3));
                self.fill_circle(cx, cy, 23.0, if hot { &inv_bg_h } else { &inv_bg });
                self.icon(&self.icons.person, cx - 12.0, cy - 13.0, 22.0, &self.pal.sub, 1.5);
                self.fill_circle(cx + 15.0, cy + 15.0, 8.5, &self.pal.panel);
                self.icon(&self.icons.plus, cx + 8.0, cy + 8.0, 14.0, &self.pal.text, 1.9);
                self.text("邀请", 11.5, 400, 1, 1, false, x + 2.0, y + 59.0, r.2 - 4.0, 18.0, &self.pal.sub);
            }
        }
        {
            let r = lay.share_row;
            let x = px + r.0;
            let y = top + r.1 - scroll;
            if y + r.3 >= top && y <= py + ph {
                if hover(model.mouse, (x, y, r.2, r.3)) {
                    self.fill_rr(x + 8.0, y + 4.0, r.2 - 16.0, r.3 - 8.0, 8.0, &self.pal.hover);
                }
                self.text("分享群聊", 14.5, 500, 1, 1, false, x, y, r.2, r.3, &self.pal.text);
            }
        }
        // 卡片 2：免打扰 / 置顶
        {
            let c = lay.card2;
            self.fill_rr(px + c.0, top + c.1 - scroll, c.2, c.3, 12.0, &card_bg);
            let x = px + c.0 + 16.0;
            let r1y = top + lay.mute_row.1 - scroll;
            self.text("消息免打扰", 15.0, 400, 0, 1, false, x, r1y, c.2 - 86.0, 56.0, &self.pal.text);
            self.draw_im_switch(px + c.0 + c.2 - 16.0 - 44.0, r1y + 15.0, im.muted, &green, &off);
            let r2y = top + lay.pin_row.1 - scroll;
            self.fill_r(px + c.0 + 16.0, r2y, c.2 - 32.0, 1.0, &self.pal.hairline);
            self.text("置顶聊天", 15.0, 400, 0, 1, false, x, r2y, c.2 - 86.0, 56.0, &self.pal.text);
            self.draw_im_switch(px + c.0 + c.2 - 16.0 - 44.0, r2y + 15.0, im.pinned, &green, &off);
        }
        // 卡片 3：举报
        {
            let r = lay.report_row;
            let x = px + r.0;
            let y = top + r.1 - scroll;
            self.fill_rr(x, y, r.2, r.3, 12.0, &card_bg);
            self.text("举报", 15.0, 400, 0, 1, false, x + 16.0, y, r.2 - 56.0, r.3, &self.pal.text);
            self.icon(&self.icons.chev_right, x + r.2 - 16.0 - 16.0, y + r.3 * 0.5 - 8.0, 16.0, &self.pal.weak, 1.6);
        }
        // 卡片 4：退出群聊
        {
            let r = lay.leave_row;
            let x = px + r.0;
            let y = top + r.1 - scroll;
            self.fill_rr(x, y, r.2, r.3, 12.0, &card_bg);
            self.icon(&self.icons.exit_door, x + 16.0, y + r.3 * 0.5 - 10.0, 20.0, &self.pal.red, 1.7);
            self.text("退出群聊", 15.0, 500, 0, 1, false, x + 44.0, y, r.2 - 64.0, r.3, &self.pal.red);
        }
        let _ = self.ctx.PopAxisAlignedClip();
        self.draw_im_scrollbar(px, pw, top, vh, total, scroll, max_scroll);
    }

    unsafe fn draw_im_input(&self, model: &UiModel, px: f32, py: f32, pw: f32, ph: f32) {
        let im = &model.im;
        let b = im_input_rect(px, py, pw, ph);
        let box_bg = if im.input_focus {
            solid(&self.ctx, 75.0 / 255.0, 76.0 / 255.0, 87.0 / 255.0, 1.0)
        } else {
            solid(&self.ctx, 69.0 / 255.0, 70.0 / 255.0, 80.0 / 255.0, 1.0)
        };
        self.fill_rr(b.0, b.1, b.2, b.3, 27.5, &box_bg);
        let a = im_attach_rect(px, py, pw, ph);
        if hover(model.mouse, a) {
            self.fill_circle(a.0 + 16.0, a.1 + 16.0, 16.0, &self.pal.hover);
        }
        self.icon(&self.icons.folder, a.0 + 3.0, a.1 + 3.0, 26.0, &self.pal.sub, 1.6);
        let e = im_emoji_rect(px, py, pw, ph);
        if im.emoji_open || hover(model.mouse, e) {
            self.fill_circle(e.0 + 16.0, e.1 + 16.0, 16.0, &self.pal.hover);
        }
        self.icon(&self.icons.smile, e.0 + 3.0, e.1 + 3.0, 26.0, &self.pal.sub, 1.6);
        let s = im_send_rect(px, py, pw, ph);
        let cx = s.0 + 18.0;
        let cy = s.1 + 18.0;
        let has_text = !im.input.trim().is_empty();
        let arrow_col;
        if im.sending {
            let g = solid(&self.ctx, 1.0, 1.0, 1.0, 0.18);
            self.fill_circle(cx, cy, 18.0, &g);
            arrow_col = solid(&self.ctx, 1.0, 1.0, 1.0, 0.55);
        } else if has_text {
            if hover(model.mouse, s) {
                let r2 = solid(&self.ctx, 0.92, 0.20, 0.36, 1.0);
                self.fill_circle(cx, cy, 18.0, &r2);
            } else {
                self.fill_circle(cx, cy, 18.0, &self.pal.red);
            }
            arrow_col = solid(&self.ctx, 1.0, 1.0, 1.0, 1.0);
        } else {
            let dimr = solid(&self.ctx, 125.0 / 255.0, 61.0 / 255.0, 80.0 / 255.0, 1.0);
            self.fill_circle(cx, cy, 18.0, &dimr);
            arrow_col = solid(&self.ctx, 1.0, 1.0, 1.0, 0.40);
        }
        self.icon(&self.icons.send_arrow, cx - 11.0, cy - 11.0, 22.0, &arrow_col, 2.1);
        let tx = b.0 + 20.0;
        let tright = a.0 - 2.0;
        let tw = (tright - tx).max(30.0);
        if im.input.is_empty() && !im.input_focus {
            let phc = solid(&self.ctx, 1.0, 1.0, 1.0, 0.50);
            self.text("发送消息", 17.0, 400, 0, 1, false, tx, b.1, tw, b.3, &phc);
        } else {
            self.draw_input_field(InputFieldId::ImInput, im.input, 17.0, tx, b.1, (tw - 8.0).max(20.0), b.3, im.input_focus, model.ime_for(InputFieldId::ImInput), model.caret_on);
        }
    }

    unsafe fn draw_im_emoji_panel(&self, model: &UiModel, px: f32, py: f32, pw: f32, ph: f32) {
        let im = &model.im;
        if !im.emoji_open || im.tab != 0 {
            return;
        }
        let p = im_emoji_panel_rect(px, py, pw, ph);
        let (gx, gy, gw, gh) = im_emoji_grid_rect(px, py, pw, ph);
        let shadow = solid(&self.ctx, 0.0, 0.0, 0.0, 0.34);
        self.fill_rr(p.0 - 1.0, p.1 + 2.0, p.2 + 2.0, p.3 + 2.0, 16.0, &shadow);
        let border = solid(&self.ctx, 1.0, 1.0, 1.0, 0.10);
        self.fill_rr(p.0 - 1.0, p.1 - 1.0, p.2 + 2.0, p.3 + 2.0, 15.0, &border);
        let bg = solid(&self.ctx, 39.0 / 255.0, 40.0 / 255.0, 49.0 / 255.0, 0.99);
        self.fill_rr(p.0, p.1, p.2, p.3, 14.0, &bg);

        let n = im.emojis.len();
        let max_scroll = im_emoji_max_scroll(n, px, py, pw, ph);
        let scroll = im.emoji_scroll.clamp(0.0, max_scroll);
        let total_rows = if n == 0 { 0 } else { (n + IM_EMOJI_COLS - 1) / IM_EMOJI_COLS };
        let hovered = model
            .mouse
            .and_then(|(mx, my)| im_emoji_hit_index(im, px, py, pw, ph, mx, my));

        // 网格区域裁剪，滚动时不会画进底部说明栏。
        let clip = d2dc::D2D_RECT_F { left: gx, top: gy, right: gx + gw, bottom: gy + gh };
        let _ = self.ctx.PushAxisAlignedClip(&clip, d2d::D2D1_ANTIALIAS_MODE_ALIASED);
        if n == 0 {
            let msg = if im.emoji_loading {
                "正在加载表情…"
            } else if im.emoji_error.is_some() {
                "表情加载失败"
            } else {
                "暂无表情"
            };
            self.text(msg, 13.5, 400, 1, 1, false, gx, gy, gw, gh, &self.pal.sub);
            if im.emoji_error.is_some() {
                self.text("点击表情按钮重试", 12.0, 400, 1, 1, false, gx, gy + 24.0, gw, gh, &self.pal.weak);
            }
        } else {
            let cell_w = gw / IM_EMOJI_COLS as f32;
            let row_h = IM_EMOJI_CELL_H;
            let first_row = ((scroll / row_h).floor() as isize - 1).max(0) as usize;
            let visible_rows = (gh / row_h).ceil() as usize + 3;
            let last_row = (first_row + visible_rows).min(total_rows);
            let hover_bg = solid(&self.ctx, 72.0 / 255.0, 73.0 / 255.0, 85.0 / 255.0, 1.0);
            let ph_bg = solid(&self.ctx, 62.0 / 255.0, 63.0 / 255.0, 74.0 / 255.0, 1.0);
            let img_sz = 34.0;
            for idx in first_row * IM_EMOJI_COLS..(last_row * IM_EMOJI_COLS).min(n) {
                let row = idx / IM_EMOJI_COLS;
                let col = idx % IM_EMOJI_COLS;
                let x = gx + col as f32 * cell_w;
                let y = gy + row as f32 * row_h - scroll;
                if y + row_h < gy || y > gy + gh {
                    continue;
                }
                if hovered == Some(idx) {
                    self.fill_rr(x + 2.0, y + 2.0, cell_w - 4.0, row_h - 4.0, 10.0, &hover_bg);
                }
                let e = &im.emojis[idx];
                let ix = x + (cell_w - img_sz) * 0.5;
                let iy = y + (row_h - img_sz) * 0.5;
                if !self.draw_image_rect(&e.url, ix, iy, img_sz, img_sz) {
                    self.fill_circle(x + cell_w * 0.5, y + row_h * 0.5, 14.0, &ph_bg);
                    let short: String = e.name.trim_matches(|c| c == '[' || c == ']').chars().take(2).collect();
                    if !short.is_empty() {
                        self.text(&short, 12.0, 500, 1, 1, false, x, y, cell_w, row_h, &self.pal.sub);
                    }
                }
            }
        }
        let _ = self.ctx.PopAxisAlignedClip();

        if max_scroll > 0.0 && n > 0 {
            let track_x = p.0 + p.2 - 7.0;
            let track_y = p.1 + 10.0;
            let track_h = (p.3 - 20.0 - IM_EMOJI_FOOTER_H).max(10.0);
            let track = solid(&self.ctx, 1.0, 1.0, 1.0, 0.06);
            self.fill_rr(track_x, track_y, 3.0, track_h, 1.5, &track);
            let total = total_rows as f32 * IM_EMOJI_CELL_H + IM_EMOJI_PAD_Y;
            let thumb_h = (gh * gh / total.max(1.0)).clamp(34.0, track_h);
            let thumb_y = track_y + scroll / max_scroll * (track_h - thumb_h);
            let thumb = solid(&self.ctx, 1.0, 1.0, 1.0, 0.34);
            self.fill_rr(track_x, thumb_y, 3.0, thumb_h, 1.5, &thumb);
        }

        // 底部说明栏：左侧固定标题，右侧显示当前悬停表情名。
        let foot_y = p.1 + p.3 - IM_EMOJI_FOOTER_H;
        self.fill_r(p.0 + 12.0, foot_y, p.2 - 24.0, 1.0, &self.pal.hairline);
        self.text("默认表情", 12.5, 400, 0, 1, false, p.0 + 14.0, foot_y, 120.0, IM_EMOJI_FOOTER_H, &self.pal.sub);
        if let Some(hi) = hovered {
            if let Some(e) = im.emojis.get(hi) {
                let label = fit_text(&e.name, 150.0, 12.5);
                self.text(&label, 12.5, 500, 2, 1, false, p.0 + p.2 - 170.0, foot_y, 156.0, IM_EMOJI_FOOTER_H, &self.pal.weak);
            }
        }
    }

    unsafe fn draw_qr_bitmap(
        &self,
        key: &str,
        w: u32,
        h: u32,
        px: &[u8],
        x: f32,
        y: f32,
        size: f32,
        opacity: f32,
    ) {
        if w == 0 || h == 0 || px.len() < (w * h * 4) as usize {
            return;
        }
        let need = {
            let c = self.qr_bmp.borrow();
            match &*c {
                Some((k, _)) => k != key,
                None => true,
            }
        };
        if need {
            let props = d2d::D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: d2dc::D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: d2dc::D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: d2d::D2D1_BITMAP_OPTIONS_NONE,
                colorContext: std::mem::ManuallyDrop::new(None),
            };
            let size_u = d2dc::D2D_SIZE_U { width: w, height: h };
            if let Ok(b) = self.ctx.CreateBitmap(size_u, Some(px.as_ptr() as *const core::ffi::c_void), w * 4, &props) {
                *self.qr_bmp.borrow_mut() = Some((key.to_string(), b));
            }
        }
        if let Some((_, bmp)) = &*self.qr_bmp.borrow() {
            let dst = d2dc::D2D_RECT_F { left: x, top: y, right: x + size, bottom: y + size };
            let _ = self.ctx.DrawBitmap(
                bmp,
                Some(&dst),
                opacity.clamp(0.0, 1.0),
                d2d::D2D1_INTERPOLATION_MODE_LINEAR,
                None,
                None,
            );
        }
    }

    /// 懒加载内嵌 Rustreel 艺术字（icons/rustreel-wordmark-transparent.png，透明底白字，WIC 解码一次后缓存）。
    unsafe fn ensure_wordmark(&self) {
        if self.wordmark_bmp.borrow().is_some() {
            return;
        }
        const PNG: &[u8] = include_bytes!("../icons/rustreel-wordmark-transparent.png");
        let built = match crate::imgcache::decode_wordmark_png(PNG) {
            Ok((w, h, px)) if w > 0 && h > 0 && px.len() >= (w as usize * h as usize * 4) => {
                let props = d2d::D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: d2dc::D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: d2dc::D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    bitmapOptions: d2d::D2D1_BITMAP_OPTIONS_NONE,
                    colorContext: std::mem::ManuallyDrop::new(None),
                };
                let size_u = d2dc::D2D_SIZE_U { width: w, height: h };
                self.ctx.CreateBitmap(size_u, Some(px.as_ptr() as *const core::ffi::c_void), w * 4, &props).ok()
            }
            Ok(_) => None,
            Err(e) => {
                crate::logln!("[wordmark] decode failed: {}", e);
                None
            }
        };
        *self.wordmark_bmp.borrow_mut() = Some(built);
    }

    /// 画 Rustreel 艺术字（透明底白字定版，以 cx,cy 为中心、总宽 width，按原始宽高比等比缩放，不拉伸）。
    unsafe fn draw_wordmark(&self, cx: f32, cy: f32, width: f32, opacity: f32) {
        self.ensure_wordmark();
        let slot = self.wordmark_bmp.borrow();
        let Some(Some(bmp)) = &*slot else { return };
        let sz = bmp.GetSize();
        let (iw, ih) = (sz.width.max(1.0), sz.height.max(1.0));
        let dh = width * ih / iw;
        let dst = d2dc::D2D_RECT_F { left: cx - width * 0.5, top: cy - dh * 0.5, right: cx + width * 0.5, bottom: cy + dh * 0.5 };
        let _ = self.ctx.DrawBitmap(bmp, Some(&dst), opacity.clamp(0.0, 1.0), d2d::D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
    }

    /// Rustreel 启动页：纯黑底，居中艺术字 + 版本号小字（无其它元素）。
    unsafe fn draw_splash(&self, version: &str, cw: f32, ch: f32) {
        self.fill_r(0.0, 0.0, cw, ch, &solid(&self.ctx, 0.0, 0.0, 0.0, 1.0));
        let cx = cw * 0.5;
        let wm_w = (cw * 0.34).clamp(220.0, 460.0);
        let wm_h = wm_w / WORDMARK_ASPECT;
        let gap = 26.0;
        let text_h = 18.0;
        let total = wm_h + gap + text_h;
        let top = (ch - total) * 0.5;
        self.draw_wordmark(cx, top + wm_h * 0.5, wm_w, 1.0);
        let ver = format!("版本 {}", version);
        self.text(&ver, 12.5, 400, 1, 1, false, cx - 200.0, top + wm_h + gap, 400.0, text_h, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.45));
    }

    unsafe fn draw_login_overlay(&self, model: &UiModel, cw: f32, ch: f32) {
        let white = solid(&self.ctx, 1.0, 1.0, 1.0, 1.0);
        let ink = solid(&self.ctx, 0.086, 0.094, 0.137, 1.0);
        let ink_sub = solid(&self.ctx, 0.306, 0.349, 0.412, 1.0);
        let ink_weak = solid(&self.ctx, 0.525, 0.549, 0.612, 1.0);
        let line = solid(&self.ctx, 0.898, 0.906, 0.925, 1.0);
        let green = solid(&self.ctx, 0.0, 0.71, 0.47, 1.0);

        // Account popup under avatar (logged in only).
        if model.account_menu && model.logged_in && !model.fullscreen {
            let (mx, my, mw, mh) = account_menu_rect(cw);
            self.fill_rr(mx + 1.0, my + 2.0, mw, mh, 10.0, &self.pal.black_a);
            self.fill_rr(mx, my, mw, mh, 10.0, &self.pal.panel);
            let nm = if model.auth_name.is_empty() { "抖音用户" } else { model.auth_name };
            let name_col = if model.login_expired { &self.pal.weak } else { &self.pal.text };
            self.text(nm, 14.0, 600, 0, 1, false, mx + 14.0, my + 6.0, mw - 28.0, 34.0, name_col);
            if model.login_expired {
                self.text("登录已过期", 11.5, 500, 2, 1, false, mx + 14.0, my + 6.0, mw - 28.0, 34.0, &self.pal.red);
            }
            self.fill_r(0.0 + mx + 12.0, my + 42.0, mw - 24.0, 1.0, &self.pal.hairline);
            let br = logout_btn_rect(cw);
            self.fill_rr(br.0, br.1, br.2, br.3, 6.0, &self.pal.input);
            self.text("退出登录", 13.0, 500, 1, 1, false, br.0, br.1, br.2, br.3, &self.pal.text);
        }

        if !model.login_modal {
            return;
        }
        let verify = model.login_verify;
        self.fill_r(0.0, 0.0, cw, ch, &self.pal.black_a);
        let (mx, my, mw, mh) = login_modal_rect(cw, ch, verify);
        // card shadow + white card
        self.fill_rr(mx + 1.0, my + 4.0, mw, mh, 12.0, &self.pal.black_a);
        self.fill_rr(mx, my, mw, mh, 12.0, &white);
        // header: title + caption + close button
        let title = if model.login_follow_verify { "身份验证" } else { "登录抖音" };
        self.text(title, 20.0, 600, 0, 1, false, mx + 22.0, my, 240.0, LOGIN_HEADER_H, &ink);
        let caption = if model.login_follow_verify {
            "官方关注安全验证 · 请在页面内完成"
        } else if verify {
            "官方安全验证 · 请在页面内完成"
        } else {
            "官方扫码登录"
        };
        self.text(
            caption,
            12.5,
            400,
            2,
            1,
            false,
            mx + mw - 50.0 - 246.0,
            my,
            246.0,
            LOGIN_HEADER_H,
            &ink_sub,
        );
        let cr = login_close_rect(cw, ch, verify);
        let cx = cr.0 + cr.2 * 0.5;
        let cy = cr.1 + cr.3 * 0.5;
        let _ = self.ctx.DrawLine(
            d2dc::D2D_POINT_2F { x: cx - 6.0, y: cy - 6.0 },
            d2dc::D2D_POINT_2F { x: cx + 6.0, y: cy + 6.0 },
            &ink_weak,
            1.6,
            None,
        );
        let _ = self.ctx.DrawLine(
            d2dc::D2D_POINT_2F { x: cx + 6.0, y: cy - 6.0 },
            d2dc::D2D_POINT_2F { x: cx - 6.0, y: cy + 6.0 },
            &ink_weak,
            1.6,
            None,
        );
        let _ = self.ctx.DrawLine(
            d2dc::D2D_POINT_2F { x: mx + 1.0, y: my + LOGIN_HEADER_H },
            d2dc::D2D_POINT_2F { x: mx + mw - 1.0, y: my + LOGIN_HEADER_H },
            &line,
            1.0,
            None,
        );

        let status = if model.login_status.is_empty() {
            if verify { "请在官方页面完成安全验证…" } else { "正在获取官方登录二维码…" }
        } else {
            model.login_status
        };
        let scol = if model.login_status_bad {
            &self.pal.red
        } else if model.login_qr_scanned
            || model.login_status.contains("成功")
            || model.login_status.contains("已获得")
            || model.login_status.contains("确认登录")
        {
            &green
        } else {
            &ink_sub
        };

        if verify {
            // Expanded mode: WebView2 child window covers the body; draw status if it failed/closed.
            let (wx, wy, ww, wh) = login_web_rect(cw, ch, true);
            if !model.login_has_web {
                self.fill_r(wx, wy, ww, wh, &white);
                let mut body_size = 15.0f32;
                while body_size > 11.0 && wrap_lines(status, body_size, (ww - 80.0).max(120.0)) > 4 {
                    body_size -= 0.5;
                }
                self.text(
                    status,
                    body_size,
                    if model.login_status_bad { 500 } else { 400 },
                    1,
                    1,
                    true,
                    wx + 40.0,
                    wy + 24.0,
                    (ww - 80.0).max(120.0),
                    (wh - 48.0).max(80.0),
                    scol,
                );
            }
            let fy = my + mh - LOGIN_FOOTER_H;
            let _ = self.ctx.DrawLine(
                d2dc::D2D_POINT_2F { x: mx + 1.0, y: fy },
                d2dc::D2D_POINT_2F { x: mx + mw - 1.0, y: fy },
                &line,
                1.0,
                None,
            );
            let status_w = (mw - 44.0).max(120.0);
            let mut status_size = 12.5f32;
            while status_size > 9.5 && wrap_lines(status, status_size, status_w) > 2 {
                status_size -= 0.5;
            }
            self.text(
                status,
                status_size,
                if model.login_status_bad { 500 } else { 400 },
                1,
                1,
                true,
                mx + 22.0,
                fy,
                status_w,
                LOGIN_FOOTER_H,
                scol,
            );
            return;
        }

        // Compact native QR panel. Only the official QR code is drawn here; the hidden WebView2
        // supplies the code/status from Douyin's real login page.
        let (tx, ty, tile, _) = login_qr_tile_rect(cw, ch);
        self.fill_rr(tx - 1.0, ty - 1.0, tile + 2.0, tile + 2.0, 17.0, &line);
        self.fill_rr(tx, ty, tile, tile, 16.0, &white);
        if let Some((key, w, h, px)) = model.login_qr {
            let qs = (tile - 26.0).max(120.0);
            let qx = tx + (tile - qs) * 0.5;
            let qy = ty + (tile - qs) * 0.5;
            let op = if model.login_qr_scanned { 0.20 } else if model.login_qr_expired { 0.14 } else { 1.0 };
            self.draw_qr_bitmap(key, w, h, px, qx, qy, qs, op);
        } else {
            let msg = if model.login_status_bad { "二维码不可用" } else if model.login_qr_expired { "二维码已过期" } else { "正在加载二维码…" };
            self.text(
                msg,
                14.0,
                500,
                1,
                1,
                false,
                tx + 12.0,
                ty,
                tile - 24.0,
                tile,
                if model.login_status_bad { &self.pal.red } else { &ink_weak },
            );
        }

        // 过期遮罩：复刻官方「二维码失效 / 点击刷新」双层提示，点击二维码本体或下方按钮均可刷新。
        if model.login_qr_expired && !model.login_qr_scanned {
            let bw0 = tile - 28.0;
            let bx0 = tx + (tile - bw0) * 0.5;
            let by0 = ty + (tile - 82.0) * 0.5;
            self.fill_rr(bx0 - 1.0, by0 - 1.0, bw0 + 2.0, 84.0, 11.0, &line);
            self.fill_rr(bx0, by0, bw0, 82.0, 10.0, &white);
            self.text("二维码已过期", 15.5, 600, 1, 1, false, bx0, by0 + 10.0, bw0, 30.0, &ink);
            self.text("点击刷新", 13.0, 600, 1, 1, false, bx0, by0 + 44.0, bw0, 24.0, &self.pal.red);
        }

        let btn_r = login_refresh_rect(cw, ch);
        let hint_h = 30.0;
        let _ = hint_h;
        let sy = ty + tile + 10.0;
        let sh = (btn_r.1 - 8.0 - sy).max(24.0);
        let sx = mx + 24.0;
        let sw = (mw - 48.0).max(120.0);
        let mut ss = 14.0f32;
        while ss > 10.5 && wrap_lines(status, ss, sw) > 2 {
            ss -= 0.5;
        }
        self.text(
            status,
            ss,
            if model.login_status_bad {
                500
            } else if model.login_qr_scanned {
                600
            } else {
                500
            },
            1,
            1,
            true,
            sx,
            sy,
            sw,
            sh,
            scol,
        );

        // 「刷新二维码」主按钮：品牌红胶囊 + hover 亮层 + 手型光标（hit_clickable 默认 true）。
        let (bx, by, bw, bh) = btn_r;
        let hov = self.hov_hit == UiHit::LoginRefresh;
        if !model.login_qr_expired {
            self.fill_rr(bx - 1.0, by - 1.0, bw + 2.0, bh + 2.0, 18.0, &self.pal.red);
        }
        self.fill_rr(bx, by, bw, bh, 17.0, &self.pal.red);
        if hov {
            // pal.hover 为半透明白色，叠在品牌红上形成自然提亮反馈。
            self.fill_rr(bx, by, bw, bh, 17.0, &self.pal.hover);
        }
        self.text("刷新二维码", 13.5, 600, 1, 1, false, bx, by, bw, bh, &white);

        self.text(
            "登录后可使用点赞、评论、关注和收藏",
            12.0,
            400,
            1,
            1,
            false,
            mx + 20.0,
            my + mh - 30.0 - 4.0,
            mw - 40.0,
            20.0,
            &ink_weak,
        );
    }
    unsafe fn draw_body(&self, model: &UiModel, cw: f32, ch: f32, skip_dynamic: bool) {
if model.splash {
            // Rustreel 启动页：黑底居中艺术字 + 版本号小字，接管整帧（不画常规 UI 骨架）。
            self.draw_splash(model.settings.version, cw, ch);
            return;
        }
        // v1.0.89：全局 UI 字号档位兜底；评论区 / 导航栏 / 弹幕在各自绘制入口用 font_scope 覆盖
        let _fg_ui = font_scope(model.font_ui_level);
        let full = model.fullscreen;
        // D19：直播间全宽沉浸页 / 关注页三栏为整页自绘布局，接管正文绘制（共享浮层仍由 draw_dynamic 绘制）。
        // 直播间全屏同样沿用直播间布局（视频铺满舞台、无右侧操作栏、保留评论区折叠/展开入口）；小窗除外。
        if model.live_room.open && !model.mini {
            self.draw_live_room(model, cw, ch);
            return;
        }
        if model.follow_page.open && !full {
            self.draw_follow_page(model, cw, ch);
            return;
        }
        let comments_open = model.comments_open;
        let sp = model.browse_page == BROWSE_SEARCH;
        let (sx, sy, sw, sh) = if model.immersive { stage_rect_imm(cw, ch, comments_open) } else { stage_rect(cw, ch, full, comments_open) };

        // ---- 1:1 复刻（2026-12-20）：图文作品舞台（模糊底 + 居中图 / 加载中水印+spinner），
        // 画在顶层 chrome（返回箭头/搜索框/消息胶囊）之下，与官方图文播放页一致（D17）。
        if model.image_post.is_some() {
            self.draw_image_stage(model, sx, sy, sw, sh);
        }

        // ---- 1.0.34 immersive official top chrome (back arrow + outlined search + 消息 pill)
        if !full && model.immersive {
            let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
            if !model.nav_drawer_open {
                // back chevron
                let br = back_arrow_rect();
                let bhot = hover(model.mouse, br);
                if bhot {
                    self.fill_rr(br.0, br.1, br.2, br.3, 10.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.10));
                }
                let img_mode = model.image_post.is_some();
                if img_mode {
                    // D17：图文页顶部 chrome 叠在任意亮度的作品图上，加深半透明底保证白字可读。
                    self.fill_rr(br.0 + 3.0, br.1 + 1.0, br.2 - 6.0, br.3 - 2.0, 10.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.24));
                }
                let bcx = br.0 + br.2 * 0.5;
                let bcy = br.1 + br.3 * 0.5;
                let bcol = if bhot { &self.pal.text } else { &self.pal.sub };
                let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: bcx + 4.0, y: bcy - 6.0 }, d2dc::D2D_POINT_2F { x: bcx - 2.0, y: bcy }, bcol, 1.8, &st);
                let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: bcx - 2.0, y: bcy }, d2dc::D2D_POINT_2F { x: bcx + 4.0, y: bcy + 6.0 }, bcol, 1.8, &st);

                // outlined search pill (official: transparent bg + 1px grey border, magnifier + 搜索)
                let (qx, qy, qw, qh) = search_rect_ex(cw, model.logged_in, sp);
                self.fill_rr(qx, qy, qw, qh, 12.0, &solid(&self.ctx, 0.0, 0.0, 0.0, if model.image_post.is_some() { 0.28 } else { 0.12 }));
                let bedge = if model.search_focus {
                    solid(&self.ctx, 0.98, 0.50, 0.55, 0.85)
                } else {
                    solid(&self.ctx, 1.0, 1.0, 1.0, 0.38)
                };
                let rr = d2d::D2D1_ROUNDED_RECT {
                    rect: d2dc::D2D_RECT_F { left: qx + 0.75, top: qy + 0.75, right: qx + qw - 0.75, bottom: qy + qh - 0.75 },
                    radiusX: 12.0, radiusY: 12.0,
                };
                let _ = self.ctx.DrawRoundedRectangle(&rr, &bedge, 1.3, None);
                // 1:1 复刻：详情页（browse_detail）搜索框是独立入口，不保留列表页关键词，未聚焦时显示占位文案。
                // 1:1 复刻（D17）：图文作品详情页的搜索框在未聚焦时显示作品标题实文字（如「我突然就好想你」）。
                if let Some(ip) = model.image_post {
                    if model.search_focus {
                        self.draw_input_field(InputFieldId::Search, model.search_text, 14.0, qx + 16.0, qy, (qw - 110.0).max(20.0), qh, true, model.ime_for(InputFieldId::Search), model.caret_on);
                    } else if !ip.search_title.is_empty() {
                        let avail = (qw - 110.0 - 6.0).max(20.0);
                        let fit = fit_text_ellipsis(ip.search_title, 14.0, avail);
                        self.text(&fit, 14.0, 400, 0, 1, false, qx + 16.0, qy, (qw - 110.0).max(20.0), qh, &self.pal.text);
                    } else {
                        self.text("搜索你感兴趣的内容", 14.0, 400, 0, 1, false, qx + 16.0, qy, (qw - 110.0).max(20.0), qh, &self.pal.sub);
                    }
                } else {
                let show_placeholder = !model.search_focus && (model.search_text.is_empty() || model.browse_detail);
                if show_placeholder {
                    let ph = if model.browse_detail { "搜索你感兴趣的内容" } else { "搜索" };
                    self.text(ph, 14.0, 400, 0, 1, false, qx + 16.0, qy, (qw - 110.0).max(20.0), qh, &self.pal.sub);
                } else {
                    self.draw_input_field(InputFieldId::Search, model.search_text, 14.0, qx + 16.0, qy, (qw - 110.0).max(20.0), qh, model.search_focus, model.ime_for(InputFieldId::Search), model.caret_on);
                }
                }
                let dx = qx + qw - 82.0;
                self.fill_r(dx, qy + 10.0, 1.0, qh - 20.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.14));
                self.icon(&self.icons.search, dx + 8.0, qy + 10.0, 18.0, &self.pal.sub, 1.6);
                self.text("搜索", 14.0, 400, 0, 1, false, dx + 30.0, qy, 50.0, qh, &self.pal.sub);

                // 消息 pill (official top-right; no AI entry) + account
                // 个人/TA作品页打开的二级播放：用户要求不显示这两个入口。
                if !model.hide_immersive_top_icons {
                    let mr = immersive_msg_rect_ex(cw, comments_open);
                    let mactive = model.side_panel == 2;
                    let mhot = mactive || hover(model.mouse, mr);
                    let img_chrome = model.image_post.is_some();
                    let mfill = if img_chrome {
                        solid(&self.ctx, 0.0, 0.0, 0.0, if mactive { 0.42 } else if mhot { 0.38 } else { 0.30 })
                    } else {
                        solid(&self.ctx, 1.0, 1.0, 1.0, if mactive { 0.16 } else if mhot { 0.13 } else { 0.09 })
                    };
                    self.fill_rr(mr.0, mr.1, mr.2, mr.3, 10.0, &mfill);
                    self.icon(&self.icons.chat, mr.0 + 10.0, mr.1 + 9.0, 18.0, if mactive || img_chrome { &self.pal.text } else { &self.pal.sub }, 1.5);
                    self.text("消息", 13.0, 500, 0, 1, false, mr.0 + 34.0, mr.1, 36.0, mr.3, if mactive || img_chrome { &self.pal.text } else { &self.pal.sub });
                    // account (login pill when logged out; avatar circle when logged in)
                    let ar = immersive_account_rect_ex(cw, model.logged_in, comments_open);
                    if model.logged_in {
                        let acx = ar.0 + ar.2 * 0.5;
                        let acy = ar.1 + ar.3 * 0.5;
                        self.fill_circle(acx, acy, 17.0, &self.pal.pill);
                        if !(!model.auth_avatar.is_empty() && self.draw_avatar_url(model.auth_avatar, acx, acy, 16.0)) {
                            self.icon(&self.icons.person, acx - 9.0, acy - 9.0, 18.0, &self.pal.sub, 1.5);
                        }
                        self.stroke_circle(acx, acy, 16.5, 1.0, &self.pal.track);
                    } else {
                        self.fill_rr(ar.0, ar.1, ar.2, ar.3, ar.3 * 0.5, &self.pal.red);
                        self.text("登录", 13.5, 600, 1, 1, false, ar.0, ar.1, ar.2, ar.3, &self.pal.text);
                    }
                }
            }
            // caption buttons appear on hover near the top-right corner (official hides them)
            let (mx, my) = model.mouse.unwrap_or((-1.0, -1.0));
            if mx >= cw - WIN_BTN_COUNT as f32 * WIN_BTN_W - 8.0 && my <= TOP_H {
                self.fill_r(cw - WIN_BTN_COUNT as f32 * WIN_BTN_W - 8.0, 0.0, WIN_BTN_COUNT as f32 * WIN_BTN_W + 8.0, TOP_H, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.35));
                self.draw_window_buttons(model, cw);
            }
        }

        // ---- top bar (official #161823 chrome, frameless custom caption buttons)
        if !full && !model.immersive {
            if sp {
                // 官方搜索完成页顶栏与页面同为 #161823。
                self.fill_r(0.0, 0.0, cw, TOP_H, &self.pal.bg0);
            } else {
                self.fill_r(0.0, 0.0, cw, TOP_H, &self.pal.bg0);
            }
            if sp {
                // 搜索完成页：左上返回按钮 + D9 侧栏/弹出按钮（替代 logo）
                self.draw_search_top_buttons(model);
            } else {
                // Rustreel 透明底艺术字（替代原官方音符图标 + 抖音字样 + Rust 小徽标）
                self.draw_topbar_brand();
            }
            let (qx, qy, qw, qh) = search_rect_ex(cw, model.logged_in, sp);
            self.fill_rr(qx, qy, qw, qh, if sp { 10.0 } else { 12.0 }, &self.pal.search_bg);
            if sp {
                let bcol = if model.search_focus { solid(&self.ctx, 0.62, 0.63, 0.68, 0.95) } else { solid(&self.ctx, 89.0 / 255.0, 90.0 / 255.0, 98.0 / 255.0, 0.95) };
                let rr = d2d::D2D1_ROUNDED_RECT { rect: d2dc::D2D_RECT_F { left: qx + 0.5, top: qy + 0.5, right: qx + qw - 0.5, bottom: qy + qh - 0.5 }, radiusX: 10.0, radiusY: 10.0 };
                let _ = self.ctx.DrawRoundedRectangle(&rr, &bcol, 1.0, None);
            } else if model.search_focus {
                let edge = solid(&self.ctx, 0.98, 0.98, 0.98, 0.28);
                let rr = d2d::D2D1_ROUNDED_RECT { rect: d2dc::D2D_RECT_F { left: qx + 0.75, top: qy + 0.75, right: qx + qw - 0.75, bottom: qy + qh - 0.75 }, radiusX: 12.0, radiusY: 12.0 };
                let _ = self.ctx.DrawRoundedRectangle(&rr, &edge, 1.5, None);
            }
            if sp {
                let ty = qy + (qh - 13.0) * 0.5;
                self.icon(&self.icons.search, qx + 11.0, ty, 13.0, &self.pal.sub, 1.5);
                let tw = (qw - 26.0 - 80.0).max(40.0);
                if model.search_text.is_empty() && !model.search_focus {
                    self.text("搜索你感兴趣的内容", 13.5, 400, 0, 1, false, qx + 26.0, qy, tw, qh, &self.pal.weak);
                } else {
                    self.draw_input_field(InputFieldId::Search, model.search_text, 13.5, qx + 26.0, qy, tw, qh, model.search_focus, model.ime_for(InputFieldId::Search), model.caret_on);
                }
                let dx = qx + qw - 78.0;
                self.icon(&self.icons.search, dx + 6.0, qy + (qh - 14.0) * 0.5, 14.0, &self.pal.text, 1.5);
                self.text("搜索", 13.5, 500, 0, 1, false, dx + 24.0, qy, 44.0, qh, &self.pal.text);
            } else {
                if model.search_text.is_empty() && !model.search_focus {
                    self.text("搜索你感兴趣的内容", 14.0, 400, 0, 1, false, qx + 16.0, qy, (qw - 110.0).max(20.0), qh, &self.pal.weak);
                } else {
                    self.draw_input_field(InputFieldId::Search, model.search_text, 14.0, qx + 16.0, qy, (qw - 110.0).max(20.0), qh, model.search_focus, model.ime_for(InputFieldId::Search), model.caret_on);
                }
                let dx = qx + qw - 88.0;
                self.fill_r(dx, qy + 10.0, 1.0, qh - 20.0, &self.pal.track);
                self.icon(&self.icons.search, dx + 10.0, qy + 11.0, 20.0, &self.pal.sub, 1.6);
                self.text("搜索", 14.0, 400, 0, 1, false, dx + 34.0, qy, 52.0, qh, &self.pal.sub);
            }
            // right group: 通知 (bell) + 消息 (chat bubble); 投稿/充钻石按需求移除
            let geoms: [&d2d::ID2D1PathGeometry; 2] = [&self.icons.bell, &self.icons.chat];
            let labels = ["通知", "消息"];
            let show_top_labels = !compact_chrome(cw);
            for (i, g) in geoms.iter().enumerate() {
                let r = top_icon_rect(cw, i, model.logged_in);
                let cx = r.0 + r.2 * 0.5;
                let active = model.side_panel == i as u8 + 1;
                let hot = active || hover(model.mouse, r);
                let hbh = if show_top_labels { 42.0 } else { 32.0 };
                if active {
                    self.fill_rr(cx - 16.0, TOP_H * 0.5 - hbh * 0.5, 32.0, hbh, 10.0, &self.pal.pill);
                } else if hot {
                    self.fill_rr(cx - 16.0, TOP_H * 0.5 - hbh * 0.5, 32.0, hbh, 10.0, &self.pal.hover);
                }
                let col = if active { &self.pal.text } else { &self.pal.sub };
                let iy = if show_top_labels { (TOP_H - 35.0) * 0.5 } else { (TOP_H - 20.0) * 0.5 };
                self.icon(g, r.0 + 8.0, iy, 20.0, col, 1.5);
                if show_top_labels {
                    self.text(labels[i], 10.5, 400, 1, 1, false, r.0 - 2.0, iy + 23.0, r.2 + 4.0, 13.0, if active { &self.pal.text } else { &self.pal.sub });
                }
                if i == 0 && model.logged_in && model.unread_notices > 0 {
                    // 1.0.18: adaptive capsule badge (1-2 digits 16x16, 99+ ~26x15) with chrome ring
                    let label = if model.unread_notices > 99 { "99+".to_string() } else { model.unread_notices.to_string() };
                    let bw = if label.len() >= 3 { 26.0 } else if label.len() == 2 { 22.0 } else { 16.0 };
                    let bh = 16.0f32;
                    let bx = r.0 + r.2 - 2.0 - bw;
                    let by = iy - 3.0;
                    self.fill_rr(bx - 1.5, by - 1.5, bw + 3.0, bh + 3.0, bh * 0.5 + 1.5, &self.pal.bg0);
                    self.fill_rr(bx, by, bw, bh, bh * 0.5, &self.pal.red);
                    let fs = if label.len() >= 3 { 8.6 } else if label.len() == 2 { 9.6 } else { 10.5 };
                    self.text(&label, fs, 600, 1, 1, false, bx, by, bw, bh, &self.pal.text);
                }
            }
            // avatar (logged in) / single red 登录 pill in avatar slot (logged out)
            let ar = avatar_rect(cw);
            let acx = ar.0 + ar.2 * 0.5;
            let acy = ar.1 + ar.3 * 0.5;
            let lr = login_btn_rect(cw);
            if model.logged_in {
                let av_r = (ar.2 * 0.5 - 1.0).max(12.0);
                self.fill_circle(acx, acy, av_r + 1.0, &self.pal.pill);
                if model.auth_avatar.is_empty() || !self.draw_avatar_url(model.auth_avatar, acx, acy, av_r) {
                    self.fill_circle(acx, acy, av_r, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.08));
                    self.icon(&self.icons.person, acx - av_r * 0.56, acy - av_r * 0.56, av_r * 1.12, &self.pal.sub, 1.5);
                }
                self.stroke_circle(acx, acy, av_r + 0.5, 1.0, &self.pal.track);
            } else {
                self.fill_rr(lr.0, lr.1, lr.2, lr.3, lr.3 * 0.5, &self.pal.red);
                self.text("登录", 14.5, 600, 1, 1, false, lr.0, lr.1, lr.2, lr.3, &self.pal.text);
            }
            // Official pin button + vertical separator before the caption buttons.
            let win_left = cw - WIN_BTN_COUNT as f32 * WIN_BTN_W;
            let sep_x = win_left - 30.0;
            self.fill_r(sep_x, (TOP_H - 20.0) * 0.5, 1.0, 20.0, &self.pal.track);
            let pcx = win_left - 15.0;
            let pcy = TOP_H * 0.5;
            let pr = pin_btn_rect(cw);
            let pin_hot = hover(model.mouse, pr);
            if pin_hot {
                self.fill_rr(pcx - 16.0, pcy - 16.0, 32.0, 32.0, 10.0, &self.pal.hover);
            }
            let pin_col = if pin_hot { &self.pal.text } else { &self.pal.sub };
            self.icon(&self.icons.pin, pcx - 10.0, pcy - 10.0, 20.0, pin_col, 1.5);
            self.draw_window_buttons(model, cw);
        }

        // ---- left nav (same #161823 chrome, official 128x40 selected pill) / immersive drawer
        if !full && !sp && (!model.immersive || model.nav_drawer_open) {
            if model.immersive {
                let (dx0, dy0, dw0, dh0) = drawer_rect(cw, ch);
                self.fill_r(dx0, dy0, dw0, dh0, &self.pal.bg0);
                self.fill_r(dx0 + dw0 - 1.0, dy0, 1.0, dh0, &self.pal.hairline);
            } else {
                // Left nav and bottom chrome extend to the window edge; 10px bottom margin
                // sits below the rounded stage.
                self.fill_r(0.0, TOP_H, NAV_W, (ch - TOP_H).max(1.0), &self.pal.bg0);
                self.fill_r(NAV_W, sy + sh, cw - NAV_W, (ch - (sy + sh)).max(0.0), &self.pal.bg0);
            }
            self.draw_nav_list(model, ch, 0.0, model.immersive);
        }

        // ---- right capsule (up/down): immersive floats at rail column; legacy sits in the right gutter
        if !full && model.browse_page == BROWSE_NONE {
            if !model.immersive {
                let gutter_w = cw - (sx + sw);
                if gutter_w > 0.5 {
                    self.fill_r(sx + sw, sy, gutter_w, sh, &self.pal.bg0);
                }
            }
            let img_nav = model.image_post.is_some();
            let compact_caps = img_nav || (model.immersive && model.comments_open);
            if !model.mine_open && (!model.comments_open || model.immersive) {
                if let Some((up, down)) = nav_capsule_rects(cw, ch, full, comments_open, img_nav, model.rail_item_level) {
                    let cx = up.0 + up.2 * 0.5;
                    if compact_caps {
                        // D17：图文页紧凑胶囊（半透明底 + 细描边，上下各一枚 chevron）。
                        let top = up.1;
                        let bot = down.1 + down.3;
                        let h = (bot - top).max(24.0);
                        let rad = 18.0f32;
                        self.fill_rr(cx - 18.0, top, 36.0, h, rad, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.26));
                        let edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.22);
                        let rr = d2d::D2D1_ROUNDED_RECT {
                            rect: d2dc::D2D_RECT_F { left: cx - 18.0 + 0.5, top: top + 0.5, right: cx + 18.0 - 0.5, bottom: top + h - 0.5 },
                            radiusX: rad, radiusY: rad,
                        };
                        let _ = self.ctx.DrawRoundedRectangle(&rr, &edge, 1.0, None);
                        let uh = up.1 + up.3 * 0.5;
                        let dh = down.1 + down.3 * 0.5;
                        let sz = (16.0 * (h / 86.0)).clamp(13.0, 18.0);
                        let uhot = hover(model.mouse, up);
                        let dhot = hover(model.mouse, down);
                        self.icon(&self.icons.chev_up, cx - sz * 0.5, uh - sz * 0.5, sz, if uhot { &self.pal.text } else { &self.pal.sub }, 1.8);
                        self.icon(&self.icons.chev_down, cx - sz * 0.5, dh - sz * 0.5, sz, if dhot { &self.pal.text } else { &self.pal.sub }, 1.8);
                    } else if model.immersive {
                        let cy = up.1 + 44.0; // pill center = boundary between up/down halves
                        let pill = solid(&self.ctx, 0.0, 0.0, 0.0, 0.34);
                        self.fill_rr(cx - 18.0, cy - 46.0, 36.0, 92.0, 18.0, &pill);
                        let uhot = hover(model.mouse, up);
                        let dhot = hover(model.mouse, (cx - 18.0, cy - 2.0, 36.0, 44.0));
                        self.icon(&self.icons.chev_up, cx - 11.0, cy - 36.0, 22.0, if uhot { &self.pal.text } else { &self.pal.sub }, 1.8);
                        self.icon(&self.icons.chev_down, cx - 11.0, cy + 14.0, 22.0, if dhot { &self.pal.text } else { &self.pal.sub }, 1.8);
                    } else {
                        let cy = up.1 + 40.0;
                        let pill = solid(&self.ctx, 1.0, 1.0, 1.0, 0.055);
                        self.fill_rr(cx - 18.0, cy - 40.0, 36.0, 80.0, 18.0, &pill);
                        self.icon(&self.icons.chev_up, cx - 11.0, cy - 31.0, 22.0, &self.pal.sub, 1.8);
                        self.icon(&self.icons.chev_down, cx - 11.0, cy + 9.0, 22.0, &self.pal.sub, 1.8);
                    }
                }
            }
        }

        // ---- stage rounded corners (skipped in official immersive layout: square edges)
        if !full && !model.immersive && model.browse_page == BROWSE_NONE {
            let r = 12.0f32;
            for i in 0..12 {
                let dy = i as f32 + 0.5;
                let cut = (r - (r * r - (r - dy) * (r - dy)).max(0.0).sqrt()).max(0.0);
                if cut > 0.01 {
                    let y = sy + i as f32;
                    self.fill_r(sx, y, cut, 1.0, &self.pal.bg0);
                    self.fill_r(sx + sw - cut, y, cut, 1.0, &self.pal.bg0);
                    let yb = sy + sh - 1.0 - i as f32;
                    self.fill_r(sx, yb, cut, 1.0, &self.pal.bg0);
                    self.fill_r(sx + sw - cut, yb, cut, 1.0, &self.pal.bg0);
                }
            }
        }

        // ---- stage bottom scrim + caption + rail
        if model.has_video && !model.mine_open && model.browse_page == BROWSE_NONE && overlay_kind(&model.overlay) == OverlayKind::None && !model.clear_screen && !(model.immersive && model.nav_drawer_open) {
            let _ = self.ctx.PushAxisAlignedClip(
                &d2dc::D2D_RECT_F { left: sx, top: sy, right: sx + sw, bottom: sy + sh },
                d2d::D2D1_ANTIALIAS_MODE_ALIASED,
            );
            // 1.0.18: 180px three-stop scrim (0 -> 0.18 -> 0.72) for caption readability
            self.pal.scrim.SetStartPoint(d2dc::D2D_POINT_2F { x: sx, y: (sy + sh - 180.0).max(sy) });
            self.pal.scrim.SetEndPoint(d2dc::D2D_POINT_2F { x: sx, y: sy + sh });
            let grad_rect = d2dc::D2D_RECT_F { left: sx, top: (sy + sh - 180.0).max(sy), right: sx + sw, bottom: sy + sh };
            let _ = self.ctx.FillRectangle(&grad_rect, &self.pal.scrim);

            // caption block bottom-left (left 20, raised above the progress bar)
            let dy = model.slide_dy;
            let imm = model.immersive;
            // 1:1 复刻（D17）：图文作品左下字幕区——作者行末尾带「图文」小徽标，贴控制条上方。
            let imode = model.image_post.is_some();
            let has_coll = !model.collection.is_empty();
            if !imode && has_coll {
                // 官方合集胶囊：位于详情块下方、进度条上方
                let (px, py, pw, ph) = collection_pill_rect(cw, ch, full, model.collection);
                let bg = solid(&self.ctx, 0.24, 0.24, 0.23, 0.86);
                self.fill_rr(px, py, pw, ph, 10.0, &bg);
                let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
                let icx = px + 18.0;
                let icy = py + ph * 0.5;
                // stacked-layers glyph
                for k in 0..2 {
                    let oy = k as f32 * 4.2 - 2.1;
                    let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: icx - 7.0, y: icy + oy }, d2dc::D2D_POINT_2F { x: icx, y: icy + oy - 4.4 }, &self.pal.text, 1.5, &st);
                    let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: icx, y: icy + oy - 4.4 }, d2dc::D2D_POINT_2F { x: icx + 7.0, y: icy + oy }, &self.pal.text, 1.5, &st);
                    let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: icx - 7.0, y: icy + oy }, d2dc::D2D_POINT_2F { x: icx, y: icy + oy + 4.4 }, &self.pal.text, 1.5, &st);
                    let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: icx, y: icy + oy + 4.4 }, d2dc::D2D_POINT_2F { x: icx + 7.0, y: icy + oy }, &self.pal.text, 1.5, &st);
                }
                self.text(model.collection, 13.0, 500, 0, 1, false, px + 34.0, py, (pw - 44.0).max(20.0), ph, &self.pal.text);
            }
            // v1.0.92：作者/时间（上）→ 正文（默认收起前 3 行，可点「展开 / 收起」切换）与黄色关键词 → 作者声明（下），随「视频详情文字」字号档位缩放。
            {
                let _fg_detail = font_scale_guard(font_level_scale(model.font_detail_level.min(2)));
                let lay = detail_caption_layout(
                    cw, ch, full, comments_open, imm,
                    model.title, model.declaration, model.collection, imode,
                    model.title_expanded,
                );
                let sc = font_scale();
                let astr = format!("@{}", model.author);
                self.text_shadow_strong(&astr, DETAIL_AUTHOR_SIZE, 700, 0, 1, false, lay.x, lay.author_y + dy, lay.cap_w, lay.author_h, &self.pal.text);
                if !model.author_meta.is_empty() {
                    let aw = self.measure_text_w(&astr, DETAIL_AUTHOR_SIZE, 700);
                    let meta = format!(" · {}", model.author_meta);
                    let mx = lay.x + aw + 1.0;
                    let meta_w = self.measure_text_w(&meta, DETAIL_META_SIZE, 400);
                    self.text_shadow_strong(&meta, DETAIL_META_SIZE, 400, 0, 1, false, mx, lay.author_y + dy + 1.0, (lay.cap_w - aw - 4.0).max(20.0), lay.author_h, &self.pal.sub);
                    if imode {
                        // 官方图文作品作者行末尾：「图文」半透明圆角小徽标 + 白字
                        let bw = 30.0 * sc;
                        let bh = 16.0 * sc;
                        let bx = mx + meta_w + 8.0 * sc;
                        let by = lay.author_y + dy + (lay.author_h - bh) * 0.5;
                        self.fill_rr(bx, by, bw, bh, 3.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.26));
                        self.text("图文", 10.5, 500, 1, 1, false, bx, by, bw, bh, &self.pal.text);
                    }
                }
                let hover_link = model.mouse.and_then(|(mx, my)| {
                    lay.links.iter().rev().find(|l| {
                        mx >= l.x - 2.0 && mx <= l.x + l.w + 2.0 && my >= l.y + dy - 2.0 && my <= l.y + l.h + dy
                    }).cloned()
                });
                for (li, line) in lay.lines.iter().enumerate() {
                    let ly = lay.desc_y + li as f32 * lay.desc_line_h + dy;
                    for run in &line.runs {
                        let col = if run.yellow { &self.pal.yellow } else { &self.pal.text };
                        self.text_shadow_strong(&run.text, DETAIL_DESC_SIZE, 500, 0, 1, false, lay.x + run.x, ly, run.w + 8.0, lay.desc_line_h, col);
                    }
                }
                if let Some(hl) = hover_link {
                    // 悬停黄色关键词：手型光标（hit_clickable）+ 下划线强调可点击。
                    self.fill_r(hl.x, hl.y + dy + hl.h - 2.0, hl.w, 1.5 * sc, &self.pal.yellow);
                }
                if let Some(tr) = lay.toggle {
                    // 「展开 / 收起」胶囊：紧贴最后一行正文右侧（或展开态另起一行），半透明深底白字保证亮画面可读。
                    let tx = tr.0;
                    let ty = tr.1 + dy;
                    let thot = model.mouse.map(|(mx, my)| mx >= tx && mx <= tx + tr.2 && my >= ty && my <= ty + tr.3).unwrap_or(false);
                    let pad_y = 3.0 * sc;
                    self.fill_rr(tx, ty + pad_y, tr.2, (tr.3 - pad_y * 2.0).max(12.0 * sc), (tr.3 - pad_y * 2.0) * 0.5, &solid(&self.ctx, 0.0, 0.0, 0.0, if thot { 0.62 } else { 0.42 }));
                    let label = if model.title_expanded { "收起" } else { "展开" };
                    self.text(label, DETAIL_DESC_SIZE, 600, 1, 1, false, tx, ty, tr.2, tr.3, &self.pal.text);
                }
                if !model.declaration.is_empty() {
                    let decl = format!("作者声明：{}", model.declaration);
                    let isz = 12.5 * sc;
                    let icy = lay.decl_y + dy + (lay.decl_h - isz) * 0.5;
                    self.icon(&self.icons.volume, lay.x, icy, isz, &self.pal.sub, 1.25);
                    let tx = lay.x + isz + 6.0 * sc;
                    self.text_shadow_strong(&decl, DETAIL_DECL_SIZE, 400, 0, 1, false, tx, lay.decl_y + dy, (lay.cap_w - (tx - lay.x)).max(20.0), lay.decl_h, &self.pal.sub);
                }
            }

            // ---- right rail (official bottom-anchored stack):
            // avatar+follow / heart / comment / star / share / 听抖音 / more
            let rail = if imode {
                image_rail_layout(cw, ch, full, comments_open, model.rail_item_level)
            } else {
                rail_layout(cw, ch, full, comments_open, model.rail_item_level)
            };
            let rs = rail.scale;
            let (acx, acy) = rail.avatar;
            let acy = acy + dy;
            // 1.1.12：图文页操作栏与视频页同尺寸（头像 23 / 关注徽标 11.2 / 图标 30 / 计数 16），随舞台缩放。
            let av_r = 23.0 * rs;
            self.draw_avatar(model.author_avatar, model.author, acx, acy, av_r);
            // follow badge: red plus, turns into white check on red once followed（圆心/半径与命中同一 rail_follow_badge）
            let (_, bcy_rel, _) = rail_follow_badge(&rail, false);
            let bcy = bcy_rel + dy;
            let br_r = 11.2 * rs;
            self.fill_circle(acx, bcy, br_r, &self.pal.red);
            if model.followed {
                let bs = 13.6 * rs;
                self.icon(&self.icons.check, acx - bs * 0.5, bcy - bs * 0.5, bs, &self.pal.text, 2.0);
            } else {
                let bs = 14.4 * rs;
                self.icon(&self.icons.plus, acx - bs * 0.5, bcy - bs * 0.5, bs, &self.pal.text, 2.3);
            }

            let rsize = 30.0 * rs;
            let heart_col = if model.liked { &self.pal.red } else { &self.pal.text };
            self.draw_rail_item_sized(rail.like.0, rail.like.1 + dy, rsize, &self.icons.heart, model.like_count, heart_col, false);
            if let Some((cx, cy)) = rail.comment {
                let cy = cy + dy;
                self.draw_rail_item_sized(cx, cy, rsize, &self.icons.bubble_fill, model.comment_count, &self.pal.text, false);
                let dots = &self.pal.bg0;
                let dk = rs;
                for k in [-1.0f32, 0.0, 1.0] {
                    self.fill_circle(cx + k * 4.9 * dk, cy - 1.4 * dk, 1.65 * dk, dots);
                }
            }
            let star_col = if model.collected { &self.pal.yellow } else { &self.pal.text };
            self.draw_rail_item_sized(rail.collect.0, rail.collect.1 + dy, rsize, &self.icons.star, model.collect_count, star_col, false);
            self.draw_rail_item_sized(rail.share.0, rail.share.1 + dy, rsize, &self.icons.share_fill, model.share_count, &self.pal.text, false);
            if !imode {
                // 听抖音: headphone glyph + caption below（图文作品页无此入口）
                let head_size = 30.0 * rs;
                self.draw_listen_icon(rail.listen.0, rail.listen.1 + dy, head_size);
                if !compact_chrome(cw) {
                    // 与计数同理：内部字号会乘 font_scale()，框高需容纳放大后的行高；中心仍锚定 listen_y + 35*rs。
                    let eff_fs = 14.5 * rs * font_scale();
                    let tw = (eff_fs * 6.0).max(100.0 * rs);
                    let th = (eff_fs * 1.7).max(24.0 * rs);
                    self.text_shadow("听抖音", 14.5 * rs, 500, 1, 1, false, rail.listen.0 - tw * 0.5, rail.listen.1 + dy + 35.0 * rs - th * 0.5, tw, th, &self.pal.text);
                }
            }
            // more (•••)
            let mk = rs;
            for k in [-1.0f32, 0.0, 1.0] {
                self.fill_circle(rail.more.0 + k * 6.2 * mk, rail.more.1 + dy, 1.8 * mk, &self.pal.text);
            }
            let _ = self.ctx.PopAxisAlignedClip();
        }

        // ---- comment panel (slides in from right; 1.0.12 official two-tab drawer)
        if comments_open && model.comments_t > 0.001 {
            let (px, py, pw, ph) = comment_panel_rect(cw, ch, full);
            let panel_right = px + pw;
            self.fill_r(px, py, pw, ph, &self.pal.panel);
            self.fill_r(px, py, 1.0, ph, &self.pal.hairline);
            let _ = self.ctx.PushAxisAlignedClip(
                &d2dc::D2D_RECT_F { left: px.max(0.0), top: py, right: panel_right.min(cw), bottom: py + ph },
                d2d::D2D1_ANTIALIAS_MODE_ALIASED,
            );
            // header: 评论 / TA的作品 / 相关推荐（P1-3；AI Tab 按产品口径不做）
            for i in 0..3usize {
                let tr = comment_tab_rect(cw, ch, full, i);
                let active = model.comment_tab as usize == i;
                let label = match i {
                    0 => "评论",
                    1 => "TA的作品",
                    _ => "相关推荐",
                };
                let col = if active { &self.pal.text } else { &self.pal.sub };
                self.text(label, 15.5, if active { 600 } else { 400 }, 1, 1, false, tr.0, tr.1, tr.2, tr.3, col);
                if active {
                    let lw = est_text_w(label, 15.5);
                    let uw = (lw + 2.0).clamp(22.0, tr.2 - 6.0);
                    let ux = tr.0 + (tr.2 - uw) * 0.5;
                    self.fill_rr(ux, py + COMMENT_HEADER - 5.0, uw, 3.0, 1.5, &self.pal.red);
                }
            }
            let cr = comment_close_rect(cw, ch, full);
            if hover(model.mouse, cr) {
                self.fill_rr(cr.0, cr.1, cr.2, cr.3, 8.0, &self.pal.hover);
            }
            self.icon(&self.icons.close, cr.0 + 8.0, cr.1 + 8.0, 16.0, &self.pal.sub, 1.5);
            self.fill_r(px, py + COMMENT_HEADER - 1.0, pw, 1.0, &self.pal.hairline);

            let list_top = py + COMMENT_HEADER;
            let list_bottom = py + ph - COMMENT_BOTTOM;
            let view_h = (list_bottom - list_top).max(1.0);
            let in_rect = |r: (f32, f32, f32, f32)| {
                model
                    .mouse
                    .map(|(mx, my)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3)
                    .unwrap_or(false)
            };
if model.comment_tab == 1 || model.comment_tab == 2 {
                // ---- P1-3：TA的作品 / 相关推荐（共享分栏头部与 3 列 3:4 封面网格）
                let is_rel_tab = model.comment_tab == 2;
                let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
                let _ = self.ctx.PushAxisAlignedClip(
                    &d2dc::D2D_RECT_F { left: px.max(0.0), top: list_top, right: panel_right.min(cw), bottom: list_bottom },
                    d2d::D2D1_ANTIALIAS_MODE_ALIASED,
                );
                if is_rel_tab {
                    self.text("相关推荐", 15.0, 600, 0, 1, false, px + 16.0, list_top + 12.0, pw - 32.0, 24.0, &self.pal.text);
                    self.text("根据当前作品为你推荐", 12.0, 400, 0, 1, false, px + 16.0, list_top + 38.0, pw - 32.0, 20.0, &self.pal.weak);
                } else {
                {
                    let aname = if !model.author_info_nick.is_empty() { model.author_info_nick } else { model.author };
                    let nx0 = px + 16.0;
                    let max_name_w = (pw - 32.0 - 92.0).max(60.0);
                    let nshow = fit_text(&format!("@{}", aname), max_name_w - 12.0, 16.0);
                    self.text(&nshow, 16.0, 600, 0, 1, false, nx0, list_top + 8.0, max_name_w, 24.0, &self.pal.text);
                    let chx = nx0 + est_text_w(&nshow, 16.0).min(max_name_w - 12.0) + 3.0;
                    let chy = list_top + 20.5;
                    let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: chx, y: chy - 4.0 }, d2dc::D2D_POINT_2F { x: chx + 3.5, y: chy }, &self.pal.sub, 1.5, &st);
                    let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: chx + 3.5, y: chy }, d2dc::D2D_POINT_2F { x: chx, y: chy + 4.0 }, &self.pal.sub, 1.5, &st);
                    if model.author_info_fans > 0 || model.author_info_likes > 0 {
                        let stat = format!("{}粉丝 | {}获赞", fmt_count(model.author_info_fans), fmt_count(model.author_info_likes));
                        self.text(&stat, 12.0, 400, 0, 1, false, nx0, list_top + 36.0, pw - 110.0, 18.0, &self.pal.weak);
                    }
                    let fr = author_follow_rect(cw, ch, full);
                    let fhot = in_rect(fr);
                    if model.followed {
                        self.fill_rr(fr.0, fr.1, fr.2, fr.3, 16.0, &solid(&self.ctx, 1.0, 1.0, 1.0, if fhot { 0.16 } else { 0.10 }));
                        self.text("已关注", 13.0, 500, 1, 1, false, fr.0, fr.1, fr.2, fr.3, &self.pal.sub);
                    } else {
                        let rf = if fhot { 1.0 } else { 0.996 };
                        let gf = if fhot { 0.30 } else { 0.173 };
                        let bf = if fhot { 0.42 } else { 0.333 };
                        self.fill_rr(fr.0, fr.1, fr.2, fr.3, 16.0, &solid(&self.ctx, rf, gf, bf, 1.0));
                        self.text("+ 关注", 13.0, 600, 1, 1, false, fr.0, fr.1, fr.2, fr.3, &self.pal.text);
                    }
                }
                }
                let grid_top = list_top + AUTHOR_HEADER_H;
                // v1.0.87 U12：作者头部内的子页签（作品 / 喜欢 / 合集 / 关注 / 粉丝）；进入合集后换成「‹ 返回 · 合集名」。
                // P1-3：子页签上方新增作者合集胶囊（点击展开/收起合集剧集面板）；相关推荐 Tab 不显示子页签。
                if !is_rel_tab {
                    if !model.author_collection_name.is_empty() {
                        let cr = author_collection_capsule_rect(cw, ch, full);
                        let ctoggled = model.author_collection_open;
                        let chot = in_rect(cr);
                        let cbg = if ctoggled {
                            solid(&self.ctx, 0.99, 0.17, 0.33, 0.20)
                        } else {
                            solid(&self.ctx, 1.0, 1.0, 1.0, if chot { 0.16 } else { 0.08 })
                        };
                        self.fill_rr(cr.0, cr.1, cr.2, cr.3, 14.0, &cbg);
                        // 叠层合集图标
                        let ix = cr.0 + 12.0;
                        let iy = cr.1 + 8.0;
                        let icol = if ctoggled { &self.pal.red } else { &self.pal.text };
                        self.fill_rr(ix, iy + 6.0, 12.0, 3.0, 1.5, &icol);
                        self.fill_rr(ix + 2.0, iy + 2.0, 8.0, 3.0, 1.5, &icol);
                        self.fill_rr(ix + 4.0, iy, 4.0, 2.0, 1.0, &icol);
                        let cname = fit_text(&format!("合集 · {}", model.author_collection_name), cr.2 - 48.0, 12.5);
                        self.text(&cname, 12.5, 500, 0, 1, false, cr.0 + 30.0, cr.1, cr.2 - 44.0, cr.3, &self.pal.text);
                        let cvx = cr.0 + cr.2 - 20.0;
                        let cvy = cr.1 + cr.3 * 0.5;
                        if ctoggled {
                            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cvx, y: cvy + 3.0 }, d2dc::D2D_POINT_2F { x: cvx + 4.0, y: cvy - 2.0 }, &self.pal.sub, 1.5, &st);
                            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cvx + 4.0, y: cvy - 2.0 }, d2dc::D2D_POINT_2F { x: cvx + 8.0, y: cvy + 3.0 }, &self.pal.sub, 1.5, &st);
                        } else {
                            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cvx, y: cvy - 3.0 }, d2dc::D2D_POINT_2F { x: cvx + 4.0, y: cvy + 2.0 }, &self.pal.sub, 1.5, &st);
                            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cvx + 4.0, y: cvy + 2.0 }, d2dc::D2D_POINT_2F { x: cvx + 8.0, y: cvy - 3.0 }, &self.pal.sub, 1.5, &st);
                        }
                    }
                    if let Some(mname) = model.author_mix_open {
                        let r0 = author_subtab_rect(cw, ch, full, 0);
                        let bw = r0.2 * 2.0;
                        let hot = in_rect((r0.0, r0.1, bw, r0.3));
                        let col = if hot { &self.pal.text } else { &self.pal.sub };
                        let cy = r0.1 + r0.3 * 0.5;
                        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: r0.0 + 8.0, y: cy - 4.5 }, d2dc::D2D_POINT_2F { x: r0.0 + 3.5, y: cy }, col, 1.6, &st);
                        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: r0.0 + 3.5, y: cy }, d2dc::D2D_POINT_2F { x: r0.0 + 8.0, y: cy + 4.5 }, col, 1.6, &st);
                        let label = fit_text(&format!("返回 · {}", mname), bw - 18.0, 13.0);
                        self.text(&label, 13.0, 500, 0, 1, false, r0.0 + 14.0, r0.1, bw - 18.0, r0.3, col);
                    } else {
                        for i in 0..AUTHOR_SUBTAB_N {
                            let r = author_subtab_rect(cw, ch, full, i);
                            let active = model.author_subtab as usize == i;
                            let hot = in_rect(r);
                            let col = if active { &self.pal.text } else if hot { &self.pal.sub } else { &self.pal.weak };
                            self.text(AUTHOR_SUBTABS[i], 13.5, if active { 600 } else { 400 }, 1, 1, false, r.0, r.1, r.2, r.3, col);
                            if active {
                                let uw = 22.0f32.min(r.2 - 10.0);
                                self.fill_rr(r.0 + (r.2 - uw) * 0.5, r.1 + r.3 - 7.0, uw, 2.5, 1.25, &self.pal.red);
                            }
                        }
                    }
                }
                let _ = self.ctx.PushAxisAlignedClip(
                    &d2dc::D2D_RECT_F { left: px.max(0.0), top: grid_top, right: panel_right.min(cw), bottom: list_bottom },
                    d2d::D2D1_ANTIALIAS_MODE_ALIASED,
                );
                let mode_mixlist = !is_rel_tab && model.author_subtab == 2 && model.author_mix_open.is_none();
                let mode_users = !is_rel_tab && model.author_subtab >= 3 && model.author_mix_open.is_none();
                let works: &[MineItemUi] = if is_rel_tab { model.author_related_works } else { model.author_works };
                let works_loading = if is_rel_tab { model.author_related_loading } else { model.author_works_loading };
                let works_error = if is_rel_tab { model.author_related_error } else { model.author_works_error };
                let works_has_more = if is_rel_tab { model.author_related_has_more } else { model.author_works_has_more };
                let scroll = model.author_works_scroll;
                let total_h: f32;
                if mode_mixlist {
                    // ---- 合集列表：封面 + 合集名 + 集数/播放量，点击进入合集网格
                    if model.author_mixes.is_empty() {
                        if model.author_mixes_error.is_some() && !model.author_mixes_loading {
                            let msg = fit_text(model.author_mixes_error.unwrap_or("合集加载失败"), pw - 48.0, 13.0);
                            self.icon(&self.icons.image, px + pw * 0.5 - 14.0, grid_top + 70.0, 28.0, &self.pal.weak, 1.4);
                            self.text(&msg, 13.0, 400, 1, 1, false, px + 16.0, grid_top + 108.0, pw - 32.0, 24.0, &self.pal.sub);
                            self.text("点击空白处重试", 11.5, 400, 1, 1, false, px + 16.0, grid_top + 134.0, pw - 32.0, 20.0, &self.pal.weak);
                        } else if model.author_mixes_loading {
                            for i in 0..4usize {
                                let r = author_mix_row_rect(cw, ch, full, i, 0.0);
                                self.fill_rr(r.0, r.1, r.2, r.3, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.055));
                            }
                        } else {
                            self.icon(&self.icons.image, px + pw * 0.5 - 16.0, grid_top + 72.0, 32.0, &self.pal.weak, 1.4);
                            self.text("TA 还没有创建合集", 13.0, 400, 1, 1, false, px + 16.0, grid_top + 116.0, pw - 32.0, 24.0, &self.pal.weak);
                        }
                    }
                    for (i, m) in model.author_mixes.iter().enumerate() {
                        let r = author_mix_row_rect(cw, ch, full, i, scroll);
                        if r.1 + r.3 < grid_top || r.1 > list_bottom {
                            continue;
                        }
                        let hot = in_rect(r);
                        self.fill_rr(r.0, r.1, r.2, r.3, 8.0, if hot { &self.pal.hover } else { &self.pal.input });
                        let chh = r.3 - 8.0;
                        let cwd = chh * 0.75;
                        self.fill_rr(r.0 + 4.0, r.1 + 4.0, cwd, chh, 6.0, &self.pal.pill);
                        self.draw_image_rect(m.cover, r.0 + 4.0, r.1 + 4.0, cwd, chh);
                        let tx = r.0 + cwd + 16.0;
                        let tw = (r.0 + r.2 - tx - 26.0).max(30.0);
                        let nm = fit_text(m.name, tw, 14.5);
                        self.text(&nm, 14.5, 600, 0, 1, false, tx, r.1 + 8.0, tw, 24.0, &self.pal.text);
                        let meta = if m.episodes > 0 {
                            format!("共 {} 集 · 播放 {}", m.episodes, fmt_count(m.play))
                        } else {
                            format!("播放 {}", fmt_count(m.play))
                        };
                        self.text(&meta, 12.0, 400, 0, 1, false, tx, r.1 + 36.0, tw, 18.0, &self.pal.weak);
                        let cx = r.0 + r.2 - 14.0;
                        let cy = r.1 + r.3 * 0.5;
                        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cx - 2.5, y: cy - 4.5 }, d2dc::D2D_POINT_2F { x: cx + 2.0, y: cy }, &self.pal.weak, 1.5, &st);
                        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cx + 2.0, y: cy }, d2dc::D2D_POINT_2F { x: cx - 2.5, y: cy + 4.5 }, &self.pal.weak, 1.5, &st);
                    }
                    if model.author_mixes_loading && !model.author_mixes.is_empty() {
                        self.text("加载中…", 12.0, 400, 1, 1, false, px, list_bottom - 24.0, pw, 20.0, &self.pal.weak);
                    } else if model.author_mixes_has_more && !model.author_mixes.is_empty() {
                        self.text("点击加载更多", 11.5, 400, 1, 1, false, px, list_bottom - 24.0, pw, 20.0, &self.pal.weak);
                    }
                    total_h = author_mix_total_h(model.author_mixes.len());
                } else if mode_users {
                    // ---- 关注 / 粉丝列表：头像 + 昵称（+ 认证）+ 副标题，点击进入该用户主页
                    if model.author_users.is_empty() {
                        if model.author_users_error.is_some() && !model.author_users_loading {
                            let msg = fit_text(model.author_users_error.unwrap_or("列表加载失败"), pw - 48.0, 13.0);
                            self.icon(&self.icons.person, px + pw * 0.5 - 14.0, grid_top + 70.0, 28.0, &self.pal.weak, 1.4);
                            self.text(&msg, 13.0, 500, 1, 1, false, px + 16.0, grid_top + 106.0, pw - 32.0, 24.0, &self.pal.sub);
                            self.text("点击空白处重试", 11.5, 400, 1, 1, false, px + 16.0, grid_top + 132.0, pw - 32.0, 20.0, &self.pal.weak);
                        } else if model.author_users_loading {
                            for i in 0..6usize {
                                let r = author_user_row_rect(cw, ch, full, i, 0.0);
                                self.fill_rr(r.0, r.1, r.2, r.3, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.055));
                            }
                        } else {
                            let msg = if model.author_subtab == 3 { "TA 还没有关注任何人" } else { "TA 还没有粉丝" };
                            self.icon(&self.icons.person, px + pw * 0.5 - 16.0, grid_top + 72.0, 32.0, &self.pal.weak, 1.4);
                            self.text(msg, 13.0, 400, 1, 1, false, px + 16.0, grid_top + 116.0, pw - 32.0, 24.0, &self.pal.weak);
                        }
                    }
                    for (i, u) in model.author_users.iter().enumerate() {
                        let r = author_user_row_rect(cw, ch, full, i, scroll);
                        if r.1 + r.3 < grid_top || r.1 > list_bottom {
                            continue;
                        }
                        if in_rect(r) {
                            self.fill_rr(r.0, r.1, r.2, r.3, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.06));
                        }
                        let cx = r.0 + 28.0;
                        let cy = r.1 + r.3 * 0.5;
                        self.fill_circle(cx, cy, 19.0, &self.pal.pill);
                        if !(u.avatar.is_empty() || self.draw_avatar_url(u.avatar, cx, cy, 17.0)) {
                            self.icon(&self.icons.person, cx - 8.0, cy - 8.0, 16.0, &self.pal.sub, 1.5);
                        }
                        let has_sec = !u.secondary.is_empty();
                        let name_y = if has_sec { r.1 + 4.0 } else { r.1 };
                        let name_h = if has_sec { 22.0 } else { r.3 };
                        let nm = fit_text(u.nickname, r.2 - 78.0, 14.0);
                        self.text(&nm, 14.0, 400, 0, 1, false, r.0 + 56.0, name_y, r.2 - 66.0, name_h, &self.pal.text);
                        if u.verify != 0 {
                            let vcol = if u.verify == 1 { solid(&self.ctx, 0.20, 0.56, 0.98, 1.0) } else { solid(&self.ctx, 0.98, 0.72, 0.18, 1.0) };
                            let vx = r.0 + 60.0 + est_text_w(&nm, 14.0).min(r.2 - 96.0);
                            self.fill_circle(vx + 6.0, name_y + name_h * 0.5, 4.6, &vcol);
                            self.text("V", 7.0, 700, 1, 1, false, vx, name_y + name_h * 0.5 - 6.0, 12.0, 12.0, &self.pal.text);
                        }
                        if has_sec {
                            let sec = fit_text(u.secondary, r.2 - 76.0, 11.0);
                            self.text(&sec, 11.0, 400, 0, 1, false, r.0 + 56.0, r.1 + 24.0, r.2 - 66.0, 20.0, &self.pal.weak);
                        }
                        let cx2 = r.0 + r.2 - 14.0;
                        let cy2 = r.1 + r.3 * 0.5;
                        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cx2 - 2.5, y: cy2 - 4.5 }, d2dc::D2D_POINT_2F { x: cx2 + 2.0, y: cy2 }, &self.pal.weak, 1.5, &st);
                        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: cx2 + 2.0, y: cy2 }, d2dc::D2D_POINT_2F { x: cx2 - 2.5, y: cy2 + 4.5 }, &self.pal.weak, 1.5, &st);
                    }
                    if model.author_users_loading && !model.author_users.is_empty() {
                        self.text("加载中…", 12.0, 400, 1, 1, false, px, list_bottom - 24.0, pw, 20.0, &self.pal.weak);
                    } else if model.author_users_has_more && !model.author_users.is_empty() {
                        self.text("点击加载更多", 11.5, 400, 1, 1, false, px, list_bottom - 24.0, pw, 20.0, &self.pal.weak);
                    }
                    total_h = author_user_total_h(model.author_users.len());
                } else {
                if works.is_empty() {
                    if works_error.is_some() && !works_loading {
                        let (ex, ey, ew, eh) = author_retry_rect(cw, ch, full);
                        self.icon(&self.icons.image, px + pw * 0.5 - 14.0, ey - 54.0, 28.0, &self.pal.weak, 1.4);
                        let err_txt = if is_rel_tab { "相关推荐加载失败" } else if model.author_subtab == 1 { "喜欢列表加载失败" } else if model.author_subtab == 2 { "合集加载失败" } else { "TA 的作品加载失败" };
                        self.text(err_txt, 13.5, 500, 1, 1, false, px + 16.0, ey - 22.0, pw - 32.0, 24.0, &self.pal.sub);
                        let hot_r = in_rect((ex, ey, ew, eh));
                        self.fill_rr(ex, ey, ew, eh, eh * 0.5, if hot_r { &self.pal.pill } else { &self.pal.input });
                        self.text("点击重试", 12.5, 500, 1, 1, false, ex, ey, ew, eh, &self.pal.text);
                    } else if works_loading {
                        // 9 卡骨架（3 列 3:4）
                        for i in 0..9usize {
                            let (rx, ry, rw, rh) = author_grid_card_rect(cw, ch, full, i, 0.0);
                            let sk = solid(&self.ctx, 1.0, 1.0, 1.0, 0.055);
                            self.fill_rr(rx, ry, rw, rh, 8.0, &sk);
                        }
                    } else {
                        // v1.0.87 U12：喜欢 / 合集内空态与作品空态区分文案。
                        let (eicon, etxt) = if is_rel_tab {
                            (&self.icons.image, "暂无相关推荐")
                        } else if model.author_subtab == 1 {
                            (&self.icons.heart, "TA 还没有公开喜欢内容")
                        } else if model.author_subtab == 2 {
                            (&self.icons.image, "合集里还没有作品")
                        } else {
                            (&self.icons.play, "TA 还没有发布作品")
                        };
                        self.icon(eicon, px + pw * 0.5 - 17.0, grid_top + 74.0, 34.0, &self.pal.weak, 1.5);
                        self.text(etxt, 13.0, 400, 1, 1, false, px + 16.0, grid_top + 120.0, pw - 32.0, 24.0, &self.pal.weak);
                    }
                }
                total_h = author_grid_total_h(cw, ch, full, works.len());
                for (i, it) in works.iter().enumerate() {
                    let (rx, ry, rw, cover_h) = author_grid_card_rect(cw, ch, full, i, scroll);
                    if ry + cover_h < grid_top || ry > list_bottom {
                        continue;
                    }
                    let hovered = in_rect((rx, ry, rw, cover_h));
                    let playing = !model.current_aweme_id.is_empty() && model.current_aweme_id == it.aweme_id;
                    self.fill_rr(rx, ry, rw, cover_h, 8.0, &self.pal.input);
                    self.draw_image_rect(&it.cover, rx, ry, rw, cover_h);
                    if playing {
                        // 当前播放项：半透明黑遮罩 + 竖条波形 + 「播放中」
                        self.fill_rr(rx, ry, rw, cover_h, 8.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.46));
                        let pcx = rx + rw * 0.5;
                        let pcy = ry + cover_h * 0.5 - 8.0;
                        for k in 0..4usize {
                            let ph = ((model.anim_s * 5.0 + k as f32 * 1.9).sin().abs() * 6.0 + 5.0).min(14.0);
                            self.fill_rr(pcx - 11.0 + k as f32 * 6.0, pcy - ph * 0.5, 3.0, ph, 1.5, &self.pal.text);
                        }
                        self.text("播放中", 11.5, 500, 1, 1, false, rx, pcy + 12.0, rw, 18.0, &self.pal.text);
                    } else if hovered {
                        self.fill_rr(rx, ry, rw, cover_h, 8.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.34));
                        let pcx = rx + rw * 0.5;
                        let pcy = ry + cover_h * 0.5;
                        self.fill_circle(pcx, pcy, 20.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.96));
                        self.icon_fill(&self.icons.play, pcx - 7.5, pcy - 9.0, 20.0, &self.pal.red);
                    }
                    // 置顶（左上黄底黑字）
                    if it.pinned {
                        self.fill_rr(rx + 4.0, ry + 4.0, 30.0, 16.0, 4.0, &solid(&self.ctx, 1.0, 0.86, 0.25, 1.0));
                        self.text("置顶", 10.0, 600, 1, 1, false, rx + 4.0, ry + 4.0, 30.0, 16.0, &solid(&self.ctx, 0.1, 0.08, 0.02, 1.0));
                    }
                    // 图文（右上小图标）
                    if it.is_images {
                        self.icon(&self.icons.image, rx + rw - 20.0, ry + 6.0, 14.0, &self.pal.text, 1.4);
                    }
                    // 左下 ♡ + 点赞数
                    let ds = fmt_count(it.digg);
                    self.icon(&self.icons.heart, rx + 6.0, ry + cover_h - 20.0, 13.0, &self.pal.text, 1.3);
                    self.text_shadow(&ds, 11.5, 500, 0, 1, false, rx + 22.0, ry + cover_h - 23.0, rw - 28.0, 18.0, &self.pal.text);
                }
                if works_loading && !works.is_empty() {
                    self.text("加载中…", 12.0, 400, 1, 1, false, px, list_bottom - 24.0, pw, 20.0, &self.pal.weak);
                } else if works_has_more && !works.is_empty() {
                    let mh = author_grid_total_h(cw, ch, full, works.len());
                    // v1.0.89：页脚区居中显示，不再压到封面上；文案按 Cero 要求改为「继续下滑加载更多作品」。
                    let my = (list_top + mh - scroll - 36.0).max(grid_top);
                    self.text("继续下滑加载更多作品", 11.5, 400, 1, 1, false, px, my, pw, 20.0, &self.pal.weak);
                }
                }
                let _ = self.ctx.PopAxisAlignedClip();
                let _ = self.ctx.PopAxisAlignedClip();
                // grid scrollbar
                if total_h > view_h {
                    let max_s = total_h - view_h;
                    let track_x = px + pw - 6.0;
                    let thumb_h = (view_h * view_h / total_h).max(24.0);
                    let thumb_y = grid_top + (view_h - thumb_h) * (scroll / max_s).clamp(0.0, 1.0);
                    self.fill_rr(track_x, grid_top + 4.0, 3.0, (list_bottom - grid_top - 8.0).max(1.0), 1.5, &self.pal.hairline);
                    self.fill_rr(track_x, thumb_y, 3.0, thumb_h, 1.5, &self.pal.weak);
                }
                // P1-3：合集胶囊展开面板（覆盖子页签与网格上部；命中优先于网格）
                if !is_rel_tab && model.author_collection_open {
                    let (cpx, cpy, cpw, cph) = author_collection_panel_rect(cw, ch, full);
                    self.fill_rr(cpx + 2.0, cpy + 4.0, cpw, cph, 12.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.35));
                    self.fill_rr(cpx, cpy, cpw, cph, 12.0, &self.pal.panel);
                    self.fill_rr(cpx, cpy, cpw, 1.0, 0.5, &self.pal.hairline);
                    let _ = self.ctx.PushAxisAlignedClip(
                        &d2dc::D2D_RECT_F { left: cpx, top: cpy, right: cpx + cpw, bottom: cpy + cph },
                        d2d::D2D1_ANTIALIAS_MODE_ALIASED,
                    );
                    let hdr = if model.author_collection_loading {
                        format!("合集 · {} · 加载中…", model.author_collection_name)
                    } else if model.author_collection_rows.is_empty() {
                        format!("合集 · {}", model.author_collection_name)
                    } else {
                        format!("合集 · {} · {} 集", model.author_collection_name, model.author_collection_rows.len())
                    };
                    let hdr_fit = fit_text(&hdr, cpw - 24.0, 12.5);
                    self.text(&hdr_fit, 12.5, 600, 0, 1, false, cpx + 12.0, cpy + 10.0, cpw - 24.0, 22.0, &self.pal.sub);
                    self.fill_r(cpx + 8.0, cpy + 38.0, cpw - 16.0, 1.0, &self.pal.hairline);
                    if model.author_collection_rows.is_empty() {
                        let msg = if let Some(e) = model.author_collection_error {
                            e
                        } else if model.author_collection_loading {
                            "加载合集剧集中…"
                        } else {
                            "该合集暂无剧集"
                        };
                        let mfit = fit_text(msg, cpw - 24.0, 12.5);
                        self.text(&mfit, 12.5, 400, 1, 1, false, cpx + 12.0, cpy + 56.0, cpw - 24.0, 22.0, &self.pal.weak);
                    }
                    for (i, row) in model.author_collection_rows.iter().enumerate() {
                        let rr = author_collection_row_rect(cw, ch, full, i);
                        if rr.1 + rr.3 > cpy + cph {
                            break;
                        }
                        let rhot = in_rect(rr);
                        if row.cur {
                            self.fill_rr(rr.0, rr.1, rr.2, rr.3, 8.0, &solid(&self.ctx, 0.99, 0.17, 0.33, 0.18));
                        } else if rhot {
                            self.fill_rr(rr.0, rr.1, rr.2, rr.3, 8.0, &self.pal.hover);
                        }
                        let epx = rr.0 + 8.0;
                        let epcol = if row.cur { &self.pal.red } else { &self.pal.weak };
                        let eplab = if row.ep > 0 { format!("{:02}", row.ep) } else { "—".to_string() };
                        self.text(&eplab, 11.5, 600, 1, 1, false, epx, rr.1, 26.0, rr.3, epcol);
                        let tshow = fit_text(&row.title, rr.2 - 78.0, 13.0);
                        self.text(&tshow, 13.0, if row.cur { 600 } else { 400 }, 0, 1, false, epx + 32.0, rr.1, rr.2 - 78.0, rr.3, &self.pal.text);
                        if row.cur {
                            self.text("播放中", 10.5, 500, 1, 1, false, rr.0 + rr.2 - 48.0, rr.1, 44.0, rr.3, &self.pal.red);
                        } else if rhot {
                            let cx = rr.0 + rr.2 - 20.0;
                            let cy = rr.1 + rr.3 * 0.5;
                            self.icon_fill(&self.icons.play, cx - 6.0, cy - 7.0, 16.0, &self.pal.text);
                        }
                    }
                    let _ = self.ctx.PopAxisAlignedClip();
                }
            } else {
                // ---- 评论 tab: fixed "大家都在搜" + "全部评论(N)" header
                // v1.0.89：评论字号档位作用域（仅覆盖评论列表/回复内容；离开本块自动恢复 UI 档）
                let _fsg = font_scope(model.font_comment_level);
                let _cav = comment_avatar_scope(model.comment_avatar_level);
                let sc = font_scale();
                if let Some(kr) = comment_tab_search_kw_rect(cw, ch, full, model.comment_search_kw) {
                    let sr = comment_tab_search_rect(cw, ch, full);
                    // 1.0.32: 无底框、无左右装饰符号，整体直接融入面板背景；仅关键词可点击。
                    let kw_hover = in_rect(kr);
                    self.text("大家都在搜：", 12.0, 400, 0, 1, false, sr.0, sr.1, 72.0, sr.3, &self.pal.sub);
                    let kw_col = if kw_hover { solid(&self.ctx, 1.0, 0.86, 0.45, 1.0) } else { solid(&self.ctx, 1.0, 0.78, 0.29, 1.0) };
                    let kw_show = fit_text(model.comment_search_kw, (sr.0 + sr.2 - kr.0).max(1.0), 12.5);
                    self.text(&kw_show, 12.5, 500, 0, 1, false, kr.0, sr.1, sr.0 + sr.2 - kr.0, sr.3, &kw_col);
                }
                let count_y = py + COMMENT_HEADER + 34.0;
                let head = format!("全部评论({})", model.comment_total);
                self.text(&head, 15.0, 600, 0, 1, false, px + 16.0, count_y, (pw - 142.0).max(40.0), 30.0, &self.pal.text);
                let sort_r = comment_tab_sort_rect(cw, ch, full);
                let sort_hover = in_rect(sort_r);
                let sort_open = model.comment_sort_menu_open;
                let sort_bg = solid(&self.ctx, 1.0, 1.0, 1.0, if sort_open { 0.14 } else if sort_hover { 0.11 } else { 0.06 });
                self.fill_rr(sort_r.0, sort_r.1, sort_r.2, sort_r.3, 6.0, &sort_bg);
                let sort_edge = solid(&self.ctx, 1.0, 1.0, 1.0, if sort_open { 0.28 } else { 0.10 });
                let sort_rr = d2d::D2D1_ROUNDED_RECT {
                    rect: d2dc::D2D_RECT_F { left: sort_r.0 + 0.5, top: sort_r.1 + 0.5, right: sort_r.0 + sort_r.2 - 0.5, bottom: sort_r.1 + sort_r.3 - 0.5 },
                    radiusX: 5.5,
                    radiusY: 5.5,
                };
                let _ = self.ctx.DrawRoundedRectangle(&sort_rr, &sort_edge, 1.0, None);
                let sort_idx = (model.comment_sort as usize).min(COMMENT_SORT_LABELS.len() - 1);
                self.text(COMMENT_SORT_LABELS[sort_idx], 12.5, 500, 0, 1, false, sort_r.0 + 10.0, sort_r.1, sort_r.2 - 28.0, sort_r.3, &self.pal.text);
                self.icon(&self.icons.chev_down, sort_r.0 + sort_r.2 - 22.0, sort_r.1 + 7.5, 13.0, &self.pal.sub, 1.4);

                let rows_top = list_top + COMMENT_TAB_TOP_H;
                let _ = self.ctx.PushAxisAlignedClip(
                    &d2dc::D2D_RECT_F { left: px.max(0.0), top: rows_top, right: panel_right.min(cw), bottom: list_bottom },
                    d2d::D2D1_ANTIALIAS_MODE_ALIASED,
                );
                if model.comments.is_empty() {
                    let list_h = (list_bottom - rows_top).max(1.0);
                    if model.comments_loading_more {
                        // 1.0.18: 4-row skeleton for first-page comment loading
                        for i in 0..4usize {
                            let ry = rows_top + 14.0 + i as f32 * 96.0;
                            let sk = solid(&self.ctx, 1.0, 1.0, 1.0, 0.055);
                            let sk2 = solid(&self.ctx, 1.0, 1.0, 1.0, 0.032);
                            self.fill_circle(px + 35.0, ry + 19.0, 19.0, &sk);
                            self.fill_rr(px + 64.0, ry + 6.0, 76.0, 11.0, 5.0, &sk);
                            self.fill_rr(px + 64.0, ry + 28.0, (pw - 96.0) * 0.86, 11.0, 5.0, &sk);
                            self.fill_rr(px + 64.0, ry + 46.0, (pw - 96.0) * 0.58, 11.0, 5.0, &sk);
                            self.fill_rr(px + 64.0, ry + 68.0, 108.0, 9.0, 4.0, &sk2);
                        }
                    } else if model.comment_error.is_some() {
                        let (rx, ry, rw, rh) = comment_retry_rect(cw, ch, full);
                        self.icon(&self.icons.comment, px + pw * 0.5 - 16.0, ry - 62.0, 32.0, &self.pal.weak, 1.4);
                        self.text("评论加载失败", 14.0, 500, 1, 1, false, px + 16.0, ry - 24.0, pw - 32.0, 24.0, &self.pal.sub);
                        let hot_r = in_rect((rx, ry, rw, rh));
                        self.fill_rr(rx, ry, rw, rh, rh * 0.5, if hot_r { &self.pal.pill } else { &self.pal.input });
                        self.text("点击重试", 12.5, 500, 1, 1, false, rx, ry, rw, rh, &self.pal.text);
                    } else if list_h > 40.0 {
                        self.icon(&self.icons.comment, px + pw * 0.5 - 16.0, rows_top + 62.0, 32.0, &self.pal.weak, 1.4);
                        self.text("还没有评论，来抢沙发吧", 13.0, 400, 1, 1, false, px + 16.0, rows_top + 110.0, pw - 32.0, 24.0, &self.pal.weak);
                    }
                }
                let lay = comment_list_layout(model.comments, pw);
                let scroll = model.comments_scroll;
                let content_w = comment_main_content_w(pw);
                let nx = comment_main_nx(px);
                for row in &lay.rows {
                    let ry = rows_top - scroll + row.y;
                    if ry + row.h < rows_top {
                        continue;
                    }
                    if ry > list_bottom {
                        break;
                    }
                    let c = &model.comments[row.idx];
                    // avatar：直径随 comment_avatar_level 缩放，左缘固定 px+16，中心对齐昵称行
                    let acx = px + c_main_avatar_x_off();
                    let acy = ry + (8.0 + 10.0) * sc;
                    self.draw_avatar(&c.avatar, &c.user, acx, acy, c_main_avatar_r());
                    // username + badge
                    let uname_max_w = (content_w - 56.0).max(40.0);
                    let (uname_show, uname_w) = comment_fit_text(&c.user, COMMENT_NICK_FONT, uname_max_w);
                    self.text(&uname_show, COMMENT_NICK_FONT, 400, 0, 1, false, nx, ry + 8.0 * sc, (uname_w + 2.0).min(content_w), 20.0 * sc, &self.pal.sub);
                    let badge_x = nx + uname_w + 7.0;
                    if c.pinned {
                        let bx = badge_x;
                        if bx + 30.0 <= px + pw - C_RIGHT_PAD {
                            self.fill_rr(bx, ry + 10.0 * sc, 30.0, 15.0, 3.0, &self.pal.sub);
                            self.text("置顶", 10.0, 500, 1, 1, false, bx, ry + 10.0 * sc, 30.0, 15.0, &self.pal.panel);
                        }
                    } else {
                        let badge = c.reply_badge();
                        if !badge.is_empty() && badge_x + 30.0 <= px + pw - C_RIGHT_PAD {
                            let bx = badge_x;
                            let bcol = if badge == "作者" { &self.pal.red } else { &self.pal.yellow };
                            self.fill_rr(bx, ry + 10.5 * sc, 30.0, 15.0, 3.0, bcol);
                            self.text(badge, 10.0, 500, 1, 1, false, bx, ry + 10.5 * sc, 30.0, 15.0, &self.pal.text);
                        }
                    }
                    // body
                    let gm = comment_main_geom(&c.text, content_w);
                    let body_wrap = comment_body_wrap(&c.text, COMMENT_BODY_FONT, comment_main_wrap_w(content_w));
                    let body_lh = gm.lh;
                    let body_h = gm.body_h;
                    let chars: Vec<char> = c.text.chars().collect();
                    let body_y_abs = ry + gm.body_y;
                    let sel_range = model.comment_sel.and_then(|s| {
                        if s.idx != row.idx {
                            return None;
                        }
                        let (a, b) = if s.start <= s.end { (s.start, s.end) } else { (s.end, s.start) };
                        let a = a.min(chars.len());
                        let b = b.min(chars.len());
                        if b > a { Some((a, b)) } else { None }
                    });
                    for (li, &(ls, le)) in body_wrap.iter().enumerate() {
                        let ly = body_y_abs + li as f32 * body_lh;
                        if let Some((a, b)) = sel_range {
                            let lo = ls.max(a);
                            let hi = le.min(b);
                            if hi > lo {
                                let mut x0 = nx;
                                for &ch in chars.iter().take(lo).skip(ls) {
                                    x0 += comment_char_w(ch, COMMENT_BODY_FONT);
                                }
                                let mut x1 = x0;
                                for &ch in chars.iter().take(hi).skip(lo) {
                                    x1 += comment_char_w(ch, COMMENT_BODY_FONT);
                                }
                                self.fill_rr(
                                    x0,
                                    ly + 1.5 * sc,
                                    (x1 - x0).max(1.0),
                                    (body_lh - 3.0 * sc).max(2.0),
                                    3.0,
                                    &solid(&self.ctx, 0.05, 0.24, 0.68, 0.90),
                                );
                            }
                        }
                        self.comment_rich_line(&chars, ls, le, COMMENT_BODY_FONT, nx, ly, content_w, body_lh, &self.pal.text);
                    }
                    let _ = body_h;
                    // meta: 时间 · IP 属地（+ 作者赞过）
                    let meta_y = ry + gm.meta_y;
                    let meta = if c.ip.is_empty() { c.time_ago.clone() } else if c.time_ago.is_empty() { c.ip.clone() } else { format!("{} · {}", c.time_ago, c.ip) };
                    self.text(&meta, 12.0, 400, 0, 1, false, nx, meta_y, content_w, 18.0 * sc, &self.pal.weak);
                    if c.author_digged {
                        let mw = est_text_w(&meta, 12.0);
                        if mw + 74.0 <= content_w {
                            self.text("作者赞过", 11.5, 400, 0, 1, false, nx + mw + 12.0, meta_y, 68.0, 18.0 * sc, &self.pal.yellow);
                        }
                    }
                    // action row: 回复 / 分享 / ♡ 赞 / 右侧心碎点踩
                    let (rr, sh, lk, dis) = comment_row_action_rects(ry, px, pw, &c.text, c.digg);
                    let act_bg = solid(&self.ctx, 1.0, 1.0, 1.0, 0.085);
                    for r in [rr, sh, lk, dis] {
                        if in_rect(r) {
                            self.fill_rr(r.0, r.1, r.2, r.3, 7.0, &act_bg);
                        }
                    }
                    let iy15 = rr.1 + (rr.3 - 15.0) * 0.5;
                    self.icon(&self.icons.comment, rr.0 + 4.0, iy15, 15.0, &self.pal.sub, 1.4);
                    self.text("回复", 12.5, 400, 0, 1, false, rr.0 + 24.0, rr.1, (rr.2 - 25.0).max(20.0), rr.3, &self.pal.sub);
                    self.icon(&self.icons.share, sh.0 + 4.0, iy15, 15.0, &self.pal.sub, 1.4);
                    self.text("分享", 12.5, 400, 0, 1, false, sh.0 + 24.0, sh.1, (sh.2 - 25.0).max(20.0), sh.3, &self.pal.sub);
                    let heart_col = if c.liked { &self.pal.red } else { &self.pal.sub };
                    let iy16 = lk.1 + (lk.3 - 16.0) * 0.5;
                    if c.liked {
                        self.icon_fill(&self.icons.heart, lk.0 + 4.0, iy16, 16.0, heart_col);
                    } else {
                        self.icon(&self.icons.heart, lk.0 + 4.0, iy16, 16.0, heart_col, 1.4);
                    }
                    let ds = fmt_count(c.digg);
                    self.text(&ds, 12.5, 400, 0, 1, false, lk.0 + 25.0, lk.1, (lk.2 - 26.0).max(20.0), lk.3, heart_col);
                    // 点踩放在最右侧居中，与点赞数字隔开
                    let dcol = if c.disliked { &self.pal.red } else { &self.pal.sub };
                    let (dx, dy_, dsz) = (dis.0 + (dis.2 - 16.0) * 0.5, dis.1 + (dis.3 - 16.0) * 0.5, 16.0f32);
                    if c.disliked {
                        self.icon_fill(&self.icons.heart, dx, dy_, dsz, dcol);
                    } else {
                        self.icon(&self.icons.heart, dx, dy_, dsz, dcol, 1.4);
                    }
                    {
                        let sc0 = dsz / 24.0;
                        let crack_col: &d2d::ID2D1SolidColorBrush = if c.disliked { &self.pal.panel } else { dcol };
                        let pts = [(12.6f32, 3.6f32), (10.2, 9.2), (13.8, 11.8), (10.6, 15.6), (13.0, 20.4)];
                        let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
                        for w in pts.windows(2) {
                            let _ = self.ctx.DrawLine(
                                d2dc::D2D_POINT_2F { x: dx + w[0].0 * sc0, y: dy_ + w[1].0 * sc0 },
                                d2dc::D2D_POINT_2F { x: dx + w[1].0 * sc0, y: dy_ + w[1].1 * sc0 },
                                crack_col, 1.5, &st,
                            );
                        }
                    }
                    // reply toggle
                    if let Some((tx_rel, ty_rel, tw, th)) = row.toggle {
                        let tx = px + tx_rel;
                        let ty = ry + ty_rel;
                        let label = c.reply_toggle_label();
                        let col = if c.reply_loading { &self.pal.weak } else { &self.pal.sub };
                        if in_rect((tx, ty, tw, th)) {
                            self.fill_rr(tx, ty + 1.0, tw, th - 2.0, 6.0, &act_bg);
                        }
                        self.fill_r(tx + 4.0, ty + th * 0.5, 11.0, 1.0, &self.pal.weak);
                        self.text(&label, 12.5, 500, 0, 1, false, tx + 20.0, ty, (tw - 32.0).max(20.0), th, col);
                        let lw = est_text_w(&label, 12.5).min(tw - 32.0);
                        self.icon(&self.icons.chev_down, tx + 20.0 + lw + 4.0, ty + (th - 12.0) * 0.5, 12.0, col, 1.4);
                    }
                    // expanded replies：统一头像 + 昵称 › 被回复昵称（谁回复谁） + 干净正文 + meta + 回复/点赞行
                    if c.expanded {
                        let cnx = comment_reply_cnx(px);
                        let rw = comment_reply_content_w(pw);
                        let reply_lh = comment_reply_lh();
                        for rg in &row.replies {
                            let Some(r) = c.replies.get(rg.r_idx) else { continue };
                            let sy = ry + rg.y;
                            if sy + rg.h < rows_top || sy > list_bottom {
                                continue;
                            }
                            let nick_y = sy + 3.0 * sc;
                            let rcx = px + c_sub_avatar_x_off();
                            let rcy = nick_y + 10.0 * sc;
                            self.draw_avatar(&r.avatar, &r.user, rcx, rcy, c_sub_avatar_r());
                            // 关系头排版：先放昵称+徽章，若有 reply_to 再画小尖角 › 与被回复昵称（图3 样式）
                            let show_rel = !r.reply_to.is_empty() && r.reply_to != r.user;
                            let rbadge = r.reply_badge();
                            let reserve_for_rel = if show_rel { 34.0 } else { 0.0 };
                            let nick_max = ((rw - reserve_for_rel - if rbadge.is_empty() { 8.0 } else { 38.0 }) * 0.72).max(40.0).min(rw - reserve_for_rel);
                            let (rname, rname_w) = comment_fit_text(&r.user, COMMENT_REPLY_SIZE, nick_max.max(36.0));
                            self.text(&rname, COMMENT_REPLY_SIZE, 400, 0, 1, false, cnx, nick_y, (rname_w + 2.0).min(rw), 20.0 * sc, &self.pal.sub);
                            let mut cur_x = cnx + rname_w + 6.0;
                            if !rbadge.is_empty() && cur_x + 26.0 <= cnx + rw - reserve_for_rel {
                                let bcol = if rbadge == "作者" { &self.pal.red } else { &self.pal.yellow };
                                self.fill_rr(cur_x, nick_y + 3.0 * sc, 26.0, 14.0, 3.0, bcol);
                                self.text(rbadge, 9.5, 500, 1, 1, false, cur_x, nick_y + 3.0 * sc, 26.0, 14.0, &self.pal.text);
                                cur_x += 26.0 + 6.0;
                            }
                            if show_rel {
                                let remain = (cnx + rw) - cur_x;
                                if remain >= 44.0 {
                                    // 手绘右向小尖角 ›（无字体缺字风险，贴合图3 ▸ 视觉）
                                    let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
                                    let ax = cur_x + 2.0;
                                    let ay_mid = nick_y + 10.0 * sc;
                                    for (x0, y0, x1, y1) in [(ax, ay_mid - 4.0, ax + 4.0, ay_mid), (ax + 4.0, ay_mid, ax, ay_mid + 4.0)] {
                                        let _ = self.ctx.DrawLine(
                                            d2dc::D2D_POINT_2F { x: x0, y: y0 },
                                            d2dc::D2D_POINT_2F { x: x1, y: y1 },
                                            &self.pal.weak, 1.6, &st,
                                        );
                                    }
                                    let target_max = (remain - 12.0).max(20.0);
                                    let (tshow, _) = comment_fit_text(&r.reply_to, COMMENT_REPLY_SIZE, target_max);
                                    self.text(&tshow, COMMENT_REPLY_SIZE, 400, 0, 1, false, ax + 10.0, nick_y, target_max + 2.0, 20.0 * sc, &self.pal.text);
                                }
                            }
                            let (body_off, meta_off, _, _) = comment_reply_metrics(rg.lines);
                            let rlines = comment_body_wrap(&r.text, COMMENT_REPLY_SIZE, comment_reply_wrap_w(rw));
                            let rchars: Vec<char> = r.text.chars().collect();
                            for (li, &(ls, le)) in rlines.iter().enumerate() {
                                self.comment_rich_line(&rchars, ls, le, COMMENT_REPLY_SIZE, cnx, sy + body_off + li as f32 * reply_lh, rw, reply_lh, &self.pal.text);
                            }
                            let rm = if r.ip.is_empty() { r.time_ago.clone() } else if r.time_ago.is_empty() { r.ip.clone() } else { format!("{} · {}", r.time_ago, r.ip) };
                            let meta_y = sy + meta_off;
                            self.text(&rm, 11.5, 400, 0, 1, false, cnx, meta_y, rw, 17.0 * sc, &self.pal.weak);
                            if r.author_digged {
                                let mw = est_text_w(&rm, 11.5);
                                if mw + 72.0 <= rw {
                                    self.text("作者赞过", 11.0, 400, 0, 1, false, cnx + mw + 10.0, meta_y, 62.0, 17.0 * sc, &self.pal.yellow);
                                }
                            }
                            // 子楼独立操作行：回复 / ♡ 计数（不再叠在右上角正文上，且均可点击）
                            let rb = (px + rg.reply_btn.0, ry + rg.reply_btn.1, rg.reply_btn.2, rg.reply_btn.3);
                            let lb = (px + rg.like_btn.0, ry + rg.like_btn.1, rg.like_btn.2, rg.like_btn.3);
                            if in_rect(rb) {
                                self.fill_rr(rb.0, rb.1, rb.2, rb.3, 6.0, &act_bg);
                            }
                            if in_rect(lb) {
                                self.fill_rr(lb.0, lb.1, lb.2, lb.3, 6.0, &act_bg);
                            }
                            let r_iy = rb.1 + (rb.3 - 13.0) * 0.5;
                            self.icon(&self.icons.comment, rb.0 + 8.0, r_iy, 13.0, &self.pal.sub, 1.3);
                            self.text("回复", 11.5, 400, 0, 1, false, rb.0 + 25.0, rb.1, (rb.2 - 27.0).max(16.0), rb.3, &self.pal.sub);
                            let r_heart_col = if r.liked { &self.pal.red } else { &self.pal.sub };
                            if r.liked {
                                self.icon_fill(&self.icons.heart, lb.0 + 8.0, r_iy, 13.0, r_heart_col);
                            } else {
                                self.icon(&self.icons.heart, lb.0 + 8.0, r_iy, 13.0, r_heart_col, 1.3);
                            }
                            self.text(&fmt_count(r.digg), 11.5, 400, 0, 1, false, lb.0 + 25.0, lb.1, (lb.2 - 27.0).max(16.0), lb.3, r_heart_col);
                        }
                    }
                }
                if model.comments_loading_more && !model.comments.is_empty() {
                    let by = (list_bottom - 24.0).max(rows_top + 4.0);
                    self.text("加载中…", 12.0, 400, 1, 1, false, px, by, pw, 20.0, &self.pal.weak);
                }
                let _ = self.ctx.PopAxisAlignedClip();
                // list scrollbar
                if lay.total_h > (list_bottom - rows_top) {
                    let vh2 = (list_bottom - rows_top).max(1.0);
                    let max_s = lay.total_h - vh2;
                    let track_x = px + pw - 6.0;
                    let thumb_h = (vh2 * vh2 / lay.total_h).max(24.0);
                    let thumb_y = rows_top + (vh2 - thumb_h) * (scroll / max_s).clamp(0.0, 1.0);
                    self.fill_rr(track_x, rows_top + 4.0, 3.0, vh2 - 8.0, 1.5, &self.pal.hairline);
                    self.fill_rr(track_x, thumb_y, 3.0, thumb_h, 1.5, &self.pal.weak);
                }
                // 评论排序下拉面板：浮在列表之上，需在列表绘制之后绘制；不透明底避免透出评论文字。
                if model.comment_sort_menu_open {
                    let (mx0, my0, mw0, mh0) = comment_sort_menu_rect(cw, ch, full);
                    self.fill_rr(mx0 - 2.0, my0 - 2.0, mw0 + 4.0, mh0 + 4.0, 12.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.38));
                    self.fill_rr(mx0, my0, mw0, mh0, 9.0, &solid(&self.ctx, 0.170, 0.176, 0.228, 1.0));
                    let m_edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.10);
                    let m_rr = d2d::D2D1_ROUNDED_RECT {
                        rect: d2dc::D2D_RECT_F { left: mx0 + 0.5, top: my0 + 0.5, right: mx0 + mw0 - 0.5, bottom: my0 + mh0 - 0.5 },
                        radiusX: 8.5,
                        radiusY: 8.5,
                    };
                    let _ = self.ctx.DrawRoundedRectangle(&m_rr, &m_edge, 1.0, None);
                    for i in 0..COMMENT_SORT_LABELS.len() {
                        let r = comment_sort_option_rect(cw, ch, full, i);
                        let sel = i == sort_idx;
                        if sel || in_rect(r) {
                            let a = if sel { 0.10 } else { 0.08 };
                            self.fill_rr(r.0, r.1, r.2, r.3, 6.0, &solid(&self.ctx, 1.0, 1.0, 1.0, a));
                        }
                        let col = if sel { &self.pal.red } else { &self.pal.text };
                        self.text(COMMENT_SORT_LABELS[i], 12.5, if sel { 600 } else { 400 }, 0, 1, false, r.0 + 12.0, r.1, r.2 - 24.0, r.3, col);
                    }
                }
            }
            // bottom input area: round pill + image / @ / emoji icons inside
            // v1.0.89：输入框与 @ 候选层随评论字号档位缩放
            let _fsg_in = font_scope(model.font_comment_level);
            let by = py + ph - COMMENT_BOTTOM;
            self.fill_r(px, by, pw, 1.0, &self.pal.hairline);
            self.fill_r(px, by + 1.0, pw, COMMENT_BOTTOM - 1.0, &self.pal.panel);
            let (ix, iy, iw, ih) = comment_input_pill_rect(cw, ch, full);
            self.fill_rr(ix, iy, iw, ih, ih * 0.5, &self.pal.input);
            let has_text = !model.comment_input.is_empty();
            let (ir_img, ir_at, ir_emoji, ir_send) = comment_icon_rects(cw, ch, full, has_text);
            let text_w = (ir_img.0 - ix - 16.0).max(40.0);
            let prefix = if model.comment_reply_to.is_empty() { String::new() } else { format!("回复 @{}：", model.comment_reply_to) };
            let shown = format!("{}{}", prefix, model.comment_input);
            if shown.is_empty() && !model.comment_input_focus {
                let ph = if model.comment_reply_to.is_empty() {
                    "留下你的精彩评论吧".to_string()
                } else {
                    format!("回复 @{}", model.comment_reply_to)
                };
                self.text(&ph, 13.5, 400, 0, 1, false, ix + 16.0, iy, text_w, ih, &self.pal.weak);
            } else {
                self.draw_input_field(InputFieldId::Comment, &shown, 13.5, ix + 16.0, iy, (text_w - 6.0).max(20.0), ih, model.comment_input_focus, model.ime_for(InputFieldId::Comment), model.caret_on);
            }
            if model.comment_input_focus {
                let edge = solid(&self.ctx, 0.996, 0.173, 0.333, 0.92);
                let rr = d2d::D2D1_ROUNDED_RECT { rect: d2dc::D2D_RECT_F { left: ix + 0.75, top: iy + 0.75, right: ix + iw - 0.75, bottom: iy + ih - 0.75 }, radiusX: ih * 0.5, radiusY: ih * 0.5 };
                let _ = self.ctx.DrawRoundedRectangle(&rr, &edge, 1.5, None);
            }
            // icons: image, @, emoji
            self.icon(&self.icons.image, ir_img.0 + 5.0, ir_img.1 + 5.0, 20.0, &self.pal.sub, 1.5);
            self.text("@", 17.0, 500, 1, 1, false, ir_at.0, ir_at.1, ir_at.2, ir_at.3, &self.pal.sub);
            let emoji_col = if model.comment_emoji_open { &self.pal.red } else { &self.pal.sub };
            let sc = d2d::D2D1_ELLIPSE { point: d2dc::D2D_POINT_2F { x: ir_emoji.0 + ir_emoji.2 * 0.5, y: ir_emoji.1 + ir_emoji.3 * 0.5 }, radiusX: 8.5, radiusY: 8.5 };
            let _ = self.ctx.DrawEllipse(&sc, emoji_col, 1.5, None);
            self.fill_circle(ir_emoji.0 + ir_emoji.2 * 0.5 - 3.0, ir_emoji.1 + ir_emoji.3 * 0.5 - 2.0, 1.1, emoji_col);
            self.fill_circle(ir_emoji.0 + ir_emoji.2 * 0.5 + 3.0, ir_emoji.1 + ir_emoji.3 * 0.5 - 2.0, 1.1, emoji_col);
            if has_text {
                self.fill_rr(ir_send.0, ir_send.1, ir_send.2, ir_send.3, ir_send.3 * 0.5, &self.pal.red);
                self.text("发送", 12.5, 600, 1, 1, false, ir_send.0, ir_send.1, ir_send.2, ir_send.3, &self.pal.text);
            }
            // emoji picker popover
            if model.comment_emoji_open {
                let (ex, ey, ew, eh) = comment_emoji_panel_rect(cw, ch, full);
                self.fill_rr(ex - 2.0, ey - 2.0, ew + 4.0, eh + 4.0, 14.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.4));
                // v1.0.76：不透明浮层底色（原来用 pal.hover 仅 8% 透明度，背后评论文字会透出来）
                self.fill_rr(ex, ey, ew, eh, 12.0, &solid(&self.ctx, 0.170, 0.176, 0.228, 1.0));
                for i in 0..COMMENT_EMOJIS.len() {
                    let er = comment_emoji_rect(cw, ch, full, i);
                    if in_rect(er) {
                        // v1.0.76：不透明底上改用半透明白提亮，悬停行才看得出来
                        self.fill_rr(er.0, er.1, er.2, er.3, 6.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.12));
                    }
                    self.text(COMMENT_EMOJIS[i], 18.0, 400, 1, 1, false, er.0, er.1, er.2, er.3, &self.pal.text);
                }
            }
            // v1.0.72 U04：@ 好友候选层（头像占位圆 + @昵称，最多 6 行）
            if model.comment_mention_open && !model.comment_mention_nicks.is_empty() {
                let nicks = model.comment_mention_nicks;
                let total = nicks.len();
                let (mx0, my0, mw0, mh0) = comment_mention_panel_rect(cw, ch, full, total);
                self.fill_rr(mx0 - 2.0, my0 - 2.0, mw0 + 4.0, mh0 + 4.0, 14.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.4));
                // v1.0.76：候选层底色改为完全不透明（原 pal.hover 为 rgba(255,255,255,.08)，背后评论文字穿透可见）
                self.fill_rr(mx0, my0, mw0, mh0, 12.0, &solid(&self.ctx, 0.170, 0.176, 0.228, 1.0));
                let m_edge = solid(&self.ctx, 1.0, 1.0, 1.0, 0.10);
                let m_rr = d2d::D2D1_ROUNDED_RECT {
                    rect: d2dc::D2D_RECT_F { left: mx0 + 0.5, top: my0 + 0.5, right: mx0 + mw0 - 0.5, bottom: my0 + mh0 - 0.5 },
                    radiusX: 11.5,
                    radiusY: 11.5,
                };
                let _ = self.ctx.DrawRoundedRectangle(&m_rr, &m_edge, 1.0, None);
                for i in 0..total.min(COMMENT_MENTION_ROWS) {
                    let r = comment_mention_rect(cw, ch, full, total, i);
                    if in_rect(r) {
                        // v1.0.76：不透明底上改用半透明白提亮，悬停行才看得出来
                        self.fill_rr(r.0, r.1, r.2, r.3, 8.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.12));
                    }
                    let ax = r.0 + 16.0;
                    let ay = r.1 + r.3 * 0.5;
                    self.fill_circle(ax, ay, 10.0, &self.pal.input);
                    self.fill_circle(ax, ay - 2.5, 3.4, &self.pal.sub);
                    self.fill_rr(ax - 5.5, ay + 2.0, 11.0, 5.5, 2.7, &self.pal.sub);
                    let label = fit_text(&format!("@{}", nicks[i]), r.2 - 48.0, 13.0);
                    self.text(&label, 13.0, 400, 0, 1, false, r.0 + 34.0, r.1, r.2 - 38.0, r.3, &self.pal.text);
                }
            }
            let _ = self.ctx.PopAxisAlignedClip();
        }
        // 评论面板左缘拉伸手柄：常显细握把，悬停/拖拽时加亮并显示整条边界参考线。
        if comments_open && model.comments_t > 0.85 {
            self.draw_comment_resize_handle(model, cw, ch, full);
        }

        // ---- progress bar + preview bubble (animated with controls)
        if !skip_dynamic && model.show_controls && model.controls_alpha > 0.005 && model.image_post.is_none() {
            let mut pushed_layer = false;
            if model.controls_alpha < 0.995 {
                let params = d2d::D2D1_LAYER_PARAMETERS1 {
                    contentBounds: d2dc::D2D_RECT_F { left: 0.0, top: 0.0, right: cw, bottom: ch },
                    geometricMask: std::mem::ManuallyDrop::new(None),
                    maskAntialiasMode: d2d::D2D1_ANTIALIAS_MODE_ALIASED,
                    maskTransform: Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 },
                    opacity: model.controls_alpha.clamp(0.0, 1.0),
                    opacityBrush: std::mem::ManuallyDrop::new(None),
                    layerOptions: d2d::D2D1_LAYER_OPTIONS1_NONE,
                };
                let _ = self.ctx.PushLayer(&params, None::<&d2d::ID2D1Layer>);
                pushed_layer = true;
            }
            let (x0, x1, cy) = progress_geometry(cw, ch, full, comments_open);
            let mouse_on_bar = model.mouse.map(|(mx, my)| mx >= x0 && mx <= x1 && my >= cy - 10.0 && my <= cy + 2.0).unwrap_or(false);
            let active = model.dragging_progress || mouse_on_bar;
            let bh = if active { 4.5 } else { 3.0 };
            let frac = if model.dur_s > 0.0 { (model.pos_s / model.dur_s).clamp(0.0, 1.0) as f32 } else { 0.0 };
            self.fill_rr(x0, cy - bh, x1 - x0, bh, bh * 0.5, &self.pal.track);
            if frac > 0.0 {
                self.fill_rr(x0, cy - bh, ((x1 - x0) * frac).max(bh), bh, bh * 0.5, &self.pal.red);
            }
            if active {
                let kx = x0 + (x1 - x0) * frac;
                self.fill_circle(kx, cy - 1.0, 5.5, &self.pal.text);
            }
            if let Some(ps) = model.preview_s {
                let kx = if model.dur_s > 0.0 {
                    x0 + (x1 - x0) * (ps / model.dur_s).clamp(0.0, 1.0) as f32
                } else {
                    x0
                };
                let bx = (kx - 22.0).clamp(x0, (x1 - 44.0).max(x0));
                let by = cy - bh - 30.0;
                self.fill_rr(bx, by, 44.0, 22.0, 5.0, &self.pal.input);
                let ts = fmt_time(ps);
                self.text(&ts, 12.0, 400, 1, 1, false, bx, by, 44.0, 22.0, &self.pal.text);
            } else if mouse_on_bar && model.dur_s > 0.0 {
                // Official client previews the target time while the pointer is merely over the
                // progress bar, before any drag starts.
                if let Some((mx, _)) = model.mouse {
                    let f = ((mx - x0) / (x1 - x0).max(1.0)).clamp(0.0, 1.0);
                    let hs = f as f64 * model.dur_s;
                    let bx = (mx - 22.0).clamp(x0, (x1 - 44.0).max(x0));
                    let by = cy - bh - 30.0;
                    self.fill_rr(bx, by, 44.0, 22.0, 5.0, &self.pal.input);
                    let ts = fmt_time(hs);
                    self.text(&ts, 12.0, 400, 1, 1, false, bx, by, 44.0, 22.0, &self.pal.text);
                }
            }
            if pushed_layer {
                let _ = self.ctx.PopLayer();
            }
        }

        // ---- 1:1 复刻（2026-12-20）：图文作品精简控制条（D17）
        // 左 ⏸/▶，右「≡ 顺序连播 / 清屏开关 / 画中画 / 音量 / 全屏」；无进度条/时间/弹幕/智能/倍速/画质/设置。
        if model.show_controls && model.controls_alpha > 0.005 && model.image_post.is_some() {
            self.draw_image_controls(model, cw, ch, full, comments_open);
        }

        // ---- control bar: overlays the bottom 48px inside the rounded stage
        if model.show_controls && model.controls_alpha > 0.005 && model.image_post.is_none() {
            let mut pushed_layer = false;
            if model.controls_alpha < 0.995 {
                let params = d2d::D2D1_LAYER_PARAMETERS1 {
                    contentBounds: d2dc::D2D_RECT_F { left: 0.0, top: 0.0, right: cw, bottom: ch },
                    geometricMask: std::mem::ManuallyDrop::new(None),
                    maskAntialiasMode: d2d::D2D1_ANTIALIAS_MODE_ALIASED,
                    maskTransform: Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 },
                    opacity: model.controls_alpha.clamp(0.0, 1.0),
                    opacityBrush: std::mem::ManuallyDrop::new(None),
                    layerOptions: d2d::D2D1_LAYER_OPTIONS1_NONE,
                };
                let _ = self.ctx.PushLayer(&params, None::<&d2d::ID2D1Layer>);
                pushed_layer = true;
            }
            let l = controls_layout(cw, ch, full, comments_open, model.quality, model.speed);
            let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
            // Official full-width control strip below the video (flat near-black).
            // Immersive: background was already painted before the progress line.
            let bar_bg = solid(&self.ctx, 0.055, 0.060, 0.070, 0.97);
            if full || !model.immersive {
                self.fill_r(sx, l.bar_y, sw, (ch - l.bar_y).max(CTRL_H), &bar_bg);
                let hair = solid(&self.ctx, 1.0, 1.0, 1.0, 0.05);
                self.fill_r(sx, l.bar_y, sw, 1.0, &hair);
            }

            // play / pause
            let pcx = l.play.0 + l.play.2 * 0.5;
            if model.paused || model.ended {
                self.icon_fill(&self.icons.play, pcx - 8.0, l.cy - 9.0, 18.0, &self.pal.text);
            } else {
                self.fill_rr(pcx - 6.0, l.cy - 8.5, 4.5, 17.0, 1.5, &self.pal.text);
                self.fill_rr(pcx + 2.0, l.cy - 8.5, 4.5, 17.0, 1.5, &self.pal.text);
            }
            // time text is drawn in draw_dynamic (redraws with the playback clock)

            // two 弹 toggle glyphs (official white 弹 + red active dot, dim second 弹)
            let dcol1 = if model.danmaku_on { &self.pal.text } else { &self.pal.weak };
            let dcx = l.danmaku_toggle.0 + 16.0;
            self.text("弹", 17.0, 600, 1, 1, false, dcx - 14.0, l.bar_y, 28.0, CTRL_H, dcol1);
            if model.danmaku_on {
                self.fill_circle(dcx + 9.0, l.cy + 11.0, 2.4, &self.pal.red);
            }
            let dcx2 = dcx + 36.0;
            let dcol2 = if model.dm_menu_open { &self.pal.text } else { &self.pal.weak };
            self.text("弹", 17.0, 400, 1, 1, false, dcx2 - 14.0, l.bar_y, 28.0, CTRL_H, dcol2);
            self.fill_circle(dcx2 + 9.0, l.cy + 9.5, 2.0, &self.pal.weak);

            // rounded danmaku input: smile glyph + placeholder + grey send pill
            let inp = l.input;
            let in_bg = solid(&self.ctx, 1.0, 1.0, 1.0, 0.10);
            self.fill_rr(inp.0, inp.1, inp.2, inp.3, 16.0, &in_bg);
            if model.dm_input_focus {
                let fe = solid(&self.ctx, 1.0, 1.0, 1.0, 0.42);
                let fr = d2d::D2D1_ROUNDED_RECT {
                    rect: d2dc::D2D_RECT_F { left: inp.0 + 0.75, top: inp.1 + 0.75, right: inp.0 + inp.2 - 0.75, bottom: inp.1 + inp.3 - 0.75 },
                    radiusX: 16.0,
                    radiusY: 16.0,
                };
                let _ = self.ctx.DrawRoundedRectangle(&fr, &fe, 1.3, None);
            }
            let smile_cx = inp.0 + 20.0;
            let smile_cy = l.cy;
            let ph_col = solid(&self.ctx, 1.0, 1.0, 1.0, 0.42);
            let _ = self.ctx.DrawEllipse(
                &d2d::D2D1_ELLIPSE { point: d2dc::D2D_POINT_2F { x: smile_cx, y: smile_cy }, radiusX: 7.6, radiusY: 7.6 },
                &ph_col, 1.4, None,
            );
            self.fill_circle(smile_cx - 2.6, smile_cy - 1.8, 1.05, &ph_col);
            self.fill_circle(smile_cx + 2.6, smile_cy - 1.8, 1.05, &ph_col);
            let mut prev: Option<d2dc::D2D_POINT_2F> = None;
            for k in 0..7 {
                let t = (k as f32 / 6.0) * 2.0 - 1.0;
                let px = smile_cx + t * 4.0;
                let py = smile_cy + 0.8 + t * t * 3.0;
                if let Some(p) = prev {
                    let _ = self.ctx.DrawLine(p, d2dc::D2D_POINT_2F { x: px, y: py }, &ph_col, 1.3, &st);
                }
                prev = Some(d2dc::D2D_POINT_2F { x: px, y: py });
            }
            if inp.2 >= 260.0 {
                if model.dm_input_focus || !model.dm_input.is_empty() {
                    let tw = (inp.2 - 112.0).max(20.0);
                    self.draw_input_field(InputFieldId::Danmaku, model.dm_input, 14.0, inp.0 + 38.0, inp.1, (tw - 4.0).max(20.0), inp.3, model.dm_input_focus, model.ime_for(InputFieldId::Danmaku), model.caret_on);
                } else {
                    self.text("发一条友好的弹幕吧", 14.0, 400, 0, 1, false, inp.0 + 38.0, inp.1, (inp.2 - 112.0).max(20.0), inp.3, &ph_col);
                }
            }
            let sd = l.send;
            let send_ready = !model.dm_input.trim().is_empty();
            let send_bg = if send_ready {
                solid(&self.ctx, 0.996, 0.173, 0.333, 1.0)
            } else {
                solid(&self.ctx, 0.32, 0.33, 0.36, 0.92)
            };
            self.fill_rr(sd.0, sd.1, sd.2, sd.3, 15.0, &send_bg);
            self.text("发送", 13.0, 500, 1, 1, false, sd.0, sd.1, sd.2, sd.3, &self.pal.text);

            // switches: 连播 + 清屏 (on = progress-bar red track + white knob; off = neutral grey + white knob)
            let draw_toggle = |rx: f32, on: bool, label: &str, col: &d2d::ID2D1SolidColorBrush| {
                let tx = rx + 1.0;
                let ty = l.cy - 8.0;
                let track = if on {
                    solid(&self.ctx, 0.9961, 0.1725, 0.3333, 1.0)
                } else {
                    solid(&self.ctx, 1.0, 1.0, 1.0, 0.26)
                };
                self.fill_rr(tx, ty, 28.0, 16.0, 8.0, &track);
                let kx = if on { tx + 20.0 } else { tx + 8.0 };
                self.fill_circle(kx, ty + 8.0, 5.6, &self.pal.text);
                // 1.0.25: 22px clipped the right side of 2-char CJK labels (连播/清屏); 字号放大档位下固定宽度仍会裁切，
                // 改为按当前 font_scale 实测文本宽度自适应（1.32 档 2 字约 34.3px）。
                let label_w = est_text_w(label, 13.0) + 6.0;
                self.text(label, 13.0, 400, 0, 1, false, rx + 31.0, l.bar_y, label_w, CTRL_H, col);
            };
            draw_toggle(l.auto.0, model.auto_next, "连播", if model.auto_next { &self.pal.text } else { &self.pal.sub });
            draw_toggle(l.clear.0, model.clear_screen, "清屏", if model.clear_screen { &self.pal.text } else { &self.pal.sub });

            let smart_default = model.quality == "智能";
            let smart_col = if !smart_default || model.quality_menu_open { &self.pal.text } else { &self.pal.sub };
            self.text(model.quality, 13.0, 400, 1, 1, false, l.smart.0, l.smart.1, l.smart.2, l.smart.3, smart_col);
            let speed_default = model.speed == "1.0x" && !model.speed_holding;
            let sp_label = if speed_default { "倍速".to_string() } else { model.speed.to_string() };
            let sp_col = if speed_default { &self.pal.sub } else { &self.pal.text };
            self.text(&sp_label, 13.0, 400, 1, 1, false, l.speed.0, l.speed.1, l.speed.2, l.speed.3, sp_col);

            // settings/sliders icon (immersive: opens settings; legacy nav layout: quality menu)
            let qcx = l.qual.0 + l.qual.2 * 0.5;
            let qcy = l.qual.1 + l.qual.3 * 0.5;
            let qcol = if model.settings_open || (!model.immersive && model.quality_menu_open) { &self.pal.text } else { &self.pal.sub };
            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: qcx - 8.0, y: qcy - 4.0 }, d2dc::D2D_POINT_2F { x: qcx + 8.0, y: qcy - 4.0 }, qcol, 1.5, &st);
            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: qcx - 8.0, y: qcy + 4.0 }, d2dc::D2D_POINT_2F { x: qcx + 8.0, y: qcy + 4.0 }, qcol, 1.5, &st);
            self.fill_circle(qcx - 2.6, qcy - 4.0, 2.6, &bar_bg);
            self.stroke_circle(qcx - 2.6, qcy - 4.0, 2.2, 1.4, qcol);
            self.fill_circle(qcx + 3.0, qcy + 4.0, 2.6, &bar_bg);
            self.stroke_circle(qcx + 3.0, qcy + 4.0, 2.2, 1.4, qcol);

            // picture-in-picture / mini-window glyph
            let px = l.pip.0;
            let py = l.pip.1;
            let pip_col = &self.pal.sub;
            let pr = d2d::D2D1_ROUNDED_RECT {
                rect: d2dc::D2D_RECT_F { left: px + 2.0, top: py + 3.5, right: px + 20.0, bottom: py + 18.5 },
                radiusX: 3.0, radiusY: 3.0,
            };
            let _ = self.ctx.DrawRoundedRectangle(&pr, pip_col, 1.5, &st);
            self.fill_rr(px + 10.5, py + 10.0, 8.0, 6.0, 1.6, pip_col);

            // volume hover slider + volume/fullscreen icons
            let vt = model.volume_t.clamp(0.0, 1.0);
            if vt > 0.01 {
                let oy = (1.0 - vt) * 6.0;
                let params = d2d::D2D1_LAYER_PARAMETERS1 {
                    contentBounds: d2dc::D2D_RECT_F { left: 0.0, top: 0.0, right: cw, bottom: ch },
                    geometricMask: std::mem::ManuallyDrop::new(None),
                    maskAntialiasMode: d2d::D2D1_ANTIALIAS_MODE_ALIASED,
                    maskTransform: Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 },
                    opacity: vt,
                    opacityBrush: std::mem::ManuallyDrop::new(None),
                    layerOptions: d2d::D2D1_LAYER_OPTIONS1_NONE,
                };
                let _ = self.ctx.PushLayer(&params, None::<&d2d::ID2D1Layer>);
                self.fill_rr(l.vol.0 - 36.0, l.bar_y - 40.0 + oy, 96.0, 32.0, 16.0, &self.pal.input);
                self.fill_r(l.slider_x0, l.slider_y - 1.5 + oy, l.slider_x1 - l.slider_x0, 3.0, &self.pal.track);
                let kx = l.slider_x0 + (l.slider_x1 - l.slider_x0) * model.volume.clamp(0.0, 1.0);
                self.fill_r(l.slider_x0, l.slider_y - 1.5 + oy, kx - l.slider_x0, 3.0, &self.pal.text);
                self.fill_circle(kx, l.slider_y + oy, 6.0, &self.pal.text);
                let _ = self.ctx.PopLayer();
            }
            self.icon(&self.icons.volume, l.vol.0, l.cy - 10.0, 20.0, &self.pal.text, 1.5);
            if model.muted || model.volume <= 0.001 {
                self.icon(&self.icons.mute_x, l.vol.0, l.cy - 10.0, 20.0, &self.pal.text, 1.5);
            } else {
                self.icon(&self.icons.volume_waves, l.vol.0, l.cy - 10.0, 20.0, &self.pal.text, 1.5);
            }
            let fgeom = if full { &self.icons.fs_exit } else { &self.icons.fs_enter };
            self.icon(fgeom, l.fs.0, l.cy - 11.0, 22.0, &self.pal.text, 1.5);
            if pushed_layer {
                let _ = self.ctx.PopLayer();
            }
            // Re-cut the stage's bottom rounded corners over the control strip (legacy layout only).
            if !full && !model.immersive {
                let r = 12.0f32;
                for i in 0..12 {
                    let dy = i as f32 + 0.5;
                    let cut = (r - (r * r - (r - dy) * (r - dy)).max(0.0).sqrt()).max(0.0);
                    if cut > 0.01 {
                        let yb = sy + sh - 1.0 - i as f32;
                        self.fill_r(sx, yb, cut, 1.0, &self.pal.bg0);
                        self.fill_r(sx + sw - cut, yb, cut, 1.0, &self.pal.bg0);
                    }
                }
            }
        }

        // ---- quality dropdown
        // v1.0.72 U09：合集剧集面板
        if model.mix_panel_open && !model.image_post.is_some() {
            self.draw_mix_panel(model, cw, ch);
        }
        if model.quality_menu_open && model.show_controls {
            let count = model.quality_opts.len();
            let (mx0, my0, mw, mh) = quality_menu_geometry(cw, ch, model.fullscreen, model.comments_open, model.quality, model.speed, count);
            self.fill_rr(mx0, my0, mw, mh, 8.0, &self.pal.input);
            for (i, opt) in model.quality_opts.iter().enumerate() {
                let r = quality_option_rect(cw, ch, model.fullscreen, model.comments_open, model.quality, model.speed, count, i);
                let hovered = model.mouse.map(|(mx, my)| mx >= r.0 && mx <= r.0 + r.2 && my >= r.1 && my <= r.1 + r.3).unwrap_or(false);
                if hovered && opt.available {
                    self.fill_rr(r.0 + 4.0, r.1, r.2 - 8.0, r.3, 5.0, &self.pal.panel);
                }
                let col = if !opt.available { &self.pal.weak } else { &self.pal.text };
                self.text(opt.label, 13.0, 400, 0, 1, false, r.0 + 14.0, r.1, r.2 - 44.0, r.3, col);
                if opt.active {
                    self.icon(&self.icons.check, r.0 + r.2 - 14.0 - 16.0, r.1 + 10.0, 16.0, &self.pal.text, 1.5);
                }
            }
        }

        // ---- flash icon / seek hint (center of stage)
        if let Some((kind, remain)) = model.flash {
            let alpha = remain.clamp(0.0, 1.0);
            let c = d2dc::D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: alpha };
            let cb = self.ctx.CreateSolidColorBrush(&c, None);
            if let Ok(wb) = cb {
                let ccx = sx + sw * 0.5;
                let ccy = sy + sh * 0.5;
                match kind {
                    FlashKind::Play | FlashKind::Pause => {
                        self.fill_circle(ccx, ccy, 38.0, &self.pal.black_a);
                        if kind == FlashKind::Play {
                            self.icon_fill(&self.icons.play, ccx - 14.0, ccy - 14.0, 28.0, &wb);
                        } else {
                            self.fill_rr(ccx - 10.0, ccy - 13.0, 7.0, 26.0, 2.0, &wb);
                            self.fill_rr(ccx + 3.0, ccy - 13.0, 7.0, 26.0, 2.0, &wb);
                        }
                    }
                    FlashKind::SeekMinus | FlashKind::SeekPlus => {
                        let s = if kind == FlashKind::SeekMinus { "-5s" } else { "+5s" };
                        let fmt = self.fmt(26.0, 600, 1, 1, false);
                        let wide: Vec<u16> = s.encode_utf16().collect();
                        let r2 = d2dc::D2D_RECT_F { left: ccx - 80.0 + 1.0, top: ccy - 24.0 + 2.0, right: ccx + 80.0 + 1.0, bottom: ccy + 24.0 + 2.0 };
                        let _ = self.ctx.DrawText(&wide, &fmt, &r2, &self.pal.black_a, d2d::D2D1_DRAW_TEXT_OPTIONS_CLIP, dw::DWRITE_MEASURING_MODE_NATURAL);
                        let r1 = d2dc::D2D_RECT_F { left: ccx - 80.0, top: ccy - 24.0, right: ccx + 80.0, bottom: ccy + 24.0 };
                        let _ = self.ctx.DrawText(&wide, &fmt, &r1, &wb, d2d::D2D1_DRAW_TEXT_OPTIONS_CLIP, dw::DWRITE_MEASURING_MODE_NATURAL);
                    }
                }
            }
        }

        // ---- long-press speed capsule (top center of stage)
        if model.speed_holding {
            let ccx = sx + sw * 0.5;
            let py = sy + 20.0;
            self.fill_rr(ccx - 62.0, py, 124.0, 32.0, 16.0, &self.pal.input);
            self.text("2.0x 快进中", 13.0, 500, 1, 1, false, ccx - 62.0, py, 124.0, 32.0, &self.pal.text);
        }

        // ---- switching spinner (after 800ms) over retained old frame
        if model.switch_loading {
            let ccx = sx + sw * 0.5;
            let ccy = sy + sh * 0.5;
            self.spinner(ccx, ccy, model.anim_s);
        }

        // ---- center overlay states
        let ccx = sx + sw * 0.5;
        let ccy = sy + sh * 0.5;
        match &model.overlay {
            Overlay::None => {}
            Overlay::Loading(text) => {
                self.spinner(ccx, ccy - 14.0, model.anim_s);
                self.text(text, 14.0, 400, 1, 1, false, ccx - 160.0, ccy + 10.0, 320.0, 24.0, &self.pal.sub);
            }
            Overlay::Error { text, detail, network, .. } => {
                let head: &str = if *network { "网络连接失败" } else { *text };
                self.fill_rr(ccx - 240.0, ccy - 74.0, 480.0, 150.0, 12.0, &self.pal.panel);
                self.text(head, 15.0, 600, 1, 1, false, ccx - 220.0, ccy - 60.0, 440.0, 24.0, &self.pal.text);
                if !detail.is_empty() {
                    self.text(detail, 12.0, 400, 1, 0, true, ccx - 200.0, ccy - 30.0, 400.0, 40.0, &self.pal.sub);
                }
                let btn = center_button_rect(cw, ch, full, comments_open);
                self.fill_rr(btn.0, btn.1, btn.2, btn.3, 18.0, &self.pal.text);
                let lab = if overlay_kind(&model.overlay) == OverlayKind::ErrorSkip { "跳过" } else { "重试" };
                self.text(lab, 14.0, 600, 1, 1, false, btn.0, btn.1, btn.2, btn.3, &self.pal.black);
            }
            Overlay::Replay => {
                let btn = center_button_rect(cw, ch, full, comments_open);
                self.fill_rr(btn.0, btn.1, btn.2, btn.3, 18.0, &self.pal.text);
                self.icon(&self.icons.replay, btn.0 + 14.0, btn.1 + 8.0, 20.0, &self.pal.black, 1.8);
                self.text("重播", 14.0, 600, 0, 1, false, btn.0 + 40.0, btn.1, 48.0, btn.3, &self.pal.black);
            }
        }

        // ---- v1.0.89：首次展开评论回复的淡提示（2.6s 淡入淡出，仅首次触发）
        if let (Some(a), true) = (model.reply_hint_alpha, model.comments_open) {
            let aa = a.clamp(0.0, 1.0);
            if aa > 0.004 {
                let (px, py, pw, ph) = comment_panel_rect(cw, ch, full);
                let msg = "首次展开回复稍慢，之后会更快";
                let tw = est_text_w(msg, 12.5) + 30.0;
                let bx = px + (pw - tw) * 0.5;
                let by = py + ph - COMMENT_BOTTOM - 46.0;
                self.fill_rr(bx, by, tw, 30.0, 15.0, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.40 * aa));
                let col = solid(&self.ctx, 1.0, 1.0, 1.0, 0.80 * aa);
                self.text(msg, 12.5, 400, 1, 1, false, bx, by, tw, 30.0, &col);
            }
        }

        // ---- guest login toast
        if let Some(t) = model.toast {
            let tw = est_text_w(t, 14.0) + 36.0;
            let tx = sx + sw * 0.5 - tw * 0.5;
            let ty = (sy + sh - 144.0).max(sy + 20.0);
            self.fill_rr(tx, ty, tw, 36.0, 8.0, &self.pal.input);
            self.text(t, 14.0, 400, 1, 1, false, tx, ty, tw, 36.0, &self.pal.text);
        }
    }
}

impl Ui {
    /// 1:1 复刻（D17）：图文作品精简控制条绘制。
    unsafe fn draw_image_controls(&self, model: &UiModel, cw: f32, ch: f32, full: bool, comments_open: bool) {
        let (sx, _sy, sw, _sh) = if model.immersive { stage_rect_imm(cw, ch, comments_open) } else { stage_rect(cw, ch, full, comments_open) };
        let l = image_controls_layout(cw, ch, full, comments_open);
        let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
        let mut pushed_layer = false;
        if model.controls_alpha < 0.995 {
            let params = d2d::D2D1_LAYER_PARAMETERS1 {
                contentBounds: d2dc::D2D_RECT_F { left: 0.0, top: 0.0, right: cw, bottom: ch },
                geometricMask: std::mem::ManuallyDrop::new(None),
                maskAntialiasMode: d2d::D2D1_ANTIALIAS_MODE_ALIASED,
                maskTransform: Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 },
                opacity: model.controls_alpha.clamp(0.0, 1.0),
                opacityBrush: std::mem::ManuallyDrop::new(None),
                layerOptions: d2d::D2D1_LAYER_OPTIONS1_NONE,
            };
            let _ = self.ctx.PushLayer(&params, None::<&d2d::ID2D1Layer>);
            pushed_layer = true;
        }
        // 近黑控制条 + 顶边浅灰细线（图文无实际进度，保留整条浅色轨道线，见 t032.3 裁剪）
        let bar_bg = solid(&self.ctx, 0.055, 0.060, 0.070, 0.97);
        self.fill_r(sx, l.bar_y, sw, (ch - l.bar_y).max(CTRL_H), &bar_bg);
        self.fill_r(sx + 3.0, l.bar_y, (sw - 6.0).max(1.0), 2.0, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.30));
        // 左：播放/暂停（加载中显示 ▶，加载完成显示 ❚❚，与 t031.6 → t032.3 一致）
        let loading = model.image_post.map(|p| !self.has_large(p.url)).unwrap_or(false);
        let pcx = l.play.0 + l.play.2 * 0.5;
        if model.paused || model.ended || loading {
            self.icon_fill(&self.icons.play, pcx - 8.0, l.cy - 9.0, 18.0, &self.pal.text);
        } else {
            self.fill_rr(pcx - 6.0, l.cy - 8.5, 4.5, 17.0, 1.5, &self.pal.text);
            self.fill_rr(pcx + 2.0, l.cy - 8.5, 4.5, 17.0, 1.5, &self.pal.text);
        }
        // ≡ 顺序连播（三横线 + 向下箭头图标 + 文案；关闭自动连播时变暗）
        let ocol = if model.auto_next { &self.pal.text } else { &self.pal.sub };
        let ox = l.order.0;
        for k in 0..3 {
            let yy = l.cy - 7.0 + k as f32 * 5.0;
            let xe = if k == 1 { 7.0 } else { 10.0 };
            let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ox + 1.0, y: yy }, d2dc::D2D_POINT_2F { x: ox + xe, y: yy }, ocol, 1.5, &st);
        }
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ox + 15.0, y: l.cy - 3.0 }, d2dc::D2D_POINT_2F { x: ox + 15.0, y: l.cy + 5.5 }, ocol, 1.4, &st);
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ox + 12.0, y: l.cy + 2.5 }, d2dc::D2D_POINT_2F { x: ox + 15.0, y: l.cy + 5.5 }, ocol, 1.4, &st);
        let _ = self.ctx.DrawLine(d2dc::D2D_POINT_2F { x: ox + 18.0, y: l.cy + 2.5 }, d2dc::D2D_POINT_2F { x: ox + 15.0, y: l.cy + 5.5 }, ocol, 1.4, &st);
        self.text("顺序连播", 13.0, 400, 0, 1, false, l.order.0 + 23.0, l.bar_y, 56.0, CTRL_H, ocol);
        // 清屏开关（开=红轨白钮 / 关=灰轨白钮）+ 文案
        let on = model.clear_screen;
        let tx = l.clear.0 + 1.0;
        let ty = l.cy - 8.0;
        let track = if on {
            solid(&self.ctx, 0.9961, 0.1725, 0.3333, 1.0)
        } else {
            solid(&self.ctx, 1.0, 1.0, 1.0, 0.26)
        };
        self.fill_rr(tx, ty, 28.0, 16.0, 8.0, &track);
        let kx = if on { tx + 20.0 } else { tx + 8.0 };
        self.fill_circle(kx, ty + 8.0, 5.6, &self.pal.text);
        self.text("清屏", 13.0, 400, 0, 1, false, l.clear.0 + 34.0, l.bar_y, 28.0, CTRL_H, if on { &self.pal.text } else { &self.pal.sub });
        // 画中画
        let px = l.pip.0;
        let py = l.pip.1;
        let pr = d2d::D2D1_ROUNDED_RECT {
            rect: d2dc::D2D_RECT_F { left: px + 2.0, top: py + 3.5, right: px + 20.0, bottom: py + 18.5 },
            radiusX: 3.0,
            radiusY: 3.0,
        };
        let _ = self.ctx.DrawRoundedRectangle(&pr, &self.pal.sub, 1.5, &st);
        self.fill_rr(px + 10.5, py + 10.0, 8.0, 6.0, 1.6, &self.pal.sub);
        // 音量悬停滑杆（几何与标准控制条一致，shell 的 volume_from_x 直接复用）
        let vt = model.volume_t.clamp(0.0, 1.0);
        if vt > 0.01 {
            let oy = (1.0 - vt) * 6.0;
            let params = d2d::D2D1_LAYER_PARAMETERS1 {
                contentBounds: d2dc::D2D_RECT_F { left: 0.0, top: 0.0, right: cw, bottom: ch },
                geometricMask: std::mem::ManuallyDrop::new(None),
                maskAntialiasMode: d2d::D2D1_ANTIALIAS_MODE_ALIASED,
                maskTransform: Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: 0.0, M32: 0.0 },
                opacity: vt,
                opacityBrush: std::mem::ManuallyDrop::new(None),
                layerOptions: d2d::D2D1_LAYER_OPTIONS1_NONE,
            };
            let _ = self.ctx.PushLayer(&params, None::<&d2d::ID2D1Layer>);
            self.fill_rr(l.vol.0 - 36.0, l.bar_y - 40.0 + oy, 96.0, 32.0, 16.0, &self.pal.input);
            self.fill_r(l.slider_x0, l.slider_y - 1.5 + oy, l.slider_x1 - l.slider_x0, 3.0, &self.pal.track);
            let kvx = l.slider_x0 + (l.slider_x1 - l.slider_x0) * model.volume.clamp(0.0, 1.0);
            self.fill_r(l.slider_x0, l.slider_y - 1.5 + oy, kvx - l.slider_x0, 3.0, &self.pal.text);
            self.fill_circle(kvx, l.slider_y + oy, 6.0, &self.pal.text);
            let _ = self.ctx.PopLayer();
        }
        self.icon(&self.icons.volume, l.vol.0, l.cy - 10.0, 20.0, &self.pal.text, 1.5);
        if model.muted || model.volume <= 0.001 {
            self.icon(&self.icons.mute_x, l.vol.0, l.cy - 10.0, 20.0, &self.pal.text, 1.5);
        } else {
            self.icon(&self.icons.volume_waves, l.vol.0, l.cy - 10.0, 20.0, &self.pal.text, 1.5);
        }
        let fgeom = if full { &self.icons.fs_exit } else { &self.icons.fs_enter };
        self.icon(fgeom, l.fs.0, l.cy - 11.0, 22.0, &self.pal.text, 1.5);
        if pushed_layer {
            let _ = self.ctx.PopLayer();
        }
    }

    /// D17+：图文作品左右翻页圆钮（参考 2026-12-24 录屏）。
    /// 固定悬浮在舞台两侧中部：普通态半透明黑圆底 + 细白描边 + 半透明白 chevron；
    /// hover 时圆底加深、chevron 提亮到近白（用 hov_t 平滑过渡，由 hover_painted 驱动动画）。
    unsafe fn draw_image_arrows(&self, model: &UiModel, cw: f32, ch: f32, full: bool, comments_open: bool) {
        let Some(ip) = model.image_post else { return };
        if ip.count <= 1 || model.clear_screen || model.mini {
            return;
        }
        let ((lx, ly), (rx, ry), r) = image_arrows_geom(cw, ch, full, comments_open);
        let s = r / IMG_ARROW_R;
        let st: d2d::ID2D1StrokeStyle = self.icons.stroke.clone();
        for (hit, cx, cy, dir) in [(UiHit::ImgPrev, lx, ly, -1.0f32), (UiHit::ImgNext, rx, ry, 1.0f32)] {
            let hov = if self.hov_hit == hit { self.hov_t.clamp(0.0, 1.0) } else { 0.0 };
            // 圆底：rgba(0,0,0,0.26) → hover 0.42；描边：白 0.14 → 0.24
            self.fill_circle(cx, cy, r, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.26 + 0.16 * hov));
            self.stroke_circle(cx, cy, r - 0.5 * s, 1.0 * s, &solid(&self.ctx, 1.0, 1.0, 1.0, 0.14 + 0.10 * hov));
            // chevron：随圆钮等比缩放；白 α 0.42 → hover 0.96。dir=-1 顶点朝左，+1 顶点朝右。
            let col = solid(&self.ctx, 1.0, 1.0, 1.0, 0.42 + 0.54 * hov);
            let x_apex = cx + dir * 4.4 * s;
            let x_back = cx - dir * 4.6 * s;
            let _ = self.ctx.DrawLine(
                d2dc::D2D_POINT_2F { x: x_back, y: cy - 8.8 * s },
                d2dc::D2D_POINT_2F { x: x_apex, y: cy },
                &col,
                2.2 * s,
                &st,
            );
            let _ = self.ctx.DrawLine(
                d2dc::D2D_POINT_2F { x: x_apex, y: cy },
                d2dc::D2D_POINT_2F { x: x_back, y: cy + 8.8 * s },
                &col,
                2.2 * s,
                &st,
            );
        }
    }

    /// 1:1 复刻（D17）：图文作品舞台。加载态 = 近黑底 + 巨大暗色抖音音符水印 + 居中双点 spinner；
    /// 就绪态 = 原图低分辨率盒式模糊铺满整页 + 居中竖图（高度撑满控制条上方）。
    /// D17+：多图翻页时旧/新两张“卡片”（各自的模糊底 + 居中主图）按 slide_dir 横向平移，
    /// 整体裁剪在舞台矩形内；顶部 chrome / 底部控制条 / 右 rail / 左右圆钮都固定不动。
    unsafe fn draw_image_stage(&self, model: &UiModel, sx: f32, sy: f32, sw: f32, sh: f32) {
        let Some(ip) = model.image_post else { return };
        // 深色底（加载第二层：近黑 #13161b）先铺满舞台，滑动露出卡片间隙时不露透明底。
        self.fill_r(sx, sy, sw, sh, &solid(&self.ctx, 0.075, 0.086, 0.106, 1.0));
        let sliding = ip.slide_dir != 0 && !ip.from_url.is_empty() && ip.slide_p < 1.0;
        if !sliding {
            self.draw_image_card(ip.url, sx, sy, sw, sh, model.anim_s);
            return;
        }
        let _ = self.ctx.PushAxisAlignedClip(
            &d2dc::D2D_RECT_F { left: sx, top: sy, right: sx + sw, bottom: sy + sh },
            d2d::D2D1_ANTIALIAS_MODE_ALIASED,
        );
        let p = ip.slide_p.clamp(0.0, 1.0);
        let d = ip.slide_dir as f32; // +1 下一张：旧图向左滑出、新图从右滑入；-1 上一张：镜像
        let old_x = sx - d * p * sw;
        let new_x = sx + d * (1.0 - p) * sw;
        self.draw_image_card(ip.from_url, old_x, sy, sw, sh, model.anim_s);
        self.draw_image_card(ip.url, new_x, sy, sw, sh, model.anim_s);
        let _ = self.ctx.PopAxisAlignedClip();
    }

    /// D17+：绘制一张图文作品“卡片”（自己的模糊底 + 压暗 + 居中主图 / 加载水印 + 双点 spinner），
    /// 左上角位于 (sx, sy)，尺寸 sw×sh；滑动过渡时由 draw_image_stage 平移后重复调用。
    unsafe fn draw_image_card(&self, url: &str, sx: f32, sy: f32, sw: f32, sh: f32, anim_s: f32) {
        let bar_y = sy + sh - CTRL_H;
        let avail_h = (bar_y - sy).max(1.0);
        let ccx = sx + sw * 0.5;
        let ccy = sy + avail_h * 0.5;
        // 深色底（加载第二层：近黑 #13161b）
        self.fill_r(sx, sy, sw, sh, &solid(&self.ctx, 0.075, 0.086, 0.106, 1.0));
        let large = self.bitmap_for_large(url);
        let blur = self.bitmap_for_blur(url);
        if let Some(bb) = blur.clone() {
            if let Ok(bmp) = bb.cast::<d2d::ID2D1Bitmap>() {
                let (iw, ih) = {
                    let sz = bmp.GetSize();
                    (sz.width.max(1.0), sz.height.max(1.0))
                };
                let target_ar = sw / sh.max(1.0);
                let src_ar = iw / ih;
                let (rx, ry, rw, rh) = if src_ar > target_ar {
                    let rw = ih * target_ar;
                    ((iw - rw) * 0.5, 0.0, rw, ih)
                } else {
                    let rh = iw / target_ar;
                    (0.0, (ih - rh) * 0.5, iw, rh)
                };
                let src = d2dc::D2D_RECT_F { left: rx, top: ry, right: rx + rw, bottom: ry + rh };
                let dst = d2dc::D2D_RECT_F { left: sx, top: sy, right: sx + sw, bottom: sy + sh };
                let _ = self.ctx.DrawBitmap(&bmp, Some(&dst), 1.0, d2d::D2D1_INTERPOLATION_MODE_LINEAR, Some(&src), None);
                // 轻微压暗 + 底部渐深，保证白字与右 rail 可读
                self.fill_r(sx, sy, sw, sh, &solid(&self.ctx, 0.0, 0.0, 0.0, 0.14));
            }
        }
        match large {
            Some(bm) => {
                if let Ok(bmp) = bm.cast::<d2d::ID2D1Bitmap>() {
                    let (iw, ih) = {
                        let sz = bmp.GetSize();
                        (sz.width.max(1.0), sz.height.max(1.0))
                    };
                    // 高度撑满（控制条上方），宽度等比居中；直边无圆角（官方沉浸布局）
                    let scale = (avail_h / ih).min(sw / iw);
                    let dw = iw * scale;
                    let dh = ih * scale;
                    let dx = sx + (sw - dw) * 0.5;
                    let dy = sy + (avail_h - dh) * 0.5;
                    let dst = d2dc::D2D_RECT_F { left: dx, top: dy, right: dx + dw, bottom: dy + dh };
                    let _ = self.ctx.DrawBitmap(&bmp, Some(&dst), 1.0, d2d::D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                }
            }
            None => {
                if blur.is_none() {
                    // 加载第二层（t031.6）：巨大暗色抖音音符实心水印 + 红/青双点脉冲（官方截图实测）。
                    let k = (avail_h / 910.0).clamp(0.72, 1.12);
                    let sz = 132.0 * k;
                    let wm = solid(&self.ctx, 1.0, 1.0, 1.0, 0.045);
                    let sc = sz / 24.0;
                    let wx = ccx - sz * 0.5;
                    let wy = ccy - sz * 0.5;
                    // 实心音符：粗描边主干/旗 + 两个实心符头，贴近官方 watermark 轮廓。
                    // 注意 icon() 的 stroke_w 以逻辑像素计，需按 watermark 尺寸同比加粗。
                    self.icon(&self.icons.note, wx, wy, sz, &wm, sz * 0.125);
                    self.fill_circle(wx + 8.6 * sc, wy + 17.4 * sc, 4.2 * sc, &wm);
                    self.fill_circle(wx + 17.4 * sc, wy + 14.8 * sc, 4.2 * sc, &wm);
                    // 蓝红双点 spinner（官方实测：红点在左、青点在右，轻微呼吸缩放）
                    let ph = (anim_s * 2.2).sin();
                    let r1 = 4.4 + 0.7 * ph;
                    let r2 = 4.4 - 0.7 * ph;
                    let red = solid(&self.ctx, 254.0 / 255.0, 44.0 / 255.0, 85.0 / 255.0, 1.0);
                    let cyan = solid(&self.ctx, 37.0 / 255.0, 244.0 / 255.0, 238.0 / 255.0, 1.0);
                    self.fill_circle(ccx - 4.6, ccy + 0.8, r1, &red);
                    self.fill_circle(ccx + 4.6, ccy - 0.8, r2, &cyan);
                }
            }
        }
    }

    /// 图文大图是否已解码进缓存（用于控制条 ▶/❚❚ 状态与加载态判断）。
    fn has_large(&self, url: &str) -> bool {
        if url.is_empty() {
            return false;
        }
        let key = format!("L:{}", url);
        if let Some(v) = self.imgs.borrow().get(&key) {
            return v.is_some();
        }
        let _ = crate::imgcache::request_large(url);
        false
    }

    /// 1:1 复刻（D17）：图文大图（最长边 1280）D2D 位图，缓存键 `L:{url}`。
    unsafe fn bitmap_for_large(&self, url: &str) -> Option<d2d::ID2D1Bitmap1> {
        if url.is_empty() {
            return None;
        }
        let key = format!("L:{}", url);
        if let Some(v) = self.imgs.borrow().get(&key) {
            return v.clone();
        }
        let mut made: Option<d2d::ID2D1Bitmap1> = None;
        if let Some(path) = crate::imgcache::request_large(url) {
            if let Some((w, h, px)) = crate::imgcache::load_bgra_large(&path) {
                let props = d2d::D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: d2dc::D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: d2dc::D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    bitmapOptions: d2d::D2D1_BITMAP_OPTIONS_NONE,
                    colorContext: std::mem::ManuallyDrop::new(None),
                };
                let size = d2dc::D2D_SIZE_U { width: w, height: h };
                if let Ok(b) = self.ctx.CreateBitmap(size, Some(px.as_ptr() as *const core::ffi::c_void), w * 4, &props) {
                    made = Some(b);
                }
            }
        }
        if made.is_some() {
            let mut imgs = self.imgs.borrow_mut();
            if imgs.len() >= 128 {
                if let Some(k) = imgs.keys().next().cloned() {
                    imgs.remove(&k);
                }
            }
            imgs.insert(key, made.clone());
        }
        made
    }

    /// 1:1 复刻（D17）：图文模糊底 —— 把原图 box 降采样到约 48px 宽并做两轮 3×3 盒式模糊后上传为小位图，
    /// 绘制时用线性插值拉伸铺满整页（等价于官方的 CSS/Skia 高斯模糊背景）。缓存键 `B:{url}`。
    unsafe fn bitmap_for_blur(&self, url: &str) -> Option<d2d::ID2D1Bitmap1> {
        if url.is_empty() {
            return None;
        }
        let key = format!("B:{}", url);
        if let Some(v) = self.imgs.borrow().get(&key) {
            return v.clone();
        }
        let src = if let Some(path) = crate::imgcache::request_large(url) {
            crate::imgcache::load_bgra_large(&path)
        } else {
            None
        };
        let src = match src {
            Some(s) => Some(s),
            None => crate::imgcache::request(url).and_then(|p| crate::imgcache::load_bgra(&p)),
        };
        let (w, h, px) = match src {
            Some(v) => v,
            None => return None,
        };
        let (wu, hu) = (w as usize, h as usize);
        if wu == 0 || hu == 0 || px.len() < wu * hu * 4 {
            return None;
        }
        let tw = 48usize;
        let th = ((hu * tw) / wu).clamp(16, 96);
        let mut cur = vec![0u8; tw * th * 4];
        for ty in 0..th {
            let y0 = ty * hu / th;
            let y1 = (((ty + 1) * hu) / th).max(y0 + 1).min(hu);
            for tx in 0..tw {
                let x0 = tx * wu / tw;
                let x1 = (((tx + 1) * wu) / tw).max(x0 + 1).min(wu);
                let mut acc = [0u32; 3];
                let mut cnt = 0u32;
                for yy in y0..y1 {
                    let row = yy * wu * 4;
                    for xx in x0..x1 {
                        let i = row + xx * 4;
                        acc[0] += px[i] as u32;
                        acc[1] += px[i + 1] as u32;
                        acc[2] += px[i + 2] as u32;
                        cnt += 1;
                    }
                }
                let c = cnt.max(1);
                let o = (ty * tw + tx) * 4;
                cur[o] = (acc[0] / c) as u8;
                cur[o + 1] = (acc[1] / c) as u8;
                cur[o + 2] = (acc[2] / c) as u8;
                cur[o + 3] = 255;
            }
        }
        let mut nxt = vec![0u8; tw * th * 4];
        for _ in 0..2 {
            // 横向 3-tap
            for y in 0..th {
                for x in 0..tw {
                    let mut a = [0u32; 3];
                    let mut n = 0u32;
                    for dx in -1i32..=1 {
                        let xx = x as i32 + dx;
                        if xx < 0 || xx >= tw as i32 {
                            continue;
                        }
                        let i = (y * tw + xx as usize) * 4;
                        a[0] += cur[i] as u32;
                        a[1] += cur[i + 1] as u32;
                        a[2] += cur[i + 2] as u32;
                        n += 1;
                    }
                    let o = (y * tw + x) * 4;
                    nxt[o] = (a[0] / n) as u8;
                    nxt[o + 1] = (a[1] / n) as u8;
                    nxt[o + 2] = (a[2] / n) as u8;
                    nxt[o + 3] = 255;
                }
            }
            std::mem::swap(&mut cur, &mut nxt);
            // 纵向 3-tap
            for y in 0..th {
                for x in 0..tw {
                    let mut a = [0u32; 3];
                    let mut n = 0u32;
                    for dy in -1i32..=1 {
                        let yy = y as i32 + dy;
                        if yy < 0 || yy >= th as i32 {
                            continue;
                        }
                        let i = (yy as usize * tw + x) * 4;
                        a[0] += cur[i] as u32;
                        a[1] += cur[i + 1] as u32;
                        a[2] += cur[i + 2] as u32;
                        n += 1;
                    }
                    let o = (y * tw + x) * 4;
                    nxt[o] = (a[0] / n) as u8;
                    nxt[o + 1] = (a[1] / n) as u8;
                    nxt[o + 2] = (a[2] / n) as u8;
                    nxt[o + 3] = 255;
                }
            }
            std::mem::swap(&mut cur, &mut nxt);
        }
        let props = d2d::D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: d2dc::D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: d2dc::D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: d2d::D2D1_BITMAP_OPTIONS_NONE,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let size = d2dc::D2D_SIZE_U { width: tw as u32, height: th as u32 };
        let made = self.ctx.CreateBitmap(size, Some(cur.as_ptr() as *const core::ffi::c_void), (tw * 4) as u32, &props).ok()?;
        {
            let mut imgs = self.imgs.borrow_mut();
            if imgs.len() >= 160 {
                if let Some(k) = imgs.keys().next().cloned() {
                    imgs.remove(&k);
                }
            }
            imgs.insert(key, Some(made.clone()));
        }
        Some(made)
    }

    unsafe fn bitmap_for_url(&self, url: &str) -> Option<d2d::ID2D1Bitmap1> {
        if url.is_empty() {
            return None;
        }
        if let Some(v) = self.imgs.borrow().get(url) {
            return v.clone();
        }
        let mut made: Option<d2d::ID2D1Bitmap1> = None;
        if let Some(path) = crate::imgcache::request(url) {
            if let Some((w, h, px)) = crate::imgcache::load_bgra(&path) {
                let props = d2d::D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: d2dc::D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: d2dc::D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    bitmapOptions: d2d::D2D1_BITMAP_OPTIONS_NONE,
                    colorContext: std::mem::ManuallyDrop::new(None),
                };
                let size = d2dc::D2D_SIZE_U { width: w, height: h };
                if let Ok(b) = self.ctx.CreateBitmap(size, Some(px.as_ptr() as *const core::ffi::c_void), w * 4, &props) {
                    made = Some(b);
                }
            }
        }
        if made.is_some() {
            let mut imgs = self.imgs.borrow_mut();
            // Bound the decoded-bitmap cache: fast scrolling through dozens of videos would
            // otherwise retain every author/comment avatar for the whole session.
            if imgs.len() >= 256 {
                if let Some(k) = imgs.keys().next().cloned() {
                    imgs.remove(&k);
                }
            }
            imgs.insert(url.to_string(), made.clone());
        }
        made
    }

    /// Draw a circular real avatar from cache; returns false if not cached yet (caller draws fallback).
    /// Draw an image (cover thumbnail) into a rectangle, letterbox-cropped to fill. Returns false
    /// while the image is still being fetched (the caller's placeholder stays visible).
unsafe fn draw_image_rect(&self, url: &str, x: f32, y: f32, w: f32, h: f32) -> bool {
        if url.is_empty() || w <= 1.0 || h <= 1.0 {
            return false;
        }
        let Some(bmp1) = self.bitmap_for_url(url) else { return false };
        let bmp: d2d::ID2D1Bitmap = match bmp1.cast::<d2d::ID2D1Bitmap>() {
            Ok(b) => b,
            Err(_) => return false,
        };
        let (iw, ih) = unsafe {
            let sz = bmp.GetSize();
            (sz.width.max(1.0), sz.height.max(1.0))
        };
        let target_ar = w / h;
        let src_ar = iw / ih;
        let ar_ratio = src_ar / target_ar;
        // 竖图塞进宽横框（或横图塞进窄竖框）时，硬 center-crop 会砍掉超过 ~22% 的画面（人物/标题被切掉）。
        // 改为「同源淡化铺满背景 + 原图完整等比居中」：不变形、上下/左右内容完整可见、无灰边。
        if !(0.78..=1.28).contains(&ar_ratio) {
            let dark_bg = solid(&self.ctx, 0.07, 0.07, 0.09, 1.0);
            self.fill_r(x, y, w, h, &dark_bg);
            let (bx, by, bw, bh) = if src_ar > target_ar {
                let bh = w / src_ar;
                (x, y + (h - bh) * 0.5, w, bh)
            } else {
                let bw = h * src_ar;
                (x + (w - bw) * 0.5, y, bw, h)
            };
            let bg_dst = d2dc::D2D_RECT_F { left: bx, top: by, right: bx + bw, bottom: by + bh };
            let _ = self.ctx.DrawBitmap(&bmp, Some(&bg_dst), 0.38, d2d::D2D1_INTERPOLATION_MODE_LINEAR, None, None);
            let (fw, fh) = if src_ar > target_ar {
                (w, w / src_ar)
            } else {
                (h * src_ar, h)
            };
            let fx = x + (w - fw) * 0.5;
            let fy = y + (h - fh) * 0.5;
            let fg_dst = d2dc::D2D_RECT_F { left: fx, top: fy, right: fx + fw, bottom: fy + fh };
            let _ = self.ctx.DrawBitmap(&bmp, Some(&fg_dst), 1.0, d2d::D2D1_INTERPOLATION_MODE_LINEAR, None, None);
            return true;
        }
        // Center-crop: source rect keeps the target aspect ratio.
        let (sx, sy, sw, sh) = if src_ar > target_ar {
            let sw = ih * target_ar;
            ((iw - sw) * 0.5, 0.0, sw, ih)
        } else {
            let sh = iw / target_ar;
            (0.0, (ih - sh) * 0.5, iw, sh)
        };
        let src = d2dc::D2D_RECT_F { left: sx, top: sy, right: sx + sw, bottom: sy + sh };
        let dst = d2dc::D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h };
        let _ = self.ctx.DrawBitmap(&bmp, Some(&dst), 1.0, d2d::D2D1_INTERPOLATION_MODE_LINEAR, Some(&src), None);
        true
    }

    /// 始终 center-crop 铺满目标矩形（直播广场封面等：不套用 draw_image_rect 的「留边+同源底」最坏比例分支）。
    unsafe fn draw_image_cover(&self, url: &str, x: f32, y: f32, w: f32, h: f32) -> bool {
        if url.is_empty() || w <= 1.0 || h <= 1.0 {
            return false;
        }
        let Some(bmp1) = self.bitmap_for_url(url) else { return false };
        let bmp: d2d::ID2D1Bitmap = match bmp1.cast::<d2d::ID2D1Bitmap>() {
            Ok(b) => b,
            Err(_) => return false,
        };
        let (iw, ih) = unsafe {
            let sz = bmp.GetSize();
            (sz.width.max(1.0), sz.height.max(1.0))
        };
        let target_ar = w / h;
        let src_ar = iw / ih;
        let (sx, sy, sw, sh) = if src_ar > target_ar {
            let sw = ih * target_ar;
            ((iw - sw) * 0.5, 0.0, sw, ih)
        } else {
            let sh = iw / target_ar;
            (0.0, (ih - sh) * 0.5, iw, sh)
        };
        let src = d2dc::D2D_RECT_F { left: sx, top: sy, right: sx + sw, bottom: sy + sh };
        let dst = d2dc::D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + h };
        let _ = self.ctx.DrawBitmap(&bmp, Some(&dst), 1.0, d2d::D2D1_INTERPOLATION_MODE_LINEAR, Some(&src), None);
        true
    }

    unsafe fn draw_avatar_url(&self, url: &str, cx: f32, cy: f32, r: f32) -> bool {
        if let Some(v) = self.brushes.borrow().get(url) {
            let (br, w, h) = match v {
                Some(c) => (&c.brush, c.w, c.h),
                None => return false,
            };
            let _ = br.SetTransform(&Matrix3x2 {
                M11: (2.0 * r) / w,
                M12: 0.0,
                M21: 0.0,
                M22: (2.0 * r) / h,
                M31: cx - r,
                M32: cy - r,
            });
            let el = d2d::D2D1_ELLIPSE {
                point: d2dc::D2D_POINT_2F { x: cx, y: cy },
                radiusX: r,
                radiusY: r,
            };
            let _ = self.ctx.FillEllipse(&el, br);
            return true;
        }
        let bmp = match self.bitmap_for_url(url) {
            Some(b) => b,
            None => return false,
        };
        let bmp: d2d::ID2D1Bitmap = match bmp.cast::<d2d::ID2D1Bitmap>() {
            Ok(b) => b,
            Err(_) => return false,
        };
        let (w, h) = unsafe {
            let sz = bmp.GetSize();
            (sz.width.max(1.0), sz.height.max(1.0))
        };
        if let Ok(br) = self.ctx.CreateBitmapBrush(&bmp, None, None) {
            let _ = br.SetTransform(&Matrix3x2 {
                M11: (2.0 * r) / w,
                M12: 0.0,
                M21: 0.0,
                M22: (2.0 * r) / h,
                M31: cx - r,
                M32: cy - r,
            });
            let el = d2d::D2D1_ELLIPSE {
                point: d2dc::D2D_POINT_2F { x: cx, y: cy },
                radiusX: r,
                radiusY: r,
            };
            let _ = self.ctx.FillEllipse(&el, &br);
            let mut brushes = self.brushes.borrow_mut();
            if brushes.len() >= 128 {
                if let Some(k) = brushes.keys().next().cloned() {
                    brushes.remove(&k);
                }
            }
            brushes.insert(url.to_string(), Some(CachedAvatar {  brush: br, w, h }));
            return true;
        }
        let _ = bmp;
        false
    }

    unsafe fn draw_avatar(&self, url: &str, name: &str, cx: f32, cy: f32, r: f32) {
        self.fill_circle(cx, cy, r, &self.pal.input);
        if self.draw_avatar_url(url, cx, cy, r) {
            return;
        }
        let initial: String = name.chars().take(1).collect();
        let fs = (r * 0.9).clamp(10.0, 18.0);
        self.text(&initial, fs, 600, 1, 1, false, cx - r, cy - r, 2.0 * r, 2.0 * r, &self.pal.text);
    }


    /// `compact` = 图文作品页的紧凑 rail（D17）：图标 21px、计数 12.5px 且距离更近（见视频拆解 t032.3）。
    unsafe fn draw_rail_item_sized(
        &self,
        cx: f32,
        cy: f32,
        size: f32,
        geom: &d2d::ID2D1PathGeometry,
        count: u64,
        color: &d2d::ID2D1SolidColorBrush,
        compact: bool,
    ) {
        // Official rail: solid white glyph with soft drop shadow, 15px white count ~36px below.
        let ix = cx - size * 0.5;
        let iy = cy - size * 0.5;
        let ss = ui_scale();
        let k = size / 24.0;
        let sh = Matrix3x2 {
            M11: k * ss,
            M12: 0.0,
            M21: 0.0,
            M22: k * ss,
            M31: ix * ss,
            M32: (iy + 1.6) * ss,
        };
        let _ = self.ctx.SetTransform(&sh);
        let _ = self.ctx.FillGeometry(geom, &self.pal.black_a, None);
        let _ = self.ctx.SetTransform(&Matrix3x2 { M11: ss, M12: 0.0, M21: 0.0, M22: ss, M31: 0.0, M32: 0.0 });
        self.icon_fill(geom, ix, iy, size, color);
        let cs = fmt_count(count);
        let rs = size / if compact { 21.0 } else { 30.0 };
        let (fs, off) = if compact { (12.5 * rs, 22.0 * rs) } else { (16.0 * rs, 36.0 * rs) };
        // text_shadow 内部字号会乘 font_scale()（全局 UI 字号档位），旧写死 h=20/w=100 在居中 + CLIP 下会切掉「万/亿」底部笔画；
        // 改为按有效字号放大布局框并保持文本中心 (cy + off) 不变，视觉位置不动、上下不再裁切。
        let eff_fs = fs * font_scale();
        let (tw, th) = rail_count_box_size(eff_fs, rs);
        self.text_shadow(&cs, fs, 500, 1, 1, false, cx - tw * 0.5, cy + off - th * 0.5, tw, th, &self.pal.text);
    }

    unsafe fn draw_listen_icon(&self, cx: f32, cy: f32, size: f32) {
        let ix = cx - size * 0.5;
        let iy = cy - size * 0.5;
        self.icon(&self.icons.headphone, ix, iy, size, &self.pal.text, 2.3);
        let sc = size / 24.0;
        let ly = iy + 10.7 * sc;
        self.fill_rr(ix + 2.7 * sc, ly, 3.8 * sc, 10.5 * sc, 1.9 * sc, &self.pal.text);
        self.fill_rr(ix + 17.5 * sc, ly, 3.8 * sc, 10.5 * sc, 1.9 * sc, &self.pal.text);
    }
}

/// Truncate to fit a single line: CJK full width, ASCII ~0.56 em.
fn fit_text(s: &str, max_w: f32, size: f32) -> String {
    let size = size * font_scale();
    if s.is_empty() || max_w <= size {
        return String::new();
    }
    let mut acc = 0.0f32;
    let mut out = String::new();
    let mut full = true;
    for ch in s.chars() {
        if ch == '\n' || ch == '\r' || ch == '\t' {
            if !out.ends_with(' ') {
                out.push(' ');
            }
            acc += size * 0.3;
            continue;
        }
        let w = if ch.is_ascii() { size * 0.56 } else { size };
        let ell = if acc + w > max_w - size * 0.8 { size } else { 0.0 };
        if acc + w + ell > max_w {
            full = false;
            break;
        }
        out.push(ch);
        acc += w;
    }
    if !full {
        while out.ends_with(' ') {
            out.pop();
        }
        out.push('…');
    }
    out
}

/// 两行标题截断：最多占 `max_w * 2` 宽度，溢出时末尾加省略号（交给 DWrite 自动换行）。
fn fit_title_two(s: &str, size: f32, max_w: f32) -> String {
    let limit = (max_w * 2.0).max(size);
    let mut acc = 0.0f32;
    let mut out = String::new();
    let mut full = true;
    for ch in s.chars() {
        if ch == '\n' || ch == '\r' || ch == '\t' {
            if !out.ends_with(' ') { out.push(' '); }
            acc += size * 0.3;
            continue;
        }
        let w = if ch.is_ascii() { size * 0.56 } else { size };
        let ell = if acc + w > limit - size * 0.8 { size } else { 0.0 };
        if acc + w + ell > limit {
            full = false;
            break;
        }
        out.push(ch);
        acc += w;
    }
    if !full {
        while out.ends_with(' ') { out.pop(); }
        out.push('…');
    }
    out
}

pub fn fmt_rel_time(ts: i64, now: i64) -> String {
    let mut t = ts;
    if t > 1_000_000_000_000 {
        t /= 1000;
    }
    if t <= 0 {
        return String::new();
    }
    let d = now - t;
    if d < 0 {
        return "刚刚".into();
    }
    if d < 60 {
        "刚刚".into()
    } else if d < 3600 {
        format!("{}分钟前", d / 60)
    } else if d < 86400 {
        format!("{}小时前", d / 3600)
    } else if d < 86400 * 7 {
        format!("{}天前", d / 86400)
    } else {
        // UTC+8 civil date
        let z = t + 8 * 3600;
        let days = z.div_euclid(86400);
        let (y, m, dd) = civil_from_days(days);
        format!("{:04}-{:02}-{:02}", y, m, dd)
    }
}

fn civil_from_days(z0: i64) -> (i64, i64, i64) {
    let z = z0 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as i64, d as i64)
}

pub fn fmt_time(sec: f64) -> String {
    let s = if sec.is_finite() && sec > 0.0 { sec.floor() as i64 } else { 0 };
    format!("{}:{:02}", s / 60, s % 60)
}

/// Official control-strip time format: zero-padded mm:ss (e.g. 00:02 / 00:07).
pub fn fmt_time_pad(sec: f64) -> String {
    let s = if sec.is_finite() && sec > 0.0 { sec.floor() as i64 } else { 0 };
    format!("{:02}:{:02}", s / 60, s % 60)
}

pub fn fmt_count(n: u64) -> String {
    if n < 10_000 {
        n.to_string()
    } else if n < 100_000_000 {
        let s = format!("{:.1}", n as f64 / 10_000.0);
        format!("{}万", s.trim_end_matches(".0"))
    } else {
        let s = format!("{:.1}", n as f64 / 100_000_000.0);
        format!("{}亿", s.trim_end_matches(".0"))
    }
}

/// 右侧操作栏计数文本布局框尺寸（逻辑像素）：按已乘过 font_scale() 的有效字号 eff_fs 计算。
/// 高度 ≥ 1.7×有效字号（大于微软雅黑行高约 1.32em + 阴影偏移 1.6px），宽度足够容纳「123.4万」不横向裁切。
pub fn rail_count_box_size(eff_fs: f32, rs: f32) -> (f32, f32) {
    ((eff_fs * 7.5).max(100.0 * rs), (eff_fs * 1.7).max(24.0 * rs))
}

fn title_char_w(c: char, size: f32) -> f32 {
    if c.is_ascii() {
        if c == ' ' {
            size * 0.30
        } else if c.is_ascii_uppercase() {
            size * 0.66
        } else if c.is_ascii_lowercase() {
            size * 0.53
        } else if c.is_ascii_digit() {
            size * 0.56
        } else {
            size * 0.42
        }
    } else {
        size * 1.0
    }
}

// ---- v1.0.92：视频播放页左下角「作者 + 详情 + 声明」版式 --------------------------------
// 版式（与官方截图对齐）：
//   @作者 · 时间
//   正文（可多行，自动换行，完整显示不省略）
//   #话题 #话题 @提及（黄色关键词：整词不拆行、悬停手型+下划线、点击跳转搜索）
//   🔊 作者声明：……
// 全部尺寸按「视频详情文字」档位（font_detail_level）缩放；布局函数同时供绘制与点击命中共用。
pub const DETAIL_AUTHOR_SIZE: f32 = 20.0;
pub const DETAIL_META_SIZE: f32 = 14.5;
pub const DETAIL_DESC_SIZE: f32 = 15.5;
pub const DETAIL_DECL_SIZE: f32 = 12.5;
pub const DETAIL_LINE_H: f32 = 23.5;
/// 视频简介默认收起时最多展示的正文行数（3 行，处于产品要求的 3~4 行区间内，减少遮挡字幕与画面）。
pub const DETAIL_COLLAPSED_LINES: usize = 3;
pub const DETAIL_AUTHOR_H: f32 = 29.0;

#[derive(Clone)]
pub struct DetailRun {
    pub text: String,
    pub x: f32,
    pub w: f32,
    pub yellow: bool,
    pub term: Option<String>,
}

#[derive(Clone)]
pub struct DetailLine {
    pub runs: Vec<DetailRun>,
}

#[derive(Clone)]
pub struct DetailLink {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub term: String,
}

pub struct DetailCaptionLayout {
    pub x: f32,
    pub cap_w: f32,
    pub author_y: f32,
    pub author_h: f32,
    pub desc_y: f32,
    pub desc_line_h: f32,
    pub lines: Vec<DetailLine>,
    pub decl_y: f32,
    pub decl_h: f32,
    pub links: Vec<DetailLink>,
    /// 「展开 / 收起」胶囊按钮矩形（布局坐标，与 links 同基准：绘制/命中再加 slide_dy）；无需折叠时为 None
    pub toggle: Option<(f32, f32, f32, f32)>,
}

/// 关键词边界标点：遇到这些字符结束一个 #话题 / @提及。
fn detail_is_kw_delim(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '#' | '＃' | '@' | '＠' | ',' | '，' | '。' | '.' | '!' | '！' | '?' | '？' | ';' | '；'
                | ':' | '：' | '、' | '(' | '（' | ')' | '）' | '[' | '【' | ']' | '】' | '{' | '}'
                | '<' | '《' | '>' | '》' | '"' | '\'' | '“' | '”' | '‘' | '’' | '…' | '|' | '·'
        )
}

#[derive(Clone)]
struct DetailSeg {
    text: String,
    yellow: bool,
    term: Option<String>,
}

/// 把正文拆成普通片段与黄色关键词片段（#话题 / @提及，含全角形式）。
fn detail_segments(s: &str) -> Vec<DetailSeg> {
    let chars: Vec<char> = s
        .chars()
        .map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c })
        .collect();
    let mut out: Vec<DetailSeg> = Vec::new();
    let mut norm = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        // v1.0.92：# 与 @（含全角）都作为关键词起点；真实文案常见「@甲@乙#话题」紧挨着写，
        // 不再要求 @ 前必须是空白/标点，保证每个提及都能整词变黄、可点击。
        let hash = c == '#' || c == '＃';
        let at = c == '@' || c == '＠';
        if hash || at {
            let mut j = i + 1;
            while j < chars.len() && !detail_is_kw_delim(chars[j]) {
                j += 1;
            }
            if j > i + 1 {
                if !norm.is_empty() {
                    out.push(DetailSeg { text: std::mem::take(&mut norm), yellow: false, term: None });
                }
                let text: String = chars[i..j].iter().collect();
                let term: String = chars[i + 1..j].iter().collect();
                out.push(DetailSeg { text, yellow: true, term: Some(term) });
                i = j;
                continue;
            }
        }
        norm.push(c);
        i += 1;
    }
    if !norm.is_empty() {
        out.push(DetailSeg { text: norm, yellow: false, term: None });
    }
    out
}

fn detail_char_w(c: char, size: f32) -> f32 {
    if c.is_ascii() {
        if c == ' ' {
            size * 0.32
        } else {
            size * 0.60
        }
    } else {
        size
    }
}

fn detail_text_w(s: &str, size: f32) -> f32 {
    s.chars().map(|c| detail_char_w(c, size)).sum()
}

fn layout_detail_lines(title: &str, max_w: f32, size_px: f32) -> Vec<DetailLine> {
    if title.is_empty() {
        return Vec::new();
    }
    let segs = detail_segments(title);
    let mut lines: Vec<DetailLine> = Vec::new();
    let mut cur: Vec<DetailRun> = Vec::new();
    let mut x = 0.0f32;
    let max_w = max_w.max(20.0);
    for seg in segs {
        let seg_w = detail_text_w(&seg.text, size_px);
        if seg.yellow && seg_w <= max_w {
            // 黄色关键词整词换行：当前行放不下时整体挪到下一行，不拆词、不截断。
            if x > 0.0 && x + seg_w > max_w {
                lines.push(DetailLine { runs: std::mem::take(&mut cur) });
                x = 0.0;
            }
            cur.push(DetailRun { text: seg.text.clone(), x, w: seg_w, yellow: true, term: seg.term.clone() });
            x += seg_w;
        } else {
            for ch in seg.text.chars() {
                let cw = detail_char_w(ch, size_px);
                // 中文避头尾：句号/逗号/顿号/右括号等标点不另起一行，放不下时允许略微悬挂在本行末尾。
                let no_line_start = matches!(
                    ch,
                    '，' | '。' | '、' | '；' | '：' | '！' | '？' | '）' | '】' | '》' | '”' | '’' | '…'
                        | ',' | '.' | '!' | '?' | ';' | ':' | ')' | ']' | '}'
                );
                if x + cw > max_w && x > 0.0 && !no_line_start {
                    lines.push(DetailLine { runs: std::mem::take(&mut cur) });
                    x = 0.0;
                    if ch == ' ' {
                        continue;
                    }
                }
                if x == 0.0 && ch == ' ' && !lines.is_empty() {
                    continue;
                }
                let merged = cur.last_mut().filter(|r| r.yellow == seg.yellow && r.term == seg.term);
                if let Some(last) = merged {
                    last.text.push(ch);
                    last.w += cw;
                } else {
                    cur.push(DetailRun { text: ch.to_string(), x, w: cw, yellow: seg.yellow, term: seg.term.clone() });
                }
                x += cw;
            }
        }
    }
    if !cur.is_empty() {
        lines.push(DetailLine { runs: cur });
    }
    lines
}

/// 把一行 runs 截断到 `max_w` 像素内（按字符宽度逐字累加，不拆字、不越界）。
/// 若黄色关键词只露出一部分，被截断片段的 `term` 置为 None，避免半截关键词仍可点击跳搜索。
fn truncate_detail_line(line: &DetailLine, max_w: f32, size_px: f32) -> DetailLine {
    let mut runs: Vec<DetailRun> = Vec::new();
    let mut x = 0.0f32;
    for r in &line.runs {
        if x >= max_w {
            break;
        }
        if x + r.w <= max_w + 0.01 {
            x += r.w;
            runs.push(r.clone());
        } else {
            let mut text = String::new();
            let mut used = 0.0f32;
            for ch in r.text.chars() {
                let cw = detail_char_w(ch, size_px);
                if used + cw > max_w - x {
                    break;
                }
                text.push(ch);
                used += cw;
            }
            if !text.is_empty() {
                runs.push(DetailRun { text, x, w: used, yellow: r.yellow, term: None });
            }
            break;
        }
    }
    DetailLine { runs }
}

/// 计算左下角作者/详情/声明整块的排版、黄色关键词命中矩形与「展开 / 收起」按钮矩形。
/// 需在对应字体档位作用域内调用（`with_font_scale` / `font_scale_guard`），保证绘制与命中一致。
/// - `expanded=false` 且正文超过 `DETAIL_COLLAPSED_LINES` 行：只保留前 `DETAIL_COLLAPSED_LINES` 行，末行预留省略号与「展开」胶囊宽度；
/// - `expanded=true`：显示全部正文，「收起」优先内联末行右侧，放不下时另起一行（额外高度计入 desc_h，不压声明与合集胶囊）；
/// - 正文未超行数时不显示折叠按钮（全部内容已可见，无需切换）。
#[allow(clippy::too_many_arguments)]
pub fn detail_caption_layout(
    cw: f32,
    ch: f32,
    fullscreen: bool,
    comments_open: bool,
    immersive: bool,
    title: &str,
    declaration: &str,
    collection: &str,
    image_post: bool,
    expanded: bool,
) -> DetailCaptionLayout {
    let (sx, sy, sw, sh) = if immersive {
        stage_rect_imm(cw, ch, comments_open)
    } else {
        stage_rect(cw, ch, fullscreen, comments_open)
    };
    let sc = font_scale();
    let cap_x = sx + 20.0;
    let cap_w = if immersive { 480.0 } else { (sw * 0.60).max(80.0) };
    let bar_top = sy + sh - CTRL_H;
    let bottom = bar_top - if image_post { 10.0 } else if immersive { 42.0 } else { 26.0 };
    let has_coll = !collection.is_empty();
    let block_bottom = if image_post || !has_coll {
        bottom
    } else {
        // 合集胶囊固定在进度条上方 (y = bar_top - 76, h = 34)，详情块贴在胶囊上方。
        bar_top - 76.0 - 10.0
    };
    let author_h = DETAIL_AUTHOR_H * sc;
    let line_h = DETAIL_LINE_H * sc;
    let ts = DETAIL_DESC_SIZE * sc;
    let all_lines = layout_detail_lines(title, cap_w, ts);
    let over_limit = all_lines.len() > DETAIL_COLLAPSED_LINES;
    let label = if expanded { "收起" } else { "展开" };
    let pill_w = detail_text_w(label, ts) + 24.0 * sc;
    let gap_after = 8.0 * sc;
    let ellipsis_w = detail_char_w('…', ts);

    // toggle_rel = (相对 cap_x 的 x, 相对 desc_y 的 y, w, h)，先算相对几何再定 desc_y，避免循环依赖。
    let mut toggle_rel: Option<(f32, f32, f32, f32)> = None;
    let mut extra_h = 0.0f32;
    let lines: Vec<DetailLine> = if !expanded && over_limit {
        let mut v: Vec<DetailLine> = all_lines.into_iter().take(DETAIL_COLLAPSED_LINES).collect();
        // 末行右侧给「… + 展开胶囊」留足宽度，右缘严格收在 cap_w 内。
        let reserve = ellipsis_w + gap_after + pill_w + 8.0 * sc;
        let max_last_w = (cap_w - reserve).max(20.0 * sc);
        if let Some(last) = v.last_mut() {
            *last = truncate_detail_line(last, max_last_w, ts);
            let last_w: f32 = last.runs.iter().map(|r| r.w).sum();
            last.runs.push(DetailRun { text: "…".into(), x: last_w, w: ellipsis_w, yellow: false, term: None });
            let rel_x = last_w + ellipsis_w + gap_after;
            toggle_rel = Some((rel_x, (DETAIL_COLLAPSED_LINES - 1) as f32 * line_h, pill_w, line_h));
        }
        v
    } else {
        all_lines
    };

    if toggle_rel.is_none() && expanded && over_limit {
        if let Some(last) = lines.last() {
            let last_w: f32 = last.runs.iter().map(|r| r.w).sum();
            if last_w + gap_after + pill_w <= cap_w {
                toggle_rel = Some((last_w + gap_after, (lines.len() - 1) as f32 * line_h, pill_w, line_h));
            } else {
                toggle_rel = Some((0.0, lines.len() as f32 * line_h, pill_w, line_h));
                extra_h = line_h;
            }
        }
    }

    let desc_h = lines.len() as f32 * line_h + extra_h;
    let gap1 = 6.0 * sc;
    let has_decl = !declaration.is_empty();
    let gap2 = if has_decl && desc_h > 0.0 { 4.0 * sc } else { 0.0 };
    let decl_h = if has_decl { 20.0 * sc } else { 0.0 };
    let total = author_h + gap1 + desc_h + gap2 + decl_h;
    let top = block_bottom - total;
    let desc_y = top + author_h + gap1;
    let decl_y = desc_y + desc_h + gap2;
    let toggle = toggle_rel.map(|(rx, ry, w, h)| (cap_x + rx, desc_y + ry, w, h));
    let mut links = Vec::new();
    for (li, line) in lines.iter().enumerate() {
        for run in &line.runs {
            if run.yellow {
                if let Some(term) = &run.term {
                    if !term.is_empty() {
                        links.push(DetailLink {
                            x: cap_x + run.x,
                            y: desc_y + li as f32 * line_h,
                            w: run.w.max(8.0),
                            h: line_h,
                            term: term.clone(),
                        });
                    }
                }
            }
        }
    }
    DetailCaptionLayout {
        x: cap_x,
        cap_w,
        author_y: top,
        author_h,
        desc_y,
        desc_line_h: line_h,
        lines,
        decl_y,
        decl_h,
        links,
        toggle,
    }
}

/// 左下角黄色关键词点击命中：返回去掉 #/@ 前缀的搜索关键词（仅命中当前可见正文行中的关键词）。
#[allow(clippy::too_many_arguments)]
pub fn detail_keyword_at(
    cw: f32,
    ch: f32,
    fullscreen: bool,
    comments_open: bool,
    immersive: bool,
    title: &str,
    declaration: &str,
    collection: &str,
    image_post: bool,
    expanded: bool,
    mx: f32,
    my: f32,
) -> Option<String> {
    let lay = detail_caption_layout(cw, ch, fullscreen, comments_open, immersive, title, declaration, collection, image_post, expanded);
    lay.links
        .iter()
        .rev()
        .find(|l| mx >= l.x - 2.0 && mx <= l.x + l.w + 2.0 && my >= l.y && my <= l.y + l.h)
        .map(|l| l.term.clone())
}

/// 左下角「展开 / 收起」胶囊点击命中：与 detail_caption_layout 返回的 toggle 矩形完全一致（叠加切视频滑动偏移 slide_dy）。
#[allow(clippy::too_many_arguments)]
pub fn detail_toggle_at(
    cw: f32,
    ch: f32,
    fullscreen: bool,
    comments_open: bool,
    immersive: bool,
    title: &str,
    declaration: &str,
    collection: &str,
    image_post: bool,
    expanded: bool,
    slide_dy: f32,
    mx: f32,
    my: f32,
) -> bool {
    let lay = detail_caption_layout(cw, ch, fullscreen, comments_open, immersive, title, declaration, collection, image_post, expanded);
    lay.toggle
        .map(|t| mx >= t.0 && mx <= t.0 + t.2 && my >= t.1 + slide_dy && my <= t.1 + t.3 + slide_dy)
        .unwrap_or(false)
}

/// 1.0.21：下拉框几何自检（确认「不要太长也不要太宽」且不越界）。
///
/// 判定：
///   1. 宽度在 78..=116（紧凑，不铺满面板 304 宽）；
///   2. 高度 = 8 + count*30 + 8（4 项 = 136，3 项 = 106），不超过 150；
///   3. 完全落在设置面板左右边界内；
///   4. 完全落在窗口内（不超出 ch）。
pub fn dropdown_geometry_selftest() -> Result<(), String> {
    let mut fails: Vec<String> = Vec::new();
    for &ch in &[600.0f32, 720.0, 900.0, 1200.0] {
        for &(anchor, count, w_hint) in &[
            (2usize, 4usize, 96.0f32),
            (3usize, 3usize, 96.0f32),
        ] {
            let (x, y, w, h) = settings_dropdown_rect(ch, anchor, count, w_hint);
            let (px, _, _pw, _) = settings_menu_rect(ch);
            if !(88.0..=120.0).contains(&w) {
                fails.push(format!("ch={} anchor={} 宽度 {:.0} 超出 88..120", ch, anchor, w));
            }
            if h > 150.0 {
                fails.push(format!("ch={} anchor={} 高度 {:.0} > 150", ch, anchor, h));
            }
            // 1.0.21：下拉框允许向面板右侧外展开（原生 select 行为），
            // 只要求不超出窗口且不压住左侧导航栏。
            if x < px - 0.5 {
                fails.push(format!(
                    "ch={} anchor={} 左越界: x={:.0} < 面板左 {:.0}",
                    ch, anchor, x, px
                ));
            }
            if x + w > 1500.0 {
                fails.push(format!("ch={} anchor={} 右越界: {:.0} > 1500", ch, anchor, x + w));
            }
            if y < 0.0 || y + h > ch + 0.5 {
                fails.push(format!("ch={} anchor={} 垂直越界: y={:.0}..{:.0}", ch, anchor, y, y + h));
            }
        }
    }
    if fails.is_empty() {
        println!("[dropdown] RESULT=PASS 几何紧凑且不越界（宽 96 / 高 106~136 / 可向面板右侧展开）");
        Ok(())
    } else {
        for f in &fails {
            println!("[dropdown] FAIL {}", f);
        }
        Err(format!("{} 项几何自检失败", fails.len()))
    }
}

#[cfg(test)]
mod detail_caption_tests {
    use super::*;

    #[test]
    fn keywords_include_adjacent_mentions_and_tags() {
        let segs = detail_segments("第173集：来了！@高佬杰@66酱#阿山食乜能 #牛头。");
        let yellow: Vec<&str> = segs.iter().filter(|s| s.yellow).map(|s| s.text.as_str()).collect();
        assert_eq!(yellow, vec!["@高佬杰", "@66酱", "#阿山食乜能", "#牛头"]);
        let terms: Vec<&str> = segs.iter().filter_map(|s| s.term.as_deref()).collect();
        assert_eq!(terms, vec!["高佬杰", "66酱", "阿山食乜能", "牛头"]);
    }

    #[test]
    fn layout_keeps_keywords_whole_and_font_scale_changes_layout() {
        let title = "第320集：魏延，将要重做，12月22号，更新爆料，魏延，老诸葛，将要重新评估。那么，天下盾削弱了，周瑜都督弓，笑到最后。另外，张飞，张苞，小幅加强，具体等22号，谜底揭晓 #三国志战略版 #三战创作者计划 #三国志战略版攻略";
        let small = with_font_scale(0, || {
            detail_caption_layout(1280.0, 720.0, false, false, false, title, "个人观点，仅供参考", "", false, true)
        });
        let large = with_font_scale(2, || {
            detail_caption_layout(1280.0, 720.0, false, false, false, title, "个人观点，仅供参考", "", false, true)
        });
        assert!(large.lines.len() > small.lines.len(), "larger font should wrap into more lines when expanded");
        assert_eq!(small.links.len(), 3);
        assert!(small.links.iter().all(|l| l.w >= 8.0 && !l.term.is_empty() && l.x >= 180.0));
        // 整词命中：点关键词内部返回去掉 #/@ 前缀的搜索词
        let l0 = &small.links[0];
        let hit = with_font_scale(0, || {
            detail_keyword_at(1280.0, 720.0, false, false, false, title, "个人观点，仅供参考", "", false, true, l0.x + 3.0, l0.y + 5.0)
        });
        assert_eq!(hit.as_deref(), Some("三国志战略版"));
    }

    #[test]
    fn long_caption_collapses_to_three_lines_with_inline_toggle() {
        // 模拟图 1 的长篇书摘简介（多话题 + 多段落），1280 宽下远超 3 行
        let title = format!(
            "{} #折叠线之后隐藏话题XYZ",
            concat!(
                "第25集：米哈里·契克森米哈赖《心流》精读 看完视频，你比90%的人更懂“积极心理学” ",
                "#心理学 #认知 #精读好书 #启发 内容摘要：1.核心命题：幸福不是直接追求来的，而是全身心投入一件热爱的事时悄悄降临的副产品；",
                "最满足的时刻往往是把体能智力发挥到极致，而非躺平享乐。2.不快乐的根源：世界不围绕欲望转，欲望随条件不断膨胀，外在文化与信仰的庇护失灵。",
                "3.注意力即自我：注意力是有限的精神能量，决定什么资讯进入意识、什么资讯被排除在外，体验质量取决于注意力投向何处。",
                "4.精神熵：焦虑愤怒等情绪强迫注意力转向错误方向，造成内在失序；心流则是意识井然有序的最优状态。",
                "5.心流条件：明确目标、即时反馈、挑战与技巧平衡。6.黄金比例：心流出现在无聊与焦虑之间。",
                "7.享乐与乐趣：享乐是被动满足需求，不带来成长；乐趣是超越制约完成做不到的事。",
                "8.生命统一：把整个生命串成统一心流需要方向、决心与和谐。"
            )
        );
        for &level in &[0u8, 1, 2] {
            with_font_scale(level, || {
                let collapsed = detail_caption_layout(1280.0, 720.0, false, false, false, &title, "个人观点，仅供参考", "", false, false);
                assert_eq!(collapsed.lines.len(), DETAIL_COLLAPSED_LINES, "默认收起应展示 3 行 level={level}");
                let tr = collapsed.toggle.expect("超长简介收起态应有展开按钮");
                assert!(tr.0 >= collapsed.x && tr.0 + tr.2 <= collapsed.x + collapsed.cap_w + 0.01, "按钮右缘不能超出简介宽度");
                assert!(tr.1 >= collapsed.desc_y && tr.1 + tr.3 <= collapsed.desc_y + collapsed.lines.len() as f32 * collapsed.desc_line_h + 0.5);
                let last = collapsed.lines.last().unwrap();
                let last_end: f32 = last.runs.iter().map(|r| r.x + r.w).fold(0.0f32, f32::max);
                assert!(last_end + 4.0 <= tr.0, "末行正文与按钮不能重叠 last_end={last_end} tr0={}", tr.0);
                assert_eq!(last.runs.last().unwrap().text, "…");
                let (mx, my) = (tr.0 + tr.2 * 0.5, tr.1 + tr.3 * 0.5);
                assert!(detail_toggle_at(1280.0, 720.0, false, false, false, &title, "个人观点，仅供参考", "", false, false, 0.0, mx, my));
                assert!(!detail_toggle_at(1280.0, 720.0, false, false, false, &title, "个人观点，仅供参考", "", false, false, 0.0, mx, my + 80.0));
                let expanded = detail_caption_layout(1280.0, 720.0, false, false, false, &title, "个人观点，仅供参考", "", false, true);
                let full_count = layout_detail_lines(&title, collapsed.cap_w, DETAIL_DESC_SIZE * font_scale()).len();
                assert_eq!(expanded.lines.len(), full_count);
                assert!(expanded.lines.len() > DETAIL_COLLAPSED_LINES);
                let etr = expanded.toggle.expect("展开态应有收起按钮");
                assert!(etr.0 + etr.2 <= expanded.x + expanded.cap_w + 0.01, "收起按钮右缘不越界");
                assert!(etr.1 + etr.3 <= expanded.decl_y + 0.5, "收起按钮不能与作者声明重叠");
                assert!((expanded.decl_y + expanded.decl_h - (collapsed.decl_y + collapsed.decl_h)).abs() < 0.01, "展开/收起底部锚点保持一致");
                assert!(expanded.links.iter().any(|l| l.term == "折叠线之后隐藏话题XYZ"), "展开态末尾话题应可见可点");
                assert!(collapsed.links.iter().all(|l| l.term != "折叠线之后隐藏话题XYZ"), "收起态不应暴露被折行隐藏的话题");
                for l in &collapsed.links {
                    assert!(l.y + l.h <= collapsed.desc_y + collapsed.lines.len() as f32 * collapsed.desc_line_h + 0.5);
                }
            });
        }
    }

    #[test]
    fn short_caption_has_no_toggle_and_half_keyword_never_links() {
        with_font_scale(1, || {
            let short = "短简介 #话题";
            let l1 = detail_caption_layout(1280.0, 720.0, false, false, false, short, "", "", false, false);
            assert_eq!(l1.lines.len(), 1);
            assert!(l1.toggle.is_none(), "不足 3 行的短简介不显示展开按钮");
            assert!(detail_caption_layout(1280.0, 720.0, false, false, false, short, "", "", false, true).toggle.is_none());

            let filler = "甲".repeat(150);
            let title = format!("{} #这是一个非常非常长的话题标签需要跨行换行或者落在第三行末尾被截断 {}", filler, "正文继续".repeat(40));
            let c = detail_caption_layout(1280.0, 720.0, false, false, false, &title, "", "", false, false);
            assert_eq!(c.lines.len(), DETAIL_COLLAPSED_LINES);
            for line in &c.lines {
                for r in &line.runs {
                    if r.yellow && r.term.is_some() {
                        assert!(r.text.starts_with('#'), "可点黄色 run 必须是完整保留的词: {}", r.text);
                    }
                }
            }
            for l in &c.links {
                let mx = l.x + l.w * 0.5;
                let my = l.y + l.h * 0.5;
                assert_eq!(detail_keyword_at(1280.0, 720.0, false, false, false, &title, "", "", false, false, mx, my).as_deref(), Some(l.term.as_str()));
            }
        });
    }

    #[test]
    fn rail_count_box_grows_with_effective_font_and_keeps_center() {
        // 默认档位 font_ui=1 -> font_scale=1.15，旧框高 20 远小于 16*1.15=18.4px 字号的行高（约 24px），导致「万」底被裁
        for &(eff_fs, rs) in &[(16.0f32, 1.0f32), (18.4, 1.0), (21.12, 1.0), (25.344, 1.2), (16.4, 0.85)] {
            let (tw, th) = rail_count_box_size(eff_fs, rs);
            assert!(th >= eff_fs * 1.7 - 0.01, "布局框高需留足行高与阴影余量 eff_fs={eff_fs} th={th}");
            assert!(th > eff_fs * 1.32, "必须大于微软雅黑行高（约 1.32em）");
            assert!(tw >= eff_fs * 5.5, "宽度需容纳 17.4万 / 123.4万 等文案");
        }
        let (tw, th) = rail_count_box_size(18.4, 1.0);
        assert!(tw > 100.0 && th > 24.0);
    }
}

#[cfg(test)]
mod danmaku_layout_tests {
    use super::{layout_danmaku, DM_LANE_GAP_PX};

    fn assert_no_lane_overlap(slots: &[super::DmSlot], lanes: usize, speed: f32) {
        let speed = (speed.max(1.0)) as f64;
        let gap = DM_LANE_GAP_PX as f64;
        for lane in 0..lanes {
            let mut items: Vec<&super::DmSlot> = slots.iter().filter(|s| s.lane == lane).collect();
            items.sort_by(|a, b| a.t.total_cmp(&b.t));
            for pair in items.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                // Next item may enter only after previous tail + gap has cleared the right edge.
                let earliest = a.t + (a.w as f64 + gap) / speed;
                assert!(
                    b.t + 1e-6 >= earliest,
                    "lane {} overlap: prev t={} w={} -> earliest={} but next t={} (delta={})",
                    lane,
                    a.t,
                    a.w,
                    earliest,
                    b.t,
                    earliest - b.t
                );
            }
            // Screen-space invariant: at every item's start, the previous item's tail is <= right edge - gap.
            let sw = 1100.0f64;
            for pair in items.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                let tail_x_at_b = sw + a.w as f64 - (b.t - a.t) * speed;
                assert!(
                    tail_x_at_b <= sw - gap + 1e-3,
                    "lane {} entry collision: prev tail x={} at next start t={}",
                    lane,
                    tail_x_at_b,
                    b.t
                );
            }
        }
    }

    #[test]
    fn dense_full_lanes_drop_instead_of_overlap() {
        // 120 comments packed into 1.2 s across 16 lanes: without the full-lane gate the old
        // greedy min(free) planner stacked many of them on busy lanes.
        let mut items = Vec::new();
        for i in 0..120u64 {
            items.push((i * 10, format!("这是一条很长的测试弹幕用于占满轨道 {}", i)));
        }
        let lanes = 16usize;
        let speed = 150.0f32;
        let slots = layout_danmaku(&items, lanes, 15.0, 1100.0, speed);
        assert!(slots.len() < items.len(), "expected full-lane drops under dense burst");
        assert!(!slots.is_empty());
        assert!(slots.iter().all(|s| s.lane < lanes));
        assert_no_lane_overlap(&slots, lanes, speed);
    }

    #[test]
    fn all_lanes_busy_same_timestamp_drops_overflow() {
        // Same timestamp: exactly `lanes` items fit (one per fresh lane), the rest are dropped.
        let mut items = Vec::new();
        for i in 0..(16 + 9u64) {
            items.push((5_000, format!("同时出现弹幕 {}", i)));
        }
        let slots = layout_danmaku(&items, 16, 15.0, 1100.0, 150.0);
        assert_eq!(slots.len(), 16, "one item per lane, overflow must be dropped");
        let mut used: Vec<usize> = slots.iter().map(|s| s.lane).collect();
        used.sort_unstable();
        used.dedup();
        assert_eq!(used.len(), 16);
        assert_no_lane_overlap(&slots, 16, 150.0);
    }

    #[test]
    fn sparse_comments_are_all_kept() {
        let mut items = Vec::new();
        for i in 0..12u64 {
            items.push((i * 2_500, format!("稀疏弹幕 {}", i)));
        }
        let slots = layout_danmaku(&items, 16, 15.0, 1100.0, 150.0);
        assert_eq!(slots.len(), items.len());
        assert_no_lane_overlap(&slots, 16, 150.0);
    }

    #[test]
    fn lanes_reopen_after_tail_clears() {
        let mut items = vec![(0u64, "第一条弹幕".to_string())];
        let first = layout_danmaku(&items, 1, 15.0, 1100.0, 150.0);
        assert_eq!(first.len(), 1);
        let clear_at = first[0].t + (first[0].w as f64 + DM_LANE_GAP_PX as f64) / 150.0;
        // Just before clearance: still busy -> dropped (not stacked).
        items.push(((clear_at * 1000.0 - 2.0).max(0.0) as u64, "第二条弹幕".to_string()));
        let still_busy = layout_danmaku(&items, 1, 15.0, 1100.0, 150.0);
        assert_eq!(still_busy.len(), 1);
        // After clearance: lane accepts the next item.
        items.pop();
        items.push(((clear_at * 1000.0 + 2.0) as u64, "第二条弹幕".to_string()));
        let reopened = layout_danmaku(&items, 1, 15.0, 1100.0, 150.0);
        assert_eq!(reopened.len(), 2);
        assert_no_lane_overlap(&reopened, 1, 150.0);
    }
}

#[cfg(test)]
mod search_layout_tests {
    use super::*;

    #[test]
    fn disc_layout_orders_history_guess_hot() {
        let hist: Vec<String> = vec!["甲".into(), "乙乙乙".into(), "丙".into()];
        let lay = search_disc_layout(1280.0, false, false, &hist, 9, 6);
        assert!(lay.any());
        assert_eq!(lay.hist_chips.len(), 3);
        assert!(lay.has_guess);
        assert_eq!(lay.guess_cells.len(), 9);
        assert_eq!(lay.hot_rows.len(), 6);
        let hist_bottom = lay.hist_chips.iter().map(|c| c.1 + c.3).fold(0.0f32, f32::max);
        assert!(hist_bottom <= lay.guess_title_y + 0.1);
        let guess_bottom = lay.guess_cells.iter().map(|c| c.1 + c.3).fold(0.0f32, f32::max);
        assert!(guess_bottom <= lay.hot_title_y + 0.1);
        let last_hot = lay.hot_rows.last().unwrap();
        assert!(last_hot.1 + last_hot.3 <= lay.panel.1 + lay.panel.3 + 0.1);
        assert!((lay.guess_cells[0].1 - lay.guess_cells[2].1).abs() < 0.01);
        assert!(lay.guess_cells[3].1 > lay.guess_cells[0].1);
        assert!(lay.panel.1 > 0.0 && lay.panel.2 > 200.0 && lay.panel.3 > 100.0);
    }

    #[test]
    fn disc_layout_counts_clamped() {
        let hist: Vec<String> = (0..20).map(|i| format!("历史词条{}", i)).collect();
        let lay = search_disc_layout(1280.0, true, false, &hist, 50, 50);
        assert!(lay.hist_chips.len() <= SEARCH_DISC_HIST_MAX);
        assert!(lay.guess_cells.len() <= SEARCH_GUESS_MAX);
        assert!(lay.hot_rows.len() <= SEARCH_DISC_HOT_MAX);
        let empty = search_disc_layout(1280.0, false, false, &[], 0, 0);
        assert!(!empty.any());
    }

    #[test]
    fn guess_match_rules() {
        assert!(guess_word_matched("xqc整ai驯化", "xqc 被ai驯化"));
        assert!(guess_word_matched("xqc整ai驯化", "xqc"));
        assert!(guess_word_matched("三国志战略版", "三国志战略版试玩"));
        assert!(!guess_word_matched("", "三国志战略版"));
        assert!(!guess_word_matched("xqc", "猫爪棉拖"));
    }

    #[test]
    fn author_grid_is_three_columns() {
        let (w, h) = author_grid_metrics(360.0);
        let (x0, y0, _, _) = author_grid_card_rect(1280.0, 720.0, false, 0, 0.0);
        let (x1, _, _, _) = author_grid_card_rect(1280.0, 720.0, false, 1, 0.0);
        let (x2, y2, _, _) = author_grid_card_rect(1280.0, 720.0, false, 2, 0.0);
        let (x3, y3, _, _) = author_grid_card_rect(1280.0, 720.0, false, 3, 0.0);
        assert!((h / w - 4.0 / 3.0).abs() < 0.001);
        assert!(x1 - x0 > w);
        assert!(x2 > x1);
        assert!(y2 == y0);
        assert_eq!(x3, x0);
        assert!(y3 > y2);
        let (_xs, ys, _, _) = author_grid_card_rect(1280.0, 720.0, false, 0, 40.0);
        assert!((ys - (y0 - 40.0)).abs() < 0.01);
        assert_eq!(author_grid_total_h(1280.0, 720.0, false, 0), 0.0);
        assert!(author_grid_total_h(1280.0, 720.0, false, 7) > AUTHOR_HEADER_H);
    }
}

/// 导航逻辑收口：左导航可见性唯一判据 + 「关注直播」浮层锚点。
#[cfg(test)]
mod fullscreen_exit_tests {
    use super::*;

    #[test]
    fn top_exit_button_is_centered_and_zone_gates_visibility() {
        let r = fullscreen_exit_button_rect(1350.0);
        assert!((r.0 + r.2 * 0.5 - 675.0).abs() < 0.01);
        assert_eq!(r.1, FULLSCREEN_EXIT_BTN_TOP);
        assert_eq!(r.2, FULLSCREEN_EXIT_BTN_D);
        assert_eq!(r.3, FULLSCREEN_EXIT_BTN_D);
        assert!(fullscreen_exit_top_hover(Some((675.0, 0.0))));
        assert!(fullscreen_exit_top_hover(Some((675.0, FULLSCREEN_EXIT_ZONE_H))));
        assert!(!fullscreen_exit_top_hover(Some((675.0, FULLSCREEN_EXIT_ZONE_H + 1.0))));
        assert!(!fullscreen_exit_top_hover(None));
    }
}

#[cfg(test)]
mod nav_layout_tests {
    use super::*;

    #[test]
    fn nav_hidden_on_search_and_immersive_without_drawer() {
        // 普通页面：常规左导航
        let main = nav_layout(false, false, false, false, false, 0.0);
        assert_eq!(main, NavLayout::Main { ox: 0.0 });
        assert_eq!(nav_item_rect_in(main, 3), Some(nav_item_rect(3)));
        assert_eq!(nav_item_rect_in(main, 2), None);
        // 搜索页：D9 抽屉关闭时无左导航 → 导航项全部不可命中
        let sp_closed = nav_layout(false, true, false, false, false, -NAV_W);
        assert_eq!(sp_closed, NavLayout::Hidden);
        assert!(nav_item_rect_in(sp_closed, 3).is_none());
        // 搜索页抽屉滑入中：按偏移命中原导航项
        let sp_open = nav_layout(false, true, false, false, true, -60.0);
        let r = nav_item_rect_in(sp_open, 3).unwrap();
        assert!((r.0 - (nav_item_rect(3).0 - 60.0)).abs() < 0.01);
        // 沉浸详情页：抽屉关闭 → 左边缘空白（用户截图里的误弹场景）
        let im_closed = nav_layout(false, false, true, false, false, 0.0);
        assert_eq!(im_closed, NavLayout::Hidden);
        assert!(nav_item_rect_in(im_closed, 3).is_none());
        // 沉浸详情页：返回箭头抽屉打开 → 抽屉几何
        let im_open = nav_layout(false, false, true, true, false, 0.0);
        assert_eq!(im_open, NavLayout::Drawer);
        assert_eq!(nav_item_rect_in(im_open, 3), Some(drawer_item_rect(3)));
        // 全屏/小窗：无论如何都隐藏
        assert_eq!(nav_layout(true, false, false, false, false, 0.0), NavLayout::Hidden);
        assert_eq!(nav_layout(true, false, true, true, true, 0.0), NavLayout::Hidden);
    }

    #[test]
    fn follow_live_panel_anchor_follows_layout() {
        let m = follow_live_panel_rect(1280.0, 720.0, 3, NavLayout::Main { ox: 0.0 });
        assert!((m.0 - (nav_item_rect(3).0 + nav_item_rect(3).2 + 4.0)).abs() < 0.01);
        let d = follow_live_panel_rect(1280.0, 720.0, 3, NavLayout::Drawer);
        assert!((d.0 - (drawer_item_rect(3).0 + drawer_item_rect(3).2 + 4.0)).abs() < 0.01);
        let s = follow_live_panel_rect(1280.0, 720.0, 3, NavLayout::Main { ox: -NAV_W });
        assert!((s.0 - (m.0 - NAV_W)).abs() < 0.01);
        let (rx, _, rw, _) = follow_live_row_rect(1280.0, 720.0, 3, 0, NavLayout::Drawer);
        assert!((rx - (d.0 + 6.0)).abs() < 0.01);
        assert!((rw - (d.2 - 12.0)).abs() < 0.01);
    }
}

#[cfg(test)]
mod live_room_chrome_tests {
    use super::*;

    #[test]
    fn live_back_and_anchor_capsule_keep_clear_gap() {
        for &cw in &[1280.0f32, 1920.0, 2560.0] {
            let k = live_k(cw);
            let b = live_back_rect(cw);
            let cap = live_anchor_capsule_rect_ex(cw, true);
            assert!(b.0 + b.2 < cap.0, "返回键必须在胶囊左侧留出间隙 cw={cw}");
            // 头像圆左缘（LIVE_ANCHOR_X+38-24）与返回键右缘净距 ≥ 20k（修复前是 0，几乎贴脸）
            let avatar_left = (LIVE_ANCHOR_X + 38.0 - 24.0) * k;
            assert!(avatar_left - (b.0 + b.2) >= 20.0 * k - 0.01);
            // 胶囊内控件都在胶囊范围内，且按顺序互不重叠
            let fp = live_follow_pill_rect_ex(cw, false);
            let more = live_more_rect_ex(cw, false);
            // 未关注态：胶囊阴影右缘紧贴「…」按钮右缘（头像 → 三点按钮范围），不再多出一截空阴影
            let cap_off = live_anchor_capsule_rect_ex(cw, false);
            assert!((cap_off.0 - cap.0).abs() < 0.01 && (cap_off.1 - cap.1).abs() < 0.01 && (cap_off.3 - cap.3).abs() < 0.01);
            assert!((cap_off.0 + cap_off.2 - (more.0 + more.2)).abs() < 0.01, "未关注胶囊右缘应贴三点按钮右缘 cw={cw}");
            assert!(fp.0 > cap_off.0 && fp.0 + fp.2 < cap_off.0 + cap_off.2);
            assert!(more.0 >= fp.0 + fp.2);
            assert!(more.0 + more.2 <= cap_off.0 + cap_off.2 + 0.01);
            let fp2 = live_follow_pill_rect_ex(cw, true);
            let mem = live_member_pill_rect(cw);
            let more2 = live_more_rect_ex(cw, true);
            assert!(mem.0 >= fp2.0 + fp2.2);
            assert!(more2.0 >= mem.0 + mem.2);
            assert!(more2.0 + more2.2 <= cap.0 + cap.2 + 0.01);
            assert!((cap.0 + cap.2 - (more2.0 + more2.2)).abs() < 0.01, "已关注胶囊右缘应贴三点按钮右缘 cw={cw}");
        }
    }

    #[test]
    fn live_ctl_row_adds_chat_font_pill_without_overlap() {
        for &cw in &[1280.0f32, 1920.0, 2560.0] {
            let row = live_ctl_row(cw, 900.0, "原画 2M", true);
            assert!(row.font.2 > 0.0, "正常窗口应显示评论区字号胶囊 cw={cw}");
            assert!(row.qual.0 + row.qual.2 <= row.font.0, "清晰度胶囊不能压到字号胶囊 cw={cw}");
            assert!(row.font.0 + row.font.2 <= row.dm.0, "字号胶囊不能压到弹幕按钮 cw={cw}");
            assert!(row.qual.0 >= live_refresh_rect(cw, 900.0).0 + live_refresh_rect(cw, 900.0).2 + 8.0 * live_k(cw) - 0.01);
        }
        // 极端窄视频区（960 宽 + 侧栏拉到最大）：字号胶囊自动收起，清晰度胶囊仍不压左下按钮
        let cw = 960.0;
        let old = live_panel_width_setting();
        let eff = set_live_panel_width_drag(cw, 9999.0);
        let row = live_ctl_row(cw, 900.0, "蓝光 1080P60", true);
        let rr = live_refresh_rect(cw, 900.0);
        assert!(row.qual.0 >= rr.0 + rr.2 + 8.0 * live_k(cw) - 0.01, "窄视频区清晰度胶囊压到左下按钮 qual={:?} eff={eff}", row.qual);
        if eff > 430.0 {
            assert_eq!(row.font.2, 0.0, "放不下时字号胶囊应收起");
        }
        set_live_panel_width(old);
    }

    #[test]
    fn live_chat_scroll_geom_clamps_and_shows_scrollbar() {
        let cw = 2560.0;
        let ch = 1440.0;
        let chats: Vec<LiveChatUi> = (0..60)
            .map(|_| LiveChatUi { user: "观众", text: "这是一条用于验证直播间评论区滚动与滚动条的评论" })
            .collect();
        // 贴底跟随：y0 等于 max_scroll，滚动条滑块位于轨道底部
        let g = live_chat_scroll_geom(cw, ch, &chats, 0, 0.0, true);
        assert!(g.scrollable());
        assert!((g.y0 - g.max_scroll).abs() < 0.01);
        assert!(g.track.3 > 0.0 && g.thumb.3 > 0.0 && g.thumb.3 < g.track.3);
        assert!(g.thumb.1 + g.thumb.3 <= g.track.1 + g.track.3 + 0.01);
        let bottom_gap = (g.track.1 + g.track.3) - (g.thumb.1 + g.thumb.3);
        // 上滚到顶：y0=0，滑块到轨道顶部
        let g_top = live_chat_scroll_geom(cw, ch, &chats, 0, 0.0, false);
        assert!(g_top.y0.abs() < 0.01);
        assert!((g_top.thumb.1 - g_top.track.1).abs() < 0.01);
        assert!(bottom_gap < 1.0);
        // 越界输入夹在 [0, max_scroll]
        let g_over = live_chat_scroll_geom(cw, ch, &chats, 0, 999999.0, false);
        assert!((g_over.y0 - g.max_scroll).abs() < 0.01);
        let g_neg = live_chat_scroll_geom(cw, ch, &chats, 0, -50.0, false);
        assert!(g_neg.y0.abs() < 0.01);
        // 滑块热区：点在滑块上 → Some(true)，轨道空白 → Some(false)
        let mid_thumb = (g.thumb.0 + g.thumb.2 * 0.5, g.thumb.1 + g.thumb.3 * 0.5);
        assert_eq!(g.scrollbar_hit(mid_thumb.0, mid_thumb.1), Some(true));
        assert_eq!(g.scrollbar_hit(g.track.0 + g.track.2 * 0.5, g.track.1 + 2.0), Some(false));
        // 更大字号：同样消息总高度增大，滑块更短
        let g_big = live_chat_scroll_geom(cw, ch, &chats, 1, 0.0, true);
        assert!(g_big.max_scroll > g.max_scroll + 1.0);
        assert!(g_big.thumb.3 < g.thumb.3);
        // 消息少时不可滚动，不显示滚动条
        let few = &chats[..2];
        let g_few = live_chat_scroll_geom(cw, ch, few, 0, 0.0, true);
        assert!(!g_few.scrollable());
        assert_eq!(g_few.scrollbar_hit(g_few.track.0, g_few.track.1), None);
        // 单条消息高度随字号档位放大
        let h0 = live_chat_msg_height(cw, ch, "观众", "测试评论内容", 0);
        let h1 = live_chat_msg_height(cw, ch, "观众", "测试评论内容", 1);
        assert!(h1 > h0 * 1.2);
    }

    #[test]
    fn live_panel_toggle_stays_in_client_area_and_clears_title() {
        let cw = 2560.0;
        let k = live_k(cw);
        let (px, _, pw, _) = live_panel_rect(cw, 1440.0);
        let tg = live_panel_toggle_rect(cw);
        let hx = live_panel_head_x(cw);
        assert!(tg.0 >= px && tg.0 + tg.2 <= hx, "折叠按钮不能压到标题文字");
        assert!(hx - (tg.0 + tg.2) >= 8.0 * k - 0.01);
        assert!(hx + 140.0 * k < px + pw - 66.0 * k);
        // WM_NCHITTEST 辅助：展开态折叠按钮/返回键/主播胶囊必须留在客户区
        set_live_chrome(true, true, false);
        assert!(live_room_topbar_client_at(tg.0 + tg.2 * 0.5, tg.1 + tg.3 * 0.5, cw));
        assert!(live_room_topbar_client_at(40.0, 40.0, cw));
        let cap = live_anchor_capsule_rect(cw);
        assert!(live_room_topbar_client_at(cap.0 + 10.0, cap.1 + 10.0, cw));
        assert!(!live_room_topbar_client_at(cw * 0.5, 30.0, cw), "视频区顶部空白仍应可拖动窗口");
        // 折叠态：右上角展开胶囊留在客户区，原折叠按钮位置不再拦截
        set_live_chrome(true, false, false);
        let er = live_panel_expand_rect(cw);
        assert!(live_room_topbar_client_at(er.0 + er.2 * 0.5, er.1 + er.3 * 0.5, cw));
        assert!(!live_room_topbar_client_at(tg.0 + 5.0, 30.0, cw));
        // 离开直播间后不再拦截任何顶栏区域
        set_live_chrome(false, false, false);
        assert!(!live_room_topbar_client_at(tg.0 + 5.0, 30.0, cw));
    }

    #[test]
    fn live_fullscreen_expand_pill_and_follow_live_theater_use_full_window() {
        // 全屏无窗口按钮：折叠态评论展开胶囊贴右缘；窗口态仍让出右上角窗口按钮。
        let cw = 2560.0;
        let k = live_k(cw);
        let win = live_panel_expand_rect_ex(cw, false);
        let full = live_panel_expand_rect_ex(cw, true);
        assert!((win.0 + win.2 - (cw - WIN_BTN_COUNT as f32 * WIN_BTN_W - 14.0)).abs() < 0.01);
        assert!((full.0 + full.2 - (cw - 14.0)).abs() < 0.01);
        assert!(full.0 > win.0, "全屏评论展开胶囊应贴右缘，不被窗口按钮占位推左");
        assert_eq!(full.2, 172.0 * k);
        assert!((full.1 - 9.0 * k).abs() < 0.01);
        assert!(full.0 >= 8.0 && full.0 + full.2 <= cw);
        // 关注页直播预览 theater：舞台铺满整窗（不预留右侧互动栏空带），精简控制条同样整窗宽；
        // 普通作品 theater 仍保留右侧互动栏宽度；非 theater 直播预览布局不变。
        let (ch, cw2) = (1080.0, 1920.0);
        assert_eq!(follow_player_rect_ex(cw2, ch, true, true), (0.0, 0.0, cw2, ch));
        let vid = follow_player_rect_ex(cw2, ch, true, false);
        assert!((vid.2 - (cw2 - FOLLOW_RAIL_W - 10.0)).abs() < 0.01);
        let ll = follow_live_ctrl_layout(cw2, ch, true);
        assert!(ll.bar.0.abs() < 0.01 && (ll.bar.2 - cw2).abs() < 0.01);
        assert_eq!(
            follow_player_rect_ex(1600.0, 900.0, false, true),
            follow_player_rect_ex(1600.0, 900.0, false, false)
        );
        let _ = k;
    }

    #[test]
    fn live_quality_pill_reserves_chevron_space() {
        let row = live_ctl_row(2560.0, 1440.0, "原画 20M", true);
        let w_long = row.qual.2;
        let w_empty = live_ctl_row(2560.0, 1440.0, "", true).qual.2;
        assert!(w_long > w_empty, "长档位名必须撑开胶囊，给下拉箭头留位");
        assert!(row.qual.0 + row.qual.2 <= row.dm.0, "清晰度胶囊不能压到弹幕按钮");
    }

    #[test]
    fn live_k_floor_keeps_small_window_controls_legible() {
        for &cw in &[960.0f32, 1280.0, 1597.0, 1920.0, 2048.0, 2560.0] {
            let k = live_k(cw);
            assert!(k >= 0.85 - 0.001, "小窗缩放系数不应低于 0.85 cw={cw} k={k}");
            // 底部控制行图标至少 37px，文字相应可读
            let row = live_ctl_row(cw, 900.0, "蓝光 1080P60", true);
            assert!(row.fs.2 >= 44.0 * 0.85 - 0.01);
            // 长清晰度档位在窄视频区自动压缩，不压到左下刷新按钮
            let rr = live_refresh_rect(cw, 900.0);
            assert!(
                row.qual.0 >= rr.0 + rr.2 + 8.0 * k - 0.01,
                "清晰度胶囊压到左下按钮 cw={cw} qual={:?} refresh={:?}",
                row.qual,
                rr
            );
            assert!(row.fs.0 + row.fs.2 <= live_video_right_ex(cw, true) + 0.01);
            // 自动侧栏宽度下，左上主播胶囊不与侧栏重叠
            let cap = live_anchor_capsule_rect(cw);
            let (px, _, _, _) = live_panel_rect(cw, 900.0);
            assert!(cap.0 + cap.2 <= px + 0.01, "主播胶囊被侧栏遮挡 cw={cw}");
        }
    }

    #[test]
    fn live_panel_width_auto_limits_and_persists() {
        let old = live_panel_width_setting();
        set_live_panel_width(0.0);
        // 自动模式：538 × live_k（下限 0.85 后 1269~2176 宽统一约 457，2560 宽回到 538）；
        // 960/1280 等小窗默认宽度不超过窗口 36%（960 宽触底到 440×0.85=374 ≈ 39%）。
        assert!((live_panel_w(960.0) - LIVE_PANEL_MIN_W * 0.85).abs() < 0.01);
        assert!((live_panel_w(1280.0) - 538.0 * 0.85).abs() < 0.01);
        assert!((live_panel_w(1597.0) - 538.0 * 0.85).abs() < 0.01);
        assert!((live_panel_w(2560.0) - 538.0).abs() < 0.01);
        assert!(live_panel_w(960.0) <= 960.0 * 0.40);
        // 侧栏展开时视频区右边界 = 窗口宽 - 侧栏宽（画面不再被盖住）
        for &cw in &[960.0f32, 1280.0, 1597.0, 2560.0] {
            let pw = live_panel_w(cw);
            assert!((live_video_right_ex(cw, true) - (cw - pw)).abs() < 0.01);
            assert_eq!(live_video_right_ex(cw, false), cw);
        }
        // 拖拽到超大：夹在最大限位且给视频区留 ≥ 520k
        let cw = 1597.0;
        let k = live_k(cw);
        let eff_max = set_live_panel_width_drag(cw, 9999.0);
        assert!((eff_max - LIVE_PANEL_MAX_W * k).abs() < 0.01);
        assert!(eff_max <= cw - 520.0 * k + 0.01);
        assert!((live_panel_w(cw) - eff_max).abs() < 0.01);
        // 拖拽到超小：夹在最小限位（且读回后不会被绝对常量抬回 440）
        let eff_min = set_live_panel_width_drag(cw, 10.0);
        assert!((eff_min - LIVE_PANEL_MIN_W * k).abs() < 0.01);
        assert!((live_panel_w(cw) - eff_min).abs() < 0.01, "最小限位读回不一致: {} vs {}", live_panel_w(cw), eff_min);
        // 960 宽窄窗拖到极限：视频区仍容得下主播胶囊与底部控制行
        let eff_960 = set_live_panel_width_drag(960.0, 9999.0);
        assert!(960.0 - eff_960 >= 520.0 * 0.85 - 0.01);
        let cap = live_anchor_capsule_rect(960.0);
        assert!(cap.0 + cap.2 <= 960.0 - eff_960 + 0.01);
        let row = live_ctl_row(960.0, 900.0, "蓝光 1080P60", true);
        let rr = live_refresh_rect(960.0, 900.0);
        assert!(row.qual.0 >= rr.0 + rr.2 + 8.0 * live_k(960.0) - 0.01);
        // 命中区：侧栏左缘 ±7px 可拖拽，内部区域不劫持
        let (px, _, _, _) = live_panel_rect(960.0, 900.0);
        assert!(live_panel_resize_hit(960.0, 900.0, px + 4.0, 400.0));
        assert!(live_panel_resize_hit(960.0, 900.0, px - 4.0, 400.0));
        assert!(!live_panel_resize_hit(960.0, 900.0, px + 24.0, 400.0));
        // 恢复自动：偏好归零，宽度随窗口恢复
        set_live_panel_width(0.0);
        assert_eq!(live_panel_width_setting(), 0.0);
        set_live_panel_width(old);
    }

    #[test]
    fn live_chat_wrap_adds_colon_and_never_ellipsizes() {
        let size = 16.0f32;
        let user = "梦幻 何兵";
        let text = "伤害期望是25，伤害最高的法术法术了，这是一段很长的直播间评论用来验证换行完整显示";
        let (s, prefix, lines_narrow) = live_chat_wrap(user, text, size, 160.0);
        assert!(s.starts_with("梦幻 何兵："), "昵称后必须带全角冒号: {s}");
        assert_eq!(prefix, "梦幻 何兵：".chars().count());
        assert!(!s.contains('…'), "不得出现省略号折叠: {s}");
        let recon: String = lines_narrow
            .iter()
            .map(|&(a, b)| s.chars().skip(a).take(b - a).collect::<String>())
            .collect();
        assert_eq!(recon, s, "换行后必须能还原完整消息");
        assert!(lines_narrow.len() > 1, "窄宽度下应自动换行");
        for &(a, b) in &lines_narrow {
            let w: f32 = s.chars().skip(a).take(b - a).map(|c| live_chat_char_w(c, size)).sum();
            assert!(w <= 160.0 + 0.01 || b - a <= 1, "行宽超界: {w}");
        }
        let (_, _, lines_mid) = live_chat_wrap(user, text, size, 400.0);
        let (_, _, lines_wide) = live_chat_wrap(user, text, size, 2000.0);
        assert_eq!(lines_wide.len(), 1, "侧栏拉宽后应完整单行显示");
        assert!(lines_wide.len() <= lines_mid.len() && lines_mid.len() <= lines_narrow.len(), "行数随宽度单调自适应");
    }
}

#[cfg(test)]
mod comment_layout_tests {
    use super::*;
    use std::sync::Mutex;

    static COMMENT_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn mk_comment(user: &str, text: &str, replies: Vec<CommentUi>, expanded: bool) -> CommentUi {
        CommentUi {
            cid: String::new(),
            user: user.to_string(),
            text: text.to_string(),
            digg: 0,
            liked: false,
            disliked: false,
            avatar: String::new(),
            time_ago: "刚刚".into(),
            create_time: 0,
            latest_reply_time: 0,
            ip: "广东".into(),
            author: false,
            pinned: false,
            reply_total: replies.len() as u64,
            replies,
            expanded,
            reply_loading: false,
            replies_loaded: true,
            reply_cursor: 0,
            replies_has_more: false,
            reply_error: None,
            reply_to_reply_id: String::new(),
            reply_to_username: String::new(),
            reply_to: String::new(),
            author_digged: false,
        }
    }

    #[test]
    fn conservative_wrap_fits_inside_draw_width_at_every_panel_width() {
        let samples = [
            "WWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWWW",
            "Mixed 中文 comment 12345 @user https://example.com/a/b/c 很多很多文字一直接着写直到换行",
            "❤️👍😀⭐️🔥 表情和文字混排 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "第一行\n第二行没有标点但是非常非常长非常非常长MmmmmmmWWWWWW@\n\n最后一行",
        ];
        for pw in (300..=640).step_by(20) {
            let pw = pw as f32;
            let content_w = (pw - 80.0).max(80.0);
            let main_wrap = comment_main_wrap_w(content_w);
            let rw = (content_w - 36.0).max(60.0);
            let reply_wrap = comment_reply_wrap_w(rw);
            for s in samples {
                for (size, max_w, draw_w) in [(14.0f32, main_wrap, content_w), (13.0, reply_wrap, rw)] {
                    let chars: Vec<char> = s.chars().collect();
                    let lines = comment_body_wrap(s, size, max_w);
                    for &(ls, le) in &lines {
                        let line: String = chars[ls..le].iter().collect();
                        let w = comment_measure_w(line.trim_end_matches('\r'), size);
                        assert!(
                            w <= max_w + 0.01,
                            "pw={} size={} line w={} > wrap_w={} text={:?}",
                            pw, size, w, max_w, line
                        );
                        assert!(w <= draw_w + 0.01, "line exceeds draw box: w={} draw_w={}", w, draw_w);
                    }
                }
            }
        }
    }

    #[test]
    fn layout_uses_same_wrapped_line_count_as_reply_drawing() {
        let long_main = "主评论 WWWWWWWWWWWW 中文中文中文中文中文中文中文中文中文中文中文中文中文中文中文中文中文中文";
        let long_reply = "回复 WWWWWWWWWWWWWW @mention 中文中文中文中文中文中文中文中文中文中文中文中文中文中文中文中文中文中文中文 😀😀👍";
        let reply = mk_comment("长安落雪", long_reply, vec![], false);
        let c = mk_comment("刹那花影泪灭如冬", long_main, vec![reply], true);
        for level in 0u8..=2 {
            with_font_scale(level, || {
                let sc = font_scale();
                for pw in [320.0f32, 360.0, 443.0, 640.0] {
                    let lay = comment_list_layout(&[c.clone()], pw);
                    let content_w = comment_main_content_w(pw);
                    let gm = comment_main_geom(long_main, content_w);
                    let rw = comment_reply_content_w(pw);
                    let rlines = comment_body_wrap(long_reply, COMMENT_REPLY_SIZE, comment_reply_wrap_w(rw)).len();
                    let (_, _, _, rh) = comment_reply_metrics(rlines);
                    let tg_y = gm.core_h + 3.0 * sc;
                    let expect_h = tg_y + 26.0 * sc + 4.0 * sc + rh + 6.0 * sc;
                    assert!(
                        (lay.rows[0].h - expect_h).abs() < 0.01,
                        "level={} pw={} row_h={} expect={}",
                        level, pw, lay.rows[0].h, expect_h
                    );
                    let rg = &lay.rows[0].replies[0];
                    assert!((rg.h - rh).abs() < 0.01);
                    // 子楼正文区域必须完整落在 meta 与操作行上方，绝不与按钮重叠，且按钮偏移与实际行数一致。
                    let (body_off, meta_off, act_off, _) = comment_reply_metrics(rg.lines);
                    let body_bottom_rel_row = rg.y + body_off + rg.lines as f32 * comment_reply_lh();
                    let btn_top_rel_row = rg.reply_btn.1;
                    assert!(body_bottom_rel_row <= rg.y + meta_off + 0.01, "body overlaps meta");
                    assert!((btn_top_rel_row - (rg.y + act_off)).abs() < 0.01, "button y must follow actual wrapped lines");
                    assert!(body_bottom_rel_row < btn_top_rel_row, "body overlaps reply buttons");
                }
            });
        }
    }

    fn gm_lh_bottom(lines: usize) -> f32 {
        comment_reply_metrics(lines).0 + lines as f32 * comment_reply_lh() + 3.0 * font_scale() + 17.0 * font_scale() + 3.0 * font_scale()
    }

    #[test]
    fn comment_actions_and_reply_buttons_never_overlap() {
        let _g = COMMENT_TEST_LOCK.lock().unwrap();
        let mut reply = mk_comment("被回复人昵称很长很长", "同意，这条回复写得很有道理", vec![], false);
        reply.reply_to = "楼中另一位成员昵称".to_string();
        reply.reply_to_reply_id = "sub2".to_string();
        let reply2 = mk_comment("楼中另一位成员昵称", "原回复正文", vec![], false);
        let c = mk_comment("楼主昵称", "这是一条主评论正文", vec![reply, reply2], true);
        for level in 0u8..=2 {
            with_font_scale(level, || {
                for pw in [300.0f32, 360.0, 443.0] {
                    let lay = comment_list_layout(&[c.clone()], pw);
                    let ry = lay.rows[0].y;
                    let (r1, r2, r3, r4) = comment_row_action_rects(ry, 0.0, pw, &c.text, c.digg);
                    assert!(r1.0 + r1.2 < r2.0, "reply/share overlap at level={} pw={}", level, pw);
                    assert!(r2.0 + r2.2 < r3.0, "share/like overlap");
                    assert!(r3.0 + r3.2 < r4.0, "like/dislike overlap (dislike too close to count)");
                    assert!(r4.0 + r4.2 <= pw - 16.0, "dislike outside right edge");
                    for rg in &lay.rows[0].replies {
                        let lb = rg.like_btn.0 + rg.like_btn.2;
                        assert!(rg.reply_btn.0 + rg.reply_btn.2 < rg.like_btn.0, "reply sub buttons overlap");
                        assert!(lb <= pw - 16.0 + 0.01, "reply like button exceeds panel: {} > {}", lb, pw);
                    }
                    let ctx_c = CommentHitCtx {
                        tab: 0, comments: std::slice::from_ref(&c), scroll: 0.0,
                        author_works: &[], author_scroll: 0.0, author_loading: false, author_error: None,
                        author_subtab: 0, author_mix_open: false, author_mixes_len: 0, author_users_len: 0, author_has_more: false,
                        emoji_open: false, mention_open: false, mention_nicks: &[], search_kw: "",
                        has_input_text: false, sort_menu_open: false,
                        author_collection_available: false, author_collection_open: false, author_collection_rows: 0,
                    };
                    // Also verify hit-test matches drawn rectangles on the real panel geometry (incl. main like/dislike separation).
                    let (px, py, pw_real, _) = comment_panel_rect(1280.0, 900.0, false);
                    let lay_r = comment_list_layout(&[c.clone()], pw_real);
                    let rr0 = lay_r.rows[0].y;
                    let rows_top = py + COMMENT_HEADER + COMMENT_TAB_TOP_H;
                    let (hr1, _hr2, hr3, hr4) = comment_row_action_rects(rows_top + rr0, px, pw_real, &c.text, c.digg);
                    let (l1, l3, d4) = (CommentHit::Reply(0), CommentHit::Like(0), CommentHit::Dislike(0));
                    let h_rep_btn = comment_hit_at(1280.0, 900.0, false, &ctx_c, hr1.0 + hr1.2 * 0.5, hr1.1 + hr1.3 * 0.5);
                    assert!(matches!(h_rep_btn, CommentHit::Reply(0)), "main reply hit mismatch");
                    let h_like_btn = comment_hit_at(1280.0, 900.0, false, &ctx_c, hr3.0 + hr3.2 * 0.5, hr3.1 + hr3.3 * 0.5);
                    assert!(matches!(h_like_btn, CommentHit::Like(0)), "main like hit mismatch");
                    let h_dis_btn = comment_hit_at(1280.0, 900.0, false, &ctx_c, hr4.0 + hr4.2 * 0.5, hr4.1 + hr4.3 * 0.5);
                    assert!(matches!(h_dis_btn, CommentHit::Dislike(0)), "main dislike hit mismatch");
                    let _ = (l1, l3, d4);
                    let rg0 = &lay_r.rows[0].replies[0];
                    let r_sx = px + rg0.reply_btn.0 + rg0.reply_btn.2 * 0.5;
                    let r_sy = rows_top + lay_r.rows[0].y + rg0.reply_btn.1 + rg0.reply_btn.3 * 0.5;
                    assert!(matches!(comment_hit_at(1280.0, 900.0, false, &ctx_c, r_sx, r_sy), CommentHit::ReplyTarget(0, 0)), "sub reply button must hit ReplyTarget(0,0)");
                    let l_sx = px + rg0.like_btn.0 + rg0.like_btn.2 * 0.5;
                    let l_sy = rows_top + lay_r.rows[0].y + rg0.like_btn.1 + rg0.like_btn.3 * 0.5;
                    assert!(matches!(comment_hit_at(1280.0, 900.0, false, &ctx_c, l_sx, l_sy), CommentHit::ReplyLike(0, 0)), "sub like button must hit ReplyLike(0,0)");
                    // Regression: toggle hit rect of the Nth comment (large row.y) must match its drawn position.
                    let third = c.clone();
                    let cs3 = vec![mk_comment("甲", "短评", vec![], true), mk_comment("乙", "短评二", vec![], true), third];
                    let ctx3 = CommentHitCtx { comments: cs3.as_slice(), ..ctx_c };
                    let lay3 = comment_list_layout(&cs3, pw_real);
                    let r2geo = &lay3.rows[2];
                    assert!(r2geo.y > 100.0, "third row y offset should be well below top: {}", r2geo.y);
                    let t2 = r2geo.toggle.unwrap();
                    let tx_s = px + t2.0 + t2.2 * 0.4;
                    let ty_s = rows_top + r2geo.y + t2.1 + t2.3 * 0.5;
                    assert!(matches!(comment_hit_at(1280.0, 900.0, false, &ctx3, tx_s, ty_s), CommentHit::Toggle(2)), "lower row toggle must hit Toggle(2) at drawn position");
                }
            });
        }
    }

    #[test]
    fn comment_width_clamps_and_adapts_to_window() {
        let _g = COMMENT_TEST_LOCK.lock().unwrap();
        let old_w = comment_width_setting();
        let old_t = comment_t();
        let old_imm = immersive_layout_ctx();
        set_immersive_layout(false);
        set_comment_t(1.0);

        set_comment_width(360.0);
        assert!((comment_width_setting() - 360.0).abs() < 0.01);
        assert!((comment_width_for(1280.0) - 360.0).abs() < 0.01);

        set_comment_width(999.0);
        assert_eq!(comment_width_setting(), COMMENT_W_MAX);
        assert!((comment_width_for(1600.0) - COMMENT_W_MAX).abs() < 0.01);
        assert!((comment_width_for(1280.0) - COMMENT_W_MAX).abs() < 0.01);
        // 800 宽窗口：给舞台至少留 320（扣掉 160 导航）→ 上限 320
        assert!((comment_width_for(800.0) - 320.0).abs() < 0.01);
        // 900 宽窗口：上限 900-160-320 = 420（小于 62% 的 558）
        assert!((comment_width_for(900.0) - 420.0).abs() < 0.01);
        // 600/500 宽窗口均落到绝对下限 300
        assert!((comment_width_for(600.0) - 300.0).abs() < 0.01);
        assert!((comment_width_for(500.0) - 300.0).abs() < 0.01);

        set_comment_width(10.0);
        assert_eq!(comment_width_setting(), COMMENT_W_MIN);
        assert!((comment_width_for(1600.0) - COMMENT_W_MIN).abs() < 0.01);

        set_comment_width(360.0);
        let eff = set_comment_width_drag(600.0, 500.0);
        assert!((eff - 300.0).abs() < 0.01);
        assert!((comment_width_setting() - 300.0).abs() < 0.01);

        set_comment_width(500.0);
        let (px, _py, pw, ph) = comment_panel_rect(1280.0, 800.0, false);
        assert!((pw - 500.0).abs() < 0.01);
        assert!((px - (1280.0 - 500.0)).abs() < 0.01);
        let (sx, _sy, sw, _sh) = stage_rect(1280.0, 800.0, false, true);
        assert!((sx - NAV_W).abs() < 0.01);
        assert!((sw - (1280.0 - NAV_W - 500.0)).abs() < 0.01);
        let cr = comment_close_rect(1280.0, 800.0, false);
        assert!(cr.0 >= px + pw - 64.0 && cr.0 + cr.2 <= px + pw);
        assert!(ph > 100.0);
        assert!(comment_resize_hit(1280.0, 800.0, false, px, 400.0));
        assert!(comment_resize_hit(1280.0, 800.0, false, px - 5.0, 400.0));
        assert!(!comment_resize_hit(1280.0, 800.0, false, px + 6.0, 400.0));

        set_comment_t(old_t);
        set_comment_width(old_w);
        set_immersive_layout(old_imm);
    }

    #[test]
    fn font_scale_scope_nests_and_scales_comment_layout() {
        let _g = COMMENT_TEST_LOCK.lock().unwrap();
        // 默认 1.0；嵌套作用域退出后恢复上一层，最外层退出后回到 1.0
        assert!((font_scale() - 1.0).abs() < 1e-6);
        let a0 = font_level_scale(0);
        let a2 = font_level_scale(2);
        assert!(a0 >= 1.0 && a0 < font_level_scale(1) && font_level_scale(1) < a2, "三档加大一号后小档即原标准档且单调递增");
        with_font_scale(2, || {
            assert!((font_scale() - a2).abs() < 1e-6);
            with_font_scale(0, || assert!((font_scale() - a0).abs() < 1e-6));
            assert!((font_scale() - a2).abs() < 1e-6);
        });
        assert!((font_scale() - 1.0).abs() < 1e-6);

        // 评论字号更大档：行高/总高增大，且换行与命中计算共用同一缩放后的字宽
        let reply = mk_comment("长安落雪", "回复内容 中文中文中文中文中文中文", vec![], false);
        let c = mk_comment("刹那花影泪灭如冬", "主评论内容 中文中文中文中文", vec![reply], true);
        let default_tls_h = comment_list_layout(&[c.clone()], 360.0).total_h;
        let base_h = with_font_scale(1, || comment_list_layout(&[c.clone()], 360.0).total_h);
        let big_h = with_font_scale(2, || comment_list_layout(&[c.clone()], 360.0).total_h);
        let small_h = with_font_scale(0, || comment_list_layout(&[c.clone()], 360.0).total_h);
        assert!(big_h > base_h && base_h > small_h, "新三档单调递增：big={} mid={} small={}", big_h, base_h, small_h);
        assert!((small_h - default_tls_h).abs() < 0.01, "加大一号后小档系数为 1.0，与默认基准字号一致");
        // 退出作用域后回到 TLS 基准值 1.0，不污染后续绘制/命中
        assert!((comment_list_layout(&[c], 360.0).total_h - default_tls_h).abs() < 0.01);
        assert!((font_scale() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn comment_avatar_levels_keep_16px_gap_and_text_right_of_avatar() {
        let _g = COMMENT_TEST_LOCK.lock().unwrap();
        for font_lv in 0u8..3 {
            for av_lv in 0u8..3 {
                let (left_main, gap_main, gap_sub) = with_comment_layout_scale(font_lv, av_lv, || {
                    let lm = c_main_avatar_x_off() - c_main_avatar_r();
                    let gm = c_main_nx_rel() - (c_main_avatar_x_off() + c_main_avatar_r());
                    let gs = c_sub_cnx_rel() - (c_sub_avatar_x_off() + c_sub_avatar_r());
                    (lm, gm, gs)
                });
                assert!((left_main - (34.0 - 18.0)).abs() < 1e-3, "主楼头像左缘固定：{left_main}");
                assert!((gap_main - 16.0).abs() < 1e-3, "主楼头像与正文间距应保持 16px，实际 {gap_main}");
                assert!((gap_sub - 16.0).abs() < 1e-3, "子楼头像与正文间距应保持 16px，实际 {gap_sub}");
                let c = mk_comment("测试用户", "正文内容测试中文换行效果", vec![mk_comment("回复人", "子楼内容", vec![], false)], true);
                with_comment_layout_scale(font_lv, av_lv, || {
                    let lay = comment_list_layout(&[c.clone()], 420.0);
                    assert!(lay.total_h > 0.0);
                });
            }
        }
        let nx_small = with_comment_layout_scale(1, 0, c_main_nx_rel);
        let nx_mid = with_comment_layout_scale(1, 1, c_main_nx_rel);
        let nx_large = with_comment_layout_scale(1, 2, c_main_nx_rel);
        assert!(nx_small < nx_mid && nx_mid < nx_large, "头像放大时正文起点同步右移，缩小时同步左移");
        // 标准头像档（100%）下三档字体的行高随字号递增（头像缩放不影响行高，不影响既有字号行距）
        let c = mk_comment("用户", "内容 中文中文中文中文中文中文", vec![], true);
        let h0 = with_comment_layout_scale(0, 0, || comment_list_layout(&[c.clone()], 360.0).total_h);
        let h1 = with_comment_layout_scale(1, 2, || comment_list_layout(&[c.clone()], 360.0).total_h);
        let h2 = with_comment_layout_scale(2, 1, || comment_list_layout(&[c.clone()], 360.0).total_h);
        assert!(h0 < h1 && h1 < h2);
        assert!((with_comment_layout_scale(1, 0, || comment_list_layout(&[c.clone()], 360.0).total_h)
            - with_comment_layout_scale(1, 2, || comment_list_layout(&[c], 360.0).total_h)).abs() < 1e-3,
            "同一字体档下改变头像档位不改变行高");
    }

    #[test]
    fn image_arrows_enlarge_and_scale_with_window() {
        let old_imm = immersive_layout_ctx();
        // 图文作品页走沉浸式布局（整窗舞台），测试与真实页面一致。
        set_immersive_layout(true);
        let (_, _, r_small) = image_arrows_geom(960.0, 560.0, false, false);
        let (_, _, r_std) = image_arrows_geom(1280.0, 800.0, false, true);
        let (_, _, r_big) = image_arrows_geom(2560.0, 1440.0, false, false);
        assert!(r_std > 18.0, "新基准半径应大于旧 18: {r_std}");
        assert!(r_big > r_std && r_std > r_small, "圆钮随窗口尺寸缩放: {r_small} < {r_std} < {r_big}");
        let (lp, rp) = image_arrows_rects(1280.0, 800.0, false, true);
        assert!(lp.2 > 46.0 && rp.2 > 46.0, "命中区随圆钮同步放大: {} {}", lp.2, rp.2);
        let (_, _, r_full) = image_arrows_geom(1280.0, 800.0, false, false);
        assert!(r_full >= r_std, "关闭评论栏舞台更宽时不应缩小: {r_full} vs {r_std}");
        set_immersive_layout(old_imm);
    }

    #[test]
    fn rail_action_rects_never_overlap_across_levels_and_heights() {
        let rects_overlap = |a: (f32, f32, f32, f32), b: (f32, f32, f32, f32)| {
            a.0 < b.0 + b.2 - 0.01 && b.0 < a.0 + a.2 - 0.01 && a.1 < b.1 + b.3 - 0.01 && b.1 < a.1 + a.3 - 0.01
        };
        for lv in 0u8..3 {
            for ch in [680.0f32, 800.0, 900.0, 1200.0] {
                for comments_open in [false, true] {
                    for imode in [false, true] {
                        let r = if imode {
                            image_rail_layout(1440.0, ch, false, comments_open, lv)
                        } else {
                            rail_layout(1440.0, ch, false, comments_open, lv)
                        };
                        let zones = rail_action_rects(&r, imode);
                        for i in 0..5 {
                            assert!(zones[i].1.2 > 10.0 && zones[i].1.3 > 8.0);
                            for j in i + 1..5 {
                                assert!(!rects_overlap(zones[i].1, zones[j].1),
                                    "rail 热区重叠: lv={lv} ch={ch} imode={imode} i={i} j={j} a={:?} b={:?}", zones[i].1, zones[j].1);
                            }
                        }
                        let (_, fy, fr) = rail_follow_badge(&r, false);
                        let like_top = zones.iter().find(|(h, _)| *h == UiHit::Like).unwrap().1.1;
                        assert!(fy + fr <= like_top + 0.5, "关注徽标不侵入点赞热区: lv={lv} ch={ch} imode={imode} bottom={} like_top={like_top}", fy + fr);
                        if ch >= 800.0 {
                            let (sx, sy, _, _) = stage_rect_layout(1440.0, ch, false, comments_open);
                            let av_r = 23.0 * r.scale;
                            assert!(r.avatar.1 - av_r >= sy, "舞台高度充足时头像不顶出舞台顶: top={} sy={sy} sx={sx}", r.avatar.1 - av_r);
                        }
                    }
                }
            }
        }
    }

    /// 180Hz 档位含 45fps 后下拉有 4 项（自动 + 3 手动）：布局高度、4 个命中项、选中第 4 项均不被截断。
    #[test]
    fn settings_target_dropdown_supports_four_options_with_45fps() {
        let cache = SettingsCacheUi {
            rows: Vec::new(), total_clearable: 0, session_bytes: 0, search_history_count: 0,
            reports_count: 0, downloads_count: 0, downloads_bytes: 0,
            cache_dir: String::new(), downloads_dir: String::new(),
        };
        let opts = vec![
            "自动 · 90 fps".to_string(),
            "90 fps".to_string(),
            "60 fps".to_string(),
            "45 fps".to_string(),
        ];
        let s = SettingsUi {
            tab: 1, scroll: 0.0, dropdown: ST_DD_TARGET, auto_clean: false, cap_choice: 0, last_clean_text: "",
            cache: &cache, confirm: None, keys_tab: 0, tray_close: false, remember_window: false,
            remember_settings: false, autostart: false, interp_on: true, interp_quality: 2,
            interp_runtime_quality: 2, interp_occlusion: false, perf_hud: false, target_choice: 3,
            cas_level: 0, deband: 0, fsr_easu: false, volume_normalize: true, download_quality: 0, target_opts: &opts, interp_out_text: "",
            version: "test", state_dir: "", font_ui: 1, font_comment: 1, font_nav: 1,
            font_danmaku: 1, font_detail: 1, font_group_collapsed: false, comment_avatar: 1, rail_item: 1,
            update: SettingsUpdateUi::default(),
        };
        assert_eq!(settings_dd_selected(&s, ST_DD_TARGET), 3);
        assert_eq!(settings_dd_options(&s, ST_DD_TARGET).len(), 4);
        assert_eq!(s.target_opts.get(settings_dd_selected(&s, ST_DD_TARGET)).map(String::as_str), Some("45 fps"));

        let lay = settings_layout(1440.0, 900.0, &s);
        assert!(lay.elems.iter().any(|e| e.hit == SettingsHit::Toggle(ST_TOGGLE_FSR)), "播放页必须包含 FSR 超分开关命中区");
        let (_, mr) = lay.dropdown_menu.expect("下拉展开菜单矩形必须存在");
        assert!((mr.3 - (4.0 * 34.0 + 10.0)).abs() < 0.01, "4 项菜单高度应为 146，实际 {}", mr.3);
        for i in 0..4u8 {
            let has = lay.elems.iter().any(|e| e.hit == SettingsHit::DropdownOption(ST_DD_TARGET, i));
            assert!(has, "缺少第 {} 个下拉选项命中元素（如 45 fps 被截断）", i);
        }
        assert!(!lay.elems.iter().any(|e| e.hit == SettingsHit::DropdownOption(ST_DD_TARGET, 4)));

        // 声音 → 音量均衡：开关 + 整行热区（供 Tooltip 悬停），说明文案要讲清“是什么”
        let row = lay
            .elems
            .iter()
            .find(|e| e.hit == SettingsHit::Row(ST_ROW_VOL_NORM))
            .expect("播放页必须包含音量均衡整行热区");
        let tog = lay
            .elems
            .iter()
            .find(|e| e.hit == SettingsHit::Toggle(ST_TOGGLE_VOL_NORM))
            .expect("播放页必须包含音量均衡开关命中区");
        assert!(tog.rect.0 >= row.rect.0 && tog.rect.0 + tog.rect.2 <= row.rect.0 + row.rect.2, "开关应位于整行热区内");
        assert!(tog.rect.1 >= row.rect.1 && tog.rect.1 + tog.rect.3 <= row.rect.1 + row.rect.3, "开关应位于整行热区内");
        assert_eq!(ST_VOLNORM_ROW.0, "音量均衡");
        assert!(ST_VOLNORM_TIP_BODY.contains("响度") && ST_VOLNORM_TIP_BODY.contains("系统音量"), "Tooltip 需说明音量均衡是什么且不影响系统音量");
    }

    #[test]
    fn settings_font_group_collapse_matches_hit_and_draw_scroll() {
        let cache = SettingsCacheUi {
            rows: Vec::new(), total_clearable: 0, session_bytes: 0, search_history_count: 0,
            reports_count: 0, downloads_count: 0, downloads_bytes: 0,
            cache_dir: String::new(), downloads_dir: String::new(),
        };
        let base_s = SettingsUi {
            tab: 0, scroll: 0.0, dropdown: 0, auto_clean: false, cap_choice: 0, last_clean_text: "",
            cache: &cache, confirm: None, keys_tab: 0, tray_close: false, remember_window: false,
            remember_settings: false, autostart: false, interp_on: false, interp_quality: 0,
            interp_runtime_quality: 0, interp_occlusion: false, perf_hud: false, target_choice: 0,
            cas_level: 0, deband: 0, fsr_easu: false, volume_normalize: true, download_quality: 0, target_opts: &[], interp_out_text: "",
            version: "test", state_dir: "", font_ui: 1, font_comment: 1, font_nav: 1,
            font_danmaku: 1, font_detail: 1, font_group_collapsed: false,
            comment_avatar: 1, rail_item: 1, update: SettingsUpdateUi::default(),
        };
        let s_open = SettingsUi { font_group_collapsed: false, ..base_s };
        let s_fold = SettingsUi { font_group_collapsed: true, scroll: 9999.0, ..base_s };
        let l_open = settings_layout(1440.0, 900.0, &s_open);
        let l_fold = settings_layout(1440.0, 900.0, &s_fold);
        assert!((l_open.content_h - l_fold.content_h - 7.0 * ST_ROW_H).abs() < 0.01, "折叠应收起 7 行高度");
        let has_btn = |lay: &SettingsLayout, id: u8| lay.elems.iter().any(|e| e.hit == SettingsHit::Button(id));
        assert!(has_btn(&l_fold, ST_BTN_FONT_TOGGLE));
        assert!(!has_btn(&l_fold, ST_BTN_FONT_BASE));
        assert!(!has_btn(&l_fold, ST_BTN_CAVATAR_BASE));
        assert!(!has_btn(&l_fold, ST_BTN_RAIL_SIZE_BASE));
        for k in 0..15u8 {
            assert!(has_btn(&l_open, ST_BTN_FONT_BASE + k));
        }
        assert!(has_btn(&l_open, ST_BTN_CAVATAR_BASE) && has_btn(&l_open, ST_BTN_CAVATAR_BASE + 2));
        assert!(has_btn(&l_open, ST_BTN_RAIL_SIZE_BASE) && has_btn(&l_open, ST_BTN_RAIL_SIZE_BASE + 2));
        // 即使 scroll 传入超出 max_scroll 的大值，返回的热区 y 也应与绘制端 scroll.clamp(0.0, lay.max_scroll) 一致
        let tgl = l_fold.elems.iter().find(|e| e.hit == SettingsHit::Button(ST_BTN_FONT_TOGGLE)).unwrap();
        // 折叠入口卡片 y：前面 6 行列表*58 + 5 处组头留白*34（窗口与启动/偏好记忆/使用记录/存储/字体入口前）
        let entry_y = 6.0 * ST_ROW_H + 5.0 * ST_SEC_H;
        let expected_y = l_fold.body.1 + entry_y - s_fold.scroll.clamp(0.0, l_fold.max_scroll);
        assert!((tgl.rect.1 - expected_y).abs() < 0.01, "scroll 超限时命中矩形与绘制位置必须对齐: {} vs {}", tgl.rect.1, expected_y);
    }

    #[test]
    fn settings_layout_uniform_controls_and_about_cleanup() {
        let cache = SettingsCacheUi {
            rows: Vec::new(), total_clearable: 0, session_bytes: 0, search_history_count: 0,
            reports_count: 0, downloads_count: 0, downloads_bytes: 0,
            cache_dir: String::new(), downloads_dir: String::new(),
        };
        let base_s = SettingsUi {
            tab: 1, scroll: 0.0, dropdown: 0, auto_clean: true, cap_choice: 0, last_clean_text: "",
            cache: &cache, confirm: None, keys_tab: 0, tray_close: false, remember_window: false,
            remember_settings: false, autostart: false, interp_on: true, interp_quality: 1,
            interp_runtime_quality: 1, interp_occlusion: true, perf_hud: false,
            target_choice: 0, cas_level: 0, deband: 0, fsr_easu: false, volume_normalize: true, download_quality: 0,
            target_opts: &[], interp_out_text: "", version: "test", state_dir: "",
            font_ui: 1, font_comment: 1, font_nav: 1, font_danmaku: 1, font_detail: 1,
            font_group_collapsed: true, comment_avatar: 1, rail_item: 1,
            update: SettingsUpdateUi::default(),
        };
        // 播放页：所有下拉框统一 ST_DD_W×ST_DD_H，所有开关命中区统一 40×24
        let l = settings_layout(1440.0, 900.0, &base_s);
        let mut dd_count = 0;
        let mut tog_count = 0;
        for e in &l.elems {
            match e.hit {
                SettingsHit::Dropdown(_) => {
                    dd_count += 1;
                    assert!((e.rect.2 - ST_DD_W).abs() < 0.01 && (e.rect.3 - ST_DD_H).abs() < 0.01, "下拉框尺寸不统一: {:?}", e.rect);
                }
                SettingsHit::Toggle(_) => {
                    tog_count += 1;
                    assert!((e.rect.2 - ST_TOG_HIT_W).abs() < 0.01 && (e.rect.3 - ST_TOG_HIT_H).abs() < 0.01, "开关命中区不统一: {:?}", e.rect);
                }
                _ => {}
            }
        }
        assert!(dd_count >= 4 && tog_count >= 3, "dd={dd_count} tog={tog_count}");

        // 存储页：行尾操作按钮统一 ST_ACTION_W×ST_ACTION_H 且右边缘对齐
        let cache2 = SettingsCacheUi {
            rows: (0..7)
                .map(|_| SettingsCacheRowUi { name: "x", desc: String::new(), bytes: 1, clearable_bytes: 1 })
                .collect(),
            total_clearable: 7,
            session_bytes: 1,
            search_history_count: 1,
            reports_count: 1,
            downloads_count: 1,
            downloads_bytes: 1,
            cache_dir: String::new(),
            downloads_dir: String::new(),
        };
        let s2 = SettingsUi { tab: 2, cache: &cache2, ..base_s };
        let l2 = settings_layout(1440.0, 900.0, &s2);
        let mut act_count = 0;
        for e in &l2.elems {
            if let SettingsHit::Button(id) = e.hit {
                let is_item = id >= ST_BTN_CLEAR_ITEM_BASE && id < ST_BTN_CLEAR_ITEM_BASE + 7;
                if is_item || id == ST_BTN_OPEN_DOWNLOADS
                    || id == ST_BTN_CLEAR_HISTORY || id == ST_BTN_CLEAR_REPORTS
                {
                    act_count += 1;
                    assert!((e.rect.2 - ST_ACTION_W).abs() < 0.01 && (e.rect.3 - ST_ACTION_H).abs() < 0.01, "操作按钮尺寸不统一: {:?}", e.rect);
                }
            }
        }
        assert!(act_count >= 8, "act={act_count}");

        // 关于页：去掉运行环境 / 配置与缓存目录 / 键盘快捷键入口，只留版本信息复制
        let s4 = SettingsUi { tab: 4, ..base_s };
        let l4 = settings_layout(1440.0, 900.0, &s4);
        let has_btn = |lay: &SettingsLayout, id: u8| lay.elems.iter().any(|e| e.hit == SettingsHit::Button(id));
        assert!(has_btn(&l4, ST_BTN_COPY_VERSION));
        assert!(has_btn(&l4, ST_BTN_DIAGNOSTIC));
        assert!(!has_btn(&l4, ST_BTN_OPEN_STATE_DIR));
        // 诊断日志只在关于页（tab 4），不在更新页（tab 5）
        let s5 = SettingsUi { tab: 5, ..base_s };
        let l5 = settings_layout(1440.0, 900.0, &s5);
        assert!(!has_btn(&l5, ST_BTN_DIAGNOSTIC));
        // 关于页两个按钮热区互不重叠
        let hits: Vec<_> = l4.elems.iter().filter(|e| matches!(e.hit, SettingsHit::Button(ST_BTN_COPY_VERSION) | SettingsHit::Button(ST_BTN_DIAGNOSTIC))).collect();
        assert_eq!(hits.len(), 2);
        assert!(hits[0].rect.1 + hits[0].rect.3 <= hits[1].rect.1 + 0.01);
        assert!(!l4.elems.iter().any(|e| e.hit == SettingsHit::Row(ST_ROW_KEYS)));
        assert!(!l4.elems.iter().any(|e| e.hit == SettingsHit::Row(ST_ROW_STORAGE)));
    }

    #[test]
    fn settings_update_tab_layout_fits_and_wires_controls() {
        let cache = SettingsCacheUi {
            rows: Vec::new(), total_clearable: 0, session_bytes: 0, search_history_count: 0,
            reports_count: 0, downloads_count: 0, downloads_bytes: 0,
            cache_dir: String::new(), downloads_dir: String::new(),
        };
        let base_s = SettingsUi {
            tab: 5, scroll: 0.0, dropdown: 0, auto_clean: false, cap_choice: 0, last_clean_text: "",
            cache: &cache, confirm: None, keys_tab: 0, tray_close: false, remember_window: false,
            remember_settings: false, autostart: false, interp_on: false, interp_quality: 0,
            interp_runtime_quality: 0, interp_occlusion: false, perf_hud: false, target_choice: 0,
            cas_level: 0, deband: 0, fsr_easu: false, volume_normalize: true, download_quality: 0, target_opts: &[], interp_out_text: "",
            version: "test", state_dir: "", font_ui: 1, font_comment: 1, font_nav: 1,
            font_danmaku: 1, font_detail: 1, font_group_collapsed: false,
            comment_avatar: 1, rail_item: 1, update: SettingsUpdateUi::default(),
        };
        let l = settings_layout(1440.0, 900.0, &base_s);
        assert!(l.content_h <= 598.0 + 0.01, "更新页总高 {} 超出内容区 598（首次打开不应出现滚动条）", l.content_h);
        let has = |hit: SettingsHit| l.elems.iter().any(|e| e.hit == hit);
        assert!(has(SettingsHit::Button(ST_BTN_UPDATE_CHECK)));
        assert!(has(SettingsHit::Button(ST_BTN_WHATS_NEW)));
        assert!(has(SettingsHit::Toggle(ST_TOGGLE_AUTOCHECK)));
        assert!(has(SettingsHit::Toggle(ST_TOGGLE_UPDATE_NOTIFY)));
        assert!(has(SettingsHit::Toggle(ST_TOGGLE_WHATS_NEW)));
        assert!(has(SettingsHit::Dropdown(ST_DD_CHANNEL)));
        assert!(has(SettingsHit::Dropdown(ST_DD_ROUTE)));
        assert!(has(SettingsHit::Dropdown(ST_DD_PROXY)));
        for i in 0..SETTINGS_TAB_COUNT as u8 {
            assert!(has(SettingsHit::Tab(i)), "缺少第 {} 个侧栏 Tab 热区", i);
        }
        let upd = SettingsUpdateUi { channel: 1, route: 2, proxy: 1, ..SettingsUpdateUi::default() };
        let s2 = SettingsUi { update: upd, ..base_s };
        assert_eq!(settings_dd_selected(&s2, ST_DD_CHANNEL), 1);
        assert_eq!(settings_dd_selected(&s2, ST_DD_ROUTE), 2);
        assert_eq!(settings_dd_selected(&s2, ST_DD_PROXY), 1);
        assert_eq!(settings_dd_options(&s2, ST_DD_CHANNEL).len(), 2);
        assert_eq!(settings_dd_options(&s2, ST_DD_ROUTE).len(), 4);
        assert_eq!(settings_dd_options(&s2, ST_DD_PROXY).len(), crate::updater::ACCEL_PROXIES.len());
        // 各卡片命中矩形互不重叠（状态按钮 / 开关 / 下拉）
        let mut rects: Vec<(f32, f32, f32, f32)> = Vec::new();
        for e in &l.elems {
            if matches!(
                e.hit,
                SettingsHit::Button(ST_BTN_UPDATE_CHECK)
                    | SettingsHit::Button(ST_BTN_WHATS_NEW)
                    | SettingsHit::Toggle(ST_TOGGLE_AUTOCHECK)
                    | SettingsHit::Toggle(ST_TOGGLE_UPDATE_NOTIFY)
                    | SettingsHit::Toggle(ST_TOGGLE_WHATS_NEW)
                    | SettingsHit::Dropdown(ST_DD_CHANNEL)
                    | SettingsHit::Dropdown(ST_DD_ROUTE)
                    | SettingsHit::Dropdown(ST_DD_PROXY)
            ) {
                for r in &rects {
                    let overlap = e.rect.0 < r.0 + r.2 && e.rect.0 + e.rect.2 > r.0 && e.rect.1 < r.1 + r.3 && e.rect.1 + e.rect.3 > r.1;
                    assert!(!overlap, "更新页控件热区重叠: {:?} vs {:?}", e.rect, r);
                }
                rects.push(e.rect);
            }
        }
        assert_eq!(rects.len(), 8);
    }
}

#[cfg(test)]
mod works_top_icon_tests {
    use super::{
        back_arrow_rect, immersive_account_rect_ex, immersive_msg_rect_ex, immersive_top_account_msg_hit,
        search_rect_ex, UiHit,
    };

    fn center(r: (f32, f32, f32, f32)) -> (f32, f32) {
        (r.0 + r.2 * 0.5, r.1 + r.3 * 0.5)
    }

    #[test]
    fn normal_immersive_pages_keep_account_and_msg_hits() {
        for &(cw, comments_open, logged_in) in &[
            (2560.0, true, true),
            (1440.0, false, true),
            (1280.0, true, false),
        ] {
            let ar = immersive_account_rect_ex(cw, logged_in, comments_open);
            let mr = immersive_msg_rect_ex(cw, comments_open);
            let (ax, ay) = center(ar);
            let (mx, my) = center(mr);
            assert_eq!(immersive_top_account_msg_hit(cw, ax, ay, comments_open, logged_in, false), Some(UiHit::LoginBtn));
            assert_eq!(immersive_top_account_msg_hit(cw, mx, my, comments_open, logged_in, false), Some(UiHit::TopIcon(1)));
        }
    }

    #[test]
    fn author_works_source_hides_both_icons_and_leaves_neighbors_untouched() {
        for &(cw, comments_open, logged_in) in &[
            (2560.0, true, true),
            (1920.0, false, true),
            (1366.0, true, false),
        ] {
            let ar = immersive_account_rect_ex(cw, logged_in, comments_open);
            let mr = immersive_msg_rect_ex(cw, comments_open);
            // 中心点与四角内侧全部不再命中账户/消息
            for r in [ar, mr] {
                let (cx, cy) = center(r);
                for (px, py) in [(cx, cy), (r.0 + 1.0, r.1 + 1.0), (r.0 + r.2 - 1.0, r.1 + r.3 - 1.0)] {
                    assert_eq!(
                        immersive_top_account_msg_hit(cw, px, py, comments_open, logged_in, true),
                        None
                    );
                }
            }
            // 隐藏区域与返回箭头、搜索框几何不重叠（穿透命中不会误伤左侧控件）
            let (bx, by) = center(back_arrow_rect());
            assert_eq!(immersive_top_account_msg_hit(cw, bx, by, comments_open, logged_in, false), None);
            let (qx, qy) = center(search_rect_ex(cw, logged_in, false));
            assert_eq!(immersive_top_account_msg_hit(cw, qx, qy, comments_open, logged_in, false), None);
        }
    }
}

#[cfg(test)]
mod immersive_topbar_hittest_tests {
    use super::*;

    // v1.1.7：沉浸式详情页左上的返回箭头与搜索胶囊整个外接框（含 6px 外扩）都必须返回 true
    // （WM_NCHITTEST 走 HTCLIENT），否则 y<TOP_H 的上半部会被当成标题栏拖动吞掉点击。
    #[test]
    fn immersive_topbar_client_at_covers_whole_back_arrow_and_search_pill() {
        set_immersive_layout(true);
        let cw = 1554.0;
        let (bx, by, bw, bh) = back_arrow_rect();
        for iy in 0..=(bh as i32 + 12) {
            for ix in 0..=(bw as i32 + 12) {
                let lx = bx - 6.0 + ix as f32;
                let ly = by - 6.0 + iy as f32;
                assert!(immersive_topbar_client_at(lx, ly, cw), "back({lx},{ly})");
            }
        }
        let (qx, qy, qw, qh) = search_rect(cw, true);
        for iy in 0..=(qh as i32 + 12) {
            for ix in 0..=(qw as i32 + 12) {
                let lx = qx - 6.0 + ix as f32;
                let ly = qy - 6.0 + iy as f32;
                assert!(immersive_topbar_client_at(lx, ly, cw), "search({lx},{ly})");
            }
        }
        // 顶栏空白拖动区仍归标题栏；非沉浸布局不扩展排除区。
        assert!(!immersive_topbar_client_at(qx + qw + 40.0, 30.0, cw));
        set_immersive_layout(false);
        assert!(!immersive_topbar_client_at(bx + 20.0, by + 10.0, cw));
    }
}

#[cfg(test)]
mod login_qr_card_tests {
    use super::*;

    #[test]
    fn login_qr_refresh_button_and_tile_stay_inside_card_without_overlap() {
        for (cw, ch) in [(1280.0, 800.0), (1600.0, 900.0), (1024.0, 700.0), (900.0, 640.0)] {
            let (mx, my, mw, mh) = login_modal_rect(cw, ch, false);
            let (tx, ty, tw, th) = login_qr_tile_rect(cw, ch);
            let (bx, by, bw, bh) = login_refresh_rect(cw, ch);
            let (cx, cy, cw_btn, ch_btn) = login_close_rect(cw, ch, false);

            assert!(tx >= mx + 8.0 && tx + tw <= mx + mw - 8.0, "二维码横向越界 {}", cw);
            assert!(ty >= my + LOGIN_HEADER_H && ty + th < my + mh, "二维码纵向越界 {}", ch);
            assert!(bx >= mx + 8.0 && bx + bw <= mx + mw - 8.0, "刷新按钮横向越界 {}", cw);
            assert!(by >= ty + th + 8.0, "刷新按钮不得压住二维码 {}", ch);
            assert!(by + bh <= my + mh - 30.0, "刷新按钮不得压住底部提示 {}", ch);
            assert!(cx + cw_btn <= mx + mw && cy >= my && cy + ch_btn < ty, "关闭按钮不得压住二维码");
        }
    }
}

#[cfg(test)]
mod input_caret_tests {
    use super::*;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

    unsafe fn test_dwrite() -> dw::IDWriteFactory {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        dw::DWriteCreateFactory(dw::DWRITE_FACTORY_TYPE_SHARED).expect("DWriteCreateFactory")
    }

    unsafe fn test_layout(factory: &dw::IDWriteFactory, s: &str, font_size: f32) -> dw::IDWriteTextLayout {
        let fmt = factory
            .CreateTextFormat(
                w!("Microsoft YaHei UI"),
                None,
                dw::DWRITE_FONT_WEIGHT(400),
                dw::DWRITE_FONT_STYLE_NORMAL,
                dw::DWRITE_FONT_STRETCH_NORMAL,
                font_size,
                w!("zh-CN"),
            )
            .expect("CreateTextFormat");
        let _ = fmt.SetWordWrapping(dw::DWRITE_WORD_WRAPPING_NO_WRAP);
        let wide: Vec<u16> = s.encode_utf16().collect();
        factory.CreateTextLayout(&wide, &fmt, 32768.0, 64.0).expect("CreateTextLayout")
    }

    unsafe fn dwrite_caret_x(factory: &dw::IDWriteFactory, s: &str, u16_pos: u32) -> f32 {
        let l = test_layout(factory, s, 14.0);
        layout_caret_x(&l, u16_pos, s.encode_utf16().count() as u32)
    }

    unsafe fn dwrite_prefix_metrics_w(factory: &dw::IDWriteFactory, s: &str) -> f32 {
        let l = test_layout(factory, s, 14.0);
        let mut m = dw::DWRITE_TEXT_METRICS::default();
        l.GetMetrics(&mut m).unwrap();
        m.widthIncludingTrailingWhitespace
    }

    #[test]
    fn snap_utf16_pos_handles_surrogates_and_bounds() {
        assert_eq!(snap_utf16_pos("a😀b", 0), 0);
        assert_eq!(snap_utf16_pos("a😀b", 1), 1);
        assert_eq!(snap_utf16_pos("a😀b", 2), 1, "代理对中间应吸附到高代理前");
        assert_eq!(snap_utf16_pos("a😀b", 3), 3);
        assert_eq!(snap_utf16_pos("a😀b", 4), 4);
        assert_eq!(snap_utf16_pos("a😀b", 99), 4);
        assert_eq!(snap_utf16_pos("", 10), 0);
    }

    #[test]
    fn input_scroll_x_keeps_caret_in_view() {
        assert_eq!(input_scroll_x(50.0, 200.0), 0.0);
        assert_eq!(input_scroll_x(200.0, 200.0), 0.0);
        assert!((input_scroll_x(260.0, 200.0) - 60.0).abs() < 1e-6);
        // 删除字符后 caret_rel 变小，scroll_x 立即回退。
        assert_eq!(input_scroll_x(120.0, 200.0), 0.0);
        assert_eq!(input_scroll_x(100.0, 0.0), 0.0);
    }

    #[test]
    fn dwrite_caret_uses_real_advances_and_trailing_space() {
        unsafe {
            let f = test_dwrite();
            let x_iiii = dwrite_caret_x(&f, "iiii", 4);
            let x_wwww = dwrite_caret_x(&f, "WWWW", 4);
            let x_cjk = dwrite_caret_x(&f, "中文测字", 4);
            assert!(x_iiii < x_wwww * 0.55, "比例字体 i/W 宽度必须不同: i={} W={}", x_iiii, x_wwww);
            assert!(x_iiii < x_cjk * 0.45, "窄英文 i 应远窄于等字符数中文: i={} cjk={}", x_iiii, x_cjk);
            // 旧字符数估算把 4 个 i 估成 4*14*0.56=31.36px，真实 DWrite 宽度相差甚远。
            let est_old = est_text_w_raw("iiii", 14.0);
            assert!((x_iiii - est_old).abs() > 5.0, "必须按 DWrite 实测而非固定字宽估算: real={} est={}", x_iiii, est_old);

            // 尾随空格必须计入 caret 位置（GetMetrics 的 width 不含尾随空格，widthIncludingTrailingWhitespace 含）。
            let x_nospace = dwrite_caret_x(&f, "你好", 2);
            let x_space = dwrite_caret_x(&f, "你好 ", 3);
            assert!(x_space > x_nospace + 2.0, "尾随空格后的 caret 应右移: {} vs {}", x_space, x_nospace);
            assert!((x_space - dwrite_prefix_metrics_w(&f, "你好 ")).abs() < 0.5);
        }
    }

    #[test]
    fn dwrite_caret_matches_independent_prefix_layout() {
        unsafe {
            let f = test_dwrite();
            let samples = [
                "iIl1!WM@中文字abc中文123  ",
                "a中b文c测d试😀后接英文XYZ",
                "   leading and trailing  ",
                "😀😀中文😀",
            ];
            for s in samples {
                let l = test_layout(&f, s, 14.0);
                let total_u16 = s.encode_utf16().count() as u32;
                for u16_pos in 0..=total_u16 {
                    let pos = snap_utf16_pos(s, u16_pos);
                    let got = layout_caret_x(&l, pos, total_u16);
                    // 独立按前缀文本新建 DWrite 布局测量宽度（不同代码路径交叉验证）。
                    let mut prefix_units: Vec<u16> = s.encode_utf16().take(pos as usize).collect();
                    while prefix_units.last() == Some(&0) {
                        prefix_units.pop();
                    }
                    let prefix: String = String::from_utf16_lossy(&prefix_units);
                    let expect = dwrite_prefix_metrics_w(&f, &prefix);
                    assert!(
                        (got - expect).abs() < 1.0,
                        "prefix caret 不匹配 s={:?} u16={} got={:.3} expect={:.3}",
                        s, pos, got, expect
                    );
                }
            }
        }
    }

    #[test]
    fn caret_tracks_last_char_through_continuous_input_delete_and_ime() {
        unsafe {
            let f = test_dwrite();
            let view_x = 120.0f32;
            let inner_w = 210.0f32; // view_w = 213
            let mut buf = String::new();
            let type_seq: Vec<char> = "a中b文c测d试 iiiWWW 123!😀混合Input".chars().collect();

            let check = |buf: &str, comp: &str, comp_cursor: u32| {
                let l = test_layout(&f, &format!("{}{}", buf, comp), 14.0);
                let total_u16 = buf.encode_utf16().count() as u32 + comp.encode_utf16().count() as u32;
                let caret_u16 = if comp.is_empty() {
                    buf.encode_utf16().count() as u32
                } else {
                    buf.encode_utf16().count() as u32 + snap_utf16_pos(comp, comp_cursor)
                };
                let caret_rel = layout_caret_x(&l, caret_u16, total_u16);
                let scroll_x = input_scroll_x(caret_rel, inner_w);
                let caret_x = (view_x + caret_rel - scroll_x).clamp(view_x, view_x + inner_w);
                assert!(caret_x >= view_x - 1e-4 && caret_x <= view_x + inner_w + 1e-4, "caret 越界 {}", caret_x);
                if comp.is_empty() {
                    assert_eq!(caret_u16, buf.encode_utf16().count() as u32, "无组字时 caret 必须紧跟最后一个字");
                    let prefix_w = dwrite_prefix_metrics_w(&f, buf);
                    assert!((caret_rel - prefix_w).abs() < 0.5, "caret_rel={} prefix_w={}", caret_rel, prefix_w);
                }
            };

            for &c in &type_seq {
                buf.push(c);
                check(&buf, "", 0);
            }
            // 连续 Backspace 删除一半再全部删空。
            for _ in 0..12 {
                buf.pop();
                check(&buf, "", 0);
            }
            // IME 组字：逐字母组字 -> 组字内左移光标 -> 上屏部分字继续组字 -> 结束组字提交 -> 继续删除。
            let comp_steps = ["n", "ni", "nih", "niha", "nihao"];
            for cs in comp_steps {
                check(&buf, cs, cs.len() as u32);
            }
            check(&buf, "nihao", 2); // 组字内光标移到 ni|hao
            check(&buf, "nihao", 99); // 越界 cursor 夹取到末尾
            buf.push_str("你好");
            check(&buf, "", 0);
            buf.push('吗');
            check(&buf, "", 0);
            while !buf.is_empty() {
                buf.pop();
                check(&buf, "", 0);
            }
            assert_eq!(buf, "");
        }
    }
}

pub fn caret_selftest() -> Result<(), String> {
    caret_selftest_impl::run()
}

mod caret_selftest_impl {
    use super::*;
    use windows::Win32::Foundation::HINSTANCE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

    const PHYS_W: u32 = 1680;
    const PHYS_H: u32 = 2048;

    struct Case {
        label: String,
        text: String,
        ime: Option<(String, u32)>,
        size: f32,
        view_w: f32,
        focused: bool,
        caret_on: bool,
    }

    impl Case {
        fn end(label: &str, text: &str, size: f32, view_w: f32) -> Self {
            Case { label: label.into(), text: text.into(), ime: None, size, view_w, focused: true, caret_on: true }
        }
        fn comp(label: &str, text: &str, c: &str, cur: u32, size: f32, view_w: f32) -> Self {
            Case { label: label.into(), text: text.into(), ime: Some((c.into(), cur)), size, view_w, focused: true, caret_on: true }
        }
    }

    fn build_cases() -> Vec<Case> {
        let mut v = vec![
            Case::end("纯中文", "中文输入法测试", 14.0, 320.0),
            Case::end("窄字母 i", "iiii", 14.0, 320.0),
            Case::end("宽字母 W", "WWWW", 14.0, 320.0),
            Case::end("中英混排", "a中b文c测d试e验f123", 14.0, 320.0),
            Case::end("尾随空格", "中文abc   ", 14.0, 320.0),
            Case::end("Emoji代理对", "a😀中文🚀b", 14.0, 320.0),
            Case::end("长文水平滚动", "这是一段很长很长的输入内容 mixed English Words 连续输入时光标依然紧跟最后一个字 ABCxyz", 14.0, 280.0),
            Case::comp("组字光标在末尾", "已提交中文abc", "nihao", 5, 14.0, 320.0),
            Case::comp("组字内移动光标", "已提交中文", "nihao", 2, 14.0, 320.0),
            Case::end("回复前缀混排", "回复 @张三同学：hello 世界", 13.5, 280.0),
            Case::end("小字号12.5", "搜索douyin12", 12.5, 240.0),
            Case::end("大字号直播17", "直播互动Test中", 17.0, 300.0),
            Case::end("空串聚焦", "", 14.0, 320.0),
        ];
        // 连续逐字输入 + 连续逐字删除全序列快照。
        let type_seq: Vec<char> = "a中b文c测d试efg中文再输abc ".chars().collect();
        let mut buf = String::new();
        for (i, &c) in type_seq.iter().enumerate() {
            buf.push(c);
            v.push(Case::end(&format!("连续输入+{:02}", i + 1), &buf, 14.0, 260.0));
        }
        for i in 0..type_seq.len() {
            buf.pop();
            v.push(Case::end(&format!("连续删除-{:02}", i + 1), &buf, 14.0, 260.0));
        }
        // IME 组字逐字母增长 -> 取消 -> 重新组字上屏。
        let mut prev = "";
        for cs in ["z", "zh", "zho", "zhon", "zhong", "zhongw", "zhongwe", "zhongwen"] {
            let label = format!("组字 {}->{}", prev, cs);
            v.push(Case::comp(&label, "前缀中文", cs, cs.len() as u32, 14.0, 260.0));
            prev = cs;
        }
        v.push(Case::end("Esc取消组字后", "前缀中文", 14.0, 260.0));
        v.push(Case::comp("重新组字ces", "前缀中文", "ces", 3, 14.0, 260.0));
        v.push(Case::end("上屏测试后", "前缀中文测试", 14.0, 260.0));
        v
    }

    unsafe fn independent_rel_x(
        dwrite: &dw::IDWriteFactory,
        display: &str,
        font_size: f32,
        box_h: f32,
        caret_u16: u32,
    ) -> (f32, f32) {
        let fmt = dwrite
            .CreateTextFormat(
                w!("Microsoft YaHei UI"),
                None,
                dw::DWRITE_FONT_WEIGHT(400),
                dw::DWRITE_FONT_STYLE_NORMAL,
                dw::DWRITE_FONT_STRETCH_NORMAL,
                font_size,
                w!("zh-CN"),
            )
            .expect("CreateTextFormat");
        let _ = fmt.SetWordWrapping(dw::DWRITE_WORD_WRAPPING_NO_WRAP);
        let wide: Vec<u16> = display.encode_utf16().collect();
        let l = dwrite.CreateTextLayout(&wide, &fmt, 32768.0, box_h.max(1.0)).expect("CreateTextLayout");
        let total = wide.len() as u32;
        let ht = layout_caret_x(&l, caret_u16, total);
        let mut m = dw::DWRITE_TEXT_METRICS::default();
        l.GetMetrics(&mut m).map_err(|e| format!("GetMetrics: {}", e)).unwrap();
        (ht, m.widthIncludingTrailingWhitespace)
    }

    unsafe fn read_comp_rgb(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        tex: &ID3D11Texture2D,
    ) -> Result<(u32, u32, Vec<u8>), String> {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut d);
        let sd = D3D11_TEXTURE2D_DESC {
            Width: d.Width,
            Height: d.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: d.Format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut st_opt: Option<ID3D11Texture2D> = None;
        device.CreateTexture2D(&sd, None, Some(&mut st_opt)).map_err(|e| format!("staging tex: {}", e))?;
        let st = st_opt.ok_or("staging tex null")?;
        let src_res: ID3D11Resource = tex.cast().map_err(|e| e.to_string())?;
        let dst_res: ID3D11Resource = st.cast().map_err(|e| e.to_string())?;
        ctx.CopyResource(&dst_res, &src_res);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).map_err(|e| format!("Map staging: {}", e))?;
        let w = d.Width as usize;
        let h = d.Height as usize;
        let row_bytes = mapped.RowPitch as usize;
        let base = mapped.pData as *const u8;
        let mut rgb = vec![0u8; w * h * 3];
        for y in 0..h {
            let row = std::slice::from_raw_parts(base.add(y * row_bytes), w * 4);
            for x in 0..w {
                let o = (y * w + x) * 3;
                rgb[o] = row[x * 4 + 2];
                rgb[o + 1] = row[x * 4 + 1];
                rgb[o + 2] = row[x * 4];
            }
        }
        ctx.Unmap(&dst_res, 0);
        Ok((d.Width, d.Height, rgb))
    }

    pub fn run() -> Result<(), String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let out = std::env::var("RUSTDY_CARET_OUT").unwrap_or_else(|_| "caret_report".to_string());
            std::fs::create_dir_all(&out).map_err(|e| format!("create out dir: {}", e))?;
            let dwrite: dw::IDWriteFactory = dw::DWriteCreateFactory(dw::DWRITE_FACTORY_TYPE_SHARED)
                .map_err(|e| format!("DWriteCreateFactory: {}", e))?;

            let hwnd = crate::render::create_window("Rustreel Caret SelfTest", PHYS_W as i32, PHYS_H as i32, false)?;
            let mut dev_opt: Option<ID3D11Device> = None;
            let mut ctx_opt: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HINSTANCE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev_opt),
                None,
                Some(&mut ctx_opt),
            )
            .map_err(|e| format!("D3D11CreateDevice: {}", e))?;
            let device = dev_opt.ok_or("d3d device null")?;
            let rr = crate::render::Renderer::new(
                device.as_raw(),
                hwnd,
                PHYS_W,
                PHYS_H,
                crate::VS_CSO,
                crate::PS_CSO,
            )?;
            let mut ui = Ui::new(&device, &rr.swap)?;
            ui.recreate(&device, &rr.swap)?;
            let comp_bmp = ui.comp_bmp().ok_or("comp_bmp null")?;
            let comp_img: d2d::ID2D1Image = comp_bmp.cast().map_err(|e| format!("cast comp_bmp: {}", e))?;
            let comp_tex = ui.comp_tex().ok_or("comp_tex null")?;
            let box_bg = solid(&ui.ctx, 0.16, 0.17, 0.20, 1.0);
            let orig_scale = ui_scale();
            let cases = build_cases();
            let box_h = 32.0f32;
            let row_h = 42.0f32;
            let box_x = 270.0f32;
            let text_pad = 12.0f32;

            let mut report = String::new();
            report.push_str("ui_scale,font_scale,page,checked_rows,max_caret_x_err_phys_px,max_right_gap_logical_px\n");
            let mut total_checked = 0usize;
            let mut failures: Vec<String> = Vec::new();

            for (s, fs) in [(1.0f32, 1.0f32), (1.25, 1.0), (1.5, 1.0), (2.0, 1.0), (1.25, 1.2), (2.0, 1.2)] {
                let _fg = font_scale_guard(fs);
                set_ui_scale(s);
                let log_h = (PHYS_H as f32) / s;
                let rows_per_page = (((log_h - 40.0) / row_h).floor() as usize).max(1).min(cases.len());
                let npages = (cases.len() + rows_per_page - 1) / rows_per_page;
                for page in 0..npages {
                    let start = page * rows_per_page;
                    let end = ((page + 1) * rows_per_page).min(cases.len());
                    let slice = &cases[start..end];

                    ui.ctx.SetTarget(Some(&comp_img));
                    ui.ctx.BeginDraw();
                    let _ = ui.ctx.Clear(Some(&d2dc::D2D1_COLOR_F { r: 0.10, g: 0.11, b: 0.14, a: 1.0 }));
                    let _ = ui.ctx.SetTransform(&Matrix3x2 { M11: s, M12: 0.0, M21: 0.0, M22: s, M31: 0.0, M32: 0.0 });
                    let _ = ui.ctx.SetTextAntialiasMode(d2d::D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                    let mut row_geoms: Vec<(InputCaretGeom, &Case)> = Vec::new();
                    for (i, c) in slice.iter().enumerate() {
                        let row_y = 18.0 + i as f32 * row_h;
                        ui.text(&c.label, 12.5, 400, 0, 1, false, 14.0, row_y, 240.0, box_h, &ui.pal.sub);
                        ui.fill_rr(box_x, row_y, c.view_w + text_pad + 8.0, box_h, 8.0, &box_bg);
                        let ime = c.ime.as_ref().map(|(cs, cur)| (cs.as_str(), *cur));
                        let g = ui.draw_input_field(
                            InputFieldId::Search,
                            &c.text,
                            c.size,
                            box_x + text_pad,
                            row_y,
                            c.view_w,
                            box_h,
                            c.focused,
                            ime,
                            c.caret_on,
                        );
                        row_geoms.push((g, c));
                    }
                    ui.ctx.EndDraw(None, None).map_err(|e| format!("EndDraw: {}", e))?;
                    ui.ctx.SetTarget(None::<&d2d::ID2D1Image>);
                    rr.ctx.Flush();
                    let (pw, ph, rgb) = read_comp_rgb(&rr.device, &rr.ctx, &comp_tex)?;

                    let mut max_x_err = 0.0f32;
                    let mut max_right_gap = 0.0f32;
                    for (g, c) in &row_geoms {
                        if !c.focused || !c.caret_on {
                            continue;
                        }
                        let comp_s = c.ime.as_ref().map(|(s, _)| s.as_str()).unwrap_or("");
                        let display = format!("{}{}", c.text, comp_s);
                        let text_u16 = c.text.encode_utf16().count() as u32;
                        let comp_u16 = comp_s.encode_utf16().count() as u32;
                        let total_u16 = text_u16 + comp_u16;
                        let exp_u16 = if comp_u16 == 0 {
                            text_u16
                        } else {
                            text_u16 + snap_utf16_pos(comp_s, c.ime.as_ref().map(|x| x.1).unwrap_or(0)).min(comp_u16)
                        };
                        let (exp_ht, exp_metrics_w) = independent_rel_x(&dwrite, &display, c.size * font_scale(), box_h, exp_u16);
                        if (g.caret_rel - exp_ht).abs() > 0.05 {
                            failures.push(format!("{}: caret_rel {} != DWrite HitTest {}", c.label, g.caret_rel, exp_ht));
                        }
                        if exp_u16 == total_u16 && (g.caret_rel - exp_metrics_w).abs() > 1.0 {
                            failures.push(format!("{}: caret_rel {} != widthIncludingTrailingWhitespace {}", c.label, g.caret_rel, exp_metrics_w));
                        }

                        // 像素级验证：期望 caret 矩形内部必须为高亮竖线（直接命中 DWrite 计算出的 x 坐标），
                        // 且 caret 右侧到输入框右缘之间不得出现任何文字/`…`/`|` 墨迹。
                        let phys_cx = g.caret_x * s;
                        let cy0 = ((g.bar_top + 2.0) * s).ceil() as i32;
                        let cy1 = ((g.bar_top + g.bar_h - 3.0) * s).floor() as i32;
                        let bar_w_px = 1.5 * s;
                        let r0_bar = (phys_cx.floor() as i32).max(0);
                        let r1_bar = ((phys_cx + bar_w_px).ceil() as i32 - 1).max(r0_bar).min(pw as i32 - 1);
                        let bg_cx = ((g.box_x - 8.0) * s).floor().max(0.0) as usize;
                        let bg_cy = ((g.bar_top + g.bar_h * 0.5) * s).floor().max(0.0) as usize;
                        let bg_r = rgb[(bg_cy * pw as usize + bg_cx) * 3] as f32;
                        let mut alpha_sum = 0.0f32;
                        let mut row_cnt = 0usize;
                        for cy in cy0.max(0)..=cy1.min(ph as i32 - 1) {
                            for cx in r0_bar..=r1_bar {
                                let o = (cy as usize * pw as usize + cx as usize) * 3;
                                let a = ((rgb[o] as f32 - bg_r) / (235.0 - 41.0)).clamp(0.0, 1.0);
                                alpha_sum += a;
                            }
                            row_cnt += 1;
                        }
                        let fill_frac = if row_cnt > 0 { alpha_sum / (bar_w_px * row_cnt as f32) } else { 0.0 };
                        if fill_frac < 0.88 {
                            failures.push(format!("{}: 期望 caret 矩形 alpha 覆盖率 {:.3} 过低（caret 未精确落在 DWrite 实测位置）", c.label, fill_frac));
                        }
                        max_x_err = max_x_err.max((1.0 - fill_frac).abs() * bar_w_px);
                        let box_top_phys = ((g.bar_top - (box_h - g.bar_h) * 0.5) * s).max(0.0);
                        let full_y0 = (box_top_phys + 2.0 * s).ceil() as i32;
                        let full_y1 = ((box_top_phys + box_h * s) - 2.0 * s).floor() as i32;
                        if exp_u16 == total_u16 {
                            // caret 右侧输入框内不得有任何文字/`…`/`|` 墨迹（必须全为背景色）。
                            let r0 = ((phys_cx + 1.5 * s).ceil() as i32) + 1;
                            let r1 = (((g.box_x + c.view_w) * s).floor() as i32).min(pw as i32 - 1);
                            let mut extra_ink = 0usize;
                            for cy in full_y0.max(0)..=full_y1.min(ph as i32 - 1) {
                                for cx in r0..=r1 {
                                    if cx < 0 {
                                        continue;
                                    }
                                    let o = (cy as usize * pw as usize + cx as usize) * 3;
                                    if rgb[o] > 100 {
                                        extra_ink += 1;
                                    }
                                }
                            }
                            if extra_ink > 0 {
                                failures.push(format!("{}: caret 右侧出现 {} 个非背景亮点（多余光标/省略号/越界字）", c.label, extra_ink));
                            }
                            let last_visible_char = if !comp_s.is_empty() {
                                comp_s.chars().last()
                            } else {
                                c.text.chars().last()
                            };
                            if total_u16 > 0 && last_visible_char.map(|ch| !ch.is_whitespace()).unwrap_or(false) {
                                // 末字符非空白（空格本身无墨迹）：最右侧文字墨迹与 caret 左缘间距必须很小。

                                let l0 = (g.box_x * s).floor() as i32;
                                let l1 = phys_cx.floor() as i32 - 1;
                                let mut last_ink_x: Option<i32> = None;
                                for cx in l0..=l1 {
                                    let mut found = false;
                                    for cy in cy0..=cy1 {
                                        if cy < 0 || cy >= ph as i32 || cx < 0 {
                                            continue;
                                        }
                                        let o = (cy as usize * pw as usize + cx as usize) * 3;
                                        if rgb[o] > 100 {
                                            found = true;
                                            break;
                                        }
                                    }
                                    if found {
                                        last_ink_x = Some(cx);
                                    }
                                }
                                match last_ink_x {
                                    Some(lx) => {
                                        let gap = (phys_cx - lx as f32) / s;
                                        max_right_gap = max_right_gap.max(gap);
                                        if gap > 12.0 {
                                            failures.push(format!("{}: 最后一字与 caret 间距过大 {:.2} 逻辑px", c.label, gap));
                                        }
                                    }
                                    None => {
                                        failures.push(format!("{}: 未在 caret 左侧找到最后一个字的墨迹", c.label));
                                    }
                                }
                            }
                        }
                    }
                    let file = format!("caret_s{:03}_f{:03}_p{}.png", (s * 100.0).round() as u32, (fs * 100.0).round() as u32, page + 1);
                    crate::png::write_rgb_png(&format!("{}/{}", out, file), pw, ph, &rgb)?;
                    report.push_str(&format!(
                        "{:.2},{:.2},{},{},{:.3},{:.3}\n",
                        s, fs, file, slice.len(), max_x_err, max_right_gap
                    ));
                    println!("[caret-selftest] scale={:.2} fs={:.2} page={} rows={} checked -> max_x_err={:.2}px max_gap={:.2}dip", s, fs, page + 1, slice.len(), max_x_err, max_right_gap);
                    total_checked += slice.len();
                }
            }
            set_ui_scale(orig_scale);
            std::fs::write(format!("{}/summary.csv", out), &report).map_err(|e| format!("write summary: {}", e))?;
            println!("[caret-selftest] total_cases={} failures={} out={}", total_checked, failures.len(), out);
            crate::logln!("[caret-selftest] total_cases={} failures={}", total_checked, failures.len());
            if !failures.is_empty() {
                for f in failures.iter().take(20) {
                    eprintln!("[caret-selftest FAIL] {}", f);
                }
                return Err(format!("caret-selftest failed with {} error(s)", failures.len()));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod search_layout_fix_tests {
    use super::*;

    #[test]
    fn official_search_grid_and_top_rows_alignment() {
        let old_imm = immersive_layout_ctx();
        set_immersive_layout(false);
        let cw = 2560.0f32 / 1.5; // 官方参考图逻辑宽 1706.67
        let ch = 1379.0f32 / 1.5;
        let chips = vec!["全部".to_string(), "开荒".to_string(), "小程序".to_string(), "配将".to_string()];
        let m = search_grid_metrics(cw, ch, &chips, 8, 17, false);
        assert_eq!(m.cols, 5);
        assert!((m.card_w - 240.0).abs() < 0.5, "card_w={}", m.card_w);
        assert!((m.gap - 22.0).abs() < 0.5);
        assert!(m.thumb_h > m.card_w * 1.3, "封面必须是竖版 3:4 而非横版: thumb_h={} card_w={}", m.thumb_h, m.card_w);
        assert!((m.top - 134.0).abs() < 0.5, "m.top={}", m.top);
        assert!((m.x0 - 209.33).abs() < 1.0, "m.x0={}", m.x0);
        // tabs 左、chips 左、网格左对齐；筛选按钮右与网格右对齐。
        assert!((browse_search_tab_rect(cw, 0).0 - m.x0).abs() < 0.01);
        let cr = search_chip_rects(cw, &chips);
        assert!((cr[0].0 - m.x0).abs() < 0.01);
        let fr = search_filter_rect(cw);
        assert!((fr.0 + fr.2 - (m.x0 + m.w)).abs() < 0.5, "filter right={} grid right={}", fr.0 + fr.2, m.x0 + m.w);
        // 多列/筛选与 tabs 同一行
        assert!((fr.1 - browse_search_tab_rect(cw, 0).1).abs() < 0.01);
        assert_eq!(m.related_slot, Some(7));
        assert!(search_slot_video_idx(&m, 7).is_none());
        assert_eq!(search_slot_video_idx(&m, 8), Some(7));

        // 15 个短筛选词全部单行不换行
        let many: Vec<String> = (0..15).map(|i| format!("词{}", i)).collect();
        let mcr = search_chip_rects(cw, &many);
        assert!(mcr.len() >= 10);
        for r in &mcr {
            assert_eq!(r.1, 92.0);
            assert_eq!(r.3, 24.0);
        }

        // 搜索页顶栏搜索框 500×35；普通顶栏仍 520×44
        let (qx, _qy, qw, qh) = search_rect_ex(cw, true, true);
        assert!((qw - 500.0).abs() < 0.01 && (qh - 35.0).abs() < 0.01, "sp search w={} h={}", qw, qh);
        let _ = qx;
        let (_qx2, _qy2, qw2, qh2) = search_rect_ex(1280.0, true, false);
        assert!((qw2 - 520.0).abs() < 0.01 && (qh2 - 44.0).abs() < 0.01);
        set_immersive_layout(old_imm);
    }

    #[test]
    fn search_filter_option_pure_mapping() {
        assert_eq!(search_filter_option_apply(0, 1, 7), (0, 7));
        assert_eq!(search_filter_option_apply(1, 0, 7), (2, 7));
        assert_eq!(search_filter_option_apply(2, 2, 7), (1, 7));
        assert_eq!(search_filter_option_apply(4, 1, 0), (1, 1));
        assert_eq!(search_filter_option_apply(6, 1, 1), (1, 180));
        assert!(search_filter_option_selected(2, 1, 180));
        assert!(search_filter_option_selected(6, 1, 180));
        assert!(!search_filter_option_selected(1, 1, 180));
    }
}
