import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import {
  PreserveOrderSequencer,
  SENTINEL,
  STATE_GUARD_SETUP_SOURCE,
  attachProbeSetupFile,
  buildCliOptions,
  collectCandidatePaths,
  createPersistentThreadsPool,
  createSchemataPlugins,
  createSchemataState,
  dispatchMessage,
  errorText,
  extractSpecDiagnostics,
  handleInit,
  handleRetarget,
  handleRun,
  handleSetSchemataFiles,
  handleSwitchIsolate,
  handleWiden,
  invalidateGraphPaths,
  isDirectEntry,
  loadVitestNode,
  processInputLine,
  promoteFailingSpec,
  pruneInlineProjects,
  pruneInlineProjectsConfig,
  replaceSchemataFiles,
  resetDriverState,
  resetVitestBeforeRun,
  resolveRoutedSpecs,
  send,
  setExitHandler,
  setIpcWriter,
  shutdown,
  sortSpecsShortestFirst,
  summarizeRun,
  toPosix,
  toRelPosix,
  trimTail,
} from '../src/vitest_driver.mjs';
import { invalidateMockImporters, provideActiveMutant, runStateGuardStep, syncActiveMutantGlobal } from '../src/vitest_schemata.mjs';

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
  assert.equal(trimTail(['abcde'], 5), 'abcde');
  assert.equal(trimTail(['abcdef', 'ghijkl'], 5), 'hijkl');

  assert.equal(errorText(null), '');
  assert.equal(errorText({ stack: 'STACK' }), 'STACK');
  assert.equal(errorText({ message: 'MSG' }), 'MSG');
  assert.equal(errorText(42), '42');
  assert.equal(isDirectEntry(), false);

  const driverPath = path.resolve('crates/mutator/src/vitest_driver.mjs');
  const driverFile = fs.existsSync(driverPath)
    ? driverPath
    : path.resolve('src/vitest_driver.mjs');
  const swappedCase = driverFile.replace(/[a-zA-Z]/g, (c) =>
    c === c.toLowerCase() ? c.toUpperCase() : c.toLowerCase(),
  );
  const origArgv1 = process.argv[1];
  try {
    process.argv[1] = '';
    assert.equal(isDirectEntry(), false);
    process.argv[1] = driverFile;
    assert.equal(isDirectEntry(), true);
    if (process.platform === 'win32') {
      process.argv[1] = swappedCase;
      assert.equal(isDirectEntry(), true);
    }
  } finally {
    process.argv[1] = origArgv1;
    setIpcWriter();
  }
});

test('buildCliOptions maps defaults, optional, boolean, and related fields', () => {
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
  assert.equal(full.watch, false);
  assert.equal(full.run, true);
  assert.equal(full.bail, 1);
  assert.equal(full.maxWorkers, 1);
  assert.equal(full.fileParallelism, false);
  assert.equal(full.ui, false);
  assert.equal(full.open, false);
  assert.equal(full.sharedViteServer, true);
  assert.equal(full.sequence.sequencer, PreserveOrderSequencer);
  assert.deepEqual(full.coverage, { enabled: false });
  assert.equal(typeof full.reporters[0].onInit, 'function');
  full.reporters[0].onInit();
  assert.equal(full.fsModuleCache, false);
  assert.deepEqual(full.experimental, { fsModuleCache: false });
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

  const emptyProj = buildCliOptions({
    filters: ['a.spec.ts'],
    relatedSource: 'src/a.ts',
    cliOptions: { project: [] },
  });
  assert.equal(emptyProj.project, undefined);
  assert.equal(emptyProj.related, undefined);

  const noRelated = buildCliOptions({ filters: [] });
  assert.equal(noRelated.related, undefined);
  const directRelated = buildCliOptions({ relatedSource: 'src/b.ts' });
  assert.deepEqual(directRelated.related, ['src/b.ts']);
});

