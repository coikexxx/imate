import { describe, expect, it } from "vitest";
import { describeLiveRun, formatElapsed, mergeRunActivity, type LiveRunActivity } from "./liveActivity";

describe("实时执行活动纯函数", () => {
  it("格式化已耗时为紧凑秒表文案", () => {
    expect(formatElapsed(10_000, 9_500)).toBe("0s");
    expect(formatElapsed(10_000, 10_000)).toBe("0s");
    expect(formatElapsed(10_000, 24_900)).toBe("14s");
    expect(formatElapsed(10_000, 70_000)).toBe("1m 00s");
    expect(formatElapsed(10_000, 135_000)).toBe("2m 05s");
  });

  it("按序合并 run:activity 事件、去重并限制微轨迹长度", () => {
    let state: LiveRunActivity | undefined;
    for (let seq = 1; seq <= 8; seq++) {
      state = mergeRunActivity(state, {
        projectId: "p1",
        runId: "r1",
        agentId: "a1",
        stage: "执行：写简报",
        startedAt: 1_000,
        entry: { seq, kind: "tool", text: `步骤 ${seq}`, at: 1_000 + seq * 500 },
      });
    }
    // 重复或更旧的 seq 不重复插入
    state = mergeRunActivity(state, {
      projectId: "p1",
      runId: "r1",
      agentId: "a1",
      stage: "执行：写简报",
      startedAt: 1_000,
      entry: { seq: 8, kind: "tool", text: "重复", at: 9_000 },
    });
    expect(state?.entries.map((e) => e.seq)).toEqual([3, 4, 5, 6, 7, 8]);
    const view = describeLiveRun(state!);
    expect(view.headline).toBe("步骤 8");
    expect(view.trail.map((e) => e.text)).toEqual(["步骤 5", "步骤 6", "步骤 7"]);
  });

  it("没有工具条目时给出默认思考文案", () => {
    const view = describeLiveRun({
      projectId: "p1",
      runId: "r1",
      agentId: "a1",
      stage: "组长研判",
      startedAt: 1_000,
      entries: [],
    });
    expect(view.headline).toBe("正在启动并思考…");
    expect(view.trail).toEqual([]);
  });

  it("重试开启更新的 startedAt 时重置旧重试轨迹并正常接收第 2 次尝试事件", () => {
    let state: LiveRunActivity | undefined;
    state = mergeRunActivity(state, {
      projectId: "p1",
      runId: "r1",
      agentId: "a1",
      stage: "执行：写简报",
      startedAt: 1_000,
      entry: { seq: 1, kind: "tool", text: "读取文件：data.csv", at: 1_500 },
    });
    state = mergeRunActivity(state, {
      projectId: "p1",
      runId: "r1",
      agentId: "a1",
      stage: "执行：写简报",
      startedAt: 1_000,
      entry: { seq: 1001, kind: "retry", text: "网络波动，2s 后进行第 2 次尝试…", at: 3_000 },
    });
    expect(describeLiveRun(state).headline).toBe("网络波动，2s 后进行第 2 次尝试…");

    // 第 2 次尝试携带更新的 startedAt，seq 重新从 1 开始
    state = mergeRunActivity(state, {
      projectId: "p1",
      runId: "r1",
      agentId: "a1",
      stage: "执行：写简报（重试）",
      startedAt: 5_500,
      entry: { seq: 1, kind: "stage", text: "正在启动并思考…", at: 5_500 },
    });
    state = mergeRunActivity(state, {
      projectId: "p1",
      runId: "r1",
      agentId: "a1",
      stage: "执行：写简报（重试）",
      startedAt: 5_500,
      entry: { seq: 2, kind: "tool", text: "写入文件：docs/brief.md", at: 6_200 },
    });
    // 迟到的第 1 次尝试旧事件被忽略
    state = mergeRunActivity(state, {
      projectId: "p1",
      runId: "r1",
      agentId: "a1",
      stage: "执行：写简报",
      startedAt: 1_000,
      entry: { seq: 1002, kind: "retry", text: "迟到旧重试", at: 9_000 },
    });

    expect(state.startedAt).toBe(5_500);
    expect(state.stage).toBe("执行：写简报（重试）");
    expect(state.entries.map((e) => e.seq)).toEqual([1, 2]);
    const view = describeLiveRun(state);
    expect(view.headline).toBe("写入文件：docs/brief.md");
    expect(view.trail.map((e) => e.text)).toEqual(["正在启动并思考…"]);
  });

  it("连续思考脉冲原地刷新最新一条，不把之前的工具记录挤出历史轨迹", () => {
    let state: LiveRunActivity | undefined;
    for (const entry of [
      { seq: 1, kind: "tool" as const, text: "运行命令：curl Gate API", at: 1_000 },
      { seq: 2, kind: "tool" as const, text: "运行命令：python3 -（核验数据）", at: 2_000 },
      { seq: 3, kind: "thinking" as const, text: "正在深度思考…", at: 3_000 },
      { seq: 4, kind: "thinking" as const, text: "正在深度思考（已推理约 500 字）…", at: 4_000 },
      { seq: 5, kind: "thinking" as const, text: "正在深度思考（已推理约 1200 字）…", at: 5_000 },
    ]) {
      state = mergeRunActivity(state, {
        projectId: "p1",
        runId: "r1",
        agentId: "a1",
        stage: "执行：测算",
        startedAt: 1_000,
        entry,
      });
    }
    expect(state?.entries.map((e) => e.seq)).toEqual([1, 2, 5]);
    const view = describeLiveRun(state!);
    expect(view.headline).toBe("正在深度思考（已推理约 1200 字）…");
    expect(view.trail.map((e) => e.text)).toEqual([
      "运行命令：curl Gate API",
      "运行命令：python3 -（核验数据）",
    ]);
  });
});
