//! M7：用 Windows WebView2 承载抖音官方登录页，原生界面只显示官方二维码。
//!
//! 参考同类开源实现（internal/app/web.go、internal/dy/web_login.go）：
//! - WebView2 以完整页尺寸加载 `https://www.douyin.com/user/self`，在登录弹窗期间置于客户区外，
//!   只通过只读 JS 读取官方页面当前展示的二维码 data URL 与扫码状态；原生弹窗居中绘制二维码。
//! - 官方页面出现验证码/二次验证时，才把 WebView2 移到弹窗正文区域，让用户在官方页内完成验证；
//!   验证消失后回到隐藏态继续显示二维码。
//! - 只加载官方 HTTPS 域名；弹窗和站外跳转全部拦截；不抓取/不重放登录请求，不修改官方脚本与网络行为
//!   （仅在官方二维码过期时点击页面自带的刷新控件，和用户手动刷新一致）。
//! - 登录使用应用私有持久化 Profile（`state_dir/webview2-profile`），登录收尾读取页面
//!   localStorage 里的 ticket-guard 素材（加密保存到 guard.json）；退出登录时清理该 Profile。
//!   回复凭证过期时用同一 Profile 隐藏加载官方首页，预热鼠标后静默刷新 guard 素材。

use raw_window_handle::{HandleError, HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle};
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::num::NonZeroIsize;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{PageLoadEvent, Rect as WryRect, WebContext, WebView, WebViewBuilder};
use wry::WebViewExtWindows;
use wry::WebViewBuilderExtWindows;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_COLOR, COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC,
    CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2_2, ICoreWebView2_3,
    ICoreWebView2Controller, ICoreWebView2Controller2, ICoreWebView2CookieList, ICoreWebView2Environment,
    ICoreWebView2EnvironmentOptions,
};
use webview2_com::{
    take_pwstr, AddScriptToExecuteOnDocumentCreatedCompletedHandler, ContentLoadingEventHandler,
    CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, ExecuteScriptCompletedHandler,
    GetCookiesCompletedHandler, NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, TrySuspendCompletedHandler,
};
use windows_core::{Interface as _, HSTRING, PCWSTR, PWSTR};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SetWindowPos, CS_HREDRAW,
    CS_VREDRAW, HMENU, HWND_TOP, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, WINDOW_EX_STYLE,
    WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_VISIBLE,
};

const LOGIN_URL: &str = "https://www.douyin.com/user/self";
const HOME_URL: &str = "https://www.douyin.com/";
const PROFILE_PREFIX: &str = "rustdy-webview-";
const PROFILE_DIR_NAME: &str = "webview2-profile";
const QR_POLL_MS: u64 = 200;

/// 隐藏页默认视口（逻辑 CSS 像素）：比验证弹窗内容区 960×564 更省内存，同时保留桌面响应式布局。
const DEFAULT_PAGE_VIEWPORT: (u32, u32) = (800, 450);

/// 隐藏页视口开关：`RUSTDY_PAGE_VIEWPORT=宽x高`（逻辑像素，支持不区分大小写的 `x` 分隔）。
fn parse_page_viewport(raw: &str) -> Option<(u32, u32)> {
    let s = raw.trim().to_ascii_lowercase();
    let (ws, hs) = s.split_once('x')?;
    let w: u32 = ws.trim().parse().ok()?;
    let h: u32 = hs.trim().parse().ok()?;
    if (320..=7680).contains(&w) && (180..=4320).contains(&h) {
        Some((w, h))
    } else {
        None
    }
}

/// WebView2 浏览器参数：禁止任何音频输出。wry 0.50 默认 `autoplay=true`
/// （会追加 `--autoplay-policy=no-user-gesture-required`），隐藏加载的官方首页
/// （guard-refresh / 回复页面预热页）和登录页里的视频会在后台自动播放出声，
/// 用户在看原生播放器视频时就会听到「另一个视频的声音」。这里覆盖为
/// 需用户手势才允许自动播放，并加 `--mute-audio` 静音整个 WebView2 进程组。
const WV_BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection --enable-features=RemoveRedirectionBitmap --autoplay-policy=document-user-activation-required --mute-audio";
/// 隐藏官方页专用 Chromium 参数：关闭后台/遮挡定时器节流与渲染器后台化，避免离屏 WebView2 把 JSVMP 签名与页内 fetch
/// 的内部定时器压到 ~1s 粒度（实测隐藏页首 fetch 被拖到 1.8~2.2s）。宿主窗口在屏幕外负坐标，不影响桌面显示。
const PF_BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,IntensiveWakeUpThrottling --enable-features=RemoveRedirectionBitmap --autoplay-policy=document-user-activation-required --mute-audio --disable-background-timer-throttling --disable-backgrounding-occluded-windows --disable-renderer-backgrounding";

/// 兜底注入脚本：任何 <video>/<audio> 一旦开始播放或其音量被改，立即强制静音。
/// 与 `--mute-audio` 双保险，确保后台 WebView2 页面永远不会发出声音。
const WV_MUTE_JS: &str = r#"(() => {
  const mute = (el) => { try { el.muted = true; el.defaultMuted = true; el.volume = 0; } catch (_) {} };
  const sweep = (root) => { try { if (root && root.querySelectorAll) root.querySelectorAll('video,audio').forEach(mute); } catch (_) {} };
  document.addEventListener('play', (e) => { mute(e.target); }, true);
  document.addEventListener('volumechange', (e) => { mute(e.target); }, true);
  document.addEventListener('DOMContentLoaded', () => sweep(document));
  try {
    new MutationObserver((muts) => {
      for (const m of muts) {
        for (const n of m.addedNodes) {
          if (n.nodeType !== 1) continue;
          if (n.tagName === 'VIDEO' || n.tagName === 'AUDIO') mute(n); else sweep(n);
        }
      }
    }).observe(document, { childList: true, subtree: true });
  } catch (_) {}
  sweep(document);
})();"#;

/// 应用私有持久化 WebView2 Profile 目录（与官方登录页同源；退出登录时由 shell 清理）。
pub fn profile_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(PROFILE_DIR_NAME)
}

/// 1.0.61: 当前持有持久化 Profile 的 WebView2 实例数（登录页 / 隐藏 guard 页）。
/// 缓存管理在清理网页缓存前用它判断「登录页 WebView2 是否正在使用」。
static ACTIVE_PROFILES: AtomicUsize = AtomicUsize::new(0);

pub fn profile_in_use() -> bool {
    ACTIVE_PROFILES.load(Ordering::SeqCst) > 0
}

/// WebView2 网页缓存子目录（相对 profile_dir 下 `EBWebView/Default`）。
/// 只包含可用资源缓存；IndexedDB / Local Storage / Network / History 等会话数据不动。
pub const WV_CACHE_SUBDIRS: [&str; 6] = [
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "Service Worker",
];

pub fn web_cache_dirs(profile_root: &Path) -> Vec<PathBuf> {
    let base = profile_root.join("EBWebView").join("Default");
    WV_CACHE_SUBDIRS.iter().map(|d| base.join(d)).collect()
}

/// 1.0.61: 清空 WebView2 网页缓存（逐文件删除，保留目录骨架与会话数据）。
/// 返回 (释放字节, 被占用/删除失败跳过数)；登录态 cookie 等会话数据不在此列。
pub fn clear_web_cache(profile_root: &Path) -> (u64, usize) {
    let mut freed = 0u64;
    let mut skipped = 0usize;
    for dir in web_cache_dirs(profile_root) {
        let (f, s) = remove_files_under(&dir);
        freed += f;
        skipped += s;
    }
    (freed, skipped)
}

fn remove_files_under(root: &Path) -> (u64, usize) {
    fn walk(dir: &Path, files: &mut Vec<PathBuf>, dirs: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                dirs.push(p.clone());
                walk(&p, files, dirs);
            } else if md.is_file() {
                files.push(p);
            }
        }
    }
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    walk(root, &mut files, &mut dirs);
    let mut freed = 0u64;
    let mut skipped = 0usize;
    for f in files {
        let sz = fs::metadata(&f).map(|m| m.len()).unwrap_or(0);
        if fs::remove_file(&f).is_ok() {
            freed += sz;
        } else {
            skipped += 1;
        }
    }
    // 只删除已经变空的子目录，保留 Cache 等顶层目录骨架。
    for d in dirs.iter().rev() {
        let _ = fs::remove_dir(d);
    }
    (freed, skipped)
}

/// 退出登录/重新登录前同步清理持久化 Profile（WebView2 未占用时通常一次成功）。
/// 返回 false 表示目录仍被占用（调用方应提示重试，避免复用旧登录态）。
pub fn reset_persistent_profile(dir: &Path) -> bool {
    if !dir.exists() {
        return true;
    }
    let t0 = Instant::now();
    for i in 0..25 {
        if fs::remove_dir_all(dir).is_ok() || !dir.exists() {
            crate::logln!(
                "[weblogin] persistent profile reset ok after {}ms",
                t0.elapsed().as_millis()
            );
            return true;
        }
        if i == 0 {
            // WebView2 进程退出可能稍慢，短暂等待后重试。
            std::thread::sleep(Duration::from_millis(40));
        } else {
            std::thread::sleep(Duration::from_millis(80));
        }
    }
    crate::logln!(
        "[weblogin] persistent profile reset failed (still locked) after {}ms",
        t0.elapsed().as_millis()
    );
    false
}

#[derive(Debug, Clone)]
pub enum WebLoginEvent {
    PageStarted(String),
    PageLoaded(String),
    Blocked(String),
}

/// 官方登录页 DOM 读取结果（只读；不改变官方请求与脚本行为）。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct QrState {
    #[serde(default)]
    pub src: String,
    #[serde(default)]
    pub scanned: bool,
    #[serde(default)]
    pub expired: bool,
    #[serde(default)]
    pub verify: bool,
    #[serde(default, rename = "signedIn")]
    pub signed_in: bool,
    #[serde(default)]
    pub error: String,
}

struct HostHwnd(HWND);

impl HasWindowHandle for HostHwnd {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let nz = NonZeroIsize::new(self.0 .0 as isize).ok_or(HandleError::Unavailable)?;
        let raw = RawWindowHandle::Win32(Win32WindowHandle::new(nz));
        // SAFETY: host HWND belongs to the UI thread and outlives this borrowed handle.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

pub fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port.split(']').next().unwrap_or("").trim_start_matches('[')
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// Only official Douyin HTTPS pages may navigate in the login webview.
pub fn is_official_url(url: &str) -> bool {
    if !url.starts_with("https://") {
        return false;
    }
    let h = host_of(url);
    h == "douyin.com"
        || h.ends_with(".douyin.com")
        || h == "iesdouyin.com"
        || h.ends_with(".iesdouyin.com")
}


fn physical_rect(rect: (f32, f32, f32, f32), scale: f32) -> (i32, i32, i32, i32) {
    let (x, y, w, h) = rect;
    (
        (x * scale).round() as i32,
        (y * scale).round() as i32,
        (w * scale).round().max(1.0) as i32,
        (h * scale).round().max(1.0) as i32,
    )
}

/// Remove leftover one-shot WebView2 profiles from earlier interrupted runs.
pub fn sweep_stale_profiles() {
    let base = std::env::temp_dir();
    let Ok(rd) = fs::read_dir(&base) else { return };
    let mut removed = 0u32;
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        if name.starts_with(PROFILE_PREFIX) && fs::remove_dir_all(ent.path()).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        crate::logln!("[weblogin] removed {} stale temporary profile(s)", removed);
    }
}


/// 只读扫描官方登录页 DOM：返回官方二维码 data URL 与扫码/过期/验证状态。
/// 严格对齐官方扫码组件 DOM 契约（仅读 DOM、不改官方请求与脚本）：
/// - 过期只认可见的 `#douyin_login_comp_scan_code_qrcode_expired`（或严格限定在二维码框内的短失效文案），
///   不再向上爬 4 层父容器匹配 `失效|过期`（避免把说明文字误判为过期）；
/// - 不在 JS 内自动点击「刷新」：官方 `checkQrconnect` 遇到 status=4/5 本就会自动静默换码最多 5 次，
///   盲目高频点击会干扰官方换 token 节奏并诱发风控；刷新统一由 Rust 手动按钮 + 有界自动兜底控制；
/// - 优先取 `#douyin_login_comp_scan_code_qrcode img[aria-label="二维码"]`；跨域 https 图先走 canvas 快路径，
///   污染抛错时回退 `fetch(no-cors)` -> `FileReader` 异步写入缓存（opaque 响应字节仍可读），规避 canvas 污染拿不到图。
const QR_STATE_JS: &str = r##"(function () {
try {
  const visDeep = e => {
    if (!e) return false;
    const r = e.getBoundingClientRect();
    if (!(r.width > 0 && r.height > 0)) return false;
    let cur = e;
    for (let i = 0; i < 8 && cur && cur.nodeType === 1; i++) {
      const cs = getComputedStyle(cur);
      if (cs.display === "none" || cs.visibility === "hidden" || cs.opacity === "0") return false;
      cur = cur.parentElement;
    }
    return true;
  };
  const captchaFrameSelector = "iframe[src*='/verifycenter/captcha/']";
  const captchaSelector = captchaFrameSelector + ", #vc_captcha_wrapper, .captcha_verify_container, .vc-captcha-verify-container, #secsdk-captcha-drag-wrapper";
  const secondVerifySelector = "#uc-second-verify *, .second-verify-mask, [class*='second_verify_mask'], [class*='face_auth_mask'], .vc-second-valid-container, .vc-second-valid-mask";
  const captchaHidden = [...document.querySelectorAll(captchaFrameSelector)].some(e => getComputedStyle(e).visibility === "hidden");
  const hasCaptcha = captchaHidden || [...document.querySelectorAll(captchaSelector)].some(visDeep)
    || [...document.querySelectorAll("#captcha_container > *")].some(e => e.id !== "nocaptcha-container" && !e.classList.contains("nocaptcha-container") && visDeep(e));
  const hasSecondVerify = [...document.querySelectorAll(secondVerifySelector)].some(visDeep);

  const root = document.getElementById("douyin_login_comp_scan_code");
  const qrBox = document.getElementById("douyin_login_comp_scan_code_qrcode");
  const expiredEl = document.getElementById("douyin_login_comp_scan_code_qrcode_expired");
  const hasExpiredControl = visDeep(expiredEl);

  let expiredByText = false;
  if (!hasExpiredControl && qrBox && visDeep(qrBox)) {
    const leaves = [...qrBox.querySelectorAll("p, span, div")].filter(e => e.children.length === 0 && visDeep(e));
    expiredByText = leaves.some(e => {
      const t = (e.textContent || "").trim();
      return t.length <= 24 && /二维码.*(失效|过期)|^(失效|过期|已过期|点击刷新)$/.test(t);
    });
  }
  const expired = !hasCaptcha && !hasSecondVerify && (hasExpiredControl || expiredByText);

  const dims = e => {
    const r = e.getBoundingClientRect();
    return { w: r.width || e.naturalWidth || 0, h: r.height || e.naturalHeight || 0 };
  };
  const isSquare = (w, h) => w >= 80 && h >= 80 && w <= 500 && Math.abs(w - h) <= Math.max(10, w * 0.12);

  if (!window.__rdyQrCache || typeof window.__rdyQrCache !== "object") window.__rdyQrCache = {};
  const cache = window.__rdyQrCache;
  const cachePut = (k, v) => {
    cache[k] = v;
    const ks = Object.keys(cache);
    while (ks.length > 8) { delete cache[ks.shift()]; }
  };
  const fetchConvert = url => {
    cachePut(url, "loading");
    fetch(url, { mode: "no-cors", credentials: "include", cache: "force-cache" })
      .then(resp => resp.blob())
      .then(blob => new Promise((resolve, reject) => {
        const fr = new FileReader();
        fr.onload = () => resolve(String(fr.result || ""));
        fr.onerror = reject;
        fr.readAsDataURL(blob);
      }))
      .then(dataUrl => {
        const comma = dataUrl.indexOf(",");
        if (dataUrl.startsWith("data:") && comma > 0) {
          const semi = dataUrl.indexOf(";");
          const metaPart = semi > 5 ? dataUrl.slice(5, semi).toLowerCase() : "";
          const mime = (metaPart.indexOf("jpeg") >= 0 || metaPart.indexOf("jpg") >= 0) ? "image/jpeg" : "image/png";
          cachePut(url, "data:" + mime + ";base64," + dataUrl.slice(comma + 1));
        } else {
          delete cache[url];
        }
      })
      .catch(() => { delete cache[url]; });
  };
  const toDataUrl = img => {
    try {
      const s = (img.currentSrc || img.src || "").trim();
      if (!s) return "";
      if (s.startsWith("data:image/")) return s;
      const hit = cache[s];
      if (typeof hit === "string" && hit.startsWith("data:image/")) return hit;
      if (img.complete && (img.naturalWidth || 0) >= 80) {
        try {
          const cv = document.createElement("canvas");
          cv.width = img.naturalWidth;
          cv.height = img.naturalHeight;
          cv.getContext("2d").drawImage(img, 0, 0);
          const out = cv.toDataURL("image/png");
          if (out && out.length > 200) { cachePut(s, out); return out; }
        } catch (err) {}
      }
      if (hit !== "loading") fetchConvert(s);
    } catch (e) {}
    return "";
  };
  const tryImg = im => {
    if (!im || !visDeep(im)) return "";
    const d = dims(im);
    if (!isSquare(d.w, d.h)) return "";
    return toDataUrl(im);
  };

  let qrEl = null;
  let qrSrc = "";
  if (!hasCaptcha && !hasSecondVerify) {
    if (qrBox && visDeep(qrBox)) {
      for (const im of [...qrBox.querySelectorAll("img")]) {
        const out = tryImg(im);
        if (out) { qrEl = im; qrSrc = out; break; }
        if (!qrEl) qrEl = im;
      }
      if (!qrSrc) {
        const cv = [...qrBox.querySelectorAll("canvas")].find(c => visDeep(c) && isSquare(c.width, c.height));
        if (cv) {
          try { const out = cv.toDataURL("image/png"); if (out && out.length > 200) { qrSrc = out; qrEl = cv; } } catch (e) {}
        }
      }
    }
    if (!qrSrc) {
      for (const im of [...document.querySelectorAll("img[aria-label='二维码']")]) {
        const out = tryImg(im);
        if (out) { qrEl = im; qrSrc = out; break; }
      }
    }
    if (!qrSrc) {
      const fallback = [...document.querySelectorAll("img")].find(im => {
        if (!visDeep(im) || !im.src || !im.src.startsWith("data:image/")) return false;
        if (im.closest("#douyin_login_comp_scan_code_avatar, [class*='avatar']")) return false;
        const d = dims(im);
        if (!isSquare(d.w, d.h)) return false;
        const meta = (im.className || "") + " " + (im.id || "") + " " + (im.parentElement ? ((im.parentElement.id || "") + " " + (im.parentElement.className || "")) : "");
        return /qr|qrcode|scan/i.test(meta);
      });
      if (fallback) { qrEl = fallback; qrSrc = fallback.src; }
    }
  }

  if (!qrEl && !expired && !hasCaptcha && !hasSecondVerify && document.readyState !== "loading") {
    const now = Date.now();
    if (!window.__rdyLastTabClick || now - window.__rdyLastTabClick > 4000) {
      const landing = document.getElementById("douyin_login_landing_flat_container");
      const scope = landing || document;
      const tab = [...scope.querySelectorAll("div, span, li, button")].find(e => {
        if (e.tagName === "A" || e.closest("a") || e.children.length > 0) return false;
        return (e.textContent || "").trim() === "扫码登录" && visDeep(e);
      });
      if (tab) {
        window.__rdyLastTabClick = now;
        try { tab.click(); } catch (e) {}
      }
    }
  }

  const body = document.body ? (document.body.innerText || "") : "";
  const scanAvatar = document.getElementById("douyin_login_comp_scan_code_avatar");
  const scanDesc = document.getElementById("douyin_login_comp_scan_code_avatar_desc_id");
  const scanText = visDeep(scanDesc) ? (scanDesc.innerText || "") : "";
  const rootText = root ? (root.innerText || "") : "";
  const profile = document.readyState === "complete" && /抖音号/.test(body) && !/未登录|扫码登录/.test(body);
  const verifyText = /身份验证|安全验证|短信验证|二次验证|扫码验证|刷脸验证|验证身份|验证登录密码|接收短信验证码|请使用验证码登录|本次登录需|当前账号未激活/.test(body);
  const verify = hasCaptcha || hasSecondVerify || (!qrEl && !profile && !expired && verifyText);
  const scanned = !expired && !verify && (
    visDeep(scanAvatar)
    || /需在.{1,12}上进行确认|扫码成功|手机上确认/.test(scanText + "\n" + rootText)
  );
  const signedIn = !qrSrc && !verify && !scanned && !expired && profile;
  return JSON.stringify({ src: qrSrc, scanned: scanned, expired: expired, verify: verify, signedIn: signedIn, captchaHidden: captchaHidden, error: "" });
} catch (err) {
  return JSON.stringify({ src: "", scanned: false, expired: false, verify: false, signedIn: false, captchaHidden: false, error: String((err && err.message) || err) });
}
})()"##;

