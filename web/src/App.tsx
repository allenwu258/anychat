import { FormEvent, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  AcceptedRun,
  api,
  ApiError,
  ConversationSummary,
  ConversationTurn,
  isTerminal,
  RunSnapshot,
  watchRun,
  watchWorkspace,
} from './features/runs/api';
import ProviderSettingsPage from './features/providers/ProviderSettings';
import { ContextDetails, ContextSettings } from './features/runs/ContextDetails';
import { AssistantPreset, ChatPreferences, ChatSettings } from './features/runs/ChatSettings';
import { CopyText, MessageMarkdown } from './features/runs/MessageMarkdown';
import { useChatDrafts } from './features/runs/useChatDrafts';

type RuntimeMeta = {
  runtimeMode: 'desktop' | 'service';
  accessScope: 'local_admin' | 'lan_chat';
  workspaceId: string;
  epoch: string;
  dataVersion: number;
};

type BootstrapResponse = {
  sessionToken: string;
};

type SessionState =
  | { status: 'starting' }
  | { status: 'ready'; meta: RuntimeMeta }
  | { status: 'needs-ticket' }
  | { status: 'error'; message: string };

type PendingSend = {
  conversationId: string;
  input: { kind: 'send'; text: string } | { kind: 'regenerate'; turnId: string };
  clientRequestId: string;
  expectedConversationVersion: number;
  modelId: string | null;
  expectedProviderRevision: number | null;
  expectedModelRouteRevision: number | null;
  draftVersion?: number;
};

type ModelRoute = {
  id: string;
  displayName: string;
  providerName: string;
  connectionKind: 'local' | 'remote';
  providerRevision: number;
  modelRouteRevision: number;
  chatMode: 'supported' | 'manual_unverified';
};

const sessionTokenKey = 'anychat.sessionToken';

