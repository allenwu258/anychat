import assert from 'node:assert/strict';
import test from 'node:test';
import { buildHtmlPreview, maxHtmlSourceLength } from '../../src/features/rendering/htmlPreviewDocument.ts';
import { diagramSource } from '../../src/features/rendering/mermaidProtocol.ts';

test('static preview preserves document structure, safe CSS and embedded raster images', () => {
  const html = '<html lang="zh"><head><title>静态页面</title><style>'
    + 'body{color:var(--ink);--ink:rgb(12 60 120)} @media(max-width:420px){#article{display:grid}}</style></head>'
    + '<body class="paper"><article id="article" style="display:flex"><img src="data:image/png;base64,AAAA">'
    + '<p>中文 &amp; 文本</p></article></body></html>';
  const { srcDoc, title, filteredResources } = buildHtmlPreview(html);
  assert.equal(title, '静态页面');
  assert.equal(filteredResources, false);
  assert.match(srcDoc, /<html lang="zh">.*<body class="paper">/);
  assert.match(srcDoc, /color:var\(--ink\)/);
  assert.match(srcDoc, /@media \(max-width:420px\)\{#article\{display:grid\}\}/);
  assert.match(srcDoc, /<img src="data:image\/png;base64,AAAA">/);
  assert.match(srcDoc, /中文 &amp; 文本/);
});

test('static preview removes active elements and resource declarations from the rebuilt document', () => {
  const html = '<link href="https://example.test/stylesheet" rel="stylesheet"><style>'
    + '@import "https://example.test/import"; @font-face{font-family:remote;src:url(https://example.test/font)}'
    + 'p{background:url(https://example.test/background);color:red}</style>'
    + '<p style="width:60%;background-image:image-set(url(https://example.test/image) 1x)">文本</p>'
    + '<img src="/remote" srcset="/other 2x"><a href="/path" target="_blank">链接</a>'
    + '<form action="/search"><strong>表单文本</strong></form><iframe src="/view"></iframe><script>console.log(1)</script>'
    + '<svg><image href="/image"></image></svg>';
  const { srcDoc, filteredResources } = buildHtmlPreview(html);
  assert.equal(filteredResources, true);
  assert.match(srcDoc, /p\{color:red\}/);
  assert.match(srcDoc, /<p style="width:60%">文本<\/p>/);
  assert.match(srcDoc, /<img><a>链接<\/a><strong>表单文本<\/strong>/);
  assert.doesNotMatch(srcDoc, /<script|<form|<iframe|<svg|<link|srcset=|url\(|@import|@font-face|example\.test/);
});

test('HTML source above the preview budget exits before parsing', () => {
  assert.throws(() => buildHtmlPreview('x'.repeat(maxHtmlSourceLength + 1)), /source exceeds/);
});

test('Mermaid layout sees diagram markup with host configuration and click directives removed', () => {
  const source = '---\r\nconfig:\r\n  theme: dark\r\n---\r\n'
    + '%%{init: {"theme":"dark"}}%%\nflowchart TD\n  A --> B\n  click A "https://example.test"';
  assert.equal(diagramSource(source).trim(), 'flowchart TD\n  A --> B');
});
