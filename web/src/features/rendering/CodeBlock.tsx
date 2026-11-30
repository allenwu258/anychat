import { memo, useEffect, useRef, useState } from 'react';
import type { CSSProperties } from 'react';
import { CopyText } from './CopyText';
import { subscribeHighlight } from './highlight';
import { highlightLanguage, maxHighlightSourceLength } from './highlightProtocol';
import type { HighlightToken } from './highlightProtocol';

const visibilityListeners = new WeakMap<Element, (visible: boolean) => void>();
let visibilityObserver: IntersectionObserver | undefined;

function observeVisibility(element: Element, listener: (visible: boolean) => void) {
  if (typeof IntersectionObserver === 'undefined') return;

  visibilityObserver ??= new IntersectionObserver((entries) => {
    for (const entry of entries) visibilityListeners.get(entry.target)?.(entry.isIntersecting);
  });
  visibilityListeners.set(element, listener);
  visibilityObserver.observe(element);
  return () => {
    visibilityObserver?.unobserve(element);
    visibilityListeners.delete(element);
  };
}

export const CodeBlock = memo(function CodeBlock({ source, language, complete }: {
  source: string;
  language: string | null;
  complete: boolean;
}) {
  const element = useRef<HTMLDivElement>(null);
  const [highlighted, setHighlighted] = useState<{ source: string; language: string; tokens: HighlightToken[] | null }>();
  const grammar = highlightLanguage(language);
  const result = complete && highlighted?.source === source && highlighted?.language === grammar ? highlighted : undefined;

  useEffect(() => {
    if (!element.current || !complete || !source || !grammar || source.length > maxHighlightSourceLength || result) return;

    let unsubscribe: (() => void) | undefined;
    const unobserve = observeVisibility(element.current, (visible) => {
      if (visible) {
        unsubscribe ??= subscribeHighlight(grammar, source, (tokens) => setHighlighted({ source, language: grammar, tokens }));
      } else {
        unsubscribe?.();
        unsubscribe = undefined;
      }
    });
    return () => {
      unobserve?.();
      unsubscribe?.();
    };
  }, [complete, grammar, result, source]);

  return <div ref={element} className="markdown-code">
    <div className="markdown-code-actions">
      {language && <span className="markdown-code-language" title={language}>{language}</span>}
      <CopyText label="复制代码" text={source} />
    </div>
    <pre tabIndex={0}><code className={language ? 'language-' + language : undefined}>
      {result?.tokens?.map(({ content, light, dark }, index) => light || dark
        ? <span className="markdown-code-token" key={index}
          style={{ '--code-light': light, '--code-dark': dark } as CSSProperties}>{content}</span>
        : content) ?? source}
    </code></pre>
  </div>;
});
