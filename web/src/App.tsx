import { FormEvent, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  AcceptedRun,
  api,
  AssistantSummary,
  ModelRoute,
  ApiError,
  ConversationSummary,
  ConversationTurn,
  isTerminal,
  RunSnapshot,
  watchWorkspace,
} from './features/runs/api';
import ProviderSettingsPage from './features/providers/ProviderSettings';
import { ContextDetails, ContextSettings } from './features/runs/ContextDetails';
import { AssistantPreset, ChatPreferences, ChatSettings } from './features/runs/ChatSettings';
import { ChatMarkdown } from './features/rendering/ChatMarkdown';
import { CopyText } from './features/rendering/CopyText';
import { HtmlArtifactViewer } from './features/rendering/HtmlArtifactViewer';
import { HtmlArtifactContext, RenderThemeContext } from './features/rendering/RichContent';
import type { OpenHtmlArtifact, RenderTheme } from './features/rendering/RichContent';
import { ReasoningPanel, ReasoningDisclosure } from './features/runs/ReasoningPanel';
import { useObservedRun } from './features/runs/useObservedRun';
import { useChatDrafts } from './features/runs/useChatDrafts';
import { assistantLabel, Page, WorkspaceNavigation } from './features/workspace/WorkspaceNavigation';
import { AssistantModelPicker } from './features/workspace/AssistantModelPicker';
import { downloadMarkdown, SearchHit, WorkspaceSearch } from './features/workspace/WorkspaceSearch';
import { RestoreResult, WorkspaceBackup } from './features/workspace/WorkspaceBackup';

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
  expectedAssistantId: string;
  expectedAssistantModelRevision: number;
  modelId: string | null;
  expectedProviderRevision: number | null;
  expectedModelRouteRevision: number | null;
  draftVersion?: number;
};

const sessionTokenKey = 'anychat.sessionToken';

