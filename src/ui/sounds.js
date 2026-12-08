"use strict";

// Crisp, low-fatigue Discord-style UI sound effects synthesized via Web Audio API.
// Zero external files, instant response, respects state.sounds toggle.
(function () {
  let ctx = null;
  let enabled = true;
  let ringTimer = null;

  function ensureCtx() {
    if (!enabled) return null;
    if (!ctx) {
      const AC = window.AudioContext || window.webkitAudioContext;
      if (!AC) return null;
      ctx = new AC();
    }
    if (ctx.state === "suspended") {
      ctx.resume().catch(() => {});
    }
    return ctx;
  }

  function tone(ac, { freq, toFreq, start = 0, dur = 0.09, type = "sine", gain = 0.14 }) {
    const t0 = ac.currentTime + start;
    const osc = ac.createOscillator();
    const g = ac.createGain();
    const filter = ac.createBiquadFilter();
    filter.type = "lowpass";
    filter.frequency.value = 3400;

    osc.type = type;
    osc.frequency.setValueAtTime(freq, t0);
    if (toFreq && toFreq !== freq) {
      osc.frequency.exponentialRampToValueAtTime(toFreq, t0 + dur);
    }

    g.gain.setValueAtTime(0.0001, t0);
    g.gain.linearRampToValueAtTime(gain, t0 + Math.min(0.012, dur * 0.25));
    g.gain.exponentialRampToValueAtTime(0.0001, t0 + dur);

    osc.connect(filter);
    filter.connect(g);
    g.connect(ac.destination);
    osc.start(t0);
    osc.stop(t0 + dur + 0.015);
  }

  function play(name) {
    const ac = ensureCtx();
    if (!ac) return;
    switch (name) {
      case "callJoin":
        tone(ac, { freq: 523.25, start: 0.0, dur: 0.10, type: "triangle", gain: 0.16 });
        tone(ac, { freq: 783.99, start: 0.085, dur: 0.16, type: "triangle", gain: 0.16 });
        break;
      case "callLeave":
        tone(ac, { freq: 659.25, start: 0.0, dur: 0.09, type: "triangle", gain: 0.15 });
        tone(ac, { freq: 440.0, start: 0.08, dur: 0.15, type: "triangle", gain: 0.14 });
        break;
      case "peerJoin":
        tone(ac, { freq: 587.33, start: 0.0, dur: 0.075, type: "sine", gain: 0.12 });
        tone(ac, { freq: 880.0, start: 0.065, dur: 0.11, type: "sine", gain: 0.12 });
        break;
      case "peerLeave":
        tone(ac, { freq: 523.25, start: 0.0, dur: 0.075, type: "sine", gain: 0.11 });
        tone(ac, { freq: 392.0, start: 0.065, dur: 0.11, type: "sine", gain: 0.11 });
        break;
      case "mute":
        tone(ac, { freq: 340, toFreq: 190, start: 0.0, dur: 0.075, type: "triangle", gain: 0.15 });
        break;
      case "unmute":
        tone(ac, { freq: 240, toFreq: 460, start: 0.0, dur: 0.08, type: "triangle", gain: 0.15 });
        break;
      case "deafen":
        tone(ac, { freq: 320, toFreq: 210, start: 0.0, dur: 0.065, type: "triangle", gain: 0.14 });
        tone(ac, { freq: 210, toFreq: 135, start: 0.06, dur: 0.085, type: "triangle", gain: 0.14 });
        break;
      case "undeafen":
        tone(ac, { freq: 240, toFreq: 370, start: 0.0, dur: 0.065, type: "triangle", gain: 0.14 });
        tone(ac, { freq: 370, toFreq: 560, start: 0.06, dur: 0.09, type: "triangle", gain: 0.14 });
        break;
      case "screenStart":
        tone(ac, { freq: 587.33, start: 0.0, dur: 0.08, type: "sine", gain: 0.13 });
        tone(ac, { freq: 739.99, start: 0.065, dur: 0.08, type: "sine", gain: 0.13 });
        tone(ac, { freq: 880.0, start: 0.13, dur: 0.16, type: "sine", gain: 0.14 });
        break;
      case "screenStop":
        tone(ac, { freq: 739.99, start: 0.0, dur: 0.08, type: "sine", gain: 0.13 });
        tone(ac, { freq: 493.88, start: 0.07, dur: 0.14, type: "sine", gain: 0.13 });
        break;
      case "message":
        tone(ac, { freq: 660, toFreq: 880, start: 0.0, dur: 0.075, type: "sine", gain: 0.10 });
        break;
      case "pttDown":
        tone(ac, { freq: 520, toFreq: 640, start: 0.0, dur: 0.032, type: "sine", gain: 0.08 });
        break;
      case "pttUp":
        tone(ac, { freq: 420, toFreq: 310, start: 0.0, dur: 0.032, type: "sine", gain: 0.08 });
        break;
      default:
        break;
    }
  }

  function ringPulse() {
    const ac = ensureCtx();
    if (!ac) return;
    // Soft harmonic 4-note ring motif
    tone(ac, { freq: 587.33, start: 0.0, dur: 0.16, type: "sine", gain: 0.13 });
    tone(ac, { freq: 739.99, start: 0.14, dur: 0.16, type: "sine", gain: 0.13 });
    tone(ac, { freq: 880.0, start: 0.28, dur: 0.22, type: "sine", gain: 0.14 });
    tone(ac, { freq: 739.99, start: 0.48, dur: 0.26, type: "sine", gain: 0.11 });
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
    }, 2200);
  }

  function ringStop() {
    if (ringTimer !== null) {
      clearInterval(ringTimer);
      ringTimer = null;
    }
  }

  function setEnabled(on) {
    enabled = Boolean(on);
    if (!enabled) ringStop();
  }

  window.duoSounds = { play, ringStart, ringStop, setEnabled };
})();
