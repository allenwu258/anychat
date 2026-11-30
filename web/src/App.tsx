import { FormEvent, useCallback, useEffect, useMemo, useRef, useState } from 'react';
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
  const [message, setMessage] = useState('');
  const [observedRunId, setObservedRunId] = useState<string | null>(null);
  const [runSnapshot, setRunSnapshot] = useState<RunSnapshot | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [reloadKey, setReloadKey] = useState(0);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [modelRoutes, setModelRoutes] = useState<ModelRoute[]>([]);
  const [selectedModelId, setSelectedModelId] = useState<string>('');
  const [answerViews, setAnswerViews] = useState<Record<string, string>>({});
  const [detailsRunId, setDetailsRunId] = useState<string | null>(null);
  const [contextSettingsOpen, setContextSettingsOpen] = useState(false);
  const sentTerminalRefresh = useRef<string | null>(null);
  const pendingSend = useRef<PendingSend | null>(null);
  const messageEnd = useRef<HTMLDivElement>(null);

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
    const { models, defaultModelId } = await api<{ defaultModelId: string | null; models: ModelRoute[] }>(
      '/api/v1/chat-options', session.meta.epoch,
    );
    setModelRoutes(models);
    setSelectedModelId((current) => {
      if (current && models.some((route) => route.id === current)) return current;
      const defaultRoute = models.find((route) => route.id === defaultModelId);
      return defaultRoute?.id ?? '';
    });
  }, [session]);

  useEffect(() => {
    if (session.status !== 'ready') return;
    void refreshProviderRoutes().catch((loadError) => {
      setError(loadError instanceof Error ? loadError.message : '无法加载模型路由。');
    });
  }, [session.status, session.status === 'ready' ? session.meta.epoch : '', refreshProviderRoutes]);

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
  const selectedModel = modelRoutes.find((route) => route.id === selectedModelId) ?? null;

  useEffect(() => {
    setTurns([]);
    setObservedRunId(null);
    setRunSnapshot(null);
    setAnswerViews({});
    setDetailsRunId(null);
    setContextSettingsOpen(false);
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

  useEffect(() => {
    messageEnd.current?.scrollIntoView({ block: 'end' });
  }, [turns.length, runSnapshot?.revision]);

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
    if (message.trim()) await submitRun({ kind: 'send', text: message.trim() });
  }

  async function submitRun(input: PendingSend['input']) {
    if (session.status !== 'ready' || !selectedConversation || busy || selectedConversation.activeRun
      || (runSnapshot && !isTerminal(runSnapshot.state))) return;
    setBusy(true);
    setError(null);
    const modelId = selectedModel?.id ?? null;
    const expectedProviderRevision = selectedModel?.providerRevision ?? null;
    const expectedModelRouteRevision = selectedModel?.modelRouteRevision ?? null;
    const pending =
      pendingSend.current?.conversationId === selectedConversation.id &&
      JSON.stringify(pendingSend.current.input) === JSON.stringify(input) &&
      pendingSend.current.modelId === modelId &&
      pendingSend.current.expectedProviderRevision === expectedProviderRevision &&
      pendingSend.current.expectedModelRouteRevision === expectedModelRouteRevision
        ? pendingSend.current
        : {
            conversationId: selectedConversation.id,
            input,
            clientRequestId: crypto.randomUUID(),
            expectedConversationVersion: selectedConversation.version,
            modelId,
            expectedProviderRevision,
            expectedModelRouteRevision,
          };
    pendingSend.current = pending;
    try {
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
            pendingSend.current = null;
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
      pendingSend.current = null;
      if (input.kind === 'send') setMessage((current) => current.trim() === input.text ? '' : current);
      setAnswerViews((views) => ({ ...views, [accepted.turnId]: accepted.runId }));
      setDetailsRunId(null);
      setObservedRunId(accepted.runId);
      setReloadKey((key) => key + 1);
    } catch (sendError) {
      setError(sendError instanceof Error ? sendError.message : '无法创建生成任务。');
      setReloadKey((key) => key + 1);
    } finally {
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
        onDefaultModelChanged={(modelId) => setSelectedModelId(modelId ?? '')}
      />
    );
  }

  return (
    <main className="chat-shell">
      <aside className="sidebar" aria-label="会话列表">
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
          <div>
            <span className="header-kicker">ANYCHAT WORKSPACE</span>
            <h1>{selectedConversation?.title ?? '新对话'}</h1>
          </div>
          <select
            className="conversation-switcher"
            aria-label="切换对话"
            value={selectedConversationId ?? ''}
            disabled={busy}
            onChange={(event) => setSelectedConversationId(event.target.value)}
          >
            {conversations.map((conversation) => (
              <option key={conversation.id} value={conversation.id}>{conversation.title}</option>
            ))}
          </select>
          <label className="model-route-picker">
            <span className="model-dot" />
            <select aria-label="选择模型" value={selectedModelId} onChange={(event) => setSelectedModelId(event.target.value)}>
              {!selectedModel && <option value="">模拟助手</option>}
              {modelRoutes.map((model) => <option value={model.id} key={model.id}>{model.displayName} · {model.providerName}</option>)}
            </select>
          </label>
          {session.meta.accessScope === 'local_admin' && selectedConversation && <button className="text-button" aria-expanded={contextSettingsOpen} onClick={() => setContextSettingsOpen((open) => !open)}>对话上下文</button>}
          {session.meta.accessScope === 'local_admin' && <button className="header-settings-button" aria-label="Provider 设置" onClick={() => setSettingsOpen(true)}>⚙</button>}
        </header>

        {error && <div className="inline-error" role="alert">{error}</div>}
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

        <div className="message-scroll" role="log" aria-live="polite" aria-relevant="additions text">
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
                      </div>
                    </div>
                    {visibleRun && (
                      <div className="assistant-message">
                        <div className="message-avatar assistant-avatar">✳</div>
                        <div className="message-content">
                          <span className="message-author">助手</span>
                          {visibleRun.text ? <p className="assistant-text">{visibleRun.text}</p> : null}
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
                            {latest && <button className="text-button" disabled={busy || isRunning} onClick={() => void submitRun({ kind: 'regenerate', turnId: turn.id })}>重新生成</button>}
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
          <div ref={messageEnd} />
        </div>

        <div className="composer-area">
          {isRunning && (
            <button className="stop-button" disabled={!runSnapshot || isTerminal(runSnapshot.state)} onClick={() => void stopRun()}>
              <span className="stop-square" /> 停止生成
            </button>
          )}
          <form className="composer" onSubmit={(event) => void sendMessage(event)}>
            <textarea
              aria-label="发送消息"
              placeholder={`向${selectedModel?.displayName || '模拟助手'}发送消息…`}
              value={message}
              onChange={(event) => setMessage(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === 'Enter' && !event.shiftKey && !event.nativeEvent.isComposing) {
                  event.preventDefault();
                  event.currentTarget.form?.requestSubmit();
                }
              }}
              rows={2}
            />
            <div className="composer-footer">
              <span>Shift + Enter 换行</span>
              <button className="send-button" type="submit" disabled={!selectedConversation || !message.trim() || busy || isRunning} aria-label="发送">
                {busy ? <span className="send-spinner" /> : <span aria-hidden="true">↑</span>}
              </button>
            </div>
          </form>
          <p className="composer-caption">{selectedModel ? `${selectedModel.connectionKind === 'remote' ? '内容将发送至远程 Provider' : '本机 Provider'}${selectedModel.chatMode === 'manual_unverified' ? ' · 模型尚未验证' : ''}` : '本地模拟 Provider'}</p>
        </div>
      </section>
    </main>
  );
}

export default App;
