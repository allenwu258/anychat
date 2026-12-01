import assert from 'node:assert/strict';
import test from 'node:test';
import { streamingParagraphChunks } from '../../src/features/rendering/markdown.ts';

const paragraphs = '这里是 **常规段落**。\n\n'.repeat(1250);

test('stable Markdown chunks preserve their boundaries when prose is appended', () => {
  const source = paragraphs + '本轮末段';
  const before = streamingParagraphChunks(source);
  const after = streamingParagraphChunks(source + '\n\n新增段落');
  assert(before.length > 1);
  assert.deepEqual(before.slice(0, -1), after.slice(0, before.length - 1));
  assert.equal(before.join('\n\n'), source);
});

test('reference definitions, containers and multi-line blocks use a whole-document parse', () => {
  for (const suffix of ['[ref]: https://example.test', '~~~js\ncode\n~~~', '- 列表', '表格\n| --- |', '> 引用', '段落1\n段落2']) {
    assert.equal(streamingParagraphChunks(paragraphs + suffix), undefined, suffix);
  }
});

test('trailing blank lines do not produce an empty Markdown chunk', () => {
  const source = paragraphs + '\n'.repeat(8500);
  const chunks = streamingParagraphChunks(source);
  assert(chunks.length > 1);
  assert(chunks.every((chunk) => chunk.trim()));
  assert.equal(chunks.join('\n\n'), source);
});
