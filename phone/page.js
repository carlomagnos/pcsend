"use strict";
const LONGEST = 2_000_000, PIECE = 2 * 1024 * 1024, AT_ONCE = 3, HEAD = 20, TAG = 16;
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

const size = (n) => n < 1e6 ? `${Math.ceil(n / 1e3)}\u00a0KB` : n < 1e8 ? `${(n / 1e6).toFixed(1)}\u00a0MB` : n < 1e9 ? `${Math.round(n / 1e6)}\u00a0MB` : `${(n / 1e9).toFixed(2)}\u00a0GB`;
const files = (n) => n === 1 ? "1 file" : `${n}\u00a0files`;
const NAME = document.querySelector(".pc b").textContent;
const make = (tag, name, parent) => { const e = document.createElement(tag); e.className = name; parent?.append(e); return e; };

// ---- The code

const digits = Array.from({ length: 6 }, (_, i) => {
  if (i === 3) make("span", "", $("digits"));
  return make("span", "digit", $("digits"));
});

function drawCode(code) {
  digits.forEach((cell, i) => { cell.textContent = code[i] ?? ""; cell.classList.toggle("next", i === code.length); });
}

function hint(text, bad) {
  $("hint").textContent = text;
  $("hint").className = bad ? "bad" : "quiet";
  $("digits").classList.toggle("wrong", !!bad);
}

function show(pairing) {
  $("pair").hidden = !pairing; $("send").hidden = pairing;
  if (pairing) { $("code").value = ""; $("code").disabled = false; drawCode(""); $("code").focus(); } else $("title").focus();
}

$("code").addEventListener("input", (e) => {
  const code = e.target.value = e.target.value.replace(/\D/g, "").slice(0, 6);
  drawCode(code);
  if (code) hint("");
  if (code.length === 6) connect(code);
});

/** The QR code has the pairing code after the #, which browsers never send. It works once, so it does not stay in the address. */
function scanned() {
  const code = /^#(\d{6})$/.exec(location.hash)?.[1];
  if (!code) return;
  history.replaceState(null, "", "/");
  if (session || $("code").disabled) return;
  drawCode(code);
  connect(code);
}

async function connect(code) {
  $("code").disabled = true;
  $("digits").classList.add("working");
  hint("Connecting…");
  try {
    await pair(code);
    show(false);
    status();
    run();
  } catch (e) {
    show(true);
    hint(e instanceof Refused ? e.message : "Cannot reach the PC. Is pcsend open, and is this phone on the same network?", true);
  }
  $("digits").classList.remove("working");
}

// ---- Files

/** Everything that was chosen: { file, li, sent, state: "waiting" | "sending" | "done" | "failed", old: sent before the last choice } */
const items = [];
let running = false, offline = false, number = 0, speed = [];

/** The large text at the top. Only what was chosen last counts, or a small file after a large one would start at 99%. */
function status() {
  const now = items.filter((i) => !i.old), live = now.filter((i) => i.state !== "failed"), done = live.filter((i) => i.state === "done").length, failed = now.length - live.length;
  const total = live.reduce((n, i) => n + i.file.size, 0), sent = live.reduce((n, i) => n + i.sent, 0);
  const moving = done < live.length, unsaved = [...got.values()].filter((g) => !g.saved).length;
  $("to").hidden = !items.length;
  $("send").classList.toggle("empty", !items.length && $("from").hidden);
  $("send").classList.toggle("moving", moving);
  $("send").classList.toggle("away", offline);
  $("link").textContent = offline ? "Reconnecting…" : "Connected";
  $("choose").textContent = items.length ? "Send more" : "Choose photos or files";
  $("bar").hidden = !moving;

  let title, note;
  if (moving) {
    const part = total ? sent / total : 0, [first, last] = [speed[0], speed.at(-1)];
    const rate = speed.length > 1 && last[0] - first[0] > 1000 ? (last[1] - first[1]) / (last[0] - first[0]) * 1000 : 0, left = Math.ceil((total - sent) / rate);
    title = `${Math.floor(part * 100)}%`;
    note = offline ? "Is pcsend still open on the PC? Sending continues by itself."
      : `${live.length > 1 ? `${done + 1} of ${live.length}` : size(total)}` + (rate ? `, ${size(rate)}/s, ${left < 60 ? `${left}\u00a0s` : `${Math.ceil(left / 60)}\u00a0min`} left` : ". Keep this page open.");
    $("bar").firstChild.style.setProperty("--all", part);
    $("bar").setAttribute("aria-valuenow", Math.floor(part * 100));
  } else if (items.length) {
    title = failed ? `${failed} not sent` : now.length === 1 ? "Sent" : `All ${now.length} sent`;
    note = failed ? (done ? `The other ${done === 1 ? "one" : done} arrived. Try again below.` : "Try again below.")
      : unsaved ? "Save the files from the PC before you close this page." : now.every((i) => i.words) ? "Press c in pcsend on the PC to copy it." : `${size(total)}. You can close this page.`;
    if ($("heard").dataset.said !== title) $("heard").textContent = $("heard").dataset.said = title;
  } else if (!$("from").hidden) {
    const textOnly = [...got.values()].every((g) => g.words);
    title = textOnly ? "Text for you" : "Files for you";
    note = unsaved ? "They stay only on this page until you save them." : textOnly ? "Press Copy, then paste it anywhere." : "You can close this page.";
  } else {
    title = `Send to ${NAME}`;
    note = offline ? "Is pcsend still open on the PC?" : "Files and text go straight to the PC. What the PC sends you appears here.";
  }
  if ($("title").textContent !== title) $("title").textContent = title;
  if ($("note").textContent !== note) $("note").textContent = note;
}