test('collectCandidatePaths, invalidateGraphPaths, and resetVitestBeforeRun invalidate all graphs', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vd_paths_'));
  const pkgRoot = path.join(tmp, 'root');
  const pkgCwd = path.join(pkgRoot, 'sub');
  const outsideFile = path.join(tmp, 'outside.ts');
  fs.mkdirSync(path.join(pkgCwd, 'src'), { recursive: true });
  const absFile = path.join(pkgCwd, 'src', 'a.ts');
  fs.writeFileSync(absFile, 'export const a = 1;\n');
  fs.writeFileSync(outsideFile, 'export const o = 1;\n');

  const invalidatedMods = [];
  const invalidatedFiles = [];
  const changedCalls = [];
  const addedInvalidates = new Set();
  const clearCalls = [];

  const winKey = toPosix(absFile).toUpperCase();
  const makeGraph = (withFileMap, omitInvalidate) => {
    const modA = { id: 'modA' };
    const modWin = { id: 'modWin' };
    const modOther = { id: 'modOther' };
    const map = withFileMap
      ? new Map([
          [winKey, new Set([modWin])],
          ['D:/unrelated/other.ts', new Set([modOther])],
        ])
      : null;
    return {
      getModulesByFile(p) {
        return p.endsWith('src/a.ts') ? new Set([modA]) : null;
      },
      invalidateModule: omitInvalidate ? null : (m) => invalidatedMods.push(m.id),
      fileToModulesMap: map,
    };
  };

  const fakeVitest = {
    config: { root: pkgRoot },
    projects: [
      {
        vite: {
          moduleGraph: makeGraph(true, false),
          environments: {
            ssr: { moduleGraph: makeGraph(false, false) },
            noInv: { moduleGraph: makeGraph(true, true) },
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

  const candidates = collectCandidatePaths(fakeVitest, pkgCwd, 'src\\a.ts', absFile);
  assert.ok(candidates.includes(toPosix(path.posix.join(toPosix(pkgRoot), 'src/a.ts'))));
  assert.ok(candidates.includes(toPosix(absFile)));

  const outsideCandidates = collectCandidatePaths(fakeVitest, pkgCwd, null, outsideFile);
  assert.deepEqual(outsideCandidates, [toPosix(outsideFile)]);
  assert.deepEqual(collectCandidatePaths(fakeVitest, pkgCwd, null, pkgCwd), [toPosix(pkgCwd)]);
  assert.deepEqual(
    collectCandidatePaths({ config: {} }, pkgCwd, 'src/a.ts', null),
    [toPosix(path.posix.join(toPosix(pkgCwd), 'src/a.ts'))],
  );
  assert.deepEqual(collectCandidatePaths({ config: null }, pkgCwd, null, null), []);
  assert.deepEqual(invalidateGraphPaths({ projects: null }, ['x']), ['x']);

  const matched = invalidateGraphPaths(fakeVitest, candidates);
  assert.ok(matched.includes(winKey));
  assert.ok(invalidatedMods.includes('modA'));
  if (process.platform === 'win32') {
    assert.ok(invalidatedMods.includes('modWin'));
    assert.ok(!invalidatedMods.includes('modOther'));
  }
  assert.ok(invalidatedFiles.includes(winKey));

  resetVitestBeforeRun(fakeVitest, pkgCwd, 'src/a.ts', null);
  assert.ok(changedCalls.length >= 1);
  assert.ok(addedInvalidates.size >= 1);
  assert.ok(clearCalls.includes('files'));

  resetVitestBeforeRun({ watcher: {}, state: { filesMap: null } }, pkgCwd, null, absFile);
  resetVitestBeforeRun({}, pkgCwd, null, null);
  fs.rmSync(tmp, { recursive: true, force: true });
});

test('resetVitestBeforeRun invalidates all Vue SFC sub-modules across Vite moduleGraphs', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vd_vue_'));
  const pkgRoot = path.join(tmp, 'root');
  const vueRel = 'src/components/Card.vue';
  const vueAbs = path.join(pkgRoot, 'src', 'components', 'Card.vue');
  fs.mkdirSync(path.dirname(vueAbs), { recursive: true });
  fs.writeFileSync(vueAbs, '<template><div/></template><script setup></script>\n');

  const vueKey = toPosix(vueAbs);
  const invalidatedMods = [];
  const invalidatedFiles = [];
  const changedCalls = [];

  const mainMod = { id: vueKey };
  const scriptMod = { id: `${vueKey}?vue&type=script&setup=true&lang.ts` };
  const templateMod = { id: `${vueKey}?vue&type=template&id=abc` };
  const ssrScriptMod = { id: `ssr:${vueKey}?vue&type=script&setup=true&lang.ts` };

  const fakeVitest = {
    config: { root: pkgRoot },
    projects: [
      {
        vite: {
          moduleGraph: {
            getModulesByFile(p) {
              return p === vueKey ? new Set([mainMod, scriptMod, templateMod]) : null;
            },
            invalidateModule(m) {
              invalidatedMods.push(m.id);
            },
            fileToModulesMap: new Map([[vueKey, new Set([mainMod, scriptMod, templateMod])]]),
          },
          environments: {
            ssr: {
              moduleGraph: {
                getModulesByFile(p) {
                  return p === vueKey ? new Set([ssrScriptMod]) : null;
                },
                invalidateModule(m) {
                  invalidatedMods.push(m.id);
                },
              },
            },
          },
        },
      },
    ],
    invalidateFile(p) {
      invalidatedFiles.push(p);
    },
    watcher: {
      changedTests: new Set(),
      invalidates: new Set(),
      handleFileChanged(p) {
        changedCalls.push(p);
      },
    },
    state: {
      filesMap: new Map(),
      idMap: new Map(),
      errorsSet: new Set(),
      pathsSet: new Set(),
    },
  };

  resetVitestBeforeRun(fakeVitest, pkgRoot, vueRel, vueAbs);

  assert.ok(invalidatedMods.includes(mainMod.id));
  assert.ok(invalidatedMods.includes(scriptMod.id));
  assert.ok(invalidatedMods.includes(templateMod.id));
  assert.ok(invalidatedMods.includes(ssrScriptMod.id));
  assert.ok(invalidatedFiles.includes(vueKey));
  assert.ok(changedCalls.includes(vueKey));
  assert.ok(fakeVitest.watcher.invalidates.has(vueKey));

  fs.rmSync(tmp, { recursive: true, force: true });
});

test('summarizeRun and promoteFailingSpec handle pass, fail, module errors, and unhandled errors', () => {
  resetDriverState();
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
  assert.equal(passSummary.exitCode, 0);
  assert.equal(passSummary.totalTests, 1);
  assert.equal(passSummary.failedTests, 0);
  assert.equal(passSummary.unhandledErrors, 0);

  // Isolating module failures without test case failures or modErrors.
  const bareModFail = summarizeRun(
    { testModules: [{ moduleId: 'c.spec.ts', ok: () => false, errors: () => [], children: {} }] },
    {},
  );
  assert.equal(bareModFail.passed, false);
  assert.equal(bareModFail.unhandledErrors, 1);

  const errListFail = summarizeRun(
    { testModules: [{ moduleId: 'd.spec.ts', ok: () => false, errors: () => ['mod err'] }] },
    {},
  );
  assert.equal(errListFail.passed, false);
  assert.equal(errListFail.unhandledErrors, 1);
  assert.ok(errListFail.outputTail.includes('mod err'));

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
            allTests: () => [
              { name: 'b', result: () => ({ state: 'failed', errors: [new Error('boom')] }) },
              { fullName: 'suite > c', result: () => ({ state: 'failed', errors: 'bad' }) },
            ],
          },
        },
      ],
      unhandledErrors: ['top err'],
    },
    { state: { errorsSet: new Set(['e1']) } },
  );
  assert.equal(failSummary.passed, false);
  assert.equal(failSummary.totalTests, 3);
  assert.equal(failSummary.failedTests, 2);
  assert.equal(failSummary.unhandledErrors, 2);
  assert.ok(failSummary.outputTail.includes('FAIL b:'));
  assert.ok(failSummary.outputTail.includes('FAIL suite > c: '));

  const stateMods = summarizeRun(null, {
    state: { getTestModules: () => [{ moduleId: 's.spec.ts' }] },
  });
  assert.equal(stateMods.passed, true);
  assert.equal(summarizeRun(null, { state: {} }).testModules.length, 0);

  process.exitCode = 1;
  const nonZeroExit = summarizeRun({ testModules: [{ moduleId: 'ok.spec.ts', ok: () => true }] }, {});
  assert.equal(nonZeroExit.passed, false);
  assert.equal(nonZeroExit.exitCode, 1);
  process.exitCode = 0;

  const zeroWithErr = summarizeRun({ testModules: [], unhandledErrors: ['err'] }, {});
  assert.equal(zeroWithErr.passed, false);

  const specs = [{ moduleId: 'a.spec.ts' }, { moduleId: 'b.spec.ts' }];
  promoteFailingSpec(specs, failSummary.testModules);
  assert.equal(specs[0].moduleId, 'b.spec.ts');
  // Frozen 1-item list ensures idx === 0 does not mutate specs.
  promoteFailingSpec(Object.freeze([{ moduleId: 'b.spec.ts' }]), failSummary.testModules);
  promoteFailingSpec(specs, [{ moduleId: 'missing.spec.ts', ok: () => false }]);
});

