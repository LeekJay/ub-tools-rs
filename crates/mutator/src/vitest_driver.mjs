import fs from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import readline from 'node:readline';
import { fileURLToPath, pathToFileURL } from 'node:url';

import {
  STATE_GUARD_SETUP_SOURCE,
  VIRTUAL_STATE_GUARD_BASENAME,
  applySchemataPostInit,
  createPersistentThreadsPool,
  createSchemataPlugins,
  createSchemataState,
  matchesAnyGlob,
  prepareSchemataRun,
  pruneInlineProjects,
  replaceSchemataFiles,
  toPosix,
} from './vitest_schemata.mjs';

const SENTINEL = process.env.MUTATOR_VITEST_SENTINEL || '__MUTATOR_VITEST_IPC__ ';
const rawStdoutWrite = process.stdout.write.bind(process.stdout);

const defaultExit = (code) => process.exit(code);

let ipcWrite = rawStdoutWrite;
let exitFn = defaultExit;
let vitest = null;
let vitestMod = null;
let lastInitMsg = null;
let schemataState = null;
let persistentPoolCtrl = null;
let specs = [];
let workerCwd = process.cwd();
let prunedProjects = false;
let closing = false;
let queue = Promise.resolve();

class PreserveOrderSequencer {
  constructor(ctx) {
    this.ctx = ctx;
  }
  async shard(files) {
    return files;
  }
  async sort(files) {
    return files;
  }
}

function setIpcWriter(fn = rawStdoutWrite) {
  ipcWrite = fn;
}

function setExitHandler(fn = defaultExit) {
  exitFn = fn;
}

function resetDriverState() {
  vitest = null;
  vitestMod = null;
  lastInitMsg = null;
  schemataState = null;
  persistentPoolCtrl = null;
  specs = [];
  workerCwd = process.cwd();
  prunedProjects = false;
  closing = false;
  queue = Promise.resolve();
  process.exitCode = 0;
}

function send(payload) {
  ipcWrite(`\n${SENTINEL}${JSON.stringify(payload)}\n`);
}

function normalizePathKey(value) {
  const posix = toPosix(value);
  return process.platform === 'win32' ? posix.toLowerCase() : posix;
}

function toRelPosix(absPath, cwd) {
  if (!absPath) return '';
  const absP = toPosix(absPath);
  const cwdP = toPosix(cwd || process.cwd()).replace(/\/+$/, '');
  const absKey = normalizePathKey(absP);
  const cwdKey = normalizePathKey(cwdP);
  if (absKey.startsWith(`${cwdKey}/`)) {
    return absP.slice(cwdP.length + 1);
  }
  const rel = path.posix.relative(cwdP, absP);
  return rel && !rel.startsWith('..') ? rel : absP;
}

function trimTail(lines, maxBytes = 4096) {
  return lines.filter(Boolean).join('\n').slice(-maxBytes);
}

function errorText(err) {
  if (!err) return '';
  if (err.stack) return err.stack;
  if (err.message) return err.message;
  return String(err);
}

function collectVitestCandidates(cwd) {
  const anchor = path.join(cwd, 'package.json');
  const localReq = createRequire(anchor);
  const candidates = [];
  for (const id of ['vitest/node', 'vite-plus/test/node']) {
    try {
      candidates.push(localReq.resolve(id));
    } catch {}
  }
  try {
    const vpPkg = localReq.resolve('vite-plus/package.json');
    candidates.push(createRequire(vpPkg).resolve('vitest/node'));
  } catch {}
  return candidates;
}

async function importFirstAvailable(candidates) {
  for (const resolved of candidates) {
    try {
      return await import(pathToFileURL(resolved).href);
    } catch {}
  }
  return null;
}

async function loadVitestNode(cwd) {
  const loaded = await importFirstAvailable(collectVitestCandidates(cwd));
  if (loaded) return loaded;
  return await import('vitest/node');
}

function assignMappedKeys(target, source, keys, check) {
  for (const key of keys) {
    if (check(source[key])) target[key] = source[key];
  }
}

function shouldAttachRelated(msg) {
  if (!msg.relatedSource) return false;
  return !Array.isArray(msg.filters) || msg.filters.length === 0;
}

function applyOptionalCliFlags(cli, opts, msg) {
  if (Array.isArray(opts.project) && opts.project.length > 0) cli.project = opts.project;
  if (typeof opts.testTimeout === 'number') cli.testTimeout = opts.testTimeout;
  if (opts.passWithNoTests === true) cli.passWithNoTests = true;
  if (shouldAttachRelated(msg)) cli.related = [msg.relatedSource];
}

function applySchemataCliOptions(cli, schemata, customPoolRunner) {
  if (schemata) {
    cli.sharedViteServer = schemata.sharedViteServer !== false;
    cli.fsModuleCache = schemata.fsModuleCache !== false;
    if (cli.fsModuleCache && schemata.fsModuleCachePath) {
      cli.fsModuleCachePath = schemata.fsModuleCachePath;
    }
    if (typeof schemata.isolate === 'boolean') cli.isolate = schemata.isolate;
  } else {
    cli.fsModuleCache = false;
    cli.experimental = { fsModuleCache: false };
  }
  if (customPoolRunner) cli.pool = customPoolRunner;
}

