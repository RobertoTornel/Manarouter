// Pins the model-plan gate as the Models page shows it: the account chip row in a model's inline
// detail is where a plan becomes visible per model.
//
// An account naming a provider plan serves only that plan's models (deny entries still win; the
// plan composes with models_allow/models_deny). What is pinned here:
//
//   * an account on a plan whose models include this model shows the plan id on its chip;
//   * an account on a plan that does NOT include this model reads as not eligible, with the
//     plan named in the title text;
//   * an account naming no plan is unchanged.
//
// No jsdom (the panel has no dependencies): the same element stub as account-billing.test.mjs.
//
// Run: node --test panel/test/model-plan-eligibility.test.mjs

import test from 'node:test';
import assert from 'node:assert/strict';

function makeEl(tag) {
  const el = {
    nodeType: 1,
    tagName: String(tag).toUpperCase(),
    attrs: {},
    children: [],
    dataset: {},
    listeners: {},
    className: '',
    id: '',
    textContent: '',
    value: '',
    get trimmed() { return String(this.value ?? '').trim(); },
    style: {},
    checked: false,
    disabled: false,
    hidden: false,
    isConnected: true,
    classList: {
      add() {},
      remove() {},
      toggle(name, force) {
        const on = force === undefined ? !String(el.className).split(/\s+/).includes(name) : Boolean(force);
        const parts = String(el.className).split(/\s+/).filter(Boolean);
        const at = parts.indexOf(name);
        if (on && at === -1) parts.push(name);
        if (!on && at !== -1) parts.splice(at, 1);
        el.className = parts.join(' ');
      },
      contains(c) { return String(el.className).split(/\s+/).includes(c); },
    },
    closest(selector) {
      // Comma-separated selector list, as the view uses it. An empty class list must not match
      // (String.includes('') is always true, which would swallow every click).
      const parts = String(selector).split(',').map((s) => s.trim());
      const matches = (node) => parts.some((part) => {
        if (!part) return false;
        if (part.startsWith('.')) return String(node.className ?? '').split(/\s+/).includes(part.slice(1));
        if (part.startsWith('[')) {
          const attrMatch = /^\[([\w-]+)(?:="([^"]*)")?\]$/.exec(part);
          if (!attrMatch) return false;
          const actual = attrMatch[1].startsWith('data-')
            ? node.dataset?.[attrMatch[1].slice(5)] : node.getAttribute?.(attrMatch[1]);
          return attrMatch[2] === undefined ? actual != null : String(actual ?? '') === attrMatch[2];
        }
        return node.tagName === part.toUpperCase();
      });
      let node = el;
      while (node) {
        if (matches(node)) return node;
        node = node.parent;
      }
      return null;
    },
    setAttribute(k, v) {
      el.attrs[k] = String(v);
      if (k === 'class') el.className = String(v);
      if (k === 'id') el.id = String(v);
      if (k === 'value') el.value = String(v);
    },
    getAttribute(k) { return Object.hasOwn(el.attrs, k) ? el.attrs[k] : null; },
    removeAttribute(k) { delete el.attrs[k]; },
    addEventListener(type, fn) { (el.listeners[type] ||= []).push(fn); },
    removeEventListener() {},
    append(...kids) { for (const kid of kids) { if (kid) kid.parent = el; el.children.push(kid); } },
    appendChild(kid) { kid.parent = el; el.children.push(kid); return kid; },
    prepend(...kids) { for (const kid of kids) { if (kid) kid.parent = el; el.children.unshift(kid); } },
    replaceChildren(...kids) {
      el.children = kids.filter((kid) => kid != null);
      for (const kid of el.children) if (kid && typeof kid === 'object') kid.parent = el;
    },
    after(node) {
      const parent = el.parent;
      if (!parent) return;
      const at = parent.children.indexOf(el);
      parent.children.splice(at + 1, 0, node);
      if (node && typeof node === 'object') node.parent = parent;
    },
    remove() {
      const parent = el.parent;
      if (!parent) return;
      const at = parent.children.indexOf(el);
      if (at !== -1) parent.children.splice(at, 1);
      el.parent = null;
    },
    focus() {},
    select() {},
    scrollIntoView() {},
    contains(node) {
      if (node === el) return true;
      return el.children.some((kid) => kid && kid.nodeType === 1 && typeof kid.contains === 'function' && kid.contains(node));
    },
    querySelector(sel) { return queryAll(el, sel)[0] ?? null; },
    querySelectorAll(sel) { return queryAll(el, sel); },
  };
  return el;
}

