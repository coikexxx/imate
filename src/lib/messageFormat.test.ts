import { describe, expect, it } from "vitest";
import { formatWorkspacePaths } from "./messageFormat";

describe("formatWorkspacePaths", () => {
  it("folds macOS file:// and /private/tmp alias links into clean relative paths", () => {
    const folder = "/tmp/imates-demo/ecommerce";
    const input =
      "已完成 [pricing.md](file:///private/tmp/imates-demo/ecommerce/docs/pricing.md) 和 [活动文案](/private/tmp/imates-demo/ecommerce/docs/copywriting.md#L12-L20)。";
    expect(formatWorkspacePaths(input, folder)).toBe(
      "已完成 `docs/pricing.md` 和 活动文案（`docs/copywriting.md#L12-L20`）。",
    );
  });

  it("folds Windows file:///C:/ links and bare file:// URLs", () => {
    const folder = "C:\\Users\\alice\\work\\finance";
    const input = "交付文件：file:///C:/Users/alice/work/finance/docs/battery-brief.md，详见[快报](file:///C:/Users/alice/work/finance/docs/battery-brief.md)。";
    expect(formatWorkspacePaths(input, folder)).toBe(
      "交付文件：`docs/battery-brief.md`，详见快报（`docs/battery-brief.md`）。",
    );
  });

  it("preserves external https URLs and paths outside the workspace", () => {
    const folder = "/tmp/imates-demo/legal";
    const input = "参考 [官网](https://example.com/a) 与 [外部文件](/tmp/other/doc.md)。";
    expect(formatWorkspacePaths(input, folder)).toBe(input);
  });

  it("returns original text unchanged when folderPath is empty", () => {
    const input = "参见 [doc.md](file:///tmp/a/doc.md)";
    expect(formatWorkspacePaths(input, "")).toBe(input);
    expect(formatWorkspacePaths(input, undefined)).toBe(input);
  });

  it("handles bare file:// inside backticks, Chinese brackets, quotes, and balanced-paren URLs", () => {
    const folder = "/tmp/imates-demo/ecommerce";
    const input =
      '见 `file:///tmp/imates-demo/ecommerce/docs/a.md`、（file:///tmp/imates-demo/ecommerce/docs/b.md）、【file:///tmp/imates-demo/ecommerce/docs/c.md】、《file:///tmp/imates-demo/ecommerce/docs/d.md》、"file:///tmp/imates-demo/ecommerce/docs/e.md" 以及 [Rust](https://en.wikipedia.org/wiki/Rust_(programming_language)) 和 [终稿](file:///tmp/imates-demo/ecommerce/docs/report_(v2).md)。';
    expect(formatWorkspacePaths(input, folder)).toBe(
      '见 `docs/a.md`、（`docs/b.md`）、【`docs/c.md`】、《`docs/d.md`》、"`docs/e.md`" 以及 [Rust](https://en.wikipedia.org/wiki/Rust_(programming_language)) 和 终稿（`docs/report_(v2).md`）。',
    );
  });
});
