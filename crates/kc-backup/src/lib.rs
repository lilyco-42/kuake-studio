//! # kc-backup — 收藏 / 点赞 / 进度的「自动备份到用户自己网盘」
//!
//! 策略引擎：只算决策，不做 IO。给定「本地有什么」「网盘上已有什么」「配额多少」，
//! 算出这一轮该上传哪些分卷、该淘汰谁、要不要提醒用户去网盘下载。
//!
//! 业务阈值与提示文案**全部外置**（`backup.toml` / `messages.toml`），
//! 代码里没有可调参数，也没有硬编码中文。
//!
//! 用法：
//! ```
//! use kc_backup::{plan, Lang, Messages, Policy};
//! let policy = Policy::from_toml_str(include_str!("../backup.toml")).expect("策略配置非法");
//! let i18n = Messages::from_toml_str(include_str!("../messages.toml"), Lang::Zh).expect("文案配置非法");
//! let out = plan(&policy, &[], &[], &i18n);
//! assert_eq!(out.usage.before, 0);
//! ```

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

// ---------------------------------------------------------------- 错误

/// 配置解析 / 校验失败。错误信息带「哪一步 + 什么值」，便于运维直接定位。
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("读取配置文件失败：{0}")]
    Io(#[from] std::io::Error),
    #[error("TOML 语法或结构错误：{0}")]
    Toml(#[from] toml::de::Error),
    #[error("配置值非法：{0}")]
    Invalid(String),
}

// ---------------------------------------------------------------- 强类型标识

/// 条目 id（网盘文件名前缀）。只接受非空、≤128 字节、不含 `/` 与空白。
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ItemId(String);

impl ItemId {
    pub fn new(raw: impl Into<String>) -> Result<Self, ConfigError> {
        let raw = raw.into();
        let bad = raw.is_empty()
            || raw.len() > 128
            || raw.contains('/')
            || raw.contains('\\')
            || raw.chars().any(|c| c.is_whitespace() || c.is_control());
        if bad {
            return Err(ConfigError::Invalid(format!("非法条目 id：{raw:?}")));
        }
        Ok(Self(raw))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ItemId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// sha256 十六进制串（64 位小写）。构造即校验，杜绝「随便一个字符串当摘要」。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Sha256Hex(String);

impl TryFrom<String> for Sha256Hex {
    type Error = ConfigError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        let ok = raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
        if !ok {
            return Err(ConfigError::Invalid(format!("sha256 必须是 64 位小写十六进制：{raw:?}")));
        }
        Ok(Self(raw))
    }
}

impl From<Sha256Hex> for String {
    fn from(v: Sha256Hex) -> Self {
        v.0
    }
}

impl Sha256Hex {
    pub fn from_hex(raw: impl Into<String>) -> Result<Self, ConfigError> {
        Self::try_from(raw.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// 网盘上已存在的分卷序号（升序去重）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Parts(Vec<u32>);

impl Parts {
    pub fn new(mut raw: Vec<u32>) -> Self {
        raw.sort_unstable();
        raw.dedup();
        Self(raw)
    }

    /// 分卷是否连续覆盖 `0..need`（缺一块都不算完整）。
    pub fn covers(&self, need: u32) -> bool {
        (0..need).all(|i| self.0.binary_search(&i).is_ok())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn as_slice(&self) -> &[u32] {
        &self.0
    }
}

// ---------------------------------------------------------------- 领域模型（Rule of 4）

/// 备份对象类别。淘汰顺序：Like → Favorite → Progress。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Favorite,
    Like,
    Progress,
}

impl Kind {
    /// 上传优先级（越大越先保）；淘汰时反向。
    fn rank(self) -> u8 {
        match self {
            Kind::Progress => 3,
            Kind::Favorite => 2,
            Kind::Like => 1,
        }
    }
}

/// 内容指纹：字节数 + 摘要。sha 相同即「内容没变」，无需重传。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Content {
    pub bytes: u64,
    pub sha256: Sha256Hex,
}

/// 访问足迹：最后访问时间与置顶（置顶永不淘汰）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Access {
    pub last_seen: i64,
    pub pinned: bool,
}

/// 本地待备份条目。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub id: ItemId,
    pub kind: Kind,
    pub content: Content,
    pub access: Access,
}

/// 网盘上已有的备份（一个 id 一条，分卷序号齐全即完整）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudItem {
    pub id: ItemId,
    pub content: Content,
    pub uploaded_at: i64,
    pub parts: Parts,
}

/// 一个分卷的写入位置。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub offset: u64,
    pub len: u64,
}

