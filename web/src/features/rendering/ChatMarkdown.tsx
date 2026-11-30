import { createContext, isValidElement, memo, useContext, useId, useLayoutEffect, useMemo, useRef, useState } from 'react';
import type { ComponentProps, ReactNode } from 'react';
import Markdown from 'react-markdown';
import type { ExtraProps } from 'react-markdown';
import { CodeBlock } from './CodeBlock';
import { HtmlBlockCard } from './HtmlBlockCard';
import { MermaidBlock } from './MermaidBlock';
import { collectFences } from './fences';
import type { FenceBlock } from './fences';
import { markdownPlugins, markdownUrl } from './markdown';
import './rendering.css';

type MarkdownRole = 'user' | 'answer' | 'reasoning';
type ChatMarkdownProps = {
  messageId: string;
  role: MarkdownRole;
  source: string;
  streaming?: boolean;
};

const frameIntervalMs = 40;
const BlockContext = createContext<ReadonlyMap<number, FenceBlock> | null>(null);
const FootnotePrefix = createContext('');

function MarkdownPre({ node, children }: ExtraProps & { children?: ReactNode }) {
  const fences = useContext(BlockContext);
  if (!isValidElement<{ children?: ReactNode; className?: string }>(children) || children.type !== 'code') {
    return <pre tabIndex={0}>{children}</pre>;
  }

  const start = node?.position?.start.offset;
  const fence = start !== undefined ? fences?.get(start) : undefined;
  const code = children.props.children;
  if (!fence && typeof code !== 'string') return <pre tabIndex={0}>{children}</pre>;

  // mdast decodes the info string. Its code text ends in a synthetic LF when non-empty.
  const language = children.props.className?.split(/\s+/)[0]?.slice('language-'.length) || fence?.language || null;
  const source = fence?.source ?? (typeof code === 'string' ? code.replace(/\n$/, '') : '');
  if (fence?.closed) {
    const label = fence.language?.toLowerCase();
    if (label === 'mermaid') return <MermaidBlock key={fence.id} source={fence.source} />;
    if (label === 'html') return <HtmlBlockCard key={fence.id} source={fence.source} blockId={fence.id} />;
  }
  return <CodeBlock key={fence?.id} source={source} language={language} complete={fence?.closed ?? false} />;
}

function MarkdownLink({ node, href, children, ...props }: ComponentProps<'a'> & ExtraProps) {
  const prefix = useContext(FootnotePrefix);
  if (!href) return <span>{children}</span>;
  if (href.startsWith('#' + prefix)) {
    return <a {...props} href={href} aria-describedby={node?.properties.dataFootnoteRef ? prefix + 'label' : undefined}
      onClick={(event) => {
        if (event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
        const target = document.getElementById(href.slice(1));
        if (!target) return;
        event.preventDefault();
        target.tabIndex = -1;
        target.focus({ preventScroll: true });
        target.scrollIntoView({ block: 'nearest' });
      }}>{children}</a>;
  }
  return <a href={href} target="_blank" rel="noopener noreferrer" referrerPolicy="no-referrer">{children}</a>;
}

function MarkdownHeading({ node, id, ...props }: ComponentProps<'h2'> & ExtraProps) {
  const prefix = useContext(FootnotePrefix);
  return <h2 {...props} id={id === 'footnote-label' ? prefix + 'label' : id} />;
}

const components: ComponentProps<typeof Markdown>['components'] = {
  pre: MarkdownPre,
  table: ({ children }) => <div className="markdown-table" tabIndex={0}><table>{children}</table></div>,
  img: ({ alt }) => <span>{alt || '图片'}</span>,
  a: MarkdownLink,
  h2: MarkdownHeading,
};

const MarkdownDocument = memo(function MarkdownDocument({
  messageId, role, source, streaming,
}: ChatMarkdownProps & { streaming: boolean }) {
  const prefix = 'anychat-footnote-' + useId() + '-';
  const fences = useMemo(() => collectFences(messageId, source, streaming), [messageId, source, streaming]);

  return <div className="markdown-body" data-role={role}>
    <BlockContext.Provider value={fences}>
      <FootnotePrefix.Provider value={prefix}>
        <Markdown skipHtml remarkPlugins={markdownPlugins} components={components} urlTransform={markdownUrl}
          remarkRehypeOptions={{ clobberPrefix: prefix, footnoteLabel: '脚注', footnoteLabelProperties: { className: ['visually-hidden'] } }}>
          {source}
        </Markdown>
      </FootnotePrefix.Provider>
    </BlockContext.Provider>
  </div>;
});

export const ChatMarkdown = memo(function ChatMarkdown({ messageId, role, source, streaming = false }: ChatMarkdownProps) {
  const [frame, setFrame] = useState({ messageId, source });
  const latest = useRef(frame);
  const timer = useRef<number>(undefined);
  const publishedAt = useRef(performance.now());
  const immediate = !streaming || frame.messageId !== messageId || !source.startsWith(frame.source)
    || (!frame.source.trim() && !!source.trim());
  const displayed = immediate ? source : frame.source;

  useLayoutEffect(() => () => {
    window.clearTimeout(timer.current);
    timer.current = undefined;
  }, []);

  useLayoutEffect(() => {
    latest.current = { messageId, source };
    const caughtUp = frame.source === source && frame.messageId === messageId;
    if (immediate || caughtUp) {
      window.clearTimeout(timer.current);
      timer.current = undefined;
      if (!caughtUp) {
        publishedAt.current = performance.now();
        setFrame(latest.current);
      }
      return;
    }
    if (timer.current !== undefined) return;

    const remaining = Math.max(0, frameIntervalMs - (performance.now() - publishedAt.current));
    timer.current = window.setTimeout(() => {
      timer.current = undefined;
      publishedAt.current = performance.now();
      setFrame(latest.current);
    }, remaining);
  }, [frame, immediate, messageId, source]);

  return <MarkdownDocument messageId={messageId} role={role} source={displayed} streaming={streaming} />;
});
