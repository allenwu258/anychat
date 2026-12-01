export type AssistantSummary = {
  id: string;
  name: string;
  modelId: string | null;
  modelRevision: number;
  version: number;
  isDefault: boolean;
  legacyPath: string[] | null;
};

export type Assistant = AssistantSummary & { systemPrompt: string };

export type ModelRoute = {
  id: string;
  displayName: string;
  providerName: string;
  connectionKind: 'local' | 'remote';
  providerRevision: number;
  modelRouteRevision: number;
  chatMode: 'supported' | 'manual_unverified';
};

export type ActiveRun = {
  runId: string;
  state: string;
  revision: number;
};

export type ConversationSummary = {
  id: string;
  title: string;
  version: number;
  createdAt: number;
  updatedAt: number;
  activeRun: ActiveRun | null;
  assistant: AssistantSummary;
  presetId: string | null;
  pinned: boolean;
  archived: boolean;
  lastActivityAt: number;
};

export type RunReasoning = {
  kind: 'thinking' | 'summary';
  startedAt: number;
  endedAt: number | null;
  truncated: boolean;
  text?: string;
};

export type RunOutput = {
  answerStartedAt?: number | null;
  reasoning?: RunReasoning | null;
};

type RunEventIdentity = { epoch: string; runId: string; revision: number };
type RunIncrement = RunEventIdentity & RunOutput & { baseRevision: number };
export type RunSseEvent =
  | { type: 'snapshot'; payload: RunSnapshot & RunEventIdentity }
  | { type: 'terminal'; payload: RunSnapshot & RunEventIdentity }
  | { type: 'delta'; payload: RunIncrement & { textDelta: string; reasoningDelta?: string | null } }
  | { type: 'state'; payload: RunIncrement & { state: string; dispatchState: string } };

export type RunSnapshot = RunOutput & {
  runId: string;
  turnId: string;
  conversationId: string;
  attemptNo: number;
  state: string;
  dispatchState: string;
  revision: number;
  text: string;
  errorCode: string | null;
  finishReason: string | null;
  usage: { inputTokens?: number; outputTokens?: number; totalTokens?: number; cachedInputTokens?: number; reasoningTokens?: number } | null;
  modelName: string | null;
  providerName?: string | null;
  createdAt: number;
  startedAt: number | null;
  finishedAt: number | null;
};

export type ConversationTurn = {
  id: string;
  turnNo: number;
  userText: string;
  selectedRunId: string | null;
  runs: RunSnapshot[];
  runCount: number;
};

export type AcceptedRun = {
  runId: string;
  turnId: string;
  state: string;
  revision: number;
};

export type RunContext = {
  currentTurnId: string;
  items: { position: number; sourceTurnId: string; sourceRunId: string }[];
  systemPrompt: string;
  dispatchState: string;
  usage: RunSnapshot['usage'];
  legacy: boolean;
  estimator?: string;
  params?: { maxOutputTokens?: number };
  budget?: {
    inputLimitTokens: number | null;
    reservedOutputTokens: number;
    estimatedInputTokens: number;
    historyTurnLimit: number;
    inputLimitSource: string;
  };
  omitted?: { withoutSuccessfulAnswer: number; historyLimit: number; inputBudget: number };
};

export class ApiError extends Error {
  constructor(message: string, readonly status: number, readonly code?: string, readonly details?: unknown) {
    super(message);
  }
}

export type ApiErrorBody = {
  code: string;
  message: string;
  details?: unknown;
};

const sessionTokenKey = 'anychat.sessionToken';

export async function api<T>(path: string, epoch: string, init: RequestInit = {}): Promise<T> {
  const response = await apiResponse(path, epoch, init);
  if (response.status === 204) return undefined as T;
  return (await response.json()) as T;
}

export async function apiResponse(path: string, epoch: string, init: RequestInit = {}): Promise<Response> {
  const token = window.sessionStorage.getItem(sessionTokenKey);
  if (!token) throw new Error('本地会话已失效，请重新授权。');

  const headers = new Headers(init.headers);
  headers.set('Authorization', `Bearer ${token}`);
  if (init.body) headers.set('Content-Type', 'application/json');
  if (init.method && init.method !== 'GET') headers.set('X-Workspace-Epoch', epoch);

  const response = await fetch(path, { ...init, headers });
  if (!response.ok) {
    const error = (await response.json().catch(() => null)) as ApiErrorBody | null;
    throw new ApiError(error?.message ?? '请求未能完成，请重试。', response.status, error?.code, error?.details);
  }
  return response;
}

export async function saveDownload(response: Response, filename: string): Promise<void> {
  const anchor = document.createElement('a');
  const url = URL.createObjectURL(await response.blob());
  anchor.href = url;
  anchor.download = filename;
  document.body.append(anchor);
  anchor.click();
  anchor.remove();
  window.setTimeout(() => URL.revokeObjectURL(url), 1000);
}

