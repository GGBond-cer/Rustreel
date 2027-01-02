use crate::accounts::{cookie_value, merge_set_cookies, StoredAccount};
use crate::live::WsClient;
use crate::live_ext::viewers::{DouyuRecv, DouyuWs};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const EXT_CHAT_QUEUE_CAP: usize = 512;
const RETRY_DELAYS: [u64; 3] = [5, 15, 30];
const POLL_WAIT: Duration = Duration::from_millis(250);
const STATS_LOG_SECS: u64 = 10;
const DOUYU_HOST: &str = "danmuproxy.douyu.com";
const DOUYU_PORT: u16 = 8506;
const DOUYU_HEARTBEAT_SECS: u64 = 45;
const BILI_AUTH_TIMEOUT_SECS: u64 = 10;

#[derive(Clone, Debug)]
pub struct ExtDanmuChat {
    pub user: String,
    pub text: String,
}

#[derive(Clone, Debug)]
pub enum BiliAccountUpdate {
    Cookies { account_uid: String, set_cookies: Vec<String> },
    Expired { account_uid: String, reason: String },
}

struct ExtDanmuInner {
    chats: VecDeque<ExtDanmuChat>,
    online: Option<u64>,
    connected: bool,
    gave_up: bool,
    chats_total: u64,
    frames: u64,
    dropped: u64,
    bili_updates: Vec<BiliAccountUpdate>,
}

pub struct ExtDanmuShared {
    inner: Mutex<ExtDanmuInner>,
}

impl ExtDanmuShared {
    fn new() -> Arc<Self> {
        Arc::new(ExtDanmuShared {
            inner: Mutex::new(ExtDanmuInner {
                chats: VecDeque::with_capacity(EXT_CHAT_QUEUE_CAP),
                online: None,
                connected: false,
                gave_up: false,
                chats_total: 0,
                frames: 0,
                dropped: 0,
                bili_updates: Vec::new(),
            }),
        })
    }

    fn push_chat(&self, user: &str, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let user = if user.trim().is_empty() { "观众" } else { user.trim() };
        let Ok(mut g) = self.inner.lock() else { return };
        if g.chats.len() >= EXT_CHAT_QUEUE_CAP {
            g.chats.pop_front();
            g.dropped = g.dropped.saturating_add(1);
        }
        g.chats.push_back(ExtDanmuChat { user: user.to_string(), text: text.to_string() });
        g.chats_total = g.chats_total.saturating_add(1);
    }

    fn set_online(&self, v: u64) {
        if v == 0 {
            return;
        }
        if let Ok(mut g) = self.inner.lock() {
            g.online = Some(v);
        }
    }

    fn set_connected(&self, on: bool) {
        if let Ok(mut g) = self.inner.lock() {
            g.connected = on;
            if on {
                g.gave_up = false;
            }
        }
    }

    fn set_gave_up(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.gave_up = true;
            g.connected = false;
        }
    }

    fn mark_frame(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.frames = g.frames.saturating_add(1);
        }
    }

    fn push_bili_update(&self, update: BiliAccountUpdate) {
        if let Ok(mut g) = self.inner.lock() {
            g.bili_updates.push(update);
        }
    }

    pub fn take_bili_updates(&self) -> Vec<BiliAccountUpdate> {
        let Ok(mut g) = self.inner.lock() else { return Vec::new() };
        g.bili_updates.drain(..).collect()
    }

    fn stats(&self) -> (u64, u64, u64, Option<u64>) {
        match self.inner.lock() {
            Ok(g) => (g.chats_total, g.frames, g.dropped, g.online),
            Err(_) => (0, 0, 0, None),
        }
    }

    pub fn take_chats(&self) -> Vec<ExtDanmuChat> {
        let Ok(mut g) = self.inner.lock() else { return Vec::new() };
        g.chats.drain(..).collect()
    }

    pub fn online(&self) -> Option<u64> {
        self.inner.lock().ok().and_then(|g| g.online)
    }

    pub fn connected(&self) -> bool {
        self.inner.lock().ok().map(|g| g.connected).unwrap_or(false)
    }

    pub fn gave_up(&self) -> bool {
        self.inner.lock().ok().map(|g| g.gave_up).unwrap_or(false)
    }
}

pub fn new_shared() -> Arc<ExtDanmuShared> {
    ExtDanmuShared::new()
}

