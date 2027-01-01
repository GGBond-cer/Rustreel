use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const ACCOUNT_LABELS: [&str; 3] = ["抖音", "B站", "斗鱼"];

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const STORE_MAGIC: &[u8] = b"RUSTREEL-ACCOUNTS-DPAPI-1\n";
const BILI_GENERATE_URL: &str = "https://passport.bilibili.com/x/passport-login/web/qrcode/generate";
const BILI_POLL_URL: &str = "https://passport.bilibili.com/x/passport-login/web/qrcode/poll";
const BILI_NAV_URL: &str = "https://api.bilibili.com/x/web-interface/nav";
const DOUYU_GENERATE_URL: &str = "https://passport.douyu.com/scan/generateCode";
const DOUYU_AUTH_URL: &str = "https://passport.douyu.com/japi/scan/auth";
const DOUYU_SAFE_AUTH_URL: &str = "https://passport.douyu.com/lapi/passport/iframe/safeAuth";
const DOUYU_LOGIN_REFERER: &str = "https://passport.douyu.com/index/login?type=login&client_id=1";

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct StoredAccount {
    pub uid: String,
    pub nickname: String,
    pub avatar: String,
    pub last_login: String,
    pub cookie: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccountStore {
    #[serde(default)]
    pub bilibili: Option<StoredAccount>,
    #[serde(default)]
    pub douyu: Option<StoredAccount>,
    #[serde(default = "default_true")]
    pub expire_notify: bool,
    #[serde(default)]
    pub douyin_last_login: String,
    #[serde(default)]
    pub douyu_last_refresh: u64,
}

fn default_true() -> bool {
    true
}

impl Default for AccountStore {
    fn default() -> Self {
        AccountStore {
            bilibili: None,
            douyu: None,
            expire_notify: true,
            douyin_last_login: String::new(),
            douyu_last_refresh: 0,
        }
    }
}

pub fn store_path(state_dir: &Path) -> PathBuf {
    state_dir.join("accounts.json")
}

pub fn load_store(state_dir: &Path) -> AccountStore {
    let path = store_path(state_dir);
    let Ok(raw) = fs::read(&path) else { return AccountStore::default() };
    if !raw.starts_with(STORE_MAGIC) {
        return AccountStore::default();
    }
    let Ok(plain) = crate::login::dpapi_unprotect(&raw[STORE_MAGIC.len()..]) else { return AccountStore::default() };
    serde_json::from_slice::<AccountStore>(&plain).unwrap_or_default()
}

pub fn save_store(state_dir: &Path, store: &AccountStore) -> Result<(), String> {
    let Ok(plain) = serde_json::to_vec(store).map_err(|e| e.to_string()) else { return Err("encode accounts failed".into()) };
    let cipher = crate::login::dpapi_protect(&plain)?;
    let mut blob = Vec::with_capacity(STORE_MAGIC.len() + cipher.len());
    blob.extend_from_slice(STORE_MAGIC);
    blob.extend_from_slice(&cipher);
    fs::create_dir_all(state_dir).map_err(|e| e.to_string())?;
    let path = store_path(state_dir);
    let tmp = state_dir.join(format!("accounts.json.{}.tmp", std::process::id()));
    fs::write(&tmp, &blob).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn today_string() -> String {
    let secs = now_unix() + 8 * 3600;
    let days = (secs / 86400) as i64;
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    format!("{:04}-{:02}-{:02}", y, m, d)
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .user_agent(UA)
        .timeout_connect(Duration::from_secs(12))
        .timeout(Duration::from_secs(20))
        .redirects(0)
        .build()
}

fn set_cookie_headers(resp: &ureq::Response) -> Vec<String> {
    resp.all("set-cookie").into_iter().map(|s| s.to_string()).collect()
}

fn resp_json(resp: ureq::Response) -> Result<serde_json::Value, String> {
    let s = resp.into_string().map_err(|e| e.to_string())?;
    serde_json::from_str(&s).map_err(|e| format!("JSON 解析失败：{}", e))
}

pub fn parse_cookie_header(cookie: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some(eq) = part.find('=') {
            let k = part[..eq].trim();
            let v = part[eq + 1..].trim();
            if !k.is_empty() && !v.is_empty() {
                out.push((k.to_string(), v.to_string()));
            }
        }
    }
    out
}

pub fn cookie_value(cookie: &str, key: &str) -> String {
    parse_cookie_header(cookie)
        .into_iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
        .unwrap_or_default()
}

pub fn merge_set_cookies(current: &str, headers: &[String], allowed: &[&str]) -> String {
    let mut pairs = parse_cookie_header(current);
    for h in headers {
        let first = h.split(';').next().unwrap_or("").trim();
        if let Some(eq) = first.find('=') {
            let k = first[..eq].trim();
            let v = first[eq + 1..].trim();
            if !k.is_empty() && !v.is_empty() && (allowed.is_empty() || allowed.contains(&k)) {
                pairs.retain(|(pk, _)| pk != k);
                pairs.push((k.to_string(), v.to_string()));
            }
        }
    }
    pairs
        .into_iter()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Clone, Debug)]
