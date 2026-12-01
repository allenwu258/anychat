import assert from 'node:assert/strict';
import { openChat } from './browserFixture.mjs';
import { startRun } from './stream.browser.mjs';

export async function verifyBlockFallback(fixture) {
  const conversation = await fixture.request('/conversations', 'POST', {});
  const prompt = '验证富内容故障降级';
  const { page, context } = await openChat(fixture, conversation, (page) => page.addInitScript(() => {
    if (window !== window.top) return;
    const NativeWorker = window.Worker;
    window.Worker = class extends NativeWorker {
      constructor(url, options) {
        const pathname = new URL(url, location.href).pathname;
        if (pathname.includes('mermaid.worker-')) {
          super('/missing-rendering-test.worker.js', options);
        } else {
          super(url, options);
        }
        if (!pathname.includes('htmlPreview.worker-')) return;
        // Hold the HTML job to exercise the normal preview timeout and termination.
        this.postMessage = () => {};
      }
    };
  }));
  try {
    await startRun(fixture, conversation, prompt);
    const stream = await fixture.stage(prompt);
    const code = 'x'.repeat(200 * 1024) + '\n';
    const diagram = 'flowchart TD\n A --> B\n';
    const html = '<p>超时仍可查看源码</p>\n';
    stream.emit({ content: '~~~mermaid\n' + diagram + '~~~\n\n~~~html\n' + html + '~~~\n\n' });
    stream.emit({ content: '~~~js\n' + code + '~~~\n\n故障不影响正文' });
    stream.done();
    const answer = page.locator('[data-role="answer"]');
    const block = answer.locator('.mermaid-block');
    await block.scrollIntoViewIfNeeded();
    await block.getByText('图表无法渲染，已显示源码。').waitFor();
    assert.equal(await block.locator('code').textContent(), diagram);
    await answer.getByRole('button', { name: '打开 HTML' }).click();
    const viewer = page.getByRole('dialog');
    await viewer.getByText('无法生成预览，可切换到代码查看原文。').waitFor();
    await viewer.getByRole('button', { name: '代码', exact: true }).click();
    assert.equal(await viewer.locator('pre code').textContent(), html);
    await page.keyboard.press('Escape');
    await viewer.waitFor({ state: 'detached' });
    await answer.getByText('故障不影响正文').waitFor();
    assert.equal(await answer.locator('code.language-js').textContent(), code);
    assert.equal(await answer.locator('code.language-js .markdown-code-token').count(), 0);
    await page.getByRole('button', { name: '重新生成' }).waitFor();
    return { missingDiagramWorker: true, htmlTimeout: true, oversizedCodeBytes: 200 * 1024, terminalVisible: true };
  } finally {
    await context.close();
  }
}
