// Contract checks for *which* OAuth flow the account drawer starts.
//
// The conductor declares each platform's default flow (`flow`) alongside every flow it can
// run (`flows`), and the drawer is expected to start the default. This is a billing
// decision, not a layout preference: the Mistral Vibe platform offers both a browser
// (loopback OIDC) sign-in and a provider-page sign-in, and the two mint different
// credentials — the OIDC ID token draws the subscription's Vibe allowance, the page
// exchange returns a platform API key that bills the org's separate API credit pool.
// Starting from availability order alone (screen listed before browser) signed every
// Mistral account into the wrong bucket.
//
// Run: node --test panel/test/oauth-flow-choice.test.mjs

import test from 'node:test';
import assert from 'node:assert/strict';

function makeEl(tag) {
  return {
    nodeType: 1,
    tagName: String(tag).toUpperCase(),
    attrs: {},
    children: [],
    listeners: {},
    className: '',
    id: '',
    hidden: false,
    disabled: false,
    value: '',
    textContent: '',
    setAttribute(k, v) {
      this.attrs[k] = String(v);
      if (k === 'class') this.className = String(v);
      if (k === 'id') this.id = String(v);
      if (k === 'hidden') this.hidden = true;
    },
    getAttribute(k) {
      return Object.hasOwn(this.attrs, k) ? this.attrs[k] : null;
    },
    addEventListener(type, fn) {
      (this.listeners[type] ||= []).push(fn);
    },
    append(...kids) {
      for (const kid of kids) this.children.push(...kids);
    },
    replaceChildren(...kids) {
      this.children = [];
      this.append(...kids);
    },
    focus() {
      document.activeElement = this;
    },
  };
}

const opened = [];
globalThis.document = {
  createElement: makeEl,
  createTextNode: (text) => ({ nodeType: 3, textContent: String(text) }),
  body: makeEl('body'),
  documentElement: makeEl('html'),
  activeElement: null,
  addEventListener() {},
};
globalThis.window = {
  addEventListener() {},
  open(url, target) {
    opened.push({ url, target });
    return { closed: false };
  },
};

// The flow waits between polls. These tests are about which start call is made, not cadence.
const realSetTimeout = globalThis.setTimeout;
globalThis.setTimeout = (fn) => {
  queueMicrotask(fn);
  return 1;
};

const { buildOAuthAccountForm } = await import('../view-providers.js');
const { api } = await import('../api.js');

function walk(node, out = []) {
  out.push(node);
  for (const kid of node.children ?? []) if (kid.nodeType === 1) walk(kid, out);
  return out;
}

const textOf = (node) =>
  node.nodeType === 3 ? node.textContent : (node.children ?? []).map(textOf).join('');

function makeCtx() {
  const successes = [];
  const errors = [];
  return {
    successes,
    errors,
    toast: {
      success: (message) => successes.push(message),
      warning() {},
      error: (message, err) => errors.push({ message, err }),
    },
  };
}

function stubApi({ platforms, starts, complete }) {
  const calls = [];
  const original = { post: api.post, get: api.get };
  api.get = async (path) => {
    calls.push({ method: 'GET', path });
    if (path === '/api/oauth') return { platforms };
    throw new Error(`unexpected GET ${path}`);
  };
  api.post = async (path, body) => {
    calls.push({ method: 'POST', path, body });
    for (const [suffix, reply] of Object.entries(starts)) {
      if (path.endsWith(suffix)) return reply;
    }
    // A screen-flow poll completes on the first ask; these tests are about the start call.
    if (path.endsWith('/poll')) return complete;
    if (path.endsWith('/complete')) return complete;
    throw new Error(`unexpected POST ${path}`);
  };
  return {
    calls,
    restore() {
      api.post = original.post;
      api.get = original.get;
    },
  };
}

async function clickConnect(form) {
  const button = walk(form).find((n) => n.tagName === 'BUTTON' && textOf(n) === 'Connect');
  assert.ok(button, 'the drawer offers a Connect button');
  for (const fn of button.listeners.click ?? []) await fn({ preventDefault() {} });
  return button;
}

async function until(predicate, what) {
  for (let i = 0; i < 500; i += 1) {
    if (predicate()) return;
    await new Promise((resolve) => setImmediate(resolve));
  }
  throw new Error(`timed out waiting for ${what}`);
}

const settled = (ctx) => () => ctx.successes.length > 0 || ctx.errors.length > 0;

