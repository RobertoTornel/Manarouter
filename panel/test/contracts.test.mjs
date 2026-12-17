import assert from 'node:assert/strict';
import test from 'node:test';
import { request, onUnauthorized } from '../api.js';
import { comboActivityView } from '../combo-live.js';
import { moveStep, remapParticipants, relayProbeUrl, stepAccountSelection } from '../format.js';
import { renderMarkdown } from '../markdown.js';
import { createPoller } from '../poll.js';

test('a session-expired response returns to login unless the caller owns the flow', async (t) => {
  const prior = globalThis.fetch;
  t.after(() => { globalThis.fetch = prior; onUnauthorized(null); });
  let expired = 0;
  onUnauthorized(() => { expired++; });
  globalThis.fetch = async () => new Response(JSON.stringify({
    error: { code: 'unauthorized', message: 'Session expired', details: ['fixture'] },
  }), { status: 401 });
  await assert.rejects(request('GET', '/api/keys'), (error) => {
    assert.equal(error.status, 401);
    assert.equal(error.code, 'unauthorized');
    assert.deepEqual(error.details, ['fixture']);
    return true;
  });
  await assert.rejects(request('POST', '/api/login', { skipAuthRedirect: true }), { status: 401 });
  assert.equal(expired, 1);
});

test('moving a combo step preserves which models are hedged', () => {
  const steps = ['primary', 'backup', 'last'];
  for (const [from, to] of [[0, 2], [2, 0], [1, 0], [1, 1]]) {
    const reordered = moveStep(steps, from, to);
    const participants = remapParticipants([0, 2], from, to);
    assert.equal(reordered[to], steps[from]);
    assert.deepEqual(participants.map((i) => reordered[i]).sort(), ['last', 'primary']);
    assert.deepEqual(steps, ['primary', 'backup', 'last']);
  }
});

test('a scoped step stays scoped when its account was removed', () => {
  const result = stepAccountSelection(['deleted-operator'], [{ id: 'existing', tags: ['operator'] }]);
  assert.deepEqual(result, { selected: [], missing: ['deleted-operator'], all: false });
});

test('relay probes target the serving address for local and proxied panels', () => {
  const relay = { host: '127.0.0.1', port: 20900, running_port: 20903 };
  for (const [host, protocol, port, expected] of [
    ['127.0.0.1', 'http:', '20904', 'http://127.0.0.1:20903/healthz'],
    ['panel.example.invalid', 'https:', '', 'https://panel.example.invalid/healthz'],
    ['panel.example.invalid', 'https:', '20904', 'https://panel.example.invalid:20903/healthz'],
  ]) {
    assert.equal(relayProbeUrl(relay, host, protocol, port), expected);
  }
  assert.equal(relayProbeUrl(null, '127.0.0.1'), null);
});

test('live combo activity distinguishes a route in flight from an unreachable control plane', () => {
  const now = 1760000000000;
  const activity = {
    entries: [{ combo: 'work', requested: 'work', step: 'local/model', started_at: now - 20 }],
  };
  const view = comboActivityView(activity, { now });
  assert.equal(view.state, 'live');
  assert.equal(view.combo, 'work');
  assert.equal(view.route, 'local/model');
  assert.equal(comboActivityView({ entries: [] }, { now }).state, 'empty');
  assert.equal(comboActivityView(activity, { now, unreachable: true }).state, 'unreachable');
});

test('the manual keeps safe local links and escapes literal HTML', () => {
  const html = renderMarkdown('# Fixture manual\n\n[Local guide](guides/staging.md)\n\n<b>literal</b>');
  assert.match(html, /href="guides\/staging\.md"/);
  assert.match(html, /&lt;b&gt;literal&lt;\/b&gt;/);
});

test('polling pauses when the page is hidden and coalesces overlapping visibility updates', async () => {
  const doc = { visibilityState: 'hidden' };
  const win = new EventTarget();
  let calls = 0;
  let finish;
  const pending = new Promise((resolve) => { finish = resolve; });
  const poller = createPoller({ tick: () => { calls++; return pending; }, intervalMs: 60000, doc, win });
  const visibility = () => win.dispatchEvent(new Event('visibilitychange'));
  try {
    poller.start();
    assert.equal(calls, 0);
    doc.visibilityState = 'visible';
    visibility();
    visibility();
    visibility();
    assert.equal(calls, 1);
    finish();
    await new Promise(setImmediate);
    assert.equal(calls, 2);
    doc.visibilityState = 'hidden';
    visibility();
  } finally {
    poller.stop();
  }
});
