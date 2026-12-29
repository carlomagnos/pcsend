import { encode } from "/qr.js";
import { Link, tidy } from "/link.js";

const $ = (id) => document.getElementById(id);
const make = (html) => { const t = document.createElement("template"); t.innerHTML = html.trim(); return t.content.firstChild; };
const GLYPH = {
  phone: '<rect x="9" y="3" width="14" height="26" rx="3"/><path d="M14.5 25.5h3"/>',
  laptop: '<rect x="5.5" y="7" width="21" height="14" rx="1.5"/><path d="M2.5 25h27"/>',
  pc: '<rect x="3.5" y="5" width="25" height="17" rx="1.5"/><path d="M16 22v5M10.5 27h11"/>',
};
const files = (n) => (n === 1 ? "1 file" : `${n} files`);

/** What other devices call this one. */
const me = (() => {
  const ua = navigator.userAgent;
  if (/iPhone/.test(ua)) return { name: "iPhone", kind: "phone" };
  if (/iPad/.test(ua) || (/Macintosh/.test(ua) && navigator.maxTouchPoints > 1)) return { name: "iPad", kind: "phone" };
  if (/Android/.test(ua)) return { name: "Android", kind: "phone" };
  if (/Windows/.test(ua)) return { name: "Windows PC", kind: "pc" };
  if (/Macintosh/.test(ua)) return { name: "Mac", kind: "laptop" };
  return { name: "PC", kind: "pc" };
})();
/** There, only the share sheet can put a photo in Photos, and it needs a tap. */
const shares = me.name === "iPhone" || me.name === "iPad";

const devices = [];
let adding = false;

// ---- The lobby, where two devices find each other
const links = new Map();
let lobby, retry = 0, until = 0, joining = "";

function connect() {
  const ws = lobby = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/lobby`);
  ws.onopen = () => {
    retry = 0;
    if (joining) say({ t: "join", code: joining });
    if (pairing()) say({ t: "code" });
  };
  ws.onmessage = (e) => heard(JSON.parse(e.data));
  ws.onclose = () => {
    if (lobby !== ws) return;
    links.clear();
    code();
    if (!navigator.onLine) $("left").textContent = "No internet. It’s only needed to connect.";
    setTimeout(connect, Math.min(15_000, 500 * 2 ** retry++));
  };
}
const say = (m) => { if (lobby.readyState === WebSocket.OPEN) lobby.send(JSON.stringify(m)); };
const pairing = () => !$("pair").hidden;

function heard(m) {
  if (m.t === "code") code(m.code, m.seconds);
  else if (m.t === "no") {
    joining = "";
    $("wrong").textContent = { many: "Too many wrong codes. Wait a minute.", own: "That’s this device’s own code. Type the other one’s." }[m.why] ?? "That code isn’t right, or it’s no longer valid.";
    typed("");
  } else if (m.t === "peer") {
    joining = "";
    code();
    $("left").textContent = "Connecting";
    add(m.id, m.first);
  } else if (m.t === "from") links.get(m.id)?.signal(m.data ?? {});
}

function code(value, seconds = 0) {
  until = value ? Date.now() + seconds * 1000 : 0;
  const shown = value ? `${value.slice(0, 3)} ${value.slice(3)}` : "––– –––";
  $("digits").textContent = shown;
  document.querySelector(".same").textContent = shown;
  $("qr").classList.toggle("wait", !value);
  if (!value) { $("left").textContent = "Getting a code"; return; }
  // What comes after # is never sent to the site.
  const { data, size } = encode(`${location.origin}/#${value}`, { border: 0 });
  const dots = data.flatMap((row, y) => row.map((on, x) => (on ? `M${x} ${y}h1v1h-1z` : ""))).join("");
  $("qr").innerHTML = `<svg viewBox="0 0 ${size} ${size}" shape-rendering="crispEdges"><path d="${dots}"/></svg>`;
  count();
}
function count() {
  if (!until || !pairing()) return;
  const left = Math.ceil((until - Date.now()) / 1000);
  if (left <= 0) { code(); return say({ t: "code" }); }
  $("left").textContent = `New code in ${Math.floor(left / 60)}:${String(left % 60).padStart(2, "0")}`;
}
setInterval(count, 500);

