use serde_json::Value;
use std::path::Path;
use std::time::Duration;

use super::{ExtFollowError, ExtFollowPage};

pub const PLATFORM: &str = "bilibili";
pub const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub const LIVE_REFERER: &str = "https://live.bilibili.com/";
pub const BILI_ORIGIN: &str = "https://live.bilibili.com";
pub const BILI_HOST_SUFFIXES: [&str; 2] = ["bilivideo.com", "bilivideo.cn"];

#[derive(Clone, Debug, PartialEq)]
pub struct LiveTierExt {
    pub id: String,
    pub name: String,
    pub url: String,
    pub current_qn: u32,
    pub requested_qn: u32,
    pub width: u32,
    pub height: u32,
    pub fallback: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveExtRoom {
    pub platform: String,
    pub room_id: String,
    pub short_id: String,
    pub uid: String,
    pub nickname: String,
    pub title: String,
    pub avatar: String,
    pub cover: String,
    pub online: u64,
    pub hot: u64,
    pub category: String,
    pub is_live: bool,
    pub tiers: Vec<LiveTierExt>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BiliTier {
    pub qn: u32,
    pub name: String,
    pub need_login: bool,
}

#[derive(Clone, Debug)]
pub struct BiliPlayInfo {
    pub urls: Vec<String>,
    pub codec: String,
    pub fallback_urls: Vec<String>,
    pub current_qn: u32,
    pub requested_qn: u32,
    pub quality_name: String,
    pub width: u32,
    pub height: u32,
    pub fallback: bool,
    pub available: Vec<(u32, String)>,
    pub tiers: Vec<BiliTier>,
    pub headers_ua: String,
    pub referer: String,
    pub logged_in: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum BiliInput {
    RoomId(String),
    Link(String),
}

pub fn http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(6))
        .timeout_read(Duration::from_secs(10))
        .timeout_write(Duration::from_secs(8))
        .redirects(0)
        .build()
}

pub fn gen_buvid() -> String {
    use ring::rand::SecureRandom;
    let rng = ring::rand::SystemRandom::new();
    let mut buf = [0u8; 16];
    let _ = rng.fill(&mut buf);
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::new();
    for (i, b) in buf.iter().enumerate() {
        if i == 4 || i == 6 || i == 8 || i == 10 {
            out.push('-');
        }
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out.push_str("infoc");
    out
}

pub fn valid_buvid(s: &str) -> bool {
    let t = s.trim();
    t.len() >= 20 && t.len() <= 80 && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

pub fn load_or_create_buvid(cache_dir: &Path) -> String {
    let path = cache_dir.join("bili_buvid.txt");
    if let Ok(raw) = std::fs::read_to_string(&path) {
        let t = raw.trim().to_string();
        if valid_buvid(&t) {
            return t;
        }
    }
    let b = gen_buvid();
    let _ = std::fs::create_dir_all(cache_dir);
    let _ = std::fs::write(&path, format!("{}\n", b));
    crate::logln!("[bili] buvid persisted len={}", b.len());
    b
}

pub fn cookie_for(buvid: &str) -> String {
    if valid_buvid(buvid) {
        format!("buvid3={}", buvid.trim())
    } else {
        String::new()
    }
}

fn strip_html(raw: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&nbsp;", " ")
        .trim()
        .to_string()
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
    let host = auth.to_ascii_lowercase();
    let norm_host = match host.as_str() {
        "i0.hdslb.com" | "i1.hdslb.com" | "i2.hdslb.com" => "i0.hdslb.com",
        _ => return String::new(),
    };
    if tail.contains('\r') || tail.contains('\n') || tail.contains(char::is_whitespace) {
        return String::new();
    }
    let tail = match tail.find('#') {
        Some(i) => &tail[..i],
        None => tail,
    };
    if tail.is_empty() {
        format!("https://{}/", norm_host)
    } else {
        format!("https://{}{}", norm_host, tail)
    }
}

pub fn parse_bili_input(raw: &str) -> Result<BiliInput, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err("请输入主播名、房间号或粘贴直播间链接".into());
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        if t.len() > 15 {
            return Err("房间号格式不正确".into());
        }
        return Ok(BiliInput::RoomId(t.to_string()));
    }
    let low = t.to_ascii_lowercase();
    let has_url = low.starts_with("http://") || low.starts_with("https://") || low.contains("live.bilibili.com") || low.contains("b23.tv");
    if !has_url {
        return Err("未识别到直播间房间号或链接".into());
    }
    let norm = if low.starts_with("http://") || low.starts_with("https://") {
        t.to_string()
    } else {
        format!("https://{}", t)
    };
    let l = norm.to_ascii_lowercase();
    let scheme_end = match l.find("://") {
        Some(i) => i,
        None => return Err("链接格式不正确".into()),
    };
    let scheme = &l[..scheme_end];
    if scheme != "https" && scheme != "http" {
        return Err("仅支持 https 直播间链接".into());
    }
    let rest = &norm[scheme_end + 3..];
    let rest_l = &l[scheme_end + 3..];
    let auth_len = rest_l.find(['/', '?', '#']).unwrap_or(rest.len());
    let auth = &rest[..auth_len];
    if auth.is_empty() || auth.contains('@') || auth.contains(':') {
        return Err("链接格式不正确".into());
    }
    let host = auth.to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    if host == "b23.tv" || host == "www.b23.tv" || host == "bili2233.cn" {
        return Ok(BiliInput::Link(norm));
    }
    if host != "live.bilibili.com" && host != "www.live.bilibili.com" && host != "m.live.bilibili.com" {
        return Err("仅支持 B站直播间链接（live.bilibili.com/房间号）".into());
    }
    let path = &rest[auth_len..];
    let path_only = path.split(['?', '#']).next().unwrap_or("");
    for seg in path_only.split('/') {
        if !seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit()) && seg.len() <= 15 {
            return Ok(BiliInput::RoomId(seg.to_string()));
        }
    }
    Err("未在链接中找到直播间房间号".into())
}

