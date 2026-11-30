import { Children, isValidElement, memo, ReactNode, useState } from 'react';
import Markdown from 'react-markdown';
import remarkGfm from 'remark-gfm';

export function CopyText({ text, label = '复制消息' }: { text: string; label?: string }) {
  const [status, setStatus] = useState('');
  async function copy() {
    try {
      await navigator.clipboard.writeText(text);
      setStatus('已复制');
    } catch {
      setStatus('复制失败，请选中文本后手动复制');
    }
  }
  return <><button type="button" className="text-button" onClick={() => void copy()}>{label}</button>
    {status && <span role="status" className="copy-feedback">{status}</span>}</>;
}

function plainText(nodes: ReactNode): string {
  return Children.toArray(nodes).map((node) => {
    if (typeof node === 'string' || typeof node === 'number') return String(node);
    if (isValidElement<{ children?: ReactNode }>(node)) return plainText(node.props.children);
    return '';
  }).join('');
}

const components: React.ComponentProps<typeof Markdown>['components'] = {
  pre: ({ children }) => <div className="markdown-code">
    <div className="markdown-code-actions"><CopyText label="复制代码" text={plainText(children).replace(/\n$/, '')} /></div>
    <pre tabIndex={0}>{children}</pre>
  </div>,
  table: ({ children }) => <div className="markdown-table" tabIndex={0}><table>{children}</table></div>,
  img: ({ alt }) => <span>{alt || '图片'}</span>,
  a: ({ href, children }) => href ? <a href={href} target="_blank" rel="noopener noreferrer" referrerPolicy="no-referrer">{children}</a> : <span>{children}</span>,
};

export const MessageMarkdown = memo(function MessageMarkdown({ text, streaming }: { text: string; streaming: boolean }) {
  if (streaming) return <p className="assistant-text">{text}</p>;
  return <div className="markdown-body">
    <Markdown skipHtml remarkPlugins={[remarkGfm]} components={components}
      urlTransform={(url, key) => key === 'href' && /^https?:\/\//i.test(url) ? url : ''}>{text}</Markdown>
  </div>;
});
