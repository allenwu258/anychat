import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import type { CSSProperties, KeyboardEvent, PointerEvent } from 'react';
import { CodeBlock } from './CodeBlock';
import { prepareHtmlPreview } from './htmlPreview';
import type { HtmlPreviewDocument } from './htmlPreviewDocument';
import { HtmlPreviewFrame } from './HtmlPreviewFrame';
import type { OpenHtmlArtifact } from './RichContent';

const modes = [{ id: 'preview', label: '渲染' }, { id: 'code', label: '代码' }, { id: 'split', label: '分屏' }] as const;
type Mode = (typeof modes)[number]['id'];
const narrowScreen = '(max-width: 680px)';

export function HtmlArtifactViewer({ artifact, onClose }: { artifact: OpenHtmlArtifact; onClose: () => void }) {
  const [mode, setMode] = useState<Mode>('preview');
  const [codeVisited, setCodeVisited] = useState(false);
  const [ratio, setRatio] = useState(50);
  const [vertical, setVertical] = useState(() => matchMedia(narrowScreen).matches);
  const [preview, setPreview] = useState<HtmlPreviewDocument | null>();
  const dialog = useRef<HTMLDialogElement>(null);
  const panes = useRef<HTMLDivElement>(null);
  const titleId = useId();
  const previewId = useId();
  const codeId = useId();

  useLayoutEffect(() => {
    const element = dialog.current;
    if (!element) return;
    element.showModal();
    return () => {
      element.close();
      if (artifact.trigger.isConnected) artifact.trigger.focus({ preventScroll: true });
    };
  }, [artifact]);

  useEffect(() => {
    const query = matchMedia(narrowScreen);
    const sync = () => setVertical(query.matches);
    sync();
    query.addEventListener('change', sync);
    return () => query.removeEventListener('change', sync);
  }, []);

  useEffect(() => {
    const controller = new AbortController();
    void prepareHtmlPreview(artifact.source, controller.signal).then(
      (document) => { if (!controller.signal.aborted) setPreview(document); },
      () => { if (!controller.signal.aborted) setPreview(null); },
    );
    return () => controller.abort();
  }, [artifact.source]);

  function select(next: Mode) {
    if (next !== 'preview') setCodeVisited(true);
    setMode(next);
  }

  function changeMode(event: KeyboardEvent<HTMLButtonElement>, index: number) {
    const step = event.key === 'ArrowLeft' ? -1 : event.key === 'ArrowRight' ? 1 : undefined;
    const next = event.key === 'Home' ? 0 : event.key === 'End' ? modes.length - 1
      : step === undefined ? undefined : (index + step + modes.length) % modes.length;
    if (next === undefined) return;
    event.preventDefault();
    select(modes[next].id);
    event.currentTarget.parentElement?.querySelectorAll('button')[next]?.focus();
  }

  function resize(event: PointerEvent<HTMLDivElement>) {
    const bounds = panes.current?.getBoundingClientRect();
    if (!bounds) return;
    const position = vertical ? (event.clientY - bounds.top) / bounds.height : (event.clientX - bounds.left) / bounds.width;
    setRatio(clampRatio(position * 100));
  }

  return <dialog ref={dialog} className="html-viewer markdown-body" aria-labelledby={titleId}
    onCancel={(event) => { event.preventDefault(); onClose(); }}>
    <div className="html-viewer-layout">
      <header className="html-viewer-header">
        <h2 id={titleId}>{preview?.title ?? 'HTML'}</h2>
        <div className="html-viewer-modes" role="group" aria-label="HTML 查看模式">
          {modes.map(({ id, label }, index) => <button key={id} type="button" aria-pressed={mode === id}
            onClick={() => select(id)} onKeyDown={(event) => changeMode(event, index)}>{label}</button>)}
        </div>
        <button type="button" className="html-viewer-close" aria-label="关闭 HTML 查看器" onClick={onClose}>×</button>
      </header>
      {preview?.filteredResources && <p className="html-viewer-note">已过滤外部资源或不支持的内容，原文可在代码模式查看。</p>}
      <div ref={panes} className="html-viewer-panes" data-mode={mode}
        style={{ '--preview-fraction': ratio + 'fr', '--code-fraction': 100 - ratio + 'fr' } as CSSProperties}>
        <div id={previewId} className="html-viewer-preview" hidden={mode === 'code'}>
          {preview ? <HtmlPreviewFrame srcDoc={preview.srcDoc} /> : preview === null
            ? <p className="rich-block-status" role="status">无法生成预览，可切换到代码查看原文。</p>
            : <p className="rich-block-status" role="status">正在生成预览…</p>}
        </div>
        <div className="html-viewer-separator" hidden={mode !== 'split'} tabIndex={0} role="separator"
          aria-label="调整 HTML 分屏比例" aria-controls={previewId + ' ' + codeId} aria-valuemin={20} aria-valuemax={80}
          aria-valuenow={Math.round(ratio)} aria-orientation={vertical ? 'horizontal' : 'vertical'}
          onPointerDown={(event) => {
            if (event.button !== 0) return;
            event.currentTarget.setPointerCapture(event.pointerId);
            resize(event);
          }} onPointerMove={(event) => {
            if (event.currentTarget.hasPointerCapture(event.pointerId)) resize(event);
          }} onKeyDown={(event) => {
            const previous = vertical ? 'ArrowUp' : 'ArrowLeft';
            const next = vertical ? 'ArrowDown' : 'ArrowRight';
            if (![previous, next, 'Home', 'End'].includes(event.key)) return;
            event.preventDefault();
            setRatio((current) => event.key === 'Home' ? 20 : event.key === 'End' ? 80
              : clampRatio(current + (event.key === previous ? -5 : 5)));
          }} />
        <div id={codeId} className="html-viewer-code" hidden={mode === 'preview'}>
          {codeVisited && <CodeBlock source={artifact.source} language="html" complete />}
        </div>
      </div>
    </div>
  </dialog>;
}

function clampRatio(value: number): number {
  return Math.min(80, Math.max(20, value));
}
