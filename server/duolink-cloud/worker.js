// DuoLink Cloud — Zero-knowledge Always-On Mailbox, Server Sync & E2E Relay
// Runs 100% on Cloudflare Workers Free Plan (Workers + D1 SQLite + SQLite-backed Durable Objects).
// All payloads (mail, server events, voice/control relay frames) are E2E-encrypted by DuoLink clients.

const TOPIC_RE = /^[a-zA-Z0-9_-]{8,128}$/;
const PUBKEY_RE = /^[A-Za-z0-9_-]{43}$/;
const MAX_HTTP_BODY = 65536;
const MAX_WS_CTRL = 65536;
const MAX_WS_VOICE = 1500;
const MAX_TOPIC_ROWS = 500;
const MAX_SUB_TOPICS = 64;

const CORS_HEADERS = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
  "Access-Control-Allow-Headers": "Content-Type",
};

function base64UrlEncode(bytes) {
  let bin = "";
  for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
  return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function base64UrlDecode(str) {
  const pad = "=".repeat((4 - (str.length % 4)) % 4);
  const b64 = (str + pad).replace(/-/g, "+").replace(/_/g, "/");
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

async function storeMessage(db, topic, body) {
  const now = Math.floor(Date.now() / 1000);
  await db
    .prepare("INSERT INTO messages (topic, time, body) VALUES (?, ?, ?)")
    .bind(topic, now, body)
    .run();

  // Keep per-topic history bounded so D1 stays tiny and fast indefinitely.
  if (Math.random() < 0.1) {
    await db
      .prepare(
        `DELETE FROM messages WHERE topic = ? AND id NOT IN (
          SELECT id FROM messages WHERE topic = ? ORDER BY id DESC LIMIT ?
        )`
      )
      .bind(topic, topic, MAX_TOPIC_ROWS)
      .run();
  }
  return now;
}

export default {
  async fetch(request, env, ctx) {
    if (request.method === "OPTIONS") {
      return new Response(null, { status: 204, headers: CORS_HEADERS });
    }

    const url = new URL(request.url);
    const path = url.pathname.replace(/\/+$/, "") || "/";

    if (path === "/" || path === "/health") {
      return new Response(
        JSON.stringify({ ok: true, service: "duolink-cloud", version: "1.0.0" }),
        {
          status: 200,
          headers: { "Content-Type": "application/json", ...CORS_HEADERS },
        }
      );
    }

    // Real-time WebSocket endpoint: /ws?id=<32-byte-pubkey-base64url>
    if (path === "/ws") {
      const id = url.searchParams.get("id") || "";
      if (!PUBKEY_RE.test(id)) {
        return new Response("invalid id", { status: 400, headers: CORS_HEADERS });
      }
      const hub = env.HUB.get(env.HUB.idFromName("global"));
      return hub.fetch(request);
    }

    // ntfy-compatible HTTP GET: /{topic}/json?poll=1&since=<ts|all>
    const getMatch = path.match(/^\/([a-zA-Z0-9_-]{8,128})\/json$/);
    if (request.method === "GET" && getMatch) {
      const topic = getMatch[1];
      const sinceParam = url.searchParams.get("since") || "all";
      let sinceTs = 0;
      if (sinceParam !== "all") {
        const parsed = parseInt(sinceParam, 10);
        if (!Number.isNaN(parsed) && parsed > 0) sinceTs = parsed;
      }

      const { results } = await env.DB.prepare(
        `SELECT id, time, body FROM messages
         WHERE topic = ? AND time >= ?
         ORDER BY id DESC LIMIT 200`
      )
        .bind(topic, sinceTs)
        .all();

      const ordered = (results || []).reverse();
      // Keep GET response <= 11.5 KB so ISP middleboxes that stall Cloudflare TCP at 16 KB
      // never cut history sync short (newest messages are always preserved).
      const MAX_GET_BYTES = 11500;
      const picked = [];
      let totalBytes = 0;
      for (let i = ordered.length - 1; i >= 0; i--) {
        const r = ordered[i];
        const line = JSON.stringify({
          id: String(r.id),
          time: r.time,
          event: "message",
          topic,
          message: r.body,
        });
        if (picked.length > 0 && totalBytes + line.length + 1 > MAX_GET_BYTES) break;
        picked.push(line);
        totalBytes += line.length + 1;
      }
      const ndjson = picked.reverse().join("\n");

      return new Response(ndjson ? ndjson + "\n" : "", {
        status: 200,
        headers: {
          "Content-Type": "application/x-ndjson; charset=utf-8",
          "Cache-Control": "no-store",
          ...CORS_HEADERS,
        },
      });
    }

    // ntfy-compatible HTTP POST: /{topic}
    const postMatch = path.match(/^\/([a-zA-Z0-9_-]{8,128})$/);
    if (request.method === "POST" && postMatch) {
      const topic = postMatch[1];
      const body = await request.text();
      if (!body || body.length > MAX_HTTP_BODY) {
        return new Response("invalid payload size", { status: 413, headers: CORS_HEADERS });
      }

      const time = await storeMessage(env.DB, topic, body);

      // Live-push to any subscribed WebSocket clients in ~50ms.
      const hub = env.HUB.get(env.HUB.idFromName("global"));
      ctx.waitUntil(
        hub.fetch("https://hub.internal/push", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ topic, time, message: body }),
        })
      );

      return new Response(JSON.stringify({ ok: true, topic, time }), {
        status: 200,
        headers: { "Content-Type": "application/json", ...CORS_HEADERS },
      });
    }

    return new Response("not found", { status: 404, headers: CORS_HEADERS });
  },
};

