use serde_json::Value;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::bilibili::LiveExtRoom;
use super::ExtFollowError;
use super::ExtFollowPage;

pub const PLATFORM: &str = "douyu";
pub const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub const LIVE_REFERER: &str = "https://www.douyu.com/";

#[derive(Clone, Debug, PartialEq)]
pub struct DouyuTier {
    pub rate: u32,
    pub name: String,
    pub need_login: bool,
}

#[derive(Clone, Debug)]
pub struct DouyuPlayInfo {
    pub urls: Vec<String>,
    pub current_rate: u32,
    pub requested_rate: u32,
    pub quality_name: String,
    pub fallback: bool,
    pub available: Vec<DouyuTier>,
    pub logged_in: bool,
    pub cdn: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DouyuPlaybackIdentity {
    pub did: String,
    pub source: &'static str,
    pub cookie: Option<String>,
    pub cookie_names: Vec<String>,
}

pub(crate) fn md5_hex(input: &str) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    let mut msg = input.as_bytes().to_vec();
    let bit_len = (msg.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;
    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            let j = i * 4;
            m[i] = u32::from_le_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        let mut a = a0;
        let mut b = b0;
        let mut c = c0;
        let mut d = d0;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = String::with_capacity(32);
    for w in [a0, b0, c0, d0] {
        for byte in w.to_le_bytes() {
            out.push_str(&format!("{:02x}", byte));
        }
    }
    out
}

pub fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        let c = *b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            out.push(c);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn clean_text(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&nbsp;", " ")
        .trim()
        .to_string()
}

fn jstr(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.as_i64().map(|x| x.to_string()).or_else(|| n.as_u64().map(|x| x.to_string())).unwrap_or_default(),
        Some(Value::Bool(b)) => if *b { "1".into() } else { "0".into() },
        _ => String::new(),
    }
}

fn jnum(v: &Value, key: &str) -> i64 {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_u64().map(|x| x as i64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

pub fn normalize_image_url(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    let https = if let Some(rest) = s.strip_prefix("//") {
        format!("https://{}", rest)
    } else if let Some(rest) = s.strip_prefix("http://") {
        format!("https://{}", rest)
    } else if s.starts_with("https://") {
        s.to_string()
    } else {
        return String::new();
    };
    let rest = &https[8..];
    let (auth, tail) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if auth.is_empty() || auth.contains('@') || auth.contains(':') {
        return String::new();
    }
    let host = auth.to_ascii_lowercase();
    if host != "apic.douyucdn.cn" && host != "rpic.douyucdn.cn" {
        return String::new();
    }
    if tail.contains('\r') || tail.contains('\n') || tail.contains(char::is_whitespace) {
        return String::new();
    }
    let tail = match tail.find('#') {
        Some(i) => &tail[..i],
        None => tail,
    };
    if tail.is_empty() {
        format!("https://{}/", host)
    } else {
        format!("https://{}{}", host, tail)
    }
}

pub fn parse_douyu_input(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err("请输入房间号或直播间链接".into());
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        if t.len() <= 12 {
            return Ok(t.to_string());
        }
        return Err("斗鱼房间号格式不正确".into());
    }
    let low = t.to_ascii_lowercase();
    if !low.starts_with("http://") && !low.starts_with("https://") {
        return Err("请输入斗鱼房间号或直播间链接".into());
    }
    let scheme_len = if low.starts_with("https://") { 8 } else { 7 };
    let rest = &low[scheme_len..];
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = auth.split(':').next().unwrap_or("");
    if host != "douyu.com" && host != "www.douyu.com" && host != "m.douyu.com" {
        return Err("仅支持斗鱼直播间链接".into());
    }
    let path = rest.find('/').map(|i| &rest[i + 1..]).unwrap_or("");
    let path = path.split(['?', '#']).next().unwrap_or("");
    let mut segs = path.split('/').filter(|s| !s.is_empty());
    let first = segs.next().unwrap_or("");
    let rid = if first == "room" {
        segs.next().unwrap_or("")
    } else {
        first
    };
    if !rid.is_empty() && rid.chars().all(|c| c.is_ascii_digit()) && rid.len() <= 12 {
        return Ok(rid.to_string());
    }
    Err("斗鱼直播间链接未包含房间号".into())
}

fn http_get_json_with_cookies(
    agent: &ureq::Agent,
    url: &str,
    referer: &str,
    origin: Option<&str>,
    cookie: Option<&str>,
) -> Result<(Value, Vec<String>, Option<String>), String> {
    let mut req = agent
        .get(url)
        .set("User-Agent", WEB_UA)
        .set("Referer", referer)
        .set("Accept", "application/json, text/plain, */*");
    if let Some(o) = origin.filter(|s| !s.is_empty()) {
        req = req.set("Origin", o);
    }
    if let Some(c) = cookie.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.set("Cookie", c);
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(code, _)) => return Err(format!("斗鱼接口请求失败（HTTP {}）", code)),
        Err(_) => return Err("斗鱼接口请求失败（网络异常）".into()),
    };
    let set_cookies: Vec<String> = resp.all("set-cookie").into_iter().map(|s| s.to_string()).collect();
    let date_header = resp.header("date").map(str::to_string);
    let body = resp.into_string().map_err(|_| "斗鱼接口返回内容解析失败".to_string())?;
    let value = serde_json::from_str(&body).map_err(|_| "斗鱼接口返回内容解析失败".to_string())?;
    Ok((value, set_cookies, date_header))
}

fn http_get_json(
    agent: &ureq::Agent,
    url: &str,
    referer: &str,
    origin: Option<&str>,
    cookie: Option<&str>,
) -> Result<Value, String> {
    http_get_json_with_cookies(agent, url, referer, origin, cookie).map(|(v, _, _)| v)
}

fn get_json(agent: &ureq::Agent, url: &str, referer: &str) -> Result<Value, String> {
    http_get_json(agent, url, referer, None, None)
}

