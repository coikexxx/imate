import type { DraftInput, RuleDoc } from "../types";
import { isPersonaComplete, parsePersona } from "./persona";
import { validateRules } from "./wizard";

export function canApplyRules(rules: RuleDoc[], busy: boolean, closed: boolean): boolean {
  return !busy && !closed && validateRules(rules) === null;
}

export function canApplyPersona(persona: string, busy: boolean, closed: boolean): boolean {
  return !busy && !closed && isPersonaComplete(parsePersona(persona));
}

export function canSendFeedback(feedback: string, busy: boolean, closed: boolean): boolean {
  return !busy && !closed && feedback.trim().length > 0;
}

export function acceptDraftResponse<T>(activeDraftId: string | null, responseDraftId: string, value: T): T | null {
  return activeDraftId !== null && activeDraftId === responseDraftId ? value : null;
}

export function feedbackInput(base: Omit<DraftInput, "draftId" | "feedback" | "currentText">,
  draftId: string, currentText: string, feedback: string): DraftInput {
  return { ...base, draftId, currentText, feedback };
}

/** 规范化新增规章文件名：自动补齐 .md 后缀。 */
export function normalizeNewRuleName(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return "";
  return trimmed.toLowerCase().endsWith(".md") ? trimmed : `${trimmed}.md`;
}

/** 将助理返回的规章合并回当前列表：单文件目标仅更新或新增该文件，不改动其他规章。 */
export function mergeDraftRules(
  current: RuleDoc[],
  incoming: RuleDoc[],
  targetFilename: string | null,
): RuleDoc[] {
  if (!targetFilename) {
    return incoming.map((rule) => ({ ...rule }));
  }
  const updated = incoming.find((rule) => rule.filename === targetFilename) ?? incoming[0];
  if (!updated) return current;
  const idx = current.findIndex((rule) => rule.filename === targetFilename);
  if (idx >= 0) {
    return current.map((rule, i) => (i === idx ? { ...updated } : rule));
  }
  return [...current, { ...updated }];
}
