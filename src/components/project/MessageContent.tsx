import { Fragment, memo, useState } from "react";
import {
  parseInline,
  parseMarkdownBlocks,
  type InlineToken,
  type MarkdownListBlock,
  type MarkdownListItem,
} from "../../lib/markdown";
import { formatWorkspacePaths } from "../../lib/messageFormat";
import { Icon } from "../ui/Icon";

interface Props {
  text: string;
  folderPath?: string;
  basePath?: string;
  onOpenFile?: (relativePath: string) => void;
}

function renderTokens(
  tokens: InlineToken[],
  onOpenFile?: (relativePath: string) => void,
  keyPrefix = "",
) {
  return tokens.map((token, idx) => {
    const key = `${keyPrefix}${idx}`;
    if (token.type === "text") return <Fragment key={key}>{token.text}</Fragment>;
    if (token.type === "strong") {
      return (
        <strong key={key}>
          {token.children ? renderTokens(token.children, onOpenFile, `${key}-`) : token.text}
        </strong>
      );
    }
    if (token.type === "em") {
      return (
        <em key={key}>
          {token.children ? renderTokens(token.children, onOpenFile, `${key}-`) : token.text}
        </em>
      );
    }
    if (token.type === "code") {
      if (token.filePath && onOpenFile) {
        return (
          <button
            key={key}
            type="button"
            className="studio-file-chip"
            title={`点击预览 ${token.filePath}`}
            onClick={() => onOpenFile(token.filePath!)}
          >
            <Icon name="file" width="12" height="12" />
            <span>{token.text}</span>
          </button>
        );
      }
      return (
        <code key={key} className="studio-inline-code">
          {token.text}
        </code>
      );
    }
    if (token.filePath && onOpenFile) {
      return (
        <button
          key={key}
          type="button"
          className="studio-file-chip"
          title={`点击预览 ${token.filePath}`}
          onClick={() => onOpenFile(token.filePath!)}
        >
          <Icon name="file" width="12" height="12" />
          <span>{token.label}</span>
        </button>
      );
    }
    if (/^https?:\/\//i.test(token.href)) {
      return (
        <a
          key={key}
          href={token.href}
          target="_blank"
          rel="noreferrer"
          className="text-accent underline decoration-accent/40 underline-offset-2 hover:decoration-accent"
        >
          {token.label}
        </a>
      );
    }
    return <Fragment key={key}>{token.label}</Fragment>;
  });
}

function renderInline(text: string, onOpenFile?: (relativePath: string) => void, basePath?: string) {
  const lines = text.split("\n");
  return lines.map((line, lineIdx) => (
    <Fragment key={lineIdx}>
      {lineIdx > 0 && <br />}
      {renderTokens(parseInline(line, basePath), onOpenFile)}
    </Fragment>
  ));
}

function renderList(
  block: MarkdownListBlock,
  key: string | number,
  onOpenFile?: (relativePath: string) => void,
  basePath?: string,
) {
  const ListTag = block.ordered ? "ol" : "ul";
  const listItems: MarkdownListItem[] = block.nestedItems ?? block.items.map((text) => ({ text }));
  return (
    <ListTag
      key={key}
      start={block.ordered && block.start && block.start !== 1 ? block.start : undefined}
      className={block.ordered ? "studio-md-ol" : "studio-md-ul"}
    >
      {listItems.map((item, itemIdx) => (
        <li key={itemIdx}>
          {renderInline(item.text, onOpenFile, basePath)}
          {item.children?.map((child, childIdx) =>
            renderList(child, `${key}-${itemIdx}-${childIdx}`, onOpenFile, basePath),
          )}
        </li>
      ))}
    </ListTag>
  );
}

/** 安全渲染群聊与文档的 Markdown 正文，并将工作区相对文件路径转为可点击的预览胶囊。 */
function CodeFenceBlock({ lang, code }: { lang: string; code: string }) {
  const [copied, setCopied] = useState(false);

  function copy() {
    if (!navigator.clipboard) return;
    void navigator.clipboard.writeText(code).then(() => {
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1500);
    });
  }

  return (
    <div className="overflow-hidden rounded-lg border border-line bg-surface-subtle">
      <div className="flex items-center justify-between border-b border-line/70 bg-paper/60 px-3 py-1 text-[11px] text-ink-muted">
        <span className="font-mono">{lang || "code"}</span>
        <button
          type="button"
          aria-label="复制代码"
          onClick={copy}
          className="rounded px-1.5 py-0.5 font-medium text-ink-secondary transition hover:bg-surface hover:text-ink"
        >
          {copied ? "已复制" : "复制"}
        </button>
      </div>
      <pre className="studio-md-pre !rounded-none !border-0">
        <code>{code}</code>
      </pre>
    </div>
  );
}

export const MessageContent = memo(function MessageContent({ text, folderPath, basePath, onOpenFile }: Props) {
  const normalized = formatWorkspacePaths(text, folderPath);
  const blocks = parseMarkdownBlocks(normalized);

  if (blocks.length === 0) {
    return <span>{normalized}</span>;
  }

  return (
    <div className="studio-markdown">
      {blocks.map((block, index) => {
        switch (block.type) {
          case "heading": {
            const Tag =
              block.level === 1
                ? "h3"
                : block.level === 2
                  ? "h4"
                  : block.level === 3
                    ? "h5"
                    : "h6";
            return (
              <Tag key={index} className={`studio-md-h studio-md-h${block.level}`}>
                {renderInline(block.text, onOpenFile, basePath)}
              </Tag>
            );
          }
          case "paragraph":
            return (
              <p key={index} className="studio-md-p">
                {renderInline(block.text, onOpenFile, basePath)}
              </p>
            );
          case "code":
            return <CodeFenceBlock key={index} lang={block.lang} code={block.code} />;
          case "blockquote":
            return (
              <blockquote key={index} className="studio-md-quote">
                {renderInline(block.lines.join("\n"), onOpenFile, basePath)}
              </blockquote>
            );
          case "list":
            return renderList(block, index, onOpenFile, basePath);
          case "table":
            return (
              <div key={index} className="studio-md-table-wrap">
                <table className="studio-md-table">
                  <thead>
                    <tr>
                      {block.headers.map((header, hIdx) => (
                        <th key={hIdx}>{renderInline(header, onOpenFile, basePath)}</th>
                      ))}
                    </tr>
                  </thead>
                  <tbody>
                    {block.rows.map((row, rIdx) => (
                      <tr key={rIdx}>
                        {block.headers.map((_, cIdx) => (
                          <td key={cIdx}>{renderInline(row[cIdx] ?? "", onOpenFile, basePath)}</td>
                        ))}
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            );
          case "hr":
            return <hr key={index} className="studio-md-hr" />;
        }
      })}
    </div>
  );
});
