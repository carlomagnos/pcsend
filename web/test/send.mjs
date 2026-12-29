// Pairs two browsers through a local lobby and sends real files between them.
import { spawn, execFileSync } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { createReadStream, mkdirSync, mkdtempSync, rmSync, writeFileSync, openSync, writeSync, closeSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import assert from "node:assert/strict";
import { chromium, webkit, devices } from "playwright";

const PORT = 8799, URL_ = `http://localhost:${PORT}/`;
const BIG = Number(process.env.BIG_MB ?? 200);
const dir = mkdtempSync(join(tmpdir(), "pcsend-web-")), shots = process.env.SHOTS;
if (shots) mkdirSync(shots, { recursive: true });
const hash = (path) => new Promise((done, no) => { const h = createHash("sha256"); createReadStream(path).on("data", (d) => h.update(d)).on("end", () => done(h.digest("hex"))).on("error", no); });
const file = (name, mb) => {
  const path = join(dir, name), fd = openSync(path, "w");
  if (mb >= 1) for (let i = 0; i < mb; i++) writeSync(fd, randomBytes(1 << 20)); else writeSync(fd, randomBytes(Math.round(mb * (1 << 20))));
  closeSync(fd);
  return path;
};
const server = spawn(process.execPath, ["node_modules/wrangler/bin/wrangler.js", "dev", "--ip", "127.0.0.1", "--port", String(PORT), "--persist-to", join(dir, "state")], { stdio: ["ignore", "pipe", "pipe"], env: { ...process.env, WRANGLER_SEND_METRICS: "false" } });
let log = "";
server.stdout.on("data", (d) => { log += d; });
server.stderr.on("data", (d) => { log += d; });
const browsers = [];
let failed = 0;
const check = async (name, f) => { const t = performance.now(); try { const more = await f(); console.log(`ok    ${name}${more ? `, ${more}` : ""} (${((performance.now() - t) / 1000).toFixed(1)} s)`); } catch (e) { failed++; console.log(`FAIL  ${name}\n${e.message}`); } };

try {
  for (let i = 0; ; i++) {
    if (await fetch(URL_).then((r) => r.ok, () => false)) break;
    if (i > 60) throw new Error(`no server\n${log}`);
    await new Promise((r) => setTimeout(r, 500));
  }
  const args = ["--disable-features=WebRtcHideLocalIpsWithMdns"];
  const [a, b] = await Promise.all([chromium.launch({ args }), chromium.launch({ args })]);
  browsers.push(a, b);
  const errors = [];
  const open = async (browser, options, url = URL_) => {
    const page = await (await browser.newContext({ acceptDownloads: true, ...options })).newPage();
    page.on("pageerror", (e) => errors.push(e.message));
    page.on("console", (m) => m.type() === "error" && errors.push(m.text()));
    await page.goto(url);
    return page;
  };
  const code = async (page) => { await page.waitForFunction(() => /^\d{3} \d{3}$/.test(document.getElementById("digits").textContent)); return (await page.textContent("#digits")).replace(" ", ""); };
  const state = (page, text) => page.waitForFunction((t) => document.querySelector(".state")?.textContent.includes(t), text, { timeout: 60_000 });
  const got = (page, n) => new Promise((done) => { const all = []; const f = (d) => { all.push(d); if (all.length === n) { page.off("download", f); done(all); } }; page.on("download", f); });
  const pc = await open(a, { viewport: { width: 1366, height: 768 } });
  let phone, first;

  await check("a wrong code is refused", async () => {
    first = await code(pc);
    const other = await open(b);
    await code(other);
    await other.fill("#code", first === "000000" ? "000001" : "000000");
    await other.waitForFunction(() => document.getElementById("wrong").textContent.includes("isn’t right"));
    await other.context().close();
  });
  if (shots) await pc.screenshot({ path: join(shots, "pair-pc.png") });
  await check("scanning the QR code pairs both", async () => {
    phone = await open(b, { viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true, userAgent: devices["iPhone 15"].userAgent }, `${URL_}#${first}`);
    await Promise.all([state(pc, "Connected"), state(phone, "Connected")]);
    assert.equal(await pc.textContent(".name"), "iPhone");
    assert.equal(await phone.textContent(".name"), "Windows PC");
    assert.equal(new URL(phone.url()).hash, "");
  });
  await check("a code works once", async () => {
    const other = await open(b);
    await code(other);
    await other.fill("#code", first);
    await other.waitForFunction(() => document.getElementById("wrong").textContent.includes("isn’t right"));
    await other.context().close();
  });
  const small = [file("photo ñ.jpg", 3.3), file("empty.txt", 0), file("notes.md", 0.01)];
  await check("phone to PC: three files, one of them empty", async () => {
    const waiting = got(pc, 3);
    await phone.setInputFiles("#files", []);
    await phone.locator(".hit").click().catch(() => {});
    await phone.setInputFiles("#files", small);
    const downloads = await waiting;
    for (const d of downloads) {
      const source = small.find((p) => p.endsWith(d.suggestedFilename()));
      assert(source, d.suggestedFilename());
      assert.equal(await hash(await d.path()), await hash(source));
    }
    await state(phone, "3 files sent");
  });
  await check("PC to phone: it waits for Save", async () => {
    await pc.evaluate(() => { HTMLInputElement.prototype.click = () => {}; });
    await pc.locator(".hit").click();
    await pc.setInputFiles("#files", small[0]);
    await phone.waitForSelector(".extra button:has-text('Save')");
    if (shots) await phone.screenshot({ path: join(shots, "save-phone.png") });
    const waiting = got(phone, 1);
    await phone.click(".extra button");
    assert.equal(await hash(await (await waiting)[0].path()), await hash(small[0]));
  });
  const big = file("big.bin", BIG);
  await check(`${BIG} MB arrives whole`, async () => {
    const waiting = got(pc, 1), start = performance.now();
    await phone.setInputFiles("#files", big);
    if (shots) {
      await pc.waitForFunction(() => parseInt(document.querySelector(".percent").textContent) > 40);
      await Promise.all([pc.screenshot({ path: join(shots, "receiving-pc.png") }), phone.screenshot({ path: join(shots, "sending-phone.png") })]);
    }
    const [d] = await waiting, seconds = (performance.now() - start) / 1000;
    assert.equal(await hash(await d.path()), await hash(big));
    return `${(BIG * 1.048576 / seconds).toFixed(0)} MB/s`;
  });
  await check("either side can stop, and it still works after", async () => {
    for (const [from, to, who] of [[phone, pc, pc], [phone, pc, phone]]) {
      await state(from, "Connected");
      await from.setInputFiles("#files", big);
      await who.waitForSelector(".moving .extra button");
      await who.click(".moving .extra button");
      await Promise.all([from, to].map((p) => p.waitForFunction(() => !document.querySelector(".moving"))));
    }
    const waiting = got(pc, 1);
    await phone.setInputFiles("#files", small[2]);
    assert.equal(await hash(await (await waiting)[0].path()), await hash(small[2]));
  });
  await check("both sending at once keeps them connected", async () => {
    await Promise.all([phone.setInputFiles("#files", small[0]), pc.setInputFiles("#files", small[2])]);
    await new Promise((r) => setTimeout(r, 1500));
    assert.equal(await pc.locator(".device").count(), 1);
    assert.equal(await pc.locator(".moving").count(), 0);
  });
  if (shots) {
    await pc.screenshot({ path: join(shots, "home-pc.png") });
    await pc.emulateMedia({ colorScheme: "dark" });
    await pc.screenshot({ path: join(shots, "home-dark.png") });
    await pc.emulateMedia({ colorScheme: "light" });
  }
  await check("closing one page disconnects the other", async () => {
    await phone.close();
    await pc.waitForSelector("#pair:not([hidden])");
    assert.match(await pc.textContent("#notice"), /iPhone disconnected/);
  });
  await check("other sites cannot use the lobby", async () => {
    const status = execFileSync("curl", ["-s", "-o", process.platform === "win32" ? "NUL" : "/dev/null", "-w", "%{http_code}", "--http1.1", "-H", "Upgrade: websocket", "-H", "Connection: Upgrade", "-H", "Sec-WebSocket-Version: 13", "-H", "Sec-WebSocket-Key: dGVzdA==", "-H", "Origin: https://example.com", `${URL_}lobby`]).toString();
    assert.equal(status, "403");
  });
  await check("nothing overflows from 320 to 2560 wide", async () => {
    for (const [width, height] of [[320, 568], [390, 844], [768, 1024], [844, 390], [1440, 900], [2560, 1440]]) {
      await pc.setViewportSize({ width, height });
      assert(await pc.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `${width}`);
      if (shots) await pc.screenshot({ path: join(shots, `pair-${width}.png`), fullPage: true });
    }
  });
  await check("no errors in the pages", () => assert.deepEqual(errors, []));
  await check("the page opens in WebKit", async () => {
    const w = await webkit.launch({ executablePath: process.env.WEBKIT || undefined });
    browsers.push(w);
    const page = await w.newPage();
    await page.goto(URL_);
    return `WebRTC there: ${await page.evaluate(() => typeof RTCPeerConnection !== "undefined")}`;
  });
} catch (e) {
  failed++;
  console.log(e.stack);
} finally {
  await Promise.all(browsers.map((b) => b.close()));
  if (process.platform === "win32") { try { execFileSync("taskkill", ["/pid", String(server.pid), "/t", "/f"], { stdio: "ignore" }); } catch { /* It ended. */ } } else server.kill();
  await new Promise((r) => setTimeout(r, 500));
  rmSync(dir, { recursive: true, force: true, maxRetries: 5 });
}
process.exit(failed ? 1 : 0);
