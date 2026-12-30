'use strict';
let D = JSON.parse(document.getElementById('data').textContent);
const B = location.pathname.replace(/\/$/, '');
const $ = s => document.querySelector(s);
const MIN = 60000;

// ── small things ─────────────────────────────────────────────────────────

/** An element: `h('button.pill', { onclick }, 'Text', child)`. Text is always text. */
function h(tag, props, ...kids) {
  const [name, ...cls] = tag.split('.');
  const el = document.createElement(name || 'div');
  if (cls.length) el.className = cls.join(' ');
  for (const [k, v] of Object.entries(props || {})) {
    if (v == null || v === false) continue;
    if (k.startsWith('on')) el[k] = v;
    else if (k in el && k !== 'list' && typeof v !== 'string') el[k] = v;
    else el.setAttribute(k, v === true ? '' : v);
  }
  el.append(...kids.flat().filter(x => x != null && x !== false && x !== ''));
  return el;
}
const PATHS = {
  play: ['<path d="M7 4.500v15l12.500-7.500z"/>', 1], pause: ['<path d="M6 4h4.200v16H6zM13.800 4H18v16h-4.200z"/>', 1],
  back: ['<path d="M15 5l-7 7 7 7"/>'], next: ['<path d="M9 5l7 7-7 7"/>'],
  down: ['<path d="M12 4v11m0 0l-5-5m5 5l5-5M5 20h14"/>'], ok: ['<path d="M5 12.500l4.500 4.500L19 7.500"/>'],
  send: ['<path d="M12 19V5M5.500 11.500L12 5l6.500 6.500"/>'], x: ['<path d="M6 6l12 12M18 6L6 18"/>'],
  loop: ['<path d="M4 11V9a3 3 0 0 1 3-3h12M16 3l3 3-3 3M20 13v2a3 3 0 0 1-3 3H5M8 21l-3-3 3-3"/>'],
  prev: ['<path d="M11.500 6v12L3 12zM20.500 6v12L12 12z"/>', 1], skip: ['<path d="M12.500 6v12l8.500-6zM3.500 6v12l8.500-6z"/>', 1],
  image: ['<rect x="4" y="5" width="16" height="14" rx="2"/><path d="M4 16l4.500-4.500 4 4L15 13l5 5"/><circle cx="15.500" cy="9" r="1.200"/>'],
  pdf: ['<path d="M6 3h8l4 4v14H6zM14 3v4h4M9 12h6M9 16h6"/>'], text: ['<path d="M5 6h14M5 11h14M5 16h9"/>'],
  other: ['<path d="M6 3h8l4 4v14H6zM14 3v4h4"/>'], lock: ['<rect x="5" y="11" width="14" height="9" rx="2"/><path d="M8 11V8a4 4 0 0 1 8 0v3"/>'],
  b10: ['<path d="M4.500 12a7.500 7.500 0 1 0 2.600-5.700M7.500 2.800L7 6.500l3.700.5"/><text x="12.300" y="15.200" font-size="7.500" font-weight="700" text-anchor="middle" fill="currentColor" stroke="none">10</text>'],
  f10: ['<path d="M19.500 12a7.500 7.500 0 1 1-2.600-5.700M16.500 2.800l.5 3.700-3.700.5"/><text x="11.700" y="15.200" font-size="7.500" font-weight="700" text-anchor="middle" fill="currentColor" stroke="none">10</text>'],
};
function ic(name, size = 22) {
  const [d, fill] = PATHS[name];
  const t = document.createElement('template');
  t.innerHTML = `<svg width="${size}" height="${size}" viewBox="0 0 24 24" aria-hidden="true" fill="${fill ? 'currentColor' : 'none'}" stroke="currentColor" stroke-width="${fill ? 0 : 2}" stroke-linecap="round" stroke-linejoin="round">${d}</svg>`;
  return t.content.firstChild;
}
const clock = s => {
  s = Math.max(0, Math.floor(s));
  const m = Math.floor(s / 60), two = n => String(n).padStart(2, '0');
  return m < 60 ? `${m}:${two(s % 60)}` : `${Math.floor(m / 60)}:${two(m % 60)}:${two(s % 60)}`;
};
const size = n => {
  const units = ['B', 'KB', 'MB', 'GB', 'TB'];
  let i = 0;
  while (n >= 1000 && i < units.length - 1) { n /= 1024; i++; }
  return n.toFixed(i === 4 ? 2 : i && n < 99.95 ? 1 : 0) + ' ' + units[i];
};
const day = ms => { const d = new Date(ms), o = { day: 'numeric', month: 'short' }; if (d.getFullYear() !== new Date().getFullYear()) o.year = 'numeric'; return d.toLocaleDateString(undefined, o); };
const when = ms => { const s = (Date.now() - ms) / 1000; return s < 60 ? 'just now' : s < 3600 ? Math.floor(s / 60) + ' min' : s < 86400 ? Math.floor(s / 3600) + ' h' : day(ms); };
const files = n => n === 1 ? '1 file' : n + ' files';
const sender = () => D.by || 'the sender';
const HUES = ['#62b8ff', '#ffb08a', '#7ddf9a', '#f0c24b', '#c9a4ff', '#ff9ec4', '#6fe0d6', '#d9e06b'];
const hue = name => HUES[[...name.toLowerCase()].reduce((a, c) => (a * 31 + c.codePointAt(0)) >>> 0, 7) % HUES.length];
const letter = name => ([...name.trim()][0] || '?').toUpperCase();
const av = name => h('span.av', { style: `background:${hue(name)}`, 'aria-hidden': 'true' }, letter(name));
const store = { get: k => { try { return localStorage.getItem(k) || ''; } catch { return ''; } }, set: (k, v) => { try { localStorage.setItem(k, v); } catch { /* private browsing */ } } };
const wide = matchMedia('(min-width: 900px)'), touch = matchMedia('(pointer: coarse)');

const q = f => `part=${encodeURIComponent(f.part)}&path=${encodeURIComponent(f.path)}`;
const url = (what, f, more = '') => `${B}/${what}?${q(f)}${more}`;
async function ask(path, body) {
  let r;
  try { r = await fetch(B + path, body ? { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) } : {}); }
  catch { throw Error('No connection. Try again.'); }
  const text = await r.text();
  if (r.ok) return text ? JSON.parse(text) : null;
  let why = text;
  try { why = JSON.parse(text).error || text; } catch { /* plain words */ }
  if (r.status === 401 || r.status === 410) location.reload();
  throw Error(why && why.length < 200 && !why.startsWith('<') ? why : 'That did not work. Try again.');
}