#[derive(Clone, Debug)]
struct BiliCredentials {
    account_uid: String,
    mid: u64,
    cookie: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BiliAuthPlan {
    pub uid: u64,
    pub buvid: String,
    pub request_cookie: String,
    pub ws_cookie: String,
}

#[derive(Clone, Debug)]
enum SessionError {
    AuthExpired(String),
    Other(String),
}

impl SessionError {
    fn message(&self) -> &str {
        match self {
            SessionError::AuthExpired(s) | SessionError::Other(s) => s,
        }
    }
}

fn bili_credentials_from_account(acc: &StoredAccount) -> Option<BiliCredentials> {
    let cookie = acc.cookie.trim().to_string();
    if cookie.is_empty() {
        return None;
    }
    let uid_text = if acc.uid.trim().is_empty() {
        cookie_value(&cookie, "DedeUserID")
    } else {
        acc.uid.trim().to_string()
    };
    let mid = uid_text.trim().parse::<u64>().ok().filter(|v| *v > 0)?;
    let account_uid = if acc.uid.trim().is_empty() { mid.to_string() } else { acc.uid.trim().to_string() };
    Some(BiliCredentials { account_uid, mid, cookie })
}

fn guest_buvid_or(seed: &str) -> String {
    let s = seed.trim();
    if s.is_empty() {
        crate::live_ext::bilibili::gen_buvid()
    } else {
        s.to_string()
    }
}

fn bili_auth_plan(account: Option<&BiliCredentials>, guest_buvid: &str) -> BiliAuthPlan {
    match account {
        Some(acc) => {
            let mut buvid = cookie_value(&acc.cookie, "buvid3");
            if buvid.is_empty() {
                buvid = guest_buvid_or(guest_buvid);
            }
            let cookie = merge_set_cookies(&acc.cookie, &[format!("buvid3={}", buvid)], &[]);
            BiliAuthPlan { uid: acc.mid, buvid, request_cookie: cookie.clone(), ws_cookie: cookie }
        }
        None => {
            let buvid = guest_buvid_or(guest_buvid);
            let cookie = format!("buvid3={}", buvid);
            BiliAuthPlan { uid: 0, buvid, request_cookie: cookie.clone(), ws_cookie: cookie }
        }
    }
}

fn bili_auth_json(room_id: &str, plan: &BiliAuthPlan, token: &str) -> String {
    let rid_num: u64 = room_id.trim().parse().unwrap_or(0);
    serde_json::json!({
        "uid": plan.uid,
        "roomid": rid_num,
        "protover": 2,
        "platform": "web",
        "type": 2,
        "key": token,
        "buvid": plan.buvid
    })
    .to_string()
}

fn bili_mark_auth_expired(creds: &mut Option<BiliCredentials>, shared: &ExtDanmuShared, reason: &str) -> bool {
    let Some(acc) = creds.take() else { return false };
    shared.push_bili_update(BiliAccountUpdate::Expired {
        account_uid: acc.account_uid,
        reason: reason.chars().take(120).collect(),
    });
    true
}

pub fn start(
    platform: &str,
    room_id: String,
    buvid: String,
    bili_account: Option<StoredAccount>,
    shared: Arc<ExtDanmuShared>,
    stop: Arc<AtomicBool>,
) -> bool {
    let (name, is_bili) = match platform {
        "douyu" => ("ext-danmu-douyu", false),
        "bilibili" => ("ext-danmu-bili", true),
        _ => return false,
    };
    let bili_creds = if is_bili { bili_account.as_ref().and_then(bili_credentials_from_account) } else { None };
    let guest_buvid = if is_bili && buvid.trim().is_empty() { crate::live_ext::bilibili::gen_buvid() } else { buvid };
    let plat = platform.to_string();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || run_worker(&plat, room_id, guest_buvid, bili_creds, shared, stop))
        .is_ok()
}

fn log_stopped(platform: &str, room_id: &str, shared: &ExtDanmuShared) {
    let (chats, frames, dropped, online) = shared.stats();
    crate::logln!(
        "[live_danmu] platform={} room={} stopped chats={} frames={} online={} dropped={}",
        platform, room_id, chats, frames, online.unwrap_or(0), dropped
    );
}

fn run_worker(
    platform: &str,
    room_id: String,
    guest_buvid: String,
    mut bili_creds: Option<BiliCredentials>,
    shared: Arc<ExtDanmuShared>,
    stop: Arc<AtomicBool>,
) {
    let mut reconnects: u8 = 0;
    loop {
        if stop.load(Ordering::Relaxed) {
            shared.set_connected(false);
            log_stopped(platform, &room_id, &shared);
            return;
        }
        let res: Result<(), SessionError> = if platform == "douyu" {
            run_douyu_session(platform, &room_id, &shared, &stop)
        } else {
            let first = run_bilibili_session(platform, &room_id, &guest_buvid, bili_creds.as_mut(), &shared, &stop);
            match first {
                Err(SessionError::AuthExpired(reason)) if bili_creds.is_some() => {
                    bili_mark_auth_expired(&mut bili_creds, &shared, &reason);
                    crate::logln!(
                        "[live_danmu] platform={} room={} auth_expired fallback=guest err={}",
                        platform,
                        room_id,
                        reason.chars().take(80).collect::<String>()
                    );
                    shared.set_connected(false);
                    if stop.load(Ordering::Relaxed) {
                        log_stopped(platform, &room_id, &shared);
                        return;
                    }
                    run_bilibili_session(platform, &room_id, &guest_buvid, None, &shared, &stop)
                }
                other => other,
            }
        };
        if stop.load(Ordering::Relaxed) {
            shared.set_connected(false);
            log_stopped(platform, &room_id, &shared);
            return;
        }
        shared.set_connected(false);
        let err = match &res {
            Ok(()) => "session_end".to_string(),
            Err(e) => e.message().to_string(),
        };
        let (chats, frames, dropped, online) = shared.stats();
        crate::logln!(
            "[live_danmu] platform={} room={} disconnected err={} chats={} frames={} online={} dropped={}",
            platform,
            room_id,
            err.chars().take(120).collect::<String>(),
            chats,
            frames,
            online.unwrap_or(0),
            dropped
        );
        if reconnects >= RETRY_DELAYS.len() as u8 {
            shared.set_gave_up();
            crate::logln!(
                "[live_danmu] platform={} room={} gave_up reconnects={} chats={} frames={}",
                platform, room_id, reconnects, chats, frames
            );
            return;
        }
        let delay = RETRY_DELAYS[reconnects as usize];
        reconnects += 1;
        crate::logln!(
            "[live_danmu] platform={} room={} reconnect attempt={} delay={}s",
            platform, room_id, reconnects, delay
        );
        if !sleep_cancel(delay, &stop) {
            shared.set_connected(false);
            log_stopped(platform, &room_id, &shared);
            return;
        }
    }
}

