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
});
