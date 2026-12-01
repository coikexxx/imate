import { describe, expect, it } from "vitest";
import { extractSafeRelativeFile, parseInline, parseMarkdownBlocks } from "./markdown";

describe("markdown parser", () => {
  it("parses headings, lists, code fences, blockquotes, and GFM tables", () => {
    const doc = [
      "## 验收结论",
      "",
      "| 指标 | 数值 |",
      "| --- | ---: |",
      "| 最低毛利率 | **54.92%** |",
      "",
      "- 查看 `docs/pricing.md`",
      "- 查看 [文案](docs/copywriting.md)",
      "",
      "> 红线全部达标",
      "",
      "```js",
      "console.log(1);",
      "```",
    ].join("\n");

    const blocks = parseMarkdownBlocks(doc);
    expect(blocks.map((b) => b.type)).toEqual(["heading", "table", "list", "blockquote", "code"]);
    if (blocks[1].type === "table") {
      expect(blocks[1].headers).toEqual(["指标", "数值"]);
      expect(blocks[1].rows).toEqual([["最低毛利率", "**54.92%**"]]);
    }
    if (blocks[4].type === "code") {
      expect(blocks[4].lang).toBe("js");
      expect(blocks[4].code).toBe("console.log(1);");
    }
  });

  it("extracts safe relative workspace paths and rejects escapes or URLs", () => {
    expect(extractSafeRelativeFile("docs/pricing.md")).toBe("docs/pricing.md");
    expect(extractSafeRelativeFile("./src/pricing.mjs#L10-L20")).toBe("src/pricing.mjs");
    expect(extractSafeRelativeFile("../secret.md")).toBeNull();
    expect(extractSafeRelativeFile(".imates/rules/协作规范.md")).toBeNull();
    expect(extractSafeRelativeFile("https://example.com/a.md")).toBeNull();
    expect(extractSafeRelativeFile("npm test")).toBeNull();
  });

  it("tokenizes inline strong, code file chips, and links", () => {
    const tokens = parseInline("已核对 **最终稿** `docs/brief.md` 与 [官网](https://example.com)。");
    expect(tokens).toEqual([
      { type: "text", text: "已核对 " },
      { type: "strong", text: "最终稿" },
      { type: "text", text: " " },
      { type: "code", text: "docs/brief.md", filePath: "docs/brief.md" },
      { type: "text", text: " 与 " },
      { type: "link", label: "官网", href: "https://example.com", filePath: undefined },
      { type: "text", text: "。" },
    ]);
  });
});
