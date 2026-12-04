// Experimental browser-profile BYOK ledger with optional non-blocking USD limit
// and automatic Pricing::estimate_microusd settlement. No prompts, keys, or responses stored here.
const DB = 'chat-byok-ledger-v1';
const STORE = 'ledger';
const KEY = 'state';
const MAX_AMOUNT = 1_000_000_000_000;
const MAX_TOTAL = 5_000_000_000_000_000;
const MAX_ITEMS = 5000;
const leases = new Map();
const validId = id => typeof id === 'string' && /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(id);
const amount = value => Number.isSafeInteger(value) && value >= 0 && value <= MAX_AMOUNT;
const total = value => Number.isSafeInteger(value) && value >= 0 && value <= MAX_TOTAL;
const positive = value => amount(value) && value > 0;
const TOOL_TASKS = ['search', 'fetch', 'ocr', 'asr', 'tts', 'image', 'realtime'];
const taskValid = task => task === 'text' || task === 'summary' || TOOL_TASKS.includes(task);
const taskMaximum = (state, task) => TOOL_TASKS.includes(task) ? state.tools?.[task] : state[task];

function validate(state) {
  if (!state || state.version !== 1 || !(state.limit === null || amount(state.limit)) ||
      !total(state.spent) || !(state.text === null || positive(state.text)) ||
      !(state.summary === null || positive(state.summary)) || !Array.isArray(state.pending) ||
      !Array.isArray(state.settled) || state.pending.length + state.settled.length > MAX_ITEMS) throw new Error('invalid ledger');
  if (state.tools !== undefined && (!state.tools || typeof state.tools !== 'object' || Array.isArray(state.tools) || Object.entries(state.tools).some(([key,value]) => !TOOL_TASKS.includes(key) || !positive(value)))) throw new Error('invalid ledger');
  const ids = new Set();
  for (const p of state.pending) {
    if (!p || !validId(p.id) || !positive(p.maximum) || !taskValid(p.task) ||
        !Number.isSafeInteger(p.created) || p.created < 0 || ids.has(p.id)) throw new Error('invalid ledger');
    ids.add(p.id);
  }
  for (const p of state.settled) {
    if (!p || !validId(p.id) || !amount(p.actual) || ids.has(p.id)) throw new Error('invalid ledger');
    ids.add(p.id);
  }
  const reserved = state.pending.reduce((sum, p) => sum + p.maximum, 0);
  if (!total(reserved) || !total(state.spent + reserved) || state.spent !== state.settled.reduce((sum, p) => sum + p.actual, 0)) throw new Error('invalid ledger');
  return reserved;
}

function open() {
  if (!globalThis.isSecureContext || !globalThis.indexedDB || !navigator.locks) return Promise.reject(new Error('unsupported'));
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(DB, 1);
    let done = false;
    request.onupgradeneeded = event => {
      if (event.oldVersion !== 0 || request.result.objectStoreNames.contains(STORE)) { request.transaction.abort(); return; }
      request.result.createObjectStore(STORE).put({version:1, limit:null, spent:0, text:null, summary:null, pending:[], settled:[]}, KEY);
    };
    request.onblocked = () => { if (!done) { done = true; reject(new Error('database blocked')); } };
    request.onerror = () => { if (!done) { done = true; reject(new Error('database unavailable')); } };
    request.onsuccess = () => {
      if (done) { request.result.close(); return; }
      done = true;
      request.result.onversionchange = () => request.result.close();
      resolve(request.result);
    };
  });
}

async function transaction(mode, action) {
  const db = await open();
  try {
    return await new Promise((resolve, reject) => {
      const tx = db.transaction(STORE, mode);
      const store = tx.objectStore(STORE);
      const request = store.get(KEY);
      let output;
      request.onsuccess = () => {
        try {
          const state = request.result;
          validate(state);
          output = action(state);
          validate(state);
          if (mode === 'readwrite') store.put(state, KEY);
        } catch (_) { tx.abort(); }
      };
      tx.oncomplete = () => resolve(output);
      tx.onabort = tx.onerror = () => reject(new Error('ledger transaction failed'));
    });
  } finally { db.close(); }
}

export async function inspect() {
  return transaction('readonly', state => ({...state, reserved: validate(state)}));
}

// Configure an optional global limit (null disables hard spend limit).
export async function setLimit(limitOrNull) {
  if (!(limitOrNull === null || amount(limitOrNull))) throw new Error('invalid amount');
  return transaction('readwrite', state => { state.limit = limitOrNull; });
}