fn json_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.as_i64().map(|x| x.to_string()).or_else(|| n.as_u64().map(|x| x.to_string())).unwrap_or_default(),
        Value::Bool(b) => if *b { "1".into() } else { "0".into() },
        _ => String::new(),
    }
}

fn jstr(v: &Value, key: &str) -> String {
    v.get(key).map(json_str).unwrap_or_default()
}

fn jnum(v: &Value, key: &str) -> i64 {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_u64().map(|x| x as i64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn api_risk_label(code: i64) -> String {
    format!("B站风控校验（{}）：请求被拒绝，已暂停自动重试", code)
}

fn request_cookie_for(buvid: &str, account_cookie: Option<&str>) -> String {
    if let Some(acc) = account_cookie.map(str::trim).filter(|s| !s.is_empty()) {
        if !crate::accounts::cookie_value(acc, "buvid3").trim().is_empty() {
            return acc.to_string();
        }
        if valid_buvid(buvid) {
            return crate::accounts::merge_set_cookies(acc, &[format!("buvid3={}", buvid.trim())], &[]);
        }
        return acc.to_string();
    }
    cookie_for(buvid)
}

fn get_json_raw_with_cookies(
    agent: &ureq::Agent,
    url: &str,
    referer: &str,
    origin: Option<&str>,
    buvid: &str,
    account_cookie: Option<&str>,
) -> Result<(Value, Vec<String>), String> {
    let mut req = agent.get(url).set("User-Agent", WEB_UA).set("Referer", referer).set("Accept", "application/json, text/plain, */*");
    if let Some(o) = origin.filter(|s| !s.is_empty()) {
        req = req.set("Origin", o);
    }
    let cookie = request_cookie_for(buvid, account_cookie);
    if !cookie.is_empty() {
        req = req.set("Cookie", &cookie);
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(code, _)) => {
            if code == 412 || code == 352 {
                return Err(api_risk_label(code as i64));
            }
            return Err(format!("B站接口请求失败（HTTP {}）", code));
        }
        Err(_) => return Err("B站接口请求失败（网络异常）".into()),
    };
    let status = resp.status();
    if status == 412 || status == 352 {
        return Err(api_risk_label(status as i64));
    }
    if (300..400).contains(&status) {
        return Err("B站接口重定向已拒绝".into());
    }
    let set_cookies: Vec<String> = resp.all("set-cookie").into_iter().map(|s| s.to_string()).collect();
    let body = resp.into_string().map_err(|_| "B站接口返回内容解析失败".to_string())?;
    let value = serde_json::from_str(&body).map_err(|_| "B站接口返回内容解析失败".to_string())?;
    Ok((value, set_cookies))
}

fn get_json_raw(
    agent: &ureq::Agent,
    url: &str,
    referer: &str,
    origin: Option<&str>,
    buvid: &str,
    account_cookie: Option<&str>,
) -> Result<Value, String> {
    get_json_raw_with_cookies(agent, url, referer, origin, buvid, account_cookie).map(|(v, _)| v)
}

fn get_json_with_cookie(
    agent: &ureq::Agent,
    url: &str,
    referer: &str,
    origin: Option<&str>,
    buvid: &str,
    account_cookie: Option<&str>,
) -> Result<Value, String> {
    let v = get_json_raw(agent, url, referer, origin, buvid, account_cookie)?;
    if let Some(code) = v.get("code").and_then(|x| x.as_i64()) {
        if code == -352 || code == -412 {
            return Err(api_risk_label(code));
        }
        if code != 0 {
            let msg = v.get("message").and_then(|x| x.as_str()).or_else(|| v.get("msg").and_then(|x| x.as_str())).unwrap_or("");
            if code == -404 || code == 19002000 || code == 1 {
                return Err("直播间不存在或已失效".into());
            }
            return Err(format!("B站接口返回错误（{} {}）", code, msg.trim()));
        }
    }
    Ok(v)
}

fn get_json(agent: &ureq::Agent, url: &str, referer: &str, buvid: &str) -> Result<Value, String> {
    get_json_with_cookie(agent, url, referer, None, buvid, None)
}

pub fn validate_bili_stream_url(url: &str) -> Result<String, String> {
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
    let mut ok = false;
    for s in BILI_HOST_SUFFIXES {
        if host == s || host.ends_with(&format!(".{}", s)) {
            ok = true;
            break;
        }
    }
    if !ok {
        return Err("host_not_whitelisted".into());
    }
    Ok(host)
}

fn compose_stream_url(host_raw: &str, base: &str, extra: &str) -> Result<String, String> {
    let host = host_raw.trim();
    let prefix = if host.starts_with("https://") {
        host.to_string()
    } else if host.starts_with("http://") || host.contains("://") {
        return Err("scheme_not_https".into());
    } else if host.is_empty() {
        return Err("empty_host".into());
    } else {
        format!("https://{}", host)
    };
    if base.is_empty() {
        return Err("empty_base_url".into());
    }
    let mut full = format!("{}{}", prefix.trim_end_matches('/'), if base.starts_with('/') { base.to_string() } else { format!("/{}", base) });
    if !extra.is_empty() {
        if base.ends_with('?') || base.ends_with('&') {
            full.push_str(extra.trim_start_matches('?'));
        } else if base.contains('?') {
            full.push('&');
            full.push_str(extra.trim_start_matches('?'));
        } else {
            full.push('?');
            full.push_str(extra.trim_start_matches('?'));
        }
    }
    validate_bili_stream_url(&full)?;
    Ok(full)
}

fn need_login_for_qn(qn: u32, current_qn: u32, logged_in: bool) -> bool {
    !logged_in && qn > current_qn
}

fn codec_stream_urls(c: &Value) -> Vec<String> {
    let base = jstr(c, "base_url");
    let mut urls: Vec<String> = Vec::new();
    let mut seen_hosts: Vec<String> = Vec::new();
    if let Some(infos) = c.get("url_info").and_then(|x| x.as_array()) {
        for u in infos {
            let host = jstr(u, "host");
            let extra = jstr(u, "extra");
            let Ok(full) = compose_stream_url(&host, &base, &extra) else { continue };
            let Ok(valid_host) = validate_bili_stream_url(&full) else { continue };
            if seen_hosts.contains(&valid_host) {
                continue;
            }
            seen_hosts.push(valid_host);
            urls.push(full);
            if urls.len() >= 2 {
                break;
            }
        }
    }
    urls
}

fn codec_qn(c: &Value, requested_qn: u32) -> u32 {
    let q = jnum(c, "current_qn");
    if q > 0 { q as u32 } else { requested_qn }
}

struct PickedBiliStream<'a> {
    codec: &'a Value,
    codec_name: String,
    urls: Vec<String>,
    fallback_urls: Vec<String>,
}