/** The PC answered. */
function online() { if (offline) { offline = false; status(); } }

/** What a row says, and its ring: waiting, sending, done or failed. */
function mark(item, state, text) {
  item.li.className = `row ${state}`;
  item.text.textContent = text;
  item.text.className = state === "failed" ? "bad" : "";
}

function draw(item) {
  const { file, state } = item, part = file.size ? 100 * item.sent / file.size : 0;
  item.li.style.setProperty("--part", part);
  mark(item, state, { waiting: `${size(file.size)}, waiting`, sending: `${size(file.size)}, ${Math.floor(part)}%`, done: size(file.size), failed: item.why }[state]);
  status();
}

/** A line in one of the lists. Its picture is the kind of file until there is a real one. */
function row(name, kind) {
  const li = make("li", "row waiting"), thumb = make("span", "thumb", li), what = make("span", "what", li), end = make("span", "end", li), dot = name.lastIndexOf(".");
  thumb.ariaHidden = "true";
  thumb.textContent = kind ?? (dot > 0 && name.length - dot < 6 ? name.slice(dot + 1).toUpperCase() : "FILE");
  make("b", "", what).textContent = name;
  end.innerHTML = '<svg class="state" viewBox="0 0 28 28" aria-hidden="true"><circle cx="14" cy="14" r="12"/><circle class="arc" cx="14" cy="14" r="12" pathLength="100"/><path d="M8.5 14.5l3.8 3.8 7.4-8"/></svg>';
  return { li, thumb, end, text: make("span", "", what) };
}

function button(item, text, label) {
  const b = make("button", "small", item.end);
  b.textContent = text;
  b.setAttribute("aria-label", label);
  item.end.firstChild.style.display = "none";
  return b;
}

/** `words` is text to send, as { plain, html } in bytes. */
function add(file, words) {
  const item = { file, words, ...row(file.name, words && "TEXT"), sent: 0, state: "waiting" };
  $("list").append(item.li);
  items.push(item);
  return item;
}

/** The middle of a picture. */
function picture(item, source, width, height) {
  const side = Math.min(width, height), c = document.createElement("canvas");
  if (!side) return;
  c.width = c.height = 144;
  c.getContext("2d").drawImage(source, (width - side) / 2, (height - side) / 2, side, side, 0, 0, 144, 144);
  item.thumb.replaceChildren(c);
}

