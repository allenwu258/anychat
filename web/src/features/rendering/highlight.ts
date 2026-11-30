import type { HighlightLanguage, HighlightRequest, HighlightResult, HighlightToken } from './highlightProtocol';

type Listener = (tokens: HighlightToken[] | null) => void;
type Job = HighlightRequest & { key: string; listeners: Set<Listener> };
type CacheEntry = { tokens: HighlightToken[] | null; cost: number };

const cache = new Map<string, CacheEntry>();
const jobs = new Map<string, Job>();
const cacheBudget = 512 * 1024;
const jobTimeoutMs = 2_000;
let cacheCost = 0;
let nextId = 0;
let worker: Worker | undefined;
let unavailable = false;
let active: { job: Job; timer: number } | undefined;

export function subscribeHighlight(language: HighlightLanguage, source: string, listener: Listener): () => void {
  // Both themes are returned together. The in-memory cache belongs to this build of the engine.
  const key = language + '\0' + source;
  const cached = cache.get(key);
  if (cached) {
    cache.delete(key);
    cache.set(key, cached);
    listener(cached.tokens);
    return () => {};
  }
  if (unavailable) return () => {};

  const job = jobs.get(key) ?? { key, id: ++nextId, language, source, listeners: new Set<Listener>() };
  job.listeners.add(listener);
  jobs.set(key, job);
  dispatch();
  return () => {
    job.listeners.delete(listener);
    if (job !== active?.job && !job.listeners.size && jobs.get(key) === job) jobs.delete(key);
  };
}

function cacheResult(key: string, tokens: HighlightToken[] | null) {
  const cost = 128 + key.length * 2 + (tokens ? key.length * 2 + tokens.length * 96 : 0);
  while (cacheCost + cost > cacheBudget && cache.size) {
    const [oldKey, oldEntry] = cache.entries().next().value!;
    cache.delete(oldKey);
    cacheCost -= oldEntry.cost;
  }
  cache.set(key, { tokens, cost });
  cacheCost += cost;
}

function finish(tokens: HighlightToken[] | null) {
  if (!active) return;
  const { job, timer } = active;
  window.clearTimeout(timer);
  active = undefined;
  jobs.delete(job.key);
  cacheResult(job.key, tokens);
  for (const listener of job.listeners) listener(tokens);
}

function disableWorker() {
  unavailable = true;
  worker?.terminate();
  worker = undefined;
  finish(null);
  jobs.clear();
}

function dispatch() {
  if (active || unavailable) return;
  const job = jobs.values().next().value;
  if (!job) return;

  try {
    if (!worker) {
      const created = new Worker(new URL('./highlight.worker.ts', import.meta.url), { type: 'module' });
      worker = created;
      created.onmessage = ({ data }: MessageEvent<HighlightResult>) => {
        if (worker !== created || active?.job.id !== data.id) return;
        finish(data.tokens);
        dispatch();
      };
      created.onerror = created.onmessageerror = () => {
        if (worker === created) disableWorker();
      };
    }

    const timer = window.setTimeout(() => {
      worker?.terminate();
      worker = undefined;
      finish(null);
      dispatch();
    }, jobTimeoutMs);
    active = { job, timer };
    worker.postMessage({ id: job.id, source: job.source, language: job.language } satisfies HighlightRequest);
  } catch {
    disableWorker();
  }
}
