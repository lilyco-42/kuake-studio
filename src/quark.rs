//! 自研夸克网盘 API 后端（不依赖本机 kuake CLI 子进程）。
//!
//! 这里只实现 kuake-studio 的网盘命令所覆盖的官方 HTTP 接口：
//! 账号 / 列表 / 详情 / 增删改 / 分享 / 上传 / 下载 / 转存 / 全盘搜索 / 回收站。
//! 返回值逐字复刻 kuake CLI 的 JSON 信封 {success,code,message,data}，
//! 因此 src/apps.rs、前端、SSE、MCP、--schema 全都不需要改动。
//!
//! 请求/响应形状来自公开接口实测（/tmp/quark-research/proto*.mjs），
//! 仅对照 AGPL 的 kuake_cli 源码做**语义**核对，未复制其任何代码。

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use lilyco::__core::{AppError, Context, LogLevel};
use md5::{Digest as _, Md5};
use reqwest::blocking::{Client, Response};
use reqwest::Url;
use serde_json::{json, Value};
use sha1::Sha1;

const PAN: &str = "https://pan.quark.cn";
const DRIVE: &str = "https://drive-pc.quark.cn";
const DRIVE_H: &str = "https://drive-h.quark.cn";
const FILE_SORT: &str = "/1/clouddrive/file/sort";
const FILE_DOWNLOAD: &str = "/1/clouddrive/file/download";
const UA_PC: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";
const UA_DL: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";
const DESKTOP_DRIVE_VERSION: &str = "2.5.56";
const UA_OSS: &str = "aliyun-sdk-js/1.0.0 Chrome 145.0.0.0 on Windows 10 64-bit";
const PART_SIZE: usize = 4 * 1024 * 1024;
/// 下载直链是临时签名：签名链接偶发 412/403，重新申请一条再试通常即成功。
/// 412 的冷却窗口在 10 秒量级（退避 1.5s → 3s → 6s）；403 auth expired 实测
/// 可能是短时间重复下载触发，冷却更久（退避 3s → 6s → 12s），共 4 次尝试。
const DOWNLOAD_RETRIES: u32 = 4;
const DOWNLOAD_RETRY_BASE_MS: u64 = 1500;
const DOWNLOAD_AUTH_RETRY_BASE_MS: u64 = 3000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn http_date() -> String {
    httpdate::fmt_http_date(SystemTime::now())
}

fn b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn env_trim(key: &str) -> Option<String> {
    let v = std::env::var(key).ok()?;
    let v = v.trim();
    let v = v
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| v.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
        .unwrap_or(v);
    (!v.is_empty()).then(|| v.to_string())
}

/// 登录凭据：优先 KUAKE_COOKIE；否则用 KUAKE_PUS + KUAKE_PUUS 拼最小可用串。
fn cookie() -> Result<String, AppError> {
    if let Some(c) = env_trim("KUAKE_COOKIE") {
        return Ok(c);
    }
    let pus = env_trim("KUAKE_PUS");
    let puus = env_trim("KUAKE_PUUS");
    if pus.is_some() || puus.is_some() {
        let mut parts = Vec::new();
        if let Some(v) = pus {
            parts.push(format!("__pus={v}"));
        }
        if let Some(v) = puus {
            parts.push(format!("__puus={v}"));
        }
        let joined = parts.join("; ");
        // 把裸值也补成 cookie 对（环境变量可能直接给值而不是 k=v）
        let joined = joined
            .replace("__pus=__pus=", "__pus=")
            .replace("__puus=__puus=", "__puus=");
        return Ok(joined);
    }
    Err(AppError::Runtime(
        "未找到夸克登录凭据。请运行 node tools/dump-cookies.mjs --write-env 刷新 cookie，\n或设置 KUAKE_COOKIE（或 KUAKE_PUS + KUAKE_PUUS）后重启客户端。".into(),
    ))
}

/// 解析单条 Set-Cookie 的「name=value」（忽略 Path/Expires/Max-Age 等属性）。
fn parse_set_cookie(line: &str) -> Option<(String, String)> {
    let pair = line.split(';').next()?.trim();
    let (name, value) = pair.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Some((name.to_string(), value.trim().to_string()))
}

/// 把 Set-Cookie 的更新合并进现有 cookie 串：同名覆盖、新名追加、空值删除。
fn merge_cookie(base: &str, updates: &[(String, String)]) -> String {
    let mut parts: Vec<(String, String)> = base
        .split(';')
        .filter_map(|p| p.trim().split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .filter(|(k, _)| !k.is_empty())
        .collect();
    for (name, value) in updates {
        if value.is_empty() {
            parts.retain(|(k, _)| k != name);
        } else if let Some(slot) = parts.iter_mut().find(|(k, _)| k == name) {
            slot.1 = value.clone();
        } else {
            parts.push((name.clone(), value.clone()));
        }
    }
    parts
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 把最新 cookie 写回 ~/.config/kuake/.env（失败不影响本次请求）。
fn persist_cookie_env(cookie: &str) {
    let Some(home) = crate::paths::home_dir() else {
        return;
    };
    let path = home.join(".config/kuake/.env");
    if path.exists() {
        let _ = crate::login::write_env(&path, cookie);
    }
}

fn ok(message: &str, data: Value) -> Value {
    json!({ "success": true, "code": "OK", "message": message, "data": data })
}

fn err(msg: impl Into<String>) -> AppError {
    AppError::Runtime(msg.into())
}

/// 按字节上限安全截断：绝不在 UTF-8 字符中间下刀（中文报文按字节 400 硬切会 panic）。
fn clip_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn response_json(response: Response) -> Result<Value, AppError> {
    let text = response
        .text()
        .map_err(|e| err(format!("读取响应失败：{e}")))?;
    serde_json::from_str(&text).map_err(|_| {
        err(format!(
            "响应不是 JSON（前 400 字）：{}",
            clip_utf8(&text, 400)
        ))
    })
}

/// 下载直链是夸克临时签名的：偶发 412（CDN 前置条件未命中）、403（登录态被拒/风控）、
/// 429/5xx 都很常见，隔一会儿重新申请一条直链再试通常就能成功。
fn retryable_download_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 403 | 408 | 412 | 425 | 429) || status.is_server_error()
}

/// 响应体是否属于「登录态被拒」：夸克对短时间重复下载也用 auth expired 这个口径。
fn download_auth_expired(body: &str) -> bool {
    body.contains("auth expired")
        || body.contains("RequestDeniedByCallback")
        || body.contains("require login")
}

/// 下一次重试前该等多久（毫秒）；None 表示不再重试。
/// 412/429/5xx 走指数退避覆盖 CDN 冷却窗口；403 只在 auth expired 时走更长的退避，
/// 其它 403（防盗链等）快速失败。
fn download_retry_delay_ms(attempt: u32, status: reqwest::StatusCode, body: &str) -> Option<u64> {
    if attempt >= DOWNLOAD_RETRIES {
        return None;
    }
    if status == reqwest::StatusCode::FORBIDDEN {
        return download_auth_expired(body)
            .then(|| DOWNLOAD_AUTH_RETRY_BASE_MS << attempt.saturating_sub(1));
    }
    retryable_download_status(status).then(|| DOWNLOAD_RETRY_BASE_MS << attempt.saturating_sub(1))
}

/// OSS 下载链路的 403 是 callback 校验登录态；cookie 过期时回的是一大坨 XML。
/// 折叠成用户能照做的提示——账号页扫码登录会 set_var 热更新凭据，无需重启即可重试。
fn download_http_error(status: reqwest::StatusCode, body: &str) -> AppError {
    if download_auth_expired(body) {
        return err(format!(
            "下载失败：夸克拒绝了这个下载请求（HTTP {status}）。夸克对短时间重复下载也会报登录态过期，客户端已自动重试仍失败。请稍等 30 秒再试；若一直失败，请在「账号」页重新扫码登录（无需重启）。"
        ));
    }
    if status == reqwest::StatusCode::PRECONDITION_FAILED {
        return err(
            "下载失败：夸克下载链路暂时拒绝了该请求（HTTP 412 Precondition Failed），自动重试后仍未成功。请稍后再试；若反复出现，请在「账号」页重新扫码登录后重试下载。"
                .to_string(),
        );
    }
    err(format!(
        "download failed: status {status}, body: {}",
        clip_utf8(body, 400)
    ))
}

fn as_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn as_i64(v: &Value) -> i64 {
    match v {
        Value::Number(n) => n
            .as_i64()
            .unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Value::String(s) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

fn as_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => Some(n.as_i64().unwrap_or(0) != 0),
        _ => None,
    }
}

/// 夸克返回的两种业务形状都检查：{success,code} 与 {status,code,message}。
fn ensure(v: &Value, what: &str) -> Result<(), AppError> {
    if v.get("success").and_then(Value::as_bool) == Some(false) {
        return Err(err(format!(
            "{what} 失败：{} [{}]",
            as_str(v.get("message").unwrap_or(&Value::Null)),
            as_str(v.get("code").unwrap_or(&Value::Null))
        )));
    }
    let code = v.get("code").unwrap_or(&Value::Null);
    let bad = match code {
        Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
        Value::String(s) => !s.is_empty() && s != "OK",
        _ => false,
    };
    if bad {
        return Err(err(format!(
            "{what} 失败：{} [{}]",
            as_str(v.get("message").unwrap_or(&Value::Null)),
            as_str(code)
        )));
    }
    if let Some(st) = v.get("status").and_then(Value::as_i64) {
        if st != 200 && st != 0 {
            return Err(err(format!(
                "{what} 失败：HTTP 状态 {st}，{}",
                as_str(v.get("message").unwrap_or(&Value::Null))
            )));
        }
    }
    Ok(())
}

fn data_of(v: &Value) -> Result<Value, AppError> {
    Ok(v.get("data").cloned().unwrap_or(Value::Null))
}

/// 一个网盘条目（list 与 info 共用）
#[derive(Clone, Debug)]
struct Entry {
    fid: String,
    name: String,
    path: String,
    size: i64,
    dir: bool,
    created_at: i64,
    updated_at: i64,
}

