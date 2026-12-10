//! kuake-studio 的 KCS1 加密容器内核，编成 wasm32-unknown-unknown 供浏览器 / 边缘后端调用。
//!
//! 与 `src/crypt.rs` 的容器格式逐字节一致（同一 magic、同一 PBKDF2 参数、同一
//! 分块 nonce / AAD 构造），因此：
//!   * 浏览器里加密的文件，桌面 kuake-studio 能直接解密；
//!   * 桌面加密的文件，wasm 也能解。
//!
//! 唯一的差异是**随机数来源**：这里不做 CSPRNG，salt 与 nonce 前缀由调用方传入。
//! 好处是不用拖 getrandom/js-sys，同输入同输出，测试可复现。
//!
//! ABI 约定（不依赖 wasm-bindgen，纯 `extern "C"`）：
//!   * 所有函数返回 i64：高 32 位 = 指针，低 32 位 = 长度；返回 0 表示失败，
//!     失败原因用 `kc_error()` 取。
//!   * 返回的缓冲区由本模块分配，调用方读完用 `kc_free(ptr, len)` 释放。
//!   * `kc_last_name()` 返回上一次解密容器里记录的原文件名（UTF-8）。

use std::cell::RefCell;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use pbkdf2::pbkdf2_hmac;
use sha2::Sha256;

pub const MAGIC: &[u8; 4] = b"KCS1";
pub const CHUNK: usize = 1 << 20;
pub const KDF_ITERS: u32 = 200_000;
pub const TAG: usize = 16;
pub const MAX_NAME: usize = 512;

thread_local! {
    static LAST_ERROR: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static LAST_NAME: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn set_error(msg: &str) -> i64 {
    LAST_ERROR.with(|e| *e.borrow_mut() = msg.as_bytes().to_vec());
    0
}

// 注意：packed 指针 ABI 只在 wasm32（指针 32 位）成立。
// 原生 64 位下指针左移 32 位会丢高位，所以原生单测一律走纯函数，不碰 pack。
fn pack(buf: Vec<u8>) -> i64 {
    // 空结果也要返回非 0 指针：0 专用于「失败」，空明文/空错误信息是合法成功。
    let len = buf.len() as u32;
    let mut boxed = buf.into_boxed_slice();
    let ptr = boxed.as_mut_ptr();
    std::mem::forget(boxed);
    ((ptr as i64) << 32) | (len as i64)
}

unsafe fn slice<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if ptr.is_null() || len == 0 {
        &[]
    } else {
        std::slice::from_raw_parts(ptr, len)
    }
}

fn nonce_bytes(prefix: &[u8], counter: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[..4].copy_from_slice(&prefix[..4]);
    n[4..].copy_from_slice(&counter.to_be_bytes());
    n
}

fn aad_bytes(counter: u64, is_last: bool) -> [u8; 9] {
    let mut a = [0u8; 9];
    a[..8].copy_from_slice(&counter.to_be_bytes());
    a[8] = u8::from(is_last);
    a
}

fn derive_key(passphrase: &str, salt: &[u8], iters: u32) -> [u8; 32] {
    let mut key = [0u8; 32];
    pbkdf2_hmac::<Sha256>(passphrase.as_bytes(), salt, iters, &mut key);
    key
}

