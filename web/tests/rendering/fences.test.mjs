import assert from 'node:assert/strict';
import test from 'node:test';
import { collectFences } from '../../src/features/rendering/fences.ts';

const messageId = 'epoch/answer/run';
const backticks = String.fromCharCode(96).repeat(3);

test('a closing run needs a line ending during streaming', () => {
  const partial = backticks + 'js\nconst x = 1;\n' + backticks + ' ';
  assert.equal(collectFences(messageId, partial, true).get(0).closed, false);
  assert.equal(collectFences(messageId, partial, false).get(0).closed, true);
  const invalid = collectFences(messageId, partial + 'continued\n', true).get(0);
  assert.equal(invalid.closed, false);
  assert.equal(invalid.source, 'const x = 1;\n' + backticks + ' continued\n');
  assert.equal(collectFences(messageId, partial + '\r\n', true).get(0).closed, true);
});

test('container prefixes are stripped and original code line endings are preserved', () => {
  const source = '>  ~~~ts extra\r\n>    const 中文 = 1;\r\n>\r\n>    x\r\n>  ~~~ \r\n';
  const block = collectFences(messageId, source, true).get(3);
  assert.equal(block.id, messageId + '/3');
  assert.equal(block.language, 'ts');
  assert.equal(block.source, '  const 中文 = 1;\r\n\r\n  x\r\n');
  assert.equal(block.closed, true);
});

test('implicit container close retains the final newline and never enables highlighting', () => {
  const source = '> ~~~js\r\n> x\r\n> \r\nNext paragraph';
  const block = collectFences(messageId, source, false).get(2);
  assert.equal(block.source, 'x\r\n\r\n');
  assert.equal(block.closed, false);
});

test('GFM footnote fences use the same locations as Markdown and ignore inline backticks', () => {
  const source = 'inline ' + backticks + 'x' + backticks + '\n\n[^foot]:\n    ~~~js\n    x\n    ~~~\n\nsee[^foot]';
  const blocks = collectFences(messageId, source, false);
  assert.equal(blocks.size, 1);
  assert.equal(blocks.get(source.indexOf('~~~')).source, 'x\n');
});

test('an initial BOM is accounted for in block identity and closing line checks', () => {
  const source = '\uFEFF~~~js\nx\n~~~\n';
  const block = collectFences(messageId, source, true).get(0);
  assert.equal(block.id, messageId + '/1');
  assert.equal(block.end, source.length - 1);
  assert.equal(block.closed, true);
});