fn hot_room_from_item(it: &Value) -> Option<LiveExtRoom> {
    let room_id = jstr(it, "rid");
    if room_id.is_empty() || room_id == "0" || !room_id.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let av = jstr(it, "av");
    let avatar = if av.starts_with("http://") || av.starts_with("https://") || av.starts_with("//") {
        normalize_image_url(&av)
    } else if !av.is_empty() {
        normalize_image_url(&format!("https://apic.douyucdn.cn/upload/{}_big.jpg", av.trim_start_matches('/')))
    } else {
        String::new()
    };
    let cover = normalize_image_url(&jstr(it, "rs16"));
    let title = clean_text(&jstr(it, "rn"));
    let nickname = clean_text(&jstr(it, "nn"));
    let category = clean_text(&jstr(it, "c2name"));
    let hot = jnum(it, "ol").max(0) as u64;
    Some(LiveExtRoom {
        platform: PLATFORM.to_string(),
        room_id,
        short_id: String::new(),
        uid: jstr(it, "uid"),
        nickname,
        title,
        avatar,
        cover,
        online: 0,
        hot,
        category,
        is_live: true,
        tiers: Vec::new(),
    })
}

pub const HOT_PAGE_SIZE: usize = 120;
pub const SEARCH_PAGE_SIZE: usize = 20;

pub fn parse_compact_count(raw: &str) -> u64 {
    let s = raw.trim().replace(',', "");
    if s.is_empty() {
        return 0;
    }
    let (num, mul) = if let Some(x) = s.strip_suffix('万') {
        (x, 10_000.0)
    } else if let Some(x) = s.strip_suffix('亿') {
        (x, 100_000_000.0)
    } else {
        (s.as_str(), 1.0)
    };
    if let Ok(v) = num.trim().parse::<f64>() {
        if v.is_finite() && v > 0.0 {
            return (v * mul).round() as u64;
        }
    }
    if let Ok(v) = num.trim().parse::<u64>() {
        return v;
    }
    0
}

pub fn parse_search_json(v: &Value) -> Vec<LiveExtRoom> {
    let mut out: Vec<LiveExtRoom> = Vec::new();
    let arr = v.pointer("/data/relateShow").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    for it in arr.iter() {
        let room_id = jstr(it, "rid");
        if room_id.is_empty() || room_id == "0" || !room_id.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let live = match it.get("isLive") {
            Some(Value::Number(n)) => n.as_i64().unwrap_or(1) != 0,
            Some(Value::String(s)) => s.trim() != "0" && !s.trim().is_empty(),
            Some(Value::Bool(b)) => *b,
            _ => true,
        };
        if !live {
            continue;
        }
        let mut nickname = clean_text(&jstr(it, "nickName"));
        if nickname.is_empty() {
            nickname = format!("斗鱼主播{}", room_id);
        }
        let mut title = clean_text(&jstr(it, "roomName"));
        if title.is_empty() {
            title = "正在直播".to_string();
        }
        let av = jstr(it, "avatar");
        let avatar = if av.starts_with("http://") || av.starts_with("https://") || av.starts_with("//") {
            normalize_image_url(&av)
        } else if !av.is_empty() {
            normalize_image_url(&format!("https://apic.douyucdn.cn/upload/{}_big.jpg", av.trim_start_matches('/')))
        } else {
            String::new()
        };
        let cover = normalize_image_url(&jstr(it, "roomSrc"));
        let category = clean_text(&jstr(it, "cateName"));
        let hot = parse_compact_count(&jstr(it, "hot"));
        if out.iter().any(|x| x.room_id == room_id) {
            continue;
        }
        out.push(LiveExtRoom {
            platform: PLATFORM.to_string(),
            room_id,
            short_id: String::new(),
            uid: String::new(),
            nickname,
            title,
            avatar,
            cover,
            online: 0,
            hot,
            category,
            is_live: true,
            tiers: Vec::new(),
        });
    }
    out
}

pub fn fetch_search(agent: &ureq::Agent, kw: &str, page: u32) -> Result<Vec<LiveExtRoom>, String> {
    let kw = kw.trim();
    if kw.is_empty() {
        return Err("请输入主播名、房间号或直播间链接".into());
    }
    let page = page.max(1);
    let url = format!(
        "https://www.douyu.com/japi/search/api/searchShow?kw={}&page={}&pageSize={}",
        url_encode(kw),
        page,
        SEARCH_PAGE_SIZE
    );
    let v = get_json(agent, &url, "https://www.douyu.com/search/")?;
    Ok(parse_search_json(&v))
}

pub fn fetch_hot_page(agent: &ureq::Agent, page: u32) -> Result<crate::live_ext::ExtRoomPage, String> {
    let page = page.max(1);
    let url = format!("https://www.douyu.com/gapi/rkc/directory/0_0/{}", page);
    let v = get_json(agent, &url, LIVE_REFERER)?;
    let arr = v.pointer("/data/rl").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let raw_count = arr.len();
    let pgcnt = v.pointer("/data/pgcnt").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for it in arr.iter() {
        if let Some(r) = hot_room_from_item(it) {
            if !seen.contains(&r.room_id) {
                seen.push(r.room_id.clone());
                out.push(r);
            }
        }
    }
    out.sort_by(|a, b| b.hot.cmp(&a.hot));
    let has_more = raw_count >= HOT_PAGE_SIZE && !out.is_empty() && (pgcnt == 0 || page < pgcnt);
    Ok(crate::live_ext::ExtRoomPage { items: out, has_more, raw_count })
}

fn detail_from_open(v: &Value, rid: &str) -> Result<LiveExtRoom, String> {
    let d = v.get("data").ok_or_else(|| "斗鱼直播间不存在或已失效".to_string())?;
    let status = jstr(d, "room_status");
    let title = clean_text(&jstr(d, "room_name"));
    if status != "1" {
        if title.is_empty() {
            return Err("该直播间未开播".into());
        }
        return Err(format!("该直播间未开播（{}）", title));
    }
    let room_id = {
        let s = jstr(d, "room_id");
        if s.is_empty() || s == "0" { rid.to_string() } else { s }
    };
    let nickname = clean_text(&jstr(d, "owner_name"));
    let avatar = normalize_image_url(&jstr(d, "avatar"));
    let cover = normalize_image_url(&jstr(d, "room_thumb"));
    let category = clean_text(&jstr(d, "cate_name"));
    let hot = jnum(d, "online").max(0) as u64;
    Ok(LiveExtRoom {
        platform: PLATFORM.to_string(),
        room_id,
        short_id: String::new(),
        uid: jstr(d, "owner_uid"),
        nickname: if nickname.is_empty() { format!("斗鱼主播{}", rid) } else { nickname },
        title: if title.is_empty() { "斗鱼直播间".into() } else { title },
        avatar,
        cover,
        online: 0,
        hot,
        category,
        is_live: true,
        tiers: Vec::new(),
    })
}

