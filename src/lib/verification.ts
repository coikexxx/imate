import type { Instruction, TaskDeliverables, TaskItem, TaskVerification } from "../types";

export interface VerificationBadge {
  tone: "ok" | "warn" | "neutral";
  label: string;
}

export interface FormattedVerificationCheck {
  kindLabel: string;
  target: string;
  passed: boolean;
  detail: string;
}

export interface PendingDeliverableItem {
  kindLabel: string;
  target: string;
}

export interface ActiveInstructionBanner {
  label: string;
  detail: string;
}

const CHECK_KIND_LABELS: Record<string, string> = {
  file: "文件",
  heading: "章节",
  command: "命令",
  forbidden_term: "禁词红线",
  required_term: "必含声明",
};

const RETRY_NOTICE_PATTERN = /^检测到.+自动第 \d+ 次重试/;

/** 统计任务交付契约里可由机器客观核验的条目数（不含主观验收标准 criteria）。 */
export function countMachineChecks(deliverables?: TaskDeliverables | null): number {
  if (!deliverables) return 0;
  const files = deliverables.files?.length ?? 0;
  const headings = deliverables.requiredHeadings?.length ?? 0;
  const command = deliverables.checkCommand?.trim() ? 1 : 0;
  const forbidden = deliverables.forbiddenTerms?.length ?? 0;
  const required = deliverables.requiredTerms?.length ?? 0;
  return files + headings + command + forbidden + required;
}

/** 计算任务行展示用的紧凑核验状态徽章；兼容无 deliverables/verification 字段的历史任务。 */
export function verificationBadge(
  task: Pick<TaskItem, "deliverables" | "verification">,
): VerificationBadge | null {
  const verification = task.verification ?? null;
  if (verification) {
    const total = verification.checks.length;
    const passedCount = verification.checks.filter((check) => check.passed).length;
    const failedCount = total - passedCount;
    if (verification.passed) {
      return {
        tone: "ok",
        label: total > 0 ? `核验通过 ${passedCount}/${total}` : "核验通过",
      };
    }
    return {
      tone: "warn",
      label: total > 0 ? `核验缺口 ${failedCount}/${total}` : "核验未通过",
    };
  }

  const pendingCount = countMachineChecks(task.deliverables);
  if (pendingCount > 0) {
    return {
      tone: "neutral",
      label: `待核验 ${pendingCount} 项`,
    };
  }
  return null;
}

/** 将后端客观核验检查项整理为面向界面展示的紧凑明细数组。 */
export function formatVerificationChecks(verification: TaskVerification): FormattedVerificationCheck[] {
  return verification.checks.map((check) => ({
    kindLabel: CHECK_KIND_LABELS[check.kind] ?? check.kind,
    target: check.target.trim(),
    passed: check.passed,
    detail: check.detail.trim(),
  }));
}

/** 尚未完成核验时，展开展示已声明的机器交付契约清单。 */
export function formatPendingDeliverables(deliverables: TaskDeliverables): PendingDeliverableItem[] {
  const items: PendingDeliverableItem[] = [];
  for (const file of deliverables.files ?? []) {
    if (file.trim()) items.push({ kindLabel: "文件", target: file.trim() });
  }
  for (const heading of deliverables.requiredHeadings ?? []) {
    if (heading.trim()) items.push({ kindLabel: "章节", target: heading.trim() });
  }
  if (deliverables.checkCommand?.trim()) {
    items.push({ kindLabel: "命令", target: deliverables.checkCommand.trim() });
  }
  for (const term of deliverables.forbiddenTerms ?? []) {
    if (term.trim()) items.push({ kindLabel: "禁词红线", target: term.trim() });
  }
  for (const term of deliverables.requiredTerms ?? []) {
    if (term.trim()) items.push({ kindLabel: "必含声明", target: term.trim() });
  }
  return items;
}

/** 判断运行中的指令是否处于 Review 触发的只读并行交叉审校子阶段。 */
export function isPeerReviewActive(instruction: Instruction | null): boolean {
  if (!instruction || instruction.status !== "running" || instruction.phase !== "discuss") return false;
  if (!instruction.contextSnapshotJson) return false;
  try {
    const snapshot = JSON.parse(instruction.contextSnapshotJson) as {
      pending?: { kind?: string; return_phase?: string };
    };
    return snapshot.pending?.kind === "discuss" && snapshot.pending?.return_phase === "review";
  } catch {
    return false;
  }
}

/** 从最近一条系统消息中提取活跃的瞬时退避重试提示（仅在尚无流式输出时展示）。 */
export function extractActiveRetryNotice(
  instruction: Instruction | null,
  lastMessage: { senderType: string; kind: string; content: string } | null | undefined,
  hasStreamingText: boolean,
): string | null {
  if (!instruction || instruction.status !== "running" || hasStreamingText || !lastMessage) return null;
  if (lastMessage.senderType !== "system" && lastMessage.kind !== "system") return null;
  const content = lastMessage.content.trim();
  return RETRY_NOTICE_PATTERN.test(content) ? content : null;
}

/** 运行中指令栏的状态横幅：优先提示瞬时退避重试，其次展示 Review 交叉审校或验收核查状态。 */
export function activeInstructionBanner(
  instruction: Instruction | null,
  retryNotice?: string | null,
): ActiveInstructionBanner | null {
  if (!instruction || instruction.status !== "running") return null;
  const trimmedRetry = retryNotice?.trim();
  if (trimmedRetry) {
    return {
      label: "自动退避重试",
      detail: trimmedRetry,
    };
  }
  if (isPeerReviewActive(instruction)) {
    return {
      label: "只读交叉审校",
      detail: "成员正在只读审校交付物，完成后将交由组长综合签收。",
    };
  }
  if (instruction.phase === "review") {
    return {
      label: "验收核查",
      detail: "组长正在结合客观产物核验结果复核交付质量。",
    };
  }
  return null;
}
