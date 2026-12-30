//! Ticket-guard（抖音安全 SDK 的请求签名素材）存储与 P-256 签名。
//!
//! 素材来自官方登录页 localStorage 的三个 `security-sdk/*` key：
//! - `s_sdk_crypt_sdk` -> `ec_privateKey`（PEM PKCS#8）
//! - `s_sdk_sign_data_key/web_protect` -> `ticket`, `ts_sign`
//! - `s_sdk_server_cert_key` -> `cert`（PEM 证书，公钥为 P-256）
//!
//! 签名算法与页面一致（参考同类开源实现 `internal/dy/guard.go`）：
//! key = HKDF-SHA256(no salt, no info, 32B) over ECDH-P256(客户端私钥, 服务器证书公钥) 的 X 坐标；
//! 每次请求 HMAC-SHA256(key, "ticket=…&path=…&timestamp=…")，连同 ts_sign/timestamp 做 base64 JSON。
//! ECDH 派生只在加载时做一次并缓存，单次请求只有一次 HMAC + JSON。

use base64::Engine as _;
use num_bigint::BigUint;
use ring::hmac;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const ERR_REPLY_GUARD_MISSING: &str = "reply_guard_missing";
pub const ERR_REPLY_VERIFY: &str = "reply_verify_required";

const GUARD_DPAPI_MAGIC: &[u8] = b"RUSTDY-GUARD-DPAPI-1\n";
const P256_P_HEX: &str = "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff";
const P256_N_HEX: &str = "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551";
const P256_GX_HEX: &str = "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296";
const P256_GY_HEX: &str = "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GuardMaterial {
    pub ticket: String,
    pub ts_sign: String,
    pub private_key: String,
    pub server_cert: String,
}

pub fn guard_path(state_dir: &Path) -> PathBuf {
    state_dir.join("guard.json")
}

/// DPAPI 加密保存 guard 素材；文件内不出现明文 ticket/私钥。
pub fn save_guard(state_dir: &Path, m: &GuardMaterial) -> Result<(), String> {
    if m.ticket.is_empty() || m.ts_sign.is_empty() || m.private_key.is_empty() || m.server_cert.is_empty() {
        return Err("guard material incomplete".into());
    }
    let dir = state_dir;
    fs::create_dir_all(dir).map_err(|e| format!("create state dir: {}", e))?;
    let plain = serde_json::to_vec(m).map_err(|e| format!("encode guard: {}", e))?;
    let cipher = crate::login::dpapi_protect(&plain)?;
    let mut out = Vec::with_capacity(GUARD_DPAPI_MAGIC.len() + cipher.len());
    out.extend_from_slice(GUARD_DPAPI_MAGIC);
    out.extend_from_slice(&cipher);
    let path = guard_path(dir);
    let tmp = dir.join("guard.json.tmp");
    fs::write(&tmp, &out).map_err(|e| format!("write guard tmp: {}", e))?;
    if fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
        fs::write(&path, &out).map_err(|e| format!("write guard: {}", e))?;
    }
    Ok(())
}

pub fn load_guard(state_dir: &Path) -> Option<GuardMaterial> {
    let path = guard_path(state_dir);
    let raw = fs::read(&path).ok()?;
    if !raw.starts_with(GUARD_DPAPI_MAGIC) {
        let _ = fs::remove_file(&path);
        crate::logln!("[guard] removed legacy/plaintext guard.json");
        return None;
    }
    let plain = crate::login::dpapi_unprotect(&raw[GUARD_DPAPI_MAGIC.len()..]).ok()?;
    let m: GuardMaterial = serde_json::from_slice(&plain).ok()?;
    if m.ticket.is_empty() || m.ts_sign.is_empty() || m.private_key.is_empty() || m.server_cert.is_empty() {
        return None;
    }
    Some(m)
}

pub fn clear_guard(state_dir: &Path) {
    let _ = fs::remove_file(guard_path(state_dir));
}

/// 一次性从 PEM 派生 ECDH 密钥；加载后每次请求只做 HMAC + JSON。
pub struct GuardSigner {
    ticket: String,
    ts_sign: String,
    public_key_b64: String,
    key: [u8; 32],
}

pub struct GuardHeaders {
    pub client_data: String,
    pub public_key: String,
}

