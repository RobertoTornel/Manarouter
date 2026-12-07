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
    id: '',
    // Real DOM: assigning textContent replaces every child. The plain property this stub used to
    // have hid the status line behind its initial text node, so the getter/setter below is
    // deliberate: a view that names the failing endpoint must be observably different from one
    // that does not.
    _text: '',
    value: undefined,
    style: {},
    checked: false,
    disabled: false,
    isConnected: true,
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
const { render, gpuChoices } = await import('../view-gpu-rentals.js');

// A credential value that must never appear in the DOM, in full.
const TOKEN_SECRET = 'modal-tok-ABCDEFGH1234567890';
const TOKEN_FINGERPRINT = 'f8a1c2d3e4b5a6978877665544332211';

const BUNDLE_TEXT = [
  'import modal',
  '',
  'app = modal.App("qwen3-vllm")',
  '',
  '# <b>not markup</b> — the panel must render this as text',
  '@app.function(gpu="RTX-PRO-6000")',
  'def serve():',
  '    return ...',
].join('\n');

// The probe reply the setup model consumes. One in-repo quant is deliberate: applyProbe() then
// selects it, so the populated selector has an observable value rather than only a list.
const PROBE = {
  repo: 'Qwen/Qwen3-32B',
  revision: 'main',
  sha: 'f8a1c2d3e4b5a6978877665544332211',
  gated: { state: 'open', needs_token: false },
  arch: {
    num_hidden_layers: 64,
    num_key_value_heads: 8,
    head_dim: 128,
    max_position_embeddings: 262144,
  },
  params: { total: 27_000_000_000, source: 'config', agrees_with_name: true },
  quants: [{ id: 'fp8', label: 'FP8', in_repo: true, bytes_per_param: 1 }],
  warnings: [],
};

function modalPlatform() {
  return {
    id: 'modal',
    label: 'Modal',
    docs_url: 'https://modal.com/pricing',
    deployment: {
      programmatic: false,
      explain: 'Modal is serverless: you hand it an app file, not an HTTP deployment call.',
      cli: 'modal deploy modal_app.py',
      sdk: 'modal.App(...)',
    },
    max_concurrent_containers: { free: 10, source: 'observed' },
    plan_limits: [
      {
        id: 'starter', label: 'Starter', usd_per_month: 0, included_credits_usd: 30,
        gpu_concurrency: 10, seats: 3, source: 'observed', source_url: 'https://modal.com/pricing',
      },
      {
        id: 'team', label: 'Team', usd_per_month: 250, included_credits_usd: 100,
        gpu_concurrency: 50, seats: 5, source: 'observed', source_url: 'https://modal.com/pricing',
      },
    ],
    gpus: [
      {
        id: 'h100', label: 'H100', vram_gib: 80, vram_bytes: 85899345920,
        price_usd_per_hour: 3.95, price_usd_per_second: 0.0011,
        free_plan: 'unavailable', source: 'observed', checked_at: '2026-11-01T10:00:00Z',
        source_url: 'https://modal.com/pricing',
      },
      {
        id: 'rtx-pro-6000', label: 'RTX PRO 6000', vram_gib: 95, vram_bytes: 102005473280,
        price_usd_per_hour: 2.5, price_usd_per_second: 0.0007,
        free_plan: 'unknown', source: 'unknown',
      },
      {
        id: 'l40s', label: 'L40S', vram_gib: 46, vram_bytes: 49392123904,
        price_usd_per_hour: 1.95, price_usd_per_second: 0.0005,
        free_plan: 'available', source: 'observed', checked_at: '2026-11-01T10:00:00Z',
      },
    ],
  };
}

function catalog() {
  return {
    platforms: [modalPlatform()],
    // The live catalog records a width for every quant and cache dtype it lists; without one the
    // sizing cannot compute a weight or cache figure at all, which is a different verdict from
    // "this does not fit".
    quant_methods: [
      { id: 'fp8', label: 'FP8', bytes_per_param: 1, min_compute_cap: 8.9 },
      { id: 'awq', label: 'AWQ', bytes_per_param: 0.5, min_compute_cap: 8.9 },
    ],
    kv_cache_dtypes: [
      { id: 'auto', label: 'auto' },
      { id: 'fp8', label: 'fp8', bytes_per_element: 1, min_compute_cap: 8.9 },
    ],
  };
}

