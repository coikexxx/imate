import { useEffect, useRef, useState } from "react";
import { api } from "../../api";
import { splitCodeLines } from "../../lib/fileTree";
import { useModalLayer } from "../../lib/modalStack";
import type { FilePreview } from "../../types";
import { Icon } from "../ui/Icon";
import { Button } from "../ui/ui";
import { MessageContent } from "./MessageContent";

interface Props {
  projectId: string;
  folderPath: string;
  path: string;
  onSelectPath: (nextPath: string) => void;
  onClose: () => void;
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(2)} MB`;
}

/** 应用内只读文件预览弹窗：Markdown 走富文本渲染，代码/CSV 等走等宽纯文本，支持一键外部打开。 */
export function FilePreviewModal({ projectId, folderPath, path, onSelectPath, onClose }: Props) {
  const [preview, setPreview] = useState<FilePreview | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [externalError, setExternalError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const bodyRef = useRef<HTMLDivElement>(null);
  const dialogRef = useRef<HTMLDivElement>(null);
  useModalLayer(dialogRef, onClose);

  useEffect(() => {
    let disposed = false;
    setPreview(null);
    setLoading(true);
    setError(null);
    setExternalError(null);
    setCopied(false);
    if (bodyRef.current) bodyRef.current.scrollTop = 0;
    api
      .readProjectFile(projectId, path)
      .then((data) => {
        if (!disposed) {
          setPreview(data);
          setLoading(false);
          if (bodyRef.current) bodyRef.current.scrollTop = 0;
        }
      })
      .catch((failure) => {
        if (!disposed) {
          setPreview(null);
          setError(String(failure));
          setLoading(false);
        }
      });
    return () => {
      disposed = true;
    };
  }, [projectId, path]);

  function openExternal() {
    setExternalError(null);
    api.openFile(projectId, path).catch((failure) => setExternalError(String(failure)));
  }

  function copyContent() {
    if (!preview?.content || !navigator.clipboard) return;
    void navigator.clipboard.writeText(preview.content).then(() => {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1600);
    });
  }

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
        className="flex max-h-[85vh] w-full max-w-3xl flex-col overflow-hidden rounded-xl border border-line bg-surface outline-none shadow-xl"
      >
        <header className="flex flex-wrap items-center justify-between gap-2 border-b border-line bg-surface-subtle/60 px-4 py-3">
          <div className="flex min-w-0 items-center gap-2">
            <Icon name="file" width="15" height="15" className="shrink-0 text-accent" />
            <span className="truncate font-mono text-[13px] font-medium text-ink" title={path}>
              {path}
            </span>
            {preview && (
              <span className="shrink-0 rounded bg-surface px-1.5 py-0.5 text-[11px] text-ink-muted">
                {formatBytes(preview.sizeBytes)}
              </span>
            )}
            {preview?.truncated && (
              <span className="shrink-0 rounded bg-warn-soft px-1.5 py-0.5 text-[11px] text-warn">
                已截断（仅预览前 256 KB）
              </span>
            )}
          </div>
          <div className="flex shrink-0 items-center gap-2">
            {preview && (
              <Button className="px-2.5 py-1 text-xs" onClick={copyContent}>
                {copied ? "已复制" : "复制全文"}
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
          {externalError && (
            <div
              role="alert"
              className="mb-3 flex items-center justify-between gap-2 rounded-lg border border-danger-border bg-danger-soft px-3.5 py-2 text-xs text-danger"
            >
              <span>用默认程序打开失败：{externalError}</span>
              <button
                type="button"
                className="shrink-0 underline underline-offset-2 hover:opacity-80"
                onClick={() => setExternalError(null)}
              >
                关闭
              </button>
            </div>
          )}
          {loading && <p className="text-sm text-ink-muted">正在读取文件内容…</p>}
          {error && (
            <div role="alert" className="rounded-lg border border-danger-border bg-danger-soft px-3.5 py-2.5 text-sm text-danger">
              {error}
            </div>
          )}
          {!loading && !error && preview && (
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
                        <td className="whitespace-pre px-3 text-ink">{line || " "}</td>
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