impl GuardSigner {
    pub fn from_material(m: &GuardMaterial) -> Result<Self, String> {
        if m.ticket.is_empty() || m.ts_sign.is_empty() {
            return Err("missing ticket/ts_sign".into());
        }
        let d = parse_private_scalar(&m.private_key)?;
        let p = p256();
        if is_zero(&d) || d >= p.n {
            return Err("private scalar out of range".into());
        }
        let (pub_x, pub_y) = scalar_mul(&p.gx, &p.gy, &d).ok_or_else(|| "derive public key failed".to_string())?;
        let mut pub_bytes = Vec::with_capacity(65);
        pub_bytes.push(0x04);
        pub_bytes.extend_from_slice(&to_be32(&pub_x));
        pub_bytes.extend_from_slice(&to_be32(&pub_y));
        let public_key_b64 = b64(&pub_bytes);

        let (srv_x, srv_y) = parse_server_cert_point(&m.server_cert)?;
        if !on_curve(&p, &srv_x, &srv_y) {
            return Err("server certificate public key not on P-256".into());
        }
        let (shared_x, _) = scalar_mul(&srv_x, &srv_y, &d).ok_or_else(|| "ECDH failed".to_string())?;
        let secret = to_be32(&shared_x);
        // HKDF-SHA256（无 salt、无 info，输出 32 字节）：
        // PRK = HMAC(zero32, secret); OKM = HMAC(PRK, 0x01)。
        let zero = [0u8; 32];
        let prk = hmac_sign(&zero, &secret);
        let okm = hmac_sign(&prk, &[0x01]);
        let mut key = [0u8; 32];
        key.copy_from_slice(&okm);

        Ok(GuardSigner {
            ticket: m.ticket.clone(),
            ts_sign: m.ts_sign.clone(),
            public_key_b64,
            key,
        })
    }

    pub fn headers(&self, path: &str, timestamp: u64) -> GuardHeaders {
        let content = format!("ticket={}&path={}&timestamp={}", self.ticket, path, timestamp);
        let sig = hmac_sign(&self.key, content.as_bytes());
        let data = serde_json::json!({
            "ts_sign": self.ts_sign,
            "req_content": "ticket,path,timestamp",
            "req_sign": b64(&sig),
            "timestamp": timestamp,
        });
        let client_data = b64(data.to_string().as_bytes());
        GuardHeaders {
            client_data,
            public_key: self.public_key_b64.clone(),
        }
    }
}

fn is_zero(v: &BigUint) -> bool {
    v.bits() == 0
}
fn zero() -> BigUint {
    BigUint::from(0u32)
}
fn one() -> BigUint {
    BigUint::from(1u32)
}
fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn hmac_sign(key: &[u8], data: &[u8]) -> Vec<u8> {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&k, data).as_ref().to_vec()
}

// ---------------------------------------------------------------- DER / PEM

fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(clean.as_bytes())
        .map_err(|e| format!("base64 decode failed: {}", e))
}

fn pem_block(pem: &str) -> Result<(String, Vec<u8>), String> {
    let start = pem.find("-----BEGIN ").ok_or_else(|| "PEM missing BEGIN".to_string())?;
    let rest = &pem[start + 11..];
    let label_end = rest.find("-----").ok_or_else(|| "PEM malformed BEGIN".to_string())?;
    let label = rest[..label_end].trim().to_string();
    let body = &rest[label_end + 5..];
    let end = body.find("-----END ").ok_or_else(|| "PEM missing END".to_string())?;
    let der = b64_decode(&body[..end])?;
    Ok((label, der))
}

struct Der<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Der<'a> {
    fn new(b: &'a [u8]) -> Self {
        Der { b, p: 0 }
    }
    fn tlv(&mut self) -> Result<(u8, &'a [u8]), String> {
        if self.p + 2 > self.b.len() {
            return Err("DER truncated".into());
        }
        let tag = self.b[self.p];
        let l0 = self.b[self.p + 1] as usize;
        self.p += 2;
        let len = if l0 < 0x80 {
            l0
        } else {
            let n = l0 & 0x7f;
            if n == 0 || n > 4 || self.p + n > self.b.len() {
                return Err("DER bad length".into());
            }
            let mut v = 0usize;
            for i in 0..n {
                v = (v << 8) | self.b[self.p + i] as usize;
            }
            self.p += n;
            v
        };
        if self.p + len > self.b.len() {
            return Err("DER value out of bounds".into());
        }
        let v = &self.b[self.p..self.p + len];
        self.p += len;
        Ok((tag, v))
    }
}