test('loadVitestNode resolves local packages and vite-plus layouts', async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vd_load_'));
  fs.writeFileSync(path.join(tmp, 'package.json'), '{"name":"app","type":"module"}');
  await assert.rejects(() => loadVitestNode(tmp));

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

  await handleWiden({ id: 1 });
  await handleRun({ id: 2 });

  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vd_ipc_'));
  fs.writeFileSync(path.join(tmp, 'package.json'), '{"name":"empty","type":"module"}');
  await handleInit({ id: 3, cwd: tmp });

  const vDir = path.join(tmp, 'node_modules', 'vitest');
  fs.mkdirSync(vDir, { recursive: true });
  fs.writeFileSync(path.join(vDir, 'package.json'), '{"name":"vitest","type":"module","exports":{"./node":"./index.mjs"}}');
  fs.writeFileSync(path.join(vDir, 'index.mjs'), 'export const x = 1;');
  await handleInit({ id: 4, cwd: tmp });

  const tmp2 = fs.mkdtempSync(path.join(os.tmpdir(), 'vd_ipc2_'));
  fs.writeFileSync(path.join(tmp2, 'package.json'), '{"name":"app2","type":"module"}');
  const vDir2 = path.join(tmp2, 'node_modules', 'vitest');
  fs.mkdirSync(vDir2, { recursive: true });
  fs.writeFileSync(path.join(vDir2, 'package.json'), '{"name":"vitest","type":"module","exports":{"./node":"./index.mjs"}}');
  fs.writeFileSync(
    path.join(vDir2, 'index.mjs'),
    `let behavior = 'good';
     export const calls = { create: [], relevant: [], glob: [], run: [], invalidated: [], configs: [], close: 0 };
     export function __setBehavior(b) { behavior = b; }
     export async function createVitest(mode, cli, overrides, stdio) {
       calls.create.push({ mode, cli, overrides, stdio });
       if (behavior === 'null_api') return null;
       if (behavior === 'half_api') return { getRelevantTestSpecifications: () => [] };
       if (behavior === 'throw_init') throw new Error('boom_init');
       const modA = {
         moduleId: 'a.spec.ts',
         ok() { return true; },
         errors() { return []; },
         children: { allTests: () => [{ name: 'ta', result: () => ({ state: 'passed', errors: [] }) }] },
       };
       const modB = {
         moduleId: 'b.spec.ts',
         _fail: false,
         ok() { return !this._fail; },
         errors() { return []; },
         children: { allTests: () => [{ name: 'tb', result: () => ({ state: modB._fail ? 'failed' : 'passed', errors: modB._fail ? [new Error('bad_b')] : [] }) }] },
       };
       const filesMap = new Map([['stale', 1]]);
       const cfg = { root: process.cwd(), related: ['x.ts'], changed: true };
       calls.configs.push(cfg);
       return {
         config: cfg,
         watcher: null,
         state: { filesMap, getTestModules: () => [] },
         invalidateFile(p) { calls.invalidated.push(p); },
         async getRelevantTestSpecifications(filters) {
           calls.relevant.push(filters);
           if (behavior === 'no_specs') return [];
           return [{ moduleId: 'a.spec.ts' }, { moduleId: 'b.spec.ts' }];
         },
         async globTestSpecifications(filters) {
           calls.glob.push(filters);
           if (behavior === 'widen_none') return [];
           if (behavior === 'widen_throw') throw new Error('widen_boom');
           return [{ moduleId: 'a.spec.ts' }, { moduleId: 'b.spec.ts' }];
         },
         async runTestSpecifications(runSpecs, allTests) {
           calls.run.push({ runSpecs: [...runSpecs], allTests });
           const spinStart = performance.now();
           while (performance.now() - spinStart < 3) {}
           if (behavior === 'zero_exec') return { testModules: [], unhandledErrors: [] };
           if (behavior === 'zero_with_fail') return { testModules: [], unhandledErrors: ['u'] };
           if (behavior === 'zero_with_exit') { process.exitCode = 1; return { testModules: [], unhandledErrors: [] }; }
           if (behavior === 'run_throw') throw new Error('dirty_boom');
           modB._fail = behavior === 'fail_b';
           return { testModules: [modA, modB], unhandledErrors: [] };
         },
         async close() { calls.close += 1; },
       };
     }`,
  );

  const vMod = await import(`file:///${path.join(vDir2, 'index.mjs').replace(/\\/g, '/')}`);
  vMod.__setBehavior('null_api');
  await handleInit({ id: 5, cwd: tmp2, workerCacheDir: path.join(tmp2, '.cache') });

  vMod.__setBehavior('half_api');
  await handleInit({ id: 50, cwd: tmp2 });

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
  vMod.__setBehavior('zero_with_fail');
  await handleRun({ id: 111 });
  vMod.__setBehavior('zero_with_exit');
  await handleRun({ id: 112 });

  vMod.__setBehavior('good');
  const tBeforePass = performance.now();
  await handleRun({ id: 12, mutatedFileRel: 'src/x.ts' });
  vMod.__setBehavior('fail_b');
  await handleRun({ id: 13 });
  vMod.__setBehavior('run_throw');
  const tBeforeDirty = performance.now();
  await handleRun({ id: 14, mutatedFileAbs: path.join(tmp2, 'src', 'y.ts') });
  assert.equal(vMod.calls.run[vMod.calls.run.length - 1].runSpecs[0].moduleId, 'b.spec.ts');

  const beforeBlankCount = readReplies().length;
  await processInputLine('   ');
  assert.equal(readReplies().length, beforeBlankCount);
  await processInputLine('{not json');
  await processInputLine(JSON.stringify({ id: 0, op: 'unknown' }));
  await dispatchMessage({ op: 'unknown_no_id' });
  await dispatchMessage({ id: 16, op: 'init', cwd: tmp2, filters: ['f.spec.ts'] });
  await dispatchMessage({ id: 17, op: 'widen' });
  await dispatchMessage({ id: 18, op: 'run', mutatedFileAbs: path.join(tmp2, 'src', 'z.ts') });
  await dispatchMessage({ id: 19, op: 'close' });
  await shutdown(0);

  const replies = readReplies();
  const byId = new Map(replies.map((r) => [r.id, r]));

  assert.deepEqual(byId.get(1), { v: 1, id: 1, ok: false, kind: 'error', error: 'Vitest not initialized' });
  assert.deepEqual(byId.get(2), { v: 1, id: 2, ok: false, kind: 'error', error: 'Vitest not initialized' });
  assert.equal(byId.get(3).v, 1);
  assert.equal(byId.get(3).ok, false);
  assert.equal(byId.get(3).kind, 'unsupported');
  assert.equal(byId.get(4).error, 'vitest/node lacks createVitest');
  assert.equal(byId.get(5).kind, 'unsupported');
  assert.equal(byId.get(50).kind, 'unsupported');
  assert.equal(byId.get(6).kind, 'init_failed');
  assert.ok(byId.get(6).error.includes('boom_init'));
  assert.equal(byId.get(7).error, 'No matching test specifications');
  assert.equal(byId.get(8).error, 'No test specifications after widening');
  assert.equal(byId.get(9).kind, 'error');
  assert.ok(byId.get(9).error.includes('widen_boom'));
  assert.deepEqual(byId.get(10), { v: 1, id: 10, ok: true, kind: 'ready', specCount: 2 });
  assert.equal(vMod.calls.configs[vMod.calls.configs.length - 1].related, undefined);
  assert.equal(vMod.calls.configs[vMod.calls.configs.length - 1].changed, false);
  assert.deepEqual(byId.get(11), { v: 1, id: 11, ok: false, kind: 'error', error: 'zero test modules executed' });
  assert.equal(byId.get(111).kind, 'result');
  assert.equal(byId.get(111).passed, false);
  assert.equal(byId.get(112).kind, 'result');
  assert.equal(byId.get(112).passed, false);

  const passRes = byId.get(12);
  assert.equal(passRes.v, 1);
  assert.equal(passRes.ok, true);
  assert.equal(passRes.kind, 'result');
  assert.equal(passRes.passed, true);
  assert.equal(passRes.dirty, false);
  assert.equal(passRes.failedTests, 0);
  assert.equal(passRes.totalTests, 2);
  assert.equal(passRes.unhandledErrors, 0);
  assert.equal(passRes.outputTail, '');
  assert.ok(passRes.seconds >= 0.001 && passRes.seconds < 1.0 && passRes.seconds < (2 * tBeforePass) / 1000);

  const failRes = byId.get(13);
  assert.equal(failRes.passed, false);
  assert.equal(failRes.dirty, false);
  assert.equal(failRes.failedTests, 1);
  assert.ok(failRes.outputTail.includes('bad_b'));

  const dirtyRes = byId.get(14);
  assert.equal(dirtyRes.v, 1);
  assert.equal(dirtyRes.ok, true);
  assert.equal(dirtyRes.passed, false);
  assert.equal(dirtyRes.dirty, true);
  assert.equal(dirtyRes.failedTests, 0);
  assert.equal(dirtyRes.totalTests, 0);
  assert.equal(dirtyRes.unhandledErrors, 1);
  assert.ok(dirtyRes.outputTail.includes('dirty_boom'));
  assert.ok(dirtyRes.seconds >= 0.001 && dirtyRes.seconds < 1.0 && dirtyRes.seconds < (2 * tBeforeDirty) / 1000);

  assert.deepEqual(byId.get(0), { v: 1, id: 0, ok: false, kind: 'error', error: 'unknown op: unknown' });
  const parseErr = replies.find((r) => r.id === -1 && r.error.startsWith('invalid JSON request:'));
  assert.ok(parseErr);
  assert.equal(parseErr.v, 1);
  assert.equal(parseErr.ok, false);
  assert.equal(parseErr.kind, 'error');
  assert.deepEqual(byId.get(16), { v: 1, id: 16, ok: true, kind: 'ready', specCount: 2 });
  assert.deepEqual(byId.get(17), { v: 1, id: 17, ok: true, kind: 'ready', specCount: 2 });
  assert.equal(byId.get(18).kind, 'result');
  assert.deepEqual(byId.get(19), { v: 1, id: 19, ok: true, kind: 'closed' });
  assert.deepEqual(exitCodes, [0]);
  assert.ok(vMod.calls.invalidated.some((p) => p.endsWith('src/x.ts')));
  assert.ok(vMod.calls.invalidated.some((p) => p.endsWith('src/z.ts')));

  assert.equal(vMod.calls.create[0].mode, 'test');
  assert.equal(vMod.calls.create[0].overrides.server.watch, null);
  assert.ok(vMod.calls.create[0].overrides.cacheDir.endsWith('.cache'));
  assert.equal(vMod.calls.create[1].overrides.cacheDir, undefined);
  assert.equal(vMod.calls.create[0].stdio.stdout, process.stderr);
  assert.equal(vMod.calls.create[0].stdio.stderr, process.stderr);
  assert.deepEqual(vMod.calls.relevant[0], []);
  assert.deepEqual(vMod.calls.relevant[vMod.calls.relevant.length - 1], ['f.spec.ts']);
  assert.deepEqual(vMod.calls.glob[0], []);
  assert.equal(vMod.calls.run[0].allTests, false);
  assert.equal(vMod.calls.close, 1);

  setExitHandler();
  setIpcWriter();
  resetDriverState();
  fs.rmSync(tmp, { recursive: true, force: true });
  fs.rmSync(tmp2, { recursive: true, force: true });
});

