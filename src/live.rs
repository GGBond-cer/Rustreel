//! D19 直播接口层（纯 Rust，不引 Python / WebView2 / mpegts.js）：
//! 1) FLV 分档解析：`stream_url.live_core_sdk_data.pull_data.stream_data` 优先，老
//!    `flv_pull_url{FULL_HD1,HD1,SD1,SD2}` 兜底，支持 H.264/H.265，排序 origin→md；
//! 2) 关注列表解析：`/aweme/v1/web/user/following/list/` → `FollowUser` / `FollowingPage`，
//!    在播用户的 `room_data`（JSON 字符串）可直接解析出可播放 item，免 reflow；
//! 3) 抖音直播弹幕 WebSocket 客户端：协议移植自本地 dy-live 项目 `douyin_live/danmaku.py`
//!    （地址/QUERY 参数/X-Bogus `x_bogus`+`signature`/心跳 10s/静默 45s/单帧 4MB/缓冲 8MB/
//!    needAck 回执/gzip PushFrame → Response → Message 解析逻辑一致）。

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ───────────────────────────── 弹幕协议常量（照搬 danmaku.py） ─────────────────────────────

pub const DANMAKU_HOST: &str = "webcast100-ws-web-lq.douyin.com";
pub const DANMAKU_PATH: &str = "/webcast/im/push/v2/";
/// 与 dy-live `client.py WEB_UA` 一致（Win10 Chrome/131）。QUERY 里的 browser_version 取
/// `UA.strip_prefix("Mozilla/")`，所以 UA 必须用同一常量，签名与握手才自洽。
pub const DANMAKU_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const ALPHABET: &[u8; 64] = b"Dkdpgh4ZKsQB80/Mfvw36XI1R25+WUAlEi7NLboqYTOPuzmFjJnryx9HVGcaStCe";
/// dy-live：`HEARTBEAT = 10`（秒），连上后首包立即发一次，之后每 10s `put(7, b"hb")`。
pub const HEARTBEAT_S: u64 = 10;
/// 静默判死阈值（秒）：`wait` 循环里超过该时长没收到任何帧即 Err，由上层重连。
pub const SILENCE_S: u64 = 45;
/// 单帧上限 4MB，重组/接收缓冲上限 8MB（`danmaku.py MAX_FRAME / MAX_BUFFER`）。
pub const MAX_FRAME: usize = 4 * 1024 * 1024;
pub const MAX_BUFFER: usize = 8 * 1024 * 1024;
/// 单条弹幕文本最大字符数（`MAX_TEXT = 200`）。
pub const MAX_TEXT: usize = 200;

// ───────────────────────────── FLV 分档解析（移植 api.py parse_stream） ─────────────────────────────

/// 档位排序：原画 → 蓝光 → 超清 → 高清 → 标清 → 流畅。
pub const TIER_ORDER: [&str; 6] = ["origin", "uhd", "hd", "sd", "ld", "md"];
const TIER_NAMES: [(&str, &str); 6] = [
    ("origin", "原画"),
    ("uhd", "蓝光"),
    ("hd", "超清"),
    ("sd", "高清"),
    ("ld", "标清"),
    ("md", "流畅"),
];

#[derive(Clone, Debug, PartialEq)]
pub struct LiveQuality {
    /// 档位 id：origin/uhd/hd/sd/ld/md；老结构里未知 key 或纯 HLS 兜底为原 key / "hls"。
    pub id: String,
    /// 展示名：menu 的 name（如「原画」）或 TIER_NAMES + 分辨率/帧率/码率后缀。
    pub name: String,
    pub url: String,
    pub bitrate: u64,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

fn val_u64(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| if f.is_finite() && f > 0.0 { f as u64 } else { 0 }))
            .unwrap_or(0),
        Some(Value::String(s)) => s
            .trim()
            .parse::<u64>()
            .ok()
            .or_else(|| s.trim().parse::<f64>().ok().map(|f| if f.is_finite() && f > 0.0 { f as u64 } else { 0 }))
            .unwrap_or(0),
        _ => 0,
    }
}

fn val_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// 只接受可播放的 https 地址：`http://` 一律升 https，含空白/引号/过短的一律丢弃。
fn secure_url(raw: &str) -> String {
    let s = raw.trim();
    let s = if let Some(rest) = s.strip_prefix("http://") {
        format!("https://{}", rest)
    } else {
        s.to_string()
    };
    if !s.starts_with("https://") || s.len() < 12 || s.chars().any(|c| c.is_whitespace() || c == '"' || c == '\'' || c == '<' || c == '>') {
        return String::new();
    }
    s
}

fn tier_name(key: &str) -> Option<&'static str> {
    TIER_NAMES.iter().find(|(k, _)| *k == key).map(|(_, n)| *n)
}

fn flv_key(key: &str) -> (String, String) {
    match key {
        "FULL_HD1" => ("uhd".into(), "蓝光".into()),
        "HD1" => ("hd".into(), "超清".into()),
        "SD1" => ("ld".into(), "标清".into()),
        "SD2" => ("md".into(), "流畅".into()),
        other => (other.to_ascii_lowercase(), "直播流".into()),
    }
}

fn codec_canon(raw: &str) -> Option<&'static str> {
    let c = raw.trim().to_ascii_lowercase();
    match c.as_str() {
        "" | "h264" | "264" | "avc" | "avc1" => Some("h264"),
        "h265" | "265" | "hevc" | "hvc1" | "bytevc1" | "bytevc" => Some("h265"),
        _ => None,
    }
}

fn resolve_codec(raw: &str, hint: &str) -> Option<&'static str> {
    if !raw.trim().is_empty() {
        return codec_canon(raw);
    }
    if !hint.trim().is_empty() {
        return codec_canon(hint);
    }
    Some("h264")
}

fn parse_res(s: &str) -> (u32, u32) {
    s.trim()
        .split_once(['x', 'X'])
        .map(|(a, b)| (a.trim().parse().unwrap_or(0), b.trim().parse().unwrap_or(0)))
        .unwrap_or((0, 0))
}

struct QualityMeta {
    key: String,
    name: String,
    codec: String,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u64,
}

/// 从房间对象（`/webcast/feed/` 房间、follow 关注的 `room_data`、reflow 的 `data.room`）
/// 解析 FLV 分档列表。逻辑对齐 dy-live `api.py parse_stream()`：
/// 新结构优先、`stream_data` 为 JSON 字符串或对象均可、`sdk_params` 也是 JSON 字符串；
/// 支持 H.264/H.265（`VCodec` 缺失时读 `options.qualities[].v_codec`，bytevc1 视为 H.265）；新结构无可用档时退回老 `flv_pull_url`；
/// 仍没有则兜底 `hls_pull_url`（老 `parse_live_rooms` 的 hls 优先行为不再使用）。
pub fn parse_live_qualities(room: &Value) -> Vec<LiveQuality> {
    let stream = room.get("stream_url").cloned().unwrap_or(Value::Null);
    parse_stream_qualities(&stream)
}

fn parse_stream_qualities(stream: &Value) -> Vec<LiveQuality> {
    let mut out: Vec<LiveQuality> = Vec::new();
    let mut seen: Vec<String> = Vec::new();

    // ── 新结构：live_core_sdk_data.pull_data.stream_data ──
    if let Some(pull) = stream.pointer("/live_core_sdk_data/pull_data") {
        let parsed: Option<Value> = match pull.get("stream_data") {
            Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
            Some(v @ Value::Object(_)) => Some(v.clone()),
            _ => None,
        };
        let mut menu: Vec<QualityMeta> = Vec::new();
        if let Some(qs) = pull.pointer("/options/qualities").and_then(|v| v.as_array()) {
            for q in qs {
                let key = q.get("sdk_key").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
                let name = q.get("name").and_then(|x| x.as_str()).unwrap_or("").trim().chars().take(30).collect::<String>();
                if key.is_empty() || name.is_empty() {
                    continue;
                }
                let (w, h) = parse_res(q.get("resolution").and_then(|x| x.as_str()).unwrap_or(""));
                menu.push(QualityMeta {
                    key,
                    name,
                    codec: q.get("v_codec").and_then(|x| x.as_str()).unwrap_or("").trim().to_ascii_lowercase(),
                    width: w,
                    height: h,
                    fps: val_u64(q.get("fps")) as u32,
                    bitrate: val_u64(q.get("v_bit_rate")),
                });
            }
        }
        let meta_of = |key: &str| menu.iter().find(|m| m.key == key);
        let mut add = |key: &str, raw_codec: &str, raw_url: &str, bitrate: u64, w: u32, h: u32, fps: u32, require_meta: bool, out: &mut Vec<LiveQuality>| {
            let meta = meta_of(key);
            let hint = meta.map(|m| m.codec.as_str()).unwrap_or("");
            let Some(codec) = resolve_codec(raw_codec, hint) else { return };
            let url = secure_url(raw_url);
            if url.is_empty() {
                return;
            }
            let bitrate = if bitrate > 0 { bitrate } else { meta.map(|m| m.bitrate).unwrap_or(0) };
            let (w, h) = if w > 0 && h > 0 { (w, h) } else { meta.map(|m| (m.width, m.height)).unwrap_or((0, 0)) };
            let fps = if fps > 0 { fps } else { meta.map(|m| m.fps).unwrap_or(0) };
            if (require_meta && bitrate == 0 && h == 0) || seen.iter().any(|u| u == &url) || out.iter().any(|q| q.id == key && q.codec == codec) {
                return;
            }
            seen.push(url.clone());
            let mut name = meta
                .map(|m| m.name.clone())
                .or_else(|| tier_name(key).map(|s| s.to_string()))
                .unwrap_or_else(|| key.to_string());
            if h > 0 {
                name.push_str(&format!(" {}P{}", w.min(h), if fps >= 50 { "60" } else { "" }));
            } else if bitrate > 0 {
                name.push_str(&format!(" {}M", ((bitrate as f64) / 1_000_000.0).round() as u64));
            }
            out.push(LiveQuality {
                id: key.to_string(),
                name,
                url,
                bitrate,
                codec: codec.to_string(),
                width: w,
                height: h,
                fps,
            });
        };
        if let Some(map) = parsed.as_ref().and_then(|v| v.get("data")).and_then(|v| v.as_object()) {
            for (key, entry) in map {
                let main = entry.get("main").cloned().unwrap_or(Value::Null);
                let params: Value = main
                    .get("sdk_params")
                    .and_then(|x| x.as_str())
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .unwrap_or(Value::Null);
                let raw_codec = params.get("VCodec").and_then(|x| x.as_str()).unwrap_or("");
                let (w, h) = parse_res(params.get("resolution").and_then(|x| x.as_str()).unwrap_or(""));
                add(
                    key,
                    raw_codec,
                    main.get("flv").and_then(|x| x.as_str()).unwrap_or(""),
                    val_u64(params.get("vbitrate")),
                    w,
                    h,
                    val_u64(params.get("fps")) as u32,
                    true,
                    &mut out,
                );
            }
        }
        for arr_key in ["Flv", "Hls"] {
            let Some(arr) = pull.get(arr_key).and_then(|v| v.as_array()) else { continue };
            for it in arr {
                let key = it
                    .get("quality_name")
                    .and_then(|x| x.as_str())
                    .or_else(|| it.get("sdk_key").and_then(|x| x.as_str()))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if key.is_empty() {
                    continue;
                }
                let params: Value = it
                    .get("params")
                    .and_then(|x| x.as_str())
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .unwrap_or(Value::Null);
                let raw_codec = params.get("VCodec").and_then(|x| x.as_str()).unwrap_or("");
                add(&key, raw_codec, it.get("url").and_then(|x| x.as_str()).unwrap_or(""), 0, 0, 0, 0, false, &mut out);
            }
        }
    }

    // ── 老结构：stream_url.flv_pull_url{FULL_HD1,HD1,SD1,SD2} + flv_pull_url_params ──
    if out.is_empty() {
        let params_map = stream.get("flv_pull_url_params").cloned().unwrap_or(Value::Null);
        if let Some(map) = stream.get("flv_pull_url").and_then(|v| v.as_object()) {
            for (key, raw) in map {
                let url = secure_url(raw.as_str().unwrap_or(""));
                if url.is_empty() || seen.iter().any(|u| u == &url) {
                    continue;
                }
                let params: Value = params_map
                    .get(key)
                    .and_then(|x| x.as_str())
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .unwrap_or(Value::Null);
                let raw_codec = params.get("VCodec").and_then(|x| x.as_str()).unwrap_or("");
                let Some(codec) = resolve_codec(raw_codec, "") else { continue };
                seen.push(url.clone());
                let (tier, label) = flv_key(key);
                out.push(LiveQuality {
                    id: tier,
                    name: label,
                    url,
                    bitrate: val_u64(params.get("vbitrate")),
                    codec: codec.to_string(),
                    width: 0,
                    height: 0,
                    fps: 0,
                });
            }
        }
    }

    // ── 最后兜底：HLS ──
    if out.is_empty() {
        let hls = secure_url(stream.get("hls_pull_url").and_then(|x| x.as_str()).unwrap_or(""));
        if !hls.is_empty() {
            out.push(LiveQuality {
                id: "hls".into(),
                name: "直播流(HLS)".into(),
                url: hls,
                bitrate: 0,
                codec: "h264".into(),
                width: 0,
                height: 0,
                fps: 0,
            });
        }
    }

    sort_live_qualities(&mut out);
    out
}