fn sleep_cancel(secs: u64, stop: &AtomicBool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !stop.load(Ordering::Relaxed)
}

fn rand_digits(n: usize) -> String {
    use ring::rand::SecureRandom;
    let mut b = vec![0u8; n];
    let _ = ring::rand::SystemRandom::new().fill(&mut b);
    let mut out = String::with_capacity(n);
    for (i, x) in b.iter().enumerate() {
        let d = if i == 0 { 1 + (x % 9) } else { x % 10 };
        out.push((b'0' + d) as char);
    }
    out
}

pub(crate) fn douyu_packet(typ: u16, payload: &str) -> Vec<u8> {
    let p = payload.as_bytes();
    let total = (8 + p.len() + 1) as u32;
    let mut out = Vec::with_capacity(12 + p.len() + 1);
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&typ.to_le_bytes());
    out.push(0);
    out.push(0);
    out.extend_from_slice(p);
    out.push(0);
    out
}

fn douyu_unescape(v: &str) -> String {
    v.replace("@S", "/").replace("@A", "@")
}

fn douyu_stt_fields(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for part in s.split('/') {
        if part.is_empty() {
            continue;
        }
        if let Some((k, v)) = part.split_once("@=") {
            if !k.is_empty() {
                out.push((k.to_string(), douyu_unescape(v)));
            }
        }
    }
    out
}

fn douyu_stt_get<'a>(fields: &'a [(String, String)], key: &str) -> Option<&'a str> {
    fields.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn handle_douyu_stt(s: &str, shared: &ExtDanmuShared) {
    let fields = douyu_stt_fields(s);
    let Some(typ) = douyu_stt_get(&fields, "type") else { return };
    match typ {
        "chatmsg" => {
            let Some(nn) = douyu_stt_get(&fields, "nn") else { return };
            let Some(txt) = douyu_stt_get(&fields, "txt") else { return };
            shared.push_chat(nn, txt);
        }
        "oni" => {
            if let Some(vn) = douyu_stt_get(&fields, "vn").and_then(|v| v.trim().parse::<u64>().ok()) {
                shared.set_online(vn);
            }
        }
        _ => {}
    }
}

fn run_douyu_session(platform: &str, room_id: &str, shared: &Arc<ExtDanmuShared>, stop: &AtomicBool) -> Result<(), SessionError> {
    let ws = DouyuWs::connect_danmu(DOUYU_HOST, DOUYU_PORT).map_err(SessionError::Other)?;
    crate::logln!("[live_danmu] platform={} room={} transport=winhttp", platform, room_id);
    let visitor = format!("visitor{}", rand_digits(10));
    let uid = rand_digits(8);
    let login = format!(
        "type@=loginreq/roomid@={}/dfl@=/username@={}/uid@={}/ver@=20190610/aver@=218101901/ct@=0/",
        room_id, visitor, uid
    );
    let join = format!("type@=joingroup/rid@={}/gid@=-9999/", room_id);
    let login_pkt = douyu_packet(689, &login);
    let join_pkt = douyu_packet(689, &join);
    ws.send(&login_pkt).map_err(SessionError::Other)?;
    ws.send(&join_pkt).map_err(SessionError::Other)?;
    shared.set_connected(true);
    crate::logln!("[live_danmu] platform={} room={} connected", platform, room_id);
    let mut last_hb = Instant::now();
    let mut last_stats = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        match ws.recv() {
            DouyuRecv::Data(payload) => {
                shared.mark_frame();
                for rec in payload.split(|&b| b == 0) {
                    if rec.is_empty() {
                        continue;
                    }
                    let s = String::from_utf8_lossy(rec);
                    handle_douyu_stt(&s, shared);
                }
            }
            DouyuRecv::Timeout => {}
            DouyuRecv::Closed => {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                return Err(SessionError::Other("斗鱼WebSocket连接关闭".into()));
            }
            DouyuRecv::Err(rc) => {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                return Err(SessionError::Other(format!("斗鱼WebSocket读取失败 rc={}", rc)));
            }
        }
        let now = Instant::now();
        if now.duration_since(last_hb) >= Duration::from_secs(DOUYU_HEARTBEAT_SECS) {
            ws.send(&douyu_packet(689, "type@=mrkl/")).map_err(SessionError::Other)?;
            last_hb = now;
        }
        if now.duration_since(last_stats) >= Duration::from_secs(STATS_LOG_SECS) {
            let (chats, frames, dropped, online) = shared.stats();
            crate::logln!(
                "[live_danmu] platform={} room={} stats chats={} frames={} online={} dropped={}",
                platform, room_id, chats, frames, online.unwrap_or(0), dropped
            );
            last_stats = now;
        }
    }
}