function buildCliOptions(msg, customPoolRunner = null) {
  const opts = msg.cliOptions || {};
  const schemata = msg.schemata || null;
  const cli = {
    watch: false,
    run: true,
    bail: 1,
    maxWorkers: 1,
    fileParallelism: false,
    ui: false,
    open: false,
    sharedViteServer: true,
    coverage: { enabled: false },
    reporters: [{ onInit() {} }],
    sequence: { sequencer: PreserveOrderSequencer },
  };
  assignMappedKeys(cli, opts, ['config', 'testNamePattern', 'dir', 'root', 'environment', 'pool'], Boolean);
  assignMappedKeys(cli, opts, ['isolate', 'globals'], (v) => typeof v === 'boolean');
  applySchemataCliOptions(cli, schemata, customPoolRunner);
  applyOptionalCliFlags(cli, opts, msg);
  return cli;
}

function hasProjectIncludeArray(project) {
  return Boolean(project && typeof project === 'object' && Array.isArray(project.test?.include));
}

function getInlineProjectsWithInclude(userConfig) {
  const testCfg = userConfig && userConfig.test;
  const projects = testCfg && testCfg.projects;
  if (!Array.isArray(projects) || projects.length <= 1) return null;
  return projects.every(hasProjectIncludeArray) ? projects : null;
}

function pruneInlineProjectsConfig(userConfig, filters) {
  const projects = getInlineProjectsWithInclude(userConfig);
  if (!projects) return false;
  const rootDir = userConfig.root || workerCwd;
  const pruned = pruneInlineProjects(projects, filters, rootDir);
  if (pruned.prunedCount === 0 || pruned.prunedCount >= pruned.originalCount) return false;
  userConfig.test.projects = pruned.projects;
  return true;
}

function createProjectPrunePlugin(filters, onPruned) {
  return {
    name: 'mutator:prune-inline-projects',
    enforce: 'pre',
    config(userConfig) {
      if (pruneInlineProjectsConfig(userConfig, filters)) onPruned();
    },
  };
}

function pushAbsCandidates(raw, rootPosix, cwd, mutatedAbs) {
  const absPosix = toPosix(mutatedAbs);
  const relFromCwd = path.posix.relative(toPosix(cwd), absPosix);
  if (relFromCwd && !relFromCwd.startsWith('..')) {
    raw.push(path.posix.join(rootPosix, relFromCwd));
  }
  raw.push(absPosix);
  try {
    raw.push(toPosix(fs.realpathSync(mutatedAbs)));
  } catch {}
}

function collectCandidatePaths(vitestInstance, cwd, mutatedRel, mutatedAbs) {
  const raw = [];
  const cfgRoot = vitestInstance.config ? vitestInstance.config.root : null;
  const rootPosix = toPosix(cfgRoot || cwd);
  if (mutatedRel) raw.push(path.posix.join(rootPosix, toPosix(mutatedRel)));
  if (mutatedAbs) pushAbsCandidates(raw, rootPosix, cwd, mutatedAbs);
  return Array.from(new Set(raw.filter(Boolean)));
}

function invalidateExactCandidates(mg, candidates) {
  if (typeof mg.getModulesByFile !== 'function' || typeof mg.invalidateModule !== 'function') return;
  for (const p of candidates) {
    const mods = mg.getModulesByFile(p);
    if (!mods) continue;
    for (const mod of mods) mg.invalidateModule(mod);
  }
}

function invalidateWindowsCaseMap(mg, lowerTargets, isWin, matched) {
  if (!isWin || !(mg.fileToModulesMap instanceof Map)) return;
  if (typeof mg.invalidateModule !== 'function') return;
  for (const [fileKey, mods] of mg.fileToModulesMap.entries()) {
    if (!lowerTargets.has(String(fileKey).toLowerCase())) continue;
    matched.add(fileKey);
    for (const mod of mods) mg.invalidateModule(mod);
  }
}

function invalidateGraphInstance(mg, candidates, lowerTargets, isWin, matched) {
  if (!mg) return;
  invalidateExactCandidates(mg, candidates);
  invalidateWindowsCaseMap(mg, lowerTargets, isWin, matched);
}

function collectProjectGraphs(project) {
  const vite = project ? project.vite : null;
  if (!vite) return [];
  const graphs = [vite.moduleGraph];
  if (vite.environments) {
    for (const env of Object.values(vite.environments)) {
      if (env) graphs.push(env.moduleGraph);
    }
  }
  return graphs;
}

function invalidateGraphPaths(vitestInstance, candidates) {
  const isWin = process.platform === 'win32';
  const lowerTargets = new Set(isWin ? candidates.map((p) => p.toLowerCase()) : candidates);
  const matched = new Set(candidates);
  for (const project of vitestInstance.projects || []) {
    for (const mg of collectProjectGraphs(project)) {
      invalidateGraphInstance(mg, candidates, lowerTargets, isWin, matched);
    }
  }
  if (typeof vitestInstance.invalidateFile === 'function') {
    for (const p of matched) vitestInstance.invalidateFile(p);
  }
  return Array.from(matched);
}

function clearCollection(col) {
  if (col && typeof col.clear === 'function') col.clear();
}