fn sort_live_qualities(out: &mut [LiveQuality]) {
    out.sort_by_key(|q| {
        (
            TIER_ORDER.iter().position(|t| *t == q.id).unwrap_or(TIER_ORDER.len()),
            if q.codec == "h265" { 0u8 } else { 1u8 },
            std::cmp::Reverse(q.bitrate),
        )
    });
}

pub fn parse_live_qualities_with_alt(room: &Value, alt_stream: Option<&Value>) -> Vec<LiveQuality> {
    let mut qs = parse_live_qualities(room);
    if let Some(alt) = alt_stream {
        for q in parse_stream_qualities(alt) {
            if q.codec != "h265" {
                continue;
            }
            if qs.iter().any(|x| x.url == q.url || (x.id == q.id && x.codec == q.codec)) {
                continue;
            }
            qs.push(q);
        }
        sort_live_qualities(&mut qs);
    }
    qs
}

pub fn hevc_main_hw_supported() -> bool {
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(probe_hevc_main_hw)
}

fn probe_hevc_main_hw() -> bool {
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11VideoDevice, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, D3D11_SDK_VERSION,
    };
    unsafe {
        let mut dev_opt: Option<ID3D11Device> = None;
        if D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE(std::ptr::null_mut()),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut dev_opt),
            None,
            None,
        )
        .is_err()
        {
            return false;
        }
        let Some(dev) = dev_opt else { return false };
        let vd: Result<ID3D11VideoDevice, _> = windows::core::Interface::cast(&dev);
        let Ok(vd) = vd else { return false };
        let n = vd.GetVideoDecoderProfileCount();
        (0..n).any(|i| matches!(vd.GetVideoDecoderProfile(i), Ok(g) if g == D3D11_DECODER_PROFILE_HEVC_VLD_MAIN))
    }
}

pub fn filter_qualities_for_hw(qs: Vec<LiveQuality>, allow_hevc: bool) -> Vec<LiveQuality> {
    if allow_hevc {
        qs
    } else {
        qs.into_iter().filter(|q| q.codec != "h265").collect()
    }
}

pub fn parse_live_qualities_for_hw(room: &Value, allow_hevc: bool) -> Vec<LiveQuality> {
    filter_qualities_for_hw(parse_live_qualities(room), allow_hevc)
}

pub fn parse_live_qualities_for_hw_with_alt(room: &Value, alt_stream: Option<&Value>, allow_hevc: bool) -> Vec<LiveQuality> {
    filter_qualities_for_hw(parse_live_qualities_with_alt(room, alt_stream), allow_hevc)
}

pub fn live_primary_tiers(qs: &[LiveQuality]) -> Vec<&LiveQuality> {
    let mut out: Vec<&LiveQuality> = Vec::new();
    for q in qs {
        if !out.iter().any(|x| x.id == q.id) {
            out.push(q);
        }
    }
    out
}

pub fn live_alt_url(qs: &[LiveQuality], q: &LiveQuality) -> String {
    if q.codec != "h265" {
        return String::new();
    }
    qs.iter()
        .find(|x| x.id == q.id && x.codec == "h264")
        .map(|x| x.url.clone())
        .unwrap_or_default()
}

pub struct LivePlan {
    pub chosen: LiveQuality,
    pub tiers: Vec<LiveQuality>,
    pub backups: Vec<String>,
    pub qualities: Vec<LiveQuality>,
}

pub fn live_plan(room: &Value, allow_hevc: bool) -> Option<LivePlan> {
    live_plan_with_alt(room, None, allow_hevc)
}

pub fn live_plan_with_alt(room: &Value, alt_stream: Option<&Value>, allow_hevc: bool) -> Option<LivePlan> {
    let qualities = parse_live_qualities_for_hw_with_alt(room, alt_stream, allow_hevc);
    let chosen = pick_live_quality(&qualities, "")?.clone();
    let tiers: Vec<LiveQuality> = live_primary_tiers(&qualities).into_iter().cloned().collect();
    let mut backups: Vec<String> = Vec::new();
    for q in &qualities {
        if q.id == chosen.id && q.codec != chosen.codec {
            push_backup(&q.url, &chosen.url, &mut backups);
        }
    }
    for q in &qualities {
        push_backup(&q.url, &chosen.url, &mut backups);
    }
    for t in &tiers {
        let alt = live_alt_url(&qualities, t);
        push_backup(&alt, &chosen.url, &mut backups);
    }
    Some(LivePlan { chosen, tiers, backups, qualities })
}

/// 选档：指定 wanted（档位 id 或展示名）优先；未指定时默认最高画质——按 TIER_ORDER
/// （原画 → 蓝光 → 超清 → 高清 → 标清 → 流畅）取最靠前档位，同档/未知档取码率更高者。
/// 注意：这里不再沿用 dy-live 的 8.5M 码率上限（那是 mpegts.js 的限制）；Rustreel 原生
/// 播放管线直接拉最高档「原画」，保证进入直播间默认就是最高画质。
pub fn pick_live_quality<'a>(qs: &'a [LiveQuality], wanted: &str) -> Option<&'a LiveQuality> {
    let rank = |q: &LiveQuality| TIER_ORDER.iter().position(|t| *t == q.id).unwrap_or(TIER_ORDER.len());
    let codec_rank = |q: &LiveQuality| if q.codec == "h265" { 0u8 } else { 1u8 };
    if !wanted.is_empty() {
        let mut picked: Option<&LiveQuality> = None;
        for q in qs.iter().filter(|q| q.id == wanted || q.name == wanted) {
            picked = match picked {
                None => Some(q),
                Some(b) => {
                    if codec_rank(q) < codec_rank(b) {
                        Some(q)
                    } else {
                        Some(b)
                    }
                }
            };
        }
        if picked.is_some() {
            return picked;
        }
    }
    let mut best: Option<&LiveQuality> = None;
    for q in qs {
        best = match best {
            None => Some(q),
            Some(b) => {
                let (rb, rq) = (rank(b), rank(q));
                if rq < rb
                    || (rq == rb
                        && (codec_rank(q) < codec_rank(b) || (codec_rank(q) == codec_rank(b) && q.bitrate > b.bitrate)))
                {
                    Some(q)
                } else {
                    Some(b)
                }
            }
        };
    }
    best
}

fn push_backup(u: &str, primary: &str, backups: &mut Vec<String>) {
    if !u.is_empty() && u != primary && !backups.iter().any(|x| x == u) && backups.len() < 8 {
        backups.push(u.to_string());
    }
}

/// 用「房间基本信息 + 房间对象（含 stream_url）」拼出 shell 约定的扁平视频 item。
/// 关注列表的 `room_data` 里 owner 没有昵称，所以昵称/头像/sec_uid/uid 由调用方传入。
pub fn live_item_from_room(room: &Value, nickname: &str, avatar: &str, uid: &str, sec_uid: &str, room_id: &str) -> Option<Value> {
    live_item_from_room_hw(room, nickname, avatar, uid, sec_uid, room_id, hevc_main_hw_supported())
}

