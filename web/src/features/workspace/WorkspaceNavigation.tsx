import { FormEvent, useEffect, useRef, useState } from 'react';
import { api, Assistant, AssistantSummary, ConversationSummary, ModelRoute } from '../runs/api';
import type { AssistantPreset } from '../runs/ChatSettings';

export type Page<T> = { items: T[]; nextCursor: string | null };

export function assistantLabel(assistant: AssistantSummary) {
  return assistant.legacyPath?.length && assistant.legacyPath.length > 1
    ? assistant.legacyPath.slice(0, -1).join(' / ') + ' / ' + assistant.name
    : assistant.name;
}

export function WorkspaceNavigation({ epoch, admin, assistants, active, selected, archived, onArchived,
  models, presets, onAssistantChanged, onConversationChanged }: {
  epoch: string;
  admin: boolean;
  assistants: AssistantSummary[];
  active: AssistantSummary | null;
  selected: ConversationSummary | null;
  archived: boolean;
  models: ModelRoute[];
  presets: AssistantPreset[];
  onArchived: (value: boolean) => void;
  onAssistantChanged: (assistant: AssistantSummary | null) => void;
  onConversationChanged: (value: ConversationSummary | null) => void;
}) {
  const [editor, setEditor] = useState<'create' | Assistant | null>(null);
  const [moving, setMoving] = useState(false);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);

  useEffect(() => { setEditor(null); setMoving(false); setError(''); }, [active?.id, epoch, selected?.id]);

  async function perform(work: () => Promise<void>) {
    setBusy(true);
    setError('');
    try { await work(); }
    catch (cause) { setError(cause instanceof Error ? cause.message : '无法完成操作。'); }
    finally { setBusy(false); }
  }

  async function updateConversation(values: { title: string } | { assistantId: string } | { pinned: boolean } | { archived: boolean }) {
    if (!selected) return;
    const result = await api<ConversationSummary>('/api/v1/conversations/' + selected.id, epoch, {
      method: 'PATCH', body: JSON.stringify({ ...values, expectedVersion: selected.version }),
    });
    setMoving(false);
    onConversationChanged(result);
  }

  return <div className="workspace-navigation">
    <div className="assistant-actions">
      {active && <button className="workspace-action" type="button" onClick={() => onArchived(!archived)}>
        {archived ? '查看未归档会话' : '查看归档'}
      </button>}
      {admin && <button className="workspace-action" type="button" disabled={busy} onClick={() => setEditor('create')}>添加助手</button>}
      {admin && active && <button className="workspace-action" type="button" disabled={busy} onClick={() => void perform(async () => {
        setEditor(await api<Assistant>('/api/v1/assistants/' + active.id, epoch));
      })}>助手设置</button>}
    </div>
    {selected && <div className="assistant-actions">
      <button className="workspace-action" type="button" disabled={busy} onClick={() => {
        const title = window.prompt('会话名称', selected.title)?.trim();
        if (title) void perform(() => updateConversation({ title }));
      }}>重命名</button>
      {admin && <>
        <button className="workspace-action" type="button" disabled={busy} onClick={() => void perform(() => updateConversation({ pinned: !selected.pinned }))}>{selected.pinned ? '取消置顶' : '置顶'}</button>
        <button className="workspace-action" type="button" disabled={busy || !!selected.activeRun} onClick={() => void perform(() => updateConversation({ archived: !selected.archived }))}>{selected.archived ? '取消归档' : '归档'}</button>
        <button className="workspace-action" type="button" disabled={busy || !!selected.activeRun} onClick={() => setMoving(!moving)}>移动会话</button>
        <button className="workspace-action" type="button" disabled={busy || !!selected.activeRun} onClick={() => {
          if (window.confirm('删除此会话及其历史？')) void perform(async () => {
            await api('/api/v1/conversations/' + selected.id + '?expectedVersion=' + selected.version, epoch, { method: 'DELETE' });
            onConversationChanged(null);
          });
        }}>删除会话</button>
      </>}
    </div>}
    {moving && selected && <label>移动到助手
      <select value="" onChange={(event) => {
        const target = assistants.find((assistant) => assistant.id === event.target.value);
        if (!target) return;
        const model = models.find((option) => option.id === target.modelId)?.displayName ?? '未配置或不可用';
        if (window.confirm('移动到「' + assistantLabel(target) + '」？后续聊天模型：' + model)) {
          void perform(() => updateConversation({ assistantId: target.id }));
        }
      }}>
        <option value="">选择助手</option>
        {assistants.filter((assistant) => assistant.id !== selected.assistant.id).map((assistant) =>
          <option key={assistant.id} value={assistant.id}>{assistantLabel(assistant)}</option>)}
      </select>
    </label>}
    {error && <p className="inline-error" role="alert">{error}</p>}
    {editor && <AssistantEditor key={editor === 'create' ? editor : editor.id}
      epoch={epoch} assistant={editor === 'create' ? null : editor} models={models} presets={presets}
      onClose={() => setEditor(null)} onSaved={(assistant) => { setEditor(null); onAssistantChanged(assistant); }} />}
  </div>;
}

