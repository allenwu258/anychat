import { memo, useContext, useEffect, useRef, useState } from 'react';
import { CodeBlock } from './CodeBlock';
import { renderDiagram } from './mermaid';
import { observeVisibility } from './observeVisibility';
import { RenderThemeContext } from './RichContent';

export const MermaidBlock = memo(function MermaidBlock({ source }: { source: string }) {
  const theme = useContext(RenderThemeContext);
  const element = useRef<HTMLElement>(null);
  const [showSource, setShowSource] = useState(false);
  const [result, setResult] = useState<{ source: string; theme: typeof theme; url: string | null }>();
  const current = result?.source === source && result.theme === theme ? result : undefined;

  useEffect(() => {
    if (!element.current) return;
    setResult(undefined);
    let task: AbortController | undefined;
    let release: (() => void) | undefined;
    const unobserve = observeVisibility(element.current, (visible) => {
      if (visible && !task) {
        const controller = new AbortController();
        task = controller;
        void renderDiagram(source, theme, controller.signal).then((image) => {
          if (controller.signal.aborted) {
            image.release();
            return;
          }
          release = image.release;
          setResult({ source, theme, url: image.url });
        }, () => {
          if (!controller.signal.aborted) setResult({ source, theme, url: null });
        });
      } else if (!visible && !release) {
        task?.abort();
        task = undefined;
      }
    });
    if (!unobserve) setResult({ source, theme, url: null });
    return () => {
      unobserve?.();
      task?.abort();
      release?.();
    };
  }, [source, theme]);

  return <figure ref={element} className="mermaid-block">
    <figcaption className="rich-block-toolbar">
      <span>Mermaid</span>
      {current?.url !== null && <button type="button" className="text-button" aria-pressed={showSource}
        onClick={() => setShowSource((open) => !open)}>{showSource ? '查看图表' : '查看源码'}</button>}
    </figcaption>
    {!showSource && current?.url && <img src={current.url} alt="Mermaid 图表"
      onError={() => setResult({ source, theme, url: null })} />}
    {!showSource && !current && <div className="rich-block-status" role="status">等待渲染图表…</div>}
    {current?.url === null && <div className="rich-block-status" role="status">图表无法渲染，已显示源码。</div>}
    {(showSource || current?.url === null) && <CodeBlock source={source} language="mermaid" complete />}
  </figure>;
});
