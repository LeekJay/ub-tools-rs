import fs from 'node:fs';
import path from 'node:path';

export const VIRTUAL_STATE_GUARD_BASENAME = '__mutator_state_guard__.mjs';

export function toPosix(value) {
  return String(value).replace(/\\/g, '/');
}

export function stripQuery(id) {
  const idx = String(id).indexOf('?');
  return idx === -1 ? String(id) : String(id).slice(0, idx);
}

export function normalizeCmpPath(p) {
  const posix = toPosix(stripQuery(p));
  return process.platform === 'win32' ? posix.toLowerCase() : posix;
}

// ---------------------------------------------------------------------------
// Generic state reset guard (serialized verbatim into the virtual setupFile
// AND exported directly for Node.js unit testing — single source of truth).
// ---------------------------------------------------------------------------

export function isInternalGuardKey(key) {
  return typeof key === 'string'
    && (key.startsWith('__vitest') || key.startsWith('__VITEST') || key.startsWith('__MUTATOR'));
}

export function snapshotWindowDescriptors(win) {
  const winDesc = new Map();
  if (!win || typeof win !== 'object') return winDesc;
  for (const k of Reflect.ownKeys(win)) {
    if (isInternalGuardKey(k)) continue;
    const desc = Object.getOwnPropertyDescriptor(win, k);
    if (desc) winDesc.set(k, desc);
  }
  return winDesc;
}

export function readOptionalHtml(el) {
  return el && typeof el.innerHTML === 'string' ? el.innerHTML : null;
}

export function snapshotInitialState(rt) {
  const doc = rt.document;
  return {
    globalKeys: new Set(Object.keys(rt)),
    windowDescriptors: snapshotWindowDescriptors(rt.window),
    bodyHtml: readOptionalHtml(doc && doc.body),
    headHtml: readOptionalHtml(doc && doc.head),
  };
}

