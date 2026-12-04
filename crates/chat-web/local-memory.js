// Encrypted memory snapshots only; browsers may evict or clear this database.
const DB = 'chat-memory-snapshots-v1', STORE = 'snapshots', MAX_BYTES = 16 * 1024 * 1024 + 4096;
const valid = id => typeof id === 'string' && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(id);
function open() {
  if (!globalThis.isSecureContext || !globalThis.indexedDB) return Promise.reject(Error('unsupported'));
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(DB, 1); let done = false;
    request.onupgradeneeded = () => request.result.createObjectStore(STORE);
    request.onblocked = request.onerror = () => { if (!done) { done = true; reject(Error('unavailable')); } };
    request.onsuccess = () => { if (done) return request.result.close(); done = true; request.result.onversionchange = () => request.result.close(); resolve(request.result); };
  });
}
async function transact(mode, action) {
  const db = await open();
  try { return await new Promise((resolve, reject) => {
    const tx = db.transaction(STORE, mode); let result;
    tx.oncomplete = () => resolve(result); tx.onabort = tx.onerror = () => reject(Error('transaction failed'));
    try { action(tx.objectStore(STORE), value => { result = value; }, tx); } catch (_) { tx.abort(); }
  }); } finally { db.close(); }
}
export async function save(name, url) {
  const id = name.endsWith('.memory') ? name.slice(0, -7) : '';
  if (!valid(id) || !url.startsWith('blob:')) throw Error('invalid');
  const response = await fetch(url); if (!response.ok) throw Error('unavailable');
  const data = await response.blob(); if (!data.size || data.size > MAX_BYTES) throw Error('invalid');
  await transact('readwrite', (store, _, tx) => {
    const count = store.count(); count.onsuccess = () => { if (count.result >= 100) return tx.abort(); store.add(data, id); };
  });
}
export async function list() {
  return await transact('readonly', (store, set) => {
    const req = store.getAllKeys(undefined, 101); req.onsuccess = () => {
      if (req.result.length > 100 || req.result.some(id => !valid(id))) return;
      set(JSON.stringify(req.result));
    };
  });
}
export async function load(id) {
  if (!valid(id)) throw Error('invalid');
  const data = await transact('readonly', (store, set) => { const req = store.get(id); req.onsuccess = () => set(req.result); });
  if (!(data instanceof Blob) || !data.size || data.size > MAX_BYTES) throw Error('invalid');
  return new File([data], id + '.memory', {type:'application/octet-stream'});
}
export async function remove(id) {
  if (!valid(id)) throw Error('invalid');
  await transact('readwrite', store => store.delete(id));
}