/** A question over the page; resolves to what `build`'s `done` was given. */
function sheet(build) {
  return new Promise(res => {
    const d = h('dialog');
    const done = v => { d.close(); d.remove(); res(v); };
    d.oncancel = e => { e.preventDefault(); done(null); };
    d.onclick = e => { if (e.target === d) done(null); };
    build(d, done);
    document.body.append(d);
    d.showModal();
  });
}
/** The guest's name: asked once, then kept in this browser. */
async function name(again) {
  const known = store.get('drive:guest');
  if (known && !again) return known;
  const said = await sheet((d, done) => {
    const input = h('input', { type: 'text', maxlength: 80, autocomplete: 'name', enterkeyhint: 'done', placeholder: 'Your name', 'aria-label': 'Your name', value: known });
    const form = h('form', { onsubmit: e => { e.preventDefault(); const v = input.value.trim(); if (v) done(v); } },
      h('h2', {}, `Your name, so ${sender()} knows who wrote this`), h('.field', {}, input),
      h('.two', {}, h('button.pill', { type: 'button', onclick: () => done(null) }, 'Cancel'), h('button.pill.go', {}, 'Continue')));
    d.append(form);
    setTimeout(() => input.focus(), 30);
  });
  if (said) store.set('drive:guest', said);
  return said;
}

// ── what is on the page ──────────────────────────────────────────────────

const app = $('#app');
// A computer may still be preparing a large file. Keep the page in view.
app.addEventListener('click', async e => {
  const a = e.target.closest('a[download]');
  if (!a || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey || e.button !== 0) return;
  const file = new URL(a.href);
  if (file.origin !== location.origin || file.pathname !== B + '/file') return;
  e.preventDefault();
  if (a.ariaBusy === 'true') return;
  a.ariaBusy = 'true';
  const status = h('span.preparing', { role: 'status' });
  a.after(status);
  const slow = setTimeout(() => { status.textContent = 'Preparing…'; }, 400);
  try {
    let r;
    do { r = await fetch(B + '/ready' + file.search, {cache:'no-store'}); } while (r.status === 202);
    if (r.status !== 200) throw Error();
    status.remove();
    location.assign(file.href);
  } catch {
    status.textContent = 'File unavailable. Try again.';
    setTimeout(() => status.remove(), 4500);
  } finally {
    clearTimeout(slow);
    a.ariaBusy = 'false';
  }
}, true);
let F = [];          // every file
let shown = [];      // one per row: the newest of each stack
let cur = null;      // the row that is open
let ver = null;      // which of its versions is on screen
let picking = null;  // a Set of rows while choosing what to download
const same = (a, b) => a && b && a.part === b.part && a.path === b.path;
const stack = f => f.stack ? F.filter(x => x.stack === f.stack).sort((a, b) => b.v - a.v) : [f];
const natural = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' }).compare;

function take(data) {
  D = data;
  F = D.files;
  shown = F.filter(f => f.latest || !f.stack).sort((a, b) => natural(a.folder, b.folder) || natural(a.name, b.name));
  const find = f => f && F.find(x => same(x, f));
  cur = find(cur) || null; ver = find(ver) || cur;
}
const many = () => shown.length > 1;

function verdictWords(r) {
  return (r.state === 'approved' ? 'Approved by ' : 'Changes asked by ') + (r.by || 'a guest') + (r.by && r.guest ? ' (guest)' : '') + ' · ' + day(r.at);
}
function meta() {
  const total = shown.reduce((a, f) => a + f.size, 0), bits = [];
  if (shown.length > 1) bits.push(files(shown.length));
  if (shown.length) bits.push(size(total));
  if (D.expires) bits.push('until ' + day(D.expires));
  if (D.left != null) bits.push(D.left === 1 ? '1 download left' : D.left + ' downloads left');
  return bits.join(' · ');
}
const note = () => D.note && h('p.note', { onclick: e => e.currentTarget.classList.toggle('all') }, D.note);
const top_ = more => h('header.top', {},
  h('.from', {}, D.by ? `${D.by} sent you` : 'Sent to you'),
  h('.head', {}, h('h1', {}, D.title), more), h('.meta', {}, meta()), note());

function downloadAll() {
  if (!D.download) return null;
  const ok = shown.filter(f => f.ok);
  if (!ok.length) return null;
  if (picking) {
    const n = picking.size, sum = [...picking].reduce((a, f) => a + f.size, 0);
    const one = n === 1 && [...picking][0];
    const href = one ? url('file', one) : `${B}/zip?` + [...picking].map(f => 'pick=' + encodeURIComponent(f.part + ':' + f.path)).join('&');
    return n ? h('a.big', { href, download: '' }, ic('down', 20), `Download ${files(n)} (${size(sum)})`) : h('.big.quiet', { style: 'color:var(--ink-3)' }, 'Choose files');
  }
  return h('a.big', { href: `${B}/zip`, download: '' }, ic('down', 20), ok.length === shown.length ? 'Download all' : `Download ${ok.length}`);
}

