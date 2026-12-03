import type { AskOption, ExecutionPermissions } from "../types";

/** 等待用户时才显示重试、补充、放弃。补充内容去掉空白后仍为空则不提交。 */
export function instructionBarState(input: {
  projectStatus: string;
  instructionStatus: string | null;
  supplement: string;
}): { showActions: boolean; submitSupplement: boolean } {
  const showActions = input.projectStatus === "waiting_user" && input.instructionStatus === "waiting_user";
  return { showActions, submitSupplement: showActions && input.supplement.trim().length > 0 };
}

/** 将用户点击的组长候选项格式化为回传给组长的明确决策指令。 */
export function formatChosenOption(option: AskOption): string {
  const label = option.label.trim();
  const desc = option.description.trim();
  return desc ? `已选择选项：${label}（${desc}）` : `已选择选项：${label}`;
}

const READONLY_PERMISSION_IDS = new Set(["plan", "read-only", "read"]);

export function isReadonlyPermission(permission: string | null | undefined): boolean {
  return Boolean(permission && READONLY_PERMISSION_IDS.has(permission.trim()));
}

const READONLY_ADVISORY_ROLES = new Set([
  "审校",
  "审查官",
  "合规官",
  "法务",
  "研究员",
  "核查员",
  "点子王",
  "顾问",
]);

/** 新建顾问、审查、合规或核查类角色时，若所选 CLI 提供只读权限档位，自动推荐只读档位。 */
export function recommendedReadonlyPermission(
  role: string,
  permissions: ExecutionPermissions | null | undefined,
): string | null {
  if (!permissions || !READONLY_ADVISORY_ROLES.has(role.trim())) return null;
  const found = permissions.options.find((opt) => READONLY_PERMISSION_IDS.has(opt.id));
  return found ? found.id : null;
}

const TASK_STATUS_LABELS: Record<string, string> = {
  pending: "未开始",
  running: "执行中",
  done: "已完成",
  failed: "失败",
  cancelled: "已取消",
  blocked: "受阻：权限不足",
};

/** 状态文案唯一来源；轨迹面板与指令栏共用。未知状态原样显示。 */
export function taskStatusLabel(status: string): string {
  return TASK_STATUS_LABELS[status] ?? status;
}

const TASK_STATUS_SHORT: Record<string, string> = { blocked: "受阻" };

/** 概览计数等窄处用的短文案；没有单独的短文案时与完整文案一致。 */
export function taskStatusShortLabel(status: string): string {
  return TASK_STATUS_SHORT[status] ?? taskStatusLabel(status);
}

/** 任务行只展示标题、成员名和状态。找不到成员时不留空。 */
export function taskRowLabel(
  task: { title: string; assigneeAgentId: string | null; status: string },
  agents: { id: string; name: string }[],
): { title: string; member: string; status: string } {
  const member = agents.find((agent) => agent.id === task.assigneeAgentId)?.name ?? "未指定";
  return { title: task.title, member, status: taskStatusLabel(task.status) };
}
