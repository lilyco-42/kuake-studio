# AGENTS.md — kuake-studio 开发手册

给 AI 协作者（以及新加入的人）看的**决策前置文档**。先读这里，再读
[`docs/DEVELOPMENT-STANDARDS.md`](docs/DEVELOPMENT-STANDARDS.md)。
两者冲突时以 DEVELOPMENT-STANDARDS 为准（那是 CI 门禁的可读化版），本文件管"该不该做、按什么顺序做"。

> **漫画阅读器（moji）已拆成独立项目：<https://github.com/lilyco-42/moji>**
>
> 它曾经是本仓库的一个 tab：一份阅读器内核拖着网盘/会员/授权一起编，Android 壳的 JNI crate
> 反过来依赖网盘主 crate。现在那边有自己的 workspace、前端、Electron 壳与 Android 壳。
> 本仓库不再有 `crates/moji-reader-core`、`crates/kuake-protocol`、`android/`、`apps/moji-electron/`，
> 也不再提供 `/api/reader/*`。要改阅读器请去 moji 仓库。

---

## 0. 一句话现状

`kuake-studio` 是夸克网盘的第三方桌面/移动客户端：Rust（axum 本机服务）+ React 前端，
桌面三平台出安装包，移动端出 C ABI 静态库给宿主 App 链接。

---

## 1. 开始前的三件事

```bash
cd /home/lilyco/code/kuake-studio
cargo test --locked                                  # 根包 96 + 4
cargo test --locked --no-default-features --lib        # 移动端形态（不编 axum/tokio）
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --all --check
cd frontend && bun run typecheck && bun run test       # 动前端才需要（39 项）
```

改任何东西之前先跑一遍上面几条：**基线不绿，不要开始改**，否则分不清是你的问题还是既有问题。

> workspace 说明：根 `Cargo.toml` 的 `[workspace]` 现在 `members = []`（阅读器已搬走）；
> `crates/kc-backup` / `crates/kcrypt-wasm` 被 `exclude`（前者依赖 sqlite CLI 假设，后者面向
> wasm32），它们各自单独 `cargo test`，不要往主链里塞。

---

## 2. 目录结构（只列会碰的）

```
src/
  main.rs           桌面入口：解析参数、起本机服务、开浏览器
  server.rs         axum 宿主：/api/* 路由、静态前端、SPA 回退
  security.rs       回环 Host + 令牌闸（写操作必须带 X-Kuake-Token 且同源）
  quark.rs          夸克网盘 API（目录/上传/下载/分享/回收站）
  kuake.rs          kuake CLI 子进程后端（KUAKE_STUDIO_BACKEND=cli 时才走）
  commercial.rs     授权/会员（license.json、云端配置轮询）
  login.rs          扫码登录（cookie 落到 ~/.config/kuake/.env）
  registry.rs       lilyco 框架：命令注册表 / schema
frontend/           Vite + React 19 + Tailwind 4 + shadcn/ui
  src/lib/api.ts    握手 + 令牌重试 + 命令/事件流
  src/components/views/  文件 / 搜索 / 分享 / 回收站 / 账号 / 关于
include/kuake_studio.h   移动端 C ABI 头
install/ , wix/ , tools/ 安装脚本、MSI 定义、构建辅助
docs/               DEVELOPMENT-STANDARDS / INSTALL / CRATES / kuake-cli-json-shapes
```

---

## 3. 硬性规则（违反即返工）

1. **不往 `/tmp` 写大文件**。本机 `/tmp` 是 12G tmpfs（内存盘），写满会导致所有 shell 起不来。
   产物落 `<workspace>/tmp/` 或 `/var/tmp`。
2. **测试即验收**。新功能必须带单测；只写实现不写测试的提交视为未完成。当前基线：
   根包 96 + 4（文档/集成）、前端 39。