function clearWatcherSets(watcher) {
  if (!watcher) return;
  clearCollection(watcher.changedTests);
  clearCollection(watcher.invalidates);
}

function notifyWatcherInvalidated(watcher, matched) {
  if (!watcher) return;
  for (const p of matched) {
    if (typeof watcher.handleFileChanged === 'function') watcher.handleFileChanged(p);
    if (watcher.invalidates && typeof watcher.invalidates.add === 'function') watcher.invalidates.add(p);
  }
  clearCollection(watcher.changedTests);
}

function clearVitestState(state) {
  if (!state) return;
  clearCollection(state.filesMap);
  clearCollection(state.idMap);
  clearCollection(state.errorsSet);
  clearCollection(state.pathsSet);
}

function resetVitestBeforeRun(vitestInstance, cwd, mutatedRel, mutatedAbs) {
  if (mutatedRel || mutatedAbs) {
    const candidates = collectCandidatePaths(vitestInstance, cwd, mutatedRel, mutatedAbs);
    clearWatcherSets(vitestInstance.watcher);
    const matched = invalidateGraphPaths(vitestInstance, candidates);
    notifyWatcherInvalidated(vitestInstance.watcher, matched);
  }
  clearVitestState(vitestInstance.state);
  process.exitCode = 0;
}

function recordModuleErrors(mod, counts, tailLines) {
  const modErrors = typeof mod.errors === 'function' ? mod.errors() : [];
  for (const err of modErrors) {
    counts.moduleFailures += 1;
    tailLines.push(errorText(err));
  }
  return modErrors.length;
}

function recordFailedTestCase(tc, result, counts, tailLines) {
  counts.failedTests += 1;
  if (tc.id) {
    const tid = String(tc.id);
    if (!counts.failingTestId) counts.failingTestId = tid;
    counts.failingTestIds.add(tid);
  }
  const firstErr = Array.isArray(result.errors) ? result.errors[0] : null;
  tailLines.push(`FAIL ${tc.fullName || tc.name}: ${errorText(firstErr)}`);
}

function recordTestCase(tc, counts, tailLines) {
  counts.totalTests += 1;
  const result = typeof tc.result === 'function' ? tc.result() : null;
  const state = result ? result.state : null;
  if (state === 'passed' || state === 'failed') counts.executedTests += 1;
  if (state === 'failed') recordFailedTestCase(tc, result, counts, tailLines);
}

function recordModuleTests(mod, counts, tailLines) {
  if (!mod.children || typeof mod.children.allTests !== 'function') return;
  for (const tc of mod.children.allTests()) {
    recordTestCase(tc, counts, tailLines);
  }
}

function recordTestModule(mod, counts, tailLines) {
  const errCount = recordModuleErrors(mod, counts, tailLines);
  const prevFailed = counts.failedTests;
  recordModuleTests(mod, counts, tailLines);
  const modFailed = typeof mod.ok === 'function' && mod.ok() === false;
  if (modFailed && errCount === 0 && counts.failedTests === prevFailed) {
    counts.moduleFailures += 1;
  }
  if ((modFailed || errCount > 0 || counts.failedTests > prevFailed) && mod.moduleId) {
    counts.failingSpecRels.add(toRelPosix(mod.moduleId, workerCwd));
  }
}

function extractTestModules(res, vitestInstance) {
  if (res && res.testModules) return res.testModules;
  if (vitestInstance.state && typeof vitestInstance.state.getTestModules === 'function') {
    return vitestInstance.state.getTestModules();
  }
  return [];
}

function countUnhandledErrors(res, vitestInstance, counts, tailLines) {
  const resUnhandled = res && Array.isArray(res.unhandledErrors) ? res.unhandledErrors : [];
  for (const err of resUnhandled) tailLines.push(errorText(err));
  const stateErrors = vitestInstance.state && vitestInstance.state.errorsSet
    ? vitestInstance.state.errorsSet.size
    : 0;
  return resUnhandled.length + counts.moduleFailures + stateErrors;
}

function isModuleOk(mod) {
  if (typeof mod.ok === 'function') return mod.ok() !== false;
  return true;
}

function isRunPassing(counts, unhandledErrors, exitCode, testModules) {
  if (counts.failedTests !== 0 || unhandledErrors !== 0 || exitCode !== 0) return false;
  return testModules.every(isModuleOk);
}

function summarizeRun(res, vitestInstance) {
  const testModules = extractTestModules(res, vitestInstance);
  const counts = {
    totalTests: 0,
    executedTests: 0,
    failedTests: 0,
    moduleFailures: 0,
    failingTestId: null,
    failingTestIds: new Set(),
    failingSpecRels: new Set(),
  };
  const tailLines = [];
  for (const mod of testModules) recordTestModule(mod, counts, tailLines);
  const unhandledErrors = countUnhandledErrors(res, vitestInstance, counts, tailLines);
  const exitCode = process.exitCode || 0;
  return {
    testModules,
    totalTests: counts.totalTests,
    executedTests: counts.executedTests,
    failedTests: counts.failedTests,
    failingTestId: counts.failingTestId,
    failingTestIds: Array.from(counts.failingTestIds),
    failingSpecRels: Array.from(counts.failingSpecRels),
    unhandledErrors,
    exitCode,
    passed: isRunPassing(counts, unhandledErrors, exitCode, testModules),
    outputTail: trimTail(tailLines),
  };
}