pub struct QrChallenge {
    pub code: String,
    pub url: String,
    pub expires_in: u64,
    pub cookie: String,
}

#[derive(Clone, Debug)]
pub enum QrPoll {
    Waiting,
    Scanned,
    Expired(String),
    Success(StoredAccount),
    SavedExpired(StoredAccount, String),
}

pub fn bili_generate() -> Result<QrChallenge, String> {
    let resp = agent()
        .get(BILI_GENERATE_URL)
        .set("Referer", "https://passport.bilibili.com/")
        .call()
        .map_err(|e| format!("B站二维码请求失败：{}", e))?;
    let v: serde_json::Value = resp_json(resp)?;
    if v.get("code").and_then(|x| x.as_i64()) != Some(0) {
        return Err(format!("B站二维码生成失败：{}", v.get("message").and_then(|x| x.as_str()).unwrap_or("未知错误")));
    }
    let data = v.get("data").ok_or("B站二维码响应缺少 data")?;
    let code = data.get("qrcode_key").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let url = data.get("url").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if code.is_empty() || url.is_empty() {
        return Err("B站二维码响应不完整".into());
    }
    Ok(QrChallenge { code, url, expires_in: 180, cookie: String::new() })
}

pub fn bili_poll(qrcode_key: &str) -> Result<QrPoll, String> {
    let resp = agent()
        .get(&format!("{}?qrcode_key={}&source=main-fe-header", BILI_POLL_URL, qrcode_key))
        .set("Referer", "https://passport.bilibili.com/")
        .call()
        .map_err(|e| format!("B站扫码轮询失败：{}", e))?;
    let cookies = set_cookie_headers(&resp);
    let v: serde_json::Value = resp_json(resp)?;
    let outer = v.get("code").and_then(|x| x.as_i64()).unwrap_or(-1);
    if outer != 0 {
        return Err(format!("B站轮询失败：{}", v.get("message").and_then(|x| x.as_str()).unwrap_or("未知错误")));
    }
    let data = v.get("data").unwrap_or(&serde_json::Value::Null);
    let inner = data.get("code").and_then(|x| x.as_i64()).unwrap_or(-1);
    match inner {
        86101 => Ok(QrPoll::Waiting),
        86090 => Ok(QrPoll::Scanned),
        86038 => Ok(QrPoll::Expired("二维码已过期".into())),
        0 => {
            let mut cookie = merge_set_cookies("", &cookies, &[]);
            if cookie_value(&cookie, "SESSDATA").is_empty() {
                return Err("B站登录成功但未返回 SESSDATA".into());
            }
            let url = data.get("url").and_then(|x| x.as_str()).unwrap_or("");
            for key in ["DedeUserID", "DedeUserID__ckMd5"] {
                if cookie_value(&cookie, key).is_empty() {
                    if let Some(v) = query_param(url, key) {
                        cookie = merge_set_cookies(&cookie, &[format!("{}={}", key, v)], &[]);
                    }
                }
            }
            let profile = bili_profile(&cookie)?;
            if !profile.set_cookies.is_empty() {
                cookie = merge_set_cookies(&cookie, &profile.set_cookies, &[]);
            }
            Ok(QrPoll::Success(StoredAccount {
                uid: profile.uid,
                nickname: profile.nickname,
                avatar: profile.avatar,
                last_login: today_string(),
                cookie,
            }))
        }
        _ => Err(format!("B站扫码状态异常：{}", inner)),
    }
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split('?').nth(1)?;
    for part in q.split('&') {
        let mut it = part.splitn(2, '=');
        if it.next() == Some(key) {
            return it.next().map(|s| s.to_string());
        }
    }
    None
}

