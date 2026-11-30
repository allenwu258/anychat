import { buildHtmlPreview } from './htmlPreviewDocument';

self.onmessage = ({ data }: MessageEvent<string>) => {
  try {
    self.postMessage(buildHtmlPreview(data));
  } catch {
    self.postMessage(null);
  }
};