function moduleDurationMs(mod) {
  const diag = typeof mod.diagnostic === 'function' ? mod.diagnostic() : null;
  if (!diag) return 0;
  return (Number(diag.duration) || 0) + (Number(diag.collectDuration) || 0) + (Number(diag.setupDuration) || 0);
}

function collectNumericIds(list) {
  return Array.isArray(list) ? list.filter((n) => typeof n === 'number') : [];
}

function readTestDurationMs(tc) {
  const tcDiag = typeof tc.diagnostic === 'function' ? tc.diagnostic() : null;
  return tcDiag ? Number(tcDiag.duration) || 0 : 0;
}

function addMetaIds(targetSet, values) {
  for (const id of collectNumericIds(values)) targetSet.add(id);
}

function buildTestDiagEntry(tc, meta) {
  return {
    id: tc.id ? String(tc.id) : '',
    fullName: String(tc.fullName || tc.name || ''),
    durationMs: readTestDurationMs(tc),
    hits: collectNumericIds(meta?.__mutHits),
    infects: collectNumericIds(meta?.__mutInfects),
  };
}

function extractTestDiag(tc, moduleHitsSet, moduleInfectsSet) {
  const meta = typeof tc.meta === 'function' ? tc.meta() : null;
  addMetaIds(moduleHitsSet, meta?.__mutModuleHits);
  addMetaIds(moduleInfectsSet, meta?.__mutModuleInfects);
  return {
    concurrent: Boolean(tc.options?.concurrent === true),
    probeRan: Boolean(meta?.__mutProbeRan),
    entry: buildTestDiagEntry(tc, meta),
  };
}

function readModuleTests(mod) {
  if (!mod.children || typeof mod.children.allTests !== 'function') return [];
  return mod.children.allTests();
}

function extractSingleSpecDiag(mod, cwd) {
  const moduleHitsSet = new Set();
  const moduleInfectsSet = new Set();
  let hasConcurrent = false;
  let probeLoaded = false;
  const tests = [];
  for (const tc of readModuleTests(mod)) {
    const parsed = extractTestDiag(tc, moduleHitsSet, moduleInfectsSet);
    hasConcurrent = hasConcurrent || parsed.concurrent;
    probeLoaded = probeLoaded || parsed.probeRan;
    tests.push(parsed.entry);
  }
  return {
    relPath: toRelPosix(mod.moduleId || '', cwd),
    durationMs: moduleDurationMs(mod),
    hasConcurrent,
    probeLoaded,
    moduleHits: Array.from(moduleHitsSet),
    moduleInfects: Array.from(moduleInfectsSet),
    tests,
  };
}

function extractSpecDiagnostics(testModules, cwd) {
  return (testModules || []).map((mod) => extractSingleSpecDiag(mod, cwd));
}

function sortSpecsShortestFirst(specList, specDiagnostics, cwd) {
  if (!Array.isArray(specDiagnostics) || specDiagnostics.length === 0) return;
  const durMap = new Map();
  for (const d of specDiagnostics) {
    durMap.set(normalizePathKey(d.relPath), d.durationMs);
  }
  specList.sort((a, b) => {
    const da = durMap.get(normalizePathKey(toRelPosix(a.moduleId || '', cwd))) ?? Number.MAX_SAFE_INTEGER;
    const db = durMap.get(normalizePathKey(toRelPosix(b.moduleId || '', cwd))) ?? Number.MAX_SAFE_INTEGER;
    return da - db;
  });
}

function buildRoutedSpecEntry(byRel, entry) {
  if (!entry || !entry.relPath) return null;
  const base = byRel.get(normalizePathKey(entry.relPath));
  if (!base) return null;
  const testIds = Array.isArray(entry.testIds) ? entry.testIds.filter(Boolean) : [];
  if (testIds.length > 0 && base.project && typeof base.project.createSpecification === 'function') {
    return base.project.createSpecification(base.moduleId, { testIds });
  }
  return base;
}

function resolveRoutedSpecs(baseSpecs, routeSpecs, cwd) {
  if (!Array.isArray(routeSpecs) || routeSpecs.length === 0) return null;
  const byRel = new Map(baseSpecs.map((s) => [normalizePathKey(toRelPosix(s.moduleId || '', cwd)), s]));
  const resolved = routeSpecs.map((entry) => buildRoutedSpecEntry(byRel, entry)).filter(Boolean);
  return resolved.length > 0 ? resolved : null;
}

function prependSetupTarget(cfg, normalized, snapshots) {
  if (!cfg) return;
  const raw = cfg.setupFiles;
  const prev = Array.isArray(raw) ? [...raw] : (raw ? [raw] : []);
  snapshots.push([cfg, prev]);
  if (!prev.some((f) => normalizePathKey(f) === normalizePathKey(normalized))) {
    cfg.setupFiles = [normalized, ...prev];
  }
}

function prependProjectSetupFile(project, normalized, snapshots) {
  if (!project) return;
  prependSetupTarget(project.config, normalized, snapshots);
  prependSetupTarget(project.serializedConfig, normalized, snapshots);
}

