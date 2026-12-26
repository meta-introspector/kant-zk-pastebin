//! Stegno collection plugin — surfaces a bootstrapped generation
//! (the repocache self-bootstrap stego NFT series) as a brochure
//! collection card on the paste page, and exposes the JPEG-robust
//! DCT-QIM carrier (dct_qim_encode / dct_qim_decode / dct_qim_verify /
//! dct_qim_capacity) for paste payloads.
//!
//! Detection is a paste saying so: `[[stegno-collection]]`, or a
//! kant-tile/1 mount naming this plugin. Artifacts live on data3,
//! written by /mnt/data3/repocache/stegno_bootstrap.py (3 iterations,
//! each token's seed is the previous token's image hash; payload
//! LSB-embedded in PNG pixels):
//!   /mnt/data3/repocache/stegno-nfts/manifest.json
//!   /mnt/data3/repocache/stegno-nfts/repocache-bootstrap-{n}.png
//!   /mnt/data3/repocache/stegno-nfts/repocache-bootstrap-{n}.json
//!
//! The card carries no script: token images are embedded server-side
//! as data URIs, so viewing the paste needs no further fetch.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read as _;

const NFT_DIR: &str = "/mnt/data3/repocache/stegno-nfts";
const MANIFEST_PASTE: &str = "20261210_175812_repocache_self_bootstrap_stego_nft_series_3_etwtfzuq24r7";
const SFNFT_DIR: &str = "/mnt/data3/repocache/sfnfts";

// ------------------------------------------------- DCT-QIM robust carrier
// Self-contained port of erdfa-publish::stego::DctQim (pastebin cannot depend
// on erdfa-publish; see Cargo.toml). 8x8 luma DCT + QIM, Hamming(7,4),
// CRC-16, keyed block permutation; default 512x512 RGB, 1163 payload bytes.

const DQ_W: usize = 512;
const DQ_H: usize = 512;
const DQ_QUALITY: u8 = 90;
const DQ_KEY: u64 = 0xDA51_C0DE_2026_0317;
const DQ_POS: [(usize, usize); 4] = [(1, 2), (2, 1), (2, 2), (3, 1)];
const DQ_MAGIC: [u8; 2] = *b"SG";
const DQ_VERSION: u8 = 2;
const DQ_HEADER_LEN: usize = 7;
const DQ_BITS_PER_BYTE: usize = 14;

fn dq_crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if (crc & 0x8000) != 0 { (crc << 1) ^ 0x1021 } else { crc << 1 };
        }
    }
    crc
}

fn dq_ham_enc_nibble(n: u8) -> [u8; 7] {
    let (d0, d1, d2, d3) = ((n >> 3) & 1, (n >> 2) & 1, (n >> 1) & 1, n & 1);
    [d0, d1, d2, d3, d0 ^ d1 ^ d3, d0 ^ d2 ^ d3, d1 ^ d2 ^ d3]
}

fn dq_ham_dec_codeword(mut c: [u8; 7]) -> u8 {
    let s0 = c[4] ^ c[0] ^ c[1] ^ c[3];
    let s1 = c[5] ^ c[0] ^ c[2] ^ c[3];
    let s2 = c[6] ^ c[1] ^ c[2] ^ c[3];
    let syndrome = (s0 << 2) | (s1 << 1) | s2;
    let flip = match syndrome { 6 => Some(0), 5 => Some(1), 3 => Some(2), 7 => Some(3), 4 => Some(4), 2 => Some(5), 1 => Some(6), _ => None };
    if let Some(i) = flip { c[i] ^= 1; }
    (c[0] << 3) | (c[1] << 2) | (c[2] << 1) | c[3]
}

fn dq_ham_encode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() * DQ_BITS_PER_BYTE);
    for &b in data {
        out.extend_from_slice(&dq_ham_enc_nibble((b >> 4) & 0x0F));
        out.extend_from_slice(&dq_ham_enc_nibble(b & 0x0F));
    }
    out
}

fn dq_ham_decode(bits: &[u8], num_bytes: usize) -> Option<Vec<u8>> {
    if bits.len() < num_bytes * DQ_BITS_PER_BYTE { return None; }
    let mut out = Vec::with_capacity(num_bytes);
    for i in 0..num_bytes {
        let base = i * DQ_BITS_PER_BYTE;
        let mut hi = [0u8; 7]; let mut lo = [0u8; 7];
        hi.copy_from_slice(&bits[base..base + 7]);
        lo.copy_from_slice(&bits[base + 7..base + 14]);
        out.push((dq_ham_dec_codeword(hi) << 4) | dq_ham_dec_codeword(lo));
    }
    Some(out)
}

struct DqRng { state: u64 }
impl DqRng {
    fn new(seed: u64) -> Self { Self { state: if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed } } }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13; x ^= x >> 7; x ^= x << 17;
        self.state = x; x
    }
    fn gen_range(&mut self, upper: usize) -> usize {
        if upper <= 1 { 0 } else { (self.next_u64() as usize) % upper }
    }
}

fn dq_order(num_blocks: usize, key: u64) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..num_blocks).collect();
    let mut rng = DqRng::new(key);
    for i in (1..idx.len()).rev() {
        let j = rng.gen_range(i + 1);
        idx.swap(i, j);
    }
    idx
}

