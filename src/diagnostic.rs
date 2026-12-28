//! 诊断日志：收集运行环境、播放状态、设置快照与最近日志，经两次脱敏后写入桌面文本文件，
//! 方便用户直接粘贴到 GitHub Issue 反馈问题。
//!
//! 设计要点：
//! - 不写任何真实路径（用户名目录、状态目录）、不写登录信息 / Cookie / 设备标识；
//! - 日志只取「本次运行日志文件的启动段 + 节流后的末尾段」与「上次运行日志的节流末尾」，
//!   避免 `[av] drift_ms` 之类的高频行把真正有用的信息挤出；日志文件缺失时退回内存环形缓冲；
//! - 所有内容在输出前统一执行两遍脱敏（路径/用户名/主机名 → 占位符；key=value / URL 参数中的
//!   Cookie、Token、签名、aweme_id 等 → `<redacted>` / `<id>`；IP / MAC / 邮箱 → 占位符）；
//! - 报告总长控制在 ~4 万字符内，可直接贴进 GitHub Issue 正文（上限 65536 字符）。

use crate::prefs::Prefs;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

// ------------------------------------------------------------------ 输入快照

#[derive(Clone, Debug, Default)]
pub struct VideoDiag {
    pub width: i32,
    pub height: i32,
    pub vcodec: String,
    pub acodec: String,
    pub hw_active: bool,
    pub fps: f32,
    pub sample_rate: i32,
}

#[derive(Clone, Debug, Default)]
pub struct PlaybackDiag {
    pub video: Option<VideoDiag>,
    pub audio_underruns: u64,
    pub audio_ring_drops: u64,
}

#[derive(Clone, Debug, Default)]
pub struct InterpDiag {
    pub on: bool,
    pub req_quality: u8,
    pub run_quality: u8,
    pub target_hz: f32,
    pub out_hz: f32,
    pub occlusion: bool,
    pub cas_level: u8,
    pub deband: u8,
    /// FSR1 EASU 超分开关（仅放大场景生效）
    pub fsr_easu: bool,
}

#[derive(Clone, Debug, Default)]
pub struct UpdateDiag {
    pub status: u8,
    pub channel: u8,
    pub route: u8,
    pub proxy: u8,
    pub last_check: u64,
    pub new_version: String,
    pub source: String,
}

/// 点击「诊断日志」时由 Shell 填充的运行状态快照。
pub struct DiagInput<'a> {
    pub version: &'a str,
    pub build_profile: &'a str,
    pub ffmpeg_version: &'a str,
    pub prefs: &'a Prefs,
    pub gpu_name: &'a str,
    pub gpu_driver: &'a str,
    pub ui_scale: f32,
    pub window_w: i32,
    pub window_h: i32,
    pub fullscreen: bool,
    pub mini: bool,
    pub panel_hz: f32,
    pub max_panel_hz: f32,
    pub display_hz: f32,
    pub logged_in: bool,
    pub interp: InterpDiag,
    pub playback: PlaybackDiag,
    pub update: UpdateDiag,
    pub log_current: Option<PathBuf>,
    pub log_prev: Option<PathBuf>,
    pub mem_log: Vec<String>,
}

// ------------------------------------------------------------------ 时间 / 桌面路径

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WinLocalTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[repr(C)]
#[derive(Default)]
struct WinMemoryStatusEx {
    dw_length: u32,
    dw_memory_load: u32,
    ull_total_phys: u64,
    ull_avail_phys: u64,
    ull_total_page_file: u64,
    ull_avail_page_file: u64,
    ull_total_virtual: u64,
    ull_avail_virtual: u64,
    ull_avail_extended_virtual: u64,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetLocalTime(lpSystemTime: *mut WinLocalTime);
    fn GlobalMemoryStatusEx(lpBuffer: *mut WinMemoryStatusEx) -> i32;
}

fn local_now() -> WinLocalTime {
    let mut t = WinLocalTime::default();
    unsafe { GetLocalTime(&mut t) };
    t
}

fn fmt_local_full(t: WinLocalTime) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.year, t.month, t.day, t.hour, t.minute, t.second
    )
}