export class RelayHub {
  constructor(ctx, env) {
    this.ctx = ctx;
    this.env = env;
  }

  async fetch(request) {
    const url = new URL(request.url);

    // Internal broadcast trigger from HTTP POST /{topic}
    if (url.pathname === "/push" && request.method === "POST") {
      try {
        const { topic, time, message } = await request.json();
        this.broadcastTopic(topic, time, message);
      } catch (_) {}
      return new Response("ok", { status: 200 });
    }

    // WebSocket upgrade
    if (request.headers.get("Upgrade") !== "websocket") {
      return new Response("expected websocket", { status: 426 });
    }

    const id = url.searchParams.get("id") || "";
    if (!PUBKEY_RE.test(id)) {
      return new Response("invalid id", { status: 400 });
    }

    const pair = new WebSocketPair();
    const [client, server] = Object.values(pair);

    // Hibernation API: idle sockets consume zero CPU/duration quota.
    this.ctx.acceptWebSocket(server, ["id:" + id]);
    server.serializeAttachment({ id, topics: [] });

    return new Response(null, { status: 101, webSocket: client });
  }

  broadcastTopic(topic, time, message, excludeWs = null) {
    const payload = JSON.stringify({ t: "ev", topic, time, message });
    for (const ws of this.ctx.getWebSockets()) {
      if (ws === excludeWs) continue;
      const att = ws.deserializeAttachment();
      if (att && Array.isArray(att.topics) && att.topics.includes(topic)) {
        try {
          ws.send(payload);
        } catch (_) {}
      }
    }
  }

  async webSocketMessage(ws, message) {
    const att = ws.deserializeAttachment() || { id: "", topics: [] };

    // 1. Binary E2E Relay Frame:
    //    Client -> Hub: [kind:1][dest_pubkey:32][nonce:12][aead_ciphertext]
    //    Hub -> Target: [kind:1][src_pubkey:32][nonce:12][aead_ciphertext]
    if (message instanceof ArrayBuffer || ArrayBuffer.isView(message)) {
      const bytes =
        message instanceof ArrayBuffer
          ? new Uint8Array(message)
          : new Uint8Array(message.buffer, message.byteOffset, message.byteLength);

      if (bytes.length < 1 + 32 + 28) return;
      const kind = bytes[0];
      if (kind !== 1 && kind !== 2) return;
      if (kind === 2 && bytes.length > MAX_WS_VOICE) return;
      if (kind === 1 && bytes.length > MAX_WS_CTRL) return;
      if (!PUBKEY_RE.test(att.id)) return;

      const destB64 = base64UrlEncode(bytes.subarray(1, 33));
      const targets = this.ctx.getWebSockets("id:" + destB64);
      if (!targets || targets.length === 0) return;

      const srcPub = base64UrlDecode(att.id);
      if (srcPub.length !== 32) return;

      const out = new Uint8Array(bytes.length);
      out[0] = kind;
      out.set(srcPub, 1);
      out.set(bytes.subarray(33), 33);

      for (const target of targets) {
        try {
          target.send(out);
        } catch (_) {}
      }
      return;
    }

    // 2. JSON Control Frames (ping, sub, pub)
    if (typeof message !== "string" || message.length > MAX_HTTP_BODY + 512) return;
    let msg;
    try {
      msg = JSON.parse(message);
    } catch (_) {
      return;
    }
    if (!msg || typeof msg.t !== "string") return;

    if (msg.t === "ping") {
      try {
        ws.send('{"t":"pong"}');
      } catch (_) {}
      return;
    }

    if (msg.t === "sub" && Array.isArray(msg.topics)) {
      const clean = [];
      for (const t of msg.topics) {
        if (typeof t === "string" && TOPIC_RE.test(t) && !clean.includes(t)) {
          clean.push(t);
          if (clean.length >= MAX_SUB_TOPICS) break;
        }
      }
      ws.serializeAttachment({ id: att.id, topics: clean });
      try {
        ws.send(JSON.stringify({ t: "sub_ok", count: clean.length }));
      } catch (_) {}
      return;
    }

    if (msg.t === "pub" && typeof msg.topic === "string" && typeof msg.body === "string") {
      if (!TOPIC_RE.test(msg.topic) || msg.body.length === 0 || msg.body.length > MAX_HTTP_BODY) {
        return;
      }
      const time = await storeMessage(this.env.DB, msg.topic, msg.body);
      this.broadcastTopic(msg.topic, time, msg.body, ws);
    }
  }

  webSocketClose(ws) {
    try {
      ws.close();
    } catch (_) {}
  }

  webSocketError(ws) {
    try {
      ws.close();
    } catch (_) {}
  }
}