// ---- Devices
function add(id, first) {
  const link = new Link(me, first, (data) => say({ t: "to", id, data }));
  const d = { link, waiting: [] };
  links.set(id, link);
  const on = (name, f) => link.addEventListener(name, (e) => f(e.detail));
  on("ready", () => {
    // Two of the same kind get a number.
    const same = devices.filter((x) => x.base === link.device.name).length;
    d.base = link.device.name;
    d.name = same ? `${d.base} ${same + 1}` : d.base;
    d.kind = link.device.kind;
    build(d);
    devices.push(d);
    adding = false;
    $("heard").textContent = `${d.name} connected`;
    show();
  });
  on("progress", ({ coming, done, total }) => progress(d, coming, done, total));
  on("ended", ({ coming, why }) => {
    idle(d);
    const name = coming ? "Receiving" : "Sending";
    note(d, {
      stopped: `${name} stopped`,
      cancelled: "They stopped sending",
      refused: "They stopped it",
      busy: "Both sent at once. Send yours again.",
      full: coming ? "Not enough space here" : "Not enough space there",
      failed: "Couldn’t save the files here",
      unreadable: "A file couldn’t be read. Folders need to be zipped.",
    }[why] ?? `${files(d.count ?? 1)} sent`);
  });
  on("arrived", (list) => arrived(d, list));
  on("away", () => { d.el?.classList.add("away"); if (d.el) d.state.textContent = "Reconnecting"; });
  on("back", () => { d.el.classList.remove("away"); if (!link.busy) d.state.textContent = "Connected"; });
  on("gone", () => {
    links.delete(id);
    const at = devices.indexOf(d);
    if (at < 0) {
      if (!d.left) notice("Couldn’t connect. Put both devices on the same Wi-Fi and try again.");
      if (pairing()) say({ t: "code" });
      return;
    }
    // Files that were not saved yet stay until they are.
    if (d.waiting.length && !d.left) { d.gone = true; d.el.classList.add("away"); note(d); return; }
    devices.splice(at, 1);
    d.el.remove();
    if (!d.left) notice(`${d.name} disconnected. Pair it again to send more.`);
    show();
  });
}

function build(d) {
  d.el = make(`<div class="device" role="group"><div class="ink"></div><div class="face"><svg class="i glyph" viewBox="0 0 32 32" aria-hidden="true">${GLYPH[d.kind]}</svg><span class="percent" hidden></span><p class="name"></p><p class="state">Connected</p></div>
    <button class="hit"></button><button class="off" title="Disconnect"><svg class="i" viewBox="0 0 12 12" aria-hidden="true"><path d="M1.5 1.5l9 9M10.5 1.5l-9 9"/></svg></button></div>`);
  [d.ink, d.percent, d.state] = [".ink", ".percent", ".state"].map((q) => d.el.querySelector(q));
  const [hit, off] = d.el.querySelectorAll("button");
  d.el.setAttribute("aria-label", d.name);
  d.el.querySelector(".name").textContent = d.name;
  hit.setAttribute("aria-label", `Send files to ${d.name}`);
  hit.onclick = () => { sendingTo = d; $("files").click(); };
  off.setAttribute("aria-label", `Disconnect ${d.name}`);
  off.onclick = () => {
    d.left = true;
    if (!d.gone) return d.link.close();
    devices.splice(devices.indexOf(d), 1);
    d.el.remove();
    show();
  };
  $("devices").append(d.el);
}

/** The button in the square: stop while something moves, or save what arrived. */
function extra(d, text, act) {
  d.el.querySelector(".extra")?.remove();
  if (!text) return;
  const e = make('<div class="extra"><button></button></div>'), b = e.firstChild;
  b.textContent = text;
  b.setAttribute("aria-label", `${text}, ${d.name}`);
  b.onclick = act;
  d.el.append(e);
}

function progress(d, coming, done, total) {
  if (!d.moving) {
    d.moving = { since: performance.now() };
    d.el.classList.add("moving");
    d.percent.hidden = false;
    extra(d, "Stop", () => d.link.stop());
    awake(true);
  }
  const part = total ? done / total : 0, seconds = (performance.now() - d.moving.since) / 1000, speed = done / seconds;
  d.el.style.setProperty("--part", part);
  d.percent.textContent = `${Math.floor(part * 100)}%`;
  let text = coming ? "Receiving" : "Sending";
  if (seconds > 1 && speed > 0) text += `, ${(speed / 1e6).toFixed(speed < 1e7 ? 1 : 0)}\u00a0MB/s, ${time((total - done) / speed)} left`;
  d.state.textContent = text;
}
const time = (s) => (s < 60 ? `${Math.ceil(s)}\u00a0s` : s < 3600 ? `${Math.ceil(s / 60)}\u00a0min` : `${(s / 3600).toFixed(1)}\u00a0h`);

function idle(d) {
  d.moving = undefined;
  d.el.classList.remove("moving");
  d.el.style.setProperty("--part", 0);
  d.percent.hidden = true;
  extra(d);
  if (d.waiting.length) offer(d);
  awake(false);
}

/** Says something in the square for a while. */
function note(d, text) {
  clearTimeout(d.timer);
  if (text) { d.state.textContent = text; $("heard").textContent = `${d.name}: ${text}`; }
  const rest = () => {
    if (d.moving || d.el.classList.contains("away") && !d.gone) return;
    d.state.textContent = d.waiting.length ? `${files(d.waiting.length)} arrived` : d.gone ? "Disconnected" : "Connected";
  };
  if (text) d.timer = setTimeout(rest, 6000); else rest();
}

