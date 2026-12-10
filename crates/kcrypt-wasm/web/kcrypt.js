// kcrypt-wasm 的浏览器 / Node 通用 glue。
//
// 用法（浏览器）：
//   import { initKcrypt, encryptBytes, decryptBytes } from "./kcrypt.js";
//   await initKcrypt("/assets/kcrypt_wasm.wasm");
//   const salt = crypto.getRandomValues(new Uint8Array(16));
//   const npfx = crypto.getRandomValues(new Uint8Array(4));
//   const blob = encryptBytes(passphrase, file.name, new Uint8Array(await file.arrayBuffer()), salt, npfx);
//   download(new Blob([blob]), file.name + ".kcs");
//
// 关键点：随机数由 JS 侧提供（Web Crypto），wasm 本体不依赖 getrandom。

let wasm = null;
let enc = new TextEncoder();
let dec = new TextDecoder();

function readPacked(i64) {
  // i64 -> {ptr,len}：低 32 位长度，高 32 位指针
  const big = BigInt.asUintN(64, BigInt(i64));
  const len = Number(big & 0xffffffffn);
  const ptr = Number(big >> 32n);
  return { ptr, len };
}

function takeBytes(i64) {
  const { ptr, len } = readPacked(i64);
  if (!ptr) return null;              // 0 = 失败
  if (!len) return new Uint8Array(0); // 非 0 指针 + 0 长度 = 合法的空结果
  const out = new Uint8Array(wasm.memory.buffer, ptr, len).slice();
  wasm.kc_free(ptr, len);
  return out;
}

function lastError() {
  const err = takeBytes(wasm.kc_error());
  const text = err ? dec.decode(err).trim() : "";
  return text || "未知错误";
}

function withBuf(bytes) {
  if (!bytes || bytes.length === 0) return { ptr: 0, len: 0 };
  const ptr = wasm.kc_alloc(bytes.length);
  new Uint8Array(wasm.memory.buffer, ptr, bytes.length).set(bytes);
  return { ptr, len: bytes.length };
}

export async function initKcrypt(source) {
  const mod =
    source instanceof WebAssembly.Module
      ? source
      : await WebAssembly.compile(
          source instanceof ArrayBuffer || ArrayBuffer.isView(source)
            ? source
            : await (await fetch(source)).arrayBuffer(),
        );
  const instance = await WebAssembly.instantiate(mod, {});
  wasm = instance.exports;
  return wasm;
}

export function isReady() {
  return wasm !== null;
}

export function defaults() {
  return { chunk: wasm.kc_default_chunk(), iters: wasm.kc_default_iters() };
}

/**
 * @param {string} passphrase
 * @param {string} name 原文件名（容器里存的是清洗后的 basename）
 * @param {Uint8Array} bytes 明文
 * @param {Uint8Array} salt 16 字节
 * @param {Uint8Array} noncePrefix 4 字节
 * @param {{chunk?:number, iters?:number}} [opts]
 */
export function encryptBytes(passphrase, name, bytes, salt, noncePrefix, opts = {}) {
  if (!wasm) throw new Error("kcrypt wasm 未初始化");
  if (!(salt instanceof Uint8Array) || salt.length !== 16) throw new Error("salt 必须 16 字节");
  if (!(noncePrefix instanceof Uint8Array) || noncePrefix.length !== 4)
    throw new Error("nonce 前缀必须 4 字节");
  const pass = enc.encode(passphrase);
  const nm = enc.encode(name || "unnamed");
  const p1 = withBuf(pass);
  const p2 = withBuf(nm);
  const p3 = withBuf(bytes);
  const p4 = withBuf(salt);
  const p5 = withBuf(noncePrefix);
  const packed = wasm.kc_encrypt(
    p1.ptr, p1.len,
    p2.ptr, p2.len,
    p3.ptr, p3.len,
    p4.ptr, p4.len,
    p5.ptr, p5.len,
    opts.iters || wasm.kc_default_iters(),
    opts.chunk || wasm.kc_default_chunk(),
  );
  [p1, p2, p3, p4, p5].forEach((b) => b.len && wasm.kc_free(b.ptr, b.len));
  const out = takeBytes(packed);
  if (!out) throw new Error("加密失败：" + lastError());
  return out;
}

/** @returns {{bytes: Uint8Array, name: string}} */
export function decryptBytes(passphrase, container) {
  if (!wasm) throw new Error("kcrypt wasm 未初始化");
  const pass = withBuf(enc.encode(passphrase));
  const ct = withBuf(container);
  const packed = wasm.kc_decrypt(pass.ptr, pass.len, ct.ptr, ct.len);
  if (pass.len) wasm.kc_free(pass.ptr, pass.len);
  if (ct.len) wasm.kc_free(ct.ptr, ct.len);
  const bytes = takeBytes(packed);
  if (!bytes) throw new Error(lastError());
  const nameBytes = takeBytes(wasm.kc_last_name());
  return { bytes, name: nameBytes ? dec.decode(nameBytes) : "unnamed" };
}

/** 只读头部，不解密。 */
export function header(container) {
  const ct = withBuf(container);
  const packed = wasm.kc_header(ct.ptr, ct.len);
  if (ct.len) wasm.kc_free(ct.ptr, ct.len);
  const json = takeBytes(packed);
  if (!json) throw new Error(lastError());
  return JSON.parse(dec.decode(json));
}

export function chunkCount(container) {
  const ct = withBuf(container);
  const n = wasm.kc_chunk_count(ct.ptr, ct.len);
  if (ct.len) wasm.kc_free(ct.ptr, ct.len);
  return n;
}
