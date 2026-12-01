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