function rowMeta(f) {
  if (!f.ok) return ['On a computer that’s off'];
  const bits = [size(f.size)];
  if (f.open) bits.push(f.open === 1 ? '1 note' : f.open + ' notes');
  if (f.versions > 1) bits.unshift('v' + f.v);
  const out = [bits.join(' · ')];
  if (f.review) out.push(' · ', h('span.' + (f.review.state === 'approved' ? 'y' : 'c'), {}, f.review.state === 'approved' ? 'Approved' : 'Changes'));
  return out;
}
function lead(f) {
  if (picking) return h('span.box', {}, ic('ok', 17));
  if (f.media === 'image' && f.ok) {
    const img = h('img', { src: url('thumb', f, '&w=256'), alt: '', loading: 'lazy', decoding: 'async' });
    img.onerror = () => img.replaceWith(ic('image'));
    return h('span.lead', {}, img);
  }
  const plays = D.left == null && (f.media === 'audio' || f.media === 'video');
  return plays && f.ok
    ? h('span.lead.play', { role: 'button', 'aria-label': 'Play ' + f.name, onclick: e => { e.stopPropagation(); if (cur && same(cur, f)) P.toggle(); else open(shown.find(x => same(x, f)) || f, true); } }, ic(cur && same(cur, f) && P.playing() ? 'pause' : 'play', 22))
    : h('span.lead', {}, ic(plays ? 'play' : f.media, 22));
}
function row(was) {
  const f = was, now = () => shown.find(x => same(x, was)) || was;
  const go = () => {
    const f = now();
    if (!f.ok && !f.notes) return;
    if (!picking) return open(f);
    if (f.ok) { picking.has(f) ? picking.delete(f) : picking.add(f); side(); }
  };
  return h('.row' + (f.ok ? '' : '.off') + (!picking && cur && same(cur, f) ? '.on' : '') + (picking && picking.has(f) ? '.pick' : ''),
    { role: picking ? 'checkbox' : 'button', 'aria-checked': picking ? String(picking.has(f)) : null, tabIndex: 0, onclick: go, onkeydown: e => { if (e.key === 'Enter' || (picking && e.key === ' ')) { e.preventDefault(); go(); } } },
    lead(f), h('span.w', {}, h('span.n', {}, f.name), h('.m', {}, ...rowMeta(f))),
    !picking && D.download && f.ok && h('a.icon', { href: url('file', f), download: '', 'aria-label': 'Download ' + f.name, onclick: e => e.stopPropagation() }, ic('down', 20)));
}
/** The list of files: the whole page on a phone, the left side beside an open file. */
function side() {
  const el = $('.side'); if (!el) return;
  const at = el.scrollTop, none = shown.length && !shown.some(f => f.ok);
  const choice = D.download && shown.filter(f => f.ok).length > 2 && h('button.pill', { onclick: () => { picking = picking ? null : new Set(); side(); } }, picking ? 'Cancel' : 'Select');
  el.replaceChildren(top_(), ...[h('.get', {}, ...[downloadAll(), choice].filter(Boolean)),
    none && h('p.say', {}, 'These files are not reachable right now. This page checks again by itself.'),
    !shown.length && h('p.say', {}, 'Nothing here yet.'),
    list()].filter(Boolean));
  el.scrollTop = at;
}
const drawn = new Map();   // each row's file → { key, el }: only a row that changed is made again
function list() {
  const box = $('.rows') || h('.rows'), order = shown.map(f => f.part + ':' + f.path).join('\n');
  const key = f => JSON.stringify([f.ok, f.size, f.notes, f.open, f.review, f.v, f.versions, !!picking, !!(picking && picking.has(f)), !picking && same(cur, f) && [P.playing()]]);
  if (box.dataset.order !== order) {
    drawn.clear(); let folder = '';
    const all = [];
    for (const f of shown) {
      if (f.folder !== folder) all.push(h('h2.folder', {}, folder = f.folder));
      const el = row(f); drawn.set(f.part + ':' + f.path, { key: key(f), el }); all.push(el);
    }
    box.replaceChildren(...all); box.dataset.order = order;
    return box;
  }
  for (const f of shown) {
    const was = drawn.get(f.part + ':' + f.path), now = key(f);
    if (was.key === now) continue;
    const el = row(f), held = was.el === document.activeElement; was.el.replaceWith(el); if (held) el.focus({ preventScroll: true });
    was.key = now; was.el = el;
  }
  return box;
}

// ── playing ──────────────────────────────────────────────────────────────

let shape = null;     // the wave: { seconds, lo, hi, sections }
let range = null;     // { a, b, end } seconds, while marking one
let loop = false;
const P = {
  el: null,
  playing: () => !!P.el && !P.el.paused,
  now: () => P.el ? P.el.currentTime : 0,
  len: () => (P.el && isFinite(P.el.duration) && P.el.duration) || (shape && shape.seconds) || 0,
  toggle: () => { if (!P.el) return; if (P.el.paused) P.start(); else P.el.pause(); },
  start: () => P.el && P.el.play().catch(e => { if (e.name === 'NotSupportedError') P.cannot(); }),
  seek: t => { if (!P.el) return; const end = P.len(); P.el.currentTime = Math.max(0, end ? Math.min(end - .05, t) : t); paint(); },
  cannot: () => { const c = $('.wave .cannot'); if (c) c.hidden = false; },
};
/** What the loop goes round: the marked range, the note's range, the section, or all of it. */
function span() {
  if (range && range.b != null) return [Math.min(range.a, range.b), Math.max(range.a, range.b)];
  const n = threads.find(t => t.id === sel);
  if (n && n.until) return [n.at / 1000, n.until / 1000];
  const s = section(P.now());
  return s ? [s.at, s.end] : [0, P.len()];
}
const sections = () => (shape && shape.sections) || [];
const section = t => sections().findLast(s => s.at <= t + .02);
/** Where Previous and Next go: the sections, else the notes. */
const stops = () => sections().length ? sections().map(s => s.at) : [...new Set(threads.filter(t => t.at != null).map(t => t.at / 1000))].sort((a, b) => a - b);
function jump(d) {
  const t = P.now(), all = stops();
  P.seek(d > 0 ? all.find(x => x > t + .15) ?? t : [...all].reverse().find(x => x < t - 1.2) ?? 0);
}
let going = 0;
function tick() {
  going = 0;
  if (!P.el) return;
  if (loop && P.playing() && !P.el.seeking) { const [a, b] = span(); if (b - a > .3 && P.now() >= b - .03) P.el.currentTime = a; }
  paint();
  if (P.playing()) going = requestAnimationFrame(tick);
}
function player(f, was) {
  const el = f.media === 'video' ? h('video', { playsinline: '', preload: 'metadata' }) : new Audio();
  el.preload = 'metadata';
  el.src = url('file', f, '&inline=1');
  if (was) { el.addEventListener('loadedmetadata', () => { el.currentTime = Math.min(was.t, (el.duration || was.t + 1) - .1); if (was.on) el.play().catch(() => {}); }, { once: true }); }
  el.addEventListener('play', () => { fetch(url('file', f, '&inline=1&played=1')).catch(() => {}); }, { once: true });
  el.onplay = el.onpause = () => { bar(); side(); if (!going) going = requestAnimationFrame(tick); };
  el.onseeked = el.onloadedmetadata = el.ondurationchange = paint;
  el.ontimeupdate = () => { if (!going) tick(); };
  el.onended = () => { if (loop) { P.seek(span()[0]); P.start(); } else paint(); };
  el.onerror = () => { if (el.error && el.error.code >= 3) P.cannot(); };
  if ('mediaSession' in navigator) {
    navigator.mediaSession.metadata = new MediaMetadata({ title: f.name, artist: D.by, album: D.title });
    const on = (k, fn) => { try { navigator.mediaSession.setActionHandler(k, fn); } catch { /* not this browser's */ } };
    on('seekbackward', () => P.seek(P.now() - 10)); on('seekforward', () => P.seek(P.now() + 10));
    on('play', P.start); on('pause', () => P.el && P.el.pause()); on('seekto', e => P.seek(e.seekTime));
  }
  return el;
}

// ── the wave ─────────────────────────────────────────────────────────────

const PAD = 20, HEAD = 26;
const css = k => getComputedStyle(document.documentElement).getPropertyValue(k).trim();
const COLOR = { accent: css('--accent'), ink: css('--ink'), rest: '#ffffff33', faint: '#ffffff6b', dim: '#5a5a63' };
const RANGES = [1, 2, 5, 10, 15, 30, 60, 120, 300, 600, 1200, 3600];
const xOf = (t, w) => PAD + (P.len() ? t / P.len() : 0) * (w - 2 * PAD);
const tOf = (x, w) => Math.max(0, Math.min(1, (x - PAD) / (w - 2 * PAD))) * P.len();