/// 上传任务：`{id}.{part:04}` 的哪一段，是否为续传。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadTask {
    pub id: ItemId,
    pub part: u32,
    pub span: Span,
    pub resume: bool,
}

impl UploadTask {
    pub fn name(&self) -> String {
        format!("{}.{:04}", self.id.as_str(), self.part)
    }
}

/// 淘汰原因（枚举而非自由字符串，前端自己做 i18n 时不会拼错）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvictReason {
    /// 内容已更新，旧备份作废
    Stale,
    /// 分卷没传完且放不下，重来更省
    Incomplete,
    /// 配额不足，按最久未访问淘汰
    Lru,
}

/// 淘汰任务。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvictTask {
    pub id: ItemId,
    pub bytes: u64,
    pub reason: EvictReason,
}

/// 本轮要做的事。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tasks {
    pub upload: Vec<UploadTask>,
    pub evict: Vec<EvictTask>,
    pub restart: Vec<ItemId>,
    pub unchanged: u32,
}

/// 用量账（`keep` = 保留在网盘上的完整备份数）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub before: u64,
    pub after: u64,
    pub keep: u32,
}

/// 给前端的提醒。`near_quota` 不打断使用；`over_quota` 引导去网盘下载。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "level", rename_all = "snake_case")]
pub enum Notice {
    NearQuota { percent: u8, message: String },
    OverQuota {
        rejected: u32,
        message: String,
        available: Vec<String>,
    },
}

/// 本轮计划。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub tasks: Tasks,
    pub usage: Usage,
    pub notice: Option<Notice>,
}

// ---------------------------------------------------------------- 配置（TOML 外置）

/// 配额与告警阈值。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Quota {
    pub bytes: u64,
    pub warn_ratio: f64,
    pub min_free_bytes: u64,
}

/// 分卷与网盘目录。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    pub chunk: u64,
    pub folder: String,
}

/// 策略配置：整个 `backup.toml`。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    pub quota: Quota,
    pub layout: Layout,
    #[serde(default)]
    pub notice: NoticeCfg,
}

/// 界面语言等非策略项。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NoticeCfg {
    #[serde(default = "default_lang")]
    pub lang: String,
}

impl Default for NoticeCfg {
    fn default() -> Self {
        Self { lang: default_lang() }
    }
}

fn default_lang() -> String {
    "zh".to_string()
}

impl Policy {
    pub fn from_toml_str(raw: &str) -> Result<Self, ConfigError> {
        let policy: Policy = toml::from_str(raw)?;
        policy.validate()?;
        Ok(policy)
    }

    pub fn load(path: impl AsRef<std::path::Path>) -> Result<Self, ConfigError> {
        Self::from_toml_str(&std::fs::read_to_string(path)?)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.quota.bytes == 0 {
            return Err(ConfigError::Invalid("quota.bytes 必须 > 0".into()));
        }
        if !(0.0..=1.0).contains(&self.quota.warn_ratio) {
            return Err(ConfigError::Invalid("quota.warn_ratio 必须在 0..=1".into()));
        }
        if self.quota.min_free_bytes > self.quota.bytes {
            return Err(ConfigError::Invalid("quota.min_free_bytes 不能超过 quota.bytes".into()));
        }
        if self.layout.chunk == 0 {
            return Err(ConfigError::Invalid("layout.chunk 必须 > 0".into()));
        }
        if self.layout.folder.trim().is_empty() {
            return Err(ConfigError::Invalid("layout.folder 不能为空".into()));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- 文案（i18n 外置）

/// 界面语言。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    Zh,
    En,
}

impl Lang {
    pub fn code(self) -> &'static str {
        match self {
            Lang::Zh => "zh",
            Lang::En => "en",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "en" | "en-us" | "en_us" => Lang::En,
            _ => Lang::Zh,
        }
    }
}

/// 一个语言的全部词条。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Messages {
    zh: BTreeMap<String, String>,
    en: BTreeMap<String, String>,
}

impl Messages {
    pub fn from_toml_str(raw: &str, lang: Lang) -> Result<I18n, ConfigError> {
        let messages: Messages = toml::from_str(raw)?;
        if messages.table(lang).is_empty() {
            return Err(ConfigError::Invalid(format!("messages.toml 缺少语言表 [{}]", lang.code())));
        }
        Ok(I18n { messages, lang })
    }

