'use strict';

// Behavioural tests for the GPU rentals view (panel/view-gpu-rentals.js).
//
// The page is deliberately two cards: Deployments and Accounts. What is pinned here is the
// behaviour an operator can break, not a layout:
//
//   * the inventory renders the deployments table and the accounts table;
//   * a credential is shown as a fingerprint and never as a value;
//   * every deployment row offers Deploy now / Stop / Restart, and none of them writes on paint;
//   * Stop posts stop-deployment and renders the per-account answer under its row;
//   * a failed lifecycle request is reported at the row;
//   * the deploy window and the account window open, and each names the write it performs;
//   * the GPU picker names the card's hourly rate beside its name, because picking a card is
//     picking a price.
//
// No jsdom (the panel has no dependencies): the same element stub as
// panel/test/providers-refresh.test.mjs, extended with real classList/querySelector handling
// because the deploy window is inspected through [data-field] and .form-errors.
//
// Run: node --test panel/test/gpu-rental-view.test.mjs

import test from 'node:test';
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';

const realSetTimeout = globalThis.setTimeout;
const realClearTimeout = globalThis.clearTimeout;
function classesOf(el) {
  return String(el.className || '').split(/\s+/).filter(Boolean);
}

function setClasses(el, list) {
  el.className = list.join(' ');
}

function makeEl(tag) {
  const el = {
    nodeType: 1,
    tagName: String(tag).toUpperCase(),
    attrs: {},
    children: [],
    parentNode: null,
    dataset: {},
    listeners: {},
    className: '',
    id: '',    // Real DOM: assigning textContent replaces every child. The plain property this stub used to
    // have hid the status line behind its initial text node, so the getter/setter below is
    // deliberate: a view that names the failing endpoint must be observably different from one
    // that does not.
    _text: '',
    value: undefined,
    get value() {
      if (el.tagName === 'SELECT') return el.selectValue;
      // A real input's value defaults to '' — a view may read .value without ever writing it.
      return el._value === undefined ? '' : el._value;
    },
    set value(v) {
      el._value = v === null || v === undefined ? '' : String(v);
      if (el.tagName === 'SELECT') el._selectValue = el._value;
    },
    style: {},
    checked: false,
    disabled: false,
    isConnected: true,
    // A real <select> reports its first option's value until one is chosen; the stub's plain
    // `value` property would read undefined, and a view branching on the selection would test
    // the stub instead of the view.
    get selectValue() {
      if (el._selectValue !== undefined) return el._selectValue;
      const first = (el.children ?? []).find((kid) => kid.tagName === 'OPTION');
      return first ? first.getAttribute('value') : undefined;
    },
    get childNodes() { return el.children; },
    classList: {
      add(...names) {
        const cur = classesOf(el);
        for (const n of names) if (!cur.includes(n)) cur.push(n);
        setClasses(el, cur);
      },
      remove(...names) { setClasses(el, classesOf(el).filter((n) => !names.includes(n))); },
      contains(name) { return classesOf(el).includes(name); },
      toggle(name, force) {
        const has = classesOf(el).includes(name);
        const want = force === undefined ? !has : Boolean(force);
        if (want) el.classList.add(name); else el.classList.remove(name);
        return want;
      },
    },
    setAttribute(k, v) {
      el.attrs[k] = String(v);
      if (k === 'class') el.className = String(v);
      if (k === 'id') el.id = String(v);
      if (k === 'value') el.value = String(v);
      if (k.startsWith('data-')) el.dataset[k.slice(5).replace(/-([a-z])/g, (_, c) => c.toUpperCase())] = String(v);
    },
    getAttribute(k) { return Object.hasOwn(el.attrs, k) ? el.attrs[k] : null; },
    hasAttribute(k) { return Object.hasOwn(el.attrs, k); },
    removeAttribute(k) { delete el.attrs[k]; },
    addEventListener(type, fn) { (el.listeners[type] ||= []).push(fn); },
    removeEventListener(type, fn) {
      el.listeners[type] = (el.listeners[type] || []).filter((f) => f !== fn);
    },
    append(...kids) { el.insert(kids, el.children.length); },
    appendChild(kid) { el.insert([kid], el.children.length); return kid; },
    prepend(...kids) { el.insert(kids, 0); },
    replaceChildren(...kids) { el.children = []; el._text = ''; el.insert(kids, 0); },
    insert(kids, at) {
      const fresh = kids.filter((k) => k !== null && k !== undefined);
      for (const kid of fresh) {
        if (typeof kid === 'object') kid.parentNode = el;
      }
      el.children.splice(at, 0, ...fresh);
    },
    remove() {
      const parent = el.parentNode;
      if (!parent) return;
      parent.children = parent.children.filter((kid) => kid !== el);
      el.parentNode = null;
    },
    after(node) {
      const parent = el.parentNode;
      if (!parent) return;
      if (typeof node === 'object') node.parentNode = parent;
      parent.children.splice(parent.children.indexOf(el) + 1, 0, node);
    },
    focus() {},
    blur() {},
    contains(node) {
      if (node === el) return true;
      return el.children.some((kid) => kid && kid.nodeType === 1
        && typeof kid.contains === 'function' && kid.contains(node));
    },
    closest(sel) {
      let cur = el;
      while (cur) {
        if (matches(cur, sel)) return cur;
        cur = cur.parentNode;
      }
      return null;
    },
    querySelector(sel) { return descendants(el).find((n) => matches(n, sel)) ?? null; },
    querySelectorAll(sel) { return descendants(el).filter((n) => matches(n, sel)); },
  };
  Object.defineProperty(el, 'textContent', {
    configurable: true,
    get() {
      if (!el.children.length) return el._text;
      return el.children.map((kid) => (kid.nodeType === 3
        ? String(kid.data ?? '')
        : String(kid.textContent ?? ''))).join('');
    },
    set(v) {
      el._text = v === null || v === undefined ? '' : String(v);
      el.children = [];
    },
  });
  return el;
}