function bars(g, w, top, bottom) {
  const n = shape && shape.hi && shape.hi.length, mid = (top + bottom) / 2, half = (bottom - top) / 2 - 1, px = xOf(P.now(), w), step = w > 700 ? 4 : 3;
  for (let x = PAD; x < w - PAD; x += step) {
    let a = .02;
    if (n) {
      const i0 = Math.floor((x - PAD) / (w - 2 * PAD) * n), i1 = Math.max(i0 + 1, Math.floor((x + step - PAD) / (w - 2 * PAD) * n));
      for (let i = i0; i < i1 && i < n; i++) a = Math.max(a, shape.hi[i] / shape.peak, -shape.lo[i] / shape.peak);
    }
    g.fillStyle = x < px ? COLOR.ink : COLOR.rest;
    g.fillRect(x, mid - a * half, step - 1, Math.max(1.5, 2 * a * half));
  }
}
/** Under the wave: where it is, the length, and the minutes between them. */
function ruler(g, w, y) {
  const len = P.len(); if (!len) return;
  const step = RANGES.find(s => s / len * (w - 2 * PAD) >= 58) || 7200;
  const say = (words, x, align, color, weight) => { g.font = `${weight} 12px -apple-system,system-ui,sans-serif`; g.fillStyle = color; g.textAlign = align; g.fillText(words, x, y); };
  g.textBaseline = 'alphabetic';
  for (let t = step; t < len; t += step) {
    const x = xOf(t, w); if (x > w - PAD - 58) break;
    if (x > PAD + 58) say(clock(t), x, 'center', COLOR.faint, 500);
  }
  say(clock(P.now()), PAD, 'left', COLOR.ink, 600);
  say(clock(len), w - PAD, 'right', '#ffffff8f', 500);
}
function pin(g, x, t, top, bottom) {
  const c = t.done ? COLOR.dim : hue(t.by), on = t.id === sel, r = on ? 10.5 : 9;
  g.globalAlpha = t.done && !on ? .75 : 1;
  g.fillStyle = c; g.fillRect(x - .5, HEAD / 2, 1, bottom - HEAD / 2);
  g.beginPath(); g.arc(x, HEAD / 2, r, 0, 7); g.fill();
  if (on) { g.lineWidth = 2; g.strokeStyle = '#fff'; g.stroke(); }
  g.fillStyle = '#0b0b0e'; g.font = '700 11px -apple-system,system-ui,sans-serif'; g.textAlign = 'center'; g.textBaseline = 'middle';
  g.fillText(letter(t.by), x, HEAD / 2 + .5); g.globalAlpha = 1;
}
function paint() {
  const c = $('.wave canvas'); if (!c) return;
  const w = c.clientWidth, hh = c.clientHeight, dpr = Math.min(3, devicePixelRatio || 2);
  if (!w) return;
  if (c.width !== Math.round(w * dpr) || c.height !== Math.round(hh * dpr)) { c.width = Math.round(w * dpr); c.height = Math.round(hh * dpr); }
  const g = c.getContext('2d'); g.setTransform(dpr, 0, 0, dpr, 0, 0); g.clearRect(0, 0, w, hh);
  const low = hh - 24, timed = threads.filter(t => t.at != null);
  for (const t of timed) if (t.until) { g.fillStyle = (t.done ? COLOR.dim : hue(t.by)) + (t.id === sel ? '4d' : '26'); g.fillRect(xOf(t.at / 1000, w), HEAD, Math.max(2, xOf(t.until / 1000, w) - xOf(t.at / 1000, w)), low - HEAD); }
  bars(g, w, HEAD, low); ruler(g, w, hh - 5);
  if (range) {
    const [a, b] = mark(), xa = xOf(a, w), xb = xOf(b, w);
    g.fillStyle = COLOR.accent + '33'; g.fillRect(xa, HEAD, xb - xa, low - HEAD);
    g.fillStyle = COLOR.accent; for (const x of [xa, xb]) { g.fillRect(x - 1, HEAD - 6, 2, low - HEAD + 6); g.beginPath(); g.arc(x, HEAD - 6, 5.5, 0, 7); g.fill(); }
  }
  timed.filter(t => t.id !== sel).concat(timed.filter(t => t.id === sel)).forEach(t => pin(g, xOf(t.at / 1000, w), t, HEAD, low));
  const px = xOf(P.now(), w);
  g.fillStyle = COLOR.accent; g.fillRect(px - 1, HEAD - 2, 2, low - HEAD + 4);
  for (const y of [HEAD - 2, low + 2]) { g.beginPath(); g.arc(px, y, 3, 0, 7); g.fill(); }
  document.querySelectorAll('.secs u').forEach((u, i) => { const s = sections()[i]; if (s) u.style.width = Math.max(0, Math.min(1, (P.now() - s.at) / (s.end - s.at))) * 100 + '%'; });
  times();
}
const mark = () => { const b = range.b ?? Math.max(range.a, P.now()); return [Math.min(range.a, b), Math.max(range.a, b)]; };
let said = '';
function times() {
  const s = clock(P.now()), key = s + P.len() + (range ? mark().map(clock) : '') + sel;
  if (key === said) return; said = key;
  const here = section(P.now());
  document.querySelectorAll('.secs button').forEach((b, i) => b.classList.toggle('on', sections()[i] === here));
  hint();
}
/** Touching the wave: drag to move, press a pin for its note; with Range on, drag marks the range. */
function hands(c) {
  let held = null;
  const at = e => { const r = c.getBoundingClientRect(); return [e.clientX - r.x, e.clientY - r.y, r.width]; };
  const move = e => {
    const [x, , w] = at(e), t = tOf(x, w);
    if (held.edge) { range[held.edge] = t; if (held.edge === 'b' && !P.playing()) P.seek(t); }
    else if (held.mark) { if (Math.abs(x - held.x) > 4) { range.a = held.t; range.b = t; } }
    else P.seek(t);
    paint();
  };
  c.onpointerdown = e => {
    if (!P.len()) return;
    const [x, y, w] = at(e);
    held = { x, y, t: tOf(x, w), id: e.pointerId };
    const near = y < HEAD + 8 && threads.filter(t => t.at != null).map(t => [Math.abs(xOf(t.at / 1000, w) - x), t]).sort((a, b) => a[0] - b[0])[0];
    if (range) {
      const [a, b] = mark(), da = Math.abs(xOf(a, w) - x), db = Math.abs(xOf(b, w) - x);
      range = { a, b };
      if (Math.min(da, db) < 24) held.edge = da < db ? 'a' : 'b'; else held.mark = true;
    } else if (near && near[0] < 20) { held = null; choose(near[1], true); return; }
    try { c.setPointerCapture(e.pointerId); } catch { /* gone already */ }
    if (!range) move(e); else paint();
  };
  c.onpointermove = e => { if (held && e.pointerId === held.id) move(e); };
  c.onpointerup = e => { if (held && held.mark && Math.abs(at(e)[0] - held.x) <= 4) P.seek(held.t); held = null; bar(); };
  c.onpointercancel = () => { held = null; };
}
const SHORT = [[/^intro/i, 'IN'], [/^outro/i, 'OUT'], [/^pre/i, 'PC'], [/^(verse|vs)/i, 'VS'], [/^chorus/i, 'CH'], [/^bridge/i, 'BR'], [/^inst/i, 'INS'], [/^solo/i, 'SO'], [/^refrain/i, 'RF']];
/** A section's name as short as musicians write it, for a strip with little room: Verse 2 is VS 2. */
function brief(name) {
  const known = SHORT.find(k => k[0].test(name)), n = (name.match(/\d+\s*$/) || [''])[0].trim();
  return ((known ? known[1] : [...name].slice(0, 2).join('').toUpperCase()) + (n ? ' ' + n : '')).trim();
}
// Prefer the song's own colours. WAV cues may carry just a name.
function sectionColour(s) {
  if (Array.isArray(s.rgb) && s.rgb.length === 3 && s.rgb.every(v => Number.isInteger(v) && v >= 0 && v <= 255))
    return 'rgb(' + s.rgb.join(',') + ')';
  const palette = { IN: '#33506f', VS: '#1f6b52', CH: '#2b57a8', BR: '#6b4bb0', OUT: '#33506f', PC: '#84632d', SO: '#a94f61' };
  return palette[brief(s.name || '').split(' ')[0]] || '#536476';
}
/** The song's parts: under the wave when there is room, beside the thumb on a phone. */
function strip() {
  document.querySelectorAll('.secs').forEach(x => x.remove());
  const all = sections(), len = P.len(), home = wide.matches ? $('.wave') : $('.bar'); if (!all.length || !len || !home) return;
  const el = h('.secs', {}, ...all.map(s => h('button', { style: `--section:${sectionColour(s)};left:${s.at / len * 100}%;width:calc(${(s.end - s.at) / len * 100}% - 3px)`, 'aria-label': `${s.name || 'Section'} at ${clock(s.at)}`, title: s.name, onclick: () => P.seek(s.at) }, h('span', {}, s.name), h('u'))));
  if (wide.matches) home.append(el); else home.insertBefore(el, $('.tr'));
  const names = [...el.querySelectorAll('span')], over = (t, room) => t.offsetWidth > t.parentNode.clientWidth - room;
  if (names.some(t => over(t, 4))) {
    el.classList.add('brief');
    names.forEach((t, i) => { t.textContent = brief(all[i].name); if (over(t, i === all.length - 1 ? -10 : 0)) t.textContent = ''; });
  }
}
async function loadShape(f) {
  let j = null;
  try { j = await ask('/peaks?' + q(f)); } catch { /* the time line stays, without its wave */ }
  if (!same(f, ver)) return;
  if (j) {
    j.peak = Math.max(24, ...j.hi, ...j.lo.map(x => -x));
    j.sections = (j.sections || []).map((s, i, a) => ({ ...s, end: a[i + 1] ? a[i + 1].at : j.seconds })).filter(s => s.end > s.at);
  }
  shape = j;
  strip(); said = ''; bar(); paint();
}