test('production driver features: PreserveOrderSequencer, sharedViteServer, inline project pruning, probe setupFile, routeSpecs, and retarget', async () => {
  // Verify inline project pruning matches globs/excludes and preserves Vite plugins untouched.
  const cfg = {
    plugins: ['vue', 'tailwindcss', 'vue-router'],
    test: {
      projects: [
        {
          extends: true,
          test: {
            name: 'default',
            include: ['src/**/*.spec.{ts,tsx}'],
            exclude: ['src/domain/**/*.spec.{ts,tsx}', 'src/excl.spec.ts'],
          },
        },
        {
          extends: true,
          test: {
            name: 'non-isolated-node',
            include: ['src/domain/**/*.spec.{ts,tsx}'],
            exclude: ['src/excl.spec.ts'],
          },
        },
        {
          extends: true,
          test: {
            name: 'exclusive',
            include: ['src/excl.spec.ts'],
          },
        },
      ],
    },
  };
  assert.equal(pruneInlineProjectsConfig(cfg, ['src/renderer/foo.spec.ts']), true);
  assert.deepEqual(cfg.test.projects.map((p) => p.test.name), ['default']);
  assert.deepEqual(cfg.plugins, ['vue', 'tailwindcss', 'vue-router']);
  // Non-concrete substring filter must NOT prune.
  const cfgSub = { test: { projects: [{ test: { include: ['src/**/*.spec.ts'] } }, { test: { include: ['tests/**/*.spec.ts'] } }] } };
  assert.equal(pruneInlineProjectsConfig(cfgSub, ['foo']), false);
  assert.equal(cfgSub.test.projects.length, 2);

  resetDriverState();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vd_spike_cd_'));
  const cwd = path.join(tmp, 'worker-0');
  fs.mkdirSync(path.join(cwd, 'node_modules', 'vitest'), { recursive: true });
  fs.writeFileSync(path.join(cwd, 'package.json'), JSON.stringify({ name: 'spike-test', type: 'module' }));
  fs.writeFileSync(
    path.join(cwd, 'node_modules', 'vitest', 'package.json'),
    JSON.stringify({ name: 'vitest', type: 'module', exports: { './node': './node.mjs' } }),
  );
  fs.writeFileSync(
    path.join(cwd, 'node_modules', 'vitest', 'node.mjs'),
    `
    export const calls = { runSpecs: [], setupFilesDuringRun: [], invalidated: [], clearedSpecCache: 0 };
    export async function createVitest(mode, cli) {
      const proj = {
        config: { setupFiles: ['tests/setup/node-runtime.ts'] },
        createSpecification(moduleId, opts) {
          return { moduleId, project: proj, testIds: opts?.testIds || [] };
        },
        vite: {
          moduleGraph: {
            getModulesByFile: () => null,
            invalidateModule: () => {},
          },
        },
      };
      const baseSpecs = [
        { moduleId: ${JSON.stringify(toPosix(path.join(cwd, 'slow.spec.ts')))}, project: proj },
        { moduleId: ${JSON.stringify(toPosix(path.join(cwd, 'fast.spec.ts')))}, project: proj },
      ];
      return {
        config: { root: ${JSON.stringify(toPosix(cwd))}, related: cli.related, changed: false },
        projects: [proj],
        sequencer: null,
        state: { filesMap: new Map(), idMap: new Map(), errorsSet: new Set(), pathsSet: new Set() },
        watcher: { changedTests: new Set(), invalidates: new Set(), handleFileChanged() {} },
        invalidateFile(p) { calls.invalidated.push(p); },
        clearSpecificationsCache() { calls.clearedSpecCache += 1; },
        async getRelevantTestSpecifications(filters) {
          if (filters.includes('only-fast.spec.ts')) return [baseSpecs[1]];
          return [...baseSpecs];
        },
        async runTestSpecifications(specList) {
          calls.runSpecs.push(specList.map((s) => ({ id: s.moduleId, testIds: s.testIds || [] })));
          calls.setupFilesDuringRun.push([...proj.config.setupFiles]);
          const first = specList[0];
          // Simulate zero-executed fallback when testIds === ['stale-id']
          if (first.testIds && first.testIds[0] === 'stale-id') {
            return {
              testModules: [{
                moduleId: first.moduleId,
                ok: () => true,
                errors: () => [],
                children: { allTests: () => [{ id: 'f_0', name: 't0', result: () => ({ state: 'skipped' }) }] },
              }],
              unhandledErrors: [],
            };
          }
          return {
            testModules: specList.map((s) => {
              const isSlow = s.moduleId.endsWith('slow.spec.ts');
              return {
                moduleId: s.moduleId,
                ok: () => true,
                errors: () => [],
                diagnostic: () => ({ duration: isSlow ? 400 : 15, collectDuration: 5, setupDuration: 5 }),
                children: {
                  allTests: () => [
                    {
                      id: isSlow ? 's_0' : 'f_0',
                      fullName: isSlow ? 'slow > t0' : 'fast > t0',
                      options: { concurrent: false },
                      diagnostic: () => ({ duration: isSlow ? 390 : 10 }),
                      meta: () => ({ __mutHits: isSlow ? [1] : [0], __mutModuleHits: [] }),
                      result: () => ({ state: 'passed' }),
                    },
                  ],
                },
              };
            }),
            unhandledErrors: [],
          };
        },
        async close() {},
      };
    }
    `,
  );

  // Verify PreserveOrderSequencer keeps exact order.
  const seq = new PreserveOrderSequencer({});
  assert.deepEqual(await seq.sort(['a', 'b', 'c']), ['a', 'b', 'c']);
  assert.deepEqual(await seq.shard(['a', 'b']), ['a', 'b']);

  // Verify buildCliOptions enables sharedViteServer and PreserveOrderSequencer by default.
  const cli = buildCliOptions({});
  assert.equal(cli.sharedViteServer, true);
  assert.equal(cli.fsModuleCache, false);
  assert.equal(cli.sequence.sequencer, PreserveOrderSequencer);

  const readReplies = captureIpc();
  await handleInit({
    id: 1,
    op: 'init',
    cwd,
    filters: [],
    pruneProjects: true,
    cliOptions: {},
  });

  // Baseline run with probe setupFile + extraMutatedFiles + diagnostics + shortest-first sort.
  const probePath = path.join(tmp, '.mutator-probe-setup.mjs');
  await handleRun({
    id: 2,
    op: 'run',
    probeSetupFile: probePath,
    extraMutatedFiles: [{ rel: 'src/b.ts', abs: path.join(cwd, 'src/b.ts') }],
    collectDiagnostics: true,
    sortShortestFirst: true,
  });

  // Routed run targeting fast.spec.ts with testIds: ['f_0'].
  await handleRun({
    id: 3,
    op: 'run',
    mutatedFileRel: 'src/a.ts',
    routeSpecs: [{ relPath: 'fast.spec.ts', testIds: ['f_0'] }],
  });

  // Routed run with stale testId triggers soundness fallback to full spec!
  await handleRun({
    id: 4,
    op: 'run',
    mutatedFileRel: 'src/a.ts',
    routeSpecs: [{ relPath: 'fast.spec.ts', testIds: ['stale-id'] }],
  });

  // Retarget to a new file without closing Vitest!
  await handleRetarget({
    id: 5,
    op: 'retarget',
    filters: ['only-fast.spec.ts'],
    restoreFiles: [{ rel: 'src/a.ts', abs: path.join(cwd, 'src/a.ts') }],
  });

  const replies = readReplies();
  const byId = new Map(replies.map((r) => [r.id, r]));
  assert.deepEqual(byId.get(1), { v: 1, id: 1, ok: true, kind: 'ready', specCount: 2 });

  const base = byId.get(2);
  assert.equal(base.passed, true);
  assert.equal(base.specDiagnostics.length, 2);
  assert.deepEqual(base.specDiagnostics[1].tests[0].hits, [0]);

  const vMod = await loadVitestNode(cwd);
  // During baseline run, probe setupFile was prepended; during mutant run 3, original setupFiles was restored!
  assert.equal(vMod.calls.setupFilesDuringRun[0].length, 2);
  assert.equal(vMod.calls.setupFilesDuringRun[0][0], toPosix(probePath));
  assert.deepEqual(vMod.calls.setupFilesDuringRun[1], ['tests/setup/node-runtime.ts']);
  assert.ok(vMod.calls.invalidated.some((p) => p.endsWith('src/b.ts')));

  // Run 3 passed testIds: ['f_0'] to fast.spec.ts!
  assert.deepEqual(vMod.calls.runSpecs[1][0].testIds, ['f_0']);

  // Run 4 saw 0 executed tests on 'stale-id' and automatically re-ran full spec (testIds: [])!
  assert.deepEqual(vMod.calls.runSpecs[2][0].testIds, ['stale-id']);
  assert.deepEqual(vMod.calls.runSpecs[3][0].testIds, []);
  assert.equal(byId.get(4).passed, true);

  // Retarget cleared spec cache, invalidated restored src/a.ts, and narrowed to 1 spec!
  assert.equal(vMod.calls.clearedSpecCache, 1);
  assert.ok(vMod.calls.invalidated.some((p) => p.endsWith('src/a.ts')));
  assert.deepEqual(byId.get(5), { v: 1, id: 5, ok: true, kind: 'ready', specCount: 1 });

  setIpcWriter();
  resetDriverState();
  fs.rmSync(tmp, { recursive: true, force: true });
});

