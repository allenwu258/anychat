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
  modelId: string | null;
  presetId: string | null;
  folderId: string | null;
  pinned: boolean;
  archived: boolean;
  lastActivityAt: number;
};

export type RunSnapshot = {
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
  onSnapshot: (snapshot: RunSnapshot) => void,
  onDelta: (delta: string, revision: number) => void,
  onState: (state: string, dispatchState: string, revision: number) => void,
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
      let terminal = false;
      while (!signal.aborted) {
        const { value, done } = await reader.read();
        buffer += decoder.decode(value, { stream: !done });
        buffer = buffer.replaceAll('\r\n', '\n');
        let boundary = buffer.indexOf('\n\n');
        while (boundary >= 0) {
          const frame = buffer.slice(0, boundary);
          buffer = buffer.slice(boundary + 2);
          const eventName = frame.split('\n').find((line) => line.startsWith('event:'))?.slice(6).trim();
          const data = frame
            .split('\n')
            .filter((line) => line.startsWith('data:'))
            .map((line) => line.slice(5).trimStart())
            .join('\n');
          if (data) {
            const payload = JSON.parse(data) as RunSnapshot & {
              textDelta?: string;
              baseRevision?: number;
              dispatchState?: string;
            };
            if (eventName === 'snapshot' || eventName === 'terminal') {
              onSnapshot(payload);
              if (eventName === 'terminal') terminal = true;
            } else if (eventName === 'delta' && payload.textDelta !== undefined) {
              onDelta(payload.textDelta, payload.revision);
            } else if (eventName === 'state' && payload.dispatchState) {
              onState(payload.state, payload.dispatchState, payload.revision);
            }
          }
          boundary = buffer.indexOf('\n\n');
        }
        if (terminal || done) break;
      }
      await reader.cancel().catch(() => undefined);
      if (terminal || signal.aborted) return;
    } catch (error) {
      if (signal.aborted) return;
      if (error instanceof DOMException && error.name === 'AbortError') return;
    }
    await new Promise<void>((resolve) => window.setTimeout(resolve, 500));
    if (signal.aborted) return;
    const snapshot = await api<RunSnapshot>(`/api/v1/runs/${runId}`, epoch).catch(() => null);
    if (snapshot) {
      onSnapshot(snapshot);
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
