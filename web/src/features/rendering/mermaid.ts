import { maxDiagramSourceBytes, maxDiagramSvgBytes } from './mermaidProtocol';
import type { DiagramRequest, DiagramReply } from './mermaidProtocol';
import type { RenderTheme } from './RichContent';

export type DiagramImage = { url: string; release: () => void };
type Subscriber = (blob: Blob | null) => void;
type Job = DiagramRequest & { key: string; subscribers: Set<Subscriber> };

const jobs = new Map<string, Job>();
const cache = new Map<string, { blob: Blob | null; cost: number }>();
const cacheBudget = 2 * 1024 * 1024;
const startupTimeoutMs = 15_000;
const layoutTimeoutMs = 2_000;
let cacheCost = 0;
let id = 0;
let worker: Worker | undefined;
let workerReady = false;
let active: { job: Job; timer: number } | undefined;

export function renderDiagram(source: string, theme: RenderTheme, signal: AbortSignal): Promise<DiagramImage> {
  return new Promise((resolve, reject) => {
    if (signal.aborted || !source.trim() || source.length > maxDiagramSourceBytes) {
      reject(signal.aborted ? signal.reason : new Error('Diagram source exceeds the limit'));
      return;
    }
    const key = theme + '\0' + source;
    const receive = (blob: Blob | null) => {
      if (!blob) {
        reject(new Error('Diagram render unavailable'));
        return;
      }
      const url = URL.createObjectURL(blob);
      resolve({ url, release: () => URL.revokeObjectURL(url) });
    };
    const cached = cache.get(key);
    if (cached) {
      cache.delete(key);
      cache.set(key, cached);
      receive(cached.blob);
      return;
    }

    const job = jobs.get(key) ?? { id: ++id, key, source, theme, subscribers: new Set<Subscriber>() };
    jobs.set(key, job);
    job.subscribers.add(complete);
    signal.addEventListener('abort', cancel, { once: true });
    dispatch();

    function cancel() {
      job.subscribers.delete(complete);
      if (!job.subscribers.size && job !== active?.job) jobs.delete(key);
      reject(signal.reason);
    }

    function complete(blob: Blob | null) {
      signal.removeEventListener('abort', cancel);
      receive(blob);
    }
  });
}

function finish(svg: string | null, remember: boolean) {
  if (!active) return;
  const { job, timer } = active;
  window.clearTimeout(timer);
  active = undefined;
  jobs.delete(job.key);
  const blob = svg && svg.length <= maxDiagramSvgBytes ? new Blob([svg], { type: 'image/svg+xml' }) : null;
  if (remember) {
    const cost = (blob?.size ?? 0) + job.key.length * 2 + 128;
    for (const [key, entry] of cache) {
      if (cacheCost + cost <= cacheBudget) break;
      cache.delete(key);
      cacheCost -= entry.cost;
    }
    cache.set(job.key, { blob, cost });
    cacheCost += cost;
  }
  for (const receive of job.subscribers) receive(blob);
}

function workerFailed() {
  worker?.terminate();
  worker = undefined;
  workerReady = false;
  finish(null, false);
  queueMicrotask(dispatch);
}

function startLayout() {
  if (!active || !worker) return;
  const { job } = active;
  window.clearTimeout(active.timer);
  if (!job.subscribers.size) {
    finish(null, false);
    dispatch();
    return;
  }
  active.timer = window.setTimeout(workerFailed, layoutTimeoutMs);
  try {
    worker.postMessage({ id: job.id, source: job.source, theme: job.theme } satisfies DiagramRequest);
  } catch {
    workerFailed();
  }
}

function dispatch() {
  if (active) return;
  const job = jobs.values().next().value;
  if (!job) return;

  active = { job, timer: 0 };
  if (workerReady) {
    startLayout();
    return;
  }
  try {
    active.timer = window.setTimeout(workerFailed, startupTimeoutMs);
    const instance = new Worker(new URL('./mermaid.worker.ts', import.meta.url), { type: 'module' });
    worker = instance;
    instance.onmessage = ({ data }: MessageEvent<DiagramReply>) => {
      if (worker !== instance) return;
      if (data.kind === 'ready') {
        workerReady = true;
        startLayout();
      } else if (data.kind === 'unavailable') {
        workerFailed();
      } else if (data.id === active?.job.id) {
        finish(data.svg, true);
        dispatch();
      }
    };
    instance.onerror = instance.onmessageerror = () => {
      if (worker === instance) workerFailed();
    };
  } catch {
    workerFailed();
  }
}
