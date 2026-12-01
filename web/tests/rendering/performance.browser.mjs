import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { openChat } from './browserFixture.mjs';
import { startRun } from './stream.browser.mjs';

const kib = 1024;
const reasoningCap = 512 * kib;

export async function measureRendering(fixture) {
  const conversation = await fixture.createConversation();
  const { page, context } = await openChat(fixture, conversation, (page) => page.addInitScript(installMeasurements));
  try {
    const latencyPrompt = '测量长正文流式呈现';
    await startRun(fixture, conversation, latencyPrompt);
    const latencyStream = await fixture.stage(latencyPrompt);
    const paragraph = '这是 **流式 Markdown** 压测段落。\n\n';
    const source = paragraph.repeat(Math.ceil(64 * kib / Buffer.byteLength(paragraph)));
    latencyStream.emit({ content: source });
    const body = page.locator('[data-role="answer"]').first();
    await body.getByText('流式 Markdown', { exact: true }).last().waitFor();
    const latencies = [];
    for (let sample = 0; sample < 20; sample++) {
      const marker = '采样标记' + String(sample).padStart(2, '0');
      latencyStream.emit({ content: '\n\n' + marker + '\n\n' });
      await page.waitForFunction((value) => window.renderMeasurements.latencies.has(value), marker);
      latencies.push(await page.evaluate((value) => window.renderMeasurements.latencies.get(value), marker));
    }
    const beforeTerminal = await body.innerHTML();
    latencyStream.done();
    await page.getByRole('button', { name: '重新生成' }).waitFor();
    assert.equal(await body.innerHTML(), beforeTerminal, 'Streaming Markdown changed when the terminal snapshot arrived');

    const reasonPrompt = '测量上限量级思考';
    const accepted = await startRun(fixture, conversation, reasonPrompt);
    const reasonStream = await fixture.stage(reasonPrompt);
    const reasonPrefix = '推导 '.repeat(120);
    const reasonBlock = (reasonPrefix + '\n\n').repeat(Math.ceil(reasoningCap / Buffer.byteLength(reasonPrefix + '\n\n')));
    for (let offset = 0; offset < reasonBlock.length; offset += 24 * kib) {
      reasonStream.emit({ thinking: reasonBlock.slice(offset, offset + 24 * kib) });
    }
    await page.locator('.reasoning-content').getByText('思考内容已达到显示上限。').waitFor();
    reasonStream.emit({ content: '达到上限后仍呈现正文。' });
    reasonStream.done();
    await page.locator('[data-role="answer"]').last().getByText('达到上限后仍呈现正文。').waitFor();
    const full = await fixture.request('/runs/' + accepted.runId);
    assert.equal(full.reasoning.truncated, true);
    assert(Buffer.byteLength(full.reasoning.text) <= reasoningCap);

    const richPrompt = '测量代码和预览耗时';
    await startRun(fixture, conversation, richPrompt);
    const richStream = await fixture.stage(richPrompt);
    const largeCode = 'x'.repeat(200 * kib);
    const diagrams = ['flowchart TD\n A --> B', 'sequenceDiagram\n A->>B: Hello', 'classDiagram\n class Sample'];
    richStream.emit({ content: '~~~js\n' + largeCode + '\n~~~\n\n'
      + diagrams.map((diagram) => '~~~mermaid\n' + diagram + '\n~~~\n\n').join('')
      + '~~~html\n<!doctype html><p>预览采样正文</p>\n~~~\n\n' });
    richStream.done();
    const richBody = page.locator('[data-role="answer"]').last();
    await richBody.locator('code.language-js').waitFor();
    assert.equal((await richBody.locator('code.language-js').textContent()).length, largeCode.length + 1);
    assert.equal(await richBody.locator('code.language-js .markdown-code-token').count(), 0);
    const diagramDecodeMs = [];
    const heaps = [];
    for (let index = 0; index < diagrams.length; index++) {
      const diagram = richBody.locator('.mermaid-block').nth(index);
      const started = performance.now();
      await diagram.scrollIntoViewIfNeeded();
      await diagram.locator('img').evaluate((image) => image.decode());
      diagramDecodeMs.push(round(performance.now() - started));
      const usage = await workerHeapUsage(context, page);
      if (usage) heaps.push(usage);
    }
    const workerHeap = heaps.length ? {
      status: 'sampled after diagram decode',
      samples: heaps.length,
      maxSampledJsBytes: Math.max(...heaps.map((usage) => usage.usedSize)),
      maxSampledBackingStorageBytes: Math.max(...heaps.map((usage) => usage.backingStorageSize ?? 0)),
    } : { status: 'worker memory metrics unavailable' };
    const start = performance.now();
    await richBody.getByRole('button', { name: '打开 HTML' }).click();
    await page.frameLocator('.html-preview-frame').getByText('预览采样正文').waitFor();
    const htmlPreviewMs = performance.now() - start;
    const { longTasks, diagramStartupMs, diagramLayoutMs } = await page.evaluate(() => window.renderMeasurements);
    assert(Number.isFinite(diagramStartupMs), 'Mermaid Worker did not report readiness');
    assert.equal(diagramLayoutMs.length, diagrams.length);
    const p95 = round(percentile(latencies, 0.95));
    return {
      markdownBytes: Buffer.byteLength(source), samples: latencies.length,
      sseToBodyPaintP95Ms: p95, warmThresholdMs: 100, warmTargetMet: p95 <= 100,
      largeCodeBytes: Buffer.byteLength(largeCode), reasoningBytes: Buffer.byteLength(full.reasoning.text),
      htmlPreviewMs: round(htmlPreviewMs), diagramDecodeMs,
      diagramWorker: { startupMs: round(diagramStartupMs), layoutMs: diagramLayoutMs.map(round) },
      longTasks: { count: longTasks.length, maxMs: round(Math.max(0, ...longTasks)) },
      workerHeap,
    };
  } finally {
    await context.close();
  }
}