/** One preview at a time, since phones have little memory. Without one, the name is shown. */
async function preview(item) {
  const type = item.file.type?.split("/")[0];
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
function choose(list, words) {
  if (!running) items.forEach((i) => { i.old = i.state !== "waiting"; });
  $("heard").dataset.said = "";
  for (const file of list) { const item = add(file, words); draw(item); previews = previews.then(() => preview(item)); }
  run();
}

function progress(item, bytes) {
  item.sent += bytes;
  speed.push([performance.now(), (speed.at(-1)?.[1] ?? 0) + bytes]);
  while (speed.length > 2 && speed.at(-1)[0] - speed[0][0] > 4000) speed.shift();
  draw(item);
}

async function upload(item) {
  const { file } = item, id = ++number, time = new Uint8Array(8);
  const lost = () => { offline = true; status(); };
  const say = async (...content) => { await ask(content, lost); online(); };
  new DataView(time.buffer).setBigUint64(0, BigInt(Math.max(0, file.lastModified || Date.now())), true);
  item.state = "sending"; item.sent = 0;
  draw(item);
  if (item.words) {
    const { plain, html } = item.words;
    await say(numbers(6, id, plain.length), plain, html);
    progress(item, file.size);
    item.state = "done";
    draw(item);
    return;
  }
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
  item.state = "done";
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
      item.sent = 0;
      if (e instanceof Gone) { item.state = "waiting"; draw(item); gone(e); break; }
      item.state = "failed";
      item.why = `${e.message}.`;
      // Where it can be seen.
      $("list").prepend(item.li);
      const again = button(item, "Retry", `Send ${item.file.name} again`);
      again.onclick = () => { again.remove(); item.end.firstChild.style.display = ""; item.state = "waiting"; item.old = false; draw(item); run(); };
      draw(item);
    }
  }
  running = false;
}

/** What was not sent yet stays, and continues after pairing again. */
function gone(e) {
  if (!session) return;
  session = undefined; offline = false; number = 0;
  // Numbers start again. What arrived stays, so it can still be saved.
  got.forEach((g) => g.url || g.kept || g.li.remove());
  got = new Map();
  $("from").hidden = !$("got").children.length;
  show(true);
  hint(e.message, true);
}

$("files").addEventListener("change", (e) => { choose(e.target.files); e.target.value = ""; });
addEventListener("dragover", (e) => { e.preventDefault(); $("send").classList.add("drop"); });
addEventListener("dragleave", () => $("send").classList.remove("drop"));
addEventListener("drop", (e) => { e.preventDefault(); $("send").classList.remove("drop"); if (session) choose(e.dataTransfer.files); });
addEventListener("beforeunload", (e) => { if (running || [...got.values()].some((g) => g.url && !g.saved)) e.preventDefault(); });

// ---- Text

const box = $("box"), bytes = (s) => new TextEncoder().encode(s);
/** What was pasted, exactly as it was copied. Changing it afterwards uses what the box has instead. */
let pasted;

const BLOCKS = /^(P|DIV|H[1-6]|UL|OL|LI|TR|TABLE|BLOCKQUOTE|PRE|HR|SECTION|ARTICLE)$/;
/** The text in the box as plain text, with its line breaks and list signs. */
function plainOf(root) {
  let out = "";
  const line = () => { if (out && !out.endsWith("\n")) out += "\n"; };
  const walk = (node, depth, pre) => {
    if (node.nodeType === Node.TEXT_NODE) {
      let t = pre ? node.data : node.data.replace(/[ \t\r\n]+/g, " ");
      if (!pre && (!out || /[\n ]$/.test(out))) t = t.replace(/^ /, "");
      out += t;
      return;
    }
    if (node.nodeType !== Node.ELEMENT_NODE || /^(STYLE|SCRIPT|TITLE)$/.test(node.tagName)) return;
    const tag = node.tagName, block = node !== root && BLOCKS.test(tag), list = tag === "UL" || tag === "OL";
    if (tag === "BR") { out += "\n"; return; }
    if (block) line();
    if (tag === "LI") {
      const all = [...node.parentNode.children].filter((c) => c.tagName === "LI");
      out += "  ".repeat(Math.max(0, depth - 1)) + (node.parentNode.tagName === "OL" ? `${all.indexOf(node) + (node.parentNode.start || 1)}. ` : "• ");
    }
    if ((tag === "TD" || tag === "TH") && node.previousElementSibling) out += "\t";
    for (const c of node.childNodes) walk(c, depth + (list ? 1 : 0), pre || tag === "PRE");
    if (block) line();
  };
  walk(root, 0, false);
  return out.replace(/\u00a0/g, " ").replace(/\n$/, "");
}

/** The box as { plain, html }. Without any formatting there is no HTML. */
function written() {
  if (pasted) return pasted;
  const rich = box.querySelector("b, strong, i, em, u, s, a, ul, ol, h1, h2, h3, h4, h5, h6, table, pre, code, blockquote, [style]");
  return { plain: plainOf(box), html: rich ? box.innerHTML : "" };
}

