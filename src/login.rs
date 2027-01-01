//! 登录会话持久化（Windows DPAPI，当前用户范围）与用户资料读取。
//!
//! 登录交互由 `weblogin.rs` 的 WebView2 官方登录页完成：扫码、刷新、二次验证都在
//! `www.douyin.com` 官方页面内进行，不再发送任何 passport HTTP 请求。本模块只负责：
//!   - 把 WebView2 Cookie 管理读出的官方 Cookie 以 DPAPI 密文写入 `login.json`
//!   - 启动时解密恢复；检测到旧明文/旧版格式直接删除，绝不迁移明文
//!   - 退出登录删除文件（由 shell 调用 `clear_saved_session`）
//!   - 用已登录 Cookie 读取个人资料（昵称/头像/抖音号/uid）
//! 会话 cookie 值永不写入日志或报告。

use serde_json::Value;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36 Edg/159.0.0.0";
const PROFILE_PATH: &str = "/aweme/v1/web/user/profile/self/";

pub fn now_s() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}


#[derive(Clone, Debug)]
pub struct LoginSession {
    pub cookies: Vec<(String, String)>,
    pub nickname: String,
    pub avatar_url: String,
    pub unique_id: String,
    pub uid: String,
    pub saved_unix: i64,
}

impl LoginSession {
    pub fn cookie_header(&self) -> String {
        cookie_header(&self.cookies)
    }

    pub fn has_session_cookie(&self) -> bool {
        has_session_cookie(&self.cookies)
    }

    pub fn to_json(&self) -> String {
        let cookies: Vec<Value> = self.cookies.iter().map(|(k, v)| serde_json::json!({"name": k, "value": v})).collect();
        serde_json::json!({
            "cookies": cookies,
            "nickname": self.nickname,
            "avatar_url": self.avatar_url,
            "unique_id": self.unique_id,
            "uid": self.uid,
            "saved_unix": self.saved_unix,
        })
        .to_string()
    }

    pub fn from_json(s: &str) -> Option<Self> {
        let v: Value = serde_json::from_str(s).ok()?;
        let mut cookies = Vec::new();
        if let Some(arr) = v.get("cookies").and_then(|x| x.as_array()) {
            for c in arr {
                let k = c.get("name").and_then(|x| x.as_str()).unwrap_or("");
                let val = c.get("value").and_then(|x| x.as_str()).unwrap_or("");
                if !k.is_empty() && !val.is_empty() {
                    cookies.push((k.to_string(), val.to_string()));
                }
            }
        }
        if cookies.is_empty() {
            return None;
        }
        Some(LoginSession {
            cookies,
            nickname: v.get("nickname").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            avatar_url: crate::imgcache::canonical_avatar_url(v.get("avatar_url").and_then(|x| x.as_str()).unwrap_or("")),
            unique_id: v.get("unique_id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            uid: v.get("uid").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            saved_unix: v.get("saved_unix").and_then(|x| x.as_i64()).unwrap_or(0),
        })
    }
}

pub fn cookie_header(cookies: &[(String, String)]) -> String {
    let mut s = String::new();
    for (k, v) in cookies {
        if k.is_empty() || v.is_empty() {
            continue;
        }
        if !s.is_empty() {
            s.push_str("; ");
        }
        s.push_str(k);
        s.push('=');
        s.push_str(v);
    }
    s
}

/// WebView2 snapshots carry 60+ cookies (>6 KB); gateways cap header size and truncate everything
/// after ~4 KB — including `sessionid`. Keep the auth-critical subset for native HTTP calls.
pub fn compact_cookie_header(cookies: &[(String, String)]) -> String {
    let full = cookie_header(cookies);
    if full.len() <= 3200 {
        return full;
    }
    const KEEP: &[&str] = &[
        "sessionid", "sessionid_ss", "sid_tt", "sid_guard", "uid_tt", "uid_tt_ss",
        "sid_ucp_v1", "ssid_ucp_v1", "session_tlb_tag", "passport_csrf_token",
        "passport_csrf_token_default", "ttwid", "s_v_web_id", "msToken", "UIFID",
        "UIFID_TEMP", "x-web-secsdk-uid", "_bd_ticket_crypt_cookie",
        "bd_ticket_guard_cookie", "bd_ticket_guard_consumer_version",
        "bd_ticket_guard_core_version", "bd_ticket_guard_generate_ticket_time",
        "bd_ticket_guard_pubKey", "bd_ticket_guard_regenerate_keys_time",
        "bd_ticket_guard_ticket", "bd_ticket_guard_tssign", "bd_ticket_guard_ticket_crypt_cookie",
        "IsDouyinActive", "login_time", "__ac_nonce", "__ac_signature", "n_mh",
    ];
    let mut parts = Vec::new();
    for k in KEEP {
        if let Some((_, v)) = cookies.iter().find(|(ck, v)| ck == k && !v.is_empty()) {
            parts.push(format!("{}={}", k, v));
        }
    }
    if parts.is_empty() { full } else { parts.join("; ") }
}

pub fn has_session_cookie(cookies: &[(String, String)]) -> bool {
    cookies.iter().any(|(k, v)| {
        !v.is_empty() && (k == "sessionid" || k == "sessionid_ss" || k == "sid_tt")
    })
}

pub fn merge_set_cookie_headers(cookies: &mut Vec<(String, String)>, headers: &[String]) -> usize {
    let mut changed = 0usize;
    for raw in headers {
        let mut segs = raw.split(';');
        let Some(first) = segs.next() else { continue };
        let Some((name, value)) = first.trim().split_once('=') else { continue };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() {
            continue;
        }
        let mut delete = value.is_empty();
        for a in segs {
            let lower = a.trim().to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("max-age=") {
                if rest.trim().parse::<i64>().map(|n| n <= 0).unwrap_or(false) {
                    delete = true;
                }
            } else if lower.starts_with("expires=") && (lower.contains("1970") || lower.contains("1969")) {
                delete = true;
            }
        }
        if delete {
            if let Some(pos) = cookies.iter().position(|(k, _)| k == name) {
                cookies.remove(pos);
                changed += 1;
            }
        } else if let Some(slot) = cookies.iter_mut().find(|(k, _)| k == name) {
            if slot.1 != value {
                slot.1 = value.to_string();
                changed += 1;
            }
        } else {
            cookies.push((name.to_string(), value.to_string()));
            changed += 1;
        }
    }
    changed
}

/// 进程内共享 Cookie 罐：主信息流线程、评论线程与 UI 共用同一份登录 Cookie。
/// 浏览器能长期保持登录的关键不是“关掉时存一次”，而是每次响应都接收服务端
/// 下发的 `Set-Cookie`（续期/轮换 `sessionid`、`ttwid`、`UIFID`、`msToken` 等）
/// 并在下一次请求立即使用；这里补齐这一层，UI 再把变化落盘到 DPAPI 的 login.json。
#[derive(Clone, Default)]
pub struct CookieJar {
    inner: Arc<Mutex<JarInner>>,
}

#[derive(Default)]
struct JarInner {
    pairs: Vec<(String, String)>,
    rev: u64,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn rev(&self) -> u64 {
        self.inner.lock().map(|g| g.rev).unwrap_or(0)
    }

