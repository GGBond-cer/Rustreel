//! Douyin `x-secsdk-web-signature` (Argus webSign / `webSignUrl`), in pure Rust.
//!
//! The per-project salt used by the signature defaults to the value embedded in
//! `build.rs`; set the `RUSTREEL_WEBSIGN_SALT` environment variable at build
//! time to override it.
//!
//! `encode_pairs` mirrors JavaScript `URLSearchParams.toString()`: only
//! `A-Za-z0-9*-._~` stay literal, space becomes `%20`, everything else is `%XX`
//! (uppercase). The same bytes are hashed and sent on the wire — the caller must
//! use the returned `query` verbatim without any second encoding.

use std::time::{SystemTime, UNIX_EPOCH};

/// Per-project salt (default embedded in `build.rs`; override at build time with `RUSTREEL_WEBSIGN_SALT`).
pub const SALT: &str = env!("RUSTREEL_WEBSIGN_SALT_EFFECTIVE");
pub const SIGNATURE_PARAM: &str = "x-secsdk-web-signature";
pub const UIFID_PARAM: &str = "uifid";
pub const TIMESTAMP_PARAM: &str = "timestamp";

/// Result of signing a query: `query` is the complete query string to send
/// (signature appended), `signature` / `timestamp` are mirrored in headers by
/// the platform's own pages and by DTK.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebSign {
    pub query: String,
    pub signature: String,
    pub timestamp: String,
}

pub fn now_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// The visitor id the signature is bound to, from the identity's jar.
/// Same order as DTK `websign.pick_uifid`: plain name wins over `_TEMP`.
#[cfg(test)] // 仅单元测试引用（no_uifid_skips_signing）；生产路径由调用方直接传入 uifid
pub fn pick_uifid<'a>(cookies: &[(&'a str, &'a str)]) -> Option<&'a str> {
    const NAMES: [&str; 6] = ["uifid", "uifid_temp", "uifidtemp", "UIFID", "UIFID_TEMP", "UIFIDTEMP"];
    for name in NAMES {
        if let Some((_, v)) = cookies.iter().find(|(k, v)| *k == name && !v.is_empty()) {
            return Some(*v);
        }
    }
    None
}

/// URLSearchParams-style percent encoding: keep `A-Za-z0-9*-._~`, else `%XX`.
/// Matches Python `urllib.parse.quote(s, safe="*-._")` used by DTK `encode_pairs`.
pub fn encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'*' | b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Form-urlencoded component decoding (`+` -> space, `%XX` -> byte).
pub fn decode_component(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push(((h << 4) | l) as u8);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Split a query string into decoded `(name, value)` pairs, keeping order and
/// blank values. Empty segments are dropped (they are not parameters).
pub fn parse_pairs(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|part| match part.split_once('=') {
            Some((k, v)) => (decode_component(k), decode_component(v)),
            None => (decode_component(part), String::new()),
        })
        .collect()
}

/// Serialize pairs like the SDK's `URLSearchParams.toString()` (see module docs).
pub fn encode_pairs(pairs: &[(String, String)]) -> String {
    let mut out = String::new();
    for (k, v) in pairs {
        if !out.is_empty() {
            out.push('&');
        }
        out.push_str(&encode_component(k));
        out.push('=');
        out.push_str(&encode_component(v));
    }
    out
}

