import assert from 'node:assert/strict';
import { cpus, release, totalmem } from 'node:os';
import { join, resolve } from 'node:path';
import { parseArgs } from 'node:util';
import { withBrowserFixture } from './browserFixture.mjs';
import { verifyAssistants } from './assistants.browser.mjs';
import { verifyMarkdown } from './markdown.browser.mjs';
import { verifyRichContent } from './richContent.browser.mjs';
import { verifyStreamRecovery } from './stream.browser.mjs';
import { verifyBlockFallback } from './fallback.browser.mjs';
import { measureHistory, measureRendering } from './performance.browser.mjs';

const { positionals: [bundle], values } = parseArgs({
  allowPositionals: true,
  options: { desktop: { type: 'boolean' }, 'tls-address': { type: 'string' }, 'browser-exe': { type: 'string' }, performance: { type: 'boolean' } },
});
assert(bundle, 'Pass the directory containing the extracted Windows release');
const launcher = join(resolve(bundle), 'anychat-launcher.exe');
const options = { desktop: values.desktop, tlsAddress: values['tls-address'], executablePath: values['browser-exe'] };
const result = {};
await withBrowserFixture(launcher, options, async (fixture) => {
  const browser = fixture.browser.version();
  const assistants = await verifyAssistants(fixture);
  const markdown = await verifyMarkdown(fixture);
  const stream = await verifyStreamRecovery(fixture, options.tlsAddress);
  const fallback = await verifyBlockFallback(fixture);
  const richContent = await verifyRichContent(fixture, options);
  const host = { os: release(), cpu: cpus()[0]?.model.trim(), memoryMiB: Math.round(totalmem() / 1024 ** 2), browser };
  Object.assign(result, { host, assistants, markdown, stream, fallback, richContent });
});
if (values.performance) {
  await withBrowserFixture(launcher, { executablePath: options.executablePath }, async (fixture) => {
    result.performance = await measureRendering(fixture);
    result.performance.history = await measureHistory(fixture);
  });
}
console.log(JSON.stringify(result));
