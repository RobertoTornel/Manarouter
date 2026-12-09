// Pins the billing editor in the provider accounts table.
//
// The relay picks free accounts before paid ones for every model several of them can serve, and
// this cell is the only place an operator says what the picker may not guess from the wire. What
// is pinned here:
//
//   * the account table has a Billing column;
//   * an unlabelled account says "free (unlabelled)" — the reading the picker gives it;
//   * the account-wide plan and per-model overrides render as text (never markup);
//   * the inline editor round-trips through PUT /api/providers/{id}/accounts/{account_id} with the
//     rest of the account echoed back untouched;
//   * the per-model field parses `model=billing` pairs, and a malformed pair is refused with a
//     toast and no request;
//   * clearing both fields sends `billing_plan: null` and an empty per-model map, not absent keys.
//
// No jsdom (the panel has no dependencies): the same element stub as account-tags.test.mjs.
//
// Run: node --test panel/test/account-billing.test.mjs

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
    value: undefined,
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

function findByAriaLabel(node, label) {
  if (!node || node.nodeType !== 1) return null;
  if (node.tagName === 'BUTTON' && String(node.getAttribute('aria-label') ?? '').startsWith(label)) return node;
  for (const kid of node.children) {
    const hit = findByAriaLabel(kid, label);
    if (hit) return hit;
  }
  return null;
}

/** The first BUTTON under `node` whose visible text is exactly `text`. */
function buttonText(node, text) {
  if (!node || node.nodeType !== 1) return null;
  if (node.tagName === 'BUTTON' && textOf(node).trim() === text) return node;
  for (const kid of node.children ?? []) {
    const hit = buttonText(kid, text);
    if (hit) return hit;
  }
  return null;
}

function billingProvider(accountOverrides = {}) {
  return {
    id: 'acme',
    label: 'acme label',
    dialect: 'open-ai',
    enabled: true,
    accounts: [{ id: 'acme-main', label: 'main', enabled: true, tags: [], ...accountOverrides }],
    models: [{ id: 'model-a' }],
  };
}

async function mountBilling(accountOverrides = {}, onRequest = null) {
  const calls = [];
  globalThis.fetch = async (url, init = {}) => {
    calls.push({ url: String(url), method: init.method ?? 'GET', body: init.body });
    if (onRequest) return onRequest({ url: String(url), method: init.method ?? 'GET' });
    return { ok: true, status: 200, json: async () => ({}) };
  };

  const { renderProviders } = await import('../view-providers.js');
  const toasts = { success: [], error: [], warning: [] };
  const mount = makeEl('div');
  const ctx = {
    loadProviders: async () => [billingProvider(accountOverrides)],
    onHealth: (cb) => { cb({ snapshot: { digest: '1111111111111111' } }); return () => {}; },
    toast: {
      success: (m) => toasts.success.push(m),
      error: (m) => toasts.error.push(m),
      warning: (m) => toasts.warning.push(m),
    },
    confirm: async () => true,
  };

  await renderProviders(mount, ctx);
  await settle();
  document.body.appendChild(mount);

  const row = queryAll(mount, 'TBODY')[0]?.children
    ?.find((tr) => tr?.getAttribute?.('data-provider-id') === 'acme');
  assert.ok(row, 'row for acme should exist');
  row.querySelector('.provider-open').listeners.click[0]({ stopPropagation() {} });
  await flush();

  const body = queryAll(mount, '.drawer-body')[0];
  assert.ok(body, 'the provider detail drawer should be open');
  return { body, calls, toasts, mount };
}

const billingEdits = (calls) => calls.filter((call) => call.method === 'PUT' && call.url.includes('/accounts/'));

// ------------------------------------------------------------------ tests

test('the account table carries a Billing column', async () => {
  const { body } = await mountBilling();
  const heads = queryAll(body, 'th').map((th) => textOf(th).trim());
  assert.ok(heads.includes('Billing'), `expected a Billing column, got ${JSON.stringify(heads)}`);
});

test('an unlabelled account reads as free, and labels render as text', async () => {
  const unlabelled = await mountBilling();
  assert.match(textOf(unlabelled.body), /free \(unlabelled\)/);

  const labelled = await mountBilling({
    billing_plan: 'paid',
    model_billing: { 'claude-*': 'free' },
  });
  const text = textOf(labelled.body);
  assert.match(text, /paid/);
  assert.match(text, /claude-\* free/, 'the per-model override renders next to the plan');
});

