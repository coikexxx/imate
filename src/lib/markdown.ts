/**
 * 轻量、零外部依赖、零 HTML 注入风险的 Markdown 块级与行内解析器。
 * 支持标题、段落、粗体/斜体、行内代码、代码块、无序/有序列表、引用块、分割线、GFM 表格，
 * 并识别指向项目内文件的相对路径（用于点击打开应用内只读预览）。
 */

export interface MarkdownListItem {
  text: string;
  children?: MarkdownListBlock[];
}

export type MarkdownListBlock = {
  type: "list";
  ordered: boolean;
  start?: number;
  items: string[];
  nestedItems?: MarkdownListItem[];
};

export type MarkdownBlock =
  | { type: "heading"; level: 1 | 2 | 3 | 4 | 5 | 6; text: string }
  | { type: "code"; lang: string; code: string }
  | { type: "table"; headers: string[]; rows: string[][] }
  | MarkdownListBlock
  | { type: "blockquote"; lines: string[] }
  | { type: "hr" }
  | { type: "paragraph"; text: string };

export type InlineToken =
  | { type: "text"; text: string }
  | { type: "strong"; text: string; children: InlineToken[] }
  | { type: "em"; text: string; children: InlineToken[] }
  | { type: "code"; text: string; filePath?: string }
  | { type: "link"; label: string; href: string; filePath?: string };

const KNOWN_EXT = /\.(md|markdown|txt|csv|tsv|json|ya?ml|toml|xml|html?|css|scss|js|mjs|cjs|ts|tsx|jsx|rs|py|go|java|sql|sh|log|ini|conf|env\.example)$/i;

/** 与后端文件树 / 预览接口对齐的忽略目录名（大小写不敏感）。 */
const IGNORED_DIRS = new Set([
  ".git",
  "node_modules",
  ".imates",
  "target",
  "dist",
  ".venv",
  "__pycache__",
  ".idea",
]);

/** 含空格时用于识别常见命令行片段，避免把 `cat docs/a.md` 误判成文件路径。 */
const SHELL_COMMAND_HEAD = new Set([
  "cat", "ls", "cd", "cp", "mv", "rm", "mkdir", "touch", "head", "tail",
  "less", "more", "grep", "rg", "sed", "awk", "find", "chmod", "chown",
  "echo", "printf", "git", "npm", "npx", "pnpm", "yarn", "node", "python",
  "python3", "pip", "cargo", "rustc", "go", "sh", "bash", "zsh", "curl",
  "wget", "open", "code", "vim", "vi", "nano", "diff", "patch", "pytest",
  "vitest", "tsc", "eslint", "prettier", "sudo", "env", "export", "source",
]);

/**
 * 判断字符串是否指向项目内的安全相对文件路径（拒绝越权 `..`、绝对路径、URL、忽略目录与命令行片段）。
 * 传入 `basePath`（如当前预览文档路径 `docs/guide/intro.md`）时，支持基于其所在目录解析 `./` 与 `../`。
 */
