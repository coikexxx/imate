/**
 * 轻量、零外部依赖、零 HTML 注入风险的 Markdown 块级与行内解析器。
 * 支持标题、段落、粗体/斜体、行内代码、代码块、无序/有序列表、引用块、分割线、GFM 表格，
 * 并识别指向项目内文件的相对路径（用于点击打开应用内只读预览）。
 */

export type MarkdownBlock =
  | { type: "heading"; level: 1 | 2 | 3 | 4; text: string }
  | { type: "code"; lang: string; code: string }
  | { type: "table"; headers: string[]; rows: string[][] }
  | { type: "list"; ordered: boolean; items: string[] }
  | { type: "blockquote"; lines: string[] }
  | { type: "hr" }
  | { type: "paragraph"; text: string };

export type InlineToken =
  | { type: "text"; text: string }
  | { type: "strong"; text: string }
  | { type: "em"; text: string }
  | { type: "code"; text: string; filePath?: string }
  | { type: "link"; label: string; href: string; filePath?: string };

const KNOWN_EXT = /\.(md|markdown|txt|csv|tsv|json|ya?ml|toml|xml|html?|css|scss|js|mjs|cjs|ts|tsx|jsx|rs|py|go|java|sql|sh|log|ini|conf|env\.example)$/i;

/** 判断一个字符串是否像项目内的安全相对文件路径（拒绝 ..、绝对路径、URL 与命令行片段）。 */
export function extractSafeRelativeFile(raw: string): string | null {
  const cleaned = raw.trim().replace(/^`|`$/g, "");
  if (!cleaned || /\s/.test(cleaned)) return null;
  if (/^(https?:|mailto:|file:|data:)/i.test(cleaned)) return null;
  const pathPart = cleaned.split("#")[0].replace(/^\.\//, "");
  if (!pathPart || pathPart.startsWith("/") || /^[A-Za-z]:[\\/]/.test(pathPart)) return null;
  if (pathPart.includes("\\") || pathPart.split("/").some((seg) => seg === "" || seg === "." || seg === "..")) {
    return null;
  }
  if (pathPart.startsWith(".imates/") || pathPart.startsWith(".git/")) return null;
  if (!KNOWN_EXT.test(pathPart)) return null;
  return pathPart;
}

function splitTableRow(line: string): string[] {
  const trimmed = line.trim().replace(/^\|/, "").replace(/\|$/, "");
  return trimmed.split("|").map((cell) => cell.trim());
}

function isTableSeparator(line: string): boolean {
  const trimmed = line.trim();
  if (!trimmed.includes("|") || !trimmed.includes("-")) return false;
  const cells = splitTableRow(trimmed);
  return cells.length > 0 && cells.every((cell) => /^:?-{3,}:?$/.test(cell));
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

    // 围栏代码块
    const fence = trimmed.match(/^```([\w-]*)\s*$/);
    if (fence) {
      const lang = fence[1] ?? "";
      const codeLines: string[] = [];
      i += 1;
      while (i < lines.length && !lines[i].trim().startsWith("```")) {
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

    // 标题
    const heading = trimmed.match(/^(#{1,4})\s+(.+)$/);
    if (heading) {
      blocks.push({
        type: "heading",
        level: heading[1].length as 1 | 2 | 3 | 4,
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

    // 无序列表
    if (/^[-*+]\s+/.test(trimmed)) {
      const items: string[] = [];
      while (i < lines.length && /^[-*+]\s+/.test(lines[i].trim())) {
        items.push(lines[i].trim().replace(/^[-*+]\s+/, ""));
        i += 1;
      }
      blocks.push({ type: "list", ordered: false, items });
      continue;
    }

    // 有序列表
    if (/^\d+[.)]\s+/.test(trimmed)) {
      const items: string[] = [];
      while (i < lines.length && /^\d+[.)]\s+/.test(lines[i].trim())) {
        items.push(lines[i].trim().replace(/^\d+[.)]\s+/, ""));
        i += 1;
      }
      blocks.push({ type: "list", ordered: true, items });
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
        nextTrim.startsWith("```") ||
        /^(#{1,4})\s+/.test(nextTrim) ||
        /^(-{3,}|\*{3,}|_{3,})$/.test(nextTrim) ||
        nextTrim.startsWith(">") ||
        /^[-*+]\s+/.test(nextTrim) ||
        /^\d+[.)]\s+/.test(nextTrim) ||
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

const INLINE_PATTERN = /(`[^`\n]+`)|(\[([^\]\n]+)\]\(([^)\s]+)\))|(\*\*([^*\n]+)\*\*)|(\*([^*\n]+)\*)/g;

export function parseInline(text: string): InlineToken[] {
  const tokens: InlineToken[] = [];
  let lastIndex = 0;
  INLINE_PATTERN.lastIndex = 0;
  let match: RegExpExecArray | null;

  while ((match = INLINE_PATTERN.exec(text)) !== null) {
    if (match.index > lastIndex) {
      tokens.push({ type: "text", text: text.slice(lastIndex, match.index) });
    }
    if (match[1]) {
      const code = match[1].slice(1, -1);
      const filePath = extractSafeRelativeFile(code) ?? undefined;
      tokens.push({ type: "code", text: code, filePath });
    } else if (match[2]) {
      const label = match[3];
      const href = match[4];
      const filePath = extractSafeRelativeFile(href) ?? undefined;
      tokens.push({ type: "link", label, href, filePath });
    } else if (match[5]) {
      tokens.push({ type: "strong", text: match[6] });
    } else if (match[7]) {
      tokens.push({ type: "em", text: match[8] });
    }
    lastIndex = INLINE_PATTERN.lastIndex;
  }

  if (lastIndex < text.length) {
    tokens.push({ type: "text", text: text.slice(lastIndex) });
  }
  return tokens;
}