test('saving sends the parsed plan and per-model map with the account echoed back', async () => {
  const { body, calls, toasts } = await mountBilling({ billing_plan: 'free' });
  const edit = findByAriaLabel(body, 'Edit billing plan for account acme-main');
  assert.ok(edit, 'the account row should carry its billing editor');

  edit.listeners.click[0]();
  const select = queryAll(body, 'select').find((el) => String(el.getAttribute('aria-label')).startsWith('Billing plan for account'));
  const input = queryAll(body, 'input').find((el) => String(el.getAttribute('aria-label')).startsWith('Per-model billing for account'));
  assert.ok(select && input, 'the editor should open a plan picker and a per-model field');
  assert.equal(select.value, 'free', 'the picker starts from the account plan');
  assert.equal(input.value, '', 'no per-model labels yet');

  select.value = 'paid';
  input.value = ' claude-*=free , o3=paid ';
  buttonText(input.parent, 'Save').listeners.click[0]();
  await flush();

  const put = billingEdits(calls);
  assert.equal(put.length, 1, 'one PUT, not one per pair');
  assert.equal(put[0].url, '/api/providers/acme/accounts/acme-main');
  const sent = JSON.parse(put[0].body);
  assert.equal(sent.billing_plan, 'paid');
  assert.deepEqual(sent.model_billing, { 'claude-*': 'free', o3: 'paid' }, 'trimmed, lower-cased values');
  assert.equal(sent.label, 'main', 'the rest of the account is echoed back untouched');
  assert.deepEqual(sent.tags, []);
  assert.equal(sent.id, 'acme-main');
  assert.deepEqual(toasts.error, []);
  assert.deepEqual(toasts.success, ['Billing plan saved.']);
});

test('clearing both fields sends null and an empty map, not absent keys', async () => {
  const { body, calls, toasts } = await mountBilling({
    billing_plan: 'paid',
    model_billing: { 'claude-*': 'free' },
  });
  findByAriaLabel(body, 'Edit billing plan for account acme-main').listeners.click[0]();
  const select = queryAll(body, 'select')[0];
  const input = queryAll(body, 'input').find((el) => String(el.getAttribute('aria-label')).startsWith('Per-model billing for account'));
  select.value = '';
  input.value = '   ';
  buttonText(input.parent, 'Save').listeners.click[0]();
  await flush();

  const put = billingEdits(calls);
  assert.equal(put.length, 1);
  const sent = JSON.parse(put[0].body);
  assert.equal(sent.billing_plan, null, 'clearing is null, not a missing key');
  assert.deepEqual(sent.model_billing, {});
  assert.deepEqual(toasts.success, ['Billing plan saved.']);
});

test('a malformed per-model pair is refused with a toast and no request', async () => {
  const { body, calls, toasts } = await mountBilling();
  findByAriaLabel(body, 'Edit billing plan for account acme-main').listeners.click[0]();
  const input = queryAll(body, 'input').find((el) => String(el.getAttribute('aria-label')).startsWith('Per-model billing for account'));
  input.value = 'claude-*';
  buttonText(input.parent, 'Save').listeners.click[0]();
  await flush();

  assert.equal(billingEdits(calls).length, 0, 'nothing is sent');
  assert.equal(toasts.error.length, 1);
  assert.match(String(toasts.error[0]), /not a model=billing pair/);
  assert.deepEqual(toasts.success, []);
});

test('a failed save keeps the editor open and reports the server message', async () => {
  const { body, toasts } = await mountBilling({}, () => ({
    ok: false,
    status: 400,
    json: async () => ({ error: { code: 'config_parse', message: 'the account could not be read' } }),
  }));
  findByAriaLabel(body, 'Edit billing plan for account acme-main').listeners.click[0]();
  const input = queryAll(body, 'input').find((el) => String(el.getAttribute('aria-label')).startsWith('Per-model billing for account'));
  input.value = 'o3=paid';
  buttonText(input.parent, 'Save').listeners.click[0]();
  await flush();

  assert.equal(toasts.error.length, 1, 'the failure must be reported');
  assert.match(String(toasts.error[0]), /could not save the account billing plan/i);
  assert.ok(queryAll(body, 'input').some((el) => el.value === 'o3=paid'), 'the typed text is not lost');
});