// Check optional global limit without reserving a blocking hold when limit is null.
export async function checkAllowed(estimatedMicrousd) {
  if (!amount(estimatedMicrousd)) throw new Error('invalid amount');
  return transaction('readonly', state => {
    const reserved = validate(state);
    if (state.limit !== null && (!total(state.spent + reserved + estimatedMicrousd) || state.spent + reserved + estimatedMicrousd > state.limit)) {
      throw new Error('budget limit exceeded');
    }
    return true;
  });
}

// Record and auto-settle a completed BYOK call calculated from TOML model pricing.
export async function recordSpend(id, task, actual) {
  if (!validId(id) || !taskValid(task) || !amount(actual)) throw new Error('invalid spend');
  return navigator.locks.request(`chat-byok-${id}`, {ifAvailable:true}, async lock => {
    if (!lock) throw new Error('request active');
    return transaction('readwrite', state => {
      const previous = state.settled.find(item => item.id === id);
      if (previous) { if (previous.actual !== actual) throw new Error('conflicting settlement'); return; }
      const pendingIndex = state.pending.findIndex(item => item.id === id);
      if (pendingIndex >= 0) state.pending.splice(pendingIndex, 1);
      if (state.settled.length + state.pending.length >= MAX_ITEMS) {
        // Retain recent aggregate spent while pruning oldest settled items if log saturates.
        const oldest = state.settled.shift();
        if (oldest) state.settled.push({ id: crypto.randomUUID(), actual: oldest.actual });
      }
      if (!total(state.spent + actual)) throw new Error('invalid settlement');
      state.spent += actual;
      state.settled.push({id, actual});
    });
  });
}

export async function configure(limit, text, summary) {
  if (!amount(limit) || !positive(text) || !positive(summary)) throw new Error('invalid amount');
  return transaction('readwrite', state => { state.limit = limit; state.text = text; state.summary = summary; });
}

export async function configureTool(task, maximum) {
  if (!TOOL_TASKS.includes(task) || !positive(maximum)) throw new Error('invalid tool policy');
  return transaction('readwrite', state => { state.tools ||= {}; state.tools[task] = maximum; });
}

export async function begin(id, task, expectedLimit, expectedMaximum) {
  if (!validId(id) || !taskValid(task) || !amount(expectedLimit) || !positive(expectedMaximum) || leases.has(id)) throw new Error('invalid reservation');
  if (!globalThis.isSecureContext || !navigator.locks) throw new Error('unsupported');
  const lease = {cancelled:false, release:null, done:null};
  leases.set(id, lease);
  return new Promise((resolve, reject) => {
    lease.done = navigator.locks.request(`chat-byok-${id}`, {ifAvailable:true}, async lock => {
      if (!lock || lease.cancelled) { leases.delete(id); reject(new Error('lease unavailable')); return; }
      try {
        await transaction('readwrite', state => {
          const reserved = validate(state);
          if (state.limit !== expectedLimit || taskMaximum(state, task) !== expectedMaximum ||
              state.pending.length + state.settled.length >= MAX_ITEMS ||
              state.pending.some(p => p.id === id) || state.settled.some(p => p.id === id) ||
              !total(state.spent + reserved + expectedMaximum) || state.spent + reserved + expectedMaximum > state.limit) throw new Error('reservation denied');
          state.pending.push({id, task, maximum:expectedMaximum, created:Date.now()});
        });
        if (lease.cancelled) { leases.delete(id); reject(new Error('cancelled')); return; }
        const held = new Promise(release => { lease.release = release; });
        resolve();
        await held;
        leases.delete(id);
      } catch (_) { leases.delete(id); reject(new Error('reservation failed')); }
    }).catch(() => { leases.delete(id); reject(new Error('lease unavailable')); });
  });
}

export async function end(id) {
  const lease = leases.get(id);
  if (!lease) return;
  lease.cancelled = true;
  if (lease.release) lease.release();
  await lease.done;
}

export async function settle(id, actual) {
  if (!validId(id) || !amount(actual) || !globalThis.isSecureContext || !navigator.locks) throw new Error('invalid settlement');
  return navigator.locks.request(`chat-byok-${id}`, {ifAvailable:true}, async lock => {
    if (!lock) throw new Error('request active');
    return transaction('readwrite', state => {
      const previous = state.settled.find(item => item.id === id);
      if (previous) { if (previous.actual !== actual) throw new Error('conflicting settlement'); return; }
      const index = state.pending.findIndex(item => item.id === id);
      if (index < 0 || !total(state.spent + actual)) throw new Error('invalid settlement');
      state.pending.splice(index, 1); state.spent += actual; state.settled.push({id, actual});
    });
  });
}
