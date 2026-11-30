import { useCallback, useEffect, useRef, useState } from 'react';
import { api, ApiError, RunSnapshot, watchRun } from './api';
import { applyRunEvent, mergeRunSnapshot } from './runOutput';

export function useObservedRun(
  epoch: string | null,
  runId: string | null,
  onExpired: () => void,
  onError: (message: string) => void,
) {
  const [observation, setObservation] = useState<{ epoch: string; snapshot: RunSnapshot } | null>(null);
  const current = useRef<typeof observation>(null);
  const target = useRef({ epoch, runId });
  target.current = { epoch, runId };
  const receive = useCallback((incoming: RunSnapshot) => {
    if (!epoch || incoming.runId !== runId || target.current.epoch !== epoch || target.current.runId !== runId) return;
    const previous = current.current?.epoch === epoch ? current.current.snapshot : null;
    const next = { epoch, snapshot: mergeRunSnapshot(previous, incoming) };
    current.current = next;
    setObservation(next);
  }, [epoch, runId]);

  useEffect(() => {
    if (!epoch || !runId) return;
    const controller = new AbortController();
    const { signal } = controller;
    const snapshot = current.current;
    if (snapshot?.epoch !== epoch || snapshot.snapshot.runId !== runId) current.current = null;
    void api<RunSnapshot>(`/api/v1/runs/${runId}`, epoch, { signal })
      .then((incoming) => { if (!signal.aborted) receive(incoming); })
      .catch((error: unknown) => {
        if (signal.aborted) return;
        if (error instanceof ApiError && error.status === 401) onExpired();
        else onError(error instanceof Error ? error.message : '无法读取任务状态。');
      });
    void watchRun(runId, epoch, signal, (event) => {
      if (signal.aborted) return 'ignored';
      const result = applyRunEvent(current.current?.snapshot ?? null, event, { epoch, runId });
      if (result.status === 'applied') receive(result.snapshot);
      return result.status;
    }, onExpired);
    return () => controller.abort();
  }, [epoch, runId, receive, onError, onExpired]);

  const snapshot = observation?.epoch === epoch && observation?.snapshot.runId === runId
    ? observation.snapshot : null;
  return { snapshot, receive };
}
