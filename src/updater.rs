//! 软件更新：GitHub Releases 检查、更新通道（稳定版 / 测试版）、下载线路与加速代理、
//! SHA-256 校验与安装。
//!
//! 逻辑参考 Nekodrop 的镜像更新实现并做了 Rustreel 适配：
//! - 先走 GitHub Releases API（ETag 本地缓存，304 复用），失败/限流时回退到
//!   GitHub Releases 网页（releases/latest + releases.atom）；
//! - 下载线路：自动 = GitHub → 官方镜像 → 加速代理；也可单独指定其一；
//!   「官方镜像」= GitHub API 的 release asset 下载入口（Accept: application/octet-stream，
//!   同样由 GitHub 官方 CDN 提供，不经过第三方代理）；
//! - 加速代理为内置第三方镜像前缀（gh-proxy.com / ghfast.top），格式：`{proxy}{github_url}`；
//! - 安装包必须是 `Rustreel-Setup-{版本}.exe`，必须通过 SHA-256（GitHub 发布的 digest）与版本号校验。

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

/// 更新检查与下载相关常量（仓库为公开仓库 GGBond-cer/Rustreel）。
pub const RELEASES_API: &str = "https://api.github.com/repos/GGBond-cer/Rustreel/releases?per_page=15";
pub const RELEASE_BY_TAG_API: &str = "https://api.github.com/repos/GGBond-cer/Rustreel/releases/tags/";
pub const RELEASES_ATOM: &str = "https://github.com/GGBond-cer/Rustreel/releases.atom";
pub const TAG_PREFIX: &str = "https://github.com/GGBond-cer/Rustreel/releases/tag/";
pub const DOWNLOAD_PREFIX: &str = "https://github.com/GGBond-cer/Rustreel/releases/download/";
pub const EXPANDED_ASSETS_PREFIX: &str = "https://github.com/GGBond-cer/Rustreel/releases/expanded_assets/";
pub const USER_AGENT: &str = "Rustreel-Updater";

/// 内置加速代理（按截图文案：gh-proxy.com 为首选，其余作为「其他内置代理」依次尝试）。
pub const ACCEL_PROXIES: [&str; 2] = ["https://gh-proxy.com/", "https://ghfast.top/"];
pub const ACCEL_PROXY_LABELS: [&str; 2] = ["gh-proxy.com", "ghfast.top"];

pub const CHANNEL_LABELS: [&str; 2] = ["稳定版", "测试版"];
pub const ROUTE_LABELS: [&str; 4] = [
    "自动（GitHub、官方镜像、加速代理）",
    "GitHub",
    "官方镜像",
    "加速代理",
];

/// 自动检查更新的最小间隔：每天一次。
pub const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

// ------------------------------------------------------------------ Version

/// 轻量语义化版本：三段数字 + 可选预发布标记（beta.1 等）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub nums: [u32; 3],
    pub pre: Option<String>,
}

impl Version {
    pub fn parse(raw: &str) -> Option<Version> {
        let s = raw.trim().trim_start_matches('v').trim_start_matches('V');
        if s.is_empty() {
            return None;
        }
        let s = s.split('+').next().unwrap_or(s);
        let (core, pre) = match s.split_once('-') {
            Some((a, b)) => (a, Some(b.to_string())),
            None => (s, None),
        };
        let mut it = core.split('.');
        let major: u32 = it.next()?.parse().ok()?;
        let minor: u32 = it.next().unwrap_or("0").parse().ok()?;
        let patch: u32 = it.next().unwrap_or("0").parse().ok()?;
        if it.next().is_some() {
            return None;
        }
        let pre = pre.filter(|p| !p.is_empty());
        Some(Version {
            nums: [major, minor, patch],
            pre,
        })
    }

    pub fn is_preview(&self) -> bool {
        self.pre.is_some()
    }

    /// 不带 v 前缀的版本号文本（1.2.3 / 1.2.3-beta.1）。
    pub fn text(&self) -> String {
        let base = format!("{}.{}.{}", self.nums[0], self.nums[1], self.nums[2]);
        match &self.pre {
            Some(p) => format!("{}-{}", base, p),
            None => base,
        }
    }
}

fn cmp_pre(a: &str, b: &str) -> Ordering {
    let mut ai = a.split(['.', '-', '_']);
    let mut bi = b.split(['.', '-', '_']);
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let o = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(nx), Ok(ny)) => nx.cmp(&ny),
                    _ => x.cmp(y),
                };
                if o != Ordering::Equal {
                    return o;
                }
            }
        }
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.nums.cmp(&other.nums).then_with(|| match (&self.pre, &other.pre) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => cmp_pre(a, b),
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// 把 GitHub Release 的 Markdown 说明整理成适合纯文本绘制的文案：
/// 去掉 heading 的 `#` 前缀与 `**` 加粗标记，压缩连续空行。
pub fn plain_notes(md: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut blank_run = 0usize;
    for raw in md.replace("\r\n", "\n").lines() {
        let mut line = raw.trim_end().to_string();
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            let t = trimmed.trim_start_matches('#').trim_start().to_string();
            line = t;
        }
        let line = line.replace("**", "");
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 {
                out.push(String::new());
            }
        } else {
            blank_run = 0;
            out.push(line);
        }
    }
    while out.first().map(|s| s.is_empty()).unwrap_or(false) {
        out.remove(0);
    }
    while out.last().map(|s| s.is_empty()).unwrap_or(false) {
        out.pop();
    }
    out.join("\n")
}

/// 当前构建版本（编译期 CARGO_PKG_VERSION）。
/// debug 构建支持 `RUSTREEL_UPDATE_TEST_FROM` 覆盖为旧版本号，仅用于验收更新流程（release 构建不生效）。
pub fn current_version() -> Version {
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("RUSTREEL_UPDATE_TEST_FROM") {
        if let Some(ver) = Version::parse(&v) {
            return ver;
        }
    }
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version {
        nums: [0, 0, 0],
        pre: None,
    })
}

// ------------------------------------------------------------------ Release

#[derive(Clone, Debug)]
pub struct Release {
    pub version: Version,
    /// 不带 v 前缀的版本号文本，如 1.1.5。
    pub version_text: String,
    pub notes: String,
    pub prerelease: bool,
    pub asset_name: String,
    pub size: u64,
    /// 小写 64 位十六进制；为空表示发布信息未给出校验值（下载会被拒绝）。
    pub sha256: String,
    /// GitHub 网页下载直链（github.com）。
    pub github_url: String,
    /// GitHub API asset 下载入口（官方镜像线路，Accept: application/octet-stream）。
    pub api_asset_url: Option<String>,
}

impl Release {
    pub fn install_filename(&self) -> String {
        format!("Rustreel-Setup-{}.exe", self.version_text)
    }

    pub fn has_sha256(&self) -> bool {
        self.sha256.len() == 64 && self.sha256.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

fn parse_sha256_digest(raw: Option<&str>) -> String {
    let Some(s) = raw else { return String::new() };
    let s = s.trim();
    let hex = s.strip_prefix("sha256:").unwrap_or(s);
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        hex.to_ascii_lowercase()
    } else {
        String::new()
    }
}

#[derive(Deserialize)]
struct ApiAsset {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    browser_download_url: Option<String>,
}

#[derive(Deserialize)]
struct ApiRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

fn release_from_api(r: &ApiRelease, include_preview: bool) -> Option<Release> {
    if r.draft {
        return None;
    }
    let version = Version::parse(&r.tag_name)?;
    if !include_preview && (r.prerelease || version.is_preview()) {
        return None;
    }
    let version_text = version.text();
    let expected_asset = format!("Rustreel-Setup-{}.exe", version_text);
    // 资产名必须与版本号一致（版本号校验的第一道闸）。
    let asset = r.assets.iter().find(|a| a.name == expected_asset)?;
    let github_url = match asset.browser_download_url.as_deref() {
        Some(u) if u.starts_with(DOWNLOAD_PREFIX) => u.to_string(),
        _ => format!("{}{}/{}", DOWNLOAD_PREFIX, r.tag_name, expected_asset),
    };
    let api_asset_url = asset
        .url
        .as_deref()
        .filter(|u| u.starts_with("https://api.github.com/repos/GGBond-cer/Rustreel/releases/assets/"))
        .map(|u| u.to_string())
        .or_else(|| {
            (asset.id > 0).then(|| {
                format!(
                    "https://api.github.com/repos/GGBond-cer/Rustreel/releases/assets/{}",
                    asset.id
                )
            })
        });
    let prerelease = r.prerelease || version.is_preview();
    Some(Release {
        version,
        version_text,
        notes: r.body.clone().unwrap_or_default(),
        prerelease,
        asset_name: asset.name.clone(),
        size: asset.size,
        sha256: parse_sha256_digest(asset.digest.as_deref()),
        github_url,
        api_asset_url,
    })
}

/// 从 GitHub Releases API 的 JSON 中挑选满足通道且高于当前版本的最高版本。
/// 纯函数，便于单元测试。
pub fn select_release_from_api_json(
    body: &str,
    include_preview: bool,
    installed: &Version,
) -> Result<Option<Release>, String> {
    let arr: Vec<ApiRelease> = serde_json::from_str(body).map_err(|e| format!("解析发布信息失败：{}", e))?;
    let mut best: Option<Release> = None;
    for r in &arr {
        let Some(rel) = release_from_api(r, include_preview) else { continue };
        if rel.version <= *installed {
            continue;
        }
        if best.as_ref().map(|b| rel.version > b.version).unwrap_or(true) {
            best = Some(rel);
        }
    }
    Ok(best)
}

// ------------------------------------------------------------------ 本地检查缓存

#[derive(Serialize, Deserialize, Default)]
struct ApiCache {
    etag: String,
    body: String,
}

fn api_cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join("update_api_cache.json")
}