    pub fn snapshot(&self) -> Vec<(String, String)> {
        self.inner.lock().map(|g| g.pairs.clone()).unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().map(|g| g.pairs.is_empty()).unwrap_or(true)
    }

    /// 写入/更新一个 Cookie（同名替换，保留原位置；不存在则追加）。返回是否发生变化。
    #[cfg(test)]
    pub fn set(&self, name: &str, value: &str) -> bool {
        if name.is_empty() || value.is_empty() {
            return false;
        }
        if let Ok(mut g) = self.inner.lock() {
            if let Some(slot) = g.pairs.iter_mut().find(|(k, _)| k == name) {
                if slot.1 == value {
                    return false;
                }
                slot.1 = value.to_string();
            } else {
                g.pairs.push((name.to_string(), value.to_string()));
            }
            g.rev = g.rev.wrapping_add(1);
            return true;
        }
        false
    }

    pub fn replace_pairs(&self, pairs: Vec<(String, String)>) {
        if let Ok(mut g) = self.inner.lock() {
            g.pairs = pairs;
            g.rev = g.rev.wrapping_add(1);
        }
    }

    /// 用 `k=v; k2=v2` 形式的 Cookie 请求头整体替换（来自 login.json 或登录收尾快照）。
    pub fn replace_header(&self, header: &str) {
        let mut pairs: Vec<(String, String)> = Vec::new();
        for part in header.split(';') {
            let kv = part.trim();
            if let Some((k, v)) = kv.split_once('=') {
                let k = k.trim();
                if !k.is_empty() && !v.is_empty() && !pairs.iter().any(|(n, _)| n == k) {
                    pairs.push((k.to_string(), v.to_string()));
                }
            }
        }
        self.replace_pairs(pairs);
    }

    pub fn clear(&self) {
        self.replace_pairs(Vec::new());
    }

    fn session_value_in(pairs: &[(String, String)]) -> String {
        for key in ["sessionid_ss", "sessionid", "sid_tt"] {
            if let Some((_, v)) = pairs.iter().find(|(k, _)| k == key) {
                if !v.is_empty() {
                    return v.clone();
                }
            }
        }
        String::new()
    }

