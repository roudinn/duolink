"use strict";

const $ = (id) => document.getElementById(id);
const send = (action, fields = {}) => window.ipc.postMessage(JSON.stringify({ action, ...fields }));
const settings = $("settings");
const guestCode = $("guest-code");
const NUMBERS = ["width", "height", "fps", "bitrate"];
const FLAGS = ["yuv444", "hdr", "windowed", "stats", "smooth", "software_decode"];
const STORE = "duolink.video.v1";
const NICK = /^[A-Za-z0-9_.-]{3,16}$/;

let state;
let view = "play";
let confirmRemove = null;
let toastTimer;
let pendingPlayState;
let guestWasLive = false;
const main = document.querySelector("main");
const reduceMotion = window.matchMedia("(prefers-reduced-motion: reduce)");
// Wide windows show the friends panel beside the main area at all times.
const wideQuery = window.matchMedia("(min-width: 721px)");
const wide = () => wideQuery.matches;

const HOST = {
  working: "Создаём лобби",
  invite: "Лобби",
  live: "В игре",
  stopping: "Завершаем",
};
const GUEST = {
  working: "Подключаемся",
  live: "В игре",
  stopping: "Отключаемся",
};

const text = (id, value) => { const el = $(id); if (el.textContent !== value) el.textContent = value; };
const show = (id, on) => { $(id).hidden = !on; };
const initial = (name) => [...(name || "?")][0];

function avatar(el, name, peerId) {
  const ver = peerId ? state?.avatars?.[peerId] : null;
  if (ver) {
    const key = `${peerId}:${ver}`;
    if (el.dataset.avVer !== key) {
      el.dataset.avVer = key;
      el.style.backgroundImage = `url("/av/${encodeURIComponent(peerId)}?v=${ver}")`;
    }
    el.classList.add("has-photo");
    if (el.textContent !== "") el.textContent = "";
  } else {
    if (el.dataset.avVer) {
      delete el.dataset.avVer;
      el.style.backgroundImage = "";
    }
    el.classList.remove("has-photo");
    const ch = initial(name);
    if (el.textContent !== ch) el.textContent = ch;
  }
}

function avatarsKey(map) {
  if (!map) return "";
  return Object.keys(map).sort().map((k) => `${k}:${map[k]}`).join(",");
}

/* ---------------- pinned friends & groups ---------------- */

const PINNED_KEY = "duolink.pinned.v1";
const pinnedChats = new Set((() => {
  try {
    const raw = JSON.parse(localStorage.getItem(PINNED_KEY) || "[]");
    return Array.isArray(raw) ? raw.filter((x) => typeof x === "string") : [];
  } catch {
    return [];
  }
})());

function savePinnedChats() {
  try { localStorage.setItem(PINNED_KEY, JSON.stringify([...pinnedChats])); } catch {}
}

function pinnedKey() {
  return [...pinnedChats].sort().join(",");
}

function makePinBadge() {
  const s = document.createElement("span");
  s.className = "pin-badge";
  s.title = pick("Закреплено", "Pinned");
  s.innerHTML = '<svg aria-hidden="true"><use href="#i-pin"/></svg>';
  return s;
}

/* ---------------- Discord-style avatar-tinted call cards ---------------- */

const tileTintCache = new Map();
const tileTintPending = new Set();

function fallbackTintForId(peerId) {
  let h = 2166136261;
  const s = String(peerId || "duolink");
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 16777619);
  }
  const hue = (h >>> 0) % 360;
  return `hsl(${hue} 12% 18%)`;
}

function avatarTint(r, g, b) {
  const rf = r / 255;
  const gf = g / 255;
  const bf = b / 255;
  const max = Math.max(rf, gf, bf);
  const min = Math.min(rf, gf, bf);
  const d = max - min;
  let h = 0;
  if (d > 1e-4) {
    if (max === rf) h = ((gf - bf) / d + (gf < bf ? 6 : 0)) * 60;
    else if (max === gf) h = ((bf - rf) / d + 2) * 60;
    else h = ((rf - gf) / d + 4) * 60;
  }
  const l = (max + min) / 2;
  const s = d === 0 ? 0 : d / (1 - Math.abs(2 * l - 1));
  // Soft matte Discord-like tint: preserves the avatar's hue while keeping white text crisp.
  const outS = Math.round(Math.max(8, Math.min(36, s * 68)) );
  const outL = Math.round(Math.max(24, Math.min(42, l * 46 + 16)));
  return `hsl(${Math.round(h)} ${outS}% ${outL}%)`;
}

function extractImageTint(img) {
  const size = 16;
  const canvas = document.createElement("canvas");
  canvas.width = size;
  canvas.height = size;
  const ctx = canvas.getContext("2d", { willReadFrequently: true });
  if (!ctx) return null;
  ctx.drawImage(img, 0, 0, size, size);
  const data = ctx.getImageData(0, 0, size, size).data;
  let rSum = 0, gSum = 0, bSum = 0, wSum = 0;
  for (let i = 0; i < data.length; i += 4) {
    const a = data[i + 3];
    if (a < 120) continue;
    const r = data[i], g = data[i + 1], b = data[i + 2];
    const max = Math.max(r, g, b);
    const min = Math.min(r, g, b);
    // Weight colourful pixels higher than pure black/white backgrounds so the tile matches
    // the avatar's real colour mood like Discord.
    const chroma = (max - min) / 255;
    const lum = (max + min) / 510;
    const edgeWeight = (lum > 0.08 && lum < 0.94) ? 1.0 : 0.25;
    const w = (0.35 + chroma * 2.2) * edgeWeight;
    rSum += r * w;
    gSum += g * w;
    bSum += b * w;
    wSum += w;
  }
  if (wSum <= 0) return null;
  return avatarTint(rSum / wSum, gSum / wSum, bSum / wSum);
}

function applyCardTint(card, peerId, ver) {
  const key = `${peerId}:${ver || "none"}`;
  if (card.dataset.tintKey === key) return;
  card.dataset.tintKey = key;
  if (!ver) {
    card.style.setProperty("--card-bg", fallbackTintForId(peerId));
    return;
  }
  const cached = tileTintCache.get(key);
  if (cached) {
    card.style.setProperty("--card-bg", cached);
    return;
  }
  card.style.setProperty("--card-bg", fallbackTintForId(peerId));
  if (tileTintPending.has(key)) return;
  tileTintPending.add(key);
  const img = new Image();
  img.onload = () => {
    tileTintPending.delete(key);
    let color = null;
    try { color = extractImageTint(img); } catch {}
    const resolved = color || fallbackTintForId(peerId);
    tileTintCache.set(key, resolved);
    for (const el of document.querySelectorAll(`.call-card[data-peer-id="${peerId}"], .profile-banner[data-peer-id="${peerId}"]`)) {
      if (el.dataset.tintKey === key) {
        el.style.setProperty("--card-bg", resolved);
      }
    }
  };
  img.onerror = () => {
    tileTintPending.delete(key);
  };
  img.src = `/av/${encodeURIComponent(peerId)}?v=${encodeURIComponent(ver)}`;
}

function line(id, message, error = false) {
  const el = $(id);
  text(id, message);
  show(id, Boolean(message));
  el.classList.toggle("error", error);
  el.setAttribute("role", error ? "alert" : "status");
}

/* ---------------- video preferences ---------------- */

function options() {
  const out = { codec: $("codec").value };
  for (const id of NUMBERS) out[id] = $(id).value.trim();
  for (const id of FLAGS) out[id] = $(id).checked;
  return out;
}

function validateVideoField(id) {
  const el = $(id);
  const raw = el.value.trim();
  if (!raw) {
    el.removeAttribute("aria-invalid");
    return;
  }
  const n = Number(raw);
  let valid = /^\d+$/.test(raw) && Number.isSafeInteger(n) && n > 0;
  if (valid && (id === "width" || id === "height")) valid = n % 2 === 0;
  if (valid && id === "bitrate") valid = n <= 500;
  if (valid) el.removeAttribute("aria-invalid");
  else el.setAttribute("aria-invalid", "true");
}

function save() {
  for (const id of NUMBERS) validateVideoField(id);
  try { localStorage.setItem(STORE, JSON.stringify(options())); } catch { /* unavailable */ }
  if (state?.guest.videoError) send("clear_video_error");
}

function restore() {
  let saved = null;
  try { saved = JSON.parse(localStorage.getItem(STORE) || "null"); } catch { /* ignore */ }
  if (!saved) return;
  for (const id of NUMBERS) if (typeof saved[id] === "string") $(id).value = saved[id];
  for (const id of FLAGS) $(id).checked = Boolean(saved[id]);
  if ([...$("codec").options].some((o) => o.value === saved.codec)) $("codec").value = saved.codec;
}

/* ---------------- views ---------------- */

function go(next) {
  view = next;
  confirmRemove = null;
  if (state) render(state);
  main.scrollTop = 0;
  if (settings.open) return;
  const target = next === "friends" && !wide() ? "friends-title" :
    !$("host-live").hidden ? "host-title" : !$("guest-live").hidden ? "guest-title" :
      !$("prepare").hidden ? "setup-title" : "host-start";
  $(target).focus();
}

function activeServerObj(next) {
  if (!next?.activeServer) return null;
  return (next.servers || []).find((s) => s.id === next.activeServer) || null;
}

function findServerChannel(next, chatId) {
  if (!chatId || !chatId.startsWith("srv:")) return null;
  const rest = chatId.slice(4);
  const idx = rest.indexOf(":");
  if (idx <= 0) return null;
  const sid = rest.slice(0, idx);
  const cid = rest.slice(idx + 1);
  const server = (next?.servers || []).find((s) => s.id === sid);
  const channel = server?.channels?.find((c) => c.id === cid);
  return server && channel ? { server, channel } : null;
}

function serverMonogram(name) {
  const parts = String(name || "?").trim().split(/\s+/).filter(Boolean);
  if (parts.length >= 2) {
    return ([...parts[0]][0] + [...parts[1]][0]).toUpperCase();
  }
  const chars = [...(parts[0] || "?")];
  return (chars[0] + (chars[1] || "")).toUpperCase();
}

function formatVoiceTimer(startedAtSec) {
  if (!startedAtSec) return "";
  const elapsed = Math.max(0, Math.floor(Date.now() / 1000) - Number(startedAtSec));
  const h = Math.floor(elapsed / 3600);
  const m = Math.floor((elapsed % 3600) / 60);
  const s = elapsed % 60;
  const pad = (n) => String(n).padStart(2, "0");
  return h > 0 ? `${pad(h)}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
}

setInterval(() => {
  if (document.visibilityState !== "visible") return;
  for (const el of document.querySelectorAll(".voice-ch-timer[data-voice-since]")) {
    const t = formatVoiceTimer(el.dataset.voiceSince);
    if (el.textContent !== t) el.textContent = t;
  }
}, 1000);

function renderViews(next) {
  const inChat = Boolean(next.activeChat) && next.me.chosen;
  const showPlay = !inChat && (wide() || view === "play");
  const showChat = inChat && (wide() || view === "play");
  const showSidebar = wide() || view === "friends";
  const srv = next.me.chosen ? activeServerObj(next) : null;
  show("play", showPlay);
  show("chat", showChat);
  show("friends", showSidebar);
  show("server-rail", next.me.chosen && showSidebar);
  show("dm-rail-head", !srv);
  show("server-head", Boolean(srv));
  show("server-channels", Boolean(srv));
  show("group-sections", !srv);
  show("friend-sections", !srv);
  show("add-form", !srv);
  show("nick-form", !next.me.chosen);
  show("friends-content", next.me.chosen);
  show("new-group-btn", next.me.chosen);
  show("rail-settings-btn", !next.me.chosen);
  $("play-nav").classList.toggle("is-active", !inChat && !srv);
  $("nav-icon").setAttribute("href", view === "friends" ? "#i-back" : "#i-people");
  const requests = next.friends.filter((f) => f.status === "incoming").length;
  const unread = next.friends.reduce((n, f) => n + (f.unread || 0), 0)
    + (next.groups || []).reduce((n, g) => n + (g.unread || 0), 0)
    + (next.servers || []).reduce((n, s) => n + (s.unread || 0), 0);
  const badge = requests + unread;
  text("nav-label", view === "friends" ? tr("К игре") : tr("Друзья") + (badge ? ` (${badge})` : ""));
}

/* ---------------- play ---------------- */

function sessionBusy(next) {
  return [next.host, next.guest, next.setup].some((pane) => pane.phase !== "idle");
}

function renderFacts(id, facts) {
  const dl = $(id);
  const key = JSON.stringify([language.value, facts]);
  if (dl.dataset.key === key) return;
  dl.dataset.key = key;
  dl.replaceChildren(...facts.flatMap(([name, value]) => {
    const dt = document.createElement("dt");
    dt.textContent = tr(name);
    const dd = document.createElement("dd");
    dd.textContent = factValue(name, value);
    return [dt, dd];
  }));
}

function renderSession(who, pane, table) {
  const active = pane.phase !== "idle";
  show(`${who}-live`, active);
  if (!active) {
    line(`${who}-result`, notice(pane.message), pane.error);
    line(`${who}-warning`, "", false);
    $(`${who}-details`).open = false;
    return;
  }
  const title = table[pane.phase];
  text(`${who}-title`, tr(title));
  const message = pane.message.replace(/[…\s]+$/, "") === title ? "" : pane.message;
  const relayed = who === "guest" && pane.phase === "live" && pane.facts.some(
    ([name, value]) => name === "Соединение" && value.startsWith("Интернет · ретрансляция · "),
  );
  line(`${who}-message`, relayed ? tr("Через сервер. Задержка может быть выше.") : notice(message));
  const warnings = [];
  for (const [name, value] of pane.facts) {
    if (value === "Фоновая запись включена") {
      warnings.push(pick("Фоновая запись Xbox Game Bar включена — она добавляет задержку.", "Xbox Game Bar background recording is on — it adds latency."));
    } else if (name === "Отброшено пакетов" && Number.parseInt(value, 10) > 0) {
      warnings.push(`${tr(name)}: ${value}`);
    }
  }
  line(`${who}-warning`, warnings.join(" · "), warnings.length > 0);
  show(`${who}-details`, pane.facts.length > 0);
  renderFacts(`${who}-facts`, pane.facts);
  $(`${who}-stop`).disabled = pane.phase === "stopping";
  if (who === "guest") renderPing("guest-ping", pane);
}

// Live round trip: digits only.
function renderPing(id, pane) {
  const ms = pane.latency;
  const on = pane.phase === "live" && typeof ms === "number";
  show(id, on);
  if (!on) return;
  const value = ms < 10 ? ms.toFixed(1) : String(Math.round(ms));
  const el = $(id);
  const unit = tr("мс");
  const key = value + unit;
  if (el.dataset.value !== key) {
    el.dataset.value = key;
    el.replaceChildren(value, Object.assign(document.createElement("small"), { textContent: unit }));
  }
}

function renderPlay(next) {
  const preparing = next.setup.phase !== "idle";
  show("prepare", preparing);
  text("setup-line", preparing ? notice(next.setup.message) : "");
  $("setup-stop").disabled = next.setup.phase === "stopping";

  renderSession("host", next.host, HOST);
  const lobby = ["invite", "live"].includes(next.host.phase) && Boolean(next.host.code);
  show("invitation", lobby);
  text("code-box", next.host.code);
  renderPlayers(lobby ? next.host.players : []);
  if (next.host.phase === "invite" && next.host.players.length === 0 && next.hostFor.length) {
    const names = next.hostFor.map((f) => f.name.split("#")[0]).join(", ");
    line("host-message", pick(`Позвали: ${names}. Можно позвать ещё или отправить код.`, `Invited: ${names}. Invite more or send the code.`));
  }

  renderSession("guest", next.guest, GUEST);
  show("guest-keys", next.guest.phase === "live");
  text("guest-stop", tr(next.guest.phase === "live" ? "Отключиться" : "Отменить"));
  if (next.guest.codeError) guestCode.setAttribute("aria-invalid", "true");
  else guestCode.removeAttribute("aria-invalid");
  show("fix-video", next.guest.videoError);
  show("home", !sessionBusy(next));
}

const playerRows = new Map();

function playerRow(player) {
  const row = document.createElement("div");
  row.className = "friend";
  const face = document.createElement("span");
  face.className = "avatar";
  face.setAttribute("aria-hidden", "true");
  avatar(face, player.name);
  const who = document.createElement("div");
  who.className = "who";
  const name = document.createElement("b");
  name.textContent = player.name;
  const note = document.createElement("small");
  who.append(name, note);
  row.append(face, who);
  const id = String(player.id);
  if (player.state === "waiting") {
    row.append(button("Отклонить", "deny", id), button("Разрешить", "allow", id, true));
  } else {
    const kick = document.createElement("button");
    kick.type = "button";
    kick.className = "round x";
    kick.dataset.action = "kick";
    kick.dataset.id = id;
    kick.title = tr("Отключить");
    kick.setAttribute("aria-label", `${tr("Отключить")} ${player.name}`);
    kick.innerHTML = '<svg aria-hidden="true"><use href="#i-close"/></svg>';
    row.append(kick);
  }
  return { row, note };
}

function renderPlayers(players) {
  const root = $("players");
  root.toggleAttribute("hidden", players.length === 0);
  const present = new Set(players.map((player) => player.id));
  for (const [id, entry] of playerRows) {
    if (!present.has(id)) {
      entry.row.remove();
      playerRows.delete(id);
    }
  }
  for (const [index, player] of players.entries()) {
    // RTT updates must keep the same controls under the pointer and keyboard focus.
    const key = JSON.stringify([language.value, player.name, player.state === "waiting"]);
    let entry = playerRows.get(player.id);
    if (entry?.key !== key) {
      const next = { ...playerRow(player), key };
      entry?.row.replaceWith(next.row);
      playerRows.set(player.id, next);
      entry = next;
    }
    if (root.children[index] !== entry.row) {
      root.insertBefore(entry.row, root.children[index] ?? null);
    }
    const ping = typeof player.latency === "number"
      ? `${player.latency < 10 ? player.latency.toFixed(1) : Math.round(player.latency)} ${tr("мс")}` : "";
    const place = player.place ? factValue("Соединение", player.place) : "";
    const playingNote = [place, ping].filter(Boolean).join(" · ");
    const label = player.state === "waiting" ? tr("Хочет играть")
      : player.state === "starting" ? tr("Открывает игру…") : playingNote;
    if (entry.note.textContent !== label) entry.note.textContent = label;
    const title = player.state === "playing" && ping ? tr("Сетевой пинг (туда и обратно)") : "";
    if (entry.note.title !== title) entry.note.title = title;
  }
}

/* ---------------- friends ---------------- */

function button(label, action, id, primary = false, disabled = false) {
  const b = document.createElement("button");
  b.type = "button";
  b.className = `btn small${primary ? " primary" : ""}`;
  b.textContent = tr(label);
  b.dataset.action = action;
  if (id) b.dataset.id = id;
  b.disabled = disabled;
  return b;
}

function removeButton(friend) {
  const b = document.createElement("button");
  b.type = "button";
  b.className = "round x";
  b.dataset.action = "ask_remove";
  b.dataset.id = friend.id;
  const label = friend.status === "incoming" ? "Отклонить запрос" : friend.status === "outgoing" ? "Отозвать запрос" : "Удалить из друзей";
  b.setAttribute("aria-label", `${tr(label)} ${friend.name}#${friend.tag}`);
  b.title = tr(label);
  b.disabled = friend.sending;
  b.innerHTML = '<svg aria-hidden="true"><use href="#i-close"/></svg>';
  return b;
}

function friendRow(friend, busy, invited, activeChat) {
  const row = document.createElement("div");
  row.className = "friend";
  if (friend.status === "friend") {
    row.dataset.openChat = friend.chatId;
    row.dataset.friendId = friend.id;
    if (activeChat === friend.chatId) row.classList.add("is-active");
  }
  const wrap = document.createElement("span");
  wrap.className = "avatar-wrap";
  const face = document.createElement("span");
  face.className = "avatar";
  face.setAttribute("aria-hidden", "true");
  avatar(face, friend.name, friend.id);
  wrap.append(face);
  if (friend.online) {
    const dot = document.createElement("span");
    dot.className = "dot live";
    wrap.append(dot);
  }
  const who = document.createElement("div");
  who.className = "who";
  const name = document.createElement("b");
  name.className = "friend-handle";
  name.title = `${friend.name}#${friend.tag}`;
  const nick = document.createElement("span");
  nick.className = "friend-name";
  nick.textContent = friend.name;
  const tag = document.createElement("span");
  tag.className = "tag";
  tag.textContent = `#${friend.tag}`;
  name.append(nick, tag);
  if (friend.status === "friend" && pinnedChats.has(friend.chatId)) {
    row.classList.add("is-pinned");
    name.append(makePinBadge());
  }
  who.append(name);
  if (friend.status === "friend") {
    const sub = document.createElement("small");
    sub.className = "friend-sub";
    sub.textContent = friend.lastPreview
      || (friend.inCall ? tr("В звонке") : friend.online ? tr("В сети") : tr("Офлайн"));
    who.append(sub);
  }
  row.append(wrap, who);

  if (confirmRemove === friend.id) {
    row.classList.add("confirm");
    const label = friend.status === "incoming" ? "Отклонить" : friend.status === "outgoing" ? "Отозвать" : "Удалить";
    row.append(button("Отмена", "cancel_remove", friend.id), button(label, "remove_friend", friend.id));
    return row;
  }
  if (friend.status === "incoming") {
    row.append(button(friend.sending ? "Принимаем…" : "Принять", "accept_friend", friend.id, true, friend.sending), removeButton(friend));
  } else if (friend.status === "outgoing") {
    if (friend.sending) {
      const note = document.createElement("small");
      note.textContent = tr("Отправляем…");
      who.append(note);
    }
    row.append(removeButton(friend));
  } else {
    if (friend.remoteCall) {
      const join = document.createElement("button");
      join.type = "button";
      join.className = "call-live-btn";
      join.dataset.action = "quick_call_friend";
      join.dataset.id = friend.chatId;
      join.title = pick("В звонке — нажмите, чтобы войти", "In call — click to join");
      join.innerHTML = `<svg aria-hidden="true"><use href="#i-phone"/></svg><span>${pick("Войти", "Join")}</span>`;
      row.append(join);
    }
    if (friend.unread > 0) {
      const badge = document.createElement("span");
      badge.className = "badge";
      badge.textContent = String(friend.unread > 99 ? "99+" : friend.unread);
      row.append(badge);
    }
    const callBtn = document.createElement("button");
    callBtn.type = "button";
    callBtn.className = "round x";
    callBtn.dataset.action = "quick_call_friend";
    callBtn.dataset.id = friend.chatId;
    callBtn.title = tr("Позвонить");
    callBtn.setAttribute("aria-label", callBtn.title);
    callBtn.innerHTML = '<svg aria-hidden="true"><use href="#i-phone"/></svg>';
  row.append(callBtn, removeButton(friend));
  }
  return row;
}

function groupRow(group, activeChat) {
  const row = document.createElement("div");
  row.className = "friend";
  row.dataset.openChat = group.chatId;
  row.dataset.groupId = group.id;
  if (activeChat === group.chatId) row.classList.add("is-active");
  const isPinned = pinnedChats.has(group.chatId);
  if (isPinned) row.classList.add("is-pinned");
  const wrap = document.createElement("span");
  wrap.className = "avatar-wrap";
  const face = document.createElement("span");
  face.className = "avatar";
  face.setAttribute("aria-hidden", "true");
  avatar(face, group.name);
  wrap.append(face);
  if (group.inCall || group.remoteCall) {
    const dot = document.createElement("span");
    dot.className = "dot live";
    wrap.append(dot);
  }
  const who = document.createElement("div");
  who.className = "who";
  const name = document.createElement("b");
  name.className = "friend-name-row";
  const nm = document.createElement("span");
  nm.className = "friend-name";
  nm.textContent = group.name;
  name.append(nm);
  if (isPinned) name.append(makePinBadge());
  const sub = document.createElement("small");
  sub.textContent = group.remoteCall
    ? pick("Идёт звонок…", "Call active…")
    : (group.lastPreview || pick(`${group.memberCount} участн.`, `${group.memberCount} members`));
  who.append(name, sub);
  row.append(wrap, who);
  if (group.remoteCall) {
    const join = document.createElement("button");
    join.type = "button";
    join.className = "call-live-btn";
    join.dataset.action = "quick_call_friend";
    join.dataset.id = group.chatId;
    join.title = pick("Войти в звонок группы", "Join group call");
    join.innerHTML = `<svg aria-hidden="true"><use href="#i-phone"/></svg><span>${pick("Войти", "Join")}</span>`;
    row.append(join);
  }
  if (group.unread > 0) {
    const badge = document.createElement("span");
    badge.className = "badge";
    badge.textContent = String(group.unread > 99 ? "99+" : group.unread);
    row.append(badge);
  }
  return row;
}

function replaceRows(root, rows) {
  const active = document.activeElement;
  const { action, id } = active?.dataset ?? {};
  const restoreFocus = root.contains(active);
  root.replaceChildren(...rows);
  if (restoreFocus) focusAction(root, action, id);
}

function focusAction(root, action, id) {
  const match = [...root.querySelectorAll("button[data-action]:enabled")]
    .find((button) => button.dataset.action === action && button.dataset.id === id);
  match?.focus();
}

function renderInvites(next) {
  const busy = sessionBusy(next);
  const invites = $("invites");
  const key = JSON.stringify([language.value, next.invitations, busy]);
  show("invites", next.invitations.length > 0);
  if (invites.dataset.key === key) return;
  invites.dataset.key = key;
  replaceRows(invites, next.invitations.map(({ id, name }) => {
    const row = document.createElement("div");
    row.className = "notice";
    const who = document.createElement("p");
    const nick = document.createElement("b");
    nick.textContent = name;
    who.append(nick, " " + tr("зовёт играть"));
    const join = button("Играть", "accept_invite", id, true, busy);
    if (busy) join.title = tr("Сначала завершите сессию");
    row.append(who, button("Отклонить", "decline_invite", id), join);
    return row;
  }));
}

/* ---------------- spatial continuity & FLIP motion engine ---------------- */

const EASE_FLUID = "cubic-bezier(.32, .72, 0, 1)";
const EASE_EXIT = "cubic-bezier(.32, 0, .67, 0)";
const activeAnims = new WeakMap();
const collapseTimers = new WeakMap();
let railPillInitialized = false;
let callStageLeaveAnim = null;
let callStageShown = false;

function canAnimate() {
  return !reduceMotion.matches && document.visibilityState === "visible";
}

function cancelAnims(el) {
  if (!el) return;
  const prev = activeAnims.get(el);
  if (prev) {
    try { prev.cancel(); } catch {}
    activeAnims.delete(el);
  }
  if (typeof el.getAnimations === "function") {
    for (const a of el.getAnimations()) {
      if (a.effect?.target === el) {
        try { a.cancel(); } catch {}
      }
    }
  }
}

function runAnim(el, keyframes, options) {
  if (!el || !el.animate) return null;
  cancelAnims(el);
  const anim = el.animate(keyframes, options);
  activeAnims.set(el, anim);
  anim.addEventListener("finish", () => {
    // Keep fill:"forwards" animations tracked until explicitly cancelled so callers
    // (closeDialogAnimated, closeMenuAnimated) never leave a stuck opacity:0 layer behind.
    if (options?.fill !== "forwards" && activeAnims.get(el) === anim) activeAnims.delete(el);
  });
  anim.addEventListener("cancel", () => {
    if (activeAnims.get(el) === anim) activeAnims.delete(el);
  });
  return anim;
}

function setCollapseOpen(wrapId, open) {
  const wrap = $(wrapId);
  if (!wrap) return;
  const wasOpen = wrap.classList.contains("is-open");
  if (wasOpen === Boolean(open)) return;
  clearTimeout(collapseTimers.get(wrap));
  if (open) {
    wrap.inert = false;
    wrap.classList.remove("is-settled");
    wrap.classList.add("is-open");
    collapseTimers.set(wrap, setTimeout(() => {
      if (wrap.classList.contains("is-open")) wrap.classList.add("is-settled");
    }, canAnimate() ? 235 : 0));
  } else {
    wrap.classList.remove("is-settled");
    wrap.classList.remove("is-open");
    wrap.inert = true;
  }
}

function flipElement(el, fromRect, duration = 300) {
  if (!el || !fromRect || !canAnimate()) return;
  const toRect = el.getBoundingClientRect();
  if (fromRect.width < 2 || fromRect.height < 2 || toRect.width < 2 || toRect.height < 2) return;
  const dx = fromRect.left - toRect.left;
  const dy = fromRect.top - toRect.top;
  const sx = fromRect.width / toRect.width;
  const sy = fromRect.height / toRect.height;
  if (Math.abs(dx) < 1 && Math.abs(dy) < 1 && Math.abs(sx - 1) < 0.01 && Math.abs(sy - 1) < 0.01) return;
  runAnim(el, [
    { transformOrigin: "top left", transform: `translate(${dx}px, ${dy}px) scale(${sx}, ${sy})` },
    { transformOrigin: "top left", transform: "none" },
  ], { duration, easing: EASE_FLUID });
}

function captureCallStageSnapshot(streamIdHint = null) {
  const stage = $("call-stage");
  const prevStageAnim = stage && activeAnims.get(stage);
  if (prevStageAnim) {
    try { prevStageAnim.cancel(); } catch {}
    activeAnims.delete(stage);
  }
  const snap = {
    streamId: streamIdHint || focusedStreamId || null,
    streamRect: null,
    cards: new Map(),
    controlsRect: null,
  };
  if (snap.streamId) {
    const activeTile = document.querySelector(`#screen-grid .screen-tile[data-stream-id="${snap.streamId}"]`);
    const previewCard = document.querySelector(`#call-grid .stream-preview-card[data-stream-id="${snap.streamId}"]`);
    const target = activeTile || previewCard;
    if (target) snap.streamRect = target.getBoundingClientRect();
  } else {
    const activeTile = document.querySelector("#screen-grid .screen-tile");
    if (activeTile) {
      snap.streamId = activeTile.dataset.streamId || null;
      snap.streamRect = activeTile.getBoundingClientRect();
    }
  }
  for (const card of document.querySelectorAll("#call-grid .call-card[data-peer-id]")) {
    snap.cards.set(card.dataset.peerId, card.getBoundingClientRect());
  }
  const ctrls = $("call-stage")?.querySelector(".call-controls");
  if (ctrls) snap.controlsRect = ctrls.getBoundingClientRect();
  return snap;
}