fn pick_bili_stream<'a>(playurl: &'a Value, requested_qn: u32, prefer_hevc: bool) -> Result<PickedBiliStream<'a>, String> {
    if let Some(streams) = playurl.get("stream").and_then(|x| x.as_array()) {
        for s in streams {
            if jstr(s, "protocol_name") != "http_stream" {
                continue;
            }
            let Some(formats) = s.get("format").and_then(|x| x.as_array()) else { continue };
            for f in formats {
                if jstr(f, "format_name") != "flv" {
                    continue;
                }
                let Some(codecs) = f.get("codec").and_then(|x| x.as_array()) else { continue };
                let Some(avc) = codecs.iter().find(|c| jstr(c, "codec_name") == "avc") else { continue };
                let avc_urls = codec_stream_urls(avc);
                let avc_qn = codec_qn(avc, requested_qn);
                if prefer_hevc && !avc_urls.is_empty() {
                    for hevc in codecs.iter().filter(|c| jstr(c, "codec_name") == "hevc") {
                        if codec_qn(hevc, requested_qn) != avc_qn {
                            continue;
                        }
                        let hevc_urls = codec_stream_urls(hevc);
                        if hevc_urls.is_empty() {
                            continue;
                        }
                        let fallback_urls = avc_urls.iter().take(1).cloned().collect();
                        return Ok(PickedBiliStream {
                            codec: hevc,
                            codec_name: "hevc".into(),
                            urls: hevc_urls,
                            fallback_urls,
                        });
                    }
                }
                return Ok(PickedBiliStream {
                    codec: avc,
                    codec_name: "avc".into(),
                    urls: avc_urls,
                    fallback_urls: Vec::new(),
                });
            }
        }
    }
    Err("B站未提供可用的 FLV/AVC 直播流".to_string())
}

pub fn fetch_play_info(agent: &ureq::Agent, buvid: &str, account_cookie: Option<&str>, room_id: &str, requested_qn: u32, prefer_hevc: bool) -> Result<BiliPlayInfo, String> {
    let url = format!(
        "https://api.live.bilibili.com/xlive/web-room/v2/index/getRoomPlayInfo?room_id={}&protocol=0,1&format=0,1,2&codec=0,1&qn={}&platform=web&ptype=8&dolby=5&panorama=1",
        room_id, requested_qn
    );
    let logged_in = account_cookie.map(|c| !c.trim().is_empty()).unwrap_or(false);
    let v = get_json_with_cookie(agent, &url, LIVE_REFERER, None, buvid, account_cookie)?;
    let live_status = v.pointer("/data/live_status").and_then(|x| x.as_i64()).unwrap_or(1);
    if live_status == 0 {
        return Err("该直播间未开播".into());
    }
    if live_status == 2 {
        return Err("B站直播间回放中，暂不支持轮播".into());
    }
    let playurl = v.pointer("/data/playurl_info/playurl").ok_or_else(|| "B站接口未返回播放信息".to_string())?;
    let qn_desc = playurl.get("g_qn_desc").and_then(|x| x.as_array());
    let picked = pick_bili_stream(playurl, requested_qn, prefer_hevc)?;
    let c = picked.codec;
    let current_qn_i = jnum(c, "current_qn");
    let current_qn = if current_qn_i > 0 { current_qn_i as u32 } else { requested_qn };
    let mut desc = String::new();
    if let Some(list) = qn_desc {
        for d in list {
            if jnum(d, "qn") as u32 == current_qn {
                desc = jstr(d, "desc");
                break;
            }
        }
    }
    if desc.is_empty() {
        desc = jstr(c, "desc");
    }
    if desc.is_empty() {
        desc = format!("QN{}", current_qn);
    }
    let desc_raw = strip_html(&desc);
    let desc = desc_raw.as_str();
    let w = c.pointer("/media_info/width").and_then(|x| x.as_i64()).unwrap_or(0).max(0) as u32;
    let h = c.pointer("/media_info/height").and_then(|x| x.as_i64()).unwrap_or(0).max(0) as u32;
    let quality_name = if h > 0 {
        if desc.to_ascii_uppercase().contains(&format!("{}P", h)) || desc.contains("4K") || desc.contains("2K") {
            desc.to_string()
        } else {
            format!("{} {}P", desc, h)
        }
    } else {
        desc.to_string()
    };
    let urls = picked.urls;
    if urls.is_empty() {
        return Err("B站直播流地址未通过域名白名单校验".into());
    }
    let mut qn_names: Vec<(u32, String)> = Vec::new();
    if let Some(list) = qn_desc {
        for d in list {
            let q = jnum(d, "qn");
            let name = strip_html(&jstr(d, "desc"));
            if q > 0 && !name.is_empty() {
                qn_names.push((q as u32, name));
            }
        }
    }
    let mut accepted: Vec<u32> = Vec::new();
    if let Some(arr) = c.get("accept_qn").and_then(|x| x.as_array()) {
        for x in arr {
            let q = match x {
                Value::Number(n) => n.as_u64().unwrap_or(0) as u32,
                Value::String(s) => s.trim().parse::<u32>().unwrap_or(0),
                _ => 0,
            };
            if q > 0 && !accepted.contains(&q) {
                accepted.push(q);
            }
        }
    }
    if !accepted.contains(&current_qn) {
        accepted.push(current_qn);
    }
    accepted.sort_by(|a, b| b.cmp(a));
    let mut available: Vec<(u32, String)> = Vec::new();
    let mut tiers: Vec<BiliTier> = Vec::new();
    for q in accepted {
        let nm = if q == current_qn {
            quality_name.clone()
        } else {
            qn_names
                .iter()
                .find(|(x, _)| *x == q)
                .map(|(_, n)| n.clone())
                .unwrap_or_else(|| format!("QN{}", q))
        };
        available.push((q, nm.clone()));
        tiers.push(BiliTier { qn: q, name: nm, need_login: need_login_for_qn(q, current_qn, logged_in) });
    }
    Ok(BiliPlayInfo {
        urls,
        codec: picked.codec_name,
        fallback_urls: picked.fallback_urls,
        current_qn,
        requested_qn,
        quality_name,
        width: w,
        height: h,
        fallback: current_qn != requested_qn,
        available,
        tiers,
        headers_ua: WEB_UA.to_string(),
        referer: LIVE_REFERER.to_string(),
        logged_in,
    })
}

