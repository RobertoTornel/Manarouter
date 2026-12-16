import assert from 'node:assert/strict';
import test from 'node:test';
import { api, ApiError, onUnauthorized } from '../api.js';

const response = (status, payload) => ({
  status, ok: status >= 200 && status < 300,
  json: async () => payload,
  text: async () => JSON.stringify(payload),
});

test('expired session invokes the transition and preserves the server error', async () => {
  let transitions = 0;
  onUnauthorized(() => { transitions++; });
  globalThis.fetch = async () => response(401, { error: { code: 'session_expired', message: 'Sign in', details: ['expired'] } });
  await assert.rejects(api.get('/api/providers'), err => {
    assert.ok(err instanceof ApiError);
    assert.equal(err.status, 401);
    assert.equal(err.code, 'session_expired');
    assert.equal(err.message, 'Sign in');
    assert.deepEqual(err.details, ['expired']);
    return true;
  });
  assert.equal(transitions, 1);
  onUnauthorized(null);
});

test('login and upstream failures can opt out of the session transition', async () => {
  let transitions = 0;
  onUnauthorized(() => { transitions++; });
  globalThis.fetch = async () => response(401, { error: { code: 'invalid', message: 'Rejected' } });
  await assert.rejects(api.post('/api/login', {}, { skipAuthRedirect: true }), { status: 401, code: 'invalid' });
  assert.equal(transitions, 0);
  onUnauthorized(null);
});

test('raw responses also trigger expiry and retain a JSON error envelope', async () => {
  let transitions = 0;
  onUnauthorized(() => { transitions++; });
  globalThis.fetch = async () => response(401, { error: { code: 'expired', message: 'Expired' } });
  await assert.rejects(api.getRaw('/api/config/raw'), { status: 401, code: 'expired', message: 'Expired' });
  assert.equal(transitions, 1);
  onUnauthorized(null);
});