function AssistantEditor({ epoch, assistant, models, presets, onClose, onSaved }: {
  epoch: string;
  assistant: Assistant | null;
  models: ModelRoute[];
  presets: AssistantPreset[];
  onClose: () => void;
  onSaved: (assistant: AssistantSummary | null) => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [presetId, setPresetId] = useState('');
  const [name, setName] = useState(assistant?.name ?? '');
  const [systemPrompt, setSystemPrompt] = useState(assistant?.systemPrompt ?? '');
  const [modelId, setModelId] = useState(assistant?.modelId ?? '');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const path = '/api/v1/assistants' + (assistant ? '/' + assistant.id : '');

  useEffect(() => { dialog.current?.showModal(); }, []);

  async function save(event: FormEvent) {
    event.preventDefault();
    if (busy) return;
    setBusy(true);
    setError('');
    try {
      const saved = await api<Assistant>(path, epoch, {
        method: assistant ? 'PATCH' : 'POST',
        body: JSON.stringify(assistant
          ? { name, systemPrompt, expectedVersion: assistant.version }
          : { name, systemPrompt, modelId: modelId || null, presetId: presetId || null }),
      });
      onSaved(saved);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '无法保存助手。');
    } finally { setBusy(false); }
  }

  async function remove() {
    if (!assistant || !window.confirm('删除此助手？')) return;
    setBusy(true);
    setError('');
    try {
      await api(path + '?expectedVersion=' + assistant.version, epoch, { method: 'DELETE' });
      onSaved(null);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '无法删除助手。');
    } finally { setBusy(false); }
  }

  return <dialog ref={dialog} className="workspace-search assistant-editor" aria-labelledby="assistant-editor-title"
    onCancel={(event) => { event.preventDefault(); if (!busy) onClose(); }}>
    <header><h2 id="assistant-editor-title">{assistant ? '助手设置' : '添加助手'}</h2>
      <button type="button" className="secondary-button" disabled={busy} onClick={onClose}>关闭</button></header>
    <form onSubmit={(event) => void save(event)}>
      {!assistant && <label>从预设填写<select value={presetId} onChange={(event) => {
        setPresetId(event.target.value);
        const preset = presets.find((entry) => entry.id === event.target.value);
        if (preset) {
          setName(preset.name);
          setSystemPrompt(preset.systemPrompt);
          setModelId(preset.defaultModelId ?? '');
        }
      }}><option value="">选择预设</option>
        {presets.map((preset) => <option value={preset.id} key={preset.id}>{preset.name}</option>)}
      </select></label>}
      <label>助手名称<input autoFocus required maxLength={100} value={name} onChange={(event) => setName(event.target.value)} /></label>
      {!assistant && <label>默认模型<select value={modelId} onChange={(event) => setModelId(event.target.value)}>
        <option value="">稍后选择</option>
        {modelId && !models.some((model) => model.id === modelId) && <option value={modelId}>预设模型当前不可用</option>}
        {models.map((model) => <option key={model.id} value={model.id}>{model.displayName} · {model.providerName}</option>)}
      </select></label>}
      <label>新会话的系统提示词<textarea rows={6} value={systemPrompt} onChange={(event) => setSystemPrompt(event.target.value)} /></label>
      <button type="submit" className="primary-button" disabled={busy || !name.trim()}>保存助手</button>
      {assistant && !assistant.isDefault && <button type="button" className="secondary-button" disabled={busy} onClick={() => void remove()}>删除助手</button>}
    </form>
    {error && <p className="inline-error" role="alert">{error}</p>}
  </dialog>;
}