// ── notes ────────────────────────────────────────────────────────────────

let threads = [], review = null, sel = null, reply = null, edit = null, showDone = true, loaded = false;
let pinned = null;   // where the note being written points, once writing starts
let whole = false;   // the note being written is about all of it
let page = 0;        // the PDF page on screen
const byTime = (a, b) => (a.at ?? -1) - (b.at ?? -1) || a.created - b.created;
const target = () => cur && (stack(cur)[0]);   // approval is for the newest version; a note is for the one on screen

async function loadNotes(quiet) {
  if (!D.comments || !cur) return;
  const mine = cur, all = stack(cur);
  try {
    const got = await Promise.all(all.map(f => ask('/comments?' + q(f)).then(j => j.threads.map(t => ({ ...t, file: f, old: t.version !== j.version || f !== all[0] ? 'v' + f.v : '' })).concat(j.review && f === all[0] ? [{ review: j.review }] : []))));
    if (!same(mine, cur)) return;
    const next = got.flat(), key = JSON.stringify([next.map(t => ({ ...t, file: 0 }))]);
    if (quiet && key === loadNotes.key) return;
    loadNotes.key = key;
    review = (next.find(t => t.review) || {}).review || null;
    threads = next.filter(t => t.id).sort(byTime);
    loaded = true;
    const row = target(); if (row) { row.open = threads.filter(t => !t.done).length; row.notes = threads.length; row.review = review; }
    if (!(quiet && (reply || edit))) notes();
    paint(); bar(); banner(); if (many()) side();
  } catch (e) { if (!quiet) { loaded = true; notes(e.message); } }
}
function choose(t, scroll) {
  sel = t.id;
  if (t.at != null) { P.seek(t.at / 1000); if (P.el && !P.playing()) P.start(); }
  if (t.page != null) { const p = document.querySelectorAll('.pages img')[t.page]; if (p) p.scrollIntoView({ block: 'start', behavior: 'smooth' }); }
  notes(); paint();
  if (scroll) { const el = $(`[data-id="${CSS.escape(t.id)}"]`); if (el) el.scrollIntoView({ block: 'nearest', behavior: 'smooth' }); }
}
const place = t => t.at != null ? clock(t.at / 1000) + (t.until ? '–' + clock(t.until / 1000) : '') : t.page != null ? 'Page ' + (t.page + 1) : '';
const body = (t, x) => ({ part: t.file.part, path: t.file.path, id: x.id });
function act(run) { return async e => { const b = e.currentTarget; b.disabled = true; try { await run(); await loadNotes(); } catch (err) { notes(err.message, run); } finally { b.disabled = false; } }; }

