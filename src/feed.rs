//! M1: guest recommend-feed client (pure Rust, no login, no WebView).
//!
//! Protocol reference: MyDouyin (Apache-2.0) `internal/dy/client.go` + `internal/sign/abogus.go`
//! (which itself ports Evil0ctal/Douyin_TikTok_Download_API, Apache-2.0, abogus bdms.js 1.0.1.19-fix.01).
//! Re-implemented here in Rust: anonymous ttwid registration + SM3 + a_bogus signing +
//! `/aweme/v1/web/tab/feed/` fetch + play URL selection from `video.bit_rate[]`.
//!
//! 署名/出处：算法移植自 MyDouyin（Apache-2.0，https://github.com/nya-owo/cloudy 上游同源实现）
//! internal/sign/abogus.go、sm3.go；请求参数/头与 MyDouyin internal/dy/client.go 一致。

use crate::im_unread::{
    display_total, parse_read_index_self_cursor, unread_count_from_messages,
    unread_from_read_cursor, SelfReadCursor,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36 Edg/159.0.0.0";
const BASE_QUERY: &str = "device_platform=webapp&aid=6383&channel=channel_pc_web&pc_client_type=1&version_code=190500&version_name=19.5.0&cookie_enabled=true&screen_width=1920&screen_height=1080&browser_language=zh-CN&browser_platform=Win32&browser_name=Chrome&browser_version=130.0.0.0&browser_online=true&engine_name=Blink&engine_version=130.0.0.0&os_name=Windows&os_version=10&cpu_core_num=8&device_memory=8&platform=PC";
/// Official Douyin Web (2026-12 WebView2 / Edge 159) device fingerprint query shared by
/// profile, writes and module feed. Native requests with a mismatched fingerprint (older
/// Chrome/130 + 19.5.0) are treated as a different anonymous client and lose the login state.
pub(crate) const WEB_BASE_QUERY: &str = "device_platform=webapp&aid=6383&channel=channel_pc_web&publish_video_strategy_type=2&update_version_code=170400&pc_client_type=1&pc_libra_divert=Windows&support_h265=1&support_dash=1&version_code=170400&version_name=17.4.0&cookie_enabled=true&screen_width=2048&screen_height=1152&browser_language=zh-CN&browser_platform=Win32&browser_name=Edge&browser_version=159.0.0.0&browser_online=true&engine_name=Blink&engine_version=159.0.0.0&os_name=Windows&os_version=10&cpu_core_num=12&device_memory=16&platform=PC&downlink=10&effective_type=4g&round_trip_time=150";
const TTWID_REGISTER: &str = "https://ttwid.bytedance.com/ttwid/union/register/";
const FEED_PATH: &str = "/aweme/v1/web/tab/feed/";
const FEED_HOST: &str = "https://www.douyin.com";
const ALNUM: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
const TOKEN: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

// ---------------------------------------------------------------- SM3 (GB/T 32905-2016)
fn sm3(msg: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x7380166F, 0x4914B2B9, 0x172442D7, 0xDA8A0600,
        0xA96F30BC, 0x163138AA, 0xE38DEE4D, 0xB0FB0E4E,
    ];
    let mut padded = Vec::with_capacity(msg.len() + 72);
    padded.extend_from_slice(msg);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&((msg.len() as u64) * 8).to_be_bytes());
    let p1 = |x: u32| x ^ x.rotate_left(15) ^ x.rotate_left(23);
    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 68];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for j in 16..68 {
            w[j] = p1(w[j - 16] ^ w[j - 9] ^ w[j - 3].rotate_left(15))
                ^ w[j - 13].rotate_left(7)
                ^ w[j - 6];
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) =
            (state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7]);
        for j in 0..64 {
            let (t, ff, gg) = if j < 16 {
                (0x79CC4519u32, a ^ b ^ c, e ^ f ^ g)
            } else {
                (0x7A879D8Au32, (a & b) | (a & c) | (b & c), (e & f) | ((!e) & g))
            };
            let ss1 = a.rotate_left(12).wrapping_add(e).wrapping_add(t.rotate_left(j as u32)).rotate_left(7);
            let ss2 = ss1 ^ a.rotate_left(12);
            let tt1 = ff.wrapping_add(d).wrapping_add(ss2).wrapping_add(w[j] ^ w[j + 4]);
            let tt2 = gg.wrapping_add(h).wrapping_add(ss1).wrapping_add(w[j]);
            d = c;
            c = b.rotate_left(9);
            b = a;
            a = tt1;
            h = g;
            g = f.rotate_left(19);
            f = e;
            e = tt2 ^ tt2.rotate_left(9) ^ tt2.rotate_left(17);
        }
        for (i, v) in [a, b, c, d, e, f, g, h].iter().enumerate() {
            state[i] ^= *v;
        }
    }
    let mut out = [0u8; 32];
    for (i, v) in state.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

// ---------------------------------------------------------------- a_bogus
// Salt defaults to the value embedded in `build.rs`; override at build time with `RUSTREEL_FEED_SALT`.
const SALT: &str = env!("RUSTREEL_FEED_SALT_EFFECTIVE");
const PAYLOAD_KEY: u8 = 0xD3;
const PAGE_ID: i64 = 6241;
const AID: i64 = 6383;
const FORTNIGHT_EPOCH: i64 = 1_721_836_800_000;
const ALPHABET_S3: &[u8] = b"ckdp1h4ZKsUB80/Mfvw36XIgR25+WQAlEi7NLboqYTOPuzmFjJnryx9HVGDaStCe";
const ALPHABET_S4: &[u8] = b"Dkdpgh2ZmsQB80/MfvV36XI1R45-WUAlEixNLwoqYTOPuzKFjJnry79HbGcaStCe";
const DEFAULT_BROWSER_INFO: &str = "1920|947|1920|1032|1920|1032|1920|1080|Win32";
const NOISE_MASKS: [u8; 3] = [0x91, 0x42, 0x2C];
const DATA_MASKS: [u8; 3] = [0x6E, 0xBD, 0xD3];
const FIELD_ORDER: [usize; 50] = [
    34, 44, 56, 61, 73, 29, 70, 45, 35, 49, 38, 66, 51, 68, 28, 48, 64, 47, 30, 71,
    26, 55, 31, 69, 59, 40, 62, 63, 27, 72, 41, 74, 57, 52, 42, 39, 33, 67, 53, 43,
    65, 46, 36, 24, 60, 32, 79, 80, 84, 85,
];

struct Rng(u64);
impl Rng {
    fn new() -> Self {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let seed = (t.as_nanos() as u64) ^ ((std::process::id() as u64) << 32) ^ 0x9E37_79B9_7F4A_7C15;
        let mut r = Rng(seed | 1);
        // warm up
        for _ in 0..4 {
            r.next_u64();
        }
        r
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn intn(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }
}

struct Signer {
    user_agent: String,
    browser_info: String,
    rng: Rng,
}

fn js_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for u in s.encode_utf16() {
        if u & 0xFF00 != 0 {
            out.push((u >> 8) as u8);
        }
        out.push((u & 0xFF) as u8);
    }
    out
}


fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut box_ = [0i32; 256];
    for i in 0..256 {
        box_[255 - i] = i as i32;
    }
    let mut j: i32 = 0;
    for i in 0..256 {
        j = (j * box_[i] + j + key[i % key.len()] as i32) % 256;
        box_.swap(i, j as usize);
    }
    let mut out = vec![0u8; data.len()];
    let (mut i, mut j) = (0usize, 0usize);
    for (n, c) in data.iter().enumerate() {
        i = (i + 1) % 256;
        j = (j + box_[i] as usize) % 256;
        box_.swap(i, j);
        let idx = ((box_[i] + box_[j]) % 256) as usize;
        out[n] = c ^ (box_[idx] as u8);
    }
    out
}

fn b64(data: &[u8], alphabet: &[u8]) -> String {
    let mut out: Vec<u8> = Vec::new();
    let mut off = 0;
    while off < data.len() {
        let end = (off + 3).min(data.len());
        let chunk = &data[off..end];
        let mut blk = [0u8; 3];
        blk[..chunk.len()].copy_from_slice(chunk);
        let v: u32 = ((blk[0] as u32) << 16) | ((blk[1] as u32) << 8) | blk[2] as u32;
        for (i, sh) in [(0usize, 18u32), (1, 12), (2, 6), (3, 0)] {
            if i <= chunk.len() {
                out.push(alphabet[((v >> sh) & 0x3F) as usize]);
            }
        }
        off += 3;
    }
    while out.len() % 4 != 0 {
        out.push(b'=');
    }
    String::from_utf8(out).unwrap()
}

fn digest_twice(text: &str) -> [u8; 32] {
    let mut a = Vec::with_capacity(text.len() + SALT.len());
    a.extend_from_slice(text.as_bytes());
    a.extend_from_slice(SALT.as_bytes());
    let d = sm3(&a);
    sm3(&d)
}

fn canary_of(d: &[u8], sentinel: u8, offset: usize, fallback: u8) -> u8 {
    for &b in &d[offset..] {
        if b != sentinel {
            return b;
        }
    }
    fallback
}

impl Signer {
    fn new() -> Self {
        Signer { user_agent: UA.to_string(), browser_info: DEFAULT_BROWSER_INFO.to_string(), rng: Rng::new() }
    }

    fn mask_pair(&mut self, a: u8, b: u8, low: i32, high: i32) -> [u8; 4] {
        let noise = self.rng.intn(65535) as u32;
        let low = if low < 0 { (noise & 0xFF) as u8 } else { low as u8 };
        let high = if high < 0 { ((noise >> 8) & 0xFF) as u8 } else { high as u8 };
        [
            (low & 0xAA) | (a & 0x55),
            (low & 0x55) | (a & 0xAA),
            (high & 0xAA) | (b & 0x55),
            (high & 0x55) | (b & 0xAA),
        ]
    }

    fn probe_noise(&mut self) -> u8 {
        let mut v = self.rng.intn(240) as u64;
        if v > 109 {
            v += v % 2 + 1;
        }
        v as u8
    }

    fn expand_noise(&mut self, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut off = 0;
        while off < body.len() {
            let end = (off + 3).min(body.len());
            let g = &body[off..end];
            if g.len() < 3 {
                out.push(g[0]);
                if g.len() > 1 && g[1] != 0 {
                    out.push(g[1]);
                }
                off = end;
                continue;
            }
            let noise = self.rng.intn(1000) as u8;
            for i in 0..3 {
                out.push((noise & NOISE_MASKS[i]) | (g[i] & DATA_MASKS[i]));
            }
            out.push(
                (g[0] & NOISE_MASKS[0]) | (g[1] & NOISE_MASKS[1]) | (g[2] & NOISE_MASKS[2]),
            );
            off += 3;
        }
        out
    }

    fn fields(&self, query: &str, body: &str, now: i64) -> [u8; 86] {
        let qd = digest_twice(query);
        let bd = digest_twice(body);
        let ua_js = js_bytes(self.user_agent.trim());
        let ua_rc4 = rc4(&[0, 1, 14], &ua_js);
        let ud = sm3(b64(&ua_rc4, ALPHABET_S3).as_bytes());
        let mut f = [0u8; 86];
        f[24] = 41;
        f[26] = (((now - FORTNIGHT_EPOCH) / (1000 * 60 * 60 * 24 * 14)) & 0xFF) as u8;
        f[27] = 6;
        f[28] = 3;
        f[35] = 1;
        f[36] = 0;
        f[38] = 0x21;
        f[39] = 0;
        f[66] = 3;
        let bi_len = js_bytes(&self.browser_info).len();
        f[79] = (bi_len & 0xFF) as u8;
        f[80] = ((bi_len >> 8) & 0xFF) as u8;
        let tail = js_bytes(&format!("{},", (now + 3) & 0xFF));
        f[84] = (tail.len() & 0xFF) as u8;
        f[85] = ((tail.len() >> 8) & 0xFF) as u8;
        let le = |f: &mut [u8; 86], first: usize, v: i64, n: usize| {
            for i in 0..n {
                f[first + i] = ((v >> (8 * i)) & 0xFF) as u8;
            }
        };
        le(&mut f, 29, now, 6);
        le(&mut f, 44, 14, 4);
        le(&mut f, 40, 0, 4);
        le(&mut f, 60, now - 1, 6);
        le(&mut f, 67, PAGE_ID, 4);
        le(&mut f, 71, AID, 4);
        // chain(qd, 48/49/51, 9/18, canary [offset 3, sentinel 11, fallback 12])
        f[48] = qd[9];
        f[49] = qd[18];
        f[51] = canary_of(&qd, 11, 3, 12);
        f[52] = bd[10];
        f[53] = bd[19];
        f[55] = canary_of(&bd, 8, 4, 9);
        f[56] = ud[11];
        f[57] = ud[21];
        f[59] = canary_of(&ud, 12, 5, 13);
        f
    }

    fn sign(&mut self, query: &str, body: &str) -> String {
        let now = now_ms();
        let f = self.fields(query, body, now);
        let mut version: Vec<u8> = Vec::with_capacity(8);
        version.extend_from_slice(&self.mask_pair(1, 0, -1, -1));
        let pn = self.probe_noise();
        let hi = (self.rng.intn(255) & 0x4D | 0xB2) as i32;
        version.extend_from_slice(&self.mask_pair(1, 0, pn as i32, hi));
        let mut checksum: u8 = 0;
        for b in &version {
            checksum ^= b;
        }
        let mut plain: Vec<u8> = Vec::with_capacity(160);
        for &n in FIELD_ORDER.iter() {
            checksum ^= f[n];
            plain.push(f[n]);
        }
        plain.extend_from_slice(&js_bytes(&self.browser_info));
        plain.extend_from_slice(&js_bytes(&format!("{},", (now + 3) & 0xFF)));
        plain.push(checksum);
        let high = self.rng.intn(40) as i32;
        let header = self.mask_pair(3, 82, -1, high);
        let frame = self.expand_noise(&plain);
        let mut sealed_in = version;
        sealed_in.extend_from_slice(&frame);
        let sealed = rc4(&[PAYLOAD_KEY], &sealed_in);
        let mut all = Vec::with_capacity(header.len() + sealed.len());
        all.extend_from_slice(&header);
        all.extend_from_slice(&sealed);
        b64(&all, ALPHABET_S4)
    }
}

// ---------------------------------------------------------------- helpers
fn rand_string(rng: &mut Rng, n: usize, set: &[u8]) -> String {
    let mut s = String::with_capacity(n);
    for _ in 0..n {
        s.push(set[rng.intn(set.len() as u64) as usize] as char);
    }
    s
}

/// RFC 4122 v4 UUID（IM 发送的 client_msg_id 需要标准带连字符格式）。
fn uuid_v4(rng: &mut Rng) -> String {
    let a = rng.next_u64();
    let b = rng.next_u64();
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&a.to_le_bytes());
    bytes[8..].copy_from_slice(&b.to_le_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = |bs: &[u8]| -> String {
        let mut s = String::with_capacity(bs.len() * 2);
        for x in bs {
            s.push_str(&format!("{:02x}", x));
        }
        s
    };
    format!(
        "{}-{}-{}-{}-{}",
        hex(&bytes[0..4]),
        hex(&bytes[4..6]),
        hex(&bytes[6..8]),
        hex(&bytes[8..10]),
        hex(&bytes[10..16])
    )
}

/// Go's url.QueryEscape for our alphabet: keep unreserved [A-Za-z0-9-_.~], space -> '+', else %XX.
pub(crate) fn query_escape(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn base36(mut n: u64) -> String {
    const DIG: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_string();
    }
    let mut buf = Vec::new();
    while n > 0 {
        buf.push(DIG[(n % 36) as usize] as char);
        n /= 36;
    }
    buf.iter().rev().collect()
}

pub fn default_state_dir() -> PathBuf {
    if let Ok(p) = std::env::var("DOUYIN_RS_STATE") {
        return PathBuf::from(p);
    }
    if let Ok(p) = std::env::var("LOCALAPPDATA") {
        let base = PathBuf::from(p);
        let dir = base.join("Rustreel");
        let legacy = base.join("douyin-rs");
        // 旧版数据目录名为 douyin-rs，现统一为 Rustreel：
        // 新目录尚不存在而旧目录存在时整体改名迁移，保留登录态/设置/缓存；
        // 改名失败（如文件被占用）则本次继续沿用旧目录，下次启动再重试，避免数据丢失。
        if !dir.exists() && legacy.is_dir() {
            if std::fs::rename(&legacy, &dir).is_ok() {
                return dir;
            }
            return legacy;
        }
        return dir;
    }
    PathBuf::from(".Rustreel-state")
}

fn agent_for(proxy: Option<&str>) -> Result<ureq::Agent, String> {
    let mut b = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(20))
        .timeout_write(Duration::from_secs(12));
    if let Some(p) = proxy {
        let pr = ureq::Proxy::new(p).map_err(|e| format!("bad proxy {}: {}", p, e))?;
        b = b.proxy(pr);
    }
    Ok(b.build())
}

/// 进程级共享直连 Agent：ureq 的 Agent 内部 Arc 共享连接池，跨 `Http`/`FeedState`/各 worker 克隆后
/// 仍复用同一份 TCP/TLS 长连接，避免每个 worker 各建一池导致频繁冷握手与端口占用。
fn shared_direct_agent() -> Result<ureq::Agent, String> {
    static CELL: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    if let Some(a) = CELL.get() {
        return Ok(a.clone());
    }
    let a = agent_for(None)?;
    let _ = CELL.set(a.clone());
    Ok(CELL.get().cloned().unwrap_or(a))
}

pub(crate) struct Http {
    direct: ureq::Agent,
    proxy: Option<(String, ureq::Agent)>,
    /// 诊断标记：仅表示「最近一次请求是否走了代理」，不再粘滞锁死后续请求。
    used_proxy: bool,
    jar: crate::login::CookieJar,
}

/// Merge every `Set-Cookie` header of a Douyin response into the shared cookie jar.
/// This mirrors what a real browser does on each response (session rotation/renewal,
/// ttwid/UIFID/msToken refresh) and is what keeps a saved login alive across restarts.
fn absorb_cookie_headers(jar: &crate::login::CookieJar, resp: ureq::Response) -> (u16, ureq::Response) {
    let code = resp.status();
    let mut changed: Vec<String> = Vec::new();
    for raw in resp.all("set-cookie") {
        if let Some(name) = jar.apply_set_cookie(raw) {
            if !changed.iter().any(|n| n == &name) {
                changed.push(name);
            }
        }
    }
    if !changed.is_empty() {
        crate::logln!("[login] Set-Cookie refresh: {}", changed.join(","));
    }
    (code, resp)
}

#[derive(Clone, Copy)]
enum HttpBody<'a> {
    Empty,
    Text(&'a str),
    Bytes(&'a [u8]),
}

fn http_round_trip(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: HttpBody<'_>,
    jar: &crate::login::CookieJar,
) -> Result<(u16, ureq::Response), ureq::Error> {
    let mut req = agent.request(method, url);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let out = match body {
        HttpBody::Empty => req.call(),
        HttpBody::Text(s) => req.send_string(s),
        HttpBody::Bytes(b) => req.send_bytes(b),
    };
    match out {
        Ok(r) => Ok(absorb_cookie_headers(jar, r)),
        Err(ureq::Error::Status(_, r)) => Ok(absorb_cookie_headers(jar, r)),
        Err(e) => Err(e),
    }
}

impl Http {

    fn new_with_jar(jar: crate::login::CookieJar) -> Result<Self, String> {
        let direct = shared_direct_agent()?;
        let envp = std::env::var("HTTPS_PROXY")
            .or_else(|_| std::env::var("https_proxy"))
            .or_else(|_| std::env::var("HTTP_PROXY"))
            .or_else(|_| std::env::var("http_proxy"))
            .ok()
            .filter(|s| !s.trim().is_empty());
        let proxy = match envp {
            Some(p) => match agent_for(Some(p.trim())) {
                Ok(a) => Some((p, a)),
                Err(_) => None,
            },
            None => None,
        };
        Ok(Http { direct, proxy, used_proxy: false, jar })
    }

    /// v1.0.69 项2/4：启动后台预连接 + DNS 预热（复用进程共享连接池）。
    fn preconnect_background(&self) {
        let agent = self.direct.clone();
        let jar = self.jar.clone();
        let spawned = std::thread::Builder::new()
            .name("feed-preconnect".into())
            .spawn(move || {
                for host in ["www.douyin.com", "www-hj.douyin.com"] {
                    let _ = (host, 443u16).to_socket_addrs();
                }
                let resp = agent
                    .request("HEAD", "https://www.douyin.com/service/2/abtest_config/")
                    .set("User-Agent", UA)
                    .set("Referer", "https://www.douyin.com/")
                    .set("Accept", "*/*")
                    .call();
                if let Ok(r) = resp {
                    absorb_cookie_headers(&jar, r);
                }
                crate::logln!("[net] preconnect warm done host=www.douyin.com");
            });
        if spawned.is_err() {
            crate::logln!("[net] preconnect thread spawn failed; skip warm");
        }
    }

    fn redact_url_query(url: &str) -> &str {
        url.split(['?', '#']).next().unwrap_or(url)
    }

    pub(crate) fn transport_err_kind(e: &ureq::Error) -> String {
        match e {
            ureq::Error::Status(code, _) => format!("HTTP {}", code),
            ureq::Error::Transport(t) => format!("{:?}", t.kind()),
        }
    }

    /// 统一请求执行：直连优先；单次直连失败不再永久锁死 `used_proxy`；
    /// 幂等方法（GET/HEAD）遇到连接重置/空闲池半开连接错误会原地换新连接自愈一次再考虑代理回退。
    fn request(
        &mut self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: HttpBody<'_>,
        idempotent: bool,
    ) -> Result<(u16, ureq::Response), String> {
        let url_safe = Self::redact_url_query(url);
        match http_round_trip(&self.direct, method, url, headers, body, &self.jar) {
            Ok((code, r)) => {
                self.used_proxy = false;
                return Ok((code, r));
            }
            Err(e) if idempotent => {
                // ureq 在错误后会把坏连接移出池；立即重试一次走全新 TCP/TLS 连接，专治偶发半开连接。
                match http_round_trip(&self.direct, method, url, headers, body, &self.jar) {
                    Ok((code, r)) => {
                        self.used_proxy = false;
                        return Ok((code, r));
                    }
                    Err(e2) => {
                        let k1 = Self::transport_err_kind(&e);
                        let k2 = Self::transport_err_kind(&e2);
                        if let Some((_, pa)) = &self.proxy {
                            crate::logln!("[net] {} {} direct error ({} / {}); fallback via proxy for this request", method, url_safe, k1, k2);
                            return http_round_trip(pa, method, url, headers, body, &self.jar)
                                .map(|(c, r)| {
                                    self.used_proxy = true;
                                    (c, r)
                                })
                                .map_err(|e3| format!("{} {} failed: {} / {} / proxy: {}", method, url_safe, k1, k2, Self::transport_err_kind(&e3)));
                        }
                        return Err(format!("{} {} failed: {} / {}", method, url_safe, k1, k2));
                    }
                }
            }
            Err(e) => {
                let k1 = Self::transport_err_kind(&e);
                if let Some((_, pa)) = &self.proxy {
                    crate::logln!("[net] {} {} direct transport error ({}); fallback via proxy", method, url_safe, k1);
                    return http_round_trip(pa, method, url, headers, body, &self.jar)
                        .map(|(c, r)| {
                            self.used_proxy = true;
                            (c, r)
                        })
                        .map_err(|e2| format!("{} {} failed: {} / proxy: {}", method, url_safe, k1, Self::transport_err_kind(&e2)));
                }
                return Err(format!("{} {} failed: {}", method, url_safe, k1));
            }
        }
    }

    fn get(&mut self, url: &str, headers: &[(&str, &str)]) -> Result<(u16, ureq::Response), String> {
        self.request("GET", url, headers, HttpBody::Empty, true)
    }

    fn head(&mut self, url: &str, headers: &[(&str, &str)]) -> Result<(u16, ureq::Response), String> {
        self.request("HEAD", url, headers, HttpBody::Empty, true)
    }

    fn post_form(&mut self, url: &str, headers: &[(&str, &str)], body: &str) -> Result<(u16, ureq::Response), String> {
        self.request("POST", url, headers, HttpBody::Text(body), false)
    }

    fn post_bytes(&mut self, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<(u16, ureq::Response), String> {
        self.request("POST", url, headers, HttpBody::Bytes(body), false)
    }
}

fn feed_cache_path(state: &Path) -> std::path::PathBuf {
    state.join("feed_cache.json")
}

fn read_feed_cache_doc(state: &Path) -> Option<Value> {
    let s = fs::read_to_string(feed_cache_path(state)).ok()?;
    serde_json::from_str(&s).ok()
}

/// Startup snapshot of the last recommended page(s). Contains only public feed metadata
/// already delivered by Douyin; used to paint the first frame while the network refreshes.
pub fn load_feed_cache(state: &Path, logged_in: bool, max_age_s: u64) -> Option<(Vec<Value>, u64)> {
    let v = read_feed_cache_doc(state)?;
    if v.get("logged_in")?.as_bool()? != logged_in {
        return None;
    }
    let saved = v.get("saved_unix")?.as_i64()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let age = if now >= saved { (now - saved) as u64 } else { 0 };
    if age > max_age_s {
        return None;
    }
    let arr = v.get("videos")?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    Some((arr.clone(), age))
}

pub fn feed_cache_len(state: &Path, logged_in: bool) -> usize {
    read_feed_cache_doc(state)
        .filter(|v| v.get("logged_in").and_then(|x| x.as_bool()) == Some(logged_in))
        .and_then(|v| v.get("videos").and_then(|x| x.as_array()).map(|a| a.len()))
        .unwrap_or(0)
}

pub fn save_feed_cache(state: &Path, logged_in: bool, new_videos: &[Value]) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let mut merged: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let push = |merged: &mut Vec<Value>, seen: &mut HashSet<String>, v: &Value| {
        if merged.len() >= 24 {
            return;
        }
        let aid = v.get("aweme_id").and_then(|x| x.as_str()).map(|s| s.to_string())
            .or_else(|| v.get("aweme_id").map(|x| x.to_string()))
            .unwrap_or_default();
        if aid.is_empty() || !seen.insert(aid) {
            return;
        }
        merged.push(v.clone());
    };
    for v in new_videos {
        push(&mut merged, &mut seen, v);
    }
    if let Some(old) = read_feed_cache_doc(state) {
        let fresh = old.get("saved_unix").and_then(|x| x.as_i64()).map(|s| now >= s && now - s <= 6 * 3600).unwrap_or(false);
        if fresh && old.get("logged_in").and_then(|x| x.as_bool()) == Some(logged_in) {
            if let Some(arr) = old.get("videos").and_then(|x| x.as_array()) {
                for v in arr {
                    push(&mut merged, &mut seen, v);
                }
            }
        }
    }
    if merged.is_empty() {
        return;
    }
    let _ = fs::create_dir_all(state);
    let doc = json!({"saved_unix": now, "logged_in": logged_in, "videos": merged});
    if let Ok(txt) = serde_json::to_string(&doc) {
        let _ = fs::write(feed_cache_path(state), txt);
    }
}

const PICKS_CACHE_MAX_TAGS: usize = 20;
const PICKS_CACHE_MAX_ITEMS: usize = 40;

fn picks_cache_path(state: &Path) -> std::path::PathBuf {
    state.join("picks_cache.json")
}

fn read_picks_cache_doc(state: &Path) -> Option<Value> {
    let s = fs::read_to_string(picks_cache_path(state)).ok()?;
    serde_json::from_str(&s).ok()
}

fn picks_cache_entry_age(entry: &Value, logged_in: bool) -> Option<u64> {
    if entry.get("logged_in")?.as_bool()? != logged_in {
        return None;
    }
    let saved = entry.get("saved_unix")?.as_i64()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    Some(if now >= saved { (now - saved) as u64 } else { 0 })
}

pub fn load_picks_cache(state: &Path, tag: i64, logged_in: bool, max_age_s: u64) -> Option<(Vec<Value>, bool, u64)> {
    let doc = read_picks_cache_doc(state)?;
    let entry = doc.get("tags")?.get(tag.to_string())?;
    let age = picks_cache_entry_age(entry, logged_in)?;
    if age > max_age_s {
        return None;
    }
    let arr = entry.get("videos")?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let has_more = entry.get("has_more").and_then(|x| x.as_bool()).unwrap_or(true);
    Some((arr.clone(), has_more, age))
}

pub fn picks_cache_age(state: &Path, tag: i64, logged_in: bool) -> Option<u64> {
    let doc = read_picks_cache_doc(state)?;
    let entry = doc.get("tags")?.get(tag.to_string())?;
    let age = picks_cache_entry_age(entry, logged_in)?;
    let arr = entry.get("videos")?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    Some(age)
}

pub fn save_picks_cache(state: &Path, tag: i64, logged_in: bool, has_more: bool, videos: &[Value]) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let mut kept: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for v in videos {
        if kept.len() >= PICKS_CACHE_MAX_ITEMS {
            break;
        }
        let aid = v.get("aweme_id").and_then(|x| x.as_str()).map(|s| s.to_string())
            .or_else(|| v.get("aweme_id").map(|x| x.to_string()))
            .unwrap_or_default();
        if aid.is_empty() || !seen.insert(aid) {
            continue;
        }
        kept.push(v.clone());
    }
    if kept.is_empty() {
        return;
    }
    let mut tags = read_picks_cache_doc(state)
        .and_then(|d| d.get("tags").cloned())
        .and_then(|t| t.as_object().cloned())
        .unwrap_or_default();
    tags.insert(
        tag.to_string(),
        json!({"saved_unix": now, "logged_in": logged_in, "has_more": has_more, "videos": kept}),
    );
    if tags.len() > PICKS_CACHE_MAX_TAGS {
        let mut by_age: Vec<(String, i64)> = tags
            .iter()
            .map(|(k, v)| (k.clone(), v.get("saved_unix").and_then(|x| x.as_i64()).unwrap_or(0)))
            .collect();
        by_age.sort_by_key(|(_, s)| *s);
        for (k, _) in by_age.into_iter().take(tags.len() - PICKS_CACHE_MAX_TAGS) {
            tags.remove(&k);
        }
    }
    let _ = fs::create_dir_all(state);
    let doc = json!({"tags": Value::Object(tags)});
    if let Ok(txt) = serde_json::to_string(&doc) {
        let path = picks_cache_path(state);
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, txt).is_ok() && fs::rename(&tmp, &path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }
}

const LIVE_CACHE_MAX_ITEMS: usize = 40;

fn live_cache_path(state: &Path) -> std::path::PathBuf {
    state.join("live_cache.json")
}

fn read_live_cache_doc(state: &Path) -> Option<Value> {
    let s = fs::read_to_string(live_cache_path(state)).ok()?;
    serde_json::from_str(&s).ok()
}

fn live_cache_entry_age(doc: &Value, logged_in: bool) -> Option<u64> {
    if doc.get("logged_in")?.as_bool()? != logged_in {
        return None;
    }
    let saved = doc.get("saved_unix")?.as_i64()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    Some(if now >= saved { (now - saved) as u64 } else { 0 })
}

pub fn load_live_cache(state: &Path, logged_in: bool, max_age_s: u64) -> Option<(Vec<Value>, bool, i64, u64)> {
    let doc = read_live_cache_doc(state)?;
    let age = live_cache_entry_age(&doc, logged_in)?;
    if age > max_age_s {
        return None;
    }
    let arr = doc.get("videos")?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let has_more = doc.get("has_more").and_then(|x| x.as_bool()).unwrap_or(true);
    let next_cursor = doc.get("next_cursor").and_then(|x| x.as_i64()).unwrap_or(0);
    Some((arr.clone(), has_more, next_cursor, age))
}

pub fn live_cache_age(state: &Path, logged_in: bool) -> Option<u64> {
    let doc = read_live_cache_doc(state)?;
    let age = live_cache_entry_age(&doc, logged_in)?;
    let arr = doc.get("videos")?.as_array()?;
    if arr.is_empty() {
        return None;
    }
    Some(age)
}

pub fn save_live_cache(state: &Path, logged_in: bool, has_more: bool, next_cursor: i64, videos: &[Value]) {
    let mut kept: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut overflow = false;
    for v in videos {
        let aid = v.get("aweme_id").and_then(|x| x.as_str()).map(|s| s.to_string())
            .or_else(|| v.get("aweme_id").map(|x| x.to_string()))
            .unwrap_or_default();
        if aid.is_empty() || !seen.insert(aid) {
            continue;
        }
        if kept.len() >= LIVE_CACHE_MAX_ITEMS {
            overflow = true;
            break;
        }
        kept.push(v.clone());
    }
    if kept.is_empty() || overflow {
        return;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let _ = fs::create_dir_all(state);
    let doc = json!({
        "saved_unix": now,
        "logged_in": logged_in,
        "has_more": has_more,
        "next_cursor": next_cursor,
        "videos": kept
    });
    if let Ok(txt) = serde_json::to_string(&doc) {
        let path = live_cache_path(state);
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, txt).is_ok() {
            if fs::rename(&tmp, &path).is_err() {
                if fs::copy(&tmp, &path).is_err() {
                    crate::logln!("[live] cache replace failed");
                }
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

fn read_device(state: &Path) -> Option<String> {
    let p = state.join("device.json");
    let s = fs::read_to_string(&p).ok()?;
    let v: Value = serde_json::from_str(&s).ok()?;
    let tw = v.get("ttwid")?.as_str()?.to_string();
    if tw.is_empty() {
        return None;
    }
    // Reuse only within 24h (matches the observed anonymous device cache TTL).
    let saved = v.get("saved_unix").and_then(|x| x.as_i64()).unwrap_or(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    if saved > 0 && now - saved > 24 * 3600 {
        return None;
    }
    Some(tw)
}

fn read_device_doc(state: &Path) -> Option<Value> {
    let raw = fs::read_to_string(state.join("device.json")).ok()?;
    serde_json::from_str::<Value>(&raw).ok()
}

fn write_device_doc(state: &Path, doc: &Value) {
    let _ = fs::create_dir_all(state);
    let _ = fs::write(state.join("device.json"), serde_json::to_string_pretty(doc).unwrap_or_default());
}

fn save_device(state: &Path, ttwid: &str) {
    let mut doc = read_device_doc(state).unwrap_or_else(|| json!({}));
    doc["ttwid"] = json!(ttwid);
    doc["saved_unix"] = json!(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs());
    write_device_doc(state, &doc);
}

/// Stable 19-digit client id stored alongside the anonymous ttwid (webid / globalwid used by
/// the official PC web client query; keeping them stable lets server-side rec history accumulate).
fn ensure_wid(state: &Path, key: &str, rng: &mut Rng) -> String {
    if let Some(v) = read_device_doc(state).and_then(|d| d.get(key).and_then(|x| x.as_str()).map(|s| s.to_string())) {
        if v.len() == 19 && v.bytes().all(|b| b.is_ascii_digit()) {
            return v;
        }
    }
    let mut wid = String::with_capacity(19);
    wid.push((b'1' + (rng.next_u64() % 9) as u8) as char);
    for _ in 0..18 {
        wid.push((b'0' + (rng.next_u64() % 10) as u8) as char);
    }
    let mut doc = read_device_doc(state).unwrap_or_else(|| json!({}));
    doc[key] = json!(wid);
    write_device_doc(state, &doc);
    wid
}

fn register_ttwid(http: &mut Http) -> Result<String, String> {
    let body = r#"{"region":"cn","aid":1768,"needFid":false,"service":"www.ixigua.com","migrate_info":{"ticket":"","source":"node"},"cbUrlProtocol":"https","union":true}"#;
    let attempt = |agent: &ureq::Agent| -> Result<ureq::Response, ureq::Error> {
        agent.post(TTWID_REGISTER).set("Content-Type", "application/json").set("User-Agent", UA).send_string(body)
    };
    let resp = match attempt(&http.direct) {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) => return Err(format!("ttwid register HTTP {} body={}", code, r.into_string().unwrap_or_default().chars().take(160).collect::<String>())),
        Err(e) => {
            if let Some((_, pa)) = &http.proxy {
                http.used_proxy = true;
                attempt(pa).map_err(|e2| format!("ttwid register failed: {} / proxy: {}", Http::transport_err_kind(&e), Http::transport_err_kind(&e2)))?
            } else {
                return Err(format!("ttwid register failed: {}", Http::transport_err_kind(&e)));
            }
        }
    };
    let cookies = resp.all("set-cookie");
    for c in cookies {
        for part in c.split(';') {
            let part = part.trim();
            if let Some(v) = part.strip_prefix("ttwid=") {
                if !v.is_empty() {
                    return Ok(v.to_string());
                }
            }
        }
    }
    Err(format!("ttwid register: no ttwid cookie in reply (set-cookie count={})", resp.all("set-cookie").len()))
}

fn build_feed_query(
    signer: &mut Signer,
    rng: &mut Rng,
    refresh_index: u64,
    fp_override: &str,
    ms_override: &str,
    globalwid: &str,
    webid: &str,
    uifid: &str,
) -> String {
    let now = now_ms() as u64;
    let fp = if fp_override.is_empty() {
        format!(
            "verify_{}_{}_{}_{}_{}_{}",
            base36(now),
            rand_string(rng, 8, ALNUM),
            rand_string(rng, 4, ALNUM),
            rand_string(rng, 4, ALNUM),
            rand_string(rng, 4, ALNUM),
            rand_string(rng, 12, ALNUM)
        )
    } else {
        fp_override.to_string()
    };
    let is_first = refresh_index <= 1;
    let rec_raw = if is_first {
        r#"{"is_client":false,"ff_danmaku_status":1,"danmaku_switch_status":0,"is_dash_user":1,"related_recommend":1,"is_xigua_user":0}"#
    } else {
        r#"{"videoPrefer":{"fsn":[],"like":[],"halfMin":[],"min":[]},"seo_info":"","is_client":false,"ff_danmaku_status":1,"danmaku_switch_status":1,"is_dash_user":1,"is_auto_play":0,"is_full_screen":0,"is_full_webscreen":0,"is_mute":0,"is_speed":1,"is_visible":1,"related_recommend":1,"is_xigua_user":0}"#
    };
    let share = if is_first { "" } else { "share_aweme_id=&" };
    let pull = if is_first { 0 } else { 2 };
    let ms = if ms_override.is_empty() { rand_string(rng, 107, TOKEN) } else { ms_override.to_string() };
    // Query layout mirrors the 2026-12 official WebView2 `/aweme/v1/web/tab/feed/` request:
    // a_bogus is followed by verifyFp/fp/uifid/timestamp (all outside the signed prefix),
    // webid/globalwid/uifid carry device + session identity, and pull_type=2 on later pages.
    let mut q = format!(
        "device_platform=webapp&aid=6383&channel=channel_pc_web&filterGids=&tag_id=&{}live_insert_type=&count=10&refresh_index={}&video_type_select=1&aweme_pc_rec_raw_data={}&globalwid={}&pull_type={}&min_window=0&free_right=0&view_count=0&plug_block=0&ug_source=&creative_id=&pc_client_type=1&pc_libra_divert=Windows&support_h265=1&support_dash=1&webcast_sdk_version=170400&webcast_version_code=170400&version_code=170400&version_name=17.4.0&cookie_enabled=true&screen_width=2048&screen_height=1152&browser_language=zh-CN&browser_platform=Win32&browser_name=Edge&browser_version=159.0.0.0&browser_online=true&engine_name=Blink&engine_version=159.0.0.0&os_name=Windows&os_version=10&cpu_core_num=12&device_memory=16&platform=PC&downlink=10&effective_type=4g&round_trip_time=150&webid={}&msToken={}",
        share,
        refresh_index,
        query_escape(rec_raw),
        query_escape(globalwid),
        pull,
        query_escape(webid),
        query_escape(&ms),
    );
    let sig = signer.sign(&q, "");
    q.push_str(&format!("&a_bogus={}", query_escape(&sig)));
    q.push_str(&format!("&verifyFp={}&fp={}", query_escape(&fp), query_escape(&fp)));
    if !uifid.is_empty() {
        q.push_str(&format!("&uifid={}", query_escape(uifid)));
        // When uifid exists the query gets x-secsdk-web-signature (see apply_websign):
        // websign appends `timestamp` itself, exactly like DTK websign.sign, so the
        // official order a_bogus -> verifyFp/fp -> uifid -> timestamp -> signature holds.
    } else {
        // No visitor id: keep the legacy unsigned request untouched (websign skipped).
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        q.push_str(&format!("&timestamp={}", ts));
    }
    q
}


fn build_comment_query_v(signer: &mut Signer, rng: &mut Rng, aweme_id: &str, cursor: u64, count: u32, reply_cid: Option<&str>, variant: u32, fp_override: &str, ms_override: &str) -> String {
    let now = now_ms() as u64;
    let fp = if fp_override.is_empty() {
        format!(
            "verify_{}_{}_{}_{}_{}_{}",
            base36(now),
            rand_string(rng, 8, ALNUM),
            rand_string(rng, 4, ALNUM),
            rand_string(rng, 4, ALNUM),
            rand_string(rng, 4, ALNUM),
            rand_string(rng, 12, ALNUM)
        )
    } else {
        fp_override.to_string()
    };
    let mut q = String::from(BASE_QUERY);
    if let Some(cid) = reply_cid {
        let cc = if variant == 3 || variant == 4 { 3 } else { count };
        q.push_str(&format!("&item_id={}", query_escape(aweme_id)));
        if variant == 2 || variant == 4 {
            q.push_str(&format!("&reply_id={}", query_escape(cid)));
        } else {
            q.push_str(&format!("&comment_id={}", query_escape(cid)));
        }
        if variant == 1 || variant == 3 {
            q.push_str(&format!("&aweme_id={}", query_escape(aweme_id)));
        }
        q.push_str(&format!(
            "&cursor={}&count={}&item_type=0&whale_cut_token=&cut_version=1&rc_note=0&downlink=10&effective_type=4g&round_trip_time=50",
            cursor, cc
        ));
    } else {
        q.push_str(&format!(
            "&aweme_id={}&cursor={}&count={}&item_type=0&whale_cut_token=&cut_version=1&rc_note=0&downlink=10&effective_type=4g&round_trip_time=50",
            query_escape(aweme_id),
            cursor,
            count
        ));
    }
    q.push_str(&format!("&verifyFp={}&fp={}", query_escape(&fp), query_escape(&fp)));
    let ms = if ms_override.is_empty() { rand_string(rng, 107, TOKEN) } else { ms_override.to_string() };
    q.push_str(&format!("&msToken={}", query_escape(&ms)));
    let sig = signer.sign(&q, "");
    q.push_str(&format!("&a_bogus={}", query_escape(&sig)));
    q
}

/// Guard 版回复 query：与官方页面一致，带 ticket-guard 头时不带 verifyFp/fp
/// （实测：带伪造/额外 verifyFp 的 guard 请求会返回空 200）。
fn build_guard_reply_query(
    signer: &mut Signer,
    rng: &mut Rng,
    aweme_id: &str,
    comment_id: &str,
    cursor: u64,
    count: u32,
    ms_override: &str,
) -> String {
    let mut q = String::from(BASE_QUERY);
    q.push_str(&format!(
        "&item_id={}&comment_id={}&cut_version=1&cursor={}&count={}&item_type=0",
        query_escape(aweme_id),
        query_escape(comment_id),
        cursor,
        count
    ));
    let ms = if ms_override.is_empty() {
        rand_string(rng, 107, TOKEN)
    } else {
        ms_override.to_string()
    };
    q.push_str(&format!("&msToken={}", query_escape(&ms)));
    let sig = signer.sign(&q, "");
    q.push_str(&format!("&a_bogus={}", query_escape(&sig)));
    q
}

/// 同源隐藏页内 fetch 回复接口使用的 URL（官方页面 query 形态，无 a_bogus/verifyFp，
/// 由页面里的安全 SDK 与浏览器 Cookie 完成校验；与网页端 pageGet 行为一致）。
pub fn reply_page_url(aweme_id: &str, comment_id: &str, cursor: u64, count: u32) -> String {
    format!(
        "{}/aweme/v1/web/comment/list/reply/?device_platform=webapp&aid=6383&channel=channel_pc_web&item_id={}&comment_id={}&cut_version=1&cursor={}&count={}&item_type=0",
        FEED_HOST,
        query_escape(aweme_id),
        query_escape(comment_id),
        cursor,
        count
    )
}

/// M5 login: sign an arbitrary ordered query string the same way feed requests are signed.
/// Used by the passport QR check/logout endpoints (a_bogus is the only signature they require).
pub fn add_abogus(query: &str) -> String {
    let mut signer = Signer::new();
    let sig = signer.sign(query, "");
    format!("{}&a_bogus={}", query, query_escape(&sig))
}

/// 搜索数据源模式：`FeedSource::Search(kw, mode)` 的第二个字段。
/// 0/1/2 = 视频搜索（对应 sort_type 综合/最多点赞/最新发布）；3 = 综合搜索（general）。
pub const SEARCH_GENERAL_MODE: u8 = 3;

/// Which content stream the main stage is showing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeedSource {
    Recommend,
    Picks(i64),
    Following,
    Friends,
    Mine,
    Author(String),
    Search(String, u8),
    Live,
}

impl FeedSource {
    pub fn key(&self) -> String {
        match self {
            FeedSource::Recommend => "recommend".into(),
            FeedSource::Picks(t) => format!("picks:{}", t),
            FeedSource::Following => "following".into(),
            FeedSource::Friends => "friends".into(),
            FeedSource::Mine => "mine".into(),
            FeedSource::Author(s) => format!("author:{}", s),
            FeedSource::Search(k, sort) => {
                if *sort >= SEARCH_GENERAL_MODE {
                    format!("search:{}:general", k)
                } else if *sort == 0 {
                    format!("search:{}", k)
                } else {
                    format!("search:{}:s{}", k, sort)
                }
            }
            FeedSource::Live => "live".into(),
        }
    }
    pub fn needs_login(&self) -> bool {
        matches!(self, FeedSource::Following | FeedSource::Friends | FeedSource::Mine)
    }
}

pub struct RawFeedPage {
    pub items: Vec<Value>,
    pub has_more: bool,
    pub next_cursor: i64,
}

/// 搜索请求附加选项（来源页签与筛选参数），对齐官方网页搜索参数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchQueryOpts {
    /// normal_search / guide_search / tab_search
    pub source: String,
    /// JSON 字符串：{"sort_type":"0","publish_time":"7"}；空串表示未筛选（is_filter_search=0）。
    pub filter_selected: String,
    /// 发布时间筛选值（0=不限 1=一天 7=一周 180=半年），视频 tab 直接使用。
    pub publish_time: String,
}

impl Default for SearchQueryOpts {
    fn default() -> Self {
        Self { source: "normal_search".into(), filter_selected: String::new(), publish_time: "0".into() }
    }
}

/// search-feed-worker 单页搜索结果（items 已用 parse_aweme 扁平化并剔除广告/不可播项）。
#[derive(Clone, Debug, Default)]
pub struct SearchPageData {
    pub items: Vec<Value>,
    pub raw_count: usize,
    pub next_cursor: i64,
    pub has_more: bool,
    pub guide_words: Vec<String>,
    pub related_words: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct PicksPageData {
    pub videos: Vec<Value>,
    pub has_more: bool,
    pub ads_skipped: u32,
    pub skip_fields: Vec<(String, u32)>,
}

#[derive(Clone, Debug, Default)]
pub struct LivePageData {
    pub videos: Vec<Value>,
    pub has_more: bool,
    pub next_cursor: i64,
}

struct RawSearchOut {
    raw_items: Vec<Value>,
    next_cursor: i64,
    has_more: bool,
    guide_words: Vec<String>,
    related_words: Vec<String>,
}

/// 综合筛选下拉 filter_selected JSON：官方 sort_type/publish_time 字符串值；全为默认 0 时返回空串。
pub fn general_filter_selected_json(sort_val: u8, time_val: u8) -> String {
    if sort_val == 0 && time_val == 0 {
        return String::new();
    }
    json!({
        "sort_type": sort_val.to_string(),
        "publish_time": time_val.to_string(),
    })
    .to_string()
}

pub(crate) fn search_has_more_field(v: &Value) -> bool {
    match v.get("has_more") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().map(|x| x != 0).unwrap_or(false),
        Some(Value::String(s)) => s == "1" || s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

fn json_i64_loose(v: Option<&Value>) -> Option<i64> {
    v.and_then(|x| x.as_i64().or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok())))
}

pub(crate) fn parse_guide_words(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Some(arr) = v.get("guide_search_words").and_then(|x| x.as_array()) {
        for e in arr {
            if let Some(w) = e.get("word").and_then(|x| x.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                if seen.insert(w.to_string()) {
                    out.push(w.to_string());
                    if out.len() >= 20 {
                        break;
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn parse_related_search_words(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Some(data) = v.get("data").and_then(|x| x.as_array()) {
        for e in data {
            if let Some(list) = e.get("related_word_list").and_then(|x| x.as_array()) {
                for item in list {
                    let w = item
                        .get("related_word")
                        .and_then(|x| x.as_str())
                        .or_else(|| item.get("word_record").and_then(|r| r.get("words_content")).and_then(|x| x.as_str()))
                        .map(|s| s.trim())
                        .unwrap_or("");
                    if !w.is_empty() && seen.insert(w.to_string()) {
                        out.push(w.to_string());
                        if out.len() >= 12 {
                            return out;
                        }
                    }
                }
            }
        }
    }
    out
}

/// v1.0.87 U12：作者主页「合集」条目（`/aweme/v1/web/mix/list/` → mix_infos[]）。
#[derive(Clone, Debug, Default)]
pub struct AuthorMix {
    pub mix_id: String,
    pub name: String,
    pub cover: String,
    pub episodes: u32,
    pub play: u64,
}

/// v1.0.87 U12：签名 GET 的统一响应校验；官方隐私限制（status_code=2096）转成可读提示。
fn parse_list_json(path: &str, status: u16, body: &str) -> Result<Value, String> {
    if status != 200 {
        return Err(format!("{} HTTP {} body={}", path, status, body.chars().take(120).collect::<String>()));
    }
    if body.is_empty() {
        return Err(format!("{} empty 200 (signature refused)", path));
    }
    let v: Value = serde_json::from_str(body).map_err(|e| format!("{} bad JSON: {}", path, e))?;
    let code = v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
    if code != 0 {
        let msg = v.get("status_msg").and_then(|x| x.as_str()).unwrap_or("");
        if code == 2096 || msg.contains("隐私") {
            return Err("由于该用户的隐私设置，列表不可见".to_string());
        }
        return Err(format!("{} status_code={} msg={}", path, code, msg));
    }
    Ok(v)
}

#[derive(Clone, Debug, Default)]
pub struct NoticeEntry {
    pub id: String,
    pub kind: String,
    pub user: String,
    pub avatar: String,
    pub action: String,
    pub text: String,
    pub video_id: String,
    pub time: i64,
}

#[derive(Clone, Debug, Default)]
pub struct ChatEntry {
    pub id: String,
    pub short_id: i64,
    pub conv_type: i32,
    pub ticket: String,
    pub name: String,
    pub avatar: String,
    pub preview: String,
    pub last_sender_sec: String,
    pub time: i64,
    /// 服务端已读游标推导出的真实未读（会话列表显示用；口径见 crate::im_unread 顶部说明）。
    pub unread: u32,
    pub participants: u32,
    pub muted: bool,
    pub pinned: bool,
    pub notice: String,
    pub desc: String,
    pub is_ai: bool,
    pub peer_uid: i64,
    pub peer_sec: String,
    /// 群主（ParticipantsPage 中 role == 1 的成员），用于群聊里给群主消息加「群主」标签。
    pub owner_uid: i64,
    pub owner_sec: String,
    /// 会话最新一条消息的会话内索引（MessageBody.index_in_conversation），
    /// 用于在用户点开会话时上报已读。
    pub last_msg_index: i64,
    /// 会话最新一条消息的序号（MessageBody.seq，field 17）；
    /// 与 ConversationSettingInfo 的本人已读游标一起计算真实未读。
    pub last_msg_seq: i64,
    /// 最新一条消息的发送者 uid；等于本人时该会话必为已读，无需再查已读游标。
    pub last_msg_sender_uid: i64,
    /// 会话设置里返回的本人已读游标（field 51 的字段 5/14）。
    pub self_read: Option<SelfReadCursor>,
    /// 本地已读但服务端尚未确认清除的额度（UnreadLedger 账本的物化镜像，随会话缓存持久化）。
    pub local_cleared: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImMsgKind {
    Text,
    Image,
    VideoCard,
    LiveCard,
    Emoji,
    Notice,
    Hidden,
    Other,
}

impl Default for ImMsgKind {
    fn default() -> Self { ImMsgKind::Hidden }
}

#[derive(Clone, Debug, Default)]
pub struct ImMsg {
    pub id: i64,
    pub idx: i64,
    /// 消息在会话内的递增序号（MessageBody.seq，field 17）。
    pub seq: i64,
    pub sender_uid: i64,
    pub sender_sec: String,
    pub mtype: i32,
    pub time_ms: i64,
    pub kind: ImMsgKind,
    pub text: String,
    pub title: String,
    pub author: String,
    pub cover: String,
    pub item_id: String,
    pub room_id: String,
    pub image_url: String,
    pub width: f32,
    pub height: f32,
    pub is_self: bool,
    pub sender_name: String,
    pub sender_avatar: String,
    pub author_avatar: String,
    /// 消息扩展里的 `s:do_not_increase_unread=true`：系统通知/同步消息不增加未读。
    pub no_unread_increase: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ImEmoji {
    pub name: String,
    pub uri: String,
    pub url: String,
}

/// 一条经隐藏官方页发出的 IM 二进制请求（由 UI 线程在 Chrome 网络上下文里执行）。
pub struct ImNetJob {
    pub url: String,
    pub body: Vec<u8>,
    pub reply: std::sync::mpsc::Sender<Result<(u16, Vec<u8>), String>>,
}

#[derive(Clone, Debug, Default)]
pub struct ImHistoryPage {
    pub msgs: Vec<ImMsg>,
    pub next_cursor: i64,
    pub has_more: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ImMember {
    pub uid: i64,
    pub sec_uid: String,
    pub role: i32,
    pub name: String,
    pub avatar: String,
}

/// 精选 categories as Douyin's 精选 page lists them (tab_id, label).
pub const PICK_TABS: &[(i64, &str)] = &[
    (0, "全部"), (100000, "公开课"), (300205, "游戏"), (300206, "二次元"), (300209, "音乐"),
    (300204, "美食"), (300213, "知识"), (300207, "体育"), (300215, "影视"), (300214, "小剧场"),
    (300216, "生活vlog"), (300221, "旅行"), (300217, "亲子"), (300220, "动物"), (300219, "三农"),
    (300218, "汽车"), (300222, "美妆穿搭"),
];

fn random_fp(rng: &mut Rng) -> String {
    let now = now_ms() as u64;
    format!(
        "verify_{}_{}_{}_{}_{}_{}",
        base36(now), rand_string(rng, 8, ALNUM), rand_string(rng, 4, ALNUM),
        rand_string(rng, 4, ALNUM), rand_string(rng, 4, ALNUM), rand_string(rng, 12, ALNUM)
    )
}

fn signed_query_base(signer: &mut Signer, rng: &mut Rng, base: &str, extra: &str, body: &str, fp_override: &str, ms_override: &str) -> String {
    let fp = if fp_override.is_empty() { random_fp(rng) } else { fp_override.to_string() };
    let ms = if ms_override.is_empty() { rand_string(rng, 107, TOKEN) } else { ms_override.to_string() };
    let mut q = String::from(base);
    q.push_str(&format!("&verifyFp={}&fp={}", query_escape(&fp), query_escape(&fp)));
    if !extra.is_empty() {
        q.push('&');
        q.push_str(extra);
    }
    q.push_str(&format!("&msToken={}", query_escape(&ms)));
    let sig = signer.sign(&q, body);
    q.push_str(&format!("&a_bogus={}", query_escape(&sig)));
    q
}

fn signed_query(signer: &mut Signer, rng: &mut Rng, extra: &str, body: &str, fp_override: &str, ms_override: &str) -> String {
    signed_query_base(signer, rng, BASE_QUERY, extra, body, fp_override, ms_override)
}

const LIVE_HOST: &str = "https://live.douyin.com";

/// Signed query with the live.douyin.com web params (same a_bogus signer; host is byte-owned 443).
fn live_signed_query(signer: &mut Signer, rng: &mut Rng, extra: &str) -> String {
    let fp = random_fp(rng);
    let ms = rand_string(rng, 107, TOKEN);
    let mut q = String::from(
        "aid=6383&app_name=douyin_web&live_id=1&device_platform=web&language=zh-CN&cookie_enabled=true&screen_width=1920&screen_height=1080&browser_language=zh-CN&browser_platform=Win32&browser_name=Chrome&browser_version=130.0.0.0&os_name=Windows&os_version=10&cpu_core_num=8&device_memory=8&platform=PC",
    );
    q.push_str(&format!("&verifyFp={}&fp={}", query_escape(&fp), query_escape(&fp)));
    if !extra.is_empty() {
        q.push('&');
        q.push_str(extra);
    }
    q.push_str(&format!("&msToken={}", query_escape(&ms)));
    let sig = signer.sign(&q, "");
    q.push_str(&format!("&a_bogus={}", query_escape(&sig)));
    q
}

/// Parse search suggestions (`/aweme/v1/web/search/sug/`): `sug_list[].content`.
pub fn parse_suggest(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let arr = v.get("sug_list").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    for e in arr {
        let s = e
            .as_str()
            .map(|s| s.to_string())
            .or_else(|| e.get("content").and_then(|x| x.as_str()).map(|s| s.to_string()))
            .or_else(|| e.get("sug").and_then(|x| x.as_str()).map(|s| s.to_string()))
            .unwrap_or_default();
        let s = s.trim().to_string();
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
        if out.len() >= 10 {
            break;
        }
    }
    out
}

/// 1.0.13: 热搜榜解析（兼容 word_list / trending_list / data 直接数组）。
pub fn parse_hot_search(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let data = v.get("data").unwrap_or(v);
    let arr = data
        .get("word_list")
        .or_else(|| data.get("trending_list"))
        .or_else(|| data.get("list"))
        .and_then(|x| x.as_array())
        .cloned()
        .or_else(|| data.as_array().cloned())
        .unwrap_or_default();
    for e in arr {
        let s = e
            .as_str()
            .map(|s| s.to_string())
            .or_else(|| e.get("word").and_then(|x| x.as_str()).map(|s| s.to_string()))
            .or_else(|| e.get("sentence").and_then(|x| x.as_str()).map(|s| s.to_string()))
            .or_else(|| e.get("title").and_then(|x| x.as_str()).map(|s| s.to_string()))
            .unwrap_or_default();
        let s = s.trim().to_string();
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
        if out.len() >= 20 {
            break;
        }
    }
    out
}

/// 1.0.13: 稍后再看列表解析（兼容 items 内嵌 aweme_info/aweme 或直接 aweme 对象）。
fn parse_watchlater_items(v: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(arr) = v.get("items").or_else(|| v.get("aweme_list")).and_then(|x| x.as_array()) {
        for it in arr {
            if let Some(a) = it.get("aweme_info").filter(|x| !x.is_null()) {
                out.push(a.clone());
            } else if let Some(a) = it.get("aweme").filter(|x| !x.is_null()) {
                out.push(a.clone());
            } else if it.get("aweme_id").is_some() {
                out.push(it.clone());
            }
        }
    }
    if out.is_empty() {
        out = parse_aweme_list(v);
    }
    out
}

fn parse_aweme_list(v: &Value) -> Vec<Value> {
    v.get("aweme_list").and_then(|x| x.as_array()).cloned().unwrap_or_default()
}

fn parse_search_items(v: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let push = |a: &Value, out: &mut Vec<Value>, seen: &mut HashSet<String>| {
        let id = a.get("aweme_id").map(|x| x.as_str().map(|s| s.to_string()).unwrap_or_else(|| x.to_string())).unwrap_or_default();
        if id.is_empty() || seen.insert(id) {
            out.push(a.clone());
        }
    };
    if let Some(data) = v.get("data").and_then(|x| x.as_array()) {
        for e in data {
            if let Some(a) = e.get("aweme_info").filter(|x| !x.is_null()) { push(a, &mut out, &mut seen); }
            if let Some(list) = e.get("aweme_list").and_then(|x| x.as_array()) {
                for a in list { push(a, &mut out, &mut seen); }
            }
            if let Some(list) = e.get("aweme_mix_info").and_then(|x| x.get("mix_items")).and_then(|x| x.as_array()) {
                for a in list { push(a, &mut out, &mut seen); }
            }
            if let Some(cards) = e.get("sub_card_list").and_then(|x| x.as_array()) {
                for card in cards {
                    if let Some(a) = card.get("card_info").and_then(|x| x.get("aweme_info")).filter(|x| !x.is_null()) {
                        push(a, &mut out, &mut seen);
                    }
                }
            }
        }
    }
    // 翻页响应（offset>0）会把视频放在顶层 aweme_list，而不是 data 卡片列表里。
    if let Some(list) = v.get("aweme_list").and_then(|x| x.as_array()) {
        for a in list { push(a, &mut out, &mut seen); }
    }
    out
}

/// websign 日志三态（已签 / 无 uifid 跳过 / 签了仍 403 附响应原文）的唯一格式入口。
fn ws_log_signed(path: &str, uifid_len: usize, ts: &str, sig: &str) -> String {
    format!("[websign] signed path={} uifid_len={} ts={} sig={}", path, uifid_len, ts, sig)
}

fn ws_log_skipped(path: &str) -> String {
    format!("[websign] websign skipped: no uifid path={}", path)
}

fn ws_log_403(path: &str, body: &str) -> String {
    format!("[websign] signed but HTTP 403 path={} body={}", path, body)
}

/// v1.0.69 项1：CSRF token 会话内缓存。token 由 abtest_config HEAD 下发，会话内稳定；
/// 以 cookie jar 版本号守卫（登录/登出/cookie 轮换即失效）+ TTL 兜底，POST 收到 403 主动失效。
struct CsrfCache {
    token: String,
    at: Instant,
    /// 认证 Cookie 指纹（session + passport_csrf_token + ttwid），不受无关 Cookie 轮换干扰。
    key: String,
}

const CSRF_TTL: Duration = Duration::from_secs(600);
const CSRF_FAIL_TTL: Duration = Duration::from_secs(2);

impl CsrfCache {
    fn valid(&self, key: &str) -> bool {
        self.key == key && self.at.elapsed() < CSRF_TTL
    }
}

struct SharedCsrfEntry {
    token: Option<String>,
    at: Instant,
}

/// 跨 `FeedState` / 各 worker 共享的 CSRF 缓存（含 2s 失败冷却，防多 worker 同时重打 HEAD）。
fn shared_csrf_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, SharedCsrfEntry>> {
    static CELL: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, SharedCsrfEntry>>> = std::sync::OnceLock::new();
    CELL.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// `x-ware-csrf-token` 常见形态为 `版本,token,...`；对格式漂移兜底找非纯数字的长 token 段，拒绝空串/"0"。
fn parse_ware_csrf_token(raw: &str) -> Option<String> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 && parts[1] != "0" && parts[1].len() >= 8 {
        return Some(parts[1].to_string());
    }
    parts
        .iter()
        .find(|s| s.len() >= 16 && !s.bytes().all(|b| b.is_ascii_digit()))
        .map(|s| s.to_string())
}

fn csrf_auth_key(jar: &crate::login::CookieJar) -> String {
    let sid = jar.get("sessionid_ss").filter(|s| !s.is_empty()).or_else(|| jar.get("sessionid")).unwrap_or_default();
    let csrf = jar.get("passport_csrf_token").unwrap_or_default();
    let ttwid = jar.get("ttwid").unwrap_or_default();
    let raw = format!("{}|{}|{}", sid, csrf, ttwid);
    sm3(raw.as_bytes()).iter().map(|b| format!("{:02x}", b)).collect()
}

pub struct FeedState {
    http: Http,
    signer: Signer,
    rng: Rng,
    ttwid: String,
    ttwid_from_cache: bool,
    /// Shared browser-like cookie jar: survives across feed/comment workers and is updated
    /// from every response `Set-Cookie` header (session renewal, ttwid/UIFID/msToken rotation).
    jar: crate::login::CookieJar,
    login_uid: String,
    uifid: String,
    /// Device fingerprint from the login session (`s_v_web_id` cookie); sent as verifyFp/fp so the
    /// request fingerprint matches the session the cookies belong to.
    fp: String,
    /// `msToken` cookie value when present in the login session.
    ms_token: String,
    /// Stable 19-digit client ids from device.json (official web query `webid` / `globalwid`).
    webid: String,
    globalwid: String,
    state_dir: PathBuf,
    self_sec_uid: String,
    /// Ticket-guard 签名器：加载/刷新时一次性派生，单次回复请求只做 HMAC + JSON。
    guard: Option<crate::guard::GuardSigner>,
    /// 搜索翻页上下文：首屏响应里的 log_pb.impr_id，作为后续翻页请求的 search_id。
    search_sid: String,
    /// search_sid 对应的关键词：切页签/换关键词时避免把旧 search_id 串用到新搜索。
    search_sid_kw: String,
    log: Vec<String>,
    /// v1.0.69 项1：CSRF token 缓存（会话内复用，避免每次 POST 前重复 HEAD 取 token）。
    csrf_cache: Option<CsrfCache>,
    /// IM 二进制请求桥：由 shell 的隐藏官方页（Chrome TLS + 同源 Cookie）代发。
    im_net_tx: Option<std::sync::mpsc::Sender<ImNetJob>>,
    /// sec_uid → (昵称, 头像, 写入时间秒)：私信昵称/头像缓存（首次使用时从磁盘载入）。
    im_user_cache: HashMap<String, (String, String, u64)>,
    im_user_cache_loaded: bool,
}

fn append_danmaku_page(
    list: &[Value],
    seen_ids: &mut HashSet<String>,
    seen_pairs: &mut HashSet<(u64, String)>,
    out: &mut Vec<(u64, String)>,
) {
    for it in list {
        let text = it.get("text").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        if text.is_empty() {
            continue;
        }
        let off_ms = it
            .get("offset_time")
            .and_then(|x| x.as_u64().or_else(|| x.as_f64().map(|f| f.max(0.0) as u64)))
            .unwrap_or(0);
        let id = it
            .get("danmaku_id")
            .and_then(|x| match x {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .unwrap_or_default();
        if !id.is_empty() {
            if !seen_ids.insert(id) {
                continue;
            }
        } else if !seen_pairs.insert((off_ms, text.clone())) {
            continue;
        }
        out.push((off_ms, text.chars().take(80).collect()));
    }
}

#[cfg(test)]
mod danmaku_dedup_tests {
    use super::*;

    fn item(id: &str, off: u64, text: &str) -> Value {
        let mut v = json!({"offset_time": off, "text": text});
        if !id.is_empty() {
            v["danmaku_id"] = json!(id);
        }
        v
    }

    #[test]
    fn overlapping_pages_drop_repeated_id_and_keep_order() {
        let (mut ids, mut pairs, mut out) = (HashSet::new(), HashSet::new(), Vec::new());
        append_danmaku_page(
            &[item("a", 1000, "你好"), item("b", 2000, "排队不要紧，保证品质和供货  不限时就行  哈哈哈")],
            &mut ids,
            &mut pairs,
            &mut out,
        );
        append_danmaku_page(
            &[item("b", 2000, "排队不要紧，保证品质和供货  不限时就行  哈哈哈"), item("c", 3000, "说的像人少你就会去一样")],
            &mut ids,
            &mut pairs,
            &mut out,
        );
        assert_eq!(
            out,
            vec![
                (1000, "你好".to_string()),
                (2000, "排队不要紧，保证品质和供货  不限时就行  哈哈哈".to_string()),
                (3000, "说的像人少你就会去一样".to_string()),
            ]
        );
    }

    #[test]
    fn missing_id_falls_back_to_time_plus_text() {
        let (mut ids, mut pairs, mut out) = (HashSet::new(), HashSet::new(), Vec::new());
        append_danmaku_page(&[item("", 500, "同一条"), item("", 500, "同一条"), item("", 900, "同一条")], &mut ids, &mut pairs, &mut out);
        assert_eq!(out, vec![(500, "同一条".to_string()), (900, "同一条".to_string())]);
    }

    #[test]
    fn distinct_ids_same_text_are_kept_and_blank_skipped() {
        let (mut ids, mut pairs, mut out) = (HashSet::new(), HashSet::new(), Vec::new());
        append_danmaku_page(
            &[item("x", 800, "哈哈哈"), item("y", 800, "哈哈哈"), item("z", 810, "   "), item("w", 820, &"长".repeat(100))],
            &mut ids,
            &mut pairs,
            &mut out,
        );
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], (800, "哈哈哈".to_string()));
        assert_eq!(out[1], (800, "哈哈哈".to_string()));
        assert_eq!(out[2].1.chars().count(), 80);
    }
}

impl FeedState {
    /// Login session cookies (without ttwid) replace the jar contents.
    pub fn set_login_cookie(&mut self, c: String) {
        if c.trim().is_empty() {
            // 仅显式登出（cookie 为空）才清空共享 jar；空快照在 worker 懒初始化处已被拦截。
            if !self.jar.is_empty() {
                self.jar.clear();
            }
        } else {
            // 同会话只补缺，不覆盖共享 jar 内已被 Set-Cookie 轮换的新 session/msToken/ttwid。
            self.jar.merge_login_header(&c);
        }
        self.sync_from_jar();
    }

    /// Re-read cached login fields (uifid / fp / msToken) from the shared jar after any
    /// `Set-Cookie` refresh. Logged-in sessions also mint one stable `msToken` cookie so the
    /// cookie and `msToken` query parameter always agree, exactly like the official page.
    fn sync_from_jar(&mut self) {
        self.uifid = self
            .jar
            .get("UIFID")
            .filter(|v| !v.is_empty())
            .or_else(|| self.jar.get("UIFID_TEMP"))
            .unwrap_or_default();
        self.fp = self.jar.get("s_v_web_id").unwrap_or_default();
        if self.has_login() {
            let rng = &mut self.rng;
            self.ms_token = self.jar.get_or_set("msToken", || {
                let ms = rand_string(rng, 107, TOKEN);
                crate::logln!("[login] minted stable msToken cookie len={}", ms.len());
                ms
            });
        } else {
            self.ms_token = self.jar.get("msToken").unwrap_or_default();
        }
        self.sync_from_jar_done();
    }

    fn sync_from_jar_done(&mut self) {}


    pub fn set_login_uid(&mut self, uid: String) {
        self.login_uid = uid;
    }

    pub fn set_im_net_tx(&mut self, tx: std::sync::mpsc::Sender<ImNetJob>) {
        self.im_net_tx = Some(tx);
    }

    pub fn has_login(&self) -> bool {
        self.cookie_header().split(';').any(|p| {
            let p = p.trim();
            let name = p.split('=').next().unwrap_or("");
            matches!(name, "sessionid" | "sessionid_ss" | "sid_tt")
        })
    }

    fn cookie_header(&self) -> String {
        // When the login session carries its own ttwid, prefer it (a duplicate ttwid would let the
        // server pick the anonymous device one and drop the session).
        let jar_hdr = self.jar.header();
        let full = if self.jar.has("ttwid") {
            jar_hdr
        } else if jar_hdr.is_empty() {
            format!("ttwid={}", self.ttwid)
        } else {
            format!("ttwid={}; {}", self.ttwid, jar_hdr)
        };
        // WebView2 snapshots can contain 60+ cookies (>6 KB). Gateways cap request header size,
        // which silently truncates everything after ~4 KB — including `sessionid` (offset 4.8 KB),
        // so authenticated writes/reads were treated as anonymous. Keep a compact auth-only set.
        if full.len() > 3200 {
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
            let parts: Vec<String> = KEEP
                .iter()
                .filter_map(|k| self.jar.get(k).filter(|v| !v.is_empty()).map(|v| format!("{}={}", k, v)))
                .collect();
            if !parts.is_empty() {
                let compact = parts.join("; ");
                return compact;
            }
        }
        full
    }

    pub fn new(state_dir: PathBuf, refresh_device: bool) -> Result<Self, String> {
        Self::new_with_jar(state_dir, refresh_device, crate::login::CookieJar::new())
    }

    pub fn new_with_jar(state_dir: PathBuf, refresh_device: bool, jar: crate::login::CookieJar) -> Result<Self, String> {
        let http = Http::new_with_jar(jar.clone())?;
        let mut st = FeedState {
            http,
            signer: Signer::new(),
            rng: Rng::new(),
            ttwid: String::new(),
            ttwid_from_cache: false,
            jar,
            login_uid: String::new(),
            uifid: String::new(),
            fp: String::new(),
            ms_token: String::new(),
            webid: String::new(),
            globalwid: String::new(),
            state_dir,
            self_sec_uid: String::new(),
            guard: None,
            search_sid: String::new(),
            search_sid_kw: String::new(),
            log: Vec::new(),
            csrf_cache: None,
            im_net_tx: None,
            im_user_cache: HashMap::new(),
            im_user_cache_loaded: false,
        };
        st.reload_guard();
        st.webid = ensure_wid(&st.state_dir, "webid", &mut st.rng);
        st.globalwid = ensure_wid(&st.state_dir, "globalwid", &mut st.rng);
        if !refresh_device {
            if let Some(tw) = read_device(&st.state_dir) {
                st.ttwid = tw;
                st.ttwid_from_cache = true;
                return Ok(st);
            }
        }
        let tw = register_ttwid(&mut st.http)?;
        save_device(&st.state_dir, &tw);
        st.log.push("registered new anonymous ttwid".to_string());
        st.ttwid = tw;
        Ok(st)
    }

    /// 重新读取 guard.json（登录完成 / 同源 Profile 静默刷新后由评论 worker 调用）。
    pub fn reload_guard(&mut self) {
        self.guard = match crate::guard::load_guard(&self.state_dir) {
            Some(m) => match crate::guard::GuardSigner::from_material(&m) {
                Ok(s) => {
                    crate::logln!("[guard] signer loaded (ecdh key ready)");
                    Some(s)
                }
                Err(e) => {
                    crate::logln!("[guard] invalid material: {}", e);
                    None
                }
            },
            None => None,
        };
    }

    fn refresh_device(&mut self) -> Result<(), String> {
        let _ = fs::remove_file(self.state_dir.join("device.json"));
        let tw = register_ttwid(&mut self.http)?;
        save_device(&self.state_dir, &tw);
        self.ttwid = tw;
        self.ttwid_from_cache = false;
        self.log.push("refreshed anonymous ttwid".to_string());
        Ok(())
    }

    /// Guest comment list (read-only). Returns the raw JSON reply on success; empty replies /
    /// verification headers are reported as Err so the caller can hide the comment entry.
    pub fn fetch_comments(&mut self, aweme_id: &str, cursor: u64, count: u32) -> Result<Value, String> {
        self.fetch_comment_list(aweme_id, cursor, count, None)
    }

    pub fn fetch_replies(&mut self, aweme_id: &str, comment_id: &str, cursor: u64, count: u32) -> Result<Value, String> {
        self.fetch_comment_list(aweme_id, cursor, count, Some(comment_id))
    }

    /// Bullet-comment (弹幕) list for a video: `/aweme/v1/web/danmaku/list/` (read-only, guest OK).
    /// Returns `(offset_ms, text)` pairs sorted by playback time. Empty list = video has no danmaku.
    pub fn fetch_danmaku_list(&mut self, aweme_id: &str) -> Result<Vec<(u64, String)>, String> {
        let mut out: Vec<(u64, String)> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut seen_pairs: HashSet<(u64, String)> = HashSet::new();
        let mut offset: u64 = 0;
        let mut last_err = String::new();
        for page in 0..8 {
            let extra = format!("item_id={id}&aweme_id={id}&offset={off}&count=50", id = aweme_id, off = offset);
            match self.get_json_signed("/aweme/v1/web/danmaku/list/", &extra, "https://www.douyin.com/") {
                Ok(v) => {
                    let list = v.get("danmaku_list").and_then(|x| x.as_array()).cloned().unwrap_or_default();
                    append_danmaku_page(&list, &mut seen_ids, &mut seen_pairs, &mut out);
                    let more = v.get("has_more").and_then(|x| x.as_bool()).unwrap_or(false)
                        || v.get("has_more").and_then(|x| x.as_i64()).map(|n| n != 0).unwrap_or(false);
                    if list.is_empty() || !more {
                        break;
                    }
                    offset += list.len() as u64;
                }
                Err(e) => {
                    last_err = e;
                    if page == 0 {
                        std::thread::sleep(Duration::from_millis(150));
                        continue;
                    }
                    break;
                }
            }
        }
        if out.is_empty() && !last_err.is_empty() {
            return Err(last_err);
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn fetch_comment_list(&mut self, aweme_id: &str, cursor: u64, count: u32, reply_cid: Option<&str>) -> Result<Value, String> {
        if let Some(cid) = reply_cid {
            return self.fetch_replies_guarded(aweme_id, cid, cursor, count);
        }
        let mut last_err = String::new();
        let endpoint = "/aweme/v1/web/comment/list/";
        let variants = 3;
        for variant in 0..variants {
            self.sync_from_jar();
            let attempt = variant;
            let query = build_comment_query_v(&mut self.signer, &mut self.rng, aweme_id, cursor, count, reply_cid, variant as u32, &self.fp.clone(), &self.ms_token.clone());
            let url = format!("{}{}?{}", FEED_HOST, endpoint, query);
            let cookie = self.cookie_header();
            let uifid = self.uifid.clone();
            let mut headers: Vec<(&str, &str)> = vec![("User-Agent", UA), ("Referer", "https://www.douyin.com/"), ("Cookie", cookie.as_str())];
            // Gateways treat requests without uifid/x-tt-argus as anonymous even when the
            // Cookie header carries a session; the official web client sends both.
            if !uifid.is_empty() {
                headers.push(("uifid", uifid.as_str()));
                headers.push(("x-tt-argus", "1"));
            }
            match self.http.get(&url, &headers) {
                Ok((status, resp)) => {
                    let verify_hdr = resp.header("x-vc-bdturing-parameters").map(|s| s.to_string());
                    let body = resp.into_string().unwrap_or_default();
                    if status == 200 && verify_hdr.is_none() && !body.is_empty() {
                        match serde_json::from_str::<Value>(&body) {
                            Ok(v) => {
                                let code = v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
                                if code == 0 {
                                    return Ok(v);
                                }
                                last_err = format!("comments attempt {}: status_code={} body={}", attempt + 1, code, body.chars().take(160).collect::<String>());
                            }
                            Err(e) => {
                                last_err = format!("comments attempt {}: bad JSON ({}) body={}", attempt + 1, e, body.chars().take(160).collect::<String>());
                            }
                        }
                    } else if status == 200 && verify_hdr.is_some() {
                        last_err = format!("comments attempt {}: verify required", attempt + 1);
                    } else if status == 200 && body.is_empty() {
                        last_err = format!("comments attempt {}: empty 200 reply (signature refused)", attempt + 1);
                    } else {
                        last_err = format!("comments attempt {}: HTTP {} body={}", attempt + 1, status, body.chars().take(160).collect::<String>());
                    }
                }
                Err(e) => last_err = format!("comments attempt {}: {}", attempt + 1, e),
            }
            self.log.push(last_err.clone());
            if attempt + 1 < variants {
                // 仅签名/网关拒绝（403、空 200）才考虑刷新设备；业务 status_code!=0 或普通 5xx/超时绝不换设备。
                // 已登录态下永不重注册匿名 ttwid，避免改变登录会话绑定的设备身份。
                let sig_refused = last_err.contains("HTTP 403") || last_err.contains("empty 200");
                if sig_refused && reply_cid.is_none() {
                    if self.has_login() {
                        self.sync_from_jar();
                    } else {
                        let _ = self.refresh_device();
                    }
                }
                std::thread::sleep(Duration::from_millis(160 * (variant as u64 + 1)));
            }
        }
        Err(last_err)
    }

    /// 回复接口带 ticket-guard 头单次请求（不重试、不循环变体，降低延迟与风控噪音）。
    /// - 无 guard 素材：立即返回 ERR_REPLY_GUARD_MISSING，由 shell 启动同源 Profile 刷新；
    /// - 被验证/空 200：返回 ERR_REPLY_VERIFY，由 shell 刷新后只重试一次。
    /// Reply list with ticket-guard headers. Retries once on transient transport / 5xx failures
    /// (fresh timestamp and query signature per attempt); verify challenges return immediately
    /// so the caller can fall back to the same-origin in-page fetch without wasted round trips.
    fn fetch_replies_guarded(&mut self, aweme_id: &str, comment_id: &str, cursor: u64, count: u32) -> Result<Value, String> {
        if self.guard.is_none() {
            return Err(format!("{}: no guard material", crate::guard::ERR_REPLY_GUARD_MISSING));
        }
        let path = "/aweme/v1/web/comment/list/reply/";
        let t0 = std::time::Instant::now();
        // 瞬时传输错误 / 5xx / 限流 429 自动快速重试一次（每次新 ts 与 ticket-guard 头重新生成），其余异常交给上层换通道。
        for attempt in 0..2u32 {
            self.sync_from_jar();
            let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
            let query = build_guard_reply_query(
                &mut self.signer,
                &mut self.rng,
                aweme_id,
                comment_id,
                cursor,
                count,
                &self.ms_token.clone(),
            );
            let url = format!("{}{}?{}", FEED_HOST, path, query);
            let cookie = self.cookie_header();
            let uifid = self.uifid.clone();
            let gh = self.guard.as_ref().unwrap().headers(path, ts);
            let mut headers: Vec<(&str, &str)> = vec![
                ("User-Agent", UA),
                ("Referer", "https://www.douyin.com/"),
                ("Cookie", cookie.as_str()),
                ("bd-ticket-guard-client-data", gh.client_data.as_str()),
                ("bd-ticket-guard-ree-public-key", gh.public_key.as_str()),
                ("bd-ticket-guard-version", "2"),
                ("bd-ticket-guard-web-version", "2"),
                ("bd-ticket-guard-web-sign-type", "1"),
            ];
            if !uifid.is_empty() {
                headers.push(("uifid", uifid.as_str()));
                headers.push(("x-tt-argus", "1"));
            }
            match self.http.get(&url, &headers) {
                Ok((status, resp)) => {
                    let verify_hdr = resp.header("x-vc-bdturing-parameters").is_some();
                    let body = resp.into_string().unwrap_or_default();
                    if status == 200 && !verify_hdr && !body.is_empty() {
                        match serde_json::from_str::<Value>(&body) {
                            Ok(v) => {
                                let code = v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
                                if code == 0 {
                                    crate::logln!(
                                        "[comments] reply guard ok cursor={} attempt={} ms={:.0}",
                                        cursor,
                                        attempt + 1,
                                        t0.elapsed().as_secs_f64() * 1000.0
                                    );
                                    return Ok(v);
                                }
                                let msg = format!("reply status_code={} body={}", code, body.chars().take(160).collect::<String>());
                                crate::logln!("[comments] reply guard rejected ms={:.0} {}", t0.elapsed().as_secs_f64() * 1000.0, msg);
                                if code == 8 || body.contains("bdturing") {
                                    return Err(format!("{}: {}", crate::guard::ERR_REPLY_VERIFY, msg));
                                }
                                return Err(msg);
                            }
                            Err(e) => {
                                let msg = format!("reply bad JSON ({}): {}", e, body.chars().take(120).collect::<String>());
                                crate::logln!("[comments] reply guard {}", msg);
                                return Err(msg);
                            }
                        }
                    }
                    let reason = if status == 200 && verify_hdr {
                        "verify header"
                    } else if status == 200 && body.is_empty() {
                        "empty 200 (ticket or signature stale)"
                    } else {
                        "non-200/verify"
                    };
                    crate::logln!(
                        "[comments] reply guard challenged status={} verify_hdr={} empty={} attempt={} reason={} ms={:.0}",
                        status, verify_hdr, body.is_empty(), attempt + 1, reason, t0.elapsed().as_secs_f64() * 1000.0
                    );
                    if (status == 429 || status >= 500) && attempt == 0 {
                        std::thread::sleep(Duration::from_millis(120));
                        continue;
                    }
                    return Err(format!("{}: {} status={}", crate::guard::ERR_REPLY_VERIFY, reason, status));
                }
                Err(e) => {
                    crate::logln!("[comments] reply transport error attempt={} err={}", attempt + 1, e);
                    if attempt == 0 {
                        std::thread::sleep(Duration::from_millis(120));
                        continue;
                    }
                    return Err(format!("reply request failed: {}", e));
                }
            }
        }
        Err("reply unreachable".into())
    }

    /// One feed page with 403/empty/status retry: refresh ttwid once + fresh msToken/verifyFp/a_bogus.
    pub fn fetch_page(&mut self, refresh_index: u64) -> Result<Value, String> {
        let mut last_err = String::new();
        for attempt in 0..3 {
            self.sync_from_jar();
            let t_attempt = std::time::Instant::now();
            let fp = self.fp.clone();
            let ms = self.ms_token.clone();
            let uifid = self.uifid.clone();
            let webid = self.webid.clone();
            let globalwid = self.globalwid.clone();
            let mut query = build_feed_query(
                &mut self.signer, &mut self.rng, refresh_index, &fp, &ms, &globalwid, &webid, &uifid,
            );
            // tab/feed is on the SDK's webSign protected list (DTK protection.py); when the
            // session has a uifid the query gets timestamp + x-secsdk-web-signature appended.
            let ws = self.apply_websign(&mut query, FEED_PATH);
            let sign_ms = t_attempt.elapsed().as_secs_f64() * 1000.0;
            let t_http = std::time::Instant::now();
            let url = format!("{}{}?{}", FEED_HOST, FEED_PATH, query);
            let cookie = self.cookie_header();
            // Matches the official WebView2 request: session identity travels as the `uifid`
            // query parameter (not an `x-tt-argus` header), and uifid/verifyFp/fp/timestamp sit
            // after a_bogus.
            let headers: Vec<(&str, &str)> = vec![
                ("User-Agent", UA),
                ("Referer", "https://www.douyin.com/?recommend=1"),
                ("Accept", "*/*"),
                ("Cookie", cookie.as_str()),
            ];
            match self.http.get(&url, &headers) {
                Ok((status, resp)) => {
                    let verify_hdr = resp.header("x-vc-bdturing-parameters").map(|s| s.to_string());
                    let body = resp.into_string().unwrap_or_default();
                    if status == 200 && verify_hdr.is_none() && !body.is_empty() {
                        match serde_json::from_str::<Value>(&body) {
                            Ok(v) => {
                                let code = v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
                                if code == 0 {
                                    if self.has_login() {
                                        crate::logln!(
                                            "[feed] page {} session_cookie=1 uifid_hdr={} jar_cookies={}",
                                            refresh_index,
                                            !self.uifid.is_empty() as u8,
                                            self.jar.snapshot().len()
                                        );
                                    }
                                    // Douyin sometimes returns JSONP-ish/empty; status 0 with aweme_list or empty.
                                    if attempt > 0 || t_attempt.elapsed().as_millis() > 300 {
                                        crate::logln!("[feed] page {} ok attempt={} sign_ms={:.1} http_ms={:.1}",
                                            refresh_index, attempt + 1, sign_ms,
                                            t_http.elapsed().as_secs_f64() * 1000.0);
                                    }
                                    return Ok(v);
                                }
                                last_err = format!("page {} attempt {}: status_code={} body={}", refresh_index, attempt + 1, code, body.chars().take(200).collect::<String>());
                            }
                            Err(e) => {
                                last_err = format!("page {} attempt {}: bad JSON ({}) body={}", refresh_index, attempt + 1, e, body.chars().take(160).collect::<String>());
                            }
                        }
                    } else if status == 200 && verify_hdr.is_some() {
                        last_err = format!("page {} attempt {}: verify required header={:?}", refresh_index, attempt + 1, verify_hdr);
                    } else if status == 200 && body.is_empty() {
                        last_err = format!("page {} attempt {}: empty 200 reply (signature/device refused)", refresh_index, attempt + 1);
                    } else {
                        if status == 403 && ws.is_some() {
                            crate::logln!("{}", ws_log_403(FEED_PATH, &body));
                        }
                        last_err = format!("page {} attempt {}: HTTP {} body={}", refresh_index, attempt + 1, status, body.chars().take(200).collect::<String>());
                    }
                }
                Err(e) => {
                    last_err = format!("page {} attempt {}: {}", refresh_index, attempt + 1, e);
                }
            }
            crate::logln!("[feed] page {} attempt={} FAIL sign_ms={:.1} http_ms={:.1} err={}",
                refresh_index, attempt + 1, sign_ms,
                t_http.elapsed().as_secs_f64() * 1000.0, last_err);
            self.log.push(last_err.clone());
            if attempt < 2 {
                // 只在签名/空响应拒绝且未登录时重注册匿名 ttwid；登录态改从共享 jar 同步新 Cookie，避免污染会话设备绑定。
                let sig_refused = last_err.contains("HTTP 403") || last_err.contains("empty 200");
                if sig_refused && !self.has_login() {
                    if let Err(e) = self.refresh_device() {
                        self.log.push(format!("device refresh failed: {}", e));
                    }
                } else {
                    self.sync_from_jar();
                }
                std::thread::sleep(Duration::from_millis(200 + 250 * (attempt as u64)));
            }
        }
        Err(last_err)
    }

    // ---------------------------------------------------------------- multi-source feeds & actions

    /// Append `x-secsdk-web-signature` to a fully built query (everything before the signature).
    /// The returned query must be sent verbatim (no second encoding): the same re-serialized
    /// bytes are hashed and sent. Without uifid the query is left untouched and logged.
    fn apply_websign(&self, query: &mut String, path: &str) -> Option<crate::websign::WebSign> {
        if self.uifid.is_empty() {
            crate::logln!("{}", ws_log_skipped(path));
            return None;
        }
        let ts = crate::websign::now_s();
        match crate::websign::sign_query(query, &self.uifid, ts) {
            Some(ws) => {
                crate::logln!(
                    "{}",
                    ws_log_signed(path, self.uifid.len(), &ws.timestamp, &ws.signature)
                );
                *query = ws.query.clone();
                Some(ws)
            }
            None => {
                crate::logln!("{}", ws_log_skipped(path));
                None
            }
        }
    }

    /// Raw GET through the shared signed_query chain (+ websign): returns (HTTP status, body, signed).
    fn signed_get_raw(&mut self, path: &str, extra: &str, referer: &str) -> Result<(u16, String, bool), String> {
        self.signed_get_raw_uifid(path, extra, referer, true)
    }

    /// use_uifid=false 时真正不发送 uifid header / x-tt-argus，也不把 uifid 放进 websign：
    /// 必须在外层 sync_from_jar 之后临时 take 掉 self.uifid，并调用不做 sync_from_jar 的 inner，
    /// 否则 inner 第一行 sync_from_jar 会立刻把 uifid 从 cookie jar 填回来（旧版「去 uifid」假回退根因）。
    fn signed_get_raw_uifid(&mut self, path: &str, extra: &str, referer: &str, use_uifid: bool) -> Result<(u16, String, bool), String> {
        self.sync_from_jar();
        let saved = if use_uifid { String::new() } else { std::mem::take(&mut self.uifid) };
        let res = self.signed_get_raw_inner(path, extra, referer);
        if !use_uifid && !saved.is_empty() {
            self.uifid = saved;
        }
        res
    }

    /// 搜索 uifid 变体顺序（纯函数）：有 uifid 时首发必须带 uifid（true），失败再去 uifid（false）。
    pub fn search_uifid_variants(has_uifid: bool) -> Vec<bool> {
        if has_uifid { vec![true, false] } else { vec![false] }
    }

    /// 搜索专用轻量请求：仅传输层错误原地重试一次（可被新搜索取消令牌打断）；
    /// 业务拒绝或 HTTP 403/空 200 立即返回，交给外层 uifid variant 决策，杜绝 2×2 串行慢请求放大。
    fn get_json_signed_search(&mut self, path: &str, extra: &str, referer: &str, use_uifid: bool, cancel: Option<&std::sync::atomic::AtomicBool>) -> Result<Value, String> {
        let is_cancelled = || cancel.map(|c| c.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(false);
        let mut last_err = String::new();
        for attempt in 0..2u32 {
            if is_cancelled() {
                return Err("搜索已取消（新搜索已发起）".into());
            }
            match self.signed_get_raw_uifid(path, extra, referer, use_uifid) {
                Ok((status, body, _)) => {
                    if status == 200 && !body.trim().is_empty() {
                        // parse_list_json 非 0 status_code（2483/风控/业务空结果码）均为确定性结果，原地重试无意义。
                        return parse_list_json(path, status, &body);
                    }
                    if status == 403 {
                        self.invalidate_csrf();
                    }
                    let short: String = body.chars().take(100).collect();
                    last_err = format!("search HTTP {} body={}", status, if short.is_empty() { "(empty)".into() } else { short });
                    return Err(last_err);
                }
                Err(e) => {
                    last_err = e;
                }
            }
            if attempt == 0 && !is_cancelled() {
                std::thread::sleep(Duration::from_millis(80));
            }
        }
        Err(last_err)
    }

    fn signed_get_raw_inner(&mut self, path: &str, extra: &str, referer: &str) -> Result<(u16, String, bool), String> {
        // Reference (同类开源实现 internal/dy/client.go): uifid travels as a header (with x-tt-argus),
        // never as a query parameter; the a_bogus signature covers only the real query + body.
        // (websign, when signed, adds uifid into the query itself as the SDK requires.)
        let fp = self.fp.clone();
        let ms = self.ms_token.clone();
        let mut query = signed_query(&mut self.signer, &mut self.rng, extra, "", &fp, &ms);
        let ws = self.apply_websign(&mut query, path);
        let url = format!("{}{}?{}", FEED_HOST, path, query);
        let cookie = self.cookie_header();
        let uifid = self.uifid.clone();
        let mut headers: Vec<(&str, &str)> = vec![("User-Agent", UA), ("Referer", referer), ("Cookie", cookie.as_str())];
        if !uifid.is_empty() {
            headers.push(("uifid", uifid.as_str()));
            // ArgusSecurityPlugin gateway: with uifid present the gateway requires the
            // x-tt-argus marker header (reference: 同类开源实现 internal/dy/client.go); without it
            // user-content endpoints (aweme/post, aweme/favorite, listcollection) answer 403
            // "Blocked by ArgusSecurityPlugin Signature Not Found".
            headers.push(("x-tt-argus", "1"));
        }
        let (status, resp) = self.http.get(&url, &headers)?;
        let body = resp.into_string().unwrap_or_default();
        if status == 403 && ws.is_some() {
            crate::logln!("{}", ws_log_403(path, &body));
        }
        Ok((status, body, ws.is_some()))
    }

    fn get_json_signed(&mut self, path: &str, extra: &str, referer: &str) -> Result<Value, String> {
        // 对传输错误、403/408/429/5xx、空 200（签名被拒）和非 JSON 网关页做最多 3 次有退避重试；
        // 合法 JSON 的业务拒绝（如 2096 隐私限制、参数错误）直接交给 parse_list_json 精确返回，不盲重试。
        let mut last_err = String::new();
        for attempt in 0..3u32 {
            match self.signed_get_raw(path, extra, referer) {
                Ok((status, body, _)) => {
                    if status == 200 && !body.trim().is_empty() {
                        if serde_json::from_str::<Value>(&body).is_ok() {
                            return parse_list_json(path, status, &body);
                        }
                        last_err = format!("{} bad JSON body={}", path, body.chars().take(80).collect::<String>());
                    } else if status == 403 || status == 408 || status == 429 || status >= 500 || (status == 200 && body.trim().is_empty()) {
                        if status == 403 {
                            self.invalidate_csrf();
                        }
                        last_err = if status == 200 {
                            format!("{} empty 200 (signature refused)", path)
                        } else {
                            let short: String = body.chars().take(120).collect();
                            format!("{} HTTP {} body={}", path, status, if short.is_empty() { "(empty)".into() } else { short })
                        };
                    } else {
                        return parse_list_json(path, status, &body);
                    }
                }
                Err(e) => {
                    last_err = e;
                }
            }
            if attempt < 2 {
                self.sync_from_jar();
                std::thread::sleep(Duration::from_millis(150 + 200 * (attempt as u64)));
            }
        }
        Err(last_err)
    }

    /// v1.0.69 项1：CSRF token 会话内缓存 + 复用共享 direct Agent。
    /// 旧版每次签名 POST 前都新建 Agent 发 HEAD 取 token（每次完整 DNS+TLS 握手）；
    /// 现缓存 token（cookie_rev 守卫 + TTL），命中即返回，未命中才用共享暖连接取一次。
    fn csrf_token(&mut self) -> Option<String> {
        self.sync_from_jar();
        let key = csrf_auth_key(&self.jar);
        if let Some(c) = &self.csrf_cache {
            if c.valid(&key) {
                return Some(c.token.clone());
            }
        }
        if let Ok(g) = shared_csrf_cache().lock() {
            if let Some(e) = g.get(&key) {
                if let Some(t) = &e.token {
                    if e.at.elapsed() < CSRF_TTL {
                        let t = t.clone();
                        self.csrf_cache = Some(CsrfCache { token: t.clone(), at: Instant::now(), key: key.clone() });
                        return Some(t);
                    }
                } else if e.at.elapsed() < CSRF_FAIL_TTL {
                    // 短时失败冷却：避免多 worker 在异常期同时重打 HEAD 接口。
                    return None;
                }
            }
        }
        let cookie = self.cookie_header();
        // 走统一 Http::head（支持共享连接池、Set-Cookie 回灌、代理回退），且非 200 响应也尝试读 x-ware-csrf-token。
        let headers: Vec<(&str, &str)> = vec![
            ("User-Agent", UA),
            ("Referer", "https://www.douyin.com/"),
            ("Cookie", cookie.as_str()),
            ("x-secsdk-csrf-request", "1"),
            ("x-secsdk-csrf-version", "1.2.22"),
            ("Accept", "*/*"),
        ];
        let fetched: Option<String> = match self.http.head("https://www.douyin.com/service/2/abtest_config/", &headers) {
            Ok((_status, resp)) => {
                let raw = resp.header("x-ware-csrf-token").map(|s| s.to_string());
                raw.as_deref().and_then(parse_ware_csrf_token)
            }
            Err(e) => {
                crate::logln!("[net] csrf fetch transport err={}", e.chars().take(120).collect::<String>());
                None
            }
        };
        if let Ok(mut g) = shared_csrf_cache().lock() {
            g.retain(|_, e| e.at.elapsed() < CSRF_TTL);
            g.insert(key.clone(), SharedCsrfEntry { token: fetched.clone(), at: Instant::now() });
        }
        if let Some(t) = &fetched {
            crate::logln!("[net] csrf fetch shared-ok len={}", t.len());
            self.csrf_cache = Some(CsrfCache {
                token: t.clone(),
                at: Instant::now(),
                key,
            });
        } else {
            self.csrf_cache = None;
        }
        fetched
    }

    /// POST 收到 403 时失效 CSRF 缓存（含跨 worker 共享缓存），下次强制重新取 token。
    fn invalidate_csrf(&mut self) {
        self.csrf_cache = None;
        let key = csrf_auth_key(&self.jar);
        if let Ok(mut g) = shared_csrf_cache().lock() {
            g.remove(&key);
        }
    }

    /// v1.0.69 项2/4：启动预热——同步 jar 字段并后台预连接/DNS 暖机（与 UI 初始化并发）。
    pub fn warm_start(&mut self) {
        self.sync_from_jar();
        self.http.preconnect_background();
    }

    /// Raw POST through signed_query (+ websign, which covers the query alone; the body is
    /// not part of the x-secsdk-web-signature preimage). Returns (HTTP status, body, signed).
    fn post_signed_raw(&mut self, path: &str, extra: &str, body: &str, referer: &str) -> Result<(u16, String, bool), String> {
        self.sync_from_jar();
        let fp = self.fp.clone();
        let ms = self.ms_token.clone();
        let mut query = signed_query(&mut self.signer, &mut self.rng, extra, body, &fp, &ms);
        let ws = self.apply_websign(&mut query, path);
        let host = if path.contains("commit/follow/user") || path.contains("im/user/info") || path.contains("aweme/listcollection") { FEED_HOST } else { "https://www-hj.douyin.com" };
        let url = format!("{}{}?{}", host, path, query);
        if self.guard.is_none() {
            self.reload_guard();
        }
        let cookie = self.cookie_header();
        let csrf = self.csrf_token();
        let uifid = self.uifid.clone();
        let ts_guard = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let gh_head = self.guard.as_ref().map(|g| g.headers(path, ts_guard));
        let mut headers: Vec<(&str, &str)> = vec![
            ("User-Agent", UA),
            ("Referer", referer),
            ("Origin", "https://www.douyin.com"),
            ("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8"),
            ("Accept", "application/json, text/plain, */*"),
            ("Cookie", cookie.as_str()),
        ];
        if !uifid.is_empty() {
            headers.push(("uifid", uifid.as_str()));
            headers.push(("x-tt-argus", "1"));
        }
        if let Some(gh) = gh_head.as_ref() {
            headers.push(("bd-ticket-guard-client-data", gh.client_data.as_str()));
            headers.push(("bd-ticket-guard-ree-public-key", gh.public_key.as_str()));
            headers.push(("bd-ticket-guard-version", "2"));
            headers.push(("bd-ticket-guard-web-version", "2"));
            headers.push(("bd-ticket-guard-web-sign-type", "1"));
        }
        if let Some(t) = csrf.as_deref() {
            headers.push(("x-secsdk-csrf-token", t));
        }
        let (status, resp) = self.http.post_form(&url, &headers, body)?;
        let text = resp.into_string().unwrap_or_default();
        if status == 403 {
            self.invalidate_csrf();
            if ws.is_some() {
                crate::logln!("{}", ws_log_403(path, &text));
            }
        }
        Ok((status, text, ws.is_some()))
    }

    fn post_json_signed(&mut self, path: &str, extra: &str, body: &str, referer: &str) -> Result<Value, String> {
        // 注意：此函数体参数均为 form 编码（listcollection / im/user/info / module feed / familiar feed），
        // 这些读型 POST 幂等可安全重试传输错误、403/408/429/5xx 与空 200。
        let mut last_err = String::new();
        for attempt in 0..3u32 {
            match self.post_signed_raw(path, extra, body, referer) {
                Ok((status, text, _)) => {
                    if status == 200 && !text.trim().is_empty() {
                        if serde_json::from_str::<Value>(&text).is_ok() {
                            return parse_list_json(path, status, &text);
                        }
                        last_err = format!("{} bad JSON", path);
                    } else if status == 403 || status == 408 || status == 429 || status >= 500 || (status == 200 && text.trim().is_empty()) {
                        last_err = if status == 200 {
                            format!("{} empty 200 (signature refused)", path)
                        } else {
                            let short: String = text.chars().take(160).collect();
                            format!("{} HTTP {} body={}", path, status, if short.is_empty() { "(empty)".into() } else { short })
                        };
                    } else {
                        return parse_list_json(path, status, &text);
                    }
                }
                Err(e) => last_err = e,
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(180 + 220 * (attempt as u64)));
            }
        }
        Err(last_err)
    }

    /// Write endpoints (digg / collect / follow / dislike / comment publish): the official page
    /// posts them with the shorter write base query (version_code=170400 / 17.4.0), same as the
    /// reference page-side fetch; uifid + x-tt-argus go in headers.
    fn post_write_signed(&mut self, path: &str, extra: &str, body: &str, referer: &str) -> Result<Value, String> {
        // 原生兜底写通道：评论发布只在 403（网关明确拒绝）时重试一次新 CSRF，绝不重试业务响应以免重复评论。
        let allow_net_retry = !path.contains("comment/publish");
        self.post_write_signed_opts(
            path,
            extra,
            body,
            referer,
            "application/x-www-form-urlencoded; charset=UTF-8",
            allow_net_retry,
        )
    }

    fn post_write_signed_opts(
        &mut self,
        path: &str,
        extra: &str,
        body: &str,
        referer: &str,
        content_type: &str,
        allow_net_retry: bool,
    ) -> Result<Value, String> {
        self.sync_from_jar();
        if self.guard.is_none() {
            self.reload_guard();
        }
        let host = if path.contains("commit/follow/user") || path.contains("watchlater") { FEED_HOST } else { "https://www-hj.douyin.com" };
        let mut last_err = String::new();
        let max_tries = if allow_net_retry { 3 } else { 2 };
        for attempt in 0..max_tries {
            self.sync_from_jar();
            let fp = if self.fp.is_empty() { random_fp(&mut self.rng) } else { self.fp.clone() };
            let ms = if self.ms_token.is_empty() { rand_string(&mut self.rng, 107, TOKEN) } else { self.ms_token.clone() };
            // 用官方写指纹 WEB_BASE_QUERY，verifyFp/fp 在 a_bogus 前；不预塞 uifid，改由 apply_websign
            // 在签名后统一追加唯一的 uifid/timestamp/x-secsdk-web-signature，消除旧版 query 双 uifid 冲突。
            let mut query = signed_query_base(&mut self.signer, &mut self.rng, WEB_BASE_QUERY, extra, body, &fp, &ms);
            self.apply_websign(&mut query, path);
            let url = format!("{}{}?{}", host, path, query);
            let cookie = self.cookie_header();
            let csrf = self.csrf_token();
            let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
            let gh_head = self.guard.as_ref().map(|g| g.headers(path, ts));
            let uifid = self.uifid.clone();
            let mut headers: Vec<(&str, &str)> = vec![
                ("User-Agent", UA),
                ("Referer", referer),
                ("Origin", "https://www.douyin.com"),
                ("Content-Type", content_type),
                ("Accept", "application/json, text/plain, */*"),
                ("Cookie", cookie.as_str()),
            ];
            if !uifid.is_empty() {
                headers.push(("uifid", uifid.as_str()));
                headers.push(("x-tt-argus", "1"));
            }
            if let Some(gh) = gh_head.as_ref() {
                headers.push(("bd-ticket-guard-client-data", gh.client_data.as_str()));
                headers.push(("bd-ticket-guard-ree-public-key", gh.public_key.as_str()));
                headers.push(("bd-ticket-guard-version", "2"));
                headers.push(("bd-ticket-guard-web-version", "2"));
                headers.push(("bd-ticket-guard-web-sign-type", "1"));
            }
            if let Some(t) = csrf.as_deref() {
                headers.push(("x-secsdk-csrf-token", t));
            }
            let (retryable, msg) = match self.http.post_form(&url, &headers, body) {
                Ok((status, resp)) => {
                    let text = resp.into_string().unwrap_or_default();
                    if status == 200 && !text.trim().is_empty() {
                        match serde_json::from_str::<Value>(&text) {
                            Ok(v) => {
                                let code = crate::write_queue::json_i64(&v, "status_code");
                                let msg_txt = v.get("status_msg").or_else(|| v.get("statusMsg")).and_then(|x| x.as_str()).unwrap_or("");
                                if code == Some(0) {
                                    return Ok(v);
                                }
                                match code {
                                    None => (allow_net_retry, format!("{} missing status_code", path)),
                                    Some(8) => return Err(format!("{} 用户未登录 status_code=8 msg={}", path, msg_txt)),
                                    Some(4) => return Err(format!("{} 需要安全验证 status_code=4 msg={}", path, msg_txt)),
                                    Some(c) => {
                                        let msg = if c == 5 {
                                            format!("{} status_code={} msg={} (param)", path, c, msg_txt)
                                        } else {
                                            format!("{} status_code={} msg={}", path, c, msg_txt)
                                        };
                                        // 同类开源实现 sendResult 对非 8 业务码重试：digg/collect 等目标态幂等接口（allow_net_retry=true）
                                        // 遇到非零业务码最多重试 3 次；参数错误(5)与不可盲重试写接口直接返回。
                                        (allow_net_retry && c != 5, msg)
                                    }
                                }
                            }
                            Err(e) => (allow_net_retry, format!("{} bad JSON: {}", path, e)),
                        }
                    } else {
                        let can = status == 403 || (allow_net_retry && (status == 408 || status == 429 || status >= 500 || (status == 200 && text.trim().is_empty())));
                        let short: String = text.chars().take(160).collect();
                        let msg = if status == 200 && text.trim().is_empty() {
                            format!("{} empty 200 (signature refused)", path)
                        } else {
                            format!("{} HTTP {} body={}", path, status, if short.is_empty() { "(empty)".into() } else { short })
                        };
                        (can, msg)
                    }
                }
                // 传输层错误对目标态幂等写接口可重试（digg type / collect action 都是设目标态而非累加）。
                Err(e) => (allow_net_retry, e),
            };
            if !retryable {
                return Err(msg);
            }
            last_err = msg;
            if last_err.contains("HTTP 403") {
                self.invalidate_csrf();
            }
            if attempt + 1 < max_tries {
                crate::logln!("[write] native attempt={} retry err={}", attempt + 1, last_err.chars().take(120).collect::<String>());
                std::thread::sleep(Duration::from_millis(220 + 280 * (attempt as u64)));
            }
        }
        Err(last_err)
    }

    /// Related videos for the current clip (`GET /aweme/v1/web/aweme/related/`).
    pub fn fetch_related(&mut self, aweme_id: &str) -> Result<Vec<Value>, String> {
        let extra = format!(
            "aweme_id={}&count=20&filterGids=&awemePcRecRawData=%7B%7D&sub_channel_id=0&refresh_index=1",
            query_escape(aweme_id)
        );
        let referer = format!("https://www.douyin.com/video/{}", aweme_id);
        let v = self.get_json_signed("/aweme/v1/web/aweme/related/", &extra, &referer)?;
        // P1-3：与作者作品/合集一样，把接口原始 aweme 规范化为客户端播放/卡片结构。
        Ok(parse_aweme_list(&v).iter().filter_map(parse_aweme).collect())
    }

    /// v1.0.85 U10：视频弹幕真实发送（`POST /aweme/v1/web/danmaku/post_v2/`，query 参数 + 空 form body）。
    pub fn send_danmaku_v2(&mut self, aweme_id: &str, uid: &str, offset_ms: u64, text: &str) -> Result<Value, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        if aweme_id.is_empty() {
            return Err("缺少视频 ID".into());
        }
        let txt = text.trim();
        if txt.is_empty() {
            return Err("弹幕内容为空".into());
        }
        if txt.chars().count() > 100 {
            return Err("弹幕过长（最多 100 字）".into());
        }
        let extra = format!(
            "item_id={}&offset_time={}&text={}&user_id={}&enter_from=video_detail&previous_page=video_detail",
            query_escape(aweme_id),
            offset_ms,
            query_escape(txt),
            query_escape(uid)
        );
        let referer = format!("https://www.douyin.com/video/{}", aweme_id);
        self.post_write_signed("/aweme/v1/web/danmaku/post_v2/", &extra, "", &referer)
    }

    /// Add a video to the signed-in account's 稍后再看 list
    /// (`POST /aweme/v1/web/watchlater/upsert/`). Body shape follows the web client
    /// (`item_to_playinfo` + `action_type:1`, signed as-is, trailing colon included).
    pub fn watch_later_add(&mut self, aweme_id: &str) -> Result<Value, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        if aweme_id.is_empty() {
            return Err("watchlater missing aweme_id".into());
        }
        let body = serde_json::json!({
            "item_to_playinfo": { aweme_id: { "play_duration": 0, "loop_status": 0 } },
            "action_type": 1
        })
        .to_string();
        let referer = format!("https://www.douyin.com/video/{}", aweme_id);
        self.post_write_signed_opts(
            "/aweme/v1/web/watchlater/upsert/",
            "",
            &body,
            &referer,
            "application/json",
            true,
        )
    }

    /// Write one watched video into the account's Douyin watch history
    /// (`POST /aweme/v1/web/history/write/`, form body). The web client sends this once when
    /// a video enters the stage; `pre_item_id` chains the previous video and `pre_item_seen`
    /// records whether it was watched to completion. Only visible to the owner.
    pub fn report_history(&mut self, aweme_id: &str, author_id: &str, pre_item_id: &str, pre_item_seen: bool) -> Result<Value, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        if aweme_id.is_empty() || author_id.is_empty() {
            return Err("history/write missing aweme_id or author_id".into());
        }
        let mut body = format!("aweme_id={}&author_id={}", query_escape(aweme_id), query_escape(author_id));
        if !pre_item_id.is_empty() {
            body.push_str(&format!(
                "&pre_item_id={}&pre_item_seen={}",
                query_escape(pre_item_id),
                if pre_item_seen { 1 } else { 0 }
            ));
        }
        let referer = format!("https://www.douyin.com/video/{}", aweme_id);
        self.post_write_signed("/aweme/v1/web/history/write/", "", &body, &referer)
    }

    /// Persist the play position of a long video (`POST /aweme/v1/web/play/progress/`),
    /// form body in milliseconds; the web client calls it when leaving a >=3min video.
    pub fn report_play_progress(&mut self, aweme_id: &str, duration_ms: u64, progress_ms: u64) -> Result<Value, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        if aweme_id.is_empty() || duration_ms == 0 {
            return Err("play/progress missing item".into());
        }
        let body = format!(
            "item_id={}&item_duration={}&item_progress={}",
            query_escape(aweme_id),
            duration_ms,
            progress_ms.min(duration_ms)
        );
        let referer = format!("https://www.douyin.com/video/{}", aweme_id);
        self.post_write_signed("/aweme/v1/web/play/progress/", "", &body, &referer)
    }

    fn self_sec_uid(&mut self) -> Result<String, String> {
        if !self.self_sec_uid.is_empty() {
            return Ok(self.self_sec_uid.clone());
        }
        let v = self.get_json_signed("/aweme/v1/web/user/profile/self/", "", "https://www.douyin.com/")?;
        let sec = v.get("user").and_then(|u| u.get("sec_uid")).and_then(|x| x.as_str()).unwrap_or("").to_string();
        if sec.is_empty() {
            return Err("个人主页缺少 sec_uid".into());
        }
        self.self_sec_uid = sec.clone();
        Ok(sec)
    }

    /// 拉取当前登录用户完整资料（个人主页资料头：关注/粉丝/获赞/抖音号等）。
    pub fn fetch_self_profile(&mut self) -> Result<SelfProfile, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        let v = self.get_json_signed("/aweme/v1/web/user/profile/self/", "", "https://www.douyin.com/")?;
        let p = parse_self_profile(&v);
        if !p.sec_uid.is_empty() {
            self.self_sec_uid = p.sec_uid.clone();
        }
        if p.nickname.is_empty() && p.sec_uid.is_empty() {
            return Err("个人资料为空".into());
        }
        // 用户资料接口偶尔不返回获赞总数；用简短自述兜底说明当前值。
        Ok(p)
    }

    pub fn fetch_notices(&mut self, mark_read: bool) -> Result<Vec<NoticeEntry>, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        let q = format!(
            "is_new_notice=1&is_mark_read={}&notice_group=960&count=20&min_time=0&max_time=0",
            if mark_read { 1 } else { 0 }
        );
        let v = self.get_json_signed("/aweme/v1/web/notice/", &q, "https://www.douyin.com/")?;
        Ok(parse_notices(&v))
    }

    /// 发送 IM protobuf 请求并返回 HTTP 状态与原始响应体（只读探针与正式 IM 通道共用）。
    /// 优先交给 shell 的隐藏官方页在真实 Chrome 网络上下文（TLS 指纹 + 同源 Cookie/CORS）中代发；
    /// 隐藏页不可用或超时则回退原生 ureq（探针 CLI 与无登录态场景仍走这里）。
    fn im_post_raw(&mut self, path: &str, cmd: u64, body: &[u8]) -> Result<(u16, Vec<u8>), String> {
        self.sync_from_jar();
        let req = Self::build_im_envelope(cmd, body);
        let url = format!("https://imapi.douyin.com{}", path);
        if let Some(tx) = self.im_net_tx.clone() {
            let (reply_tx, reply_rx) = std::sync::mpsc::channel();
            if tx.send(ImNetJob { url: url.clone(), body: req.clone(), reply: reply_tx }).is_ok() {
                match reply_rx.recv_timeout(Duration::from_secs(14)) {
                    Ok(Ok((status, bytes))) => {
                        crate::logln!("[im-net] page post ok path={} http={} bytes={}", path, status, bytes.len());
                        return Ok((status, bytes));
                    }
                    Ok(Err(e)) => {
                        crate::logln!("[im-net] page post failed path={} err={}; fallback native", path, e.chars().take(100).collect::<String>());
                    }
                    Err(_) => {
                        crate::logln!("[im-net] page post timeout path={}; fallback native", path);
                    }
                }
            }
        }
        self.im_post_native_raw(path, &req)
    }

    /// 仅经隐藏官方页同源通道发送 IM 请求：隐藏页不可用、排队失败或超时都直接返回错误，
    /// 不回退原生 HTTP。用于已读上报等写操作，避免绕过页面网络上下文。
    fn im_post_page_only(&mut self, path: &str, req: &[u8]) -> Result<(u16, Vec<u8>), String> {
        self.sync_from_jar();
        let Some(tx) = self.im_net_tx.clone() else {
            return Err("官方隐藏页不可用".into());
        };
        let url = format!("https://imapi.douyin.com{}", path);
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        if tx.send(ImNetJob { url, body: req.to_vec(), reply: reply_tx }).is_err() {
            return Err("官方隐藏页不可用".into());
        }
        match reply_rx.recv_timeout(Duration::from_secs(14)) {
            Ok(Ok((status, bytes))) => {
                crate::logln!("[im-net] page request done path={} http={} bytes={}", path, status, bytes.len());
                Ok((status, bytes))
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err("隐藏页 IM 请求超时".into()),
        }
    }

    fn build_im_envelope(cmd: u64, body: &[u8]) -> Vec<u8> {
        Self::build_im_envelope_with_body_field(cmd, cmd, body)
    }

    /// 构造 IM 外层信封。绝大多数命令的 RequestBody 内层字段号等于命令号；
    /// 个别历史字段不同（如 mark_read：外层 cmd=2002，内层 RequestBody 字段=604）。
    fn build_im_envelope_with_body_field(cmd: u64, body_field: u64, body: &[u8]) -> Vec<u8> {
        let mut inner = Vec::new();
        pb_bytes(&mut inner, body_field, body);
        let mut req = Vec::new();
        pb_uint(&mut req, 1, cmd);
        pb_uint(&mut req, 2, 10001);
        pb_str(&mut req, 3, "0.1.8");
        pb_str(&mut req, 4, "");
        pb_uint(&mut req, 5, 3);
        pb_uint(&mut req, 6, 1);
        pb_str(&mut req, 7, "0d50935:feat/pc-im-group");
        pb_bytes(&mut req, 8, &inner);
        pb_str(&mut req, 9, "0");
        pb_str(&mut req, 11, "douyin_pc");
        pb_str(&mut req, 14, "360000");
        let browser_version = UA.strip_prefix("Mozilla/").unwrap_or(UA);
        for (k, v) in [
            ("session_aid", "6383"),
            ("session_did", "0"),
            ("app_name", "douyin_pc"),
            ("priority_region", "cn"),
            ("user_agent", UA),
            ("cookie_enabled", "true"),
            ("browser_language", "zh-CN"),
            ("browser_platform", "Win32"),
            ("browser_name", "Mozilla"),
            ("browser_version", browser_version),
            ("browser_online", "true"),
            ("screen_width", "1920"),
            ("screen_height", "1080"),
            ("referer", "https://www.douyin.com/"),
            ("timezone_name", "Asia/Shanghai"),
            ("deviceId", "0"),
            ("is-retry", "0"),
        ] {
            let mut kv = Vec::new();
            pb_str(&mut kv, 1, k);
            pb_str(&mut kv, 2, v);
            pb_bytes(&mut req, 15, &kv);
        }
        pb_uint(&mut req, 18, 1);
        pb_str(&mut req, 21, "douyin_web");
        pb_str(&mut req, 22, "web_sdk");
        req
    }

    /// 原生 ureq 通道（不经过隐藏页）：后台未读探测显式走这里，避免为空闲轮询拉起 WebView2。
    fn im_post_native_raw(&mut self, path: &str, req: &[u8]) -> Result<(u16, Vec<u8>), String> {
        let cookie = self.cookie_header();
        let url = format!("https://imapi.douyin.com{}", path);
        let headers = [
            ("Content-Type", "application/x-protobuf"),
            ("Accept", "application/x-protobuf"),
            ("User-Agent", UA),
            ("Referer", "https://www.douyin.com/"),
            ("Origin", "https://www.douyin.com"),
            ("Accept-Language", "zh-CN,zh;q=0.9"),
            ("Cookie", cookie.as_str()),
        ];
        let (status, resp) = self.http.post_bytes(&url, &headers, req)?;
        let mut bytes = Vec::new();
        resp.into_reader().read_to_end(&mut bytes).map_err(|e| format!("{} read: {}", path, e))?;
        Ok((status, bytes))
    }

    /// 从 imapi 响应信封中取出 cmd 对应的 body 原始字节。
    fn im_unwrap_response(cmd: u64, status: u16, bytes: &[u8], path: &str) -> Result<Vec<u8>, String> {
        if status == 401 {
            return Err("请先登录".into());
        }
        if status != 200 {
            return Err(format!("{} HTTP {}", path, status));
        }
        let fs = pb_fields(bytes)?;
        let mut env_cmd = 0u64;
        let mut status_code = 0u64;
        let mut status_msg = String::new();
        let mut inner_found: Option<Vec<u8>> = None;
        for f in &fs {
            match f.n {
                1 => env_cmd = f.v,
                3 => status_code = f.v,
                4 => status_msg = String::from_utf8_lossy(&f.raw).to_string(),
                6 => {
                    if let Ok(inner) = pb_fields(&f.raw) {
                        for g in inner {
                            if g.n == cmd {
                                inner_found = Some(g.raw);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if status_code != 0 {
            return Err(format!("{} status {} {}", path, status_code, status_msg));
        }
        if let Some(b) = inner_found {
            return Ok(b);
        }
        if env_cmd > 0 && (status_msg.is_empty() || status_msg.eq_ignore_ascii_case("OK")) {
            return Ok(Vec::new());
        }
        Err(format!("{} status {} {}", path, status_code, status_msg))
    }

    fn im_call(&mut self, path: &str, cmd: u64, body: &[u8]) -> Result<Vec<u8>, String> {
        let (status, bytes) = self.im_post_raw(path, cmd, body)?;
        Self::im_unwrap_response(cmd, status, &bytes, path)
    }

    /// 私信昵称/头像查询（`/aweme/v1/web/im/user/info/`）。带内存 + 磁盘缓存：
    /// 24 小时内查过的 sec_uid 直接复用，没有缺失时完全不发网络请求，这是会话列表/打开聊天提速的关键。
    fn im_users(&mut self, sec_uids: &[String]) -> HashMap<String, (String, String)> {
        let mut out = HashMap::new();
        if sec_uids.is_empty() {
            return out;
        }
        if !self.im_user_cache_loaded {
            self.im_user_cache_loaded = true;
            self.im_user_cache = load_im_users_cache(&self.state_dir);
        }
        let now = now_unix_s();
        let mut ids: Vec<String> = Vec::new();
        for sec in sec_uids.iter().filter(|s| !s.is_empty()) {
            let hit = self
                .im_user_cache
                .get(sec)
                .filter(|(_, _, at)| now.saturating_sub(*at) < IM_USER_CACHE_TTL_S)
                .map(|(n, a, _)| (n.clone(), a.clone()));
            match hit {
                Some((n, a)) => {
                    out.insert(sec.clone(), (n, a));
                }
                None => {
                    if !ids.contains(sec) {
                        ids.push(sec.clone());
                    }
                }
            }
        }
        if ids.is_empty() {
            return out;
        }
        ids.sort();
        let mut changed = false;
        for chunk in ids.chunks(40) {
            let list = serde_json::to_string(chunk).unwrap_or_else(|_| "[]".into());
            let body = format!("sec_user_ids={}", query_escape(&list));
            let v = match self.post_json_signed("/aweme/v1/web/im/user/info/", "", &body, "https://www.douyin.com/") {
                Ok(v) => v,
                Err(_) => continue,
            };
            if let Some(data) = v.get("data").and_then(|x| x.as_array()) {
                for u in data {
                    let sec = u.get("sec_uid").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    if sec.is_empty() {
                        continue;
                    }
                    let remark = u.get("remark_name").and_then(|x| x.as_str()).unwrap_or("").trim();
                    let nick = u.get("nickname").and_then(|x| x.as_str()).unwrap_or("");
                    let name = if !remark.is_empty() { remark.to_string() } else { nick.to_string() };
                    let avatar = u.pointer("/avatar_thumb/url_list/0").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    self.im_user_cache.insert(sec.clone(), (name.clone(), avatar.clone(), now));
                    changed = true;
                    out.insert(sec, (name, avatar));
                }
            }
        }
        if changed {
            save_im_users_cache(&self.state_dir, &self.im_user_cache);
        }
        out
    }

    /// 查询本人对某会话的已读游标（只读接口 cmd=2000，原生 HTTP、不拉起隐藏页）。
    /// 返回的 read_seq 与消息 MessageBody.seq(field 17) 同尺度，用于计算真实未读。
    fn fetch_self_read_cursor_native(&mut self, conv_id: &str, conv_type: i32, short_id: i64, my_uid: i64) -> Result<Option<SelfReadCursor>, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        let mut body = Vec::new();
        pb_uint(&mut body, 1, short_id.max(0) as u64);
        pb_uint(&mut body, 2, conv_type.max(0) as u64);
        pb_str(&mut body, 3, conv_id);
        let req = Self::build_im_envelope(2000, &body);
        let path = "/v3/conversation/get_read_index";
        let (status, bytes) = self.im_post_native_raw(path, &req)?;
        let resp = Self::im_unwrap_response(2000, status, &bytes, path)?;
        Ok(parse_read_index_self_cursor(&resp, my_uid))
    }

    /// 用服务端本人已读游标重算会话未读：
    /// 优先使用 init 响应里 ConversationSettingInfo 自带的 read_index/read_seq（零额外请求）；
    /// 仅当设置里缺游标且最新消息不是本人发送时，才只读回退查 get_read_index。
    /// 字段 10 不再当未读；全部成功返回 Ok，回退查询失败返回错误供上层退避重试。
    fn hydrate_chat_unreads_native(&mut self, chats: &mut [ChatEntry], my_uid: i64) -> Result<(), String> {
        self.sync_from_jar();
        let mut first_err: Option<String> = None;
        for ch in chats.iter_mut() {
            // 设置信息已带本人已读游标：parse_chat_entry 已按最近消息逐条扣掉
            // 系统通知/do_not_increase_unread，直接沿用即可（零额外网络请求）。
            if let Some(cur) = ch.self_read {
                if ch.unread > 0 {
                    crate::logln!(
                        "[im] unread(server read cursor) conv_type={} last_seq={} read_seq={} unread={}",
                        ch.conv_type,
                        ch.last_msg_seq,
                        cur.read_seq,
                        ch.unread
                    );
                }
                continue;
            }
            ch.unread = 0;
            if ch.last_msg_seq <= 0 && ch.last_msg_index <= 0 {
                continue;
            }
            // 最新一条消息是本人发的，会话必然已读，不查服务端也不显示未读。
            if my_uid != 0 && ch.last_msg_sender_uid == my_uid {
                continue;
            }
            let cursor = match self.fetch_self_read_cursor_native(&ch.id, ch.conv_type, ch.short_id, my_uid) {
                Ok(c) => c,
                Err(e) => {
                    let t: String = e.chars().take(120).collect();
                    crate::logln!("[im] read_index failed conv_type={} err={}", ch.conv_type, t);
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                    continue;
                }
            };
            ch.unread = unread_from_read_cursor(ch.last_msg_seq, ch.last_msg_index, cursor);
            if ch.unread > 0 {
                crate::logln!(
                    "[im] unread(server read cursor) conv_type={} last_seq={} read_seq={} unread={}",
                    ch.conv_type,
                    ch.last_msg_seq,
                    cursor.map(|c| c.read_seq).unwrap_or(-1),
                    ch.unread
                );
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// 查询单聊里对方的已读游标（只读接口 cmd=2000，不改服务器状态）。
    /// 返回对方 read_index（与消息 idx 同为微秒刻度）；会话里没有对方游标（AI 会话/群聊等）返回 None。
    pub fn fetch_read_index(&mut self, conv_id: &str, conv_type: i32, short_id: i64, my_uid: i64) -> Result<Option<i64>, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        let mut body = Vec::new();
        pb_uint(&mut body, 1, short_id.max(0) as u64);
        pb_uint(&mut body, 2, conv_type.max(0) as u64);
        pb_str(&mut body, 3, conv_id);
        let resp = self.im_call("/v3/conversation/get_read_index", 2000, &body)?;
        let fs = pb_fields(&resp)?;
        let mut peer: Option<i64> = None;
        for f in fs.iter().filter(|f| f.n == 1 && !f.raw.is_empty()) {
            let Ok(inner) = pb_fields(&f.raw) else { continue };
            let mut uid = 0i64;
            let mut idx = 0i64;
            for g in inner {
                match g.n {
                    1 => uid = g.v as i64,
                    3 => idx = g.v as i64,
                    _ => {}
                }
            }
            if uid != 0 && uid != my_uid {
                peer = Some(peer.map(|p| p.max(idx)).unwrap_or(idx));
            }
        }
        crate::logln!("[im] read_index conv_type={} peer_known={}", conv_type, peer.is_some());
        Ok(peer)
    }

    /// 上报单会话已读（写操作，仅隐藏官方页同源通道，失败不回退原生）。
    /// 官方协议：`/v3/conversation/mark_read`，外层 cmd=2002，RequestBody 内层字段=604；
    /// `MarkConversationReadRequestBody` 字段：1 conv_id、2 short_id、3 conv_type、
    /// 4 read_message_index、5 conv_unread_count、6 total_unread_count、8 read_badge_count、
    /// 11 mute_read_badge_count_infos（子消息 1 message_type=50、2 read_badge_count）。
    pub fn mark_conversation_read(
        &mut self,
        conv_id: &str,
        conv_type: i32,
        short_id: i64,
        read_index: i64,
        conv_unread_count: u32,
        total_unread_count: u32,
    ) -> Result<(), String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        if conv_id.is_empty() || read_index <= 0 {
            return Err("已读游标缺失".into());
        }
        let body = build_mark_read_body(conv_id, conv_type, short_id, read_index, conv_unread_count, total_unread_count);
        let req = Self::build_im_envelope_with_body_field(2002, 604, &body);
        let path = "/v3/conversation/mark_read";
        let (status, bytes) = self.im_post_page_only(path, &req)?;
        Self::im_unwrap_response(2002, status, &bytes, path)?;
        Ok(())
    }

    fn fetch_live(&mut self, cursor: i64) -> Result<RawFeedPage, String> {
        let max_time = if cursor > 0 { cursor.to_string() } else { "0".to_string() };
        let v = self.fetch_live_feed(&max_time)?;
        let items = parse_live_rooms(&v);
        let next = match v.pointer("/extra/max_time") {
            Some(Value::String(s)) => s.parse::<i64>().unwrap_or(0),
            Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
            _ => 0,
        };
        let has_more = !items.is_empty() && next > 0;
        Ok(RawFeedPage { items, has_more, next_cursor: next })
    }

    pub fn fetch_live_page(&mut self, cursor: i64) -> Result<LivePageData, String> {
        let page = self.fetch_live(cursor)?;
        Ok(LivePageData { videos: page.items, has_more: page.has_more, next_cursor: page.next_cursor })
    }

    /// Live homepage "for you" rooms. Read-only and works as guest.
    pub fn fetch_live_feed(&mut self, max_time: &str) -> Result<Value, String> {
        self.sync_from_jar();
        let extra = format!(
            "channel=channel_pc_web&request_tag_from=web&need_map=1&liveid=1&is_draw=1&inner_from_drawer=0&custom_count=20&action=load_more&action_type=loadmore&enter_source=web_homepage_hot_web_live_card&source_key=web_homepage_hot_web_live_card&maxtime={}&enter_from=link_share",
            query_escape(max_time)
        );
        let query = live_signed_query(&mut self.signer, &mut self.rng, &extra);
        let url = format!("{}/webcast/feed/?{}", LIVE_HOST, query);
        let cookie = self.cookie_header();
        let headers = [
            ("User-Agent", UA),
            ("Referer", "https://live.douyin.com/"),
            ("Cookie", cookie.as_str()),
        ];
        let (status, resp) = self.http.get(&url, &headers)?;
        let body = resp.into_string().unwrap_or_default();
        if status != 200 {
            return Err(format!("live feed HTTP {} body={}", status, body.chars().take(160).collect::<String>()));
        }
        if body.is_empty() {
            return Err("live feed empty response".into());
        }
        serde_json::from_str(&body).map_err(|e| format!("live feed json: {} ({})", e, body.chars().take(120).collect::<String>()))
    }

    /// v1.0.85：直播域 GET（live.douyin.com，live_signed_query a_bogus；可选 Origin live / bd-ticket guard / csrf）。
    fn live_signed_get(&mut self, path: &str, extra: &str, referer: &str, origin: Option<&str>, with_guard: bool) -> Result<(u16, String), String> {
        self.sync_from_jar();
        if with_guard && self.guard.is_none() {
            self.reload_guard();
        }
        let query = live_signed_query(&mut self.signer, &mut self.rng, extra);
        let url = format!("{}{}?{}", LIVE_HOST, path, query);
        let cookie = self.cookie_header();
        let csrf = self.csrf_token();
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let gh = if with_guard { self.guard.as_ref().map(|g| g.headers(path, ts)) } else { None };
        let mut headers: Vec<(&str, &str)> = vec![
            ("User-Agent", UA),
            ("Referer", referer),
            ("Cookie", cookie.as_str()),
        ];
        if let Some(o) = origin {
            headers.push(("Origin", o));
        }
        if let Some(gh) = gh.as_ref() {
            headers.push(("bd-ticket-guard-client-data", gh.client_data.as_str()));
            headers.push(("bd-ticket-guard-ree-public-key", gh.public_key.as_str()));
            headers.push(("bd-ticket-guard-version", "2"));
            headers.push(("bd-ticket-guard-web-version", "2"));
            headers.push(("bd-ticket-guard-web-sign-type", "1"));
        }
        if let Some(t) = csrf.as_deref() {
            headers.push(("x-secsdk-csrf-token", t));
        }
        let (status, resp) = self.http.get(&url, &headers)?;
        let verify_hdr = resp.header("x-vc-bdturing-parameters").is_some();
        let text = resp.into_string().unwrap_or_default();
        if verify_hdr {
            return Err(format!("{} 风控要求验证 (x-vc-bdturing-parameters) status={}", path, status));
        }
        Ok((status, text))
    }

    fn guest_cookie_header(&self) -> String {
        let full = self.cookie_header();
        full.split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .filter(|p| {
                let name = p.split('=').next().unwrap_or("");
                !matches!(
                    name,
                    "sessionid"
                        | "sessionid_ss"
                        | "sid_tt"
                        | "sid_guard"
                        | "uid_tt"
                        | "uid_tt_ss"
                        | "sid_ucp_v1"
                        | "ssid_ucp_v1"
                        | "session_tlb_tag"
                        | "passport_csrf_token"
                        | "passport_csrf_token_default"
                        | "bd_ticket_guard_cookie"
                        | "bd_ticket_guard_ticket"
                        | "bd_ticket_guard_client_data"
                        | "IsDouyinActive"
                        | "login_time"
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    pub fn fetch_live_audience_rank(&mut self, room_id: &str, anchor_id: &str, sec_anchor_id: &str, use_login: bool) -> Result<Vec<crate::live::AudienceRank>, String> {
        let rid = room_id.trim().trim_start_matches("live_");
        if rid.is_empty() {
            return Err("缺少房间号".into());
        }
        self.sync_from_jar();
        let mut extra = format!("webcast_sdk_version=2450&room_id={}&rank_type=30", query_escape(rid));
        if !anchor_id.trim().is_empty() {
            extra.push_str(&format!("&anchor_id={}", query_escape(anchor_id.trim())));
        }
        if !sec_anchor_id.trim().is_empty() {
            extra.push_str(&format!("&sec_anchor_id={}", query_escape(sec_anchor_id.trim())));
        }
        let query = live_signed_query(&mut self.signer, &mut self.rng, &extra);
        let url = format!("{}/webcast/ranklist/audience/?{}", LIVE_HOST, query);
        let cookie = if use_login { self.cookie_header() } else { self.guest_cookie_header() };
        let headers = [
            ("User-Agent", UA),
            ("Referer", "https://live.douyin.com/"),
            ("Cookie", cookie.as_str()),
        ];
        let (status, resp) = self.http.get(&url, &headers)?;
        let text = resp.into_string().unwrap_or_default();
        if status != 200 {
            return Err(format!("audience_rank HTTP {} body={}", status, text.chars().take(140).collect::<String>()));
        }
        if text.is_empty() {
            return Err("audience_rank empty 200 (signature refused)".into());
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("audience_rank bad JSON: {}", e))?;
        let code = v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
        if code != 0 {
            return Err(format!("audience_rank status_code={} body={}", code, text.chars().take(140).collect::<String>()));
        }
        Ok(crate::live::parse_audience_rank_json(&v))
    }

    /// v1.0.85 U07f：观众分榜——`/webcast/ranklist/paygrade_seats/`。
    /// seats_type=2 → 「1000贡献用户」；seats_type=1 → 「高等级用户」（51级及以上 / 41–50级 / 31–40级观众）。
    #[allow(dead_code)]
    pub fn fetch_live_paygrade_seats(&mut self, room_id: &str, seats_type: u8) -> Result<Vec<crate::live::LiveRankGroup>, String> {
        let rid = room_id.trim().trim_start_matches("live_");
        if rid.is_empty() {
            return Err("缺少房间号".into());
        }
        let extra = format!("webcast_sdk_version=2450&room_id={}&seats_type={}", query_escape(rid), seats_type);
        let (status, text) = self.live_signed_get("/webcast/ranklist/paygrade_seats/", &extra, "https://live.douyin.com/", None, false)?;
        if status != 200 {
            return Err(format!("paygrade_seats HTTP {} body={}", status, text.chars().take(140).collect::<String>()));
        }
        if text.is_empty() {
            return Err("paygrade_seats empty 200 (signature refused)".into());
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("paygrade_seats bad JSON: {}", e))?;
        let code = v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
        if code != 0 {
            return Err(format!("paygrade_seats status_code={} body={}", code, text.chars().take(140).collect::<String>()));
        }
        Ok(crate::live::parse_paygrade_seats(&v, seats_type))
    }

    /// v1.0.85：直播域写请求（POST，body 空，a_bogus 覆盖 query；403/verify/空 200 按风控原样报错）。
    fn live_write_post(&mut self, path: &str, extra: &str, referer: &str, origin: &str, with_guard: bool) -> Result<Value, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        self.sync_from_jar();
        if with_guard && self.guard.is_none() {
            self.reload_guard();
        }
        let query = live_signed_query(&mut self.signer, &mut self.rng, extra);
        let url = format!("{}{}?{}", LIVE_HOST, path, query);
        let cookie = self.cookie_header();
        let csrf = self.csrf_token();
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let gh = if with_guard { self.guard.as_ref().map(|g| g.headers(path, ts)) } else { None };
        let mut headers: Vec<(&str, &str)> = vec![
            ("User-Agent", UA),
            ("Referer", referer),
            ("Origin", origin),
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Accept", "application/json, text/plain, */*"),
            ("Cookie", cookie.as_str()),
        ];
        if let Some(gh) = gh.as_ref() {
            headers.push(("bd-ticket-guard-client-data", gh.client_data.as_str()));
            headers.push(("bd-ticket-guard-ree-public-key", gh.public_key.as_str()));
            headers.push(("bd-ticket-guard-version", "2"));
            headers.push(("bd-ticket-guard-web-version", "2"));
            headers.push(("bd-ticket-guard-web-sign-type", "1"));
        }
        if let Some(t) = csrf.as_deref() {
            headers.push(("x-secsdk-csrf-token", t));
        }
        let (status, resp) = self.http.post_form(&url, &headers, "")?;
        let verify_hdr = resp.header("x-vc-bdturing-parameters").is_some();
        let text = resp.into_string().unwrap_or_default();
        if status == 403 || verify_hdr {
            self.invalidate_csrf();
            return Err(format!("{} 风控拦截 HTTP {} verify={} body={}", path, status, verify_hdr as u8, text.chars().take(160).collect::<String>()));
        }
        if status != 200 {
            return Err(format!("{} HTTP {} body={}", path, status, text.chars().take(160).collect::<String>()));
        }
        if text.is_empty() {
            return Err(format!("{} empty 200 (signature refused)", path));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("{} bad JSON: {} body={}", path, e, text.chars().take(120).collect::<String>()))?;
        let code = v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
        if code != 0 {
            return Err(format!(
                "{} status_code={} msg={} body={}",
                path,
                code,
                v.get("status_msg").and_then(|x| x.as_str()).unwrap_or(""),
                text.chars().take(160).collect::<String>()
            ));
        }
        Ok(v)
    }

    /// v1.0.85 U07a：直播间点赞（`/webcast/room/like/`，POST，Origin www + Referer live/<room_id>）。
    pub fn live_room_like(&mut self, room_id: &str, count: u32) -> Result<Value, String> {
        let rid = room_id.trim().trim_start_matches("live_");
        if rid.is_empty() {
            return Err("缺少房间号".into());
        }
        let extra = format!("enter_from=web_live&room_id={}&count={}", query_escape(rid), count.max(1));
        let referer = format!("https://live.douyin.com/{}", rid);
        self.live_write_post("/webcast/room/like/", &extra, &referer, "https://www.douyin.com", false)
    }

    /// v1.0.85 U07c：直播间发言（`/webcast/room/chat/`，GET，Origin live + bd-ticket guard + csrf）。
    pub fn live_room_chat(&mut self, room_id: &str, content: &str) -> Result<Value, String> {
        let rid = room_id.trim().trim_start_matches("live_");
        if rid.is_empty() {
            return Err("缺少房间号".into());
        }
        let text = content.trim();
        if text.is_empty() {
            return Err("发言内容为空".into());
        }
        if !self.has_login() {
            return Err("请先登录".into());
        }
        let extra = format!(
            "enter_from=link_share&room_id={}&content={}&type=0",
            query_escape(rid),
            query_escape(text)
        );
        let referer = format!("https://live.douyin.com/{}", rid);
        let (status, body) = self.live_signed_get("/webcast/room/chat/", &extra, &referer, Some("https://live.douyin.com"), true)?;
        if status == 403 {
            self.invalidate_csrf();
            return Err(format!("/webcast/room/chat/ 风控拦截 HTTP 403 body={}", body.chars().take(160).collect::<String>()));
        }
        if status != 200 {
            return Err(format!("/webcast/room/chat/ HTTP {} body={}", status, body.chars().take(160).collect::<String>()));
        }
        if body.is_empty() {
            return Err("/webcast/room/chat/ empty 200 (signature refused)".into());
        }
        let v: Value = serde_json::from_str(&body).map_err(|e| format!("/webcast/room/chat/ bad JSON: {} body={}", e, body.chars().take(120).collect::<String>()))?;
        let code = v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
        if code != 0 {
            return Err(format!(
                "/webcast/room/chat/ status_code={} msg={} body={}",
                code,
                v.get("status_msg").and_then(|x| x.as_str()).unwrap_or(""),
                body.chars().take(160).collect::<String>()
            ));
        }
        Ok(v)
    }

    /// Followed accounts currently live (`/webcast/web/feed/follow/`).
    pub fn fetch_follow_live(&mut self) -> Result<Vec<FollowLiveEntry>, String> {
        self.sync_from_jar();
        let extra = "channel=channel_pc_web&request_tag_from=web&scene=aweme_pc_follow_top";
        let query = live_signed_query(&mut self.signer, &mut self.rng, extra);
        let url = format!("{}/webcast/web/feed/follow/?{}", LIVE_HOST, query);
        let cookie = self.cookie_header();
        let headers = [
            ("User-Agent", UA),
            ("Referer", "https://www.douyin.com/"),
            ("Cookie", cookie.as_str()),
        ];
        let (status, resp) = self.http.get(&url, &headers)?;
        let body = resp.into_string().unwrap_or_default();
        if status != 200 {
            return Err(format!("follow live HTTP {} body={}", status, body.chars().take(160).collect::<String>()));
        }
        if body.is_empty() {
            return Err("follow live empty response".into());
        }
        let v: Value = serde_json::from_str(&body).map_err(|e| format!("follow live json: {} ({})", e, body.chars().take(120).collect::<String>()))?;
        let entries = parse_follow_live(&v);
        self.log.push(format!("follow live -> {} rooms", entries.len()));
        Ok(entries)
    }

    /// D19「我的关注」列表：`GET /aweme/v1/web/user/following/list/`（登录态）。
    /// 参数照阶段 0 实测：`sec_user_id=<自己>&max_time=<游标>&count=<1..30>&offset=0&source_type=3&
    /// address_book_access=1&gps_access=1&is_top=1`；翻页时把上一页 `max_time` 传回。
    /// D19：弹幕 WS 握手用的 ttwid（与 FeedState 共享 cookie jar 续期后的值）。
    pub fn danmaku_ttwid(&self) -> String {
        self.ttwid.clone()
    }

    pub fn fetch_following_list(&mut self, max_time: u64, offset: u64, count: u32) -> Result<crate::live::FollowingPage, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        let sec = self.self_sec_uid()?;
        let extra = format!(
            "sec_user_id={}&max_time={}&count={}&offset={}",
            query_escape(&sec),
            max_time,
            count.clamp(1, 30),
            offset
        );
        let v = self.get_json_signed("/aweme/v1/web/user/following/list/", &extra, "https://www.douyin.com/")?;
        let page = crate::live::parse_following_page(&v);
        self.log.push(format!(
            "following list -> {} users total={} live={} playable={}",
            page.users.len(),
            page.total,
            page.users.iter().filter(|u| u.live).count(),
            page.users.iter().filter(|u| u.room_item.is_some()).count()
        ));
        Ok(page)
    }

    /// v1.0.87 U12：任意用户的关注列表（与「我的关注」同一接口 `/aweme/v1/web/user/following/list/`，
    /// 仅把 `sec_user_id` 换成目标用户）。目标用户隐藏关注列表时官方返回 status_code=2096。
    pub fn fetch_following_list_of(&mut self, sec_uid: &str, max_time: u64, offset: u64, count: u32) -> Result<crate::live::FollowingPage, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        let extra = format!(
            "sec_user_id={}&max_time={}&count={}&offset={}",
            query_escape(sec_uid),
            max_time,
            count.clamp(1, 30),
            offset
        );
        let referer = format!("https://www.douyin.com/user/{}", sec_uid);
        let (status, body, _) = self.signed_get_raw("/aweme/v1/web/user/following/list/", &extra, &referer)?;
        let v = parse_list_json("/aweme/v1/web/user/following/list/", status, &body)?;
        Ok(crate::live::parse_user_list_page(&v, "followings"))
    }

    /// v1.0.87 U12：任意用户的粉丝列表 `GET /aweme/v1/web/user/follower/list/`。
    /// 实测参数（2026-12-22）：`user_id=<uid>&sec_user_id=<sec>&offset=0&max_time=0&count=20&source_type=2`；
    /// 响应 `followers[]` + `has_more/max_time/min_time/offset`。隐藏列表（2096）返回隐私提示。
    pub fn fetch_follower_list_of(&mut self, sec_uid: &str, uid: &str, max_time: u64, offset: u32, count: u32) -> Result<crate::live::FollowingPage, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        let mut extra = format!(
            "sec_user_id={}&offset={}&max_time={}&count={}&source_type=2",
            query_escape(sec_uid),
            offset,
            max_time,
            count.clamp(1, 30)
        );
        if !uid.trim().is_empty() {
            extra.push_str(&format!("&user_id={}", query_escape(uid.trim())));
        }
        let referer = format!("https://www.douyin.com/user/{}", sec_uid);
        let (status, body, _) = self.signed_get_raw("/aweme/v1/web/user/follower/list/", &extra, &referer)?;
        let v = parse_list_json("/aweme/v1/web/user/follower/list/", status, &body)?;
        Ok(crate::live::parse_user_list_page(&v, "followers"))
    }

    /// v1.0.87 U12：作者「喜欢」列表 `GET /aweme/v1/web/aweme/favorite/`。
    /// 官方只对公开喜欢内容的作者返回 `aweme_list`；隐藏时 `aweme_list: null`（status_code=0）。
    pub fn fetch_user_favorites(&mut self, sec_uid: &str, max_cursor: i64) -> Result<RawFeedPage, String> {
        let extra = format!("sec_user_id={}&max_cursor={}&count=18", query_escape(sec_uid), max_cursor.max(0));
        let referer = format!("https://www.douyin.com/user/{}", sec_uid);
        let (status, body, _) = self.signed_get_raw("/aweme/v1/web/aweme/favorite/", &extra, &referer)?;
        let v = parse_list_json("/aweme/v1/web/aweme/favorite/", status, &body)?;
        let items = parse_aweme_list(&v);
        let has_more = v
            .get("has_more")
            .map(|x| x.as_bool().unwrap_or_else(|| x.as_i64().unwrap_or(0) != 0))
            .unwrap_or(false);
        let next = v
            .get("max_cursor")
            .and_then(|x| x.as_i64())
            .or_else(|| v.get("cursor").and_then(|x| x.as_i64()))
            .unwrap_or(0);
        self.log.push(format!("user favorites -> {} items more={} next={}", items.len(), has_more, next));
        Ok(RawFeedPage { items, has_more, next_cursor: next })
    }

    /// v1.0.87 U12：作者合集列表 `GET /aweme/v1/web/mix/list/`（实测：`sec_user_id/count/cursor` →
    /// `mix_infos[]` + `cursor/min_cursor/has_more`；无合集时 `mix_infos: null`）。
    pub fn fetch_user_mix_list(&mut self, sec_uid: &str, cursor: i64) -> Result<(Vec<AuthorMix>, i64, bool), String> {
        let extra = format!("sec_user_id={}&count=12&cursor={}", query_escape(sec_uid), cursor.max(0));
        let referer = format!("https://www.douyin.com/user/{}", sec_uid);
        let (status, body, _) = self.signed_get_raw("/aweme/v1/web/mix/list/", &extra, &referer)?;
        let v = parse_list_json("/aweme/v1/web/mix/list/", status, &body)?;
        let mut out = Vec::new();
        if let Some(arr) = v.get("mix_infos").and_then(|x| x.as_array()) {
            for m in arr {
                let mix_id = m.get("mix_id").map(flex_id).unwrap_or_default();
                if mix_id.is_empty() {
                    continue;
                }
                let name = m.get("mix_name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
                let cover = m
                    .get("cover_url")
                    .map(|c| url_list_of(c).into_iter().next().unwrap_or_default())
                    .unwrap_or_default();
                let st = m.get("statis");
                let episodes = st
                    .and_then(|s| s.get("updated_to_episode"))
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0) as u32;
                let play = st.and_then(|s| s.get("play_vv")).and_then(|x| x.as_u64()).unwrap_or(0);
                out.push(AuthorMix { mix_id, name, cover, episodes, play });
            }
        }
        let has_more = v
            .get("has_more")
            .map(|x| x.as_bool().unwrap_or_else(|| x.as_i64().unwrap_or(0) != 0))
            .unwrap_or(false);
        let next = v
            .get("cursor")
            .and_then(|x| x.as_i64())
            .filter(|c| *c > 0)
            .or_else(|| v.get("min_cursor").and_then(|x| x.as_i64()))
            .unwrap_or(0);
        self.log.push(format!("user mix list -> {} mixes more={} next={}", out.len(), has_more, next));
        Ok((out, next, has_more))
    }

    /// D19 直播间房间详情（reflow）：`webcast/room/reflow/info`，参数照 dy-live `api.py room_detail`：
    /// `type_id=0&live_id=1&version_code=99.99.99&app_id=1128&room_id=<id>`，a_bogus 复用 live_signed_query。
    /// 先试 `webcast.amemv.com`（dy-live 原 host），失败再回退 `live.douyin.com`；返回 `data.room`
    /// （缺失 `stream_url` 时把 `data.stream_url` 并入）。风控拒签时返回明确错误交给上层停报。
    pub fn fetch_live_room_detail(&mut self, room_id: &str) -> Result<Value, String> {
        self.sync_from_jar();
        let room_id = room_id.trim().trim_start_matches("live_");
        if room_id.is_empty() {
            return Err("缺少房间号".into());
        }
        let extra = format!("type_id=0&live_id=1&version_code=99.99.99&app_id=1128&room_id={}", query_escape(room_id));
        let query = live_signed_query(&mut self.signer, &mut self.rng, &extra);
        let cookie = self.cookie_header();
        let hosts = [
            "https://webcast.amemv.com/webcast/room/reflow/info/",
            "https://live.douyin.com/webcast/room/reflow/info/",
        ];
        let mut last_err = String::new();
        for base in hosts {
            let url = format!("{}?{}", base, query);
            let headers = [("User-Agent", UA), ("Referer", "https://live.douyin.com/"), ("Cookie", cookie.as_str())];
            let (status, resp) = match self.http.get(&url, &headers) {
                Ok(x) => x,
                Err(e) => {
                    last_err = format!("{} err={}", base, e.chars().take(120).collect::<String>());
                    continue;
                }
            };
            let body = resp.into_string().unwrap_or_default();
            if status != 200 {
                last_err = format!("{} HTTP {} body={}", base, status, body.chars().take(120).collect::<String>());
                continue;
            }
            if body.is_empty() {
                last_err = format!("{} empty 200 (签名被拒/风控)", base);
                continue;
            }
            let v: Value = match serde_json::from_str(&body) {
                Ok(v) => v,
                Err(e) => {
                    last_err = format!("{} bad JSON: {}", base, e);
                    continue;
                }
            };
            let code = v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
            if code != 0 {
                last_err = format!("{} status_code={} msg={}", base, code, v.get("status_msg").and_then(|x| x.as_str()).unwrap_or(""));
                continue;
            }
            let mut room = v.pointer("/data/room").cloned().unwrap_or(Value::Null);
            if room.is_null() || room.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                last_err = format!(
                    "{} data.room 为空 data_keys={:?}",
                    base,
                    v.pointer("/data").and_then(|d| d.as_object()).map(|o| o.keys().take(12).cloned().collect::<Vec<_>>()).unwrap_or_default()
                );
                continue;
            }
            if room.get("stream_url").is_none() {
                if let Some(su) = v.pointer("/data/stream_url") {
                    if let Some(obj) = room.as_object_mut() {
                        obj.insert("stream_url".into(), su.clone());
                    }
                }
            }
            self.log.push(format!("live reflow ok host={} room_id={}", base, room_id));
            return Ok(room);
        }
        Err(format!("reflow 失败: {}", last_err))
    }

    /// Public posts of an author (used by the comment drawer's "TA的作品" tab).
    pub fn fetch_author_posts(&mut self, sec_uid: &str, cursor: i64) -> Result<RawFeedPage, String> {
        self.fetch_posts(sec_uid, cursor)
    }

    /// 作者主页资料（粉丝数 / 获赞数）。游客态 `aweme/post` 的 author 块不含统计字段，
    /// 头部统计单独走 `user/profile/other/`（与 userstat 诊断同一接口）。
    pub fn fetch_user_profile(&mut self, sec_uid: &str) -> Result<(String, u64, u64), String> {
        let extra = format!(
            "publish_video_strategy_type=2&source=channel_pc_web&personal_center_strategy=1&sec_user_id={}",
            query_escape(sec_uid)
        );
        let v = self.get_json_signed("/aweme/v1/web/user/profile/other/", &extra, "https://www.douyin.com/")?;
        let u = v.get("user").cloned().unwrap_or(Value::Null);
        let nick = u.get("nickname").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let fans = u.get("follower_count").and_then(|x| x.as_u64()).unwrap_or(0);
        let likes = u.get("total_favorited").and_then(|x| x.as_u64()).unwrap_or(0);
        if fans == 0 && likes == 0 && nick.is_empty() {
            return Err(format!("profile empty status={:?}", v.get("status_code")));
        }
        Ok((nick, fans, likes))
    }

    pub fn fetch_detail(&mut self, aweme_id: &str) -> Result<Value, String> {
        if aweme_id.is_empty() {
            return Err("缺少视频 ID".into());
        }
        let extra = format!("aweme_id={}", query_escape(aweme_id));
        let v = self.get_json_signed("/aweme/v1/web/aweme/detail/", &extra, "https://www.douyin.com/")?;
        let a = v.get("aweme_detail").ok_or_else(|| "视频不存在或已删除".to_string())?;
        parse_aweme(a).ok_or_else(|| "无法解析该视频的播放地址".to_string())
    }

    /// Notification unread count (read-only aggregate from /notice/count/).
    pub fn fetch_unread(&mut self) -> Result<u32, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        let v = self.get_json_signed("/aweme/v1/web/notice/count/", "is_new_notice=1&need_social_count=1", "https://www.douyin.com/")?;
        Ok(parse_unread(&v))
    }

    /// init 请求公共体：CurrentTime(微秒) + field 2 = 1。
    fn chat_init_request_body() -> Vec<u8> {
        let mut body = Vec::new();
        let now_us = (now_ms() as u64).saturating_mul(1000);
        pb_uint(&mut body, 1, now_us);
        pb_uint(&mut body, 2, 1);
        body
    }

    pub fn fetch_chats(&mut self) -> Result<Vec<ChatEntry>, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        let my_uid: i64 = self.login_uid.trim().parse().unwrap_or(0);
        let b = self.im_call("/v1/message/get_message_by_init", 2043, &Self::chat_init_request_body())?;
        let mut raw_chats = parse_chat_entries_from_init(&b, my_uid)?;
        let ids: Vec<String> = raw_chats.iter().filter_map(|c| {
            if c.conv_type == 1 && !c.peer_sec.is_empty() { Some(c.peer_sec.clone()) }
            else if c.conv_type == 2 && !c.last_sender_sec.is_empty() { Some(c.last_sender_sec.clone()) }
            else { None }
        }).collect();
        let users = self.im_users(&ids);
        for ch in raw_chats.iter_mut() {
            if ch.conv_type == 2 && !ch.last_sender_sec.is_empty() && ch.last_sender_sec != self.self_sec_uid.clone() {
                if let Some((name, _)) = users.get(&ch.last_sender_sec) {
                    if !name.is_empty() && !ch.preview.is_empty() && !ch.preview.starts_with('[') {
                        ch.preview = format!("{}: {}", name, ch.preview);
                    }
                }
            }
            if ch.conv_type == 1 {
                if let Some((name, avatar)) = users.get(&ch.peer_sec) {
                    if !name.is_empty() {
                        ch.name = name.clone();
                    }
                    if !avatar.is_empty() {
                        ch.avatar = avatar.clone();
                    }
                }
                if ch.name.is_empty() {
                    ch.name = "私信会话".into();
                }
            } else if ch.name.is_empty() {
                ch.name = "群聊".into();
            }
        }
        // 置顶优先，其次按最近消息时间倒序。
        raw_chats.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.time.cmp(&a.time)));
        raw_chats.truncate(50);
        // 列表允许部分会话的游标回退查询失败：保留其余会话的真实未读先返回，失败项按 0 显示；
        // 后台总量轮询则要求整批成功，避免角标在部分失败时回退（见 fetch_im_unread_total_native）。
        if let Err(e) = self.hydrate_chat_unreads_native(&mut raw_chats, my_uid) {
            let t: String = e.chars().take(120).collect();
            crate::logln!("[im] chats unread read_index partially failed: {}", t);
        }
        Ok(raw_chats)
    }

    /// 后台私信未读总数：只读、原生 HTTP、不经过隐藏页、不补全用户资料。
    /// 供主界面消息图标角标低频轮询；失败时由调用方退避/保留旧值，不影响会话列表加载。
    pub fn fetch_im_unread_total_native(&mut self) -> Result<u32, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        self.sync_from_jar();
        let my_uid: i64 = self.login_uid.trim().parse().unwrap_or(0);
        let init_body = Self::chat_init_request_body();
        let req = Self::build_im_envelope(2043, &init_body);
        let (status, body) = self.im_post_native_raw("/v1/message/get_message_by_init", &req)?;
        let b = Self::im_unwrap_response(2043, status, &body, "/v1/message/get_message_by_init")?;
        let mut chats = parse_chat_entries_from_init(&b, my_uid)?;
        if let Err(e) = self.hydrate_chat_unreads_native(&mut chats, my_uid) {
            let t: String = e.chars().take(120).collect();
            crate::logln!("[im] unread total read_index failed: {}", t);
            return Err(format!("私信已读索引查询失败：{}", t));
        }
        let total = display_total(&chats);
        crate::logln!("[im] unread total(server read cursor)={} chats={}", total, chats.len());
        Ok(total)
    }

    /// 群成员 / 参与者列表（只读，cmd=605）。
    pub fn fetch_members(&mut self, conv_id: &str, conv_type: i32, short_id: i64, limit: i32, my_uid: i64) -> Result<Vec<ImMember>, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        let mut body = Vec::new();
        pb_str(&mut body, 1, conv_id);
        pb_uint(&mut body, 2, short_id.max(0) as u64);
        pb_uint(&mut body, 3, conv_type.max(0) as u64);
        pb_uint(&mut body, 4, 0);
        pb_uint(&mut body, 5, limit.clamp(1, 200) as u64);
        let resp = self.im_call("/v1/conversation/participants_list", 605, &body)?;
        let mut out: Vec<ImMember> = Vec::new();
        if let Ok(fs) = pb_fields(&resp) {
            for f in fs.iter().filter(|f| f.n == 1 && !f.raw.is_empty()) {
                let mut got = false;
                if let Ok(inner) = pb_fields(&f.raw) {
                    for g in inner.iter().filter(|g| g.n == 1 && !g.raw.is_empty()) {
                        if let Some(m) = parse_member(&g.raw) {
                            out.push(m);
                            got = true;
                        }
                    }
                }
                if !got {
                    if let Some(m) = parse_member(&f.raw) {
                        out.push(m);
                    }
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        out.retain(|m| !m.sec_uid.is_empty() && seen.insert(m.sec_uid.clone()));
        let secs: Vec<String> = out.iter().map(|m| m.sec_uid.clone()).collect();
        let users = self.im_users(&secs);
        for m in out.iter_mut() {
            if let Some((name, avatar)) = users.get(&m.sec_uid) {
                m.name = name.clone();
                m.avatar = avatar.clone();
            }
            if m.name.is_empty() {
                m.name = if m.uid == my_uid { "我".into() } else { "群成员".into() };
            }
        }
        out.sort_by(|a, b| b.role.cmp(&a.role));
        Ok(out)
    }

    /// 会话历史消息（只读，cmd=301）。direction: 3=最新一页，1=向前翻页（anchor=next_cursor）。
    pub fn fetch_history(&mut self, conv_id: &str, conv_type: i32, short_id: i64, direction: i32, anchor: i64, limit: i32, my_uid: i64) -> Result<ImHistoryPage, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        let mut body = Vec::new();
        pb_str(&mut body, 1, conv_id);
        pb_uint(&mut body, 2, conv_type.max(0) as u64);
        pb_uint(&mut body, 3, short_id.max(0) as u64);
        pb_uint(&mut body, 4, direction.max(0) as u64);
        if anchor > 0 {
            pb_uint(&mut body, 5, anchor as u64);
        }
        pb_uint(&mut body, 6, limit.clamp(1, 50) as u64);
        let resp = self.im_call("/v1/message/get_by_conversation", 301, &body)?;
        let fs = pb_fields(&resp)?;
        let mut page = ImHistoryPage::default();
        let mut msgs: Vec<ImMsg> = Vec::new();
        for f in &fs {
            match f.n {
                1 if !f.raw.is_empty() => {
                    if let Some(m) = parse_msg_body(&f.raw, my_uid) {
                        if m.kind != ImMsgKind::Hidden {
                            msgs.push(m);
                        }
                    }
                }
                2 => page.next_cursor = f.v as i64,
                3 => page.has_more = f.v != 0,
                _ => {}
            }
        }
        msgs.sort_by(|a, b| a.idx.cmp(&b.idx));
        let secs: Vec<String> = msgs.iter().filter(|m| !m.is_self && !m.sender_sec.is_empty()).map(|m| m.sender_sec.clone()).collect();
        let mut uniq: Vec<String> = Vec::new();
        for s in secs {
            if !uniq.contains(&s) {
                uniq.push(s);
            }
        }
        let users = self.im_users(&uniq);
        for m in msgs.iter_mut() {
            if m.is_self {
                continue;
            }
            if let Some((name, avatar)) = users.get(&m.sender_sec) {
                m.sender_name = name.clone();
                m.sender_avatar = avatar.clone();
            }
            if m.sender_name.is_empty() {
                m.sender_name = "用户".into();
            }
        }
        page.msgs = msgs;
        Ok(page)
    }

    /// 发送文本消息（cmd=100）。仅在用户主动点击发送时调用。
    pub fn send_text(&mut self, conv_id: &str, conv_type: i32, short_id: i64, ticket: &str, text: &str, my_uid: i64) -> Result<ImMsg, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        let txt = text.trim();
        if txt.is_empty() {
            return Err("消息为空".into());
        }
        let content = serde_json::json!({
            "mention_users": [],
            "aweType": 700,
            "richTextInfos": [],
            "text": txt
        })
        .to_string();
        let now = now_ms();
        let cmid = uuid_v4(&mut self.rng);
        let stime = now.to_string();
        let mut body = Vec::new();
        pb_str(&mut body, 1, conv_id);
        pb_uint(&mut body, 2, conv_type.max(0) as u64);
        pb_uint(&mut body, 3, short_id.max(0) as u64);
        pb_str(&mut body, 4, &content);
        for (k, v) in [
            ("s:client_message_id", cmid.as_str()),
            ("s:stime", stime.as_str()),
            ("s:mentioned_users", ""),
        ] {
            let mut ext = Vec::new();
            pb_str(&mut ext, 1, k);
            pb_str(&mut ext, 2, v);
            pb_bytes(&mut body, 5, &ext);
        }
        pb_uint(&mut body, 6, 7);
        if !ticket.is_empty() {
            pb_str(&mut body, 7, ticket);
        }
        pb_str(&mut body, 8, &cmid);
        let resp = self.im_call("/v1/message/send", 100, &body)?;
        let mut status = 0i64;
        let mut msg = String::new();
        let mut sid = 0i64;
        if let Ok(fs) = pb_fields(&resp) {
            for f in fs {
                match f.n {
                    1 => sid = f.v as i64,
                    3 => status = f.v as i64,
                    6 => msg = String::from_utf8_lossy(&f.raw).to_string(),
                    _ => {}
                }
            }
        }
        if status != 0 {
            return Err(if msg.is_empty() { format!("发送失败（{}）", status) } else { msg });
        }
        Ok(ImMsg {
            id: sid,
            sender_uid: my_uid,
            sender_sec: String::new(),
            mtype: 7,
            time_ms: now,
            kind: ImMsgKind::Text,
            text: txt.to_string(),
            is_self: true,
            ..Default::default()
        })
    }

    /// 拉取官方表情列表（只读；GET /aweme/v1/web/emoji/list，过滤 hide!=0）。
    pub fn fetch_im_emojis(&mut self) -> Result<Vec<ImEmoji>, String> {
        let extra = "publish_video_strategy_type=2&need_all=true&update_version_code=170400&version_code=170400&version_name=17.4.0";
        let (status, body, _ws) = self.signed_get_raw("/aweme/v1/web/emoji/list", extra, "https://www.douyin.com/")?;
        if status != 200 {
            return Err(format!("表情接口 HTTP {}", status));
        }
        let v: Value = serde_json::from_str(&body).map_err(|e| format!("表情响应解析失败：{}", e))?;
        let list = parse_im_emojis(&v);
        crate::logln!(
            "[im] emoji list http={} status_code={} visible={}",
            status,
            v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(-1),
            list.len()
        );
        Ok(list)
    }

    fn fetch_recommend(&mut self, refresh_index: u64) -> Result<RawFeedPage, String> {
        // Official PC 推荐 feed: `/aweme/v1/web/tab/feed/` (the endpoint the Windows client itself
        // calls for 推荐). With the login cookie attached this returns Douyin's own personalized
        // recommendation stream; guest sessions get the anonymous stream from the same endpoint.
        match self.fetch_page(refresh_index) {
            Ok(v) => {
                let items = parse_aweme_list(&v);
                if !items.is_empty() {
                    let more = v.get("has_more").and_then(|x| x.as_i64()).map(|n| n != 0).unwrap_or(true);
                    crate::logln!("[feed] recommend via tab/feed refresh_index={} items={} logged_in={}", refresh_index, items.len(), self.has_login());
                    return Ok(RawFeedPage { items, has_more: more, next_cursor: 0 });
                }
                self.log.push("tab/feed empty; fallback module/feed".into());
            }
            Err(e) => self.log.push(format!("tab/feed failed ({}); fallback module/feed", e)),
        }
        // Fallback: module feed (module_id=3003101) when tab/feed refuses or returns nothing.
        // Mirrors the official 精选 `/aweme/v2/web/module/feed/` POST (2026-12 WebView2):
        // full Edge/159 fingerprint, snake/camel awemePcRecRawData, globalwid/webid/uifid query.
        self.sync_from_jar();
        let fp = if self.fp.is_empty() { random_fp(&mut self.rng) } else { self.fp.clone() };
        let ms = if self.ms_token.is_empty() { rand_string(&mut self.rng, 107, TOKEN) } else { self.ms_token.clone() };
        let uifid = self.uifid.clone();
        let webid = self.webid.clone();
        let pull = if refresh_index <= 1 { 0 } else { 2 };
        let raw = r#"{"is_xigua_user":0,"danmaku_switch_status":0,"is_client":false}"#;
        let mut q = format!(
            "device_platform=webapp&aid=6383&channel=channel_pc_web&module_id=3003101&count=20&filterGids=&presented_ids=&refresh_index={}&refer_id=&refer_type=10&pull_type={}&awemePcRecRawData={}&Seo-Flag=0&install_time=1797685924&tag_id=&active_id=&is_active_tab=false&use_lite_type=0&xigua_user=0&pc_client_type=1&pc_libra_divert=Windows&update_version_code=170400&support_h265=1&support_dash=1&version_code=170400&version_name=17.4.0&cookie_enabled=true&screen_width=2048&screen_height=1152&browser_language=zh-CN&browser_platform=Win32&browser_name=Edge&browser_version=159.0.0.0&browser_online=true&engine_name=Blink&engine_version=159.0.0.0&os_name=Windows&os_version=10&cpu_core_num=12&device_memory=16&platform=PC&downlink=10&effective_type=4g&round_trip_time=100&webid={}&uifid={}&msToken={}",
            refresh_index,
            pull,
            query_escape(raw),
            query_escape(&webid),
            query_escape(&uifid),
            query_escape(&ms)
        );
        let sig = self.signer.sign(&q, "");
        q.push_str(&format!("&a_bogus={}&verifyFp={}&fp={}", query_escape(&sig), query_escape(&fp), query_escape(&fp)));
        let url = format!("{}/aweme/v2/web/module/feed/?{}", FEED_HOST, q);
        let cookie = self.cookie_header();
        let csrf = self.csrf_token();
        let mut headers: Vec<(&str, &str)> = vec![
            ("User-Agent", UA),
            ("Referer", "https://www.douyin.com/jingxuan"),
            ("Origin", "https://www.douyin.com"),
            ("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8"),
            ("Accept", "*/*"),
            ("Cookie", cookie.as_str()),
        ];
        if !uifid.is_empty() {
            headers.push(("uifid", uifid.as_str()));
        }
        if let Some(t) = csrf.as_deref() {
            headers.push(("x-secsdk-csrf-token", t));
        }
        let text = match self.http.post_form(&url, &headers, "") {
            Ok((200, resp)) => resp.into_string().unwrap_or_default(),
            Ok((st, _)) => return Err(format!("module/feed HTTP {}", st)),
            Err(e) => return Err(e),
        };
        if text.is_empty() {
            return Err("module/feed empty 200".into());
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("module/feed bad JSON: {}", e))?;
        let code = v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(0);
        if code != 0 {
            return Err(format!("module/feed status_code={} msg={}", code, v.get("status_msg").and_then(|x| x.as_str()).unwrap_or("")));
        }
        let items = parse_aweme_list(&v);
        let more = v.get("has_more").and_then(|x| x.as_i64()).map(|n| n != 0).unwrap_or(true);
        crate::logln!("[feed] recommend via module/feed refresh_index={} items={} logged_in={}", refresh_index, items.len(), self.has_login());
        Ok(RawFeedPage { items, has_more: more, next_cursor: 0 })
    }

    fn fetch_picks(&mut self, refresh_index: u64, tag_id: i64) -> Result<RawFeedPage, String> {
        let pull = if refresh_index <= 1 { 0 } else { 2 };
        let tag = if tag_id > 0 { format!("&tag_id={}", tag_id) } else { String::new() };
        let extra = format!(
            "module_id=3003101&count=20&refresh_index={}&refer_type=10&pull_type={}&awemePcRecRawData=%7B%22is_client%22%3Afalse%7D{}",
            refresh_index, pull, tag
        );
        let v = self.post_json_signed("/aweme/v2/web/module/feed/", &extra, "", "https://www.douyin.com/")?;
        let items = parse_aweme_list(&v);
        // has_more 兼容 bool/int；字段缺失时按「还有下一页」处理（精选自动补页遇到空页/无新条目会立刻停止）。
        let more = match v.get("has_more") {
            Some(x) => x.as_bool().or_else(|| x.as_i64().map(|n| n != 0)).unwrap_or(true),
            None => true,
        };
        if items.is_empty() && !more {
            return Err("精选暂无内容".into());
        }
        Ok(RawFeedPage { items, has_more: more, next_cursor: 0 })
    }

    fn fetch_social(&mut self, method: &str, path: &str, extra: String, cursor: i64) -> Result<RawFeedPage, String> {
        let v = if method == "GET" {
            self.get_json_signed(path, &extra, "https://www.douyin.com/")?
        } else {
            self.post_json_signed(path, &extra, "", "https://www.douyin.com/")?
        };
        let mut items = Vec::new();
        if let Some(data) = v.get("data").and_then(|x| x.as_array()) {
            for d in data {
                if let Some(a) = d.get("aweme").filter(|x| !x.is_null()) {
                    items.push(a.clone());
                } else if let Some(a) = d.get("aweme_info").filter(|x| !x.is_null()) {
                    items.push(a.clone());
                }
            }
        }
        if items.is_empty() {
            items = parse_aweme_list(&v);
        }
        let next = v.get("cursor").or_else(|| v.get("max_cursor")).and_then(|x| x.as_i64()).unwrap_or(cursor);
        let more = v.get("has_more").and_then(|x| x.as_i64()).unwrap_or(0) != 0;
        Ok(RawFeedPage { items, has_more: more, next_cursor: next })
    }

    fn fetch_posts(&mut self, sec_uid: &str, cursor: i64) -> Result<RawFeedPage, String> {
        let extra = format!(
            "sec_user_id={}&max_cursor={}&locate_query=false&show_live_replay_strategy=1&need_time_list={}&time_list_query=0&whale_cut_token=&cut_version=1&count=18&publish_video_strategy_type=2",
            query_escape(sec_uid), cursor, if cursor == 0 { 1 } else { 0 }
        );
        let referer = format!("https://www.douyin.com/user/{}", sec_uid);
        let v = self.get_json_signed("/aweme/v1/web/aweme/post/", &extra, &referer)?;
        let items = parse_aweme_list(&v);
        let next = v.get("max_cursor").or_else(|| v.get("cursor")).and_then(|x| x.as_i64()).unwrap_or(cursor);
        let more = v.get("has_more").and_then(|x| x.as_i64()).unwrap_or(0) != 0;
        Ok(RawFeedPage { items, has_more: more, next_cursor: next })
    }

    /// Search box live suggestions (抖音搜索联想). Guest-friendly, read-only.
    pub fn fetch_suggest(&mut self, keyword: &str) -> Result<Vec<String>, String> {
        let kw = keyword.trim();
        if kw.is_empty() {
            return Ok(Vec::new());
        }
        let extra = format!(
            "keyword={}&search_channel=aweme_general&source=search_box&query_correct_type=1&is_filter_search=0",
            query_escape(kw)
        );
        let referer = format!("https://www.douyin.com/search/{}", query_escape(kw));
        let v = self.get_json_signed("/aweme/v1/web/search/sug/", &extra, &referer)?;
        Ok(parse_suggest(&v))
    }

    /// 1.0.13: 抖音热搜榜（只读，游客可用）。
    pub fn fetch_hot_search(&mut self) -> Result<Vec<String>, String> {
        let extra = "device_platform=webapp&aid=6383&channel=channel_pc_web&detail_list=1";
        let v = self.get_json_signed("/aweme/v1/web/hot/search/list/", extra, "https://www.douyin.com/")?;
        let list = parse_hot_search(&v);
        self.log.push(format!("hot_search -> {} words", list.len()));
        Ok(list)
    }

fn fetch_search(&mut self, keyword: &str, offset: u64, sort_type: u8) -> Result<RawFeedPage, String> {
        self.fetch_search_full(keyword, offset, sort_type, &SearchQueryOpts::default(), None)
            .map(|r| RawFeedPage { items: r.raw_items, has_more: r.has_more, next_cursor: r.next_cursor })
    }

    fn fetch_search_full(&mut self, keyword: &str, offset: u64, sort_type: u8, opts: &SearchQueryOpts, cancel: Option<&std::sync::atomic::AtomicBool>) -> Result<RawSearchOut, String> {
        let is_cancelled = || cancel.map(|c| c.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(false);
        if sort_type >= SEARCH_GENERAL_MODE {
            return self.fetch_general_search(keyword, offset, opts, cancel);
        }
        self.sync_from_jar();
        let pub_time = if opts.publish_time.trim().is_empty() { "0" } else { opts.publish_time.trim() };
        // 视频页签：对齐官方网页 tab 搜索请求（tab_search / aweme_video_web / is_filter_search=1）。
        let base = format!(
            "search_channel=aweme_video_web&keyword={}&search_source=tab_search&query_correct_type=1&is_filter_search=1&from_group_id=&need_filter_settings=1&list_type=single&publish_time={}&sort_type={}",
            query_escape(keyword), pub_time, sort_type.min(2)
        );
        let sid0 = if self.search_sid_kw == keyword { query_escape(&self.search_sid) } else { String::new() };
        let extra = if offset == 0 {
            format!("{}&offset=0&count=20&search_id={}", base, sid0)
        } else {
            format!("{}&offset={}&count=20&search_id={}", base, offset, query_escape(&self.search_sid))
        };
        let referer = format!("https://www.douyin.com/search/{}", query_escape(keyword));
        let variants = Self::search_uifid_variants(!self.uifid.is_empty());
        let mut last_err = String::new();
        for (attempt, with_uifid) in variants.into_iter().enumerate() {
            if is_cancelled() {
                return Err("搜索已取消（新搜索已发起）".into());
            }
            let res = self.get_json_signed_search("/aweme/v1/web/search/item/", &extra, &referer, with_uifid, cancel);
            match res {
                Ok(v) => {
                    let items = parse_search_items(&v);
                    if offset == 0 {
                        self.search_sid_kw = keyword.to_string();
                        self.search_sid = v
                            .get("log_pb")
                            .and_then(|e| e.get("impr_id"))
                            .and_then(|x| x.as_str())
                            .or_else(|| v.get("extra").and_then(|e| e.get("logid")).and_then(|x| x.as_str()))
                            .unwrap_or("")
                            .to_string();
                    }
                    let raw_n = v.get("data").and_then(|x| x.as_array()).map(|a| a.len())
                        .or_else(|| v.get("aweme_list").and_then(|x| x.as_array()).map(|a| a.len()))
                        .unwrap_or(items.len()) as i64;
                    if items.is_empty() {
                        let more = search_has_more_field(&v) && raw_n > 0;
                        let cur = json_i64_loose(v.get("cursor")).filter(|c| *c > offset as i64).unwrap_or(offset as i64 + raw_n.max(1));
                        return Ok(RawSearchOut {
                            raw_items: items, has_more: more, next_cursor: if more { cur } else { 0 },
                            guide_words: parse_guide_words(&v), related_words: Vec::new(),
                        });
                    }
                    let api_cursor = json_i64_loose(v.get("cursor")).filter(|c| *c > offset as i64);
                    let next_cursor = api_cursor.unwrap_or(offset as i64 + raw_n.max(1));
                    let more = search_has_more_field(&v);
                    return Ok(RawSearchOut {
                        raw_items: items, has_more: more, next_cursor,
                        guide_words: parse_guide_words(&v), related_words: parse_related_search_words(&v),
                    });
                }
                Err(e) => {
                    last_err = format!("search attempt {} (uifid={}): {}", attempt + 1, with_uifid, e);
                }
            }
        }
        Err(last_err)
    }

    /// 综合页签搜索：`/aweme/v1/web/general/search/single/` + `search_channel=aweme_general`。
    /// 对齐官方参数（count=20、enable_history=1、guide_search/filter_selected），解析 guide_search_words 与相关词卡。
    fn fetch_general_search(&mut self, keyword: &str, offset: u64, opts: &SearchQueryOpts, cancel: Option<&std::sync::atomic::AtomicBool>) -> Result<RawSearchOut, String> {
        self.sync_from_jar();
        let search_id = if offset == 0 { String::new() } else { query_escape(&self.search_sid) };
        let fs = opts.filter_selected.trim();
        let is_filter = if fs.is_empty() { "0" } else { "1" };
        let source_kind = if opts.source.trim().is_empty() { "normal_search" } else { opts.source.trim() };
        let mut extra = format!(
            "keyword={}&search_channel=aweme_general&search_source={}&query_correct_type=1&is_filter_search={}&from_group_id=&offset={}&count=20&need_filter_settings=1&list_type=single&search_id={}&enable_history=1",
            query_escape(keyword), query_escape(source_kind), is_filter, offset, search_id
        );
        if !fs.is_empty() {
            extra.push_str(&format!("&filter_selected={}", query_escape(fs)));
        }
        let referer = format!("https://www.douyin.com/search/{}", query_escape(keyword));
        let variants = Self::search_uifid_variants(!self.uifid.is_empty());
        let mut last_err = String::new();
        for (attempt, with_uifid) in variants.into_iter().enumerate() {
            if cancel.map(|c| c.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(false) {
                return Err("搜索已取消（新搜索已发起）".into());
            }
            let res = self.get_json_signed_search("/aweme/v1/web/general/search/single/", &extra, &referer, with_uifid, cancel);
            match res {
                Ok(v) => {
                    let items = parse_search_items(&v);
                    if offset == 0 {
                        self.search_sid_kw = keyword.to_string();
                        self.search_sid = v
                            .get("log_pb")
                            .and_then(|e| e.get("impr_id"))
                            .and_then(|x| x.as_str())
                            .or_else(|| v.get("extra").and_then(|e| e.get("logid")).and_then(|x| x.as_str()))
                            .unwrap_or("")
                            .to_string();
                    }
                    // 游标兜底用服务端原始卡片数（含非视频卡槽位），避免按过滤后数量推进导致翻页重叠丢结果。
                    let raw_n = v.get("data").and_then(|x| x.as_array()).map(|a| a.len())
                        .or_else(|| v.get("aweme_list").and_then(|x| x.as_array()).map(|a| a.len()))
                        .unwrap_or(items.len()) as i64;
                    let guide_words = parse_guide_words(&v);
                    let related_words = parse_related_search_words(&v);
                    if items.is_empty() {
                        let more = search_has_more_field(&v) && raw_n > 0;
                        let cur = json_i64_loose(v.get("cursor")).filter(|c| *c > offset as i64).unwrap_or(offset as i64 + raw_n.max(1));
                        return Ok(RawSearchOut {
                            raw_items: items, has_more: more, next_cursor: if more { cur } else { 0 },
                            guide_words, related_words,
                        });
                    }
                    let api_cursor = json_i64_loose(v.get("cursor")).filter(|c| *c > offset as i64);
                    let next_cursor = api_cursor.unwrap_or(offset as i64 + raw_n.max(1));
                    let more = search_has_more_field(&v);
                    return Ok(RawSearchOut {
                        raw_items: items, has_more: more, next_cursor, guide_words, related_words,
                    });
                }
                Err(e) => {
                    last_err = format!("general search attempt {} (uifid={}): {}", attempt + 1, with_uifid, e);
                }
            }
        }
        Err(last_err)
    }

    /// 独立搜索 worker 专用入口：返回扁平化后的可播视频、游标、has_more、筛选胶囊词与相关搜索词。
    pub fn fetch_search_page(&mut self, keyword: &str, cursor: i64, sort: u8, opts: &SearchQueryOpts, cancel: Option<&std::sync::atomic::AtomicBool>) -> Result<SearchPageData, String> {
        let offset = cursor.max(0) as u64;
        let out = self.fetch_search_full(keyword, offset, sort, opts, cancel)?;
        let raw_n = out.raw_items.len();
        let items: Vec<Value> = out.raw_items.iter().filter_map(|a| parse_aweme(a)).collect();
        crate::logln!(
            "[search] parse_aweme kw_len={} cursor={} raw={} parsed={} guide={} related={}",
            keyword.len(), cursor, raw_n, items.len(), out.guide_words.len(), out.related_words.len()
        );
        Ok(SearchPageData {
            items,
            raw_count: raw_n,
            next_cursor: out.next_cursor,
            has_more: out.has_more,
            guide_words: out.guide_words,
            related_words: out.related_words,
        })
    }

    pub fn fetch_picks_page(&mut self, tag: i64, refresh_index: u64) -> Result<PicksPageData, String> {
        let t0 = std::time::Instant::now();
        let page = self.fetch_source(&FeedSource::Picks(tag), refresh_index, 0)?;
        let raw_count = page.items.len();
        let list = page.items;
        let mut videos: Vec<Value> = Vec::new();
        let mut ads_skipped = 0u32;
        let mut skip_fields: Vec<(String, u32)> = Vec::new();
        for a in &list {
            let aid = a
                .get("aweme_id")
                .map(|x| x.as_str().map(|s| s.to_string()).unwrap_or_else(|| x.to_string()))
                .unwrap_or_default();
            if let Some(reason) = skip_reason(a) {
                ads_skipped += 1;
                if let Some(e) = skip_fields.iter_mut().find(|(f, _)| f == reason) {
                    e.1 += 1;
                } else {
                    skip_fields.push((reason.to_string(), 1));
                }
                crate::logln!("[picks] skip_ad aweme_id={} reason={} is_ads={} promotion={} live={} images={}", aid, reason,
                    a.get("is_ads").and_then(|x| x.as_bool()).unwrap_or(false),
                    a.get("promotion_info").map(|x| !x.is_null()).unwrap_or(false),
                    a.get("cell_room").map(|x| !x.is_null()).unwrap_or(false),
                    a.get("images").and_then(|x| x.as_array()).map(|x| !x.is_empty()).unwrap_or(false));
                continue;
            }
            if let Some(p) = parse_aweme(a) {
                videos.push(p);
            }
        }
        crate::logln!(
            "[picks] page ok tag={} idx={} raw={} playable={} ads_skipped={} fields={:?} has_more={} ms={:.0}",
            tag, refresh_index, raw_count, videos.len(), ads_skipped, skip_fields, page.has_more,
            t0.elapsed().as_secs_f64() * 1000.0
        );
        Ok(PicksPageData { videos, has_more: page.has_more, ads_skipped, skip_fields })
    }

    /// "我的" page sources (login required): 0 = 作品, 1 = 喜欢, 2 = 收藏, 3 = 观看历史.
    pub fn fetch_mine(&mut self, tab: usize, cursor: i64) -> Result<RawFeedPage, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        fn more_of(v: &Value) -> bool {
            match v.get("has_more") {
                Some(Value::Bool(b)) => *b,
                Some(x) => x.as_i64().map(|n| n != 0).unwrap_or(false),
                None => false,
            }
        }
        let page = match tab {
            0 => {
                let sec = self.self_sec_uid()?;
                self.fetch_posts(&sec, cursor)?
            }
            1 => {
                let sec = self.self_sec_uid()?;
                let extra = format!(
                    "sec_user_id={}&max_cursor={}&min_cursor=0&whale_cut_token=&cut_version=1&count=18&publish_video_strategy_type=2",
                    query_escape(&sec), cursor
                );
                let referer = format!("https://www.douyin.com/user/{}?showTab=like", sec);
                let v = self.get_json_signed("/aweme/v1/web/aweme/favorite/", &extra, &referer)?;
                let items = parse_aweme_list(&v);
                let next = v.get("max_cursor").or_else(|| v.get("cursor")).and_then(|x| x.as_i64()).unwrap_or(cursor);
                RawFeedPage { items, has_more: more_of(&v), next_cursor: next }
            }
            2 => {
                let extra = "publish_video_strategy_type=2";
                let body = format!("count=10&cursor={}", cursor);
                let v = self.post_json_signed("/aweme/v1/web/aweme/listcollection/", extra, &body, "https://www.douyin.com/")?;
                let items = parse_aweme_list(&v);
                let next = v.get("cursor").and_then(|x| x.as_i64()).unwrap_or(cursor);
                RawFeedPage { items, has_more: more_of(&v), next_cursor: next }
            }
            3 => {
                let extra = format!("max_cursor={}&count=20", cursor);
                let v = self.get_json_signed("/aweme/v1/web/history/read/", &extra, "https://www.douyin.com/")?;
                let items = parse_aweme_list(&v);
                let next = v.get("max_cursor").and_then(|x| x.as_i64()).unwrap_or(cursor);
                RawFeedPage { items, has_more: more_of(&v), next_cursor: next }
            }
            _ => {
                let extra = format!("offset={}&count=20&list_type=0&operate_type=0", cursor.max(0));
                let v = self.get_json_signed("/aweme/v1/web/watchlater/list/", &extra, "https://www.douyin.com/")?;
                let items = parse_watchlater_items(&v);
                let next = v
                    .get("offset")
                    .or_else(|| v.get("cursor"))
                    .and_then(|x| x.as_i64().or_else(|| x.as_str().and_then(|s| s.parse().ok())))
                    .unwrap_or(cursor);
                let next = if next <= cursor { cursor + items.len() as i64 } else { next };
                RawFeedPage { items, has_more: more_of(&v), next_cursor: next }
            }
        };
        self.log.push(format!(
            "mine tab={} cursor={} -> {} items has_more={} next={}",
            tab, cursor, page.items.len(), page.has_more, page.next_cursor
        ));
        Ok(page)
    }

    /// Fetch one page for a named source. `refresh_index` starts at 1; `cursor` is the source cursor/offset.
    pub fn fetch_source(&mut self, source: &FeedSource, refresh_index: u64, cursor: i64) -> Result<RawFeedPage, String> {
        if source.needs_login() && !self.has_login() {
            return Err("请先登录".into());
        }
        let page = match source {
            FeedSource::Recommend => self.fetch_recommend(refresh_index),
            FeedSource::Picks(tag) => self.fetch_picks(refresh_index, *tag),
            FeedSource::Following => self.fetch_social(
                "GET",
                "/aweme/v1/web/follow/feed/",
                format!("cursor={}&level=1&count=20&pull_type=0&aweme_ids=&room_ids=&webcast_sdk_version=170400&webcast_version_code=170400", cursor),
                cursor,
            ),
            FeedSource::Friends => self.fetch_social(
                "POST",
                "/aweme/v1/web/familiar/feed/",
                format!("cursor={}&level=1&pull_type=0&address_book_access=2&gps_access=2", cursor),
                cursor,
            ),
            FeedSource::Mine => {
                let sec = self.self_sec_uid()?;
                self.fetch_posts(&sec, cursor)
            }
            FeedSource::Author(sec) => self.fetch_posts(sec, cursor),
            FeedSource::Search(kw, sort) => self.fetch_search(kw, cursor.max(0) as u64, *sort),
            FeedSource::Live => self.fetch_live(cursor),
        };
        match &page {
            Ok(p) => self.log.push(format!("source {} page {} -> {} items has_more={}", source.key(), refresh_index, p.items.len(), p.has_more)),
            Err(e) => self.log.push(format!("source {} page {} failed: {}", source.key(), refresh_index, e)),
        }
        page
    }

    pub fn action_digg(&mut self, aweme_id: &str, on: bool) -> Result<Value, String> {
        if !self.has_login() { return Err("请先登录".into()); }
        let body = format!("aweme_id={}&item_type=0&type={}", query_escape(aweme_id), if on { 1 } else { 0 });
        let referer = format!("https://www.douyin.com/video/{}", aweme_id);
        let kind = crate::write_queue::WriteKind::VideoLike { aweme_id: aweme_id.to_string(), on };
        let mut last_err = String::new();
        for attempt in 0..3u32 {
            match self.post_write_signed("/aweme/v1/web/commit/item/digg/", "", &body, &referer) {
                Ok(v) => {
                    let raw = serde_json::to_string(&v).unwrap_or_default();
                    match crate::write_queue::parse_write_response(&kind, &raw) {
                        Ok(v) => return Ok(v),
                        Err(e) => last_err = e, // 仅 parse_write_response 非硬错（如缺 is_digg）走到这里短退避重试；is_digg 取值不比对 on
                    }
                }
                Err(e) => return Err(e), // post_write_signed 内部已区分 8/4/5 与网络重试，外层不再叠加放大风控
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(300 + 300 * (attempt as u64)));
            }
        }
        Err(last_err)
    }

    pub fn action_collect(&mut self, aweme_id: &str, aweme_type: i64, on: bool) -> Result<Value, String> {
        if !self.has_login() { return Err("请先登录".into()); }
        let body = format!("action={}&aweme_id={}&aweme_type={}", if on { 1 } else { 0 }, query_escape(aweme_id), aweme_type);
        self.post_write_signed("/aweme/v1/web/aweme/collect/", "", &body, "https://www.douyin.com/?recommend=1")
    }

    pub fn action_comment_digg(&mut self, aweme_id: &str, cid: &str, level: u32, on: bool) -> Result<Value, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        if aweme_id.is_empty() || cid.is_empty() {
            return Err("评论点赞缺少参数".into());
        }
        // v1.0.72（U05 探针实证）：取消点赞是 digg_type=2；旧代码传 0 被服务端判 status_code=5「参数不合法」。
        // 参数放 query（官方模块 35040 与同类开源实现 SetCommentLiked 一致），body 为空；digg_type 随 a_bogus 参与签名。
        let extra = format!(
            "cid={}&aweme_id={}&digg_type={}&channel_id=0&app_name=aweme&item_type=0&level={}&enter_from=video_detail&previous_page=video_detail",
            query_escape(cid),
            query_escape(aweme_id),
            if on { 1 } else { 2 },
            level
        );
        let referer = format!("https://www.douyin.com/video/{}", aweme_id);
        self.post_write_signed("/aweme/v1/web/comment/digg", &extra, "", &referer)
    }

    /// v1.0.72（U05）：评论点踩/取消点踩，走官方 `/aweme/v1/web/comment/digg` 同一接口：
    /// digg_type=3 点踩（回读 comment/list 的 user_buried False→True 已实证）；digg_type=4 取消点踩。
    pub fn action_comment_dislike(&mut self, aweme_id: &str, cid: &str, level: u32, on: bool) -> Result<Value, String> {
        if !self.has_login() {
            return Err("请先登录".into());
        }
        if aweme_id.is_empty() || cid.is_empty() {
            return Err("评论点踩缺少参数".into());
        }
        let extra = format!(
            "cid={}&aweme_id={}&digg_type={}&channel_id=0&app_name=aweme&item_type=0&level={}&enter_from=video_detail&previous_page=video_detail",
            query_escape(cid),
            query_escape(aweme_id),
            if on { 3 } else { 4 },
            level
        );
        let referer = format!("https://www.douyin.com/video/{}", aweme_id);
        self.post_write_signed("/aweme/v1/web/comment/digg", &extra, "", &referer)
    }

    pub fn action_dislike(&mut self, aweme_id: &str) -> Result<Value, String> {
        if !self.has_login() { return Err("请先登录".into()); }
        let body = format!("aweme_id={}", query_escape(aweme_id));
        let q_extra = format!("aweme_id={}", query_escape(aweme_id));
        self.post_write_signed("/aweme/v1/web/commit/dislike/item/", &q_extra, &body, &format!("https://www.douyin.com/video/{}", aweme_id))
    }

    pub fn publish_comment(&mut self, aweme_id: &str, text: &str, reply_id: &str, reply_to_reply_id: &str, text_extra_json: &str) -> Result<Value, String> {
        if !self.has_login() { return Err("请先登录".into()); }
        let extra = "app_name=aweme&enter_from=video_detail&previous_page=video_detail";
        let mut body = format!("aweme_id={}", query_escape(aweme_id));
        if !reply_id.is_empty() {
            body.push_str(&format!("&reply_id={}", query_escape(reply_id)));
        }
        if !reply_to_reply_id.is_empty() && reply_to_reply_id != "0" && reply_to_reply_id != reply_id {
            body.push_str(&format!("&reply_to_reply_id={}", query_escape(reply_to_reply_id)));
        }
        // v1.0.72（U04）：真实 @ 提及——text_extra 结构取自线上评论回读样本：
        // {"end":6,"hashtag_id":"","hashtag_name":"","sec_uid":"…","start":0,"type":0,"user_id":"…"}
        let te = if text_extra_json.trim().is_empty() { "[]" } else { text_extra_json };
        body.push_str(&format!(
            "&comment_send_celltime=0&comment_video_celltime=0&one_level_comment_rank=-1&paste_edit_method=non_paste&text={}&text_extra={}",
            query_escape(text),
            query_escape(te)
        ));
        let referer = format!("https://www.douyin.com/video/{}", aweme_id);
        self.post_write_signed("/aweme/v1/web/comment/publish", extra, &body, &referer)
    }

    /// v1.0.72（U04）：官方评论 @ 候选列表 `/aweme/v1/web/familiar/atlist/`（scene=2&need_page=true&group_id=<aweme_id>），
    /// 取自线上 web 客户端模块 35040：T({cursor,count,needPage,groupId})。
    /// 返回 `{uid, sec_uid, nickname, avatar}` 数组（user_list 项直接就是 user 对象）。
    pub fn fetch_atlist(&mut self, aweme_id: &str) -> Result<Vec<Value>, String> {
        let extra = format!(
            "need_page=true&cursor=0&count=20&scene=2&group_id={}",
            query_escape(aweme_id)
        );
        let referer = if aweme_id.is_empty() {
            "https://www.douyin.com/".to_string()
        } else {
            format!("https://www.douyin.com/video/{}", aweme_id)
        };
        let v = self.get_json_signed("/aweme/v1/web/familiar/atlist/", &extra, &referer)?;
        let mut out = Vec::new();
        let parse_user = |u: &Value, out: &mut Vec<Value>| {
            let src = u.get("user_info").unwrap_or(u);
            let uid = flex_id(src.get("uid").unwrap_or(&Value::Null));
            let sec = src.get("sec_uid").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let nick = src.get("nickname").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if uid.is_empty() || nick.is_empty() {
                return;
            }
            let avatar = src.pointer("/avatar_thumb/url_list/0").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if out.iter().any(|x: &Value| x.get("uid").and_then(|v| v.as_str()) == Some(uid.as_str())) {
                return;
            }
            out.push(json!({ "uid": uid, "sec_uid": sec, "nickname": nick, "avatar": avatar }));
        };
        for key in ["user_list", "recently_at_user_list"] {
            if let Some(arr) = v.get(key).and_then(|x| x.as_array()) {
                for u in arr {
                    parse_user(u, &mut out);
                }
            }
        }
        Ok(out)
    }

    /// v1.0.72（U08）：用户搜索 `/aweme/v1/web/discover/search/`（type=1，实测 type 2/4/5/7 均 verify_check）。
    /// 返回 `(users, has_more, next_offset)`；user 取 user_list[].user_info。
    pub fn fetch_user_search(&mut self, keyword: &str, offset: u32) -> Result<(Vec<Value>, bool, i64), String> {
        let kw = query_escape(keyword);
        let extra = format!(
            "keyword={}&offset={}&count=10&type=1&search_source=normal_search&query_correct_type=1&is_filter_search=0",
            kw, offset
        );
        let referer = format!("https://www.douyin.com/search/{}", kw);
        let v = self.get_json_signed("/aweme/v1/web/discover/search/", &extra, &referer)?;
        let mut out = Vec::new();
        if let Some(arr) = v.get("user_list").and_then(|x| x.as_array()) {
            for it in arr {
                let Some(u) = it.get("user_info") else { continue };
                let uid = flex_id(u.get("uid").unwrap_or(&Value::Null));
                let sec = u.get("sec_uid").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let nick = u.get("nickname").and_then(|x| x.as_str()).unwrap_or("").to_string();
                if uid.is_empty() && sec.is_empty() {
                    continue;
                }
                let avatar = u.pointer("/avatar_thumb/url_list/0").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let fans = u.get("follower_count").and_then(|x| x.as_u64()).unwrap_or(0);
                let sig = u.get("signature").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let verify = u.get("custom_verify").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let unique_id = u.get("unique_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let follow_status = u.get("follow_status").and_then(|x| x.as_i64()).unwrap_or(0);
                out.push(json!({
                    "uid": uid, "sec_uid": sec, "nickname": nick, "avatar": avatar,
                    "follower_count": fans, "signature": sig, "custom_verify": verify,
                    "unique_id": unique_id, "follow_status": follow_status,
                }));
            }
        }
        let has_more = v.get("has_more").and_then(|x| x.as_i64().or_else(|| x.as_bool().map(|b| b as i64))).unwrap_or(0) != 0;
        let next = v.get("cursor").and_then(|x| x.as_i64()).unwrap_or((offset as i64) + 10);
        Ok((out, has_more, next))
    }

    /// 搜索「直播」接口 `/aweme/v1/web/live/search/`（aweme_live 通道，只读）。
    /// 返回 LiveSearchPage（items 为扁平直播间 VideoItem JSON，含 cover / live_room_id / live_online / 可用 FLV 流）。
    pub fn fetch_live_search(&mut self, keyword: &str, offset: i64, search_id: &str) -> Result<LiveSearchPage, String> {
        let kw_raw = keyword.trim();
        if kw_raw.is_empty() {
            return Ok(LiveSearchPage::default());
        }
        let kw = query_escape(kw_raw);
        let mut extra = format!(
            "search_channel=aweme_live&keyword={}&search_source=normal_search&query_correct_type=1&is_filter_search=0&from_group_id=&offset={}&count=15&list_type=single",
            kw, offset.max(0)
        );
        let sid = search_id.trim();
        if offset > 0 && !sid.is_empty() {
            extra.push_str(&format!("&search_id={}", query_escape(sid)));
        }
        let referer = format!("https://www.douyin.com/search/{}?type=live", kw);
        let v = self.get_json_signed("/aweme/v1/web/live/search/", &extra, &referer)?;
        let nil_t = v.pointer("/search_nil_info/search_nil_type").and_then(|x| x.as_str()).unwrap_or("");
        if nil_t == "need_login" {
            return Err("请先登录后再搜索直播".into());
        }
        if nil_t == "verify_check" || nil_t.contains("verify") {
            return Err("直播搜索触发安全验证，请稍后再试".into());
        }
        Ok(parse_live_search_items(&v, offset.max(0)))
    }

    /// 用户主页资料 `/aweme/v1/web/user/profile/other/`（只读）：
    /// 头像大图、昵称、账号 ID、签名、关注/粉丝/获赞/作品数、认证与 IP 属地。
    pub fn fetch_user_profile_full(&mut self, sec_uid: &str) -> Result<Value, String> {
        let sec = sec_uid.trim();
        if sec.is_empty() {
            return Err("缺少用户 sec_uid".into());
        }
        let extra = format!(
            "publish_video_strategy_type=2&source=channel_pc_web&personal_center_strategy=1&sec_user_id={}",
            query_escape(sec)
        );
        let referer = "https://www.douyin.com/";
        let v = self.get_json_signed("/aweme/v1/web/user/profile/other/", &extra, referer)?;
        let u = v.get("user").ok_or_else(|| "用户资料为空（可能设置了隐私或已注销）".to_string())?;
        let avatar_large = u.pointer("/avatar_larger/url_list/0").and_then(|x| x.as_str())
            .or_else(|| u.pointer("/avatar_medium/url_list/0").and_then(|x| x.as_str()))
            .or_else(|| u.pointer("/avatar_thumb/url_list/0").and_then(|x| x.as_str()))
            .unwrap_or("");
        let verify_custom = u.get("custom_verify").and_then(|x| x.as_str()).unwrap_or("").trim();
        let verify_ent = u.get("enterprise_verify_reason").and_then(|x| x.as_str()).unwrap_or("").trim();
        let verify = if !verify_custom.is_empty() { verify_custom } else { verify_ent };
        let mut uid_show = u.get("unique_id").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        if uid_show.is_empty() {
            uid_show = u.get("short_id").map(|x| x.as_str().map(|s| s.to_string()).unwrap_or_else(|| x.to_string())).unwrap_or_default();
            if uid_show == "0" { uid_show.clear(); }
        }
        Ok(json!({
            "nickname": u.get("nickname").and_then(|x| x.as_str()).unwrap_or(""),
            "avatar": avatar_large,
            "unique_id": uid_show,
            "signature": u.get("signature").and_then(|x| x.as_str()).unwrap_or(""),
            "custom_verify": verify,
            "ip_location": u.get("ip_location").and_then(|x| x.as_str()).unwrap_or(""),
            "follower_count": u.get("follower_count").and_then(|x| x.as_u64()).unwrap_or(0),
            "following_count": u.get("following_count").and_then(|x| x.as_u64()).unwrap_or(0),
            "total_favorited": u.get("total_favorited").and_then(|x| x.as_u64()).unwrap_or(0),
            "aweme_count": u.get("aweme_count").and_then(|x| x.as_u64()).unwrap_or(0),
            "follow_status": u.get("follow_status").and_then(|x| x.as_i64().or_else(|| x.as_bool().map(|b| b as i64))).unwrap_or(0),
            "sec_uid": sec,
        }))
    }
    /// v1.0.72（U09）：合集条目 `/aweme/v1/web/mix/aweme/`（实测：aweme_list + cursor + has_more=1/0 + item_id_to_episode）。
    pub fn fetch_mix_aweme(&mut self, mix_id: &str, cursor: i64) -> Result<RawFeedPage, String> {
        let extra = format!("mix_id={}&cursor={}&count=10", query_escape(mix_id), cursor.max(0));
        let referer = format!("https://www.douyin.com/collection/{}", mix_id);
        let v = self.get_json_signed("/aweme/v1/web/mix/aweme/", &extra, &referer)?;
        let items = v.get("aweme_list").and_then(|x| x.as_array()).cloned().unwrap_or_default();
        let has_more = v.get("has_more").and_then(|x| x.as_i64().or_else(|| x.as_bool().map(|b| b as i64))).unwrap_or(0) != 0;
        let next = v.get("cursor").and_then(|x| x.as_i64()).unwrap_or(cursor + 10);
        Ok(RawFeedPage { items, has_more, next_cursor: next })
    }

}

#[derive(Clone, Debug, Default)]
pub struct LiveSearchPage {
    pub items: Vec<Value>,
    pub next_offset: i64,
    pub has_more: bool,
    pub search_id: String,
}

fn live_room_raw_data(lives: &Value) -> Value {
    if let Some(rd) = lives.get("rawdata") {
        if let Some(s) = rd.as_str() {
            if let Ok(v) = serde_json::from_str::<Value>(s) {
                return v;
            }
        } else if rd.is_object() {
            return rd.clone();
        }
    }
    lives.clone()
}

/// 解析 `/aweme/v1/web/live/search/` 响应：data[i].lives.rawdata 为完整房间 JSON 字符串。
/// 优先用 live_room_to_item 生成带 H.264 分档流与横版封面的播放项；个别无预览流的房间保留卡片信息，
/// play_url 留空，进房时由 enter_live_room 走 FetchLiveRoom 详情拉流兜底。
pub fn parse_live_search_items(v: &Value, offset: i64) -> LiveSearchPage {
    let mut raw_items: Vec<Value> = Vec::new();
    if let Some(arr) = v.get("data").and_then(|x| x.as_array()) {
        for e in arr {
            if let Some(t) = e.get("type").and_then(|x| x.as_i64()) {
                if t != 1 { continue; }
            }
            let Some(lives) = e.get("lives") else { continue };
            if lives.is_null() { continue; }
            let room = live_room_raw_data(lives);
            let rid = {
                let s = room.get("id_str").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
                if !s.is_empty() { s } else { flex_id(room.get("id").unwrap_or(&Value::Null)) }
            };
            if rid.is_empty() { continue; }
            if room.get("status").and_then(|x| x.as_i64()) == Some(4) { continue; }
            let online = room.get("user_count").and_then(|x| x.as_u64())
                .filter(|n| *n > 0)
                .or_else(|| room.pointer("/stats/total_user").and_then(|x| x.as_u64()))
                .unwrap_or(0);
            let mut item = live_room_to_item(&room).unwrap_or_else(|| {
                let cover = room.pointer("/cover/url_list/0").and_then(|x| x.as_str())
                    .or_else(|| room.pointer("/room_cover/url_list/0").and_then(|x| x.as_str()))
                    .unwrap_or("");
                let author = room.pointer("/owner/nickname").and_then(|x| x.as_str()).unwrap_or("主播");
                let avatar = room.pointer("/owner/avatar_thumb/url_list/0").and_then(|x| x.as_str()).unwrap_or("");
                let title = room.get("title").and_then(|x| x.as_str()).unwrap_or("").trim();
                let desc = if title.is_empty() { format!("{} 正在直播", author) } else { format!("直播中 · {}", title) };
                let owner_sec = room.pointer("/owner/sec_uid").and_then(|x| x.as_str()).unwrap_or("");
                let owner_uid = room.get("id").map(|idv| flex_id(idv)).unwrap_or_default();
                json!({
                    "aweme_id": format!("live_{}", rid),
                    "desc": desc,
                    "cover": cover,
                    "author": author,
                    "author_avatar": avatar,
                    "author_sec_uid": owner_sec,
                    "author_uid": owner_uid,
                    "aweme_type": 0,
                    "create_time": 0,
                    "duration_ms": 0,
                    "play_url": "",
                    "play_backup_urls": [],
                    "gears": [],
                    "digg_count": 0,
                    "live_room": true,
                    "live_room_id": rid,
                    "live_online": online,
                    "live_tiers": [],
                    "follow_status": crate::live::room_follow_status(&room),
                })
            });
            if item.is_object() {
                item["live_room"] = json!(true);
                item["live_room_id"] = json!(rid);
                item["aweme_id"] = json!(format!("live_{}", rid));
                if online > 0 {
                    item["live_online"] = json!(online);
                }
            }
            raw_items.push(item);
        }
    }
    let mut uniq: Vec<Value> = Vec::with_capacity(raw_items.len());
    for it in raw_items {
        let rid = it.get("live_room_id").and_then(|x| x.as_str()).unwrap_or("");
        if !uniq.iter().any(|u| u.get("live_room_id").and_then(|x| x.as_str()).unwrap_or("") == rid) {
            uniq.push(it);
        }
    }
    let has_more_raw = v.get("has_more").and_then(|x| x.as_i64().or_else(|| x.as_bool().map(|b| b as i64))).unwrap_or(0) != 0;
    let mut next_offset = v.get("cursor")
        .and_then(|x| x.as_i64().or_else(|| x.as_str().and_then(|s| s.trim().parse::<i64>().ok())))
        .unwrap_or(offset + uniq.len().max(1) as i64);
    if next_offset <= offset {
        next_offset = if uniq.is_empty() { offset } else { offset + uniq.len() as i64 };
    }
    let has_more = has_more_raw && !uniq.is_empty();
    let search_id = v.pointer("/extra/logid").and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| v.pointer("/log_pb/impr_id").and_then(|x| x.as_str()))
        .unwrap_or("")
        .to_string();
    LiveSearchPage { items: uniq, next_offset, has_more, search_id }
}
/// 用户对象（discover/search 的 user_info 或 profile/other 的 user）→ 正在直播的直播间条目。
/// `room_id_str` 非空非 "0" 才表示在播；`room_data` 是内嵌完整房间（含分档拉流地址）的 JSON 字符串/对象，
/// 把 user_info 的主播身份与房间数据合并后交给 `live_room_to_item`，产出与 live/search 同形的直播间条目。
fn user_room_item(u: &Value) -> Option<Value> {
    let mut rid = u.get("room_id_str").map(|x| flex_id(x)).unwrap_or_default();
    if rid.is_empty() || rid == "0" {
        rid = u.get("room_id").map(|x| flex_id(x)).unwrap_or_default();
    }
    if rid.is_empty() || rid == "0" {
        return None; // 未开播用户
    }
    let nickname = u.get("nickname").and_then(|x| x.as_str()).unwrap_or("抖音主播").to_string();
    let avatar = u.pointer("/avatar_thumb/url_list/0").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let sec = u.get("sec_uid").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let uid = u.get("uid").map(|x| flex_id(x)).unwrap_or_default();
    let sig: String = u.get("signature").and_then(|x| x.as_str()).unwrap_or("").trim().chars().take(40).collect();
    let mut room = match u.get("room_data") {
        Some(Value::String(s)) if !s.trim().is_empty() => serde_json::from_str::<Value>(s.as_str()).unwrap_or(Value::Null),
        Some(obj @ Value::Object(_)) => obj.clone(),
        _ => Value::Null,
    };
    if !room.is_object() {
        room = json!({});
    }
    if room.get("id_str").and_then(|x| x.as_str()).map(|s| s.is_empty()).unwrap_or(true) {
        room["id_str"] = json!(rid);
    }
    if room.get("id").map(|x| flex_id(x)).unwrap_or_default().is_empty() {
        room["id"] = json!(rid);
    }
    if room.get("title").and_then(|x| x.as_str()).map(|s| s.trim().is_empty()).unwrap_or(true) && !sig.is_empty() {
        room["title"] = json!(sig);
    }
    if !room.get("owner").map(|o| o.is_object()).unwrap_or(false) {
        room["owner"] = json!({});
    }
    if let Some(owner) = room.get_mut("owner").and_then(|o| o.as_object_mut()) {
        let need = |owner: &serde_json::Map<String, Value>, k: &str| {
            owner.get(k).map(|x| x.is_null() || x.as_str().map(|s| s.is_empty()).unwrap_or(false)).unwrap_or(true)
        };
        if need(owner, "nickname") {
            owner.insert("nickname".to_string(), json!(nickname));
        }
        if need(owner, "sec_uid") {
            owner.insert("sec_uid".to_string(), json!(sec));
        }
        if need(owner, "id_str") {
            owner.insert("id_str".to_string(), json!(uid));
        }
        let has_avatar = owner
            .get("avatar_thumb")
            .and_then(|a| a.pointer("/url_list/0"))
            .and_then(|x| x.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if !has_avatar {
            owner.insert("avatar_thumb".to_string(), json!({"url_list": [avatar]}));
        }
    }
    let online = room.get("user_count").and_then(|x| x.as_u64()).unwrap_or(0);
    let avatar_fallback = room.pointer("/owner/avatar_thumb/url_list/0").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let mut item = live_room_to_item(&room).unwrap_or_else(|| {
        let title = room.get("title").and_then(|x| x.as_str()).unwrap_or("").trim();
        let desc = if title.is_empty() { format!("{} 正在直播", nickname) } else { format!("直播中 · {}", title) };
        json!({
            "aweme_id": format!("live_{}", rid),
            "desc": desc,
            "cover": avatar_fallback,
            "author": nickname,
            "author_avatar": avatar_fallback,
            "author_sec_uid": sec,
            "author_uid": uid,
            "aweme_type": 0,
            "create_time": 0,
            "duration_ms": 0,
            "play_url": "",
            "play_backup_urls": [],
            "gears": [],
            "digg_count": 0,
            "live_room": true,
            "live_room_id": rid,
            "live_online": online,
            "live_tiers": [],
        })
    });
    if item.is_object() {
        item["live_room"] = json!(true);
        item["live_room_id"] = json!(rid);
        item["aweme_id"] = json!(format!("live_{}", rid));
        if online > 0 {
            item["live_online"] = json!(online);
        }
        if let Some(fs) = u.get("follow_status").and_then(|x| x.as_i64().or_else(|| x.as_bool().map(|b| b as i64))) {
            item["follow_status"] = json!(fs);
        }
    }
    Some(item)
}

/// 未开播的匹配用户 → 占位条目（仅头像/昵称/签名，`live_room=false`、无房间号），
/// 供「搜索主播」里展示「未开播」状态，点击不会加入多屏。
fn user_offline_item(u: &Value) -> Value {
    let nickname = u.get("nickname").and_then(|x| x.as_str()).unwrap_or("抖音主播").to_string();
    let avatar = u.pointer("/avatar_thumb/url_list/0").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let sec = u.get("sec_uid").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let uid = u.get("uid").map(|x| flex_id(x)).unwrap_or_default();
    let sig: String = u.get("signature").and_then(|x| x.as_str()).unwrap_or("").trim().chars().take(40).collect();
    let idkey = if !uid.is_empty() && uid != "0" { uid.clone() } else { sec.clone() };
    json!({
        "aweme_id": format!("user_{}", idkey),
        "desc": sig,
        "author": nickname,
        "author_avatar": avatar,
        "author_sec_uid": sec,
        "author_uid": uid,
        "aweme_type": 0,
        "live_room": false,
        "live_room_id": "",
        "live_online": 0,
    })
}

/// 按主播名搜索（`/aweme/v1/web/discover/search/` type=1，稳定可用）。
/// 命中用户里正在直播的 → 直播间条目；`include_offline=true` 时未开播的匹配用户也生成「未开播」占位条目。
pub fn fetch_live_search_users(st: &mut FeedState, keyword: &str, include_offline: bool) -> Result<Vec<Value>, String> {
    let kw_raw = keyword.trim();
    if kw_raw.is_empty() {
        return Ok(Vec::new());
    }
    let kw = query_escape(kw_raw);
    let extra = format!(
        "keyword={}&offset=0&count=10&type=1&search_source=normal_search&query_correct_type=1&is_filter_search=0",
        kw
    );
    let referer = format!("https://www.douyin.com/search/{}", kw);
    // 搜索接口有风控采样：verify_check 时小退避重试一次，仍被拦则显式报错（避免误报“没有找到”）
    let mut v = Value::Null;
    for attempt in 0..2u32 {
        let got = st.get_json_signed("/aweme/v1/web/discover/search/", &extra, &referer)?;
        let nil_type = got.pointer("/search_nil_info/search_nil_type").and_then(|x| x.as_str()).unwrap_or("");
        if nil_type == "verify_check" {
            if attempt == 0 {
                std::thread::sleep(std::time::Duration::from_millis(700));
                continue;
            }
            return Err("直播搜索触发安全验证，请稍后再试".to_string());
        }
        v = got;
        break;
    }
    let mut out: Vec<Value> = Vec::new();
    let Some(list) = v.get("user_list").and_then(|x| x.as_array()) else { return Ok(out) };
    for it in list {
        let Some(u) = it.get("user_info") else { continue };
        let item = match user_room_item(u) {
            Some(live) => live,
            None if include_offline => user_offline_item(u),
            None => continue,
        };
        let key = item.get("aweme_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
        if key.is_empty() || out.iter().any(|x| x.get("aweme_id").and_then(|a| a.as_str()) == Some(key.as_str())) {
            continue;
        }
        out.push(item);
        if out.len() >= 10 {
            break;
        }
    }
    Ok(out)
}

/// 按 sec_uid 查主播当前是否在播（`/aweme/v1/web/user/profile/other/` 的 user 自带实时 `room_id_str` / `room_data`）。
/// 在播 → Ok(Some(直播间条目))；未开播 → Ok(None)。
/// 该接口网关对 a_bogus 采样放行（单次约三到四成成功、偶发空 200），get_json_signed 内部 3 次尝试之外再补两轮退避，提高判定成功率。
pub fn fetch_user_live_item(st: &mut FeedState, sec_uid: &str) -> Result<Option<Value>, String> {
    let sec = sec_uid.trim();
    if sec.is_empty() {
        return Ok(None);
    }
    let extra = format!(
        "publish_video_strategy_type=2&source=channel_pc_web&personal_center_strategy=1&sec_user_id={}",
        query_escape(sec)
    );
    let mut last_err = String::new();
    for round in 0..3u32 {
        match st.get_json_signed("/aweme/v1/web/user/profile/other/", &extra, "https://www.douyin.com/") {
            Ok(v) => {
                let u = v.get("user").cloned().unwrap_or(Value::Null);
                if u.is_object() {
                    return Ok(user_room_item(&u));
                }
                last_err = "用户资料为空".into();
            }
            Err(e) => last_err = e,
        }
        if round < 2 {
            std::thread::sleep(std::time::Duration::from_millis(500 + 300 * (round as u64)));
        }
    }
    Err(last_err)
}

fn flex_id(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn first_id(vals: &[String]) -> String {
    for s in vals {
        if !s.is_empty() && s != "0" {
            return s.clone();
        }
    }
    String::new()
}

fn notice_user(u: &Value) -> (String, String) {
    let name = u.get("nickname").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let avatar = u.pointer("/avatar_thumb/url_list/0").and_then(|x| x.as_str()).unwrap_or("").to_string();
    (name, avatar)
}

fn parse_unread(v: &Value) -> u32 {
    let mut n: i64 = 0;
    if let Some(groups) = v.get("notice_count").and_then(|x| x.as_array()) {
        for g in groups {
            n += g.get("count").and_then(|x| x.as_i64()).unwrap_or(0).max(0);
        }
    }
    n.clamp(0, 9999) as u32
}

fn parse_notices(v: &Value) -> Vec<NoticeEntry> {
    let mut out = Vec::new();
    let list = match v.get("notice_list_v2").and_then(|x| x.as_array()) {
        Some(l) => l,
        None => return out,
    };
    for x in list {
        let ty = x.get("type").and_then(|x| x.as_i64()).unwrap_or(0);
        let mut e = NoticeEntry::default();
        e.id = x.get("nid_str").and_then(|x| x.as_str()).map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| x.get("nid").map(flex_id))
            .unwrap_or_default();
        e.time = x.get("create_time").and_then(|x| x.as_i64()).unwrap_or(0);
        match ty {
            41 => {
                e.kind = "like".into();
                let digg = x.get("digg").cloned().unwrap_or(Value::Null);
                let froms = digg.get("from_user").and_then(|x| x.as_array()).cloned().unwrap_or_default();
                if let Some(f) = froms.first() {
                    let (n, a) = notice_user(f);
                    e.user = if froms.len() > 1 { format!("{} 等{}人", n, froms.len()) } else { n };
                    e.avatar = a;
                }
                let dtyp = digg.get("digg_type").and_then(|x| x.as_i64()).unwrap_or(1);
                let cm = digg.get("comment").cloned().unwrap_or(Value::Null);
                if dtyp == 3 {
                    e.action = "赞了你的评论".into();
                    e.text = cm.get("text").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    e.video_id = first_id(&[
                        flex_id(x.get("aweme_id").unwrap_or(&Value::Null)),
                        flex_id(cm.get("aweme_id").unwrap_or(&Value::Null)),
                        flex_id(digg.pointer("/aweme/aweme_id").unwrap_or(&Value::Null)),
                    ]);
                } else {
                    e.action = "赞了你的作品".into();
                    e.text = digg.pointer("/aweme/desc").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    e.video_id = first_id(&[
                        flex_id(x.get("aweme_id").unwrap_or(&Value::Null)),
                        flex_id(digg.pointer("/aweme/aweme_id").unwrap_or(&Value::Null)),
                    ]);
                }
            }
            31 => {
                e.kind = "comment".into();
                let holder = x.get("comment").cloned().unwrap_or(Value::Null);
                let cm = holder.get("comment").filter(|c| c.is_object()).unwrap_or(&holder);
                let root = holder.get("level1_comment").unwrap_or(&Value::Null);
                let reply = holder.get("reply_comment").unwrap_or(&Value::Null);
                let mut user = cm.get("user").cloned().unwrap_or(Value::Null);
                if user.is_null() || user.get("nickname").map(|n| n.is_null()).unwrap_or(true) {
                    let ru = reply.get("user").cloned().unwrap_or(Value::Null);
                    let ou = root.get("user").cloned().unwrap_or(Value::Null);
                    if !ru.is_null() { user = ru; } else { user = ou; }
                }
                let (n, a) = notice_user(&user);
                e.user = n;
                e.avatar = a;
                let mut text = cm.get("text").and_then(|x| x.as_str()).unwrap_or("").to_string();
                if text.is_empty() {
                    text = reply.get("text").and_then(|x| x.as_str()).unwrap_or("").to_string();
                }
                if text.is_empty() {
                    text = root.get("text").and_then(|x| x.as_str()).unwrap_or("").to_string();
                }
                e.text = text;
                let ctype = holder.get("comment_type").and_then(|x| x.as_i64())
                    .or_else(|| x.get("comment_type").and_then(|x| x.as_i64())).unwrap_or(0);
                e.action = if ctype == 2 { "回复了你的评论".into() } else { "评论了你的作品".into() };
                e.video_id = first_id(&[
                    flex_id(x.get("aweme_id").unwrap_or(&Value::Null)),
                    flex_id(cm.get("aweme_id").unwrap_or(&Value::Null)),
                    flex_id(holder.pointer("/aweme/aweme_id").unwrap_or(&Value::Null)),
                    flex_id(root.get("aweme_id").unwrap_or(&Value::Null)),
                    flex_id(reply.get("aweme_id").unwrap_or(&Value::Null)),
                ]);
            }
            33 => {
                e.kind = "follow".into();
                let u = x.pointer("/follow/from_user").cloned().unwrap_or(Value::Null);
                let (n, a) = notice_user(&u);
                e.user = n;
                e.avatar = a;
                e.action = "关注了你".into();
            }
            _ => continue,
        }
        out.push(e);
    }
    out
}

pub(crate) fn pb_varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn pb_key(out: &mut Vec<u8>, field: u64, wire: u64) {
    pb_varint((field << 3) | wire, out);
}

pub(crate) fn pb_uint(out: &mut Vec<u8>, field: u64, v: u64) {
    pb_key(out, field, 0);
    pb_varint(v, out);
}

pub(crate) fn pb_bytes(out: &mut Vec<u8>, field: u64, data: &[u8]) {
    pb_key(out, field, 2);
    pb_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

fn pb_str(out: &mut Vec<u8>, field: u64, s: &str) {
    pb_bytes(out, field, s.as_bytes());
}

/// 构造 `/v3/conversation/mark_read` 的 `MarkConversationReadRequestBody` 字节。
/// 字段号已按官方前端 protobuf 定义核对：1 conv_id、2 short_id、3 conv_type、
/// 4 read_message_index、5 conv_unread_count、6 total_unread_count、8 read_badge_count、
/// 11 mute_read_badge_count_infos（子消息 1 message_type、2 read_badge_count）。
fn build_mark_read_body(
    conv_id: &str,
    conv_type: i32,
    short_id: i64,
    read_index: i64,
    conv_unread_count: u32,
    total_unread_count: u32,
) -> Vec<u8> {
    let mut body = Vec::new();
    pb_str(&mut body, 1, conv_id);
    pb_uint(&mut body, 2, short_id.max(0) as u64);
    pb_uint(&mut body, 3, conv_type.max(0) as u64);
    pb_uint(&mut body, 4, read_index.max(0) as u64);
    pb_uint(&mut body, 5, conv_unread_count as u64);
    pb_uint(&mut body, 6, total_unread_count as u64);
    pb_uint(&mut body, 8, 0);
    let mut mute = Vec::new();
    pb_uint(&mut mute, 1, 50);
    pb_uint(&mut mute, 2, 0);
    pb_bytes(&mut body, 11, &mute);
    body
}

pub(crate) struct PbField {
    pub(crate) n: u64,
    pub(crate) v: u64,
    pub(crate) raw: Vec<u8>,
}

fn pb_read_varint(b: &[u8], mut i: usize) -> Result<(u64, usize), String> {
    let mut out: u64 = 0;
    let mut shift = 0u32;
    loop {
        if i >= b.len() || shift > 63 {
            return Err("pb varint overrun".into());
        }
        let c = b[i];
        i += 1;
        out |= ((c & 0x7f) as u64) << shift;
        if c & 0x80 == 0 {
            return Ok((out, i));
        }
        shift += 7;
    }
}

pub(crate) fn pb_fields(b: &[u8]) -> Result<Vec<PbField>, String> {
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < b.len() {
        let (key, ni) = pb_read_varint(b, i)?;
        i = ni;
        let n = key >> 3;
        let wire = key & 7;
        match wire {
            0 => {
                let (v, ni) = pb_read_varint(b, i)?;
                i = ni;
                out.push(PbField { n, v, raw: Vec::new() });
            }
            2 => {
                let (len, ni) = pb_read_varint(b, i)?;
                i = ni;
                let len = len as usize;
                if i + len > b.len() {
                    return Err("pb length overrun".into());
                }
                out.push(PbField { n, v: 0, raw: b[i..i + len].to_vec() });
                i += len;
            }
            1 => {
                if i + 8 > b.len() { return Err("pb fixed64 overrun".into()); }
                i += 8;
            }
            5 => {
                if i + 4 > b.len() { return Err("pb fixed32 overrun".into()); }
                i += 4;
            }
            _ => return Err(format!("pb wire {}", wire)),
        }
    }
    Ok(out)
}


fn pb_sub(f: &PbField) -> Option<Vec<PbField>> {
    if f.raw.is_empty() { return None; }
    pb_fields(&f.raw).ok()
}

fn pb_text(f: &PbField) -> String {
    String::from_utf8_lossy(&f.raw).to_string()
}

fn urls_first(v: Option<&Value>) -> String {
    v.and_then(|u| u.get("url_list")).and_then(|l| l.as_array()).and_then(|a| a.iter().find_map(|x| x.as_str())).unwrap_or("").to_string()
}

fn json_str(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) {
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    String::new()
}

fn json_i64(v: &Value, keys: &[&str]) -> i64 {
    for k in keys {
        if let Some(x) = v.get(*k) {
            if let Some(n) = x.as_i64() { return n; }
            if let Some(n) = x.as_f64() { return n as i64; }
            if let Some(s) = x.as_str().and_then(|s| s.parse::<i64>().ok()) { return s; }
        }
    }
    0
}

fn parse_participant(raw: &[u8]) -> Option<(i64, i32, String)> {
    let fs = pb_fields(raw).ok()?;
    let mut uid = 0i64;
    let mut role = 0i32;
    let mut sec = String::new();
    for f in fs {
        match f.n {
            1 => uid = f.v as i64,
            3 => role = f.v as i32,
            5 => sec = pb_text(&f),
            _ => {}
        }
    }
    if uid == 0 && sec.is_empty() { return None; }
    Some((uid, role, sec))
}

fn parse_member(raw: &[u8]) -> Option<ImMember> {
    let (uid, role, sec) = parse_participant(raw)?;
    Some(ImMember { uid, sec_uid: sec, role, ..Default::default() })
}

/// 解析 2043 init 响应里的单条会话条目：字段 1=ConversationInfoV2，字段 2=重复 MessageBody（最近若干条）。
fn parse_im_emojis(v: &Value) -> Vec<ImEmoji> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Some(list) = v.get("emoji_list").and_then(|x| x.as_array()) else {
        return out;
    };
    for e in list {
        if e.get("hide").and_then(|x| x.as_i64()).unwrap_or(0) != 0 {
            continue;
        }
        let name = e.get("display_name").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        if name.is_empty() || !seen.insert(name.clone()) {
            continue;
        }
        let eu = e.get("emoji_url");
        let url = urls_first(eu);
        if url.is_empty() {
            continue;
        }
        let uri = eu.and_then(|x| x.get("uri")).and_then(|x| x.as_str()).unwrap_or("").to_string();
        out.push(ImEmoji { name, uri, url });
    }
    out
}

fn parse_chat_entries_from_init(body: &[u8], my_uid: i64) -> Result<Vec<ChatEntry>, String> {
    let fs = pb_fields(body)?;
    let mut out = Vec::new();
    for f in fs.iter().filter(|f| f.n == 1) {
        if let Some(ch) = parse_chat_entry(&f.raw, my_uid) {
            out.push(ch);
        }
    }
    Ok(out)
}

fn parse_chat_entry(entry: &[u8], my_uid: i64) -> Option<ChatEntry> {
    let parts = pb_fields(entry).ok()?;
    let mut ch = ChatEntry::default();
    let mut my_uid = my_uid;
    let mut parts_page_uid = 0i64;
    let mut parts_page_sec = String::new();
    let mut info_raw: Vec<u8> = Vec::new();
    let mut msg_raws: Vec<Vec<u8>> = Vec::new();
    for p in parts {
        if p.n == 1 && !p.raw.is_empty() {
            info_raw = p.raw;
        } else if p.n == 2 && !p.raw.is_empty() {
            msg_raws.push(p.raw);
        }
    }
    if info_raw.is_empty() {
        return None;
    }
    let info = pb_fields(&info_raw).ok()?;
    let mut raw_icon = String::new();
    for x in &info {
        match x.n {
            1 => ch.id = pb_text(x),
            2 => ch.short_id = x.v as i64,
            3 => ch.conv_type = x.v as i32,
            4 => ch.ticket = pb_text(x),
            6 => {
                if let Some(people) = pb_sub(x) {
                    for who in people.iter().filter(|w| w.n == 1) {
                        if let Some((uid, role, sec)) = parse_participant(&who.raw) {
                            if role == 1 && uid != 0 {
                                ch.owner_uid = uid;
                                ch.owner_sec = sec.clone();
                            }
                            if uid == my_uid && my_uid != 0 {
                                // 自己
                            } else if parts_page_uid == 0 && (uid != 0 || !sec.is_empty()) {
                                parts_page_uid = uid;
                                parts_page_sec = sec;
                            }
                        }
                    }
                }
            }
            7 => ch.participants = x.v as u32,
            // 字段 10 不是服务端未读数：群聊/单聊里它可能长期保留历史总量，
            // 与 get_read_index 的已读游标严重矛盾；未读改由最新消息序号与本人已读序号计算。
            10 => {}
            20 => {
                // 当前用户在会话里的身份，可用作 my_uid 的兜底
                if let Some((uid, _, _)) = parse_participant(&x.raw) {
                    if my_uid == 0 {
                        my_uid = uid;
                    }
                }
            }
            50 => {
                if let Some(core) = pb_sub(x) {
                    for y in core {
                        match y.n {
                            5 if !y.raw.is_empty() => {
                                let nm = pb_text(&y);
                                if !nm.is_empty() && std::str::from_utf8(&y.raw).is_ok() {
                                    ch.name = nm;
                                }
                            }
                            6 if !y.raw.is_empty() => {
                                if let Ok(s) = std::str::from_utf8(&y.raw) {
                                    ch.desc = s.to_string();
                                }
                            }
                            7 if !y.raw.is_empty() => {
                                raw_icon = pb_text(&y);
                            }
                            8 if !y.raw.is_empty() => {
                                if let Ok(s) = std::str::from_utf8(&y.raw) {
                                    let t = s.trim();
                                    if !t.is_empty() && !t.chars().any(|c| c.is_control()) {
                                        ch.notice = t.to_string();
                                    }
                                }
                            }
                            _ => {
                                // 扩展 map: {1: key, 2: value}
                                if !y.raw.is_empty() {
                                    if let Some(kv) = pb_fields(&y.raw).ok() {
                                        let mut k = String::new();
                                        let mut v = String::new();
                                        for z in kv {
                                            if z.n == 1 { k = pb_text(&z); }
                                            if z.n == 2 { v = pb_text(&z); }
                                        }
                                        if k.contains("ai") && (v == "1" || v == "true") {
                                            ch.is_ai = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            51 => {
                if let Some(st) = pb_sub(x) {
                    let mut cur = SelfReadCursor::default();
                    let mut saw_read = false;
                    for y in st {
                        match y.n {
                            5 => { cur.read_index = y.v as i64; saw_read = true; }
                            6 => ch.muted = y.v != 0,
                            7 => ch.pinned = y.v != 0,
                            14 => { cur.read_seq = y.v as i64; saw_read = true; }
                            _ => {}
                        }
                    }
                    if saw_read {
                        ch.self_read = Some(cur);
                    }
                }
            }
            _ => {}
        }
    }
    if ch.id.is_empty() {
        return None;
    }
    if ch.conv_type == 0 {
        // cid 形如 0:<type>:<uid1>:<uid2>
        let seg: Vec<&str> = ch.id.split(':').collect();
        if seg.len() >= 2 {
            ch.conv_type = seg[1].parse().unwrap_or(0);
        }
    }
    if !raw_icon.is_empty() && std::str::from_utf8(raw_icon.as_bytes()).is_ok() {
        ch.avatar = raw_icon;
    }
    if ch.conv_type == 1 {
        ch.peer_uid = parts_page_uid;
        ch.peer_sec = parts_page_sec;
        if ch.peer_uid == 0 || (my_uid != 0 && ch.peer_uid == my_uid) {
            let seg: Vec<&str> = ch.id.split(':').collect();
            if seg.len() >= 4 {
                let a = seg[2].parse::<i64>().unwrap_or(0);
                let b = seg[3].parse::<i64>().unwrap_or(0);
                if a != 0 && a != my_uid { ch.peer_uid = a; }
                else if b != 0 && b != my_uid { ch.peer_uid = b; }
            }
        }
    } else {
        ch.peer_sec.clear();
        ch.peer_uid = 0;
    }
    let mut msgs: Vec<ImMsg> = msg_raws.iter().filter_map(|r| parse_msg_body(r, my_uid)).collect();
    // 会话条目里的最后一条消息索引；点开会话上报已读时作为 read_message_index。
    ch.last_msg_index = msgs.iter().map(|m| m.idx).max().unwrap_or(0);
    ch.last_msg_seq = msgs.iter().map(|m| m.seq).max().unwrap_or(0);
    if let Some(last) = msgs.iter().max_by_key(|m| (m.seq, m.time_ms, m.idx)) {
        ch.last_msg_sender_uid = last.sender_uid;
    }
    if my_uid != 0 && ch.last_msg_sender_uid == my_uid {
        ch.unread = 0;
    } else if let Some(cur) = ch.self_read {
        ch.unread = unread_count_from_messages(&msgs, cur, ch.last_msg_seq, ch.last_msg_index);
    }
    msgs.sort_by(|a, b| a.time_ms.cmp(&b.time_ms));
    let mut latest: Option<ImMsg> = None;
    for m in msgs.into_iter() {
        if m.kind == ImMsgKind::Hidden { continue; }
        if latest.as_ref().map(|l| m.time_ms >= l.time_ms).unwrap_or(true) {
            latest = Some(m);
        }
    }
    if let Some(m) = latest {
        ch.time = m.time_ms / 1000;
        ch.last_sender_sec = if m.is_self { String::new() } else { m.sender_sec.clone() };
        ch.preview = match m.kind {
            ImMsgKind::Text => {
                let t = m.text.trim();
                if t.is_empty() { "[消息]".into() } else { t.chars().take(60).collect() }
            }
            ImMsgKind::Image => "[图片]".into(),
            ImMsgKind::VideoCard => "[视频]".into(),
            ImMsgKind::LiveCard => "[直播]".into(),
            ImMsgKind::Emoji => if m.text.trim().is_empty() { "[表情]".into() } else { m.text.trim().to_string() },
            ImMsgKind::Notice => String::new(),
            _ => "[消息]".into(),
        };
    }
    Some(ch)
}

/// 解析单条 MessageBody（MessageBody 字段见探明笔记）。
pub(crate) fn parse_msg_body(raw: &[u8], my_uid: i64) -> Option<ImMsg> {
    let fs = pb_fields(raw).ok()?;
    let mut m = ImMsg::default();
    let mut content_raw: Vec<u8> = Vec::new();
    for f in fs {
        match f.n {
            3 => m.id = f.v as i64,
            4 => m.idx = f.v as i64,
            6 => m.mtype = f.v as i32,
            7 => m.sender_uid = f.v as i64,
            8 if !f.raw.is_empty() => content_raw = f.raw,
            9 if !f.raw.is_empty() => {
                if let Ok(kvs) = pb_fields(&f.raw) {
                    let mut k = String::new();
                    let mut val = String::new();
                    for z in kvs {
                        match z.n {
                            1 if !z.raw.is_empty() => k = pb_text(&z),
                            2 if !z.raw.is_empty() => val = pb_text(&z),
                            2 => val = z.v.to_string(),
                            _ => {}
                        }
                    }
                    if k.contains("do_not_increase_unread") && (val == "true" || val == "1") {
                        m.no_unread_increase = true;
                    }
                }
            }
            10 => m.time_ms = f.v as i64,
            14 if !f.raw.is_empty() => m.sender_sec = pb_text(&f),
            17 => m.seq = f.v as i64,
            _ => {}
        }
    }
    m.is_self = my_uid != 0 && m.sender_uid == my_uid;
    parse_msg_content(&mut m, &content_raw);
    Some(m)
}

fn parse_msg_content(m: &mut ImMsg, raw: &[u8]) {
    let v: Value = if raw.is_empty() { Value::Null } else { serde_json::from_slice(raw).unwrap_or(Value::Null) };
    let awe = json_i64(&v, &["aweType", "awe_type"]);
    let text = json_str(&v, &["text"]);
    let item_id = json_str(&v, &["itemId", "item_id", "aweme_id"]);
    let room_id = json_str(&v, &["room_id", "roomId"]);
    // 居中系统提示
    if m.mtype == 1001 || awe == 100149 || v.get("locale_resources").is_some() {
        let mut t = String::new();
        if let Some(arr) = v.get("locale_resources").and_then(|x| x.as_array()) {
            for it in arr {
                let s = json_str(it, &["text", "template"]);
                if !s.is_empty() { t = s; break; }
            }
        }
        if t.is_empty() {
            t = json_str(&v, &["active_notice", "tips", "template"]);
        }
        if let Some(ext) = v.get("content_ext") {
            if t.is_empty() { t = json_str(ext, &["active_notice", "notice", "text"]); }
        }
        if t.is_empty() { t = text.clone(); }
        if t.is_empty() {
            m.kind = ImMsgKind::Hidden;
        } else {
            m.kind = ImMsgKind::Notice;
            m.text = t;
        }
        return;
    }
    // 图片
    if m.mtype == 27 || v.get("resource_url").is_some() {
        let ru = v.get("resource_url");
        let mut u = urls_first(ru.and_then(|r| r.get("large_url_list")));
        if u.is_empty() { u = urls_first(ru.and_then(|r| r.get("medium_url_list"))); }
        if u.is_empty() { u = urls_first(ru.and_then(|r| r.get("url_list"))); }
        let ru2 = ru.and_then(|r| r.get("origin_url_list")).unwrap_or(&Value::Null);
        if u.is_empty() { u = urls_first(Some(ru2)); }
        m.kind = ImMsgKind::Image;
        m.image_url = u;
        m.width = json_i64(&v, &["cover_width", "width", "w"]) as f32;
        m.height = json_i64(&v, &["cover_height", "height", "h"]) as f32;
        if m.width <= 1.0 || m.height <= 1.0 {
            if let Some(r) = ru {
                let w = json_i64(r, &["width"]) as f32;
                let h = json_i64(r, &["height"]) as f32;
                if w > 1.0 && h > 1.0 { m.width = w; m.height = h; }
            }
        }
        m.text = "[图片]".into();
        return;
    }
    // 表情
    if m.mtype == 5 || (awe == 510 && v.get("url").is_some()) {
        let u = urls_first(v.get("url"));
        m.kind = ImMsgKind::Emoji;
        m.image_url = u;
        m.width = json_i64(&v, &["width"]) as f32;
        m.height = json_i64(&v, &["height"]) as f32;
        m.text = text.clone();
        if m.text.is_empty() { m.text = "[表情]".into(); }
        return;
    }
    // 直播卡
    if m.mtype == 21 || awe == 2106 || !room_id.is_empty() {
        let cover = urls_first(v.get("cover_url"));
        let mut t = json_str(&v, &["push_detail", "room_description", "title", "content_title"]);
        if t.is_empty() { t = "直播未开始".into(); }
        let author = json_str(&v, &["room_owner_name", "nickname", "author_name"]);
        let avatar = urls_first(v.get("room_owner_avatar"));
        m.kind = ImMsgKind::LiveCard;
        m.title = t;
        m.author = author;
        m.author_avatar = avatar;
        m.cover = cover;
        m.room_id = room_id;
        m.image_url = urls_first(v.get("room_owner_avatar"));
        return;
    }
    // 视频 / 图集分享卡
    if !item_id.is_empty() || m.mtype == 8 || m.mtype == 77 || m.mtype == 105 || m.mtype == 110 {
        let cover = urls_first(v.get("cover_url"));
        let mut title = json_str(&v, &["content_title", "title", "desc"]);
        let author = json_str(&v, &["content_name", "author_name", "nickname"]);
        if title.is_empty() { title = if m.mtype == 77 { "图集".into() } else { "视频".into() }; }
        let avatar = urls_first(v.get("content_thumb"));
        m.kind = ImMsgKind::VideoCard;
        m.title = title;
        m.author = author;
        m.cover = cover;
        m.item_id = item_id;
        m.author_avatar = avatar;
        return;
    }
    // 文本 / 系统提示 / 隐藏占位
    let tips = json_str(&v, &["tips", "template"]);
    if m.mtype == 7 {
        if awe == 256 || (!tips.is_empty() && text.is_empty()) {
            m.kind = ImMsgKind::Notice;
            m.text = if !text.is_empty() { text } else { tips };
            return;
        }
        if text.is_empty() {
            m.kind = ImMsgKind::Hidden;
            return;
        }
        m.kind = ImMsgKind::Text;
        m.text = text;
        return;
    }
    if m.mtype == 1 {
        if awe == 248 || text.is_empty() || text.contains("Recall Content Hided") || text.contains("撤回了一条消息") && text.contains("Hided") {
            if !tips.is_empty() {
                m.kind = ImMsgKind::Notice;
                m.text = tips;
            } else {
                m.kind = ImMsgKind::Hidden;
            }
            return;
        }
        if !tips.is_empty() && text.is_empty() {
            m.kind = ImMsgKind::Notice;
            m.text = tips;
            return;
        }
        if !tips.is_empty() && awe == 0 && m.mtype == 1 && v.get("text").and_then(|x| x.as_str()).map(|s| s.chars().count() <= 1).unwrap_or(false) {
            m.kind = ImMsgKind::Notice;
            m.text = tips;
            return;
        }
        m.kind = ImMsgKind::Text;
        m.text = text;
        return;
    }
    if !text.is_empty() {
        m.kind = ImMsgKind::Text;
        m.text = text;
    } else if !tips.is_empty() {
        m.kind = ImMsgKind::Notice;
        m.text = tips;
    } else {
        m.kind = ImMsgKind::Hidden;
    }
}

/// 聊天列表里的预览文案（与截图一致：文本/[视频]/[表情]/[图片]）。
pub fn msg_preview(m: &ImMsg) -> String {
    match m.kind {
        ImMsgKind::Text => {
            let t = m.text.trim();
            if t.is_empty() { "[消息]".into() } else { t.chars().take(60).collect() }
        }
        ImMsgKind::Image => "[图片]".into(),
        ImMsgKind::VideoCard => "[视频]".into(),
        ImMsgKind::LiveCard => "[直播]".into(),
        ImMsgKind::Emoji => if m.text.trim().is_empty() { "[表情]".into() } else { m.text.trim().to_string() },
        _ => String::new(),
    }
}

// ---------------------------------------------------------------- IM 本地缓存（只读加速）
// 会话列表 / 最近聊天记录 / 官方表情列表 / 用户昵称头像落盘到 state_dir（默认 %LOCALAPPDATA%\Rustreel）。
// 用于再次打开私信页时先显示上次内容、后台请求返回后再刷新；缓存只是展示加速，不参与任何已读/未读判定。

const IM_CACHE_HIST_MAX_CONVS: usize = 20;
const IM_CACHE_HIST_KEEP_MSGS: usize = 40;
const IM_USER_CACHE_TTL_S: u64 = 24 * 3600;
const IM_USER_CACHE_MAX: usize = 3000;

fn now_unix_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn read_cache_json(path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_cache_json(path: &Path, v: &Value) {
    if let Some(d) = path.parent() {
        let _ = fs::create_dir_all(d);
    }
    if let Ok(s) = serde_json::to_string(v) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, s).is_ok() {
            let _ = fs::rename(&tmp, path);
        }
    }
}

fn im_kind_code(k: ImMsgKind) -> u64 {
    match k {
        ImMsgKind::Text => 0,
        ImMsgKind::Image => 1,
        ImMsgKind::VideoCard => 2,
        ImMsgKind::LiveCard => 3,
        ImMsgKind::Emoji => 4,
        ImMsgKind::Notice => 5,
        ImMsgKind::Hidden => 6,
        ImMsgKind::Other => 7,
    }
}

fn im_kind_from_code(c: u64) -> ImMsgKind {
    match c {
        0 => ImMsgKind::Text,
        1 => ImMsgKind::Image,
        2 => ImMsgKind::VideoCard,
        3 => ImMsgKind::LiveCard,
        4 => ImMsgKind::Emoji,
        5 => ImMsgKind::Notice,
        6 => ImMsgKind::Hidden,
        _ => ImMsgKind::Other,
    }
}

fn im_msg_to_json(m: &ImMsg) -> Value {
    json!({
        "id": m.id, "idx": m.idx, "seq": m.seq, "sender_uid": m.sender_uid, "sender_sec": m.sender_sec,
        "mtype": m.mtype, "time_ms": m.time_ms, "kind": im_kind_code(m.kind),
        "text": m.text, "title": m.title, "author": m.author, "cover": m.cover,
        "item_id": m.item_id, "room_id": m.room_id, "image_url": m.image_url,
        "width": m.width, "height": m.height, "is_self": m.is_self,
        "sender_name": m.sender_name, "sender_avatar": m.sender_avatar, "author_avatar": m.author_avatar,
        "no_unread_increase": m.no_unread_increase
    })
}

fn im_msg_from_json(v: &Value) -> ImMsg {
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    ImMsg {
        id: json_i64(v, &["id"]),
        idx: json_i64(v, &["idx"]),
        seq: json_i64(v, &["seq"]),
        sender_uid: json_i64(v, &["sender_uid"]),
        sender_sec: s("sender_sec"),
        mtype: json_i64(v, &["mtype"]) as i32,
        time_ms: json_i64(v, &["time_ms"]),
        kind: im_kind_from_code(v.get("kind").and_then(|x| x.as_u64()).unwrap_or(6)),
        text: s("text"),
        title: s("title"),
        author: s("author"),
        cover: s("cover"),
        item_id: s("item_id"),
        room_id: s("room_id"),
        image_url: s("image_url"),
        width: v.get("width").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
        height: v.get("height").and_then(|x| x.as_f64()).unwrap_or(0.0) as f32,
        is_self: v.get("is_self").and_then(|x| x.as_bool()).unwrap_or(false),
        sender_name: s("sender_name"),
        sender_avatar: s("sender_avatar"),
        author_avatar: s("author_avatar"),
        no_unread_increase: v.get("no_unread_increase").and_then(|x| x.as_bool()).unwrap_or(false),
    }
}

fn chat_entry_to_json(c: &ChatEntry) -> Value {
    json!({
        "id": c.id, "short_id": c.short_id, "conv_type": c.conv_type, "ticket": c.ticket,
        "name": c.name, "avatar": c.avatar, "preview": c.preview,
        "last_sender_sec": c.last_sender_sec, "time": c.time, "unread": c.unread,
        "participants": c.participants, "muted": c.muted, "pinned": c.pinned,
        "notice": c.notice, "desc": c.desc, "is_ai": c.is_ai,
        "peer_uid": c.peer_uid, "peer_sec": c.peer_sec,
        "owner_uid": c.owner_uid, "owner_sec": c.owner_sec,
        "last_msg_index": c.last_msg_index, "last_msg_seq": c.last_msg_seq,
        "local_cleared": c.local_cleared
    })
}

fn chat_entry_from_json(v: &Value) -> Option<ChatEntry> {
    let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if id.is_empty() {
        return None;
    }
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    Some(ChatEntry {
        id,
        short_id: json_i64(v, &["short_id"]),
        conv_type: json_i64(v, &["conv_type"]) as i32,
        ticket: s("ticket"),
        name: s("name"),
        avatar: s("avatar"),
        preview: s("preview"),
        last_sender_sec: s("last_sender_sec"),
        time: json_i64(v, &["time"]),
        unread: json_i64(v, &["unread"]).max(0) as u32,
        participants: json_i64(v, &["participants"]).max(0) as u32,
        muted: v.get("muted").and_then(|x| x.as_bool()).unwrap_or(false),
        pinned: v.get("pinned").and_then(|x| x.as_bool()).unwrap_or(false),
        notice: s("notice"),
        desc: s("desc"),
        is_ai: v.get("is_ai").and_then(|x| x.as_bool()).unwrap_or(false),
        peer_uid: json_i64(v, &["peer_uid"]),
        peer_sec: s("peer_sec"),
        owner_uid: json_i64(v, &["owner_uid"]),
        owner_sec: s("owner_sec"),
        last_msg_index: json_i64(v, &["last_msg_index"]),
        last_msg_seq: json_i64(v, &["last_msg_seq"]),
        last_msg_sender_uid: 0,
        self_read: None,
        local_cleared: json_i64(v, &["local_cleared"]).max(0) as u32,
    })
}

fn im_chats_cache_path(dir: &Path) -> PathBuf { dir.join("im_chats_cache.json") }
fn im_hist_cache_path(dir: &Path) -> PathBuf { dir.join("im_hist_cache.json") }
fn im_users_cache_path(dir: &Path) -> PathBuf { dir.join("im_users_cache.json") }
fn im_emojis_cache_path(dir: &Path) -> PathBuf { dir.join("im_emojis_cache.json") }

pub fn load_im_chats_cache(dir: &Path, uid: &str) -> Option<Vec<ChatEntry>> {
    if uid.is_empty() {
        return None;
    }
    let v = read_cache_json(&im_chats_cache_path(dir))?;
    if v.get("uid").and_then(|x| x.as_str()).unwrap_or("") != uid {
        return None;
    }
    let list = v.get("chats").and_then(|x| x.as_array())?;
    let mut out: Vec<ChatEntry> = list.iter().filter_map(chat_entry_from_json).collect();
    if out.is_empty() {
        return None;
    }
    // 未读口径升级：旧缓存里的 unread/local_cleared 来自错误的字段 10/本地补丁，
    // 不再可信。一次性置零，随后按服务端已读游标与最近消息重新计算填充；
    // 新口径下用户点开会话产生的本地待确认额度（local_cleared）仍照常保留。
    // 账本合并规则统一见 crate::im_unread::UnreadLedger。
    let cache_ver = v.get("read_ver").and_then(|x| x.as_i64()).unwrap_or(0);
    if cache_ver < IM_CHATS_CACHE_READ_VER {
        let mut cleared_unread = 0usize;
        let mut cleared_local = 0usize;
        for c in out.iter_mut() {
            if c.unread > 0 { cleared_unread += 1; }
            if c.local_cleared > 0 { cleared_local += 1; }
            c.unread = 0;
            c.local_cleared = 0;
        }
        if cleared_unread > 0 || cleared_local > 0 {
            let old_ver = cache_ver.to_string();
            let new_ver = IM_CHATS_CACHE_READ_VER.to_string();
            crate::logln!(
                "[im] legacy unread cache discarded: unread={} local_baseline={} from_ver={} to_ver={}",
                cleared_unread, cleared_local, old_ver, new_ver
            );
        }
    }
    Some(out)
}

/// 缓存格式版本：
/// 2 = 旧本地已读基线（local_cleared）；
/// 3 = 把历史缓存未读并入本地已读基线（已废弃，未读来源仍是错误的字段 10）；
/// 4 = 未读改由服务端已读游标与最近消息计算；旧 unread/local_cleared 一律丢弃重建。
const IM_CHATS_CACHE_READ_VER: i64 = 4;

pub fn save_im_chats_cache(dir: &Path, uid: &str, chats: &[ChatEntry]) {
    if uid.is_empty() || chats.is_empty() {
        return;
    }
    let arr: Vec<Value> = chats.iter().take(60).map(chat_entry_to_json).collect();
    write_cache_json(&im_chats_cache_path(dir), &json!({ "uid": uid, "ts": now_unix_s(), "read_ver": IM_CHATS_CACHE_READ_VER, "chats": arr }));
}

/// 读取某会话上次缓存的最近一页聊天记录（按 uid 隔离）。
pub fn load_im_history_cache(dir: &Path, uid: &str, conv_id: &str) -> Option<ImHistoryPage> {
    if uid.is_empty() || conv_id.is_empty() {
        return None;
    }
    let v = read_cache_json(&im_hist_cache_path(dir))?;
    if v.get("uid").and_then(|x| x.as_str()).unwrap_or("") != uid {
        return None;
    }
    let e = v.get("items").and_then(|x| x.as_array())?.iter().find(|e| {
        e.get("cid").and_then(|x| x.as_str()).unwrap_or("") == conv_id
    })?;
    let msgs: Vec<ImMsg> = e.get("msgs").and_then(|x| x.as_array())?.iter().map(im_msg_from_json).collect();
    if msgs.is_empty() {
        return None;
    }
    Some(ImHistoryPage {
        msgs,
        next_cursor: json_i64(e, &["next_cursor"]),
        has_more: e.get("has_more").and_then(|x| x.as_bool()).unwrap_or(false),
    })
}

/// 写入某会话的最近一页聊天记录；文件内最多保留 {@link IM_CACHE_HIST_MAX_CONVS} 个最近会话。
pub fn save_im_history_cache(dir: &Path, uid: &str, conv_id: &str, page: &ImHistoryPage) {
    if uid.is_empty() || conv_id.is_empty() || page.msgs.is_empty() {
        return;
    }
    let path = im_hist_cache_path(dir);
    let mut items: Vec<Value> = Vec::new();
    if let Some(v) = read_cache_json(&path) {
        if v.get("uid").and_then(|x| x.as_str()).unwrap_or("") == uid {
            if let Some(arr) = v.get("items").and_then(|x| x.as_array()) {
                items = arr.iter().filter(|e| e.get("cid").and_then(|x| x.as_str()).unwrap_or("") != conv_id).cloned().collect();
            }
        }
    }
    // 输入按时间顺序（旧→新）排列；只保留最后若干条，避免缓存随翻历史无限增大（刚发出的本地回显 idx=0 也保留在末尾）。
    let msgs: Vec<&ImMsg> = if page.msgs.len() > IM_CACHE_HIST_KEEP_MSGS {
        page.msgs[page.msgs.len() - IM_CACHE_HIST_KEEP_MSGS..].iter().collect()
    } else {
        page.msgs.iter().collect()
    };
    let arr: Vec<Value> = msgs.iter().map(|m| im_msg_to_json(m)).collect();
    items.insert(0, json!({
        "cid": conv_id, "ts": now_unix_s(),
        "next_cursor": page.next_cursor, "has_more": page.has_more, "msgs": arr
    }));
    items.truncate(IM_CACHE_HIST_MAX_CONVS);
    write_cache_json(&path, &json!({ "uid": uid, "items": items }));
}

/// 官方表情列表缓存：返回 (列表, 距今秒数)。
pub fn load_im_emojis_cache(dir: &Path) -> Option<(Vec<ImEmoji>, u64)> {
    let v = read_cache_json(&im_emojis_cache_path(dir))?;
    let ts = v.get("ts").and_then(|x| x.as_u64()).unwrap_or(0);
    let list = v.get("list").and_then(|x| x.as_array())?;
    let out: Vec<ImEmoji> = list
        .iter()
        .filter_map(|e| {
            let name = e.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let url = e.get("url").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if name.is_empty() || url.is_empty() {
                return None;
            }
            let uri = e.get("uri").and_then(|x| x.as_str()).unwrap_or("").to_string();
            Some(ImEmoji { name, uri, url })
        })
        .collect();
    if out.is_empty() { None } else { Some((out, now_unix_s().saturating_sub(ts))) }
}

pub fn save_im_emojis_cache(dir: &Path, list: &[ImEmoji]) {
    if list.is_empty() {
        return;
    }
    let arr: Vec<Value> = list
        .iter()
        .map(|e| json!({ "name": e.name, "uri": e.uri, "url": e.url }))
        .collect();
    write_cache_json(&im_emojis_cache_path(dir), &json!({ "ts": now_unix_s(), "list": arr }));
}

fn load_im_users_cache(dir: &Path) -> HashMap<String, (String, String, u64)> {
    let mut out = HashMap::new();
    let Some(v) = read_cache_json(&im_users_cache_path(dir)) else { return out; };
    let Some(map) = v.get("users").and_then(|x| x.as_object()) else { return out; };
    for (sec, u) in map {
        let name = u.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let avatar = u.get("avatar").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let at = u.get("at").and_then(|x| x.as_u64()).unwrap_or(0);
        if !sec.is_empty() && at > 0 {
            out.insert(sec.clone(), (name, avatar, at));
        }
    }
    out
}

static IM_USERS_CACHE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn save_im_users_cache(dir: &Path, map: &HashMap<String, (String, String, u64)>) {
    if map.is_empty() {
        return;
    }
    // 私信并发工作线程各自持有用户资料内存缓存：写盘前加锁并合并磁盘已有条目，避免后写覆盖先写。
    let _guard = IM_USERS_CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut merged = load_im_users_cache(dir);
    for (k, v) in map.iter() {
        merged.insert(k.clone(), v.clone());
    }
    let mut items: Vec<(&String, &(String, String, u64))> = merged.iter().collect();
    items.sort_by(|a, b| b.1.2.cmp(&a.1.2));
    items.truncate(IM_USER_CACHE_MAX);
    let mut obj = serde_json::Map::new();
    for (sec, (name, avatar, at)) in items {
        obj.insert(sec.clone(), json!({ "name": name, "avatar": avatar, "at": at }));
    }
    write_cache_json(&im_users_cache_path(dir), &json!({ "users": Value::Object(obj) }));
}

fn find_play_url_in(urls: &[String]) -> String {
    for u in urls {
        if u.contains("aweme/v1/play") {
            return u.clone();
        }
    }
    String::new()
}

fn url_list_of(addr: &Value) -> Vec<String> {
    addr.get("url_list")
        .and_then(|x| x.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default()
}

/// Classification for feed entries that must be skipped before playback. Returns the field/reason
/// used for logging: `is_ads`, `is_ad`, `promotion_info`, `raw_ad_data`, `ad_info`, `live`,
/// `images`, `no_video`. Kept separate from parse_aweme so skip counts can be reported.
pub fn skip_reason(a: &Value) -> Option<&'static str> {
    if a.get("live_room").and_then(|v| v.as_bool()).unwrap_or(false) && a.get("play_url").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false) {
        return None;
    }
    if a.get("is_ads").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Some("is_ads");
    }
    if a.get("is_ad").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Some("is_ad");
    }
    fn meaningful_field(v: &Value) -> bool {
        match v {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(_) => true,
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => o.values().any(meaningful_field),
        }
    }
    for k in ["promotion_info", "raw_ad_data", "ad_info", "commerce_info", "ad_data"] {
        if a.get(k).map(meaningful_field).unwrap_or(false) {
            return Some(match k {
                "promotion_info" => "promotion_info",
                "raw_ad_data" => "raw_ad_data",
                "ad_info" => "ad_info",
                "commerce_info" => "commerce_info",
                _ => "ad_data",
            });
        }
    }
    if a.get("cell_room").map(|v| !v.is_null()).unwrap_or(false) {
        return Some("live");
    }
    if a.get("images").and_then(|v| v.as_array()).map(|x| !x.is_empty()).unwrap_or(false) {
        return Some("images");
    }
    if a.get("video").is_none() || a.get("video").map(|v| v.is_null()).unwrap_or(true) {
        return Some("no_video");
    }
    None
}

pub fn parse_aweme(a: &Value) -> Option<Value> {
    if a.get("live_room").and_then(|v| v.as_bool()).unwrap_or(false) && a.get("play_url").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false) {
        return Some(a.clone());
    }
    // 1:1 复刻（2026-12-20）：图文作品（images 非空）不能按广告/无视频跳过，走图文播放页分支。
    let is_images_post = a.get("images").and_then(|v| v.as_array()).map(|x| !x.is_empty()).unwrap_or(false);
    if !is_images_post && skip_reason(a).is_some() {
        return None;
    }
    let v_null = Value::Null;
    let v = a.get("video").unwrap_or(&v_null);
    let top_addr = v.get("play_addr").unwrap_or(&v_null);
    let top_urls = url_list_of(top_addr);
    let top_play = find_play_url_in(&top_urls);

    // gears: `video.bit_rate[]` (2026-12 Douyin web feed still carries this array; `video.bit_rates` variants vary).
    let gears = v
        .get("bit_rate")
        .or_else(|| v.get("bit_rates"))
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();

    // 隐藏诊断：DOUYIN_FEED_RAW_GEARS=1 时把 gear 原始字段（找 HDR/10-bit 标注用）打到日志。
    if std::env::var_os("DOUYIN_FEED_RAW_GEARS").is_some() {
        if let Some(o) = v.as_object() {
            let vk: Vec<String> = o
                .iter()
                .filter(|(_, val)| !val.is_object() && !val.is_array())
                .map(|(k, val)| format!("{}={}", k, val.to_string().chars().take(24).collect::<String>()))
                .collect();
            crate::logln!("[feed-raw-video] {}", vk.join(" | "));
        }
        for g in &gears {
            if let Some(o) = g.as_object() {
                let mut parts: Vec<String> = Vec::new();
                for (k, val) in o {
                    if k == "play_addr" || k.ends_with("_addr") || k.starts_with("play_addr_") {
                        if let Some(ao) = val.as_object() {
                            let sub: Vec<String> = ao
                                .iter()
                                .filter(|(_sk, sv)| !sv.is_array() && !sv.is_object())
                                .map(|(sk, sv)| format!("{}={}", sk, sv.to_string().chars().take(24).collect::<String>()))
                                .collect();
                            parts.push(format!("{}{{{}}}", k, sub.join(",")));
                        }
                    } else {
                        parts.push(format!("{}={}", k, val.to_string().chars().take(40).collect::<String>()));
                    }
                }
                crate::logln!("[feed-raw-gear] {}", parts.join(" | "));
            }
        }
    }

    let mut best: Option<(String, i64, Value)> = None; // (play_url, size, addr)
    let mut first_h264: Option<(String, Value)> = None;
    let mut hevc_list: Vec<Value> = Vec::new();
    let mut gear_briefs: Vec<Value> = Vec::new();

    for g in &gears {
        let gear_name = g.get("gear_name").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let is_h265 = g.get("is_h265").and_then(|x| x.as_i64()).unwrap_or(0);
        let is_bytevc1 = g.get("is_bytevc1").and_then(|x| x.as_i64()).unwrap_or(0);
        let format = g.get("format").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let bit_rate = g.get("bit_rate").and_then(|x| x.as_i64()).unwrap_or(0);
        let addr = g.get("play_addr").cloned().unwrap_or(Value::Null);
        let urls = url_list_of(&addr);
        let play = find_play_url_in(&urls);
        let w = addr.get("width").and_then(|x| x.as_i64()).unwrap_or(0);
        let h = addr.get("height").and_then(|x| x.as_i64()).unwrap_or(0);
        let size = addr.get("data_size").and_then(|x| x.as_i64()).unwrap_or(0);

        if !play.is_empty() {
            // 2026-12-20（阶段 0）：保留 HDR 标注字段，用来识别 10-bit/P010 素材
            // （普通 SDR 流为空串；HDR 流带 HDR_bit / HDR_type）。
            let hdr_bit = g.get("HDR_bit").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let hdr_type = g.get("HDR_type").and_then(|x| x.as_str()).unwrap_or("").to_string();
            gear_briefs.push(json!({
                "gear": gear_name, "is_h265": is_h265, "format": format, "bit_rate": bit_rate,
                "hdr_bit": hdr_bit, "hdr_type": hdr_type,
                "data_size": size, "w": w, "h": h, "has_play_url": true,
                "url": play,
            }));
        }
        if gear_name == "dash" || format == "dash" || play.is_empty() {
            continue;
        }
        if is_h265 == 0 && is_bytevc1 == 0 {
            if gear_name.starts_with("adapt") {
                continue;
            }
            if first_h264.is_none() {
                first_h264 = Some((play.clone(), addr.clone()));
            }
            if play.contains("aweme/v1/play") {
                let take = match &best {
                    None => true,
                    Some((_, bs, _)) => size > 0 && (*bs == 0 || size < *bs),
                };
                if take {
                    best = Some((play.clone(), size, addr.clone()));
                }
            }
        } else if is_h265 != 0 {
            hevc_list.push(json!({
                "gear": gear_name, "bit_rate": bit_rate, "data_size": size, "w": w, "h": h,
                "format": format, "url": play, "backup_urls": urls,
            }));
        }
    }

    let (play_url, chosen_addr, chosen_gear) = match best {
        Some((u, _, a)) => (u, a, "h264_best_gear"),
        None => match first_h264 {
            Some((u, a)) => (u, a, "h264_first_gear"),
            None => (top_play.clone(), top_addr.clone(), "top_play_addr"),
        },
    };
    if play_url.is_empty() && !is_images_post {
        return None;
    }
    // 1:1 复刻（2026-12-20）：图文作品 —— 逐张取图（优先 jpg/png/webp，否则首个 http 地址）与背景音乐地址。
    let images: Vec<String> = if is_images_post {
        a.get("images")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|im| {
                        let list = im.get("url_list").and_then(|l| l.as_array())?;
                        let is_pic = |u: &&str| {
                            u.starts_with("http")
                                && (u.contains(".jpeg")
                                    || u.contains(".jpg")
                                    || u.contains(".webp")
                                    || u.contains(".png")
                                    || u.contains("~tplv"))
                        };
                        list.iter()
                            .filter_map(|u| u.as_str())
                            .find(is_pic)
                            .or_else(|| list.iter().filter_map(|u| u.as_str()).find(|u| u.starts_with("http")))
                            .map(|s| s.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let music_url: String = a
        .get("music")
        .and_then(|m| m.get("play_url"))
        .and_then(|p| {
            p.get("url_list")
                .and_then(|l| l.as_array())
                .and_then(|l| l.iter().filter_map(|u| u.as_str()).find(|u| u.starts_with("http") || u.starts_with("//")).map(|s| s.to_string()))
                .or_else(|| p.get("uri").and_then(|u| u.as_str()).filter(|u| u.starts_with("http") || u.starts_with("//")).map(|s| s.to_string()))
        })
        .map(|u| if let Some(rest) = u.strip_prefix("//") { format!("https://{}", rest) } else { u })
        .unwrap_or_default();
    let chosen_urls = url_list_of(&chosen_addr);
    let backup: Vec<String> = chosen_urls
        .iter()
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        .cloned()
        .collect();
    let uri = top_addr.get("uri").and_then(|x| x.as_str()).unwrap_or("").to_string();

    // HEVC candidate for future "auto max quality": prefer 1080_1_1 gear with largest bit_rate, else first with URL.
    let mut hevc_best: Option<&Value> = None;
    for h in &hevc_list {
        if h.get("gear").and_then(|x| x.as_str()) == Some("1080_1_1") && !h.get("url").and_then(|x| x.as_str()).unwrap_or("").is_empty() {
            let br = h.get("bit_rate").and_then(|x| x.as_i64()).unwrap_or(0);
            let cur = hevc_best.and_then(|c| c.get("bit_rate").and_then(|x| x.as_i64())).unwrap_or(-1);
            if br > cur {
                hevc_best = Some(h);
            }
        }
    }
    if hevc_best.is_none() {
        hevc_best = hevc_list.iter().find(|h| !h.get("url").and_then(|x| x.as_str()).unwrap_or("").is_empty());
    }

    let author = a
        .get("author")
        .and_then(|x| x.get("nickname"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let avatar_url = |u: &Value| -> String {
        for k in ["avatar_thumb", "avatar_medium", "avatar_larger"] {
            if let Some(url) = u
                .get(k)
                .and_then(|a| a.get("url_list"))
                .and_then(|l| l.as_array())
                .and_then(|l| l.iter().find_map(|x| x.as_str().filter(|s| s.starts_with("https://"))))
            {
                return url.to_string();
            }
        }
        String::new()
    };
    let author_avatar = a.get("author").map(avatar_url).unwrap_or_default();
    let author_sec_uid = a
        .get("author")
        .and_then(|x| x.get("sec_uid"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let author_uid = a
        .get("author")
        .and_then(|x| x.get("uid"))
        .map(|x| x.as_str().map(|s| s.to_string()).unwrap_or_else(|| x.to_string()))
        .or_else(|| {
            a.get("author")
                .and_then(|x| x.get("id"))
                .map(|x| x.as_str().map(|s| s.to_string()).unwrap_or_else(|| x.to_string()))
        })
        .unwrap_or_default();
    let aweme_type = a.get("aweme_type").and_then(|x| x.as_i64()).unwrap_or(0);
    let create_time = a.get("create_time").and_then(|x| x.as_i64()).unwrap_or(0);
    let mut declaration = String::new();
    for k in ["label_declaration", "declaration", "author_declaration", "disclaimer"] {
        if let Some(s) = a.get(k).and_then(|x| x.as_str()) {
            if !s.is_empty() {
                declaration = s.to_string();
                break;
            }
        }
    }
    if declaration.is_empty() {
        for path in [["video", "label_declaration"], ["video", "declaration"]] {
            if let Some(s) = a.get(path[0]).and_then(|x| x.get(path[1])).and_then(|x| x.as_str()) {
                if !s.is_empty() {
                    declaration = s.to_string();
                    break;
                }
            }
        }
    }
    let stats = a.get("statistics");
    let stat_u64 = |k: &str| stats.and_then(|s| s.get(k)).and_then(|x| x.as_u64()).unwrap_or(0);
    let music = a.get("music");
    let music_title = music.and_then(|m| m.get("title")).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let music_author = music.and_then(|m| m.get("author")).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let desc = a.get("desc").and_then(|x| x.as_str()).unwrap_or("").to_string();
    // 1.0.34：合集信息（官方左下「合集 · 混剪 | 更新至第N集」与「第N集：」前缀）
    let mix = a.get("mix_info").filter(|x| !x.is_null());
    let mix_name = mix
        .and_then(|m| m.get("mix_name").or_else(|| m.get("mix_title")).or_else(|| m.get("name")))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let mix_stat = mix.and_then(|m| m.get("statis"));
    let mix_total = mix_stat
        .and_then(|s| s.get("updated_to_episode"))
        .and_then(|x| x.as_u64())
        .or_else(|| mix.and_then(|m| m.get("episode_cnt")).and_then(|x| x.as_u64()))
        .unwrap_or(0);
    let mix_cur = mix_stat
        .and_then(|s| s.get("current_episode"))
        .and_then(|x| x.as_u64())
        .or_else(|| mix.and_then(|m| m.get("current_episode")).and_then(|x| x.as_u64()))
        .unwrap_or(0);
    let duration_ms = v.get("duration").and_then(|x| x.as_i64()).unwrap_or(0);
    // v1.0.72（U09）：合集 id（连播/合集列表接口 /aweme/v1/web/mix/aweme/ 需要）。
    let mix_id = mix.and_then(|m| m.get("mix_id")).map(flex_id).unwrap_or_default();
    let first_url = |k: &str| -> String {
        v.get(k)
            .and_then(|c| c.get("url_list"))
            .and_then(|l| l.as_array())
            .and_then(|l| l.first())
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string()
    };
    let cover = first_url("cover");
    let mut cover_big = first_url("universal_cover_horizontal169_big");
    if cover_big.is_empty() {
        cover_big = cover.clone();
    }
    let aweme_id = match a.get("aweme_id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => return None,
    };
    Some(json!({
        "aweme_id": aweme_id,
        "desc": desc,
        "author": author,
        "author_avatar": author_avatar,
        "author_sec_uid": author_sec_uid,
        "author_uid": author_uid,
        "aweme_type": aweme_type,
        // 1:1 复刻（2026-12-20）：作者作品网格的「置顶」角标与作者头部「粉丝 | 获赞」统计。
        "is_top": a.get("is_top").and_then(|x| x.as_i64().or_else(|| x.as_bool().map(|b| if b { 1 } else { 0 }))).unwrap_or(0),
        "author_follower_count": a.get("author").and_then(|u| u.get("follower_count")).and_then(|x| x.as_u64()).unwrap_or(0),
        "author_total_favorited": a.get("author").and_then(|u| u.get("total_favorited")).and_then(|x| x.as_u64()).unwrap_or(0),
        "create_time": create_time,
        "declaration": declaration,
        "duration_ms": duration_ms,
        "digg_count": stat_u64("digg_count"),
        "user_digged": a.get("user_digged").and_then(|x| x.as_i64()).unwrap_or(0),
        "digg_status": a.get("digg_status").and_then(|x| x.as_i64()).unwrap_or(0),
        "collect_status": a
            .get("collect_status")
            .and_then(|x| x.as_i64())
            .or_else(|| a.get("user_collect").and_then(|x| x.as_i64()))
            .or_else(|| a.get("collect_status").and_then(|x| x.as_bool()).map(|b| if b { 1 } else { 0 }))
            .unwrap_or(0),
        "follow_status": a
            .get("follow_status")
            .and_then(|x| x.as_i64())
            .or_else(|| a.get("author").and_then(|u| u.get("follow_status")).and_then(|x| x.as_i64()))
            .unwrap_or(0),
        "comment_count": stat_u64("comment_count"),
        "collect_count": stat_u64("collect_count"),
        "share_count": stat_u64("share_count"),
        "music_title": music_title,
        "music_author": music_author,
        // 1:1 复刻（2026-12-20）：图文作品图片列表 + 背景音乐地址（图文播放页用）。
        "images": images,
        "music_url": music_url,
        "mix_name": mix_name,
        "mix_id": mix_id,
        "mix_total": mix_total,
        "mix_cur": mix_cur,
        "w": v.get("width").and_then(|x| x.as_i64()).unwrap_or(0),
        "h": v.get("height").and_then(|x| x.as_i64()).unwrap_or(0),
        "stream_w": chosen_addr.get("width").and_then(|x| x.as_i64()).unwrap_or(0),
        "stream_h": chosen_addr.get("height").and_then(|x| x.as_i64()).unwrap_or(0),
        "cover": cover,
        "cover_big": cover_big,
        "uri": uri,
        "play_url": play_url,
        "play_source": chosen_gear,
        "play_backup_urls": backup,
        "persistent_play_url": if uri.is_empty() { Value::Null } else { json!(format!("https://www.douyin.com/aweme/v1/play/?video_id={}&ratio=1080p&line=0", uri)) },
        "has_hevc": !hevc_list.is_empty(),
        "hevc_1080p_url": hevc_best.and_then(|h| h.get("url")).cloned().unwrap_or(Value::Null),
        "hevc_1080p_bit_rate": hevc_best.and_then(|h| h.get("bit_rate")).cloned().unwrap_or(Value::Null),
        "hevc_gears": hevc_list,
        "gears": gear_briefs,
    }))
}

pub fn rel_time(create_time: i64, now: i64) -> String {
    if create_time <= 0 {
        return String::new();
    }
    let d = (now - create_time).max(0);
    if d < 60 {
        return "刚刚".into();
    }
    if d < 3600 {
        return format!("{}分钟前", d / 60);
    }
    if d < 86400 {
        return format!("{}小时前", d / 3600);
    }
    if d < 30 * 86400 {
        return format!("{}天前", d / 86400);
    }
    if d < 365 * 86400 {
        return format!("{}个月前", d / (30 * 86400));
    }
    format!("{}年前", d / (365 * 86400))
}

fn avatar_of(u: &Value) -> String {
    for k in ["avatar_thumb", "avatar_medium", "avatar_larger"] {
        if let Some(url) = u
            .get(k)
            .and_then(|a| a.get("url_list"))
            .and_then(|l| l.as_array())
            .and_then(|l| l.iter().find_map(|x| x.as_str().filter(|s| s.starts_with("https://"))))
        {
            return url.to_string();
        }
    }
    String::new()
}

/// Parse one comment JSON node (main list, reply preview or reply list) into UI model.
fn json_flag(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => s != "0" && !s.is_empty(),
        _ => false,
    }
}

fn json_id_string(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// 评论图片地址节点（`image_list[i].{thumb_url,medium_url,origin_url}` / `sticker.static_url`）：
/// 取 `url_list` 里第一条非空 URL 与原始宽高（缺失时为 0）。
fn comment_addr_first(addr: &Value) -> (String, u32, u32) {
    let url = addr
        .get("url_list")
        .and_then(|x| x.as_array())
        .and_then(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(str::trim)
                .find(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string();
    let dim = |k: &str| {
        addr.get(k)
            .and_then(|x| x.as_u64())
            .unwrap_or(0)
            .min(u32::MAX as u64) as u32
    };
    (url, dim("width"), dim("height"))
}

/// 解析单张评论图片：缩略图优先 `medium_url`（约 2x 显示尺寸，清晰且体积小），大图优先 `origin_url`。
fn parse_comment_image_entry(entry: &Value, sticker: bool) -> Option<crate::ui::CommentImage> {
    let mut thumb = String::new();
    let mut origin = String::new();
    let mut width = 0u32;
    let mut height = 0u32;
    let mut take = |key: &str, set_thumb: bool, set_origin: bool| {
        if let Some(a) = entry.get(key) {
            if a.is_object() {
                let (u, w, h) = comment_addr_first(a);
                if !u.is_empty() {
                    if set_thumb && thumb.is_empty() {
                        thumb = u.clone();
                    }
                    if set_origin && origin.is_empty() {
                        origin = u;
                    }
                    if width == 0 && height == 0 && w > 0 && h > 0 {
                        width = w;
                        height = h;
                    }
                }
            }
        }
    };
    if sticker {
        // 表情贴纸：静态图优先，其次动图；都不存在时退回顶层 url_list。
        take("static_url", true, true);
        take("animate_url", true, true);
        if thumb.is_empty() {
            let (u, w, h) = comment_addr_first(entry);
            if !u.is_empty() {
                thumb = u.clone();
                origin = u;
                if width == 0 || height == 0 {
                    width = w;
                    height = h;
                }
            }
        }
    } else {
        take("medium_url", true, false);
        take("origin_url", false, true);
        take("thumb_url", true, true);
        if thumb.is_empty() {
            let (u, w, h) = comment_addr_first(entry);
            if !u.is_empty() {
                thumb = u.clone();
                origin = u;
                if width == 0 || height == 0 {
                    width = w;
                    height = h;
                }
            }
        }
    }
    if thumb.is_empty() && origin.is_empty() {
        return None;
    }
    if origin.is_empty() {
        origin = thumb.clone();
    }
    if thumb.is_empty() {
        thumb = origin.clone();
    }
    Some(crate::ui::CommentImage { thumb, origin, width, height, sticker })
}

/// 解析一条评论的图片（`image_list` 多图 / `sticker` 表情贴纸），最多保留 9 张防异常数据撑爆布局。
pub fn parse_comment_images(c: &Value) -> Vec<crate::ui::CommentImage> {
    let mut out: Vec<crate::ui::CommentImage> = Vec::new();
    if let Some(arr) = c.get("image_list").and_then(|x| x.as_array()) {
        for e in arr {
            if let Some(img) = parse_comment_image_entry(e, false) {
                out.push(img);
            }
            if out.len() >= 9 {
                break;
            }
        }
    }
    if out.is_empty() {
        if let Some(st) = c.get("sticker").filter(|v| v.is_object()) {
            if let Some(img) = parse_comment_image_entry(st, true) {
                out.push(img);
            }
        }
    }
    out
}

/// Parse one comment JSON node (main list, reply preview or reply list) into UI model.
pub fn parse_comment(c: &Value, now: i64, nested: bool) -> crate::ui::CommentUi {
    let cid = c.get("cid").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let user_obj = c.get("user").cloned().unwrap_or(Value::Null);
    let user = user_obj
        .get("nickname")
        .and_then(|x| x.as_str())
        .or_else(|| c.get("nickname").and_then(|x| x.as_str()))
        .unwrap_or("")
        .to_string();
    let images = parse_comment_images(c);
    let mut text = c.get("text").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if text.trim().is_empty() && images.is_empty() {
        // 拿不到任何可用图片 URL（字段缺失/异常）时退回文字占位，避免这条评论在列表里凭空消失。
        let has_image_field = c.get("image_list").and_then(|x| x.as_array()).map(|a| !a.is_empty()).unwrap_or(false)
            || c.get("sticker").map(|s| s.is_object()).unwrap_or(false);
        if has_image_field {
            text = "[图片]".to_string();
        }
    }
    let digg = c.get("digg_count").and_then(|x| x.as_u64()).unwrap_or(0);
    let liked = json_flag(c.get("user_digged"));
    let disliked = json_flag(c.get("user_buried")) && !liked;
    let author_digged = json_flag(c.get("is_author_digged"));
    let avatar = avatar_of(&user_obj);
    let create_time = c.get("create_time").and_then(|x| x.as_i64()).unwrap_or(0);
    let time_ago = rel_time(create_time, now);
    let ip = c.get("ip_label").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let label_text = c.get("label_text").and_then(|x| x.as_str()).unwrap_or("");
    let label_type = c.get("label_type").and_then(|x| x.as_i64()).unwrap_or(-1);
    let stick = c.get("stick_position").and_then(|x| x.as_i64()).unwrap_or(0);
    let pinned = stick > 0 || label_text.contains("置顶");
    let author = label_type == 1 || label_text.contains("作者");
    let reply_total = c.get("reply_comment_total").and_then(|x| x.as_u64()).unwrap_or(0);
    let reply_to_reply_id = json_id_string(c.get("reply_to_reply_id"));
    let reply_to_username = c.get("reply_to_username").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let mut replies: Vec<crate::ui::CommentUi> = Vec::new();
    if nested {
        collect_nested_replies(c, now, 0, &mut replies);
        normalize_comment_reply_relations(&cid, &user, &mut replies);
    }
    let loaded = replies.len() as u64 >= reply_total;
    let mut latest_reply_time = create_time;
    for r in &replies {
        latest_reply_time = latest_reply_time.max(r.latest_reply_time).max(r.create_time);
    }
    crate::ui::CommentUi {
        cid,
        user,
        text,
        images,
        digg,
        liked,
        disliked,
        avatar,
        time_ago,
        server_seq: 0,
        create_time,
        latest_reply_time,
        ip,
        author,
        pinned,
        reply_total,
        replies,
        expanded: false,
        reply_loading: false,
        replies_loaded: loaded,
        reply_cursor: 0,
        replies_has_more: !loaded && reply_total > 0,
        reply_error: None,
        reply_to_reply_id,
        reply_to_username,
        reply_to: String::new(),
        author_digged,
    }
}

/// 把接口 preview 回复里嵌套的 `reply_comment` 递归扁平化到主楼回复列表（按 cid 去重，限深防异常嵌套）。
fn collect_nested_replies(node: &Value, now: i64, depth: usize, out: &mut Vec<crate::ui::CommentUi>) {
    if depth > 4 {
        return;
    }
    if let Some(arr) = node.get("reply_comment").and_then(|x| x.as_array()) {
        for child in arr {
            let mut rc = parse_comment(child, now, false);
            if rc.cid.is_empty() {
                rc.cid = format!("preview_nested_{}_{}", depth, out.len());
            }
            let cid_key = rc.cid.clone();
            if (!rc.text.is_empty() || !rc.images.is_empty()) && !out.iter().any(|x| x.cid == cid_key) {
                out.push(rc);
            }
            collect_nested_replies(child, now, depth + 1, out);
        }
    }
}

/// 「谁回复谁」关系归一化（幂等，可每次分页合并后重算）：
/// - `reply_to_reply_id` 为 `"0"` / 空 / 等于主楼 cid：直接回复楼主，不显示多余的箭头；
/// - 否则为回复楼中某条子回复：先用 `reply_to_reply_id` 在同楼已加载回复（含主楼）中精确查昵称，
///   查不到再回退接口 `reply_to_username`（与官方前端 `replyToUserName` 字段契约一致）；
/// - 分页后续加载新回复后再次调用本函数，可为之前暂缺目标昵称的旧回复自动补上 `reply_to`。
pub fn normalize_comment_reply_relations(root_cid: &str, root_user: &str, replies: &mut Vec<crate::ui::CommentUi>) {
    let mut names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if !root_cid.is_empty() && !root_user.is_empty() {
        names.insert(root_cid.to_string(), root_user.to_string());
    }
    for r in replies.iter() {
        if !r.cid.is_empty() && !r.user.is_empty() && !names.contains_key(&r.cid) {
            names.insert(r.cid.clone(), r.user.clone());
        }
    }
    for r in replies.iter_mut() {
        let tid = r.reply_to_reply_id.trim().to_string();
        if tid.is_empty() || tid == "0" || tid == root_cid {
            r.reply_to.clear();
            continue;
        }
        let target = names
            .get(&tid)
            .cloned()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                let u = r.reply_to_username.trim();
                if u.is_empty() { None } else { Some(u.to_string()) }
            });
        match target {
            Some(name) if !name.is_empty() && name != root_user && name != r.user => {
                r.reply_to = name;
            }
            _ => r.reply_to.clear(),
        }
    }
}

#[cfg(test)]
mod reply_relation_tests {
    use super::*;

    fn mk_reply(cid: &str, user: &str, rtri: &str, rtu: &str) -> crate::ui::CommentUi {
        crate::ui::CommentUi {
            cid: cid.into(), user: user.into(), text: "内容".into(), images: vec![], digg: 3, liked: false, disliked: false,
            avatar: String::new(), time_ago: "1小时前".into(), server_seq: 0, create_time: 0, latest_reply_time: 0,
            ip: "广东".into(), author: false, pinned: false, reply_total: 0, replies: vec![], expanded: false,
            reply_loading: false, replies_loaded: true, reply_cursor: 0, replies_has_more: false, reply_error: None,
            reply_to_reply_id: rtri.into(), reply_to_username: rtu.into(), reply_to: String::new(), author_digged: false,
        }
    }

    #[test]
    fn reply_target_distinguishes_root_direct_and_nested_member() {
        let mut list = vec![
            mk_reply("r1", "阿明", "0", ""),
            mk_reply("r2", "小红", "r1", ""),
            mk_reply("r3", "阿强", "c_not_loaded_yet", "未来才能看到的昵称"),
        ];
        normalize_comment_reply_relations("root1", "楼主", &mut list);
        assert_eq!(list[0].reply_to, "", "直接回主楼不显示多余箭头");
        assert_eq!(list[1].reply_to, "阿明", "回复 r1 应精确显示 r1 的作者昵称");
        assert_eq!(list[2].reply_to, "未来才能看到的昵称", "同楼未找到 cid 时回退 reply_to_username");
    }

    #[test]
    fn reply_target_backfills_when_later_page_loads_target_cid() {
        let mut list = vec![mk_reply("r2", "小红", "r1", "")];
        normalize_comment_reply_relations("root1", "楼主", &mut list);
        assert!(list[0].reply_to.is_empty(), "目标尚未加载且无 reply_to_username 时不猜人");
        list.push(mk_reply("r1", "阿明", "root1", ""));
        normalize_comment_reply_relations("root1", "楼主", &mut list);
        assert_eq!(list[0].reply_to, "阿明", "后续分页拉到 r1 后自动补全谁回复谁");
        // idempotent
        normalize_comment_reply_relations("root1", "楼主", &mut list);
        assert_eq!(list[0].reply_to, "阿明");
    }

    #[test]
    fn parse_comment_reads_digg_buried_author_and_nested_replies() {
        let v = serde_json::json!({
            "cid": "root1", "text": "主评论", "digg_count": 12, "user_digged": 1, "user_buried": 1,
            "is_author_digged": 1, "reply_comment_total": 2,
            "user": {"nickname": "楼主"},
            "reply_comment": [
                {"cid": "r1", "text": "一层回复", "reply_id": "root1", "reply_to_reply_id": "root1", "user": {"nickname": "甲"},
                 "reply_comment": [{"cid": "r2", "text": "二层回复", "reply_id": "root1", "reply_to_reply_id": "r1", "user": {"nickname": "乙"}}]}
            ]
        });
        let c = parse_comment(&v, 1700000000, true);
        assert!(c.liked && !c.disliked && c.author_digged);
        assert_eq!(c.replies.len(), 2, "嵌套 reply_comment 应扁平化收进主楼回复列表");
        assert_eq!(c.replies[0].reply_to, "");
        assert_eq!(c.replies[1].reply_to, "甲", "嵌套的 r2 应标明回复甲（昵称 › 甲）");
    }

    #[test]
    fn parse_comment_keeps_image_only_comment_placeholder() {
        let v = serde_json::json!({
            "cid": "c1", "text": "", "image_list": [{"uri": "x"}], "user": {"nickname": "图哥"}
        });
        let c = parse_comment(&v, 1700000000, true);
        assert_eq!(c.text, "[图片]");
        assert!(c.images.is_empty(), "没有可用 url_list 时不生成图片项");
    }

    #[test]
    fn parse_comment_reads_image_list_without_placeholder_text() {
        let v = serde_json::json!({
            "cid": "c2", "text": "", "user": {"nickname": "图哥"},
            "image_list": [{
                "thumb_url": {"url_list": ["https://p11-sign.douyinpic.com/thumb.jpeg?x=1"], "width": 591, "height": 332},
                "medium_url": {"url_list": ["https://p5-ex-gddgtc-sign.douyinpic.com/medium.jpeg?x=1"], "width": 591, "height": 332},
                "origin_url": {"url_list": ["https://p26-sign.douyinpic.com/origin.jpeg?x=1"], "width": 1260, "height": 708}
            }]
        });
        let c = parse_comment(&v, 1700000000, true);
        assert_eq!(c.text, "", "能展示图片后不再塞 [图片] 占位文字");
        assert_eq!(c.images.len(), 1);
        let img = &c.images[0];
        assert!(img.thumb.contains("medium.jpeg"), "缩略图优先 medium_url");
        assert!(img.origin.contains("origin.jpeg"), "大图优先 origin_url");
        assert_eq!((img.width, img.height, img.sticker), (591, 332, false));

        // 文本 + 图片：保留原文
        let v2 = serde_json::json!({
            "cid": "c3", "text": "好看", "user": {"nickname": "甲"},
            "image_list": [{"thumb_url": {"url_list": ["https://p11-sign.douyinpic.com/t.jpeg"]}}]
        });
        let c2 = parse_comment(&v2, 1700000000, false);
        assert_eq!(c2.text, "好看");
        assert_eq!(c2.images.len(), 1);
        assert!(c2.images[0].origin.contains("t.jpeg"), "缺 origin_url 时大图回退缩略图");
    }

    #[test]
    fn parse_comment_keeps_image_only_comment_in_page_and_nested_replies() {
        let page = serde_json::json!({
            "total": 2, "cursor": 20, "has_more": 1,
            "comments": [
                {"cid": "c1", "text": "", "user": {"nickname": "楼主"},
                 "image_list": [{"thumb_url": {"url_list": ["https://p11-sign.douyinpic.com/a.jpeg"], "width": 400, "height": 300}}],
                 "reply_comment": [
                    {"cid": "r1", "text": "", "user": {"nickname": "甲"},
                     "image_list": [{"medium_url": {"url_list": ["https://p11-sign.douyinpic.com/r.jpeg"], "width": 300, "height": 400}}]}
                 ]},
                {"cid": "c2", "text": "", "user": {"nickname": "空评论"}}
            ]
        });
        let (list, _, _, _) = parse_comment_page(&page, 1700000000, true);
        assert_eq!(list.len(), 1, "纯图片评论不能被空文本过滤，真正空评论仍过滤");
        assert_eq!(list[0].images.len(), 1);
        assert_eq!(list[0].replies.len(), 1, "纯图片的 preview 回复也要保留");
        assert_eq!(list[0].replies[0].images.len(), 1);
        assert!(list[0].replies[0].text.is_empty());
    }

    #[test]
    fn parse_comment_reads_sticker_as_square_image() {
        let v = serde_json::json!({
            "cid": "s1", "text": "[捂脸]", "user": {"nickname": "表情哥"},
            "sticker": {
                "static_url": {"url_list": ["https://p3-sign.douyinpic.com/sticker.webp"], "width": 200, "height": 200},
                "animate_url": {"url_list": ["https://p3-sign.douyinpic.com/sticker.gif"]}
            }
        });
        let c = parse_comment(&v, 1700000000, false);
        assert_eq!(c.images.len(), 1);
        assert!(c.images[0].sticker);
        assert!(c.images[0].thumb.contains("sticker.webp"));
        assert_eq!((c.images[0].width, c.images[0].height), (200, 200));
    }
}

/// Parse a comment-list response into (comments, total, next_cursor, has_more).
pub fn parse_comment_page(v: &Value, now: i64, nested: bool) -> (Vec<crate::ui::CommentUi>, u64, u64, bool) {
    let total = json_u64(v, "total");
    let cursor = json_u64(v, "cursor");
    let has_more = v.get("has_more").and_then(|x| x.as_i64()).unwrap_or(0) != 0;
    let mut out = Vec::new();
    if let Some(arr) = v.get("comments").and_then(|x| x.as_array()) {
        for c in arr {
            let cu = parse_comment(c, now, nested);
            if !cu.text.is_empty() || !cu.images.is_empty() {
                out.push(cu);
            }
        }
    }
    (out, total, cursor, has_more)
}

pub fn cmd_comments(pos: &[String], kv: &std::collections::HashMap<String, String>, fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let aweme_id = pos.first().cloned().or_else(|| kv.get("--aweme-id").cloned()).ok_or("comments: missing aweme_id")?;
    let cursor: u64 = kv.get("--cursor").and_then(|s| s.parse().ok()).unwrap_or(0);
    let count: u32 = kv.get("--count").and_then(|s| s.parse().ok()).unwrap_or(20);
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir, false)?;
    let v = match kv.get("--reply-cid") {
        Some(cid) => st.fetch_replies(&aweme_id, cid, cursor, count)?,
        None => st.fetch_comments(&aweme_id, cursor, count)?,
    };
    if fl.contains("--raw") {
        println!("{}", serde_json::to_string(&v).map_err(|e| e.to_string())?);
        return Ok(());
    }
    let list = v.get("comments").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let mut out = Vec::new();
    for c in &list {
        out.push(json!({
            "cid": c.get("cid").and_then(|x| x.as_str()).unwrap_or(""),
            "text": c.get("text").and_then(|x| x.as_str()).unwrap_or(""),
            "nickname": c.get("user").and_then(|u| u.get("nickname")).and_then(|x| x.as_str()).unwrap_or(""),
            "digg_count": c.get("digg_count").and_then(|x| x.as_u64()).unwrap_or(0),
        }));
    }
    println!("{}", serde_json::to_string_pretty(&json!({
        "status_code": v.get("status_code"),
        "total": v.get("total"),
        "has_more": v.get("has_more"),
        "count": out.len(),
        "comments": out,
    })).map_err(|e| e.to_string())?);
    Ok(())
}

/// Debug probe: inspect the aweme detail JSON and try candidate danmaku endpoints.
pub fn cmd_dmprobe(pos: &[String], kv: &std::collections::HashMap<String, String>, _fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let aweme_id = pos.first().cloned().ok_or("dmprobe: missing aweme_id")?;
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir, false)?;
    let extra = format!("aweme_id={}", query_escape(&aweme_id));
    match st.get_json_signed("/aweme/v1/web/aweme/detail/", &extra, "https://www.douyin.com/") {
        Ok(v) => {
            let mut hits: Vec<String> = Vec::new();
            fn walk(v: &Value, path: &str, out: &mut Vec<String>) {
                match v {
                    Value::Object(m) => {
                        for (k, val) in m {
                            let np = format!("{}/{}", path, k);
                            let lk = k.to_ascii_lowercase();
                            if lk.contains("danmaku") || lk.contains("bullet") {
                                let s = val.to_string();
                                out.push(format!("{} = {}", np, s.chars().take(200).collect::<String>()));
                            }
                            walk(val, &np, out);
                        }
                    }
                    Value::Array(a) => {
                        for (i, x) in a.iter().enumerate().take(3) {
                            walk(x, &format!("{}[{}]", path, i), out);
                        }
                    }
                    _ => {}
                }
            }
            walk(&v, "", &mut hits);
            println!("[detail] danmaku-ish fields: {}", hits.len());
            for h in hits.iter().take(40) {
                println!("  {}", h);
            }
            if let Some(a) = v.get("aweme_detail") {
                let mut ks: Vec<String> = a.as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
                ks.sort();
                println!("[detail] aweme_detail keys: {}", ks.join(","));
                if let Some(vid) = a.get("video") {
                    let mut vk: Vec<String> = vid.as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
                    vk.sort();
                    println!("[detail] video keys: {}", vk.join(","));
                }
            }
        }
        Err(e) => println!("[detail] err: {}", e),
    }
    let mut offset: u64 = 0;
    for page in 0..3 {
        let ex = format!("item_id={id}&aweme_id={id}&offset={off}&count=50", id = query_escape(&aweme_id), off = offset);
        match st.get_json_signed("/aweme/v1/web/danmaku/list/", &ex, "https://www.douyin.com/") {
            Ok(v) => {
                let s = serde_json::to_string(&v).unwrap_or_default();
                let n = v.get("danmaku_list").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0);
                println!("[dm] page {} offset={} n={} len={}", page, offset, n, s.len());
                if page == 0 {
                    println!("[dm] full {}", s);
                }
                let nx = v.get("offset").and_then(|x| x.as_i64()).or_else(|| v.get("cursor").and_then(|x| x.as_i64())).unwrap_or(-1);
                let more = v.get("has_more").and_then(|x| x.as_i64()).unwrap_or(-1);
                println!("[dm] offset_field={} has_more={}", nx, more);
                let mut keys: Vec<String> = v.as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
                keys.sort();
                println!("[dm] top keys: {}", keys.join(","));
                if let Some(first) = v.get("danmaku_list").and_then(|x| x.as_array()).and_then(|a| a.first()) {
                    let mut fk: Vec<String> = first.as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
                    fk.sort();
                    println!("[dm] item keys: {}", fk.join(","));
                }
                if n == 0 || more == 0 { break; }
                offset += n as u64;
            }
            Err(e) => {
                println!("[dm] page {} offset={} ERR {}", page, offset, e.chars().take(200).collect::<String>());
                break;
            }
        }
    }
    Ok(())
}

    fn httpsify(u: &str) -> String {
    match u.strip_prefix("http://") {
        Some(rest) => format!("https://{}", rest),
        None => u.to_string(),
    }
}

fn live_url_from_str(v: &Value, ptr: &str) -> String {
    let s = v.pointer(ptr).and_then(|x| x.as_str()).unwrap_or("");
    if s.is_empty() { String::new() } else { httpsify(s) }
}

/// Convert live feed rooms into the same flat video shape used by the shell.
/// One followed account currently live, used by the 关注 nav live-avatar popover.
#[derive(Clone, Debug)]
pub struct FollowLiveEntry {
    pub room_id: String,
    pub web_rid: String,
    pub nickname: String,
    pub avatar: String,
    pub badge: String,
    pub title: String,
    pub item: Value,
}

/// 官方个人主页资料头所需的登录用户资料（/aweme/v1/web/user/profile/self/）。
#[derive(Clone, Debug, Default)]
pub struct SelfProfile {
    pub sec_uid: String,
    pub nickname: String,
    pub avatar: String,
    pub unique_id: String,
    pub following_count: u64,
    pub follower_count: u64,
    pub total_favorited: u64,
    pub aweme_count: u64,
}

fn json_u64(v: &Value, key: &str) -> u64 {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_u64().or_else(|| n.as_i64().map(|x| x.max(0) as u64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn parse_self_profile(v: &Value) -> SelfProfile {
    let u = match v.get("user") {
        Some(u) if u.is_object() => u,
        _ => return SelfProfile::default(),
    };
    let s = |k: &str| u.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let avatar = {
        let a = u.get("avatar_larger").or_else(|| u.get("avatar_medium")).or_else(|| u.get("avatar_thumb"));
        a.and_then(|a| a.get("url_list")).and_then(|l| l.as_array()).and_then(|l| l.first()).and_then(|x| x.as_str()).unwrap_or("").to_string()
    };
    SelfProfile {
        sec_uid: s("sec_uid"),
        nickname: s("nickname"),
        avatar,
        unique_id: s("unique_id"),
        following_count: json_u64(u, "following_count"),
        follower_count: json_u64(u, "follower_count").max(json_u64(u, "max_follower_count")),
        total_favorited: json_u64(u, "total_favorited"),
        aweme_count: json_u64(u, "aweme_count"),
    }
}

fn live_badge_of(d: &Value) -> String {
    fn walk(v: &Value, out: &mut String) {
        if !out.is_empty() {
            return;
        }
        match v {
            Value::String(s) => {
                if s.contains("福袋") {
                    *out = "福袋".into();
                } else if s.contains("红包") {
                    *out = "红包".into();
                }
            }
            Value::Array(a) => {
                for x in a.iter().take(8) {
                    walk(x, out);
                }
            }
            Value::Object(o) => {
                for (k, x) in o {
                    if k == "url_list" || k == "title" {
                        continue;
                    }
                    walk(x, out);
                }
            }
            _ => {}
        }
    }
    let mut out = String::new();
    if let Some(a) = d.get("assist_label") {
        walk(a, &mut out);
    }
    out
}

/// Convert one live room object (`/webcast/feed/` or `/webcast/web/feed/follow/`) into the
/// normalized live `aweme` shape consumed by `VideoItem::from_value`.
pub fn live_room_to_item(d: &Value) -> Option<Value> {
    live_room_to_item_hw(d, crate::live::hevc_main_hw_supported())
}

pub fn live_room_to_item_hw(d: &Value, allow_hevc: bool) -> Option<Value> {
    live_room_to_item_hw_with_alt(d, None, allow_hevc)
}

fn live_room_to_item_hw_with_alt(d: &Value, alt_stream: Option<&Value>, allow_hevc: bool) -> Option<Value> {
    let id = d.get("id_str").and_then(|x| x.as_str()).or_else(|| d.get("id").and_then(|x| x.as_str())).unwrap_or("").to_string();
    let id = if id.is_empty() { flex_id(d.get("id").unwrap_or(&Value::Null)) } else { id };
    if id.is_empty() {
        return None;
    }
    let title = d.get("title").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    let author = d.pointer("/owner/nickname").and_then(|x| x.as_str()).unwrap_or("抖音主播").to_string();
    let avatar = d.pointer("/owner/avatar_thumb/url_list/0").and_then(|x| x.as_str())
        .or_else(|| d.pointer("/cover/url_list/0").and_then(|x| x.as_str()))
        .unwrap_or("").to_string();
    let sec = d.pointer("/owner/sec_uid").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let uid = d.pointer("/owner/id_str").and_then(|x| x.as_str()).unwrap_or("").to_string();
    // D19：分档解析统一走 live::live_plan —— live_core_sdk_data.pull_data 新结构优先
    // （H.264/H.265，按 origin→md 排序），新结构缺失时退回老 flv_pull_url / hls_pull_url。
    let plan = crate::live::live_plan_with_alt(d, alt_stream, allow_hevc)?;
    let crate::live::LivePlan { chosen, tiers, backups: plan_backups, qualities } = plan;
    let primary = chosen.url.clone();
    let mut backups = plan_backups;
    let push_backup = |s: String, backups: &mut Vec<String>| {
        if !s.is_empty() && s != primary && !backups.contains(&s) && backups.len() < 8 {
            backups.push(s);
        }
    };
    for key in ["SD1", "SD2", "HD1", "FULL_HD1"] {
        let hls = live_url_from_str(d, &format!("/stream_url/hls_pull_url_map/{}", key));
        push_backup(hls, &mut backups);
    }
    // 老结构里单独的 hls_pull_url 也保留为最末兜底备流（主源已改为 FLV 分档）。
    push_backup(live_url_from_str(d, "/stream_url/hls_pull_url"), &mut backups);
    let desc = if title.is_empty() { format!("{} 正在直播", author) } else { format!("直播中 · {}", title) };
    // 直播广场封面：优先房间封面（横版），其次竖版封面 / 旧字段，最后兜底主播头像。
    let cover = ["/cover/url_list/0", "/room_cover/url_list/0", "/cover_vertical/url_list/0", "/owner/avatar_thumb/url_list/0"]
        .iter()
        .find_map(|p| d.pointer(p).and_then(|x| x.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string()))
        .unwrap_or_default();
    Some(json!({
        "aweme_id": format!("live_{}", id),
        "desc": desc,
        "cover": cover,
        "author": author.clone(),
        "author_avatar": avatar,
        "author_sec_uid": sec,
        "author_uid": uid,
        "aweme_type": 0,
        "create_time": 0,
        "declaration": "",
        "duration_ms": 0,
        "uri": "",
        "play_url": primary,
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
        "live_room_id": id,
        "live_quality": chosen.id.clone(),
        "live_quality_id": chosen.id.clone(),
        "live_quality_name": chosen.name.clone(),
        "live_online": d.get("user_count").and_then(|x| x.as_u64()).unwrap_or(0),
        "follow_status": crate::live::room_follow_status(d),
        // v1.0.72（U07d）：带 url 供播放页就地切清晰度（start_color_* 之外的字段保持原样）。
        "live_tiers": tiers.iter().map(|q| json!({
            "id": q.id, "name": q.name, "bitrate": q.bitrate,
            "width": q.width, "height": q.height, "fps": q.fps, "url": q.url,
            "codec": q.codec, "alt": crate::live::live_alt_url(&qualities, q),
        })).collect::<Vec<_>>()
    }))
}

/// Parse followed-live response from `/webcast/web/feed/follow/` (`data.data[].room`).
pub fn parse_follow_live(v: &Value) -> Vec<FollowLiveEntry> {
    parse_follow_live_hw(v, crate::live::hevc_main_hw_supported())
}

pub fn parse_follow_live_hw(v: &Value, allow_hevc: bool) -> Vec<FollowLiveEntry> {
    let mut out = Vec::new();
    let Some(list) = v.pointer("/data/data").and_then(|x| x.as_array()) else { return out };
    for wrap in list {
        let d = wrap.get("room").unwrap_or(wrap);
        let alt_stream = wrap.get("additional_stream_url").filter(|x| x.is_object());
        let Some(mut item) = live_room_to_item_hw_with_alt(d, alt_stream, allow_hevc) else { continue };
        item["follow_status"] = json!(1);
        let room_id = item.get("aweme_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let web_rid = wrap.get("web_rid").map(flex_id).unwrap_or_default().trim().to_string();
        item["live_web_rid"] = json!(web_rid);
        let nickname = d.pointer("/owner/nickname").and_then(|x| x.as_str()).unwrap_or("抖音主播").to_string();
        let avatar = d.pointer("/owner/avatar_thumb/url_list/0").and_then(|x| x.as_str())
            .or_else(|| d.pointer("/cover/url_list/0").and_then(|x| x.as_str()))
            .unwrap_or("").to_string();
        let badge = live_badge_of(d);
        let title = d.get("title").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        if out.iter().any(|e: &FollowLiveEntry| e.room_id == room_id) {
            continue;
        }
        out.push(FollowLiveEntry { room_id, web_rid, nickname, avatar, badge, title, item });
    }
    out
}

fn parse_live_rooms(v: &Value) -> Vec<Value> {
    parse_live_rooms_hw(v, crate::live::hevc_main_hw_supported())
}

fn parse_live_rooms_hw(v: &Value, allow_hevc: bool) -> Vec<Value> {
    let mut out = Vec::new();
    let list = match v.get("data").and_then(|x| x.as_array()) {
        Some(l) => l,
        None => return out,
    };
    for wrap in list {
        if wrap.get("is_ad").and_then(|x| x.as_bool()).unwrap_or(false) {
            continue;
        }
        let d = wrap.get("data").unwrap_or(wrap);
        if let Some(item) = live_room_to_item_hw(d, allow_hevc) {
            out.push(item);
        }
    }
    out
}

/// Single video detail by aweme_id (read-only; used when opening a notification item).

pub fn cmd_hotsearch(_pos: &[String], kv: &std::collections::HashMap<String, String>, _fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir, false)?;
    let list = st.fetch_hot_search()?;
    println!("[hotsearch] n={}", list.len());
    for (i, w) in list.iter().take(12).enumerate() {
        println!("#{} {}", i + 1, w);
    }
    Ok(())
}

pub fn cmd_watchlaterprobe(_pos: &[String], kv: &std::collections::HashMap<String, String>, _fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir.clone(), false)?;
    if let Some(sess) = crate::login::load_session(&state_dir) {
        st.set_login_cookie(sess.cookie_header());
        st.set_login_uid(sess.uid.clone());
    }
    let page = st.fetch_mine(4, 0)?;
    println!("[watchlater] raw_items={} parsed={} has_more={} next={}", page.items.len(), page.items.iter().filter_map(parse_aweme).count(), page.has_more, page.next_cursor);
    if let Some(first) = page.items.first() {
        let keys: Vec<String> = first.as_object().map(|o| o.keys().take(16).cloned().collect()).unwrap_or_default();
        println!("[watchlater] first keys={:?}", keys);
    }
    Ok(())
}

pub fn cmd_followlive(_pos: &[String], kv: &std::collections::HashMap<String, String>, _fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir.clone(), false)?;
    if let Some(sess) = crate::login::load_session(&state_dir) {
        st.set_login_cookie(sess.cookie_header());
        st.set_login_uid(sess.uid.clone());
        println!("[followlive] loaded login session uid_len={}", sess.uid.len());
    }
    let entries = st.fetch_follow_live()?;
    println!("[followlive] rooms={}", entries.len());
    for (i, e) in entries.iter().take(5).enumerate() {
        println!("[followlive] #{} id={} nick_len={} avatar={} badge={:?} title_len={}", i, e.room_id, e.nickname.chars().count(), !e.avatar.is_empty(), e.badge, e.title.chars().count());
    }
    Ok(())
}

/// D19 阶段 0 探针：登录态「我的关注」列表接口探测。只打印结构与计数，不打印任何用户内容。
pub fn cmd_followlistprobe(_pos: &[String], kv: &std::collections::HashMap<String, String>, _fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir.clone(), false)?;
    if let Some(sess) = crate::login::load_session(&state_dir) {
        st.set_login_cookie(sess.cookie_header());
        st.set_login_uid(sess.uid.clone());
    }
    if !st.has_login() {
        return Err("followlistprobe requires login session".into());
    }
    let me = st.self_sec_uid()?;
    let uid = st.login_uid.clone();
    let outdir = kv.get("--out").cloned().unwrap_or_else(|| ".".to_string());
    let _ = std::fs::create_dir_all(&outdir);
    let me_esc = query_escape(&me);
    let uid_esc = query_escape(&uid);
    let base_a = format!("sec_user_id={}&max_time=0&count=20&offset=0&source_type=3&address_book_access=1&gps_access=1&is_top=1", me_esc);
    let cases: Vec<(&str, &str, String)> = vec![
        ("A user/following/list sec_user_id", "/aweme/v1/web/user/following/list/", base_a.clone()),
        ("A2 user/following/list user_id", "/aweme/v1/web/user/following/list/", format!("user_id={}&max_time=0&count=20&offset=0&source_type=3", uid_esc)),
        ("B relation/following/list", "/aweme/v1/web/relation/following/list/", base_a.clone()),
        ("C user/follow/list", "/aweme/v1/web/user/follow/list/", base_a.clone()),
        ("D relation/list", "/aweme/v1/web/relation/list/", format!("sec_user_id={}&max_time=0&count=20&offset=0&source_type=3", me_esc)),
        ("E following/list v2", "/aweme/v1/web/user/following/list/v2/", base_a.clone()),
    ];
    for (i, (label, path, extra)) in cases.iter().enumerate() {
        match st.signed_get_raw(path, extra, "https://www.douyin.com/") {
            Ok((status, body, _ws)) => {
                let mut keys: Vec<String> = Vec::new();
                let mut code = String::new();
                let mut msg_len = 0usize;
                let mut arr_info = String::new();
                if let Ok(v) = serde_json::from_str::<Value>(&body) {
                    code = format!("{:?}", v.get("status_code"));
                    msg_len = v.get("status_msg").and_then(|x| x.as_str()).map(|s| s.chars().count()).unwrap_or(0);
                    if let Some(o) = v.as_object() {
                        keys = o.keys().take(12).cloned().collect();
                    }
                    for (name, val) in [("followings", v.get("followings")), ("user_list", v.get("user_list")), ("data", v.get("data")), ("list", v.get("list"))] {
                        if let Some(a) = val.and_then(|x| x.as_array()) {
                            let first_keys: Vec<String> = a.first().and_then(|f| f.as_object()).map(|o| o.keys().take(24).cloned().collect()).unwrap_or_default();
                            arr_info.push_str(&format!(" {}[{} keys={:?}]", name, a.len(), first_keys));
                        }
                    }
                }
                println!("[followlistprobe] #{} {} http={} body_len={} code={} msg_len={} keys={:?}{}", i, label, status, body.len(), code, msg_len, keys, arr_info);
                let _ = std::fs::write(format!("{}/followprobe_{}.json", outdir, i), &body);
            }
            Err(e) => println!("[followlistprobe] #{} {} err={}", i, label, e.chars().take(120).collect::<String>()),
        }
    }
    Ok(())
}

/// D19 诊断：登录态拉「我的关注」列表（只打印计数/长度，不打印昵称等个人数据）。
pub fn cmd_followlist(_pos: &[String], kv: &std::collections::HashMap<String, String>, fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir.clone(), false)?;
    if let Some(sess) = crate::login::load_session(&state_dir) {
        st.set_login_cookie(sess.cookie_header());
        st.set_login_uid(sess.uid.clone());
    }
    if !st.has_login() {
        return Err("followlist requires login session".into());
    }
    let pages: usize = kv.get("--pages").and_then(|s| s.parse().ok()).unwrap_or(1);
    let count: u32 = kv.get("--count").and_then(|s| s.parse().ok()).unwrap_or(20);
    let mut max_time: u64 = kv.get("--max").and_then(|s| s.parse().ok()).unwrap_or(0);
    let offset: u64 = kv.get("--offset").and_then(|s| s.parse().ok()).unwrap_or(0);
    let mut seen = std::collections::HashSet::new();
    for pi in 0..pages {
        let page = st.fetch_following_list(max_time, offset, count)?;
        let live_n = page.users.iter().filter(|u| u.live).count();
        let playable = page.users.iter().filter(|u| u.room_item.is_some()).count();
        let unread = page.users.iter().filter(|u| u.has_unread).count();
        let sv = page.users.iter().filter(|u| u.verify_kind == "blue").count();
        let yv = page.users.iter().filter(|u| u.verify_kind == "yellow").count();
        let mut fp: u64 = 1469598103934665603;
        for u in &page.users {
            for b in u.uid.as_bytes() {
                fp ^= *b as u64;
                fp = fp.wrapping_mul(1099511628211);
            }
            fp ^= 0xff;
            fp = fp.wrapping_mul(1099511628211);
        }
        println!(
            "[followlist] page={} users={} total={} mix_count={} has_more={} max_time={} min_time={} offset={} live={} playable={} unread={} blueV={} yellowV={} fp={:08x}",
            pi + 1, page.users.len(), page.total, page.mix_count, page.has_more, page.max_time, page.min_time, page.offset, live_n, playable, unread, sv, yv, (fp & 0xffff_ffff) as u32
        );
        if !fl.contains("--brief") {
            for (i, u) in page.users.iter().enumerate().take(6) {
                let tier = u.room_item.as_ref().map(|it| {
                    format!("{}:{}", it.get("live_quality").and_then(|x| x.as_str()).unwrap_or("-"), it.get("live_tiers").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0))
                }).unwrap_or_else(|| "-".into());
                println!(
                    "[followlist]   #{} nick_len={} verify={} live={} room_item={} tier={} title_len={} avatar={} secondary_len={}",
                    i, u.nickname.chars().count(), u.verify_kind, u.live, u.room_item.is_some(), tier, u.live_title.chars().count(), !u.avatar.is_empty(), u.secondary.chars().count()
                );
            }
        }
        for u in &page.users {
            seen.insert(u.uid.clone());
        }
        if !page.has_more || page.users.is_empty() {
            break;
        }
        // 翻页游标（实测）：服务端按关注时间倒序返回，下一页用 max_time=本页 min_time
        // （offset 被服务端忽略；带 source_type=3 会切到另一套「最早关注」排序，故请求只发基础四参）。
        if page.min_time == 0 || page.min_time == max_time {
            break;
        }
        max_time = page.min_time;
    }
    println!("[followlist] distinct={}", seen.len());
    Ok(())
}

/// D19 诊断：房间详情 reflow + FLV 分档解析（`--room <id>` 指定，或 `--feed` 取关注直播首个房间）。
pub fn cmd_livequal(_pos: &[String], kv: &std::collections::HashMap<String, String>, _fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir.clone(), false)?;
    if let Some(sess) = crate::login::load_session(&state_dir) {
        st.set_login_cookie(sess.cookie_header());
        st.set_login_uid(sess.uid.clone());
    }
    let mut room_id = kv.get("--room").cloned().unwrap_or_default();
    if room_id.is_empty() || _fl.contains("--feed") {
        let entries = st.fetch_follow_live()?;
        let first = entries.first().ok_or_else(|| "关注直播列表为空".to_string())?;
        room_id = first.room_id.trim_start_matches("live_").to_string();
        println!("[livequal] from follow live idx=0 room_id_ok={} entries={}", !room_id.is_empty(), entries.len());
    }
    let room_id = room_id.trim_start_matches("live_").to_string();
    let room = st.fetch_live_room_detail(&room_id)?;
    let qs = crate::live::parse_live_qualities(&room);
    let status = room.get("status").and_then(|x| x.as_i64()).unwrap_or(-1);
    let title_len = room.get("title").and_then(|x| x.as_str()).map(|s| s.chars().count()).unwrap_or(0);
    let online = room.get("user_count").and_then(|x| x.as_u64()).unwrap_or(0);
    println!("[livequal] room_id={} status={} title_len={} online={} qualities={} has_sdk_data={}", room_id, status, title_len, online, qs.len(), room.pointer("/stream_url/live_core_sdk_data").is_some());
    for (i, q) in qs.iter().enumerate() {
        println!(
            "[livequal]   #{} id={} name={} codec={} {}x{} fps={} bitrate={} https={} url_len={}",
            i, q.id, q.name, q.codec, q.width, q.height, q.fps, q.bitrate, q.url.starts_with("https://"), q.url.len()
        );
    }
    let hw_ok = crate::live::hevc_main_hw_supported();
    let gated = crate::live::parse_live_qualities_for_hw(&room, hw_ok);
    println!(
        "[livequal] hevc_hw={} gated_qualities={} gated_ids={:?}",
        hw_ok,
        gated.len(),
        gated.iter().map(|q| format!("{}:{}", q.id, q.codec)).collect::<Vec<_>>()
    );
    let wanted = kv.get("--wanted").map(|s| s.as_str()).unwrap_or("");
    let pick = crate::live::pick_live_quality(&gated, wanted);
    println!("[livequal] picked={:?}", pick.map(|q| (q.id.clone(), q.name.clone(), q.codec.clone())));
    Ok(())
}

/// D19 诊断：连抖音直播弹幕 WebSocket 拉 N 秒，只打印事件计数/长度（不打印昵称与弹幕正文）。
pub fn cmd_danmakuprobe(_pos: &[String], kv: &std::collections::HashMap<String, String>, _fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir, false)?;
    let mut room_id = kv.get("--room").cloned().unwrap_or_default();
    if room_id.is_empty() || _fl.contains("--feed") {
        let entries = st.fetch_follow_live()?;
        let first = entries.first().ok_or_else(|| "关注直播列表为空".to_string())?;
        room_id = first.room_id.trim_start_matches("live_").to_string();
    }
    let room_id = room_id.trim_start_matches("live_").to_string();
    let secs: u64 = kv.get("--secs").and_then(|s| s.parse().ok()).unwrap_or(20);
    let ttwid = st.ttwid.clone();
    let t0 = std::time::Instant::now();
    let mut cli = crate::live::DanmakuClient::connect(&room_id, &ttwid)?;
    println!("[danmaku] connected room_id={} host={} ttwid={} visitor_len={}", room_id, crate::live::DANMAKU_HOST, !ttwid.is_empty(), cli.visitor_id.len());
    let mut chats = 0usize;
    let mut enters = 0usize;
    let mut audiences = 0usize;
    let mut chat_chars = 0usize;
    let mut enter_chars = 0usize;
    let mut last_total = 0u64;
    let mut last_total_user = 0u64;
    let mut last_ranks = 0usize;
    let mut sample_rank = String::new();
    while t0.elapsed().as_secs() < secs {
        let evs = cli.poll(std::time::Duration::from_millis(500))?;
        for ev in evs {
            match ev {
                crate::live::LiveEvent::Chat { user, text } => {
                    chats += 1;
                    chat_chars += user.chars().count() + text.chars().count();
                }
                crate::live::LiveEvent::Enter { user, count } => {
                    enters += 1;
                    enter_chars += user.chars().count();
                    if count > 0 {
                        last_total = count;
                    }
                }
                crate::live::LiveEvent::Audience { total, total_user, ranks } => {
                    audiences += 1;
                    if total > 0 {
                        last_total = total;
                    }
                    last_total_user = total_user;
                    if !ranks.is_empty() {
                        last_ranks = ranks.len();
                        let r0 = &ranks[0];
                        sample_rank = format!("rank={} nick_len={} uid_nonempty={}", r0.rank, r0.nickname.chars().count(), !r0.uid.is_empty());
                    }
                }
                crate::live::LiveEvent::Connected | crate::live::LiveEvent::Disconnected => {}
            }
        }
    }
    println!(
        "[danmaku] secs={} frames={} heartbeats={} chats={} chat_chars={} enters={} enter_chars={} audiences={} last_total={} last_total_user={} ranks={} sample_rank=[{}]",
        secs, cli.frames, cli.heartbeats, chats, chat_chars, enters, enter_chars, audiences, last_total, last_total_user, last_ranks, sample_rank
    );
    let methods: Vec<String> = cli.methods.iter().map(|(k, v)| format!("{}={}", k, v)).collect();
    println!("[danmaku] methods=[{}]", methods.join(", "));
    Ok(())
}

pub fn cmd_liveprobe(_pos: &[String], kv: &std::collections::HashMap<String, String>, fl: &std::collections::HashSet<String>) -> Result<(), String> {
    // Guest-only probe: never loads login.json.
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir, false)?;
    let v = st.fetch_live_feed("0")?;
    if let Some(out) = kv.get("--raw-out") {
        fs::write(out, serde_json::to_string(&v).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        println!("[liveprobe] wrote raw -> {}", out);
    }
    let rooms = parse_live_rooms(&v);
    if let Some(out) = kv.get("--out") {
        if let Some(parent) = Path::new(out).parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(out, serde_json::to_string_pretty(&rooms).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        println!("[liveprobe] wrote {} rooms -> {}", rooms.len(), out);
    }
    if fl.contains("--url-first") {
        if let Some(u) = rooms.first().and_then(|r| r.get("play_url")).and_then(|x| x.as_str()) {
            println!("{}", u);
            return Ok(());
        }
        return Err("no live url".into());
    }
    println!("[liveprobe] status={:?} rooms={} backups_first={}", v.get("status_code"), rooms.len(), rooms.first().and_then(|r| r.pointer("/play_backup_urls")).and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0));
    if let Some(r) = rooms.first() {
        println!("[liveprobe] first id={:?} author={:?} desc={:?} play_scheme={}", r.get("aweme_id"), r.get("author"), r.get("desc"), r.get("play_url").and_then(|x| x.as_str()).map(|s| s.split("://").next().unwrap_or("")).unwrap_or(""));
    }
    Ok(())
}

pub fn cmd_feedsrc(_pos: &[String], kv: &std::collections::HashMap<String, String>, _fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir.clone(), false)?;
    if let Some(sess) = crate::login::load_session(&state_dir) {
        st.set_login_cookie(sess.cookie_header());
        st.set_login_uid(sess.uid.clone());
        println!("[feedsrc] loaded login session (uid_len={})", sess.uid.len());
    }
    let kind = kv.get("--source").cloned().unwrap_or_else(|| "picks".into());
    let source = match kind.as_str() {
        "recommend" => FeedSource::Recommend,
        "picks" => FeedSource::Picks(kv.get("--tag").and_then(|s| s.parse().ok()).unwrap_or(0)),
        "following" => FeedSource::Following,
        "friends" => FeedSource::Friends,
        "mine" => FeedSource::Mine,
        "author" => FeedSource::Author(kv.get("--sec").cloned().unwrap_or_default()),
        "search" => FeedSource::Search(
            kv.get("--keyword").cloned().unwrap_or_default(),
            kv.get("--sort").and_then(|s| s.parse().ok()).unwrap_or(0),
        ),
        "live" => FeedSource::Live,
        _ => return Err(format!("unknown source {}", kind)),
    };
    let page = st.fetch_source(&source, 1, 0)?;
    let mut skip_counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for a in &page.items {
        *skip_counts.entry(skip_reason(a).unwrap_or("ok").to_string()).or_insert(0) += 1;
    }
    println!("[feedsrc] skip_counts={:?}", skip_counts);
    for a in &page.items {
        if a.pointer("/video/play_addr/url_list").is_some() {
            println!("[feedsrc] has_play_addr skip={:?} commerce_info={:?} cell_room_null={} images={:?}", skip_reason(a), a.get("commerce_info"), a.get("cell_room").map(|x| x.is_null()).unwrap_or(true), a.get("images").map(|x| x.as_array().map(|y| y.len()).unwrap_or(0)).unwrap_or(0));
            break;
        }
    }
    let mut parsed = 0;
    if let Some(a) = page.items.first() {
        let keys: Vec<String> = a.as_object().map(|o| o.keys().take(14).cloned().collect()).unwrap_or_default();
        println!("[feedsrc] first keys={:?} skip={:?}", keys, skip_reason(a));
    }
    if _fl.contains("--inspect-authors") {
        let extra_pages: u64 = kv.get("--pages").and_then(|s| s.parse().ok()).unwrap_or(1);
        let mut all_items = page.items.clone();
        let mut cur = page.next_cursor;
        let mut more = page.has_more;
        for pi in 2..=extra_pages {
            if !more { break; }
            match st.fetch_source(&source, pi, cur) {
                Ok(p) => {
                    cur = p.next_cursor;
                    more = p.has_more;
                    all_items.extend(p.items.iter().cloned());
                    if p.items.is_empty() { break; }
                }
                Err(_) => break,
            }
        }
        for a in all_items.iter().take(120) {
            let au = a.get("author").cloned().unwrap_or(Value::Null);
            println!("[feedsrc] author={} uid={} sec={}",
                au.get("nickname").and_then(|x| x.as_str()).unwrap_or(""),
                au.get("uid").map(|x| x.as_str().map(|s| s.to_string()).unwrap_or_else(|| x.to_string())).unwrap_or_default(),
                au.get("sec_uid").and_then(|x| x.as_str()).unwrap_or(""));
        }
    }
    for a in &page.items {
        if parse_aweme(a).is_some() { parsed += 1; }
        if parsed == 1 {
            let title = a.get("desc").and_then(|x| x.as_str()).unwrap_or("");
            let author = a.get("author").and_then(|x| x.get("nickname")).and_then(|x| x.as_str()).unwrap_or("");
            println!("[feedsrc] first: author_len={} desc_len={} type={}", author.chars().count(), title.chars().count(), a.get("aweme_type").and_then(|x| x.as_i64()).unwrap_or(-1));
        }
    }
    println!("[feedsrc] source={} raw_items={} playable={} has_more={} next_cursor={}", source.key(), page.items.len(), parsed, page.has_more, page.next_cursor);
    for l in st.log.iter().rev().take(6) { println!("[feedsrc] log: {}", l); }
    if parsed == 0 { return Err("feedsrc: no playable videos".into()); }
    Ok(())
}

/// Read-only diagnostic: print the logged-in user's follow_status for a public sec_uid.
pub fn cmd_userstat(_pos: &[String], kv: &std::collections::HashMap<String, String>, _fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir.clone(), false)?;
    if let Some(sess) = crate::login::load_session(&state_dir) {
        st.set_login_cookie(sess.cookie_header());
        st.set_login_uid(sess.uid.clone());
    }
    let sec = kv.get("--sec").cloned().unwrap_or_default();
    if sec.is_empty() { return Err("userstat requires --sec <sec_uid>".into()); }
    let extra = format!("publish_video_strategy_type=2&source=channel_pc_web&personal_center_strategy=1&sec_user_id={}", query_escape(&sec));
    let v = st.get_json_signed("/aweme/v1/web/user/profile/other/", &extra, "https://www.douyin.com/")?;
    let u = v.get("user").cloned().unwrap_or(Value::Null);
    println!("[userstat] status_code={:?} status_msg={:?} has_user={} nickname_len={} follow_status={:?} follower_count={:?} aweme_count={:?}",
        v.get("status_code"), v.get("status_msg"), !u.is_null(),
        u.get("nickname").and_then(|x| x.as_str()).map(|s| s.chars().count()).unwrap_or(0),
        u.get("follow_status"), u.get("follower_count"), u.get("aweme_count"));
    Ok(())
}

/// 隐藏诊断：按关键词搜视频并列出各档（含 HDR_bit/HDR_type 标注），用于定位 10-bit/P010 素材。
pub fn cmd_searchprobe(pos: &[String], kv: &std::collections::HashMap<String, String>, _fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let keyword = pos
        .first()
        .cloned()
        .or_else(|| kv.get("--keyword").cloned())
        .ok_or("searchprobe <keyword> [--sort 0] [--pages 1] [--out f.json]")?;
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let sort: i32 = kv.get("--sort").and_then(|s| s.parse().ok()).unwrap_or(0);
    let pages: u64 = kv.get("--pages").and_then(|s| s.parse().ok()).unwrap_or(1);
    let mut st = FeedState::new(state_dir.clone(), false)?;
    if let Some(sess) = crate::login::load_session(&state_dir) {
        st.set_login_cookie(sess.cookie_header());
        st.set_login_uid(sess.uid.clone());
    }
    let src = FeedSource::Search(keyword.clone(), sort.clamp(0, 3) as u8);
    // 诊断用：先走一次综合搜索拿到同关键词 search_id，再验证视频页签（--warm）。
    if kv.contains_key("--warm") && sort != SEARCH_GENERAL_MODE as i32 {
        let _ = st.fetch_search_page(&keyword, 0, SEARCH_GENERAL_MODE, &SearchQueryOpts::default(), None);
    }
    let mut videos: Vec<Value> = Vec::new();
    let mut cursor = 0i64;
    let mut has_more = true;
    for pi in 1..=pages.max(1) {
        if !has_more {
            break;
        }
        match st.fetch_source(&src, pi, cursor) {
            Ok(page) => {
                for a in &page.items {
                    if let Some(v) = parse_aweme(a) {
                        videos.push(v);
                    }
                }
                cursor = page.next_cursor;
                has_more = page.has_more;
            }
            Err(e) => {
                crate::logln!("[searchprobe] page {} failed: {}", pi, e);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    let mut hdr_count = 0usize;
    for v in &videos {
        let id = v.get("aweme_id").and_then(|x| x.as_str()).unwrap_or("");
        let gears = v.get("gears").and_then(|x| x.as_array()).cloned().unwrap_or_default();
        let mut parts: Vec<String> = Vec::new();
        for g in &gears {
            let gname = g.get("gear").and_then(|x| x.as_str()).unwrap_or("");
            let hb = g.get("hdr_bit").and_then(|x| x.as_str()).unwrap_or("");
            let ht = g.get("hdr_type").and_then(|x| x.as_str()).unwrap_or("");
            let h265 = g.get("is_h265").and_then(|x| x.as_i64()).unwrap_or(0);
            if !hb.is_empty() || !ht.is_empty() {
                hdr_count += 1;
            }
            let interesting = (!hb.is_empty() || !ht.is_empty())
                || gname.starts_with("adapt_lowest")
                || (h265 != 0 && gname == "1080_1_1");
            if interesting {
                parts.push(format!(
                    "{}:h265={},hdr_bit={},hdr_type={},{}x{}",
                    gname,
                    h265,
                    hb,
                    ht,
                    g.get("w").and_then(|x| x.as_i64()).unwrap_or(0),
                    g.get("h").and_then(|x| x.as_i64()).unwrap_or(0)
                ));
            }
        }
        println!("[searchprobe] {} gears={} {}", id, gears.len(), parts.join(" ; "));
    }
    println!(
        "[searchprobe] keyword={:?} videos={} hdr_gears={}",
        keyword,
        videos.len(),
        hdr_count
    );
    if let Some(out) = kv.get("--out") {
        if let Some(p) = Path::new(out).parent() {
            let _ = fs::create_dir_all(p);
        }
        fs::write(
            out,
            serde_json::to_string_pretty(&json!({"keyword": keyword, "videos": videos})).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        println!("[searchprobe] wrote {}", out);
    }
    Ok(())
}

/// 隐藏诊断：登录态实测四条 Argus 加门路径，输出 HTTP 状态码 + status_code + 数据条数。
/// 用法：Rustreel websignprobe [--state DIR] [--aweme-id ID] [--sec SEC_UID]
pub fn cmd_websignprobe(pos: &[String], kv: &std::collections::HashMap<String, String>, _fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir.clone(), false)?;
    if let Some(sess) = crate::login::load_session(&state_dir) {
        st.set_login_cookie(sess.cookie_header());
        st.set_login_uid(sess.uid.clone());
    }
    st.sync_from_jar();
    println!(
        "[websignprobe] login={} uifid_present={} uifid_len={} fp_present={} jar_cookies={}",
        st.has_login() as u8,
        !st.uifid.is_empty() as u8,
        st.uifid.len(),
        !st.fp.is_empty() as u8,
        st.jar.snapshot().len()
    );
    if !st.has_login() {
        return Err("websignprobe: not logged in (login.json missing/invalid)".into());
    }

    fn status_of(v: &Value) -> i64 {
        v.get("status_code").and_then(|x| x.as_i64()).unwrap_or(-1)
    }
    fn list_count(v: &Value) -> usize {
        v.get("aweme_list")
            .and_then(|x| x.as_array())
            .map(|a| a.len())
            .or_else(|| v.get("data").and_then(|x| x.as_array()).map(|a| a.len()))
            .unwrap_or(0)
    }

    let mut sec = kv.get("--sec").cloned().unwrap_or_default();
    if sec.is_empty() {
        let (http, body, _) = st.signed_get_raw("/aweme/v1/web/user/profile/self/", "", "https://www.douyin.com/")?;
        let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        sec = v.pointer("/user/sec_uid").and_then(|x| x.as_str()).unwrap_or("").to_string();
        println!(
            "[websignprobe] resolve_self http={} status_code={} sec_present={}",
            http, status_of(&v), !sec.is_empty() as u8
        );
    }

    let post_sec = kv.get("--post-sec").cloned().filter(|s| !s.is_empty()).unwrap_or_else(|| sec.clone());
    let mut aweme_id = pos.first().cloned().or_else(|| kv.get("--aweme-id").cloned()).unwrap_or_default();
    if aweme_id.is_empty() {
        if let Ok(v) = st.fetch_page(1) {
            aweme_id = v
                .pointer("/aweme_list/0/aweme_id")
                .map(|x| x.as_str().map(|s| s.to_string()).unwrap_or_else(|| x.to_string()))
                .unwrap_or_default();
        }
        println!("[websignprobe] resolve_aweme_id from tab/feed -> present={}", !aweme_id.is_empty() as u8);
    }

    // 1) aweme/post (GET, protected). Defaults to the logged-in account (0 works if the
    // account has none); pass --post-sec SEC_UID of a public author to see non-empty data.
    if !post_sec.is_empty() {
        let extra = format!(
            "sec_user_id={}&max_cursor=0&locate_query=false&show_live_replay_strategy=1&need_time_list=1&time_list_query=0&whale_cut_token=&cut_version=1&count=18&publish_video_strategy_type=2",
            query_escape(&post_sec)
        );
        let referer = format!("https://www.douyin.com/user/{}", post_sec);
        let (http, body, signed) = st.signed_get_raw("/aweme/v1/web/aweme/post/", &extra, &referer)?;
        let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let items = list_count(&v);
        println!("[websignprobe] path=/aweme/v1/web/aweme/post/ method=GET http={} status_code={} items={} signed={} body_len={} sec=self_by_default={}",
            http, status_of(&v), items, signed as u8, body.len(), (post_sec == sec) as u8);
        if http != 200 || status_of(&v) != 0 || items == 0 {
            println!("[websignprobe]   body={}", body.chars().take(240).collect::<String>());
        }
    } else {
        println!("[websignprobe] path=/aweme/v1/web/aweme/post/ skipped: no sec_uid");
    }

    // 2) aweme/favorite (GET, protected)
    if !sec.is_empty() {
        let extra = format!(
            "sec_user_id={}&max_cursor=0&min_cursor=0&whale_cut_token=&cut_version=1&count=18&publish_video_strategy_type=2",
            query_escape(&sec)
        );
        let referer = format!("https://www.douyin.com/user/{}?showTab=like", sec);
        let (http, body, signed) = st.signed_get_raw("/aweme/v1/web/aweme/favorite/", &extra, &referer)?;
        let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let items = list_count(&v);
        println!("[websignprobe] path=/aweme/v1/web/aweme/favorite/ method=GET http={} status_code={} items={} signed={} body_len={}",
            http, status_of(&v), items, signed as u8, body.len());
        if http != 200 || status_of(&v) != 0 || items == 0 {
            println!("[websignprobe]   body={}", body.chars().take(240).collect::<String>());
        }
    } else {
        println!("[websignprobe] path=/aweme/v1/web/aweme/favorite/ skipped: no sec_uid");
    }

    // 3) aweme/detail (GET, protected)
    if !aweme_id.is_empty() {
        let extra = format!("aweme_id={}", query_escape(&aweme_id));
        let (http, body, signed) = st.signed_get_raw("/aweme/v1/web/aweme/detail/", &extra, "https://www.douyin.com/")?;
        let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let items = if v.get("aweme_detail").map(|x| !x.is_null()).unwrap_or(false) { 1 } else { 0 };
        println!("[websignprobe] path=/aweme/v1/web/aweme/detail/ method=GET http={} status_code={} items={} signed={} body_len={}",
            http, status_of(&v), items, signed as u8, body.len());
        if http != 200 || status_of(&v) != 0 {
            println!("[websignprobe]   body={}", body.chars().take(240).collect::<String>());
        }
    } else {
        println!("[websignprobe] path=/aweme/v1/web/aweme/detail/ skipped: no aweme_id");
    }

    // 4) aweme/listcollection (POST read-style, protected; same signed_query chain)
    {
        let extra = "publish_video_strategy_type=2";
        let body = "count=10&cursor=0";
        let (http, text, signed) = st.post_signed_raw("/aweme/v1/web/aweme/listcollection/", extra, body, "https://www.douyin.com/")?;
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        println!("[websignprobe] path=/aweme/v1/web/aweme/listcollection/ method=POST http={} status_code={} items={} signed={} body_len={}",
            http, status_of(&v), list_count(&v), signed as u8, text.len());
        if http != 200 || status_of(&v) != 0 {
            println!("[websignprobe]   body={}", text.chars().take(240).collect::<String>());
        }
    }

    Ok(())
}

/// 隐藏诊断（v1.0.72 批次1）：通用签名探针，按路径发起一次 GET/POST 并把原始响应写入 `--out`。
/// 仅打印 HTTP 状态 / status_code / 顶层字段与数组长度，不打印用户内容（脱敏口径）。
/// 用法：Rustreel rawprobe --state DIR (--get PATH | --live PATH | --post PATH | --post-plain PATH)
///        [--extra "k=v&..." --body "k=v&..." --referer URL --base URL --out FILE --show N]
// ---------------------------------------------------------------- improbe
/// 只读 IM 探针（`improbe --op init|convlist|history|members`）。
/// 只发送读类 command（2043/2006/301/605），不包含任何写入口；原始响应只保存到 `--out` 指定的本地临时路径。
fn pb_printable(raw: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(raw).ok()?;
    if s.is_empty() {
        return None;
    }
    if s.chars().all(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t')) {
        Some(s.to_string())
    } else {
        None
    }
}

fn pb_dump_into(data: &[u8], depth: usize, out: &mut String, full: bool) {
    let pad = "  ".repeat(depth);
    let fs = match pb_fields(data) {
        Ok(f) => f,
        Err(_) => {
            out.push_str(&format!("{}<unparsed len={}>\n", pad, data.len()));
            return;
        }
    };
    for f in fs {
        if f.v != 0 || f.raw.is_empty() {
            // 纯 varint（或空 bytes 字段）
            if f.raw.is_empty() {
                out.push_str(&format!("{}{}: varint {}\n", pad, f.n, f.v));
            }
        } else if let Some(s) = pb_printable(&f.raw) {
            let preview = if full {
                s.chars().take(240).collect::<String>()
            } else if s.starts_with('{') || s.starts_with('[') {
                match serde_json::from_str::<Value>(&s) {
                    Ok(v) => {
                        if let Some(o) = v.as_object() {
                            let keys: Vec<String> = o.keys().take(24).cloned().collect();
                            format!("json keys=[{}]", keys.join(","))
                        } else if let Some(a) = v.as_array() {
                            format!("json array len={}", a.len())
                        } else {
                            format!("str len={}", s.chars().count())
                        }
                    }
                    Err(_) => format!("str len={}", s.chars().count()),
                }
            } else {
                format!("str len={} {}", s.chars().count(), s.chars().take(18).collect::<String>())
            };
            out.push_str(&format!("{}{}: {}\n", pad, f.n, preview));
            if depth < 5 {
                pb_dump_into(&f.raw, depth + 1, out, full);
            }
        } else if depth < 6 {
            out.push_str(&format!("{}{}: msg len={}\n", pad, f.n, f.raw.len()));
            pb_dump_into(&f.raw, depth + 1, out, full);
        } else {
            out.push_str(&format!("{}{}: bytes len={}\n", pad, f.n, f.raw.len()));
        }
    }
}

pub fn cmd_improbe(_pos: &[String], kv: &std::collections::HashMap<String, String>, _fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir.clone(), false)?;
    if let Some(sess) = crate::login::load_session(&state_dir) {
        st.set_login_cookie(sess.cookie_header());
        st.set_login_uid(sess.uid.clone());
    }
    if !st.has_login() {
        return Err("improbe: not logged in".into());
    }
    let num = |k: &str, d: u64| kv.get(k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(d);
    let op = kv.get("--op").cloned().unwrap_or_else(|| "init".into());
    if op == "chatsunread" {
        let chats = st.fetch_chats()?;
        for (i, c) in chats.iter().enumerate() {
            if c.last_msg_seq > 0 || c.last_msg_index > 0 || c.unread > 0 {
                println!(
                    "#{} type={} unread={} last_seq={} last_idx={}",
                    i, c.conv_type, c.unread, c.last_msg_seq, c.last_msg_index
                );
            }
        }
        println!("chats_total={} chats_count={}", display_total(&chats), chats.len());
        let native = st.fetch_im_unread_total_native()?;
        println!("native_total={}", native);
        return Ok(());
    }
    let (cmd, path, body): (u64, &str, Vec<u8>) = match op.as_str() {
        "init" => (2043, "/v1/message/get_message_by_init", Vec::new()),
        "convlist" => {
            let mut b = Vec::new();
            pb_uint(&mut b, 1, num("--sort", 0));
            pb_uint(&mut b, 2, num("--cursor", 0));
            pb_uint(&mut b, 3, num("--con-type", 0));
            pb_uint(&mut b, 4, num("--limit", 50));
            if let Some(v) = kv.get("--include-role") { pb_uint(&mut b, 5, v.parse().unwrap_or(0)); }
            if let Some(v) = kv.get("--exclude-role") { pb_uint(&mut b, 6, v.parse().unwrap_or(0)); }
            if kv.get("--cold").map(|s| s == "1").unwrap_or(false) { pb_uint(&mut b, 8, 1); }
            if let Some(v) = kv.get("--push-status") { pb_uint(&mut b, 10, v.parse().unwrap_or(0)); }
            (2006, "/v1/conversation/list", b)
        }
        "history" => {
            let id = kv.get("--conv").cloned().ok_or("history 需要 --conv")?;
            let mut b = Vec::new();
            pb_str(&mut b, 1, &id);
            pb_uint(&mut b, 2, num("--conv-type", 1));
            if num("--short", 0) != 0 { pb_uint(&mut b, 3, num("--short", 0)); }
            pb_uint(&mut b, 4, num("--dir", 3));
            pb_uint(&mut b, 5, num("--anchor", 0));
            pb_uint(&mut b, 6, num("--limit", 20));
            (301, "/v1/message/get_by_conversation", b)
        }
        "members" => {
            let id = kv.get("--conv").cloned().ok_or("members 需要 --conv")?;
            let mut b = Vec::new();
            pb_str(&mut b, 1, &id);
            pb_uint(&mut b, 2, num("--short", 0));
            pb_uint(&mut b, 3, num("--conv-type", 2));
            pb_uint(&mut b, 4, num("--cursor", 0));
            pb_uint(&mut b, 5, num("--limit", 50));
            (605, "/v1/conversation/participants_list", b)
        }
        "readindex" => {
            let id = kv.get("--conv").cloned().ok_or("readindex 需要 --conv")?;
            let mut b = Vec::new();
            pb_uint(&mut b, 1, num("--short", 0));
            pb_uint(&mut b, 2, num("--conv-type", 1));
            pb_str(&mut b, 3, &id);
            (2000, "/v3/conversation/get_read_index", b)
        }
        "batchreadindex" => {
            let list = kv.get("--batch").cloned().ok_or("batchreadindex 需要 --batch id|short|type;...")?;
            let mut ids: Vec<String> = Vec::new();
            let mut shorts: Vec<u64> = Vec::new();
            let mut b = Vec::new();
            for one in list.split(';').filter(|s| !s.trim().is_empty()) {
                let seg: Vec<&str> = one.split('|').collect();
                if seg.len() < 2 { continue; }
                ids.push(seg[0].to_string());
                shorts.push(seg[1].parse().unwrap_or(0));
            }
            for id in &ids { pb_str(&mut b, 1, id); }
            for s in &shorts { pb_uint(&mut b, 2, *s); }
            if let Some(v) = kv.get("--from") { pb_str(&mut b, 3, v); }
            if kv.get("--min").map(|s| s == "1").unwrap_or(false) { pb_uint(&mut b, 4, 1); }
            (2038, "/v1/conversation/batch_get_conversation_participants_readindex", b)
        }
        other => return Err(format!("improbe: unknown op {}", other)),
    };
    let (status, bytes) = st.im_post_raw(path, cmd, &body)?;
    let envelope = pb_fields(&bytes).map_err(|e| format!("envelope parse: {}", e))?;
    let mut summary = String::new();
    let mut status_code = 0u64;
    let mut status_msg = String::new();
    for f in &envelope {
        if f.n == 3 { status_code = f.v; }
        if f.n == 4 { status_msg = String::from_utf8_lossy(&f.raw).to_string(); }
        if f.raw.is_empty() {
            summary.push_str(&format!("field {} varint={}\n", f.n, f.v));
        } else {
            summary.push_str(&format!("field {} bytes len={}\n", f.n, f.raw.len()));
        }
    }
    println!("[improbe] op={} cmd={} http={} envelope_len={} status_code={} msg_len={}", op, cmd, status, bytes.len(), status_code, status_msg.chars().count());
    print!("{}", summary);
    if let Some(out) = kv.get("--raw") {
        std::fs::write(out, &bytes).map_err(|e| e.to_string())?;
    }
    let full = kv.get("--full").map(|s| s == "1").unwrap_or(false);
    match FeedState::im_unwrap_response(cmd, status, &bytes, path) {
        Ok(payload) => {
            println!("[improbe] body_len={}", payload.len());
            let mut tree = String::new();
            pb_dump_into(&payload, 0, &mut tree, full);
            if let Some(out) = kv.get("--out") {
                std::fs::write(out, &tree).map_err(|e| e.to_string())?;
                println!("[improbe] tree saved {}", out);
            } else {
                print!("{}", tree);
            }
        }
        Err(e) => {
            println!("[improbe] unwrap failed: {}", e);
            let mut tree = String::new();
            pb_dump_into(&bytes, 0, &mut tree, full);
            if let Some(out) = kv.get("--out") {
                std::fs::write(out, &tree).map_err(|e| e.to_string())?;
                println!("[improbe] envelope tree saved {}", out);
            }
        }
    }
    Ok(())
}

pub fn cmd_rawprobe(pos: &[String], kv: &std::collections::HashMap<String, String>, fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let mut st = FeedState::new(state_dir.clone(), false)?;
    if let Some(sess) = crate::login::load_session(&state_dir) {
        st.set_login_cookie(sess.cookie_header());
        st.set_login_uid(sess.uid.clone());
    }
    let extra = kv.get("--extra").cloned().unwrap_or_default();
    let body = kv.get("--body").cloned().unwrap_or_default();
    let referer = kv.get("--referer").cloned().unwrap_or_else(|| "https://www.douyin.com/".to_string());
    if fl.contains("--no-uifid") {
        // 去掉 jar 内 UIFID/UIFID_TEMP cookie，sync_from_jar 后 uifid 为空（不带 uifid 头、websign）。
        let hdr = st.jar.header();
        let kept: Vec<&str> = hdr
            .split(';')
            .map(|s| s.trim())
            .filter(|p| !p.is_empty() && !p.starts_with("UIFID=") && !p.starts_with("UIFID_TEMP="))
            .collect();
        if !hdr.is_empty() {
            st.jar.replace_header(&kept.join("; "));
        }
        st.uifid.clear();
        st.sync_from_jar();
    }
    let (label, status, text) = if let Some(path) = kv.get("--get").or_else(|| pos.first().filter(|_| kv.get("--live").is_none() && kv.get("--live-post").is_none() && kv.get("--live-get2").is_none() && kv.get("--post").is_none() && kv.get("--post-plain").is_none())) {
        let (status, body, _ws) = st.signed_get_raw(path, &extra, &referer)?;
        (format!("GET {}", path), status, body)
    } else if let Some(path) = kv.get("--live") {
        st.sync_from_jar();
        let query = live_signed_query(&mut st.signer, &mut st.rng, &extra);
        let base = kv.get("--base").cloned().unwrap_or_else(|| LIVE_HOST.to_string());
        let url = format!("{}{}?{}", base, path, query);
        let cookie = st.cookie_header();
        let headers = [("User-Agent", UA), ("Referer", referer.as_str()), ("Cookie", cookie.as_str())];
        let (status, resp) = st.http.get(&url, &headers)?;
        let text = resp.into_string().unwrap_or_default();
        (format!("LIVE-GET {}", path), status, text)
    } else if let Some(path) = kv.get("--live-post") {
        // 探针：直播域 POST（live.douyin.com，live_signed_query 签名；用于 /webcast/room/like/ 等写接口探测）
        st.sync_from_jar();
        let query = live_signed_query(&mut st.signer, &mut st.rng, &extra);
        let base = kv.get("--base").cloned().unwrap_or_else(|| "https://live.douyin.com".to_string());
        let url = format!("{}{}?{}", base, path, query);
        let cookie = st.cookie_header();
        let csrf = st.csrf_token();
        let mut headers: Vec<(&str, &str)> = vec![
            ("User-Agent", UA),
            ("Referer", referer.as_str()),
            ("Origin", "https://live.douyin.com"),
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Cookie", cookie.as_str()),
        ];
        if let Some(t) = csrf.as_deref() {
            headers.push(("x-secsdk-csrf-token", t));
        }
        let (status, resp) = st.http.post_form(&url, &headers, &body)?;
        let text = resp.into_string().unwrap_or_default();
        (format!("LIVE-POST {}", path), status, text)
    } else if let Some(path) = kv.get("--live-get2") {
        // 探针：直播域 GET（Origin live + bd-ticket guard + csrf；用于 /webcast/room/chat/ 探测）
        st.sync_from_jar();
        if st.guard.is_none() {
            st.reload_guard();
        }
        let query = live_signed_query(&mut st.signer, &mut st.rng, &extra);
        let base = kv.get("--base").cloned().unwrap_or_else(|| "https://live.douyin.com".to_string());
        let url = format!("{}{}?{}", base, path, query);
        let cookie = st.cookie_header();
        let csrf = st.csrf_token();
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let gh = st.guard.as_ref().map(|g| g.headers(path, ts));
        let mut headers: Vec<(&str, &str)> = vec![
            ("User-Agent", UA),
            ("Referer", referer.as_str()),
            ("Origin", "https://live.douyin.com"),
            ("Cookie", cookie.as_str()),
        ];
        if let Some(gh) = gh.as_ref() {
            headers.push(("bd-ticket-guard-client-data", gh.client_data.as_str()));
            headers.push(("bd-ticket-guard-ree-public-key", gh.public_key.as_str()));
            headers.push(("bd-ticket-guard-version", "2"));
            headers.push(("bd-ticket-guard-web-version", "2"));
            headers.push(("bd-ticket-guard-web-sign-type", "1"));
        }
        if let Some(t) = csrf.as_deref() {
            headers.push(("x-secsdk-csrf-token", t));
        }
        let (status, resp) = st.http.get(&url, &headers)?;
        let text = resp.into_string().unwrap_or_default();
        (format!("LIVE-GET2 {}", path), status, text)
    } else if let Some(path) = kv.get("--post") {
        match st.post_write_signed(path, &extra, &body, &referer) {
            Ok(v) => (format!("WRITE-POST {}", path), 200, v.to_string()),
            Err(e) => {
                // 失败时仍把错误原样带出（含 HTTP/status_code），由调用方按风控停报口径判断。
                println!("[rawprobe] {} err={}", path, e.chars().take(200).collect::<String>());
                return Ok(());
            }
        }
    } else if let Some(path) = kv.get("--post-plain") {
        let (status, text, ws) = st.post_signed_raw(path, &extra, &body, &referer)?;
        println!("[rawprobe] {} signed={}", path, ws as u8);
        (format!("POST {}", path), status, text)
    } else {
        return Err("rawprobe: need --get/--live/--post/--post-plain PATH".into());
    };
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let code = v.get("status_code").map(|x| x.to_string()).unwrap_or_else(|| "-".into());
    let mut keys: Vec<String> = v.as_object().map(|o| o.keys().take(24).cloned().collect()).unwrap_or_default();
    keys.sort();
    let mut arrs: Vec<String> = Vec::new();
    if let Some(o) = v.as_object() {
        for (k, val) in o {
            if let Some(a) = val.as_array() {
                let first_keys: Vec<String> = a.first().and_then(|f| f.as_object()).map(|m| m.keys().take(14).cloned().collect()).unwrap_or_default();
                arrs.push(format!("{}[{} keys={:?}]", k, a.len(), first_keys));
            }
        }
    }
    let login = if st.has_login() { 1 } else { 0 };
    println!("[rawprobe] {} login={} http={} body_len={} status_code={} keys={:?}", label, login, status, text.len(), code, keys);
    if !arrs.is_empty() {
        println!("[rawprobe] arrays: {}", arrs.join(" "));
    }
    if let Some(show) = kv.get("--show").and_then(|s| s.parse::<usize>().ok()) {
        let cut: String = text.chars().take(show).collect();
        println!("[rawprobe] body={}", cut);
    }
    if let Some(out) = kv.get("--out") {
        if let Some(p) = Path::new(out).parent() {
            let _ = fs::create_dir_all(p);
        }
        fs::write(out, &text).map_err(|e| e.to_string())?;
        println!("[rawprobe] wrote {}", out);
    }
    Ok(())
}

pub fn cmd_feed(pos: &[String], kv: &std::collections::HashMap<String, String>, fl: &std::collections::HashSet<String>) -> Result<(), String> {
    let _ = pos;
    let pages: u64 = kv.get("--pages").and_then(|s| s.parse().ok()).unwrap_or(4);
    let start: u64 = kv.get("--start").and_then(|s| s.parse().ok()).unwrap_or(1);
    let state_dir = kv.get("--state").map(PathBuf::from).unwrap_or_else(default_state_dir);
    let refresh = fl.contains("--refresh");
    let mut st = FeedState::new(state_dir.clone(), refresh)?;
    let ttwid_source = if st.ttwid_from_cache { "cache" } else { "registered" };
    let mut videos: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut pages_ok = 0u64;
    let mut pages_failed = 0u64;
    let mut raw_items = 0u64;
    let mut skipped_no_play = 0u64;
    let mut page_log: Vec<Value> = Vec::new();

    for i in 0..pages {
        let idx = start + i;
        match st.fetch_page(idx) {
            Ok(v) => {
                pages_ok += 1;
                let list = v.get("aweme_list").and_then(|x| x.as_array()).cloned().unwrap_or_default();
                let n = list.len();
                raw_items += n as u64;
                let mut kept = 0;
                for a in &list {
                    if let Some(parsed) = parse_aweme(a) {
                        let id = parsed.get("aweme_id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        if seen.insert(id) {
                            videos.push(parsed);
                            kept += 1;
                        }
                    } else {
                        skipped_no_play += 1;
                    }
                }
                let more = v.get("has_more").and_then(|x| x.as_i64()).unwrap_or(-1);
                let extra = v.get("extra").and_then(|e| e.get("logid")).and_then(|x| x.as_str()).unwrap_or("");
                println!("[feed] page {} (refresh_index={}): items={} kept={} total={} has_more={}", i + 1, idx, n, kept, videos.len(), more);
                page_log.push(json!({"page": i + 1, "refresh_index": idx, "items": n, "kept": kept, "has_more": more, "logid": extra}));
            }
            Err(e) => {
                pages_failed += 1;
                crate::logln!("[feed] page {} failed: {}", i + 1, e);
                page_log.push(json!({"page": i + 1, "refresh_index": idx, "error": e}));
            }
        }
        std::thread::sleep(Duration::from_millis(700));
    }

    let hevc_n = videos.iter().filter(|v| v.get("has_hevc").and_then(|x| x.as_bool()).unwrap_or(false)).count();
    let doc = json!({
        "fetched_at_unix": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
        "fetched_at_ms": now_ms(),
        "endpoint": format!("{}{}", FEED_HOST, FEED_PATH),
        "pages_requested": pages,
        "pages_ok": pages_ok,
        "pages_failed": pages_failed,
        "raw_items": raw_items,
        "skipped_non_video_or_ad": skipped_no_play,
        "video_count": videos.len(),
        "hevc_capable_count": hevc_n,
        "ttwid_source": ttwid_source,
        "ttwid_cached": st.ttwid_from_cache,
        "used_proxy": st.http.used_proxy,
        "retry_log": st.log,
        "page_log": page_log,
        "videos": videos,
    });
    if let Some(out) = kv.get("--out") {
        if let Some(parent) = Path::new(out).parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(out, serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        println!("[feed] wrote {} ({} videos, {} with HEVC gears) -> {}", out, videos.len(), hevc_n, out);
    } else {
        println!("{}", serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?);
    }
    if videos.is_empty() {
        return Err(format!("feed: no videos fetched (pages_ok={} pages_failed={})", pages_ok, pages_failed));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn salt_matches_public_default() {
        assert_eq!(SALT.len(), 4);
        assert_eq!(SALT, "dhzx");
    }

    #[test]
    fn sm3_known_vector() {
        let d = sm3(b"abc");
        let hex: String = d.iter().map(|b| format!("{:02x}", b)).collect();
        assert_eq!(hex, "66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0");
    }

    #[test]
    fn abogus_shape() {
        let mut s = Signer::new();
        let sig = s.sign("device_platform=webapp&aid=6383&msToken=abc", "");
        assert!(sig.len() > 120, "sig len {}", sig.len());
        assert!(sig.chars().all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '-' || c == '='));
    }

    #[test]
    fn csrf_cache_validity_guards() {
        // 认证指纹一致且未过 TTL 才命中缓存。
        let fresh = CsrfCache { token: "tok".into(), at: Instant::now(), key: "fp-a".into() };
        assert!(fresh.valid("fp-a"), "同认证指纹新鲜缓存应命中");
        assert!(!fresh.valid("fp-b"), "登录态/设备 Cookie 变化后指纹不同应失效");
        // 过期：把时间戳回拨到 TTL 之前。
        let expired = CsrfCache {
            token: "tok".into(),
            at: Instant::now() - CSRF_TTL - Duration::from_secs(1),
            key: "fp-a".into(),
        };
        assert!(!expired.valid("fp-a"), "超过 TTL 应失效");
    }

    #[test]
    fn csrf_token_header_parser_handles_formats() {
        assert_eq!(parse_ware_csrf_token("0,abcdefghijklmnop1234,1700000000"), Some("abcdefghijklmnop1234".into()));
        assert_eq!(parse_ware_csrf_token("0,short7"), None, "过短的第二段不直接采纳，尝试找长 token 段");
        assert_eq!(parse_ware_csrf_token("0,,abcdefghijklmnop1234"), Some("abcdefghijklmnop1234".into()));
        assert_eq!(parse_ware_csrf_token("abcdefghijklmnop1234"), Some("abcdefghijklmnop1234".into()));
        assert_eq!(parse_ware_csrf_token("0,0"), None);
        assert_eq!(parse_ware_csrf_token(""), None);
    }

    #[test]
    #[ignore] // 需联网；显式运行: cargo test --release csrf_cache_live -- --ignored --nocapture
    fn csrf_cache_live() {
        // v1.0.69 项1 实测：首次 csrf_token 走网络 HEAD，二次命中缓存近零耗时。
        let dir = std::env::temp_dir().join(format!("rustdy_csrf_live_{}", std::process::id()));
        let mut st = FeedState::new(dir.clone(), false).expect("feed state");
        let t1 = Instant::now();
        let tok1 = st.csrf_token();
        let d1 = t1.elapsed();
        let t2 = Instant::now();
        let tok2 = st.csrf_token();
        let d2 = t2.elapsed();
        eprintln!(
            "[csrf_live] first_ms={:.1} cached_ms={:.3} tok1_some={} same={}",
            d1.as_secs_f64() * 1000.0,
            d2.as_secs_f64() * 1000.0,
            tok1.is_some(),
            tok1.is_some() && tok1 == tok2
        );
        let _ = std::fs::remove_dir_all(&dir);
        if tok1.is_some() {
            assert_eq!(tok1, tok2, "缓存应返回同一 token");
            assert!(d2.as_millis() < 5, "缓存命中应近零耗时, got {:?}", d2);
        }
    }

    #[test]
    #[ignore] // 需联网；显式运行: cargo test --release preconnect_live -- --ignored --nocapture
    fn preconnect_live() {
        // v1.0.69 项2/4 实测：同一 Agent 冷连接 HEAD（DNS+TCP+TLS+服务端）vs 暖连接复用。
        // 差值≈预连接在后台替首个 feed 请求省下的握手成本。
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(8))
            .timeout_read(Duration::from_secs(8))
            .build();
        let url = "https://www.douyin.com/service/2/abtest_config/";
        let head = || {
            let t = Instant::now();
            let _ = agent
                .request("HEAD", url)
                .set("User-Agent", UA)
                .set("Referer", "https://www.douyin.com/")
                .set("Accept", "*/*")
                .call();
            t.elapsed().as_secs_f64() * 1000.0
        };
        let cold = head();
        let warm1 = head();
        let warm2 = head();
        let warm_avg = (warm1 + warm2) / 2.0;
        eprintln!(
            "[preconnect_live] cold_ms={:.1} warm1_ms={:.1} warm2_ms={:.1} handshake_saved_ms={:.1}",
            cold, warm1, warm2, cold - warm_avg
        );
    }

    fn build_chat(id: &str, text: &str, ts_ms: u64, group: bool) -> Vec<u8> {
        let mut who = Vec::new();
        pb_str(&mut who, 5, "peer_sec");
        let mut people = Vec::new();
        pb_bytes(&mut people, 1, &who);
        let mut info = Vec::new();
        pb_str(&mut info, 1, id);
        pb_uint(&mut info, 2, 100);
        pb_uint(&mut info, 3, if group { 2 } else { 1 });
        pb_bytes(&mut info, 6, &people);
        if group {
            let mut core = Vec::new();
            pb_str(&mut core, 5, "测试群");
            pb_bytes(&mut info, 50, &core);
        }
        let content = serde_json::to_vec(&json!({ "text": text })).unwrap();
        let mut msg = Vec::new();
        pb_uint(&mut msg, 6, 1);
        pb_uint(&mut msg, 7, 7);
        pb_bytes(&mut msg, 8, &content);
        pb_uint(&mut msg, 10, ts_ms);
        let mut conv = Vec::new();
        pb_bytes(&mut conv, 1, &info);
        pb_bytes(&mut conv, 2, &msg);
        conv
    }

    #[test]
    fn im_chat_parse_roundtrip() {
        let raw = build_chat("cid-1", "你好呀", 1_700_000_000_000, false);
        let c = parse_chat_entry(&raw, 0).expect("single chat");
        assert_eq!(c.id, "cid-1");
        assert_eq!(c.short_id, 100);
        assert_eq!(c.conv_type, 1);
        assert_eq!(c.preview, "你好呀");
        assert_eq!(c.time, 1_700_000_000);
        assert_eq!(c.peer_sec, "peer_sec");
        let raw_g = build_chat("gid-2", "群消息", 1_700_000_111_000, true);
        let g = parse_chat_entry(&raw_g, 0).expect("group chat");
        assert_eq!(g.id, "gid-2");
        assert_eq!(g.conv_type, 2);
        assert_eq!(g.name, "测试群");
        assert_eq!(g.preview, "群消息");
        assert_eq!(g.time, 1_700_000_111);
        assert!(g.peer_sec.is_empty() && g.peer_uid == 0);
        // malformed bytes must not panic
        assert!(parse_chat_entry(&[0x0a, 0xff, 0xff], 0).is_none());
    }

    #[test]
    fn notice_parse_kinds() {
        let v = json!({
            "notice_list_v2": [
                {
                    "nid_str": "n1", "type": 41, "create_time": 1700000100,
                    "digg": {
                        "from_user": [{ "nickname": "小明", "avatar_thumb": { "url_list": ["http://a"] } }],
                        "digg_type": 1,
                        "aweme": { "aweme_id": "7300000000000000001", "desc": "我的视频标题" }
                    }
                },
                {
                    "nid_str": "n2", "type": 31, "create_time": 1700000200,
                    "comment": {
                        "comment_type": 2,
                        "comment": { "aweme_id": "7300000000000000002", "text": "回复内容", "user": { "nickname": "小红" } },
                        "level1_comment": { "text": "原评论" },
                        "reply_comment": {}
                    }
                },
                {
                    "nid_str": "n3", "type": 33, "create_time": 1700000300,
                    "follow": { "from_user": { "nickname": "小刚" } }
                },
                { "nid_str": "n4", "type": 99, "create_time": 1 }
            ]
        });
        let list = parse_notices(&v);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].kind, "like");
        assert_eq!(list[0].user, "小明");
        assert_eq!(list[0].text, "我的视频标题");
        assert_eq!(list[0].video_id, "7300000000000000001");
        assert_eq!(list[1].kind, "comment");
        assert_eq!(list[1].user, "小红");
        assert_eq!(list[1].text, "回复内容");
        assert_eq!(list[1].action, "回复了你的评论");
        assert_eq!(list[1].video_id, "7300000000000000002");
        assert_eq!(list[2].kind, "follow");
        assert_eq!(list[2].user, "小刚");
        assert!(parse_notices(&json!({})).is_empty());
    }

    #[test]
    fn rel_time_format() {
        let now = 1_700_000_500;
        assert_eq!(crate::ui::fmt_rel_time(now - 20, now), "刚刚");
        assert_eq!(crate::ui::fmt_rel_time(now - 180, now), "3分钟前");
        assert_eq!(crate::ui::fmt_rel_time(now - 7200, now), "2小时前");
        assert_eq!(crate::ui::fmt_rel_time(1_700_000_000_000, 1_700_000_500), "8分钟前");
    }

    #[test]
    fn unread_sum() {
        let v = json!({ "status_code": 0, "notice_count": [{ "type": 1, "count": 3 }, { "type": 2, "count": 2 }, { "count": -1 }] });
        assert_eq!(parse_unread(&v), 5);
        assert_eq!(parse_unread(&json!({})), 0);
    }

    #[test]
    fn live_room_maps_to_playable_item() {
        let v = json!({
            "data": [
                { "is_ad": true, "data": { "id_str": "ad1", "title": "ad", "stream_url": { "hls_pull_url": "http://ad/x.m3u8" } } },
                { "is_ad": false, "data": {
                    "id_str": "73001", "title": "一起看夜景", "cover": { "url_list": ["https://p3.douyinpic.com/c.webp"] },
                    "owner": { "nickname": "主播A", "id_str": "u1", "sec_uid": "sec1", "avatar_thumb": { "url_list": ["https://p3.douyinpic.com/a.webp"] } },
                    "stream_url": { "hls_pull_url": "http://pull.douyincdn.com/live/index.m3u8", "flv_pull_url": { "SD1": "http://pull.douyincdn.com/live/sd.flv" } }
                } }
            ]
        });
        let rooms = parse_live_rooms(&v);
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0]["aweme_id"], "live_73001");
        assert_eq!(rooms[0]["author"], "主播A");
        // D19：主源改为 FLV 分档（live_core_sdk_data 优先，老 flv_pull_url 兜底，支持 H.264/H.265），HLS 退为备流。
        assert_eq!(rooms[0]["play_url"], "https://pull.douyincdn.com/live/sd.flv");
        assert_eq!(rooms[0]["live_quality"], "ld");
        assert_eq!(rooms[0]["play_backup_urls"][0], "https://pull.douyincdn.com/live/index.m3u8");
        assert!(rooms[0]["desc"].as_str().unwrap_or("").contains("一起看夜景"));
    }

    #[test]
    fn live_room_follow_status_comes_from_owner_follow_info() {
        let room = json!({
            "id_str": "73003", "title": "已关注主播",
            "owner": { "nickname": "主播C", "id_str": "u3", "sec_uid": "sec3", "follow_info": { "follow_status": 1 } },
            "stream_url": { "flv_pull_url": { "SD1": "http://pull.douyincdn.com/live/followed.flv" } }
        });
        let item = live_room_to_item(&room).expect("item");
        assert_eq!(item["follow_status"], 1);
        let unfollowed = json!({
            "id_str": "73004", "title": "未关注主播",
            "owner": { "nickname": "主播D", "id_str": "u4", "sec_uid": "sec4", "follow_info": { "follow_status": 0 } },
            "stream_url": { "flv_pull_url": { "SD1": "http://pull.douyincdn.com/live/other.flv" } }
        });
        assert_eq!(live_room_to_item(&unfollowed).expect("item")["follow_status"], 0);
        let unknown = json!({
            "id_str": "73005", "title": "缺关注态主播",
            "owner": { "nickname": "主播E", "id_str": "u5", "sec_uid": "sec5" },
            "stream_url": { "flv_pull_url": { "SD1": "http://pull.douyincdn.com/live/unknown.flv" } }
        });
        assert!(live_room_to_item(&unknown).expect("item")["follow_status"].is_null());
    }

    #[test]
    fn bytevc1_room_maps_to_hevc_tiers_and_falls_back_when_gated() {
        let v = json!({
            "data": [{
                "is_ad": false,
                "data": {
                    "id_str": "73002", "title": "游戏直播",
                    "owner": { "nickname": "主播B", "id_str": "u2", "sec_uid": "sec2" },
                    "user_count": 4321,
                    "stream_url": {
                        "live_core_sdk_data": { "pull_data": {
                            "options": {"qualities": [
                                {"sdk_key": "origin", "name": "原画", "v_codec": "bytevc1", "resolution": "1080x1920", "fps": 60, "v_bit_rate": 9000000},
                                {"sdk_key": "uhd", "name": "蓝光", "v_codec": "bytevc1", "resolution": "1080x1920", "fps": 30, "v_bit_rate": 8800256},
                                {"sdk_key": "md", "name": "流畅", "v_codec": "bytevc1", "resolution": "360x640", "fps": 15, "v_bit_rate": 800000}
                            ]},
                            "stream_data": serde_json::to_string(&json!({ "data": {
                                "origin": {"main": {"flv": "https://pull-q26.douyincdn.com/third/stream-1.flv", "sdk_params": "{\"VCodec\":\"h265\",\"vbitrate\":6000000,\"resolution\":\"1080x1920\",\"fps\":59}"}},
                                "uhd": {"main": {"flv": "https://pull-q26.douyincdn.com/third/stream-1_uhd5.flv", "sdk_params": "{\"VCodec\":\"h265\",\"vbitrate\":6000000,\"resolution\":\"1080x1920\",\"fps\":30}"}},
                                "md": {"main": {"flv": "https://pull-q26-admin.douyincdn.com/third/stream-1_md.flv", "sdk_params": "{\"VCodec\":\"h265\",\"vbitrate\":800000,\"resolution\":\"360x640\",\"fps\":15}"}}
                            } })).unwrap(),
                            "Flv": [
                                {"url": "https://pull-q26.douyincdn.com/third/stream-1_uhd5.flv", "quality_name": "uhd", "params": "{\"VCodec\":\"h265\"}"}
                            ]
                        } }
                    }
                }
            }]
        });
        let room = &v["data"][0]["data"];
        let item = live_room_to_item_hw(room, true).expect("hevc item");
        assert_eq!(item["play_url"], "https://pull-q26.douyincdn.com/third/stream-1.flv");
        assert_eq!(item["live_quality"], "origin");
        assert_eq!(item["live_tiers"][0]["codec"], "h265");
        assert_eq!(item["live_tiers"][1]["id"], "uhd");
        assert_eq!(item["live_tiers"][1]["codec"], "h265");
        assert_eq!(item["live_tiers"].as_array().unwrap().len(), 3);
        assert!(item["play_backup_urls"].as_array().unwrap().iter().any(|u| u == "https://pull-q26.douyincdn.com/third/stream-1_uhd5.flv"));
        let gated = live_room_to_item_hw(room, false);
        assert!(gated.is_none());
        let rooms = parse_live_rooms_hw(&v, true);
        assert_eq!(rooms.len(), 1);
        assert!(!rooms[0]["play_url"].as_str().unwrap_or("").is_empty());
        assert!(parse_live_rooms_hw(&v, false).is_empty());
    }

    #[test]
    fn follow_live_outer_additional_stream_uses_hevc_with_h264_fallback() {
        let h264_stream = json!({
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
        });
        let h265_stream = json!({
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
        let v = json!({
            "data": {
                "data": [
                    {
                        "web_rid": "53407117422",
                        "room": {
                            "id_str": "77101", "title": "H265测试",
                            "owner": {"nickname": "主播H", "id_str": "u1", "sec_uid": "s1"},
                            "user_count": 123,
                            "stream_url": h264_stream.clone()
                        },
                        "additional_stream_url": h265_stream
                    },
                    {
                        "web_rid": "458897981613",
                        "room": {
                            "id_str": "77102", "title": "H264测试",
                            "owner": {"nickname": "主播A", "id_str": "u2", "sec_uid": "s2"},
                            "user_count": 45,
                            "stream_url": h264_stream
                        }
                    }
                ]
            }
        });
        let entries = parse_follow_live_hw(&v, true);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].web_rid, "53407117422");
        assert_eq!(entries[0].item["live_web_rid"], "53407117422");
        assert_eq!(entries[0].item["play_url"], "https://pull.example.com/uhd_h265.flv");
        assert_eq!(entries[0].item["live_quality_id"], "uhd");
        assert_eq!(entries[0].item["follow_status"], 1);
        assert_eq!(entries[1].item["follow_status"], 1);
        let tiers = entries[0].item["live_tiers"].as_array().unwrap();
        assert_eq!(tiers[0]["id"], "uhd");
        assert_eq!(tiers[0]["codec"], "h265");
        assert_eq!(tiers[0]["alt"], "https://pull.example.com/uhd_h264.flv");
        assert!(tiers.iter().any(|t| t["id"] == "hd" && t["codec"] == "h265" && t["alt"] == "https://pull.example.com/hd_h264.flv"));
        assert_eq!(entries[1].web_rid, "458897981613");
        assert_eq!(entries[1].item["play_url"], "https://pull.example.com/uhd_h264.flv");
        assert!(entries[1].item["live_tiers"].as_array().unwrap().iter().all(|t| t["codec"] == "h264" && t["alt"] == ""));
        let gated = parse_follow_live_hw(&v, false);
        assert_eq!(gated.len(), 2);
        assert_eq!(gated[0].web_rid, "53407117422");
        assert_eq!(gated[0].item["play_url"], "https://pull.example.com/uhd_h264.flv");
        assert!(gated[0].item["live_tiers"].as_array().unwrap().iter().all(|t| t["codec"] == "h264" && t["alt"] == ""));
        assert!(gated[0].item["play_backup_urls"].as_array().unwrap().iter().all(|u| !u.as_str().unwrap_or("").contains("h265")));
    }

    #[test]
    fn websign_log_three_states_are_distinguishable() {
        let signed = ws_log_signed("/aweme/v1/web/aweme/detail/", 320, "1797700001", "deadbeef");
        assert!(signed.starts_with("[websign] signed path=/aweme/v1/web/aweme/detail/"));
        assert!(signed.contains("uifid_len=320"));
        assert!(signed.contains("ts=1797700001"));
        assert!(signed.contains("sig=deadbeef"));
        let skipped = ws_log_skipped("/aweme/v1/web/aweme/detail/");
        assert!(skipped.contains("websign skipped: no uifid"));
        let raw = "Blocked by ArgusSecurityPlugin Uifid Not Found";
        let denied = ws_log_403("/aweme/v1/web/aweme/post/", raw);
        assert!(denied.contains("signed but HTTP 403"));
        assert!(denied.ends_with(raw), "403 log must carry the raw response body");
        assert_ne!(signed, skipped);
        assert_ne!(signed, denied);
    }

    #[test]
    fn parse_suggest_trims_and_dedupes() {
        let v: Value = serde_json::from_str(r#"{"status_code":0,"sug_list":[{"content":"猫咪 "},{"content":"猫咪视频"},{"content":"猫咪 "},{"sug":"猫咪日常"},{"content":""}]}"#).unwrap();
        assert_eq!(parse_suggest(&v), vec!["猫咪", "猫咪视频", "猫咪日常"]);
    }
}


#[cfg(test)]
mod search_variant_tests {
    #[test]
    fn uifid_variants_always_try_with_uifid_first_when_present() {
        assert_eq!(super::FeedState::search_uifid_variants(true), vec![true, false]);
        assert_eq!(super::FeedState::search_uifid_variants(false), vec![false]);
    }
}

#[cfg(test)]
mod search_fix_tests {
    use super::*;

    #[test]
    fn general_filter_selected_json_matches_official_shape() {
        assert_eq!(general_filter_selected_json(0, 0), "");
        let s = general_filter_selected_json(1, 7);
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["sort_type"], "1");
        assert_eq!(v["publish_time"], "7");
        let s2 = general_filter_selected_json(2, 1);
        let v2: Value = serde_json::from_str(&s2).unwrap();
        assert_eq!(v2["sort_type"], "2");
        assert_eq!(v2["publish_time"], "1");
    }

    #[test]
    fn search_has_more_accepts_bool_and_int() {
        assert!(search_has_more_field(&json!({"has_more": 1})));
        assert!(!search_has_more_field(&json!({"has_more": 0})));
        assert!(search_has_more_field(&json!({"has_more": true})));
        assert!(!search_has_more_field(&json!({"has_more": false})));
        assert!(search_has_more_field(&json!({"has_more": "1"})));
        assert!(!search_has_more_field(&json!({})));
    }

    #[test]
    fn guide_and_related_words_extract_and_dedup() {
        let v = json!({
            "guide_search_words": [
                {"word": "开荒", "type": "recom"},
                {"word": "配将"},
                {"word": "开荒"},
                {"word": "  "}
            ],
            "data": [
                {"type": 1, "aweme_info": {"aweme_id": "1"}},
                {"type": 6, "related_word_list": [
                    {"related_word": "三国志战略版官网"},
                    {"related_word": "三国志战略版兑换码"},
                    {"related_word": "三国志战略版官网"}
                ]}
            ]
        });
        assert_eq!(parse_guide_words(&v), vec!["开荒".to_string(), "配将".to_string()]);
        assert_eq!(
            parse_related_search_words(&v),
            vec!["三国志战略版官网".to_string(), "三国志战略版兑换码".to_string()]
        );
        assert_eq!(SearchQueryOpts::default().source, "normal_search");
        assert!(SearchQueryOpts::default().filter_selected.is_empty());
    }
}

#[cfg(test)]
mod live_search_parse_tests {
    use super::*;

    fn sample_room_json(room_id: &str, with_stream: bool, status: i64) -> Value {
        let mut room = json!({
            "id": 7723170356436978495u64,
            "id_str": room_id,
            "status": status,
            "title": "测试直播间标题",
            "user_count": 3361,
            "cover": { "url_list": ["https://p11-webcast-sign.douyinpic.com/webcast-cover/abc.jpg"] },
            "owner": {
                "nickname": "测试主播",
                "sec_uid": "MS4wLjABAAAAtest",
                "id": "123456789",
                "id_str": "123456789",
                "avatar_thumb": { "url_list": ["https://p3.douyinpic.com/aweme/100x100/aweme-avatar/av.jpeg"] }
            },
            "stats": { "total_user": 953 }
        });
        if with_stream {
            room["stream_url"] = json!({
                "flv_pull_url": { "FULL_HD1": "https://pull-flv.example.com/live/test.flv", "SD1": "https://pull-flv.example.com/live/test_sd.flv" },
                "live_core_sdk_data": {
                    "pull_data": { "stream_data": "{\"origin\":{\"main\":{\"flv\":\"https://pull-flv.example.com/live/origin.flv\"}}}" }
                }
            });
        }
        room
    }

    #[test]
    fn live_search_parse_flattens_room_and_keeps_cover_and_room_id() {
        let room = sample_room_json("7723170356436978495", true, 2);
        let raw = serde_json::to_string(&room).unwrap();
        let v = json!({
            "status_code": 0,
            "data": [
                { "type": 1, "lives": { "rawdata": raw } },
                { "type": 2, "lives": { "rawdata": "{}" } },
                { "type": 1, "lives": { "rawdata": serde_json::to_string(&sample_room_json("7723170356436978400", false, 4)).unwrap() } }
            ],
            "has_more": 1,
            "cursor": 15,
            "extra": { "logid": "LOG123" }
        });
        let page = parse_live_search_items(&v, 0);
        assert_eq!(page.items.len(), 1, "只保留 type=1 且未下播的房间");
        assert!(page.has_more);
        assert_eq!(page.next_offset, 15);
        assert_eq!(page.search_id, "LOG123");
        let it = &page.items[0];
        assert_eq!(it.get("live_room_id").and_then(|x| x.as_str()), Some("7723170356436978495"));
        assert_eq!(it.get("live_room").and_then(|x| x.as_bool()), Some(true));
        assert_eq!(it.get("live_online").and_then(|x| x.as_u64()), Some(3361));
        assert!(!it.get("cover").and_then(|x| x.as_str()).unwrap_or("").is_empty(), "封面必须保留");
    }

    #[test]
    fn live_search_parse_keeps_card_without_preview_stream_and_advances_cursor() {
        let r = sample_room_json("7723999999999999999", false, 2);
        let raw = serde_json::to_string(&r).unwrap();
        let v = json!({
            "data": [{ "type": 1, "lives": { "rawdata": raw } }],
            "has_more": true,
            "cursor": "16"
        });
        let page = parse_live_search_items(&v, 15);
        assert_eq!(page.items.len(), 1, "无预览流房间也要展示卡片");
        assert_eq!(page.next_offset, 16, "字符串 cursor 也要能解析");
        assert!(page.has_more);
        let rid = page.items[0].get("live_room_id").and_then(|x| x.as_str()).unwrap_or("");
        assert_eq!(rid, "7723999999999999999");
    }
}

#[cfg(test)]
mod reply_cursor_loose_parse_tests {
    use super::*;

    #[test]
    fn reply_page_cursor_and_total_accept_string_and_number() {
        let v1: Value = serde_json::from_str(r#"{"status_code":0,"cursor":"20","total":"35","has_more":1,"comments":[{"cid":"a","text":"hi","user":{"nickname":"u"},"create_time":1700000000}]}"#).unwrap();
        let (list, total, cur, has_more) = parse_comment_page(&v1, 1700000100, false);
        assert_eq!(list.len(), 1);
        assert_eq!(total, 35);
        assert_eq!(cur, 20);
        assert!(has_more);

        let v2: Value = serde_json::from_str(r#"{"status_code":0,"cursor":40,"total":35,"has_more":0,"comments":[]}"#).unwrap();
        let (_, total2, cur2, more2) = parse_comment_page(&v2, 1700000100, false);
        assert_eq!(total2, 35);
        assert_eq!(cur2, 40);
        assert!(!more2);
    }
}

#[cfg(test)]
mod im_cache_tests {
    use super::*;

    #[test]
    fn im_cache_roundtrip_and_uid_isolation() {
        let dir = std::env::temp_dir().join(format!("rustreel-imcache-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let chats = vec![ChatEntry {
            id: "0:1:1:2".into(),
            short_id: 42,
            conv_type: 1,
            name: "甲".into(),
            avatar: "a".into(),
            preview: "hi".into(),
            time: 100,
            unread: 2,
            ..Default::default()
        }];
        save_im_chats_cache(&dir, "u1", &chats);
        let back = load_im_chats_cache(&dir, "u1").expect("chats cache hit");
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].id, "0:1:1:2");
        assert_eq!(back[0].name, "甲");
        assert_eq!(back[0].short_id, 42);
        assert_eq!(back[0].unread, 2);
        assert!(load_im_chats_cache(&dir, "u2").is_none(), "不同账号不能共用缓存");

        let page = ImHistoryPage {
            msgs: vec![ImMsg {
                id: 1,
                idx: 1700,
                sender_uid: 9,
                mtype: 7,
                kind: ImMsgKind::Text,
                text: "[发呆]".into(),
                time_ms: 1000,
                is_self: true,
                ..Default::default()
            }],
            next_cursor: 123,
            has_more: true,
        };
        save_im_history_cache(&dir, "u1", "0:1:1:2", &page);
        let pb = load_im_history_cache(&dir, "u1", "0:1:1:2").expect("hist cache hit");
        assert_eq!(pb.next_cursor, 123);
        assert!(pb.has_more);
        assert_eq!(pb.msgs.len(), 1);
        assert_eq!(pb.msgs[0].text, "[发呆]");
        assert_eq!(pb.msgs[0].idx, 1700);
        assert!(pb.msgs[0].is_self);
        assert_eq!(pb.msgs[0].kind, ImMsgKind::Text);
        assert!(load_im_history_cache(&dir, "u1", "other").is_none());

        let emo = vec![ImEmoji {
            name: "[发呆]".into(),
            uri: "tos/x".into(),
            url: "https://p3-pc-sign.douyinpic.com/x".into(),
        }];
        save_im_emojis_cache(&dir, &emo);
        let (eb, _age) = load_im_emojis_cache(&dir).expect("emoji cache hit");
        assert_eq!(eb.len(), 1);
        assert_eq!(eb[0].name, "[发呆]");
        assert_eq!(eb[0].url, "https://p3-pc-sign.douyinpic.com/x");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn im_chats_legacy_unread_and_local_baseline_discarded_on_readindex_upgrade() {
        let dir = std::env::temp_dir().join(format!("rustreel-imcache-legacy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // 旧缓存（含 2971dc3 的 v3 迁移结果）：unread/local_cleared 都来自错误的字段 10，
        // 新口径升级时必须一次性丢弃，不能把 5097 这类假未读继续留在本地基线里。
        let legacy = json!({
            "uid": "u1", "ts": 100, "read_ver": 3,
            "chats": [
                {"id": "7088726074208551428", "conv_type": 2, "name": "群聊", "unread": 5097, "local_cleared": 0, "time": 100},
                {"id": "0:1:1:2", "conv_type": 1, "name": "甲", "unread": 1, "local_cleared": 859, "time": 90}
            ]
        });
        write_cache_json(&im_chats_cache_path(&dir), &legacy);
        let once = load_im_chats_cache(&dir, "u1").expect("legacy cache hit");
        assert_eq!(once[0].unread, 0);
        assert_eq!(once[0].local_cleared, 0);
        assert_eq!(once[1].unread, 0);
        assert_eq!(once[1].local_cleared, 0);

        // 新口径写回后带 read_ver=4：真实未读和之后用户点开产生的本地基线都必须保留。
        save_im_chats_cache(&dir, "u1", &once);
        let raw = read_cache_json(&im_chats_cache_path(&dir)).unwrap();
        assert_eq!(raw.get("read_ver").and_then(|v| v.as_i64()), Some(IM_CHATS_CACHE_READ_VER));
        let mut fresh = once.clone();
        fresh[0].unread = 2;
        fresh[1].local_cleared = 1;
        save_im_chats_cache(&dir, "u1", &fresh);
        let again = load_im_chats_cache(&dir, "u1").expect("v4 cache hit");
        assert_eq!(again[0].unread, 2);
        assert_eq!(again[1].local_cleared, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn picks_cache_roundtrip_filters_login_state_and_dedupes() {
        let dir = std::env::temp_dir().join(format!("rustdy_picks_cache_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let vids = vec![
            json!({"aweme_id": "a1", "desc": "first"}),
            json!({"aweme_id": "a2", "desc": "second"}),
            json!({"aweme_id": "a1", "desc": "dup"}),
            json!({"desc": "no id"}),
        ];
        save_picks_cache(&dir, 0, true, true, &vids);
        let (got, has_more, age) = load_picks_cache(&dir, 0, true, 60).expect("logged-in hit");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0]["aweme_id"], "a1");
        assert_eq!(got[1]["aweme_id"], "a2");
        assert!(has_more);
        assert!(age <= 60);
        assert!(picks_cache_age(&dir, 0, true).is_some());
        assert!(load_picks_cache(&dir, 0, false, 60).is_none(), "login state mismatch must miss");
        assert!(picks_cache_age(&dir, 0, false).is_none());
        assert!(load_picks_cache(&dir, 100000, true, 60).is_none(), "unknown tag must miss");
        save_picks_cache(&dir, 100000, true, false, &vids[..1]);
        let (got_tag, more_tag, _) = load_picks_cache(&dir, 100000, true, 60).expect("second tag hit");
        assert_eq!(got_tag.len(), 1);
        assert!(!more_tag);
        assert_eq!(load_picks_cache(&dir, 0, true, 60).expect("first tag kept").0.len(), 2);
        save_picks_cache(&dir, 200000, true, true, &[]);
        assert!(load_picks_cache(&dir, 200000, true, 60).is_none(), "empty save must not create entry");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_cache_roundtrip_filters_login_state_and_dedupes() {
        let dir = std::env::temp_dir().join(format!("rustdy_live_cache_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let vids = vec![
            json!({"aweme_id": "live_1", "desc": "first"}),
            json!({"aweme_id": "live_2", "desc": "second"}),
            json!({"aweme_id": "live_1", "desc": "dup"}),
            json!({"desc": "no id"}),
        ];
        save_live_cache(&dir, true, true, 12345, &vids);
        let (got, has_more, cursor, age) = load_live_cache(&dir, true, 60).expect("logged-in hit");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0]["aweme_id"], "live_1");
        assert_eq!(got[1]["aweme_id"], "live_2");
        assert!(has_more);
        assert_eq!(cursor, 12345);
        assert!(age <= 60);
        assert!(live_cache_age(&dir, true).is_some());
        assert!(load_live_cache(&dir, false, 60).is_none(), "login state mismatch must miss");
        assert!(live_cache_age(&dir, false).is_none());
        save_live_cache(&dir, true, false, 0, &vids[..1]);
        let (got_one, more_one, cursor_one, _) = load_live_cache(&dir, true, 60).expect("replace hit");
        assert_eq!(got_one.len(), 1);
        assert!(!more_one);
        assert_eq!(cursor_one, 0);
        save_live_cache(&dir, true, true, 999, &[]);
        let (kept, _, cursor_kept, _) = load_live_cache(&dir, true, 60).expect("empty save keeps previous");
        assert_eq!(kept.len(), 1);
        assert_eq!(cursor_kept, 0);
        assert!(load_live_cache(&dir, true, 60).is_some());
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod im_unread_tests {
    use super::*;

    #[test]
    fn field10_is_not_unread_and_read_cursor_computes_real_unread() {
        // 服务端 ConversationInfoV2.field 10 不是未读数：即使它是 5097，
        // 只要最新消息 seq 与本人已读 seq 相同，真实未读也必须是 0。
        let read_resp = {
            let mut e1 = Vec::new();
            pb_uint(&mut e1, 1, 9);
            pb_uint(&mut e1, 3, 100);
            pb_uint(&mut e1, 4, 1);
            let mut e2 = Vec::new();
            pb_uint(&mut e2, 1, 50595027786);
            pb_uint(&mut e2, 3, 1672502469810000);
            pb_uint(&mut e2, 4, 6981);
            let mut resp = Vec::new();
            pb_bytes(&mut resp, 1, &e1);
            pb_bytes(&mut resp, 1, &e2);
            resp
        };
        let cursor = parse_read_index_self_cursor(&read_resp, 50595027786).expect("self cursor");
        assert_eq!(cursor.read_seq, 6981);
        assert_eq!(cursor.read_index, 1672502469810000);
        assert_eq!(unread_from_read_cursor(6981, 1672502469810000, Some(cursor)), 0);
        assert_eq!(unread_from_read_cursor(24060, 1672502640600000, Some(SelfReadCursor { read_index: 1672502640580000, read_seq: 24058 })), 2);
        assert_eq!(unread_from_read_cursor(2, 1672502400020000, Some(SelfReadCursor { read_index: 1672502400020000, read_seq: 2 })), 0);
        assert_eq!(unread_from_read_cursor(2, 1672502400020000, None), 0, "空 read_index 响应按 0 未读处理");
        assert_eq!(unread_from_read_cursor(10, 0, Some(SelfReadCursor::default())), 10, "有本人记录但 seq=0 表示全部未读");
        assert_eq!(
            unread_from_read_cursor(0, 1672502640600000, Some(SelfReadCursor { read_index: 1672502640580000, read_seq: 0 })),
            2,
            "缺少 seq 时按索引差 / 10000 兜底"
        );

        // init 解析：field 10 不映射 unread；消息 seq(field 17) 取最大值。
        let mut info = Vec::new();
        pb_str(&mut info, 1, "7088726074208551428");
        pb_uint(&mut info, 2, 7088726074208551428);
        pb_uint(&mut info, 3, 2);
        pb_uint(&mut info, 10, 5097);
        let mut m = Vec::new();
        pb_uint(&mut m, 4, 1672502469810000);
        pb_uint(&mut m, 6, 7);
        pb_uint(&mut m, 7, 9);
        pb_str(&mut m, 8, "{\"text\":\"hi\"}");
        pb_uint(&mut m, 10, 1000);
        pb_uint(&mut m, 17, 6981);
        let mut entry = Vec::new();
        pb_bytes(&mut entry, 1, &info);
        pb_bytes(&mut entry, 2, &m);
        let mut body = Vec::new();
        pb_bytes(&mut body, 1, &entry);
        let chats = parse_chat_entries_from_init(&body, 1).unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].unread, 0, "field 10=5097 不能当未读");
        assert_eq!(chats[0].last_msg_seq, 6981);
        assert_eq!(chats[0].last_msg_index, 1672502469810000);

        // 实际未读按已读游标后的可见消息计数，系统通知/免未读消息不计入。
        let msgs = vec![
            ImMsg { seq: 11, kind: ImMsgKind::Text, ..Default::default() },
            ImMsg { seq: 12, kind: ImMsgKind::Notice, ..Default::default() },
            ImMsg { seq: 13, kind: ImMsgKind::Text, no_unread_increase: true, ..Default::default() },
            ImMsg { seq: 14, kind: ImMsgKind::Text, ..Default::default() },
        ];
        let cursor = SelfReadCursor { read_index: 1672502400110000, read_seq: 11 };
        assert_eq!(unread_count_from_messages(&msgs, cursor, 14, 1672502400140000), 1);

        let mut ext = Vec::new();
        pb_str(&mut ext, 1, "s:do_not_increase_unread");
        pb_str(&mut ext, 2, "true");
        let mut notice_msg = Vec::new();
        pb_uint(&mut notice_msg, 4, 1672502400150000);
        pb_uint(&mut notice_msg, 6, 1001);
        pb_uint(&mut notice_msg, 7, 9);
        pb_str(&mut notice_msg, 8, "{\"aweType\":100149,\"locale_resources\":[{\"text\":\"x\"}]}");
        pb_bytes(&mut notice_msg, 9, &ext);
        pb_uint(&mut notice_msg, 10, 1000);
        pb_uint(&mut notice_msg, 17, 15);
        let parsed = parse_msg_body(&notice_msg, 1).expect("msg parsed");
        assert!(parsed.no_unread_increase);
        assert_eq!(parsed.seq, 15);
    }

    #[test]
    fn unread_total_sums_all_chats_and_saturates() {
        let chats = vec![
            ChatEntry { unread: 2, ..Default::default() },
            ChatEntry { unread: 3, ..Default::default() },
        ];
        assert_eq!(display_total(&chats), 5);
        let huge = vec![ChatEntry { unread: u32::MAX, ..Default::default() }, ChatEntry { unread: 1, ..Default::default() }];
        assert_eq!(display_total(&huge), u32::MAX);
        assert_eq!(display_total(&[]), 0);
        assert_eq!(parse_chat_entries_from_init(&[], 1).unwrap().len(), 0);
    }
}

#[cfg(test)]
mod im_mark_read_tests {
    use super::*;

    #[test]
    fn mark_read_body_fields_match_official_schema() {
        let body = build_mark_read_body("0:1:1:2", 2, 42, 1_700_000_000_000, 7, 9);
        let fs = pb_fields(&body).unwrap();
        let get = |n: u64| fs.iter().find(|f| f.n == n).unwrap();
        assert_eq!(pb_text(get(1)), "0:1:1:2");
        assert_eq!(get(2).v, 42);
        assert_eq!(get(3).v, 2);
        assert_eq!(get(4).v, 1_700_000_000_000);
        assert_eq!(get(5).v, 7);
        assert_eq!(get(6).v, 9);
        assert_eq!(get(8).v, 0);
        let mute = pb_fields(&get(11).raw).unwrap();
        assert_eq!(mute.iter().find(|f| f.n == 1).unwrap().v, 50);
        assert_eq!(mute.iter().find(|f| f.n == 2).unwrap().v, 0);
    }

    #[test]
    fn mark_read_envelope_uses_cmd_2002_and_inner_body_field_604() {
        let body = build_mark_read_body("0:1:1:2", 1, 42, 12345, 2, 3);
        let req = FeedState::build_im_envelope_with_body_field(2002, 604, &body);
        let fs = pb_fields(&req).unwrap();
        assert_eq!(fs.iter().find(|f| f.n == 1).unwrap().v, 2002);
        let inner = pb_fields(&fs.iter().find(|f| f.n == 8).unwrap().raw).unwrap();
        assert_eq!(inner.len(), 1);
        assert_eq!(inner[0].n, 604, "RequestBody 内层字段必须是 604，不是命令号 2002");
        assert_eq!(inner[0].raw, body);

        // 普通命令保持原规则：内层字段号 == 命令号。
        let plain = FeedState::build_im_envelope(2043, &[1, 2, 3]);
        let pfs = pb_fields(&plain).unwrap();
        let pinner = pb_fields(&pfs.iter().find(|f| f.n == 8).unwrap().raw).unwrap();
        assert_eq!(pinner[0].n, 2043);
    }

    #[test]
    fn parse_chat_entry_keeps_latest_message_index_for_mark_read() {
        let mut info = Vec::new();
        pb_str(&mut info, 1, "0:1:1:2");
        pb_uint(&mut info, 2, 42);
        pb_uint(&mut info, 3, 1);
        pb_uint(&mut info, 10, 2);
        let mut setting = Vec::new();
        pb_uint(&mut setting, 5, 1672502400110000);
        pb_uint(&mut setting, 14, 11);
        pb_uint(&mut setting, 6, 1);
        pb_uint(&mut setting, 7, 0);
        pb_bytes(&mut info, 51, &setting);
        let mut m1 = Vec::new();
        pb_uint(&mut m1, 3, 100);
        pb_uint(&mut m1, 4, 111);
        pb_uint(&mut m1, 6, 7);
        pb_uint(&mut m1, 7, 9);
        pb_str(&mut m1, 8, "{\"text\":\"old\"}");
        pb_uint(&mut m1, 10, 1000);
        pb_uint(&mut m1, 17, 10);
        let mut m2 = Vec::new();
        pb_uint(&mut m2, 3, 101);
        pb_uint(&mut m2, 4, 222);
        pb_uint(&mut m2, 6, 7);
        pb_uint(&mut m2, 7, 9);
        pb_str(&mut m2, 8, "{\"text\":\"new\"}");
        pb_uint(&mut m2, 10, 2000);
        pb_uint(&mut m2, 17, 11);
        let mut entry = Vec::new();
        pb_bytes(&mut entry, 1, &info);
        pb_bytes(&mut entry, 2, &m1);
        pb_bytes(&mut entry, 2, &m2);
        let ch = parse_chat_entry(&entry, 1).expect("chat parsed");
        let cur = ch.self_read.expect("setting read cursor parsed");
        assert_eq!(cur.read_index, 1672502400110000);
        assert_eq!(cur.read_seq, 11);
        assert_eq!(ch.unread, 0, "field 10 不再当未读；本人已读到 seq=11");
        assert_eq!(ch.last_msg_index, 222, "应取会话消息中的最大会话内索引");
        assert_eq!(ch.last_msg_seq, 11, "应取会话消息中的最大序号 seq(field 17)");
    }
}

#[cfg(test)]
mod net_redaction_tests {
    use super::*;

    #[test]
    fn http_request_error_redacts_query_tokens_and_chat_content() {
        let mut http = Http::new_with_jar(crate::login::CookieJar::default()).expect("http init");
        let url = "http://127.0.0.1:1/aweme/v1/web/test?msToken=marker_ms_123&verifyFp=marker_fp_456&fp=marker_fp_456&a_bogus=marker_sig_789&content=secret_chat_msg";
        let err = http.get(url, &[]).expect_err("port 1 must fail connection");
        for needle in [
            "marker_ms_123",
            "marker_fp_456",
            "marker_sig_789",
            "secret_chat_msg",
            "msToken=",
            "verifyFp=",
            "a_bogus=",
            "content=",
            "?",
        ] {
            assert!(!err.contains(needle), "redacted error leaked {:?}: {}", needle, err);
        }
        assert!(err.contains("/aweme/v1/web/test"), "should keep API path: {}", err);
    }

    #[test]
    fn redact_url_query_strips_query_and_fragment() {
        assert_eq!(
            Http::redact_url_query("https://example.invalid/api/path?msToken=abc#frag"),
            "https://example.invalid/api/path"
        );
        assert_eq!(
            Http::redact_url_query("https://example.invalid/api/path#frag"),
            "https://example.invalid/api/path"
        );
    }

    fn short_test_agent() -> ureq::Agent {
        ureq::AgentBuilder::new()
            .timeout_connect(std::time::Duration::from_millis(800))
            .timeout_read(std::time::Duration::from_millis(800))
            .build()
    }

    fn serve_redirect_once(location: String) -> (u16, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind redirect server");
        let port = listener.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let _ = sock.set_read_timeout(Some(std::time::Duration::from_millis(1000)));
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    location
                );
                let _ = sock.write_all(resp.as_bytes());
            }
        });
        (port, h)
    }

    fn serve_status_once(status_line: &str) -> (u16, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind status server");
        let port = listener.local_addr().unwrap().port();
        let line = status_line.to_string();
        let h = std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let _ = sock.set_read_timeout(Some(std::time::Duration::from_millis(1000)));
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf);
                let resp = format!("{}\r\nContent-Length: 5\r\nConnection: close\r\n\r\ndenied", line);
                let _ = sock.write_all(resp.as_bytes());
            }
        });
        (port, h)
    }

    fn assert_no_sensitive_markers(label: &str, text: &str) {
        for needle in [
            "marker_ms",
            "marker_tok",
            "marker_amz",
            "marker_fp",
            "secret_chat_msg",
            "msToken=",
            "X-Amz-Signature=",
            "a_bogus=",
            "?",
            "http://",
            "https://",
        ] {
            assert!(!text.contains(needle), "{} leaked {:?} in: {}", label, needle, text);
        }
    }

    #[test]
    fn transport_err_kind_strips_loopback_transport_and_redirect_signature_query() {
        let agent = short_test_agent();
        // 1) 直连拒绝（127.0.0.1:1）的 Transport 错误：原始 Display 确实带 URL 含 marker（自证非空转），kind 脱敏后不含。
        let direct_err = agent
            .get("http://127.0.0.1:1/aweme/v1/web/test?msToken=marker_ms_direct1&verifyFp=marker_fp_direct2&a_bogus=marker_tok_direct3&content=secret_chat_msg")
            .call()
            .expect_err("port 1 must refuse TCP connection");
        let raw_direct = format!("{}", direct_err);
        eprintln!("[P1-18] direct raw Display contains marker_ms_direct1 = {}", raw_direct.contains("marker_ms_direct1"));
        assert!(raw_direct.contains("marker_ms_direct1"), "test precondition: ureq raw Display carries URL query marker");
        let kind_direct = Http::transport_err_kind(&direct_err);
        assert_no_sensitive_markers("direct transport_err_kind", &kind_direct);
        assert!(!kind_direct.contains("127.0.0.1"));
        // shell 下载处（{:?} e.kind()）与 feed 状态码辅助函数双重格式均验证：
        let shell_download_fmt = format!("下载请求失败: {:?}", direct_err.kind());
        assert_no_sensitive_markers("shell download map_err fmt", &shell_download_fmt);

        // 2) 302 跳转到带签名 query 的不可达 URL：Transport 错误内部携带重定向后的签名 URL，脱敏后不含任何签名片段。
        let (port302, h302) = serve_redirect_once(
            "http://127.0.0.1:1/cdn/play.mp4?X-Amz-Signature=marker_amz_redir9&msToken=marker_ms_redir8&fp=marker_fp_redir7".into(),
        );
        let redir_err = agent
            .get(&format!("http://127.0.0.1:{}/entry?msToken=marker_ms_entry6", port302))
            .call()
            .expect_err("redirect to refused port 1 must fail");
        h302.join().unwrap();
        let raw_redir_dbg = format!("{:?}", redir_err);
        let raw_redir_disp = format!("{}", redir_err);
        eprintln!(
            "[P1-18] redirect raw Display (fake markers only) = {}",
            raw_redir_disp
        );
        assert!(
            raw_redir_disp.contains("marker_ms_entry6") || raw_redir_dbg.contains("marker_amz_redir9") || raw_redir_dbg.contains("marker_ms_entry6"),
            "test precondition: redirect Transport error raw output carries request-chain URL query marker"
        );
        let kind_redir = Http::transport_err_kind(&redir_err);
        assert_no_sensitive_markers("redirect transport_err_kind", &kind_redir);
        assert!(!kind_redir.contains("127.0.0.1"));
        eprintln!("[P1-18] redacted transport kind outputs: direct={} redirect={}", kind_direct, kind_redir);
    }

    #[test]
    fn transport_err_kind_keeps_http_status_code_without_url_query() {
        let agent = short_test_agent();
        let (port, h) = serve_status_once("HTTP/1.1 403 Forbidden");
        let err = agent
            .get(&format!("http://127.0.0.1:{}/api/item?msToken=marker_ms_403&verifyFp=marker_fp_403", port))
            .call()
            .expect_err("403 must return ureq Status error");
        h.join().unwrap();
        let s = Http::transport_err_kind(&err);
        assert_eq!(s, "HTTP 403", "Status error must preserve HTTP status code: {}", s);
        assert_no_sensitive_markers("status kind", &s);
    }
}
