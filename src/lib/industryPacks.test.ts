import { describe, expect, it } from "vitest";
import { INDUSTRY_PACKS, buildPackAgents, buildPackRules } from "./industryPacks";
import type { PersonaTemplate, RuleDoc } from "../types";

const sampleRules: RuleDoc[] = [
  { filename: "协作规范.md", content: "# 协作规范" },
  { filename: "开发规范.md", content: "# 开发规范" },
  { filename: "电商合规规范.md", content: "# 电商合规规范" },
  { filename: "医疗科普合规规范.md", content: "# 医疗科普合规规范" },
  { filename: "金融投研合规规范.md", content: "# 金融投研合规规范" },
  { filename: "法务合同审查规范.md", content: "# 法务合同审查规范" },
  { filename: "教培课程设计规范.md", content: "# 教培课程设计规范" },
];

const samplePersonas: PersonaTemplate[] = [
  "组长", "开发", "测试", "撰稿", "审校", "运营", "合规官", "研究员", "法务", "教研",
].map((role) => ({
  role,
  persona: `## 定位\n${role}\n## 职责\n职责\n## 边界\n边界\n## 工作风格\n风格`,
}));

describe("industryPacks", () => {
  it("covers six distinct industries with exactly one leader each", () => {
    expect(INDUSTRY_PACKS).toHaveLength(6);
    for (const pack of INDUSTRY_PACKS) {
      const rules = buildPackRules(pack, sampleRules);
      expect(rules.map((r) => r.filename)).toEqual(pack.ruleFilenames);

      const agents = buildPackAgents(pack, samplePersonas, "codex");
      expect(agents).toHaveLength(3);
      expect(agents.filter((a) => a.isLeader)).toHaveLength(1);
      expect(agents.every((a) => a.cli === "codex" && a.persona.includes("## 定位"))).toBe(true);
    }
  });
});
