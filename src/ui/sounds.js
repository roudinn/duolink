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
  let ringActive = false;
  let dialActive = false;
  let ringTimer = null;
  let dialTimer = null;
  const ringSources = new Set();
  const dialSources = new Set();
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
    const p = fetch(`/sounds/${name}.mp3`)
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

  function stopSources(set) {
    for (const src of set) {
      src.onended = null;
      try { src.stop(); } catch {}
      try { src.disconnect(); } catch {}
    }
    set.clear();
  }

  function playBuffer(name, gainVal = 1.0) {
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

  function startLooping(name, gainVal, isActive, sources, setTimer, gapMs) {
    const ac = ensureCtx();
    if (!ac || !isActive()) return;
    const fire = (buf) => {
      if (!buf || !enabled || !isActive()) return;
      stopSources(sources);
      const src = ac.createBufferSource();
      src.buffer = buf;
      const g = ac.createGain();
      g.gain.value = gainVal;
      src.connect(g);
      g.connect(master);
      sources.add(src);
      if (buf.duration >= 3.2) {
        // Long ringtone/dial sample already contains its own cadence; loop cleanly without overlap.
        src.loop = true;
      } else {
        src.onended = () => {
          sources.delete(src);
          if (!isActive() || !enabled) return;
          setTimer(setTimeout(() => {
            setTimer(null);
            if (isActive() && enabled) {
              startLooping(name, gainVal, isActive, sources, setTimer, gapMs);
            }
          }, gapMs));
        };
      }
      src.start();
    };
    const cached = buffers.get(name);
    if (cached) fire(cached);
    else loadBuffer(name).then(fire);
  }

  function ringStart() {
    if (ringActive) return;
    ringActive = true;
    startLooping("ring", 0.95, () => ringActive, ringSources, (t) => { ringTimer = t; }, 750);
  }

  function ringStop() {
    ringActive = false;
    if (ringTimer !== null) {
      clearTimeout(ringTimer);
      ringTimer = null;
    }
    stopSources(ringSources);
  }

  function dialStart() {
    if (dialActive) return;
    dialActive = true;
    startLooping("dial", 0.90, () => dialActive, dialSources, (t) => { dialTimer = t; }, 900);
  }

  function dialStop() {
    dialActive = false;
    if (dialTimer !== null) {
      clearTimeout(dialTimer);
      dialTimer = null;
    }
    stopSources(dialSources);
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