test('Schemata config: project pruning, PreserveOrderSequencer, and fsModuleCache policy', () => {
  const exclusive = [
    'src/domain/customer-service/services/__tests__/customer-service-health-runtime.performance.spec.ts',
    'tests/main/external-client-control/observation-agent-e2e.spec.ts',
    'src/platforms/adapters/pinduoduo/messaging/inbound/__tests__/session-projection-source.spec.ts',
    'src/platforms/adapters/jingdong/runtime/__tests__/page-bridge.spec.ts',
  ];
  const nonIsolated = ['src/domain/**/*.spec.{ts,tsx}', 'scripts/**/*.spec.{ts,tsx}'];
  const projects = [
    {
      extends: true,
      test: {
        name: 'default',
        include: ['src/**/*.spec.{ts,tsx}', 'tests/**/*.spec.{ts,tsx}', 'scripts/**/*.spec.{ts,tsx}'],
        exclude: [...exclusive, ...nonIsolated],
      },
    },
    {
      extends: true,
      test: {
        name: 'non-isolated-node',
        include: nonIsolated,
        exclude: [...exclusive],
        isolate: false,
      },
    },
    { extends: true, test: { name: 'exclusive-performance-budget', include: [exclusive[0]] } },
    { extends: true, test: { name: 'exclusive-agent-subprocess', include: [exclusive[1]] } },
    { extends: true, test: { name: 'exclusive-ipc-noise', include: [exclusive[2]] } },
    { extends: true, test: { name: 'exclusive-no-process-isolation', include: [exclusive[3]] } },
  ];

  const r1 = pruneInlineProjects(
    projects,
    ['src/renderer/src/features/knowledge-base/utils/__tests__/customer-service-display.spec.ts'],
    '/repo',
  );
  assert.equal(r1.originalCount, 6);
  assert.equal(r1.prunedCount, 1);
  assert.equal(r1.projects[0].test.name, 'default');

  const r2 = pruneInlineProjects(projects, ['src/domain/knowledge-base/__tests__/foo.spec.ts'], '/repo');
  assert.equal(r2.prunedCount, 1);
  assert.equal(r2.projects[0].test.name, 'non-isolated-node');

  const r3 = pruneInlineProjects(projects, ['src/renderer/src/a.spec.ts', 'src/domain/b.spec.ts'], '/repo');
  assert.equal(r3.prunedCount, 2);

  const r4 = pruneInlineProjects(projects, [exclusive[0]], '/repo');
  assert.equal(r4.prunedCount, 1);
  assert.equal(r4.projects[0].test.name, 'exclusive-performance-budget');

  // Unmatched substring falls back safely to all 6 projects
  const r5 = pruneInlineProjects(projects, ['customer-service-display'], '/repo');
  assert.equal(r5.prunedCount, 6);

  // Schemata CLI options enable sharedViteServer + PreserveOrderSequencer + fsModuleCache (no deprecated experimental)
  const cli = buildCliOptions({
    filters: ['src/a.spec.ts'],
    schemata: {
      sharedViteServer: true,
      fsModuleCache: true,
      fsModuleCachePath: '/tmp/cache',
      isolate: false,
    },
  });
  assert.equal(cli.sharedViteServer, true);
  assert.equal(cli.fsModuleCache, true);
  assert.equal(cli.fsModuleCachePath, '/tmp/cache');
  assert.equal(cli.isolate, false);
  assert.equal(cli.experimental, undefined);
  assert.equal(cli.sequence.sequencer, PreserveOrderSequencer);
});

