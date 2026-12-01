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
      { type: "strong", text: "最终稿", children: [{ type: "text", text: "最终稿" }] },
      { type: "text", text: " " },
      { type: "code", text: "docs/brief.md", filePath: "docs/brief.md" },
      { type: "text", text: " 与 " },
      { type: "link", label: "官网", href: "https://example.com", filePath: undefined },
      { type: "text", text: "。" },
    ]);
  });

  it("handles fenced code blocks with non-alphanumeric language tags without inverting parsing", () => {
    const doc = [
      "```c++",
      "int main() { return 0; }",
      "```",
      "",
      "这是一段紧随其后的正常正文。",
      "",
      '```ts title="demo.ts"',
      "const x = 1;",
      "```",
    ].join("\n");

    const blocks = parseMarkdownBlocks(doc);
    expect(blocks).toEqual([
      { type: "code", lang: "c++", code: "int main() { return 0; }" },
      { type: "paragraph", text: "这是一段紧随其后的正常正文。" },
      { type: "code", lang: "ts", code: "const x = 1;" },
    ]);
  });

  it("parses nested bold/italic containing inline code, links, and em", () => {
    const tokens = parseInline(
      "请查看 **`docs/pricing.md`**、**[定价方案](docs/pricing.md)** 以及 **bold *and* bold**。",
    );
    expect(tokens).toEqual([
      { type: "text", text: "请查看 " },
      {
        type: "strong",
        text: "`docs/pricing.md`",
        children: [{ type: "code", text: "docs/pricing.md", filePath: "docs/pricing.md" }],
      },
      { type: "text", text: "、" },
      {
        type: "strong",
        text: "[定价方案](docs/pricing.md)",
        children: [{ type: "link", label: "定价方案", href: "docs/pricing.md", filePath: "docs/pricing.md" }],
      },
      { type: "text", text: " 以及 " },
      {
        type: "strong",
        text: "bold *and* bold",
        children: [
          { type: "text", text: "bold " },
          { type: "em", text: "and", children: [{ type: "text", text: "and" }] },
          { type: "text", text: " bold" },
        ],
      },
      { type: "text", text: "。" },
    ]);
  });

  it("resolves subdirectory relative links against basePath and rejects escapes or ignored dirs", () => {
    const base = "docs/guide/intro.md";
    expect(extractSafeRelativeFile("./detail.md", base)).toBe("docs/guide/detail.md");
    expect(extractSafeRelativeFile("../README.md", base)).toBe("docs/README.md");
    expect(extractSafeRelativeFile("../../README.md", base)).toBe("README.md");
    expect(extractSafeRelativeFile("../../../secret.md", base)).toBeNull();
    expect(extractSafeRelativeFile("../../.git/config.ini", base)).toBeNull();
    expect(extractSafeRelativeFile("../../NODE_MODULES/pkg/README.md", base)).toBeNull();
    expect(extractSafeRelativeFile("../../target/report.md", base)).toBeNull();
    expect(extractSafeRelativeFile("../../dist/index.html", base)).toBeNull();
    expect(extractSafeRelativeFile("../../.venv/readme.txt", base)).toBeNull();
    expect(extractSafeRelativeFile("../../__pycache__/a.py", base)).toBeNull();
    expect(extractSafeRelativeFile("../../.idea/misc.xml", base)).toBeNull();

    const tokens = parseInline("见 [详情](./detail.md) 与 [上级](../README.md)", base);
    expect(tokens[1]).toMatchObject({ type: "link", filePath: "docs/guide/detail.md" });
    expect(tokens[3]).toMatchObject({ type: "link", filePath: "docs/README.md" });
  });

  it("handles spaces, URL-encoded Chinese, Windows backslashes, and rejects shell commands", () => {
    expect(extractSafeRelativeFile("docs/双12 方案.md")).toBe("docs/双12 方案.md");
    expect(extractSafeRelativeFile("docs/%E5%8F%8C12%20%E6%96%B9%E6%A1%88.md")).toBe("docs/双12 方案.md");
    expect(extractSafeRelativeFile("docs\\pricing.md")).toBe("docs/pricing.md");
    expect(extractSafeRelativeFile("  docs/pricing.md  ")).toBeNull();
    expect(extractSafeRelativeFile("cat docs/pricing.md")).toBeNull();
    expect(extractSafeRelativeFile("docs/a.md | grep foo")).toBeNull();
    expect(extractSafeRelativeFile("node src/pricing.mjs")).toBeNull();
    expect(extractSafeRelativeFile("docs/%2e%2e/%2e%2e/secret.md")).toBeNull();
  });

  it("supports escaped pipes in tables, compact separators, h5/h6, balanced-paren URLs, ordered list start and nested lists", () => {
    const doc = [
      "##### 五级标题",
      "###### 六级标题",
      "",
      "| 条件 | 表达式 |",
      "|--|--|",
      "| 或运算 | a \\| b |",
      "",
      "2. 第二项",
      "   - 子项 A",
      "   - 子项 B",
      "3. 第三项",
    ].join("\n");

    const blocks = parseMarkdownBlocks(doc);
    expect(blocks[0]).toEqual({ type: "heading", level: 5, text: "五级标题" });
    expect(blocks[1]).toEqual({ type: "heading", level: 6, text: "六级标题" });
    expect(blocks[2]).toEqual({
      type: "table",
      headers: ["条件", "表达式"],
      rows: [["或运算", "a | b"]],
    });
    expect(blocks[3]).toMatchObject({
      type: "list",
      ordered: true,
      start: 2,
      items: ["第二项", "第三项"],
    });
    if (blocks[3].type === "list") {
      expect(blocks[3].nestedItems?.[0].children?.[0]).toMatchObject({
        type: "list",
        ordered: false,
        items: ["子项 A", "子项 B"],
      });
    }

    const wiki = parseInline("详见 [Rust](https://en.wikipedia.org/wiki/Rust_(programming_language))。");
    expect(wiki).toEqual([
      { type: "text", text: "详见 " },
      {
        type: "link",
        label: "Rust",
        href: "https://en.wikipedia.org/wiki/Rust_(programming_language)",
        filePath: undefined,
      },
      { type: "text", text: "。" },
    ]);
  });
});