/// 手动/自动原地刷新二维码（过期遮罩存在时）：清图片转码缓存并点击官方过期遮罩触发官方 `onRefresh`。
const QR_REFRESH_JS: &str = r##"(function () {
try {
  window.__rdyQrCache = {};
  const ex = document.getElementById("douyin_login_comp_scan_code_qrcode_expired");
  if (ex) {
    const r = ex.getBoundingClientRect();
    const cs = getComputedStyle(ex);
    if (r.width > 0 && r.height > 0 && cs.display !== "none" && cs.visibility !== "hidden") {
      ex.click();
      return "clicked-official-expired";
    }
  }
  return "no-expired-control";
} catch (err) { return "err"; }
})()"##;

/// 轻量像素级校验，防止把方形头像、灰底骨架占位图误当二维码画到登录卡片上。
/// `px` 为 premultiplied BGRA（WIC `wic_decode_file_impl` 输出）。
pub fn qr_image_looks_valid(w: u32, h: u32, px: &[u8]) -> bool {
    if w < 96 || h < 96 {
        return false;
    }
    let diff = (w as i32 - h as i32).unsigned_abs() as u32;
    if diff > (w.max(h) / 10).max(4) {
        return false;
    }
    let total = (w as usize).saturating_mul(h as usize);
    if px.len() < total.saturating_mul(4) || total == 0 {
        return false;
    }
    let step = (total / 4096).max(1);
    let mut dark = 0usize;
    let mut light = 0usize;
    let mut samples = 0usize;
    let mut idx = 0usize;
    while idx < total {
        let o = idx * 4;
        let a = px[o + 3] as u32;
        let r = px[o + 2] as u32;
        let lum = (r * a + 255 * (255 - a)) / 255;
        if lum < 80 {
            dark += 1;
        } else if lum > 200 {
            light += 1;
        }
        samples += 1;
        idx += step;
    }
    if samples == 0 {
        return false;
    }
    dark * 100 >= samples * 6 && light * 100 >= samples * 15
}

fn parse_qr_raw(raw: &str) -> Result<QrState, String> {
    let t = raw.trim();
    if t.is_empty() || t == "null" || t == "\"\"" {
        return Err("页面尚未返回二维码状态".to_string());
    }
    let body = match serde_json::from_str::<String>(t) {
        Ok(inner) => inner,
        Err(_) => t.to_string(),
    };
    let st: QrState = serde_json::from_str(&body).map_err(|e| format!("解析二维码状态失败：{}", e))?;
    if !st.error.is_empty() {
        return Err(format!("页面二维码读取失败：{}", st.error));
    }
    Ok(st)
}

/// 只读页面 localStorage 里的 ticket-guard 素材（不修改官方 SDK、不注入请求钩子）。
/// 结构与参考实现的 `RefreshGuard` 一致：crypt/sign 的 `.data` 需要再 JSON.parse 一次。
const GUARD_STATE_JS: &str = r##"(function () {
try {
  const j = (k) => JSON.parse(localStorage.getItem(k) || "null");
  const cr = j("security-sdk/s_sdk_crypt_sdk");
  const s = j("security-sdk/s_sdk_sign_data_key/web_protect");
  const v = j("security-sdk/s_sdk_server_cert_key");
  if (!cr || !s || !v) return JSON.stringify(null);
  const cd = JSON.parse(cr.data), sd = JSON.parse(s.data);
  const out = { ticket: sd.ticket || "", ts_sign: sd.ts_sign || "", private_key: cd.ec_privateKey || "", server_cert: v.cert || "" };
  if (!out.ticket || !out.ts_sign || !out.private_key || !out.server_cert) return JSON.stringify(null);
  return JSON.stringify(out);
} catch (err) {
  return JSON.stringify({ error: String((err && err.message) || err) });
}
})()"##;

/// 隐藏页预热：给文档一次鼠标移动，避免安全 SDK 把页面请求 held back。
/// 实测：文档收到 mousemove 后约 0.3s 才放行页面请求。
const POINTER_WARM_JS: &str = r##"(function () {
try {
  const w = Math.max(1, window.innerWidth || 800), h = Math.max(1, window.innerHeight || 600);
  const cx = Math.floor(w / 2), cy = Math.floor(h / 2);
  const opts = { bubbles: true, cancelable: true, view: window, clientX: cx, clientY: cy, screenX: cx, screenY: cy };
  const targets = [document, document.documentElement, document.body, window];
  for (const type of ["pointermove", "mousemove", "mouseover"]) {
    for (const t of targets) {
      try { if (t) t.dispatchEvent(new MouseEvent(type, opts)); } catch (e) {}
    }
  }
  return "1";
} catch (err) {
  return "0";
}
})()"##;

fn parse_guard_raw(raw: &str) -> Result<Option<crate::guard::GuardMaterial>, String> {
    let t = raw.trim();
    if t.is_empty() || t == "null" || t == "\"null\"" {
        return Ok(None);
    }
    let body = match serde_json::from_str::<String>(t) {
        Ok(inner) => inner,
        Err(_) => t.to_string(),
    };
    let body = body.trim();
    if body.is_empty() || body == "null" {
        return Ok(None);
    }
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("解析 guard 素材失败：{}", e))?;
    if let Some(err) = v.get("error").and_then(|x| x.as_str()) {
        return Err(format!("页面读取 guard 失败：{}", err));
    }
    let m: crate::guard::GuardMaterial =
        serde_json::from_value(v).map_err(|e| format!("解析 guard 字段失败：{}", e))?;
    if m.ticket.is_empty() || m.ts_sign.is_empty() || m.private_key.is_empty() || m.server_cert.is_empty() {
        return Ok(None);
    }
    Ok(Some(m))
}

pub fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let mut pad = 0usize;
    for b in s.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad += 1;
            continue;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err(format!("base64 非法字符：0x{:02x}", b)),
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    if bits > 4 {
        return Err("base64 长度非法".to_string());
    }
    let _ = pad;
    Ok(out)
}

/// 将官方页面返回的 data:image/...;base64,... 解码为 PNG 字节，供 WIC 解码为 BGRA。
pub fn data_url_image_bytes(src: &str) -> Result<Vec<u8>, String> {
    let rest = src.strip_prefix("data:").ok_or_else(|| "不是 data URL".to_string())?;
    let (meta, payload) = rest.split_once(',').ok_or_else(|| "data URL 缺少逗号".to_string())?;
    if !meta.starts_with("image/") {
        return Err(format!("不是图片 data URL：{}", meta));
    }
    if meta.contains(";base64") {
        base64_decode(payload)
    } else {
        // data URL 允许百分号编码；二维码通常是 base64 PNG，这里做最小解码兜底。
        let mut out = Vec::with_capacity(payload.len());
        let bs = payload.as_bytes();
        let mut i = 0;
        while i < bs.len() {
            if bs[i] == b'%' && i + 2 < bs.len() {
                let hex = std::str::from_utf8(&bs[i + 1..i + 3]).map_err(|_| "百分号编码非法".to_string())?;
                let v = u8::from_str_radix(hex, 16).map_err(|_| "百分号编码非法".to_string())?;
                out.push(v);
                i += 3;
            } else {
                out.push(bs[i]);
                i += 1;
            }
        }
        Ok(out)
    }
}

pub struct WebLogin {
    webview: Option<WebView>,
    host: HWND,
    events_rx: Receiver<WebLoginEvent>,
    opened_at: Instant,
    last_cookie_poll: Instant,
    cookie_tx: Sender<Result<Vec<(String, String)>, String>>,
    cookie_rx: Receiver<Result<Vec<(String, String)>, String>>,
    cookie_inflight_since: Option<Instant>,
    qr_tx: Sender<String>,
    qr_rx: Receiver<String>,
    qr_inflight_since: Option<Instant>,
    last_qr_poll: Instant,
    guard_tx: Sender<String>,
    guard_rx: Receiver<String>,
    guard_inflight: bool,
    last_guard_poll: Instant,
}

impl WebLogin {
    /// 创建 WebView2 宿主窗口并加载官方登录页。
    /// `rect` 是官方完整页正文的逻辑矩形：WebView2 按此尺寸在客户区外渲染，
    /// 需要二次验证时再由 `show_official_page` 移入弹窗正文区域。
    pub fn open(main: HWND, rect: (f32, f32, f32, f32), scale: f32, profile_dir: PathBuf) -> Result<WebLogin, String> {
        let (px, py, pw, ph) = physical_rect(rect, scale);
        let _ = (px, py);
        fs::create_dir_all(&profile_dir).map_err(|e| format!("create login profile: {}", e))?;

        // 放在父窗口客户区左侧之外：保留 WS_VISIBLE 让官方页面按完整尺寸跑脚本/渲染，
        // 但被父窗口裁剪，用户完全看不到完整网页版，只看到原生二维码面板。
        let off_x = -(pw + 32);
        let host = match create_host(main, off_x, 0, pw, ph) {
            Ok(h) => h,
            Err(e) => {
                return Err(e);
            }
        };

        let (tx, rx) = channel::<WebLoginEvent>();
        let (qr_tx, qr_rx) = channel::<String>();
        let (cookie_tx, cookie_rx) = channel::<Result<Vec<(String, String)>, String>>();
        let (guard_tx, guard_rx) = channel::<String>();
        let nav_tx = tx.clone();
        let popup_tx = tx.clone();
        let load_tx = tx.clone();

        let mut ctx = WebContext::new(Some(profile_dir.clone()));
        let bounds = WryRect {
            position: PhysicalPosition::new(0, 0).into(),
            size: PhysicalSize::new(pw.max(1) as u32, ph.max(1) as u32).into(),
        };
        let build = WebViewBuilder::with_web_context(&mut ctx)
            .with_url(LOGIN_URL)
            .with_bounds(bounds)
            .with_visible(true)
            .with_focused(false)
            .with_background_color((255, 255, 255, 255))
            .with_autoplay(false)
            .with_additional_browser_args(WV_BROWSER_ARGS)
            .with_initialization_script(WV_MUTE_JS)
            .with_navigation_handler(move |url: String| {
                if is_official_url(&url) {
                    true
                } else {
                    let host = host_of(&url);
                    crate::logln!("[weblogin] blocked non-official navigation host={}", host);
                    let _ = nav_tx.send(WebLoginEvent::Blocked(host));
                    false
                }
            })
            .with_new_window_req_handler(move |url: String| {
                let host = host_of(&url);
                crate::logln!("[weblogin] blocked popup host={}", host);
                let _ = popup_tx.send(WebLoginEvent::Blocked(format!("弹窗 {}", host)));
                false
            })
            .with_on_page_load_handler(move |ev: PageLoadEvent, url: String| {
                let host = host_of(&url);
                match ev {
                    PageLoadEvent::Started => {
                        let _ = load_tx.send(WebLoginEvent::PageStarted(host));
                    }
                    PageLoadEvent::Finished => {
                        let _ = load_tx.send(WebLoginEvent::PageLoaded(host));
                    }
                }
            });
        let host_handle = HostHwnd(host);
        let webview = match build.build_as_child(&host_handle) {
            Ok(w) => w,
            Err(e) => {
                unsafe {
                    let _ = DestroyWindow(host);
                }
                return Err(format!("WebView2 初始化失败：{}", e));
            }
        };

        crate::logln!(
            "[weblogin] opened official login page offscreen ({}x{} physical, persistent_profile=1, native_qr=1)",
            pw,
            ph
        );
        ACTIVE_PROFILES.fetch_add(1, Ordering::SeqCst);
        Ok(WebLogin {
            webview: Some(webview),
            host,
            events_rx: rx,
            opened_at: Instant::now(),
            last_cookie_poll: Instant::now() - Duration::from_secs(1),
            cookie_tx,
            cookie_rx,
            cookie_inflight_since: None,
            qr_tx,
            qr_rx,
            qr_inflight_since: None,
            last_qr_poll: Instant::now() - Duration::from_millis(QR_POLL_MS),
            guard_tx,
            guard_rx,
            guard_inflight: false,
            last_guard_poll: Instant::now() - Duration::from_millis(400),
        })
    }

    pub fn drain_events(&self) -> Vec<WebLoginEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.events_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    pub fn opened_for(&self) -> Duration {
        self.opened_at.elapsed()
    }

    /// 后台读取官方页面二维码状态（节流、同一时刻只有一个在途脚本；回调因导航丢失时 2s 超时自动释放，防永久卡死）。
    /// 不依赖 `page_loaded`：脚本本身只读 DOM，官方 SPA 渲染后即可拿到码（`PageLoaded` 可能比 React 出码晚或二次触发）。
    /// 返回 true 表示本次已发出读取；结果由 `take_qr_result` 取回。
    pub fn request_qr_state(&mut self) -> Result<bool, String> {
        if let Some(t0) = self.qr_inflight_since {
            if t0.elapsed() < Duration::from_millis(2000) {
                return Ok(false);
            }
            crate::logln!("[weblogin] qr poll timed out waiting for callback (>2s, likely navigation); releasing slot");
            self.qr_inflight_since = None;
            while self.qr_rx.try_recv().is_ok() {}
        }
        if self.last_qr_poll.elapsed() < Duration::from_millis(QR_POLL_MS) {
            return Ok(false);
        }
        let wv = self.webview.as_ref().ok_or_else(|| "WebView2 closed".to_string())?;
        self.last_qr_poll = Instant::now();
        let tx = self.qr_tx.clone();
        match wv.evaluate_script_with_callback(QR_STATE_JS, move |raw| {
            let _ = tx.send(raw);
        }) {
            Ok(()) => {
                self.qr_inflight_since = Some(Instant::now());
                Ok(true)
            }
            Err(e) => {
                self.qr_inflight_since = None;
                Err(format!("执行二维码读取脚本失败：{}", e))
            }
        }
    }

    pub fn take_qr_result(&mut self) -> Option<Result<QrState, String>> {
        let mut latest = None;
        while let Ok(raw) = self.qr_rx.try_recv() {
            latest = Some(parse_qr_raw(&raw));
        }
        if latest.is_some() {
            self.qr_inflight_since = None;
        }
        latest
    }

    /// 原地触发官方过期遮罩的 `onRefresh`（`F()` -> `D()` -> `getQrcodeRequest`），不清 Profile、不重载整页，秒级换新码。
    pub fn refresh_qr_official(&mut self) -> Result<(), String> {
        self.qr_inflight_since = None;
        self.last_qr_poll = Instant::now() - Duration::from_millis(QR_POLL_MS);
        let wv = self.webview.as_ref().ok_or_else(|| "WebView2 closed".to_string())?;
        wv.evaluate_script(QR_REFRESH_JS).map_err(|e| format!("触发官方二维码刷新失败：{}", e))
    }

