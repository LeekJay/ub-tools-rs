import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import {
  SENTINEL,
  buildCliOptions,
  collectCandidatePaths,
  dispatchMessage,
  errorText,
  handleInit,
  handleRun,
  handleWiden,
  invalidateGraphPaths,
  isDirectEntry,
  loadVitestNode,
  processInputLine,
  promoteFailingSpec,
  resetDriverState,
  resetVitestBeforeRun,
  send,
  setExitHandler,
  setIpcWriter,
  shutdown,
  summarizeRun,
  toPosix,
  trimTail,
} from '../src/vitest_driver.mjs';

function captureIpc() {
  const lines = [];
  setIpcWriter((chunk) => lines.push(chunk));
  return () =>
    lines
      .join('')
      .split('\n')
      .filter((l) => l.startsWith(SENTINEL))
      .map((l) => JSON.parse(l.slice(SENTINEL.length)));
}

test('toPosix, trimTail, errorText, send, and isDirectEntry cover basic helpers', () => {
  resetDriverState();
  const readReplies = captureIpc();
  send({ ok: true, id: 7 });
  const replies = readReplies();
  assert.equal(replies.length, 1);
  assert.deepEqual(replies[0], { ok: true, id: 7 });

  assert.equal(toPosix('a\\b\\c.ts'), 'a/b/c.ts');
  assert.equal(trimTail(['one', '', 'two'], 50), 'one\ntwo');
  assert.equal(trimTail(['abcdef', 'ghijkl'], 5), 'hijkl');

  assert.equal(errorText(null), '');
  assert.equal(errorText({ stack: 'STACK' }), 'STACK');
  assert.equal(errorText({ message: 'MSG' }), 'MSG');
  assert.equal(errorText(42), '42');
  assert.equal(isDirectEntry(), false);

  const origArgv1 = process.argv[1];
  try {
    process.argv[1] = '';
    assert.equal(isDirectEntry(), false);
  } finally {
    process.argv[1] = origArgv1;
  }
  setIpcWriter(null);
});

test('buildCliOptions maps optional, boolean, and related fields', () => {
  const full = buildCliOptions({
    relatedSource: 'src/a.ts',
    filters: [],
    cliOptions: {
      config: 'vitest.custom.ts',
      project: ['web'],
      testNamePattern: 'works',
      dir: 'packages/web',
      root: '.',
      environment: 'jsdom',
      pool: 'forks',
      isolate: false,
      globals: true,
      testTimeout: 1200,
      passWithNoTests: true,
    },
  });
  assert.equal(full.config, 'vitest.custom.ts');
  assert.deepEqual(full.project, ['web']);
  assert.equal(full.testNamePattern, 'works');
  assert.equal(full.dir, 'packages/web');
  assert.equal(full.root, '.');
  assert.equal(full.environment, 'jsdom');
  assert.equal(full.pool, 'forks');
  assert.equal(full.isolate, false);
  assert.equal(full.globals, true);
  assert.equal(full.testTimeout, 1200);
  assert.equal(full.passWithNoTests, true);
  assert.deepEqual(full.related, ['src/a.ts']);

  const filtered = buildCliOptions({ relatedSource: 'src/a.ts', filters: ['a.spec.ts'] });
  assert.equal(filtered.related, undefined);
  assert.equal(filtered.project, undefined);
});

