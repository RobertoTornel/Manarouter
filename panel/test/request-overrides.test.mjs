// Pins the per-model "Request overrides" editor (panel/model-overrides.js and the two editors that
// embed it).
//
// request_overrides is the escape hatch for a provider-specific field the relay does not model.
// What is pinned here:
//
//   * a blank box means "no overrides" and saves no field at all;
//   * a non-object (array, string, number, null) is refused with an inline error and nothing is
//     submitted — the backend only merges an object;
//   * an empty object and a null value are refused, mirroring Config::validate;
//   * an existing override loads into the box pretty-printed;
//   * the section is a <details> labelled "Request overrides" whose help says what it does;
//   * a valid object reaches POST /api/providers/{id}/models as request_overrides, and clearing the
//     box removes the field from the body.
//
// No jsdom (the panel has no dependencies): the same element stub as model-eligibility.test.mjs.
//
// Run: node --test panel/test/request-overrides.test.mjs

import test from 'node:test';
import assert from 'node:assert/strict';

function makeEl(tag) {
  const attrs = {};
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
    open: false,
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

function textOf(node) {
  if (!node || typeof node !== 'object') return String(node ?? '');
  if (node.nodeType === 3) return String(node.textContent ?? '');
  let out = typeof node.textContent === 'string' ? node.textContent : '';
  for (const kid of node.children ?? []) out += textOf(kid);
  return out;
}

function buttonText(node, text, out = null) {
  if (!node || node.nodeType !== 1) return out;
  if (node.tagName === 'BUTTON' && textOf(node).trim() === text) return node;
  for (const kid of node.children ?? []) {
    out = buttonText(kid, text, out);
    if (out) return out;
  }
  return out;
}

// ------------------------------------------------------------------ pure parsing

test('a blank box means no overrides at all', async () => {
  const { parseRequestOverrides } = await import('../model-overrides.js');
  for (const text of ['', '   ', '\n\t ']) {
    assert.deepEqual(parseRequestOverrides(text), { ok: true, value: null }, JSON.stringify(text));
  }
});

test('a JSON object is accepted as written', async () => {
  const { parseRequestOverrides } = await import('../model-overrides.js');
  const result = parseRequestOverrides('{"background": true, "service_tier": "flex"}');
  assert.equal(result.ok, true);
  assert.deepEqual(result.value, { background: true, service_tier: 'flex' });
});

test('anything that is not an object is refused', async () => {
  const { parseRequestOverrides } = await import('../model-overrides.js');
  for (const text of ['[]', '[1,2]', '"background"', '42', 'true', 'null']) {
    const result = parseRequestOverrides(text);
    assert.equal(result.ok, false, text + ' must be refused');
    assert.match(result.error, /must be a JSON object/, text);
  }
});

test('invalid JSON names itself instead of throwing', async () => {
  const { parseRequestOverrides } = await import('../model-overrides.js');
  const result = parseRequestOverrides('{"background": tru');
  assert.equal(result.ok, false);
  assert.match(result.error, /not valid JSON/);
});

test('an empty object is refused: it adds nothing on the wire', async () => {
  const { parseRequestOverrides } = await import('../model-overrides.js');
  const result = parseRequestOverrides('{}');
  assert.equal(result.ok, false);
  assert.match(result.error, /empty object/i);
});

test('a null value or an empty key is refused, matching Config::validate', async () => {
  const { parseRequestOverrides } = await import('../model-overrides.js');
  const nulled = parseRequestOverrides('{"background": null}');
  assert.equal(nulled.ok, false);
  assert.match(nulled.error, /null/);

  const emptyKey = parseRequestOverrides('{"  ": 1}');
  assert.equal(emptyKey.ok, false);
  assert.match(emptyKey.error, /non-empty/);
});

test('a stored object round-trips through the textarea pretty-printed', async () => {
  const { requestOverridesText, parseRequestOverrides } = await import('../model-overrides.js');
  const stored = { background: true, generationConfig: { thinkingConfig: { includeThoughts: false } } };
  const text = requestOverridesText(stored);
  assert.equal(text, JSON.stringify(stored, null, 2));
  assert.ok(text.includes('\n  "background": true'), 'pretty-printed onto its own indented line');
  assert.deepEqual(parseRequestOverrides(text).value, stored);
});

test('no overrides renders as an empty box', async () => {
  const { requestOverridesText } = await import('../model-overrides.js');
  assert.equal(requestOverridesText(undefined), '');
  assert.equal(requestOverridesText(null), '');
  assert.equal(requestOverridesText({}), '');
  assert.equal(requestOverridesText([]), '');
});

// ------------------------------------------------------------------ the disclosure

test('the editor is a details labelled Request overrides with the merge rules in its help', async () => {
  const { buildRequestOverridesEditor } = await import('../model-overrides.js');
  const editor = buildRequestOverridesEditor(undefined, { modelId: 'gpt-5' });
  const details = editor.details;
  assert.equal(details.tagName, 'DETAILS');
  const summary = details.children.find((kid) => kid.tagName === 'SUMMARY');
  assert.equal(textOf(summary).trim(), 'Request overrides');
  const label = summary.getAttribute('aria-label') ?? '';
  assert.equal(label, '');

  const help = textOf(details);
  assert.match(help, /JSON object/);
  assert.match(help, /after dialect translation/i);
  assert.match(help, /reasoning/i);
  assert.match(help, /client scalar/i, 'says an existing client scalar is kept');
  assert.match(help, /background/);
  assert.match(help, /merged into the outgoing upstream request body/i);

  assert.equal(details.open, false, 'no overrides: the section stays folded');
});

test('an existing override opens the section and loads pretty-printed', async () => {
  const { buildRequestOverridesEditor } = await import('../model-overrides.js');
  const editor = buildRequestOverridesEditor({ background: true }, { modelId: 'gpt-5' });
  assert.equal(editor.details.open, true);
  assert.equal(editor.input.value, '{\n  "background": true\n}');
  assert.equal(editor.input.getAttribute('aria-label'), 'Request overrides JSON object for gpt-5');
});

test('read() reports a bad value inline and marks the field', async () => {
  const { buildRequestOverridesEditor } = await import('../model-overrides.js');
  const editor = buildRequestOverridesEditor(undefined, {});
  editor.input.value = '{"background": }';
  const result = editor.read();
  assert.equal(result.ok, false);
  const error = editor.details.children.find((kid) => String(kid.className).includes('field-error'));
  assert.ok(error, 'the field carries an error element');
  assert.equal(error.hidden, false);
  assert.match(textOf(error), /not valid JSON/);
  assert.equal(editor.input.getAttribute('aria-invalid'), 'true');
  assert.equal(editor.details.open, true, 'a refusal opens the section so the message is visible');

  editor.input.value = '{"background": true}';
  editor.input.listeners.input[0]();
  assert.equal(error.hidden, true, 'editing clears the stale verdict');
  assert.equal(editor.read().ok, true);
});

// ------------------------------------------------------------------ the Models page editor

function providerWithModel(overrides) {
  return {
    id: 'acme',
    label: 'acme label',
    dialect: 'open-ai',
    enabled: true,
    accounts: [{ id: 'acme-main', label: 'main' }],
    models: [{ id: 'gpt-5', request_overrides: overrides }],
  };
}

async function mountModels(overrides) {
  const calls = [];
  globalThis.fetch = async (url, init = {}) => {
    calls.push({ url: String(url), method: init.method ?? 'GET', body: init.body });
    return { ok: true, status: 200, json: async () => ({}) };
  };
  const { renderModels } = await import('../view-models.js');
  const mount = makeEl('div');
  const toasts = { success: [], error: [], warning: [] };
  const ctx = {
    loadProviders: async () => [providerWithModel(overrides)],
    onHealth: (cb) => { cb({ snapshot: { digest: '1111111111111111' } }); return () => {}; },
    toast: {
      success(message) { toasts.success.push(String(message)); },
      error(message) { toasts.error.push(String(message)); },
      warning(message) { toasts.warning.push(String(message)); },
    },
    confirm: async () => true,
  };
  await renderModels(mount, ctx);
  await flush();
  document.body.appendChild(mount);

  const row = queryAll(mount, 'tr').find((tr) => String(tr.className).includes('models-row')
    && textOf(tr).includes('gpt-5'));
  assert.ok(row, 'a row for gpt-5 should exist');
  row.listeners.keydown[0]({ target: row, key: 'Enter', preventDefault() {} });
  await flush();
  const detail = queryAll(mount, '.model-inline-detail')[0];
  assert.ok(detail, 'the detail drawer should open');
  return { detail, calls, toasts };
}

function savedModels(calls) {
  return calls.filter((call) => call.method === 'POST' && /\/models$/.test(call.url));
}

test('the Models drawer loads an existing override into its textarea', async () => {
  const { detail } = await mountModels({ background: true, service_tier: 'flex' });
  const box = queryAll(detail, '.model-overrides')[0];
  assert.ok(box, 'the metadata editor carries the Request overrides section');
  assert.equal(box.open, true);
  const textarea = box.children.find((kid) => kid.tagName === 'TEXTAREA');
  assert.ok(textarea, 'the section carries a textarea');
  assert.deepEqual(JSON.parse(textarea.value), { background: true, service_tier: 'flex' });
  assert.ok(textarea.value.includes('\n  "background"'), 'loaded pretty-printed');
});

test('saving a valid override posts it with the rest of the entry', async () => {
  const { detail, calls, toasts } = await mountModels(undefined);
  const textarea = queryAll(detail, 'textarea')[0];
  assert.ok(textarea);
  textarea.value = '{"background": true}';
  buttonText(detail, 'Save metadata').listeners.click[0]();
  await flush();

  const posts = savedModels(calls);
  assert.equal(posts.length, 1, 'exactly one model upsert');
  const sent = JSON.parse(posts[0].body);
  assert.deepEqual(sent.request_overrides, { background: true });
  assert.equal(sent.id, 'gpt-5');
  assert.deepEqual(toasts.error, []);
});

test('invalid JSON disables the save: an inline error and no request', async () => {
  const { detail, calls, toasts } = await mountModels(undefined);
  const textarea = queryAll(detail, 'textarea')[0];
  textarea.value = '{"background": tru';
  buttonText(detail, 'Save metadata').listeners.click[0]();
  await flush();

  assert.equal(savedModels(calls).length, 0, 'nothing was submitted');
  assert.equal(toasts.error.length, 1);
  const box = queryAll(detail, '.model-overrides')[0];
  assert.equal(box.open, true);
  assert.match(textOf(box), /not valid JSON/);
  assert.equal(textarea.getAttribute('aria-invalid'), 'true');
});

test('clearing the box removes the field instead of sending an empty object', async () => {
  const { detail, calls } = await mountModels({ background: true });
  const textarea = queryAll(detail, 'textarea')[0];
  textarea.value = '   ';
  buttonText(detail, 'Save metadata').listeners.click[0]();
  await flush();

  const posts = savedModels(calls);
  assert.equal(posts.length, 1);
  const sent = JSON.parse(posts[0].body);
  assert.equal(Object.hasOwn(sent, 'request_overrides'), false, 'the field is omitted, not {}');
});

// ------------------------------------------------------------------ the Providers page editor

function providerForOverrides(overrides) {
  return {
    id: 'acme',
    label: 'acme label',
    dialect: 'open-ai',
    enabled: true,
    accounts: [{ id: 'acme-main', label: 'main', enabled: true }],
    models: [{ id: 'gpt-5', request_overrides: overrides }],
  };
}

/** Mount the Providers page, open acme's drawer, and open the gpt-5 row editor. */
async function mountProviderEditor(overrides) {
  const calls = [];
  globalThis.fetch = async (url, init = {}) => {
    calls.push({ url: String(url), method: init.method ?? 'GET', body: init.body });
    return { ok: true, status: 200, json: async () => ({}) };
  };
  const { renderProviders } = await import('../view-providers.js');
  const toasts = { success: [], error: [], warning: [] };
  const mount = makeEl('div');
  const ctx = {
    loadProviders: async () => [providerForOverrides(overrides)],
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

  const row = queryAll(mount, 'tr').find((tr) => tr.getAttribute?.('data-provider-id') === 'acme');
  assert.ok(row, 'row for acme should exist');
  row.listeners.click[0]({ stopPropagation() {} });
  await flush();

  const body = queryAll(mount, '.drawer-body')[0];
  assert.ok(body, 'the provider drawer should be open');
  const edit = queryAll(body, 'button').find((btn) => textOf(btn).trim() === 'Edit');
  assert.ok(edit, 'the gpt-5 row has an Edit button');
  edit.listeners.click[0]();
  await flush();
  return { body, calls, toasts };
}

test('the Providers row editor carries the same Request overrides section', async () => {
  const { body } = await mountProviderEditor({ background: true });
  const box = queryAll(body, '.model-overrides')[0];
  assert.ok(box, 'the inline editor carries the Request overrides section');
  assert.equal(box.open, true, 'an existing override opens it');
  const textarea = box.children.find((kid) => kid.tagName === 'TEXTAREA');
  assert.ok(textarea);
  assert.deepEqual(JSON.parse(textarea.value), { background: true });
});

test('saving from the Providers row posts the parsed object', async () => {
  const { body, calls } = await mountProviderEditor(undefined);
  const box = queryAll(body, '.model-overrides')[0];
  const textarea = box.children.find((kid) => kid.tagName === 'TEXTAREA');
  textarea.value = '{"service_tier": "flex"}';
  buttonText(body, 'Save model').listeners.click[0]();
  await flush();

  const posts = calls.filter((call) => call.method === 'POST' && /\/models$/.test(call.url));
  assert.equal(posts.length, 1);
  assert.deepEqual(JSON.parse(posts[0].body).request_overrides, { service_tier: 'flex' });
});

test('an invalid override stops the Providers row save too', async () => {
  const { body, calls } = await mountProviderEditor(undefined);
  const box = queryAll(body, '.model-overrides')[0];
  const textarea = box.children.find((kid) => kid.tagName === 'TEXTAREA');
  textarea.value = 'not json';
  buttonText(body, 'Save model').listeners.click[0]();
  await flush();

  assert.equal(calls.filter((call) => call.method === 'POST' && /\/models$/.test(call.url)).length, 0,
    'nothing was submitted');
  assert.match(textOf(box), /not valid JSON/);
  assert.equal(textarea.getAttribute('aria-invalid'), 'true');
});

test('clearing the box on the Providers row removes the field', async () => {
  const { body, calls } = await mountProviderEditor({ background: true });
  const box = queryAll(body, '.model-overrides')[0];
  const textarea = box.children.find((kid) => kid.tagName === 'TEXTAREA');
  textarea.value = '';
  buttonText(body, 'Save model').listeners.click[0]();
  await flush();

  const posts = calls.filter((call) => call.method === 'POST' && /\/models$/.test(call.url));
  assert.equal(posts.length, 1);
  assert.equal(Object.hasOwn(JSON.parse(posts[0].body), 'request_overrides'), false);
});

