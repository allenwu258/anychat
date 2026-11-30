import { assertSelfContainedSvgForDom, initMerman, renderSvg, resourceOptions } from '@mermanjs/web-render';
import { diagramSource, maxDiagramSourceBytes, maxDiagramSvgBytes } from './mermaidProtocol';
import type { DiagramRequest, DiagramReply } from './mermaidProtocol';

const encoder = new TextEncoder();
const resources = resourceOptions('constrained', {
  max_source_bytes: maxDiagramSourceBytes,
  max_model_items: 1_200,
  max_svg_bytes: maxDiagramSvgBytes,
  max_svg_elements: 5_000,
});

void initMerman().then(
  () => self.postMessage({ kind: 'ready' } satisfies DiagramReply),
  () => self.postMessage({ kind: 'unavailable' } satisfies DiagramReply),
);

self.onmessage = ({ data }: MessageEvent<DiagramRequest>) => {
  let svg: string | null = null;
  try {
    if (encoder.encode(data.source).length <= maxDiagramSourceBytes) {
      const rendered = renderSvg(diagramSource(data.source), {
        resources,
        site_config: { securityLevel: 'strict' },
        presentation: { theme: { appearance: data.theme } },
      });
      if (encoder.encode(rendered).length <= maxDiagramSvgBytes) {
        assertSelfContainedSvgForDom(rendered);
        svg = rendered;
      }
    }
  } catch {
    // A diagram with invalid, unsafe, or unsupported content remains available as source.
  }
  self.postMessage({ kind: 'result', id: data.id, svg } satisfies DiagramReply);
};