test('collectCandidatePaths, invalidateGraphPaths, and resetVitestBeforeRun invalidate all graphs', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vd_paths_'));
  fs.mkdirSync(path.join(tmp, 'src'), { recursive: true });
  const absFile = path.join(tmp, 'src', 'a.ts');
  fs.writeFileSync(absFile, 'export const a = 1;\n');

  const invalidatedMods = [];
  const invalidatedFiles = [];
  const changedCalls = [];
  const addedInvalidates = new Set();
  const clearCalls = [];

  const makeGraph = (withFileMap) => {
    const modA = { id: 'modA' };
    const modWin = { id: 'modWin' };
    const pos = toPosix(absFile);
    const map = withFileMap ? new Map([[pos.toUpperCase(), new Set([modWin])]]) : null;
    return {
      getModulesByFile(p) {
        return p.endsWith('src/a.ts') ? new Set([modA]) : null;
      },
      invalidateModule(m) {
        invalidatedMods.push(m.id);
      },
      fileToModulesMap: map,
    };
  };

  const fakeVitest = {
    config: { root: tmp },
    projects: [
      {
        vite: {
          moduleGraph: makeGraph(true),
          environments: {
            ssr: { moduleGraph: makeGraph(false) },
            partial: { moduleGraph: { getModulesByFile: null } },
            empty: null,
          },
        },
      },
      {},
    ],
    invalidateFile(p) {
      invalidatedFiles.push(p);
    },
    watcher: {
      changedTests: { clear: () => clearCalls.push('changed') },
      invalidates: {
        clear: () => clearCalls.push('inv_clear'),
        add: (p) => addedInvalidates.add(p),
      },
      handleFileChanged: (p) => changedCalls.push(p),
    },
    state: {
      filesMap: { clear: () => clearCalls.push('files') },
      idMap: { clear: () => clearCalls.push('id') },
      errorsSet: { clear: () => clearCalls.push('err') },
      pathsSet: { clear: () => clearCalls.push('paths') },
    },
  };

  const candidates = collectCandidatePaths(fakeVitest, tmp, 'src\\a.ts', absFile);
  assert.ok(candidates.includes(toPosix(absFile)));

  const minimalVitest = { config: null };
  assert.deepEqual(collectCandidatePaths(minimalVitest, tmp, null, null), []);
  assert.deepEqual(invalidateGraphPaths({ projects: null }, ['x']), ['x']);

  const matched = invalidateGraphPaths(fakeVitest, candidates);
  assert.ok(matched.length >= 1);
  assert.ok(invalidatedMods.includes('modA'));
  assert.ok(invalidatedFiles.length >= 1);

  resetVitestBeforeRun(fakeVitest, tmp, 'src/a.ts', absFile);
  assert.ok(changedCalls.length >= 1);
  assert.ok(addedInvalidates.size >= 1);
  assert.ok(clearCalls.includes('files'));

  resetVitestBeforeRun({}, tmp, null, null);
  fs.rmSync(tmp, { recursive: true, force: true });
});

test('summarizeRun and promoteFailingSpec handle pass, fail, module errors, and unhandled errors', () => {
  const passSummary = summarizeRun(
    {
      testModules: [
        {
          moduleId: 'ok.spec.ts',
          ok: () => true,
          errors: () => [],
          children: { allTests: () => [{ name: 't1', result: () => ({ state: 'passed' }) }] },
        },
      ],
      unhandledErrors: [],
    },
    {},
  );
  assert.equal(passSummary.passed, true);
  assert.equal(passSummary.totalTests, 1);
  assert.equal(passSummary.failedTests, 0);

  const failSummary = summarizeRun(
    {
      testModules: [
        {
          moduleId: 'a.spec.ts',
          ok: () => true,
          children: { allTests: () => [{ fullName: 'suite > a', result: () => null }] },
        },
        {
          moduleId: 'b.spec.ts',
          ok: () => false,
          errors: () => [],
          children: {
            allTests: () => [{ name: 'b', result: () => ({ state: 'failed', errors: [new Error('boom')] }) }],
          },
        },
        {
          moduleId: 'c.spec.ts',
          ok: () => false,
          errors: () => [],
          children: {},
        },
        {
          moduleId: 'd.spec.ts',
          ok: () => false,
          errors: () => ['mod err'],
        },
      ],
      unhandledErrors: ['top err'],
    },
    { state: { errorsSet: new Set(['e1']) } },
  );
  assert.equal(failSummary.passed, false);
  assert.equal(failSummary.failedTests, 1);
  assert.equal(failSummary.unhandledErrors, 4);
  assert.ok(failSummary.outputTail.includes('FAIL b:'));

  const fromState = summarizeRun(null, {
    state: { getTestModules: () => [{ moduleId: 's.spec.ts' }] },
  });
  assert.equal(fromState.passed, true);

  const specs = [{ moduleId: 'a.spec.ts' }, { moduleId: 'b.spec.ts' }];
  promoteFailingSpec(specs, failSummary.testModules);
  assert.equal(specs[0].moduleId, 'b.spec.ts');
  promoteFailingSpec([{ moduleId: 'only.spec.ts' }], failSummary.testModules);
  promoteFailingSpec(specs, [{ moduleId: 'missing.spec.ts', ok: () => false }]);
});

