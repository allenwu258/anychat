import assert from 'node:assert/strict';
import { openChat, until } from './browserFixture.mjs';

export async function verifyAssistants(fixture) {
  const { request, provider } = fixture;
  const model = await request('/providers/' + provider.id + '/models', 'POST', {
    expectedProviderVersion: provider.version, upstreamId: 'fixture:alternate', displayName: 'Alternate model',
  });
  const existing = await fixture.createConversation();
  const { page, context } = await openChat(fixture, existing);
  try {
    await page.getByRole('button', { name: '助手', exact: true }).click();
    await page.getByRole('button', { name: '添加助手', exact: true }).click();
    const editor = page.getByRole('dialog', { name: '添加助手' });
    await editor.getByLabel('助手名称').fill('集成测试助手');
    await editor.getByLabel('新会话的系统提示词').fill('保持术语一致');
    await editor.getByLabel('默认模型').selectOption(fixture.model.id);
    await editor.getByRole('button', { name: '保存助手' }).click();
    await page.getByRole('button', { name: '新建会话', exact: true }).click();
    const firstId = await until(() => {
      const id = new URL(page.url()).searchParams.get('conversation');
      return id && id !== existing.id && id;
    }, 'Expected a conversation created under the new assistant');
    const first = await request('/conversations/' + firstId);
    assert.equal(first.assistant.name, '集成测试助手');
    assert.equal(first.assistant.modelId, fixture.model.id);
    assert.equal((await request('/conversations/' + firstId + '/context')).systemPrompt, '保持术语一致');
    const second = await request('/assistants/' + first.assistant.id + '/conversations', 'POST', {});
    const viewer = await openChat(fixture, second);
    try {
      const picker = page.getByRole('button', { name: '选择模型', exact: true });
      await picker.click();
      const dialog = page.getByRole('dialog', { name: '集成测试助手的模型' });
      await dialog.getByRole('searchbox', { name: '搜索模型' }).fill('Alternate');
      await dialog.getByRole('button', { name: /Alternate model/ }).click();
      await viewer.page.getByRole('button', { name: '选择模型', exact: true }).filter({ hasText: 'Alternate model' }).waitFor();
      assert.equal((await request('/conversations/' + firstId)).assistant.modelId, model.id);
      assert.equal((await request('/conversations/' + existing.id)).assistant.modelId, fixture.model.id);
    } finally {
      await viewer.context.close();
    }
    return { createAssistant: true, promptSnapshot: true, sharedModelAcrossWindows: true };
  } finally {
    await context.close();
  }
}
