import { describe, expect, it } from "vitest";
import { tokenizeCodeLine } from "./codeHighlight";

describe("轻量代码语法分词器", () => {
  it("准确识别关键字、内置类型、字符串、数字与注释，且不把 Rust 生命周期误判为字符串", () => {
    const rust = tokenizeCodeLine("pub fn deduct<'a>(amount: i64) -> Result<(), String> { // 扣费", "src/deduct.rs");
    expect(rust.filter((t) => t.kind === "kw").map((t) => t.text)).toEqual(["pub", "fn"]);
    expect(rust.filter((t) => t.kind === "type").map((t) => t.text)).toEqual(["i64", "Result", "String"]);
    expect(rust.find((t) => t.kind === "cmt")?.text).toBe("// 扣费");
    expect(rust.some((t) => t.kind === "str")).toBe(false);

    const ts = tokenizeCodeLine('const limit = 2000; const msg = "已截断";', "src/fileTree.ts");
    expect(ts.filter((t) => t.kind === "kw").map((t) => t.text)).toEqual(["const", "const"]);
    expect(ts.find((t) => t.kind === "num")?.text).toBe("2000");
    expect(ts.find((t) => t.kind === "str")?.text).toBe('"已截断"');
  });
});