fn parse_private_scalar(pem: &str) -> Result<BigUint, String> {
    let (label, der) = pem_block(pem)?;
    let ec_der = if label.contains("EC PRIVATE KEY") {
        der
    } else {
        let mut outer = Der::new(&der);
        let (t, seq) = outer.tlv()?;
        if t != 0x30 {
            return Err("PKCS#8 is not a sequence".into());
        }
        let mut p = Der::new(seq);
        let (t_ver, _) = p.tlv()?;
        if t_ver != 0x02 {
            return Err("PKCS#8 missing version".into());
        }
        let (t_alg, _) = p.tlv()?;
        if t_alg != 0x30 {
            return Err("PKCS#8 missing algorithm".into());
        }
        let (t_oct, inner) = p.tlv()?;
        if t_oct != 0x04 {
            return Err("PKCS#8 missing privateKey OCTET STRING".into());
        }
        inner.to_vec()
    };
    let mut p = Der::new(&ec_der);
    let (t, seq) = p.tlv()?;
    if t != 0x30 {
        return Err("ECPrivateKey is not a sequence".into());
    }
    let mut q = Der::new(seq);
    let (t_ver, _) = q.tlv()?;
    if t_ver != 0x02 {
        return Err("ECPrivateKey missing version".into());
    }
    let (t_key, key) = q.tlv()?;
    if t_key != 0x04 || key.is_empty() || key.len() > 33 {
        return Err("ECPrivateKey missing private OCTET STRING".into());
    }
    let slice = if key.len() == 33 && key[0] == 0 { &key[1..] } else { key };
    if slice.len() > 32 {
        return Err("EC private key too long".into());
    }
    Ok(BigUint::from_bytes_be(slice))
}

fn parse_server_cert_point(pem: &str) -> Result<(BigUint, BigUint), String> {
    let (_label, der) = pem_block(pem)?;
    let mut outer = Der::new(&der);
    let (t, cert_seq) = outer.tlv()?;
    if t != 0x30 {
        return Err("certificate is not a sequence".into());
    }
    let mut c = Der::new(cert_seq);
    let (t, tbs) = c.tlv()?;
    if t != 0x30 {
        return Err("certificate tbsCertificate missing".into());
    }
    let mut p = Der::new(tbs);
    let (t1, first) = p.tlv()?;
    if t1 == 0xA0 {
        let (ts, _) = p.tlv()?;
        if ts != 0x02 {
            return Err("certificate serial missing".into());
        }
    } else if t1 != 0x02 {
        return Err("certificate starts with unexpected field".into());
    }
    let _ = first;
    // signature, issuer, validity, subject
    for _ in 0..4 {
        p.tlv()?;
    }
    let (t_spki, spki) = p.tlv()?;
    if t_spki != 0x30 {
        return Err("certificate SPKI missing".into());
    }
    let mut s = Der::new(spki);
    let (t_alg, _) = s.tlv()?;
    if t_alg != 0x30 {
        return Err("SPKI algorithm missing".into());
    }
    let (t_bit, bits) = s.tlv()?;
    if t_bit != 0x03 || bits.len() != 66 || bits[0] != 0 {
        return Err("certificate public key is not an uncompressed P-256 point".into());
    }
    let key = &bits[1..];
    if key[0] != 0x04 {
        return Err("certificate public key not uncompressed".into());
    }
    let x = BigUint::from_bytes_be(&key[1..33]);
    let y = BigUint::from_bytes_be(&key[33..65]);
    Ok((x, y))
}

// ---------------------------------------------------------------- P-256 arithmetic

struct P256 {
    p: BigUint,
    n: BigUint,
    gx: BigUint,
    gy: BigUint,
}

fn p256() -> P256 {
    let h = |s: &str| BigUint::parse_bytes(s.as_bytes(), 16).unwrap();
    P256 {
        p: h(P256_P_HEX),
        n: h(P256_N_HEX),
        gx: h(P256_GX_HEX),
        gy: h(P256_GY_HEX),
    }
}

#[derive(Clone)]
struct Jac {
    x: BigUint,
    y: BigUint,
    z: BigUint,
}

