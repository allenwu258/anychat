import { FormEvent, useCallback, useEffect, useMemo, useState } from 'react';
import { api } from '../runs/api';

export type ProviderProtocol = {
  id: string;
  name: string;
  defaultBaseUrl: string;
  defaultConnectionKind: 'local' | 'remote';
  authKind: string;
};

export type ProviderPreset = {
  id: string;
  version: number;
  name: string;
  protocol: string;
  baseUrl: string;
  connectionKind: 'local' | 'remote';
  authKind: string;
  models: string[];
};

export type ProviderRecord = {
  id: string;
  presetId: string | null;
  name: string;
  protocol: string;
  baseUrl: string;
  connectionKind: 'local' | 'remote';
  authKind: string;
  credentialStatus: 'not_required' | 'configured' | 'session_only' | 'missing';
  enabled: boolean;
  version: number;
  executionRevision: number;
  remoteConfirmed: boolean;
  compatOptions: Record<string, unknown>;
  lastCheck: { status: string; checkedAt: number; message: string } | null;
};

export type ModelRecord = {
  id: string;
  providerId: string;
  upstreamId: string;
  displayName: string;
  alias: string | null;
  source: string;
  catalogPresence: string;
  routingState: string;
  chatMode: string;
  capabilities: Record<string, unknown>;
  enabled: boolean;
  version: number;
  routeRevision: number;
};

type ProviderSettingsValue = {
  remoteEnabled: boolean;
  defaultModelId: string | null;
};

type Candidate = {
  upstreamId: string;
  displayName: string;
  capabilities: Record<string, unknown>;
};

type Props = {
  epoch: string;
  onClose: () => void;
  onDefaultModelChanged: (modelId: string | null) => void;
};

const initialDraft = {
  name: '',
  protocol: 'openai_chat_completions',
  baseUrl: 'https://api.openai.com/v1',
  connectionKind: 'remote' as 'local' | 'remote',
  authKind: 'bearer',
  maxTokensField: 'max_completion_tokens',
  reasoningEffort: '',
  reasoningMode: '',
  reasoningBudget: '1024',
  secret: '',
};

const reasoningModes: Record<string, { value: string; label: string }[]> = {
  openai_chat_completions: [{ value: 'leading_think_tag', label: '解析开头的 <think> 标签' }],
  openai_responses: [{ value: 'summary', label: '请求思考摘要' }],
  anthropic_messages: [{ value: 'adaptive', label: '自适应思考' }, { value: 'budget', label: '指定思考预算' }],
  gemini_generate_content: [{ value: 'include_thoughts', label: '请求思考摘要' }],
  ollama_chat: [{ value: 'think', label: '开启思考' }],
};

const reasoningEfforts = ['none', 'minimal', 'low', 'medium', 'high', 'xhigh'];

function compatibilityOptions(draft: typeof initialDraft, saved: Record<string, unknown> = {}) {
  const mode = draft.reasoningMode;
  const reasoning = mode === 'leading_think_tag' ? { decode: mode }
    : mode ? { request: mode, ...(mode === 'budget' ? { budgetTokens: Number(draft.reasoningBudget) } : {}) }
      : undefined;
  if (draft.protocol !== 'openai_chat_completions') return reasoning ? { reasoning } : {};
  return {
    ...(reasoning ? { reasoning } : {}),
    ...(saved.includeUsage !== undefined ? { includeUsage: saved.includeUsage } : {}),
    ...(draft.maxTokensField !== initialDraft.maxTokensField || 'maxTokensField' in saved ? { maxTokensField: draft.maxTokensField } : {}),
    ...(draft.reasoningEffort ? { reasoningEffort: draft.reasoningEffort } : {}),
  };
}