const WBI_INDEX: [usize; 32] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29, 28, 14, 39, 12, 38,
    41, 13,
];

#[derive(Clone, Debug)]
pub(crate) enum BiliConfError {
    Unauthorized(String),
    Other(String),
}

#[derive(Clone, Debug)]
pub(crate) struct BiliDanmuConf {
    pub token: String,
    pub hosts: Vec<(String, u16)>,
    pub set_cookies: Vec<String>,
}

fn wbi_mixin_key(img_key: &str, sub_key: &str) -> String {
    let raw = format!("{}{}", img_key, sub_key);
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(32);
    for i in WBI_INDEX {
        if let Some(&b) = bytes.get(i) {
            out.push(b as char);
        }
    }
    out
}

fn wbi_signed_query(room_id: &str, img_key: &str, sub_key: &str, wts: u64) -> String {
    let mut params: Vec<(&str, String)> = vec![("id", room_id.to_string()), ("type", "0".to_string()), ("wts", wts.to_string())];
    params.sort_by(|a, b| a.0.cmp(&b.0));
    let query = params
        .iter()
        .map(|(k, v)| {
            let filtered: String = v.chars().filter(|c| !matches!(c, '!' | '\'' | '(' | ')' | '*')).collect();
            format!("{}={}", k, crate::live_ext::bilibili::url_encode(&filtered))
        })
        .collect::<Vec<_>>()
        .join("&");
    let mixin = wbi_mixin_key(img_key, sub_key);
    let w_rid = crate::websign::md5_hex(format!("{}{}", query, mixin).as_bytes());
    format!("{}&w_rid={}", query, w_rid)
}

fn url_stem(url: &str) -> String {
    url.rsplit('/').next().unwrap_or("").split('.').next().unwrap_or("").to_string()
}

fn http_json(agent: &ureq::Agent, url: &str, referer: &str, cookie: &str) -> Result<(serde_json::Value, Vec<String>), String> {
    let mut req = agent.get(url).set("User-Agent", crate::live_ext::bilibili::WEB_UA).set("Referer", referer);
    if !cookie.is_empty() {
        req = req.set("Cookie", cookie);
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(code, _)) => return Err(format!("HTTP {}", code)),
        Err(_) => return Err("网络异常".into()),
    };
    let set_cookies: Vec<String> = resp.all("set-cookie").into_iter().map(|s| s.to_string()).collect();
    let body = resp.into_string().map_err(|_| "响应读取失败".to_string())?;
    let v = serde_json::from_str(&body).map_err(|_| "JSON解析失败".to_string())?;
    Ok((v, set_cookies))
}

fn bili_conf_unauthenticated(code: i64, msg: &str) -> bool {
    if code == -101 {
        return true;
    }
    let lower = msg.to_ascii_lowercase();
    msg.contains("未登录") || lower.contains("not login") || lower.contains("not logged") || lower.contains("unauthorized")
}

pub(crate) fn parse_bili_danmu_conf(v: &serde_json::Value, set_cookies: Vec<String>) -> Result<BiliDanmuConf, BiliConfError> {
    let code = v.get("code").and_then(|x| x.as_i64()).unwrap_or(-1);
    if code != 0 {
        let msg = v.get("message").and_then(|x| x.as_str()).unwrap_or("");
        let text = format!("getDanmuInfo code={} msg={}", code, msg);
        return Err(if bili_conf_unauthenticated(code, msg) { BiliConfError::Unauthorized(text) } else { BiliConfError::Other(text) });
    }
    let token = v.pointer("/data/token").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let mut hosts = Vec::new();
    if let Some(arr) = v.pointer("/data/host_list").and_then(|x| x.as_array()) {
        for it in arr {
            let host = it.get("host").and_then(|x| x.as_str()).unwrap_or("");
            let port = it.get("wss_port").and_then(|x| x.as_u64()).unwrap_or(443) as u16;
            if !host.is_empty() {
                hosts.push((host.to_string(), port));
            }
        }
    }
    if token.is_empty() || hosts.is_empty() {
        return Err(BiliConfError::Other("getDanmuInfo缺少token或host".into()));
    }
    Ok(BiliDanmuConf { token, hosts, set_cookies })
}