test('loadVitestNode resolves local packages and vite-plus layouts', async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vd_load_'));
  fs.writeFileSync(path.join(tmp, 'package.json'), '{"name":"app","type":"module"}');
  await assert.rejects(() => loadVitestNode(tmp));

  // Add broken vitest/node first + valid vite-plus nested vitest/node.
  const brokenDir = path.join(tmp, 'node_modules', 'vitest');
  fs.mkdirSync(brokenDir, { recursive: true });
  fs.writeFileSync(path.join(brokenDir, 'package.json'), '{"name":"vitest","exports":{"./node":"./bad.mjs"}}');
  fs.writeFileSync(path.join(brokenDir, 'bad.mjs'), 'throw new Error("broken");');

  const vpDir = path.join(tmp, 'node_modules', 'vite-plus');
  const vpInnerVitest = path.join(vpDir, 'node_modules', 'vitest');
  fs.mkdirSync(vpInnerVitest, { recursive: true });
  fs.writeFileSync(path.join(vpDir, 'package.json'), '{"name":"vite-plus","type":"module"}');
  fs.writeFileSync(
    path.join(vpInnerVitest, 'package.json'),
    '{"name":"vitest","type":"module","exports":{"./node":"./ok.mjs"}}',
  );
  fs.writeFileSync(path.join(vpInnerVitest, 'ok.mjs'), 'export const marker = "ok";');

  const loaded = await loadVitestNode(tmp);
  assert.equal(loaded.marker, 'ok');
  fs.rmSync(tmp, { recursive: true, force: true });
});

