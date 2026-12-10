//! 打印一份示例计划（JSON），用于前后端联调时对照字段。
use kc_backup::{plan, Access, CloudItem, Content, I18n, Item, ItemId, Kind, Lang, Messages, Parts, Policy, Sha256Hex};

fn sha(tag: char) -> Sha256Hex {
    Sha256Hex::from_hex(tag.to_string().repeat(64)).expect("内置示例 sha 必须合法")
}

fn main() {
    let policy = Policy::from_toml_str(include_str!("../backup.toml")).expect("backup.toml 必须可解析");
    let i18n = Messages::from_toml_str(include_str!("../messages.toml"), Lang::Zh).expect("messages.toml 必须可解析");
    let _: I18n = i18n.clone();

    let items = vec![
        Item {
            id: ItemId::new("progress:onepiece-1044").expect("示例 id"),
            kind: Kind::Progress,
            content: Content { bytes: 30 << 20, sha256: sha('a') },
            access: Access { last_seen: 1_700_000_000, pinned: false },
        },
        Item {
            id: ItemId::new("fav:chainsaw-002").expect("示例 id"),
            kind: Kind::Favorite,
            content: Content { bytes: 300 << 20, sha256: sha('b') },
            access: Access { last_seen: 1_700_000_500, pinned: false },
        },
    ];
    let cloud = vec![CloudItem {
        id: ItemId::new("fav:onepiece-1044").expect("示例 id"),
        content: Content { bytes: 180 << 20, sha256: sha('c') },
        uploaded_at: 1_699_000_000,
        parts: Parts::new(vec![0, 1, 2]),
    }];

    let out = plan(&policy, &items, &cloud, &i18n);
    println!("{}", serde_json::to_string_pretty(&out).expect("计划必须可序列化"));
}