function own(t, x) {
  if (!x.mine || Date.now() - x.created > 15 * MIN) return [];
  return [h('button', { onclick: () => { edit = x.id; reply = null; notes(); } }, 'Edit'),
    h('button', { onclick: act(() => ask('/comments/delete', body(t, x))) }, 'Delete')];
}
function editor(value, words, send, close) {
  const ta = area(value, words, () => go()), err = h('.err', { hidden: true });
  const go = async () => {
    const v = ta.value.trim(); if (!v) return;
    btn.disabled = true;
    try { if (await send(v) !== false) { close(); await loadNotes(); } } catch (e) { err.textContent = e.message; err.hidden = false; }
    btn.disabled = false;
  };
  const btn = h('button.send.go', { 'aria-label': 'Send', onclick: go }, ic('send', 21));
  setTimeout(() => { ta.focus({ preventScroll: true }); ta.setSelectionRange(ta.value.length, ta.value.length); grow(ta); ta.scrollIntoView({ block: 'center' }); }, 20);
  return h('div', {}, err, h('.ed', {}, h('.in', {}, ta), btn), h('.ac', {}, h('button', { onclick: () => { close(); notes(); } }, 'Cancel')));
}
function said1(t, x, root) {
  const text = edit === x.id
    ? editor(x.body, 'Edit', v => ask('/comments/edit', { ...body(t, x), body: v }), () => { edit = null; })
    : h('.x', {}, x.body);
  const acts = edit === x.id ? [] : own(t, x);
  if (root && D.comments) acts.unshift(h('button', { onclick: () => { reply = t.id; edit = null; notes(); } }, 'Reply'));
  return [h('.h', {}, h('span.who', {}, x.by + (x.member ? '' : ' (guest)')), root && place(t) && h('button.t', { onclick: e => { e.stopPropagation(); choose(t); } }, place(t)), root && t.old && h('i', {}, t.old), h('span', {}, when(x.created) + (x.edited ? ', edited' : ''))), text, acts.length > 0 && h('.ac', {}, ...acts)];
}
function thread(t) {
  const answer = reply === t.id && editor('', `Reply to ${t.by}`, async v => {
    const n = await name(); if (!n) return false;
    await ask('/comments', { part: t.file.part, path: t.file.path, parent: t.id, name: n, body: v });
  }, () => { reply = null; });
  return h('.cm' + (t.done ? '.done' : '') + (t.id === sel ? '.now' : ''), { 'data-id': t.id, onclick: e => { if (!e.target.closest('button,textarea,a') && !getSelection().toString()) choose(t); } },
    av(t.by), h('.w', {}, ...said1(t, t, true), ...t.replies.map(x => h('.re', {}, av(x.by), h('.w', {}, ...said1(t, x, false)))), answer),
    h('button.k', { 'aria-label': t.done ? 'Not done' : 'Done', 'aria-pressed': String(t.done), onclick: act(() => ask('/comments/done', { ...body(t, t), done: !t.done })) }, ic('ok', 23)));
}
function notes(err) {
  const el = $('.notes'); if (!el) return;
  const done = threads.filter(t => t.done).length, open = threads.length - done;
  const list = threads.filter(t => showDone || !t.done);
  if (loaded || !D.comments) $('.main').classList.toggle('quiet', !threads.length);
  el.replaceChildren(...[h('.nh', {}, h('span', {}, !loaded ? '' : !threads.length ? '' : open === 1 ? '1 note' : open + ' notes'),
    done > 0 && h('button', { onclick: () => { showDone = !showDone; notes(); } }, showDone ? `Hide ${done} done` : `Show ${done} done`)),
    err && h('.err', { role: 'alert' }, err), ...list.map(thread)].filter(Boolean));
}

// ── the bar: write, play, approve ────────────────────────────────────────

