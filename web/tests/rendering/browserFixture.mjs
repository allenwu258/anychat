import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';
import { chromium } from 'playwright-core';

export async function until(check, message, timeout = 8_000) {
  const deadline = performance.now() + timeout;
  do {
    const value = await check();
    if (value) return value;
    await delay(20);
  } while (performance.now() < deadline);
  throw new Error(message);
}

export async function withBrowserFixture(launcher, options, exercise) {
  const data = await mkdtemp(join(tmpdir(), 'anychat-rendering-'));
  const streams = new Map();
  const upstream = createServer(async (request, response) => {
    try {
      if (request.url === '/api/tags') {
        response.setHeader('content-type', 'application/json');
        response.end(JSON.stringify({ models: [{ name: 'fixture:latest' }] }));
        return;
      }
      assert.equal(request.url, '/api/chat');
      const chunks = await Array.fromAsync(request);
      const input = JSON.parse(Buffer.concat(chunks).toString()).messages.at(-1).content;
      response.setHeader('content-type', 'application/x-ndjson');
      const emit = (message) => response.write(JSON.stringify({ message, done: false }) + '\n');
      const done = () => response.end(JSON.stringify({ done: true, done_reason: 'stop' }) + '\n');
      if (input === '请回复：连接成功') {
        emit({ content: '连接成功' });
        done();
      } else {
        emit({ thinking: '### 思考内容\n\n先分析 **输入**。' });
        streams.set(input, { emit, done });
      }
    } catch (error) {
      response.destroy(error);
    }
  });
  let child;
  let childExit;
  let browser;
  let stopService;
  try {
    const address = options.tlsAddress;
    const tlsArgs = address ? await tlsArguments(data, address) : [];
    upstream.listen(0, '127.0.0.1');
    await once(upstream, 'listening');
    child = spawn(launcher, ['--mode', 'service', '--data-dir', data, '--frontend-bind', address ?? 'loopback',
      '--backend-port', 'auto', '--frontend-port', 'auto', ...tlsArgs], { windowsHide: true });
    child.stdin.on('error', () => {});
    childExit = once(child, 'exit').then(([code]) => code);
    let stderr = '';
    child.stderr.on('data', (chunk) => { stderr += chunk; });
    const lines = [];
    createInterface({ input: child.stdout }).on('line', (line) => lines.push(line));
    const waitLine = (pattern, start = 0) => until(() => {
      if (child.exitCode !== null) throw new Error('Launcher exited: ' + stderr.trim());
      return lines.slice(start).map((line) => line.match(pattern)).find(Boolean);
    }, 'Timed out waiting for Launcher to announce its entry point');

    const [, origin] = await waitLine(/^本机管理入口: (http:\/\/127\.0\.0\.1:\d+)$/);
    const pair = async (entry = 'local') => {
      const start = lines.length;
      child.stdin.write('pair ' + entry + '\n');
      const [, url] = await waitLine(/^(https?:\/\/[0-9.]+:\d+\/#ticket=\S+)$/, start);
      return new URL(url);
    };
    const authenticate = async () => {
      const url = await pair();
      const ticket = new URLSearchParams(url.hash.slice(1)).get('ticket');
      const bootstrap = await fetch(origin + '/api/v1/bootstrap', {
        method: 'POST', headers: { Origin: origin, 'Content-Type': 'application/json' },
        body: JSON.stringify({ ticket }), signal: AbortSignal.timeout(8_000),
      });
      assert.equal(bootstrap.status, 200);
      const session = await bootstrap.json();
      const request = async (path, method = 'GET', body) => {
        const response = await fetch(origin + '/api/v1' + path, {
          method, signal: AbortSignal.timeout(15_000),
          headers: { Origin: origin, Authorization: 'Bearer ' + session.sessionToken,
            'X-Workspace-Epoch': session.epoch, 'Content-Type': 'application/json' },
          body: body === undefined ? undefined : JSON.stringify(body),
        });
        assert(response.ok, method + ' ' + path + ' returned ' + response.status + ': ' + (response.ok ? '' : await response.text()));
        return response.status === 204 ? null : response.json();
      };
      return { session, request };
    };
    const { session, request } = await authenticate();
    const provider = await request('/providers', 'POST', {
      name: 'Local renderer fixture', baseUrl: 'http://127.0.0.1:' + upstream.address().port + '/api',
      protocol: 'ollama_chat', connectionKind: 'local', authKind: 'none', compatOptions: {},
    });
    const providerPath = '/providers/' + provider.id;
    assert.equal((await request(providerPath + '/test', 'POST', {})).status, 'passed');
    await request(providerPath + '/models/refresh', 'POST', {});
    const model = await request(providerPath + '/models', 'POST', {
      expectedProviderVersion: provider.version, upstreamId: 'fixture:latest', displayName: 'Renderer fixture',
    });
    assert.equal((await request('/models/' + model.id + '/test', 'POST', {})).status, 'passed');
    const { items: assistants } = await request('/assistants');
    const owner = assistants.find((item) => item.isDefault);
    const assistant = await request('/assistants/' + owner.id + '/model', 'PATCH', {
      modelId: model.id, expectedModelRevision: owner.modelRevision,
    });
    const createConversation = () => request('/assistants/' + assistant.id + '/conversations', 'POST', {});
    browser = await chromium.launch({
      ...(options.executablePath ? { executablePath: options.executablePath } : { channel: 'msedge' }),
      headless: true, args: ['--no-proxy-server'],
    });
    stopService = () => {
      if (!child.stdin.writableEnded) child.stdin.end('quit\n');
      return childExit;
    };
    await exercise({
      browser, request, session, origin, provider, model, assistant, createConversation, pair, stopService, authenticate,
      revoke: () => child.stdin.write('revoke\n'),
      stage: async (input) => {
        const stream = await until(() => streams.get(input), 'Upstream did not receive the fixture prompt');
        streams.delete(input);
        return stream;
      },
      desktop: (run) => withDesktop(launcher, data, run),
    });
  } finally {
    await browser?.close();
    if (childExit) {
      if (!child.stdin.writableEnded) child.stdin.end('quit\n');
      if (!await Promise.race([childExit.then(() => true), delay(5_000, false, { ref: false })])) {
        child.kill();
        await childExit;
      }
    }
    upstream.closeAllConnections();
    await new Promise((resolve) => upstream.close(resolve));
    await rm(data, { recursive: true, force: true, maxRetries: 4 });
  }
}

export async function openChat(fixture, conversation, configure) {
  const { browser, origin, session } = fixture;
  const context = await browser.newContext({ colorScheme: 'light', viewport: { width: 1280, height: 800 } });
  const assets = new Set();
  const problems = [];
  context.on('request', (request) => {
    if (!request.url().startsWith(origin + '/api/')) assets.add(request.url().replace(origin, ''));
  });
  context.on('requestfailed', (request) => {
    if (request.url().includes('/assets/')) problems.push(request.url() + ' ' + request.failure()?.errorText);
  });
  const page = await context.newPage();
  page.setDefaultTimeout(8_000);
  page.on('pageerror', (problem) => problems.push(String(problem)));
  page.on('console', (event) => {
    if (event.type() === 'error' && /worker|content security|mime type/i.test(event.text())) problems.push(event.text());
  });
  await page.addInitScript((token) => {
    if (window !== window.top) return;
    sessionStorage.setItem('anychat.sessionToken', token);
    Object.defineProperty(navigator.clipboard, 'writeText', { value: async (value) => { window.lastCopied = value; } });
  }, session.sessionToken);
  await configure?.(page);
  await page.goto(origin + '/?conversation=' + conversation.id);
  return { page, context, assets, problems };
}

async function tlsArguments(data, address) {
  const cert = join(data, 'cert.pem');
  const key = join(data, 'key.pem');
  const config = join(data, 'openssl.cnf');
  await writeFile(config, '[req]\ndistinguished_name = dn\n[dn]\n');
  execFileSync('openssl', ['req', '-config', config, '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
    '-subj', '/CN=' + address, '-addext', 'subjectAltName=IP:' + address, '-keyout', key, '-out', cert],
  { windowsHide: true, stdio: ['ignore', 'ignore', 'pipe'] });
  return ['--tls-cert', cert, '--tls-key', key];
}

async function withDesktop(launcher, data, exercise) {
  const portProbe = createServer().listen(0, '127.0.0.1');
  await once(portProbe, 'listening');
  const port = portProbe.address().port;
  await new Promise((resolve) => portProbe.close(resolve));
  const desktop = spawn(join(dirname(launcher), 'anychat.exe'), ['--data-dir', data], {
    windowsHide: true, env: { ...process.env,
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: '--remote-debugging-port=' + port + ' --remote-debugging-address=127.0.0.1' },
  });
  const exited = once(desktop, 'exit');
  let webView;
  try {
    const debuggerUrl = 'http://127.0.0.1:' + port;
    await until(async () => {
      const response = await fetch(debuggerUrl + '/json/version', { signal: AbortSignal.timeout(500) }).catch(() => null);
      return response?.ok;
    }, 'WebView2 debugging endpoint did not open', 10_000);
    webView = await chromium.connectOverCDP(debuggerUrl, { timeout: 4_000 });
    const page = webView.contexts()[0].pages()[0];
    await page.waitForURL(/^http:\/\/127\.0\.0\.1:\d+\//);
    await page.waitForFunction(() => !!sessionStorage.getItem('anychat.sessionToken'));
    await exercise(page);
  } finally {
    await webView?.close();
    if (desktop.exitCode === null) desktop.kill();
    await exited;
  }
}
