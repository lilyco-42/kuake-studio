//! 最小 HTTP 演示（纯 std TCP，无第三方框架）：
//!   GET  /api/backup/plan  → 本轮计划
//!   POST /api/backup/ack   → {"id":"fav:x","part":0}
//!
//! 正式接进 kuake-studio 的 axum 服务时，把 `plan()` 的结果直接挂到路由即可。
use kc_backup::{plan, Access, CloudItem, Content, Item, ItemId, Kind, Lang, Messages, Parts, Policy, Sha256Hex};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};

fn sha(tag: char) -> Sha256Hex {
    Sha256Hex::from_hex(tag.to_string().repeat(64)).expect("内置示例 sha 必须合法")
}

fn sample(policy: &Policy, lang: Lang) -> String {
    let i18n = Messages::from_toml_str(include_str!("../messages.toml"), lang).expect("messages.toml 必须可解析");
    let items = vec![Item {
        id: ItemId::new("progress:onepiece-1044").expect("示例 id"),
        kind: Kind::Progress,
        content: Content { bytes: 30 << 20, sha256: sha('a') },
        access: Access { last_seen: 1_700_000_000, pinned: false },
    }];
    let cloud = vec![CloudItem {
        id: ItemId::new("fav:chainsaw-002").expect("示例 id"),
        content: Content { bytes: 300 << 20, sha256: sha('b') },
        uploaded_at: 1_699_000_000,
        parts: Parts::new(vec![0, 1]),
    }];
    serde_json::to_string_pretty(&plan(policy, &items, &cloud, &i18n)).expect("计划必须可序列化")
}

fn reply(stream: &mut TcpStream, body: &str) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

fn handle(mut stream: TcpStream, policy: &Policy, lang: Lang) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
    }
    let mut sink = String::new();
    while reader.read_line(&mut sink).is_ok() {
        if sink.trim().is_empty() {
            break;
        }
        sink.clear();
    }
    if request_line.starts_with("GET /api/backup/plan") {
        return reply(&mut stream, &sample(policy, lang));
    }
    if request_line.starts_with("POST /api/backup/ack") {
        return reply(&mut stream, r#"{"ok":true,"note":"落库由调用方实现，本演示只回执"}"#);
    }
    reply(&mut stream, r#"{"error":"unknown route"}"#);
}

fn main() {
    let lang = Lang::parse(&std::env::var("LM_LANG").unwrap_or_default());
    let policy = Policy::load(
        std::env::var("LM_POLICY").unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/backup.toml").to_string()),
    )
    .expect("策略配置必须可加载");
    let port = std::env::var("PORT").unwrap_or_else(|_| "18788".into());
    let addr = format!("127.0.0.1:{port}");
    let listener = TcpListener::bind(&addr).expect("端口被占用？换 PORT 环境变量");
    println!("listening on http://{addr}  (GET /api/backup/plan)");
    for conn in listener.incoming().flatten() {
        handle(conn, &policy, lang);
    }
}