    /// 保留持久化 Profile 与 HTTP 缓存，原地重新导航官方登录入口（重置官方 `M.current`/`S.current` 等全部内部 ref 与轮询链）。
    /// 官方 `onRefresh`（`F()`）不清 `M.current`（满 5 后手动点遮罩可能秒级再次 expired），此干净重载用于兜底。
    pub fn reload_login_page(&mut self) -> Result<(), String> {
        self.qr_inflight_since = None;
        while self.qr_rx.try_recv().is_ok() {}
        self.last_qr_poll = Instant::now() - Duration::from_millis(QR_POLL_MS);
        let wv = self.webview.as_ref().ok_or_else(|| "WebView2 closed".to_string())?;
        wv.load_url(LOGIN_URL).map_err(|e| format!("重新加载官方登录页失败：{}", e))?;
        crate::logln!("[weblogin] in-place reload of official login URL issued (profile & cache kept)");
        Ok(())
    }
    /// 登录收尾时异步读取页面 localStorage 里的 ticket-guard 素材（节流、同时只发一个）。
    pub fn request_guard_state(&mut self) -> Result<bool, String> {
        if self.guard_inflight || self.last_guard_poll.elapsed() < Duration::from_millis(350) {
            return Ok(false);
        }
        let wv = self.webview.as_ref().ok_or_else(|| "WebView2 closed".to_string())?;
        self.last_guard_poll = Instant::now();
        self.guard_inflight = true;
        let tx = self.guard_tx.clone();
        match wv.evaluate_script_with_callback(GUARD_STATE_JS, move |raw| {
            let _ = tx.send(raw);
        }) {
            Ok(()) => Ok(true),
            Err(e) => {
                self.guard_inflight = false;
                Err(format!("执行 guard 读取脚本失败：{}", e))
            }
        }
    }

    pub fn take_guard_result(&mut self) -> Option<Result<Option<crate::guard::GuardMaterial>, String>> {
        match self.guard_rx.try_recv() {
            Ok(raw) => {
                self.guard_inflight = false;
                Some(parse_guard_raw(&raw))
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.guard_inflight = false;
                None
            }
        }
    }

    /// 把 WebView2 宿主窗口移入弹窗正文（官方验证/二次验证时使用），或移回客户区外隐藏渲染。
    pub fn show_official_page(&mut self, visible: bool, rect: (f32, f32, f32, f32), scale: f32) {
        if self.host.0.is_null() {
            return;
        }
        let (px, py, pw, ph) = physical_rect(rect, scale);
        let (x, y) = if visible { (px, py) } else { (-(pw + 32), 0) };
        unsafe {
            let _ = SetWindowPos(
                self.host,
                HWND_TOP,
                x,
                y,
                pw.max(1),
                ph.max(1),
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
            );
        }
        if visible {
            if let Some(wv) = self.webview.as_ref() {
                let _ = wv.focus();
            }
            crate::logln!("[weblogin] official page shown in modal for verification ({}x{})", pw, ph);
        }
    }

    /// Move/resize the native host window when the main window resizes.
    pub fn relayout(&mut self, visible: bool, rect: (f32, f32, f32, f32), scale: f32) {
        self.show_official_page(visible, rect, scale);
    }

    /// Start an asynchronous WebView2 CookieManager.GetCookies request on the UI thread.
    /// NEVER blocks / never pumps messages: the COM completed handler sends the parsed official
    /// cookies through a channel, collected by `take_cookie_result`. This replaces wry's
    /// blocking `cookies()` (which waits in `GetMessageA` indefinitely and can freeze the UI
    /// while the official page transitions after scan/confirm).
    pub fn start_cookie_poll(&mut self) -> Result<bool, String> {
        let interval = Duration::from_millis(400);
        if let Some(t0) = self.cookie_inflight_since {
            if t0.elapsed() < Duration::from_millis(3000) {
                return Ok(false);
            }
            // Stale request: allow a fresh one rather than wedging the login flow forever.
            crate::logln!("[weblogin] cookie poll timed out waiting for callback; retrying");
            self.cookie_inflight_since = None;
        }
        if self.last_cookie_poll.elapsed() < interval {
            return Ok(false);
        }
        self.last_cookie_poll = Instant::now();
        let wv = self.webview.as_ref().ok_or_else(|| "WebView2 closed".to_string())?;
        start_webview_cookie_poll(wv, &self.cookie_tx)?;
        self.cookie_inflight_since = Some(Instant::now());
        Ok(true)
    }

    /// Collect the result of a completed asynchronous cookie poll (non-blocking).
    pub fn take_cookie_result(&mut self) -> Option<Result<Vec<(String, String)>, String>> {
        match self.cookie_rx.try_recv() {
            Ok(res) => {
                self.cookie_inflight_since = None;
                Some(res)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.cookie_inflight_since = None;
                None
            }
        }
    }

    /// 销毁 WebView2 控制器和宿主子窗口，保留持久化 Profile（供后续静默刷新 guard，也避免重复扫码）。
    /// 退出登录时由 shell 显式调用 `reset_persistent_profile` 删除 Profile。幂等。
    pub fn destroy(&mut self) {
        let had = self.webview.is_some() || !self.host.0.is_null();
        if let Some(wv) = self.webview.take() {
            // 持久化 Profile：不清空浏览数据、不删除目录，保留官方登录态与安全 SDK 状态。
            drop(wv);
        }
        if !self.host.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.host);
            }
            self.host = HWND(std::ptr::null_mut());
        }
        if had {
            crate::logln!("[weblogin] closed; WebView2 controller and host window destroyed (profile kept)");
        }
    }
}

impl Drop for WebLogin {
    fn drop(&mut self) {
        self.destroy();
        ACTIVE_PROFILES.fetch_sub(1, Ordering::SeqCst);
    }
}

pub enum GuardPoll {
    Pending,
    Ready(crate::guard::GuardMaterial),
    Failed(String),
}

/// 同源持久化 Profile 的隐藏刷新实例：加载官方首页，预热鼠标后只读 localStorage 的 guard 素材。
/// 完成后销毁 WebView2 控制器但不清理/删除 Profile，不常驻进程。
pub struct GuardRefresh {
    webview: Option<WebView>,
    host: HWND,
    events_rx: Receiver<WebLoginEvent>,
    opened_at: Instant,
    page_loaded: bool,
    pointer_warmed_at: Option<Instant>,
    guard_tx: Sender<String>,
    guard_rx: Receiver<String>,
    guard_inflight: bool,
    last_guard_poll: Instant,
    last_none_log: Option<Instant>,
    /// 上一次保存的 (ticket, ts_sign)：页面里若立即读到完全相同的旧值，多等一会儿让 SDK 刷新
    previous: Option<(String, String)>,
}

impl GuardRefresh {
    pub fn open(
        main: HWND,
        rect: (f32, f32, f32, f32),
        scale: f32,
        profile_dir: PathBuf,
        previous: Option<(String, String)>,
    ) -> Result<GuardRefresh, String> {
        fs::create_dir_all(&profile_dir).map_err(|e| format!("create profile dir: {}", e))?;
        let (_px, _py, pw, ph) = physical_rect(rect, scale);
        let off_x = -(pw + 32);
        let host = create_host(main, off_x, 0, pw, ph)?;
        let (tx, rx) = channel::<WebLoginEvent>();
        let (guard_tx, guard_rx) = channel::<String>();
        let nav_tx = tx.clone();
        let popup_tx = tx.clone();
        let load_tx = tx.clone();
        let mut ctx = WebContext::new(Some(profile_dir.clone()));
        let bounds = WryRect {
            position: PhysicalPosition::new(0, 0).into(),
            size: PhysicalSize::new(pw.max(1) as u32, ph.max(1) as u32).into(),
        };
        let build = WebViewBuilder::with_web_context(&mut ctx)
            .with_url(HOME_URL)
            .with_bounds(bounds)
            .with_visible(true)
            .with_focused(false)
            .with_background_color((0, 0, 0, 255))
            .with_autoplay(false)
            .with_additional_browser_args(WV_BROWSER_ARGS)
            .with_initialization_script(WV_MUTE_JS)
            .with_navigation_handler(move |url: String| {
                if is_official_url(&url) {
                    true
                } else {
                    let host = host_of(&url);
                    crate::logln!("[guard-refresh] blocked non-official navigation host={}", host);
                    let _ = nav_tx.send(WebLoginEvent::Blocked(host));
                    false
                }
            })
            .with_new_window_req_handler(move |url: String| {
                let host = host_of(&url);
                crate::logln!("[guard-refresh] blocked popup host={}", host);
                let _ = popup_tx.send(WebLoginEvent::Blocked(format!("弹窗 {}", host)));
                false
            })
            .with_on_page_load_handler(move |ev: PageLoadEvent, url: String| {
                let host = host_of(&url);
                match ev {
                    PageLoadEvent::Started => {
                        let _ = load_tx.send(WebLoginEvent::PageStarted(host));
                    }
                    PageLoadEvent::Finished => {
                        let _ = load_tx.send(WebLoginEvent::PageLoaded(host));
                    }
                }
            });
        let host_handle = HostHwnd(host);
        let webview = match build.build_as_child(&host_handle) {
            Ok(w) => w,
            Err(e) => {
                unsafe {
                    let _ = DestroyWindow(host);
                }
                return Err(format!("guard WebView2 初始化失败：{}", e));
            }
        };
        crate::logln!(
            "[guard-refresh] opened hidden official home with persistent profile ({}x{} physical)",
            pw,
            ph
        );
        ACTIVE_PROFILES.fetch_add(1, Ordering::SeqCst);
        Ok(GuardRefresh {
            webview: Some(webview),
            host,
            events_rx: rx,
            opened_at: Instant::now(),
            page_loaded: false,
            pointer_warmed_at: None,
            guard_tx,
            guard_rx,
            guard_inflight: false,
            last_guard_poll: Instant::now() - Duration::from_millis(500),
            last_none_log: None,
            previous,
        })
    }

    /// 每次 UI 循环调用一次（非阻塞）：事件驱动预热 → 节流读 localStorage → 返回结果/超时。
    pub fn poll(&mut self) -> GuardPoll {
        while let Ok(ev) = self.events_rx.try_recv() {
            match ev {
                WebLoginEvent::PageLoaded(host) => {
                    if !self.page_loaded {
                        self.page_loaded = true;
                        self.pointer_warmed_at = Some(Instant::now());
                        crate::logln!("[guard-refresh] page loaded host={}; warming pointer", host);
                        if let Some(wv) = self.webview.as_ref() {
                            if let Err(e) = wv.evaluate_script(POINTER_WARM_JS) {
                                crate::logln!("[guard-refresh] pointer warm failed: {}", e);
                            }
                        }
                    }
                }
                WebLoginEvent::PageStarted(host) => {
                    crate::logln!("[guard-refresh] page started host={}", host);
                    self.page_loaded = false;
                    self.pointer_warmed_at = None;
                }
                WebLoginEvent::Blocked(host) => {
                    crate::logln!("[guard-refresh] blocked host={}", host);
                }
            }
        }
        if self.opened_at.elapsed() >= Duration::from_secs(9) {
            return GuardPoll::Failed("guard refresh timeout (9s)".into());
        }
        if !self.page_loaded {
            return GuardPoll::Pending;
        }
        let warmed = self
            .pointer_warmed_at
            .map(|t| t.elapsed() >= Duration::from_millis(320))
            .unwrap_or(false);
        if warmed
            && !self.guard_inflight
            && self.last_guard_poll.elapsed() >= Duration::from_millis(320)
        {
            if let Some(wv) = self.webview.as_ref() {
                let tx = self.guard_tx.clone();
                self.guard_inflight = true;
                self.last_guard_poll = Instant::now();
                if let Err(e) = wv.evaluate_script_with_callback(GUARD_STATE_JS, move |raw| {
                    let _ = tx.send(raw);
                }) {
                    self.guard_inflight = false;
                    crate::logln!("[guard-refresh] guard script failed: {}", e);
                }
            }
        }
        if let Ok(raw) = self.guard_rx.try_recv() {
            self.guard_inflight = false;
            match parse_guard_raw(&raw) {
                Ok(Some(m)) => {
                    let same_as_previous = self
                        .previous
                        .as_ref()
                        .map(|(t, ts)| *t == m.ticket && *ts == m.ts_sign)
                        .unwrap_or(false);
                    let loaded_for = self
                        .pointer_warmed_at
                        .map(|t| t.elapsed())
                        .unwrap_or_default();
                    // 同一持久化 Profile 可能仍保存旧 ticket；给安全 SDK 约 1.4s 刷新窗口，
                    // 期间若读到新值立刻返回；一直未变则按旧值重试一次（可能仍有效）。
                    if same_as_previous && loaded_for < Duration::from_millis(1400) {
                        if self
                            .last_none_log
                            .map(|t| t.elapsed() >= Duration::from_millis(500))
                            .unwrap_or(true)
                        {
                            self.last_none_log = Some(Instant::now());
                            crate::logln!("[guard-refresh] read previous ticket, waiting for SDK refresh");
                        }
                        return GuardPoll::Pending;
                    }
                    crate::logln!(
                        "[guard-refresh] guard material refreshed after {:.0}ms (same_as_previous={})",
                        self.opened_at.elapsed().as_secs_f64() * 1000.0,
                        same_as_previous
                    );
                    return GuardPoll::Ready(m);
                }
                Ok(None) => {
                    if self
                        .last_none_log
                        .map(|t| t.elapsed() >= Duration::from_secs(1))
                        .unwrap_or(true)
                    {
                        self.last_none_log = Some(Instant::now());
                        crate::logln!("[guard-refresh] page loaded but guard material not ready yet");
                    }
                }
                Err(e) => {
                    crate::logln!("[guard-refresh] guard parse error: {}", e);
                }
            }
        }
        if self.opened_at.elapsed() >= Duration::from_secs(6) {
            return GuardPoll::Failed(
                "guard material not found in page localStorage (profile missing or login expired)".into(),
            );
        }
        GuardPoll::Pending
    }

    pub fn destroy(&mut self) {
        if let Some(wv) = self.webview.take() {
            // 不清空浏览数据、不删除持久化 Profile。
            drop(wv);
        }
        if !self.host.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.host);
            }
            self.host = HWND(std::ptr::null_mut());
        }
    }
}