export function extractSafeRelativeFile(raw: string, basePath?: string): string | null {
  const unwrapped = raw.replace(/^`|`$/g, "");
  if (!unwrapped || unwrapped !== unwrapped.trim()) return null;
  if (/^(https?:|mailto:|file:|data:)/i.test(unwrapped)) return null;

  let pathPart = unwrapped.split("#")[0];
  try {
    pathPart = decodeURIComponent(pathPart);
  } catch {
    // 保留原始片段，避免非法百分号序列抛异常
  }

  if (!pathPart || pathPart !== pathPart.trim()) return null;
  if (/[\r\n\t|;&<>`$"'*?]|\s{2,}/.test(pathPart)) return null;
  if (/\s--?[A-Za-z0-9]/.test(pathPart)) return null;

  const normalized = pathPart.replace(/\\/g, "/");
  if (normalized.startsWith("/") || /^[A-Za-z]:\//.test(normalized)) return null;

  if (/\s/.test(normalized)) {
    const firstWord = normalized.split(/\s+/)[0]?.toLowerCase() ?? "";
    if (SHELL_COMMAND_HEAD.has(firstWord)) return null;
  }

  const baseSegments: string[] = [];
  if (basePath) {
    const normBase = basePath.trim().replace(/\\/g, "/");
    const parts = normBase.split("/");
    parts.pop();
    for (const seg of parts) {
      if (!seg || seg === ".") continue;
      if (seg === "..") return null;
      baseSegments.push(seg);
    }
  }

  const stack = [...baseSegments];
  for (const seg of normalized.split("/")) {
    if (seg === "" || seg !== seg.trim()) return null;
    if (seg === ".") continue;
    if (seg === "..") {
      if (stack.length === 0) return null;
      stack.pop();
      continue;
    }
    if (IGNORED_DIRS.has(seg.toLowerCase())) return null;
    stack.push(seg);
  }

  if (stack.length === 0) return null;
  if (stack.some((seg) => IGNORED_DIRS.has(seg.toLowerCase()))) return null;

  const resolved = stack.join("/");
  if (!KNOWN_EXT.test(resolved)) return null;
  return resolved;
}

function splitTableRow(line: string): string[] {
  let s = line.trim();
  if (s.startsWith("|")) s = s.slice(1);
  if (s.endsWith("|")) {
    // 仅去掉未转义的末尾竖线；若末尾是 `\|` 则属于单元格内容
    let backslashes = 0;
    for (let idx = s.length - 2; idx >= 0 && s[idx] === "\\"; idx -= 1) {
      backslashes += 1;
    }
    if (backslashes % 2 === 0) s = s.slice(0, -1);
  }

  const cells: string[] = [];
  let current = "";
  for (let i = 0; i < s.length; i += 1) {
    if (s[i] === "\\" && s[i + 1] === "|") {
      current += "|";
      i += 1;
      continue;
    }
    if (s[i] === "|") {
      cells.push(current.trim());
      current = "";
      continue;
    }
    current += s[i];
  }
  cells.push(current.trim());
  return cells;
}

function isTableSeparator(line: string): boolean {
  const trimmed = line.trim();
  if (!trimmed.includes("|") || !trimmed.includes("-")) return false;
  const cells = splitTableRow(trimmed);
  return cells.length > 0 && cells.every((cell) => /^:?-{1,}:?$/.test(cell));
}

function indentWidth(line: string): number {
  let width = 0;
  for (const ch of line) {
    if (ch === " ") width += 1;
    else if (ch === "\t") width += 2;
    else break;
  }
  return width;
}

function matchListLine(line: string): { indent: number; ordered: boolean; start: number; text: string } | null {
  const indent = indentWidth(line);
  const trimmed = line.trim();
  const ul = trimmed.match(/^[-*+]\s+(.+)$/);
  if (ul) return { indent, ordered: false, start: 1, text: ul[1] };
  const ol = trimmed.match(/^(\d+)[.)]\s+(.+)$/);
  if (ol) return { indent, ordered: true, start: Number(ol[1]), text: ol[2] };
  return null;
}

function parseListBlock(lines: string[], startIndex: number): { block: MarkdownListBlock; nextIndex: number } {
  const first = matchListLine(lines[startIndex])!;
  const baseIndent = first.indent;
  const ordered = first.ordered;
  const nestedItems: MarkdownListItem[] = [];
  let i = startIndex;

  while (i < lines.length) {
    const matched = matchListLine(lines[i]);
    if (!matched || matched.indent < baseIndent) break;
    if (matched.indent === baseIndent) {
      if (matched.ordered !== ordered) break;
      const item: MarkdownListItem = { text: matched.text };
      nestedItems.push(item);
      i += 1;
      while (i < lines.length) {
        const childMatch = matchListLine(lines[i]);
        if (childMatch && childMatch.indent > baseIndent) {
          const parsedChild = parseListBlock(lines, i);
          item.children = item.children ? [...item.children, parsedChild.block] : [parsedChild.block];
          i = parsedChild.nextIndex;
        } else {
          break;
        }
      }
      continue;
    }
    break;
  }

  return {
    block: {
      type: "list",
      ordered,
      ...(ordered ? { start: first.start } : {}),
      items: nestedItems.map((it) => it.text),
      nestedItems,
    },
    nextIndex: i,
  };
}

export function parseMarkdownBlocks(source: string): MarkdownBlock[] {
  const lines = source.replace(/\r\n/g, "\n").split("\n");
  const blocks: MarkdownBlock[] = [];
  let i = 0;

  while (i < lines.length) {
    const raw = lines[i];
    const trimmed = raw.trim();

    if (!trimmed) {
      i += 1;
      continue;
    }

    // 围栏代码块：支持 c++、c#、ts title="..." 等任意信息串，且仅在纯 ``` 行关闭
    const fence = trimmed.match(/^```([^`\n]*)$/);
    if (fence) {
      const info = (fence[1] ?? "").trim();
      const lang = info ? info.split(/\s+/)[0] : "";
      const codeLines: string[] = [];
      i += 1;
      while (i < lines.length && !/^```\s*$/.test(lines[i].trim())) {
        codeLines.push(lines[i]);
        i += 1;
      }
      if (i < lines.length) i += 1;
      blocks.push({ type: "code", lang, code: codeLines.join("\n") });
      continue;
    }

    // 分割线
    if (/^(-{3,}|\*{3,}|_{3,})$/.test(trimmed)) {
      blocks.push({ type: "hr" });
      i += 1;
      continue;
    }

    // 标题（h1..h6）
    const heading = trimmed.match(/^(#{1,6})\s+(.+)$/);
    if (heading) {
      blocks.push({
        type: "heading",
        level: heading[1].length as 1 | 2 | 3 | 4 | 5 | 6,
        text: heading[2].trim(),
      });
      i += 1;
      continue;
    }

    // GFM 表格
    if (trimmed.includes("|") && i + 1 < lines.length && isTableSeparator(lines[i + 1])) {
      const headers = splitTableRow(trimmed);
      const rows: string[][] = [];
      i += 2;
      while (i < lines.length && lines[i].trim().includes("|") && lines[i].trim() !== "") {
        rows.push(splitTableRow(lines[i]));
        i += 1;
      }
      blocks.push({ type: "table", headers, rows });
      continue;
    }

    // 引用块
    if (trimmed.startsWith(">")) {
      const quoteLines: string[] = [];
      while (i < lines.length && lines[i].trim().startsWith(">")) {
        quoteLines.push(lines[i].trim().replace(/^>\s?/, ""));
        i += 1;
      }
      blocks.push({ type: "blockquote", lines: quoteLines });
      continue;
    }

    // 无序/有序列表（支持起始编号与缩进嵌套子列表）
    if (matchListLine(raw)) {
      const parsed = parseListBlock(lines, i);
      blocks.push(parsed.block);
      i = parsed.nextIndex;
      continue;
    }

    // 普通段落（合并连续非特殊行）
    const para: string[] = [raw];
    i += 1;
    while (i < lines.length) {
      const next = lines[i];
      const nextTrim = next.trim();
      if (
        !nextTrim ||
        /^```([^`\n]*)$/.test(nextTrim) ||
        /^(#{1,6})\s+/.test(nextTrim) ||
        /^(-{3,}|\*{3,}|_{3,})$/.test(nextTrim) ||
        nextTrim.startsWith(">") ||
        matchListLine(next) !== null ||
        (nextTrim.includes("|") && i + 1 < lines.length && isTableSeparator(lines[i + 1]))
      ) {
        break;
      }
      para.push(next);
      i += 1;
    }
    blocks.push({ type: "paragraph", text: para.join("\n") });
  }

  return blocks;
}

const INLINE_SOURCE =
  "(`[^`\\n]+`)|(\\[([^\\]\\n]+)\\]\\((?!\\))([^()\\n]*(?:\\([^()\\n]*\\)[^()\\n]*)*)\\))|(\\*\\*((?:[^*\\n]|\\*(?!\\*))+)\\*\\*)|(\\*([^*\\n]+)\\*)";

const MAX_INLINE_DEPTH = 4;

export function parseInline(text: string, basePath?: string, depth = 0): InlineToken[] {
  if (depth >= MAX_INLINE_DEPTH) {
    return text ? [{ type: "text", text }] : [];
  }
  const tokens: InlineToken[] = [];
  const pattern = new RegExp(INLINE_SOURCE, "g");
  let lastIndex = 0;
  let match: RegExpExecArray | null;

  while ((match = pattern.exec(text)) !== null) {
    if (match.index > lastIndex) {
      tokens.push({ type: "text", text: text.slice(lastIndex, match.index) });
    }
    if (match[1]) {
      const code = match[1].slice(1, -1);
      const filePath = extractSafeRelativeFile(code, basePath) ?? undefined;
      tokens.push({ type: "code", text: code, filePath });
    } else if (match[2]) {
      const label = match[3];
      const rawHref = match[4].trim();
      const href = rawHref.startsWith("<") && rawHref.endsWith(">") ? rawHref.slice(1, -1) : rawHref;
      const filePath = extractSafeRelativeFile(href, basePath) ?? undefined;
      tokens.push({ type: "link", label, href, filePath });
    } else if (match[5]) {
      const inner = match[6];
      tokens.push({ type: "strong", text: inner, children: parseInline(inner, basePath, depth + 1) });
    } else if (match[7]) {
      const inner = match[8];
      tokens.push({ type: "em", text: inner, children: parseInline(inner, basePath, depth + 1) });
    }
    lastIndex = pattern.lastIndex;
  }

  if (lastIndex < text.length) {
    tokens.push({ type: "text", text: text.slice(lastIndex) });
  }
  return tokens;
}
