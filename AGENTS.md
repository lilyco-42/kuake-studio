# AGENTS.md — kuake-studio / moji 客户端开发手册

给 AI 协作者（以及新加入的人）看的**决策前置文档**。先读这里，再读
[`docs/DEVELOPMENT-STANDARDS.md`](docs/DEVELOPMENT-STANDARDS.md)。
两者冲突时以 DEVELOPMENT-STANDARDS 为准（那是 CI 门禁的可读化版），本文件管"该不该做、借什么、按什么顺序做"。

---

## 0. 一句话现状

`kuake-studio` 是夸克网盘的第三方桌面/移动客户端（Rust + axum + React）。
当前新增主线：**moji 漫画阅读器** —— Electron 壳（Win/Linux）+ Android WebView + 同一份 Rust 内核。

已落地：`kuake://` 协议解析（含 C ABI）、书架/进度/离线 LRU/换书会话状态机、本机 HTTP 路由、Electron 壳与冒烟。
未落地：SQLite 落盘、真后端挂载、翻页前端、str0m P2P、CBZ/OPDS。

---

## 1. 开始前的三件事

```bash
cd /home/lilyco/code/kuake-studio
cargo test --locked --workspace                                      # 119 测试（根包 96+4 / protocol 8 / reader 11）
cargo test --locked -p kuake-protocol --features ffi                  # 11（含 C ABI 三条）
cargo test --locked -p moji-reader-core --features http               # 17（核心 11 + 路由 6）
cargo test --locked -p moji-reader-core --features sqlite             # 19（核心 11 + 落盘 8）
cargo test --locked -p moji-reader-core --features sqlite,http,p2p    # 41（全开：CBZ 取页 + OPDS + P2P）
cargo clippy --locked --all-targets -- -D warnings                   # 根包
cargo clippy --locked -p kuake-protocol --all-targets --features ffi -- -D warnings
cargo clippy --locked -p moji-reader-core --all-targets --features http -- -D warnings
cargo fmt --all --check
cd frontend && bun run typecheck && bun run test                      # 动前端才需要
```

改任何东西之前先跑一遍上面几条：**基线不绿，不要开始改**，否则分不清是你的问题还是既有问题。

> workspace 说明：根 `Cargo.toml` 已加 `[workspace]`，members 只有 `kuake-protocol` 与
> `moji-reader-core`；`kc-backup` / `kcrypt-wasm` 被 `exclude`（前者依赖 sqlite CLI 假设，
> 后者面向 wasm32），它们各自单独 `cargo test`，不要往主链里塞。

---

## 2. 目录结构（只列会碰的）

```
crates/
  kuake-protocol/      kuake:// 深链解析 + C ABI（rlib/cdylib/staticlib）；8 测试，--features ffi 时 11
    include/kuake_protocol.h
  moji-reader-core/    阅读器内核：Shelf/Progress/Cache/SwapSession，11 核心测试
    src/http.rs        axum 路由层（--features http），6 路由，6 测试
    src/store.rs       SQLite 落盘层（--features sqlite），8 测试
    examples/persist.rs 跨进程落盘演示（required-features = sqlite）
    moji.toml          默认配置（缓存上限/ahead_pages/会话超时）
apps/
  moji-electron/       Electron 壳：main.js（拉起内核 + 深链 + 冒烟）/ preload.js（只暴露 window.moji）
install/               Linux .desktop + 注册脚本
wix/main.wxs           Windows MSI，含 kuake:// 注册表项 KuakeProtocolComp
android/               Android 宿主 + AndroidManifest 的 scheme intent-filter
docs/                  PROTOCOL / READER / ELECTRON / CRATES / DEVELOPMENT-STANDARDS
```

`crates/kc-backup`、`crates/kcrypt-wasm` 是有独立编译前提的试验 crate（sqlite CLI 依赖 / wasm32 target），**不在 workspace 主链**，改动它们不影响主链，也别把它们的依赖带进主链。

**crate 边界（别越界）**：