impl Entry {
    fn root() -> Self {
        Entry {
            fid: "0".into(),
            name: String::new(),
            path: "/".into(),
            size: 0,
            dir: true,
            created_at: 0,
            updated_at: 0,
        }
    }
    fn to_list_item(&self) -> Value {
        let ctime = self.created_at / 1000;
        let mtime = self.updated_at / 1000;
        json!({
            "fid": self.fid,
            "file_name": self.name,
            "path": self.path,
            "size": self.size,
            "ctime": ctime,
            "mtime": mtime,
            "dir": self.dir,
            "download_url": "",
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
    fn to_info_item(&self) -> Value {
        json!({
            "fid": self.fid,
            "file_name": self.name,
            "path": self.path,
            "size": self.size,
            "ctime": self.created_at / 1000,
            "mtime": self.updated_at / 1000,
            "dir": self.dir,
            "download_url": "",
        })
    }
}

/// 官方接口的文件名会做 HTML 转义 + URL 编码，还原成用户看到的名字。
fn decode_name(s: &str) -> String {
    let mut t = s
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ");
    let bytes = t.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(a), Some(b)) = (h(bytes[i + 1]), h(bytes[i + 2])) {
                out.push(a * 16 + b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    if let Ok(s) = String::from_utf8(out) {
        t = s;
    }
    t
}

fn normalize_path(p: &str) -> String {
    let mut s = p.trim().replace('\\', "/");
    while s.contains("//") {
        s = s.replace("//", "/");
    }
    if s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    if s.is_empty() {
        s = "/".into();
    }
    s
}

fn is_root(p: &str) -> bool {
    matches!(p, "/" | "" | "." | "0")
}

fn path_join(base: &str, name: &str) -> String {
    if base == "/" || base.is_empty() {
        format!("/{name}")
    } else {
        format!("{base}/{name}")
    }
}

struct Api {
    http: Client,
    long: Client,
    /// 夸克会通过 `Set-Cookie` 轮换 `__puus`（下载 CDN 的 callback 校验需要它），
    /// 所以 cookie 必须是运行期可更新的。
    cookie: std::sync::Mutex<String>,
}

impl Api {
    fn new() -> Result<Self, AppError> {
        let cookie = cookie()?;
        let http = Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(UA_PC)
            .build()
            .map_err(|e| err(format!("构建 HTTP 客户端失败：{e}")))?;
        let long = Client::builder()
            .timeout(Duration::from_secs(7200))
            .user_agent(UA_DL)
            .build()
            .map_err(|e| err(format!("构建 HTTP 客户端失败：{e}")))?;
        Ok(Api {
            http,
            long,
            cookie: std::sync::Mutex::new(cookie),
        })
    }

    fn url(base: &str, ep: &str, extra: &[(&str, String)]) -> Result<Url, AppError> {
        let mut u =
            Url::parse(&format!("{base}{ep}")).map_err(|e| err(format!("URL 无效：{e}")))?;
        {
            let mut q = u.query_pairs_mut();
            q.append_pair("pr", "ucpro");
            q.append_pair("fr", "pc");
            q.append_pair("uc_param_str", "");
            for (k, v) in extra {
                q.append_pair(k, v);
            }
        }
        Ok(u)
    }

    fn send(
        &self,
        method: &str,
        url: Url,
        body: Option<&Value>,
        user_agent: Option<&str>,
    ) -> Result<Response, AppError> {
        let mut req = self
            .http
            .request(
                method
                    .parse::<reqwest::Method>()
                    .map_err(|_| err("HTTP 方法无效"))?,
                url,
            )
            .header("Cookie", self.cookie_value())
            .header("Accept", "application/json, text/plain, */*")
            .header("Accept-Language", "zh-CN,zh;q=0.9")
            .header("Cache-Control", "no-cache")
            .header("Pragma", "no-cache")
            .header("Priority", "u=1, i")
            .header("Referer", "https://pan.quark.cn/list")
            .header("Origin", "https://pan.quark.cn");
        if let Some(user_agent) = user_agent {
            req = req.header(reqwest::header::USER_AGENT, user_agent);
        }
        if let Some(b) = body {
            req = req
                .header("Content-Type", "application/json")
                .body(serde_json::to_vec(b)?);
        }
        let resp = req.send().map_err(|e| err(format!("网络请求失败：{e}")))?;
        // 夸克在 /file/sort、/config 等响应里轮换 __puus；不吸收就会让直链下载
        // 的 CDN callback 报 `require login [auth miss]`（403）。
        self.absorb_set_cookie(resp.headers());
        Ok(resp)
    }

    fn cookie_value(&self) -> String {
        self.cookie.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn absorb_set_cookie(&self, headers: &reqwest::header::HeaderMap) {
        let mut updates = Vec::new();
        for raw in headers.get_all(reqwest::header::SET_COOKIE) {
            let Ok(line) = raw.to_str() else { continue };
            if let Some(pair) = parse_set_cookie(line) {
                updates.push(pair);
            }
        }
        if updates.is_empty() {
            return;
        }
        let Ok(mut guard) = self.cookie.lock() else {
            return;
        };
        let known: Vec<String> = guard
            .split(';')
            .filter_map(|p| p.trim().split_once('='))
            .map(|(k, _)| k.trim().to_string())
            .collect();
        let added = updates
            .iter()
            .any(|(k, v)| !v.is_empty() && !known.iter().any(|x| x == k));
        let merged = merge_cookie(&guard, &updates);
        if merged == *guard {
            return;
        }
        *guard = merged.clone();
        std::env::set_var("KUAKE_COOKIE", &merged);
        // 只有出现新字段（典型是首次拿到 __puus）才写盘，避免每次 API 响应都刷 .env。
        if added {
            persist_cookie_env(&merged);
        }
    }

    /// 普通 API：返回整个响应 JSON（已检查业务码）。
    fn api(
        &self,
        method: &str,
        base: &str,
        ep: &str,
        extra: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Value, AppError> {
        let url = Self::url(base, ep, extra)?;
        let v = response_json(self.send(method, url, body, None)?)?;
        ensure(&v, ep)?;
        Ok(v)
    }

    fn get(&self, ep: &str, extra: &[(&str, String)]) -> Result<Value, AppError> {
        self.api("GET", DRIVE, ep, extra, None)
    }

    fn post(&self, ep: &str, extra: &[(&str, String)], body: Value) -> Result<Value, AppError> {
        self.api("POST", DRIVE, ep, extra, Some(&body))
    }

    fn post_h(&self, ep: &str, extra: &[(&str, String)], body: Value) -> Result<Value, AppError> {
        self.api("POST", DRIVE_H, ep, extra, Some(&body))
    }
}
impl Api {
    /// 按父 fid 列目录：每页 50 条，短页结束翻页（绝不依赖 data.total，
    /// 夸克返回的 total 与实际条数可能不一致，照它翻页会漏文件）。
    fn list_by_fid(&self, fid: &str, base: &str) -> Result<Vec<Entry>, AppError> {
        let mut all = Vec::new();
        for page in 1..=200u32 {
            let extra: Vec<(&str, String)> = vec![
                ("pdir_fid", fid.to_string()),
                ("_page", page.to_string()),
                ("_size", "50".to_string()),
                ("_fetch_total", "1".to_string()),
                ("_fetch_sub_dirs", "0".to_string()),
                ("_sort", "file_type:asc,updated_at:desc".to_string()),
                ("fetch_all_file", "1".to_string()),
                ("fetch_risk_file_name", "1".to_string()),
            ];
            let v = self.get(FILE_SORT, &extra)?;
            let data = data_of(&v)?;
            let list: Vec<Value> = data
                .get("list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let n = list.len();
            for item in &list {
                let name = decode_name(&as_str(item.get("file_name").unwrap_or(&Value::Null)));
                let created = as_i64(item.get("created_at").unwrap_or(&Value::Null));
                let updated = as_i64(item.get("updated_at").unwrap_or(&Value::Null));
                all.push(Entry {
                    fid: as_str(item.get("fid").unwrap_or(&Value::Null)),
                    path: path_join(base, &name),
                    name,
                    size: as_i64(item.get("size").unwrap_or(&Value::Null)),
                    dir: as_bool(item.get("dir").unwrap_or(&Value::Null)).unwrap_or_else(|| {
                        !item.get("file").and_then(Value::as_bool).unwrap_or(false)
                    }),
                    created_at: if created > 0 {
                        created
                    } else {
                        as_i64(item.get("l_created_at").unwrap_or(&Value::Null))
                    },
                    updated_at: if updated > 0 {
                        updated
                    } else {
                        as_i64(item.get("l_updated_at").unwrap_or(&Value::Null))
                    },
                });
            }
            if n < 50 {
                break;
            }
        }
        Ok(all)
    }

    /// 远程路径 → 条目。根返回 fid "0"；否则逐级列目录按名字匹配（比递归
    /// GetFileInfo 省请求）。路径段与列表里的文件名都先 decode_name 再比。
    fn resolve(&self, raw: &str) -> Result<Entry, AppError> {
        let p = normalize_path(raw);
        if is_root(&p) {
            return Ok(Entry::root());
        }
        let parts: Vec<&str> = p
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        let mut fid = "0".to_string();
        let mut base = String::new();
        let mut last: Option<Entry> = None;
        for part in parts {
            let want = decode_name(part);
            let here = if base.is_empty() {
                "/".to_string()
            } else {
                base.clone()
            };
            let entries = self.list_by_fid(&fid, &here)?;
            let hit = entries
                .into_iter()
                .find(|e| e.name == want)
                .ok_or_else(|| err(format!("找不到路径：{raw}")))?;
            base = path_join(&here, &hit.name);
            fid = hit.fid.clone();
            last = Some(hit);
        }
        last.ok_or_else(|| err(format!("找不到路径：{raw}")))
    }

    /// 目标目录参数 → fid。空/根 → "0"；否则必须真是个目录。
    fn dest_dir_fid(&self, raw: &str) -> Result<String, AppError> {
        let p = normalize_path(raw);
        if is_root(&p) {
            return Ok("0".to_string());
        }
        let e = self.resolve(&p)?;
        if !e.dir {
            return Err(err(format!("目标 {raw} 不是目录")));
        }
        Ok(e.fid)
    }

    /// /account/info 是 pan.quark.cn 域名、success/code 形状、query 也不同，
    /// 所以单独走一次请求，不套 Api::url 的 pr/fr/uc_param_str 模板。
    fn account(&self) -> Result<Value, AppError> {
        let mut u = Url::parse(&format!("{PAN}/account/info"))
            .map_err(|e| err(format!("URL 无效：{e}")))?;
        u.query_pairs_mut()
            .append_pair("fr", "pc")
            .append_pair("platform", "pc");
        let text = self
            .send("GET", u, None, None)?
            .text()
            .map_err(|e| err(format!("读取响应失败：{e}")))?;
        let v: Value = serde_json::from_str(&text).map_err(|_| {
            err(format!(
                "账号响应不是 JSON：{}",
                &text[..text.len().min(300)]
            ))
        })?;
        ensure(&v, "/account/info")?;
        data_of(&v)
    }

    fn member(&self) -> Result<Value, AppError> {
        let extra: Vec<(&str, String)> = vec![
            ("fetch_subscribe", "true".into()),
            ("fetch_identity", "true".into()),
            ("_ch", "home".into()),
        ];
        let v = self.get("/1/clouddrive/member", &extra)?;
        data_of(&v)
    }

    /// 分享/转存接口要带 __dt(100-999) 与 __t(毫秒) 防重放参数。
    fn dt_t() -> Vec<(&'static str, String)> {
        let dt = 100 + (rand::random::<u16>() % 900);
        vec![("__dt", dt.to_string()), ("__t", now_ms().to_string())]
    }
}

/// 毫秒时间戳 → 本地（Asia/Shanghai, UTC+8）"YYYY-MM-DD HH:MM:SS"。
/// 不引入 chrono：用 civil_from_days 手算即可，expires_at_formatted 只要这个值。
fn format_ts(ms: i64) -> String {
    let secs = ms / 1000 + 8 * 3600;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// 天数（1970-01-01 起）→ 公历年月日（Howard Hinnant civil_from_days）。
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

/// 解析分享链接：取 /s/{pwd_id}，顺便抓「提取码 xxxx」。
fn parse_share_link(link: &str) -> Result<(String, String), AppError> {
    let pwd = link
        .split("/s/")
        .nth(1)
        .map(|s| {
            s.chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
        })
        .unwrap_or_default();
    let passcode = link
        .split_once("提取码")
        .map(|(_, tail)| {
            tail.trim_start_matches(|c: char| c == ':' || c == '：' || c.is_whitespace())
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string()
        })
        .unwrap_or_default();
    if pwd.is_empty() {
        return Err(err(format!("无法从分享链接里解析出 pwd_id：{link}")));
    }
    Ok((pwd, passcode))
}

/// 手写 SHA1 中间态（只喂完整 64 字节块，不负责最终 padding）。
/// OSS 多分片上传要 X-Oss-Hash-Ctx：夸克要一份 Go sha1.MarshalBinary 风格的
/// 状态快照（h0..h4 + 已处理字节数），sha1 crate 不导出内部状态，只能自己维护。
struct Sha1State {
    h: [u32; 5],
    buf: [u8; 64],
    used: usize,
    total: u64,
}

impl Sha1State {
    fn new() -> Self {
        Sha1State {
            h: [
                0x6745_2301,
                0xEFCD_AB89,
                0x98BA_DCFE,
                0x1032_5476,
                0xC3D2_E1F0,
            ],
            buf: [0; 64],
            used: 0,
            total: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total += data.len() as u64;
        if self.used > 0 {
            let take = (64 - self.used).min(data.len());
            self.buf[self.used..self.used + take].copy_from_slice(&data[..take]);
            self.used += take;
            data = &data[take..];
            if self.used == 64 {
                let block = self.buf;
                self.compress(&block);
                self.used = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.used = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = self.h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        self.h[0] = self.h[0].wrapping_add(a);
        self.h[1] = self.h[1].wrapping_add(b);
        self.h[2] = self.h[2].wrapping_add(c);
        self.h[3] = self.h[3].wrapping_add(d);
        self.h[4] = self.h[4].wrapping_add(e);
    }

    /// 转成夸克要求的 HashCtx JSON（键顺序与值形状都必须一致）。
    fn hash_ctx(&self) -> Value {
        let bits = self.total * 8;
        json!({
            "hash_type": "sha1",
            "h0": self.h[0].to_string(),
            "h1": self.h[1].to_string(),
            "h2": self.h[2].to_string(),
            "h3": self.h[3].to_string(),
            "h4": self.h[4].to_string(),
            "Nl": (bits as u32).to_string(),
            "Nh": ((bits >> 32) as u32).to_string(),
            "data": "",
            "num": "0",
        })
    }
}

fn need<'a>(argv: &'a [String], i: usize, name: &str) -> Result<&'a str, AppError> {
    argv.get(i)
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::InvalidArg(format!("缺少必填参数: {name}")))
}

fn opt(argv: &[String], i: usize) -> &str {
    argv.get(i).map(|s| s.as_str()).unwrap_or("")
}

/// 在任意层级的响应 JSON 里找第一个同名键（分享/下载任务的返回层级不固定）。
fn deep_get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    if let Some(x) = v.get(key) {
        return Some(x);
    }
    match v {
        Value::Object(m) => {
            for (_, x) in m {
                if let Some(r) = deep_get(x, key) {
                    return Some(r);
                }
            }
            None
        }
        Value::Array(a) => {
            for x in a {
                if let Some(r) = deep_get(x, key) {
                    return Some(r);
                }
            }
            None
        }
        _ => None,
    }
}

fn mime_of(name: &str) -> String {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let m = match ext.as_str() {
        "txt" | "log" | "md" | "csv" | "srt" | "json" | "yaml" | "yml" | "toml" | "xml" => {
            "text/plain; charset=utf-8"
        }
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" | "cjs" => "application/javascript",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "apk" => "application/vnd.android.package-archive",
        "kcrypt" | "bin" | "dat" => "application/octet-stream",
        _ => "application/octet-stream",
    };
    m.to_string()
}

/// 目标文件已存在时自动加 " (1)" / " (2)" 后缀，避免覆盖用户文件。
fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    for i in 1..1000 {
        let c = dir.join(format!("{stem} ({i}){ext}"));
        if !c.exists() {
            return c;
        }
    }
    dir.join(format!("{stem}-{}", now_ms()))
}

fn oss_client() -> Result<Client, AppError> {
    Client::builder()
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|e| err(format!("构建 OSS 客户端失败：{e}")))
}

/// 删除/移动/复制是异步任务：接口只给 task_id 时就轮询到 status==2，
/// 否则刚点完「删除」列表里文件还在，UI 会以为命令失败了。
fn wait_task(api: &Api, v: &Value, label: &str) -> Result<Value, AppError> {
    let mut d = data_of(v)?;
    if !as_bool(d.get("finish").unwrap_or(&Value::Null)).unwrap_or(false) {
        if let Some(t) = d.get("task_id") {
            let tid = as_str(t);
            if !tid.is_empty() {
                d = poll_task(
                    api,
                    &tid,
                    &["finish", "status"],
                    &format!("{label}任务超时"),
                )?;
            }
        }
    }
    Ok(d)
}

/// OSS 请求不能带夸克那套 Cookie/Referer 头（会破坏签名语义），单开一个干净请求。
fn oss_send(
    client: &Client,
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Option<Vec<u8>>,
) -> Result<Response, AppError> {
    let u = Url::parse(url).map_err(|e| err(format!("OSS URL 无效：{e}")))?;
    let m: reqwest::Method = method.parse().map_err(|_| err("OSS 方法无效"))?;
    let mut req = client.request(m, u);
    for (k, v) in headers {
        req = req.header(*k, v.as_str());
    }
    if let Some(b) = body {
        req = req.body(b);
    }
    req.send().map_err(|e| err(format!("OSS 请求失败：{e}")))
}

/// 轮询异步任务（分享 / 下载）。返回的 data 里出现指定键且 status==2 即完成。
fn poll_task(
    api: &Api,
    task_id: &str,
    keys: &[&str],
    timeout_hint: &str,
) -> Result<Value, AppError> {
    for _ in 0..24 {
        let extra: Vec<(&str, String)> = vec![
            ("task_id", task_id.to_string()),
            ("retry_index", "0".to_string()),
        ];
        let v = api.get("/1/clouddrive/task", &extra)?;
        let d = data_of(&v)?;
        let status = as_i64(d.get("status").unwrap_or(&Value::Null));
        if status == 2
            && (keys.iter().any(|k| deep_get(&d, k).is_some()) || keys.contains(&"status"))
        {
            return Ok(d);
        }
        if status == 3 {
            return Err(err(format!("夸克异步任务失败：{d}")));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(err(timeout_hint.to_string()))
}

/// 上传时逐级确保父目录存在（夸克 CLI 的 UploadFile 也是这个行为）。
fn ensure_dir(api: &Api, raw: &str) -> Result<(String, String), AppError> {
    let p = normalize_path(raw);
    if is_root(&p) {
        return Ok(("0".to_string(), "/".to_string()));
    }
    let parts: Vec<&str> = p
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let mut fid = "0".to_string();
    let mut base = String::new();
    for part in parts {
        let want = decode_name(part);
        let here = if base.is_empty() {
            "/".to_string()
        } else {
            base.clone()
        };
        let entries = api.list_by_fid(&fid, &here)?;
        if let Some(hit) = entries.into_iter().find(|e| e.name == want && e.dir) {
            base = path_join(&here, &hit.name);
            fid = hit.fid;
        } else {
            let v = api.post(
                "/1/clouddrive/file",
                &[],
                json!({ "pdir_fid": fid, "file_name": want, "dir_path": "", "dir_init_lock": false }),
            )?;
            let d = data_of(&v)?;
            let new_fid = as_str(d.get("fid").unwrap_or(&Value::Null));
            if new_fid.is_empty() {
                return Err(err(format!("创建目录 {want} 失败：接口没返回 fid")));
            }
            base = path_join(&here, &want);
            fid = new_fid;
        }
    }
    Ok((fid, base))
}

impl Sha1State {
    /// 仅供单测：补上 SHA1 padding，得到完整摘要的十六进制串。
    #[cfg(test)]
    fn finalize_hex(mut self) -> String {
        let bits = self.total * 8;
        let mut tail = vec![0x80u8];
        while (self.used + tail.len()) % 64 != 56 {
            tail.push(0);
        }
        tail.extend_from_slice(&bits.to_be_bytes());
        self.update(&tail);
        self.h.iter().map(|x| format!("{x:08x}")).collect()
    }
}

/// 总入口：被 src/kuake.rs::run 拦截调用，签名与 kuake::run 完全一致。
pub fn dispatch(ctx: &Context, argv: &[String]) -> Result<Value, AppError> {
    if argv.is_empty() {
        return Err(AppError::InvalidArg("空命令".into()));
    }
    let cmd = argv[0].as_str();
    let api = Api::new()?;
    match cmd {
        "user" => cmd_user(&api),
        "version" => Ok(ok(
            "kuake-studio 原生夸克 API",
            json!({ "version": format!("native {}", env!("CARGO_PKG_VERSION")) }),
        )),
        "list" => cmd_list(&api, argv),
        "search" => cmd_search(&api, argv),
        "info" => cmd_info(&api, argv),
        "download" => cmd_download(ctx, &api, argv),
        "share-list" => cmd_share_list(&api, argv),
        "create" => cmd_create(&api, argv),
        "upload" => cmd_upload(ctx, &api, argv),
        "upload-url" => cmd_upload_url(ctx, &api, argv),
        "move" => cmd_move_copy(&api, argv, "move"),
        "copy" => cmd_move_copy(&api, argv, "copy"),
        "rename" => cmd_rename(&api, argv),
        "delete" => cmd_delete(&api, argv),
        "batch-delete" => cmd_batch_delete(&api, argv),
        "batch-move" => cmd_batch_move_copy(&api, argv, "move"),
        "batch-copy" => cmd_batch_move_copy(&api, argv, "copy"),
        "recycle-list" => cmd_recycle_list(&api, argv),
        "recycle-restore" => cmd_recycle_action(&api, argv, false),
        "recycle-purge" => cmd_recycle_action(&api, argv, true),
        "share" => cmd_share(&api, argv),
        "share-delete" => cmd_share_delete(&api, argv),
        "share-save" => cmd_share_save(&api, argv),
        other => Err(AppError::InvalidArg(format!("未知命令: {other}"))),
    }
}

fn cmd_user(api: &Api) -> Result<Value, AppError> {
    let mut data = api.account()?;
    let member = api.member()?;
    if let (Some(dst), Some(src)) = (data.as_object_mut(), member.as_object()) {
        for k in [
            "use_capacity",
            "total_capacity",
            "member_type",
            "super_vip_exp_at",
        ] {
            if let Some(v) = src.get(k) {
                dst.insert(k.to_string(), v.clone());
            }
        }
    }
    Ok(ok("get user info success", data))
}

fn cmd_list(api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let raw = if opt(argv, 1).is_empty() {
        "/"
    } else {
        opt(argv, 1)
    };
    let p = normalize_path(raw);
    let e = if is_root(&p) {
        Entry::root()
    } else {
        api.resolve(&p)?
    };
    let items: Vec<Value> = if e.dir {
        let base = if is_root(&p) {
            "/".to_string()
        } else {
            p.clone()
        };
        api.list_by_fid(&e.fid, &base)?
            .iter()
            .map(|x| x.to_list_item())
            .collect()
    } else {
        vec![e.to_list_item()]
    };
    Ok(ok("列出目录成功", json!({ "list": items })))
}

/// 按 pdir_fid 逐级反查到根，拼出可直接喂给 download/rename/move/copy/info 的完整路径。
/// `lookup(fid) -> (文件名, 上一级 fid)` 由调用方提供（带缓存 + 网络），这里只做纯逻辑，
/// 因此能用假的祖先链离线单测。返回 (path, complete)：complete=false 表示链断了或成环，
/// 调用方必须把 path 视为不可用，绝不能拿半截路径去跑写操作。
fn build_search_path<F>(pdir: &str, name: &str, max_depth: usize, mut lookup: F) -> (String, bool)
where
    F: FnMut(&str) -> Option<(String, String)>,
{
    let mut names = vec![name.to_string()];
    let mut seen: HashSet<String> = HashSet::new();
    let mut cur = pdir.to_string();
    let mut complete = true;
    while !is_root(&cur) {
        if names.len() > max_depth || !seen.insert(cur.clone()) {
            complete = false;
            break;
        }
        match lookup(&cur) {
            Some((parent_name, parent_fid)) if !parent_name.is_empty() => {
                names.push(parent_name);
                cur = parent_fid;
            }
            _ => {
                complete = false;
                break;
            }
        }
    }
    names.reverse();
    let path = names
        .iter()
        .fold(String::new(), |acc, n| path_join(&acc, n));
    (path, complete)
}

/// 数值参数：留空用默认，非法报 InvalidArg，越界收敛到 [lo, hi]。
fn arg_num(raw: &str, default: u32, lo: u32, hi: u32, name: &str) -> Result<u32, AppError> {
    if raw.trim().is_empty() {
        return Ok(default);
    }
    let n: u32 = raw
        .trim()
        .parse()
        .map_err(|_| AppError::InvalidArg(format!("{name} 必须是数字")))?;
    Ok(n.clamp(lo, hi))
}

/// 全盘搜索（kuake CLI 没有这条命令，是本项目自研扩展）。
///
/// 官方 /file/search 只回 fid/pdir_fid，不回 path，也不回 total；这里沿 pdir_fid
/// 用 /file/info 逐级反查祖先拼出完整路径，让所有基于路径的命令原样复用。
/// 同一次搜索里祖先高度重合，所以按 fid 缓存；失败只把单条标成 path_partial，
/// 不拖垮整次搜索。
fn cmd_search(api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let q = need(argv, 1, "q")?.trim();
    if q.is_empty() {
        return Err(AppError::InvalidArg("搜索关键词不能为空".into()));
    }
    let page = arg_num(opt(argv, 2), 1, 1, 1000, "page")?;
    let size = arg_num(opt(argv, 3), 50, 1, 100, "size")?;

    let mut extra = Api::dt_t();
    extra.push(("q", q.to_string()));
    extra.push(("_page", page.to_string()));
    extra.push(("_size", size.to_string()));
    extra.push(("_fetch_total", "1".to_string()));
    extra.push(("_sort", "file_type:desc,updated_at:desc".to_string()));
    extra.push(("_is_hl", "1".to_string()));
    let v = api.get("/1/clouddrive/file/search", &extra)?;
    let data = data_of(&v)?;
    let raw_list: Vec<Value> = data
        .get("list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let n = raw_list.len();

    // fid → Some((名字, 父 fid)) / None（查不到也缓存，避免重复打同一个失败请求）。
    let mut cache: HashMap<String, Option<(String, String)>> = HashMap::new();
    let mut budget: usize = 150; // 一次搜索最多打 150 次 /file/info，防异常目录树拖死
    let mut lookup = |fid: &str| -> Option<(String, String)> {
        if let Some(hit) = cache.get(fid) {
            return hit.clone();
        }
        if budget == 0 {
            return None;
        }
        budget -= 1;
        let mut ex = Api::dt_t();
        ex.push(("fid", fid.to_string()));
        let got = api
            .get("/1/clouddrive/file/info", &ex)
            .ok()
            .and_then(|resp| data_of(&resp).ok())
            .and_then(|d| {
                let name = decode_name(&as_str(d.get("file_name").unwrap_or(&Value::Null)));
                let parent = as_str(d.get("pdir_fid").unwrap_or(&Value::Null));
                if name.is_empty() {
                    None
                } else {
                    Some((name, parent))
                }
            });
        cache.insert(fid.to_string(), got.clone());
        got
    };

    let mut items = Vec::with_capacity(n);
    for item in &raw_list {
        let name = decode_name(&as_str(item.get("file_name").unwrap_or(&Value::Null)));
        let pdir = as_str(item.get("pdir_fid").unwrap_or(&Value::Null));
        let (path, complete) = build_search_path(&pdir, &name, 12, &mut lookup);
        let created = as_i64(item.get("created_at").unwrap_or(&Value::Null));
        let updated = as_i64(item.get("updated_at").unwrap_or(&Value::Null));
        let entry = Entry {
            fid: as_str(item.get("fid").unwrap_or(&Value::Null)),
            name,
            path: if complete { path } else { String::new() },
            size: as_i64(item.get("size").unwrap_or(&Value::Null)),
            dir: as_bool(item.get("dir").unwrap_or(&Value::Null))
                .unwrap_or_else(|| !item.get("file").and_then(Value::as_bool).unwrap_or(false)),
            created_at: if created > 0 {
                created
            } else {
                as_i64(item.get("l_created_at").unwrap_or(&Value::Null))
            },
            updated_at: if updated > 0 {
                updated
            } else {
                as_i64(item.get("l_updated_at").unwrap_or(&Value::Null))
            },
        };
        let mut obj = entry.to_list_item();
        if let Some(m) = obj.as_object_mut() {
            let hl = as_str(item.get("hl_file_name").unwrap_or(&Value::Null));
            if !hl.is_empty() {
                m.insert("hl_file_name".into(), json!(hl));
            }
            if !complete {
                m.insert("path_partial".into(), json!(true));
            }
        }
        items.push(obj);
    }

    Ok(ok(
        "搜索文件成功",
        json!({
            "list": items,
            "q": q,
            "page": page,
            "size": size,
            // 接口不回 total：满页就认为可能还有下一页（短页即止）。
            "has_more": n as u32 >= size,
        }),
    ))
}

fn cmd_info(api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let raw = if opt(argv, 1).is_empty() {
        "/"
    } else {
        opt(argv, 1)
    };
    let p = normalize_path(raw);
    if is_root(&p) {
        let mut d = Entry::root().to_info_item();
        if let Some(m) = d.as_object_mut() {
            m.insert("is_directory".into(), json!(true));
        }
        return Ok(ok("根目录", d));
    }
    Ok(ok("获取文件信息成功", api.resolve(&p)?.to_info_item()))
}

fn cmd_share_list(api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let page = if opt(argv, 1).is_empty() {
        "1"
    } else {
        opt(argv, 1)
    };
    let size = if opt(argv, 2).is_empty() {
        "50"
    } else {
        opt(argv, 2)
    };
    let extra: Vec<(&str, String)> = vec![
        ("page", page.into()),
        ("size", size.into()),
        ("_page", page.into()),
        ("_size", size.into()),
        ("exclude_fids", "".into()),
        ("_fetch_total", "1".into()),
        ("_fetch_notify_follow", "1".into()),
        ("_order_field", "created_at".into()),
        ("_order_type", "desc".into()),
        ("_sort", "create_time:desc".into()),
    ];
    let v = api.get("/1/clouddrive/share/mypage/detail", &extra)?;
    Ok(ok("Get share list successfully", data_of(&v)?))
}

fn cmd_create(api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let name = need(argv, 1, "name")?;
    let pdir = if opt(argv, 2).is_empty() {
        "/"
    } else {
        opt(argv, 2)
    };
    let fid = api.dest_dir_fid(pdir)?;
    let v = api.post(
        "/1/clouddrive/file",
        &[],
        json!({ "pdir_fid": fid, "file_name": name, "dir_path": "", "dir_init_lock": false }),
    )?;
    Ok(ok("创建文件夹成功", data_of(&v)?))
}

/// 删除/移动/复制共用同一个批量 body：filelist 里放 fid，移动/复制再带目标目录 fid。
/// 单条命令也走这里，保证单条与批量的请求体逐字同形（夸克实测支持多 fid）。
fn batch_body(fids: &[String], to: Option<&str>) -> Value {
    let mut body = json!({
        "action_type": 1,
        "exclude_fids": [],
        "filelist": fids,
    });
    if let Some(dir) = to {
        body["to_pdir_fid"] = json!(dir);
    }
    body
}

/// 批量 argv 里可能带空串/首尾空格，先清一遍。
fn batch_paths(paths: &[String]) -> Vec<&str> {
    paths
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 批量操作前把所有路径一次性解析成 fid：任一路径解析失败就整体中止，
/// 绝不给夸克发「一半有效 fid」的半成品请求（实测会 400 code 14001）。
fn resolve_fids(api: &Api, paths: &[String]) -> Result<Vec<String>, AppError> {
    let paths = batch_paths(paths);
    if paths.is_empty() {
        return Err(AppError::InvalidArg("至少给一个路径".into()));
    }
    let mut fids = Vec::with_capacity(paths.len());
    for p in paths {
        fids.push(api.resolve(p)?.fid);
    }
    Ok(fids)
}

/// 批量删除：一次请求、一个 task_id，选中项全部进回收站。
fn cmd_batch_delete(api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let fids = resolve_fids(api, &argv[1..])?;
    let v = api.post("/1/clouddrive/file/delete", &[], batch_body(&fids, None))?;
    let mut d = wait_task(api, &v, "批量删除")?
        .as_object()
        .cloned()
        .unwrap_or_default();
    d.insert("count".to_string(), json!(fids.len()));
    Ok(ok("批量删除成功", Value::Object(d)))
}

/// 批量移动/复制：argv 约定 [cmd, dest, path1, path2, ...]，dest 在 argv[1] 消歧。
fn cmd_batch_move_copy(api: &Api, argv: &[String], which: &str) -> Result<Value, AppError> {
    let dest = if opt(argv, 1).is_empty() {
        "/"
    } else {
        opt(argv, 1)
    };
    let fids = resolve_fids(api, &argv[2..])?;
    let to = api.dest_dir_fid(dest)?;
    let ep = if which == "move" {
        "/1/clouddrive/file/move"
    } else {
        "/1/clouddrive/file/copy"
    };
    let label = if which == "move" {
        "批量移动"
    } else {
        "批量复制"
    };
    let v = api.post(ep, &[], batch_body(&fids, Some(to.as_str())))?;
    let mut d = wait_task(api, &v, label)?
        .as_object()
        .cloned()
        .unwrap_or_default();
    d.insert("count".to_string(), json!(fids.len()));
    let msg = if which == "move" {
        "批量移动成功"
    } else {
        "批量复制成功"
    };
    Ok(ok(msg, Value::Object(d)))
}

fn cmd_move_copy(api: &Api, argv: &[String], which: &str) -> Result<Value, AppError> {
    let src = need(argv, 1, "src")?;
    let dest = if opt(argv, 2).is_empty() {
        "/"
    } else {
        opt(argv, 2)
    };
    let src_fid = api.resolve(src)?.fid;
    let to = api.dest_dir_fid(dest)?;
    let ep = if which == "move" {
        "/1/clouddrive/file/move"
    } else {
        "/1/clouddrive/file/copy"
    };
    let v = api.post(
        ep,
        &[],
        batch_body(std::slice::from_ref(&src_fid), Some(to.as_str())),
    )?;
    let mut d = wait_task(api, &v, if which == "move" { "移动" } else { "复制" })?
        .as_object()
        .cloned()
        .unwrap_or_default();
    d.entry("fid".to_string())
        .or_insert_with(|| Value::String(String::new()));
    let msg = if which == "move" {
        "移动成功"
    } else {
        "复制成功"
    };
    Ok(ok(msg, Value::Object(d)))
}

fn cmd_rename(api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let path = need(argv, 1, "path")?;
    let new_name = need(argv, 2, "new-name")?;
    if new_name.contains('/') || new_name.contains('\\') {
        return Err(AppError::InvalidInput("名称不能包含路径分隔符".into()));
    }
    let fid = api.resolve(path)?.fid;
    let v = api.post(
        "/1/clouddrive/file/rename",
        &[],
        json!({ "fid": fid, "file_name": new_name }),
    )?;
    let mut d = data_of(&v)?.as_object().cloned().unwrap_or_default();
    d.entry("fid".to_string())
        .or_insert_with(|| Value::String(String::new()));
    Ok(ok("重命名成功", Value::Object(d)))
}

fn cmd_delete(api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let path = need(argv, 1, "path")?;
    let fid = api.resolve(path)?.fid;
    let v = api.post(
        "/1/clouddrive/file/delete",
        &[],
        batch_body(std::slice::from_ref(&fid), None),
    )?;
    let mut d = wait_task(api, &v, "删除")?
        .as_object()
        .cloned()
        .unwrap_or_default();
    d.entry("fid".to_string())
        .or_insert_with(|| Value::String(fid));
    Ok(ok("删除成功", Value::Object(d)))
}

/// 回收站条目 → 前端直接可渲染的形状。
///
/// 回收站条目和普通列表项不是同一套字段：记录身份是 record_id（不是 fid），
/// 删除时间在 move_recycle_at，30 天后会进「深度回收」。这里归一一次，
/// 让 UI 不必认识夸克的原始键名。
fn recycle_item(it: &Value) -> Value {
    let mut remain_ms = as_i64(it.get("invisible_remain").unwrap_or(&Value::Null));
    if remain_ms <= 0 {
        remain_ms = as_i64(it.get("move_deep_recycle_at").unwrap_or(&Value::Null)) - now_ms();
    }
    let remain_ms = remain_ms.max(0);
    // 夸克用 file_type==0 表示目录（普通列表里则是 dir 布尔）
    let dir = as_i64(it.get("file_type").unwrap_or(&Value::Null)) == 0;
    json!({
        "record_id": as_str(it.get("record_id").unwrap_or(&Value::Null)),
        "fid": as_str(it.get("fid").unwrap_or(&Value::Null)),
        "file_name": decode_name(&as_str(it.get("file_name").unwrap_or(&Value::Null))),
        "size": as_i64(it.get("size").unwrap_or(&Value::Null)),
        "dir": dir,
        "deleted_at": as_i64(it.get("move_recycle_at").unwrap_or(&Value::Null)),
        "created_at": as_i64(it.get("created_at").unwrap_or(&Value::Null)),
        "updated_at": as_i64(it.get("updated_at").unwrap_or(&Value::Null)),
        "move_deep_recycle_at": as_i64(it.get("move_deep_recycle_at").unwrap_or(&Value::Null)),
        "remain_ms": remain_ms,
        // 还剩几天进深度回收；不足一天按一天算，0 表示已到期或后端没给
        "remain_days": (remain_ms + 86_399_999) / 86_400_000,
        "format_type": as_str(it.get("format_type").unwrap_or(&Value::Null)),
        "file_source": as_str(it.get("file_source").unwrap_or(&Value::Null)),
        "pdir_fid": as_str(it.get("pdir_fid").unwrap_or(&Value::Null)),
    })
}

/// 回收站列表。这个接口**回 total**（/file/search 不回），所以前端能真翻页。
fn cmd_recycle_list(api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let page = arg_num(opt(argv, 1), 1, 1, 1000, "page")?;
    let size = arg_num(opt(argv, 2), 50, 1, 100, "size")?;
    let extra: Vec<(&str, String)> = vec![
        ("_page", page.to_string()),
        ("_size", size.to_string()),
        ("_fetch_total", "1".to_string()),
    ];
    let v = api.get("/1/clouddrive/file/recycle/list", &extra)?;
    let data = data_of(&v)?;
    let raw: Vec<Value> = data
        .get("list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let items: Vec<Value> = raw.iter().map(recycle_item).collect();
    let total = as_i64(data.get("total").unwrap_or(&Value::Null));
    let deep = as_i64(deep_get(&data, "deep_recycle_count").unwrap_or(&Value::Null));
    // 有 total 就按 total 算；total 缺失时退化成「满页即可能还有下一页」。
    let has_more = if total > 0 {
        i64::from(page) * i64::from(size) < total
    } else {
        raw.len() as u32 >= size
    };
    Ok(ok(
        "回收站列表",
        json!({
            "list": items,
            "total": total,
            "page": page,
            "size": size,
            "has_more": has_more,
            "deep_recycle_count": deep,
        }),
    ))
}

/// 回收站的两个写操作：恢复（异步任务）与永久删除（同步返回 finish）。
///
/// body 只有一种合法形状：select_mode 2 + record_list 字符串数组。
/// record_list 必须是**字符串数组**（传对象数组、或把字段名写成 filelist /
/// record_list_str，一律 14001 Bad Parameter）；select_mode 必须是 2，
/// 传 1 是「全部」语义（record_list 为空时会把整个回收站都恢复），绝不能当探针。
fn cmd_recycle_action(api: &Api, argv: &[String], purge: bool) -> Result<Value, AppError> {
    let records: Vec<String> = argv
        .iter()
        .skip(1)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if records.is_empty() {
        return Err(AppError::InvalidArg("至少给一个 record_id".into()));
    }
    let n = records.len();
    let (ep, label) = if purge {
        ("/1/clouddrive/file/recycle/remove", "永久删除")
    } else {
        ("/1/clouddrive/file/recycle/recover", "恢复")
    };
    let v = api.post(ep, &[], json!({ "select_mode": 2, "record_list": records }))?;
    let d = if purge {
        data_of(&v)?
    } else {
        // 恢复是异步任务。注意 record_id 不存在时夸克照样回 code=0 + task_id，
        // 只是任务永远到不了 status=2 —— 靠 wait_task 超时报错，而不是假装成功。
        wait_task(api, &v, label)?
    };
    Ok(ok(
        if purge {
            "已永久删除"
        } else {
            "已恢复"
        },
        json!({ "count": n, "record_list": records, "result": d }),
    ))
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn request_download(api: &Api, base: &str, fid: &str) -> Result<Value, AppError> {
    let body = json!({ "fids": [fid] });
    let web_url = Api::url(base, FILE_DOWNLOAD, &[])?;
    let mut v = response_json(api.send("POST", web_url, Some(&body), None)?)?;
    if v.get("code").map(as_str).as_deref() == Some("23018") {
        // 网页通道的大小限制也会影响 SVIP。由夸克桌面通道重新判断是否签发直链。
        let desktop_url = Api::url(
            base,
            FILE_DOWNLOAD,
            &[
                ("sys", "win32".into()),
                ("ve", DESKTOP_DRIVE_VERSION.into()),
                ("ut", String::new()),
                ("guid", String::new()),
            ],
        )?;
        let ua = format!(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) quark-cloud-drive/{DESKTOP_DRIVE_VERSION} Chrome/100.0.4896.160 Electron/18.3.5.12-a038f7b798 Safari/537.36 Channel/pckk_other_ch"
        );
        v = response_json(api.send("POST", desktop_url, Some(&body), Some(&ua))?)?;
    }
    ensure(&v, FILE_DOWNLOAD)?;
    Ok(v)
}

/// 向夸克申请一条下载直链（异步任务场景会轮询到 task 完成）。
fn download_url_of(api: &Api, fid: &str) -> Result<String, AppError> {
    let v = request_download(api, DRIVE, fid)?;
    let d = data_of(&v)?;
    let mut url = deep_get(&d, "download_url").map(as_str).unwrap_or_default();
    if url.is_empty() {
        if let Some(t) = deep_get(&d, "task_id") {
            let tid = as_str(t);
            if !tid.is_empty() {
                let done = poll_task(api, &tid, &["download_url"], "download task timeout")?;
                url = deep_get(&done, "download_url")
                    .map(as_str)
                    .unwrap_or_default();
            }
        }
    }
    if url.is_empty() {
        return Err(err("夸克没有返回下载地址（可能文件违规或登录态过期）"));
    }
    Ok(url)
}

/// 直链落盘用独立请求头（浏览器形态），和 API 信封请求分开维护。
fn open_download(api: &Api, url: &str) -> Result<Response, AppError> {
    let u = Url::parse(url).map_err(|e| err(format!("下载地址无效：{e}")))?;
    api.long
        .get(u)
        .header("Cookie", api.cookie_value())
        .header("Accept", "*/*")
        .header("Accept-Language", "zh-CN,zh;q=0.9")
        .header("Cache-Control", "no-cache")
        .header("Pragma", "no-cache")
        .header("Priority", "u=0, i")
        .header("Referer", "https://pan.quark.cn/")
        .header("Sec-Fetch-Dest", "iframe")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Site", "same-site")
        .header("Upgrade-Insecure-Requests", "1")
        .send()
        .map_err(|e| err(format!("下载请求失败：{e}")))
}

/// 直链下载失败时自动重试：每次重试都重新申请一条直链（reissue），
/// 退避策略见 `download_retry_delay_ms`。拆成可注入形式便于本地 HTTP 测试。
fn open_download_with_retry(
    ctx: &Context,
    first_url: &str,
    mut reissue: impl FnMut(reqwest::StatusCode) -> Result<String, AppError>,
    mut open: impl FnMut(&str) -> Result<Response, AppError>,
) -> Result<Response, AppError> {
    let mut attempt = 1u32;
    let mut url = first_url.to_string();
    loop {
        let mut r = open(&url)?;
        if r.status().is_success() {
            return Ok(r);
        }
        let st = r.status();
        let mut body = String::new();
        let _ = r.read_to_string(&mut body);
        if let Some(delay_ms) = download_retry_delay_ms(attempt, st, &body) {
            ctx.log(
                LogLevel::Warn,
                format!(
                    "下载直链返回 HTTP {st}（{attempt}/{total}），重新申请直链后重试…",
                    total = DOWNLOAD_RETRIES
                ),
            );
            if ctx.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            std::thread::sleep(Duration::from_millis(delay_ms));
            if ctx.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            attempt += 1;
            // 签名链接短时内复用，大概率继续 412/403，必须重新申请。
            url = reissue(st)?;
            continue;
        }
        return Err(download_http_error(st, &body));
    }
}

fn reissue_download(
    ctx: &Context,
    api: &Api,
    fid: &str,
    status: reqwest::StatusCode,
) -> Result<String, AppError> {
    if status == reqwest::StatusCode::FORBIDDEN {
        // 根目录的一条列表请求即可接收 Set-Cookie 中轮换的 __puus。
        let query = [
            ("pdir_fid", "0".into()),
            ("_page", "1".into()),
            ("_size", "1".into()),
        ];
        if api.get(FILE_SORT, &query).is_err() {
            ctx.log(LogLevel::Warn, "夸克下载会话刷新失败，继续申请新链接");
        }
    }
    download_url_of(api, fid)
}

fn cmd_download(ctx: &Context, api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let path = need(argv, 1, "path")?;
    let dest = opt(argv, 2);
    let e = api.resolve(path)?;
    if e.dir {
        return Err(AppError::InvalidInput(
            "不能下载目录，请选择单个文件".into(),
        ));
    }
    let first_url = download_url_of(api, &e.fid)?;
    if dest.is_empty() {
        return Ok(ok(
            "Download URL retrieved successfully",
            json!({ "fid": e.fid, "path": e.path, "download_url": first_url }),
        ));
    }
    let dir = Path::new(dest);
    if !dir.is_dir() {
        std::fs::create_dir_all(dir)?;
    }
    let local = unique_path(dir, &e.name);
    ctx.log(
        LogLevel::Info,
        format!(
            "开始下载：{} → {}（{}）",
            e.path,
            local.display(),
            human_bytes(e.size.max(0) as u64)
        ),
    );
    let mut resp = open_download_with_retry(
        ctx,
        &first_url,
        |status| reissue_download(ctx, api, &e.fid, status),
        |url| open_download(api, url),
    )?;
    let mut f = std::fs::File::create(&local)?;
    let mut buf = [0u8; 256 * 1024];
    let mut total = 0u64;
    let size_bytes = e.size.max(0) as u64;
    let started = std::time::Instant::now();
    let mut next_tick = 256u64 * 1024;
    loop {
        if ctx.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        let n = resp.read(&mut buf)?;
        if n == 0 {
            break;
        }
        f.write_all(&buf[..n])?;
        total += n as u64;
        if total >= next_tick {
            let secs = started.elapsed().as_secs_f64().max(0.05);
            let speed = (total as f64 / secs) as u64;
            ctx.tick(
                total,
                Some(size_bytes),
                format!(
                    "下载中 · {} / {} · {}/s",
                    human_bytes(total),
                    human_bytes(size_bytes),
                    human_bytes(speed)
                ),
            );
            next_tick += 256 * 1024;
        }
    }
    f.flush()?;
    ctx.log(
        LogLevel::Info,
        format!("下载完成：{}（{} 字节）", local.display(), total),
    );
    Ok(ok(
        "File downloaded successfully",
        json!({ "local_path": local.to_string_lossy(), "path": e.path }),
    ))
}

fn human_bytes(n: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", units[i])
    }
}

/// 已校验的网盘上传目标（≤4 字段领域值对象）。
struct UploadTarget {
    dpath: String,
    file_name: String,
    pdir_fid: String,
}

/// 源内容大小与摘要。
struct UploadDigest {
    size: u64,
    md5: String,
    sha1: String,
    mime: String,
}

/// 一次上传所需的稳定上下文（≤4 字段），避免核心上传函数参数膨胀。
struct UploadJob<'a> {
    ctx: &'a Context,
    api: &'a Api,
    target: UploadTarget,
    digest: UploadDigest,
}

/// 校验上传目标路径：确保父目录存在、目标不是目录、同名文件按“跳过”处理。
/// 返回目标信息，或已存在时的 SKIPPED 信封。
fn prepare_upload_dest(api: &Api, dest: &str) -> Result<(UploadTarget, Option<Value>), AppError> {
    let dpath = normalize_path(dest);
    if dpath.ends_with('/') || is_root(&dpath) {
        return Err(AppError::InvalidArg(
            "目标必须是完整文件路径（含文件名），不能是目录".into(),
        ));
    }
    let (parent_raw, file_name) = match dpath.rfind('/') {
        Some(0) => ("/".to_string(), dpath[1..].to_string()),
        Some(i) => (dpath[..i].to_string(), dpath[i + 1..].to_string()),
        None => ("/".to_string(), dpath.clone()),
    };
    let (pdir_fid, parent_display) = ensure_dir(api, &parent_raw)?;
    // policy=skip：同名已存在时不静默覆盖，回 SKIPPED 让 apps.rs 转成明确错误。
    if api
        .list_by_fid(&pdir_fid, &parent_display)?
        .iter()
        .any(|e| e.name == file_name)
    {
        return Ok((
            UploadTarget {
                dpath: dpath.clone(),
                file_name,
                pdir_fid,
            },
            Some(json!({
                "success": true,
                "code": "SKIPPED",
                "message": format!("文件已存在，跳过上传: {dpath}"),
                "data": {},
            })),
        ));
    }
    Ok((
        UploadTarget {
            dpath,
            file_name,
            pdir_fid,
        },
        None,
    ))
}

/// 流式读取一遍并计算 MD5 / SHA1（不把整个内容读进内存）。
fn hash_reader(reader: &mut dyn Read, ctx: &Context) -> Result<(u64, String, String), AppError> {
    let mut md5 = Md5::new();
    let mut sha = Sha1::new();
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        if ctx.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(_) if ctx.is_cancelled() => return Err(AppError::Cancelled),
            Err(e) => return Err(AppError::Io(e)),
        };
        if n == 0 {
            break;
        }
        md5.update(&buf[..n]);
        sha.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex(&md5.finalize()), hex(&sha.finalize())))
}

/// 尽力填满一个分片缓冲区（网络流一次 read 经常只返回部分字节）。
/// 每次底层 read 返回后检查取消，网络慢速发送时也能及时停下。
fn read_chunk(reader: &mut dyn Read, buf: &mut [u8], ctx: &Context) -> Result<usize, AppError> {
    let mut filled = 0usize;
    while filled < buf.len() {
        if ctx.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) if ctx.is_cancelled() => return Err(AppError::Cancelled),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(AppError::Io(e)),
        }
    }
    Ok(filled)
}

/// 已算出源文件大小与 MD5/SHA1 后，执行夸克上传：
/// `pre → hash（秒传）→ 未命中时再按分片 PUT → CompleteMultipartUpload → finish`。
///
/// `open_second` 只在未命中秒传时调用，必须返回一个可顺序读出与第一遍完全相同内容的流。
/// `verify_second` 为真时会在分片上传过程中再算一次 MD5/SHA1，并在 commit 前核对，
/// 防止 URL 两次读取之间内容变化。全程不写本机磁盘。
fn upload_after_hash<R: Read>(
    job: UploadJob<'_>,
    mut open_second: impl FnMut() -> Result<R, AppError>,
    verify_second: bool,
) -> Result<Value, AppError> {
    let UploadJob {
        ctx,
        api,
        target,
        digest,
    } = job;
    let UploadTarget {
        dpath,
        file_name,
        pdir_fid,
    } = target;
    let UploadDigest {
        size,
        md5: md5_hex,
        sha1: sha1_hex,
        mime,
    } = digest;
    let stamp = now_ms();
    let pre_v = api.post(
        "/1/clouddrive/file/upload/pre",
        &[],
        json!({
            "ccp_hash_update": true,
            "parallel_upload": true,
            "dir_name": "",
            "file_name": file_name,
            "format_type": mime,
            "mimeType": mime,
            "l_created_at": stamp,
            "l_updated_at": stamp,
            "pdir_fid": pdir_fid,
            "size": size,
        }),
    )?;
    let pre = data_of(&pre_v)?;
    let meta = pre_v.get("metadata").cloned().unwrap_or(json!({}));
    let part_size = meta
        .get("part_size")
        .map(as_i64)
        .filter(|n| *n >= 64 && *n % 64 == 0)
        .unwrap_or(PART_SIZE as i64) as usize;
    let task_id = as_str(pre.get("task_id").unwrap_or(&Value::Null));
    let bucket = as_str(pre.get("bucket").unwrap_or(&Value::Null));
    let obj_key = as_str(pre.get("obj_key").unwrap_or(&Value::Null));
    let upload_id = as_str(pre.get("upload_id").unwrap_or(&Value::Null));
    let upload_url = as_str(pre.get("upload_url").unwrap_or(&Value::Null));
    let auth_info = pre.get("auth_info").cloned().unwrap_or(json!({}));
    let callback = pre.get("callback").cloned().unwrap_or(json!({}));
    if task_id.is_empty() || bucket.is_empty() || obj_key.is_empty() || upload_id.is_empty() {
        return Err(err("upload/pre 返回的参数不完整"));
    }
    let host = upload_url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let oss_root = format!("https://{bucket}.{host}/{obj_key}");

    let hash_v = api.post(
        "/1/clouddrive/file/update/hash",
        &[],
        json!({ "md5": md5_hex, "sha1": sha1_hex, "task_id": task_id }),
    )?;
    let instant = as_bool(data_of(&hash_v)?.get("finish").unwrap_or(&Value::Null)).unwrap_or(false);

    let oss = oss_client()?;
    let mut etags: Vec<(usize, String)> = Vec::new();
    let mut state = Sha1State::new();
    if !instant {
        let mut reader = open_second()?;
        let mut verify_md5 = Md5::new();
        let mut verify_sha = Sha1::new();
        let mut verify_total = 0u64;
        let mut part = 1usize;
        let mut chunk = vec![0u8; part_size];
        loop {
            if ctx.is_cancelled() {
                return Err(AppError::Cancelled);
            }
            let n = read_chunk(&mut reader, &mut chunk, ctx)?;
            if n == 0 {
                break;
            }
            let data = chunk[..n].to_vec();
            verify_md5.update(&data);
            verify_sha.update(&data);
            verify_total = verify_total.saturating_add(n as u64);
            // 第 N 片的 HashCtx 是「前 N-1 片都喂完」的 SHA1 中间态。
            let ctx_b64 = if part >= 2 {
                let hc = serde_json::to_vec(&state.hash_ctx())?;
                Some(b64(&hc))
            } else {
                None
            };
            state.update(&data);
            let date = http_date();
            let mut auth_meta = format!("PUT\n\n{mime}\n{date}\n");
            if let Some(c) = &ctx_b64 {
                auth_meta.push_str(&format!("X-Oss-Hash-Ctx:{c}\n"));
            }
            auth_meta.push_str(&format!(
                "x-oss-date:{date}\nx-oss-user-agent:{UA_OSS}\n/{bucket}/{obj_key}?partNumber={part}&uploadId={upload_id}"
            ));
            let auth_v = api.post(
                "/1/clouddrive/file/upload/auth",
                &[],
                json!({ "auth_info": auth_info, "auth_meta": auth_meta, "task_id": task_id }),
            )?;
            let auth_key = as_str(data_of(&auth_v)?.get("auth_key").unwrap_or(&Value::Null));
            if auth_key.is_empty() {
                return Err(err(format!("第 {part} 片没拿到 auth_key")));
            }
            let put_url = format!("{oss_root}?partNumber={part}&uploadId={upload_id}");
            let mut hdrs: Vec<(&str, String)> = vec![
                ("Authorization", auth_key),
                ("Content-Type", mime.to_string()),
                ("Date", date.clone()),
                ("x-oss-date", date.clone()),
                ("x-oss-user-agent", UA_OSS.to_string()),
            ];
            if let Some(c) = &ctx_b64 {
                hdrs.push(("X-Oss-Hash-Ctx", c.clone()));
            }
            let mut resp = oss_send(&oss, "PUT", &put_url, &hdrs, Some(data))?;
            let st = resp.status();
            let mut etag = resp
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .trim_matches('"')
                .to_string();
            if !st.is_success() {
                let mut body = String::new();
                let _ = resp.read_to_string(&mut body);
                if st.as_u16() == 409 && body.contains("PartAlreadyExist") {
                    etag = body
                        .split("<PartEtag>")
                        .nth(1)
                        .and_then(|s| s.split("</PartEtag>").next())
                        .unwrap_or("")
                        .trim_matches('"')
                        .to_string();
                } else {
                    return Err(err(format!(
                        "第 {part} 片上传失败（HTTP {st}）：{}",
                        clip_utf8(&body, 300)
                    )));
                }
            }
            if etag.is_empty() {
                return Err(err(format!("第 {part} 片没有 ETag")));
            }
            etags.push((part, etag));
            let sent = part as u64 * part_size as u64;
            ctx.tick(
                sent.min(size),
                Some(size),
                format!(
                    "上传中 · {} / {}",
                    human_bytes(sent.min(size)),
                    human_bytes(size)
                ),
            );
            part += 1;
            if n < part_size {
                break;
            }
        }
        if verify_second {
            let m = hex(&verify_md5.finalize());
            let s = hex(&verify_sha.finalize());
            if verify_total != size || m != md5_hex || s != sha1_hex {
                return Err(err(
                    "源地址内容在两次读取之间发生变化（大小或校验值不一致），已中止上传",
                ));
            }
        }
        if etags.is_empty() {
            return Err(err("文件为空且无法秒传，已中止"));
        }
        // CompleteMultipartUpload：auth_meta 第二行必须是 Content-MD5(base64)。
        let xml = format!(
            "<CompleteMultipartUpload>{}</CompleteMultipartUpload>",
            etags
                .iter()
                .map(|(i, e)| format!("<Part><PartNumber>{i}</PartNumber><ETag>{e}</ETag></Part>"))
                .collect::<String>()
        );
        let content_md5 = b64(&Md5::digest(xml.as_bytes()));
        let callback_b64 = match &callback {
            Value::String(s) => b64(s.as_bytes()),
            other => b64(&serde_json::to_vec(other)?),
        };
        let date2 = http_date();
        let auth_meta2 = format!(
            "POST\n{content_md5}\napplication/xml\n{date2}\nx-oss-callback:{callback_b64}\nx-oss-date:{date2}\nx-oss-user-agent:{UA_OSS}\n/{bucket}/{obj_key}?uploadId={upload_id}"
        );
        let auth_v2 = api.post(
            "/1/clouddrive/file/upload/auth",
            &[],
            json!({ "auth_info": auth_info, "auth_meta": auth_meta2, "task_id": task_id }),
        )?;
        let auth_key2 = as_str(data_of(&auth_v2)?.get("auth_key").unwrap_or(&Value::Null));
        let commit_url = format!("{oss_root}?uploadId={upload_id}");
        let hdrs2: Vec<(&str, String)> = vec![
            ("Authorization", auth_key2),
            ("Content-Type", "application/xml".into()),
            ("Content-MD5", content_md5),
            ("Referer", "https://pan.quark.cn/".into()),
            ("x-oss-callback", callback_b64),
            ("x-oss-date", date2),
            ("x-oss-user-agent", UA_OSS.to_string()),
        ];
        let mut resp2 = oss_send(&oss, "POST", &commit_url, &hdrs2, Some(xml.into_bytes()))?;
        let st2 = resp2.status();
        if !st2.is_success() {
            let mut body = String::new();
            let _ = resp2.read_to_string(&mut body);
            return Err(err(format!(
                "合并分片失败（HTTP {st2}）：{}",
                clip_utf8(&body, 400)
            )));
        }
    }

    let finish_v = api.post(
        "/1/clouddrive/file/upload/finish",
        &[],
        json!({ "obj_key": obj_key, "task_id": task_id }),
    )?;
    let mut data = data_of(&finish_v)?.as_object().cloned().unwrap_or_default();
    data.entry("size".to_string())
        .or_insert_with(|| json!(size));
    data.entry("md5".to_string())
        .or_insert_with(|| json!(md5_hex));
    data.entry("sha1".to_string())
        .or_insert_with(|| json!(sha1_hex));
    data.entry("format_type".to_string())
        .or_insert_with(|| json!(mime));
    data.entry("task_id".to_string())
        .or_insert_with(|| json!(task_id));
    data.entry("finish".to_string())
        .or_insert_with(|| json!(true));
    let msg = if instant {
        "上传完成（秒传）"
    } else {
        "上传完成"
    };
    ctx.log(
        LogLevel::Info,
        format!("{msg}：{dpath}（{}）", human_bytes(size)),
    );
    Ok(ok(msg, Value::Object(data)))
}

/// 上传本机文件。
fn cmd_upload(ctx: &Context, api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let src = need(argv, 1, "file")?;
    let dest = need(argv, 2, "dest")?;
    let file = Path::new(src);
    if !file.is_file() {
        return Err(AppError::InvalidInput(format!(
            "本机文件不存在或不是文件：{src}"
        )));
    }
    let (target, skipped) = prepare_upload_dest(api, dest)?;
    if let Some(v) = skipped {
        return Ok(v);
    }
    // 第一遍：流式算摘要（不把整个文件读进内存）。
    let mut f = std::fs::File::open(file)?;
    let (size, md5_hex, sha1_hex) = hash_reader(&mut f, ctx)?;
    drop(f);
    let mime = mime_of(&target.file_name);
    let path = file.to_path_buf();
    upload_after_hash(
        UploadJob {
            ctx,
            api,
            target,
            digest: UploadDigest {
                size,
                md5: md5_hex,
                sha1: sha1_hex,
                mime,
            },
        },
        move || Ok::<_, AppError>(std::fs::File::open(&path)?),
        false,
    )
}

const SOURCE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const SOURCE_CHUNK: usize = 64 * 1024;
const SOURCE_QUEUE: usize = 8;

/// 把阻塞的 HTTP 响应读取放到工作线程，经有界 channel 交给主线程。
/// 这样慢速/卡住的源站不会让取消按钮失效；空闲超过 30 秒则报读取超时。
/// channel 有界（8 块 × 64 KiB），不会把整个文件缓冲进内存。
struct SourceBuffer {
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
}

struct SourceTiming {
    last_data: Instant,
    idle_timeout: Duration,
}

struct SourceReader<'a> {
    rx: Receiver<Result<Vec<u8>, String>>,
    ctx: &'a Context,
    buffer: SourceBuffer,
    timing: SourceTiming,
}

impl Read for SourceReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.buffer.pos < self.buffer.buf.len() {
                let n = (self.buffer.buf.len() - self.buffer.pos).min(out.len());
                out[..n].copy_from_slice(&self.buffer.buf[self.buffer.pos..self.buffer.pos + n]);
                self.buffer.pos += n;
                return Ok(n);
            }
            if self.buffer.eof {
                return Ok(0);
            }
            if self.ctx.is_cancelled() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "已取消",
                ));
            }
            match self.rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Ok(chunk)) => {
                    if chunk.is_empty() {
                        self.buffer.eof = true;
                        return Ok(0);
                    }
                    self.timing.last_data = Instant::now();
                    self.buffer.buf = chunk;
                    self.buffer.pos = 0;
                }
                Ok(Err(message)) => {
                    return Err(std::io::Error::other(message));
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.timing.last_data.elapsed() >= self.timing.idle_timeout {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!(
                                "源地址超过 {} 秒没有返回数据",
                                self.timing.idle_timeout.as_secs()
                            ),
                        ));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "源地址连接意外中断",
                    ));
                }
            }
        }
    }
}

