// Run the same Rust/Wasm archive code as the application, away from the UI.
self.onmessage = async (event) => {
  const { operation, moduleUrl, wasmUrl, bytes, passphrase, id } = event.data;
  const input = new Uint8Array(bytes);
  try {
    if (new URL(moduleUrl).origin !== self.location.origin || new URL(wasmUrl).origin !== self.location.origin) throw new Error('origin');
    const module = await import(moduleUrl);
    await module.default({ module_or_path: wasmUrl });
    const result = operation === 'encrypt'
      ? module.worker_encrypt(input, passphrase)
      : operation === 'decrypt'
        ? module.worker_decrypt(input, passphrase, id)
        : operation === 'encrypt-memory'
          ? module.worker_encrypt_memory(input, passphrase)
          : operation === 'decrypt-memory'
            ? module.worker_decrypt_memory(input, passphrase, id)
        : (() => { throw new Error('operation'); })();
    input.fill(0);
    self.postMessage({ ok: true, bytes: result.buffer }, [result.buffer]);
  } catch (_) {
    input.fill(0);
    self.postMessage({ ok: false });
  } finally {
    input.fill(0);
  }
};
