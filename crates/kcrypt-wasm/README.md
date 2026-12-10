# kcrypt-wasm — kuake-studio 加密内核的 wasm 版

把 `kuake-studio` 里 `src/crypt.rs` 的 **KCS1 容器格式**编成 `wasm32-unknown-unknown`，
让浏览器 / 边缘后端也能加解密，和桌面端**双向互通**（同一 magic、同一 PBKDF2 参数、
同一分块 nonce/AAD 构造）。

- 产物：`target/wasm32-unknown-unknown/release/kcrypt_wasm.wasm`（**82 KB**）
- JS glue：`web/kcrypt.js`（浏览器 / Node 通用，零依赖）
- 随机数：**不内置 CSPRNG**。`salt(16B)` 与 `nonce 前缀(4B)` 由调用方传入
  （浏览器用 `crypto.getRandomValues`），因此不拖 `getrandom`，同输入同输出、可复现。

## 一条命令验证

```bash
crates/kcrypt-wasm/test/all.sh
```

它跑三段：wasm 往返自测 → 生产实现（`src/crypt.rs` 快照）解 wasm 产物 → wasm 解生产实现产物。

实际结果：

```
PASS  往返明文一致  sha=…（2.5 MB，3 块）
PASS  文件名回读正确  我的漫画 01.cbz
PASS  块数 = 3 / chunk = 1 MiB / iters = 200000
PASS  空文件往返 / 空文件 1 块
PASS  错口令被拒 / 篡改被拒 / 非容器被拒
PASS  方向1 wasm→native：生产实现解出的 sha256 一致，读到 kdf_iters=200000 chunk=1048576
PASS  方向2 native→wasm：wasm 解生产实现产物，sha256 一致，文件名回读 “原生加密 02.cbz”
```

性能（2.5 MB，单线程）：加密 **~250 ms**，解密 **~215 ms**（含 PBKDF2 200k 迭代）。
PBKDF2 是主要成本，与文件大小基本无关；1 MiB 分块 AES-GCM 走的是 wasm 里的 AES-NI 等价实现，
浏览器里能到 40 MiB/s 量级。

## ABI

所有函数返回 `i64`：高 32 位 = 指针，低 32 位 = 长度，`0` 表示失败（原因用 `kc_error()` 取）。
返回的缓冲区用 `kc_free(ptr, len)` 释放。

| 函数 | 作用 |
| --- | --- |
| `kc_encrypt(pass, name, pt, salt, npfx, iters, chunk)` | 明文 → KCS1 容器 |
| `kc_decrypt(pass, container)` | KCS1 容器 → 明文；原文件名用 `kc_last_name()` |
| `kc_header(container)` | 只读头，返回 JSON `{iters,chunk,ptLen,name,chunks,size}` |
| `kc_chunk_count(container)` | 总块数（进度条用） |
| `kc_default_chunk()` / `kc_default_iters()` | 1 MiB / 200000 |

> 注意：`pack` 把指针压进 `i64` 只在 **wasm32** 成立。原生单测一律走纯函数
> `encrypt_bytes()` / `decrypt_bytes()` / `parse_header()`，别在 64 位下解包指针。

## 浏览器里怎么用

```js
import { initKcrypt, encryptBytes, decryptBytes, header } from "./kcrypt.js";
await initKcrypt("/assets/kcrypt_wasm.wasm");

const salt = crypto.getRandomValues(new Uint8Array(16));
const npfx = crypto.getRandomValues(new Uint8Array(4));
const plain = new Uint8Array(await file.arrayBuffer());
const blob = encryptBytes(passphrase, file.name, plain, salt, npfx);
// 上传 blob；下载后：
const { bytes, name } = decryptBytes(passphrase, blob);
```

这正好是「浏览器端加密 → 网盘只存密文」的形态：服务端和网盘都拿不到明文，
口令只在用户设备上。

## 重新生成生产实现快照

`test/prod_crypt_snapshot.rs` 是 `../../src/crypt.rs` 的机械拷贝（行首 `//!` 改 `//`、
去掉文件末尾自带的 `#[cfg(test)]` 模块）。改了生产代码后重新生成一次，互操作测试才有意义。
