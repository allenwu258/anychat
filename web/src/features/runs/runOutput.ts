import { isTerminal, RunSnapshot, RunSseEvent } from './api';

type Update =
  | { status: 'applied'; snapshot: RunSnapshot }
  | { status: 'ignored' | 'resync' };

export function mergeRunSnapshot(current: RunSnapshot | null, incoming: RunSnapshot): RunSnapshot {
  if (current?.runId !== incoming.runId) return incoming;
  if (current.revision > incoming.revision || (isTerminal(current.state) && !isTerminal(incoming.state))) return current;
  if (current.revision === incoming.revision && incoming.reasoning && incoming.reasoning.text === undefined
    && current.reasoning?.text !== undefined) {
    return { ...incoming, reasoning: { ...incoming.reasoning, text: current.reasoning.text } };
  }
  return incoming;
}

export function applyRunEvent(
  current: RunSnapshot | null,
  event: RunSseEvent,
  expected: { epoch: string; runId: string },
): Update {
  const { epoch, runId, revision } = event.payload;
  if (epoch !== expected.epoch || runId !== expected.runId || !Number.isSafeInteger(revision) || revision < 0) {
    return { status: 'resync' };
  }
  if (event.type === 'snapshot' || event.type === 'terminal') {
    const snapshot = mergeRunSnapshot(current, event.payload);
    return snapshot === current ? { status: 'ignored' } : { status: 'applied', snapshot };
  }
  if (!current || current.runId !== runId) return { status: 'resync' };
  if (revision <= current.revision || isTerminal(current.state)) return { status: 'ignored' };
  if (event.payload.baseRevision !== current.revision || revision !== current.revision + 1) {
    return { status: 'resync' };
  }

  const snapshot = { ...current, revision };
  if (event.payload.answerStartedAt !== undefined) snapshot.answerStartedAt = event.payload.answerStartedAt;
  if (event.payload.reasoning) {
    snapshot.reasoning = { ...current.reasoning, ...event.payload.reasoning };
  }
  if (event.type === 'state') {
    snapshot.state = event.payload.state;
    snapshot.dispatchState = event.payload.dispatchState;
  } else if (event.type === 'delta') {
    snapshot.text += event.payload.textDelta;
    if (event.payload.reasoningDelta && snapshot.reasoning) {
      snapshot.reasoning = {
        ...snapshot.reasoning,
        text: (snapshot.reasoning.text ?? '') + event.payload.reasoningDelta,
      };
    }
  }
  return { status: 'applied', snapshot };
}
