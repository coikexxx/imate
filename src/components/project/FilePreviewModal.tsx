import { confirm } from "@tauri-apps/plugin-dialog";
import { useCallback, useEffect, useRef, useState } from "react";
import { api } from "../../api";
import { tokenizeCodeLine, type CodeTokenKind } from "../../lib/codeHighlight";
import { splitCodeLines } from "../../lib/fileTree";
import { parseUnifiedDiff } from "../../lib/gitDiff";
import { useModalLayer } from "../../lib/modalStack";
import type { FileDiff, FilePreview } from "../../types";
import { Icon } from "../ui/Icon";
import { Button } from "../ui/ui";
import { MessageContent } from "./MessageContent";

interface Props {
  projectId: string;
  folderPath: string;
  path: string;
  projectBusy?: boolean;
  onSelectPath: (nextPath: string) => void;
  onClose: () => void;
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

const TOKEN_CLASS: Record<CodeTokenKind, string> = {
  plain: "",
  kw: "tok-kw font-medium text-[#1e5c45]",
  str: "tok-str text-[#8c4b1f]",
  cmt: "tok-cmt italic text-ink-muted",
  num: "tok-num text-[#2b5887]",
  type: "tok-type text-[#6b3f7a]",
};

function renderHighlightedLine(line: string, filePath: string) {
  const tokens = tokenizeCodeLine(line, filePath);
  return tokens.map((tok, idx) =>
    tok.kind === "plain" ? (
      <span key={idx}>{tok.text}</span>
    ) : (
      <span key={idx} className={TOKEN_CLASS[tok.kind]}>
        {tok.text}
      </span>
    ),
  );
}

/** 应用内文件预览与 Git 变更审阅弹窗：支持工作区变更 Diff（+/- 双行号）、全文预览与单文件安全还原。 */
export function FilePreviewModal({
  projectId,
  folderPath,
  path,
  projectBusy = false,
  onSelectPath,
  onClose,
}: Props) {
  const [preview, setPreview] = useState<FilePreview | null>(null);
  const [diff, setDiff] = useState<FileDiff | null>(null);
  const [tab, setTab] = useState<"diff" | "content">("content");
  const [loading, setLoading] = useState(true);
  const [reverting, setReverting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [actionError, setActionError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const bodyRef = useRef<HTMLDivElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  useModalLayer(dialogRef, onClose);

  const loadAll = useCallback(
    async (checkCancelled: () => boolean) => {
      setLoading(true);
      setError(null);
      setActionError(null);
      setCopied(false);
      if (bodyRef.current) bodyRef.current.scrollTop = 0;

      const [previewRes, diffRes] = await Promise.allSettled([
        api.readProjectFile(projectId, path),
        api.readProjectFileDiff(projectId, path),
      ]);
      if (checkCancelled()) return;

      const nextPreview = previewRes.status === "fulfilled" ? previewRes.value : null;
      const nextDiff = diffRes.status === "fulfilled" ? diffRes.value : null;
      setPreview(nextPreview);
      setDiff(nextDiff);

      const hasDiffView =
        nextDiff !== null &&
        (nextDiff.status === "modified" || nextDiff.status === "untracked" || nextDiff.status === "binary");
      if (nextDiff?.status === "modified" || (!nextPreview && hasDiffView)) {
        setTab("diff");
      } else {
        setTab("content");
      }

      if (!nextPreview && !hasDiffView) {
        const reason =
          previewRes.status === "rejected"
            ? String(previewRes.reason)
            : diffRes.status === "rejected"
              ? String(diffRes.reason)
              : "无法读取文件";
        setError(reason);
      }
      setLoading(false);
      if (bodyRef.current) bodyRef.current.scrollTop = 0;
    },
    [projectId, path],
  );

  useEffect(() => {
    let disposed = false;
    void loadAll(() => disposed);
    return () => {
      disposed = true;
    };
  }, [loadAll]);

  function openExternal() {
    setActionError(null);
    api.openFile(projectId, path).catch((failure) => setActionError(`用默认程序打开失败：${String(failure)}`));
  }

  function copyActiveText() {
    const text = tab === "diff" && diff?.diff ? diff.diff : preview?.content;
    if (!text || !navigator.clipboard) return;
    void navigator.clipboard.writeText(text).then(() => {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1600);
    });
  }

  async function revertChanges() {
    if (!diff?.canRevert || reverting || projectBusy) return;
    const ok = await confirm(
      `放弃「${path}」当前的未提交修改，并还原到最近一次 Git 提交（HEAD）？此操作不可撤销。`,
      { title: "还原文件修改", kind: "warning" },
    );
    if (!ok) return;
    setReverting(true);
    setActionError(null);
    try {
      await api.revertProjectFile(projectId, path);
      await loadAll(() => false);
    } catch (failure) {
      setActionError(`还原失败：${String(failure)}`);
    } finally {
      setReverting(false);
    }
  }

  const hasDiff =
    diff !== null && (diff.status === "modified" || diff.status === "untracked" || diff.status === "binary");
  const diffRows = hasDiff && diff?.diff ? parseUnifiedDiff(diff.diff) : [];

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-ink/35 p-4 backdrop-blur-[1px]"
      onClick={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div
        ref={dialogRef}
        tabIndex={-1}
        role="dialog"
        aria-modal="true"
        aria-label={`预览文件 ${path}`}
        className="flex max-h-[85vh] w-full max-w-4xl flex-col overflow-hidden rounded-xl border border-line bg-surface outline-none shadow-xl"
      >
        <header className="flex flex-wrap items-center justify-between gap-2 border-b border-line bg-surface-subtle/60 px-4 py-3">
          <div className="flex min-w-0 flex-1 items-center gap-2">
            <Icon name="file" width="15" height="15" className="shrink-0 text-accent" />
            <span className="truncate font-mono text-[13px] font-medium text-ink" title={path}>
              {path}
            </span>
            {preview && (
              <span className="shrink-0 rounded bg-surface px-1.5 py-0.5 text-[11px] text-ink-muted">
                {formatBytes(preview.sizeBytes)}
              </span>
            )}
            {hasDiff && (diff.additions > 0 || diff.deletions > 0) && (
              <span className="inline-flex shrink-0 items-center gap-1.5 rounded bg-surface px-1.5 py-0.5 font-mono text-[11px] font-medium">
                {diff.additions > 0 && <span className="text-accent">+{diff.additions}</span>}
                {diff.deletions > 0 && <span className="text-danger">-{diff.deletions}</span>}
                {diff.status === "untracked" && <span className="font-sans text-ink-muted">新文件</span>}
              </span>
            )}
            {(preview?.truncated || diff?.truncated) && (
              <span className="shrink-0 rounded bg-warn-soft px-1.5 py-0.5 text-[11px] text-warn">
                已截断（前 256 KB）
              </span>
            )}
          </div>

          <div className="flex flex-wrap items-center gap-2">
            {hasDiff && (
              <div
                role="tablist"
                aria-label="预览模式"
                className="inline-flex rounded-lg border border-line bg-surface p-0.5 text-xs"
              >
                <button
                  type="button"
                  role="tab"
                  aria-selected={tab === "diff"}
                  onClick={() => {
                    setTab("diff");
                    setCopied(false);
                  }}
                  className={`rounded-md px-2.5 py-1 font-medium transition ${
                    tab === "diff" ? "bg-accent-soft text-accent" : "text-ink-secondary hover:text-ink"
                  }`}
                >
                  变更对比
                </button>
                <button
                  type="button"
                  role="tab"
                  aria-selected={tab === "content"}
                  disabled={!preview}
                  title={!preview ? "文件当前已从工作区移除或不可全文预览" : undefined}
                  onClick={() => {
                    setTab("content");
                    setCopied(false);
                  }}
                  className={`rounded-md px-2.5 py-1 font-medium transition disabled:cursor-not-allowed disabled:opacity-40 ${
                    tab === "content" ? "bg-accent-soft text-accent" : "text-ink-secondary hover:text-ink"
                  }`}
                >
                  全文预览
                </button>
              </div>
            )}

            {diff?.canRevert && (
              <Button
                variant="danger"
                className="px-2.5 py-1 text-xs"
                disabled={reverting || projectBusy}
                title={projectBusy ? "团队运行期间不可还原文件，请先停止或等待结束" : "放弃未提交改动，还原到最近一次 Git 提交（HEAD）"}
                onClick={() => void revertChanges()}
              >
                {reverting ? "还原中…" : "还原修改"}
              </Button>
            )}

            {((tab === "diff" && diff?.diff) || (tab === "content" && preview?.content)) && (
              <Button className="px-2.5 py-1 text-xs" onClick={copyActiveText}>
                {copied ? "已复制" : tab === "diff" ? "复制 Diff" : "复制全文"}
              </Button>
            )}
            <Button className="px-2.5 py-1 text-xs" onClick={openExternal}>
              用默认程序打开
            </Button>
            <Button className="px-2.5 py-1 text-xs" variant="ghost" onClick={onClose}>
              关闭
            </Button>
          </div>
        </header>

        <div ref={bodyRef} className="min-h-0 flex-1 overflow-y-auto px-5 py-4 text-[13.5px] leading-relaxed text-ink">
          {actionError && (
            <div
              role="alert"
              className="mb-3 flex items-center justify-between gap-2 rounded-lg border border-danger-border bg-danger-soft px-3.5 py-2 text-xs text-danger"
            >
              <span>{actionError}</span>
              <button
                type="button"
                className="shrink-0 underline underline-offset-2 hover:opacity-80"
                onClick={() => setActionError(null)}
              >
                关闭
              </button>
            </div>
          )}
          {loading && <p className="text-sm text-ink-muted">正在读取文件与版本对比…</p>}
          {error && (
            <div role="alert" className="rounded-lg border border-danger-border bg-danger-soft px-3.5 py-2.5 text-sm text-danger">
              {error}
            </div>
          )}

          {!loading && !error && tab === "diff" && hasDiff && (
            diff?.status === "binary" ? (
              <p className="rounded-lg border border-line bg-surface-subtle px-4 py-6 text-center text-xs text-ink-secondary">
                该二进制文件存在未提交变更，不支持文本行级对比。
              </p>
            ) : diffRows.length === 0 ? (
              <p className="rounded-lg border border-line bg-surface-subtle px-4 py-6 text-center text-xs text-ink-secondary">
                仅文件权限或元信息变化，正文内容无增删行。
              </p>
            ) : (
              <div className="overflow-x-auto rounded-lg border border-line bg-surface-subtle/60 font-mono text-xs leading-6">
                <table className="w-full border-collapse">
                  <tbody>
                    {diffRows.map((row, index) => {
                      if (row.kind === "hunk") {
                        return (
                          <tr key={index} className="border-y border-line/80 bg-paper/90 text-[11px] text-ink-muted">
                            <td colSpan={3} className="select-none px-3 py-1 font-mono">
                              {row.text}
                            </td>
                          </tr>
                        );
                      }
                      if (row.kind === "meta") {
                        return (
                          <tr key={index} className="bg-paper/60 text-[11px] italic text-ink-muted">
                            <td colSpan={3} className="select-none px-3 py-0.5">
                              {row.text}
                            </td>
                          </tr>
                        );
                      }
                      const rowClass =
                        row.kind === "add"
                          ? "bg-accent-soft/55 text-ink"
                          : row.kind === "del"
                            ? "bg-danger-soft/65 text-ink"
                            : "hover:bg-paper/60 text-ink-secondary";
                      const marker = row.kind === "add" ? "+" : row.kind === "del" ? "-" : " ";
                      const markerClass =
                        row.kind === "add"
                          ? "text-accent font-semibold"
                          : row.kind === "del"
                            ? "text-danger font-semibold"
                            : "text-ink-muted/60";
                      return (
                        <tr key={index} className={rowClass}>
                          <td
                            aria-hidden="true"
                            className="w-11 select-none border-r border-line/60 px-2 text-right tabular-nums text-ink-muted/75"
                          >
                            {row.oldLine ?? ""}
                          </td>
                          <td
                            aria-hidden="true"
                            className="w-11 select-none border-r border-line/60 px-2 text-right tabular-nums text-ink-muted/75"
                          >
                            {row.newLine ?? ""}
                          </td>
                          <td className="whitespace-pre px-2.5">
                            <span aria-hidden="true" className={`mr-2 inline-block w-3 select-none ${markerClass}`}>
                              {marker}
                            </span>
                            <span>{renderHighlightedLine(row.text, path)}</span>
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>
            )
          )}

          {!loading && !error && tab === "content" && preview && (
            preview.isMarkdown ? (
              <MessageContent
                text={preview.content}
                folderPath={folderPath}
                basePath={path}
                onOpenFile={onSelectPath}
              />
            ) : (
              <div className="overflow-x-auto rounded-lg border border-line bg-surface-subtle/80 py-2.5 font-mono text-xs leading-6">
                <table className="w-full border-collapse">
                  <tbody>
                    {splitCodeLines(preview.content).map((line, index) => (
                      <tr key={index} className="hover:bg-paper/70">
                        <td
                          aria-hidden="true"
                          className="w-11 select-none border-r border-line/70 px-2.5 text-right tabular-nums text-ink-muted/75"
                        >
                          {index + 1}
                        </td>
                        <td className="whitespace-pre px-3 text-ink">{renderHighlightedLine(line, path)}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )
          )}
        </div>
      </div>
    </div>
  );
}
