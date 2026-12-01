import { FormEvent, useEffect, useState } from 'react';
import { api, Assistant, AssistantSummary, ConversationSummary, ConversationTurn, RunContext } from './api';

type ConversationContext = {
  version: number;
  systemPrompt: string;
  historyTurnLimit: number;
  params: { maxOutputTokens?: number; temperature?: number };
};

export function ContextSettings({ conversationId, assistant, epoch, onSaved }: { conversationId: string; assistant: AssistantSummary; epoch: string; onSaved: (version: number) => void }) {
  const [settings, setSettings] = useState<ConversationContext | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const path = `/api/v1/conversations/${conversationId}/context`;

  useEffect(() => {
    const controller = new AbortController();
    void api<ConversationContext>(path, epoch, { signal: controller.signal }).then(setSettings).catch((cause: unknown) => {
      if (!controller.signal.aborted) setError(cause instanceof Error ? cause.message : '无法读取对话设置。');
    });
    return () => controller.abort();
  }, [epoch, path]);

  async function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!settings || saving) return;
    setSaving(true);
    setError('');
    try {
      const updated = await api<ConversationContext>(path, epoch, {
        method: 'PATCH',
        body: JSON.stringify({
          expectedVersion: settings.version, systemPrompt: settings.systemPrompt,
          historyTurnLimit: settings.historyTurnLimit, params: settings.params,
        }),
      });
      onSaved(updated.version);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '无法保存对话设置。');
    } finally {
      setSaving(false);
    }
  }

  async function applyAssistantPrompt() {
    if (!settings || saving) return;
    setSaving(true);
    setError('');
    try {
      const current = await api<Assistant>('/api/v1/assistants/' + assistant.id, epoch);
      if (!window.confirm('将此会话的系统提示词替换为「' + current.name + '」的当前提示词？')) return;
      const updated = await api<ConversationSummary>('/api/v1/conversations/' + conversationId, epoch, {
        method: 'PATCH',
        body: JSON.stringify({ expectedVersion: settings.version, expectedAssistantVersion: current.version }),
      });
      onSaved(updated.version);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '无法应用助手提示词。');
    } finally { setSaving(false); }
  }

  if (!settings) return <p role={error ? 'alert' : 'status'}>{error || '正在读取对话设置…'}</p>;
  return (
    <form className="context-settings-form" onSubmit={(event) => void save(event)}>
      {error && <p role="alert">{error}</p>}
      <label>系统指令<textarea rows={3} value={settings.systemPrompt} onChange={(event) => setSettings({ ...settings, systemPrompt: event.target.value })} /></label>
      <label>历史问答轮数上限<input type="number" min={0} max={256} required value={Number.isNaN(settings.historyTurnLimit) ? '' : settings.historyTurnLimit} onChange={(event) => setSettings({ ...settings, historyTurnLimit: event.target.valueAsNumber })} /></label>
      <label>输出 token 上限<input type="number" min={1} max={65536} placeholder="留空使用协议默认" value={settings.params.maxOutputTokens ?? ''} onChange={(event) => setSettings({ ...settings, params: { ...settings.params, maxOutputTokens: event.target.value ? event.target.valueAsNumber : undefined } })} /></label>
      <label>温度（Ollama / Gemini）<input type="number" min={0} max={2} step={0.01} placeholder="自动" value={settings.params.temperature ?? ''} onChange={(event) => setSettings({ ...settings, params: { ...settings.params, temperature: event.target.value ? event.target.valueAsNumber : undefined } })} /></label>
      <button type="button" className="text-button" disabled={saving} onClick={() => void applyAssistantPrompt()}>应用助手提示词</button>
      <button type="submit" className="text-button" disabled={saving}>{saving ? '保存中…' : '保存设置'}</button>
    </form>
  );
}

export function ContextDetails({ runId, epoch, turns }: { runId: string; epoch: string; turns: ConversationTurn[] }) {
  const [context, setContext] = useState<RunContext | null>(null);
  const [error, setError] = useState('');
  useEffect(() => {
    const controller = new AbortController();
    void api<RunContext>(`/api/v1/runs/${runId}/context`, epoch, { signal: controller.signal })
      .then(setContext)
      .catch((cause: unknown) => {
        if (!controller.signal.aborted) setError(cause instanceof Error ? cause.message : '无法读取上下文。');
      });
    return () => controller.abort();
  }, [epoch, runId]);

  if (error) return <p role="alert">{error}</p>;
  if (!context) return <p role="status">正在读取上下文…</p>;
  if (context.legacy) return <p>此回答生成于上下文记录功能启用前。</p>;
  const { budget, omitted, params, usage } = context;
  const dispatchLabels: Record<string, string> = {
    not_attempted: '未派发',
    attempted: '已尝试派发，上游结果可能未知',
    response_observed: '已收到上游响应',
  };
  return (
    <div className="run-context-details">
      <p>{dispatchLabels[context.dispatchState]}</p>
      {budget && <p>本地估算 {budget.estimatedInputTokens}{budget.inputLimitTokens === null ? '' : ` / ${budget.inputLimitTokens}`} 输入 token · 输出上限 {params?.maxOutputTokens ?? '由上游决定'}</p>}
      {usage && <p>上游计量 · 输入 {usage.inputTokens ?? '未知'} · 输出 {usage.outputTokens ?? '未知'}</p>}
      {omitted && <p>省略轮次 · 无成功回答 {omitted.withoutSuccessfulAnswer} · 轮数限制 {omitted.historyLimit} · 输入预算 {omitted.inputBudget}</p>}
      {context.systemPrompt && <div><strong>系统指令</strong><p>{context.systemPrompt}</p></div>}
      {context.items.length > 0 && <ol>
        {context.items.map((item) => {
          const source = turns.find((turn) => turn.id === item.sourceTurnId);
          const answer = source?.runs.find((run) => run.runId === item.sourceRunId);
          return <li key={item.sourceRunId}>第 {source?.turnNo ?? item.sourceTurnId} 轮 · 回答 {answer?.attemptNo ?? item.sourceRunId}</li>;
        })}
      </ol>}
      {context.items.length === 0 && <p>本次生成只包含当前轮输入及配置的系统指令。</p>}
    </div>
  );
}