function animateCallStageFromSnapshot(snap, duration = 300) {
  if (!snap || !canAnimate() || stageResizing) return;
  if (snap.streamRect && snap.streamId) {
    const nextTile = document.querySelector(`#screen-grid .screen-tile[data-stream-id="${snap.streamId}"]`);
    const nextPreview = document.querySelector(`#call-grid .stream-preview-card[data-stream-id="${snap.streamId}"]`);
    const dest = nextTile || nextPreview;
    if (dest) flipElement(dest, snap.streamRect, duration);
  }
  for (const card of document.querySelectorAll("#call-grid .call-card[data-peer-id]")) {
    const prev = snap.cards.get(card.dataset.peerId);
    if (prev) flipElement(card, prev, duration);
  }
  const ctrls = $("call-stage")?.querySelector(".call-controls");
  if (ctrls && snap.controlsRect) {
    const toRect = ctrls.getBoundingClientRect();
    const dy = snap.controlsRect.top - toRect.top;
    if (Math.abs(dy) >= 1) {
      runAnim(ctrls, [
        { transform: `translateY(${dy}px)` },
        { transform: "none" },
      ], { duration, easing: EASE_FLUID });
    }
  }
}

function setCallStageVisible(visible) {
  const stage = $("call-stage");
  if (!stage) return false;
  if (visible) {
    if (callStageLeaveAnim) {
      try { callStageLeaveAnim.cancel(); } catch {}
      callStageLeaveAnim = null;
    }
    const wasHidden = stage.hidden || !callStageShown;
    stage.hidden = false;
    callStageShown = true;
    return wasHidden;
  }
  if (!callStageShown && stage.hidden) return false;
  callStageShown = false;
  if (stage.hidden) return false;
  if (!canAnimate()) {
    stage.hidden = true;
    return false;
  }
  if (callStageLeaveAnim) return false;
  const fromH = stage.getBoundingClientRect().height;
  if (fromH < 2) {
    stage.hidden = true;
    return false;
  }
  const anim = runAnim(stage, [
    { height: `${Math.round(fromH)}px`, minHeight: "0px", opacity: 1, transform: "none" },
    { height: "0px", minHeight: "0px", paddingTop: "0px", paddingBottom: "0px", opacity: 0, transform: "translateY(-4px)" },
  ], { duration: 240, easing: EASE_FLUID });
  callStageLeaveAnim = anim;
  anim?.addEventListener("finish", () => {
    if (callStageLeaveAnim === anim) callStageLeaveAnim = null;
    if (!callStageShown) stage.hidden = true;
  });
  return false;
}

function animateCallStageOpen() {
  const stage = $("call-stage");
  if (!stage || stage.hidden || !canAnimate()) return;
  const targetH = stage.getBoundingClientRect().height;
  if (targetH < 2) return;
  runAnim(stage, [
    { height: "0px", minHeight: "0px", paddingTop: "0px", paddingBottom: "0px", opacity: 0, transform: "translateY(-4px)" },
    { height: `${Math.round(targetH)}px`, minHeight: "0px", opacity: 1, transform: "none" },
  ], { duration: 290, easing: EASE_FLUID });
}

function openDialogFrom(dlg, triggerEl = null) {
  if (!dlg) return;
  if (dlg._closeTimer) {
    clearTimeout(dlg._closeTimer);
    dlg._closeTimer = null;
  }
  dlg.dataset.closing = "";
  dlg.classList.remove("is-closing");
  cancelAnims(dlg);
  dlg._originEl = triggerEl || dlg._originEl || null;
  if (!dlg.open) dlg.showModal();
  if (document.activeElement && dlg.contains(document.activeElement) && document.activeElement.matches('[data-action^="close_"]')) {
    document.activeElement.blur();
  }
  if (!canAnimate()) {
    dlg.classList.add("is-open");
    return;
  }
  requestAnimationFrame(() => dlg.classList.add("is-open"));
  runAnim(dlg, [
    { opacity: 0 }, { opacity: 1 },
  ], { duration: 130, easing: EASE_FLUID });
}

function closeDialogAnimated(dlg) {
  if (!dlg || !dlg.open || dlg.dataset.closing === "1") return;
  if (!canAnimate()) {
    dlg.classList.remove("is-open", "is-closing");
    dlg.close();
    return;
  }
  dlg.dataset.closing = "1";
  dlg.classList.remove("is-open");
  dlg.classList.add("is-closing");
  const finish = () => {
    if (dlg._closeTimer) {
      clearTimeout(dlg._closeTimer);
      dlg._closeTimer = null;
    }
    if (dlg.dataset.closing !== "1") return;
    dlg.dataset.closing = "";
    dlg.classList.remove("is-closing", "is-open");
    if (dlg.open) dlg.close();
    cancelAnims(dlg);
  };
  const anim = runAnim(dlg, [
    { opacity: 1 }, { opacity: 0 },
  ], { duration: 100, easing: EASE_EXIT, fill: "forwards" });
  anim?.addEventListener("finish", finish);
  dlg._closeTimer = setTimeout(finish, 140);
}

for (const dlg of document.querySelectorAll("dialog")) {
  dlg.addEventListener("cancel", (e) => {
    e.preventDefault();
    closeDialogAnimated(dlg);
  });
}

function closeMenuAnimated(menu) {
  if (!menu || menu.hidden || menu.dataset.closing === "1") return;
  if (!canAnimate()) {
    menu.hidden = true;
    menu.style.pointerEvents = "";
    return;
  }
  menu.dataset.closing = "1";
  menu.style.pointerEvents = "none";
  const anim = runAnim(menu, [
    { opacity: 1, transform: "scale(1)" },
    { opacity: 0, transform: "scale(.96)" },
  ], { duration: 165, easing: EASE_EXIT, fill: "forwards" });
  const done = () => {
    if (menu.dataset.closing !== "1") return;
    menu.dataset.closing = "";
    menu.style.pointerEvents = "";
    menu.hidden = true;
    cancelAnims(menu);
  };
  anim?.addEventListener("finish", done);
  setTimeout(done, 200);
}

function syncRailActivePill() {
  const pill = $("rail-active-pill");
  const body = pill?.parentElement;
  if (!pill || !body) return;
  const active = !$("server-channels")?.hidden
    ? body.querySelector("#server-channels .channel-row.is-active")
    : body.querySelector(".friend.is-active");
  if (!active || $("friends-content")?.hidden) {
    pill.classList.remove("is-visible");
    body.classList.remove("has-active-pill");
    return;
  }
  const bRect = body.getBoundingClientRect();
  const aRect = active.getBoundingClientRect();
  if (aRect.height < 2) return;
  const y = Math.round(aRect.top - bRect.top + body.scrollTop);
  const h = Math.round(aRect.height);
  if (!railPillInitialized || !pill.classList.contains("is-visible") || !canAnimate()) {
    pill.classList.add("no-anim");
    pill.style.height = `${h}px`;
    pill.style.transform = `translateY(${y}px)`;
    void pill.offsetWidth;
    pill.classList.remove("no-anim");
    railPillInitialized = true;
  } else {
    pill.style.height = `${h}px`;
    pill.style.transform = `translateY(${y}px)`;
  }
  pill.classList.add("is-visible");
  body.classList.add("has-active-pill");
}
window.addEventListener("resize", () => requestAnimationFrame(syncRailActivePill));

function renderFriends(next) {
  for (const id of ["nick-form", "nick-settings"]) {
    const button = $(id).querySelector("button[type=submit]");
    button.disabled = next.savingNick;
    button.textContent = tr(next.savingNick ? "Сохраняем…" : id === "nick-form" ? "Сохранить ник" : "Сохранить");
  }
  text("me-name", next.me.name);
  text("me-tag", `#${next.me.tag}`);
  avatar($("me-avatar"), next.me.name, next.me.id);
  const isDnd = Boolean(next.dnd);
  const meDot = $("me-dot");
  if (meDot) {
    meDot.classList.toggle("dnd", isDnd);
    meDot.classList.toggle("live", !isDnd);
  }
  const dndBtn = $("me-dnd-btn");
  if (dndBtn) {
    dndBtn.classList.toggle("is-dnd", isDnd);
    dndBtn.setAttribute("aria-pressed", String(isDnd));
    const dLbl = isDnd
      ? pick("Не беспокоить (вкл) — нажмите, чтобы выключить", "Do Not Disturb (on) — click to turn off")
      : pick("Не беспокоить — отключить звуки и уведомления", "Do Not Disturb — mute sounds & notifications");
    dndBtn.title = dLbl;
    dndBtn.setAttribute("aria-label", dLbl);
  }
  $("me-chip").setAttribute("aria-label", `${tr("Скопировать свой ник")} ${next.me.name}#${next.me.tag}`);
  $("add-button").disabled = next.lookingUp;
  $("add-button").title = tr(next.lookingUp ? "Ищем…" : "Добавить друга");

  // A running lobby takes more friends; a stopping or guest session does not.
  const lobbyOpen = (next.host.phase !== "idle" && next.host.phase !== "stopping")
    || (next.setup.phase !== "idle" && next.setup.phase !== "stopping");
  const busy = next.guest.phase !== "idle" || (sessionBusy(next) && !lobbyOpen);
  const invited = new Set(lobbyOpen ? next.hostFor.map((f) => f.name) : []);
  const byName = (a, b) => a.name.localeCompare(b.name);
  const byPinnedThenName = (a, b) =>
    Number(pinnedChats.has(b.chatId)) - Number(pinnedChats.has(a.chatId)) || byName(a, b);
  const sections = [
    ["Запросы в друзья", next.friends.filter((f) => f.status === "incoming")],
    ["Друзья", next.friends.filter((f) => f.status === "friend")],
    ["Исходящие запросы", next.friends.filter((f) => f.status === "outgoing")],
  ].filter(([, list]) => list.length);

  const pKey = pinnedKey();
  const groups = [...(next.groups || [])].sort(byPinnedThenName);
  const gRoot = $("group-sections");
  const gKey = JSON.stringify([language.value, groups, next.activeChat, pKey]);
  if (gRoot.dataset.key !== gKey) {
    gRoot.dataset.key = gKey;
    if (groups.length) {
      const label = document.createElement("h2");
      label.className = "section";
      label.textContent = tr("Группы");
      const groupEl = document.createElement("div");
      groupEl.className = "group";
      groupEl.append(...groups.map((g) => groupRow(g, next.activeChat)));
      gRoot.replaceChildren(label, groupEl);
    } else {
      gRoot.replaceChildren();
    }
  }

  const key = JSON.stringify([language.value, sections, busy, confirmRemove, [...invited], next.activeChat, avatarsKey(next.avatars), pKey]);
  const root = $("friend-sections");
  if (root.dataset.key !== key) {
    root.dataset.key = key;
    replaceRows(root, sections.flatMap(([title, list]) => {
      const label = document.createElement("h2");
      label.className = "section";
      label.textContent = tr(title);
      const group = document.createElement("div");
      group.className = "group";
      const sorter = title === "Друзья" ? byPinnedThenName : byName;
      group.append(...list.sort(sorter).map((f) => friendRow(f, busy, invited.has(`${f.name}#${f.tag}`), next.activeChat)));
      return [label, group];
    }));
  }
  show("friends-empty", !activeServerObj(next) && next.friends.length === 0 && groups.length === 0);
  requestAnimationFrame(syncRailActivePill);
}

let serverModalTab = "create";
let channelModalKind = "text";
let confirmLeaveServerId = null;
let confirmLeaveServerTimer = null;

function renderServers(next) {
  const servers = next.servers || [];
  const activeId = next.activeServer || null;
  const dmUnread = (next.friends || []).reduce((n, f) => n + (f.unread || 0), 0)
    + (next.groups || []).reduce((n, g) => n + (g.unread || 0), 0);

  const homeWrap = $("rail-home-wrap");
  const homeBtn = $("rail-home-btn");
  const homeBadge = $("rail-home-badge");
  if (homeWrap && homeBtn) {
    homeWrap.classList.toggle("is-active", !activeId);
    homeWrap.classList.toggle("has-unread", Boolean(activeId && dmUnread > 0));
    homeBtn.classList.toggle("is-active", !activeId);
  }
  if (homeBadge) {
    homeBadge.hidden = !(activeId && dmUnread > 0);
    if (!homeBadge.hidden) homeBadge.textContent = dmUnread > 99 ? "99+" : String(dmUnread);
  }

  const railList = $("server-list");
  if (railList) {
    const railKey = JSON.stringify([
      language.value,
      activeId,
      avatarsKey(next.avatars),
      servers.map((s) => [s.id, s.name, s.iconId, s.unread, s.voiceActive, s.voiceCount]),
    ]);
    if (railList.dataset.key !== railKey) {
      railList.dataset.key = railKey;
      railList.replaceChildren(...servers.map((s) => {
        const item = document.createElement("div");
        const isActive = s.id === activeId;
        item.className = `server-rail-item${isActive ? " is-active" : ""}${!isActive && s.unread > 0 ? " has-unread" : ""}`;

        const pill = document.createElement("span");
        pill.className = "server-rail-pill";
        pill.setAttribute("aria-hidden", "true");

        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = `server-icon-btn${isActive ? " is-active" : ""}`;
        btn.dataset.action = "select_server";
        btn.dataset.id = s.id;
        btn.title = s.name;
        btn.setAttribute("aria-label", s.name);
        if (s.iconId && next.avatars?.[s.iconId]) {
          avatar(btn, s.name, s.iconId);
        } else {
          btn.textContent = serverMonogram(s.name);
        }

        const anchor = document.createElement("span");
        anchor.className = "server-icon-anchor";
        anchor.append(btn);
        if (s.voiceActive) {
          const vb = document.createElement("span");
          vb.className = "srv-voice-badge";
          vb.title = pick(`В голосе: ${s.voiceCount}`, `In voice: ${s.voiceCount}`);
          vb.innerHTML = '<svg aria-hidden="true"><use href="#i-volume"/></svg>';
          anchor.append(vb);
        }
        if (s.unread > 0) {
          const ub = document.createElement("span");
          ub.className = "srv-unread-badge";
          ub.textContent = s.unread > 99 ? "99+" : String(s.unread);
          anchor.append(ub);
        }
        item.append(pill, anchor);
        return item;
      }));
    }
  }

  const srv = activeServerObj(next);
  const chanRoot = $("server-channels");
  // A sync or an incoming call can change the active server mid-dialog.
  // Never apply an invitation, rename or new channel to another server.
  for (const id of ["server-invite-modal", "server-settings-modal", "channel-modal"]) {
    const dlg = $(id);
    if (dlg?.open && dlg.dataset.serverId !== srv?.id) dlg.close();
  }
  if (!srv || !chanRoot) {
    if (chanRoot) chanRoot.dataset.key = "";
    return;
  }

  text("server-head-name", srv.name);
  const onlineCount = (srv.members || []).filter((m) => m.online).length;
  text("server-head-sub", pick(
    `В сети ${onlineCount} из ${srv.members.length}`,
    `${onlineCount} of ${srv.members.length} online`,
  ));

  const chKey = JSON.stringify([
    language.value,
    srv.id,
    srv.isOwner,
    next.activeChat,
    avatarsKey(next.avatars),
    // Speech changes several times per second. It only affects the avatar ring.
    srv.channels.map(ch => [
      ch.id, ch.chatId, ch.kind, ch.name, ch.unread, ch.startedAt,
      ch.occupants?.map(o => [o.id, o.name, o.muted, o.deafened, o.sharing]),
    ]),
  ]);
  if (chanRoot.dataset.key !== chKey) {
    chanRoot.dataset.key = chKey;
    const textChans = (srv.channels || []).filter((c) => c.kind === "text");
    const voiceChans = (srv.channels || []).filter((c) => c.kind === "voice");
    const nodes = [];

    const makeSecHead = (label, kind) => {
      const hd = document.createElement("div");
      hd.className = "channel-section-head";
      const sp = document.createElement("span");
      sp.className = "channel-section-title";
      sp.textContent = tr(label);
      hd.append(sp);
      if (srv.isOwner) {
        const add = document.createElement("button");
        add.type = "button";
        add.className = "channel-add-btn";
        add.dataset.action = "open_channel_modal";
        add.dataset.kind = kind;
        const tip = kind === "voice"
          ? pick("Создать голосовой канал", "Create voice channel")
          : pick("Создать текстовый канал", "Create text channel");
        add.title = tip;
        add.setAttribute("aria-label", tip);
        add.innerHTML = '<svg aria-hidden="true"><use href="#i-plus"/></svg>';
        hd.append(add);
      }
      return hd;
    };

    nodes.push(makeSecHead("Текстовые каналы", "text"));
    for (const ch of textChans) {
      const isActive = next.activeChat === ch.chatId;
      const row = document.createElement("div");
      row.setAttribute("role", "button");
      row.tabIndex = 0;
      row.className = `channel-row${isActive ? " is-active" : ""}${ch.unread > 0 ? " has-unread" : ""}`;
      row.dataset.openChat = ch.chatId;
      const ico = document.createElementNS("http://www.w3.org/2000/svg", "svg");
      ico.setAttribute("aria-hidden", "true");
      ico.setAttribute("class", "channel-row-icon");
      ico.innerHTML = '<use href="#i-hash"/>';
      const nm = document.createElement("span");
      nm.className = "channel-row-name";
      nm.textContent = ch.name;
      row.append(ico, nm);
      if (ch.unread > 0) {
        const b = document.createElement("span");
        b.className = "badge";
        b.textContent = ch.unread > 99 ? "99+" : String(ch.unread);
        row.append(b);
      }
      if (srv.isOwner && textChans.length > 1) {
        const del = document.createElement("button");
        del.type = "button";
        del.className = "channel-del-btn";
        del.dataset.action = "delete_channel";
        del.dataset.serverId = srv.id;
        del.dataset.id = ch.id;
        del.title = tr("Удалить");
        del.setAttribute("aria-label", tr("Удалить"));
        del.innerHTML = '<svg aria-hidden="true"><use href="#i-close"/></svg>';
        row.append(del);
      }
      nodes.push(row);
    }

    nodes.push(makeSecHead("Голосовые каналы", "voice"));
    for (const ch of voiceChans) {
      const wrap = document.createElement("div");
      wrap.className = "voice-ch-wrap";
      const isActive = next.activeChat === ch.chatId;
      const hasOcc = (ch.occupants || []).length > 0;
      const row = document.createElement("div");
      row.setAttribute("role", "button");
      row.tabIndex = 0;
      row.className = `channel-row is-voice${isActive ? " is-active" : ""}${hasOcc ? " is-voice-active" : ""}`;
      row.dataset.action = "join_voice_channel";
      row.dataset.serverId = srv.id;
      row.dataset.id = ch.id;
      const ico = document.createElementNS("http://www.w3.org/2000/svg", "svg");
      ico.setAttribute("aria-hidden", "true");
      ico.setAttribute("class", "channel-row-icon");
      ico.innerHTML = '<use href="#i-volume"/>';
      const nm = document.createElement("span");
      nm.className = "channel-row-name";
      nm.textContent = ch.name;
      row.append(ico, nm);
      if (hasOcc && ch.startedAt) {
        const tm = document.createElement("span");
        tm.className = "voice-ch-timer";
        tm.dataset.voiceSince = String(ch.startedAt);
        tm.textContent = formatVoiceTimer(ch.startedAt);
        row.append(tm);
      }
      const lnk = document.createElement("button");
      lnk.type = "button";
      lnk.className = "channel-link-btn";
      lnk.dataset.action = "copy_voice_invite";
      lnk.dataset.serverId = srv.id;
      lnk.dataset.id = ch.id;
      const lnkTip = pick("Скопировать ссылку в этот голосовой канал", "Copy link to this voice channel");
      lnk.title = lnkTip;
      lnk.setAttribute("aria-label", lnkTip);
      lnk.innerHTML = '<svg aria-hidden="true"><use href="#i-link"/></svg>';
      row.append(lnk);
      if (srv.isOwner) {
        const del = document.createElement("button");
        del.type = "button";
        del.className = "channel-del-btn";
        del.dataset.action = "delete_channel";
        del.dataset.serverId = srv.id;
        del.dataset.id = ch.id;
        del.title = tr("Удалить");
        del.setAttribute("aria-label", tr("Удалить"));
        del.innerHTML = '<svg aria-hidden="true"><use href="#i-close"/></svg>';
        row.append(del);
      }
      wrap.append(row);

      if (hasOcc) {
        const occList = document.createElement("div");
        occList.className = "voice-occupants";
        for (const occ of ch.occupants) {
          const ob = document.createElement("div");
          ob.setAttribute("role", "button");
          ob.tabIndex = 0;
          ob.className = `voice-occ${occ.speaking ? " speaking" : ""}`;
          ob.dataset.action = "join_voice_channel";
          ob.dataset.serverId = srv.id;
          ob.dataset.id = ch.id;
          ob.dataset.peerId = occ.id;
          const av = document.createElement("span");
          av.className = "avatar";
          avatar(av, occ.name, occ.id);
          const onm = document.createElement("span");
          onm.className = "voice-occ-name";
          onm.textContent = occ.name;
          ob.append(av, onm);
          if (occ.sharing || occ.muted || occ.deafened) {
            const fl = document.createElement("span");
            fl.className = "voice-occ-flags";
            if (occ.sharing) {
              const liveBtn = document.createElement("button");
              liveBtn.type = "button";
              liveBtn.className = "voice-occ-live-btn";
              liveBtn.dataset.action = "watch_voice_stream";
              liveBtn.dataset.serverId = srv.id;
              liveBtn.dataset.channelId = ch.id;
              liveBtn.dataset.chatId = ch.chatId;
              liveBtn.dataset.peerId = occ.id;
              liveBtn.dataset.isSelf = occ.isSelf ? "1" : "0";
              const tip = pick("Смотреть трансляцию", "Watch stream");
              liveBtn.title = tip;
              liveBtn.setAttribute("aria-label", tip);
              liveBtn.innerHTML = '<svg class="is-live" aria-hidden="true"><use href="#i-screen"/></svg>';
              fl.append(liveBtn);
            }
            if (occ.muted) {
              fl.insertAdjacentHTML("beforeend", '<svg class="is-muted" aria-hidden="true"><use href="#i-mic-off"/></svg>');
            }
            if (occ.deafened) {
              fl.insertAdjacentHTML("beforeend", '<svg class="is-muted" aria-hidden="true"><use href="#i-headset-off"/></svg>');
            }
            ob.append(fl);
          }
          occList.append(ob);
        }
        wrap.append(occList);
      }
      nodes.push(wrap);
    }

    chanRoot.replaceChildren(...nodes);
  } else {
    const rows = chanRoot.querySelectorAll(".voice-occ");
    let index = 0;
    for (const ch of srv.channels) {
      if (ch.kind !== "voice") continue;
      for (const occ of ch.occupants || []) {
        rows[index++].classList.toggle("speaking", Boolean(occ.speaking));
      }
    }
  }
  if ($("server-invite-modal")?.open) renderServerInviteModal(next);
  if ($("server-settings-modal")?.open) renderServerSettingsModal(next);
  requestAnimationFrame(syncRailActivePill);
}

function switchServerModalTab(tab) {
  serverModalTab = tab === "join" ? "join" : "create";
  $("server-tab-create")?.classList.toggle("is-active", serverModalTab === "create");
  $("server-tab-join")?.classList.toggle("is-active", serverModalTab === "join");
  show("server-create-form", serverModalTab === "create");
  show("server-join-form", serverModalTab === "join");
  if (serverModalTab === "create") $("server-name-input")?.focus();
  else $("server-code-input")?.focus();
}

function openServerModal(triggerEl) {
  const list = $("server-member-list");
  const accepted = (state?.friends || []).filter((f) => f.status === "friend");
  if (accepted.length === 0) {
    const empty = document.createElement("p");
    empty.className = "picker-empty";
    empty.textContent = pick("Пока нет друзей — позже сможете пригласить по ссылке.", "No friends yet — you can invite anyone via link later.");
    list.replaceChildren(empty);
  } else {
    list.replaceChildren(...accepted.map((f) => {
      const lbl = document.createElement("label");
      lbl.className = "member-check";
      const span = document.createElement("span");
      span.textContent = `${f.name}#${f.tag}`;
      const cb = document.createElement("input");
      cb.type = "checkbox";
      cb.value = f.id;
      lbl.append(span, cb);
      return lbl;
    }));
  }
  $("server-name-input").value = "";
  $("server-code-input").value = "";
  switchServerModalTab("create");
  openDialogFrom($("server-modal"), triggerEl);
  $("server-name-input")?.focus();
}

// Keep just-invited friends in place until the dialog closes. Otherwise a
// double click can land on the next friend as the first row disappears.
const serverInvites = new Set();

function renderServerInviteModal(next) {
  const srv = activeServerObj(next);
  if (!srv) {
    closeDialogAnimated($("server-invite-modal"));
    return;
  }
  const inp = $("server-invite-link");
  if (inp && inp.value !== srv.inviteCode) inp.value = srv.inviteCode || "";
  const list = $("server-invite-friends");
  if (!list) return;
  const memberIds = new Set((srv.members || []).map((m) => m.id));
  const key = JSON.stringify([srv.id, language.value, (next.friends || []).map(f => [
    f.id, f.name, f.tag, f.status, memberIds.has(f.id), serverInvites.has(f.id), next.avatars?.[f.id],
  ])]);
  if (list.dataset.key === key) return;
  list.dataset.key = key;
  const candidates = (next.friends || [])
    .filter(f => f.status === "friend" && (!memberIds.has(f.id) || serverInvites.has(f.id)))
    .sort((a, b) => a.name.localeCompare(b.name) || a.id.localeCompare(b.id));
  show("server-invite-friends-label", candidates.length > 0);
  show("server-invite-friends", candidates.length > 0);
  const rows = new Map(Array.from(list.children, row => [row.dataset.id, row]));
  candidates.forEach((f, index) => {
    let row = rows.get(f.id);
    if (!row) {
      row = document.createElement("div");
      row.className = "srv-member-row";
      row.dataset.id = f.id;
      row.innerHTML = '<span class="avatar"></span><div class="srv-member-who"><span class="srv-member-name"></span></div>'
        + '<button type="button" class="btn small" data-action="invite_to_server"></button>';
      row.querySelector("button").dataset.id = f.id;
    }
    rows.delete(f.id);
    if (list.children[index] !== row) list.insertBefore(row, list.children[index] || null);
    avatar(row.querySelector(".avatar"), f.name, f.id);
    const nm = row.querySelector(".srv-member-name");
    const name = f.name + "#" + f.tag;
    if (nm.textContent !== name) nm.textContent = name;
    const btn = row.querySelector("button");
    const sent = memberIds.has(f.id);
    const pending = serverInvites.has(f.id);
    if (btn.disabled !== (sent || pending)) btn.disabled = sent || pending;
    btn.classList.toggle("is-sent", sent);
    const label = sent ? pick("Приглашён", "Invited") : pending ? pick("Отправка…", "Sending…") : tr("Пригласить");
    if (btn.textContent !== label) btn.textContent = label;
  });
  for (const row of rows.values()) row.remove();
}

function openServerInviteModal(triggerEl) {
  if (!activeServerObj(state)) return;
  serverInvites.clear();
  renderServerInviteModal(state);
  $("server-invite-modal").dataset.serverId = activeServerObj(state).id;
  openDialogFrom($("server-invite-modal"), triggerEl);
}

function switchChannelKind(kind) {
  channelModalKind = kind === "voice" ? "voice" : "text";
  $("channel-kind-text")?.classList.toggle("is-active", channelModalKind === "text");
  $("channel-kind-voice")?.classList.toggle("is-active", channelModalKind === "voice");
  const inp = $("channel-name-input");
  if (inp) {
    inp.placeholder = channelModalKind === "voice"
      ? pick("Голосовой", "Voice")
      : pick("общий", "general");
    inp.focus();
  }
}

function openChannelModal(kind, triggerEl) {
  if (!activeServerObj(state)?.isOwner) return;
  $("channel-name-input").value = "";
  switchChannelKind(kind);
  $("channel-modal").dataset.serverId = activeServerObj(state).id;
  openDialogFrom($("channel-modal"), triggerEl);
  $("channel-name-input")?.focus();
}

function renderServerSettingsModal(next) {
  const srv = activeServerObj(next);
  if (!srv) {
    closeDialogAnimated($("server-settings-modal"));
    return;
  }
  show("server-owner-controls", Boolean(srv.isOwner));
  const rn = $("server-rename-input");
  if (rn && rn.dataset.savedName !== srv.name) {
    rn.dataset.savedName = srv.name;
    if (document.activeElement !== rn) rn.value = srv.name;
  }
  const ico = $("server-settings-icon");
  if (ico) {
    if (srv.iconId && next.avatars?.[srv.iconId]) avatar(ico, srv.name, srv.iconId);
    else {
      delete ico.dataset.avVer;
      ico.style.backgroundImage = "";
      ico.classList.remove("has-photo");
      ico.textContent = serverMonogram(srv.name);
    }
  }
  show("server-icon-clear", Boolean(srv.iconId && next.avatars?.[srv.iconId]));
  text("server-members-label", `${tr("Участники")} (${(srv.members || []).length})`);
  const list = $("server-members-list");
  const key = JSON.stringify([srv.id, language.value, srv.isOwner, srv.members, avatarsKey(next.avatars)]);
  if (list && list.dataset.key !== key) {
    list.dataset.key = key;
    list.replaceChildren(...(srv.members || []).map((m) => {
      const row = document.createElement("div");
      row.className = "srv-member-row";
      const wrap = document.createElement("span");
      wrap.className = "avatar-wrap";
      const av = document.createElement("span");
      av.className = "avatar";
      avatar(av, m.name, m.id);
      const dot = document.createElement("span");
      dot.className = `dot${m.online ? " live" : ""}`;
      wrap.append(av, dot);
      const who = document.createElement("div");
      who.className = "srv-member-who";
      const nm = document.createElement("span");
      nm.className = "srv-member-name";
      nm.textContent = m.isSelf ? `${m.name} (${tr("Вы")})` : m.name;
      who.append(nm);
      if (m.isOwner) {
        const cr = document.createElement("span");
        cr.className = "srv-owner-crown";
        cr.title = tr("Владелец");
        cr.innerHTML = '<svg aria-hidden="true"><use href="#i-crown"/></svg>';
        who.append(cr);
      }
      row.append(wrap, who);
      if (srv.isOwner && !m.isSelf) {
        const kick = document.createElement("button");
        kick.type = "button";
        kick.className = "btn small danger-btn";
        kick.dataset.action = "kick_server_member";
        kick.dataset.pubkey = m.pubkey;
        kick.textContent = tr("Выгнать");
        row.append(kick);
      }
      return row;
    }));
  }
  const leaveBtn = $("server-leave-btn");
  if (leaveBtn) {
    const base = srv.isOwner ? tr("Удалить сервер") : tr("Покинуть сервер");
    leaveBtn.textContent = confirmLeaveServerId === srv.id
      ? pick("Подтвердить?", "Confirm?")
      : base;
  }
}