let lock;
async function awake(on) {
  if (!on) { if (!devices.some((d) => d.moving)) { lock?.release(); lock = undefined; } return; }
  try { lock ??= await navigator.wakeLock?.request("screen"); } catch { /* The phone may sleep. */ }
}
addEventListener("beforeunload", (e) => { if (devices.some((d) => d.moving || d.waiting.length)) e.preventDefault(); });
addEventListener("pagehide", (e) => { if (!e.persisted) devices.forEach((d) => d.link.close()); });

// ---- What arrived
function download(file) {
  const url = URL.createObjectURL(file), a = document.createElement("a");
  a.href = url;
  a.download = file.name;
  a.click();
  setTimeout(() => URL.revokeObjectURL(url), 10 * 60_000);
}
async function arrived(d, list) {
  idle(d);
  if (shares) {
    d.waiting.push(...list);
    offer(d);
    return note(d);
  }
  note(d, `${files(list.length)} arrived, in Downloads`);
  for (const f of list) {
    download(f);
    // Browsers drop downloads that start all at once.
    await new Promise((next) => setTimeout(next, 150));
  }
}
function offer(d) {
  extra(d, d.waiting.length === 1 ? "Save" : `Save ${d.waiting.length} files`, async () => {
    const list = [...d.waiting];
    try {
      if (navigator.canShare?.({ files: list })) await navigator.share({ files: list });
      else list.forEach(download);
    } catch (e) {
      if (e.name === "AbortError") return; // They closed the sheet, so it still waits.
      list.forEach(download);
    }
    d.waiting.splice(0, list.length);
    extra(d);
    if (d.waiting.length) offer(d);
    note(d, d.waiting.length ? undefined : "Saved");
  });
}

// ---- Sending
let sendingTo;
function send(d, list) {
  if (!list.length || d.gone) return;
  d.count = list.length;
  d.link.send(list);
}
$("files").onchange = (e) => { const list = [...e.target.files]; e.target.value = ""; send(sendingTo, list); };
const aim = (el) => devices.forEach((d) => {
  const on = d.el === el && !d.moving && !d.gone;
  d.el.classList.toggle("target", on);
});
const over = (e) => (e.dataTransfer?.types.includes("Files") ? devices.find((d) => d.el.contains(e.target)) ?? (devices.length === 1 ? devices[0] : null) : null);
addEventListener("dragover", (e) => { e.preventDefault(); aim(over(e)?.el); });
addEventListener("dragleave", (e) => { if (!e.relatedTarget) aim(); });
addEventListener("drop", (e) => {
  e.preventDefault();
  aim();
  const d = over(e);
  if (!d || d.moving) return;
  if ([...e.dataTransfer.items].some((i) => i.webkitGetAsEntry?.()?.isDirectory)) return note(d, "Folders need to be zipped first");
  send(d, [...e.dataTransfer.files]);
});
// Files copied in Explorer can be pasted.
addEventListener("paste", (e) => { if (!pairing() && devices.length === 1 && !devices[0].moving) send(devices[0], [...e.clipboardData.files]); });

// ---- Pages
function show() {
  const home = devices.length > 0 && !adding, before = pairing();
  $("home").hidden = !home;
  $("pair").hidden = home;
  $("back").hidden = !devices.length;
  $("hint").textContent = shares || me.kind === "phone" ? "Tap a device to send photos or files. Keep this page open." : "Click a device to send files, or drop them on it. Keep this page open.";
  if (home) { $("notice").hidden = true; typed(""); $("wrong").textContent = ""; return; }
  document.querySelector("details").open = false;
  if (!before || !until) { code(); say({ t: "code" }); }
}
function notice(text) { $("notice").textContent = text; $("notice").hidden = false; }
$("add").onclick = () => { adding = true; $("notice").hidden = true; show(); if (matchMedia("(pointer: fine)").matches) $("code").focus(); };
$("back").onclick = () => { adding = false; show(); };
addEventListener("keydown", (e) => { if (e.key === "Escape" && adding) $("back").click(); });

function typed(value) {
  value = value.replace(/\D/g, "").slice(0, 6);
  $("code").value = value;
  document.querySelectorAll(".slots span").forEach((c, i) => { c.textContent = value[i] ?? ""; c.classList.toggle("next", i === value.length); });
  return value;
}
function join(value) {
  joining = value;
  $("wrong").textContent = "";
  $("notice").hidden = true;
  say({ t: "join", code: value });
}
$("code").oninput = () => { const value = typed($("code").value); if (value.length === 6) join(value); else $("wrong").textContent = ""; };

/** The QR code opens this page with the code of the other device. */
function scanned() {
  const value = location.hash.slice(1);
  if (location.hash) history.replaceState(null, "", "/");
  if (/^\d{6}$/.test(value)) { typed(value); if (lobby?.readyState === WebSocket.OPEN) join(value); else joining = value; }
}
addEventListener("hashchange", scanned);

$("address").textContent = location.host;
typed("");
tidy();
scanned();
connect();
