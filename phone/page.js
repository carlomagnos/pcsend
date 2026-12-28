"use strict";
const PIECE = 2 * 1024 * 1024, AT_ONCE = 3, HEAD = 20, TAG = 16;
const $ = (id) => document.getElementById(id);
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
let rust, session;

/** An answer from the PC that trying again would not change. */
class Refused extends Error {}
/** pcsend was closed, so this page has to pair again. */
class Gone extends Refused {}

const ready = fetch("/page.wasm").then((r) => r.arrayBuffer()).then((b) => WebAssembly.instantiate(b))
  .then((w) => { rust = w.instance.exports; });

/** The shared buffer with room for `size` bytes. Get it again after each call, since it can move. */
const buffer = (size) => { const at = rust.buffer(size); return new Uint8Array(rust.memory.buffer, at, size); };
const read = (at, size) => new Uint8Array(rust.memory.buffer, at, size).slice();

async function post(path, body) {
  const stop = new AbortController(), timer = setTimeout(() => stop.abort(), 60000);
  try {
    const r = await fetch(path, { method: "POST", body, signal: stop.signal });
    const data = new Uint8Array(await r.arrayBuffer());
    if (!r.ok) throw new (r.status === 401 ? Gone : Refused)(new TextDecoder().decode(data) || "The PC refused this");
    return data;
  } finally {
    clearTimeout(timer);
  }
}

async function pair(code) {
  await ready;
  const digits = new TextEncoder().encode(code), first = buffer(32 + digits.length);
  first.set(crypto.getRandomValues(new Uint8Array(32)));
  first.set(digits, 32);
  let at = first.byteOffset;
  const answer = await post("/pair", read(at, rust.start()));
  const id = answer.slice(0, 16), theirs = answer.subarray(16);
  const second = buffer(theirs.length);
  second.set(theirs);
  at = second.byteOffset;
  if (rust.finish() < 0) throw new Refused("Pairing failed. Try again");
  const proof = await post("/proof", new Uint8Array([...id, ...read(at, 32)]));
  buffer(32).set(proof.subarray(0, 32));
  if (proof.length !== 32 || rust.check() !== 1) throw new Refused("This is not the PC that shows the code");
  session = id;
}

/** Sends one encrypted request. Without a connection it tries again until it works, also after the phone was locked. */
async function ask(content, onProblem) {
  for (let pause = 500; ; pause = Math.min(pause * 2, 5000)) {
    const size = content.reduce((n, c) => n + c.length, 0), room = buffer(HEAD + size + TAG);
    room.set(session);
    let to = HEAD;
    for (const part of content) { room.set(part, to); to += part.length; }
    const at = room.byteOffset, counter = rust.seal();
    if (counter < 0) throw new Refused("Cannot encrypt. Load the page again");
    const request = read(at, HEAD + size + TAG);
    try {
      const reply = await post("/message", request), b = buffer(reply.length);
      b.set(reply);
      const from = b.byteOffset, length = rust.open(counter);
      if (length < 0) throw new Refused("The answer did not come from your PC");
      return read(from, length);
    } catch (e) {
      if (e instanceof Refused) throw e;
      onProblem?.();
      await wait(pause);
    }
  }
}

function numbers(kind, id, offset) {
  const b = new Uint8Array(13), v = new DataView(b.buffer);
  b[0] = kind; v.setUint32(1, id, true); v.setBigUint64(5, BigInt(offset), true);
  return b;
}

const size = (n) => n < 1e6 ? `${Math.ceil(n / 1e3)} KB` : n < 1e8 ? `${(n / 1e6).toFixed(1)} MB` : n < 1e9 ? `${Math.round(n / 1e6)} MB` : `${(n / 1e9).toFixed(2)} GB`;
const files = (n) => n === 1 ? "1 file" : `${n} files`;
const make = (tag, name, parent) => { const e = document.createElement(tag); e.className = name; parent?.append(e); return e; };

// ---- The code, in the same blocks as on the PC

const SHAPES = ["75557", "26227", "71747", "71717", "55711", "74717", "74757", "71111", "75757", "75717"];
const digits = Array.from({ length: 6 }, (_, i) => {
  if (i === 3) make("span", "", $("digits"));
  const cell = make("span", "digit", $("digits"));
  cell.innerHTML = '<svg viewBox="0 0 3 5" shape-rendering="crispEdges">' +
    Array.from({ length: 15 }, (_, n) => `<rect x="${n % 3}" y="${Math.floor(n / 3)}" width="1" height="1"/>`).join("") + "</svg>";
  return cell;
});