impl Jac {
    fn inf() -> Self {
        Jac { x: zero(), y: one(), z: zero() }
    }
    fn is_inf(&self) -> bool {
        is_zero(&self.z)
    }
}

fn addm(p: &BigUint, a: &BigUint, b: &BigUint) -> BigUint {
    (a + b) % p
}
fn subm(p: &BigUint, a: &BigUint, b: &BigUint) -> BigUint {
    let bm = b % p;
    if a >= &bm {
        a - &bm
    } else {
        p - (&bm - a)
    }
}
fn mulm(p: &BigUint, a: &BigUint, b: &BigUint) -> BigUint {
    (a * b) % p
}
fn sqm(p: &BigUint, a: &BigUint) -> BigUint {
    (a * a) % p
}
fn invm(p: &BigUint, a: &BigUint) -> BigUint {
    // p is prime; a^(p-2) mod p
    let exp = p - 2u32;
    a.modpow(&exp, p)
}

fn point_double(p: &BigUint, pt: &Jac) -> Jac {
    if pt.is_inf() || is_zero(&pt.y) {
        return Jac::inf();
    }
    // a = -3 for P-256: M = 3X² - 3Z⁴, S = 4X·Y²
    let xx = sqm(p, &pt.x);
    let yy = sqm(p, &pt.y);
    let zz = sqm(p, &pt.z);
    let zzzz = sqm(p, &zz);
    let three = BigUint::from(3u32);
    let m = subm(p, &mulm(p, &three, &xx), &mulm(p, &three, &zzzz));
    let s = mulm(p, &BigUint::from(4u32), &mulm(p, &pt.x, &yy));
    let x3 = subm(p, &sqm(p, &m), &addm(p, &s, &s));
    let eight = BigUint::from(8u32);
    let y3 = subm(
        p,
        &mulm(p, &m, &subm(p, &s, &x3)),
        &mulm(p, &eight, &sqm(p, &yy)),
    );
    let z3 = mulm(p, &BigUint::from(2u32), &mulm(p, &pt.y, &pt.z));
    Jac { x: x3, y: y3, z: z3 }
}

fn point_add_mixed(p: &BigUint, pt: &Jac, x2: &BigUint, y2: &BigUint) -> Jac {
    if pt.is_inf() {
        return Jac { x: x2.clone(), y: y2.clone(), z: one() };
    }
    let z1z1 = sqm(p, &pt.z);
    let u2 = mulm(p, x2, &z1z1);
    let s2 = mulm(p, y2, &mulm(p, &pt.z, &z1z1));
    let h = subm(p, &u2, &pt.x);
    let r = subm(p, &s2, &pt.y);
    if is_zero(&h) {
        if is_zero(&r) {
            return point_double(p, pt);
        }
        return Jac::inf();
    }
    let hh = sqm(p, &h);
    let hhh = mulm(p, &h, &hh);
    let v = mulm(p, &pt.x, &hh);
    let two_v = addm(p, &v, &v);
    let x3 = subm(p, &subm(p, &sqm(p, &r), &hhh), &two_v);
    let y3 = subm(
        p,
        &mulm(p, &r, &subm(p, &v, &x3)),
        &mulm(p, &pt.y, &hhh),
    );
    let z3 = mulm(p, &pt.z, &h);
    Jac { x: x3, y: y3, z: z3 }
}

fn scalar_mul(base_x: &BigUint, base_y: &BigUint, k: &BigUint) -> Option<(BigUint, BigUint)> {
    let p = p256();
    if is_zero(k) {
        return None;
    }
    let mut r = Jac::inf();
    let bits = k.bits();
    for i in (0..bits).rev() {
        r = point_double(&p.p, &r);
        if k.bit(i) {
            r = point_add_mixed(&p.p, &r, base_x, base_y);
        }
    }
    if r.is_inf() {
        return None;
    }
    let zi = invm(&p.p, &r.z);
    let zi2 = sqm(&p.p, &zi);
    let zi3 = mulm(&p.p, &zi2, &zi);
    let x = mulm(&p.p, &r.x, &zi2);
    let y = mulm(&p.p, &r.y, &zi3);
    Some((x, y))
}

