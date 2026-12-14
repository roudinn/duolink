// DuoLink Cloud Node — Zero-dependency standalone server (Node.js 18+)
// Implements the exact same protocol as server/duolink-cloud/worker.js.
// Suitable for free Node hosts (Serv00, Render, Fly, VPS) or self-hosting.
// Run: PORT=8787 DATA_DIR=./data node server.mjs

import http from "node:http";
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";

const PORT = parseInt(process.env.PORT || "8787", 10);
const DATA_DIR = process.env.DATA_DIR || path.join(process.cwd(), "duolink-cloud-data");
const TOPIC_RE = /^[a-zA-Z0-9_-]{8,128}$/;
const PUBKEY_RE = /^[A-Za-z0-9_-]{43}$/;
const MAX_HTTP_BODY = 65536;
const MAX_WS_CTRL = 65536;
const MAX_WS_VOICE = 1500;
const MAX_TOPIC_ROWS = 500;
const MAX_SUB_TOPICS = 64;

fs.mkdirSync(DATA_DIR, { recursive: true });

const CORS = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
  "Access-Control-Allow-Headers": "Content-Type",
};

// Persistent per-topic ring buffer on disk (JSONL) + in-memory cache
const topicCache = new Map(); // topic -> Array<{ id, time, body }>
let nextId = Date.now();

function topicFile(topic) {
  return path.join(DATA_DIR, `${topic}.jsonl`);
}

function loadTopic(topic) {
  if (topicCache.has(topic)) return topicCache.get(topic);
  const f = topicFile(topic);
  let rows = [];
  if (fs.existsSync(f)) {
    const lines = fs.readFileSync(f, "utf8").split("\n").filter(Boolean);
    for (const line of lines) {
      try {
        rows.push(JSON.parse(line));
      } catch (_) {}
    }
    if (rows.length > MAX_TOPIC_ROWS) rows = rows.slice(-MAX_TOPIC_ROWS);
  }
  topicCache.set(topic, rows);
  return rows;
}

function storeMessage(topic, body) {
  const rows = loadTopic(topic);
  const time = Math.floor(Date.now() / 1000);
  const row = { id: ++nextId, time, body };
  rows.push(row);
  if (rows.length > MAX_TOPIC_ROWS) {
    rows.splice(0, rows.length - MAX_TOPIC_ROWS);
    fs.writeFileSync(topicFile(topic), rows.map((r) => JSON.stringify(r)).join("\n") + "\n");
  } else {
    fs.appendFileSync(topicFile(topic), JSON.stringify(row) + "\n");
  }
  return time;
}

function base64UrlEncode(buf) {
  return Buffer.from(buf).toString("base64").replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function base64UrlDecode(str) {
  const pad = "=".repeat((4 - (str.length % 4)) % 4);
  return Buffer.from((str + pad).replace(/-/g, "+").replace(/_/g, "/"), "base64");
}

// Minimal RFC 6455 WebSocket frame encoder/decoder (zero dependencies)
function wsEncode(opcode, payloadBuf) {
  const len = payloadBuf.length;
  let header;
  if (len < 126) {
    header = Buffer.alloc(2);
    header[0] = 0x80 | opcode;
    header[1] = len;
  } else if (len < 65536) {
    header = Buffer.alloc(4);
    header[0] = 0x80 | opcode;
    header[1] = 126;
    header.writeUInt16BE(len, 2);
  } else {
    header = Buffer.alloc(10);
    header[0] = 0x80 | opcode;
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(len), 2);
  }
  return Buffer.concat([header, payloadBuf]);
}

function wsSendText(client, str) {
  if (client.socket.destroyed) return;
  try {
    client.socket.write(wsEncode(0x1, Buffer.from(str, "utf8")));
  } catch (_) {}
}

function wsSendBinary(client, buf) {
  if (client.socket.destroyed) return;
  try {
    client.socket.write(wsEncode(0x2, buf));
  } catch (_) {}
}

