#!/usr/bin/env bash
# 一条命令跑完整互操作验证：wasm 往返 → 生产实现解 wasm → wasm 解生产实现
set -uo pipefail
cd "$(dirname "$0")/.."
set -e
echo "== 1/3 构建 wasm =="
cargo build --release --lib --target wasm32-unknown-unknown
echo "== 2/3 wasm 自测（顺带生成 from-wasm.kcs）=="
node test/wasm_roundtrip.mjs
echo "== 3/3 生产实现互操作（crypt.rs 快照）=="
cargo run --release --quiet --example xcheck -- test/pair
echo "== 复查方向2：wasm 解生产实现产物 =="
node test/wasm_roundtrip.mjs
