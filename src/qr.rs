//! Minimal pure-Rust QR Code encoder (byte mode, ECC level M, versions 1..=10).
//! Used by the share panel to render a scannable link QR locally without any extra dependency.
//! Tables follow ISO/IEC 18004; the construction mirrors the standard reference algorithm
//! (function patterns -> zig-zag codeword placement -> 8 masks -> penalty -> format info).

pub struct QrCode {
    pub size: usize,
    /// Row-major modules, `true` = dark.
    pub modules: Vec<bool>,
}

impl QrCode {
    #[cfg(test)]
    pub fn get(&self, row: usize, col: usize) -> bool {
        self.modules[row * self.size + col]
    }
}

const TOTAL_CW: [usize; 11] = [0, 26, 44, 70, 100, 134, 172, 196, 242, 292, 346];
const EC_PER_BLOCK: [usize; 11] = [0, 10, 16, 26, 18, 24, 16, 18, 22, 22, 26];
const G1_BLOCKS: [usize; 11] = [0, 1, 1, 1, 2, 2, 4, 4, 2, 3, 4];
const G1_DATA: [usize; 11] = [0, 16, 28, 44, 32, 43, 27, 31, 38, 36, 43];
const G2_BLOCKS: [usize; 11] = [0, 0, 0, 0, 0, 0, 0, 0, 2, 2, 1];
const G2_DATA: [usize; 11] = [0, 0, 0, 0, 0, 0, 0, 0, 39, 37, 44];
const ALIGN: [&[usize]; 11] = [
    &[],
    &[],
    &[6, 18],
    &[6, 22],
    &[6, 26],
    &[6, 30],
    &[6, 34],
    &[6, 22, 38],
    &[6, 24, 42],
    &[6, 26, 46],
    &[6, 28, 50],
];

/// ECC level M indicator bits for the format information (L=01, M=00, Q=11, H=10).
const ECC_M: u16 = 0b00;

fn push_bits(bits: &mut Vec<bool>, value: u32, n: usize) {
    for i in (0..n).rev() {
        bits.push((value >> i) & 1 == 1);
    }
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            p ^= a;
        }
        let hi = a & 0x80 != 0;
        a <<= 1;
        if hi {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    p
}

fn rs_generator(degree: usize) -> Vec<u8> {
    // prod_{i=0}^{degree-1} (x - alpha^i), coefficients highest-degree first (leading 1 omitted).
    let mut poly = vec![1u8];
    let mut root = 1u8;
    for _ in 0..degree {
        let mut next = vec![0u8; poly.len() + 1];
        for (i, &c) in poly.iter().enumerate() {
            next[i] ^= c;
            next[i + 1] ^= gf_mul(c, root);
        }
        poly = next;
        root = gf_mul(root, 2);
    }
    poly[1..].to_vec()
}

fn rs_encode(data: &[u8], ec_len: usize) -> Vec<u8> {
    let gen = rs_generator(ec_len);
    let mut rem = vec![0u8; ec_len];
    for &b in data {
        let factor = b ^ rem[0];
        rem.remove(0);
        rem.push(0);
        for i in 0..ec_len {
            rem[i] ^= gf_mul(gen[i], factor);
        }
    }
    rem
}

fn mask_fn(mask: u8, x: usize, y: usize) -> bool {
    match mask {
        0 => (x + y) % 2 == 0,
        1 => y % 2 == 0,
        2 => x % 3 == 0,
        3 => (x + y) % 3 == 0,
        4 => (y / 2 + x / 3) % 2 == 0,
        5 => (x * y) % 2 + (x * y) % 3 == 0,
        6 => ((x * y) % 2 + (x * y) % 3) % 2 == 0,
        _ => ((x + y) % 2 + (x * y) % 3) % 2 == 0,
    }
}

fn format_bits(mask: u8) -> u16 {
    let data: u16 = (ECC_M << 3) | (mask as u16 & 7);
    let mut rem: u16 = data << 10;
    for i in (10..15).rev() {
        if rem & (1 << i) != 0 {
            rem ^= 0x537 << (i - 10);
        }
    }
    ((data << 10) | rem) ^ 0x5412
}

fn version_bits(version: usize) -> u32 {
    let data = version as u32;
    let mut rem = data << 12;
    for i in (12..18).rev() {
        if rem & (1 << i) != 0 {
            rem ^= 0x1F25 << (i - 12);
        }
    }
    (data << 12) | rem
}