fn read_api_cache(state_dir: &Path) -> ApiCache {
    fs::read_to_string(api_cache_path(state_dir))
        .ok()
        .and_then(|s| serde_json::from_str::<ApiCache>(&s).ok())
        .unwrap_or_default()
}

fn write_api_cache(state_dir: &Path, etag: &str, body: &str) {
    let _ = fs::create_dir_all(state_dir);
    let c = ApiCache {
        etag: etag.to_string(),
        body: body.to_string(),
    };
    if let Ok(s) = serde_json::to_string(&c) {
        let _ = fs::write(api_cache_path(state_dir), s);
    }
}

fn updater_agent(timeout_read_s: u64) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(timeout_read_s))
        .user_agent(USER_AGENT)
        .build()
}

fn http_get_string(url: &str, headers: &[(&str, &str)], timeout_read_s: u64) -> Result<(u16, String, String), String> {
    let agent = updater_agent(timeout_read_s);
    let mut req = agent.get(url);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    match req.call() {
        Ok(resp) => {
            let status = resp.status();
            let etag = resp.header("ETag").unwrap_or("").to_string();
            let body = resp.into_string().map_err(|e| format!("读取响应失败：{}", e))?;
            Ok((status, etag, body))
        }
        Err(ureq::Error::Status(code, _)) => Err(format!("HTTP {}", code)),
        Err(ureq::Error::Transport(t)) => Err(format!("网络错误：{:?}", t.kind())),
    }
}

/// 请求 GitHub Releases API；带 ETag 缓存，304 复用本地缓存；网络失败时回退到旧缓存。
fn fetch_api_json(state_dir: &Path) -> Result<String, String> {
    let cache = read_api_cache(state_dir);
    if cache.body.is_empty() {
        let _ = fs::create_dir_all(state_dir);
    }
    let agent = updater_agent(15);
    let mut req = agent
        .get(RELEASES_API)
        .set("Accept", "application/vnd.github+json")
        .set("X-GitHub-Api-Version", "2022-11-28");
    if !cache.etag.is_empty() {
        req = req.set("If-None-Match", &cache.etag);
    }
    match req.call() {
        Ok(resp) => {
            let status = resp.status();
            if status == 304 {
                if !cache.body.is_empty() {
                    return Ok(cache.body);
                }
                return Err("GitHub 返回 304 但没有本地缓存".into());
            }
            let etag = resp.header("ETag").unwrap_or("").to_string();
            let body = resp.into_string().map_err(|e| format!("读取发布信息失败：{}", e))?;
            write_api_cache(state_dir, &etag, &body);
            Ok(body)
        }
        Err(ureq::Error::Status(code, _)) => {
            if !cache.body.is_empty() {
                Ok(cache.body)
            } else {
                Err(format!("GitHub API 返回 HTTP {}", code))
            }
        }
        Err(ureq::Error::Transport(t)) => {
            if !cache.body.is_empty() {
                Ok(cache.body)
            } else {
                Err(format!("连接 GitHub 失败：{:?}", t.kind()))
            }
        }
    }
}

fn fetch_inner_string(url: &str, accept: &str) -> Result<String, String> {
    http_get_string(url, &[("Accept", accept)], 15).map(|(_, _, b)| b)
}

/// 网页回退：releases.atom 拿 tag 列表（保留原始带 v 的完整 tag），逐页确认是否预发布并按资产名解析 SHA-256。
fn check_web_fallback(include_preview: bool, installed: &Version) -> Result<Option<Release>, String> {
    check_web_fallback_with_fetcher(include_preview, installed, |url, accept| fetch_inner_string(url, accept))
}

fn check_web_fallback_with_fetcher<F>(
    include_preview: bool,
    installed: &Version,
    mut fetch: F,
) -> Result<Option<Release>, String>
where
    F: FnMut(&str, &str) -> Result<String, String>,
{
    let atom = fetch(RELEASES_ATOM, "application/atom+xml, text/xml, */*")?;
    let mut tags: Vec<(Version, String)> = Vec::new();
    let mut rest = atom.as_str();
    while let Some(pos) = rest.find("/releases/tag/") {
        let after = &rest[pos + "/releases/tag/".len()..];
        let end = after.find(|c: char| c == '"' || c == '<' || c == '&').unwrap_or(after.len());
        let tag_raw = &after[..end];
        if let Some(v) = Version::parse(tag_raw) {
            if (include_preview || !v.is_preview()) && !tags.iter().any(|(tv, _)| tv == &v) {
                // 保留完整原始 tag（如 v1.1.19），与下载直链 tag 段、Atom link tag 段的命名约定一致
                tags.push((v, tag_raw.to_string()));
            }
        }
        rest = &after[end..];
    }
    tags.sort_by(|a, b| b.0.cmp(&a.0));
    for (ver, tag) in tags {
        if ver <= *installed {
            break;
        }
        let page = format!("{}{}", TAG_PREFIX, tag);
        let html = match fetch(&page, "text/html, */*") {
            Ok(h) => h,
            Err(e) => {
                crate::logln!(
                    "[update] web fallback page fetch failed tag={} err={}",
                    tag,
                    e.chars().take(80).collect::<String>()
                );
                continue;
            }
        };
        if !include_preview && html.contains(">Pre-release</span>") {
            continue;
        }
        let version_text = ver.text();
        let asset_name = format!("Rustreel-Setup-{}.exe", version_text);
        let mut sha = String::new();
        if let Some(s) = find_sha256_in_html(&html, &asset_name) {
            sha = s;
        } else {
            // GitHub 网页把资产摘要放在 expanded_assets 片段里。
            let exp = format!("{}{}", EXPANDED_ASSETS_PREFIX, tag);
            if let Ok(eh) = fetch(&exp, "text/html, */*") {
                if let Some(s) = find_sha256_in_html(&eh, &asset_name) {
                    sha = s;
                }
            }
        }
        return Ok(Some(Release {
            version: ver.clone(),
            version_text,
            notes: String::new(),
            prerelease: ver.is_preview(),
            asset_name: asset_name.clone(),
            size: 0,
            sha256: sha,
            github_url: format!("{}{}/{}", DOWNLOAD_PREFIX, tag, asset_name),
            api_asset_url: None,
        }));
    }
    Ok(None)
}

/// 按目标资产名锚定提取所属资产块内的 `sha256:` 摘要（64 位 hex）。
/// 找不到该资产名、或其所在资产块内没有合法摘要时返回 `None`，绝不回退抓全页第一个摘要。
fn find_sha256_in_html(html: &str, asset_name: &str) -> Option<String> {
    if asset_name.is_empty() {
        return None;
    }
    let lower = html.to_ascii_lowercase();
    let needle = asset_name.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel_pos) = lower[search_from..].find(&needle) {
        let pos = search_from + rel_pos;
        let after = pos + needle.len();
        // 窗口右边界：下一个资产下载链接、下一个资产列表项 <li>、或固定上限，三者取最近者。
        // 这样窗口只覆盖当前资产块，绝不跨入下一个资产块的 sha256 区域。
        let cap_end = (pos + 8000).min(lower.len());
        let mut end = cap_end;
        for boundary in ["releases/download/", "<li>", "<li "] {
            if let Some(bp) = lower[after..cap_end].find(boundary) {
                end = end.min(after + bp);
            }
        }
        let mut from = after;
        while from < end {
            let Some(sp) = lower[from..end].find("sha256:") else { break };
            let start = from + sp + "sha256:".len();
            if start + 64 <= end {
                let cand_bytes = &bytes[start..start + 64];
                if cand_bytes.iter().all(|b| b.is_ascii_hexdigit()) {
                    // 不能紧跟其他十六进制字符（避免截断更长串的巧合）
                    let next_ok = bytes.get(start + 64).map(|b| !b.is_ascii_hexdigit()).unwrap_or(true);
                    if next_ok {
                        return Some(lower[start..start + 64].to_string());
                    }
                }
            }
            from = start;
        }
        search_from = after;
    }
    None
}

