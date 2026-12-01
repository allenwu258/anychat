import remarkGfm from 'remark-gfm';
import type { UrlTransform } from 'react-markdown';

export const markdownPlugins = [remarkGfm];

const paragraphChunkSize = 8 * 1024;
const simpleParagraph = /^\p{L}[^\r\n\\<>\x60[\]]*$/u;

export function streamingParagraphChunks(source: string): string[] | undefined {
  if (source.length < paragraphChunkSize * 2) return undefined;
  // Only split independent, unindented paragraphs. A reference, fenced block,
  // container, hard break, or incomplete line structure goes through the full parser.
  const paragraphs = source.split(/\n{2,}/);
  if (!paragraphs.every((paragraph, index) => (paragraph === '' && index === paragraphs.length - 1)
    || simpleParagraph.test(paragraph))) return undefined;

  const chunks: string[] = [];
  let start = 0;
  let boundary = source.indexOf('\n\n', paragraphChunkSize);
  while (boundary >= 0) {
    while (source[boundary + 2] === '\n') boundary++;
    if (boundary + 2 >= source.length) break;
    chunks.push(source.slice(start, boundary));
    start = boundary + 2;
    boundary = source.indexOf('\n\n', start + paragraphChunkSize);
  }
  if (!chunks.length) return undefined;
  chunks.push(source.slice(start));
  return chunks;
}

export const markdownUrl: UrlTransform = (url, attribute, node) => {
  if (attribute !== 'href') return '';
  if (/^https?:\/\//i.test(url)) return url;
  const footnote = node.properties.dataFootnoteRef !== undefined || node.properties.dataFootnoteBackref !== undefined;
  return footnote && url.startsWith('#anychat-footnote-') ? url : '';
};
