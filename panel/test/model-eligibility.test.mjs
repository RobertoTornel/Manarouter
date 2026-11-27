// Pins the per-model "Accounts & billing" section in the models drawer.
//
// The relay picks free accounts before paid ones for every model several of them can serve. The
// drawer is where an operator checks, for one model, which credentials are eligible and what each
// is labelled to cost. What is pinned here:
//
//   * every account of the model's provider renders as a chip;
//   * an account labelled free shows as free, one labelled paid as paid;
//   * a per-model override decides the label for exactly the models its pattern covers;
//   * an account whose allow/deny lists exclude the model reads as not eligible;
//   * an unlabelled account reads as free — the reading the picker gives it.
//
// No jsdom (the panel has no dependencies): the same element stub as account-billing.test.mjs.
//
// Run: node --test panel/test/model-eligibility.test.mjs

import test from 'node:test';
import assert from 'node:assert/strict';

function makeEl(tag) {
  const attrs = {};
  // h() writes `dataset` with Object.assign, and selectors read `data-*` attributes; the stub
  // keeps the two in sync so `tr[data-key=…]` lookups work like a real element's.
  const dataset = new Proxy({}, {
    set(target, prop, value) {
      target[prop] = String(value);
      attrs['data-' + String(prop)] = String(value);
      return true;
    },
    deleteProperty(target, prop) {
      delete target[prop];
      delete attrs['data-' + String(prop)];
      return true;
    },
  });
  const el = {
    nodeType: 1,
    tagName: String(tag).toUpperCase(),
    attrs,
    children: [],
    dataset,
    listeners: {},
    className: '',
    id: '',
    textContent: '',
    value: '',
    style: {},
    checked: false,
    disabled: false,
    hidden: false,
    isConnected: true,
    classList: {
      add() {},
      remove() {},
      toggle() {},
      contains(c) { return String(el.className).split(/\s+/).includes(c); },
    },
    get firstElementChild() { return el.children[0] ?? null; },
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

function selectorMatches(node, selector) {
  if (!node || node.nodeType !== 1) return false;
  const sel = selector.trim();
  if (sel.includes(' > ') || sel.includes(',')) return false;
  const attrMatch = /^([\w-]+)?\[([\w-]+)(?:="([^"]*)")?\]$/.exec(sel);
  if (attrMatch) {
    const tag = attrMatch[1] ?? '';
    const attrKey = attrMatch[2];
    if (tag && node.tagName !== tag.toUpperCase()) return false;
    if (attrMatch[3] === undefined) return node.getAttribute?.(attrKey) != null;
    const actual = attrKey === 'class' ? node.className : node.getAttribute?.(attrKey);
    return String(actual ?? '') === attrMatch[3];
  }
  if (sel.startsWith('.')) return String(node.className ?? '').split(/\s+/).includes(sel.slice(1));
  if (/^[\w-]+$/.test(sel)) return node.tagName === sel.toUpperCase();
  return false;
}

function queryAll(node, selector) {
  const out = [];
  // The view asks for 'tbody tr[data-key=...]'; the stub walks every descendant anyway, so the
  // 'tbody ' prefix is dropped rather than modelled as a real ancestor chain.
  selector = String(selector).replace(/^tbody\s+/, '');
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

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));
const flush = async (times = 12) => { for (let i = 0; i < times; i += 1) await settle(); };

// ------------------------------------------------------------------ helpers

/** All text under a node, since the stub does not aggregate textContent. */
function textOf(node) {
  if (!node || typeof node !== 'object') return String(node ?? '');
  if (node.nodeType === 3) return String(node.textContent ?? '');
  let out = typeof node.textContent === 'string' ? node.textContent : '';
  for (const kid of node.children ?? []) out += textOf(kid);
  return out;
}

function providerWithAccounts(accounts) {
  return {
    id: 'acme',
    label: 'acme label',
    dialect: 'open-ai',
    enabled: true,
    accounts,
    models: [{ id: 'claude-opus-4-7' }, { id: 'gpt-5' }],
  };
}

async function mountModels(accounts) {
  globalThis.fetch = async () => ({ ok: true, status: 200, json: async () => ({}) });

  const { renderModels } = await import('../view-models.js');
  const mount = makeEl('div');
  const ctx = {
    loadProviders: async () => [providerWithAccounts(accounts)],
    onHealth: (cb) => { cb({ snapshot: { digest: '1111111111111111' } }); return () => {}; },
    toast: { success() {}, error() {}, warning() {} },
    confirm: async () => true,
  };

  await renderModels(mount, ctx);
  await flush();
  document.body.appendChild(mount);
  return mount;
}

/** Open the detail drawer for the row whose model id is `modelId`. */
async function openDetail(mount, modelId) {
  const row = queryAll(mount, 'tr').find((tr) => textOf(tr).includes(modelId)
    && String(tr.className).includes('models-row'));
  assert.ok(row, `a row for ${modelId} should exist`);
  row.listeners.keydown[0]({ target: row, key: 'Enter', preventDefault() {} });
  await flush();
  const detail = queryAll(mount, '.model-inline-detail')[0];
  assert.ok(detail, 'the detail drawer should open');
  const sections = queryAll(detail, '.model-inline-section');
  const section = sections.find((s) => textOf(s).startsWith('Accounts & billing'));
  assert.ok(section, 'the drawer should carry an Accounts & billing section');
  return section;
}

// ------------------------------------------------------------------ tests

test('accounts render with their plan labels, free first in meaning', async () => {
  const accounts = [
    { id: 'a-free', label: 'free one', billing_plan: 'free' },
    { id: 'a-paid', label: 'paid one', billing_plan: 'paid' },
    { id: 'a-quiet', label: 'quiet one' },
  ];
  const section = await openDetail(await mountModels(accounts), 'claude-opus-4-7');
  const text = textOf(section);
  assert.match(text, /free one · free/);
  assert.match(text, /paid one · paid/);
  assert.match(text, /quiet one · free/, 'unlabelled reads as free');
});

test('a per-model override decides the label for exactly the models it covers', async () => {
  const accounts = [
    { id: 'hybrid', label: 'hybrid', billing_plan: 'paid', model_billing: { 'claude-*': 'free' } },
  ];
  const claude = await openDetail(await mountModels(accounts), 'claude-opus-4-7');
  assert.match(textOf(claude), /hybrid · free/);

  const gpt = await openDetail(await mountModels(accounts), 'gpt-5');
  assert.match(textOf(gpt), /hybrid · paid/);
});

test('an account the model lists exclude reads as not eligible', async () => {
  const accounts = [
    { id: 'a-free', label: 'free one', models_allow: ['gpt-5'] },
    { id: 'a-blocked', label: 'blocked one', models_deny: ['claude-*'] },
    { id: 'a-open', label: 'open one' },
  ];
  const section = await openDetail(await mountModels(accounts), 'claude-opus-4-7');
  const text = textOf(section);
  assert.match(text, /free one · not eligible/);
  assert.match(text, /blocked one · not eligible/);
  assert.match(text, /open one · free/, 'an account with no lists serves every model');
});
