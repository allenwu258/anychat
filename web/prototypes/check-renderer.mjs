import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve, sep } from 'node:path';
import { chromium } from 'playwright-core';
import { build } from 'vite';

const output = await mkdtemp(join(tmpdir(), 'anychat-renderer-'));
const types = { html: 'text/html; charset=utf-8', js: 'text/javascript', wasm: 'application/wasm' };
const server = createServer(async (request, response) => {
  const file = resolve(output, '.' + new URL(request.url, 'http://localhost').pathname);
  if (!file.startsWith(output + sep)) return response.writeHead(404).end();
  try {
    const asset = await readFile(file);
    const type = types[file.split('.').at(-1)] ?? 'application/octet-stream';
    const script = file.includes('diagram.worker') ? "'self' 'wasm-unsafe-eval'" : "'self'";
    response.writeHead(200, {
      'Content-Type': type,
      'Content-Security-Policy': `default-src 'self'; script-src ${script}; style-src 'self' 'unsafe-inline'; worker-src 'self'; img-src 'self' data:`,
    }).end(asset);
  } catch {
    response.writeHead(404).end();
  }
});

let browser;
try {
  await build({
    logLevel: 'warn',
    build: {
      outDir: output,
      rollupOptions: { input: resolve('prototypes/renderer.html') },
    },
    worker: { format: 'es' },
  });
  await new Promise((ready) => server.listen(0, '127.0.0.1', ready));
  const origin = `http://127.0.0.1:${server.address().port}`;
  browser = await chromium.launch({ channel: process.env.ANYCHAT_BROWSER_CHANNEL ?? 'msedge' });
  const page = await browser.newPage();
  const external = [];
  await page.route('**/*', (route) => {
    if (!route.request().url().startsWith(origin + '/')) {
      external.push(route.request().url());
      return route.abort();
    }
    return route.continue();
  });
  await page.goto(origin + '/prototypes/renderer.html');
  await page.waitForFunction(() => document.body.dataset.result || document.body.dataset.error);
  const { result, error } = await page.evaluate(() => ({ ...document.body.dataset }));
  assert.equal(error, undefined);
  assert.deepEqual(external, []);
  console.log(result);
} finally {
  await browser?.close();
  if (server.listening) await new Promise((closed) => server.close(closed));
  await rm(output, { recursive: true, force: true });
}
