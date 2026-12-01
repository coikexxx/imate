import { expect, it } from "vitest";
import {
  acceptDraftResponse,
  canApplyRules,
  canSendFeedback,
  mergeDraftRules,
  normalizeNewRuleName,
} from "./drafts";

it("只允许完整且未关闭的草稿应用，迟到响应不能复活旧对话", () => {
  const rules = [{ filename: "协作规范.md", content: "已经编辑的正文" }];
  expect(canApplyRules(rules, false, false)).toBe(true);
  expect(canApplyRules(rules, true, false)).toBe(false);
  expect(canApplyRules(rules, false, true)).toBe(false);
  expect(canApplyRules([], false, false)).toBe(false);
  expect(canSendFeedback("  ", false, false)).toBe(false);
  expect(canSendFeedback("继续精简", true, false)).toBe(false);
  expect(canSendFeedback("继续精简", false, true)).toBe(false);
  expect(canSendFeedback("继续精简", false, false)).toBe(true);
  expect(acceptDraftResponse("新草稿", "旧草稿", rules)).toBeNull();
  expect(acceptDraftResponse(null, "旧草稿", rules)).toBeNull();
  expect(acceptDraftResponse("当前草稿", "当前草稿", rules)).toEqual(rules);
});

it("按目标文件合并规章时不覆盖其他已有规章，并支持新增文件", () => {
  const current = [
    { filename: "协作规范.md", content: "协作原文" },
    { filename: "开发规范.md", content: "开发原文" },
  ];
  const edited = mergeDraftRules(
    current,
    [{ filename: "开发规范.md", content: "开发修订版" }],
    "开发规范.md",
  );
  expect(edited).toEqual([
    { filename: "协作规范.md", content: "协作原文" },
    { filename: "开发规范.md", content: "开发修订版" },
  ]);

  const added = mergeDraftRules(
    current,
    [{ filename: "UI设计规范.md", content: "# UI 设计规范" }],
    "UI设计规范.md",
  );
  expect(added).toHaveLength(3);
  expect(added[2]).toEqual({ filename: "UI设计规范.md", content: "# UI 设计规范" });

  expect(normalizeNewRuleName("UI设计规范")).toBe("UI设计规范.md");
  expect(normalizeNewRuleName("UI设计规范.md")).toBe("UI设计规范.md");
  expect(normalizeNewRuleName("  ")).toBe("");
});