fn detail_from_betard(v: &Value, rid: &str) -> Result<LiveExtRoom, String> {
    let room = v.get("room").ok_or_else(|| "斗鱼直播间不存在或已失效".to_string())?;
    let status = jnum(room, "show_status");
    let title = clean_text(&jstr(room, "room_name"));
    if status != 1 {
        if title.is_empty() {
            return Err("该直播间未开播".into());
        }
        return Err(format!("该直播间未开播（{}）", title));
    }
    let room_id = {
        let s = jstr(room, "room_id");
        if s.is_empty() || s == "0" { rid.to_string() } else { s }
    };
    let nickname = clean_text(&jstr(room, "nickname"));
    let avatar_raw = room
        .get("avatar")
        .and_then(|a| a.get("big").or_else(|| a.get("middle")).or_else(|| a.get("small")))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let avatar = normalize_image_url(&avatar_raw);
    let cover_raw = {
        let vp = jstr(room, "video_pic");
        if vp.is_empty() { jstr(room, "rs16") } else { vp }
    };
    let cover = normalize_image_url(&cover_raw);
    let category = clean_text(&jstr(v.get("game").unwrap_or(&Value::Null), "tag_name"));
    let hot = jnum(room, "online").max(0) as u64;
    Ok(LiveExtRoom {
        platform: PLATFORM.to_string(),
        room_id,
        short_id: String::new(),
        uid: jstr(room, "owner_uid"),
        nickname: if nickname.is_empty() { format!("斗鱼主播{}", rid) } else { nickname },
        title: if title.is_empty() { "斗鱼直播间".into() } else { title },
        avatar,
        cover,
        online: 0,
        hot,
        category,
        is_live: true,
        tiers: Vec::new(),
    })
}

pub fn fetch_room_detail(agent: &ureq::Agent, id_or_link: &str) -> Result<LiveExtRoom, String> {
    let rid = parse_douyu_input(id_or_link)?;
    let open_url = format!("https://open.douyucdn.cn/api/RoomApi/room/{}", rid);
    let open_err = match get_json(agent, &open_url, LIVE_REFERER).and_then(|v| detail_from_open(&v, &rid)) {
        Ok(r) => return Ok(r),
        Err(e) => e,
    };
    let betard_url = format!("https://www.douyu.com/betard/{}", rid);
    match get_json(agent, &betard_url, LIVE_REFERER).and_then(|v| detail_from_betard(&v, &rid)) {
        Ok(r) => Ok(r),
        Err(e) => {
            if e.contains("未开播") {
                Err(e)
            } else if open_err.contains("未开播") {
                Err(open_err)
            } else {
                Err(e)
            }
        }
    }
}

pub fn fetch_room_status(agent: &ureq::Agent, room_id: &str) -> Result<Option<LiveExtRoom>, String> {
    let rid = parse_douyu_input(room_id)?;
    let open_url = format!("https://open.douyucdn.cn/api/RoomApi/room/{}", rid);
    match get_json(agent, &open_url, LIVE_REFERER).and_then(|v| detail_from_open(&v, &rid)) {
        Ok(r) => Ok(Some(r)),
        Err(e) if e.contains("未开播") => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn fetch_room_by_input(agent: &ureq::Agent, raw: &str) -> Result<LiveExtRoom, String> {
    fetch_room_detail(agent, raw)
}

pub fn validate_douyu_stream_url(url: &str) -> Result<String, String> {
    if url.chars().any(|c| c.is_control() || c.is_whitespace() || c == '\\') {
        return Err("url_chars_rejected".into());
    }
    if !url.starts_with("https://") {
        return Err("scheme_not_https".into());
    }
    let rest = &url[8..];
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    if auth.is_empty() {
        return Err("empty_authority".into());
    }
    if auth.contains('@') {
        return Err("userinfo_rejected".into());
    }
    if auth.contains(':') || auth.starts_with('[') {
        return Err("port_rejected".into());
    }
    let host = auth.to_ascii_lowercase();
    if host.ends_with('.') {
        return Err("trailing_dot_rejected".into());
    }
    if host.parse::<std::net::Ipv4Addr>().is_ok() || host.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return Err("ip_literal_rejected".into());
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 || labels.iter().any(|l| l.is_empty() || !l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')) {
        return Err("invalid_host".into());
    }
    let ok = host == "douyucdn.cn"
        || host.ends_with(".douyucdn.cn")
        || host == "douyucdn2.cn"
        || host.ends_with(".douyucdn2.cn");
    if !ok {
        return Err("host_not_whitelisted".into());
    }
    Ok(host)
}

pub fn need_login_rate(rate: u32) -> bool {
    rate == 0
}

pub fn need_login_rate_auth(rate: u32, logged_in: bool) -> bool {
    !logged_in && need_login_rate(rate)
}

fn cookie_field(cookie: &str, name: &str) -> String {
    for part in cookie.split(';') {
        let p = part.trim();
        if let Some((k, v)) = p.split_once('=') {
            if k.trim() == name {
                return v.trim().to_string();
            }
        }
    }
    String::new()
}

fn valid_playback_did(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric())
}

fn local_generated_did() -> &'static str {
    static LOCAL_DID: OnceLock<String> = OnceLock::new();
    LOCAL_DID
        .get_or_init(|| {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            md5_hex(&format!("rustreel-douyu-local-{}-{}", std::process::id(), nanos))
        })
        .as_str()
}

