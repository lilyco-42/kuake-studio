# kc-backup 设计说明（Goal & Design）

## Goal

给 kuake-studio 的收藏 / 点赞 / 进度做「备份到用户自己的夸克网盘」，并在配额用完时
把用户导向「下载备份 → 解密导入 → 继续观看」。本 crate 只负责**决策**（算计划），
IO 由调用方用已有 `quark` 模块执行。

## 为什么不把策略写进上传代码

上传路径会重试、会断网、会被限流；策略一旦和 IO 纠缠，失败就变成「说不清是网络问题还是
算错了」。拆成纯函数后：

- `plan()` 是 `fn(Policy, &[Item], &[CloudItem], &I18n) -> Plan`，同输入同输出，可回放、可单测；
- 失败点只剩调用方：加密失败 / 上传失败 / 落库失败，各自有明确错误；
- 前端可以拿同一份 `Plan` JSON 做「预计占用 / 会淘汰谁 / 要不要提醒」的预演。

## Rule of 4 落地

| 对象 | 字段 | 说明 |
| --- | --- | --- |
| `Item` | id / kind / content / access | 领域模型，4 字段 |
| `CloudItem` | id / content / uploaded_at / parts | 4 字段 |
| `UploadTask` | id / part / span / resume | 4 字段；文件名由 `name()` 派生 |
| `Tasks` | upload / evict / restart / unchanged | 4 字段 |
| `Usage` | before / after / keep | 3 字段 |
| `Plan` | tasks / usage / notice | 3 字段 |
| `Policy` | quota / layout / notice | 3 字段 |

函数参数：`plan(policy, items, cloud, i18n)` = 4 个；`make_room(keep, evict, used, rooming)` = 4 个，
超出的语义收进 `Rooming { pinned, target, exclude }`。控制流全部 `?` / early-return 展平。

## 配置与文案外置

- 阈值（配额、告警比例、剩余下限、分卷大小、目录名、语言）→ `backup.toml`
- 提示文案（中英双语 + 占位符）→ `messages.toml`
- 代码里没有可调参数，也没有硬编码中文；渲染缺失词条时返回键名而不是 panic。

## 零信任边界

- `ItemId`：非空、≤128 字节、不含 `/`、`\`、空白与控制字符；
- `Sha256Hex`：构造即校验 64 位小写十六进制，杜绝「随便一个字符串当摘要」；
- `Parts`：升序去重，`covers(n)` 判断前 n 卷是否连续齐全（缺一块都不算完整）；
- 配置加载后 `validate()`：配额 >0、`warn_ratio ∈ [0,1]`、`min_free ≤ quota`、chunk >0、目录非空；
- 错误类型 `ConfigError`（Io / Toml / Invalid）带具体值，直接能贴给运维。

## 配额记账口径（踩过的坑）

早期版本把「未传完的半成品」排除在占用之外，导致每轮都以为还有空间，直到网盘真满才炸。
现在：`used` = 网盘上**已占**字节（含半成品），同 id 再上传只按增量 `want - hold` 计费。
三种放不下的处理顺序：

1. 先淘汰别人的未置顶旧备份（最久未上传优先）；
2. 还不够，且自己那条是**半成品**：丢掉重来（`EvictReason::Incomplete` + `restart`）；
3. 还不行，或单项本身就超总配额：拒绝（`rejected`），由 `Notice::OverQuota` 引导去网盘下载。

## 未完成（明确列出）

- **没有真的往夸克传**：`quark::dispatch` 的 upload 要登录态 Cookie，本机没有可用账号，
  只验证到「计划 + 模拟 ack」。接真实账号后需补：加密 → 上传 → 列表 → 下载 → 解密 的端到端用例。
- **axum 路由未接**：`examples/serve_plan.rs` 是纯 std TCP 演示，正式挂到 `src/server.rs`
  前要先定「用谁的网盘、用谁的 token」的账号模型。
- **无落盘的加密上传链路**（客户端 wasm 或服务端内存流式）尚未实现，见 README「下一步」。