// ------------------------------------------------------------------ 检查更新

#[derive(Clone, Debug)]
pub struct CheckOutcome {
    /// 有新版本时为 Some；None 且 error 为 None 表示已是最新。
    pub release: Option<Release>,
    /// 展示用来源名（GitHub）。
    pub source: &'static str,
    /// 检查失败原因（网络异常 / 解析失败等）。
    pub error: Option<String>,
}

impl CheckOutcome {
    pub fn failed(msg: String) -> CheckOutcome {
        CheckOutcome {
            release: None,
            source: "GitHub",
            error: Some(msg),
        }
    }
}

/// 检查更新：先 GitHub API，失败回退网页。`installed` 传入当前版本（便于测试）。
pub fn check_for_update(include_preview: bool, installed: &Version, state_dir: &Path) -> CheckOutcome {
    match fetch_api_json(state_dir) {
        Ok(body) => match select_release_from_api_json(&body, include_preview, installed) {
            Ok(release) => CheckOutcome {
                release,
                source: "GitHub",
                error: None,
            },
            Err(e) => CheckOutcome::failed(e),
        },
        Err(api_err) => match check_web_fallback(include_preview, installed) {
            Ok(release) => CheckOutcome {
                release,
                source: "GitHub",
                error: None,
            },
            Err(web_err) => CheckOutcome::failed(format!("{}；网页回退也失败：{}", api_err, web_err)),
        },
    }
}

/// 从 GitHub Releases 列表 JSON 中取指定版本的说明正文。
fn notes_from_api_list(body: &str, ver: &Version) -> Option<String> {
    let arr = serde_json::from_str::<Vec<ApiRelease>>(body).ok()?;
    for r in &arr {
        if let Some(v) = Version::parse(&r.tag_name) {
            if v == *ver {
                return Some(r.body.clone().unwrap_or_default());
            }
        }
    }
    None
}

fn notes_or_placeholder(notes: String) -> String {
    if notes.trim().is_empty() {
        "该版本暂无更新说明。".to_string()
    } else {
        notes
    }
}

fn friendly_notes_error(err: String) -> String {
    if err.contains("HTTP 404") {
        "该版本更新说明尚未发布，请稍后重试".to_string()
    } else {
        err
    }
}

/// 解码 XML/HTML 常见实体（含十进制与十六进制数字实体）。
fn xml_unescape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let Some(semi) = tail.find(';') else {
            out.push_str(tail);
            return out;
        };
        if semi > 12 {
            out.push('&');
            rest = &tail[1..];
            continue;
        }
        let ent = &tail[1..semi];
        let decoded = match ent {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
            }
            _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &tail[semi + 1..];
        } else {
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

/// 把 Releases Atom 里的 HTML 正文还原成与 Markdown 接近的纯文本。
fn html_notes_to_text(html: &str) -> String {
    let mut s = String::with_capacity(html.len());
    let mut i = 0usize;
    while i < html.len() {
        if html.as_bytes()[i] == b'<' {
            if let Some(rel_end) = html[i + 1..].find('>') {
                let end = i + 1 + rel_end;
                let raw = html[i + 1..end].trim();
                let closing = raw.starts_with('/');
                let tag = raw
                    .trim_start_matches('/')
                    .split(|c: char| c.is_whitespace() || c == '/')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                match tag.as_str() {
                    "h2" => s.push_str(if closing { "\n\n" } else { "## " }),
                    "h3" => s.push_str(if closing { "\n\n" } else { "### " }),
                    "h4" => s.push_str(if closing { "\n\n" } else { "#### " }),
                    "li" => s.push_str(if closing { "\n" } else { "- " }),
                    "p" => {
                        if closing {
                            s.push_str("\n\n");
                        }
                    }
                    "br" => s.push('\n'),
                    _ => {}
                }
                i = end + 1;
                continue;
            }
        }
        let ch = html[i..].chars().next().unwrap();
        s.push(ch);
        i += ch.len_utf8();
    }
    let text = xml_unescape(&s);
    let mut lines: Vec<String> = Vec::new();
    let mut blank_run = 0usize;
    for raw in text.replace("\r\n", "\n").lines() {
        let line = raw.trim_end();
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            lines.push(line.trim_start().to_string());
        }
    }
    while lines.last().map(|s| s.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    lines.join("\n")
}

/// 从 Releases Atom XML 中按 tag 提取更新说明正文。
fn notes_from_atom_feed(atom: &str, tag: &str) -> Option<String> {
    let href_needle = format!("{}{}\"", TAG_PREFIX, tag);
    let mut rest = atom;
    while let Some(start) = rest.find("<entry>") {
        let entry_part = &rest[start..];
        let end = entry_part
            .find("</entry>")
            .map(|i| i + "</entry>".len())
            .unwrap_or(entry_part.len());
        let entry = &entry_part[..end];
        if entry.contains(&href_needle) {
            if let Some(cstart) = entry.find("<content") {
                if let Some(gt_rel) = entry[cstart..].find('>') {
                    let content_start = cstart + gt_rel + 1;
                    if let Some(cend) = entry[content_start..].find("</content>") {
                        let raw = &entry[content_start..content_start + cend];
                        let html = xml_unescape(raw);
                        let text = html_notes_to_text(&html);
                        if !text.trim().is_empty() {
                            return Some(text);
                        }
                    }
                }
            }
        }
        rest = &entry_part[end..];
    }
    None
}

fn fetch_release_notes_from_atom(tag: &str) -> Option<String> {
    let atom = fetch_inner_string(RELEASES_ATOM, "application/atom+xml, text/xml, */*").ok()?;
    notes_from_atom_feed(&atom, tag)
}

/// 从本地 API 缓存 / 刷新发布列表 / 按 tag 请求 / Atom 回退获取指定版本的更新说明。
pub fn fetch_release_notes(version_text: &str, state_dir: &Path) -> Result<String, String> {
    let ver = Version::parse(version_text).ok_or_else(|| "版本号无效".to_string())?;
    // 1) 先看本地 API 缓存里有没有这个版本（检查更新后通常直接命中，不再发请求）
    let cache = read_api_cache(state_dir);
    if let Some(notes) = notes_from_api_list(&cache.body, &ver) {
        return Ok(notes_or_placeholder(notes));
    }
    // 2) 缓存过期或尚未写入时，先刷新发布列表（同时更新检查缓存）
    if let Ok(body) = fetch_api_json(state_dir) {
        if let Some(notes) = notes_from_api_list(&body, &ver) {
            return Ok(notes_or_placeholder(notes));
        }
    }
    // 3) 按 tag 查询 GitHub API
    let tag = format!("v{}", ver.text());
    let url = format!("{}{}", RELEASE_BY_TAG_API, tag);
    match fetch_inner_string(&url, "application/vnd.github+json") {
        Ok(body) => {
            let r: ApiRelease =
                serde_json::from_str(&body).map_err(|e| format!("解析更新说明失败：{}", e))?;
            Ok(notes_or_placeholder(r.body.unwrap_or_default()))
        }
        Err(api_err) => {
            // 4) API 失败（404 / 限流 / 网络受限等）时回退到 GitHub Releases Atom
            if let Some(notes) = fetch_release_notes_from_atom(&tag) {
                return Ok(notes);
            }
            Err(friendly_notes_error(api_err))
        }
    }
}

// ------------------------------------------------------------------ 本地时间展示

#[repr(C)]
struct FileTime {
    low: u32,
    high: u32,
}

#[repr(C)]
struct SystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[link(name = "kernel32")]
extern "system" {
    fn FileTimeToLocalFileTime(lp_file_time: *const FileTime, lp_local_file_time: *mut FileTime) -> i32;
    fn FileTimeToSystemTime(lp_file_time: *const FileTime, lp_system_time: *mut SystemTime) -> i32;
}

/// 把 Unix 秒格式化为本地时间 `MM-DD HH:MM`；0 或转换失败返回空串。
pub fn fmt_local_mmdd_hhmm(unix_s: u64) -> String {
    if unix_s == 0 {
        return String::new();
    }
    let ft100 = (unix_s as u64).saturating_add(11_644_473_600).saturating_mul(10_000_000);
    let ft = FileTime {
        low: (ft100 & 0xffff_ffff) as u32,
        high: (ft100 >> 32) as u32,
    };
    unsafe {
        let mut local = FileTime { low: 0, high: 0 };
        if FileTimeToLocalFileTime(&ft, &mut local) == 0 {
            return String::new();
        }
        let mut st = SystemTime {
            year: 0,
            month: 0,
            day_of_week: 0,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
            milliseconds: 0,
        };
        if FileTimeToSystemTime(&local, &mut st) == 0 {
            return String::new();
        }
        format!("{:02}-{:02} {:02}:{:02}", st.month, st.day, st.hour, st.minute)
    }
}

// ------------------------------------------------------------------ 下载线路

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadSource {
    /// 展示用名称（GitHub / 官方镜像 / 加速代理 gh-proxy.com）。
    pub label: String,
    pub url: String,
    /// true 时需要 `Accept: application/octet-stream`（GitHub API asset 入口）。
    pub api_octet: bool,
}

/// 按「下载线路 + 加速代理选择」生成候选下载源（自动线路按 GitHub → 官方镜像 → 加速代理顺序）。
pub fn download_plan(release: &Release, route: u8, proxy_idx: usize) -> Vec<DownloadSource> {
    let github = DownloadSource {
        label: "GitHub".to_string(),
        url: release.github_url.clone(),
        api_octet: false,
    };
    let mirror = release.api_asset_url.as_ref().map(|u| DownloadSource {
        label: "官方镜像".to_string(),
        url: u.clone(),
        api_octet: true,
    });
    let mut proxies: Vec<DownloadSource> = Vec::new();
    let n = ACCEL_PROXIES.len();
    if n > 0 {
        let base_idx = proxy_idx % n;
        for k in 0..n {
            let i = (base_idx + k) % n;
            let label = format!("加速代理 {}", ACCEL_PROXY_LABELS[i]);
            let url = format!("{}{}", ACCEL_PROXIES[i], release.github_url);
            proxies.push(DownloadSource {
                label,
                url,
                api_octet: false,
            });
        }
    }
    match route.min(3) {
        0 => {
            let mut out = vec![github];
            if let Some(m) = mirror {
                out.push(m);
            }
            out.extend(proxies);
            out
        }
        1 => vec![github],
        2 => mirror.into_iter().collect(),
        _ => proxies,
    }
}

// ------------------------------------------------------------------ 下载与校验

#[derive(Clone, Debug)]
pub struct DownloadTick {
    pub percent: u8,
    pub source: String,
    pub speed_text: String,
}

fn fmt_speed(bps: f64) -> String {
    if bps >= 1024.0 * 1024.0 {
        format!("{:.1} MB/s", bps / 1048576.0)
    } else if bps >= 1024.0 {
        format!("{:.0} KB/s", bps / 1024.0)
    } else {
        format!("{:.0} B/s", bps.max(0.0))
    }
}

/// 校验发布元数据：安装包名必须是 `Rustreel-Setup-{版本}.exe` 且版本号文本合法，必须有 SHA-256。
pub fn validate_release(release: &Release) -> Result<(), String> {
    let vt = &release.version_text;
    if vt.is_empty()
        || !vt.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        || !release.asset_name.starts_with("Rustreel-Setup-")
    {
        return Err("发布信息的版本号或安装包名不合法".into());
    }
    if release.asset_name != release.install_filename() {
        return Err("安装包名与版本号不一致，已拒绝下载".into());
    }
    if !release.github_url.starts_with(DOWNLOAD_PREFIX) {
        return Err("下载地址不是 Rustreel 官方发布地址，已拒绝下载".into());
    }
    if !release.has_sha256() {
        return Err("该版本发布信息缺少 SHA-256 校验值，已拒绝下载".into());
    }
    Ok(())
}

/// 流式计算文件 SHA-256（小写十六进制）。
pub fn sha256_file(path: &Path) -> Result<String, String> {
    use ring::digest::{Context, SHA256};
    let mut f = fs::File::open(path).map_err(|e| format!("打开文件失败：{}", e))?;
    let mut ctx = Context::new(&SHA256);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取文件失败：{}", e))?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    let d = ctx.finish();
    let mut s = String::with_capacity(64);
    for b in d.as_ref() {
        s.push_str(&format!("{:02x}", b));
    }
    Ok(s)
}

fn download_one(
    src: &DownloadSource,
    part: &Path,
    release: &Release,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(DownloadTick),
) -> Result<(), String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(45))
        .user_agent(USER_AGENT)
        .build();
    let mut req = agent.get(&src.url).set("Accept", if src.api_octet { "application/octet-stream" } else { "*/*" });
    if src.api_octet {
        req = req.set("X-GitHub-Api-Version", "2022-11-28");
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(code, _)) => return Err(format!("HTTP {}", code)),
        Err(ureq::Error::Transport(t)) => return Err(format!("网络错误：{:?}", t.kind())),
    };
    let total = resp
        .header("Content-Length")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(release.size);
    let mut reader = resp.into_reader();
    let mut f = fs::File::create(part).map_err(|e| format!("无法创建临时文件：{}", e))?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut done: u64 = 0;
    let mut last_t = Instant::now();
    let mut last_done: u64 = 0;
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let tick = |done: u64, total: u64, speed: f64, last_emit: &mut Instant, progress: &mut dyn FnMut(DownloadTick)| {
        if last_emit.elapsed() >= Duration::from_millis(180) || (total > 0 && done >= total) {
            *last_emit = Instant::now();
            let pct = if total > 0 {
                (((done as f64 / total as f64) * 100.0).floor() as u32).min(100) as u8
            } else {
                0
            };
            progress(DownloadTick {
                percent: pct,
                source: src.label.clone(),
                speed_text: fmt_speed(speed),
            });
        }
    };
    loop {
        if cancel.load(AtomicOrdering::Relaxed) {
            drop(f);
            let _ = fs::remove_file(part);
            return Err("已取消下载".into());
        }
        let n = reader.read(&mut buf).map_err(|e| {
            let _ = fs::remove_file(part);
            format!("下载中断：{}", e)
        })?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n]).map_err(|e| {
            let _ = fs::remove_file(part);
            format!("写入安装包失败：{}", e)
        })?;
        done += n as u64;
        let elapsed = last_t.elapsed().as_secs_f64();
        let speed = if elapsed > 0.05 {
            let s = (done.saturating_sub(last_done)) as f64 / elapsed;
            last_t = Instant::now();
            last_done = done;
            s
        } else if elapsed > 0.0 {
            (done.saturating_sub(last_done)) as f64 / elapsed
        } else {
            0.0
        };
        tick(done, total, speed, &mut last_emit, progress);
    }
    f.flush().map_err(|e| format!("写入安装包失败：{}", e))?;
    drop(f);
    progress(DownloadTick {
        percent: 100,
        source: src.label.clone(),
        speed_text: String::new(),
    });
    Ok(())
}