    /// 合并登录 Cookie 头但保护共享 jar 里已被服务端 `Set-Cookie` 轮换的新值：
    /// - 空 header：忽略（登出清空请显式调用 `clear()`，避免懒初始化空快照误清整个 jar）；
    /// - 同一会话（session 值相同或某侧尚未有 session）：只补齐 jar 中缺失/为空的键，绝不覆盖新值；
    /// - 换号登录（两侧 session 都非空且不同）：整体替换为 `header`。
    pub fn merge_login_header(&self, header: &str) -> bool {
        let mut incoming: Vec<(String, String)> = Vec::new();
        for part in header.split(';') {
            let kv = part.trim();
            if let Some((k, v)) = kv.split_once('=') {
                let k = k.trim();
                let v = v.trim();
                if !k.is_empty() && !v.is_empty() && !incoming.iter().any(|(n, _)| n == k) {
                    incoming.push((k.to_string(), v.to_string()));
                }
            }
        }
        if incoming.is_empty() {
            return false;
        }
        if let Ok(mut g) = self.inner.lock() {
            let cur_sess = Self::session_value_in(&g.pairs);
            let inc_sess = Self::session_value_in(&incoming);
            if !cur_sess.is_empty() && !inc_sess.is_empty() && cur_sess != inc_sess {
                let changed = g.pairs != incoming;
                g.pairs = incoming;
                if changed {
                    g.rev = g.rev.wrapping_add(1);
                }
                return changed;
            }
            let mut changed = false;
            for (k, v) in incoming {
                if let Some(slot) = g.pairs.iter_mut().find(|(n, _)| *n == k) {
                    if slot.1.is_empty() {
                        slot.1 = v;
                        changed = true;
                    }
                } else {
                    g.pairs.push((k, v));
                    changed = true;
                }
            }
            if changed {
                g.rev = g.rev.wrapping_add(1);
            }
            changed
        } else {
            false
        }
    }

    pub fn get(&self, name: &str) -> Option<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.pairs.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
    }

    pub fn has(&self, name: &str) -> bool {
        self.get(name).map(|v| !v.is_empty()).unwrap_or(false)
    }

    /// 请求头形态：按原顺序 `k=v; k2=v2`。
    pub fn header(&self) -> String {
        self.inner
            .lock()
            .map(|g| cookie_header(&g.pairs))
            .unwrap_or_default()
    }

    /// Atomically read a cookie, or insert the value produced by `gen` if missing/empty.
    /// Used for the session-stable `msToken` so the feed and comment workers never mint two
    /// different values while sharing one jar.
    pub fn get_or_set(&self, name: &str, gen: impl FnOnce() -> String) -> String {
        if let Ok(mut g) = self.inner.lock() {
            if let Some((_, v)) = g.pairs.iter().find(|(k, _)| k == name) {
                if !v.is_empty() {
                    return v.clone();
                }
            }
            let val = gen();
            if val.is_empty() {
                return val;
            }
            if let Some(slot) = g.pairs.iter_mut().find(|(k, _)| k == name) {
                slot.1 = val.clone();
            } else {
                g.pairs.push((name.to_string(), val.clone()));
            }
            g.rev = g.rev.wrapping_add(1);
            return val;
        }
        String::new()
    }


    /// 解析单个 `Set-Cookie` 响应头并合并。返回 Some(名) 表示同名 Cookie 值发生了变化
    /// （包括服务端下发 `Max-Age<=0`/空值删除）。只保留 name=value，忽略 Path/Domain 等属性。
    pub fn apply_set_cookie(&self, raw: &str) -> Option<String> {
        let mut segs = raw.split(';');
        let first = segs.next()?.trim();
        let (name, value) = first.split_once('=')?;
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() {
            return None;
        }
        let mut delete = value.is_empty();
        for a in segs {
            let a = a.trim();
            let lower = a.to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("max-age=") {
                if rest.trim().parse::<i64>().map(|n| n <= 0).unwrap_or(false) {
                    delete = true;
                }
            } else if lower.starts_with("expires=") && (lower.contains("1970") || lower.contains("1969")) {
                delete = true;
            }
        }
        let ok = if let Ok(mut g) = self.inner.lock() {
            if delete {
                if let Some(pos) = g.pairs.iter().position(|(k, _)| k == name) {
                    g.pairs.remove(pos);
                    g.rev = g.rev.wrapping_add(1);
                    true
                } else {
                    false
                }
            } else if let Some(slot) = g.pairs.iter_mut().find(|(k, _)| k == name) {
                if slot.1 == value {
                    false
                } else {
                    slot.1 = value.to_string();
                    g.rev = g.rev.wrapping_add(1);
                    true
                }
            } else {
                g.pairs.push((name.to_string(), value.to_string()));
                g.rev = g.rev.wrapping_add(1);
                true
            }
        } else {
            false
        };
        if ok {
            Some(name.to_string())
        } else {
            None
        }
    }