function openServerSettingsModal(triggerEl) {
  if (!activeServerObj(state)) return;
  confirmLeaveServerId = null;
  delete $("server-rename-input").dataset.savedName;
  renderServerSettingsModal(state);
  $("server-settings-modal").dataset.serverId = activeServerObj(state).id;
  openDialogFrom($("server-settings-modal"), triggerEl);
}

/* ---------------- chat, voice & 1080p60 screen share ---------------- */

let screenSocket = null;
let activeScreenUrl = null;
/** @type {Map<string, { decoder: VideoDecoder | null, codec: string | null, needKeyframe: boolean, expectedFrameId: number | null }>} */
const streamDecoders = new Map();

function extractAvcCodecFromAnnexB(data) {
  for (let i = 0; i + 7 < data.length; i++) {
    if (data[i] === 0 && data[i + 1] === 0) {
      let nal = -1;
      if (data[i + 2] === 1) nal = i + 3;
      else if (data[i + 2] === 0 && data[i + 3] === 1) nal = i + 4;
      if (nal >= 0 && nal + 3 < data.length) {
        if ((data[nal] & 0x1f) === 7) {
          const hex = (b) => b.toString(16).padStart(2, "0").toUpperCase();
          return `avc1.${hex(data[nal + 1])}${hex(data[nal + 2])}${hex(data[nal + 3])}`;
        }
        i = nal;
      }
    }
  }
  return null;
}

function disposeDecoder(st) {
  const decoder = st.decoder;
  st.decoder = null;
  st.codec = null;
  st.needKeyframe = true;
  st.expectedFrameId = null;
  st.decodingSince = 0;
  if (st.pendingFrame) st.pendingFrame.close();
  st.pendingFrame = null;
  try { decoder?.close(); } catch {}
}

let screenWatchdog = null;
function stopScreenPlayer() {
  activeScreenUrl = null;
  clearInterval(screenWatchdog);
  screenWatchdog = null;
  if (screenSocket) {
    const ws = screenSocket;
    screenSocket = null;
    ws.onmessage = ws.onclose = ws.onerror = null;
    try { ws.close(); } catch {}
  }
  for (const st of streamDecoders.values()) disposeDecoder(st);
  if (streamDecoders.size) {
    $("screen-grid").dataset.key = "";
    $("call-grid").dataset.key = "";
  }
  streamDecoders.clear();
}

function requestStreamKeyframe(sid, st) {
  const now = performance.now();
  if (now - st.lastKfReqAt < 950) return;
  st.lastKfReqAt = now;
  send("call_request_keyframe", { stream_id: sid });
}

function streamState(sid) {
  if (!streamDecoders.has(sid)) {
    streamDecoders.set(sid, {
      decoder: null, codec: null, needKeyframe: true, expectedFrameId: null,
      pendingFrame: null, rafScheduled: false, lastKfReqAt: -Infinity,
      decoderMode: 0, decodingSince: 0, lastPaint: 0, canvas: null,
      createdAt: performance.now(),
    });
  }
  return streamDecoders.get(sid);
}

// The preview and full-size tile take turns owning the same canvas. A new
// element would be blank until another frame arrives on a static desktop.
function streamCanvas(s) {
  const st = streamState(s.streamId);
  if (!st.canvas) {
    const canvas = document.createElement("canvas");
    canvas.dataset.streamId = s.streamId;
    canvas.width = s.width || 1920;
    canvas.height = s.height || 1080;
    st.canvas = canvas;
  }
  st.canvas.style.transform = "";
  return st.canvas;
}

function recoverDecoder(sid, st) {
  disposeDecoder(st);
  st.decoderMode = Math.min(2, st.decoderMode + 1);
  requestStreamKeyframe(sid, st);
}

function checkScreenPlayback() {
  if (!activeScreenUrl || document.hidden) return;
  if (!screenSocket || screenSocket.readyState >= WebSocket.CLOSING) {
    ensureScreenSocket(activeScreenUrl);
    return;
  }
  const now = performance.now();
  for (const [sid, st] of streamDecoders) {
    if (!st.canvas?.isConnected) continue;
    if (st.decodingSince && now - st.decodingSince > 1800) recoverDecoder(sid, st);
    const watched = watchedStreamIds.includes(sid);
    const waiting = !st.lastPaint || st.needKeyframe;
    const stale = now - (st.lastPaint || st.createdAt);
    // Static shares send an IDR every 8 s. Leave healthy idle streams alone.
    if (watched && ((waiting && stale > 1100) || stale > 10000)) {
      requestStreamKeyframe(sid, st);
    }
    const tile = st.canvas.closest(".screen-tile");
    if (tile) {
      const stalled = watched && ((!st.lastPaint && stale > 1200) || stale > 11000);
      tile.classList.toggle("is-reconnecting", stalled);
      if (stalled) tile.dataset.status = pick("Восстанавливаем трансляцию…", "Reconnecting to stream…");
    }
  }
}

function getOrCreateStreamState(sid) {
  const st = streamState(sid);
  if (!st.decoder || st.decoder.state === "closed") {
    st.codec = null;
    st.needKeyframe = true;
    st.expectedFrameId = null;
    const decoder = new VideoDecoder({
      output(frame) {
        if (st.decoder !== decoder) { frame.close(); return; }
        st.pendingFrame?.close();
        st.pendingFrame = frame;
        if (st.rafScheduled) return;
        st.rafScheduled = true;
        requestAnimationFrame(() => {
          st.rafScheduled = false;
          const f = st.pendingFrame;
          st.pendingFrame = null;
          if (!f) return;
          try {
            const canvas = st.canvas;
            if (!canvas?.isConnected) return;
            if (canvas.width !== f.displayWidth || canvas.height !== f.displayHeight) {
              canvas.width = f.displayWidth;
              canvas.height = f.displayHeight;
            }
            const ctx = canvas.getContext("2d", { alpha: false });
            if (!ctx || ctx.isContextLost?.()) {
              st.canvas = null;
              canvas.replaceWith(streamCanvas({ streamId: sid, width: f.displayWidth, height: f.displayHeight }));
              recoverDecoder(sid, st);
              return;
            }
            ctx.drawImage(f, 0, 0);
            st.lastPaint = performance.now();
            st.decodingSince = 0;
            canvas.closest(".screen-tile")?.classList.remove("is-reconnecting");
          } catch {
            recoverDecoder(sid, st);
          } finally {
            f.close();
          }
        });
      },
      error() {
        // Decoder errors can be asynchronous. Retrying the same GPU mode can
        // otherwise loop forever, even though configure() returned normally.
        if (st.decoder === decoder) recoverDecoder(sid, st);
      },
    });
    st.decoder = decoder;
  }
  return st;
}

function configureStreamDecoder(st, codec, width, height) {
  if (!st.decoder || st.decoder.state === "closed") return false;
  // The encoded size is optional: when unknown, let the decoder take it from
  // the H.264 SPS instead of forcing a wrong codedWidth/codedHeight.
  const size = width && height ? { codedWidth: width, codedHeight: height } : {};
  const modes = ["prefer-hardware", "prefer-software", "no-preference"];
  for (; st.decoderMode < modes.length; st.decoderMode++) {
    const hw = modes[st.decoderMode];
    try {
      st.decoder.configure({
        codec,
        ...size,
        hardwareAcceleration: hw,
        optimizeForLatency: true,
      });
      st.codec = codec;
      return true;
    } catch {
      // try next mode
    }
  }
  return false;
}

function ensureScreenSocket(url) {
  if (!url) {
    stopScreenPlayer();
    return;
  }
  if (activeScreenUrl === url && screenSocket && screenSocket.readyState <= 1) return;
  if (activeScreenUrl !== url) stopScreenPlayer();
  else for (const st of streamDecoders.values()) disposeDecoder(st);
  activeScreenUrl = url;
  if (typeof VideoDecoder === "undefined") {
    toast(tr("Видеодекодер WebCodecs недоступен."));
    return;
  }

  const ws = new WebSocket(url);
  ws.binaryType = "arraybuffer";
  ws.onerror = () => { try { ws.close(); } catch {} };
  ws.onclose = () => {
    if (screenSocket === ws) {
      screenSocket = null;
      for (const st of streamDecoders.values()) disposeDecoder(st);
    }
  };
  if (!screenWatchdog) screenWatchdog = setInterval(checkScreenPlayback, 600);
  ws.onmessage = (ev) => {
    if (ws !== screenSocket) return;
    const buf = new Uint8Array(ev.data);
    // Wire format: [flags:1][stream_id:8][frame_id:4][ts_ms:8][w:2][h:2][annex_b...]
    if (buf.length <= 25) return;
    const key = (buf[0] & 1) !== 0;
    const dv = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);
    const sid = dv.getBigUint64(1, false).toString(16).padStart(16, "0");
    const frameId = dv.getUint32(9, false);
    const tsMs = Number(dv.getBigUint64(13, false));
    const frameW = dv.getUint16(21, false);
    const frameH = dv.getUint16(23, false);
    const nal = buf.subarray(25);

    if (!streamDecoders.get(sid)?.canvas) return;
    const st = getOrCreateStreamState(sid);

    if (key) {
      // If the decoder backed up while a fresh keyframe arrived, flush stale backlog immediately.
      if (st.decoder.state === "configured" && st.decoder.decodeQueueSize > 4) {
        try { st.decoder.reset(); } catch {}
        st.codec = null;
      }
      const codec = extractAvcCodecFromAnnexB(nal) || st.codec || "avc1.4D402A";
      if (st.decoder.state !== "configured" || st.codec !== codec) {
        if (!configureStreamDecoder(st, codec, frameW, frameH)) return recoverDecoder(sid, st);
      }
      st.needKeyframe = false;
      st.expectedFrameId = (frameId + 1) >>> 0;
    } else {
      if (st.decoder.state !== "configured" || st.needKeyframe) {
        requestStreamKeyframe(sid, st);
        return;
      }
      // Anti-buffering guard: if WebView2 fell behind by > 6 queued frames, drop backlog
      // immediately and ask the sender for a fresh keyframe instead of lagging seconds behind.
      if (st.decoder.decodeQueueSize > 6) {
        try { st.decoder.reset(); } catch {}
        st.codec = null;
        st.needKeyframe = true;
        st.expectedFrameId = null;
        requestStreamKeyframe(sid, st);
        return;
      }
      // Strict continuity guard: never feed a P-frame if a preceding frame was dropped,
      // and immediately request a fresh IDR so recovery takes ~50 ms instead of waiting 4 s.
      if (st.expectedFrameId !== null && frameId !== st.expectedFrameId) {
        st.needKeyframe = true;
        st.expectedFrameId = null;
        requestStreamKeyframe(sid, st);
        return;
      }
      st.expectedFrameId = (frameId + 1) >>> 0;
    }

    try {
      if (!st.decodingSince) st.decodingSince = performance.now();
      st.decoder.decode(new EncodedVideoChunk({
        type: key ? "key" : "delta",
        timestamp: tsMs * 1000,
        data: nal,
      }));
    } catch {
      recoverDecoder(sid, st);
    }
  };
  screenSocket = ws;
}

