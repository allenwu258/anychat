import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { openChat, until } from './browserFixture.mjs';

export async function startRun(fixture, conversation, text) {
  const { request, model } = fixture;
  const current = await request('/conversations/' + conversation.id);
  const { models } = await request('/chat-options');
  const route = models.find(({ id }) => id === model.id);
  return request('/conversations/' + conversation.id + '/runs', 'POST', {
    kind: 'send', clientRequestId: randomUUID(), text,
    expectedConversationVersion: current.version, modelId: model.id,
    expectedAssistantId: current.assistant.id, expectedAssistantModelRevision: current.assistant.modelRevision,
    expectedProviderRevision: route.providerRevision, expectedModelRouteRevision: route.modelRouteRevision,
  });
}

async function* events(fixture, runId) {
  const { origin, session } = fixture;
  const response = await fetch(origin + '/api/v1/runs/' + runId + '/events', {
    headers: { Authorization: 'Bearer ' + session.sessionToken, Accept: 'text/event-stream' },
    signal: AbortSignal.timeout(12_000),
  });
  assert.equal(response.status, 200);
  const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
  let buffer = '';
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) return;
      buffer = (buffer + value).replaceAll('\r\n', '\n');
      let boundary;
      while ((boundary = buffer.indexOf('\n\n')) >= 0) {
        const frame = buffer.slice(0, boundary);
        buffer = buffer.slice(boundary + 2);
        const fields = frame.split('\n');
        const type = fields.find((field) => field.startsWith('event:'))?.slice(6).trim();
        const data = fields.filter((field) => field.startsWith('data:')).map((field) => field.slice(5).trimStart()).join('\n');
        if (!type || !data) continue;
        const payload = JSON.parse(data);
        assert.equal(payload.epoch, session.epoch);
        assert.equal(payload.runId, runId);
        assert.equal(fields.find((field) => field.startsWith('id:'))?.slice(3).trim(), String(payload.revision));
        yield { type, payload };
      }
    }
  } finally {
    await reader.cancel().catch(() => {});
  }
}

export async function verifyStreamRecovery(fixture, tlsAddress) {
  const { browser, request, origin } = fixture;
  const conversation = await fixture.createConversation();
  const prompt = '验证双通道断线恢复';
  const { runId } = await startRun(fixture, conversation, prompt);
  const stream = await fixture.stage(prompt);
  const { page, context } = await openChat(fixture, conversation);
  let lanContext;
  let lan;
  try {
    if (tlsAddress) {
      lanContext = await browser.newContext({ ignoreHTTPSErrors: true });
      lan = await lanContext.newPage();
      lan.setDefaultTimeout(8_000);
      const url = await fixture.pair('1');
      url.searchParams.set('conversation', conversation.id);
      await lan.goto(url.href);
      await lan.locator('.reasoning-content strong').getByText('输入').waitFor();
    }

    const initial = events(fixture, runId);
    const first = (await initial.next()).value;
    assert.equal(first.type, 'snapshot');
    assert.equal(first.payload.text, '');
    assert.match(first.payload.reasoning.text, /先分析/);
    stream.emit({ thinking: '第二段思考' });
    const thought = (await initial.next()).value;
    assert.equal(thought.type, 'delta');
    assert.equal(thought.payload.baseRevision, first.payload.revision);
    assert.equal(thought.payload.revision, first.payload.revision + 1);
    assert.equal(thought.payload.textDelta, '');
    assert.equal(thought.payload.reasoningDelta, '第二段思考');
    await initial.return();

    stream.emit({ content: '首段正文。' });
    const snapshot = await until(async () => {
      const current = await request('/runs/' + runId);
      return current.text === '首段正文。' && current;
    }, 'Expected the full snapshot to include the missed answer delta');
    assert(snapshot.revision > thought.payload.revision);
    assert(snapshot.reasoning.text.endsWith('第二段思考'));
    assert(snapshot.reasoning.endedAt <= snapshot.answerStartedAt);
    await page.locator('[data-role="answer"]').getByText('首段正文。').waitFor();
    await lan?.locator('[data-role="answer"]').getByText('首段正文。').waitFor();

    const replay = events(fixture, runId);
    try {
      const rejoined = (await replay.next()).value;
      assert.equal(rejoined.type, 'snapshot');
      assert.equal(rejoined.payload.revision, snapshot.revision);
      assert.equal(rejoined.payload.reasoning.text, snapshot.reasoning.text);
      // A pre-reasoning consumer initializes from text and only concatenates textDelta.
      let legacyText = rejoined.payload.text;
      let revision = rejoined.payload.revision;
      stream.emit({ thinking: '迟到思考', content: '末段正文。' });
      stream.done();
      let final;
      for await (const { type, payload } of replay) {
        assert.equal(payload.revision, revision + 1);
        if (type === 'delta' || type === 'state') {
          assert.equal(payload.baseRevision, revision);
          legacyText += payload.textDelta ?? '';
        }
        revision = payload.revision;
        if (type === 'terminal') final = payload;
      }
      assert.equal(final.state, 'succeeded');
      assert.equal(legacyText, '首段正文。末段正文。');
      assert.equal(final.text, legacyText);
      assert(final.reasoning.text.endsWith('迟到思考'));
      assert.equal((await request('/runs/' + runId)).revision, final.revision);
      await lan?.locator('[data-role="answer"]').getByText(legacyText).waitFor();
    } finally {
      await replay.return();
    }

    if (lan) {
      fixture.revoke();
      await until(() => lan.evaluate(async (runId) => {
        const token = sessionStorage.getItem('anychat.sessionToken');
        const response = await fetch('/api/v1/runs/' + runId + '/events', {
          headers: { Authorization: 'Bearer ' + token, Accept: 'text/event-stream' },
        });
        await response.body?.cancel();
        return response.status === 401;
      }, runId), 'Revoked LAN session could still subscribe');
    }
    return { mixedSse: true, fullSnapshotRecovery: true, legacyTextProjection: true, lanSessionRevocation: !!lan };
  } finally {
    await context.close();
    await lanContext?.close();
  }
}