- `moji-reader-core` 不许依赖 axum/tokio，除非开 `http` feature；
- 路由层不许碰文件 IO（淘汰决策返回"该删谁"，由调用方执行）；
- `store` 只执行读写，不做业务判断：越界、LRU 淘汰顺序仍由 `Shelf` / `Cache` 决定；
- `kuake-protocol` 不许依赖网络/存储，纯解析；
- FFI 层只导出 C ABI，不许把 `Result<T, E>` 里的 Rust 类型泄出去；三个入口是 `unsafe extern "C" fn`（要解引用裸指针），Rust 侧调用必须写 `unsafe {}`，C 侧签名不变。

---

## 3. 硬性规则（违反即返工）

1. **不往 `/tmp` 写大文件**。本机 `/tmp` 是 12G tmpfs（内存盘），写满会导致所有 shell 起不来。产物落 `<workspace>/tmp/` 或 `/var/tmp`。见工作区 `AGENTS.md` 事故记录。
2. **测试即验收**。新功能必须带单测；只写实现不写测试的提交视为未完成。当前基线：根包 96+4、`kuake-protocol` 8（`--features ffi` 11）、`moji-reader-core` 14 / `store` 9 / `library` 6 / `http` 12 / `p2p` 8 / 全开 44 / 再开 `openapi` 47、workspace 全量 152。
3. **不引 JVM、不引 Tauri**。理由见第 6 节——这两条是架构决定，不是偏好。
4. **错误要有类型**。用枚举（`ParseError` / `ReaderError`），不要 `String` 到处传；HTTP 层用 `IntoResponse` 统一映射 400/404。
5. **入参严格**。反序列化一律 `#[serde(deny_unknown_fields)]`；数字参数越界返回 400，**不做静默夹取**。
6. **不猜版本**。加 crate 前用 crates.io API 拉真实最新版与许可证（见第 4 节的命令），别凭记忆写版本号。
7. **深链只认白名单**。`kuake://` 只允许 book/share/swap 三个 target，其余一律 `UnknownTarget`；未知 query 参数直接拒绝，不忽略。
8. **文档与代码同批**。改协议改 `docs/PROTOCOL.md`，改阅读器改 `docs/READER.md`，改壳改 `docs/ELECTRON.md`。

---

## 4. 可借用资源清单（实测，2026-12-10）

> 查版本的正确姿势：`curl -H 'User-Agent: x' https://crates.io/api/v1/crates/<name>`
> lib.rs 直连会被 Cloudflare 403，crates.io 不带 UA 也 403。

### 4.1 容器与解码（本地漫画必需）

| crate | 版本 | 总下载 | 许可证 | 用法 | 注意 |
| --- | --- | --- | --- | --- | --- |
| `zip` | 9.9.0 | 386M | MIT | CBZ 读取 | 页序要自然排序（`p2 < p10`） |
| `image` | 0.25.10 | 287M | MIT/Apache | 解码 JPEG/PNG/WebP | 大图放 `spawn_blocking` |
| `sevenz-rust` | 0.6.1 | 1.79M | Apache-2.0 | CB7（可选） | **2024-07 后未更新**，只做可选路径 |
| `unrar` | 0.5.8 | 872K | MIT/Apache | CBR（可选） | 绑定 libunrar，Android 交叉编译要过 C 工具链 |

**决策：CBZ 优先，CBR/CB7 作为可选 feature，别一上来三种都做。**

### 4.2 目录与互操作（能直接接别人的库）

| 标准/产品 | 许可证 | 借什么 | 成本 |
| --- | --- | --- | --- |
| **OPDS 1.2 / 2.0** | 公开标准 | Atom XML 目录协议；Komga/Kavita/Calibre/Kobo 都认 | 低（`quick-xml` 0.42，621M 下载） |
| **Komga** | MIT | 「库-系列-书-页」四层数据模型 | 改 `Book` 加 series 层 |
| **Kavita** | GPL（只借概念） | next-chapter forecast（下一话预告） | 纯计算，低 |
| **CBZ 目录约定** | 事实标准 | 文件名即页序，`ComicInfo.xml` 存元数据 | 低 |

**OPDS 是最高 ROI 的借用**：支持它，moji 立刻能读几万个已存在的库，而不是要用户先搬家。