fn on_curve(p: &P256, x: &BigUint, y: &BigUint) -> bool {
    if x >= &p.p || y >= &p.p {
        return false;
    }
    let lhs = sqm(&p.p, y);
    let x2 = sqm(&p.p, x);
    let x3 = mulm(&p.p, &x2, x);
    // y² = x³ - 3x + b
    let b = BigUint::parse_bytes(b"5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b", 16).unwrap();
    let three_x = mulm(&p.p, &BigUint::from(3u32), x);
    let rhs = addm(&p.p, &subm(&p.p, &x3, &three_x), &b);
    lhs == rhs
}

fn to_be32(v: &BigUint) -> [u8; 32] {
    let b = v.to_bytes_be();
    let mut out = [0u8; 32];
    if b.len() >= 32 {
        out.copy_from_slice(&b[b.len() - 32..]);
    } else {
        out[32 - b.len()..].copy_from_slice(&b);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p256_scalar_mul_known_points() {
        let p = p256();
        let one = one();
        let (x1, y1) = scalar_mul(&p.gx, &p.gy, &one).unwrap();
        assert_eq!(x1, p.gx);
        assert_eq!(y1, p.gy);

        let two = BigUint::from(2u32);
        let (x2, y2) = scalar_mul(&p.gx, &p.gy, &two).unwrap();
        assert_eq!(
            format!("{:064x}", x2),
            "7cf27b188d034f7e8a52380304b51ac3c08969e277f21b35a60b48fc47669978"
        );
        assert_eq!(
            format!("{:064x}", y2),
            "07775510db8ed040293d9ac69f7430dbba7dade63ce982299e04b79d227873d1"
        );
        assert!(on_curve(&p, &x2, &y2));
        assert!(!on_curve(&p, &x2, &(y2 + BigUint::from(1u32))));
    }

    #[test]
    fn p256_ecdh_commutes() {
        let p = p256();
        let d2 = BigUint::from(2u32);
        let d3 = BigUint::from(3u32);
        let (x2, y2) = scalar_mul(&p.gx, &p.gy, &d2).unwrap();
        let (x3, y3) = scalar_mul(&p.gx, &p.gy, &d3).unwrap();
        let (sx_a, _) = scalar_mul(&x2, &y2, &d3).unwrap();
        let (sx_b, _) = scalar_mul(&x3, &y3, &d2).unwrap();
        let d6 = BigUint::from(6u32);
        let (sx_ref, _) = scalar_mul(&p.gx, &p.gy, &d6).unwrap();
        assert_eq!(sx_a, sx_b);
        assert_eq!(sx_a, sx_ref);
    }

    #[test]
    fn der_private_key_pkcs8_and_cert_shape() {
        // Minimal DER builders for a PKCS#8-wrapped EC private key d=1.
        fn tlv(tag: u8, v: &[u8]) -> Vec<u8> {
            let mut out = vec![tag];
            if v.len() < 128 {
                out.push(v.len() as u8);
            } else {
                out.push(0x81);
                out.push(v.len() as u8);
            }
            out.extend_from_slice(v);
            out
        }
        let mut scalar = vec![0u8; 32];
        scalar[31] = 1;
        let mut ec = Vec::new();
        ec.extend(tlv(0x02, &[1]));
        ec.extend(tlv(0x04, &scalar));
        let ec = tlv(0x30, &ec);
        let mut pk = Vec::new();
        pk.extend(tlv(0x02, &[0]));
        pk.extend(tlv(0x30, &[0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01])); // placeholder alg
        pk.extend(tlv(0x04, &ec));
        let pkcs8 = tlv(0x30, &pk);
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----",
            base64::engine::general_purpose::STANDARD.encode(&pkcs8)
        );
        let d = parse_private_scalar(&pem).unwrap();
        assert_eq!(d, one());
    }

    #[test]
    fn full_p256_material_matches_python_reference_vector() {
        // 由独立 Python 实现（纯大整数 P-256 + hashlib hmac/sha256 + 手工 DER/PEM）生成，
        // 校验 PEM 解析、公钥推导、ECDH、HKDF 与 HMAC+JSON 的整条链路。
        fn tlv(tag: u8, v: &[u8]) -> Vec<u8> {
            let mut out = vec![tag];
            if v.len() < 128 {
                out.push(v.len() as u8);
            } else {
                out.push(0x81);
                out.push(v.len() as u8);
            }
            out.extend_from_slice(v);
            out
        }
        let scalar: [u8; 32] = [
            0x1a, 0x2b, 0x3c, 0x4d, 0x5e, 0x6f, 0x70, 0x81,
            0x92, 0xa3, 0xb4, 0xc5, 0xd6, 0xe7, 0xf8, 0x09,
            0x1a, 0x2b, 0x3c, 0x4d, 0x5e, 0x6f, 0x70, 0x81,
            0x92, 0xa3, 0xb4, 0xc5, 0xd6, 0xe7, 0xf8, 0x09,
        ];
        let mut ec = Vec::new();
        ec.extend(tlv(0x02, &[1]));
        ec.extend(tlv(0x04, &scalar));
        ec.extend(tlv(0xa0, &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]));
        let ec = tlv(0x30, &ec);
        let mut pk = Vec::new();
        pk.extend(tlv(0x02, &[0]));
        pk.extend(tlv(0x30, &[0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]));
        pk.extend(tlv(0x04, &ec));
        let private_key = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----",
            base64::engine::general_purpose::STANDARD.encode(tlv(0x30, &pk))
        );
        let m = GuardMaterial {
            ticket: "demo-ticket".into(),
            ts_sign: "demo-ts-sign".into(),
            private_key,
            server_cert: "-----BEGIN CERTIFICATE-----\nMHIwa6ADAgECAgEBMAAwADAAMAAwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAAS9Ypg13v1csPVHC3yONBR7K6pvL9thzlePJxySG59I94phHMxKdi6Mtb9Aud6KjXb4DUWmubcbdX5gNMKr5ZsjMAADAQA=\n-----END CERTIFICATE-----".into(),
        };
        let signer = GuardSigner::from_material(&m).unwrap();
        assert_eq!(signer.public_key_b64, "BLWhBLbKrfoVpvues5OSNyhNQE6dlIa3BkEUV6FvEuhKGLvr2X5SWGcHVEK9Uw6k0p7nrYc6gqYugEvjwI40ydY=");
        let h = signer.headers("/aweme/v1/web/comment/list/reply/", 1700000000);
        assert_eq!(
            h.client_data,
            "eyJyZXFfY29udGVudCI6InRpY2tldCxwYXRoLHRpbWVzdGFtcCIsInJlcV9zaWduIjoidm1FZENRcXpkOGlkenFxVGthbkk2RWUwcmFhb2RjcXJPaHpWMlQ0alVTOD0iLCJ0aW1lc3RhbXAiOjE3MDAwMDAwMDAsInRzX3NpZ24iOiJkZW1vLXRzLXNpZ24ifQ=="
        );
        assert_eq!(h.public_key, signer.public_key_b64);
    }

    #[test]
    fn dpapi_guard_file_has_no_plaintext_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!("rustdy-guard-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let m = GuardMaterial {
            ticket: "ticket-secret-123".into(),
            ts_sign: "ts-sign-secret-456".into(),
            private_key: "BEGIN-PRIVATE-KEY-SECRET".into(),
            server_cert: "BEGIN-CERT-SECRET".into(),
        };
        save_guard(&dir, &m).unwrap();
        let raw = fs::read(guard_path(&dir)).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("ticket-secret-123"));
        assert!(!text.contains("BEGIN-PRIVATE-KEY-SECRET"));
        let loaded = load_guard(&dir).unwrap();
        assert_eq!(loaded.ticket, m.ticket);
        assert_eq!(loaded.ts_sign, m.ts_sign);
        assert_eq!(loaded.private_key, m.private_key);
        assert_eq!(loaded.server_cert, m.server_cert);
        clear_guard(&dir);
        assert!(load_guard(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn headers_shape_matches_guard_protocol() {
        let signer = GuardSigner {
            ticket: "tkt".into(),
            ts_sign: "ts".into(),
            public_key_b64: b64(&[4u8; 65]),
            key: [7u8; 32],
        };
        let h = signer.headers("/aweme/v1/web/comment/list/reply/", 1700000000);
        let raw = b64_decode(&h.client_data).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(v["req_content"], "ticket,path,timestamp");
        assert_eq!(v["timestamp"], 1700000000u64);
        assert_eq!(v["ts_sign"], "ts");
        let expect = hmac_sign(&[7u8; 32], b"ticket=tkt&path=/aweme/v1/web/comment/list/reply/&timestamp=1700000000");
        assert_eq!(v["req_sign"], b64(&expect));
        assert_eq!(h.public_key, b64(&[4u8; 65]));
    }
}