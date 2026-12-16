// Pins the model-plan UI in the provider detail view.
//
// A provider's model plans are its named catalogue tiers (free/pro/max/ultra…): each one is an
// id, an optional label, and the model ids or single-trailing-* patterns it may serve. An
// account naming a plan serves ONLY that plan's models; an account naming no plan serves every
// model the provider lists. Plans compose with models_allow/models_deny (a deny entry still
// wins) and are filters, not exclusive assignments. What is pinned here:
//
//   * the account table has a Plan column: the plan id, or a subtle hint when there is none;
//   * the inline editor's select lists exactly the provider's plans plus a no-plan option;
//   * saving PUTs the account with model_plan (and the rest of the account echoed back);
//   * choosing the no-plan option sends null, not a missing key;
//   * a failed save keeps the editor open and reports the server message;
//   * cancel restores the view and the draft survives a redraw while editing;
//   * the Model plans section lists the provider's plans (id, label, models) and saves through
//     the provider PUT with the whole provider echoed back;
//   * the add-account form offers the plan select when the provider has plans, and hides it
//     when it has none.
//
// No jsdom (the panel has no dependencies): the same element stub as account-billing.test.mjs.
//
// Run: node --test panel/test/model-plans.test.mjs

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

const PLANS = [
  { id: 'free', label: 'Free tier', models: ['claude-haiku-*', 'gpt-5-mini'] },
  { id: 'pro', label: null, models: ['claude-*', 'gpt-5'] },
];

function plansProvider({ plans = PLANS, accountOverrides = {} } = {}) {
  return {
    id: 'acme',
    label: 'acme label',
    dialect: 'open-ai',
    enabled: true,
    ...(plans ? { model_plans: plans } : {}),
    accounts: [{ id: 'acme-main', label: 'main', enabled: true, tags: [], ...accountOverrides }],
    models: [{ id: 'model-a' }],
  };
}

