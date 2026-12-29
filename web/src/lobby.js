// Where two devices meet. It gives one a code, and when the other types it, passes their
// connection details between them. Files never come here: they go from device to device.
import { DurableObject } from "cloudflare:workers";

const CODE_SECONDS = 120;
const WRONG_PER_MINUTE = 10;
const MAX_MESSAGE = 16 * 1024;
const MAX_PEERS = 16;

export default {
  fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname !== "/lobby") return new Response("Not found", { status: 404 });
    if (request.headers.get("Upgrade") !== "websocket") return new Response("Expected a WebSocket", { status: 426 });
    // Other sites cannot use the lobby from a visitor's browser.
    if (request.headers.get("Origin") !== url.origin) return new Response("Wrong origin", { status: 403 });
    return env.LOBBY.getByName("lobby").fetch(request);
  },
};

export class Lobby extends DurableObject {
  /** Wrong codes in this minute, by address. */
  wrong = new Map();
  minute = 0;

  fetch(request) {
    const [client, server] = Object.values(new WebSocketPair());
    this.ctx.acceptWebSocket(server);
    server.serializeAttachment({ id: crypto.randomUUID(), ip: request.headers.get("CF-Connecting-IP") ?? "", peers: [] });
    return new Response(null, { status: 101, webSocket: client });
  }

  webSocketMessage(ws, text) {
    if (typeof text !== "string" || text.length > MAX_MESSAGE) return ws.close(1009, "Too big");
    let m;
    try { m = JSON.parse(text); } catch { return ws.close(1007, "Not JSON"); }
    if (m?.t === "code") this.code(ws);
    else if (m?.t === "join") this.join(ws, m.code);
    else if (m?.t === "to") this.pass(ws, m.id, m.data);
  }

  /** All open sockets with what is known of each. */
  all() {
    return this.ctx.getWebSockets().filter((ws) => ws.readyState === WebSocket.OPEN).map((ws) => ({ ws, me: ws.deserializeAttachment() }));
  }

  code(ws) {
    const used = new Set(this.all().map((o) => o.me.code));
    let code;
    do code = String(crypto.getRandomValues(new Uint32Array(1))[0] % 1_000_000).padStart(6, "0"); while (used.has(code));
    ws.serializeAttachment({ ...ws.deserializeAttachment(), code, until: Date.now() + CODE_SECONDS * 1000 });
    ws.send(JSON.stringify({ t: "code", code, seconds: CODE_SECONDS }));
  }

  join(ws, code) {
    const me = ws.deserializeAttachment(), minute = Math.floor(Date.now() / 60_000);
    if (minute !== this.minute) { this.minute = minute; this.wrong.clear(); }
    const wrong = this.wrong.get(me.ip) ?? 0;
    if (wrong >= WRONG_PER_MINUTE) return ws.send(JSON.stringify({ t: "no", why: "many" }));
    const host = typeof code === "string" && /^\d{6}$/.test(code) && this.all().find((o) => o.me.code === code && o.me.until > Date.now());
    if (!host) {
      this.wrong.set(me.ip, wrong + 1);
      return ws.send(JSON.stringify({ t: "no", why: "wrong" }));
    }
    if (host.me.id === me.id) return ws.send(JSON.stringify({ t: "no", why: "own" }));
    if (host.me.peers.length >= MAX_PEERS || me.peers.length >= MAX_PEERS) return ws.send(JSON.stringify({ t: "no", why: "full" }));
    // A code works once.
    host.ws.serializeAttachment({ ...host.me, code: undefined, peers: [...host.me.peers, me.id] });
    ws.serializeAttachment({ ...me, peers: [...me.peers, host.me.id] });
    host.ws.send(JSON.stringify({ t: "peer", id: me.id, first: true }));
    ws.send(JSON.stringify({ t: "peer", id: host.me.id, first: false }));
  }

  /** Only passes messages between devices that paired. */
  pass(ws, id, data) {
    const me = ws.deserializeAttachment();
    if (!me.peers.includes(id)) return;
    this.all().find((o) => o.me.id === id && o.me.peers.includes(me.id))?.ws.send(JSON.stringify({ t: "from", id: me.id, data }));
  }

  webSocketClose(ws, code) {
    try { ws.close(code === 1005 || code === 1006 ? 1000 : code); } catch { /* It is closed already. */ }
  }
}