### 4.3 传输与并发

| crate | 版本 | 许可证 | 依赖数 | 用途 |
| --- | --- | --- | --- | --- |
| `str0m` | 0.26.0 | MIT/Apache | 110 | WebRTC（DataChannel 已确认，见 `examples/chat.rs`） |
| `tokio-tungstenite` | 0.30.0 | MIT/Apache | 11 | 信令通道 |
| `axum` | 0.8.9 | MIT | 33 | HTTP 路由（**路径参数写 `{book}`，写 `:book` 会 panic**） |
| `rusqlite` | 0.43.0 | MIT | 20 | 落盘（bundled 编 SQLite，Android 免 NDK 配置） |

对照：`webrtc` 0.21.3（10.8M 下载）依赖树 **231** 个，`str0m` 只有 **110** ——选 str0m 的理由是依赖面，不是下载量。

### 4.4 明确不要的

| 东西 | 为什么不要 |
| --- | --- |
| `cbz` 1.0.2 | 总下载 97，实际不可用，直接 `zip` 自己写 |
| `mangadex-api` 4.2.1 | 只覆盖一家源，我们不做源聚合 |
| Mihon/Tachiyomi 扩展 | Kotlin/JVM，见第 6 节 |
| AndroidCompat shim（Suwayomi 路线） | 等于在桌面跑 Android，启动与内存代价太高 |

---

## 5. 开发路线（按依赖顺序，别跳）

| 阶段 | 内容 | 验收 |
| --- | --- | --- |
| P1 ✅ | SQLite 落盘：shelf / progress / cache 账本 | **已完成**：8 测试 + 三进程 `examples/persist` 实测不丢 |
| P2 ✅ | 挂进真后端：`moji-reader-core/http` 路由并入 `kuake-studio` axum | **已完成**：`build_reader_router()` + guard 子层；双进程 E2E 与令牌门实测 |
| P3 ✅ | 前端阅读器：翻页 + 离线角标 + 预取 | **已完成**：`#moji` 书架/阅读/预取三视图，浏览器实测翻页落库 + 重启后仍在 |
| P4 ✅ | CBZ 打开 + OPDS 导入 | **已完成**：真 PNG 端到端 + Electron 冒烟 |
| P5 ✅ | P2P 换页（str0m / WebRTC DataChannel） | **已完成**：五条 `swap` 路由 + 手动信令 + 两进程实测换 3 页 |
| P6 ✅ | Android：JNI 壳 + 系统 WebView + 双 ABI APK | **已完成**：模拟器装包，`/api/reader/*` 与 `swap/offer` 在设备上跑通 |

P1–P6 之后的增量（都已进 main）：

| 增量 | 内容 | 证据 |
| --- | --- | --- |
| ✅ OpenAPI 3.1 契约 | `specs/openapi.json` 由 Rust 类型派生，前端类型生成 + CI 漂移门禁 | PR #3，`api:check` |
| ✅ 跨 NAT（STUN srflx） | `stun.rs` + `Peer::gather_reflexive`，`[swap] bind` / `stun_servers` | PR #4，srflx 进 SDP 的单测 |
| ✅ 导入路径按环境生成 | `GET /api/reader/env`，前端 placeholder 不再写死 `/home/me/…` | PR #5，真机 UI 实测 |
| ✅ 真安装包 | electron-builder AppImage + NSIS `.exe`，CI 用 xvfb / win-unpacked 真跑冒烟 | PR #6，两个 job 各出 artifact |

**仍未做**：TURN 中继（对称 NAT / 企业防火墙）；`swap` 只有手动信令，没有信令服务器。

已知坑补充：打包后的 Electron 二进制把未知开关当参数错误（`--smoke` 会报 `bad option`），
冒烟用 `MOJI_SMOKE=1`；冒烟「静默返回 0」通常是上次的壳还占着单实例锁，先清进程再跑。

已知坑补充：绑定 `0.0.0.0` 时**不能**拿 `0.0.0.0` 当 ICE 候选（对端回连不了）——
`Peer::new` 会用默认路由出口 IP 替换它；STUN 拿不到公网地址只降级为 host 候选，不报错。

