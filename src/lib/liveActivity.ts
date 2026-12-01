import type { RunActivityEntry, RunActivityEvent, RuntimeSnapshot } from "../types";

const MAX_LIVE_ENTRIES = 6;
const MAX_TRAIL_ENTRIES = 3;

export interface LiveRunActivity {
  projectId: string;
  runId: string;
  agentId: string;
  stage: string;
  startedAt: number;
  entries: RunActivityEntry[];
}

/** 格式化已耗时为紧凑秒表文案（如 `14s`、`1m 05s`）。 */
export function formatElapsed(startedAt: number, now: number): string {
  const secs = Math.max(0, Math.floor((now - startedAt) / 1000));
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  const rem = secs % 60;
  return `${mins}m ${String(rem).padStart(2, "0")}s`;
}

/** 合并一条实时活动事件；若同 runId 的重试开启了更新的 startedAt 纪元则重置轨迹，否则按 seq 去重并按 (at, seq) 排序保留最近 6 条。 */
export function mergeRunActivity(
  current: LiveRunActivity | undefined,
  event: RunActivityEvent,
): LiveRunActivity {
  if (current && event.startedAt && current.startedAt) {
    // 迟到的旧尝试事件不污染已重启的新尝试
    if (event.startedAt < current.startedAt) return current;
    // 退避重试重启了新的执行尝试（startedAt 更新），清空旧重试轨迹并从新起点累积
    if (event.startedAt > current.startedAt) {
      return {
        projectId: event.projectId,
        runId: event.runId,
        agentId: event.agentId,
        stage: event.stage || current.stage || "执行中",
        startedAt: event.startedAt,
        entries: [event.entry],
      };
    }
  }
  const existing = current?.entries ?? [];
  let nextEntries: RunActivityEntry[];
  if (existing.some((item) => item.seq === event.entry.seq)) {
    nextEntries = existing;
  } else if (
    event.entry.kind === "thinking" &&
    existing.length > 0 &&
    existing[existing.length - 1].kind === "thinking" &&
    event.entry.seq > existing[existing.length - 1].seq
  ) {
    // 连续的深度思考脉冲原地刷新最新一条，避免把真实工具调用挤出历史轨迹
    nextEntries = [...existing.slice(0, -1), event.entry];
  } else {
    nextEntries = [...existing, event.entry]
      .sort((a, b) => a.at - b.at || a.seq - b.seq)
      .slice(-MAX_LIVE_ENTRIES);
  }
  return {
    projectId: event.projectId,
    runId: event.runId,
    agentId: event.agentId,
    stage: event.stage || current?.stage || "执行中",
    startedAt: current?.startedAt || event.startedAt,
    entries: nextEntries,
  };
}

/** 从后端运行快照构造前端实时活动记录（用于刷新页面或切换项目后恢复）。 */
export function liveActivityFromSnapshot(snapshot: RuntimeSnapshot): LiveRunActivity {
  return {
    projectId: snapshot.projectId,
    runId: snapshot.runId,
    agentId: snapshot.agentId,
    stage: snapshot.stage || (snapshot.messageId != null ? "直接对话" : "执行中"),
    startedAt: snapshot.startedAt || Date.now(),
    entries: (snapshot.activities ?? []).slice(-MAX_LIVE_ENTRIES),
  };
}

/** 提取实时活动卡展示用的主动作标题与最近 3 条历史微轨迹（优先展示有信息量的工具/重试步骤）。 */
export function describeLiveRun(activity: LiveRunActivity): {
  headline: string;
  trail: RunActivityEntry[];
} {
  if (activity.entries.length === 0) {
    return { headline: "正在启动并思考…", trail: [] };
  }
  const headline = activity.entries[activity.entries.length - 1].text;
  const previous = activity.entries.slice(0, -1);
  const meaningful = previous.filter((item) => item.kind === "tool" || item.kind === "retry");
  const source = meaningful.length > 0 ? meaningful : previous;
  return {
    headline,
    trail: source.slice(-MAX_TRAIL_ENTRIES),
  };
}