function typed() {
  const none = !plainOf(box).trim();
  // Something empty can stay behind when everything is deleted.
  box.classList.toggle("none", none && !box.querySelector("li, img, table"));
  $("sendtext").disabled = none;
  $("long").hidden = true;
}

box.addEventListener("paste", (e) => {
  const d = e.clipboardData, plain = d.getData("text/plain"), html = d.getData("text/html");
  pasted = !plainOf(box).trim() && (plain || html) ? { plain, html } : undefined;
});
box.addEventListener("input", (e) => { if (e.inputType !== "insertFromPaste") pasted = undefined; typed(); });
// Dropped files belong to the page, not in the text.
box.addEventListener("drop", (e) => { if (e.dataTransfer.files.length) e.preventDefault(); });

$("write").onclick = () => { $("compose").showModal(); box.focus(); };
$("cancel").onclick = () => $("compose").close();
$("sendtext").onclick = () => {
  const { plain, html } = written(), words = { plain: bytes(plain), html: bytes(html) };
  if (words.plain.length > LONGEST) { $("long").hidden = false; return; }
  if (words.plain.length + words.html.length > LONGEST) words.html = bytes("");
  const name = (plain || plainOf(box)).split("\n").find((l) => l.trim())?.trim().slice(0, 200) ?? "Text";
  box.replaceChildren();
  pasted = undefined;
  typed();
  $("compose").close();
  choose([{ name, size: words.plain.length + words.html.length }], words);
};

/** Pages without HTTPS can only copy during a tap, and only what is selected. The event then swaps in the real text. */
function copy({ plain, html }) {
  const some = document.createElement("span"), selection = getSelection();
  some.textContent = "text";
  some.className = "heard";
  some.style.userSelect = some.style.webkitUserSelect = "text";
  document.body.append(some);
  let done = false;
  const swap = (e) => {
    e.preventDefault();
    e.clipboardData.setData("text/plain", plain);
    if (html) e.clipboardData.setData("text/html", html);
    done = true;
  };
  document.addEventListener("copy", swap);
  try {
    selection.selectAllChildren(some);
    done = document.execCommand("copy") && done;
  } catch { done = false; } finally {
    document.removeEventListener("copy", swap);
    selection.removeAllRanges();
    some.remove();
  }
  return done;
}

/** Text from the PC. */
async function words(entry, plainLength) {
  const lost = () => { if (session !== entry.mine) throw new Refused("Paired again"); offline = true; status(); };
  try {
    const data = await ask([numbers(7, entry.id, 0)], lost), text = (b) => new TextDecoder().decode(b);
    await ask([numbers(5, entry.id, 1)], lost);
    online();
    entry.kept = { plain: text(data.subarray(0, plainLength)), html: text(data.subarray(plainLength)) };
  } catch (e) {
    if (e instanceof Gone && session === entry.mine) gone(e);
    else { mark(entry, "failed", `${e.message}. Send it again from the PC.`); entry.end.replaceChildren(); }
    return;
  }
  const name = entry.li.querySelector("b"), lines = entry.kept.plain.split("\n");
  name.textContent = lines.find((l) => l.trim())?.trim().slice(0, 300) ?? "Text";
  const about = lines.length > 1 ? `${lines.length} lines` : "Text";
  mark(entry, "done", about);
  $("heard").textContent = "Text from the PC is ready to copy";
  const b = button(entry, "Copy", "Copy the text");
  let back;
  b.onclick = () => {
    clearTimeout(back);
    if (copy(entry.kept)) {
      b.textContent = "Copied";
      b.classList.add("used");
      back = setTimeout(() => { b.textContent = "Copy"; }, 2000);
    } else {
      name.textContent = entry.kept.plain;
      entry.li.classList.add("whole");
      entry.text.textContent = "Press and hold the text to copy it.";
    }
  };
}

// ---- Files from the PC

const TYPES = { jpg: "image/jpeg", jpeg: "image/jpeg", png: "image/png", gif: "image/gif", webp: "image/webp", heic: "image/heic", heif: "image/heic",
  mp4: "video/mp4", m4v: "video/mp4", mov: "video/quicktime", webm: "video/webm", mp3: "audio/mpeg", m4a: "audio/mp4", pdf: "application/pdf", txt: "text/plain" };