export async function watchRun(
  runId: string,
  epoch: string,
  signal: AbortSignal,
  onEvent: (event: RunSseEvent) => 'applied' | 'ignored' | 'resync',
  onSessionExpired: () => void,
): Promise<void> {
  while (!signal.aborted) {
    try {
      const token = window.sessionStorage.getItem(sessionTokenKey);
      if (!token) return;
      const response = await fetch(`/api/v1/runs/${runId}/events`, {
        headers: {
          Authorization: `Bearer ${token}`,
          Accept: 'text/event-stream',
        },
        signal,
      });
      if (response.status === 401) {
        window.sessionStorage.removeItem(sessionTokenKey);
        onSessionExpired();
        return;
      }
      if (!response.ok || !response.body) throw new Error('无法连接任务事件流。');

      const reader = response.body.getReader();
      const decoder = new TextDecoder();
      let buffer = '';
      try {
        while (!signal.aborted) {
          const { value, done } = await reader.read();
          buffer += decoder.decode(value, { stream: !done });
          buffer = buffer.replaceAll('\r\n', '\n');
          let boundary = buffer.indexOf('\n\n');
          while (boundary >= 0) {
            const frame = buffer.slice(0, boundary);
            buffer = buffer.slice(boundary + 2);
            const lines = frame.split('\n');
            const type = lines.find((line) => line.startsWith('event:'))?.slice(6).trim();
            const data = lines.filter((line) => line.startsWith('data:'))
              .map((line) => line.slice(5).trimStart()).join('\n');
            if (data && (type === 'snapshot' || type === 'terminal' || type === 'delta' || type === 'state')) {
              const payload = JSON.parse(data);
              if (payload?.epoch !== epoch || payload?.runId !== runId) {
                throw Error('任务事件与当前会话不匹配。');
              }
              const applied = onEvent({ type, payload });
              if (applied === 'resync') throw Error('任务事件版本不连续。');
              if (type === 'terminal' && applied !== 'ignored') return;
            }
            boundary = buffer.indexOf('\n\n');
          }
          if (done) break;
        }
      } finally {
        await reader.cancel().catch(() => undefined);
      }
    } catch (error) {
      if (signal.aborted) return;
      if (error instanceof DOMException && error.name === 'AbortError') return;
    }
    await new Promise<void>((resolve) => window.setTimeout(resolve, 500));
    if (signal.aborted) return;
    const snapshot = await api<RunSnapshot>(`/api/v1/runs/${runId}`, epoch, { signal }).catch(() => null);
    if (snapshot?.runId === runId && !signal.aborted) {
      onEvent({ type: 'snapshot', payload: { ...snapshot, epoch } });
      if (isTerminal(snapshot.state)) return;
    }
  }
}

export async function watchWorkspace(
  epoch: string,
  signal: AbortSignal,
  onChange: (eventName: string) => void,
  onSessionExpired: () => void,
): Promise<void> {
  while (!signal.aborted) {
    try {
      const token = window.sessionStorage.getItem(sessionTokenKey);
      if (!token) return;
      const response = await fetch('/api/v1/workspace/events', {
        headers: {
          Authorization: `Bearer ${token}`,
          Accept: 'text/event-stream',
        },
        signal,
      });
      if (response.status === 401) {
        window.sessionStorage.removeItem(sessionTokenKey);
        onSessionExpired();
        return;
      }
      if (!response.ok || !response.body) throw new Error('无法连接工作区事件流。');

      const reader = response.body.getReader();
      const decoder = new TextDecoder();
      let buffer = '';
      while (!signal.aborted) {
        const { value, done } = await reader.read();
        buffer += decoder.decode(value, { stream: !done });
        buffer = buffer.replaceAll('\r\n', '\n');
        let boundary = buffer.indexOf('\n\n');
        while (boundary >= 0) {
          const frame = buffer.slice(0, boundary);
          buffer = buffer.slice(boundary + 2);
          const eventName = frame.split('\n').find((line) => line.startsWith('event:'))?.slice(6).trim();
          if (eventName === 'ready' || eventName === 'invalidate') onChange(eventName);
          boundary = buffer.indexOf('\n\n');
        }
        if (done) break;
      }
      await reader.cancel().catch(() => undefined);
    } catch (error) {
      if (signal.aborted) return;
      if (error instanceof DOMException && error.name === 'AbortError') return;
    }
    await new Promise<void>((resolve) => window.setTimeout(resolve, 500));
    if (signal.aborted) return;
    const snapshot = await api<ConversationSummary[]>('/api/v1/conversations', epoch).catch(() => null);
    if (snapshot) onChange('invalidate');
  }
}

export function isTerminal(state: string): boolean {
  return ['succeeded', 'stopped', 'failed', 'interrupted'].includes(state);
}