export function normalizeEvalId(id) {
  return String(id).replace(/\\/g, '/').replace(/^\/@fs\//, '').toLowerCase();
}

export function isVendorModuleId(id) {
  const s = String(id).replace(/\\/g, '/');
  return s.includes('/node_modules/') || s.includes('/vitest/dist/') || s.includes('/@vitest/');
}

export function buildNormalizedModuleMap(idToModuleMap) {
  const byNorm = new Map();
  for (const [id, mod] of idToModuleMap.entries()) {
    if (mod) byNorm.set(normalizeEvalId(id), [id, mod]);
  }
  return byNorm;
}

export function seedMockQueue(idToModuleMap, byNorm, enqueue) {
  for (const [id, mod] of idToModuleMap.entries()) {
    const isMocked = id.startsWith('mock:') || (mod && mod.mockedExports !== undefined);
    if (!isMocked) continue;
    enqueue(id, mod);
    if (id.startsWith('mock:')) {
      const realHit = byNorm.get(normalizeEvalId(id.slice(5)));
      if (realHit) enqueue(realHit[0], realHit[1]);
    }
  }
}

export function resolveEvalHit(idToModuleMap, byNorm, impId) {
  return idToModuleMap.has(impId)
    ? [impId, idToModuleMap.get(impId)]
    : byNorm.get(normalizeEvalId(impId));
}

export function invalidateModuleImporters(em, byNorm, cur, seen, enqueue) {
  if (!cur || !cur.importers) return;
  for (const impId of cur.importers) {
    const hit = resolveEvalHit(em.idToModuleMap, byNorm, impId);
    if (!hit || seen.has(hit[0]) || isVendorModuleId(hit[0])) continue;
    em.invalidateModule(hit[1]);
    enqueue(hit[0], hit[1]);
  }
}

export function invalidateMockTarget(em, id, mod) {
  if (mod && !id.startsWith('mock:') && !isVendorModuleId(id)) {
    em.invalidateModule(mod);
  }
}

export function invalidateMockImporters(ws) {
  const em = ws && ws.evaluatedModules;
  if (!em || !(em.idToModuleMap instanceof Map) || typeof em.invalidateModule !== 'function') return;
  const byNorm = buildNormalizedModuleMap(em.idToModuleMap);
  const queue = [];
  const seen = new Set();
  const enqueue = (id, mod) => {
    if (!mod || seen.has(id)) return;
    seen.add(id);
    queue.push(mod);
  };
  seedMockQueue(em.idToModuleMap, byNorm, (id, mod) => {
    invalidateMockTarget(em, id, mod);
    enqueue(id, mod);
  });
  while (queue.length > 0) {
    invalidateModuleImporters(em, byNorm, queue.pop(), seen, enqueue);
  }
}

export function clearStorageInstance(store) {
  if (!store || typeof store.clear !== 'function') return 0;
  const count = typeof store.length === 'number' && store.length > 0 ? store.length : 0;
  store.clear();
  return count;
}

export function resetDomElement(el, initialHtml) {
  if (!el) return 0;
  if (Array.isArray(el.childNodes)) {
    const count = el.childNodes.length;
    el.childNodes.length = 0;
    return count;
  }
  if (typeof el.innerHTML === 'string' && initialHtml !== null && el.innerHTML !== initialHtml) {
    el.innerHTML = initialHtml;
    return 1;
  }
  return 0;
}

export function resetStorageAndDom(rt, snap) {
  let cleaned = clearStorageInstance(rt.localStorage) + clearStorageInstance(rt.sessionStorage);
  if (rt.window && typeof rt.window === 'object') {
    if (rt.window.localStorage !== rt.localStorage) cleaned += clearStorageInstance(rt.window.localStorage);
    if (rt.window.sessionStorage !== rt.sessionStorage) cleaned += clearStorageInstance(rt.window.sessionStorage);
  }
  const doc = rt.document;
  if (!doc) return cleaned;
  cleaned += resetDomElement(doc.body, snap.bodyHtml);
  cleaned += resetDomElement(doc.documentElement, null);
  cleaned += resetDomElement(doc.head, snap.headHtml);
  return cleaned;
}

export function deleteAddedWindowKeys(rt, snap) {
  let cleaned = 0;
  for (const k of Reflect.ownKeys(rt.window)) {
    if (isInternalGuardKey(k) || snap.windowDescriptors.has(k)) continue;
    try {
      if (Reflect.deleteProperty(rt.window, k)) cleaned += 1;
      else rt.__MUTATOR_DIRTY__ = true;
    } catch {
      rt.__MUTATOR_DIRTY__ = true;
    }
  }
  return cleaned;
}

export function descriptorsEqual(cur, desc) {
  return Boolean(cur) && cur.value === desc.value && cur.get === desc.get && cur.set === desc.set;
}

export function restoreWindowDescriptor(rt, key, desc) {
  try {
    const cur = Object.getOwnPropertyDescriptor(rt.window, key);
    if (desc.configurable) {
      if (descriptorsEqual(cur, desc)) return 0;
      Object.defineProperty(rt.window, key, desc);
      return 1;
    }
    if (desc.writable && 'value' in desc && rt.window[key] !== desc.value) {
      rt.window[key] = desc.value;
      return 1;
    }
  } catch {
    rt.__MUTATOR_DIRTY__ = true;
  }
  return 0;
}

export function resetWindowState(rt, snap) {
  const winProp = Object.getOwnPropertyDescriptor(rt, 'window');
  if (winProp && typeof winProp.set === 'function') {
    const prevKeys = rt.window && typeof rt.window === 'object' ? Reflect.ownKeys(rt.window) : [];
    const cleaned = prevKeys.filter((k) => !snap.windowDescriptors.has(k)).length;
    rt.window = {};
    return cleaned;
  }
  if (!rt.window || typeof rt.window !== 'object') return 0;
  let cleaned = deleteAddedWindowKeys(rt, snap);
  for (const [k, desc] of snap.windowDescriptors.entries()) {
    cleaned += restoreWindowDescriptor(rt, k, desc);
  }
  return cleaned;
}

export function cleanLeakedGlobals(rt, snap) {
  let cleaned = 0;
  for (const k of Object.keys(rt)) {
    if (snap.globalKeys.has(k) || isInternalGuardKey(k)) continue;
    try {
      if (Reflect.deleteProperty(rt, k)) cleaned += 1;
      else rt.__MUTATOR_DIRTY__ = true;
    } catch {
      rt.__MUTATOR_DIRTY__ = true;
    }
  }
  return cleaned;
}

function readActiveId(pc, current) {
  if (pc && pc.__mutator_active__ !== undefined) return pc.__mutator_active__;
  return current === undefined ? 0 : current;
}

function toActiveIdSet(rawIds) {
  if (Array.isArray(rawIds)) return rawIds.length > 0 ? new Set(rawIds) : undefined;
  if (rawIds instanceof Set) return rawIds.size > 0 ? rawIds : undefined;
  if (rawIds && typeof rawIds === 'object') {
    return Object.keys(rawIds).length > 0 ? rawIds : undefined;
  }
  return undefined;
}

function syncProbingHooks(rt, pc) {
  if (!pc || pc.__mutator_probing__ !== true) {
    rt.__MUTATOR_HIT__ = undefined;
    rt.__MUTATOR_INFECT__ = undefined;
  }
}

function syncBailConfig(ws, pc) {
  if (ws && ws.config && pc && pc.__mutator_disable_bail__ !== undefined) {
    ws.config.bail = pc.__mutator_disable_bail__ ? 0 : 1;
  }
}

export function syncActiveMutantGlobal(rt) {
  const ws = rt.__vitest_worker__;
  const pc = ws && ws.providedContext;
  rt.__MUTATOR_ACTIVE__ = readActiveId(pc, rt.__MUTATOR_ACTIVE__);
  rt.__MUTATOR_ACTIVE_SET__ = toActiveIdSet(pc ? pc.__mutator_active_ids__ : undefined);
  syncBailConfig(ws, pc);
  syncProbingHooks(rt, pc);
}

export function runStateGuardStep(rt) {
  syncActiveMutantGlobal(rt);
  if (!rt.__MUTATOR_STATE_SNAP__) {
    rt.__MUTATOR_STATE_SNAP__ = snapshotInitialState(rt);
    rt.__MUTATOR_CLEANED__ = 0;
    rt.__MUTATOR_DIRTY__ = false;
    return;
  }
  const snap = rt.__MUTATOR_STATE_SNAP__;
  let cleaned = 0;
  try {
    invalidateMockImporters(rt.__vitest_worker__);
    cleaned += resetStorageAndDom(rt, snap);
    cleaned += resetWindowState(rt, snap);
    cleaned += cleanLeakedGlobals(rt, snap);
  } catch {
    rt.__MUTATOR_DIRTY__ = true;
  }
  rt.__MUTATOR_CLEANED__ = cleaned;
}

const STATE_GUARD_SERIALIZED = [
  isInternalGuardKey,
  snapshotWindowDescriptors,
  readOptionalHtml,
  snapshotInitialState,
  normalizeEvalId,
  isVendorModuleId,
  buildNormalizedModuleMap,
  seedMockQueue,
  resolveEvalHit,
  invalidateModuleImporters,
  invalidateMockTarget,
  invalidateMockImporters,
  clearStorageInstance,
  resetDomElement,
  resetStorageAndDom,
  deleteAddedWindowKeys,
  descriptorsEqual,
  restoreWindowDescriptor,
  resetWindowState,
  cleanLeakedGlobals,
  readActiveId,
  toActiveIdSet,
  syncProbingHooks,
  syncBailConfig,
  syncActiveMutantGlobal,
  runStateGuardStep,
];

export const STATE_GUARD_SETUP_SOURCE =
  `${STATE_GUARD_SERIALIZED.map((fn) => fn.toString()).join('\n')}\nrunStateGuardStep(globalThis);\n`;

// ---------------------------------------------------------------------------
// Inline project pruning (zero external deps, preserves safety on fallback).
// ---------------------------------------------------------------------------

function expandBraces(pattern) {
  const match = pattern.match(/\{([^{}]+)\}/);
  if (!match) return [pattern];
  const prefix = pattern.slice(0, match.index);
  const suffix = pattern.slice(match.index + match[0].length);
  const results = [];
  for (const alt of match[1].split(',')) {
    for (const expanded of expandBraces(prefix + alt + suffix)) {
      results.push(expanded);
    }
  }
  return results;
}

function globTokenAt(src, i) {
  const ch = src[i];
  if (ch === '*') {
    if (src[i + 1] !== '*') return ['[^/]*', i + 1];
    return src[i + 2] === '/' ? ['(?:.*/)?', i + 3] : ['.*', i + 2];
  }
  if (ch === '?') return ['[^/]', i + 1];
  if (ch === '[') {
    const close = src.indexOf(']', i + 1);
    return close !== -1 ? [src.slice(i, close + 1), close + 1] : ['\\[', i + 1];
  }
  return ['\\^$.|+()'.includes(ch) ? `\\${ch}` : ch, i + 1];
}

function singleGlobToRegExp(glob) {
  const src = toPosix(glob).replace(/^\.\//, '');
  let re = '^';
  let i = 0;
  while (i < src.length) {
    const [part, next] = globTokenAt(src, i);
    re += part;
    i = next;
  }
  return new RegExp(`${re}$`, process.platform === 'win32' ? 'i' : '');
}

export function matchesAnyGlob(relPath, patterns) {
  if (!Array.isArray(patterns) || patterns.length === 0) return false;
  const target = toPosix(relPath).replace(/^\.\//, '');
  for (const pat of patterns) {
    if (typeof pat !== 'string') continue;
    for (const expanded of expandBraces(pat)) {
      if (singleGlobToRegExp(expanded).test(target)) return true;
    }
  }
  return false;
}

function normalizeFilterForGlob(filter, rootDir) {
  const posix = toPosix(filter);
  const rootPosix = toPosix(rootDir || '');
  if (rootPosix && path.isAbsolute(filter)) {
    const rel = path.posix.relative(rootPosix, posix);
    if (rel && !rel.startsWith('..')) return rel;
  }
  return posix.replace(/^\.\//, '');
}

function projectMatchesFilters(proj, normalizedFilters) {
  const t = proj.test || {};
  const inc = Array.isArray(t.include) ? t.include : null;
  const exc = Array.isArray(t.exclude) ? t.exclude : [];
  return normalizedFilters.some((f) => (inc ? matchesAnyGlob(f, inc) : true) && !matchesAnyGlob(f, exc));
}

function isConcreteFilterPath(filter) {
  return typeof filter === 'string' && filter.length > 0 && (filter.includes('/') || /\.[cm]?[jt]sx?$/.test(filter));
}

function isObjectProjectList(projects) {
  return Array.isArray(projects) && projects.length > 1
    && projects.every((p) => p && typeof p === 'object' && !Array.isArray(p));
}

function canPruneProjects(projects, filters) {
  return isObjectProjectList(projects)
    && Array.isArray(filters)
    && filters.length > 0
    && filters.every(isConcreteFilterPath);
}

export function pruneInlineProjects(projects, filters, rootDir) {
  const count = Array.isArray(projects) ? projects.length : 0;
  if (!canPruneProjects(projects, filters)) return { projects, originalCount: count, prunedCount: count };
  const normalizedFilters = filters.map((f) => normalizeFilterForGlob(f, rootDir));
  const matched = projects.filter((proj) => projectMatchesFilters(proj, normalizedFilters));
  if (matched.length === 0) return { projects, originalCount: count, prunedCount: count };
  return { projects: matched, originalCount: count, prunedCount: matched.length };
}

// ---------------------------------------------------------------------------
// Persistent ThreadsPoolWorker wrapper for isolate: false reuse across mutants.
// ---------------------------------------------------------------------------

function createPoolController() {
  const ctrl = {
    slot: null,
    keepAlive: true,
    forceShutdown: false,
    spawnCount: 0,
    reuseCount: 0,
    async terminateSlot() {
      const slot = ctrl.slot;
      ctrl.slot = null;
      if (!slot) return;
      slot.dead = true;
      if (!slot.inner || !slot.inner._thread) return;
      try {
        await slot.inner.stop();
      } catch (err) {
        slot.lastStopError = err;
      }
    },
    async recycle() {
      await ctrl.terminateSlot();
    },
    async shutdown() {
      ctrl.forceShutdown = true;
      ctrl.keepAlive = false;
      await ctrl.terminateSlot();
    },
  };
  return ctrl;
}

function buildPoolEnvKey(options) {
  return JSON.stringify({
    project: options.project?.name || '',
    env: options.environment?.name || '',
    execArgv: options.execArgv || [],
  });
}

function emitPoolEvent(listeners, event, payload, slot) {
  for (const cb of Array.from(listeners[event])) {
    try {
      cb(payload);
    } catch (err) {
      if (slot) slot.lastListenerError = err;
    }
  }
}

function detachInnerListeners(slot, handlers, listeners) {
  if (slot && slot.inner && slot.inner._thread && typeof slot.inner.off === 'function') {
    for (const [event, fn] of Object.entries(handlers)) {
      try {
        slot.inner.off(event, fn);
      } catch (err) {
        slot.lastDetachError = err;
      }
    }
  }
  listeners.message.clear();
  listeners.error.clear();
  listeners.exit.clear();
}

async function acquirePoolSlot(ctrl, ThreadsPoolWorkerClass, options, envKey) {
  const reusable = ctrl.slot && !ctrl.slot.dead && ctrl.slot.envKey === envKey && ctrl.slot.inner._thread;
  if (reusable) {
    ctrl.reuseCount += 1;
    return ctrl.slot;
  }
  await ctrl.terminateSlot();
  const inner = new ThreadsPoolWorkerClass(options);
  await inner.start();
  const slot = { inner, envKey, started: false, dead: false };
  ctrl.slot = slot;
  ctrl.spawnCount += 1;
  return slot;
}

function tryHandleVirtualPoolControl(ctrl, slot, listeners, message) {
  if (!message || message.__vitest_worker_request__ !== true) return false;
  if (message.type === 'start' && slot.started) {
    queueMicrotask(() => emitPoolEvent(listeners, 'message', { type: 'started', __vitest_worker_response__: true }, slot));
    return true;
  }
  if (message.type === 'stop' && ctrl.keepAlive && !ctrl.forceShutdown) {
    queueMicrotask(() => emitPoolEvent(listeners, 'message', { type: 'stopped', __vitest_worker_response__: true }, slot));
    return true;
  }
  return false;
}

function forwardPoolMessage(ctrl, slot, listeners, message) {
  if (!slot || slot.dead) return;
  if (!tryHandleVirtualPoolControl(ctrl, slot, listeners, message)) {
    slot.inner.send(message);
  }
}

function createPoolHandlers(getSlot, listeners) {
  return {
    message(msg) {
      const slot = getSlot();
      if (msg && msg.__vitest_worker_response__ && msg.type === 'started' && slot) slot.started = true;
      emitPoolEvent(listeners, 'message', msg, slot);
    },
    error(err) {
      const slot = getSlot();
      if (slot) slot.dead = true;
      emitPoolEvent(listeners, 'error', err, slot);
    },
    exit(code) {
      const slot = getSlot();
      if (slot) slot.dead = true;
      emitPoolEvent(listeners, 'exit', code, slot);
    },
  };
}

function buildPoolLease(ctrl, ThreadsPoolWorkerClass, options) {
  const envKey = buildPoolEnvKey(options);
  const listeners = { message: new Set(), error: new Set(), exit: new Set() };
  let boundSlot = null;
  const handlers = createPoolHandlers(() => boundSlot, listeners);

  return {
    name: 'mutator-persistent-threads',
    canReuse() {
      return true;
    },
    async start() {
      boundSlot = await acquirePoolSlot(ctrl, ThreadsPoolWorkerClass, options, envKey);
      for (const [ev, fn] of Object.entries(handlers)) boundSlot.inner.on(ev, fn);
    },
    on(event, cb) {
      if (listeners[event]) listeners[event].add(cb);
    },
    off(event, cb) {
      if (listeners[event]) listeners[event].delete(cb);
    },
    send(message) {
      forwardPoolMessage(ctrl, boundSlot, listeners, message);
    },
    async stop() {
      detachInnerListeners(boundSlot, handlers, listeners);
      if (!ctrl.keepAlive || ctrl.forceShutdown || !boundSlot || boundSlot.dead) {
        await ctrl.terminateSlot();
      }
    },
    deserialize(data) {
      return data;
    },
  };
}

export function createPersistentThreadsPool(ThreadsPoolWorkerClass) {
  const ctrl = createPoolController();
  const poolRunner = {
    name: 'mutator-persistent-threads',
    createPoolWorker(options) {
      return buildPoolLease(ctrl, ThreadsPoolWorkerClass, options);
    },
  };
  return { ctrl, poolRunner };
}

// ---------------------------------------------------------------------------
// Multi-file in-memory transform map & Vite plugin factory.
// ---------------------------------------------------------------------------

function safeRealpath(targetAbs) {
  if (!fs.existsSync(targetAbs)) return null;
  try {
    return fs.realpathSync(targetAbs);
  } catch (err) {
    return err ? null : null;
  }
}

function collectFileKeys(cwd, targetRel, targetAbs) {
  const keys = new Set();
  if (targetRel) {
    keys.add(normalizeCmpPath(path.resolve(cwd, targetRel)));
    keys.add(normalizeCmpPath(path.posix.join(toPosix(cwd), toPosix(targetRel))));
  }
  if (targetAbs) {
    keys.add(normalizeCmpPath(targetAbs));
    const real = safeRealpath(targetAbs);
    if (real) keys.add(normalizeCmpPath(real));
  }
  return keys;
}

function normalizeInitFiles(cfg) {
  if (Array.isArray(cfg.files) && cfg.files.length > 0) return cfg.files;
  if (typeof cfg.schemataSource === 'string') {
    return [{
      targetFileRel: cfg.targetFileRel || null,
      targetFileAbs: cfg.targetFileAbs || null,
      schemataSource: cfg.schemataSource,
    }];
  }
  return [];
}

function populateFileMap(files, cwd) {
  const filesByCmp = new Map();
  const entries = [];
  for (const raw of files) {
    if (!raw || typeof raw.schemataSource !== 'string') continue;
    const entry = {
      targetFileRel: raw.targetFileRel || null,
      targetFileAbs: raw.targetFileAbs || null,
      schemataSource: raw.schemataSource,
      fallbackSource: null,
    };
    entries.push(entry);
    for (const key of collectFileKeys(cwd, entry.targetFileRel, entry.targetFileAbs)) {
      filesByCmp.set(key, entry);
    }
  }
  return { filesByCmp, entries };
}

export function createSchemataState(schemataCfg, cwd, persistentPoolEnabled) {
  const guardPath = schemataCfg.isolate === false
    ? toPosix(path.resolve(cwd, VIRTUAL_STATE_GUARD_BASENAME))
    : null;
  const { filesByCmp, entries } = populateFileMap(normalizeInitFiles(schemataCfg), cwd);
  return {
    filesByCmp,
    entries,
    fallbackEntry: null,
    stateGuardVirtualId: guardPath,
    stateGuardCmp: guardPath ? normalizeCmpPath(guardPath) : null,
    originalProjectsCount: 0,
    prunedProjectsCount: 0,
    transformCount: 0,
    persistentPoolEnabled: Boolean(persistentPoolEnabled),
  };
}

export function replaceSchemataFiles(state, files, cwd) {
  const prevEntries = state.entries;
  const { filesByCmp, entries } = populateFileMap(files || [], cwd);
  state.filesByCmp = filesByCmp;
  state.entries = entries;
  state.fallbackEntry = null;
  return prevEntries;
}

function appendUnique(list, value) {
  if (Array.isArray(list) && !list.includes(value)) list.push(value);
}

function disableProjectsIsolation(projects) {
  if (!Array.isArray(projects)) return;
  for (const p of projects) {
    if (p && typeof p === 'object' && p.test) p.test.isolate = false;
  }
}

function appendSetupFileList(raw, guardId) {
  const existing = Array.isArray(raw) ? raw : raw ? [raw] : [];
  return existing.includes(guardId) ? existing : [...existing, guardId];
}

function applyUserConfigIsolation(userConfig, stateGuardVirtualId) {
  userConfig.test.isolate = false;
  disableProjectsIsolation(userConfig.test.projects);
  if (stateGuardVirtualId) {
    userConfig.test.setupFiles = appendSetupFileList(userConfig.test.setupFiles, stateGuardVirtualId);
  }
}

function isVirtualStateGuardId(state, id) {
  if (!state.stateGuardCmp || typeof id !== 'string') return false;
  const cmp = normalizeCmpPath(id);
  return cmp === state.stateGuardCmp
    || cmp === VIRTUAL_STATE_GUARD_BASENAME
    || cmp.endsWith(`/${VIRTUAL_STATE_GUARD_BASENAME}`);
}

function applyConfigPreHook(userConfig, msg, cfg, state, hasExplicitProject) {
  if (!userConfig.test) return;
  if (cfg.pruneProjects !== false && !hasExplicitProject) {
    const pruned = pruneInlineProjects(
      userConfig.test.projects,
      msg.filters || [],
      userConfig.root || msg.cwd || process.cwd(),
    );
    state.originalProjectsCount = pruned.originalCount;
    state.prunedProjectsCount = pruned.prunedCount;
    userConfig.test.projects = pruned.projects;
  }
  if (cfg.isolate === false) {
    applyUserConfigIsolation(userConfig, state.stateGuardVirtualId);
  }
}

function shouldBypassFsCache(state, id) {
  const cmp = normalizeCmpPath(id);
  return state.filesByCmp.has(cmp) || (Boolean(state.stateGuardCmp) && cmp === state.stateGuardCmp);
}

function buildSchemataConfigPlugin(msg, cfg, state) {
  const hasExplicitProject = Array.isArray(msg.cliOptions?.project) && msg.cliOptions.project.length > 0;
  return {
    name: 'mutator:schemata-config',
    enforce: 'pre',
    api: { vitest: { ignoreFsModuleCache: true } },
    config: {
      order: 'pre',
      handler(userConfig) {
        applyConfigPreHook(userConfig, msg, cfg, state, hasExplicitProject);
      },
    },
    configureVitest({ defineCacheKeyGenerator }) {
      if (typeof defineCacheKeyGenerator !== 'function') return;
      defineCacheKeyGenerator(({ id }) => (shouldBypassFsCache(state, id) ? false : undefined));
    },
  };
}

function buildSchemataTransformPlugin(state) {
  return {
    name: 'mutator:in-memory-schemata',
    enforce: 'pre',
    api: { vitest: { ignoreFsModuleCache: true } },
    resolveId(id) {
      return isVirtualStateGuardId(state, id) ? state.stateGuardVirtualId : null;
    },
    load(id) {
      return isVirtualStateGuardId(state, id) ? STATE_GUARD_SETUP_SOURCE : null;
    },
    transform(_code, id) {
      if (typeof id !== 'string' || id.includes('?')) return null;
      const entry = state.filesByCmp.get(normalizeCmpPath(id));
      if (!entry) return null;
      const code = entry.fallbackSource !== null ? entry.fallbackSource : entry.schemataSource;
      if (typeof code !== 'string') return null;
      state.transformCount += 1;
      return { code, map: null };
    },
  };
}

export function createSchemataPlugins(msg, state) {
  if (!msg.schemata) return [];
  return [
    buildSchemataConfigPlugin(msg, msg.schemata, state),
    buildSchemataTransformPlugin(state),
  ];
}

function applyPoolToTarget(target, customPoolRunner) {
  if (!target) return;
  target.pool = customPoolRunner.name;
  target.poolRunner = customPoolRunner;
}

function applyProjectSetupGuard(project, guardId) {
  if (!project) return;
  if (project.config) appendUnique(project.config.setupFiles, guardId);
  if (project.serializedConfig) appendUnique(project.serializedConfig.setupFiles, guardId);
}

function applyPoolToProjects(projects, customPoolRunner) {
  for (const project of projects) {
    applyPoolToTarget(project && project.config, customPoolRunner);
    if (project && project.serializedConfig) project.serializedConfig.pool = customPoolRunner.name;
  }
}

export function applySchemataPostInit(instance, state, customPoolRunner) {
  const projects = instance.projects || [];
  if (customPoolRunner) {
    applyPoolToTarget(instance.config, customPoolRunner);
    applyPoolToProjects(projects, customPoolRunner);
  }
  if (state && state.stateGuardVirtualId) {
    for (const project of projects) applyProjectSetupGuard(project, state.stateGuardVirtualId);
  }
}

function normalizeActiveIds(activeIds) {
  if (!Array.isArray(activeIds)) return [];
  return activeIds.filter((n) => typeof n === 'number' && n > 0);
}

function normalizeProvideTarget(activeId) {
  if (Array.isArray(activeId)) {
    return { value: 0, ids: normalizeActiveIds(activeId), disableBail: false };
  }
  if (activeId && typeof activeId === 'object') {
    const ids = normalizeActiveIds(activeId.ids);
    const value = ids.length > 0 ? 0 : (typeof activeId.id === 'number' ? activeId.id : 0);
    return { value, ids, disableBail: activeId.disableBail === true };
  }
  return { value: typeof activeId === 'number' ? activeId : 0, ids: [], disableBail: false };
}

function provideOnTarget(target, value, ids, isProbing, disableBail) {
  if (!target || typeof target.provide !== 'function') return;
  target.provide('__mutator_active__', value);
  target.provide('__mutator_active_ids__', ids);
  target.provide('__mutator_probing__', isProbing);
  target.provide('__mutator_disable_bail__', Boolean(disableBail));
}

function provideMutantState(vitestInstance, value, ids, probing, disableBail = false) {
  const isProbing = Boolean(probing);
  const noBail = Boolean(disableBail);
  globalThis.__MUTATOR_ACTIVE__ = value;
  globalThis.__MUTATOR_ACTIVE_SET__ = ids.length > 0 ? new Set(ids) : undefined;
  provideOnTarget(vitestInstance, value, ids, isProbing, noBail);
  for (const project of vitestInstance.projects || []) {
    provideOnTarget(project, value, ids, isProbing, noBail);
  }
}

export function provideActiveMutant(vitestInstance, activeId, probing = false) {
  const { value, ids, disableBail } = normalizeProvideTarget(activeId);
  provideMutantState(vitestInstance, value, ids, probing, disableBail);
}

function resolveFallbackEntry(state, msg, cwd) {
  if (msg.fallbackFileAbs) {
    const hit = state.filesByCmp.get(normalizeCmpPath(msg.fallbackFileAbs));
    if (hit) return hit;
  }
  if (msg.fallbackFileRel) {
    const hit = state.filesByCmp.get(normalizeCmpPath(path.resolve(cwd, msg.fallbackFileRel)));
    if (hit) return hit;
  }
  return state.entries[0] || null;
}

function transitionFallbackEntries(state, msg, cwd, hasFallback) {
  const invalidated = [];
  if (state.fallbackEntry) {
    state.fallbackEntry.fallbackSource = null;
    invalidated.push(state.fallbackEntry);
    state.fallbackEntry = null;
  }
  if (!hasFallback) return invalidated;
  const target = resolveFallbackEntry(state, msg, cwd);
  if (target) {
    target.fallbackSource = msg.fallbackSource;
    state.fallbackEntry = target;
    if (!invalidated.includes(target)) invalidated.push(target);
  }
  return invalidated;
}

function resolveRunActiveState(msg, hasFallback) {
  if (hasFallback) return { value: 0, ids: [] };
  const ids = normalizeActiveIds(msg.activeMutantIds);
  const value = ids.length > 0 ? 0 : (msg.activeMutantId ?? 0);
  return { value, ids };
}

export async function prepareSchemataRun({ vitest, state, poolCtrl, msg, cwd, resetFn, clearStateFn }) {
  const hasFallback = typeof msg.fallbackSource === 'string';
  const invalidated = transitionFallbackEntries(state, msg, cwd, hasFallback);
  const probing = Boolean(msg.probeSetupFile || msg.probing);
  const disableBail = msg.disableBail === true;
  const { value, ids } = resolveRunActiveState(msg, hasFallback);
  provideMutantState(vitest, value, ids, probing, disableBail);

  if (invalidated.length === 0) {
    clearStateFn(vitest.state);
    process.exitCode = 0;
    return hasFallback;
  }
  if (poolCtrl) await poolCtrl.recycle();
  for (const entry of invalidated) resetFn(vitest, cwd, entry.targetFileRel, entry.targetFileAbs);
  return hasFallback;
}