#[derive(Clone)]
struct SourceHeaders {
    cookie: Option<reqwest::header::HeaderValue>,
    referer: Option<reqwest::header::HeaderValue>,
}

fn spawn_source_reader<'a>(
    ctx: &'a Context,
    client: Client,
    url: Url,
    headers: SourceHeaders,
) -> Result<SourceReader<'a>, AppError> {
    let (tx, rx) = sync_channel::<Result<Vec<u8>, String>>(SOURCE_QUEUE);
    let SourceHeaders { cookie, referer } = headers;
    std::thread::Builder::new()
        .name("upload-url-source".into())
        .spawn(move || {
            let mut req = client
                .get(url)
                .header("Accept", "*/*")
                .header("Accept-Encoding", "identity");
            if let Some(h) = &cookie {
                req = req.header(reqwest::header::COOKIE, h.clone());
            }
            if let Some(h) = &referer {
                req = req.header(reqwest::header::REFERER, h.clone());
            }
            let mut resp = match req.send() {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(Err(format!("请求源地址失败：{e}")));
                    return;
                }
            };
            if !resp.status().is_success() {
                let st = resp.status();
                let mut body = String::new();
                let _ = resp.take(400).read_to_string(&mut body);
                let _ = tx.send(Err(format!(
                    "源地址返回 HTTP {st}：{}",
                    clip_utf8(body.trim(), 300)
                )));
                return;
            }
            let mut buf = vec![0u8; SOURCE_CHUNK];
            loop {
                match resp.read(&mut buf) {
                    Ok(0) => {
                        let _ = tx.send(Ok(Vec::new()));
                        break;
                    }
                    Ok(n) => {
                        if tx.send(Ok(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("读取源地址失败：{e}")));
                        break;
                    }
                }
            }
        })
        .map_err(|e| err(format!("启动源地址读取线程失败：{e}")))?;
    Ok(SourceReader {
        rx,
        ctx,
        buffer: SourceBuffer {
            buf: Vec::new(),
            pos: 0,
            eof: false,
        },
        timing: SourceTiming {
            last_data: Instant::now(),
            idle_timeout: SOURCE_IDLE_TIMEOUT,
        },
    })
}