// The stub's selector support: descendant form ("tbody tr[data-key=...]"), the quoted
// attribute form openDetail relies on, plus the plain tag/.class/[attr] forms the rest of
// the view uses. dataset and attrs are kept separately, so data-* routes through dataset.
function matchesCompound(node, sel) {
  if (!node || node.nodeType !== 1) return false;
  const quoted = /^([\w-]+)?\[([\w-]+)="([^"]*)"\]$/.exec(sel);
  if (quoted) {
    const tag = quoted[1] ?? '';
    if (tag && node.tagName !== tag.toUpperCase()) return false;
    const actual = quoted[2].startsWith('data-') ? node.dataset?.[quoted[2].slice(5)] : node.getAttribute?.(quoted[2]);
    return String(actual ?? '') === quoted[3];
  }
  const attrMatch = /^([\w-]+)?\[([\w-]+)(?:="([^"]*)")?\]$/.exec(sel);
  if (attrMatch) {
    const tag = attrMatch[1] ?? '';
    if (tag && node.tagName !== tag.toUpperCase()) return false;
    if (attrMatch[3] === undefined) {
      const actual = attrMatch[2].startsWith('data-') ? node.dataset?.[attrMatch[2].slice(5)] : node.getAttribute?.(attrMatch[2]);
      return actual != null;
    }
    const actual = attrMatch[2] === 'class' ? node.className : node.getAttribute?.(attrMatch[2]);
    return String(actual ?? '') === attrMatch[3];
  }
  if (sel.startsWith('.')) return String(node.className ?? '').split(/\s+/).includes(sel.slice(1));
  if (/^[\w-]+$/.test(sel)) return node.tagName === sel.toUpperCase();
  return false;
}

function selectorMatches(node, selector) {
  if (!node || node.nodeType !== 1) return false;
  const sel = selector.trim();
  if (sel.includes(',') || sel.includes(' > ')) return false;
  const parts = sel.split(/\s+/);
  if (parts.length > 1) {
    if (!matchesCompound(node, parts[parts.length - 1])) return false;
    let parent = node.parent;
    for (let i = parts.length - 2; i >= 0; i -= 1) {
      while (parent && !matchesCompound(parent, parts[i])) parent = parent.parent;
      if (!parent) return false;
      parent = parent.parent;
    }
    return true;
  }
  return matchesCompound(node, sel);
}

function queryAll(node, selector) {
  const out = [];
  const walk = (n) => {
    for (const kid of n.children) {
      if (kid && selectorMatches(kid, selector)) out.push(kid);
      if (kid && kid.nodeType === 1) walk(kid);
    }
  };
  walk(node);
  return out;
}

// ------------------------------------------------------------------ globals