test('Schemata plugin: multi-file transform map, Vue ?query skip, fsModuleCache bypass, and persistent pool', async () => {
  const vueAbs = path.resolve('/repo/src/Modal.vue');
  const tsAbs = path.resolve('/repo/src/util.ts');
  const schemataCfg = {
    isolate: false,
    files: [
      {
        targetFileRel: 'src/Modal.vue',
        targetFileAbs: vueAbs,
        schemataSource: '<template></template><script setup>const x = __mut_id();</script>',
      },
      {
        targetFileRel: 'src/util.ts',
        targetFileAbs: tsAbs,
        schemataSource: 'export const f = () => __mut_id();',
      },
    ],
  };
  const state = createSchemataState(schemataCfg, '/repo', true);
  const plugins = createSchemataPlugins({ cwd: '/repo', filters: ['src/Modal.spec.ts'], schemata: schemataCfg }, state);
  const [configPlugin, transformPlugin] = plugins;
  assert.equal(configPlugin.api.vitest.ignoreFsModuleCache, true);
  assert.equal(transformPlugin.api.vitest.ignoreFsModuleCache, true);

  let keyGen = null;
  configPlugin.configureVitest({ defineCacheKeyGenerator: (cb) => { keyGen = cb; } });
  assert.equal(keyGen({ id: toPosix(vueAbs) }), false);
  assert.equal(keyGen({ id: `${toPosix(vueAbs)}?vue&type=script&setup=true&lang.ts` }), false);
  assert.equal(keyGen({ id: toPosix(tsAbs) }), false);
  assert.equal(keyGen({ id: state.stateGuardVirtualId }), false);
  assert.equal(keyGen({ id: '/repo/node_modules/vue/dist/vue.esm.js' }), undefined);

  assert.equal(transformPlugin.transform('<orig>', toPosix(vueAbs)).code, schemataCfg.files[0].schemataSource);
  assert.equal(transformPlugin.transform('<orig>', toPosix(tsAbs)).code, schemataCfg.files[1].schemataSource);
  assert.equal(state.transformCount, 2);
  assert.equal(transformPlugin.transform('<compiled>', `${toPosix(vueAbs)}?vue&type=script`), null);
  assert.equal(transformPlugin.transform('<other>', '/repo/src/other.ts'), null);

  state.entries[0].fallbackSource = '<template></template><script setup>fallback</script>';
  assert.equal(transformPlugin.transform('<orig>', toPosix(vueAbs)).code, state.entries[0].fallbackSource);
  assert.equal(transformPlugin.transform('<orig>', toPosix(tsAbs)).code, schemataCfg.files[1].schemataSource);

  const nextAbs = path.resolve('/repo/src/next.ts');
  const prev = replaceSchemataFiles(
    state,
    [{ targetFileRel: 'src/next.ts', targetFileAbs: nextAbs, schemataSource: 'export const n = 1;' }],
    '/repo',
  );
  assert.equal(prev.length, 2);
  assert.equal(transformPlugin.transform('<orig>', toPosix(vueAbs)), null);
  assert.equal(transformPlugin.transform('<orig>', toPosix(nextAbs)).code, 'export const n = 1;');

  assert.equal(transformPlugin.resolveId(state.stateGuardVirtualId), state.stateGuardVirtualId);
  assert.equal(transformPlugin.load(state.stateGuardVirtualId), STATE_GUARD_SETUP_SOURCE);

  let innerStarts = 0;
  let innerStops = 0;
  let innerSent = [];
  class FakeThreadsPoolWorker {
    constructor() {
      this._thread = null;
      this._listeners = new Map();
    }
    async start() {
      innerStarts += 1;
      this._thread = { fake: true };
    }
    async stop() {
      innerStops += 1;
      this._thread = null;
    }
    on(ev, cb) {
      if (!this._listeners.has(ev)) this._listeners.set(ev, new Set());
      this._listeners.get(ev).add(cb);
    }
    off(ev, cb) {
      this._listeners.get(ev)?.delete(cb);
    }
    send(msg) {
      innerSent.push(msg);
      if (msg.type === 'start') {
        for (const cb of this._listeners.get('message') || []) {
          cb({ type: 'started', __vitest_worker_response__: true });
        }
      }
      if (msg.type === 'run') {
        for (const cb of this._listeners.get('message') || []) {
          cb({ type: 'testfileFinished', __vitest_worker_response__: true, run: msg.run });
        }
      }
    }
  }

  const { ctrl, poolRunner } = createPersistentThreadsPool(FakeThreadsPoolWorker);
  const w1 = poolRunner.createPoolWorker({ project: { name: 'default' }, environment: { name: 'node' } });
  await w1.start();
  const w1Msgs = [];
  w1.on('message', (m) => w1Msgs.push(m));
  w1.send({ type: 'start', __vitest_worker_request__: true });
  w1.send({ type: 'run', __vitest_worker_request__: true, run: 1 });
  w1.send({ type: 'stop', __vitest_worker_request__: true });
  await new Promise((r) => setTimeout(r, 10));
  await w1.stop();

  assert.equal(innerStarts, 1);
  assert.equal(innerStops, 0);
  assert.ok(w1Msgs.some((m) => m.type === 'stopped'));

  const w2 = poolRunner.createPoolWorker({ project: { name: 'default' }, environment: { name: 'node' } });
  await w2.start();
  const w2Msgs = [];
  w2.on('message', (m) => w2Msgs.push(m));
  w2.send({ type: 'start', __vitest_worker_request__: true });
  w2.send({ type: 'run', __vitest_worker_request__: true, run: 2 });
  await new Promise((r) => setTimeout(r, 10));
  assert.equal(innerStarts, 1);
  assert.equal(ctrl.spawnCount, 1);
  assert.equal(ctrl.reuseCount, 1);
  assert.equal(innerSent.filter((m) => m.type === 'start').length, 1);
  assert.equal(innerSent.filter((m) => m.type === 'run').length, 2);
  assert.equal(w1Msgs.filter((m) => m.run === 2).length, 0);
  assert.equal(w2Msgs.filter((m) => m.run === 2).length, 1);

  await ctrl.shutdown();
  assert.equal(innerStops, 1);
});

test('Generic state guard resets plain window descriptors, setter window, DOM, storage, globals, probing hook, and mock importers', () => {
  const symLeak = Symbol('leaked');
  const storeData = new Map();
  const fakeStorage = {
    get length() { return storeData.size; },
    setItem(k, v) { storeData.set(k, v); },
    clear() { storeData.clear(); },
  };
  const hitHook = () => {};
  const plainRt = {
    __vitest_worker__: { providedContext: { __mutator_active__: 0, __mutator_probing__: true } },
    __MUTATOR_HIT__: hitHook,
    localStorage: fakeStorage,
    window: { existing: 'initial', removable: 123 },
    document: { body: { innerHTML: '' }, head: { innerHTML: '' } },
  };
  runStateGuardStep(plainRt);
  assert.equal(plainRt.__MUTATOR_ACTIVE__, 0);
  assert.equal(plainRt.__MUTATOR_HIT__, hitHook, 'baseline probing must keep __MUTATOR_HIT__ active');
  assert.equal(plainRt.__MUTATOR_DIRTY__, false);

  // Mutant run disables probing -> __MUTATOR_HIT__ is cleared automatically!
  plainRt.__vitest_worker__.providedContext.__mutator_active__ = 3;
  plainRt.__vitest_worker__.providedContext.__mutator_probing__ = false;
  plainRt.window.existing = 'mutated';
  delete plainRt.window.removable;
  plainRt.window.leakedProp = 'bad';
  plainRt.window[symLeak] = 'bad-sym';
  plainRt.document.body.innerHTML = '<div>leaked</div>';
  plainRt.document.head.innerHTML = '<style>bad</style>';
  plainRt.localStorage.setItem('k', 'v');
  plainRt.globalLeak = 999;

  runStateGuardStep(plainRt);
  assert.equal(plainRt.__MUTATOR_ACTIVE__, 3);
  assert.equal(plainRt.__MUTATOR_HIT__, undefined, 'non-probing mutant run must clear __MUTATOR_HIT__');
  assert.equal(plainRt.window.existing, 'initial');
  assert.equal(plainRt.window.removable, 123);
  assert.equal('leakedProp' in plainRt.window, false);
  assert.equal(symLeak in plainRt.window, false);
  assert.equal(plainRt.document.body.innerHTML, '');
  assert.equal(plainRt.document.head.innerHTML, '');
  assert.equal(storeData.size, 0);
  assert.equal('globalLeak' in plainRt, false);
  assert.equal(plainRt.__MUTATOR_DIRTY__, false);

  Object.defineProperty(plainRt.window, 'stuck', { value: 1, configurable: false });
  runStateGuardStep(plainRt);
  assert.equal(plainRt.__MUTATOR_DIRTY__, true);

  let setterCalls = 0;
  let backingWindow = { base: true };
  const setterRt = {
    __vitest_worker__: { providedContext: { __mutator_active__: 0 } },
    document: { body: { childNodes: [] }, documentElement: { childNodes: [] } },
  };
  Object.defineProperty(setterRt, 'window', {
    get() { return backingWindow; },
    set(v) { setterCalls += 1; backingWindow = { base: true, ...v }; },
    configurable: true,
    enumerable: true,
  });
  runStateGuardStep(setterRt);
  setterRt.window.extra = 42;
  setterRt.document.body.childNodes.push({ tag: 'div' });
  runStateGuardStep(setterRt);
  assert.equal(setterCalls, 1);
  assert.equal('extra' in setterRt.window, false);
  assert.equal(setterRt.document.body.childNodes.length, 0);

  const invalidated = [];
  const modMock = { id: 'mock:/repo/src/api.ts', importers: new Set(['/repo/src/comp.vue']) };
  const modComp = { id: '/repo/src/comp.vue', importers: new Set(['/repo/src/comp.spec.ts', '/repo/node_modules/vue/index.js']) };
  const modSpec = { id: '/repo/src/comp.spec.ts', importers: new Set() };
  const modVue = { id: '/repo/node_modules/vue/index.js', importers: new Set() };
  const modUnmocked = { id: '/repo/src/heavy-barrel.ts', importers: new Set() };
  const idToModuleMap = new Map([
    [modMock.id, modMock],
    [modComp.id, modComp],
    [modSpec.id, modSpec],
    [modVue.id, modVue],
    [modUnmocked.id, modUnmocked],
  ]);
  invalidateMockImporters({
    evaluatedModules: {
      idToModuleMap,
      invalidateModule(m) { invalidated.push(m.id); },
    },
  });
  assert.deepEqual(invalidated.sort(), ['/repo/src/comp.spec.ts', '/repo/src/comp.vue']);

  // Real module sharing a path with a mock: entry must itself be invalidated even when it also imports another mocked module.
  const crossInvalidated = [];
  const feedbackMock = { id: 'mock:/repo/src/feedback.ts', importers: new Set() };
  const feedbackReal = { id: '/repo/src/feedback.ts', importers: new Set(['/repo/src/list.vue']) };
  const listMock = { id: 'mock:/repo/src/list.vue', importers: new Set() };
  const listReal = { id: '/repo/src/list.vue', importers: new Set(['/repo/src/list.spec.ts']) };
  const listSpec = { id: '/repo/src/list.spec.ts', importers: new Set() };
  invalidateMockImporters({
    evaluatedModules: {
      idToModuleMap: new Map([
        [feedbackMock.id, feedbackMock],
        [feedbackReal.id, feedbackReal],
        [listMock.id, listMock],
        [listReal.id, listReal],
        [listSpec.id, listSpec],
      ]),
      invalidateModule(m) { crossInvalidated.push(m.id); },
    },
  });
  assert.deepEqual(
    crossInvalidated.sort(),
    ['/repo/src/feedback.ts', '/repo/src/list.spec.ts', '/repo/src/list.vue'],
  );

  const fn = new Function('globalThis', STATE_GUARD_SETUP_SOURCE);
  const sandbox = { __vitest_worker__: { providedContext: { __mutator_active__: 5 } } };
  fn(sandbox);
  assert.equal(sandbox.__MUTATOR_ACTIVE__, 5);
  assert.ok(sandbox.__MUTATOR_STATE_SNAP__);
});