    /// v1.0.86：合并隐藏官方页 WebView2 里读到的 Cookie（身份验证/关注结束后回灌）。
    /// 规则：罐里没有（或为空）的键全部补入；服务端会话类键（sessionid/sid_guard/uid_tt/ttwid/
    /// passport_csrf_token 等）以官方页为准覆盖；msToken/UIFID 等易轮换指纹键保留罐里较新的值。
    /// 返回发生变化的键名（只含名字，不含值，便于脱敏日志）。
    pub fn merge_page_cookies(&self, pairs: &[(String, String)]) -> Vec<String> {
        const AUTHORITATIVE: &[&str] = &[
            "sessionid",
            "sessionid_ss",
            "sid_guard",
            "sid_tt",
            "uid_tt",
            "uid_tt_ss",
            "passport_csrf_token",
            "passport_csrf_token_default",
            "passport_auth_status",
            "passport_auth_status_ss",
            "odin_tt",
            "ttwid",
            "login_time",
        ];
        let Ok(mut g) = self.inner.lock() else {
            return Vec::new();
        };
        let mut changed: Vec<String> = Vec::new();
        for (name, value) in pairs {
            if name.is_empty() || value.is_empty() {
                continue;
            }
            let authoritative = AUTHORITATIVE.contains(&name.as_str());
            if let Some(slot) = g.pairs.iter_mut().find(|(k, _)| k == name) {
                if slot.1.is_empty() || (authoritative && slot.1 != *value) {
                    slot.1 = value.clone();
                    changed.push(name.clone());
                }
            } else {
                g.pairs.push((name.clone(), value.clone()));
                changed.push(name.clone());
            }
        }
        if !changed.is_empty() {
            g.rev = g.rev.wrapping_add(1);
        }
        changed
    }
}

pub fn login_path(state_dir: &Path) -> PathBuf {
    state_dir.join("login.json")
}

/// login.json 落盘格式：固定魔数头 + Windows DPAPI（当前用户范围）密文。
/// 文件内不得出现明文 cookie；旧版明文 json 检测到后直接删除，不做迁移。
const LOGIN_DPAPI_MAGIC: &[u8] = b"RUSTDY-DPAPI-1\n";

pub(crate) fn dpapi_protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN,
    };
    if plain.is_empty() || plain.len() > u32::MAX as usize {
        return Err("dpapi_protect bad input length".into());
    }
    unsafe {
        let input = CRYPT_INTEGER_BLOB { cbData: plain.len() as u32, pbData: plain.as_ptr() as *mut u8 };
        let mut output = CRYPT_INTEGER_BLOB::default();
        CryptProtectData(
            &input,
            windows::core::PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
        .map_err(|e| format!("CryptProtectData failed: {}", e))?;
        if output.pbData.is_null() || output.cbData == 0 {
            return Err("CryptProtectData returned empty blob".into());
        }
        let out = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(HLOCAL(output.pbData as *mut core::ffi::c_void));
        Ok(out)
    }
}

pub(crate) fn dpapi_unprotect(cipher: &[u8]) -> Result<Vec<u8>, String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN,
    };
    if cipher.is_empty() || cipher.len() > u32::MAX as usize {
        return Err("dpapi_unprotect bad input length".into());
    }
    unsafe {
        let input = CRYPT_INTEGER_BLOB { cbData: cipher.len() as u32, pbData: cipher.as_ptr() as *mut u8 };
        let mut output = CRYPT_INTEGER_BLOB::default();
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
        .map_err(|e| format!("CryptUnprotectData failed: {}", e))?;
        if output.pbData.is_null() || output.cbData == 0 {
            return Err("CryptUnprotectData returned empty blob".into());
        }
        let out = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(HLOCAL(output.pbData as *mut core::ffi::c_void));
        Ok(out)
    }
}

/// 损坏/无法解密的 login.json 先原子改名备份（不直接删除），再降级为未登录态。
fn backup_corrupt_login(path: &Path, reason: &str) {
    let bak = path.with_file_name(format!(
        "login.json.corrupt.{}.{}",
        std::process::id(),
        now_ms()
    ));
    match fs::rename(path, &bak) {
        Ok(()) => {
            crate::logln!(
                "[login] login.json {} ; backed up to {:?} (not deleted), login required",
                reason,
                bak.file_name().unwrap_or_default()
            );
        }
        Err(e) => {
            // rename 失败（如文件短暂占用）时尝试复制备份；备份失败绝不直接删除原文件。
            match fs::copy(path, &bak) {
                Ok(_) => {
                    crate::logln!(
                        "[login] login.json {} ; rename failed ({}), copied backup to {:?}, login required",
                        reason,
                        e,
                        bak.file_name().unwrap_or_default()
                    );
                }
                Err(e2) => {
                    crate::logln!(
                        "[login] login.json {} ; backup failed ({} / {}), keeping original file untouched, login required",
                        reason,
                        e,
                        e2
                    );
                }
            }
        }
    }
}