3. **不引 JVM、不引 Tauri**。桌面壳就是「Rust 起本机服务 + 系统浏览器/WebView」，别再套一层运行时。
4. **错误要有类型**。用枚举，不要 `String` 到处传；HTTP 层用 `IntoResponse` 统一映射。
5. **入参严格**。反序列化一律 `#[serde(deny_unknown_fields)]`；数字参数越界返回 400，**不做静默夹取**。
6. **不猜版本**。加 crate 前用 crates.io API 拉真实最新版与许可证：
   `curl -H 'User-Agent: x' https://crates.io/api/v1/crates/<name>`（不带 UA 会 403）。
7. **写操作必须过令牌闸**。新增的 `POST /api/*` 要么在 `security.rs` 的 `PROTECTED_PATHS`
   里，要么走 `PROTECTED_PREFIXES`；否则就是 CSRF 口子。
8. **文档与代码同批**。改安装流程改 `docs/INSTALL.md`，改命令契约改 `docs/kuake-cli-json-shapes.md`。

---

## 4. 开发路线

网盘侧的增量方向（按 ROI 排序）：

| 优先级 | 内容 | 验收 |
| --- | --- | --- |
| 高 | 断点续传 / 大文件分片重试 | 上传中断后自动续，日志有分片进度 |
| 高 | 分享链接批量管理（过期/提取码批量改） | 一次操作多条，失败逐条回执 |
| 中 | 本地索引（离线搜索缓存的文件名） | 断网也能列出目录树 |
| 中 | 托盘常驻 + 开机自启的一致性 | Linux systemd 用户项与托盘勾选不打架 |
| 低 | 多账号切换 | 凭据隔离在各自目录 |

---

## 5. 架构决定（改之前先说服人）

1. **本机服务而不是 IPC**：前端是纯静态站点，所有能力走 `http://127.0.0.1:8787`。
   好处是三端（桌面 / Android WebView / 鸿蒙）共用一份前端；代价是必须把回环安全做对
   （`security.rs` 的 Host 检查 + 令牌）。
2. **移动端只出静态库**：`--no-default-features --lib` 编出 `libkuake_studio.a`，
   宿主 App 自己起 WebView、自己注入 cookie。库不监听端口、不开浏览器。
3. **夸克 API 直连优先**：`KUAKE_STUDIO_BACKEND=cli` 只是回退路径，别把默认值改回去。

---

## 6. 常改的地方在哪

| 想改 | 改这里 |
| --- | --- |
| 新增一条命令 | `src/registry.rs` 注册 + `src/quark.rs` 实现 + `docs/kuake-cli-json-shapes.md` |
| 前端调后端 | `frontend/src/lib/api.ts`（握手/令牌重试都在这里） |
| 安全闸 | `src/security.rs`（`PROTECTED_PATHS` / `PROTECTED_PREFIXES`） |
| 授权/会员 | `src/commercial.rs` |
| 扫码登录 | `src/login.rs`（cookie 落 `.env` 的路径别改，升级要能读回老凭据） |
| 打包 | `.github/workflows/build.yml`、`wix/main.wxs`、`install/` |

---

## 7. 已知坑（都是踩过的）

1. **`pkill -f kuake-studio` 会把自己也杀掉**——命令行里含这个名字的 shell 一起匹配。
   用 `pkill -x kuake-studio`。
2. **`cargo test --no-default-features` 会连带编 bin 而失败**：bin 声明了
   `required-features = ["desktop"]`，别去掉。
3. **axum 0.8 路径参数写 `{sid}`**，写 `:sid` 会在启动时 panic。
4. **前端 `dist` 是构建产物**：改完 `frontend/src` 必须 `bun run build`，否则后端还在喂旧包。
5. **`/dev/urandom` 不能用 `std::fs::read`**：它不是有限文件，会一直读到 OOM
   （表现是进程 R 状态忙循环、端口永远绑不上）。要 `read_exact` 定长读。
6. **Windows 上 `cargo build` 后 exe 被占用**：先退出托盘进程再重编，否则链接失败。

---

## 8. 提交与发版

- 一个 PR 一件事；提交说明写清「为什么」而不只是「改了什么」。
- 发版走 tag：`git tag v0.5.x && git push origin v0.5.x`，CI 出三平台安装包 + iOS/鸿蒙静态库。
- 发版说明由 CI 生成，正文来自 `docs/releases/<tag>.md`。