/** iPads say that they are Macs. */
const apple = /iPhone|iPad/.test(navigator.userAgent) || (/Mac/.test(navigator.userAgent) && navigator.maxTouchPoints > 1);
/** What the PC offered, by its number. */
let got = new Map(), gets = Promise.resolve();

function offered({ id, name, size: bytes, text }, top) {
  if (text !== undefined) {
    const entry = { id, words: true, saved: true, ...row("Text", "TEXT"), mine: session };
    got.set(id, entry);
    $("got").insertBefore(entry.li, top);
    $("from").hidden = false;
    status();
    mark(entry, "waiting", "Getting it");
    gets = gets.then(() => words(entry, text));
    return;
  }
  const entry = { id, name, size: bytes, ...row(name), mine: session };
  got.set(id, entry);
  $("got").insertBefore(entry.li, top);
  $("from").hidden = false;
  status();
  $("where").hidden = !apple;
  mark(entry, "waiting", `${size(bytes)}, waiting`);
  gets = gets.then(() => get(entry));
}

/** Gets the pieces, a few at once. They are only in this page until the person saves the file. */
async function get(entry) {
  const parts = [], lost = () => { if (session !== entry.mine) throw new Refused("Paired again"); offline = true; status(); };
  let next = 0, have = 0, failed;
  const worker = async () => {
    while (next < entry.size && !failed) {
      const from = next;
      next += PIECE;
      const data = await ask([numbers(4, entry.id, from)], lost);
      online();
      // As a blob, the browser can move it out of memory.
      parts[from / PIECE] = new Blob([data]);
      have += data.length;
      const percent = Math.floor(100 * have / entry.size);
      entry.li.style.setProperty("--part", percent);
      mark(entry, "sending", `${size(entry.size)}, ${percent}%`);
    }
  };
  try {
    if (session !== entry.mine) throw new Refused("Paired again");
    await Promise.all(Array.from({ length: AT_ONCE }, () => worker().catch((e) => { failed = e; throw e; })));
    await ask([numbers(5, entry.id, 1)], lost);
  } catch (e) {
    if (e instanceof Gone && session === entry.mine) gone(e);
    else { entry.saved = true; mark(entry, "failed", `${e.message}. Send it again from the PC.`); entry.end.replaceChildren(); status(); }
    return;
  }
  entry.file = new Blob(parts, { type: TYPES[entry.name.split(".").pop().toLowerCase()] ?? "application/octet-stream" });
  entry.url = URL.createObjectURL(entry.file);
  mark(entry, "done", size(entry.size));
  $("heard").textContent = `${entry.name} is ready to save`;
  const save = button(entry, "Save", `Save ${entry.name}`);
  save.onclick = () => { entry.saved = true; status(); save.classList.add("used"); if (apple && entry.shown) large(entry); else toFiles(entry); };
  previews = previews.then(() => preview(entry)).then(() => { entry.shown = entry.file.type.startsWith("image/") && !!entry.thumb.firstElementChild; });
}

function toFiles(entry) {
  const a = document.createElement("a");
  a.href = entry.url;
  a.download = entry.name;
  document.body.append(a);
  a.click();
  a.remove();
}

/** A page without HTTPS cannot put pictures in Photos, but the person can from here. */
function large(entry) {
  $("large").src = entry.url;
  $("large").alt = entry.name;
  $("tofiles").onclick = () => toFiles(entry);
  $("photo").showModal();
}
$("close").onclick = () => $("photo").close();

/** Shows the PC that this phone is here, asks what it has, and notices when pcsend closes. */
async function listen() {
  for (;;) {
    await wait(1000);
    if (!session || document.hidden) continue;
    const mine = session;
    const lost = () => { if (session !== mine) throw new Refused("Paired again"); offline = true; status(); };
    try {
      const list = JSON.parse(new TextDecoder().decode(await ask([new Uint8Array([0])], lost)));
      if (session !== mine) continue;
      online();
      // New ones go above the older ones.
      const top = $("got").firstChild;
      list.filter((o) => !got.has(o.id)).forEach((o) => offered(o, top));
    } catch (e) {
      if (e instanceof Gone && session === mine) gone(e);
    }
  }
}

// Safari shows a press at once only if the page listens for touches.
addEventListener("touchstart", () => {}, { passive: true });

status();
show(true);
scanned();
addEventListener("hashchange", scanned);
listen();