fn dq_dct8(x: &[f32; 8]) -> [f32; 8] {
    let mut out = [0.0f32; 8];
    for k in 0..8 {
        let s = if k == 0 { 0.5_f32.sqrt() } else { 1.0 };
        let mut sum = 0.0f32;
        for n in 0..8 { sum += x[n] * (std::f32::consts::PI * (2 * n + 1) as f32 * k as f32 / 16.0).cos(); }
        out[k] = sum * s * 0.5;
    }
    out
}

fn dq_idct8(x: &[f32; 8]) -> [f32; 8] {
    let mut out = [0.0f32; 8];
    for n in 0..8 {
        let mut sum = 0.0f32;
        for k in 0..8 {
            let s = if k == 0 { 0.5_f32.sqrt() } else { 1.0 };
            sum += s * x[k] * (std::f32::consts::PI * (2 * n + 1) as f32 * k as f32 / 16.0).cos();
        }
        out[n] = sum * 0.5;
    }
    out
}

fn dq_dct2d(block: &[[f32; 8]; 8]) -> [[f32; 8]; 8] {
    let mut tmp = [[0.0f32; 8]; 8];
    for i in 0..8 { tmp[i] = dq_dct8(&block[i]); }
    let mut out = [[0.0f32; 8]; 8];
    for j in 0..8 {
        let col: [f32; 8] = std::array::from_fn(|i| tmp[i][j]);
        let dc = dq_dct8(&col);
        for i in 0..8 { out[i][j] = dc[i]; }
    }
    out
}

fn dq_idct2d(block: &[[f32; 8]; 8]) -> [[f32; 8]; 8] {
    let mut tmp = [[0.0f32; 8]; 8];
    for i in 0..8 { tmp[i] = dq_idct8(&block[i]); }
    let mut out = [[0.0f32; 8]; 8];
    for j in 0..8 {
        let col: [f32; 8] = std::array::from_fn(|i| tmp[i][j]);
        let dc = dq_idct8(&col);
        for i in 0..8 { out[i][j] = dc[i]; }
    }
    out
}

#[inline]
fn dq_rgb_to_luma(r: u8, g: u8, b: u8) -> f32 { 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32 }

fn dq_extract_luma(carrier: &[u8], w: usize, h: usize) -> Vec<f32> {
    let mut y = vec![0.0f32; w * h];
    for i in 0..w * h {
        let off = i * 3;
        y[i] = dq_rgb_to_luma(*carrier.get(off).unwrap_or(&255), *carrier.get(off + 1).unwrap_or(&255), *carrier.get(off + 2).unwrap_or(&255));
    }
    y
}

fn dq_apply_luma_back(carrier: &[u8], luma: &[f32], w: usize, h: usize) -> Vec<u8> {
    let mut pixels = carrier.to_vec();
    if pixels.len() < w * h * 3 { pixels.resize(w * h * 3, 255); }
    for i in 0..w * h {
        let off = i * 3;
        let old_y = dq_rgb_to_luma(pixels[off], pixels[off + 1], pixels[off + 2]);
        let delta = luma[i] - old_y;
        let g_raw = pixels[off + 1] as f32 + delta / 0.587;
        let g_new = g_raw.round().clamp(0.0, 255.0);
        let g_remainder_y = (g_raw - g_new) * 0.587;
        pixels[off + 1] = g_new as u8;
        if g_remainder_y.abs() > 0.25 {
            let denom = 0.299 + 0.114;
            let r_share_y = g_remainder_y * (0.299 / denom);
            let b_share_y = g_remainder_y * (0.114 / denom);
            pixels[off] = (pixels[off] as f32 + r_share_y / 0.299).round().clamp(0.0, 255.0) as u8;
            pixels[off + 2] = (pixels[off + 2] as f32 + b_share_y / 0.114).round().clamp(0.0, 255.0) as u8;
        }
    }
    pixels
}

fn dq_jpeg_scale(quality: u8) -> f32 {
    match quality { 0 => 5000.0, 1..=49 => 5000.0 / quality as f32, 50..=99 => (200 - 2 * quality as u16) as f32, _ => 1.0 }
}

fn dq_step(pos: (usize, usize), quality: u8) -> f32 {
    let base = match pos { (1, 2) | (2, 1) => 18.0, (2, 2) => 22.0, (3, 1) => 24.0, _ => 20.0 };
    (base * (dq_jpeg_scale(quality) / 20.0).max(1.0)).clamp(12.0, 48.0)
}

fn dq_embed(coeff: f32, bit: u8, step: f32) -> f32 {
    let q = (coeff / step).round() as i32;
    if ((q & 1) as u8) == bit { return q as f32 * step; }
    let (up, dn) = (q + 1, q - 1);
    let (up_ok, dn_ok) = (((up & 1) as u8) == bit, ((dn & 1) as u8) == bit);
    match (dn_ok, up_ok) {
        (true, true) => if (coeff - dn as f32 * step).abs() <= (coeff - up as f32 * step).abs() { dn as f32 * step } else { up as f32 * step },
        (true, false) => dn as f32 * step,
        (false, true) => up as f32 * step,
        (false, false) => q as f32 * step,
    }
}