fn sanitize_name(name: &str) -> Option<String> {
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if base.is_empty() || base == "." || base == ".." {
        return None;
    }
    Some(base)
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// 分配 n 字节给调用方写入（JS 侧据此往线性内存里拷数据）。
#[no_mangle]
pub extern "C" fn kc_alloc(n: usize) -> *mut u8 {
    let mut v = vec![0u8; n];
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}

/// 释放 kc_alloc / 本模块返回的缓冲区。
#[no_mangle]
pub extern "C" fn kc_free(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    unsafe {
        drop(Vec::from_raw_parts(ptr, len, len));
    }
}

/// 上次失败的说明（UTF-8）。
#[no_mangle]
pub extern "C" fn kc_error() -> i64 {
    LAST_ERROR.with(|e| pack(e.borrow().clone()))
}

/// 上次解密容器里记录的原文件名。
#[no_mangle]
pub extern "C" fn kc_last_name() -> i64 {
    LAST_NAME.with(|n| pack(n.borrow().clone()))
}

/// 纯函数版加密：不碰指针，任何架构都能单测。
pub fn encrypt_bytes(
    pass: &[u8],
    name_raw: &[u8],
    pt: &[u8],
    salt: &[u8],
    npfx: &[u8],
    iters: u32,
    chunk_arg: u32,
) -> Result<Vec<u8>, String> {
    if salt.len() != 16 {
        return Err("salt 必须是 16 字节".into());
    }
    if npfx.len() != 4 {
        return Err("nonce 前缀必须是 4 字节".into());
    }
    if iters == 0 {
        return Err("KDF 迭代数必须大于 0".into());
    }
    let chunk = if chunk_arg == 0 { CHUNK } else { chunk_arg as usize };
    if chunk > (64 << 20) {
        return Err("块大小超过 64 MiB".into());
    }
    let passphrase = std::str::from_utf8(pass).map_err(|_| "口令不是合法 UTF-8")?;
    let inner_name = match String::from_utf8_lossy(name_raw).trim() {
        "" => "unnamed".to_string(),
        s => s.to_string(),
    };
    let mut nb = inner_name.as_bytes().to_vec();
    if nb.len() > MAX_NAME {
        nb.truncate(MAX_NAME);
    }

    let key = derive_key(passphrase, salt, iters);
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| "初始化加密器失败")?;

    let pt_len_u64 = pt.len() as u64;
    let mut out = Vec::with_capacity(pt.len() + 128);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&iters.to_le_bytes());
    out.extend_from_slice(&(chunk as u32).to_le_bytes());
    out.extend_from_slice(&pt_len_u64.to_le_bytes());
    out.extend_from_slice(salt);
    out.extend_from_slice(npfx);
    out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
    out.extend_from_slice(&nb);

    let mut offset = 0usize;
    let mut counter: u64 = 0;
    loop {
        let end = (offset + chunk).min(pt.len());
        let is_last = end >= pt.len();
        let nonce = nonce_bytes(npfx, counter);
        let aad = aad_bytes(counter, is_last);
        let ct = match cipher.encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &pt[offset..end],
                aad: &aad,
            },
        ) {
            Ok(c) => c,
            Err(_) => return Err("加密失败（AES-GCM）".into()),
        };
        out.extend_from_slice(&(ct.len() as u32).to_le_bytes());
        out.extend_from_slice(&ct);
        offset = end;
        counter += 1;
        if is_last {
            break;
        }
    }
    Ok(out)
}

/// 加密：明文 -> KCS1 容器（wasm ABI）。
///
/// salt 必须 16 字节，nonce 前缀必须 4 字节（浏览器传 crypto.getRandomValues(16) 的前 4 字节）。
#[no_mangle]
pub extern "C" fn kc_encrypt(
    pass_ptr: *const u8,
    pass_len: usize,
    name_ptr: *const u8,
    name_len: usize,
    pt_ptr: *const u8,
    pt_len: usize,
    salt_ptr: *const u8,
    salt_len: usize,
    npfx_ptr: *const u8,
    npfx_len: usize,
    iters: u32,
    chunk: u32,
) -> i64 {
    let pass = unsafe { slice(pass_ptr, pass_len) };
    let name_raw = unsafe { slice(name_ptr, name_len) };
    let pt = unsafe { slice(pt_ptr, pt_len) };
    let salt = unsafe { slice(salt_ptr, salt_len) };
    let npfx = unsafe { slice(npfx_ptr, npfx_len) };
    match encrypt_bytes(pass, name_raw, pt, salt, npfx, iters, chunk) {
        Ok(v) => pack(v),
        Err(e) => set_error(&e),
    }
}