/// Sign an already-built query string and return the final query to send.
///
/// * `query` is everything before the signature, in official order (business
///   params ... `a_bogus`, `verifyFp`/`fp`, `uifid`, `timestamp` — however much
///   the caller already appended).
/// * The whole query is re-parsed and re-serialized with [`encode_pairs`], so
///   the caller MUST send `WebSign::query` verbatim (no second encoding).
/// * If `uifid` is already present in `query` it keeps its position and is not
///   duplicated; otherwise it is appended before `timestamp`.
/// * `timestamp` is appended (any caller-provided one is left untouched; this
///   function always appends its own, matching DTK `websign.sign`).
/// * `md5(f"{uifid}_{timestamp}_{SALT}_{serialized_query}")`.
///
/// Returns `None` when `uifid` is empty: callers must keep the original query
/// unchanged and log `websign skipped: no uifid`.
pub fn sign_query(query: &str, uifid: &str, timestamp: u64) -> Option<WebSign> {
    if uifid.is_empty() {
        return None;
    }
    let mut pairs = parse_pairs(query);
    pairs.retain(|(k, _)| k != SIGNATURE_PARAM);
    if !pairs.iter().any(|(k, _)| k == UIFID_PARAM) {
        pairs.push((UIFID_PARAM.to_string(), uifid.to_string()));
    }
    let stamp = timestamp.to_string();
    pairs.push((TIMESTAMP_PARAM.to_string(), stamp.clone()));
    let serialized = encode_pairs(&pairs);
    let preimage = format!("{}_{}_{}_{}", uifid, stamp, SALT, serialized);
    let signature = md5_hex(preimage.as_bytes());
    let full = format!("{}&{}={}", serialized, SIGNATURE_PARAM, signature);
    Some(WebSign { query: full, signature, timestamp: stamp })
}

// ---------------------------------------------------------------- MD5 (RFC 1321)

const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
    5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
    4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
    6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