fn dq_extract(coeff: f32, step: f32) -> u8 { ((coeff / step).round() as i32 & 1) as u8 }

pub fn dq_capacity(width: u32, height: u32) -> usize {
    let (w, h) = (width as usize, height as usize);
    if w < 8 || h < 8 || w % 8 != 0 || h % 8 != 0 { return 0; }
    (w / 8) * (h / 8) * DQ_POS.len() / DQ_BITS_PER_BYTE
}

fn dq_framed(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() > u16::MAX as usize { return None; }
    let crc = dq_crc16(data);
    let mut out = Vec::with_capacity(DQ_HEADER_LEN + data.len());
    out.extend_from_slice(&DQ_MAGIC);
    out.push(DQ_VERSION);
    out.extend_from_slice(&crc.to_be_bytes());
    out.extend_from_slice(&(data.len() as u16).to_be_bytes());
    out.extend_from_slice(data);
    Some(out)
}

fn dq_parse_framed(full: &[u8]) -> Option<Vec<u8>> {
    if full.len() < DQ_HEADER_LEN || full[0..2] != DQ_MAGIC || full[2] != DQ_VERSION { return None; }
    let crc = u16::from_be_bytes([full[3], full[4]]);
    let len = u16::from_be_bytes([full[5], full[6]]) as usize;
    if full.len() < DQ_HEADER_LEN + len { return None; }
    let payload = &full[DQ_HEADER_LEN..DQ_HEADER_LEN + len];
    if crc != dq_crc16(payload) { return None; }
    Some(payload.to_vec())
}

fn dq_dims(width: u32, height: u32, len: usize) -> Option<(usize, usize)> {
    let (w, h) = (width as usize, height as usize);
    if w < 8 || h < 8 || w % 8 != 0 || h % 8 != 0 || len < w * h * 3 { return None; }
    Some((w, h))
}

pub fn dq_encode(data: &[u8], rgb: &[u8], width: u32, height: u32, key: u64, quality: u8) -> Option<Vec<u8>> {
    let (w, h) = dq_dims(width, height, rgb.len())?;
    let ecc = dq_ham_encode(&dq_framed(data)?);
    let (bx, by) = (w / 8, h / 8);
    let num_blocks = bx * by;
    if ecc.len() > num_blocks * DQ_POS.len() { return None; }
    let order = dq_order(num_blocks, key);
    let mut luma = dq_extract_luma(rgb, w, h);
    let mut bit_idx = 0usize;
    for &block_idx in &order {
        if bit_idx >= ecc.len() { break; }
        let (by_i, bx_i) = (block_idx / bx, block_idx % bx);
        let mut block = [[0.0f32; 8]; 8];
        for r in 0..8 { for c in 0..8 { block[r][c] = luma[(by_i * 8 + r) * w + bx_i * 8 + c] - 128.0; } }
        let mut dct = dq_dct2d(&block);
        for &pos in &DQ_POS {
            if bit_idx >= ecc.len() { break; }
            dct[pos.0][pos.1] = dq_embed(dct[pos.0][pos.1], ecc[bit_idx], dq_step(pos, quality));
            bit_idx += 1;
        }
        let out = dq_idct2d(&dct);
        for r in 0..8 { for c in 0..8 { luma[(by_i * 8 + r) * w + bx_i * 8 + c] = (out[r][c] + 128.0).clamp(0.0, 255.0); } }
    }
    Some(dq_apply_luma_back(rgb, &luma, w, h))
}

pub fn dq_decode(pixels: &[u8], width: u32, height: u32, key: u64, quality: u8) -> Option<Vec<u8>> {
    let (w, h) = dq_dims(width, height, pixels.len())?;
    let (bx, by) = (w / 8, h / 8);
    let num_blocks = bx * by;
    let order = dq_order(num_blocks, key);
    let luma = dq_extract_luma(pixels, w, h);
    let mut bits = Vec::with_capacity(num_blocks * DQ_POS.len());
    for &block_idx in &order {
        let (by_i, bx_i) = (block_idx / bx, block_idx % bx);
        let mut block = [[0.0f32; 8]; 8];
        for r in 0..8 { for c in 0..8 { block[r][c] = luma[(by_i * 8 + r) * w + bx_i * 8 + c] - 128.0; } }
        let dct = dq_dct2d(&block);
        for &pos in &DQ_POS { bits.push(dq_extract(dct[pos.0][pos.1], dq_step(pos, quality))); }
    }
    let header_bits = DQ_HEADER_LEN * DQ_BITS_PER_BYTE;
    let header = dq_ham_decode(&bits[..header_bits.min(bits.len())], DQ_HEADER_LEN)?;
    if header[0..2] != DQ_MAGIC || header[2] != DQ_VERSION { return None; }
    let payload_len = u16::from_be_bytes([header[5], header[6]]) as usize;
    let full_len = DQ_HEADER_LEN + payload_len;
    let full = dq_ham_decode(&bits[..full_len * DQ_BITS_PER_BYTE], full_len)?;
    dq_parse_framed(&full)
}