function App() {
  const [session, setSession] = useState<SessionState>({ status: 'starting' });
  const [conversations, setConversations] = useState<ConversationSummary[]>([]);
  const [selectedConversationId, setSelectedConversationId] = useState<string | null>(null);
  const [turns, setTurns] = useState<ConversationTurn[]>([]);
  const [observedRunId, setObservedRunId] = useState<string | null>(null);
  const [runSnapshot, setRunSnapshot] = useState<RunSnapshot | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [reloadKey, setReloadKey] = useState(0);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [modelRoutes, setModelRoutes] = useState<ModelRoute[]>([]);
  const [chatSettingsOpen, setChatSettingsOpen] = useState(false);
  const [preferences, setPreferences] = useState<ChatPreferences | null>(null);
  const [presentation, setPresentation] = useState<Pick<ChatPreferences, 'theme' | 'sendShortcut'>>({ theme: 'system', sendShortcut: 'enter' });
  const [presets, setPresets] = useState<AssistantPreset[]>([]);
  const [sidebarOpen, setSidebarOpen] = useState(false);
  const [atBottom, setAtBottom] = useState(true);
  const [answerViews, setAnswerViews] = useState<Record<string, string>>({});
  const [detailsRunId, setDetailsRunId] = useState<string | null>(null);
  const [contextSettingsOpen, setContextSettingsOpen] = useState(false);
  const sentTerminalRefresh = useRef<string | null>(null);
  const pendingSends = useRef(new Map<string, PendingSend>());
  const sending = useRef(false);
  const composing = useRef(false);
  const messageScroll = useRef<HTMLDivElement>(null);
  const composer = useRef<HTMLTextAreaElement>(null);
  const followTail = useRef(true);
  const { draft, setText: setMessage, useRemote, overwrite, retry, prepare, accepted: acceptDraft, resume } =
    useChatDrafts(session.status === 'ready' ? session.meta.epoch : '', selectedConversationId, reloadKey);
  const message = draft.text;

  useEffect(() => {
    const controller = new AbortController();

    async function initialize() {
      try {
        const fragment = new URLSearchParams(window.location.hash.slice(1));
        const ticket = fragment.get('ticket');
        if (ticket) {
          window.history.replaceState(null, '', `${window.location.pathname}${window.location.search}`);
          const response = await fetch('/api/v1/bootstrap', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ ticket }),
            signal: controller.signal,
          });
          if (!response.ok) {
            throw new Error('启动票据已使用、过期或与当前地址不匹配，请重新配对。');
          }
          const bootstrap = (await response.json()) as BootstrapResponse;
          window.sessionStorage.setItem(sessionTokenKey, bootstrap.sessionToken);
        }

        const token = window.sessionStorage.getItem(sessionTokenKey);
        if (!token) {
          setSession({ status: 'needs-ticket' });
          return;
        }

        const response = await fetch('/api/v1/meta', {
          headers: { Authorization: `Bearer ${token}` },
          signal: controller.signal,
        });
        if (response.status === 401) {
          window.sessionStorage.removeItem(sessionTokenKey);
          setSession({ status: 'needs-ticket' });
          return;
        }
        if (!response.ok) throw new Error('无法读取本地运行时状态。');
        setSession({ status: 'ready', meta: (await response.json()) as RuntimeMeta });
      } catch (initializeError) {
        if (controller.signal.aborted) return;
        setSession({
          status: 'error',
          message: initializeError instanceof Error ? initializeError.message : '启动授权失败。',
        });
      }
    }

    void initialize();
    return () => controller.abort();
  }, []);

  const refreshConversations = useCallback(async (createWhenEmpty = true) => {
    if (session.status !== 'ready') return;
    const loaded = await api<ConversationSummary[]>('/api/v1/conversations', session.meta.epoch);
    if (loaded.length === 0 && createWhenEmpty) {
      const created = await api<ConversationSummary>('/api/v1/conversations', session.meta.epoch, {
        method: 'POST',
        body: JSON.stringify({}),
      });
      setConversations([created]);
      setSelectedConversationId(created.id);
      return;
    }
    if (loaded.length === 0) {
      setConversations([]);
      setSelectedConversationId(null);
      return;
    }
    setConversations(loaded);
    setSelectedConversationId((current) =>
      current && loaded.some((conversation) => conversation.id === current) ? current : loaded[0].id,
    );
  }, [session]);

  const refreshProviderRoutes = useCallback(async () => {
    if (session.status !== 'ready') return;
    const { models, theme, sendShortcut } = await api<{ models: ModelRoute[] } & Pick<ChatPreferences, 'theme' | 'sendShortcut'>>(
      '/api/v1/chat-options', session.meta.epoch,
    );
    setModelRoutes(models);
    setPresentation({ theme, sendShortcut });
  }, [session]);

  const refreshChatSettings = useCallback(async () => {
    if (session.status !== 'ready' || session.meta.accessScope !== 'local_admin') return;
    const [preferences, presets] = await Promise.all([
      api<ChatPreferences>('/api/v1/settings', session.meta.epoch),
      api<AssistantPreset[]>('/api/v1/presets', session.meta.epoch),
    ]);
    setPreferences(preferences);
    setPresets(presets);
  }, [session]);

  useEffect(() => {
    void refreshChatSettings().catch((cause: unknown) => setError(cause instanceof Error ? cause.message : '无法加载聊天设置。'));
  }, [refreshChatSettings, reloadKey]);

  useEffect(() => {
    const root = document.documentElement;
    const media = window.matchMedia('(prefers-color-scheme: dark)');
    const syncTheme = () => {
      root.dataset.theme = presentation.theme === 'dark' ||
        (presentation.theme === 'system' && media.matches) ? 'dark' : 'light';
    };
    syncTheme();
    media.addEventListener('change', syncTheme);
    return () => { media.removeEventListener('change', syncTheme); delete root.dataset.theme; };
  }, [presentation.theme]);

  useEffect(() => {
    if (session.status !== 'ready') return;
    void refreshProviderRoutes().catch((loadError) => {
      setError(loadError instanceof Error ? loadError.message : '无法加载模型路由。');
    });
  }, [refreshProviderRoutes, reloadKey]);

  useEffect(() => {
    if (session.status !== 'ready') return;
    const controller = new AbortController();
    void watchWorkspace(
      session.meta.epoch,
      controller.signal,
      () => {
        setReloadKey((key) => key + 1);
      },
      () => setSession({ status: 'needs-ticket' }),
    );
    return () => controller.abort();
  }, [session]);

  useEffect(() => {
    if (session.status !== 'ready') return;
    const controller = new AbortController();
    void refreshConversations().catch((loadError) => {
      if (!controller.signal.aborted) {
        setError(loadError instanceof Error ? loadError.message : '无法加载会话。');
      }
    });
    return () => controller.abort();
  }, [session.status, session.status === 'ready' ? session.meta.epoch : '', reloadKey, refreshConversations]);

  const selectedConversation = useMemo(
    () => conversations.find((conversation) => conversation.id === selectedConversationId) ?? null,
    [conversations, selectedConversationId],
  );
  const selectedModelId = selectedConversation?.modelId ?? '';
  const selectedModel = modelRoutes.find((route) => route.id === selectedModelId) ?? null;

  useEffect(() => {
    setTurns([]);
    setObservedRunId(null);
    setRunSnapshot(null);
    setAnswerViews({});
    setDetailsRunId(null);
    setContextSettingsOpen(false);
    setChatSettingsOpen(false);
    setSidebarOpen(false);
    followTail.current = true;
    setAtBottom(true);
  }, [selectedConversationId]);

  useEffect(() => {
    if (session.status !== 'ready' || !selectedConversationId) return;
    const controller = new AbortController();
    void api<ConversationTurn[]>(
      `/api/v1/conversations/${selectedConversationId}/turns`,
      session.meta.epoch,
      { signal: controller.signal },
    )
      .then((loadedTurns) => {
        if (controller.signal.aborted) return;
        setTurns(loadedTurns);
        const active = [...loadedTurns]
          .reverse()
          .flatMap((turn) => turn.runs)
          .find((run) => !isTerminal(run.state));
        if (active) setObservedRunId(active.runId);
      })
      .catch((loadError) => {
        if (!controller.signal.aborted) {
          setError(loadError instanceof Error ? loadError.message : '无法读取对话记录。');
        }
      });
    return () => controller.abort();
  }, [session, selectedConversationId, reloadKey]);

  useEffect(() => {
    if (session.status !== 'ready' || !observedRunId) return;
    const controller = new AbortController();
    void api<RunSnapshot>(`/api/v1/runs/${observedRunId}`, session.meta.epoch)
      .then((snapshot) => {
        if (!controller.signal.aborted) setRunSnapshot((current) =>
          current?.runId === snapshot.runId && current.revision > snapshot.revision ? current : snapshot);
      })
      .catch((loadError) => {
        if (!controller.signal.aborted) {
          setError(loadError instanceof Error ? loadError.message : '无法读取任务状态。');
        }
      });
    void watchRun(
      observedRunId,
      session.meta.epoch,
      controller.signal,
      (snapshot) =>
        setRunSnapshot((current) =>
          current && current.runId === snapshot.runId && current.revision > snapshot.revision
            ? current
            : snapshot,
        ),
      (delta, revision) =>
        setRunSnapshot((current) =>
          current && current.runId === observedRunId && revision === current.revision + 1
            ? { ...current, revision, text: current.text + delta }
            : current,
        ),
      (state, dispatchState, revision) =>
        setRunSnapshot((current) =>
          current && current.runId === observedRunId && revision === current.revision + 1
            ? { ...current, revision, state, dispatchState }
            : current,
        ),
      () => setSession({ status: 'needs-ticket' }),
    );
    return () => controller.abort();
  }, [session, observedRunId]);

  useEffect(() => {
    if (!runSnapshot || !isTerminal(runSnapshot.state)) return;
    if (sentTerminalRefresh.current === runSnapshot.runId) return;
    sentTerminalRefresh.current = runSnapshot.runId;
    setReloadKey((key) => key + 1);
  }, [runSnapshot]);

  useLayoutEffect(() => {
    const viewport = messageScroll.current;
    if (viewport && followTail.current) viewport.scrollTop = viewport.scrollHeight;
  }, [turns, runSnapshot?.revision, settingsOpen]);

  useLayoutEffect(() => {
    const input = composer.current;
    if (!input) return;
    input.style.height = 'auto';
    input.style.height = `${Math.min(input.scrollHeight, 190)}px`;
  }, [message, settingsOpen]);

  async function createConversation() {
    if (session.status !== 'ready') return;
    setError(null);
    try {
      const conversation = await api<ConversationSummary>('/api/v1/conversations', session.meta.epoch, {
        method: 'POST',
        body: JSON.stringify({}),
      });
      setConversations((current) => [conversation, ...current]);
      setSelectedConversationId(conversation.id);
    } catch (createError) {
      setError(createError instanceof Error ? createError.message : '无法创建会话。');
    }
  }

  async function sendMessage(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!composing.current && message.trim()) await submitRun({ kind: 'send', text: message });
  }

  async function submitRun(input: PendingSend['input']) {
    if (session.status !== 'ready' || !selectedConversation || !selectedModel || sending.current || busy || selectedConversation.activeRun
      || (runSnapshot && !isTerminal(runSnapshot.state))) return;
    const conversationId = selectedConversation.id;
    sending.current = true;
    setBusy(true);
    setError(null);
    const modelId = selectedModel?.id ?? null;
    const expectedProviderRevision = selectedModel?.providerRevision ?? null;
    const expectedModelRouteRevision = selectedModel?.modelRouteRevision ?? null;
    const previous = pendingSends.current.get(conversationId);
    const sameInput = previous && JSON.stringify(previous.input) === JSON.stringify(input);
    try {
      const draftVersion = input.kind === 'send' ? await prepare(conversationId, input.text, sameInput ? previous.draftVersion : undefined) : undefined;
      const pending: PendingSend = sameInput ? previous : {
            conversationId,
            input,
            clientRequestId: crypto.randomUUID(),
            expectedConversationVersion: selectedConversation.version,
            modelId,
            expectedProviderRevision,
            expectedModelRouteRevision,
            draftVersion,
          };
      pendingSends.current.set(conversationId, pending);
      let accepted: AcceptedRun;
      try {
        accepted = await api<AcceptedRun>(
          `/api/v1/conversations/${pending.conversationId}/runs`,
          session.meta.epoch,
          {
            method: 'POST',
            body: JSON.stringify({
              ...pending.input,
              clientRequestId: pending.clientRequestId,
              expectedConversationVersion: pending.expectedConversationVersion,
              expectedProviderRevision: pending.expectedProviderRevision,
              expectedModelRouteRevision: pending.expectedModelRouteRevision,
              modelId: pending.modelId,
              draftVersion: pending.draftVersion,
            }),
          },
        );
      } catch (acceptError) {
        const prior = await api<RunSnapshot>(
          `/api/v1/conversations/${pending.conversationId}/runs?clientRequestId=${pending.clientRequestId}`,
          session.meta.epoch,
        ).catch(() => null);
        if (!prior) {
          if (acceptError instanceof ApiError && acceptError.status >= 400 && acceptError.status < 500) {
            pendingSends.current.delete(conversationId);
            if (['PROVIDER_CHANGED', 'MODEL_UNAVAILABLE'].includes(acceptError.code ?? '')) {
              void refreshProviderRoutes().catch(() => undefined);
            }
          }
          throw acceptError;
        }
        accepted = {
          runId: prior.runId,
          turnId: prior.turnId,
          state: prior.state,
          revision: prior.revision,
        };
      }
      pendingSends.current.delete(conversationId);
      if (input.kind === 'send' && pending.draftVersion !== undefined) {
        await acceptDraft(conversationId, input.text, pending.draftVersion);
      }
      followTail.current = true;
      setAtBottom(true);
      setAnswerViews((views) => ({ ...views, [accepted.turnId]: accepted.runId }));
      setDetailsRunId(null);
      setObservedRunId(accepted.runId);
      setReloadKey((key) => key + 1);
    } catch (sendError) {
      setError(sendError instanceof Error ? sendError.message : '无法创建生成任务。');
      setReloadKey((key) => key + 1);
    } finally {
      if (input.kind === 'send') resume(conversationId);
      sending.current = false;
      setBusy(false);
    }
  }

  async function setRoute(update: { modelId: string | null } | { presetId: string | null }) {
    if (session.status !== 'ready' || !selectedConversation || busy) return;
    setBusy(true);
    setError(null);
    try {
      const route = await api<Pick<ConversationSummary, 'id' | 'version' | 'modelId' | 'presetId'>>(
        `/api/v1/conversations/${selectedConversation.id}`, session.meta.epoch, {
          method: 'PATCH',
          body: JSON.stringify({ ...update, expectedVersion: selectedConversation.version }),
        });
      setConversations((current) => current.map((item) => item.id === route.id && item.version <= route.version ? { ...item, ...route } : item));
      setContextSettingsOpen(false);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '无法更新会话模型。');
    } finally {
      setReloadKey((key) => key + 1);
      setBusy(false);
    }
  }

  async function selectAnswer(turnId: string, runId: string) {
    if (session.status !== 'ready' || !selectedConversation || busy) return;
    setBusy(true);
    setError(null);
    try {
      const selection = await api<{ selectedRunId: string; conversationVersion: number }>(
        `/api/v1/turns/${turnId}/selection`, session.meta.epoch, {
          method: 'PATCH',
          body: JSON.stringify({ expectedConversationVersion: selectedConversation.version, selectedRunId: runId }),
        });
      setConversations((current) => current.map((conversation) => conversation.id === selectedConversation.id
        ? { ...conversation, version: Math.max(conversation.version, selection.conversationVersion) }
        : conversation));
      setTurns((current) => current.map((turn) => turn.id === turnId
        ? { ...turn, selectedRunId: selection.selectedRunId } : turn));
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '无法选择回答。');
    } finally {
      setReloadKey((key) => key + 1);
      setBusy(false);
    }
  }

  async function stopRun() {
    if (session.status !== 'ready' || !runSnapshot) return;
    try {
      const stopped = await api<RunSnapshot>(`/api/v1/runs/${runSnapshot.runId}/stop`, session.meta.epoch, {
        method: 'POST',
        body: JSON.stringify({}),
      });
      setRunSnapshot(stopped);
    } catch (stopError) {
      setError(stopError instanceof Error ? stopError.message : '停止任务失败。');
    }
  }

  const statusText =
    session.status === 'starting'
      ? '正在连接本地运行时…'
      : session.status === 'ready'
        ? `${session.meta.runtimeMode} · ${session.meta.accessScope}`
        : session.status === 'needs-ticket'
          ? '等待启动器配对授权'
          : session.message;

  if (session.status !== 'ready') {
    return (
      <main className="startup-shell">
        <section className="startup-card" aria-labelledby="app-title">
          <div className="brand-mark" aria-hidden="true">A</div>
          <p className="eyebrow">LOCAL-FIRST AI WORKSPACE</p>
          <h1 id="app-title">AnyChat</h1>
          <div className={`status status-${session.status}`} role="status" aria-live="polite">
            <span className="status-dot" aria-hidden="true" />
            {statusText}
          </div>
          {session.status === 'error' && <p className="error-message">{session.message}</p>}
        </section>
      </main>
    );
  }

  const isRunning = Boolean(
    (runSnapshot && runSnapshot.conversationId === selectedConversationId && !isTerminal(runSnapshot.state))
    || (selectedConversation?.activeRun && (
      runSnapshot?.runId !== selectedConversation.activeRun.runId || !isTerminal(runSnapshot.state)
    )),
  );

  if (settingsOpen) {
    return (
      <ProviderSettingsPage
        epoch={session.meta.epoch}
        onClose={() => {
          setSettingsOpen(false);
          void refreshProviderRoutes().catch((loadError) => {
            setError(loadError instanceof Error ? loadError.message : '无法加载模型路由。');
          });
        }}
        onDefaultModelChanged={() => setReloadKey((key) => key + 1)}
      />
    );
  }

  return (
    <main className={`chat-shell ${sidebarOpen ? 'sidebar-open' : ''}`}>
      <aside className="sidebar" id="conversation-sidebar" aria-label="会话列表">
        <div className="sidebar-brand">
          <div className="brand-mark" aria-hidden="true">A</div>
          <div>
            <strong>AnyChat</strong>
            <span>本地 AI 工作区</span>
          </div>
        </div>
        <button className="new-chat-button" disabled={busy} onClick={() => void createConversation()}>
          <span aria-hidden="true">＋</span> 新建对话
        </button>
        {session.meta.accessScope === 'local_admin' && <button className="sidebar-settings-button" onClick={() => setSettingsOpen(true)}>
          <span aria-hidden="true">⚙</span> Provider 与模型
        </button>}
        <div className="conversation-list">
          <p className="sidebar-label">最近对话</p>
          {conversations.map((conversation) => (
            <button
              className={`conversation-item ${conversation.id === selectedConversationId ? 'selected' : ''}`}
              key={conversation.id}
              disabled={busy}
              onClick={() => setSelectedConversationId(conversation.id)}
              title={conversation.title}
            >
              <span className="conversation-icon" aria-hidden="true">◌</span>
              <span className="conversation-title">{conversation.title}</span>
              {conversation.activeRun && <span className="conversation-running" aria-label="正在生成" />}
            </button>
          ))}
        </div>
        <div className="workspace-status">
          <span className="status-dot" aria-hidden="true" />
          <span>{statusText}</span>
        </div>
      </aside>

      <section className="conversation-panel" aria-label="对话">
        <header className="conversation-header">
          <button type="button" className="sidebar-toggle secondary-button" aria-expanded={sidebarOpen} aria-controls="conversation-sidebar" onClick={() => setSidebarOpen((open) => !open)}>会话</button>
          <div className="conversation-title-block">
            <h1>{selectedConversation?.title ?? '新对话'}</h1>
          </div>
          <label className="model-route-picker">
            <span className="model-dot" />
            <select aria-label="选择模型" disabled={busy || !selectedConversation} value={selectedModelId} onChange={(event) => void setRoute({ modelId: event.target.value || null })}>
              <option value="">选择模型</option>
              {selectedModelId && !selectedModel && <option value={selectedModelId} disabled>模型当前不可用</option>}
              {modelRoutes.map((model) => <option value={model.id} key={model.id}>{model.displayName} · {model.providerName}</option>)}
            </select>
          </label>
          {session.meta.accessScope === 'local_admin' && selectedConversation && <div className="preset-picker">
            <select aria-label="助手预设" disabled={busy} value={selectedConversation.presetId ?? ''} onChange={(event) => void setRoute({ presetId: event.target.value || null })}>
              <option value="">自定义对话</option>
              {presets.map((preset) => <option key={preset.id} value={preset.id}>{preset.name}</option>)}
            </select>
            {selectedConversation.presetId && <button type="button" className="text-button" disabled={busy} onClick={() => void setRoute({ presetId: selectedConversation.presetId })}>重新应用</button>}
          </div>}
          {session.meta.accessScope === 'local_admin' && selectedConversation && <button className="text-button" aria-expanded={contextSettingsOpen} onClick={() => setContextSettingsOpen((open) => !open)}>对话上下文</button>}
          {session.meta.accessScope === 'local_admin' && <button className="text-button" aria-expanded={chatSettingsOpen} onClick={() => setChatSettingsOpen((open) => !open)}>聊天设置</button>}
          {session.meta.accessScope === 'local_admin' && <button className="header-settings-button" aria-label="Provider 设置" onClick={() => setSettingsOpen(true)}>⚙</button>}
        </header>

        {error && <div className="inline-error" role="alert">{error}</div>}
        {chatSettingsOpen && <ChatSettings epoch={session.meta.epoch} models={modelRoutes} presets={presets} preferences={preferences} onChange={() => setReloadKey((key) => key + 1)} />}
        {contextSettingsOpen && selectedConversation && session.meta.accessScope === 'local_admin' && <ContextSettings
          key={selectedConversation.id}
          conversationId={selectedConversation.id}
          epoch={session.meta.epoch}
          onSaved={(version) => {
            setConversations((current) => current.map((conversation) => conversation.id === selectedConversation.id
              ? { ...conversation, version: Math.max(conversation.version, version) } : conversation));
            setContextSettingsOpen(false);
          }}
        />}

        <div className="message-scroll" ref={messageScroll} aria-label="对话记录" tabIndex={0} onScroll={(event) => {
          const { scrollHeight, scrollTop, clientHeight } = event.currentTarget;
          const atEnd = scrollHeight - scrollTop - clientHeight < 64;
          followTail.current = atEnd;
          setAtBottom(atEnd);
        }}>
          {turns.length === 0 ? (
            <div className="empty-state">
              <div className="empty-orbit" aria-hidden="true"><span>✳</span></div>
              <h2>从一个问题开始</h2>
            </div>
          ) : (
            <div className="message-list">
              {turns.map((turn, index) => {
                const savedRun = turn.runs.find((run) => run.runId === turn.selectedRunId) ?? turn.runs.at(-1);
                const observed = runSnapshot?.turnId === turn.id ? runSnapshot : null;
                const versions = observed && !turn.runs.some((run) => run.runId === observed.runId)
                  ? [...turn.runs, observed] : turn.runs;
                const visibleId = answerViews[turn.id] ?? (!observed || isTerminal(observed.state) ? savedRun?.runId : observed.runId);
                const visibleRun = observed?.runId === visibleId ? observed : versions.find((run) => run.runId === visibleId) ?? savedRun;
                const latest = index === turns.length - 1;
                return (
                  <article className="turn-group" key={turn.id}>
                    <div className="user-message">
                      <div className="message-avatar user-avatar">你</div>
                      <div className="message-content">
                        <span className="message-author">你</span>
                        <p>{turn.userText}</p>
                        <div className="user-message-actions"><CopyText text={turn.userText} /></div>
                      </div>
                    </div>
                    {visibleRun && (
                      <div className="assistant-message">
                        <div className="message-avatar assistant-avatar">✳</div>
                        <div className="message-content">
                          <span className="message-author">{visibleRun.modelName ?? '助手'}</span>
                          {visibleRun.text && <MessageMarkdown text={visibleRun.text} streaming={!isTerminal(visibleRun.state)} />}
                          {!isTerminal(visibleRun.state) && <span className="typing-indicator"><i /><i /><i /></span>}
                          {visibleRun.state === 'stopped' && <span className="run-note">已停止</span>}
                          {visibleRun.state === 'interrupted' && <span className="run-note">应用关闭时任务已中断，已保存的正文已恢复</span>}
                          {visibleRun.state === 'failed' && <span className="run-note">任务失败</span>}
                          {visibleRun.finishReason === 'length' && <span className="run-note">已达到模型输出上限</span>}
                          {(visibleRun.state === 'failed' || visibleRun.state === 'stopped' || visibleRun.state === 'interrupted') &&
                            visibleRun.dispatchState === 'attempted' && <p className="run-note">上游处理和计费状态未知</p>}
                          <div className="answer-actions">
                            {versions.length > 1 && <select aria-label={`第 ${turn.turnNo} 轮回答版本`} value={visibleRun.runId} onChange={(event) => {
                              const id = event.target.value;
                              setAnswerViews((views) => ({ ...views, [turn.id]: id }));
                              setDetailsRunId(null);
                            }}>
                              {versions.map((run) => <option key={run.runId} value={run.runId}>版本 {run.attemptNo}{turn.selectedRunId === run.runId ? '（已选）' : ''}</option>)}
                            </select>}
                            {latest && visibleRun.state === 'succeeded' && turn.selectedRunId !== visibleRun.runId &&
                              <button className="text-button" disabled={busy || isRunning} onClick={() => void selectAnswer(turn.id, visibleRun.runId)}>选为当前回答</button>}
                            {visibleRun.text && isTerminal(visibleRun.state) && <CopyText text={visibleRun.text} />}
                            {latest && <button className="text-button" disabled={busy || isRunning || !selectedModel} onClick={() => void submitRun({ kind: 'regenerate', turnId: turn.id })}>重新生成</button>}
                            {session.meta.accessScope === 'local_admin' && isTerminal(visibleRun.state) &&
                              <button className="text-button" aria-expanded={detailsRunId === visibleRun.runId} onClick={() => setDetailsRunId((id) => id === visibleRun.runId ? null : visibleRun.runId)}>上下文详情</button>}
                          </div>
                          {detailsRunId === visibleRun.runId && <ContextDetails key={visibleRun.runId} runId={visibleRun.runId} epoch={session.meta.epoch} turns={turns} />}
                        </div>
                      </div>
                    )}
                  </article>
                );
              })}
            </div>
          )}
        </div>

        <div className="composer-area">
          {!atBottom && <button type="button" className="stop-button" onClick={() => {
            followTail.current = true;
            setAtBottom(true);
            if (messageScroll.current) messageScroll.current.scrollTop = messageScroll.current.scrollHeight;
          }}>回到最新消息 ↓</button>}
          <p className="visually-hidden" role="status">{isRunning ? '正在生成回答' : runSnapshot && isTerminal(runSnapshot.state) ? '生成任务已结束' : ''}</p>
          {isRunning && (
            <button className="stop-button" disabled={!runSnapshot || isTerminal(runSnapshot.state)} onClick={() => void stopRun()}>
              <span className="stop-square" /> 停止生成
            </button>
          )}
          <form className="composer" onSubmit={(event) => void sendMessage(event)}>
            <textarea
              ref={composer}
              key={selectedConversationId}
              aria-label="发送消息"
              placeholder={selectedModel ? `向${selectedModel.displayName}发送消息…` : '选择模型后发送，输入将保存为草稿'}
              value={message}
              disabled={!draft.saved || sending.current}
              onChange={(event) => setMessage(event.target.value)}
              onCompositionStart={() => { composing.current = true; }}
              onCompositionEnd={() => { composing.current = false; }}
              onKeyDown={(event) => {
                if (event.key !== 'Enter' || event.shiftKey || event.altKey || event.metaKey
                  || composing.current || event.nativeEvent.isComposing || event.nativeEvent.keyCode === 229) return;
                if (event.ctrlKey !== (presentation.sendShortcut === 'ctrl_enter')) return;
                event.preventDefault();
                if (!event.repeat) event.currentTarget.form?.requestSubmit();
              }}
              rows={2}
            />
            <div className="composer-footer">
              <span>{presentation.sendShortcut === 'ctrl_enter' ? 'Ctrl + Enter 发送' : 'Shift + Enter 换行'}</span>
              <button className="send-button" type="submit" disabled={!selectedModel || !draft.saved || !!draft.conflict || !message.trim() || busy || isRunning} aria-label="发送">
                {busy ? <span className="send-spinner" /> : <span aria-hidden="true">↑</span>}
              </button>
            </div>
          </form>
          {draft.conflict ? <div className="draft-notice" role="alert">
            <span>草稿已在另一窗口更新。</span>
            <button type="button" className="text-button" disabled={draft.saving || busy} onClick={useRemote}>使用已保存草稿</button>
            <button type="button" className="text-button" disabled={draft.saving || busy} onClick={overwrite}>用当前输入覆盖</button>
          </div> : draft.error ? <div className="draft-notice" role="alert"><span>{draft.error}</span><button type="button" className="text-button" onClick={retry}>重试</button></div> :
            <p className="composer-caption" role="status">{draft.saving ? '正在保存草稿…' : message && draft.saved?.body === message ? '草稿已保存' : ''}</p>}
          <p className="composer-caption">{selectedModel ? `${selectedModel.connectionKind === 'remote' ? '本轮输入和选中的历史问答将发送至远程 Provider' : '本机 Provider'}${selectedModel.chatMode === 'manual_unverified' ? ' · 模型尚未验证' : ''}` : '选择可用模型后即可发送'}</p>
        </div>
      </section>
    </main>
  );
}

export default App;
