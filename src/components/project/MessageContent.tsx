import { Fragment } from "react";
import { parseInline, parseMarkdownBlocks } from "../../lib/markdown";
import { formatWorkspacePaths } from "../../lib/messageFormat";
import { Icon } from "../ui/Icon";

interface Props {
  text: string;
  folderPath?: string;
  onOpenFile?: (relativePath: string) => void;
}

function renderInline(text: string, onOpenFile?: (relativePath: string) => void) {
  const lines = text.split("\n");
  return lines.map((line, lineIdx) => (
    <Fragment key={lineIdx}>
      {lineIdx > 0 && <br />}
      {parseInline(line).map((token, idx) => {
        if (token.type === "text") return <Fragment key={idx}>{token.text}</Fragment>;
        if (token.type === "strong") return <strong key={idx}>{token.text}</strong>;
        if (token.type === "em") return <em key={idx}>{token.text}</em>;
        if (token.type === "code") {
          if (token.filePath && onOpenFile) {
            return (
              <button
                key={idx}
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
            <code key={idx} className="studio-inline-code">
              {token.text}
            </code>
          );
        }
        if (token.filePath && onOpenFile) {
          return (
            <button
              key={idx}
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
              key={idx}
              href={token.href}
              target="_blank"
              rel="noreferrer"
              className="text-accent underline decoration-accent/40 underline-offset-2 hover:decoration-accent"
            >
              {token.label}
            </a>
          );
        }
        return <Fragment key={idx}>{token.label}</Fragment>;
      })}
    </Fragment>
  ));
}

/** 安全渲染群聊与文档的 Markdown 正文，并将工作区相对文件路径转为可点击的预览胶囊。 */
export function MessageContent({ text, folderPath, onOpenFile }: Props) {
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
            const Tag = block.level === 1 ? "h3" : block.level === 2 ? "h4" : "h5";
            return (
              <Tag key={index} className={`studio-md-h studio-md-h${block.level}`}>
                {renderInline(block.text, onOpenFile)}
              </Tag>
            );
          }
          case "paragraph":
            return (
              <p key={index} className="studio-md-p">
                {renderInline(block.text, onOpenFile)}
              </p>
            );
          case "code":
            return (
              <pre key={index} className="studio-md-pre">
                <code>{block.code}</code>
              </pre>
            );
          case "blockquote":
            return (
              <blockquote key={index} className="studio-md-quote">
                {renderInline(block.lines.join("\n"), onOpenFile)}
              </blockquote>
            );
          case "list": {
            const ListTag = block.ordered ? "ol" : "ul";
            return (
              <ListTag key={index} className={block.ordered ? "studio-md-ol" : "studio-md-ul"}>
                {block.items.map((item, itemIdx) => (
                  <li key={itemIdx}>{renderInline(item, onOpenFile)}</li>
                ))}
              </ListTag>
            );
          }
          case "table":
            return (
              <div key={index} className="studio-md-table-wrap">
                <table className="studio-md-table">
                  <thead>
                    <tr>
                      {block.headers.map((header, hIdx) => (
                        <th key={hIdx}>{renderInline(header, onOpenFile)}</th>
                      ))}
                    </tr>
                  </thead>
                  <tbody>
                    {block.rows.map((row, rIdx) => (
                      <tr key={rIdx}>
                        {block.headers.map((_, cIdx) => (
                          <td key={cIdx}>{renderInline(row[cIdx] ?? "", onOpenFile)}</td>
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
}
