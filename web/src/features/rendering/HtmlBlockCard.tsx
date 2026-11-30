import { useContext, useLayoutEffect, useRef } from 'react';
import { CodeBlock } from './CodeBlock';
import { CopyText } from './CopyText';
import { HtmlArtifactContext } from './RichContent';
import type { HtmlArtifact } from './RichContent';

export function HtmlBlockCard({ blockId, source }: HtmlArtifact) {
  const viewer = useContext(HtmlArtifactContext);
  const trigger = useRef<HTMLButtonElement>(null);
  useLayoutEffect(() => {
    const button = trigger.current;
    if (button) return () => viewer?.release(blockId, source, button);
  }, [blockId, source, viewer]);

  if (!viewer) return <CodeBlock source={source} language="html" complete />;
  return <div className="rich-block-toolbar html-block">
    <span>HTML</span>
    <CopyText text={source} label="复制代码" />
    <button ref={trigger} type="button" className="text-button" aria-haspopup="dialog"
      onClick={(event) => viewer.open({ blockId, source, trigger: event.currentTarget })}>打开 HTML</button>
  </div>;
}