struct Canvas {
    size: usize,
    m: Vec<bool>,
    fixed: Vec<bool>,
}

impl Canvas {
    fn new(version: usize) -> Canvas {
        let size = 17 + 4 * version;
        Canvas { size, m: vec![false; size * size], fixed: vec![false; size * size] }
    }
    fn set_fixed(&mut self, row: usize, col: usize, dark: bool) {
        self.m[row * self.size + col] = dark;
        self.fixed[row * self.size + col] = true;
    }
    fn is_fixed(&self, row: usize, col: usize) -> bool {
        self.fixed[row * self.size + col]
    }
    fn finder(&mut self, r0: isize, c0: isize) {
        for dr in -1isize..=7 {
            for dc in -1isize..=7 {
                let r = r0 + dr;
                let c = c0 + dc;
                if r < 0 || c < 0 || r >= self.size as isize || c >= self.size as isize {
                    continue;
                }
                let inside = (0..=6).contains(&dr) && (0..=6).contains(&dc);
                let dark = inside
                    && (dr == 0 || dr == 6 || dc == 0 || dc == 6 || ((2..=4).contains(&dr) && (2..=4).contains(&dc)));
                self.set_fixed(r as usize, c as usize, dark);
            }
        }
    }
}

fn build_matrix(version: usize, codewords: &[u8]) -> Vec<bool> {
    let size = 17 + 4 * version;
    let mut cv = Canvas::new(version);
    // Finder patterns + separators.
    cv.finder(0, 0);
    cv.finder(0, size as isize - 7);
    cv.finder(size as isize - 7, 0);
    // Timing patterns.
    for i in 8..size - 8 {
        let dark = i % 2 == 0;
        cv.set_fixed(6, i, dark);
        cv.set_fixed(i, 6, dark);
    }
    // Alignment patterns.
    let pos = ALIGN[version];
    for &r in pos {
        for &c in pos {
            let corner = (r == 6 && c == 6) || (r == 6 && c == pos[pos.len() - 1]) || (r == pos[pos.len() - 1] && c == 6);
            if corner {
                continue;
            }
            for dr in -2isize..=2 {
                for dc in -2isize..=2 {
                    let dark = dr.abs() == 2 || dc.abs() == 2 || (dr == 0 && dc == 0);
                    cv.set_fixed((r as isize + dr) as usize, (c as isize + dc) as usize, dark);
                }
            }
        }
    }
    // Reserve format info areas (values filled after mask selection).
    for i in 0..9 {
        if i != 6 {
            cv.set_fixed(8, i, false);
            cv.set_fixed(i, 8, false);
        }
    }
    for i in 0..8 {
        cv.set_fixed(8, size - 1 - i, false);
        cv.set_fixed(size - 1 - i, 8, false);
    }
    // Dark module.
    cv.set_fixed(4 * version + 9, 8, true);
    // Version info areas.
    if version >= 7 {
        let vb = version_bits(version);
        for i in 0..18 {
            let bit = (vb >> i) & 1 == 1;
            let a = size - 11 + i % 3;
            let b = i / 3;
            cv.set_fixed(b, a, bit);
            cv.set_fixed(a, b, bit);
        }
    }

    // Place data bits in zig-zag order.
    let mut bits: Vec<bool> = Vec::with_capacity(codewords.len() * 8);
    for &b in codewords {
        for i in (0..8).rev() {
            bits.push((b >> i) & 1 == 1);
        }
    }
    let mut bi = 0usize;
    let mut right = size as isize - 1;
    while right >= 1 {
        if right == 6 {
            right = 5;
        }
        for vert in 0..size {
            for j in 0..2 {
                let x = (right - j) as usize;
                let upward = ((right + 1) & 2) == 0;
                let y = if upward { size - 1 - vert } else { vert };
                if !cv.is_fixed(y, x) {
                    let dark = if bi < bits.len() { bits[bi] } else { false };
                    cv.m[y * size + x] = dark;
                    bi += 1;
                }
            }
        }
        right -= 2;
    }

    // Try each mask, keep the lowest penalty.
    let mut best_mask = 0u8;
    let mut best_penalty = u32::MAX;
    let mut best_modules: Vec<bool> = Vec::new();
    for mask in 0..8u8 {
        let mut m = cv.m.clone();
        for y in 0..size {
            for x in 0..size {
                if !cv.is_fixed(y, x) && mask_fn(mask, x, y) {
                    m[y * size + x] = !m[y * size + x];
                }
            }
        }
        draw_format(&mut m, size, mask);
        let p = penalty(&m, size);
        if p < best_penalty {
            best_penalty = p;
            best_mask = mask;
            best_modules = m;
        }
    }
    let _ = best_mask;
    best_modules
}