fn parse_compact_count(raw: &str) -> u64 {
    let s = raw.trim().replace(',', "");
    if s.is_empty() {
        return 0;
    }
    let (num, mult) = if let Some(x) = s.strip_suffix('万') {
        (x, 10000.0)
    } else if let Some(x) = s.strip_suffix('亿') {
        (x, 100000000.0)
    } else {
        (s.as_str(), 1.0)
    };
    let v: f64 = num.trim().parse().unwrap_or(0.0);
    if v.is_finite() && v > 0.0 {
        (v * mult).round() as u64
    } else {
        0
    }
}

fn follow_room_from_item(it: &Value) -> Option<LiveExtRoom> {
    if jnum(it, "live_status") != 1 {
        return None;
    }
    let room_id = jstr(it, "roomid");
    if room_id.is_empty() || room_id == "0" || !room_id.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let uid = jstr(it, "uid");
    let nickname_raw = strip_html(&jstr(it, "uname"));
    let nickname = if nickname_raw.is_empty() {
        format!("主播{}", if uid.is_empty() { room_id.as_str() } else { uid.as_str() })
    } else {
        nickname_raw
    };
    let title_raw = strip_html(&jstr(it, "title"));
    let title = if title_raw.is_empty() { "正在直播".to_string() } else { title_raw };
    let avatar = normalize_image_url(&jstr(it, "face"));
    let cover = normalize_image_url(&jstr(it, "room_cover"));
    let mut category = strip_html(&jstr(it, "area_name_v2"));
    if category.is_empty() {
        category = strip_html(&jstr(it, "area_name"));
    }
    let hot = {
        let h = parse_compact_count(&jstr(it, "text_small"));
        if h > 0 { h } else { jnum(it, "online").max(0) as u64 }
    };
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

fn parse_bili_follow_page(v: &Value, limit: usize) -> (Vec<LiveExtRoom>, u32) {
    let data = v.get("data").unwrap_or(&Value::Null);
    let tp = jnum(data, "totalPage");
    let total = if tp > 0 { tp as u32 } else { jnum(data, "total_page").max(0) as u32 };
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

fn follow_api_error(code: i64, msg: &str) -> ExtFollowError {
    let auth = code == -101 || msg.contains("登录") || msg.contains("登陆");
    let message = if auth {
        "B站登录态已过期".to_string()
    } else {
        format!("B站接口返回错误（{} {}）", code, msg.trim())
    };
    ExtFollowError::new(message, auth)
}

pub fn fetch_following_live(agent: &ureq::Agent, buvid: &str, account_cookie: &str, limit: usize) -> Result<ExtFollowPage, ExtFollowError> {
    let cookie = account_cookie.trim();
    if cookie.is_empty() {
        return Err(ExtFollowError::new("B站账号未登录", true));
    }
    let limit = limit.max(1);
    let mut out: Vec<LiveExtRoom> = Vec::new();
    let mut set_cookies: Vec<String> = Vec::new();
    let mut page = 1u32;
    while page <= 5 && out.len() < limit {
        let url = format!(
            "https://api.live.bilibili.com/xlive/web-ucenter/user/following?page={}&page_size=20&ignoreRecord=1&hit_ab=true",
            page
        );
        let (raw, page_cookies) = match get_json_raw_with_cookies(agent, &url, LIVE_REFERER, Some(BILI_ORIGIN), buvid, Some(cookie)) {
            Ok(v) => v,
            Err(e) => {
                if out.is_empty() {
                    return Err(ExtFollowError::new(e, false));
                }
                break;
            }
        };
        set_cookies.extend(page_cookies);
        let code = raw.get("code").and_then(|x| x.as_i64()).unwrap_or(0);
        if code != 0 {
            let msg = raw
                .get("message")
                .and_then(|x| x.as_str())
                .or_else(|| raw.get("msg").and_then(|x| x.as_str()))
                .unwrap_or("");
            return Err(follow_api_error(code, msg));
        }
        let list_len = raw.pointer("/data/list").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0);
        let (rooms, total) = parse_bili_follow_page(&raw, limit);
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

fn room_init(agent: &ureq::Agent, buvid: &str, id_or_short: &str) -> Result<(String, String, i64), String> {
    let url = format!("https://api.live.bilibili.com/room/v1/Room/room_init?id={}", id_or_short);
    let v = get_json(agent, &url, LIVE_REFERER, buvid)?;
    let d = v.get("data").ok_or_else(|| "直播间不存在或已失效".to_string())?;
    let room_id = jstr(d, "room_id");
    if room_id.is_empty() || room_id == "0" {
        return Err("直播间不存在或已失效".into());
    }
    let short_id = jstr(d, "short_id");
    let uid = jnum(d, "uid");
    Ok((room_id, short_id, uid))
}

fn master_info(agent: &ureq::Agent, buvid: &str, uid: &str) -> Result<(String, String), String> {
    let url = format!("https://api.live.bilibili.com/live_user/v1/Master/info?uid={}", uid);
    let v = get_json(agent, &url, LIVE_REFERER, buvid)?;
    let info = v.pointer("/data/info").ok_or_else(|| "B站主播信息解析失败".to_string())?;
    let uname = jstr(info, "uname");
    let face = jstr(info, "face");
    Ok((uname, normalize_image_url(&face)))
}

pub fn fetch_room_detail(agent: &ureq::Agent, buvid: &str, id_or_short: &str) -> Result<LiveExtRoom, String> {
    let (room_id, short_id, uid_init) = room_init(agent, buvid, id_or_short)?;
    let url = format!("https://api.live.bilibili.com/room/v1/Room/get_info?room_id={}", room_id);
    let v = get_json(agent, &url, LIVE_REFERER, buvid)?;
    let d = v.get("data").ok_or_else(|| "直播间不存在或已失效".to_string())?;
    let status = jnum(d, "live_status");
    let title_raw = jstr(d, "title");
    let title = strip_html(&title_raw);
    if status != 1 {
        if title.is_empty() {
            return Err("该直播间未开播".into());
        }
        return Err(format!("该直播间未开播（{}）", title));
    }
    let uid = {
        let u = jstr(d, "uid");
        if u.is_empty() { uid_init.to_string() } else { u }
    };
    let (nickname, avatar) = match master_info(agent, buvid, &uid) {
        Ok(x) => x,
        Err(e) => {
            if e.contains("风控") {
                return Err(e);
            }
            (String::new(), String::new())
        }
    };
    let short = {
        let s = jstr(d, "short_id");
        if s.is_empty() || s == "0" { short_id } else { s }
    };
    let area = jstr(d, "area_name");
    let parent_area = jstr(d, "parent_area_name");
    let category = if area.trim().is_empty() { parent_area } else { area };
    let cover_raw = {
        let uc = jstr(d, "user_cover");
        if uc.is_empty() { jstr(d, "cover") } else { uc }
    };
    let hot = jnum(d, "online").max(0) as u64;
    let nick_final = if nickname.is_empty() { format!("主播{}", uid) } else { nickname };
    Ok(LiveExtRoom {
        platform: PLATFORM.to_string(),
        room_id,
        short_id: short,
        uid,
        nickname: nick_final,
        title,
        avatar,
        cover: normalize_image_url(&cover_raw),
        online: 0,
        hot,
        category: category.trim().to_string(),
        is_live: true,
        tiers: Vec::new(),
    })
}

pub fn fetch_room_status(agent: &ureq::Agent, buvid: &str, room_id: &str) -> Result<Option<LiveExtRoom>, String> {
    let url = format!("https://api.live.bilibili.com/room/v1/Room/get_info?room_id={}", room_id);
    let v = get_json(agent, &url, LIVE_REFERER, buvid)?;
    let Some(d) = v.get("data") else { return Err("直播间不存在或已失效".into()) };
    let status = jnum(d, "live_status");
    if status != 1 {
        return Ok(None);
    }
    let rid = {
        let s = jstr(d, "room_id");
        if s.is_empty() || s == "0" { room_id.to_string() } else { s }
    };
    let short_raw = jstr(d, "short_id");
    let short_id = if short_raw == "0" { String::new() } else { short_raw };
    let uid = jstr(d, "uid");
    let title = strip_html(&jstr(d, "title"));
    let area = strip_html(&jstr(d, "area_name"));
    let parent_area = strip_html(&jstr(d, "parent_area_name"));
    let category = if area.trim().is_empty() { parent_area } else { area };
    let cover_raw = {
        let uc = jstr(d, "user_cover");
        if uc.is_empty() { jstr(d, "cover") } else { uc }
    };
    let hot = jnum(d, "online").max(0) as u64;
    Ok(Some(LiveExtRoom {
        platform: PLATFORM.to_string(),
        room_id: rid,
        short_id,
        uid,
        nickname: String::new(),
        title,
        avatar: String::new(),
        cover: normalize_image_url(&cover_raw),
        online: 0,
        hot,
        category: category.trim().to_string(),
        is_live: true,
        tiers: Vec::new(),
    }))
}

fn resolve_b23(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    let resp = match agent.get(url).set("User-Agent", WEB_UA).set("Referer", "https://www.bilibili.com/").call() {
        Ok(r) => r,
        Err(ureq::Error::Status(code, _)) => return Err(format!("B站短链解析失败（HTTP {}）", code)),
        Err(_) => return Err("B站短链解析失败（网络异常）".into()),
    };
    let status = resp.status();
    if !(300..400).contains(&status) {
        return Err("B站短链未返回跳转地址".into());
    }
    let loc = resp.header("location").map(|s| s.to_string()).unwrap_or_default();
    if loc.is_empty() {
        return Err("B站短链未返回跳转地址".into());
    }
    let joined = if loc.starts_with("http://") || loc.starts_with("https://") {
        loc
    } else if let Some(rest) = loc.strip_prefix("//") {
        format!("https://{}", rest)
    } else if loc.starts_with('/') {
        format!("https://live.bilibili.com{}", loc)
    } else {
        format!("https://live.bilibili.com/{}", loc)
    };
    let low = joined.to_ascii_lowercase();
    if !low.contains("live.bilibili.com/") {
        return Err("短链未指向B站直播间".into());
    }
    match parse_bili_input(&joined)? {
        BiliInput::RoomId(id) => Ok(id),
        BiliInput::Link(_) => Err("B站短链解析失败（重定向层数过多）".into()),
    }
}

pub fn fetch_room_by_input(agent: &ureq::Agent, buvid: &str, raw: &str) -> Result<LiveExtRoom, String> {
    match parse_bili_input(raw)? {
        BiliInput::RoomId(id) => fetch_room_detail(agent, buvid, &id),
        BiliInput::Link(url) => {
            let target = resolve_b23(agent, &url)?;
            fetch_room_detail(agent, buvid, &target)
        }
    }
}

fn room_from_list_item(it: &Value, fallback_live: bool) -> Option<LiveExtRoom> {
    let room_id = {
        let s = jstr(it, "roomid");
        if s.is_empty() { jstr(it, "room_id") } else { s }
    };
    if room_id.is_empty() || room_id == "0" {
        return None;
    }
    let status = if it.get("live_status").is_some() { jnum(it, "live_status") } else if fallback_live { 1 } else { 0 };
    let is_live = status == 1;
    let title = strip_html(&jstr(it, "title"));
    let nickname = strip_html(&jstr(it, "uname"));
    let face = {
        let a = jstr(it, "face");
        if a.is_empty() { jstr(it, "uface") } else { a }
    };
    let cover = {
        let uc = jstr(it, "user_cover");
        if uc.is_empty() { jstr(it, "cover") } else { uc }
    };
    let category = strip_html(&jstr(it, "areaName"));
    let category = if category.is_empty() { strip_html(&jstr(it, "cate_name")) } else { category };
    let hot = jnum(it, "online").max(0) as u64;
    let short_id = {
        let s = jstr(it, "short_id");
        if s == "0" { String::new() } else { s }
    };
    let uid = {
        let s = jstr(it, "uid");
        if s == "0" { String::new() } else { s }
    };
    Some(LiveExtRoom {
        platform: PLATFORM.to_string(),
        room_id,
        short_id,
        uid,
        nickname,
        title,
        avatar: normalize_image_url(&face),
        cover: normalize_image_url(&cover),
        online: 0,
        hot,
        category,
        is_live,
        tiers: Vec::new(),
    })
}

pub const RECOMMEND_PAGE_SIZE: usize = 30;

pub fn fetch_recommend_page(agent: &ureq::Agent, buvid: &str, page: u32) -> Result<crate::live_ext::ExtRoomPage, String> {
    let page = page.max(1);
    let url = format!(
        "https://api.live.bilibili.com/room/v1/room/get_user_recommend?page={}&page_size={}",
        page, RECOMMEND_PAGE_SIZE
    );
    let v = get_json(agent, &url, LIVE_REFERER, buvid)?;
    let arr = v.get("data").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let raw_count = arr.len();
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for it in arr.iter() {
        if let Some(r) = room_from_list_item(it, true) {
            if r.is_live && !seen.contains(&r.room_id) {
                seen.push(r.room_id.clone());
                out.push(r);
            }
        }
    }
    out.sort_by(|a, b| b.hot.cmp(&a.hot));
    let has_more = raw_count >= RECOMMEND_PAGE_SIZE && !out.is_empty();
    Ok(crate::live_ext::ExtRoomPage { items: out, has_more, raw_count })
}

pub fn fetch_recommend(agent: &ureq::Agent, buvid: &str) -> Result<Vec<LiveExtRoom>, String> {
    fetch_recommend_page(agent, buvid, 1).map(|p| p.items)
}

pub fn fetch_search(agent: &ureq::Agent, buvid: &str, keyword: &str) -> Result<Vec<LiveExtRoom>, String> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Err("请输入主播名、房间号或链接".into());
    }
    let url = format!(
        "https://api.bilibili.com/x/web-interface/search/type?search_type=live&keyword={}&page=1",
        url_encode(kw)
    );
    let v = get_json(agent, &url, "https://search.bilibili.com/", buvid)?;
    let arr = v.pointer("/data/result/live_room").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for it in arr.iter() {
        if let Some(r) = room_from_list_item(it, false) {
            if r.is_live && !seen.contains(&r.room_id) {
                seen.push(r.room_id.clone());
                out.push(r);
            }
        }
    }
    out.sort_by(|a, b| b.hot.cmp(&a.hot));
    Ok(out)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bili_stream_url_whitelist_cases() {
        let ok = [
            "https://d1--cn-gotcha204.bilivideo.com/live-bvc/1.flv?expires=1&sign=a",
            "https://cn-gotcha01.bilivideo.cn/live-bvc/2.flv",
            "https://tx-bj-live-comet-01.bilivideo.com/live-bvc/3.flv?x=1",
            "https://bilivideo.com/live.flv",
            "https://a.b.c.bilivideo.cn/live.flv",
        ];
        for u in ok {
            assert!(validate_bili_stream_url(u).is_ok(), "should allow {}", u);
        }
        let bad = [
            "http://d1--cn-gotcha204.bilivideo.com/live.flv",
            "https://bilivideo.com.evil.com/live.flv",
            "https://evilbilivideo.com/live.flv",
            "https://1.2.3.4/live.flv",
            "https://user@d1.bilivideo.com/live.flv",
            "https://d1.bilivideo.com:8443/live.flv",
            "https://example.com/live.flv",
            "https://d1.bilivideo.com\\@evil.com/live.flv",
        ];
        for u in bad {
            let mut n = 0;
            let r = validate_bili_stream_url(u);
            if r.is_err() {
                n += 1;
            }
            assert_eq!(n, 1, "should reject {}", u);
        }
        assert_eq!(validate_bili_stream_url("https://d1.bilivideo.com.evil.com/x").is_err(), true);
    }

    #[test]
    fn bili_input_parse_cases() {
        assert_eq!(parse_bili_input("10001").unwrap(), BiliInput::RoomId("10001".into()));
        assert_eq!(parse_bili_input("  https://live.bilibili.com/10001?spm=1 ").unwrap(), BiliInput::RoomId("10001".into()));
        assert_eq!(parse_bili_input("live.bilibili.com/blanc/10005").unwrap(), BiliInput::RoomId("10005".into()));
        assert_eq!(parse_bili_input("https://b23.tv/AbC123").unwrap(), BiliInput::Link("https://b23.tv/AbC123".into()));
        assert!(parse_bili_input("https://evil.com/live.bilibili.com/1").is_err());
        assert!(parse_bili_input("https://live.bilibili.com.evil.com/123").is_err());
        assert!(parse_bili_input("小小向南zz").is_err());
        assert!(parse_bili_input("").is_err());
    }

    #[test]
    fn bili_image_url_whitelist_and_normalize() {
        assert_eq!(normalize_image_url("//i2.hdslb.com/bfs/face/a.jpg"), "https://i0.hdslb.com/bfs/face/a.jpg");
        assert_eq!(normalize_image_url("https://i1.hdslb.com/bfs/face/b.jpg"), "https://i0.hdslb.com/bfs/face/b.jpg");
        assert_eq!(normalize_image_url("http://i0.hdslb.com/bfs/face/c.jpg"), "https://i0.hdslb.com/bfs/face/c.jpg");
        assert_eq!(normalize_image_url("https://i3.hdslb.com/bfs/face/d.jpg"), "");
        assert_eq!(normalize_image_url("https://evil.com/a.jpg"), "");
        assert_eq!(normalize_image_url("https://i0.hdslb.com@evil.com/a.jpg"), "");
        assert_eq!(normalize_image_url("https://i0.hdslb.com:8443/a.jpg"), "");
        assert_eq!(normalize_image_url("javascript:alert(1)"), "");
    }

    #[test]
    fn bili_strip_html_and_buvid() {
        assert_eq!(strip_html("<em class=\"keyword\">英雄联盟</em> &amp; 直播"), "英雄联盟 & 直播");
        let a = gen_buvid();
        let b = gen_buvid();
        assert!(valid_buvid(&a));
        assert_ne!(a, b);
        let dir = std::env::temp_dir().join(format!("rustreel-buvid-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p1 = load_or_create_buvid(&dir);
        let p2 = load_or_create_buvid(&dir);
        assert_eq!(p1, p2);
        assert!(valid_buvid(&p1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bili_quality_need_login_depends_on_account_state() {
        assert!(need_login_for_qn(10000, 250, false));
        assert!(need_login_for_qn(400, 250, false));
        assert!(!need_login_for_qn(250, 250, false));
        assert!(!need_login_for_qn(10000, 250, true));
        assert!(!need_login_for_qn(400, 400, true));
        assert!(!need_login_for_qn(250, 250, true));
    }

    #[test]
    fn bili_account_cookie_prefers_own_buvid() {
        let acc = "SESSDATA=s; buvid3=acc-buvid-placeholder-0001";
        assert_eq!(request_cookie_for("guest-buvid-placeholder-0002", Some(acc)), acc);
        let no_buvid = "SESSDATA=s; DedeUserID=1";
        let got = request_cookie_for("guest-buvid-placeholder-0002", Some(no_buvid));
        assert!(got.contains("SESSDATA=s"));
        assert!(got.contains("buvid3=guest-buvid-placeholder-0002"));
        assert_eq!(request_cookie_for("guest-buvid-placeholder-0002", None), "buvid3=guest-buvid-placeholder-0002");
    }

    #[test]
    fn bili_follow_page_parses_live_rows_only() {
        let v: Value = serde_json::from_str(r#"{"code":0,"data":{"totalPage":3,"list":[{"roomid":10002,"uid":100,"uname":"主播甲","title":"标题&amp;测试","face":"https://i1.hdslb.com/bfs/face/a.jpg","live_status":1,"text_small":"1.5万","room_cover":"https://i0.hdslb.com/bfs/cover/a.jpg","area_name_v2":"APEX英雄"},{"roomid":10003,"uid":101,"uname":"主播乙","title":"标题乙","face":"//i2.hdslb.com/bfs/face/b.jpg","live_status":0,"text_small":"2022","room_cover":"","area_name_v2":"科技"},{"roomid":10004,"uid":102,"uname":"主播丙","title":"标题丙","face":"https://evil.com/a.jpg","live_status":1,"text_small":"5.2万","room_cover":"","area_name_v2":""},{"roomid":0,"uid":103,"uname":"无效","title":"x","face":"","live_status":1,"text_small":"","room_cover":"","area_name_v2":""}]}}"#).unwrap();
        let (rooms, total) = parse_bili_follow_page(&v, 6);
        assert_eq!(total, 3);
        assert_eq!(rooms.len(), 2);
        assert_eq!(rooms[0].room_id, "10002");
        assert_eq!(rooms[0].nickname, "主播甲");
        assert_eq!(rooms[0].title, "标题&测试");
        assert_eq!(rooms[0].avatar, "https://i0.hdslb.com/bfs/face/a.jpg");
        assert_eq!(rooms[0].hot, 15000);
        assert_eq!(rooms[0].category, "APEX英雄");
        assert_eq!(rooms[1].room_id, "10004");
        assert_eq!(rooms[1].avatar, "");
        assert_eq!(rooms[1].hot, 52000);
    }

    #[test]
    fn bili_follow_auth_error_is_flagged() {
        assert!(follow_api_error(-101, "账号未登录").auth_expired);
        assert!(follow_api_error(0, "请先登录").auth_expired);
        assert!(!follow_api_error(-500, "服务器错误").auth_expired);
    }

    fn bili_playurl_with_codecs(codecs: Value) -> Value {
        serde_json::json!({
            "stream": [{
                "protocol_name": "http_stream",
                "format": [{
                    "format_name": "flv",
                    "codec": codecs
                }]
            }]
        })
    }

    fn bili_codec_entry(name: &str, qn: u32, base: &str, hosts: &[&str]) -> Value {
        let infos: Vec<Value> = hosts
            .iter()
            .map(|h| serde_json::json!({"host": h, "extra": "s=1"}))
            .collect();
        serde_json::json!({
            "codec_name": name,
            "current_qn": qn,
            "base_url": base,
            "url_info": infos
        })
    }

    #[test]
    fn bili_pick_stream_prefers_hevc_same_qn_same_protocol() {
        let playurl = bili_playurl_with_codecs(serde_json::json!([
            bili_codec_entry("avc", 250, "/avc.flv", &["https://a1.bilivideo.com", "https://a2.bilivideo.com"]),
            bili_codec_entry("hevc", 250, "/hevc.flv", &["https://h1.bilivideo.com", "https://h2.bilivideo.com"])
        ]));
        let picked = pick_bili_stream(&playurl, 10000, true).expect("pick");
        assert_eq!(picked.codec_name, "hevc");
        assert_eq!(
            picked.urls,
            vec![
                "https://h1.bilivideo.com/hevc.flv?s=1",
                "https://h2.bilivideo.com/hevc.flv?s=1"
            ]
        );
        assert_eq!(picked.fallback_urls, vec!["https://a1.bilivideo.com/avc.flv?s=1"]);
    }

    #[test]
    fn bili_pick_stream_uses_avc_without_hevc() {
        let playurl = bili_playurl_with_codecs(serde_json::json!([
            bili_codec_entry("avc", 250, "/avc.flv", &["https://a1.bilivideo.com", "https://a2.bilivideo.com"])
        ]));
        let picked = pick_bili_stream(&playurl, 10000, true).expect("pick");
        assert_eq!(picked.codec_name, "avc");
        assert_eq!(
            picked.urls,
            vec![
                "https://a1.bilivideo.com/avc.flv?s=1",
                "https://a2.bilivideo.com/avc.flv?s=1"
            ]
        );
        assert!(picked.fallback_urls.is_empty());
    }

    #[test]
    fn bili_pick_stream_keeps_selected_protocol_avc_when_hevc_is_elsewhere() {
        let playurl = serde_json::json!({
            "stream": [
                {
                    "protocol_name": "http_stream",
                    "format": [{
                        "format_name": "flv",
                        "codec": [bili_codec_entry("avc", 250, "/avc.flv", &["https://a1.bilivideo.com"])]
                    }]
                },
                {
                    "protocol_name": "http_hls",
                    "format": [{
                        "format_name": "ts",
                        "codec": [bili_codec_entry("hevc", 250, "/hevc.ts", &["https://h1.bilivideo.com"])]
                    }]
                }
            ]
        });
        let picked = pick_bili_stream(&playurl, 10000, true).expect("pick");
        assert_eq!(picked.codec_name, "avc");
        assert_eq!(picked.urls, vec!["https://a1.bilivideo.com/avc.flv?s=1"]);
        assert!(picked.fallback_urls.is_empty());
    }

    #[test]
    fn bili_pick_stream_without_hevc_hw_keeps_avc() {
        let playurl = bili_playurl_with_codecs(serde_json::json!([
            bili_codec_entry("avc", 250, "/avc.flv", &["https://a1.bilivideo.com", "https://a2.bilivideo.com"]),
            bili_codec_entry("hevc", 250, "/hevc.flv", &["https://h1.bilivideo.com", "https://h2.bilivideo.com"])
        ]));
        let picked = pick_bili_stream(&playurl, 10000, false).expect("pick");
        assert_eq!(picked.codec_name, "avc");
        assert_eq!(picked.urls[0], "https://a1.bilivideo.com/avc.flv?s=1");
        assert!(picked.fallback_urls.is_empty());
    }

    #[test]
    fn bili_pick_stream_skips_hevc_on_different_qn() {
        let playurl = bili_playurl_with_codecs(serde_json::json!([
            bili_codec_entry("avc", 250, "/avc.flv", &["https://a1.bilivideo.com"]),
            bili_codec_entry("hevc", 400, "/hevc.flv", &["https://h1.bilivideo.com"])
        ]));
        let picked = pick_bili_stream(&playurl, 10000, true).expect("pick");
        assert_eq!(picked.codec_name, "avc");
        assert_eq!(picked.urls, vec!["https://a1.bilivideo.com/avc.flv?s=1"]);
    }

}