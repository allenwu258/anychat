import { parse, postprocess, preprocess } from 'micromark';
import { gfm } from 'micromark-extension-gfm';

export type FenceBlock = {
  id: string;
  start: number;
  end: number;
  language: string | null;
  source: string;
  closed: boolean;
};

const extensions = [gfm()];

export function collectFences(messageId: string, source: string, streaming: boolean): ReadonlyMap<number, FenceBlock> {
  const blocks = new Map<number, FenceBlock>();
  if (!/(?:\x60{3}|~{3})/.test(source)) return blocks;

  const events = postprocess(parse({ extensions }).document().write(preprocess()(source, undefined, true)));
  // Both micromark and mdast omit the optional BOM from their position offsets.
  const bomLength = Number(source.startsWith('\uFEFF'));
  let block: FenceBlock | undefined;
  let inBody = false;
  let openingBreak = false;
  let chunks: string[] = [];
  for (const [phase, token, context] of events) {
    if (token.type === 'codeFenced') {
      if (phase === 'enter') {
        const start = token.start.offset + bomLength;
        block = { id: messageId + '/' + start, start, end: token.end.offset + bomLength, language: null, source: '', closed: false };
        inBody = false;
        openingBreak = false;
        chunks = [];
      } else if (block) {
        // A quote or list can end the fence implicitly and consume its final line ending.
        if (inBody && openingBreak) chunks.push(source.slice(block.end, block.end + 2).match(/^(?:\r\n|\r|\n)/)?.[0] ?? '');
        block.source = chunks.join('');
        blocks.set(token.start.offset, block);
        block = undefined;
      }
    } else if (block && token.type === 'codeFencedFence') {
      if (inBody && phase === 'enter') {
        // A closing run at streaming EOF could still acquire non-whitespace suffix text.
        const after = source[token.end.offset + bomLength];
        block.closed = !streaming || after === '\n' || after === '\r';
        inBody = false;
      } else if (phase === 'exit' && !openingBreak) {
        inBody = true;
      }
    } else if (block && phase === 'enter') {
      if (token.type === 'codeFencedFenceInfo') {
        block.language = context.sliceSerialize(token);
      } else if (inBody && token.type === 'lineEnding') {
        if (openingBreak) chunks.push(context.sliceSerialize(token));
        openingBreak = true;
      } else if (inBody && token.type === 'codeFlowValue') {
        // Respect CommonMark container prefixes and opening indentation, including partial tabs.
        chunks.push(context.sliceSerialize(token));
      }
    }
  }
  return blocks;
}
