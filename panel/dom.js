let uid = 0;

export function h(tag, attrs = null, ...children) {
  const el = document.createElement(tag);
  if (attrs) {
    for (const [k, v] of Object.entries(attrs)) {
      if (v === null || v === undefined || v === false) continue;
      if (k === 'class') el.className = v;
      else if (k === 'text') el.textContent = v;
      else if (k === 'dataset') Object.assign(el.dataset, v);
      else if (k.startsWith('on') && typeof v === 'function') el.addEventListener(k.slice(2), v);
      else if (v === true) el.setAttribute(k, '');
      else el.setAttribute(k, String(v));
    }
  }
  appendChildren(el, children);
  return el;
}

function appendChildren(el, kids) {
  for (const c of kids.flat(Infinity)) {
    if (c === null || c === undefined || c === false || c === '') continue;
    el.append(c.nodeType ? c : document.createTextNode(String(c)));
  }
}

export function clear(el) {
  el.replaceChildren();
  return el;
}

const ICON_PATHS = {
  plus: 'M8 3v10M3 8h10',
  x: 'M4 4l8 8M12 4l-8 8',
  trash: 'M3 5h10M6.5 5V3.5h3V5M5 5l.7 8h4.6L11 5',
  copy: 'M6 6h7v7H6zM3 10V3h7',
  sync: 'M13 8a5 5 0 1 1-1.4-3.5M13.2 2.6v2.6h-2.6',
  up: 'M8 13V3M4 7l4-4 4 4',
  down: 'M8 3v10M4 9l4 4 4-4',
  check: 'M3 8.5l3.5 3.5L13 4.5',
  pencil: 'M4 12l.8-2.8 6.4-6.4a1.4 1.4 0 0 1 2 2L6.8 11.2 4 12z',
  key: 'M6.2 9.8a2.8 2.8 0 1 0-2.4 1.2h1.2M6.2 9.8L13 3m-2.4 1.4l1.6 1.6',
  link: 'M6.5 9.5l3-3M5.4 8.6L4.1 9.9a2.4 2.4 0 0 0 3.4 3.4l1.3-1.3M10.6 7.4l1.3-1.3a2.4 2.4 0 0 0-3.4-3.4L7.2 4',
  play: 'M5 3.5l7 4.5-7 4.5z',
  pin: 'M9.4 2.2H6.6l.5 4.1L4 9.4V11h3.3v3.7L8 16l.7-1.3V11H12V9.4L8.9 6.3z',
  grip: null,
};

export function icon(name) {
  const NS = 'http://www.w3.org/2000/svg';
  const svg = document.createElementNS(NS, 'svg');
  svg.setAttribute('viewBox', '0 0 16 16');
  svg.setAttribute('class', 'i');
  svg.setAttribute('aria-hidden', 'true');
  if (name === 'grip') {
    for (const [cx, cy] of [[5.5, 4], [10.5, 4], [5.5, 8], [10.5, 8], [5.5, 12], [10.5, 12]]) {
      const c = document.createElementNS(NS, 'circle');
      c.setAttribute('cx', String(cx));
      c.setAttribute('cy', String(cy));
      c.setAttribute('r', '1.15');
      c.setAttribute('fill', 'currentColor');
      svg.append(c);
    }
    return svg;
  }
  const p = document.createElementNS(NS, 'path');
  p.setAttribute('d', ICON_PATHS[name] || '');
  p.setAttribute('fill', 'none');
  p.setAttribute('stroke', 'currentColor');
  p.setAttribute('stroke-width', '1.5');
  p.setAttribute('stroke-linecap', 'round');
  p.setAttribute('stroke-linejoin', 'round');
  svg.append(p);
  return svg;
}

export function spinner() {
  const s = icon('sync');
  s.classList.add('spin');
  const span = h('span', { class: 'icon-btn', 'aria-hidden': 'true' }, s);
  span.style.display = 'inline-flex';
  return span;
}

export function chip(text, cls = 'chip-neutral', title = null) {
  return h('span', { class: `chip ${cls}`, title, text });
}

let measureEl = null;
let tipOwner = null;
let helpEventsReady = false;

function ensureHelpEvents() {
  if (helpEventsReady) return;
  helpEventsReady = true;
  const dotFor = (e) => (e.target instanceof Element ? e.target.closest('.help-dot') : null);
  document.addEventListener('pointerover', (e) => { const d = dotFor(e); if (d) positionTip(d); });
  document.addEventListener('focusin', (e) => { const d = dotFor(e); if (d) positionTip(d); });
  document.addEventListener('focusout', (e) => {
    const d = e.target instanceof Element ? e.target.closest('.help-dot') : null;
    if (d && !d.matches(':hover')) tipOwner = null;
  });
  document.addEventListener('pointerout', (e) => {
    const d = dotFor(e);
    if (d && !d.matches(':focus-visible')) tipOwner = null;
  });
  document.addEventListener('scroll', () => { if (tipOwner) positionTip(tipOwner); }, true);
  window.addEventListener('resize', () => { if (tipOwner) positionTip(tipOwner); });
}

