"use strict";

// Studio-mastered UI sound player using pre-rendered stereo WAV samples embedded in DuoLink.exe.
// Decoded once into AudioBuffers for instant zero-latency playback, respecting state.sounds.
(function () {
  const NAMES = [
    "mute", "unmute", "deafen", "undeafen",
    "callJoin", "callLeave", "peerJoin", "peerLeave",
    "screenStart", "screenStop", "message",
    "pttDown", "pttUp", "dial", "ring",
  ];

  let ctx = null;
  let master = null;
  let enabled = true;
  let ringTimer = null;
  let dialTimer = null;
  let activeRingSrc = null;
  let activeDialSrc = null;
  const buffers = new Map();
  const loading = new Map();

  function ensureCtx() {
    if (!enabled) return null;
    if (!ctx) {
      const AC = window.AudioContext || window.webkitAudioContext;
      if (!AC) return null;
      ctx = new AC();
      master = ctx.createGain();
      master.gain.value = 0.85;
      master.connect(ctx.destination);
      preloadAll();
    }
    if (ctx.state === "suspended") {
      ctx.resume().catch(() => {});
    }
    return ctx;
  }

  function loadBuffer(name) {
    if (buffers.has(name)) return Promise.resolve(buffers.get(name));
    if (loading.has(name)) return loading.get(name);
    const ac = ensureCtx();
    if (!ac) return Promise.resolve(null);
    const p = fetch(`/sounds/${name}.wav`)
      .then((r) => (r.ok ? r.arrayBuffer() : null))
      .then((ab) => (ab ? ac.decodeAudioData(ab) : null))
      .then((buf) => {
        if (buf) buffers.set(name, buf);
        loading.delete(name);
        return buf;
      })
      .catch(() => {
        loading.delete(name);
        return null;
      });
    loading.set(name, p);
    return p;
  }

  function preloadAll() {
    for (const name of NAMES) loadBuffer(name);
  }

  function playBuffer(name, gainVal = 1.0, onSrc = null) {
    const ac = ensureCtx();
    if (!ac) return;
    const fire = (buf) => {
      if (!buf || !enabled) return;
      const src = ac.createBufferSource();
      src.buffer = buf;
      if (gainVal !== 1.0) {
        const g = ac.createGain();
        g.gain.value = gainVal;
        src.connect(g);
        g.connect(master);
      } else {
        src.connect(master);
      }
      if (onSrc) onSrc(src);
      src.start();
    };
    const cached = buffers.get(name);
    if (cached) fire(cached);
    else loadBuffer(name).then(fire);
  }

  function play(name) {
    if (!NAMES.includes(name)) return;
    playBuffer(name, 1.0);
  }

  function ringPulse() {
    playBuffer("ring", 0.95, (src) => { activeRingSrc = src; });
  }

  function ringStart() {
    if (ringTimer !== null) return;
    ringPulse();
    ringTimer = setInterval(() => {
      if (!enabled) {
        ringStop();
        return;
      }
      ringPulse();
    }, 2700);
  }

  function ringStop() {
    if (ringTimer !== null) {
      clearInterval(ringTimer);
      ringTimer = null;
    }
    if (activeRingSrc) {
      try { activeRingSrc.stop(); } catch {}
      activeRingSrc = null;
    }
  }

  function dialPulse() {
    playBuffer("dial", 0.90, (src) => { activeDialSrc = src; });
  }

  function dialStart() {
    if (dialTimer !== null) return;
    dialPulse();
    dialTimer = setInterval(() => {
      if (!enabled) {
        dialStop();
        return;
      }
      dialPulse();
    }, 2600);
  }

  function dialStop() {
    if (dialTimer !== null) {
      clearInterval(dialTimer);
      dialTimer = null;
    }
    if (activeDialSrc) {
      try { activeDialSrc.stop(); } catch {}
      activeDialSrc = null;
    }
  }

  function setEnabled(on) {
    enabled = Boolean(on);
    if (!enabled) {
      ringStop();
      dialStop();
    }
  }

  // Warm up audio buffers on first user gesture so every sound fires with 0 ms latency.
  const unlock = () => {
    ensureCtx();
    window.removeEventListener("pointerdown", unlock);
    window.removeEventListener("keydown", unlock);
  };
  window.addEventListener("pointerdown", unlock, { once: true });
  window.addEventListener("keydown", unlock, { once: true });

  window.duoSounds = { play, ringStart, ringStop, dialStart, dialStop, setEnabled };
})();