fn playback_cookie_with_did(raw: &str, did: &str) -> Option<(String, Vec<String>)> {
    let mut acf_parts: Vec<String> = Vec::new();
    let mut has_auth = false;
    for part in raw.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        let Some((name, value)) = part.split_once('=') else { continue };
        let name = name.trim();
        if name.starts_with("acf_") {
            if name == "acf_auth" && !value.trim().is_empty() {
                has_auth = true;
            }
            acf_parts.push(part.to_string());
        }
    }
    if !has_auth || !valid_playback_did(did) {
        return None;
    }
    let mut names = vec!["dy_did".to_string()];
    names.extend(
        acf_parts
            .iter()
            .filter_map(|p| p.split_once('=').map(|(k, _)| k.trim().to_string())),
    );
    let mut parts = vec![format!("dy_did={}", did)];
    parts.extend(acf_parts);
    Some((parts.join("; "), names))
}

pub(crate) fn playback_identity(account_cookie: Option<&str>, local_fallback: &str) -> DouyuPlaybackIdentity {
    let Some(raw) = account_cookie.map(str::trim).filter(|s| !s.is_empty()) else {
        return DouyuPlaybackIdentity {
            did: local_fallback.to_string(),
            source: "generated",
            cookie: None,
            cookie_names: Vec::new(),
        };
    };
    let dy = cookie_field(raw, "dy_did");
    let acf = cookie_field(raw, "acf_did");
    let (did, source) = if valid_playback_did(&dy) {
        (dy, "dy_did")
    } else if valid_playback_did(&acf) {
        (acf, "acf_did")
    } else {
        (local_fallback.to_string(), "generated")
    };
    let (cookie, cookie_names) = match playback_cookie_with_did(raw, &did) {
        Some((c, n)) => (Some(c), n),
        None => (None, Vec::new()),
    };
    DouyuPlaybackIdentity { did, source, cookie, cookie_names }
}

pub fn playback_cookie_names(cookie: &str) -> Vec<String> {
    let raw = cookie.trim();
    let has_auth = raw.split(';').any(|part| {
        part.trim()
            .split_once('=')
            .is_some_and(|(name, value)| name.trim() == "acf_auth" && !value.trim().is_empty())
    });
    if !has_auth {
        return Vec::new();
    }
    let mut names = vec!["dy_did".to_string()];
    for part in raw.split(';').map(str::trim) {
        if let Some((name, _)) = part.split_once('=') {
            let name = name.trim();
            if name.starts_with("acf_") {
                names.push(name.to_string());
            }
        }
    }
    names
}

fn parse_http_date_unix(raw: &str) -> Option<u64> {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() < 5 {
        return None;
    }
    let day: u32 = parts[1].parse().ok()?;
    let month: u32 = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    let hms: Vec<&str> = parts[4].split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hour: i64 = hms[0].parse().ok()?;
    let minute: i64 = hms[1].parse().ok()?;
    let second: i64 = hms[2].parse().ok()?;
    if !(1..=31).contains(&day) || !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let ts = days * 86400 + hour * 3600 + minute * 60 + second;
    u64::try_from(ts).ok()
}

fn sanitize_server_error(raw: &str) -> String {
    let s = raw.trim().trim_matches('"').trim();
    if s.is_empty() {
        return String::new();
    }
    let low = s.to_ascii_lowercase();
    if low.contains("http://") || low.contains("https://") || low.contains("cookie") || low.contains("token") || low.contains("auth=") {
        return "redacted".to_string();
    }
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect()
}

fn http_status_from_error(err: &str) -> u16 {
    let Some(pos) = err.find("HTTP ") else { return 0 };
    err[pos + 5..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap_or(0)
}

fn log_safe_error(err: &str) -> String {
    let cleaned: String = err
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned.chars().take(120).collect()
}

fn follow_avatar_url(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    if s.starts_with("http://") || s.starts_with("https://") || s.starts_with("//") {
        normalize_image_url(s)
    } else {
        normalize_image_url(&format!("https://apic.douyucdn.cn/upload/{}_big.jpg", s.trim_start_matches('/')))
    }
}

fn follow_room_from_item(it: &Value) -> Option<LiveExtRoom> {
    if jnum(it, "show_status") != 1 {
        return None;
    }
    let room_id = jstr(it, "room_id");
    if room_id.is_empty() || room_id == "0" || !room_id.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut nickname = clean_text(&jstr(it, "nickname"));
    if nickname.is_empty() {
        nickname = format!("斗鱼主播{}", room_id);
    }
    let mut title = clean_text(&jstr(it, "room_name"));
    if title.is_empty() {
        title = "正在直播".to_string();
    }
    let avatar = follow_avatar_url(&jstr(it, "avatar_small"));
    let cover = normalize_image_url(&jstr(it, "room_src"));
    let mut category = clean_text(&jstr(it, "game_name"));
    if category.is_empty() {
        category = clean_text(&jstr(it, "cate_name"));
    }
    let uid = {
        let u = jstr(it, "uid");
        if u.is_empty() { jstr(it, "owner_uid") } else { u }
    };
    let hot = jnum(it, "online").max(0) as u64;
    Some(LiveExtRoom {
        platform: PLATFORM.to_string(),
        room_id,
        short_id: String::new(),
        uid,
        nickname,
        title,
        avatar,
        cover,
        online: 0,
        hot,
        category,
        is_live: true,
        tiers: Vec::new(),
    })
}

fn parse_douyu_follow_data(data: &Value, limit: usize) -> (Vec<LiveExtRoom>, u32) {
    let pc = jnum(data, "pageCount");
    let total = if pc > 0 { pc as u32 } else { jnum(data, "page_count").max(0) as u32 };
    let mut out: Vec<LiveExtRoom> = Vec::new();
    if let Some(list) = data.get("list").and_then(|x| x.as_array()) {
        for it in list {
            if out.len() >= limit {
                break;
            }
            if let Some(r) = follow_room_from_item(it) {
                if !out.iter().any(|x| x.room_id == r.room_id) {
                    out.push(r);
                }
            }
        }
    }
    (out, total)
}

fn parse_douyu_follow_response(v: &Value, limit: usize) -> Result<(Vec<LiveExtRoom>, u32), ExtFollowError> {
    let code = jnum(v, "code");
    let err_no = jnum(v, "error");
    let msg = jstr(v, "msg");
    if code != 0 || err_no != 0 {
        let auth = code == -1 || err_no == -1 || msg.contains("未登") || msg.contains("登陆") || msg.contains("登录") || msg.contains("token");
        let message = if auth {
            "斗鱼登录态已过期".to_string()
        } else {
            format!("斗鱼接口返回错误（{} {}）", if err_no != 0 { err_no } else { code }, msg.trim())
        };
        return Err(ExtFollowError::new(message, auth));
    }
    let data = match v.get("data") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s).map_err(|_| ExtFollowError::new("斗鱼关注列表解析失败", false))?,
        Some(d @ Value::Object(_)) => d.clone(),
        _ => Value::Null,
    };
    Ok(parse_douyu_follow_data(&data, limit))
}

