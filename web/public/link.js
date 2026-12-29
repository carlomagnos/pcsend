// One paired device: the connection to it, and the files that go through.
const CHUNK = 64 * 1024;
const BLOCK = 1024 * 1024;
const BUFFER = 4 * BLOCK;
const AHEAD = 32 * BLOCK;
const MAX_FILES = 10_000;
const LOST_AFTER = 20_000;

/** Each open page keeps what arrived in its own folder, and removes those of pages that were closed. */
const folder = `pcsend-${crypto.randomUUID()}`;
let saved = 0;
export async function tidy() {
  if (!navigator.locks || !navigator.storage?.getDirectory) return;
  navigator.locks.request(folder, () => new Promise(() => {}));
  try {
    const root = await navigator.storage.getDirectory();
    for await (const name of root.keys()) {
      if (!name.startsWith("pcsend-") || name === folder) continue;
      await navigator.locks.request(name, { ifAvailable: true }, (lock) => lock && root.removeEntry(name, { recursive: true }));
    }
  } catch { /* Nothing was stored, or it is not allowed here. */ }
}

export class Link extends EventTarget {
  #pc; #channel; #signal; #first; #queue = Promise.resolve(); #timer; #closed = false;
  #sending; #getting; #worker; #wake = [];
  device;

  /** `signal` sends a message to the other device through the lobby. `first` makes the offer. */
  constructor(me, first, signal) {
    super();
    this.#signal = signal;
    this.#first = first;
    const pc = this.#pc = new RTCPeerConnection({ iceServers: [{ urls: "stun:stun.cloudflare.com:3478" }] });
    const channel = this.#channel = pc.createDataChannel("pcsend", { negotiated: true, id: 0 });
    channel.binaryType = "arraybuffer";
    channel.bufferedAmountLowThreshold = BUFFER / 2;
    channel.onopen = () => channel.send(JSON.stringify({ t: "me", ...me }));
    channel.onclose = () => this.close();
    channel.onbufferedamountlow = () => this.#go();
    channel.onmessage = (e) => { try { this.#message(e.data); } catch { this.close(); } };
    pc.onicecandidate = (e) => e.candidate && signal({ candidate: e.candidate });
    pc.onconnectionstatechange = () => this.#state(pc.connectionState);
    this.#timer = setTimeout(() => this.close(), LOST_AFTER);
    if (first) this.#offer();
  }

  get busy() { return !!(this.#sending || this.#getting); }

  async #offer(iceRestart = false) {
    try {
      await this.#pc.setLocalDescription(await this.#pc.createOffer({ iceRestart }));
      this.#signal({ description: this.#pc.localDescription });
    } catch { /* The timer closes it. */ }
  }

  /** A message of the other device that came through the lobby. */
  signal({ description, candidate }) {
    this.#queue = this.#queue.then(async () => {
      if (candidate) return this.#pc.addIceCandidate(candidate);
      if (!description) return;
      await this.#pc.setRemoteDescription(description);
      if (description.type === "offer") {
        await this.#pc.setLocalDescription();
        this.#signal({ description: this.#pc.localDescription });
      }
    }).catch(() => {});
  }

  #state(state) {
    if (state === "connected") {
      clearTimeout(this.#timer);
      this.#timer = undefined;
      if (this.device) this.#tell("back");
    } else if (state === "failed" || state === "disconnected") {
      if (!this.#timer) {
        this.#timer = setTimeout(() => this.close(), LOST_AFTER);
        this.#tell("away");
      }
      if (state === "failed" && this.#first) this.#offer(true);
    }
  }

  #tell(name, detail) { this.dispatchEvent(new CustomEvent(name, { detail })); }
  #go() { this.#wake.splice(0).forEach((f) => f()); }

  close() {
    if (this.#closed) return;
    this.#closed = true;
    clearTimeout(this.#timer);
    this.#channel.close();
    this.#pc.close();
    this.#worker?.terminate();
    this.#go();
    this.#tell("gone");
  }

  // ---- Sending
  async send(files) {
    if (this.busy || this.#channel.readyState !== "open") return;
    const s = this.#sending = { total: files.reduce((n, f) => n + f.size, 0), sent: 0, wrote: 0, stop: null };
    const chunk = Math.min(CHUNK, this.#pc.sctp?.maxMessageSize || CHUNK);
    this.#channel.send(JSON.stringify({ t: "files", list: files.map((f) => ({ name: f.name, size: f.size, type: f.type })) }));
    this.#tell("progress", { coming: false, done: 0, total: s.total });
    try {
      for (const file of files) {
        for (let at = 0; at < file.size; at += BLOCK) {
          const block = await file.slice(at, at + BLOCK).arrayBuffer();
          if (block.byteLength !== Math.min(BLOCK, file.size - at)) throw new Error("changed");
          for (let n = 0; n < block.byteLength; n += chunk) {
            // It waits for the network, and for the other device to save what it got.
            while (!s.stop && !this.#closed && (this.#channel.bufferedAmount > BUFFER || s.sent - s.wrote > AHEAD)) await new Promise((f) => this.#wake.push(f));
            if (this.#closed) return;
            if (s.stop) return this.#ended(s.stop, s);
            const part = new Uint8Array(block, n, Math.min(chunk, block.byteLength - n));
            this.#channel.send(part);
            s.sent += part.length;
          }
        }
      }
    } catch {
      if (this.#closed) return;
      // The file was moved or changed.
      this.#channel.send(JSON.stringify({ t: "stop" }));
      this.#ended("unreadable", s);
    }
  }

  #ended(why, s = this.#sending) {
    if (!s || s !== this.#sending) return;
    this.#sending = undefined;
    this.#tell("ended", { coming: false, why });
  }

  /** Stops what is being sent or received. */
  stop() {
    if (this.#closed) return;
    if (this.#sending) {
      this.#sending.stop = "stopped";
      this.#channel.send(JSON.stringify({ t: "stop" }));
      this.#go();
      if (this.#sending.sent >= this.#sending.total) this.#ended("stopped");
    } else if (this.#getting) {
      this.#channel.send(JSON.stringify({ t: "refuse", why: "stopped" }));
      this.#drop("stopped");
    }
  }

  // ---- Receiving
  #message(data) {
    if (typeof data !== "string") return this.#bytes(data);
    const m = JSON.parse(data), s = this.#sending;
    if (m.t === "me") {
      this.device = { name: String(m.name).slice(0, 40), kind: ["phone", "laptop", "pc"].includes(m.kind) ? m.kind : "pc" };
      this.#tell("ready");
    } else if (m.t === "files") this.#begin(m.list);
    else if (m.t === "wrote" && s) {
      s.wrote = Math.min(s.sent, Number(m.bytes) || 0);
      this.#go();
      this.#tell("progress", { coming: false, done: s.wrote, total: s.total });
    } else if (m.t === "done" && s) this.#ended();
    else if (m.t === "stop") this.#drop("cancelled");
    else if (m.t === "refuse" && s) {
      s.stop = m.why === "full" ? "full" : m.why === "busy" ? "busy" : "refused";
      this.#go();
      if (s.sent >= s.total) this.#ended(s.stop);
    }
  }

  #begin(list) {
    const ok = Array.isArray(list) && list.length > 0 && list.length <= MAX_FILES && list.every((f) => typeof f?.name === "string" && Number.isSafeInteger(f.size) && f.size >= 0);
    if (!ok) throw new Error("not a list");
    if (this.#sending) {
      // Both started at the same moment: the one that made the offer goes first.
      if (this.#first) return this.#channel.send(JSON.stringify({ t: "refuse", why: "busy" }));
      this.#sending.stop = "busy";
      this.#ended("busy");
    }
    const clean = list.map((f) => ({ name: f.name.split(/[\\/]/).pop().slice(0, 200) || "file", size: f.size, type: String(f.type ?? "").slice(0, 100) }));
    const g = this.#getting = { list: clean, total: clean.reduce((n, f) => n + f.size, 0), at: 0, left: 0, files: [], told: 0 };
    this.#worker?.terminate();
    const worker = this.#worker = new Worker("/save.js");
    worker.onmessage = ({ data }) => { if (this.#getting === g) this.#saved(g, data); };
    worker.onerror = () => { if (this.#getting === g) this.#saved(g, { error: "failed" }); };
    this.#tell("progress", { coming: true, done: 0, total: g.total });
    this.#open(g);
  }

  /** Opens the next file. Empty ones are complete at once. */
  #open(g) {
    while (g.at < g.list.length) {
      this.#worker.postMessage({ open: folder, as: String(saved++) });
      g.left = g.list[g.at].size;
      if (g.left) return;
      this.#worker.postMessage({ close: true });
      g.at++;
    }
  }

  #bytes(data) {
    const g = this.#getting;
    if (!g) return; // What was on its way when it was stopped.
    if (data.byteLength > g.left) throw new Error("too much");
    g.left -= data.byteLength;
    this.#worker.postMessage(data, [data]);
    if (g.left) return;
    this.#worker.postMessage({ close: true });
    g.at++;
    this.#open(g);
  }

  #saved(g, m) {
    if (m.error) {
      this.#channel.send(JSON.stringify({ t: "refuse", why: m.error }));
      return this.#drop(m.error);
    }
    if (m.file) {
      const { name, type } = g.list[g.files.length];
      g.files.push(new File([m.file], name, { type }));
      if (g.files.length < g.list.length) return;
      this.#channel.send(JSON.stringify({ t: "done" }));
      this.#getting = undefined;
      return this.#tell("arrived", g.files);
    }
    if (m.wrote - g.told >= 2 * BLOCK || m.wrote === g.total) {
      g.told = m.wrote;
      this.#channel.send(JSON.stringify({ t: "wrote", bytes: m.wrote }));
      this.#tell("progress", { coming: true, done: m.wrote, total: g.total });
    }
  }

  #drop(why) {
    if (!this.#getting) return;
    this.#getting = undefined;
    this.#worker?.terminate();
    this.#worker = undefined;
    this.#tell("ended", { coming: true, why });
  }
}