pub fn room_follow_status(room: &Value) -> Option<i64> {
    let v = room
        .pointer("/owner/follow_info/follow_status")
        .or_else(|| room.pointer("/owner/follow_status"))
        .or_else(|| room.get("follow_status"))?;
    match v {
        Value::Number(n) => n.as_i64(),
        Value::Bool(b) => Some(*b as i64),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub fn live_item_from_room_hw(room: &Value, nickname: &str, avatar: &str, uid: &str, sec_uid: &str, room_id: &str, allow_hevc: bool) -> Option<Value> {
    if room_id.is_empty() {
        return None;
    }
    let plan = live_plan(room, allow_hevc)?;
    let LivePlan { chosen, tiers, backups, qualities } = plan;
    let mut backups = backups;
    let owner_nick = room.pointer("/owner/nickname").and_then(|x| x.as_str()).unwrap_or("").trim();
    let author = if !nickname.is_empty() {
        nickname.trim().to_string()
    } else if !owner_nick.is_empty() {
        owner_nick.to_string()
    } else {
        "抖音主播".to_string()
    };
    let owner_avatar = room.pointer("/owner/avatar_thumb/url_list/0").and_then(|x| x.as_str()).unwrap_or("");
    let avatar = if avatar.is_empty() { owner_avatar.to_string() } else { avatar.to_string() };
    let uid = if uid.is_empty() {
        val_str(room.pointer("/owner/id_str")).chars().take(32).collect::<String>()
    } else {
        uid.to_string()
    };
    let sec_uid = if sec_uid.is_empty() {
        room.pointer("/owner/sec_uid").and_then(|x| x.as_str()).unwrap_or("").to_string()
    } else {
        sec_uid.to_string()
    };
    let title = room.get("title").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    // 老数据结构里的 HLS 备流（若存在）也保留为兜底，但不再作为主播放源。
    for key in ["SD1", "SD2", "HD1", "FULL_HD1"] {
        if let Some(hls) = room.pointer(&format!("/stream_url/hls_pull_url_map/{}", key)).and_then(|x| x.as_str()) {
            let u = secure_url(hls);
            push_backup(&u, &chosen.url, &mut backups);
        }
    }
    if let Some(hls) = room.pointer("/stream_url/hls_pull_url").and_then(|x| x.as_str()) {
        let u = secure_url(hls);
        push_backup(&u, &chosen.url, &mut backups);
    }
    let desc = if title.is_empty() { format!("{} 正在直播", author) } else { format!("直播中 · {}", title) };
    let online = val_u64(room.get("user_count"));
    Some(json!({
        "aweme_id": format!("live_{}", room_id),
        "desc": desc,
        "author": author.clone(),
        "author_avatar": avatar,
        "author_sec_uid": sec_uid,
        "author_uid": uid,
        "aweme_type": 0,
        "create_time": 0,
        "declaration": "",
        "duration_ms": 0,
        "uri": "",
        "play_url": chosen.url.clone(),
        "persistent_play_url": "",
        "play_backup_urls": backups,
        "gears": [],
        "digg_count": 0,
        "comment_count": 0,
        "collect_count": 0,
        "share_count": 0,
        "music_title": "抖音直播",
        "music_author": author,
        "live_room": true,
        // —— D19 附加字段（VideoItem::from_value 忽略未知键，直播间 UI/调试用） ——
        "live_room_id": room_id,
        "live_quality": chosen.id.clone(),
        "live_quality_id": chosen.id.clone(),
        "live_quality_name": chosen.name.clone(),
        "live_online": online,
        "follow_status": room_follow_status(room),
        // v1.0.72（U07d）：补 url 供播放页实时切换清晰度。
        "live_tiers": tiers.iter().map(|q| json!({
            "id": q.id, "name": q.name, "bitrate": q.bitrate,
            "width": q.width, "height": q.height, "fps": q.fps, "url": q.url,
            "codec": q.codec, "alt": live_alt_url(&qualities, q),
        })).collect::<Vec<_>>(),
    }))
}

// ───────────────────────────── 关注列表（我的关注） ─────────────────────────────

#[derive(Clone, Debug, Default)]
pub struct FollowUser {
    pub uid: String,
    /// v1.0.72 U07g：未开播用户进主播主页需要 sec_uid（接口 followings[] 里本来就有）。
    pub sec_uid: String,
    pub nickname: String,
    pub avatar: String,
    /// "blue" 蓝V（企业认证/is_verified）| "yellow" 黄V（个人认证 custom_verify）| "none"
    pub verify_kind: String,
    /// `live_status == 1` 且 `room_id_str` 非空非 "0"
    pub live: bool,
    pub room_id: String,
    /// 在播用户由 `room_data` 直接拼出的可播放 item（无需 reflow）；不可播为 None
    pub room_item: Option<Value>,
    pub live_title: String,
    /// `following_list_secondary_information_struct.secondary_information_text`（如「63个作品未看」「直播中」）
    pub secondary: String,
    pub has_unread: bool,
}

#[derive(Clone, Debug, Default)]
pub struct FollowingPage {
    pub total: u64,
    pub mix_count: u64,
    pub has_more: bool,
    pub max_time: u64,
    pub min_time: u64,
    pub offset: u64,
    pub users: Vec<FollowUser>,
}

fn avatar_of(u: &Value) -> String {
    for ptr in ["/avatar_thumb/url_list/0", "/avatar_medium/url_list/0", "/avatar_168x168/url_list/0", "/avatar_larger/url_list/0"] {
        let s = u.pointer(ptr).and_then(|x| x.as_str()).unwrap_or("");
        if !s.is_empty() {
            return s.to_string();
        }
    }
    String::new()
}

fn parse_follow_user(u: &Value) -> Option<FollowUser> {
    let nickname = u.get("nickname").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if nickname.is_empty() {
        return None;
    }
    let uid = val_str(u.get("uid"));
    let sec_uid = u.get("sec_uid").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let avatar = avatar_of(u);
    let is_verified = u.get("is_verified").and_then(|x| x.as_bool()).unwrap_or(false);
    let custom = u.get("custom_verify").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let enterprise = u.get("enterprise_verify_reason").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let verify_kind = if !custom.is_empty() && enterprise.is_empty() {
        "yellow".to_string()
    } else if is_verified || !enterprise.is_empty() {
        "blue".to_string()
    } else {
        "none".to_string()
    };
    let secondary = u
        .pointer("/following_list_secondary_information_struct/secondary_information_text")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let room_id = val_str(u.get("room_id_str"));
    let live = val_u64(u.get("live_status")) == 1 && !room_id.is_empty() && room_id != "0";
    let mut room_item = None;
    let mut live_title = String::new();
    if live {
        if let Some(rd) = u.get("room_data").and_then(|x| x.as_str()).and_then(|s| serde_json::from_str::<Value>(s).ok()) {
            live_title = rd.get("title").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            room_item = live_item_from_room(&rd, &nickname, &avatar, &uid, &sec_uid, &room_id);
            if let Some(it) = room_item.as_mut() {
                it["follow_status"] = json!(1);
            }
        }
    }
    Some(FollowUser {
        uid,
        sec_uid,
        nickname,
        avatar,
        verify_kind,
        live,
        room_id,
        room_item,
        live_title,
        has_unread: secondary.contains("未看"),
        secondary,
    })
}

/// 解析 `/aweme/v1/web/user/following/list/` 响应（`followings[]` + 分页字段）。
pub fn parse_following_page(v: &Value) -> FollowingPage {
    parse_user_list_page(v, "followings")
}

/// v1.0.87 U12：通用用户列表页解析。`key` = `"followings"`（关注）或 `"followers"`（粉丝），
/// 两者分页字段同名（has_more / max_time / min_time / offset / total）。
pub fn parse_user_list_page(v: &Value, key: &str) -> FollowingPage {
    let has_more = v
        .get("has_more")
        .map(|x| x.as_bool().unwrap_or_else(|| x.as_i64().unwrap_or(0) != 0))
        .unwrap_or(false);
    let mut page = FollowingPage {
        total: val_u64(v.get("total")),
        mix_count: val_u64(v.get("mix_count")),
        has_more,
        max_time: val_u64(v.get("max_time")),
        min_time: val_u64(v.get("min_time")),
        offset: val_u64(v.get("offset")),
        users: Vec::new(),
    };
    if let Some(arr) = v.get(key).and_then(|x| x.as_array()) {
        for u in arr {
            if let Some(fu) = parse_follow_user(u) {
                if !fu.uid.is_empty() && page.users.iter().any(|x: &FollowUser| x.uid == fu.uid) {
                    continue;
                }
                page.users.push(fu);
            }
        }
    }
    page
}

// ───────────────────────────── 弹幕签名（移植 danmaku.py） ─────────────────────────────

fn rand_bytes(n: usize) -> Vec<u8> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut b = vec![0u8; n];
    let _ = SystemRandom::new().fill(&mut b);
    b
}

fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    let b = s.as_bytes();
    if b.len() % 2 != 0 {
        return Err("hex 长度必须为偶数".into());
    }
    let mut out = Vec::with_capacity(b.len() / 2);
    for pair in b.chunks(2) {
        let hi = (pair[0] as char).to_digit(16).ok_or_else(|| "hex 非法字符".to_string())?;
        let lo = (pair[1] as char).to_digit(16).ok_or_else(|| "hex 非法字符".to_string())?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

/// RC4（danmaku.py `_rc4`：S 盒 256 初始化 + 标准 KSA/PRGA）。
fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut s: Vec<u8> = (0..=255u8).collect();
    let mut j: u8 = 0;
    for i in 0..256usize {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
        s.swap(i, j as usize);
    }
    let mut i: u8 = 0;
    let mut j: u8 = 0;
    let mut out = Vec::with_capacity(data.len());
    for &b in data {
        i = i.wrapping_add(1);
        j = j.wrapping_add(s[i as usize]);
        s.swap(i as usize, j as usize);
        let k = s[(s[i as usize].wrapping_add(s[j as usize])) as usize];
        out.push(b ^ k);
    }
    out
}

/// X-Bogus（双 sig 版，danmaku.py `x_bogus`）：md5(stub_hex) → 10 字节 payload →
/// 9 轮前缀异或 → RC4([r2]) → 前缀 [0x40|(r1&0x1F), r2] → 每 3 字节 4 字符自定义字母表。
/// r1 ∈ [0,255)、r2 ∈ [0,254]。
pub fn x_bogus(stub_hex: &str, r1: u8, r2: u8) -> String {
    let raw = hex_decode(stub_hex).unwrap_or_default();
    let digest = crate::websign::md5(&raw);
    let mut payload: Vec<u8> = vec![1, 0, 1, 0x0E, 0x45, 0x3F, digest[14], digest[15], r2, 0];
    for i in 0..9 {
        payload[9] ^= payload[i];
    }
    let mut data: Vec<u8> = vec![0x40 | (r1 & 0x1F), r2];
    data.extend_from_slice(&rc4(&[r2], &payload));
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        let cnt = chunk.len() + 1;
        for k in 0..cnt {
            let idx = ((n >> (18 - 6 * k)) & 0x3F) as usize;
            out.push(ALPHABET[idx] as char);
        }
    }
    out
}

/// 弹幕签名原始 stub：拼接固定 13 个键（按固定顺序填入 room_id 与 visitor_id），不做哈希计算。
pub fn danmaku_stub(room_id: &str, visitor_id: &str) -> String {
    format!(
        "live_id=1,aid=6383,version_code=180800,webcast_sdk_version=1.0.15,room_id={},sub_room_id=,sub_channel_id=,did_rule=3,user_unique_id={},device_platform=web,device_type=,ac=,identity=audience",
        room_id, visitor_id
    )
}

/// 弹幕签名 signature：对 danmaku_stub 结果求小写 md5 hex，再代入 x_bogus 计算最终签名。
pub fn danmaku_signature(room_id: &str, visitor_id: &str, r1: u8, r2: u8) -> String {
    let stub_hex = crate::websign::md5_hex(danmaku_stub(room_id, visitor_id).as_bytes());
    x_bogus(&stub_hex, r1, r2)
}

