import { useEffect, useRef, useState } from "react";
import { api } from "../../api";
import {
  acceptDraftResponse,
  canApplyPersona,
  canApplyRules,
  canSendFeedback,
  mergeDraftRules,
  normalizeNewRuleName,
} from "../../lib/drafts";
import { isValidRuleFilename, validateRules } from "../../lib/wizard";
import type { DraftInput, DraftResponse, RuleDoc } from "../../types";
import { Icon } from "../ui/Icon";
import { Button, Modal, inputClass } from "../ui/ui";
import { MessageContent } from "./MessageContent";
import { PersonaEditor } from "./PersonaEditor";

export type DraftContext = Omit<DraftInput, "draftId" | "currentText" | "feedback">;

interface Props {
  kind: "rules" | "persona";
  context: DraftContext;
  initialDraft: RuleDoc[] | string;
  acceptLabel?: string;
  onGenerate: (input: DraftInput) => Promise<DraftResponse>;
  onRewrite?: (feedback: string, draftId: string, currentText: string) => Promise<DraftResponse>;
  onAccept: (draft: RuleDoc[] | string) => void | Promise<void>;
  onCancel: () => void;
}

interface ChatTurn {
  id: string;
  role: "user" | "assistant";
  text: string;
  targetLabel?: string;
  updatedFiles?: string[];
  rawText?: string;
  error?: string;
}

function rulesText(rules: RuleDoc[]): string {
  return rules.map((rule) => `=== FILE: ${rule.filename} ===\n${rule.content}`).join("\n") + "\n=== END ===";
}