/// 下载安装包：按线路依次尝试候选源，下载到 `updates_dir` 并做 SHA-256 校验。
/// 已存在且校验通过的安装包会直接复用。
pub fn download_installer(
    release: &Release,
    route: u8,
    proxy_idx: usize,
    updates_dir: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(DownloadTick),
) -> Result<PathBuf, String> {
    validate_release(release)?;
    fs::create_dir_all(updates_dir).map_err(|e| format!("无法创建更新目录：{}", e))?;
    let filename = release.install_filename();
    let final_path = updates_dir.join(&filename);
    if final_path.is_file() {
        if let Ok(sha) = sha256_file(&final_path) {
            if sha.eq_ignore_ascii_case(&release.sha256) {
                progress(DownloadTick {
                    percent: 100,
                    source: "本地缓存".to_string(),
                    speed_text: String::new(),
                });
                return Ok(final_path);
            }
        }
        let _ = fs::remove_file(&final_path);
    }
    let sources = download_plan(release, route, proxy_idx);
    if sources.is_empty() {
        return Err("当前下载线路不可用：此版本未提供官方镜像下载入口".into());
    }
    let part = updates_dir.join(format!("{}.part", filename));
    let mut errs: Vec<String> = Vec::new();
    for src in &sources {
        progress(DownloadTick {
            percent: 0,
            source: src.label.clone(),
            speed_text: String::new(),
        });
        match download_one(src, &part, release, cancel, progress) {
            Ok(()) => {
                let sha = sha256_file(&part)?;
                if !sha.eq_ignore_ascii_case(&release.sha256) {
                    let _ = fs::remove_file(&part);
                    errs.push(format!("{}：SHA-256 校验失败，安装包可能被篡改或下载不完整", src.label));
                    continue;
                }
                fs::rename(&part, &final_path).map_err(|e| format!("保存安装包失败：{}", e))?;
                return Ok(final_path);
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                if cancel.load(AtomicOrdering::Relaxed) {
                    return Err(e);
                }
                errs.push(format!("{}：{}", src.label, e));
            }
        }
    }
    Err(format!("下载失败（{}）：{}", sources.len(), errs.join("；")))
}

pub fn updates_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("updates")
}