/// 随机 19 位访客 ID（首字 7，与 dy-live `address()` 的规则一致）。
fn rand_visitor_id() -> String {
    let b = rand_bytes(18);
    let mut s = String::with_capacity(19);
    s.push('7');
    for (i, x) in b.iter().enumerate() {
        let d = if i == 0 { 3 + (x % 8) } else { x % 10 };
        s.push(char::from(b'0' + d));
    }
    s
}

/// Python `urllib.parse.quote`（默认 safe='/'）等价编码：字母数字与 `-_.~/` 原样，
/// 其余 UTF-8 字节 `%XX` 大写。弹幕 QUERY 用它拼，保证和 dy-live 请求逐字节一致。
pub fn ws_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for &b in s.as_bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// 生成完整弹幕 wss URL（QUERY 顺序与 danmaku.py 一致，browser_version 取 UA 去掉 "Mozilla/"）。
pub fn danmaku_url(room_id: &str, visitor_id: &str, now_ms: u128, r1: u8, r2: u8) -> String {
    let ua_ver = DANMAKU_UA.strip_prefix("Mozilla/").unwrap_or(DANMAKU_UA);
    let params: Vec<(&str, String)> = vec![
        ("app_name", "douyin_web".into()),
        ("version_code", "180800".into()),
        ("webcast_sdk_version", "1.0.15".into()),
        ("update_version_code", "1.0.15".into()),
        ("compress", "gzip".into()),
        ("host", "https://live.douyin.com".into()),
        ("aid", "6383".into()),
        ("live_id", "1".into()),
        ("did_rule", "3".into()),
        ("debug", "false".into()),
        ("maxCacheMessageNumber", "20".into()),
        ("endpoint", "live_pc".into()),
        ("support_wrds", "1".into()),
        ("im_path", "/webcast/im/fetch/".into()),
        ("device_platform", "web".into()),
        ("cookie_enabled", "true".into()),
        ("screen_width", "1920".into()),
        ("screen_height", "1080".into()),
        ("browser_language", "zh-CN".into()),
        ("browser_platform", "Win32".into()),
        ("browser_name", "Mozilla".into()),
        ("browser_online", "true".into()),
        ("tz_name", "Asia/Shanghai".into()),
        ("identity", "audience".into()),
        ("need_persist_msg_count", "15".into()),
        ("heartbeatDuration", "0".into()),
        ("cursor", format!("h-1_t-{}_r-1_d-1_u-1", now_ms)),
        ("user_unique_id", visitor_id.to_string()),
        ("browser_version", ua_ver.to_string()),
        ("room_id", room_id.to_string()),
        ("signature", danmaku_signature(room_id, visitor_id, r1, r2)),
    ];
    let query = params
        .iter()
        .map(|(k, v)| format!("{}={}", k, ws_quote(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("wss://{}{}?{}", DANMAKU_HOST, DANMAKU_PATH, query)
}

// ───────────────────────────── WebSocket 帧编解码 ─────────────────────────────

pub(crate) fn ws_encode(payload: &[u8], opcode: u8) -> Vec<u8> {
    let mask = rand_bytes(4);
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | (opcode & 0x0F));
    let n = payload.len();
    if n < 126 {
        out.push(0x80 | n as u8);
    } else if n < 65536 {
        out.push(0x80 | 126);
        out.extend_from_slice(&(n as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(n as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        out.push(b ^ mask[i % 4]);
    }
    out
}

/// 从缓冲取一帧（对应 danmaku.py `take_frame`）：数据不足返回 Ok(None)；单帧 > 4MB 报错。
pub(crate) fn take_frame(buffer: &mut Vec<u8>) -> Result<Option<(bool, u8, Vec<u8>)>, String> {
    let (fin, opcode, data, consumed) = {
        let b = &buffer[..];
        if b.len() < 2 {
            return Ok(None);
        }
        let fin = b[0] & 0x80 != 0;
        let opcode = b[0] & 0x0F;
        let masked = b[1] & 0x80 != 0;
        let mut size = (b[1] & 0x7F) as usize;
        let mut off = 2usize;
        if size == 126 {
            if b.len() < off + 2 {
                return Ok(None);
            }
            size = u16::from_be_bytes([b[off], b[off + 1]]) as usize;
            off += 2;
        } else if size == 127 {
            if b.len() < off + 8 {
                return Ok(None);
            }
            let mut arr = [0u8; 8];
            arr.copy_from_slice(&b[off..off + 8]);
            let n = u64::from_be_bytes(arr);
            if n > MAX_FRAME as u64 {
                return Err(format!("弹幕帧过大: {} 字节", n));
            }
            size = n as usize;
            off += 8;
        }
        if size > MAX_FRAME {
            return Err(format!("弹幕帧过大: {} 字节", size));
        }
        let mut mask: Option<[u8; 4]> = None;
        if masked {
            if b.len() < off + 4 {
                return Ok(None);
            }
            mask = Some([b[off], b[off + 1], b[off + 2], b[off + 3]]);
            off += 4;
        }
        if b.len() < off + size {
            return Ok(None);
        }
        let mut data = b[off..off + size].to_vec();
        if let Some(m) = mask {
            for (i, x) in data.iter_mut().enumerate() {
                *x ^= m[i % 4];
            }
        }
        (fin, opcode, data, off + size)
    };
    buffer.drain(..consumed);
    Ok(Some((fin, opcode, data)))
}

// ───────────────────────────── 弹幕事件 protobuf 解析 ─────────────────────────────

#[derive(Clone, Debug, PartialEq, Default)]
pub struct AudienceRank {
    pub rank: u64,
    pub uid: String,
    pub nickname: String,
    /// 用户头像 URL（榜单接口/WS 用户结构里的 avatar_thumb，已规范化为可缓存地址）
    pub avatar: String,
    /// v1.0.85 U07f：财富等级（`user.pay_grade.level`，WS 等无该字段时为 0）
    pub level: u32,
    pub score: u64,
}

/// v1.0.85 U07f：`/webcast/ranklist/paygrade_seats/` 的分档榜单（档位标题 + 人数 + 席位用户）。
#[derive(Clone, Debug, PartialEq, Default)]
pub struct LiveRankGroup {
    pub desc: String,
    pub count: u64,
    pub online: bool,
    pub seats: Vec<AudienceRank>,
}

/// 解析 paygrade_seats（1000贡献用户 seats_type=2 / 高等级用户 seats_type=1）。
/// 响应结构：`data.stalls[].{stall_desc, stall_audience_num, online, seats[]}`。
/// 席位条目字段官方未固定文档，这里按 `seat.user` / `seat.audience` / seat 本体三级兜底取昵称与 UID。
#[allow(dead_code)]
pub fn parse_paygrade_seats(v: &Value, seats_type: u8) -> Vec<LiveRankGroup> {
    let mut out: Vec<LiveRankGroup> = Vec::new();
    let stalls = match v.pointer("/data/stalls").and_then(|x| x.as_array()) {
        Some(a) => a,
        None => return out,
    };
    for (si, stall) in stalls.iter().enumerate() {
        let raw_desc = stall.get("stall_desc").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        let desc = if !raw_desc.is_empty() {
            raw_desc
        } else if seats_type == 2 {
            format!("1000贡献用户 · 第{}档", si + 1)
        } else {
            format!("高等级用户 · 第{}档", si + 1)
        };
        let count = stall.get("stall_audience_num").and_then(|x| x.as_u64()).unwrap_or(0);
        let online = stall.get("online").and_then(|x| x.as_bool()).unwrap_or(false);
        let mut seats: Vec<AudienceRank> = Vec::new();
        if let Some(arr) = stall.get("seats").and_then(|x| x.as_array()) {
            for (i, seat) in arr.iter().enumerate() {
                let u = seat.get("user").or_else(|| seat.get("audience")).or_else(|| seat.get("seat_user")).unwrap_or(seat);
                let nickname = u
                    .get("nickname")
                    .and_then(|x| x.as_str())
                    .or_else(|| seat.get("nickname").and_then(|x| x.as_str()))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if nickname.is_empty() {
                    continue;
                }
                let uid = u
                    .get("id_str")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| u.get("id").map(|x| x.to_string().trim_matches('"').to_string()))
                    .unwrap_or_default();
                let level = u.pointer("/pay_grade/level").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                let avatar_raw = avatar_of(u);
                let avatar = if avatar_raw.is_empty() { String::new() } else { crate::imgcache::canonical_avatar_url(&avatar_raw) };
                let score = seat
                    .get("score")
                    .and_then(|x| x.as_u64())
                    .or_else(|| seat.get("exactly_score").and_then(|x| x.as_u64()))
                    .or_else(|| seat.get("score").and_then(|x| x.as_str()).and_then(|s| s.parse::<u64>().ok()))
                    .unwrap_or(0);
                let rank = seat
                    .get("rank")
                    .and_then(|x| x.as_u64())
                    .or_else(|| u.get("rank").and_then(|x| x.as_u64()))
                    .unwrap_or(i as u64 + 1);
                seats.push(AudienceRank { rank, uid, nickname, avatar, level, score });
            }
        }
        seats.sort_by_key(|r| r.rank);
        out.push(LiveRankGroup { desc, count, online, seats });
    }
    out
}

/// 榜单分档合计人数（各档 stall_audience_num 之和）。
#[allow(dead_code)]
pub fn rank_groups_total(groups: &[LiveRankGroup]) -> u64 {
    groups.iter().map(|g| g.count).sum()
}

/// 解析 `/webcast/ranklist/audience/`（rank_type=30 贡献榜）：`data.ranks[].user`。
pub fn parse_audience_rank_json(v: &Value) -> Vec<AudienceRank> {
    let mut out: Vec<AudienceRank> = Vec::new();
    if let Some(arr) = v.pointer("/data/ranks").and_then(|x| x.as_array()) {
        for (i, r) in arr.iter().enumerate() {
            let u = r.get("user").unwrap_or(&Value::Null);
            let nickname = u.get("nickname").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
            if nickname.is_empty() {
                continue;
            }
            let uid = u
                .get("id_str")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
                .or_else(|| u.get("id").map(|x| x.to_string().trim_matches('"').to_string()))
                .unwrap_or_default();
            let level = u.pointer("/pay_grade/level").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
            let avatar_raw = avatar_of(u);
            let avatar = if avatar_raw.is_empty() { String::new() } else { crate::imgcache::canonical_avatar_url(&avatar_raw) };
            let score = r.get("score").and_then(|x| x.as_u64()).unwrap_or(0);
            let rank = r.get("rank").and_then(|x| x.as_u64()).unwrap_or(i as u64 + 1);
            out.push(AudienceRank { rank, uid, nickname, avatar, level, score });
        }
    }
    out.sort_by_key(|r| r.rank);
    out
}

#[derive(Clone, Debug, PartialEq)]
pub enum LiveEvent {
    /// WebcastChatMessage：payload.f2=User（f1=id, f3=nickname），f3=content
    Chat { user: String, text: String },
    /// WebcastMemberMessage：payload.f2=User，f3=member_count（在线人数）
    Enter { user: String, count: u64 },
    /// WebcastRoomUserSeqMessage：f3=在线人数，f7=累计观看/点赞计数，f2×N=榜单（f2=User, f3=名次）
    Audience { total: u64, total_user: u64, ranks: Vec<AudienceRank> },
    /// 子线程控制事件：WS 握手成功 / 断线（主线程用于 UI 连接态提示）
    Connected,
    Disconnected,
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_image_url(raw: &[u8]) -> String {
    let Ok(fs) = crate::feed::pb_fields(raw) else {
        return String::new();
    };
    for f in fs {
        if f.n == 1 && !f.raw.is_empty() {
            let s = String::from_utf8_lossy(&f.raw);
            let t = s.trim();
            if t.starts_with("http://") || t.starts_with("https://") {
                return t.to_string();
            }
        }
    }
    String::new()
}

fn parse_user(raw: &[u8]) -> (String, String, String) {
    let mut uid = String::new();
    let mut nick = String::new();
    let mut avatar = String::new();
    if let Ok(fs) = crate::feed::pb_fields(raw) {
        for f in fs {
            if f.n == 1 && f.v != 0 {
                uid = f.v.to_string();
            } else if f.n == 3 && !f.raw.is_empty() {
                nick = String::from_utf8_lossy(&f.raw).to_string();
            } else if f.n == 9 && !f.raw.is_empty() {
                // Webcast User.avatarThumb = 9，Image.url_list = 1
                avatar = parse_image_url(&f.raw);
            }
        }
    }
    (uid, nick.trim().chars().take(40).collect(), avatar)
}

fn parse_chat(payload: &[u8]) -> Option<LiveEvent> {
    let fs = crate::feed::pb_fields(payload).ok()?;
    let mut user = String::new();
    let mut content = String::new();
    for f in &fs {
        if f.n == 2 && !f.raw.is_empty() {
            user = parse_user(&f.raw).1;
        } else if f.n == 3 && !f.raw.is_empty() {
            content = String::from_utf8_lossy(&f.raw).to_string();
        }
    }
    let text: String = collapse_ws(&content).chars().take(MAX_TEXT).collect();
    if text.is_empty() {
        return None;
    }
    Some(LiveEvent::Chat { user, text })
}

fn parse_member(payload: &[u8]) -> Option<LiveEvent> {
    let fs = crate::feed::pb_fields(payload).ok()?;
    let mut user = String::new();
    let mut count = 0u64;
    for f in &fs {
        if f.n == 2 && !f.raw.is_empty() {
            user = parse_user(&f.raw).1;
        } else if f.n == 3 {
            count = f.v;
        }
    }
    Some(LiveEvent::Enter { user, count })
}

fn parse_room_user_seq(payload: &[u8]) -> Option<LiveEvent> {
    let fs = crate::feed::pb_fields(payload).ok()?;
    let mut total = 0u64;
    let mut total_user = 0u64;
    let mut ranks: Vec<AudienceRank> = Vec::new();
    for f in &fs {
        if f.n == 3 {
            total = f.v;
        } else if f.n == 7 {
            total_user = f.v;
        } else if f.n == 2 && !f.raw.is_empty() {
            if let Ok(rf) = crate::feed::pb_fields(&f.raw) {
                let mut rank = 0u64;
                let mut score = 0u64;
                let mut uid = String::new();
                let mut nickname = String::new();
                let mut avatar = String::new();
                for r in rf {
                    if r.n == 2 && !r.raw.is_empty() {
                        let (u, n, av) = parse_user(&r.raw);
                        uid = u;
                        nickname = n;
                        avatar = if av.is_empty() { String::new() } else { crate::imgcache::canonical_avatar_url(&av) };
                    } else if r.n == 1 {
                        score = r.v;
                    } else if r.n == 3 {
                        rank = r.v;
                    }
                }
                if rank > 0 && !nickname.is_empty() {
                    ranks.push(AudienceRank { rank, uid, nickname, avatar, level: 0, score });
                }
            }
        }
    }
    ranks.sort_by_key(|r| r.rank);
    Some(LiveEvent::Audience { total, total_user, ranks })
}

// ───────────────────────────── 弹幕 WebSocket 客户端 ─────────────────────────────

pub(crate) struct WsClient {
    stream: rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
    buffer: Vec<u8>,
    pieces: Vec<u8>,
    frag_opcode: u8,
    close_err: Option<String>,
}

impl WsClient {
    pub(crate) fn connect(
        host: &str,
        port: u16,
        path_query: &str,
        extra_headers: &[(&str, String)],
        handshake_timeout: Duration,
        write_timeout: Duration,
    ) -> Result<Self, String> {
        use std::net::ToSocketAddrs;
        let addrs: Vec<_> = (host, port).to_socket_addrs().map_err(|e| format!("WebSocket域名解析失败: {}", e))?.collect();
        if addrs.is_empty() {
            return Err("WebSocket域名无可用地址".into());
        }
        let mut last_err: Option<String> = None;
        let mut tcp_opt: Option<TcpStream> = None;
        for a in addrs {
            match TcpStream::connect_timeout(&a, handshake_timeout) {
                Ok(t) => {
                    tcp_opt = Some(t);
                    break;
                }
                Err(e) => last_err = Some(e.to_string()),
            }
        }
        let tcp = tcp_opt.ok_or_else(|| format!("WebSocket TCP连接失败: {}", last_err.unwrap_or_default()))?;
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_read_timeout(Some(handshake_timeout));
        let _ = tcp.set_write_timeout(Some(write_timeout));

        let cfg = tls_config()?;
        let server_name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|e| format!("WebSocket域名无效: {}", e))?;
        let conn = rustls::ClientConnection::new(Arc::new(cfg), server_name).map_err(|e| format!("WebSocket TLS初始化失败: {}", e))?;
        let mut stream = rustls::StreamOwned::new(conn, tcp);

        use base64::Engine as _;
        let key = base64::engine::general_purpose::STANDARD.encode(rand_bytes(16));
        let host_header = if port == 443 { host.to_string() } else { format!("{}:{}", host, port) };
        let mut req = String::new();
        req.push_str(&format!("GET {} HTTP/1.1\r\n", path_query));
        req.push_str(&format!("Host: {}\r\n", host_header));
        req.push_str("Upgrade: websocket\r\n");
        req.push_str("Connection: Upgrade\r\n");
        req.push_str("Pragma: no-cache\r\n");
        req.push_str("Cache-Control: no-cache\r\n");
        req.push_str(&format!("Sec-WebSocket-Key: {}\r\n", key));
        req.push_str("Sec-WebSocket-Version: 13\r\n");
        for (k, v) in extra_headers {
            req.push_str(&format!("{}: {}\r\n", k, v));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).map_err(|e| format!("WebSocket握手发送失败: {}", e))?;
        stream.flush().ok();

        let mut raw: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 8192];
        let header_end;
        loop {
            let n = stream.read(&mut tmp).map_err(|e| format!("WebSocket握手读取失败: {}", e))?;
            if n == 0 {
                return Err("WebSocket握手被服务器关闭".into());
            }
            raw.extend_from_slice(&tmp[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
            if raw.len() > 64 * 1024 {
                return Err("WebSocket握手响应头过大".into());
            }
        }
        let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
        let status_line = head.lines().next().unwrap_or("");
        if !status_line.contains(" 101") {
            return Err(format!("WebSocket握手失败: {}", status_line.chars().take(120).collect::<String>()));
        }
        let buffer: Vec<u8> = raw[header_end..].to_vec();
        if buffer.len() > MAX_BUFFER {
            return Err("WebSocket缓冲超过上限".into());
        }
        let _ = stream.sock.set_read_timeout(Some(Duration::from_millis(300)));
        Ok(WsClient { stream, buffer, pieces: Vec::new(), frag_opcode: 0, close_err: None })
    }

    pub(crate) fn send(&mut self, payload: &[u8], opcode: u8) -> Result<(), String> {
        let frame = ws_encode(payload, opcode);
        self.stream.write_all(&frame).map_err(|e| format!("WebSocket发送失败: {}", e))?;
        self.stream.flush().ok();
        Ok(())
    }

    pub(crate) fn poll(&mut self, wait: Duration) -> Result<Vec<(u8, Vec<u8>)>, String> {
        if let Some(e) = self.close_err.take() {
            return Err(e);
        }
        let _ = self.stream.sock.set_read_timeout(Some(wait));
        let mut tmp = [0u8; 65536];
        match self.stream.read(&mut tmp) {
            Ok(0) => return Err("WebSocket服务器关闭了连接".into()),
            Ok(n) => {
                self.buffer.extend_from_slice(&tmp[..n]);
                if self.buffer.len() > MAX_BUFFER {
                    return Err("WebSocket缓冲超过上限(8MB)".into());
                }
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(e) => return Err(format!("WebSocket读取失败: {}", e)),
        }
        let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
        loop {
            let Some((fin, opcode, data)) = take_frame(&mut self.buffer)? else { break };
            match opcode {
                9 => {
                    self.send(&data, 10)?;
                }
                8 => {
                    self.close_err = Some("WebSocket服务器关闭了连接(close frame)".into());
                    break;
                }
                0 | 1 | 2 => {
                    if opcode != 0 {
                        self.frag_opcode = opcode;
                    }
                    self.pieces.extend_from_slice(&data);
                    if self.pieces.len() > MAX_FRAME {
                        return Err("WebSocket单帧超过上限(4MB)".into());
                    }
                    if fin {
                        let op = self.frag_opcode;
                        let payload = std::mem::take(&mut self.pieces);
                        self.frag_opcode = 0;
                        if op == 1 || op == 2 {
                            out.push((op, payload));
                        }
                    }
                }
                _ => {}
            }
        }
        if out.is_empty() {
            if let Some(e) = self.close_err.take() {
                return Err(e);
            }
        }
        Ok(out)
    }

    pub(crate) fn close(&mut self) {
        let _ = self.send(&[], 8);
        let _ = self.stream.sock.shutdown(std::net::Shutdown::Both);
    }
}

pub struct DanmakuClient {
    ws: WsClient,
    pub visitor_id: String,
    /// 收到的各 method 计数（诊断用；业务解析出的只有 Chat/Enter/Audience）
    pub methods: BTreeMap<String, u64>,
    pub heartbeats: u64,
    pub frames: u64,
    last_sent_hb: Instant,
    last_heard: Instant,
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

pub(crate) fn tls_config() -> Result<rustls::ClientConfig, String> {
    // rustls 0.23 需要进程级默认 CryptoProvider；ureq 可能已装过，重复 install 返回 Err 忽略。
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    Ok(rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth())
}

impl DanmakuClient {
    /// 连接 `wss://webcast100-ws-web-lq.douyin.com/webcast/im/push/v2/`：TLS → HTTP Upgrade →
    /// 校验 101 → 立即发首包心跳。`ttwid` 可空（游客也能连，只是更容易被风控）。
    pub fn connect(room_id: &str, ttwid: &str) -> Result<Self, String> {
        if room_id.is_empty() {
            return Err("弹幕连接缺少 room_id".into());
        }
        let visitor = rand_visitor_id();
        let rb = rand_bytes(2);
        let r1 = rb[0];
        let r2 = rb[1].min(254);
        let url = danmaku_url(room_id, &visitor, now_ms(), r1, r2);
        let path_query = format!("{}?{}", DANMAKU_PATH, url.split_once('?').map(|x| x.1).unwrap_or(""));
        let mut headers: Vec<(&str, String)> = vec![
            ("User-Agent", DANMAKU_UA.to_string()),
            ("Origin", "https://live.douyin.com".to_string()),
        ];
        if !ttwid.is_empty() {
            headers.push(("Cookie", format!("ttwid={}", ttwid)));
        }
        let ws = WsClient::connect(DANMAKU_HOST, 443u16, &path_query, &headers, Duration::from_secs(10), Duration::from_secs(10))
            .map_err(|e| e.replace("WebSocket", "弹幕"))?;
        let now = Instant::now();
        let mut c = DanmakuClient {
            ws,
            visitor_id: visitor,
            methods: BTreeMap::new(),
            heartbeats: 0,
            frames: 0,
            last_sent_hb: now,
            last_heard: now,
        };
        c.send_frame(&heartbeat_payload(), 2)?;
        c.heartbeats += 1;
        Ok(c)
    }

    fn send_frame(&mut self, payload: &[u8], opcode: u8) -> Result<(), String> {
        self.ws.send(payload, opcode)
    }


    /// 轮询：最多阻塞 `wait` 读一次 socket，然后处理缓冲里的全部完整帧并返回业务事件。
    /// - ping → pong，close → Err；
    /// - 二进制消息按 FIN 分片重组（上限 4MB），解出 PushFrame 后更新 `last_heard`；
    /// - 心跳：距上次发送 ≥ 10s 自动发 `put(7, "hb")`；
    /// - 静默：距上次收到二进制消息 > 45s 返回 Err（上层重连）。
    pub fn poll(&mut self, wait: Duration) -> Result<Vec<LiveEvent>, String> {
        let msgs = self.ws.poll(wait).map_err(|e| e.replace("WebSocket", "弹幕"))?;
        let mut events: Vec<LiveEvent> = Vec::new();
        for (op, payload) in msgs {
            if op == 2 {
                self.last_heard = Instant::now();
                self.frames += 1;
                events.extend(self.on_push(&payload)?);
            }
        }
        let now = Instant::now();
        if now.duration_since(self.last_sent_hb) >= Duration::from_secs(HEARTBEAT_S) {
            self.send_frame(&heartbeat_payload(), 2)?;
            self.heartbeats += 1;
            self.last_sent_hb = now;
        }
        if now.duration_since(self.last_heard) > Duration::from_secs(SILENCE_S) {
            return Err(format!("弹幕静默超过 {}s", SILENCE_S));
        }
        Ok(events)
    }

    fn on_push(&mut self, data: &[u8]) -> Result<Vec<LiveEvent>, String> {
        let pf = crate::feed::pb_fields(data).map_err(|e| format!("PushFrame 解析失败: {}", e))?;
        let mut log_id: u64 = 0;
        let mut payload: Vec<u8> = Vec::new();
        for f in &pf {
            if f.n == 2 && f.v != 0 {
                log_id = f.v;
            } else if f.n == 8 && !f.raw.is_empty() {
                payload = f.raw.clone();
            }
        }
        if payload.is_empty() {
            return Ok(Vec::new());
        }
        if payload.len() >= 2 && payload[0] == 0x1f && payload[1] == 0x8b {
            let mut out = Vec::new();
            let mut dec = flate2::read::GzDecoder::new(&payload[..]);
            dec.read_to_end(&mut out).map_err(|e| format!("弹幕 gzip 解压失败: {}", e))?;
            payload = out;
        }
        let resp = crate::feed::pb_fields(&payload).map_err(|e| format!("Response 解析失败: {}", e))?;
        let mut need_ack = false;
        let mut ext: Vec<u8> = Vec::new();
        let mut msgs: Vec<Vec<u8>> = Vec::new();
        for f in &resp {
            match f.n {
                1 if !f.raw.is_empty() => msgs.push(f.raw.clone()),
                5 if ext.is_empty() && !f.raw.is_empty() => ext = f.raw.clone(),
                9 if f.v != 0 => need_ack = true,
                _ => {}
            }
        }
        let mut events: Vec<LiveEvent> = Vec::new();
        for m in msgs {
            let Ok(mf) = crate::feed::pb_fields(&m) else { continue };
            let method = mf
                .iter()
                .find(|f| f.n == 1)
                .map(|f| String::from_utf8_lossy(&f.raw).to_string())
                .unwrap_or_default();
            if method.is_empty() {
                continue;
            }
            *self.methods.entry(method.clone()).or_insert(0) += 1;
            let Some(pl) = mf.iter().find(|f| f.n == 2).map(|f| f.raw.clone()) else { continue };
            match method.as_str() {
                "WebcastChatMessage" => {
                    if let Some(ev) = parse_chat(&pl) {
                        events.push(ev);
                    }
                }
                "WebcastMemberMessage" => {
                    if let Some(ev) = parse_member(&pl) {
                        events.push(ev);
                    }
                }
                "WebcastRoomUserSeqMessage" => {
                    if let Some(ev) = parse_room_user_seq(&pl) {
                        events.push(ev);
                    }
                }
                _ => {}
            }
        }
        if need_ack {
            // dy-live：`put(2, log_id) + put(7, b"ack") + put(8, ext)` 作为二进制帧回执。
            let mut ack = Vec::new();
            crate::feed::pb_uint(&mut ack, 2, log_id);
            crate::feed::pb_bytes(&mut ack, 7, b"ack");
            crate::feed::pb_bytes(&mut ack, 8, &ext);
            self.send_frame(&ack, 2)?;
        }
        Ok(events)
    }
}

fn heartbeat_payload() -> Vec<u8> {
    // put(7, b"hb")
    let mut hb = Vec::new();
    crate::feed::pb_bytes(&mut hb, 7, b"hb");
    hb
}

// ───────────────────────────── 单测（对拍 dy-live 测试向量） ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sig_matches_dylive_vectors() {
        assert_eq!(danmaku_signature("7721352226295302938", "71234567890123456789", 17, 99), "6I/bsUQ+Ps8oMYGU");
        assert_eq!(danmaku_signature("1234567890123456789", "70000000000000000001", 200, 31), "wkezHl0QTkQZC8zU");
        assert_eq!(x_bogus("0123456789abcdef0123456789abcdef", 5, 7), "vfAB7dqovE9dlTfX");
        let stub = danmaku_stub("7721352226295302938", "71234567890123456789");
        assert_eq!(stub, "live_id=1,aid=6383,version_code=180800,webcast_sdk_version=1.0.15,room_id=7721352226295302938,sub_room_id=,sub_channel_id=,did_rule=3,user_unique_id=71234567890123456789,device_platform=web,device_type=,ac=,identity=audience");
        assert_eq!(crate::websign::md5_hex(stub.as_bytes()), "6a7bd719c1466b32f4e9b510493c0221");
    }

    #[test]
    fn paygrade_seats_parse_type1_type2() {
        // v1.0.85 U07f：高等级用户（seats_type=1）分档解析 + 席位按 rank 排序 + 兜底字段
        let v: Value = json!({
            "data": {"stalls": [
                {"stall_desc": "51级及以上观众", "stall_audience_num": 3, "online": true, "seats": [
                    {"rank": 2, "score": 123, "user": {"id_str": "1001", "nickname": "甲", "avatar_thumb": {"url_list": ["https://p26.douyinpic.com/aweme/100x100/aweme-avatar/a.jpg?x=1"]}, "pay_grade": {"level": 55}}},
                    {"rank": 1, "user": {"nickname": "乙"}}
                ]},
                {"stall_desc": "41级到50级观众", "stall_audience_num": 0, "seats": []}
            ]}
        });
        let g = parse_paygrade_seats(&v, 1);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].desc, "51级及以上观众");
        assert_eq!(g[0].count, 3);
        assert!(g[0].online);
        assert_eq!(g[0].seats.len(), 2);
        assert_eq!(g[0].seats[0].rank, 1);
        assert_eq!(g[0].seats[0].nickname, "乙");
        assert_eq!(g[0].seats[1].uid, "1001");
        assert_eq!(g[0].seats[1].avatar, "https://p3-pc.douyinpic.com/aweme/100x100/aweme-avatar/a.jpg");
        assert_eq!(g[0].seats[1].level, 55);
        assert_eq!(g[0].seats[1].score, 123);
        assert!(g[0].seats[0].avatar.is_empty());
        assert_eq!(rank_groups_total(&g), 3);
        // 1000贡献用户（seats_type=2）空 desc 时给兜底档名
        let v2: Value = json!({"data": {"stalls": [{"stall_desc": "", "stall_audience_num": 5, "seats": []}]}});
        let g2 = parse_paygrade_seats(&v2, 2);
        assert_eq!(g2.len(), 1);
        assert!(g2[0].desc.contains("1000贡献用户"));
        assert_eq!(g2[0].count, 5);
        assert!(parse_paygrade_seats(&json!({"status_code": 10011}), 1).is_empty());
    }

    #[test]
    fn audience_rank_json_parse() {
        // v1.0.85 U07f：「全部」Tab 贡献榜（rank_type=30）JSON 解析（取自实测响应字段）
        let v: Value = json!({"data": {"ranks": [
            {"rank": 2, "score": 88, "user": {"id_str": "20", "nickname": "B", "avatar_thumb": {"url_list": ["https://p3.douyinpic.com/aweme/100x100/aweme-avatar/b.jpeg"]}, "pay_grade": {"level": 12}}},
            {"rank": 1, "score": 999, "user": {"nickname": "A"}},
            {"rank": 3, "score": 1, "user": {"nickname": ""}}
        ]}});
        let r = parse_audience_rank_json(&v);
        assert_eq!(r.len(), 2, "空昵称条目应丢弃");
        assert_eq!(r[0].rank, 1);
        assert_eq!(r[0].nickname, "A");
        assert_eq!(r[1].uid, "20");
        assert_eq!(r[1].avatar, "https://p3-pc.douyinpic.com/aweme/100x100/aweme-avatar/b.jpeg");
        assert_eq!(r[1].level, 12);
        assert_eq!(r[1].score, 88);
        assert!(parse_audience_rank_json(&json!({"data": {}})).is_empty());
    }

    #[test]
    fn room_user_seq_rank_avatar_parse() {
        fn vi(mut v: u64) -> Vec<u8> {
            let mut out = Vec::new();
            loop {
                let mut x = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 { x |= 0x80; }
                out.push(x);
                if v == 0 { break; }
            }
            out
        }
        fn fv(n: u8, v: u64) -> Vec<u8> {
            let mut o = vi(((n as u64) << 3) | 0);
            o.extend(vi(v));
            o
        }
        fn fb(n: u8, d: &[u8]) -> Vec<u8> {
            let mut o = vi(((n as u64) << 3) | 2);
            o.extend(vi(d.len() as u64));
            o.extend_from_slice(d);
            o
        }
        // WebcastRoomUserSeqMessage: f2=Rank{f2=User{f1=id,f3=nickname,f9=Image{f1=url}},f3=rank}, f3=total, f7=total_user
        let img = fb(1, b"https://p3-webcast-sign.douyinpic.com/aweme/100x100/aweme-avatar/u.jpeg?x=1");
        let mut user = fv(1, 12345);
        user.extend(fb(3, "榜一".as_bytes()));
        user.extend(fb(9, &img));
        let mut rank = fv(1, 4321);
        rank.extend(fb(2, &user));
        rank.extend(fv(3, 1));
        let mut payload = fv(3, 117);
        payload.extend(fv(7, 999));
        payload.extend(fb(2, &rank));
        let ev = parse_room_user_seq(&payload).expect("parse room user seq");
        match ev {
            LiveEvent::Audience { total, total_user, ranks } => {
                assert_eq!(total, 117);
                assert_eq!(total_user, 999);
                assert_eq!(ranks.len(), 1);
                assert_eq!(ranks[0].uid, "12345");
                assert_eq!(ranks[0].nickname, "榜一");
                assert_eq!(ranks[0].avatar, "https://p3-pc.douyinpic.com/aweme/100x100/aweme-avatar/u.jpeg");
                assert_eq!(ranks[0].rank, 1);
                assert_eq!(ranks[0].score, 4321);
            }
            _ => panic!("unexpected event"),
        }
    }

    #[test]
    fn ws_quote_keeps_slash_and_encodes_space() {
        assert_eq!(ws_quote("https://live.douyin.com"), "https%3A//live.douyin.com");
        assert_eq!(ws_quote("/webcast/im/fetch/"), "/webcast/im/fetch/");
        assert_eq!(ws_quote("5.0 (Windows NT 10.0)"), "5.0%20%28Windows%20NT%2010.0%29");
        assert_eq!(ws_quote("a+b=c"), "a%2Bb%3Dc");
    }

    #[test]
    fn qualities_new_then_old_fallback() {
        let room = json!({
            "stream_url": {
                "live_core_sdk_data": {
                    "pull_data": {
                        "options": {"qualities": [
                            {"sdk_key": "origin", "name": "原画"},
                            {"sdk_key": "hd", "name": "超清"},
                            {"sdk_key": "ld", "name": "标清"}
                        ]},
                        "stream_data": serde_json::to_string(&json!({
                            "data": {
                                "origin": {"main": {"flv": "http://pull.example.com/origin.flv", "sdk_params": "{\"VCodec\":\"h264\",\"vbitrate\":4000000,\"resolution\":\"1920x1080\",\"fps\":30}"}},
                                "hd": {"main": {"flv": "https://pull.example.com/hd.flv", "sdk_params": "{\"VCodec\":\"h265\",\"vbitrate\":2000000,\"resolution\":\"1280x720\"}"}},
                                "ld": {"main": {"flv": "https://pull.example.com/ld.flv", "sdk_params": "{\"VCodec\":\"h264\",\"vbitrate\":800000,\"resolution\":\"640x360\",\"fps\":60}"}}
                            }
                        })).unwrap()
                    }
                }
            }
        });
        let qs = parse_live_qualities(&room);
        assert_eq!(qs.len(), 3, "h265 now kept alongside h264: {:?}", qs);
        assert_eq!(qs[0].id, "origin");
        assert_eq!(qs[0].name, "原画 1080P");
        assert_eq!(qs[0].codec, "h264");
        assert!(qs[0].url.starts_with("https://"));
        assert_eq!(qs[1].id, "hd");
        assert_eq!(qs[1].name, "超清 720P");
        assert_eq!(qs[1].codec, "h265");
        assert_eq!(qs[2].id, "ld");
        assert_eq!(qs[2].name, "标清 360P60");
        assert_eq!(pick_live_quality(&qs, "").unwrap().id, "origin");
        assert_eq!(pick_live_quality(&qs, "hd").unwrap().codec, "h265");
        assert_eq!(pick_live_quality(&qs, "ld").unwrap().id, "ld");
        let gated = filter_qualities_for_hw(qs.clone(), false);
        assert_eq!(gated.len(), 2);
        assert!(gated.iter().all(|q| q.codec == "h264"));
        assert_eq!(gated.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(), vec!["origin", "ld"]);
        assert_eq!(filter_qualities_for_hw(qs.clone(), true).len(), 3);

        let old = json!({
            "stream_url": {
                "flv_pull_url": {"FULL_HD1": "https://x/full.flv", "HD1": "https://x/hd.flv", "SD1": "https://x/sd1.flv", "SD2": "https://x/sd2.flv"},
                "hls_pull_url": "https://x/hls.m3u8"
            }
        });
        let qs2 = parse_live_qualities(&old);
        let ids: Vec<&str> = qs2.iter().map(|q| q.id.as_str()).collect();
        assert_eq!(ids, vec!["uhd", "hd", "ld", "md"]);
        assert_eq!(qs2[0].name, "蓝光");
    }

    #[test]
    fn bytevc1_options_mark_codec_and_merge_arrays() {
        let room = json!({
            "stream_url": {
                "live_core_sdk_data": {
                    "pull_data": {
                        "options": {"qualities": [
                            {"sdk_key": "origin", "name": "原画", "v_codec": "bytevc1"},
                            {"sdk_key": "uhd", "name": "蓝光", "v_codec": "bytevc1", "resolution": "1920x1080", "fps": 60, "v_bit_rate": 8800256},
                            {"sdk_key": "sd", "name": "高清", "v_codec": "264", "resolution": "1280x720", "fps": 30, "v_bit_rate": 3000000}
                        ]},
                        "stream_data": serde_json::to_string(&json!({
                            "data": {
                                "origin": {"main": {"flv": "https://pull.example.com/origin.flv", "sdk_params": "{\"vbitrate\":6000000,\"resolution\":\"1920x1080\",\"fps\":30}"}},
                                "sd": {"main": {"flv": "https://pull.example.com/sd.flv", "sdk_params": "{\"vbitrate\":3000000,\"resolution\":\"1280x720\",\"fps\":30}"}}
                            }
                        })).unwrap(),
                        "Flv": [
                            {"url": "https://pull.example.com/uhd.flv", "quality_name": "uhd", "params": "{\"VCodec\":\"h265\"}"},
                            {"url": "https://pull.example.com/origin.flv", "quality_name": "origin", "params": "{\"VCodec\":\"h265\"}"}
                        ],
                        "Hls": [
                            {"url": "https://pull.example.com/uhd_hls.m3u8", "quality_name": "uhd", "params": "{\"VCodec\":\"h265\"}"}
                        ]
                    }
                }
            }
        });
        let qs = parse_live_qualities(&room);
        let ids: Vec<&str> = qs.iter().map(|q| q.id.as_str()).collect();
        assert_eq!(ids, vec!["origin", "uhd", "sd"], "{:?}", qs);
        assert_eq!(qs[0].codec, "h265");
        assert_eq!(qs[0].name, "原画 1080P");
        assert_eq!(qs[1].url, "https://pull.example.com/uhd.flv");
        assert_eq!(qs[1].codec, "h265");
        assert_eq!((qs[1].width, qs[1].height, qs[1].fps, qs[1].bitrate), (1920, 1080, 60, 8800256));
        assert_eq!(qs[1].name, "蓝光 1080P60");
        assert_eq!(qs[2].codec, "h264");
        assert_eq!(qs[2].name, "高清 720P");
        assert_eq!(parse_live_qualities(&room).iter().filter(|q| q.url.contains("uhd_hls")).count(), 0);
    }

    #[test]
    fn alt_hevc_stream_prefers_hevc_and_keeps_primary_h264_fallback() {
        let room = json!({
            "stream_url": {
                "live_core_sdk_data": {
                    "pull_data": {
                        "options": {"qualities": [
                            {"sdk_key": "uhd", "name": "蓝光", "v_codec": "264", "resolution": "1920x1080", "fps": 30, "v_bit_rate": 7000000},
                            {"sdk_key": "hd", "name": "超清", "v_codec": "264", "resolution": "1280x720", "fps": 30, "v_bit_rate": 4000000}
                        ]},
                        "stream_data": serde_json::to_string(&json!({
                            "data": {
                                "uhd": {"main": {"flv": "https://pull.example.com/uhd_h264.flv", "sdk_params": "{\"VCodec\":\"h264\",\"vbitrate\":7000000,\"resolution\":\"1920x1080\",\"fps\":30}"}},
                                "hd": {"main": {"flv": "https://pull.example.com/hd_h264.flv", "sdk_params": "{\"VCodec\":\"h264\",\"vbitrate\":4000000,\"resolution\":\"1280x720\",\"fps\":30}"}}
                            }
                        })).unwrap()
                    }
                }
            }
        });
        let alt = json!({
            "live_core_sdk_data": {
                "pull_data": {
                    "options": {"qualities": [
                        {"sdk_key": "uhd", "name": "蓝光", "v_codec": "bytevc1", "resolution": "1920x1080", "fps": 60, "v_bit_rate": 8800000},
                        {"sdk_key": "hd", "name": "超清", "v_codec": "bytevc1", "resolution": "1280x720", "fps": 60, "v_bit_rate": 6600000}
                    ]},
                    "stream_data": serde_json::to_string(&json!({
                        "data": {
                            "uhd": {"main": {"flv": "https://pull.example.com/uhd_h265.flv", "sdk_params": "{\"VCodec\":\"h265\",\"vbitrate\":8800000,\"resolution\":\"1920x1080\",\"fps\":60}"}},
                            "hd": {"main": {"flv": "https://pull.example.com/hd_h265.flv", "sdk_params": "{\"VCodec\":\"h265\",\"vbitrate\":6600000,\"resolution\":\"1280x720\",\"fps\":60}"}}
                        }
                    })).unwrap()
                }
            }
        });
        let plan = live_plan_with_alt(&room, Some(&alt), true).expect("plan");
        assert_eq!(plan.chosen.id, "uhd");
        assert_eq!(plan.chosen.codec, "h265");
        assert_eq!(plan.chosen.url, "https://pull.example.com/uhd_h265.flv");
        let tiers: Vec<(String, String, String)> = plan.tiers.iter().map(|q| (q.id.clone(), q.codec.clone(), live_alt_url(&plan.qualities, q))).collect();
        assert_eq!(
            tiers,
            vec![
                ("uhd".into(), "h265".into(), "https://pull.example.com/uhd_h264.flv".into()),
                ("hd".into(), "h265".into(), "https://pull.example.com/hd_h264.flv".into()),
            ]
        );
        assert_eq!(plan.backups[0], "https://pull.example.com/uhd_h264.flv");
        let gated = live_plan_with_alt(&room, Some(&alt), false).expect("gated");
        assert_eq!(gated.chosen.url, "https://pull.example.com/uhd_h264.flv");
        assert_eq!(gated.tiers.len(), 2);
        assert!(gated.tiers.iter().all(|q| q.codec == "h264" && live_alt_url(&gated.qualities, q).is_empty()));
        let unchanged = live_plan_with_alt(&room, None, true).expect("unchanged");
        assert_eq!(unchanged.chosen.url, "https://pull.example.com/uhd_h264.flv");
        assert!(unchanged.tiers.iter().all(|q| q.codec == "h264"));
    }

    #[test]
    fn hevc_gating_prefers_hevc_and_falls_back_to_same_tier_h264() {
        let room = json!({
            "stream_url": {
                "live_core_sdk_data": {
                    "pull_data": {
                        "stream_data": serde_json::to_string(&json!({
                            "data": {
                                "uhd": {"main": {"flv": "https://pull.example.com/uhd_h265.flv", "sdk_params": "{\"VCodec\":\"h265\",\"vbitrate\":6000000,\"resolution\":\"1920x1080\",\"fps\":30}"}},
                                "md": {"main": {"flv": "https://pull.example.com/md_h264.flv", "sdk_params": "{\"VCodec\":\"h264\",\"vbitrate\":800000,\"resolution\":\"640x360\",\"fps\":15}"}}
                            }
                        })).unwrap(),
                        "Flv": [
                            {"url": "https://pull.example.com/uhd_h264.flv", "quality_name": "uhd", "params": "{\"VCodec\":\"h264\"}"}
                        ]
                    }
                }
            }
        });
        let plan = live_plan(&room, true).expect("plan");
        assert_eq!(plan.chosen.id, "uhd");
        assert_eq!(plan.chosen.codec, "h265");
        assert_eq!(plan.tiers.iter().map(|q| (q.id.as_str(), q.codec.as_str())).collect::<Vec<_>>(), vec![("uhd", "h265"), ("md", "h264")]);
        assert_eq!(plan.backups[0], "https://pull.example.com/uhd_h264.flv");
        assert_eq!(plan.qualities.len(), 3);
        let item = live_item_from_room_hw(&room, "主播", "", "", "", "77001", true).expect("item");
        assert_eq!(item["play_url"], "https://pull.example.com/uhd_h265.flv");
        assert_eq!(item["live_quality"], "uhd");
        assert_eq!(item["live_tiers"][0]["codec"], "h265");
        assert_eq!(item["live_tiers"][0]["alt"], "https://pull.example.com/uhd_h264.flv");
        assert_eq!(item["live_tiers"][1]["codec"], "h264");

        let gated = live_plan(&room, false).expect("gated plan");
        assert_eq!(gated.qualities.len(), 2);
        assert!(gated.qualities.iter().all(|q| q.codec == "h264"));
        assert_eq!(gated.chosen.id, "uhd");
        assert_eq!(gated.chosen.codec, "h264");
        assert_eq!(gated.chosen.url, "https://pull.example.com/uhd_h264.flv");
        assert_eq!(gated.tiers.iter().map(|q| (q.id.as_str(), q.codec.as_str())).collect::<Vec<_>>(), vec![("uhd", "h264"), ("md", "h264")]);
        assert_eq!(live_alt_url(&gated.qualities, &gated.tiers[0]), "");
        let item2 = live_item_from_room_hw(&room, "主播", "", "", "", "77001", false).expect("gated item");
        assert_eq!(item2["play_url"], "https://pull.example.com/uhd_h264.flv");
        assert!(item2["live_tiers"].as_array().unwrap().iter().all(|t| t["codec"] == "h264" && t["alt"] == ""));
    }

    #[test]
    fn bytevc1_only_room_gates_to_h264_or_keeps_hevc() {
        let room = json!({
            "stream_url": {
                "live_core_sdk_data": {
                    "pull_data": {
                        "options": {"qualities": [
                            {"sdk_key": "uhd", "name": "蓝光", "v_codec": "bytevc1", "resolution": "1080x1920", "fps": 30, "v_bit_rate": 8800000},
                            {"sdk_key": "md", "name": "流畅", "v_codec": "bytevc1", "resolution": "360x640", "fps": 15, "v_bit_rate": 800000}
                        ]},
                        "stream_data": serde_json::to_string(&json!({
                            "data": {
                                "uhd": {"main": {"flv": "https://pull.example.com/uhd_h265.flv", "sdk_params": "{\"VCodec\":\"h265\",\"vbitrate\":6000000,\"resolution\":\"1080x1920\",\"fps\":30}"}},
                                "md": {"main": {"flv": "https://pull.example.com/md_h265.flv", "sdk_params": "{\"VCodec\":\"h265\",\"vbitrate\":800000,\"resolution\":\"360x640\",\"fps\":15}"}}
                            }
                        })).unwrap()
                    }
                }
            }
        });
        let plan = live_plan(&room, true).expect("hevc plan");
        assert_eq!(plan.tiers.len(), 2);
        assert!(plan.tiers.iter().all(|q| q.codec == "h265"));
        assert_eq!(plan.chosen.name, "蓝光 1080P");
        let gated = live_plan(&room, false);
        assert!(gated.is_none());
        assert!(live_item_from_room_hw(&room, "主播", "", "", "", "77002", false).is_none());
    }

    #[test]
    fn default_quality_is_highest_tier_without_old_bitrate_cap() {
        let mk = |id: &str, name: &str, bitrate: u64| LiveQuality {
            id: id.into(),
            name: name.into(),
            url: format!("https://pull.example.com/{}.flv", id),
            bitrate,
            codec: "h264".into(),
            width: 0,
            height: 0,
            fps: 0,
        };
        // 实测房间 7722754763816831779 的六档：原画 20M 超过 dy-live 的 8.5M 上限，仍应默认原画。
        let qs = vec![
            mk("uhd", "蓝光 1080P60", 8_000_000),
            mk("md", "流畅 360P", 800_000),
            mk("origin", "原画 20M", 20_239_000),
            mk("hd", "超清 720P60", 6_000_000),
        ];
        assert_eq!(pick_live_quality(&qs, "").unwrap().id, "origin");
        assert_eq!(pick_live_quality(&qs, "md").unwrap().id, "md");
        assert_eq!(pick_live_quality(&qs, "流畅 360P").unwrap().id, "md");
        assert_eq!(pick_live_quality(&qs, "not-exist").unwrap().id, "origin");
        // 没有原画时按档位顺序取蓝光；未知档位按码率更高者。
        let qs2 = vec![mk("md", "流畅 360P", 800_000), mk("uhd", "蓝光 1080P60", 8_000_000), mk("hd", "超清 720P60", 6_000_000)];
        assert_eq!(pick_live_quality(&qs2, "").unwrap().id, "uhd");
        let qs3 = vec![mk("x1", "未知A", 1_000_000), mk("x2", "未知B", 3_000_000)];
        assert_eq!(pick_live_quality(&qs3, "").unwrap().id, "x2");
        assert!(pick_live_quality(&[], "").is_none());
    }

    #[test]
    fn following_page_parses_live_and_unread() {
        let v = json!({
            "status_code": 0, "total": 2, "mix_count": 2, "has_more": true, "max_time": 1700000000, "min_time": 1600000000, "offset": 0,
            "followings": [
                {
                    "uid": "1001", "sec_uid": "MS4wLjABAAAAtest1", "nickname": "主播甲",
                    "avatar_thumb": {"url_list": ["https://p3/avatar1.jpeg"]},
                    "is_verified": true, "enterprise_verify_reason": "某公司", "custom_verify": "",
                    "live_status": 1, "room_id_str": "7721352226295302938",
                    "room_data": serde_json::to_string(&json!({
                        "title": "测试直播",
                        "user_count": 1234,
                        "stream_url": {"flv_pull_url": {"HD1": "https://pull/hd.flv", "SD1": "https://pull/sd1.flv"}}
                    })).unwrap(),
                    "following_list_secondary_information_struct": {"secondary_information_text": "直播中"}
                },
                {
                    "uid": "1002", "sec_uid": "MS4wLjABAAAAtest2", "nickname": "用户乙",
                    "avatar_thumb": {"url_list": ["https://p3/avatar2.jpeg"]},
                    "live_status": 0,
                    "following_list_secondary_information_struct": {"secondary_information_text": "63个作品未看"}
                }
            ]
        });
        let page = parse_following_page(&v);
        assert_eq!(page.users.len(), 2);
        assert_eq!(page.total, 2);
        assert!(page.has_more);
        let a = &page.users[0];
        assert!(a.live);
        assert_eq!(a.verify_kind, "blue");
        assert_eq!(a.room_id, "7721352226295302938");
        let item = a.room_item.as_ref().expect("room_item");
        assert_eq!(item["aweme_id"], "live_7721352226295302938");
        assert_eq!(item["author"], "主播甲");
        assert_eq!(item["play_url"], "https://pull/hd.flv");
        assert_eq!(item["live_quality"], "hd");
        assert_eq!(item["live_online"], 1234);
        assert_eq!(item["follow_status"], 1);
        let b = &page.users[1];
        assert!(!b.live);
        assert!(b.has_unread);
        assert!(b.room_item.is_none());
    }

    #[test]
    fn frame_codec_roundtrip_and_partial() {
        let payload = vec![7u8; 300];
        let frame = ws_encode(&payload, 2);
        let mut buf = frame[..3].to_vec();
        assert!(take_frame(&mut buf).unwrap().is_none());
        buf.extend_from_slice(&frame[3..]);
        let (fin, op, data) = take_frame(&mut buf).unwrap().unwrap();
        assert!(fin);
        assert_eq!(op, 2);
        assert_eq!(data, payload);
        assert!(buf.is_empty());
    }
}