impl Drop for GuardRefresh {
    fn drop(&mut self) {
        self.destroy();
        ACTIVE_PROFILES.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 异步读取 WebView2 CookieManager 中所有官方域 Cookie（不阻塞 UI 线程），结果经 channel 回传。
fn start_webview_cookie_poll(
    wv: &WebView,
    tx: &Sender<Result<Vec<(String, String)>, String>>,
) -> Result<(), String> {
    start_cookie_poll_with_controller(wv.controller(), tx)
}

fn start_hidden_webview_cookie_poll(
    wv: &HiddenWebView,
    tx: &Sender<Result<Vec<(String, String)>, String>>,
) -> Result<(), String> {
    start_cookie_poll_with_controller(wv.controller(), tx)
}

fn start_cookie_poll_with_controller(
    controller: ICoreWebView2Controller,
    tx: &Sender<Result<Vec<(String, String)>, String>>,
) -> Result<(), String> {
    let core = unsafe { controller.CoreWebView2() }
        .map_err(|e| format!("读取 WebView2 核心对象失败：{}", e))?;
    let core2 = core
        .cast::<ICoreWebView2_2>()
        .map_err(|e| format!("WebView2 CookieManager 不可用：{}", e))?;
    let manager = unsafe { core2.CookieManager() }
        .map_err(|e| format!("读取 WebView2 Cookie 管理器失败：{}", e))?;
    let tx = tx.clone();
    let handler = GetCookiesCompletedHandler::create(Box::new(move |error_code, cookies: Option<ICoreWebView2CookieList>| {
        let res: Result<Vec<(String, String)>, String> = (|| {
            error_code.map_err(|e| format!("GetCookies 失败：{}", e))?;
            let mut map: BTreeMap<String, String> = BTreeMap::new();
            if let Some(list) = cookies {
                let mut count = 0u32;
                unsafe { list.Count(&mut count) }
                    .map_err(|e| format!("Cookie 数量读取失败：{}", e))?;
                for idx in 0..count {
                    let c = unsafe { list.GetValueAtIndex(idx) }
                        .map_err(|e| format!("Cookie 读取失败：{}", e))?;
                    let mut name_pw = windows_core::PWSTR::null();
                    let mut val_pw = windows_core::PWSTR::null();
                    let mut dom_pw = windows_core::PWSTR::null();
                    unsafe {
                        let _ = c.Name(&mut name_pw);
                        let _ = c.Value(&mut val_pw);
                        let _ = c.Domain(&mut dom_pw);
                    }
                    let name = take_pwstr(name_pw);
                    let value = take_pwstr(val_pw);
                    let dom_raw = take_pwstr(dom_pw);
                    if name.is_empty() || value.is_empty() {
                        continue;
                    }
                    let dom = dom_raw.trim_start_matches('.').to_ascii_lowercase();
                    let official = dom == "douyin.com"
                        || dom.ends_with(".douyin.com")
                        || dom == "iesdouyin.com"
                        || dom.ends_with(".iesdouyin.com");
                    if official {
                        map.insert(name, value);
                    }
                }
            }
            Ok(map.into_iter().collect())
        })();
        let _ = tx.send(res);
        Ok(())
    }));
    unsafe {
        manager
            .GetCookies(windows_core::PCWSTR::null(), &handler)
            .map_err(|e| format!("发起 Cookie 读取失败：{}", e))?;
    }
    Ok(())
}

/// 关注写接口的官方页面 URL（页面内 fetch 回退路径使用；官方模块路径由模块自己构造请求）。
pub fn follow_page_url() -> String {
    "https://www.douyin.com/aweme/v1/web/commit/follow/user/?device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1&version_code=170400&version_name=17.4.0".to_string()
}

/// 1.0.20: 同源隐藏页内 fetch 回复接口（与参考实现 pageGet 相同思路）：
/// 当原生 guard 请求被验证拦截时，由通过了官方页校验的页面上下文直接请求，
/// 结果写入 window.__rustdyPageJobs[token] 供 Rust 侧按 token 节流读取（wry 的 eval 不 await Promise）。
const PAGE_FETCH_START_JS: &str = r##"(function () {
  const url = __RUSTDY_URL__;
  const method = __RUSTDY_METHOD__;
  const body = __RUSTDY_BODY__;
  const ct = __RUSTDY_CT__;
  const tries = Math.max(1, __RUSTDY_TRIES__);
  const retryBiz = __RUSTDY_RETRY_BIZ__;
  const totalTimeoutMs = __RUSTDY_TIMEOUT_MS__;
  const out = { token: __RUSTDY_TOKEN__, done: false, http: 0, text: "", verify: false, passport: "", error: "", attempts: 0 };
  // 单页并发：每条请求以 token 为键存入页面任务表，PAGE_FETCH_STATE_JS 按 token 列表批量取状态。
  (window.__rustdyPageJobs = window.__rustdyPageJobs || {})[String(out.token)] = out;
  const visible = (el) => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && getComputedStyle(el).visibility === "visible";
  };
  const hasCaptcha = () => {
    if (document.querySelector(".captcha_verify_container, .vc-captcha-verify-container, #secsdk-captcha-drag-wrapper, #vc_captcha_wrapper")) return true;
    if ([...document.querySelectorAll("iframe")].some((f) => /\/verifycenter\/captcha\//.test(f.src || "") && visible(f))) return true;
    return [...document.querySelectorAll("#uc-second-verify *, .second-verify-mask, [class*='second_verify_mask'], [class*='face_auth_mask'], .vc-second-valid-container, .vc-second-valid-mask")].some(visible);
  };
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  let iv = 0, to = 0, curCtrl = null;
  const stop = () => { clearInterval(iv); clearTimeout(to); };
  const abortNow = () => { try { if (curCtrl) curCtrl.abort(); } catch (_) {} };
  out.__abort = () => { if (out.done) return; out.done = true; out.error = "aborted"; abortNow(); stop(); };
  iv = setInterval(() => {
    if (!out.done && hasCaptcha()) { out.done = true; out.verify = true; abortNow(); stop(); }
  }, 200);
  to = setTimeout(() => { if (!out.done) { out.done = true; out.error = "page fetch overall timeout"; abortNow(); } stop(); }, totalTimeoutMs);
  const isPost = method !== "GET" && method !== "HEAD";
  const isReplyGet = (!isPost && url.indexOf("/comment/list/reply/") >= 0);
  const start = async () => {
    if (!isPost && url.indexOf("/comment/list/reply") >= 0) {
      // 回复 GET：确保页面安全 SDK（bdms fetch 拦截器）就绪后再发，避免首包未加签被网关挂起慢响应；
      // 已预热就绪时循环 0 次立即通过，0ms 额外开销。
      for (let i = 0; i < 40 && !out.done; i++) {
        if ((document.readyState === "interactive" || document.readyState === "complete") && (window.bdms || window.ucSecureConsumerSDK)) break;
        await sleep(50);
      }
    }
    if (isPost) {
      // 与参考实现 waitForSigningJS 一致：POST 前等页面签名 SDK 就绪再发，避免提前写触发账号二次验证。
      let ready = false;
      for (let i = 0; i < 50 && !out.done; i++) {
        const sdk = window.ucSecureConsumerSDK;
        const status = sdk && typeof sdk.getStatus === "function" && sdk.getStatus();
        if (document.readyState === "complete" && window.bdms && (!status || status.state === "ready")) { ready = true; break; }
        await sleep(100);
      }
      if (out.done) { stop(); return; }
      if (!ready) { out.error = "抖音网页签名尚未就绪，请稍后重试"; out.done = true; stop(); return; }
    }
    // 页内最多 tries 次尝试（对齐参考实现 sendResult）：网络异常/HTTP 403/429/5xx/空 200，
    // 以及 retryBiz 时非 8 的非零 status_code 均以 800ms*attempt 退避后重试；业务明确拒绝原样交回 Rust。
    for (let attempt = 1; attempt <= tries && !out.done; attempt++) {
      out.attempts = attempt;
      const ctrl = new AbortController();
      curCtrl = ctrl;
      const remain = Math.max(1500, totalTimeoutMs - 3000);
      const perTryMs = isReplyGet ? Math.min(4500, remain) : Math.min(12000, remain);
      const at = setTimeout(() => { try { ctrl.abort(); } catch (_) {} }, perTryMs);
      let shouldRetry = false;
      try {
        const opt = { method: method, credentials: "include", signal: ctrl.signal };
        if (ct) opt.headers = { "content-type": ct };
        if (isPost && body && body.length > 0) opt.body = body;
        // 回复 GET 走 XMLHttpRequest：抖音安全 SDK 专门钩住 XHR 自动加签（与官方 U2 请求助手一致），
        // 实测裸 URL 经 XHR 稳定 ~275~440ms 返回 status_code=0；裸 fetch 未被充分加签会被网关慢响应拖到 ~1.5~2.2s。
        const useReplyXhr = (!isPost && url.indexOf("/aweme/v1/web/comment/list/reply/") >= 0);
        const r = useReplyXhr ? await new Promise((resolve, reject) => {
          const xhr = new XMLHttpRequest();
          xhr.open("GET", url, true);
          xhr.withCredentials = true;
          xhr.timeout = perTryMs;
          const onAbort = () => { try { xhr.abort(); } catch (_) {} };
          if (ctrl.signal.aborted) { onAbort(); reject(new Error("aborted")); return; }
          ctrl.signal.addEventListener("abort", onAbort, { once: true });
          xhr.onload = () => {
            ctrl.signal.removeEventListener("abort", onAbort);
            resolve({ status: xhr.status, headers: { get: (k) => { try { return xhr.getResponseHeader(k); } catch (_) { return null; } } }, text: async () => xhr.responseText || "" });
          };
          xhr.onerror = () => { ctrl.signal.removeEventListener("abort", onAbort); reject(new Error("xhr network error")); };
          xhr.ontimeout = () => { ctrl.signal.removeEventListener("abort", onAbort); reject(new Error("xhr timeout")); };
          xhr.onabort = () => { ctrl.signal.removeEventListener("abort", onAbort); reject(new Error("aborted")); };
          xhr.send();
        }) : await fetch(url, opt);
        clearTimeout(at);
        const t = await r.text();
        let pp = "";
        try { pp = r.headers.get("x-tt-verify-passport-decision") || ""; } catch (_) {}
        out.http = r.status; out.text = t; out.passport = pp; out.error = "";
        if (out.done) break;
        if (pp) { out.done = true; stop(); return; }
        let code = null, likeMissingDigg = false;
        try {
          const j = JSON.parse(t);
          const sc = j ? (j.status_code !== undefined ? j.status_code : j.statusCode) : null;
          if (typeof sc === "number") code = sc; else if (typeof sc === "string" && sc.trim() !== "" && !isNaN(Number(sc))) code = Number(sc);
          // 官方点赞模块：status_code===0 && is_digg===undefined 视为异常（statusCode=-1），页内先退避重试再交 Rust。
          if (j && code === 0 && url.indexOf("/aweme/v1/web/commit/item/digg") >= 0 && j.is_digg === undefined) likeMissingDigg = true;
        } catch (_) {}
        if (r.status === 200 && t.length > 0) {
          // code===null（非 JSON 或缺 status_code）是网关/风控异常：retryBiz（目标态幂等写）时必须重试，不能当完成态交回判死。
          if (!likeMissingDigg && (code === 0 || code === 8 || code === 5)) { out.done = true; stop(); return; }
          shouldRetry = retryBiz && code !== 8 && code !== 5 && attempt < tries;
        } else {
          shouldRetry = attempt < tries;
        }
      } catch (e) {
        clearTimeout(at);
        if (out.done) break;
        out.error = String((e && e.message) || e);
        shouldRetry = attempt < tries;
      }
      if (out.done) break;
      if (!shouldRetry) { out.done = true; stop(); return; }
      await sleep((isReplyGet ? 220 : 800) * attempt);
    }
    if (!out.done) { out.done = true; stop(); }
  };
  start();
  return "1";
})()"##;

/// v1.0.86：关注写请求优先调用官方首页自己的关注模块（webpack 导出函数），
/// 请求参数、a_bogus 签名、ticket-guard 与响应处理全部走官方请求层，
/// 命中 x-tt-verify-passport-decision 时由官方 axios 拦截器弹出官方二次验证并自动重放同一请求；
/// 找不到官方模块时回退到原来的手拼 URL 页面内 fetch（行为与 v1.0.85 一致）。
/// 状态写入 window.__rustdyPageJobs[token]，由 PAGE_FETCH_STATE_JS 按 token 节流读取。
const OFFICIAL_FOLLOW_START_JS: &str = r##"(function () {
  const url = __RUSTDY_URL__;
  const body = __RUSTDY_BODY__;
  const ct = __RUSTDY_CT__;
  const uid = __RUSTDY_UID__;
  const ftype = __RUSTDY_TYPE__;
  const out = { token: __RUSTDY_TOKEN__, done: false, http: 0, text: "", verify: false, passport: "", error: "", attempts: 0 };
  (window.__rustdyPageJobs = window.__rustdyPageJobs || {})[String(out.token)] = out;
  const visible = (el) => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return false;
    const cs = getComputedStyle(el);
    return cs.visibility === "visible" && cs.display !== "none" && cs.opacity !== "0";
  };
  const scanVerify = () => {
    if (document.querySelector(".captcha_verify_container, .vc-captcha-verify-container, #secsdk-captcha-drag-wrapper, #vc_captcha_wrapper")) return true;
    if ([...document.querySelectorAll("iframe")].some((f) => /\/verifycenter\/captcha\//.test(f.src || "") && visible(f))) return true;
    const precise = "#uc-second-verify *, .second-verify-mask, [class*='second_verify_mask'], [class*='face_auth_mask'], .vc-second-valid-container, .vc-second-valid-mask, [class*='second-valid'], [class*='second_verify']";
    if ([...document.querySelectorAll(precise)].some(visible)) return true;
    let nodes = [];
    try {
      nodes = document.querySelectorAll('[id*="verify" i],[class*="verify" i],[id*="captcha" i],[class*="captcha" i],[class*="second-valid" i],[class*="second_verify" i],[class*="second-verify" i]');
    } catch (_) { return false; }
    for (const el of nodes) {
      if (!visible(el)) continue;
      const r = el.getBoundingClientRect();
      if (r.width < 120 || r.height < 120) continue;
      let cs;
      try { cs = getComputedStyle(el); } catch (_) { continue; }
      const z = parseInt(cs.zIndex || "0", 10) || 0;
      if (cs.position === "fixed" || z >= 300) return true;
    }
    return false;
  };
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  let iv = 0, to = 0, curCtrl = null;
  const stop = () => { clearInterval(iv); clearTimeout(to); };
  out.__abort = () => { if (out.done) return; out.done = true; out.error = "aborted"; if (curCtrl) { try { curCtrl.abort(); } catch (_) {} } stop(); };
  to = setTimeout(() => { if (!out.done) { out.done = true; out.error = "关注请求超时，请重试"; if (curCtrl) { try { curCtrl.abort(); } catch (_) {} } stop(); } }, 48000);
  iv = setInterval(() => {
    if (out.done) return;
    // 仅在真实出现滑块/二次验证弹窗时置 verify（旧逻辑 >3s 就置 verify，会把慢但成功的关注误判成验证拦截）。
    if (scanVerify()) out.verify = true;
  }, 250);

  const waitSigningReady = async () => {
    for (let i = 0; i < 30; i++) {
      const sdk = window.ucSecureConsumerSDK;
      const status = sdk && typeof sdk.getStatus === "function" && sdk.getStatus();
      if (document.readyState === "complete" && window.bdms && (!status || status.state === "ready")) return true;
      await sleep(100);
    }
    return false;
  };

  const findOfficialFollow = () => {
    if (!Array.isArray(window.webpackChunkdouyin_web)) return null;
    let wpReq = null;
    try {
      window.webpackChunkdouyin_web.push([[ "__rustdy_follow_" + Date.now() + "_" + Math.random() ], {}, (r) => { wpReq = r; }]);
    } catch (e) { return null; }
    if (!wpReq || !wpReq.m) return null;
    for (const [id, modFn] of Object.entries(wpReq.m)) {
      let src = "";
      try { src = Function.prototype.toString.call(modFn); } catch (e) { continue; }
      if (!src.includes("/aweme/v1/web/commit/follow/user/")) continue;
      let mod = null;
      try { mod = wpReq(id); } catch (e) { continue; }
      for (const v of Object.values(mod || {})) {
        if (typeof v !== "function") continue;
        let vs = "";
        try { vs = Function.prototype.toString.call(v); } catch (e) { continue; }
        if (vs.includes("/aweme/v1/web/commit/follow/user/") && vs.includes("user_id")) return v;
      }
    }
    return null;
  };

  const toNum = (x) => {
    if (typeof x === "number" && isFinite(x)) return Math.trunc(x);
    if (typeof x === "string" && /^-?\d+$/.test(x.trim())) return parseInt(x.trim(), 10);
    return null;
  };
  const normalizeBody = (raw) => {
    let r = raw;
    if (r && typeof r === "object" && r.data && typeof r.data === "object" &&
        r.status_code === undefined && r.statusCode === undefined && r.data.status_code !== undefined) {
      r = r.data;
    }
    const code = toNum(r && (r.status_code !== undefined ? r.status_code : r.statusCode));
    const fs = toNum(r && (r.follow_status !== undefined ? r.follow_status : r.followStatus));
    const msg = (r && (r.status_msg || r.statusMsg || r.errMsg || r.err_msg)) || "";
    const norm = {};
    if (code !== null) norm.status_code = code;
    if (fs !== null) norm.follow_status = fs;
    if (msg) norm.status_msg = String(msg);
    return norm;
  };

  // rawFetch 多重重试回退（对齐参考实现 SetFollowed sendResult tries=3）：
  // 网络异常/HTTP 403/429/5xx/空 200/非 JSON/缺 status_code/非 8 非 5 的非零业务码均以 700ms*attempt 退避后重试。
  const runRawFetch = async (maxAttempts) => {
    for (let attempt = 1; attempt <= maxAttempts && !out.done; attempt++) {
      out.attempts = attempt;
      const ctrl = new AbortController();
      curCtrl = ctrl;
      const at = setTimeout(() => { try { ctrl.abort(); } catch (_) {} }, 9000);
      try {
        const opt = { method: "POST", credentials: "include", headers: { "content-type": ct }, body: body, signal: ctrl.signal };
        const r = await fetch(url, opt);
        clearTimeout(at);
        const t = await r.text();
        if (out.done) return;
        let pp = "";
        try { pp = r.headers.get("x-tt-verify-passport-decision") || ""; } catch (_) {}
        if (pp) {
          out.http = r.status; out.text = ""; out.passport = pp; out.done = true; stop();
          return;
        }
        let norm = null;
        try { norm = normalizeBody(JSON.parse(t)); } catch (_) {}
        const lastCode = norm && typeof norm.status_code === "number" ? norm.status_code : null;
        if (r.status === 200 && lastCode === 0) {
          out.http = r.status; out.text = JSON.stringify(norm); out.error = ""; out.done = true; stop();
          return;
        }
        const nonRetry = (lastCode === 8 || lastCode === 5);
        if (nonRetry || attempt >= maxAttempts) {
          out.http = r.status; out.text = t || JSON.stringify(norm || {}); out.error = ""; out.done = true; stop();
          return;
        }
      } catch (e) {
        clearTimeout(at);
        if (out.done) return;
        out.error = String((e && e.message) || e);
        if (attempt >= maxAttempts) { out.done = true; stop(); return; }
      }
      await sleep(700 * attempt);
    }
    if (!out.done) { out.done = true; stop(); }
  };

  (async () => {
    if (!(await waitSigningReady())) { out.error = "抖音网页签名尚未就绪，请稍后重试"; out.done = true; stop(); return; }
    let fn = null;
    for (let i = 0; i < 15 && !fn && !out.done; i++) { fn = findOfficialFollow(); if (!fn) await sleep(120); }
    if (out.done) return;
    if (fn) {
      window.__rustdyPageFetchMode = "official";
      try {
        // 官方关注函数：v_("/aweme/v1/web/commit/follow/user/", {...官方公共参数}, {user_id, type})。
        // 命中身份验证时官方 axios 拦截器会弹出官方二次验证弹窗，用户通过后自动 e.request(t.config) 重放。
        const r = await fn(uid, ftype);
        if (out.done) return;
        const norm = normalizeBody(r);
        const code = typeof norm.status_code === "number" ? norm.status_code : null;
        if (code === 0 || code === 8) {
          out.http = 200;
          out.text = JSON.stringify(norm);
          out.done = true;
          stop();
          return;
        }
        // 官方模块返回非 0 非 8（或缺少 status_code）时自动回退页面 rawFetch 多重重试。
      } catch (e) {
        let m = String((e && e.message) || e);
        if (/captcha close/i.test(m)) { out.error = "身份验证已取消"; out.done = true; stop(); return; }
        if (out.verify || out.done) return;
      }
    }
    window.__rustdyPageFetchMode = "fetch";
    out.error = "";
    await runRawFetch(3);
  })();
  return "1";
})()"##;

/// IM 二进制 POST（imapi protobuf）：经官方首页的 Chrome 网络上下文发送，
/// 请求/响应 body 以 base64 经 window.__rustdyPageJobs[token] 回传，避免 text() 破坏二进制。
const PAGE_IM_BINARY_JS: &str = r##"(function () {
  const url = __RUSTDY_URL__;
  const token = __RUSTDY_TOKEN__;
  const b64 = __RUSTDY_B64__;
  const out = { token: token, done: false, http: 0, binary: true, text: "", body_b64: "", verify: false, passport: "", error: "", attempts: 1 };
  (window.__rustdyPageJobs = window.__rustdyPageJobs || {})[String(token)] = out;
  const ctrl = new AbortController();
  out.__abort = () => { if (out.done) return; out.done = true; out.error = "aborted"; try { ctrl.abort(); } catch (_) {} };
  try {
    const bin = atob(b64);
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    (async () => {
      try {
        const r = await fetch(url, {
          method: "POST",
          credentials: "include",
          mode: "cors",
          cache: "no-store",
          signal: ctrl.signal,
          headers: {
            "Content-Type": "application/x-protobuf",
            "Accept": "application/x-protobuf"
          },
          body: bytes,
          referrer: "https://www.douyin.com/",
          referrerPolicy: "strict-origin-when-cross-origin"
        });
        const buf = new Uint8Array(await r.arrayBuffer());
        let s = "";
        const chunk = 0x8000;
        for (let i = 0; i < buf.length; i += chunk) {
          s += String.fromCharCode.apply(null, buf.subarray(i, i + chunk));
        }
        out.http = r.status;
        out.body_b64 = btoa(s);
        out.passport = r.headers.get("x-tt-verify-passport-decision") || "";
        out.done = true;
      } catch (e) {
        out.error = String((e && e.message) || e);
        out.done = true;
      }
    })();
  } catch (e) {
    out.error = String((e && e.message) || e);
    out.done = true;
  }
  return "1";
})()"##;


