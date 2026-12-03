import { errorHint } from "../../lib/errorHint";
import { formatChosenOption, instructionBarState } from "../../lib/instructionActions";
import { shouldSendOnEnter } from "../../lib/mentions";
import { describeWaitReason } from "../../lib/runErrors";
import { activeInstructionBanner } from "../../lib/verification";
import type { Instruction, TaskItem } from "../../types";
import { Button, buttonClass, inputClass } from "../ui/ui";

interface Props {
  projectStatus: string;
  instruction: Instruction | null;
  tasks: TaskItem[];
  supplement: string;
  busy: boolean;
  cleanupRequired: boolean;
  retryNotice?: string | null;
  onSupplementChange: (value: string) => void;
  onRetry: () => void;
  onSupplement: () => void;
  onAbandon: () => void;
  onAuthorizeElevated: (taskId: string) => void;
  onChooseOption?: (answer: string) => void;
}

export function InstructionBar({
  projectStatus,
  instruction,
  tasks,
  supplement,
  busy,
  cleanupRequired,
  retryNotice,
  onSupplementChange,
  onRetry,
  onSupplement,
  onAbandon,
  onAuthorizeElevated,
  onChooseOption,
}: Props) {
  const actions = instructionBarState({
    projectStatus,
    instructionStatus: instruction?.status ?? null,
    supplement,
  });
  const blocked = tasks.filter((task) => task.status === "blocked");
  const canAuthorize = blocked.length > 0 && instruction?.status === "waiting_user";
  const wait = describeWaitReason(instruction?.waitReason);
  const activeBanner = activeInstructionBanner(instruction, retryNotice);

  if (!canAuthorize && !actions.showActions) {
    if (!activeBanner) return null;
    return (
      <div className="border-t border-line bg-surface-subtle/80 px-4 py-2 text-xs text-ink-secondary">
        <p className="flex flex-wrap items-center gap-2 leading-5">
          <span className="inline-flex items-center rounded-md border border-line bg-surface px-1.5 py-0.5 text-[11px] font-medium text-ink">
            {activeBanner.label}
          </span>
          {instruction?.goalMode && (
            <span className="inline-flex items-center rounded-md border border-accent-border bg-accent-soft px-1.5 py-0.5 text-[11px] font-medium text-accent">
              免确认推进
            </span>
          )}
          <span className="min-w-0 flex-1 break-words">{activeBanner.detail}</span>
        </p>
      </div>
    );
  }

  const pendingQuestion = instruction?.status === "waiting_user" ? instruction.pendingQuestion : null;
  if (pendingQuestion && pendingQuestion.options.length > 0) {
    return (
      <div className="border-t border-accent-border bg-accent-soft/35 px-4 py-2.5">
        <div className="space-y-2">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <p className="text-xs font-medium leading-5 text-ink">
              <span className="mr-2 inline-flex items-center rounded bg-accent px-1.5 py-0.5 text-[11px] font-medium text-white">
                待确认选项
              </span>
              {pendingQuestion.question}
            </p>
          </div>
          <div className="grid gap-1.5 sm:grid-cols-2" role="group" aria-label="组长候选项">
            {pendingQuestion.options.map((opt, idx) => (
              <button
                key={opt.label}
                type="button"
                disabled={busy || cleanupRequired}
                onClick={() => onChooseOption?.(formatChosenOption(opt))}
                className="flex flex-col items-start gap-0.5 rounded-xl border border-line bg-surface px-3 py-1.5 text-left transition hover:border-accent hover:bg-paper disabled:cursor-not-allowed disabled:opacity-60"
              >
                <span className="flex w-full items-start gap-1.5 text-xs font-medium leading-4 text-ink">
                  <span className="shrink-0 font-mono text-[11px] text-ink-muted">{idx + 1}.</span>
                  <span className="min-w-0 flex-1 break-words">{opt.label}</span>
                  {opt.recommended && (
                    <span className="ml-auto shrink-0 rounded bg-accent-soft px-1.5 py-0.5 text-[10px] font-medium leading-none text-accent">
                      推荐
                    </span>
                  )}
                </span>
                {opt.description && (
                  <span className="text-[11px] leading-4 text-ink-secondary">{opt.description}</span>
                )}
              </button>
            ))}
          </div>
          <div className="flex flex-wrap items-center gap-2 pt-0.5">
            <input
              className={`${inputClass} min-h-8 flex-1 py-1`}
              aria-label="补充内容"
              placeholder="或者直接输入自定义方案要求（Enter 发送）…"
              value={supplement}
              disabled={busy}
              onChange={(event) => onSupplementChange(event.target.value)}
              onKeyDown={(event) => {
                if (
                  shouldSendOnEnter({
                    key: event.key,
                    shiftKey: event.shiftKey,
                    isComposing: event.nativeEvent.isComposing,
                    keyCode: event.nativeEvent.keyCode,
                  }) &&
                  !busy &&
                  !cleanupRequired &&
                  actions.submitSupplement
                ) {
                  event.preventDefault();
                  onSupplement();
                }
              }}
            />
            <Button variant="primary" className="min-h-8 px-3 py-1 text-xs" disabled={busy || cleanupRequired || !actions.submitSupplement} onClick={onSupplement}>
              发送自定义要求
            </Button>
            <Button variant="danger" className="min-h-8 px-3 py-1 text-xs" disabled={busy} onClick={onAbandon}>
              放弃
            </Button>
          </div>
        </div>
      </div>
    );
  }

  if (wait?.kind === "turn_limit" || wait?.kind === "cost_limit") {
    return (
      <div className="border-t border-warn-border bg-warn-soft/70 px-4 py-3">
        <div className="space-y-2.5">
          <div className="text-xs leading-5 text-warn">
            <p>
              <strong>{wait.title}</strong>
              <span className="ml-2 break-words">{wait.detail}</span>
            </p>
            <p className="mt-0.5 opacity-90">{wait.next}</p>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <a className={buttonClass("ghost")} href="#/settings?tab=runtime">调整上限</a>
            <Button variant="danger" disabled={busy} onClick={onAbandon}>放弃</Button>
          </div>
        </div>
      </div>
    );
  }

  return (
    <div className="border-t border-warn-border bg-warn-soft/50 px-4 py-3">
      {canAuthorize && (
        <div className="mb-2.5 space-y-2 rounded-xl border border-warn-border bg-surface p-3 text-xs text-warn">
          {blocked.map((task) => (
            <div key={task.id} className="flex flex-wrap items-center justify-between gap-2">
              <p className="min-w-0 flex-1 leading-5">
                任务「{task.title}」因权限受阻未完成。单次授权仅对本次重试有效，完成后恢复原档位。
              </p>
              <Button variant="primary" disabled={busy || cleanupRequired} onClick={() => onAuthorizeElevated(task.id)}>
                授权并继续
              </Button>
            </div>
          ))}
        </div>
      )}

      {actions.showActions && (
        <div className="space-y-2.5">
          {wait && (
            <div className="text-xs leading-5 text-warn">
              <p>
                <strong>{wait.title}</strong>
                {wait.detail && <span className="ml-2 break-words">{wait.detail}</span>}
              </p>
              {!canAuthorize && <p className="mt-0.5 opacity-90">{wait.next}</p>}
            </div>
          )}
          {errorHint(instruction?.waitReason) && (
            <p className="rounded-lg border border-warn-border bg-surface px-3 py-2 text-xs leading-5 text-warn">
              提示：{errorHint(instruction?.waitReason)}
            </p>
          )}
          <div className="flex flex-wrap items-center gap-2">
            <input
              className={`${inputClass} flex-1`}
              aria-label="补充内容"
              placeholder="补充后续要求，交给组长继续研判（Enter 发送）"
              value={supplement}
              disabled={busy}
              onChange={(event) => onSupplementChange(event.target.value)}
              onKeyDown={(event) => {
                if (
                  shouldSendOnEnter({
                    key: event.key,
                    shiftKey: event.shiftKey,
                    isComposing: event.nativeEvent.isComposing,
                    keyCode: event.nativeEvent.keyCode,
                  }) &&
                  !busy &&
                  !cleanupRequired &&
                  actions.submitSupplement
                ) {
                  event.preventDefault();
                  onSupplement();
                }
              }}
            />
            <Button variant="primary" disabled={busy || cleanupRequired || !actions.submitSupplement} onClick={onSupplement}>
              补充
            </Button>
            {!canAuthorize && (
              <Button disabled={busy || cleanupRequired} onClick={onRetry}>重试</Button>
            )}
            <Button variant="danger" disabled={busy} onClick={onAbandon}>放弃</Button>
          </div>
        </div>
      )}
    </div>
  );
}