function drawCode(code) {
  digits.forEach((cell, i) => {
    const shape = SHAPES[code[i]];
    cell.classList.toggle("next", i === code.length);
    cell.querySelectorAll("rect").forEach((r, n) => {
      const on = shape && (Number(shape[Math.floor(n / 3)]) >> (2 - n % 3)) & 1;
      r.setAttribute("class", on ? "on" : !shape && n >= 12 ? "rest" : "");
    });
  });
}

function hint(text, bad) { $("hint").textContent = text; $("hint").className = bad ? "bad" : ""; }

function show(pairing) {
  document.documentElement.classList.toggle("pairing", pairing);
  $("pair").hidden = !pairing; $("send").hidden = pairing;
  if (pairing) { $("code").value = ""; $("code").disabled = false; drawCode(""); $("code").focus(); } else $("title").focus();
}

$("code").addEventListener("input", async (e) => {
  const box = e.target, code = box.value = box.value.replace(/\D/g, "").slice(0, 6);
  drawCode(code);
  if (code.length !== 6) return;
  box.disabled = true;
  $("digits").classList.add("working");
  hint("Connecting");
  try {
    await pair(code);
    show(false);
    run();
  } catch (e) {
    show(true);
    hint(e instanceof Refused ? e.message : "Cannot reach the PC. Is pcsend open, and is this phone on the same network?", true);
  }
  $("digits").classList.remove("working");
});

// ---- Files

/** Everything that was chosen: { file, li, part, state: "waiting" | "sending" | "done" | "failed" } */
const items = [];
let running = false, offline = false, number = 0, speed = [];

function status() {
  const live = items.filter((i) => i.state !== "failed"), done = live.filter((i) => i.state === "done").length, failed = items.length - live.length;
  const total = live.reduce((n, i) => n + i.file.size, 0), sent = live.reduce((n, i) => n + i.sent, 0);
  $("send").classList.toggle("empty", !items.length);
  $("choose").textContent = items.length ? "Send more" : "Choose photos or files";
  if (!items.length) return;
  const all = done === live.length;
  const text = !live.length ? "Nothing was sent" : all ? (done === 1 ? "It arrived" : `All ${done} arrived`) : `Sending ${done + 1} of ${live.length}`;
  if ($("title").textContent !== text) { $("title").textContent = text; if (all) $("heard").textContent = text; }
  const [first, last] = [speed[0], speed.at(-1)], rate = speed.length > 1 && last[0] - first[0] > 1000 ? (last[1] - first[1]) / (last[0] - first[0]) * 1000 : 0;
  const left = rate ? Math.ceil((total - sent) / rate) : 0;
  $("note").textContent = offline ? "Looking for the PC. It continues by itself"
    : all ? (failed ? `${files(failed)} could not be sent` : `${size(total)}. You can close this page`)
    : `${size(sent)} of ${size(total)}` + (rate ? `, ${size(rate)}/s, ${left < 60 ? `${left} s` : `${Math.ceil(left / 60)} min`} left` : ". Keep this page open");
}

function draw(item) {
  item.li.style.setProperty("--part", `${item.part}%`);
  item.li.classList.toggle("done", item.state === "done");
  item.percent.textContent = item.state === "sending" ? `${Math.floor(item.part)}%` : "";
  item.heard.textContent = `${item.file.name}, ${{ waiting: "waiting", sending: "sending", done: "arrived", failed: "not sent" }[item.state]}`;
  status();
}

function add(file) {
  const li = make("li", "item plain"), dot = file.name.lastIndexOf(".");
  // Twice: the colored copy covers the other one as the file arrives, so the text can be read at every point.
  for (const layer of ["grey", "color"]) {
    const side = make("span", layer, li);
    side.ariaHidden = "true";
    make("span", "kind", side).textContent = dot > 0 ? file.name.slice(dot + 1, dot + 6).toUpperCase() : "File";
    make("span", "name", side).textContent = file.name;
  }
  const percent = make("span", "percent", li);
  percent.ariaHidden = "true";
  const item = { file, li, percent, heard: make("span", "heard", li), part: 0, sent: 0, state: "waiting" };
  $("list").append(li);
  items.push(item);
  draw(item);
  return item;
}

/** Draws the middle of a picture twice: grey, and in color for the part that arrived. */
function picture(item, source, width, height) {
  const side = Math.min(width, height), grey = make("canvas", "grey"), color = make("canvas", "color");
  if (!side) return;
  for (const c of [grey, color]) {
    c.width = c.height = 240;
    c.getContext("2d").drawImage(source, (width - side) / 2, (height - side) / 2, side, side, 0, 0, 240, 240);
  }
  item.li.querySelectorAll(".grey, .color").forEach((e) => e.remove());
  item.li.classList.remove("plain");
  item.li.prepend(grey, color);
}

