import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import { openChat } from './browserFixture.mjs';

const fence = String.fromCharCode(96).repeat(3);
const originalCode = '  const 中文 = 42;\r\n\tconsole.log(中文);\r\n';
const prompt = '## 用户输入\n\n**粗体**包含脚注[^注]。\n\n[^注]: 用户脚注';
const beginning = '## 正式回答\n\n**先到正文**，见[文档][ref]和脚注[^注]。\n\n> ~~~JS extra\r\n'
  + '>   const 中文 = 42;\r\n> \tconsole.log(中文);\r\n> ~~~';
const ending = ['\r\n\r\n| 列 | 值 |', '| --- | --- |', '| 甲 | 乙 |', '',
  '[ref]: https://example.test/docs', '',
  '[^注]: 正文脚注', '', '![替代文本](https://example.invalid/img.png) [邮箱](mailto:x@example.test)', '',
  fence + 'unknown', '不支持的语言', fence, '', fence + 'js', 'x'.repeat(17000), fence, '',
  ...Array.from({ length: 16 }, (_, index) => ('阅读段落 ' + index + ' 正文内容继续展开。').repeat(6) + '\n'),
  '正文全部结束'].join('\n');
const turnText = beginning + ending;

export async function verifyMarkdown(fixture) {
  const { stage, request, model } = fixture;
  const conversation = await fixture.createConversation();
  const { page, context, assets, problems } = await openChat(fixture, conversation);
  const input = page.getByRole('textbox', { name: '发送消息' });
  await input.fill(prompt);
  assert(![...assets].some((path) => /highlight\.worker|github-(dark|light)|javascript-/.test(path)));
  await page.getByRole('button', { name: '发送', exact: true }).click();
  const stream = await stage(prompt);
  await page.getByRole('heading', { name: '用户输入', exact: true }).waitFor();
  await page.locator('.reasoning-content strong').getByText('输入').waitFor();
  const toggle = page.locator('.reasoning-toggle');
  assert.equal(await toggle.getAttribute('aria-expanded'), 'true');
  assert.equal(await page.locator('[data-role="answer"]').count(), 0);
  stream.emit({ content: beginning });
  const answer = page.locator('[data-role="answer"]').first();
  await answer.getByText('先到正文').waitFor();
  assert.equal(await toggle.getAttribute('aria-expanded'), 'false');
  assert.equal(await answer.locator('a[href*="docs"]').count(), 0);
  const primaryCode = answer.locator('pre code').first();
  assert.equal(await primaryCode.textContent(), originalCode);
  await delay(150);
  assert(![...assets].some((path) => /highlight\.worker/.test(path)), 'unconfirmed closing fence started highlighter');
  stream.emit({ content: ending.slice(0, 2) });
  for (let index = 2; index < ending.length; index += 57) {
    stream.emit({ content: ending.slice(index, index + 57) });
    await delay(6);
  }
  await answer.getByText('正文全部结束').waitFor();
  await page.waitForFunction(() => {
    const viewport = document.querySelector('.message-scroll');
    return viewport.scrollHeight - viewport.clientHeight - viewport.scrollTop < 3;
  });
  const positionBefore = await page.locator('.message-scroll').evaluate((el) => { el.scrollTop = 0; return el.scrollTop; });
  assert.equal(positionBefore, 0);
  await page.getByRole('button', { name: '回到最新消息 ↓' }).waitFor();
  stream.done();
  await page.getByRole('button', { name: '重新生成' }).waitFor();
  assert((await page.locator('.message-scroll').evaluate((el) => el.scrollTop)) < 64);

  await primaryCode.scrollIntoViewIfNeeded();
  await primaryCode.locator('.markdown-code-token').first().waitFor();
  assert.equal(await primaryCode.textContent(), originalCode);
  await answer.getByRole('button', { name: '复制代码' }).first().click();
  assert.equal(await page.evaluate(() => window.lastCopied), originalCode);
  assert.equal(await answer.locator('pre code.language-unknown .markdown-code-token').count(), 0);
  assert.equal(await answer.locator('pre code.language-js .markdown-code-token').count(), 0);
  assert.equal(await answer.getByRole('link', { name: '文档' }).getAttribute('target'), '_blank');
  assert.equal(await answer.getByRole('link', { name: '邮箱' }).count(), 0);
  assert.equal(await answer.getByText('替代文本').count(), 1);
  assert.equal(await answer.locator('img').count(), 0);
  assert(![...assets].some((path) => /example\.invalid|merman|onig\.wasm/.test(path)));
  assert([...assets].some((path) => /highlight\.worker/.test(path)));
  assert([...assets].some((path) => /\/javascript-/.test(path)));
  assert.equal(await answer.getByRole('table').count(), 1);
  const notes = page.locator('[data-footnote-ref]');
  assert.equal(await notes.count(), 2);
  const note1 = await notes.nth(0).getAttribute('href');
  const note2 = await notes.nth(1).getAttribute('href');
  assert.notEqual(note1, note2);
  const footnoteTarget = await notes.nth(1).evaluate((a) => document.getElementById(a.getAttribute('href').slice(1))?.textContent);
  assert(footnoteTarget.includes('正文脚注'));
  await notes.nth(1).click();
  assert.equal(await page.evaluate(() => document.activeElement.id), note2.slice(1));

  await toggle.click();
  assert.equal(await toggle.getAttribute('aria-expanded'), 'true');
  await page.locator('.reasoning-content strong').getByText('输入').waitFor();
  const token = primaryCode.locator('.markdown-code-token').first();
  const light = await token.evaluate((element) => getComputedStyle(element).color);
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.waitForFunction(() => document.documentElement.dataset.theme === 'dark');
  assert.notEqual(await token.evaluate((element) => getComputedStyle(element).color), light);
  await page.setViewportSize({ width: 375, height: 760 });
  assert(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth));
  assert(await answer.locator('pre').last().evaluate((pre) => pre.scrollWidth > pre.clientWidth));

  const signature = (item) => item.evaluate((el) => Array.from(el.querySelectorAll('h2:not(.visually-hidden),strong,a[target],code,th,td,li'))
    .map((node) => [node.tagName, node.textContent, node.getAttribute('target'), node.getAttribute('target') ? node.getAttribute('href') : null]));
  const expected = await signature(answer);
  const partitions = [7, 511];
  for (const step of partitions) {
    const latest = await request('/conversations/' + conversation.id);
    const options = await request('/chat-options');
    const route = options.models.find((item) => item.id === model.id);
    const message = '分片 ' + step;
    const accepted = await request('/conversations/' + conversation.id + '/runs', 'POST', {
      kind: 'send', text: message, clientRequestId: randomUUID(), expectedConversationVersion: latest.version,
      modelId: model.id, expectedProviderRevision: route.providerRevision, expectedModelRouteRevision: route.modelRouteRevision,
      expectedAssistantId: latest.assistant.id, expectedAssistantModelRevision: latest.assistant.modelRevision,
    });
    const next = await stage(message);
    for (let index = 0; index < turnText.length; index += step) {
      next.emit({ content: turnText.slice(index, index + step) });
      if (index < 240 || step > 10) await delay(2);
    }
    next.done();
    const deadline = performance.now() + 8000;
    let run;
    do {
      run = await request('/runs/' + accepted.runId);
      if (run.state === 'succeeded') break;
      await delay(40);
    } while (performance.now() < deadline);
    assert.equal(run.text, turnText);
    assert.equal(run.state, 'succeeded');
  }
  await page.reload();
  const answers = page.locator('[data-role="answer"]');
  await answers.nth(2).getByText('正文全部结束').waitFor();
  for (let index = 0; index < 3; index++) assert.deepEqual(await signature(answers.nth(index)), expected);
  assert.deepEqual(problems, []);
  await context.close();
  return { messageRoles: 3, streamPartitions: [57, ...partitions], sourceCopy: true, footnotes: true, tailFollow: true };
}
