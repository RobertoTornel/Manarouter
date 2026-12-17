// Profile and credential assignment behavior in the Accounts view.

import test from 'node:test';
import assert from 'node:assert/strict';

/** Settings appends plain strings as well as elements; the stub stores them as text nodes. */
function asNode(value) {
  if (value == null || typeof value === 'object') return value == null ? null : value;
  return { nodeType: 3, textContent: String(value), parent: null, children: [] };
}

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
    append(...kids) {
      for (const raw of kids) {
        const kid = asNode(raw);
        if (kid) kid.parent = el;
        el.children.push(kid);
      }
    },
    appendChild(raw) {
      const kid = asNode(raw);
      kid.parent = el;
      el.children.push(kid);
      return kid;
    },
    prepend(...kids) {
      for (const raw of kids) {
        const kid = asNode(raw);
        if (kid) kid.parent = el;
        el.children.unshift(kid);
      }
    },
    replaceChildren(...kids) {
      el.children = kids.map(asNode).filter((kid) => kid != null);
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
    scrollIntoView() {},
    contains(node) {
      if (node === el) return true;
      return el.children.some((kid) => kid && kid.nodeType === 1 && typeof kid.contains === 'function' && kid.contains(node));
    },
    querySelector(sel) { return queryAll(el, sel)[0] ?? null; },
    querySelectorAll(sel) { return queryAll(el, sel); },
  };
  // A real <select>'s value is the selected option's; the stub left it undefined, so a card that
  // reads it back before saving (as the people card does) would see a blank where the browser
  // shows a proxy. Computed on read, exactly as the browser does.
  if (el.tagName === 'SELECT') {
    Object.defineProperty(el, 'value', {
      get() {
        if (el.explicitValue !== undefined) return el.explicitValue;
        const options = (el.children ?? []).filter((kid) => kid?.tagName === 'OPTION');
        const chosen = options.find((kid) => Object.hasOwn(kid.attrs ?? {}, 'selected')) ?? options[0];
        return chosen ? String(chosen.attrs?.value ?? '') : '';
      },
      set(next) { el.explicitValue = String(next); },
      configurable: true,
    });
  }
  return el;
}

function selectorMatches(node, selector) {
  if (!node || node.nodeType !== 1) return false;
  const sel = selector.trim();
  if (sel.includes(' > ') || sel.includes(',')) return false; // handled by queryAll / not used
  // Attribute selector, with or without a value: `tr[data-provider-id="acme"]`.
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

/** Descendants only (never the node itself), like Element.querySelectorAll. */
function queryAll(node, selector) {
  const out = [];
  const gtIndex = selector.indexOf(' > ');
  if (gtIndex !== -1) {
    const left = selector.slice(0, gtIndex);
    const right = selector.slice(gtIndex + 3);
    const leftMatches = [];
    const find = (n) => {
      if (!n || n.nodeType !== 1) return;
      if (selectorMatches(n, left)) leftMatches.push(n);
      for (const kid of n.children) find(kid);
    };
    for (const kid of node.children) find(kid);
    for (const lm of leftMatches) {
      for (const kid of lm.children ?? []) if (kid && selectorMatches(kid, right)) out.push(kid);
    }
    return out;
  }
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

function findOne(node, tag, out = null) {
  if (!node || node.nodeType !== 1) return out;
  if (node.tagName === tag) return node;
  for (const kid of node.children) {
    out = findOne(kid, tag, out);
    if (out) return out;
  }
  return out;
}

/** The first BUTTON whose aria-label starts with `label`. */
function findByAriaLabel(node, label) {
  if (!node || node.nodeType !== 1) return null;
  if (node.tagName === 'BUTTON' && String(node.getAttribute('aria-label') ?? '').startsWith(label)) return node;
  for (const kid of node.children) {
    const hit = findByAriaLabel(kid, label);
    if (hit) return hit;
  }
  return null;
}
// The view polls or timers in other cards would otherwise hold the process open; nothing asserted
// here depends on them.
globalThis.setInterval = () => 0;

/** The first element under `node` whose aria-label is exactly `label`. */
function byAriaLabel(node, label, out = null) {
  if (!node || node.nodeType !== 1) return out;
  if (String(node.getAttribute?.('aria-label') ?? '') === label) return node;
  for (const kid of node.children ?? []) {
    out = byAriaLabel(kid, label, out);
    if (out) return out;
  }
  return out;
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

const PROFILE = { tag: 'operator', label: 'Operator', aliases: ['operator@example.invalid'], proxy: '' };

async function mountAccounts(profiles = []) {
  const writes = [];
  globalThis.fetch = async (url, init = {}) => {
    const path = String(url);
    if (init.method === 'PUT') writes.push({ path, data: JSON.parse(init.body) });
    return { ok: true, status: 200, json: async () => ({
      profiles,
      proxies: [{ id: 'home', label: 'Home', enabled: true }],
      credentials: [{ id: 'credential', provider: 'example', label: 'Example login',
        effective_owner: profiles[0]?.tag ?? null, proxy: null, owner: null }],
    }) };
  };
  const { renderAccounts } = await import('../view-accounts.js');
  const mount = makeEl('div');
  await renderAccounts(mount, { toast: { success() {} } });
  return { mount, writes };
}

test('saving profiles sends editable aliases and allows an omitted proxy', async () => {
  const { mount, writes } = await mountAccounts();
  buttonText(mount, 'Add profile').listeners.click[0]();
  const id = byAriaLabel(mount, 'Profile ID');
  id.value = 'operator';
  id.listeners.input[0]();
  const aliases = byAriaLabel(mount, 'Matching identities');
  aliases.value = ' operator@example.invalid \n\n Operator ';
  aliases.listeners.input[0]();
  await buttonText(mount, 'Save profiles').listeners.click[0]();
  assert.deepEqual(writes, [{ path: '/api/account-profiles', data: {
    previous: [], profiles: [{ tag: 'operator', aliases: ['operator@example.invalid', 'Operator'], proxy: '' }],
  } }]);
});

test('the accounts page assigns ownership and links to the proxy editor', async () => {
  const { mount, writes } = await mountAccounts([PROFILE]);
  assert.match(textOf(mount), /Example login · operator/);
  const form = queryAll(mount, 'form')[0];
  const [owner] = queryAll(form, 'select');
  assert.equal(queryAll(form, 'a')[0].getAttribute('href'), '#/proxies');
  owner.value = 'operator';
  await form.listeners.submit[0]({ preventDefault() {} });
  assert.deepEqual(writes, [{ path: '/api/providers/example/accounts/credential/assignment',
    data: { owner: 'operator' } }]);
});

test('unassigning a credential overrides automatic identity matching', async () => {
  const { mount, writes } = await mountAccounts([PROFILE]);
  const form = queryAll(mount, 'form')[0];
  queryAll(form, 'select')[0].value = '';
  await form.listeners.submit[0]({ preventDefault() {} });
  assert.equal(writes[0].data.owner, '');
});