pub fn load_session(state_dir: &Path) -> Option<LoginSession> {
    let _guard = LOGIN_SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = login_path(state_dir);
    let raw = fs::read(&path).ok()?;
    if !raw.starts_with(LOGIN_DPAPI_MAGIC) {
        // Legacy plaintext login.json (or truncated/corrupt header): back up then fail closed.
        // Never migrate or parse plaintext credentials.
        backup_corrupt_login(&path, "legacy/plaintext or invalid header");
        return None;
    }
    let cipher = &raw[LOGIN_DPAPI_MAGIC.len()..];
    let plain = match dpapi_unprotect(cipher) {
        Ok(p) => p,
        Err(e) => {
            backup_corrupt_login(&path, &format!("decrypt failed ({})", e));
            return None;
        }
    };
    let text = match String::from_utf8(plain) {
        Ok(s) => s,
        Err(_) => {
            backup_corrupt_login(&path, "invalid utf8");
            return None;
        }
    };
    let sess = match LoginSession::from_json(&text) {
        Some(s) => s,
        None => {
            backup_corrupt_login(&path, "malformed session");
            return None;
        }
    };
    // A session without sessionid/sid_tt is not a valid logged-in state.
    if !sess.has_session_cookie() {
        backup_corrupt_login(&path, "missing session cookie");
        return None;
    }
    Some(sess)
}

/// 串行化并发保存，并以同目录唯一临时文件 + flush/sync_all + 原子 rename 覆盖 login.json。
static LOGIN_SAVE_LOCK: Mutex<()> = Mutex::new(());
static LOGIN_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn atomic_write_login_blob(path: &Path, blob: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or_else(|| "login.json missing parent dir".to_string())?;
    let seq = LOGIN_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!("login.json.{}.{}.tmp", std::process::id(), seq));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(blob)?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

pub fn save_session(state_dir: &Path, sess: &LoginSession) -> Result<(), String> {
    let _guard = LOGIN_SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    fs::create_dir_all(state_dir).map_err(|e| e.to_string())?;
    let mut j: Value = serde_json::from_str(&sess.to_json()).map_err(|e| e.to_string())?;
    if let Some(obj) = j.as_object_mut() {
        obj.insert("avatar_url".to_string(), Value::String(crate::imgcache::canonical_avatar_url(&sess.avatar_url)));
    }
    let plain = serde_json::to_string(&j).map_err(|e| e.to_string())?;
    let cipher = dpapi_protect(plain.as_bytes())?;
    let mut blob = Vec::with_capacity(LOGIN_DPAPI_MAGIC.len() + cipher.len());
    blob.extend_from_slice(LOGIN_DPAPI_MAGIC);
    blob.extend_from_slice(&cipher);
    atomic_write_login_blob(&login_path(state_dir), &blob)
}

pub fn clear_saved_session(state_dir: &Path) {
    let _ = fs::remove_file(login_path(state_dir));
}

pub struct ProfileInfo {
    pub nickname: String,
    pub avatar_url: String,
    pub unique_id: String,
    pub uid: String,
    pub set_cookies: Vec<String>,
}

