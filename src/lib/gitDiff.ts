export type DiffLineKind = "hunk" | "add" | "del" | "ctx" | "meta";

export interface DiffRow {
  kind: DiffLineKind;
  oldLine: number | null;
  newLine: number | null;
  text: string;
}

const HUNK_HEADER = /^@@\s+-(\d+)(?:,\d+)?\s+\+(\d+)(?:,\d+)?\s+@@/;

export function parseUnifiedDiff(raw: string): DiffRow[] {
  if (!raw.trim()) return [];
  const normalized = raw.replace(/\r\n/g, "\n");
  const lines = normalized.endsWith("\n") ? normalized.slice(0, -1).split("\n") : normalized.split("\n");
  const rows: DiffRow[] = [];
  let inHunk = false;
  let oldCursor = 0;
  let newCursor = 0;

  for (const line of lines) {
    const match = HUNK_HEADER.exec(line);
    if (match) {
      inHunk = true;
      oldCursor = Number.parseInt(match[1], 10);
      newCursor = Number.parseInt(match[2], 10);
      rows.push({ kind: "hunk", oldLine: null, newLine: null, text: line });
      continue;
    }
    if (line.startsWith("diff --git ")) {
      inHunk = false;
      continue;
    }
    if (!inHunk) {
      continue;
    }
    if (line.startsWith("\\")) {
      rows.push({ kind: "meta", oldLine: null, newLine: null, text: line });
    } else if (line.startsWith("+")) {
      rows.push({ kind: "add", oldLine: null, newLine: newCursor++, text: line.slice(1) });
    } else if (line.startsWith("-")) {
      rows.push({ kind: "del", oldLine: oldCursor++, newLine: null, text: line.slice(1) });
    } else if (line.startsWith(" ")) {
      rows.push({ kind: "ctx", oldLine: oldCursor++, newLine: newCursor++, text: line.slice(1) });
    } else if (line === "") {
      rows.push({ kind: "ctx", oldLine: oldCursor++, newLine: newCursor++, text: "" });
    }
  }

  return rows;
}