function attachProbeSetupFile(vitestInstance, probeSetupFile) {
  if (!probeSetupFile || !vitestInstance || !Array.isArray(vitestInstance.projects)) {
    return () => {};
  }
  const snapshots = [];
  const normalized = toPosix(probeSetupFile);
  for (const project of vitestInstance.projects) {
    prependProjectSetupFile(project, normalized, snapshots);
  }
  return () => {
    for (const [cfg, prev] of snapshots) cfg.setupFiles = prev;
  };
}

function findFailingModuleId(testModules) {
  const failing = testModules.find((m) => typeof m.ok === 'function' && !m.ok());
  return failing ? failing.moduleId : null;
}

function promoteFailingSpec(specList, testModules) {
  const failingId = findFailingModuleId(testModules);
  if (!failingId) return;
  const idx = specList.findIndex((s) => s.moduleId === failingId);
  if (idx > 0) {
    const [picked] = specList.splice(idx, 1);
    specList.unshift(picked);
  }
}

async function closeActiveVitest() {
  if (persistentPoolCtrl) {
    await persistentPoolCtrl.shutdown().catch(() => {});
    persistentPoolCtrl = null;
  }
  if (vitest) {
    const v = vitest;
    vitest = null;
    await Promise.race([
      v.close().catch(() => {}),
      new Promise((resolve) => setTimeout(resolve, 800)),
    ]);
  }
}

async function shutdown(code) {
  if (closing) return;
  closing = true;
  await closeActiveVitest();
  exitFn(code);
}

function failReply(id, kind, err) {
  const msg = typeof err === 'string' ? err : errorText(err);
  send({ v: 1, id, ok: false, kind, error: msg });
}

function hasRequiredVitestApi(instance) {
  if (!instance) return false;
  return (
    typeof instance.getRelevantTestSpecifications === 'function'
    && typeof instance.runTestSpecifications === 'function'
  );
}

function initSchemataRuntime(mod, msg) {
  let customPoolRunner = null;
  persistentPoolCtrl = null;
  schemataState = null;
  if (!msg.schemata) return null;
  const usePool = msg.schemata.persistentPool === true
    && msg.schemata.isolate === false
    && typeof mod.ThreadsPoolWorker === 'function';
  if (usePool) {
    const built = createPersistentThreadsPool(mod.ThreadsPoolWorker);
    persistentPoolCtrl = built.ctrl;
    customPoolRunner = built.poolRunner;
  }
  schemataState = createSchemataState(msg.schemata, workerCwd, Boolean(customPoolRunner));
  return customPoolRunner;
}

function attachVitePlugins(viteOverrides, msg) {
  if (schemataState) {
    const plugins = createSchemataPlugins(msg, schemataState);
    if (plugins.length > 0) viteOverrides.plugins = plugins;
    return;
  }
  const explicitProject = Array.isArray(msg.cliOptions?.project) && msg.cliOptions.project.length > 0;
  if (msg.pruneProjects !== false && !explicitProject && Array.isArray(msg.filters) && msg.filters.length > 0) {
    viteOverrides.plugins = [createProjectPrunePlugin(msg.filters, () => { prunedProjects = true; })];
  }
}

async function createVitestInstance(mod, msg) {
  const customPoolRunner = initSchemataRuntime(mod, msg);
  const cli = buildCliOptions(msg, customPoolRunner);
  const viteOverrides = { server: { watch: null } };
  if (msg.workerCacheDir) viteOverrides.cacheDir = msg.workerCacheDir;
  attachVitePlugins(viteOverrides, msg);
  const instance = await mod.createVitest('test', cli, viteOverrides, {
    stdout: process.stderr,
    stderr: process.stderr,
  });
  if (instance) instance.sequencer = new PreserveOrderSequencer(instance);
  if (schemataState) {
    applySchemataPostInit(instance, schemataState, customPoolRunner);
    if (schemataState.prunedProjectsCount < schemataState.originalProjectsCount) {
      prunedProjects = true;
    }
  }
  return instance;
}

async function handleInit(msg) {
  workerCwd = msg.cwd || process.cwd();
  prunedProjects = false;
  lastInitMsg = msg;
  let mod;
  try {
    mod = await loadVitestNode(workerCwd);
  } catch (err) {
    return failReply(msg.id, 'unsupported', err);
  }
  vitestMod = mod;
  if (!mod || typeof mod.createVitest !== 'function') {
    return failReply(msg.id, 'unsupported', 'vitest/node lacks createVitest');
  }
  try {
    vitest = await createVitestInstance(mod, msg);
    if (!hasRequiredVitestApi(vitest)) {
      return failReply(msg.id, 'unsupported', 'Vitest version lacks getRelevantTestSpecifications/runTestSpecifications');
    }
    specs = await vitest.getRelevantTestSpecifications(msg.filters || []);
    if (specs.length === 0) return failReply(msg.id, 'no_specs', 'No matching test specifications');
    send({ v: 1, id: msg.id, ok: true, kind: 'ready', specCount: specs.length });
  } catch (err) {
    failReply(msg.id, 'init_failed', err);
  }
}

