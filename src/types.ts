// 与后端 DTO 一一对应，字段为 camelCase。

export interface ProxySettings { mode: "system" | "manual" | "direct"; url: string }
export interface ProxyState { settings: ProxySettings; detectedProxy: string; detectionError: string | null }
export type DshProfile = "web" | "headless";
export interface DshSettings { authentication: "headless" | "account"; profile: DshProfile }
export interface DshEffort { id: string; name: string }
export interface DshCatalogModel {
  id: string;
  name: string;
  /** 该模型声明的推理强度，从弱到强；旧版目录或模型未声明时缺省 */
  efforts?: DshEffort[];
  /** Dsh 配置里的默认强度 */
  defaultEffort?: string | null;
}
export interface DshCatalog {
  profile: DshProfile;
  groups: { id: string; name: string; models: DshCatalogModel[] }[];
  failures: { provider: string; message: string }[];
}

export interface ExecutionPermissions {
  defaultExecute: string;
  discuss: string;
  options: { id: string; label: string }[];
}

export interface CliInfo {
  id: string;
  label: string;
  installed: boolean;
  supported: boolean;
  path: string | null;
  version: string | null;
  executionPermissions?: ExecutionPermissions | null;
}

export interface CliModel { id: string; label: string; custom: boolean }

/** 应用管理里一个 CLI 的完整视图：检测结果加已保存的配置 */
export interface CliConfig extends CliInfo {
  enabled: boolean;
  customPath: string | null;
  models: CliModel[];
  defaultModel: string | null;
  modelsSource: "auto" | "builtin" | "none";
}

export interface CliConfigInput {
  enabled: boolean;
  customPath: string | null;
  models: CliModel[];
  defaultModel: string | null;
}

export interface CliModelCatalog { models: CliModel[]; error: string | null; providerHost: string | null }

/** 与后端 RuntimeLimits 对应：轮数、次数、回合按整数，时长按整秒；窗口按分钟展示 */
export interface RuntimeLimits {
  discussRounds: number;
  reworksPerTask: number;
  turnsPerInstruction: number;
  modelIdleSeconds: number;
  discussToolSeconds: number;
  executeToolSeconds: number;
  discussTotalSeconds: number;
  executeTotalSeconds: number;
  maxCostCents?: number | null;
}
/** 系统设置里的运行设置；assistantCli 为空表示内置助理自动选择 */
export interface RuntimeSettings { assistantCli: string | null; limits: RuntimeLimits }

/** 一项用量的合计与证据数；reported 为 0 时 total 没有证据 */
export interface UsageTotal { total: number; reported: number }
/** 成员或项目的用量汇总：只含已结束回合，归一字段分列，rawUsage 不参与 */
export interface UsageSummary {
  runs: number;
  okRuns: number;
  usageRuns: number;
  inputTokens: UsageTotal;
  outputTokens: UsageTotal;
  cacheReadInputTokens: UsageTotal;
  cacheCreationInputTokens: UsageTotal;
  costUsd: UsageTotal;
}
export interface MemberUsage { agentId: string; name: string; cli: string; isLeader: boolean; summary: UsageSummary }
export interface ProjectUsage {
  projectId: string;
  members: MemberUsage[];
  assistant?: UsageSummary | null;
  total: UsageSummary;
}

export type ProjectStatus = "idle" | "discussing" | "executing" | "waiting_user";

export const STATUS_LABELS: Record<ProjectStatus, string> = {
  idle: "空闲",
  discussing: "讨论中",
  executing: "执行中",
  waiting_user: "等待用户",
};

export interface Project {
  id: string;
  name: string;
  description: string;
  folderPath: string;
  status: ProjectStatus;
  createdAt: number;
  updatedAt: number;
}

export interface ProjectSummary extends Project {
  agentCount: number;
  folderExists: boolean;
}

export interface Agent {
  id: string;
  projectId: string;
  name: string;
  role: string;
  persona: string;
  personaDirty: boolean;
  cli: string;
  model: string | null;
  /** 非 Dsh CLI 的推理强度；Dsh 的强度在 model 的 JSON 里。空表示沿用 CLI 配置 */
  reasoningEffort?: string | null;
  /** 空值使用适配器的默认执行档位 */
  executionPermission?: string | null;
  isLeader: boolean;
  sessionId: string | null;
  lastSeenMessageId: number | null;
  seatIndex: number;
  createdAt: number;
  /** 当前活跃会话最近一轮回报的输入侧上下文体积（input + cacheRead + cacheCreation） */
  sessionContextTokens?: number | null;
}

/** 新建和编辑成员共用的输入 */
export interface AgentInput {
  name: string;
  role: string;
  persona: string;
  cli: string;
  model: string | null;
  reasoningEffort?: string | null;
  executionPermission?: string | null;
  isLeader: boolean;
}

export interface RuleDoc {
  filename: string;
  content: string;
}

export interface PersonaTemplate {
  role: string;
  persona: string;
}

export interface ProjectDetail {
  project: Project;
  agents: Agent[];
  folderExists: boolean;
}

export interface NewProjectInput {
  name: string;
  description: string;
  folderPath: string;
  rules: RuleDoc[];
  agents: AgentInput[];
}