/// 只允许 http/https；拒绝 file:// / data: 等本地协议。
fn parse_source_url(raw: &str) -> Result<Url, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::InvalidArg("URL 不能为空".into()));
    }
    let u = Url::parse(trimmed).map_err(|e| AppError::InvalidArg(format!("URL 无效：{e}")))?;
    match u.scheme() {
        "http" | "https" => {}
        other => {
            return Err(AppError::InvalidArg(format!(
                "只支持 http/https URL，不支持 {other}://"
            )))
        }
    }
    if u.host_str().unwrap_or("").is_empty() {
        return Err(AppError::InvalidArg("URL 缺少主机名".into()));
    }
    Ok(u)
}

fn optional_header(
    raw: &str,
    label: &str,
) -> Result<Option<reqwest::header::HeaderValue>, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    reqwest::header::HeaderValue::from_str(trimmed)
        .map(Some)
        .map_err(|_| AppError::InvalidInput(format!("{label} 含有无效字符")))
}

/// 日志里只保留协议、主机与路径，避免把 URL 查询串里的临时签名/令牌写进日志。
fn redact_url(u: &Url) -> String {
    format!(
        "{}://{}{}",
        u.scheme(),
        u.host_str().unwrap_or(""),
        u.path()
    )
}

/// 无落盘 URL 直传：HTTP 流边读边算校验，未命中秒传时重新打开同一 URL 流式分片上传。
/// 全程不写本机临时文件；源站需要登录态时可额外传 Cookie / Referer 请求头。
fn cmd_upload_url(ctx: &Context, api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let url_raw = need(argv, 1, "url")?;
    let dest = need(argv, 2, "dest")?;
    let url = parse_source_url(url_raw)?;
    let cookie = optional_header(opt(argv, 3), "Cookie 请求头")?;
    let referer = optional_header(opt(argv, 4), "Referer 请求头")?;
    let (target, skipped) = prepare_upload_dest(api, dest)?;
    if let Some(v) = skipped {
        return Ok(v);
    }
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::limited(10))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(6 * 3600))
        .user_agent(UA_DL)
        .build()
        .map_err(|e| err(format!("构建源地址 HTTP 客户端失败：{e}")))?;
    let headers = SourceHeaders { cookie, referer };
    ctx.log(
        LogLevel::Info,
        format!(
            "无落盘上传：流式读取 {} → {}（不写入本机磁盘）",
            redact_url(&url),
            target.dpath
        ),
    );
    let open_reader = || spawn_source_reader(ctx, client.clone(), url.clone(), headers.clone());
    let mut first = open_reader()?;
    let (size, md5_hex, sha1_hex) = hash_reader(&mut first, ctx)?;
    drop(first);
    let mime = mime_of(&target.file_name);
    upload_after_hash(
        UploadJob {
            ctx,
            api,
            target,
            digest: UploadDigest {
                size,
                md5: md5_hex,
                sha1: sha1_hex,
                mime,
            },
        },
        open_reader,
        true,
    )
}