async function handleSwitchIsolate(msg) {
  if (!vitestMod || !lastInitMsg || !lastInitMsg.schemata) {
    return failReply(msg.id, 'error', 'cannot switch isolate without schemata init');
  }
  try {
    await closeActiveVitest();
    prunedProjects = false;
    const nextInit = {
      ...lastInitMsg,
      schemata: { ...lastInitMsg.schemata, isolate: true, persistentPool: false },
    };
    lastInitMsg = nextInit;
    vitest = await createVitestInstance(vitestMod, nextInit);
    specs = await vitest.getRelevantTestSpecifications(nextInit.filters || []);
    if (specs.length === 0) return failReply(msg.id, 'no_specs', 'No matching specs after isolate switch');
    send({ v: 1, id: msg.id, ok: true, kind: 'ready', specCount: specs.length });
  } catch (err) {
    failReply(msg.id, 'init_failed', err);
  }
}

async function invalidateSchemataEntries(entries) {
  if (persistentPoolCtrl) await persistentPoolCtrl.recycle();
  for (const entry of entries) {
    resetVitestBeforeRun(vitest, workerCwd, entry.targetFileRel, entry.targetFileAbs);
  }
}

async function reloadSchemataSpecs(msg) {
  if (typeof vitest.clearSpecificationsCache === 'function') {
    vitest.clearSpecificationsCache();
  }
  if (vitest.config) {
    vitest.config.changed = false;
    vitest.config.related = shouldAttachRelated(msg) ? [msg.relatedSource] : undefined;
  }
  vitest.sequencer = new PreserveOrderSequencer(vitest);
  specs = await vitest.getRelevantTestSpecifications(msg.filters);
  if (specs.length === 0) {
    const kind = prunedProjects ? 'pruned_project_miss' : 'no_specs';
    const detail = prunedProjects ? 'Retarget filters did not match pruned inline projects' : 'No matching test specifications';
    return failReply(msg.id, kind, detail);
  }
  return null;
}

async function applySchemataFilesUpdate(files) {
  const prevEntries = replaceSchemataFiles(schemataState, files, workerCwd);
  if (lastInitMsg && lastInitMsg.schemata) {
    lastInitMsg = { ...lastInitMsg, schemata: { ...lastInitMsg.schemata, files } };
  }
  await invalidateSchemataEntries([...prevEntries, ...schemataState.entries]);
}

async function applySchemataFiltersUpdate(msg) {
  if (lastInitMsg) {
    lastInitMsg = { ...lastInitMsg, filters: msg.filters, relatedSource: msg.relatedSource || null };
  }
  await reloadSchemataSpecs(msg);
  return specs.length > 0;
}

async function handleSetSchemataFiles(msg) {
  if (!vitest || !schemataState) return failReply(msg.id, 'error', 'schemata not initialized');
  try {
    if (Array.isArray(msg.files)) await applySchemataFilesUpdate(msg.files);
    if (Array.isArray(msg.filters) && !(await applySchemataFiltersUpdate(msg))) return;
    send({ v: 1, id: msg.id, ok: true, kind: 'ready', specCount: specs.length });
  } catch (err) {
    failReply(msg.id, 'error', err);
  }
}

function invalidateFileMapEntries(mg, invalidated) {
  if (!(mg.fileToModulesMap instanceof Map)) return;
  for (const [fileKey, mods] of mg.fileToModulesMap.entries()) {
    const keyPosix = toPosix(fileKey);
    if (keyPosix.includes('/node_modules/')) continue;
    invalidated.add(keyPosix);
    for (const mod of mods) mg.invalidateModule(mod);
  }
}

function invalidateIdMapEntries(mg) {
  if (!(mg.idToModuleMap instanceof Map)) return;
  for (const [modId, mod] of mg.idToModuleMap.entries()) {
    if (!toPosix(modId).includes('/node_modules/')) mg.invalidateModule(mod);
  }
}

function invalidateGraphSourceEntries(mg, invalidated) {
  if (!mg || typeof mg.invalidateModule !== 'function') return;
  invalidateFileMapEntries(mg, invalidated);
  invalidateIdMapEntries(mg);
}

function invalidateProjectSourceModules(vitestInstance) {
  const invalidated = new Set();
  for (const project of vitestInstance.projects || []) {
    for (const mg of collectProjectGraphs(project)) {
      invalidateGraphSourceEntries(mg, invalidated);
    }
  }
  if (typeof vitestInstance.invalidateFile === 'function') {
    for (const p of invalidated) vitestInstance.invalidateFile(p);
  }
  return Array.from(invalidated);
}

function invalidateFileItems(vitestInstance, cwd, items) {
  if (!Array.isArray(items)) return;
  for (const item of items) {
    if (!item) continue;
    const candidates = collectCandidatePaths(vitestInstance, cwd, item.rel || null, item.abs || null);
    if (candidates.length > 0) {
      const matched = invalidateGraphPaths(vitestInstance, candidates);
      notifyWatcherInvalidated(vitestInstance.watcher, matched);
    }
  }
}