test('Schemata mode reports driver_error, supports filter-only set_schemata_files, pruned_project_miss, and probe serializedConfig', async () => {
  resetDriverState();
  const readReplies = captureIpc();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vd_sch_synergy_'));
  fs.writeFileSync(path.join(tmp, 'package.json'), '{"name":"sch-synergy","type":"module"}');
  const vDir = path.join(tmp, 'node_modules', 'vitest');
  fs.mkdirSync(vDir, { recursive: true });
  fs.writeFileSync(path.join(vDir, 'package.json'), '{"name":"vitest","type":"module","exports":{"./node":"./index.mjs"}}');
  fs.writeFileSync(
    path.join(vDir, 'index.mjs'),
    `let shouldCrash = false;
     export const trace = { provided: [], setupSnapshots: [], filterQueries: [], invalidated: 0 };
     export function __setCrash(v) { shouldCrash = v; }
     export async function createVitest(_mode, _cli, viteOverrides) {
       const cfgPlugin = (viteOverrides?.plugins || []).find((p) => p.name === 'mutator:schemata-config');
       if (cfgPlugin?.config?.handler) {
         const userCfg = {
           root: process.cwd(),
           test: {
             projects: [
               { test: { name: 'a', include: ['a.spec.ts'] } },
               { test: { name: 'b', include: ['b.spec.ts'] } },
             ],
           },
         };
         cfgPlugin.config.handler(userCfg);
       }
       const proj = {
         config: { setupFiles: ['base-setup.ts'] },
         serializedConfig: { setupFiles: ['base-setup.ts'] },
         provide(k, v) { trace.provided.push([k, v]); },
         vite: {
           moduleGraph: {
             getModulesByFile: () => [{ id: 'x' }],
             invalidateModule: () => { trace.invalidated += 1; },
           },
         },
       };
       return {
         config: { root: process.cwd() },
         projects: [proj],
         provide(k, v) { trace.provided.push([k, v]); },
         state: { filesMap: new Map(), idMap: new Map(), errorsSet: new Set(), pathsSet: new Set() },
         watcher: { changedTests: new Set(), invalidates: new Set() },
         clearSpecificationsCache() {},
         async getRelevantTestSpecifications(filters) {
           trace.filterQueries.push([...(filters || [])]);
           if ((filters || []).includes('b.spec.ts')) return [];
           return [{ moduleId: 'a.spec.ts', project: proj }];
         },
         async runTestSpecifications() {
           trace.setupSnapshots.push({
             cfg: [...proj.config.setupFiles],
             ser: [...proj.serializedConfig.setupFiles],
           });
           if (shouldCrash) throw new Error('worker_ipc_disconnected');
           return {
             testModules: [{
               moduleId: 'a.spec.ts',
               ok: () => true,
               errors: () => [],
               children: { allTests: () => [{ id: 't1', name: 't1', result: () => ({ state: 'passed' }) }] },
             }],
             unhandledErrors: [],
           };
         },
         async close() {},
       };
     }`,
  );
  const vMod = await import(`file:///${path.join(vDir, 'index.mjs').replace(/\\/g, '/')}`);
  const targetAbs = path.join(tmp, 'src', 'a.ts');
  await handleInit({
    id: 100,
    cwd: tmp,
    filters: ['a.spec.ts'],
    schemata: {
      isolate: true,
      pruneProjects: true,
      files: [{ targetFileRel: 'src/a.ts', targetFileAbs: targetAbs, schemataSource: 'export const x = 1;' }],
    },
  });

  // Baseline probe updates BOTH project.config.setupFiles AND project.serializedConfig.setupFiles, then restores both!
  await handleRun({ id: 101, activeMutantId: 0, probeSetupFile: '/tmp/probe.mjs', collectDiagnostics: true });
  assert.equal(vMod.trace.setupSnapshots[0].cfg[0], '/tmp/probe.mjs');
  assert.equal(vMod.trace.setupSnapshots[0].ser[0], '/tmp/probe.mjs');

  // Filter-only set_schemata_files (files omitted) causes ZERO invalidations!
  const invBefore = vMod.trace.invalidated;
  await handleSetSchemataFiles({ id: 102, filters: ['a.spec.ts'] });
  assert.equal(vMod.trace.invalidated, invBefore, 'filter-only set_schemata_files must not invalidate files');

  // Retarget to filter belonging to pruned project returns pruned_project_miss!
  await handleSetSchemataFiles({ id: 103, filters: ['b.spec.ts'] });

  // Reset filters back to a.spec.ts and verify driver_error on exception
  await handleSetSchemataFiles({
    id: 104,
    files: [{ targetFileRel: 'src/b.ts', targetFileAbs: path.join(tmp, 'src', 'b.ts'), schemataSource: 'export const y = 2;' }],
    filters: ['a.spec.ts'],
  });
  vMod.__setCrash(true);
  await handleRun({ id: 105, activeMutantId: 1 });
  await handleSwitchIsolate({ id: 106 });

  const byId = new Map(readReplies().map((r) => [r.id, r]));
  assert.equal(byId.get(100).kind, 'ready');
  assert.equal(byId.get(101).passed, true);
  assert.equal(byId.get(102).kind, 'ready');
  assert.equal(byId.get(103).kind, 'pruned_project_miss');
  assert.equal(byId.get(104).kind, 'ready');
  assert.equal(byId.get(105).ok, false);
  assert.equal(byId.get(105).kind, 'driver_error');
  assert.ok(byId.get(105).error.includes('worker_ipc_disconnected'));
  assert.equal(byId.get(106).kind, 'ready');

  setIpcWriter();
  resetDriverState();
  fs.rmSync(tmp, { recursive: true, force: true });
});