/// 单页并发：批量读取仍在飞的任务状态（__RUSTDY_TOKENS__ 替换为 JSON token 数组）。
/// 未完成的任务只回传小字段（不带 text/body），完成后才回传正文并在返回时从页面任务表删除，避免重复搬运大字段。
const PAGE_FETCH_STATE_JS: &str = r##"(function () {
try {
  const m = window.__rustdyPageJobs || {};
  const ids = __RUSTDY_TOKENS__;
  const arr = [];
  for (const id of ids) {
    const o = m[String(id)];
    if (!o) continue;
    const done = !!o.done;
    arr.push({ token: o.token || 0, done: done, http: o.http || 0, text: done ? (o.text || "") : "", verify: !!o.verify, passport: o.passport || "", error: done ? (o.error || "") : "", attempts: o.attempts || 0, binary: !!o.binary, body_b64: (done && o.binary) ? (o.body_b64 || "") : "" });
    if (done) { try { delete m[String(id)]; } catch (_) {} }
  }
  return JSON.stringify(arr);
} catch (err) {
  return JSON.stringify({ error: String((err && err.message) || err) });
}
})()"##;

/// 取消一条仍在飞的页面请求（abort XHR/fetch 并从页面任务表删除，防止残留响应被后续同 token 误读）。
const PAGE_ABORT_JOB_JS: &str = r##"(function () {
try {
  const m = window.__rustdyPageJobs || {};
  const o = m[String(__RUSTDY_TOKEN__)];
  if (o && typeof o.__abort === "function") { try { o.__abort(); } catch (_) {} }
  try { delete m[String(__RUSTDY_TOKEN__)]; } catch (_) {}
} catch (_) {}
return "1";
})()"##;

const PASSPORT_VERIFY_START_JS: &str = r##"(function () {
  const token = __RUSTDY_TOKEN__;
  const decision = __RUSTDY_DECISION__;
  const out = window.__rustdyPassport = { token: token, done: false, state: "pending", message: "" };
  const finish = (state, message) => { if (!out.done) { out.state = state; out.message = message || ""; out.done = true; } };
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const timer = setTimeout(() => finish("failed", "验证超时，请重试"), 300000);
  (async () => {
    let parsed = null;
    try { parsed = JSON.parse(decision); } catch (e) {}
    if (!parsed || typeof parsed !== "object" || (!parsed.url && parsed.verify_from !== "verify_center")) {
      clearTimeout(timer);
      finish("failed", "验证信息里缺少官方验证地址，请稍后重试");
      return;
    }
    let waited = 0;
    while ((!(innerWidth > 0 && innerHeight > 0) || document.readyState !== "complete") && waited < 15000) {
      await sleep(100); waited += 100;
    }
    let wpReq = null;
    const findHandlers = () => {
      if (!wpReq && Array.isArray(window.webpackChunkdouyin_web)) {
        try {
          window.webpackChunkdouyin_web.push([[ "__rustdy_pv_" + Date.now() + "_" + Math.random() ], {}, (r) => { wpReq = r; }]);
        } catch (e) {}
      }
      if (!wpReq || !wpReq.m) return null;
      let unifiedFn = null;
      let axiosMod = null;
      for (const [id, fn] of Object.entries(wpReq.m)) {
        let src = "";
        try { src = Function.prototype.toString.call(fn); } catch (e) { continue; }
        if (!src.includes("x-tt-verify-passport-decision")) continue;
        if (!unifiedFn && src.includes('"second_verify"') && src.includes("needRetry")) {
          try {
            const mod = wpReq(id);
            const cand = Object.values(mod || {}).find((v) => typeof v === "function");
            if (cand) unifiedFn = cand;
          } catch (e) {}
        }
        if (!axiosMod && src.includes("/aweme/v1/web/comment/publish")) {
          try {
            const mod = wpReq(id);
            if (mod) axiosMod = mod;
          } catch (e) {}
        }
        if (unifiedFn) break;
      }
      if (!unifiedFn && !axiosMod) return null;
      return { unifiedFn: unifiedFn, axiosMod: axiosMod };
    };
    const deadline = Date.now() + 15000;
    let found = null;
    while (Date.now() < deadline) {
      found = findHandlers();
      if (found) break;
      await sleep(200);
    }
    if (!found) {
      clearTimeout(timer);
      finish("failed", "官方验证组件尚未载入，请稍后重试");
      return;
    }
    if (found.unifiedFn) {
      try {
        const res = await found.unifiedFn({ verifyType: "second_verify", headers: { "x-tt-verify-passport-decision": decision } });
        clearTimeout(timer);
        if (res && res.success) finish("passed", "");
        else finish("failed", String((res && res.message) || "身份验证未完成"));
      } catch (e) {
        clearTimeout(timer);
        finish("failed", String((e && e.message) || e || "身份验证失败"));
      }
      return;
    }
    const vals = Object.values(found.axiosMod || {});
    const paths = vals.find((v) => Array.isArray(v) && v.includes("/aweme/v1/web/comment/publish"));
    const intercept = vals.find((v) => typeof v === "function" && Function.prototype.toString.call(v).includes("x-tt-verify-passport-decision"));
    if (!paths || !intercept) {
      clearTimeout(timer);
      finish("failed", "官方验证入口不可用，请稍后重试");
      return;
    }
    let retried = false;
    const fakeAxios = { request: async () => { retried = true; return { __rustdyRetried: true }; } };
    const fakeResp = { config: { url: paths[0] }, headers: { "x-tt-verify-passport-decision": decision } };
    try {
      const res2 = await intercept(fakeAxios, fakeResp);
      clearTimeout(timer);
      if (retried || (res2 && res2.__rustdyRetried)) finish("passed", "");
      else finish("failed", "");
    } catch (e) {
      clearTimeout(timer);
      finish("failed", String((e && e.message) || e || "身份验证失败"));
    }
  })().catch((e) => { clearTimeout(timer); finish("failed", String((e && e.message) || e)); });
  return "1";
})()"##;

const PASSPORT_STATE_JS: &str = r##"(function () {
  try {
    const o = window.__rustdyPassport;
    if (!o) return JSON.stringify(null);
    return JSON.stringify({ token: o.token || 0, done: !!o.done, state: o.state || "", message: o.message || "" });
  } catch (err) {
    return JSON.stringify({ error: String((err && err.message) || err) });
  }
})()"##;

#[derive(Deserialize)]
struct PassportState {
    #[serde(default)]
    token: u64,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    state: String,
    #[serde(default)]
    message: String,
}

fn parse_passport_raw(raw: &str) -> Result<Option<PassportState>, String> {
    let v = parse_js_wrapped_json(raw)?;
    if v.is_null() {
        return Ok(None);
    }
    let st: PassportState = serde_json::from_value(v).map_err(|e| format!("解析验证状态失败：{}", e))?;
    Ok(Some(st))
}

#[derive(Deserialize)]
struct PageFetchState {
    #[serde(default)]
    token: u64,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    http: u16,
    #[serde(default)]
    text: String,
    #[serde(default)]
    verify: bool,
    #[serde(default)]
    passport: String,
    #[serde(default)]
    error: String,
    #[serde(default)]
    attempts: u32,
    #[serde(default)]
    binary: bool,
    #[serde(default)]
    body_b64: String,
}

/// 包装 wry 回调返回：可能是 JSON 字符串字面量，也可能已是 JSON 对象文本。
fn parse_js_wrapped_json(raw: &str) -> Result<serde_json::Value, String> {
    let t = raw.trim();
    if t.is_empty() || t == "null" || t == "\"null\"" {
        return Ok(serde_json::Value::Null);
    }
    let body = match serde_json::from_str::<String>(t) {
        Ok(inner) => inner,
        Err(_) => t.to_string(),
    };
    serde_json::from_str::<serde_json::Value>(body.trim())
        .map_err(|e| format!("解析页面结果失败：{}", e))
}

/// 批量解析 PAGE_FETCH_STATE_JS 回传的 JSON 数组（单页并发多条请求）。
fn parse_page_fetch_list_raw(raw: &str) -> Result<Vec<PageFetchState>, String> {
    let v = parse_js_wrapped_json(raw)?;
    if v.is_null() {
        return Ok(Vec::new());
    }
    if let Some(arr) = v.as_array() {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let st: PageFetchState = serde_json::from_value(item.clone())
                .map_err(|e| format!("解析页面结果字段失败：{}", e))?;
            out.push(st);
        }
        return Ok(out);
    }
    if let Some(err) = v.get("error").and_then(|x| x.as_str()) {
        if !err.is_empty() {
            return Err(err.to_string());
        }
    }
    Ok(Vec::new())
}

pub enum PageFetchPoll {
    Pending,
    Done(String),
    /// IM 二进制 POST 完成：HTTP 状态 + 原始响应字节。
    Binary { status: u16, body: Vec<u8> },
    Failed(String),
    /// 网关返回 x-tt-verify-passport-decision（account_flow=verify），
    /// 载荷为原始决策 JSON，需要在可见官方页里完成身份验证后重发。
    Passport(String),
    /// v1.0.86：官方关注模块命中二次验证，官方 axios 拦截器已在页面内渲染验证弹窗（请求仍挂起，
    /// 用户通过后会自动重放同一请求）；提示 shell 把隐藏页显示到验证弹窗区域并继续轮询。
    VerifyShown,
}

/// 隐藏页当前请求类型：普通页面 fetch（回复/只读）、交互写、官方关注模块（带官方签名 + 官方验证弹窗重试）或 IM 二进制 POST。
#[derive(Clone)]
enum PageReqKind {
    Fetch,
    Write,
    Follow { uid: String, on: bool },
    /// IM 二进制 protobuf POST（imapi）。
    ImBinary,
}

fn job_kind_name(kind: &PageReqKind) -> &'static str {
    match kind {
        PageReqKind::Fetch => "fetch",
        PageReqKind::Write => "write",
        PageReqKind::Follow { .. } => "follow",
        PageReqKind::ImBinary => "im",
    }
}

/// 单页并发上限：回复并发由 shell 侧限制在更小值，这里多留余量给写/关注/IM 优先任务。
const MAX_CONCURRENT_PAGE_JOBS: usize = 12;
/// 启动排队任务的优先级：数值越小越先发出（写/关注/IM 优先于回复拉取）。
const PAGE_JOB_PRIO_HIGH: u8 = 0;
const PAGE_JOB_PRIO_NORMAL: u8 = 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PageJobState {
    Queued,
    Running { started_at: Instant },
}

/// 页内一条并发请求（每条独立 token；JS 侧存于 window.__rustdyPageJobs[token]）。
struct PageJob {
    id: u64,
    token: u64,
    seq: u64,
    kind: PageReqKind,
    state: PageJobState,
    verify_signaled: bool,
    url: String,
    method: String,
    ct: String,
    body: String,
    tries: u32,
    retry_biz: bool,
    timeout_ms: u64,
    priority: u8,
}

/// 官方页内身份验证（x-tt-verify-passport-decision）轮询状态。
pub enum PassportPoll {
    Pending,
    Passed,
    Failed(String),
}

/// 隐藏页异步创建超时：环境/控制器/初始脚本任一阶段超过该值即按创建失败降级，避免任务永久排队。
const HIDDEN_PAGE_CREATE_TIMEOUT_MS: u64 = 12_000;

/// 隐藏页 WebView2 控制器与核心对象封装（所有调用必须留在 UI 线程 STA 上）。
struct HiddenWebView {
    controller: ICoreWebView2Controller,
    core: ICoreWebView2,
}

impl HiddenWebView {
    fn set_visible(&self, visible: bool) -> windows_core::Result<()> {
        unsafe { self.controller.SetIsVisible(visible) }
    }

    fn evaluate_script(&self, js: &str) -> windows_core::Result<()> {
        let h = HSTRING::from(js);
        let handler = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
        unsafe { self.core.ExecuteScript(&h, &handler) }
    }

    fn evaluate_script_with_callback<F: FnOnce(String) + 'static>(&self, js: &str, cb: F) -> windows_core::Result<()> {
        let h = HSTRING::from(js);
        let handler = ExecuteScriptCompletedHandler::create(Box::new(move |_, res| {
            cb(res);
            Ok(())
        }));
        unsafe { self.core.ExecuteScript(&h, &handler) }
    }

    fn focus(&self) -> windows_core::Result<()> {
        unsafe { self.controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) }
    }

    fn controller(&self) -> ICoreWebView2Controller {
        self.controller.clone()
    }

    fn close(&mut self) {
        unsafe {
            let _ = self.controller.Close();
        }
    }
}

/// 异步创建过程中 WebView2 完成回调（均在 UI 线程消息泵内触发）写入、由 poll 在 UI 线程消费的结果。
enum HiddenCreateEvent {
    EnvReady(Result<ICoreWebView2Environment, String>),
    ControllerReady(Result<ICoreWebView2Controller, String>),
    ScriptReady(Result<(), String>),
}

struct ActiveProfileGuard;

impl ActiveProfileGuard {
    fn new() -> Self {
        ACTIVE_PROFILES.fetch_add(1, Ordering::SeqCst);
        ActiveProfileGuard
    }
}