pub fn fetch_following_live(agent: &ureq::Agent, account_cookie: &str, limit: usize) -> Result<ExtFollowPage, ExtFollowError> {
    let cookie = account_cookie.trim();
    if cookie.is_empty() {
        return Err(ExtFollowError::new("斗鱼账号未登录", true));
    }
    let limit = limit.max(1);
    let mut out: Vec<LiveExtRoom> = Vec::new();
    let mut set_cookies: Vec<String> = Vec::new();
    let mut page = 1u32;
    while page <= 5 && out.len() < limit {
        let url = format!(
            "https://www.douyu.com/wgapi/livenc/liveweb/follow/list?page={}&sort=0&cid1=0",
            page
        );
        let (raw, page_cookies, _) = match http_get_json_with_cookies(
            agent,
            &url,
            "https://www.douyu.com/directory/myFollow",
            Some("https://www.douyu.com"),
            Some(cookie),
        ) {
            Ok(v) => v,
            Err(e) => {
                if page == 1 || out.is_empty() {
                    return Err(ExtFollowError::new(e, false));
                }
                break;
            }
        };
        set_cookies.extend(page_cookies);
        let (rooms, total) = match parse_douyu_follow_response(&raw, limit) {
            Ok(x) => x,
            Err(e) => return Err(e),
        };
        let list_len = raw
            .get("data")
            .and_then(|d| match d {
                Value::String(s) => serde_json::from_str::<Value>(s).ok(),
                other => Some(other.clone()),
            })
            .and_then(|d| d.get("list").and_then(|x| x.as_array()).map(|a| a.len()))
            .unwrap_or(0);
        for r in rooms {
            if out.len() >= limit {
                break;
            }
            if !out.iter().any(|x| x.room_id == r.room_id) {
                out.push(r);
            }
        }
        if list_len == 0 || out.len() >= limit || (total > 0 && page >= total) {
            break;
        }
        page += 1;
    }
    Ok(ExtFollowPage { rooms: out, set_cookies })
}

fn encryption_url(did: &str) -> String {
    format!("https://www.douyu.com/wgapi/livenc/liveweb/websec/getEncryption?did={}", did)
}

fn build_play_body(enc_data: &str, ts: u64, did: &str, auth: &str, rate: u32) -> String {
    format!(
        "enc_data={}&tt={}&did={}&auth={}&cdn=&ver=Douyu_new&rate={}&hevc=0&iar=0&ive=0&sov=0&fa=0",
        url_encode(enc_data), ts, did, auth, rate
    )
}

pub fn fetch_play_info(agent: &ureq::Agent, account_cookie: Option<&str>, room_id: &str, requested_rate: u32) -> Result<DouyuPlayInfo, String> {
    let rid = room_id.trim();
    if rid.is_empty() {
        return Err("房间号缺失".into());
    }
    let identity = playback_identity(account_cookie, local_generated_did());
    let auth_label = if identity.cookie.is_some() { "login" } else { "guest" };
    let cookie_names = if identity.cookie_names.is_empty() {
        "none".to_string()
    } else {
        identity.cookie_names.join(",")
    };
    crate::logln!(
        "[douyu] play request room={} auth={} rate={} hevc=0 did_src={} cookie_names={}",
        rid,
        auth_label,
        requested_rate,
        identity.source,
        cookie_names
    );
    let res = fetch_play_info_inner(agent, rid, requested_rate, &identity);
    match &res {
        Ok(p) => crate::logln!(
            "[douyu] play result room={} auth={} rate={} hevc=0 http_status=200 result=ok codec=h264 cur_rate={} cdn={} fallback={} logged_in={} did_src={} cookie_names={}",
            rid,
            auth_label,
            requested_rate,
            p.current_rate,
            p.cdn,
            p.fallback,
            p.logged_in,
            identity.source,
            cookie_names
        ),
        Err(e) => crate::logln!(
            "[douyu] play result room={} auth={} rate={} hevc=0 http_status={} result=err error={} did_src={} cookie_names={}",
            rid,
            auth_label,
            requested_rate,
            http_status_from_error(e),
            log_safe_error(e),
            identity.source,
            cookie_names
        ),
    }
    res
}