    fn table(&self, lang: Lang) -> &BTreeMap<String, String> {
        match lang {
            Lang::Zh => &self.zh,
            Lang::En => &self.en,
        }
    }
}

/// 词条渲染器：`{name}` 占位符替换，缺词条时返回键名（不 panic）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct I18n {
    messages: Messages,
    lang: Lang,
}

impl I18n {
    pub fn new(messages: Messages, lang: Lang) -> Self {
        Self { messages, lang }
    }

    pub fn lang(&self) -> Lang {
        self.lang
    }

    pub fn render(&self, key: &str, vars: &[(&str, &str)]) -> String {
        let Some(tpl) = self.messages.table(self.lang).get(key).or_else(|| self.messages.zh.get(key)) else {
            return key.to_string();
        };
        vars.iter().fold(tpl.clone(), |acc, (k, v)| {
            acc.replace(&format!("{{{k}}}"), v)
        })
    }
}

// ---------------------------------------------------------------- 工具

/// 字节数 → 人类可读（1 MiB 起用 MiB）。
pub fn human(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// 按分卷大小算需要多少卷；空内容也算 1 卷（容器头部要传）。
pub fn parts_of(bytes: u64, chunk: u64) -> u32 {
    if bytes == 0 {
        return 1;
    }
    bytes.div_ceil(chunk.max(1)).min(u32::MAX as u64) as u32
}

fn is_complete(cloud: &CloudItem, item: &Item, chunk: u64) -> bool {
    cloud.content.sha256 == item.content.sha256
        && cloud.parts.covers(parts_of(item.content.bytes, chunk))
}

// ---------------------------------------------------------------- 核心：plan

/// 计算本轮备份计划。纯函数：同样的输入永远同样的输出，好测、好回放。
///
/// 配额记账口径：`used` = 网盘上**已占**的字节（含未传完的半成品），
/// 因此同一 id 再上传时只按增量 `want - hold` 计算，不会双重扣费。
pub fn plan(policy: &Policy, items: &[Item], cloud: &[CloudItem], i18n: &I18n) -> Plan {
    let chunk = policy.layout.chunk;
    let quota = policy.quota.bytes;
    let pinned: HashSet<ItemId> = items.iter().filter(|i| i.access.pinned).map(|i| i.id.clone()).collect();
    let local: HashMap<&ItemId, &Item> = items.iter().map(|i| (&i.id, i)).collect();

    // ① 网盘现状：内容变了的作废，其余全部计入占用（无本地对应的也占空间）
    let mut keep: HashMap<ItemId, CloudItem> = HashMap::with_capacity(cloud.len());
    let mut evict: Vec<EvictTask> = Vec::new();
    let mut unchanged = 0u32;
    for c in cloud {
        match local.get(&c.id) {
            Some(it) if c.content.sha256 != it.content.sha256 => {
                evict.push(EvictTask { id: c.id.clone(), bytes: c.content.bytes, reason: EvictReason::Stale });
            }
            Some(it) if is_complete(c, it, chunk) => {
                keep.insert(c.id.clone(), c.clone());
                unchanged += 1;
            }
            _ => {
                keep.insert(c.id.clone(), c.clone());
            }
        }
    }

    let before: u64 = cloud.iter().map(|c| c.content.bytes).sum();
    let mut used: u64 = keep.values().map(|c| c.content.bytes).sum();

    // ② 待办：本地有、网盘上没有完整同版本
    let mut todo: Vec<&Item> = items
        .iter()
        .filter(|i| !keep.get(&i.id).is_some_and(|c| is_complete(c, i, chunk)))
        .collect();
    todo.sort_by(|a, b| {
        b.kind
            .rank()
            .cmp(&a.kind.rank())
            .then(b.access.last_seen.cmp(&a.access.last_seen))
    });

    let mut upload: Vec<UploadTask> = Vec::new();
    let mut restart: Vec<ItemId> = Vec::new();
    let mut rejected: u32 = 0;

    for item in &todo {
        let want = item.content.bytes;
        let hold = keep.get(&item.id).map(|c| c.content.bytes).unwrap_or(0);

        // 单项就超过总配额：无论怎么腾都放不下，直接拒并清掉半成品
        if want > quota {
            if let Some(p) = keep.remove(&item.id) {
                used = used.saturating_sub(p.content.bytes);
                evict.push(EvictTask { id: item.id.clone(), bytes: p.content.bytes, reason: EvictReason::Incomplete });
                restart.push(item.id.clone());
            }
            rejected += 1;
            continue;
        }
        // 需要把已占空间压到 target 以内：used <= target 时「持有 + 增量」才放得下
        let target = quota.saturating_sub(want.saturating_sub(hold));

        if used > target {
            let rooming = Rooming { pinned: &pinned, target, exclude: &item.id };
            if !make_room(&mut keep, &mut evict, &mut used, rooming) {
                // 自己那条半成品占着位置又补不完：丢掉重来，比一直卡着强
                let partial = keep.get(&item.id).filter(|c| !is_complete(c, item, chunk)).cloned();
                match partial {
                    Some(p) => {
                        used = used.saturating_sub(p.content.bytes);
                        keep.remove(&item.id);
                        evict.push(EvictTask { id: item.id.clone(), bytes: p.content.bytes, reason: EvictReason::Incomplete });
                        restart.push(item.id.clone());
                        if used + want > quota {
                            rejected += 1;
                            continue;
                        }
                        used += want;
                    }
                    None => {
                        rejected += 1;
                        continue;
                    }
                }
            } else {
                used = used.saturating_sub(hold) + want;
            }
        } else {
            used = used.saturating_sub(hold) + want;
        }

        let have = if restart.iter().any(|id| id == &item.id) {
            Parts::default()
        } else {
            keep.get(&item.id).map(|c| c.parts.clone()).unwrap_or_default()
        };
        upload.extend(missing_parts(item, &have, chunk));
    }

    let notice = build_notice(policy, i18n, used, rejected, &keep, &mut evict);

    Plan {
        tasks: Tasks { upload, evict, restart, unchanged },
        usage: Usage { before, after: used, keep: keep.len() as u32 },
        notice,
    }
}

/// 缺哪几卷就补哪几卷（已有的跳过，续传标记按「网盘上已有任意卷」判断）。
fn missing_parts(item: &Item, have: &Parts, chunk: u64) -> Vec<UploadTask> {
    let want = item.content.bytes;
    let needed = parts_of(want, chunk);
    (0..needed)
        .filter(|part| !have.as_slice().contains(part))
        .map(|part| {
            let offset = part as u64 * chunk;
            UploadTask {
                id: item.id.clone(),
                part,
                span: Span { offset, len: want.saturating_sub(offset).min(chunk) },
                resume: !have.is_empty(),
            }
        })
        .collect()
}

/// 腾空间参数：把 `used` 压到 `target` 以内，谁不能动、这次不算谁。
pub struct Rooming<'a> {
    pub pinned: &'a HashSet<ItemId>,
    pub target: u64,
    pub exclude: &'a ItemId,
}