export interface ModelInfo { requestedModel: string | null; reportedModel: string | null; runStatus: string | null }
export interface Message {
  id: number;
  projectId: string;
  senderType: string;
  senderAgentId: string | null;
  kind: string;
  content: string;
  round: number | null;
  createdAt: number;
  modelInfo: ModelInfo | null;
}
export type AgentStatus = "idle" | "thinking" | "talking" | "working" | "error";
export interface MessageDelta { projectId: string; runId: string; seq: number; agentId: string; text: string }
export interface MessageNew { projectId: string; runId: string | null; message: Message }
export interface AgentStatusEvent { projectId: string; runId: string | null; agentId: string; status: AgentStatus }
export interface RunFinished {
  projectId: string; runId: string; agentId: string; seq: number;
  status: "ok" | "failed" | "timeout" | "cancelled"; error: string | null;
  replacement?: { runId: string; messageId: number };
}
export interface RunActivityEntry {
  seq: number;
  kind: "stage" | "tool" | "thinking" | "writing" | "retry" | string;
  text: string;
  at: number;
}
export interface RunActivityEvent {
  projectId: string;
  runId: string;
  agentId: string;
  stage: string;
  startedAt: number;
  entry: RunActivityEntry;
}
export interface RuntimeSnapshot {
  projectId: string;
  runId: string;
  agentId: string;
  messageId?: number | null;
  status: AgentStatus;
  seq: number;
  partialText: string;
  stage?: string;
  startedAt?: number;
  activities?: RunActivityEntry[];
}
export interface CleanupNotice { runId: string; projectId: string | null; folderPath: string }
export interface ProjectRuntime {
  active: RuntimeSnapshot | null;
  activeRuns?: RuntimeSnapshot[];
  cleanupRequired: CleanupNotice[];
}
export interface SendMessageResponse { runId: string; userMessage: Message; agentMessageId: number }

export interface FileEntry { path: string; name: string; isDir: boolean }
export interface FileListing { entries: FileEntry[]; truncated: boolean }
/** paths 是这一批改动；changed 是当前高亮的全集，新指令开始时为空。 */
export interface FilesChanged { projectId: string; paths: string[]; changed: string[] }
export interface RulesChanged { projectId: string; version: string }

export interface AskOption {
  label: string;
  description: string;
  recommended: boolean;
}

export interface PendingQuestion {
  question: string;
  options: AskOption[];
}

export interface Instruction {
  id: string;
  projectId: string;
  sourceMessageId: number;
  kind: string;
  targetAgentId: string | null;
  phase: string;
  status: string;
  discussRounds: number;
  turnCount: number;
  currentBatch: string | null;
  resumePhase: string | null;
  contextSnapshotJson: string | null;
  waitReason: string | null;
  createdAt: number;
  updatedAt: number;
  finishedAt: number | null;
  elevatedAllowed: boolean;
  goalMode?: boolean;
  pendingQuestion?: PendingQuestion | null;
}

export interface TaskDeliverables {
  files: string[];
  requiredHeadings: string[];
  criteria: string[];
  checkCommand: string | null;
  forbiddenTerms?: string[];
  requiredTerms?: string[];
}
export interface VerificationCheck {
  kind: "file" | "heading" | "command" | "forbidden_term" | "required_term" | string;
  target: string;
  passed: boolean;
  detail: string;
}
export interface TaskVerification {
  passed: boolean;
  checkedAt: number;
  checks: VerificationCheck[];
  summary: string;
}
export interface TaskItem {
  id: string;
  projectId: string;
  instructionMessageId: number | null;
  assigneeAgentId: string | null;
  title: string;
  detail: string;
  orderIndex: number;
  status: string;
  reworkCount: number;
  reportMessageId: number | null;
  createdAt: number;
  finishedAt: number | null;
  instructionId: string | null;
  batchId: string | null;
  supersededByTaskId: string | null;
  deliverables?: TaskDeliverables | null;
  verification?: TaskVerification | null;
}
export interface ProjectEventMap {
  "message:delta": MessageDelta;
  "message:new": MessageNew;
  "agent:status": AgentStatusEvent;
  "run:activity": RunActivityEvent;
  "run:finished": RunFinished;
  "files:changed": FilesChanged;
  "rules:changed": RulesChanged;
}

export interface DraftMember { name: string; role: string; persona: string }
export interface DraftInput {
  draftId: string;
  projectId?: string | null;
  folderPath: string;
  projectName: string;
  description: string;
  rules: RuleDoc[];
  members: DraftMember[];
  memberName: string | null;
  role: string | null;
  currentText: string | null;
  targetFilename: string | null;
  feedback: string | null;
}
export interface DraftResponse {
  draftId: string;
  runId: string;
  draft: RuleDoc[] | string | null;
  rawText: string;
  assistantReply?: string | null;
  sessionId: string | null;
  error: string | null;
}
export interface AssistantDelta { draftId: string; runId: string; seq: number; text: string }

export interface FilePreview {
  path: string;
  content: string;
  sizeBytes: number;
  truncated: boolean;
  isMarkdown: boolean;
}

export interface FileDiff {
  path: string;
  status: "not_git" | "clean" | "modified" | "untracked" | "binary" | string;
  diff: string;
  additions: number;
  deletions: number;
  truncated: boolean;
  canRevert: boolean;
}

export interface RuleLesson {
  source: string;
  title: string;
  clause: string;
}

export interface RuleLessonReport {
  instructionId: string | null;
  lessons: RuleLesson[];
  suggestedMarkdown: string;
}