test('syncActiveMutantGlobal, provideActiveMutant, disableBail, and infection diagnostics work cleanly', async () => {
  const rt = {
    __vitest_worker__: {
      config: { bail: 1 },
      providedContext: {
        __mutator_active__: 0,
        __mutator_active_ids__: [2, 5],
        __mutator_probing__: true,
        __mutator_disable_bail__: true,
      },
    },
    __MUTATOR_HIT__: () => {},
    __MUTATOR_INFECT__: () => {},
  };
  syncActiveMutantGlobal(rt);
  assert.ok(rt.__MUTATOR_ACTIVE_SET__ instanceof Set);
  assert.deepEqual(Array.from(rt.__MUTATOR_ACTIVE_SET__), [2, 5]);
  assert.equal(rt.__vitest_worker__.config.bail, 0);
  assert.equal(typeof rt.__MUTATOR_INFECT__, 'function');

  rt.__vitest_worker__.providedContext = {
    __mutator_active__: 3,
    __mutator_active_ids__: [],
    __mutator_probing__: false,
    __mutator_disable_bail__: false,
  };
  syncActiveMutantGlobal(rt);
  assert.equal(rt.__MUTATOR_ACTIVE__, 3);
  assert.equal(rt.__MUTATOR_ACTIVE_SET__, undefined);
  assert.equal(rt.__vitest_worker__.config.bail, 1);
  assert.equal(rt.__MUTATOR_HIT__, undefined);
  assert.equal(rt.__MUTATOR_INFECT__, undefined);

  const provided = [];
  const projProvided = [];
  const fakeV = {
    provide(k, v) { provided.push([k, v]); },
    projects: [{ provide(k, v) { projProvided.push([k, v]); } }],
  };
  provideActiveMutant(fakeV, { id: 9, ids: [4, 7], disableBail: true }, false);
  assert.equal(globalThis.__MUTATOR_ACTIVE__, 0);
  assert.deepEqual(Array.from(globalThis.__MUTATOR_ACTIVE_SET__), [4, 7]);
  assert.deepEqual(provided.find(([k]) => k === '__mutator_active_ids__')[1], [4, 7]);
  assert.deepEqual(projProvided.find(([k]) => k === '__mutator_active_ids__')[1], [4, 7]);
  assert.equal(provided.find(([k]) => k === '__mutator_disable_bail__')[1], true);
  assert.equal(projProvided.find(([k]) => k === '__mutator_disable_bail__')[1], true);
  provideActiveMutant(fakeV, [8, 0, -1], true);
  assert.deepEqual(Array.from(globalThis.__MUTATOR_ACTIVE_SET__), [8]);
  provideActiveMutant(fakeV, 5, false);
  assert.equal(globalThis.__MUTATOR_ACTIVE__, 5);
  assert.equal(globalThis.__MUTATOR_ACTIVE_SET__, undefined);

  // Set and plain-object lookup map forms in syncActiveMutantGlobal
  const setRt = { __vitest_worker__: { providedContext: { __mutator_active_ids__: new Set([11]) } } };
  syncActiveMutantGlobal(setRt);
  assert.ok(setRt.__MUTATOR_ACTIVE_SET__ instanceof Set);
  assert.equal(setRt.__MUTATOR_ACTIVE_SET__.has(11), true);
  const objRt = { __vitest_worker__: { providedContext: { __mutator_active_ids__: { 12: true } } } };
  syncActiveMutantGlobal(objRt);
  assert.equal(objRt.__MUTATOR_ACTIVE_SET__[12], true);

  const emptyRt = { __vitest_worker__: { providedContext: { __mutator_active_ids__: new Set() } } };
  syncActiveMutantGlobal(emptyRt);
  assert.equal(emptyRt.__MUTATOR_ACTIVE_SET__, undefined);
  const emptyObjRt = { __vitest_worker__: { providedContext: { __mutator_active_ids__: {} } } };
  syncActiveMutantGlobal(emptyObjRt);
  assert.equal(emptyObjRt.__MUTATOR_ACTIVE_SET__, undefined);

  const modDiag = extractSpecDiagnostics([
    {
      moduleId: path.resolve('a.spec.ts'),
      diagnostic: () => ({ duration: 10 }),
      children: {
        allTests: () => [
          {
            id: 't1',
            name: 't1',
            options: { concurrent: true },
            meta: () => ({ __mutProbeRan: true, __mutHits: [1, 2], __mutInfects: [1], __mutModuleHits: [9], __mutModuleInfects: [9] }),
            diagnostic: () => ({ duration: 5 }),
          },
          {
            name: 'bare',
          },
        ],
      },
    },
    {
      moduleId: path.resolve('empty.spec.ts'),
    },
  ], path.resolve('.'));
  assert.equal(modDiag[0].hasConcurrent, true);
  assert.equal(modDiag[0].probeLoaded, true);
  assert.deepEqual(modDiag[0].moduleInfects, [9]);
  assert.deepEqual(modDiag[0].tests[0].infects, [1]);
  assert.equal(modDiag[0].tests[1].id, '');
  assert.equal(modDiag[0].tests[1].fullName, 'bare');
  assert.equal(modDiag[1].probeLoaded, false);
  assert.deepEqual(modDiag[1].tests, []);

  resetDriverState();
  const readReplies = captureIpc();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'vd_bail_'));
  fs.writeFileSync(path.join(tmp, 'package.json'), '{"name":"bail-test","type":"module"}');
  const vDir = path.join(tmp, 'node_modules', 'vitest');
  fs.mkdirSync(vDir, { recursive: true });
  fs.writeFileSync(path.join(vDir, 'package.json'), '{"name":"vitest","type":"module","exports":{"./node":"./index.mjs"}}');
  fs.writeFileSync(
    path.join(vDir, 'index.mjs'),
    `export const seen = { bails: [] };
     export async function createVitest() {
       const cfg = { root: process.cwd(), bail: 1 };
       const cfgOverride = { bail: 1 };
       const proj = { config: { bail: 1 }, serializedConfig: { bail: 1 }, provide() {}, vite: { moduleGraph: { getModulesByFile: () => null, invalidateModule: () => {} } } };
       return {
         config: cfg,
         configOverride: cfgOverride,
         projects: [proj],
         provide() {},
         state: { filesMap: new Map(), idMap: new Map(), errorsSet: new Set(), pathsSet: new Set() },
         watcher: { changedTests: new Set(), invalidates: new Set() },
         async getRelevantTestSpecifications() { return [{ moduleId: 'a.spec.ts', project: proj }, { moduleId: 'b.spec.ts', project: proj }]; },
         async runTestSpecifications() {
           seen.bails.push([cfg.bail, cfgOverride.bail, proj.config.bail, proj.serializedConfig.bail]);
           return {
             testModules: [
               { moduleId: 'a.spec.ts', ok: () => false, errors: () => [], children: { allTests: () => [{ id: 'ta1', name: 'ta1', result: () => ({ state: 'failed', errors: [new Error('fa')] }) }] } },
               { moduleId: 'b.spec.ts', ok: () => false, errors: () => [], children: { allTests: () => [{ id: 'tb1', name: 'tb1', result: () => ({ state: 'failed', errors: [new Error('fb')] }) }] } },
             ],
             unhandledErrors: [],
           };
         },
         async close() {},
       };
     }`,
  );
  const vMod = await import(`file:///${path.join(vDir, 'index.mjs').replace(/\\/g, '/')}`);
  await handleInit({
    id: 200,
    cwd: tmp,
    filters: ['a.spec.ts', 'b.spec.ts'],
    schemata: {
      isolate: true,
      files: [{ targetFileRel: 'src/a.ts', targetFileAbs: path.join(tmp, 'src', 'a.ts'), schemataSource: 'export const x = 1;' }],
    },
  });
  await handleRun({ id: 201, activeMutantIds: [1, 2], disableBail: true });
  await handleRun({ id: 202, activeMutantId: 1 });

  assert.deepEqual(vMod.seen.bails[0], [0, 0, 0, 0], 'disableBail must set bail=0 on vitest, configOverride, and projects');
  assert.deepEqual(vMod.seen.bails[1], [1, 1, 1, 1], 'bail must restore to 1 after run');
  const byId = new Map(readReplies().map((r) => [r.id, r]));
  assert.deepEqual(byId.get(201).failingTestIds, ['ta1', 'tb1']);
  assert.deepEqual(byId.get(201).failingSpecRels, ['a.spec.ts', 'b.spec.ts']);

  setIpcWriter();
  resetDriverState();
  fs.rmSync(tmp, { recursive: true, force: true });
});
