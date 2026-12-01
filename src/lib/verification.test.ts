import { describe, expect, it } from "vitest";
import type { Instruction, TaskDeliverables, TaskVerification } from "../types";
import {
  activeInstructionBanner,
  countMachineChecks,
  formatPendingDeliverables,
  formatVerificationChecks,
  verificationBadge,
} from "./verification";

const sampleDeliverables: TaskDeliverables = {
  files: ["docs/report.md", "docs/summary.md"],
  requiredHeadings: ["## 结论", "## 风险"],
  criteria: ["结论有数据支撑"],
  checkCommand: "npm test",
};

const passedVerification: TaskVerification = {
  passed: true,
  checkedAt: 1700000000000,
  checks: [
    { kind: "file", target: "docs/report.md", passed: true, detail: "文件存在（1280 字节）" },
    { kind: "heading", target: "## 结论", passed: true, detail: "已在 docs/report.md 中匹配到章节" },
    { kind: "command", target: "npm test", passed: true, detail: "退出码 0" },
  ],
  summary: "产物客观核验通过（3/3 项）",
};

const failedVerification: TaskVerification = {
  passed: false,
  checkedAt: 1700000001000,
  checks: [
    { kind: "file", target: "docs/report.md", passed: true, detail: "文件存在（840 字节）" },
    { kind: "heading", target: "## 风险", passed: false, detail: "未在交付文件中找到必备章节" },
    { kind: "command", target: "npm test", passed: false, detail: "退出码 1：AssertionError" },
  ],
  summary: "产物客观核验未通过（2/3 项缺口）",
};

function makeInstruction(overrides: Partial<Instruction> = {}): Instruction {
  return {
    id: "inst-1",
    projectId: "proj-1",
    sourceMessageId: 1,
    kind: "team",
    targetAgentId: null,
    phase: "execute",
    status: "running",
    discussRounds: 0,
    turnCount: 1,
    currentBatch: null,
    resumePhase: null,
    contextSnapshotJson: null,
    waitReason: null,
    createdAt: 1,
    updatedAt: 1,
    finishedAt: null,
    elevatedAllowed: false,
    ...overrides,
  };
}

describe("任务产物核验展示纯函数", () => {
  it("兼容旧无字段任务和无机器核验契约的任务", () => {
    expect(countMachineChecks(undefined)).toBe(0);
    expect(countMachineChecks(null)).toBe(0);
    expect(countMachineChecks({ files: [], requiredHeadings: [], criteria: ["仅主观标准"], checkCommand: null })).toBe(0);
    expect(verificationBadge({})).toBeNull();
    expect(verificationBadge({ deliverables: null, verification: null })).toBeNull();
    expect(
      verificationBadge({
        deliverables: { files: [], requiredHeadings: [], criteria: ["逻辑清晰"], checkCommand: "   " },
        verification: null,
      }),
    ).toBeNull();
  });

  it("声明了交付契约但尚未核验时返回中性待核验徽章", () => {
    expect(countMachineChecks(sampleDeliverables)).toBe(5);
    expect(verificationBadge({ deliverables: sampleDeliverables, verification: null })).toEqual({
      tone: "neutral",
      label: "待核验 5 项",
    });
    expect(formatPendingDeliverables(sampleDeliverables)).toEqual([
      { kindLabel: "文件", target: "docs/report.md" },
      { kindLabel: "文件", target: "docs/summary.md" },
      { kindLabel: "章节", target: "## 结论" },
      { kindLabel: "章节", target: "## 风险" },
      { kindLabel: "命令", target: "npm test" },
    ]);
  });

  it("核验全部通过时返回通过徽章并正确格式化明细", () => {
    expect(verificationBadge({ deliverables: sampleDeliverables, verification: passedVerification })).toEqual({
      tone: "ok",
      label: "核验通过 3/3",
    });
    expect(formatVerificationChecks(passedVerification)).toEqual([
      { kindLabel: "文件", target: "docs/report.md", passed: true, detail: "文件存在（1280 字节）" },
      { kindLabel: "章节", target: "## 结论", passed: true, detail: "已在 docs/report.md 中匹配到章节" },
      { kindLabel: "命令", target: "npm test", passed: true, detail: "退出码 0" },
    ]);
  });

  it("核验存在缺口或命令失败时返回警告徽章并统计失败项数", () => {
    expect(verificationBadge({ deliverables: sampleDeliverables, verification: failedVerification })).toEqual({
      tone: "warn",
      label: "核验缺口 2/3",
    });
    const checks = formatVerificationChecks(failedVerification);
    expect(checks[1]).toMatchObject({ kindLabel: "章节", passed: false, target: "## 风险" });
    expect(checks[2]).toMatchObject({ kindLabel: "命令", passed: false, detail: "退出码 1：AssertionError" });
  });

  it("运行中识别瞬时退避重试、Review 只读交叉审校与验收核查横幅", () => {
    expect(activeInstructionBanner(makeInstruction({ status: "waiting_user", phase: "review" }), null)).toBeNull();
    expect(activeInstructionBanner(makeInstruction({ phase: "execute" }), null)).toBeNull();

    const retry = activeInstructionBanner(
      makeInstruction({ phase: "execute" }),
      "检测到上游限流，3 秒后自动第 1 次重试…",
    );
    expect(retry).toEqual({
      label: "自动退避重试",
      detail: "检测到上游限流，3 秒后自动第 1 次重试…",
    });

    const peerReview = activeInstructionBanner(
      makeInstruction({
        phase: "discuss",
        contextSnapshotJson: JSON.stringify({
          pending: { kind: "discuss", agent_ids: ["a", "b"], topic: "交叉审校", launched: true, return_phase: "review" },
        }),
      }),
      null,
    );
    expect(peerReview?.label).toBe("只读交叉审校");
    expect(peerReview?.detail).toMatch(/只读/);

    const normalDiscuss = activeInstructionBanner(
      makeInstruction({
        phase: "discuss",
        contextSnapshotJson: JSON.stringify({
          pending: { kind: "discuss", agent_ids: ["a"], topic: "前期讨论", launched: true, return_phase: "decide" },
        }),
      }),
      null,
    );
    expect(normalDiscuss).toBeNull();

    const review = activeInstructionBanner(makeInstruction({ phase: "review" }), null);
    expect(review?.label).toBe("验收核查");
  });

  it("formats forbidden_term and required_term compliance checks and counts them", () => {
    expect(
      countMachineChecks({
        files: ["docs/guide.md"],
        requiredHeadings: ["## 免责声明"],
        criteria: ["通俗易懂"],
        checkCommand: null,
        forbiddenTerms: ["根治", "包治百病"],
        requiredTerms: ["本资料仅供科普"],
      }),
    ).toBe(5);

    const formatted = formatVerificationChecks({
      passed: false,
      checkedAt: 1,
      summary: "缺口",
      checks: [
        { kind: "forbidden_term", target: "根治", passed: false, detail: "命中违禁词：docs/guide.md 第 2 行" },
        { kind: "required_term", target: "本资料仅供科普", passed: true, detail: "已在 docs/guide.md 中完整匹配" },
      ],
    });
    expect(formatted.map((item) => item.kindLabel)).toEqual(["禁词红线", "必含声明"]);
  });
});
