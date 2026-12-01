import assert from 'node:assert/strict';
import { spawn, execFileSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { copyFile, mkdir, readdir, readFile } from 'node:fs/promises';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';
import { parseArgs } from 'node:util';

const { positionals: [bundle, data], values: options } = parseArgs({
  allowPositionals: true,
  options: { desktop: { type: 'boolean' }, performance: { type: 'boolean' }, 'previous-bundle': { type: 'string' } },
});
assert(bundle && data);
const launcher = join(bundle, 'anychat-launcher.exe');
const serviceArgs = (directory) => ['--mode', 'service', '--data-dir', directory, '--frontend-bind', 'loopback',
  '--backend-port', 'auto', '--frontend-port', 'auto'];
const processes = new Set();
const tests = [];

function startLauncher(arguments_, executable = launcher) {
  const child = spawn(executable, arguments_, { windowsHide: true });
  const ready = performance.now();
  processes.add(child);
  child.stdin.on('error', () => {});
  child.stderr.resume();
  const lines = createInterface({ input: child.stdout });
  const matches = new Map();
  lines.on('line', (line) => {
    for (const [pattern, receive] of matches) {
      const match = line.match(pattern);
      if (match) receive(match);
    }
  });
  const exited = once(child, 'exit').then(([code]) => {
    processes.delete(child);
    return code;
  });

  const line = async (pattern) => {
    let timeout;
    try {
      return await Promise.race([
        new Promise((resolve) => matches.set(pattern, resolve)),
        exited.then((code) => { throw Error(`Launcher exited early (${code})`); }),
        new Promise((_, reject) => { timeout = setTimeout(() => reject(Error('Launcher output timed out')), 30000); }),
      ]);
    } finally {
      clearTimeout(timeout);
      matches.delete(pattern);
    }
  };
  return { child, ready, exited, line };
}

async function service(directory = data, executable = launcher) {
  const running = startLauncher(serviceArgs(directory), executable);
  const [, origin] = await running.line(/^本机管理入口: (http:\/\/127\.0\.0\.1:\d+)$/);
  const paired = running.line(/^http:\/\/127\.0\.0\.1:\d+\/#ticket=([^\s]+)$/);
  running.child.stdin.write('pair local\n');
  const [, ticket] = await paired;
  const health = await fetch(origin + '/api/v1/health', { signal: AbortSignal.timeout(5000) });
  assert.equal(health.status, 200);
  assert.equal((await health.json()).runtimeMode, 'service');
  const startMs = Math.round(performance.now() - running.ready);
  const index = await fetch(origin, { signal: AbortSignal.timeout(5000) });
  assert.equal(index.status, 200);
  const asset = (await index.text()).match(/src="([^"]+\.js)"/)?.[1];
  assert(asset, 'production web entry must contain a JavaScript asset');
  const script = await fetch(new URL(asset, origin));
  assert.equal(script.status, 200);
  await script.arrayBuffer();
  const bootstrap = await fetch(origin + '/api/v1/bootstrap', {
    method: 'POST', headers: { Origin: origin, 'Content-Type': 'application/json' },
    body: JSON.stringify({ ticket }),
  });
  assert.equal(bootstrap.status, 200);
  const session = await bootstrap.json();

  async function request(path, method = 'GET', payload) {
    const response = await fetch(origin + '/api/v1' + path, {
      method, signal: AbortSignal.timeout(path.startsWith('/restore/') ? 120000 : 8000),
      headers: {
        Origin: origin, Authorization: 'Bearer ' + session.sessionToken,
        'X-Workspace-Epoch': session.epoch, 'Content-Type': 'application/json',
      },
      body: payload === undefined ? undefined : JSON.stringify(payload),
    });
    assert(response.ok, `${method} ${path} returned ${response.status}: ${response.ok ? '' : await response.text()}`);
    return response.status === 204 ? null : response.json();
  }
  return { ...running, origin, request, session, startMs, async stop() {
    running.child.stdin.end('quit\n');
    assert.equal(await running.exited, 0);
  } };
}

async function recoverAfterCrash(serviceBeforeCrash, conversation) {
  const { request } = serviceBeforeCrash;
  const accepted = await request('/conversations/' + conversation.id + '/runs', 'POST', {
    kind: 'send', text: '模拟进程意外退出'.repeat(100), clientRequestId: randomUUID(),
    expectedConversationVersion: conversation.version,
  });
  const runPath = '/runs/' + accepted.runId;
  let observed;
  const deadline = performance.now() + 5000;
  do {
    observed = await request(runPath);
    if (observed.text) break;
    assert(['queued', 'running'].includes(observed.state), JSON.stringify(observed));
    await delay(20);
  } while (performance.now() < deadline);
  assert(observed.text);
  assert.equal(observed.state, 'running');
  assert.equal(observed.reasoning.text, '本地模拟思考。');
  assert(observed.reasoning.endedAt >= observed.reasoning.startedAt);
  serviceBeforeCrash.child.kill();
  await serviceBeforeCrash.exited;
  const recovered = await service();
  const run = await recovered.request(runPath);
  assert.equal(run.state, 'interrupted');
  assert.equal(run.text, '');
  assert.deepEqual(run.reasoning, observed.reasoning);
  await recovered.stop();
}

async function completeRun(request, conversation, text) {
  const { runId } = await request('/conversations/' + conversation.id + '/runs', 'POST', {
    kind: 'send', text, clientRequestId: randomUUID(),
    expectedConversationVersion: conversation.version,
  });
  const deadline = performance.now() + 8_000;
  let full;
  do {
    full = await request('/runs/' + runId);
    if (!['queued', 'running'].includes(full.state)) break;
    await delay(25);
  } while (performance.now() < deadline);
  assert.equal(full.state, 'succeeded');
  assert(full.text.includes(text));
  return full;
}

async function verifyCompletedRun({ request }) {
  const conversation = await request('/conversations', 'POST', { title: '完整思考验收' });
  const full = await completeRun(request, conversation, '发布版完整运行');
  const { runId } = full;
  assert.equal(full.reasoning.text, '本地模拟思考。');
  assert(full.answerStartedAt >= full.reasoning.endedAt);
  assert(full.reasoning.endedAt >= full.reasoning.startedAt);
  const turns = await request('/conversations/' + conversation.id + '/turns');
  const summary = turns.items[0].runs.find((item) => item.runId === runId);
  assert.equal(summary.revision, full.revision);
  assert.equal(summary.text, full.text);
  assert.equal(summary.reasoning.text, undefined);
  const backup = await request('/backup');
  assert.equal(backup.formatVersion, 2);
  const saved = backup.workspace.runs.find((item) => item.id === runId);
  assert.equal(saved.body, full.text);
  assert.equal(saved.revision, full.revision);
  assert.equal(saved.reasoning.text, full.reasoning.text);
  assert.equal(saved.reasoning.answerStartedAt, full.answerStartedAt);
}

async function verifyRollback(previousBundle) {
  const previous = join(previousBundle, 'anychat-launcher.exe');
  const upgradeData = join(data, 'upgrade');
  const workspace = join(upgradeData, 'workspace');
  const original = await service(upgradeData, previous);
  const conversation = await original.request('/conversations', 'POST', { title: '迁移回退验收' });
  const answerQuery = '迁移回退历史标记';
  const history = await completeRun(original.request, conversation, answerQuery);
  const encodedQuery = '/search?q=' + encodeURIComponent(answerQuery);
  const checkHistory = async ({ request }) => {
    const run = await request('/runs/' + history.runId);
    assert.equal(run.state, 'succeeded');
    assert.equal(run.revision, history.revision);
    assert.equal(run.text, history.text);
    const hits = await request(encodedQuery);
    assert(hits.items.some((hit) => hit.runId === history.runId));
  };
  const expected = '升级前草稿';
  await original.request('/conversations/' + conversation.id + '/draft', 'PUT', { expectedVersion: 0, body: expected });
  const before = await original.request('/backup');
  assert.equal(before.formatVersion, 1, 'Previous release must predate the reasoning migration');
  await original.stop();

  const upgraded = await service(upgradeData);
  assert.equal(upgraded.session.workspaceId, original.session.workspaceId);
  await checkHistory(upgraded);
  const upgradedBackup = await upgraded.request('/backup');
  assert.equal(upgradedBackup.formatVersion, 2);
  assert.equal(upgradedBackup.workspace.drafts.find((draft) => draft.conversationId === conversation.id).body, expected);
  await upgraded.stop();

  const copies = join(workspace, 'migration-backups');
  const [copy, ...extra] = await readdir(copies);
  assert.match(copy, /^before-v\d+-.*\.sqlite3$/);
  assert.deepEqual(extra, []);
  const rollbackData = join(data, 'rollback');
  await mkdir(join(rollbackData, 'workspace'), { recursive: true });
  await copyFile(join(copies, copy), join(rollbackData, 'workspace', 'anychat.sqlite3'));
  const rolledBack = await service(rollbackData, previous);
  assert.equal(rolledBack.session.workspaceId, original.session.workspaceId);
  await checkHistory(rolledBack);
  const restored = await rolledBack.request('/backup');
  assert.equal(restored.formatVersion, 1);
  assert.deepEqual(restored.workspace.conversations, before.workspace.conversations);
  assert.deepEqual(restored.workspace.drafts, before.workspace.drafts);
  await rolledBack.stop();
  return { originalFormat: before.formatVersion, upgradedFormat: upgradedBackup.formatVersion,
    rollbackFormat: restored.formatVersion, historyAndSearch: true, copy };
}

async function benchmark() {
  const setup = await service();
  const archive = await setup.request('/backup');
  const { workspace } = archive;
  workspace.folders = [];
  workspace.conversations = [];
  workspace.drafts = [];
  workspace.turns = [];
  workspace.runs = [];
  workspace.runContextItems = [];
  const time = Date.now();
  const sharedTimes = { createdAt: time, updatedAt: time };
  for (let index = 0; index < 10000; index++) {
    const id = randomUUID();
    workspace.conversations.push({ id, folderId: null, title: `中文项目记录 ${index}`,
      titleSource: 'manual', pinned: false, archivedAt: null, modelId: null, presetId: null,
      systemPrompt: '', params: {}, historyTurnLimit: 32, nextTurnNo: 4, version: 4,
      ...sharedTimes, lastActivityAt: time + index });
    for (let turnNo = 1; turnNo <= 3; turnNo++) {
      const turnId = randomUUID();
      const runId = randomUUID();
      workspace.turns.push({ id: turnId, conversationId: id, turnNo, userText: `项目记录的第 ${turnNo} 个问题`,
        selectedRunId: runId, createdAt: time });
      const rare = index % 100 === 0 && turnNo === 2 ? '唯一查找用词' : '';
      const body = '项目记录包含需求背景、实施步骤、验收结果与后续安排。'.repeat(8) + rare;
      const firstRun = { id: runId, conversationId: id, turnId, attemptNo: 1, clientRequestId: randomUUID(),
        requestKind: 'send', requestDigest: '0'.repeat(64), state: 'succeeded', dispatchState: 'response_observed',
        revision: 1, body, modelId: null, providerId: null, preparedCall: {}, systemPrompt: '', inputPlan: {},
        finishReason: 'stop', errorCode: null, usage: null, firstFragmentAt: time, startedAt: time, finishedAt: time,
        reasoning: null, ...sharedTimes };
      workspace.runs.push(firstRun, { ...firstRun, id: randomUUID(), attemptNo: 2, clientRequestId: randomUUID(),
        requestKind: 'regenerate', body: body + '补充说明。' });
    }
  }
  const preview = await setup.request('/restore/preview', 'POST', archive);
  assert.equal(preview.counts.conversations, 10000);
  assert.equal(preview.counts.turns, 30000);
  assert.equal(preview.counts.runs, 60000);
  await setup.request('/restore/commit', 'POST', {
    restoreId: preview.restoreId, expectedWorkspaceDataVersion: preview.workspaceDataVersion,
  });
  await setup.stop();
  const measure = await service();
  const summaries = {};
  const queries = {
    conversationPage: '/conversations',
    rareSearch: '/search?q=' + encodeURIComponent('唯一查找用词'),
    frequentSearch: '/search?q=' + encodeURIComponent('项目记录'),
    shortSearch: '/search?q=' + encodeURIComponent('项目'),
    emptySearch: '/search?q=' + encodeURIComponent('不存在的检索词'),
  };
  try {
    for (const [name, path] of Object.entries(queries)) {
      const samples = [];
      for (let sample = 0; sample < 20; sample++) {
        const start = performance.now();
        const page = await measure.request(path);
        assert.equal(page.items.length, name === 'emptySearch' ? 0 : 30);
        samples.push(performance.now() - start);
      }
      const initialMs = Math.round(samples[0]);
      samples.sort((left, right) => left - right);
      summaries[name] = { initialMs, p95Ms: Math.round(samples[18]) };
    }
  } finally {
    await measure.stop();
  }
  return { conversations: 10000, searchRecords: 100000, samplesPerQuery: 20, ...summaries };
}

function escapePowerShell(value) {
  return "'" + value.replaceAll("'", "''") + "'";
}

async function desktopRoundTrip() {
  const exe = join(bundle, 'anychat.exe');
  const launch = startLauncher(['--mode', 'desktop', '--data-dir', data]);
  assert.equal(await launch.exited, 0);
  const script = `
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    $expected = ${escapePowerShell(exe)}
    $desktop = $null
    try {
      for ($attempt = 0; $attempt -lt 150; $attempt++) {
        $desktop = Get-Process -Name anychat -ErrorAction SilentlyContinue | Where-Object Path -EQ $expected | Select-Object -First 1
        if ($desktop) {
          $desktop.Refresh()
          if ($desktop.MainWindowHandle -and $desktop.MainWindowTitle -eq 'AnyChat') { break }
        }
        Start-Sleep -Milliseconds 100
      }
      if (-not $desktop -or -not $desktop.MainWindowHandle -or $desktop.MainWindowTitle -ne 'AnyChat') { throw 'The AnyChat WebView window did not open.' }
      $null = $desktop.Handle
      if (-not $desktop.CloseMainWindow() -or -not $desktop.WaitForExit(15000)) { throw 'The desktop application did not shut down.' }
      if ($desktop.ExitCode -ne 0) { throw "The desktop application returned exit code [$($desktop.ExitCode)]." }
    } finally {
      if ($desktop -and -not $desktop.HasExited) { $desktop.Kill(); $desktop.WaitForExit(5000) | Out-Null }
    }
  `;
  const result = execFileSync('powershell.exe', ['-NoProfile', '-EncodedCommand', Buffer.from(script, 'utf16le').toString('base64')],
    { windowsHide: true, timeout: 36000 });
  assert.equal(result.length, 0);
}

try {
  const first = await service();
  const conversation = await first.request('/conversations', 'POST', { title: '发布验收会话' });
  await first.request(`/conversations/${conversation.id}/draft`, 'PUT', { expectedVersion: 0, body: '跨模式草稿' });
  const before = await first.request('/backup');
  assert.equal(before.formatVersion, 2);
  assert.equal(before.workspace.drafts[0].body, '跨模式草稿');
  await verifyCompletedRun(first);
  tests.push('completed reasoning and answer agree across full snapshot, history and v2 backup');
  const conflict = startLauncher(serviceArgs(data));
  assert.equal(await conflict.exited, 1);
  assert.equal(await readFile(join(data, 'launcher.ini'), 'utf8').then((ini) => ini.includes('backend_port_mode=auto')), true);
  await first.stop();
  tests.push('loopback startup, pairing, embedded Web, backup and exclusive workspace lock');

  if (options.desktop) {
    await desktopRoundTrip();
    tests.push('service to desktop, launcher opens the packaged WebView, desktop closes normally');
  }

  const reopened = await service();
  assert.equal(reopened.session.workspaceId, first.session.workspaceId);
  const draft = await reopened.request(`/conversations/${conversation.id}/draft`);
  assert.equal(draft.body, '跨模式草稿');
  const hits = await reopened.request('/search?q=' + encodeURIComponent('发布验收'));
  assert.equal(hits.items[0].conversationId, conversation.id);
  tests.push('workspace reopening keeps draft, identity and search projection');
  await recoverAfterCrash(reopened, conversation);
  tests.push('forced exit preserves checkpointed reasoning and recovers an interrupted run');
  const rollback = options['previous-bundle'] ? await verifyRollback(options['previous-bundle']) : undefined;
  if (rollback) tests.push('previous release reopens the pre-migration copy after upgrading a disposable workspace');
  const performance = options.performance ? await benchmark() : undefined;
  console.log(JSON.stringify({ tests, serviceStartupMs: [first.startMs, reopened.startMs],
    desktop: !!options.desktop, performance, rollback }));
} finally {
  for (const child of processes) child.kill();
}
