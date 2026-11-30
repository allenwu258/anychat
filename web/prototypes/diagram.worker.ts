import { initMerman, renderSvg } from '@mermanjs/web-render';

self.onmessage = async (event: MessageEvent<string[]>) => {
  try {
    await initMerman();
    self.postMessage(event.data.map((source) => renderSvg(source)));
  } catch (error) {
    self.postMessage({ error: String(error) });
  }
};