function resetVitestForRetarget(vitestInstance, msg) {
  clearWatcherSets(vitestInstance.watcher);
  invalidateFileItems(vitestInstance, workerCwd, msg.restoreFiles);
  notifyWatcherInvalidated(vitestInstance.watcher, invalidateProjectSourceModules(vitestInstance));
  clearVitestState(vitestInstance.state);
  if (typeof vitestInstance.clearSpecificationsCache === 'function') {
    vitestInstance.clearSpecificationsCache();
  }
  if (vitestInstance.config) {
    vitestInstance.config.changed = false;
    vitestInstance.config.related = shouldAttachRelated(msg) ? [msg.relatedSource] : undefined;
  }
  vitestInstance.sequencer = new PreserveOrderSequencer(vitestInstance);
}

async function handleRetarget(msg) {
  if (!vitest) return failReply(msg.id, 'error', 'Vitest not initialized');
  try {
    resetVitestForRetarget(vitest, msg);
    specs = await vitest.getRelevantTestSpecifications(msg.filters || []);
    if (specs.length === 0) {
      const kind = prunedProjects ? 'pruned_project_miss' : 'no_specs';
      const detail = prunedProjects ? 'Retarget filters did not match pruned inline projects' : 'No matching test specifications';
      return failReply(msg.id, kind, detail);
    }
    send({ v: 1, id: msg.id, ok: true, kind: 'ready', specCount: specs.length });
  } catch (err) {
    failReply(msg.id, 'error', err);
  }
}

async function handleWiden(msg) {
  if (!vitest) return failReply(msg.id, 'error', 'Vitest not initialized');
  try {
    vitest.config.related = undefined;
    vitest.config.changed = false;
    if (lastInitMsg) lastInitMsg = { ...lastInitMsg, filters: [], relatedSource: null };
    specs = await vitest.globTestSpecifications([]);
    if (specs.length === 0) return failReply(msg.id, 'no_specs', 'No test specifications after widening');
    send({ v: 1, id: msg.id, ok: true, kind: 'ready', specCount: specs.length });
  } catch (err) {
    failReply(msg.id, 'error', err);
  }
}

function sendRunResult(id, seconds, summary, dirty, extra = {}) {
  const payload = {
    v: 1,
    id,
    ok: true,
    kind: 'result',
    passed: summary.passed,
    dirty,
    failedTests: summary.failedTests,
    totalTests: summary.totalTests,
    executedTests: summary.executedTests ?? summary.totalTests,
    unhandledErrors: summary.unhandledErrors,
    seconds,
    outputTail: summary.outputTail,
  };
  if (extra.failingSpecRel) payload.failingSpecRel = extra.failingSpecRel;
  if (extra.failingTestId) payload.failingTestId = extra.failingTestId;
  if (Array.isArray(extra.failingSpecRels) && extra.failingSpecRels.length > 0) {
    payload.failingSpecRels = extra.failingSpecRels;
  }
  if (Array.isArray(extra.failingTestIds) && extra.failingTestIds.length > 0) {
    payload.failingTestIds = extra.failingTestIds;
  }
  if (extra.specDiagnostics) payload.specDiagnostics = extra.specDiagnostics;
  send(payload);
}

function isZeroExecution(summary) {
  if (summary.testModules.length !== 0) return false;
  return summary.failedTests === 0 && summary.unhandledErrors === 0 && summary.exitCode === 0;
}

async function runSpecsWithFallback(runSpecs, routed, msg) {
  const res = await vitest.runTestSpecifications(runSpecs, false);
  const summary = summarizeRun(res, vitest);
  const needsFullFallback = Boolean(routed)
    && summary.executedTests === 0
    && summary.failedTests === 0
    && summary.unhandledErrors === 0;
  if (!needsFullFallback) return summary;
  const fullSpecs = resolveRoutedSpecs(specs, msg.routeSpecs.map((r) => ({ relPath: r.relPath })), workerCwd) || specs;
  clearVitestState(vitest.state);
  process.exitCode = 0;
  return summarizeRun(await vitest.runTestSpecifications(fullSpecs, false), vitest);
}

function copyNonEmptyArray(extra, key, values) {
  if (Array.isArray(values) && values.length > 0) extra[key] = values;
}

function attachFailureDetails(extra, summary, routed, disableBail) {
  const failingId = findFailingModuleId(summary.testModules);
  if (failingId) extra.failingSpecRel = toRelPosix(failingId, workerCwd);
  if (summary.failingTestId) extra.failingTestId = summary.failingTestId;
  copyNonEmptyArray(extra, 'failingSpecRels', summary.failingSpecRels);
  copyNonEmptyArray(extra, 'failingTestIds', summary.failingTestIds);
  if (!routed && !disableBail) promoteFailingSpec(specs, summary.testModules);
}

function attachRunDiagnostics(extra, summary, msg) {
  extra.specDiagnostics = extractSpecDiagnostics(summary.testModules, workerCwd);
  if (msg.sortShortestFirst === true) sortSpecsShortestFirst(specs, extra.specDiagnostics, workerCwd);
}

function buildRunExtra(summary, routed, msg) {
  const extra = {};
  if (!summary.passed) attachFailureDetails(extra, summary, routed, msg.disableBail);
  if (msg.collectDiagnostics === true) attachRunDiagnostics(extra, summary, msg);
  return extra;
}

