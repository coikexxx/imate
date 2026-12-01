/**
 * 将群聊中指向当前项目工作区的 file:// 或本地绝对路径 Markdown 链接折叠为干净的相对路径，
 * 避免非技术用户在阅读汇报时看到冗长的宿主机目录前缀。
 */

function normalizeSlashes(raw: string): string {
  return raw.replace(/\\/g, "/").replace(/\/+$/, "");
}

function workspaceRoots(folderPath: string): string[] {
  const base = normalizeSlashes(folderPath.trim());
  if (!base) return [];
  const roots = [base];
  // macOS 上 /tmp 与 /private/tmp、/var 与 /private/var 互为软链别名
  if (base.startsWith("/private/")) {
    roots.push(base.slice("/private".length));
  } else if (base.startsWith("/tmp/") || base === "/tmp" || base.startsWith("/var/") || base === "/var") {
    roots.push(`/private${base}`);
  }
  return roots;
}

function extractRelativePath(rawTarget: string, roots: string[]): string | null {
  let target = rawTarget.trim();
  if (!target) return null;
  if (/^https?:\/\//i.test(target) || /^mailto:/i.test(target)) return null;

  let hash = "";
  const hashIdx = target.indexOf("#");
  if (hashIdx >= 0) {
    hash = target.slice(hashIdx);
    target = target.slice(0, hashIdx);
  }

  let isFileUri = false;
  if (/^file:\/\//i.test(target)) {
    isFileUri = true;
    target = target.replace(/^file:\/\//i, "");
    // Windows file:///C:/... 去掉前导斜杠
    if (/^\/[A-Za-z]:\//.test(target)) {
      target = target.slice(1);
    }
    try {
      target = decodeURIComponent(target);
    } catch {
      // 保留原样
    }
  }

  const normalized = normalizeSlashes(target);
  const isWindowsRoot = roots.some((r) => /^[A-Za-z]:\//.test(r));
  const candidate = isWindowsRoot ? normalized.toLowerCase() : normalized;

  for (const root of roots) {
    const compareRoot = isWindowsRoot ? root.toLowerCase() : root;
    const prefix = `${compareRoot}/`;
    if (candidate.startsWith(prefix)) {
      const rel = normalized.slice(prefix.length);
      if (rel) return `${rel}${hash}`;
    }
  }

  // 未命中当前目录但以 file:// 开头时不强行猜路径，保持原样避免误改
  return isFileUri ? null : null;
}

function formatLinkReplacement(label: string, relWithHash: string): string {
  const relPath = relWithHash.split("#")[0];
  const baseName = relPath.split("/").pop() ?? relPath;
  const cleanLabel = label.trim().replace(/^`|`$/g, "");
  if (!cleanLabel || cleanLabel === relPath || cleanLabel === baseName || cleanLabel === relWithHash) {
    return `\`${relWithHash}\``;
  }
  return `${cleanLabel}（\`${relWithHash}\`）`;
}

export function formatWorkspacePaths(content: string, folderPath?: string | null): string {
  if (!content || !folderPath?.trim()) return content;
  const roots = workspaceRoots(folderPath);
  if (roots.length === 0) return content;

  // 1. 折叠 Markdown 链接：[label](file:///.../rel) 或 [label](/abs/.../rel)
  let next = content.replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, (full, label: string, target: string) => {
    const rel = extractRelativePath(target, roots);
    if (!rel) return full;
    return formatLinkReplacement(label, rel);
  });

  // 2. 折叠裸露的 file:// 工作区路径（排除紧跟在 Markdown 括号中已处理过的）
  next = next.replace(/file:\/\/[^\s)\]>，。；、]+/gi, (rawUrl) => {
    const rel = extractRelativePath(rawUrl, roots);
    return rel ? `\`${rel}\`` : rawUrl;
  });

  return next;
}