/// 淘汰未置顶的旧备份，直到 `used <= target`；返回是否腾够。
fn make_room(
    keep: &mut HashMap<ItemId, CloudItem>,
    evict: &mut Vec<EvictTask>,
    used: &mut u64,
    room: Rooming<'_>,
) -> bool {
    let mut victims: Vec<(ItemId, u64, i64)> = keep
        .values()
        .filter(|c| c.id != *room.exclude && !room.pinned.contains(&c.id))
        .map(|c| (c.id.clone(), c.content.bytes, c.uploaded_at))
        .collect();
    victims.sort_by(|a, b| a.2.cmp(&b.2));

    for (id, bytes, _) in victims {
        if *used <= room.target {
            break;
        }
        *used = used.saturating_sub(bytes);
        evict.push(EvictTask { id: id.clone(), bytes, reason: EvictReason::Lru });
        keep.remove(&id);
    }
    *used <= room.target
}

/// 组装提醒：有拒绝项时优先报满仓，否则按阈值报接近上限。
fn build_notice(
    policy: &Policy,
    i18n: &I18n,
    used: u64,
    rejected: u32,
    keep: &HashMap<ItemId, CloudItem>,
    evict: &mut Vec<EvictTask>,
) -> Option<Notice> {
    let quota = policy.quota.bytes;
    let folder = policy.layout.folder.as_str();
    let used_h = human(used);
    let quota_h = human(quota);
    let vars = [("used", used_h.as_str()), ("quota", quota_h.as_str()), ("folder", folder)];

    if rejected > 0 {
        let mut message = i18n.render("over_quota", &vars).replace("{rejected}", &rejected.to_string());
        message.push_str(&i18n.render("over_quota_single_too_big", &[]));
        let mut available: Vec<String> = keep
            .values()
            .map(|c| format!("{} ({} , {} 卷)", c.id, human(c.content.bytes), c.parts.len()))
            .collect();
        available.sort();
        return Some(Notice::OverQuota { rejected, message, available });
    }

    let ratio = used as f64 / quota as f64;
    let tight = ratio >= policy.quota.warn_ratio || quota.saturating_sub(used) < policy.quota.min_free_bytes;
    if !tight {
        return None;
    }
    let percent = (ratio * 100.0).round().clamp(0.0, 100.0) as u8;
    let message = i18n.render("near_quota", &[("percent", &percent.to_string()), ("used", vars[0].1), ("quota", vars[1].1), ("folder", folder)]);
    evict.shrink_to_fit();
    Some(Notice::NearQuota { percent, message })
}