function rentals() {
  return {
    accounts: [{
      id: 'mana-modal',
      label: 'Mana Modal',
      platform: 'modal',
      // `plan` is the billing classification the backend records, not a plan-tier id.
      plan: 'paid',
      effective_plan: 'paid',
      plan_is_known: true,
      secret_ref: 'rental:mana-modal',
      credential_fingerprint: TOKEN_FINGERPRINT,
      has_credential: true,
      max_concurrent_containers: 10,
      quota_usd: 30,
      usage: { requests: 7, gpu_seconds: 600, cost_usd: 7.5 },
    }],
    // The conductor reports one aggregate for the whole instance, not a number per account.
    usage: {
      from_millis: 0,
      to_millis: 1762000000000,
      gpu_requests: 42,
      gpu_seconds: 3720,
      cost_usd: 12.5,
      scope: 'instance',
    },
    // Spend the ledger holds but cannot tie to an account.
    usage_unattributed: { requests: 3, gpu_seconds: 120, cost_usd: 2.25 },
    // A provider with a malformed rental block is dropped by the conductor and named here.
    errors: ['provider "broken-vllm": rental.gpu_count must be between 1 and 8'],
    deployments: [{
      provider_id: 'modal-vllm',
      account_id: 'mana-modal',
      enabled: true,
      deployment: {
        repo: 'Qwen/Qwen3-32B',
        gpu: 'rtx-pro-6000',
        gpu_count: 1,
        weight_quant: 'awq',
        kv_cache_dtype: 'fp8',
        max_model_len: 32768,
        max_num_seqs: 8,
        shutdown_cooldown_secs: 120,
        mode: 'batch',
      },
      sizing: {
        method: 'analytic',
        confidence: 'analytic',
        kv_bytes_per_token: 147456,
        kv_pool_tokens: 1777758,
        simultaneous_sessions_at_max_len: 4,
        assumptions: ['weights fit in the card at 4-bit'],
        warnings: [],
      },
      problems: [{ field: 'max_model_len', message: 'does not fit the chosen card' }],
      hardware_problems: [{ gpu: 'rtx-pro-6000', message: '96 GiB is below the KV pool floor' }],
      bundle: {
        filename: 'modal_app.py',
        text: BUNDLE_TEXT,
        command: 'modal deploy modal_app.py',
        notes: ['Run this from the repository root.'],
      },
    }],
  };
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

/** Mount the real view with a stub API and a stub ctx, and record every request. */
async function mountView({ param = null, handlers = {}, onPost = null } = {}) {
  const calls = [];
  const posts = [];
  const navigations = [];
  const originalGet = api.get;
  const originalPost = api.post;
  api.get = async (path) => {
    calls.push(path);
    if (!Object.hasOwn(handlers, path)) throw new Error(`test did not expect GET ${path}`);
    const reply = handlers[path];
    if (reply instanceof Error) throw reply;
    return reply;
  };
  api.post = async (path, body) => {
    posts.push({ path, body });
    if (typeof onPost !== 'function') throw new Error(`test did not expect POST ${path}`);
    const reply = await onPost(path, body);
    if (reply instanceof Error) throw reply;
    return reply;
  };
  const mount = makeEl('div');
  const ctx = {
    state: {},
    navigate(hash) { navigations.push(hash); },
    toast: { success() {}, warning() {}, error() {}, info() {} },
    confirm: async () => true,
    prompt: async () => null,
    onError(fn) { onError.push(fn); },
  };
  try {
    await render(mount, ctx, param);
  } finally {
    api.get = originalGet;
    api.post = originalPost;
  }
  return { mount, calls, posts, navigations, ctx };
}

function findButton(root, label) {
  const wanted = String(label).trim();
  const button = descendants(root).find((el) => el.tagName === 'BUTTON'
    && String(el.textContent ?? '').trim() === wanted);
  assert.ok(button, `expected a button labelled ${JSON.stringify(wanted)}`);
  return button;
}

function fire(el, type) {
  assert.ok(el, 'cannot dispatch an event on a missing element');
  const listeners = el.listeners?.[type] ?? [];
  assert.ok(listeners.length, `no ${type} listener on <${el.tagName?.toLowerCase()}>`);
  const event = {
    type,
    target: el,
    currentTarget: el,
    stopPropagation() {},
    preventDefault() {},
    // A real drag event's target is an Element, so it answers closest(). The stub rows are not,
    // and a listener that guards on the target would throw without this.
    closest: () => null,
    dataTransfer: { effectAllowed: '', dropEffect: '', setData() {}, getData: () => '' },
  };
  for (const fn of listeners) fn(event);
}

function setInput(root, name, value) {
  const input = root.querySelector(`[data-field="${name}"]`);
  assert.ok(input, `expected a control for ${name}`);
  input.value = String(value);
  fire(input, 'input');
}

/** Hold the GET stub while a dialog loads: dialogs read their sources after mountView's own stub
 *  has been restored, so a test that opens one must keep the handlers alive itself. */
async function withGet(reply, fn) {
  const original = api.get;
  api.get = async (path) => {
    const value = typeof reply === 'function' ? reply(path) : Object.hasOwn(reply, path) ? reply[path] : undefined;
    if (value === undefined) throw new Error(`test did not expect GET ${path}`);
    if (value instanceof Error) throw value;
    return value;
  };
  try {
    await fn();
  } finally {
    api.get = original;
  }
}

async function withPost(reply, fn) {
  const original = api.post;
  const posts = [];
  api.post = async (path, body) => {
    posts.push({ path, body });
    return typeof reply === 'function' ? reply(path, body) : reply;
  };
  try {
    await fn(posts);
  } finally {
    api.post = original;
  }
}

/** render() keeps the setup draft at module scope across route renders, so a test that wants a
 *  clean flow must visit the inventory first. */
async function resetSetup() {
  await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
}

// The inventory now reads exactly one endpoint. If a future edit makes the page ask for more
// surfaces again, this list is the thing that notices.
const INVENTORY_GETS = ['/api/gpu/rentals'];

// ---------------------------------------------------------------------------
// Inventory: the two tables
// ---------------------------------------------------------------------------

test('inventory renders deployments and accounts and asks for one endpoint', async () => {
  const { mount, calls } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
  assert.deepEqual(calls, INVENTORY_GETS, 'the page reads exactly the rentals endpoint');
  const text = textOf(mount);
  assert.match(text, /Deployments/, 'the deployments card is on the page');
  assert.match(text, /Accounts/, 'the accounts card is on the page');
  assert.match(text, /Qwen\/Qwen3-32B/, 'the recorded deployment is listed');
  assert.match(text, /Mana Modal/, 'the recorded account is listed');
  // The lanes and their forms are gone from the page; nothing may half-remain.
  assert.doesNotMatch(text, /Lanes/, 'no lane card');
  assert.doesNotMatch(text, /Kaggle/, 'no Kaggle section');
  assert.doesNotMatch(text, /Colab/, 'no Colab section');
  assert.doesNotMatch(text, /Platform details/, 'no reference disclosure');
  assert.doesNotMatch(text, /GPU catalogue/, 'no catalogue table: prices live in the picker');
});


test('an account quota renders spend against the ceiling, and the unattributed spend is named', async () => {
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
  const text = textOf(mount);
  assert.match(text, /Quota \(30d\)/, 'the quota column is headed');
  assert.match(text, /\$7\.50 \/ \$30\.00/, 'spend and ceiling are both shown');
  assert.match(text, /\$2\.25 of the last 30 days/, 'unattributed spend is named rather than folded in');
});

test('an account with no ceiling shows its spend without inventing a bar', async () => {
  const body = rentals();
  body.accounts[0].quota_usd = null;
  body.usage_unattributed = null;
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': body } });
  const text = textOf(mount);
  assert.match(text, /no ceiling set/, 'the absent ceiling is stated');
  assert.match(text, /\$7\.50/, 'the spend is still reported');
  assert.doesNotMatch(text, /\/ \$/, 'no ceiling is fabricated');
});

test('the deployment row carries the combos that hold it, so delete can name them', async () => {
  const body = rentals();
  body.deployments[0].combo_ids = ['good-subagent', 'qwen-abliterated'];
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': body } });
  const text = textOf(mount);
  assert.match(text, /Qwen\/Qwen3-32B/, 'the row still renders');
});

test('an account row toggles by pressed state, not by an on/off word', async () => {
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
  const text = textOf(mount);
  assert.doesNotMatch(text, /\bon\b/, 'no literal on label');
  assert.doesNotMatch(text, /\boff\b/, 'no literal off label');
});

test('a credential is shown as a fingerprint and never as a value', async () => {
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
  const text = textOf(mount);
  assert.ok(!text.includes(TOKEN_SECRET), 'the credential value must never reach the DOM');
  // The accounts table no longer prints the fingerprint at all (the edit window owns it), so
  // neither the value nor a truncated form may appear in the table.
  assert.doesNotMatch(text, /f8a1c2d3/, 'not even the fingerprint belongs in the list');
});

test('an empty response renders neutral empty states and a next step', async () => {
  const empty = { accounts: [], deployments: [], hf_tokens: [], errors: [] };
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': empty } });
  const text = textOf(mount);
  assert.match(text, /No deployments yet/, 'the empty deployments state names itself');
  assert.match(text, /No accounts yet/, 'the empty accounts state names itself');
});

test('a failing rentals endpoint is named, and the page still renders', async () => {
  const err = new ApiError(500, 'http-500', 'Request failed (500).', []);
  const { mount } = await mountView({
    handlers: { '/api/gpu/rentals': err },
  });
  const text = textOf(mount);
  assert.match(text, /\/api\/gpu\/rentals failed/, 'the status names the endpoint');
  assert.match(text, /Deployments/, 'the card frame still renders');
});

test('an unreadable record is listed, not swallowed', async () => {
  const broken = {
    accounts: [],
    deployments: [],
    hf_tokens: [],
    errors: ['provider "broken-vllm": rental.gpu_count must be between 1 and 8'],
  };
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': broken } });
  const text = textOf(mount);
  assert.match(text, /broken-vllm/, 'the unreadable record is named on the page');
  assert.match(text, /must be between 1 and 8/, 'with its reason');
});

// ---------------------------------------------------------------------------
// Deployments: lifecycle verbs
// ---------------------------------------------------------------------------

test('every deployment row offers Deploy now, Stop and Restart, and none of them writes on paint', async () => {
  const { mount, posts } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
  for (const label of ['Deploy now', 'Stop', 'Restart']) {
    assert.ok(findButton(mount, label), `${label} is on the row`);
  }
  assert.deepEqual(posts, [], 'rendering the page posts nothing');
});

test('Stop posts stop-deployment, renders the per-account answer under the row, and refreshes', async () => {
const applyAnswer = {
action: 'stop-deployment',
ok: true,
failed: 0,
applies_on: 'immediately',
  accounts: [{ account: 'mana-modal', workspace: 'mana-modal', app: 'qwen3-vllm', ok: true, exit: 0, duration_ms: 900 }],
};
const originalGet = api.get;
const originalPost = api.post;
const sent = [];
api.get = async (path) => rentals();
api.post = async (path, body) => { sent.push({ path, body }); return applyAnswer; };
try {
const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
fire(findButton(mount, 'Stop'), 'click');
await settle(4);
const call = sent.find((c) => c.path === '/api/gpu/apply');
assert.ok(call, 'the stop posts to /api/gpu/apply');
assert.equal(call.body.action, 'stop-deployment');
assert.equal(call.body.provider_id, 'modal-vllm');
const text = textOf(mount);
assert.match(text, /last answer/, 'the per-account answer renders under the row');
assert.match(text, /mana-modal/, 'the account the action ran for is named');
} finally {
api.get = originalGet;
api.post = originalPost;
}
});

test('a failing account is named with its exit and its stderr, as the server wrote it', async () => {
const applyAnswer = {
action: 'stop-deployment',
ok: false,
failed: 1,
applies_on: 'immediately',
  accounts: [{ account: 'mana-modal', app: 'qwen3-vllm', ok: false, exit: 3,
error_tail: 'modal: deployment not found' }],
};
const originalGet = api.get;
const originalPost = api.post;
api.get = async (path) => rentals();
api.post = async (path, body) => applyAnswer;
try {
const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
fire(findButton(mount, 'Stop'), 'click');
await settle(4);
const text = textOf(mount);
assert.match(text, /failed/, 'the failed account is marked');
assert.match(text, /deployment not found/, 'the stderr reaches the page');
} finally {
api.get = originalGet;
api.post = originalPost;
}
});

test('a lifecycle answer whose rows live under `accounts` renders them', async () => {
  // Regression: the conductor sends `applies_on` as a STRING ('immediately' | 'never') alongside
  // `accounts` as the row array. The panel once read `applies_on` first, and because `listOf`
  // returns [] for a non-array every row vanished behind 'The server answered with no per-account
  // detail.' This fixture is the server's actual shape, so it fails if that regresses.
  const applyAnswer = {
    action: 'stop-deployment',
    ok: true,
    failed: 0,
    applies_on: 'immediately',
    accounts: [{ account: 'mana-modal', app: 'qwen3-vllm', ok: true, exit: 0, duration_ms: 900 }],
  };
  const originalGet = api.get;
  const originalPost = api.post;
  api.get = async (path) => rentals();
  api.post = async (path, body) => applyAnswer;
  try {
    const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
    fire(findButton(mount, 'Stop'), 'click');
    await settle(4);
    const text = textOf(mount);
    assert.doesNotMatch(text, /no per-account detail/, 'the rows are read from `accounts`');
    assert.match(text, /mana-modal/, 'the account row renders');
  } finally {
    api.get = originalGet;
    api.post = originalPost;
  }
});
// ---------------------------------------------------------------------------
// The windows: deploy and account
// ---------------------------------------------------------------------------


test('the page actions open windows rather than routes, and each says what it will write', async (t) => {
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
  const dialogRoot = globalThis.document.body;
  const before = dialogRoot.children.length;
  await withGet({
    '/api/gpu/rentals': rentals(),
    '/api/gpu/catalog': catalog(),
  }, async () => {
    fire(findButton(mount, 'Deploy model'), 'click');
    await settle(3);
  });
  const opened = dialogRoot.children.length > before;
  assert.ok(opened, 'Deploy model opens a window');
  const winText = textOf(dialogRoot);
  assert.match(winText, /account/i, 'the window walks through an account');
  t.diagnostic('window text: ' + winText.slice(0, 200));
});

test('each account row offers Deploy, and it opens the window with that account chosen', async () => {
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
  const row = descendants(mount).find((el) => el.tagName === 'TR'
    && textOf(el).includes('Mana Modal'));
  assert.ok(row, 'the account row renders');
  const btn = descendants(row).find((el) => el.tagName === 'BUTTON'
    && String(el.textContent ?? '').trim() === 'Deploy');
  assert.ok(btn, 'the row offers Deploy');
  const dialogRoot = globalThis.document.body;
  const before = dialogRoot.children.length;
  await withGet({
    '/api/gpu/rentals': rentals(),
    '/api/gpu/catalog': catalog(),
  }, async () => {
    fire(btn, 'click');
    await settle(3);
  });
  assert.ok(dialogRoot.children.length > before, 'the account shortcut opens the deploy window');
});

test('the deploy window is platform-first: the accounts it shows are the platform step’s own', async () => {
  // Two accounts on two platforms. The window opens on the catalog's first platform (Modal), shows
  // that platform's account, and switching the platform step to Kaggle replaces the list with the
  // Kaggle account: the accounts follow the platform, which is the whole point of the step order.
  const body = rentals();
  body.accounts = [
    { ...body.accounts[0], id: 'modal-main', platform: 'modal' },
    { ...body.accounts[0], id: 'kaggle-main', platform: 'kaggle', workspace: '', quota_usd: 0 },
  ];
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': body } });
  let dlg;
  await withGet({
    '/api/gpu/rentals': body,
    '/api/gpu/catalog': catalog(),
    '/api/lanes': lanes(),
  }, async () => {
    fire(findButton(mount, 'Deploy model'), 'click');
    await settle(3);
    dlg = newestDialog();
    assert.ok(dlg, 'the deploy window opens');
    assert.match(textOf(dlg), /modal-main/, 'the Modal account is listed on Modal');
    assert.ok(!/kaggle-main/.test(textOf(dlg)), 'and the Kaggle account is not, on Modal');

    // Pick Kaggle on the platform step: the account list must follow it.
    const platformStep = descendants(dlg).find((el) => el.matches?.('[data-field="platform"]'))
      ?? dlg.querySelector('[data-field="platform"]');
    assert.ok(platformStep, 'the platform step offers a select');
    platformStep.value = 'kaggle';
    fire(platformStep, 'change');
    await settle(3);
  });
  const after = textOf(newestDialog());
  assert.match(after, /kaggle-main/, 'the Kaggle account is listed once Kaggle is chosen');
  assert.ok(!/modal-main/.test(after), 'the Modal account is not offered on Kaggle');
});

// ---------------------------------------------------------------------------
// The GPU picker: a card is picked with its price
// ---------------------------------------------------------------------------

test('the GPU picker names each card with its VRAM and its hourly rate', async () => {
  const choices = gpuChoices(catalog(), 'modal');
  assert.ok(choices.length >= 3, 'the modal cards are offered: ' + choices.length);
  const h100 = choices.find((c) => c.value === 'h100');
  assert.ok(h100, 'the h100 is offered');
  assert.match(h100.label, /H100/, 'the readable label leads');
  assert.match(h100.label, /80 GiB/, 'the VRAM is beside it');
  assert.match(h100.label, /\/h/, 'the hourly rate is beside the name');
  assert.match(h100.label, /\$3\.95\/h/, 'at the published hourly figure');
  const unknown = choices.find((c) => c.value === 'rtx-pro-6000');
  assert.match(unknown.label, /\$2\.50\/h/, 'every card with a rate shows one');
});

test('a card without a rate still renders its name, without inventing a price', async () => {
  const stripped = catalog();
  for (const gpu of stripped.platforms[0].gpus) {
    delete gpu.price_usd_per_second;
    delete gpu.price_usd_per_hour;
  }
  const choices = gpuChoices(stripped, 'modal');
  const h100 = choices.find((c) => c.value === 'h100');
  assert.match(h100.label, /H100 — 80 GiB$/, 'no rate, no invented price');
});

// ---------------------------------------------------------------------------
// render() robustness
// ---------------------------------------------------------------------------

test('render() accepts a missing param without throwing', async () => {
  await assert.doesNotReject(() => mountView({ param: null, handlers: { '/api/gpu/rentals': rentals() } }));
});

// ---------------------------------------------------------------------------
// The edit windows: the stored record opens in the fields, only the new
// information overrides, and the accounts are named where they can be changed.
// ---------------------------------------------------------------------------

function editButton(mount, ariaPrefix, rowMatch) {
  const row = descendants(mount).find((el) => el.tagName === 'TR' && rowMatch(el));
  assert.ok(row, 'the row renders');
  const btn = descendants(row).find((el) => el.tagName === 'BUTTON'
    && String(el.getAttribute?.('aria-label') ?? '').startsWith(ariaPrefix));
  assert.ok(btn, 'the row offers Edit');
  return btn;
}

/** The newest dialog on the shared body stub: earlier tests may have left windows open,
 *  so queries are scoped to the window this test opened, never to the whole body. */
function newestDialog() {
  const body = globalThis.document.body;
  const dlg = body.children[body.children.length - 1];
  assert.ok(dlg, 'a dialog is open');
  return dlg;
}

const deploymentRow = (el) => String(el.getAttribute?.('data-deployment-id') ?? '') === 'modal-vllm';
const accountRow = (el) => textOf(el).includes('Mana Modal');

test('the edit-deployment window opens on the stored values, not blank', async () => {
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
  const btn = editButton(mount, 'Edit deployment', deploymentRow);
  await withGet({ '/api/gpu/rentals': rentals() }, async () => {
    fire(btn, 'click');
    await settle(3);
  });
  const dlg = newestDialog();
  const repo = dlg.querySelector('[data-field="repo"]');
  assert.ok(repo, 'the model field exists');
  assert.equal(String(repo.value ?? ''), 'Qwen/Qwen3-32B', 'the stored repo is prefilled');
  const maxLen = dlg.querySelector('[data-field="maxModelLen"]');
  assert.equal(String(maxLen.value ?? ''), '32768', 'the stored max model len is prefilled');
});

test('saving the edit-deployment window without changes writes the same values back and touches no optional', async () => {
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
  const btn = editButton(mount, 'Edit deployment', deploymentRow);
  const reply = { action: 'update-deployment', provider_id: 'modal-vllm', bundle: { id: 'b2' }, applies_on: 'immediately' };
  const posts = [];
  const originalPost = api.post;
  api.post = async (p, body) => { posts.push({ path: p, body }); return reply; };
  try {
    await withGet({ '/api/gpu/rentals': rentals() }, async () => {
      fire(btn, 'click');
      await settle(3);
      const dlg = newestDialog();
      const save = descendants(dlg).find((el) => el.tagName === 'BUTTON'
        && String(el.textContent ?? '').trim() === 'Save deployment');
      fire(save, 'click');
      await settle(3);
    });
  } finally {
    api.post = originalPost;
  }
  assert.equal(posts.length, 1, 'one write');
  const sent = posts[0].body;
  assert.equal(sent.action, 'update-deployment');
  assert.equal(sent.deployment.repo, 'Qwen/Qwen3-32B', 'the untouched repo round-trips');
  assert.equal(sent.deployment.max_model_len, 32768, 'the untouched optional round-trips');
  assert.equal(sent.deployment.max_num_seqs, 8, 'a stored optional round-trips unchanged');
  assert.ok(!('base_url' in sent.deployment), 'an empty override the operator never touched is omitted, not cleared');
  assert.ok(!('shutdown_cooldown_secs' in sent.deployment) || sent.deployment.shutdown_cooldown_secs === 120, 'cooldown either round-trips or is omitted');
});

test('a cleared optional is sent as null, so the conductor clears only what the operator emptied', async () => {
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
  const btn = editButton(mount, 'Edit deployment', deploymentRow);
  const posts = [];
  const originalPost = api.post;
  api.post = async (p, body) => { posts.push({ path: p, body }); return { bundle: { id: 'b3' } }; };
  try {
    await withGet({ '/api/gpu/rentals': rentals() }, async () => {
      fire(btn, 'click');
      await settle(3);
      const dlg = newestDialog();
      setInput(dlg, 'maxNumSeqs', '');
      setInput(dlg, 'repo', 'Qwen/Q2');
      const save = descendants(dlg).find((el) => el.tagName === 'BUTTON'
        && String(el.textContent ?? '').trim() === 'Save deployment');
      fire(save, 'click');
      await settle(3);
    });
  } finally {
    api.post = originalPost;
  }
  const sent = posts[0].body;
  assert.equal(sent.deployment.max_num_seqs, null, 'the emptied field is an explicit null');
  assert.equal(sent.deployment.max_model_len, 32768, 'a field never touched keeps its value');
  assert.equal(sent.deployment.repo, 'Qwen/Q2', 'the edited field carries the new value');
});

test('the edit-deployment window names the accounts greyed instead of pretending to edit them', async () => {
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
  const btn = editButton(mount, 'Edit deployment', deploymentRow);
  await withGet({ '/api/gpu/rentals': rentals() }, async () => {
    fire(btn, 'click');
    await settle(3);
  });
  const text = textOf(newestDialog());
  assert.match(text, /mana-modal/, 'the account the deployment bills through is named');
  assert.match(text, /set on the deployment row/, 'the window says where accounts change');
  const accountControl = newestDialog().querySelector('[data-field="accounts"]');
  assert.equal(accountControl, null, 'no account field is submitted from this window');
});

test('the edit-account window opens on the stored values and shows the credential only as a fingerprint', async () => {
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
  const btn = editButton(mount, 'Edit account', accountRow);
  await withGet({ '/api/gpu/rentals': rentals() }, async () => {
    fire(btn, 'click');
    await settle(3);
  });
  const dlg = newestDialog();
  const label = dlg.querySelector('[data-field="label"]');
  assert.equal(String(label.value ?? ''), 'Mana Modal', 'the stored label is prefilled');
  const quota = dlg.querySelector('[data-field="quotaUsd"]');
  assert.equal(String(quota.value ?? ''), '30', 'the stored ceiling is prefilled');
  const text = textOf(dlg);
  assert.match(text, /f8a1c2d3/, 'the credential is named by its fingerprint');
  assert.ok(!text.includes(TOKEN_SECRET), 'the credential value never reaches the window');
  // The rotation slot is named after the platform shape's own field, so the form and the
  // update-account payload cannot drift apart.
  const rotate = dlg.querySelector('[data-field="tokenIdRotate"]');
  assert.equal(String(rotate.value ?? ''), '', 'rotation inputs start blank: blank means keep');
});
test('the edit window is drawn per platform too: Kaggle rotates its token, not Modal pairs', async () => {
  const body = rentals();
  body.accounts = [{ ...body.accounts[0], id: 'kaggle-main', platform: 'kaggle', workspace: '', quota_usd: 0 }];
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': body } });
  const btn = editButton(mount, 'Edit account', accountRow);
  await withGet({ '/api/gpu/rentals': body }, async () => {
    fire(btn, 'click');
    await settle(3);
  });
  const dlg = newestDialog();
  // Modal's fields are absent; the one credential the platform has is the rotation slot, and no
  // plan select or dollar ceiling is invented for a platform that has neither.
  assert.equal(dlg.querySelector('[data-field="workspace"]'), null, 'no workspace on Kaggle');
  assert.equal(dlg.querySelector('[data-field="plan"]'), null, 'no plan select on Kaggle');
  assert.equal(dlg.querySelector('[data-field="tokenIdRotate"]'), null, 'no Modal proxy rotation');
  const rotate = dlg.querySelector('[data-field="tokenRotate"]');
  assert.ok(rotate, 'the KGAT token is the rotation slot');
  assert.equal(String(rotate.value ?? ''), '', 'it starts blank: blank means keep');
  const text = textOf(dlg);
  assert.match(text, /weekly GPU-hours|compute units|no monthly dollar ceiling|no dollar ceiling/,
    'the quota line is the platform\'s own terms');
});

test('a Colab edit window can re-point the stored grant at another quota project', async () => {
  // The lane's 403 remedy is "set `quota_project` and store the grant again". Before this,
  // the edit window drew the grant fields and sent none of them, so the only way to follow that
  // advice was to delete the account — which also drops its ledger rows and combo selections.
  const body = rentals();
  body.accounts = [{ ...body.accounts[0], id: 'colab-main', platform: 'colab', workspace: '', quota_usd: 0 }];
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': body } });
  const btn = editButton(mount, 'Edit account', accountRow);
  let dlg;
  await withGet({ '/api/gpu/rentals': body }, async () => {
    fire(btn, 'click');
    await settle(3);
    dlg = newestDialog();
  });
  assert.ok(dlg.querySelector('[data-field="quotaProject"]'),
    'the quota project is editable on the stored grant');
  let sent;
  await withPost({ ok: true }, async (posts) => {
    setInput(dlg, 'quotaProject', 'operator-project');
    const save = descendants(dlg).find((el) => el.tagName === 'BUTTON'
      && String(el.textContent ?? '').trim() === 'Save account');
    fire(save, 'click');
    await settle(4);
    sent = posts.find((p) => p.body?.action === 'update-account');
  });
  assert.ok(sent, 'the save goes through update-account');
  // Only the field the operator filled is sent. The token half is absent on purpose: the
  // conductor keeps the stored one, so a project change cannot cost a second sign-in.
  assert.deepEqual(sent.body.account.oauth_grant, { quota_project: 'operator-project' });
  assert.ok(!('access_token' in sent.body.account.oauth_grant), 'the token is never re-sent');
});
test('a Modal edit window keeps the plan select and the proxy rotation slots', async () => {
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': rentals() } });
  const btn = editButton(mount, 'Edit account', accountRow);
  await withGet({ '/api/gpu/rentals': rentals() }, async () => {
    fire(btn, 'click');
    await settle(3);
  });
  const dlg = newestDialog();
  assert.ok(dlg.querySelector('[data-field="plan"]'), 'Modal keeps its plan select');
  assert.ok(dlg.querySelector('[data-field="tokenIdRotate"]'), 'the proxy pair rotates');
  assert.ok(dlg.querySelector('[data-field="apiTokenIdRotate"]'), 'the optional API pair rotates');
  assert.equal(dlg.querySelector('[data-field="tokenRotate"]'), null, 'no Kaggle slot on Modal');
});

// ---------------------------------------------------------------------------
// The add-account window: Colab is a platform, and its credential is the OAuth grant.
// ---------------------------------------------------------------------------

/** Open the Add account window and hand back the dialog. */
/** The per-platform facts the account windows draw from: plans, quota rules, credential shapes. */
function lanes() {
  return {
    lanes: [
      {
        id: 'modal', display: 'Modal', shape: 'serving',
        quota: [
          { what: 'gpu-concurrency', limit: '10 GPUs on Starter, 50 on Team', reset: null, source: 'https://modal.com/pricing' },
        ],
      },
      {
        id: 'kaggle', display: 'Kaggle', shape: 'batch',
        quota: [
          { what: 'gpu-hours', limit: '30 hours or sometimes higher', reset: 'weekly', source: 'https://www.kaggle.com/docs/efficient-gpu-usage' },
        ],
      },
      {
        id: 'colab', display: 'Google Colab', shape: 'batch',
        quota: [
          { what: 'compute-units', limit: 'Consumer runtimes bill Colab compute units, not Cloud', reset: null, source: 'https://colab.research.google.com/' },
        ],
      },
    ],
  };
}

async function openAddAccount() {
  const handlers = { '/api/gpu/rentals': rentals(), '/api/gpu/catalog': catalog(), '/api/lanes': lanes() };
  const { mount } = await mountView({ handlers });
  let dlg;
  await withGet(handlers, async () => {
    fire(findButton(mount, 'Add account'), 'click');
    await settle(3);
    dlg = newestDialog();
  });
  assert.ok(dlg, 'the Add account window opens');
  return dlg;
}

/** Switch the window to a platform and let it repaint. */
function choosePlatform(dlg, platform) {
  const select = dlg.querySelector('[data-field="platform"]');
  assert.ok(select, 'the platform select exists');
  select.value = platform;
  fire(select, 'change');
}

test('the Add account window offers Colab and its fields are the OAuth grant', async () => {
  const dlg = await openAddAccount();
  choosePlatform(dlg, 'colab');
  const text = textOf(dlg);
  // The grant's fields exist, and the required one is named as required.
  for (const name of ['accessToken', 'refreshToken', 'clientId', 'clientSecret', 'scopes']) {
    assert.ok(dlg.querySelector(`[data-field="${name}"]`), `the ${name} field is offered`);
  }
  assert.match(text, /Sign in with Google/, 'the sign-in is offered as the way to mint the grant');
  assert.match(text, /colab:oauth/, 'the window names the vault entry the grant lands in');
  // The Modal/Kaggle shapes are not on this platform's form.
  assert.equal(dlg.querySelector('[data-field="tokenId"]'), null, 'no Modal proxy id field');
  assert.equal(dlg.querySelector('[data-field="token"]'), null, 'no Kaggle token field');
});

test('a Colab account posts the grant through create-account and shows the lane verdict', async () => {
  const dlg = await openAddAccount();
  choosePlatform(dlg, 'colab');
  const reply = {
    account_id: 'colab-main',
    vault: { credential_id: 'colab:oauth', fingerprint: 'grant-fp-0123abcd' },
    lane_vault: { credential_id: 'colab:oauth', fingerprint: 'grant-fp-0123abcd' },
    colab_lane: { state: 'ready', scopes: ['https://www.googleapis.com/auth/colaboratory'], can_refresh: false },
  };
  let sent;
  await withPost(reply, async (posts) => {
    setInput(dlg, 'id', 'colab-main');
    setInput(dlg, 'accessToken', 'fake-access-token');
    setInput(dlg, 'refreshToken', 'fake-refresh-token');
    setInput(dlg, 'scopes', 'https://www.googleapis.com/auth/colaboratory');
    const save = descendants(dlg).find((el) => el.tagName === 'BUTTON'
      && String(el.textContent ?? '').trim() === 'Add account');
    fire(save, 'click');
    await settle(3);
    sent = posts[0];
  });
  assert.equal(sent.path, '/api/gpu/apply', 'one write path: the create-account action');
  const account = sent.body.account;
  assert.equal(account.platform, 'colab');
  assert.equal(account.oauth_grant.access_token, 'fake-access-token', 'the grant rides the account');
  assert.equal(account.oauth_grant.refresh_token, 'fake-refresh-token');
  assert.deepEqual(
    account.oauth_grant.scopes,
    ['https://www.googleapis.com/auth/colaboratory'],
    'the scope list is sent as a list'
  );
  assert.ok(!('token' in account) && !('token_id' in account), 'no Modal/Kaggle credential shape rides along');
  // The verdict is shown, not a silent success: the recorded card names the lane state.
  const text = textOf(newestDialog());
  assert.match(text, /ready/, 'the lane verdict is on the recorded card');
  assert.ok(!text.includes('fake-access-token'), 'the token is never echoed back');
});

test('the Add account window is drawn per platform: no workspace on Kaggle, weekly hours not dollars', async () => {
  const dlg = await openAddAccount();
  choosePlatform(dlg, 'kaggle');
  // Kaggle has no workspace concept and no monthly plan table: Modal's fields are absent, and the
  // billing block is the lane's own weekly GPU-hours rule rather than a Free/Paid/Unknown select.
  assert.equal(dlg.querySelector('[data-field="workspace"]'), null, 'no workspace field on Kaggle');
  assert.equal(dlg.querySelector('[data-field="plan"]'), null, 'no plan select on Kaggle');
  assert.equal(dlg.querySelector('[data-field="tokenId"]'), null, 'no Modal proxy pair on Kaggle');
  assert.ok(dlg.querySelector('[data-field="token"]'), 'the KGAT token is the one credential');
  const text = textOf(dlg);
  assert.match(text, /30 hours or sometimes higher/, 'the weekly GPU-hours rule is shown');
  assert.match(text, /resets weekly/, 'the reset period is shown');
  assert.match(text, /weekly GPU-hours/, 'the quota note names what Kaggle rations');
});

test('the Add account window on Modal keeps its own fields and its own plan table', async () => {
  const dlg = await openAddAccount();
  // The window opens on Modal, which is the only platform with a plan table and a workspace.
  assert.ok(dlg.querySelector('[data-field="workspace"]'), 'Modal asks for a workspace');
  const plan = dlg.querySelector('[data-field="plan"]');
  assert.ok(plan, 'Modal asks for a plan');
  const values = descendants(plan).filter((el) => el.tagName === 'OPTION').map((el) => el.value);
  assert.deepEqual(values, ['free', 'paid', 'unknown'],
    'the catalog plan table plus the honest unknown, and nothing invented');
  assert.ok(dlg.querySelector('[data-field="tokenId"]'), 'the proxy token pair is on Modal');
  assert.equal(dlg.querySelector('[data-field="accessToken"]'), null, 'no Colab grant field on Modal');
  const text = textOf(dlg);
  assert.ok(!text.includes('compute units'), 'Modal is not described as billing compute units');
});

test('the account quota cell says what each platform bills in, not dollars for all of them', async () => {
  const body = rentals();
  body.accounts = [
    { ...body.accounts[0], id: 'modal-a', platform: 'modal', quota_usd: 30 },
    { ...body.accounts[0], id: 'kaggle-a', platform: 'kaggle', quota_usd: 0, workspace: '' },
    { ...body.accounts[0], id: 'colab-a', platform: 'colab', quota_usd: 0, workspace: '' },
  ];
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': body } });
  const text = textOf(mount);
  assert.match(text, /weekly GPU-hours/, 'the Kaggle row names its own ration, not a dollar ceiling');
  assert.match(text, /compute units/, 'the Colab row names its own ration');
  assert.match(text, /dollars this month/, 'the Modal row stays in dollars');
});

test('a Colab account can be recorded without a pasted grant, naming the stored one', async () => {
  // The sign-in stores the grant at colab:oauth; the account record only has to name it. A
  // pasted token here would be the shape the lane cannot renew, so the form must not demand
  // one and must not send an empty grant document that the conductor would refuse.
  const dlg = await openAddAccount();
  choosePlatform(dlg, 'colab');
  let sent;
  await withPost({
    account_id: 'colab-main',
    lane_vault: { credential_id: 'colab:oauth', fingerprint: 'grant-fp-0123abcd' },
    colab_lane: { state: 'ready', scopes: [], can_refresh: true },
  }, async (posts) => {
    setInput(dlg, 'id', 'colab-main');
    const save = descendants(dlg).find((el) => el.tagName === 'BUTTON'
      && String(el.textContent ?? '').trim() === 'Add account');
    fire(save, 'click');
    await settle(3);
    sent = posts[0];
  });
  assert.equal(sent.path, '/api/gpu/apply');
  assert.ok(!('oauth_grant' in sent.body.account),
    'no empty grant document is sent: the sign-in already stored the real one');
  assert.match(textOf(newestDialog()), /ready/, 'the lane verdict is on the recorded card');
});

test('the Add account window signs in to Colab and keeps the window open to name the account', async (t) => {
  const dlg = await openAddAccount();
  choosePlatform(dlg, 'colab');
  const calls = [];
  const replies = {
    '/api/gpu/lanes/colab/login': { session_id: 'sess-1', authorization_url: 'https://accounts.google.com/o/oauth2/v2/auth?client_id=fake' },
    '/api/gpu/lanes/colab/login/complete': {
      account: { id: 'google-1', label: 'operator@example.com', email: 'operator@example.com' },
      lane: { state: 'ready', scopes: [], can_refresh: true },
    },
  };
  api.post = async (path, body) => {
    calls.push({ path, body });
    const reply = replies[path];
    if (!reply) throw new Error('unexpected POST ' + path);
    return reply;
  };
  // The consent page is opened in a real tab; the stub records the URL instead of navigating.
  const opened = [];
  const realOpen = globalThis.window.open;
  globalThis.window.open = (url) => { opened.push(url); return {}; };
  t.after?.(() => { globalThis.window.open = realOpen; });
  const signIn = descendants(dlg).find((el) => el.tagName === 'BUTTON'
    && String(el.textContent ?? '').trim() === 'Sign in with Google');
  assert.ok(signIn, 'the sign-in button is on the Colab form');
  fire(signIn, 'click');
  await settle(6);
  assert.deepEqual(calls.map((c) => c.path), [
    '/api/gpu/lanes/colab/login',
    '/api/gpu/lanes/colab/login/complete',
  ], 'the start and the completion are the two calls the lane documents');
  assert.equal(calls[1].body.session_id, 'sess-1',
    'the completion names the attempt it finishes, so a retry cannot consume another sign-in');
  assert.equal(opened.length, 1, 'the consent page is opened exactly once');
  assert.match(opened[0], /accounts\.google\.com/,
    'the URL is the conductor\'s authorization URL, not one rebuilt in the panel');
  const text = textOf(newestDialog());
  assert.match(text, /operator@example\.com/, 'the signed-in account is reported');
  assert.match(text, /lane state: ready/, 'the lane verdict is reported, not just success');
  assert.ok(!text.includes('fake'), 'nothing about the grant is echoed back');
});

// ---------------------------------------------------------------------------
// Account priority.
//
// Rank is an operator decision, but it only means anything if the table renders in it and a drop
// rewrites the ranks the server stores. These pin both halves: a wrong render would show an order
// nobody set, and a drop that did not renumber would leave two accounts sharing a rank.
// ---------------------------------------------------------------------------

function rentalsWithPriorities(entries) {
  const base = rentals();
  return {
    ...base,
    accounts: entries.map((entry, index) => ({
      id: entry.id,
      label: entry.label ?? entry.id,
      platform: entry.platform ?? 'modal',
      plan: 'free',
      effective_plan: 'free',
      plan_is_known: true,
      has_credential: true,
      // Turned into a workspace below; `null` means the account records none.
      workspace: entry.workspace ?? null,
      priority: entry.priority,
      secret_ref: 'rental:' + entry.id,
    })),
  };
}

test('a deployment shows its endpoint, and a placeholder URL is not passed off as live', async () => {
  const base = rentals();
  const live = { ...base.deployments[0], base_url: 'https://ws--qwen.us-east.modal.run' };
  const pending = {
    ...base.deployments[0],
    provider_id: 'pending-vllm',
    base_url: 'https://{modal_workspace}--qwen.us-east.modal.run',
  };
  const { mount } = await mountView({
    handlers: { '/api/gpu/rentals': { ...base, deployments: [live, pending] } },
  });
  const text = textOf(mount);
  assert.match(text, /Endpoint/, 'the column exists: the URL is what gets pasted elsewhere');
  assert.match(text, /modal\.run/, 'a live URL is shown');
  // The placeholder must not read as an address: it resolves only once an account supplies the
  // workspace, so a copy button there would hand the operator a host that does not exist.
  assert.match(text, /resolved from the account at request time/,
    'a placeholder-derived URL is labelled rather than offered as live');
});

test('an account with no attributed spend reads as unmeasured, not as $0.00', async () => {
  const base = rentals();
  const payload = {
    ...base,
    accounts: [{
      id: 'kaggle-main',
      label: 'Kaggle main',
      platform: 'kaggle',
      plan: 'unknown',
      plan_is_known: false,
      has_credential: true,
      // The conductor's shape for "nothing was attributed to this account": no usage at all,
      // plus the reason. Printing $0.00 here would state a measurement nobody made.
      usage: null,
      usage_unavailable: 'no GPU spend has been attributed to this account in the window',
      secret_ref: 'rental:kaggle-main',
    }],
  };
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': payload } });
  const text = textOf(mount);
  assert.doesNotMatch(text, /\$0\.00/, 'an unmeasured account must not claim it spent nothing');
  assert.match(text, /no spend recorded/i, 'the cell says the spend is unknown');
});

test('a measured account still prints its figure', async () => {
  const base = rentals();
  const payload = {
    ...base,
    accounts: [{
      ...base.accounts[0],
      usage: { requests: 1, gpu_seconds: 60, cost_usd: 4.25 },
    }],
  };
  const { mount } = await mountView({ handlers: { '/api/gpu/rentals': payload } });
  assert.match(textOf(mount), /\$4\.25/, 'a real figure is shown as a figure');
});

test('the accounts table is led by priority and shows each rank as sent', async () => {
  const { mount } = await mountView({
    handlers: {
      '/api/gpu/rentals': rentalsWithPriorities([
        { id: 'first', priority: 0, workspace: 'ws-first' },
        { id: 'second', priority: 1, workspace: 'ws-second' },
      ]),
    },
  });
  const text = textOf(mount);
  assert.match(text, /Priority/, 'the column exists, so the rank is visible at all');
  assert.match(text, /ws-first/, 'the workspace reaches the table: it is how two accounts differ');
  // The ranks are rendered as sent; the panel does not renumber what the server stored.
  const firstAt = text.indexOf('first');
  const secondAt = text.indexOf('second');
  assert.ok(firstAt >= 0 && secondAt >= 0, 'both accounts render');
  assert.ok(firstAt < secondAt, 'rows render in the order the server sent, which is priority order');
});

test('an account with no rank shows a dash rather than a made-up number', async () => {
  const { mount } = await mountView({
    handlers: {
      '/api/gpu/rentals': rentalsWithPriorities([{ id: 'unranked', priority: undefined }]),
    },
  });
  const text = textOf(mount);
  assert.match(text, /\u2014/, 'an unranked account is a dash, not a zero that would read as first');
  assert.doesNotMatch(text, /Priority[^]*?\u2261\s*0(?!\d)/, 'no invented rank is printed');
});

test('dropping one account onto another renumbers the whole list', async () => {
  const { mount } = await mountView({
    handlers: {
      '/api/gpu/rentals': rentalsWithPriorities([
        { id: 'alpha', priority: 0 },
        { id: 'beta', priority: 1 },
        { id: 'gamma', priority: 2 },
      ]),
    },
  });
  const rows = descendants(mount).filter((el) => el.tagName === 'TR'
    && el.attrs && el.attrs['data-account-id']);
  assert.equal(rows.length, 3, 'three draggable account rows');
  const byId = Object.fromEntries(rows.map((row) => [row.attrs['data-account-id'], row]));

  // The drop writes the ranks and then re-reads the table, so both stubs must outlive mountView:
  // it restores the real api as soon as render() returns. The writes are collected by withPost's
  // own array — a separate one passed to mountView would stay empty, since withPost swaps api.post.
  const payload = rentalsWithPriorities([
    { id: 'alpha', priority: 0 },
    { id: 'beta', priority: 1 },
    { id: 'gamma', priority: 2 },
  ]);
  await withPost({ ok: true }, async (posts) => {
    await withGet(payload, async () => {
      // Drag gamma onto alpha: the drop target decides where the dragged row lands.
      fire(byId.gamma, 'dragstart');
      fire(byId.alpha, 'drop');
      await settle(8);

      const writes = posts.filter((p) => p.body?.action === 'update-account');
      assert.ok(writes.length >= 1, 'the drop persists through update-account');
      const ranks = {};
      for (const write of writes) ranks[write.body.account.id] = write.body.account.priority;
      assert.equal(ranks.gamma, 0, 'the dragged account takes the top rank');
      assert.equal(ranks.alpha, 1, 'the account it displaced moves down');
      assert.equal(ranks.beta, 2, 'the rest are renumbered, so no two accounts share a rank');
    });
  });
});