fn cmd_share(api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let path = need(argv, 1, "path")?;
    let days = if opt(argv, 2).is_empty() {
        "1"
    } else {
        opt(argv, 2)
    };
    let with_code = matches!(opt(argv, 3), "true" | "1" | "yes");
    let expired_type = match days {
        "0" => 1,
        "1" => 2,
        "7" => 3,
        "30" => 4,
        _ => {
            return Err(AppError::InvalidArg(format!(
                "有效期只能是 0 / 1 / 7 / 30 天，收到 {days} 天"
            )))
        }
    };
    let e = api.resolve(path)?;
    let title = if e.name.is_empty() {
        path.to_string()
    } else {
        e.name.clone()
    };
    let url_type = if with_code { 2 } else { 1 };
    let mut body = json!({
        "fid_list": [e.fid],
        "title": title,
        "url_type": url_type,
        "expired_type": expired_type,
    });
    let passcode: String;
    if with_code {
        // 4 位提取码，和夸克网页一致。
        passcode = (0..4)
            .map(|_| {
                let d = rand::random::<u8>() % 10;
                char::from(b'0' + d)
            })
            .collect();
        body["passcode"] = json!(passcode);
    } else {
        passcode = String::new();
    }
    let v = api.post("/1/clouddrive/share", &[], body)?;
    let d = data_of(&v)?;
    let mut share_id = deep_get(&d, "share_id").map(as_str).unwrap_or_default();
    if share_id.is_empty() {
        if let Some(t) = deep_get(&d, "task_id") {
            let tid = as_str(t);
            if !tid.is_empty() {
                // 超时文案保留 "wait for task complete"，apps.rs::run_share 才会
                // 回查分享列表（夸克对违规文件的异步任务会假报 401）。
                let done = poll_task(api, &tid, &["share_id"], "wait for task complete timeout")?;
                share_id = deep_get(&done, "share_id").map(as_str).unwrap_or_default();
            }
        }
    }
    if share_id.is_empty() {
        return Err(err("wait for task complete: 分享任务没返回 share_id"));
    }
    let link_v = api.post(
        "/1/clouddrive/share/password",
        &[],
        json!({ "share_id": share_id }),
    )?;
    let l = data_of(&link_v)?;
    let share_url = as_str(l.get("share_url").unwrap_or(&Value::Null));
    let pwd_id = as_str(l.get("pwd_id").unwrap_or(&Value::Null));
    let code = as_str(l.get("passcode").unwrap_or(&Value::Null));
    let expires_at = as_i64(l.get("expired_at").unwrap_or(&Value::Null));
    let formatted = if expires_at > 0 {
        format_ts(expires_at)
    } else {
        String::new()
    };
    Ok(ok(
        "Share link created successfully",
        json!({
            "share_url": if share_url.is_empty() { format!("https://pan.quark.cn/s/{pwd_id}") } else { share_url },
            "pwd_id": pwd_id,
            "passcode": if code.is_empty() { passcode } else { code },
            "expires_at": expires_at,
            "expires_at_formatted": formatted,
        }),
    ))
}

