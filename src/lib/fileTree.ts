import type { FileEntry } from "../types";

export interface TreeRow {
  path: string;
  name: string;
  isDir: boolean;
  depth: number;
  changed: boolean;
  collapsed: boolean;
}

/** 一个相对路径的全部上级目录，由浅到深。 */
export function ancestors(path: string): string[] {
  const parts = path.split("/");
  return parts.slice(0, -1).map((_, index) => parts.slice(0, index + 1).join("/"));
}

/** 把后端给的先序平铺列表变成当前可见的行。改动的文件连同上级目录一起标记；支持按路径子串即时过滤。 */
export function visibleRows(
  entries: FileEntry[],
  collapsed: ReadonlySet<string>,
  changed: readonly string[],
  query = "",
): TreeRow[] {
  const marked = new Set(changed);
  for (const path of changed) for (const dir of ancestors(path)) marked.add(dir);

  const keyword = query.trim().toLowerCase();
  if (keyword) {
    const allowed = new Set<string>();
    for (const entry of entries) {
      if (entry.path.toLowerCase().includes(keyword)) {
        allowed.add(entry.path);
        for (const dir of ancestors(entry.path)) allowed.add(dir);
      }
    }
    return entries
      .filter((entry) => allowed.has(entry.path))
      .map((entry) => ({
        path: entry.path,
        name: entry.name,
        isDir: entry.isDir,
        depth: entry.path.split("/").length - 1,
        changed: marked.has(entry.path),
        collapsed: false,
      }));
  }

  return entries
    .filter((entry) => !ancestors(entry.path).some((dir) => collapsed.has(dir)))
    .map((entry) => ({
      path: entry.path,
      name: entry.name,
      isDir: entry.isDir,
      depth: entry.path.split("/").length - 1,
      changed: marked.has(entry.path),
      collapsed: entry.isDir && collapsed.has(entry.path),
    }));
}

/** 将代码正文切分为用于带行号展示的行数组，兼容 CRLF 且去掉末尾单一换行产生的伪空行。 */
export function splitCodeLines(content: string): string[] {
  if (!content) return [""];
  const normalized = content.replace(/\r\n/g, "\n");
  const trimmed = normalized.endsWith("\n") ? normalized.slice(0, -1) : normalized;
  return trimmed.split("\n");
}
