# kc-backup — 收藏/点赞/进度的「自动备份到用户自己网盘」

一句话：**用户的收藏、点赞、阅读进度，自动加密传进他自己的网盘；配额满了就先保最近的，
再满就让前端提示「去网盘下载后继续观看」。**

这个 crate 只做**决策**，不做 IO：给它「本地有什么」「网盘上已有什么」「配额多少」，
它算出这一轮该上传哪些分卷、该淘汰谁、要不要弹提醒。上传由调用方（kuake-studio 桌面端
或 web 后端）用已有的 `quark` 模块执行 —— 逻辑可单测、可复现，网络错误不会混进策略里。

## 为什么这么设计

| 需求 | 做法 |
| --- | --- |
| 不占自家服务器空间 | 存进**用户自己的**夸克网盘（`kuake-studio-backup/` 目录），我们只存元数据 |
| 用户隐私 | 内容用 KCS1 加密（`kcrypt-wasm` 同源实现），网盘里只有密文 |
| 断点续传 | 1 MiB 分卷，网盘上 `{id}.0000`、`{id}.0001`…；中断后只补缺的分卷 |
| 不重复占空间 | 按 sha256 去重；内容没变、分卷齐全就不重传 |
| 限额后还能看 | 返回 `OverQuota` 提醒 + 可用条目清单；前端给「去网盘下载 → 导入 → 继续观看」 |
| 别把用户数据删光 | 置顶项永不淘汰；淘汰顺序 Like → Favorite → Progress，同类按最久未访问 |

## 状态机

```
              ┌──────────── 内容未变且分卷齐全 ─────────────┐
              │                                            ↓
  本地有项 ──► 需要上传 ──► 配额够？──是──► 生成分卷任务（含 resume）──► 上传/ack
                    │           │
                    │           └─否──► 按 LRU 淘汰未置顶项 ──► 够了吗？──是──► 同上
                    │                                            │
                    └────────────────────────────────────────────┴─否──► reject
                                                                          ↓
                                            Notice::OverQuota（下载后继续观看）
```

接近上限（≥85% 或剩余 < 64 MiB）先给一次 `NearQuota`，不打断用户。

## HTTP 契约（给 web 后端用）

演示服务已可跑：`cargo run --release --example serve_plan`（`PORT=18788`）

```bash
curl -s localhost:18788/api/backup/plan | jq .
curl -s -X POST localhost:18788/api/backup/ack -d '{"id":"fav:chainsaw-002","part":20}'
```

`GET /api/backup/plan` 返回（真实运行输出）：

```json
{
  "upload": [
    {"id":"progress:onepiece-1044","part":0,"offset":0,"len":4096,
     "name":"progress:onepiece-1044.0000","resume":false}
  ],
  "evict": [{"id":"fav:chainsaw-002","bytes":314572800,
             "reason":"分卷未传完且放不下，重新开始更省空间"}],
  "keep": 2,
  "used_before": 503316480,
  "used_after": 188747776,
  "unchanged": 1,
  "restart_from_scratch": [],
  "notice": {
    "level": "over_quota",
    "used": 188747776,
    "quota": 209715200,
    "needed": 314572800,
    "message": "备份空间已满（已用 180.0 MiB，上限 200.0 MiB），本轮有 1 项没能备份。已在网盘「kuake-studio-backup」里的内容可下载后继续观看；想全量备份请清理旧备份或提高上限。 超出上限的单项目前无法备份。",
    "action_url": "",
    "available": ["fav:onepiece-1044 (180.0 MiB, 180 卷)"]
  }
}
```

`ack` 每成功传完一个分卷调一次，落库即可；下次 `plan` 自动只补缺的。

## 接进 kuake-studio（四步，不需要改策略层）

1. **取数据**：本地库读收藏/点赞/进度 → `Vec<Item>`（`id` 用稳定 id，进度用 `progress:<file>`）。
2. **列网盘**：`quark` 的 `list` 动作读 `kuake-studio-backup/`，把 `{id}.{part}` 归并成 `Vec<CloudItem>`
   （`parts` 就是已有的分卷序号，`sha256` 从 `{id}.meta` 里读）。
3. **算计划**：`plan(&policy, &items, &cloud, now)`。
4. **执行**：按 `upload` 队列逐块上传（每块先 `kcrypt` 加密该分卷），成功一个 `ack` 一个；
   `evict` 里的走 `quark` 的 `delete`；`notice` 直接塞进 `/api/boot` 的返回给前端弹条。

配额来源建议：`policy.quota_bytes` = min(我们给的免费额度, 用户网盘真实剩余)，每轮刷新一次。

## 测试现状

```
$ cargo test
running 8 tests ... test result: ok. 8 passed
```

覆盖：首次分卷切分、断点续传只补缺块、sha 相同跳过、LRU 淘汰（Like 先于 Progress）、
置顶项不淘汰、超配额提醒文案、85% 预警、恢复提示分卷清单。

## 还没做的（说清楚，别当成已完成）

- **没有真的往夸克传**：`quark::dispatch` 的 `upload` 需要登录态 Cookie，本地没有可用账号，
  所以只验证到「计划 + 模拟 ack」这一层。接真实账号后要补一条端到端用例（加密→上传→列表→下载→解密）。
- web 后端只给了最小 HTTP 演示（`examples/serve_plan.rs`，纯 std TCP），
  接进 `src/server.rs` 的 axum 路由还没做，因为要先定「谁的网盘、用谁的 token」这套账号模型。