// The Mistral Vibe shape: both flows exist, the server's default is the browser (loopback
// OIDC) sign-in whose ID token spends the subscription's Vibe allowance.
const mistral = { id: 'mistral-vibe-api', label: 'Mistral Vibe API', flow: 'browser', flows: ['browser', 'screen'] };
const mistralProvider = { id: 'mistral-vibe-api', auth: { type: 'oauth', platform: 'mistral-vibe-api' } };

// Settles the form's discovery request, so the click sees the platforms list the server
// answered with rather than racing it.
const afterDiscovery = () => new Promise((resolve) => setImmediate(resolve));

test('a platform whose default flow is browser starts the browser flow even though a screen flow exists', async () => {
  opened.length = 0;
  const authorizeUrl = 'https://auth.mistral.ai/oauth2/auth?client_id=c&redirect_uri=http%3A%2F%2F127.0.0.1%3A8766%2Fcallback';
  const stub = stubApi({
    platforms: [mistral],
    starts: { '/authorize': { session_id: 'sess-m1', authorization_url: authorizeUrl } },
    complete: { status: 'complete', account: { label: 'Mistral account' } },
  });
  try {
    const ctx = makeCtx();
    const form = buildOAuthAccountForm(mistralProvider, ctx, null);
    await afterDiscovery();
    await clickConnect(form);
    await until(settled(ctx), 'the flow to finish');

    const start = stub.calls.find((c) => c.path === '/api/oauth/mistral-vibe-api/authorize');
    assert.ok(start, 'the browser (loopback OIDC) flow started');
    assert.deepEqual(start.body, { provider_id: 'mistral-vibe-api' });
    assert.equal(
      stub.calls.some((c) => c.path === '/api/oauth/mistral-vibe-api/screen'),
      false,
      'the provider-page exchange must not start: its API key bills the wrong bucket',
    );
    assert.deepEqual(opened, [{ url: authorizeUrl, target: '_blank' }]);
    assert.deepEqual(ctx.successes, ['Connected Mistral account.']);
  } finally {
    stub.restore();
  }
});

// The Cursor shape: the page sign-in is the only flow and the declared default.
const cursor = { id: 'cursor', label: 'Cursor', flow: 'screen', flows: ['screen'] };
const cursorProvider = { id: 'cursor-work', auth: { type: 'oauth', platform: 'cursor' } };

test('a platform whose default flow is screen still starts the screen flow', async () => {
  opened.length = 0;
  const stub = stubApi({
    platforms: [cursor],
    starts: {
      '/screen': { session_id: 'sess-c1', login_url: 'https://cursor.com/loginDeepControl?uuid=u1' },
    },
    complete: { status: 'complete', account: { label: 'Cursor account' } },
  });
  try {
    const ctx = makeCtx();
    const form = buildOAuthAccountForm(cursorProvider, ctx, null);
    await afterDiscovery();
    await clickConnect(form);
    await until(settled(ctx), 'the flow to finish');

    assert.ok(
      stub.calls.some((c) => c.path === '/api/oauth/cursor/screen'),
      'the page flow started',
    );
    assert.equal(
      stub.calls.some((c) => c.path.endsWith('/authorize')),
      false,
      'once discovery answered, a screen-default platform starts with its own flow',
    );
  } finally {
    stub.restore();
  }
});

test('before discovery answers, a platform offering both flows still starts with the browser', async () => {
  opened.length = 0;
  const authorizeUrl = 'https://auth.mistral.ai/oauth2/auth?client_id=c&redirect_uri=http%3A%2F%2F127.0.0.1%3A8766%2Fcallback';
  const calls = [];
  const original = { post: api.post, get: api.get };
  api.get = async (path) => {
    calls.push({ method: 'GET', path });
    // Discovery never answers: the operator clicked before the platforms list arrived.
    return new Promise(() => {});
  };
  api.post = async (path, body) => {
    calls.push({ method: 'POST', path, body });
    if (path.endsWith('/authorize')) return { session_id: 'sess-m2', authorization_url: authorizeUrl };
    if (path.endsWith('/complete')) return { status: 'complete', account: { label: 'Mistral account' } };
    throw new Error(`unexpected POST ${path}`);
  };
  try {
    const ctx = makeCtx();
    const form = buildOAuthAccountForm(mistralProvider, ctx, null);
    await clickConnect(form);
    await until(settled(ctx), 'the flow to finish');

    assert.ok(
      calls.some((c) => c.path === '/api/oauth/mistral-vibe-api/authorize'),
      'the guess order starts with the browser flow',
    );
    assert.equal(
      calls.some((c) => c.path === '/api/oauth/mistral-vibe-api/screen'),
      false,
      'the page exchange is the last guess, never the first',
    );
  } finally {
    api.post = original.post;
    api.get = original.get;
  }
});
