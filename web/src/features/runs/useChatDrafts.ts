import { useCallback, useEffect, useRef, useState } from 'react';
import { api, ApiError } from './api';

type Draft = { conversationId: string; body: string; version: number };
type DraftState = {
  text: string;
  saved: Draft | null;
  conflict: Draft | null;
  error: string;
  saving: boolean;
  pending?: Promise<void>;
};

const emptyDraft: DraftState = { text: '', saved: null, conflict: null, error: '', saving: false };
const pathFor = (id: string) => `/api/v1/conversations/${id}/draft`;
const draftDirty = (entry: DraftState) => entry.saved !== null && entry.text !== entry.saved.body;

export function useChatDrafts(epoch: string, conversationId: string | null, reloadKey: number) {
  const records = useRef(new Map<string, DraftState>());
  const paused = useRef(new Set<string>());
  const [, render] = useState(0);
  const keyFor = useCallback((id: string) => `${epoch}/${id}`, [epoch]);
  const read = useCallback((id: string) => records.current.get(keyFor(id)) ?? emptyDraft, [keyFor]);
  const change = useCallback((id: string, patch: Partial<DraftState>) => {
    records.current.set(keyFor(id), { ...read(id), ...patch });
    render((count) => count + 1);
  }, [keyFor, read]);

  const load = useCallback(async (id: string) => {
    const draft = await api<Draft>(pathFor(id), epoch);
    const current = read(id);
    if (paused.current.has(keyFor(id)) || current.saving
      || draft.version <= Math.max(current.saved?.version ?? -1, current.conflict?.version ?? -1)) return;
    if (draftDirty(current) && current.text !== draft.body) {
      change(id, { conflict: draft, error: '' });
    } else {
      change(id, { saved: draft, text: draft.body, conflict: null, error: '' });
    }
  }, [change, epoch, keyFor, read]);

  const save = useCallback(async (id: string, overwrite = false, keepalive = false) => {
    const current = read(id);
    if (current.pending) return current.pending;
    const base = overwrite ? current.conflict ?? current.saved : current.saved;
    if (!base || (current.conflict && !overwrite)) return;
    const text = current.text;
    if (text === base.body) {
      if (overwrite) change(id, { saved: base, conflict: null, error: '' });
      return;
    }
    const body = JSON.stringify({ expectedVersion: base.version, body: text });
    if (keepalive && new TextEncoder().encode(body).byteLength > 60_000) return;
    const pending = (async () => {
      try {
        const saved = await api<Draft>(pathFor(id), epoch, { method: 'PUT', body, keepalive });
        change(id, { saved, conflict: null });
      } catch (cause) {
        if (cause instanceof ApiError && cause.code === 'DRAFT_CONFLICT') {
          const remote = (cause.details as { draft?: Draft } | undefined)?.draft;
          if (remote) {
            if (remote.body === read(id).text) change(id, { saved: remote, conflict: null, error: '' });
            else change(id, { conflict: remote });
            return;
          }
        }
        change(id, { error: cause instanceof Error ? cause.message : '草稿保存失败。' });
      } finally {
        change(id, { saving: false, pending: undefined });
      }
    })();
    change(id, { pending, saving: true, error: '' });
    return pending;
  }, [change, epoch, read]);

  useEffect(() => {
    if (!conversationId || !epoch) return;
    void load(conversationId).catch((cause: unknown) => {
      if (!read(conversationId).saved) change(conversationId, { error: cause instanceof Error ? cause.message : '无法读取草稿。' });
    });
  }, [conversationId, epoch, reloadKey, load, read, change]);

  const draft = conversationId ? read(conversationId) : emptyDraft;
  useEffect(() => {
    if (!conversationId || paused.current.has(keyFor(conversationId)) || !draftDirty(draft)
      || draft.error || draft.saving || draft.conflict) return;
    const timer = window.setTimeout(() => void save(conversationId), 400);
    return () => window.clearTimeout(timer);
  }, [conversationId, draft, keyFor, save]);

  useEffect(() => {
    if (!conversationId) return;
    const onExit = () => {
      if (!paused.current.has(keyFor(conversationId))) void save(conversationId, false, true);
    };
    window.addEventListener('pagehide', onExit);
    return () => {
      window.removeEventListener('pagehide', onExit);
      if (!paused.current.has(keyFor(conversationId))) void save(conversationId);
    };
  }, [conversationId, keyFor, save]);

  async function prepare(id: string, text: string, priorVersion?: number): Promise<number> {
    paused.current.add(keyFor(id));
    await read(id).pending;
    if (priorVersion !== undefined) return priorVersion;
    if (read(id).text !== text) throw new Error('输入已更新，请重新发送。');
    if (!read(id).conflict) await save(id);
    const current = read(id);
    if (current.conflict) throw new Error('请先处理草稿冲突。');
    if (current.saved?.body !== text) throw new Error(current.error || '草稿尚未保存，请重试。');
    return current.saved.version;
  }

  async function accepted(id: string, text: string, version: number) {
    const current = read(id);
    // Mirror the CAS clear first. A newer remote version will replace this on the next read.
    if (current.text === text && !current.conflict) {
      change(id, { text: '', saved: { conversationId: id, body: '', version }, error: '' });
    }
    paused.current.delete(keyFor(id));
    await load(id).catch(() => undefined);
  }

  function resume(id: string) {
    paused.current.delete(keyFor(id));
    render((count) => count + 1);
  }

  return {
    draft,
    setText: (text: string) => { if (conversationId) change(conversationId, { text, error: '' }); },
    useRemote: () => {
      if (conversationId && draft.conflict) change(conversationId, { text: draft.conflict.body, saved: draft.conflict, conflict: null, error: '' });
    },
    overwrite: () => { if (conversationId) void save(conversationId, true); },
    retry: () => {
      if (!conversationId) return;
      if (draft.saved) void save(conversationId);
      else void load(conversationId).catch((cause: unknown) => change(conversationId, { error: cause instanceof Error ? cause.message : '无法读取草稿。' }));
    },
    prepare, accepted, resume,
  };
}