fn dq_default_carrier(w: usize, h: usize, key: u64) -> Vec<u8> {
    let mut rng = DqRng::new(key ^ 0x9E37_79B9_7F4A_7C15);
    let mut rgb = vec![0u8; w * h * 3];
    for b in rgb.iter_mut() {
        let v = 128i16 + (rng.next_u64() % 49) as i16 - 24;
        *b = v.clamp(0, 255) as u8;
    }
    rgb
}

pub fn dq_encode_default(data: &[u8]) -> Option<Vec<u8>> {
    let carrier = dq_default_carrier(DQ_W, DQ_H, DQ_KEY);
    dq_encode(data, &carrier, DQ_W as u32, DQ_H as u32, DQ_KEY, DQ_QUALITY)
}

pub fn dq_decode_default(pixels: &[u8]) -> Option<Vec<u8>> {
    dq_decode(pixels, DQ_W as u32, DQ_H as u32, DQ_KEY, DQ_QUALITY)
}

fn ex_u32(extra: &HashMap<String, String>, k: &str, d: u32) -> u32 { extra.get(k).and_then(|s| s.parse().ok()).unwrap_or(d) }
fn ex_u64(extra: &HashMap<String, String>, k: &str, d: u64) -> u64 { extra.get(k).and_then(|s| s.parse().ok()).unwrap_or(d) }
fn ex_u8(extra: &HashMap<String, String>, k: &str, d: u8) -> u8 { extra.get(k).and_then(|s| s.parse().ok()).unwrap_or(d) }

pub struct StegnoPlugin;
impl StegnoPlugin { pub fn new() -> Self { Self } }

pub fn is_stegno_collection(body: &str) -> bool {
    body.contains("[[stegno-collection]]")
        || body.contains("repocache-bootstrap-stegno")
        || (body.contains("kant-tile/1") && body.contains("\"stegno\""))
}

pub fn is_sfnft_collection(body: &str) -> bool {
    body.contains("[[sfnft]]") || body.contains("solfunmeme-repos")
}

fn b64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for c in data.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if c.len() > 1 { T[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char } else { '=' });
        out.push(if c.len() > 2 { T[(b[2] & 63) as usize] as char } else { '=' });
    }
    out
}

