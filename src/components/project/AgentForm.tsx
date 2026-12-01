import { useEffect, useState } from "react";
import { api } from "../../api";
import { defaultModelHint, memberModelOptions, selectableClis } from "../../lib/cliConfig";
import { normalizeName } from "../../lib/mentions";
import { composePersona, emptyPersona, parsePersona } from "../../lib/persona";
import { keepEffortForCli, reasoningOptions, supportsReasoningEffort } from "../../lib/reasoning";
import { validateAgent } from "../../lib/wizard";
import type { AgentInput, CliConfig, CliInfo, DraftInput, PersonaTemplate } from "../../types";
import { DshModelSelect } from "../settings/DshModelSelect";
import { Select } from "../ui/Select";
import { Button, Field, inputClass } from "../ui/ui";
import { AssistantDraftDialog } from "./AssistantDraftDialog";
import { PersonaEditor } from "./PersonaEditor";

interface Props {
  /** 编辑已有成员时传入；新建时不传 */
  initial?: AgentInput;
  /** 编辑时，项目非空闲状态下锁定执行权限。 */
  permissionLocked?: boolean;
  clis: CliInfo[];
  templates: PersonaTemplate[];
  /** 同项目里其他成员的名字，用于查重 */
  takenNames: string[];
  /** 为 true 时"组长"锁定为选中：项目的第一个成员，或正在编辑现任组长 */
  forceLeader: boolean;
  submitLabel: string;
  /** 抛出的错误会显示在表单里 */
  onSubmit: (input: AgentInput) => void | Promise<void>;
  onCancel: () => void;
  draftContext?: Omit<DraftInput, "draftId" | "currentText" | "feedback" | "memberName" | "role" | "targetFilename">;
  assistantUnavailableReason?: string;
}