export function AssistantDraftDialog({
  kind,
  context,
  initialDraft,
  acceptLabel = "应用到编辑器",
  onGenerate,
  onAccept,
  onCancel,
}: Props) {
  const initialRules = Array.isArray(initialDraft) ? initialDraft.map((r) => ({ ...r })) : [];
  const lockedTarget = kind === "rules" ? context.targetFilename : null;

  const [rules, setRules] = useState<RuleDoc[]>(initialRules);
  const [selectedTarget, setSelectedTarget] = useState<string | null>(
    lockedTarget ?? initialRules[0]?.filename ?? null,
  );
  const [viewMode, setViewMode] = useState<"preview" | "edit">(
    initialRules[0]?.content.trim() ? "preview" : "edit",
  );
  const [addingRule, setAddingRule] = useState(false);
  const [newRuleName, setNewRuleName] = useState("");
  const [newRuleError, setNewRuleError] = useState<string | null>(null);
  const [createdFiles, setCreatedFiles] = useState<Set<string>>(() => new Set());
  const [updatedFiles, setUpdatedFiles] = useState<Set<string>>(() => new Set());

  const [persona, setPersona] = useState(typeof initialDraft === "string" ? initialDraft : "");
  const [turns, setTurns] = useState<ChatTurn[]>([]);
  const [input, setInput] = useState("");
  const [streamText, setStreamText] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [ready, setReady] = useState(false);
  const [hasSession, setHasSession] = useState(false);

  const activeDraft = useRef<string | null>(null);
  const activeRun = useRef<string | null>(null);
  const finishedRuns = useRef(new Set<string>());
  const sequence = useRef(0);
  const inFlight = useRef(false);
  const chatScrollRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLTextAreaElement>(null);

  useEffect(() => {
    const id = crypto.randomUUID();
    activeDraft.current = id;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    api
      .listenAssistantEvent((event) => {
        if (
          disposed ||
          !inFlight.current ||
          activeDraft.current !== event.draftId ||
          finishedRuns.current.has(event.runId)
        ) {
          return;
        }
        if (activeRun.current !== null && activeRun.current !== event.runId) return;
        if (event.seq <= sequence.current) return;
        activeRun.current = event.runId;
        sequence.current = event.seq;
        setStreamText((current) => current + event.text);
      })
      .then((remove) => {
        if (disposed) remove();
        else {
          unlisten = remove;
          setReady(true);
        }
      })
      .catch((failure) => {
        if (!disposed) setError(String(failure));
      });
    return () => {
      disposed = true;
      unlisten?.();
      const current = activeDraft.current;
      activeDraft.current = null;
      if (current) void api.cancelDraft(current).catch(() => {});
    };
  }, []);

  useEffect(() => {
    const box = chatScrollRef.current;
    if (box) box.scrollTop = box.scrollHeight;
  }, [turns.length, streamText, busy]);

  const selectedRule =
    kind === "rules" && selectedTarget !== null
      ? rules.find((rule) => rule.filename === selectedTarget) ?? null
      : null;

  const targetModeLabel =
    kind === "persona"
      ? `人设：${context.memberName || "当前成员"}`
      : selectedTarget === null
        ? "全部规范（统筹）"
        : createdFiles.has(selectedTarget) && !selectedRule?.content.trim()
          ? `新增：${selectedTarget}`
          : `修改：${selectedTarget}`;

  function selectRuleTab(filename: string | null) {
    setSelectedTarget(filename);
    setNewRuleError(null);
    if (filename !== null) {
      const doc = rules.find((r) => r.filename === filename);
      setViewMode(doc?.content.trim() ? "preview" : "edit");
    }
  }

  function updateSelectedRuleContent(nextContent: string) {
    if (!selectedTarget) return;
    setRules((prev) =>
      prev.map((rule) => (rule.filename === selectedTarget ? { ...rule, content: nextContent } : rule)),
    );
  }

  function confirmAddNewRule() {
    const normalized = normalizeNewRuleName(newRuleName);
    if (!normalized || !isValidRuleFilename(normalized)) {
      setNewRuleError("请输入合法的规章文件名（如 UI设计规范.md，不含特殊路径字符）");
      return;
    }
    if (rules.some((rule) => rule.filename.toLowerCase() === normalized.toLowerCase())) {
      setNewRuleError(`已存在同名规范「${normalized}」`);
      return;
    }
    setRules((prev) => [...prev, { filename: normalized, content: "" }]);
    setCreatedFiles((prev) => new Set(prev).add(normalized));
    setSelectedTarget(normalized);
    setViewMode("edit");
    setNewRuleName("");
    setNewRuleError(null);
    setAddingRule(false);
    window.setTimeout(() => inputRef.current?.focus(), 0);
  }

  function removeRule(filename: string) {
    if (lockedTarget || rules.length <= 1) return;
    const next = rules.filter((r) => r.filename !== filename);
    setRules(next);
    setCreatedFiles((prev) => {
      const copy = new Set(prev);
      copy.delete(filename);
      return copy;
    });
    setUpdatedFiles((prev) => {
      const copy = new Set(prev);
      copy.delete(filename);
      return copy;
    });
    if (selectedTarget === filename) {
      const fallback = next[0]?.filename ?? null;
      setSelectedTarget(fallback);
      setViewMode(next[0]?.content.trim() ? "preview" : "edit");
    }
  }

  function resetConversation() {
    if (busy) return;
    const oldId = activeDraft.current;
    if (oldId) void api.cancelDraft(oldId).catch(() => {});
    activeDraft.current = crypto.randomUUID();
    activeRun.current = null;
    sequence.current = 0;
    setHasSession(false);
    setTurns([]);
    setStreamText("");
    setError(null);
  }

  function stopCurrentGeneration() {
    const oldId = activeDraft.current;
    if (!oldId || !inFlight.current) return;
    inFlight.current = false;
    activeRun.current = null;
    sequence.current = 0;
    activeDraft.current = crypto.randomUUID();
    void api.cancelDraft(oldId).catch(() => {});
    setBusy(false);
    setHasSession(false);
    setTurns((prev) => [
      ...prev,
      {
        id: crypto.randomUUID(),
        role: "assistant",
        text: "已停止本次生成。你可以继续发消息调整要求。",
        rawText: streamText.trim() || undefined,
      },
    ]);
    setStreamText("");
  }

  async function sendMessage(overrideText?: string) {
    const text = (overrideText ?? input).trim();
    const id = activeDraft.current;
    if (!ready || !id || inFlight.current || !canSendFeedback(text, busy, false)) return;

    const target = kind === "rules" ? selectedTarget : null;
    const currentLabel = targetModeLabel;
    const nonEmptyLocalRules = rules.filter((r) => r.content.trim().length > 0);
    const referenceRules = lockedTarget
      ? [
          ...context.rules.filter((r) => r.filename !== lockedTarget && r.content.trim().length > 0),
          ...nonEmptyLocalRules,
        ]
      : nonEmptyLocalRules;
    const currentText =
      kind === "persona"
        ? persona.trim() || null
        : target !== null
          ? selectedRule?.content.trim()
            ? `=== FILE: ${selectedRule.filename} ===\n${selectedRule.content}\n=== END ===`
            : null
          : nonEmptyLocalRules.length > 0
            ? rulesText(nonEmptyLocalRules)
            : null;

    setInput("");
    setError(null);
    setStreamText("");
    setTurns((prev) => [
      ...prev,
      {
        id: crypto.randomUUID(),
        role: "user",
        text,
        targetLabel: currentLabel,
      },
    ]);

    inFlight.current = true;
    activeRun.current = null;
    sequence.current = 0;
    setBusy(true);

    try {
      const response: DraftResponse = await onGenerate({
        ...context,
        rules: referenceRules,
        targetFilename: target,
        draftId: id,
        currentText,
        feedback: text,
      });
      if (!acceptDraftResponse(activeDraft.current, response.draftId, response)) return;
      finishedRuns.current.add(response.runId);
      setHasSession(response.sessionId !== null);

      if (response.error) {
        setTurns((prev) => [
          ...prev,
          {
            id: crypto.randomUUID(),
            role: "assistant",
            text: "本轮未能生成有效草稿，请调整要求后重试。",
            error: response.error ?? undefined,
            rawText: response.rawText.trim() || undefined,
          },
        ]);
      } else if (kind === "rules" && Array.isArray(response.draft)) {
        const merged = mergeDraftRules(rules, response.draft, target);
        const touched = response.draft.map((doc) => doc.filename);
        setRules(merged);
        setUpdatedFiles((prev) => {
          const next = new Set(prev);
          for (const file of touched) next.add(file);
          return next;
        });
        if (target && touched.includes(target)) {
          setSelectedTarget(target);
          setViewMode("preview");
        } else if (!target && touched.length > 0) {
          setSelectedTarget(touched[0]);
          setViewMode("preview");
        }
        const defaultReply =
          touched.length === 1
            ? `已更新「${touched[0]}」，你可以在左侧直接阅读或继续提出修改意见。`
            : `已更新 ${touched.length} 份规范文档，可在左侧切换查看或继续微调。`;
        setTurns((prev) => [
          ...prev,
          {
            id: crypto.randomUUID(),
            role: "assistant",
            text: response.assistantReply?.trim() || defaultReply,
            updatedFiles: touched,
            rawText: response.rawText.trim() || undefined,
          },
        ]);
      } else if (kind === "persona" && typeof response.draft === "string") {
        setPersona(response.draft);
        setTurns((prev) => [
          ...prev,
          {
            id: crypto.randomUUID(),
            role: "assistant",
            text: "已按你的要求更新四段式人设，可在左侧直接微调或继续对话。",
            rawText: response.rawText.trim() || undefined,
          },
        ]);
      }
    } catch (failure) {
      if (activeDraft.current === id) {
        setTurns((prev) => [
          ...prev,
          {
            id: crypto.randomUUID(),
            role: "assistant",
            text: "调用助理时发生错误。",
            error: String(failure),
          },
        ]);
      }
    } finally {
      if (activeDraft.current === id) {
        inFlight.current = false;
        setBusy(false);
        setStreamText("");
      }
    }
  }

  function close() {
    const id = activeDraft.current;
    activeDraft.current = null;
    inFlight.current = false;
    if (id) void api.cancelDraft(id).catch(() => {});
    onCancel();
  }

  const rulesProblem = kind === "rules" ? validateRules(rules) : null;
  const canApply =
    kind === "rules"
      ? canApplyRules(rules, busy, activeDraft.current === null)
      : canApplyPersona(persona, busy, activeDraft.current === null);

  async function accept() {
    if (!canApply) return;
    setBusy(true);
    try {
      await onAccept(kind === "rules" ? rules : persona);
      close();
    } catch (failure) {
      setError(String(failure));
      setBusy(false);
    }
  }

  const quickPrompts =
    kind === "persona"
      ? [
          "根据项目描述先起草一份完整人设",
          "把工作边界写得更明确，避免越权修改无关文件",
          "把工作风格调整得更务实精炼",
        ]
      : selectedTarget === null
        ? [
            "结合项目描述，检查并补全整套规范文档",
            "为当前项目补充必须遵守的合规红线与门禁禁用词",
          ]
        : selectedRule?.content.trim()
          ? [
              `通读 ${selectedTarget}，指出模糊之处并给出更可执行的条款`,
              `在 ${selectedTarget} 中补充交付前必须自检的红线与反例`,
              `精简 ${selectedTarget} 中的空话，让条款更简洁明确`,
            ]
          : [
              `结合项目描述和已有规范，完整起草一份 ${selectedTarget}`,
              `起草 ${selectedTarget}，重点包含核心原则、禁止事项与验收清单`,
            ];

  return (
    <Modal
      title={kind === "rules" ? "与助理共创规章" : "与助理共创人设"}
      maxWidthClass="max-w-5xl"
      bodyClassName="flex flex-col overflow-hidden p-0"
      onClose={close}
    >
      <div className="flex h-[76vh] min-h-[520px] flex-col">
        <div className="flex items-center justify-between gap-3 border-b border-line bg-surface-subtle/50 px-5 py-2 text-xs text-ink-secondary">
          <span>
            助理仅在讨论模式下生成建议，不修改磁盘文件；确认满意后点击右下角「{acceptLabel}」才生效。
          </span>
          {updatedFiles.size > 0 && (
            <span className="shrink-0 rounded-full bg-accent-soft px-2.5 py-0.5 font-medium text-accent">
              本次已更新 {updatedFiles.size} 份规范
            </span>
          )}
        </div>

        <div className="grid min-h-0 flex-1 grid-cols-1 divide-y divide-line md:grid-cols-[minmax(0,1.15fr)_minmax(0,1fr)] md:divide-x md:divide-y-0">
          {/* 左栏：查看与编辑已有规范 / 人设 */}
          <section className="flex min-h-0 flex-col bg-surface">
            {kind === "rules" ? (
              <>
                <div className="border-b border-line bg-paper/40 px-4 py-3">
                  <div className="flex flex-wrap items-center gap-1.5">
                    {rules.map((rule) => {
                      const active = selectedTarget === rule.filename;
                      const touched = updatedFiles.has(rule.filename);
                      const isEmpty = !rule.content.trim();
                      return (
                        <button
                          key={rule.filename}
                          type="button"
                          onClick={() => selectRuleTab(rule.filename)}
                          className={`inline-flex items-center gap-1.5 rounded-lg border px-2.5 py-1 text-xs font-medium transition ${
                            active
                              ? "border-accent bg-accent-soft/70 text-ink"
                              : "border-line bg-surface text-ink-secondary hover:border-line-strong hover:text-ink"
                          }`}
                        >
                          <Icon name="file" width="12" height="12" className={active ? "text-accent" : "text-ink-muted"} />
                          <span>{rule.filename}</span>
                          {touched && <span className="size-1.5 rounded-full bg-accent" title="助理已更新" />}
                          {isEmpty && <span className="text-[10px] text-warn">待起草</span>}
                        </button>
                      );
                    })}
                    {!lockedTarget && (
                      <>
                        <button
                          type="button"
                          onClick={() => selectRuleTab(null)}
                          className={`inline-flex items-center gap-1 rounded-lg border px-2.5 py-1 text-xs font-medium transition ${
                            selectedTarget === null
                              ? "border-accent bg-accent-soft/70 text-ink"
                              : "border-line bg-surface text-ink-secondary hover:border-line-strong hover:text-ink"
                          }`}
                        >
                          全部规章
                        </button>
                        {!addingRule && (
                          <button
                            type="button"
                            onClick={() => {
                              setAddingRule(true);
                              setNewRuleError(null);
                            }}
                            className="inline-flex items-center gap-1 rounded-lg border border-dashed border-line-strong px-2.5 py-1 text-xs font-medium text-ink-secondary hover:border-accent hover:text-accent"
                          >
                            <Icon name="plus" width="12" height="12" />
                            新增规范
                          </button>
                        )}
                      </>
                    )}
                  </div>

                  {addingRule && (
                    <div className="mt-2.5 flex flex-wrap items-center gap-2 rounded-lg border border-accent-border bg-surface p-2">
                      <input
                        autoFocus
                        className={`${inputClass} flex-1 py-1 font-mono text-xs`}
                        placeholder="输入新规范文件名，如 UI设计规范.md"
                        value={newRuleName}
                        onChange={(e) => {
                          setNewRuleName(e.target.value);
                          setNewRuleError(null);
                        }}
                        onKeyDown={(e) => {
                          if (e.key === "Enter") {
                            e.preventDefault();
                            confirmAddNewRule();
                          } else if (e.key === "Escape") {
                            setAddingRule(false);
                            setNewRuleName("");
                            setNewRuleError(null);
                          }
                        }}
                      />
                      <Button className="px-2.5 py-1 text-xs" variant="primary" onClick={confirmAddNewRule}>
                        创建并选中
                      </Button>
                      <Button
                        className="px-2 py-1 text-xs"
                        variant="ghost"
                        onClick={() => {
                          setAddingRule(false);
                          setNewRuleName("");
                          setNewRuleError(null);
                        }}
                      >
                        取消
                      </Button>
                      {newRuleError && <p className="w-full text-[11px] text-danger">{newRuleError}</p>}
                    </div>
                  )}
                </div>

                {selectedRule ? (
                  <>
                    <div className="flex items-center justify-between gap-2 border-b border-line px-4 py-2">
                      <div className="flex min-w-0 items-center gap-2">
                        <span className="truncate font-mono text-xs font-medium text-ink">{selectedRule.filename}</span>
                        {updatedFiles.has(selectedRule.filename) && (
                          <span className="rounded bg-accent-soft px-1.5 py-0.5 text-[11px] font-medium text-accent">
                            助理已更新
                          </span>
                        )}
                      </div>
                      <div className="flex shrink-0 items-center gap-1.5">
                        <div className="inline-flex rounded-lg border border-line bg-surface-subtle p-0.5 text-[11px]">
                          <button
                            type="button"
                            onClick={() => setViewMode("preview")}
                            className={`rounded-md px-2 py-0.5 font-medium transition ${
                              viewMode === "preview" ? "bg-surface text-ink shadow-xs" : "text-ink-muted hover:text-ink"
                            }`}
                          >
                            阅读预览
                          </button>
                          <button
                            type="button"
                            onClick={() => setViewMode("edit")}
                            className={`rounded-md px-2 py-0.5 font-medium transition ${
                              viewMode === "edit" ? "bg-surface text-ink shadow-xs" : "text-ink-muted hover:text-ink"
                            }`}
                          >
                            编辑原文
                          </button>
                        </div>
                        {!lockedTarget && rules.length > 1 && (
                          <button
                            type="button"
                            onClick={() => removeRule(selectedRule.filename)}
                            className="rounded-md px-2 py-1 text-xs text-danger hover:bg-danger-soft"
                            title="移除这份规范"
                          >
                            删除
                          </button>
                        )}
                      </div>
                    </div>

                    <div className="min-h-0 flex-1 overflow-y-auto p-4">
                      {viewMode === "preview" ? (
                        selectedRule.content.trim() ? (
                          <div className="text-[13.5px] leading-relaxed text-ink">
                            <MessageContent text={selectedRule.content} />
                          </div>
                        ) : (
                          <div className="flex h-full flex-col items-center justify-center gap-2 text-center text-xs text-ink-muted">
                            <p>「{selectedRule.filename}」尚未填写正文。</p>
                            <p>在右侧直接告诉助理你的要求即可起草，或点击右上角「编辑原文」手动编写。</p>
                          </div>
                        )
                      ) : (
                        <textarea
                          className={`${inputClass} h-full min-h-[260px] resize-none font-mono text-[13px] leading-relaxed`}
                          aria-label="规范正文"
                          placeholder={`在此手写 ${selectedRule.filename}，或直接在右侧对话框告诉助理你的要求…`}
                          value={selectedRule.content}
                          onChange={(e) => updateSelectedRuleContent(e.target.value)}
                        />
                      )}
                    </div>
                  </>
                ) : (
                  <div className="min-h-0 flex-1 space-y-3 overflow-y-auto p-4">
                    <p className="text-xs text-ink-secondary">
                      当前为「全部规章」统筹视图。点击任意卡片可切换为单份精准修改，或直接在右侧对话让助理统筹起草整套规范。
                    </p>
                    {rules.map((rule) => (
                      <div
                        key={rule.filename}
                        className="rounded-xl border border-line bg-surface-subtle/40 p-3.5 transition hover:border-line-strong"
                      >
                        <div className="mb-2 flex items-center justify-between gap-2">
                          <span className="font-mono text-xs font-semibold text-ink">{rule.filename}</span>
                          <button
                            type="button"
                            className="text-xs font-medium text-accent hover:underline"
                            onClick={() => selectRuleTab(rule.filename)}
                          >
                            针对此文件修改 →
                          </button>
                        </div>
                        <div className="max-h-40 overflow-hidden text-xs text-ink-secondary">
                          {rule.content.trim() ? (
                            <MessageContent text={rule.content} />
                          ) : (
                            <span className="text-ink-muted">（尚未填写正文）</span>
                          )}
                        </div>
                      </div>
                    ))}
                  </div>
                )}
              </>
            ) : (
              <div className="min-h-0 flex-1 overflow-y-auto p-4">
                <PersonaEditor value={persona} onChange={setPersona} />
              </div>
            )}
          </section>

          {/* 右栏：多轮对话协作区 */}
          <section className="flex min-h-0 flex-col bg-paper/30">
            <div className="flex items-center justify-between gap-2 border-b border-line px-4 py-2.5">
              <div className="flex min-w-0 items-center gap-2 text-xs">
                <span className="inline-flex items-center rounded-md bg-accent-soft px-2 py-0.5 font-medium text-accent">
                  {targetModeLabel}
                </span>
                {hasSession && <span className="text-[11px] text-ink-muted">多轮上下文保持中</span>}
              </div>
              {turns.length > 0 && !busy && (
                <button
                  type="button"
                  onClick={resetConversation}
                  className="text-xs text-ink-muted hover:text-ink"
                  title="清空对话并开启新会话（保留左侧当前规范内容）"
                >
                  新会话
                </button>
              )}
            </div>

            <div ref={chatScrollRef} className="min-h-0 flex-1 space-y-3 overflow-y-auto px-4 py-3.5">
              {/* 助理欢迎引导 */}
              <div className="rounded-xl border border-line bg-surface p-3.5 text-[13px] leading-relaxed text-ink shadow-2xs">
                <p className="mb-1 text-xs font-medium text-accent">起草助理</p>
                {kind === "rules" ? (
                  <p className="text-ink-secondary">
                    我已读取项目背景与左侧现有的 {rules.length} 份规范文档。你可以先在左侧浏览已有内容，点选某一份文件后直接告诉我怎么修改，或点击「+ 新增规范」让我为你起草一份全新的规范。
                  </p>
                ) : (
                  <p className="text-ink-secondary">
                    你可以直接告诉我这位成员需要具备哪些专业能力、严守什么边界，我来为你起草并迭代四段式人设。
                  </p>
                )}
                {turns.length === 0 && !busy && (
                  <div className="mt-2.5 flex flex-wrap gap-1.5">
                    {quickPrompts.map((chip) => (
                      <button
                        key={chip}
                        type="button"
                        disabled={!ready}
                        onClick={() => void sendMessage(chip)}
                        className="rounded-lg border border-line bg-surface-subtle/70 px-2.5 py-1 text-left text-xs text-ink-secondary transition hover:border-accent hover:bg-accent-soft/50 hover:text-ink"
                      >
                        {chip}
                      </button>
                    ))}
                  </div>
                )}
              </div>

              {turns.map((turn) => (
                <div key={turn.id} className={turn.role === "user" ? "flex justify-end" : "flex justify-start"}>
                  {turn.role === "user" ? (
                    <div className="max-w-[88%] rounded-xl border border-accent-border bg-accent-soft/60 px-3.5 py-2.5 text-[13px] text-ink">
                      {turn.targetLabel && (
                        <p className="mb-1 text-[11px] font-medium text-accent">{turn.targetLabel}</p>
                      )}
                      <p className="whitespace-pre-wrap break-words leading-relaxed">{turn.text}</p>
                    </div>
                  ) : (
                    <div className="w-full rounded-xl border border-line bg-surface p-3.5 text-[13px] text-ink shadow-2xs">
                      <p className="mb-1 text-xs font-medium text-accent">起草助理</p>
                      <div className="leading-relaxed text-ink">
                        <MessageContent text={turn.text} />
                      </div>
                      {turn.updatedFiles && turn.updatedFiles.length > 0 && (
                        <div className="mt-2 flex flex-wrap gap-1.5">
                          {turn.updatedFiles.map((file) => (
                            <button
                              key={file}
                              type="button"
                              onClick={() => selectRuleTab(file)}
                              className="inline-flex items-center gap-1 rounded-md border border-accent-border bg-accent-soft px-2 py-0.5 font-mono text-[11px] font-medium text-accent hover:border-accent"
                            >
                              <Icon name="check" width="11" height="11" />
                              已更新 {file}
                            </button>
                          ))}
                        </div>
                      )}
                      {turn.error && (
                        <p
                          role="alert"
                          className="mt-2 rounded-lg border border-danger-border bg-danger-soft px-2.5 py-1.5 text-xs text-danger"
                        >
                          {turn.error}
                        </p>
                      )}
                      {turn.rawText && (
                        <details className="mt-2 rounded-lg border border-line bg-surface-subtle px-2.5 py-1.5 text-[11px]">
                          <summary className="cursor-pointer text-ink-muted hover:text-ink">查看原始输出</summary>
                          <pre className="mt-1.5 max-h-40 overflow-auto whitespace-pre-wrap break-words font-mono text-ink-muted">
                            {turn.rawText}
                          </pre>
                        </details>
                      )}
                    </div>
                  )}
                </div>
              ))}

              {busy && (
                <div className="w-full rounded-xl border border-accent-border bg-surface p-3.5 text-[13px] shadow-2xs">
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-xs font-medium text-accent">起草助理正在处理…</span>
                    <span className="text-[11px] text-ink-muted">正在生成草稿</span>
                  </div>
                  {streamText && (
                    <pre className="mt-2 max-h-36 overflow-auto whitespace-pre-wrap break-words rounded-lg bg-surface-subtle p-2 font-mono text-[11px] text-ink-muted">
                      {streamText}
                    </pre>
                  )}
                </div>
              )}
            </div>

            <div className="border-t border-line bg-surface p-3.5">
              <textarea
                ref={inputRef}
                className={`${inputClass} resize-none text-[13px] leading-relaxed`}
                rows={3}
                disabled={!ready || busy}
                value={input}
                onChange={(event) => setInput(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) {
                    event.preventDefault();
                    void sendMessage();
                  }
                }}
                placeholder={
                  kind === "persona"
                    ? "告诉助理你想如何起草或调整人设…（Enter 发送，Shift+Enter 换行）"
                    : selectedTarget
                      ? `告诉助理对「${selectedTarget}」的要求或修改意见…（Enter 发送，Shift+Enter 换行）`
                      : "告诉助理对整套规范的要求，或在左侧点选单份文件精准修改…（Enter 发送）"
                }
              />
              <div className="mt-2 flex items-center justify-between gap-2">
                <span className="text-[11px] text-ink-muted">Enter 发送 · Shift+Enter 换行</span>
                <div className="flex items-center gap-2">
                  {busy ? (
                    <Button className="px-3 py-1.5 text-xs" variant="danger" onClick={stopCurrentGeneration}>
                      停止生成
                    </Button>
                  ) : (
                    <Button
                      className="px-3.5 py-1.5 text-xs"
                      variant="primary"
                      disabled={!ready || !canSendFeedback(input, busy, activeDraft.current === null)}
                      onClick={() => void sendMessage()}
                    >
                      发送给助理
                    </Button>
                  )}
                </div>
              </div>
            </div>
          </section>
        </div>

        {error && (
          <p role="alert" className="mx-5 mt-2 rounded-lg border border-danger-border bg-danger-soft px-3 py-2 text-xs text-danger">
            {error}
          </p>
        )}

        <footer className="flex shrink-0 flex-wrap items-center justify-between gap-3 border-t border-line bg-surface px-5 py-3">
          <span className="text-xs text-ink-muted">
            {rulesProblem
              ? `无法应用：${rulesProblem}`
              : kind === "rules"
                ? `共 ${rules.length} 份规范，确认后才会写入编辑器`
                : "确认四段式人设完整后应用"}
          </span>
          <div className="flex items-center gap-2">
            <Button onClick={close}>{busy ? "停止并关闭" : "取消"}</Button>
            <Button variant="primary" disabled={!canApply} onClick={accept}>
              {acceptLabel}
            </Button>
          </div>
        </footer>
      </div>
    </Modal>
  );
}
