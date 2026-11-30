import type { RenderTheme } from './RichContent';

export const maxDiagramSourceBytes = 24 * 1024;
export const maxDiagramSvgBytes = 512 * 1024;

export type DiagramRequest = { id: number; source: string; theme: RenderTheme };
export type DiagramReply = { kind: 'ready' } | { kind: 'unavailable' } | { kind: 'result'; id: number; svg: string | null };

export function diagramSource(source: string): string {
  // Strip diagram-level configuration before the host chooses the renderer and its options.
  const lines = source.split(/\r\n|\r|\n/);
  const start = lines.findIndex((line) => line.trim());
  const end = lines[start]?.trim() === '---'
    ? lines.findIndex((line, index) => index > start && line.trim() === '---') : -1;
  return lines.slice(end + 1).join('\n').replace(/%%\{[\s\S]*?\}%%/g, '')
    .replace(/^[ \t]*click[ \t]+.*$/gim, '');
}