function App() {
  const [session, setSession] = useState<SessionState>({ status: 'starting' });
  const [conversations, setConversations] = useState<ConversationSummary[]>([]);
  const [selectedConversationId, setSelectedConversationId] = useState<string | null>(
    () => new URLSearchParams(window.location.search).get('conversation'),
  );
  const [selectedDetail, setSelectedDetail] = useState<ConversationSummary | null>(null);
  const [assistantId, setAssistantId] = useState<string | null>(null);
  const [selectedAssistant, setSelectedAssistant] = useState<AssistantSummary | null>(null);
  const [assistantPage, setAssistantPage] = useState<Page<AssistantSummary>>({ items: [], nextCursor: null });
  const [showAssistants, setShowAssistants] = useState(true);
  const [archived, setArchived] = useState(false);
  const [changingModel, setChangingModel] = useState(false);
  const pendingCreations = useRef(new Map<string, string>());
  const activeAssistantId = useRef(assistantId);
  activeAssistantId.current = assistantId;
  const [conversationCursor, setConversationCursor] = useState<string | null>(null);
  const [historyCursor, setHistoryCursor] = useState<string | null>(null);
  const [olderTurns, setOlderTurns] = useState<ConversationTurn[]>([]);
  const [answerPages, setAnswerPages] = useState<Record<string, Page<RunSnapshot>>>({});
  const [pageLoading, setPageLoading] = useState(false);
  const [searchOpen, setSearchOpen] = useState(false);
  const [searchHit, setSearchHit] = useState<SearchHit | null>(null);
  const [locatedRun, setLocatedRun] = useState<RunSnapshot | null>(null);
  const [positionedHit, setPositionedHit] = useState<SearchHit | null>(null);
  const [exporting, setExporting] = useState(false);
  const hitElement = useRef<HTMLElement>(null);
  const activeConversationId = useRef(selectedConversationId);
  activeConversationId.current = selectedConversationId;
  const headTurns = useRef<ConversationTurn[]>([]);
  const olderPageLoaded = useRef(false);
  const [turns, setTurns] = useState<ConversationTurn[]>([]);
  const [observedRunId, setObservedRunId] = useState<string | null>(null);
  const [reasoningDisclosure, setReasoningDisclosure] = useState<Record<string, ReasoningDisclosure>>({});
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [reloadKey, setReloadKey] = useState(0);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [backupOpen, setBackupOpen] = useState(false);
  const [restoreResult, setRestoreResult] = useState<RestoreResult | null>(null);
  const [modelRoutes, setModelRoutes] = useState<ModelRoute[]>([]);
  const [chatSettingsOpen, setChatSettingsOpen] = useState(false);
  const [preferences, setPreferences] = useState<ChatPreferences | null>(null);
  const [presentation, setPresentation] = useState<Pick<ChatPreferences, 'theme' | 'sendShortcut'>>({ theme: 'system', sendShortcut: 'enter' });
  const [renderTheme, setRenderTheme] = useState<RenderTheme>('light');
  const [htmlArtifact, setHtmlArtifact] = useState<OpenHtmlArtifact | null>(null);
  const htmlActions = useMemo(() => ({
    open: setHtmlArtifact,
    release: (blockId: string, source: string, trigger: HTMLButtonElement) => setHtmlArtifact((current) =>
      current?.blockId === blockId && current.source === source && current.trigger === trigger ? null : current),
  }), []);
  const closeHtml = useCallback(() => setHtmlArtifact(null), []);
  const workspaceEpoch = session.status === 'ready' ? session.meta.epoch : null;
  useLayoutEffect(closeHtml, [closeHtml, workspaceEpoch, selectedConversationId, settingsOpen]);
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
  const previousScrollTop = useRef(0);
  const { draft, setText: setMessage, useRemote, overwrite, retry, prepare, accepted: acceptDraft, resume } =
    useChatDrafts(session.status === 'ready' ? session.meta.epoch : '', selectedConversationId, reloadKey);
  const message = draft.text;

  useEffect(() => {
    const controller = new AbortController();
    const reopenWithTicket = () => {
      if (new URLSearchParams(window.location.hash.slice(1)).has('ticket')) {
        window.location.reload();
      }
    };

    async function initialize() {
      try {
        const fragment = new URLSearchParams(window.location.hash.slice(1));
        const ticket = fragment.get('ticket');
        if (ticket) {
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
          window.history.replaceState(null, '', window.location.pathname + window.location.search);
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

    window.addEventListener('hashchange', reopenWithTicket);
    queueMicrotask(() => { if (!controller.signal.aborted) void initialize(); });
    return () => {
      controller.abort();
      window.removeEventListener('hashchange', reopenWithTicket);
    };
  }, []);

  const conversationQuery = assistantId
    ? '/api/v1/assistants/' + assistantId + '/conversations?archived=' + String(archived)
    : null;
  const currentConversationQuery = useRef(conversationQuery);
  currentConversationQuery.current = conversationQuery;

  const openConversation = useCallback((id: string | null) => {
    setSearchHit(null);
    setSelectedDetail((current) => current?.id === id ? current : null);
    const url = new URL(window.location.href);
    if (id) url.searchParams.set('conversation', id);
    else url.searchParams.delete('conversation');
    window.history.replaceState(null, '', url);
    activeConversationId.current = id;
    setSelectedConversationId(id);
  }, []);

  function openAssistant(assistant: AssistantSummary | null) {
    const next = assistant?.id ?? null;
    if (assistant && !assistantPage.items.some((item) => item.id === next)) {
      setAssistantPage((page) => ({ ...page, items: [...page.items, assistant] }));
    }
    if (next !== assistantId) {
      activeAssistantId.current = next;
      setAssistantId(next);
      setSelectedAssistant(assistant);
      setArchived(false);
      setConversationCursor(null);
      setConversations([]);
      openConversation(null);
    }
    setShowAssistants(!assistant);
  }

  useEffect(() => {
    openConversation(new URLSearchParams(window.location.search).get('conversation'));
    setAssistantId(null);
    setSelectedAssistant(null);
    setAssistantPage({ items: [], nextCursor: null });
    setConversations([]);
    setConversationCursor(null);
    setArchived(false);
    setShowAssistants(true);
    pendingCreations.current.clear();
    pendingSends.current.clear();
  }, [workspaceEpoch, openConversation]);

  function openSearchHit(hit: SearchHit) {
    setError(null);
    setShowAssistants(false);
    openConversation(hit.conversationId);
    setSearchHit(hit);
    if (hit.turnId) setAnswerViews((views) => {
      const next = { ...views };
      delete next[hit.turnId!];
      return next;
    });
    setSearchOpen(false);
    setSidebarOpen(false);
  }

  async function exportCurrentConversation() {
    if (session.status !== 'ready' || !selectedConversationId || exporting) return;
    setExporting(true);
    setError(null);
    try {
      await downloadMarkdown(selectedConversationId, session.meta.epoch);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : '导出失败');
    } finally {
      setExporting(false);
    }
  }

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
      const theme = presentation.theme === 'dark' ||
        (presentation.theme === 'system' && media.matches) ? 'dark' : 'light';
      root.dataset.theme = theme;
      setRenderTheme(theme);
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
    if (!workspaceEpoch) return;
    const controller = new AbortController();
    void api<Page<AssistantSummary>>('/api/v1/assistants', workspaceEpoch, { signal: controller.signal }).then((page) => {
      if (controller.signal.aborted) return;
      setAssistantPage(page);
      if (!activeAssistantId.current && !activeConversationId.current) {
        setAssistantId(page.items.find((item) => item.isDefault)?.id ?? null);
      }
    }).catch((cause: unknown) => {
      if (!controller.signal.aborted) setError(cause instanceof Error ? cause.message : '无法读取助手。');
    });
    return () => controller.abort();
  }, [workspaceEpoch, reloadKey]);

  useEffect(() => {
    if (!workspaceEpoch || !conversationQuery) return;
    const controller = new AbortController();
    void api<Page<ConversationSummary>>(conversationQuery, workspaceEpoch, { signal: controller.signal }).then((page) => {
      if (controller.signal.aborted) return;
      setConversations(page.items);
      setConversationCursor(page.nextCursor);
    }).catch((cause: unknown) => {
      if (controller.signal.aborted) return;
      if (cause instanceof ApiError && cause.status === 404) {
        setAssistantId(null);
        setShowAssistants(true);
        setReloadKey((key) => key + 1);
      } else setError(cause instanceof Error ? cause.message : '无法加载会话。');
    });
    return () => controller.abort();
  }, [workspaceEpoch, reloadKey, conversationQuery]);

  useEffect(() => {
    if (!workspaceEpoch || !selectedConversationId) return;
    const controller = new AbortController();
    void api<ConversationSummary>('/api/v1/conversations/' + selectedConversationId, workspaceEpoch, { signal: controller.signal }).then((value) => {
      if (controller.signal.aborted || activeConversationId.current !== value.id) return;
      setSelectedDetail((current) => {
        if (current?.id !== value.id) return value;
        if (current.version > value.version) return current;
        if (current.assistant.id === value.assistant.id && current.assistant.version > value.assistant.version) {
          return { ...value, assistant: current.assistant };
        }
        return value;
      });
      if (activeAssistantId.current !== value.assistant.id) {
        setConversations([]);
        setConversationCursor(null);
        setAssistantId(value.assistant.id);
        setShowAssistants(false);
      }
      setArchived(value.archived);
    }).catch((cause) => {
      if (controller.signal.aborted) return;
      if (cause instanceof ApiError && cause.status === 404) {
        openConversation(null);
        setReloadKey((key) => key + 1);
      } else setError((cause as Error).message);
    });
    return () => controller.abort();
  }, [workspaceEpoch, selectedConversationId, reloadKey, openConversation]);

  useEffect(() => {
    if (!workspaceEpoch || !assistantId) return;
    const controller = new AbortController();
    void api<AssistantSummary>('/api/v1/assistants/' + assistantId + '/summary', workspaceEpoch, { signal: controller.signal })
      .then((assistant) => {
        if (controller.signal.aborted) return;
        setSelectedAssistant((current) => current?.id === assistant.id && current.version > assistant.version ? current : assistant);
      }).catch((cause: unknown) => {
        if (!controller.signal.aborted && !(cause instanceof ApiError && cause.status === 404)) {
          setError(cause instanceof Error ? cause.message : '无法读取当前助手。');
        }
      });
    return () => controller.abort();
  }, [workspaceEpoch, assistantId, reloadKey]);

  const selectedConversation = useMemo(
    () => {
      const listing = conversations.find((conversation) => conversation.id === selectedConversationId);
      return selectedDetail?.id === selectedConversationId && (!listing || selectedDetail.version >= listing.version) ? selectedDetail : listing ?? null;
    },
    [conversations, selectedConversationId, selectedDetail],
  );
  const assistantCandidates = [
    selectedAssistant?.id === assistantId ? selectedAssistant : undefined,
    assistantPage.items.find((assistant) => assistant.id === assistantId),
    selectedConversation?.assistant.id === assistantId ? selectedConversation.assistant : undefined,
  ];
  const activeAssistant = assistantCandidates.reduce<AssistantSummary | null>((current, candidate) =>
    candidate && (!current || candidate.version > current.version) ? candidate : current, null);
  const selectedModelId = activeAssistant?.modelId ?? '';
  const selectedModel = modelRoutes.find((route) => route.id === selectedModelId) ?? null;

  useEffect(() => {
    setTurns([]);
    headTurns.current = [];
    olderPageLoaded.current = false;
    setOlderTurns([]);
    setHistoryCursor(null);
    setAnswerPages({});
    setObservedRunId(null);
    setAnswerViews({});
    setDetailsRunId(null);
    setContextSettingsOpen(false);
    setChatSettingsOpen(false);
    setSidebarOpen(false);
    followTail.current = true;
    previousScrollTop.current = 0;
    setAtBottom(true);
  }, [selectedConversationId]);

  useEffect(() => {
    setLocatedRun(null);
    setPositionedHit(null);
    setTurns([]);
    setOlderTurns([]);
    setHistoryCursor(null);
    headTurns.current = [];
    olderPageLoaded.current = false;
    followTail.current = !searchHit?.turnId;
    setAtBottom(!searchHit?.turnId);
  }, [searchHit]);

  useLayoutEffect(() => {
    if (!positionedHit?.turnId || positionedHit !== searchHit) return;
    hitElement.current?.scrollIntoView({ block: 'center' });
    hitElement.current?.focus({ preventScroll: true });
  }, [positionedHit, searchHit]);

  useEffect(() => {
    if (session.status !== 'ready' || !selectedConversationId) return;
    const controller = new AbortController();
    const hit = searchHit?.conversationId === selectedConversationId ? searchHit : null;
    const turnPath = '/api/v1/conversations/' + selectedConversationId + '/turns';
    const path = hit?.turnId ? turnPath + '?aroundTurnId=' + encodeURIComponent(hit.turnId) : turnPath;
    void Promise.all([
      api<Page<ConversationTurn>>(path, session.meta.epoch, { signal: controller.signal }),
      hit?.runId ? api<RunSnapshot>('/api/v1/runs/' + hit.runId, session.meta.epoch, { signal: controller.signal }) : Promise.resolve(null),
    ])
      .then(([page, run]) => {
        if (controller.signal.aborted) return;
        if (hit && run && (run.conversationId !== hit.conversationId || run.turnId !== hit.turnId)) return;
        if (hit) {
          setLocatedRun(run);
          setPositionedHit(hit);
        }
        if (olderPageLoaded.current) {
          const start = page.items[0]?.turnNo;
          const previous = headTurns.current.filter((turn) => start !== undefined && turn.turnNo < start);
          if (previous.length) setOlderTurns((older) => [...older, ...previous]);
        } else {
          setHistoryCursor(page.nextCursor);
        }
        headTurns.current = page.items;
        setTurns(page.items);
      })
      .catch((loadError) => {
        if (!controller.signal.aborted) {
          setError(loadError instanceof Error ? loadError.message : '无法读取对话记录。');
        }
      });
    return () => controller.abort();
  }, [session, selectedConversationId, searchHit, reloadKey]);

  const activeRunId = selectedConversation?.activeRun?.runId;
  useEffect(() => {
    if (activeRunId) setObservedRunId(activeRunId);
  }, [activeRunId]);

  const visibleTurns = useMemo(() => {
    const rows = new Map(olderTurns.map((turn) => [turn.id, turn]));
    for (const turn of turns) rows.set(turn.id, turn);
    return [...rows.values()].sort((left, right) => left.turnNo - right.turnNo);
  }, [olderTurns, turns]);

  async function loadOlderTurns() {
    if (session.status !== 'ready' || !selectedConversationId || !historyCursor || pageLoading) return;
    const id = selectedConversationId;
    setPageLoading(true);
    try {
      const page = await api<Page<ConversationTurn>>('/api/v1/conversations/' + id + '/turns?cursor=' + encodeURIComponent(historyCursor), session.meta.epoch);
      if (activeConversationId.current !== id) return;
      const viewport = messageScroll.current;
      const previousHeight = viewport?.scrollHeight ?? 0;
      const previousTop = viewport?.scrollTop ?? 0;
      followTail.current = false;
      olderPageLoaded.current = true;
      setOlderTurns((old) => [...old, ...page.items]);
      setHistoryCursor(page.nextCursor);
      window.requestAnimationFrame(() => {
        if (viewport && activeConversationId.current === id) viewport.scrollTop = previousTop + viewport.scrollHeight - previousHeight;
      });
    } catch (cause) {
      if (activeConversationId.current === id) setError((cause as Error).message);
    } finally { setPageLoading(false); }
  }

  async function loadAnswers(turnId: string) {
    if (session.status !== 'ready' || pageLoading) return;
    const id = selectedConversationId;
    setPageLoading(true);
    const cursor = answerPages[turnId]?.nextCursor;
    try {
      const page = await api<Page<RunSnapshot>>('/api/v1/turns/' + turnId + '/runs' + (cursor ? '?cursor=' + encodeURIComponent(cursor) : ''), session.meta.epoch);
      if (activeConversationId.current !== id) return;
      setAnswerPages((current) => ({ ...current, [turnId]: {
        items: cursor ? [...(current[turnId]?.items ?? []), ...page.items] : page.items, nextCursor: page.nextCursor,
      } }));
    } catch (cause) {
      if (activeConversationId.current === id) setError((cause as Error).message);
    } finally { setPageLoading(false); }
  }

  async function moreConversations() {
    if (session.status !== 'ready' || !conversationQuery || !conversationCursor || pageLoading) return;
    setPageLoading(true);
    const query = conversationQuery;
    try {
      const page = await api<Page<ConversationSummary>>(conversationQuery + '&cursor=' + encodeURIComponent(conversationCursor), session.meta.epoch);
      if (currentConversationQuery.current !== query) return;
      setConversations((current) => [...current, ...page.items.filter((item) => !current.some((entry) => entry.id === item.id))]);
      setConversationCursor(page.nextCursor);
    } catch (cause) { setError((cause as Error).message); }
    finally { setPageLoading(false); }
  }

  const expireSession = useCallback(() => setSession({ status: 'needs-ticket' }), []);
  const { snapshot: runSnapshot, receive: receiveRunSnapshot } = useObservedRun(
    session.status === 'ready' ? session.meta.epoch : null,
    observedRunId,
    expireSession,
    setError,
  );

  useEffect(() => {
    if (!runSnapshot || !isTerminal(runSnapshot.state)) return;
    if (sentTerminalRefresh.current === runSnapshot.runId) return;
    sentTerminalRefresh.current = runSnapshot.runId;
    setReloadKey((key) => key + 1);
  }, [runSnapshot]);

  const observeMessageList = useCallback((list: HTMLDivElement | null) => {
    const viewport = list?.parentElement;
    if (!list || !viewport) return;
    const observer = new ResizeObserver(() => {
      if (followTail.current) viewport.scrollTop = viewport.scrollHeight;
      previousScrollTop.current = viewport.scrollTop;
    });
    observer.observe(list);
    observer.observe(viewport);
    return () => observer.disconnect();
  }, []);

  useLayoutEffect(() => {
    const input = composer.current;
    if (!input) return;
    input.style.height = 'auto';
    input.style.height = `${Math.min(input.scrollHeight, 190)}px`;
  }, [message, settingsOpen]);

  async function moreAssistants() {
    if (!workspaceEpoch || !assistantPage.nextCursor || pageLoading) return;
    setPageLoading(true);
    try {
      const page = await api<Page<AssistantSummary>>('/api/v1/assistants?cursor=' + encodeURIComponent(assistantPage.nextCursor), workspaceEpoch);
      setAssistantPage((current) => ({
        ...page, items: [...current.items, ...page.items.filter((item) => !current.items.some((entry) => entry.id === item.id))],
      }));
    } catch (cause) { setError((cause as Error).message); }
    finally { setPageLoading(false); }
  }

  async function createConversation() {
    if (!workspaceEpoch || !assistantId || busy) return;
    const owner = assistantId;
    const requestId = pendingCreations.current.get(owner) ?? crypto.randomUUID();
    pendingCreations.current.set(owner, requestId);
    setBusy(true);
    setError(null);
    try {
      const conversation = await api<ConversationSummary>('/api/v1/assistants/' + owner + '/conversations', workspaceEpoch, {
        method: 'POST', body: JSON.stringify({ clientRequestId: requestId }),
      });
      pendingCreations.current.delete(owner);
      setReloadKey((key) => key + 1);
      if (activeAssistantId.current !== owner) return;
      setConversations((current) => [conversation, ...current.filter((item) => item.id !== conversation.id && !item.archived)]);
      setArchived(false);
      setShowAssistants(false);
      openConversation(conversation.id);
      setSelectedDetail(conversation);
    } catch (cause) {
      if (cause instanceof ApiError && cause.status < 500) pendingCreations.current.delete(owner);
      setError(cause instanceof Error ? cause.message : '无法创建会话。');
    } finally { setBusy(false); }
  }

  async function sendMessage(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!composing.current && message.trim()) await submitRun({ kind: 'send', text: message });
  }

  async function submitRun(input: PendingSend['input']) {
    if (session.status !== 'ready' || !selectedConversation || selectedConversation.archived || !activeAssistant || activeAssistant.id !== selectedConversation.assistant.id || !selectedModel || changingModel || sending.current || busy || selectedConversation.activeRun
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
            expectedAssistantId: activeAssistant.id,
            expectedAssistantModelRevision: activeAssistant.modelRevision,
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
              expectedAssistantId: pending.expectedAssistantId,
              expectedAssistantModelRevision: pending.expectedAssistantModelRevision,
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
      setSearchHit(null);
      if (input.kind === 'send' && pending.draftVersion !== undefined) {
        await acceptDraft(conversationId, input.text, pending.draftVersion);
      }
      if (activeConversationId.current !== conversationId) return;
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

  async function changeModel(modelId: string | null) {
    if (!workspaceEpoch || !activeAssistant || changingModel) return;
    const owner = activeAssistant.id;
    setChangingModel(true);
    setError(null);
    try {
      const next = await api<AssistantSummary>('/api/v1/assistants/' + owner + '/model', workspaceEpoch, {
        method: 'PATCH', body: JSON.stringify({ modelId, expectedModelRevision: activeAssistant.modelRevision }),
      });
      setAssistantPage((page) => ({
        ...page, items: page.items.map((item) => item.id === next.id && item.version <= next.version ? next : item),
      }));
      setSelectedAssistant((current) => activeAssistantId.current === owner && (current?.id !== owner || current.version <= next.version) ? next : current);
      setSelectedDetail((detail) => detail?.assistant.id === owner && detail.assistant.version <= next.version
        ? { ...detail, assistant: next } : detail);
    } catch (cause) {
      if (activeAssistantId.current === owner) setError(cause instanceof Error ? cause.message : '无法更新助手模型。');
    } finally {
      setChangingModel(false);
      setReloadKey((key) => key + 1);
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
      receiveRunSnapshot(stopped);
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
          {session.status === 'needs-ticket' && <p role="status">
            {restoreResult ? `恢复完成，已恢复 ${restoreResult.counts.conversations} 个对话。远程推理已关闭。请重新打开桌面应用，或从启动器获取新链接。`
              : '请重新打开桌面应用，或从启动器获取新链接。'}
          </p>}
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
        <div className="workspace-tabs" aria-label="工作区导航">
          <button type="button" aria-pressed={showAssistants} onClick={() => setShowAssistants(true)}>助手</button>
          <button type="button" aria-pressed={!showAssistants} disabled={!assistantId} onClick={() => setShowAssistants(false)}>会话</button>
        </div>
        {!showAssistants && <button className="new-chat-button" disabled={busy || !assistantId} onClick={() => void createConversation()}>
          <span aria-hidden="true">＋</span> 新建会话
        </button>}
        <button className="sidebar-settings-button" type="button" onClick={() => setSearchOpen(true)}>搜索对话</button>
        {session.meta.accessScope === 'local_admin' && <button className="sidebar-settings-button" onClick={() => setSettingsOpen(true)}>
          <span aria-hidden="true">⚙</span> Provider 与模型
        </button>}
        {session.meta.accessScope === 'local_admin' && <button type="button" className="sidebar-settings-button" onClick={() => setBackupOpen(true)}>备份与恢复</button>}
        <div className="conversation-list">
          <WorkspaceNavigation epoch={session.meta.epoch} assistants={assistantPage.items} active={activeAssistant}
            archived={archived} onArchived={(value) => {
              setArchived(value); setConversationCursor(null); setConversations([]); openConversation(null); setShowAssistants(false);
            }} admin={session.meta.accessScope === 'local_admin'} models={modelRoutes} presets={presets}
            selected={showAssistants ? null : selectedConversation} onAssistantChanged={(assistant) => {
              openAssistant(assistant);
              setReloadKey((key) => key + 1);
            }} onConversationChanged={(value) => {
              if (value && activeConversationId.current === value.id) {
                setSelectedDetail(value);
                if (value.assistant.id !== assistantId) {
                  setConversationCursor(null); setConversations([]); setAssistantId(value.assistant.id);
                }
                setArchived(value.archived);
              } else if (!value) openConversation(null);
              setReloadKey((key) => key + 1);
            }} />
          {showAssistants && assistantPage.items.map((assistant) => <button type="button"
            className={'conversation-item' + (assistant.id === assistantId ? ' selected' : '')}
            key={assistant.id} title={assistantLabel(assistant)} onClick={() => openAssistant(assistant)}>
            <span className="conversation-icon" aria-hidden="true">{assistant.isDefault ? '✳' : '◌'}</span>
            <span className="conversation-title">{assistantLabel(assistant)}</span>
            {assistant.isDefault && <span className="assistant-default-mark">默认</span>}
          </button>)}
          {showAssistants && assistantPage.nextCursor && <button type="button" className="workspace-action" disabled={pageLoading} onClick={() => void moreAssistants()}>更多助手</button>}
          {!showAssistants && conversations.map((conversation) => (
            <button
              className={`conversation-item ${conversation.id === selectedConversationId ? 'selected' : ''}`}
              key={conversation.id}
              disabled={busy}
              onClick={() => openConversation(conversation.id)}
              title={conversation.title}
            >
              <span className="conversation-icon" aria-hidden="true">{conversation.pinned ? '◆' : '◌'}</span>
              <span className="conversation-title">{conversation.title}</span>
              {conversation.activeRun && <span className="conversation-running" aria-label="正在生成" />}
            </button>
          ))}
          {!showAssistants && conversationCursor && <button type="button" className="workspace-action" disabled={pageLoading} onClick={() => void moreConversations()}>更多对话</button>}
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
            <h1 className={searchHit?.kind === 'title' ? 'search-highlight' : undefined}>{selectedConversation?.title ?? '新对话'}</h1>
          </div>
          {activeAssistant && <AssistantModelPicker key={activeAssistant.id} assistant={activeAssistant} models={modelRoutes}
            disabled={changingModel || busy} allowClear={session.meta.accessScope === 'local_admin'} onChange={changeModel} />}
          {session.meta.accessScope === 'local_admin' && selectedConversation && !selectedConversation.archived && <button className="text-button" aria-expanded={contextSettingsOpen} onClick={() => setContextSettingsOpen((open) => !open)}>对话上下文</button>}
          {session.meta.accessScope === 'local_admin' && <button className="text-button" aria-expanded={chatSettingsOpen} onClick={() => setChatSettingsOpen((open) => !open)}>聊天设置</button>}
          {session.meta.accessScope === 'local_admin' && <button className="header-settings-button" aria-label="Provider 设置" onClick={() => setSettingsOpen(true)}>⚙</button>}
          {session.meta.accessScope === 'local_admin' && selectedConversation && <button type="button" className="text-button" disabled={exporting} onClick={() => void exportCurrentConversation()}>
            {exporting ? '正在导出…' : '导出 Markdown'}
          </button>}
        </header>

        {backupOpen && <WorkspaceBackup epoch={session.meta.epoch} onClose={() => setBackupOpen(false)} onRestored={(result) => {
          window.sessionStorage.removeItem(sessionTokenKey);
          window.history.replaceState(null, '', window.location.pathname);
          setRestoreResult(result);
          setBackupOpen(false);
          setSession({ status: 'needs-ticket' });
        }} />}
        {searchOpen && <WorkspaceSearch epoch={session.meta.epoch} assistantId={assistantId}
          initialArchived={archived} onOpen={openSearchHit} onClose={() => setSearchOpen(false)} />}
        {searchHit?.turnId && <div className="search-location">
          <span>正在查看搜索命中</span>
          <button className="secondary-button" type="button" onClick={() => setSearchHit(null)}>返回最新消息</button>
        </div>}
        {error && <div className="inline-error" role="alert">{error}</div>}
        {chatSettingsOpen && <ChatSettings epoch={session.meta.epoch} models={modelRoutes} presets={presets} preferences={preferences} onChange={() => setReloadKey((key) => key + 1)} />}
        {contextSettingsOpen && selectedConversation && !selectedConversation.archived && session.meta.accessScope === 'local_admin' && <ContextSettings
          key={selectedConversation.id}
          conversationId={selectedConversation.id}
          assistant={selectedConversation.assistant}
          epoch={session.meta.epoch}
          onSaved={(version) => {
            setConversations((current) => current.map((conversation) => conversation.id === selectedConversation.id
              ? { ...conversation, version: Math.max(conversation.version, version) } : conversation));
            setContextSettingsOpen(false);
          }}
        />}

        <RenderThemeContext.Provider value={renderTheme}>
        <HtmlArtifactContext.Provider value={htmlActions}>
        <div className="message-scroll" ref={messageScroll} aria-label="对话记录" tabIndex={0} onScroll={(event) => {
          const { scrollHeight, scrollTop, clientHeight } = event.currentTarget;
          const atEnd = scrollHeight - scrollTop - clientHeight < 64;
          if (atEnd || scrollTop < previousScrollTop.current) {
            followTail.current = atEnd;
            setAtBottom(atEnd);
          }
          previousScrollTop.current = scrollTop;
        }}>
          {visibleTurns.length === 0 ? (
            <div className="empty-state">
              <div className="empty-orbit" aria-hidden="true"><span>✳</span></div>
              <h2>{selectedConversation ? '从一个问题开始' : assistantId ? '选择或新建会话' : '选择助手'}</h2>
            </div>
          ) : (
            <div className="message-list" ref={observeMessageList}>
              {historyCursor && <button className="secondary-button history-more" type="button" disabled={pageLoading} onClick={() => void loadOlderTurns()}>加载更早消息</button>}
              {visibleTurns.map((turn, index) => {
                const savedRun = turn.runs.find((run) => run.runId === turn.selectedRunId) ?? turn.runs.at(-1);
                const observed = runSnapshot?.turnId === turn.id ? runSnapshot : null;
                const answers = answerPages[turn.id];
                const byId = new Map((answers?.items ?? []).map((run) => [run.runId, run]));
                for (const run of turn.runs) byId.set(run.runId, run);
                if (observed) byId.set(observed.runId, observed);
                if (locatedRun?.turnId === turn.id) byId.set(locatedRun.runId, locatedRun);
                const versions = [...byId.values()].sort((left, right) => left.attemptNo - right.attemptNo);
                const located = searchHit?.turnId === turn.id && positionedHit === searchHit;
                const visibleId = answerViews[turn.id] ?? (located ? searchHit.runId : null) ?? (!observed || isTerminal(observed.state) ? savedRun?.runId : observed.runId);
                const visibleRun = observed?.runId === visibleId ? observed : versions.find((run) => run.runId === visibleId) ?? savedRun;
                const latest = index === visibleTurns.length - 1 && !selectedConversation?.archived && !searchHit?.turnId;
                const userMatch = located && searchHit.kind === 'user';
                const answerMatch = located && visibleRun?.runId === searchHit.runId;
                return (
                  <article className="turn-group" key={turn.id}>
                    <div className={userMatch ? 'user-message search-highlight' : 'user-message'}
                      ref={userMatch ? (element) => { hitElement.current = element; } : undefined} tabIndex={userMatch ? -1 : undefined}>
                      <div className="message-avatar user-avatar">你</div>
                      <div className="message-content">
                        <span className="message-author">你</span>
                        <ChatMarkdown messageId={session.meta.epoch + '/user/' + turn.id} role="user" source={turn.userText} />
                        <div className="user-message-actions"><CopyText text={turn.userText} /></div>
                      </div>
                    </div>
                    {visibleRun && (
                      <div className={answerMatch ? 'assistant-message search-highlight' : 'assistant-message'}
                        ref={answerMatch ? (element) => { hitElement.current = element; } : undefined} tabIndex={answerMatch ? -1 : undefined}>
                        <div className="message-avatar assistant-avatar">✳</div>
                        <div className="message-content">
                          <span className="message-author">{[visibleRun.modelName, visibleRun.providerName].filter(Boolean).join(' · ') || '助手'}</span>
                          {visibleRun.reasoning && <ReasoningPanel
                            key={session.meta.epoch + '/' + visibleRun.runId}
                            epoch={session.meta.epoch}
                            run={visibleRun}
                            observing={observed?.runId === visibleRun.runId}
                            disclosure={reasoningDisclosure[session.meta.epoch + '/' + visibleRun.runId]}
                            onToggle={(value) => setReasoningDisclosure((current) => ({
                              ...current, [session.meta.epoch + '/' + visibleRun.runId]: value,
                            }))}
                          />}
                          {visibleRun.text && <ChatMarkdown messageId={session.meta.epoch + '/answer/' + visibleRun.runId}
                            role="answer" source={visibleRun.text} streaming={!isTerminal(visibleRun.state)} />}
                          {!isTerminal(visibleRun.state) && <span className="typing-indicator"><i /><i /><i /></span>}
                          {visibleRun.state === 'stopped' && <span className="run-note">已停止</span>}
                          {visibleRun.state === 'interrupted' && <span className="run-note">应用关闭时任务已中断</span>}
                          {visibleRun.state === 'failed' && <span className="run-note">任务失败</span>}
                          {visibleRun.finishReason === 'length' && <span className="run-note">已达到模型输出上限</span>}
                          {(visibleRun.state === 'failed' || visibleRun.state === 'stopped' || visibleRun.state === 'interrupted') &&
                            visibleRun.dispatchState === 'attempted' && <p className="run-note">上游处理和计费状态未知</p>}
                          <div className="answer-actions">
                            {turn.runCount > versions.length && (!answers || answers.nextCursor) &&
                              <button type="button" className="text-button" disabled={pageLoading} onClick={() => void loadAnswers(turn.id)}>
                                {answers ? '加载更多版本' : '查看回答版本（' + turn.runCount + '）'}
                              </button>}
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
                            {latest && <button className="text-button" disabled={busy || changingModel || isRunning || !selectedModel} onClick={() => void submitRun({ kind: 'regenerate', turnId: turn.id })}>重新生成</button>}
                            {session.meta.accessScope === 'local_admin' && isTerminal(visibleRun.state) &&
                              <button className="text-button" aria-expanded={detailsRunId === visibleRun.runId} onClick={() => setDetailsRunId((id) => id === visibleRun.runId ? null : visibleRun.runId)}>上下文详情</button>}
                          </div>
                          {detailsRunId === visibleRun.runId && <ContextDetails key={visibleRun.runId} runId={visibleRun.runId} epoch={session.meta.epoch} turns={visibleTurns} />}
                        </div>
                      </div>
                    )}
                  </article>
                );
              })}
            </div>
          )}
        </div>

        </HtmlArtifactContext.Provider>
        </RenderThemeContext.Provider>
        {htmlArtifact && <HtmlArtifactViewer key={htmlArtifact.blockId} artifact={htmlArtifact} onClose={closeHtml} />}

        <div className="composer-area">
          {!atBottom && !searchHit?.turnId && <button type="button" className="stop-button" onClick={() => {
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
          {selectedConversation?.archived ? <p className="composer-caption">此对话已归档。恢复后可继续发送消息。</p> : <form className="composer" onSubmit={(event) => void sendMessage(event)}>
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
              <button className="send-button" type="submit" disabled={changingModel || !selectedConversation || !selectedModel || !draft.saved || !!draft.conflict || !message.trim() || busy || isRunning} aria-label="发送">
                {busy ? <span className="send-spinner" /> : <span aria-hidden="true">↑</span>}
              </button>
            </div>
          </form>}
          {!selectedConversation?.archived && (draft.conflict ? <div className="draft-notice" role="alert">
            <span>草稿已在另一窗口更新。</span>
            <button type="button" className="text-button" disabled={draft.saving || busy} onClick={useRemote}>使用已保存草稿</button>
            <button type="button" className="text-button" disabled={draft.saving || busy} onClick={overwrite}>用当前输入覆盖</button>
          </div> : draft.error ? <div className="draft-notice" role="alert"><span>{draft.error}</span><button type="button" className="text-button" onClick={retry}>重试</button></div> :
            <p className="composer-caption" role="status">{draft.saving ? '正在保存草稿…' : message && draft.saved?.body === message ? '草稿已保存' : ''}</p>)}
          {!selectedConversation?.archived && <p className="composer-caption">{selectedModel ? (selectedModel.connectionKind === 'remote' ? '本轮输入和选中的历史问答将发送至远程 Provider' : '本轮输入和选中的历史问答将发送至本机或局域网 Provider') + (selectedModel.chatMode === 'manual_unverified' ? ' · 模型尚未验证' : '') : '选择可用模型后即可发送'}</p>}
        </div>
      </section>
    </main>
  );
}

export default App;
