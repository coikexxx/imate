import type { Agent } from "../types";

const DELIMITER_RE = /[\s，,、：:；;。！!？?]/gu;
const PUNCT_DELIMITER_RE = /[，,、：:；;。！!？?]/u;
const TRIM_LEADING_DELIMITERS_RE = /^[\s，,、：:；;。！!？?]+/u;
const ASCII_EMAIL_BEFORE_AT_RE = /[a-zA-Z0-9._+-]$/;
const ASCII_WORD_CHAR_RE = /^[a-zA-Z0-9_-]/;

export function normalizeName(name: string): string {
  return name.trim().toLowerCase();
}

function stripCodeFences(text: string): string {
  const lines = text.split("\n");
  const out: string[] = [];
  let inFence = false;
  for (const line of lines) {
    if (line.trimStart().startsWith("```")) {
      inFence = !inFence;
      continue;
    }
    if (!inFence) out.push(line);
  }
  return out.join("\n");
}

function isInsideOpenFence(prefix: string): boolean {
  let inFence = false;
  for (const line of prefix.split("\n")) {
    if (line.trimStart().startsWith("```")) inFence = !inFence;
  }
  return inFence;
}

export function extractInlineMentions(text: string, agents: Agent[]): Agent[] {
  const clean = stripCodeFences(text);
  const candidates = agents
    .map((agent) => ({ agent, nameLower: normalizeName(agent.name) }))
    .filter((item) => item.nameLower.length > 0)
    .sort((a, b) => b.nameLower.length - a.nameLower.length);

  const found: Agent[] = [];
  for (let i = 0; i < clean.length; i++) {
    const ch = clean[i];
    if (ch !== "@" && ch !== "＠") continue;
    if (i > 0 && ch === "@" && ASCII_EMAIL_BEFORE_AT_RE.test(clean[i - 1])) continue;
    const restLower = clean.slice(i + 1).toLowerCase();
    for (const { agent, nameLower } of candidates) {
      if (restLower.startsWith(nameLower)) {
        const lastChar = nameLower[nameLower.length - 1] ?? "";
        const nextChar = restLower[nameLower.length] ?? "";
        const asciiWordTail = /[a-z0-9]/i.test(lastChar) && ASCII_WORD_CHAR_RE.test(nextChar);
        if (!asciiWordTail) {
          if (!found.some((existing) => existing.id === agent.id)) {
            found.push(agent);
          }
          break;
        }
      }
    }
  }
  return found;
}

export function parseMention(text: string, agents: Agent[]): { agent: Agent; message: string } | { error: string } {
  const content = text.trim();
  if (!content) return { error: "消息不能为空" };
  if (!content.startsWith("@") && !content.startsWith("＠")) {
    const leader = agents.find((a) => a.isLeader);
    return leader ? { agent: leader, message: content } : { error: "项目没有组长，请先配置成员" };
  }
  const mention = content.slice(1);
  const ends = [...mention.matchAll(DELIMITER_RE)].map((match) => match.index).concat(mention.length);
  const matches: { agent: Agent; message: string; length: number }[] = [];
  for (const end of ends) {
    const key = normalizeName(mention.slice(0, end));
    const found = agents.filter((agent) => normalizeName(agent.name) === key);
    if (found.length > 1) return { error: "成员名归一后有冲突，请先修改名称" };
    if (found.length === 1) {
      const rest = mention.slice(end).replace(TRIM_LEADING_DELIMITERS_RE, "").trim();
      matches.push({ agent: found[0], message: rest, length: end });
    }
  }
  const match = matches.sort((a, b) => b.length - a.length)[0];
  if (!match) return { error: "未找到被点名的成员，请从成员列表选择" };
  if (!match.message) return { error: "点名后请填写消息内容" };

  // 若一条消息内同时点名了 2 名及以上不同成员，按组长负责制路由给组长统筹拆解。
  const inline = extractInlineMentions(content, agents);
  if (inline.length >= 2) {
    const leader = agents.find((a) => a.isLeader);
    return leader ? { agent: leader, message: content } : { error: "项目没有组长，请先配置成员" };
  }
  return { agent: match.agent, message: match.message };
}

function findActiveAtRange(text: string, cursor: number): { start: number; query: string } | null {
  const bounded = Math.max(0, Math.min(cursor, text.length));
  const prefix = text.slice(0, bounded);
  if (isInsideOpenFence(prefix)) return null;
  let lastAt = -1;
  for (let i = prefix.length - 1; i >= 0; i--) {
    const ch = prefix[i];
    if (ch === "\n") break;
    if (ch === "@" || ch === "＠") {
      lastAt = i;
      break;
    }
  }
  if (lastAt < 0) return null;
  if (lastAt > 0 && prefix[lastAt] === "@" && ASCII_EMAIL_BEFORE_AT_RE.test(prefix[lastAt - 1])) {
    return null;
  }
  const rawQuery = prefix.slice(lastAt + 1);
  if (rawQuery.includes("\n") || PUNCT_DELIMITER_RE.test(rawQuery)) return null;
  return { start: lastAt, query: rawQuery };
}

export function mentionCandidates(text: string, agents: Agent[], projectId: string, cursor?: number): Agent[] {
  const active = findActiveAtRange(text, cursor ?? text.length);
  if (!active) return [];
  if (active.query !== active.query.trimStart()) return [];
  const key = normalizeName(active.query);
  const projectAgents = agents.filter((a) => a.projectId === projectId);
  const matched = projectAgents.filter((a) => normalizeName(a.name).startsWith(key));
  // 若已完整输入 `@成员名 `（末尾带空格且无更长带空格成员名匹配），自动收起候选条。
  if (/\s$/u.test(active.query) && !projectAgents.some((a) => normalizeName(a.name).startsWith(active.query.toLowerCase()))) {
    return [];
  }
  return matched;
}

export function insertMentionAtCursor(
  text: string,
  agentName: string,
  selectionStart?: number | null,
  selectionEnd?: number | null,
  replaceActiveToken = true,
): { text: string; cursor: number } {
  const start = selectionStart == null ? text.length : Math.max(0, Math.min(selectionStart, text.length));
  const end = selectionEnd == null ? start : Math.max(start, Math.min(selectionEnd, text.length));
  const active = findActiveAtRange(text, start);
  const token = `@${agentName} `;

  if (active && (replaceActiveToken || active.query.trim().length === 0)) {
    const before = text.slice(0, active.start);
    const after = text.slice(end);
    const nextText = `${before}${token}${after}`;
    return { text: nextText, cursor: before.length + token.length };
  }

  const before = text.slice(0, start);
  const after = text.slice(end);
  const needsLeadingSpace = before.length > 0 && /[a-zA-Z0-9._+-]$/.test(before);
  const inserted = `${needsLeadingSpace ? " " : ""}${token}`;
  return {
    text: `${before}${inserted}${after}`,
    cursor: before.length + inserted.length,
  };
}

export function shouldSendOnEnter(event: { key: string; shiftKey: boolean; isComposing: boolean; keyCode?: number }): boolean {
  return event.key === "Enter" && !event.shiftKey && !event.isComposing && event.keyCode !== 229;
}