function area(value, words, send) {
  const ta = h('textarea', { rows: 1, maxlength: 4000, placeholder: words, 'aria-label': words, enterkeyhint: 'send', oninput: () => grow(ta), onkeydown: e => { if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) { e.preventDefault(); send(); } } });
  ta.value = value;
  return ta;
}
const grow = ta => { ta.style.height = 'auto'; const n = ta.scrollHeight; if (n) { ta.style.height = Math.min(154, n) + 'px'; ta.style.overflowY = n > 154 ? 'auto' : 'hidden'; } };
const timed = () => D.left == null && ver && (ver.media === 'audio' || ver.media === 'video') && ver.ok;
function where() {
  if (whole) return null;
  if (timed()) { if (range) { const [a, b] = mark(); return { at: a, until: b }; } return { at: pinned ?? P.now() }; }
  if (ver && ver.media === 'pdf') return { page: pinned ?? page };
  return null;
}
const spot = w => !w ? '' : w.page != null ? 'page ' + (w.page + 1) : w.until != null && w.until - w.at >= .5 ? clock(w.at) + '–' + clock(w.until) : clock(w.at);
function hint() {
  const ta = $('#say'), at = $('.in .at'); if (!ta) return;
  const s = spot(where());
  ta.placeholder = range && range.b == null ? `From ${clock(range.a)} to ${clock(Math.max(range.a, P.now()))}` : s ? (s[0] === 'p' ? 'Note on ' : 'Note at ') + s : 'Leave a note';
  $('.bar .send').classList.toggle('go', !!ta.value.trim());
  at.hidden = !(ta.value || document.activeElement === ta) || !s;
  if (!at.hidden) at.firstChild.textContent = (s[0] === 'p' ? 'On ' : 'At ') + s;
}
async function send() {
  const ta = $('#say'), text = ta.value.trim(), w = where(), f = ver;
  if (!text) return ta.focus();
  const err = $('.bar .err'); err.hidden = true;
  const n = await name(); if (!n) return;
  const btn = $('.bar .send'); btn.disabled = true;
  const out = { part: f.part, path: f.path, name: n, body: text };
  if (w && w.page != null) out.page = w.page;
  if (w && w.at != null) { out.at_ms = Math.round(w.at * 1000); if (w.until != null && w.until - w.at >= .5) out.until_ms = Math.round(w.until * 1000); }
  try {
    const { id } = await ask('/comments', out);
    ta.value = ''; grow(ta); range = null; pinned = null; whole = false; sel = id; ta.blur();
    await loadNotes(); bar();
    const el = $(`[data-id="${CSS.escape(id)}"]`); if (el) el.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
  } catch (e) { err.textContent = e.message; err.hidden = false; }
  btn.disabled = false; hint();
}
function writer() {
  const ta = area('', 'Leave a note', send); ta.id = 'say';
  ta.onfocus = () => { if (pinned == null && !whole) pinned = timed() ? P.now() : ver && ver.media === 'pdf' ? page : null; document.body.classList.toggle('typing', touch.matches); hint(); size_(); };
  ta.onblur = () => setTimeout(() => { if (document.activeElement === ta) return; document.body.classList.remove('typing'); if (!ta.value) { pinned = null; whole = false; } hint(); size_(); }, 120);
  ta.oninput = () => { grow(ta); hint(); size_(); };
  const keep = e => e.preventDefault();   // the keyboard stays up
  return h('.wr', {}, h('button.rg', { hidden: true, 'aria-label': 'Note on a range', onpointerdown: keep, onclick: () => { range = range ? null : { a: P.now(), b: null }; whole = false; pinned = null; bar(); paint(); hint(); } }, 'Range'),
    h('.in', {}, h('.at', { hidden: true }, h('span'), h('button', { 'aria-label': 'About all of it', onpointerdown: keep, onclick: () => { whole = true; range = null; pinned = null; bar(); paint(); hint(); } }, ic('x', 15))), ta),
    h('button.send', { 'aria-label': 'Send', onpointerdown: keep, onclick: send }, ic('send', 21)));
}
function transport() {
  const b = (k, words, on, cls, size = 24) => h('button' + (cls || ''), { 'aria-label': words, title: words, onclick: on }, ic(k, size)), hop = stops().length > 0;
  return [b('b10', 'Back 10 seconds', () => P.seek(P.now() - 10), '', 25), hop && b('prev', sections().length ? 'Previous section' : 'Previous note', () => jump(-1), '.mid', 30),
    b(P.playing() ? 'pause' : 'play', P.playing() ? 'Pause' : 'Play', P.toggle, '.pl', 42),
    hop ? b('skip', sections().length ? 'Next section' : 'Next note', () => jump(1), '.mid', 30) : b('f10', 'Forward 10 seconds', () => P.seek(P.now() + 10), '', 25),
    b('loop', 'Loop', () => { loop = !loop; bar(); }, loop ? '.on' : '')].filter(Boolean);
}
async function decide(state) {
  const f = target();
  if (state === 'changes' && !threads.some(t => !t.done && !t.old)) { const ta = $('#say'); ta.placeholder = 'Say what to change first'; ta.focus(); return; }
  const n = await name(); if (!n) return;
  const sure = state === '' || await sheet((d, done) => d.append(
    h('h2', {}, state === 'approved' ? `Approve ${f.name}?` : `Ask for changes on ${f.name}?`), h('p', { style: 'color:var(--ink-2)' }, `${D.by || 'The sender'} will be told.`),
    h('.two', {}, h('button.pill', { onclick: () => done(false) }, 'Cancel'), h('button.pill.go', { onclick: () => done(true) }, state === 'approved' ? 'Approve' : 'Ask for changes'))));
  if (!sure) return;
  const err = $('.bar .err');
  try { review = await ask('/review', { part: f.part, path: f.path, name: n, state }); err.hidden = true; loadNotes.key = ''; await loadNotes(); }
  catch (e) { err.textContent = e.message; err.hidden = false; size_(); }
}
/** Draws what changes in the bar; the box being written in stays as it is. */
function bar() {
  const el = $('.bar'); if (!el) return;
  const t = $('.tr'), rg = $('.rg');
  if (rg) { rg.hidden = !timed(); rg.classList.toggle('on', !!range); }
  t.hidden = !timed(); if (timed()) t.replaceChildren(...transport());
  el.hidden = !cur || (!D.comments && t.hidden);
  size_();
}
function size_() { const el = $('.bar'); document.documentElement.style.setProperty('--bar', (el && !el.hidden ? el.offsetHeight : 0) + 'px'); }
function banner() {
  const el = $('.vd'); if (!el) return;
  if (!same(ver, target())) {   // an older one: only what was said about it
    const r = ver && ver.review;
    return el.replaceChildren(...[r && h('.verdict' + (r.state === 'approved' ? '' : '.changes'), {}, r.state === 'approved' && ic('ok', 19), h('span', {}, verdictWords(r)))].filter(Boolean));
  }
  const asks = D.approve && D.comments && cur, older = cur && stack(cur).slice(1).find(f => f.review && f.review.state === 'approved');
  el.replaceChildren(...[review ? h('.verdict' + (review.state === 'approved' ? '' : '.changes'), {}, review.state === 'approved' && ic('ok', 19), h('span', {}, verdictWords(review)), D.approve && h('button', { onclick: () => decide('') }, 'Undo'))
    : asks && h('div', {}, older && h('.verdict.older', {}, 'New version, not yet approved'),
      h('.ap', {}, h('button.pill.go', { onclick: () => decide('approved') }, ic('ok', 19), 'Approve'), h('button.pill', { onclick: () => decide('changes') }, 'Ask for changes')))].filter(Boolean));
}

// ── one file on screen ───────────────────────────────────────────────────