fn draw_format(m: &mut [bool], size: usize, mask: u8) {
    let bits = format_bits(mask);
    let bit = |i: usize| -> bool { (bits >> i) & 1 == 1 };
    // Copy A (around the top-left finder): bits 0..5 in column 8, bits 6..8 around (8,8),
    // bits 9..14 along row 8 (columns 5..0).
    for i in 0..6 {
        m[i * size + 8] = bit(i);
    }
    m[7 * size + 8] = bit(6);
    m[8 * size + 8] = bit(7);
    m[8 * size + 7] = bit(8);
    for i in 0..6 {
        m[8 * size + (5 - i)] = bit(9 + i);
    }
    // Copy B: bits 0..7 along row 8 (columns size-1..size-8), bits 8..14 down column 8
    // (rows size-7..size-1); the cell at (size-8, 8) is the always-dark module.
    for i in 0..8 {
        m[8 * size + (size - 1 - i)] = bit(i);
    }
    for i in 0..7 {
        m[(size - 7 + i) * size + 8] = bit(8 + i);
    }
    m[(size - 8) * size + 8] = true;
}

fn penalty(m: &[bool], size: usize) -> u32 {
    let mut p = 0u32;
    let at = |r: usize, c: usize| m[r * size + c];
    // Rule 1: runs of 5+ same-colour modules in rows and columns.
    for r in 0..size {
        let mut run = 1usize;
        for c in 1..size {
            if at(r, c) == at(r, c - 1) {
                run += 1;
            } else {
                if run >= 5 {
                    p += (run - 2) as u32;
                }
                run = 1;
            }
        }
        if run >= 5 {
            p += (run - 2) as u32;
        }
    }
    for c in 0..size {
        let mut run = 1usize;
        for r in 1..size {
            if at(r, c) == at(r - 1, c) {
                run += 1;
            } else {
                if run >= 5 {
                    p += (run - 2) as u32;
                }
                run = 1;
            }
        }
        if run >= 5 {
            p += (run - 2) as u32;
        }
    }
    // Rule 2: 2x2 blocks of the same colour.
    for r in 0..size - 1 {
        for c in 0..size - 1 {
            let v = at(r, c);
            if v == at(r, c + 1) && v == at(r + 1, c) && v == at(r + 1, c + 1) {
                p += 3;
            }
        }
    }
    // Rule 3: finder-like 1:1:3:1:1 patterns with 4 light modules on either side.
    let pat1 = [true, false, true, true, true, false, true, false, false, false, false];
    let pat2 = [false, false, false, false, true, false, true, true, true, false, true];
    let check = |seq: &[bool]| -> u32 {
        let mut n = 0u32;
        for i in 0..seq.len().saturating_sub(10) {
            let w = &seq[i..i + 11];
            if w == pat1 || w == pat2 {
                n += 40;
            }
        }
        n
    };
    for r in 0..size {
        let row: Vec<bool> = (0..size).map(|c| at(r, c)).collect();
        p += check(&row);
    }
    for c in 0..size {
        let col: Vec<bool> = (0..size).map(|r| at(r, c)).collect();
        p += check(&col);
    }
    // Rule 4: balance of dark modules.
    let dark = m.iter().filter(|&&b| b).count() as i32;
    let total = (size * size) as i32;
    let pct = dark * 100 / total;
    let k = (pct - 50).abs() / 5;
    p += (k * 10) as u32;
    p
}

