import assert from 'node:assert/strict';
import { openChat } from './browserFixture.mjs';

const prompt = '检查富内容';
export async function verifyRichContent(fixture, { tlsAddress, desktop }) {
  const { browser, origin, request, stage } = fixture;
  const conversation = await request('/conversations', 'POST', {});
  const { page, context, assets, problems } = await openChat(fixture, conversation);
  const responses = new Map();
  context.on('response', (response) => {
    if (/worker|\.wasm(?:\?|$)/.test(response.url())) responses.set(response.url(), response);
  });
  const fence = String.fromCharCode(96).repeat(3);
  const png = 'data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jGksAAAAASUVORK5CYII=';
  const html = '<!doctype html>\n<html lang="zh"><head><title>静态页面</title>'
    + '<link rel="stylesheet" href="/preview-test.css">'
    + '<style>@import "/preview-test.css"; body{--ink:rgb(12 60 120);color:var(--ink)} #card{display:grid;grid-template-columns:1fr 1fr;background: url("/preview-test.png")}</style></head>'
    + '<body><main id="card"><h1>页面内容</h1><img id="local" src="' + png + '"><img id="unavailable" src="/preview-test.png">'
    + '<a href="/preview-test-link">链接文字</a><form action="/preview-test-form"><p>表单内容</p></form>'
    + '<script>document.body.dataset.test = "run"</script></main></body></html>\n';
  const diagrams = [
    'flowchart TD\n A[开始] --> B[结束]',
    'sequenceDiagram\n participant A as 用户\n participant B as 助手\n A->>B: 问候',
    'classDiagram\n class Animal\n Animal <|-- Duck',
    'stateDiagram-v2\n [*] --> Ready\n Ready --> [*]',
    'erDiagram\n CUSTOMER ||--o{ ORDER : places',
    'gantt\n title 计划\n dateFormat YYYY-MM-DD\n task :2026-01-01, 1d',
    'pie title 份额\n "甲" : 40\n "乙" : 60',
  ];
  const input = page.getByRole('textbox', { name: '发送消息' });
  await input.fill(prompt);
  await page.getByRole('button', { name: '发送', exact: true }).click();
  const stream = await stage(prompt);
  const tailFence = fence + 'html\n' + html + fence;
  stream.emit({ content: tailFence });
  const answer = page.locator('[data-role="answer"]').first();
  await answer.locator('pre code.language-html').waitFor();
  assert.equal(await page.getByRole('button', { name: '打开 HTML' }).count(), 0);
  assert(![...assets].some((item) => /mermaid\.worker|htmlPreview\.worker|\.wasm/.test(item)));
  stream.emit({ content: '\n\n' + fence + 'mermaid\n' + diagrams[0] + '\n' + fence });
  const trigger = page.getByRole('button', { name: '打开 HTML' }).first();
  await trigger.waitFor();
  await answer.locator('pre code.language-mermaid').waitFor();
  assert(![...assets].some((item) => /mermaid\.worker|htmlPreview\.worker|\.wasm/.test(item)));
  stream.emit({ content: '\n\n' });
  const first = answer.locator('.mermaid-block').first();
  const firstImage = first.getByRole('img');
  await firstImage.waitFor();
  await firstImage.evaluate((element) => element.decode());
  const light = await firstImage.getAttribute('src');
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.waitForFunction((old) => {
    const image = document.querySelector('.mermaid-block img');
    return image?.src && image.src !== old && image.complete && image.naturalWidth > 0;
  }, light);
  await first.getByRole('button', { name: '查看源码' }).click();
  assert.equal(await first.locator('code').textContent(), diagrams[0] + '\n');
  await first.getByRole('button', { name: '查看图表' }).click();

  stream.emit({ content: diagrams.slice(1).map((diagram) => fence + 'mermaid\n' + diagram + '\n' + fence + '\n\n').join('')
    + fence + 'mermaid\n此处不是可解析的图表\n' + fence + '\n\n'
    + fence + 'html\n<h2>片段标题</h2>\n' + fence + '\n' });
  stream.done();
  await page.getByRole('button', { name: '重新生成' }).waitFor();
  for (const [index, diagram] of diagrams.entries()) {
    const block = answer.locator('.mermaid-block').nth(index);
    await block.scrollIntoViewIfNeeded();
    try {
      await block.getByRole('img').waitFor({ timeout: 3500 });
      await block.getByRole('img').evaluate((element) => element.decode());
    } catch (error) {
      console.error('Diagram type failed:', diagram, problems, [...assets]);
      throw error;
    }
  }
  const invalid = answer.locator('.mermaid-block').nth(diagrams.length);
  await invalid.scrollIntoViewIfNeeded();
  await invalid.getByText('图表无法渲染，已显示源码。').waitFor();
  assert.equal(await invalid.locator('code').textContent(), '此处不是可解析的图表\n');
  assert(![...assets].some((item) => /htmlPreview\.worker/.test(item)));
  const wasm = [...responses].find(([path]) => path.endsWith('.wasm'))?.[1];
  assert(wasm);
  assert.equal(wasm.headers()['content-type'], 'application/wasm');
  const worker = [...responses].find(([path]) => path.includes('mermaid.worker-'))?.[1];
  assert(worker.headers()['content-security-policy'].includes("'wasm-unsafe-eval'"));
  assert(!(await (await fetch(origin)).headers.get('content-security-policy')).includes("'wasm-unsafe-eval'"));

  await trigger.click();
  const viewer = page.getByRole('dialog');
  await viewer.getByRole('heading', { name: '静态页面' }).waitFor();
  const frame = viewer.locator('iframe');
  const document = viewer.frameLocator('iframe');
  await document.getByRole('heading', { name: '页面内容' }).waitFor();
  assert.equal(await frame.getAttribute('sandbox'), '');
  assert(await frame.evaluate((iframe) => iframe.contentDocument === null));
  assert.equal(await document.locator('script,form,link').count(), 0);
  assert.equal(await document.locator('a').getAttribute('href'), null);
  assert.equal(await document.locator('#unavailable').getAttribute('src'), null);
  assert.equal(await document.locator('#card').evaluate((el) => getComputedStyle(el).display), 'grid');
  assert.equal(await document.locator('h1').evaluate((el) => getComputedStyle(el).color), 'rgb(12, 60, 120)');
  assert.equal(await document.locator('#local').evaluate(async (el) => { await el.decode(); return el.naturalWidth; }), 1);
  assert(![...assets].some((item) => item.includes('preview-test')));
  await frame.evaluate((iframe) => { iframe.dataset.persistent = 'yes'; });
  const previewButton = viewer.getByRole('button', { name: '渲染', exact: true });
  await previewButton.press('ArrowRight');
  await viewer.locator('pre code.language-html').waitFor();
  assert.equal(await viewer.locator('pre code').textContent(), html);
  assert.equal(await frame.isVisible(), false);
  await viewer.getByRole('button', { name: '分屏', exact: true }).click();
  assert.equal(await frame.isVisible(), true);
  assert.equal(await frame.getAttribute('data-persistent'), 'yes');
  const separator = viewer.getByRole('separator');
  assert.equal(await separator.getAttribute('aria-orientation'), 'vertical');
  await separator.press('ArrowRight');
  assert.equal(await separator.getAttribute('aria-valuenow'), '55');
  await page.setViewportSize({ width: 380, height: 740 });
  await page.waitForFunction(() => document.querySelector('[role=separator]').getAttribute('aria-orientation') === 'horizontal');
  await separator.press('ArrowUp');
  assert.equal(await separator.getAttribute('aria-valuenow'), '50');
  await page.keyboard.press('Escape');
  await viewer.waitFor({ state: 'detached' });
  assert(await trigger.evaluate((element) => element === document.activeElement));
  await page.getByRole('button', { name: '打开 HTML' }).last().click();
  await viewer.frameLocator('iframe').getByRole('heading', { name: '片段标题' }).waitFor();
  await viewer.getByRole('button', { name: '关闭 HTML 查看器' }).click();
  await viewer.waitFor({ state: 'detached' });

  const reasoningInput = '验证思考收起时关闭 HTML 查看器';
  await input.fill(reasoningInput);
  await page.getByRole('button', { name: '发送', exact: true }).click();
  const reasoningStream = await stage(reasoningInput);
  reasoningStream.emit({ thinking: '\n\n' + fence + 'html\n<p>思考预览</p>\n' + fence + '\n' });
  await page.locator('.reasoning-panel').last().getByRole('button', { name: '打开 HTML' }).click();
  await viewer.frameLocator('iframe').getByText('思考预览').waitFor();
  reasoningStream.emit({ content: '正式回答已开始' });
  reasoningStream.done();
  await viewer.waitFor({ state: 'detached' });
  assert.deepEqual(problems, []);

  await context.close();
  if (tlsAddress) {
    const url = await fixture.pair('1');
    url.searchParams.set('conversation', conversation.id);
    const lanContext = await browser.newContext({ ignoreHTTPSErrors: true });
    const lanRequests = new Set();
    const lanResponses = [];
    lanContext.on('request', (request) => lanRequests.add(request.url()));
    lanContext.on('response', (response) => lanResponses.push([new URL(response.url()).pathname, response.status()]));
    const lan = await lanContext.newPage();
    lan.setDefaultTimeout(6000);
    lan.on('pageerror', (error) => console.error(error.message));
    await lan.goto(url.href);
    try {
      await lan.getByRole('button', { name: '打开 HTML' }).first().click();
    } catch (error) {
      console.error('HTTPS responses', lanResponses, 'UI', (await lan.locator('body').innerText()).slice(0, 600));
      throw error;
    }
    await lan.frameLocator('.html-preview-frame').getByRole('heading', { name: '页面内容' }).waitFor();
    await lan.keyboard.press('Escape');
    const lanImage = lan.locator('.mermaid-block img').first();
    await lan.locator('.mermaid-block').first().scrollIntoViewIfNeeded();
    await lanImage.evaluate((image) => image.decode());
    assert.notEqual(new URL(lan.url()).origin, origin);
    assert.equal(await lan.evaluate(async () => {
      const token = sessionStorage.getItem('anychat.sessionToken');
      const result = await fetch('/api/v1/meta', { headers: { Authorization: 'Bearer ' + token } });
      return (await result.json()).accessScope;
    }), 'lan_chat');
    assert(![...lanRequests].some((url) => url.includes('preview-test')));
    await lanContext.close();
  }

  if (desktop) {
    assert.equal(await fixture.stopService(), 0);
    await fixture.desktop(async (nativePage) => {
      const nativeOrigin = new URL(nativePage.url()).origin;
      await nativePage.goto(nativeOrigin + '/?conversation=' + conversation.id);
      await nativePage.getByRole('button', { name: '打开 HTML' }).first().click();
      await nativePage.frameLocator('.html-preview-frame').getByRole('heading', { name: '页面内容' }).waitFor();
      await nativePage.getByRole('button', { name: '关闭 HTML 查看器' }).click();
      await nativePage.locator('.mermaid-block').first().scrollIntoViewIfNeeded();
      await nativePage.locator('.mermaid-block').first().getByRole('img').evaluate((image) => image.decode());
    });
  }
  return { diagramTypes: diagrams.length, isolatedHtml: true, previewModes: 3, keyboardResize: true,
    iframeReuse: true, focusRestore: true, sourceRemoved: true, httpsFrontend: !!tlsAddress, desktop: !!desktop };
}