每阶段结束跑一次全量 `cargo test --locked --workspace`（当前 167），再补 `cargo test -p moji-reader-core --features p2p,sqlite,http,openapi`（当前 59），并把新增测试数写进提交说明。

---

## 6. 架构决定（改之前先说服人）

1. **为什么 Electron 而不是 Tauri**：Windows 上两者都是 Chromium/WebView2，性能差在噪声内；但 Linux 的 WebKitGTK 对 WebRTC 支持不全、大图解码慢，必须换掉。同时维护 WebView + WebKitGTK 两套壳会把测试矩阵分裂成四份。
2. **为什么 Android 不用 Electron**：Electron 没有官方 Android 支持。移动端走系统 WebView + 同一份 Rust 内核的 C ABI（`staticlib`）。
3. **为什么不内嵌 JVM 兼容 Mihon 扩展**：JVM 几十 MB、启动慢、还要处理 Android 运行时差异（Suwayomi 走的就是这条重路）。我们宁可自己写少量源，也不把内核变成 Android 模拟器。
4. **为什么内核独立成 crate**：桌面壳会换（Electron → 未来可能换），内核不该跟着换。当前 Rust 内核被 4 个宿主复用（桌面 bin / Android / iOS / 鸿蒙）。

---

## 7. 常改的地方在哪

| 想改 | 改这里 |
| --- | --- |
| 深链支持的字段 | `crates/kuake-protocol/src/lib.rs` 的 target 白名单 + `Query::finish()` |
| C ABI 行为 | `crates/kuake-protocol/src/ffi.rs` + `include/kuake_protocol.h` |
| 落盘 schema / 查询 | `crates/moji-reader-core/src/store.rs`（改表结构要升 `SCHEMA_VERSION` 并补迁移） |
| 缓存淘汰策略 | `crates/moji-reader-core/src/lib.rs` 的 `Cache::plan_evict` |
| 换书会话状态 | 同文件的 `SwapSession`（七状态机，非法转移必须报 `BadTransition`） |
| HTTP 契约 | `crates/moji-reader-core/src/http.rs`（改完必须重导 `specs/openapi.json`，见 §10） |
| OpenAPI 契约本体 | `crates/moji-reader-core/src/openapi.rs`（路径/ schema 清单 + 漂移测试） |
| 前端接口类型 | `frontend/src/lib/reader-api.types.ts`（**生成物，不要手改**） |
| P2P 会话 / 帧拼装 | `crates/moji-reader-core/src/p2p.rs`（`Peer::drive`、`FrameAssembler`、`swap` 五路由在 http.rs） |
| STUN / srflx 候选 | `crates/moji-reader-core/src/stun.rs` + `Peer::gather_reflexive`（配置在 `moji.toml` 的 `[swap] stun_servers` / `bind`） |
| 阅读器路由挂载 / 库位置 | `src/server.rs` 的 `build_reader_router()` + `moji_home()` |
| 阅读器前端（书架/阅读/预取） | `frontend/src/components/views/moji-view.tsx` + `frontend/src/lib/moji.ts` |
| 阅读器文案 | `frontend/locales/messages.toml` 的 `moji.*`（`i18n-dict.ts` 是生成物） |
| CBZ 页序 / id 规则 | `crates/moji-reader-core/src/library.rs` 的 `natural_key()` / `book_id_from_path()` |
| 壳的行为（窗口/深链/外链） | `apps/moji-electron/src/main.js` |
| Windows 安装与协议注册 | `wix/main.wxs` |
| Linux 协议注册 | `install/register-protocol.sh` + `.desktop` |

---

## 8. 已知坑（都是踩过的）

