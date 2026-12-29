// Writes what arrives to disk, away from the page, so big files do not fill the memory.
let dir, file, at = 0, total = 0, parts;

async function open(name, as) {
  at = 0;
  try {
    dir ??= await (await navigator.storage.getDirectory()).getDirectoryHandle(name, { create: true });
    const entry = await dir.getFileHandle(as, { create: true });
    file = { entry, out: await entry.createSyncAccessHandle() };
  } catch {
    // Private windows can have no storage. Then it stays in memory.
    file = null;
    parts = [];
  }
}

async function handle(m) {
  if (m instanceof ArrayBuffer) {
    if (file) {
      const bytes = new Uint8Array(m);
      for (let done = 0; done < bytes.length;) {
        const n = file.out.write(bytes.subarray(done), { at });
        if (!n) throw new Error("full");
        done += n;
        at += n;
      }
    } else parts.push(m);
    total += m.byteLength;
    postMessage({ wrote: total });
  } else if (m.open) await open(m.open, m.as);
  else if (m.close) {
    file?.out.close();
    postMessage({ file: file ? await file.entry.getFile() : new Blob(parts) });
    file = parts = null;
  }
}

let last = Promise.resolve();
onmessage = (e) => {
  last = last.then(() => handle(e.data)).catch((error) => {
    try { file?.out.close(); } catch { /* It was not open. */ }
    file = null;
    parts = [];
    postMessage({ error: error.name === "QuotaExceededError" || error.message === "full" ? "full" : "failed" });
  });
};