function pushBailTarget(targets, cfg) {
  if (cfg) targets.push([cfg, cfg.bail]);
}

function snapshotBailTargets(vitestInstance) {
  const targets = [];
  pushBailTarget(targets, vitestInstance.config);
  pushBailTarget(targets, vitestInstance.configOverride);
  for (const project of vitestInstance.projects || []) {
    pushBailTarget(targets, project?.config);
    pushBailTarget(targets, project?.serializedConfig);
  }
  return targets;
}

function applyDisableBail(vitestInstance, disableBail) {
  if (disableBail !== true) return () => {};
  const targets = snapshotBailTargets(vitestInstance);
  for (const [cfg] of targets) cfg.bail = 0;
  return () => {
    for (const [cfg, prev] of targets) cfg.bail = prev === undefined ? 1 : prev;
  };
}

async function prepareRunRequest(msg, isSchemata) {
  if (isSchemata) {
    await prepareSchemataRun({
      vitest,
      state: schemataState,
      poolCtrl: persistentPoolCtrl,
      msg,
      cwd: workerCwd,
      resetFn: resetVitestBeforeRun,
      clearStateFn: clearVitestState,
    });
    return;
  }
  resetVitestBeforeRun(vitest, workerCwd, msg.mutatedFileRel || null, msg.mutatedFileAbs || null);
  invalidateFileItems(vitest, workerCwd, msg.extraMutatedFiles);
}

async function handleRunFailure(msg, isSchemata, t0, err) {
  if (persistentPoolCtrl) await persistentPoolCtrl.recycle().catch(() => {});
  // In Schemata mode, runner/transport exceptions are reported as `driver_error` so Rust
  // retries in isolate:true / subprocess instead of falsely marking the mutant KILLED.
  if (isSchemata) {
    failReply(msg.id, 'driver_error', err);
    return;
  }
  const seconds = (performance.now() - t0) / 1000;
  sendRunResult(
    msg.id,
    seconds,
    { passed: false, failedTests: 0, totalTests: 0, executedTests: 0, unhandledErrors: 1, outputTail: errorText(err) },
    true,
  );
}

async function handleRun(msg) {
  if (!vitest) return failReply(msg.id, 'error', 'Vitest not initialized');
  const t0 = performance.now();
  const isSchemata = Boolean(schemataState && schemataState.entries.length > 0);
  await prepareRunRequest(msg, isSchemata);
  const detachProbe = attachProbeSetupFile(vitest, msg.probeSetupFile || null);
  const restoreBail = applyDisableBail(vitest, msg.disableBail);
  const routed = resolveRoutedSpecs(specs, msg.routeSpecs, workerCwd);
  try {
    const summary = await runSpecsWithFallback(routed || specs, routed, msg);
    const seconds = (performance.now() - t0) / 1000;
    if (isZeroExecution(summary)) return failReply(msg.id, 'error', 'zero test modules executed');
    if (persistentPoolCtrl && summary.unhandledErrors > 0) await persistentPoolCtrl.recycle();
    sendRunResult(msg.id, seconds, summary, false, buildRunExtra(summary, routed, msg));
  } catch (err) {
    await handleRunFailure(msg, isSchemata, t0, err);
  } finally {
    restoreBail();
    detachProbe();
  }
}

const OP_HANDLERS = {
  init: handleInit,
  retarget: handleRetarget,
  switch_isolate: handleSwitchIsolate,
  set_schemata_files: handleSetSchemataFiles,
  widen: handleWiden,
  run: handleRun,
};

async function dispatchMessage(msg) {
  if (msg.op === 'close') {
    send({ v: 1, id: msg.id, ok: true, kind: 'closed' });
    return shutdown(0);
  }
  const handler = OP_HANDLERS[msg.op];
  if (handler) return handler(msg);
  const id = msg.id ?? -1;
  send({ v: 1, id, ok: false, kind: 'error', error: `unknown op: ${msg.op}` });
}

async function processInputLine(line) {
  const trimmed = line.trim();
  if (!trimmed) return;
  let msg;
  try {
    msg = JSON.parse(trimmed);
  } catch (err) {
    send({ v: 1, id: -1, ok: false, kind: 'error', error: `invalid JSON request: ${err}` });
    return;
  }
  await dispatchMessage(msg);
}

function isDirectEntry() {
  const entry = process.argv[1];
  if (!entry) return false;
  const selfPath = path.resolve(fileURLToPath(import.meta.url));
  const argPath = path.resolve(entry);
  if (process.platform === 'win32') {
    return selfPath.toLowerCase() === argPath.toLowerCase();
  }
  return selfPath === argPath;
}

function startIpcLoop() {
  process.stdout.write = process.stderr.write.bind(process.stderr);
  const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  rl.on('line', (line) => {
    queue = queue.then(() => processInputLine(line));
  });
  rl.on('close', () => {
    void shutdown(0);
  });
  process.stdin.on('close', () => {
    void shutdown(0);
  });
}

if (isDirectEntry()) {
  startIpcLoop();
}

export {
  PreserveOrderSequencer,
  SENTINEL,
  STATE_GUARD_SETUP_SOURCE,
  VIRTUAL_STATE_GUARD_BASENAME,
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
  matchesAnyGlob,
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
};