/// Encode `text` (UTF-8 bytes) as a QR Code with ECC level M. Returns `None` if it does not fit
/// in versions 1..=10 (up to 216 data codewords ~ 210 bytes).
pub fn encode(text: &str) -> Option<QrCode> {
    let data = text.as_bytes();
    let mut chosen: Option<(usize, usize)> = None; // (version, count_bits)
    for v in 1..=10usize {
        let count_bits = if v <= 9 { 8 } else { 16 };
        let total_data = G1_BLOCKS[v] * G1_DATA[v] + G2_BLOCKS[v] * G2_DATA[v];
        let need_bits = 4 + count_bits + data.len() * 8;
        if need_bits <= total_data * 8 {
            chosen = Some((v, count_bits));
            break;
        }
    }
    let (version, count_bits) = chosen?;
    let total_data = G1_BLOCKS[version] * G1_DATA[version] + G2_BLOCKS[version] * G2_DATA[version];
    let mut bits: Vec<bool> = Vec::new();
    push_bits(&mut bits, 0b0100, 4); // byte mode
    push_bits(&mut bits, data.len() as u32, count_bits);
    for &b in data {
        push_bits(&mut bits, b as u32, 8);
    }
    let cap_bits = total_data * 8;
    let term = (cap_bits - bits.len()).min(4);
    for _ in 0..term {
        bits.push(false);
    }
    while bits.len() % 8 != 0 {
        bits.push(false);
    }
    let mut cw: Vec<u8> = bits.chunks(8).map(|c| c.iter().fold(0u8, |a, &b| (a << 1) | b as u8)).collect();
    let mut pad = true;
    while cw.len() < total_data {
        cw.push(if pad { 0xEC } else { 0x11 });
        pad = !pad;
    }
    // Split into blocks and compute ECC.
    let ec_len = EC_PER_BLOCK[version];
    let mut blocks: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut pos = 0usize;
    for _ in 0..G1_BLOCKS[version] {
        let d = cw[pos..pos + G1_DATA[version]].to_vec();
        pos += G1_DATA[version];
        let e = rs_encode(&d, ec_len);
        blocks.push((d, e));
    }
    for _ in 0..G2_BLOCKS[version] {
        let d = cw[pos..pos + G2_DATA[version]].to_vec();
        pos += G2_DATA[version];
        let e = rs_encode(&d, ec_len);
        blocks.push((d, e));
    }
    let max_d = G1_DATA[version].max(G2_DATA[version]);
    let mut inter: Vec<u8> = Vec::with_capacity(TOTAL_CW[version]);
    for i in 0..max_d {
        for (d, _) in &blocks {
            if i < d.len() {
                inter.push(d[i]);
            }
        }
    }
    for i in 0..ec_len {
        for (_, e) in &blocks {
            inter.push(e[i]);
        }
    }
    let modules = build_matrix(version, &inter);
    Some(QrCode { size: 17 + 4 * version, modules })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_size_and_format() {
        let q = encode("https://www.douyin.com/video/7714174115573288192").expect("qr");
        assert!(q.size == 29 || q.size == 33 || q.size == 37 || q.size == 41);
        assert_eq!(q.modules.len(), q.size * q.size);
        // Finder pattern corner modules must be dark.
        assert!(q.get(0, 0));
        assert!(q.get(0, 6));
        assert!(!q.get(0, 7));
        // Timing pattern alternates.
        assert!(q.get(6, 8));
        assert!(!q.get(6, 9));
    }

    #[test]
    fn qr_too_long_is_none() {
        let long = "a".repeat(400);
        assert!(encode(&long).is_none());
    }

    /// Writes a PPM for external decoder verification when QR_TEST_OUT is set.
    #[test]
    fn qr_dump_ppm() {
        let Ok(out) = std::env::var("QR_TEST_OUT") else { return };
        let text = std::env::var("QR_TEST_TEXT").unwrap_or_else(|_| "https://www.douyin.com/video/7714174115573288192".into());
        let q = encode(&text).expect("qr");
        let scale = 6usize;
        let quiet = 4usize;
        let n = (q.size + quiet * 2) * scale;
        let mut buf: Vec<u8> = vec![255u8; n * n * 3];
        for y in 0..n {
            for x in 0..n {
                let mr = y / scale;
                let mc = x / scale;
                if mr >= quiet && mc >= quiet && mr < quiet + q.size && mc < quiet + q.size {
                    if q.get(mr - quiet, mc - quiet) {
                        let i = (y * n + x) * 3;
                        buf[i] = 0;
                        buf[i + 1] = 0;
                        buf[i + 2] = 0;
                    }
                }
            }
        }
        let mut file = Vec::new();
        file.extend_from_slice(format!("P6\n{} {}\n255\n", n, n).as_bytes());
        file.extend_from_slice(&buf);
        std::fs::write(out, file).expect("write ppm");
    }
}