function installMeasurements() {
  if (window !== window.top) return;
  const measurements = { latencies: new Map(), received: new Map(), longTasks: [], diagramLayoutMs: [] };
  window.renderMeasurements = measurements;
  const NativeWorker = window.Worker;
  window.Worker = class extends NativeWorker {
    constructor(url, options) {
      const start = performance.now();
      super(url, options);
      if (!new URL(url, location.href).pathname.includes('/mermaid.worker-')) return;
      const sentAt = new Map();
      const postMessage = this.postMessage.bind(this);
      this.postMessage = (data, ...parameters) => {
        sentAt.set(data.id, performance.now());
        return postMessage(data, ...parameters);
      };
      this.addEventListener('message', ({ data }) => {
        if (data.kind === 'ready') measurements.diagramStartupMs = performance.now() - start;
        if (data.kind === 'result' && sentAt.has(data.id)) {
          measurements.diagramLayoutMs.push(performance.now() - sentAt.get(data.id));
          sentAt.delete(data.id);
        }
      });
    }
  };
  new PerformanceObserver((entries) => {
    for (const entry of entries.getEntries()) measurements.longTasks.push(entry.duration);
  }).observe({ type: 'longtask', buffered: true });
  const fetchResponse = window.fetch.bind(window);
  window.fetch = async (...args) => {
    const response = await fetchResponse(...args);
    if (!/\/api\/v1\/runs\/[^/]+\/events$/.test(String(args[0])) || !response.ok || !response.body) return response;
    const decoder = new TextDecoder();
    let tail = '';
    const transform = new TransformStream({
      transform(value, controller) {
        const text = tail + decoder.decode(value, { stream: true });
        for (const [marker] of text.matchAll(/采样标记\d{2}/g)) {
          if (!measurements.received.has(marker)) measurements.received.set(marker, performance.now());
        }
        tail = text.slice(-8);
        controller.enqueue(value);
      },
    });
    // Preserve the stream while observing byte arrival in the browser.
    return new Response(response.body.pipeThrough(transform), { status: response.status, headers: response.headers });
  };
  new MutationObserver(() => {
    const body = document.querySelectorAll('[data-role="answer"]');
    if (!body.length) return;
    const last = body[body.length - 1].lastElementChild?.textContent ?? '';
    for (const [marker, start] of measurements.received) {
      if (!last.includes(marker)) continue;
      measurements.received.delete(marker);
      // The next animation frame follows one paint opportunity with the updated DOM.
      requestAnimationFrame(() => requestAnimationFrame(() => measurements.latencies.set(marker, performance.now() - start)));
    }
  }).observe(document, { childList: true, subtree: true, characterData: true });
}