/// 续传提示：告诉用户该下载哪几卷、共多大，才能继续观看。
pub fn resume_hint(item: &Item, cloud_id: &ItemId, chunk: u64, i18n: &I18n) -> String {
    let need = parts_of(item.content.bytes, chunk);
    let list: Vec<String> = (0..need).map(|p| format!("{}.{:04}", cloud_id.as_str(), p)).collect();
    i18n.render(
        "resume_hint",
        &[("title", item.id.as_str()), ("size", &human(item.content.bytes)), ("parts", &list.join(", "))],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> Policy {
        Policy::from_toml_str(include_str!("../backup.toml")).expect("backup.toml 必须可解析")
    }

    fn i18n(lang: Lang) -> I18n {
        Messages::from_toml_str(include_str!("../messages.toml"), lang).expect("messages.toml 必须可解析")
    }

    fn sha(tag: char) -> Sha256Hex {
        Sha256Hex::from_hex(tag.to_string().repeat(64)).expect("合法 sha")
    }

    fn item(id: &str, kind: Kind, bytes: u64, tag: char, last_seen: i64, pinned: bool) -> Item {
        Item {
            id: ItemId::new(id).expect("合法 id"),
            kind,
            content: Content { bytes, sha256: sha(tag) },
            access: Access { last_seen, pinned },
        }
    }

    fn cloud(id: &str, bytes: u64, tag: char, uploaded_at: i64, parts: Vec<u32>) -> CloudItem {
        CloudItem {
            id: ItemId::new(id).expect("合法 id"),
            content: Content { bytes, sha256: sha(tag) },
            uploaded_at,
            parts: Parts::new(parts),
        }
    }

    const CHUNK: u64 = 1024 * 1024;

    #[test]
    fn config_rejects_bad_values() {
        assert!(Policy::from_toml_str("[quota]\nbytes=0\nwarn_ratio=0.5\nmin_free_bytes=0\n[layout]\nchunk=1\nfolder='x'\n").is_err());
        assert!(Sha256Hex::from_hex("zz").is_err());
        assert!(ItemId::new("a/b").is_err());
    }

    #[test]
    fn first_upload_slices_into_parts() {
        let p = policy();
        let it = item("fav:onepiece", Kind::Favorite, CHUNK * 2 + 10, 'a', 100, false);
        let out = plan(&p, &[it], &[], &i18n(Lang::Zh));
        assert_eq!(out.tasks.upload.len(), 3);
        assert_eq!(out.tasks.upload[2].span.len, 10);
        assert_eq!(out.tasks.upload[1].span.offset, CHUNK);
        assert!(out.tasks.upload.iter().all(|t| !t.resume));
        assert_eq!(out.tasks.upload[0].name(), "fav:onepiece.0000");
    }

    #[test]
    fn resumes_only_missing_parts() {
        let p = policy();
        let it = item("fav:a", Kind::Favorite, CHUNK * 3, 'a', 1, false);
        let c = cloud("fav:a", CHUNK * 3, 'a', 10, vec![0, 2]);
        let out = plan(&p, &[it], &[c], &i18n(Lang::Zh));
        let parts: Vec<u32> = out.tasks.upload.iter().map(|t| t.part).collect();
        assert_eq!(parts, vec![1]);
        assert!(out.tasks.upload[0].resume);
        assert!(out.tasks.evict.is_empty());
    }

    #[test]
    fn same_sha_is_skipped() {
        let p = policy();
        let it = item("like:x", Kind::Like, CHUNK, 'b', 1, false);
        let c = cloud("like:x", CHUNK, 'b', 5, vec![0]);
        let out = plan(&p, &[it], &[c], &i18n(Lang::Zh));
        assert!(out.tasks.upload.is_empty());
        assert_eq!(out.tasks.unchanged, 1);
        assert_eq!(out.usage.keep, 1);
    }

    #[test]
    fn rejected_partial_is_dropped_to_free_space() {
        let p = policy();
        let mut pol = p.clone();
        pol.quota.bytes = CHUNK * 2;
        pol.quota.min_free_bytes = 0;
        let it = item("fav:big", Kind::Favorite, CHUNK * 3, 'c', 1, false);
        let c = cloud("fav:big", CHUNK * 2, 'c', 100, vec![0]);
        let out = plan(&pol, &[it], &[c], &i18n(Lang::Zh));
        assert_eq!(out.tasks.restart.len(), 1, "半成品占位又补不完，必须丢掉重来");
        assert_eq!(out.tasks.evict[0].reason, EvictReason::Incomplete);
        assert!(out.tasks.upload.is_empty(), "整体都放不下时不该产生上传任务");
    }

    #[test]
    fn evicts_oldest_kept_before_rejecting() {
        let p = policy();
        let it = item("fav:new", Kind::Favorite, 2, 'd', 1, false);
        // 一个旧备份几乎占满配额
        let old = cloud("like:old", 1, 'e', 1, vec![0]);
        let mut pol = p.clone();
        pol.quota.bytes = 2;
        pol.quota.min_free_bytes = 0;
        pol.quota.warn_ratio = 1.0;
        let out = plan(&pol, &[it], &[old], &i18n(Lang::Zh));
        assert_eq!(out.tasks.evict.len(), 1, "evict={:?} upload={:?}", out.tasks.evict, out.tasks.upload);
        assert_eq!(out.tasks.evict[0].reason, EvictReason::Lru);
        assert_eq!(out.tasks.upload.len(), 1);
    }

    #[test]
    fn over_quota_reports_download_hint() {
        let p = policy();
        let mut pol = p.clone();
        pol.quota.bytes = 10;
        pol.quota.min_free_bytes = 0;
        let it = item("fav:too-big", Kind::Favorite, 100, 'f', 1, false);
        let out = plan(&pol, &[it], &[], &i18n(Lang::Zh));
        assert!(out.tasks.upload.is_empty());
        match out.notice {
            Some(Notice::OverQuota { rejected, message, .. }) => {
                assert_eq!(rejected, 1);
                assert!(message.contains("下载后继续观看"), "文案必须来自 messages.toml：{message}");
            }
            other => panic!("应为 OverQuota，实际 {other:?}"),
        }
    }

    #[test]
    fn warn_ratio_triggers_near_quota() {
        let p = policy();
        let mut pol = p.clone();
        pol.quota.bytes = 100;
        pol.quota.min_free_bytes = 0;
        pol.quota.warn_ratio = 0.85;
        let c = cloud("fav:x", 90, 'a', 1, vec![0]);
        let out = plan(&pol, &[], &[c], &i18n(Lang::Zh));
        assert!(matches!(out.notice, Some(Notice::NearQuota { percent: 90, .. })));
    }

    #[test]
    fn english_messages_render() {
        let i = i18n(Lang::En);
        let text = i.render("near_quota", &[("percent", "90"), ("used", "90 MiB"), ("quota", "100 MiB"), ("folder", "f")]);
        assert!(text.starts_with("Backup storage is 90% used"));
    }

    #[test]
    fn resume_hint_lists_parts() {
        let it = item("progress:onepiece-1044", Kind::Progress, CHUNK * 2, 'a', 1, false);
        let text = resume_hint(&it, &it.id, CHUNK, &i18n(Lang::Zh));
        assert!(text.contains("progress:onepiece-1044.0001"));
        assert!(text.contains("2.0 MiB"));
    }

    #[test]
    fn empty_small_and_partial_edge_cases() {
        let p = policy();
        assert_eq!(parts_of(0, CHUNK), 1);
        assert_eq!(parts_of(1, CHUNK), 1);
        assert_eq!(parts_of(CHUNK, CHUNK), 1);
        assert_eq!(parts_of(CHUNK + 1, CHUNK), 2);
        let out = plan(&p, &[], &[], &i18n(Lang::Zh));
        assert_eq!(out.usage, Usage { before: 0, after: 0, keep: 0 });
        assert!(out.notice.is_none());
    }
}