fn cmd_share_delete(api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let mut ids: Vec<String> = Vec::new();
    let mut processed_paths: Vec<String> = Vec::new();
    for a in argv.iter().skip(1) {
        if a.is_empty() {
            continue;
        }
        if a.starts_with('/') {
            // 路径参数：反查该文件的分享 ID（与 kuake CLI 一致）。
            let fid = api.resolve(a)?.fid;
            let list = api.get(
                "/1/clouddrive/share/mypage/detail",
                &[
                    ("_page", "1".into()),
                    ("_size", "50".into()),
                    ("_order_field", "created_at".into()),
                    ("_order_type", "desc".into()),
                ],
            )?;
            let d = data_of(&list)?;
            if let Some(arr) = d.get("list").and_then(Value::as_array) {
                for s in arr {
                    let first = as_str(
                        s.get("first_file")
                            .and_then(|f| f.get("fid"))
                            .unwrap_or(&Value::Null),
                    );
                    if first == fid {
                        ids.push(as_str(s.get("share_id").unwrap_or(&Value::Null)));
                        processed_paths.push(a.clone());
                        break;
                    }
                }
            }
        } else {
            ids.push(a.clone());
        }
    }
    ids.retain(|s| !s.is_empty());
    if ids.is_empty() {
        return Err(AppError::InvalidArg("缺少必填参数: share_id".into()));
    }
    let v = api.post(
        "/1/clouddrive/share/delete",
        &[],
        json!({ "share_ids": ids }),
    )?;
    let _ = data_of(&v)?;
    let mut data = json!({ "deleted_share_ids": ids });
    if !processed_paths.is_empty() {
        data["processed_paths"] = json!(processed_paths);
    }
    Ok(ok("Share deleted successfully", data))
}

