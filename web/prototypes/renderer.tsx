import { flushSync } from 'react-dom';
import { createRoot } from 'react-dom/client';
import Markdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { Streamdown } from 'streamdown';
import { parse, postprocess, preprocess } from 'micromark';
import { createHighlighterCore } from 'shiki/core';
import { createJavaScriptRegexEngine } from 'shiki/engine/javascript';

const source = [
  '# 流式 Markdown', '', '含 **粗体** 和 [引用][ref]。', '',
  '> ~~~html', '> <p>预览</p>', '> ~~~', '',
  '| 列 | 值 |', '| --- | --- |', '| 表格 | 中文 |', '',
  '[ref]: https://example.com/',
].join('\n');

function hasClosedFence(raw: string): boolean {
  const events = postprocess(parse().document().write(preprocess()(raw, undefined, true)));
  return events.filter(([phase, token]) => phase === 'enter' && token.type === 'codeFencedFence').length === 2;
}

const diagrams = [
  'flowchart TD\n A[开始] --> B[结束]',
  'sequenceDiagram\n participant A as 用户\n participant B as 助手\n A->>B: 问候',
  'classDiagram\n class Animal\n Animal <|-- Duck',
  'stateDiagram-v2\n [*] --> Ready\n Ready --> [*]',
  'erDiagram\n CUSTOMER ||--o{ ORDER : places',
  'gantt\n title 计划\n dateFormat YYYY-MM-DD\n task :2026-01-01, 1d',
  'pie title 份额\n "甲" : 40\n "乙" : 60',
];

async function evaluate() {
  const host = document.getElementById('root')!;
  const root = createRoot(host);
  const select = () => Array.from(host.querySelectorAll('h1,strong,a,code,table')).map((element) => [
    element.tagName, element.textContent, element.getAttribute('href'),
  ]);
  flushSync(() => root.render(<Markdown skipHtml remarkPlugins={[remarkGfm]}>{source}</Markdown>));
  const expected = select();
  let streamdownMatches = true;
  for (const step of [1, 7, 31]) {
    for (let offset = step; offset < source.length; offset += step) {
      flushSync(() => root.render(
        <Streamdown skipHtml rehypePlugins={[]} controls={false}>{source.slice(0, offset)}</Streamdown>,
      ));
    }
    flushSync(() => root.render(
      <Streamdown mode="static" skipHtml rehypePlugins={[]} controls={false}>{source}</Streamdown>,
    ));
    if (JSON.stringify(expected) !== JSON.stringify(select())) {
      streamdownMatches = false;
      for (let offset = step; offset < source.length; offset += step) {
        flushSync(() => root.render(
          <Markdown skipHtml remarkPlugins={[remarkGfm]}>{source.slice(0, offset)}</Markdown>,
        ));
      }
      flushSync(() => root.render(<Markdown skipHtml remarkPlugins={[remarkGfm]}>{source}</Markdown>));
      if (JSON.stringify(expected) !== JSON.stringify(select())) throw Error('Markdown convergence mismatch');
    }
  }
  if (!hasClosedFence('> ~~~html\n> <p>预览</p>\n> ~~~\n')
    || hasClosedFence('> ~~~html\n> <p>预览</p>')) throw Error('Original fence detection mismatch');
  root.unmount();

  const worker = new Worker(new URL('./diagram.worker.ts', import.meta.url), { type: 'module' });
  const diagramsRendered = await new Promise<number>((resolve, reject) => {
    const deadline = setTimeout(() => { worker.terminate(); reject(Error('Mermaid worker timeout')); }, 20000);
    worker.onmessage = ({ data }) => {
      clearTimeout(deadline);
      worker.terminate();
      if (Array.isArray(data) && data.every((svg) => svg.includes('<svg'))) resolve(data.length);
      else reject(Error(data.error ?? 'Invalid diagram output'));
    };
    worker.postMessage(diagrams);
  });

  const highlighter = await createHighlighterCore({
    engine: createJavaScriptRegexEngine(),
    langs: [import('shiki/langs/typescript.mjs')],
    themes: [import('shiki/themes/github-light.mjs')],
  });
  try {
    const result = highlighter.codeToTokens('const answer = 42;', { lang: 'typescript', theme: 'github-light' });
    if (new Set(result.tokens.flat().map((token) => token.color)).size < 2) throw Error('Missing Shiki colors');
  } finally {
    highlighter.dispose();
  }

  const frame = document.createElement('iframe');
  let scriptExecuted = false;
  const observeFrameMessage = (event: MessageEvent) => {
    if (event.source === frame.contentWindow && event.data === 'unexpected') scriptExecuted = true;
  };
  window.addEventListener('message', observeFrameMessage);
  frame.setAttribute('sandbox', '');
  frame.title = 'Static HTML preview';
  const loaded = new Promise<void>((resolve) => frame.addEventListener('load', () => resolve(), { once: true }));
  frame.srcdoc = '<!doctype html><meta http-equiv="Content-Security-Policy" content="default-src \'none\'; style-src \'unsafe-inline\'"><p style="color:green">预览</p><script>parent.postMessage("unexpected", "*")</script>';
  document.body.append(frame);
  await loaded;
  await new Promise((resolve) => setTimeout(resolve, 0));
  window.removeEventListener('message', observeFrameMessage);
  if (frame.contentDocument !== null || scriptExecuted) throw Error('Preview isolation failed');
  return {
    markdownPartitions: 3,
    markdown: streamdownMatches ? 'streamdown' : 'react-markdown',
    diagramsRendered,
    shiki: true,
    isolatedPreview: true,
  };
}

evaluate().then((result) => { window.document.body.dataset.result = JSON.stringify(result); })
  .catch((error) => { window.document.body.dataset.error = String(error); });
