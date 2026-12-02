import { describe, expect, it } from "vitest";
import { parseUnifiedDiff } from "./gitDiff";

describe("parseUnifiedDiff", () => {
  it("解析标准 unified diff 的 hunk 行号、上下文、增删行并跳过头部元数据", () => {
    const sample = [
      "diff --git a/src/calc.rs b/src/calc.rs",
      "index 1111111..2222222 100644",
      "--- a/src/calc.rs",
      "+++ b/src/calc.rs",
      "@@ -10,4 +10,5 @@ pub fn compute() {",
      "     let base = 10;",
      "-    let tax = 1;",
      "+    let tax = 2;",
      "+    let fee = 3;",
      "     base + tax",
      "\\ No newline at end of file",
    ].join("\n");

    const rows = parseUnifiedDiff(sample);
    expect(rows).toEqual([
      { kind: "hunk", oldLine: null, newLine: null, text: "@@ -10,4 +10,5 @@ pub fn compute() {" },
      { kind: "ctx", oldLine: 10, newLine: 10, text: "    let base = 10;" },
      { kind: "del", oldLine: 11, newLine: null, text: "    let tax = 1;" },
      { kind: "add", oldLine: null, newLine: 11, text: "    let tax = 2;" },
      { kind: "add", oldLine: null, newLine: 12, text: "    let fee = 3;" },
      { kind: "ctx", oldLine: 12, newLine: 13, text: "    base + tax" },
      { kind: "meta", oldLine: null, newLine: null, text: "\\ No newline at end of file" },
    ]);
  });

  it("支持新增空起始文件 @@ -0,0 +1,2 @@ 行号从 1 开始递增", () => {
    const sample = ["@@ -0,0 +1,2 @@", "+first", "+second"].join("\n");
    expect(parseUnifiedDiff(sample)).toEqual([
      { kind: "hunk", oldLine: null, newLine: null, text: "@@ -0,0 +1,2 @@" },
      { kind: "add", oldLine: null, newLine: 1, text: "first" },
      { kind: "add", oldLine: null, newLine: 2, text: "second" },
    ]);
  });
});