struct BiliProfile {
    uid: String,
    nickname: String,
    avatar: String,
    set_cookies: Vec<String>,
}

fn bili_profile(cookie: &str) -> Result<BiliProfile, String> {
    let resp = agent()
        .get(BILI_NAV_URL)
        .set("Referer", "https://www.bilibili.com/")
        .set("Cookie", cookie)
        .call()
        .map_err(|e| format!("B站账号信息请求失败：{}", e))?;
    let set_cookies = set_cookie_headers(&resp);
    let v: serde_json::Value = resp_json(resp)?;
    if v.get("code").and_then(|x| x.as_i64()) != Some(0)
        || v.pointer("/data/isLogin").and_then(|x| x.as_bool()) != Some(true)
    {
        return Err("B站登录态已过期".into());
    }
    let data = v.get("data").unwrap_or(&serde_json::Value::Null);
    let uname = data.get("uname").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let face_raw = data.get("face").and_then(|x| x.as_str()).unwrap_or("");
    let face = crate::live_ext::bilibili::normalize_image_url(face_raw);
    let mid = data.get("mid").and_then(|x| x.as_u64()).map(|n| n.to_string())
        .unwrap_or_else(|| cookie_value(cookie, "DedeUserID"));
    if uname.is_empty() || mid.is_empty() {
        return Err("B站账号信息不完整".into());
    }
    Ok(BiliProfile { uid: mid, nickname: uname, avatar: face, set_cookies })
}

pub fn bili_check(account: &StoredAccount) -> Result<StoredAccount, String> {
    let profile = bili_profile(&account.cookie)?;
    let mut next = account.clone();
    if !profile.uid.is_empty() { next.uid = profile.uid; }
    if !profile.nickname.is_empty() { next.nickname = profile.nickname; }
    if !profile.avatar.is_empty() { next.avatar = profile.avatar; }
    if !profile.set_cookies.is_empty() {
        next.cookie = merge_set_cookies(&next.cookie, &profile.set_cookies, &[]);
    }
    Ok(next)
}

fn random_device_id() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 31];
    let _ = rng.fill(&mut bytes);
    let mut s = String::from("b");
    for b in bytes {
        s.push(ALPHABET[(b as usize) % ALPHABET.len()] as char);
    }
    s
}

