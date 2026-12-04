// Local browser IndexedDB workspace store for conversations, cursor state, and preferences.
// Never sends data over the network and refuses execution outside secure contexts.
const DB = 'chat-web-workspace-v1';
const CHATS_STORE = 'conversations';
const KV_STORE = 'settings';
const MAX_CONVERSATION_BYTES = 16 * 1024 * 1024;
const MAX_CHATS = 500;
const validUuid = id => typeof id === 'string' && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(id);

function openDb() {
  if (!globalThis.isSecureContext || !globalThis.indexedDB) {
    return Promise.reject(Error('unsupported'));
  }
  return new Promise((resolve, reject) => {
    const req = indexedDB.open(DB, 1);
    let done = false;
    req.onupgradeneeded = () => {
      const db = req.result;
      if (!db.objectStoreNames.contains(CHATS_STORE)) db.createObjectStore(CHATS_STORE, { keyPath: 'id' });
      if (!db.objectStoreNames.contains(KV_STORE)) db.createObjectStore(KV_STORE);
    };
    req.onblocked = req.onerror = () => {
      if (!done) { done = true; reject(Error('unavailable')); }
    };
    req.onsuccess = () => {
      if (done) { req.result.close(); return; }
      done = true;
      req.result.onversionchange = () => req.result.close();
      resolve(req.result);
    };
  });
}

async function runTx(storeName, mode, fn) {
  const db = await openDb();
  try {
    return await new Promise((resolve, reject) => {
      const tx = db.transaction(storeName, mode);
      let out;
      tx.oncomplete = () => resolve(out);
      tx.onabort = tx.onerror = () => reject(Error('transaction failed'));
      try {
        fn(tx.objectStore(storeName), val => { out = val; }, tx);
      } catch (_) {
        tx.abort();
      }
    });
  } finally {
    db.close();
  }
}

export async function saveConversation(id, title, storageMode, leafId, conversationJson, updatedUnix) {
  if (!validUuid(id) || typeof conversationJson !== 'string' || conversationJson.length > MAX_CONVERSATION_BYTES) {
    throw Error('invalid conversation');
  }
  const safeTitle = typeof title === 'string' ? title.slice(0, 200) : 'Chat';
  const mode = typeof storageMode === 'string' ? storageMode : 'local';
  const leaf = validUuid(leafId) ? leafId : null;
  const ts = Number.isSafeInteger(updatedUnix) ? updatedUnix : Math.floor(Date.now() / 1000);
  await runTx(CHATS_STORE, 'readwrite', (store, _, tx) => {
    const countReq = store.count();
    countReq.onsuccess = () => {
      const getReq = store.get(id);
      getReq.onsuccess = () => {
        if (!getReq.result && countReq.result >= MAX_CHATS) {
          tx.abort();
          return;
        }
        store.put({
          id,
          title: safeTitle,
          storage: mode,
          leaf,
          updated_unix: ts,
          json: conversationJson,
        });
      };
    };
  });
}

export async function listConversations() {
  return await runTx(CHATS_STORE, 'readonly', (store, set) => {
    const req = store.getAll(undefined, MAX_CHATS);
    req.onsuccess = () => {
      const items = (req.result || [])
        .filter(item => item && validUuid(item.id))
        .map(item => ({
          id: item.id,
          title: typeof item.title === 'string' ? item.title : 'Chat',
          storage: typeof item.storage === 'string' ? item.storage : 'local',
          leaf: validUuid(item.leaf) ? item.leaf : null,
          updated_unix: Number.isSafeInteger(item.updated_unix) ? item.updated_unix : 0,
        }))
        .sort((a, b) => b.updated_unix - a.updated_unix);
      set(JSON.stringify(items));
    };
  });
}

export async function loadConversation(id) {
  if (!validUuid(id)) throw Error('invalid id');
  const rec = await runTx(CHATS_STORE, 'readonly', (store, set) => {
    const req = store.get(id);
    req.onsuccess = () => set(req.result || null);
  });
  if (!rec || typeof rec.json !== 'string') throw Error('not found');
  return JSON.stringify({
    id: rec.id,
    title: rec.title || 'Chat',
    storage: rec.storage || 'local',
    leaf: rec.leaf || null,
    updated_unix: rec.updated_unix || 0,
    json: rec.json,
  });
}

export async function deleteConversation(id) {
  if (!validUuid(id)) throw Error('invalid id');
  await runTx(CHATS_STORE, 'readwrite', store => { store.delete(id); });
}

export async function saveSetting(key, value) {
  if (typeof key !== 'string' || !key || key.length > 128 || typeof value !== 'string' || value.length > 2 * 1024 * 1024) {
    throw Error('invalid setting');
  }
  await runTx(KV_STORE, 'readwrite', store => { store.put(value, key); });
}

export async function loadAllSettings() {
  return await runTx(KV_STORE, 'readonly', (store, set) => {
    const result = {};
    const req = store.openCursor();
    req.onsuccess = event => {
      const cursor = event.target.result;
      if (cursor) {
        if (typeof cursor.key === 'string' && typeof cursor.value === 'string') {
          result[cursor.key] = cursor.value;
        }
        cursor.continue();
      } else {
        set(JSON.stringify(result));
      }
    };
  });
}