export default function ProviderSettingsPage({ epoch, onClose, onDefaultModelChanged }: Props) {
  const [protocols, setProtocols] = useState<ProviderProtocol[]>([]);
  const [presets, setPresets] = useState<ProviderPreset[]>([]);
  const [providers, setProviders] = useState<ProviderRecord[]>([]);
  const [models, setModels] = useState<ModelRecord[]>([]);
  const [candidates, setCandidates] = useState<Candidate[]>([]);
  const [settings, setSettings] = useState<ProviderSettingsValue>({ remoteEnabled: false, defaultModelId: null });
  const [selectedProviderId, setSelectedProviderId] = useState<string | null>(null);
  const [draft, setDraft] = useState(initialDraft);
  const [upstreamId, setUpstreamId] = useState('');
  const [displayName, setDisplayName] = useState('');
  const [editingProvider, setEditingProvider] = useState(false);
  const [providerEnabled, setProviderEnabled] = useState(true);
  const [selectedPresetId, setSelectedPresetId] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  const selectedProvider = providers.find((provider) => provider.id === selectedProviderId) ?? null;
  const canProbe = selectedProvider?.enabled && (selectedProvider.connectionKind === 'local'
    || (settings.remoteEnabled && selectedProvider.remoteConfirmed));
  const supportsKeyless = draft.connectionKind === 'local'
    && ['openai_chat_completions', 'openai_responses'].includes(draft.protocol);
  const currentModels = useMemo(
    () => models.filter((model) => model.providerId === selectedProviderId),
    [models, selectedProviderId],
  );

  const protocolFields = <>
    {draft.protocol === 'anthropic_messages' && <label>鉴权方式<select value={draft.authKind} onChange={(event) => setDraft((current) => ({ ...current, authKind: event.target.value, secret: '' }))}><option value="bearer">Bearer</option><option value="anthropic_api_key">X-API-Key（兼容）</option></select></label>}
    {supportsKeyless && <label>鉴权方式<select value={draft.authKind} onChange={(event) => setDraft((current) => ({ ...current, authKind: event.target.value, secret: '' }))}><option value="bearer">Bearer</option><option value="none">无鉴权</option></select></label>}
    {draft.protocol === 'openai_chat_completions' && <label>输出上限字段<select value={draft.maxTokensField} onChange={(event) => setDraft((current) => ({ ...current, maxTokensField: event.target.value }))}><option value="max_completion_tokens">max_completion_tokens</option><option value="max_tokens">max_tokens（兼容）</option></select></label>}
    {draft.protocol === 'openai_chat_completions' && <label>推理强度
      <select value={draft.reasoningEffort} onChange={(event) => setDraft((current) => ({ ...current, reasoningEffort: event.target.value }))}>
        <option value="">上游默认</option>
        {reasoningEfforts.map((effort) => <option key={effort} value={effort}>{effort}</option>)}
      </select>
    </label>}
    {reasoningModes[draft.protocol] && <label>思考模式
      <select value={draft.reasoningMode} onChange={(event) => setDraft((current) => ({
        ...current, reasoningMode: event.target.value,
      }))}>
        <option value="">上游默认</option>
        {reasoningModes[draft.protocol].map(({ value, label }) => <option key={value} value={value}>{label}</option>)}
      </select>
    </label>}
    {draft.reasoningMode === 'budget' && <label>思考预算（token）
      <input type="number" required min={1024} max={65535} step={1} value={draft.reasoningBudget}
        onChange={(event) => setDraft((current) => ({ ...current, reasoningBudget: event.target.value }))} />
    </label>}
  </>;
  const connectionField = (
    <label>连接类型
      <select value={draft.connectionKind} onChange={(event) => changeConnection(event.target.value as typeof draft.connectionKind)}>
        {draft.protocol !== 'ollama_chat' && <option value="remote">远程 HTTPS</option>}
        <option value="local">本机 / 局域网 HTTP</option>
      </select>
    </label>
  );
  const addressHelp = draft.connectionKind === 'local'
    ? '使用回环或私有 IP，填写完整 API 根地址，例如 http://192.168.1.20:8080/v1。'
    : '地址需包含 API 版本和网关前缀，例如 https://gateway.example/v1。';

  const reload = useCallback(async () => {
    const [loadedProtocols, loadedPresets, loadedProviders, loadedSettings] = await Promise.all([
      api<ProviderProtocol[]>('/api/v1/provider-protocols', epoch),
      api<ProviderPreset[]>('/api/v1/provider-presets', epoch),
      api<ProviderRecord[]>('/api/v1/providers', epoch),
      api<ProviderSettingsValue>('/api/v1/provider-settings', epoch),
    ]);
    const loadedModels = await Promise.all(
      loadedProviders.map((provider) => api<ModelRecord[]>(`/api/v1/providers/${provider.id}/models`, epoch)),
    );
    setProtocols(loadedProtocols);
    setPresets(loadedPresets);
    setProviders(loadedProviders);
    setModels(loadedModels.flat());
    setSettings(loadedSettings);
    setSelectedProviderId((current) => current && loadedProviders.some((provider) => provider.id === current)
      ? current
      : loadedProviders[0]?.id ?? null);
  }, [epoch]);

  useEffect(() => {
    void reload().catch((loadError) => setError(loadError instanceof Error ? loadError.message : '无法加载 Provider 配置。'));
  }, [reload]);

  function changeProtocol(protocolId: string) {
    const protocol = protocols.find((item) => item.id === protocolId);
    if (!protocol) return;
    setDraft((current) => ({
      ...current,
      protocol: protocol.id,
      baseUrl: protocol.defaultBaseUrl,
      connectionKind: protocol.defaultConnectionKind,
      authKind: protocol.authKind,
      secret: '',
      maxTokensField: initialDraft.maxTokensField,
      reasoningEffort: initialDraft.reasoningEffort,
      reasoningMode: initialDraft.reasoningMode,
      reasoningBudget: initialDraft.reasoningBudget,
    }));
    setSelectedPresetId('');
  }

  function changeConnection(connectionKind: typeof draft.connectionKind) {
    setDraft((current) => ({
      ...current,
      connectionKind,
      authKind: connectionKind === 'remote' && current.authKind === 'none' ? 'bearer' : current.authKind,
      secret: '',
    }));
  }

  function applyPreset(presetId: string) {
    const preset = presets.find((item) => item.id === presetId);
    if (!preset) {
      setSelectedPresetId('');
      setDraft(initialDraft);
      return;
    }
    setSelectedPresetId(preset.id);
    setDraft({
      ...initialDraft,
      name: preset.name,
      protocol: preset.protocol,
      reasoningMode: initialDraft.reasoningMode,
      reasoningBudget: initialDraft.reasoningBudget,
      baseUrl: preset.baseUrl,
      connectionKind: preset.connectionKind,
      authKind: preset.authKind,
    });
  }

  async function createProvider(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!draft.name.trim()) return;
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      let provider = await api<ProviderRecord>('/api/v1/providers', epoch, {
        method: 'POST',
        body: JSON.stringify({
          name: draft.name.trim(),
          presetId: selectedPresetId || null,
          presetVersion: selectedPresetId ? presets.find((preset) => preset.id === selectedPresetId)?.version : null,
          protocol: draft.protocol,
          baseUrl: draft.baseUrl.trim(),
          connectionKind: draft.connectionKind,
          authKind: draft.authKind,
          compatOptions: compatibilityOptions(draft, { maxTokensField: draft.maxTokensField }),
          enabled: true,
        }),
      });
      if (draft.authKind !== 'none' && draft.secret) {
        provider = await api<ProviderRecord>(`/api/v1/providers/${provider.id}/credential`, epoch, {
          method: 'PUT',
          body: JSON.stringify({ expectedVersion: provider.version, secret: draft.secret }),
        });
      }
      const selectedPreset = presets.find((preset) => preset.id === selectedPresetId);
      for (const modelId of selectedPreset?.models ?? []) {
        await api<ModelRecord>(`/api/v1/providers/${provider.id}/models`, epoch, {
          method: 'POST',
          body: JSON.stringify({ expectedProviderVersion: provider.version, upstreamId: modelId, displayName: modelId }),
        });
      }
      setDraft(initialDraft);
      setSelectedPresetId('');
      await reload();
      setSelectedProviderId(provider.id);
      setNotice('Provider 已保存。选择远程连接时，请先启用远程访问并确认目标地址。');
    } catch (saveError) {
      setError(saveError instanceof Error ? saveError.message : '保存 Provider 失败。');
      await reload().catch(() => undefined);
    } finally {
      setBusy(false);
    }
  }

  function beginEditProvider() {
    if (!selectedProvider) return;
    const reasoning = selectedProvider.compatOptions.reasoning as {
      decode?: string; request?: string; budgetTokens?: number;
    } | undefined;
    setDraft({
      name: selectedProvider.name,
      protocol: selectedProvider.protocol,
      baseUrl: selectedProvider.baseUrl,
      connectionKind: selectedProvider.connectionKind,
      authKind: selectedProvider.authKind,
      secret: '',
      maxTokensField: selectedProvider.compatOptions.maxTokensField === 'max_tokens' ? 'max_tokens' : initialDraft.maxTokensField,
      reasoningMode: reasoning?.decode ?? reasoning?.request ?? initialDraft.reasoningMode,
      reasoningBudget: String(reasoning?.budgetTokens ?? initialDraft.reasoningBudget),
      reasoningEffort: typeof selectedProvider.compatOptions.reasoningEffort === 'string' ? selectedProvider.compatOptions.reasoningEffort : initialDraft.reasoningEffort,
    });
    setEditingProvider(true);
    setProviderEnabled(selectedProvider.enabled);
    setError(null);
  }

  async function saveProviderChanges(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!selectedProvider) return;
    setBusy(true);
    setError(null);
    try {
      let provider = await api<ProviderRecord>(`/api/v1/providers/${selectedProvider.id}`, epoch, {
        method: 'PATCH',
        body: JSON.stringify({
          expectedVersion: selectedProvider.version,
          name: draft.name.trim(),
          protocol: draft.protocol,
          baseUrl: draft.baseUrl.trim(),
          connectionKind: draft.connectionKind,
          authKind: draft.authKind,
          compatOptions: compatibilityOptions(draft, selectedProvider.compatOptions),
          enabled: providerEnabled,
        }),
      });
      if (draft.authKind !== 'none' && draft.secret) {
        provider = await api<ProviderRecord>(`/api/v1/providers/${provider.id}/credential`, epoch, {
          method: 'PUT',
          body: JSON.stringify({ expectedVersion: provider.version, secret: draft.secret }),
        });
      }
      setEditingProvider(false);
      setDraft((current) => ({ ...current, secret: '' }));
      await reload();
      setNotice('Provider 配置已更新。');
    } catch (saveError) {
      setError(saveError instanceof Error ? saveError.message : '更新 Provider 失败。');
      await reload().catch(() => undefined);
    } finally {
      setBusy(false);
    }
  }

  async function removeProvider() {
    if (!selectedProvider || !window.confirm(`归档 Provider“${selectedProvider.name}”及其模型路由？`)) return;
    setBusy(true);
    setError(null);
    try {
      await api<void>(`/api/v1/providers/${selectedProvider.id}`, epoch, {
        method: 'DELETE',
        body: JSON.stringify({ expectedVersion: selectedProvider.version }),
      });
      setEditingProvider(false);
      await reload();
      setNotice('Provider 已归档。');
    } catch (deleteError) {
      setError(deleteError instanceof Error ? deleteError.message : '归档 Provider 失败。');
    } finally {
      setBusy(false);
    }
  }

  async function saveCredential(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!selectedProvider || !draft.secret) return;
    setBusy(true);
    setError(null);
    try {
      await api<ProviderRecord>(`/api/v1/providers/${selectedProvider.id}/credential`, epoch, {
        method: 'PUT',
        body: JSON.stringify({ expectedVersion: selectedProvider.version, secret: draft.secret }),
      });
      setDraft((current) => ({ ...current, secret: '' }));
      await reload();
      setNotice('凭据已轮换。远程 Provider 需要重新确认目标地址。');
    } catch (saveError) {
      setError(saveError instanceof Error ? saveError.message : '保存凭据失败。');
    } finally {
      setBusy(false);
    }
  }

  async function addModel(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!selectedProvider || !upstreamId.trim()) return;
    setBusy(true);
    setError(null);
    try {
      await api<ModelRecord>(`/api/v1/providers/${selectedProvider.id}/models`, epoch, {
        method: 'POST',
        body: JSON.stringify({ expectedProviderVersion: selectedProvider.version, upstreamId: upstreamId.trim(), displayName: displayName.trim() || upstreamId.trim() }),
      });
      setUpstreamId('');
      setDisplayName('');
      await reload();
      setNotice('模型路由已添加，可以将其设为默认模型。');
    } catch (modelError) {
      setError(modelError instanceof Error ? modelError.message : '添加模型失败。');
    } finally {
      setBusy(false);
    }
  }

  async function clearCredential() {
    if (!selectedProvider || !window.confirm(`清除“${selectedProvider.name}”的凭据？`)) return;
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      await api<ProviderRecord>(`/api/v1/providers/${selectedProvider.id}/credential`, epoch, {
        method: 'DELETE', body: JSON.stringify({ expectedVersion: selectedProvider.version }),
      });
      setDraft((current) => ({ ...current, secret: '' }));
      await reload();
      setNotice('凭据已清除。');
    } catch (clearError) {
      setError(clearError instanceof Error ? clearError.message : '清除凭据失败。');
    } finally {
      setBusy(false);
    }
  }

  async function archiveModel(model: ModelRecord) {
    if (!window.confirm(`归档模型“${model.alias ?? model.displayName}”？`)) return;
    setBusy(true);
    setError(null);
    try {
      await api<void>(`/api/v1/models/${model.id}`, epoch, {
        method: 'DELETE', body: JSON.stringify({ expectedVersion: model.version }),
      });
      await reload();
      setNotice('模型已归档。');
    } catch (archiveError) {
      setError(archiveError instanceof Error ? archiveError.message : '归档模型失败。');
    } finally {
      setBusy(false);
    }
  }

  function selectProvider(id: string | null) {
    setSelectedProviderId(id);
    setEditingProvider(false);
    setDraft(initialDraft);
    setSelectedPresetId('');
    setCandidates([]);
    setUpstreamId('');
    setDisplayName('');
    setError(null);
    setNotice(null);
  }

  async function updateModel(model: ModelRecord, enabled: boolean) {
    setBusy(true);
    setError(null);
    try {
      await api<ModelRecord>(`/api/v1/models/${model.id}`, epoch, {
        method: 'PATCH',
        body: JSON.stringify({ expectedVersion: model.version, alias: model.alias, enabled, chatMode: model.chatMode === 'unsupported' ? 'manual_unverified' : model.chatMode }),
      });
      await reload();
    } catch (modelError) {
      setError(modelError instanceof Error ? modelError.message : '更新模型失败。');
    } finally {
      setBusy(false);
    }
  }

  async function refreshModels() {
    if (!selectedProvider) return;
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      const result = await api<{ candidates: Candidate[] }>(`/api/v1/providers/${selectedProvider.id}/models/refresh`, epoch, {
        method: 'POST',
        body: JSON.stringify({}),
      });
      setCandidates(result.candidates.filter((candidate) => !currentModels.some((model) => model.upstreamId === candidate.upstreamId)));
      await reload();
      setNotice(`已刷新模型目录，共发现 ${result.candidates.length} 个候选模型。`);
    } catch (refreshError) {
      setError(refreshError instanceof Error ? refreshError.message : '刷新模型目录失败。');
    } finally {
      setBusy(false);
    }
  }

  async function addCandidate(candidate: Candidate) {
    if (!selectedProvider) return;
    setBusy(true);
    try {
      await api<ModelRecord>(`/api/v1/providers/${selectedProvider.id}/models`, epoch, {
        method: 'POST',
        body: JSON.stringify({ expectedProviderVersion: selectedProvider.version, upstreamId: candidate.upstreamId, displayName: candidate.displayName }),
      });
      setCandidates((current) => current.filter((item) => item.upstreamId !== candidate.upstreamId));
      await reload();
    } catch (modelError) {
      setError(modelError instanceof Error ? modelError.message : '添加模型失败。');
    } finally {
      setBusy(false);
    }
  }

  async function runConnectionTest() {
    if (!selectedProvider) return;
    setBusy(true);
    setError(null);
    try {
      const result = await api<{ status: string; message: string }>(`/api/v1/providers/${selectedProvider.id}/test`, epoch, {
        method: 'POST', body: JSON.stringify({}),
      });
      setNotice(result.message);
      await reload();
    } catch (probeError) {
      setError(probeError instanceof Error ? probeError.message : '连接探针失败。');
    } finally {
      setBusy(false);
    }
  }

  async function confirmRemote() {
    if (!selectedProvider) return;
    setBusy(true);
    setError(null);
    try {
      await api<ProviderRecord>(`/api/v1/providers/${selectedProvider.id}/confirm-remote`, epoch, {
        method: 'POST',
        body: JSON.stringify({ expectedExecutionRevision: selectedProvider.executionRevision }),
      });
      await reload();
      setNotice('已确认此远程目标。之后对此 Provider 的探针和推理请求将连接该地址。');
    } catch (confirmError) {
      setError(confirmError instanceof Error ? confirmError.message : '确认远程目标失败。');
    } finally {
      setBusy(false);
    }
  }

  async function changeRemoteAccess(enabled: boolean) {
    setBusy(true);
    setError(null);
    try {
      await api<void>('/api/v1/provider-settings/remote', epoch, {
        method: 'PUT', body: JSON.stringify({ enabled }),
      });
      setSettings((current) => ({ ...current, remoteEnabled: enabled }));
      await reload();
    } catch (settingsError) {
      setError(settingsError instanceof Error ? settingsError.message : '更新远程访问设置失败。');
    } finally {
      setBusy(false);
    }
  }

  async function setDefault(modelId: string | null) {
    setBusy(true);
    setError(null);
    try {
      await api<void>('/api/v1/provider-settings/default-model', epoch, {
        method: 'PUT', body: JSON.stringify({ modelId }),
      });
      setSettings((current) => ({ ...current, defaultModelId: modelId }));
      onDefaultModelChanged(modelId);
      setNotice('默认模型已更新。');
    } catch (settingsError) {
      setError(settingsError instanceof Error ? settingsError.message : '更新默认模型失败。');
    } finally {
      setBusy(false);
    }
  }

  async function testModel(model: ModelRecord) {
    setBusy(true);
    setError(null);
    try {
      const result = await api<{ message: string }>(`/api/v1/models/${model.id}/test`, epoch, {
        method: 'POST', body: JSON.stringify({}),
      });
      setNotice(result.message);
      await reload();
    } catch (probeError) {
      setError(probeError instanceof Error ? probeError.message : '模型生成探针失败。');
    } finally {
      setBusy(false);
    }
  }

  return (
    <main className="provider-settings-shell">
      <header className="provider-settings-header">
        <div className="sidebar-brand">
          <div className="brand-mark" aria-hidden="true">A</div>
          <div><strong>AnyChat</strong><span>Provider 与模型</span></div>
        </div>
        <button className="settings-close-button" onClick={onClose}>返回对话</button>
      </header>

      <div className="provider-settings-layout">
        <aside className="provider-nav">
          <div className="provider-nav-heading"><span className="header-kicker">连接</span><h1>Provider</h1></div>
          {providers.map((provider) => (
            <button key={provider.id} className={`provider-nav-item ${provider.id === selectedProviderId ? 'selected' : ''}`} disabled={busy} onClick={() => selectProvider(provider.id)}>
              <span className="provider-nav-dot" />
              <span><strong>{provider.name}</strong><small>{provider.protocol.replaceAll('_', ' ')}</small></span>
            </button>
          ))}
          <button className="provider-add-button" disabled={busy} onClick={() => selectProvider(null)}><span>＋</span> 添加 Provider</button>
          <div className="remote-access-card">
            <div><strong>远程连接</strong><span>默认关闭</span></div>
            <label className="toggle-control">
              <input type="checkbox" checked={settings.remoteEnabled} disabled={busy} onChange={(event) => void changeRemoteAccess(event.target.checked)} />
              <span aria-hidden="true" />
              <span className="visually-hidden">启用远程连接</span>
            </label>
          </div>
        </aside>

        <section className="provider-settings-content">
          {error && <div className="provider-alert error" role="alert">{error}</div>}
          {notice && <div className="provider-alert" role="status">{notice}</div>}

          {selectedProvider ? (
            <>
              <div className="provider-detail-heading">
                <div><span className="header-kicker">配置详情</span><h2>{selectedProvider.name}</h2><p>{selectedProvider.baseUrl}</p></div>
                <div className="provider-heading-actions"><span className={`provider-state-badge ${selectedProvider.enabled ? 'enabled' : ''}`}>{selectedProvider.enabled ? '已启用' : '已停用'}</span><button className="text-button" disabled={busy} onClick={beginEditProvider}>编辑配置</button><button className="text-button danger-text-button" disabled={busy} onClick={() => void removeProvider()}>归档</button></div>
              </div>

              {editingProvider && <section className="provider-card provider-edit-card"><div className="provider-card-title"><div><h3>编辑 Provider</h3><p>修改目标会使已有模型路由需要复核</p></div></div><form className="provider-create-form" onSubmit={(event) => void saveProviderChanges(event)}>
                <label>显示名称<input value={draft.name} onChange={(event) => setDraft((current) => ({ ...current, name: event.target.value }))} required /></label>
                <label>协议<select value={draft.protocol} onChange={(event) => changeProtocol(event.target.value)}>{protocols.map((protocol) => <option value={protocol.id} key={protocol.id}>{protocol.name}</option>)}</select></label>
                {connectionField}
                <label>API 根地址<input value={draft.baseUrl} onChange={(event) => setDraft((current) => ({ ...current, baseUrl: event.target.value }))} spellCheck={false} required /></label>
                {protocolFields}
                <p className="field-help">{addressHelp}</p>
                <label className="provider-enabled-field"><span>启用 Provider</span><input type="checkbox" checked={providerEnabled} onChange={(event) => setProviderEnabled(event.target.checked)} /></label>
                {draft.authKind !== 'none' && <label>轮换 API 凭据<input type="password" autoComplete="new-password" value={draft.secret} onChange={(event) => setDraft((current) => ({ ...current, secret: event.target.value }))} placeholder="留空以保留当前凭据" /></label>}
                <div className="provider-create-actions"><button className="secondary-button" type="button" onClick={() => setEditingProvider(false)}>取消</button><button className="primary-button" disabled={busy || !draft.name.trim()}>保存更改</button></div>
              </form></section>}

              <section className="provider-card">
                <div className="provider-card-title"><div><h3>连接与凭据</h3><p>{selectedProvider.protocol.replaceAll('_', ' ')}</p></div><span className={`credential-state credential-${selectedProvider.credentialStatus}`}>{credentialLabel(selectedProvider.credentialStatus)}</span></div>
                {selectedProvider.connectionKind === 'remote' && (
                  <div className="remote-confirmation-row">
                    <div><strong>{selectedProvider.remoteConfirmed ? '目标已确认' : '需要确认远程目标'}</strong><p>请求将发送至 {selectedProvider.baseUrl}</p></div>
                    {!selectedProvider.remoteConfirmed && <button className="primary-small-button" disabled={!settings.remoteEnabled || busy} onClick={() => void confirmRemote()}>确认地址</button>}
                  </div>
                )}
                {selectedProvider.authKind !== 'none' && !editingProvider && <form className="credential-form" onSubmit={(event) => void saveCredential(event)}>
                  <label>API 凭据
                    <input type="password" autoComplete="new-password" value={draft.secret} onChange={(event) => setDraft((current) => ({ ...current, secret: event.target.value }))} placeholder={selectedProvider.credentialStatus === 'missing' ? '尚未配置凭据' : '输入新凭据以轮换'} />
                  </label>
                  <button className="secondary-button" type="submit" disabled={busy || !draft.secret}>保存凭据</button>
                  {selectedProvider.credentialStatus !== 'missing' && <button className="text-button danger-text-button" type="button" disabled={busy} onClick={() => void clearCredential()}>清除凭据</button>}
                </form>}
                <div className="provider-actions">
                  <button className="secondary-button" disabled={busy || !canProbe} onClick={() => void runConnectionTest()}>测试连接</button>
                  <button className="secondary-button" disabled={busy || !canProbe || selectedProvider.credentialStatus === 'missing'} onClick={() => void refreshModels()}>刷新模型目录</button>
                  {selectedProvider.lastCheck && <span className="last-check">最近检查 · {selectedProvider.lastCheck.message}</span>}
                </div>
              </section>

              <section className="provider-card">
                <div className="provider-card-title"><div><h3>模型路由</h3><p>仅已添加的模型可以作为默认模型使用</p></div></div>
                <form className="model-add-form" onSubmit={(event) => void addModel(event)}>
                  <label>上游模型 ID<input value={upstreamId} onChange={(event) => setUpstreamId(event.target.value)} placeholder="例如 gpt-4.1-mini" /></label>
                  <label>显示名称<input value={displayName} onChange={(event) => setDisplayName(event.target.value)} placeholder="可选" /></label>
                  <button className="primary-small-button" disabled={busy || !selectedProvider.enabled || !upstreamId.trim()}>添加模型</button>
                </form>
                {currentModels.length === 0 ? <p className="provider-empty-note">还没有添加模型。手工添加或刷新目录后选择候选模型。</p> : (
                  <div className="model-route-list">
                    {currentModels.map((model) => (
                      <article className="model-route-row" key={model.id}>
                        <div className="model-route-info"><strong>{model.alias || model.displayName}</strong><span>{model.upstreamId}</span><small>{model.source} · {model.catalogPresence} · {model.chatMode}</small></div>
                        <div className="model-route-actions">
                          {settings.defaultModelId === model.id ? <button className="text-button" disabled={busy} onClick={() => void setDefault(null)}>清空默认助手模型</button> : <button className="text-button" disabled={busy || !selectedProvider.enabled || !model.enabled || model.routingState !== 'ready' || !['supported', 'manual_unverified'].includes(model.chatMode)} onClick={() => void setDefault(model.id)}>用于默认助手</button>}
                          <button className="text-button" disabled={busy || !canProbe || !model.enabled || model.chatMode === 'unsupported' || selectedProvider.credentialStatus === 'missing'} onClick={() => void testModel(model)}>测试生成</button>
                          <button className="text-button danger-text-button" disabled={busy} onClick={() => void archiveModel(model)}>归档</button>
                          <label className="toggle-control model-toggle"><input type="checkbox" checked={model.enabled} disabled={busy} onChange={(event) => void updateModel(model, event.target.checked)} /><span aria-hidden="true" /><span className="visually-hidden">启用 {model.displayName}</span></label>
                        </div>
                      </article>
                    ))}
                  </div>
                )}
                {candidates.length > 0 && (
                  <div className="candidate-list"><h4>发现的模型</h4>{candidates.map((candidate) => <div className="candidate-row" key={candidate.upstreamId}><span><strong>{candidate.displayName}</strong><small>{candidate.upstreamId}</small></span><button className="text-button" disabled={busy} onClick={() => void addCandidate(candidate)}>添加</button></div>)}</div>
                )}
              </section>
            </>
          ) : (
            <section className="provider-card new-provider-card">
              <span className="header-kicker">新建连接</span><h2>添加 Provider</h2><p>配置协议和 API 根地址，凭据会单独存入系统凭据库。</p>
              <form className="provider-create-form" onSubmit={(event) => void createProvider(event)}>
                <label>服务预设<select value={selectedPresetId} onChange={(event) => applyPreset(event.target.value)}><option value="">自定义 Provider</option>{presets.map((preset) => <option key={preset.id} value={preset.id}>{preset.name}</option>)}</select></label>
                <label>显示名称<input value={draft.name} onChange={(event) => setDraft((current) => ({ ...current, name: event.target.value }))} placeholder="例如 OpenAI 工作区" required /></label>
                <label>协议<select value={draft.protocol} onChange={(event) => changeProtocol(event.target.value)}>{protocols.map((protocol) => <option value={protocol.id} key={protocol.id}>{protocol.name}</option>)}</select></label>
                {connectionField}
                <label>API 根地址<input value={draft.baseUrl} onChange={(event) => setDraft((current) => ({ ...current, baseUrl: event.target.value }))} spellCheck={false} required /></label>
                {protocolFields}
                <p className="field-help">{addressHelp}</p>
                {draft.authKind !== 'none' && <label>API 凭据<input type="password" autoComplete="new-password" value={draft.secret} onChange={(event) => setDraft((current) => ({ ...current, secret: event.target.value }))} placeholder="粘贴 API Key" /></label>}
                <div className="provider-create-actions"><button className="secondary-button" type="button" onClick={onClose}>取消</button><button className="primary-button" disabled={busy || !draft.name.trim()}>{busy ? '保存中…' : '保存 Provider'}</button></div>
              </form>
            </section>
          )}
        </section>
      </div>
    </main>
  );
}

function credentialLabel(status: ProviderRecord['credentialStatus']): string {
  if (status === 'not_required') return '无需凭据';
  if (status === 'configured') return '系统凭据库';
  if (status === 'session_only') return '仅当前进程有效';
  return '未配置';
}
