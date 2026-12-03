import { open } from "@tauri-apps/plugin-dialog";
import { useEffect, useRef, useState } from "react";
import { Link, useNavigate } from "react-router";
import { api } from "../api";
import { AppShell } from "../components/layout/AppShell";
import { AgentForm } from "../components/project/AgentForm";
import { AssistantDraftDialog } from "../components/project/AssistantDraftDialog";
import { RulesEditor } from "../components/project/RulesEditor";
import { Icon } from "../components/ui/Icon";
import { Button, Field, buttonClass, inputClass } from "../components/ui/ui";
import { closedCliIds } from "../lib/cliConfig";
import { assistantAvailable } from "../lib/clis";
import { INDUSTRY_PACKS, buildPackAgents, buildPackRules, type IndustryPack } from "../lib/industryPacks";
import {
  MAX_AGENTS,
  nextEditingIndexAfterRemove,
  personaSummary,
  removeAgentAt,
  setLeaderAt,
  updateAgentAt,
  validateBasics,
  validateRules,
  validateTeam,
} from "../lib/wizard";
import type { AgentInput, CliInfo, DraftInput, DraftMember, PersonaTemplate, RuleDoc } from "../types";

const STEPS = [
  { title: "基本信息", note: "名称、目录与目标" },
  { title: "规章制度", note: "团队共同工作规范" },
  { title: "组建团队", note: "配置组长与分工成员" },
];

const SAMPLE_PROJECT_NAMES = new Set(INDUSTRY_PACKS.map((pack) => pack.sampleProjectName));
const SAMPLE_DESCRIPTIONS = new Set(INDUSTRY_PACKS.map((pack) => pack.sampleDescription));