/** One preview at a time, since phones have little memory. Without one, the name is shown. */
async function preview(item) {
  const type = item.file.type.split("/")[0];
  if (type !== "image" && type !== "video") return;
  const url = URL.createObjectURL(item.file), e = document.createElement(type === "image" ? "img" : "video");
  const loaded = new Promise((ok, no) => {
    e.onerror = no;
    if (type === "image") e.onload = ok;
    else { e.muted = e.playsInline = true; e.preload = "auto"; e.onseeked = ok; e.onloadeddata = () => { e.currentTime = Math.min(.1, e.duration || 0); }; }
  });
  try {
    e.src = url;
    e.load?.();
    await Promise.race([loaded, wait(4000).then(() => { throw 0; })]);
    picture(item, e, e.naturalWidth || e.videoWidth, e.naturalHeight || e.videoHeight);
  } catch { /* the name stays */ } finally {
    e.removeAttribute("src");
    e.load?.();
    URL.revokeObjectURL(url);
  }
}

let previews = Promise.resolve();
function choose(list) {
  for (const file of list) { const item = add(file); previews = previews.then(() => preview(item)); }
  run();
}

function progress(item, bytes) {
  item.sent += bytes;
  item.part = item.file.size ? 100 * item.sent / item.file.size : 100;
  speed.push([performance.now(), (speed.at(-1)?.[1] ?? 0) + bytes]);
  while (speed.length > 2 && speed.at(-1)[0] - speed[0][0] > 4000) speed.shift();
  draw(item);
}

async function upload(item) {
  const { file } = item, id = ++number, time = new Uint8Array(8);
  const lost = () => { offline = true; status(); };
  const say = async (...content) => { await ask(content, lost); offline = false; };
  new DataView(time.buffer).setBigUint64(0, BigInt(Math.max(0, file.lastModified || Date.now())), true);
  item.state = "sending"; item.sent = 0; item.part = 0;
  draw(item);
  await say(numbers(1, id, file.size), time, new TextEncoder().encode(file.name));
  let next = 0, failed;
  const worker = async () => {
    while (next < file.size && !failed) {
      const from = next;
      next += PIECE;
      let data;
      try { data = new Uint8Array(await file.slice(from, from + PIECE).arrayBuffer()); } catch { throw new Refused("The phone cannot read this file any more"); }
      await say(numbers(2, id, from), data);
      progress(item, data.length);
    }
  };
  await Promise.all(Array.from({ length: AT_ONCE }, () => worker().catch((e) => { failed = e; throw e; })));
  await say(numbers(3, id, 0));
  item.part = 100; item.state = "done";
  draw(item);
}

/** Sends what is waiting, one after the other. */
async function run() {
  if (running || !session) return;
  running = true;
  speed = [];
  for (let item; (item = items.find((i) => i.state === "waiting"));) {
    try {
      await upload(item);
    } catch (e) {
      item.sent = item.part = 0;
      if (e instanceof Gone) { item.state = "waiting"; draw(item); gone(e); break; }
      item.state = "failed";
      const again = make("button", "again", item.li);
      again.textContent = `${item.file.name}: ${e.message} `;
      make("b", "", again).textContent = "Try again";
      again.onclick = () => { again.remove(); item.state = "waiting"; draw(item); run(); };
      draw(item);
    }
  }
  running = false;
}

/** What was not sent yet stays, and continues after pairing again. */
function gone(e) {
  if (!session) return;
  session = undefined; offline = false; number = 0;
  show(true);
  hint(e.message, true);
}

$("files").addEventListener("change", (e) => { choose(e.target.files); e.target.value = ""; });
addEventListener("dragover", (e) => { e.preventDefault(); $("send").classList.add("drop"); });
addEventListener("dragleave", () => $("send").classList.remove("drop"));
addEventListener("drop", (e) => { e.preventDefault(); $("send").classList.remove("drop"); if (session) choose(e.dataTransfer.files); });
addEventListener("beforeunload", (e) => { if (running) e.preventDefault(); });

// Shows the PC that this phone is here, and notices when pcsend closes.
setInterval(async () => {
  if (!session || running || document.hidden) return;
  const mine = session;
  try { await ask([new Uint8Array([0])], () => { if (session !== mine) throw new Refused("Paired again"); offline = true; $("note").textContent = "Cannot reach the PC. Is pcsend still open?"; }); offline = false; status(); }
  catch (e) { if (e instanceof Gone && session === mine) gone(e); }
}, 5000);

show(true);