function positionTip(dot) {
  const text = dot.getAttribute('data-tip');
  if (!text) return;
  if (!measureEl) {
    measureEl = h('div', { class: 'tip-measure', 'aria-hidden': 'true' });
    document.body.append(measureEl);
  }
  measureEl.textContent = text;
  measureEl.style.direction = getComputedStyle(dot).direction;
  const { width: w, height: hgt } = measureEl.getBoundingClientRect();
  const r = dot.getBoundingClientRect();
  const vw = document.documentElement.clientWidth;
  const vh = document.documentElement.clientHeight;
  const gap = 6;
  const margin = 8;
  let top = r.bottom + gap;
  if (top + hgt > vh - margin) {
    const above = r.top - gap - hgt;
    top = above >= margin ? above : Math.max(margin, vh - margin - hgt);
  }
  const rtl = getComputedStyle(dot).direction === 'rtl';
  let left = rtl ? r.right - w : r.left;
  if (left + w > vw - margin) left = vw - margin - w;
  if (left < margin) left = margin;
  dot.style.setProperty('--tip-top', `${Math.round(top)}px`);
  dot.style.setProperty('--tip-left', `${Math.round(left)}px`);
  dot.dataset.tipSide = top < r.top ? 'above' : 'below';
  tipOwner = dot;
  ensureHelpEvents();
}

function describeInput(input, helpId) {
  const prev = input.getAttribute('aria-describedby');
  input.setAttribute('aria-describedby', prev ? `${prev} ${helpId}` : helpId);
}

function helpAffordance(labelText, help) {
  if (!help) return null;
  ensureHelpEvents();
  const id = `help-${++uid}`;
  const btn = h('button', {
    class: 'help-dot',
    type: 'button',
    'aria-label': `Help: ${labelText}`,
    'aria-describedby': id,
    'data-tip': help,
  }, '?');
  const desc = h('span', { class: 'sr-only', id }, help);
  return { btn, desc, id };
}

export function field(labelText, inputEl, { hint = null, id = null, help = null } = {}) {
  const inputId = id ?? `f-${++uid}`;
  inputEl.id = inputId;
  const label = h('label', { for: inputId }, labelText);
  const aff = helpAffordance(labelText, help);
  const box = h('div', { class: 'field' }, aff ? h('div', { class: 'label-line' }, label, aff.btn) : label, inputEl);
  if (aff) {
    describeInput(inputEl, aff.id);
    box.append(aff.desc);
  }
  if (hint) box.append(h('p', { class: 'hint' }, hint));
  return box;
}

export function toggle(labelText, {
  checked = false,
  id = null,
  help = null,
  hint = null,
  disabled = false,
  onChange = null,
} = {}) {
  const inputId = id ?? `t-${++uid}`;
  const input = h('input', { type: 'checkbox', id: inputId });
  input.checked = Boolean(checked);
  if (disabled) input.disabled = true;
  if (onChange) input.addEventListener('change', onChange);
  const aff = helpAffordance(labelText, help);
  const row = h('div', { class: aff ? 'check-row has-help' : 'check-row' }, input, h('label', { for: inputId }, labelText));
  if (aff) {
    describeInput(input, aff.id);
    row.append(aff.btn, aff.desc);
  }
  if (hint) row.append(h('p', { class: 'hint' }, hint));
  return { input, row };
}

export async function copyText(text) {
  const value = String(text ?? '');
  if (!value) return false;
  try {
    await navigator.clipboard.writeText(value);
    return true;
  } catch {
    try {
      const ta = document.createElement('textarea');
      ta.value = value;
      ta.setAttribute('readonly', '');
      ta.style.position = 'fixed';
      ta.style.top = '-1000px';
      ta.style.opacity = '0';
      document.body.append(ta);
      ta.select();
      const ok = document.execCommand('copy');
      ta.remove();
      return ok;
    } catch {
      return false;
    }
  }
}

export function copyFrom(read, { label = 'Copy', title = null, className = 'btn btn-sm' } = {}) {
  const btn = h('button', { class: className, type: 'button', title }, label);
  btn.addEventListener('click', async () => {
    const ok = await copyText(read());
    btn.textContent = ok ? 'Copied' : 'Copy failed';
    btn.classList.toggle('copy-ok', ok);
    setTimeout(() => {
      btn.textContent = label;
      btn.classList.remove('copy-ok');
    }, 1600);
  });
  return btn;
}