const clients = new Set(); // Set<{ id, pubBytes, topics: Set<string>, socket, buf }>
const byPeerId = new Map(); // id -> Set<client>

function broadcastTopic(topic, time, message, exclude = null) {
  const payload = JSON.stringify({ t: "ev", topic, time, message });
  for (const c of clients) {
    if (c === exclude) continue;
    if (c.topics.has(topic)) wsSendText(c, payload);
  }
}

function handleWsFrame(client, opcode, data) {
  if (opcode === 0x8) {
    try {
      client.socket.end(wsEncode(0x8, Buffer.alloc(0)));
    } catch (_) {}
    return;
  }
  if (opcode === 0x9) {
    try {
      client.socket.write(wsEncode(0xa, data));
    } catch (_) {}
    return;
  }
  if (opcode === 0x2) {
    if (data.length < 1 + 32 + 28) return;
    const kind = data[0];
    if (kind !== 1 && kind !== 2) return;
    if (kind === 2 && data.length > MAX_WS_VOICE) return;
    if (kind === 1 && data.length > MAX_WS_CTRL) return;

    const destB64 = base64UrlEncode(data.subarray(1, 33));
    const targets = byPeerId.get(destB64);
    if (!targets || targets.size === 0) return;

    const out = Buffer.allocUnsafe(data.length);
    out[0] = kind;
    client.pubBytes.copy(out, 1);
    data.copy(out, 33, 33);
    for (const t of targets) wsSendBinary(t, out);
    return;
  }
  if (opcode === 0x1) {
    if (data.length > MAX_HTTP_BODY + 512) return;
    let msg;
    try {
      msg = JSON.parse(data.toString("utf8"));
    } catch (_) {
      return;
    }
    if (!msg || typeof msg.t !== "string") return;
    if (msg.t === "ping") {
      wsSendText(client, '{"t":"pong"}');
      return;
    }
    if (msg.t === "sub" && Array.isArray(msg.topics)) {
      client.topics.clear();
      for (const t of msg.topics) {
        if (typeof t === "string" && TOPIC_RE.test(t)) {
          client.topics.add(t);
          if (client.topics.size >= MAX_SUB_TOPICS) break;
        }
      }
      wsSendText(client, JSON.stringify({ t: "sub_ok", count: client.topics.size }));
      return;
    }
    if (msg.t === "pub" && typeof msg.topic === "string" && typeof msg.body === "string") {
      if (!TOPIC_RE.test(msg.topic) || !msg.body.length || msg.body.length > MAX_HTTP_BODY) return;
      const time = storeMessage(msg.topic, msg.body);
      broadcastTopic(msg.topic, time, msg.body, client);
    }
  }
}

const server = http.createServer((req, res) => {
  if (req.method === "OPTIONS") {
    res.writeHead(204, CORS);
    res.end();
    return;
  }

  const url = new URL(req.url || "/", `http://${req.headers.host || "localhost"}`);
  const p = url.pathname.replace(/\/+$/, "") || "/";

  if (p === "/" || p === "/health") {
    res.writeHead(200, { "Content-Type": "application/json", ...CORS });
    res.end(JSON.stringify({ ok: true, service: "duolink-cloud-node", version: "1.0.0" }));
    return;
  }

  const getMatch = p.match(/^\/([a-zA-Z0-9_-]{8,128})\/json$/);
  if (req.method === "GET" && getMatch) {
    const topic = getMatch[1];
    const sinceParam = url.searchParams.get("since") || "all";
    let sinceTs = 0;
    if (sinceParam !== "all") {
      const parsed = parseInt(sinceParam, 10);
      if (!Number.isNaN(parsed) && parsed > 0) sinceTs = parsed;
    }
    const rows = loadTopic(topic).filter((r) => r.time >= sinceTs).slice(-200);
    const ndjson = rows
      .map((r) =>
        JSON.stringify({ id: String(r.id), time: r.time, event: "message", topic, message: r.body })
      )
      .join("\n");
    res.writeHead(200, { "Content-Type": "application/x-ndjson; charset=utf-8", ...CORS });
    res.end(ndjson ? ndjson + "\n" : "");
    return;
  }

  const postMatch = p.match(/^\/([a-zA-Z0-9_-]{8,128})$/);
  if (req.method === "POST" && postMatch) {
    const topic = postMatch[1];
    const chunks = [];
    let total = 0;
    req.on("data", (chunk) => {
      total += chunk.length;
      if (total <= MAX_HTTP_BODY) chunks.push(chunk);
    });
    req.on("end", () => {
      if (total === 0 || total > MAX_HTTP_BODY) {
        res.writeHead(413, CORS);
        res.end("invalid payload size");
        return;
      }
      const body = Buffer.concat(chunks).toString("utf8");
      const time = storeMessage(topic, body);
      broadcastTopic(topic, time, body);
      res.writeHead(200, { "Content-Type": "application/json", ...CORS });
      res.end(JSON.stringify({ ok: true, topic, time }));
    });
    return;
  }

  res.writeHead(404, CORS);
  res.end("not found");
});