function look(f) {
  if (!f.ok) return h('.other', {}, 'On a computer that’s off');
  if (D.left != null && f.media === 'image') return h('.look', {}, h('img', { src: url('thumb', f, '&w=1024'), alt: f.name }));
  if (D.left != null && ['audio', 'video', 'text'].includes(f.media)) return h('.other', {}, 'Download to open this file. This link has a download limit.');
  switch (f.media) {
    case 'image': { const img = h('img', { src: url('file', f, '&inline=1'), alt: f.name }); img.onerror = () => { img.onerror = null; img.src = url('thumb', f, '&w=1024'); }; return h('.look', {}, img); }
    case 'pdf': return pdf(f);
    case 'text': { const p = h('pre.text', {}, ''); fetch(url('file', f, '&inline=1'), { headers: { range: 'bytes=0-262143' } }).then(r => r.ok ? r.text() : '').then(t => { p.textContent = t; }); return p; }
    default: return !many() && D.download ? h('div') : h('.other', {}, ic('other', 40), D.download ? h('a.pill.go', { href: url('file', f), download: '' }, ic('down', 19), `Download (${size(f.size)})`) : 'This file cannot be shown here');
  }
}
function pdf(f) {
  const box = h('.pages');
  ask('/pages?' + q(f)).then(({ pages }) => {
    if (!same(f, ver)) return;
    const w = Math.min(2000, Math.round(Math.min(920, box.clientWidth || 390) * Math.min(3, devicePixelRatio || 2)));
    box.append(...pages.map((p, i) => h('img', { src: url('page', f, `&n=${i}&w=${w}`), loading: i ? 'lazy' : 'eager', decoding: 'async', alt: `Page ${i + 1}`, 'data-n': String(i), style: `aspect-ratio:${p.w}/${p.h}` })));
    const seen = new IntersectionObserver(es => { for (const e of es) if (e.isIntersecting) { page = +e.target.dataset.n; hint(); } }, { rootMargin: '-45% 0px -45% 0px' });
    [...box.children].forEach(x => seen.observe(x));
  }).catch(e => box.replaceChildren(h('.other', {}, e.message)));
  return box;
}
function wave() {
  const c = h('canvas', { role: 'slider', tabIndex: 0, 'aria-label': 'Position', onkeydown: e => { const d = { ArrowLeft: -5, ArrowRight: 5 }[e.key]; if (d) { e.preventDefault(); e.stopPropagation(); P.seek(P.now() + d); } } });
  hands(c); new ResizeObserver(paint).observe(c);
  return h('.wave', {}, c, h('.cannot.say', { hidden: true, style: 'padding:8px 16px 0' }, 'This browser cannot play this kind of file.'));
}
/** The open file, whole: its head, what it looks or sounds like, its notes. */
function item(play, was) {
  const el = $('.main'); if (!el || !cur) return;
  if (P.el) { P.el.onplay = P.el.onpause = null; P.el.pause(); P.el.removeAttribute('src'); P.el.load(); }
  document.querySelectorAll('.secs').forEach(x => x.remove());
  P.el = null; shape = null; range = null; said = '';
  const f = ver, all = stack(cur), i = shown.findIndex(x => same(x, cur)), other = d => shown.slice().map((_, k) => shown[(i + d * (k + 1) + shown.length * 9) % shown.length]).find(x => x.ok);
  const get = D.download && f.ok, beside = timed() || (D.approve && D.comments);   // one bright button a page
  if (timed()) P.el = player(f, was);
  const head = many()
    ? h('.it', {}, h('button.round.back', { 'aria-label': 'All files', onclick: () => history.back() }, ic('back', 22)), h('h2', { title: f.name }, f.name),
      h('.caps', {}, h('button.icon', { 'aria-label': 'Previous file', onclick: () => open(other(-1), P.playing()) }, ic('back', 19)), h('button.icon', { 'aria-label': 'Next file', onclick: () => open(other(1), P.playing()) }, ic('next', 19)),
        get && h('a.icon', { href: url('file', f), download: '', 'aria-label': 'Download ' + f.name }, ic('down', 20))))
    : h('div', {}, top_(),
      get && !beside && h('a.big', { href: url('file', f), download: '', style: 'margin:0 0 16px' }, ic('down', 20), `Download (${size(f.size)})`));
  const versions = all.length > 1 && h('.vs', { role: 'group', 'aria-label': 'Version' }, ...all.map(x => h('button' + (same(x, f) ? '.on' : ''), { 'aria-pressed': String(same(x, f)), title: x.name, onclick: () => { if (same(x, ver)) return; const w = { t: P.now(), on: P.playing() }; ver = x; item(false, w); } }, 'v' + x.v)));
  const alone = !many() && get && beside && h('a.plain', { href: url('file', f), download: '', 'aria-label': 'Download ' + f.name }, ic('down', 20), 'Download');
  const tools = (versions || alone) && h('.do', {}, ...[versions, alone].filter(Boolean));
  el.replaceChildren(...[head, tools, !timed() && h('.vd'), timed() && f.media === 'video' && h('.look', {}, P.el), timed() ? wave() : look(f), timed() && h('.vd'), h('.notes')].filter(Boolean));
  el.classList.toggle('listening', timed() && f.media === 'audio');
  if (f.media === 'video' && P.el) P.el.onclick = P.toggle;
  notes(); banner(); bar(); paint();
  if (timed()) loadShape(f);
  if (play && P.el) P.start();
}
function open(f, play, quiet) {
  if (!f) return;
  const first = !cur;
  cur = f; ver = f; threads = []; review = f.review || null; sel = null; reply = edit = null; loaded = false; loadNotes.key = ''; page = 0; whole = false; pinned = null;
  const ta = $('#say'); if (ta) { ta.value = ''; grow(ta); }
  if (many()) {
    document.body.classList.add('open');
    const to = '#' + encodeURIComponent(f.part + ':' + f.path);
    if (!quiet) { if (first || !document.body.dataset.open) history.pushState(1, '', to); else history.replaceState(1, '', to); }
    document.body.dataset.open = '1';
    if (!wide.matches) scrollTo(0, 0);
  }
  item(play); side(); loadNotes();
}
/** Back to the list (a phone's back button, or a changed address). */
function follow() {
  const id = fragment(), f = shown.find(x => x.part + ':' + x.path === id);
  if (f) return same(f, cur) || open(f, false, true);
  if (!many()) return;
  if (wide.matches) return;
  document.body.classList.remove('open'); delete document.body.dataset.open;
  if (P.el) P.el.pause();
  cur = ver = null; side(); bar();
}

function build() {
  take(D);
  document.body.classList.add(many() || !shown.length ? 'many' : 'one');
  app.replaceChildren(...[(many() || !shown.length) && h('aside.side'), h('main.main')].filter(Boolean));
  document.body.append(h('.bar', { hidden: true }, h('.err', { hidden: true, role: 'alert' }), D.comments && writer(), h('.tr')));
  if (many() || !shown.length) {
    side();
    const id = fragment(), f = shown.find(x => x.part + ':' + x.path === id) || (wide.matches && shown.find(x => x.ok && x.media === 'audio') || wide.matches && shown.find(x => x.ok));
    if (f) open(f, false, true);
  } else open(shown[0], false, true);
}
async function again() {
  if (document.hidden) return;
  loadNotes(true);
  const was = JSON.stringify(D.files.map(f => [f.path, f.ok, f.version, f.stack]));
  try {
    const next = await ask('/data');
    const now = JSON.stringify(next.files.map(f => [f.path, f.ok, f.version, f.stack]));
    if (was === now) { if (picking) return; const keep = target(), seen = keep && [keep.open, keep.notes, keep.review]; take(next); const t = target(); if (t && seen) [t.open, t.notes, t.review] = seen; side(); return; }
    if (P.playing() || document.activeElement === $('#say') || reply || edit) return;
    location.reload();
  } catch { /* the next look may get through */ }
}
addEventListener('popstate', follow);
addEventListener('hashchange', follow);
addEventListener('resize', () => { strip(); paint(); size_(); });
document.addEventListener('visibilitychange', () => { if (!document.hidden) again(); });
document.addEventListener('keydown', e => {
  if (e.target.closest('input,textarea,dialog,button,a,[role=button],[role=checkbox]') || e.metaKey || e.ctrlKey || e.altKey || !P.el) return;
  const run = { ' ': P.toggle, ArrowLeft: () => P.seek(P.now() - 5), ArrowRight: () => P.seek(P.now() + 5), l: () => { loop = !loop; bar(); }, r: () => $('.rg') && $('.rg').click(), n: () => $('#say') && $('#say').focus() }[e.key];
  if (run) { e.preventDefault(); run(); }
});
if (window.visualViewport) {
  const kb = () => document.documentElement.style.setProperty('--kb', Math.max(0, Math.round(innerHeight - visualViewport.height - visualViewport.offsetTop)) + 'px');
  visualViewport.addEventListener('resize', kb); visualViewport.addEventListener('scroll', kb);
}
if (app && document.getElementById('data')) { build(); setInterval(again, 20000); }

function fragment() { try { return decodeURIComponent(location.hash.slice(1)); } catch { return ''; } }