impl Drop for ActiveProfileGuard {
    fn drop(&mut self) {
        ACTIVE_PROFILES.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 创建过程与 GuardPageFetch 共享的状态：cancelled 置位后，晚到的完成回调只释放刚拿到的 COM 对象，不建页、不泄漏。
struct HiddenCreateShared {
    cancelled: bool,
    events: VecDeque<HiddenCreateEvent>,
    _profile_guard: Arc<ActiveProfileGuard>,
}

/// 同源持久化 Profile 的隐藏页：加载官方首页预热后，在页面内并发 fetch 多个官方接口。
/// 全应用同一时刻最多只保留 1 个实例（由 shell 单槽位持有）；`poll()` 返回 (job_id, 结果) 列表。
pub struct GuardPageFetch {
    dom_probe_tx: std::sync::mpsc::Sender<String>,
    dom_probe_rx: std::sync::mpsc::Receiver<String>,
    dom_probe_inflight: bool,
    dom_probe_last: Instant,
    webview: Option<HiddenWebView>,
    /// 异步创建：环境/控制器/初始脚本回调只把结果放进 create_shared，UI 线程 poll 推进状态机。
    creating: bool,
    create_shared: Rc<RefCell<HiddenCreateShared>>,
    create_started_at: Instant,
    create_failure: Option<String>,
    /// 控制器已就绪、等待 AddScriptToExecuteOnDocumentCreated 完成后再导航。
    pending_webview: Option<HiddenWebView>,
    events_tx: Sender<WebLoginEvent>,
    host: HWND,
    events_rx: Receiver<WebLoginEvent>,
    opened_at: Instant,
    load_started_at: Instant,
    page_loaded: bool,
    pointer_warmed_at: Option<Instant>,
    /// 排队/在飞请求表（单页并发）：写/关注/IM 优先于回复拉取启动。
    jobs: Vec<PageJob>,
    next_job_id: u64,
    next_token: u64,
    launch_seq: u64,
    fetch_tx: Sender<String>,
    fetch_rx: Receiver<String>,
    poll_inflight: bool,
    last_poll: Instant,
    last_used: Instant,
    /// 完全空闲且页面已就绪热身时被挂起可见渲染（SetIsVisible(false)）；任何请求/验证前立即恢复。
    idle_suspended: bool,
    /// 隐藏页物理视口（隐藏回屏幕外时沿用，不随验证弹窗 rect 变化）。
    page_viewport: (i32, i32),
    /// 空闲挂起（默认开启，`RUSTDY_PAGE_TRY_SUSPEND=0` 可关闭）：进入空闲隐藏态后延迟调用 WebView2 TrySuspend 回收内存。
    try_suspend_enabled: bool,
    try_suspend_idle_ms: u64,
    idle_hidden_at: Option<Instant>,
    /// 0=活跃/未挂起 1=TrySuspend 进行中 2=已挂起 3=不支持或失败
    try_suspend_state: Arc<AtomicU8>,
    /// 页级致命错误（如 12s 加载超时）：shell 看到后回收整页并重建，不在坏页上继续叠请求。
    fatal_error: Option<String>,
    /// 提交/取消阶段产生的即时结果（如脚本注入失败），下次 poll 一并交付。
    pending_results: VecDeque<(u64, PageFetchPoll)>,
    passport_token: u64,
    passport_active: bool,
    passport_tx: Sender<String>,
    passport_rx: Receiver<String>,
    passport_poll_inflight: bool,
    passport_last_poll: Instant,
    /// v1.0.86：验证/关注结束后从该隐藏页 WebView2 回读官方 Cookie。
    cookie_tx: Sender<Result<Vec<(String, String)>, String>>,
    cookie_rx: Receiver<Result<Vec<(String, String)>, String>>,
    cookie_inflight_since: Option<Instant>,
    last_cookie_poll: Instant,
    _profile_guard: Arc<ActiveProfileGuard>,
}

impl GuardPageFetch {
    /// 创建唯一隐藏页：只加载官方首页并预热，不自动发起任何请求（所有请求显式 submit，支持单页并发）。
    pub fn open(
        main: HWND,
        rect: (f32, f32, f32, f32),
        scale: f32,
        profile_dir: PathBuf,
    ) -> Result<GuardPageFetch, String> {
        fs::create_dir_all(&profile_dir).map_err(|e| format!("create profile dir: {}", e))?;
        let (_px, _py, orig_pw, orig_ph) = physical_rect(rect, scale);
        let viewport_env = std::env::var("RUSTDY_PAGE_VIEWPORT")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let (vw, vh, override_used, invalid_raw) = match viewport_env {
            Some(raw) => match parse_page_viewport(&raw) {
                Some(vp) => (vp.0, vp.1, true, None),
                None => (DEFAULT_PAGE_VIEWPORT.0, DEFAULT_PAGE_VIEWPORT.1, false, Some(raw)),
            },
            None => (DEFAULT_PAGE_VIEWPORT.0, DEFAULT_PAGE_VIEWPORT.1, false, None),
        };
        let pw = ((vw as f32) * scale).round().max(1.0) as i32;
        let ph = ((vh as f32) * scale).round().max(1.0) as i32;
        if let Some(raw) = invalid_raw {
            crate::logln!(
                "[reply-page] invalid RUSTDY_PAGE_VIEWPORT={:?}; using default {}x{} (orig {}x{}) -> {}x{} physical",
                raw.chars().take(40).collect::<String>(),
                DEFAULT_PAGE_VIEWPORT.0,
                DEFAULT_PAGE_VIEWPORT.1,
                orig_pw,
                orig_ph,
                pw,
                ph
            );
        } else if override_used {
            crate::logln!(
                "[reply-page] page viewport override {}x{} (logical) -> {}x{} physical",
                vw, vh, pw, ph
            );
        } else {
            crate::logln!(
                "[reply-page] page viewport default {}x{} (logical) -> {}x{} physical",
                vw, vh, pw, ph
            );
        }
        let off_x = -(pw + 32);
        let host = create_host(main, off_x, 0, pw, ph)?;
        let (tx, rx) = channel::<WebLoginEvent>();
        let (fetch_tx, fetch_rx) = channel::<String>();
        let (passport_tx, passport_rx) = channel::<String>();
        let (cookie_tx, cookie_rx) = channel::<Result<Vec<(String, String)>, String>>();
        let profile_guard = Arc::new(ActiveProfileGuard::new());
        let create_shared: Rc<RefCell<HiddenCreateShared>> = Rc::new(RefCell::new(HiddenCreateShared {
            cancelled: false,
            events: VecDeque::new(),
            _profile_guard: profile_guard.clone(),
        }));
        let options = CoreWebView2EnvironmentOptions::default();
        unsafe {
            options.set_additional_browser_arguments(PF_BROWSER_ARGS.to_string());
        }
        let handler_shared = create_shared.clone();
        let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |hr, env| {
            let mut st = handler_shared.borrow_mut();
            if st.cancelled {
                drop(env);
                return Ok(());
            }
            let ev = match (hr, env) {
                (Ok(()), Some(env)) => HiddenCreateEvent::EnvReady(Ok(env)),
                (Err(e), _) => HiddenCreateEvent::EnvReady(Err(format!("CreateCoreWebView2Environment: {}", e))),
                (Ok(()), None) => HiddenCreateEvent::EnvReady(Err("CreateCoreWebView2Environment: null environment".into())),
            };
            st.events.push_back(ev);
            Ok(())
        }));
        let profile_w = HSTRING::from(profile_dir.to_string_lossy().as_ref());
        let started_at = Instant::now();
        if let Err(e) = unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                &profile_w,
                &ICoreWebView2EnvironmentOptions::from(options),
                &env_handler,
            )
        } {
            unsafe {
                let _ = DestroyWindow(host);
            }
            return Err(format!("回复页面 WebView2 初始化失败：{}", e));
        }
        crate::logln!("[reply-page] async create requested ({}x{} physical)", pw, ph);
        let try_suspend_enabled = std::env::var("RUSTDY_PAGE_TRY_SUSPEND")
            .map(|v| v.trim() != "0")
            .unwrap_or(true);
        let try_suspend_idle_ms = std::env::var("RUSTDY_PAGE_TRY_SUSPEND_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(3000)
            .max(300);
        let (dom_tx, dom_rx) = channel::<String>();
        Ok(GuardPageFetch {
            dom_probe_tx: dom_tx,
            dom_probe_rx: dom_rx,
            dom_probe_inflight: false,
            dom_probe_last: Instant::now(),
            webview: None,
            creating: true,
            create_shared,
            create_started_at: started_at,
            create_failure: None,
            pending_webview: None,
            events_tx: tx.clone(),
            host,
            events_rx: rx,
            opened_at: started_at,
            load_started_at: started_at,
            page_loaded: false,
            pointer_warmed_at: None,
            jobs: Vec::new(),
            next_job_id: 0,
            next_token: 0,
            launch_seq: 0,
            fetch_tx,
            fetch_rx,
            poll_inflight: false,
            last_poll: Instant::now() - Duration::from_millis(500),
            last_used: Instant::now(),
            idle_suspended: false,
            page_viewport: (pw, ph),
            try_suspend_enabled,
            try_suspend_idle_ms,
            idle_hidden_at: None,
            try_suspend_state: Arc::new(AtomicU8::new(0)),
            fatal_error: None,
            pending_results: VecDeque::new(),
            passport_token: 0,
            passport_active: false,
            passport_tx,
            passport_rx,
            passport_poll_inflight: false,
            passport_last_poll: Instant::now() - Duration::from_millis(500),
            cookie_tx,
            cookie_rx,
            cookie_inflight_since: None,
            last_cookie_poll: Instant::now() - Duration::from_secs(1),
            _profile_guard: profile_guard,
        })
    }

    /// 隐藏页是否仍在异步创建中（尚未拿到控制器/脚本/导航）。
    pub fn is_creating(&self) -> bool {
        self.creating
    }

    /// 异步创建失败原因（shell 取到后按现有打开失败降级路径清理并降级）。
    pub fn take_create_error(&mut self) -> Option<String> {
        self.create_failure.take()
    }

    /// 页面空闲（无在飞/排队请求、无 passport 验证挂起）。
    pub fn is_idle(&self) -> bool {
        self.webview.is_some() && self.jobs.is_empty() && !self.passport_active
    }

    /// 空闲隐藏页降低 Chromium 合成/排版开销：
    /// - suspend=true：仅应在 `is_ready() && is_idle()` 时调用，隐藏 WebView2 可见性并隐藏宿主窗口。
    /// - suspend=false：在 `begin_request` / `show_verify` 前自动恢复宿主与 WebView2 可见性，
    ///   保证签名 SDK 请求期间拥有与原先完全一致的 rAF / 定时器 / 页面可见性环境。
    pub fn set_idle_suspended(&mut self, on: bool) {
        if self.idle_suspended == on {
            if on {
                self.maybe_try_suspend();
            }
            return;
        }
        if self.host.0.is_null() {
            return;
        }
        let Some(wv) = self.webview.as_ref() else { return };
        if on {
            if let Err(e) = wv.set_visible(false) {
                crate::logln!("[reply-page] suspend idle visibility failed: {}", e);
                return;
            }
            unsafe {
                let _ = SetWindowPos(
                    self.host,
                    HWND_TOP,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE | SWP_HIDEWINDOW,
                );
            }
            self.idle_suspended = true;
            self.idle_hidden_at = Some(Instant::now());
            self.maybe_try_suspend();
        } else {
            unsafe {
                let _ = SetWindowPos(
                    self.host,
                    HWND_TOP,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                );
            }
            if let Err(e) = wv.set_visible(true) {
                crate::logln!("[reply-page] resume idle visibility failed: {}", e);
                return;
            }
            self.idle_suspended = false;
            self.idle_hidden_at = None;
            self.resume_from_try_suspend();
        }
    }

    /// 空闲隐藏满阈值后尝试 WebView2 TrySuspend（失败/不支持则仅保留可见性挂起，不重试）。
    fn maybe_try_suspend(&mut self) {
        if !self.try_suspend_enabled || !self.idle_suspended {
            return;
        }
        if self.try_suspend_state.load(Ordering::SeqCst) != 0 {
            return;
        }
        let Some(since) = self.idle_hidden_at else { return };
        if since.elapsed() < Duration::from_millis(self.try_suspend_idle_ms) {
            return;
        }
        let Some(wv) = self.webview.as_ref() else { return };
        let controller = wv.controller();
        let core = match unsafe { controller.CoreWebView2() } {
            Ok(c) => c,
            Err(e) => {
                crate::logln!("[reply-page] TrySuspend skipped: CoreWebView2 unavailable: {}", e);
                self.try_suspend_state.store(3, Ordering::SeqCst);
                return;
            }
        };
        let core3 = match core.cast::<ICoreWebView2_3>() {
            Ok(c) => c,
            Err(e) => {
                crate::logln!("[reply-page] TrySuspend unsupported: {}", e);
                self.try_suspend_state.store(3, Ordering::SeqCst);
                return;
            }
        };
        self.try_suspend_state.store(1, Ordering::SeqCst);
        let state = self.try_suspend_state.clone();
        let core3_cb = core3.clone();
        let t_req = Instant::now();
        let handler = TrySuspendCompletedHandler::create(Box::new(move |hr, ok: bool| {
            let mut susp = windows_core::BOOL(0);
            let is_susp = unsafe { core3_cb.IsSuspended(&mut susp) }.is_ok() && susp.as_bool();
            crate::logln!(
                "[reply-page] TrySuspend result ok={} suspended={} hr={:?} callback_ms={:.1}",
                ok,
                is_susp,
                hr,
                t_req.elapsed().as_secs_f64() * 1000.0
            );
            if ok {
                match state.compare_exchange(1, 2, Ordering::SeqCst, Ordering::SeqCst) {
                    Ok(_) => {}
                    Err(0) => {
                        // TrySuspend 尚未回调完就来了新请求：立即恢复。
                        let _ = unsafe { core3_cb.Resume() };
                        crate::logln!("[reply-page] Resume immediately (request arrived while TrySuspend completing)");
                    }
                    Err(_) => {}
                }
            } else {
                let _ = state.compare_exchange(1, 3, Ordering::SeqCst, Ordering::SeqCst);
            }
            Ok(())
        }));
        match unsafe { core3.TrySuspend(&handler) } {
            Ok(()) => crate::logln!(
                "[reply-page] TrySuspend requested (idle={}ms call_ms={:.1})",
                since.elapsed().as_millis(),
                t_req.elapsed().as_secs_f64() * 1000.0
            ),
            Err(e) => {
                crate::logln!("[reply-page] TrySuspend call failed: {}", e);
                self.try_suspend_state.store(3, Ordering::SeqCst);
            }
        }
    }

    /// 任何请求/验证恢复页面时调用：结束 TrySuspend 挂起状态；若挂起请求仍在途，回调里会补一次 Resume。
    fn resume_from_try_suspend(&mut self) {
        if !self.try_suspend_enabled {
            return;
        }
        let st = self.try_suspend_state.swap(0, Ordering::SeqCst);
        if st != 1 && st != 2 {
            return;
        }
        let Some(wv) = self.webview.as_ref() else { return };
        let controller = wv.controller();
        let Ok(core) = (unsafe { controller.CoreWebView2() }) else { return };
        let Ok(core3) = core.cast::<ICoreWebView2_3>() else { return };
        match unsafe { core3.Resume() } {
            Ok(()) => crate::logln!("[reply-page] Resume from TrySuspend (prev_state={})", st),
            Err(e) => crate::logln!("[reply-page] Resume from TrySuspend failed: {}", e),
        }
    }

    /// 页面已加载且鼠标预热完成：可立即承接新请求（并发下不再要求页面“空闲”）。
    pub fn is_ready(&self) -> bool {
        self.webview.is_some()
            && self.page_loaded
            && self
                .pointer_warmed_at
                .map(|t| t.elapsed() >= Duration::from_millis(320))
                .unwrap_or(false)
    }

    pub fn idle_for(&self) -> Duration {
        self.last_used.elapsed()
    }

    /// 页级致命错误（加载超时等）：shell 取到后应回收整页重建。
    pub fn take_fatal_error(&mut self) -> Option<String> {
        self.fatal_error.take()
    }

    /// 在 UI 线程推进异步创建状态机：消费 WebView2 完成回调写入的事件，依次创建控制器、配置并等待初始脚本，再导航。
    fn poll_creation(&mut self) {
        if self.creating && self.create_started_at.elapsed() >= Duration::from_millis(HIDDEN_PAGE_CREATE_TIMEOUT_MS) {
            self.fail_hidden_create(format!("create timeout ({}ms)", HIDDEN_PAGE_CREATE_TIMEOUT_MS));
            return;
        }
        let events: Vec<HiddenCreateEvent> = {
            let mut st = self.create_shared.borrow_mut();
            st.events.drain(..).collect()
        };
        for ev in events {
            if !self.creating || self.create_failure.is_some() {
                if let HiddenCreateEvent::ControllerReady(Ok(c)) = ev {
                    unsafe {
                        let _ = c.Close();
                    }
                }
                continue;
            }
            match ev {
                HiddenCreateEvent::EnvReady(Ok(env)) => {
                    let shared = self.create_shared.clone();
                    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |hr, controller| {
                        let mut st = shared.borrow_mut();
                        if st.cancelled {
                            if let Some(c) = controller {
                                unsafe {
                                    let _ = c.Close();
                                }
                            }
                            return Ok(());
                        }
                        let ev = match (hr, controller) {
                            (Ok(()), Some(c)) => HiddenCreateEvent::ControllerReady(Ok(c)),
                            (Err(e), _) => HiddenCreateEvent::ControllerReady(Err(format!("CreateCoreWebView2Controller: {}", e))),
                            (Ok(()), None) => HiddenCreateEvent::ControllerReady(Err("CreateCoreWebView2Controller: null controller".into())),
                        };
                        st.events.push_back(ev);
                        Ok(())
                    }));
                    let hwnd60 = windows060::Win32::Foundation::HWND(self.host.0);
                    if let Err(e) = unsafe { env.CreateCoreWebView2Controller(hwnd60, &handler) } {
                        self.fail_hidden_create(format!("CreateCoreWebView2Controller: {}", e));
                        return;
                    }
                }
                HiddenCreateEvent::EnvReady(Err(e)) => {
                    self.fail_hidden_create(e);
                    return;
                }
                HiddenCreateEvent::ControllerReady(Ok(controller)) => {
                    self.setup_controller(controller);
                    if self.create_failure.is_some() {
                        return;
                    }
                }
                HiddenCreateEvent::ControllerReady(Err(e)) => {
                    self.fail_hidden_create(e);
                    return;
                }
                HiddenCreateEvent::ScriptReady(Ok(())) => {
                    let Some(mut wv) = self.pending_webview.take() else {
                        self.fail_hidden_create("script ready without controller".into());
                        return;
                    };
                    let url = HSTRING::from(HOME_URL);
                    if let Err(e) = unsafe { wv.core.Navigate(&url) } {
                        wv.close();
                        self.fail_hidden_create(format!("Navigate: {}", e));
                        return;
                    }
                    self.webview = Some(wv);
                    self.creating = false;
                    self.opened_at = Instant::now();
                    self.load_started_at = Instant::now();
                    self.page_loaded = false;
                    self.pointer_warmed_at = None;
                    crate::logln!("[reply-page] opened hidden official home with persistent profile ({}x{} physical)", self.page_viewport.0, self.page_viewport.1);
                    crate::logln!("[hidden-page] async create completed ms={:.0}", self.create_started_at.elapsed().as_secs_f64() * 1000.0);
                }
                HiddenCreateEvent::ScriptReady(Err(e)) => {
                    self.fail_hidden_create(e);
                    return;
                }
            }
        }
    }

    /// 控制器就绪后配置 WebView2（设置/导航拦截/页面加载事件/初始静音脚本），完成后挂起等待脚本回调。
    fn setup_controller(&mut self, controller: ICoreWebView2Controller) {
        let core = match unsafe { controller.CoreWebView2() } {
            Ok(c) => c,
            Err(e) => {
                unsafe {
                    let _ = controller.Close();
                }
                self.fail_hidden_create(format!("CoreWebView2: {}", e));
                return;
            }
        };
        let (pw, ph) = self.page_viewport;
        let cfg: Result<(), String> = (|| {
            unsafe {
                controller
                    .SetBounds(windows060::Win32::Foundation::RECT { left: 0, top: 0, right: pw.max(1), bottom: ph.max(1) })
                    .map_err(|e| format!("SetBounds: {}", e))?;
                controller.SetIsVisible(true).map_err(|e| format!("SetIsVisible: {}", e))?;
                if let Ok(c2) = controller.cast::<ICoreWebView2Controller2>() {
                    let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { R: 0, G: 0, B: 0, A: 255 });
                }
                let settings = core.Settings().map_err(|e| format!("Settings: {}", e))?;
                settings.SetIsStatusBarEnabled(false).map_err(|e| format!("SetIsStatusBarEnabled: {}", e))?;
                settings.SetAreDefaultContextMenusEnabled(false).map_err(|e| format!("SetAreDefaultContextMenusEnabled: {}", e))?;
                settings.SetIsZoomControlEnabled(false).map_err(|e| format!("SetIsZoomControlEnabled: {}", e))?;
                settings.SetAreDevToolsEnabled(false).map_err(|e| format!("SetAreDevToolsEnabled: {}", e))?;
                settings.SetIsScriptEnabled(true).map_err(|e| format!("SetIsScriptEnabled: {}", e))?;
            }
            Ok(())
        })();
        if let Err(e) = cfg {
            unsafe {
                let _ = controller.Close();
            }
            self.fail_hidden_create(e);
            return;
        }
        let reg: Result<(), String> = (|| {
            let mut token = 0i64;
            let start_tx = self.events_tx.clone();
            unsafe {
                core.add_ContentLoading(
                    &ContentLoadingEventHandler::create(Box::new(move |webview, _| {
                        let Some(webview) = webview else { return Ok(()) };
                        let host = webview_source_host(&webview);
                        let _ = start_tx.send(WebLoginEvent::PageStarted(host));
                        let js = HSTRING::from(WV_MUTE_JS);
                        let _ = webview.ExecuteScript(&js, &ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(()))));
                        Ok(())
                    })),
                    &mut token,
                )
                .map_err(|e| format!("add_ContentLoading: {}", e))?;
                let load_tx = self.events_tx.clone();
                core.add_NavigationCompleted(
                    &NavigationCompletedEventHandler::create(Box::new(move |webview, _| {
                        let Some(webview) = webview else { return Ok(()) };
                        let host = webview_source_host(&webview);
                        let _ = load_tx.send(WebLoginEvent::PageLoaded(host));
                        Ok(())
                    })),
                    &mut token,
                )
                .map_err(|e| format!("add_NavigationCompleted: {}", e))?;
                let nav_tx = self.events_tx.clone();
                core.add_NavigationStarting(
                    &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                        let Some(args) = args else { return Ok(()) };
                        let mut uri = PWSTR::null();
                        args.Uri(&mut uri)?;
                        let u = take_pwstr(uri);
                        if !is_official_url(&u) {
                            let host = host_of(&u);
                            crate::logln!("[reply-page] blocked non-official navigation host={}", host);
                            let _ = nav_tx.send(WebLoginEvent::Blocked(host));
                            args.SetCancel(true)?;
                        }
                        Ok(())
                    })),
                    &mut token,
                )
                .map_err(|e| format!("add_NavigationStarting: {}", e))?;
                let popup_tx = self.events_tx.clone();
                core.add_NewWindowRequested(
                    &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                        let Some(args) = args else { return Ok(()) };
                        let mut uri = PWSTR::null();
                        args.Uri(&mut uri)?;
                        let u = take_pwstr(uri);
                        let host = host_of(&u);
                        crate::logln!("[reply-page] blocked popup host={}", host);
                        let _ = popup_tx.send(WebLoginEvent::Blocked(format!("弹窗 {}", host)));
                        args.SetHandled(true)?;
                        Ok(())
                    })),
                    &mut token,
                )
                .map_err(|e| format!("add_NewWindowRequested: {}", e))?;
            }
            Ok(())
        })();
        if let Err(e) = reg {
            unsafe {
                let _ = controller.Close();
            }
            self.fail_hidden_create(e);
            return;
        }
        let script_shared = self.create_shared.clone();
        let script_handler = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(move |hr, _id| {
            let mut st = script_shared.borrow_mut();
            if st.cancelled {
                return Ok(());
            }
            let ev = match hr {
                Ok(()) => HiddenCreateEvent::ScriptReady(Ok(())),
                Err(e) => HiddenCreateEvent::ScriptReady(Err(format!("AddScriptToExecuteOnDocumentCreated: {}", e))),
            };
            st.events.push_back(ev);
            Ok(())
        }));
        let js = HSTRING::from(WV_MUTE_JS);
        if let Err(e) = unsafe { core.AddScriptToExecuteOnDocumentCreated(&js, &script_handler) } {
            unsafe {
                let _ = controller.Close();
            }
            self.fail_hidden_create(format!("AddScriptToExecuteOnDocumentCreated: {}", e));
            return;
        }
        self.pending_webview = Some(HiddenWebView { controller, core });
    }

    fn fail_hidden_create(&mut self, reason: String) {
        let reason = reason.chars().take(200).collect::<String>();
        self.creating = false;
        self.create_failure = Some(reason.clone());
        self.cleanup_create_resources();
        crate::logln!(
            "[hidden-page] async create failed after {:.0}ms: {}",
            self.create_started_at.elapsed().as_secs_f64() * 1000.0,
            reason
        );
    }

    fn cleanup_create_resources(&mut self) {
        {
            let mut st = self.create_shared.borrow_mut();
            st.cancelled = true;
            for ev in st.events.drain(..) {
                if let HiddenCreateEvent::ControllerReady(Ok(c)) = ev {
                    unsafe {
                        let _ = c.Close();
                    }
                }
            }
        }
        if let Some(mut wv) = self.pending_webview.take() {
            wv.close();
        }
        if let Some(mut wv) = self.webview.take() {
            wv.close();
        }
        if !self.host.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.host);
            }
            self.host = HWND(std::ptr::null_mut());
        }
    }

    /// 楼中楼回复专用页内读取：最多 2 次尝试并开启非零 status_code 页内退避重试；
    /// 单次 XHR 超时收紧到 4.5s、退避间隔 220ms 起，总预算 11s，兼顾成功率与首包延迟。
    pub fn begin_reply_fetch(&mut self, url: String) -> Result<u64, String> {
        self.submit_request(url, "GET", "", "", PageReqKind::Fetch, 2, true, Some(11_000), PAGE_JOB_PRIO_NORMAL)
    }

    /// 复用隐藏官方页，经 Chrome 网络上下文发送 IM 二进制 protobuf POST。
    /// body_b64 为原始请求体的 base64；响应以 PageFetchPoll::Binary 返回。
    pub fn begin_im_post(&mut self, url: String, body_b64: String) -> Result<u64, String> {
        self.submit_request(url, "POST", "application/x-protobuf", &body_b64, PageReqKind::ImBinary, 1, false, None, PAGE_JOB_PRIO_HIGH)
    }

    /// 交互写接口统一入口（点赞/收藏/评论赞/评论发布/弹幕/稍后再看等）：
    /// 页面内 fetch + 页内重试（tries 次），retry_biz 控制是否重试非零 status_code。
    /// 优先级高于回复拉取，无需等待页面空闲。
    pub fn begin_write(&mut self, url: String, content_type: &str, body: &str, tries: u32, retry_biz: bool) -> Result<u64, String> {
        self.submit_request(url, "POST", content_type, body, PageReqKind::Write, tries, retry_biz, None, PAGE_JOB_PRIO_HIGH)
    }

    /// v1.0.86：经官方首页自己的关注模块发关注/取关（带完整公共参数与官方签名；
    /// 命中二次验证时由官方拦截器弹窗并自动重放同一请求），模块不可用时自动回退手拼 fetch。
    pub fn begin_follow(&mut self, uid: &str, on: bool) -> Result<u64, String> {
        let url = follow_page_url();
        let body = format!("user_id={}&type={}", crate::feed::query_escape(uid), if on { 1 } else { 0 });
        self.submit_request(
            url,
            "POST",
            "application/x-www-form-urlencoded; charset=UTF-8",
            &body,
            PageReqKind::Follow { uid: uid.to_string(), on },
            3,
            true,
            None,
            PAGE_JOB_PRIO_HIGH,
        )
    }

    /// 取消一条仍在排队/在飞的请求：从任务表移除并中止页内 XHR/fetch。
    pub fn cancel_job(&mut self, id: u64) -> bool {
        let Some(pos) = self.jobs.iter().position(|j| j.id == id) else { return false };
        let job = self.jobs.remove(pos);
        if matches!(job.state, PageJobState::Running { .. }) {
            if let Some(wv) = self.webview.as_ref() {
                let js = PAGE_ABORT_JOB_JS.replace("__RUSTDY_TOKEN__", &job.token.to_string());
                let _ = wv.evaluate_script(&js);
            }
        }
        self.last_used = Instant::now();
        crate::logln!("[reply-page] cancelled job={} kind={}", id, job_kind_name(&job.kind));
        true
    }

    /// 将隐藏官方页移到主窗口的验证弹窗区域内并聚焦（用于身份验证交互）。
    pub fn show_verify(&mut self, rect: (f32, f32, f32, f32), scale: f32) {
        if self.host.0.is_null() {
            return;
        }
        self.set_idle_suspended(false);
        let (px, py, pw, ph) = physical_rect(rect, scale);
        unsafe {
            let _ = SetWindowPos(
                self.host,
                HWND_TOP,
                px,
                py,
                pw.max(1),
                ph.max(1),
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
            );
        }
        if let Some(wv) = self.webview.as_ref() {
            let _ = wv.focus();
        }
        crate::logln!("[follow-verify] official page shown in modal ({}x{})", pw, ph);
    }

    /// 验证结束后把官方页移回屏幕外，保留页面供后续复用。
    pub fn hide_verify(&mut self, _rect: (f32, f32, f32, f32), _scale: f32) {
        if self.host.0.is_null() {
            return;
        }
        let (pw, ph) = self.page_viewport;
        let x = -(pw + 32);
        unsafe {
            let _ = SetWindowPos(
                self.host,
                HWND_TOP,
                x,
                0,
                pw.max(1),
                ph.max(1),
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
            );
        }
        self.idle_suspended = false;
        if self.is_idle() {
            self.set_idle_suspended(true);
        }
        crate::logln!("[follow-verify] official page hidden again");
    }

    /// 在完整官方首页里调用抖音自带的 passport 二次验证调度器，
    /// decision 为网关返回的 x-tt-verify-passport-decision 原文。
    pub fn start_passport_verify(&mut self, decision: &str) -> Result<(), String> {
        self.set_idle_suspended(false);
        let Some(wv) = self.webview.as_ref() else {
            return Err("official page gone".into());
        };
        self.passport_token = self.passport_token.wrapping_add(1).max(1);
        while self.passport_rx.try_recv().is_ok() {}
        self.passport_poll_inflight = false;
        self.passport_last_poll = Instant::now() - Duration::from_millis(500);
        let js = PASSPORT_VERIFY_START_JS
            .replace("__RUSTDY_TOKEN__", &self.passport_token.to_string())
            .replace(
                "__RUSTDY_DECISION__",
                &serde_json::to_string(decision).unwrap_or_else(|_| "\"\"".into()),
            );
        wv.evaluate_script(&js)
            .map_err(|e| format!("passport verify script failed: {}", e))?;
        self.passport_active = true;
        self.last_used = Instant::now();
        crate::logln!(
            "[follow-verify] started official passport verify decision_len={}",
            decision.len()
        );
        Ok(())
    }

    pub fn poll_passport_verify(&mut self) -> PassportPoll {
        if !self.passport_active {
            return PassportPoll::Pending;
        }
        if !self.passport_poll_inflight
            && self.passport_last_poll.elapsed() >= Duration::from_millis(150)
        {
            if let Some(wv) = self.webview.as_ref() {
                let tx = self.passport_tx.clone();
                self.passport_poll_inflight = true;
                self.passport_last_poll = Instant::now();
                if let Err(e) = wv.evaluate_script_with_callback(PASSPORT_STATE_JS, move |raw| {
                    let _ = tx.send(raw);
                }) {
                    self.passport_poll_inflight = false;
                    crate::logln!("[follow-verify] state poll script failed: {}", e);
                }
            }
        }
        if let Ok(raw) = self.passport_rx.try_recv() {
            self.passport_poll_inflight = false;
            match parse_passport_raw(&raw) {
                Ok(Some(st)) => {
                    if st.token != self.passport_token || !st.done {
                        return PassportPoll::Pending;
                    }
                    self.passport_active = false;
                    self.last_used = Instant::now();
                    if st.state == "passed" {
                        crate::logln!("[follow-verify] official passport verify passed");
                        return PassportPoll::Passed;
                    }
                    let msg = if st.message.is_empty() {
                        "身份验证未完成".to_string()
                    } else {
                        st.message.clone()
                    };
                    crate::logln!(
                        "[follow-verify] official passport verify failed state={} message={}",
                        st.state,
                        msg.chars().take(160).collect::<String>()
                    );
                    return PassportPoll::Failed(msg);
                }
                Ok(None) => {}
                Err(e) => crate::logln!("[follow-verify] state parse error: {}", e),
            }
        }
        PassportPoll::Pending
    }

    fn submit_request(
        &mut self,
        url: String,
        method: &str,
        ct: &str,
        body: &str,
        kind: PageReqKind,
        tries: u32,
        retry_biz: bool,
        timeout_override_ms: Option<u64>,
        priority: u8,
    ) -> Result<u64, String> {
        if self.create_failure.is_some() {
            return Err("reply page load failed".into());
        }
        if self.webview.is_none() && !self.creating {
            return Err("reply page closed".into());
        }
        // 先排空上一轮事件/探测，防止残留 PageStarted 误判为「本次请求期间页面导航」。
        let mut drained = self.poll();
        if self.create_failure.is_some() {
            return Err("reply page load failed".into());
        }
        if self.webview.is_none() && !self.creating {
            return Err("reply page closed".into());
        }
        if !drained.is_empty() {
            // 正常不应出现（调用方每帧统一 poll 并消费事件）；暂存到 pending_results，下次 poll 一并交付，绝不丢事件。
            self.pending_results.append(&mut drained.drain(..).collect());
        }
        self.set_idle_suspended(false);
        let tries = tries.max(1).min(4);
        let timeout_ms = timeout_override_ms.unwrap_or(if tries <= 1 { 12_000 } else { (tries as u64) * 13_000 + 12_000 });
        self.next_job_id += 1;
        self.next_token = self.next_token.wrapping_add(1).max(1);
        self.launch_seq += 1;
        let id = self.next_job_id;
        self.jobs.push(PageJob {
            id,
            token: self.next_token,
            seq: self.launch_seq,
            kind,
            state: PageJobState::Queued,
            verify_signaled: false,
            url,
            method: method.into(),
            ct: ct.into(),
            body: body.into(),
            tries,
            retry_biz,
            timeout_ms,
            priority,
        });
        self.last_used = Instant::now();
        // 页面已就绪立即发出；未加载/预热中则留在队列，由 poll 在就绪后按优先级统一发出。
        self.try_launch_queued();
        Ok(id)
    }

    /// 按优先级（写/关注/IM 先于回复拉取）+ 提交顺序发出排队任务，直到并发上限。
    fn try_launch_queued(&mut self) {
        if !self.page_loaded || self.webview.is_none() {
            return;
        }
        let warmed = self
            .pointer_warmed_at
            .map(|t| t.elapsed() >= Duration::from_millis(320))
            .unwrap_or(false);
        if !warmed {
            return;
        }
        loop {
            let running = self
                .jobs
                .iter()
                .filter(|j| matches!(j.state, PageJobState::Running { .. }))
                .count();
            if running >= MAX_CONCURRENT_PAGE_JOBS {
                break;
            }
            let next = self
                .jobs
                .iter()
                .filter(|j| matches!(j.state, PageJobState::Queued))
                .min_by_key(|j| (j.priority, j.seq))
                .map(|j| j.id);
            let Some(id) = next else { break };
            if let Err(e) = self.launch_fetch(id) {
                self.finish_job_failed(id, e);
            }
        }
    }

    fn launch_fetch(&mut self, id: u64) -> Result<(), String> {
        self.set_idle_suspended(false);
        let Some(pos) = self.jobs.iter().position(|j| j.id == id) else {
            return Ok(());
        };
        let job = &self.jobs[pos];
        let token_s = job.token.to_string();
        let js = match &job.kind {
            PageReqKind::Fetch | PageReqKind::Write => PAGE_FETCH_START_JS
                .replace("__RUSTDY_URL__", &serde_json::to_string(&job.url).unwrap_or_else(|_| "\"\"".into()))
                .replace("__RUSTDY_METHOD__", &serde_json::to_string(&job.method).unwrap_or_else(|_| "\"GET\"".into()))
                .replace("__RUSTDY_CT__", &serde_json::to_string(&job.ct).unwrap_or_else(|_| "\"\"".into()))
                .replace("__RUSTDY_BODY__", &serde_json::to_string(&job.body).unwrap_or_else(|_| "\"\"".into()))
                .replace("__RUSTDY_TRIES__", &job.tries.to_string())
                .replace("__RUSTDY_RETRY_BIZ__", if job.retry_biz { "true" } else { "false" })
                .replace("__RUSTDY_TIMEOUT_MS__", &job.timeout_ms.to_string())
                .replace("__RUSTDY_TOKEN__", &token_s),
            PageReqKind::Follow { uid, on } => OFFICIAL_FOLLOW_START_JS
                .replace("__RUSTDY_URL__", &serde_json::to_string(&job.url).unwrap_or_else(|_| "\"\"".into()))
                .replace("__RUSTDY_CT__", &serde_json::to_string(&job.ct).unwrap_or_else(|_| "\"\"".into()))
                .replace("__RUSTDY_BODY__", &serde_json::to_string(&job.body).unwrap_or_else(|_| "\"\"".into()))
                .replace("__RUSTDY_UID__", &serde_json::to_string(uid).unwrap_or_else(|_| "\"\"".into()))
                .replace("__RUSTDY_TYPE__", if *on { "1" } else { "0" })
                .replace("__RUSTDY_TOKEN__", &token_s),
            PageReqKind::ImBinary => PAGE_IM_BINARY_JS
                .replace("__RUSTDY_URL__", &serde_json::to_string(&job.url).unwrap_or_else(|_| "\"\"".into()))
                .replace("__RUSTDY_B64__", &serde_json::to_string(&job.body).unwrap_or_else(|_| "\"\"".into()))
                .replace("__RUSTDY_TOKEN__", &token_s),
        };
        let kind_name = job_kind_name(&job.kind);
        let Some(wv) = self.webview.as_ref() else {
            return Err("reply page webview gone".into());
        };
        wv.evaluate_script(&js)
            .map_err(|e| format!("page fetch script failed: {}", e))?;
        let inflight = self
            .jobs
            .iter()
            .filter(|j| matches!(j.state, PageJobState::Running { .. }))
            .count()
            + 1;
        if let Some(job) = self.jobs.get_mut(pos) {
            job.state = PageJobState::Running { started_at: Instant::now() };
        }
        self.last_poll = Instant::now() - Duration::from_millis(500);
        crate::logln!(
            "[reply-page] started in-page fetch job={} kind={} inflight={} (opened {:.0}ms ago)",
            id,
            kind_name,
            inflight,
            self.opened_at.elapsed().as_secs_f64() * 1000.0
        );
        Ok(())
    }

    fn finish_job_failed(&mut self, id: u64, reason: String) {
        if let Some(pos) = self.jobs.iter().position(|j| j.id == id) {
            let job = self.jobs.remove(pos);
            crate::logln!(
                "[reply-page] fetch failed job={} kind={}: {}",
                id,
                job_kind_name(&job.kind),
                reason.chars().take(140).collect::<String>()
            );
            self.pending_results.push_back((id, PageFetchPoll::Failed(reason)));
            self.last_used = Instant::now();
        }
    }