/// 只读容器头（不解密），返回 JSON：
/// {"iters":…,"chunk":…,"ptLen":…,"name":"…","chunks":…,"size":…}
pub fn header_json(buf: &[u8]) -> Result<(String, u64), String> {
    let h = parse_header(buf)?;
    let chunks = if h.pt_len == 0 {
        1u64
    } else {
        (h.pt_len + h.chunk as u64 - 1) / h.chunk as u64
    };
    let json = format!(
        "{{\"iters\":{},\"chunk\":{},\"ptLen\":{},\"name\":\"{}\",\"chunks\":{},\"size\":{}}}",
        h.iters,
        h.chunk,
        h.pt_len,
        json_escape(&h.name),
        chunks,
        buf.len()
    );
    Ok((json, chunks))
}

#[no_mangle]
pub extern "C" fn kc_header(ct_ptr: *const u8, ct_len: usize) -> i64 {
    let buf = unsafe { slice(ct_ptr, ct_len) };
    match header_json(buf) {
        Ok((json, _)) => pack(json.into_bytes()),
        Err(e) => set_error(&e),
    }
}

/// 纯函数版解密：返回 (明文, 容器内记录的原文件名)。
pub fn decrypt_bytes(pass: &[u8], buf: &[u8]) -> Result<(Vec<u8>, String), String> {
    let passphrase = std::str::from_utf8(pass).map_err(|_| "口令不是合法 UTF-8")?;
    let h = parse_header(buf)?;
    let name = sanitize_name(&h.name).ok_or("容器里的文件名不可用")?;

    let key = derive_key(passphrase, &h.salt, h.iters);
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| "初始化解密器失败")?;

    let mut out = Vec::with_capacity(h.pt_len as usize);
    let mut pos = h.body_off;
    let mut written: u64 = 0;
    let mut counter: u64 = 0;
    loop {
        if pos + 4 > buf.len() {
            return Err("文件不完整（数据块缺失）".into());
        }
        let ct_len = u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        pos += 4;
        if ct_len < TAG || ct_len > h.chunk as usize + TAG {
            return Err("文件损坏（块长度异常）".into());
        }
        if pos + ct_len > buf.len() {
            return Err("文件不完整（数据块缺失）".into());
        }
        let ct = &buf[pos..pos + ct_len];
        pos += ct_len;
        let is_last = written + (ct_len - TAG) as u64 >= h.pt_len;
        let nonce = nonce_bytes(&h.npfx, counter);
        let aad = aad_bytes(counter, is_last);
        let pt = match cipher.decrypt(
            Nonce::from_slice(&nonce),
            Payload { msg: ct, aad: &aad },
        ) {
            Ok(p) => p,
            Err(_) => return Err("解密失败：口令不对，或文件被改动 / 截断（分块校验没过）".into()),
        };
        out.extend_from_slice(&pt);
        written += pt.len() as u64;
        counter += 1;
        if is_last {
            break;
        }
    }
    if written != h.pt_len {
        return Err("解密结果长度与头部不符（文件被截断）".into());
    }
    Ok((out, name))
}

/// 解密：KCS1 容器 -> 明文（wasm ABI）。原文件名用 `kc_last_name()` 取。
#[no_mangle]
pub extern "C" fn kc_decrypt(pass_ptr: *const u8, pass_len: usize, ct_ptr: *const u8, ct_len: usize) -> i64 {
    let pass = unsafe { slice(pass_ptr, pass_len) };
    let buf = unsafe { slice(ct_ptr, ct_len) };
    match decrypt_bytes(pass, buf) {
        Ok((pt, name)) => {
            LAST_NAME.with(|n| *n.borrow_mut() = name.into_bytes());
            pack(pt)
        }
        Err(e) => set_error(&e),
    }
}

struct HeaderParsed {
    iters: u32,
    chunk: u32,
    pt_len: u64,
    salt: [u8; 16],
    npfx: [u8; 4],
    name: String,
    body_off: usize,
}

