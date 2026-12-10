# 桌面壳为什么用 Electron（以及哪里不用）

## 结论

| 平台 | 引擎 | 理由 |
| --- | --- | --- |
| Windows | **Electron** | 与 WebView2 同为 Chromium，包体换「行为确定」；用户机器不用赌 WebView2 Runtime 版本 |
| Linux | **Electron** | 决定性理由：WebKitGTK 的 WebRTC 与图片解码是短板，漫画翻页和 P2P 交换都会抖 |
| Android | 系统 WebView + C ABI | Electron 没有官方 Android 支持；Android System WebView 本身就是 Chromium，WebRTC 可用 |

「用 Electron 还是自己写跨平台 app」这个问法其实问错了：**渲染引擎不是我们写的**。
WebView2（Windows）和 Electron 是同一个 Chromium，性能差异在噪声内；
真正的差别在**分发**——Electron 自带引擎，行为可复现；WebView2 依赖系统版本，
用户报 bug 时你要先问「你的 Runtime 是几版」。Linux 的 WebKitGTK 则是另一个引擎，
这才是必须换掉的地方。

## 成本（实测，不是估算）

| 项 | 数值 |
| --- | --- |
| 开发态 `node_modules/electron/dist` | 275 MB |
| 打包后安装体积（含 Rust 后端） | 约 90–120 MB |
| 空窗口常驻内存 | 约 150 MB（Chromium 基线） |
| 启动到首帧 | 本机 xvfb 下约 0.6 s |

如果哪天要去掉这个成本，唯一的替代是「Windows/Linux 都用 WebView2/WebKitGTK」，
但那就把 Linux 的 WebRTC 稳定性押在 WebKitGTK 上，不划算。

## 边界：业务逻辑一行都不进 Electron

```
Electron 主进程   = 找后端 + 开窗 + 深链 + 生命周期
preload          = 只暴露 { onDeepLink, version, isDesktop }
Rust axum 后端   = 一切业务：登录、加密、上传、书架、缓存账本
```

主进程不写业务，是为了让 Android 端的 Kotlin 壳能复用同一份 Rust 逻辑，
否则「桌面能离线、手机不能」这类偏差会一直存在。

## 深链流程

```
kuake://book/onepiece?c=3&p=12
   │  Windows: HKCU\Software\Classes\kuake   Linux: xdg-mime + .desktop
   ▼
Electron 启动（或 second-instance 把链接递给已有窗口）
   ▼
await 后端 /api/boot 就绪 → loadURL(127.0.0.1:PORT)
   ▼
did-finish-load → webContents.send('moji:deep-link', url)
   ▼
preload 派发给页面注册的 onDeepLink 回调
```

安全边界：`will-navigate` 只放行 `127.0.0.1:PORT`，外部 `https://` 交给系统浏览器，
其它一律 `preventDefault()`；`window.open` 同样 deny。

## 验证

```bash
cd apps/moji-electron
npm install
(cd .smoke && python3 -m http.server 18790 &)          # 替身后端
env -u ELECTRON_RUN_AS_NODE MOJI_BACKEND_URL=http://127.0.0.1:18790 \
  xvfb-run -a ./node_modules/electron/dist/electron . --smoke --no-sandbox \
  'kuake://book/onepiece?c=3&p=12'
# [smoke] {"hasBridge":true,"title":"moji stub","links":["kuake://book/onepiece?c=3&p=12"]}
```

注意两个坑：

1. **`ELECTRON_RUN_AS_NODE=1`**（本机环境就带着）会让 electron 以纯 Node 运行，
   `require('electron').app` 直接是 `undefined`。启动前必须 `env -u ELECTRON_RUN_AS_NODE`。
2. 容器/无 X 环境下要 `xvfb-run -a` + `--no-sandbox`，否则窗口创建失败但不报「没有显示」。

## 打包

```bash
cargo build --release                     # 先出 Rust 后端
npx electron-builder --linux AppImage deb
npx electron-builder --win nsis msi       # 交叉编译需要 wine；未在本机验证
```

`extraResources` 把 `target/release/kuake-studio` 放到 `resources/kuake-studio`，
主进程 `resolveBackend()` 优先用它，其次 `MOJI_BACKEND`，最后 `target/release/`。

## 冒烟不只是「窗口起来了」

`--smoke` 的断言分两层：

```js
{ hasBridge, title, links, reader: { ok, token, books, progress } }
```

- `hasBridge`：preload 的 `contextBridge` 通了（渲染进程能拿到 `window.moji`）；
- `reader.ok`：**在页面里**同源 `fetch('/api/boot')` 与 `fetch('/api/reader/shelf')`，
  两者都返回 JSON 才算通 —— 这一条把「壳 → 真后端 → SQLite」整条链串起来验证，
  而不是只验证窗口能开。

退出码口径：`hasBridge && reader.ok` 才返回 0，其余返回 1。两个坑：

1. **必须用 `app.exit(code)`**。先 `app.quit()` 再设 `process.exitCode` 会被 Electron 的退出流程吞掉，
   实测失败时进程仍返回 0 —— 那样的冒烟在 CI 里永远绿。
2. **`app.exit()` 不会收子进程**。后端是 `spawn` 出来的，退出前必须 `stopBackend()`
   （`SIGTERM` + 置空），否则每次冒烟都在 `MOJI_PORT` 上留一个孤儿后端，下一次 `ensureBackend()`
   就直接复用它 —— 又是一个「测到旧版本」的隐性入口。
3. **默认端口 8787 可能撞到已在运行的真实客户端**。`ensureBackend()` 只看端口活不活，
   会直接复用那个**旧二进制**（它没有 `/api/reader/*`，于是路由退化成 SPA 的 index.html，
   `fetch` 报 `Unexpected token '<'`）。跑冒烟一定要 `MOJI_PORT=<空闲端口>`，
   否则测的是「用户机上的旧版本」。

实测（2026-12-10，播种过的库 `target/tmp/moji-smoke`）：

```
[smoke] {"hasBridge":true,"title":"kuake studio","links":[],"reader":{"ok":true,"token":true,"books":1,"progress":1}}
EXIT=0
# 指向静态桩（没有阅读器路由）时
[smoke] {"hasBridge":true,…,"reader":{"ok":false,"error":"…not valid JSON"}}
EXIT=1
```

## 打包：Linux 便携包（`tools/pack-linux.sh`）

不引 `electron-builder` / `appimagetool`（留给 CI 出正式 `.AppImage` / `.exe`），
本机打一个解开就能跑的 portable 包：

```
pkg/linux/kuake-studio-<ver>-linux-x64/
├── electron              ← node_modules/electron/dist 整个拷过来
├── resources/app/{package.json,src/main.js,src/preload.js}
├── kuake-studio          ← target/release 的 axum 后端
├── dist/                 ← frontend/dist
└── run.sh                ← 设 MOJI_BACKEND + KUAKE_STUDIO_DIST 后 exec electron
```

实测（`xvfb-run -a ./run.sh --smoke`，`HOME` 指到临时目录）：

```
[smoke] {"hasBridge":true,"title":"kuake studio","links":[],"reader":{"ok":true,"token":true,"books":0,"progress":0}}
EXIT=0
```

**端口不能写死 8787**。开发机上常驻实例早就占着它，后端 bind 失败后窗口仍然去连
`127.0.0.1:8787`，连到的却是别人 —— 症状是 `/api/reader/shelf` 回来一段 HTML，
冒烟只剩 `reader.ok=false`。`main.js` 现在先用 `net.createServer` 探一个空端口
（8787 → 8788 → …，`MOJI_PORT` 显式给了就不探）。