/** 新建项目三步向导。全部内容只在内存里，点"完成创建"才一次性提交给后端。 */
export default function ProjectWizard() {
  const navigate = useNavigate();
  const [step, setStep] = useState(0);
  const [name, setName] = useState("");
  const [folderPath, setFolderPath] = useState("");
  const [description, setDescription] = useState("");
  const [rules, setRules] = useState<RuleDoc[]>([]);
  const [agents, setAgents] = useState<AgentInput[]>([]);
  const [adding, setAdding] = useState(false);
  const [editingIndex, setEditingIndex] = useState<number | null>(null);
  const [ruleTemplates, setRuleTemplates] = useState<RuleDoc[]>([]);
  const [personaTemplates, setPersonaTemplates] = useState<PersonaTemplate[]>([]);
  const [clis, setClis] = useState<CliInfo[]>([]);
  const [templatesLoaded, setTemplatesLoaded] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [rulesDraftOpen, setRulesDraftOpen] = useState(false);
  const [selectedPackId, setSelectedPackId] = useState<string | null>(null);
  const [closedClis, setClosedClis] = useState<ReadonlySet<string>>(new Set());
  const pendingPackRef = useRef<IndustryPack | null>(null);
  const assistantReady = assistantAvailable(clis, closedClis);
  const assistantReason = assistantReady ? undefined : "没有已安装且已接入的 CLI";

  function fillPackResources(
    pack: IndustryPack,
    ruleTpls: RuleDoc[],
    personaTpls: PersonaTemplate[],
    cliList: CliInfo[],
    closed: ReadonlySet<string>,
  ) {
    if (ruleTpls.length > 0) {
      setRules(buildPackRules(pack, ruleTpls));
    }
    const defaultCli = cliList.find((c) => c.supported && c.installed && !closed.has(c.id))?.id ?? "";
    setAgents(personaTpls.length > 0 && defaultCli ? buildPackAgents(pack, personaTpls, defaultCli) : []);
    setAdding(false);
    setEditingIndex(null);
  }

  function applyIndustryPack(pack: IndustryPack) {
    setSelectedPackId(pack.id);
    setName((current) =>
      !current.trim() || SAMPLE_PROJECT_NAMES.has(current.trim()) ? pack.sampleProjectName : current,
    );
    setDescription((current) =>
      !current.trim() || SAMPLE_DESCRIPTIONS.has(current.trim()) ? pack.sampleDescription : current,
    );
    setError(null);
    if (!templatesLoaded) {
      pendingPackRef.current = pack;
      return;
    }
    fillPackResources(pack, ruleTemplates, personaTemplates, clis, closedClis);
  }

  const draftContext = (
    extra: Pick<DraftInput, "memberName" | "role" | "targetFilename">,
    excludeAgentIndex?: number,
  ): Omit<DraftInput, "draftId" | "currentText" | "feedback"> => ({
    ...extra,
    folderPath,
    projectName: name.trim(),
    description: description.trim(),
    rules,
    members: agents
      .filter((_, idx) => idx !== excludeAgentIndex)
      .map((agent): DraftMember => ({ name: agent.name, role: agent.role, persona: agent.persona })),
  });

  useEffect(() => {
    let disposed = false;
    Promise.all([
      api.listRuleTemplates(),
      api.listPersonaTemplates(),
      // 单次读取应用配置即可同时获得已接入 CLI 列表、执行权限与关闭状态；失败时回退 listClis
      api
        .listCliConfigs()
        .then((configs) => ({ cliList: configs.filter((c) => c.supported) as CliInfo[], configs }))
        .catch(async () => ({ cliList: await api.listClis(), configs: [] as Awaited<ReturnType<typeof api.listCliConfigs>> })),
    ])
      .then(([ruleTpls, personaTpls, { cliList, configs }]) => {
        if (disposed) return;
        const closed = closedCliIds(configs);
        setRuleTemplates(ruleTpls);
        setPersonaTemplates(personaTpls);
        setClis(cliList);
        setClosedClis(closed);
        setTemplatesLoaded(true);
        if (pendingPackRef.current) {
          const pack = pendingPackRef.current;
          pendingPackRef.current = null;
          fillPackResources(pack, ruleTpls, personaTpls, cliList, closed);
        } else {
          // 协作规范每个项目都需要，默认带上；用户可以改，也可以换成别的
          setRules((current) =>
            current.length > 0 ? current : ruleTpls.filter((t) => t.filename === "协作规范.md"),
          );
        }
      })
      .catch((e) => {
        if (!disposed) setError(String(e));
      });
    return () => {
      disposed = true;
    };
  }, []);

  async function pickFolder() {
    const picked = await open({ directory: true, multiple: false, title: "选择项目文件夹" });
    if (typeof picked === "string") setFolderPath(picked);
  }

  function goNext() {
    const problem = step === 0 ? validateBasics(name, folderPath) : validateRules(rules);
    if (problem) {
      setError(problem);
      return;
    }
    setError(null);
    setStep(step + 1);
  }

  function goBack() {
    setError(null);
    setAdding(false);
    setEditingIndex(null);
    setStep(step - 1);
  }

  function startAddAgent() {
    setEditingIndex(null);
    setAdding(true);
    setError(null);
  }

  function startEditAgent(index: number) {
    setAdding(false);
    setEditingIndex(index);
    setError(null);
  }

  function addAgent(input: AgentInput) {
    // 新成员被设为组长时，原组长卸任
    const others = input.isLeader ? agents.map((a) => ({ ...a, isLeader: false })) : agents;
    setAgents([...others, input]);
    setAdding(false);
    setError(null);
  }

  function saveEditedAgent(index: number, input: AgentInput) {
    setAgents((current) => updateAgentAt(current, index, input));
    setEditingIndex(null);
    setError(null);
  }

  function makeLeader(index: number) {
    setAgents((current) => setLeaderAt(current, index));
    setError(null);
  }

  function removeAgent(index: number) {
    setAgents((current) => removeAgentAt(current, index));
    setEditingIndex((current) => nextEditingIndexAfterRemove(current, index));
    setError(null);
  }

  function permissionLabelOf(cliId: string, permissionId?: string | null): string | null {
    if (!permissionId) return null;
    const options = clis.find((c) => c.id === cliId)?.executionPermissions?.options;
    return options?.find((opt) => opt.id === permissionId)?.label ?? permissionId;
  }

  async function finish() {
    const problem = validateTeam(agents);
    if (problem) {
      setError(problem);
      return;
    }
    setSaving(true);
    setError(null);
    try {
      const project = await api.createProject({
        name: name.trim(),
        description: description.trim(),
        folderPath: folderPath.trim(),
        rules,
        agents,
      });
      navigate(`/project/${project.id}`);
    } catch (e) {
      setError(String(e));
      setSaving(false);
    }
  }

  return (
    <AppShell>
      <main className="studio-page max-w-4xl">
        <header className="studio-page-head">
          <div>
            <p className="studio-kicker"><Icon name="plus" width="14" height="14" />工作空间 / 新建项目</p>
            <h1 className="studio-page-title">组建一支新团队</h1>
            <p className="studio-subtitle mt-1.5">完成三步设置后才会写入本地记录与规章文件，中途取消不留痕迹</p>
          </div>
          <Link to="/" className={buttonClass("ghost")}>取消</Link>
        </header>

        <ol className="mb-6 grid grid-cols-3 gap-3 text-sm">
          {STEPS.map((item, i) => {
            const done = i < step;
            const active = i === step;
            const inner = (
              <>
                <span
                  className={`grid size-6 shrink-0 place-items-center rounded-full text-xs font-medium tabular-nums ${
                    active
                      ? "bg-accent text-white"
                      : done
                        ? "bg-accent-soft text-accent"
                        : "bg-surface-subtle text-ink-muted"
                  }`}
                >
                  {done ? <Icon name="check" width="13" height="13" /> : i + 1}
                </span>
                <span className="min-w-0 text-left">
                  <span className="block truncate text-[13px] font-medium">{item.title}</span>
                  <span className="block truncate text-[11px] text-ink-muted">{item.note}</span>
                </span>
              </>
            );
            return (
              <li
                key={item.title}
                aria-current={active ? "step" : undefined}
                className={`rounded-xl border ${
                  active
                    ? "border-accent bg-surface text-ink shadow-[0_1px_2px_rgba(24,25,23,0.04)]"
                    : done
                      ? "border-accent-border bg-accent-soft/50 text-ink hover:border-accent"
                      : "border-line bg-surface/60 text-ink-muted"
                }`}
              >
                {done ? (
                  <button
                    type="button"
                    onClick={() => {
                      setError(null);
                      setAdding(false);
                      setEditingIndex(null);
                      setStep(i);
                    }}
                    className="flex w-full items-center gap-3 px-4 py-3 text-left"
                  >
                    {inner}
                  </button>
                ) : (
                  <div className="flex items-center gap-3 px-4 py-3">{inner}</div>
                )}
              </li>
            );
          })}
        </ol>

        <section className="rounded-xl border border-line bg-surface p-6 shadow-[0_1px_2px_rgba(24,25,23,0.03)]">
          {step === 0 && (
            <div className="space-y-4">
              <div className="space-y-2 rounded-lg border border-line bg-surface-subtle/50 p-3.5">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <span className="text-[13px] font-medium text-ink">行业场景模板（可选，一键预填规章与团队）</span>
                  {selectedPackId && (
                    <span className={`text-xs ${agents.length > 0 ? "text-accent" : "text-warn"}`}>
                      {!templatesLoaded
                        ? "正在载入模板与本地 CLI…"
                        : agents.length > 0
                          ? `已预填规章与 ${agents.length} 人默认团队，后续步骤可自由调整`
                          : "已预填行业规章；未检测到已安装的 CLI，请在下一步手动配置成员"}
                    </span>
                  )}
                </div>
                <div className="grid grid-cols-2 gap-2 sm:grid-cols-3">
                  {INDUSTRY_PACKS.map((pack) => {
                    const active = selectedPackId === pack.id;
                    return (
                      <button
                        key={pack.id}
                        type="button"
                        onClick={() => applyIndustryPack(pack)}
                        className={`rounded-lg border px-3 py-2 text-left transition ${
                          active
                            ? "border-accent bg-accent-soft/60 text-ink"
                            : "border-line bg-surface text-ink hover:border-line-strong"
                        }`}
                      >
                        <span className="block text-[13px] font-medium">{pack.name}</span>
                        <span className="block truncate text-[11px] text-ink-muted">{pack.tagline}</span>
                      </button>
                    );
                  })}
                </div>
              </div>
              <Field label="项目名称">
                <input
                  className={inputClass}
                  placeholder="例如：双12大促策划、慢病科普手册、订单计价模块"
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                />
              </Field>
              <Field label="项目文件夹" hint="可直接粘贴本地绝对路径或点击右侧选择已有目录">
                <div className="flex gap-2">
                  <input
                    className={`${inputClass} font-mono text-xs`}
                    aria-label="项目文件夹"
                    value={folderPath}
                    onChange={(e) => setFolderPath(e.target.value)}
                    placeholder="粘贴本地目录绝对路径，或点击右侧选择…"
                  />
                  <Button onClick={pickFolder}>
                    <Icon name="folder" width="15" height="15" />选择…
                  </Button>
                </div>
              </Field>
              <Field label="项目描述" hint="写清目标、受众与核心约束，会写入开场上下文供全体成员参考">
                <textarea
                  className={inputClass}
                  rows={5}
                  placeholder="描述项目要交付什么成果、面向谁、有哪些必须遵守的合规或业务边界"
                  value={description}
                  onChange={(e) => setDescription(e.target.value)}
                />
              </Field>
            </div>
          )}

          {step === 1 && (
            <div className="space-y-4">
              <div className="flex flex-wrap items-center justify-between gap-3 border-b border-line pb-3.5">
                <p className="text-[13px] text-ink-secondary">
                  规章是全体成员共同遵守的规范，保存至项目目录 <code className="rounded bg-surface-subtle px-1.5 py-0.5 font-mono text-xs text-ink">.imates/rules/</code>，至少保留一份。
                </p>
                <div className="flex items-center gap-2">
                  {!assistantReady && <span className="text-xs text-ink-muted">{assistantReason}</span>}
                  <Button
                    disabled={!assistantReady || !folderPath.trim() || !name.trim()}
                    title={!folderPath.trim() ? "先选择项目文件夹" : !name.trim() ? "先填写项目名称" : assistantReason}
                    onClick={() => setRulesDraftOpen(true)}
                  >
                    让助理起草规章
                  </Button>
                </div>
              </div>
              <RulesEditor rules={rules} templates={ruleTemplates} onChange={setRules} />
            </div>
          )}

          {step === 2 && (
            <div className="space-y-4">
              <div className="flex flex-wrap items-center justify-between gap-2 border-b border-line pb-3.5">
                <p className="text-[13px] text-ink-secondary">
                  点击成员或「编辑」可修改角色、CLI、模型、执行权限与四段式人设；至少配置 1 名组长（最多 {MAX_AGENTS} 人）。
                </p>
                {(adding || editingIndex !== null) && (
                  <span className="rounded-md border border-accent-border bg-accent-soft px-2 py-0.5 text-xs font-medium text-accent">
                    请先保存或取消当前成员编辑
                  </span>
                )}
              </div>

              {agents.length > 0 && (
                <ul className="space-y-2.5">
                  {agents.map((agent, i) => {
                    const editing = editingIndex === i;
                    const cliLabel = clis.find((c) => c.id === agent.cli)?.label ?? agent.cli;
                    const permissionLabel = permissionLabelOf(agent.cli, agent.executionPermission);
                    const summary = personaSummary(agent.persona);
                    return (
                      <li
                        key={`${i}-${agent.name}`}
                        className={
                          editing
                            ? "rounded-xl border border-accent-border bg-paper p-5"
                            : "flex flex-wrap items-center justify-between gap-3 rounded-lg border border-line bg-surface-subtle/50 px-3.5 py-2.5 text-sm transition-colors hover:border-line-strong hover:bg-surface"
                        }
                      >
                        {editing ? (
                          <div className="space-y-4">
                            <div className="flex items-center justify-between gap-2 border-b border-line pb-3">
                              <div className="flex items-center gap-2 text-sm font-medium text-ink">
                                <span>正在编辑：{agent.name}</span>
                                {agent.isLeader && (
                                  <span className="rounded-md border border-accent-border bg-accent-soft px-1.5 py-0.5 text-[11px] font-medium text-accent">
                                    组长
                                  </span>
                                )}
                              </div>
                              <Button
                                className="min-h-8 px-2.5 py-1 text-xs"
                                onClick={() => setEditingIndex(null)}
                              >
                                收起
                              </Button>
                            </div>
                            <AgentForm
                              key={`edit-${i}-${agent.name}`}
                              initial={agent}
                              clis={clis}
                              templates={personaTemplates}
                              takenNames={agents.filter((_, idx) => idx !== i).map((a) => a.name)}
                              forceLeader={agent.isLeader}
                              submitLabel="保存修改"
                              onSubmit={(input) => saveEditedAgent(i, input)}
                              onCancel={() => setEditingIndex(null)}
                              draftContext={
                                folderPath.trim() && name.trim() && assistantReady
                                  ? draftContext({ memberName: null, role: null, targetFilename: null }, i)
                                  : undefined
                              }
                              assistantUnavailableReason={assistantReason}
                            />
                          </div>
                        ) : (
                          <>
                            <button
                              type="button"
                              onClick={() => startEditAgent(i)}
                              className="min-w-0 flex-1 text-left"
                            >
                              <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                                <span className="font-medium text-ink">{agent.name}</span>
                                {agent.isLeader && (
                                  <span className="rounded-md border border-accent-border bg-accent-soft px-1.5 py-0.5 text-[11px] font-medium text-accent">
                                    组长
                                  </span>
                                )}
                                <span className="text-xs text-ink-secondary">
                                  {agent.role} · {cliLabel}
                                </span>
                                {agent.model && (
                                  <span className="rounded bg-surface px-1.5 py-0.5 font-mono text-[11px] text-ink-secondary ring-1 ring-inset ring-line">
                                    {agent.model}
                                  </span>
                                )}
                                {agent.reasoningEffort && (
                                  <span className="rounded bg-surface px-1.5 py-0.5 text-[11px] text-ink-secondary ring-1 ring-inset ring-line">
                                    推理 {agent.reasoningEffort}
                                  </span>
                                )}
                                {permissionLabel && (
                                  <span className="rounded bg-surface px-1.5 py-0.5 text-[11px] text-ink-secondary ring-1 ring-inset ring-line">
                                    {permissionLabel}
                                  </span>
                                )}
                              </div>
                              <p className="mt-1 truncate text-xs text-ink-muted">
                                {summary || "点击编辑完善成员定位与职责"}
                              </p>
                            </button>
                            <div className="flex shrink-0 items-center gap-1.5">
                              {!agent.isLeader && (
                                <Button
                                  className="min-h-8 px-2.5 py-1 text-xs"
                                  onClick={() => makeLeader(i)}
                                >
                                  设为组长
                                </Button>
                              )}
                              <Button
                                className="min-h-8 px-2.5 py-1 text-xs"
                                onClick={() => startEditAgent(i)}
                              >
                                编辑
                              </Button>
                              <Button
                                variant="danger"
                                className="min-h-8 px-2.5 py-1 text-xs"
                                onClick={() => removeAgent(i)}
                              >
                                移除
                              </Button>
                            </div>
                          </>
                        )}
                      </li>
                    );
                  })}
                </ul>
              )}

              {adding ? (
                <div className="rounded-xl border border-accent-border bg-paper p-5">
                  <div className="mb-4 flex items-center justify-between gap-2 border-b border-line pb-3">
                    <span className="text-sm font-medium text-ink">新增团队成员</span>
                    <Button className="min-h-8 px-2.5 py-1 text-xs" onClick={() => setAdding(false)}>
                      收起
                    </Button>
                  </div>
                  <AgentForm
                    clis={clis}
                    templates={personaTemplates}
                    takenNames={agents.map((a) => a.name)}
                    forceLeader={agents.length === 0}
                    submitLabel="添加"
                    onSubmit={addAgent}
                    onCancel={() => setAdding(false)}
                    draftContext={
                      folderPath.trim() && name.trim() && assistantReady
                        ? draftContext({ memberName: null, role: null, targetFilename: null })
                        : undefined
                    }
                    assistantUnavailableReason={assistantReason}
                  />
                </div>
              ) : (
                <Button disabled={agents.length >= MAX_AGENTS} onClick={startAddAgent}>
                  <Icon name="plus" width="15" height="15" />
                  添加成员（{agents.length}/{MAX_AGENTS}）
                </Button>
              )}
            </div>
          )}
        </section>

        {error && (
          <p role="alert" className="mt-4 rounded-lg border border-danger-border bg-danger-soft px-3.5 py-2.5 text-sm text-danger">
            {error}
          </p>
        )}

        {rulesDraftOpen && (
          <AssistantDraftDialog
            kind="rules"
            context={draftContext({ memberName: null, role: null, targetFilename: null })}
            initialDraft={rules}
            onGenerate={api.draftRules}
            onAccept={(draft) => {
              if (Array.isArray(draft)) setRules(draft);
            }}
            onCancel={() => setRulesDraftOpen(false)}
          />
        )}

        <footer className="mt-5 flex items-center justify-between">
          <Button disabled={step === 0} onClick={goBack}>
            上一步
          </Button>
          {step < 2 ? (
            <Button variant="primary" onClick={goNext}>
              下一步<Icon name="arrow" width="15" height="15" />
            </Button>
          ) : (
            <Button
              variant="primary"
              disabled={saving || adding || editingIndex !== null}
              title={adding || editingIndex !== null ? "请先保存或取消当前成员编辑" : undefined}
              onClick={finish}
            >
              {saving ? "正在创建…" : "完成创建"}
            </Button>
          )}
        </footer>
      </main>
    </AppShell>
  );
}
