import type { HtmlPreviewDocument } from './htmlPreviewDocument';

export function prepareHtmlPreview(source: string, signal: AbortSignal): Promise<HtmlPreviewDocument> {
  return new Promise((resolve, reject) => {
    if (signal.aborted) {
      reject(signal.reason);
      return;
    }
    const worker = new Worker(new URL('./htmlPreview.worker.ts', import.meta.url), { type: 'module' });
    const timer = window.setTimeout(fail, 2_000);
    signal.addEventListener('abort', abort, { once: true });
    worker.onmessage = ({ data }: MessageEvent<HtmlPreviewDocument | null>) => {
      if (!data) {
        fail();
        return;
      }
      cleanup();
      resolve(data);
    };
    worker.onerror = worker.onmessageerror = fail;
    try {
      worker.postMessage(source);
    } catch {
      fail();
    }

    function cleanup() {
      window.clearTimeout(timer);
      signal.removeEventListener('abort', abort);
      worker.terminate();
    }
    function fail() {
      cleanup();
      reject(new Error('HTML preview unavailable'));
    }
    function abort() {
      cleanup();
      reject(signal.reason);
    }
  });
}
