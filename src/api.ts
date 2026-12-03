import { listen } from "@tauri-apps/api/event";
import { invoke } from "@tauri-apps/api/core";
import type {
  ProxySettings,
  ProxyState,
  Agent,
  Message,
  FileListing,
  FilePreview,
  FileDiff,
  ProjectRuntime,
  ProjectUsage,
  SendMessageResponse,
  Instruction,
  TaskItem,
  ProjectEventMap,
  DraftInput,
  DraftResponse,
  AssistantDelta,
  AgentInput,
  CliConfig,
  CliConfigInput,
  CliInfo,
  CliModelCatalog,
  NewProjectInput,
  PersonaTemplate,
  Project,
  ProjectDetail,
  ProjectSummary,
  RuleDoc,
  RuleLessonReport,
  RuntimeSettings,
} from "./types";

// 后端失败时 invoke 会 reject，值是一句中文说明；调用方用 String(e) 展示即可。
export const api = {
  getDshSettings: () => invoke<import("./types").DshSettings>("get_dsh_settings"),
  saveDshSettings: (settings: import("./types").DshSettings) => invoke<import("./types").DshSettings>("save_dsh_settings", { settings }),
  listDshModels: (profile: import("./types").DshProfile) => invoke<import("./types").DshCatalog>("list_dsh_models", { profile }),
  getNetworkProxy: () => invoke<ProxyState>("get_network_proxy"),
  saveNetworkProxy: (settings: ProxySettings) => invoke<ProxyState>("save_network_proxy", { settings }),
  getRuntimeSettings: () => invoke<RuntimeSettings>("get_runtime_settings"),
  saveRuntimeSettings: (settings: RuntimeSettings) => invoke<RuntimeSettings>("save_runtime_settings", { settings }),
  draftRules: (input: DraftInput) => invoke<DraftResponse>("draft_rules", { input }),
  draftPersona: (input: DraftInput) => invoke<DraftResponse>("draft_persona", { input }),
  cancelDraft: (draftId: string) => invoke<void>("cancel_draft", { draftId }),
  listenAssistantEvent: (receive: (payload: AssistantDelta) => void) =>
    listen<AssistantDelta>("assistant:delta", (event) => receive(event.payload)),
  listClis: () => invoke<CliInfo[]>("list_clis"),
  listCliConfigs: (forceRefresh = false) =>
    invoke<CliConfig[]>("list_cli_configs", forceRefresh ? { forceRefresh: true } : {}),
  saveCliConfig: (id: string, config: CliConfigInput) => invoke<CliConfig>("save_cli_config", { id, config }),
  listCliModels: (id: string, fromProvider = false) => invoke<CliModelCatalog>("list_cli_models", { id, fromProvider }),
  listMessages: (projectId: string, beforeId: number | null = null, limit = 50) =>
    invoke<Message[]>("list_messages", { projectId, beforeId, limit }),
  sendMessage: (projectId: string, content: string) => invoke<SendMessageResponse>("send_message", { projectId, content }),
  stopProject: (projectId: string) => invoke<void>("stop_project", { projectId }),
  listInstructions: (projectId: string) => invoke<Instruction[]>("list_instructions", { projectId }),
  resumeInstruction: (instructionId: string, action: "retry" | "supplement" | "abandon", note?: string | null) =>
    invoke<Instruction>("resume_instruction", { instructionId, action, note: note ?? null }),
  retryBlockedTask: (taskId: string) => invoke<Instruction>("retry_blocked_task", { taskId }),
  getProjectElevation: (projectId: string) => invoke<boolean>("get_project_elevation", { projectId }),
  saveProjectElevation: (projectId: string, allowed: boolean) =>
    invoke<boolean>("save_project_elevation", { projectId, allowed }),
  getProjectGoalMode: (projectId: string) => invoke<boolean>("get_project_goal_mode", { projectId }),
  saveProjectGoalMode: (projectId: string, enabled: boolean) =>
    invoke<boolean>("save_project_goal_mode", { projectId, enabled }),
  listTasks: (instructionId: string) => invoke<TaskItem[]>("list_tasks", { instructionId }),
  getProjectRuntime: (projectId: string) => invoke<ProjectRuntime>("get_project_runtime", { projectId }),
  confirmRuntimeCleanup: (runId: string) => invoke<void>("confirm_runtime_cleanup", { runId }),
  getProjectUsage: (projectId: string) => invoke<ProjectUsage>("get_project_usage", { projectId }),
  listenProjectEvent: <K extends keyof ProjectEventMap>(name: K, receive: (payload: ProjectEventMap[K]) => void) =>
    listen<ProjectEventMap[K]>(name, (event) => receive(event.payload)),

  listProjects: () => invoke<ProjectSummary[]>("list_projects"),
  createProject: (input: NewProjectInput) => invoke<Project>("create_project", { input }),
  getProject: (id: string) => invoke<ProjectDetail>("get_project", { id }),
  updateProject: (id: string, name: string, description: string, folderPath: string) =>
    invoke<Project>("update_project", { id, name, description, folderPath }),
  deleteProject: (id: string) => invoke<void>("delete_project", { id }),

  createAgent: (projectId: string, input: AgentInput) =>
    invoke<Agent>("create_agent", { projectId, input }),
  updateAgent: (id: string, input: AgentInput) => invoke<Agent>("update_agent", { id, input }),
  deleteAgent: (id: string) => invoke<void>("delete_agent", { id }),
  resetAgentSession: (id: string) => invoke<Agent>("reset_agent_session", { id }),

  listRules: (projectId: string) => invoke<RuleDoc[]>("list_rules", { projectId }),
  saveRule: (projectId: string, filename: string, content: string) =>
    invoke<void>("save_rule", { projectId, filename, content }),
  deleteRule: (projectId: string, filename: string) =>
    invoke<void>("delete_rule", { projectId, filename }),

  listRuleTemplates: () => invoke<RuleDoc[]>("list_rule_templates"),
  listPersonaTemplates: () => invoke<PersonaTemplate[]>("list_persona_templates"),
  listFiles: (projectId: string, query?: string) =>
    invoke<FileListing>("list_files", query?.trim() ? { projectId, query: query.trim() } : { projectId }),
  openFile: (projectId: string, path: string) => invoke<void>("open_file", { projectId, path }),
  readProjectFile: (projectId: string, path: string) =>
    invoke<FilePreview>("read_project_file", { projectId, path }),
  readProjectFileDiff: (projectId: string, path: string) =>
    invoke<FileDiff>("read_project_file_diff", { projectId, path }),
  revertProjectFile: (projectId: string, path: string) =>
    invoke<void>("revert_project_file", { projectId, path }),
  suggestRuleLessons: (projectId: string) =>
    invoke<RuleLessonReport>("suggest_rule_lessons", { projectId }),
  watchProject: (projectId: string) => invoke<string[]>("watch_project", { projectId }),
};
