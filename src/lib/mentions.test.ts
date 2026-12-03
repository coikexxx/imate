import { describe, expect, it } from "vitest";
import { insertMentionAtCursor, mentionCandidates, parseMention, shouldSendOnEnter } from "./mentions";
import type { Agent } from "../types";

function agent(name: string): Agent {
  return { id: name, projectId: "项目甲", name, role: "开发", persona: "", personaDirty: false,
    cli: "claude", model: null, isLeader: false, sessionId: null, lastSeenMessageId: 0, seatIndex: 0, createdAt: 0 };
}

describe("成员点名", () => {
  it("按最长完整名称匹配并支持中文标点与全角＠分隔", () => {
    const members = [agent("Dev"), agent("Dev Ops"), agent("合规审计员")];
    expect(parseMention("  @dev ops  修复构建  ", members)).toEqual({ agent: members[1], message: "修复构建" });
    expect(parseMention("@Dev 项目", members)).toEqual({ agent: members[0], message: "项目" });
    expect(parseMention("@合规审计员，帮我看下这段逻辑", members)).toEqual({ agent: members[2], message: "帮我看下这段逻辑" });
    expect(parseMention("＠合规审计员：核对税率精度", members)).toEqual({ agent: members[2], message: "核对税率精度" });
  });
  it("句首带 @ 但同时点名多名成员时交由组长统筹，但仍拦截句首未知成员拼写错误", () => {
    const leader = { ...agent("架构组长"), isLeader: true };
    const members = [leader, agent("合规审计员"), agent("Rust计费开发")];
    expect(parseMention("@合规审计员，再让 @Rust计费开发 一起审一下", members)).toEqual({
      agent: leader,
      message: "@合规审计员，再让 @Rust计费开发 一起审一下",
    });
    expect(parseMention("@合规审计员 先评估风险，然后 @Rust计费开发 写后端", members)).toEqual({
      agent: leader,
      message: "@合规审计员 先评估风险，然后 @Rust计费开发 写后端",
    });
    expect(parseMention("@未知成员，再让 @Rust计费开发 看下", members)).toMatchObject({ error: expect.any(String) });
  });
  it("拒绝空消息、未知成员和名称前缀歧义", () => {
    const members = [agent("王"), agent("王五")];
    expect(parseMention("@未知 做事", members)).toMatchObject({ error: expect.any(String) });
    expect(parseMention("@王五项目 做事", members)).toMatchObject({ error: expect.any(String) });
    expect(parseMention("@王", members)).toMatchObject({ error: expect.any(String) });
    expect(parseMention("@王五，", members)).toMatchObject({ error: expect.any(String) });
    expect(parseMention("普通消息", members)).toMatchObject({ error: expect.any(String) });
  });
  it("普通消息路由到组长，Enter 不打断换行或中文输入法", () => {
    const leader = { ...agent("组长"), isLeader: true };
    expect(parseMention("普通任务", [leader])).toEqual({ agent: leader, message: "普通任务" });
    expect(shouldSendOnEnter({ key: "Enter", shiftKey: false, isComposing: false })).toBe(true);
    expect(shouldSendOnEnter({ key: "Enter", shiftKey: true, isComposing: false })).toBe(false);
    expect(shouldSendOnEnter({ key: "Enter", shiftKey: false, isComposing: true })).toBe(false);
    expect(shouldSendOnEnter({ key: "Enter", shiftKey: false, isComposing: false, keyCode: 229 })).toBe(false);
  });
  it("候选项支持句首、句中及多角色连续点名，忽略邮箱与他项成员", () => {
    const members = [agent("测试"), agent("合规审计员"), agent("Rust计费开发"), { ...agent("设计"), projectId: "项目乙" }];
    expect(mentionCandidates("@测", members, "项目甲").map((a) => a.name)).toEqual(["测试"]);
    expect(mentionCandidates("请先分析架构，再让 @合", members, "项目甲").map((a) => a.name)).toEqual(["合规审计员"]);
    expect(mentionCandidates("请先分析架构，再让＠合", members, "项目甲").map((a) => a.name)).toEqual(["合规审计员"]);
    expect(mentionCandidates("@合规审计员 再让 @R", members, "项目甲").map((a) => a.name)).toEqual(["Rust计费开发"]);
    expect(mentionCandidates("@合规审计员 先评估风险", members, "项目甲")).toEqual([]);
    expect(mentionCandidates("联系 admin@test", members, "项目甲")).toEqual([]);
  });
  it("插入点名保留已有草稿并精准替换光标前未完成的 @ 词元", () => {
    const appended = insertMentionAtCursor("请先分析架构，再让 ", "合规审计员", 10, 10, false);
    expect(appended).toEqual({ text: "请先分析架构，再让 @合规审计员 ", cursor: 17 });
    const replaced = insertMentionAtCursor("请先分析架构，再让 @合", "合规审计员", 12, 12, true);
    expect(replaced).toEqual({ text: "请先分析架构，再让 @合规审计员 ", cursor: 17 });
    const midInsert = insertMentionAtCursor("先让 @合 看下，再写代码", "合规审计员", 5, 5, true);
    expect(midInsert.text).toBe("先让 @合规审计员  看下，再写代码");
  });
});
