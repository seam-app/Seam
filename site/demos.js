/* Seam website: animated product demos. Plain JS, no dependencies, no network.
 *
 * Usage: <div class="demo" data-demo="cursor|clipboard|audio|join|arrange" aria-hidden="true"></div>
 * The page sets the size of each container. On DOMContentLoaded every [data-demo] gets its scene, scaled to fit
 * (contain) and centred; a scene may name a view box, the part that holds its content, to fit instead of its whole
 * area. Scenes loop seamlessly, pause off-screen and in hidden tabs, and show one static frame under
 * prefers-reduced-motion. window.SeamDemos.mountAll(root?) mounts containers added later.
 *
 * Each scene is drawn at a fixed logical size and animated with one Web Animations timeline: every animation has the
 * scene's full duration, so they all loop in sync and pause or seek together. Ambient motion (waveform, equaliser,
 * speaker pulse) is plain CSS and is paused with a class.
 */
(() => {
  'use strict';
  if (window.SeamDemos) return;

  const EASE = 'cubic-bezier(.45,0,.25,1)';
  const EASE_IN = 'cubic-bezier(.5,0,.9,.5)';
  const EASE_OUT = 'cubic-bezier(.1,.5,.35,1)';
  const SNAP = 'cubic-bezier(.2,1.5,.45,1)';
  const LINEAR = 'linear';

  /* ------------------------------------------------------------------ glyphs (same drawings as the app) */
  const svg = (w, h, vb, body, attrs = '') =>
    `<svg width="${w}" height="${h}" viewBox="${vb}" aria-hidden="true" focusable="false" ${attrs}>${body}</svg>`;
  const STROKE = 'fill="none" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round"';
  const ICON = {
    win: s => svg(s, s, '0 0 16 16', '<rect x="1.5" y="1.5" width="6" height="6" rx=".6"/><rect x="8.5" y="1.5" width="6" height="6" rx=".6"/><rect x="1.5" y="8.5" width="6" height="6" rx=".6"/><rect x="8.5" y="8.5" width="6" height="6" rx=".6"/>', 'fill="currentColor"'),
    mac: s => svg(s, s, '0 0 16 16', '<path d="M6 4v8M10 4v8M4 6h8M4 10h8M6 4A2 2 0 1 0 4 6M10 4A2 2 0 1 1 12 6M4 10A2 2 0 1 0 6 12M12 10A2 2 0 1 1 10 12"/>', STROKE + ' stroke-width="1.3"'),
    ptr: s => svg(s * 14 / 18, s, '0 0 14 18', '<path d="M1 1v14l3.6-3.4 2.4 5.4 2.2-1-2.4-5.3H12z" fill="currentColor" stroke="#000" stroke-width="1" stroke-linejoin="round"/>'),
    kbd: s => svg(s, s, '0 0 16 16', '<rect x="1.5" y="4" width="13" height="8.5" rx="1.6"/><path d="M4.2 6.8h.1M6.7 6.8h.1M9.2 6.8h.1M11.7 6.8h.1M5.2 9.8h5.6"/>', STROKE + ' stroke-width="1.2"'),
    spk: s => svg(s, s, '0 0 12 12', '<path d="M1.5 4.4h2L6.3 2v8L3.5 7.6h-2z"/><path class="demo-waves" d="M8.2 4.3a2.4 2.4 0 010 3.4M9.8 2.8a4.6 4.6 0 010 6.4"/>', STROKE + ' stroke-width="1.1"'),
    check: s => svg(s, s, '0 0 14 14', '<path d="M2.5 7.4l3 3 6-6.4"/>', STROKE + ' stroke-width="1.4"'),
    text: s => svg(s, s, '0 0 14 14', '<path d="M2.5 3.5h9M2.5 7h9M2.5 10.5h5.5"/>', STROKE + ' stroke-width="1.2"'),
    file: s => svg(s * 16 / 20, s, '0 0 16 20', '<path d="M2.5 1.5h7l4 4v13h-11z"/><path d="M9.5 1.5v4h4M5 10h6M5 13h6M5 16h3.5"/>', STROKE + ' stroke-width="1.1"'),
    fileSm: s => svg(s, s, '0 0 14 14', '<path d="M3 1.5h5l3 3v8H3z"/><path d="M8 1.5v3h3"/>', STROKE + ' stroke-width="1.2"'),
    logo: s => svg(s, s, '0 0 18 18', '<rect x="1.5" y="3.5" width="6.5" height="11" rx="1.5"/><rect x="10" y="3.5" width="6.5" height="11" rx="1.5"/>', 'fill="none" stroke="currentColor" stroke-width="1.4"'),
    play: s => svg(s, s, '0 0 12 12', '<path d="M4 2.6v6.8L9.4 6z" fill="currentColor"/>'),
    pause: s => svg(s, s, '0 0 12 12', '<path d="M3.8 2.8v6.4M8.2 2.8v6.4"/>', STROKE + ' stroke-width="1.6"'),
    winctl: s => svg(s * 3.4, s, '0 0 34 10', '<path d="M1 5.5h6M13.5 2h6v6h-6zM27 2l6 6M33 2l-6 6"/>', STROKE + ' stroke-width="1"'),
    /* computer markers, as in the app: circle, square, triangle */
    m0: s => svg(s, s, '0 0 8 8', '<circle cx="4" cy="4" r="3.5"/>', 'fill="currentColor"'),
    m1: s => svg(s, s, '0 0 8 8', '<rect x=".8" y=".8" width="6.4" height="6.4" rx=".6"/>', 'fill="currentColor"'),
    m2: s => svg(s, s, '0 0 8 8', '<path d="M4 .6l3.6 6.6H.4z"/>', 'fill="currentColor"'),
    bars: s => svg(s * 1.2, s, '0 0 12 10', '<rect x="0" y="6" width="2.66" height="4" rx=".5"/><rect x="4.66" y="3" width="2.66" height="7" rx=".5"/><rect x="9.33" y="0" width="2.66" height="10" rx=".5"/>', 'fill="currentColor"'),
  };

  /* ------------------------------------------------------------------ DOM helpers */
  const box = (left, top, width, height) => ({ left, top, width, height });
  function el(parent, cls, css, html) {
    const n = document.createElement('div');
    if (cls) n.className = cls.split(' ').map(c => 'demo-' + c).join(' ');
    if (css) for (const k in css) n.style[k] = typeof css[k] === 'number' ? css[k] + 'px' : css[k];
    if (html != null) n.innerHTML = html;
    if (parent) parent.appendChild(n);
    return n;
  }
  const bars = (parent, x, y, widths, gap, h) => widths.forEach((w, i) => el(parent, 'bar', box(x, y + i * gap, w, h)));
  const T = (x, y, s = 1) => `translate(${x}px,${y}px) scale(${s})`;

  /* ------------------------------------------------------------------ timeline */
  class Timeline {
    constructor(dur) { this.dur = dur; this.anims = []; }
    /* frames: [[ms, keyframe props, easing of the segment that starts here], ...] in time order */
    add(node, frames) {
      const d = this.dur, kf = [];
      if (frames[0][0] > 0) kf.push(Object.assign({ offset: 0 }, frames[0][1]));
      for (const [t, p, e] of frames) kf.push(Object.assign({ offset: Math.min(1, t / d), easing: e || EASE }, p));
      if (frames[frames.length - 1][0] < d) kf.push(Object.assign({ offset: 1 }, frames[frames.length - 1][1]));
      const a = node.animate(kf, { duration: d, iterations: Infinity, fill: 'both' });
      a.pause();
      this.anims.push(a);
      return a;
    }
    /* opacity: hi inside each [from, to) span, lo outside; fadeIn/fadeOut in ms */
    show(node, spans, fadeIn = 160, fadeOut = fadeIn, lo = 0, hi = 1) {
      const fr = [];
      for (const [a, b] of spans) {
        if (a <= 0) fr.push([0, { opacity: hi }]);
        else fr.push([a, { opacity: lo }], [a + fadeIn, { opacity: hi }]);
        if (b >= this.dur) fr.push([this.dur, { opacity: hi }]);
        else fr.push([b, { opacity: hi }], [Math.min(b + fadeOut, this.dur), { opacity: lo }]);
      }
      return this.add(node, fr);
    }
    /* transform path: [[ms, x, y, scale?, easing?], ...] */
    move(node, pts) {
      return this.add(node, pts.map(([t, x, y, s, e]) => [t, { transform: T(x, y, s == null ? 1 : s) }, e]));
    }
  }

  /* the shared cursor: pts [[ms, x, y, easing?], ...]; clicks: ms (a click) or [down, up] (press and hold) */
  function pointer(tl, parent, size, pts, clicks) {
    const p = el(parent, 'ptr');
    const inner = el(p, 'ptr-i', null, ICON.ptr(size));
    tl.move(p, pts.map(([t, x, y, e]) => [t, x, y, 1, e]));
    const fr = [[0, 1]];
    for (const c of clicks) {
      const [down, up] = Array.isArray(c) ? c : [c, c + 70];
      fr.push([down, 1, LINEAR], [down + 70, 0.84], [up, 0.84, LINEAR], [up + 120, 1]);
    }
    tl.add(inner, fr.map(([t, k, e]) => [t, { transform: `scale(${k})` }, e]));
    return p;
  }

  /* a caret that is solid for the first half of each period: [from, to) spans at the caret's blink rate */
  const BLINK = 1060;
  const blink = (a, b) => {
    const spans = [];
    for (let t = a; t < b; t += BLINK) spans.push([t, Math.min(t + BLINK / 2, b)]);
    return spans;
  };

  /* text typed one character at a time, with a caret after the last typed character. The caret is solid while
     typing and blinks while idle; the blink is part of the timeline, so it stays in step with the typing. */
  function typed(tl, parent, text, x, y, o) {
    const line = el(parent, 'typed' + (o.cls ? ' ' + o.cls : ''), { left: x, top: y });
    const lead = document.createElement('span');
    lead.className = 'demo-ch demo-lead';
    lead.innerHTML = '<i class="demo-caret"></i>';
    line.append(lead);
    tl.show(lead.firstChild, blink(o.caretOn, o.t0), 1, 1);
    const n = text.length;
    [...text].forEach((c, i) => {
      const t = o.t0 + i * o.step;
      const ch = document.createElement('span');
      ch.className = 'demo-ch';
      ch.textContent = c === ' ' ? ' ' : c;
      const caret = document.createElement('i');
      caret.className = 'demo-caret';
      ch.append(caret);
      line.append(ch);
      tl.show(ch, [[t, o.hideAt]], 1, 300);
      tl.show(caret, i < n - 1 ? [[t, t + o.step]] : blink(t, o.caretOff), 1, 1);
    });
    return line;
  }

  /* a computer: screen with OS chrome, stand or laptop base, and a name chip below */
  function device(stage, o) {
    const { x, y, w, h } = o;
    const scr = el(stage, 'screen os-' + o.os + (o.laptop ? ' laptop' : ''), box(x, y, w, h));
    if (o.os === 'win') {
      const th = Math.max(8, Math.round(h * 0.075));
      el(scr, 'taskbar', { height: th, fontSize: th }, `<span>${ICON.win(Math.round(th * 0.55))}</span><span></span><span></span><span></span>`);
    } else {
      const mh = Math.max(6, Math.round(h * 0.06));
      el(scr, 'menubar', { height: mh, fontSize: mh }, '<span></span><span></span><span></span><span></span><b></b><b></b>');
      const dh = Math.max(8, Math.round(h * 0.085));
      el(scr, 'dock', { height: dh, fontSize: dh }, '<span></span>'.repeat(6));
    }
    const ring = el(stage, 'ring' + (o.laptop ? ' laptop' : ''), box(x, y, w, h));
    if (o.laptop) {
      const bh = Math.max(4, Math.round(h * 0.04));
      el(stage, 'base', box(x - w * 0.06, y + h, w * 1.12, bh));
    } else {
      const sh = o.stand || Math.round(h * 0.13);
      el(stage, 'neck', box(x + w / 2 - w * 0.035, y + h, w * 0.07, sh));
      el(stage, 'foot', box(x + w / 2 - w * 0.12, y + h + sh, w * 0.24, Math.max(3, h * 0.018)));
    }
    const c = chip(stage, o.marker, o.os, o.name, x + w / 2, o.chipY, o.extra || '', o.big ? 'lg' : '');
    return { screen: scr, ring, chip: c, cx: x + w / 2 };
  }

  function chip(parent, marker, os, name, x, y, extra = '', cls = '') {
    const s = cls.includes('lg') ? 14 : 11;
    return el(parent, 'chip ' + cls, { left: x, top: y },
      `<span class="demo-mk">${ICON['m' + marker](Math.round(s * 0.62))}</span>${ICON[os](s)}<span>${name}</span>${extra}`);
  }

  function appWindow(parent, os, x, y, w, h, th) {
    const win = el(parent, 'window', box(x, y, w, h));
    el(win, 'titlebar t-' + os, { height: th, fontSize: th },
      os === 'mac' ? '<i></i><i></i><i></i>' : ICON.winctl(Math.round(th * 0.42)));
    const body = el(win, 'wbody', { top: th });
    return { win, body };
  }

  function keys(parent, cx, y, caps) {
    const k = el(parent, 'keys', { left: cx, top: y },
      caps.map(c => `<span class="demo-cap">${c}<span class="demo-cap-hl"></span></span>`).join('<span class="demo-plus">+</span>'));
    return { node: k, last: k.querySelector('.demo-cap:last-of-type') };
  }
  /* a shortcut hint visible in [a, b), its last key pressed at p */
  function shortcut(tl, parent, cx, y, caps, a, b, p) {
    const k = keys(parent, cx, y, caps);
    tl.show(k.node, [[a, b]], 180, 220);
    tl.show(k.last.lastChild, [[p, p + 160]], 60, 300);
    tl.add(k.last, [[p, { transform: 'translateY(0)' }, LINEAR], [p + 60, { transform: 'translateY(1px)' }], [p + 220, { transform: 'translateY(0)' }]]);
  }

  /* ------------------------------------------------------------------ scenes */
  const SCENES = {};

  /* Hero: one cursor and one keyboard across a Windows PC and a MacBook. */
  SCENES.cursor = {
    w: 800, h: 450, dur: 11000, still: 3900, view: [18, 48, 764, 366],
    build(s, tl) {
      const pc = device(s, { os: 'win', x: 38, y: 70, w: 400, h: 225, stand: 26, name: 'Studio PC', marker: 0, chipY: 344, big: true });
      const mac = device(s, { os: 'mac', x: 462, y: 107, w: 300, h: 188, laptop: true, name: 'MacBook Pro', marker: 1, chipY: 344, big: true });

      const pw = appWindow(pc.screen, 'win', 40, 28, 250, 150, 20);
      bars(pw.body, 16, 44, [196, 168, 204, 120], 13, 5);
      el(pc.screen, 'icon-tile', box(330, 30, 30, 30));
      el(pc.screen, 'icon-tile', box(330, 72, 30, 30));
      const mw = appWindow(mac.screen, 'mac', 44, 30, 212, 120, 18);
      bars(mw.body, 14, 40, [170, 140, 180, 96], 13, 5);

      /* the seam between the two screens flashes when the cursor crosses it */
      el(s, 'seam', box(449.5, 112, 1, 178));
      const glow = el(s, 'seam-glow', box(447, 112, 6, 178));
      tl.add(glow, [[0, { opacity: 0 }], [1380, { opacity: 0 }, LINEAR], [1500, { opacity: 1 }], [2000, { opacity: 0 }],
        [5380, { opacity: 0 }, LINEAR], [5500, { opacity: 1 }], [6000, { opacity: 0 }]]);

      const onPc = [[0, 1500], [5500, 11000]], onMac = [[1500, 5500]];
      tl.show(pc.ring, onPc, 200);
      tl.show(mac.ring, onMac, 200);
      tl.show(pc.chip, onPc, 200, 200, 0.42);
      tl.show(mac.chip, onMac, 200, 200, 0.42);

      /* the keyboard goes wherever the cursor is */
      const kb = el(s, 'kbd-pill', box(0, 372, 40, 24), ICON.kbd(16));
      tl.add(kb, [[0, { transform: `translateX(${pc.cx - 20}px)` }], [1500, { transform: `translateX(${pc.cx - 20}px)` }],
        [2050, { transform: `translateX(${mac.cx - 20}px)` }], [5500, { transform: `translateX(${mac.cx - 20}px)` }],
        [6050, { transform: `translateX(${pc.cx - 20}px)` }]]);

      typed(tl, mw.body, 'Hello, Mac', 14, 12, { caretOn: 2300, t0: 2600, step: 120, caretOff: 5500, hideAt: 9900 });
      typed(tl, pw.body, 'Hello, PC', 16, 14, { caretOn: 6300, t0: 6600, step: 120, caretOff: 9900, hideAt: 9900 });

      pointer(tl, s, 24, [
        [0, 250, 212], [600, 250, 212, EASE_IN], [1500, 450, 198, EASE_OUT], [2100, 604, 192],
        [4700, 604, 192, EASE_IN], [5500, 450, 214, EASE_OUT], [6100, 172, 160],
        [9900, 172, 160], [10800, 250, 212],
      ], [2180, 6180]);
    },
  };

  /* Shared clipboard: copy text on the PC, paste on the Mac; copy a file on the Mac, paste on the PC. */
  SCENES.clipboard = {
    w: 480, h: 300, dur: 12000, still: 8700, view: [8, 8, 464, 256],
    build(s, tl) {
      const pc = device(s, { os: 'win', x: 20, y: 56, w: 210, h: 118, stand: 16, name: 'Studio PC', marker: 0, chipY: 206 });
      const mac = device(s, { os: 'mac', x: 260, y: 49, w: 200, h: 125, laptop: true, name: 'MacBook Pro', marker: 1, chipY: 206 });

      const pw = appWindow(pc.screen, 'win', 10, 9, 150, 90, 12);
      const sel = el(pw.body, 'sel', box(6, 6, 58, 15));
      el(pw.body, 'doc', { left: 8, top: 7 }, 'Q3 roadmap');
      bars(pw.body, 8, 30, [120, 96, 112, 70], 9, 3);
      tl.add(sel, [[0, { transform: 'scaleX(0)' }], [900, { transform: 'scaleX(0)' }, LINEAR], [1700, { transform: 'scaleX(1)' }]]);
      tl.show(sel, [[0, 10800]], 1, 400);

      const mw = appWindow(mac.screen, 'mac', 10, 16, 136, 88, 11);
      const pasted = el(mw.body, 'doc', { left: 8, top: 7 }, 'Q3 roadmap');
      bars(mw.body, 8, 30, [110, 90, 104, 62], 9, 3);
      tl.add(pasted, [[0, { opacity: 0, transform: 'translateY(3px)' }], [3750, { opacity: 0, transform: 'translateY(3px)' }],
        [3950, { opacity: 1, transform: 'translateY(0)' }], [10800, { opacity: 1, transform: 'translateY(0)' }], [11100, { opacity: 0, transform: 'translateY(0)' }]]);
      const pc1 = el(mw.body, 'caret-solo', box(8, 8, 1.5, 12));
      tl.show(pc1, [[3350, 3750]], 1, 1);

      /* a file on the Mac desktop */
      const mf = el(mac.screen, 'dfile', box(164, 22, 16, 20), ICON.file(20) + '<span class="demo-flabel">Report.pdf</span>');
      const msel = el(mf, 'fsel', box(-16, -3, 48, 38));
      mf.prepend(msel);
      tl.show(msel, [[5650, 10800]], 120, 400);

      /* where the file lands on the PC, with its transfer progress */
      const pf = el(pc.screen, 'dfile', box(176, 12, 16, 20), ICON.file(20) + '<span class="demo-flabel">Report.pdf</span>');
      tl.add(pf, [[0, { opacity: 0, transform: 'scale(.85)' }], [7500, { opacity: 0, transform: 'scale(.85)' }],
        [7700, { opacity: 1, transform: 'scale(1)' }], [10800, { opacity: 1, transform: 'scale(1)' }], [11100, { opacity: 0, transform: 'scale(1)' }]]);
      const prog = el(pf, 'prog', box(-9, 36, 34, 2));
      const fill = el(prog, 'prog-fill');
      tl.add(fill, [[0, { transform: 'scaleX(0)' }], [7700, { transform: 'scaleX(0)' }, EASE_OUT], [8300, { transform: 'scaleX(.38)' }, LINEAR],
        [8900, { transform: 'scaleX(.66)' }, EASE_IN], [9500, { transform: 'scaleX(1)' }]]);
      tl.show(prog, [[7500, 9650]], 1, 200);
      const done = el(pf, 'pdone', box(1, 33, 14, 14), ICON.check(12));
      tl.show(done, [[9750, 12000]], 200);

      /* clipboard chips travel across: X on the outer node, an arc in Y on the inner node */
      const fly = (html, x0, x1, y0, yTop, y1, t0, t1) => {
        const outer = el(s, 'fly-x');
        const inner = el(outer, 'clip', null, html);
        tl.add(outer, [[t0, { transform: `translateX(${x0}px)` }], [t0 + 80, { transform: `translateX(${x0}px)` }], [t1, { transform: `translateX(${x1}px)` }]]);
        const mid = (t0 + 80 + t1) / 2;
        tl.add(inner, [[t0, { transform: T(0, y0, 0.7) }, EASE_OUT], [mid, { transform: T(0, yTop, 1) }, EASE_IN], [t1, { transform: T(0, y1, 0.9) }]]);
        tl.show(outer, [[t0, t1]], 160, 220);
      };
      fly(ICON.text(11) + '<span>Q3 roadmap</span>', 30, 270, 78, 16, 78, 2050, 3150);
      fly(ICON.fileSm(11) + '<span>Report.pdf</span>', 400, 166, 66, 12, 64, 6000, 6900);

      shortcut(tl, s, pc.cx, 236, ['Ctrl', 'C'], 1850, 2900, 2000);
      shortcut(tl, s, mac.cx, 236, ['⌘', 'V'], 3500, 4600, 3700);
      shortcut(tl, s, mac.cx, 236, ['⌘', 'C'], 5750, 6800, 5900);
      shortcut(tl, s, pc.cx, 236, ['Ctrl', 'V'], 7250, 8300, 7400);

      pointer(tl, s, 15, [
        [0, 70, 124], [300, 70, 124], [850, 37, 96], [900, 37, 96, LINEAR], [1700, 95, 96], [2300, 95, 96],
        [3200, 342, 102], [4700, 342, 102], [5450, 437, 88], [6200, 437, 88], [7150, 206, 124],
        [10800, 206, 124], [11800, 70, 124],
      ], [[860, 1720], 3260, 5520, 7300]);
    },
  };

  /* System audio: a MacBook plays, the sound comes out of the PC's speakers. */
  SCENES.audio = {
    w: 480, h: 300, dur: 10000, still: 5000, view: [6, 52, 466, 192],
    build(s, tl) {
      const playing = [[1000, 8950]];
      const mac = device(s, { os: 'mac', x: 18, y: 84, w: 152, h: 95, laptop: true, name: 'MacBook Pro', marker: 1, chipY: 208 });
      const pc = device(s, { os: 'win', x: 284, y: 76, w: 152, h: 86, stand: 16, name: 'Studio PC', marker: 0, chipY: 208,
        extra: `<span class="demo-spk">${ICON.spk(12)}</span>` });
      const pw = appWindow(pc.screen, 'win', 12, 9, 96, 56, 9);
      bars(pw.body, 8, 9, [64, 50, 72, 36], 8, 3);
      el(pc.screen, 'icon-tile', box(120, 11, 20, 20));

      /* media player on the Mac */
      const mw = appWindow(mac.screen, 'mac', 10, 11, 132, 68, 9);
      el(mw.body, 'art', box(6, 6, 30, 30));
      el(mw.body, 'bar', box(42, 9, 58, 4));
      el(mw.body, 'bar dim', box(42, 16, 36, 3));
      const btn = el(mw.body, 'pbtn', box(42, 23, 13, 13));
      const icPlay = el(btn, 'pico', null, ICON.play(9));
      const icPause = el(btn, 'pico', null, ICON.pause(9));
      tl.show(icPlay, [[0, 820], [8920, 10000]], 1, 1);
      tl.show(icPause, [[820, 8920]], 1, 1);
      const eq = el(mw.body, 'eq', box(62, 25, 30, 10), '<i></i>'.repeat(6));
      tl.show(eq, playing, 200, 200, 0.25);
      const track = el(mw.body, 'track', box(6, 45, 120, 2));
      const fill = el(track, 'prog-fill');
      tl.add(fill, [[0, { transform: 'scaleX(.06)' }], [820, { transform: 'scaleX(.06)' }, LINEAR], [8920, { transform: 'scaleX(.5)' }],
        [9400, { transform: 'scaleX(.5)' }], [9900, { transform: 'scaleX(.06)' }]]);

      /* the stream between the computers: a waveform that travels right */
      const stream = el(s, 'stream', box(180, 104, 66, 30));
      for (let i = 0; i < 11; i++) {
        const b = el(stream, 'wbar', box(i * 6 + 1, 0, 3, 30));
        b.style.setProperty('--i', i);
        b.style.setProperty('--s', (0.3 + 0.6 * Math.abs(Math.sin(i * 0.9))).toFixed(2));
      }
      tl.show(stream, [[1050, 8950]], 400, 300);
      el(s, 'stream-base', box(180, 119, 66, 1));

      /* speakers on the desk either side of the PC monitor, pulsing while the sound plays */
      for (const sx of [254, 444]) {
        const sp = el(s, 'speaker', box(sx, 138, 22, 42), '<span class="demo-tw"></span><span class="demo-cone"></span>');
        const pulse = el(sp, 'cone-gate', box(3, 19, 16, 16), '<span class="demo-cone-pulse"></span>');
        tl.show(pulse, [[1500, 9150]], 300);
      }
      tl.show(pc.chip.querySelector('.demo-spk'), playing, 200, 200, 0.35);

      pointer(tl, s, 15, [
        [0, 118, 156], [250, 118, 156], [760, 76, 135], [1400, 76, 135], [2000, 118, 158],
        [8300, 118, 158], [8860, 76, 135], [9300, 76, 135], [9900, 118, 156],
      ], [780, 8880]);
    },
  };

  /* Joining: type the code on a new computer; it shows up as connected in the space. */
  SCENES.join = {
    w: 400, h: 300, dur: 10000, still: 5200,
    build(s, tl) {
      /* the new computer: Join screen */
      const a = el(s, 'card', box(20, 46, 172, 184));
      el(a, 'titlebar t-mac', { height: 22, fontSize: 22 }, '<i></i><i></i><i></i>');
      el(a, 'brand', { left: 0, right: 0, top: 36 }, ICON.logo(24));
      el(a, 'h', { left: 0, right: 0, top: 70 }, 'Join a space');
      const field = el(a, 'field', box(14, 96, 144, 28));
      const ph = el(field, 'ph', null, 'Join code');
      tl.show(ph, [[0, 800], [9300, 10000]], 1, 1);
      const focus = el(field, 'focus');
      tl.show(focus, [[300, 2600], [9300, 10000]], 160);
      typed(tl, field, 'K7QF-2M9X-HD', '50%', 6, { cls: 'code', caretOn: 300, t0: 800, step: 120, caretOff: 2600, hideAt: 8900 });
      const btn = el(a, 'pbtn-lg', box(14, 132, 144, 28));
      const lbl = t => el(btn, 'blabel', null, t);
      tl.show(lbl('Join'), [[0, 2600], [9200, 10000]], 200, 1);
      tl.show(lbl('Joining…'), [[2600, 3700]], 1, 1);
      tl.show(lbl(ICON.check(12) + '<span>Joined</span>'), [[3700, 9000]], 1, 200);
      tl.add(btn, [[0, { transform: 'scale(1)' }], [2450, { transform: 'scale(1)' }, LINEAR], [2530, { transform: 'scale(.96)' }], [2700, { transform: 'scale(1)' }]]);

      /* a computer already in the space: its sidebar */
      const b = el(s, 'card', box(208, 46, 172, 184));
      el(b, 'titlebar t-win', { height: 22, fontSize: 22 }, ICON.winctl(9));
      el(b, 'brand-sm', { left: 10, top: 5 }, ICON.logo(12) + '<span>Seam</span>');
      el(b, 'label', box(12, 30, 148, 14), '<span>Computers</span>');
      const n2 = el(b, 'count', { right: 12, top: 30 }, '2');
      const n3 = el(b, 'count', { right: 12, top: 30 }, '3');
      tl.show(n2, [[0, 3200], [9200, 10000]], 1, 1);
      tl.show(n3, [[3200, 9200]], 1, 1);
      const row = (y, os, name, meta, mk, cls = '') => el(b, 'row ' + cls, box(6, y, 160, 24),
        `${ICON[os](12)}<span class="demo-nm">${name}</span>${meta}<span class="demo-rmk">${ICON['m' + mk](7)}</span>`);
      row(48, 'win', 'Studio PC', '<span class="demo-badge">Local</span>', 0, 'me');
      row(74, 'mac', 'MacBook Pro', `<span class="demo-ms">3 ms</span><span class="demo-q">${ICON.bars(10)}</span>`, 1);
      const nr = row(100, 'mac', 'Mac mini', `<span class="demo-ms">2 ms</span><span class="demo-q">${ICON.bars(10)}</span>`, 2, 'new');
      tl.add(nr, [[0, { opacity: 0, transform: 'translateY(-4px)' }], [3200, { opacity: 0, transform: 'translateY(-4px)' }],
        [3480, { opacity: 1, transform: 'translateY(0)' }], [8900, { opacity: 1, transform: 'translateY(0)' }], [9200, { opacity: 0, transform: 'translateY(0)' }]]);
      const hl = el(nr, 'row-hl');
      nr.prepend(hl);
      tl.show(hl, [[3200, 5200]], 200, 700);
      tl.show(nr.querySelector('.demo-ms'), [[3800, 10000]], 250);
      tl.show(nr.querySelector('.demo-q'), [[3800, 10000]], 250);
      tl.show(nr.querySelector('.demo-rmk'), [[3800, 10000]], 250, 250, 0.3);
      el(b, 'label', box(12, 134, 148, 14), '<span>Join code</span>');
      const code = el(b, 'codebox', box(8, 150, 156, 24), '<span>K7QF-2M9X-HD</span>');
      const codeHl = el(code, 'focus');
      tl.show(codeHl, [[150, 900]], 250, 500);

      /* the link between them */
      el(s, 'link', box(194, 146, 12, 1));
      const dot = el(s, 'link-dot', box(0, 144, 5, 5));
      tl.add(dot, [[0, { transform: 'translateX(190px)' }], [2650, { transform: 'translateX(190px)' }, LINEAR], [3150, { transform: 'translateX(206px)' }]]);
      tl.show(dot, [[2650, 3150]], 80, 80);

      chip(s, 2, 'mac', 'Mac mini', 106, 246);
      chip(s, 0, 'win', 'Studio PC', 294, 246);
    },
  };

  /* Arrange: drag a monitor until its edge snaps to another one. */
  SCENES.arrange = {
    w: 400, h: 300, dur: 9000, still: 3300, dotted: true,
    build(s, tl) {
      /* toolbar: Revert and Apply light up once there is a change */
      const revert = el(s, 'tbtn', box(250, 14, 64, 24), 'Revert');
      const apply = el(s, 'tbtn', box(322, 14, 64, 24), 'Apply');
      const revOn = el(revert, 'tbtn-on', null, 'Revert');
      const appOn = el(apply, 'tbtn-on primary', null, 'Apply');
      tl.show(revOn, [[2720, 4620]], 200);
      tl.show(appOn, [[2720, 4620]], 200);
      tl.add(apply, [[0, { transform: 'scale(1)' }], [4520, { transform: 'scale(1)' }, LINEAR], [4600, { transform: 'scale(.95)' }], [4760, { transform: 'scale(1)' }]]);

      chip(s, 0, 'win', 'Studio PC', 29, 88, '<span class="demo-badge">Local</span>', 'left');
      el(s, 'tile primary', box(30, 110, 200, 113),
        `<span class="demo-tmk">${ICON.m0(8)}</span><span class="demo-dn">DELL U2723QE</span><span class="demo-dr">2560 × 1440</span>`);

      const guideV = el(s, 'guide v', box(230, -40, 1, 380));
      const guideH = el(s, 'guide h', box(-60, 110, 520, 1));
      tl.show(guideV, [[2720, 3500]], 60, 400);
      tl.show(guideH, [[2720, 3500]], 60, 400);
      const joint = el(s, 'joint', box(229, 110, 2, 77));
      tl.add(joint, [[0, { opacity: 0 }], [2700, { opacity: 0 }, LINEAR], [2760, { opacity: 1 }], [3400, { opacity: 0.45 }],
        [7800, { opacity: 0.45 }], [8100, { opacity: 0 }]]);

      /* the MacBook display being dragged */
      const drag = el(s, 'drag', box(0, 0, 118, 77));
      chip(drag, 1, 'mac', 'MacBook Pro', -1, -22, '', 'left');
      const inner = el(drag, 'lift-wrap', box(0, 0, 118, 77));
      const lift = el(inner, 'lift', box(0, 0, 118, 77));
      el(inner, 'tile', box(0, 0, 118, 77),
        `<span class="demo-tmk">${ICON.m1(8)}</span><span class="demo-dn">Built-in Retina Display</span><span class="demo-dr">1512 × 982 <em>@2x</em></span>`);
      const flash = el(inner, 'tile-flash', box(0, 0, 118, 77));
      tl.move(drag, [[0, 262, 186], [1100, 262, 186], [2500, 250, 124, 1, LINEAR], [2650, 242, 118, 1, SNAP], [2740, 230, 110],
        [8100, 230, 110, 1, LINEAR], [8160, 262, 186]]);
      tl.add(drag, [[0, { opacity: 1 }], [7800, { opacity: 1 }], [8100, { opacity: 0 }], [8300, { opacity: 0 }], [8800, { opacity: 1 }]]);
      tl.add(inner, [[0, { transform: 'scale(1)' }], [1000, { transform: 'scale(1)' }], [1150, { transform: 'scale(1.03)' }],
        [3000, { transform: 'scale(1.03)' }], [3150, { transform: 'scale(1)' }]]);
      tl.show(lift, [[1000, 3000]], 150);
      tl.show(flash, [[2720, 2900]], 40, 500);

      pointer(tl, s, 15, [
        [0, 362, 284], [200, 362, 284], [950, 350, 246], [1100, 350, 246], [2500, 338, 184, LINEAR], [2650, 330, 178, LINEAR],
        [2740, 327, 176], [3200, 327, 176], [4300, 355, 27], [5200, 355, 27], [6200, 370, 70],
        [7800, 370, 70], [8800, 362, 284],
      ], [[1000, 2980], 4520]);
    },
  };

  /* ------------------------------------------------------------------ mounting and lifecycle */
  const reduceMQ = window.matchMedia ? matchMedia('(prefers-reduced-motion: reduce)') : { matches: false };
  const live = new Set();
  let io = null, ro = null;

  function fit(d) {
    const W = d.container.clientWidth, H = d.container.clientHeight;
    if (!W) return;
    /* fit the scene's view box (the part with content; the whole scene by default) and centre it */
    const [vx, vy, w, h] = d.scene.view || [0, 0, d.scene.w, d.scene.h];
    const k = H ? Math.min(W / w, H / h) : W / w;
    const tx = (W - w * k) / 2 - vx * k, ty = ((H || h * k) - h * k) / 2 - vy * k;
    d.stage.style.transform = `translate(${tx.toFixed(2)}px,${ty.toFixed(2)}px) scale(${k.toFixed(4)})`;
  }

  function update(d) {
    const reduce = reduceMQ.matches;
    const run = d.visible && !document.hidden && !reduce;
    d.root.classList.toggle('demo-static', reduce);
    d.root.classList.toggle('demo-paused', !run);
    const anims = d.tl.anims;
    if (reduce) {
      for (const a of anims) { a.pause(); a.currentTime = d.scene.still; }
      d.running = false;
      return;
    }
    if (run === d.running) return;
    d.running = run;
    if (run) {
      const t = anims.length ? anims[0].currentTime : 0;
      for (const a of anims) { a.currentTime = t; a.play(); }
    } else {
      for (const a of anims) a.pause();
    }
  }

  function mount(container) {
    if (!container || container.__seamDemo) return;
    const scene = SCENES[container.getAttribute('data-demo')];
    if (!scene || typeof Element.prototype.animate !== 'function') return;
    const root = el(null, 'root scene-' + container.getAttribute('data-demo') + (scene.dotted ? ' dotted' : ''));
    const stage = el(root, 'stage', { width: scene.w, height: scene.h });
    const tl = new Timeline(scene.dur);
    scene.build(stage, tl);
    container.appendChild(root);
    const d = { container, root, stage, scene, tl, visible: !io, running: false };
    container.__seamDemo = d;
    live.add(d);
    if (!container.clientHeight && container.clientWidth) container.style.aspectRatio = `${scene.w} / ${scene.h}`;
    fit(d);
    if (ro) ro.observe(container);
    if (io) io.observe(container);
    update(d);
  }

  function mountAll(scope) {
    (scope || document).querySelectorAll('[data-demo]').forEach(mount);
  }

  function init() {
    if (window.ResizeObserver) ro = new ResizeObserver(es => es.forEach(e => e.target.__seamDemo && fit(e.target.__seamDemo)));
    if (window.IntersectionObserver) {
      io = new IntersectionObserver(es => es.forEach(e => {
        const d = e.target.__seamDemo;
        if (!d) return;
        d.visible = e.isIntersecting;
        update(d);
      }), { rootMargin: '80px 0px' });
    }
    document.addEventListener('visibilitychange', () => live.forEach(update));
    const onReduce = () => live.forEach(d => { d.running = null; update(d); });
    if (reduceMQ.addEventListener) reduceMQ.addEventListener('change', onReduce);
    else if (reduceMQ.addListener) reduceMQ.addListener(onReduce);
    mountAll();
  }

  window.SeamDemos = { mountAll, mount };
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', init, { once: true });
  else init();
})();