fn parse_header(buf: &[u8]) -> Result<HeaderParsed, String> {
    if buf.len() < 4 + 4 + 4 + 8 + 16 + 4 + 2 {
        return Err("不是 kuake-studio 加密文件（太短）".into());
    }
    if &buf[..4] != MAGIC {
        return Err("不是 kuake-studio 加密文件（magic 不匹配）".into());
    }
    let mut p = 4usize;
    let iters = u32::from_le_bytes([buf[p], buf[p + 1], buf[p + 2], buf[p + 3]]);
    p += 4;
    let chunk = u32::from_le_bytes([buf[p], buf[p + 1], buf[p + 2], buf[p + 3]]);
    p += 4;
    if chunk == 0 || chunk > (64 << 20) {
        return Err("头部损坏（块大小异常）".into());
    }
    let mut b8 = [0u8; 8];
    b8.copy_from_slice(&buf[p..p + 8]);
    let pt_len = u64::from_le_bytes(b8);
    p += 8;
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&buf[p..p + 16]);
    p += 16;
    let mut npfx = [0u8; 4];
    npfx.copy_from_slice(&buf[p..p + 4]);
    p += 4;
    let nlen = u16::from_le_bytes([buf[p], buf[p + 1]]) as usize;
    p += 2;
    if nlen > MAX_NAME {
        return Err("头部损坏（文件名过长）".into());
    }
    if p + nlen > buf.len() {
        return Err("头部损坏（文件名被截断）".into());
    }
    let name = String::from_utf8_lossy(&buf[p..p + nlen]).to_string();
    p += nlen;
    Ok(HeaderParsed {
        iters,
        chunk,
        pt_len,
        salt,
        npfx,
        name,
        body_off: p,
    })
}

/// 容器里的总块数（纯函数）。
pub fn chunk_count(buf: &[u8]) -> u32 {
    match parse_header(buf) {
        Ok(h) => {
            if h.pt_len == 0 {
                1
            } else {
                ((h.pt_len + h.chunk as u64 - 1) / h.chunk as u64) as u32
            }
        }
        Err(_) => 0,
    }
}

/// 容器里的总块数（wasm ABI，用于进度条），0 表示头部非法。
#[no_mangle]
pub extern "C" fn kc_chunk_count(ct_ptr: *const u8, ct_len: usize) -> u32 {
    chunk_count(unsafe { slice(ct_ptr, ct_len) })
}

/// 常量：默认块大小 / 默认迭代数，方便调用方对齐。
#[no_mangle]
pub extern "C" fn kc_default_chunk() -> u32 {
    CHUNK as u32
}

#[no_mangle]
pub extern "C" fn kc_default_iters() -> u32 {
    KDF_ITERS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(pt: &[u8], pass: &str, name: &str) -> Vec<u8> {
        encrypt_bytes(pass.as_bytes(), name.as_bytes(), pt, &[7u8; 16], &[9, 8, 7, 6], KDF_ITERS, 1024)
            .expect("加密失败")
    }

    #[test]
    fn roundtrip_header_and_name() {
        let pt: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
        let c = enc(&pt, "passphrase-123", "漫画 01.cbz");
        let (out, name) = decrypt_bytes(b"passphrase-123", &c).expect("解密失败");
        assert_eq!(out, pt);
        assert_eq!(name, "漫画 01.cbz");

        let h = parse_header(&c).expect("头部解析失败");
        assert_eq!(h.iters, KDF_ITERS);
        assert_eq!(h.chunk, 1024);
        assert_eq!(h.pt_len, pt.len() as u64);
        // 3000 字节 / 1024 = 3 块
        assert_eq!(chunk_count(&c), 3);
        assert_eq!(header_json(&c).unwrap().1, 3);
    }

    #[test]
    fn empty_file_is_one_chunk() {
        let c = enc(&[], "passphrase-123", "empty.bin");
        let (out, _) = decrypt_bytes(b"passphrase-123", &c).expect("空文件解密失败");
        assert!(out.is_empty());
        assert_eq!(chunk_count(&c), 1);
    }

    #[test]
    fn tamper_and_wrong_pass_fail() {
        let pt = vec![1u8; 5000];
        let c = enc(&pt, "passphrase-123", "a.bin");
        let mut bad = c.clone();
        let n = bad.len();
        bad[n - 3] ^= 0xff;
        assert!(decrypt_bytes(b"passphrase-123", &bad).is_err());
        assert!(decrypt_bytes(b"wrong-pass-xxxx", &c).is_err());
    }
}
