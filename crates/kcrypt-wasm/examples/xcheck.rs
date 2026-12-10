//! 互操作测试：把 kuake-studio 生产实现（src/crypt.rs 快照）和 wasm 实现放在一起对拍。
//!
//!   cargo run --example xcheck -- test/pair
//!
//! 两个方向都验：
//!   1. 解密 wasm 产出的 from-wasm.kcs，SHA-256 必须与 from-wasm.sha256 一致；
//!   2. 用生产实现加密 from-wasm.plain，写出 from-native.kcs，交给 node 用 wasm 解回来对拍。

use std::path::Path;

mod prod {
    // 生产实现的逐字快照（只去掉文件末尾自带的自测模块）
    include!("../test/prod_crypt_snapshot.rs");
}

fn main() {
    let dir = std::env::args().nth(1).unwrap_or_else(|| "test/pair".to_string());
    let d = Path::new(&dir);
    let pass = std::fs::read_to_string(d.join("secret.txt")).expect("缺 secret.txt");
    let pass = pass.trim();
    let want_sha = std::fs::read_to_string(d.join("from-wasm.sha256")).expect("缺 from-wasm.sha256");

    // 方向 1：wasm 加密 -> 生产实现解密
    let out_dir = d.join("native-out");
    std::fs::create_dir_all(&out_dir).unwrap();
    let out = prod::decrypt_file(&d.join("from-wasm.kcs"), Some(&out_dir), pass, None)
        .expect("生产实现解不开 wasm 产物");
    println!("  生产实现解出的文件：{}", out.display());
    let got = sha256_file(&out);
    let ok1 = got == want_sha.trim();
    println!(
        "{}  方向1 wasm→native：sha256 {}",
        if ok1 { "PASS" } else { "FAIL" },
        &got[..16]
    );
    if !ok1 {
        println!("  期望 {}", want_sha.trim());
        std::process::exit(1);
    }
    let hdr = prod::read_header(&d.join("from-wasm.kcs")).expect("读头失败");
    println!(
        "  生产实现读到的头：kdf_iters={} chunk={} pt_len={} name={}",
        hdr.kdf_iters, hdr.chunk, hdr.pt_len, hdr.name
    );

    // 方向 2：生产实现加密 -> 留给 node 用 wasm 解
    let plain = d.join("from-wasm.plain");
    let enc = d.join("from-native.kcs");
    let m = prod::encrypt_file_as(&plain, &enc, "原生加密 02.cbz", pass, None).expect("生产实现加密失败");
    println!("PASS  方向2 native：加密完成（{} 块）-> from-native.kcs（等 node 用 wasm 解）", m);

    let sha_plain = sha256_file(&plain);
    std::fs::write(d.join("native-plain.sha256"), &sha_plain).unwrap();
    println!("全部通过（native 侧）");
}

fn sha256_file(p: &Path) -> String {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(p).expect("读文件失败");
    let mut h = Sha256::new();
    h.update(&bytes);
    format!("{:x}", h.finalize())
}