/// 读取 HKCU 的桌面位置（支持 OneDrive 等重定向），退回 `%USERPROFILE%\Desktop`。
pub fn desktop_dir() -> Option<PathBuf> {
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;
    let candidates: Vec<String> = [
        reg_sz(
            HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders",
            "Desktop",
        ),
        reg_sz(
            HKEY_CURRENT_USER,
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\Shell Folders",
            "Desktop",
        ),
        std::env::var("USERPROFILE")
            .ok()
            .map(|p| format!("{}\\Desktop", p.trim_end_matches(|c| c == '\\' || c == '/'))),
    ]
    .into_iter()
    .flatten()
    .collect();
    for raw in candidates {
        let expanded = expand_env_vars(raw.trim());
        if expanded.is_empty() {
            continue;
        }
        let p = PathBuf::from(expanded);
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

fn expand_env_vars(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'%' {
            if let Some(rel) = s[i + 1..].find('%') {
                let end = i + 1 + rel;
                let name = &s[i + 1..end];
                if !name.is_empty() {
                    if let Ok(val) = std::env::var(name) {
                        out.push_str(&val);
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

// ------------------------------------------------------------------ 系统 / 硬件信息

fn reg_raw(
    root: windows::Win32::System::Registry::HKEY,
    subkey: &str,
    value: &str,
) -> Option<(u32, Vec<u8>)> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, KEY_READ, REG_VALUE_TYPE,
    };
    let wsub: Vec<u16> = subkey.encode_utf16().chain(Some(0)).collect();
    let wval: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(root, PCWSTR(wsub.as_ptr()), 0, KEY_READ, &mut hk).0 != 0 {
            return None;
        }
        let mut ty = REG_VALUE_TYPE(0);
        let mut len = 0u32;
        let mut out = None;
        let q1 = RegQueryValueExW(hk, PCWSTR(wval.as_ptr()), None, Some(&mut ty), None, Some(&mut len));
        if q1.0 == 0 && len > 0 {
            let mut buf = vec![0u8; len as usize + 2];
            let mut len2 = len;
            let q2 = RegQueryValueExW(
                hk,
                PCWSTR(wval.as_ptr()),
                None,
                Some(&mut ty),
                Some(buf.as_mut_ptr()),
                Some(&mut len2),
            );
            if q2.0 == 0 {
                buf.truncate(len2 as usize);
                out = Some((ty.0, buf));
            }
        }
        let _ = RegCloseKey(hk);
        out
    }
}

fn reg_sz(
    root: windows::Win32::System::Registry::HKEY,
    subkey: &str,
    value: &str,
) -> Option<String> {
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    let (ty, buf) = reg_raw(root, subkey, value)?;
    if ty != REG_SZ && ty != REG_EXPAND_SZ {
        return None;
    }
    let mut u16s: Vec<u16> = buf
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    if let Some(pos) = u16s.iter().position(|&c| c == 0) {
        u16s.truncate(pos);
    }
    let s = String::from_utf16_lossy(&u16s).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn reg_dword(
    root: windows::Win32::System::Registry::HKEY,
    subkey: &str,
    value: &str,
) -> Option<u32> {
    let (ty, buf) = reg_raw(root, subkey, value)?;
    if ty != 4 || buf.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]))
}

fn system_summary() -> String {
    use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
    let cv = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let product = reg_sz(HKEY_LOCAL_MACHINE, cv, "ProductName").unwrap_or_else(|| "Windows".to_string());
    let display_ver = reg_sz(HKEY_LOCAL_MACHINE, cv, "DisplayVersion").unwrap_or_default();
    let build = reg_sz(HKEY_LOCAL_MACHINE, cv, "CurrentBuildNumber").unwrap_or_default();
    let ubr = reg_dword(HKEY_LOCAL_MACHINE, cv, "UBR");
    let mut name = product;
    if let Ok(b) = build.parse::<u32>() {
        if b >= 22000 && name.starts_with("Windows 10") {
            name = name.replacen("Windows 10", "Windows 11", 1);
        }
    }
    let mut out = name;
    let mut meta: Vec<String> = Vec::new();
    if !display_ver.is_empty() {
        meta.push(format!("版本 {}", display_ver));
    }
    if !build.is_empty() {
        match ubr {
            Some(u) => meta.push(format!("Build {}.{}", build, u)),
            None => meta.push(format!("Build {}", build)),
        }
    }
    if !meta.is_empty() {
        out.push_str(&format!("（{}）", meta.join("，")));
    }
    out.push_str(&format!(" {}", std::env::consts::ARCH));
    out
}

fn cpu_summary() -> String {
    use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
    let model = reg_sz(
        HKEY_LOCAL_MACHINE,
        r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
        "ProcessorNameString",
    )
    .unwrap_or_else(|| "未知处理器".to_string());
    let model = model.split_whitespace().collect::<Vec<_>>().join(" ");
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);
    if threads > 0 {
        format!("{}（{} 线程）", model, threads)
    } else {
        model
    }
}

fn memory_summary() -> String {
    let mut ms = WinMemoryStatusEx::default();
    ms.dw_length = std::mem::size_of::<WinMemoryStatusEx>() as u32;
    unsafe {
        if GlobalMemoryStatusEx(&mut ms) != 0 {
            return format!(
                "{}（可用 {}）",
                fmt_gib(ms.ull_total_phys),
                fmt_gib(ms.ull_avail_phys)
            );
        }
    }
    "未知".to_string()
}

fn fmt_gib(bytes: u64) -> String {
    let gib = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if gib >= 1.0 {
        format!("{:.1} GB", gib)
    } else {
        format!("{:.0} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

// ------------------------------------------------------------------ 日志读取 / 节流

const LINE_MAX_CHARS: usize = 500;
const TAIL_SCAN_LINES: usize = 900;
const HEAD_LINES: usize = 60;
const TAIL_MAX_KEEP: usize = 200;
const HEAD_BUDGET_CHARS: usize = 7_000;
const TAIL_BUDGET_CHARS: usize = 20_000;
const PREV_BUDGET_CHARS: usize = 8_000;
const MAX_READ_BYTES: u64 = 16 * 1024 * 1024;

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max).collect();
        t.push('…');
        t
    }
}

fn tag_of(line: &str) -> &str {
    if let Some(rest) = line.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return &line[..end + 2];
        }
    }
    ""
}

