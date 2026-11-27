// Guards the verification surface the OAuth login errors carry.
//
// Google's Cloud Code can refuse a sign-in with `VALIDATION_REQUIRED` and a page URL. The
// conductor turns that into an `oauth_verification_required` detail; the panel must render
// it as the one click that clears the failure — not as another dead-end red block.
//
// Three failures have happened here and nothing else catches them:
//
//  * the URL is dropped before it reaches the DOM, and the operator is told to 'retry' with
//    nothing to retry *from*;
//  * a non-http(s) URL from the server is bound as an href — the same origin risk every
//    other server-supplied link in this panel guards against;
//  * the CTA renders for errors that carry no verification detail at all.
//
// Run: node --test panel/test/oauth-verification.test.mjs

import test from 'node:test';
import assert from 'node:assert/strict';

// Same ~40-line element stub as dom.test.mjs: structure, not layout.
function makeEl(tag) {
  return {
    nodeType: 1,
    tagName: String(tag).toUpperCase(),
    attrs: {},
    children: [],
    dataset: {},
    listeners: {},
    className: '',
    setAttribute(k, v) {
      this.attrs[k] = String(v);
      if (k === 'class') this.className = String(v);
    },
    getAttribute(k) {
      return Object.hasOwn(this.attrs, k) ? this.attrs[k] : null;
    },
    addEventListener(type, fn) {
      (this.listeners[type] ||= []).push(fn);
    },
    append(...kids) {
      for (const kid of kids) this.children.push(kid);
    },
  };
}
globalThis.document = {
  createElement: makeEl,
  createTextNode: (text) => ({ nodeType: 3, textContent: String(text) }),
  body: makeEl('body'),
  documentElement: makeEl('html'),
  activeElement: null,
  addEventListener() {},
};
globalThis.window = { addEventListener() {} };

const { errorBlock, verificationLink } = await import('../dom.js');

function walk(node, out = []) {
  out.push(node);
  for (const kid of node.children ?? []) if (kid.nodeType === 1) walk(kid, out);
  return out;
}
const anchors = (root) => walk(root).filter((n) => n.tagName === 'A');
const text = (node) =>
  node.nodeType === 3
    ? node.textContent
    : (node.children ?? []).map(text).join('');

const VERIFICATION_DETAIL = {
  code: 'oauth_verification_required',
  message: 'Open the verification page, complete the check, then retry the login.',
  verification_url: 'https://accounts.google.com/signin/continue?verify=opus',
};

test('errorBlock renders the verification page as the leading click', () => {
  const err = {
    status: 502,
    code: 'oauth_verification_required',
    message: 'Cloud Code refused this account before onboarding with VALIDATION_REQUIRED…',
    details: [VERIFICATION_DETAIL],
  };
  const box = errorBlock(err);
  const link = anchors(box)[0];
  assert.ok(link, 'the block must contain the verification link');
  assert.equal(link.getAttribute('href'), VERIFICATION_DETAIL.verification_url);
  assert.equal(link.getAttribute('target'), '_blank');
  assert.equal(link.getAttribute('rel'), 'noopener noreferrer');
  assert.match(text(link), /verification page/);
  // The instruction survives beside the link, and the raw message is still shown.
  assert.match(text(box), /complete the check/);
  assert.match(text(box), /VALIDATION_REQUIRED/);
});

test('a non-http(s) verification URL is never bound as an href', () => {
  const err = {
    code: 'oauth_verification_required',
    message: 'refused',
    details: [{ ...VERIFICATION_DETAIL, verification_url: 'javascript:alert(1)' }],
  };
  const box = errorBlock(err);
  assert.equal(anchors(box).length, 0, 'javascript: must not become a link');
  assert.match(text(box), /refused/, 'the message is still shown');
});

test('plain OAuth failures render no verification CTA', () => {
  const plain = { status: 502, code: 'oauth_error', message: 'device code expired', details: [] };
  const box = errorBlock(plain);
  assert.equal(anchors(box).length, 0);
  assert.equal(verificationLink(plain), null);
  assert.equal(verificationLink(undefined), null);
  assert.equal(verificationLink({ details: ['a plain string detail'] }), null);
});