pub(crate) fn bili_danmu_conf(room_id: &str, request_cookie: &str) -> Result<BiliDanmuConf, BiliConfError> {
    let agent = crate::live_ext::bilibili::http_agent();
    let (nav, _) = http_json(&agent, "https://api.bilibili.com/x/web-interface/nav", "https://live.bilibili.com/", "").map_err(BiliConfError::Other)?;
    let img_key = url_stem(nav.pointer("/data/wbi_img/img_url").and_then(|x| x.as_str()).unwrap_or(""));
    let sub_key = url_stem(nav.pointer("/data/wbi_img/sub_url").and_then(|x| x.as_str()).unwrap_or(""));
    if img_key.len() < 32 || sub_key.len() < 32 {
        return Err(BiliConfError::Other("WBI密钥缺失".into()));
    }
    let wts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let query = wbi_signed_query(room_id, &img_key, &sub_key, wts);
    let url = format!("https://api.live.bilibili.com/xlive/web-room/v1/index/getDanmuInfo?{}", query);
    let (v, set_cookies) = http_json(&agent, &url, &format!("https://live.bilibili.com/{}", room_id), request_cookie).map_err(BiliConfError::Other)?;
    parse_bili_danmu_conf(&v, set_cookies)
}

fn bili_packet(op: u32, body: &[u8]) -> Vec<u8> {
    let total = (16 + body.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&16u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&op.to_be_bytes());
    out.extend_from_slice(&1u32.to_be_bytes());
    out.extend_from_slice(body);
    out
}

fn json_u64(v: &serde_json::Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
}

fn handle_bili_message(m: &str, shared: &ExtDanmuShared) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(m) else { return };
    let cmd = v.get("cmd").and_then(|x| x.as_str()).unwrap_or("");
    let base = cmd.split(':').next().unwrap_or(cmd);
    match base {
        "DANMU_MSG" => {
            let Some(info) = v.get("info").and_then(|x| x.as_array()) else { return };
            let Some(txt) = info.get(1).and_then(|x| x.as_str()) else { return };
            let Some(u) = info.get(2).and_then(|x| x.as_array()) else { return };
            let uname = u.get(1).and_then(|x| x.as_str()).unwrap_or("");
            shared.push_chat(uname, txt);
        }
        "ONLINE_RANK_COUNT" => {
            let Some(d) = v.get("data") else { return };
            let cnt = d
                .get("online_count")
                .and_then(json_u64)
                .or_else(|| d.get("count").and_then(json_u64));
            if let Some(c) = cnt {
                shared.set_online(c);
            }
        }
        _ => {}
    }
}

fn bili_auth_reply_codes(bytes: &[u8]) -> Vec<i64> {
    let mut codes = Vec::new();
    let mut off = 0usize;
    while off + 16 <= bytes.len() {
        let total = u32::from_be_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]) as usize;
        let hl = u16::from_be_bytes([bytes[off + 4], bytes[off + 5]]) as usize;
        let op = u32::from_be_bytes([bytes[off + 8], bytes[off + 9], bytes[off + 10], bytes[off + 11]]);
        if total < 16 || hl < 16 || hl > total || off + total > bytes.len() {
            break;
        }
        if op == 8 {
            let body = &bytes[off + hl..off + total];
            let code = serde_json::from_slice::<serde_json::Value>(body)
                .ok()
                .and_then(|v| v.get("code").and_then(|c| c.as_i64()))
                .unwrap_or(0);
            codes.push(code);
        }
        off += total;
    }
    codes
}

fn bili_ws_auth_rejected(err: &str) -> bool {
    err.contains(" 401") || err.contains(" 403") || err.contains("Unauthorized") || err.contains("Forbidden")
}

