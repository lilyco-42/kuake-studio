// 一次性把现有 ROWS 导成 TOML（之后 TOML 就是唯一数据源，这个脚本留作迁移工具）。
import { ROWS } from "../src/lib/i18n-dict";

const esc = (s: string) => s.replace(/\\/g, "\\\\").replace(/"/g, '\\"').replace(/\n/g, "\\n");
const parts = [
  "# 界面文案唯一数据源（zh / en 成对出现，键集天然一致）。",
  "# 改文案只改这里，然后 `bun run i18n:gen` 重新生成 src/lib/i18n-dict.ts。",
  "# 约束：中英文的 {占位符} 必须一致；英文值不得含中文（见 src/lib/i18n-dict.test.ts）。",
  "",
];
for (const [key, zh, en] of ROWS) {
  parts.push("[[message]]", `key = "${esc(key)}"`, `zh = "${esc(zh)}"`, `en = "${esc(en)}"`, "");
}
await Bun.write("locales/messages.toml", parts.join("\n"));
console.log(`wrote ${ROWS.length} rows`);