/// Independent payload decoder (audit surface): PNG -> LSB bytes ->
/// JSON string. Spec: 64x64 RGB8, filter-0 scanlines, bits MSB-first
/// per byte over R,G,B channels in raster order, payload is UTF-8
/// JSON; bytes after the object are pixel noise. Deliberately shares no code
/// with the Python generator; their agreement is the receipt.
fn decode_payload(png: &[u8]) -> Option<String> {
    if png.len() < 8 || &png[..8] != b"\x89PNG\r\n\x1a\n" { return None; }
    let (mut pos, mut idat, mut w, mut h) = (8usize, Vec::new(), 0usize, 0usize);
    while pos + 12 <= png.len() {
        let ln = u32::from_be_bytes([png[pos], png[pos + 1], png[pos + 2], png[pos + 3]]) as usize;
        let typ = &png[pos + 4..pos + 8];
        let cd = png.get(pos + 8..pos + 8 + ln)?;
        if typ == b"IHDR" { w = u32::from_be_bytes([cd[0], cd[1], cd[2], cd[3]]) as usize; h = u32::from_be_bytes([cd[4], cd[5], cd[6], cd[7]]) as usize; }
        if typ == b"IDAT" { idat.extend_from_slice(cd); }
        if typ == b"IEND" { break; }
        pos += 12 + ln;
    }
    if w == 0 || idat.is_empty() { return None; }
    let mut raw = Vec::new();
    flate2::read::ZlibDecoder::new(&idat[..]).read_to_end(&mut raw).ok()?;
    let stride = 1 + w * 3;
    if raw.len() < stride * h { return None; }
    let mut vals: Vec<u8> = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        let row = &raw[y * stride..(y + 1) * stride];
        if row[0] != 0 { return None; }
        vals.extend_from_slice(&row[1..]);
    }
    let mut out: Vec<u8> = Vec::new();
    for c in vals.chunks(8) {
        if c.len() < 8 { break; }
        let mut b: u8 = 0;
        for &v in c { b = (b << 1) | (v & 1); }
        out.push(b);
    }
    let start = out.iter().position(|&b| b == b'{')?;
    let (mut depth, mut in_str, mut esc) = (0i32, false, false);
    for i in start..out.len() {
        let b = out[i];
        if in_str {
            if esc { esc = false; } else if b == b'\\' { esc = true; } else if b == b'"' { in_str = false; }
        } else if b == b'"' { in_str = true; }
        else if b == b'{' { depth += 1; }
        else if b == b'}' { depth -= 1; if depth == 0 { return String::from_utf8(out[start..=i].to_vec()).ok(); } }
    }
    None
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}
fn txt(v: &Value, k: &str) -> String { v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string() }
fn num(v: &Value, k: &str) -> u64 { v.get(k).and_then(|x| x.as_u64()).unwrap_or(0) }
fn short(s: &str) -> String { if s.len() > 12 { format!("{}...", &s[..12]) } else { s.to_string() } }
pub fn render_stegno_collection_html(paste_id: &str, base_path: &str) -> String {
    let _ = paste_id;
    let open = "<div style=\"font-family:monospace;background:#0b0f14;border:1px solid #a78bfa;border-radius:8px;padding:14px;color:#ddd\">";
    let mtext = match std::fs::read_to_string(format!("{NFT_DIR}/manifest.json")) {
        Ok(t) => t,
        Err(_) => return format!("{open}<h3 style=\"color:#c4b5fd;margin:0 0 6px 0\">🖼 Stegno Collection</h3><div style=\"color:#fca5a5\">no generation yet ({NFT_DIR}/manifest.json missing)</div></div>"),
    };
    let man: Value = match serde_json::from_str(&mtext) {
        Ok(v) => v,
        Err(e) => return format!("{open}<div style=\"color:#fca5a5\">manifest parse: {e}</div></div>"),
    };
    let head = txt(&man, "chain_head");
    let mut out = format!("{open}<h3 style=\"color:#c4b5fd;margin:0 0 4px 0\">🖼 Stegno Collection — Repocache Bootstrap Generation</h3><div style=\"color:#aaa;font-size:12px\">{} tokens · {} entries · {} starred · last run {} · chain head <span title=\"{}\">{}</span></div>", num(&man, "count"), num(&man, "entries"), num(&man, "starred"), esc(&txt(&man, "last_run")), esc(&head), short(&head));
    out.push_str("<div style=\"color:#8b93a5;font-size:11px;margin-top:4px\">hash-chain attestation, not re-bootstrap: each token proves it was made after the previous one. Pixels are a convenience carrier — manifest &amp; inventory hashes are the durable provenance.</div>");
    out.push_str("<div style=\"display:flex;gap:12px;flex-wrap:wrap;margin-top:12px\">");
    let toks = man.get("tokens").and_then(|t| t.as_array()).cloned().unwrap_or_default();
    let mut names: Vec<String> = Vec::new();
    for tok in &toks {
        let (name, image, sha, prev, tid) = (txt(tok, "name"), txt(tok, "image"), txt(tok, "image_sha256"), txt(tok, "prev"), num(tok, "token_id"));
        names.push(format!("#{tid}"));
        let png_bytes = std::fs::read(format!("{NFT_DIR}/{image}")).unwrap_or_default();
        let uri = if png_bytes.is_empty() { String::new() } else { format!("data:image/png;base64,{}", b64_encode(&png_bytes)) };
        let meta: Value = std::fs::read_to_string(format!("{NFT_DIR}/repocache-bootstrap-{tid}.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
        let decoded: Value = decode_payload(&png_bytes).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
        let audit_s = if num(&decoded, "n") == tid && txt(&decoded, "prev") == prev { format!("✓ decoded n={} prev={}", tid, short(&prev)) } else { "✗ decode mismatch".to_string() };
        let bsha = txt(&meta, "build_sha256");
        let build_s = if bsha.is_empty() { "—".to_string() } else { format!("<span title=\"{}\">{}</span> ({} binaries)", esc(&bsha), short(&bsha), num(&meta, "build_count")) };
        out.push_str("<div style=\"width:224px;background:#111827;border:1px solid #4c1d95;border-radius:8px;padding:10px\">");
        if !uri.is_empty() { out.push_str(&format!("<img src=\"{}\" alt=\"{}\" style=\"width:100%;image-rendering:pixelated;border-radius:6px;display:block\">", uri, esc(&name))); }
        out.push_str(&format!("<div style=\"margin-top:8px\"><b style=\"color:#e9d5ff\">{}</b></div>", esc(&name)));
        out.push_str(&format!("<div style=\"font-size:11px;color:#9ca3af\">token #{} · sha <span title=\"{}\">{}</span><br>prev <span title=\"{}\">{}</span><br>entries {} · starred {}<br>run {}<br>audit: {}<br>build: {}</div></div>", tid, esc(&sha), short(&sha), esc(&prev), short(&prev), num(&meta, "entries"), num(&meta, "starred"), esc(&txt(&meta, "last_run")), audit_s, build_s));
    }
    out.push_str("</div>");
    let inv = txt(&man, "inventory_paste");
    let inv_link = if inv.is_empty() { String::new() } else { format!(" · <a href=\"{base_path}/paste/{inv}\" style=\"color:#c4b5fd\">build inventory (all binaries)</a>") };
    out.push_str(&format!("<div style=\"margin-top:12px;font-size:12px;color:#aaa\">chain: genesis → {} · attestation of order (each seed = previous image hash), not re-bootstrap<br>durability: LSB pixels break on re-encode — manifest + build-inventory hashes are the provenance; payloads above are decoded from the PNGs by this plugin (independent Rust decoder; spec + standalone decoder in artifacts dir)<br>artifacts: {NFT_DIR} · <a href=\"{base_path}/paste/{MANIFEST_PASTE}\" style=\"color:#c4b5fd\">generation manifest paste</a>{}</div></div>", names.join(" → "), inv_link));
    out
}
pub fn render_sfnft_collection_html(paste_id: &str, base_path: &str) -> String {
    let _ = (paste_id, base_path);
    let open = "<div style=\"font-family:monospace;background:#0b0f14;border:1px solid #67e8f9;border-radius:8px;padding:14px;color:#ddd\">";
    let stext = match std::fs::read_to_string(format!("{SFNFT_DIR}/manifest.json")) {
        Ok(t) => t,
        Err(_) => return format!("{open}<h3 style=\"color:#a5f3fc;margin:0 0 6px 0\">🎨 Solfunmeme Repo NFTs</h3><div style=\"color:#fca5a5\">no generation yet ({SFNFT_DIR}/manifest.json missing)</div></div>"),
    };
    let man: Value = match serde_json::from_str(&stext) {
        Ok(v) => v,
        Err(e) => return format!("{open}<div style=\"color:#fca5a5\">manifest parse: {e}</div></div>"),
    };
    let lsha = txt(&man, "list_sha256");
    let csha = txt(&man, "collection_sha256");
    let mut out = format!("{open}<h3 style=\"color:#a5f3fc;margin:0 0 4px 0\">🎨 Solfunmeme Repo NFTs — the actual list</h3><div style=\"color:#aaa;font-size:12px\">{} tokens · {} list entries · {} starred rows · list <span title=\"{}\">{}</span> · collection <span title=\"{}\">{}</span></div>", num(&man, "count"), num(&man, "entries"), num(&man, "starred_count"), esc(&lsha), short(&lsha), esc(&csha), short(&csha));
    out.push_str("<div style=\"color:#8b93a5;font-size:11px;margin-top:4px\">artwork generated deterministically per repo (gradient + geometry + monogram, seeded by repo sha256). Pixels carry an LSB payload — fragile on re-encode; repo/image hashes here are the provenance. Featured: first 12 tokens; full set in artifacts.</div>");
    out.push_str("<div style=\"display:flex;gap:12px;flex-wrap:wrap;margin-top:12px\">");
    let jsonl = std::fs::read_to_string(format!("{SFNFT_DIR}/manifest.jsonl")).unwrap_or_default();
    for (i, line) in jsonl.lines().enumerate() {
        if i >= 12 { break; }
        let tok: Value = match serde_json::from_str(line) { Ok(v) => v, Err(_) => continue };
        let (repo, tid) = (txt(&tok, "repo"), num(&tok, "token_id"));
        let (rsha, isha) = (txt(&tok, "repo_sha256"), txt(&tok, "image_sha256"));
        let starred = tok.get("starred").and_then(|x| x.as_bool()).unwrap_or(false);
        let png_bytes = std::fs::read(format!("{SFNFT_DIR}/{tid}.png")).unwrap_or_default();
        let uri = if png_bytes.is_empty() { String::new() } else { format!("data:image/png;base64,{}", b64_encode(&png_bytes)) };
        let payload: Value = decode_payload(&png_bytes).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
        let audit_s = if num(&payload, "n") == tid && txt(&payload, "repo") == repo { format!("✓ decoded repo={}", repo) } else { "✗ decode mismatch".to_string() };
        out.push_str("<div style=\"width:224px;background:#111827;border:1px solid #155e75;border-radius:8px;padding:10px\">");
        if !uri.is_empty() { out.push_str(&format!("<img src=\"{}\" alt=\"{}\" style=\"width:100%;image-rendering:pixelated;border-radius:6px;display:block\">", uri, esc(&repo))); }
        out.push_str(&format!("<div style=\"margin-top:8px\"><b style=\"color:#cffafe\">{}</b></div><div style=\"font-size:11px;color:#9ca3af\">token #{} {} · repo <span title=\"{}\">{}</span><br>image <span title=\"{}\">{}</span><br>audit: {}</div></div>", esc(&repo), tid, if starred { "★" } else { "—" }, esc(&rsha), short(&rsha), esc(&isha), short(&isha), esc(&audit_s)));
    }
    out.push_str("</div>");
    out.push_str(&format!("<div style=\"margin-top:12px;font-size:12px;color:#aaa\">collection sha256 <span title=\"{}\">{}</span> over manifest.jsonl ({} lines) · repo_sha256 = sha256 of the repo TSV line · artwork reproducible: sfnft_gen.py @ {SFNFT_DIR} · payload spec: SPEC.md in stegno-nfts</div></div>", esc(&csha), short(&csha), num(&man, "count")));    out
}
impl Plugin for StegnoPlugin {
    fn name(&self) -> &str { "stegno" }
    fn version(&self) -> &str { "0.1.0" }
    fn description(&self) -> &str { "Stegno NFT collection brochure — bootstrapped generations as token cards" }
    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input.extra.get("action").map(|s| s.as_str()).unwrap_or("detect");
        let mut r: HashMap<String, String> = HashMap::new();
        match action {
            "dct_qim_encode" | "dct-qim-encode" => {
                let data = &input.content;
                let w = ex_u32(&input.extra, "width", DQ_W as u32);
                let h = ex_u32(&input.extra, "height", DQ_H as u32);
                let key = ex_u64(&input.extra, "key", DQ_KEY);
                let quality = ex_u8(&input.extra, "quality", DQ_QUALITY);
                let custom = input.extra.get("carrier_hex").map(|s| s.trim()).filter(|s| !s.is_empty());
                let encoded = if let Some(ch) = custom {
                    let clean: String = ch.chars().filter(|c| !c.is_whitespace()).collect();
                    hex::decode(clean).ok().and_then(|c| dq_encode(data, &c, w, h, key, quality))
                } else if w as usize == DQ_W && h as usize == DQ_H && key == DQ_KEY && quality == DQ_QUALITY {
                    dq_encode_default(data)
                } else {
                    let carrier = dq_default_carrier(w as usize, h as usize, key);
                    dq_encode(data, &carrier, w, h, key, quality)
                };
                match encoded {
                    Some(carrier) => {
                        r.insert("status".into(), "ok".into());
                        r.insert("method".into(), "dct-qim".into());
                        r.insert("width".into(), w.to_string());
                        r.insert("height".into(), h.to_string());
                        r.insert("capacity".into(), dq_capacity(w, h).to_string());
                        r.insert("payload_bytes".into(), data.len().to_string());
                        r.insert("carrier_len".into(), carrier.len().to_string());
                        r.insert("carrier_hex".into(), hex::encode(carrier));
                    }
                    None => {
                        r.insert("status".into(), "error".into());
                        r.insert("output".into(), format!("dct-qim encode failed: payload {} B, width {} height {} (capacity {} B)", data.len(), w, h, dq_capacity(w, h)));
                    }
                }
            }
            "dct_qim_decode" | "dct-qim-decode" => {
                let raw = String::from_utf8_lossy(&input.content);
                let clean: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
                let carrier = match hex::decode(&clean) { Ok(v) => v, Err(_) => input.content.clone() };
                let w = ex_u32(&input.extra, "width", DQ_W as u32);
                let h = ex_u32(&input.extra, "height", DQ_H as u32);
                let key = ex_u64(&input.extra, "key", DQ_KEY);
                let quality = ex_u8(&input.extra, "quality", DQ_QUALITY);
                match dq_decode(&carrier, w, h, key, quality) {
                    Some(data) => {
                        r.insert("status".into(), "ok".into());
                        r.insert("method".into(), "dct-qim".into());
                        r.insert("width".into(), w.to_string());
                        r.insert("height".into(), h.to_string());
                        r.insert("len".into(), data.len().to_string());
                        r.insert("data".into(), String::from_utf8_lossy(&data).into_owned());
                        r.insert("data_hex".into(), hex::encode(data));
                    }
                    None => {
                        r.insert("status".into(), "error".into());
                        r.insert("output".into(), "dct-qim decode failed: invalid carrier, dimensions, key or quality".into());
                    }
                }
            }
            "dct_qim_verify" | "dct-qim-verify" => {
                let ok = dq_encode_default(&input.content)
                    .and_then(|c| dq_decode_default(&c))
                    .map(|d| d == input.content)
                    .unwrap_or(false);
                r.insert("status".into(), "ok".into());
                r.insert("method".into(), "dct-qim".into());
                r.insert("ok".into(), ok.to_string());
                r.insert("roundtrip".into(), ok.to_string());
                r.insert("capacity".into(), dq_capacity(DQ_W as u32, DQ_H as u32).to_string());
            }
            "dct_qim_capacity" | "dct-qim-capacity" => {
                let w = ex_u32(&input.extra, "width", DQ_W as u32);
                let h = ex_u32(&input.extra, "height", DQ_H as u32);
                let cap = dq_capacity(w, h);
                r.insert("status".into(), "ok".into());
                r.insert("method".into(), "dct-qim".into());
                r.insert("width".into(), w.to_string());
                r.insert("height".into(), h.to_string());
                r.insert("capacity".into(), cap.to_string());
                r.insert("payload_capacity".into(), cap.saturating_sub(DQ_HEADER_LEN).to_string());
            }
            "detect" => {
                let on = is_stegno_collection(&content);
                let on_sf = is_sfnft_collection(&content);
                r.insert("is_stegno_collection".into(), (on || on_sf).to_string());
                let bp = input.extra.get("base_path").map(|s| s.as_str()).unwrap_or("");
                if on_sf { r.insert("tile_html".into(), render_sfnft_collection_html(&input.id, bp)); }
                else if on { r.insert("tile_html".into(), render_stegno_collection_html(&input.id, bp)); }
            }
            "status" => match std::fs::read_to_string(format!("{NFT_DIR}/manifest.json")) {
                Ok(t) => {
                    let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                    r.insert("status".into(), "ok".into());
                    r.insert("output".into(), format!("{} tokens, entries {}, starred {}, chain_head {}", num(&v, "count"), num(&v, "entries"), num(&v, "starred"), txt(&v, "chain_head")));
                }
                Err(e) => { r.insert("status".into(), "error".into()); r.insert("output".into(), e.to_string()); }
            },
            other => { r.insert("status".into(), "error".into()); r.insert("output".into(), format!("unknown action: {other}")); }
        }
        Ok(r)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn detect_markers() {
        assert!(is_stegno_collection("[[stegno-collection]]"));
        assert!(is_stegno_collection("repocache-bootstrap-stegno"));
        assert!(!is_stegno_collection("[[repocache]]"));
    }
    #[test]
    fn b64_known_vectors() {
        assert_eq!(b64_encode(b""), "");
        assert_eq!(b64_encode(b"f"), "Zg==");
        assert_eq!(b64_encode(b"fo"), "Zm8=");
        assert_eq!(b64_encode(b"foo"), "Zm9v");
        assert_eq!(b64_encode(b"Man"), "TWFu");
    }
    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 { crc = (crc >> 1) ^ (0xEDB88320u32 & (0u32.wrapping_sub(crc & 1))); }
        }
        !crc
    }
    fn chunk(t: &[u8; 4], d: &[u8]) -> Vec<u8> {
        let mut v = (d.len() as u32).to_be_bytes().to_vec();
        v.extend_from_slice(t);
        v.extend_from_slice(d);
        let mut td = t.to_vec();
        td.extend_from_slice(d);
        v.extend_from_slice(&crc32(&td).to_be_bytes());
        v
    }
    fn fixture_png(payload: &str) -> Vec<u8> {
        use std::io::Write as _;
        let (w, h) = (64usize, 64usize);
        let mut vals = vec![0xABu8; w * h * 3];
        let bits: Vec<u8> = payload.bytes().flat_map(|b| (0..8).map(move |i| (b >> (7 - i)) & 1)).collect();
        for (i, &bit) in bits.iter().enumerate() { vals[i] = (vals[i] & 0xFE) | bit; }
        let mut raw = Vec::new();
        for y in 0..h { raw.push(0u8); raw.extend_from_slice(&vals[y * w * 3..(y + 1) * w * 3]); }
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&raw).unwrap();
        let idat = enc.finish().unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(chunk(b"IHDR", &[0, 0, 0, 64, 0, 0, 0, 64, 8, 2, 0, 0, 0]));
        png.extend(chunk(b"IDAT", &idat));
        png.extend(chunk(b"IEND", &[]));
        png
    }
    #[test]
    fn decode_roundtrip_independent_fixture() {
        let p = "{\"n\":4,\"prev\":\"abc123\"}";
        assert_eq!(decode_payload(&fixture_png(p)).as_deref(), Some(p));
        assert_eq!(decode_payload(b"not a png"), None);
    }
    #[test]
    fn sfnft_detect_and_render() {
        assert!(is_sfnft_collection("[[sfnft]]"));
        assert!(is_sfnft_collection("solfunmeme-repos"));
        assert!(!is_sfnft_collection("[[stegno-collection]]"));
        let h = render_sfnft_collection_html("p1", "/pastebin");
        assert!(!h.contains("<script"));
        assert!(h.contains("Solfunmeme Repo NFTs"));
    }
    #[test]
    fn brochure_renders_without_script() {
        let h = render_stegno_collection_html("p1", "/pastebin");
        assert!(!h.contains("<script"));
        assert!(h.contains("Stegno Collection"));
    }
    #[test]
    fn dct_qim_capacity_and_roundtrip() {
        assert_eq!(dq_capacity(512, 512), 1170);
        assert_eq!(dq_capacity(32, 32) < DQ_HEADER_LEN, true);
        let (w, h) = (64u32, 64u32);
        let carrier = dq_default_carrier(w as usize, h as usize, DQ_KEY);
        let enc = dq_encode(b"hi", &carrier, w, h, DQ_KEY, DQ_QUALITY).unwrap();
        assert_eq!(enc.len(), 64 * 64 * 3);
        assert_eq!(dq_decode(&enc, w, h, DQ_KEY, DQ_QUALITY).unwrap(), b"hi");
        assert!(dq_encode(&vec![b'x'; 19], &carrier, w, h, DQ_KEY, DQ_QUALITY).is_none());
    }
    #[test]
    fn dct_qim_plugin_actions() {
        let mut enc_extra = HashMap::new();
        enc_extra.insert("action".into(), "dct_qim_encode".into());
        enc_extra.insert("width".into(), "64".into());
        enc_extra.insert("height".into(), "64".into());
        let input = PluginInput {
            id: "p".into(), content: b"hi".to_vec(), mime: "text/plain".into(), url: "/p".into(),
            extra: enc_extra,
        };
        let out = StegnoPlugin.execute(&input).unwrap();
        assert_eq!(out.get("status").map(String::as_str), Some("ok"));
        assert_eq!(out.get("method").map(String::as_str), Some("dct-qim"));
        let carrier_hex = out.get("carrier_hex").unwrap().clone();
        let mut dec_extra = HashMap::new();
        dec_extra.insert("action".into(), "dct_qim_decode".into());
        dec_extra.insert("width".into(), "64".into());
        dec_extra.insert("height".into(), "64".into());
        let dec_in = PluginInput {
            id: "p".into(), content: carrier_hex.into_bytes(), mime: "text/plain".into(), url: "/p".into(),
            extra: dec_extra,
        };
        let dec = StegnoPlugin.execute(&dec_in).unwrap();
        assert_eq!(dec.get("data").map(String::as_str), Some("hi"));
        let mut verify_extra = HashMap::new();
        verify_extra.insert("action".into(), "dct_qim_verify".into());
        let verify_in = PluginInput {
            id: "p".into(), content: b"research paste".to_vec(), mime: "text/plain".into(), url: "/p".into(),
            extra: verify_extra,
        };
        let ver = StegnoPlugin.execute(&verify_in).unwrap();
        assert_eq!(ver.get("roundtrip").map(String::as_str), Some("true"));
    }
}