- **`ELECTRON_RUN_AS_NODE=1` 是环境预设的**，带着它启动 electron 时 `require('electron').app` 是 `undefined`，报错位置误导到 `requestSingleInstanceLock`。启动前 `env -u ELECTRON_RUN_AS_NODE`。
- 无 X 环境跑冒烟：`xvfb-run -a electron . --no-sandbox`，且必须 `--smoke` 才有非零退出码语义。
- `npm install electron` 在本机只装到 v24.23.0 的壳，`dist/` 要靠 `node_modules/electron/install.js` 手动下载。
- axum 0.8 的路径参数是 `{book}` 不是 `:book`，旧写法启动即 panic。
- `serde_json` 在 `moji-reader-core` 里必须是 optional 依赖并入 `http` feature，否则无 feature 编译失败。
- python ctypes 调 C ABI 必须设 `argtypes`，否则指针被截断成 int32 → SIGSEGV。
- `rusqlite` 不支持 `u64`：`bytes` 列按 `i64` 存取（`as i64` / `as u64`），非负由 `CHECK` 兜。
- `env!("CARGO_TARGET_TMPDIR")` 编译期不存在（运行期注入），测试里用 `std::env::var` + fallback。
- 带 feature 的 example 必须写 `required-features`，否则默认 feature 下 `cargo test` 编译它即失败。
- axum `merge` 要放在 `.with_state()` **之后**：链首 merge 会把状态类型推断成 `()`，后续 `.route()` 全类型不匹配。
- 子 router 不继承外层的 `.layer()`：中间件（本仓的 `security::guard`）必须对子 router 单独挂，否则被 merge 的路由成了免检入口。
- 构造器里宿主 `state: Arc<AppState>` 与阅读器 `ReaderState` 不能同名：shadow 后 `from_fn_with_state` 拿到错类型，报错是误导性的 `ReaderState: Clone` 不满足。
- `book_sources.book` 有外键指向 `books.id`：导入必须先 `persist()` 落书、再 `set_source()`，反序就是 `FOREIGN KEY constraint failed`。
- 中文书名不能当 id：`Id` 只收 `[A-Za-z0-9_-]`，改 `library::book_id_from_path()` 时别只留数字段（两本书会撞成同一个 id），要么 slug 要么整体哈希。
- 取页要先查 `<home>/pages/<book>/<page>.<ext>` 缓存文件：删掉源包后仍应能读已缓存页，否则「离线可读」就是空话。
- `pkill -f 'kuake-studio --port N'` 会把执行这条命令的 bash 自己也匹配上（命令行里含同样的字符串），结果自杀。用 `ss -ltnp 'sport = :N'` 取 pid 再 `kill`。
- `/api/reader/cache` 是双粒度接口：不带 `book` 返回全库聚合、带 `book` 返回单本明细。加参数校验时别顺手把 `book` 变成必填——书架顶部额度条会整块空白。
- 前端静态资源有浏览器缓存：改完 `dist` 后测页面要用带版本号的 URL（`?v=2#moji`），否则测的是旧的 bundle，报错还停留在上一版。
- Electron 冒烟的退出码必须走 `app.exit(code)`：`app.quit()` 之后再设 `process.exitCode` 会被吞掉，失败也返回 0。
- 冒烟退出前要 `stopBackend()`：`app.exit()` 跳过正常退出流程，`spawn` 的后端会变成占端口的孤儿进程。
- 冒烟前设 `MOJI_PORT=<空闲端口>`：默认 8787 若已有真客户端在跑，`ensureBackend()` 会复用那个**旧二进制**，于是测的是旧版本（表现为 `/api/reader/shelf` 返回 index.html，fetch 报 `Unexpected token '<'`）。
- 根 `Cargo.toml` 原本没有 `[workspace]`，`crates/` 下的新包**不在构建图里**——`cargo test` 根本跑不到，`-p` 还会报 "did not match any packages"。现已补上 members + exclude。
- clippy 的 `not_unsafe_ptr_arg_deref` 与 `missing_safety_doc` 是成对出现的：把 FFI 改成 `unsafe fn` 就必须补 `# Safety` 文档段，否则换下一个 lint 报错。

---

## 9. 提交与发版

