import { FormEvent, useEffect, useState } from 'react';
import { api } from './api';

export type ChatPreferences = {
  version: number;
  sendShortcut: 'enter' | 'ctrl_enter';
  theme: 'system' | 'light' | 'dark';
};

export type AssistantPreset = {
  id: string;
  version: number;
  name: string;
  systemPrompt: string;
  defaultModelId: string | null;
  params: { maxOutputTokens?: number; temperature?: number };
  builtin: boolean;
};

type Props = {
  epoch: string;
  models: { id: string; displayName: string }[];
  presets: AssistantPreset[];
  preferences: ChatPreferences | null;
  onChange: () => void;
};

export function ChatSettings({ epoch, models, presets, preferences, onChange }: Props) {
  const [preset, setPreset] = useState<AssistantPreset | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [status, setStatus] = useState('');
  const [shortcut, setShortcut] = useState(preferences?.sendShortcut ?? 'enter');
  const [theme, setTheme] = useState(preferences?.theme ?? 'system');
  useEffect(() => {
    if (preferences) {
      setShortcut(preferences.sendShortcut);
      setTheme(preferences.theme);
    }
  }, [preferences?.sendShortcut, preferences?.theme]);

  async function update(work: () => Promise<void>) {
    setBusy(true);
    setError('');
    setStatus('');
    try {
      await work();
      setStatus('已保存');
      onChange();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '操作失败。');
      onChange();
    } finally {
      setBusy(false);
    }
  }

  function savePreset(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!preset) return;
    void update(async () => {
      const { id, version, name, systemPrompt, defaultModelId, params } = preset;
      const saved = await api<AssistantPreset>(id ? `/api/v1/presets/${id}` : '/api/v1/presets', epoch, {
        method: id ? 'PATCH' : 'POST',
        body: JSON.stringify({ expectedVersion: id ? version : undefined, name, systemPrompt, defaultModelId, params }),
      });
      setPreset(saved);
    });
  }

  return <section className="chat-settings" aria-label="聊天设置">
    {error && <p role="alert">{error}</p>}
    {status && <p role="status">{status}</p>}
    {preferences && <form className="context-settings-form" onSubmit={(event) => {
      event.preventDefault();
      void update(async () => { await api('/api/v1/settings', epoch, {
        method: 'PATCH', body: JSON.stringify({ expectedVersion: preferences.version, sendShortcut: shortcut, theme }),
      }); });
    }}>
      <label>发送快捷键<select value={shortcut} onChange={(event) => setShortcut(event.target.value as ChatPreferences['sendShortcut'])}>
        <option value="enter">Enter</option><option value="ctrl_enter">Ctrl + Enter</option>
      </select></label>
      <label>外观<select value={theme} onChange={(event) => setTheme(event.target.value as ChatPreferences['theme'])}>
        <option value="system">跟随系统</option><option value="light">浅色</option><option value="dark">深色</option>
      </select></label>
      <button type="submit" className="text-button" disabled={busy}>保存偏好</button>
    </form>}
    <div className="preset-list">
      <label>助手预设<select value={preset?.id || ''} onChange={(event) => setPreset(presets.find((item) => item.id === event.target.value) ?? null)}>
        <option value="">选择要编辑的预设</option>
        {presets.filter((item) => !item.builtin).map((item) => <option key={item.id} value={item.id}>{item.name}</option>)}
      </select></label>
      <button type="button" className="text-button" disabled={busy} onClick={() => setPreset({ id: '', version: 0, name: '', systemPrompt: '', defaultModelId: null, params: {}, builtin: false })}>新建助手</button>
    </div>
    {preset && <form className="context-settings-form" onSubmit={savePreset}>
      <label>助手名称<input value={preset.name} required maxLength={100} onChange={(event) => setPreset({ ...preset, name: event.target.value })} /></label>
      <label className="preset-prompt">系统指令<textarea value={preset.systemPrompt} rows={3} onChange={(event) => setPreset({ ...preset, systemPrompt: event.target.value })} /></label>
      <label>默认模型<select value={preset.defaultModelId ?? ''} onChange={(event) => setPreset({ ...preset, defaultModelId: event.target.value || null })}>
        <option value="">沿用会话模型</option>
        {preset.defaultModelId && !models.some((model) => model.id === preset.defaultModelId) && <option value={preset.defaultModelId}>模型当前不可用</option>}
        {models.map((model) => <option key={model.id} value={model.id}>{model.displayName}</option>)}
      </select></label>
      <label>输出 token 上限<input type="number" min={1} max={65536} placeholder="留空使用协议默认" value={preset.params.maxOutputTokens ?? ''} onChange={(event) => setPreset({ ...preset, params: { ...preset.params, maxOutputTokens: event.target.value ? event.target.valueAsNumber : undefined } })} /></label>
      <label>温度（Ollama / Gemini）<input type="number" min={0} max={2} step={0.01} value={preset.params.temperature ?? ''} onChange={(event) => setPreset({ ...preset, params: { ...preset.params, temperature: event.target.value ? event.target.valueAsNumber : undefined } })} /></label>
      <button type="submit" className="text-button" disabled={busy}>保存助手</button>
      {preset.id && <button type="button" className="text-button" disabled={busy} onClick={() => {
        if (!window.confirm(`删除预设「${preset.name}」？`)) return;
        void update(async () => {
          await api(`/api/v1/presets/${preset.id}`, epoch, { method: 'DELETE', body: JSON.stringify({ expectedVersion: preset.version }) });
          setPreset(null);
        });
      }}>删除助手</button>}
    </form>}
  </section>;
}