/// 读取日志文件为行列表；超大文件只读末尾 MAX_READ_BYTES，避免占内存。
fn read_log_lines(path: &Path) -> Vec<String> {
    let meta = match std::fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() > 0 => m,
        _ => return Vec::new(),
    };
    let mut bytes: Vec<u8> = Vec::new();
    if meta.len() > MAX_READ_BYTES {
        if let Ok(mut f) = std::fs::File::open(path) {
            if f.seek(SeekFrom::End(-(MAX_READ_BYTES as i64))).is_err() {
                return Vec::new();
            }
            if f.read_to_end(&mut bytes).is_err() {
                return Vec::new();
            }
        } else {
            return Vec::new();
        }
        // 丢弃被截断的首行
        if let Some(pos) = bytes.iter().position(|&b| b == b'\n') {
            bytes.drain(..=pos);
        }
    } else if let Ok(mut f) = std::fs::File::open(path) {
        if f.read_to_end(&mut bytes).is_err() {
            return Vec::new();
        }
    } else {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    text.lines()
        .map(|l| l.trim_end_matches('\r').to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// 从末尾往前按 tag 限额保留最近日志，返回（按时间顺序的保留行，被省掉的 tag 计数降序）。
fn throttle_tail(
    lines: &[String],
    caps: &[(&str, usize)],
    default_cap: usize,
    max_keep: usize,
) -> (Vec<String>, Vec<(String, usize)>) {
    let mut kept_rev: Vec<&String> = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut omitted: HashMap<String, usize> = HashMap::new();
    for line in lines.iter().rev() {
        let tag = tag_of(line).to_string();
        let cap = caps
            .iter()
            .find(|(t, _)| *t == tag)
            .map(|(_, c)| *c)
            .unwrap_or(default_cap);
        let c = counts.entry(tag.clone()).or_insert(0);
        if *c < cap && kept_rev.len() < max_keep {
            *c += 1;
            kept_rev.push(line);
        } else {
            *omitted.entry(tag).or_insert(0) += 1;
        }
    }
    kept_rev.reverse();
    let mut om: Vec<(String, usize)> = omitted.into_iter().filter(|(_, n)| *n > 0).collect();
    om.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    (kept_rev.into_iter().cloned().collect(), om)
}

fn clamped_lines(lines: &[String]) -> Vec<String> {
    lines.iter().map(|l| clip_chars(l, LINE_MAX_CHARS)).collect()
}

/// 把若干行拼为文本，超出字符预算时从最旧的行开始丢弃。
fn lines_within_budget(lines: &[String], budget: usize, note_prefix: &str) -> String {
    let mut total = 0usize;
    let mut start = lines.len();
    for i in (0..lines.len()).rev() {
        let n = lines[i].chars().count() + 1;
        if total + n > budget && start < lines.len() {
            break;
        }
        total += n;
        start = i;
    }
    let mut out = String::new();
    if start > 0 {
        out.push_str(note_prefix);
        out.push('\n');
    }
    for l in &lines[start..] {
        out.push_str(l);
        out.push('\n');
    }
    out
}

/// 启动段从最早的日志开始保留，超预算时省略后面的行。
fn head_within_budget(lines: &[String], budget: usize) -> String {
    let mut out = String::new();
    let mut total = 0usize;
    let mut omitted = 0usize;
    for l in lines {
        let n = l.chars().count() + 1;
        if total + n > budget {
            omitted += 1;
            continue;
        }
        total += n;
        out.push_str(l);
        out.push('\n');
    }
    if omitted > 0 {
        out.push_str(&format!("…（另有 {} 行启动日志因长度限制省略）\n", omitted));
    }
    out
}

fn omitted_note(om: &[(String, usize)]) -> String {
    let total: usize = om.iter().map(|(_, n)| *n).sum();
    if total == 0 {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    for (tag, n) in om.iter().take(8) {
        let t = if tag.is_empty() { "其他" } else { tag.as_str() };
        parts.push(format!("{}×{}", t, n));
    }
    if om.len() > 8 {
        parts.push(format!("等 {} 类", om.len()));
    }
    format!("…（高频重复行已节流省略 {} 行：{}）\n", total, parts.join("、"))
}

// ------------------------------------------------------------------ 脱敏

const AUTH_KEYS: &[&str] = &[
    "passport_csrf_token",
    "csrf_session_id",
    "x-tt-session-dtrait",
    "authorization",
    "refresh_token",
    "sessionid_ss",
    "access_token",
    "x-tt-session",
    "session_key",
    "verify_code",
    "sessionid",
    "sessdata",
    "sid_guard",
    "uid_tt_ss",
    "s_v_web_id",
    "csrf_token",
    "set-cookie",
    "signature",
    "_signature",
    "a_bogus",
    "x-bogus",
    "password",
    "passwd",
    "secret",
    "ticket",
    "cookie",
    "msToken",
    "odin_tt",
    "uid_tt",
    "sid_tt",
    "ttwid",
    "ssid",
    "bssid",
    "token",
    "session",
    "uifid",
    "sig",
    "sign",
];
const ID_KEYS: &[&str] = &[
    "aweme_id",
    "item_id",
    "sec_uid",
    "user_id",
    "author_id",
    "room_id",
    "open_id",
    "device_id",
    "install_id",
    "uid",
];

/// 大小写不敏感、按 ASCII 词边界替换环境变量字面值（避免把占位符里的子串也替换掉）。
fn replace_ci_token(hay: &str, needle: &str, repl: &str) -> String {
    let needle = needle.trim();
    if needle.is_empty() {
        return hay.to_string();
    }
    let hay_l = hay.to_ascii_lowercase();
    let needle_l = needle.to_ascii_lowercase();
    if !hay_l.contains(&needle_l) {
        return hay.to_string();
    }
    let hb = hay.as_bytes();
    let mut out = String::with_capacity(hay.len());
    let mut from = 0usize;
    let mut search = 0usize;
    while let Some(rel) = hay_l[search..].find(&needle_l) {
        let pos = search + rel;
        let end = pos + needle_l.len();
        let before_ok = pos == 0 || {
            let b = hb[pos - 1];
            !(b.is_ascii_alphanumeric() || b == b'_')
        };
        let after_ok = end >= hb.len() || {
            let b = hb[end];
            !(b.is_ascii_alphanumeric() || b == b'_')
        };
        if before_ok && after_ok {
            out.push_str(&hay[from..pos]);
            out.push_str(repl);
            from = end;
            search = end;
        } else {
            search = pos + 1;
            while search < hay.len() && !hay_l.is_char_boundary(search) {
                search += 1;
            }
        }
    }
    if from == 0 {
        return hay.to_string();
    }
    out.push_str(&hay[from..]);
    out
}

/// 把 `http(s)://...?...` 的查询串整体替换成 `?<redacted>`（只保留协议、主机与路径）。
fn scrub_urls(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < b.len() {
        let rest = &b[i..];
        let is_http = (rest.len() >= 7 && rest[..7].eq_ignore_ascii_case(b"http://"))
            || (rest.len() >= 8 && rest[..8].eq_ignore_ascii_case(b"https://"));
        if is_http {
            let mut j = i;
            while j < b.len()
                && !matches!(
                    b[j],
                    b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b')' | b']' | b'}' | b'>' | b'<'
                )
            {
                j += 1;
            }
            let token = &text[i..j];
            if let Some(q) = token.find('?') {
                if q + 1 == token.len() {
                    // 已是 `...?`（后面紧跟占位符）——只可能发生在第二遍脱敏，原样保留
                    out.push_str(token);
                } else {
                    out.push_str(&text[i..i + q]);
                    out.push_str("?<redacted>");
                }
            } else {
                out.push_str(token);
            }
            i = j;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 屏蔽 `key=value` / `key: value` / `"key": "value"` 形式的敏感值。
fn mask_key_values(text: &str) -> String {
    let mut keys: Vec<(&str, bool)> = Vec::new();
    for k in AUTH_KEYS {
        keys.push((*k, true));
    }
    for k in ID_KEYS {
        keys.push((*k, false));
    }
    keys.sort_by(|a, b| b.0.len().cmp(&a.0.len()));
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < b.len() {
        let ch = text[i..].chars().next().unwrap();
        if ch.is_ascii_alphabetic() || ch == b'_' as char {
            let prev_ok = if i == 0 {
                true
            } else {
                let p = b[i - 1];
                !(p.is_ascii_alphanumeric() || p == b'_' || p == b'-')
            };
            if prev_ok {
                let rest = &text[i..];
                let rb = rest.as_bytes();
                let mut matched: Option<(&str, bool)> = None;
                for (k, auth) in &keys {
                    let kb = k.as_bytes();
                    if rb.len() >= kb.len() && rb[..kb.len()].eq_ignore_ascii_case(kb) {
                        let after = &rb[kb.len()..];
                        let after_ok = after.is_empty()
                            || !(after[0].is_ascii_alphanumeric()
                                || after[0] == b'_'
                                || after[0] == b'-');
                        if after_ok {
                            matched = Some((k, *auth));
                            break;
                        }
                    }
                }
                if let Some((k, auth)) = matched {
                    let key_end = i + k.len();
                    let mut t = key_end;
                    // JSON 形式 `"key": value`：键后紧跟同一引号，再跟冒号
                    let mut json_key_quote = 0u8;
                    if t < b.len() && (b[t] == b'"' || b[t] == b'\'') {
                        let q = b[t];
                        let mut t2 = t + 1;
                        while t2 < b.len() && (b[t2] == b' ' || b[t2] == b'\t') {
                            t2 += 1;
                        }
                        if t2 < b.len() && b[t2] == b':' {
                            json_key_quote = q;
                            t = t2;
                        }
                    }
                    if json_key_quote == 0 {
                        while t < b.len() && (b[t] == b' ' || b[t] == b'\t') {
                            t += 1;
                        }
                    }
                    if t < b.len() && (b[t] == b'=' || b[t] == b':') {
                        let mut j = t + 1;
                        // key + 空白 + 分隔符 + 分隔符后的空白原样保留
                        out.push_str(&text[i..j]);
                        while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                            out.push(b[j] as char);
                            j += 1;
                        }
                        let mut quote = 0u8;
                        if j < b.len() && (b[j] == b'"' || b[j] == b'\'') {
                            quote = b[j];
                            out.push(b[j] as char);
                            j += 1;
                        }
                        let vstart = j;
                        if quote != 0 {
                            while j < b.len()
                                && b[j] != quote
                                && b[j] != b'\n'
                                && b[j] != b'\r'
                            {
                                j += 1;
                            }
                        } else {
                            while j < b.len()
                                && !matches!(
                                    b[j],
                                    b' ' | b'\t'
                                        | b'\r'
                                        | b'\n'
                                        | b','
                                        | b';'
                                        | b')'
                                        | b']'
                                        | b'}'
                                        | b'&'
                                        | b'<'
                                        | b'>'
                                        | b'"'
                                        | b'\''
                                )
                            {
                                j += 1;
                            }
                        }
                        if j > vstart {
                            out.push_str(if auth { "<redacted>" } else { "<id>" });
                        }
                        i = j;
                        continue;
                    }
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// `X:\Users\<用户名>\...` / `X:/Users/<用户名>/...` / JSON 转义的 `X:\\Users\\<用户名>\\`
/// 中的用户名段替换成 `<user>`。
fn mask_user_paths(text: &str) -> String {
    let low = text.to_ascii_lowercase();
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < b.len() {
        let rest_low = &low[i..];
        let hit: Option<usize> = if rest_low.starts_with("users\\") {
            Some(6)
        } else if rest_low.starts_with("users/") {
            Some(6)
        } else {
            None
        };
        if let Some(_n) = hit {
            let ok_before = if i == 0 {
                true
            } else {
                matches!(
                    b[i - 1],
                    b'\\' | b'/' | b':' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b'(' | b'='
                )
            };
            if ok_before {
                out.push_str(&text[i..i + 6]);
                i += 6;
                // JSON 转义/重复分隔符：跳过并原样保留额外的 \ 或 /
                while i < b.len() && (b[i] == b'\\' || b[i] == b'/') {
                    out.push(b[i] as char);
                    i += 1;
                }
                let start = i;
                while i < b.len() {
                    let c = b[i];
                    // 用户名可能包含空格（如 `Alice Smith`）：只有后面还接着路径分隔符时才把空格算进用户名
                    if c == b' ' || c == b'\t' {
                        let mut k = i + 1;
                        let mut found_sep = false;
                        while k < b.len() {
                            let d = b[k];
                            if d == b'\\' || d == b'/' {
                                found_sep = true;
                                break;
                            }
                            if matches!(d, b'"' | b'\'' | b'\r' | b'\n' | b',' | b';' | b')' | b'}' | b'=' | b'&' | b'?') {
                                break;
                            }
                            k += 1;
                        }
                        if found_sep {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    if matches!(c, b'\\' | b'/' | b'"' | b'\'' | b'\r' | b'\n' | b',' | b';' | b')' | b'}') {
                        break;
                    }
                    i += 1;
                }
                if i > start {
                    out.push_str("<user>");
                }
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn mask_emails(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut from = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'@' {
            let mut l = i;
            while l > from
                && matches!(
                    b[l - 1],
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'%' | b'+' | b'-'
                )
            {
                l -= 1;
            }
            let mut r = i + 1;
            while r < b.len()
                && matches!(b[r], b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-')
            {
                r += 1;
            }
            let local_ok = l < i && b[i - 1] != b'.' && b[l] != b'.';
            let domain = &text[i + 1..r];
            let domain_ok = domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.');
            if local_ok && domain_ok {
                out.push_str(&text[from..l]);
                out.push_str("<email>");
                from = r;
                i = r;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[from..]);
    out
}

fn mask_macs(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < b.len() {
        if i + 17 <= b.len() {
            let sep = b[i + 2];
            if sep == b':' || sep == b'-' {
                let mut ok = true;
                for g in 0..6 {
                    let p = i + g * 3;
                    if !b[p].is_ascii_hexdigit() || !b[p + 1].is_ascii_hexdigit() {
                        ok = false;
                        break;
                    }
                    if g < 5 && b[p + 2] != sep {
                        ok = false;
                        break;
                    }
                }
                let before_ok = i == 0
                    || !(b[i - 1].is_ascii_hexdigit() || b[i - 1] == b':' || b[i - 1] == b'-');
                let after_ok = i + 17 >= b.len()
                    || !(b[i + 17].is_ascii_hexdigit() || b[i + 17] == b':' || b[i + 17] == b'-');
                if ok && before_ok && after_ok {
                    out.push_str("<mac>");
                    i += 17;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn mask_ipv4(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            let before_ok = i == 0 || !(b[i - 1].is_ascii_digit() || b[i - 1] == b'.');
            if before_ok {
                let mut j = i;
                let mut ok = true;
                for g in 0..4 {
                    let s = j;
                    while j < b.len() && b[j].is_ascii_digit() && j - s < 3 {
                        j += 1;
                    }
                    if j == s {
                        ok = false;
                        break;
                    }
                    let part = &text[s..j];
                    if part.parse::<u16>().map(|v| v > 255).unwrap_or(true) {
                        ok = false;
                        break;
                    }
                    if g < 3 {
                        if j >= b.len() || b[j] != b'.' {
                            ok = false;
                            break;
                        }
                        j += 1;
                    }
                }
                let after_ok = j >= b.len() || !(b[j].is_ascii_digit() || b[j] == b'.');
                if ok && after_ok {
                    out.push_str("<ip>");
                    i = j;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

// P2-05: 屏蔽历史日志或外部日志行中 `kw=` / `keyword=` 的关键词原文（含空格后半段），保留后继已知字段。
fn mask_search_kw_fields(text: &str) -> String {
    const DELIMS: [&str; 4] = [" sent=", " items=", " offset=", " err="];
    fn match_key(rest: &[u8]) -> Option<usize> {
        if rest.get(..7).is_some_and(|p| p.eq_ignore_ascii_case(b"keyword")) && rest.get(7) == Some(&b'=') {
            return Some(8);
        }
        if rest.get(..2).is_some_and(|p| p.eq_ignore_ascii_case(b"kw")) && rest.get(2) == Some(&b'=') {
            return Some(3);
        }
        None
    }
    let mut out = String::with_capacity(text.len());
    for raw_line in text.split_inclusive('\n') {
        let (body, eol) = if let Some(s) = raw_line.strip_suffix("\r\n") {
            (s, "\r\n")
        } else if let Some(s) = raw_line.strip_suffix('\n') {
            (s, "\n")
        } else {
            (raw_line, "")
        };
        let bytes = body.as_bytes();
        let mut i = 0usize;
        let mut last = 0usize;
        while i < body.len() {
            let boundary = i == 0 || bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'[';
            let klen = if boundary { match_key(&bytes[i..]) } else { None };
            if let Some(kl) = klen {
                let val_start = i + kl;
                let tail = &body[val_start..];
                let mut val_end = body.len();
                for d in DELIMS {
                    if let Some(p) = tail.find(d) {
                        let pos = val_start + p;
                        if pos < val_end {
                            val_end = pos;
                        }
                    }
                }
                out.push_str(&body[last..val_start]);
                out.push_str("<redacted>");
                last = val_end;
                i = val_end;
            } else {
                i += 1;
            }
        }
        out.push_str(&body[last..]);
        out.push_str(eol);
    }
    out
}

fn redact_once(text: &str) -> String {
    let mut s = mask_search_kw_fields(text);
    // 1) 当前机器上的用户目录 / 用户名 / 主机名等字面值（按词边界替换，避免误伤占位符与普通单词）
    if let Ok(up) = std::env::var("USERPROFILE") {
        let up = up.trim();
        if up.len() >= 3 {
            s = replace_ci_token(&s, up, "<USERPROFILE>");
            let fwd = up.replace('\\', "/");
            if fwd != up {
                s = replace_ci_token(&s, &fwd, "<USERPROFILE>");
            }
        }
    }
    if let (Ok(hd), Ok(hp)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
        let home = format!("{}{}", hd.trim(), hp.trim());
        if home.len() >= 3 {
            s = replace_ci_token(&s, &home, "<USERPROFILE>");
        }
    }
    if let Ok(u) = std::env::var("USERNAME") {
        let u = u.trim();
        if u.len() >= 2 && !matches!(u.to_ascii_lowercase().as_str(), "user" | "users" | "redacted") {
            s = replace_ci_token(&s, u, "<user>");
        }
    }
    if let Ok(c) = std::env::var("COMPUTERNAME") {
        let c = c.trim();
        if c.len() >= 2 {
            s = replace_ci_token(&s, c, "<computer>");
        }
    }
    if let Ok(d) = std::env::var("USERDOMAIN") {
        let d = d.trim();
        if d.len() >= 2 {
            s = replace_ci_token(&s, d, "<domain>");
        }
    }
    // 2) 结构规则
    s = scrub_urls(&s);
    s = mask_key_values(&s);
    s = mask_user_paths(&s);
    s = mask_emails(&s);
    s = mask_macs(&s);
    s = mask_ipv4(&s);
    s
}

/// 对外输出的脱敏：固定执行两遍（第二遍兜底第一遍替换后可能新拼出的敏感片段）。
pub fn sanitize(text: &str) -> String {
    let once = redact_once(text);
    redact_once(&once)
}

// ------------------------------------------------------------------ 报告组装

fn update_status_label(s: u8) -> &'static str {
    match s {
        1 => "检查中",
        2 => "已是最新",
        3 => "发现新版本",
        4 => "下载中",
        5 => "已下载可安装",
        6 => "检查失败",
        _ => "未检查",
    }
}

fn prefs_summary(p: &Prefs, dump: &mut String) {
    use std::fmt::Write as _;
    let qp = p.quality_pref.as_deref().unwrap_or("智能");
    let _ = writeln!(
        dump,
        "tray_close={} remember_window={} autostart={} perf_hud={}",
        p.tray_close, p.remember_window, p.autostart, p.perf_hud
    );
    let _ = writeln!(
        dump,
        "interp_on={} interp_quality={} interp_target={} interp_occlusion={} cas_level={} deband={} fsr_easu={}",
        p.interp_on, p.interp_quality, p.interp_target, p.interp_occlusion, p.cas_level, p.deband, p.fsr_easu
    );
    let _ = writeln!(
        dump,
        "quality_pref={} download_quality={} auto_next={} auto_replay={} clear_screen={} danmaku_on={} play_speed={:.2} volume={:.2} muted={}",
        qp, p.download_quality, p.auto_next, p.auto_replay, p.clear_screen, p.danmaku_on, p.play_speed, p.volume, p.muted
    );
    let _ = writeln!(
        dump,
        "auto_clean={} cache_cap_mb={} comment_w={:.0} remember_settings={}",
        p.auto_clean, p.cache_cap_mb, p.comment_w, p.remember_settings
    );
    let _ = writeln!(
        dump,
        "font_ui={} font_comment={} font_nav={} font_danmaku={} font_detail={} comment_avatar_level={} rail_item_level={}",
        p.font_ui, p.font_comment, p.font_nav, p.font_danmaku, p.font_detail, p.comment_avatar_level, p.rail_item_level
    );
    let _ = writeln!(
        dump,
        "auto_check_update={} notify_update={} show_whats_new={} update_channel={} update_route={} update_proxy={}",
        p.auto_check_update, p.notify_update, p.show_whats_new, p.update_channel, p.update_route, p.update_proxy
    );
}

fn runtime_summary(inp: &DiagInput) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let _ = writeln!(s, "登录状态：{}", if inp.logged_in { "已登录" } else { "未登录" });
    let _ = writeln!(
        s,
        "窗口模式：全屏={} 小窗={} 窗口客户区={}×{} 界面缩放={:.2}",
        inp.fullscreen, inp.mini, inp.window_w, inp.window_h, inp.ui_scale
    );
    let _ = writeln!(
        s,
        "显示器刷新率：显示 {:.1}Hz · 窗口 {:.1}Hz · 最高面板 {:.1}Hz",
        inp.panel_hz, inp.display_hz, inp.max_panel_hz
    );
    let _ = writeln!(s, "显卡：{}（驱动 {}）", inp.gpu_name, if inp.gpu_driver.is_empty() { "未知" } else { inp.gpu_driver });
    if !inp.ffmpeg_version.is_empty() {
        let _ = writeln!(s, "FFmpeg 运行库：{}", clip_chars(inp.ffmpeg_version, 120));
    }
    match &inp.playback.video {
        Some(v) => {
            let _ = writeln!(
                s,
                "当前播放：{}×{} · {} · {} · {:.2} fps · 音频 {} @ {}Hz",
                v.width,
                v.height,
                v.vcodec.to_uppercase(),
                if v.hw_active { "硬解" } else { "软解" },
                v.fps,
                v.acodec,
                v.sample_rate
            );
        }
        None => {
            let _ = writeln!(s, "当前播放：无");
        }
    }
    let _ = writeln!(
        s,
        "实时插帧：{} · 请求档位 {} · 运行档位 {} · 目标输出 {:.1}Hz · 实际输出 {:.1}Hz · 遮挡平滑 {}",
        if inp.interp.on { "开" } else { "关" },
        inp.interp.req_quality,
        inp.interp.run_quality,
        inp.interp.target_hz,
        inp.interp.out_hz,
        inp.interp.occlusion
    );
    let _ = writeln!(
        s,
        "画面处理：CAS={} · 去色带={} · FSR超分={} · 音频 underruns={} ring_drops={}",
        inp.interp.cas_level, inp.interp.deband, inp.interp.fsr_easu, inp.playback.audio_underruns, inp.playback.audio_ring_drops
    );
    let ch_label = crate::updater::CHANNEL_LABELS
        .get(inp.update.channel as usize)
        .copied()
        .unwrap_or("?");
    let rt_label = crate::updater::ROUTE_LABELS
        .get(inp.update.route as usize)
        .copied()
        .unwrap_or("?");
    let px_label = crate::updater::ACCEL_PROXY_LABELS
        .get(inp.update.proxy as usize)
        .copied()
        .unwrap_or("?");
    let last_check = crate::updater::fmt_local_mmdd_hhmm(inp.update.last_check);
    let _ = writeln!(
        s,
        "更新状态：{}（status={}）· 通道={} · 线路={} · 代理={} · 上次检查={} · 最新版本={} · 来源={}",
        update_status_label(inp.update.status),
        inp.update.status,
        ch_label,
        rt_label,
        px_label,
        if last_check.is_empty() { "无" } else { last_check.as_str() },
        if inp.update.new_version.is_empty() { "无" } else { inp.update.new_version.as_str() },
        if inp.update.source.is_empty() { "无" } else { inp.update.source.as_str() }
    );
    s
}

fn log_sections(inp: &DiagInput) -> String {
    let mut out = String::new();

    // 本次运行日志：优先文件；缺失/为空时退回内存环形缓冲
    let mut cur_lines = inp
        .log_current
        .as_ref()
        .map(|p| read_log_lines(p))
        .unwrap_or_default();
    let mut cur_source = "运行日志文件";
    if cur_lines.is_empty() {
        cur_lines = inp.mem_log.clone();
        cur_source = "内存日志缓冲";
    }

    let clamped_cur = clamped_lines(&cur_lines);
    // 启动段：前 HEAD_LINES 行
    let head: Vec<String> = clamped_cur.iter().take(HEAD_LINES).cloned().collect();
    out.push_str(&format!(
        "---------------- 本次运行日志 · 启动段（前 {} 行，来源：{}） ----------------\n",
        head.len(),
        cur_source
    ));
    if head.is_empty() {
        out.push_str("（无可用日志）\n");
    } else {
        out.push_str(&head_within_budget(&head, HEAD_BUDGET_CHARS));
    }

    // 末尾段：最后 TAIL_SCAN_LINES 行做 tag 节流
    let tail_win: Vec<String> = clamped_cur
        .iter()
        .rev()
        .take(TAIL_SCAN_LINES)
        .rev()
        .cloned()
        .collect();
    let (tail_kept, tail_om) = throttle_tail(
        &tail_win,
        &[("[av]", 8), ("[slow]", 8), ("[gap]", 4), ("[perfmon-stall]", 6), ("[perfmon]", 6)],
        30,
        TAIL_MAX_KEEP,
    );
    out.push_str(&format!(
        "---------------- 本次运行日志 · 末尾（{} 行，高频行已节流） ----------------\n",
        tail_kept.len()
    ));
    if tail_kept.is_empty() {
        out.push_str("（无可用日志）\n");
    } else {
        out.push_str(&lines_within_budget(&tail_kept, TAIL_BUDGET_CHARS, "…（更早日志已省略）"));
        out.push_str(&omitted_note(&tail_om));
    }

    // 上次运行日志（Rustreel.log.prev）
    let prev_lines = inp
        .log_prev
        .as_ref()
        .map(|p| read_log_lines(p))
        .unwrap_or_default();
    let prev_clamped = clamped_lines(&prev_lines);
    let prev_win: Vec<String> = prev_clamped
        .iter()
        .rev()
        .take(400)
        .rev()
        .cloned()
        .collect();
    let (prev_kept, prev_om) = throttle_tail(
        &prev_win,
        &[("[av]", 4), ("[slow]", 4), ("[gap]", 2), ("[perfmon-stall]", 3), ("[perfmon]", 3)],
        12,
        90,
    );
    out.push_str(&format!(
        "---------------- 上次运行日志 · 末尾（{} 行，来源：轮转日志） ----------------\n",
        prev_kept.len()
    ));
    if prev_kept.is_empty() {
        out.push_str("（无上次运行日志）\n");
    } else {
        out.push_str(&lines_within_budget(&prev_kept, PREV_BUDGET_CHARS, "…（更早日志已省略）"));
        out.push_str(&omitted_note(&prev_om));
    }
    out
}

/// 生成完整的诊断日志文本（已做两遍脱敏）。
pub fn build_report(inp: &DiagInput) -> String {
    use std::fmt::Write as _;
    let t = local_now();
    let mut raw = String::new();
    let _ = writeln!(raw, "================ Rustreel 诊断日志 ================");
    let _ = writeln!(raw, "【问题描述】请在这里补充遇到的现象、复现步骤与期望结果（下方内容已自动脱敏，可直接粘贴到 GitHub Issue）");
    let _ = writeln!(raw);
    let _ = writeln!(raw, "生成时间：{}", fmt_local_full(t));
    let _ = writeln!(
        raw,
        "应用版本：{}（{} 构建，{}）",
        inp.version, inp.build_profile, std::env::consts::ARCH
    );
    let _ = writeln!(raw);
    let _ = writeln!(raw, "---------------- 系统环境 ----------------");
    let _ = writeln!(raw, "系统：{}", system_summary());
    let _ = writeln!(raw, "CPU：{}", cpu_summary());
    let _ = writeln!(raw, "内存：{}", memory_summary());
    let _ = writeln!(raw);
    let _ = writeln!(raw, "---------------- 运行状态 ----------------");
    raw.push_str(&runtime_summary(inp));
    let _ = writeln!(raw);
    let _ = writeln!(raw, "---------------- 设置快照 ----------------");
    prefs_summary(inp.prefs, &mut raw);
    let _ = writeln!(raw);
    raw.push_str(&log_sections(inp));
    let _ = writeln!(raw, "---------------- 日志结束 ----------------");
    let _ = writeln!(
        raw,
        "（说明：本报告已执行两遍自动脱敏：真实用户名/主机名/路径、Cookie/Token/签名/ID、URL 查询参数、IP/MAC/邮箱均已替换为占位符。）"
    );
    sanitize(&raw)
}

// ------------------------------------------------------------------ 文件输出

/// 把报告写入指定目录（桌面），返回生成的文件路径。
/// 文件名：`Rustreel-诊断日志-YYYYMMDD-HHMMSS.txt`；同秒重名时追加 `-2`、`-3`…
pub fn write_report_in_dir(report: &str, dir: &Path) -> Result<PathBuf, String> {
    let t = local_now();
    let base = format!(
        "Rustreel-诊断日志-{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.year, t.month, t.day, t.hour, t.minute, t.second
    );
    let mut path = dir.join(format!("{}.txt", base));
    let mut n = 2u32;
    while path.exists() {
        path = dir.join(format!("{}-{}.txt", base, n));
        n += 1;
    }
    let mut body = report.replace("\r\n", "\n").replace('\r', "");
    body = body.replace('\n', "\r\n");
    if !body.ends_with("\r\n") {
        body.push_str("\r\n");
    }
    std::fs::write(&path, body.as_bytes())
        .map_err(|e| format!("写入桌面失败：{:?}", e.kind()))?;
    Ok(path)
}

/// 生成报告并写入桌面，返回（文件路径，报告文本）。
pub fn generate_to_desktop(inp: &DiagInput) -> Result<(PathBuf, String), String> {
    let dir = desktop_dir().ok_or_else(|| "找不到桌面目录".to_string())?;
    let report = build_report(inp);
    let path = write_report_in_dir(&report, &dir)?;
    Ok((path, report))
}

// ------------------------------------------------------------------ 单元测试

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_masks_paths_and_env_identity() {
        let s = r"X:\Users\Alice Smith\AppData\Local\douyin-rs\prefs.json and X:/Users/bob/foo and D:\\Users\\carol\\bar";
        let out = sanitize(s);
        assert!(!out.contains("Alice"), "out={out}");
        assert!(!out.contains("bob"), "out={out}");
        assert!(!out.contains("carol"), "out={out}");
        assert!(out.contains(r"X:\Users\<user>\AppData"), "out={out}");
        assert!(out.contains("X:/Users/<user>/foo"), "out={out}");
        assert!(out.contains(r"D:\\Users\\<user>\\bar"), "out={out}");

        if let Ok(u) = std::env::var("USERNAME") {
            let u = u.trim();
            if u.len() >= 2 && !matches!(u.to_ascii_lowercase().as_str(), "user" | "users") {
                let sample = format!("token path D:\\backup\\{}\\x.log host", u);
                let out2 = sanitize(&sample);
                assert!(!out2.to_lowercase().contains(&u.to_lowercase()), "username leaked: {out2}");
                assert!(out2.contains("<user>\\x.log"), "out2={out2}");
            }
        }
        if let Ok(c) = std::env::var("COMPUTERNAME") {
            let c = c.trim();
            if c.len() >= 2 {
                let sample = format!("hostname={} offline", c);
                let out3 = sanitize(&sample);
                assert!(!out3.to_lowercase().contains(&c.to_lowercase()), "host leaked: {out3}");
                assert!(out3.contains("<computer>"), "out3={out3}");
            }
        }
    }

    #[test]
    fn sanitize_masks_secrets_ids_urls_net_ids() {
        let sample = "cookie=sessionid=abc123; sid_tt=xyz; msToken=deadbeef&sig=1944e4eb002e9a uifid_len=160 sign_ms=0.5 aweme_id=7707257961332215091 sec_uid=MS4wLjAB uifid=secretvalue";
        let out = sanitize(sample);
        for leak in ["abc123", "xyz", "deadbeef", "1944e4eb002e9a", "7707257961332215091", "MS4wLjAB", "secretvalue"] {
            assert!(!out.contains(leak), "leak {leak}: {out}");
        }
        assert!(out.contains("uifid_len=160"), "out={out}");
        assert!(out.contains("sign_ms=0.5"), "out={out}");
        assert!(out.contains("sid_tt=<redacted>"), "out={out}");
        assert!(out.contains("aweme_id=<id>"), "out={out}");
        assert!(out.contains("sig=<redacted>"), "out={out}");

        let url = "GET https://www.douyin.com/aweme/v1/web/feed/?msToken=abc&a_bogus=zzz&device_platform=webapp 403";
        let u = sanitize(url);
        assert!(!u.contains("msToken"), "u={u}");
        assert!(!u.contains("zzz"), "u={u}");
        assert!(u.contains("https://www.douyin.com/aweme/v1/web/feed/?<redacted>"), "u={u}");

        let net = "mac=AA:BB:CC:DD:EE:FF ip=192.168.1.20 v6=2001:db8::1 mail=someone@example.com drv=32.0.15.6094 ver=1.1.5";
        let n = sanitize(net);
        assert!(!n.contains("AA:BB:CC:DD:EE:FF"), "n={n}");
        assert!(n.contains("mac=<mac>"), "n={n}");
        assert!(!n.contains("192.168.1.20"), "n={n}");
        assert!(n.contains("ip=<ip>"), "n={n}");
        assert!(n.contains("mail=<email>"), "n={n}");
        assert!(n.contains("drv=32.0.15.6094"), "driver version must stay: {n}");
        assert!(n.contains("ver=1.1.5"), "n={n}");

        // JSON 键值形式也要屏蔽
        let js = r#"{"uid":"1234567890","aweme_id":"7707257961332215091","cookie":"sess=abc","sec_uid":"MS4wLjAB","note":"keep-me"}"#;
        let j = sanitize(js);
        for leak in ["1234567890", "7707257961332215091", "sess=abc", "MS4wLjAB"] {
            assert!(!j.contains(leak), "json leak {leak}: {j}");
        }
        assert!(j.contains(r#""uid":"<id>""#), "j={j}");
        assert!(j.contains(r#""aweme_id":"<id>""#), "j={j}");
        assert!(j.contains(r#""cookie":"<redacted>""#), "j={j}");
        assert!(j.contains(r#""note":"keep-me""#), "j={j}");
        assert_eq!(j, sanitize(&j));
    }

    #[test]
    fn sanitize_is_two_pass_and_idempotent() {
        let sample = "cookie=\"msToken=abc\"; X:\\Users\\Alice\\x; https://a.b/c?token=1";
        let once = sanitize(sample);
        let twice = sanitize(&once);
        assert_eq!(once, twice);
        assert!(!once.contains("Alice"), "{once}");
        assert!(!once.contains("token=1"), "{once}");
    }

    #[test]
    fn head_budget_keeps_earliest_lines() {
        let lines = vec![
            "[boot] first".to_string(),
            format!("[feed-raw-video] {}", "u".repeat(100)),
            "[boot] later".to_string(),
        ];
        let out = head_within_budget(&lines, 20);
        assert!(out.contains("[boot] first"), "out={out}");
        assert!(!out.contains("[boot] later"), "out={out}");
        assert!(out.contains("因长度限制省略"), "out={out}");
    }

    #[test]
    fn throttle_keeps_recent_and_counts_omitted() {
        let mut lines = Vec::new();
        for i in 0..50 {
            lines.push(format!("[av] drift_ms={}", i));
        }
        lines.push("[switch] first_frame latency_ms=900".to_string());
        let (kept, om) = throttle_tail(&lines, &[("[av]", 4)], 10, 100);
        let av_kept = kept.iter().filter(|l| l.starts_with("[av]")).count();
        assert_eq!(av_kept, 4, "kept={kept:?}");
        assert!(kept.iter().any(|l| l.starts_with("[switch]")), "kept={kept:?}");
        let omitted_av = om.iter().find(|(t, _)| t == "[av]").map(|(_, n)| *n).unwrap_or(0);
        assert_eq!(omitted_av, 46);
        assert_eq!(kept.last().unwrap(), "[switch] first_frame latency_ms=900");
    }

    fn sample_input<'a>(prefs: &'a Prefs, cur: PathBuf, prev: Option<PathBuf>) -> DiagInput<'a> {
        DiagInput {
            version: "9.9.9",
            build_profile: "test",
            ffmpeg_version: "N-123-gtest",
            prefs,
            gpu_name: "Test GPU",
            gpu_driver: "1.2.3.4",
            ui_scale: 1.25,
            window_w: 1350,
            window_h: 900,
            fullscreen: false,
            mini: false,
            panel_hz: 180.0,
            max_panel_hz: 180.0,
            display_hz: 180.0,
            logged_in: false,
            interp: InterpDiag { on: true, req_quality: 1, run_quality: 1, target_hz: 90.0, out_hz: 90.0, occlusion: true, cas_level: 1, deband: 1, fsr_easu: true },
            playback: PlaybackDiag {
                video: Some(VideoDiag { width: 1920, height: 1080, vcodec: "h264".into(), acodec: "aac".into(), hw_active: true, fps: 30.0, sample_rate: 44100 }),
                audio_underruns: 2,
                audio_ring_drops: 0,
            },
            update: UpdateDiag { status: 2, channel: 0, route: 0, proxy: 0, last_check: 1_798_000_000, new_version: String::new(), source: "GitHub".into() },
            log_current: Some(cur),
            log_prev: prev,
            mem_log: vec!["[mem] fallback line aweme_id=123456 cookie=secret".into()],
        }
    }

    #[test]
    fn report_structure_and_two_pass_redaction() {
        let prefs = Prefs::default();
        let dir = std::env::temp_dir().join(format!("rustreel-diag-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cur = dir.join("cur.log");
        let mut cur_text = String::new();
        for i in 0..80 {
            cur_text.push_str(&format!("[boot] startup line {} cookie=sess_{}\n", i, i));
        }
        for i in 0..400 {
            cur_text.push_str(&format!("[av] drift_ms={} aweme_id=770725796133221509{}\n", i, i % 10));
        }
        cur_text.push_str("[switch] first_frame latency_ms=903 http://x.y/z?token=abc 192.168.1.9 AA:BB:CC:DD:EE:FF\n");
        std::fs::write(&cur, cur_text).unwrap();
        let prev = dir.join("prev.log");
        std::fs::write(&prev, "[boot] previous run line X:\\Users\\Alice\\x\n").unwrap();

        let inp = sample_input(&prefs, cur.clone(), Some(prev.clone()));
        let rep = build_report(&inp);
        assert!(rep.contains("Rustreel 诊断日志"), "missing title");
        assert!(rep.contains("【问题描述】"));
        assert!(rep.contains("---------------- 系统环境 ----------------"));
        assert!(rep.contains("---------------- 运行状态 ----------------"));
        assert!(rep.contains("---------------- 设置快照 ----------------"));
        assert!(rep.contains("本次运行日志 · 启动段"));
        assert!(rep.contains("本次运行日志 · 末尾"));
        assert!(rep.contains("上次运行日志 · 末尾"));
        assert!(rep.contains("[switch] first_frame latency_ms=903"), "tail event lost");
        assert!(rep.contains("高频重复行已节流省略"), "throttle note missing");
        // 敏感信息一律不得出现
        for leak in ["sess_", "abc", "770725796133221509", "192.168.1.9", "AA:BB:CC:DD:EE:FF", "Alice"] {
            assert!(!rep.contains(leak), "leak {leak} in report");
        }
        assert!(rep.contains("aweme_id=<id>"));
        assert!(rep.contains("http://x.y/z?<redacted>"));
        // 双遍脱敏后稳定
        assert_eq!(rep, sanitize(&rep));
        assert!(rep.chars().count() < 45_000, "report too long: {}", rep.chars().count());

        // 文件写入 CRLF + 唯一文件名
        let out = write_report_in_dir(&rep, &dir).unwrap();
        let fname = out.file_name().unwrap().to_string_lossy().to_string();
        assert!(fname.starts_with("Rustreel-诊断日志-") && fname.ends_with(".txt"), "{fname}");
        let written = std::fs::read_to_string(&out).unwrap();
        assert!(written.contains("\r\n"));
        let out2 = write_report_in_dir(&rep, &dir).unwrap();
        assert_ne!(out, out2, "same-second reports must not overwrite");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn report_uses_mem_log_when_file_missing() {
        let prefs = Prefs::default();
        let missing = std::env::temp_dir().join("rustreel-diag-no-such-file.log");
        let inp = DiagInput {
            version: "1.0.0",
            build_profile: "test",
            ffmpeg_version: "",
            prefs: &prefs,
            gpu_name: "GPU",
            gpu_driver: "",
            ui_scale: 1.0,
            window_w: 1000,
            window_h: 700,
            fullscreen: false,
            mini: false,
            panel_hz: 60.0,
            max_panel_hz: 60.0,
            display_hz: 60.0,
            logged_in: false,
            interp: InterpDiag::default(),
            playback: PlaybackDiag::default(),
            update: UpdateDiag::default(),
            log_current: Some(missing),
            log_prev: None,
            mem_log: vec!["[mem] fallback line aweme_id=123456 cookie=secret".into()],
        };
        let rep = build_report(&inp);
        assert!(rep.contains("来源：内存日志缓冲"), "source note missing");
        assert!(rep.contains("[mem] fallback line"), "mem line missing");
        assert!(!rep.contains("123456"));
        assert!(!rep.contains("secret"));
        assert!(rep.contains("当前播放：无"));
    }
}

#[cfg(test)]
mod p205_kw_tests {
    use super::*;

    #[test]
    fn p205_sanitize_masks_kw_with_spaces_before_sent() {
        let s = "[live_multi] search req kw=秘密词 后半段 sent=1";
        let out = sanitize(s);
        assert!(!out.contains("秘密词"), "{out}");
        assert!(!out.contains("后半段"), "{out}");
        assert!(out.contains("kw=<redacted> sent=1"), "{out}");
        assert_eq!(sanitize(&out), out);
    }

    #[test]
    fn p205_sanitize_masks_kw_before_err_keeps_error_detail() {
        let s = "[live_multi] search err kw=abc 中文尾 err=some error detail";
        let out = sanitize(s);
        assert!(!out.contains("abc"), "{out}");
        assert!(!out.contains("中文尾"), "{out}");
        assert!(out.contains("kw=<redacted> err=some error detail"), "{out}");
    }

    #[test]
    fn p205_sanitize_masks_keyword_and_all_four_log_shapes() {
        let s = "[live_multi] search resp kw=abc items=12 rows=3\n\
                 keyword=私密 词 items=3 rows=2\n\
                 [search] live req kw=offset关键词 offset=20 append=true\n\
                 KW=大写秘密 sent=1\n\
                 Keyword=首大写词 items=1 rows=1";
        let out = sanitize(s);
        for secret in ["abc", "私密", "offset关键词", "大写秘密", "首大写词"] {
            assert!(!out.contains(secret), "secret {secret} leaked in {out}");
        }
        assert!(out.contains("kw=<redacted> items=12 rows=3"), "{out}");
        assert!(out.contains("keyword=<redacted> items=3 rows=2"), "{out}");
        assert!(out.contains("kw=<redacted> offset=20 append=true"), "{out}");
        assert!(out.contains("KW=<redacted> sent=1"), "{out}");
        assert!(out.contains("Keyword=<redacted> items=1 rows=1"), "{out}");
        assert_eq!(sanitize(&out), out);
    }

    #[test]
    fn p205_sanitize_kw_to_eol_keeps_next_line_and_crlf() {
        let s = "kw=行尾秘密词\n[boot] next line\nkw=CRLF秘密\r\n[next] after\r\nkw=尾无后继键";
        let out = sanitize(s);
        for secret in ["行尾秘密词", "CRLF秘密", "尾无后继键"] {
            assert!(!out.contains(secret), "secret {secret} leaked in {out}");
        }
        assert!(out.contains("kw=<redacted>\n[boot] next line\n"), "{out}");
        assert!(out.contains("kw=<redacted>\r\n[next] after\r\n"), "{out}");
        assert!(out.ends_with("kw=<redacted>"), "{out}");
        assert_eq!(sanitize(&out), out);
        assert_eq!(redact_once(&out), out);
    }

    #[test]
    fn p205_sanitize_kw_empty_value_and_bracket_and_boundary() {
        let s = "[kw=括号内秘密 sent=1]\nkw= sent=2\nxkw=不应误伤 sent=1\nu=1&kw=querypart";
        let out = sanitize(s);
        assert!(!out.contains("括号内秘密"), "{out}");
        assert!(out.contains("[kw=<redacted> sent=1]"), "{out}");
        assert!(out.contains("\nkw=<redacted> sent=2\n"), "{out}");
        assert!(out.contains("xkw=不应误伤 sent=1"), "{out}");
        assert!(out.contains("u=1&kw=querypart"), "{out}");
        assert_eq!(sanitize(&out), out);
    }
}