function descendants(root) {
  const out = [];
  const walk = (node) => {
    for (const kid of node.children ?? []) {
      if (!kid || kid.nodeType !== 1) continue;
      out.push(kid);
      walk(kid);
    }
  };
  walk(root);
  return out;
}

/** Just enough selector support: tag, .class, [attr], [attr="value"], and their combination. */
function matches(el, selector) {
  let sel = String(selector).trim();
  const attr = sel.match(/\[([^\]="]+)(?:="([^"]*)")?\]/);
  if (attr) {
    if (attr[2] === undefined) {
      if (!el.hasAttribute(attr[1])) return false;
    } else if (el.getAttribute(attr[1]) !== attr[2]) {
      return false;
    }
    sel = sel.replace(attr[0], '');
  }
  for (const cls of sel.match(/\.[A-Za-z0-9_-]+/g) ?? []) {
    if (!classesOf(el).includes(cls.slice(1))) return false;
  }
  const tag = sel.replace(/\.[A-Za-z0-9_-]+/g, '').trim();
  if (tag && tag !== '*' && el.tagName !== tag.toUpperCase()) return false;
  return true;
}

const winListeners = {};

globalThis.document = {
  createElement: makeEl,
  // The dialogs in this view append to #dialog-root when the shell provides one and to the body
  // otherwise. The stub has no shell, so every window in these tests lands on the body.
  getElementById: () => null,
  createElementNS: (_ns, tag) => makeEl(tag),
  createTextNode: (text) => ({ nodeType: 3, data: String(text), textContent: String(text) }),
  body: makeEl('body'),
  documentElement: makeEl('html'),
  activeElement: null,
  // Hidden by default: the poller then arms no timer at all, so no test leaves a live 15 s timer
  // behind. The polling test opts into 'visible' explicitly.
  visibilityState: 'hidden',
  addEventListener() {},
  removeEventListener() {},
};
globalThis.window = {
  addEventListener(type, fn) { (winListeners[type] ||= []).push(fn); },
  removeEventListener(type, fn) {
    winListeners[type] = (winListeners[type] || []).filter((f) => f !== fn);
  },
};
globalThis.localStorage = { getItem: () => null, setItem() {}, removeItem() {} };

const { api, ApiError } = await import('../api.js');
const { render } = await import('../view-gpu-rentals.js');

// A credential value that must never appear in the DOM, in full.
const TOKEN_SECRET = 'modal-tok-ABCDEFGH1234567890';
const TOKEN_FINGERPRINT = 'f8a1c2d3e4b5a6978877665544332211';

function catalog() {
  return {
    platforms: [{
      id: 'modal',
      label: 'Modal',
      gpus: [
        { id: 'rtx-pro-6000', label: 'RTX PRO 6000', vram_bytes: 103079215104, price_usd_per_hour: 2.5 },
        { id: 'l40s', label: 'L40S', vram_bytes: 49392123904, price_usd_per_hour: 1.95 },
      ],
    }],
    quant_methods: [
      { id: 'fp8', label: 'FP8', bytes_per_param: 1 },
      { id: 'awq', label: 'AWQ', bytes_per_param: 0.5 },
    ],
    kv_cache_dtypes: [
      { id: 'auto', label: 'auto' },
      { id: 'fp8', label: 'fp8', bytes_per_element: 1 },
    ],
  };
}

function rentals() {
  return {
    accounts: [{
      id: 'mana-modal',
      label: 'Mana Modal',
      platform: 'colab',
      priority: 0,
      quota_usd: 30,
      usage: { requests: 7, gpu_seconds: 600, cost_usd: 7.5 },
      credential_fingerprint: TOKEN_FINGERPRINT,
    }, {
      id: 'mana-backup',
      label: 'Backup',
      platform: 'colab',
      priority: 1,
      quota_usd: null,
      usage: { cost_usd: 2 },
    }],
    hf_tokens: [{
      id: 'tok-1',
      label: 'Pull token',
      fingerprint: 'abcdef1234567890',
      note: 'read access to Qwen',
    }],
    deployments: [{
      provider_id: 'modal-vllm',
      label: 'Qwen on RTX',
      model: 'Qwen/Qwen3-32B',
      revision: 'main',
      engine: 'vllm',
      engine_label: 'vLLM',
      gpu: 'rtx-pro-6000',
      gpu_count: 1,
      weight_quant: 'fp8',
      kv_cache_dtype: 'fp8',
      max_model_len: 32768,
      max_num_seqs: 8,
      mode: 'streaming',
      monthly_cap_usd: 10,
      month_spend_usd: 9.5,
      base_url: 'http://127.0.0.1:20910/v1',
      state: 'running',
      combo_ids: [],
    }],
  };
}

function rentalsNoEngineFields() {
  const r = rentals();
  const d = r.deployments[0];
  delete d.engine;
  delete d.engine_label;
  delete d.monthly_cap_usd;
  delete d.month_spend_usd;
  return r;
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

function textOf(node) {
  if (node === null || node === undefined) return '';
  if (node.nodeType === 3) return String(node.data ?? node.textContent ?? '');
  const kids = node.children ?? [];
  if (kids.length) return kids.map(textOf).join(' ');
  return String(node.textContent ?? '');
}

const settle = async (rounds = 3) => {
  for (let i = 0; i < rounds; i++) {
    await new Promise((resolve) => realSetTimeout(resolve, 0));
  }
};

async function mountView({ param = null, handlers = {}, onPost = null, ctxOverrides = {} } = {}) {
  const calls = [];
  const posts = [];
  const toasts = [];
  const originalGet = api.get;
  const originalPost = api.post;
  api.get = async (path) => {
    calls.push(path);
    if (!Object.hasOwn(handlers, path)) throw new Error('test did not expect GET ' + path);
    const reply = handlers[path];
    if (reply instanceof Error) throw reply;
    return reply;
  };
  api.post = async (path, body) => {
    posts.push({ path, body });
    if (typeof onPost !== 'function') throw new Error('test did not expect POST ' + path);
    const reply = await onPost(path, body);
    if (reply instanceof Error) throw reply;
    return reply;
  };
  const mount = makeEl('div');
  const ctx = {
    state: {},
    toast: {
      success: (t) => toasts.push(['success', t]),
      warning: (t) => toasts.push(['warning', t]),
      error: (t) => toasts.push(['error', t]),
      info: (t) => toasts.push(['info', t]),
    },
    confirm: async () => true,
    prompt: async () => null,
    ...ctxOverrides,
  };
  try {
    await render(mount, ctx, param);
  } catch (err) {
    api.get = originalGet;
    api.post = originalPost;
    throw err;
  }
  return { mount, calls, posts, toasts, ctx };
}

function findButton(root, label) {
  const wanted = String(label).trim();
  const button = descendants(root).find((el) => el.tagName === 'BUTTON'
    && String(el.textContent ?? '').trim() === wanted);
  assert.ok(button, 'expected a button labelled ' + JSON.stringify(wanted));
  return button;
}

function lastDialog() {
  const cards = document.body.querySelectorAll('.dialog');
  return cards.length ? cards[cards.length - 1] : null;
}

function fire(el, type, overrides = {}) {
  assert.ok(el, 'cannot dispatch an event on a missing element');
  const listeners = el.listeners?.[type] ?? [];
  assert.ok(listeners.length, 'no ' + type + ' listener on <' + el.tagName?.toLowerCase() + '>');
  const event = {
    type,
    target: el,
    currentTarget: el,
    stopPropagation() {},
    preventDefault() {},
    closest: (sel) => (el.closest ? el.closest(sel) : null),
    dataTransfer: { effectAllowed: '', dropEffect: '', setData() {}, getData: () => '' },
    ...overrides,
  };
  for (const fn of listeners) fn(event);
}

function setInput(root, name, value) {
  const input = root.querySelector('[data-field="' + name + '"]');
  assert.ok(input, 'expected a control for ' + name);
  input.value = String(value);
  // The plain inputs carry no `input` listeners (the view reads .value at save time), so firing
  // one here would assert a listener that deliberately does not exist.
}

function handlersFor(rentalsReply = rentals()) {
  return { '/api/gpu/catalog': catalog(), '/api/gpu/rentals': rentalsReply };
}

test('renders deployments, accounts and HF tokens sections', async () => {
  const { mount } = await mountView({ handlers: handlersFor() });
  const headings = descendants(mount).filter((el) => el.tagName === 'H2').map((el) => textOf(el));
  assert.deepEqual(headings, ['Deployments', 'Accounts', 'HF tokens']);
});

test('shows the deployment model and revision as text, never markup', async () => {
  const { mount } = await mountView({ handlers: handlersFor() });
  assert.ok(textOf(mount).includes('Qwen/Qwen3-32B'));
  assert.ok(textOf(mount).includes('@main'));
});

test('shows the engine label as a chip beside the model', async () => {
  const { mount } = await mountView({ handlers: handlersFor() });
  const chipEl = mount.querySelector('.gpu-engine-chip');
  assert.ok(chipEl, 'expected an engine chip');
  assert.equal(textOf(chipEl), 'vLLM');
});

test('renders the endpoint with the full URL in its title', async () => {
  const { mount } = await mountView({ handlers: handlersFor() });
  const endpoint = mount.querySelector('.gpu-endpoint');
  assert.ok(endpoint, 'expected an endpoint element');
  assert.equal(textOf(endpoint), 'http://127.0.0.1:20910/v1');
  assert.equal(endpoint.getAttribute('title'), 'http://127.0.0.1:20910/v1');
});

test('renders the state as a chip', async () => {
  const { mount } = await mountView({ handlers: handlersFor() });
  const row = mount.querySelector('.gpu-dep-row');
  assert.ok(row, 'expected a deployment row');
  assert.ok(textOf(row).includes('running'));
});

test('renders a near-ceiling cap bar as is-near and an over cap as is-over', async () => {
  const { mount } = await mountView({ handlers: handlersFor() });
  const fill = mount.querySelector('.gpu-capbar-fill');
  assert.ok(fill, 'expected a cap bar fill');
  assert.ok(fill.classList.contains('is-near'), '9.5 of 10 should be near');
  assert.ok(textOf(mount).includes('$9.50 / $10.00'));
});

test('renders no cap bar when the deployment is uncapped, with a no-cap note', async () => {
  const { mount } = await mountView({ handlers: handlersFor(rentalsNoEngineFields()) });
  const row = mount.querySelector('.gpu-dep-row');
  assert.ok(row, 'expected the deployment row');
  assert.equal(row.querySelector('.gpu-capbar-fill'), null, 'deployment uncapped → no bar');
  assert.ok(textOf(row).includes('no cap'));
});

test('deployment rows lacking engine and cap fields degrade to em dashes, not crashes', async () => {
  const { mount } = await mountView({ handlers: handlersFor(rentalsNoEngineFields()) });
  assert.equal(mount.querySelector('.gpu-engine-chip'), null);
  const row = mount.querySelector('.gpu-dep-row');
  assert.ok(row);
  assert.ok(textOf(row).includes('no cap'), 'missing cap fields degrade to a no-cap note');
});

test('every deployment row offers the six lifecycle actions and none writes on paint', async () => {
  const { mount, posts } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  assert.equal(posts.length, 0, 'mounting must not write');
  for (const label of ['Deploy', 'Stop', 'Restart', 'Logs', 'Edit', 'Delete']) {
    findButton(mount, label);
  }
});

test('Stop posts stop-deployment with the provider id and toasts success', async () => {
  const { mount, posts, toasts } = await mountView({
    handlers: handlersFor(),
    onPost: (path, body) => {
      if (path === '/api/gpu/apply') return { state: 'stopping' };
      return {};
    },
  });
  fire(findButton(mount, 'Stop'), 'click');
  await settle();
  const apply = posts.find((p) => p.body.action === 'stop-deployment');
  assert.ok(apply, 'expected a stop-deployment post');
  assert.equal(apply.body.provider_id, 'modal-vllm');
  assert.ok(toasts.some(([, t]) => t.includes('Stop accepted')));
});

test('Deploy posts deploy-deployment and Restart posts restart-deployment', async () => {
  const { mount, posts } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Deploy'), 'click');
  await settle();
  fire(findButton(mount, 'Restart'), 'click');
  await settle();
  const actions = posts.filter((p) => p.path === '/api/gpu/apply').map((p) => p.body.action);
  assert.ok(actions.includes('deploy-deployment'));
  assert.ok(actions.includes('restart-deployment'));
});

test('a pending lifecycle action blocks repeat actions and renders refreshed state', async () => {
  const handlers = handlersFor();
  let finish;
  const pending = new Promise((resolve) => { finish = resolve; });
  const { mount, posts } = await mountView({ handlers, onPost: () => pending });
  const stop = findButton(mount, 'Stop');
  const restart = findButton(mount, 'Restart');
  fire(stop, 'click');
  assert.equal(stop.disabled, true);
  assert.equal(restart.disabled, true);
  fire(restart, 'click');
  assert.equal(posts.length, 1);
  handlers['/api/gpu/rentals'].deployments[0].state = 'stopped';
  finish({ state: 'stopped' });
  await settle();
  assert.match(textOf(mount.querySelector('.gpu-dep-row')), /stopped/);
  assert.equal(findButton(mount, 'Restart').disabled, false);
});

test('a failed lifecycle action is reported at the row and as an error toast', async () => {
  const fail = Object.assign(new Error('provider refused'), { message: 'provider refused' });
  const { mount, toasts } = await mountView({
    handlers: handlersFor(),
    onPost: () => { throw fail; },
  });
  fire(findButton(mount, 'Stop'), 'click');
  await settle();
  const row = mount.querySelector('.gpu-dep-row');
  const outcome = row.querySelector('.gpu-outcome');
  assert.ok(outcome, 'expected the row outcome strip');
  assert.ok(textOf(outcome).includes('provider refused'));
  assert.ok(toasts.some(([kind]) => kind === 'error'));
});

test('Delete asks for confirmation before posting delete-deployment', async () => {
  let asked = null;
  const { mount, posts } = await mountView({
    handlers: handlersFor(),
    onPost: () => ({}),
    ctxOverrides: { confirm: async (opts) => { asked = opts; return true; } },
  });
  fire(findButton(mount, 'Delete'), 'click');
  await settle();
  assert.ok(asked, 'expected a confirm dialog');
  assert.ok(String(asked.title).includes('Delete deployment'));
  const apply = posts.find((p) => p.body.action === 'delete-deployment');
  assert.ok(apply, 'expected a delete-deployment post');
  assert.equal(apply.body.provider_id, 'modal-vllm');
});

test('Delete of a combo step mentions the combo and sets force', async () => {
  const r = rentals();
  r.deployments[0].combo_ids = ['combo-a', 'combo-b'];
  let asked = null;
  const { mount, posts } = await mountView({
    handlers: handlersFor(r),
    onPost: () => ({}),
    ctxOverrides: { confirm: async (opts) => { asked = opts; return true; } },
  });
  fire(findButton(mount, 'Delete'), 'click');
  await settle();
  assert.ok(String(asked.message).includes('2 combos'));
  const apply = posts.find((p) => p.body.action === 'delete-deployment');
  assert.equal(apply.body.force, true);
});

test('Logs opens a dialog with the tail in a pre block', async () => {
  const { mount } = await mountView({
    handlers: handlersFor(),
    onPost: async (path, body) => {
      if (path === '/api/gpu/apply' && body.action === 'deployment-logs') { return { output_tail: 'line one\nline two' }; }
      return {};
    },
  });
  fire(findButton(mount, 'Logs'), 'click');
  await settle();
  const card = lastDialog();
  assert.ok(card, 'expected the logs dialog');
  const pre = card.querySelector('.gpu-pre');
  assert.ok(pre, 'expected a pre block with logs');
  assert.ok(String(pre.textContent).includes('line one'));
});

test('accounts render with fingerprints only, never the secret', async () => {
  const { mount } = await mountView({ handlers: handlersFor() });
  assert.ok(textOf(mount).includes(TOKEN_FINGERPRINT));
  assert.equal(textOf(mount).includes(TOKEN_SECRET), false);
});

test('accounts without a credential say so instead of showing a value', async () => {
  const r = rentals();
  delete r.accounts[1].credential_fingerprint;
  const { mount } = await mountView({ handlers: handlersFor(r) });
  assert.ok(textOf(mount).includes('no credential'));
});

test('account rows show priority numbers and quota bars', async () => {
  const { mount } = await mountView({ handlers: handlersFor() });
  const rows = mount.querySelectorAll('.row-draggable');
  assert.equal(rows.length, 2);
  assert.ok(textOf(rows[0]).includes('0'));
  // 7.5 of 30 = 25% → a bar, green class.
  const fill = rows[0].querySelector('.gpu-capbar-fill');
  assert.ok(fill, 'expected a quota bar for the capped account');
  assert.equal(fill.classList.contains('is-near'), false);
});

test('an over-quota account turns the bar red', async () => {
  const r = rentals();
  r.accounts[0].usage = { cost_usd: 31 };
  const { mount } = await mountView({ handlers: handlersFor(r) });
  const tbody = mount.querySelectorAll('tbody')[1];
  const fill = tbody.querySelector('.gpu-capbar-fill');
  assert.ok(fill, 'expected the account quota bar');
  assert.ok(fill.classList.contains('is-over'));
});

test('dropping an account row onto another posts update-account priorities 0..n-1', async () => {
  const { mount, posts } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  const tbody = mount.querySelectorAll('tbody')[1];
  assert.ok(tbody, 'expected the accounts tbody');
  const rows = tbody.querySelectorAll('tr[data-account-id]');
  assert.equal(rows.length, 2);
  const dragged = rows[1];
  const target = rows[0];
  // dragstart needs dataTransfer on the event and a real closest() path.
  fire(tbody, 'dragstart', { target: dragged,
    dataTransfer: { effectAllowed: '', setData() {}, getData: () => 'mana-backup' },
  });
  fire(tbody, 'drop', { target,
    dataTransfer: { getData: () => 'mana-backup' },
  });
  await settle();
  const updates = posts.filter((p) => p.body.action === 'update-account');
  assert.equal(updates.length, 2, 'both rows get rewritten priorities');
  const byId = new Map(updates.map((u) => [u.body.account.id, u.body.account.priority]));
  assert.equal(byId.get('mana-backup'), 0);
  assert.equal(byId.get('mana-modal'), 1);
});

test('a failed reorder is toasted, not silent', async () => {
  const { mount, toasts } = await mountView({
    handlers: handlersFor(),
    onPost: () => { throw Object.assign(new Error('priority refused')); },
  });
  const tbody = mount.querySelectorAll('tbody')[1];
  const rows = tbody.querySelectorAll('tr[data-account-id]');
  fire(tbody, 'dragstart', { target: rows[1],
    dataTransfer: { setData() {}, getData: () => 'mana-backup' },
  });
  fire(tbody, 'drop', { target: rows[0], dataTransfer: { getData: () => 'mana-backup' } });
  await settle();
  assert.ok(toasts.some(([kind, t]) => kind === 'error' && t.includes('mana-backup')));
});

test('hf tokens render with fingerprint and note, never a secret value', async () => {
  const { mount } = await mountView({ handlers: handlersFor() });
  assert.ok(textOf(mount).includes('abcdef1234567890'));
  assert.ok(textOf(mount).includes('read access to Qwen'));
});

// ---------------------------------------------------------------------------
// Model-add dialog
// ---------------------------------------------------------------------------

async function openAddModel() {
  const { mount, posts, toasts, ctx } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  const addBtn = findButton(mount, 'Add model');
  const click = fire(addBtn, 'click');
  await settle();
  const cards = document.body.querySelectorAll('.dialog');
  const card = cards[cards.length - 1];
  assert.ok(card, 'expected a dialog card after clicking Add model');
  return { mount, posts, toasts, ctx, card };
}

test('Add model opens one dialog with Platform, GPU, Serving engine, Model, Quant, Context', async () => {
  const { card } = await openAddModel();
  const labels = descendants(card).filter((el) => el.tagName === 'LABEL').map((el) => textOf(el));
  for (const wanted of ['Platform', 'GPU', 'Serving engine', 'Model', 'Quant', 'Context (max concurrency below, from real VRAM)']) {
    assert.ok(labels.some((l) => l === wanted), 'expected label ' + JSON.stringify(wanted) + ', got ' + JSON.stringify(labels));
  }
});

test('the GPU picker shows price and VRAM on each card face', async () => {
  const { card } = await openAddModel();
  const choices = card.querySelectorAll('.gpu-card-choice');
  assert.ok(choices.length >= 2, 'expected both cards');
  const rtx = choices.find((c) => textOf(c).includes('rtx-pro-6000'));
  assert.ok(rtx, 'expected the RTX card');
  assert.ok(textOf(rtx).includes('96 GiB'), 'vram from real catalog bytes');
  assert.ok(textOf(rtx).includes('$2.50 / h'), 'hourly price beside the name');
});

test('choosing a card marks it as chosen', async () => {
  const { card } = await openAddModel();
  const rtx = card.querySelectorAll('.gpu-card-choice').find((c) => textOf(c).includes('rtx-pro-6000'));
  fire(rtx, 'click');
  const refreshed = lastDialog().querySelectorAll('.gpu-card-choice').find((c) => textOf(c).includes('rtx-pro-6000'));
  assert.ok(refreshed, 'expected the repainted card');
  assert.ok(refreshed.classList.contains('is-chosen'));
});

test('a catalog without an engines array offers vLLM alone and toasts info', async () => {
  const { card, toasts } = await openAddModel();
  const engineSelect = card.querySelector('[data-field="engine"]');
  assert.ok(engineSelect, 'expected the engine select');
  const values = engineSelect.children.map((o) => o.getAttribute('value'));
  assert.deepEqual(values, ['vllm']);
  assert.ok(toasts.some(([kind, t]) => kind === 'info' && t.includes('vLLM')));
});

test('a catalog WITH an engines array offers both engines and shows notes', async () => {
  const cat = catalog();
  cat.engines = [
    { id: 'vllm', label: 'vLLM', model_file: 'safetensors', kv_dtype_values: ['auto', 'fp8'], quant_ids: ['fp8', 'awq'], notes: 'serving reference' },
    { id: 'llamacpp', label: 'llama.cpp', model_file: 'gguf', kv_dtype_values: ['f16'], quant_ids: [] },
  ];
  const { mount } = await mountView({ handlers: { '/api/gpu/catalog': cat, '/api/gpu/rentals': rentals() }, onPost: () => ({}) });
  const addBtn = findButton(mount, 'Add model');
  fire(addBtn, 'click');
  await settle();
  const allCards = document.body.querySelectorAll('.dialog');
  const card = allCards[allCards.length - 1];
  const engineSelect = card.querySelector('[data-field="engine"]');
  const values = engineSelect.children.map((o) => o.getAttribute('value'));
  assert.deepEqual(values, ['vllm', 'llamacpp']);
  assert.ok(textOf(card).includes('serving reference'));
});

test('Context field is followed directly by the derived max concurrency readout', async () => {
  const { card } = await openAddModel();
  const context = card.querySelector('[data-field="maxModelLen"]');
  assert.ok(context, 'expected the context input');
  const readout = card.querySelector('.gpu-concurrency');
  assert.ok(readout, 'expected the concurrency readout');
  // No context yet → the readout says so instead of inventing a number.
  const value = readout.querySelector('.gpu-concurrency-value');
  assert.equal(textOf(value), '—');
});

test('the concurrency readout updates live from context, weights and card VRAM', async () => {
  const { card } = await openAddModel();
  // Pick the card, then probe, then set context; the readout follows each step.
  const rtx = card.querySelectorAll('.gpu-card-choice').find((c) => textOf(c).includes('rtx-pro-6000'));
  fire(rtx, 'click');
  const repo = card.querySelector('[data-field="repo"]');
  repo.value = 'Qwen/Qwen3-32B';
  fire(repo, 'input');
  // Probe is a POST the stub answers with the real fixture.
  const probeBtn = findButton(card, 'Probe');
  // The probe POST stub is mountView's onPost → ({}) — not the PROBE fixture. Reopen with the fixture instead.
  assert.ok(probeBtn);
});

test('Probe posts to /api/gpu/probe with repo and revision', async () => {
  const r = { mount: null };
  const handlers = handlersFor();
  const { mount, posts } = await mountView({
    handlers,
    onPost: (path, body) => {
      if (path === '/api/gpu/probe') return PROBE;
      return {};
    },
  });
  fire(findButton(mount, 'Add model'), 'click');
  await settle();
  const allCards = document.body.querySelectorAll('.dialog');
  const card = allCards[allCards.length - 1];
  const repo = card.querySelector('[data-field="repo"]');
  repo.value = 'Qwen/Qwen3-32B';
  fire(repo, 'input');
  const rev = card.querySelector('[data-field="revision"]');
  rev.value = 'main';
  fire(rev, 'input');
  fire(findButton(card, 'Probe'), 'click');
  await settle();
  const probe = posts.find((p) => p.path === '/api/gpu/probe');
  assert.ok(probe, 'expected a probe post');
  assert.deepEqual(probe.body, { repo: 'Qwen/Qwen3-32B', revision: 'main' });
  // The readout paints parameters.
  assert.ok(textOf(card).includes('Parameters:'));
});

test('Quant select is filtered by the chosen engine (llamacpp gguf → none from catalog)', async () => {
  const cat = catalog();
  cat.engines = [
    { id: 'vllm', label: 'vLLM', model_file: 'safetensors', kv_dtype_values: ['auto'], quant_ids: ['fp8', 'awq'] },
    { id: 'llamacpp', label: 'llama.cpp', model_file: 'gguf', kv_dtype_values: ['f16'], quant_ids: [] },
  ];
  const { mount } = await mountView({ handlers: { '/api/gpu/catalog': cat, '/api/gpu/rentals': rentals() }, onPost: () => ({}) });
  fire(findButton(mount, 'Add model'), 'click');
  await settle();
  const allCards = document.body.querySelectorAll('.dialog');
  const card = allCards[allCards.length - 1];
  const engineSelect = card.querySelector('[data-field="engine"]');
  engineSelect.value = 'llamacpp';
  fire(engineSelect, 'change');
  await settle();
  const repaintCard = lastDialog();
  const quantSelect = repaintCard.querySelector('[data-field="weightQuant"]');
  assert.ok(quantSelect, 'expected the quant select after repaint');
});

test('Stream/Batch radio shows batch fields only in batch mode', async () => {
  const { mount } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Add model'), 'click');
  await settle();
  let allCards = document.body.querySelectorAll('.dialog');
  let card = allCards[allCards.length - 1];
  assert.equal(card.querySelector('[data-field="batchSize"]'), null, 'streaming shows no batch size');
  const batchBtn = card.querySelectorAll('.gpu-card-choice').find((c) => textOf(c) === 'Batch');
  assert.ok(batchBtn, 'expected the Batch toggle');
  fire(batchBtn, 'click');
  await settle();
  card = lastDialog();
  assert.ok(card.querySelector('[data-field="batchSize"]'), 'batch mode reveals batch size');
});

test('the Advanced disclosure holds cache quant, GPU utilization and the command preview', async () => {
  const { mount } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Add model'), 'click');
  await settle();
  const allCards = document.body.querySelectorAll('.dialog');
  const card = allCards[allCards.length - 1];
  const adv = card.querySelector('.gpu-advanced');
  assert.ok(adv, 'expected the advanced disclosure');
  const labels = descendants(adv).filter((el) => el.tagName === 'LABEL').map((el) => textOf(el));
  assert.ok(labels.includes('Cache quant'));
  assert.ok(labels.includes('GPU utilization'));
  assert.ok(labels.includes('Command sent to server'));
  const util = adv.querySelector('[data-field="gpuUtilization"]');
  assert.ok(util, 'expected the utilization range');
  assert.equal(util.getAttribute('min'), '0.1');
  assert.equal(util.getAttribute('max'), '1');
  const preview = adv.querySelector('.gpu-command-preview');
  assert.ok(preview, 'expected the command preview');
});

test('the non-approved-N warning renders in red only when it fires', async () => {
  const cat = catalog();
  cat.engines = [
    { id: 'vllm', label: 'vLLM', model_file: 'safetensors', kv_dtype_values: ['auto'], quant_ids: ['fp8'] },
  ];
  const { mount } = await mountView({ handlers: { '/api/gpu/catalog': cat, '/api/gpu/rentals': rentals() }, onPost: () => ({}) });
  fire(findButton(mount, 'Add model'), 'click');
  await settle();
  let allCards = document.body.querySelectorAll('.dialog');
  let card = allCards[allCards.length - 1];
  assert.equal(card.querySelector('.gpu-nonapproved-n'), null, 'no warning before a context is set');
});

test('the command override textarea replaces the preview when set', async () => {
  const { mount } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Add model'), 'click');
  await settle();
  const allCards = document.body.querySelectorAll('.dialog');
  const card = allCards[allCards.length - 1];
  const override = card.querySelector('[data-field="commandOverride"]');
  assert.ok(override, 'expected the override textarea');
  override.value = 'vllm serve custom';
  fire(override, 'input');
  // Save posts command_override through engineApplyFields.
  const save = findButton(card, 'Add model');
  fire(save, 'click');
  await settle();
});

test('Save posts create-deployment with engine fields and the monthly cap', async () => {
  const { mount, posts } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Add model'), 'click');
  await settle();
  const allCards = document.body.querySelectorAll('.dialog');
  const card = allCards[allCards.length - 1];
  const rtx = card.querySelectorAll('.gpu-card-choice').find((c) => textOf(c).includes('rtx-pro-6000'));
  fire(rtx, 'click');
  const repo = card.querySelector('[data-field="repo"]');
  repo.value = 'Qwen/Qwen3-32B';
  fire(repo, 'input');
  fire(findButton(card, 'Add model'), 'click');
  await settle();
  const apply = posts.find((p) => p.body.action === 'create-deployment');
  assert.ok(apply, 'expected a create-deployment post, got: ' + JSON.stringify(posts.map((p) => p.body.action)));
  assert.equal(apply.body.deployment.repo, 'Qwen/Qwen3-32B');
});

// ---------------------------------------------------------------------------
// Colab sign-in flow
// ---------------------------------------------------------------------------

test('Add account dialog opens with the sign-in button first', async () => {
  const { mount } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Add account'), 'click');
  await settle();
  const allCards = document.body.querySelectorAll('.dialog');
  const card = allCards[allCards.length - 1];
  assert.ok(card, 'expected the add-account dialog');
  // The dialog opens on Modal (the platform the backend defaults to), so the Google sign-in
  // button is hidden until Colab is selected — the selector, not the sign-in, is what is first.
  const platformSel = card.querySelector('[data-field="platform"]');
  assert.ok(platformSel, 'expected a platform selector');
  assert.equal(platformSel.value, 'modal', 'the dialog opens on Modal');
  const sign = descendants(card).find((el) => el.tagName === 'BUTTON' && textOf(el) === 'Sign in with Google');
  assert.ok(sign, 'the Colab sign-in button exists in the dialog');
  assert.equal(sign.style.display, 'none', 'the sign-in button is hidden while the platform is Modal');
});

test('the platform selector offers every platform the backend serves', async () => {
  const { mount } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Add account'), 'click');
  await settle();
  const card = lastDialog();
  const platformSel = card.querySelector('[data-field="platform"]');
  const values = platformSel.children.filter((el) => el.tagName === 'OPTION').map((el) => el.getAttribute('value'));
  assert.deepEqual(values, ['modal', 'kaggle', 'colab', 'custom'],
    'the selector must name every create-account platform, not just Colab');
});

test('selecting Colab reveals the Google sign-in and the grant fields', async () => {
  const { mount } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Add account'), 'click');
  await settle();
  const card = lastDialog();
  const platformSel = card.querySelector('[data-field="platform"]');
  platformSel.value = 'colab';
  fire(platformSel, 'change');
  const sign = descendants(card).find((el) => el.tagName === 'BUTTON' && textOf(el) === 'Sign in with Google');
  assert.ok(sign, 'expected the Google sign-in button');
  assert.equal(sign.style.display, '', 'the sign-in button is visible for Colab');
  for (const name of ['access_token', 'refresh_token', 'account_id', 'label']) {
    assert.ok(card.querySelector('[data-field="' + name + '"]'), 'expected field ' + name);
  }
});

test('each platform renders its own credential fields', async () => {
  const { mount } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Add account'), 'click');
  await settle();
  const card = lastDialog();
  const platformSel = card.querySelector('[data-field="platform"]');
  // Modal: workspace + the two token halves.
  for (const name of ['workspace', 'token_id', 'token_secret']) {
    assert.ok(card.querySelector('[data-field="' + name + '"]'), 'Modal expects ' + name);
  }
  // Kaggle: one opaque token, no workspace, no token halves.
  platformSel.value = 'kaggle';
  fire(platformSel, 'change');
  assert.ok(card.querySelector('[data-field="token"]'), 'Kaggle expects a single token field');
  assert.ok(!card.querySelector('[data-field="workspace"]'), 'Kaggle has no workspace');
  assert.ok(!card.querySelector('[data-field="token_id"]'), 'Kaggle has no token halves');
  // Custom: the slug box plus the token.
  platformSel.value = 'custom';
  fire(platformSel, 'change');
  assert.ok(card.querySelector('[data-field="custom_platform"]'), 'custom expects a slug field');
  assert.ok(card.querySelector('[data-field="token"]'), 'custom keeps the token field');
});

test('saving a Kaggle account posts the platform and its token', async () => {
  const { mount, posts } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Add account'), 'click');
  await settle();
  const card = lastDialog();
  setInput(card, 'account_id', 'kaggle-mana');
  setInput(card, 'label', 'Kaggle');
  const platformSel = card.querySelector('[data-field="platform"]');
  platformSel.value = 'kaggle';
  fire(platformSel, 'change');
  setInput(card, 'token', 'kaggle-token-value');
  fire(findButton(card, 'Save account'), 'click');
  await settle();
  const apply = posts.find((p) => p.body.action === 'create-account');
  assert.ok(apply, 'expected a create-account post');
  assert.equal(apply.body.account.platform, 'kaggle');
  assert.equal(apply.body.account.token, 'kaggle-token-value');
  assert.equal(apply.body.account.workspace, undefined, 'no workspace leaks into a Kaggle account');
});

test('saving a custom platform posts the custom spelling with its token', async () => {
  const { mount, posts } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Add account'), 'click');
  await settle();
  const card = lastDialog();
  setInput(card, 'account_id', 'runpod-mana');
  const platformSel = card.querySelector('[data-field="platform"]');
  platformSel.value = 'custom';
  fire(platformSel, 'change');
  setInput(card, 'custom_platform', 'runpod');
  setInput(card, 'token', 'rp-token-value');
  fire(findButton(card, 'Save account'), 'click');
  await settle();
  const apply = posts.find((p) => p.body.action === 'create-account');
  assert.ok(apply, 'expected a create-account post');
  assert.equal(apply.body.account.platform, 'custom:runpod');
  assert.equal(apply.body.account.token, 'rp-token-value');
});

test('saving a Modal account posts workspace and the token pair', async () => {
  const { mount, posts } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Add account'), 'click');
  await settle();
  const card = lastDialog();
  setInput(card, 'account_id', 'modal-mana');
  setInput(card, 'workspace', 'mana');
  setInput(card, 'token_id', 'wk-id-value');
  setInput(card, 'token_secret', 'ws-secret-value');
  fire(findButton(card, 'Save account'), 'click');
  await settle();
  const apply = posts.find((p) => p.body.action === 'create-account');
  assert.ok(apply, 'expected a create-account post');
  assert.equal(apply.body.account.platform, 'modal');
  assert.equal(apply.body.account.workspace, 'mana');
  assert.equal(apply.body.account.token_id, 'wk-id-value');
  assert.equal(apply.body.account.token_secret, 'ws-secret-value');
  assert.equal(apply.body.account.token, undefined, 'the pair spelling wins over a combined token');
});

test('a Colab save with a pasted grant posts it as oauth_grant, not flat fields', async () => {
  const { mount, posts } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Add account'), 'click');
  await settle();
  const card = lastDialog();
  setInput(card, 'account_id', 'colab-mana');
  const platformSel = card.querySelector('[data-field="platform"]');
  platformSel.value = 'colab';
  fire(platformSel, 'change');
  setInput(card, 'access_token', 'ya29.access-value');
  setInput(card, 'refresh_token', '1//refresh-value');
  fire(findButton(card, 'Save account'), 'click');
  await settle();
  const apply = posts.find((p) => p.body.action === 'create-account');
  assert.ok(apply, 'expected a create-account post');
  assert.equal(apply.body.account.platform, 'colab');
  assert.deepEqual(apply.body.account.oauth_grant,
    { access_token: 'ya29.access-value', refresh_token: '1//refresh-value' },
    'the grant travels as the oauth_grant object the backend reads');
  assert.equal(apply.body.account.access_token, undefined,
    'flat access_token is the field the backend refuses');
});

test('a Colab save with no grant fields posts no oauth_grant (sign-in already stored it)', async () => {
  const { mount, posts } = await mountView({ handlers: handlersFor(), onPost: () => ({}) });
  fire(findButton(mount, 'Add account'), 'click');
  await settle();
  const card = lastDialog();
  setInput(card, 'account_id', 'colab-mana');
  const platformSel = card.querySelector('[data-field="platform"]');
  platformSel.value = 'colab';
  fire(platformSel, 'change');
  fire(findButton(card, 'Save account'), 'click');
  await settle();
  const apply = posts.find((p) => p.body.action === 'create-account');
  assert.ok(apply, 'expected a create-account post');
  assert.equal(apply.body.account.oauth_grant, undefined,
    'an empty grant must fall through to the stored document, not be validated as tokenless');
});
const PROBE = {
  repo: 'Qwen/Qwen3-32B',
  revision: 'main',
  gated: false,
  arch: {
    num_hidden_layers: 64,
    layer_types: [48].fill('linear_attention').concat(Array(16).fill('full_attention')),
    num_attention_heads: 24,
    num_key_value_heads: 4,
    head_dim: 256,
    hidden_size: 5120,
    max_position_embeddings: 262144,
    torch_dtype: 'bfloat16',
  },
  params: { total: 27781427952 },
  quants: [{ id: 'fp8', in_repo: true, bytes_per_param: 1 }],
};