pub fn md5(data: &[u8]) -> [u8; 16] {
    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let x = a.wrapping_add(f).wrapping_add(MD5_K[i]).wrapping_add(m[g]);
            let tmp = d;
            d = c;
            c = b;
            b = b.wrapping_add(x.rotate_left(MD5_S[i]));
            a = tmp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

pub fn md5_hex(data: &[u8]) -> String {
    let d = md5(data);
    let mut s = String::with_capacity(32);
    for b in d {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex(b"message digest"), "f96b697d7cb7938d525a2f31aaf161d0");
        assert_eq!(md5_hex(b"abcdefghijklmnopqrstuvwxyz"), "c3fcd3d76192e4007dfb496cca67e13b");
        assert_eq!(
            md5_hex(b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"),
            "57edf4a22be3c955ac49da2e2107b67a"
        );
    }

    #[test]
    fn encoding_rules_match_dtk_quote() {
        assert_eq!(encode_component("a b"), "a%20b");
        assert_eq!(encode_component("中 文"), "%E4%B8%AD%20%E6%96%87");
        assert_eq!(encode_component("*-._~AZaz09"), "*-._~AZaz09");
        assert_eq!(encode_component("Q+x/y="), "Q%2Bx%2Fy%3D");
        assert_eq!(decode_component("%E4%B8%AD+%E6%96%87"), "中 文");
        assert_eq!(decode_component("a%20b"), "a b");
        assert_eq!(decode_component("100%"), "100%");
    }

    /// The four vectors below were produced by executing Douyin's real SDK in
    /// Node (oracle independent of this port), copied verbatim from DTK
    /// `tests/unit/test_signing.py::TestWebSignature::test_it_reproduces_the_platforms_own_signatures`
    /// and `test_a_uifid_already_in_the_query_keeps_its_place`.
    #[test]
    fn dtk_sdk_oracle_vectors() {
        if SALT.is_empty() {
            return; // 盐值为空时跳过依赖真实盐值的向量
        }
        const UIFID: &str = "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff0011";
        let ws = sign_query("device_platform=webapp&aid=6383&aweme_id=123", UIFID, 1788848841).unwrap();
        assert_eq!(ws.signature, "6090b6162b96aeb107b51ab69140c764");

        // URL query `q=%E4%B8%AD&z=a b&e=%2F`, UIFID=AAAA1111 wins over UIFID_TEMP.
        let ws = sign_query("q=%E4%B8%AD&z=a b&e=%2F", "AAAA1111", 1788848901).unwrap();
        assert_eq!(ws.signature, "a79dcd330ecba4d98016189c3ca313cd");
        assert_eq!(
            ws.query,
            "q=%E4%B8%AD&z=a%20b&e=%2F&uifid=AAAA1111&timestamp=1788848901&x-secsdk-web-signature=a79dcd330ecba4d98016189c3ca313cd"
        );

        let ws = sign_query("", "AAAA1111", 1788848901).unwrap();
        assert_eq!(ws.signature, "0479f3eb2297110d45bfbd96ccccb292");

        // An existing uifid keeps its position and is not duplicated.
        let ws = sign_query("uifid=ZZZ&t=1", "ZZZ", 1788848901).unwrap();
        assert_eq!(ws.signature, "df59a6887d4647239b9079d7d16ad784");
        assert_eq!(ws.query.matches("uifid=").count(), 1);
    }

    /// Self-constructed fixed inputs, expected signatures computed with DTK
    /// `src/dtk/signing/native/websign.py::sign` (Apache-2.0, v5.2.0).
    #[test]
    fn dtk_golden_fixed_inputs() {
        if SALT.is_empty() {
            return; // 同上
        }
        let q = "device_platform=webapp&aid=6383&channel=channel_pc_web&aweme_id=7300000000000000001&verifyFp=verify_abc_123&fp=verify_abc_123&msToken=AbCdEf0123456789&a_bogus=Q%2Bx%2Fy%3Dabc";
        let ws = sign_query(q, "uifid_test_001", 1797700001).unwrap();
        assert_eq!(ws.signature, "31cc671e7864b967695b409903c67daf");
        assert_eq!(
            ws.query,
            "device_platform=webapp&aid=6383&channel=channel_pc_web&aweme_id=7300000000000000001&verifyFp=verify_abc_123&fp=verify_abc_123&msToken=AbCdEf0123456789&a_bogus=Q%2Bx%2Fy%3Dabc&uifid=uifid_test_001&timestamp=1797700001&x-secsdk-web-signature=31cc671e7864b967695b409903c67daf"
        );

        // Re-serialization of an already-encoded query: `+`/`%20` -> space -> %20,
        // `*` and `~` stay literal, `+` literal and `%2B` -> %2B.
        let raw = "keyword=%E4%B8%AD+%E6%96%87&z=a%20b&star=%2A&tilde=%7E&plus=%2B&a_bogus=abc";
        let ws = sign_query(raw, "uifid_with_UPPER123", 1797700002).unwrap();
        assert_eq!(ws.signature, "5ff89be6cb3c2e6b0f2e0f758930f71a");
        assert_eq!(
            ws.query,
            "keyword=%E4%B8%AD%20%E6%96%87&z=a%20b&star=*&tilde=~&plus=%2B&a_bogus=abc&uifid=uifid_with_UPPER123&timestamp=1797700002&x-secsdk-web-signature=5ff89be6cb3c2e6b0f2e0f758930f71a"
        );
    }

    #[test]
    fn no_uifid_skips_signing() {
        assert_eq!(sign_query("a=1", "", 1797700001), None);
        assert_eq!(pick_uifid(&[("ttwid", "1|x")]), None);
        assert_eq!(pick_uifid(&[("UIFID_TEMP", "temp")]), Some("temp"));
        assert_eq!(pick_uifid(&[("UIFID_TEMP", "temp"), ("UIFID", "plain")]), Some("plain"));
        assert_eq!(pick_uifid(&[("uifid_temp", "t"), ("uifid", "p")]), Some("p"));
    }

    /// Body off the wire must be byte-identical to the signed preimage: ureq
    /// sends the URL query verbatim (no second encoding of `%XX` / `*` / `~`).
    #[test]
    fn ureq_sends_signed_query_verbatim() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let ws = sign_query("keyword=%E4%B8%AD+%E6%96%87&star=%2A&z=a%20b&a_bogus=Q%2Bx%2Fy%3D", "uifid_raw", 1797700003).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected_query = ws.query.clone();
        let handle = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
            let _ = sock.flush();
            req
        });
        let url = format!("http://127.0.0.1:{}/probe?{}", port, ws.query);
        let resp = ureq::get(&url).call().unwrap();
        assert_eq!(resp.status(), 200);
        let req = handle.join().unwrap();
        let first_line = req.lines().next().unwrap_or("");
        let target = first_line.split_whitespace().nth(1).unwrap_or("");
        assert_eq!(target, format!("/probe?{}", expected_query), "wire request line must equal signed query");
    }

    #[test]
    fn salt_matches_public_default() {
        assert_eq!(SALT.len(), 32);
        assert_eq!(SALT, "A96D855A08C0A9707F8BEF0D9A527E4E");
    }
}