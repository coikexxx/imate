import { describe, expect, it } from "vitest";
import {
  formatChosenOption,
  instructionBarState,
  isReadonlyPermission,
  recommendedReadonlyPermission,
  taskRowLabel,
} from "./instructionActions";

describe("指令等待操作", () => {
  it("等待用户时三个操作可用，补充有内容才会提交", () => {
    const state = instructionBarState({
      projectStatus: "waiting_user",
      instructionStatus: "waiting_user",
      supplement: "改用别的方案",
    });
    expect(state.showActions).toBe(true);
    expect(state.submitSupplement).toBe(true);
  });

  it("运行中不显示重试、补充和放弃", () => {
    for (const projectStatus of ["discussing", "executing"]) {
      const state = instructionBarState({
        projectStatus,
        instructionStatus: "running",
        supplement: "仍在跑",
      });
      expect(state.showActions).toBe(false);
      expect(state.submitSupplement).toBe(false);
    }
    const waitingProject = instructionBarState({
      projectStatus: "waiting_user",
      instructionStatus: "running",
      supplement: "指令还在跑",
    });
    expect(waitingProject.showActions).toBe(false);
  });

  it("补充内容为空时不调用", () => {
    for (const supplement of ["", "   ", "\n"]) {
      const state = instructionBarState({
        projectStatus: "waiting_user",
        instructionStatus: "waiting_user",
        supplement,
      });
      expect(state.showActions).toBe(true);
      expect(state.submitSupplement).toBe(false);
    }
  });

  it("任务行显示标题、成员和状态", () => {
    const row = taskRowLabel(
      { title: "改按钮", assigneeAgentId: "front", status: "failed" },
      [{ id: "front", name: "前端" }],
    );
    expect(row).toEqual({ title: "改按钮", member: "前端", status: "失败" });
    expect(taskRowLabel({ title: "无人认领", assigneeAgentId: null, status: "pending" }, []).member).toBe("未指定");
    expect(taskRowLabel({ title: "已完成", assigneeAgentId: "front", status: "done" }, [{ id: "front", name: "前端" }]).status).toBe("已完成");
    expect(taskRowLabel({ title: "提交", assigneeAgentId: "front", status: "blocked" }, [{ id: "front", name: "前端" }]).status).toBe("受阻：权限不足");
  });

  it("格式化组长选项确认回执，并为审校/顾问类职位自动推荐只读权限", () => {
    expect(
      formatChosenOption({
        label: "双模型盲出独立方案",
        description: "隔离初稿背靠背提案",
        recommended: true,
      }),
    ).toBe("已选择选项：双模型盲出独立方案（隔离初稿背靠背提案）");
    expect(formatChosenOption({ label: "单人快通道", description: "", recommended: false })).toBe("已选择选项：单人快通道");

    expect(isReadonlyPermission("plan")).toBe(true);
    expect(isReadonlyPermission("read-only")).toBe(true);
    expect(isReadonlyPermission("read")).toBe(true);
    expect(isReadonlyPermission("workspace-write")).toBe(false);
    expect(isReadonlyPermission(null)).toBe(false);

    const codexPerms = {
      defaultExecute: "workspace-write",
      discuss: "read-only",
      options: [
        { id: "read-only", label: "只读" },
        { id: "workspace-write", label: "工作区可写" },
      ],
    };
    expect(recommendedReadonlyPermission("审校", codexPerms)).toBe("read-only");
    expect(recommendedReadonlyPermission("审查官", codexPerms)).toBe("read-only");
    expect(recommendedReadonlyPermission("点子王", codexPerms)).toBe("read-only");
    expect(recommendedReadonlyPermission("开发", codexPerms)).toBeNull();
  });
});
