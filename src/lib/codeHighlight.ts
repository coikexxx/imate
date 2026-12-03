export type CodeTokenKind = "plain" | "kw" | "str" | "cmt" | "num" | "type";

export interface CodeToken {
  kind: CodeTokenKind;
  text: string;
}

const KEYWORDS = new Set([
  // Rust / TS / JS / Python / Go / SQL / Shell common keywords
  "as", "async", "await", "break", "case", "catch", "class", "const", "continue", "crate",
  "def", "default", "delete", "do", "elif", "else", "enum", "export", "extends", "extern",
  "false", "finally", "fn", "for", "from", "function", "if", "impl", "import", "in",
  "interface", "let", "loop", "match", "mod", "move", "mut", "new", "null", "Pass", "pub",
  "raise", " readonly", "ref", "return", "self", "Self", "select", "static", "struct",
  "super", "switch", "then", "throw", "trait", "true", "try", "type", "typeof", "undefined",
  "unsafe", "use", "var", "void", "where", "while", "with", "yield", "SELECT", "FROM",
  "WHERE", "INSERT", "UPDATE", "DELETE", "CREATE", "DROP", "ALTER", "TABLE", "INDEX", "INTO",
  "VALUES", "AND", "OR", "NOT", "NULL", "JOIN", "ON", "ORDER", "BY", "LIMIT",
]);

const BUILTIN_TYPES = new Set([
  "bool", "boolean", "char", "f32", "f64", "i8", "i16", "i32", "i64", "i128", "isize",
  "number", "Option", "Result", "str", "String", "string", "u8", "u16", "u32", "u64",
  "u128", "usize", "Vec", "Promise", "Record", "Readonly", "Partial", "Map", "Set",
]);

function supportsHashComment(path: string): boolean {
  const lower = path.toLowerCase();
  return (
    lower.endsWith(".py") ||
    lower.endsWith(".sh") ||
    lower.endsWith(".zsh") ||
    lower.endsWith(".bash") ||
    lower.endsWith(".toml") ||
    lower.endsWith(".yaml") ||
    lower.endsWith(".yml") ||
    lower.endsWith("dockerfile")
  );
}

/** 零依赖单行代码词法着色分词器，供文件全文与 Git Diff 行级预览使用。 */
export function tokenizeCodeLine(line: string, filePath = ""): CodeToken[] {
  if (!line) return [{ kind: "plain", text: " " }];
  const tokens: CodeToken[] = [];
  const hashComment = supportsHashComment(filePath);
  let plainBuf = "";
  let i = 0;

  const flushPlain = () => {
    if (plainBuf) {
      tokens.push({ kind: "plain", text: plainBuf });
      plainBuf = "";
    }
  };

  while (i < line.length) {
    const ch = line[i];
    const next = line[i + 1] ?? "";

    // 行注释：//, -- (SQL), # (Python/Shell/TOML/YAML)
    if ((ch === "/" && next === "/") || (hashComment && ch === "#")) {
      flushPlain();
      tokens.push({ kind: "cmt", text: line.slice(i) });
      break;
    }
    if (ch === "/" && next === "*") {
      const end = line.indexOf("*/", i + 2);
      flushPlain();
      if (end < 0) {
        tokens.push({ kind: "cmt", text: line.slice(i) });
        break;
      }
      tokens.push({ kind: "cmt", text: line.slice(i, end + 2) });
      i = end + 2;
      continue;
    }

    // 字符串字面量："..." / '...' / `...`（跳过 Rust 生命周期如 'a, 'static）
    if (ch === '"' || ch === "`" || ch === "'") {
      if (ch === "'" && /^[a-zA-Z_][a-zA-Z0-9_]*(?!')/.test(line.slice(i + 1))) {
        plainBuf += ch;
        i += 1;
        continue;
      }
      flushPlain();
      let j = i + 1;
      while (j < line.length) {
        if (line[j] === "\\") {
          j += 2;
          continue;
        }
        if (line[j] === ch) {
          j += 1;
          break;
        }
        j += 1;
      }
      tokens.push({ kind: "str", text: line.slice(i, j) });
      i = j;
      continue;
    }

    // 标识符 / 关键字 / 类型名
    if (/[a-zA-Z_$]/.test(ch)) {
      let j = i + 1;
      while (j < line.length && /[a-zA-Z0-9_$]/.test(line[j])) j += 1;
      const word = line.slice(i, j);
      if (KEYWORDS.has(word)) {
        flushPlain();
        tokens.push({ kind: "kw", text: word });
      } else if (BUILTIN_TYPES.has(word) || (/^[A-Z][a-zA-Z0-9]*$/.test(word) && word.length > 1)) {
        flushPlain();
        tokens.push({ kind: "type", text: word });
      } else {
        plainBuf += word;
      }
      i = j;
      continue;
    }

    // 数字字面量
    if (/[0-9]/.test(ch)) {
      let j = i + 1;
      while (j < line.length && /[0-9a-fA-FxXoObB_.]/.test(line[j])) j += 1;
      flushPlain();
      tokens.push({ kind: "num", text: line.slice(i, j) });
      i = j;
      continue;
    }

    plainBuf += ch;
    i += 1;
  }

  flushPlain();
  return tokens;
}