/// 统一轮询：返回本帧新完成的 (job_id, 结果) 列表（不含 Pending）；页级错误经 `take_fatal_error` 暴露。
    pub fn poll(&mut self) -> Vec<(u64, PageFetchPoll)> {
        let mut events: Vec<(u64, PageFetchPoll)> = Vec::new();
        while let Some(item) = self.pending_results.pop_front() {
            events.push(item);
        }
        if self.creating {
            // 异步创建中：推进环境/控制器/初始脚本状态机；未就绪前作业只在队列里等，不判 closed。
            self.poll_creation();
            if self.creating || self.create_failure.is_some() {
                return events;
            }
        }
        if self.webview.is_none() {
            for job in self.jobs.drain(..) {
                events.push((job.id, PageFetchPoll::Failed("reply page closed".into())));
            }
            return events;
        }
        // DOM + 安全 SDK 双就绪探测：重型首页 PageLoadEvent::Finished 可能因子资源慢/缺失延迟很久，
        // 只要 document.readyState==complete 且 window.bdms 存在即可认定可签名，避免预热/点击无谓等待。
        while let Ok(flag) = self.dom_probe_rx.try_recv() {
            self.dom_probe_inflight = false;
            if flag.contains('1') && !self.page_loaded && self.webview.is_some() {
                self.page_loaded = true;
                self.pointer_warmed_at = Some(Instant::now());
                crate::logln!("[reply-page] DOM+SDK ready via probe; warming pointer");
                if let Some(wv) = self.webview.as_ref() {
                    let _ = wv.evaluate_script(POINTER_WARM_JS);
                }
            }
        }
        if !self.page_loaded && !self.dom_probe_inflight && self.dom_probe_last.elapsed() >= Duration::from_millis(200) {
            if let Some(wv) = self.webview.as_ref() {
                let tx = self.dom_probe_tx.clone();
                self.dom_probe_last = Instant::now();
                if wv.evaluate_script_with_callback("((document.readyState === 'interactive' || document.readyState === 'complete') && !!window.bdms) ? '1' : '0'", move |raw| {
                    let _ = tx.send(raw);
                }).is_ok() {
                    self.dom_probe_inflight = true;
                }
            }
        }

        while let Ok(ev) = self.events_rx.try_recv() {
            match ev {
                WebLoginEvent::PageLoaded(host) => {
                    if !self.page_loaded {
                        self.page_loaded = true;
                        self.pointer_warmed_at = Some(Instant::now());
                        crate::logln!("[reply-page] page loaded host={}; warming pointer", host);
                        if let Some(wv) = self.webview.as_ref() {
                            if let Err(e) = wv.evaluate_script(POINTER_WARM_JS) {
                                crate::logln!("[reply-page] pointer warm failed: {}", e);
                            }
                        }
                    }
                }
                WebLoginEvent::PageStarted(host) => {
                    let inflight = self.jobs.iter().filter(|j| matches!(j.state, PageJobState::Running { .. })).count();
                    if inflight > 0 {
                        crate::logln!("[reply-page] page navigated during {} in-flight fetch(es) host={}; will relaunch after load", inflight, host);
                    }
                    self.page_loaded = false;
                    self.load_started_at = Instant::now();
                    self.pointer_warmed_at = None;
                    self.poll_inflight = false;
                    while self.fetch_rx.try_recv().is_ok() {}
                    // 导航会清空页面 JS 上下文：在飞任务回到排队态，加载预热完成后统一重发。
                    for job in self.jobs.iter_mut() {
                        if matches!(job.state, PageJobState::Running { .. }) {
                            job.state = PageJobState::Queued;
                        }
                    }
                }
                WebLoginEvent::Blocked(_) => {}
            }
        }
        if !self.page_loaded {
            if self.load_started_at.elapsed() >= Duration::from_secs(12) {
                let reason = "reply page load timeout (12s)".to_string();
                crate::logln!("[reply-page] {}", reason);
                self.fatal_error = Some(reason);
                for job in self.jobs.drain(..) {
                    events.push((job.id, PageFetchPoll::Failed("reply page load timeout (12s)".into())));
                }
            }
            return events;
        }
        self.try_launch_queued();
        while let Some(item) = self.pending_results.pop_front() {
            events.push(item);
        }
        let running_tokens: Vec<u64> = self.jobs.iter().filter_map(|j| match j.state {
            PageJobState::Running { .. } => Some(j.token),
            _ => None,
        }).collect();
        if !running_tokens.is_empty() && !self.poll_inflight && self.last_poll.elapsed() >= Duration::from_millis(80) {
            if let Some(wv) = self.webview.as_ref() {
                let tokens = format!("[{}]", running_tokens.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(","));
                let js = PAGE_FETCH_STATE_JS.replace("__RUSTDY_TOKENS__", &tokens);
                let tx = self.fetch_tx.clone();
                self.poll_inflight = true;
                self.last_poll = Instant::now();
                if let Err(e) = wv.evaluate_script_with_callback(&js, move |raw| {
                    let _ = tx.send(raw);
                }) {
                    self.poll_inflight = false;
                    crate::logln!("[reply-page] state poll script failed: {}", e);
                }
            }
        }
        if let Ok(raw) = self.fetch_rx.try_recv() {
            self.poll_inflight = false;
            match parse_page_fetch_list_raw(&raw) {
                Ok(states) => {
                    for st in states {
                        if let Some(ev) = self.handle_job_state(st) {
                            events.push(ev);
                        }
                    }
                }
                Err(e) => {
                    crate::logln!("[reply-page] state parse error: {}", e);
                }
            }
        }
        while let Some(item) = self.pending_results.pop_front() {
            events.push(item);
        }
        // 逐任务超时：官方关注模块含二次验证交互等待，整体超时放宽到 310s；写/读 fetch 按页内预算 + 8s 余量。
        let mut expired: Vec<(u64, String)> = Vec::new();
        for job in self.jobs.iter() {
            if let PageJobState::Running { started_at } = job.state {
                let secs = match job.kind {
                    PageReqKind::Follow { .. } => 310,
                    _ => job.timeout_ms / 1000 + 8,
                };
                if started_at.elapsed() >= Duration::from_secs(secs) {
                    expired.push((job.id, format!("page fetch timeout ({}s)", secs)));
                }
            }
        }
        for (id, msg) in expired {
            self.finish_job_failed(id, msg);
        }
        while let Some(item) = self.pending_results.pop_front() {
            events.push(item);
        }
        events
    }

    /// 单条任务状态落账：未完成时仅处理关注二次验证弹窗信号；完成时生成 Done/Binary/Failed/Passport 事件。
    fn handle_job_state(&mut self, st: PageFetchState) -> Option<(u64, PageFetchPoll)> {
        let idx = self.jobs.iter().position(|j| j.token == st.token)?;
        if !st.done {
            let job = &mut self.jobs[idx];
            // v1.0.86：官方关注模块命中二次验证——官方拦截器已在页面内渲染验证弹窗，请求仍挂起；
            // 先通知 shell 把页面显示到弹窗区（只通知一次），继续等用户完成验证后自动重放的结果。
            if st.verify && !job.verify_signaled && matches!(job.kind, PageReqKind::Follow { .. }) {
                job.verify_signaled = true;
                crate::logln!("[follow-page] official verify UI detected in page; showing modal");
                return Some((job.id, PageFetchPoll::VerifyShown));
            }
            return None;
        }
        let job = self.jobs.remove(idx);
        let id = job.id;
        let kind_name = job_kind_name(&job.kind);
        let took = match job.state {
            PageJobState::Running { started_at } => started_at.elapsed().as_secs_f64() * 1000.0,
            PageJobState::Queued => self.opened_at.elapsed().as_secs_f64() * 1000.0,
        };
        self.last_used = Instant::now();
        if !st.error.is_empty() {
            crate::logln!(
                "[reply-page] fetch error job={} kind={} after {:.0}ms attempts={}: {}",
                id,
                kind_name,
                took,
                st.attempts,
                st.error.chars().take(140).collect::<String>()
            );
            return Some((id, PageFetchPoll::Failed(format!("page fetch error: {}", st.error))));
        }
        if st.verify && st.text.is_empty() {
            crate::logln!(
                "[reply-page] in-page verification/captcha job={} kind={} after {:.0}ms attempts={}",
                id,
                kind_name,
                took,
                st.attempts
            );
            return Some((id, PageFetchPoll::Failed("page fetch held back by verification".into())));
        }
        if st.text.is_empty() && !st.passport.is_empty() {
            let parsed = serde_json::from_str::<serde_json::Value>(&st.passport).ok();
            let flow = parsed
                .as_ref()
                .and_then(|v| v.get("account_flow").and_then(|x| x.as_str()))
                .unwrap_or("");
            let scene = parsed
                .as_ref()
                .and_then(|v| {
                    v.get("event_params")
                        .and_then(|e| e.get("verify_scene"))
                        .and_then(|x| x.as_str())
                })
                .unwrap_or("");
            let has_url = parsed
                .as_ref()
                .map(|v| {
                    v.get("url").and_then(|x| x.as_str()).map(|u| !u.is_empty()).unwrap_or(false)
                        || v.get("verify_from").and_then(|x| x.as_str()) == Some("verify_center")
                })
                .unwrap_or(false);
            crate::logln!(
                "[reply-page] fetch empty 200 passport-decision job={} kind={} after {:.0}ms flow={} scene={} has_verify_url={}",
                id,
                kind_name,
                took,
                flow,
                scene,
                has_url
            );
            if flow == "verify" {
                return Some((id, PageFetchPoll::Passport(st.passport)));
            }
            return Some((id, PageFetchPoll::Failed("抖音拒绝了操作（账号安全验证未通过）".into())));
        }
        if st.binary || matches!(job.kind, PageReqKind::ImBinary) {
            if st.http != 200 {
                crate::logln!(
                    "[reply-page] binary fetch HTTP {} job={} after {:.0}ms attempts={}",
                    st.http,
                    id,
                    took,
                    st.attempts
                );
                return Some((id, PageFetchPoll::Failed(format!("page fetch HTTP {}", st.http))));
            }
            use base64::Engine as _;
            let raw = match base64::engine::general_purpose::STANDARD.decode(st.body_b64.as_bytes()) {
                Ok(b) => b,
                Err(e) => return Some((id, PageFetchPoll::Failed(format!("binary decode failed: {}", e)))),
            };
            if raw.is_empty() {
                return Some((id, PageFetchPoll::Failed("抖音拒绝了操作（HTTP 200 空响应）".into())));
            }
            crate::logln!(
                "[reply-page] binary fetch ok job={} kind={} status={} bytes={} after {:.0}ms",
                id,
                kind_name,
                st.http,
                raw.len(),
                took
            );
            return Some((id, PageFetchPoll::Binary { status: st.http, body: raw }));
        }
        if st.http != 200 {
            crate::logln!(
                "[reply-page] fetch HTTP {} job={} kind={} after {:.0}ms attempts={}",
                st.http,
                id,
                kind_name,
                took,
                st.attempts
            );
            return Some((id, PageFetchPoll::Failed(format!("page fetch HTTP {}", st.http))));
        }
        if st.text.is_empty() {
            crate::logln!(
                "[reply-page] fetch empty 200 job={} kind={} after {:.0}ms attempts={}",
                id,
                kind_name,
                took,
                st.attempts
            );
            return Some((id, PageFetchPoll::Failed("抖音拒绝了操作（HTTP 200 空响应）".into())));
        }
        crate::logln!(
            "[reply-page] fetch ok job={} kind={} status=200 bytes={} after {:.0}ms attempts={}",
            id,
            kind_name,
            st.text.len(),
            took,
            st.attempts
        );
        Some((id, PageFetchPoll::Done(st.text)))
    }

    /// v1.0.86：读取该隐藏页 WebView2 的官方 Cookie（非阻塞，结果经 channel 回传）。
    pub fn start_cookie_poll(&mut self) -> Result<bool, String> {
        let interval = Duration::from_millis(400);
        if let Some(t0) = self.cookie_inflight_since {
            if t0.elapsed() < Duration::from_millis(3000) {
                return Ok(false);
            }
            self.cookie_inflight_since = None;
        }
        if self.last_cookie_poll.elapsed() < interval {
            return Ok(false);
        }
        self.last_cookie_poll = Instant::now();
        let wv = self.webview.as_ref().ok_or_else(|| "page webview closed".to_string())?;
        start_hidden_webview_cookie_poll(wv, &self.cookie_tx)?;
        self.cookie_inflight_since = Some(Instant::now());
        Ok(true)
    }

    pub fn take_cookie_result(&mut self) -> Option<Result<Vec<(String, String)>, String>> {
        match self.cookie_rx.try_recv() {
            Ok(res) => {
                self.cookie_inflight_since = None;
                Some(res)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.cookie_inflight_since = None;
                None
            }
        }
    }

    pub fn destroy(&mut self) {
        self.creating = false;
        self.cleanup_create_resources();
    }
}