server.on("upgrade", (req, socket) => {
  const url = new URL(req.url || "/", `http://${req.headers.host || "localhost"}`);
  const id = url.searchParams.get("id") || "";
  const key = req.headers["sec-websocket-key"];
  if (url.pathname !== "/ws" || !PUBKEY_RE.test(id) || !key) {
    socket.write("HTTP/1.1 400 Bad Request\r\n\r\n");
    socket.destroy();
    return;
  }
  const pubBytes = base64UrlDecode(id);
  if (pubBytes.length !== 32) {
    socket.destroy();
    return;
  }

  const accept = crypto
    .createHash("sha1")
    .update(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11")
    .digest("base64");

  socket.write(
    "HTTP/1.1 101 Switching Protocols\r\n" +
      "Upgrade: websocket\r\n" +
      "Connection: Upgrade\r\n" +
      `Sec-WebSocket-Accept: ${accept}\r\n\r\n`
  );

  const client = { id, pubBytes, topics: new Set(), socket, buf: Buffer.alloc(0) };
  clients.add(client);
  if (!byPeerId.has(id)) byPeerId.set(id, new Set());
  byPeerId.get(id).add(client);

  const cleanup = () => {
    clients.delete(client);
    const set = byPeerId.get(id);
    if (set) {
      set.delete(client);
      if (set.size === 0) byPeerId.delete(id);
    }
  };
  socket.on("close", cleanup);
  socket.on("error", cleanup);

  socket.on("data", (chunk) => {
    client.buf = Buffer.concat([client.buf, chunk]);
    while (client.buf.length >= 2) {
      const b0 = client.buf[0];
      const b1 = client.buf[1];
      const opcode = b0 & 0x0f;
      const masked = (b1 & 0x80) !== 0;
      let len = b1 & 0x7f;
      let offset = 2;
      if (len === 126) {
        if (client.buf.length < 4) break;
        len = client.buf.readUInt16BE(2);
        offset = 4;
      } else if (len === 127) {
        if (client.buf.length < 10) break;
        len = Number(client.buf.readBigUInt64BE(2));
        offset = 10;
      }
      if (len > MAX_HTTP_BODY + 1024) {
        socket.destroy();
        return;
      }
      const need = offset + (masked ? 4 : 0) + len;
      if (client.buf.length < need) break;
      let payload = client.buf.subarray(offset + (masked ? 4 : 0), need);
      if (masked) {
        const mask = client.buf.subarray(offset, offset + 4);
        const unmasked = Buffer.allocUnsafe(len);
        for (let i = 0; i < len; i++) unmasked[i] = payload[i] ^ mask[i & 3];
        payload = unmasked;
      }
      client.buf = client.buf.subarray(need);
      handleWsFrame(client, opcode, payload);
    }
  });
});

server.listen(PORT, () => {
  console.log(`DuoLink Cloud Node listening on :${PORT} (data: ${DATA_DIR})`);
});