export function copyButton(text, opts = {}) {
  return copyFrom(() => text, opts);
}

export function downloadBlob(content, filename, type = 'application/octet-stream') {
  const url = URL.createObjectURL(new Blob([content], { type }));
  const a = h('a', { href: url, download: filename });
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

export function storedIdList(key) {
  try {
    const parsed = JSON.parse(localStorage.getItem(key) ?? '[]');
    return Array.isArray(parsed) ? parsed.filter((id) => typeof id === 'string' && id) : [];
  } catch {
    return [];
  }
}

export function storeIdList(key, ids) {
  try {
    localStorage.setItem(key, JSON.stringify(ids));
    return true;
  } catch {
    return false;
  }
}

export function errorBlock(err) {
  const box = h('div', { class: 'form-errors', role: 'alert' });
  const verification = verificationLink(err);
  if (verification) {
    box.append(
      h('div', { class: 'verification-cta' },
        h('a', {
          class: 'btn btn-sm btn-primary',
          href: verification.url,
          target: '_blank', rel: 'noopener noreferrer',
        }, 'Open the verification page'),
        h('span', {}, verification.message),
      ),
    );
  }
  box.append(h('strong', {}, err?.message || 'The request failed.'));
  const items = err?.details ?? [];
  if (items.length) box.append(detailsList(items));
  return box;
}

export function verificationLink(err) {
  for (const item of err?.details ?? []) {
    if (!item || typeof item !== 'object') continue;
    if (item.code !== 'oauth_verification_required') continue;
    const raw = item.verification_url ?? item.verificationUrl;
    const url = httpUrl(raw);
    if (url) return { url, message: item.message ?? '' };
  }
  return null;
}

export function httpUrl(value) {
  try {
    const url = new URL(String(value));
    return url.protocol === 'https:' || url.protocol === 'http:' ? url.href : null;
  } catch {
    return null;
  }
}

export function detailsList(items) {
  const ul = h('ul');
  for (const item of items) {
    const { message, field: f } = problemParts(item);
    ul.append(h('li', {}, f ? `${f}: ${message}` : message));
  }
  return ul;
}

export function emptyState(title, hint = null) {
  return h('div', { class: 'empty-state' }, h('div', {}, title), hint ? h('p', {}, hint) : null);
}

export function kv(pairs) {
  const dl = h('dl', { class: 'kv' });
  for (const [k, v] of pairs) {
    dl.append(h('dt', {}, k), h('dd', { class: typeof v === 'string' && looksMono(v) ? 'mono' : '' }, v));
  }
  return dl;
}

function looksMono(s) {
  return /^[A-Za-z0-9._:/-]{6,}$/.test(s);
}

export function problemParts(item) {
  if (typeof item === 'string') return { field: null, message: item };
  if (item && typeof item === 'object') {
    const f = item.field ?? item.path ?? item.param ?? item.key ?? null;
    const m = item.message ?? item.detail ?? item.error ?? (typeof item.toString === 'function' && item.toString !== Object.prototype.toString ? String(item) : 'invalid value');
    return { field: f == null ? null : String(f), message: String(m) };
  }
  return { field: null, message: String(item) };
}

export function fieldMatches(dataField, problemField) {
  if (!problemField) return false;
  if (dataField === problemField) return true;
  const leaf = String(problemField).split(/[.[\]]/).filter(Boolean).pop();
  return leaf != null && dataField === leaf;
}

export function applyFieldErrors(scope, err) {
  clearFieldErrors(scope);
  const box = errorBlock(err);
  for (const item of err?.details ?? []) {
    const { field: f, message } = problemParts(item);
    if (!f) continue;
    const input = [...scope.querySelectorAll('[data-field]')].find((el) => fieldMatches(el.dataset.field, f));
    if (!input) continue;
    input.setAttribute('aria-invalid', 'true');
    const p = h('p', { class: 'field-error' }, message);
    (input.closest('.field') ?? input.parentElement ?? input).after(p);
  }
  scope.prepend(box);
  return box;
}

export function clearFieldErrors(scope) {
  scope.querySelectorAll('.field-error').forEach((el) => el.remove());
  scope.querySelectorAll('[aria-invalid]').forEach((el) => el.removeAttribute('aria-invalid'));
  scope.querySelectorAll('.form-errors').forEach((el) => el.remove());
}

export function formActions(...buttons) {
  return h('div', { class: 'dialog-actions' }, ...buttons);
}
