import { describe, expect, test } from "bun:test";

import {
  collectFromFileList,
  hasDroppedFiles,
  isAbortError,
  isSkippedError,
  type DroppedFile,
} from "@/lib/drop";

function fakeFile(name: string, webkitRelativePath?: string): File {
  const f = new File(["x"], name, { type: "text/plain" }) as File & { webkitRelativePath?: string };
  if (webkitRelativePath !== undefined) f.webkitRelativePath = webkitRelativePath;
  return f;
}

describe("hasDroppedFiles", () => {
  test("types 含 Files 才接管", () => {
    expect(hasDroppedFiles({ types: ["Files"] } as unknown as DataTransfer)).toBe(true);
    expect(hasDroppedFiles({ types: ["text/plain"] } as unknown as DataTransfer)).toBe(false);
    expect(hasDroppedFiles(null)).toBe(false);
  });
});

describe("collectFromFileList", () => {
  test("普通文件用原名作为 relPath", () => {
    const files = [fakeFile("a.txt"), fakeFile("照片.png")];
    const out: DroppedFile[] = collectFromFileList(files);
    expect(out.map((d) => d.relPath)).toEqual(["a.txt", "照片.png"]);
    expect(out[0].name).toBe("a.txt");
    expect(out[0].file).toBe(files[0]);
  });

  test("文件夹选择保留 webkitRelativePath 层级", () => {
    const files = [
      fakeFile("a.jpg", "相册/2026/a.jpg"),
      fakeFile("b.jpg", "相册/b.jpg"),
    ];
    const out = collectFromFileList(files);
    expect(out.map((d) => d.relPath)).toEqual(["相册/2026/a.jpg", "相册/b.jpg"]);
  });

  test("清洗路径段：分隔符、控制字符、点段", () => {
    const files = [
      fakeFile("evil", "../secret.txt"),
      fakeFile("bad", "a/../b.txt"),
      fakeFile("ctrl", "a/\u0001b.txt"),
    ];
    const out = collectFromFileList(files);
    expect(out[0].relPath).toBe("_/secret.txt");
    expect(out[1].relPath).toBe("a/_/b.txt");
    expect(out[2].relPath).toBe("a/_b.txt");
  });

  test("空 FileList 返回空数组", () => {
    expect(collectFromFileList([])).toEqual([]);
  });
});

describe("错误识别", () => {
  test("isSkippedError 识别中文跳过文案", () => {
    expect(isSkippedError(new Error("文件已存在，跳过上传"))).toBe(true);
    expect(isSkippedError(new Error("其它错误"))).toBe(false);
    expect(isSkippedError("文件已存在，跳过上传")).toBe(false);
  });

  test("isAbortError 识别 DOMException 与 Error 两种形态", () => {
    expect(isAbortError(new DOMException("aborted", "AbortError"))).toBe(true);
    expect(isAbortError(Object.assign(new Error("x"), { name: "AbortError" }))).toBe(true);
    expect(isAbortError(new Error("Request aborted"))).toBe(true);
    expect(isAbortError(new Error("其它"))).toBe(false);
  });
});