impl Drop for GuardPageFetch {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// 从 ICoreWebView2 当前 Source 提取 host（页面加载事件用）。
fn webview_source_host(core: &ICoreWebView2) -> String {
    let mut pw = PWSTR::null();
    if unsafe { core.Source(&mut pw) }.is_ok() {
        host_of(&take_pwstr(pw))
    } else {
        String::new()
    }
}

unsafe extern "system" fn host_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn create_host(parent: HWND, x: i32, y: i32, w: i32, h: i32) -> Result<HWND, String> {
    unsafe {
        let hm = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW: {}", e))?;
        let hinst = windows::Win32::Foundation::HINSTANCE(hm.0);
        let cls = w!("RustDyWebLoginHost");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(host_wndproc),
            hInstance: hinst,
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            cls,
            windows::core::PCWSTR::null(),
            WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN,
            x,
            y,
            w.max(1),
            h.max(1),
            parent,
            HMENU(std::ptr::null_mut()),
            hinst,
            None,
        )
        .map_err(|e| format!("创建登录页面容器失败：{}", e))?;
        let _ = SetWindowPos(
            hwnd,
            HWND_TOP,
            x,
            y,
            w.max(1),
            h.max(1),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        Ok(hwnd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_navigation_allowlist_is_strict() {
        assert!(is_official_url("https://www.douyin.com/user/self"));
        assert!(is_official_url("https://sso.douyin.com/passport/web/login"));
        assert!(is_official_url("https://douyin.com/"));
        assert!(is_official_url("https://www.iesdouyin.com/share/user/1"));
        assert!(!is_official_url("http://www.douyin.com/"));
        assert!(!is_official_url("https://www.douyin.com.evil.example/"));
        assert!(!is_official_url("https://evil.example/https://www.douyin.com"));
        assert!(!is_official_url("https://evil-douyin.com/"));
        assert!(!is_official_url("javascript:alert(1)"));
        assert_eq!(host_of("https://www.douyin.com:443/user/self?secret=1#x"), "www.douyin.com");
        assert_eq!(host_of("https://user:pass@www.douyin.com/x"), "www.douyin.com");
    }

    #[test]
    fn page_viewport_default_and_parse() {
        assert_eq!(DEFAULT_PAGE_VIEWPORT, (800, 450));
        assert_eq!(parse_page_viewport("1024x576"), Some((1024, 576)));
        assert_eq!(parse_page_viewport(" 640 X 360 "), Some((640, 360)));
        assert_eq!(parse_page_viewport("1024*576"), None);
        assert_eq!(parse_page_viewport("bad"), None);
        assert_eq!(parse_page_viewport("0x500"), None);
        assert_eq!(parse_page_viewport("99999x500"), None);
    }

    #[test]
    fn qr_state_json_and_data_url_decode() {
        let raw = r#""{\"src\":\"data:image/png;base64,iVBORw0KGgo=\",\"scanned\":true,\"expired\":false,\"verify\":false,\"signedIn\":false,\"captchaHidden\":false}""#;
        let st = parse_qr_raw(raw).unwrap();
        assert!(st.scanned);
        assert!(st.src.starts_with("data:image/png;base64,"));
        let bytes = data_url_image_bytes(&st.src).unwrap();
        assert_eq!(&bytes[..4], b"\x89PNG");
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
        assert!(base64_decode("a!").is_err());
        assert!(parse_qr_raw("\"{\\\"error\\\":\\\"boom\\\"}\"").is_err());
    }

    #[test]
    fn guard_material_raw_parsing_handles_wry_string_wrapping() {
        let obj = r#"{"ticket":"tk","ts_sign":"ts","private_key":"PEMK","server_cert":"PEMC"}"#;
        let quoted = serde_json::to_string(obj).unwrap();
        let m = parse_guard_raw(&quoted).unwrap().unwrap();
        assert_eq!(m.ticket, "tk");
        assert_eq!(m.private_key, "PEMK");
        let m2 = parse_guard_raw(obj).unwrap().unwrap();
        assert_eq!(m2.server_cert, "PEMC");
        assert!(parse_guard_raw("null").unwrap().is_none());
        assert!(parse_guard_raw("\"null\"").unwrap().is_none());
        assert!(parse_guard_raw(r#""{\"error\":\"boom\"}""#).is_err());
        // 字段不全视为尚未写入
        assert!(parse_guard_raw(r#"{"ticket":"tk","ts_sign":"","private_key":"","server_cert":""}"#)
            .unwrap()
            .is_none());
    }
}

#[cfg(test)]
mod qr_image_valid_tests {
    use super::*;

    #[test]
    fn qr_pixel_check_rejects_placeholders_and_accepts_high_contrast_square() {
        let (w, h) = (220u32, 220u32);
        let mut gray = vec![0u8; (w * h * 4) as usize];
        for p in gray.chunks_exact_mut(4) {
            p[0] = 160; p[1] = 160; p[2] = 160; p[3] = 255;
        }
        assert!(!qr_image_looks_valid(w, h, &gray), "纯灰占位图不得当二维码");

        let mut qr = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let o = ((y * w + x) * 4) as usize;
                let v: u8 = if ((x / 6) + (y / 6)) % 2 == 0 { 10 } else { 245 };
                qr[o] = v; qr[o + 1] = v; qr[o + 2] = v; qr[o + 3] = 255;
            }
        }
        assert!(qr_image_looks_valid(w, h, &qr), "黑白高对比方图应通过");
        assert!(!qr_image_looks_valid(400, 120, &qr[..(400 * 120 * 4) as usize]), "非方形横幅应拒绝");
        assert!(!qr_image_looks_valid(60, 60, &qr[..(60 * 60 * 4) as usize]), "过小尺寸应拒绝");
    }
}