function formatTime(ts) {
  if (!ts) return "";
  const d = new Date(ts * 1000);
  return d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

function dayKey(ts) {
  if (!ts) return "";
  const d = new Date(ts * 1000);
  return `${d.getFullYear()}-${d.getMonth()}-${d.getDate()}`;
}

function formatDateLabel(ts) {
  const d = new Date(ts * 1000);
  const now = new Date();
  const today = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
  const target = new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  const diffDays = Math.round((today - target) / 86400000);
  if (diffDays === 0) return pick("Сегодня", "Today");
  if (diffDays === 1) return pick("Вчера", "Yesterday");
  const locale = language?.value === "en" ? "en-US" : "ru-RU";
  const opts = d.getFullYear() === now.getFullYear()
    ? { day: "numeric", month: "long" }
    : { day: "numeric", month: "long", year: "numeric" };
  return d.toLocaleDateString(locale, opts);
}

function updateScrollBottomBtn() {
  const box = $("chat-messages");
  const btn = $("chat-scroll-bottom");
  if (!box || !btn) return;
  const dist = box.scrollHeight - box.scrollTop - box.clientHeight;
  const visible = dist > 180;
  btn.classList.toggle("is-visible", visible);
  btn.setAttribute("aria-hidden", String(!visible));
  btn.tabIndex = visible ? 0 : -1;
}

function setToggleIcon(btnId, active, iconOn, iconOff, labelOn, labelOff) {
  const btn = $(btnId);
  if (!btn) return;
  const on = Boolean(active);
  btn.classList.toggle("danger", on);
  const pressed = String(on);
  if (btn.getAttribute("aria-pressed") !== pressed) btn.setAttribute("aria-pressed", pressed);
  const id = btnId.split("-").pop();
  const binding = hotkeys[id === "cam" ? "camera" : id];
  const shortcut = binding?.code && !btn.disabled ? " (" + formatHotkey(binding) + ")" : "";
  const title = (on ? labelOff : labelOn) + shortcut;
  if (btn.title !== title) {
    btn.title = title;
    btn.setAttribute("aria-label", title);
  }
  const nextHref = on ? iconOff : iconOn;
  const use = btn.querySelector("use");
  if (use && use.getAttribute("href") !== nextHref) use.setAttribute("href", nextHref);
}

/** One screen-share tile: canvas + cinema fullscreen top bar + clean bottom hover bar. */
function buildStreamTile(s, isFocused, canFocus = true) {
  const tile = document.createElement("div");
  tile.className = "screen-tile";
  if (isFocused) tile.classList.add("is-focused");
  if (!canFocus) tile.classList.add("is-single");
  tile.dataset.streamId = s.streamId;
  tile.style.setProperty("--ar", String((s.width || 16) / (s.height || 9)));

  const canvas = streamCanvas(s);

  // Fullscreen top bar: avatar + streamer name + resolution
  const topBar = document.createElement("div");
  topBar.className = "fs-top-bar";
  const topWho = document.createElement("div");
  topWho.className = "fs-top-who";
  const topAv = document.createElement("span");
  topAv.className = "avatar";
  avatar(topAv, s.name, s.id);
  const topName = document.createElement("b");
  topName.textContent = s.isSelf ? `${s.name} (${tr("Вы")})` : s.name;
  const topMeta = document.createElement("span");
  topMeta.className = "fs-top-meta";
  topMeta.textContent = `${s.height || 1080}p · ${s.fps || 60} FPS`;
  topWho.append(topAv, topName, topMeta);
  topBar.append(topWho);

  const bar = document.createElement("div");
  bar.className = "screen-bar";

  const btn = (action, icon, title, extraClass = "") => {
    const b = document.createElement("button");
    b.type = "button";
    b.className = extraClass ? `tile-btn ${extraClass}` : "tile-btn";
    b.dataset.action = action;
    b.dataset.stream = s.streamId;
    b.title = title;
    b.setAttribute("aria-label", title);
    b.innerHTML = `<svg aria-hidden="true"><use href="#${icon}"/></svg>`;
    return b;
  };

  // Left slot: inline label (windowed mode) + volume controls (both modes)
  const leftGroup = document.createElement("div");
  leftGroup.className = "fs-bar-left";
  const lbl = document.createElement("span");
  lbl.className = "screen-label fs-hide";
  const who = document.createElement("b");
  who.textContent = s.isSelf ? `${s.name} (${tr("Вы")})` : s.name;
  const meta = document.createElement("small");
  meta.textContent = `${s.width}×${s.height} · ${s.fps} FPS`;
  lbl.append(who, meta);
  bar.append(lbl);

  if (!s.isSelf) {
    const volPct = Math.round((s.volume ?? 1) * 100);
    if (volPct > 0) lastScreenVolByPeer.set(s.id, volPct);
    const volWrap = document.createElement("div");
    volWrap.className = "tile-vol-wrap";
    const muteBtn = btn("tile_vol_mute", volPct === 0 ? "i-volume-off" : "i-volume", tr("Звук трансляции"));
    muteBtn.classList.add("tile-vol-btn");
    muteBtn.dataset.peerId = s.id;
    const vol = document.createElement("input");
    vol.type = "range";
    vol.min = "0";
    vol.max = "200";
    vol.value = String(volPct);
    vol.className = "tile-vol";
    vol.style.setProperty("--pct", `${Math.round(volPct / 2)}%`);
    vol.dataset.peerId = s.id;
    vol.title = tr("Громкость трансляции");
    volWrap.append(muteBtn, vol);
    leftGroup.append(volWrap);
  }
  bar.append(leftGroup);

  // Center slot (fullscreen only): 2-button pill (mute, deafen) + detached circular hangup
  const centerGroup = document.createElement("div");
  centerGroup.className = "fs-bar-center";
  const centerPill = document.createElement("div");
  centerPill.className = "fs-bar-pill";
  const fsMute = document.createElement("button");
  fsMute.type = "button";
  fsMute.className = "round fs-call-mute";
  fsMute.dataset.action = "call_toggle_mute";
  fsMute.innerHTML = '<svg aria-hidden="true"><use href="#i-mic"/></svg>';
  const fsDeaf = document.createElement("button");
  fsDeaf.type = "button";
  fsDeaf.className = "round fs-call-deafen";
  fsDeaf.dataset.action = "call_toggle_deafen";
  fsDeaf.innerHTML = '<svg aria-hidden="true"><use href="#i-headset"/></svg>';
  centerPill.append(fsMute, fsDeaf);
  const fsHang = document.createElement("button");
  fsHang.type = "button";
  fsHang.className = "round call-hangup-btn fs-hangup-btn";
  fsHang.dataset.action = "call_leave";
  fsHang.title = tr("Завершить звонок");
  fsHang.setAttribute("aria-label", tr("Завершить звонок"));
  fsHang.innerHTML = '<svg aria-hidden="true"><use href="#i-hangup"/></svg>';
  centerGroup.append(centerPill, fsHang);
  bar.append(centerGroup);

  // Right slot: zoom controls (mini-window shows reset chip only when zoomed; fullscreen shows full - 100% +) + unfocus/fullscreen
  const rightGroup = document.createElement("div");
  rightGroup.className = "fs-bar-right";
  const zoomGroup = document.createElement("div");
  zoomGroup.className = "tile-zoom-group";
  const zOut = btn("tile_zoom_out", "i-minus", pick("Отдалить", "Zoom out"), "fs-only");
  const zVal = document.createElement("button");
  zVal.type = "button";
  zVal.className = "tile-zoom-val";
  zVal.dataset.action = "tile_zoom_reset";
  zVal.title = pick("Сбросить масштаб (0)", "Reset zoom (0)");
  zVal.textContent = "100%";
  const zIn = btn("tile_zoom_in", "i-plus", pick("Приблизить", "Zoom in"), "fs-only");
  zoomGroup.append(zOut, zVal, zIn);
  rightGroup.append(zoomGroup);

  if (canFocus) {
    if (isFocused) {
      const unf = btn("tile_unfocus", "i-collapse", tr("Вернуть сетку"), "fs-hide");
      unf.dataset.stream = s.streamId;
      rightGroup.append(unf);
    } else {
      rightGroup.append(btn("tile_focus", "i-expand", tr("Увеличить"), "fs-hide"));
    }
  }
  rightGroup.append(btn("tile_fullscreen", "i-fullscreen", tr("На весь экран"), "fs-hide"));
  rightGroup.append(btn("tile_fullscreen", "i-exit-fs", pick("Выйти из полноэкранного режима (Esc)", "Exit fullscreen (Esc)"), "fs-only"));
  if (s.isSelf) rightGroup.append(btn("tile_hide_preview", "i-eye-off", tr("Скрыть свой превью"), "fs-hide"));
  bar.append(rightGroup);

  tile.append(canvas, topBar, bar);
  return tile;
}

/** Size every tile to the exact aspect ratio of its stream, so the video fills
 *  the tile instead of floating inside a wider or taller box (no letterbox). */
function layoutStreams() {
  const grid = $("screen-grid");
  if (!grid || grid.hidden || stageFullscreenId !== null) return;
  const rect = grid.getBoundingClientRect();
  if (rect.width < 2 || rect.height < 2) return;
  const gap = 10;
  const fit = (boxW, boxH, ar) => {
    let w = boxW;
    let h = w / ar;
    if (h > boxH) {
      h = boxH;
      w = h * ar;
    }
    return { w: Math.max(1, Math.floor(w)), h: Math.max(1, Math.floor(h)) };
  };
  const arOf = (tile) => Number(tile.style.getPropertyValue("--ar")) || 16 / 9;

  if (grid.classList.contains("is-focus")) {
    const main = grid.querySelector(".screen-tile.is-focused");
    const rail = grid.querySelector(".screen-rail");
    if (!main || !rail) return;
    const railW = rail.getBoundingClientRect().width || Math.min(220, rect.width * 0.22);
    const box = fit(rect.width - railW - gap, rect.height, arOf(main));
    main.style.width = `${box.w}px`;
    main.style.height = `${box.h}px`;
    for (const tile of rail.querySelectorAll(".screen-tile")) {
      const size = fit(railW, rect.height, arOf(tile));
      tile.style.width = `${size.w}px`;
      tile.style.height = `${size.h}px`;
    }
    return;
  }

  const tiles = [...grid.querySelectorAll(".screen-tile")];
  if (!tiles.length) return;
  const n = tiles.length;
  // Pick the column count that maximizes usable 16:9 area inside the stage.
  let bestCols = 1;
  let bestArea = 0;
  for (let cols = 1; cols <= Math.min(n, 3); cols++) {
    const rows = Math.ceil(n / cols);
    const cw = (rect.width - gap * (cols - 1)) / cols;
    const ch = (rect.height - gap * (rows - 1)) / rows;
    if (cw < 40 || ch < 40) continue;
    const sample = fit(cw, ch, arOf(tiles[0]));
    const area = sample.w * sample.h;
    if (area > bestArea) {
      bestArea = area;
      bestCols = cols;
    }
  }
  const cols = bestCols;
  const rows = Math.ceil(n / cols);
  const cellW = (rect.width - gap * (cols - 1)) / cols;
  const cellH = (rect.height - gap * (rows - 1)) / rows;
  for (const tile of tiles) {
    const size = fit(cellW, cellH, arOf(tile));
    tile.style.width = `${size.w}px`;
    tile.style.height = `${size.h}px`;
  }
  if (fsZoom > 1.01) applyFsTransform();
}

/** Compute balanced, non-overlapping 16:9 card sizing for #call-grid (1..16+ users + stream previews)
 *  so odd rows stay centered, everything fits cleanly without overlapping controls, and large
 *  channels scroll smoothly from the top without clipping the first row or leftmost strip card. */
function layoutCallGrid() {
  const stage = $("call-stage");
  const wrap = $("call-strip-wrap");
  const grid = $("call-grid");
  if (!stage || stage.hidden || !wrap || !grid) return;

  if (stage.classList.contains("has-streams")) {
    grid.style.removeProperty("--card-w");
    grid.classList.remove("is-overflowing");
    grid.classList.toggle("is-strip-overflow", grid.scrollWidth > grid.clientWidth + 2);
    return;
  }

  grid.classList.remove("is-strip-overflow");
  const cards = grid.querySelectorAll(".call-card");
  const n = cards.length;
  if (!n) {
    grid.style.removeProperty("--card-w");
    grid.classList.remove("is-overflowing");
    return;
  }

  const wrapRect = wrap.getBoundingClientRect();
  const cs = getComputedStyle(grid);
  const padX = (parseFloat(cs.paddingLeft) || 0) + (parseFloat(cs.paddingRight) || 0);
  const padY = (parseFloat(cs.paddingTop) || 0) + (parseFloat(cs.paddingBottom) || 0);
  const gap = parseFloat(cs.columnGap) || 12;
  const availW = Math.max(160, wrapRect.width - padX - 2);
  const fullStage = Boolean($("chat")?.classList.contains("is-chat-hidden"));
  const availH = Math.max(
    110,
    fullStage
      ? wrapRect.height - padY - 2
      : (stage.classList.contains("has-height") ? wrapRect.height - padY - 2 : Math.min(wrapRect.height || 260, 280) - padY),
  );
  const hasPreview = Boolean(grid.querySelector(".stream-preview-card"));
  const minW = fullStage ? (hasPreview ? 196 : 168) : (hasPreview ? 172 : 148);
  const maxW = fullStage
    ? (n === 1 ? 560 : n === 2 ? 480 : n <= 4 ? 420 : n <= 6 ? 380 : 300)
    : (n === 1 ? 300 : n <= 3 ? 256 : 216);

  let bestW = 0;
  let bestRows = Infinity;
  const maxCols = Math.min(n, Math.max(1, Math.floor((availW + gap) / (minW + gap))));
  for (let cols = 1; cols <= Math.min(n, 5); cols++) {
    const rows = Math.ceil(n / cols);
    const wByWidth = (availW - gap * (cols - 1)) / cols;
    const hByHeight = (availH - gap * (rows - 1)) / rows;
    const wByHeight = hByHeight * (16 / 9);
    const w = Math.min(maxW, wByWidth, wByHeight);
    if (w > bestW * 1.03 || (w >= bestW * 0.92 && rows < bestRows)) {
      bestW = w;
      bestRows = rows;
    }
  }

  let finalW;
  let overflowing = false;
  if (bestW >= minW) {
    finalW = Math.floor(bestW);
  } else {
    overflowing = true;
    const cols = Math.max(1, maxCols);
    finalW = Math.floor(Math.min(maxW, (availW - gap * (cols - 1)) / cols));
  }
  grid.style.setProperty("--card-w", `${Math.max(132, finalW)}px`);
  grid.classList.toggle("is-overflowing", overflowing);
}

function renderCall(next) {
  const c = next.call;
  setCollapseOpen("call-dock-wrap", Boolean(c));
  if (c) {
    text("call-dock-title", c.title);
    const sig = $("call-signal");
    const tip = $("call-ping-tip");
    const rtt = c.avgRttMs;
    const connState = c.connectionState || "";
    if (sig) sig.classList.remove("good", "fair", "poor");
    if (tip) tip.classList.remove("good", "fair", "poor");
    if (typeof rtt === "number") {
      const ms = Math.round(rtt);
      const cls = rtt < 80 ? "good" : rtt < 180 ? "fair" : "poor";
      if (sig) sig.classList.add(cls);
      if (tip) tip.classList.add(cls);
      text("call-ping-tip-text", `${ms} ${pick("мс", "ms")}`);
    } else if (connState === "ready") {
      if (sig) sig.classList.add("good");
      if (tip) tip.classList.add("good");
      text("call-ping-tip-text", pick("Подключено · ожидание участников", "Connected · waiting for others"));
    } else if (connState === "relay") {
      if (sig) sig.classList.add("fair");
      if (tip) tip.classList.add("fair");
      text("call-ping-tip-text", pick("Подключено · через релей", "Connected · via relay"));
    } else if (connState === "direct") {
      if (sig) sig.classList.add("good");
      if (tip) tip.classList.add("good");
      text("call-ping-tip-text", pick("Подключено", "Connected"));
    } else {
      text("call-ping-tip-text", c.outgoingRinging
        ? pick("Вызов…", "Calling…")
        : pick("Подключение…", "Connecting…"));
    }
    setToggleIcon("dock-mute", c.muted, "#i-mic", "#i-mic-off",
      pick("Выключить микрофон", "Mute mic"),
      pick("Включить микрофон", "Unmute mic"));
    setToggleIcon("dock-deafen", c.deafened, "#i-headset", "#i-headset-off",
      pick("Выключить звук звонка", "Deafen"),
      pick("Включить звук звонка", "Undeafen"));
  }
  const meter = $("voice-meter-fill");
  const meterVal = next.micTesting ? (next.micTestLevel ?? 0) : (c?.micLevel ?? 0);
  if (meter) meter.style.width = `${Math.round(meterVal * 100)}%`;

  const stageHere = Boolean(c && c.chatId === next.activeChat);
  const openingStage = setCallStageVisible(stageHere);
  const chatView = $("chat");
  if (!stageHere) {
    if (stageFullscreenId !== null) setStageFullscreen(null);
    resetStreamZoom();
    chatView?.classList.remove("is-chat-hidden");
    chatUnreadWhileHidden = false;
    stopScreenPlayer();
    $("screen-grid").dataset.key = "";
    $("call-grid").dataset.key = "";
    watchedStreamId = null;
    if (!c) watchedStreamIds = [];
    closePeerMenu();
    return;
  }

  // Discord-like call stage:
  // 1) Grid mode (default): participants AND active screen shares sit together as matching 16:9 tiles,
  //    each stream tile showing a live preview + "Смотреть" button.
  // 2) Focused mode (after clicking "Смотреть"): watched stream opens big in its native aspect ratio
  //    above the participants, with a middle chevron button to hide/show the bottom participant strip,
  //    and a Fullscreen button to expand to true borderless fullscreen.
  // 3) Full-stage mode ("Скрыть чат"): hides chat underneath while keeping the left Friends rail visible.
  const allStreams = c.streams || [];
  const streams = allStreams.filter((s) => !(s.isSelf && c.previewSelf === false));
  const screenGrid = $("screen-grid");
  const hasStreams = streams.length > 0 && Boolean(c.screenUrl);

  if (pendingWatchPeer) {
    if (Date.now() - pendingWatchPeer.at > 12000) {
      pendingWatchPeer = null;
    } else if (c.chatId === pendingWatchPeer.chatId) {
      const targetStream = streams.find((s) => s.id === pendingWatchPeer.peerId);
      if (targetStream) {
        watchedStreamIds = [targetStream.streamId];
        pendingWatchPeer = null;
      }
    }
  }

  watchedStreamIds = watchedStreamIds.filter((sid) => streams.some((s) => s.streamId === sid));
  focusedStreamId = watchedStreamIds[0] || null;
  if (watchedStreamIds.length === 0) {
    stripCollapsed = false;
  }
  const watchedStreams = hasStreams
    ? watchedStreamIds.map((sid) => streams.find((s) => s.streamId === sid)).filter(Boolean)
    : [];
  const isWatching = watchedStreams.length > 0;

  const isServerVoice = Boolean(c?.chatId?.startsWith("srv:"));
  const hideChat = isServerVoice || chatHiddenInCall;
  show("screen-grid", isWatching);
  show("toggle-strip-btn", isWatching);
  show("call-resizer", !hideChat);
  show("stage-note", Boolean(c.sharing && c.previewSelf === false));
  const isStripCollapsed = isWatching && stripCollapsed;
  $("call-strip-wrap")?.classList.toggle("is-collapsed", isStripCollapsed);
  $("call-stage")?.classList.toggle("is-strip-collapsed", isStripCollapsed);

  const stripBtn = $("toggle-strip-btn");
  if (stripBtn) {
    stripBtn.classList.toggle("is-collapsed", stripCollapsed);
    const stLbl = stripCollapsed
      ? pick("Показать участников", "Show participants")
      : pick("Скрыть участников", "Hide participants");
    stripBtn.title = stLbl;
    stripBtn.setAttribute("aria-label", stLbl);
  }

  chatView?.classList.toggle("is-chat-hidden", hideChat);
  const chatBtn = $("call-toggle-chat");
  if (chatBtn) {
    chatBtn.hidden = isServerVoice;
    chatBtn.classList.toggle("is-on", chatHiddenInCall);
    chatBtn.classList.toggle("has-unread", !isServerVoice && chatHiddenInCall && chatUnreadWhileHidden);
    const ctLbl = chatHiddenInCall
      ? pick("Свернуть и показать чат", "Collapse and show chat")
      : pick("Развернуть зону звонка (скрыть чат)", "Expand call stage (hide chat)");
    chatBtn.title = ctLbl;
    chatBtn.setAttribute("aria-label", ctLbl);
    chatBtn.setAttribute("aria-pressed", String(chatHiddenInCall));
    const use = chatBtn.querySelector("use");
    if (use) use.setAttribute("href", chatHiddenInCall ? "#i-collapse" : "#i-expand");
  }

  const stageEl = $("call-stage");
  stageEl.classList.toggle("has-streams", isWatching);
  // Apply saved stage height only when mode changes (never per-tick, and ignored in chat-hidden mode),
  // always clamped to safe bounds so the bottom resizer never clips .call-controls.
  const modeKey = isWatching ? "s" : "v";
  if (!stageResizing && !chatHiddenInCall && stageEl.dataset.mode !== modeKey) {
    stageEl.dataset.mode = modeKey;
    const saved = Number(localStorage.getItem(`duolink.stageHeight.${modeKey}`) || "0");
    if (saved > 0) {
      const { minH, maxH } = getStageBounds(isWatching);
      const safeH = Math.max(minH, Math.min(maxH, saved));
      stageEl.style.setProperty("--stage-h", `${safeH}px`);
      stageEl.classList.add("has-height");
    } else {
      stageEl.classList.remove("has-height");
      stageEl.style.removeProperty("--stage-h");
    }
  }

  if (hasStreams) {
    ensureScreenSocket(c.screenUrl);
    // Close decoders for streams that stopped.
    const alive = new Set(streams.map((s) => s.streamId));
    for (const [sid, st] of streamDecoders.entries()) {
      if (!alive.has(sid)) {
        disposeDecoder(st);
        streamDecoders.delete(sid);
      }
    }
  } else {
    stopScreenPlayer();
  }

  // Co-op lobby banner & button inside voice channel / call
  const lobby = c.lobby || null;
  const coopBtn = $("call-coop");
  if (coopBtn) {
    const hostingHere = Boolean(lobby?.isSelf);
    coopBtn.classList.toggle("is-on", hostingHere);
    coopBtn.setAttribute("aria-pressed", String(hostingHere));
    const clbl = hostingHere
      ? pick("Открыть лобби игры", "Open co-op lobby")
      : tr("Запустить игру для канала");
    coopBtn.title = clbl;
    coopBtn.setAttribute("aria-label", clbl);
  }
  show("call-lobby-banner", Boolean(lobby));
  if (lobby) {
    text("call-lobby-text", lobby.isSelf
      ? (lobby.starting
        ? pick("Запускаем кооп-игру для канала…", "Starting co-op game for channel…")
        : pick("Ваша игра открыта для участников канала", "Your co-op lobby is open for the channel"))
      : pick(`${lobby.hostName} запустил игру`, `${lobby.hostName} started a game`));
    show("call-lobby-join", !lobby.isSelf);
    show("call-lobby-open", Boolean(lobby.isSelf));
    show("call-lobby-stop", Boolean(lobby.isSelf));
  }

  if (isWatching && watchedStreams.length > 0) {
    screenGrid.dataset.count = String(watchedStreams.length);
    const sKey = watchedStreams.map((s) => `${s.streamId}:${s.width}x${s.height}@${s.fps}`).join("|");
    if (screenGrid.dataset.key !== sKey) {
      screenGrid.dataset.key = sKey;
      screenGrid.classList.remove("is-focus");
      resetStreamZoom();
      screenGrid.replaceChildren(...watchedStreams.map((s) => buildStreamTile(s, true, true)));
    } else {
      for (const s of watchedStreams) {
        const tile = screenGrid.querySelector(`.screen-tile[data-stream-id="${s.streamId}"]`);
        if (!tile) continue;
        const topAv = tile.querySelector(".fs-top-who .avatar");
        if (topAv) avatar(topAv, s.name, s.id);
        if (!s.isSelf) {
          const pct = Math.round((s.volume ?? 1) * 100);
          const inp = tile.querySelector(`.tile-vol[data-peer-id="${s.id}"]`);
          if (inp && document.activeElement !== inp && Number(inp.value) !== pct) {
            inp.value = String(pct);
            inp.style.setProperty("--pct", `${Math.round(pct / 2)}%`);
          }
          const use = tile.querySelector(`.tile-vol-btn[data-peer-id="${s.id}"] use`);
          if (use) use.setAttribute("href", pct === 0 ? "#i-volume-off" : "#i-volume");
        }
      }
    }
    // Keep fullscreen call controls synced with mute/deafen state.
    for (const mb of screenGrid.querySelectorAll(".fs-call-mute")) {
      mb.classList.toggle("danger", Boolean(c.muted));
      mb.setAttribute("aria-pressed", String(Boolean(c.muted)));
      const u = mb.querySelector("use");
      if (u) u.setAttribute("href", c.muted ? "#i-mic-off" : "#i-mic");
    }
    for (const db of screenGrid.querySelectorAll(".fs-call-deafen")) {
      db.classList.toggle("danger", Boolean(c.deafened));
      db.setAttribute("aria-pressed", String(Boolean(c.deafened)));
      const u = db.querySelector("use");
      if (u) u.setAttribute("href", c.deafened ? "#i-headset-off" : "#i-headset");
    }
    if (stageFullscreenId !== null) {
      const alive = streams.some((s) => s.streamId === stageFullscreenId);
      if (!alive) setStageFullscreen(null);
      for (const tile of screenGrid.querySelectorAll(".screen-tile")) {
        tile.classList.toggle("is-fs", tile.dataset.streamId === stageFullscreenId);
      }
    }
    layoutStreams();
    const nextAudioKey = watchedStreams.map((s) => s.id).sort().join(",");
    if (nextAudioKey !== watchedStreamId) {
      watchedStreamId = nextAudioKey;
      send("call_watch_screens", { ids: watchedStreams.map((s) => s.id) });
    }
  } else {
    if (stageFullscreenId !== null) setStageFullscreen(null);
    resetStreamZoom();
    if (screenGrid.dataset.key !== "") {
      screenGrid.dataset.key = "";
      screenGrid.replaceChildren();
      screenGrid.classList.remove("is-focus");
    }
    if (watchedStreamId !== null) {
      watchedStreamId = null;
      send("call_watch_screens", { ids: [] });
    }
  }

  setToggleIcon("call-mute", c.muted, "#i-mic", "#i-mic-off",
    pick("Выключить микрофон", "Mute mic"),
    pick("Включить микрофон", "Unmute mic"));
  setToggleIcon("call-deafen", c.deafened, "#i-headset", "#i-headset-off",
    pick("Выключить звук звонка", "Deafen"),
    pick("Включить звук звонка", "Undeafen"));
  setToggleIcon("call-screen", c.sharing, "#i-screen", "#i-screen-off",
    tr("Демонстрация экрана"),
    pick("Остановить демонстрацию экрана", "Stop screen sharing"));
  const camBtn = $("call-cam");
  if (camBtn) {
    const camUnavailable = !c.hasCamera && !c.cameraOn;
    camBtn.disabled = camUnavailable;
    camBtn.classList.toggle("cam-disabled", camUnavailable);
    if (camUnavailable) {
      setToggleIcon("call-cam", true, "#i-cam", "#i-cam-off",
        pick("Камера недоступна", "Camera unavailable"),
        pick("Камера недоступна", "Camera unavailable"));
      camBtn.classList.remove("danger");
    } else {
      setToggleIcon("call-cam", !!c.cameraOn, "#i-cam", "#i-cam-off",
        pick("Включить камеру", "Turn on camera"),
        pick("Выключить камеру", "Turn off camera"));
    }
  }

  // Flicker-free unified 16:9 grid: participants + non-watched active stream preview tiles!
  const previewStreams = hasStreams
    ? streams.filter((s) => !watchedStreamIds.includes(s.streamId))
    : [];
  const canSplitAdd = isWatching && watchedStreams.length < 4;
  const grid = $("call-grid");
  const rosterKey = language.value + "|" + c.participants.map((p) => `${p.id}:${p.name}:${p.isSelf}`).join("|")
    + "||" + (canSplitAdd ? "1" : "0")
    + "||" + previewStreams.map((s) => `${s.streamId}:${s.name}:${s.width}x${s.height}`).join("|");
  if (grid.dataset.key !== rosterKey) {
    grid.dataset.key = rosterKey;
    const nodes = c.participants.map((p) => {
      const card = document.createElement("div");
      card.className = "call-card";
      card.dataset.peerId = p.id;
      card.dataset.isSelf = p.isSelf ? "1" : "0";
      if (!p.isSelf) card.title = tr("Правый клик — настройки звука");
      const av = document.createElement("span");
      av.className = "avatar";
      avatar(av, p.name, p.id);
      const wrap = document.createElement("span");
      wrap.className = "avatar-wrap";
      const flag = document.createElement("span");
      flag.className = "share-flag";
      flag.hidden = !p.sharing;
      flag.title = tr("Показывает экран");
      flag.innerHTML = '<svg aria-hidden="true"><use href="#i-screen"/></svg>';
      wrap.append(av, flag);
      const caption = document.createElement("div");
      caption.className = "call-card-caption";
      const name = document.createElement("b");
      name.textContent = p.name;
      const note = document.createElement("small");
      note.hidden = true;
      caption.append(name, note);
      const badges = document.createElement("span");
      badges.className = "card-status-badges";
      const bm = document.createElement("span");
      bm.className = "status-badge badge-muted";
      bm.hidden = true;
      bm.innerHTML = '<svg aria-hidden="true"><use href="#i-mic-off"/></svg>';
      const bd = document.createElement("span");
      bd.className = "status-badge badge-deafened";
      bd.hidden = true;
      bd.title = pick("Звук выключен", "Deafened");
      bd.innerHTML = '<svg aria-hidden="true"><use href="#i-headset-off"/></svg>';
      badges.append(bm, bd);
      card.append(badges, wrap, caption);
      applyCardTint(card, p.id, next.avatars?.[p.id]);
      return card;
    });
    for (const s of previewStreams) {
      const card = document.createElement("div");
      card.className = "call-card stream-preview-card";
      card.dataset.streamId = s.streamId;
      card.dataset.action = "watch_stream_tile";
      card.dataset.stream = s.streamId;
      card.title = pick("Нажмите, чтобы смотреть демонстрацию", "Click to watch stream");

      const canvas = streamCanvas(s);

      const scrim = document.createElement("div");
      scrim.className = "stream-preview-scrim";
      const meta = document.createElement("div");
      meta.className = "stream-preview-meta";
      const ico = document.createElement("span");
      ico.className = "stream-preview-ico";
      ico.setAttribute("aria-hidden", "true");
      ico.innerHTML = '<svg aria-hidden="true"><use href="#i-screen"/></svg>';
      const nm = document.createElement("span");
      nm.className = "stream-preview-name";
      nm.textContent = s.isSelf ? `${s.name} (${tr("Вы")})` : s.name;
      meta.append(ico, nm);

      const acts = document.createElement("div");
      acts.className = "stream-preview-actions";
      const watchBtn = document.createElement("button");
      watchBtn.type = "button";
      watchBtn.className = "stream-watch-btn";
      watchBtn.dataset.action = "watch_stream_tile";
      watchBtn.dataset.stream = s.streamId;
      watchBtn.textContent = pick("Смотреть", "Watch");
      acts.append(watchBtn);
      if (canSplitAdd) {
        const addBtn = document.createElement("button");
        addBtn.type = "button";
        addBtn.className = "stream-add-btn";
        addBtn.dataset.action = "watch_stream_add";
        addBtn.dataset.stream = s.streamId;
        addBtn.textContent = `+ ${tr("Рядом")}`;
        acts.append(addBtn);
      }

      scrim.append(meta, acts);
      card.append(canvas, scrim);
      nodes.push(card);
    }
    grid.replaceChildren(...nodes);
  }
  for (const p of c.participants) {
    const card = grid.querySelector(`.call-card[data-peer-id="${p.id}"]`);
    if (!card) continue;
    const av = card.querySelector(".avatar");
    if (av) avatar(av, p.name, p.id);
    applyCardTint(card, p.id, next.avatars?.[p.id]);
    card.classList.toggle("speaking", Boolean(p.speaking));
    card.classList.toggle("is-ringing", Boolean(p.ringing));
    card.dataset.sharing = p.sharing ? "1" : "0";
    const badge = card.querySelector(".share-flag");
    if (badge) badge.hidden = !p.sharing;
    const bm = card.querySelector(".badge-muted");
    if (bm) {
      const showMuted = !p.ringing && Boolean(p.muted || p.localMuted);
      bm.hidden = !showMuted;
      if (showMuted) {
        bm.title = p.localMuted
          ? tr("Вы отключили звук участника")
          : pick("Микрофон выключен", "Mic muted");
      }
    }
    const bd = card.querySelector(".badge-deafened");
    if (bd) bd.hidden = p.ringing || !p.deafened;
    const note = card.querySelector("small");
    if (note) {
      // Mute and deafen already have badges. Keep personal volume in the peer menu.
      const nextText = p.ringing ? pick("Вызов…", "Calling…") : "";
      if (note.textContent !== nextText) note.textContent = nextText;
      note.hidden = !nextText;
    }
  }
  clampStageHeight();
  layoutCallGrid();
  if (openingStage) animateCallStageOpen();
}

function renderChat(next) {
  renderCall(next);
  const cid = next.activeChat;
  if (!cid) return;
  if (lastActiveChatForComposer !== cid) {
    lastActiveChatForComposer = cid;
    cancelComposerMode(false);
  }
  const isServerChat = cid.startsWith("srv:");
  const srvMatch = isServerChat ? findServerChannel(next, cid) : null;
  const isGroup = cid.startsWith("grp:");
  const friend = !isGroup && !isServerChat ? next.friends.find((f) => f.chatId === cid) : null;
  const group = isGroup ? (next.groups || []).find((g) => g.chatId === cid) : null;
  const title = srvMatch
    ? srvMatch.channel.name
    : friend ? friend.name : group ? group.name : cid;
  if (srvMatch) {
    show("chat-avatar", false);
    show("chat-channel-icon", true);
    const isVoiceCh = srvMatch.channel.kind === "voice";
    $("chat-channel-icon")?.classList.toggle("is-voice", isVoiceCh);
    $("chat-channel-icon-use")?.setAttribute("href", isVoiceCh ? "#i-volume" : "#i-hash");
  } else {
    show("chat-avatar", true);
    show("chat-channel-icon", false);
    avatar($("chat-avatar"), title, friend?.id);
  }
  text("chat-title", title);
  text("chat-sub", srvMatch
    ? (srvMatch.channel.kind === "voice"
      ? `${srvMatch.server.name} · ${pick(`${srvMatch.channel.occupants.length} в канале`, `${srvMatch.channel.occupants.length} in channel`)}`
      : srvMatch.server.name)
    : friend
      ? (friend.online ? tr("В сети") : tr("Офлайн"))
      : group ? pick(`${group.memberCount} участн.`, `${group.memberCount} members`) : "");
  const inThisCall = Boolean(next.call && next.call.chatId === cid);
  show("chat-call-btn", !inThisCall && !srvMatch);
  show("chat-game-btn", Boolean(friend));
  show("chat-leave-group", Boolean(group));
  renderVoiceDrawer(next, srvMatch);

  const typing = next.typing || [];
  show("chat-typing", typing.length > 0);
  if (typing.length > 0) {
    text("chat-typing", typing.length === 1
      ? pick(`${typing[0]} печатает…`, `${typing[0]} is typing…`)
      : pick(`${typing.join(", ")} печатают…`, `${typing.join(", ")} are typing…`));
  }

  const list = next.messages || [];
  const box = $("chat-messages");
  // Only include inThisCall in memo key when chat is empty (welcome card buttons),
  // so existing messages & images never flash when starting/ending a call.
  const key = JSON.stringify([language.value, cid, list, list.length === 0 ? inThisCall : 0, avatarsKey(next.avatars)]);
  if (box.dataset.key === key) return;
  const chatChanged = lastRenderedChatId !== cid;
  const hadPriorChat = lastRenderedChatId !== null;
  lastRenderedChatId = cid;
  const atBottom = chatChanged || box.scrollHeight - box.scrollTop - box.clientHeight < 60;
  box.dataset.key = key;
  if (chatChanged && hadPriorChat && canAnimate()) {
    box.classList.remove("is-chat-swap");
    void box.offsetWidth;
    box.classList.add("is-chat-swap");
  }
  if (list.length === 0) {
    const welcome = document.createElement("div");
    welcome.className = "chat-welcome";
    const av = document.createElement("span");
    av.className = "avatar large";
    if (srvMatch) {
      av.innerHTML = `<svg aria-hidden="true"><use href="${srvMatch.channel.kind === "voice" ? "#i-volume" : "#i-hash"}"/></svg>`;
    } else {
      avatar(av, title, friend?.id);
    }
    const h = document.createElement("h3");
    h.textContent = srvMatch
      ? (srvMatch.channel.kind === "voice" ? title : `# ${title}`)
      : title;
    const p = document.createElement("p");
    p.className = "muted";
    p.textContent = srvMatch
      ? pick(`Начало канала «${title}» на сервере ${srvMatch.server.name}.`, `Welcome to ${title} in ${srvMatch.server.name}.`)
      : friend
        ? tr("Напишите сообщение, позвоните или позовите в игру.")
        : tr("Сообщений пока нет. Напишите первым или начните групповой звонок.");
    welcome.append(av, h, p);
    if (!inThisCall && !srvMatch) {
      const actions = document.createElement("div");
      actions.className = "chat-welcome-actions";
      actions.append(button("Позвонить", "chat_call", "", true));
      if (friend) actions.append(button("Позвать в игру", "chat_invite_game", "", false));
      welcome.append(actions);
    }
    box.replaceChildren(welcome);
    updateScrollBottomBtn();
    return;
  }
  const msgById = new Map(list.map((x) => [x.id, x]));
  const prevSeen = seenMsgIdsByChat.get(cid);
  const prevReacts = seenReactionsByChat.get(cid);
  const nextReacts = new Set();
  const rows = [];
  let prevSender = null;
  let prevTs = 0;
  let prevDay = "";
  for (const m of list) {
    const dk = dayKey(m.ts);
    if (dk && dk !== prevDay) {
      prevDay = dk;
      prevSender = null;
      const sep = document.createElement("div");
      sep.className = "msg-date-sep";
      sep.textContent = formatDateLabel(m.ts);
      rows.push(sep);
    }
    const grouped = m.sender === prevSender && Math.abs(m.ts - prevTs) < 300 && m.kind === "text" && !m.replyTo;
    prevSender = m.sender;
    prevTs = m.ts;
    const isNew = Boolean(!chatChanged && prevSeen && !prevSeen.has(m.id));
    const row = document.createElement("div");
    row.className = `msg${grouped ? " grouped" : ""}${isNew ? " is-new" : ""}`;
    row.dataset.msgId = m.id;
    const gutter = document.createElement("div");
    gutter.className = "msg-gutter";
    if (!grouped) {
      const av = document.createElement("span");
      av.className = "avatar small";
      avatar(av, m.senderName, m.sender);
      gutter.append(av);
    }
    const body = document.createElement("div");
    body.className = "msg-body";
    if (m.replyTo) {
      const target = msgById.get(m.replyTo);
      const quote = document.createElement("div");
      quote.className = "msg-reply-quote";
      if (target) {
        const who = document.createElement("b");
        who.textContent = `↩ ${target.senderName}`;
        const snip = document.createElement("span");
        snip.textContent = (target.body || "").replace(/\s+/g, " ").slice(0, 90);
        quote.append(who, snip);
      } else {
        const snip = document.createElement("span");
        snip.textContent = pick("↩ Сообщение удалено", "↩ Message deleted");
        quote.append(snip);
      }
      body.append(quote);
    }
    if (!grouped) {
      const meta = document.createElement("div");
      meta.className = "msg-meta";
      const who = document.createElement("b");
      who.textContent = m.senderName;
      const t = document.createElement("time");
      t.textContent = formatTime(m.ts);
      meta.append(who, t);
      body.append(meta);
    }
    if (m.kind === "image" && m.meta) {
      const img = document.createElement("img");
      img.className = "msg-img";
      img.src = `/att/${encodeURIComponent(m.meta)}`;
      img.alt = m.body;
      img.dataset.action = "open_lightbox";
      img.dataset.file = m.meta;
      body.append(img);
    } else if (m.kind === "file" && m.meta) {
      const card = document.createElement("button");
      card.type = "button";
      card.className = "msg-card";
      card.dataset.action = "open_attachment";
      card.dataset.file = m.meta;
      card.textContent = `📎 ${m.body}`;
      body.append(card);
    } else if (m.kind === "call") {
      const card = document.createElement("div");
      card.className = "msg-card";
      const span = document.createElement("span");
      span.textContent = m.body;
      card.append(span, button("Войти", "chat_call", "", true));
      body.append(card);
    } else {
      const txt = document.createElement("div");
      txt.className = "msg-text";
      appendLinkified(txt, m.body);
      if (m.edited) {
        const ed = document.createElement("span");
        ed.className = "msg-edited";
        ed.textContent = pick("(изм.)", "(edited)");
        txt.append(ed);
      }
      body.append(txt);
    }
    if (m.reactions && m.reactions.length > 0) {
      const rbar = document.createElement("div");
      rbar.className = "msg-reactions";
      for (const r of m.reactions) {
        const rk = `${m.id}:${r.emoji}`;
        nextReacts.add(rk);
        const isNewReact = Boolean(!chatChanged && prevReacts && !prevReacts.has(rk));
        const pill = document.createElement("button");
        pill.type = "button";
        pill.className = `react-pill${r.me ? " is-me" : ""}${isNewReact ? " is-new" : ""}`;
        pill.dataset.action = "toggle_reaction";
        pill.dataset.id = m.id;
        pill.dataset.emoji = r.emoji;
        const em = document.createElement("span");
        em.textContent = r.emoji;
        const cnt = document.createElement("b");
        cnt.textContent = String(r.count);
        pill.append(em, cnt);
        rbar.append(pill);
      }
      body.append(rbar);
    }
    if (m.kind !== "call" && m.kind !== "system") {
      const act = document.createElement("div");
      act.className = "msg-actions";
      for (const emoji of QUICK_REACTIONS) {
        const rb = document.createElement("button");
        rb.type = "button";
        rb.className = "msg-act-btn";
        rb.dataset.action = "toggle_reaction";
        rb.dataset.id = m.id;
        rb.dataset.emoji = emoji;
        rb.title = emoji;
        rb.textContent = emoji;
        act.append(rb);
      }
      const sep = document.createElement("span");
      sep.className = "msg-act-sep";
      act.append(sep);
      const mkBtn = (action, icon, title, danger = false) => {
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = `msg-act-btn${danger ? " is-danger" : ""}`;
        btn.dataset.action = action;
        btn.dataset.id = m.id;
        btn.title = title;
        btn.setAttribute("aria-label", title);
        btn.innerHTML = `<svg aria-hidden="true"><use href="#${icon}"/></svg>`;
        return btn;
      };
      act.append(mkBtn("reply_msg", "i-reply", pick("Ответить", "Reply")));
      if (m.sender === next.me?.id) {
        if (m.kind === "text") act.append(mkBtn("edit_msg", "i-edit", pick("Изменить", "Edit")));
        act.append(mkBtn("delete_msg", "i-trash", pick("Удалить", "Delete"), true));
      }
      row.append(act);
    }
    row.append(gutter, body);
    rows.push(row);
  }
  seenMsgIdsByChat.set(cid, new Set(list.map((x) => x.id)));
  seenReactionsByChat.set(cid, nextReacts);
  box.replaceChildren(...rows);
  if (atBottom || rows.length <= 20) box.scrollTop = box.scrollHeight;
  updateScrollBottomBtn();
}

function renderVoiceDrawer(next, srvMatch) {
  const isVoiceChan = Boolean(srvMatch && srvMatch.channel.kind === "voice");
  const btn = $("voice-drawer-btn");
  const drawer = $("voice-drawer");
  if (!btn || !drawer) return;
  btn.hidden = !isVoiceChan;
  if (!isVoiceChan) {
    drawer.hidden = true;
    btn.classList.remove("is-on", "has-unread");
    btn.setAttribute("aria-pressed", "false");
    if (next.drawerChat) send("set_drawer_chat", { chat_id: null });
    return;
  }
  const textChans = (srvMatch.server.channels || []).filter((c) => c.kind === "text");
  const unreadSrv = textChans.reduce((n, c) => n + (c.unread || 0), 0);
  btn.classList.toggle("is-on", voiceDrawerOpen);
  btn.classList.toggle("has-unread", !voiceDrawerOpen && unreadSrv > 0);
  btn.setAttribute("aria-pressed", String(voiceDrawerOpen));
  drawer.hidden = !voiceDrawerOpen;
  if (!voiceDrawerOpen || textChans.length === 0) return;

  const validDrawer = textChans.some((c) => c.chatId === next.drawerChat);
  if (!validDrawer) {
    send("set_drawer_chat", { chat_id: textChans[0].chatId });
    return;
  }

  const tabs = $("voice-drawer-tabs");
  const tKey = JSON.stringify([next.drawerChat, textChans.map((c) => [c.chatId, c.name, c.unread])]);
  if (tabs && tabs.dataset.key !== tKey) {
    tabs.dataset.key = tKey;
    tabs.replaceChildren(...textChans.map((ch) => {
      const tb = document.createElement("button");
      tb.type = "button";
      tb.className = `drawer-tab${ch.chatId === next.drawerChat ? " is-active" : ""}`;
      tb.dataset.action = "drawer_select_chat";
      tb.dataset.id = ch.chatId;
      const lbl = document.createElement("span");
      lbl.textContent = `# ${ch.name}`;
      tb.append(lbl);
      if (ch.unread > 0 && ch.chatId !== next.drawerChat) {
        const dot = document.createElement("span");
        dot.className = "drawer-tab-dot";
        tb.append(dot);
      }
      return tb;
    }));
  }

  const box = $("drawer-messages");
  const list = next.drawerMessages || [];
  const dKey = JSON.stringify([language.value, next.drawerChat, list, avatarsKey(next.avatars)]);
  if (!box || box.dataset.key === dKey) return;
  const atBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 60;
  box.dataset.key = dKey;
  if (list.length === 0) {
    const emp = document.createElement("div");
    emp.className = "chat-empty";
    emp.textContent = pick("Сообщений пока нет.", "No messages yet.");
    box.replaceChildren(emp);
    return;
  }
  const rows = [];
  let prevSender = null;
  let prevTs = 0;
  for (const m of list) {
    const grouped = m.sender === prevSender && Math.abs(m.ts - prevTs) < 300 && m.kind === "text";
    prevSender = m.sender;
    prevTs = m.ts;
    const row = document.createElement("div");
    row.className = `msg${grouped ? " grouped" : ""}`;
    row.dataset.msgId = m.id;
    row.dataset.chatId = m.chatId || state?.drawerChat || "";
    const gutter = document.createElement("div");
    gutter.className = "msg-gutter";
    if (!grouped) {
      const av = document.createElement("span");
      av.className = "avatar small";
      avatar(av, m.senderName, m.sender);
      gutter.append(av);
    }
    const body = document.createElement("div");
    body.className = "msg-body";
    if (!grouped) {
      const meta = document.createElement("div");
      meta.className = "msg-meta";
      const who = document.createElement("b");
      who.textContent = m.senderName;
      const t = document.createElement("time");
      t.textContent = formatTime(m.ts);
      meta.append(who, t);
      body.append(meta);
    }
    if (m.kind === "image" && m.meta) {
      const img = document.createElement("img");
      img.className = "msg-img";
      img.src = `/att/${encodeURIComponent(m.meta)}`;
      img.alt = m.body;
      img.dataset.action = "open_lightbox";
      img.dataset.file = m.meta;
      body.append(img);
    } else if (m.kind === "file" && m.meta) {
      const card = document.createElement("button");
      card.type = "button";
      card.className = "msg-card";
      card.dataset.action = "open_attachment";
      card.dataset.file = m.meta;
      card.textContent = `📎 ${m.body}`;
      body.append(card);
    } else {
      const txt = document.createElement("div");
      txt.className = "msg-text";
      appendLinkified(txt, m.body);
      body.append(txt);
    }
    row.append(gutter, body);
    rows.push(row);
  }
  box.replaceChildren(...rows);
  if (atBottom || rows.length <= 20) box.scrollTop = box.scrollHeight;
}

/* ---------------- settings ---------------- */

/** Don't overwrite a control the user is interacting with: a state push can
 *  arrive between the click and the action being processed and would flip the
 *  switch back to its old value. */
function setIfIdle(el, prop, value) {
  if (document.activeElement !== el) el[prop] = value;
}

function renderSettings(next) {
  show("copy-friend-code", next.me.chosen);
  avatar($("settings-avatar"), next.me.name, next.me.id);
  show("avatar-clear-btn", Boolean(next.avatars?.[next.me.id]));
  text("network-note", next.network ? tr(next.network) : tr("Проверяем…"));
  $("network-check").disabled = !next.network;
  show("discord-row", next.discord !== null);
  if (next.discord !== null) setIfIdle($("discord"), "checked", next.discord);
  setIfIdle($("ui-sounds"), "checked", next.sounds !== false);
  setIfIdle($("pref-dnd"), "checked", Boolean(next.dnd));
  setIfIdle($("autostart"), "checked", next.autostart);
  if ($("cloud-url-input") && document.activeElement !== $("cloud-url-input")) {
    $("cloud-url-input").value = next.cloudUrl || "";
  }
  if ($("cloud-status-note")) {
    const hasCloud = Boolean(next.cloudUrl && next.cloudUrl.trim());
    const note = !hasCloud
      ? pick("Публичные зеркала", "Public mirrors")
      : next.cloudConnected
        ? pick("Подключено", "Connected")
        : pick("Подключение…", "Connecting…");
    text("cloud-status-note", note);
    $("cloud-status-note").style.color = hasCloud && next.cloudConnected ? "var(--good)" : "";
  }
  const u = next.update;
  const ready = u.state === "ready";
  const failedDetail = u.state === "failed" && typeof u.version === "string" ? u.version.trim() : "";
  const notes = {
    checking: tr("Проверяем…"),
    current: pick(`${next.version} · последняя версия`, `${next.version} · up to date`),
    downloading: pick(`Скачиваем ${u.version}…`, `Downloading ${u.version}…`),
    ready: pick(`${u.version} готова к установке`, `${u.version} ready to install`),
    failed: tr("Не удалось обновить. Проверьте ещё раз."),
  };
  text("update-note", notes[u.state] ?? pick(`Версия ${next.version}`, `Version ${next.version}`));
  $("update-note").title = failedDetail;
  text("update-check", tr(ready ? "Перезапустить" : "Проверить"));
  const updateButton = $("update-check");
  const updatePending = ["checking", "downloading"].includes(u.state);
  updateButton.dataset.action = ready ? "restart" : "check_update";
  if (updateButton.dataset.updateState !== u.state) updateButton.dataset.updateState = u.state;
  updateButton.classList.toggle("primary", ready);
  updateButton.disabled = updatePending;
  const downloading = u.state === "downloading";
  show("update-banner", ready || downloading);
  show("update-restart", ready);
  show("update-ready-pill", ready);
  show("rail-update-pill", ready);
  if (ready) {
    const pillText = pick(`Обновить до ${u.version}`, `Update to ${u.version}`);
    text("update-title", pick(`Обновление ${u.version}`, `Update ${u.version}`));
    text("update-ready-pill", pillText);
    text("rail-update-pill", pillText);
  }
  if (downloading) text("update-title", pick(`Обновляем до ${u.version}…`, `Updating to ${u.version}…`));
  line("video-feedback", next.guest.videoError ? notice(next.guest.message) : "", next.guest.videoError);

  if (next.voicePrefs) {
    const fillSelect = (id, list, current) => {
      const sel = $(id);
      const key = JSON.stringify([language.value, list]);
      if (sel.dataset.key !== key) {
        sel.dataset.key = key;
        const opts = [Object.assign(document.createElement("option"), { value: "", textContent: tr("По умолчанию") })];
        for (const d of list || []) {
          opts.push(Object.assign(document.createElement("option"), { value: d.id, textContent: d.name }));
        }
        sel.replaceChildren(...opts);
      }
      if (sel.value !== (current || "")) sel.value = current || "";
    };
    fillSelect("voice-input", next.audioInputs, next.voicePrefs.inputId);
    fillSelect("voice-output", next.audioOutputs, next.voicePrefs.outputId);
    if ($("voice-noise").value !== next.voicePrefs.noiseMode) setIfIdle($("voice-noise"), "value", next.voicePrefs.noiseMode);
    setIfIdle($("voice-agc"), "checked", next.voicePrefs.agc !== false);
    setIfIdle($("voice-ducking"), "checked", next.voicePrefs.ducking !== false);
    setIfIdle($("voice-aec"), "checked", Boolean(next.voicePrefs.aec));
    setIfIdle($("voice-ptt"), "checked", Boolean(next.voicePrefs.ptt));
    const gainPct = Math.round((next.voicePrefs.micGain ?? 1) * 100);
    if (document.activeElement !== $("voice-gain")) $("voice-gain").value = String(gainPct);
    text("voice-gain-val", `${gainPct}%`);
    const autoSens = next.voicePrefs.autoSensitivity !== false;
    setIfIdle($("voice-auto-sens"), "checked", autoSens);
    show("voice-sens-row", !autoSens);
    const sensDb = Math.round(next.voicePrefs.sensitivityDb ?? -45);
    if (document.activeElement !== $("voice-sens")) $("voice-sens").value = String(sensDb);
    text("voice-sens-val", `${sensDb} ${pick("дБ", "dB")}`);
    const mark = $("voice-thresh-mark");
    show("voice-thresh-mark", !autoSens);
    if (!autoSens) {
      mark.style.left = `${Math.max(0, Math.min(100, ((sensDb + 60) / 60) * 100))}%`;
    }
    const testBtn = $("mic-test-btn");
    testBtn.textContent = next.micTesting ? tr("Остановить") : tr("Проверить");
    testBtn.classList.toggle("danger-btn", Boolean(next.micTesting));
  }
}

/* ---------------- state ---------------- */

let pickerTab = "window";
let pickerSourceId = null;
let pickerRes = 1080;
let pickerFps = 60;
let peerMenuId = null;
let friendMenuTarget = null;
let qsItems = [];
let qsIdx = 0;
const SETTINGS_TABS = ["general", "voice", "video", "hotkeys"];

function switchSettingsTab(tab) {
  const active = SETTINGS_TABS.includes(tab) ? tab : "general";
  const idx = SETTINGS_TABS.indexOf(active);
  $("settings-tabs")?.style.setProperty("--tab-idx", String(idx));
  for (const t of SETTINGS_TABS) {
    $(`settings-tab-${t}`)?.classList.toggle("is-active", t === active);
    const pane = $(`settings-pane-${t}`);
    show(`settings-pane-${t}`, t === active);
    if (t === active && pane) {
      pane.style.setProperty("--sheet-fade", `${Math.min(16, Math.max(0, pane.scrollTop))}px`);
    }
  }
  listenForHotkey(null);
}

let profileTarget = null;

function openUserProfile(peerId, triggerEl = null) {
  if (!state || !peerId) return;
  const isSelf = peerId === state.me?.id;
  const friend = !isSelf ? (state.friends || []).find((f) => f.id === peerId) : null;
  let srvMember = null;
  if (!isSelf && !friend) {
    for (const s of state.servers || []) {
      const m = (s.members || []).find((x) => x.id === peerId);
      if (m) { srvMember = m; break; }
    }
  }
  const msgSender = !isSelf && !friend && !srvMember
    ? (state.messages || []).find((m) => m.sender === peerId)
    : null;
  const name = isSelf ? state.me.name : (friend?.name || srvMember?.name || msgSender?.senderName || peerId);
  const tag = isSelf ? state.me.tag : (friend?.tag || "");
  const online = isSelf ? !state.dnd : Boolean(friend?.online || srvMember?.online);
  const inCall = Boolean(state.call?.participants?.some((p) => p.id === peerId));
  profileTarget = { id: peerId, name, tag, isSelf, friend, online, inCall };

  const banner = $("profile-banner");
  if (banner) {
    banner.dataset.peerId = peerId;
    banner.dataset.tintKey = "";
    applyCardTint(banner, peerId, state.avatars?.[peerId]);
  }
  avatar($("profile-avatar"), name, peerId);
  const dot = $("profile-dot");
  if (dot) {
    dot.className = `dot${isSelf && state.dnd ? " dnd" : online ? " live" : ""}`;
  }
  text("profile-name", name);
  const tagBtn = $("profile-tag");
  if (tagBtn) {
    const handle = tag ? `${name}#${tag}` : "";
    tagBtn.hidden = !handle;
    text("profile-tag-text", handle);
  }
  const statusTxt = isSelf
    ? (state.dnd ? pick("Не беспокоить", "Do not disturb") : inCall ? pick("В звонке", "In a call") : pick("В сети · Вы", "Online · You"))
    : inCall
      ? pick("В звонке", "In a call")
      : online
        ? pick("В сети", "Online")
        : pick("Не в сети", "Offline");
  text("profile-status", statusTxt);
  show("profile-actions-self", isSelf);
  show("profile-actions-peer", !isSelf && Boolean(friend));
  show("profile-game-btn", Boolean(friend && state.host?.phase === "live"));
  const avBtn = $("profile-avatar-btn");
  if (avBtn) {
    const hasImg = Boolean(state.avatars?.[peerId]);
    avBtn.title = hasImg ? pick("Открыть аватар на весь экран", "View full-size avatar") : name;
  }
  openDialogFrom($("profile-modal"), triggerEl);
}

let msgMenuTarget = null;

function closeMsgMenu() {
  msgMenuTarget = null;
  const menu = $("msg-menu");
  if (menu && !menu.hidden) closeMenuAnimated(menu);
}

function openMsgMenu(msg, chatId, x, y, inDrawer = false) {
  closePeerMenu();
  closeFriendMenu();
  msgMenuTarget = { id: msg.id, chatId, senderName: msg.senderName, body: msg.body || "", kind: msg.kind, mine: msg.sender === state?.me?.id, inDrawer };
  show("msg-menu-reply", !inDrawer);
  show("msg-menu-copy", msg.kind === "text" && Boolean(msg.body));
  show("msg-menu-edit", !inDrawer && msgMenuTarget.mine && msg.kind === "text");
  show("msg-menu-delete", msgMenuTarget.mine);
  text("msg-menu-reply", pick("Ответить", "Reply"));
  text("msg-menu-copy", pick("Скопировать текст", "Copy text"));
  text("msg-menu-edit", pick("Изменить", "Edit"));
  text("msg-menu-delete", pick("Удалить", "Delete"));
  positionContextMenu($("msg-menu"), x, y, 220);
}

function closeFriendMenu() {
  friendMenuTarget = null;
  closeMenuAnimated($("friend-menu"));
}

function positionContextMenu(menu, x, y, fallbackH = 190) {
  const prev = activeAnims.get(menu);
  if (prev) { try { prev.cancel(); } catch {} }
  menu.dataset.closing = "";
  menu.style.pointerEvents = "";
  menu.hidden = false;
  const mw = menu.offsetWidth || 224;
  const mh = menu.offsetHeight || fallbackH;
  const openLeft = x + mw + 8 > window.innerWidth;
  const openUp = y + mh + 8 > window.innerHeight;
  menu.style.transformOrigin = `${openUp ? "bottom" : "top"} ${openLeft ? "right" : "left"}`;
  const left = openLeft ? Math.max(8, x - mw) : Math.min(window.innerWidth - mw - 8, x);
  const top = openUp ? Math.max(8, y - mh) : Math.min(window.innerHeight - mh - 8, y);
  menu.style.left = `${left}px`;
  menu.style.top = `${top}px`;
  if (canAnimate()) {
    runAnim(menu, [
      { opacity: 0, transform: "scale(.94) translateY(-2px)" },
      { opacity: 1, transform: "scale(1)" },
    ], { duration: 240, easing: EASE_FLUID });
  }
}

function openFriendMenu(friend, x, y) {
  closePeerMenu();
  friendMenuTarget = { kind: "friend", id: friend.id, chatId: friend.chatId };
  text("friend-menu-name", `${friend.name}#${friend.tag}`);
  text("friend-menu-sub", friend.online ? tr("В сети") : tr("Офлайн"));
  const pinned = pinnedChats.has(friend.chatId);
  text("friend-menu-pin", pinned ? pick("Открепить", "Unpin") : pick("Закрепить", "Pin"));
  show("friend-menu-profile", true);
  show("friend-menu-game", true);
  show("friend-menu-copy", true);
  text("friend-menu-remove", tr("Удалить из друзей"));
  positionContextMenu($("friend-menu"), x, y, 250);
}

function openGroupMenu(group, x, y) {
  closePeerMenu();
  friendMenuTarget = { kind: "group", id: group.id, chatId: group.chatId };
  text("friend-menu-name", group.name);
  text("friend-menu-sub", pick(`${group.memberCount} участн.`, `${group.memberCount} members`));
  const pinned = pinnedChats.has(group.chatId);
  text("friend-menu-pin", pinned ? pick("Открепить", "Unpin") : pick("Закрепить", "Pin"));
  show("friend-menu-profile", false);
  show("friend-menu-game", false);
  show("friend-menu-copy", false);
  text("friend-menu-remove", tr("Выйти из группы"));
  positionContextMenu($("friend-menu"), x, y, 168);
}

function copyTextFallback(str) {
  if (navigator.clipboard?.writeText) {
    navigator.clipboard.writeText(str).catch(() => {});
    return;
  }
  const ta = document.createElement("textarea");
  ta.value = str;
  ta.style.position = "fixed";
  ta.style.opacity = "0";
  document.body.append(ta);
  ta.select();
  try { document.execCommand("copy"); } catch {}
  ta.remove();
}

function openQuickSwitcher() {
  if (!state?.me?.chosen) return;
  if (
    settings.open
    || $("screen-picker")?.open
    || $("group-modal")?.open
    || $("add-to-call-modal")?.open
    || $("server-modal")?.open
    || $("server-invite-modal")?.open
    || $("channel-modal")?.open
    || $("server-settings-modal")?.open
    || $("profile-modal")?.open
  ) return;
  const dlg = $("quick-switcher");
  if (!dlg) return;
  const inp = $("qs-input");
  inp.value = "";
  qsIdx = 0;
  renderQuickSwitcher();
  openDialogFrom(dlg, $("play-nav"));
  inp.focus();
}

function renderQuickSwitcher() {
  const q = ($("qs-input")?.value || "").trim().toLowerCase();
  const items = [];
  for (const s of state?.servers || []) {
    for (const ch of s.channels || []) {
      const label = `${ch.kind === "voice" ? "🔊" : "#"} ${ch.name}`;
      if (!q || ch.name.toLowerCase().includes(q) || s.name.toLowerCase().includes(q)) {
        items.push({
          kind: ch.kind === "voice" ? "voice_channel" : "text_channel",
          serverId: s.id,
          channelId: ch.id,
          chatId: ch.chatId,
          name: label,
          sub: s.name,
          unread: ch.unread || 0,
          online: (ch.occupants || []).length > 0,
        });
      }
    }
  }
  for (const g of state?.groups || []) {
    if (!q || g.name.toLowerCase().includes(q)) {
      items.push({ kind: "group", chatId: g.chatId, name: g.name, sub: pick(`${g.memberCount} участн.`, `${g.memberCount} members`), unread: g.unread || 0, online: g.inCall || g.remoteCall });
    }
  }
  for (const f of (state?.friends || []).filter((x) => x.status === "friend")) {
    const handle = `${f.name}#${f.tag}`;
    if (!q || handle.toLowerCase().includes(q)) {
      items.push({ kind: "friend", id: f.id, chatId: f.chatId, name: f.name, sub: `#${f.tag} · ${f.online ? tr("В сети") : tr("Офлайн")}`, unread: f.unread || 0, online: f.online });
    }
  }
  const playLabel = tr("Играть");
  if (!q || playLabel.toLowerCase().includes(q) || "play".includes(q)) {
    items.push({ kind: "play", name: playLabel, sub: pick("Создать сессию или подключиться", "Host or join a co-op session") });
  }
  items.sort((a, b) => Number(Boolean(b.unread)) - Number(Boolean(a.unread)) || Number(Boolean(b.online)) - Number(Boolean(a.online)));
  qsItems = items;
  if (qsIdx >= qsItems.length) qsIdx = 0;
  const list = $("qs-list");
  if (qsItems.length === 0) {
    const empty = document.createElement("div");
    empty.className = "qs-empty";
    empty.textContent = pick("Ничего не найдено", "Nothing found");
    list.replaceChildren(empty);
    return;
  }
  list.replaceChildren(...qsItems.map((it, idx) => {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = `qs-item${idx === qsIdx ? " is-active" : ""}`;
    btn.dataset.action = "qs_pick";
    btn.dataset.id = String(idx);
    const wrap = document.createElement("span");
    wrap.className = "avatar-wrap";
    const av = document.createElement("span");
    av.className = "avatar small";
    if (it.kind === "play") {
      av.innerHTML = '<svg aria-hidden="true"><use href="#i-gamepad"/></svg>';
    } else {
      avatar(av, it.name, it.id);
    }
    wrap.append(av);
    if (it.online) {
      const dot = document.createElement("span");
      dot.className = "dot live";
      wrap.append(dot);
    }
    const who = document.createElement("div");
    who.className = "qs-item-who";
    const nm = document.createElement("b");
    nm.textContent = it.name;
    const sub = document.createElement("small");
    sub.textContent = it.sub;
    who.append(nm, sub);
    btn.append(wrap, who);
    if (it.unread > 0) {
      const badge = document.createElement("span");
      badge.className = "badge";
      badge.textContent = String(it.unread > 99 ? "99+" : it.unread);
      btn.append(badge);
    }
    return btn;
  }));
  list.querySelector(".qs-item.is-active")?.scrollIntoView({ block: "nearest" });
}

function pickQuickSwitcher(idx) {
  const it = qsItems[idx];
  closeDialogAnimated($("quick-switcher"));
  if (!it) return;
  if (it.kind === "play") {
    send("select_server", { server_id: null });
    send("close_chat");
    go("play");
  } else if (it.kind === "voice_channel") {
    send("join_voice_channel", { server_id: it.serverId, channel_id: it.channelId });
    send("open_chat", { chat_id: it.chatId });
    if (!wide()) go("play");
  } else if (it.kind === "text_channel") {
    send("select_server", { server_id: it.serverId });
    send("open_chat", { chat_id: it.chatId });
    if (!wide()) go("play");
    setTimeout(() => $("chat-input")?.focus(), 40);
  } else if (it.chatId) {
    send("select_server", { server_id: null });
    send("open_chat", { chat_id: it.chatId });
    if (!wide()) go("play");
    setTimeout(() => $("chat-input")?.focus(), 40);
  }
}
let screenVolPct = 100;
/// Stream ids currently watched in the stage above participants (1 = single, 2..4 = split-view).
let watchedStreamIds = [];
let focusedStreamId = null;
let pendingWatchPeer = null;
/// Slide-over server text chat drawer inside voice channels.
let voiceDrawerOpen = false;
/// Whether the bottom participant strip under the big watched stream is collapsed.
let stripCollapsed = false;
/// Whether the chat underneath the call stage is hidden (full-stage Discord mode, friends rail stays visible).
let chatHiddenInCall = false;
let chatUnreadWhileHidden = false;
/// Stream id the user last asked the backend to watch (to avoid IPC spam).
let watchedStreamId = null;
let pttDown = false;
let stageResizing = false;
let confirmLeaveGroup = null;
let confirmLeaveTimer = null;
const QUICK_REACTIONS = ["👍", "❤️", "😂", "🔥"];
let replyToMsg = null;
let editingMsg = null;
let lastActiveChatForComposer = null;
let lastRenderedChatId = null;
const seenMsgIdsByChat = new Map();
const seenReactionsByChat = new Map();
let toastLeaveTimer = null;

function renderComposerBanner() {
  const cid = state?.activeChat;
  const activeEdit = editingMsg && editingMsg.chatId === cid ? editingMsg : null;
  const activeReply = replyToMsg && replyToMsg.chatId === cid ? replyToMsg : null;
  if (!activeEdit && !activeReply) {
    setCollapseOpen("composer-banner-wrap", false);
    return;
  }
  if (activeEdit) {
    text("composer-banner-text", pick("Редактирование сообщения", "Editing message"));
  } else {
    const preview = (activeReply.body || "").replace(/\s+/g, " ").slice(0, 72);
    text("composer-banner-text", pick(`Ответ ${activeReply.senderName}: ${preview}`, `Replying to ${activeReply.senderName}: ${preview}`));
  }
  setCollapseOpen("composer-banner-wrap", true);
}

function cancelComposerMode(clearInput = false) {
  const wasEditing = Boolean(editingMsg);
  replyToMsg = null;
  editingMsg = null;
  if (clearInput || wasEditing) $("chat-input").value = "";
  renderComposerBanner();
}

function openAddToCallModal(triggerEl = null) {
  if (!state?.call) return;
  const inCallIds = new Set((state.call.participants || []).map((p) => p.id));
  const candidates = (state.friends || [])
    .filter((f) => f.status === "friend" && !inCallIds.has(f.id))
    .sort((a, b) => Number(b.online) - Number(a.online) || a.name.localeCompare(b.name));
  const list = $("add-to-call-list");
  if (candidates.length === 0) {
    const empty = document.createElement("p");
    empty.className = "picker-empty";
    empty.textContent = pick("Все друзья уже в этом звонке.", "All friends are already in this call.");
    list.replaceChildren(empty);
  } else {
    list.replaceChildren(...candidates.map((f) => {
      const row = document.createElement("div");
      row.className = "invite-call-row";
      const wrap = document.createElement("span");
      wrap.className = "avatar-wrap";
      const av = document.createElement("span");
      av.className = "avatar small";
      avatar(av, f.name, f.id);
      wrap.append(av);
      if (f.online) {
        const dot = document.createElement("span");
        dot.className = "dot live";
        wrap.append(dot);
      }
      const who = document.createElement("div");
      who.className = "invite-call-who";
      const nm = document.createElement("b");
      nm.textContent = `${f.name}#${f.tag}`;
      const sub = document.createElement("small");
      sub.textContent = f.online ? tr("В сети") : tr("Офлайн");
      who.append(nm, sub);
      row.append(wrap, who, button(pick("Позвать", "Invite"), "call_invite_peer", f.id, true));
      return row;
    }));
  }
  openDialogFrom($("add-to-call-modal"), triggerEl || $("call-add-peer"));
}

function closePeerMenu() {
  peerMenuId = null;
  closeMenuAnimated($("peer-menu"));
}

function openPeerMenu(peer, x, y) {
  peerMenuId = peer.id;
  text("peer-menu-name", peer.name);
  text("peer-menu-sub", tr("В звонке"));
  const pct = Math.round((peer.volume ?? 1) * 100);
  $("peer-menu-vol").value = String(pct);
  text("peer-menu-vol-val", `${pct}%`);
  const muteBtn = $("peer-menu-mute");
  muteBtn.textContent = peer.localMuted ? tr("Включить звук для себя") : tr("Выключить звук для себя");
  muteBtn.classList.toggle("is-danger", !peer.localMuted);
  show("peer-menu-watch", Boolean(peer.sharing));
  positionContextMenu($("peer-menu"), x, y, 180);
}

function renderIncomingCall(next) {
  const ic = next.incomingCall;
  if (ic) {
    const fromFriend = (next.friends || []).find((f) => f.chatId === ic.chatId || f.name === ic.fromName);
    const av = $("incoming-call-avatar");
    if (av) avatar(av, ic.fromName, fromFriend?.id);
    text("incoming-call-name", ic.fromName);
    text("incoming-call-sub", pick(`Звонит в «${ic.title}»…`, `Calling in "${ic.title}"…`));
  }
  setCollapseOpen("incoming-call-wrap", Boolean(ic));
}

function renderScreenPicker(next) {
  const dlg = $("screen-picker");
  if (!dlg.open) return;
  const sources = next.shareSources || [];
  const windows = sources.filter((s) => s.kind === "window");
  const screens = sources.filter((s) => s.kind === "screen");
  if (pickerTab === "window" && windows.length === 0 && screens.length > 0) {
    pickerTab = "screen";
  }
  const active = pickerTab === "window" ? windows : screens;
  $("picker-tab-window").classList.toggle("is-active", pickerTab === "window");
  $("picker-tab-screen").classList.toggle("is-active", pickerTab === "screen");
  if (!active.some((s) => s.id === pickerSourceId)) {
    pickerSourceId = active[0]?.id ?? null;
  }

  const list = $("picker-list");
  // Thumbnail results arrive after the source list. Keep the buttons in
  // place so a click in progress still selects the intended window.
  const listKey = JSON.stringify([language.value, pickerTab, active.map(s =>
    [s.id, s.title, s.app, s.width, s.height])]);
  if (list.dataset.key !== listKey) {
    list.dataset.key = listKey;
    if (active.length === 0) {
      const empty = document.createElement("p");
      empty.className = "picker-empty";
      empty.textContent = pickerTab === "window"
        ? tr("Нет открытых окон приложений или игр.")
        : tr("Экраны не найдены.");
      list.replaceChildren(empty);
    } else {
      list.replaceChildren(...active.map((s) => {
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "picker-card";
        btn.dataset.action = "picker_select";
        btn.dataset.id = s.id;
        const thumb = document.createElement("div");
        thumb.className = "picker-thumb";
        thumb.innerHTML = '<svg aria-hidden="true"><use href="#i-screen"/></svg>';
        if (s.width && s.height) {
          const tag = document.createElement("span");
          tag.className = "picker-res-tag";
          tag.textContent = `${s.width}×${s.height}`;
          thumb.append(tag);
        }
        const meta = document.createElement("div");
        meta.className = "picker-meta";
        const b = document.createElement("b");
        b.textContent = s.title;
        const sm = document.createElement("small");
        sm.textContent = s.kind === "window" ? s.app : pick("Весь экран", "Full screen");
        meta.append(b);
        if (sm.textContent && sm.textContent !== s.title) meta.append(sm);
        btn.append(thumb, meta);
        return btn;
      }));
    }
  }
  list.querySelectorAll(".picker-card").forEach((card, i) => {
    card.classList.toggle("is-selected", card.dataset.id === pickerSourceId);
    const s = active[i];
    const version = String(s.thumb || "");
    if ((card.dataset.thumb || "") === version) return;
    card.dataset.thumb = version;
    const thumb = card.querySelector(".picker-thumb");
    thumb.querySelector("img")?.remove();
    const icon = thumb.querySelector("svg");
    icon.style.display = version ? "none" : "";
    if (!version) return;
    const img = document.createElement("img");
    img.alt = "";
    img.onerror = () => {
      if (img.isConnected) {
        img.remove();
        icon.style.display = "";
      }
    };
    img.src = `/thumb/${encodeURIComponent(s.id)}?v=${encodeURIComponent(version)}`;
    thumb.prepend(img);
  });

  for (const el of dlg.querySelectorAll('[data-action="picker_res"]')) {
    el.classList.toggle("is-active", Number(el.dataset.id) === pickerRes);
  }
  for (const el of dlg.querySelectorAll('[data-action="picker_fps"]')) {
    el.classList.toggle("is-active", Number(el.dataset.id) === pickerFps);
  }
  $("picker-start").disabled = !pickerSourceId;
  show("picker-stop", Boolean(next.call?.sharing));
}

function playStateSounds(prev, next) {
  const sfx = window.duoSounds;
  if (!sfx) return;
  const isDnd = Boolean(next.dnd);
  sfx.setEnabled(next.sounds !== false && !isDnd);

  if (next.incomingCall && !isDnd) sfx.ringStart();
  else sfx.ringStop();

  if (next.call?.outgoingRinging && !isDnd) sfx.dialStart();
  else sfx.dialStop();

  if (!prev) return;

  const pc = prev.call;
  const nc = next.call;
  if (!pc && nc) {
    sfx.play("callJoin");
  } else if (pc && !nc) {
    sfx.play("callLeave");
  } else if (pc && nc && pc.callId && nc.callId && pc.callId !== nc.callId) {
    sfx.play("callJoin");
  } else if (pc && nc) {
    if (!next.suppressControlSfx) {
      if (pc.muted !== nc.muted) sfx.play(nc.muted ? "mute" : "unmute");
      if (pc.deafened !== nc.deafened) sfx.play(nc.deafened ? "deafen" : "undeafen");
    }
    const prevStreams = (pc.streams || []).length;
    const nextStreams = (nc.streams || []).length;
    if (nextStreams > prevStreams) sfx.play("screenStart");
    else if (nextStreams < prevStreams) sfx.play("screenStop");

    const prevPeers = (pc.participants || []).filter((p) => !p.isSelf && !p.ringing).length;
    const nextPeers = (nc.participants || []).filter((p) => !p.isSelf && !p.ringing).length;
    if (nextPeers > prevPeers) sfx.play("peerJoin");
    else if (nextPeers < prevPeers) sfx.play("peerLeave");
  }

  const totalUnread = (st) =>
    (st.friends || []).reduce((a, f) => a + (f.unread || 0), 0)
    + (st.groups || []).reduce((a, g) => a + (g.unread || 0), 0)
    + (st.servers || []).reduce((a, s) => a + (s.unread || 0), 0);
  if (totalUnread(next) > totalUnread(prev)) {
    sfx.play("message");
  } else if (
    next.activeChat
    && prev.activeChat === next.activeChat
    && (next.messages || []).length > 0
  ) {
    const prevLast = prev.messages?.at(-1);
    const nextLast = next.messages.at(-1);
    if (nextLast && nextLast.id !== prevLast?.id && nextLast.senderName !== next.me?.name && nextLast.kind !== "call") {
      sfx.play("message");
      if (chatHiddenInCall && next.call?.chatId === next.activeChat) {
        chatUnreadWhileHidden = true;
      }
    }
  }
}

function render(next) {
  renderViews(next);
  renderPlay(next);
  renderIncomingCall(next);
  renderChat(next);
  renderInvites(next);
  renderFriends(next);
  renderServers(next);
  renderSettings(next);
  renderScreenPicker(next);
}

function hostScreen(next) {
  if (!next || next.guest.phase !== "idle") return null;
  if (next.setup.phase !== "idle" || next.host.phase === "working") return "prepare";
  return next.host.phase === "idle" ? "home" : "lobby";
}

function applyState(next) {
  if (pendingPlayState) {
    pendingPlayState = next;
    return;
  }
  const before = hostScreen(state);
  const after = hostScreen(next);
  if (before && after && before !== after && !$("play").hidden && !settings.open
      && !reduceMotion.matches && document.visibilityState === "visible" && document.startViewTransition) {
    pendingPlayState = next;
    const transition = document.startViewTransition(() => {
      const latest = pendingPlayState;
      pendingPlayState = null;
      updateState(latest);
    });
    transition.ready.catch(() => {});
    return;
  }
  updateState(next);
}

function updateState(next) {
  const prev = state;
  const focused = document.activeElement;
  if (!next.call || next.call.chatId !== prev?.call?.chatId || !next.voicePrefs?.ptt) releasePtt();
  if (!next.call || next.call.chatId !== prev?.call?.chatId) pendingTap = null;
  state = next;
  playStateSounds(prev, next);
  if (prev?.me.name !== next.me.name || prev?.me.chosen !== next.me.chosen) {
    $("nick-edit").value = next.me.chosen ? next.me.name : "";
  }
  render(next);
  if (!settings.open && main.contains(focused) && focused.closest("[hidden]")) {
    const id = next.setup.phase !== "idle" ? "setup-title" :
      next.host.phase !== "idle" ? "host-title" : next.guest.phase !== "idle" ? "guest-title" : "host-start";
    $(id).focus();
  }
  if (next.guest.phase === "live") guestWasLive = true;
  if (guestWasLive && next.guest.phase === "idle") {
    guestCode.value = "";
    guestWasLive = false;
  }
  const waitingBefore = (prev?.host.players ?? []).filter((p) => p.state === "waiting").length;
  const waitingNow = next.host.players.filter((p) => p.state === "waiting").length;
  if (waitingNow > waitingBefore && view !== "play") {
    go("play");
  }
  if (next.me.chosen && !prev?.me.chosen && view === "friends" && !settings.open) $("add-input").focus();
  if (next.guest.codeError && !prev?.guest.codeError && !settings.open && view === "play") guestCode.focus();
}

const copyFeedbackTargets = new Map([
  ["Код скопирован", 'button[data-action="copy"]'],
  ["Ник скопирован", "#me-chip"],
  ["Код друга скопирован", 'button[data-action="copy_code"]'],
  ["Ссылка-приглашение скопирована", 'button[data-action="copy_server_invite"]'],
  ["Ссылка в голосовой канал скопирована", 'button[data-action="copy_voice_invite"]'],
]);
const copyFeedbackTimers = new WeakMap();

function toast(message) {
  const target = copyFeedbackTargets.get(message);
  const button = target && document.querySelector(target);
  if (button) {
    clearTimeout(copyFeedbackTimers.get(button));
    button.classList.add("is-copied");
    copyFeedbackTimers.set(button, setTimeout(() => button.classList.remove("is-copied"), 900));
  }
  message = notice(message);
  if (settings.open) {
    line("settings-feedback", message);
    return;
  }
  const toastEl = $("toast");
  text("toast", message);
  clearTimeout(toastTimer);
  clearTimeout(toastLeaveTimer);
  toastEl.classList.remove("is-leaving");
  try { if (toastEl.matches(":popover-open")) toastEl.hidePopover(); } catch {}
  toastEl.hidden = true;
  void toastEl.offsetWidth;
  toastEl.hidden = false;
  try { toastEl.showPopover?.(); } catch {}
  toastTimer = setTimeout(() => {
    toastEl.classList.add("is-leaving");
    toastLeaveTimer = setTimeout(() => {
      try { if (toastEl.matches(":popover-open")) toastEl.hidePopover(); } catch {}
      toastEl.hidden = true;
      toastEl.classList.remove("is-leaving");
    }, 200);
  }, 3850);
}

function cancelRemove(id) {
  confirmRemove = null;
  render(state);
  focusAction($("friend-sections"), "ask_remove", id);
}

/* ---------------- events ---------------- */

document.addEventListener("click", (e) => {
  const b = e.target.closest("button[data-action], img[data-action], [data-action='watch_stream_tile'], [data-action='join_voice_channel']");
  if (b && !b.disabled) {
    const { action, id, file } = b.dataset;
    switch (action) {
      case "settings":
        send("refresh_devices");
        switchSettingsTab("general");
        openDialogFrom(settings, b);
        break;
      case "open_voice_settings":
        send("refresh_devices");
        switchSettingsTab("voice");
        openDialogFrom(settings, b);
        break;
      case "video_settings":
        switchSettingsTab("video");
        openDialogFrom(settings, b);
        $("video-title").focus();
        $("video-title").scrollIntoView({ block: "start" });
        break;
      case "close_settings":
        listenForHotkey(null);
        closeDialogAnimated(settings);
        break;
      case "settings_tab":
        switchSettingsTab(id);
        break;
      case "scroll_chat_bottom": {
        const box = $("chat-messages");
        if (box) box.scrollTo({ top: box.scrollHeight, behavior: "smooth" });
        break;
      }
      case "qs_pick":
        pickQuickSwitcher(Number(id));
        break;
      case "friend_menu_call": {
        const tgt = friendMenuTarget;
        closeFriendMenu();
        if (tgt?.chatId) {
          send("open_chat", { chat_id: tgt.chatId });
          send("call_start", { chat_id: tgt.chatId });
          if (!wide()) go("play");
        }
        break;
      }
      case "friend_menu_game": {
        const tgt = friendMenuTarget;
        closeFriendMenu();
        if (tgt?.kind === "friend") {
          send("invite_friend", { id: tgt.id });
          send("close_chat");
          go("play");
        }
        break;
      }
      case "friend_menu_pin": {
        const tgt = friendMenuTarget;
        closeFriendMenu();
        if (tgt?.chatId) {
          const nowPinned = !pinnedChats.has(tgt.chatId);
          if (nowPinned) pinnedChats.add(tgt.chatId);
          else pinnedChats.delete(tgt.chatId);
          savePinnedChats();
          if (state) renderFriends(state);
          toast(nowPinned ? pick("Закреплено", "Pinned") : pick("Откреплено", "Unpinned"));
        }
        break;
      }
      case "friend_menu_copy": {
        const tgt = friendMenuTarget;
        closeFriendMenu();
        if (tgt?.kind === "friend") {
          const f = state?.friends?.find((x) => x.id === tgt.id);
          if (f) {
            copyTextFallback(`${f.name}#${f.tag}`);
            toast(pick("Ник скопирован", "Handle copied"));
          }
        }
        break;
      }
      case "friend_menu_remove": {
        const tgt = friendMenuTarget;
        closeFriendMenu();
        if (tgt?.kind === "friend") {
          confirmRemove = tgt.id;
          render(state);
        } else if (tgt?.kind === "group") {
          pinnedChats.delete(tgt.chatId);
          savePinnedChats();
          send("leave_group", { group_id: tgt.id });
        }
        break;
      }
      case "bind_hotkey":
        listenForHotkey(bindingHotkeyId === id ? null : id);
        break;
      case "clear_hotkey":
        assignHotkey(id, { code: "" });
        break;
      case "reset_hotkeys":
        hotkeys = { ...DEFAULT_HOTKEYS };
        listenForHotkey(null);
        saveHotkeys();
        toast(pick("Горячие клавиши сброшены.", "Hotkeys reset to defaults."));
        break;
      case "toggle_view": go(view === "friends" ? "play" : "friends"); break;
      case "go_play":
        send("close_chat");
        go("play");
        break;
      case "open_group_modal": {
        const list = $("group-member-list");
        const accepted = (state?.friends || []).filter((f) => f.status === "friend");
        if (accepted.length === 0) {
          const empty = document.createElement("p");
          empty.className = "picker-empty";
          empty.textContent = tr("Нет друзей для добавления в группу.");
          list.replaceChildren(empty);
        } else {
          list.replaceChildren(...accepted.map((f) => {
            const lbl = document.createElement("label");
            lbl.className = "member-check";
            const span = document.createElement("span");
            span.textContent = `${f.name}#${f.tag}`;
            const cb = document.createElement("input");
            cb.type = "checkbox";
            cb.value = f.id;
            lbl.append(span, cb);
            return lbl;
          }));
        }
        $("group-name").value = "";
        openDialogFrom($("group-modal"), b);
        $("group-name").focus();
        break;
      }
      case "close_group_modal": closeDialogAnimated($("group-modal")); break;
      case "open_add_to_call":
        if (state?.call?.chatId?.startsWith("srv:")) {
          openServerInviteModal(b);
        } else {
          openAddToCallModal(b);
        }
        break;
      case "close_add_to_call": closeDialogAnimated($("add-to-call-modal")); break;
      case "select_server":
        send("select_server", { server_id: id || null });
        break;
      case "open_server_modal":
        openServerModal(b);
        break;
      case "close_server_modal":
        closeDialogAnimated($("server-modal"));
        break;
      case "server_modal_tab":
        switchServerModalTab(id);
        break;
      case "open_server_invite":
        openServerInviteModal(b);
        break;
      case "close_server_invite":
        closeDialogAnimated($("server-invite-modal"));
        break;
      case "copy_server_invite": {
        const srv = activeServerObj(state);
        if (srv) send("copy_server_invite", { server_id: srv.id });
        break;
      }
      case "copy_voice_invite": {
        const sid = b.dataset.serverId || activeServerObj(state)?.id;
        if (sid && id) send("copy_voice_invite", { server_id: sid, channel_id: id });
        break;
      }
      case "toggle_voice_drawer": {
        const srvMatch = findServerChannel(state, state?.activeChat);
        if (!srvMatch || srvMatch.channel.kind !== "voice") break;
        voiceDrawerOpen = !voiceDrawerOpen;
        const firstText = (srvMatch.server.channels || []).find((c) => c.kind === "text");
        send("set_drawer_chat", { chat_id: voiceDrawerOpen && firstText ? firstText.chatId : null });
        if (state) renderChat(state);
        if (voiceDrawerOpen) setTimeout(() => $("drawer-input")?.focus(), 40);
        requestAnimationFrame(layoutStreams);
        setTimeout(layoutStreams, 210);
        break;
      }
      case "close_voice_drawer":
        voiceDrawerOpen = false;
        send("set_drawer_chat", { chat_id: null });
        if (state) renderChat(state);
        requestAnimationFrame(layoutStreams);
        break;
      case "drawer_select_chat":
        if (id) send("set_drawer_chat", { chat_id: id });
        break;
      case "call_host_game":
        if (state?.call?.lobby?.isSelf) {
          send("select_server", { server_id: null });
          send("close_chat");
          go("play");
        } else {
          send("call_host_game");
        }
        break;
      case "call_join_game":
        save();
        send("call_join_game", { options: options() });
        break;
      case "open_play_from_call":
        send("select_server", { server_id: null });
        send("close_chat");
        go("play");
        break;
      case "invite_to_server": {
        const srv = activeServerObj(state);
        if (srv && id && !serverInvites.has(id)) {
          serverInvites.add(id);
          renderServerInviteModal(state);
          send("invite_to_server", { server_id: srv.id, id });
        }
        break;
      }
      case "open_channel_modal":
        openChannelModal(b.dataset.kind || "text", b);
        break;
      case "close_channel_modal":
        closeDialogAnimated($("channel-modal"));
        break;
      case "channel_kind":
        switchChannelKind(id);
        break;
      case "delete_channel": {
        const sid = b.dataset.serverId || activeServerObj(state)?.id;
        if (sid && id) send("delete_channel", { server_id: sid, channel_id: id });
        break;
      }
      case "open_server_settings":
        openServerSettingsModal(b);
        break;
      case "close_server_settings":
        confirmLeaveServerId = null;
        closeDialogAnimated($("server-settings-modal"));
        break;
      case "pick_server_icon":
        $("server-icon-file")?.click();
        break;
      case "clear_server_icon": {
        const srv = activeServerObj(state);
        if (srv) send("set_server_icon", { server_id: srv.id, data_b64: "" });
        break;
      }
      case "kick_server_member": {
        const srv = activeServerObj(state);
        const pubkey = b.dataset.pubkey;
        if (srv && pubkey) send("kick_server_member", { server_id: srv.id, pubkey });
        break;
      }
      case "leave_server": {
        const srv = activeServerObj(state);
        if (!srv) break;
        if (confirmLeaveServerId !== srv.id) {
          confirmLeaveServerId = srv.id;
          clearTimeout(confirmLeaveServerTimer);
          confirmLeaveServerTimer = setTimeout(() => {
            confirmLeaveServerId = null;
            if (state && $("server-settings-modal")?.open) renderServerSettingsModal(state);
          }, 4000);
          renderServerSettingsModal(state);
        } else {
          confirmLeaveServerId = null;
          clearTimeout(confirmLeaveServerTimer);
          closeDialogAnimated($("server-settings-modal"));
          send("leave_server", { server_id: srv.id });
        }
        break;
      }
      case "watch_voice_stream": {
        const sid = b.dataset.serverId || activeServerObj(state)?.id;
        const chId = b.dataset.channelId;
        const chatId = b.dataset.chatId || (sid && chId ? `srv:${sid}:${chId}` : null);
        const peerId = b.dataset.peerId;
        const isSelfStream = b.dataset.isSelf === "1";
        if (!sid || !chId || !chatId || !peerId) break;
        const inThisChannel = state?.call?.chatId === chatId;
        const viewingThisChannel = state?.activeChat === chatId;
        if (isSelfStream && state?.call?.previewSelf === false) {
          send("call_set_preview", { on: true });
        }
        const existingStream = inThisChannel
          ? state?.call?.streams?.find((x) => x.id === peerId)
          : null;
        if (inThisChannel && viewingThisChannel && existingStream) {
          pendingWatchPeer = null;
          if (!watchedStreamIds.includes(existingStream.streamId)) {
            const snap = captureCallStageSnapshot(existingStream.streamId);
            watchedStreamIds = [existingStream.streamId];
            focusedStreamId = existingStream.streamId;
            renderCall(state);
            layoutStreams();
            animateCallStageFromSnapshot(snap, 250);
            requestAnimationFrame(layoutStreams);
          }
        } else {
          pendingWatchPeer = { chatId, peerId, at: Date.now() };
          if (!inThisChannel) {
            send("join_voice_channel", { server_id: sid, channel_id: chId });
          }
          if (!viewingThisChannel) {
            send("open_chat", { chat_id: chatId });
          }
          if (!wide()) go("play");
        }
        break;
      }
      case "join_voice_channel": {
        const sid = b.dataset.serverId || activeServerObj(state)?.id;
        if (sid && id) {
          send("join_voice_channel", { server_id: sid, channel_id: id });
          send("open_chat", { chat_id: `srv:${sid}:${id}` });
          if (!wide()) go("play");
        }
        break;
      }
      case "call_invite_peer":
        if (id) send("call_invite_peer", { id });
        closeDialogAnimated($("add-to-call-modal"));
        break;
      case "toggle_dnd":
        send("set_dnd", { on: !state?.dnd });
        break;
      case "pick_avatar":
        $("avatar-file").click();
        break;
      case "clear_avatar":
        send("set_avatar", { data_b64: "" });
        break;
      case "open_my_profile":
        if (state?.me?.id) openUserProfile(state.me.id, b);
        break;
      case "close_profile":
        closeDialogAnimated($("profile-modal"));
        break;
      case "zoom_profile_avatar": {
        const p = profileTarget;
        if (!p) break;
        const ver = state?.avatars?.[p.id];
        if (!ver) {
          if (p.isSelf) $("avatar-file").click();
          break;
        }
        openLightbox(`/av/${encodeURIComponent(p.id)}?v=${encodeURIComponent(ver)}`, p.name, null, $("profile-avatar"));
        break;
      }
      case "copy_profile_handle": {
        const p = profileTarget;
        if (p?.tag) {
          navigator.clipboard?.writeText(`${p.name}#${p.tag}`).then(() => toast(tr("Ник скопирован")), () => {});
        }
        break;
      }
      case "profile_dm": {
        const f = profileTarget?.friend;
        closeDialogAnimated($("profile-modal"));
        if (f?.chatId) {
          send("select_server", { server_id: null });
          send("open_chat", { chat_id: f.chatId });
          if (!wide()) go("play");
        }
        break;
      }
      case "profile_call": {
        const f = profileTarget?.friend;
        closeDialogAnimated($("profile-modal"));
        if (f?.chatId) send("call_start", { chat_id: f.chatId });
        break;
      }
      case "profile_game": {
        const f = profileTarget?.friend;
        closeDialogAnimated($("profile-modal"));
        if (f?.id) send("invite", { id: f.id });
        break;
      }
      case "profile_settings":
        closeDialogAnimated($("profile-modal"));
        send("refresh_devices");
        switchSettingsTab("general");
        openDialogFrom(settings, $("me-settings-btn"));
        break;
      case "friend_menu_profile": {
        const t = friendMenuTarget;
        closeFriendMenu();
        if (t?.kind === "friend" && t.id) openUserProfile(t.id);
        break;
      }
      case "peer_menu_profile": {
        const pid = peerMenuId;
        closePeerMenu();
        if (pid) openUserProfile(pid);
        break;
      }
      case "msg_menu_react": {
        const t = msgMenuTarget;
        const emoji = b.dataset.emoji;
        closeMsgMenu();
        if (t && emoji && t.chatId) {
          send("toggle_reaction", { chat_id: t.chatId, id: t.id, emoji });
        }
        break;
      }
      case "msg_menu_reply": {
        const t = msgMenuTarget;
        closeMsgMenu();
        if (t && state?.activeChat) {
          editingMsg = null;
          replyToMsg = { chatId: state.activeChat, id: t.id, senderName: t.senderName, body: t.body };
          renderComposerBanner();
          $("chat-input").focus();
        }
        break;
      }
      case "msg_menu_copy": {
        const t = msgMenuTarget;
        closeMsgMenu();
        if (t?.body) {
          navigator.clipboard?.writeText(t.body).then(() => toast(pick("Скопировано", "Copied")), () => {});
        }
        break;
      }
      case "msg_menu_edit": {
        const t = msgMenuTarget;
        closeMsgMenu();
        if (t && state?.activeChat) {
          replyToMsg = null;
          editingMsg = { chatId: state.activeChat, id: t.id, body: t.body };
          renderComposerBanner();
          const inp = $("chat-input");
          inp.value = t.body;
          inp.focus();
          inp.setSelectionRange(inp.value.length, inp.value.length);
        }
        break;
      }
      case "msg_menu_delete": {
        const t = msgMenuTarget;
        closeMsgMenu();
        if (t?.id && t.chatId) {
          if (editingMsg?.id === t.id || replyToMsg?.id === t.id) {
            cancelComposerMode(editingMsg?.id === t.id);
          }
          send("delete_message", { chat_id: t.chatId, id: t.id });
        }
        break;
      }
      case "reply_msg": {
        const m = (state?.messages || []).find((x) => x.id === id);
        if (m && state?.activeChat) {
          editingMsg = null;
          replyToMsg = { chatId: state.activeChat, id: m.id, senderName: m.senderName, body: m.body };
          renderComposerBanner();
          $("chat-input").focus();
        }
        break;
      }
      case "edit_msg": {
        const m = (state?.messages || []).find((x) => x.id === id);
        if (m && state?.activeChat) {
          replyToMsg = null;
          editingMsg = { chatId: state.activeChat, id: m.id, body: m.body };
          renderComposerBanner();
          const inp = $("chat-input");
          inp.value = m.body;
          inp.focus();
          inp.setSelectionRange(inp.value.length, inp.value.length);
        }
        break;
      }
      case "delete_msg":
        if (id && state?.activeChat) {
          if (editingMsg?.id === id || replyToMsg?.id === id) {
            cancelComposerMode(editingMsg?.id === id);
          }
          send("delete_message", { chat_id: state.activeChat, id });
        }
        break;
      case "toggle_reaction": {
        const emoji = b.dataset.emoji;
        if (id && emoji && state?.activeChat) {
          send("toggle_reaction", { chat_id: state.activeChat, id, emoji });
        }
        break;
      }
      case "cancel_composer_mode":
        cancelComposerMode(false);
        $("chat-input").focus();
        break;
      case "chat_call":
        if (state?.activeChat) send("call_start", { chat_id: state.activeChat });
        break;
      case "quick_call_friend":
        if (id) {
          send("open_chat", { chat_id: id });
          send("call_start", { chat_id: id });
          if (!wide()) go("play");
        }
        break;
      case "chat_invite_game": {
        const f = state?.friends.find((x) => x.chatId === state.activeChat);
        if (f) {
          send("invite_friend", { id: f.id });
          send("close_chat");
          go("play");
        }
        break;
      }
      case "chat_leave_group": {
        const gid = state?.activeChat?.startsWith("grp:") ? state.activeChat.slice(4) : null;
        if (!gid) break;
        const btn = $("chat-leave-group");
        if (confirmLeaveGroup !== gid) {
          confirmLeaveGroup = gid;
          btn.classList.add("danger");
          clearTimeout(confirmLeaveTimer);
          confirmLeaveTimer = setTimeout(() => {
            confirmLeaveGroup = null;
            btn.classList.remove("danger");
          }, 4000);
          toast(tr("Нажмите ещё раз, чтобы выйти из группы"));
        } else {
          confirmLeaveGroup = null;
          clearTimeout(confirmLeaveTimer);
          btn.classList.remove("danger");
          send("leave_group", { group_id: gid });
        }
        break;
      }
      case "accept_call":
        if (state?.incomingCall?.chatId) {
          send("accept_call", { chat_id: state.incomingCall.chatId });
          if (!wide()) go("play");
        }
        break;
      case "decline_call":
        if (state?.incomingCall?.chatId) {
          send("decline_call", { chat_id: state.incomingCall.chatId });
        }
        break;
      case "open_screen_picker":
        if (state?.call?.sharing) {
          send("call_stop_screen");
          break;
        }
        $("picker-cursor").checked = state?.showCursor !== false;
        send("list_share_sources");
        openDialogFrom($("screen-picker"), b);
        if (state) renderScreenPicker(state);
        break;
      case "close_screen_picker":
        closeDialogAnimated($("screen-picker"));
        break;
      case "picker_tab": {
        const nextTab = id === "screen" ? "screen" : "window";
        if (nextTab !== pickerTab) {
          pickerTab = nextTab;
          pickerSourceId = null;
          const list = $("picker-list");
          if (list) {
            list.classList.remove("is-tab-swap");
            void list.offsetWidth;
            list.classList.add("is-tab-swap");
          }
          if (state) renderScreenPicker(state);
        }
        break;
      }
      case "picker_select":
        pickerSourceId = id;
        if (state) renderScreenPicker(state);
        break;
      case "picker_res":
        pickerRes = Number(id) === 720 ? 720 : 1080;
        if (state) renderScreenPicker(state);
        break;
      case "picker_fps":
        pickerFps = Number(id) === 30 ? 30 : 60;
        if (state) renderScreenPicker(state);
        break;
      case "start_screen_share":
        if (pickerSourceId) {
          send("call_start_screen", {
            source_id: pickerSourceId,
            max_height: pickerRes,
            fps: pickerFps,
            audio: $("picker-audio").checked,
            show_cursor: $("picker-cursor").checked,
          });
          closeDialogAnimated($("screen-picker"));
        }
        break;
      case "stop_screen_share":
        send("call_stop_screen");
        closeDialogAnimated($("screen-picker"));
        break;
      case "tile_focus":
      case "watch_stream_tile": {
        const nextStream = b.dataset.stream || null;
        const snap = captureCallStageSnapshot(nextStream);
        watchedStreamIds = nextStream ? [nextStream] : [];
        focusedStreamId = watchedStreamIds[0] || null;
        if (state) renderCall(state);
        layoutStreams();
        animateCallStageFromSnapshot(snap, 250);
        requestAnimationFrame(layoutStreams);
        break;
      }
      case "watch_stream_add": {
        const addStream = b.dataset.stream || null;
        if (addStream && !watchedStreamIds.includes(addStream) && watchedStreamIds.length < 4) {
          const snap = captureCallStageSnapshot(addStream);
          watchedStreamIds = [...watchedStreamIds, addStream];
          focusedStreamId = watchedStreamIds[0] || null;
          if (state) renderCall(state);
          layoutStreams();
          animateCallStageFromSnapshot(snap, 250);
          requestAnimationFrame(layoutStreams);
        }
        break;
      }
      case "tile_unfocus": {
        const rem = b.dataset.stream || null;
        const snap = captureCallStageSnapshot(rem || focusedStreamId);
        if (rem && watchedStreamIds.length > 1) {
          watchedStreamIds = watchedStreamIds.filter((x) => x !== rem);
        } else {
          watchedStreamIds = [];
          stripCollapsed = false;
        }
        focusedStreamId = watchedStreamIds[0] || null;
        if (state) renderCall(state);
        layoutStreams();
        animateCallStageFromSnapshot(snap, 235);
        break;
      }
      case "toggle_participants_strip": {
        const snap = captureCallStageSnapshot();
        stripCollapsed = !stripCollapsed;
        if (state) renderCall(state);
        layoutStreams();
        animateCallStageFromSnapshot(snap, 225);
        requestAnimationFrame(layoutStreams);
        setTimeout(layoutStreams, 235);
        break;
      }
      case "call_toggle_chat": {
        const snap = captureCallStageSnapshot();
        chatHiddenInCall = !chatHiddenInCall;
        if (!chatHiddenInCall) chatUnreadWhileHidden = false;
        if (state) renderCall(state);
        layoutStreams();
        animateCallStageFromSnapshot(snap, 235);
        requestAnimationFrame(layoutStreams);
        break;
      }
      case "tile_hide_preview":
        send("call_set_preview", { on: false });
        break;
      case "tile_show_preview":
        send("call_set_preview", { on: true });
        break;
      case "tile_fullscreen": {
        const tile = b.closest(".screen-tile");
        if (stageFullscreenId !== null) setStageFullscreen(null);
        else if (tile) setStageFullscreen(tile.dataset.streamId);
        break;
      }
      case "tile_vol_mute": {
        const peerId = b.dataset.peerId || null;
        const inp = peerId
          ? document.querySelector(`.tile-vol[data-peer-id="${peerId}"]`)
          : document.querySelector(".tile-vol");
        const cur = inp ? Number(inp.value) : screenVolPct;
        let nextPct;
        if (cur > 0) {
          if (peerId) lastScreenVolByPeer.set(peerId, cur);
          else lastScreenVolPct = cur;
          nextPct = 0;
        } else {
          nextPct = (peerId ? lastScreenVolByPeer.get(peerId) : lastScreenVolPct) || 100;
        }
        screenVolPct = nextPct;
        send("call_screen_volume", { id: peerId, volume: nextPct / 100 });
        syncStreamVolUI(peerId, nextPct);
        break;
      }
      case "open_lightbox": {
        if (file) openLightbox(`/att/${encodeURIComponent(file)}`, b.alt || file, file, b);
        break;
      }
      case "lightbox_close":
        closeLightbox();
        break;
      case "lightbox_scale":
        toggleLightboxScale();
        break;
      case "lightbox_zoom_in":
        stepLightboxZoom(1);
        break;
      case "lightbox_zoom_out":
        stepLightboxZoom(-1);
        break;
      case "restart": {
        const hasActiveSession = Boolean(state && (sessionBusy(state) || state.call));
        if (hasActiveSession) {
          const dlg = $("update-confirm-modal");
          text("update-confirm-title", pick("Установить обновление?", "Install update?"));
          text("update-confirm-text", pick(
            "Текущий звонок или игровая сессия будет завершена автоматически, после чего Lineup перезапустится.",
            "Your current call or game session will end automatically and Lineup will restart.",
          ));
          openDialogFrom(dlg, b);
        } else {
          send("restart");
        }
        break;
      }
      case "close_update_confirm":
        closeDialogAnimated($("update-confirm-modal"));
        break;
      case "confirm_restart":
        closeDialogAnimated($("update-confirm-modal"));
        send("restart");
        break;
      case "lightbox_save":
        if (lightboxFile) send("save_image", { file: lightboxFile, name: $("lightbox-caption").textContent });
        break;
      case "lightbox_open_file":
        if (lightboxFile) send("open_attachment", { file: lightboxFile });
        break;
      case "tile_zoom_in": setFsZoom(fsZoom + 0.35); break;
      case "tile_zoom_out": setFsZoom(fsZoom - 0.35); break;
      case "tile_zoom_reset": setFsZoom(1); break;
      case "focus_call_chat":
        if (state?.call?.chatId) {
          const cid = state.call.chatId;
          if (cid.startsWith("srv:")) {
            const rest = cid.slice(4);
            const sep = rest.indexOf(":");
            if (sep > 0) send("select_server", { server_id: rest.slice(0, sep) });
          } else {
            send("select_server", { server_id: null });
          }
          send("open_chat", { chat_id: cid });
          if (!wide()) go("play");
        }
        break;
      case "toggle_mic_test":
        send("toggle_mic_test");
        break;
      case "peer_menu_mute": {
        const p = state?.call?.participants?.find((x) => x.id === peerMenuId);
        if (p) send("call_peer_mute", { id: p.id, muted: !p.localMuted });
        closePeerMenu();
        break;
      }
      case "peer_menu_watch":
        if (peerMenuId) {
          const s = state?.call?.streams?.find((x) => x.id === peerMenuId);
          if (s) {
            const snap = captureCallStageSnapshot(s.streamId);
            watchedStreamIds = [s.streamId];
            focusedStreamId = s.streamId;
            if (state) renderCall(state);
            layoutStreams();
            animateCallStageFromSnapshot(snap, 250);
            requestAnimationFrame(layoutStreams);
          }
        }
        closePeerMenu();
        break;
      case "pick_file": $("chat-file").click(); break;
      case "open_attachment":
        if (file) send("open_attachment", { file });
        break;
      case "ask_remove":
        confirmRemove = id;
        render(state);
        focusAction($("friend-sections"), "ask_remove", id);
        break;
      case "cancel_remove": cancelRemove(id); break;
      case "remove_friend":
        confirmRemove = null;
        send("remove_friend", { id });
        $("add-input").focus();
        break;
      case "accept_invite":
        send("accept_invite", { id, options: options() });
        send("close_chat");
        if (!wide()) go("play");
        break;
      case "invite_friend":
        send("invite_friend", { id });
        send("close_chat");
        if (!wide()) go("play");
        break;
      case "allow":
      case "deny":
      case "kick":
        send(action, { id: Number(id) });
        break;
      default: send(action, id ? { id } : {});
    }
    return;
  }
  if (!e.target.closest("#peer-menu")) closePeerMenu();
  const msgSenderClick = e.target.closest(".msg[data-msg-id] .msg-gutter .avatar, .msg[data-msg-id] .msg-meta b");
  if (msgSenderClick) {
    const row = msgSenderClick.closest(".msg[data-msg-id]");
    const inDrawer = Boolean(row?.closest("#voice-drawer"));
    const pool = inDrawer ? (state?.drawerMessages || []) : (state?.messages || []);
    const m = pool.find((x) => x.id === row?.dataset.msgId);
    if (m?.sender) openUserProfile(m.sender, msgSenderClick);
    return;
  }
  const settingsAv = e.target.closest("#settings-avatar");
  if (settingsAv && state?.me?.id) {
    const ver = state.avatars?.[state.me.id];
    if (ver) {
      openLightbox(`/av/${encodeURIComponent(state.me.id)}?v=${encodeURIComponent(ver)}`, state.me.name, null, settingsAv);
    } else {
      $("avatar-file").click();
    }
    return;
  }
  const chatAv = e.target.closest("#chat-avatar");
  if (chatAv && state?.activeChat?.startsWith("dm:")) {
    const f = (state.friends || []).find((x) => x.chatId === state.activeChat);
    if (f) openUserProfile(f.id, chatAv);
    return;
  }
  if (!e.target.closest("#friend-menu")) closeFriendMenu();
  if (!e.target.closest("#msg-menu")) closeMsgMenu();
  const liveCard = e.target.closest(".call-card[data-sharing='1']");
  if (liveCard && liveCard.dataset.peerId) {
    const s = state?.call?.streams?.find((x) => x.id === liveCard.dataset.peerId);
    if (s) {
      if (!watchedStreamIds.includes(s.streamId)) {
        const snap = captureCallStageSnapshot(s.streamId);
        watchedStreamIds = [s.streamId];
        focusedStreamId = s.streamId;
        if (state) renderCall(state);
        layoutStreams();
        animateCallStageFromSnapshot(snap, 250);
        requestAnimationFrame(layoutStreams);
      } else {
        setStageFullscreen(s.streamId);
      }
    }
    return;
  }
  const chatRow = e.target.closest("[data-open-chat]");
  if (chatRow && !e.target.closest("button")) {
    send("open_chat", { chat_id: chatRow.dataset.openChat });
    if (!wide()) go("play");
    setTimeout(() => $("chat-input")?.focus(), 40);
  }
});

// Watching mode is entered via "Смотреть" on any stream preview tile in #call-grid,
// exited via the collapse button or Esc, and expanded to fullscreen via double-click or button.

// Fullscreen for a stream is handled by us, not by the browser API: WebView2
// does not resize the native window for `requestFullscreen`, which left the
// window frame, the top bar and the taskbar visible around the video.
let stageFullscreenId = null;
let fsZoom = 1;
let fsPanX = 0;
let fsPanY = 0;
let fsHudTimer = null;
let fsPanning = false;
let fsPanStartX = 0;
let fsPanStartY = 0;
let fsPanOrigX = 0;
let fsPanOrigY = 0;
let lastScreenVolPct = 100;
const lastScreenVolByPeer = new Map();
let lightboxFile = null;
let lightboxSourceEl = null;
let lightboxCloseTimer = null;

function appendLinkified(el, textStr) {
  const re = /(https?:\/\/[^\s<>'"]+)/gi;
  let last = 0;
  let match;
  while ((match = re.exec(textStr)) !== null) {
    if (match.index > last) el.append(document.createTextNode(textStr.slice(last, match.index)));
    let url = match[1];
    let trailing = "";
    while (/[.,!?;:)]$/.test(url)) {
      trailing = url.slice(-1) + trailing;
      url = url.slice(0, -1);
    }
    const a = document.createElement("a");
    a.className = "msg-link";
    a.href = "#";
    a.dataset.openUrl = url;
    a.textContent = url;
    a.title = url;
    el.append(a);
    if (trailing) el.append(document.createTextNode(trailing));
    last = re.lastIndex;
  }
  if (last < textStr.length) el.append(document.createTextNode(textStr.slice(last)));
}

let lightboxDrag = null;
let lightboxScale = 1;
let lightboxFitScale = 1;
let lightboxIsAvatar = false;

function lightboxBounds() {
  const area = $("lightbox-viewport");
  const img = $("lightbox-img");
  const w = img.naturalWidth || 1;
  const h = img.naturalHeight || 1;
  const dpr = window.devicePixelRatio || 1;
  const actual = 1 / dpr;
  const maxFit = Math.min((area.offsetWidth - 48) / w, (area.offsetHeight - 40) / h);
  let fit = Math.min(actual, maxFit);
  // Small images & avatars (e.g. 128x128) open at a comfortable readable size instead of a tiny postage stamp.
  if (lightboxIsAvatar || Math.max(w, h) < 320) {
    const comfortTarget = Math.min(420, Math.min(area.offsetWidth - 64, area.offsetHeight - 64));
    const comfortScale = comfortTarget / Math.max(w, h);
    fit = Math.min(maxFit, Math.max(actual, comfortScale));
  }
  const minScale = Math.min(fit * 0.5, actual * 0.25);
  const maxScale = Math.max(actual * 5, fit * 4);
  return { area, img, w, h, actual, fit, minScale, maxScale };
}

function applyLightboxScale(nextScale, point) {
  const { area, img, w, h, actual, fit, minScale, maxScale } = lightboxBounds();
  if (!img.naturalWidth) return;
  cancelAnims(img);
  const old = img.getBoundingClientRect();
  const x = point && old.width ? (point.clientX - old.left) / old.width : 0.5;
  const y = point && old.height ? (point.clientY - old.top) / old.height : 0.5;
  const scale = Math.max(minScale, Math.min(maxScale, nextScale));
  lightboxScale = scale;
  lightboxFitScale = fit;
  const dispW = w * scale;
  const dispH = h * scale;
  img.style.width = dispW + "px";
  img.style.height = dispH + "px";
  const overflows = dispW > area.clientWidth + 1 || dispH > area.clientHeight + 1;
  const isZoomed = overflows || scale > fit * 1.03;
  img.classList.toggle("is-zoomed", isZoomed);
  img.classList.toggle("is-panning-ready", overflows);
  img.classList.remove("is-native");
  const button = $("lightbox-scale");
  button.disabled = false;
  const pct = Math.round((scale / actual) * 100);
  button.textContent = `${pct}%`;
  button.title = Math.abs(scale - fit) > 0.02
    ? pick("Сбросить масштаб (0)", "Reset zoom (0)")
    : pick("Исходный размер / приблизить", "Actual size / zoom");
  const zin = $("lightbox-zoom-in");
  const zout = $("lightbox-zoom-out");
  if (zin) zin.disabled = scale >= maxScale - 0.005;
  if (zout) zout.disabled = scale <= minScale + 0.005;
  text("lightbox-dimensions", w + " × " + h);
  const rect = area.getBoundingClientRect();
  if (overflows) {
    area.scrollLeft = x * dispW - (point ? point.clientX - rect.left : area.clientWidth / 2);
    area.scrollTop = y * dispH - (point ? point.clientY - rect.top : area.clientHeight / 2);
  } else {
    area.scrollLeft = 0;
    area.scrollTop = 0;
  }
}

function sizeLightbox(native, point) {
  const img = $("lightbox-img");
  if (!img.naturalWidth) return;
  const { actual, fit } = lightboxBounds();
  applyLightboxScale(native ? actual : fit, point);
}

function stepLightboxZoom(dir, point) {
  const img = $("lightbox-img");
  if (!img.naturalWidth) return;
  const factor = dir > 0 ? 1.25 : 1 / 1.25;
  applyLightboxScale(lightboxScale * factor, point);
}

function toggleLightboxScale(point) {
  const img = $("lightbox-img");
  if (!img.naturalWidth) return;
  const { actual, fit } = lightboxBounds();
  // If image was shrunk to fit, toggle Fit <-> 100% native pixels; otherwise toggle Fit <-> 2x zoom.
  if (fit < actual - 0.01) {
    const atNative = Math.abs(lightboxScale - actual) < 0.02;
    applyLightboxScale(atNative ? fit : actual, point);
  } else {
    const zoomedIn = lightboxScale > fit * 1.15;
    applyLightboxScale(zoomedIn ? fit : fit * 2, point);
  }
}

function openLightbox(src, caption, file, sourceEl = null) {
  const lb = $("img-lightbox");
  const img = $("lightbox-img");
  lightboxFile = file;
  lightboxIsAvatar = !file && (src.startsWith("/av/") || Boolean(sourceEl?.closest?.(".avatar, .profile-avatar-btn")));
  lightboxSourceEl = sourceEl;
  lightboxDrag = null;
  lightboxScale = 1;
  lightboxFitScale = 1;
  clearTimeout(lightboxCloseTimer);
  lightboxCloseTimer = null;
  cancelAnims(img);
  const fromRect = sourceEl?.isConnected ? sourceEl.getBoundingClientRect() : null;
  lb.classList.remove("is-closing");
  img.classList.remove("is-zoomed", "is-native", "is-panning-ready");
  img.classList.toggle("is-avatar-preview", lightboxIsAvatar);
  img.style.visibility = "hidden";
  img.alt = caption || "";
  text("lightbox-caption", caption || "");
  text("lightbox-dimensions", "");
  $("lightbox-open-file").hidden = !file;
  $("lightbox-save").hidden = !file;
  $("lightbox-scale").disabled = false;
  $("lightbox-scale").textContent = "100%";
  lb.hidden = false;
  try {
    if (!lb.open) lb.showModal();
  } catch {}
  $("lightbox-viewport").focus({ preventScroll: true });
  img.onload = () => {
    sizeLightbox(false);
    img.style.visibility = "";
    if (fromRect) flipElement(img, fromRect, 240);
  };
  img.onerror = () => {
    img.style.visibility = "";
    toast(pick("Не удалось прочитать изображение.", "Could not load image."));
  };
  img.src = src;
  requestAnimationFrame(() => {
    if (!lb.hidden && !lb.classList.contains("is-closing")) lb.classList.add("is-open");
  });
}

function closeLightbox() {
  const lb = $("img-lightbox");
  const img = $("lightbox-img");
  if (!lb || lb.hidden || lb.classList.contains("is-closing")) return;
  lightboxFile = null;
  lightboxDrag = null;
  img.onload = img.onerror = null;
  cancelAnims(img);
  if (img.classList.contains("is-zoomed")) sizeLightbox(false);
  if (!canAnimate()) {
    lb.classList.remove("is-open", "is-closing");
    try { if (lb.open) lb.close(); } catch {}
    lb.hidden = true;
    if (img) {
      img.src = "";
      img.classList.remove("is-zoomed");
    }
    lightboxSourceEl = null;
    return;
  }
  img.classList.remove("is-zoomed");
  lb.classList.remove("is-open");
  lb.classList.add("is-closing");
  const targetRect = lightboxSourceEl?.isConnected ? lightboxSourceEl.getBoundingClientRect() : null;
  const curRect = img.getBoundingClientRect();
  let anim = null;
  if (targetRect && targetRect.width > 2 && curRect.width > 2) {
    const dx = targetRect.left - curRect.left;
    const dy = targetRect.top - curRect.top;
    const sx = targetRect.width / curRect.width;
    const sy = targetRect.height / curRect.height;
    anim = runAnim(img, [
      { transformOrigin: "top left", transform: "none", opacity: 1 },
      { transformOrigin: "top left", transform: `translate(${dx}px, ${dy}px) scale(${sx}, ${sy})`, opacity: 0.94 },
    ], { duration: 240, easing: EASE_FLUID, fill: "forwards" });
  } else {
    anim = runAnim(img, [
      { transform: "scale(1)", opacity: 1 },
      { transform: "scale(.96)", opacity: 0 },
    ], { duration: 200, easing: EASE_EXIT, fill: "forwards" });
  }
  const finish = () => {
    if (lightboxCloseTimer) {
      clearTimeout(lightboxCloseTimer);
      lightboxCloseTimer = null;
    }
    if (!lb.classList.contains("is-closing")) return;
    lb.classList.remove("is-closing", "is-open");
    try { if (lb.open) lb.close(); } catch {}
    lb.hidden = true;
    cancelAnims(img);
    img.src = "";
    lightboxSourceEl = null;
  };
  anim?.addEventListener("finish", finish);
  lightboxCloseTimer = setTimeout(finish, 230);
}

const lightboxImg = $("lightbox-img");
const lightboxViewport = $("lightbox-viewport");
lightboxImg.addEventListener("pointerdown", (e) => {
  lightboxDrag = null;
  if (e.button !== 0 || e.pointerType !== "mouse" || !lightboxImg.classList.contains("is-panning-ready")) return;
  lightboxDrag = { x: e.clientX, y: e.clientY, left: lightboxViewport.scrollLeft,
    top: lightboxViewport.scrollTop, moved: false };
  lightboxImg.setPointerCapture(e.pointerId);
});
lightboxImg.addEventListener("pointermove", (e) => {
  if (!lightboxDrag || !lightboxImg.hasPointerCapture(e.pointerId)) return;
  const dx = lightboxDrag.x - e.clientX, dy = lightboxDrag.y - e.clientY;
  if (!lightboxDrag.moved && Math.abs(dx) + Math.abs(dy) < 4) return;
  lightboxDrag.moved = true;
  lightboxViewport.scrollLeft = lightboxDrag.left + dx;
  lightboxViewport.scrollTop = lightboxDrag.top + dy;
});
lightboxViewport.addEventListener("wheel", (e) => {
  if ($("img-lightbox").hidden || !lightboxImg.naturalWidth) return;
  e.preventDefault();
  const step = e.deltaY < 0 ? 1.15 : 1 / 1.15;
  applyLightboxScale(lightboxScale * step, e);
}, { passive: false });
$("img-lightbox").addEventListener("cancel", (e) => {
  e.preventDefault();
  closeLightbox();
});
$("img-lightbox").addEventListener("click", (e) => {
  if (e.target === $("img-lightbox") || e.target === lightboxViewport) closeLightbox();
  else if (e.target === lightboxImg && !lightboxDrag?.moved) toggleLightboxScale(e);
  lightboxDrag = null;
});
window.addEventListener("resize", () => {
  if (!$("img-lightbox").hidden) {
    const ratio = lightboxFitScale > 0 ? lightboxScale / lightboxFitScale : 1;
    const { fit } = lightboxBounds();
    applyLightboxScale(fit * ratio);
  }
});

document.addEventListener("click", (e) => {
  const link = e.target.closest("a.msg-link[data-open-url]");
  if (!link) return;
  e.preventDefault();
  send("open_url", { url: link.dataset.openUrl });
});

function syncStreamVolUI(peerId, pct) {
  const val = typeof pct === "number" ? pct : screenVolPct;
  const icon = val === 0 ? "#i-volume-off" : "#i-volume";
  const selInp = peerId ? `.tile-vol[data-peer-id="${peerId}"]` : ".tile-vol";
  const selBtn = peerId ? `.tile-vol-btn[data-peer-id="${peerId}"] use` : ".tile-vol-btn use";
  for (const inp of document.querySelectorAll(selInp)) {
    inp.value = String(val);
    inp.style.setProperty("--pct", `${Math.round(val / 2)}%`);
  }
  for (const use of document.querySelectorAll(selBtn)) use.setAttribute("href", icon);
}

function showFsHud() {
  if (stageFullscreenId === null) return;
  document.body.classList.add("is-fs-hud");
  clearTimeout(fsHudTimer);
  fsHudTimer = setTimeout(() => {
    if (stageFullscreenId === null) return;
    if (document.querySelector(".screen-tile.is-fs .screen-bar:hover, .screen-tile.is-fs .fs-top-bar:hover")) return;
    document.body.classList.remove("is-fs-hud");
  }, 2400);
}

function getActiveStreamTile() {
  if (stageFullscreenId !== null) {
    return document.querySelector(".screen-tile.is-fs");
  }
  return document.querySelector("#screen-grid .screen-tile");
}

function resetStreamZoom() {
  fsZoom = 1;
  fsPanX = 0;
  fsPanY = 0;
  fsPanning = false;
  document.body.classList.remove("is-fs-zoomed", "is-fs-panning");
  for (const tile of document.querySelectorAll("#screen-grid .screen-tile")) {
    tile.classList.remove("is-zoomed");
    const cv = tile.querySelector("canvas");
    if (cv) cv.style.transform = "";
    const lbl = tile.querySelector(".tile-zoom-val");
    if (lbl) lbl.textContent = "100%";
  }
}

function applyFsTransform() {
  const tile = getActiveStreamTile();
  const canvas = tile?.querySelector("canvas");
  if (!tile || !canvas) return;
  const rect = tile.getBoundingClientRect();
  if (rect.width < 2 || rect.height < 2) return;
  const zoomed = fsZoom > 1.01;
  if (!zoomed) {
    fsZoom = 1;
    fsPanX = 0;
    fsPanY = 0;
    canvas.style.transform = "";
  } else {
    const maxX = (rect.width * (fsZoom - 1)) / 2;
    const maxY = (rect.height * (fsZoom - 1)) / 2;
    fsPanX = Math.max(-maxX, Math.min(maxX, fsPanX));
    fsPanY = Math.max(-maxY, Math.min(maxY, fsPanY));
    canvas.style.transform = `translate(${Math.round(fsPanX)}px, ${Math.round(fsPanY)}px) scale(${fsZoom.toFixed(3)})`;
  }
  tile.classList.toggle("is-zoomed", zoomed);
  document.body.classList.toggle("is-fs-zoomed", stageFullscreenId !== null && zoomed);
  const lbl = tile.querySelector(".tile-zoom-val");
  if (lbl) lbl.textContent = `${Math.round(fsZoom * 100)}%`;
}

function setFsZoom(nextZoom, pivotX = null, pivotY = null) {
  const tile = getActiveStreamTile();
  if (!tile) return;
  const rect = tile.getBoundingClientRect();
  if (rect.width < 2 || rect.height < 2) return;
  const clamped = Math.max(1, Math.min(4, nextZoom));
  if (clamped <= 1.01) {
    fsZoom = 1;
    fsPanX = 0;
    fsPanY = 0;
  } else {
    const centerX = rect.left + rect.width / 2;
    const centerY = rect.top + rect.height / 2;
    const px = pivotX === null ? centerX : pivotX;
    const py = pivotY === null ? centerY : pivotY;
    const cx = px - centerX;
    const cy = py - centerY;
    const ratio = clamped / fsZoom;
    fsPanX = cx - (cx - fsPanX) * ratio;
    fsPanY = cy - (cy - fsPanY) * ratio;
    fsZoom = clamped;
  }
  applyFsTransform();
  if (stageFullscreenId !== null) showFsHud();
}

function setStageFullscreen(streamId) {
  const body = document.body;
  if (!streamId) {
    if (stageFullscreenId === null) return;
    const prevTile = document.querySelector(".screen-tile.is-fs");
    const fromRect = prevTile ? prevTile.getBoundingClientRect() : null;
    resetStreamZoom();
    stageFullscreenId = null;
    clearTimeout(fsHudTimer);
    body.classList.remove("is-stage-fullscreen", "is-fs-hud", "is-fs-zoomed", "is-fs-panning");
    body.removeAttribute("data-fs-tile");
    send("set_fullscreen", { on: false });
    if (state) renderCall(state);
    layoutStreams();
    const nextTile = document.querySelector("#screen-grid .screen-tile");
    if (nextTile && fromRect) flipElement(nextTile, fromRect, 225);
    return;
  }
  const prevTile = document.querySelector(`#screen-grid .screen-tile[data-stream-id="${streamId}"]`) || document.querySelector("#screen-grid .screen-tile");
  const fromRect = prevTile ? prevTile.getBoundingClientRect() : null;
  resetStreamZoom();
  stageFullscreenId = streamId;
  body.classList.add("is-stage-fullscreen");
  body.dataset.fsTile = streamId;
  send("set_fullscreen", { on: true });
  if (state) renderCall(state);
  applyFsTransform();
  showFsHud();
  const fsTile = document.querySelector(".screen-tile.is-fs");
  if (fsTile && fromRect) flipElement(fsTile, fromRect, 235);
}

// Escape resets zoom first, then exits fullscreen, then unpins stream. '0' resets zoom.
document.addEventListener("keydown", (e) => {
  if (bindingHotkeyId || peerMenuId || friendMenuTarget || msgMenuTarget) return;
  if (!$("img-lightbox")?.hidden) {
    if (e.key === "+" || e.key === "=") { e.preventDefault(); stepLightboxZoom(1); return; }
    if (e.key === "-" || e.key === "_") { e.preventDefault(); stepLightboxZoom(-1); return; }
    if (e.key === "0") { e.preventDefault(); sizeLightbox(false); return; }
    if (e.key === "Escape") { e.preventDefault(); closeLightbox(); return; }
    return;
  }
  if (document.querySelector("dialog[open]")) return;
  if (e.key === "0" && fsZoom > 1.01 && getActiveStreamTile() && !e.target.closest("input, textarea, select")) {
    setFsZoom(1);
    return;
  }
  if (e.key !== "Escape") return;
  if (!$("img-lightbox")?.hidden) {
    closeLightbox();
    return;
  }
  if (replyToMsg || editingMsg) {
    cancelComposerMode(false);
    return;
  }
  if (stageFullscreenId !== null) {
    if (fsZoom > 1.01) setFsZoom(1);
    else setStageFullscreen(null);
    return;
  }
  if (watchedStreamIds.length === 0) return;
  if (fsZoom > 1.01) {
    setFsZoom(1);
    return;
  }
  const snap = captureCallStageSnapshot(watchedStreamIds[0]);
  watchedStreamIds = [];
  focusedStreamId = null;
  if (state) renderCall(state);
  animateCallStageFromSnapshot(snap, 235);
});

// Mouse wheel zoom (1x..4x) + drag-to-pan in both windowed & fullscreen stream views, plus auto-hiding HUD in fullscreen.
window.addEventListener("mousemove", () => {
  if (stageFullscreenId !== null) showFsHud();
});
$("screen-grid").addEventListener("wheel", (e) => {
  const tile = e.target.closest(".screen-tile");
  if (!tile) return;
  e.preventDefault();
  const factor = e.deltaY < 0 ? 1.18 : 1 / 1.18;
  setFsZoom(fsZoom * factor, e.clientX, e.clientY);
}, { passive: false });
$("screen-grid").addEventListener("pointerdown", (e) => {
  const tile = e.target.closest(".screen-tile");
  if (!tile || fsZoom <= 1.01 || e.button !== 0) return;
  if (e.target.closest(".screen-bar, .fs-top-bar")) return;
  e.preventDefault();
  fsPanning = true;
  fsPanStartX = e.clientX;
  fsPanStartY = e.clientY;
  fsPanOrigX = fsPanX;
  fsPanOrigY = fsPanY;
  document.body.classList.add("is-fs-panning");
});
window.addEventListener("pointermove", (e) => {
  if (!fsPanning) return;
  fsPanX = fsPanOrigX + (e.clientX - fsPanStartX);
  fsPanY = fsPanOrigY + (e.clientY - fsPanStartY);
  applyFsTransform();
});
const endStreamPan = () => {
  if (!fsPanning) return;
  fsPanning = false;
  document.body.classList.remove("is-fs-panning");
};
window.addEventListener("pointerup", endStreamPan);
window.addEventListener("pointercancel", endStreamPan);
window.addEventListener("blur", endStreamPan);

// Keep the watched stream sized edge-to-edge in its exact native aspect ratio
// whenever the window, stage resizer, participant strip, or chat visibility changes.
if (typeof ResizeObserver !== "undefined") {
  new ResizeObserver(() => layoutStreams()).observe($("screen-grid"));
  new ResizeObserver(() => layoutCallGrid()).observe($("call-strip-wrap"));
}

// Double-click any screen tile to toggle true fullscreen (ignore bars).
$("screen-grid").addEventListener("dblclick", (e) => {
  if (e.target.closest(".screen-bar, .fs-top-bar")) return;
  const tile = e.target.closest(".screen-tile");
  if (!tile) return;
  if (stageFullscreenId !== null) setStageFullscreen(null);
  else setStageFullscreen(tile.dataset.streamId);
});
$("screen-grid").addEventListener("input", (e) => {
  if (e.target.classList.contains("tile-vol")) {
    const peerId = e.target.dataset.peerId || null;
    const pct = Number(e.target.value);
    screenVolPct = pct;
    if (pct > 0) {
      if (peerId) lastScreenVolByPeer.set(peerId, pct);
      else lastScreenVolPct = pct;
    }
    send("call_screen_volume", { id: peerId, volume: pct / 100 });
    syncStreamVolUI(peerId, pct);
  }
});

// Draggable resizer between call/screen stage and chat messages.
function getStageBounds(hasStreams) {
  const stage = $("call-stage");
  const grid = $("call-grid");
  const ctrls = stage?.querySelector(".call-controls");
  const note = $("stage-note");
  const main = stage?.parentElement;
  const collapsed = stage?.classList.contains("is-strip-collapsed");
  const cs = stage ? getComputedStyle(stage) : null;
  const padT = cs ? (parseFloat(cs.paddingTop) || 12) : 12;
  const padB = cs ? (parseFloat(cs.paddingBottom) || 26) : 26;
  const gap = cs ? (parseFloat(cs.rowGap) || 10) : 10;
  const firstCard = grid?.querySelector(".call-card");
  const cardH = firstCard ? Math.ceil(firstCard.getBoundingClientRect().height) : (hasStreams ? 102 : 120);
  const noteH = note && !note.hidden ? Math.ceil(note.getBoundingClientRect().height) + gap : 0;
  const ctrlH = ctrls ? Math.ceil(ctrls.getBoundingClientRect().height) : 60;
  // Minimum height always keeps participants + hover arrow lane + bottom controls completely clear of the resizer.
  const gridMin = collapsed ? 0 : (hasStreams ? Math.max(96, cardH + 6) : Math.min(Math.max(112, cardH + 6), 220));
  const arrowLane = hasStreams ? 26 : 0;
  const videoMin = hasStreams ? 120 : 0;
  const gaps = hasStreams ? (collapsed ? gap : gap * 2) : gap;
  const minH = Math.ceil(padT + padB + noteH + videoMin + gridMin + arrowLane + ctrlH + gaps + 6);
  // Maximum height always leaves header + composer + readable chat history (~140px).
  const mainH = main ? main.getBoundingClientRect().height : window.innerHeight - 56;
  const maxH = Math.max(minH, Math.round(mainH - 210));
  return { minH, maxH };
}

function clampStageHeight() {
  const stage = $("call-stage");
  if (!stage || stage.hidden || stageResizing || $("chat")?.classList.contains("is-chat-hidden") || !stage.classList.contains("has-height")) return;
  const cur = parseFloat(stage.style.getPropertyValue("--stage-h")) || stage.getBoundingClientRect().height;
  const { minH, maxH } = getStageBounds(stage.classList.contains("has-streams"));
  const clamped = Math.max(minH, Math.min(maxH, Math.round(cur)));
  if (Math.abs(clamped - cur) >= 1) {
    stage.style.setProperty("--stage-h", `${clamped}px`);
  }
  layoutCallGrid();
}
window.addEventListener("resize", clampStageHeight);

(() => {
  const stage = $("call-stage");
  const resizer = $("call-resizer");
  let startY = 0;
  let startH = 0;
  const onMove = (e) => {
    if (!stageResizing) return;
    const { minH, maxH } = getStageBounds(stage.classList.contains("has-streams"));
    const nextH = Math.max(minH, Math.min(maxH, Math.round(startH + (e.clientY - startY))));
    stage.style.setProperty("--stage-h", `${nextH}px`);
    stage.classList.add("has-height");
  };
  const endDrag = () => {
    if (!stageResizing) return;
    stageResizing = false;
    resizer.classList.remove("is-dragging");
    document.body.style.cursor = "";
    window.removeEventListener("pointermove", onMove);
    window.removeEventListener("pointerup", endDrag);
    window.removeEventListener("pointercancel", endDrag);
    const h = Math.round(stage.getBoundingClientRect().height);
    try { localStorage.setItem(`duolink.stageHeight.${stage.classList.contains("has-streams") ? "s" : "v"}`, String(h)); } catch {}
  };
  resizer.addEventListener("pointerdown", (e) => {
    e.preventDefault();
    stageResizing = true;
    startY = e.clientY;
    startH = stage.getBoundingClientRect().height;
    resizer.classList.add("is-dragging");
    document.body.style.cursor = "ns-resize";
    try { resizer.setPointerCapture(e.pointerId); } catch {}
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", endDrag);
    window.addEventListener("pointercancel", endDrag);
  });
})();

document.addEventListener("contextmenu", (e) => {
  const card = e.target.closest(".call-card");
  if (card && card.dataset.isSelf !== "1") {
    e.preventDefault();
    closeFriendMenu();
    const p = state?.call?.participants?.find((x) => x.id === card.dataset.peerId);
    if (p) openPeerMenu(p, e.clientX, e.clientY);
    return;
  }
  closePeerMenu();
  const frow = e.target.closest(".panel .friend[data-friend-id]");
  if (frow) {
    e.preventDefault();
    const f = state?.friends?.find((x) => x.id === frow.dataset.friendId);
    if (f) openFriendMenu(f, e.clientX, e.clientY);
    return;
  }
  const grow = e.target.closest(".panel .friend[data-group-id]");
  if (grow) {
    e.preventDefault();
    closeMsgMenu();
    const g = state?.groups?.find((x) => x.id === grow.dataset.groupId);
    if (g) openGroupMenu(g, e.clientX, e.clientY);
    return;
  }
  closeFriendMenu();
  const msgEl = e.target.closest(".msg[data-msg-id]");
  if (msgEl) {
    e.preventDefault();
    const inDrawer = Boolean(msgEl.closest("#voice-drawer"));
    const pool = inDrawer ? (state?.drawerMessages || []) : (state?.messages || []);
    const m = pool.find((x) => x.id === msgEl.dataset.msgId);
    const cid = msgEl.dataset.chatId || (inDrawer ? state?.drawerChat : state?.activeChat);
    if (m && cid) openMsgMenu(m, cid, e.clientX, e.clientY, inDrawer);
    return;
  }
  closeMsgMenu();
});

$("peer-menu-vol").addEventListener("input", (e) => {
  if (!peerMenuId) return;
  const pct = Number(e.target.value);
  text("peer-menu-vol-val", `${pct}%`);
  send("call_peer_volume", { id: peerMenuId, volume: pct / 100 });
});

for (const sh of settings.querySelectorAll(".sheet")) {
  sh.addEventListener("scroll", () => {
    sh.style.setProperty("--sheet-fade", `${Math.min(16, Math.max(0, sh.scrollTop))}px`);
  }, { passive: true });
}

$("chat-messages").addEventListener("scroll", updateScrollBottomBtn, { passive: true });

$("chat-input").addEventListener("keydown", (e) => {
  if (e.key !== "ArrowUp" || e.ctrlKey || e.altKey || e.metaKey || e.shiftKey) return;
  if ($("chat-input").value !== "" || editingMsg || !state?.activeChat) return;
  const list = state.messages || [];
  for (let i = list.length - 1; i >= 0; i--) {
    const m = list[i];
    if (m.sender === state.me?.id && m.kind === "text") {
      e.preventDefault();
      replyToMsg = null;
      editingMsg = { chatId: state.activeChat, id: m.id, body: m.body };
      renderComposerBanner();
      const inp = $("chat-input");
      inp.value = m.body;
      inp.setSelectionRange(inp.value.length, inp.value.length);
      break;
    }
  }
});

$("qs-input")?.addEventListener("input", () => {
  qsIdx = 0;
  renderQuickSwitcher();
});
$("qs-input")?.addEventListener("keydown", (e) => {
  if (e.key === "ArrowDown") {
    e.preventDefault();
    if (qsItems.length) { qsIdx = (qsIdx + 1) % qsItems.length; renderQuickSwitcher(); }
  } else if (e.key === "ArrowUp") {
    e.preventDefault();
    if (qsItems.length) { qsIdx = (qsIdx - 1 + qsItems.length) % qsItems.length; renderQuickSwitcher(); }
  } else if (e.key === "Enter") {
    e.preventDefault();
    pickQuickSwitcher(qsIdx);
  }
});
$("quick-switcher")?.addEventListener("click", (e) => {
  if (e.target === $("quick-switcher")) closeDialogAnimated($("quick-switcher"));
});

settings.addEventListener("click", (e) => { if (e.target === settings) closeDialogAnimated(settings); });
settings.addEventListener("close", () => {
  listenForHotkey(null);
  if (state?.micTesting) send("stop_mic_test");
});
document.addEventListener("keydown", (e) => {
  if (!bindingHotkeyId && (e.ctrlKey || e.metaKey) && e.code === "KeyK") {
    e.preventDefault();
    openQuickSwitcher();
    return;
  }
  if (e.key === "Escape" && (peerMenuId || friendMenuTarget || msgMenuTarget)) {
    closePeerMenu();
    closeFriendMenu();
    closeMsgMenu();
    return;
  }
  if (e.key !== "Escape" || settings.open || (view !== "friends" && !confirmRemove)) return;
  if (confirmRemove) {
    cancelRemove(confirmRemove);
  } else if (!wide()) {
    go("play");
  }
});
wideQuery.addEventListener("change", () => {
  view = "play";
  if (state) render(state);
});

$("guest-form").addEventListener("submit", (e) => {
  e.preventDefault();
  save();
  send("guest_start", { code: guestCode.value, options: options() });
});
guestCode.addEventListener("input", () => {
  guestCode.removeAttribute("aria-invalid");
  if (state?.guest.codeError) send("clear_code_error");
});

$("add-form").addEventListener("submit", (e) => {
  e.preventDefault();
  const query = $("add-input").value.trim();
  if (query) send("add_friend", { query });
});

$("nick-form").addEventListener("submit", (e) => {
  e.preventDefault();
  const name = $("nick-input").value.trim();
  if (!NICK.test(name)) return toast($("nick-hint").textContent);
  send("set_name", { name });
});
$("nick-settings").addEventListener("submit", (e) => {
  e.preventDefault();
  const name = $("nick-edit").value.trim();
  if (!NICK.test(name)) return toast($("nick-hint").textContent);
  send("set_name", { name });
});

$("discord").addEventListener("change", (e) => send("set_discord", { on: e.target.checked }));
$("ui-sounds").addEventListener("change", (e) => send("set_sounds", { on: e.target.checked }));
$("pref-dnd").addEventListener("change", (e) => send("set_dnd", { on: e.target.checked }));
$("autostart").addEventListener("change", (e) => send("set_autostart", { on: e.target.checked }));
$("cloud-url-form")?.addEventListener("submit", (e) => {
  e.preventDefault();
  send("set_cloud_url", { url: ($("cloud-url-input")?.value || "").trim() });
});
$("titlebar-drag")?.addEventListener("mousedown", (e) => {
  if (e.button === 0 && e.detail === 1) send("win_drag");
});
$("titlebar-drag")?.addEventListener("dblclick", () => send("win_toggle_max"));
$("profile-modal")?.addEventListener("click", (e) => { if (e.target === $("profile-modal")) closeDialogAnimated($("profile-modal")); });
$("screen-picker").addEventListener("click", (e) => { if (e.target === $("screen-picker")) closeDialogAnimated($("screen-picker")); });
$("add-to-call-modal").addEventListener("click", (e) => { if (e.target === $("add-to-call-modal")) closeDialogAnimated($("add-to-call-modal")); });
$("server-modal")?.addEventListener("click", (e) => { if (e.target === $("server-modal")) closeDialogAnimated($("server-modal")); });
$("server-invite-modal")?.addEventListener("click", (e) => { if (e.target === $("server-invite-modal")) closeDialogAnimated($("server-invite-modal")); });
$("channel-modal")?.addEventListener("click", (e) => { if (e.target === $("channel-modal")) closeDialogAnimated($("channel-modal")); });
$("server-settings-modal")?.addEventListener("click", (e) => {
  if (e.target === $("server-settings-modal")) {
    confirmLeaveServerId = null;
    closeDialogAnimated($("server-settings-modal"));
  }
});

$("server-create-form")?.addEventListener("submit", (e) => {
  e.preventDefault();
  const name = $("server-name-input").value.trim();
  if (!name) return toast(pick("Введите название сервера.", "Enter a server name."));
  const members = [...$("server-member-list").querySelectorAll("input:checked")].map((cb) => cb.value);
  send("create_server", { name, members });
  closeDialogAnimated($("server-modal"));
});

$("server-join-form")?.addEventListener("submit", (e) => {
  e.preventDefault();
  const code = $("server-code-input").value.trim();
  if (!code) return toast(pick("Вставьте код или ссылку приглашения.", "Paste an invite code or link."));
  send("join_server_code", { code });
  closeDialogAnimated($("server-modal"));
});

$("channel-create-form")?.addEventListener("submit", (e) => {
  e.preventDefault();
  const srv = activeServerObj(state);
  const name = $("channel-name-input").value.trim();
  if (!srv) return;
  if (!name) return toast(pick("Введите название канала.", "Enter a channel name."));
  send("create_channel", { server_id: srv.id, name, kind: channelModalKind });
  closeDialogAnimated($("channel-modal"));
});

$("server-rename-form")?.addEventListener("submit", (e) => {
  e.preventDefault();
  const srv = activeServerObj(state);
  const name = $("server-rename-input").value.trim();
  if (!srv || !name) return;
  send("rename_server", { server_id: srv.id, name });
});

$("server-icon-file")?.addEventListener("change", (e) => {
  const file = e.target.files?.[0];
  e.target.value = "";
  const srv = activeServerObj(state);
  if (!file || !srv || !file.type.startsWith("image/")) return;
  const reader = new FileReader();
  reader.onload = () => {
    const img = new Image();
    img.onload = () => {
      const canvas = document.createElement("canvas");
      canvas.width = 128;
      canvas.height = 128;
      const ctx = canvas.getContext("2d");
      const side = Math.min(img.naturalWidth, img.naturalHeight);
      const sx = (img.naturalWidth - side) / 2;
      const sy = (img.naturalHeight - side) / 2;
      ctx.drawImage(img, sx, sy, side, side, 0, 0, 128, 128);
      let url = canvas.toDataURL("image/webp", 0.85);
      if (!url.startsWith("data:image/webp")) url = canvas.toDataURL("image/jpeg", 0.85);
      const comma = url.indexOf(",");
      const data_b64 = comma >= 0 ? url.slice(comma + 1) : url;
      send("set_server_icon", { server_id: srv.id, data_b64 });
    };
    img.onerror = () => toast(pick("Не удалось прочитать изображение.", "Could not load image."));
    img.src = String(reader.result || "");
  };
  reader.readAsDataURL(file);
});

$("server-channels")?.addEventListener("contextmenu", (e) => {
  const occ = e.target.closest(".voice-occ[data-peer-id]");
  if (!occ) return;
  const pid = occ.dataset.peerId;
  const peer = state?.call?.participants?.find((p) => p.id === pid && !p.isSelf);
  if (peer) {
    e.preventDefault();
    e.stopPropagation();
    closeFriendMenu();
    closeMsgMenu();
    openPeerMenu(peer, e.clientX, e.clientY);
  }
});

$("avatar-file").addEventListener("change", (e) => {
  const file = e.target.files?.[0];
  e.target.value = "";
  if (!file || !file.type.startsWith("image/")) return;
  const reader = new FileReader();
  reader.onload = () => {
    const img = new Image();
    img.onload = () => {
      const encodeSquare = (size, quality) => {
        const canvas = document.createElement("canvas");
        canvas.width = size;
        canvas.height = size;
        const ctx = canvas.getContext("2d");
        const side = Math.min(img.naturalWidth, img.naturalHeight);
        const sx = (img.naturalWidth - side) / 2;
        const sy = (img.naturalHeight - side) / 2;
        ctx.drawImage(img, sx, sy, side, side, 0, 0, size, size);
        let url = canvas.toDataURL("image/webp", quality);
        if (!url.startsWith("data:image/webp")) url = canvas.toDataURL("image/jpeg", quality);
        const comma = url.indexOf(",");
        return comma >= 0 ? url.slice(comma + 1) : url;
      };
      let data_b64 = encodeSquare(320, 0.86);
      if (data_b64.length > 90000) data_b64 = encodeSquare(256, 0.82);
      // Compact fallback for offline/inbox sync (fits within the 4 KB signalling limit;
      // automatically upgraded to full avatar once direct P2P connects).
      let thumb_b64 = encodeSquare(64, 0.55);
      if (thumb_b64.length > 2600) thumb_b64 = encodeSquare(48, 0.45);
      send("set_avatar", { data_b64, thumb_b64 });
    };
    img.onerror = () => {
      toast(pick("Не удалось прочитать изображение.", "Could not load image."));
    };
    img.src = String(reader.result || "");
  };
  reader.readAsDataURL(file);
});

function pushVoicePrefs() {
  if (!state?.voicePrefs) return;
  const gainPct = Number($("voice-gain").value);
  const sensDb = Number($("voice-sens").value);
  text("voice-gain-val", `${gainPct}%`);
  text("voice-sens-val", `${sensDb} ${pick("дБ", "dB")}`);
  send("set_voice_prefs", {
    prefs: {
      ...state.voicePrefs,
      inputId: $("voice-input").value,
      outputId: $("voice-output").value,
      noiseMode: $("voice-noise").value,
      agc: $("voice-agc").checked,
      ducking: $("voice-ducking").checked,
      aec: $("voice-aec").checked,
      ptt: $("voice-ptt").checked,
      micGain: gainPct / 100,
      autoSensitivity: $("voice-auto-sens").checked,
      sensitivityDb: sensDb,
    },
  });
}
for (const id of ["voice-input", "voice-output", "voice-noise", "voice-agc", "voice-ducking", "voice-aec", "voice-ptt", "voice-auto-sens"]) {
  $(id).addEventListener("change", pushVoicePrefs);
}
for (const id of ["voice-gain", "voice-sens"]) {
  $(id).addEventListener("input", pushVoicePrefs);
}

$("drawer-composer")?.addEventListener("submit", (e) => {
  e.preventDefault();
  const body = $("drawer-input").value.trim();
  if (!body || !state?.drawerChat) return;
  if ([...body].length > 4000) return toast(tr("Сообщение слишком длинное."));
  $("drawer-input").value = "";
  send("send_message", { chat_id: state.drawerChat, body, reply_to: null });
});

$("chat-composer").addEventListener("submit", (e) => {
  e.preventDefault();
  const body = $("chat-input").value.trim();
  if (!body || !state?.activeChat) return;
  if ([...body].length > 4000) return toast(tr("Сообщение слишком длинное."));
  $("chat-input").value = "";
  if (editingMsg && editingMsg.chatId === state.activeChat) {
    send("edit_message", { chat_id: state.activeChat, id: editingMsg.id, body });
    editingMsg = null;
    renderComposerBanner();
  } else {
    const reply_to = replyToMsg && replyToMsg.chatId === state.activeChat ? replyToMsg.id : null;
    send("send_message", { chat_id: state.activeChat, body, reply_to });
    replyToMsg = null;
    renderComposerBanner();
  }
});

function uploadChatFile(file) {
  const chatId = state?.activeChat;
  if (!file || !chatId) return;
  if (file.size > 16 * 1024 * 1024) {
    return toast(tr("Файл больше 16 МБ."));
  }
  const reader = new FileReader();
  reader.onload = () => {
    const res = String(reader.result || "");
    const comma = res.indexOf(",");
    const data_b64 = comma >= 0 ? res.slice(comma + 1) : res;
    send("send_file", {
      chat_id: chatId,
      name: file.name || `screenshot-${Date.now()}.png`,
      mime: file.type || "application/octet-stream",
      data_b64,
    });
  };
  reader.onerror = () => toast(tr("Не удалось прочитать файл."));
  reader.readAsDataURL(file);
}

$("chat-file").addEventListener("change", (e) => {
  const file = e.target.files?.[0];
  e.target.value = "";
  uploadChatFile(file);
});

// Paste screenshots/images directly into chat with Ctrl+V (like Discord).
document.addEventListener("paste", (e) => {
  if (!state?.activeChat || $("chat").hidden) return;
  const file = e.clipboardData?.files?.[0]
    || [...(e.clipboardData?.items || [])].find(it => it.kind === "file")?.getAsFile();
  if (file) {
    e.preventDefault();
    uploadChatFile(file);
  }
});

// Drag & drop files/images directly onto the chat view.
const chatEl = $("chat");
// Let the chat handle the File object, never navigate the WebView on a drop.
for (const event of ["dragover", "drop"]) {
  document.addEventListener(event, e => {
    if (e.dataTransfer?.types.includes("Files")) e.preventDefault();
  });
}
chatEl.addEventListener("dragover", (e) => {
  if (!state?.activeChat) return;
  e.preventDefault();
  chatEl.classList.add("is-dragover");
});
chatEl.addEventListener("dragleave", (e) => {
  if (!chatEl.contains(e.relatedTarget)) chatEl.classList.remove("is-dragover");
});
chatEl.addEventListener("drop", (e) => {
  chatEl.classList.remove("is-dragover");
  if (!state?.activeChat) return;
  const file = e.dataTransfer?.files?.[0];
  if (file) {
    e.preventDefault();
    uploadChatFile(file);
  }
});

let lastTypingSent = 0;
$("chat-input").addEventListener("input", () => {
  if (!state?.activeChat) return;
  const now = Date.now();
  if (now - lastTypingSent > 2500) {
    lastTypingSent = now;
    send("send_typing", { chat_id: state.activeChat });
  }
});

const HOTKEYS_KEY = "duolink.hotkeys.v1";
const DEFAULT_HOTKEYS = {
  mute: { ctrl: true, shift: true, code: "KeyM" },
  deafen: { ctrl: true, shift: true, code: "KeyD" },
  mic_off: { code: "" }, mic_on: { code: "" },
  sound_off: { code: "" }, sound_on: { code: "" },
  ptt: { code: "KeyV" },
  screen: { ctrl: true, shift: true, code: "KeyS" },
  camera: { code: "" }, stop_share: { code: "" },
  leave: { ctrl: true, shift: true, code: "KeyE" },
};
let hotkeys = (() => {
  try {
    const raw = window.lineupHotkeys ?? JSON.parse(localStorage.getItem(HOTKEYS_KEY) || "null");
    if (raw && typeof raw === "object") return { ...DEFAULT_HOTKEYS, ...raw };
  } catch {}
  return { ...DEFAULT_HOTKEYS };
})();
let bindingHotkeyId = null;
let recordedModifier = null;
let pendingTap = null;

function saveHotkeys() {
  try { localStorage.setItem(HOTKEYS_KEY, JSON.stringify(hotkeys)); } catch {}
  send("set_hotkeys", { hotkeys });
}

const KEY_NAMES = {
  ControlLeft: "L Ctrl", ControlRight: "R Ctrl", ShiftLeft: "L Shift", ShiftRight: "R Shift",
  AltLeft: "L Alt", AltRight: "R Alt", MetaLeft: "L Win", MetaRight: "R Win",
  BracketLeft: "[", BracketRight: "]", Backquote: "`", Semicolon: ";", Quote: "'",
  Backslash: "\\", Slash: "/", Minus: "-", Equal: "=", Period: ".", Comma: ",",
  ArrowLeft: "←", ArrowRight: "→", ArrowUp: "↑", ArrowDown: "↓",
  MouseMiddle: "Mouse 3", MouseBack: "Mouse 4", MouseForward: "Mouse 5",
};
const MODIFIERS = ["ctrl", "alt", "shift", "meta"];
function modifierOf(code) {
  return /^(Control|Alt|Shift|Meta)(Left|Right)$/.exec(code)?.[1].replace("Control", "Ctrl").toLowerCase();
}

function formatHotkey(hk) {
  if (!hk?.code) return pick("Не назначено", "Unbound");
  const parts = [];
  if (hk.ctrl) parts.push("Ctrl");
  if (hk.alt) parts.push("Alt");
  if (hk.shift) parts.push("Shift");
  if (hk.meta) parts.push("Win");
  parts.push(KEY_NAMES[hk.code] || hk.code.replace(/^(Key|Digit)/, ""));
  return parts.join("+");
}

function sameShortcut(a, b) {
  return a.code && a.code === b?.code && MODIFIERS.every(m => Boolean(a[m]) === Boolean(b[m]));
}

function renderHotkeys() {
  for (const btn of document.querySelectorAll(".hotkey-btn[data-id]")) {
    const id = btn.dataset.id;
    const label = btn.previousElementSibling.textContent;
    const listening = bindingHotkeyId === id;
    btn.classList.toggle("is-listening", listening);
    btn.textContent = listening
      ? (recordedModifier ? formatHotkey(recordedModifier) + "…" : pick("Нажмите…", "Press a key…"))
      : formatHotkey(hotkeys[id]);
    btn.setAttribute("aria-label", label + " · " + btn.textContent);
    const clear = btn.nextElementSibling;
    clear.disabled = !hotkeys[id]?.code;
    clear.title = pick("Убрать назначение", "Clear binding") + " · " + label;
    clear.setAttribute("aria-label", clear.title);
  }
  const hint = $("voice-ptt-hint");
  if (hint) hint.textContent = formatHotkey(hotkeys.ptt);
}

function listenForHotkey(id) {
  releasePtt();
  pendingTap = recordedModifier = null;
  bindingHotkeyId = id;
  line("settings-feedback", "");
  renderHotkeys();
}

function assignHotkey(id, spec) {
  const conflict = Object.keys(DEFAULT_HOTKEYS).find(key => key !== id && sameShortcut(spec, hotkeys[key]));
  if (conflict) {
    const label = document.querySelector('.hotkey-btn[data-id="' + conflict + '"]').previousElementSibling.textContent;
    listenForHotkey(null);
    line("settings-feedback", pick("Уже назначено для «", "Already bound to “") + label + pick("».", "”."), true);
    return;
  }
  hotkeys[id] = spec;
  listenForHotkey(null);
  saveHotkeys();
}

function runHotkey(id) {
  switch (id) {
    case "mute": send("call_toggle_mute"); break;
    case "deafen": send("call_toggle_deafen"); break;
    case "mic_off": case "mic_on": send("call_set_mute", { muted: id === "mic_off" }); break;
    case "sound_off": case "sound_on": send("call_set_deafen", { deafened: id === "sound_off" }); break;
    case "camera": send("call_toggle_camera"); break;
    case "screen": $("call-screen").click(); break;
    case "stop_share": send("call_stop_screen"); break;
    case "leave": send("call_leave"); break;
    case "ptt":
      if (!pttDown) {
        pttDown = true;
        window.duoSounds?.play("pttDown");
        send("call_set_ptt", { pressed: true });
      }
      break;
  }
}

function releasePtt() {
  if (!pttDown) return;
  pttDown = false;
  window.duoSounds?.play("pttUp");
  send("call_set_ptt", { pressed: false });
}

function consumeKey(e) {
  e.preventDefault();
  e.stopImmediatePropagation();
}

// Some keyboards report only a Windows virtual key for extra buttons.
function keyboardCode(e) {
  if (e.code && e.code !== "Unidentified") return e.code;
  return e.keyCode > 0 && e.keyCode < 256 && e.keyCode !== 229 ? "VK " + e.keyCode : "";
}

function hotkeyDown(e, code) {
  if (e.isComposing) return;
  if (e.repeat && bindingHotkeyId) return consumeKey(e);
  pendingTap = null;
  if (!code) return;
  const mod = modifierOf(code);
  const spec = { code, vk: e.keyCode > 0 && e.keyCode < 256 ? e.keyCode : 0 };
  for (const m of MODIFIERS) spec[m] = m !== mod && Boolean(e[m + "Key"]);
  if (bindingHotkeyId) {
    consumeKey(e);
    if (mod) {
      recordedModifier = spec;
      renderHotkeys();
    } else {
      assignHotkey(bindingHotkeyId, spec);
    }
    return;
  }
  if (!state?.call || settings.open || e.target.closest?.("input, textarea, select, [contenteditable=true]")) return;
  if (code === "Escape" && (peerMenuId || friendMenuTarget || msgMenuTarget || confirmRemove
    || document.querySelector("dialog[open]") || !$("img-lightbox")?.hidden || replyToMsg || editingMsg
    || stageFullscreenId !== null || watchedStreamIds.length)) return;
  const id = Object.keys(DEFAULT_HOTKEYS).find(key => sameShortcut(spec, hotkeys[key]));
  if (!id || (id === "ptt" && !state.voicePrefs?.ptt)) return;
  if (e.repeat) return consumeKey(e);
  if (mod && id !== "ptt") {
    // Defer a modifier tap so Ctrl+C or Ctrl+Shift+M won't also trigger Ctrl.
    pendingTap = { id, code };
    return;
  }
  consumeKey(e);
  runHotkey(id);
}

function hotkeyUp(e, code) {
  if (bindingHotkeyId && recordedModifier) {
    consumeKey(e);
    if (code === recordedModifier.code) assignHotkey(bindingHotkeyId, recordedModifier);
    return;
  }
  if (pttDown && (code === hotkeys.ptt.code || hotkeys.ptt[modifierOf(code)])) releasePtt();
  if (pendingTap?.code === code) {
    if (state?.call && !settings.open) runHotkey(pendingTap.id);
    pendingTap = null;
  }
}

// Capture before the chat composer, quick switcher and dialog shortcuts.
window.addEventListener("keydown", e => hotkeyDown(e, keyboardCode(e)), true);
window.addEventListener("keyup", e => hotkeyUp(e, keyboardCode(e)), true);
const MOUSE_CODES = { 1: "MouseMiddle", 3: "MouseBack", 4: "MouseForward" };
window.addEventListener("mousedown", e => {
  pendingTap = null;
  if (MOUSE_CODES[e.button]) hotkeyDown(e, MOUSE_CODES[e.button]);
}, true);
window.addEventListener("mouseup", e => {
  const code = MOUSE_CODES[e.button];
  if (code) {
    hotkeyUp(e, code);
    if (bindingHotkeyId || (state?.call && Object.values(hotkeys).some(h => h?.code === code))) e.preventDefault();
  }
}, true);
window.addEventListener("blur", () => {
  pendingTap = null;
  releasePtt();
  if (bindingHotkeyId) listenForHotkey(null);
});
renderHotkeys();

$("group-form").addEventListener("submit", (e) => {
  e.preventDefault();
  const name = $("group-name").value.trim();
  const members = [...$("group-member-list").querySelectorAll("input:checked")].map((i) => i.value);
  if (!name) return toast(tr("Название группы — от 1 до 32 символов."));
  if (members.length === 0) return toast(tr("Выберите хотя бы одного друга."));
  send("create_group", { name, members });
  closeDialogAnimated($("group-modal"));
});
$("group-modal").addEventListener("click", (e) => { if (e.target === $("group-modal")) closeDialogAnimated($("group-modal")); });

for (const id of [...NUMBERS, "codec"]) $(id).addEventListener("input", save);
for (const id of FLAGS) $(id).addEventListener("change", save);
language.addEventListener("change", () => {
  try { localStorage.setItem(languageKey, language.value); } catch { /* storage unavailable */ }
  applyLanguage();
  renderHotkeys();
  send("set_language", { lang: language.value });
  line("settings-feedback", "");
  if (state) render(state);
});

window.duo = {
  applyState,
  toast,
  serverInviteFailed(serverId, id) {
    if (activeServerObj(state)?.id !== serverId || !$("server-invite-modal").open) return;
    serverInvites.delete(id);
    renderServerInviteModal(state);
  },
  friendAdded(input) {
    const field = $("add-input");
    if (field.value.trim() === input) field.value = "";
  },
  pasted(code) {
    guestCode.value = code;
    guestCode.removeAttribute("aria-invalid");
    guestCode.focus();
  },
};

restore();

(() => {
  const resizer = $("panel-resizer");
  const layout = document.querySelector(".layout");
  const panel = $("friends");
  if (!resizer || !layout || !panel) return;
  const KEY = "duolink_sidebar_w";
  const MIN_W = 200;
  const MAX_W = 480;
  const clamp = (w) => {
    const dynMax = Math.max(MIN_W, Math.min(MAX_W, Math.floor(window.innerWidth * 0.48)));
    return Math.round(Math.max(MIN_W, Math.min(dynMax, w)));
  };
  const applyWidth = (w) => {
    const clamped = clamp(w);
    layout.style.setProperty("--sidebar-w", `${clamped}px`);
    return clamped;
  };
  try {
    const saved = Number(localStorage.getItem(KEY));
    if (Number.isFinite(saved) && saved >= MIN_W) applyWidth(saved);
  } catch { /* storage unavailable */ }

  let dragging = false;
  let startX = 0;
  let startW = 284;
  const panelTrackWidth = () => {
    const cs = getComputedStyle(panel);
    const mx = (parseFloat(cs.marginLeft) || 0) + (parseFloat(cs.marginRight) || 0);
    return panel.getBoundingClientRect().width + mx;
  };

  resizer.addEventListener("pointerdown", (e) => {
    if (e.button !== 0) return;
    e.preventDefault();
    dragging = true;
    startX = e.clientX;
    startW = panelTrackWidth();
    document.body.classList.add("is-resizing-sidebar");
    resizer.setPointerCapture(e.pointerId);
  });

  resizer.addEventListener("pointermove", (e) => {
    if (!dragging) return;
    applyWidth(startW + (e.clientX - startX));
  });

  const endDrag = (e) => {
    if (!dragging) return;
    dragging = false;
    document.body.classList.remove("is-resizing-sidebar");
    if (e && resizer.hasPointerCapture?.(e.pointerId)) {
      resizer.releasePointerCapture(e.pointerId);
    }
    const finalW = applyWidth(panelTrackWidth());
    try { localStorage.setItem(KEY, String(finalW)); } catch { /* ignore */ }
  };

  resizer.addEventListener("pointerup", endDrag);
  resizer.addEventListener("pointercancel", endDrag);
  resizer.addEventListener("dblclick", () => {
    layout.style.removeProperty("--sidebar-w");
    try { localStorage.removeItem(KEY); } catch { /* ignore */ }
  });
})();

send("ready");
send("set_language", { lang: language.value });
if (!window.lineupHotkeys) send("set_hotkeys", { hotkeys });