fn cmd_share_save(api: &Api, argv: &[String]) -> Result<Value, AppError> {
    let link = need(argv, 1, "link")?;
    let (pwd_id, mut passcode) = parse_share_link(link)?;
    let mut dest_dir = "/".to_string();
    // apps.rs::run_share_save 的 argv：arg2 以 / 开头是 dest_dir，否则是提取码；arg3 是 dest_dir。
    for a in argv.iter().skip(2) {
        if a.is_empty() {
            continue;
        }
        if a.starts_with('/') {
            dest_dir = a.clone();
        } else {
            passcode = a.clone();
        }
    }
    let mut extra = Api::dt_t();
    let body = json!({
        "pwd_id": pwd_id.clone(),
        "passcode": passcode.clone(),
        "support_visit_limit_private_share": true,
    });
    let stoken_v = api.post_h("/1/clouddrive/share/sharepage/token", &extra, body.clone())?;
    let stoken = as_str(data_of(&stoken_v)?.get("stoken").unwrap_or(&Value::Null));
    if stoken.is_empty() {
        return Err(err("分享页没有返回 stoken（提取码可能不对或分享已失效）"));
    }
    let to_pdir_fid = api.dest_dir_fid(&dest_dir)?;
    extra.push(("__dt", (100 + rand::random::<u16>() % 900).to_string()));
    extra.push(("__t", now_ms().to_string()));
    // 全量转存：pdir_save_all=true，fid_list / share_token_list 留空。
    let save_v = api.post(
        "/1/clouddrive/share/sharepage/save",
        &extra,
        json!({
            "fid_list": [],
            "share_token_list": [],
            "to_pdir_fid": to_pdir_fid,
            "pwd_id": pwd_id,
            "stoken": stoken,
            "pdir_fid": "0",
            "pdir_save_all": true,
            "exclude_fids": [],
            "scene": "link",
        }),
    );
    let save_v = match save_v {
        Ok(v) => v,
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("41017") || msg.contains("用户禁止转存自己的分享") {
                return Err(err("不能转存自己的分享：夸克禁止把本人创建的分享保存到本人网盘（41017）。请用另一个账号的分享链接，或让对方转存。"));
            }
            return Err(e);
        }
    };
    let save_data = data_of(&save_v)?;
    Ok(ok(
        "Share files saved successfully",
        json!({
            "pwd_id": pwd_id,
            "dest_dir": dest_dir,
            "dest_fid": to_pdir_fid,
            "save_all": true,
            "save_data": save_data,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_body_shapes_match_single_and_batch() {
        let fids = vec!["a".to_string(), "b".to_string()];
        let del = batch_body(&fids, None);
        assert_eq!(del["action_type"], 1);
        assert_eq!(del["exclude_fids"], json!([]));
        assert_eq!(del["filelist"], json!(["a", "b"]));
        assert!(del.get("to_pdir_fid").is_none());
        let mv = batch_body(&fids, Some("0"));
        assert_eq!(mv["to_pdir_fid"], "0");
        assert_eq!(mv["filelist"].as_array().unwrap().len(), 2);
        // 单条命令走同一函数，body 与历史逐字等价
        let one = batch_body(&["x".to_string()], None);
        assert_eq!(one["filelist"], json!(["x"]));
        let one_mv = batch_body(&["x".to_string()], Some("9"));
        assert_eq!(one_mv["filelist"], json!(["x"]));
        assert_eq!(one_mv["to_pdir_fid"], "9");
    }

    #[test]
    fn batch_paths_drops_blanks_and_trims() {
        let raw = vec![
            "  /a  ".to_string(),
            String::new(),
            "   ".to_string(),
            "/b".to_string(),
        ];
        assert_eq!(batch_paths(&raw), vec!["/a", "/b"]);
        assert!(batch_paths(&[]).is_empty());
    }

    #[test]
    fn ensure_accepts_both_envelope_shapes() {
        assert!(ensure(&json!({"success": true, "code": "OK", "data": {}}), "x").is_ok());
        assert!(ensure(
            &json!({"status": 200, "code": 0, "message": "ok", "data": {}}),
            "x"
        )
        .is_ok());
    }

    #[test]
    fn ensure_rejects_failed_envelopes() {
        let a = ensure(
            &json!({"success": false, "code": "AUTH", "message": "expired"}),
            "x",
        );
        assert!(a.is_err());
        assert!(a.unwrap_err().to_string().contains("expired"));
        let b = ensure(
            &json!({"status": 403, "code": 41017, "message": "nope"}),
            "x",
        );
        assert!(b.is_err());
    }

    #[test]
    fn decode_name_unescapes_html_and_percent() {
        assert_eq!(decode_name("a&amp;b%20c"), "a&b c");
        assert_eq!(decode_name("&#39;x&#39;"), "'x'");
    }

    #[test]
    fn normalize_path_and_join_are_stable() {
        assert_eq!(normalize_path(" //a\\\\b// "), "/a/b");
        assert_eq!(normalize_path("/"), "/");
        assert_eq!(normalize_path(""), "/");
        assert_eq!(path_join("/", "x"), "/x");
        assert_eq!(path_join("/a", "b"), "/a/b");
        assert!(is_root("0"));
    }

    #[test]
    fn format_ts_is_beijing_time() {
        // 2026-11-13 23:59:59 +08:00
        let ms = 1794585599000i64;
        assert_eq!(format_ts(ms), "2026-11-13 23:59:59");
        assert_eq!(format_ts(0), "1970-01-01 08:00:00");
    }

    #[test]
    fn parse_share_link_extracts_pwd_and_passcode() {
        let (p, c) = parse_share_link("https://pan.quark.cn/s/abc123def456 提取码 ab12").unwrap();
        assert_eq!(p, "abc123def456");
        assert_eq!(c, "ab12");
        assert!(parse_share_link("https://pan.quark.cn/").is_err());
    }

    #[test]
    fn sha1_state_matches_standard_digest() {
        let mut s = Sha1State::new();
        s.update(b"abc");
        assert_eq!(s.finalize_hex(), "a9993e364706816aba3e25717850c26c9cd0d89d");
        let mut s2 = Sha1State::new();
        s2.update(&vec![b'a'; 1000]);
        let expect = hex(&Sha1::digest(vec![b'a'; 1000]));
        let ctx = s2.hash_ctx();
        assert_eq!(ctx["hash_type"], "sha1");
        assert_eq!(ctx["Nl"], "8000");
        assert_eq!(ctx["Nh"], "0");
        assert_eq!(s2.finalize_hex(), expect);
    }

    #[test]
    fn search_path_stops_at_root() {
        let (p, done) = build_search_path("0", "README.md", 12, |_| unreachable!());
        assert!(done);
        assert_eq!(p, "/README.md");
    }

    #[test]
    fn search_path_walks_ancestors() {
        let chain: HashMap<&str, (&str, &str)> = HashMap::from([
            ("86fe", ("手机备份", "6f29")),
            ("6f29", ("01_迁移备份", "0")),
        ]);
        let (p, done) = build_search_path("86fe", "RESTORE-README.md", 12, |fid| {
            chain
                .get(fid)
                .map(|(n, d)| ((*n).to_string(), (*d).to_string()))
        });
        assert!(done);
        assert_eq!(p, "/01_迁移备份/手机备份/RESTORE-README.md");
    }

    #[test]
    fn search_path_detects_cycle_and_caps_depth() {
        let (_, done) = build_search_path("a", "x.txt", 12, |fid| {
            Some((
                "loop".to_string(),
                if fid == "a" { "b" } else { "a" }.to_string(),
            ))
        });
        assert!(!done);
        let (_, done2) = build_search_path("n0", "x.txt", 2, |fid| {
            let n: usize = fid[1..].parse().unwrap_or(0);
            Some((format!("d{n}"), format!("n{}", n + 1)))
        });
        assert!(!done2);
    }

    #[test]
    fn search_arg_num_defaults_clamps_and_rejects_junk() {
        assert_eq!(arg_num("", 50, 1, 100, "size").unwrap(), 50);
        assert_eq!(arg_num("999", 50, 1, 100, "size").unwrap(), 100);
        assert_eq!(arg_num("0", 1, 1, 1000, "page").unwrap(), 1);
        assert!(arg_num("abc", 1, 1, 1000, "page").is_err());
    }

    #[test]
    fn download_error_auth_expired_is_actionable() {
        let xml = "<?xml version=\"1.0\"?><Error><Code>RequestDeniedByCallback</Code>\
<Message>Callback deny this request reason: require login [auth expired]</Message></Error>";
        let e = download_http_error(reqwest::StatusCode::FORBIDDEN, xml);
        let msg = format!("{e}");
        assert!(msg.contains("短时间重复下载"), "{msg}");
        assert!(msg.contains("稍等 30 秒"), "{msg}");
        assert!(msg.contains("重新扫码登录"), "{msg}");
        assert!(
            !msg.contains("RequestDeniedByCallback"),
            "不该把原始 XML 抛给用户: {msg}"
        );
    }

    #[test]
    fn download_error_other_status_keeps_body() {
        let e = download_http_error(reqwest::StatusCode::NOT_FOUND, "plain missing");
        let msg = format!("{e}");
        assert!(msg.contains("download failed: status 404"), "{msg}");
        assert!(msg.contains("plain missing"), "{msg}");
    }

    #[test]
    fn download_error_precondition_is_actionable() {
        let html = "<html><head><title>412 Precondition Failed</title></head></html>";
        let e = download_http_error(reqwest::StatusCode::PRECONDITION_FAILED, html);
        let msg = format!("{e}");
        assert!(msg.contains("412"), "{msg}");
        assert!(msg.contains("自动重试"), "{msg}");
        assert!(msg.contains("稍后再试"), "{msg}");
        assert!(
            !msg.contains("<!DOCTYPE"),
            "不该把 CDN HTML 抛给用户: {msg}"
        );
    }

    #[test]
    fn retryable_download_status_covers_transient_but_not_client_errors() {
        for code in [403, 408, 412, 425, 429, 500, 502, 503, 504] {
            assert!(
                retryable_download_status(reqwest::StatusCode::from_u16(code).unwrap()),
                "{code} 应该重试"
            );
        }
        for code in [400, 401, 404, 410] {
            assert!(
                !retryable_download_status(reqwest::StatusCode::from_u16(code).unwrap()),
                "{code} 不该重试"
            );
        }
    }

    #[test]
    fn set_cookie_parse_ignores_attributes() {
        assert_eq!(
            parse_set_cookie("__puus=abc123; Path=/; Max-Age=604800; HttpOnly"),
            Some(("__puus".to_string(), "abc123".to_string()))
        );
        assert_eq!(parse_set_cookie("garbage"), None);
    }

    #[test]
    fn merge_cookie_replaces_and_appends() {
        let updates = vec![
            ("ctoken".to_string(), "9".to_string()),
            ("__puus".to_string(), "x".to_string()),
        ];
        assert_eq!(
            merge_cookie("__pus=1; ctoken=2", &updates),
            "__pus=1; ctoken=9; __puus=x"
        );
        assert_eq!(merge_cookie("", &updates), "ctoken=9; __puus=x");
    }

    #[test]
    fn clip_utf8_never_splits_multibyte() {
        let s = "错误".repeat(300); // 每字 3 字节，共 900 字节
        let clipped = clip_utf8(&s, 400);
        assert!(clipped.len() <= 400);
        assert!(std::str::from_utf8(clipped.as_bytes()).is_ok());
        assert!(clipped.chars().all(|c| c == '错' || c == '误'));
        assert_eq!(clip_utf8("short", 400), "short");
    }

    #[test]
    fn download_retry_delay_backs_off_then_gives_up() {
        let p = reqwest::StatusCode::PRECONDITION_FAILED;
        // 412 的 CDN 冷却窗口在 10 秒量级：1.5s → 3s → 6s，第 4 次不再重试
        assert_eq!(download_retry_delay_ms(1, p, ""), Some(1500));
        assert_eq!(download_retry_delay_ms(2, p, ""), Some(3000));
        assert_eq!(download_retry_delay_ms(3, p, ""), Some(6000));
        assert_eq!(download_retry_delay_ms(4, p, ""), None);

        // 403 auth expired：夸克对短时间重复下载也会这么报，冷却更久（3s → 6s → 12s）
        let forbidden = reqwest::StatusCode::FORBIDDEN;
        let auth = "<Error><Message>require login [auth expired]</Message></Error>";
        assert_eq!(download_retry_delay_ms(1, forbidden, auth), Some(3000));
        assert_eq!(download_retry_delay_ms(2, forbidden, auth), Some(6000));
        assert_eq!(download_retry_delay_ms(3, forbidden, auth), Some(12000));
        assert_eq!(download_retry_delay_ms(4, forbidden, auth), None);

        // 其它 403（防盗链等）不该白等
        assert_eq!(download_retry_delay_ms(1, forbidden, "Forbidden"), None);

        // 客户端错误（文件不存在等）不该浪费退避时间
        assert_eq!(
            download_retry_delay_ms(1, reqwest::StatusCode::NOT_FOUND, ""),
            None
        );
    }

    #[test]
    fn download_retries_web_size_limit_with_desktop_request() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let denied =
            r#"{"status":400,"code":23018,"message":"download file size limit[52428800]"}"#;
        let granted =
            r#"{"status":200,"code":0,"data":[{"download_url":"https://example.test/file"}]}"#;
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, reply) in [("400 Bad Request", denied), ("200 OK", granted)] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut headers = String::new();
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    headers.push_str(&line.to_ascii_lowercase());
                }
                let body_len = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .parse::<usize>()
                    .unwrap();
                let mut body = vec![0; body_len];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&body).unwrap(),
                    json!({"fids":["fid"]})
                );
                requests.push(headers);
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
            }
            requests
        });
        let http = Client::builder()
            .user_agent(UA_PC)
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let api = Api {
            http: http.clone(),
            long: http,
            cookie: std::sync::Mutex::new("__puus=test".into()),
        };

        let result = request_download(&api, &base, "fid").unwrap();
        assert_eq!(
            result["data"][0]["download_url"],
            "https://example.test/file"
        );
        let requests = server.join().unwrap();
        assert!(!requests[0].contains("sys=win32"));
        assert!(requests[1].contains("sys=win32"));
        assert!(requests[1].contains(&format!("ve={DESKTOP_DRIVE_VERSION}")));
        assert!(requests[1].contains(&format!("quark-cloud-drive/{DESKTOP_DRIVE_VERSION}")));
    }

    #[test]
    fn download_retry_reissues_url_after_412_and_streams_ok() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        // 本地 CDN 替身：第一次 412（与真实日志同形），第二次 200。
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let server = std::thread::spawn(move || {
            for accepted in listener.incoming().take(2) {
                let Ok(mut stream) = accepted else { continue };
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let n = hits_srv.fetch_add(1, Ordering::SeqCst);
                let (code, body) = if n == 0 {
                    ("412 Precondition Failed", "<html>412</html>")
                } else {
                    ("200 OK", "ok")
                };
                let resp = format!(
                    "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let reissues = Arc::new(AtomicUsize::new(0));
        let reissues_cli = Arc::clone(&reissues);
        let second = format!("http://{addr}/second");
        let (tx, _rx) = std::sync::mpsc::channel();
        let ctx = Context::from_sender(tx);

        let mut resp = open_download_with_retry(
            &ctx,
            &format!("http://{addr}/first"),
            move |status| {
                assert_eq!(status, reqwest::StatusCode::PRECONDITION_FAILED);
                reissues_cli.fetch_add(1, Ordering::SeqCst);
                Ok(second.clone())
            },
            |url| {
                client
                    .get(url)
                    .send()
                    .map_err(|e| err(format!("下载请求失败：{e}")))
            },
        )
        .unwrap();

        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let mut body = String::new();
        resp.read_to_string(&mut body).unwrap();
        assert_eq!(body, "ok", "重试成功后应拿到 200 响应体");
        assert_eq!(reissues.load(Ordering::SeqCst), 1, "412 后应重新申请直链");
        assert_eq!(hits.load(Ordering::SeqCst), 2, "共两次落盘请求");
        server.join().unwrap();
        drop(_rx);
    }

    struct ChunkedReader<'a> {
        data: &'a [u8],
        pos: usize,
        step: usize,
    }

    impl Read for ChunkedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.data.len() || buf.is_empty() {
                return Ok(0);
            }
            let n = self.step.min(buf.len()).min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn hash_reader_streams_short_reads_without_buffering_all() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let ctx = Context::from_sender(tx);
        let mut r = ChunkedReader {
            data: b"abc",
            pos: 0,
            step: 1,
        };
        let (size, md5_hex, sha1_hex) = hash_reader(&mut r, &ctx).unwrap();
        assert_eq!(size, 3);
        assert_eq!(md5_hex, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(sha1_hex, "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn read_chunk_fills_part_buffer_across_short_reads() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let ctx = Context::from_sender(tx);
        let data = b"hello world";
        let mut r = ChunkedReader {
            data,
            pos: 0,
            step: 2,
        };
        let mut out = [0u8; 5];
        assert_eq!(read_chunk(&mut r, &mut out, &ctx).unwrap(), 5);
        assert_eq!(&out, b"hello");
        assert_eq!(read_chunk(&mut r, &mut out, &ctx).unwrap(), 5);
        assert_eq!(&out, b" worl");
        let mut tail = [0u8; 5];
        assert_eq!(read_chunk(&mut r, &mut tail, &ctx).unwrap(), 1);
        assert_eq!(&tail[..1], b"d");
        assert_eq!(read_chunk(&mut r, &mut out, &ctx).unwrap(), 0);
    }

    #[test]
    fn read_chunk_stops_when_cancelled() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let (tx, _rx) = std::sync::mpsc::channel();
        let ctx = Context::new(
            tx,
            Arc::new(AtomicBool::new(true)),
            lilyco::__core::OutputFormat::Human,
        );
        let mut r = ChunkedReader {
            data: b"hello world",
            pos: 0,
            step: 2,
        };
        let mut out = [0u8; 5];
        assert!(matches!(
            read_chunk(&mut r, &mut out, &ctx),
            Err(AppError::Cancelled)
        ));
        assert_eq!(r.pos, 0, "取消后不应继续读取底层流");
    }

    #[test]
    fn source_reader_cancels_and_times_out_without_blocking() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let (tx, _rx) = std::sync::mpsc::channel();
        let ctx = Context::new(
            tx,
            Arc::new(AtomicBool::new(true)),
            lilyco::__core::OutputFormat::Human,
        );
        let (_chunk_tx, chunk_rx) = sync_channel::<Result<Vec<u8>, String>>(1);
        let mut reader = SourceReader {
            rx: chunk_rx,
            ctx: &ctx,
            buffer: SourceBuffer {
                buf: Vec::new(),
                pos: 0,
                eof: false,
            },
            timing: SourceTiming {
                last_data: Instant::now(),
                idle_timeout: Duration::from_secs(30),
            },
        };
        let mut out = [0u8; 8];
        let err = reader.read(&mut out).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);

        let (tx2, _rx2) = std::sync::mpsc::channel();
        let ctx2 = Context::new(
            tx2,
            Arc::new(AtomicBool::new(false)),
            lilyco::__core::OutputFormat::Human,
        );
        let (_keep_open, rx2) = sync_channel::<Result<Vec<u8>, String>>(1);
        let mut reader2 = SourceReader {
            rx: rx2,
            ctx: &ctx2,
            buffer: SourceBuffer {
                buf: Vec::new(),
                pos: 0,
                eof: false,
            },
            timing: SourceTiming {
                last_data: Instant::now(),
                idle_timeout: Duration::from_millis(50),
            },
        };
        let err2 = reader2.read(&mut out).unwrap_err();
        assert_eq!(err2.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn source_url_validation_blocks_local_schemes() {
        assert!(parse_source_url("https://example.com/a.zip?token=x").is_ok());
        assert!(parse_source_url("http://127.0.0.1:8080/x").is_ok());
        for bad in [
            "",
            "file:///etc/passwd",
            "ftp://example.com/a",
            "data:text/plain,hi",
            "https://",
        ] {
            assert!(parse_source_url(bad).is_err(), "{bad} 不应被接受");
        }
    }

    #[test]
    fn redact_url_drops_credentials_and_query() {
        let u =
            parse_source_url("https://user:pass@example.com/dir/a.zip?sign=secret#frag").unwrap();
        assert_eq!(redact_url(&u), "https://example.com/dir/a.zip");
    }

    #[test]
    fn optional_source_headers_trim_and_reject_crlf() {
        assert!(optional_header("", "Cookie").unwrap().is_none());
        assert!(optional_header("  ", "Cookie").unwrap().is_none());
        let v = optional_header(" a=b; c=d ", "Cookie").unwrap().unwrap();
        assert_eq!(v.to_str().unwrap(), "a=b; c=d");
        assert!(optional_header("a=b\r\nX-Evil: 1", "Cookie").is_err());
    }
}