- 提交信息写"做了什么 + 为什么"，不写"fix bug"。
- 发版走 `docs/DEVELOPMENT-STANDARDS.md` 第 7 节：升 4 处版本号 → `cargo metadata` 同步 lock → 测试全绿 → tag。
- 发版后用 `node tools/verify-release.mjs --tag vX.Y.Z` 核对资产。
- **不主动 `git commit` / `git push`，除非用户明确要求。**
- `str0m` 的 `add_local_candidate()` 返回 `Option<&Candidate>`，`Some` 才是收下；写成 `if let Some(err) = …` 会把成功当失败。
- `SdpApi` 是「同一实例内改完再 `apply()`」：`add_channel` 之后丢掉这个实例、新开一个再 `apply()` 会返回 `None`。应答方用 `rtc.sdp_api().accept_offer(offer)`，发起方用 `rtc.sdp_api().accept_answer(pending, answer)`（方法在 `SdpApi` 上，不在 `SdpPendingOffer` 上）。
- `str0m` 没有 `sha1` feature（用它会直接构建失败），可选的是 `rust-crypto` / `openssl` / `apple-crypto` / `wincrypto` 等；本仓用 `default-features = false, features = ["rust-crypto"]`。
- `pump_swap()` 里 `peer.take()` 之后，任何「再去 `self.swap.peer.as_mut()` 找 peer」的代码都只会拿到 `None`（症状：`P2P 会话不存在`）。driver 循环里要用局部 `&mut Peer`，需要它的方法就把 peer 当参数传进去。
- 收到 `Binary` 帧必须先把前面的 `Page` 页头喂给 `FrameAssembler`：否则 `mime.take()?` 直接 `None`、页永远拼不出来（症状：发送端说「已发送 N 字节」，接收端 inbox 空）。
- `swap` 的 SDP 请求体类型必须同时 `Serialize + Deserialize`，只 `Deserialize` 时 axum Handler 的 trait bound 不满足；签名误。
- 路由表用「先建 `Router::new()`、再用 `#[cfg]` 逐条 `.route()` 追加、最后 `.with_state()`」的写法：`with_state` 不是最后一步时，后续 route 的 handler 全部 trait bound 报错。
- doc comment 与 `pub fn` 之间不能夹空行（`error: empty lines after doc comment`）；往大文件中间插段落时，别把既有函数的 doc 顶到新段落上方。
- 改 `android/Cargo.toml` 的依赖或 feature 之后，`android/Cargo.lock` 会过期：`--locked` 构建直接报 `cannot update the lock file`，先 `cd android && cargo generate-lockfile`。
- Android WebView 里外链必须 `shouldOverrideUrlLoading` 判 host：本机放行、其余 `ACTION_VIEW`；否则点二维码/作者主页会把应用界面换成网页，返回键只回网页历史。
- scoped storage：导入路径写 `/sdcard/Download/...` 是 `Permission denied (os error 13)`，要写 `/sdcard/Android/data/<pkg>/files/...`。
- 模拟器验证端口别用 8787 本机直接 curl（桌面实例常常已经占着），用 `adb forward tcp:38787 tcp:8787` 换个本机端口。
- 打包后冒烟必须换端口或让壳自动挑：本机 8787 常被另一个实例占着，后端 bind 失败而窗口照连 8787，表现是 `/api/reader/shelf` 返回 HTML、`reader.ok=false`（看着像路由没挂，其实是连错进程）。
- `tools/pack-linux.sh` 拷 Electron 时要保持 `resources/app/src/main.js` 的层级：`package.json` 的 `main` 指向 `src/main.js`，平铺拷过去只会报 `Cannot find module …/resources/app/src/main.js`。

---

## 10. 接口契约（OpenAPI 3.1）

后端路由由类型派生契约，前端从契约生成类型，中间不留手写 wiki：

```bash
cargo run -q -p moji-reader-core --features openapi --example dump_openapi > specs/openapi.json
cd frontend && bun run api:types     # = openapi-typescript ../specs/openapi.json -o src/lib/reader-api.types.ts
```

- 快照与代码不一致 → Rust 测试 `committed_spec_is_up_to_date` 红；CI 的 `OpenAPI 契约快照一致` 步骤也 diff。
- 生成物与快照不一致 → `bun run api:check` 红（桌面 job 的「构建前端」里跑）。
- `openapi` 是编译期 feature：桌面二进制带 `GET /openapi.json`，移动端静态库不编 utoipa。