/// 自动更新辅助脚本：
/// - 只针对发起更新的 `$AppPid` 与真实安装目录（注册表 InstallLocation / Inno Setup: App Path，
///   回退默认目录）下的 `Rustreel.exe` 进程做关闭与确认，绝不按进程名误伤其它目录的同名进程；
/// - 安装失败（非 0 退出码或启动异常）时若旧版 `Rustreel.exe` 仍在则重新拉起并弹出非隐藏错误提示；
/// - 安装成功后从真实安装目录启动新版并校正已存在且指向 Rustreel.exe 的桌面快捷方式。
fn install_update_script_content(app_pid: u32) -> String {
    r#"param(
  [string]$Installer,
  [int]$AppPid = __APP_PID__,
  [string]$InstallDirOverride = '',
  [string]$LogPath = '',
  [switch]$NoPrompt,
  [switch]$SkipShortcutUpdate
)
$ErrorActionPreference = 'Continue'
$log = if ($LogPath) { $LogPath } else { Join-Path $PSScriptRoot 'install-update.log' }
function Write-UpdateLog([string]$msg) {
  try { Add-Content -LiteralPath $log -Value ("{0:yyyy-MM-dd HH:mm:ss.fff} {1}" -f (Get-Date), $msg) -Encoding UTF8 } catch {}
}
function Get-RegistryInstallDir {
  $appId = '{8E3B2C51-6F4D-4A0E-9C7B-2D5E1F0A9B3C}_is1'
  $keys = @(
    "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$appId",
    "HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\$appId",
    "HKLM:\Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\$appId"
  )
  foreach ($k in $keys) {
    try {
      $item = Get-ItemProperty -LiteralPath $k -ErrorAction Stop
      foreach ($v in @($item.InstallLocation, $item.'Inno Setup: App Path')) {
        if ($v -and ("$v").Trim().Length -gt 0) {
          return (("$v").Trim().TrimEnd('\'))
        }
      }
    } catch {}
  }
  return ''
}

$defLocal = Join-Path $env:LOCALAPPDATA 'Programs\Rustreel'
$defPf = Join-Path $env:ProgramFiles 'Rustreel'
$candidateDirs = @()
if ($InstallDirOverride -and $InstallDirOverride.Trim().Length -gt 0) {
  $candidateDirs = @(($InstallDirOverride.Trim()).TrimEnd('\'))
} else {
  $regDir = Get-RegistryInstallDir
  if ($regDir) { $candidateDirs += $regDir }
  $candidateDirs += $defLocal
  $candidateDirs += $defPf
  $candidateDirs = @($candidateDirs | Select-Object -Unique)
}
$targetPaths = @($candidateDirs | ForEach-Object { Join-Path $_ 'Rustreel.exe' } | Select-Object -Unique)

# 仅返回 ExecutablePath 精确落在目标安装路径集合内的进程；其它路径或无法确认路径的进程一律排除。
function Get-TargetProcesses {
  $all = @(Get-CimInstance Win32_Process -Filter "Name='Rustreel.exe'" -ErrorAction SilentlyContinue)
  return @($all | Where-Object { $_.ExecutablePath -and ($targetPaths -contains $_.ExecutablePath) })
}

Write-UpdateLog ("update helper started old_pid={0} installer={1} target_paths={2}" -f $AppPid, $Installer, ($targetPaths -join ';'))
Start-Sleep -Milliseconds 250

# 第一阶段：只等发起更新的 $AppPid 退出；超时仅在确认该 PID 的 ExecutablePath 属于目标路径时才强杀。
if ($AppPid -gt 0) {
  $p1Deadline = (Get-Date).AddSeconds(8)
  while ($true) {
    $p1 = Get-Process -Id $AppPid -ErrorAction SilentlyContinue
    if (-not $p1) { break }
    if ((Get-Date) -lt $p1Deadline) {
      try { if ($p1.MainWindowHandle -ne 0) { [void]$p1.CloseMainWindow() } } catch {}
      Start-Sleep -Milliseconds 200
    } else {
      $c1 = Get-CimInstance Win32_Process -Filter ("ProcessId=" + $AppPid) -ErrorAction SilentlyContinue
      if ($c1 -and $c1.ExecutablePath -and ($targetPaths -contains $c1.ExecutablePath)) {
        Write-UpdateLog ("AppPid graceful wait timed out; force stopping AppPid={0}" -f $AppPid)
        try { Stop-Process -Id $AppPid -Force -ErrorAction SilentlyContinue } catch {}
      }
      break
    }
  }
}

# 第二阶段：只处理目标安装路径下的残留 Rustreel.exe；其它目录的同名进程不触碰。
$p2Deadline = (Get-Date).AddSeconds(12)
while ($true) {
  $tprocs = @(Get-TargetProcesses)
  if ($tprocs.Count -eq 0) { break }
  if ((Get-Date) -lt $p2Deadline) {
    foreach ($tp in $tprocs) {
      try {
        $gp = Get-Process -Id $tp.ProcessId -ErrorAction SilentlyContinue
        if ($gp -and $gp.MainWindowHandle -ne 0) { [void]$gp.CloseMainWindow() }
      } catch {}
    }
    Start-Sleep -Milliseconds 200
  } else {
    $pids = @($tprocs | ForEach-Object { $_.ProcessId })
    Write-UpdateLog ("target path graceful wait timed out; force stopping target PIDs: {0}" -f ($pids -join ','))
    foreach ($tpid in $pids) {
      try { Stop-Process -Id $tpid -Force -ErrorAction SilentlyContinue } catch {}
    }
    Start-Sleep -Milliseconds 500
    $still = @(Get-TargetProcesses)
    if ($still.Count -gt 0) {
      Write-UpdateLog ("ERROR target instance still running after force stop: {0}; aborting installer" -f (($still | ForEach-Object { $_.ProcessId }) -join ','))
      exit 2
    }
    break
  }
}

# 安装器执行：无论退出码如何都走后续处理（成功重启新版，失败恢复旧版并提示）。
$exitCode = -1
if (-not ($Installer -and (Test-Path -LiteralPath $Installer))) {
  Write-UpdateLog ("ERROR installer not found: {0}" -f $Installer)
  $exitCode = -2
} else {
  Write-UpdateLog 'target install instances fully exited; starting installer'
  try {
    $p = Start-Process -FilePath $Installer -ArgumentList '/SILENT','/NORESTART','/CLOSEAPPLICATIONS' -Wait -PassThru
    $exitCode = $p.ExitCode
    Write-UpdateLog ("installer exited code={0}" -f $exitCode)
  } catch {
    Write-UpdateLog ("installer launch failed: {0}" -f $_.Exception.Message)
    $exitCode = -1
  }
}

$foundExe = ''
foreach ($d in $candidateDirs) {
  $cand = Join-Path $d 'Rustreel.exe'
  if (Test-Path -LiteralPath $cand) { $foundExe = $cand; break }
}

if ($exitCode -eq 0) {
  if ($foundExe) {
    if (-not $SkipShortcutUpdate) {
      try {
        $ws = New-Object -ComObject WScript.Shell
        $lnk = Join-Path ([Environment]::GetFolderPath('Desktop')) 'Rustreel.lnk'
        if (Test-Path -LiteralPath $lnk) {
          $sc = $ws.CreateShortcut($lnk)
          # 仅校正原本就指向 Rustreel.exe 的快捷方式，不改动无关快捷方式
          if ($sc.TargetPath -and ([System.IO.Path]::GetFileName($sc.TargetPath) -eq 'Rustreel.exe')) {
            $dir = Split-Path -Parent $foundExe
            $dirty = $false
            if ($sc.TargetPath -ne $foundExe) { $sc.TargetPath = $foundExe; $dirty = $true }
            if ($sc.WorkingDirectory -ne $dir) { $sc.WorkingDirectory = $dir; $dirty = $true }
            if ($sc.IconLocation -and $sc.IconLocation -ne ',0' -and $sc.IconLocation -ne ($foundExe + ',0')) { $sc.IconLocation = $foundExe + ',0'; $dirty = $true }
            if ($dirty) { $sc.Save() }
          }
        }
      } catch {}
    }
    try {
      Start-Process -FilePath $foundExe
      Write-UpdateLog ("update succeeded; started new version: {0}" -f $foundExe)
    } catch {
      Write-UpdateLog ("update succeeded but restart failed: {0}" -f $_.Exception.Message)
    }
  } else {
    Write-UpdateLog 'ERROR installer exited 0 but Rustreel.exe not found in target directories'
  }
} else {
  # 失败恢复：旧版可执行文件仍在则重新拉起，并给用户明确的非隐藏错误提示（沙箱/无界面测试可传 -NoPrompt）
  $recovered = $false
  if ($foundExe) {
    try {
      Start-Process -FilePath $foundExe
      $recovered = $true
      Write-UpdateLog ("update failed (exit={0}); relaunched previous version: {1}" -f $exitCode, $foundExe)
    } catch {
      Write-UpdateLog ("update failed (exit={0}) and relaunch failed: {1}" -f $exitCode, $_.Exception.Message)
    }
  } else {
    Write-UpdateLog ("update failed (exit={0}) and no previous Rustreel.exe found to relaunch" -f $exitCode)
  }
  if (-not $NoPrompt) {
    try {
      Add-Type -AssemblyName System.Windows.Forms
      $hint = if ($recovered) { '已恢复启动原版本。' } else { '请手动从开始菜单重新启动 Rustreel。' }
      $msgText = "更新未完成（安装程序退出码 {0}）。{1}`r`n详情见日志：{2}" -f $exitCode, $hint, $log
      [void][System.Windows.Forms.MessageBox]::Show($msgText, 'Rustreel 更新', [System.Windows.Forms.MessageBoxButtons]::OK, [System.Windows.Forms.MessageBoxIcon]::Warning)
    } catch {}
  }
  exit 1
}
exit 0
"#.replace("__APP_PID__", &app_pid.to_string())
}

/// 写入安装辅助脚本并启动：等待旧实例完全退出 → 静默运行安装包 → 刷新快捷方式 → 尝试启动安装后的 Rustreel。
/// 调用方在成功后应立刻退出当前进程。
pub fn launch_installer(installer: &Path, updates_dir: &Path) -> Result<(), String> {
    let script = updates_dir.join("install-update.ps1");
    let content = install_update_script_content(std::process::id());
    fs::write(&script, content).map_err(|e| format!("写入安装脚本失败：{}", e))?;
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File"])
        .arg(&script)
        .arg("-Installer")
        .arg(installer)
        .arg("-AppPid")
        .arg(std::process::id().to_string())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("启动安装程序失败：{}", e))
}

// ------------------------------------------------------------------ 后台线程消息

#[derive(Clone, Debug)]
pub enum UpdateMsg {
    /// 检查完成（结果 + 检查时刻 Unix 秒）。
    CheckDone(CheckOutcome, u64),
    /// 下载进度。
    Download(DownloadTick),
    /// 下载结束（Ok=已校验的安装包路径）。
    DownloadDone(Result<PathBuf, String>),
    /// 更新说明加载结束（版本号, 结果）。
    Notes {
        version: String,
        body: Result<String, String>,
    },
}

// ------------------------------------------------------------------ Unit tests

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_release(ver: &str, with_mirror: bool) -> Release {
        let v = Version::parse(ver).unwrap();
        Release {
            version: v.clone(),
            version_text: v.text(),
            notes: "notes".into(),
            prerelease: v.is_preview(),
            asset_name: format!("Rustreel-Setup-{}.exe", v.text()),
            size: 123,
            sha256: "a".repeat(64),
            github_url: format!("{}v{}/Rustreel-Setup-{}.exe", DOWNLOAD_PREFIX, v.text(), v.text()),
            api_asset_url: with_mirror.then(|| "https://api.github.com/repos/GGBond-cer/Rustreel/releases/assets/1".to_string()),
        }
    }

    #[test]
    fn version_parse_and_order() {
        let a = Version::parse("v1.1.5").unwrap();
        let b = Version::parse("1.2.0-beta.1").unwrap();
        let c = Version::parse("1.2.0").unwrap();
        let d = Version::parse("1.2.0-beta.2").unwrap();
        assert!(a < b);
        assert!(b < d);
        assert!(b < c);
        assert!(d < c);
        assert_eq!(b.text(), "1.2.0-beta.1");
        assert!(Version::parse("bad").is_none());
        assert!(Version::parse("1.2.3.4").is_none());
    }

    #[test]
    fn channel_filters_prerelease() {
        let json = r#"[
            {"tag_name":"v1.2.0-beta.1","prerelease":true,"draft":false,"assets":[{"id":11,"name":"Rustreel-Setup-1.2.0-beta.1.exe","size":10,"digest":"sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","url":"https://api.github.com/repos/GGBond-cer/Rustreel/releases/assets/11","browser_download_url":"https://github.com/GGBond-cer/Rustreel/releases/download/v1.2.0-beta.1/Rustreel-Setup-1.2.0-beta.1.exe"}]},
            {"tag_name":"v1.1.5","prerelease":false,"draft":false,"assets":[{"id":10,"name":"Rustreel-Setup-1.1.5.exe","size":10,"digest":"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","url":"https://api.github.com/repos/GGBond-cer/Rustreel/releases/assets/10","browser_download_url":"https://github.com/GGBond-cer/Rustreel/releases/download/v1.1.5/Rustreel-Setup-1.1.5.exe"}]}
        ]"#;
        let cur = Version::parse("1.1.5").unwrap();
        let stable = select_release_from_api_json(json, false, &cur).unwrap();
        assert!(stable.is_none());
        let preview = select_release_from_api_json(json, true, &cur).unwrap().unwrap();
        assert_eq!(preview.version_text, "1.2.0-beta.1");
        assert!(preview.prerelease);
        // 版本号与资产名不一致的 release 应被丢弃
        let bad = json.replace("Rustreel-Setup-1.2.0-beta.1.exe", "Rustreel-Setup-9.9.9.exe");
        assert!(select_release_from_api_json(&bad, true, &cur).unwrap().is_none());
    }

    #[test]
    fn stable_after_preview_installed() {
        // 测试版切回稳定版：当前 1.2.0-beta.1，稳定版 1.2.0 应判定为更高（semver）。
        let cur = Version::parse("1.2.0-beta.1").unwrap();
        let rel = sample_release("1.2.0", false);
        assert!(rel.version > cur);
        let json = r#"[{"tag_name":"v1.2.0","prerelease":false,"draft":false,"assets":[{"id":1,"name":"Rustreel-Setup-1.2.0.exe","size":10,"digest":"sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","url":"https://api.github.com/repos/GGBond-cer/Rustreel/releases/assets/1","browser_download_url":"https://github.com/GGBond-cer/Rustreel/releases/download/v1.2.0/Rustreel-Setup-1.2.0.exe"}]}]"#;
        let some = select_release_from_api_json(json, false, &cur).unwrap().unwrap();
        assert_eq!(some.version_text, "1.2.0");
    }

    #[test]
    fn download_plan_routes() {
        let rel = sample_release("1.2.0", true);
        let auto: Vec<String> = download_plan(&rel, 0, 0).into_iter().map(|s| s.label).collect();
        assert_eq!(auto, vec!["GitHub", "官方镜像", "加速代理 gh-proxy.com", "加速代理 ghfast.top"]);
        let gh: Vec<String> = download_plan(&rel, 1, 1).into_iter().map(|s| s.label).collect();
        assert_eq!(gh, vec!["GitHub"]);
        let m: Vec<String> = download_plan(&rel, 2, 0).into_iter().map(|s| s.label).collect();
        assert_eq!(m, vec!["官方镜像"]);
        let px: Vec<String> = download_plan(&rel, 3, 1).into_iter().map(|s| s.label).collect();
        assert_eq!(px, vec!["加速代理 ghfast.top", "加速代理 gh-proxy.com"]);
        // 没有官方镜像入口时，官方镜像线路为空、自动线路自动跳过
        let no_m = sample_release("1.2.0", false);
        assert!(download_plan(&no_m, 2, 0).is_empty());
        let auto2: Vec<String> = download_plan(&no_m, 0, 0).into_iter().map(|s| s.label).collect();
        assert_eq!(auto2, vec!["GitHub", "加速代理 gh-proxy.com", "加速代理 ghfast.top"]);
        // 代理 URL 拼接格式
        let p = &download_plan(&rel, 3, 0)[0];
        assert_eq!(p.url, format!("https://gh-proxy.com/{}", rel.github_url));
    }

    #[test]
    fn validate_release_rejects_bad_metadata() {
        assert!(validate_release(&sample_release("1.2.0", true)).is_ok());
        let mut r = sample_release("1.2.0", true);
        r.sha256.clear();
        assert!(validate_release(&r).is_err());
        let mut r = sample_release("1.2.0", true);
        r.asset_name = "Rustreel-Setup-9.9.9.exe".into();
        assert!(validate_release(&r).is_err());
        let mut r = sample_release("1.2.0", true);
        r.github_url = "https://evil.example/Rustreel-Setup-1.2.0.exe".into();
        assert!(validate_release(&r).is_err());
    }

    #[test]
    fn sha256_matches_known_vector() {
        // NIST 测试向量：sha256("abc") = ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad
        let p = std::env::temp_dir().join(format!("rustreel_update_sha_test_{}.bin", std::process::id()));
        std::fs::write(&p, b"abc").unwrap();
        let got = sha256_file(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(got, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn sha_parse_and_html_extract() {
        assert_eq!(parse_sha256_digest(Some("sha256:AB")), "");
        let hex = "A".repeat(64);
        assert_eq!(parse_sha256_digest(Some(&format!("sha256:{}", hex))), "a".repeat(64));
        let html = format!(
            "<li><a href=\"/GGBond-cer/Rustreel/releases/download/v1.0.0/Rustreel-Setup-1.0.0.exe\">Rustreel-Setup-1.0.0.exe</a><td>sha256:{}</td></li>",
            "b".repeat(64)
        );
        assert_eq!(find_sha256_in_html(&html, "Rustreel-Setup-1.0.0.exe"), Some("b".repeat(64)));
        assert_eq!(find_sha256_in_html(&html, "Rustreel-Other-1.0.0.exe"), None);
        assert_eq!(find_sha256_in_html(&html, ""), None);
    }

    fn asset_li(tag: &str, asset: &str, sha_hex: Option<&str>) -> String {
        let digest = match sha_hex {
            Some(h) => format!("<details><summary>Digest</summary><span>sha256:{}</span></details>", h),
            None => "<span>No digest published</span>".to_string(),
        };
        format!(
            "<li class=\"Box-row\"><div><a href=\"/GGBond-cer/Rustreel/releases/download/{}/{}\" aria-label=\"{}\"><span>{}</span></a></div>{}</li>",
            tag, asset, asset, asset, digest
        )
    }

    #[test]
    fn sha256_in_html_binds_to_asset_name_in_any_order() {
        let setup_name = "Rustreel-Setup-9.9.9.exe";
        let zip_name = "Rustreel-9.9.9-win64-portable.zip";
        let setup_block = asset_li("v9.9.9", setup_name, Some(&"b".repeat(64)));
        let zip_block = asset_li("v9.9.9", zip_name, Some(&"a".repeat(64)));

        // ZIP 块在前、Setup 块在后（线上常见字母序）：Setup 必须拿到自己的 b 摘要而非 ZIP 的 a 摘要
        let html_zip_first = format!("<ul>{}{}</ul>", zip_block, setup_block);
        assert_eq!(find_sha256_in_html(&html_zip_first, setup_name), Some("b".repeat(64)));
        assert_eq!(find_sha256_in_html(&html_zip_first, zip_name), Some("a".repeat(64)));

        // 反序（Setup 在前、ZIP 在后）同样各自取到自己的摘要
        let html_setup_first = format!("<ul>{}{}</ul>", setup_block, zip_block);
        assert_eq!(find_sha256_in_html(&html_setup_first, setup_name), Some("b".repeat(64)));
        assert_eq!(find_sha256_in_html(&html_setup_first, zip_name), Some("a".repeat(64)));

        // 目标资产名存在但本块无摘要 -> 返回 None，绝不拿前一个或后一个资产的摘要
        let setup_no_sha = asset_li("v9.9.9", setup_name, None);
        let html_missing_own_sha1 = format!("<ul>{}{}</ul>", setup_no_sha, zip_block);
        assert_eq!(find_sha256_in_html(&html_missing_own_sha1, setup_name), None);
        let html_missing_own_sha2 = format!("<ul>{}{}</ul>", zip_block, setup_no_sha);
        assert_eq!(find_sha256_in_html(&html_missing_own_sha2, setup_name), None);

        // 65 位连续 hex 不能截断前 64 位误当合法摘要
        let bad_long = asset_li("v9.9.9", setup_name, Some(&"c".repeat(65)));
        assert_eq!(find_sha256_in_html(&bad_long, setup_name), None);
    }

    #[test]
    fn web_fallback_keeps_v_tag_continues_after_single_tag_failure_and_binds_setup_sha() {
        use std::cell::RefCell;

        let installed = Version::parse("1.1.0").unwrap();
        let atom = concat!(
            "<feed>",
            "<entry><link rel=\"alternate\" type=\"text/html\" href=\"https://github.com/GGBond-cer/Rustreel/releases/tag/v9.9.9\"/>",
            "<content type=\"html\">&lt;h2&gt;9.9.9&lt;/h2&gt;</content></entry>",
            "<entry><link rel=\"alternate\" type=\"text/html\" href=\"https://github.com/GGBond-cer/Rustreel/releases/tag/v9.9.8\"/>",
            "<content type=\"html\">&lt;h2&gt;9.9.8&lt;/h2&gt;&lt;p&gt;fallback notes ok&lt;/p&gt;</content></entry>",
            "</feed>"
        ).to_string();

        let setup_name = "Rustreel-Setup-9.9.8.exe";
        let zip_name = "Rustreel-9.9.8-win64-portable.zip";
        let expanded = format!(
            "<ul>{}{}</ul>",
            asset_li("v9.9.8", zip_name, Some(&"a".repeat(64))),
            asset_li("v9.9.8", setup_name, Some(&"b".repeat(64)))
        );

        let urls_seen: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let out = check_web_fallback_with_fetcher(false, &installed, |url, _accept| {
            urls_seen.borrow_mut().push(url.to_string());
            if url == RELEASES_ATOM {
                return Ok(atom.clone());
            }
            if url == format!("{}v9.9.9", TAG_PREFIX) {
                // 最高版本 tag 页面拉取失败：修复前 ? 直接中止整个回退
                return Err("HTTP 404".to_string());
            }
            if url == format!("{}v9.9.8", TAG_PREFIX) {
                return Ok("<html>tag v9.9.8 page</html>".to_string());
            }
            if url == format!("{}v9.9.8", EXPANDED_ASSETS_PREFIX) {
                return Ok(expanded.clone());
            }
            Err("unexpected url".to_string())
        })
        .expect("首个 tag 失败后应继续下一 tag 并返回 Ok")
        .expect("应找到 v9.9.8 更新");

        assert_eq!(out.version_text, "9.9.8");
        let tag_seg = out.github_url.strip_prefix(DOWNLOAD_PREFIX).and_then(|s| s.split('/').next()).unwrap_or("");
        assert_eq!(tag_seg, "v9.9.8", "web fallback 下载直链首段必须是保留 v 前缀的 tag");
        assert_eq!(out.github_url, format!("{}v9.9.8/Rustreel-Setup-9.9.8.exe", DOWNLOAD_PREFIX));
        assert_eq!(out.asset_name, "Rustreel-Setup-9.9.8.exe");
        assert_eq!(out.sha256, "b".repeat(64), "必须提取 Setup 资产摘要而非排在前面 ZIP 的摘要");
        assert!(validate_release(&out).is_ok());

        // 带 v 的 tag 与 Atom <link> 完整 /releases/tag/v9.9.8 匹配，更新说明可正常提取
        let notes = notes_from_atom_feed(&atom, tag_seg).expect("带 v 的 tag 必须能匹配 Atom link 提取更新说明");
        assert!(notes.contains("fallback notes ok"));

        let seen = urls_seen.borrow();
        let p998 = seen.iter().position(|u| u == &format!("{}v9.9.8", TAG_PREFIX)).expect("访问了 v9.9.8 页面");
        let p999 = seen.iter().position(|u| u == &format!("{}v9.9.9", TAG_PREFIX)).expect("先尝试了 v9.9.9 页面");
        assert!(p999 < p998, "先尝试高版本 v9.9.9，失败后再继续 v9.9.8");

        // 所有候选 tag 页面都失败时：不向上抛首个错误中止，而是走完循环返回 Ok(None)
        let all_fail = check_web_fallback_with_fetcher(false, &installed, |url, _| {
            if url == RELEASES_ATOM { Ok(atom.clone()) } else { Err("HTTP 503".to_string()) }
        });
        assert!(all_fail.unwrap().is_none());
    }

    /// 真实网络链路验证（手动运行：cargo test network_update_flow -- --ignored --nocapture）：
    /// 检查更新（API）→ 选资产 → SHA-256 → 更新说明 → GitHub 线路下载并校验。
    #[test]
    #[ignore]
    fn network_update_flow() {
        let state = std::env::temp_dir().join(format!("rustreel_upd_net_test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&state);
        let installed = Version { nums: [1, 1, 4], pre: None };
        let out = check_for_update(false, &installed, &state);
        assert!(out.error.is_none(), "检查更新失败: {:?}", out.error);
        let rel = out.release.expect("应发现比 1.1.4 更高的稳定版");
        assert_eq!(rel.version_text, "1.1.5");
        assert!(rel.has_sha256(), "发布信息缺少 SHA-256");
        assert_eq!(rel.asset_name, "Rustreel-Setup-1.1.5.exe");
        assert!(rel.api_asset_url.is_some(), "缺少官方镜像（API asset）入口");
        validate_release(&rel).expect("发布元数据校验应通过");
        let notes = fetch_release_notes("1.1.5", &state).expect("获取更新说明失败");
        assert!(!notes.trim().is_empty());
        let dir = updates_dir(&state);
        let cancel = AtomicBool::new(false);
        let mut ticks = 0u32;
        let mut last_pct = 0u8;
        let path = download_installer(&rel, 1, 0, &dir, &cancel, &mut |t| {
            ticks += 1;
            last_pct = t.percent;
        })
        .expect("GitHub 线路下载失败");
        assert!(path.is_file());
        assert_eq!(last_pct, 100);
        assert!(ticks >= 1);
        assert_eq!(sha256_file(&path).unwrap(), rel.sha256);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), rel.size);
        println!("downloaded {} bytes, ticks={}", rel.size, ticks);
        // 再次调用应直接复用已校验的本地安装包
        let again = download_installer(&rel, 1, 0, &dir, &cancel, &mut |_| {}).expect("复用本地安装包失败");
        assert_eq!(again, path);

        // 官方镜像线路（GitHub API asset 下载入口，Accept: application/octet-stream）单独验证
        let mdir = updates_dir(&state).join("mirror-test");
        let mpath = download_installer(&rel, 2, 0, &mdir, &cancel, &mut |_| {}).expect("官方镜像线路下载失败");
        assert!(mpath.is_file());
        assert_eq!(sha256_file(&mpath).unwrap(), rel.sha256);
        println!("mirror route ok: {}", mpath.display());
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn plain_notes_strips_markdown_and_trims() {
        let md = "\n\n## Rustreel 1.1.5\n\n### 主要更新\n\n- **Rustreel-Setup-1.1.5.exe**：安装包\n\n\n\n- 第二项\n\n";
        let out = plain_notes(md);
        assert_eq!(
            out,
            "Rustreel 1.1.5\n\n主要更新\n\n- Rustreel-Setup-1.1.5.exe：安装包\n\n- 第二项"
        );
        assert!(!out.contains('#'));
        assert!(!out.contains("**"));
    }

    #[test]
    fn fetch_release_notes_hits_local_api_cache() {
        let state = std::env::temp_dir().join(format!("rustreel_notes_cache_unit_test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        fs::create_dir_all(&state).unwrap();
        let api = r###"[{"tag_name":"v1.1.6","body":"old"},{"tag_name":"v1.1.7","body":"## Rustreel 1.1.7\n\n- 修复更新说明加载"}]"###;
        let cache = ApiCache {
            etag: "\"etag\"".into(),
            body: api.into(),
        };
        fs::write(api_cache_path(&state), serde_json::to_string(&cache).unwrap()).unwrap();
        let notes = fetch_release_notes("1.1.7", &state).expect("应命中本地更新缓存");
        assert!(notes.contains("Rustreel 1.1.7"));
        assert!(notes.contains("修复更新说明加载"));
        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn atom_feed_notes_fallback_converts_html() {
        let atom = r#"<feed><entry><id>tag:github.com,2008:Repository/1/v1.1.6</id><link rel="alternate" type="text/html" href="https://github.com/GGBond-cer/Rustreel/releases/tag/v1.1.6"/><content type="html">&lt;h2&gt;Rustreel 1.1.6&lt;/h2&gt;</content></entry><entry><id>tag:github.com,2008:Repository/1/v1.1.7</id><link rel="alternate" type="text/html" href="https://github.com/GGBond-cer/Rustreel/releases/tag/v1.1.7"/><content type="html">&lt;h2&gt;Rustreel 1.1.7&lt;/h2&gt;&lt;h3&gt;主要更新&lt;/h3&gt;&lt;ul&gt;&lt;li&gt;修复&lt;strong&gt;更新说明&lt;/strong&gt;加载&lt;/li&gt;&lt;li&gt;降低重影&lt;/li&gt;&lt;/ul&gt;</content></entry></feed>"#;
        let notes = notes_from_atom_feed(atom, "v1.1.7").expect("应解析 v1.1.7 的 Atom 正文");
        assert!(notes.contains("Rustreel 1.1.7"));
        assert!(notes.contains("- 修复更新说明加载"));
        assert!(notes.contains("- 降低重影"));
        assert!(!notes.contains("1.1.6"));
        assert!(!notes.contains('<'));
        let cleaned = plain_notes(&notes);
        assert_eq!(cleaned.lines().next(), Some("Rustreel 1.1.7"));
    }

    #[test]
    fn notes_error_404_is_friendly() {
        assert_eq!(
            friendly_notes_error("HTTP 404".into()),
            "该版本更新说明尚未发布，请稍后重试"
        );
        assert_eq!(friendly_notes_error("网络错误：x".into()), "网络错误：x");
    }

    #[test]
    fn update_helper_waits_for_old_instance_before_installer() {
        let script = install_update_script_content(4321);
        assert!(script.contains("[int]$AppPid = 4321"));
        // P1-20: 不再按进程名枚举全机 Rustreel，也不存在裸 Get-Process -Name 'Rustreel'
        assert!(!script.contains("Get-Process -Name 'Rustreel'"));
        assert!(script.contains("Get-CimInstance Win32_Process -Filter \"Name='Rustreel.exe'\""));
        assert!(script.contains("$targetPaths -contains $_.ExecutablePath"));
        assert!(script.contains("{8E3B2C51-6F4D-4A0E-9C7B-2D5E1F0A9B3C}_is1"));
        assert!(script.contains("InstallLocation"));
        assert!(script.contains("Inno Setup: App Path"));
        assert!(script.contains("$item.InstallLocation, $item.'Inno Setup: App Path'"));
        assert!(script.contains("CloseMainWindow"));
        assert!(script.contains("Stop-Process -Id $AppPid -Force"));
        assert!(script.contains("Stop-Process -Id $tpid -Force"));
        assert!(script.contains("aborting installer"));

        let wait_pos = script.find("target install instances fully exited").expect("应有旧实例退出确认");
        let setup_pos = script.find("Start-Process -FilePath $Installer").expect("应有安装器启动");
        assert!(wait_pos < setup_pos, "必须先确认旧实例退出，再启动安装器");
        assert!(script.contains("/SILENT"));

        // P1-20: 非 0 退出码 / 启动失败恢复旧版并提示
        assert!(script.contains("installer exited code="));
        assert!(script.contains("installer not found"));
        assert!(script.contains("if ($exitCode -eq 0)"));
        assert!(script.contains("update failed (exit={0}); relaunched previous version"));
        assert!(script.contains("已恢复启动原版本。"));
        assert!(script.contains("[System.Windows.Forms.MessageBox]::Show($msgText, 'Rustreel 更新'"));
        assert!(script.contains("exit 1"));
        assert!(script.contains("Start-Process -FilePath $foundExe"));
    }

    #[test]
    fn update_helper_launcher_args_and_default_params_unchanged() {
        // 生产入口 launch_installer 仍只传 -Installer 与 -AppPid，新增的可选参数均带默认值，不影响生产调用约定
        let src = include_str!("updater.rs");
        let anchor = format!("{}{}", "\n", "pub fn launch_installer(installer: &Path, updates_dir: &Path) -> Result<(), String> {");
        let pos = src.find(&anchor).expect("launch_installer found");
        let tail = &src[pos..pos + 1200.min(src.len() - pos)];
        assert!(tail.contains(".arg(\"-Installer\")"));
        assert!(tail.contains(".arg(\"-AppPid\")"));
        assert!(!tail.contains("InstallDirOverride"));
        assert!(!tail.contains("NoPrompt"));
        let script = install_update_script_content(77);
        assert!(script.contains("[string]$InstallDirOverride = ''"));
        assert!(script.contains("[switch]$NoPrompt"));
        assert!(script.contains("[switch]$SkipShortcutUpdate"));
        assert!(script.contains("$targetPaths -contains $c1.ExecutablePath"));
        assert!(script.contains("GetFileName($sc.TargetPath) -eq 'Rustreel.exe'"));
    }
}

#[cfg(test)]
mod updater_net_redaction_tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn updater_transport_messages_omit_url_query_and_keep_error_kind() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let _ = sock.set_read_timeout(Some(std::time::Duration::from_millis(1000)));
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf);
                let resp = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/dl/setup.exe?token=marker_tok_upd7&msToken=marker_ms_upd8\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes());
            }
        });
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(std::time::Duration::from_millis(800))
            .timeout_read(std::time::Duration::from_millis(800))
            .build();
        let err = agent
            .get(&format!("http://127.0.0.1:{}/check?msToken=marker_ms_upd0", port))
            .call()
            .expect_err("302 to refused port 1 must fail with transport error");
        srv.join().unwrap();
        match &err {
            ureq::Error::Transport(t) => {
                let e1 = format!("网络错误：{:?}", t.kind());
                let e2 = format!("连接 GitHub 失败：{:?}", t.kind());
                for s in [&e1, &e2] {
                    for bad in ["marker_tok_upd7", "marker_ms_upd8", "marker_ms_upd0", "token=", "msToken=", "?", "http://", "127.0.0.1"] {
                        assert!(!s.contains(bad), "updater error leaked {:?}: {}", bad, s);
                    }
                }
                assert!(crate::feed::Http::transport_err_kind(&err).len() > 0);
                eprintln!("[P1-18][updater] sanitized transport strings: {} | {}", e1, e2);
            }
            other => panic!("expected Transport error, got Status={}", matches!(other, ureq::Error::Status(_, _))),
        }
    }
}