fn run_bilibili_session(
    platform: &str,
    room_id: &str,
    guest_buvid: &str,
    mut account: Option<&mut BiliCredentials>,
    shared: &Arc<ExtDanmuShared>,
    stop: &AtomicBool,
) -> Result<(), SessionError> {
    let logged_in = account.is_some();
    let mut plan = bili_auth_plan(account.as_deref(), guest_buvid);
    let conf = bili_danmu_conf(room_id, &plan.request_cookie).map_err(|e| match e {
        BiliConfError::Unauthorized(m) => SessionError::AuthExpired(m),
        BiliConfError::Other(m) => SessionError::Other(m),
    })?;
    if let Some(acc) = account.as_deref_mut() {
        if !conf.set_cookies.is_empty() {
            acc.cookie = merge_set_cookies(&acc.cookie, &conf.set_cookies, &[]);
            shared.push_bili_update(BiliAccountUpdate::Cookies {
                account_uid: acc.account_uid.clone(),
                set_cookies: conf.set_cookies.clone(),
            });
            let updated_buvid = cookie_value(&acc.cookie, "buvid3");
            if !updated_buvid.is_empty() {
                plan.buvid = updated_buvid;
            }
            plan.ws_cookie = merge_set_cookies(&acc.cookie, &[format!("buvid3={}", plan.buvid)], &[]);
        }
    }
    let (host, port) = conf.hosts[0].clone();
    let headers = vec![
        ("User-Agent", crate::live_ext::bilibili::WEB_UA.to_string()),
        ("Origin", "https://live.bilibili.com".to_string()),
        ("Referer", format!("https://live.bilibili.com/{}", room_id)),
        ("Cookie", plan.ws_cookie.clone()),
    ];
    let mut ws = WsClient::connect(&host, port, "/sub", &headers, Duration::from_secs(8), Duration::from_secs(8)).map_err(|e| {
        if logged_in && bili_ws_auth_rejected(&e) {
            SessionError::AuthExpired(e)
        } else {
            SessionError::Other(e)
        }
    })?;
    let auth = bili_auth_json(room_id, &plan, &conf.token);
    ws.send(&bili_packet(7, auth.as_bytes()), 2).map_err(SessionError::Other)?;
    let mut auth_pending = logged_in;
    if !logged_in {
        shared.set_connected(true);
        crate::logln!("[live_danmu] platform={} room={} connected auth=guest", platform, room_id);
    }
    let auth_started = Instant::now();
    let mut last_hb = Instant::now();
    let mut last_stats = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) {
            ws.close();
            return Ok(());
        }
        let msgs = match ws.poll(POLL_WAIT) {
            Ok(v) => v,
            Err(e) => {
                if stop.load(Ordering::Relaxed) {
                    ws.close();
                    return Ok(());
                }
                return Err(SessionError::Other(e));
            }
        };
        for (op, payload) in msgs {
            if op != 1 && op != 2 {
                continue;
            }
            shared.mark_frame();
            let mut auth_rejected: Option<String> = None;
            for code in bili_auth_reply_codes(&payload) {
                if auth_pending {
                    if code == 0 {
                        auth_pending = false;
                        shared.set_connected(true);
                        crate::logln!("[live_danmu] platform={} room={} connected auth=account", platform, room_id);
                    } else {
                        auth_rejected = Some(format!("auth code={}", code));
                    }
                } else if code != 0 {
                    auth_rejected = Some(format!("auth code={}", code));
                }
            }
            if let Some(reason) = auth_rejected {
                ws.close();
                return if logged_in {
                    Err(SessionError::AuthExpired(reason))
                } else {
                    Err(SessionError::Other(format!("B站认证被拒 {}", reason)))
                };
            }
            let mut out = Vec::new();
            crate::live_ext::viewers::parse_bili_packets(&payload, &mut out, 0);
            for m in out {
                handle_bili_message(&m, shared);
            }
        }
        let now = Instant::now();
        if auth_pending && now.duration_since(auth_started) >= Duration::from_secs(BILI_AUTH_TIMEOUT_SECS) {
            ws.close();
            return Err(SessionError::Other("B站认证响应超时".into()));
        }
        if now.duration_since(last_hb) >= Duration::from_secs(30) {
            ws.send(&bili_packet(2, b"{}"), 2).map_err(SessionError::Other)?;
            last_hb = now;
        }
        if now.duration_since(last_stats) >= Duration::from_secs(STATS_LOG_SECS) {
            let (chats, frames, dropped, online) = shared.stats();
            crate::logln!(
                "[live_danmu] platform={} room={} stats chats={} frames={} online={} dropped={}",
                platform, room_id, chats, frames, online.unwrap_or(0), dropped
            );
            last_stats = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bili_test_creds(cookie: &str) -> BiliCredentials {
        BiliCredentials { account_uid: "123456".into(), mid: 123456, cookie: cookie.to_string() }
    }

    #[test]
    fn douyu_packet_header_matches_protocol() {
        let pkt = douyu_packet(689, "type@=mrkl/");
        assert_eq!(pkt.len(), 12 + "type@=mrkl/".len() + 1);
        let total = 8 + "type@=mrkl/".len() + 1;
        assert_eq!(u32::from_le_bytes([pkt[0], pkt[1], pkt[2], pkt[3]]) as usize, total);
        assert_eq!(u32::from_le_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]) as usize, total);
        assert_eq!(u16::from_le_bytes([pkt[8], pkt[9]]), 689);
        assert_eq!(pkt[10], 0);
        assert_eq!(pkt[11], 0);
        assert_eq!(*pkt.last().unwrap(), 0);
        assert_eq!(pkt.len() - 4, total);
    }

    #[test]
    fn douyu_stt_chatmsg_and_oni() {
        let shared = new_shared();
        handle_douyu_stt("type@=chatmsg/nn@=观众甲/txt@=你好@S世界@A!/", &shared);
        let chats = shared.take_chats();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].user, "观众甲");
        assert_eq!(chats[0].text, "你好/世界@!");
        handle_douyu_stt("type@=oni/vn@=7288/", &shared);
        assert_eq!(shared.online(), Some(7288));
        handle_douyu_stt("type@=uenter/nn@=路人/", &shared);
        assert!(shared.take_chats().is_empty());
    }

    #[test]
    fn douyu_queue_drops_oldest_at_cap() {
        let shared = new_shared();
        for i in 0..(EXT_CHAT_QUEUE_CAP + 10) {
            shared.push_chat("u", &format!("m{}", i));
        }
        let chats = shared.take_chats();
        assert_eq!(chats.len(), EXT_CHAT_QUEUE_CAP);
        assert_eq!(chats[0].text, "m10");
        assert_eq!(chats[EXT_CHAT_QUEUE_CAP - 1].text, format!("m{}", EXT_CHAT_QUEUE_CAP + 9));
        let (total, _, dropped, _) = shared.stats();
        assert_eq!(total, (EXT_CHAT_QUEUE_CAP + 10) as u64);
        assert_eq!(dropped, 10);
    }

    #[test]
    fn wbi_mixin_key_matches_reference() {
        let mixin = wbi_mixin_key("7cd084941338484aae1ad9425b84077c", "4932caff0ff746eab6f01bf08b70ac45");
        assert_eq!(mixin, "ea1db124af3c7062474693fa704f4ff8");
    }

    #[test]
    fn bili_message_chat_and_online() {
        let shared = new_shared();
        handle_bili_message(
            r#"{"cmd":"DANMU_MSG:4:0:2:2:2:0","info":[[1,2,3], "你好", [123, "观众乙"]]}"#,
            &shared,
        );
        let chats = shared.take_chats();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].user, "观众乙");
        assert_eq!(chats[0].text, "你好");
        handle_bili_message(r#"{"cmd":"ONLINE_RANK_COUNT","data":{"count":"11518"}}"#, &shared);
        assert_eq!(shared.online(), Some(11518));
        handle_bili_message(r#"{"cmd":"ONLINE_RANK_COUNT","data":{"online_count":2345,"count":9999}}"#, &shared);
        assert_eq!(shared.online(), Some(2345));
        handle_bili_message(r#"{"cmd":"ONLINE_RANK_COUNT","data":{"count":2319}}"#, &shared);
        assert_eq!(shared.online(), Some(2319));
        handle_bili_message(r#"{"cmd":"SEND_GIFT","data":{}}"#, &shared);
        assert!(shared.take_chats().is_empty());
    }

    #[test]
    fn bili_credentials_from_stored_account_uses_mid_fallback() {
        let acc = StoredAccount {
            uid: "123456".into(),
            cookie: "SESSDATA=s; bili_jct=j; DedeUserID=123456".into(),
            ..Default::default()
        };
        let creds = bili_credentials_from_account(&acc).expect("creds");
        assert_eq!(creds.mid, 123456);
        assert_eq!(creds.account_uid, "123456");
        let acc2 = StoredAccount {
            uid: String::new(),
            cookie: "SESSDATA=s; bili_jct=j; DedeUserID=777".into(),
            ..Default::default()
        };
        let creds2 = bili_credentials_from_account(&acc2).expect("creds2");
        assert_eq!(creds2.mid, 777);
        assert_eq!(creds2.account_uid, "777");
        assert!(bili_credentials_from_account(&StoredAccount::default()).is_none());
    }

    #[test]
    fn bili_auth_plan_login_uses_cookie_cookies_mid_and_buvid() {
        let creds = bili_test_creds("SESSDATA=sess; bili_jct=jct; DedeUserID=123456; buvid3=acc-buvid");
        let plan = bili_auth_plan(Some(&creds), "guest-seed");
        assert_eq!(plan.uid, 123456);
        assert_eq!(plan.buvid, "acc-buvid");
        assert_eq!(cookie_value(&plan.request_cookie, "SESSDATA"), "sess");
        assert_eq!(cookie_value(&plan.request_cookie, "bili_jct"), "jct");
        assert_eq!(cookie_value(&plan.request_cookie, "DedeUserID"), "123456");
        assert_eq!(cookie_value(&plan.request_cookie, "buvid3"), "acc-buvid");
        assert_eq!(plan.ws_cookie, plan.request_cookie);
        assert!(!plan.request_cookie.contains("guest-seed"));
        let auth: serde_json::Value = serde_json::from_str(&bili_auth_json("10006", &plan, "tok")).unwrap();
        assert_eq!(auth["uid"], 123456);
        assert_eq!(auth["roomid"], 10006);
        assert_eq!(auth["protover"], 2);
        assert_eq!(auth["platform"], "web");
        assert_eq!(auth["type"], 2);
        assert_eq!(auth["key"], "tok");
        assert_eq!(auth["buvid"], "acc-buvid");
    }

    #[test]
    fn bili_auth_plan_login_generates_buvid_when_account_lacks_one() {
        let creds = bili_test_creds("SESSDATA=sess; bili_jct=jct; DedeUserID=123456");
        let plan = bili_auth_plan(Some(&creds), "fallback-buvid");
        assert_eq!(plan.uid, 123456);
        assert_eq!(plan.buvid, "fallback-buvid");
        assert_eq!(cookie_value(&plan.request_cookie, "buvid3"), "fallback-buvid");
        assert_eq!(cookie_value(&plan.request_cookie, "SESSDATA"), "sess");
        assert_eq!(cookie_value(&plan.request_cookie, "bili_jct"), "jct");
        assert_eq!(cookie_value(&plan.request_cookie, "DedeUserID"), "123456");
    }

    #[test]
    fn bili_auth_plan_guest_is_uid_zero_and_buvid_only() {
        let plan = bili_auth_plan(None, "guest-buvid");
        assert_eq!(plan.uid, 0);
        assert_eq!(plan.buvid, "guest-buvid");
        assert_eq!(plan.request_cookie, "buvid3=guest-buvid");
        assert_eq!(plan.ws_cookie, "buvid3=guest-buvid");
        let auth: serde_json::Value = serde_json::from_str(&bili_auth_json("10006", &plan, "tok")).unwrap();
        assert_eq!(auth["uid"], 0);
        assert_eq!(auth["buvid"], "guest-buvid");
        assert_eq!(auth["protover"], 2);
        assert_eq!(auth["platform"], "web");
        assert_eq!(auth["type"], 2);
    }

    #[test]
    fn bili_conf_parse_classifies_unauthorized_and_collects_set_cookie() {
        let v = serde_json::json!({
            "code": 0,
            "data": {
                "token": "tok",
                "host_list": [
                    {"host": "a.chat.bilibili.com", "wss_port": 2245},
                    {"host": "b.chat.bilibili.com", "wss_port": 443}
                ]
            }
        });
        let conf = parse_bili_danmu_conf(&v, vec!["SESSDATA=new; Path=/; HttpOnly".into(), "buvid3=newb; Path=/".into()]).expect("conf");
        assert_eq!(conf.token, "tok");
        assert_eq!(conf.hosts, vec![("a.chat.bilibili.com".to_string(), 2245), ("b.chat.bilibili.com".to_string(), 443)]);
        assert_eq!(conf.set_cookies.len(), 2);
        let err = parse_bili_danmu_conf(&serde_json::json!({"code": -101, "message": "账号未登录"}), vec![]).unwrap_err();
        assert!(matches!(err, BiliConfError::Unauthorized(_)));
        let err2 = parse_bili_danmu_conf(&serde_json::json!({"code": -400, "message": "请求错误"}), vec![]).unwrap_err();
        assert!(matches!(err2, BiliConfError::Other(_)));
        let err3 = parse_bili_danmu_conf(&serde_json::json!({"code": 0, "data": {}}), vec![]).unwrap_err();
        assert!(matches!(err3, BiliConfError::Other(_)));
    }

    #[test]
    fn bili_auth_reply_codes_detect_rejection_and_accept_zero() {
        assert_eq!(bili_auth_reply_codes(&bili_packet(8, br#"{"code":-101}"#)), vec![-101]);
        assert_eq!(bili_auth_reply_codes(&bili_packet(8, br#"{"code":0}"#)), vec![0]);
        let mut mixed = bili_packet(8, br#"{"code":101}"#);
        mixed.extend_from_slice(&bili_packet(5, b"x"));
        assert_eq!(bili_auth_reply_codes(&mixed), vec![101]);
    }

    #[test]
    fn bili_auth_expired_marks_once_and_clears_account() {
        let shared = new_shared();
        let mut creds = Some(bili_test_creds("SESSDATA=s; bili_jct=j; DedeUserID=123456"));
        assert!(bili_mark_auth_expired(&mut creds, &shared, "getDanmuInfo code=-101"));
        assert!(creds.is_none());
        assert!(!bili_mark_auth_expired(&mut creds, &shared, "again"));
        let updates = shared.take_bili_updates();
        assert_eq!(updates.len(), 1);
        match &updates[0] {
            BiliAccountUpdate::Expired { account_uid, reason } => {
                assert_eq!(account_uid, "123456");
                assert!(reason.contains("-101"));
            }
            _ => panic!("expected expired update"),
        }
    }

    #[test]
    fn bili_set_cookie_merge_updates_rotated_fields_and_keeps_others() {
        let current = "SESSDATA=old; bili_jct=jct; DedeUserID=123456; buvid3=old-buvid";
        let merged = merge_set_cookies(current, &["SESSDATA=new; Path=/; HttpOnly".into(), "buvid3=new-buvid; Path=/".into()], &[]);
        assert_eq!(cookie_value(&merged, "SESSDATA"), "new");
        assert_eq!(cookie_value(&merged, "bili_jct"), "jct");
        assert_eq!(cookie_value(&merged, "DedeUserID"), "123456");
        assert_eq!(cookie_value(&merged, "buvid3"), "new-buvid");
        let shared = new_shared();
        shared.push_bili_update(BiliAccountUpdate::Cookies { account_uid: "123456".into(), set_cookies: vec!["SESSDATA=new".into()] });
        let updates = shared.take_bili_updates();
        assert_eq!(updates.len(), 1);
        assert!(matches!(&updates[0], BiliAccountUpdate::Cookies { account_uid, set_cookies } if account_uid == "123456" && set_cookies == &vec!["SESSDATA=new".to_string()]));
    }

}
