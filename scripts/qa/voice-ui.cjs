// Run from the repository root with playwright-core installed and Chrome available.
const assert = require("node:assert/strict");
const path = require("node:path");
const { chromium } = require("playwright-core");

async function test(browser) {
  const page = await browser.newPage({ viewport: { width: 1200, height: 840 } });
  page.setDefaultTimeout(4000);
  const errors = [];
  page.on("pageerror", e => errors.push(e.message));
  // Local UI assets and a fake IPC receiver. Never use a real profile or send invites.
  await page.route("**/*", route => {
    const file = new URL(route.request().url()).pathname.slice(1);
    if (!["app.js", "i18n.js", "index.html", "style.css", "sounds.js", "inter.woff2"].includes(file)) return route.abort();
    return route.fulfill({ path: path.resolve("src/ui", file) });
  });
  await page.addInitScript(() => {
    window.sent = [];
    window.ipc = { postMessage: s => sent.push(JSON.parse(s)) };
  });
  await page.goto("https://lineup.test/index.html");
  assert.deepEqual(errors, []);
  await page.evaluate(() => {
    const pane = { phase: "idle", message: "", players: [], facts: [], code: "" };
    const people = [{ id: "p1", name: "Aria", volume: 0.7 }, { id: "p2", name: "Sam" }];
    const channel = { kind: "voice", id: "v", chatId: "srv:s:v", name: "Голосовой",
      startedAt: Math.floor(Date.now()/1000) - 4686, occupants: people };
    window.sample = {
      me: { id: "self", name: "Tester", tag: "1000", chosen: true },
      host: pane, guest: pane, setup: pane, hostFor: [], invitations: [], version: "2.0.4",
      friends: ["Alba", "Bea", "Cal"].map(name => ({ name, tag: "1234", id: name, status: "friend", chatId: "dm:" + name })),
      groups: [], messages: [], update: { state: "current" }, sounds: false, discord: null,
      activeServer: "s", activeChat: channel.chatId,
      servers: [{ id: "s", name: "Test", isOwner: true, inviteCode: "lineup://server/test",
        members: [], channels: [channel], voiceActive: true, voiceCount: 2 }],
      call: { chatId: channel.chatId, title: channel.name, participants: people, hasCamera: true },
      voicePrefs: { ptt: true, noiseMode: "strong" },
    };
    window.refresh = () => window.duo.applyState(structuredClone(sample));
    refresh();
  });
  const click = selector => page.locator(selector).click();
  const events = () => page.evaluate(() => sent.splice(0));
  const key = id => '.hotkey-btn[data-id="' + id + '"]';
  const label = id => page.locator(key(id)).innerText();
  const press = combo => page.keyboard.press(combo);
  const bind = async (id, combo) => { await click(key(id)); await press(combo); };
  const openKeys = async () => {
    await page.evaluate(() => document.querySelector('[data-action="settings"]').click());
    await click("#settings-tab-hotkeys");
  };
  const closeKeys = () => page.evaluate(() => document.getElementById("settings").close());
  const redraw = () => page.evaluate(() => {
    for (let i = 0; i < 32; i++) {
      const occupants = sample.servers[0].channels[0].occupants;
      occupants[0].speaking = i % 2 === 0;
      occupants[1].speaking = !occupants[0].speaking;
      refresh();
    }
  });
  await page.evaluate(() => document.fonts.ready);
  const timer = page.locator(".voice-ch-timer");
  const before = await timer.boundingBox();
  const x = before.x;
  const row = await page.locator(".channel-row.is-voice").boundingBox();
  assert.ok(Math.abs(row.x + row.width - x - before.width - 8) < 1, "timer sits at right padding");
  await page.locator(".channel-row.is-voice").hover();
  await page.evaluate(() => {
    window.rowBefore = document.querySelector(".channel-row.is-voice");
    window.personBefore = document.querySelector(".voice-occ");
  });
  await redraw();
  assert.ok(await page.evaluate(() => rowBefore.isConnected && personBefore.isConnected));
  assert.equal(await page.locator(".voice-occ.speaking").getAttribute("data-peer-id"), "p2");
  assert.equal((await timer.boundingBox()).x, x);
  const card = page.locator('.call-card[data-peer-id="p1"]');
  assert.equal(await card.locator(".call-card-caption").innerText(), "Aria");
  await card.click({ button: "right" });
  assert.equal(await page.locator("#peer-menu-vol-val").innerText(), "70%");
  await press("Escape");
  await click("#server-invite-btn");
  const invite = page.locator('[data-action="invite_to_server"][data-id="Alba"]');
  await invite.hover();
  await page.mouse.down();
  await redraw();
  await page.mouse.up();
  assert.equal((await events()).filter(a => a.action === "invite_to_server").length, 1);
  assert.ok(await invite.isDisabled());
  await page.evaluate(() => window.duo.serverInviteFailed("s", "Alba"));
  assert.ok(await invite.isEnabled());
  await invite.click();
  await page.evaluate(() => {
    sample.servers[0].members.push({ id: "Alba" });
    refresh();
  });
  assert.equal(await invite.innerText(), "Приглашён");
  assert.ok(await invite.isDisabled());
  await page.evaluate(() => {
    sample.activeServer = null;
    refresh();
  });
  assert.equal(await page.locator("#server-invite-modal").isVisible(), false);
  await page.evaluate(() => {
    sample.activeServer = "s";
    refresh();
  });
  await click("#server-settings-btn");
  await page.fill("#server-rename-input", "Draft name");
  await page.locator("#server-rename-input").blur();
  await redraw();
  assert.equal(await page.inputValue("#server-rename-input"), "Draft name");
  await page.evaluate(() => document.getElementById("server-settings-modal").close());
  console.log("OK: stable voice row, timer, invite through refresh, retry and acknowledgement");
  // A full file must cross the IPC boundary intact for all three entry points.
  const png = require("node:fs").readFileSync("docs/preview.png");
  const encoded = png.toString("base64");
  await page.route("**/att/fixture.png", r => r.fulfill({ contentType: "image/png", body: png }));
  await page.setViewportSize({ width: 760, height: 520 });
  await page.evaluate(() => {
    sample.activeChat = "dm:Alba";
    sample.activeServer = null;
    sample.messages = [{ id: "m", sender: "Alba", senderName: "Alba", ts: 1,
      kind: "image", body: "Фото 1.png", meta: "fixture.png" }];
    refresh();
  });
  await events();
  await page.locator("#chat-file").setInputFiles({ name: "Фото 1.png", mimeType: "image/png", buffer: png });
  await page.evaluate(b64 => {
    const file = new File([Uint8Array.from(atob(b64), c => c.charCodeAt(0))], "Фото 1.png", { type: "image/png" });
    const data = new DataTransfer();
    data.items.add(file);
    document.dispatchEvent(new ClipboardEvent("paste", { clipboardData: data, cancelable: true }));
    document.getElementById("chat").dispatchEvent(new DragEvent("drop", { dataTransfer: data, cancelable: true }));
  }, encoded);
  await page.waitForFunction(() => sent.filter(a => a.action === "send_file").length === 3);
  for (const msg of (await events()).filter(a => a.action === "send_file")) {
    assert.equal(msg.chat_id, "dm:Alba");
    assert.equal(msg.name, "Фото 1.png");
    assert.ok(msg.data_b64 === encoded, "attachment bytes changed");
  }
  await click("#chat-messages .msg-img");
  await page.waitForFunction(() => document.getElementById("lightbox-dimensions").textContent === "1200 × 650");
  await click("#lightbox-scale");
  const original = page.locator("#lightbox-img");
  const rect = await original.boundingBox();
  assert.equal(rect.width, 1200);
  assert.equal(rect.height, 650);
  const position = () => page.locator("#lightbox-viewport").evaluate(el => el.scrollLeft);
  const prior = await position();
  await page.mouse.move(400, 200);
  await page.mouse.down();
  await page.mouse.move(315, 180, { steps: 4 });
  await page.mouse.up();
  assert.ok((await position()) > prior + 75);
  await click("#lightbox-save");
  assert.deepEqual((await events()).find(a => a.action === "save_image"),
    { action: "save_image", file: "fixture.png", name: "Фото 1.png" });
  await click("#lightbox-scale");
  assert.ok((await original.boundingBox()).width < 760);
  await click("#lightbox-open-file");
  assert.equal((await events()).find(a => a.action === "open_attachment").file, "fixture.png");
  await press("Escape");
  await page.locator("#img-lightbox").waitFor({ state: "hidden" });
  await page.setViewportSize({ width: 1200, height: 840 });
  await page.evaluate(() => {
    sample.activeChat = "srv:s:v";
    sample.activeServer = "s";
    sample.messages = [];
    refresh();
  });
  console.log("OK: PNG upload, paste and drop, original size, panning, save and open");

  // Deliver an actual H.264 keyframe without capturing the user's desktop.
  const playback = await page.evaluate(async () => {
    const sid = "0000000000000001";
    const originalSocket = window.WebSocket;
    const originalDecoder = window.VideoDecoder;
    const sockets = [], modes = [];
    let failDecoder;
    const source = document.createElement("canvas");
    source.width = 320;
    source.height = 180;
    const ctx = source.getContext("2d");
    ctx.fillStyle = "#ff0000";
    ctx.fillRect(0, 0, 320, 180);
    const packet = await new Promise((resolve, reject) => {
      const encoder = new VideoEncoder({
        output(chunk) {
          const data = new Uint8Array(25 + chunk.byteLength);
          const dv = new DataView(data.buffer);
          data[0] = 1;
          dv.setBigUint64(1, 1n);
          dv.setUint16(21, 320);
          dv.setUint16(23, 180);
          chunk.copyTo(data.subarray(25));
          resolve(data.buffer);
        },
        error: reject,
      });
      encoder.configure({ codec: "avc1.42001e", width: 320, height: 180,
        hardwareAcceleration: "prefer-software", avc: { format: "annexb" } });
      const frame = new VideoFrame(source, { timestamp: 0 });
      encoder.encode(frame, { keyFrame: true });
      frame.close();
      encoder.flush().then(() => encoder.close(), reject);
    });
    window.WebSocket = class {
      static CLOSING = 2;
      constructor() { this.readyState = 1; sockets.push(this); }
      close() { this.readyState = 3; this.onclose?.(); }
    };
    window.VideoDecoder = class extends originalDecoder {
      constructor(init) { super(init); failDecoder = init.error; }
      configure(config) { modes.push(config.hardwareAcceleration); super.configure(config); }
    };
    const painted = async canvas => {
      for (let i = 0; i < 120; i++) {
        if (canvas.getContext("2d").getImageData(5, 5, 1, 1).data[0] > 220) return;
        await new Promise(requestAnimationFrame);
      }
      throw Error("No decoded frame in " + modes.join(", "));
    };
    try {
      sample.call.streams = [{ id: "p1", streamId: sid, name: "Aria", width: 320, height: 180, fps: 30 }];
      sample.call.screenUrl = "ws://127.0.0.1:1111";
      refresh();
      const preview = document.querySelector(".stream-preview-card canvas");
      sockets[0].onmessage({ data: packet });
      await painted(preview);
      document.querySelector(".stream-watch-btn").click();
      const tile = document.querySelector("#screen-grid canvas");
      const preserved = tile === preview && tile.getContext("2d").getImageData(5, 5, 1, 1).data[0] > 220;
      failDecoder(new Error("GPU reset"));
      const requested = sent.some(e => e.action === "call_request_keyframe" && e.stream_id === sid);
      tile.getContext("2d").clearRect(0, 0, 320, 180);
      sockets[0].onmessage({ data: packet });
      await painted(tile);
      sockets[0].close();
      checkScreenPlayback();
      tile.getContext("2d").clearRect(0, 0, 320, 180);
      sockets[1].onmessage({ data: packet });
      await painted(tile);
      sample.call.screenUrl = "ws://127.0.0.1:2222";
      refresh();
      sockets[2].onmessage({ data: packet });
      await painted(document.querySelector("#screen-grid canvas"));
      return { preserved, requested, modes };
    } finally {
      sample.call.streams = [];
      sample.call.screenUrl = null;
      refresh();
      window.WebSocket = originalSocket;
      window.VideoDecoder = originalDecoder;
    }
  });
  assert.ok(playback.preserved && playback.requested);
  assert.deepEqual(playback.modes.slice(0, 2), ["prefer-hardware", "prefer-software"]);
  assert.deepEqual(errors, []);
  console.log("OK: H.264 preview, watch, decoder fallback, socket recovery and URL change");

  await page.evaluate(() => {
    sample.shareSources = ["Game", "Window"].map((title, i) => ({
      title, kind: "window", app: title, id: "window:" + (i + 1), width: 1920, height: 1080,
    }));
    refresh();
  });
  await click("#call-screen");
  assert.ok(await page.locator("#picker-cursor").isChecked());
  await click("#picker-cursor");
  await page.locator(".picker-card").last().hover();
  await page.mouse.down();
  await page.evaluate(() => { sample.shareSources[1].thumb = "updated"; refresh(); });
  await page.mouse.up();
  await redraw();
  assert.ok(!(await page.locator("#picker-cursor").isChecked()));
  await events();
  await click("#picker-start");
  const share = (await events()).find(e => e.action === "call_start_screen");
  assert.equal(share.source_id, "window:2");
  assert.equal(share.show_cursor, false);
  assert.equal(share.audio, true);
  await page.locator("#screen-picker").waitFor({ state: "hidden" });
  await page.evaluate(() => { sample.showCursor = false; refresh(); });
  await click("#call-screen");
  assert.ok(!(await page.locator("#picker-cursor").isChecked()));
  await page.evaluate(() => {
    sample.shareSources = Array.from({ length: 10 }, (_, i) => ({
      title: "Game " + i, app: "Engine", kind: "window", id: "window:" + i, width: 1920, height: 1080,
    }));
    refresh();
  });
  for (const [width, height] of [[420, 520], [880, 580], [1200, 840]]) {
    await page.setViewportSize({ width, height });
    assert.ok(await page.evaluate(() => {
      const dlg = document.querySelector("#screen-picker .sheet");
      const list = document.getElementById("picker-list");
      return dlg.scrollHeight <= dlg.clientHeight + 1 && list.scrollHeight > list.clientHeight
        && document.getElementById("picker-start").getBoundingClientRect().bottom <= innerHeight;
    }), "Picker controls at " + width + "x" + height);
  }
  await page.evaluate(() => document.getElementById("screen-picker").close());
  console.log("OK: cursor preference, audio and game selection through thumbnail updates");
  await openKeys();
  assert.equal(await page.locator(".hotkey-btn").count(), 11);
  await bind("mute", "ControlLeft");
  assert.equal(await label("mute"), "L Ctrl");
  await bind("ptt", "ShiftRight");
  assert.equal(await label("ptt"), "R Shift");
  await bind("deafen", "Control+Shift+KeyD");
  assert.equal(await label("deafen"), "Ctrl+Shift+D");
  await bind("leave", "ControlLeft");
  assert.equal(await label("leave"), "Ctrl+Shift+E");
  assert.ok(await page.locator("#settings-feedback.error").isVisible());
  await click("#hotkeys-advanced summary");
  for (const [id, code] of Object.entries({
    mic_off: "Backspace", mic_on: "Delete", sound_off: "F8", sound_on: "F9", camera: "Escape", stop_share: "AltRight",
  })) await bind(id, code);
  assert.equal(await label("camera"), "Escape");
  assert.ok(await page.locator("#settings").isVisible());
  await closeKeys();
  await events();
  await press("Control+KeyC");
  await press("Control+Shift+KeyD");
  await press("ControlLeft");
  await press("ShiftRight");
  for (const code of ["Backspace", "Delete", "F8", "F9", "Escape", "AltRight"]) await press(code);
  assert.deepEqual(await events(), [
    { action: "call_toggle_deafen" }, { action: "call_toggle_mute" },
    { action: "call_set_ptt", pressed: true }, { action: "call_set_ptt", pressed: false },
    { action: "call_set_mute", muted: true }, { action: "call_set_mute", muted: false },
    { action: "call_set_deafen", deafened: true }, { action: "call_set_deafen", deafened: false },
    { action: "call_toggle_camera" }, { action: "call_stop_screen" },
  ]);
  console.log("OK: modifier taps, chords, conflicts, PTT and all six new call actions");
  await openKeys();
  await click(key("ptt"));
  await page.locator(key("ptt")).click({ button: "middle" });
  assert.equal(await label("ptt"), "Mouse 3");
  await closeKeys();
  await events();
  await page.mouse.down({ button: "middle" });
  await page.evaluate(() => window.dispatchEvent(new Event("blur")));
  await page.mouse.up({ button: "middle" });
  assert.deepEqual(await events(), [{ action: "call_set_ptt", pressed: true }, { action: "call_set_ptt", pressed: false }]);
  await card.click({ button: "right" });
  await press("Escape");
  await page.locator("#peer-menu").waitFor({ state: "hidden" });
  assert.deepEqual(await events(), []);
  await openKeys();
  await bind("ptt", "Control+KeyV");
  assert.equal(await label("ptt"), "Ctrl+V");
  await closeKeys();
  await events();
  await press("KeyV");
  await press("Control+KeyV");
  assert.deepEqual(await events(), [{ action: "call_set_ptt", pressed: true }, { action: "call_set_ptt", pressed: false }]);
  await openKeys();
  await click('[data-action="clear_hotkey"][data-id="ptt"]');
  await closeKeys();
  await events();
  await press("KeyV");
  assert.deepEqual(await events(), []);
  await page.reload();
  await openKeys();
  assert.equal(await label("ptt"), "Не назначено");
  assert.equal(await label("mute"), "L Ctrl");
  await page.evaluate(() => {
    const lang = document.getElementById("language");
    lang.value = "en";
    lang.dispatchEvent(new Event("change"));
  });
  assert.equal(await label("ptt"), "Unbound");
  assert.match(await page.locator(key("mic_off")).getAttribute("aria-label"), /Mute microphone/);
  await click('[data-action="reset_hotkeys"]');
  assert.equal(await label("ptt"), "V");
  assert.equal(await label("mute"), "Ctrl+Shift+M");
  await page.setViewportSize({ width: 420, height: 520 });
  assert.ok(await page.evaluate(() => [...document.querySelectorAll(".hotkey-list .row")].every(row => row.scrollWidth <= row.clientWidth)));
  assert.deepEqual(errors, []);
  console.log("OK: PTT chords, clearing, reload, reset, minimum window width");

  // A 2.0.1 profile, with an older binding still in the WebView cache.
  await page.addInitScript(() => {
    window.lineupHotkeys = {
      mute: { code: "BracketRight", ctrl: false, alt: false, shift: false },
      ptt: { code: "", ctrl: false, alt: false, shift: false },
    };
  });
  await page.reload();
  await openKeys();
  await click("#hotkeys-advanced summary");
  await page.locator(key("camera")).waitFor({ state: "visible" });
  assert.equal(await label("mute"), "]");
  assert.equal(await label("ptt"), "Unbound");
  assert.equal(await label("camera"), "Unbound");
  assert.equal(await label("deafen"), "Ctrl+Shift+D");
  assert.ok(!(await events()).some(e => e.action === "set_hotkeys"));
  await click(key("camera"));
  await page.evaluate(() => {
    window.dispatchEvent(new KeyboardEvent("keydown", { code: "Unidentified", keyCode: 182 }));
  });
  assert.equal(await label("camera"), "VK 182");
  assert.equal((await events()).find(e => e.action === "set_hotkeys").hotkeys.camera.vk, 182);
  assert.deepEqual(errors, []);
  console.log("OK: 2.0.1 native profile migration, international labels and extra virtual keys");
}

(async () => {
  const browser = await chromium.launch({ channel: "chrome", headless: true });
  try { await test(browser); } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