globalThis.document = {
  createElement: makeEl,
  createElementNS: (_ns, tag) => makeEl(tag),
  createTextNode: (text) => ({ nodeType: 3, textContent: String(text) }),
  body: makeEl('body'),
  documentElement: makeEl('html'),
  activeElement: null,
  addEventListener() {},
  querySelector(sel) { return queryAll(this.body, sel)[0] ?? null; },
  querySelectorAll(sel) { return queryAll(this.body, sel); },
};
globalThis.CSS = { escape: (value) => String(value).replace(/["\\]/g, '\\$&') };
globalThis.window = { addEventListener() {}, open() {} };
globalThis.requestAnimationFrame = (cb) => { cb(0); return 0; };
globalThis.localStorage = { getItem: () => null, setItem() {}, removeItem() {} };
globalThis.performance = { now: () => 0 };

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));
const flush = async (times = 12) => { for (let i = 0; i < times; i += 1) await settle(); };

// ------------------------------------------------------------------ helpers

function textOf(node) {
  if (!node || typeof node !== 'object') return String(node ?? '');
  if (node.nodeType === 3) return String(node.textContent ?? '');
  let out = typeof node.textContent === 'string' ? node.textContent : '';
  for (const kid of node.children ?? []) out += textOf(kid);
  return out;
}

const PLANS = [
  { id: 'free', models: ['claude-haiku-*'] },
  { id: 'pro', models: ['claude-*', 'gpt-5'] },
];

function providerWith(account) {
  return {
    id: 'acme',
    label: 'acme label',
    dialect: 'open-ai',
    enabled: true,
    model_plans: PLANS,
    accounts: [account],
    models: [
      { id: 'claude-opus-4-7' },
      { id: 'claude-haiku-4' },
    ],
  };
}

async function mountModels(provider, onModelId) {
  const fetchCalls = [];
  globalThis.fetch = async (url, init = {}) => {
    fetchCalls.push({ url: String(url), method: init.method ?? 'GET' });
    return { ok: true, status: 200, json: async () => ({}) };
  };

  const { renderModels } = await import('../view-models.js');
  const toasts = { success: [], error: [], warning: [] };
  const mount = makeEl('div');
  const ctx = {
    loadProviders: async () => [provider],
    toast: {
      success: (m) => toasts.success.push(m),
      error: (m) => toasts.error.push(m),
      warning: (m) => toasts.warning.push(m),
    },
    confirm: async () => true,
    navigate() {},
    onHealth: (cb) => { cb({ snapshot: { digest: '1111111111111111' } }); return () => {}; },
  };

  await renderModels(mount, ctx);
  await flush();
  document.body.appendChild(mount);

  // Open the detail for one model row: the row click is what openDetail listens to.
  // Model rows carry their key in dataset.key (provider/model) and the model id in their text.
  const rows = queryAll(mount, 'TR').filter((tr) => String(tr.className ?? '').includes('models-row'));
  const target = rows.find((tr) => textOf(tr).includes(onModelId));
  assert.ok(target, `a row for ${onModelId} should exist`);
  target.listeners.click[0]({ target });
  await flush();

  return { mount, toasts, fetchCalls };
}

// ------------------------------------------------------------------ tests

test('an account whose plan includes the model shows the plan id on its chip', async () => {
  const { mount } = await mountModels(providerWith({
    id: 'acme-main', label: 'main', enabled: true, model_plan: 'free',
  }), 'claude-haiku-4');
  const text = textOf(mount);
  assert.match(text, /main · free/, 'the billing plan still reads');
  assert.match(text, /free/, 'and the catalogue plan is mentioned');
  assert.doesNotMatch(text, /main · not eligible/, 'the account stays eligible');
});

test('an account whose plan excludes the model reads as not eligible and names the plan', async () => {
  const { mount } = await mountModels(providerWith({
    id: 'acme-main', label: 'main', enabled: true, model_plan: 'free',
  }), 'claude-opus-4-7');
  const text = textOf(mount);
  assert.match(text, /main · not eligible/, 'the chip names the account as not eligible');
  assert.match(text, /plan free has no such model/, 'the plan is named with the reason');
});

test('an account naming no plan is unchanged', async () => {
  const { mount } = await mountModels(providerWith({
    id: 'acme-main', label: 'main', enabled: true,
  }), 'claude-opus-4-7');
  const text = textOf(mount);
  assert.match(text, /main · free/, 'no plan means every model stays eligible');
  assert.doesNotMatch(text, /plan free has no such model/);
  assert.doesNotMatch(text, /catalogue plan/);
});