test('IPC handlers cover init, widen, run, processInputLine, and shutdown', async () => {
  resetDriverState();
  const readReplies = captureIpc();
  const exitCodes = [];
  setExitHandler((c) => exitCodes.push(c));

  // Uninitialized widen & run fail gracefully.
  await handleWiden({ id: 1 });
  await handleRun({ id: 2 });

  // Unsupported dir without vitest.
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vd_ipc_'));
  fs.writeFileSync(path.join(tmp, 'package.json'), '{"name":"empty","type":"module"}');
  await handleInit({ id: 3, cwd: tmp });

  // Vitest module lacking createVitest.
  const vDir = path.join(tmp, 'node_modules', 'vitest');
  fs.mkdirSync(vDir, { recursive: true });
  fs.writeFileSync(path.join(vDir, 'package.json'), '{"name":"vitest","type":"module","exports":{"./node":"./index.mjs"}}');
  fs.writeFileSync(path.join(vDir, 'index.mjs'), 'export const x = 1;');
  await handleInit({ id: 4, cwd: tmp });

  // Separate temp dir for fresh ESM import (no cached module collision with `x: 1` above).
  const tmp2 = fs.mkdtempSync(path.join(os.tmpdir(), 'vd_ipc2_'));
  fs.writeFileSync(path.join(tmp2, 'package.json'), '{"name":"app2","type":"module"}');
  const vDir2 = path.join(tmp2, 'node_modules', 'vitest');
  fs.mkdirSync(vDir2, { recursive: true });
  fs.writeFileSync(path.join(vDir2, 'package.json'), '{"name":"vitest","type":"module","exports":{"./node":"./index.mjs"}}');
  fs.writeFileSync(
    path.join(vDir2, 'index.mjs'),
    `let behavior = 'good';
     export function __setBehavior(b) { behavior = b; }
     export async function createVitest() {
       if (behavior === 'lacks_api') return {};
       if (behavior === 'throw_init') throw new Error('boom_init');
       const mod = {
         moduleId: 'a.spec.ts',
         _ok: true,
         ok() { return this._ok; },
         errors() { return []; },
         children: { allTests: () => [{ name: 't', result: () => ({ state: mod._ok ? 'passed' : 'failed', errors: [] }) }] },
       };
       return {
         config: { root: process.cwd() },
         watcher: null,
         state: { getTestModules: () => [] },
         async getRelevantTestSpecifications() {
           if (behavior === 'no_specs') return [];
           return [{ moduleId: 'a.spec.ts' }, { moduleId: 'b.spec.ts' }];
         },
         async globTestSpecifications() {
           if (behavior === 'widen_none') return [];
           if (behavior === 'widen_throw') throw new Error('widen_boom');
           return [{ moduleId: 'a.spec.ts' }];
         },
         async runTestSpecifications() {
           if (behavior === 'zero_exec') return { testModules: [], unhandledErrors: [] };
           if (behavior === 'run_throw') throw new Error('dirty_boom');
           mod._ok = behavior !== 'fail';
           return { testModules: [mod], unhandledErrors: [] };
         },
         async close() {},
       };
     }`,
  );

  const vMod = await import(`file:///${path.join(vDir2, 'index.mjs').replace(/\\/g, '/')}`);
  vMod.__setBehavior('lacks_api');
  await handleInit({ id: 5, cwd: tmp2, workerCacheDir: path.join(tmp2, '.cache') });

  vMod.__setBehavior('throw_init');
  await handleInit({ id: 6, cwd: tmp2 });

  vMod.__setBehavior('no_specs');
  await handleInit({ id: 7, cwd: tmp2 });

  vMod.__setBehavior('widen_none');
  await handleWiden({ id: 8 });
  vMod.__setBehavior('widen_throw');
  await handleWiden({ id: 9 });
  vMod.__setBehavior('good');
  await handleWiden({ id: 10 });

  vMod.__setBehavior('zero_exec');
  await handleRun({ id: 11 });
  vMod.__setBehavior('good');
  await handleRun({ id: 12, mutatedFileRel: 'src/x.ts' });
  vMod.__setBehavior('fail');
  await handleRun({ id: 13 });
  vMod.__setBehavior('run_throw');
  await handleRun({ id: 14 });

  await processInputLine('   ');
  await processInputLine('{not json');
  await processInputLine(JSON.stringify({ id: 15, op: 'unknown' }));
  await dispatchMessage({ id: 16, op: 'init', cwd: tmp2 });
  await dispatchMessage({ id: 17, op: 'widen' });
  await dispatchMessage({ id: 18, op: 'run' });
  await dispatchMessage({ id: 19, op: 'close' });
  await shutdown(0); // second call hits early `if (closing) return;`

  const replies = readReplies();
  const byId = new Map(replies.map((r) => [r.id, r]));
  assert.equal(byId.get(1).kind, 'error');
  assert.equal(byId.get(2).kind, 'error');
  assert.equal(byId.get(3).kind, 'unsupported');
  assert.equal(byId.get(4).kind, 'unsupported');
  assert.equal(byId.get(5).kind, 'unsupported');
  assert.equal(byId.get(6).kind, 'init_failed');
  assert.equal(byId.get(7).kind, 'no_specs');
  assert.equal(byId.get(8).kind, 'no_specs');
  assert.equal(byId.get(9).kind, 'error');
  assert.equal(byId.get(10).kind, 'ready');
  assert.equal(byId.get(11).kind, 'error');
  assert.equal(byId.get(12).passed, true);
  assert.equal(byId.get(13).passed, false);
  assert.equal(byId.get(14).dirty, true);
  assert.equal(byId.get(-1).kind, 'error');
  assert.equal(byId.get(15).kind, 'error');
  assert.equal(byId.get(19).kind, 'closed');
  assert.deepEqual(exitCodes, [0]);

  setExitHandler(null);
  setIpcWriter(null);
  resetDriverState();
  fs.rmSync(tmp, { recursive: true, force: true });
  fs.rmSync(tmp2, { recursive: true, force: true });
});