pub fn douyu_generate() -> Result<QrChallenge, String> {
    let device_id = random_device_id();
    let cookie = format!("dy_did={}; acf_did={}; game_did={}", device_id, device_id, device_id);
    let resp = agent()
        .post(DOUYU_GENERATE_URL)
        .set("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
        .set("X-Requested-With", "XMLHttpRequest")
        .set("Referer", DOUYU_LOGIN_REFERER)
        .set("Cookie", &cookie)
        .send_string("client_id=1&isMultiAccount=0")
        .map_err(|e| format!("斗鱼二维码请求失败：{}", e))?;
    let v: serde_json::Value = resp_json(resp)?;
    if v.get("error").and_then(|x| x.as_i64()) != Some(0) {
        return Err(format!("斗鱼二维码生成失败：{}", v.get("msg").and_then(|x| x.as_str()).unwrap_or("未知错误")));
    }
    let data = v.get("data").ok_or("斗鱼二维码响应缺少 data")?;
    let code = data.get("code").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let url = data.get("url").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let expire = data.get("expire").and_then(|x| x.as_u64()).unwrap_or(180).clamp(60, 300);
    if code.is_empty() || url.is_empty() {
        return Err("斗鱼二维码响应不完整".into());
    }
    Ok(QrChallenge { code, url, expires_in: expire, cookie })
}

pub fn douyu_poll(code: &str, current_cookie: &str) -> Result<QrPoll, String> {
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let resp = agent()
        .get(&format!("{}?time={}&code={}", DOUYU_AUTH_URL, ts, code))
        .set("X-Requested-With", "XMLHttpRequest")
        .set("Referer", DOUYU_LOGIN_REFERER)
        .set("Cookie", current_cookie)
        .call()
        .map_err(|e| format!("斗鱼扫码轮询失败：{}", e))?;
    let cookies = set_cookie_headers(&resp);
    let v: serde_json::Value = resp_json(resp)?;
    let err = v.get("error").and_then(|x| x.as_i64()).unwrap_or(-1);
    match err {
        -2 => Ok(QrPoll::Waiting),
        1 => Ok(QrPoll::Scanned),
        -3 | 2 => Ok(QrPoll::Expired("二维码已过期".into())),
        -4 | -1 => Ok(QrPoll::Expired("二维码已取消".into())),
        0 => {
            let passport = merge_set_cookies(current_cookie, &cookies, &[]);
            if cookie_value(&passport, "LTP0").is_empty() {
                return Err("斗鱼扫码成功但未返回 LTP0".into());
            }
            let login_url = v.pointer("/data/url").and_then(|x| x.as_str()).unwrap_or("").replace("&amp;", "&");
            if !login_url.starts_with("https://www.douyu.com/api/passport/login") {
                return Err("斗鱼扫码未返回有效主站登录地址".into());
            }
            let sep = if login_url.contains('?') { '&' } else { '?' };
            let url = format!("{}{}callback=appClient_json_callback&_={}", login_url, sep, ts);
            let resp2 = agent()
                .get(&url)
                .set("Referer", "https://www.douyu.com/")
                .set("Cookie", &passport)
                .call()
                .map_err(|e| format!("斗鱼主站登录失败：{}", e))?;
            let main_cookies = set_cookie_headers(&resp2);
            let allowed = ["acf_uid", "acf_auth", "acf_stk", "acf_ltkid", "acf_username", "acf_biz", "acf_ct", "dy_auth"];
            let merged_main = merge_set_cookies("", &main_cookies, &allowed);
            for req in ["acf_uid", "acf_auth", "acf_stk", "acf_ltkid", "acf_biz", "acf_ct"] {
                if cookie_value(&merged_main, req).is_empty() {
                    return Err(format!("斗鱼主站登录缺少字段：{}", req));
                }
            }
            let full_cookie = merge_set_cookies(&passport, &main_cookies, &allowed);
            let uid = cookie_value(&full_cookie, "acf_uid");
            let nickname = percent_decode(&cookie_value(&full_cookie, "acf_username"));
            let nickname = if nickname.is_empty() { format!("斗鱼用户{}", uid.chars().take(4).collect::<String>()) } else { nickname };
            let avatar = format!("https://apic.douyucdn.cn/avatar.php?uid={}&size=middle", uid);
            let account = StoredAccount {
                uid,
                nickname,
                avatar,
                last_login: today_string(),
                cookie: full_cookie,
            };
            let refreshed = douyu_refresh(&account);
            Ok(douyu_poll_after_refresh(account, refreshed))
        }
        other => Err(format!("斗鱼扫码状态异常：{}", other)),
    }
}

fn douyu_poll_after_refresh(account: StoredAccount, refreshed: Result<StoredAccount, String>) -> QrPoll {
    match refreshed {
        Ok(account) => QrPoll::Success(account),
        Err(e) => QrPoll::SavedExpired(account, douyu_refresh_error_category(&e)),
    }
}

pub fn douyu_refresh_error_category(err: &str) -> String {
    if err.contains("缺少 dy_did 或 LTP0") {
        return "missing_credential".into();
    }
    if err.contains("跳转地址无效") {
        return "unsafe_redirect".into();
    }
    if let Some(pos) = err.find("HTTP ") {
        let digits: String = err[pos + 5..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            return format!("http_{}", digits);
        }
    }
    if err.contains("换票") {
        return "ticket_exchange".into();
    }
    if err.contains("未返回可用登录字段") {
        return "login_fields_missing".into();
    }
    if err.contains("网络") || err.contains("连接") || err.contains("超时") {
        return "network".into();
    }
    if err.contains("解析") || err.contains("缺少 data") {
        return "protocol".into();
    }
    if err.contains("续期请求失败") {
        return "refresh_request".into();
    }
    "other".into()
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let h = (b[i + 1] as char).to_digit(16);
            let l = (b[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (h, l) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        if b[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(b[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn douyu_exchange_url_kind(url: &str) -> Option<bool> {
    let u = url.trim();
    let rest = u.strip_prefix("https://")?;
    if rest.contains('#') {
        return None;
    }
    let (auth, tail) = rest.split_once('/')?;
    if auth.is_empty() || auth.contains('@') || auth.contains(':') {
        return None;
    }
    let path = tail.split(['?', '#']).next().unwrap_or("");
    if auth == "passport.douyu.com" && path == "lapi/passport/iframe/safeAuth" {
        Some(false)
    } else if (auth == "www.douyu.com" || auth == "douyu.com") && path == "api/passport/login" {
        Some(true)
    } else {
        None
    }
}

fn douyu_cookie_pairs(cookie: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for part in cookie.split(';').map(str::trim).filter(|p| !p.is_empty()) {
        if let Some((k, v)) = part.split_once('=') {
            let k = k.trim();
            if !k.is_empty() {
                out.retain(|(pk, _)| pk != k);
                out.push((k.to_string(), v.trim().to_string()));
            }
        }
    }
    out
}

fn douyu_pairs_set(pairs: &mut Vec<(String, String)>, name: &str, value: &str) {
    pairs.retain(|(k, _)| k != name);
    if !value.is_empty() {
        pairs.push((name.to_string(), value.to_string()));
    }
}

fn douyu_cookie_header(pairs: &[(String, String)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", k, v)).collect::<Vec<_>>().join("; ")
}

fn douyu_collect_refresh_cookies(
    headers: &[String],
    is_web: bool,
    passport: &mut Vec<(String, String)>,
    fresh: &mut Vec<(String, String)>,
) {
    for raw in headers {
        let mut segs = raw.split(';');
        let Some(first) = segs.next() else { continue };
        let Some((name, value)) = first.split_once('=') else { continue };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() {
            continue;
        }
        let mut keep = true;
        let mut drop = value.is_empty();
        for attr in segs {
            let attr = attr.trim();
            let Some((ak, av)) = attr.split_once('=') else { continue };
            let ak = ak.trim().to_ascii_lowercase();
            let av = av.trim();
            if ak == "path" {
                if av != "/" {
                    keep = false;
                }
            } else if ak == "domain" {
                let d = av.trim_start_matches('.').to_ascii_lowercase();
                let ok = if is_web {
                    d.is_empty() || d == "douyu.com" || d == "www.douyu.com"
                } else {
                    d.is_empty() || d == "douyu.com" || d == "passport.douyu.com"
                };
                if !ok {
                    keep = false;
                }
            } else if ak == "max-age" {
                if av.parse::<i64>().map(|v| v <= 0).unwrap_or(false) {
                    drop = true;
                }
            }
        }
        if !keep {
            continue;
        }
        if !is_web {
            if matches!(name, "LTP0" | "dy_did") {
                douyu_pairs_set(passport, name, if drop { "" } else { value });
            }
        } else if name.starts_with("acf_") || matches!(name, "dy_auth" | "dy_did") {
            douyu_pairs_set(fresh, name, if drop { "" } else { value });
        }
    }
}

pub fn douyu_refresh(account: &StoredAccount) -> Result<StoredAccount, String> {
    let dy_did = cookie_value(&account.cookie, "dy_did");
    let ltp0 = cookie_value(&account.cookie, "LTP0");
    if dy_did.is_empty() || ltp0.is_empty() {
        return Err("斗鱼续期缺少 dy_did 或 LTP0".into());
    }
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let mut passport = vec![("LTP0".to_string(), ltp0.clone()), ("dy_did".to_string(), dy_did.clone())];
    let mut fresh: Vec<(String, String)> = Vec::new();
    let mut url = format!("{}?client_id=1&t={}&_={}&callback=cb", DOUYU_SAFE_AUTH_URL, ts, ts);
    let mut final_status = 0u16;
    for hop in 0..8 {
        let is_web = douyu_exchange_url_kind(&url).ok_or("斗鱼续期跳转地址无效")?;
        let mut req_cookies = passport.clone();
        if is_web {
            for (k, v) in &fresh {
                if k != "dy_did" {
                    douyu_pairs_set(&mut req_cookies, k, v);
                }
            }
        }
        let cookie_header = douyu_cookie_header(&req_cookies);
        let resp = agent()
            .get(&url)
            .set("Referer", "https://www.douyu.com/")
            .set("Origin", "https://www.douyu.com")
            .set("Cookie", &cookie_header)
            .call()
            .map_err(|e| {
                if hop == 0 {
                    format!("斗鱼续期请求失败：{}", e)
                } else {
                    format!("斗鱼续期换票失败：{}", e)
                }
            })?;
        let cookies = set_cookie_headers(&resp);
        douyu_collect_refresh_cookies(&cookies, is_web, &mut passport, &mut fresh);
        let status = resp.status();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let next = resp
                .header("location")
                .and_then(douyu_refresh_next_url)
                .ok_or("斗鱼续期跳转地址无效")?;
            if douyu_exchange_url_kind(&next).is_none() {
                return Err("斗鱼续期跳转地址无效".into());
            }
            url = next;
            final_status = status;
            continue;
        }
        if status != 200 {
            return Err(if hop == 0 {
                format!("斗鱼续期请求失败（HTTP {}）", status)
            } else {
                format!("斗鱼续期换票失败（HTTP {}）", status)
            });
        }
        final_status = 200;
        break;
    }
    if final_status != 200 {
        return Err("斗鱼续期跳转过多".into());
    }
    for req in ["acf_uid", "acf_auth", "acf_stk", "acf_ltkid", "acf_biz", "acf_ct"] {
        if fresh.iter().all(|(k, v)| k != req || v.is_empty()) {
            return Err("斗鱼续期未返回可用登录字段".into());
        }
    }
    if !account.uid.trim().is_empty() {
        let uid = fresh
            .iter()
            .find(|(k, _)| k == "acf_uid")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        if uid != account.uid.trim() {
            return Err("斗鱼续期返回账号与当前账号不一致".into());
        }
    }
    let mut next_cookie = douyu_cookie_pairs(&account.cookie);
    let new_ltp0 = passport.iter().find(|(k, _)| k == "LTP0").map(|(_, v)| v.clone()).unwrap_or_default();
    if !new_ltp0.is_empty() {
        douyu_pairs_set(&mut next_cookie, "LTP0", &new_ltp0);
    }
    for (k, v) in &fresh {
        if matches!(k.as_str(), "dy_did" | "acf_did" | "acf_devid") {
            continue;
        }
        douyu_pairs_set(&mut next_cookie, k, v);
    }
    for req in ["acf_uid", "acf_auth", "acf_stk", "acf_ltkid", "acf_biz", "acf_ct"] {
        if next_cookie.iter().all(|(k, v)| k != req || v.is_empty()) {
            return Err("斗鱼续期未返回可用登录字段".into());
        }
    }
    let mut next = account.clone();
    next.cookie = douyu_cookie_header(&next_cookie);
    next.last_login = account.last_login.clone();
    Ok(next)
}

fn douyu_refresh_next_url(location: &str) -> Option<String> {
    let loc = location.trim();
    const WEB_PREFIX: &str = "https://www.douyu.com/api/passport/login";
    const ROOT_PREFIX: &str = "https://douyu.com/api/passport/login";
    const PATH_PREFIX: &str = "/api/passport/login";
    if loc.starts_with(WEB_PREFIX) || loc.starts_with(ROOT_PREFIX) {
        return Some(loc.to_string());
    }
    if loc.starts_with(PATH_PREFIX) {
        return Some(format!("https://www.douyu.com{}", loc));
    }
    if let Some(rest) = loc.strip_prefix("//") {
        if rest.starts_with("www.douyu.com/api/passport/login") || rest.starts_with("douyu.com/api/passport/login") {
            return Some(format!("https:{}", loc));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_merges_cookie_headers() {
        let c = merge_set_cookies("a=1; b=2", &["b=3; Path=/; HttpOnly".into(), "c=4; Path=/".into()], &["b", "c"]);
        assert_eq!(cookie_value(&c, "a"), "1");
        assert_eq!(cookie_value(&c, "b"), "3");
        assert_eq!(cookie_value(&c, "c"), "4");
    }

    #[test]
    fn percent_decode_chinese_name() {
        assert_eq!(percent_decode("%E6%B5%8B%E8%AF%95"), "测试");
    }

    #[test]
    fn douyu_login_saves_account_when_pre_save_refresh_fails() {
        let account = StoredAccount {
            uid: "1".into(),
            nickname: "n".into(),
            avatar: String::new(),
            last_login: "2026-12-31".into(),
            cookie: "dy_did=dev; LTP0=passport; acf_auth=auth; acf_uid=1".into(),
        };
        match douyu_poll_after_refresh(account.clone(), Err("斗鱼续期换票失败（HTTP 403）".into())) {
            QrPoll::SavedExpired(saved, reason) => {
                assert_eq!(saved.uid, account.uid);
                assert_eq!(saved.cookie, account.cookie);
                assert_eq!(reason, "http_403");
            }
            other => panic!("unexpected poll result: {:?}", other),
        }
        match douyu_poll_after_refresh(account.clone(), Ok(account.clone())) {
            QrPoll::Success(saved) => assert_eq!(saved.cookie, account.cookie),
            other => panic!("unexpected poll result: {:?}", other),
        }
        assert_eq!(douyu_refresh_error_category("斗鱼续期缺少 dy_did 或 LTP0"), "missing_credential");
        assert_eq!(douyu_refresh_error_category("斗鱼续期未返回可用登录字段"), "login_fields_missing");
        assert_eq!(douyu_refresh_error_category("斗鱼续期跳转地址无效"), "unsafe_redirect");
        assert_eq!(douyu_refresh_error_category("斗鱼续期请求失败：连接超时"), "network");
        assert_eq!(douyu_refresh_error_category("斗鱼续期换票失败：连接超时"), "ticket_exchange");
    }

    #[test]
    fn douyu_refresh_cookie_collector_keeps_root_domain_cookies_and_exchange_urls() {
        assert_eq!(douyu_exchange_url_kind("https://passport.douyu.com/lapi/passport/iframe/safeAuth?client_id=1"), Some(false));
        assert_eq!(douyu_exchange_url_kind("https://www.douyu.com/api/passport/login?ticket=abc"), Some(true));
        assert_eq!(douyu_exchange_url_kind("https://douyu.com/api/passport/login?ticket=abc"), Some(true));
        assert_eq!(douyu_exchange_url_kind("https://www.douyu.com/member/login"), None);
        assert_eq!(douyu_exchange_url_kind("http://www.douyu.com/api/passport/login"), None);
        assert_eq!(douyu_exchange_url_kind("https://evil.example/api/passport/login"), None);
        let mut passport = vec![("LTP0".to_string(), "old".to_string()), ("dy_did".to_string(), "dev".to_string())];
        let mut fresh: Vec<(String, String)> = Vec::new();
        douyu_collect_refresh_cookies(
            &[
                "acf_auth=bad; Path=/api; Domain=.douyu.com".to_string(),
                "acf_auth=good; Path=/; Domain=.douyu.com".to_string(),
                "acf_stk=stk; Path=/".to_string(),
                "other=1; Path=/".to_string(),
                "dy_did=dev2; Path=/".to_string(),
            ],
            true,
            &mut passport,
            &mut fresh,
        );
        assert_eq!(fresh.iter().find(|(k, _)| k == "acf_auth").map(|(_, v)| v.as_str()), Some("good"));
        assert_eq!(fresh.iter().find(|(k, _)| k == "acf_stk").map(|(_, v)| v.as_str()), Some("stk"));
        assert!(fresh.iter().all(|(k, _)| k != "other"));
        assert_eq!(fresh.iter().find(|(k, _)| k == "dy_did").map(|(_, v)| v.as_str()), Some("dev2"));
        douyu_collect_refresh_cookies(
            &["LTP0=new; Path=/; Domain=.douyu.com".to_string(), "acf_auth=nope; Path=/".to_string()],
            false,
            &mut passport,
            &mut fresh,
        );
        assert_eq!(passport.iter().find(|(k, _)| k == "LTP0").map(|(_, v)| v.as_str()), Some("new"));
        assert_eq!(passport.iter().find(|(k, _)| k == "dy_did").map(|(_, v)| v.as_str()), Some("dev"));
    }

    #[test]
    fn douyu_refresh_accepts_only_login_exchange_redirects() {
        assert_eq!(
            douyu_refresh_next_url("/api/passport/login?ticket=abc").as_deref(),
            Some("https://www.douyu.com/api/passport/login?ticket=abc")
        );
        assert_eq!(
            douyu_refresh_next_url("https://www.douyu.com/api/passport/login?ticket=abc").as_deref(),
            Some("https://www.douyu.com/api/passport/login?ticket=abc")
        );
        assert_eq!(
            douyu_refresh_next_url("https://douyu.com/api/passport/login?ticket=abc").as_deref(),
            Some("https://douyu.com/api/passport/login?ticket=abc")
        );
        assert_eq!(
            douyu_refresh_next_url("//www.douyu.com/api/passport/login?ticket=abc").as_deref(),
            Some("https://www.douyu.com/api/passport/login?ticket=abc")
        );
        assert_eq!(
            douyu_refresh_next_url("//douyu.com/api/passport/login?ticket=abc").as_deref(),
            Some("https://douyu.com/api/passport/login?ticket=abc")
        );
        assert_eq!(douyu_refresh_next_url("https://evil.example/api/passport/login"), None);
        assert_eq!(douyu_refresh_next_url("https://www.douyu.com/member/login"), None);
        assert_eq!(douyu_refresh_next_url("http://www.douyu.com/api/passport/login"), None);
    }

    #[test]
    fn legacy_store_with_auto_restore_field_loads_and_new_store_omits_it() {
        let legacy = r#"{"bilibili":null,"douyu":null,"auto_restore_login":false,"expire_notify":false,"douyin_last_login":"","douyu_last_refresh":0}"#;
        let parsed: AccountStore = serde_json::from_str(legacy).expect("legacy accounts json parses");
        assert!(!parsed.expire_notify);
        let encoded = serde_json::to_string(&AccountStore::default()).expect("serialize store");
        assert!(!encoded.contains("auto_restore_login"));
        assert!(encoded.contains("expire_notify"));
    }

    #[test]
    #[ignore]
    fn net_qr_challenges() {
        let b = bili_generate().expect("bili generate");
        assert!(b.url.starts_with("http"), "bili url={}", b.url);
        match bili_poll(&b.code).expect("bili poll") {
            QrPoll::Waiting | QrPoll::Scanned => {}
            other => panic!("unexpected bili poll state: {:?}", other),
        }
        let d = douyu_generate().expect("douyu generate");
        assert!(d.url.starts_with("http"), "douyu url={}", d.url);
        match douyu_poll(&d.code, &d.cookie).expect("douyu poll") {
            QrPoll::Waiting | QrPoll::Scanned => {}
            other => panic!("unexpected douyu poll state: {:?}", other),
        }
        let bad = StoredAccount { uid: "1".into(), nickname: "x".into(), avatar: String::new(), last_login: String::new(), cookie: "dy_did=abc; LTP0=bad".into() };
        assert!(douyu_refresh(&bad).is_err());
    }
}
