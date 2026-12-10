// Node 侧自测：wasm 往返 + 与原生实现互解（真正证明格式一致）。
// 运行：node test/wasm_roundtrip.mjs
import { createHash, randomBytes } from "node:crypto";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import * as kc from "../web/kcrypt.js";

const here = dirname(fileURLToPath(import.meta.url));
const wasmPath = join(here, "..", "target", "wasm32-unknown-unknown", "release", "kcrypt_wasm.wasm");

const sha = (b) => createHash("sha256").update(b).digest("hex");
const eq = (a, b) => Buffer.compare(Buffer.from(a), Buffer.from(b)) === 0;
let failed = 0;
function check(name, cond, extra = "") {
  console.log(`${cond ? "PASS" : "FAIL"}  ${name}${extra ? "  " + extra : ""}`);
  if (!cond) failed++;
}

await kc.initKcrypt(readFileSync(wasmPath));
console.log("wasm 已加载，默认参数:", kc.defaults());

// 1) 2.5 MB 多块往返 + 头部
const plain = randomBytes(2.5 * 1024 * 1024 + 12345);
const salt = randomBytes(16);
const npfx = randomBytes(4);
const t0 = Date.now();
const blob = kc.encryptBytes("correct horse battery staple", "我的漫画 01.cbz", plain, salt, npfx);
const tEnc = Date.now() - t0;
check("加密产物非空", blob.length > plain.length, `${blob.length}B`);
check("magic = KCS1", Buffer.from(blob.slice(0, 4)).toString() === "KCS1");

const t1 = Date.now();
const back = kc.decryptBytes("correct horse battery staple", blob);
const tDec = Date.now() - t1;
check("往返明文一致", eq(back.bytes, plain), `sha=${sha(back.bytes).slice(0, 12)}`);
check("文件名回读正确", back.name === "我的漫画 01.cbz", back.name);

const hd = kc.header(blob);
console.log("   头部:", JSON.stringify(hd));
check("chunk = 1 MiB", hd.chunk === 1048576);
check("iters = 200000", hd.iters === 200000);
check("ptLen 正确", hd.ptLen === plain.length);
check("块数 = 3", kc.chunkCount(blob) === 3);
check("加密耗时可接受", tEnc < 20000, `${tEnc}ms`);
check("解密耗时可接受", tDec < 20000, `${tDec}ms`);

// 2) 空文件 / 单块边界
const empty = kc.encryptBytes("pw", "empty.bin", new Uint8Array(0), randomBytes(16), randomBytes(4));
check("空文件往返", eq(kc.decryptBytes("pw", empty).bytes, new Uint8Array(0)));
check("空文件 1 块", kc.chunkCount(empty) === 1);

// 3) 错口令 / 篡改都必须失败
let wrongFail = false;
try { kc.decryptBytes("wrong password", blob); } catch { wrongFail = true; }
check("错口令被拒", wrongFail);

const tampered = Buffer.from(blob);
tampered[tampered.length - 5] ^= 0xff;
let tamperFail = false;
try { kc.decryptBytes("correct horse battery staple", tampered); } catch (e) { tamperFail = true; }
check("篡改被拒", tamperFail);

// 4) 非 KCS1 输入
let magicFail = false;
try { kc.header(randomBytes(64)); } catch { magicFail = true; }
check("非容器被拒", magicFail);

// 5) 与原生实现互解：把 wasm 产物落盘，交给 examples/xcheck 验证
const pairDir = join(here, "pair");
writeFileSync(join(pairDir, "from-wasm.kcs"), blob);
writeFileSync(join(pairDir, "from-wasm.sha256"), sha(plain));
writeFileSync(join(pairDir, "secret.txt"), "correct horse battery staple");
writeFileSync(join(pairDir, "from-wasm.plain"), plain);
writeFileSync(join(pairDir, "from-wasm.name"), back.name);

// 6) 方向2：native 加密 -> wasm 解密（由 examples/xcheck 产出 from-native.kcs）
const nat = join(pairDir, "from-native.kcs");
if (existsSync(nat)) {
  const pass2 = readFileSync(join(pairDir, "secret.txt"), "utf8").trim();
  const r = kc.decryptBytes(pass2, new Uint8Array(readFileSync(nat)));
  const want = readFileSync(join(pairDir, "native-plain.sha256"), "utf8").trim();
  check("方向2 native→wasm 明文一致", sha(r.bytes) === want, r.bytes.length + "B");
  check("方向2 文件名回读", r.name === "原生加密 02.cbz", r.name);
} else {
  console.log("SKIP  方向2（先跑 cargo run --example xcheck -- test/pair）");
}

console.log(failed === 0 ? "\n全部通过（wasm 侧）" : `\n失败 ${failed} 项`);
process.exit(failed === 0 ? 0 : 1);
