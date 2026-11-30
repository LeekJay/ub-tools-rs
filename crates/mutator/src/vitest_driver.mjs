import fs from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';
import { performance } from 'node:perf_hooks';
import readline from 'node:readline';
import { fileURLToPath, pathToFileURL } from 'node:url';

const SENTINEL = process.env.MUTATOR_VITEST_SENTINEL || '__MUTATOR_VITEST_IPC__ ';
const rawStdoutWrite = process.stdout.write.bind(process.stdout);

let ipcWrite = rawStdoutWrite;
let exitFn = (code) => process.exit(code);
let vitest = null;
let specs = [];
let workerCwd = process.cwd();
let closing = false;
let queue = Promise.resolve();

function setIpcWriter(fn) {
  ipcWrite = fn || rawStdoutWrite;
}

function setExitHandler(fn) {
  exitFn = fn || ((code) => process.exit(code));
}

function resetDriverState() {
  vitest = null;
  specs = [];
  workerCwd = process.cwd();
  closing = false;
  queue = Promise.resolve();
  process.exitCode = 0;
}

function send(payload) {
  ipcWrite(`\n${SENTINEL}${JSON.stringify(payload)}\n`);
}

function toPosix(value) {
  return String(value).replace(/\\/g, '/');
}

function trimTail(lines, maxBytes = 4096) {
  const joined = lines.filter(Boolean).join('\n');
  if (joined.length <= maxBytes) return joined;
  return joined.slice(joined.length - maxBytes);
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

function buildCliOptions(msg) {
  const opts = msg.cliOptions || {};
  const cli = {
    watch: false,
    run: true,
    bail: 1,
    maxWorkers: 1,
    fileParallelism: false,
    ui: false,
    open: false,
    coverage: { enabled: false },
    reporters: [{ onInit() {} }],
    fsModuleCache: false,
    experimental: { fsModuleCache: false },
  };
  assignMappedKeys(cli, opts, ['config', 'testNamePattern', 'dir', 'root', 'environment', 'pool'], Boolean);
  assignMappedKeys(cli, opts, ['isolate', 'globals'], (v) => typeof v === 'boolean');
  applyOptionalCliFlags(cli, opts, msg);
  return cli;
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

function recordTestCase(tc, counts, tailLines) {
  counts.totalTests += 1;
  const result = typeof tc.result === 'function' ? tc.result() : null;
  if (!result || result.state !== 'failed') return;
  counts.failedTests += 1;
  const firstErr = Array.isArray(result.errors) ? result.errors[0] : null;
  const label = tc.fullName || tc.name;
  tailLines.push(`FAIL ${label}: ${errorText(firstErr)}`);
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
  const counts = { totalTests: 0, failedTests: 0, moduleFailures: 0 };
  const tailLines = [];
  for (const mod of testModules) recordTestModule(mod, counts, tailLines);
  const unhandledErrors = countUnhandledErrors(res, vitestInstance, counts, tailLines);
  const exitCode = process.exitCode || 0;
  return {
    testModules,
    totalTests: counts.totalTests,
    failedTests: counts.failedTests,
    unhandledErrors,
    exitCode,
    passed: isRunPassing(counts, unhandledErrors, exitCode, testModules),
    outputTail: trimTail(tailLines),
  };
}

function findFailingModuleId(testModules) {
  const failing = testModules.find((m) => typeof m.ok === 'function' && !m.ok());
  return failing ? failing.moduleId : null;
}

function promoteFailingSpec(specList, testModules) {
  if (specList.length <= 1) return;
  const failingId = findFailingModuleId(testModules);
  if (!failingId) return;
  const idx = specList.findIndex((s) => s.moduleId === failingId);
  if (idx > 0) {
    const [picked] = specList.splice(idx, 1);
    specList.unshift(picked);
  }
}

async function shutdown(code) {
  if (closing) return;
  closing = true;
  if (vitest) {
    await Promise.race([
      vitest.close().catch(() => {}),
      new Promise((resolve) => setTimeout(resolve, 500)),
    ]);
  }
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

async function createVitestInstance(mod, msg) {
  const cli = buildCliOptions(msg);
  const viteOverrides = { server: { watch: null } };
  if (msg.workerCacheDir) viteOverrides.cacheDir = msg.workerCacheDir;
  return await mod.createVitest('test', cli, viteOverrides, {
    stdout: process.stderr,
    stderr: process.stderr,
  });
}

async function handleInit(msg) {
  workerCwd = msg.cwd || process.cwd();
  let mod;
  try {
    mod = await loadVitestNode(workerCwd);
  } catch (err) {
    return failReply(msg.id, 'unsupported', err);
  }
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

async function handleWiden(msg) {
  if (!vitest) return failReply(msg.id, 'error', 'Vitest not initialized');
  try {
    vitest.config.related = undefined;
    vitest.config.changed = false;
    specs = await vitest.globTestSpecifications([]);
    if (specs.length === 0) return failReply(msg.id, 'no_specs', 'No test specifications after widening');
    send({ v: 1, id: msg.id, ok: true, kind: 'ready', specCount: specs.length });
  } catch (err) {
    failReply(msg.id, 'error', err);
  }
}

function sendRunResult(id, seconds, summary, dirty) {
  send({
    v: 1,
    id,
    ok: true,
    kind: 'result',
    passed: summary.passed,
    dirty,
    failedTests: summary.failedTests,
    totalTests: summary.totalTests,
    unhandledErrors: summary.unhandledErrors,
    seconds,
    outputTail: summary.outputTail,
  });
}

function isZeroExecution(summary) {
  if (summary.testModules.length !== 0) return false;
  return summary.failedTests === 0 && summary.unhandledErrors === 0 && summary.exitCode === 0;
}

async function handleRun(msg) {
  if (!vitest) return failReply(msg.id, 'error', 'Vitest not initialized');
  const t0 = performance.now();
  resetVitestBeforeRun(vitest, workerCwd, msg.mutatedFileRel || null, msg.mutatedFileAbs || null);
  try {
    const res = await vitest.runTestSpecifications(specs, false);
    const seconds = (performance.now() - t0) / 1000;
    const summary = summarizeRun(res, vitest);
    if (isZeroExecution(summary)) return failReply(msg.id, 'error', 'zero test modules executed');
    if (!summary.passed) promoteFailingSpec(specs, summary.testModules);
    sendRunResult(msg.id, seconds, summary, false);
  } catch (err) {
    const seconds = (performance.now() - t0) / 1000;
    sendRunResult(
      msg.id,
      seconds,
      { passed: false, failedTests: 0, totalTests: 0, unhandledErrors: 1, outputTail: errorText(err) },
      true,
    );
  }
}

async function dispatchMessage(msg) {
  switch (msg.op) {
    case 'init':
      return handleInit(msg);
    case 'widen':
      return handleWiden(msg);
    case 'run':
      return handleRun(msg);
    case 'close':
      send({ v: 1, id: msg.id, ok: true, kind: 'closed' });
      return shutdown(0);
    default: {
      const id = msg.id ?? -1;
      send({ v: 1, id, ok: false, kind: 'error', error: `unknown op: ${msg.op}` });
    }
  }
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
};
