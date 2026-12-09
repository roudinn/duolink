"use strict";

// Tactile, organic UI sound engine (marimba/kalimba plucks, Rhodes tines, damped switch taps,
// and a warm short stereo room reverb) synthesized via Web Audio API.
// Zero external files, instant response, respects state.sounds toggle.
(function () {
  let ctx = null;
  let bus = null;
  let enabled = true;
  let ringTimer = null;
  let dialTimer = null;

  function createNoiseBuffer(ac) {
    const len = Math.floor(ac.sampleRate * 0.08);
    const buf = ac.createBuffer(1, len, ac.sampleRate);
    const ch = buf.getChannelData(0);
    for (let i = 0; i < len; i++) {
      ch[i] = Math.random() * 2 - 1;
    }
    return buf;
  }

  function createRoomIR(ac) {
    // Warm 240 ms studio room impulse response with early reflections and damped tail.
    const dur = 0.24;
    const len = Math.floor(ac.sampleRate * dur);
    const buf = ac.createBuffer(2, len, ac.sampleRate);
    const sr = ac.sampleRate;
    for (let c = 0; c < 2; c++) {
      const data = buf.getChannelData(c);
      let lp = 0;
      const alpha = 0.26; // warm low-pass damping so tail has zero metallic hiss
      for (let i = 0; i < len; i++) {
        const t = i / sr;
        const env = Math.exp(-t * 15.5);
        const white = (Math.random() * 2 - 1) * env;
        lp += alpha * (white - lp);
        data[i] = lp * 0.55;
      }
      // Subtle early reflections for natural stereo width
      const er = c === 0 ? [0.007, 0.015, 0.023] : [0.009, 0.018, 0.027];
      for (let k = 0; k < er.length; k++) {
        const idx = Math.floor(er[k] * sr);
        if (idx < len) data[idx] += (0.28 - k * 0.07) * (k % 2 === 0 ? 1 : -1);
      }
    }
    return buf;
  }

  function ensureBus() {
    if (!enabled) return null;
    if (!ctx) {
      const AC = window.AudioContext || window.webkitAudioContext;
      if (!AC) return null;
      ctx = new AC();

      const comp = ctx.createDynamicsCompressor();
      comp.threshold.value = -14;
      comp.knee.value = 12;
      comp.ratio.value = 3;
      comp.attack.value = 0.003;
      comp.release.value = 0.08;

      const master = ctx.createGain();
      master.gain.value = 0.85;

      const dry = ctx.createGain();
      dry.gain.value = 1.0;

      const wetSend = ctx.createGain();
      wetSend.gain.value = 0.24;

      const convolver = ctx.createConvolver();
      convolver.buffer = createRoomIR(ctx);

      dry.connect(master);
      wetSend.connect(convolver);
      convolver.connect(master);
      master.connect(comp);
      comp.connect(ctx.destination);

      bus = {
        ac: ctx,
        dry,
        wet: wetSend,
        noise: createNoiseBuffer(ctx),
      };
    }
    if (ctx.state === "suspended") {
      ctx.resume().catch(() => {});
    }
    return bus;
  }

  function routeNode(b, node, pan, reverbAmt) {
    let out = node;
    if (typeof b.ac.createStereoPanner === "function" && pan) {
      const p = b.ac.createStereoPanner();
      p.pan.value = Math.max(-1, Math.min(1, pan));
      out.connect(p);
      out = p;
    }
    out.connect(b.dry);
    if (reverbAmt > 0) {
      const send = b.ac.createGain();
      send.gain.value = reverbAmt;
      out.connect(send);
      send.connect(b.wet);
    }
  }

  // Micro percussive noise tap for organic wood/switch transients
  function microTap(b, { start = 0, freq = 1800, q = 2.4, dur = 0.008, gain = 0.05, pan = 0 }) {
    const ac = b.ac;
    const t0 = ac.currentTime + start;
    const src = ac.createBufferSource();
    src.buffer = b.noise;

    const bp = ac.createBiquadFilter();
    bp.type = "bandpass";
    bp.frequency.setValueAtTime(freq, t0);
    bp.Q.value = q;

    const g = ac.createGain();
    g.gain.setValueAtTime(0.0001, t0);
    g.gain.linearRampToValueAtTime(gain, t0 + 0.0012);
    g.gain.exponentialRampToValueAtTime(0.0001, t0 + dur);

    src.connect(bp);
    bp.connect(g);
    routeNode(b, g, pan, 0.25);

    src.start(t0);
    src.stop(t0 + dur + 0.005);
  }

  // Warm wooden marimba / kalimba pluck with dynamic low-pass filter envelope
  function mallet(b, { freq, start = 0, dur = 0.16, gain = 0.18, bright = 4.2, pan = 0, reverb = 0.75 }) {
    const ac = b.ac;
    const t0 = ac.currentTime + start;

    const lpf = ac.createBiquadFilter();
    lpf.type = "lowpass";
    lpf.Q.value = 0.9;
    const peakCut = Math.min(6800, freq * bright);
    const endCut = Math.min(2400, freq * 1.45);
    lpf.frequency.setValueAtTime(peakCut, t0);
    lpf.frequency.exponentialRampToValueAtTime(Math.max(220, endCut), t0 + dur * 0.75);

    const out = ac.createGain();
    out.gain.setValueAtTime(1.0, t0);
    lpf.connect(out);
    routeNode(b, out, pan, reverb);

    // 1. Fundamental (warm body)
    const o1 = ac.createOscillator();
    const g1 = ac.createGain();
    o1.type = "sine";
    o1.frequency.setValueAtTime(freq, t0);
    g1.gain.setValueAtTime(0.0001, t0);
    g1.gain.linearRampToValueAtTime(gain, t0 + 0.0035);
    g1.gain.exponentialRampToValueAtTime(0.0001, t0 + dur);
    o1.connect(g1);
    g1.connect(lpf);
    o1.start(t0);
    o1.stop(t0 + dur + 0.015);

    // 2. Second harmonic (warmth, decays faster)
    const o2 = ac.createOscillator();
    const g2 = ac.createGain();
    o2.type = "sine";
    o2.frequency.setValueAtTime(freq * 2.0, t0);
    g2.gain.setValueAtTime(0.0001, t0);
    g2.gain.linearRampToValueAtTime(gain * 0.28, t0 + 0.0025);
    g2.gain.exponentialRampToValueAtTime(0.0001, t0 + dur * 0.45);
    o2.connect(g2);
    g2.connect(lpf);
    o2.start(t0);
    o2.stop(t0 + dur * 0.48 + 0.01);

    // 3. Acoustic marimba bar overtone (~3.98x, very short woody attack)
    const o3 = ac.createOscillator();
    const g3 = ac.createGain();
    o3.type = "sine";
    o3.frequency.setValueAtTime(freq * 3.98, t0);
    g3.gain.setValueAtTime(0.0001, t0);
    g3.gain.linearRampToValueAtTime(gain * 0.09, t0 + 0.0018);
    g3.gain.exponentialRampToValueAtTime(0.0001, t0 + Math.min(0.032, dur * 0.22));
    o3.connect(g3);
    g3.connect(lpf);
    o3.start(t0);
    o3.stop(t0 + Math.min(0.04, dur * 0.25) + 0.01);

    // Soft mallet strike transient
    microTap(b, {
      start,
      freq: Math.min(4200, freq * 2.6),
      q: 2.0,
      dur: 0.007,
      gain: gain * 0.18,
      pan,
    });
  }

  // Tactile damped pop/thock for mute, unmute, deafen, undeafen, PTT
  function tactile(b, { freq, start = 0, dur = 0.058, gain = 0.20, clickFreq = 1600, clickGain = 0.05, up = true, pan = 0 }) {
    const ac = b.ac;
    const t0 = ac.currentTime + start;

    const lpf = ac.createBiquadFilter();
    lpf.type = "lowpass";
    lpf.frequency.setValueAtTime(Math.min(3200, freq * 3.6), t0);
    lpf.frequency.exponentialRampToValueAtTime(Math.max(200, freq * 1.3), t0 + dur);

    const osc = ac.createOscillator();
    osc.type = "sine";
    // Subtle natural membrane pitch settle (not a cartoon slide!)
    const startFreq = up ? freq * 0.92 : freq * 1.09;
    osc.frequency.setValueAtTime(startFreq, t0);
    osc.frequency.exponentialRampToValueAtTime(freq, t0 + 0.016);

    const g = ac.createGain();
    g.gain.setValueAtTime(0.0001, t0);
    g.gain.linearRampToValueAtTime(gain, t0 + 0.0025);
    g.gain.exponentialRampToValueAtTime(0.0001, t0 + dur);

    osc.connect(lpf);
    lpf.connect(g);
    routeNode(b, g, pan, 0.32);

    osc.start(t0);
    osc.stop(t0 + dur + 0.012);

    if (clickGain > 0) {
      microTap(b, {
        start,
        freq: clickFreq,
        q: 2.6,
        dur: 0.006,
        gain: clickGain,
        pan,
      });
    }
  }

  // Warm Fender Rhodes electric piano voice (FM bell-tine attack -> warm sine sustain)
  function rhodes(b, { freq, start = 0, dur = 0.36, gain = 0.15, pan = 0, reverb = 0.95 }) {
    const ac = b.ac;
    const t0 = ac.currentTime + start;

    const carrier = ac.createOscillator();
    carrier.type = "sine";
    carrier.frequency.setValueAtTime(freq, t0);

    // Subtle bell tine modulator decaying quickly
    const mod = ac.createOscillator();
    mod.type = "sine";
    mod.frequency.setValueAtTime(freq * 2.0, t0);

    const modGain = ac.createGain();
    modGain.gain.setValueAtTime(freq * 0.42, t0);
    modGain.gain.exponentialRampToValueAtTime(0.01, t0 + Math.min(0.11, dur * 0.35));

    mod.connect(modGain);
    modGain.connect(carrier.frequency);

    const lpf = ac.createBiquadFilter();
    lpf.type = "lowpass";
    lpf.frequency.setValueAtTime(Math.min(4200, freq * 5.0), t0);
    lpf.frequency.exponentialRampToValueAtTime(Math.max(400, freq * 1.8), t0 + dur * 0.8);

    const g = ac.createGain();
    g.gain.setValueAtTime(0.0001, t0);
    g.gain.linearRampToValueAtTime(gain, t0 + 0.006);
    g.gain.exponentialRampToValueAtTime(gain * 0.35, t0 + dur * 0.38);
    g.gain.exponentialRampToValueAtTime(0.0001, t0 + dur);

    carrier.connect(lpf);
    lpf.connect(g);
    routeNode(b, g, pan, reverb);

    carrier.start(t0);
    mod.start(t0);
    carrier.stop(t0 + dur + 0.02);
    mod.stop(t0 + dur + 0.02);
  }

  function play(name) {
    const b = ensureBus();
    if (!b) return;
    switch (name) {
      case "callJoin":
        // Warm welcoming fifth + subtle octave shimmer (D4 -> A4 + D5)
        mallet(b, { freq: 293.66, start: 0.0, dur: 0.22, gain: 0.16, bright: 3.4, pan: -0.14 });
        rhodes(b, { freq: 440.0, start: 0.075, dur: 0.34, gain: 0.15, pan: 0.14 });
        mallet(b, { freq: 587.33, start: 0.082, dur: 0.26, gain: 0.075, bright: 3.8, pan: 0.22 });
        break;

      case "callLeave":
        // Calm warm descending cadence (A4 -> E4 -> soft D4)
        mallet(b, { freq: 440.0, start: 0.0, dur: 0.15, gain: 0.14, bright: 3.0, pan: 0.12 });
        mallet(b, { freq: 329.63, start: 0.07, dur: 0.16, gain: 0.13, bright: 2.6, pan: -0.08 });
        mallet(b, { freq: 293.66, start: 0.135, dur: 0.24, gain: 0.11, bright: 2.2, pan: -0.16 });
        break;

      case "peerJoin":
        // Light, airy wooden marimba double-pop (F#4 -> A4)
        mallet(b, { freq: 369.99, start: 0.0, dur: 0.11, gain: 0.11, bright: 3.5, pan: -0.12 });
        mallet(b, { freq: 440.0, start: 0.058, dur: 0.16, gain: 0.12, bright: 3.8, pan: 0.12 });
        break;

      case "peerLeave":
        // Gentle muted descending pop (A4 -> F#4)
        mallet(b, { freq: 440.0, start: 0.0, dur: 0.10, gain: 0.10, bright: 2.8, pan: 0.10 });
        mallet(b, { freq: 369.99, start: 0.06, dur: 0.15, gain: 0.10, bright: 2.4, pan: -0.10 });
        break;

      case "mute":
        // Single clean, soft low-warm muted pluck (zero buzz/rattle)
        mallet(b, { freq: 246.94, start: 0.0, dur: 0.09, gain: 0.14, bright: 2.1, reverb: 0.35 });
        break;

      case "unmute":
        // Single clean, slightly brighter warm pluck
        mallet(b, { freq: 329.63, start: 0.0, dur: 0.095, gain: 0.14, bright: 2.8, reverb: 0.40 });
        break;

      case "deafen":
        // Smooth, unhurried 2-note soft drop (D4 -> A3)
        mallet(b, { freq: 293.66, start: 0.0, dur: 0.10, gain: 0.13, bright: 2.4, reverb: 0.40 });
        mallet(b, { freq: 220.0, start: 0.085, dur: 0.13, gain: 0.14, bright: 2.0, reverb: 0.45 });
        break;

      case "undeafen":
        // Smooth, unhurried 2-note soft lift (A3 -> D4)
        mallet(b, { freq: 220.0, start: 0.0, dur: 0.095, gain: 0.13, bright: 2.3, reverb: 0.40 });
        mallet(b, { freq: 293.66, start: 0.085, dur: 0.14, gain: 0.14, bright: 3.0, reverb: 0.50 });
        break;

      case "screenStart":
        // Smooth Rhodes + kalimba 3-note bloom (D4 -> F#4 -> A4 + D5)
        mallet(b, { freq: 293.66, start: 0.0, dur: 0.16, gain: 0.12, bright: 3.4, pan: -0.22 });
        mallet(b, { freq: 369.99, start: 0.055, dur: 0.18, gain: 0.13, bright: 3.6, pan: 0.0 });
        rhodes(b, { freq: 440.0, start: 0.11, dur: 0.34, gain: 0.14, pan: 0.2 });
        mallet(b, { freq: 587.33, start: 0.118, dur: 0.24, gain: 0.07, bright: 4.0, pan: 0.26 });
        break;

      case "screenStop":
        // Soft settling cadence (A4 -> D4)
        mallet(b, { freq: 440.0, start: 0.0, dur: 0.14, gain: 0.13, bright: 3.0, pan: 0.14 });
        mallet(b, { freq: 293.66, start: 0.072, dur: 0.22, gain: 0.13, bright: 2.5, pan: -0.14 });
        break;

      case "message":
        // Cozy, low-fatigue wooden bubble double-tap (A4 grace -> D5 muted pluck)
        mallet(b, { freq: 440.0, start: 0.0, dur: 0.065, gain: 0.085, bright: 2.8, pan: -0.08, reverb: 0.55 });
        mallet(b, { freq: 587.33, start: 0.042, dur: 0.13, gain: 0.11, bright: 3.2, pan: 0.08, reverb: 0.65 });
        break;

      case "pttDown":
        // Ultra-short tactile mic key press
        tactile(b, { freq: 329.63, start: 0.0, dur: 0.022, gain: 0.10, clickFreq: 2100, clickGain: 0.04, up: true });
        break;

      case "pttUp":
        // Ultra-short soft mic key release
        tactile(b, { freq: 246.94, start: 0.0, dur: 0.020, gain: 0.085, clickFreq: 1350, clickGain: 0.03, up: false });
        break;

      default:
        break;
    }
  }

  function ringPulse() {
    const b = ensureBus();
    if (!b) return;
    // Warm, pleasant Rhodes Dmaj9 arpeggio motif (never piercing)
    rhodes(b, { freq: 146.83, start: 0.0, dur: 0.78, gain: 0.09, pan: 0.0, reverb: 0.85 });   // D3 warm pad
    rhodes(b, { freq: 293.66, start: 0.0, dur: 0.34, gain: 0.11, pan: -0.22, reverb: 0.95 }); // D4
    rhodes(b, { freq: 369.99, start: 0.13, dur: 0.34, gain: 0.11, pan: -0.06, reverb: 0.95 }); // F#4
    rhodes(b, { freq: 440.0, start: 0.26, dur: 0.38, gain: 0.12, pan: 0.10, reverb: 1.0 });    // A4
    rhodes(b, { freq: 659.25, start: 0.40, dur: 0.52, gain: 0.10, pan: 0.24, reverb: 1.0 });   // E5
    rhodes(b, { freq: 587.33, start: 0.58, dur: 0.58, gain: 0.095, pan: 0.08, reverb: 1.0 });  // D5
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
    }, 2650);
  }

  function ringStop() {
    if (ringTimer !== null) {
      clearInterval(ringTimer);
      ringTimer = null;
    }
  }

  function dialPulse() {
    const b = ensureBus();
    if (!b) return;
    // Soft, warm Discord-style outgoing ringback tone (440 Hz + 480 Hz dual tone through LPF).
    const ac = b.ac;
    const t0 = ac.currentTime;
    const dur = 0.95;

    const lpf = ac.createBiquadFilter();
    lpf.type = "lowpass";
    lpf.frequency.value = 1350;

    const g = ac.createGain();
    g.gain.setValueAtTime(0.0001, t0);
    g.gain.linearRampToValueAtTime(0.075, t0 + 0.045);
    g.gain.setValueAtTime(0.075, t0 + dur - 0.08);
    g.gain.exponentialRampToValueAtTime(0.0001, t0 + dur);

    lpf.connect(g);
    routeNode(b, g, 0, 0.35);

    for (const freq of [440.0, 480.0]) {
      const osc = ac.createOscillator();
      osc.type = "sine";
      osc.frequency.setValueAtTime(freq, t0);
      osc.connect(lpf);
      osc.start(t0);
      osc.stop(t0 + dur + 0.02);
    }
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
    }, 2800);
  }

  function dialStop() {
    if (dialTimer !== null) {
      clearInterval(dialTimer);
      dialTimer = null;
    }
  }

  function setEnabled(on) {
    enabled = Boolean(on);
    if (!enabled) {
      ringStop();
      dialStop();
    }
  }

  window.duoSounds = { play, ringStart, ringStop, dialStart, dialStop, setEnabled };
})();