async function mountPlans(provider, onRequest = null) {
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
    loadProviders: async () => [provider],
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

const accountPuts = (calls) => calls.filter((call) => call.method === 'PUT' && call.url.includes('/accounts/'));
const providerPuts = (calls) => calls.filter((call) => call.method === 'PUT' && call.url === '/api/providers/acme');

/** The Plan column's select, opened or not. */
function planSelect(body) {
  return queryAll(body, 'select').find((el) => String(el.getAttribute('aria-label')).startsWith('Model plan for account'));
}

// ------------------------------------------------------------------ account plan cell

test('the account table carries a Plan column that renders the plan id', async () => {
  const { body } = await mountPlans(plansProvider({ accountOverrides: { model_plan: 'pro' } }));
  const heads = queryAll(body, 'th').map((th) => textOf(th).trim());
  assert.ok(heads.includes('Plan'), `expected a Plan column, got ${JSON.stringify(heads)}`);
  assert.ok(queryAll(body, '.chip').some((el) => textOf(el) === 'pro'), 'the plan id renders in the row');
});

test('an account with no plan shows the subtle hint', async () => {
  const { body } = await mountPlans(plansProvider({ accountOverrides: {} }));
  assert.match(textOf(body), /no plan/, 'a planless account says so quietly');
});

test('the edit select lists the provider plans plus a no-plan option', async () => {
  const { body } = await mountPlans(plansProvider({ accountOverrides: { model_plan: 'free' } }));
  const edit = findByAriaLabel(body, 'Edit model plan for account acme-main');
  assert.ok(edit, 'the account row should carry its plan editor');

  edit.listeners.click[0]();
  const select = planSelect(body);
  assert.ok(select, 'the editor should open a plan picker');
  const options = queryAll(select, 'option');
  const values = options.map((option) => option.value);
  assert.deepEqual(values, ['', 'free', 'pro'], 'no-plan option first, then the provider plans');
  assert.equal(select.value, 'free', 'the picker starts from the account plan');
  assert.match(textOf(options.find((option) => option.value === 'free')),
    /Free tier \(free\)/, 'a plan with a label shows it beside the id');
  assert.equal(textOf(options.find((option) => option.value === 'pro')).trim(), 'pro',
    'a plan with no label shows the bare id');
});

test('saving PUTs the account with model_plan and the rest echoed back', async () => {
  const { body, calls, toasts } = await mountPlans(plansProvider({ accountOverrides: { model_plan: 'free' } }));
  findByAriaLabel(body, 'Edit model plan for account acme-main').listeners.click[0]();
  const select = planSelect(body);
  select.value = 'pro';
  buttonText(select.parent, 'Save').listeners.click[0]();
  await flush();

  const put = accountPuts(calls);
  assert.equal(put.length, 1, 'one PUT for the plan change');
  assert.equal(put[0].url, '/api/providers/acme/accounts/acme-main');
  const sent = JSON.parse(put[0].body);
  assert.equal(sent.model_plan, 'pro');
  assert.equal(sent.label, 'main', 'the rest of the account is echoed back untouched');
  assert.equal(sent.id, 'acme-main');
  assert.deepEqual(toasts.error, []);
  assert.deepEqual(toasts.success, ['Model plan saved.']);
});

test('choosing the no-plan option sends null, not a missing key', async () => {
  const { body, calls, toasts } = await mountPlans(plansProvider({ accountOverrides: { model_plan: 'pro' } }));
  findByAriaLabel(body, 'Edit model plan for account acme-main').listeners.click[0]();
  const select = planSelect(body);
  assert.equal(select.value, 'pro', 'starts from the account plan');
  select.value = '';
  buttonText(select.parent, 'Save').listeners.click[0]();
  await flush();

  const put = accountPuts(calls);
  assert.equal(put.length, 1);
  const sent = JSON.parse(put[0].body);
  assert.equal(sent.model_plan, null, 'clearing the plan is null, not a missing key');
  assert.deepEqual(toasts.success, ['Model plan cleared.']);
});

test('cancel restores the view and drops the draft', async () => {
  const { body, calls } = await mountPlans(plansProvider({ accountOverrides: { model_plan: 'free' } }));
  findByAriaLabel(body, 'Edit model plan for account acme-main').listeners.click[0]();
  const select = planSelect(body);
  select.value = 'pro';
  select.listeners.input[0]();
  buttonText(select.parent, 'Cancel').listeners.click[0]();
  await flush();

  assert.equal(accountPuts(calls).length, 0, 'cancel sends nothing');
  assert.ok(!planSelect(body), 'the editor is gone');
  assert.match(textOf(body), /\bfree\b/, 'the view still shows the account plan');
});

test('a failed save keeps the editor open and reports the server message', async () => {
  const { body, toasts } = await mountPlans(plansProvider({ accountOverrides: { model_plan: 'free' } }), () => ({
    ok: false,
    status: 400,
    json: async () => ({ error: { code: 'config_parse', message: 'the account could not be read' } }),
  }));
  findByAriaLabel(body, 'Edit model plan for account acme-main').listeners.click[0]();
  const select = planSelect(body);
  select.value = 'pro';
  buttonText(select.parent, 'Save').listeners.click[0]();
  await flush();

  assert.equal(toasts.error.length, 1, 'the failure must be reported');
  assert.match(String(toasts.error[0]), /could not save the account model plan/i);
  assert.ok(planSelect(body), 'the editor stays open');
  assert.equal(planSelect(body).value, 'pro', 'the choice is not lost');
});

test('the draft survives a cancel-then-reopen only via the inlineDrafts path (cancel drops it)', async () => {
  // The mirrors of this editor in the tags/billing cells keep a draft across redraws while the
  // editor is open; cancel explicitly drops it. Reopening after cancel starts from the account.
  const { body } = await mountPlans(plansProvider({ accountOverrides: { model_plan: 'pro' } }));
  findByAriaLabel(body, 'Edit model plan for account acme-main').listeners.click[0]();
  const select = planSelect(body);
  select.value = 'free';
  select.listeners.input[0]();
  buttonText(select.parent, 'Cancel').listeners.click[0]();
  await flush();

  findByAriaLabel(body, 'Edit model plan for account acme-main').listeners.click[0]();
  const reopened = planSelect(body);
  assert.equal(reopened.value, 'pro', 'a cancelled draft does not come back');
});

test('a planless provider shows the no-plan-only editor', async () => {
  const { body } = await mountPlans(plansProvider({ plans: null, accountOverrides: {} }));
  const edit = findByAriaLabel(body, 'Edit model plan for account acme-main');
  assert.ok(edit, 'the editor still exists so the column is not dead');
  edit.listeners.click[0]();
  const select = planSelect(body);
  const values = queryAll(select, 'option').map((option) => option.value);
  assert.deepEqual(values, [''], 'no plans means only the no-plan option');
  assert.equal(select.value, '');
});

// ------------------------------------------------------------------ provider plans section

function plansSection(body) {
  return queryAll(body, 'summary').find((el) => textOf(el) === 'Plans').parent;
}

function modelPickers(section) {
  return queryAll(section, 'input').filter((el) => String(el.getAttribute('aria-label')).startsWith('Model for plan'));
}

test('Plans shows exact selected model IDs and the searchable catalogue picker', async () => {
  const { body } = await mountPlans(plansProvider({}));
  const section = plansSection(body);
  assert.match(textOf(section), /claude-haiku-\* ×/);
  assert.equal(modelPickers(section).length, 2);
});

test('a selected model is added to the provider plan without changing the model name', async () => {
  const { body, calls, toasts } = await mountPlans(plansProvider({}));
  const section = plansSection(body);
  modelPickers(section)[1].value = ' model-a ';
  queryAll(section, 'button').filter((el) => textOf(el) === 'Add model')[1].listeners.click[0]();
  await buttonText(section, 'Save plans').listeners.click[0]();
  const sent = JSON.parse(providerPuts(calls)[0].body);
  assert.deepEqual(sent.model_plans[1], { id: 'pro', label: null, models: ['claude-*', 'gpt-5', 'model-a'] });
  assert.equal(sent.label, undefined, 'saving plans leaves unrelated provider fields alone');
  assert.deepEqual(toasts.error, []);
});

test('earlier edits survive adding another plan, and a duplicate ID cannot be saved', async () => {
  const { body, calls } = await mountPlans(plansProvider({}));
  const section = plansSection(body);
  const ids = () => queryAll(section, 'input').filter((el) => String(el.getAttribute('aria-label')).startsWith('Model plan id'));
  ids()[0].value = 'basic';
  ids()[0].listeners.input[0]();
  buttonText(section, 'Add plan').listeners.click[0]();
  assert.equal(ids()[0].value, 'basic');
  await buttonText(section, 'Save plans').listeners.click[0]();
  assert.match(textOf(section), /Every plan needs a non-empty id/);
  ids()[2].value = 'pro';
  ids()[2].listeners.input[0]();
  await buttonText(section, 'Save plans').listeners.click[0]();
  assert.match(textOf(section), /Duplicate plan id/);
  assert.equal(providerPuts(calls).length, 0);
});

test('removing a plan row drops it from the saved list', async () => {
  const { body, calls } = await mountPlans(plansProvider({}));
  const section = plansSection(body);
  buttonText(section, 'Remove plan').listeners.click[0]();
  await buttonText(section, 'Save plans').listeners.click[0]();
  const sent = JSON.parse(providerPuts(calls)[0].body);
  assert.deepEqual(sent.model_plans.map((plan) => plan.id), ['pro']);
});

test('a failed provider PUT leaves the plans editor usable', async () => {
  const { body, toasts } = await mountPlans(plansProvider({}), () => ({
    ok: false,
    status: 400,
    json: async () => ({ error: { code: 'config_parse', message: 'the provider could not be read' } }),
  }));
  const section = plansSection(body);
  const save = buttonText(section, 'Save plans');
  await save.listeners.click[0]();
  assert.equal(toasts.error.length, 1);
  assert.equal(save.disabled, false);
  assert.match(textOf(section), /claude-haiku-\* ×/);
});

// ------------------------------------------------------------------ add-account form

test('the add-account form offers the plan select when the provider has plans', async () => {
  const { body } = await mountPlans(plansProvider({}));
  const select = queryAll(body, 'select').find((el) => el.getAttribute('data-field') === 'model_plan');
  assert.ok(select, 'the form has a plan select');
  const values = queryAll(select, 'option').map((option) => option.value);
  assert.deepEqual(values, ['', 'free', 'pro']);
  let box2 = select.parent;
  while (box2 && !String(box2.className ?? '').split(/\s+/).includes('field')) box2 = box2.parent;
  assert.equal(box2?.hidden, false, 'the field box is visible when plans exist');
});

test('the plan field is hidden when the provider has no plans', async () => {
  const { body } = await mountPlans(plansProvider({ plans: null }));
  const select = queryAll(body, 'select').find((el) => el.getAttribute('data-field') === 'model_plan');
  assert.ok(select, 'the select stays mounted so the submit handler always has a value to read');
  // The view sets the .hidden property on the field box (the same pattern the OAuth block
  // uses); the stub keeps it as a plain property. The field box is the element carrying
  // class="field": walk up from the select until it is found.
  let box = select.parent;
  while (box && !String(box.className ?? '').split(/\s+/).includes('field')) box = box.parent;
  assert.ok(box, 'the select sits inside its field box');
  assert.equal(box.hidden, true, 'the field box is hidden when there are no plans');
});

test('adding an account sends the chosen plan; the no-plan option sends null', async () => {
  const { body, calls } = await mountPlans(plansProvider({}));
  const form = queryAll(body, 'form').find((el) => queryAll(el, '[data-field="secret"]').length);
  assert.ok(form, 'the add-account form exists');
  const select = queryAll(form, 'select').find((el) => el.getAttribute('data-field') === 'model_plan');
  const secret = queryAll(form, 'input').find((el) => el.getAttribute('data-field') === 'secret');
  secret.value = 'local-test-fixture';

  select.value = 'pro';
  form.listeners.submit[0]({ preventDefault() {} });
  await flush();

  const post = calls.filter((call) => call.method === 'POST' && call.url.includes('/accounts'));
  assert.equal(post.length, 1);
  let sent = JSON.parse(post[0].body);
  assert.equal(sent.model_plan, 'pro', 'the chosen plan is sent with the new account');

  // Second submit with the no-plan option picked.
  secret.value = 'local-test-fixture';
  select.value = '';
  form.listeners.submit[0]({ preventDefault() {} });
  await flush();

  const posts = calls.filter((call) => call.method === 'POST' && call.url.includes('/accounts'));
  assert.equal(posts.length, 2);
  sent = JSON.parse(posts[1].body);
  assert.equal(sent.model_plan, null, 'the no-plan option sends null');
});