export function AgentForm({
  initial,
  permissionLocked = false,
  clis,
  templates,
  takenNames,
  forceLeader,
  submitLabel,
  onSubmit,
  onCancel,
  draftContext,
  assistantUnavailableReason,
}: Props) {
  const [name, setName] = useState(initial?.name ?? "");
  const [role, setRole] = useState(initial?.role ?? "");
  const [cli, setCli] = useState(initial?.cli ?? clis.find((c) => c.installed && c.supported)?.id ?? "");
  const [model, setModel] = useState(initial?.model ?? "");
  const [effort, setEffort] = useState(initial?.cli === "dsh" ? "" : initial?.reasoningEffort ?? "");
  const [permission, setPermission] = useState(initial?.executionPermission ?? "");
  const [isLeader, setIsLeader] = useState(forceLeader || (initial?.isLeader ?? false));
  const [persona, setPersona] = useState(initial?.persona ?? composePersona(emptyPersona()));
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [draftOpen, setDraftOpen] = useState(false);

  const [configs, setConfigs] = useState<CliConfig[]>([]);
  useEffect(() => {
    let disposed = false;
    api.listCliConfigs()
      .then((list) => { if (!disposed) setConfigs(list); })
      .catch(() => { if (!disposed) setConfigs([]); });
    return () => {
      disposed = true;
    };
  }, []);
  useEffect(() => {
    if (initial) return;
    if (configs.length === 0) {
      if (!cli) {
        const fallback = clis.find((c) => c.installed && c.supported)?.id ?? "";
        if (fallback) setCli(fallback);
      }
      return;
    }
    const allowed = selectableClis(configs).map((c) => c.id);
    const next = allowed.includes(cli) ? cli : allowed[0] ?? "";
    if (next === cli) return;
    setCli(next);
    setModel("");
    setEffort((current) => keepEffortForCli(next, current));
    setPermission("");
  }, [configs, clis, initial, cli]);

  const allowedIds = new Set(selectableClis(configs, initial?.cli).map((c) => c.id));
  const visibleClis = configs.length === 0 ? clis : clis.filter((c) => allowedIds.has(c.id));
  const cliConfig = configs.find((c) => c.id === cli);
  const selected = clis.find((c) => c.id === cli);
  const permissions = selected?.executionPermissions;
  const modelChoice = memberModelOptions(cliConfig, model);
  const closed = (id: string) => configs.find((c) => c.id === id)?.enabled === false;
  const template = templates.find((t) => t.role === role.trim());

  function changeRole(next: string) {
    setRole(next);
    const match = templates.find((t) => t.role === next.trim());
    const personaIsBlank = Object.values(parsePersona(persona)).every((text) => text === "");
    if (match && personaIsBlank) setPersona(match.persona);
  }

  async function submit() {
    const input: AgentInput = {
      name: name.trim(),
      role: role.trim(),
      persona,
      cli,
      model: model.trim() || null,
      reasoningEffort: supportsReasoningEffort(cli) && effort ? effort : null,
      executionPermission: permission || null,
      isLeader,
    };
    const duplicate = takenNames.some((other) => normalizeName(other) === normalizeName(input.name));
    const problem =
      permissionLocked && (cli !== initial?.cli || permission !== (initial?.executionPermission ?? ""))
        ? "请在项目空闲时修改成员 CLI 或执行权限"
        : !cli
          ? "没有可选的 CLI（未启用或未安装），请先在系统设置的应用管理中启用"
          : !initial && closed(cli)
            ? "该 CLI 已在应用管理中关闭，请先在系统设置里启用"
            : duplicate
              ? `成员名「${input.name}」已存在`
              : !selected?.supported
                ? "该 CLI 尚未接入"
                : !selected.installed
                  ? "请先安装所选 CLI"
                  : validateAgent(input, takenNames);
    if (problem) {
      setError(problem);
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await onSubmit(input);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="space-y-4">
      <div className="grid grid-cols-1 gap-3.5 sm:grid-cols-2">
        <Field label="名字">
          <input className={inputClass} value={name} placeholder="例如：林岚" onChange={(e) => setName(e.target.value)} />
        </Field>
        <Field label="角色">
          <input
            className={inputClass}
            list="preset-roles"
            value={role}
            placeholder="选择预设或自行填写"
            onChange={(e) => changeRole(e.target.value)}
          />
          <datalist id="preset-roles">
            {templates.map((t) => (
              <option key={t.role} value={t.role} />
            ))}
          </datalist>
        </Field>
        <Field label="CLI">
          <Select
            aria-label="CLI"
            value={cli}
            disabled={permissionLocked || busy}
            onChange={(value) => {
              if (value === cli) return;
              setCli(value);
              setModel("");
              setEffort((current) => keepEffortForCli(value, current));
              setPermission(value === initial?.cli ? initial.executionPermission ?? "" : "");
            }}
            options={[
              { value: "", label: "请选择", disabled: true },
              ...visibleClis.map((c) => ({
                value: c.id,
                disabled: !c.installed || !c.supported,
                label: `${c.label}${
                  !c.supported ? "（尚未接入）" : c.installed ? (c.version ? `（${c.version}）` : "") : "（未安装）"
                }${closed(c.id) ? "（已关闭）" : ""}`,
              })),
            ]}
          />
        </Field>
        <Field
          label={
            cli === "dsh"
              ? "模型（读取 Dsh 已配置的模型）"
              : modelChoice.restricted
                ? "模型（应用管理白名单）"
                : "模型（可选，留空用默认）"
          }
        >
          {cli === "dsh" ? (
            <DshModelSelect value={model} onChange={setModel} config={cliConfig} />
          ) : modelChoice.restricted ? (
            <Select
              aria-label="模型"
              value={model}
              onChange={setModel}
              options={[{ value: "", label: defaultModelHint(cliConfig) }, ...modelChoice.options]}
            />
          ) : (
            <input className={`${inputClass} font-mono text-xs`} value={model} onChange={(e) => setModel(e.target.value)} />
          )}
        </Field>
        {supportsReasoningEffort(cli) && (
          <Field label="推理强度（可选，留空沿用 CLI 配置）">
            <Select
              aria-label="推理强度"
              value={effort}
              onChange={setEffort}
              options={reasoningOptions(cli, effort).map(({ value, label }) => ({ value, label }))}
            />
          </Field>
        )}
      </div>

      {permissions && (() => {
        const defaultExecLabel =
          permissions.options.find(({ id }) => id === permissions.defaultExecute)?.label ?? permissions.defaultExecute;
        const grokStrictPermission =
          cli === "grok" && Boolean(permission) && permission !== permissions.defaultExecute;
        return (
          <Field
            label="执行权限"
            hint={
              <>
                {permissionLocked ? "项目空闲时可修改工具引擎和执行权限。" : "用于派工与直接点名，切换档位后会开启新会话。"}
                讨论与审校阶段固定为只读查阅。
                {grokStrictPermission && (
                  <span className="mt-1 block text-warn">
                    提示：Grok 无头模式在非「跳过常规审批」档位下，终端命令与部分文件编辑会被直接拦截取消；建议保持默认，或在项目内开启「受阻时自动提权」。
                  </span>
                )}
              </>
            }
          >
            <Select
              aria-label="执行权限"
              value={permission}
              onChange={setPermission}
              disabled={permissionLocked || busy}
              options={[
                { value: "", label: `默认（${defaultExecLabel}）` },
                ...permissions.options.map(({ id, label }) => ({ value: id, label })),
                ...(permission && !permissions.options.some(({ id }) => id === permission)
                  ? [{ value: permission, label: `${permission}（当前不可用）`, disabled: true }]
                  : []),
              ]}
            />
          </Field>
        );
      })()}

      <label className="flex items-center gap-2 rounded-lg border border-line bg-surface-subtle/60 px-3 py-2 text-[13px] text-ink">
        <input
          type="checkbox"
          checked={isLeader}
          disabled={forceLeader}
          onChange={(e) => setIsLeader(e.target.checked)}
        />
        <span className="font-medium">设为组长</span>
        <span className="text-xs text-ink-muted">
          {forceLeader ? "每个项目必须有一个组长" : "勾选后原组长自动卸任"}
        </span>
      </label>

      <div className="space-y-2.5 border-t border-line pt-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <span className="text-[13px] font-medium text-ink">四段式人设</span>
          <div className="flex flex-wrap gap-2">
            <Button disabled={!draftContext} title={assistantUnavailableReason} onClick={() => setDraftOpen(true)}>
              让助理起草
            </Button>
            <Button disabled={!template} onClick={() => template && setPersona(template.persona)}>
              套用「{role.trim() || "预设角色"}」模板
            </Button>
          </div>
        </div>
        <PersonaEditor value={persona} onChange={setPersona} />
        <p className="text-xs text-ink-muted">
          人设边界通过提示词表达；实际写入范围取决于 CLI 权限档位与原生配置，可能超出项目目录。
        </p>
      </div>

      {error && (
        <p role="alert" className="rounded-lg border border-danger-border bg-danger-soft px-3 py-2 text-xs text-danger">
          {error}
        </p>
      )}
      {!draftContext && (
        <p className="text-xs text-ink-muted">
          {assistantUnavailableReason ?? "选择项目文件夹并检测到已接入的 CLI 后可起草"}
        </p>
      )}

      <div className="flex justify-end gap-2 border-t border-line pt-4">
        <Button onClick={onCancel}>取消</Button>
        <Button variant="primary" disabled={busy} onClick={submit}>
          {submitLabel}
        </Button>
      </div>

      {draftOpen && draftContext && (
        <AssistantDraftDialog
          kind="persona"
          context={{
            ...draftContext,
            memberName: name.trim() || null,
            role: role.trim() || null,
            targetFilename: null,
          }}
          initialDraft={persona}
          onGenerate={api.draftPersona}
          onRewrite={(feedback, draftId, currentText) =>
            api.draftPersona({
              ...draftContext,
              memberName: name.trim() || null,
              role: role.trim() || null,
              targetFilename: null,
              draftId,
              currentText,
              feedback,
            })
          }
          onAccept={(draft) => {
            if (typeof draft === "string") setPersona(draft);
          }}
          onCancel={() => setDraftOpen(false)}
        />
      )}
    </div>
  );
}