/// Read the logged-in user's profile from the web API with the WebView2 session cookies.
/// Only non-passport endpoint `/aweme/v1/web/user/profile/self/`; query signed like feed requests.
pub fn fetch_profile(cookies: &[(String, String)]) -> Result<ProfileInfo, String> {
    let mut base = String::from(crate::feed::WEB_BASE_QUERY);
    let cookie_val = |name: &str| cookies.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()).unwrap_or_default();
    let uifid = cookie_val("UIFID");
    let ms = cookie_val("msToken");
    if !uifid.is_empty() {
        base.push_str(&format!("&uifid={}", crate::feed::query_escape(&uifid)));
    }
    let fp = cookie_val("s_v_web_id");
    if !fp.is_empty() {
        base.push_str(&format!("&verifyFp={}&fp={}", crate::feed::query_escape(&fp), crate::feed::query_escape(&fp)));
    }
    if !ms.is_empty() {
        base.push_str(&format!("&msToken={}", crate::feed::query_escape(&ms)));
    }
    let signed = format!("{}&timestamp={}", crate::feed::add_abogus(&base), now_s());
    let url = format!("https://www.douyin.com{}?{}", PROFILE_PATH, signed);
    let ck = compact_cookie_header(cookies);
    let agent = ureq::AgentBuilder::new()
        .redirects(2)
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(6))
        .timeout_write(Duration::from_secs(5))
        .build();
    let mut req = agent
        .get(&url)
        .set("User-Agent", UA)
        .set("Referer", "https://www.douyin.com/")
        .set("Accept", "application/json, text/plain, */*");
    if !ck.is_empty() {
        req = req.set("Cookie", &ck);
    }
    if !uifid.is_empty() {
        req = req.set("uifid", &uifid);
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(code, _)) => return Err(format!("profile HTTP {}", code)),
        Err(e) => return Err(format!("profile transport: {:?}", e.kind())),
    };
    let set_cookies: Vec<String> = resp.all("set-cookie").into_iter().map(|s| s.to_string()).collect();
    let body = resp.into_string().map_err(|e| format!("profile read: {}", e))?;
    let v: Value = serde_json::from_str(&body).map_err(|e| format!("profile bad JSON: {}", e))?;
    let code = v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
    if code != 0 {
        return Err(format!("profile status_code={}", code));
    }
    let u = v
        .get("user")
        .filter(|x| !x.is_null())
        .ok_or_else(|| "profile returned no user".to_string())?;
    let nickname = u.get("nickname").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if nickname.is_empty() {
        return Err("profile returned empty nickname".to_string());
    }
    let pick_avatar = |key: &str| -> Option<&str> {
        u.get(key)
            .and_then(|a| a.get("url_list"))
            .and_then(|a| a.as_array())
            .and_then(|arr| arr.iter().filter_map(|x| x.as_str()).find(|s| !s.is_empty()))
    };
    let avatar_url = pick_avatar("avatar_thumb")
        .or_else(|| pick_avatar("avatar_medium"))
        .or_else(|| pick_avatar("avatar_larger"))
        .map(crate::imgcache::canonical_avatar_url)
        .unwrap_or_default();
    let unique_id = u
        .get("unique_id")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| u.get("short_id").and_then(|x| x.as_str()))
        .unwrap_or("")
        .to_string();
    let uid = u.get("uid").and_then(|x| x.as_str()).unwrap_or("").to_string();
    Ok(ProfileInfo { nickname, avatar_url, unique_id, uid, set_cookies })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_avatar_from_json_is_canonicalized_for_legacy_signed_urls() {
        let s = r#"{"nickname":"u","avatar_url":"https://p3-pc-sign.douyinpic.com/aweme/100x100/aweme-avatar/hash123?x-expires=1800000000&x-signature=abc","cookies":[{"name":"sessionid","value":"x"}]}"#;
        let sess = LoginSession::from_json(s).expect("valid session");
        assert_eq!(sess.avatar_url, "https://p3-pc.douyinpic.com/aweme/100x100/aweme-avatar/hash123");
    }

    #[test]
    fn merge_login_header_preserves_rotated_cookies_and_switches_accounts() {
        let jar = CookieJar::default();
        jar.replace_header("sessionid=oldSess; sessionid_ss=oldSess; ttwid=t1; msToken=m1");
        // 同会话：jar 里更新的 msToken / ttwid 不被旧快照覆盖，缺失的 UIFID 被补上；空串不清空 jar。
        assert!(jar.merge_login_header("sessionid=oldSess; msToken=oldM; UIFID=u9"));
        assert_eq!(jar.get("msToken").unwrap(), "m1");
        assert_eq!(jar.get("ttwid").unwrap(), "t1");
        assert_eq!(jar.get("UIFID").unwrap(), "u9");
        assert!(!jar.merge_login_header("   "));
        assert!(jar.has("sessionid"));
        // 换号：session 不同才整体替换。
        assert!(jar.merge_login_header("sessionid=newSess; sessionid_ss=newSess"));
        assert_eq!(jar.get("sessionid").unwrap(), "newSess");
        assert!(!jar.has("UIFID"), "换号后不应残留旧账号的 UIFID");
    }

    fn test_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("rustdy-login-{}-{}-{}", tag, std::process::id(), now_ms()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn fake_session() -> LoginSession {
        LoginSession {
            cookies: vec![
                ("sessionid".into(), "fake_sessionid_SECRET_123456".into()),
                ("sessionid_ss".into(), "fake_sessionid_ss_SECRET_abcdef".into()),
                ("sid_tt".into(), "fake_sid_tt_SECRET_987654".into()),
                ("ttwid".into(), "fake_ttwid_000111".into()),
            ],
            nickname: "测试用户".into(),
            avatar_url: "https://example.invalid/avatar.jpg".into(),
            unique_id: "test_unique".into(),
            uid: "123456789".into(),
            saved_unix: 123456,
        }
    }

    #[test]
    fn dpapi_roundtrip_and_no_plaintext_on_disk() {
        let dir = test_dir("dpapi");
        let sess = fake_session();
        save_session(&dir, &sess).expect("dpapi save_session");
        let raw = fs::read(login_path(&dir)).unwrap();
        assert!(raw.starts_with(LOGIN_DPAPI_MAGIC), "missing DPAPI magic header");
        assert!(raw.len() > LOGIN_DPAPI_MAGIC.len() + 32, "ciphertext too short");
        for needle in [
            b"sessionid".as_slice(),
            b"sessionid_ss".as_slice(),
            b"sid_tt".as_slice(),
            b"SECRET_123456".as_slice(),
            b"SECRET_abcdef".as_slice(),
            b"SECRET_987654".as_slice(),
            b"fake_ttwid".as_slice(),
            "测试用户".as_bytes(),
            b"\"cookies\"".as_slice(),
        ] {
            assert!(!raw.windows(needle.len()).any(|w| w == needle), "plaintext leaked into login.json: {:?}", String::from_utf8_lossy(needle));
        }
        let loaded = load_session(&dir).expect("decrypt login.json");
        assert_eq!(loaded.cookies, sess.cookies);
        assert_eq!(loaded.nickname, sess.nickname);
        assert_eq!(loaded.unique_id, sess.unique_id);
        assert_eq!(loaded.uid, sess.uid);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_plaintext_file_is_backed_up_without_migration() {
        let dir = test_dir("legacy");
        let sess = fake_session();
        let original = sess.to_json();
        fs::write(login_path(&dir), &original).unwrap();
        assert!(load_session(&dir).is_none(), "legacy plaintext must not be accepted");
        assert!(!login_path(&dir).exists(), "active login.json slot must be cleared");
        let baks: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("login.json.corrupt."))
            .collect();
        assert_eq!(baks.len(), 1, "expected exactly 1 backup file");
        assert_eq!(fs::read_to_string(baks[0].path()).unwrap(), original);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tampered_ciphertext_fails_closed_and_backs_up() {
        let dir = test_dir("tamper");
        let sess = fake_session();
        save_session(&dir, &sess).unwrap();
        let mut raw = fs::read(login_path(&dir)).unwrap();
        let n = raw.len();
        raw[n - 1] ^= 0xFF;
        fs::write(login_path(&dir), &raw).unwrap();
        assert!(load_session(&dir).is_none(), "tampered DPAPI blob must not decrypt");
        assert!(!login_path(&dir).exists(), "active corrupt login.json slot must be cleared");
        let baks: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("login.json.corrupt."))
            .collect();
        assert_eq!(baks.len(), 1, "expected exactly 1 corrupt backup file");
        assert_eq!(fs::read(baks[0].path()).unwrap(), raw);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_session_concurrent_writes_never_corrupt_or_lose_login() {
        let dir = test_dir("concurrent");
        save_session(&dir, &fake_session()).unwrap();
        let dir_arc = Arc::new(dir.clone());
        let mut handles = Vec::new();
        for tid in 0..6u32 {
            let d = dir_arc.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..25u32 {
                    let mut s = fake_session();
                    s.nickname = format!("u_{}_{}", tid, i);
                    save_session(&d, &s).expect("concurrent save_session must succeed");
                    let loaded = load_session(&d).expect("login.json must never be missing/corrupt during concurrent writes");
                    assert!(loaded.has_session_cookie());
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                name.ends_with(".tmp") || name.contains(".corrupt.")
            })
            .collect();
        assert!(leftovers.is_empty(), "unexpected tmp/corrupt files: {:?}", leftovers);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_failure_preserves_existing_login_json() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = test_dir("writefail");
        let sess = fake_session();
        save_session(&dir, &sess).unwrap();
        let before = fs::read(login_path(&dir)).unwrap();
        // 写父目录不存在路径：写 tmp 失败返回 Err 且不留下 .tmp。
        let bad_target = dir.join("missing_subdir").join("login.json");
        assert!(atomic_write_login_blob(&bad_target, b"BAD").is_err());
        // 以独占无共享方式打开目标文件，强制模拟 Windows 下 rename 失败。
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(login_path(&dir))
            .unwrap();
        let res = atomic_write_login_blob(&login_path(&dir), b"CORRUPT_OVERWRITE");
        assert!(res.is_err(), "rename must fail while target is exclusively locked");
        drop(lock);
        // 确认没有残留 .tmp，且原 login.json 字节完全未变并仍可正常解密恢复。
        let tmps: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(tmps.is_empty(), "failed rename must clean up its tmp file");
        let after = fs::read(login_path(&dir)).unwrap();
        assert_eq!(before, after);
        let loaded = load_session(&dir).expect("existing login.json must remain valid");
        assert_eq!(loaded.uid, sess.uid);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_magic_header_is_backed_up_not_deleted() {
        let dir = test_dir("trunc");
        let truncated = &LOGIN_DPAPI_MAGIC[..6];
        fs::write(login_path(&dir), truncated).unwrap();
        assert!(load_session(&dir).is_none());
        assert!(!login_path(&dir).exists());
        let baks: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("login.json.corrupt."))
            .collect();
        assert_eq!(baks.len(), 1);
        assert_eq!(fs::read(baks[0].path()).unwrap(), truncated);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_saved_session_removes_encrypted_file() {
        let dir = test_dir("clear");
        save_session(&dir, &fake_session()).unwrap();
        assert!(login_path(&dir).exists());
        clear_saved_session(&dir);
        assert!(!login_path(&dir).exists());
        assert!(load_session(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn seed_fake_session_for_ui() {
        let dir = PathBuf::from(std::env::var("RUSTDY_SEED_DIR").expect("RUSTDY_SEED_DIR"));
        save_session(&dir, &fake_session()).expect("seed fake DPAPI session");
        let raw = fs::read(login_path(&dir)).unwrap();
        assert!(raw.starts_with(LOGIN_DPAPI_MAGIC));
        println!("seeded encrypted fake session bytes={}", raw.len());
    }
    #[test]
    fn cookie_jar_absorbs_set_cookie_updates_and_deletions() {
        let jar = CookieJar::new();
        jar.replace_header("sessionid=old; ttwid=t1; s_v_web_id=verify_abc");
        assert_eq!(jar.get("sessionid").as_deref(), Some("old"));
        // 同名更新（服务端会话轮换）立即生效
        assert_eq!(jar.apply_set_cookie("sessionid=new; Path=/; Domain=.douyin.com; Max-Age=5184000; HttpOnly"), Some("sessionid".into()));
        assert_eq!(jar.get("sessionid").as_deref(), Some("new"));
        // 首次出现的新 Cookie（如 msToken/UIFID）追加
        assert_eq!(jar.apply_set_cookie("msToken=abc123; Max-Age=604800; Path=/"), Some("msToken".into()));
        assert_eq!(jar.get("msToken").as_deref(), Some("abc123"));
        // 值未变化不算变更
        assert_eq!(jar.apply_set_cookie("msToken=abc123; Path=/"), None);
        // 过期删除
        assert_eq!(jar.apply_set_cookie("ttwid=x; Max-Age=0; Path=/"), Some("ttwid".into()));
        assert_eq!(jar.get("ttwid"), None);
        let hdr = jar.header();
        assert!(hdr.contains("sessionid=new") && hdr.contains("msToken=abc123") && !hdr.contains("ttwid="));
        assert_eq!(jar.snapshot()[0].0, "sessionid");
        let r0 = jar.rev();
        assert!(jar.set("s_v_web_id", "verify_def"));
        assert!(jar.rev() > r0);
        let r1 = jar.rev();
        assert!(!jar.set("s_v_web_id", "verify_def"));
        assert_eq!(jar.rev(), r1);
    }

    #[test]
    fn cookie_jar_merges_page_cookies_after_verify() {
        let jar = CookieJar::new();
        jar.replace_header("sessionid=old_sess; msToken=jar_new; s_v_web_id=verify_abc");
        let changed = jar.merge_page_cookies(&[
            ("sessionid".into(), "page_new_sess".into()), // 会话类：以官方页为准
            ("msToken".into(), "page_old".into()),        // 轮换指纹类：保留罐里较新值
            ("passport_csrf_token".into(), "csrf_1".into()), // 罐里没有：补入
            ("ttwid".into(), "tw_page".into()),           // 罐里没有：补入
            ("".into(), "ignored".into()),
        ]);
        assert_eq!(changed, vec!["sessionid".to_string(), "passport_csrf_token".to_string(), "ttwid".to_string()]);
        assert_eq!(jar.get("sessionid").as_deref(), Some("page_new_sess"));
        assert_eq!(jar.get("msToken").as_deref(), Some("jar_new"));
        assert_eq!(jar.get("passport_csrf_token").as_deref(), Some("csrf_1"));
        assert_eq!(jar.get("ttwid").as_deref(), Some("tw_page"));
        // 再次合并同样的官方页 Cookie：除 ttwid 与已一致的会话键外不应再产生变更；
        // sessionid 已一致、其它缺省键已存在 → 仅 ttwid 值一致也无变化 → 空列表不 bump rev。
        let r = jar.rev();
        let again = jar.merge_page_cookies(&[
            ("sessionid".into(), "page_new_sess".into()),
            ("passport_csrf_token".into(), "csrf_1".into()),
            ("ttwid".into(), "tw_page".into()),
        ]);
        assert!(again.is_empty());
        assert_eq!(jar.rev(), r);
    }
}
