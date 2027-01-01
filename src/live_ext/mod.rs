pub mod bilibili;
pub mod danmu;
pub mod douyu;
pub mod viewers;

pub use bilibili::{BiliPlayInfo, LiveExtRoom};
pub use douyu::DouyuPlayInfo;

pub const PLATFORM_BILIBILI: &str = "bilibili";
pub const PLATFORM_DOUYU: &str = "douyu";

pub fn platform_label(platform: &str) -> &'static str {
    match platform {
        PLATFORM_BILIBILI => "B站",
        PLATFORM_DOUYU => "斗鱼",
        _ => "抖音",
    }
}

#[derive(Clone, Debug)]
pub enum ExtPlayInfo {
    Bili(BiliPlayInfo),
    Douyu(DouyuPlayInfo),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExtFollowError {
    pub message: String,
    pub auth_expired: bool,
}

impl ExtFollowError {
    pub fn new(message: impl Into<String>, auth_expired: bool) -> Self {
        Self { message: message.into(), auth_expired }
    }
}

#[derive(Clone, Debug)]
pub struct ExtResolved {
    pub room: LiveExtRoom,
    pub play: ExtPlayInfo,
}

#[derive(Clone, Debug)]
pub struct ExtFollowPage {
    pub rooms: Vec<LiveExtRoom>,
    pub set_cookies: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ExtRoomPage {
    pub items: Vec<LiveExtRoom>,
    pub has_more: bool,
    pub raw_count: usize,
}

pub fn fetch_ext_resolved(
    agent: &ureq::Agent,
    buvid: &str,
    account_cookie: Option<&str>,
    platform: &str,
    room_id: &str,
    requested: u32,
    prefer_hevc: bool,
) -> Result<ExtResolved, String> {
    if platform == PLATFORM_BILIBILI {
        let room = bilibili::fetch_room_detail(agent, buvid, room_id)?;
        let play = bilibili::fetch_play_info(agent, buvid, account_cookie, room_id, requested, prefer_hevc)?;
        Ok(ExtResolved { room, play: ExtPlayInfo::Bili(play) })
    } else if platform == PLATFORM_DOUYU {
        let room = douyu::fetch_room_detail(agent, room_id)?;
        let play = douyu::fetch_play_info(agent, account_cookie, room_id, requested)?;
        Ok(ExtResolved { room, play: ExtPlayInfo::Douyu(play) })
    } else {
        Err("该平台暂未接入".into())
    }
}

pub fn fetch_following_live(
    agent: &ureq::Agent,
    buvid: &str,
    platform: usize,
    account_cookie: &str,
    limit: usize,
) -> Result<ExtFollowPage, ExtFollowError> {
    match platform {
        1 => bilibili::fetch_following_live(agent, buvid, account_cookie, limit),
        2 => douyu::fetch_following_live(agent, account_cookie, limit),
        _ => Err(ExtFollowError::new("该平台暂不支持关注列表", false)),
    }
}