fn fetch_play_info_inner(
    agent: &ureq::Agent,
    rid: &str,
    requested_rate: u32,
    identity: &DouyuPlaybackIdentity,
) -> Result<DouyuPlayInfo, String> {
    let logged_in = identity.cookie.is_some();
    let did = identity.did.as_str();
    let playback_cookie = identity.cookie.as_deref();
    let referer = format!("https://www.douyu.com/{}", rid);
    let enc_url = encryption_url(did);
    let (enc, _, enc_date) = http_get_json_with_cookies(agent, &enc_url, &referer, None, playback_cookie)?;
    let data = enc.get("data").ok_or_else(|| "斗鱼取流签名获取失败".to_string())?;
    let key = jstr(data, "key");
    let rand_str = jstr(data, "rand_str");
    let enc_data = jstr(data, "enc_data");
    let enc_time = jnum(data, "enc_time").clamp(0, 10000) as usize;
    let is_special = jnum(data, "is_special");
    if key.is_empty() || rand_str.is_empty() || enc_data.is_empty() {
        return Err("斗鱼取流签名获取失败".into());
    }
    let ts = enc_date
        .as_deref()
        .and_then(parse_http_date_unix)
        .unwrap_or_else(|| SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0));
    let mut s = rand_str;
    for _ in 0..enc_time {
        s = md5_hex(&format!("{}{}", s, key));
    }
    let auth = if is_special == 1 {
        md5_hex(&format!("{}{}", s, key))
    } else {
        md5_hex(&format!("{}{}{}{}", s, key, rid, ts))
    };
    let body = build_play_body(&enc_data, ts, did, &auth, requested_rate);
    let url = format!("https://www.douyu.com/lapi/live/getH5PlayV1/{}", rid);
    let mut preq = agent
        .post(&url)
        .set("User-Agent", WEB_UA)
        .set("Referer", &referer)
        .set("Content-Type", "application/x-www-form-urlencoded")
        .timeout(Duration::from_secs(12));
    if let Some(c) = playback_cookie {
        preq = preq.set("Cookie", c);
    }
    let resp = match preq.send_string(&body)
    {
        Ok(r) => r,
        Err(ureq::Error::Status(code, resp)) => {
            let raw = resp.into_string().unwrap_or_default();
            let reason = sanitize_server_error(&raw);
            if reason.is_empty() {
                return Err(format!("斗鱼取流请求失败（HTTP {}）", code));
            }
            return Err(format!("斗鱼取流请求失败（HTTP {}：{}）", code, reason));
        }
        Err(_) => return Err("斗鱼取流请求失败（网络异常）".into()),
    };
    let txt = resp.into_string().map_err(|_| "斗鱼取流返回内容解析失败".to_string())?;
    let v: Value = serde_json::from_str(&txt).map_err(|_| "斗鱼取流返回内容解析失败".to_string())?;
    let err_no = jnum(&v, "error");
    if err_no != 0 {
        let msg = jstr(&v, "msg");
        if msg.contains("未开播") || msg.contains("不存在") {
            return Err(format!("该直播间未开播（{}）", msg.trim()));
        }
        return Err(format!("斗鱼取流失败（{} {}）", err_no, msg.trim()));
    }
    let d = v.get("data").ok_or_else(|| "斗鱼取流返回数据缺失".to_string())?;
    let rtmp_url = jstr(d, "rtmp_url");
    let rtmp_live = jstr(d, "rtmp_live");
    if rtmp_url.is_empty() || rtmp_live.is_empty() {
        return Err("斗鱼未提供可用直播流".into());
    }
    let full = format!("{}/{}", rtmp_url.trim_end_matches('/'), rtmp_live.trim_start_matches('/'));
    validate_douyu_stream_url(&full)?;
    let current_rate = jnum(d, "rate").max(0) as u32;
    let mut cdn = jstr(d, "rtmp_cdn");
    if cdn.is_empty() {
        cdn = jstr(d, "cdn");
    }
    let mut available: Vec<DouyuTier> = Vec::new();
    if let Some(arr) = d.get("multirates").and_then(|x| x.as_array()) {
        for it in arr {
            let rate = jnum(it, "rate").max(0) as u32;
            let name = clean_text(&jstr(it, "name"));
            if name.is_empty() {
                continue;
            }
            if available.iter().any(|t| t.rate == rate) {
                continue;
            }
            available.push(DouyuTier { rate, name, need_login: need_login_rate_auth(rate, logged_in) });
        }
    }
    if !available.iter().any(|t| t.rate == current_rate) {
        available.push(DouyuTier {
            rate: current_rate,
            name: format!("清晰度{}", current_rate),
            need_login: need_login_rate_auth(current_rate, logged_in),
        });
    }
    let quality_name = available
        .iter()
        .find(|t| t.rate == current_rate)
        .map(|t| t.name.clone())
        .unwrap_or_else(|| format!("清晰度{}", current_rate));
    Ok(DouyuPlayInfo {
        urls: vec![full],
        current_rate,
        requested_rate,
        quality_name,
        fallback: current_rate != requested_rate,
        available,
        logged_in,
        cdn,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_known_vectors() {
        assert_eq!(md5_hex("abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex(""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex("message digest"), "f96b697d7cb7938d525a2f31aaf161d0");
    }

    #[test]
    fn parse_douyu_input_cases() {
        assert_eq!(parse_douyu_input("20002").unwrap(), "20002");
        assert_eq!(parse_douyu_input("https://www.douyu.com/20002").unwrap(), "20002");
        assert_eq!(parse_douyu_input("https://www.douyu.com/20002?dyshid=abc").unwrap(), "20002");
        assert_eq!(parse_douyu_input("https://m.douyu.com/room/20002").unwrap(), "20002");
        assert_eq!(parse_douyu_input("https://www.douyu.com/room/9999").unwrap(), "9999");
        assert!(parse_douyu_input("https://www.douyu.com/topic/abc").is_err());
        assert!(parse_douyu_input("https://www.bilibili.com/10001").is_err());
        assert!(parse_douyu_input("王者荣耀").is_err());
        assert!(parse_douyu_input("").is_err());
    }

    #[test]
    fn room_status_open_payload_live_and_offline() {
        let live = serde_json::json!({"data":{"room_status":"1","room_id":"20002","room_name":"标题","owner_name":"主播","owner_uid":"11","avatar":"https://apic.douyucdn.cn/upload/a_big.jpg","room_thumb":"","cate_name":"游戏","online":321}});
        let r = detail_from_open(&live, "20002").expect("live room");
        assert_eq!(r.room_id, "20002");
        assert_eq!(r.nickname, "主播");
        assert_eq!(r.hot, 321);
        assert_eq!(r.category, "游戏");
        let off = serde_json::json!({"data":{"room_status":"2","room_name":"标题"}});
        let e = detail_from_open(&off, "20002").expect_err("offline");
        assert!(e.contains("未开播"));
    }

    #[test]
    fn image_url_whitelist_cases() {
        assert_eq!(
            normalize_image_url("http://apic.douyucdn.cn/upload/avatar_v3/a_big.jpg"),
            "https://apic.douyucdn.cn/upload/avatar_v3/a_big.jpg"
        );
        assert_eq!(
            normalize_image_url("https://rpic.douyucdn.cn/live-cover/a.jpg/dy2"),
            "https://rpic.douyucdn.cn/live-cover/a.jpg/dy2"
        );
        assert_eq!(
            normalize_image_url("https://apic.douyucdn.cn/upload/a.jpg"),
            "https://apic.douyucdn.cn/upload/a.jpg"
        );
        assert_eq!(
            normalize_image_url("https://rpic.douyucdn.cn/live-cover/a.jpg/dy2"),
            "https://rpic.douyucdn.cn/live-cover/a.jpg/dy2"
        );
        assert_eq!(normalize_image_url("https://apic.douyucdn.cn@evil.com/a.jpg"), "");
        assert_eq!(normalize_image_url("https://apic.douyucdn.cn:8443/a.jpg"), "");
        assert_eq!(normalize_image_url("https://res.douyucdn.cn/a.jpg"), "");
        assert_eq!(normalize_image_url("https://evil.com/a.jpg"), "");
        assert_eq!(normalize_image_url("javascript:alert(1)"), "");
    }

    #[test]
    fn stream_url_whitelist_cases() {
        let ok = [
            "https://hwa.douyucdn2.cn/dyliveflv1a/123.flv?wsAuth=abc",
            "https://tc-tc2-interact-dp-copy.douyucdn.cn/live/123.flv?x=1",
            "https://douyucdn.cn/a.flv",
        ];
        for u in ok {
            assert!(validate_douyu_stream_url(u).is_ok(), "should accept {}", u);
        }
        let bad = [
            "http://hwa.douyucdn2.cn/a.flv",
            "https://hwa.douyucdn2.cn:8443/a.flv",
            "https://hwa.douyucdn2.cn@evil.com/a.flv",
            "https://evil.com/a.flv",
            "https://hwa.douyucdn2.cn.evil.com/a.flv",
            "https://127.0.0.1/a.flv",
            "",
        ];
        for u in bad {
            assert!(validate_douyu_stream_url(u).is_err(), "should reject {}", u);
        }
    }

    #[test]
    fn need_login_only_origin() {
        assert!(need_login_rate(0));
        assert!(!need_login_rate(2));
        assert!(!need_login_rate(3));
        assert!(!need_login_rate(4));
        assert!(need_login_rate_auth(0, false));
        assert!(!need_login_rate_auth(0, true));
        assert!(!need_login_rate_auth(4, false));
    }

    #[test]
    fn playback_identity_prioritizes_dy_did_then_acf_did_then_local_generated() {
        let full = "dy_did=devdy; acf_did=devacf; acf_auth=encoded%2F==; acf_uid=42; acf_username=u; acf_ct=c; acf_ltkid=l; acf_biz=b; acf_stk=s; dy_auth=other; LTP0=passport; game_did=g; dy_accounts_main=x";
        let id_dy = playback_identity(Some(full), "local123");
        assert_eq!(id_dy.did, "devdy");
        assert_eq!(id_dy.source, "dy_did");
        let id_acf = playback_identity(Some("acf_did=devacf; acf_auth=encoded%2F==; acf_uid=42"), "local123");
        assert_eq!(id_acf.did, "devacf");
        assert_eq!(id_acf.source, "acf_did");
        let id_gen = playback_identity(Some("acf_auth=encoded%2F==; acf_uid=42"), "local123");
        assert_eq!(id_gen.did, "local123");
        assert_eq!(id_gen.source, "generated");
        let id_invalid = playback_identity(Some("dy_did=bad value; acf_did=devacf; acf_auth=encoded%2F=="), "local123");
        assert_eq!(id_invalid.did, "devacf");
        assert_eq!(id_invalid.source, "acf_did");
        let id_guest = playback_identity(None, "local123");
        assert_eq!(id_guest.did, "local123");
        assert_eq!(id_guest.source, "generated");
        assert!(id_guest.cookie.is_none());
    }

    #[test]
    fn playback_cookie_keeps_acf_and_dy_did_only_without_dy_auth() {
        let raw = " dy_did=dev123; acf_did=app456; game_did=g; dy_accounts_main=x; LTP0=passport; acf_auth=encoded%2F==; dy_auth=other; acf_uid=42; acf_username=u; acf_ct=c; acf_ltkid=l; acf_biz=b; acf_stk=s ";
        let id = playback_identity(Some(raw), "fallback123");
        assert_eq!(id.source, "dy_did");
        let cookie = id.cookie.as_deref().expect("playback cookie");
        assert_eq!(
            cookie,
            "dy_did=dev123; acf_did=app456; acf_auth=encoded%2F==; acf_uid=42; acf_username=u; acf_ct=c; acf_ltkid=l; acf_biz=b; acf_stk=s"
        );
        assert!(!cookie.contains("dy_auth"));
        assert!(!cookie.contains("LTP0"));
        assert!(!cookie.contains("game_did"));
        assert!(!cookie.contains("dy_accounts_main"));
        assert_eq!(
            id.cookie_names,
            vec!["dy_did", "acf_did", "acf_auth", "acf_uid", "acf_username", "acf_ct", "acf_ltkid", "acf_biz", "acf_stk"]
        );
        assert_eq!(
            playback_cookie_names(raw),
            vec!["dy_did", "acf_did", "acf_auth", "acf_uid", "acf_username", "acf_ct", "acf_ltkid", "acf_biz", "acf_stk"]
        );
        assert!(playback_cookie_names("dy_did=dev123; LTP0=passport").is_empty());
        let guest_like = playback_identity(Some("LTP0=passport; dy_auth=other"), "fallback123");
        assert!(guest_like.cookie.is_none());
        assert!(guest_like.cookie_names.is_empty());
    }

    #[test]
    fn playback_identity_uses_same_did_in_encryption_url_body_and_cookie() {
        let raw = "dy_did=devdy; acf_did=devacf; acf_auth=encoded%2F==; acf_uid=42";
        let id = playback_identity(Some(raw), "fallback123");
        let cookie = id.cookie.as_deref().expect("cookie");
        let enc_url = encryption_url(&id.did);
        let body = build_play_body("ENC", 1798717000, &id.did, "AUTH", 4);
        assert_eq!(cookie_field(cookie, "dy_did"), id.did);
        assert_eq!(enc_url, format!("https://www.douyu.com/wgapi/livenc/liveweb/websec/getEncryption?did={}", id.did));
        assert!(body.contains(&format!("&did={}&", id.did)));
        assert!(body.contains("hevc=0"));
        assert!(body.contains("iar=0") && body.contains("ive=0") && body.contains("sov=0") && body.contains("fa=0"));
        let acf_id = playback_identity(Some("acf_did=devacf; acf_auth=encoded%2F=="), "fallback123");
        assert_eq!(cookie_field(acf_id.cookie.as_deref().unwrap(), "dy_did"), "devacf");
        assert!(encryption_url(&acf_id.did).ends_with("did=devacf"));
        assert!(build_play_body("ENC", 1, &acf_id.did, "AUTH", 4).contains("&did=devacf&"));
        let gen_id = playback_identity(Some("acf_auth=encoded%2F=="), "fallback123");
        assert_eq!(cookie_field(gen_id.cookie.as_deref().unwrap(), "dy_did"), "fallback123");
        assert!(encryption_url(&gen_id.did).ends_with("did=fallback123"));
        assert!(build_play_body("ENC", 1, &gen_id.did, "AUTH", 4).contains("&did=fallback123&"));
    }

    #[test]
    fn parses_douyu_http_date_and_sanitizes_errors() {
        assert_eq!(parse_http_date_unix("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(parse_http_date_unix("Thu, 31 Dec 2026 11:41:16 GMT"), Some(1798717276));
        assert_eq!(parse_http_date_unix("not a date"), None);
        assert_eq!(sanitize_server_error("\"鉴权失败\"\n"), "鉴权失败");
        assert_eq!(sanitize_server_error("\"https://evil.example/a?cookie=1\""), "redacted");
        assert_eq!(http_status_from_error("斗鱼取流请求失败（HTTP 403：鉴权失败）"), 403);
        assert_eq!(http_status_from_error("斗鱼取流请求失败（网络异常）"), 0);
    }

    #[test]
    fn douyu_follow_response_parses_gson_live_rows() {
        let inner = r#"{"pageCount":4,"list":[{"room_id":20001,"nickname":"主播甲","room_name":"标题&amp;甲","avatar_small":"https://apic.douyucdn.cn/upload/a_big.jpg","room_src":"https://rpic.douyucdn.cn/live-cover/a.jpg/dy2","show_status":1,"online":7349,"game_name":"英雄联盟","uid":11},{"room_id":12345,"nickname":"主播乙","room_name":"标题乙","avatar_small":"avatar_v3/b.jpg","room_src":"","show_status":0,"online":1,"game_name":"其他","uid":12},{"room_id":20002,"nickname":"主播丙","room_name":"标题丙","avatar_small":"//apic.douyucdn.cn/upload/c_big.jpg","room_src":"","show_status":1,"online":"1.2万","game_name":"","uid":13},{"room_id":0,"nickname":"无效","room_name":"x","avatar_small":"","room_src":"","show_status":1,"online":1,"game_name":"","uid":14}]}"#;
        let v = serde_json::json!({"code":0,"error":0,"data":inner});
        let (rooms, total) = parse_douyu_follow_response(&v, 6).expect("parse");
        assert_eq!(total, 4);
        assert_eq!(rooms.len(), 2);
        assert_eq!(rooms[0].room_id, "20001");
        assert_eq!(rooms[0].nickname, "主播甲");
        assert_eq!(rooms[0].title, "标题&甲");
        assert_eq!(rooms[0].avatar, "https://apic.douyucdn.cn/upload/a_big.jpg");
        assert_eq!(rooms[0].cover, "https://rpic.douyucdn.cn/live-cover/a.jpg/dy2");
        assert_eq!(rooms[0].hot, 7349);
        assert_eq!(rooms[0].category, "英雄联盟");
        assert_eq!(rooms[1].room_id, "20002");
        assert_eq!(rooms[1].avatar, "https://apic.douyucdn.cn/upload/c_big.jpg");
    }

    #[test]
    fn douyu_search_response_parses_public_rows() {
        let v = serde_json::json!({
            "error": 0,
            "data": {
                "relateShow": [
                    {
                        "rid": 20003,
                        "nickName": "主播甲",
                        "roomName": "标题&amp;甲",
                        "cateName": "英雄联盟",
                        "hot": "258.6万",
                        "isLive": 1,
                        "avatar": "",
                        "roomSrc": "https://rpic.douyucdn.cn/asrpic/a.avif/dy1"
                    },
                    {
                        "rid": "12345",
                        "nickName": "",
                        "roomName": "",
                        "cateName": "",
                        "hot": "7349",
                        "isLive": 0,
                        "avatar": "",
                        "roomSrc": ""
                    },
                    {
                        "rid": "20004",
                        "nickName": "主播乙",
                        "roomName": "标题乙",
                        "cateName": "其他",
                        "hot": "1.2万",
                        "isLive": "1",
                        "avatar": "//apic.douyucdn.cn/upload/b_big.jpg",
                        "roomSrc": "https://rpic.douyucdn.cn/asrpic/b.jpg/dy2"
                    }
                ]
            }
        });
        let rooms = parse_search_json(&v);
        assert_eq!(rooms.len(), 2);
        assert_eq!(rooms[0].room_id, "20003");
        assert_eq!(rooms[0].nickname, "主播甲");
        assert_eq!(rooms[0].title, "标题&甲");
        assert_eq!(rooms[0].hot, 2_586_000);
        assert_eq!(rooms[0].online, 0);
        assert_eq!(rooms[0].cover, "https://rpic.douyucdn.cn/asrpic/a.avif/dy1");
        assert_eq!(rooms[1].room_id, "20004");
        assert_eq!(rooms[1].avatar, "https://apic.douyucdn.cn/upload/b_big.jpg");
        assert_eq!(rooms[1].online, 0);
        assert_eq!(rooms[1].hot, 12_000);
    }

    #[test]
    fn douyu_follow_response_flags_expired_login() {
        let v = serde_json::json!({"code":-1,"error":-1,"msg":"用户未登陆或token已过期"});
        let e = parse_douyu_follow_response(&v, 6).expect_err("err");
        assert!(e.auth_expired);
        assert!(e.message.contains("过期") || e.message.contains("登录"));
        let v2 = serde_json::json!({"code":0,"error":922337203,"msg":"系统繁忙"});
        let e2 = parse_douyu_follow_response(&v2, 6).expect_err("err");
        assert!(!e2.auth_expired);
    }
}