async function workerHeapUsage(context, page) {
  const protocol = await context.newCDPSession(page);
  try {
    const { targetInfos } = await protocol.send('Target.getTargets');
    const worker = targetInfos.find((target) => target.type === 'worker' && target.url.includes('/mermaid.worker-'));
    if (!worker) return null;
    const { sessionId } = await protocol.send('Target.attachToTarget', { targetId: worker.targetId, flatten: false });
    try {
      const reply = new Promise((resolve) => {
        const timer = setTimeout(() => resolve(null), 1_000);
        protocol.on('Target.receivedMessageFromTarget', (event) => {
          if (event.sessionId !== sessionId) return;
          const message = JSON.parse(event.message);
          if (message.id !== 1) return;
          clearTimeout(timer);
          resolve(message.result ?? null);
        });
      });
      await protocol.send('Target.sendMessageToTarget', { sessionId, message: JSON.stringify({ id: 1, method: 'Runtime.getHeapUsage' }) });
      return await reply;
    } finally {
      await protocol.send('Target.detachFromTarget', { sessionId }).catch(() => {});
    }
  } catch {
    return null;
  } finally {
    await protocol.detach();
  }
}

export async function measureHistory(fixture) {
  const archive = await fixture.request('/backup');
  const workspace = archive.workspace;
  const now = Date.now();
  const id = randomUUID();
  workspace.conversations.push({
    id, assistantId: workspace.assistants.find((item) => item.isDefault).id,
    title: '百轮渲染采样', titleSource: 'manual', pinned: false, archivedAt: null,
    presetId: null, systemPrompt: '', params: {}, historyTurnLimit: 32, nextTurnNo: 101, version: 101,
    createdAt: now, updatedAt: now, lastActivityAt: now,
  });
  for (let turnNo = 1; turnNo <= 100; turnNo++) {
    const turnId = randomUUID();
    const runId = randomUUID();
    workspace.turns.push({ id: turnId, conversationId: id, turnNo, userText: '采样问题 ' + turnNo, selectedRunId: runId, createdAt: now });
    workspace.runs.push({
      id: runId, conversationId: id, turnId, attemptNo: 1, clientRequestId: randomUUID(),
      requestKind: 'send', requestDigest: '0'.repeat(64), state: 'succeeded', dispatchState: 'response_observed',
      revision: 1, body: '## 采样回答 ' + turnNo + '\n\n包含 **Markdown** 历史。', modelId: null, providerId: null,
      preparedCall: {}, inputPlan: {}, systemPrompt: '', reasoning: null, finishReason: 'stop', errorCode: null, usage: null,
      firstFragmentAt: now, startedAt: now, finishedAt: now, createdAt: now, updatedAt: now,
    });
  }
  const preview = await fixture.request('/restore/preview', 'POST', archive);
  await fixture.request('/restore/commit', 'POST', { restoreId: preview.restoreId, expectedWorkspaceDataVersion: preview.workspaceDataVersion });
  const session = await fixture.authenticate();
  const start = performance.now();
  const { page, context } = await openChat({ ...fixture, ...session }, { id });
  try {
    await page.getByRole('heading', { name: '采样回答 100', exact: true }).waitFor();
    const firstPageMs = performance.now() - start;
    const loadStart = performance.now();
    const load = page.getByRole('button', { name: '加载更早消息' });
    while (await load.count()) {
      const count = await page.locator('.turn-group').count();
      await load.click();
      await page.waitForFunction((size) => document.querySelectorAll('.turn-group').length > size, count);
    }
    await page.getByRole('heading', { name: '采样回答 1', exact: true }).waitFor();
    assert.equal(await page.locator('.turn-group').count(), 100);
    return { turns: 100, firstPageMs: round(firstPageMs), remainingPagesMs: round(performance.now() - loadStart) };
  } finally {
    await context.close();
  }
}

function percentile(values, fraction) {
  const sorted = values.toSorted((left, right) => left - right);
  return sorted[Math.ceil(sorted.length * fraction) - 1];
}

function round(value) {
  return Math.round(value * 10) / 10;
}
