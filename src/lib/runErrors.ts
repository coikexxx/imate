/**
 * 回合终态与等待原因的界面文案。只按后端已给出的结构化状态和错误前缀归类；
 * `detail` 原样展示后端已脱敏的诊断，不解析、不改写、不显示原始 stderr。
 */
export type RunNoticeKind =
  | "stopped"
  | "timeout"
  | "cli_unavailable"
  | "blocked"
  | "transient"
  | "failed"
  | "cleanup"
  | "turn_limit"
  | "cost_limit";

export interface RunNotice {
  kind: RunNoticeKind;
  /** 界面短提示，与 `runs.error` 区分。 */
  title: string;
  /** 后端给出的说明，可能为空。 */
  detail: string | null;
  /** 用户下一步能做什么。 */
  next: string;
}

const CLI_UNAVAILABLE = /^CLI 不可用|未找到已安装|未安装|已在应用管理中关闭|尚未接入|未知的助理 CLI|成员不存在/;
const BLOCKED = /权限受阻|权限不足/;
const TRANSIENT = /上游限流|上游服务暂不可用|网络瞬时中断|\b(?:429|502|503|504)\b|rate[\s_-]?limit|too many requests|overloaded|bad gateway|service unavailable|gateway timeout|temporarily unavailable|connection reset|econnreset|econnrefused|etimedout|connection refused|connection closed|broken pipe|network error|error sending request/i;

const NEXT = {
  stopped: "部分文件可能已改动，不会自动撤销。检查后可以继续发指令。",
  timeout: "先检查已改动的文件。可在系统设置 → 运行设置里调整阈值，修改只对新指令生效；团队原指令仍沿用冻结阈值，需要放宽时请放弃原指令后发新指令。",
  cli_unavailable: "到系统设置 → 应用管理检查该 CLI 的安装、开关与路径，或为成员改选其他 CLI。",
  blocked: "等待授权后重跑，或补充说明、放弃；未经授权不会按成功处理。",
  transient: "系统已自动退避重试但仍未恢复，请稍后重试或检查网络与供应商状态；执行阶段已改的文件不会自动撤销。",
  failed: "可以重试，或补充说明后继续；执行阶段已改的文件不会自动撤销。",
  cleanup: "请先在终端或任务管理器里确认该目录相关的残留 CLI 进程已停止，再点击解除阻塞。",
  turn_limit: "本条指令的回合额度已用尽，重试或补充都不会增加额度。请先检查已完成的任务和文件，放弃后发新指令；新指令会读取系统设置 → 运行设置里的当前上限。",
  cost_limit: "本条指令已报告费用已达上限，重试或补充都不会增加预算。请先检查已完成的任务和文件，放弃后发新指令；新指令会读取系统设置 → 运行设置里的当前上限。",
};

function classifyFailure(error: string | null): RunNoticeKind {
  if (!error) return "failed";
  if (CLI_UNAVAILABLE.test(error)) return "cli_unavailable";
  if (BLOCKED.test(error)) return "blocked";
  if (TRANSIENT.test(error)) return "transient";
  return "failed";
}

const TITLES: Record<RunNoticeKind, string> = {
  stopped: "已停止", timeout: "回合超时", cli_unavailable: "CLI 不可用", blocked: "权限受阻",
  transient: "上游或网络瞬时故障", failed: "回合失败", cleanup: "等待清理", turn_limit: "已达回合上限",
  cost_limit: "已达费用上限",
};

function notice(kind: RunNoticeKind, detail: string | null): RunNotice {
  return { kind, title: TITLES[kind], detail, next: NEXT[kind] };
}

/** `run:finished` 的终态。成功不留提醒，哪怕它是自动重开后的成功。 */
export function describeRunFinished(status: "ok" | "failed" | "timeout" | "cancelled", error: string | null): RunNotice | null {
  switch (status) {
    case "ok": return null;
    case "cancelled": return notice("stopped", error);
    case "timeout": return notice("timeout", error);
    case "failed": return notice(classifyFailure(error), error);
  }
}

export function describeCleanup(folderPath: string): RunNotice {
  return notice("cleanup", folderPath);
}

/** 指令等待用户时的原因。 */
export function describeWaitReason(reason: string | null | undefined): RunNotice | null {
  if (!reason) return null;
  if (/回合上限/.test(reason)) return notice("turn_limit", reason);
  if (/费用.*上限/.test(reason)) return notice("cost_limit", reason);
  if (/^已停止/.test(reason)) return notice("stopped", reason);
  if (/超时|超过时限|超过总时长|长时间没有输出/.test(reason)) return notice("timeout", reason);
  return notice(classifyFailure(reason), reason);
}
